//! The `[permissions]` deny and ask rules, matched against an action.
//!
//! This is the match, not the decision: the order in which these rules, hooks,
//! plan mode, grants and the approval mode combine is made where a tool call is
//! executed. The rules live in the [`crate::Workspace`], which every agent
//! (and every subagent's workspace) already carries. `Workspace::open` takes
//! them as a required [`crate::WorkspacePolicy`], and a subagent's workspace
//! inherits its parent's, so an application cannot open a workspace and forget
//! them. A bare `Workspace::unenforced` enforces none and is for tools and tests.
//!
//! A shell command is matched by what it would run, as
//! [`command_words::resolve`] reads it, not by how it is spelled. A command the
//! rules cannot see through is put to the user whenever any shell rule is
//! configured, because it might be the one a deny names.

use crate::{Action, command_words};
use builder_core::config::PermissionsConfig;
use std::{collections::BTreeSet, path::Path};

/// What the rules say about one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// No rule applies.
    Pass,
    /// The user must be asked, whatever the approval mode.
    Ask,
    /// Refused, whatever the approval mode. The reason says which rule.
    Deny(String),
}

#[derive(Debug, Clone)]
struct ShellRule {
    /// The entry as configured, for messages.
    entry: String,
    /// Its words joined by single spaces, normalized for matching.
    prefix: String,
}

/// The deny and ask lists of `[permissions]`, ready to match.
#[derive(Debug, Clone, Default)]
pub struct PermissionRules {
    deny_tools: BTreeSet<String>,
    ask_tools: BTreeSet<String>,
    deny_shell: Vec<ShellRule>,
    ask_shell: Vec<ShellRule>,
    /// Program names and rules compare without regard to case, because the
    /// workspace's filesystem does (see [`filesystem_ignores_case`]).
    case_insensitive: bool,
}

impl PermissionRules {
    pub fn new(config: &PermissionsConfig, case_insensitive: bool) -> Self {
        let tools = |names: &[String]| {
            names
                .iter()
                .map(|name| name.trim().to_ascii_lowercase())
                .collect()
        };
        let shell = |prefixes: &[String]| {
            prefixes
                .iter()
                .map(|entry| ShellRule {
                    entry: entry.clone(),
                    prefix: rule_prefix(entry, case_insensitive),
                })
                .filter(|rule| !rule.prefix.is_empty())
                .collect()
        };
        Self {
            deny_tools: tools(&config.deny_tools),
            ask_tools: tools(&config.ask_tools),
            deny_shell: shell(&config.deny_shell_prefixes),
            ask_shell: shell(&config.ask_shell_prefixes),
            case_insensitive,
        }
    }

    /// Judge one action. Deny outranks ask.
    pub fn verdict(&self, action: &Action) -> Verdict {
        let tool = action.tool_name().to_ascii_lowercase();
        if self.deny_tools.contains(&tool) {
            return Verdict::Deny(format!("the tool `{tool}` is in [permissions] deny_tools"));
        }
        let resolved = shell_command(action)
            .filter(|_| !self.deny_shell.is_empty() || !self.ask_shell.is_empty())
            .map(|command| command_words::resolve(command, self.case_insensitive));
        if let Some(resolved) = &resolved
            && let Some(rule) = self.first_match(&self.deny_shell, resolved)
        {
            return Verdict::Deny(format!(
                "a command it runs matches [permissions] deny_shell_prefixes entry `{}`",
                rule.entry
            ));
        }
        let asks = self.ask_tools.contains(&tool)
            || resolved.as_ref().is_some_and(|resolved| {
                self.first_match(&self.ask_shell, resolved).is_some() || !resolved.opaque.is_empty()
            });
        if asks { Verdict::Ask } else { Verdict::Pass }
    }

    fn first_match<'a>(
        &self,
        rules: &'a [ShellRule],
        resolved: &command_words::Resolution,
    ) -> Option<&'a ShellRule> {
        rules.iter().find(|rule| {
            resolved.commands.iter().any(|command| {
                starts_with_words(
                    command.iter().map(String::as_str),
                    &rule.prefix,
                    self.case_insensitive,
                )
            })
        })
    }
}

/// A configured prefix as its words joined by single spaces, the program
/// reduced to its name (a rule for `/bin/rm` is a rule for `rm`) and lowercased
/// when case is ignored.
fn rule_prefix(entry: &str, case_insensitive: bool) -> String {
    let mut words = entry.split_whitespace();
    let program = words
        .next()
        .map(command_words::program_name)
        .unwrap_or_default();
    let prefix = std::iter::once(program)
        .chain(words)
        .collect::<Vec<_>>()
        .join(" ");
    if case_insensitive {
        prefix.to_ascii_lowercase()
    } else {
        prefix
    }
}

fn shell_command(action: &Action) -> Option<&str> {
    match action {
        Action::Shell { command, .. } | Action::ShellBg { command } => Some(command),
        _ => None,
    }
}

/// Whether `words` begin with the words of `prefix`, compared word by word, so
/// `git push` matches `git push origin` and never `git pushx`.
pub fn starts_with_words<'a>(
    words: impl IntoIterator<Item = &'a str>,
    prefix: &str,
    case_insensitive: bool,
) -> bool {
    let mut words = words.into_iter();
    let mut any = false;
    for expected in prefix.split_whitespace() {
        any = true;
        let matches = words.next().is_some_and(|word| {
            if case_insensitive {
                word.eq_ignore_ascii_case(expected)
            } else {
                word == expected
            }
        });
        if !matches {
            return false;
        }
    }
    any
}

/// Whether the filesystem holding `dir` treats names that differ only in case
/// as the same file, which decides whether `RM` is `rm`.
///
/// It is asked of the filesystem itself: the nearest component of `dir` whose
/// name has letters is looked up again with its case swapped, and the two are
/// the same file exactly when the filesystem ignores case. A path with no
/// letters cannot be probed, and then case is ignored, which only widens what a
/// rule matches.
pub fn filesystem_ignores_case(dir: &Path) -> bool {
    for ancestor in dir.ancestors() {
        let (Some(name), Some(parent)) = (ancestor.file_name(), ancestor.parent()) else {
            continue;
        };
        let name = name.to_string_lossy();
        let swapped: String = name
            .chars()
            .map(|c| {
                if c.is_lowercase() {
                    c.to_uppercase().collect::<String>()
                } else {
                    c.to_lowercase().collect()
                }
            })
            .collect();
        if swapped == name {
            continue;
        }
        return match (
            std::fs::metadata(ancestor),
            std::fs::metadata(parent.join(&swapped)),
        ) {
            (Ok(original), Ok(other)) => same_file(&original, &other),
            _ => false,
        };
    }
    true
}

#[cfg(unix)]
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    a.dev() == b.dev() && a.ino() == b.ino()
}

#[cfg(not(unix))]
fn same_file(_: &std::fs::Metadata, _: &std::fs::Metadata) -> bool {
    // A path that resolves at all under the swapped name is the same file on
    // the filesystems this build runs on that ignore case.
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(command: &str) -> Action {
        Action::Shell {
            command: command.into(),
            timeout_secs: None,
        }
    }

    fn rules(config: PermissionsConfig, case_insensitive: bool) -> PermissionRules {
        PermissionRules::new(&config, case_insensitive)
    }

    fn deny_rm_and_push() -> PermissionRules {
        rules(
            PermissionsConfig {
                deny_shell_prefixes: vec!["rm".into(), "git push".into()],
                ..Default::default()
            },
            true,
        )
    }

    fn denied(rules: &PermissionRules, command: &str) -> bool {
        matches!(rules.verdict(&shell(command)), Verdict::Deny(_))
    }

    /// Every way the audit found past a literal first-word match, plus the
    /// wrappers a literal match already handled.
    #[test]
    fn deny_reaches_every_way_of_spelling_the_command() {
        let rules = deny_rm_and_push();
        for command in [
            "rm x",
            "timeout 5 rm -rf x",
            "sudo rm x",
            "doas rm x",
            "nice rm x",
            "nice -n 5 rm x",
            "ionice rm x",
            "setsid rm x",
            "stdbuf -o0 rm x",
            "busybox rm x",
            "watch rm x",
            "xargs rm",
            "echo x | xargs rm",
            "sh -c 'rm -rf x'",
            "bash -c \"rm -rf x\"",
            "zsh -c 'rm x'",
            "find . -exec rm {} +",
            "find . -execdir rm {} \\;",
            "if true; then rm x; fi",
            "while :; do rm x; done",
            "for i in 1; do rm $i; done",
            "case x in x) rm y;; esac",
            "! rm x",
            "RM -rf x",
            "rm\\\n x",
            "git -C . push",
            "git -c a=b push",
            "git --no-pager push",
            "env rm x",
            "command rm x",
            "builtin rm x",
            "nohup rm x",
            "time rm x",
            "exec rm x",
            "/bin/rm x",
            "\"rm\" x",
            "\\rm x",
            "(rm x)",
            "{ rm x; }",
            "true && rm x",
            "true; rm x",
            "echo $(rm x)",
            "f() { rm x; }",
            "git push origin main",
        ] {
            assert!(denied(&rules, command), "{command:?} was not denied");
        }
    }

    #[test]
    fn what_cannot_be_resolved_is_asked_about_not_run() {
        let rules = deny_rm_and_push();
        for command in [
            "X=rm; $X x",
            "$(echo rm) x",
            "`echo rm` x",
            "eval 'rm x'",
            "echo rm | sh",
            "cat <<EOF | bash\nrm x\nEOF",
            "sh script.sh",
            "git --unknown-flag push",
        ] {
            assert_eq!(rules.verdict(&shell(command)), Verdict::Ask, "{command:?}");
        }
    }

    #[test]
    fn commands_that_run_nothing_denied_pass() {
        let rules = deny_rm_and_push();
        for command in [
            "git status",
            "git pushx",
            "ls -la",
            "echo rm",
            "grep rm file",
            "cargo test",
            "echo 'rm x'",
            "sh -c 'ls'",
        ] {
            assert_eq!(rules.verdict(&shell(command)), Verdict::Pass, "{command:?}");
        }
    }

    #[test]
    fn without_a_shell_rule_nothing_is_resolved_or_asked() {
        let rules = rules(PermissionsConfig::default(), true);
        for command in ["$X x", "eval 'rm x'", "echo rm | sh", "rm -rf x"] {
            assert_eq!(rules.verdict(&shell(command)), Verdict::Pass, "{command:?}");
        }
    }

    #[test]
    fn case_matters_only_where_the_filesystem_ignores_it() {
        let config = PermissionsConfig {
            deny_shell_prefixes: vec!["rm".into()],
            ..Default::default()
        };
        assert!(denied(&rules(config.clone(), true), "RM x"));
        assert_eq!(rules(config, false).verdict(&shell("RM x")), Verdict::Pass);
    }

    #[test]
    fn a_rule_written_with_a_path_is_a_rule_for_the_program() {
        let rules = rules(
            PermissionsConfig {
                deny_shell_prefixes: vec!["/bin/rm".into()],
                ..Default::default()
            },
            false,
        );
        assert!(denied(&rules, "rm x"));
        assert!(denied(&rules, "/usr/bin/rm x"));
    }

    #[test]
    fn deny_outranks_ask() {
        let rules = rules(
            PermissionsConfig {
                deny_shell_prefixes: vec!["rm".into()],
                ask_shell_prefixes: vec!["rm".into()],
                deny_tools: vec!["write_file".into()],
                ask_tools: vec!["write_file".into()],
                ..Default::default()
            },
            false,
        );
        assert!(denied(&rules, "rm x"));
        let write = Action::WriteFile {
            path: "a".into(),
            content: String::new(),
        };
        assert!(matches!(rules.verdict(&write), Verdict::Deny(_)));
    }

    #[test]
    fn ask_rules_match_tools_and_commands_the_same_way() {
        let rules = rules(
            PermissionsConfig {
                ask_shell_prefixes: vec!["git push".into()],
                ask_tools: vec!["Write_File".into()],
                ..Default::default()
            },
            false,
        );
        assert_eq!(rules.verdict(&shell("git -C . push")), Verdict::Ask);
        assert_eq!(rules.verdict(&shell("sudo git push")), Verdict::Ask);
        assert_eq!(rules.verdict(&shell("git status")), Verdict::Pass);
        let write = Action::WriteFile {
            path: "a".into(),
            content: String::new(),
        };
        assert_eq!(rules.verdict(&write), Verdict::Ask);
        let edit = Action::EditFile {
            path: "a".into(),
            old: "a".into(),
            new: "b".into(),
        };
        assert_eq!(rules.verdict(&edit), Verdict::Pass);
    }

    #[test]
    fn a_denied_tool_is_refused_whatever_its_risk() {
        let rules = rules(
            PermissionsConfig {
                deny_tools: vec!["read_file".into()],
                ..Default::default()
            },
            false,
        );
        let read = Action::ReadFile {
            path: "a".into(),
            start_line: None,
            end_line: None,
        };
        assert!(matches!(rules.verdict(&read), Verdict::Deny(_)));
    }

    #[test]
    fn word_prefixes_match_whole_words_only() {
        assert!(starts_with_words(["git", "push", "x"], "git push", false));
        assert!(!starts_with_words(["git", "pushx"], "git push", false));
        assert!(!starts_with_words(["git"], "git push", false));
        assert!(!starts_with_words(["git"], "  ", false));
        assert!(starts_with_words(["GIT", "Push"], "git push", true));
        assert!(!starts_with_words(["GIT", "Push"], "git push", false));
    }

    #[test]
    fn the_probe_agrees_with_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("probe-file");
        std::fs::write(&file, "").unwrap();
        let swapped = dir.path().join("PROBE-FILE");
        assert_eq!(
            filesystem_ignores_case(dir.path()),
            swapped.exists(),
            "the same answer as opening the name in the other case"
        );
    }
}
