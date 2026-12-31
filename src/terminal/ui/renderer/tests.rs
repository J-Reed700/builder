use super::{
    Renderer, SubagentStatus,
    events::append_thinking_preview,
    format::{display_width, long_duration, short_duration, token_count},
    format_turn_footer,
    progress::ModelActivity,
    tool_row::{
        ReadEntry, ToolRowInput, format_read_group, format_tool_result_lines,
        format_tool_result_lines_with_links,
    },
};
use crate::terminal::ui::{compact_count, format::tool_label, theme::Theme};
use builder_app::agent::{AgentEvent, SubagentActivity, SummaryStage};
use builder_provider::{Activity, Event};

mod timing_tests {
    use super::*;

    #[test]
    fn reasoning_reports_live_data_without_resetting_total_elapsed_time() {
        let mut renderer = Renderer::new(true);
        renderer.start_spinner("Sending".into(), true);
        renderer
            .spinner
            .as_ref()
            .unwrap()
            .set_draw_target(indicatif::ProgressDrawTarget::hidden());
        std::thread::sleep(std::time::Duration::from_millis(20));
        let elapsed = renderer.spinner.as_ref().unwrap().elapsed();
        renderer.model_event(Event::Activity(Activity::Thinking));
        renderer.model_event(Event::Reasoning("streamed fragment".into()));
        assert!(renderer.spinner.as_ref().unwrap().elapsed() >= elapsed);
        let current = renderer.spinner.as_ref().unwrap().elapsed();
        assert_eq!(
            renderer.model_activity.as_ref().unwrap().label(current),
            "receiving now"
        );
        renderer.model_event(Event::Activity(Activity::PreparingTools));
        assert!(renderer.spinner.as_ref().unwrap().elapsed() >= elapsed);
    }

    #[test]
    fn activity_label_distinguishes_waiting_receiving_and_silence() {
        let activity = ModelActivity::new();
        assert_eq!(
            activity.label(std::time::Duration::from_secs(10)),
            "waiting for response"
        );
        activity.record(std::time::Duration::from_secs(10));
        assert_eq!(
            activity.label(std::time::Duration::from_secs(11)),
            "receiving now"
        );
        assert_eq!(
            activity.label(std::time::Duration::from_secs(52)),
            "no data for 42s"
        );
    }
}

mod event_tests {
    use super::*;
    use builder_core::{
        domain::protocol::{Timings, Usage},
        domain::todo::{Item, List, Status},
    };

    fn hide(renderer: &Renderer) {
        if let Some(spinner) = &renderer.spinner {
            spinner.set_draw_target(indicatif::ProgressDrawTarget::hidden());
        }
    }

    fn running(name: &str, detail: &str) -> (String, String) {
        (name.into(), detail.into())
    }

    #[test]
    fn formatting_helpers_round_counts_durations_and_labels() {
        assert_eq!(token_count(999), "999 tokens");
        assert_eq!(token_count(1000), "1.0k tokens");
        assert_eq!(token_count(131_072), "131.1k tokens");
        assert_eq!(compact_count(42), "42");
        assert_eq!(compact_count(12_345), "12.3k");
        assert_eq!(short_duration(0.04), "0.0s");
        assert_eq!(short_duration(2.26), "2.3s");
        assert_eq!(short_duration(12.6), "13s");
        assert_eq!(short_duration(60.0), "1m 00s");
        assert_eq!(long_duration(0.5), "<1s");
        assert_eq!(long_duration(5.56), "5.6s");
        assert_eq!(long_duration(61.0), "1m 01s");
        assert_eq!(long_duration(3599.4), "59m 59s");
        assert_eq!(long_duration(3600.0), "1h 00m");
        assert_eq!(long_duration(7384.0), "2h 03m");
        assert_eq!(tool_label("read_file"), "Read file");
        assert_eq!(tool_label("edit_file"), "Edit file");
        assert_eq!(tool_label("multi_edit"), "Edit file");
        assert_eq!(tool_label("subagent"), "Subagent");
        assert_eq!(tool_label("write_file"), "Write file");
        assert_eq!(tool_label("list_files"), "List files");
        assert_eq!(tool_label("search"), "Search");
        assert_eq!(tool_label("shell"), "Run command");
        assert_eq!(tool_label("todo_write"), "Todo");
        assert_eq!(tool_label("code_search"), "Code search");
        assert_eq!(tool_label("repo_lookup"), "Repo lookup");
        assert_eq!(tool_label("evil\x1b[31m_name"), "Evil name");
        assert_eq!(display_width("ab"), 2);
        assert_eq!(display_width("日本"), 4);
    }

    #[test]
    fn turn_footer_formats_tokens_cache_and_speed_telemetry() {
        let footer = format_turn_footer(2.4, 3, 12.0, 2_000, 420, 1_500, Some(64.5));
        assert_eq!(
            footer,
            "2.4s · 3 actions · thought 12s · 2.0k in / 420 out (75% cached) · 64.5 tok/s"
        );
        let minimal = format_turn_footer(0.4, 0, 0.3, 0, 0, 0, None);
        assert_eq!(minimal, "<1s");
    }

    #[test]
    fn thinking_preview_sanitizes_collapses_whitespace_and_stays_bounded() {
        let mut buf = String::new();
        append_thinking_preview(&mut buf, "Checking \x1b[31msrc/main.rs\x1b[0m\n  next line");
        assert_eq!(buf, "Checking src/main.rs next line");
        append_thinking_preview(&mut buf, &" word".repeat(100));
        assert!(buf.len() <= 180, "len={}", buf.len());
    }

    #[test]
    fn usage_and_reasoning_events_update_telemetry_and_collapse_cleanly() {
        let mut renderer = Renderer::new(true);
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 2,
        }));
        hide(&renderer);
        renderer.event(AgentEvent::Model(Event::Reasoning(
            "inspecting theme palette".into(),
        )));
        assert!(renderer.thinking_started_at.is_some());
        assert_eq!(renderer.thinking_preview, "inspecting theme palette");
        let msg =
            console::strip_ansi_codes(&renderer.spinner.as_ref().unwrap().message()).into_owned();
        assert!(msg.contains("Thinking · inspecting theme palette"), "{msg}");
        assert!(!msg.contains("ctrl+c cancel"), "{msg}");

        renderer.event(AgentEvent::Model(Event::Usage(Usage {
            prompt_tokens: Some(1200),
            completion_tokens: Some(300),
            cached_tokens: Some(600),
            reasoning_tokens: None,
            cache_creation_tokens: None,
            timings: Some(Timings {
                predicted_per_second: Some(52.3),
                ..Timings::default()
            }),
        })));
        assert_eq!(renderer.turn_input_tokens, 1200);
        assert_eq!(renderer.turn_output_tokens, 300);
        assert_eq!(renderer.turn_cached_tokens, 600);
        assert_eq!(renderer.last_tok_per_sec, Some(52.3));

        // Prose collapses thinking preview cleanly.
        renderer.event(AgentEvent::Model(Event::Delta("Done.".into())));
        assert!(renderer.thinking_started_at.is_none());
        assert!(renderer.thinking_preview.is_empty());
        renderer.finish();
    }

    #[test]
    fn tool_row_renders_delta_badges_snippets_and_grouped_reads() {
        let dark = Theme::dark_truecolor();
        let edit_lines = format_tool_result_lines(
            &ToolRowInput {
                name: "edit_file",
                detail: "src/lib.rs",
                note: Some("+4 -2\n-let old = 1;\n+let new = 2;"),
                failed: false,
                elapsed: 0.2,
            },
            80,
            dark,
            true,
        );
        assert_eq!(edit_lines.len(), 3, "{edit_lines:?}");
        assert!(
            edit_lines[0].contains(&dark.fg_code(dark.palette.diff_add_fg))
                && edit_lines[0].contains(&dark.fg_code(dark.palette.diff_del_fg)),
            "{:?}",
            edit_lines[0]
        );
        let plain_first = console::strip_ansi_codes(&edit_lines[0]);
        assert!(plain_first.contains("+4 -2"), "{plain_first}");
        let plain_snippet = console::strip_ansi_codes(&edit_lines[1]);
        assert!(
            plain_snippet.contains("⎿  -let old = 1;"),
            "{plain_snippet}"
        );

        let group = format_read_group(
            &[
                ReadEntry {
                    name: "read_file".into(),
                    detail: "src/a.rs".into(),
                    note: Some("10 lines".into()),
                    elapsed: 1.0,
                    batch_id: 1,
                },
                ReadEntry {
                    name: "read_file".into(),
                    detail: "src/b.rs".into(),
                    note: Some("20 lines".into()),
                    elapsed: 2.0,
                    batch_id: 1,
                },
                ReadEntry {
                    name: "read_file".into(),
                    detail: "src/c.rs".into(),
                    note: Some("30 lines".into()),
                    elapsed: 3.0,
                    batch_id: 1,
                },
                ReadEntry {
                    name: "read_file".into(),
                    detail: "src/d.rs".into(),
                    note: Some("40 lines".into()),
                    elapsed: 1.0,
                    batch_id: 2,
                },
            ],
            80,
            dark,
            false,
        );
        assert!(group.contains("Read 4 files"), "{group}");
        assert!(group.contains("src/a.rs, src/b.rs, src/c.rs +1"), "{group}");
        // Batch 1 wall time = max(1, 2, 3) = 3s + Batch 2 (1s) = 4s (not 7s).
        assert!(group.contains("4.0s"), "{group}");

        // Empty details leave no trailing whitespace.
        let empty_targets = format_read_group(
            &[
                ReadEntry {
                    name: "list_files".into(),
                    detail: String::new(),
                    note: None,
                    elapsed: 0.0,
                    batch_id: 3,
                },
                ReadEntry {
                    name: "list_files".into(),
                    detail: String::new(),
                    note: None,
                    elapsed: 0.0,
                    batch_id: 3,
                },
            ],
            80,
            dark,
            false,
        );
        assert_eq!(empty_targets, "    ✓ Listed 2 paths");
    }

    #[test]
    fn a_run_of_retries_is_one_row_once_the_server_answers() {
        let mut renderer = Renderer::new(true);
        for number in 1..=3 {
            renderer.event(AgentEvent::Model(Event::Attempt { number, maximum: 5 }));
            hide(&renderer);
            renderer.event(AgentEvent::Model(Event::Retry {
                delay_ms: 5000,
                reason: "Endpoint returned HTTP 429 Too Many Requests: still loading".into(),
            }));
            hide(&renderer);
        }
        let retries = renderer.retries.as_ref().expect("retries are counted");
        assert_eq!(retries.count, 3);
        assert_eq!(
            retries.settled(),
            "Answered after 3 retries in <1s · still loading (HTTP 429)"
        );
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 4,
            maximum: 5,
        }));
        let message = renderer.spinner.as_ref().unwrap().message();
        assert!(message.ends_with("· try 4 of 5"), "{message}");
        hide(&renderer);
        renderer.event(AgentEvent::Model(Event::Delta("Done.".into())));
        assert!(renderer.retries.is_none(), "reported once");
        renderer.finish();
    }

    #[test]
    fn a_failed_row_says_why_and_a_held_back_one_is_no_error() {
        let rows = |name: &str, note: &str| {
            let row = ToolRowInput {
                name,
                detail: "x",
                note: Some(note),
                failed: true,
                elapsed: 0.4,
            };
            format_tool_result_lines(&row, 60, Theme::dark_truecolor(), false)
        };
        let long = rows(
            "review_report",
            &"a reason that must stay readable ".repeat(3),
        );
        assert!(long[0].contains("! Report      x"), "{long:?}");
        assert!(
            long.len() > 2
                && long
                    .iter()
                    .all(|line| console::measure_text_width(line) <= 60)
        );
        assert!(!long.join(" ").contains('…'), "{long:?}");

        let command = rows("shell", "exit 101\nerror: no such crate");
        assert!(command[0].ends_with("exit 101"), "{command:?}");
        assert_eq!(command[1].trim(), "⎿  error: no such crate");

        let held = rows("edit_file", "not run: the implementer makes changes");
        assert!(held[0].contains("– Edit file"), "{held:?}");
    }

    #[test]
    fn a_summary_fragment_request_does_not_quote_the_main_requests_size() {
        let mut renderer = Renderer::new(true);
        renderer.event(AgentEvent::PromptSize { tokens: 90_000 });
        renderer.event(AgentEvent::Compacting {
            before: 70_000,
            context_tokens: 100_000,
        });
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        let message = renderer.spinner.as_ref().expect("a spinner").message();
        assert!(message.starts_with("Summarizing context"), "{message}");
        assert!(!message.contains("ctrl+c cancel"), "{message}");
        renderer.event(AgentEvent::Compacted {
            before: 70_000,
            after: 10_000,
            context_tokens: 100_000,
        });
        renderer.event(AgentEvent::PromptSize { tokens: 20_000 });
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        let message = renderer.spinner.as_ref().expect("a spinner").message();
        assert!(
            message.starts_with("Sending a ~20k-token prompt"),
            "{message}"
        );
        hide(&renderer);
    }

    #[test]
    fn a_request_after_an_abandoned_compaction_shows_its_size() {
        let mut renderer = Renderer::new(true);
        renderer.event(AgentEvent::Compacting {
            before: 70_000,
            context_tokens: 100_000,
        });
        renderer.event(AgentEvent::PromptSize { tokens: 30_000 });
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        let message = renderer.spinner.as_ref().expect("a spinner").message();
        assert!(
            message.starts_with("Sending a ~30k-token prompt"),
            "{message}"
        );
        hide(&renderer);
    }

    #[test]
    fn prompt_size_and_running_message_describe_the_current_work() {
        let mut renderer = Renderer::new(true);
        assert_eq!(renderer.prompt_size(), "the conversation");
        renderer.event(AgentEvent::PromptSize { tokens: 750 });
        assert_eq!(renderer.prompt_size(), "a ~750-token prompt");
        renderer.event(AgentEvent::PromptSize { tokens: 150_000 });
        assert_eq!(renderer.prompt_size(), "a ~150k-token prompt");
        // Raw sizes do not overwrite calibrated prompt_tokens.
        renderer.model_event(Event::Prompt { bytes: 1500 });
        renderer.model_event(Event::Usage(Usage {
            prompt_tokens: Some(10),
            ..Usage::default()
        }));
        assert_eq!(renderer.prompt_size(), "a ~150k-token prompt");

        renderer.running = vec![running("read_file", "src/main.rs")];
        assert_eq!(renderer.running_message(), "Read file  src/main.rs");
        renderer.running = vec![running("shell", "")];
        assert_eq!(renderer.running_message(), "Run command");
        renderer.running = vec![running("read_file", "a"), running("search", "b")];
        assert_eq!(renderer.running_message(), "Running 2 actions in parallel");
        renderer.running = vec![running("subagent", "map")];
        renderer.subagents.insert(
            "c1".into(),
            SubagentStatus {
                description: "map DI".into(),
                model: "sonnet-4".into(),
                actions: 3,
                round: 2,
                reporting: false,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms: 0,
                activity: SubagentActivity::Thinking,
            },
        );
        assert_eq!(
            renderer.running_message(),
            "Subagent  map DI · round 2 · 3 actions · thinking"
        );
        renderer.running.push(running("read_file", "x"));
        renderer.subagents.insert(
            "c2".into(),
            SubagentStatus {
                description: "trace".into(),
                model: "sonnet-4".into(),
                actions: 5,
                round: 1,
                reporting: true,
                context_used: 0,
                context_window: None,
                total_tokens: 4_200,
                elapsed_ms: 1_200,
                activity: SubagentActivity::Waiting,
            },
        );
        assert_eq!(
            renderer.running_message(),
            "2 running (1 subagents, 8 actions) · 4.2k tok · trace: waiting for the model"
        );

        renderer.running = vec![running("subagent", "slot-waiter")];
        renderer.subagents.clear();
        renderer.subagents.insert(
            "c3".into(),
            SubagentStatus {
                description: "audit".into(),
                model: "haiku-4".into(),
                actions: 0,
                round: 0,
                reporting: false,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms: 0,
                activity: SubagentActivity::WaitingForSlot {
                    in_use: 1,
                    limit: 1,
                    queue_position: 1,
                },
            },
        );
        assert_eq!(
            renderer.running_message(),
            "Subagent  audit · waiting for slot · 0 actions · waiting for slot (1/1 slots busy · #1)"
        );
    }

    #[test]
    fn interactive_events_drive_spinners_tool_rows_and_subagent_status() {
        let mut renderer = Renderer::new(true);
        let model = |event| AgentEvent::Model(event);
        renderer.event(model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        hide(&renderer);
        assert!(renderer.spinner.is_some());
        assert!(renderer.heading_printed);
        assert!(renderer.model_activity.is_some());
        renderer.event(model(Event::Activity(Activity::Connected)));
        renderer.event(model(Event::PromptProgress {
            processed: 10,
            total: 2000,
        }));
        renderer.event(model(Event::Activity(Activity::Thinking)));
        renderer.event(model(Event::Reasoning("hmm".into())));
        renderer.event(model(Event::Activity(Activity::PreparingTools)));
        renderer.event(model(Event::ToolProgress {
            name: "edit_file".into(),
            calls: 2,
            bytes: 1500,
        }));
        renderer.event(model(Event::ToolProgress {
            name: String::new(),
            calls: 1,
            bytes: 10,
        }));

        renderer.event(AgentEvent::ToolStarted {
            name: "read_file".into(),
            detail: "a.rs".into(),
        });
        hide(&renderer);
        assert_eq!(renderer.running.len(), 1);
        assert!(renderer.tool_started_at.is_some());
        renderer.event(AgentEvent::ToolStarted {
            name: "subagent".into(),
            detail: "map".into(),
        });
        hide(&renderer);
        assert_eq!(renderer.running.len(), 2);
        assert!(
            renderer.model_activity.is_some(),
            "a running subagent tracks its model activity"
        );
        renderer.event(AgentEvent::SubagentProgress {
            call_id: "c1".into(),
            session_id: None,
            description: "map".into(),
            model: "m".into(),
            actions: 1,
            round: 1,
            reporting: false,
            context_used: 0,
            context_window: None,
            total_tokens: 0,
            elapsed_ms: 0,
            activity: SubagentActivity::Reading {
                processed: 1,
                total: 2,
            },
        });
        assert_eq!(renderer.subagents.len(), 1);
        renderer.event(AgentEvent::ToolFinished {
            name: "read_file".into(),
            detail: "a.rs".into(),
            note: Some("12 lines".into()),
            failed: false,
        });
        hide(&renderer);
        assert_eq!(renderer.tools, 1);
        assert_eq!(renderer.running.len(), 1);
        assert!(
            renderer.spinner.is_some(),
            "the remaining subagent keeps a status line"
        );
        renderer.event(AgentEvent::ToolFinished {
            name: "subagent".into(),
            detail: "map".into(),
            note: Some("report · 44 tool calls\nsecond line of the note".into()),
            failed: false,
        });
        assert!(renderer.running.is_empty());
        assert!(renderer.subagents.is_empty());
        assert!(renderer.tool_started_at.is_none());
        assert!(renderer.spinner.is_none());

        renderer.event(AgentEvent::ToolStarted {
            name: "shell".into(),
            detail: "cargo test".into(),
        });
        hide(&renderer);
        renderer.event(AgentEvent::ToolFinished {
            name: "shell".into(),
            detail: "cargo test".into(),
            note: Some("exit 101".into()),
            failed: false,
        });
        renderer.event(AgentEvent::ToolStarted {
            name: "edit_file".into(),
            detail: "a.rs".into(),
        });
        hide(&renderer);
        renderer.event(AgentEvent::ToolFinished {
            name: "edit_file".into(),
            detail: "a.rs".into(),
            note: Some("ERROR: no match".into()),
            failed: true,
        });
        assert_eq!(renderer.tools, 4);

        let list = List {
            items: vec![Item {
                content: "step".into(),
                status: Status::InProgress,
            }],
        };
        renderer.event(AgentEvent::ToolStarted {
            name: "todo_write".into(),
            detail: "1 item".into(),
        });
        hide(&renderer);
        renderer.event(AgentEvent::ToolFinished {
            name: "todo_write".into(),
            detail: "1 item".into(),
            note: None,
            failed: false,
        });
        renderer.event(AgentEvent::TodosUpdated(list));

        renderer.event(model(Event::Attempt {
            number: 2,
            maximum: 3,
        }));
        hide(&renderer);
        renderer.event(model(Event::Delta("Hello ".into())));
        assert!(renderer.spinner.is_none(), "prose clears the spinner");
        renderer.event(model(Event::Delta("world ".repeat(2000))));
        assert!(renderer.bytes > 8192);
        renderer.event(model(Event::ToolProgress {
            name: "write_file".into(),
            calls: 1,
            bytes: 5,
        }));
        hide(&renderer);
        assert!(
            renderer.spinner.is_some(),
            "a long edit after prose shows the response continues"
        );
        renderer.event(model(Event::Retry {
            delay_ms: 1500,
            reason: "connection reset".into(),
        }));
        let waiting = renderer.spinner.as_ref().expect("a live wait").message();
        assert_eq!(waiting, "Retrying in 1.5s · connection reset");

        renderer.event(AgentEvent::ExplorationRecovery { calls: 3 });
        renderer.event(AgentEvent::RepetitionNotice {
            name: "shell".into(),
            count: 3,
            limit: 4,
        });
        renderer.event(AgentEvent::MemoryNotice(
            "memory \x1b[31munavailable".into(),
        ));
        renderer.event(AgentEvent::OutputRecovery {
            budget: 8192,
            compacting: false,
        });
        renderer.event(AgentEvent::SummaryRecovery {
            size: 20_000,
            limit: 12_000,
        });

        renderer.event(AgentEvent::AutoCompact {
            conversation: 70_000,
            images: 0,
            overhead: 8_000,
            reserved: 4_000,
            threshold: 75_000,
            context_tokens: 100_000,
        });
        renderer.event(AgentEvent::Compacting {
            before: 70_000,
            context_tokens: 100_000,
        });
        assert!(renderer.compacting);
        renderer.event(AgentEvent::OutputRecovery {
            budget: 8192,
            compacting: true,
        });
        renderer.event(AgentEvent::CompactionProgress {
            fraction: 0.0,
            fragment: 1,
            stage: SummaryStage::Waiting,
        });
        hide(&renderer);
        assert!(renderer.summary_bar);
        assert!(renderer.spinner.is_some());
        renderer.event(model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        assert!(renderer.summary_bar, "the bar survives fragment requests");
        renderer.event(model(Event::Activity(Activity::Thinking)));
        renderer.event(model(Event::PromptProgress {
            processed: 5,
            total: 10,
        }));
        renderer.event(model(Event::ToolProgress {
            name: "x".into(),
            calls: 1,
            bytes: 1,
        }));
        renderer.event(AgentEvent::CompactionProgress {
            fraction: 0.25,
            fragment: 2,
            stage: SummaryStage::Reading {
                processed: 500,
                total: 4000,
            },
        });
        renderer.event(AgentEvent::CompactionProgress {
            fraction: 0.5,
            fragment: 2,
            stage: SummaryStage::Writing {
                summary_bytes: 0,
                reasoning_bytes: 300,
                expected: 4000,
            },
        });
        renderer.event(AgentEvent::CompactionProgress {
            fraction: 0.9,
            fragment: 2,
            stage: SummaryStage::Writing {
                summary_bytes: 3000,
                reasoning_bytes: 300,
                expected: 4000,
            },
        });
        assert_eq!(renderer.spinner.as_ref().unwrap().position(), 900);
        renderer.event(AgentEvent::Compacted {
            before: 70_000,
            after: 20_000,
            context_tokens: 100_000,
        });
        assert!(!renderer.compacting);
        assert!(!renderer.summary_bar);
        assert!(renderer.spinner.is_none());
        renderer.finish();
        assert!(renderer.spinner.is_none());
    }

    #[test]
    fn a_headless_renderer_never_draws_progress_or_streams_prose() {
        let mut renderer = Renderer::new(false);
        let events = vec![
            AgentEvent::Model(Event::Attempt {
                number: 1,
                maximum: 3,
            }),
            AgentEvent::Model(Event::Activity(Activity::Thinking)),
            AgentEvent::Model(Event::Reasoning("hidden".into())),
            AgentEvent::Model(Event::Delta("streamed".into())),
            AgentEvent::Model(Event::ToolProgress {
                name: "edit_file".into(),
                calls: 1,
                bytes: 10,
            }),
            AgentEvent::ToolStarted {
                name: "read_file".into(),
                detail: "a.rs".into(),
            },
            AgentEvent::ToolFinished {
                name: "read_file".into(),
                detail: "a.rs".into(),
                note: None,
                failed: false,
            },
            AgentEvent::SubagentProgress {
                call_id: "c1".into(),
                session_id: None,
                description: "map".into(),
                model: "m".into(),
                actions: 1,
                round: 1,
                reporting: true,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms: 0,
                activity: SubagentActivity::Writing,
            },
            AgentEvent::TodosUpdated(List::default()),
            AgentEvent::CompactionProgress {
                fraction: 0.5,
                fragment: 1,
                stage: SummaryStage::Waiting,
            },
            AgentEvent::Compacting {
                before: 1,
                context_tokens: 2,
            },
            AgentEvent::Compacted {
                before: 1,
                after: 1,
                context_tokens: 2,
            },
        ];
        for event in events {
            renderer.event(event);
            assert!(renderer.spinner.is_none());
        }
        assert!(renderer.running.is_empty());
        assert_eq!(renderer.tools, 0);
        assert_eq!(
            renderer.bytes, 0,
            "headless stdout gets only the final answer"
        );
        assert!(!renderer.summary_bar);
        renderer.finish();
    }
}

mod spacing_tests {
    use super::*;

    #[test]
    fn the_first_answer_text_after_a_tool_row_is_preceded_by_a_gap() {
        let mut renderer = Renderer::new(true);
        renderer.after_tool = true;
        renderer.write_stream("");
        assert!(renderer.after_tool, "empty output keeps the pending gap");
        renderer.write_stream("answer");
        assert!(!renderer.after_tool);
    }

    #[test]
    fn a_retry_heading_replaces_the_gap_after_a_tool_row() {
        let mut renderer = Renderer::new(true);
        renderer.after_tool = true;
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 2,
            maximum: 3,
        }));
        assert!(!renderer.after_tool, "the heading is the gap");
        // A later round of the same run prints no heading: the gap stays.
        renderer.after_tool = true;
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        assert!(renderer.after_tool);
        renderer.finish();
    }

    #[test]
    fn tool_row_hyperlinks_and_renderer_timeline_and_osc_progress_work() {
        let dark = Theme::dark_truecolor();
        let linked = format_tool_result_lines_with_links(
            &ToolRowInput {
                name: "edit_file",
                detail: "src/lib.rs",
                note: Some("+1 -1"),
                failed: false,
                elapsed: 0.1,
            },
            80,
            dark,
            true,
            true,
        );
        assert!(linked[0].contains("\x1b]8;;file://"), "{:?}", linked[0]);
        assert!(
            console::strip_ansi_codes(&linked[0]).contains("src/lib.rs"),
            "{:?}",
            linked[0]
        );

        // When ellipsized at narrow width, the OSC 8 URI preserves the full un-ellipsized path.
        let narrow_linked = format_tool_result_lines_with_links(
            &ToolRowInput {
                name: "read_file",
                detail: "crates/very/deep/nested/directory/auth_module.rs",
                note: None,
                failed: false,
                elapsed: 0.1,
            },
            36,
            dark,
            true,
            true,
        );
        assert!(
            narrow_linked[0].contains("crates/very/deep/nested/directory/auth_module.rs\x1b\\"),
            "OSC 8 URI should keep full path: {:?}",
            narrow_linked[0]
        );
        let stripped = console::strip_ansi_codes(&narrow_linked[0]);
        assert!(
            stripped.contains('…'),
            "visible label should be ellipsized: {stripped}"
        );

        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mut renderer = Renderer::new(true);
        renderer.osc_progress = crate::terminal::ui::osc_progress::OscProgressGuard::with_recorder(
            true,
            std::sync::Arc::clone(&log),
        );
        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 1,
        }));
        if let Some(sp) = &renderer.spinner {
            sp.set_draw_target(indicatif::ProgressDrawTarget::hidden());
        }
        renderer.event(AgentEvent::Model(Event::PromptProgress {
            processed: 50,
            total: 100,
        }));
        renderer.event(AgentEvent::ToolStarted {
            name: "read_file".into(),
            detail: "src/lib.rs".into(),
        });
        if let Some(sp) = &renderer.spinner {
            sp.set_draw_target(indicatif::ProgressDrawTarget::hidden());
        }
        renderer.event(AgentEvent::ToolFinished {
            name: "read_file".into(),
            detail: "src/lib.rs".into(),
            note: Some("10 lines".into()),
            failed: false,
        });
        renderer.pause_progress();
        renderer.finish();

        let emitted = log.lock().unwrap();
        assert!(
            emitted.contains(&"\x1b]9;4;3\x07".to_owned()),
            "{emitted:?}"
        );
        assert!(
            emitted.contains(&"\x1b]9;4;1;50\x07".to_owned()),
            "{emitted:?}"
        );
        assert!(
            emitted.contains(&"\x1b]9;4;4\x07".to_owned()),
            "{emitted:?}"
        );
        assert_eq!(emitted.last().map(String::as_str), Some("\x1b]9;4;0\x07"));
    }

    #[test]
    fn monitored_subagent_and_research_route_to_dock_without_inline_done_rows() {
        static MONITOR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _guard = MONITOR_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::terminal::ui::subagent_dock::clear_session_monitor();
        let mut renderer = Renderer::new(true).with_session_monitor_sync(true);

        renderer.event(AgentEvent::ToolStarted {
            name: builder_tools::SUBAGENT_TOOL.into(),
            detail: "inspect-auth".into(),
        });
        renderer.event(AgentEvent::ToolStarted {
            name: crate::terminal::ui::subagent_dock::RESEARCH_TOOL.into(),
            detail: "find token usage".into(),
        });
        if let Some(sp) = &renderer.spinner {
            sp.set_draw_target(indicatif::ProgressDrawTarget::hidden());
        }
        renderer.event(AgentEvent::SubagentProgress {
            session_id: Some("sess_1".into()),
            call_id: "call_sub".into(),
            description: "inspect-auth".into(),
            model: "sonnet-4".into(),
            actions: 2,
            round: 1,
            reporting: false,
            context_used: 4_000,
            context_window: Some(100_000),
            total_tokens: 4_000,
            elapsed_ms: 1_200,
            activity: builder_app::agent::SubagentActivity::Tool {
                name: "read_file".into(),
                detail: "src/auth.rs".into(),
            },
        });
        renderer.event(AgentEvent::ToolFinished {
            name: builder_tools::SUBAGENT_TOOL.into(),
            detail: "inspect-auth".into(),
            note: Some("verified".into()),
            failed: false,
        });
        renderer.event(AgentEvent::ToolFinished {
            name: crate::terminal::ui::subagent_dock::RESEARCH_TOOL.into(),
            detail: "find token usage".into(),
            note: Some("3 matches".into()),
            failed: false,
        });

        assert!(renderer.read_group.is_empty());
        assert!(!renderer.after_tool);
        let collapsed = crate::terminal::ui::subagent_dock::render_session_dock_lines(
            110,
            crate::terminal::ui::theme::Theme::dark_truecolor(),
            false,
        );
        assert_eq!(collapsed.len(), 1);
        assert!(collapsed[0].contains("Agents  2 done"), "{collapsed:?}");
        assert!(collapsed[0].ends_with("^T show"), "{collapsed:?}");

        let _ = crate::terminal::ui::subagent_dock::toggle_session_collapsed();
        let dock_lines = crate::terminal::ui::subagent_dock::render_session_dock_lines(
            110,
            crate::terminal::ui::theme::Theme::dark_truecolor(),
            false,
        );
        let joined = dock_lines.join("\n");
        assert!(joined.contains("Agents  2 done"), "{joined}");
        assert!(joined.contains("4.0k tok"), "{joined}");
        assert!(joined.contains("research"), "{joined}");

        renderer.event(AgentEvent::SubagentProgress {
            session_id: Some("sess_2".into()),
            call_id: "call_wait".into(),
            description: "queued-check".into(),
            model: "haiku-4".into(),
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: Some(100_000),
            total_tokens: 0,
            elapsed_ms: 0,
            activity: SubagentActivity::WaitingForSlot {
                in_use: 1,
                limit: 1,
                queue_position: 1,
            },
        });
        let wait_lines = crate::terminal::ui::subagent_dock::render_session_dock_lines(
            110,
            crate::terminal::ui::theme::Theme::dark_truecolor(),
            false,
        )
        .join("\n");
        assert!(
            wait_lines.contains("1/1 slots busy · 1 waiting"),
            "{wait_lines}"
        );
        assert!(wait_lines.contains("waiting for slot"), "{wait_lines}");

        // Drawing the panel would put the cursor back at the start of a line
        // of the answer that is still being written.
        assert!(renderer.monitor_drawn_lines > 0);
        renderer.write_stream("  half a line");
        renderer.draw_monitor_dock();
        assert_eq!(renderer.monitor_drawn_lines, 0);
        renderer.write_stream(" and its end\n");
        renderer.draw_monitor_dock();
        assert!(renderer.monitor_drawn_lines > 0);

        renderer.finish();
        crate::terminal::ui::subagent_dock::clear_session_monitor();
    }

    #[test]
    fn renderer_auto_compact_includes_images_and_usage_supports_timings_only() {
        use builder_core::domain::protocol::{Timings, Usage};

        let mut renderer = Renderer::new(false);
        // Conversation + overhead + reserved = 78_000 < threshold (80_000),
        // but adding 4_000 image tokens brings total to 82_000 >= 80_000.
        // Must NOT trigger debug_assert!(total >= threshold).
        renderer.event(AgentEvent::AutoCompact {
            conversation: 60_000,
            images: 4_000,
            overhead: 10_000,
            reserved: 8_000,
            threshold: 80_000,
            context_tokens: 100_000,
        });

        // Timings-only server usage populates turn counters via Usage::effective().
        renderer.event(AgentEvent::Model(Event::Usage(Usage {
            prompt_tokens: None,
            completion_tokens: None,
            reasoning_tokens: None,
            cached_tokens: None,
            cache_creation_tokens: None,
            timings: Some(Timings {
                cache_n: Some(700),
                prompt_n: Some(300),
                predicted_n: Some(90),
                prompt_per_second: None,
                predicted_per_second: Some(52.0),
            }),
        })));
        assert_eq!(renderer.turn_input_tokens, 1_000);
        assert_eq!(renderer.turn_output_tokens, 90);
        assert_eq!(renderer.turn_cached_tokens, 700);
        assert_eq!(renderer.last_tok_per_sec, Some(52.0));

        // AuxiliaryUsage must not pollute main turn counters.
        renderer.event(AgentEvent::AuxiliaryUsage {
            model: "m".into(),
            local: true,
            usage: Usage {
                prompt_tokens: Some(5_000),
                completion_tokens: Some(200),
                ..Usage::default()
            },
        });
        assert_eq!(renderer.turn_input_tokens, 1_000);
        assert_eq!(renderer.turn_output_tokens, 90);
    }

    #[test]
    fn plain_interactive_mode_disables_spinners_osc_progress_and_cursor_up_dock() {
        use crate::terminal::FrontendMode;

        let mut renderer = Renderer::for_mode(FrontendMode::PlainInteractive);
        assert!(renderer.interactive);
        assert!(!renderer.animated);
        assert!(!renderer.osc_progress.is_enabled());
        assert!(!renderer.sync_session_monitor);

        renderer.event(AgentEvent::Model(Event::Attempt {
            number: 1,
            maximum: 3,
        }));
        assert!(
            renderer.spinner.is_none(),
            "PlainInteractive must not start animated indicatif spinners"
        );
        assert!(!renderer.osc_progress.is_active());

        renderer.event(AgentEvent::ToolStarted {
            name: "shell".into(),
            detail: "echo hi".into(),
        });
        assert!(renderer.spinner.is_none());

        renderer.event(AgentEvent::CompactionProgress {
            fraction: 0.5,
            fragment: 1,
            stage: SummaryStage::Waiting,
        });
        assert!(renderer.spinner.is_none());
        assert!(!renderer.osc_progress.is_active());

        renderer.event(AgentEvent::Model(Event::Retry {
            delay_ms: 500,
            reason: "busy".into(),
        }));
        assert!(renderer.spinner.is_none());

        renderer.draw_monitor_dock();
        assert_eq!(renderer.monitor_drawn_lines, 0);
        renderer.finish();
    }
}
