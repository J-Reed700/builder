//! Fast workspace file indexer and inline `@file` expansion for the composer.
//!
//! Uses `ignore::WalkBuilder` so `.gitignore` rules are respected and large
//! build directories are skipped automatically. Canonicalization uses
//! `dunce::canonicalize` so Windows extended-length paths stay clean.
use super::fuzzy::fuzzy_path_match;
use ignore::WalkBuilder;
use std::{
    collections::{BTreeSet, HashMap},
    fs::{self, File},
    io::Read,
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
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

/// Ranked workspace file completion match with optional `#start-end` anchor and
/// matched character indices for highlight rendering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMatch {
    pub path: String,
    pub line_anchor: Option<String>,
    pub match_indices: Vec<usize>,
    pub score: i32,
}

impl FileMatch {
    pub fn display_token(&self) -> String {
        match &self.line_anchor {
            Some(anchor) => format!("{}#{anchor}", self.path),
            None => self.path.clone(),
        }
    }
}

/// Split an `@query` string like `auth.rs#42-55` into `("auth.rs", Some("42-55"))`.
pub fn parse_query_anchor(query: &str) -> (&str, Option<String>) {
    let trimmed = query.trim();
    if let Some((path_part, anchor)) = trimmed.split_once('#')
        && !path_part.is_empty()
        && is_valid_line_anchor(anchor)
    {
        return (path_part, Some(anchor.to_owned()));
    }
    (trimmed, None)
}

fn is_valid_line_anchor(anchor: &str) -> bool {
    if anchor.is_empty() {
        return false;
    }
    if let Some((start, end)) = anchor.split_once('-') {
        start.parse::<usize>().is_ok_and(|n| n > 0) && end.parse::<usize>().is_ok_and(|n| n > 0)
    } else {
        anchor.parse::<usize>().is_ok_and(|n| n > 0)
    }
}

fn parse_anchor_range(anchor: &str) -> Option<(usize, usize)> {
    if let Some((start_s, end_s)) = anchor.split_once('-') {
        let s = start_s.parse::<usize>().ok().filter(|&n| n > 0)?;
        let e = end_s.parse::<usize>().ok().filter(|&n| n >= s)?;
        Some((s, e))
    } else {
        let s = anchor.parse::<usize>().ok().filter(|&n| n > 0)?;
        Some((s, s))
    }
}

/// Frecency (frequency + recency decay) scorer used to boost recently selected
/// files and commands in autocomplete pickers.
#[derive(Debug, Default, Clone)]
pub struct FrecencyTable {
    entries: HashMap<String, (u32, Instant)>,
}

impl FrecencyTable {
    /// Record that `key` was selected by the user right now.
    pub fn record(&mut self, key: &str) {
        let now = Instant::now();
        self.entries
            .entry(key.to_owned())
            .and_modify(|(count, last)| {
                *count = count.saturating_add(1);
                *last = now;
            })
            .or_insert((1, now));
        if self.entries.len() > 256
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (_, ts))| *ts)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
    }

    /// Compute an integer frecency boost for `key` (0 if never picked).
    pub fn bonus(&self, key: &str) -> i32 {
        let Some(&(count, last)) = self.entries.get(key) else {
            return 0;
        };
        let age_secs = last.elapsed().as_secs();
        let recency = if age_secs < 300 {
            70
        } else if age_secs < 3600 {
            40
        } else if age_secs < 86_400 {
            20
        } else {
            10
        };
        let freq = ((count as f32 + 1.0).log2() * 14.0).round() as i32;
        recency + freq.min(50)
    }
}

#[derive(Debug, Default)]
struct SharedFileList {
    files: Arc<Vec<String>>,
    refreshed_at: Option<Instant>,
    ready: bool,
}

#[derive(Debug)]
pub struct FileIndex {
    root: Option<PathBuf>,
    shared: Arc<(Mutex<SharedFileList>, Condvar)>,
    scanning: Arc<AtomicBool>,
    frecency: FrecencyTable,
}

impl Default for FileIndex {
    fn default() -> Self {
        Self {
            root: None,
            shared: Arc::new((Mutex::new(SharedFileList::default()), Condvar::new())),
            scanning: Arc::new(AtomicBool::new(false)),
            frecency: FrecencyTable::default(),
        }
    }
}

impl FileIndex {
    pub fn new(root: PathBuf) -> Self {
        let index = Self {
            root: Some(root),
            ..Self::default()
        };
        index.spawn_refresh();
        index
    }

    pub fn set_root(&mut self, root: PathBuf) {
        if self.root.as_ref() != Some(&root) {
            self.root = Some(root);
            self.shared = Arc::new((Mutex::new(SharedFileList::default()), Condvar::new()));
            self.scanning = Arc::new(AtomicBool::new(false));
            self.spawn_refresh();
        }
    }

    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Record a selected file path so future `@file` searches rank it higher.
    pub fn record_pick(&mut self, path: &str) {
        self.frecency.record(path);
    }

    /// Return up to `limit` workspace-relative POSIX paths matching `query`.
    pub fn search(&mut self, query: &str, limit: usize) -> Vec<String> {
        self.search_matches(query, limit)
            .into_iter()
            .map(|m| m.display_token())
            .collect()
    }

    /// Return up to `limit` ranked matches with optional `#start-end` anchor
    /// hints, frecency boost, and grapheme-aligned match highlight indices.
    pub fn search_matches(&mut self, query: &str, limit: usize) -> Vec<FileMatch> {
        let files = self.snapshot_files();
        if files.is_empty() || limit == 0 {
            return Vec::new();
        }
        let (path_query, anchor) = parse_query_anchor(query);
        if path_query.is_empty() {
            let mut items: Vec<FileMatch> = files
                .iter()
                .map(|path| FileMatch {
                    score: self.frecency.bonus(path),
                    path: path.clone(),
                    line_anchor: anchor.clone(),
                    match_indices: Vec::new(),
                })
                .collect();
            if items.iter().any(|m| m.score > 0) {
                items.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
            }
            items.truncate(limit);
            return items;
        }
        let mut scored: Vec<FileMatch> = files
            .iter()
            .filter_map(|path| {
                let (score, match_indices) = fuzzy_path_match(path_query, path)?;
                let boosted = score.saturating_add(self.frecency.bonus(path));
                Some(FileMatch {
                    path: path.clone(),
                    line_anchor: anchor.clone(),
                    match_indices,
                    score: boosted,
                })
            })
            .collect();
        scored.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.path.cmp(&b.path)));
        scored.truncate(limit);
        scored
    }

    /// Obtain the latest file snapshot without stalling the UI thread on
    /// periodic TTL refreshes. On a brand-new unpopulated index, waits briefly
    /// (up to 150ms) for the initial background walk to land.
    fn snapshot_files(&mut self) -> Arc<Vec<String>> {
        if self.root.is_none() {
            return Arc::new(Vec::new());
        }
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        let stale = guard
            .refreshed_at
            .is_none_or(|at| at.elapsed() >= INDEX_TTL);
        if stale {
            drop(guard);
            self.spawn_refresh();
            guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        }
        if !guard.ready {
            let wait_result =
                cvar.wait_timeout_while(guard, Duration::from_millis(150), |state| !state.ready);
            guard = wait_result
                .map(|(g, _)| g)
                .unwrap_or_else(|e| e.into_inner().0);
        }
        Arc::clone(&guard.files)
    }

    fn spawn_refresh(&self) {
        let Some(root) = self.root.clone() else {
            return;
        };
        if self
            .scanning
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let scanning_bg = Arc::clone(&self.scanning);
        let spawned = std::thread::Builder::new()
            .name("buildog-file-index".into())
            .spawn(move || {
                let files = walk_workspace_files(&root);
                let (lock, cvar) = &*shared;
                {
                    let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
                    guard.files = Arc::new(files);
                    guard.refreshed_at = Some(Instant::now());
                    guard.ready = true;
                }
                cvar.notify_all();
                scanning_bg.store(false, Ordering::Release);
            });
        if spawned.is_err() {
            self.scanning.store(false, Ordering::Release);
        }
    }
}

/// Buildog's working files in a project's `.buildog`, as opposed to the rules,
/// commands and settings a person writes there.
const BUILDOG_STATE: [&str; 5] = [
    "backups",
    "write.lock",
    "git-shadows",
    "tool-outputs",
    "worktrees",
];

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
            // What Buildog keeps for itself in a project is not the person's.
            let own = entry
                .path()
                .parent()
                .is_some_and(|dir| dir.file_name().is_some_and(|dir| dir == ".buildog"))
                && BUILDOG_STATE.iter().any(|state| name == *state);
            name != ".git" && !own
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

    for raw_ref in paths {
        let (rel, anchor) = parse_query_anchor(raw_ref);
        let rel = rel.to_owned();
        if !seen.insert(raw_ref.clone()) {
            continue;
        }
        // Valid workspace images are inserted as `Atom::Image` chips at pick
        // time; anything left here with an image extension is invalid/unreadable.
        if builder_core::domain::image::has_image_extension(Path::new(&rel)) {
            out.warnings
                .push(format!("@{rel} is not a valid image and was skipped"));
            continue;
        }
        let candidate = canonical_root.join(&rel);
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
        let mut text = match String::from_utf8(buf) {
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
        if let Some((start_ln, end_ln)) = anchor.as_deref().and_then(parse_anchor_range) {
            let sliced: Vec<&str> = text
                .lines()
                .enumerate()
                .filter_map(|(i, line)| {
                    let ln = i + 1;
                    (ln >= start_ln && ln <= end_ln).then_some(line)
                })
                .collect();
            if !sliced.is_empty() {
                text = sliced.join("\n");
            }
        }
        total_bytes += text.len();
        out.attached.push(raw_ref.clone());
        out.appendix
            .push_str(&format!("{ATTACHED_FILE}\"{raw_ref}\">\n{text}"));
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

        let anchored = index.search_matches("buf#1-1", 5);
        assert_eq!(anchored[0].path, "src/terminal/input/buffer.rs");
        assert_eq!(anchored[0].line_anchor.as_deref(), Some("1-1"));
        assert!(!anchored[0].match_indices.is_empty());
        assert_eq!(
            anchored[0].display_token(),
            "src/terminal/input/buffer.rs#1-1"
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
