use super::*;
use builder_core::domain::code_index::{CodeIndexFile, CodeQuerySource};

fn snapshot(text: &str) -> CodeIndexSnapshot {
    let hash = builder_core::domain::memory::digest(text.as_bytes());
    CodeIndexSnapshot {
        snapshot_hash: hash.clone(),
        files: vec![CodeIndexFile {
            path: "arena.rs".into(),
            hash: hash.clone(),
            source_bytes: text.len(),
            language: "rust".into(),
        }],
        chunks: vec![CodeChunk {
            id: hash.clone(),
            path: "arena.rs".into(),
            file_hash: hash.clone(),
            content_hash: hash,
            language: "rust".into(),
            kind: "declaration".into(),
            start_line: 1,
            end_line: 1,
            symbols: vec!["shield_drop".into()],
            references: vec!["shield".into(), "drop".into()],
            content: text.into(),
        }],
        source_bytes: text.len(),
        skipped: 0,
    }
}

#[test]
fn complete_generation_is_searchable_and_failed_replacement_preserves_it() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let valid = snapshot("fn shield_drop() {}");
    assert!(store.code_index_replace(&writer, &valid).unwrap());
    assert_eq!(
        store
            .code_index_lexical("repo", &["shield".to_owned()], 10)
            .unwrap()[0]
            .0
            .path,
        "arena.rs"
    );
    let exact = store
        .code_index_symbol_chunks("repo", &["shield_drop".into()], 10)
        .unwrap();
    assert_eq!(exact[0].1, "shield_drop");
    assert_eq!(exact[0].2, "declaration");
    let mut invalid = snapshot("fn boss_collision() {}");
    invalid.files.clear();
    assert!(store.code_index_replace(&writer, &invalid).is_err());
    assert_eq!(
        store.code_index_status("repo").unwrap().unwrap().generation,
        1
    );
    assert_eq!(
        store
            .code_index_lexical("repo", &["shield".to_owned()], 10)
            .unwrap()[0]
            .0
            .content,
        "fn shield_drop() {}"
    );
    store
        .code_index_record_failure(&writer, "bounded scan failed\nsecret second line")
        .unwrap();
    let state = store.code_index_status("repo").unwrap().unwrap();
    assert_eq!(state.generation, 1);
    assert!(state.status.starts_with("refresh_failed:"));
    assert!(!state.status.contains('\n'));
}

#[test]
fn query_telemetry_is_bounded_and_aggregated_without_source_text() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let id = store
        .code_index_record_query(
            &writer,
            &CodeQueryTelemetry {
                session: "session".into(),
                source: CodeQuerySource::Tool,
                query: "shield drop".into(),
                elapsed_ms: 42,
                candidates: 5,
                returned: 0,
                stale_suppressed: 1,
                semantic: true,
                coverage: Some((4, 10)),
                result_paths: vec![],
            },
        )
        .unwrap();
    assert!(id > 0);
    assert_eq!(
        store.code_index_query_summary("repo").unwrap(),
        CodeQuerySummary {
            queries: 1,
            abstentions: 1,
            stale_suppressions: 1,
            average_elapsed_ms: 42,
            last_query_at: store
                .code_index_query_summary("repo")
                .unwrap()
                .last_query_at,
        }
    );
}

#[test]
fn history_replacement_is_atomic_searchable_and_content_addressed() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let snapshot = CodeHistorySnapshot {
        head: "abc".into(),
        snapshot_hash: "history-one".into(),
        entries: vec![CodeHistoryEntry {
            revision: "abc".into(),
            unix_time: 100,
            subject: "Reduce arena shield drops".into(),
            paths: vec!["src/arena.rs".into()],
        }],
    };
    assert!(store.code_history_replace(&writer, &snapshot).unwrap());
    assert!(!store.code_history_replace(&writer, &snapshot).unwrap());
    let hits = store
        .code_history_lexical("repo", &["shield".to_owned()], 10)
        .unwrap();
    assert_eq!(hits[0].0.paths, ["src/arena.rs"]);
    let invalid = CodeHistorySnapshot {
        entries: vec![CodeHistoryEntry {
            revision: String::new(),
            ..snapshot.entries[0].clone()
        }],
        snapshot_hash: "history-two".into(),
        ..snapshot
    };
    assert!(store.code_history_replace(&writer, &invalid).is_err());
    assert_eq!(
        store
            .code_history_lexical("repo", &["shield".to_owned()], 10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn vectors_are_tracked_per_fingerprint_and_removed_paths_mark_the_index_stale() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let valid = snapshot("fn shield_drop() {}");
    assert!(store.code_index_replace(&writer, &valid).unwrap());
    let hash = valid.chunks[0].content_hash.clone();

    assert_eq!(
        store.code_index_vector_coverage("repo", "fp-a").unwrap(),
        (0, 1)
    );
    let pending = store
        .code_index_pending_vectors("repo", "fp-a", 10)
        .unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].content_hash, hash);
    assert!(
        store
            .code_index_dense("repo", "fp-a", 10)
            .unwrap()
            .is_empty()
    );

    assert!(
        store.code_index_set_vectors(&writer, "fp-a", &[]).is_err(),
        "an empty batch is a bug, not a no-op"
    );
    assert!(
        store
            .code_index_set_vectors(&writer, "fp-a", &[("missing".into(), vec![0.5, 0.5])])
            .is_err(),
        "a vector for a chunk that is gone is refused"
    );
    assert!(
        store
            .code_index_set_vectors(&writer, "fp-a", &[(hash.clone(), vec![f32::NAN, 0.5])])
            .is_err(),
        "non-finite vectors are refused"
    );
    assert!(
        store
            .code_index_set_vectors(&writer, "fp-a", &[(hash.clone(), vec![])])
            .is_err(),
        "empty vectors are refused"
    );
    assert_eq!(
        store.code_index_vector_coverage("repo", "fp-a").unwrap(),
        (0, 1),
        "a refused batch writes nothing"
    );

    store
        .code_index_set_vectors(&writer, "fp-a", &[(hash.clone(), vec![0.25, -0.5, 1.0])])
        .unwrap();
    assert_eq!(
        store.code_index_vector_coverage("repo", "fp-a").unwrap(),
        (1, 1)
    );
    assert_eq!(
        store.code_index_vector_coverage("repo", "fp-b").unwrap(),
        (0, 1),
        "another embedding model has its own vectors"
    );
    assert!(
        store
            .code_index_pending_vectors("repo", "fp-a", 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .code_index_pending_vectors("repo", "fp-b", 10)
            .unwrap()
            .len(),
        1
    );
    let dense = store.code_index_dense("repo", "fp-a", 10).unwrap();
    assert_eq!(dense.len(), 1);
    assert_eq!(dense[0].0.path, "arena.rs");
    assert_eq!(dense[0].1, vec![0.25, -0.5, 1.0]);
    store
        .code_index_set_vectors(&writer, "fp-a", &[(hash.clone(), vec![1.0, 0.0])])
        .unwrap();
    assert_eq!(
        store.code_index_dense("repo", "fp-a", 10).unwrap()[0].1,
        vec![1.0, 0.0],
        "re-embedding replaces the stored vector"
    );

    let chunks = store
        .code_index_chunks_for_paths("repo", &["arena.rs".into(), "missing.rs".into()], 4)
        .unwrap();
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].path, "arena.rs");
    assert!(
        store
            .code_index_chunks_for_paths("repo", &vec!["x".to_owned(); 101], 1)
            .is_err()
    );
    assert!(
        store
            .code_index_symbol_chunks("repo", &vec!["x".to_owned(); 33], 1)
            .is_err()
    );

    store.code_index_remove_path(&writer, "arena.rs").unwrap();
    assert!(
        store
            .code_index_lexical("repo", &["shield".to_owned()], 10)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .code_index_symbol_chunks("repo", &["shield_drop".into()], 10)
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store.code_index_vector_coverage("repo", "fp-a").unwrap(),
        (0, 0)
    );
    assert!(
        store
            .code_index_chunks_for_paths("repo", &["arena.rs".into()], 4)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .code_index_dense("repo", "fp-a", 10)
            .unwrap()
            .is_empty()
    );
    let state = store.code_index_status("repo").unwrap().unwrap();
    assert_eq!(state.generation, 1);
    assert_eq!(state.status, "stale");
}

#[test]
fn search_terms_are_quoted_as_phrases_so_they_are_never_query_syntax() {
    assert_eq!(
        match_any(&["say \"hi\"".into(), "NEAR".into()]),
        "\"say \"\"hi\"\"\" OR \"NEAR\""
    );
    assert_eq!(match_any(&[]), "");
}

#[test]
fn record_failure_clips_multibyte_utf8_without_panicking() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let detail = format!("{}…tail", "a".repeat(499));
    store.code_index_record_failure(&writer, &detail).unwrap();
    let state = store.code_index_status("repo").unwrap().unwrap();
    assert_eq!(state.status, format!("refresh_failed: {}", "a".repeat(499)));
}

#[test]
fn chunks_for_paths_and_symbol_chunks_preserve_ordering_and_deduplicate() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let snapshot = CodeIndexSnapshot {
        snapshot_hash: "multi".into(),
        files: vec![
            CodeIndexFile {
                path: "a.rs".into(),
                hash: "ha".into(),
                source_bytes: 20,
                language: "rust".into(),
            },
            CodeIndexFile {
                path: "b.rs".into(),
                hash: "hb".into(),
                source_bytes: 20,
                language: "rust".into(),
            },
        ],
        chunks: vec![
            CodeChunk {
                id: "a2".into(),
                path: "a.rs".into(),
                file_hash: "ha".into(),
                content_hash: "ca2".into(),
                language: "rust".into(),
                kind: "declaration".into(),
                start_line: 20,
                end_line: 25,
                symbols: vec!["Alpha".into()],
                references: vec![],
                content: "fn alpha_late() {}".into(),
            },
            CodeChunk {
                id: "a1".into(),
                path: "a.rs".into(),
                file_hash: "ha".into(),
                content_hash: "ca1".into(),
                language: "rust".into(),
                kind: "declaration".into(),
                start_line: 1,
                end_line: 5,
                symbols: vec!["Alpha".into()],
                references: vec![],
                content: "fn alpha_early() {}".into(),
            },
            CodeChunk {
                id: "b1".into(),
                path: "b.rs".into(),
                file_hash: "hb".into(),
                content_hash: "cb1".into(),
                language: "rust".into(),
                kind: "declaration".into(),
                start_line: 1,
                end_line: 5,
                symbols: vec!["Beta".into()],
                references: vec!["alpha".into()],
                content: "fn beta() { alpha(); }".into(),
            },
        ],
        source_bytes: 40,
        skipped: 0,
    };
    assert!(store.code_index_replace(&writer, &snapshot).unwrap());

    // Empty inputs return empty results without error.
    assert!(
        store
            .code_index_chunks_for_paths("repo", &[], 2)
            .unwrap()
            .is_empty()
    );
    assert!(
        store
            .code_index_symbol_chunks("repo", &[], 10)
            .unwrap()
            .is_empty()
    );

    // Caller path ordering and per-path start_line cap are preserved.
    let ordered = store
        .code_index_chunks_for_paths(
            "repo",
            &["b.rs".into(), "missing.rs".into(), "a.rs".into()],
            1,
        )
        .unwrap();
    let ids: Vec<&str> = ordered.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(ids, vec!["b1", "a1"]);

    // Case-variant duplicate symbols are deduplicated and declarations rank first.
    let hits = store
        .code_index_symbol_chunks("repo", &["ALPHA".into(), "alpha".into()], 10)
        .unwrap();
    let hit_ids: Vec<(&str, &str)> = hits
        .iter()
        .map(|(chunk, _, role)| (chunk.id.as_str(), role.as_str()))
        .collect();
    assert_eq!(
        hit_ids,
        vec![
            ("a1", "declaration"),
            ("a2", "declaration"),
            ("b1", "reference")
        ]
    );
}

/// Two files, `a.rs` and `b.rs`, with one chunk each per given text.
fn checkout(a: &[&str], b: &[&str]) -> CodeIndexSnapshot {
    let digest = |text: &str| builder_core::domain::memory::digest(text.as_bytes());
    let mut files = Vec::new();
    let mut chunks = Vec::new();
    for (path, texts) in [("a.rs", a), ("b.rs", b)] {
        if texts.is_empty() {
            continue;
        }
        let hash = digest(&texts.join("\n"));
        files.push(CodeIndexFile {
            path: path.into(),
            hash: hash.clone(),
            source_bytes: 1,
            language: "rust".into(),
        });
        for (index, text) in texts.iter().enumerate() {
            chunks.push(CodeChunk {
                id: digest(&format!("{path}{index}{hash}")),
                path: path.into(),
                file_hash: hash.clone(),
                content_hash: digest(&format!("{path}{text}")),
                language: "rust".into(),
                kind: "declaration".into(),
                start_line: index + 1,
                end_line: index + 1,
                symbols: vec![(*text).into()],
                references: vec![],
                content: (*text).into(),
            });
        }
    }
    CodeIndexSnapshot {
        snapshot_hash: digest(&format!("{a:?}{b:?}")),
        files,
        chunks,
        source_bytes: 2,
        skipped: 0,
    }
}

/// The text found for `term` by full text and by symbol, which must agree.
fn found(store: &Store, term: &str) -> Vec<String> {
    let terms = [term.to_owned()];
    let text = |chunk: CodeChunk| chunk.content;
    let lexical: Vec<_> = store
        .code_index_lexical("repo", &terms, 10)
        .unwrap()
        .into_iter()
        .map(|(chunk, _)| text(chunk))
        .collect();
    let symbols: Vec<_> = store
        .code_index_symbol_chunks("repo", &terms, 10)
        .unwrap()
        .into_iter()
        .map(|(chunk, ..)| text(chunk))
        .collect();
    assert_eq!(lexical, symbols, "{term}");
    lexical
}

fn rows(store: &Store, table: &str) -> i64 {
    store
        .index("repo")
        .unwrap()
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

#[test]
fn publishing_rewrites_only_the_files_that_changed() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    store
        .code_index_replace(&writer, &checkout(&["one", "two"], &["three"]))
        .unwrap();
    let generation = |store: &Store, path: &str| -> i64 {
        store
            .index("repo")
            .unwrap()
            .query_row(
                "SELECT generation FROM code_index_files WHERE path=?1",
                [path],
                |row| row.get(0),
            )
            .unwrap()
    };

    // An edit, with the unchanged file's rows after the ones it replaces.
    store
        .code_index_replace(&writer, &checkout(&["one", "four", "five"], &["three"]))
        .unwrap();
    assert_eq!(generation(&store, "a.rs"), 2);
    assert_eq!(generation(&store, "b.rs"), 1, "b.rs was written again");
    assert!(found(&store, "two").is_empty());
    for text in ["one", "three", "four", "five"] {
        assert_eq!(found(&store, text), [text]);
    }
    assert_eq!(rows(&store, "code_index_fts"), 4);

    // A file dropped from the index comes back though its hash is the same.
    store.code_index_remove_path(&writer, "b.rs").unwrap();
    assert!(found(&store, "three").is_empty());
    assert_eq!(rows(&store, "code_index_fts"), 3);
    store
        .code_index_replace(&writer, &checkout(&["one", "four", "five"], &["three"]))
        .unwrap();
    assert_eq!(found(&store, "three"), ["three"]);

    // A deleted file leaves nothing behind.
    store
        .code_index_replace(&writer, &checkout(&[], &["three"]))
        .unwrap();
    assert!(found(&store, "one").is_empty());
    for table in ["files", "chunks", "fts", "symbols"] {
        assert_eq!(rows(&store, &format!("code_index_{table}")), 1, "{table}");
    }
}

#[test]
fn an_index_whose_chunks_were_renumbered_is_rebuilt() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    store
        .code_index_replace(&writer, &checkout(&["one"], &["three"]))
        .unwrap();
    store
        .index("repo")
        .unwrap()
        .execute("UPDATE code_index_chunks SET rowid=rowid+10", [])
        .unwrap();
    store
        .code_index_replace(&writer, &checkout(&["two"], &["three"]))
        .unwrap();
    assert!(found(&store, "one").is_empty());
    for text in ["two", "three"] {
        assert_eq!(found(&store, text), [text]);
    }
    assert_eq!(rows(&store, "code_index_fts"), 2);
}

#[test]
fn dense_top_k_ranks_and_filters_in_two_phases() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let snap = checkout(&["alpha", "beta"], &["gamma"]);
    assert!(store.code_index_replace(&writer, &snap).unwrap());
    let vectors: Vec<(String, Vec<f32>)> = vec![
        (snap.chunks[0].content_hash.clone(), vec![1.0, 0.0]),
        (snap.chunks[1].content_hash.clone(), vec![0.6, 0.8]),
        (snap.chunks[2].content_hash.clone(), vec![0.0, 1.0]),
    ];
    store
        .code_index_set_vectors(&writer, "fp-1", &vectors)
        .unwrap();

    let hits = store
        .code_index_dense_top_k("repo", "fp-1", &[1.0, 0.0], 0.5, 100, 2)
        .unwrap();
    let contents: Vec<&str> = hits.iter().map(|(c, _)| c.content.as_str()).collect();
    assert_eq!(contents, vec!["alpha", "beta"]);
    assert!(hits[0].1 > hits[1].1);

    let top1 = store
        .code_index_dense_top_k("repo", "fp-1", &[1.0, 0.0], 0.5, 100, 1)
        .unwrap();
    assert_eq!(top1.len(), 1);
    assert_eq!(top1[0].0.content, "alpha");

    // Extreme `top_k` values must not overflow BinaryHeap capacity calculation.
    let unbounded = store
        .code_index_dense_top_k("repo", "fp-1", &[1.0, 0.0], 0.5, usize::MAX, usize::MAX)
        .unwrap();
    assert_eq!(unbounded.len(), 2);
}

#[test]
fn the_first_symbol_asked_for_is_not_crowded_out_by_a_common_one() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    let writer = store.try_code_index_lock("repo").unwrap().unwrap();
    let mut many = snapshot("fn new() {}");
    let (file, chunk) = (many.files[0].clone(), many.chunks[0].clone());
    (many.files, many.chunks) = (0..6)
        .map(|at| {
            let path = if at == 5 {
                "z.rs".to_owned()
            } else {
                format!("a{at}.rs")
            };
            let (mut file, mut chunk) = (file.clone(), chunk.clone());
            file.path.clone_from(&path);
            chunk.id = format!("chunk-{at}");
            chunk.path = path;
            chunk.symbols = vec![if at == 5 { "ShieldDrop" } else { "new" }.into()];
            (file, chunk)
        })
        .unzip();
    assert!(store.code_index_replace(&writer, &many).unwrap());
    let hits = store
        .code_index_symbol_chunks("repo", &["ShieldDrop".into(), "new".into()], 3)
        .unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0].1, "ShieldDrop");
}
