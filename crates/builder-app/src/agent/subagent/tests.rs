mod progress_tests {
    use super::super::{progress::Progress, spec::PROGRESS_INTERVAL};
    use crate::agent::{AgentEvent, SubagentActivity};
    use builder_provider::Event;
    use std::time::Instant;

    fn model(event: Event) -> AgentEvent {
        AgentEvent::Model(event)
    }

    fn finished(detail: &str) -> AgentEvent {
        AgentEvent::ToolFinished {
            name: "read_file".into(),
            detail: detail.into(),
            note: None,
            failed: false,
        }
    }

    #[test]
    fn reports_model_phases_between_tool_calls() {
        let mut progress = Progress::default();
        let start = Instant::now();
        let attempt = model(Event::Attempt {
            number: 1,
            maximum: 3,
        });
        assert_eq!(
            progress.observe(attempt, start),
            Some(SubagentActivity::Waiting)
        );
        let reading = model(Event::PromptProgress {
            processed: 4000,
            total: 98000,
        });
        assert_eq!(
            progress.observe(reading, start),
            Some(SubagentActivity::Reading {
                processed: 4000,
                total: 98000
            })
        );
        assert_eq!(
            progress.observe(model(Event::Reasoning("…".into())), start),
            Some(SubagentActivity::Thinking)
        );
        assert_eq!(
            progress.observe(finished("a.rs"), start),
            Some(SubagentActivity::Tool {
                name: "read_file".into(),
                detail: "a.rs".into()
            })
        );
        assert_eq!((progress.rounds, progress.actions), (1, 1));
    }

    #[test]
    fn streamed_data_is_throttled_but_finished_calls_never_are() {
        let mut progress = Progress::default();
        let start = Instant::now();
        let thinking = || model(Event::Reasoning("token".into()));
        assert!(progress.observe(thinking(), start).is_some());
        assert!(progress.observe(thinking(), start).is_none());
        let later = start + PROGRESS_INTERVAL;
        assert!(progress.observe(thinking(), later).is_some());
        assert!(progress.observe(finished("a.rs"), later).is_some());
        assert!(progress.observe(finished("b.rs"), later).is_some());
        assert_eq!(progress.actions, 2);
    }

    #[test]
    fn progress_counts_timings_only_usage_and_ignores_auxiliary_usage() {
        use builder_core::domain::protocol::{Timings, Usage};

        let mut progress = Progress::default();
        let now = Instant::now();
        let timings_only = Usage {
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            cache_creation_tokens: None,
            timings: Some(Timings {
                cache_n: Some(600),
                prompt_n: Some(400),
                predicted_n: Some(80),
                prompt_per_second: None,
                predicted_per_second: Some(35.0),
            }),
        };
        assert!(
            progress
                .observe(model(Event::Usage(timings_only)), now)
                .is_none()
        );
        assert_eq!(progress.total_tokens, 1_080);

        // Auxiliary compaction/memory usage must not inflate subagent main tokens.
        let aux = Usage {
            prompt_tokens: Some(9_999),
            completion_tokens: Some(500),
            ..Usage::default()
        };
        assert!(
            progress
                .observe(
                    AgentEvent::AuxiliaryUsage {
                        model: "m".into(),
                        local: true,
                        usage: aux
                    },
                    now
                )
                .is_none()
        );
        assert_eq!(progress.total_tokens, 1_080);
    }

    #[test]
    fn progress_tracks_context_updated_budget_used_without_prompt_size_overwrite() {
        use builder_core::domain::context::ContextAccounting;

        let mut progress = Progress::default();
        let now = Instant::now();

        // Fallback before any ContextUpdated event.
        assert!(
            progress
                .observe(AgentEvent::PromptSize { tokens: 12_000 }, now)
                .is_none()
        );
        assert_eq!(progress.context_used, 12_000);

        let accounting = ContextAccounting {
            conversation: 30_000,
            images: 2_000,
            overhead: 6_000,
            reserved_output: 8_000,
            window: 100_000,
            compact_at_percent: 80,
            calibrated: true,
        };
        assert!(
            progress
                .observe(AgentEvent::ContextUpdated(accounting), now)
                .is_none()
        );
        assert_eq!(progress.context_used, accounting.budget_used());

        // Subsequent PromptSize must not clobber the authoritative budget_used.
        assert!(
            progress
                .observe(AgentEvent::PromptSize { tokens: 38_000 }, now)
                .is_none()
        );
        assert_eq!(progress.context_used, 46_000);
    }

    #[test]
    fn compaction_requests_are_not_rounds_and_retries_are_not_new_rounds() {
        let mut progress = Progress::default();
        let mut now = Instant::now();
        let mut observe = |progress: &mut Progress, event| {
            now += PROGRESS_INTERVAL;
            progress.observe(event, now)
        };
        let attempt = |number| model(Event::Attempt { number, maximum: 3 });
        observe(&mut progress, attempt(1));
        observe(&mut progress, attempt(2));
        assert_eq!(progress.rounds, 1);

        let compacting = AgentEvent::Compacting {
            before: 90_000,
            context_tokens: 100_000,
        };
        assert_eq!(
            observe(&mut progress, compacting),
            Some(SubagentActivity::Compacting { fraction: 0.0 })
        );
        assert_eq!(
            observe(&mut progress, attempt(1)),
            Some(SubagentActivity::Compacting { fraction: 0.0 })
        );
        let summarizing = AgentEvent::CompactionProgress {
            fraction: 0.5,
            fragment: 1,
            stage: crate::agent::SummaryStage::Waiting,
        };
        observe(&mut progress, summarizing);
        assert_eq!(
            observe(&mut progress, model(Event::Reasoning("…".into()))),
            Some(SubagentActivity::Compacting { fraction: 0.5 })
        );
        assert_eq!(progress.rounds, 1);

        let compacted = AgentEvent::Compacted {
            before: 90_000,
            after: 20_000,
            context_tokens: 100_000,
        };
        assert_eq!(observe(&mut progress, compacted), None);
        assert_eq!(
            observe(&mut progress, attempt(1)),
            Some(SubagentActivity::Waiting)
        );
        assert_eq!(progress.rounds, 2);
    }
}

mod evidence_tests {
    use super::super::{
        report::{clip, evidence, final_answer},
        spec::MAX_REPORT_BYTES,
    };
    use builder_core::domain::protocol::{Function, Message, Role, ToolCall};
    use serde_json::json;

    fn call(id: &str, name: &str, arguments: serde_json::Value) -> Message {
        let mut message = Message::text(Role::Assistant, "");
        message.tool_calls.push(ToolCall {
            id: id.into(),
            kind: "function".into(),
            function: Function {
                name: name.into(),
                arguments: arguments.to_string(),
            },
        });
        message
    }

    #[test]
    fn a_clipped_report_says_where_it_was_cut_within_the_limit() {
        assert_eq!(clip("short", 10), "short");
        let clipped = clip(&"é".repeat(100), 60);
        assert!(clipped.len() <= 60, "{}", clipped.len());
        assert!(
            clipped.ends_with("\n[report truncated to 60 bytes]"),
            "{clipped}"
        );
    }

    #[test]
    fn the_final_answer_is_the_last_tool_free_assistant_message() {
        let mut history = vec![
            Message::text(Role::User, "go"),
            Message::text(Role::Assistant, "Report text"),
        ];
        assert_eq!(final_answer(&history).as_deref(), Some("Report text"));
        history.push(call("c1", "read_file", json!({"path":"a.rs"})));
        assert_eq!(
            final_answer(&history),
            None,
            "a pending call is not an answer"
        );
        history.push(Message::text(Role::Assistant, "   "));
        assert_eq!(final_answer(&history), None, "blank text is not an answer");
    }

    #[test]
    fn evidence_lists_reads_once_and_clips_findings_to_the_report_budget() {
        let mut history = vec![Message::text(Role::User, "map the DI surface")];
        let mut record = |id: &str, name: &str, arguments: serde_json::Value, result: &str| {
            history.push(call(id, name, arguments));
            history.push(Message::tool(id, result.into()));
        };
        record("r1", "read_file", json!({"path":"a.rs"}), "1|fn a() {}");
        record("r2", "read_file", json!({"path":"a.rs"}), "1|fn a() {}");
        record(
            "r3",
            "read_file",
            json!({"path":"b.rs"}),
            "ERROR: not found",
        );
        record(
            "s1",
            "search",
            json!({"query":"needle"}),
            "a.rs:1: needle\n\n a.rs:9: needle again\nb.rs:3: needle",
        );
        record("l1", "list_files", json!({"glob":"*.toml"}), "   ");
        record(
            "s2",
            "search",
            json!({"query":"gone"}),
            "ERROR: too broad\nignored",
        );
        record(
            "c1",
            "search",
            json!({"query":"late"}),
            "CANCELLED: interrupted",
        );
        let huge = (0..2000)
            .map(|line| format!("src/file{line}.rs:{line}: {}", "x".repeat(200)))
            .collect::<Vec<_>>()
            .join("\n");
        record("s3", "search", json!({"query":"everything"}), &huge);
        history.push(Message::tool("orphan", "no call".into()));

        let text = evidence(
            " Map DI surface ",
            "2bc461f7-0000-4000-8000-000000000000",
            9,
            "  Reached the budget\nsecond line  ",
            &history,
        );
        assert!(
            text.starts_with(
                "Subagent evidence · Map DI surface · 9 tool calls · session 2bc461f7\n"
            ),
            "{text}"
        );
        assert!(text.contains("(Reached the budget second line)"), "{text}");
        assert!(
            text.contains("\nRead (1): "),
            "a repeated read is listed once: {text}"
        );
        assert!(
            text.contains("\nSearches and listings, in order:\n"),
            "{text}"
        );
        assert!(text.contains("1. read_file"), "{text}");
        assert!(text.contains(" → ERROR: not found\n"), "{text}");
        assert!(text.contains(" → 3 lines\n   a.rs:1: needle\n"), "{text}");
        assert!(text.contains(" → no results\n"), "{text}");
        assert!(text.contains(" → ERROR: too broad\n"), "{text}");
        assert!(!text.contains("CANCELLED"), "{text}");
        assert!(text.contains(" → 2000 lines\n"), "{text}");
        assert!(
            text.contains(" more\n"),
            "the oversized search is cut: {text}"
        );
        assert!(!text.contains("src/file1999.rs"), "{text}");
        assert!(text.len() < MAX_REPORT_BYTES, "{}", text.len());

        let reads_only = evidence("x", "abcdefgh-session", 1, "r", &history[..3]);
        assert!(
            reads_only.ends_with("Read (1): read a.rs\n") || reads_only.contains("Read (1): "),
            "{reads_only}"
        );
        assert!(
            !reads_only.contains("Searches and listings"),
            "{reads_only}"
        );
    }
}

mod finalize_tests {
    use super::super::finalize::{
        FinalizePolicy, WorktreeFinalizeInput, finalize_readonly_outcome, finalize_worktree_outcome,
    };
    use crate::agent::worktree::IsolatedWorktree;
    use anyhow::Result;
    use builder_core::domain::{
        execution::ToolOutcome,
        protocol::Message,
        session::{
            FileCheckpointRepository, HistoryPage, JournalRepository, TurnFileCheckpoint,
            TurnFileCheckpointInput,
        },
        subagent::SubagentStatus,
        todo::List,
    };
    use std::{
        cell::Cell,
        collections::{HashMap, HashSet},
    };

    const SESSION: &str = "2bc461f7-0000-4000-8000-000000000000";
    const PARENT_SESSION: &str = "11111111-0000-4000-8000-000000000000";
    const POLICIES: [FinalizePolicy; 2] = [FinalizePolicy::Strict, FinalizePolicy::Lenient];

    fn unreadable() -> Result<Vec<Message>> {
        anyhow::bail!("history unreadable")
    }

    fn init_git_repo(dir: &std::path::Path) {
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ][..],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir)
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    /// Minimal journal/checkpoint stub whose `history_messages` always fails.
    struct FailingHistoryStore;

    impl JournalRepository for FailingHistoryStore {
        fn history_page(&self, _: &str, _: i64, _: bool) -> Result<HistoryPage> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn chat_tip(&self, _: &str) -> Result<i64> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn chat_pending(&self, _: &str) -> Result<bool> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn messages(&self, _: &str) -> Result<Vec<Message>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn history_messages(&self, _: &str) -> Result<Vec<Message>> {
            unreadable()
        }
        fn archived_messages(&self, _: &str) -> Result<Vec<Message>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn checkpoint_messages(&self, _: &str) -> Result<Option<Vec<Message>>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn checkpoint(&mut self, _: &str, _: &[Message], _: &[Message]) -> Result<()> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn append(&mut self, _: &str, _: &Message) -> Result<()> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn user_sources(&self, _: &str) -> Result<Vec<(i64, Message)>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn latest_user_seq(&self, _: &str) -> Result<i64> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn tool_result_seqs(&self, _: &str) -> Result<HashMap<String, i64>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn turn_context(&self, _: &str) -> Result<Option<String>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn todos(&self, _: &str) -> Result<Option<List>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
    }

    impl FileCheckpointRepository for FailingHistoryStore {
        fn record_turn_file_checkpoint(&mut self, _: &TurnFileCheckpointInput<'_>) -> Result<bool> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn turn_file_checkpoints_from(&self, _: &str, _: i64) -> Result<Vec<TurnFileCheckpoint>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn turn_file_checkpoints_for_session(&self, _: &str) -> Result<Vec<TurnFileCheckpoint>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
        fn backups_to_keep(&self, _: &str) -> Result<HashSet<String>> {
            unimplemented!("not called by finalize_worktree_outcome")
        }
    }

    #[test]
    fn a_written_report_never_reads_the_childs_history() {
        for policy in POLICIES {
            let read = Cell::new(false);
            let done = finalize_readonly_outcome(
                policy,
                "look",
                SESSION,
                2,
                Ok("Found it.".into()),
                || {
                    read.set(true);
                    unreadable()
                },
            )
            .unwrap();
            assert!(!read.get(), "{policy:?}");
            assert_eq!(done.status, SubagentStatus::Completed);
            assert!(done.report.ends_with("\n\nFound it."), "{}", done.report);
        }
    }

    /// Evidence needs the history: under `Strict` a failed read fails the call,
    /// under `Lenient` the evidence is written without it.
    #[test]
    fn an_unreadable_history_fails_only_under_strict_policy() {
        let stopped = || Err(anyhow::anyhow!("output limit"));
        let error = finalize_readonly_outcome(
            FinalizePolicy::Strict,
            "look",
            SESSION,
            2,
            stopped(),
            unreadable,
        )
        .err()
        .unwrap();
        assert_eq!(format!("{error:#}"), "history unreadable");

        let done = finalize_readonly_outcome(
            FinalizePolicy::Lenient,
            "look",
            SESSION,
            2,
            stopped(),
            unreadable,
        )
        .unwrap();
        assert_eq!(done.status, SubagentStatus::Failed);
        assert_eq!(done.error.as_deref(), Some("output limit"));
        assert!(
            done.report
                .starts_with("Subagent evidence · look · 2 tool calls · session 2bc461f7"),
            "{}",
            done.report
        );
    }

    /// With no report and nothing gathered, `Strict` fails with the error under
    /// what stopped; `Lenient` records the error as it is.
    #[test]
    fn a_child_that_never_reported_or_called_a_tool() {
        let error = finalize_readonly_outcome(
            FinalizePolicy::Strict,
            "look",
            SESSION,
            0,
            Err(anyhow::anyhow!("model offline")),
            unreadable,
        )
        .err()
        .unwrap();
        assert_eq!(
            format!("{error:#}"),
            "Subagent stopped before reporting: model offline"
        );

        let done = finalize_readonly_outcome(
            FinalizePolicy::Lenient,
            "look",
            SESSION,
            0,
            Err(anyhow::anyhow!("model offline")),
            unreadable,
        )
        .unwrap();
        assert_eq!(done.status, SubagentStatus::Failed);
        assert_eq!(done.outcome, ToolOutcome::Failed);
        assert_eq!(done.error.as_deref(), Some("model offline"));
        assert_eq!(
            done.report,
            "ERROR: Subagent stopped before reporting: model offline"
        );
    }

    /// When `worktree.changed_files()` fails, `Strict` propagates the error and
    /// `Lenient` falls back to empty changes/diff while preserving the report.
    #[tokio::test]
    async fn worktree_changed_files_failure_respects_finalize_policy() {
        let repo = tempfile::tempdir().unwrap();
        init_git_repo(repo.path());
        let workspace = builder_tools::Workspace::unenforced(repo.path()).unwrap();

        // Strict: propagates the changed_files() error.
        let mut strict_wt = IsolatedWorktree::create(repo.path()).unwrap();
        std::fs::remove_dir_all(strict_wt.path()).unwrap();
        let expected = format!("{:#}", strict_wt.changed_files().unwrap_err());
        let mut store = FailingHistoryStore;
        let err = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Strict,
                description: "edit",
                session: SESSION,
                parent_session: PARENT_SESSION,
                calls: 1,
                apply_patch: false,
                parent_workspace: &workspace,
            },
            &mut store,
            &mut strict_wt,
            Ok("Child report text.".into()),
        )
        .await
        .err()
        .expect("Strict policy must propagate changed_files() failure");
        assert_eq!(format!("{err:#}"), expected);

        // Lenient: treats failed changed_files()/diff() as empty and keeps the report.
        let mut lenient_wt = IsolatedWorktree::create(repo.path()).unwrap();
        std::fs::remove_dir_all(lenient_wt.path()).unwrap();
        assert!(lenient_wt.changed_files().is_err());
        let done = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Lenient,
                description: "edit",
                session: SESSION,
                parent_session: PARENT_SESSION,
                calls: 1,
                apply_patch: false,
                parent_workspace: &workspace,
            },
            &mut store,
            &mut lenient_wt,
            Ok("Child report text.".into()),
        )
        .await
        .expect("Lenient policy must preserve the child report");
        assert_eq!(done.status, SubagentStatus::Completed);
        assert_eq!(done.outcome, ToolOutcome::Succeeded);
        assert_eq!(done.error, None);
        assert!(
            done.report.contains("Child report text."),
            "{}",
            done.report
        );
        assert!(
            done.report.contains("- Changed files: none"),
            "{}",
            done.report
        );
    }

    /// When `written` is `Err` and either `calls > 0` or `!changed_files.is_empty()`,
    /// a failing `child_store.history_messages()` propagates under `Strict` and
    /// falls back cleanly under `Lenient` while preserving the child's outcome.
    #[tokio::test]
    async fn worktree_unreadable_history_respects_finalize_policy() {
        let repo = tempfile::tempdir().unwrap();
        init_git_repo(repo.path());
        let workspace = builder_tools::Workspace::unenforced(repo.path()).unwrap();
        let mut store = FailingHistoryStore;

        // Branch 1: calls > 0, no changed files.
        let mut strict_calls_wt = IsolatedWorktree::create(repo.path()).unwrap();
        let err = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Strict,
                description: "edit",
                session: SESSION,
                parent_session: PARENT_SESSION,
                calls: 2,
                apply_patch: false,
                parent_workspace: &workspace,
            },
            &mut store,
            &mut strict_calls_wt,
            Err(anyhow::anyhow!("output limit")),
        )
        .await
        .err()
        .expect("Strict policy must propagate history_messages() failure");
        assert_eq!(format!("{err:#}"), "history unreadable");

        let mut lenient_calls_wt = IsolatedWorktree::create(repo.path()).unwrap();
        let done = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Lenient,
                description: "edit",
                session: SESSION,
                parent_session: PARENT_SESSION,
                calls: 2,
                apply_patch: false,
                parent_workspace: &workspace,
            },
            &mut store,
            &mut lenient_calls_wt,
            Err(anyhow::anyhow!("output limit")),
        )
        .await
        .expect("Lenient policy must fall back when history_messages() fails");
        assert_eq!(done.status, SubagentStatus::Failed);
        assert_eq!(done.error.as_deref(), Some("output limit"));
        assert!(
            done.report.starts_with(
                "Subagent evidence · edit · worktree · 2 tool calls · session 2bc461f7"
            ),
            "{}",
            done.report
        );
        assert!(done.report.contains("(output limit)"), "{}", done.report);

        // Branch 2: calls == 0, !changed_files.is_empty().
        let mut strict_files_wt = IsolatedWorktree::create(repo.path()).unwrap();
        std::fs::write(strict_files_wt.path().join("note.txt"), "draft\n").unwrap();
        let err = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Strict,
                description: "edit",
                session: SESSION,
                parent_session: PARENT_SESSION,
                calls: 0,
                apply_patch: true,
                parent_workspace: &workspace,
            },
            &mut store,
            &mut strict_files_wt,
            Err(anyhow::anyhow!("output limit")),
        )
        .await
        .err()
        .expect("Strict policy must propagate history_messages() failure when files changed");
        assert_eq!(format!("{err:#}"), "history unreadable");

        let mut lenient_files_wt = IsolatedWorktree::create(repo.path()).unwrap();
        std::fs::write(lenient_files_wt.path().join("note.txt"), "draft\n").unwrap();
        let done = finalize_worktree_outcome(
            WorktreeFinalizeInput {
                policy: FinalizePolicy::Lenient,
                description: "edit",
                session: SESSION,
                parent_session: PARENT_SESSION,
                calls: 0,
                apply_patch: true,
                parent_workspace: &workspace,
            },
            &mut store,
            &mut lenient_files_wt,
            Err(anyhow::anyhow!("output limit")),
        )
        .await
        .expect("Lenient policy must preserve child outcome and changed files");
        assert_eq!(done.status, SubagentStatus::Failed);
        assert_eq!(done.outcome, ToolOutcome::Failed);
        assert_eq!(done.error.as_deref(), Some("output limit"));
        assert!(
            done.report.starts_with(
                "Subagent evidence · edit · worktree · 0 tool calls · session 2bc461f7"
            ),
            "{}",
            done.report
        );
        assert!(done.report.contains("A note.txt"), "{}", done.report);
        assert!(
            done.report.contains("unfinished changes were not applied"),
            "{}",
            done.report
        );
        assert!(
            !repo.path().join("note.txt").exists(),
            "unfinished worktree changes must never be applied to parent"
        );
    }
}

/// Direct delegation uses [`FinalizePolicy::Strict`]: what would cost a
/// managed worker ([`FinalizePolicy::Lenient`]) only part of its report fails
/// the parent's tool call.
mod foreground_strictness_tests {
    use super::super::spec::WorktreeSubagentRequest;
    use crate::agent::{Agent, AgentEvent, ApprovalMode};
    use anyhow::Result;
    use builder_config::Profile;
    use builder_core::domain::{
        execution::ToolOutcome,
        protocol::{Function, Message, Role, ToolCall},
        session::SessionRepository,
        subagent::{SubagentIsolation, SubagentRepository},
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use serde_json::Value;
    use std::cell::RefCell;

    /// Answers every request, the child's own included, with `answer`.
    struct Model<F>(F);

    impl<F: Fn() -> Result<Message> + Send + Sync> Provider for Model<F> {
        async fn context_capacity_for(&self, _: &str) -> Option<usize> {
            Some(131_072)
        }

        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            (self.0)()
        }
    }

    fn parent<F: Fn() -> Result<Message> + Send + Sync>(
        dir: &std::path::Path,
        answer: F,
    ) -> (Store, Agent<Model<F>>) {
        let mut store = Store::open(dir).unwrap();
        let session = store.create("s", "local", dir, "system").unwrap();
        let agent = Agent::new(
            Model(answer),
            Profile::default(),
            builder_tools::Workspace::unenforced(dir).unwrap(),
            session,
            ApprovalMode::Trust,
            None,
        );
        (store, agent)
    }

    fn call() -> ToolCall {
        ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: Function::default(),
        }
    }

    #[tokio::test]
    async fn a_child_that_never_reported_or_called_a_tool_fails_the_call() {
        let dir = tempfile::tempdir().unwrap();
        let (store, agent) = parent(dir.path(), || anyhow::bail!("model offline"));
        let mut emit = |_: AgentEvent| {};
        let emit = RefCell::new(&mut emit as &mut dyn FnMut(AgentEvent));

        let result = agent
            .delegate(&store, &call(), "look", "find it", None, &emit)
            .await;

        let error = format!("{:#}", result.expect_err("the call fails"));
        assert!(
            error.starts_with("Subagent stopped before reporting: "),
            "{error}"
        );
        assert!(error.contains("model offline"), "{error}");
    }

    /// The directory is no git repository, so asking for a worktree would fail.
    #[tokio::test]
    async fn a_read_only_persona_asked_to_use_a_worktree_runs_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let personas = dir.path().join(".buildog/agents");
        std::fs::create_dir_all(&personas).unwrap();
        std::fs::write(
            personas.join("auditor.md"),
            "---\nname: auditor\ndescription: Audits\nread_only: true\n---\nAudit.\n",
        )
        .unwrap();
        let (store, agent) = parent(dir.path(), || {
            Ok(Message::text(Role::Assistant, "Child report text."))
        });
        let agents = builder_tools::extensions::agents::AgentRegistry::discover_trusted(
            None,
            Some(dir.path()),
            true,
        )
        .unwrap();
        let agent = agent.with_extensions(
            crate::agent::mcp_bridge::ExtensionRuntime::from_parts(
                builder_tools::extensions::mcp::McpManager::new(
                    dir.path().to_path_buf(),
                    Default::default(),
                ),
                builder_tools::extensions::skills::SkillRegistry::empty(),
            )
            .with_agents(agents),
        );
        let mut emit = |_: AgentEvent| {};
        let emit = RefCell::new(&mut emit as &mut dyn FnMut(AgentEvent));

        let done = agent
            .delegate_worktree(
                &store,
                &call(),
                WorktreeSubagentRequest {
                    description: "@auditor check auth",
                    prompt: "work",
                    apply_patch: true,
                    model: None,
                },
                &emit,
            )
            .await
            .unwrap();

        assert_eq!(done.outcome, ToolOutcome::Succeeded);
        assert!(
            done.report.contains("Child report text."),
            "{}",
            done.report
        );
        assert!(!done.report.contains("Worktree changes"), "{}", done.report);
        assert!(!dir.path().join(".buildog/worktrees").exists());
        let children = store.list_subagents(&agent.session).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].isolation, SubagentIsolation::ReadOnly);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_worktree_that_cannot_be_read_back_fails_the_call() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        let dir = tempfile::tempdir().unwrap();
        for args in [
            &["init", "-q"][..],
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                "base",
            ][..],
        ] {
            let status = std::process::Command::new("git")
                .args(args)
                .current_dir(dir.path())
                .status()
                .unwrap();
            assert!(status.success());
        }
        let worktrees = dir.path().join(".buildog/worktrees");
        let unreadable = AtomicBool::new(false);
        // The child leaves a file in its worktree that the diff cannot read,
        // then reports.
        let (store, agent) = parent(dir.path(), || {
            for entry in std::fs::read_dir(&worktrees).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    let file = path.join("unreadable.txt");
                    std::fs::write(&file, "x").unwrap();
                    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
                        .unwrap();
                    unreadable.store(std::fs::File::open(&file).is_err(), Ordering::SeqCst);
                }
            }
            Ok(Message::text(Role::Assistant, "Child report text."))
        });
        let mut emit = |_: AgentEvent| {};
        let emit = RefCell::new(&mut emit as &mut dyn FnMut(AgentEvent));

        let result = agent
            .delegate_worktree(
                &store,
                &call(),
                WorktreeSubagentRequest {
                    description: "edit",
                    prompt: "work",
                    apply_patch: false,
                    model: None,
                },
                &emit,
            )
            .await;
        if !unreadable.load(Ordering::SeqCst) {
            eprintln!("skipped: running as root, so nothing is unreadable");
            return;
        }

        let error = format!("{:#}", result.err().expect("the call fails"));
        assert!(error.contains("Permission denied"), "{error}");
    }

    #[tokio::test]
    async fn delegate_worktree_with_read_only_custom_persona_skips_worktree_and_records_readonly() {
        use builder_core::domain::subagent::{SubagentIsolation, SubagentRepository};
        use builder_tools::extensions::{
            agents::{AgentRegistry, AgentScope, CustomAgent},
            mcp::{McpConfig, McpManager},
            skills::SkillRegistry,
        };

        // Plain (non-git) directory: creating a git worktree would fail.
        let dir = tempfile::tempdir().unwrap();
        let ws_agents = dir.path().join(".buildog/agents");
        std::fs::create_dir_all(&ws_agents).unwrap();
        std::fs::write(
            ws_agents.join("auditor.md"),
            "---\nname: auditor\ndescription: Read-only auditor\nread_only: true\ntools: [read_file]\n---\nAudit code.\n",
        )
        .unwrap();

        let agents = AgentRegistry::discover_trusted(None, Some(dir.path()), true).unwrap();
        assert_eq!(agents.len(), 1);
        let _: &CustomAgent = agents.get("auditor").unwrap();
        assert_eq!(
            agents.get("auditor").unwrap().scope,
            AgentScope::WorkspaceBuilder
        );

        let extensions = crate::agent::mcp_bridge::ExtensionRuntime::from_parts(
            McpManager::new(dir.path().to_path_buf(), McpConfig::default()),
            SkillRegistry::empty(),
        )
        .with_agents(agents);

        let (store, agent) = parent(dir.path(), || {
            Ok(Message::text(Role::Assistant, "Read-only audit report."))
        });
        let agent = agent.with_extensions(extensions);
        let parent_session = agent.session.clone();

        let mut emit = |_: AgentEvent| {};
        let emit = RefCell::new(&mut emit as &mut dyn FnMut(AgentEvent));

        let result = agent
            .delegate_worktree(
                &store,
                &call(),
                WorktreeSubagentRequest {
                    description: "@auditor audit repo",
                    prompt: "Inspect everything",
                    apply_patch: true,
                    model: None,
                },
                &emit,
            )
            .await
            .expect("read-only persona must succeed without creating a git worktree");

        assert!(
            result.report.contains("Read-only audit report."),
            "{}",
            result.report
        );
        assert!(
            !dir.path().join(".buildog/worktrees").exists(),
            "no worktree directory may be created for a read_only persona"
        );
        let children = store.list_subagents(&parent_session).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].isolation, SubagentIsolation::ReadOnly);
    }
}

mod worktree_child_tests {
    use crate::agent::{Agent, ApprovalMode, worktree::IsolatedWorktree};
    use anyhow::Result;
    use builder_config::Profile;
    use builder_core::domain::protocol::Message;
    use builder_provider::{Event, Provider};
    use serde_json::Value;

    #[test]
    fn the_worktree_child_inherits_the_parents_sandbox_policy() {
        let repo = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@t")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@t")
                .output()
                .unwrap();
            assert!(out.status.success());
        };
        git(&["init"]);
        std::fs::write(repo.path().join("a.txt"), "a").unwrap();
        git(&["add", "."]);
        git(&["commit", "-m", "init"]);
        let worktree = IsolatedWorktree::create(repo.path()).unwrap();

        let agent = |sandbox: builder_tools::SandboxPolicy| {
            Agent::new(
                Unreachable,
                Profile::default(),
                builder_tools::Workspace::unenforced(repo.path())
                    .unwrap()
                    .with_sandbox(sandbox),
                String::new(),
                ApprovalMode::Trust,
                None,
            )
        };
        let strict = agent(builder_tools::SandboxPolicy::strict())
            .worktree_child_workspace(&worktree)
            .unwrap();
        assert_eq!(strict.sandbox(), &builder_tools::SandboxPolicy::strict());
        let open = agent(builder_tools::SandboxPolicy::default())
            .worktree_child_workspace(&worktree)
            .unwrap();
        assert_eq!(
            open.sandbox().mode,
            builder_tools::security::sandbox::SandboxMode::Disabled
        );
    }

    struct Unreachable;

    impl Provider for Unreachable {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            unreachable!("the test never contacts a model")
        }
    }
}

mod child_model_tests {
    use super::super::{run::trim_messages_for_report, spec::CONCLUDE};
    use crate::agent::{Agent, AgentEvent, ApprovalMode};
    use anyhow::Result;
    use builder_config::{ModelSettings, Profile, SessionRuntimeConfig};
    use builder_core::domain::{
        protocol::{Function, Message, Role, ToolCall},
        session::SessionRepository,
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use serde_json::Value;
    use std::{cell::RefCell, sync::Mutex};

    /// Serves any model, reports each model's own window, and notes what each
    /// request asked for.
    #[derive(Default)]
    struct Host {
        asked: Mutex<Vec<(String, usize)>>,
        /// Whether each request offered tools; the report request does not.
        offered_tools: Mutex<Vec<bool>>,
    }

    impl Provider for Host {
        async fn switch_model(&self, _: &str) -> Result<bool> {
            Ok(true)
        }

        async fn context_capacity(&self) -> Option<usize> {
            Some(5_000)
        }

        async fn context_capacity_for(&self, model: &str) -> Option<usize> {
            Some(if model == "big" { 40_000 } else { 5_000 })
        }

        async fn complete_with_runtime(
            &self,
            runtime: &SessionRuntimeConfig,
            _: &[Message],
            tools: &[Value],
            max_output_tokens: usize,
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            self.offered_tools.lock().unwrap().push(!tools.is_empty());
            self.asked
                .lock()
                .unwrap()
                .push((runtime.model.clone(), max_output_tokens));
            Ok(Message::text(Role::Assistant, "the report"))
        }

        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            unreachable!("a child asks with its runtime")
        }
    }

    #[tokio::test]
    async fn a_subagent_on_another_model_runs_that_models_settings_and_window() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        let mut profile = Profile {
            model: "small".into(),
            context_tokens: Some(60_000),
            max_output_tokens: 8_000,
            ..Profile::default()
        };
        profile.models.insert(
            "big".into(),
            ModelSettings {
                context_tokens: Some(30_000),
                max_output_tokens: Some(5_000),
                ..ModelSettings::default()
            },
        );
        let agent = Agent::new(
            Host::default(),
            profile,
            builder_tools::Workspace::unenforced(home.path()).unwrap(),
            session,
            ApprovalMode::Ask,
            None,
        );
        let call = ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: Function::default(),
        };
        let mut emit = |_: AgentEvent| {};
        let emit = RefCell::new(&mut emit as &mut dyn FnMut(AgentEvent));
        let report = agent
            .delegate(&store, &call, "look", "find it", Some("big"), &emit)
            .await
            .unwrap();
        assert!(report.contains("the report"), "{report}");
        // The model's own output budget, in the model's own window: neither the
        // parent's budget nor the window the host reports for the parent.
        assert_eq!(
            agent.provider.asked.lock().unwrap().as_slice(),
            [("big".to_owned(), 5_000)]
        );
    }

    #[tokio::test]
    async fn a_subagent_in_a_small_window_works_before_it_reports() {
        // The default output budget and its larger retry fill most of the
        // 40,000 tokens "big" has. Setting all of that aside ended the run
        // before its first request, and the report was written from nothing.
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        let agent = Agent::new(
            Host::default(),
            Profile {
                model: "small".into(),
                ..Profile::default()
            },
            builder_tools::Workspace::unenforced(home.path()).unwrap(),
            session,
            ApprovalMode::Ask,
            None,
        );
        let call = ToolCall {
            id: "call-1".into(),
            kind: "function".into(),
            function: Function::default(),
        };
        let mut emit = |_: AgentEvent| {};
        let emit = RefCell::new(&mut emit as &mut dyn FnMut(AgentEvent));
        agent
            .delegate(&store, &call, "look", "find it", Some("big"), &emit)
            .await
            .unwrap();
        assert_eq!(*agent.provider.offered_tools.lock().unwrap(), [true]);
    }

    #[test]
    fn trim_messages_for_report_never_places_system_message_after_user() {
        let big = "x".repeat(4_000);
        let mut messages = vec![
            Message::text(Role::System, "You are a subagent."),
            Message::text(Role::User, "Investigate parser"),
        ];
        for i in 0..4 {
            let mut call = Message::text(Role::Assistant, "");
            call.tool_calls.push(ToolCall {
                id: format!("c{i}"),
                kind: "function".into(),
                function: Function {
                    name: "read_file".into(),
                    arguments: "{}".into(),
                },
            });
            messages.push(call);
            messages.push(Message::tool(&format!("c{i}"), big.clone()));
        }
        messages.push(Message::text(Role::User, CONCLUDE));

        let trimmed = trim_messages_for_report(&messages, 3_000, |slice| {
            crate::agent::estimate_tokens(slice)
        });
        assert!(trimmed.len() < messages.len());
        assert_eq!(trimmed.last().unwrap().content.as_deref(), Some(CONCLUDE));
        // Every System message must precede the first User message (strict Jinja templates).
        let first_user = trimmed
            .iter()
            .position(|m| m.role == Role::User)
            .expect("initial user prompt preserved");
        assert!(
            trimmed[..first_user].iter().all(|m| m.role == Role::System),
            "prefix before first user must be System"
        );
        assert!(
            trimmed[first_user..].iter().all(|m| m.role != Role::System),
            "no mid-conversation System message may appear after Role::User"
        );
        assert!(
            trimmed[..first_user].iter().any(|m| m
                .content
                .as_deref()
                .unwrap_or("")
                .contains("omitted")),
            "omission notice should appear in leading System prefix"
        );
    }
}
