//! Canonical instruction and rule hierarchy loader.
//!
//! Precedence and KV-cache separation:
//! - Static layer (loaded once at session start into the system prompt so the
//!   KV prefix stays byte-identical across rounds):
//!   1. User-global `<config_home>/AGENTS.md` (e.g. `~/.config/builder/AGENTS.md`).
//!   2. Workspace root `AGENTS.md`, `CLAUDE.md`, and `.builder/AGENTS.md`.
//! - Dynamic layer (evaluated per request from files read/edited in the session
//!   and injected into the trailing `runtime_context`, never mutating the prefix):
//!   3. Nested subdirectory `AGENTS.md` and `CLAUDE.md` along parent directories of touched files.
//!   4. Glob-matched `.builder/rules/*.md` (lightweight strict YAML frontmatter for `globs:` / `paths:` and `always_apply`).
//!
//! Every loaded instruction file is size-bounded, verified against symlink
//! escapes, and passed through mechanical secret redaction.

use anyhow::{Context, Result, bail, ensure};
use builder_core::protocol::{Message, Role};
use builder_tools::{Action, redact};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::Read,
    path::{Component, Path, PathBuf},
};

/// Maximum size of any single instruction or rule file (64 KiB).
pub const MAX_INSTRUCTION_FILE_BYTES: usize = 64 * 1024;
/// Maximum combined size of static system-prompt instructions (128 KiB).
pub const MAX_STATIC_INSTRUCTIONS_BYTES: usize = 128 * 1024;
/// Maximum combined size of dynamic trailing runtime-context instructions (24 KiB).
pub const MAX_DYNAMIC_INSTRUCTIONS_BYTES: usize = 24 * 1024;
/// Maximum number of `.builder/rules/*.md` files scanned per request.
pub const MAX_RULE_FILES: usize = 64;
/// Maximum number of dynamic instruction/rule sections injected per request.
pub const MAX_DYNAMIC_SECTIONS: usize = 16;

const MAX_GLOB_EXPANSIONS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionSource {
    UserGlobal,
    WorkspaceRoot,
    Subdirectory,
    Rule,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstructionSection {
    pub source: InstructionSource,
    pub label: String,
    pub path: PathBuf,
    pub content: String,
    pub matched_globs: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRule {
    pub globs: Vec<String>,
    pub always_apply: bool,
    pub description: Option<String>,
    pub body: String,
}

/// Canonical loader for Builder's static and dynamic instruction hierarchy.
#[derive(Debug, Clone)]
pub struct InstructionLoader {
    workspace_root: PathBuf,
    config_home: Option<PathBuf>,
}

impl InstructionLoader {
    pub fn new(workspace_root: impl AsRef<Path>, config_home: Option<&Path>) -> Self {
        Self {
            workspace_root: workspace_root.as_ref().to_path_buf(),
            config_home: config_home.map(Path::to_path_buf),
        }
    }

    pub fn for_workspace(workspace_root: impl AsRef<Path>) -> Self {
        Self::new(workspace_root, None)
    }

    /// Load static session-start instructions in canonical precedence order:
    /// 1. User-global `<config_home>/AGENTS.md`
    /// 2. Workspace root `AGENTS.md`, `CLAUDE.md`, `.builder/AGENTS.md`
    pub fn load_static(&self) -> Result<Vec<InstructionSection>> {
        let mut sections = Vec::new();
        let mut seen_canonical = BTreeSet::new();
        let mut total_bytes = 0usize;

        let canonical_root = self.workspace_root.canonicalize().ok();
        let root_agents_canonical = self.workspace_root.join("AGENTS.md").canonicalize().ok();

        // 1. User-global `~/.config/builder/AGENTS.md` (or `<builder_home>/AGENTS.md`).
        if let Some(config_home) = &self.config_home {
            let global_agents = config_home.join("AGENTS.md");
            if let Some(canonical) = existing_file_canonical(&global_agents)? {
                // Avoid double-loading when a test or user points config_home at workspace_root.
                if root_agents_canonical.as_ref() != Some(&canonical)
                    && seen_canonical.insert(canonical.clone())
                {
                    let content = read_bounded_secret_safe(
                        &canonical,
                        MAX_INSTRUCTION_FILE_BYTES,
                        "User AGENTS.md exceeds 64 KiB",
                    )?;
                    if !content.trim().is_empty()
                        && total_bytes + content.len() <= MAX_STATIC_INSTRUCTIONS_BYTES
                    {
                        total_bytes += content.len();
                        sections.push(InstructionSection {
                            source: InstructionSource::UserGlobal,
                            label: "User instructions (AGENTS.md)".into(),
                            path: canonical,
                            content,
                            matched_globs: vec![],
                        });
                    }
                }
            }
        }

        // 2. Workspace root `AGENTS.md`, `CLAUDE.md`, `.builder/AGENTS.md`.
        let root_candidates = [
            (
                "AGENTS.md",
                "Workspace instructions (AGENTS.md)",
                "Workspace AGENTS.md exceeds 64 KiB",
            ),
            (
                "CLAUDE.md",
                "Workspace instructions (CLAUDE.md)",
                "Workspace CLAUDE.md exceeds 64 KiB",
            ),
            (
                ".builder/AGENTS.md",
                "Workspace instructions (.builder/AGENTS.md)",
                "Workspace .builder/AGENTS.md exceeds 64 KiB",
            ),
        ];

        for (rel, label, limit_msg) in root_candidates {
            let candidate = self.workspace_root.join(rel);
            let Some(canonical) = existing_file_canonical(&candidate)? else {
                continue;
            };
            if let Some(root) = &canonical_root
                && !canonical.starts_with(root)
            {
                // Refuse symlinks that escape the workspace root.
                continue;
            }
            if !seen_canonical.insert(canonical.clone()) {
                continue;
            }
            let content =
                read_bounded_secret_safe(&canonical, MAX_INSTRUCTION_FILE_BYTES, limit_msg)?;
            if content.trim().is_empty() {
                continue;
            }
            ensure!(
                total_bytes + content.len() <= MAX_STATIC_INSTRUCTIONS_BYTES,
                "Combined static workspace instructions exceed 128 KiB"
            );
            total_bytes += content.len();
            sections.push(InstructionSection {
                source: InstructionSource::WorkspaceRoot,
                label: label.into(),
                path: canonical,
                content,
                matched_globs: vec![],
            });
        }

        Ok(sections)
    }

    /// Render the static instruction hierarchy into the system-prompt suffix.
    pub fn render_static_section(&self) -> Result<String> {
        let sections = self.load_static()?;
        let mut out = String::new();
        for section in sections {
            out.push_str(&format!("\n\n{}:\n{}", section.label, section.content));
        }
        Ok(out)
    }

    /// Append static instructions (if any) directly onto a system prompt string.
    pub fn append_static_instructions(&self, system: &mut String) -> Result<()> {
        system.push_str(&self.render_static_section()?);
        Ok(())
    }

    /// Load dynamic subdirectory instructions and glob-matched `.builder/rules/*.md`
    /// for files touched/read in the current session.
    ///
    /// Designed to be injected into the trailing `runtime_context` so the static
    /// system prompt and conversation KV prefix remain untouched across rounds.
    pub fn load_dynamic_for_paths(
        &self,
        touched_paths: &[String],
    ) -> Result<Vec<InstructionSection>> {
        let Ok(canonical_root) = self.workspace_root.canonicalize() else {
            return Ok(Vec::new());
        };
        let normalized_paths: Vec<String> = touched_paths
            .iter()
            .filter_map(|raw| normalize_workspace_rel_path(raw, &canonical_root))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();

        let mut sections = Vec::new();
        let mut seen_canonical = BTreeSet::new();
        let mut total_bytes = 0usize;

        // 3. Nested subdirectory `AGENTS.md` and `CLAUDE.md` along parent dirs of touched files.
        let mut dirs_by_depth: BTreeMap<(usize, String), PathBuf> = BTreeMap::new();
        for rel in &normalized_paths {
            let rel_path = Path::new(rel);
            let mut ancestor = rel_path.parent();
            while let Some(dir) = ancestor {
                if dir.as_os_str().is_empty() {
                    break;
                }
                let dir_str = path_to_slash(dir);
                if !dir_str.is_empty() && !dir_str.starts_with(".git") {
                    let depth = dir_str.matches('/').count() + 1;
                    dirs_by_depth.insert((depth, dir_str), canonical_root.join(dir));
                }
                ancestor = dir.parent();
            }
        }

        for ((_, rel_dir), abs_dir) in dirs_by_depth {
            for filename in ["AGENTS.md", "CLAUDE.md"] {
                if sections.len() >= MAX_DYNAMIC_SECTIONS {
                    break;
                }
                let candidate = abs_dir.join(filename);
                let Ok(Some(canonical)) = existing_file_canonical(&candidate) else {
                    continue;
                };
                if !canonical.starts_with(&canonical_root)
                    || !seen_canonical.insert(canonical.clone())
                {
                    continue;
                }
                let Ok(content) = read_bounded_secret_safe(
                    &canonical,
                    MAX_INSTRUCTION_FILE_BYTES,
                    "Subdirectory instructions exceed 64 KiB",
                ) else {
                    continue;
                };
                let trimmed = content.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let content = trimmed.to_owned();
                if total_bytes + content.len() > MAX_DYNAMIC_INSTRUCTIONS_BYTES {
                    continue;
                }
                total_bytes += content.len();
                sections.push(InstructionSection {
                    source: InstructionSource::Subdirectory,
                    label: format!("Directory instructions ({rel_dir}/{filename})"),
                    path: canonical,
                    content,
                    matched_globs: vec![],
                });
            }
        }

        // 4. Glob-matched `.builder/rules/*.md`.
        let rules_dir = canonical_root.join(".builder").join("rules");
        if rules_dir.is_dir()
            && let Ok(entries) = fs::read_dir(&rules_dir)
        {
            let mut rule_files: Vec<PathBuf> = entries
                .filter_map(|entry| entry.ok().map(|e| e.path()))
                .filter(|path| {
                    path.extension()
                        .and_then(|ext| ext.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("md"))
                })
                .collect();
            rule_files.sort();

            for path in rule_files.into_iter().take(MAX_RULE_FILES) {
                if sections.len() >= MAX_DYNAMIC_SECTIONS {
                    break;
                }
                let Ok(Some(canonical)) = existing_file_canonical(&path) else {
                    continue;
                };
                if !canonical.starts_with(&canonical_root)
                    || !seen_canonical.insert(canonical.clone())
                {
                    continue;
                }
                let Ok(raw) = read_bounded_secret_safe(
                    &canonical,
                    MAX_INSTRUCTION_FILE_BYTES,
                    "Rule file exceeds 64 KiB",
                ) else {
                    continue;
                };
                let Ok(rule) = parse_rule_frontmatter(&raw) else {
                    continue;
                };
                if rule.body.trim().is_empty() {
                    continue;
                }
                let mut matched_globs = Vec::new();
                for glob in &rule.globs {
                    if normalized_paths
                        .iter()
                        .any(|touched| glob_matches(glob, touched))
                    {
                        matched_globs.push(glob.clone());
                    }
                }
                if !rule.always_apply && matched_globs.is_empty() {
                    continue;
                }
                let rel_rule = canonical
                    .strip_prefix(&canonical_root)
                    .map(path_to_slash)
                    .unwrap_or_else(|_| path.to_string_lossy().into_owned());
                let body = redact::redact_secrets(rule.body.trim()).into_owned();
                if total_bytes + body.len() > MAX_DYNAMIC_INSTRUCTIONS_BYTES {
                    continue;
                }
                total_bytes += body.len();
                let label = if matched_globs.is_empty() {
                    format!("Workspace rule ({rel_rule}; always_apply)")
                } else {
                    format!(
                        "Workspace rule ({rel_rule}; matched {})",
                        matched_globs.join(", ")
                    )
                };
                sections.push(InstructionSection {
                    source: InstructionSource::Rule,
                    label,
                    path: canonical,
                    content: body,
                    matched_globs,
                });
            }
        }

        Ok(sections)
    }

    /// Build a trailing runtime-context message for dynamic subdirectory
    /// instructions and matched `.builder/rules/*.md`, or `None` if nothing matched.
    pub fn dynamic_packet(&self, touched_paths: &[String]) -> Result<Option<Message>> {
        let sections = self.load_dynamic_for_paths(touched_paths)?;
        if sections.is_empty() {
            return Ok(None);
        }
        let mut body = String::from(
            "Contextual workspace rules and directory instructions for files touched in this session:",
        );
        for section in sections {
            body.push_str(&format!("\n\n{}:\n{}", section.label, section.content));
        }
        Ok(Some(Message::text(Role::System, body)))
    }
}

/// Extract deduplicated workspace-relative file paths read or edited in `messages`.
pub fn touched_paths_from_messages(messages: &[Message]) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    for message in messages {
        if message.role != Role::Assistant {
            continue;
        }
        for call in &message.tool_calls {
            let Ok(action) = Action::from_call(call) else {
                continue;
            };
            let path = match action {
                Action::ReadFile { path, .. }
                | Action::WriteFile { path, .. }
                | Action::EditFile { path, .. }
                | Action::MultiEdit { path, .. }
                | Action::ApplyPatch { path, .. } => Some(path),
                _ => None,
            };
            if let Some(path) = path {
                let cleaned = path.trim().replace('\\', "/");
                if !cleaned.is_empty() && seen.insert(cleaned.clone()) {
                    paths.push(cleaned);
                }
            }
        }
    }
    paths
}

/// Parse lightweight, strict YAML frontmatter for `.builder/rules/*.md`.
///
/// Supported keys:
/// - `globs` or `paths`: inline array (`["a", "b"]`), block list (`- item`), or scalar string
/// - `always_apply` or `alwaysApply`: boolean (`true` / `false`)
/// - `description`: optional string
pub fn parse_rule_frontmatter(raw: &str) -> Result<ParsedRule> {
    let normalized = raw.replace("\r\n", "\n");
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| (normalized == "---").then_some(""))
    else {
        return Ok(ParsedRule {
            globs: Vec::new(),
            always_apply: false,
            description: None,
            body: normalized.trim().to_owned(),
        });
    };

    let mut lines = rest.lines();
    let mut frontmatter_lines = Vec::new();
    let mut found_closing = false;
    let mut body_lines = Vec::new();

    for line in &mut lines {
        if line.trim() == "---" {
            found_closing = true;
            break;
        }
        frontmatter_lines.push(line);
    }
    ensure!(found_closing, "Unclosed YAML frontmatter in rule file");
    for line in lines {
        body_lines.push(line);
    }

    let mut globs = Vec::new();
    let mut always_apply = false;
    let mut description = None;
    let mut active_list_key: Option<&str> = None;

    for raw_line in frontmatter_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }

        if let Some(item) = trimmed.strip_prefix("- ") {
            match active_list_key {
                Some("globs" | "paths") => {
                    let value = parse_yaml_scalar(item.trim())?;
                    ensure!(!value.is_empty(), "Empty glob entry in rule frontmatter");
                    globs.push(value);
                }
                _ => bail!("Unexpected YAML list item outside globs/paths"),
            }
            continue;
        }

        active_list_key = None;
        let Some((key, value)) = trimmed.split_once(':') else {
            bail!("Invalid YAML frontmatter line: {trimmed}");
        };
        let key = key.trim();
        let value = value.trim();

        match key {
            "globs" | "paths" => {
                if value.is_empty() {
                    active_list_key = Some(key);
                } else if value.starts_with('[') {
                    let parsed = parse_inline_yaml_list(value)?;
                    globs.extend(parsed);
                } else {
                    let single = parse_yaml_scalar(value)?;
                    ensure!(!single.is_empty(), "Empty glob value in rule frontmatter");
                    globs.push(single);
                }
            }
            "always_apply" | "alwaysApply" => {
                always_apply = match value.to_ascii_lowercase().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => bail!("Invalid boolean for {key}: {value}"),
                };
            }
            "description" => {
                description = Some(parse_yaml_scalar(value)?);
            }
            other => {
                // Reject empty keys; ignore unknown benign metadata keys if well-formed
                ensure!(!other.is_empty(), "Empty key in YAML frontmatter");
            }
        }
    }

    Ok(ParsedRule {
        globs,
        always_apply,
        description,
        body: body_lines.join("\n").trim().to_owned(),
    })
}

fn parse_inline_yaml_list(raw: &str) -> Result<Vec<String>> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .context("Unclosed inline YAML list in rule frontmatter")?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;

    for ch in inner.chars() {
        if let Some(q) = quote {
            if escape {
                current.push(ch);
                escape = false;
            } else if ch == '\\' && q == '"' {
                escape = true;
            } else if ch == q {
                quote = None;
                current.push(ch);
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            ',' => {
                let parsed = parse_yaml_scalar(current.trim())?;
                ensure!(!parsed.is_empty(), "Empty item in inline YAML list");
                items.push(parsed);
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    ensure!(quote.is_none(), "Unclosed quote in inline YAML list");
    if !current.trim().is_empty() {
        let parsed = parse_yaml_scalar(current.trim())?;
        ensure!(!parsed.is_empty(), "Empty item in inline YAML list");
        items.push(parsed);
    }
    Ok(items)
}

fn parse_yaml_scalar(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let inner = rest
            .strip_suffix('"')
            .context("Unclosed double-quoted string in YAML frontmatter")?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => bail!("Trailing backslash in double-quoted YAML string"),
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let inner = rest
            .strip_suffix('\'')
            .context("Unclosed single-quoted string in YAML frontmatter")?;
        return Ok(inner.replace("''", "'"));
    }
    // Strip trailing inline comment on unquoted scalars (e.g. `src/*.rs # rust`).
    let without_comment = trimmed
        .split_once(" #")
        .map_or(trimmed, |(before, _)| before.trim_end());
    Ok(without_comment.to_owned())
}

/// Match a workspace-relative path against a glob pattern.
///
/// Supports `*` (within segment), `**` (zero or more segments), `?`, `[abc]`/`[a-z]`/`[!a]`,
/// and `{a,b}` brace alternation. Patterns without `/` match either full path or basename;
/// patterns with a leading `/` are anchored strictly at workspace root.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let raw_pat = pattern.trim().replace('\\', "/");
    let path = path
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned();
    if raw_pat.is_empty() || path.is_empty() {
        return false;
    }

    let anchored = raw_pat.starts_with('/') || raw_pat.starts_with("./");
    let cleaned_pat = raw_pat
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned();

    let expanded = expand_braces(&cleaned_pat, MAX_GLOB_EXPANSIONS);
    let basename = path.rsplit('/').next().unwrap_or(&path);

    expanded.iter().any(|pat| {
        if !anchored && !pat.contains('/') {
            glob_match_segments(pat, &path) || glob_match_segments(pat, basename)
        } else {
            glob_match_segments(pat, &path)
        }
    })
}

fn expand_braces(pattern: &str, limit: usize) -> Vec<String> {
    let mut results = vec![pattern.to_owned()];
    let mut idx = 0;
    while idx < results.len() && results.len() < limit {
        let current = results[idx].clone();
        let Some((open, close)) = find_first_brace_group(&current) else {
            idx += 1;
            continue;
        };
        let prefix = &current[..open];
        let body = &current[open + 1..close];
        let suffix = &current[close + 1..];
        let options: Vec<&str> = body.split(',').collect();
        results.remove(idx);
        for option in options {
            if results.len() >= limit {
                break;
            }
            results.insert(idx, format!("{prefix}{option}{suffix}"));
            idx += 1;
        }
        idx = 0;
    }
    results
}

fn find_first_brace_group(s: &str) -> Option<(usize, usize)> {
    let mut open = None;
    for (i, ch) in s.char_indices() {
        if ch == '{' {
            open = Some(i);
        } else if ch == '}'
            && let Some(start) = open
        {
            return Some((start, i));
        }
    }
    None
}

fn glob_match_segments(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments_dp(&pat_segs, &path_segs)
}

fn match_segments_dp(pat: &[&str], path: &[&str]) -> bool {
    let m = pat.len();
    let n = path.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pat[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if match_segment(pat[i - 1], path[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    match_chars(&p, &t)
}

fn match_chars(p: &[char], t: &[char]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < p.len()
            && p[pi] == '['
            && let Some((matched, next_pi)) = match_char_class(p, pi, t[ti])
        {
            if matched {
                pi = next_pi;
                ti += 1;
            } else if let Some(sp) = star_pi {
                star_ti += 1;
                ti = star_ti;
                pi = sp + 1;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(p: &[char], start: usize, target: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negated = p[i] == '!' || p[i] == '^';
    if negated {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            let result = if negated { !matched } else { matched };
            return Some((result, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            let lo = p[i];
            let hi = p[i + 2];
            if target >= lo && target <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if p[i] == target {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

fn existing_file_canonical(path: &Path) -> Result<Option<PathBuf>> {
    match fs::metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(path.canonicalize()?)),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err.into()),
    }
}

fn read_bounded_secret_safe(path: &Path, max_bytes: usize, limit_error: &str) -> Result<String> {
    let meta = fs::metadata(path)?;
    ensure!(meta.len() <= max_bytes as u64, "{limit_error}");
    let mut content = String::new();
    fs::File::open(path)?
        .take(max_bytes as u64 + 1)
        .read_to_string(&mut content)?;
    ensure!(content.len() <= max_bytes, "{limit_error}");
    Ok(redact::redact_secrets(&content).into_owned())
}

fn normalize_workspace_rel_path(raw: &str, canonical_root: &Path) -> Option<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        return None;
    }
    let candidate = Path::new(&trimmed);
    let relative = if candidate.is_absolute() {
        candidate.strip_prefix(canonical_root).ok()?.to_path_buf()
    } else {
        candidate.to_path_buf()
    };

    let mut clean = Vec::new();
    for component in relative.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => clean.push(part.to_string_lossy().into_owned()),
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    if clean.is_empty() || clean[0] == ".git" {
        return None;
    }
    Some(clean.join("/"))
}

fn path_to_slash(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::protocol::{Function, ToolCall};
    use serde_json::json;

    #[test]
    fn glob_matcher_supports_double_star_wildcards_classes_and_braces() {
        assert!(glob_matches("src/**/*.rs", "src/lib.rs"));
        assert!(glob_matches("src/**/*.rs", "src/memory/extraction.rs"));
        assert!(!glob_matches("src/**/*.rs", "tests/memory.rs"));
        assert!(glob_matches("src/*.rs", "src/lib.rs"));
        assert!(!glob_matches("src/*.rs", "src/memory/extraction.rs"));
        assert!(glob_matches("*.rs", "src/lib.rs"));
        assert!(glob_matches("*.rs", "lib.rs"));
        assert!(!glob_matches("*.rs", "README.md"));
        assert!(glob_matches("/Cargo.toml", "Cargo.toml"));
        assert!(!glob_matches("/Cargo.toml", "crates/core/Cargo.toml"));
        assert!(glob_matches("src/**/*.{ts,tsx}", "src/ui/App.tsx"));
        assert!(glob_matches("src/v[0-9]/*.rs", "src/v2/mod.rs"));
        assert!(!glob_matches("src/v[!0-9]/*.rs", "src/v2/mod.rs"));
        assert!(glob_matches("src/a?c.rs", "src/abc.rs"));
    }

    #[test]
    fn frontmatter_parser_handles_inline_block_scalar_and_strict_errors() {
        let block = "---\ndescription: Rust rules\nglobs:\n  - \"src/**/*.rs\"\n  - 'crates/**/*.rs'\n---\nUse Result everywhere.\n";
        let parsed = parse_rule_frontmatter(block).unwrap();
        assert_eq!(parsed.globs, vec!["src/**/*.rs", "crates/**/*.rs"]);
        assert_eq!(parsed.description.as_deref(), Some("Rust rules"));
        assert!(!parsed.always_apply);
        assert_eq!(parsed.body, "Use Result everywhere.");

        let inline = "---\npaths: [\"tests/*.rs\", Cargo.toml]\nalwaysApply: true\n---\nKeep tests deterministic.";
        let parsed = parse_rule_frontmatter(inline).unwrap();
        assert_eq!(parsed.globs, vec!["tests/*.rs", "Cargo.toml"]);
        assert!(parsed.always_apply);
        assert_eq!(parsed.body, "Keep tests deterministic.");

        // Unclosed frontmatter must fail cleanly.
        assert!(parse_rule_frontmatter("---\nglobs: [\"*.rs\"]\nmissing close").is_err());
        // Unclosed inline list must fail cleanly.
        assert!(parse_rule_frontmatter("---\nglobs: [\"*.rs\"\n---\nbody").is_err());
    }

    #[test]
    fn static_hierarchy_loads_global_root_claude_and_dotbuilder_and_redacts_secrets() {
        let config_home = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        fs::write(
            config_home.path().join("AGENTS.md"),
            "Global preference: keep diffs minimal.\nAPI_KEY=sk-ant-api03-abcdefghijklmnop1234567890",
        )
        .unwrap();
        fs::write(workspace.path().join("AGENTS.md"), "Root AGENTS rule.").unwrap();
        fs::write(workspace.path().join("CLAUDE.md"), "Root CLAUDE rule.").unwrap();
        fs::create_dir_all(workspace.path().join(".builder")).unwrap();
        fs::write(
            workspace.path().join(".builder/AGENTS.md"),
            "Dot-builder AGENTS rule.",
        )
        .unwrap();

        let loader = InstructionLoader::new(workspace.path(), Some(config_home.path()));
        let rendered = loader.render_static_section().unwrap();
        let p_global = rendered.find("User instructions (AGENTS.md):").unwrap();
        let p_agents = rendered
            .find("Workspace instructions (AGENTS.md):")
            .unwrap();
        let p_claude = rendered
            .find("Workspace instructions (CLAUDE.md):")
            .unwrap();
        let p_dot = rendered
            .find("Workspace instructions (.builder/AGENTS.md):")
            .unwrap();
        assert!(p_global < p_agents && p_agents < p_claude && p_claude < p_dot);
        assert!(rendered.contains("[REDACTED:ANTHROPIC_KEY]"));
        assert!(!rendered.contains("sk-ant-api03-"));
    }

    #[test]
    fn dynamic_loader_discovers_nested_subdirs_and_glob_rules_only_for_touched_files() {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir_all(workspace.path().join("crates/core/src")).unwrap();
        fs::create_dir_all(workspace.path().join("crates/other/src")).unwrap();
        fs::create_dir_all(workspace.path().join(".builder/rules")).unwrap();

        fs::write(workspace.path().join("AGENTS.md"), "Root rule").unwrap();
        fs::write(
            workspace.path().join("crates/AGENTS.md"),
            "Crates workspace rule",
        )
        .unwrap();
        fs::write(
            workspace.path().join("crates/core/CLAUDE.md"),
            "Core crate Claude rule",
        )
        .unwrap();
        fs::write(
            workspace.path().join("crates/other/AGENTS.md"),
            "Other crate rule (must not load)",
        )
        .unwrap();
        fs::write(
            workspace.path().join(".builder/rules/rust.md"),
            "---\nglobs:\n  - \"crates/**/*.rs\"\n---\nForbid unsafe code.",
        )
        .unwrap();
        fs::write(
            workspace.path().join(".builder/rules/python.md"),
            "---\npaths: [\"**/*.py\"]\n---\nUse type hints.",
        )
        .unwrap();

        let loader = InstructionLoader::for_workspace(workspace.path());
        let packet = loader
            .dynamic_packet(&["crates/core/src/lib.rs".into()])
            .unwrap()
            .expect("dynamic packet expected");
        let text = packet.content.unwrap();
        assert!(text.contains("Crates workspace rule"), "{text}");
        assert!(text.contains("Core crate Claude rule"), "{text}");
        assert!(text.contains("Forbid unsafe code."), "{text}");
        assert!(!text.contains("Other crate rule"), "{text}");
        assert!(!text.contains("Use type hints."), "{text}");
        assert!(!text.contains("Root rule"), "{text}");
    }

    #[test]
    fn extracts_touched_paths_from_assistant_tool_calls() {
        let mut assistant = Message::text(Role::Assistant, "");
        assistant.tool_calls.push(ToolCall {
            id: "c1".into(),
            kind: "function".into(),
            function: Function {
                name: "read_file".into(),
                arguments: json!({"path": "src/memory/mod.rs"}).to_string(),
            },
        });
        assistant.tool_calls.push(ToolCall {
            id: "c2".into(),
            kind: "function".into(),
            function: Function {
                name: "edit_file".into(),
                arguments: json!({"path": "crates/core/src/lib.rs", "old": "a", "new": "b"})
                    .to_string(),
            },
        });
        let paths = touched_paths_from_messages(&[assistant]);
        assert_eq!(paths, vec!["src/memory/mod.rs", "crates/core/src/lib.rs"]);
    }
}
