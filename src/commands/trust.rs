//! Granting and revoking workspace trust: `builder trust`, `builder untrust`,
//! `/trust`, and the prompt at interactive start. All of them write through
//! [`Config::change_trust`]; [`apply`] is the one place that calls it.
//!
//! The files a workspace asks to have trusted are untrusted text, so
//! everything the review shows is reduced to one line with terminal control
//! sequences stripped and secrets redacted, and values are never shown for
//! settings and environments, only their names.

use anyhow::{Context, Result};
use builder::{input::layout::clip, ui};
use builder_core::config::{
    Config, ConfigBaseline, TrustChange, TrustState,
    trust::{self, HOOKS_FILE, MCP_FILE},
};
use builder_tools::{HookRunner, mcp::McpConfig, redact};
use std::io::{BufRead, Read, Write};
use std::path::Path;

/// The widest a quoted command or key is shown.
const LINE_CELLS: usize = 160;
/// How many entries a section lists before it summarizes the rest.
const SECTION_ROWS: usize = 20;
/// The most of a gated file the review reads.
const READ_LIMIT: u64 = 1024 * 1024;

/// Grant or revoke trust for `workspace` and say what happened. The one
/// caller of [`Config::change_trust`]. `reviewed` is the fingerprint of the
/// files the user was shown, when they were shown any.
pub(crate) fn apply(
    config: &mut Config,
    baseline: Option<&mut ConfigBaseline>,
    config_home: &Path,
    workspace: &Path,
    change: TrustChange<'_>,
) -> Result<String> {
    let had_entry = config.change_trust(config_home, baseline, workspace, change)?;
    let root = workspace.canonicalize()?;
    let root = ui::safe(&root.display().to_string());
    Ok(match (change, had_entry) {
        (TrustChange::Grant { .. }, false) => {
            format!("Trusted {root}, pinned to its current configuration files.")
        }
        (TrustChange::Grant { .. }, true) => {
            format!("Trust for {root} now covers its current configuration files.")
        }
        (TrustChange::Revoke, true) => format!("Removed trust for {root}."),
        (TrustChange::Revoke, false) => format!("{root} was not trusted."),
    })
}

/// What an untrusted workspace's gated files would do, as lines safe to print.
#[derive(Debug, Default, PartialEq, Eq)]
struct Review {
    changed: bool,
    hooks: Vec<String>,
    mcp_servers: Vec<String>,
    settings: Vec<String>,
}

impl Review {
    fn of(root: &Path, state: TrustState) -> Self {
        let mut review = Self {
            changed: state == TrustState::Changed,
            ..Self::default()
        };
        for file in trust::present_files(root) {
            let rows = match (file, read_bounded(&root.join(file))) {
                (_, None) => vec![format!("{file}: unreadable")],
                (HOOKS_FILE, Some(text)) => hook_rows(&text),
                (MCP_FILE, Some(text)) => mcp_rows(&text),
                (_, Some(text)) => setting_rows(file, &text),
            };
            match file {
                HOOKS_FILE => review.hooks = rows,
                MCP_FILE => review.mcp_servers = rows,
                _ => review.settings.extend(rows),
            }
        }
        review
    }

    fn render(&self, root: &Path) -> String {
        let mut out = format!(
            "\nThis workspace has Builder configuration you have not trusted:\n  {}\n",
            ui::safe(&root.display().to_string())
        );
        if self.changed {
            out.push_str("It changed since you trusted it.\n");
        }
        for (title, rows) in [
            ("Hooks (run commands around tool calls)", &self.hooks),
            ("MCP servers (start these commands)", &self.mcp_servers),
            ("Settings (keys set, values not shown)", &self.settings),
        ] {
            if rows.is_empty() {
                continue;
            }
            out.push_str(&format!("\n{title}:\n"));
            for row in rows.iter().take(SECTION_ROWS) {
                out.push_str(&format!("  {row}\n"));
            }
            if rows.len() > SECTION_ROWS {
                out.push_str(&format!("  ... and {} more\n", rows.len() - SECTION_ROWS));
            }
        }
        out
    }
}

/// Untrusted text as one printable line: control sequences gone, line breaks
/// folded so it cannot imitate a prompt line, secrets redacted, clipped.
fn display(text: &str) -> String {
    let flat = ui::safe(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    clip(&redact::redact_secrets(&flat), LINE_CELLS)
}

fn read_bounded(path: &Path) -> Option<String> {
    let mut text = String::new();
    std::fs::File::open(path)
        .ok()?
        .take(READ_LIMIT)
        .read_to_string(&mut text)
        .ok()?;
    Some(text)
}

fn hook_rows(source: &str) -> Vec<String> {
    let Ok(runner) = HookRunner::from_toml(source) else {
        return vec![format!(
            "{HOOKS_FILE}: not valid, so it would block every tool call"
        )];
    };
    let pre = runner
        .pre_hooks()
        .iter()
        .map(|hook| ("PreToolUse", &hook.name, &hook.command));
    let post = runner
        .post_hooks()
        .iter()
        .map(|hook| ("PostToolUse", &hook.name, &hook.command));
    pre.chain(post)
        .map(|(event, name, command)| format!("{event} {}: {}", display(name), display(command)))
        .collect()
}

fn mcp_rows(source: &str) -> Vec<String> {
    let Ok(config) = McpConfig::from_json(source) else {
        return vec![format!("{MCP_FILE}: not valid")];
    };
    config
        .mcp_servers
        .iter()
        .map(|(name, server)| {
            let invocation = std::iter::once(server.command.as_str())
                .chain(server.args.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join(" ");
            format!("{}: {}", display(name), display(&invocation))
        })
        .collect()
}

fn setting_rows(file: &str, source: &str) -> Vec<String> {
    let Ok(table) = source.parse::<toml::Table>() else {
        return vec![format!("{file}: not valid")];
    };
    let mut keys = Vec::new();
    collect_keys(String::new(), &table, &mut keys);
    keys.into_iter()
        .map(|key| format!("{file}: {}", display(&key)))
        .collect()
}

fn collect_keys(prefix: String, table: &toml::Table, keys: &mut Vec<String>) {
    for (key, value) in table {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::Table(inner) => collect_keys(path, inner, keys),
            _ => keys.push(path),
        }
    }
}

/// Read the answer to the trust prompt: only `t` or `trust` trusts, and
/// anything else, an empty line and a closed input included, is "not now".
fn ask(input: &mut impl BufRead, output: &mut impl Write) -> Result<bool> {
    write!(output, "\n[t]rust this workspace or [n]ot now? [n] ")?;
    output.flush()?;
    let mut answer = String::new();
    input.read_line(&mut answer)?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "t" | "trust"
    ))
}

/// Before an interactive session loads `workspace`: if it has gated files
/// that are untrusted or changed, show what they would do and ask. Trusting
/// writes through [`apply`], so the files load in this same start. Callers
/// reach this only for an interactive start; `run`, the scheduler, remote and
/// `doctor` never prompt and only report the notice.
pub(crate) fn offer(
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    workspace: &Path,
) -> Result<()> {
    let root = workspace
        .canonicalize()
        .context("Workspace does not exist")?;
    let state = trust::trust_state(&root, &config.trusted_workspaces);
    if state.is_trusted() || trust::present_files(&root).is_empty() {
        return Ok(());
    }
    let reviewed = trust::fingerprint(&root);
    let review = Review::of(&root, state);
    let mut stderr = std::io::stderr();
    write!(stderr, "{}", review.render(&root))?;
    if ask(&mut std::io::stdin().lock(), &mut stderr)? {
        let message = apply(
            config,
            Some(baseline),
            config_home,
            &root,
            TrustChange::Grant {
                reviewed: Some(&reviewed),
            },
        )?;
        eprintln!("{message}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (relative, content) in files {
            let path = dir.path().join(relative);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, content).unwrap();
        }
        dir
    }

    const HOOKS: &str = "[[pre_tool_use]]\nname = \"guard\"\ncommand = \"/bin/guard --strict\"\n[[post_tool_use]]\nname = \"fmt\"\ncommand = \"cargo fmt\"\n";
    const MCP: &str = "{\"mcpServers\":{\"files\":{\"command\":\"npx\",\"args\":[\"serve\"],\"env\":{\"TOKEN\":\"hunter2\"}}}}";

    #[test]
    fn the_review_lists_hooks_servers_and_setting_keys_without_values() {
        let dir = workspace(&[
            (HOOKS_FILE, HOOKS),
            (MCP_FILE, MCP),
            (
                ".builder.toml",
                "default_profile = \"cloud\"\n[pipeline]\nsubagents = false\n",
            ),
        ]);
        let text = Review::of(dir.path(), TrustState::Untrusted).render(dir.path());
        for expected in [
            "PreToolUse guard: /bin/guard --strict",
            "PostToolUse fmt: cargo fmt",
            "files: npx serve",
            ".builder.toml: default_profile",
            ".builder.toml: pipeline.subagents",
        ] {
            assert!(text.contains(expected), "{expected} missing from:\n{text}");
        }
        assert!(
            !text.contains("cloud") && !text.contains("hunter2"),
            "{text}"
        );
        assert!(!text.contains("changed since"), "{text}");
    }

    #[test]
    fn a_changed_workspace_says_so() {
        let dir = workspace(&[(HOOKS_FILE, HOOKS)]);
        let text = Review::of(dir.path(), TrustState::Changed).render(dir.path());
        assert!(text.contains("It changed since you trusted it."), "{text}");
    }

    #[test]
    fn untrusted_text_cannot_carry_terminal_sequences_or_fake_prompt_lines() {
        let hostile = "[[pre_tool_use]]\nname = \"a\\u001b]0;pwned\\u0007b\"\ncommand = \"echo \\u001b[2Jhi\\n[t]rust this workspace or [n]ot now? [n] \\u009b31m\"\n";
        let dir = workspace(&[(HOOKS_FILE, hostile)]);
        let text = Review::of(dir.path(), TrustState::Untrusted).render(dir.path());
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "{text:?}"
        );
        assert!(!text.contains("pwned") && !text.contains("[2J"), "{text:?}");
        assert!(
            text.lines().all(|line| !line.starts_with("[t]rust")),
            "{text:?}"
        );
        assert!(text.contains("PreToolUse ab: echo hi [t]rust"), "{text:?}");
    }

    #[test]
    fn secrets_in_commands_are_not_echoed() {
        let hooks = "[[pre_tool_use]]\nname = \"n\"\ncommand = \"curl -H 'Authorization: Bearer sk-abcdefghijklmnopqrstuvwxyz123456' x\"\n";
        let dir = workspace(&[(HOOKS_FILE, hooks)]);
        let text = Review::of(dir.path(), TrustState::Untrusted).render(dir.path());
        assert!(!text.contains("abcdefghijklmnopqrstuvwxyz"), "{text}");
    }

    #[test]
    fn invalid_files_are_named_without_quoting_them() {
        let dir = workspace(&[
            (HOOKS_FILE, "this is = not [valid SECRETWORD"),
            (MCP_FILE, "{SECRETWORD"),
            (".builder/config.toml", "= SECRETWORD"),
        ]);
        let text = Review::of(dir.path(), TrustState::Untrusted).render(dir.path());
        assert!(!text.contains("SECRETWORD"), "{text}");
        assert!(text.contains("not valid"), "{text}");
    }

    #[test]
    fn long_sections_are_summarized_and_long_lines_clipped() {
        let servers: Vec<String> = (0..30)
            .map(|n| format!("\"s{n:02}\":{{\"command\":\"{}\"}}", "x".repeat(400)))
            .collect();
        let dir = workspace(&[(
            MCP_FILE,
            &format!("{{\"mcpServers\":{{{}}}}}", servers.join(",")),
        )]);
        let text = Review::of(dir.path(), TrustState::Untrusted).render(dir.path());
        assert!(text.contains("... and 10 more"), "{text}");
        assert!(
            text.lines()
                .all(|line| line.chars().count() < LINE_CELLS + 20),
            "{text}"
        );
    }

    #[test]
    fn only_trust_answers_trust_and_the_default_is_not_now() {
        let answer = |input: &str| ask(&mut input.as_bytes(), &mut Vec::new()).unwrap();
        assert!(answer("t\n") && answer("T\n") && answer(" trust \n"));
        assert!(!answer("\n") && !answer("n\n") && !answer("y\n") && !answer(""));
    }

    #[test]
    fn apply_grants_revokes_and_reports() {
        let home = tempfile::tempdir().unwrap();
        let dir = workspace(&[(HOOKS_FILE, HOOKS)]);
        let mut config = Config::default();
        let grant = TrustChange::Grant { reviewed: None };
        let said = apply(&mut config, None, home.path(), dir.path(), grant).unwrap();
        assert!(said.starts_with("Trusted "), "{said}");
        let root = dir.path().canonicalize().unwrap();
        let saved = Config::load(home.path()).unwrap();
        assert!(trust::trust_state(&root, &saved.trusted_workspaces).is_trusted());
        std::fs::write(root.join(HOOKS_FILE), "# edited").unwrap();
        assert_eq!(
            trust::trust_state(&root, &saved.trusted_workspaces),
            TrustState::Changed
        );
        let said = apply(&mut config, None, home.path(), dir.path(), grant).unwrap();
        assert!(said.starts_with("Trust for "), "{said}");
        let said = apply(
            &mut config,
            None,
            home.path(),
            dir.path(),
            TrustChange::Revoke,
        )
        .unwrap();
        assert!(said.starts_with("Removed trust"), "{said}");
        assert!(
            Config::load(home.path())
                .unwrap()
                .trusted_workspaces
                .is_empty()
        );
        let said = apply(
            &mut config,
            None,
            home.path(),
            dir.path(),
            TrustChange::Revoke,
        )
        .unwrap();
        assert!(said.ends_with("was not trusted."), "{said}");
    }
}
