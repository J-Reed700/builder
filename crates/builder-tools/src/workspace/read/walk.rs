//! Deterministic workspace file walking, glob normalization, and ignored-file hints.

use super::super::{Workspace, paths};
use anyhow::Result;
use builder_core::text::{ELLIPSIS, clip_marked};
use globset::Glob;
use ignore::WalkBuilder;
use std::path::{Path, PathBuf};

/// Opens the answer of a search or listing whose glob named no file.
pub(crate) const NO_FILES: &str = "No files matched glob ";
/// Most entries looked at to say whether a glob that named no file names an
/// ignored one.
const MAX_IGNORED_WALK: usize = 10_000;

impl Workspace {
    /// The files a model means by `glob`, matched against paths relative to the
    /// workspace: a folder is every file under it, a literal file inside the
    /// workspace is escaped so bracketed names like `src/[id]/b.txt` match,
    /// and an absolute path inside the workspace or one starting `./` is
    /// turned into the relative path it stands for. Paths outside the
    /// workspace (such as `/` or `../other`) are never probed or widened.
    pub(super) fn selection(&self, glob: &str) -> String {
        let path = Path::new(glob);
        let owned_relative;
        let relative = if path.is_absolute() {
            let stripped = match path.strip_prefix(&self.root) {
                Ok(rel) => Some(rel.to_path_buf()),
                Err(_) => paths::canonicalize_existing_prefix(path)
                    .strip_prefix(&self.root)
                    .ok()
                    .map(Path::to_path_buf),
            };
            let Some(rel) = stripped else {
                return glob.to_owned();
            };
            if rel.as_os_str().is_empty() {
                return "**".to_owned();
            }
            let Some(text) = rel.to_str() else {
                return glob.to_owned();
            };
            owned_relative = if cfg!(windows) {
                text.replace('\\', "/")
            } else {
                text.to_owned()
            };
            owned_relative.as_str()
        } else if cfg!(windows) {
            owned_relative = glob.replace('\\', "/");
            owned_relative.as_str()
        } else {
            glob
        };
        let mut relative = relative;
        let mut had_dot_prefix = false;
        while let Some(rest) = relative.strip_prefix("./") {
            relative = rest;
            had_dot_prefix = true;
        }
        let trimmed = relative.trim_end_matches('/');
        if trimmed == "." || (trimmed.is_empty() && had_dot_prefix) {
            return "**".to_owned();
        }
        let safe_to_stat = !trimmed.is_empty()
            && !Path::new(trimmed).components().any(|c| {
                matches!(
                    c,
                    std::path::Component::ParentDir
                        | std::path::Component::RootDir
                        | std::path::Component::Prefix(_)
                )
            });
        if safe_to_stat {
            let candidate = self.root.join(trimmed);
            if let Ok(meta) = std::fs::symlink_metadata(&candidate)
                && !meta.file_type().is_symlink()
            {
                if meta.is_dir() {
                    return format!("{}/**", globset::escape(trimmed));
                }
                if !relative.ends_with('/') && meta.is_file() {
                    return globset::escape(trimmed);
                }
            }
        }
        relative.to_owned()
    }

    /// Stream non-ignored, non-protected regular files in deterministic path
    /// order without eagerly collecting the whole tree into memory.
    pub(super) fn walk_files(
        &self,
        glob: Option<&str>,
    ) -> Result<impl Iterator<Item = PathBuf> + '_> {
        let matcher = glob
            .map(|s| Glob::new(&self.selection(s)).map(|g| g.compile_matcher()))
            .transpose()?;
        let walker = WalkBuilder::new(&self.root)
            .hidden(true)
            .require_git(false)
            .follow_links(false)
            .sort_by_file_path(|a, b| a.cmp(b))
            .build();
        Ok(walker.filter_map(move |entry| {
            let entry = entry.ok()?;
            if !entry.file_type().is_some_and(|t| t.is_file()) {
                return None;
            }
            let relative = entry.path().strip_prefix(&self.root).ok()?;
            if self.is_protected(relative) {
                return None;
            }
            if matcher.as_ref().is_none_or(|m| m.is_match(relative)) {
                Some(relative.to_path_buf())
            } else {
                None
            }
        }))
    }

    pub(crate) fn files(&self, glob: Option<&str>) -> Result<Vec<PathBuf>> {
        Ok(self.walk_files(glob)?.collect())
    }

    /// The answer when `glob` names no file the walk goes through. A file it
    /// leaves out (ignored or hidden) that the glob does name is pointed to:
    /// it exists, and nothing was learned about what is in it.
    pub(super) fn no_files_note(&self, glob: &str) -> String {
        let mut note = format!(
            "{NO_FILES}`{}`, so nothing was searched.",
            clip_marked(glob, 200, ELLIPSIS)
        );
        if let Some(left_out) = self.ignored_match(glob) {
            note.push_str(&format!(
                " It does match files left out as ignored or hidden, such as {}. Read those by path with read_file, or search them with shell.",
                left_out.display()
            ));
        }
        note
    }

    /// The first file `glob` names among those the walk leaves out, protected
    /// and gated files excepted.
    fn ignored_match(&self, glob: &str) -> Option<PathBuf> {
        let selected = self.selection(glob);
        let matcher = Glob::new(&selected).ok()?.compile_matcher();
        let mut walk_root = self.root.clone();
        let mut prefix = PathBuf::new();
        for segment in selected.split('/') {
            if segment.is_empty()
                || segment == "."
                || segment == ".."
                || segment.eq_ignore_ascii_case(".git")
                || segment.eq_ignore_ascii_case(".builder")
                || segment.contains(['*', '?', '[', ']', '{', '}', '\\'])
            {
                break;
            }
            let next_prefix = prefix.join(segment);
            let next_path = self.root.join(&next_prefix);
            let Ok(meta) = std::fs::symlink_metadata(&next_path) else {
                break;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                break;
            }
            prefix = next_prefix;
            walk_root = next_path;
        }
        WalkBuilder::new(&walk_root)
            .standard_filters(false)
            .follow_links(false)
            .sort_by_file_name(|a, b| a.cmp(b))
            .filter_entry(|entry| {
                !entry.file_name().to_str().is_some_and(|name| {
                    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case(".builder")
                })
            })
            .build()
            .take(MAX_IGNORED_WALK)
            .filter_map(Result::ok)
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_file()))
            .filter_map(|entry| {
                let relative = entry.path().strip_prefix(&self.root).ok()?;
                Some(relative.to_path_buf())
            })
            .find(|relative| {
                matcher.is_match(relative)
                    && !self.is_protected(relative)
                    && !builder_config::trust::is_gated_path(relative)
                    && !builder_config::trust::is_protected_git_path(relative)
            })
    }
}
