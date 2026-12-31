//! Panels for `builder memory` and `/memory` on a terminal. Every one is a
//! [`panel::render`], which strips control bytes from each label and value and
//! measures width in terminal cells, so a stored note cannot repaint the screen.
//!
//! What a note is shown as comes only from what is stored: its kind, whether
//! it is pinned, the kind of its strongest evidence, and the confidence the
//! consolidation rule gives it now.

use super::panel::{self, Row};
use super::short_path;
use builder_app::memory::{
    ConsolidationReport,
    ops::{self, Entry, Found, Scope, SearchResult},
};
use builder_config::{EmbeddingBackend, MemorySettings};
use builder_core::domain::memory::{Memory, TaskState};

/// How the settings read to a person.
pub fn backend_label(settings: &MemorySettings) -> &'static str {
    if !settings.enabled {
        return "off";
    }
    match settings.embedding_backend {
        EmbeddingBackend::Local => "local embeddings",
        EmbeddingBackend::Lexical => "keyword only",
        EmbeddingBackend::Remote => "remote embeddings",
    }
}

/// `finding · pinned · file`: stored facts only, in a fixed order.
pub fn tags(memory: &Memory) -> String {
    let mut parts = vec![ops::kind_name(memory.kind)];
    if memory.pinned {
        parts.push("pinned");
    }
    if let Some(kind) = ops::strongest_evidence(memory) {
        parts.push(ops::evidence_name(kind));
    }
    parts.join(" · ")
}

fn row(entry: &Entry) -> Row {
    let memory = &entry.memory;
    panel::field(
        &memory.key,
        format!(
            "{} · {}% · rev #{} · {}",
            tags(memory),
            entry.percent(),
            memory.revision,
            memory.text
        ),
    )
}

pub fn enabled(settings: &MemorySettings, width: usize) -> String {
    let rows = [
        panel::field("Status", "enabled"),
        panel::field("Backend", backend_label(settings)),
        panel::note("Restart running sessions to load memory settings."),
    ];
    panel::render("Memory Enabled", "", &rows, width)
}

pub fn disabled(width: usize) -> String {
    let rows = [
        panel::field("Status", "disabled"),
        panel::note("Stored memories are retained and return if you re-enable memory."),
    ];
    panel::render("Memory Disabled", "", &rows, width)
}

pub fn status(settings: &MemorySettings, project: usize, user: usize, width: usize) -> String {
    let mut rows = vec![
        panel::section("Runtime"),
        panel::field(
            "State",
            if settings.enabled {
                "enabled"
            } else {
                "disabled"
            },
        ),
        panel::field("Backend", backend_label(settings)),
        panel::section("Records"),
        panel::field("Project notes", panel::count(project)),
        panel::field("@user preferences", panel::count(user)),
        panel::field("Total active", panel::count(project + user)),
    ];
    if let Some(directory) = &settings.local_model_dir {
        rows.push(panel::field("Local model", short_path(directory)));
    }
    rows.push(panel::section("Storage"));
    rows.push(panel::note(
        "SQLite with retained revision history; memory never grants permissions.",
    ));
    panel::render(
        "Memory Status",
        &format!("{project} project · {user} @user"),
        &rows,
        width,
    )
}

pub fn list(scope: Scope, entries: &[Entry], width: usize) -> String {
    let rows: Vec<Row> = if entries.is_empty() {
        vec![panel::note(format!(
            "No active memories stored in {} scope.",
            scope.label()
        ))]
    } else {
        entries.iter().map(row).collect()
    };
    panel::render(
        "Memories",
        &format!("{} · {} notes", scope.label(), entries.len()),
        &rows,
        width,
    )
}

pub fn get(entry: &Entry, width: usize) -> String {
    let memory = &entry.memory;
    let evidence = if memory.evidence.is_empty() {
        "none".to_owned()
    } else {
        memory
            .evidence
            .iter()
            .map(|e| e.path.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let origin = if memory.origin_session.is_empty() {
        "manual".to_owned()
    } else {
        memory.origin_session.chars().take(8).collect()
    };
    let rows = [
        panel::section("Content"),
        panel::field("Key", &memory.key),
        panel::field("Kind", tags(memory)),
        panel::field("Text", &memory.text),
        panel::section("Metadata"),
        panel::field("Revision", format!("#{}", memory.revision)),
        panel::field("Confidence", format!("{}%", entry.percent())),
        panel::field("Evidence", evidence),
        panel::field("Origin", origin),
        panel::field(
            "Created",
            if memory.created_at.is_empty() {
                "-"
            } else {
                &memory.created_at
            },
        ),
    ];
    panel::render(
        "Memory",
        &format!("{} · rev #{}", entry.scope.label(), memory.revision),
        &rows,
        width,
    )
}

pub fn missing(scope: Scope, key: &str, width: usize) -> String {
    let rows = [panel::note(format!(
        "No active memory '{key}' in {} scope.",
        scope.label()
    ))];
    panel::render("Memory", scope.label(), &rows, width)
}

pub fn task(task: Option<&TaskState>, width: usize) -> String {
    let rows = match task {
        None => vec![panel::note("No saved task state for this session.")],
        Some(task) => {
            let mut rows = vec![panel::field("Next action", &task.next_action)];
            rows.extend(task.questions.iter().map(|q| panel::field("Question", q)));
            rows.push(panel::field("Source seq", format!("#{}", task.source_seq)));
            rows
        }
    };
    panel::render("Task State", "", &rows, width)
}

pub fn refreshed(session: &str, extracted: bool, records: usize, width: usize) -> String {
    let rows = [
        panel::field("Session", session),
        panel::field(
            "Extracted",
            if extracted {
                "new findings"
            } else {
                "nothing new"
            },
        ),
        panel::field("Project notes", panel::count(records)),
    ];
    panel::render("Memory Refreshed", "", &rows, width)
}

pub fn indexed(width: usize) -> String {
    let rows = [panel::note(
        "Indexed up to two missing vectors; repeat to drain the queue.",
    )];
    panel::render("Memory Indexed", "", &rows, width)
}

pub fn search(query: &str, result: &SearchResult, width: usize) -> String {
    let mut rows: Vec<Row> = result
        .notes
        .iter()
        .map(|found| match found {
            Found::Fresh(memory) => panel::field(
                &memory.key,
                format!("{} · fresh · {}", tags(memory), memory.text),
            ),
            Found::Stale { key, paths, .. } => {
                panel::field(key, format!("stale lead · re-read {}", paths.join(", ")))
            }
        })
        .collect();
    if rows.is_empty() {
        rows.push(panel::note("No memories matched."));
    }
    panel::render(
        &format!("Memory Search · {query}"),
        &format!("{} · {} results", result.retrieval, result.notes.len()),
        &rows,
        width,
    )
}

pub fn remembered(memory: &Memory, width: usize) -> String {
    let rows = [
        panel::field("Key", &memory.key),
        panel::field("Scope", Scope::User.label()),
        panel::field("Revision", format!("#{}", memory.revision)),
        panel::field("Text", &memory.text),
    ];
    panel::render("Preference Saved", Scope::User.label(), &rows, width)
}

pub fn forgotten(scope: Scope, memory: &Memory, width: usize) -> String {
    let rows = [
        panel::field("Forgotten", &memory.key),
        panel::field("Scope", scope.label()),
        panel::field("Last revision", format!("#{}", memory.revision)),
        panel::note("Original transcript and revision audit history remain intact."),
    ];
    panel::render("Memory Forgotten", scope.label(), &rows, width)
}

pub fn pinned(scope: Scope, memory: &Memory, width: usize) -> String {
    let rows = [
        panel::field("Key", &memory.key),
        panel::field("Scope", scope.label()),
        panel::field("Pinned", if memory.pinned { "yes" } else { "no" }),
        panel::field("Revision", format!("#{}", memory.revision)),
    ];
    panel::render(
        if memory.pinned {
            "Memory Pinned"
        } else {
            "Memory Unpinned"
        },
        scope.label(),
        &rows,
        width,
    )
}

pub fn consolidated(report: &ConsolidationReport, width: usize) -> String {
    let rows = [
        panel::field("Scanned", panel::count(report.scanned)),
        panel::field("Merged duplicates", panel::count(report.merged_duplicates)),
        panel::field("Pruned stale", panel::count(report.pruned_stale)),
        panel::field("Pruned for capacity", panel::count(report.pruned_capacity)),
        panel::field("Pins preserved", panel::count(report.preserved_pins)),
    ];
    panel::render("Memory Consolidated", "project", &rows, width)
}

/// One line for a toast or a REPL confirmation.
pub fn consolidation_summary(report: &ConsolidationReport) -> String {
    format!(
        "Consolidated {} notes: merged {}, pruned {} stale and {} for capacity, kept {} pinned",
        report.scanned,
        report.merged_duplicates,
        report.pruned_stale,
        report.pruned_capacity,
        report.preserved_pins
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::memory::{Evidence, EvidenceKind, MemoryKind};
    use unicode_width::UnicodeWidthStr;

    fn memory(key: &str, text: &str) -> Memory {
        Memory {
            key: key.into(),
            revision: 2,
            kind: MemoryKind::Finding,
            text: text.into(),
            evidence: vec![Evidence {
                session: "s".into(),
                seq: 1,
                call_id: "c".into(),
                path: "src/a.rs".into(),
                hash: "h".into(),
                kind: EvidenceKind::ShellResolution,
            }],
            origin_session: "a1b2c3d4e5f6".into(),
            origin_seq: 1,
            created_at: "2026-12-09T20:00:00Z".into(),
            pinned: true,
            confidence: Some(0.9),
            last_verified_at: None,
        }
    }

    fn entry(key: &str, text: &str) -> Entry {
        Entry {
            scope: Scope::Project,
            memory: memory(key, text),
            confidence: 0.9,
        }
    }

    fn plain(panel: &str) -> String {
        console::strip_ansi_codes(panel).into_owned()
    }

    #[test]
    fn status_panel_shows_counts_and_backend() {
        let settings = MemorySettings {
            enabled: true,
            embedding_backend: EmbeddingBackend::Local,
            ..MemorySettings::default()
        };
        let text = plain(&status(&settings, 12, 4, 80));
        assert!(text.contains("Memory Status"), "{text}");
        assert!(text.contains("12 project · 4 @user"), "{text}");
        assert!(text.contains("local embeddings"), "{text}");
        assert!(text.contains("Total active       16"), "{text}");
    }

    #[test]
    fn enabled_and_disabled_panels_state_the_new_setting() {
        let on = plain(&enabled(&MemorySettings::default(), 80));
        assert!(
            on.contains("Memory Enabled") && on.contains("Restart running"),
            "{on}"
        );
        let off = plain(&disabled(80));
        assert!(
            off.contains("Memory Disabled") && off.contains("retained"),
            "{off}"
        );
    }

    #[test]
    fn list_panel_shows_stored_kind_pin_evidence_and_decayed_confidence() {
        let text = plain(&list(Scope::Project, &[entry("rates", "returns 0.5")], 80));
        assert!(text.contains("finding · pinned · command"), "{text}");
        assert!(text.contains("90% · rev #2"), "{text}");
        assert!(
            text.contains("1 notes") || text.contains("1 note"),
            "{text}"
        );
        let empty = plain(&list(Scope::User, &[], 80));
        assert!(
            empty.contains("No active memories stored in @user scope"),
            "{empty}"
        );
    }

    #[test]
    fn get_panel_shows_metadata() {
        let text = plain(&get(&entry("rates", "returns 0.5"), 80));
        assert!(text.contains("Memory") && text.contains("rev #2"), "{text}");
        assert!(
            text.contains("a1b2c3d4") && !text.contains("a1b2c3d4e5"),
            "{text}"
        );
        assert!(text.contains("src/a.rs"), "{text}");
        assert!(text.contains("90%"), "{text}");
    }

    #[test]
    fn search_panel_lists_fresh_notes_and_stale_leads() {
        let result = SearchResult {
            retrieval: "hybrid".into(),
            notes: vec![
                Found::Fresh(Box::new(memory("rates", "returns 0.5"))),
                Found::Stale {
                    key: "old".into(),
                    revision: 1,
                    paths: vec!["src/main.rs".into()],
                },
            ],
            raw: serde_json::Value::Null,
        };
        let text = plain(&search("cargo test", &result, 80));
        assert!(text.contains("Memory Search · cargo test"), "{text}");
        assert!(text.contains("hybrid · 2 results"), "{text}");
        assert!(text.contains("stale lead"), "{text}");
        let none = SearchResult {
            retrieval: "lexical".into(),
            notes: vec![],
            raw: serde_json::Value::Null,
        };
        assert!(plain(&search("x", &none, 80)).contains("No memories matched"));
    }

    #[test]
    fn missing_task_refreshed_and_indexed_panels_report_plainly() {
        let none = plain(&missing(Scope::Project, "nope", 80));
        assert!(
            none.contains("No active memory 'nope' in project scope"),
            "{none}"
        );
        let state = TaskState {
            next_action: "run the tests".into(),
            questions: vec!["which crate?".into()],
            source_seq: 7,
        };
        let shown = plain(&task(Some(&state), 80));
        assert!(
            shown.contains("run the tests") && shown.contains("which crate?"),
            "{shown}"
        );
        assert!(plain(&task(None, 80)).contains("No saved task state"));
        let refreshed = plain(&refreshed("abc123", true, 9, 80));
        assert!(
            refreshed.contains("Memory Refreshed") && refreshed.contains("Extracted"),
            "{refreshed}"
        );
        assert!(plain(&indexed(80)).contains("Memory Indexed"));
    }

    #[test]
    fn remember_forget_pin_and_consolidate_panels_confirm_the_action() {
        let m = memory("rates", "returns 0.5");
        let saved = plain(&remembered(&m, 80));
        assert!(
            saved.contains("Preference Saved") && saved.contains("#2"),
            "{saved}"
        );
        let gone = plain(&forgotten(Scope::User, &m, 80));
        assert!(
            gone.contains("Memory Forgotten") && gone.contains("@user"),
            "{gone}"
        );
        let pin = plain(&pinned(Scope::Project, &m, 80));
        assert!(pin.contains("Memory Pinned"), "{pin}");
        let report = ConsolidationReport {
            scanned: 5,
            merged_duplicates: 1,
            pruned_stale: 2,
            pruned_capacity: 0,
            preserved_pins: 1,
            ..Default::default()
        };
        let done = plain(&consolidated(&report, 80));
        assert!(
            done.contains("Memory Consolidated") && done.contains("Merged duplicates"),
            "{done}"
        );
        assert!(consolidation_summary(&report).contains("merged 1, pruned 2 stale"));
    }

    #[test]
    fn a_key_or_text_carrying_escape_sequences_is_neutralized_in_every_panel() {
        let hostile = entry("evil\x1b[2Jkey", "text \x1b[2J\x1b]0;owned\x07 end");
        let result = SearchResult {
            retrieval: "lexical".into(),
            notes: vec![Found::Fresh(Box::new(hostile.memory.clone()))],
            raw: serde_json::Value::Null,
        };
        let panels = [
            list(Scope::Project, std::slice::from_ref(&hostile), 80),
            get(&hostile, 80),
            search("q\x1b[2J", &result, 80),
            remembered(&hostile.memory, 80),
            forgotten(Scope::Project, &hostile.memory, 80),
            pinned(Scope::Project, &hostile.memory, 80),
        ];
        for panel in panels {
            // Styling the panel adds is allowed; stored bytes must not add any.
            let bare = console::strip_ansi_codes(&panel);
            assert!(
                !bare.contains('\x1b') && !bare.contains('\x07'),
                "{panel:?}"
            );
            assert!(!panel.contains("[2J"), "{panel:?}");
        }
    }

    #[test]
    fn wide_characters_are_measured_in_cells_and_never_overflow_the_panel() {
        let wide = entry("日本語のキー", &"全角文字のメモ。".repeat(12));
        let text = plain(&list(Scope::Project, &[wide], 48));
        for line in text.lines() {
            assert!(line.width() <= 48, "{} cells: {line:?}", line.width());
        }
        assert!(text.contains("日本語"), "{text}");
    }
}
