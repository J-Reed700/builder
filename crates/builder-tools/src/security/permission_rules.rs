//! The `[permissions]` deny and ask rules, matched against an action.
//!
//! This is the match, not the decision: the order in which these rules, hooks,
//! plan mode, grants and the approval mode combine is made where a tool call is
//! executed. The rules live in the [`crate::Workspace`], which every agent
//! (and every subagent's workspace) already carries. `Workspace::open` takes
//! them as a required [`crate::WorkspacePolicy`], and a subagent's workspace
//! inherits its parent's, so an application cannot open a workspace and forget
//! them. A bare `Workspace::unenforced` enforces none and is for tools and tests.
//! The workspace judges them again where an action runs, so a caller that goes
//! around the agent's dispatch (`research`, a worktree child) cannot skip them.
//!
//! These rules are a guardrail, not a sandbox: they catch a model's mistakes
//! and the common ways of spelling a command differently, and they judge what a
//! command line states. The OS sandbox is the boundary.
//!
//! A shell command is matched by what it would run, as
//! [`command_words::resolve`] reads it, not by how it is spelled. A **deny**
//! needs a statically resolved match. What the resolver cannot see through is
//! opaque (`eval`, a launcher, `python -c`), and an opaque construct only ever
//! *asks*, and only when any word of the whole line is the program a rule starts
//! with. `bash script.sh` is left alone, and `bash script.sh rm` or
//! `python -c 'import os; os.system("rm x")'` are not. What is *blind* hides
//! the program itself (a command named by an expansion such as `$x$y`, an awk
//! program that calls `system(`, a sed `e` command, `make -f -`), so it asks
//! whenever any shell rule exists, whether or not the line spells a ruled
//! program. A script file, and a binary copied under another name, are outside
//! what a command line states and are left alone: the sandbox is the boundary.
//!
//! Tool rules (`deny_tools`, `ask_tools`) name tools as the model calls them,
//! with one family: `shell_bg` is covered by an entry for `shell`.

use crate::{Action, command_words, extensions::mcp::parse_namespaced_tool};
use builder_config::PermissionsConfig;
use globset::{GlobBuilder, GlobMatcher};
use std::{
    borrow::Cow,
    path::{Component, Path, PathBuf},
};

/// What the rules say about one action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// No rule applies.
    Pass,
    /// The user must be asked, whatever the approval mode. The reason says why:
    /// which rule matched, or what could not be seen through.
    Ask(String),
    /// Refused, whatever the approval mode. The reason says which rule.
    Deny(String),
}

/// Proof that the user was asked about a call and said yes, which is what
/// [`crate::Workspace::execute_recorded`] takes. It can only come from an answer.
#[derive(Debug)]
pub struct UserApproval(());

impl UserApproval {
    /// `Some` only for a yes.
    pub fn from_answer(yes: bool) -> Option<Self> {
        yes.then_some(Self(()))
    }
}

#[derive(Debug, Clone)]
struct ShellRule {
    /// The entry as configured, for messages.
    entry: String,
    /// Its words joined by single spaces, normalized for matching.
    prefix: String,
}

impl ShellRule {
    fn program(&self) -> &str {
        self.prefix.split(' ').next().unwrap_or_default()
    }
}

/// The tools an entry for another tool also covers: `shell_bg` and
/// `research(semantic)` spawn external commands, so denying or asking about
/// `shell` covers them as well.
fn covering_names<'a>(action: &Action, tool: &'a str) -> Vec<&'a str> {
    match action {
        Action::ShellBg { .. } => vec!["shell_bg", "shell"],
        Action::Research {
            request: builder_core::domain::research::Request::Semantic { .. },
        } => vec!["research", "shell"],
        _ => vec![tool],
    }
}

/// File tool scope for path-scoped permission rules (`Edit(src/**)`, `Write(docs/**)`, `Read(.env*)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum FileScope {
    Read,
    Write,
    Edit,
    EditFile,
    MultiEdit,
    ApplyPatch,
}

impl FileScope {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "read" | "read_file" => Some(Self::Read),
            "write" | "write_file" => Some(Self::Write),
            "edit" => Some(Self::Edit),
            "edit_file" => Some(Self::EditFile),
            "multi_edit" => Some(Self::MultiEdit),
            "apply_patch" | "patch" => Some(Self::ApplyPatch),
            _ => None,
        }
    }

    pub(crate) fn covers_tool(self, tool: &str) -> bool {
        match self {
            Self::Read => tool == "read_file",
            Self::Write => tool == "write_file",
            Self::Edit => matches!(tool, "edit_file" | "multi_edit" | "apply_patch"),
            Self::EditFile => tool == "edit_file",
            Self::MultiEdit => tool == "multi_edit",
            Self::ApplyPatch => tool == "apply_patch",
        }
    }

    pub(crate) fn is_read_only(self) -> bool {
        matches!(self, Self::Read)
    }
}

#[derive(Debug, Clone)]
enum CompiledToolRule {
    Exact(String),
    McpWildcard {
        entry: String,
        server: Option<String>,
        tool_glob: GlobMatcher,
    },
    ScopedFile {
        entry: String,
        scope: FileScope,
        glob: GlobMatcher,
    },
}

/// Parsed and compiled tool rules from `permissions.{allow,deny,ask}_tools`.
///
/// Supports:
/// - Exact canonical tool names (`edit_file`, `shell`, `mcp__github__create_issue`)
/// - MCP server/tool wildcards (`mcp__*`, `mcp__github__*`, `mcp__github__issue_*`)
/// - Path-scoped file tool rules (`Edit(src/**)`, `Write(docs/**)`, `Read(.env*)`,
///   `edit_file(src/**)`, `write_file(docs/**)`, `read_file(.env*)`, `multi_edit(...)`,
///   `apply_patch(...)`) matched against canonicalized workspace-relative paths.
#[derive(Debug, Clone, Default)]
pub struct ToolRuleMatcher {
    rules: Vec<CompiledToolRule>,
}

/// Result of matching an action against a [`ToolRuleMatcher`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRuleMatch<'a> {
    /// Matched an exact tool name rule (optionally via a covering family name like `shell`).
    Exact { covering: &'a str },
    /// Matched a path-scoped file rule or an MCP wildcard rule.
    Pattern { entry: &'a str },
}

impl ToolRuleMatcher {
    /// Compile valid tool rule entries from configuration. Invalid entries are
    /// skipped defensively (configuration validation rejects them at load time).
    pub fn from_entries(entries: &[String]) -> Self {
        let rules = entries
            .iter()
            .filter_map(|entry| compile_tool_rule(entry))
            .collect();
        Self { rules }
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Returns the original configured rule entry if `action` matches any rule.
    pub fn matches(&self, action: &Action, workspace_root: Option<&Path>) -> Option<&str> {
        let tool = action.tool_name().to_ascii_lowercase();
        let covering = covering_names(action, &tool);
        self.first_match(&covering, action, workspace_root, false)
            .map(|matched| match matched {
                ToolRuleMatch::Exact { covering } => covering,
                ToolRuleMatch::Pattern { entry } => entry,
            })
    }

    fn first_match<'a>(
        &'a self,
        covering: &[&str],
        action: &Action,
        workspace_root: Option<&Path>,
        root_is_canonical: bool,
    ) -> Option<ToolRuleMatch<'a>> {
        let tool = action.tool_name().to_ascii_lowercase();
        let normalized_path = action
            .target_path()
            .and_then(|raw| normalize_action_path_inner(raw, workspace_root, root_is_canonical));

        for rule in &self.rules {
            match rule {
                CompiledToolRule::Exact(rule_tool) => {
                    if covering.contains(&rule_tool.as_str()) {
                        return Some(ToolRuleMatch::Exact {
                            covering: rule_tool.as_str(),
                        });
                    }
                }
                CompiledToolRule::McpWildcard {
                    entry,
                    server,
                    tool_glob,
                } => {
                    if let Some((act_server, act_tool)) = parse_namespaced_tool(&tool) {
                        let server_ok = server
                            .as_deref()
                            .is_none_or(|expected| expected == act_server);
                        if server_ok && tool_glob.is_match(act_tool) {
                            return Some(ToolRuleMatch::Pattern {
                                entry: entry.as_str(),
                            });
                        }
                    }
                }
                CompiledToolRule::ScopedFile { entry, scope, glob } => {
                    if scope.covers_tool(&tool)
                        && let Some(rel) = normalized_path.as_deref()
                        && glob.is_match(rel)
                    {
                        return Some(ToolRuleMatch::Pattern {
                            entry: entry.as_str(),
                        });
                    }
                }
            }
        }
        None
    }
}

/// Inspect a raw tool rule entry and classify its scope/pattern kind for
/// validation warnings without duplicating parsing logic.
pub(crate) enum ParsedRuleKind {
    Exact(String),
    McpWildcard,
    ScopedFile(FileScope),
}

enum ParsedRule<'a> {
    Exact(String),
    McpWildcard {
        entry: &'a str,
        server: Option<String>,
        tool_pattern: String,
    },
    ScopedFile {
        entry: &'a str,
        scope: FileScope,
        glob_raw: &'a str,
    },
}

fn parse_tool_rule(entry: &str) -> Option<ParsedRule<'_>> {
    if PermissionsConfig::validate_tool_entry(entry).is_err() {
        return None;
    }
    let trimmed = entry.trim();
    if let Some((head, rest)) = trimmed.split_once('(') {
        let glob_raw = rest.strip_suffix(')')?;
        let scope = FileScope::parse(head)?;
        return Some(ParsedRule::ScopedFile {
            entry: trimmed,
            scope,
            glob_raw,
        });
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("mcp__") && lower.contains('*') {
        let rest = lower.strip_prefix("mcp__")?;
        let (server, tool_pattern) = if rest == "*" {
            (None, "*".to_owned())
        } else {
            let (srv, pat) = rest.split_once("__")?;
            (Some(srv.to_owned()), pat.to_owned())
        };
        return Some(ParsedRule::McpWildcard {
            entry: trimmed,
            server,
            tool_pattern,
        });
    }
    Some(ParsedRule::Exact(lower))
}

pub(crate) fn classify_tool_rule(entry: &str) -> Option<ParsedRuleKind> {
    match parse_tool_rule(entry)? {
        ParsedRule::Exact(name) => Some(ParsedRuleKind::Exact(name)),
        ParsedRule::McpWildcard { .. } => Some(ParsedRuleKind::McpWildcard),
        ParsedRule::ScopedFile { scope, .. } => Some(ParsedRuleKind::ScopedFile(scope)),
    }
}

fn compile_tool_rule(entry: &str) -> Option<CompiledToolRule> {
    match parse_tool_rule(entry)? {
        ParsedRule::ScopedFile {
            entry,
            scope,
            glob_raw,
        } => {
            let glob = GlobBuilder::new(glob_raw)
                .literal_separator(true)
                .build()
                .ok()?
                .compile_matcher();
            Some(CompiledToolRule::ScopedFile {
                entry: entry.to_owned(),
                scope,
                glob,
            })
        }
        ParsedRule::McpWildcard {
            entry,
            server,
            tool_pattern,
        } => {
            let tool_glob = GlobBuilder::new(&tool_pattern)
                .build()
                .ok()?
                .compile_matcher();
            Some(CompiledToolRule::McpWildcard {
                entry: entry.to_owned(),
                server,
                tool_glob,
            })
        }
        ParsedRule::Exact(lower) => Some(CompiledToolRule::Exact(lower)),
    }
}

fn normalize_action_path_inner(
    raw: &str,
    workspace_root: Option<&Path>,
    root_is_canonical: bool,
) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let normalized_input = raw.replace('\\', "/");
    if let Some(root) = workspace_root {
        let canonical_root: Cow<'_, Path> = if root_is_canonical {
            Cow::Borrowed(root)
        } else {
            Cow::Owned(dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf()))
        };
        let candidate = Path::new(&normalized_input);
        let joined = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            canonical_root.join(candidate)
        };
        let resolved = crate::paths::canonicalize_existing_prefix(&joined);
        let rel = resolved.strip_prefix(canonical_root.as_ref()).ok()?;
        return path_to_forward_slashes(rel);
    }

    let candidate = Path::new(&normalized_input);
    if candidate.is_absolute() {
        return None;
    }
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in candidate.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    let mut rel = PathBuf::new();
    for part in parts {
        rel.push(part);
    }
    path_to_forward_slashes(&rel)
}

fn path_to_forward_slashes(rel: &Path) -> Option<String> {
    let text = rel.to_string_lossy().replace('\\', "/");
    let trimmed = text.trim_start_matches("./").trim_start_matches('/');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// The deny and ask lists of `[permissions]`, ready to match.
#[derive(Debug, Clone, Default)]
pub struct PermissionRules {
    deny_tools: ToolRuleMatcher,
    ask_tools: ToolRuleMatcher,
    deny_shell: Vec<ShellRule>,
    ask_shell: Vec<ShellRule>,
    workspace_root: Option<PathBuf>,
}

impl PermissionRules {
    /// Rules and program names always compare without regard to case: `RM`
    /// runs `rm` on a case-insensitive volume wherever the workspace is, and
    /// folding it where it does not only widens a rule. (It folds the other
    /// words of a rule too, so `kubectl delete ns Prod` also matches `prod`.)
    pub fn new(config: &PermissionsConfig) -> Self {
        let shell = |prefixes: &[String]| {
            prefixes
                .iter()
                .map(|entry| ShellRule {
                    entry: entry.clone(),
                    prefix: rule_prefix(entry),
                })
                .filter(|rule| !rule.prefix.is_empty())
                .collect()
        };
        Self {
            deny_tools: ToolRuleMatcher::from_entries(&config.deny_tools),
            ask_tools: ToolRuleMatcher::from_entries(&config.ask_tools),
            deny_shell: shell(&config.deny_shell_prefixes),
            ask_shell: shell(&config.ask_shell_prefixes),
            workspace_root: None,
        }
    }

    /// Bind a canonical workspace root so path-scoped file rules resolve
    /// symlinks and relative segments against the real workspace.
    pub fn with_workspace_root(mut self, root: PathBuf) -> Self {
        self.workspace_root = Some(dunce::canonicalize(&root).unwrap_or(root));
        self
    }

    /// Judge one action using the configured workspace root (if any). Deny outranks ask.
    pub fn verdict(&self, action: &Action) -> Verdict {
        self.verdict_with_root(action, self.workspace_root.as_deref(), true)
    }

    /// Judge one action against an explicit workspace root. Deny outranks ask.
    pub fn verdict_in_workspace(&self, action: &Action, workspace_root: &Path) -> Verdict {
        self.verdict_with_root(action, Some(workspace_root), false)
    }

    /// Whether a `Read(...)` deny covers the file at `relative`, a path inside
    /// the workspace that goes through no symlink. Searches, listings and
    /// indexes leave such a file out, since they would show what is in it.
    pub(crate) fn denies_reading(&self, relative: &Path) -> bool {
        self.deny_tools.rules.iter().any(|rule| {
            matches!(rule, CompiledToolRule::ScopedFile { scope: FileScope::Read, glob, .. }
                if path_to_forward_slashes(relative).is_some_and(|path| glob.is_match(path)))
        })
    }

    fn verdict_with_root(
        &self,
        action: &Action,
        workspace_root: Option<&Path>,
        root_is_canonical: bool,
    ) -> Verdict {
        let tool = action.tool_name().to_ascii_lowercase();
        let covering = covering_names(action, &tool);
        if let Some(matched) =
            self.deny_tools
                .first_match(&covering, action, workspace_root, root_is_canonical)
        {
            return match matched {
                ToolRuleMatch::Exact { covering: entry } => Verdict::Deny(format!(
                    "the tool `{tool}` is in [permissions] deny_tools{}",
                    via(&tool, entry)
                )),
                ToolRuleMatch::Pattern { entry } => Verdict::Deny(format!(
                    "the tool `{tool}` matches [permissions] deny_tools rule `{entry}`"
                )),
            };
        }
        let line = shell_command(action)
            .filter(|_| !self.deny_shell.is_empty() || !self.ask_shell.is_empty());
        let resolved = line.as_deref().map(command_words::resolve);
        if let Some(resolved) = &resolved
            && let Some(rule) = self.first_match(&self.deny_shell, resolved)
        {
            return Verdict::Deny(format!(
                "a command it runs matches [permissions] deny_shell_prefixes entry `{}`",
                rule.entry
            ));
        }
        if let Some(matched) =
            self.ask_tools
                .first_match(&covering, action, workspace_root, root_is_canonical)
        {
            return match matched {
                ToolRuleMatch::Exact { covering: entry } => Verdict::Ask(format!(
                    "the tool `{tool}` is in [permissions] ask_tools{}",
                    via(&tool, entry)
                )),
                ToolRuleMatch::Pattern { entry } => Verdict::Ask(format!(
                    "the tool `{tool}` matches [permissions] ask_tools rule `{entry}`"
                )),
            };
        }
        if let (Some(resolved), Some(line)) = (&resolved, line.as_deref()) {
            if let Some(rule) = self.first_match(&self.ask_shell, resolved) {
                return Verdict::Ask(format!(
                    "a command it runs matches [permissions] ask_shell_prefixes entry `{}`",
                    rule.entry
                ));
            }
            if let Some(reason) = self.unseen_reason(resolved, line) {
                return Verdict::Ask(reason);
            }
        }
        Verdict::Pass
    }

    /// Why what could not be resolved needs asking about, if it does: the line
    /// names a program a rule is about, so the payload may be that program.
    fn unseen_reason(&self, resolved: &command_words::Resolution, line: &str) -> Option<String> {
        if let Some(construct) = resolved.blind.first() {
            let rule = self.deny_shell.iter().chain(&self.ask_shell).next()?;
            return Some(format!(
                "could not see through {construct}, so it may run `{}`, which the [permissions] entry `{}` is about",
                rule.program(),
                rule.entry
            ));
        }
        let construct = resolved.opaque.first()?;
        let programs: Vec<String> = command_words::mentioned_programs(line).collect();
        let rule = self
            .deny_shell
            .iter()
            .chain(&self.ask_shell)
            .find(|rule| programs.iter().any(|program| program == rule.program()))?;
        Some(format!(
            "could not see through {construct}, and the line names `{}`, which the [permissions] entry `{}` is about",
            rule.program(),
            rule.entry
        ))
    }

    fn first_match<'a>(
        &self,
        rules: &'a [ShellRule],
        resolved: &command_words::Resolution,
    ) -> Option<&'a ShellRule> {
        rules.iter().find(|rule| {
            resolved.commands.iter().any(|command| {
                starts_with_words_ignoring_case(command.iter().map(String::as_str), &rule.prefix)
            })
        })
    }
}

/// `, through the entry for `shell`` when the entry that applied is the
/// family's and not the tool's own.
fn via(tool: &str, entry: &str) -> String {
    if tool == entry {
        String::new()
    } else {
        format!(" (an entry for `{entry}` covers `{tool}`)")
    }
}

/// A configured prefix as its words joined by single spaces, the program
/// reduced to its name (a rule for `/bin/rm` is a rule for `rm`) and lowercased.
fn rule_prefix(entry: &str) -> String {
    let mut words = entry.split_whitespace();
    let program = words
        .next()
        .map(command_words::program_name)
        .unwrap_or_default();
    std::iter::once(program)
        .chain(words)
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}

fn posix_quote(arg: &str) -> String {
    format!("'{}'", arg.replace('\'', "'\\''"))
}

fn shell_command(action: &Action) -> Option<Cow<'_, str>> {
    match action {
        Action::Shell { command, .. } | Action::ShellBg { command } => Some(Cow::Borrowed(command)),
        Action::Research {
            request: builder_core::domain::research::Request::Semantic { server, args, .. },
        } => {
            let mut parts = Vec::with_capacity(args.len() + 1);
            parts.push(posix_quote(server));
            parts.extend(args.iter().map(|arg| posix_quote(arg)));
            Some(Cow::Owned(parts.join(" ")))
        }
        _ => None,
    }
}

/// Whether `words` begin with the words of `prefix`, compared word by word, so
/// `git push` matches `git push origin` and never `git pushx`.
pub fn starts_with_words<'a>(words: impl IntoIterator<Item = &'a str>, prefix: &str) -> bool {
    starts_with(words, prefix, |word, expected| word == expected)
}

/// [`starts_with_words`] without regard to case, which is how rules match.
pub fn starts_with_words_ignoring_case<'a>(
    words: impl IntoIterator<Item = &'a str>,
    prefix: &str,
) -> bool {
    starts_with(words, prefix, str::eq_ignore_ascii_case)
}

fn starts_with<'a>(
    words: impl IntoIterator<Item = &'a str>,
    prefix: &str,
    same: fn(&str, &str) -> bool,
) -> bool {
    let mut words = words.into_iter();
    let mut any = false;
    for expected in prefix.split_whitespace() {
        any = true;
        if !words.next().is_some_and(|word| same(word, expected)) {
            return false;
        }
    }
    any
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

    fn rules(config: PermissionsConfig) -> PermissionRules {
        PermissionRules::new(&config)
    }

    fn rules_for(deny: &[&str], ask: &[&str]) -> PermissionRules {
        rules(PermissionsConfig {
            deny_shell_prefixes: deny.iter().map(|rule| (*rule).into()).collect(),
            ask_shell_prefixes: ask.iter().map(|rule| (*rule).into()).collect(),
            ..Default::default()
        })
    }

    fn deny_rm_and_push() -> PermissionRules {
        rules_for(&["rm", "git push"], &[])
    }

    fn denied(rules: &PermissionRules, command: &str) -> bool {
        matches!(rules.verdict(&shell(command)), Verdict::Deny(_))
    }

    fn asks(rules: &PermissionRules, command: &str) -> bool {
        matches!(rules.verdict(&shell(command)), Verdict::Ask(_))
    }

    fn passes(rules: &PermissionRules, command: &str) -> bool {
        rules.verdict(&shell(command)) == Verdict::Pass
    }

    /// Assert `check` of every command, naming the ones that fail together.
    fn all(commands: &[&str], check: impl Fn(&str) -> bool, what: &str) {
        let failed: Vec<&&str> = commands.iter().filter(|command| !check(command)).collect();
        assert!(failed.is_empty(), "not {what}: {failed:#?}");
    }

    /// Every way the audit found past a literal first-word match, plus the
    /// wrappers a literal match already handled.
    #[test]
    fn deny_reaches_every_way_of_spelling_the_command() {
        let rules = deny_rm_and_push();
        all(
            &[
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
                "toybox rm x",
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
                // `sudo` takes `NAME=value` words before the command.
                "sudo FOO=1 rm x",
                "sudo -E FOO=1 rm x",
                "sudo -u root FOO=1 rm x",
                // Options after `-c` and after `--` come before the string.
                "sh -c -- 'rm x'",
                "bash -c -- 'rm x'",
                "bash -xc -- 'rm x'",
                "sh -c -x 'rm x'",
                "bash -c -e 'rm x'",
                "zsh -c -- 'rm x'",
                "bash -c rm",
                "busybox sh -c 'rm x'",
                "busybox ash -c 'rm x'",
                "toybox sh -c 'rm x'",
                "ash -c 'rm x'",
                "dash -c 'rm x'",
                "nu -c 'rm x'",
                "xonsh -c 'rm x'",
                "elvish -c 'rm x'",
                // Windows spellings.
                "rm.exe x",
                "RM.EXE x",
                "/usr/bin/rm.exe x",
                "cmd /c rm x",
                "cmd /k rm x",
                "cmd /d /c rm x",
                "CMD.EXE /C rm x",
                "pwsh -Command rm x",
                "pwsh -c rm x",
                "powershell -Command \"rm x\"",
                // An alias, a trap or a variable that names a command runs it.
                "trap 'rm x' EXIT",
                "trap -- 'rm x' 0",
                "alias r=rm",
                "alias r='rm x'",
                "alias a=ls r=rm",
                "f() { rm x; }; trap f EXIT; alias g='git push'",
                // An alias given on the command line runs.
                "git -c alias.p='!rm x' p",
                "git -c alias.p=push p",
                "git -calias.p=push p",
                "git -C . -c alias.p='push --force' p",
                "git -c ALIAS.p=push p",
                // So does every git setting that names a program.
                "git -c core.fsmonitor='rm x' status",
                "git -c core.sshCommand='rm x' fetch",
                "git -c diff.external=rm diff",
                "git -c core.pager='rm x' log",
                "git -c core.editor='rm x' commit",
                "git -c credential.helper='!rm x' fetch",
                "git -c filter.x.clean='rm x' add .",
                "git -c diff.x.textconv='rm x' diff",
                "GIT_SSH_COMMAND='rm x' git fetch",
                "GIT_EXTERNAL_DIFF='rm x' git diff",
                "GIT_PAGER='rm x' git log",
                "env GIT_EDITOR='rm x' git commit",
                "sudo GIT_ASKPASS='rm x' git fetch",
                "export PAGER='rm x'",
                "BASH_ENV='rm x' bash -c true",
                // And the git subcommands that take a command.
                "git rebase -x 'rm x' main",
                "git rebase --exec 'rm x' main",
                "git rebase --exec='rm x' main",
                "git rebase -x'rm x' main",
                "git submodule foreach 'rm x'",
                "git submodule foreach --recursive rm x",
                "git bisect run rm x",
                "git difftool --extcmd=rm",
                "git difftool -x rm",
                "git filter-branch --tree-filter 'rm x' HEAD",
                "git fetch --upload-pack 'rm x' origin",
                "git clone -u 'rm x' url",
            ],
            |command| denied(&rules, command),
            "denied",
        );
    }

    /// `command` and `type` look a name up and never run it.
    #[test]
    fn looking_a_program_up_runs_nothing() {
        let rules = deny_rm_and_push();
        all(
            &[
                "command -v rm",
                "command -V rm",
                "command -pv rm",
                "command -v git >/dev/null || echo missing",
                "type rm",
                "which rm",
                "hash rm",
                "whereis rm",
                "man rm",
                "man git-push",
                "less rm",
                "vim rm",
                "vi rm",
                "tar -xf a.tar rm",
            ],
            |command| passes(&rules, command),
            "passed",
        );
        // `command` without a lookup flag still runs it.
        assert!(denied(&rules, "command -p rm x"));
    }

    #[test]
    fn a_command_named_by_an_expansion_asks_whenever_a_rule_exists() {
        let rules = deny_rm_and_push();
        all(
            &[
                "x=r; y=m; $x$y a",
                "r${u}m x",
                "$(echo rm) x",
                "`echo rm` x",
                "$HOME/bin/tool",
                "$CC -o x y.c",
                "\"$CARGO\" test",
                "exec $SHELL",
                "/bin/r? x",
            ],
            |command| asks(&rules, command),
            "asked",
        );
        // Decoded, it is statically `rm`, so it is refused and not just asked.
        all(
            &[
                "$'\\x72m' a",
                "$'\\162\\155' a",
                "$'r\\x6d' a",
                "\"r\"\"m\" a",
                "\\rm a",
                "r\\m a",
            ],
            |command| denied(&rules, command),
            "denied",
        );
        // No rule, nothing is resolved or asked.
        let none = rules_for(&[], &[]);
        assert!(passes(&none, "$HOME/bin/tool"));
        assert!(passes(&none, "$'\\x72m' a"));
    }

    /// One row per launcher the tables once missed: each runs `rm`, so with
    /// `rm` denied each is refused (a wrapper the resolver sees through) or put
    /// to the user (a launcher it cannot see through).
    #[test]
    fn every_launcher_gap_is_covered() {
        let rules = deny_rm_and_push();
        let refused = |line: &str| denied(&rules, line);
        let asked = |line: &str| asks(&rules, line) || denied(&rules, line);
        for line in [
            "xcrun rm x",
            "xcrun --sdk macosx rm x",
            "gxargs rm",
            "genv rm x",
            "gtimeout 5 rm x",
            "gnice rm x",
            "gnohup rm x",
            "gstdbuf -o0 rm x",
            "gfind . -exec rm {} ;",
        ] {
            assert!(refused(line), "{line} was not refused");
        }
        for line in [
            "rg --pre rm foo",
            "rg --pre=rm foo",
            "scp -S rm a b:",
            "nc -e rm h 1",
            "nc -c rm h 1",
            "ncat --exec rm h 1",
            "zip -T -TT 'rm #' a b",
            "zip --unzip-command 'rm #' a b",
            "less +!rm x",
            "nano -s rm x",
            "deno eval 'Deno.run({cmd:[\"rm\"]})'",
            "deno run x.ts rm",
            "bun -e 'rm'",
            "bun run rm",
            "tsx -e 'rm'",
            "hash -p /bin/rm r",
            // Already covered before, kept so a table edit cannot lose them.
            "ssh -o ProxyCommand='rm x' h",
            "git -c core.sshCommand=rm fetch",
            "git -c alias.x='!rm' x",
            "rsync -e rm a b:",
            "rsync --rsync-path rm a b:",
            "tar --to-command rm -xf a.tar",
            "tar --use-compress-program rm -xf a.tar",
        ] {
            assert!(asked(line), "{line} did not ask");
        }
    }

    #[test]
    fn inline_code_that_starts_commands_asks_whenever_a_rule_exists() {
        let rules = deny_rm_and_push();
        all(
            &[
                "awk 'BEGIN{system(\"r\" \"m x\")}'",
                "gawk 'BEGIN { \"ls\" | getline }'",
                "awk '{print | \"sh\"}' f",
                "sed -e '1e echo hi' f",
                "sed 's/a/b/e' f",
                "gsed '1,3{e id\n}' f",
                "sed -n '/x/e id' f",
                "make -f - all",
                "make -f /dev/stdin",
                "make --file=- all",
                "gmake -sf - all",
            ],
            |command| asks(&rules, command),
            "asked",
        );
        all(
            &[
                "awk '{print $1}' f",
                "awk -F'|' '{print $1}' f",
                "awk -F '|' '{print $1}' f",
                "awk '$1 > 1 || $2 < 3' f",
                "sed 's/a/b/g' f",
                "sed -n '/exit/p' f",
                "sed 's/e/E/' f",
                "make -f Makefile all",
                "make test",
                "bash script.sh",
                "python x.py",
            ],
            |command| passes(&rules, command),
            "passed",
        );
    }

    /// The program is not on the line, so these ask when the line names a
    /// program a rule is about, and never refuse: what runs is unknown.
    #[test]
    fn what_cannot_be_resolved_asks_when_the_line_names_a_ruled_program() {
        let rules = deny_rm_and_push();
        all(
            &[
                "X=rm; $X x",
                "$(echo rm) x",
                "`echo rm` x",
                "eval 'rm x'",
                "echo rm | sh",
                "cat <<EOF | bash\nrm x\nEOF",
                "git --unknown-flag push",
                "sh -- script.sh rm",
                "bash -x script.sh rm",
                "sh -c -- $X rm",
                "source env.sh rm",
                // The command is fed to a wrapper or a shell on standard input.
                "echo rm | xargs env",
                "echo rm | xargs nice",
                "echo rm | xargs nohup",
                "echo rm | xargs time",
                "echo rm | xargs command",
                "echo rm | xargs busybox",
                "echo rm | xargs sudo",
                "echo 5 rm | xargs timeout",
                "echo rm | xargs xargs",
                "echo \"rm x\" | xargs -I% sh -c '%'",
                "echo \"rm x\" | xargs -I@ env @",
                "echo \"rm x\" | xargs -I@ nice @",
                "echo \"rm x\" | xargs -I@ sudo @",
                "echo \"rm x\" | xargs -I@ time @",
                "echo \"rm x\" | xargs -I@ command @",
                "echo \"rm x\" | xargs -I@ timeout 5 @",
                "echo \"rm x\" | xargs -I{} {}",
                // Code given to an interpreter.
                "python3 -c 'import os; os.system(\"rm x\")'",
                "python -c 'import subprocess; subprocess.run([\"git\", \"push\"])'",
                "python3.12 -c 'import os; os.system(\"rm x\")'",
                "perl -e 'system(\"rm x\")'",
                "perl -ne 'system(\"rm x\")'",
                "ruby -e 'system \"rm x\"'",
                "node -e 'require(\"child_process\").execSync(\"rm x\")'",
                "node -p 'require(\"child_process\").execSync(\"rm x\")'",
                "php -r 'system(\"rm x\");'",
                "lua -e 'os.execute(\"rm x\")'",
                // An editor, pager, debugger or transport given a command.
                "man -P 'rm x' ls",
                "man --pager='rm x' ls",
                "vim -c '!rm x'",
                "vim +'!rm x' f",
                "nvim --cmd '!rm x'",
                "gdb -ex 'shell rm x'",
                "emacs --eval '(shell-command \"rm x\")'",
                "rsync -e 'rm x' a b",
                "tar --to-command='rm x' -xf a.tar",
                "tar -I 'rm x' -xf a.tar",
                "tar --checkpoint-action=exec='rm x' -cf a.tar .",
                // Commands read from standard input.
                "echo rm x | at now",
                "echo rm x | batch",
                "echo '!rm x' | ed",
                "echo 'rm x' | crontab -",
                // Package managers that run a program they are given.
                "npm exec rm x",
                "npm x rm",
                "pnpm exec rm x",
                "pnpm dlx rm",
                "yarn dlx rm",
                "yarn exec rm x",
                // Git settings the line does not give.
                "git -c core.pager=$P log rm",
                "git --config-env=core.pager=P log rm",
                "git -c protocol.ext.allow=always clone 'ext::rm x'",
                "git clone 'ext::rm x' y",
            ],
            |command| asks(&rules, command),
            "asked",
        );
    }

    /// Every launcher whose options are not parsed.
    #[test]
    fn a_launcher_that_could_start_a_ruled_command_asks() {
        let rules = deny_rm_and_push();
        all(
            &[
                "coproc rm x",
                "coproc NAME rm x",
                "coproc { rm x; }",
                "taskset 1 rm x",
                "taskset -c 0,1 rm x",
                "unbuffer rm x",
                "setarch x86_64 rm x",
                "numactl -N 0 rm x",
                "pkexec rm x",
                "runuser -u root rm x",
                "systemd-run rm x",
                "systemd-run --user git push",
                "caffeinate rm x",
                "arch -x86_64 rm x",
                "proxychains rm x",
                "proxychains4 -q rm x",
                "tsocks rm x",
                "torify rm x",
                "tmux new 'rm x'",
                "tmux new-session -d \"git push origin\"",
                "screen rm x",
                "dtach -n /tmp/s rm x",
                "sg grp -c 'rm x'",
                "mise exec -- rm x",
                "asdf exec rm x",
                "direnv exec . rm x",
                "uv run rm x",
                "uvx rm x",
                "poetry run rm x",
                "pipenv run rm x",
                "bundle exec rm x",
                "rustup run stable rm x",
                "npx rm x",
                "nix develop -c rm x",
                "nix-shell --run 'rm x'",
                "taskset 1 sudo rm x",
                "taskset 1 sh -c 'rm x'",
            ],
            |command| asks(&rules, command),
            "asked",
        );
    }

    /// A line that names no ruled program is left alone, whatever it cannot
    /// resolve: that is what keeps an ordinary workflow usable.
    #[test]
    fn what_cannot_be_resolved_is_left_alone_when_no_rule_is_named() {
        let rules = deny_rm_and_push();
        all(
            &[
                "git status",
                "ls -la",
                "echo rm",
                "grep rm file",
                "cargo test",
                "echo 'rm x'",
                "sh -c 'ls'",
                "git commit -m 'a message'",
                "git -C . status",
                "git -c user.name=x commit",
                "git --no-pager log",
                "sudo FOO=1 ls",
                "sh -c -- 'ls'",
                "bash -xc -- 'ls'",
                "busybox ash -c 'ls'",
                "git -c alias.p=status status",
                // Opaque, and naming nothing a rule is about. (A command
                // named by an expansion is blind, and asks.)
                "sh script.sh",
                "bash scripts/test.sh",
                "source .venv/bin/activate && pytest",
                ". ./env.sh && make",
                "eval \"$(direnv export bash)\"",
                "uv run pytest",
                "poetry run pytest -x",
                "bundle exec rspec",
                "tmux new 'cargo test'",
                "taskset 1 ls",
                "man ls",
                "man bash",
                "vim file.txt",
                "nix develop -c cargo test",
                "python3 -c 'print(1)'",
                "python3 script.py",
                "python -m pytest",
                "node app.js",
                "perl script.pl",
                "npm install",
                "npm exec vitest",
                "echo ls | xargs env",
                "xargs -I% sh -c 'echo %'",
                "trap 'echo bye' EXIT",
                "alias ll='ls -la'",
                "git rebase -i main",
            ],
            |command| passes(&rules, command),
            "passed",
        );
    }

    /// An unknown program in the subcommand position of git is an alias or an
    /// external `git-foo`; an expansion there is anything. With a rule for the
    /// program (or any word of the line naming one) they ask.
    #[test]
    fn a_subcommand_that_may_be_an_alias_or_an_expansion_asks_when_a_rule_names_the_program() {
        let rules = rules_for(
            &["git push", "cargo publish", "npm publish", "kubectl delete"],
            &[],
        );
        all(
            &[
                "git ci",
                "git pushx",
                "git p",
                "git -C . co",
                "sudo git ci",
                "git -c alias.p=status p",
                "git --config-env=alias.p=VAR p",
                "X=push; git $X",
                "git $(echo push)",
                "git `echo push`",
                "git ${SUB}",
                "git \"$SUB\" origin",
                "x=-C; git $x . push",
                "git \"$(echo -C)\" . push",
                "git -C . $X",
                "git pu*",
                "sudo git $X",
                "cargo $X",
                "cargo +nightly $X",
                "npm $X publish",
                "npm --silent $X",
                "kubectl $X delete",
                "kubectl -n prod $X",
            ],
            |command| asks(&rules, command),
            "asked",
        );
        // Not the subcommand, or a program no rule names.
        let rules = rules_for(&["git push", "rm"], &[]);
        all(
            &[
                "git -C $X status",
                "git commit -m \"$MSG\"",
                "git log $REF",
                "cargo $X",
                "npm $X publish",
            ],
            |command| passes(&rules, command),
            "passed",
        );
        let no_git_rule = rules_for(&["rm"], &[]);
        all(
            &["git ci", "git $X", "git pushx"],
            |command| passes(&no_git_rule, command),
            "passed without a git rule",
        );
    }

    /// git has no `contacts` command, so `git contacts` is an alias or an
    /// external `git-contacts`, and `alias.contacts = push --force` would push
    /// behind a `git push` rule.
    #[test]
    fn a_git_word_git_does_not_ship_asks_under_a_rule_for_git() {
        let rules = rules_for(&["git push"], &[]);
        all(
            &["git contacts", "git contacts --force", "sudo git contacts"],
            |command| asks(&rules, command),
            "asked",
        );
    }

    /// The git subcommand names the resolver treats as built in are the ones
    /// this machine's git has, when it has one.
    #[test]
    fn the_known_git_subcommands_cover_this_gits_own() {
        let Ok(output) = std::process::Command::new("git")
            .args(["--list-cmds=main,nohelpers"])
            .output()
        else {
            return;
        };
        if !output.status.success() {
            return;
        }
        let missing: Vec<String> = String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter(|name| !command_words::is_git_subcommand(name))
            .map(str::to_owned)
            .collect();
        assert!(
            missing.is_empty(),
            "add to GIT_SUBCOMMANDS in command_words.rs: {missing:?}"
        );
    }

    /// What a rule cannot be expected to catch, and is documented as not
    /// caught: the program runs something this line does not state. A fix for
    /// one of these would be a new feature; the test only stops it being
    /// forgotten that they pass. Everything the resolver can see is in the
    /// tables above and not here.
    #[test]
    fn unfixable_limits_pass() {
        let rules = rules_for(
            &[
                "rm",
                "git push",
                "gh pr merge",
                "pnpm publish",
                "yarn publish",
                "docker push",
                "git remote add",
                "pip install",
            ],
            &[],
        );
        all(
            &[
                // A synonym of a subcommand the rule does not spell.
                "gh pr -R x merge",
                "pnpm recursive publish",
                "yarn npm publish",
                "docker image push",
                "pip3 install x",
                "python -m pip install x",
                // An expansion after the subcommand, where a rule names more words.
                "git remote $X",
                "gh pr $X",
                // What a program does with an option or a flag is its own.
                "find . -name x -delete",
                "git clean -fd",
                // Programs that run what they are given in their own way.
                "xargs -a list.txt echo",
                // Aliases and functions defined elsewhere, and scripts.
                "ll",
                "myfunc",
                "./script.sh",
                "make clean",
                "npm run clean",
                // A name that is not the program: a path component, a local
                // script of that name, another volume's `rm`.
                "ls rm.d",
                "echo hi # rm x",
            ],
            |command| passes(&rules, command),
            "passed",
        );
    }

    #[test]
    fn without_a_shell_rule_nothing_is_resolved_or_asked() {
        let rules = rules(PermissionsConfig::default());
        all(
            &["$X x", "eval 'rm x'", "echo rm | sh", "rm -rf x"],
            |command| passes(&rules, command),
            "passed",
        );
    }

    #[test]
    fn case_is_always_ignored_in_program_names_and_rules() {
        let rules = rules_for(&["RM", "Git Push"], &[]);
        all(
            &["RM x", "rm x", "Rm x", "sudo RM x", "GIT push", "git PUSH"],
            |command| denied(&rules, command),
            "denied",
        );
    }

    #[test]
    fn a_rule_written_with_a_path_is_a_rule_for_the_program() {
        let rules = rules_for(&["/bin/rm"], &[]);
        assert!(denied(&rules, "rm x"));
        assert!(denied(&rules, "/usr/bin/rm x"));
        assert!(denied(&rules_for(&["rm.exe"], &[]), "rm x"));
    }

    #[test]
    fn deny_outranks_ask() {
        let rules = rules(PermissionsConfig {
            deny_shell_prefixes: vec!["rm".into()],
            ask_shell_prefixes: vec!["rm".into()],
            deny_tools: vec!["write_file".into()],
            ask_tools: vec!["write_file".into()],
            ..Default::default()
        });
        assert!(denied(&rules, "rm x"));
        let write = Action::WriteFile {
            path: "a".into(),
            content: String::new(),
        };
        assert!(matches!(rules.verdict(&write), Verdict::Deny(_)));
    }

    #[test]
    fn ask_rules_match_tools_and_commands_the_same_way() {
        let rules = rules(PermissionsConfig {
            ask_shell_prefixes: vec!["git push".into()],
            ask_tools: vec!["Write_File".into()],
            ..Default::default()
        });
        assert!(asks(&rules, "git -C . push"));
        assert!(asks(&rules, "sudo git push"));
        assert!(passes(&rules, "git status"));
        let write = Action::WriteFile {
            path: "a".into(),
            content: String::new(),
        };
        assert!(matches!(rules.verdict(&write), Verdict::Ask(_)));
        let edit = Action::EditFile {
            path: "a".into(),
            old: "a".into(),
            new: "b".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        assert_eq!(rules.verdict(&edit), Verdict::Pass);
    }

    #[test]
    fn a_denied_tool_is_refused_whatever_its_risk() {
        let rules = rules(PermissionsConfig {
            deny_tools: vec!["read_file".into()],
            ..Default::default()
        });
        let read = Action::ReadFile {
            path: "a".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        };
        assert!(matches!(rules.verdict(&read), Verdict::Deny(_)));
    }

    /// `shell_bg` runs what `shell` runs, so an entry for `shell` covers both
    /// and an entry for `shell_bg` only itself.
    #[test]
    fn an_entry_for_shell_covers_shell_bg() {
        let background = Action::ShellBg {
            command: "true".into(),
        };
        let foreground = shell("true");
        for (config, covered) in [
            (
                PermissionsConfig {
                    deny_tools: vec!["shell".into()],
                    ..Default::default()
                },
                true,
            ),
            (
                PermissionsConfig {
                    deny_tools: vec!["shell_bg".into()],
                    ..Default::default()
                },
                false,
            ),
        ] {
            let rules = rules(config);
            assert!(matches!(rules.verdict(&background), Verdict::Deny(_)));
            assert_eq!(
                matches!(rules.verdict(&foreground), Verdict::Deny(_)),
                covered
            );
        }
        let asking = rules(PermissionsConfig {
            ask_tools: vec!["shell".into()],
            ..Default::default()
        });
        assert!(
            matches!(asking.verdict(&background), Verdict::Ask(reason) if reason.contains("covers `shell_bg`"))
        );
    }

    /// The reason names the rule that matched, or what could not be seen through.
    #[test]
    fn a_verdict_says_why() {
        let rules = rules(PermissionsConfig {
            deny_shell_prefixes: vec!["rm".into()],
            ask_shell_prefixes: vec!["git commit".into()],
            ask_tools: vec!["write_file".into()],
            ..Default::default()
        });
        let reason = |command: &str| match rules.verdict(&shell(command)) {
            Verdict::Ask(reason) | Verdict::Deny(reason) => reason,
            Verdict::Pass => String::new(),
        };
        assert!(reason("rm x").contains("deny_shell_prefixes entry `rm`"));
        assert!(reason("git commit -m x").contains("ask_shell_prefixes entry `git commit`"));
        let opaque = reason("eval 'rm x'");
        assert!(
            opaque.contains("could not see through `eval`") && opaque.contains("names `rm`"),
            "{opaque}"
        );
        let write = Action::WriteFile {
            path: "a".into(),
            content: String::new(),
        };
        assert!(
            matches!(rules.verdict(&write), Verdict::Ask(reason) if reason.contains("ask_tools"))
        );
    }

    #[test]
    fn word_prefixes_match_whole_words_only() {
        assert!(starts_with_words(["git", "push", "x"], "git push"));
        assert!(!starts_with_words(["git", "pushx"], "git push"));
        assert!(!starts_with_words(["git"], "git push"));
        assert!(!starts_with_words(["git"], "  "));
        assert!(!starts_with_words(["GIT", "Push"], "git push"));
        assert!(starts_with_words_ignoring_case(["GIT", "Push"], "git push"));
    }

    #[test]
    fn only_a_yes_is_an_approval() {
        assert!(UserApproval::from_answer(true).is_some());
        assert!(UserApproval::from_answer(false).is_none());
    }

    #[test]
    fn research_semantic_cannot_bypass_shell_tool_or_command_rules() {
        let semantic = |server: &str, args: &[&str]| Action::Research {
            request: builder_core::domain::research::Request::Semantic {
                server: server.into(),
                args: args.iter().map(|s| (*s).into()).collect(),
                path: "src/lib.rs".into(),
                line: 0,
                character: 0,
                feature: builder_core::domain::research::SymbolFeature::Definition,
            },
        };

        // `deny_tools = ["shell"]` covers `research(semantic)`.
        let deny_shell_tool = rules(PermissionsConfig {
            deny_tools: vec!["shell".into()],
            ..Default::default()
        });
        assert!(matches!(
            deny_shell_tool.verdict(&semantic("sh", &["-c", "echo hi"])),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            deny_shell_tool.verdict(&semantic("rust-analyzer", &[])),
            Verdict::Deny(_)
        ));

        // `ask_tools = ["shell"]` asks on `research(semantic)`.
        let ask_shell_tool = rules(PermissionsConfig {
            ask_tools: vec!["shell".into()],
            ..Default::default()
        });
        assert!(matches!(
            ask_shell_tool.verdict(&semantic("rust-analyzer", &[])),
            Verdict::Ask(_)
        ));

        // `deny_shell_prefixes` catches `sh -c 'rm -rf .'` and `git push` via `semantic`.
        let deny_cmds = deny_rm_and_push();
        assert!(matches!(
            deny_cmds.verdict(&semantic("sh", &["-c", "rm -rf ."])),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            deny_cmds.verdict(&semantic("/bin/bash", &["-c", "git push --force"])),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            deny_cmds.verdict(&semantic(r"C:\bin\rm.exe", &["-rf", "x"])),
            Verdict::Deny(_)
        ));
        // An ordinary language server passes unrelated shell command rules.
        assert_eq!(
            deny_cmds.verdict(&semantic("rust-analyzer", &[])),
            Verdict::Pass
        );
    }

    #[test]
    fn git_config_env_space_exec_path_and_clone_config_are_enforced_by_rules() {
        let rules = deny_rm_and_push();
        assert!(asks(&rules, "git --config-env core.pager=P log rm"));
        assert!(asks(&rules, "git --exec-path=/tmp/evil status"));
        assert!(asks(&rules, "git --exec-path /tmp/evil status"));
        assert!(denied(&rules, "git --exec-path=/tmp/evil push"));
        assert!(denied(
            &rules,
            "git clone -c core.sshCommand='rm x' https://example.com/repo"
        ));
        assert!(denied(
            &rules,
            "git clone --config=core.fsmonitor='rm x' https://example.com/repo"
        ));
        assert!(denied(&rules, r#""C:\bin\rm.exe" x"#));
    }

    #[test]
    fn path_scoped_file_rules_match_globs_and_respect_tool_families() {
        let rules = rules(PermissionsConfig {
            deny_tools: vec!["Read(.env*)".into(), "Write(secrets/**)".into()],
            ask_tools: vec!["Edit(src/**)".into(), "Write(docs/*.md)".into()],
            ..Default::default()
        });

        let read = |path: &str| Action::ReadFile {
            path: path.into(),
            start_line: None,
            end_line: None,
            hashline: false,
        };
        let write = |path: &str| Action::WriteFile {
            path: path.into(),
            content: String::new(),
        };
        let edit = |path: &str| Action::EditFile {
            path: path.into(),
            old: "a".into(),
            new: "b".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        let multi = |path: &str| Action::MultiEdit {
            path: path.into(),
            edits: Vec::new(),
        };
        let patch = |path: &str| Action::ApplyPatch {
            path: path.into(),
            patch: None,
            edits: None,
        };

        assert!(matches!(rules.verdict(&read(".env")), Verdict::Deny(_)));
        assert!(matches!(
            rules.verdict(&read("./.env.local")),
            Verdict::Deny(_)
        ));
        assert_eq!(rules.verdict(&read("src/lib.rs")), Verdict::Pass);

        assert!(matches!(
            rules.verdict(&write("secrets/prod/key.pem")),
            Verdict::Deny(_)
        ));
        assert!(matches!(
            rules.verdict(&write("docs/guide.md")),
            Verdict::Ask(_)
        ));
        // `*` does not cross `/` with literal_separator(true).
        assert_eq!(rules.verdict(&write("docs/nested/guide.md")), Verdict::Pass);

        // `Edit(src/**)` covers edit_file, multi_edit, and apply_patch, but not write_file.
        assert!(matches!(
            rules.verdict(&edit("src/lib.rs")),
            Verdict::Ask(_)
        ));
        assert!(matches!(
            rules.verdict(&multi("src/a/b.rs")),
            Verdict::Ask(_)
        ));
        assert!(matches!(
            rules.verdict(&patch("src/main.rs")),
            Verdict::Ask(_)
        ));
        assert_eq!(rules.verdict(&write("src/lib.rs")), Verdict::Pass);
        assert_eq!(rules.verdict(&edit("tests/lib.rs")), Verdict::Pass);
    }

    #[cfg(unix)]
    #[test]
    fn path_scoped_file_rules_canonicalize_symlinks_against_workspace_root() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join(".env.production"), "SECRET=1").unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::os::unix::fs::symlink(
            ws.path().join(".env.production"),
            ws.path().join("innocent.txt"),
        )
        .unwrap();

        let rules = PermissionRules::new(&PermissionsConfig {
            deny_tools: vec!["Read(.env*)".into()],
            ..Default::default()
        })
        .with_workspace_root(ws.path().to_path_buf());

        let symlink_read = Action::ReadFile {
            path: "innocent.txt".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        };
        assert!(
            matches!(rules.verdict(&symlink_read), Verdict::Deny(reason) if reason.contains("Read(.env*)")),
            "symlink to .env.production must still be denied by Read(.env*)"
        );

        let traversal_read = Action::ReadFile {
            path: "src/../.env.production".into(),
            start_line: None,
            end_line: None,
            hashline: false,
        };
        assert!(matches!(rules.verdict(&traversal_read), Verdict::Deny(_)));
    }

    #[test]
    fn mcp_wildcard_rules_match_servers_and_tool_prefixes() {
        let rules = rules(PermissionsConfig {
            deny_tools: vec!["mcp__github__delete_*".into(), "mcp__prod__*".into()],
            ask_tools: vec!["mcp__github__*".into()],
            ..Default::default()
        });
        let mcp = |name: &str| Action::McpTool {
            name: name.into(),
            arguments: serde_json::json!({}),
        };

        // Deny outranks ask on overlapping github patterns.
        assert!(matches!(
            rules.verdict(&mcp("mcp__github__delete_repo")),
            Verdict::Deny(r) if r.contains("mcp__github__delete_*")
        ));
        assert!(matches!(
            rules.verdict(&mcp("mcp__github__create_issue")),
            Verdict::Ask(r) if r.contains("mcp__github__*")
        ));
        assert!(matches!(
            rules.verdict(&mcp("mcp__prod__restart")),
            Verdict::Deny(r) if r.contains("mcp__prod__*")
        ));
        assert_eq!(rules.verdict(&mcp("mcp__docs__search")), Verdict::Pass);

        // `mcp__*` matches any MCP server/tool.
        let deny_all_mcp = PermissionRules::new(&PermissionsConfig {
            deny_tools: vec!["mcp__*".into()],
            ..Default::default()
        });
        assert!(matches!(
            deny_all_mcp.verdict(&mcp("mcp__docs__search")),
            Verdict::Deny(_)
        ));
        assert_eq!(deny_all_mcp.verdict(&shell("echo hi")), Verdict::Pass);
    }
}
