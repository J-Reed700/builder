//! Fast workspace file indexer and inline `@file` expansion for the composer.
//!
//! Uses `ignore::WalkBuilder` so `.gitignore` rules are respected and large
//! build directories are skipped automatically. Canonicalization uses
//! `dunce::canonicalize` so Windows extended-length paths stay clean.
use super::fuzzy::fuzzy_path_score;
use ignore::WalkBuilder;
use std::{
    collections::BTreeSet,
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Upper bound on indexed files so huge repositories stay responsive.
const MAX_INDEXED_FILES: usize = 20_000;
/// What starts each file [`FileIndex`] adds to a prompt, after what was typed.
pub const ATTACHED_FILE: &str = "\n\n<attached_file path=";
/// Refresh the cached walk after this interval when opening `@` completion.
const INDEX_TTL: Duration = Duration::from_secs(10);
/// Per-file byte cap when expanding inline `@file` chips on submit.
const MAX_EXPANDED_FILE_BYTES: usize = 128 * 1024;
/// Total byte cap across all inline `@file` chips in one prompt.
const MAX_TOTAL_EXPANDED_BYTES: usize = 512 * 1024;

#[derive(Debug, Default)]
pub struct FileIndex {
    root: Option<PathBuf>,
    files: Vec<String>,
    refreshed_at: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: PathBuf) -> Self {
        Self {
            root: Some(root),
            files: Vec::new(),
            refreshed_at: None,
        }
    }

    pub fn set_root(&mut self, root: PathBuf) {
        if self.root.as_ref() != Some(&root) {
            self.root = Some(root);
            self.files.clear();
            self.refreshed_at = None;
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Return up to `limit` workspace-relative POSIX paths matching `query`.
    pub fn search(&mut self, query: &str, limit: usize) -> Vec<String> {
        self.ensure_fresh();
        if self.files.is_empty() || limit == 0 {
            return Vec::new();
        }
        let query = query.trim();
        if query.is_empty() {
            return self.files.iter().take(limit).cloned().collect();
        }
        let mut scored: Vec<(i32, &str)> = self
            .files
            .iter()
            .filter_map(|path| fuzzy_path_score(query, path).map(|score| (score, path.as_str())))
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored
            .into_iter()
            .take(limit)
            .map(|(_, path)| path.to_owned())
            .collect()
    }

    fn ensure_fresh(&mut self) {
        let stale = self.refreshed_at.is_none_or(|at| at.elapsed() >= INDEX_TTL);
        if !stale {
            return;
        }
        let Some(root) = self.root.as_deref() else {
            return;
        };
        self.files = walk_workspace_files(root);
        self.refreshed_at = Some(Instant::now());
    }
}

/// Walk `root` respecting `.gitignore` while skipping `.git/`, returning
/// sorted relative POSIX paths.
pub fn walk_workspace_files(root: &Path) -> Vec<String> {
    let canonical = dunce::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut builder = WalkBuilder::new(&canonical);
    builder
        .hidden(false)
        .git_ignore(true)
        .git_global(true)
        .git_exclude(true)
        .ignore(true)
        .parents(true)
        .filter_entry(|entry| {
            let name = entry.file_name();
            name != ".git"
        });

    let mut files = Vec::new();
    for entry in builder.build().flatten() {
        if files.len() >= MAX_INDEXED_FILES {
            break;
        }
        let is_file = entry.file_type().is_some_and(|ft| ft.is_file());
        if !is_file {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&canonical) else {
            continue;
        };
        let normalized = normalize_rel_path(rel);
        if !normalized.is_empty() {
            files.push(normalized);
        }
    }
    files.sort();
    files
}

fn normalize_rel_path(path: &Path) -> String {
    path.components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("/")
}

/// Outcome of expanding inline `@file` chips into attached context blocks.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ExpandedFiles {
    /// Context blocks to append to the user's message (empty if none attached).
    pub appendix: String,
    /// Relative paths successfully attached.
    pub attached: Vec<String>,
    /// Human-readable notes for any files that could not be attached.
    pub warnings: Vec<String>,
}

/// Read and format deduplicated workspace files referenced by `Atom::File`
/// chips so they are delivered in the same turn without an extra `/attach`
/// round-trip. Enforces canonical workspace containment via `dunce::canonicalize`.
pub fn expand_attached_files(root: &Path, paths: &[String]) -> ExpandedFiles {
    let mut out = ExpandedFiles::default();
    if paths.is_empty() {
        return out;
    }
    let Ok(canonical_root) = dunce::canonicalize(root) else {
        out.warnings
            .push("Could not resolve workspace root for @file attachments.".into());
        return out;
    };

    let mut seen = BTreeSet::new();
    let mut total_bytes = 0usize;

    for rel in paths {
        if !seen.insert(rel.clone()) {
            continue;
        }
        // Valid workspace images are inserted as `Atom::Image` chips at pick
        // time; anything left here with an image extension is invalid/unreadable.
        if builder_core::domain::image::has_image_extension(Path::new(rel)) {
            out.warnings
                .push(format!("@{rel} is not a valid image and was skipped"));
            continue;
        }
        let candidate = canonical_root.join(rel);
        let Ok(canonical_file) = dunce::canonicalize(&candidate) else {
            out.warnings.push(format!("@{rel} could not be found"));
            continue;
        };
        if !canonical_file.starts_with(&canonical_root) {
            out.warnings
                .push(format!("@{rel} is outside the workspace and was skipped"));
            continue;
        }
        let Ok(meta) = fs::metadata(&canonical_file) else {
            out.warnings.push(format!("@{rel} could not be read"));
            continue;
        };
        if !meta.is_file() {
            out.warnings.push(format!("@{rel} is not a regular file"));
            continue;
        }
        let remaining = MAX_TOTAL_EXPANDED_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            out.warnings
                .push(format!("@{rel} skipped (total @file budget reached)"));
            continue;
        }
        let limit = remaining.min(MAX_EXPANDED_FILE_BYTES);
        let mut buf = Vec::new();
        let Ok(file) = File::open(&canonical_file) else {
            out.warnings.push(format!("@{rel} could not be opened"));
            continue;
        };
        if file.take(limit as u64 + 1).read_to_end(&mut buf).is_err() {
            out.warnings.push(format!("@{rel} could not be read"));
            continue;
        }
        let truncated = buf.len() > limit;
        if truncated {
            buf.truncate(limit);
        }
        if buf.contains(&0) {
            out.warnings
                .push(format!("@{rel} appears to be binary and was skipped"));
            continue;
        }
        let text = match String::from_utf8(buf) {
            Ok(s) => s,
            Err(err) => {
                // If we truncated mid-UTF-8 codepoint, trim back to the valid prefix.
                let valid = err.utf8_error().valid_up_to();
                if truncated && valid > 0 {
                    String::from_utf8_lossy(&err.into_bytes()[..valid]).into_owned()
                } else {
                    out.warnings
                        .push(format!("@{rel} is not valid UTF-8 and was skipped"));
                    continue;
                }
            }
        };
        total_bytes += text.len();
        out.attached.push(rel.clone());
        out.appendix
            .push_str(&format!("{ATTACHED_FILE}\"{rel}\">\n{text}"));
        if !text.ends_with('\n') {
            out.appendix.push('\n');
        }
        if truncated {
            out.appendix
                .push_str(&format!("[truncated after {limit} bytes]\n"));
        }
        out.appendix.push_str("</attached_file>");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_index_respects_gitignore_and_ranks_fuzzy_matches() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join(".git")).unwrap();
        fs::write(dir.path().join(".gitignore"), "ignored_dir/\n*.log\n").unwrap();
        fs::create_dir_all(dir.path().join("ignored_dir")).unwrap();
        fs::write(dir.path().join("ignored_dir/secret.rs"), "fn nope() {}").unwrap();
        fs::write(dir.path().join("debug.log"), "noise").unwrap();
        fs::create_dir_all(dir.path().join("src/terminal/input")).unwrap();
        fs::write(
            dir.path().join("src/terminal/input/buffer.rs"),
            "pub struct Buffer;",
        )
        .unwrap();
        fs::write(
            dir.path().join("src/terminal/input/screen.rs"),
            "pub struct Screen;",
        )
        .unwrap();
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"demo\"\n",
        )
        .unwrap();

        let mut index = FileIndex::new(dir.path().to_path_buf());
        let all = index.search("", 20);
        assert!(all.contains(&"src/terminal/input/buffer.rs".to_owned()));
        assert!(all.contains(&"Cargo.toml".to_owned()));
        assert!(!all.iter().any(|p| p.contains("ignored_dir")));
        assert!(!all.iter().any(|p| p.ends_with(".log")));

        let hits = index.search("buf", 5);
        assert_eq!(
            hits.first().map(String::as_str),
            Some("src/terminal/input/buffer.rs")
        );
    }

    #[test]
    fn expand_attached_files_reads_workspace_files_and_blocks_escapes() {
        let outer = tempfile::tempdir().unwrap();
        let workspace = outer.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(outer.path().join("outside.txt"), "top secret").unwrap();
        fs::write(workspace.join("hello.rs"), "fn main() {}\n").unwrap();
        fs::write(workspace.join("bin.dat"), b"\x00\x01\x02").unwrap();

        let expanded = expand_attached_files(
            &workspace,
            &[
                "hello.rs".into(),
                "hello.rs".into(),
                "../outside.txt".into(),
                "bin.dat".into(),
            ],
        );
        assert_eq!(expanded.attached, vec!["hello.rs"]);
        assert!(
            expanded
                .appendix
                .contains("<attached_file path=\"hello.rs\">")
        );
        assert!(expanded.appendix.contains("fn main() {}"));
        assert!(!expanded.appendix.contains("top secret"));
        assert!(
            expanded
                .warnings
                .iter()
                .any(|w| w.contains("outside the workspace"))
        );
        assert!(expanded.warnings.iter().any(|w| w.contains("binary")));
    }
}
