//! `SKILL.md` skill discovery and progressive on-demand loader.
//!
//! Scans standard skill roots in ascending precedence order so workspace skills
//! override user-global skills on name collision:
//! 1. `<builder_home>/skills/*/SKILL.md` (`~/.config/builder/skills/*/SKILL.md`)
//! 2. `<workspace>/.agents/skills/*/SKILL.md`
//! 3. `<workspace>/.builder/skills/*/SKILL.md`
//!
//! Progressive disclosure keeps token cost near zero until a skill is actually
//! needed:
//! - [`SkillRegistry::render_catalog`] formats a compact one-line-per-skill
//!   index (name, description, path) suitable for trailing `runtime_context`.
//! - [`SkillRegistry::load_skill`] reads the full `SKILL.md` body and enumerates
//!   companion files (`scripts/`, `references/`, `examples/`) on demand, applying
//!   symlink-escape checks, size caps, and mechanical secret redaction.

use crate::{redact, text::truncate_bytes};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fmt,
    io::Read as _,
    path::{Path, PathBuf},
};

/// Maximum raw `SKILL.md` file size accepted (256 KiB).
pub const MAX_SKILL_FILE_BYTES: u64 = 256 * 1024;
/// Maximum rendered body bytes returned by [`SkillRegistry::load_skill`] (24 KiB).
pub const MAX_SKILL_BODY_BYTES: usize = 24 * 1024;
/// Maximum single-line catalog description length (bytes).
const MAX_CATALOG_DESCRIPTION_BYTES: usize = 240;
/// Maximum tags and globs kept per skill in the catalog.
const MAX_CATALOG_LIST_ITEMS: usize = 16;
/// Maximum bytes of one catalog tag, glob, or path.
const MAX_CATALOG_ITEM_BYTES: usize = 120;
/// Maximum skills indexed in a single registry.
const MAX_DISCOVERED_SKILLS: usize = 256;
/// Maximum companion files listed per skill.
const MAX_COMPANION_FILES: usize = 64;
/// Maximum subdirectory recursion depth inside `scripts/`, `references/`, `examples/`.
const MAX_COMPANION_DEPTH: usize = 4;
/// Companion resource subdirectories scanned for a loaded skill.
const COMPANION_DIRS: &[&str] = &["scripts", "references", "examples"];

/// Discovery root precedence for a skill (higher variants override lower ones).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkillScope {
    /// `~/.config/builder/skills/*/SKILL.md` (or `<builder_home>/skills/*/SKILL.md`).
    UserGlobal,
    /// `<workspace>/.agents/skills/*/SKILL.md`.
    WorkspaceAgents,
    /// `<workspace>/.builder/skills/*/SKILL.md`.
    WorkspaceBuilder,
}

impl fmt::Display for SkillScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UserGlobal => "user",
            Self::WorkspaceAgents => "workspace:.agents",
            Self::WorkspaceBuilder => "workspace:.builder",
        })
    }
}

/// Compact metadata parsed from a `SKILL.md` YAML frontmatter block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillMetadata {
    pub name: String,
    pub description: String,
    pub globs: Vec<String>,
    pub tags: Vec<String>,
    pub scope: SkillScope,
    pub skill_dir: PathBuf,
    pub skill_file: PathBuf,
    pub display_path: String,
}

/// Non-fatal diagnostic recorded when a candidate `SKILL.md` is skipped during discovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SkillWarning {
    pub path: PathBuf,
    pub reason: String,
}

/// On-demand loaded skill payload with redacted, bounded body and companion file list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSkill {
    pub metadata: SkillMetadata,
    pub body: String,
    pub truncated: bool,
    pub companion_files: Vec<String>,
}

impl LoadedSkill {
    /// Render the loaded skill body and companion inventory as compact markdown.
    pub fn render(&self) -> String {
        let mut out = format!(
            "# Skill: {}\nSource: {} ({})\nDescription: {}",
            self.metadata.name,
            self.metadata.display_path,
            self.metadata.scope,
            self.metadata.description
        );
        if !self.metadata.tags.is_empty() {
            out.push_str(&format!("\nTags: {}", self.metadata.tags.join(", ")));
        }
        if !self.metadata.globs.is_empty() {
            out.push_str(&format!("\nGlobs: {}", self.metadata.globs.join(", ")));
        }
        if !self.companion_files.is_empty() {
            out.push_str("\n\n## Companion Files (read one with read_skill `file`)\n");
            for file in &self.companion_files {
                out.push_str(&format!("- {file}\n"));
            }
            // Trim trailing newline before body separator.
            out.pop();
        }
        out.push_str("\n\n## Instructions\n");
        out.push_str(self.body.trim());
        if self.truncated {
            out.push_str(&format!(
                "\n\n[skill body truncated at {MAX_SKILL_BODY_BYTES} bytes; inspect {} directly if needed]",
                self.metadata.display_path
            ));
        }
        out
    }
}

/// OpenAI/Builder tool definition for on-demand skill loading (`read_skill`).
pub fn read_skill_tool_definition() -> Value {
    json!({
        "type": "function",
        "function": {
            "name": "read_skill",
            "description": "Load the full SKILL.md instructions for an available skill by name. The result lists companion files (scripts/, references/, examples/); pass one of those paths as `file` to read it.",
            "parameters": {
                "type": "object",
                "properties": {
                    "name": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Exact skill name from the Available Skills catalog"
                    },
                    "file": {
                        "type": "string",
                        "minLength": 1,
                        "description": "Optional companion file to read instead of SKILL.md: a path exactly as listed under Companion Files, relative to the skill directory"
                    }
                },
                "required": ["name"],
                "additionalProperties": false
            }
        }
    })
}

/// Discovered skill index supporting progressive disclosure.
#[derive(Debug, Clone, Default)]
pub struct SkillRegistry {
    skills: BTreeMap<String, SkillMetadata>,
    warnings: Vec<SkillWarning>,
}

impl SkillRegistry {
    /// Create an empty registry.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Discover skills from default user-global (`~/.config/builder/skills`) and
    /// workspace (`.agents/skills`, `.builder/skills`) locations.
    ///
    /// Set `BUILDER_DISABLE_USER_SKILLS=1` to skip scanning the user-global root.
    pub fn discover(workspace_root: &Path) -> Result<Self> {
        let user_dir = if std::env::var("BUILDER_DISABLE_USER_SKILLS").ok().as_deref() == Some("1")
        {
            None
        } else {
            default_user_config_dir()
        };
        Self::discover_from_paths(user_dir.as_deref(), Some(workspace_root))
    }

    /// Discover skills from explicit optional `builder_home` and `workspace_root`
    /// directories in ascending precedence order:
    /// 1. `<builder_home>/skills/*/SKILL.md`
    /// 2. `<workspace_root>/.agents/skills/*/SKILL.md`
    /// 3. `<workspace_root>/.builder/skills/*/SKILL.md`
    pub fn discover_from_paths(
        builder_home: Option<&Path>,
        workspace_root: Option<&Path>,
    ) -> Result<Self> {
        let mut registry = Self::default();

        if let Some(home) = builder_home {
            let root = home.join("skills");
            registry.scan_root(&root, SkillScope::UserGlobal, None);
        }

        if let Some(ws) = workspace_root {
            let agents_root = ws.join(".agents").join("skills");
            registry.scan_root(&agents_root, SkillScope::WorkspaceAgents, Some(ws));

            let builder_root = ws.join(".builder").join("skills");
            registry.scan_root(&builder_root, SkillScope::WorkspaceBuilder, Some(ws));
        }

        Ok(registry)
    }

    /// Number of discovered skills (after precedence overrides).
    pub fn len(&self) -> usize {
        self.skills.len()
    }

    /// Returns true if no skills were discovered.
    pub fn is_empty(&self) -> bool {
        self.skills.is_empty()
    }

    /// Look up skill metadata by exact name.
    pub fn get(&self, name: &str) -> Option<&SkillMetadata> {
        self.skills.get(name)
    }

    /// Return all discovered skills in deterministic name order.
    pub fn list(&self) -> Vec<&SkillMetadata> {
        self.skills.values().collect()
    }

    /// Non-fatal warnings collected during discovery (e.g. symlink escapes,
    /// oversized files, or malformed frontmatter).
    pub fn warnings(&self) -> &[SkillWarning] {
        &self.warnings
    }

    /// Render a compact token-efficient skill catalog suitable for trailing
    /// `runtime_context` / system prompt without dumping full skill bodies.
    ///
    /// Returns `None` when no skills are available.
    pub fn render_catalog(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let mut out = String::from(
            "## Available Skills\n\
             Call `read_skill` with a skill name to load its full instructions and companion files on demand.\n",
        );
        for skill in self.skills.values() {
            out.push_str(&format!(
                "- **{}** (`{}`): {}",
                skill.name, skill.display_path, skill.description
            ));
            if !skill.tags.is_empty() {
                out.push_str(&format!(" [tags: {}]", skill.tags.join(", ")));
            }
            if !skill.globs.is_empty() {
                out.push_str(&format!(" [globs: {}]", skill.globs.join(", ")));
            }
            out.push('\n');
        }
        if out.ends_with('\n') {
            out.pop();
        }
        Some(out)
    }

    /// Load a skill's full `SKILL.md` body and companion file inventory on demand,
    /// re-verifying symlink and size bounds and applying secret redaction.
    pub fn load_skill(&self, name: &str) -> Result<LoadedSkill> {
        let meta = self.known_skill(name)?;

        let validated = verify_skill_file_safe(&meta.skill_dir, &meta.skill_file)?;
        let raw = read_validated_utf8(&meta.skill_file, &validated, MAX_SKILL_FILE_BYTES)?;
        let parsed = parse_skill_document(&raw)?;
        let (body, truncated) = redact_and_bound(&parsed.body);

        let companion_files = list_companion_files(&meta.skill_dir);

        Ok(LoadedSkill {
            metadata: meta.clone(),
            body,
            truncated,
            companion_files,
        })
    }

    /// Read one companion file of a skill, as listed in [`LoadedSkill::companion_files`].
    ///
    /// `file` must be exactly one of the listed relative paths. It is then
    /// re-verified against symlinks and escapes, read (only if what is opened is
    /// the file that was verified) under the same size bound as `SKILL.md`,
    /// redacted, and truncated to [`MAX_SKILL_BODY_BYTES`].
    pub fn read_companion(&self, name: &str, file: &str) -> Result<String> {
        let meta = self.known_skill(name)?;
        verify_skill_file_safe(&meta.skill_dir, &meta.skill_file)?;

        let listed = list_companion_files(&meta.skill_dir);
        ensure!(
            listed.iter().any(|candidate| candidate == file),
            "'{}' is not a companion file of skill '{name}'. Companion files: {}",
            truncate_bytes(file, MAX_CATALOG_ITEM_BYTES),
            if listed.is_empty() {
                "(none)".to_owned()
            } else {
                listed.join(", ")
            }
        );

        // The listing is advisory by now: re-check the file itself before reading.
        let canonical_dir = meta.skill_dir.canonicalize()?;
        let path = canonical_dir.join(file);
        let link_meta = std::fs::symlink_metadata(&path)?;
        ensure!(
            link_meta.is_file() && !link_meta.file_type().is_symlink(),
            "Companion file is not a regular file"
        );
        ensure!(
            path.canonicalize()?.starts_with(&canonical_dir),
            "Companion file escapes skill directory"
        );
        let raw = read_validated_utf8(&path, &link_meta, MAX_SKILL_FILE_BYTES)?;
        let (body, truncated) = redact_and_bound(&raw);

        let mut out = format!("# Skill: {name}\nFile: {file}\n\n{body}");
        if truncated {
            out.push_str(&format!(
                "\n\n[file truncated at {MAX_SKILL_BODY_BYTES} bytes; inspect {} directly if needed]",
                path.display()
            ));
        }
        Ok(out)
    }

    fn known_skill(&self, name: &str) -> Result<&SkillMetadata> {
        self.skills.get(name).with_context(|| {
            let available: Vec<&str> = self.skills.keys().map(String::as_str).collect();
            if available.is_empty() {
                format!("Unknown skill '{name}' (no skills are currently discovered)")
            } else {
                format!(
                    "Unknown skill '{name}'. Available skills: {}",
                    available.join(", ")
                )
            }
        })
    }

    fn scan_root(&mut self, skills_root: &Path, scope: SkillScope, workspace_root: Option<&Path>) {
        if !skills_root.exists() && std::fs::symlink_metadata(skills_root).is_err() {
            return;
        }
        // Reject symlinked container directories (e.g. `.builder`, `.agents`, `skills`).
        if let Some(parent) = skills_root.parent()
            && workspace_root.is_some()
            && let Ok(meta) = std::fs::symlink_metadata(parent)
            && meta.file_type().is_symlink()
        {
            self.warnings.push(SkillWarning {
                path: parent.to_path_buf(),
                reason: "Skipped symlinked skill container directory".into(),
            });
            return;
        }
        match std::fs::symlink_metadata(skills_root) {
            Ok(meta) => {
                if meta.file_type().is_symlink() {
                    self.warnings.push(SkillWarning {
                        path: skills_root.to_path_buf(),
                        reason: "Skipped symlinked skills directory".into(),
                    });
                    return;
                }
                if !meta.is_dir() {
                    return;
                }
            }
            Err(_) => return,
        }

        let Ok(canonical_root) = skills_root.canonicalize() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(&canonical_root) else {
            return;
        };

        let mut dirs: Vec<PathBuf> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    self.warnings.push(SkillWarning {
                        path,
                        reason: "Rejected symlinked skill directory".into(),
                    });
                }
                Ok(meta) if meta.is_dir() => dirs.push(path),
                _ => {}
            }
        }
        dirs.sort();

        for skill_dir in dirs {
            if self.skills.len() >= MAX_DISCOVERED_SKILLS {
                self.warnings.push(SkillWarning {
                    path: skill_dir,
                    reason: format!("Skill limit ({MAX_DISCOVERED_SKILLS}) reached"),
                });
                break;
            }
            let skill_file = skill_dir.join("SKILL.md");
            if !skill_file.exists() && std::fs::symlink_metadata(&skill_file).is_err() {
                continue;
            }

            let validated =
                match verify_skill_entry_within_root(&canonical_root, &skill_dir, &skill_file) {
                    Ok(meta) => meta,
                    Err(err) => {
                        self.warnings.push(SkillWarning {
                            path: skill_file,
                            reason: format!("{err:#}"),
                        });
                        continue;
                    }
                };

            let raw = match read_validated_utf8(&skill_file, &validated, MAX_SKILL_FILE_BYTES) {
                Ok(text) => text,
                Err(err) => {
                    self.warnings.push(SkillWarning {
                        path: skill_file,
                        reason: format!("{err:#}"),
                    });
                    continue;
                }
            };

            let parsed = match parse_skill_document(&raw) {
                Ok(doc) => doc,
                Err(err) => {
                    self.warnings.push(SkillWarning {
                        path: skill_file,
                        reason: format!("{err:#}"),
                    });
                    continue;
                }
            };

            let folder_name = skill_dir.file_name().and_then(|s| s.to_str()).unwrap_or("");
            let name = parsed
                .frontmatter
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(folder_name)
                .to_owned();

            if let Err(err) = validate_skill_name(&name) {
                self.warnings.push(SkillWarning {
                    path: skill_file,
                    reason: format!("{err:#}"),
                });
                continue;
            }

            let raw_desc = parsed
                .frontmatter
                .description
                .as_deref()
                .map(collapse_whitespace)
                .unwrap_or_default();
            if raw_desc.is_empty() {
                self.warnings.push(SkillWarning {
                    path: skill_file,
                    reason: "Missing non-empty 'description' in SKILL.md frontmatter".into(),
                });
                continue;
            }
            let safe_desc = truncate_bytes(
                &redact::redact_secrets(&raw_desc),
                MAX_CATALOG_DESCRIPTION_BYTES,
            );

            let display_path =
                catalog_item(&format_display_path(&skill_file, workspace_root, scope));
            let metadata = SkillMetadata {
                name: name.clone(),
                description: safe_desc,
                globs: catalog_items(parsed.frontmatter.globs),
                tags: catalog_items(parsed.frontmatter.tags),
                scope,
                skill_dir,
                skill_file,
                display_path,
            };
            // Higher-precedence scopes overwrite earlier entries with the same name.
            if let Some(shadowed) = self.skills.insert(name.clone(), metadata)
                && shadowed.scope == SkillScope::UserGlobal
            {
                self.warnings.push(SkillWarning {
                    path: self.skills[&name].skill_file.clone(),
                    reason: format!(
                        "Workspace skill '{name}' shadows the user-global skill at {}",
                        shadowed.display_path
                    ),
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// YAML Frontmatter Parsing
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
    globs: Vec<String>,
    tags: Vec<String>,
}

struct ParsedSkillDoc {
    frontmatter: Frontmatter,
    body: String,
}

fn parse_skill_document(raw: &str) -> Result<ParsedSkillDoc> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = text.replace("\r\n", "\n");
    let mut lines = normalized.split('\n');

    let Some(first) = lines.next() else {
        bail!("Empty SKILL.md file");
    };
    ensure!(
        first.trim() == "---",
        "SKILL.md must begin with YAML frontmatter delimited by '---'"
    );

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
        "Unterminated YAML frontmatter in SKILL.md (missing closing '---')"
    );

    let body = lines.collect::<Vec<_>>().join("\n");
    let frontmatter = parse_frontmatter_lines(&fm_lines)?;
    Ok(ParsedSkillDoc { frontmatter, body })
}

fn parse_frontmatter_lines(lines: &[&str]) -> Result<Frontmatter> {
    let mut fm = Frontmatter::default();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        // Only top-level (unindented) keys are parsed directly.
        if line.starts_with(' ') || line.starts_with('\t') {
            i += 1;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            bail!(
                "Invalid YAML frontmatter line: '{}'",
                truncate_bytes(trimmed, 80)
            );
        };
        let key = raw_key.trim();
        let val = raw_val.trim();
        i += 1;

        match key {
            "name" => {
                if !val.is_empty() {
                    fm.name = Some(unquote_yaml_scalar(val));
                }
            }
            "description" => {
                if matches!(val, ">" | ">-" | ">+" | "|" | "|-" | "|+") {
                    let folded = val.starts_with('>');
                    let block = collect_indented_block(lines, &mut i, folded);
                    fm.description = Some(block);
                } else if !val.is_empty() {
                    fm.description = Some(unquote_yaml_scalar(val));
                }
            }
            "globs" | "tags" => {
                let items = if val.is_empty() {
                    collect_block_list(lines, &mut i)
                } else if val.starts_with('[') && val.ends_with(']') {
                    parse_inline_list(val)
                } else {
                    vec![unquote_yaml_scalar(val)]
                };
                if key == "globs" {
                    fm.globs = items;
                } else {
                    fm.tags = items;
                }
            }
            _ => {
                // Skip unknown nested blocks gracefully for forward compatibility.
                while i < lines.len() {
                    let next = lines[i];
                    if next.trim().is_empty()
                        || next.starts_with(' ')
                        || next.starts_with('\t')
                        || next.trim_start().starts_with('-')
                    {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
        }
    }

    Ok(fm)
}

fn collect_indented_block(lines: &[&str], idx: &mut usize, folded: bool) -> String {
    let mut collected = Vec::new();
    let mut base_indent: Option<usize> = None;

    while *idx < lines.len() {
        let line = lines[*idx];
        if line.trim().is_empty() {
            collected.push(String::new());
            *idx += 1;
            continue;
        }
        let indent = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        if indent == 0 {
            break;
        }
        let strip = *base_indent.get_or_insert(indent);
        let stripped = if line.len() >= strip {
            &line[strip..]
        } else {
            line.trim_start()
        };
        collected.push(stripped.to_owned());
        *idx += 1;
    }

    while collected.last().is_some_and(String::is_empty) {
        collected.pop();
    }

    if folded {
        collected
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        collected.join("\n")
    }
}

fn collect_block_list(lines: &[&str], idx: &mut usize) -> Vec<String> {
    let mut items = Vec::new();
    while *idx < lines.len() {
        let line = lines[*idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            *idx += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix('-') {
            let item = unquote_yaml_scalar(rest.trim());
            if !item.is_empty() {
                items.push(item);
            }
            *idx += 1;
        } else if line.starts_with(' ') || line.starts_with('\t') {
            *idx += 1;
        } else {
            break;
        }
    }
    items
}

fn parse_inline_list(val: &str) -> Vec<String> {
    let inner = val
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(val);
    let mut items = Vec::new();
    let mut current = String::new();
    let mut in_quote: Option<char> = None;
    let mut escaped = false;

    for ch in inner.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && in_quote == Some('"') {
            escaped = true;
            current.push(ch);
            continue;
        }
        if let Some(q) = in_quote {
            if ch == q {
                in_quote = None;
            }
            current.push(ch);
        } else if ch == '"' || ch == '\'' {
            in_quote = Some(ch);
            current.push(ch);
        } else if ch == ',' {
            let item = unquote_yaml_scalar(current.trim());
            if !item.is_empty() {
                items.push(item);
            }
            current.clear();
        } else {
            current.push(ch);
        }
    }
    let last = unquote_yaml_scalar(current.trim());
    if !last.is_empty() {
        items.push(last);
    }
    items
}

fn unquote_yaml_scalar(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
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
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        return trimmed[1..trimmed.len() - 1].replace("''", "'");
    }
    trimmed.to_owned()
}

// ---------------------------------------------------------------------------
// Safety, Filesystem & Formatting Helpers
// ---------------------------------------------------------------------------

fn validate_skill_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty() && name.len() <= 64,
        "Skill name '{name}' must be 1..=64 characters"
    );
    ensure!(
        !name.contains(".."),
        "Skill name '{name}' cannot contain '..'"
    );
    ensure!(
        name.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.')),
        "Skill name '{name}' may only contain ASCII letters, digits, '-', '_' or '.'"
    );
    Ok(())
}

fn verify_skill_entry_within_root(
    canonical_root: &Path,
    skill_dir: &Path,
    skill_file: &Path,
) -> Result<std::fs::Metadata> {
    let dir_meta = std::fs::symlink_metadata(skill_dir)?;
    ensure!(
        !dir_meta.file_type().is_symlink(),
        "Rejected symlinked skill directory"
    );
    let canonical_dir = skill_dir.canonicalize()?;
    ensure!(
        canonical_dir.starts_with(canonical_root),
        "Skill directory escapes skills root"
    );
    verify_skill_file_safe(&canonical_dir, skill_file)
}

/// Check that `skill_file` is a regular, in-bounds, non-symlink file inside
/// `skill_dir`, and return the metadata it was verified by. Pass that to
/// [`read_validated_utf8`] so the read is of the file that was checked.
fn verify_skill_file_safe(skill_dir: &Path, skill_file: &Path) -> Result<std::fs::Metadata> {
    let dir_meta = std::fs::symlink_metadata(skill_dir)?;
    ensure!(
        !dir_meta.file_type().is_symlink() && dir_meta.is_dir(),
        "Skill directory is invalid or a symlink"
    );
    let file_meta = std::fs::symlink_metadata(skill_file)?;
    ensure!(
        !file_meta.file_type().is_symlink(),
        "Rejected symlinked SKILL.md"
    );
    ensure!(file_meta.is_file(), "SKILL.md must be a regular file");
    ensure!(
        file_meta.len() <= MAX_SKILL_FILE_BYTES,
        "SKILL.md exceeds {MAX_SKILL_FILE_BYTES}-byte size limit"
    );

    let canonical_dir = skill_dir.canonicalize()?;
    let canonical_file = skill_file.canonicalize()?;
    ensure!(
        canonical_file.starts_with(&canonical_dir),
        "SKILL.md escapes skill directory"
    );
    Ok(file_meta)
}

/// Whether two metadata snapshots describe the same file: device and inode on
/// Unix. Elsewhere `std` offers no stable file identity, so length and
/// modification time stand in; that is weaker (a same-sized, same-timestamp
/// replacement is not noticed) but still catches an ordinary swap.
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

/// Read at most `max_bytes` of UTF-8 from `path`, which `validated` (from
/// `symlink_metadata`) vouched for. The path is opened first and the opened
/// file compared to `validated`, so a file or symlink swapped in after the
/// validation is refused instead of read. The size bound is applied to the
/// opened file.
fn read_validated_utf8(
    path: &Path,
    validated: &std::fs::Metadata,
    max_bytes: u64,
) -> Result<String> {
    let file = std::fs::File::open(path)?;
    let opened = file.metadata()?;
    ensure!(
        same_file(validated, &opened),
        "File changed after it was verified: {}",
        path.display()
    );
    ensure!(
        opened.len() <= max_bytes,
        "File exceeds {max_bytes}-byte size limit: {}",
        path.display()
    );
    let mut buf = String::new();
    file.take(max_bytes + 1)
        .read_to_string(&mut buf)
        .with_context(|| format!("File is not valid UTF-8: {}", path.display()))?;
    ensure!(
        buf.len() as u64 <= max_bytes,
        "File exceeds {max_bytes}-byte size limit: {}",
        path.display()
    );
    Ok(buf)
}

fn list_companion_files(skill_dir: &Path) -> Vec<String> {
    let Ok(canonical_skill_dir) = skill_dir.canonicalize() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for subdir_name in COMPANION_DIRS {
        let subdir = canonical_skill_dir.join(subdir_name);
        match std::fs::symlink_metadata(&subdir) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_dir() => {
                walk_companion_dir(&canonical_skill_dir, &subdir, 0, &mut found);
            }
            _ => {}
        }
        if found.len() >= MAX_COMPANION_FILES {
            break;
        }
    }
    found.sort();
    found
}

fn walk_companion_dir(canonical_skill_dir: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth >= MAX_COMPANION_DEPTH || out.len() >= MAX_COMPANION_FILES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();

    for path in paths {
        if out.len() >= MAX_COMPANION_FILES {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let Ok(canonical) = path.canonicalize() else {
            continue;
        };
        if !canonical.starts_with(canonical_skill_dir) {
            continue;
        }
        if meta.is_file() {
            if let Ok(rel) = canonical.strip_prefix(canonical_skill_dir) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        } else if meta.is_dir() {
            walk_companion_dir(canonical_skill_dir, &canonical, depth + 1, out);
        }
    }
}

fn format_display_path(
    skill_file: &Path,
    workspace_root: Option<&Path>,
    scope: SkillScope,
) -> String {
    if let Some(ws) = workspace_root
        && let Ok(canonical_ws) = ws.canonicalize()
        && let Ok(rel) = skill_file.strip_prefix(&canonical_ws)
    {
        return rel.to_string_lossy().replace('\\', "/");
    }
    if scope == SkillScope::UserGlobal
        && let Some(home) = std::env::var_os("HOME")
        && let Ok(canonical_home) = PathBuf::from(home).canonicalize()
        && let Ok(rel) = skill_file.strip_prefix(&canonical_home)
    {
        return format!("~/{}", rel.to_string_lossy().replace('\\', "/"));
    }
    skill_file.to_string_lossy().replace('\\', "/")
}

fn default_user_config_dir() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("builder"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/builder"))
}

/// Collapse whitespace and newlines and bound the length of one catalog field,
/// so skill frontmatter cannot inject lines into the prompt catalog.
fn catalog_item(s: &str) -> String {
    truncate_bytes(&collapse_whitespace(s), MAX_CATALOG_ITEM_BYTES)
}

/// Sanitize a frontmatter list for the catalog: [`catalog_item`] each entry,
/// drop empties, and keep at most [`MAX_CATALOG_LIST_ITEMS`].
fn catalog_items(items: Vec<String>) -> Vec<String> {
    items
        .iter()
        .map(|item| catalog_item(item))
        .filter(|item| !item.is_empty())
        .take(MAX_CATALOG_LIST_ITEMS)
        .collect()
}

/// Redact secrets, then bound to [`MAX_SKILL_BODY_BYTES`] on a UTF-8 boundary.
fn redact_and_bound(text: &str) -> (String, bool) {
    let redacted = redact::redact_secrets(text);
    if redacted.len() <= MAX_SKILL_BODY_BYTES {
        return (redacted.into_owned(), false);
    }
    let cut = redacted.floor_char_boundary(MAX_SKILL_BODY_BYTES);
    (redacted[..cut].to_owned(), true)
}

fn collapse_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_file_swapped_in_after_verification_is_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("note.txt");
        std::fs::write(&path, "verified").unwrap();
        let validated = std::fs::symlink_metadata(&path).unwrap();
        assert_eq!(
            read_validated_utf8(&path, &validated, 1024).unwrap(),
            "verified"
        );

        // A different regular file renamed over the verified one.
        let other = dir.path().join("other.txt");
        std::fs::write(&other, "swapped").unwrap();
        std::fs::rename(&other, &path).unwrap();
        let err = read_validated_utf8(&path, &validated, 1024).unwrap_err();
        assert!(err.to_string().contains("changed after"), "{err}");

        // A symlink to a file outside the verified one.
        let target = dir.path().join("target.txt");
        std::fs::write(&target, "linked").unwrap();
        let validated = std::fs::symlink_metadata(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(&target, &path).unwrap();
        let err = read_validated_utf8(&path, &validated, 1024).unwrap_err();
        assert!(err.to_string().contains("changed after"), "{err}");
    }

    #[test]
    fn the_size_bound_applies_to_the_opened_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.txt");
        std::fs::write(&path, "x".repeat(11)).unwrap();
        let validated = std::fs::symlink_metadata(&path).unwrap();
        let err = read_validated_utf8(&path, &validated, 10).unwrap_err();
        assert!(err.to_string().contains("size limit"), "{err}");
    }
}
