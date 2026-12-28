//! Persistent bounded JSONL prompt history stored under Builder's data dir.
//!
//! Each submitted prompt is appended as a single JSON line so multi-line drafts
//! round-trip losslessly, partial trailing lines from a crash are ignored on
//! read, and compaction rewrites via a sibling temp file + rename.
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

/// File name inside Builder's data directory.
const HISTORY_FILE: &str = "prompt_history.jsonl";
/// Maximum entries kept in memory and after compaction.
pub const MAX_ENTRIES: usize = 500;
/// Maximum bytes read from disk on load, counted from the end of the file.
const MAX_LOAD_BYTES: u64 = 4 * 1024 * 1024;
/// Individual prompts larger than this stay in session memory only so giant
/// log pastes do not bloat disk history.
const MAX_PERSISTED_ENTRY_BYTES: usize = 64 * 1024;
/// Trigger atomic compaction once the file grows past this size or line count.
const COMPACT_BYTES: u64 = 1024 * 1024;
const COMPACT_LINES: usize = MAX_ENTRIES * 2;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    text: String,
}

#[derive(Debug, Clone)]
pub struct HistoryStore {
    path: PathBuf,
}

impl HistoryStore {
    pub fn in_dir(data_dir: &Path) -> Self {
        Self {
            path: data_dir.join(HISTORY_FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Load up to [`MAX_ENTRIES`] recent prompts, skipping any corrupt lines.
    pub fn load(&self) -> Vec<String> {
        let Ok(raw) = self.newest_bytes() else {
            return Vec::new();
        };
        let mut entries: Vec<String> = Vec::new();
        for line in raw.split(|byte| *byte == b'\n') {
            if let Ok(entry) = serde_json::from_slice::<Entry>(line)
                && !entry.text.trim().is_empty()
            {
                if entries.last().is_some_and(|prev| prev == &entry.text) {
                    continue;
                }
                entries.push(entry.text);
            }
        }
        if entries.len() > MAX_ENTRIES {
            entries.drain(..entries.len() - MAX_ENTRIES);
        }
        entries
    }

    /// The last [`MAX_LOAD_BYTES`] of the file. A line cut off at the start is
    /// no valid entry and is skipped like any other corrupt line.
    fn newest_bytes(&self) -> io::Result<Vec<u8>> {
        let mut file = fs::File::open(&self.path)?;
        let start = file.metadata()?.len().saturating_sub(MAX_LOAD_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut raw = Vec::new();
        file.take(MAX_LOAD_BYTES).read_to_end(&mut raw)?;
        Ok(raw)
    }

    /// Append one prompt entry safely, compacting atomically when the file
    /// grows past bounds. Errors are returned so callers may ignore them
    /// without disrupting interactive editing.
    pub fn append(&self, text: &str) -> io::Result<()> {
        if text.trim().is_empty() || text.len() > MAX_PERSISTED_ENTRY_BYTES {
            return Ok(());
        }
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let line = serde_json::to_string(&Entry {
            text: text.to_owned(),
        })
        .map_err(io::Error::other)?;

        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path)?;
        writeln!(file, "{line}")?;
        file.flush()?;
        drop(file);

        if self.needs_compaction() {
            let _ = self.compact();
        }
        Ok(())
    }

    fn needs_compaction(&self) -> bool {
        let Ok(meta) = fs::metadata(&self.path) else {
            return false;
        };
        if meta.len() >= COMPACT_BYTES {
            return true;
        }
        let Ok(file) = fs::File::open(&self.path) else {
            return false;
        };
        BufReader::new(file).lines().count() > COMPACT_LINES
    }

    /// Rewrite the history file atomically with only the latest [`MAX_ENTRIES`].
    pub fn compact(&self) -> io::Result<()> {
        let entries = self.load();
        let Some(parent) = self.path.parent() else {
            return Ok(());
        };
        let tmp = parent.join(format!("prompt_history-{}.tmp", uuid::Uuid::new_v4()));
        let result = (|| -> io::Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&tmp)?;
            for text in &entries {
                let line = serde_json::to_string(&Entry { text: text.clone() })
                    .map_err(io::Error::other)?;
                writeln!(file, "{line}")?;
            }
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &self.path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_multiline_prompts_dedups_adjacent_and_skips_corrupt_lines() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::in_dir(dir.path());
        store.append("first prompt").unwrap();
        store.append("first prompt").unwrap();
        store.append("line one\nline two\n🦀").unwrap();
        // Simulate a partial/corrupt line from an abrupt crash.
        let mut raw = OpenOptions::new().append(true).open(store.path()).unwrap();
        writeln!(raw, "{{\"text\":\"unterminated").unwrap();
        drop(raw);
        store.append("after crash").unwrap();

        let loaded = store.load();
        assert_eq!(
            loaded,
            vec!["first prompt", "line one\nline two\n🦀", "after crash"]
        );
    }

    #[test]
    fn an_unreadable_line_or_an_oversized_file_does_not_hide_the_newest_prompts() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::in_dir(dir.path());
        let mut raw = Vec::new();
        while (raw.len() as u64) < MAX_LOAD_BYTES + 1024 {
            raw.extend_from_slice(b"{\"text\":\"");
            raw.extend_from_slice(&[b'o'; 60 * 1024]);
            raw.extend_from_slice(b"\"}\n");
        }
        raw.extend_from_slice(b"\xff\xfe not text\n{\"text\":\"newest\"}\n");
        fs::write(store.path(), raw).unwrap();
        assert_eq!(store.load().last().map(String::as_str), Some("newest"));
        store.compact().unwrap();
        assert_eq!(store.load().last().map(String::as_str), Some("newest"));
    }

    #[test]
    fn oversized_entry_is_skipped_and_compaction_caps_entries() {
        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::in_dir(dir.path());
        store
            .append(&"x".repeat(MAX_PERSISTED_ENTRY_BYTES + 1))
            .unwrap();
        assert!(store.load().is_empty());

        for i in 0..(MAX_ENTRIES + 40) {
            store.append(&format!("prompt {i}")).unwrap();
        }
        store.compact().unwrap();
        let loaded = store.load();
        assert_eq!(loaded.len(), MAX_ENTRIES);
        assert_eq!(loaded.first().unwrap(), "prompt 40");
        assert_eq!(
            loaded.last().unwrap(),
            &format!("prompt {}", MAX_ENTRIES + 39)
        );
    }
}
