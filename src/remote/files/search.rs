//! Fuzzy workspace file search under [`Policy`].

use super::policy::{EntryKind, Policy, show};
use std::path::PathBuf;

/// As many entries as the terminal's `@` picker indexes. Entries the file policy
/// hides are not counted.
const SEARCH_WALK_LIMIT: usize = 20_000;
const SEARCH_MAX_DEPTH: usize = 10;

impl Policy {
    /// Recursively search visible files under the policy root using
    /// case-insensitive substring and fuzzy subsequence matching.
    pub(super) fn search(&self, query: &str, limit: usize) -> (Vec<(String, u64)>, bool) {
        let needle = query.trim().to_lowercase();
        let mut stack: Vec<(PathBuf, usize)> = vec![(self.root().to_path_buf(), 0)];
        let mut matches: Vec<(u32, String, u64)> = Vec::new();
        let mut visited = 0usize;
        let mut truncated = false;

        while let Some((dir, depth)) = stack.pop() {
            let Ok(read_dir) = std::fs::read_dir(&dir) else {
                continue;
            };
            let mut entries: Vec<String> = read_dir
                .filter_map(|e| e.ok()?.file_name().into_string().ok())
                .collect();
            entries.sort();
            for name in entries {
                let Some((kind, size)) = self.entry(&dir, &name) else {
                    continue;
                };
                visited += 1;
                if visited > SEARCH_WALK_LIMIT {
                    truncated = true;
                    break;
                }
                let Ok(rel) = dir.strip_prefix(self.root()) else {
                    continue;
                };
                let rel_path = rel.join(&name);
                match kind {
                    EntryKind::Dir => {
                        if depth < SEARCH_MAX_DEPTH {
                            stack.push((dir.join(&name), depth + 1));
                        }
                    }
                    EntryKind::File => {
                        let shown = show(&rel_path);
                        if let Some(score) = score_path(&shown, &needle) {
                            matches.push((score, shown, size.unwrap_or(0)));
                        }
                    }
                }
            }
            if truncated {
                break;
            }
        }
        matches.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.len().cmp(&b.1.len()))
                .then_with(|| a.1.cmp(&b.1))
        });
        if matches.len() > limit {
            truncated = true;
            matches.truncate(limit);
        }
        let files = matches
            .into_iter()
            .map(|(_, path, size)| (path, size))
            .collect();
        (files, truncated)
    }
}

/// Lower scores sort first: exact filename match, filename prefix, filename
/// substring, path substring, fuzzy subsequence. Returns `None` on no match.
fn score_path(path: &str, needle: &str) -> Option<u32> {
    if needle.is_empty() {
        return Some(100);
    }
    let lower = path.to_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == needle {
        return Some(0);
    }
    if base.starts_with(needle) {
        return Some(1);
    }
    if base.contains(needle) {
        return Some(2);
    }
    if lower.contains(needle) {
        return Some(3);
    }
    // Case-insensitive subsequence match with boundary bonus.
    let mut chars = needle.chars().peekable();
    let mut gaps = 0u32;
    let mut matched_any = false;
    for ch in lower.chars() {
        if chars.peek().is_some_and(|&want| want == ch) {
            chars.next();
            matched_any = true;
        } else if matched_any && chars.peek().is_some() {
            gaps = gaps.saturating_add(1);
        }
    }
    chars.peek().is_none().then_some(10u32.saturating_add(gaps))
}
