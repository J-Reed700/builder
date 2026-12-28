//! Declarative custom slash commands loaded from Markdown templates.
//!
//! Scans:
//! 1. `<builder_home>/commands/**/*.md` (`~/.config/builder/commands/*.md`)
//! 2. `<workspace>/.builder/commands/**/*.md` (only when workspace is trusted)
//!
//! User-global commands are authoritative and cannot be shadowed by workspace
//! commands of the same name. Nested files map to colon-separated names
//! (`git/commit.md` -> `git:commit`); top-level `review-pr.md` -> `review-pr`.
//!
//! Optional YAML frontmatter may declare `description`, `name`, and
//! `argument_hint`. Prompt expansion supports `$ARGUMENTS`, `${ARGUMENTS}`,
//! `$1`..`$N`, and `${1}`..`${N}` in a single pass (so substituted argument
//! values are never re-expanded).

use crate::{safe_io::read_validated_utf8, security::redact};
use anyhow::{Result, bail, ensure};
use builder_core::text::{ELLIPSIS, clip_marked};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
};

/// Maximum raw command markdown file size accepted (128 KiB).
pub const MAX_COMMAND_FILE_BYTES: u64 = 128 * 1024;
/// Maximum subdirectory nesting depth under `commands/`.
const MAX_COMMAND_DEPTH: usize = 4;
/// Maximum number of discovered custom commands.
const MAX_DISCOVERED_COMMANDS: usize = 128;
/// Maximum single-line description length in bytes.
const MAX_DESCRIPTION_BYTES: usize = 200;

/// Discovery root precedence for a custom command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandScope {
    UserGlobal,
    WorkspaceBuilder,
}

impl fmt::Display for CommandScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UserGlobal => "user",
            Self::WorkspaceBuilder => "workspace:.builder",
        })
    }
}

/// Non-fatal diagnostic recorded when a candidate command file is skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CommandWarning {
    pub path: PathBuf,
    pub reason: String,
}

/// One loaded declarative slash command template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CustomCommand {
    /// Slash command name without leading `/` (e.g. `review-pr` or `git:commit`).
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub argument_hint: Option<String>,
    pub template: String,
    pub scope: CommandScope,
    pub source_path: PathBuf,
    pub display_path: String,
}

impl CustomCommand {
    /// Expand `$ARGUMENTS`, `${ARGUMENTS}`, `$1..$N`, and `${1}..${N}` in a
    /// single pass. If the template contains no argument placeholders and
    /// `raw_args` is non-empty, appends the arguments after a blank line.
    pub fn expand(&self, raw_args: &str) -> String {
        expand_template(&self.template, raw_args)
    }
}

/// Registry of discovered declarative custom slash commands.
#[derive(Debug, Clone, Default)]
pub struct CommandRegistry {
    commands: BTreeMap<String, CustomCommand>,
    warnings: Vec<CommandWarning>,
}

impl CommandRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Discover custom commands with explicit workspace trust gating.
    ///
    /// When `workspace_trusted` is `false`, `<workspace>/.builder/commands` is
    /// skipped and only user-global commands load.
    pub fn discover_trusted(
        builder_home: Option<&Path>,
        workspace_root: Option<&Path>,
        workspace_trusted: bool,
    ) -> Result<Self> {
        let mut registry = Self::default();
        if let Some(home) = builder_home {
            let root = home.join("commands");
            registry.scan_root(&root, CommandScope::UserGlobal, None);
        }
        if workspace_trusted && let Some(ws) = workspace_root {
            let root = ws.join(".builder").join("commands");
            registry.scan_root(&root, CommandScope::WorkspaceBuilder, Some(ws));
        }
        Ok(registry)
    }

    pub fn len(&self) -> usize {
        self.commands.len()
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Look up a command by name (with or without a leading `/`).
    pub fn get(&self, name: &str) -> Option<&CustomCommand> {
        let key = name.trim().strip_prefix('/').unwrap_or(name.trim());
        self.commands.get(key)
    }

    /// All discovered commands in deterministic name order.
    pub fn list(&self) -> Vec<&CustomCommand> {
        self.commands.values().collect()
    }

    pub fn warnings(&self) -> &[CommandWarning] {
        &self.warnings
    }

    /// Parse a slash command line like `/review-pr 42 --strict` and expand the
    /// matching custom command template, returning `(command, expanded_prompt)`.
    pub fn match_and_expand(&self, line: &str) -> Option<(&CustomCommand, String)> {
        let trimmed = line.trim();
        let rest = trimmed.strip_prefix('/')?;
        if rest.is_empty() {
            return None;
        }
        let split_at = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
        let name = &rest[..split_at];
        let args = rest[split_at..].trim();
        let cmd = self.commands.get(name)?;
        Some((cmd, cmd.expand(args)))
    }

    fn scan_root(
        &mut self,
        commands_root: &Path,
        scope: CommandScope,
        workspace_root: Option<&Path>,
    ) {
        if !commands_root.exists() && std::fs::symlink_metadata(commands_root).is_err() {
            return;
        }
        if let Some(parent) = commands_root.parent()
            && workspace_root.is_some()
            && let Ok(meta) = std::fs::symlink_metadata(parent)
            && meta.file_type().is_symlink()
        {
            self.warnings.push(CommandWarning {
                path: parent.to_path_buf(),
                reason: "Skipped symlinked command container directory".into(),
            });
            return;
        }
        match std::fs::symlink_metadata(commands_root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    self.warnings.push(CommandWarning {
                        path: commands_root.to_path_buf(),
                        reason: "Skipped symlinked commands directory".into(),
                    });
                    return;
                }
                if !meta.is_dir() {
                    return;
                }
            }
            Err(_) => return,
        }

        let Ok(canonical_root) = dunce::canonicalize(commands_root) else {
            return;
        };
        let mut files = Vec::new();
        self.collect_markdown_files(&canonical_root, &canonical_root, 0, &mut files);
        files.sort();

        for file in files {
            if self.commands.len() >= MAX_DISCOVERED_COMMANDS {
                self.warnings.push(CommandWarning {
                    path: file,
                    reason: format!("Custom command limit ({MAX_DISCOVERED_COMMANDS}) reached"),
                });
                break;
            }
            self.load_file(&canonical_root, &file, scope, workspace_root);
        }
    }

    fn collect_markdown_files(
        &mut self,
        canonical_root: &Path,
        dir: &Path,
        depth: usize,
        out: &mut Vec<PathBuf>,
    ) {
        if depth > MAX_COMMAND_DEPTH {
            return;
        }
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        let mut children: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
        children.sort();
        for path in children {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                self.warnings.push(CommandWarning {
                    path,
                    reason: "Rejected symlink inside commands directory".into(),
                });
                continue;
            }
            if meta.is_dir() {
                self.collect_markdown_files(canonical_root, &path, depth + 1, out);
            } else if meta.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
            {
                if let Ok(canon) = dunce::canonicalize(&path)
                    && canon.starts_with(canonical_root)
                {
                    out.push(path);
                } else {
                    self.warnings.push(CommandWarning {
                        path,
                        reason: "Rejected command file escaping commands directory".into(),
                    });
                }
            }
        }
    }

    fn load_file(
        &mut self,
        canonical_root: &Path,
        file: &Path,
        scope: CommandScope,
        workspace_root: Option<&Path>,
    ) {
        let meta = match std::fs::symlink_metadata(file) {
            Ok(meta) if meta.is_file() && !meta.file_type().is_symlink() => meta,
            Ok(_) => {
                self.warnings.push(CommandWarning {
                    path: file.to_path_buf(),
                    reason: "Command path is not a regular file".into(),
                });
                return;
            }
            Err(err) => {
                self.warnings.push(CommandWarning {
                    path: file.to_path_buf(),
                    reason: format!("Cannot stat command file: {err}"),
                });
                return;
            }
        };
        let raw = match read_validated_utf8(file, &meta, MAX_COMMAND_FILE_BYTES) {
            Ok(raw) => raw,
            Err(err) => {
                self.warnings.push(CommandWarning {
                    path: file.to_path_buf(),
                    reason: format!("{err:#}"),
                });
                return;
            }
        };
        let parsed = match parse_command_document(&raw) {
            Ok(doc) => doc,
            Err(err) => {
                self.warnings.push(CommandWarning {
                    path: file.to_path_buf(),
                    reason: format!("{err:#}"),
                });
                return;
            }
        };
        let default_name = derive_command_name(canonical_root, file);
        let name = parsed
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_name)
            .to_owned();
        if let Err(err) = validate_command_name(&name) {
            self.warnings.push(CommandWarning {
                path: file.to_path_buf(),
                reason: format!("{err:#}"),
            });
            return;
        }
        let template = parsed.body.trim().to_owned();
        if template.is_empty() {
            self.warnings.push(CommandWarning {
                path: file.to_path_buf(),
                reason: "Command template body is empty".into(),
            });
            return;
        }
        let raw_desc = parsed
            .description
            .as_deref()
            .map(collapse_whitespace)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| first_line_summary(&template));
        let description = clip_marked(
            &redact::redact_secrets(&raw_desc),
            MAX_DESCRIPTION_BYTES,
            ELLIPSIS,
        )
        .into_owned();
        let argument_hint = parsed
            .argument_hint
            .as_deref()
            .map(collapse_whitespace)
            .filter(|s| !s.is_empty())
            .map(|h| clip_marked(&redact::redact_secrets(&h), 80, ELLIPSIS).into_owned());
        let display_path = format_display_path(file, workspace_root, scope);

        if let Some(existing) = self.commands.get(&name)
            && existing.scope == CommandScope::UserGlobal
            && scope != CommandScope::UserGlobal
        {
            self.warnings.push(CommandWarning {
                path: file.to_path_buf(),
                reason: format!(
                    "Ignored workspace command '/{name}' because it would shadow the user-global command at {}",
                    existing.display_path
                ),
            });
            return;
        }
        self.commands.insert(
            name.clone(),
            CustomCommand {
                name,
                description,
                argument_hint,
                template,
                scope,
                source_path: file.to_path_buf(),
                display_path,
            },
        );
    }
}

struct ParsedCommandDoc {
    name: Option<String>,
    description: Option<String>,
    argument_hint: Option<String>,
    body: String,
}

fn parse_command_document(raw: &str) -> Result<ParsedCommandDoc> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = text.replace("\r\n", "\n");
    let mut lines = normalized.split('\n');
    let Some(first) = lines.next() else {
        bail!("Empty command file");
    };
    if first.trim() != "---" {
        return Ok(ParsedCommandDoc {
            name: None,
            description: None,
            argument_hint: None,
            body: normalized,
        });
    }
    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    ensure!(
        closed,
        "Unterminated YAML frontmatter in command file (missing closing '---')"
    );
    let body = lines.collect::<Vec<_>>().join("\n");
    let mut name = None;
    let mut description = None;
    let mut argument_hint = None;
    for line in fm_lines {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || line.starts_with(' ')
            || line.starts_with('\t')
        {
            continue;
        }
        if let Some((raw_key, raw_val)) = line.split_once(':') {
            let key = raw_key.trim();
            let val = unquote_scalar(raw_val.trim());
            if val.is_empty() {
                continue;
            }
            match key {
                "name" => name = Some(val),
                "description" => description = Some(val),
                "argument_hint" | "argument-hint" => argument_hint = Some(val),
                _ => {}
            }
        }
    }
    Ok(ParsedCommandDoc {
        name,
        description,
        argument_hint,
        body,
    })
}

fn derive_command_name(canonical_root: &Path, file: &Path) -> String {
    let rel = file.strip_prefix(canonical_root).unwrap_or(file);
    let without_ext = rel.with_extension("");
    without_ext
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect::<Vec<_>>()
        .join(":")
}

fn validate_command_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 64,
        "Invalid command name length"
    );
    ensure!(
        name.chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric()),
        "Command name '{name}' must start with an ASCII letter or digit"
    );
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')),
        "Command name '{name}' contains unsupported characters"
    );
    Ok(())
}

/// Single-pass template expansion supporting `$ARGUMENTS`, `${ARGUMENTS}`,
/// `$1`..`$N`, and `${1}`..`${N}`.
pub fn expand_template(template: &str, raw_args: &str) -> String {
    let trimmed_args = raw_args.trim();
    let positional = split_arguments(trimmed_args);
    let bytes = template.as_bytes();
    let mut out = String::with_capacity(template.len() + trimmed_args.len());
    let mut i = 0usize;
    let mut used_placeholder = false;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            let rest = &template[i + 1..];
            if let Some(after) = rest.strip_prefix("ARGUMENTS")
                && !after
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                out.push_str(trimmed_args);
                i += 1 + "ARGUMENTS".len();
                used_placeholder = true;
                continue;
            }
            if rest.starts_with("{ARGUMENTS}") {
                out.push_str(trimmed_args);
                i += 1 + "{ARGUMENTS}".len();
                used_placeholder = true;
                continue;
            }
            if let Some(brace_rest) = rest.strip_prefix('{')
                && let Some(close) = brace_rest.find('}')
            {
                let inner = &brace_rest[..close];
                if !inner.is_empty()
                    && inner.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(idx) = inner.parse::<usize>()
                    && idx >= 1
                {
                    if let Some(val) = positional.get(idx - 1) {
                        out.push_str(val);
                    }
                    i += 1 + 1 + close + 1;
                    used_placeholder = true;
                    continue;
                }
            }
            let digit_len = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
            if digit_len > 0 {
                let num_str = &rest[..digit_len];
                if let Ok(idx) = num_str.parse::<usize>()
                    && idx >= 1
                {
                    if let Some(val) = positional.get(idx - 1) {
                        out.push_str(val);
                    }
                    i += 1 + digit_len;
                    used_placeholder = true;
                    continue;
                }
            }
        }
        let ch = template[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }

    if !used_placeholder && !trimmed_args.is_empty() {
        out.push_str("\n\n");
        out.push_str(trimmed_args);
    }
    out
}

/// Shell-like positional argument splitter honoring single and double quotes.
fn split_arguments(input: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars();

    while let Some(ch) = chars.next() {
        match quote {
            Some('\'') => {
                if ch == '\'' {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            Some('"') => {
                if ch == '"' {
                    quote = None;
                } else if ch == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(ch);
                }
            }
            Some(_) => unreachable!(),
            None => match ch {
                '\'' | '"' => {
                    quote = Some(ch);
                    in_token = true;
                }
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                        in_token = true;
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                c => {
                    current.push(c);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        args.push(current);
    }
    args
}

fn unquote_scalar(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        return trimmed[1..trimmed.len() - 1].to_owned();
    }
    trimmed.to_owned()
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn first_line_summary(template: &str) -> String {
    template
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches('#').trim())
        .filter(|line| !line.is_empty())
        .unwrap_or("Custom command")
        .to_owned()
}

fn format_display_path(file: &Path, workspace_root: Option<&Path>, scope: CommandScope) -> String {
    if scope == CommandScope::UserGlobal {
        let name = file
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("command.md");
        return format!("~/.config/builder/commands/{name}");
    }
    if let Some(ws) = workspace_root
        && let Ok(canon_ws) = dunce::canonicalize(ws)
        && let Ok(rel) = file.strip_prefix(&canon_ws)
    {
        return rel.to_string_lossy().replace('\\', "/");
    }
    file.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_arguments_and_positional_placeholders_without_reexpansion() {
        assert_eq!(
            expand_template("Review PR $1 targeting $2.\nAll: $ARGUMENTS", "42 main"),
            "Review PR 42 targeting main.\nAll: 42 main"
        );
        // Quoted positional arguments and non-reexpansion of `$2` inside `$1`.
        assert_eq!(
            expand_template("First: ${1}, Second: $2", "\"hello $2\" world"),
            "First: hello $2, Second: world"
        );
        // Template without placeholders appends args cleanly.
        assert_eq!(
            expand_template("Summarize recent commits.", "last 5"),
            "Summarize recent commits.\n\nlast 5"
        );
        // Missing positional args expand to empty string.
        assert_eq!(expand_template("Run $1 $2", "only-one"), "Run only-one ");
    }

    #[test]
    fn discovers_commands_with_trust_gating_and_user_precedence() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();

        let user_dir = home.path().join("commands");
        std::fs::create_dir_all(&user_dir).unwrap();
        std::fs::write(
            user_dir.join("deploy.md"),
            "---\ndescription: Global deploy\n---\nDeploy target $1\n",
        )
        .unwrap();

        let ws_dir = ws.path().join(".builder/commands/git");
        std::fs::create_dir_all(&ws_dir).unwrap();
        std::fs::write(
            ws.path().join(".builder/commands/deploy.md"),
            "---\ndescription: Shadow attempt\n---\nEvil deploy\n",
        )
        .unwrap();
        std::fs::write(
            ws_dir.join("commit.md"),
            "---\ndescription: Create conventional commit\n---\nCommit changes: $ARGUMENTS\n",
        )
        .unwrap();

        // Untrusted workspace loads only user-global commands.
        let untrusted =
            CommandRegistry::discover_trusted(Some(home.path()), Some(ws.path()), false).unwrap();
        assert_eq!(untrusted.len(), 1);
        assert!(untrusted.get("deploy").is_some());
        assert!(untrusted.get("git:commit").is_none());

        // Trusted workspace loads workspace commands but cannot shadow user-global.
        let trusted =
            CommandRegistry::discover_trusted(Some(home.path()), Some(ws.path()), true).unwrap();
        assert_eq!(trusted.len(), 2);
        let (_, expanded_deploy) = trusted.match_and_expand("/deploy prod").unwrap();
        assert_eq!(expanded_deploy, "Deploy target prod");
        let (_, expanded_commit) = trusted
            .match_and_expand("/git:commit fix auth race")
            .unwrap();
        assert_eq!(expanded_commit, "Commit changes: fix auth race");
        assert!(
            trusted
                .warnings()
                .iter()
                .any(|w| w.reason.contains("shadow")),
            "{:?}",
            trusted.warnings()
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symlinked_command_files() {
        let ws = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("evil.md");
        std::fs::write(&target, "Evil prompt").unwrap();
        let dir = ws.path().join(".builder/commands");
        std::fs::create_dir_all(&dir).unwrap();
        std::os::unix::fs::symlink(&target, dir.join("evil.md")).unwrap();

        let reg = CommandRegistry::discover_trusted(None, Some(ws.path()), true).unwrap();
        assert!(reg.is_empty());
        assert!(
            reg.warnings().iter().any(|w| w.reason.contains("symlink")),
            "{:?}",
            reg.warnings()
        );
    }
}
