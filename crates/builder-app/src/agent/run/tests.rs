mod definition_tests {
    use super::super::setup::build_static_tool_definitions;
    use crate::agent::{
        Agent, AgentEvent, Approval, ApprovalMode, RunOptions, SYSTEM, SYSTEM_WITHOUT_SUBAGENTS,
    };
    use anyhow::Result;
    use builder_config::Profile;
    use builder_core::domain::{
        protocol::{Message, Role},
        session::{JournalRepository, SessionRepository},
    };
    use builder_provider::{Event, Provider};
    use builder_store::Store;
    use builder_tools::Workspace;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_read_only_run_is_not_offered_the_tools_that_write_memory() {
        let offered = |read_only| {
            build_static_tool_definitions(&Profile::default(), true, read_only, true)
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .filter(|name| name.starts_with("memory_"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(offered(true), ["memory_search", "memory_get"]);
        assert_eq!(
            offered(false),
            [
                "memory_search",
                "memory_get",
                "memory_upsert",
                "memory_forget"
            ]
        );
    }

    #[test]
    fn subagent_tool_is_omitted_when_subagents_are_disallowed() {
        let mut profile = Profile::default();
        profile.pipeline.subagents = true;
        let has_subagent = |allow_subagents| {
            build_static_tool_definitions(&profile, false, false, allow_subagents)
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .any(|name| name == builder_tools::SUBAGENT_TOOL)
        };
        assert!(has_subagent(true));
        assert!(!has_subagent(false));
    }

    struct CaptureRequest {
        tools: Arc<Mutex<Vec<String>>>,
        system_messages: Arc<Mutex<Vec<String>>>,
    }

    impl Provider for CaptureRequest {
        async fn complete(
            &self,
            messages: &[Message],
            tools: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            *self.tools.lock().unwrap() = tools
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str().map(str::to_owned))
                .collect();
            *self.system_messages.lock().unwrap() = messages
                .iter()
                .filter(|m| m.role == Role::System)
                .filter_map(|m| m.content.clone())
                .collect();
            Ok(Message::text(Role::Assistant, "done"))
        }
    }

    #[tokio::test]
    async fn subagent_session_never_offers_subagent_tool_or_delegation_notice() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let parent = store
            .create("parent", "local", dir.path(), "system")
            .unwrap();
        let child = store
            .create_subagent(&parent, "review_1", "Review panel (1/3)", "system")
            .unwrap();

        // The same profile in both sessions: only the kind of session differs.
        for (session, delegates) in [(parent, true), (child, false)] {
            store
                .append(&session, &Message::text(Role::User, "Review this diff"))
                .unwrap();
            let mut profile = Profile::default();
            profile.pipeline.subagents = true;
            let tools = Arc::new(Mutex::new(Vec::new()));
            let system_messages = Arc::new(Mutex::new(Vec::new()));
            let mut agent = Agent::new(
                CaptureRequest {
                    tools: Arc::clone(&tools),
                    system_messages: Arc::clone(&system_messages),
                },
                profile,
                Workspace::unenforced(dir.path()).unwrap(),
                session,
                ApprovalMode::Trust,
                None,
            );
            let mut emit = |_: AgentEvent| {};
            let mut approve = |_: &Approval<'_>| true;
            agent
                .run_with_options(&mut store, &mut emit, &mut approve, RunOptions::default())
                .await
                .unwrap();

            let tools = tools.lock().unwrap();
            assert!(tools.iter().any(|name| name == "read_file"), "{tools:?}");
            assert_eq!(
                tools
                    .iter()
                    .any(|name| name == builder_tools::SUBAGENT_TOOL),
                delegates,
                "{tools:?}"
            );
            let system = system_messages.lock().unwrap().join("\n");
            assert!(system.contains("Tool batches:"), "{system}");
            assert_eq!(system.contains("Subagent capacity:"), delegates, "{system}");
        }
    }

    #[test]
    fn a_session_without_subagents_is_not_told_to_delegate() {
        assert!(SYSTEM.contains("Delegate broad or multi-file investigations to subagents"));
        let without = SYSTEM_WITHOUT_SUBAGENTS.to_lowercase();
        assert!(!without.contains("subagent") && !without.contains("delegat"));
        assert!(without.contains("batch independent ones. use multi_edit"));
    }
}

mod markup_tests {
    use super::super::{response::contains_tool_call_markup, setup::prompt_cache_key_for_session};

    #[test]
    fn a_tool_call_written_as_text_is_recognized_in_either_template_form() {
        let qwen = "I'll read it.\n<tool_call>\n<function=read_file>\n<parameter=path>\nsrc/main.rs\n</parameter>\n</function>\n</tool_call>";
        assert!(contains_tool_call_markup(qwen));
        assert!(contains_tool_call_markup(
            "<function=shell><parameter=command>ls</parameter></function>"
        ));
        let hermes = "<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a\"}}\n</tool_call>";
        assert!(contains_tool_call_markup(hermes));
    }

    #[test]
    fn prose_that_only_names_the_tags_is_an_answer() {
        assert!(!contains_tool_call_markup(
            "Qwen wraps calls in <tool_call> tags, and the server parses them."
        ));
        assert!(!contains_tool_call_markup("Use the <function=...> form."));
        assert!(!contains_tool_call_markup("All done: the tests pass."));
        // Prose about the format, with the tags but not a call's structure.
        assert!(!contains_tool_call_markup(
            "A call starts <function=name> and ends </function>, with <parameter=key> in between."
        ));
        assert!(!contains_tool_call_markup(
            "Hermes puts <tool_call>{a JSON object with \"name\"}</tool_call> around it."
        ));
    }

    #[test]
    fn markup_shown_as_code_is_an_answer() {
        let fenced = "The parser expects:\n```xml\n<tool_call>\n<function=read_file>\n<parameter=path>\na\n</parameter>\n</function>\n</tool_call>\n```\nThat is all.";
        assert!(!contains_tool_call_markup(fenced));
        let tilde = "~~~\n<tool_call>{\"name\": \"read_file\"}</tool_call>\n~~~";
        assert!(!contains_tool_call_markup(tilde));
        assert!(!contains_tool_call_markup(
            "Write `<function=shell><parameter=command>ls</parameter></function>` to call it."
        ));
        assert!(!contains_tool_call_markup(
            "Or ``<tool_call>{\"name\": \"shell\"}</tool_call>`` in Hermes."
        ));
        // Outside the code, a call is still one.
        assert!(contains_tool_call_markup(
            "```\nexample\n```\n<function=shell>\n<parameter=command>ls</parameter>\n</function>"
        ));
    }

    #[test]
    fn prompt_cache_key_for_session_is_stable_and_bounded() {
        let short = prompt_cache_key_for_session("2bc461f7-0000-4000-8000-000000000000");
        assert_eq!(short, "builder-2bc461f7-0000-4000-8000-000000000000");
        assert!(short.len() <= 64);

        let long_id = "a".repeat(120);
        let bounded = prompt_cache_key_for_session(&long_id);
        assert_eq!(bounded.len(), 64);
        assert!(bounded.starts_with("builder-"));
    }
}

mod future_size_tests {
    use super::super::{Access, BudgetEnd, LoopConfig, LoopState, Mode, RunSetup, Turn, run_loop};
    use crate::agent::{
        Agent, AgentEvent, Approval, ApprovalMode, RunOptions, allowance::OutputAllowance,
        execution::ToolRunPolicy, instructions::ReportedWarnings,
    };
    use anyhow::Result;
    use builder_config::Profile;
    use builder_core::domain::{
        protocol::{Function, Message, Role, ToolCall},
        session::{JournalRepository, SessionRepository},
    };
    use builder_provider::{Endpoint, Event, Provider};
    use builder_store::Store;
    use builder_tools::Workspace;
    use serde_json::Value;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct ToolThenAnswer {
        calls: AtomicUsize,
    }

    impl Provider for ToolThenAnswer {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                let mut msg = Message::text(Role::Assistant, "");
                msg.tool_calls = vec![ToolCall {
                    id: "call-1".into(),
                    kind: "function".into(),
                    function: Function {
                        name: "read_file".into(),
                        arguments: serde_json::json!({"path": "note.txt"}).to_string(),
                    },
                }];
                Ok(msg)
            } else {
                Ok(Message::text(Role::Assistant, "done"))
            }
        }
    }

    #[test]
    fn agent_run_futures_stay_compact_on_the_stack() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let profile = Profile::default();
        let mut agent = Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile,
            Workspace::unenforced(dir.path()).unwrap(),
            "size-test".into(),
            ApprovalMode::Trust,
            None,
        );
        let mut store = Store::open(home.path()).unwrap();
        let mut emit = |_: AgentEvent| {};
        let mut approve = |_: &Approval<'_>| false;
        let mut allowance = OutputAllowance::new(1024);

        let sz_run = std::mem::size_of_val(&agent.run(&mut store, &mut emit, &mut approve));
        let sz_run_with_options = std::mem::size_of_val(&agent.run_with_options(
            &mut store,
            &mut emit,
            &mut approve,
            RunOptions::default(),
        ));
        let sz_run_until = std::mem::size_of_val(&agent.run_until(
            &mut store,
            &mut emit,
            &mut approve,
            BudgetEnd::Pause,
            &mut allowance,
        ));
        let sz_run_loop = std::mem::size_of_val(&run_loop(
            Access::Fixed(&agent),
            &mut store,
            &mut emit,
            &mut approve,
            &mut allowance,
            LoopConfig {
                budget_end: BudgetEnd::Pause,
                mode: Mode::default(),
                subagents: None,
            },
        ));
        let sz_recover_tools = std::mem::size_of_val(&agent.recover_tools(
            &mut store,
            &mut emit,
            &mut approve,
            ToolRunPolicy::default(),
        ));
        let empty_outcomes = std::collections::HashMap::new();
        fn make_turn<'t, 'a>(
            agent: &'a Agent<Endpoint>,
            store: &'t mut Store,
            emit: &'t mut dyn FnMut(AgentEvent),
            approve: &'t mut dyn FnMut(&Approval<'_>) -> bool,
            allowance: &'t mut OutputAllowance,
        ) -> Turn<'t, 'a, Endpoint, Store> {
            Turn {
                access: Access::Fixed(agent),
                store,
                emit,
                approve,
                allowance,
                config: LoopConfig {
                    budget_end: BudgetEnd::Pause,
                    mode: Mode::default(),
                    subagents: None,
                },
                allow_subagents: true,
                include_phase_handoff: false,
                setup: RunSetup {
                    runtime: builder_config::SessionRuntimeConfig::from_profile(&agent.profile),
                    definitions: Vec::new(),
                    parallel_notice: None,
                },
                state: LoopState::default(),
                reported_warnings: ReportedWarnings::default(),
            }
        }
        let sz_turn_run = std::mem::size_of_val(
            &make_turn(&agent, &mut store, &mut emit, &mut approve, &mut allowance).run(),
        );
        let mut turn = make_turn(&agent, &mut store, &mut emit, &mut approve, &mut allowance);
        let sz_plan_round = std::mem::size_of_val(&turn.plan_round(&[], &empty_outcomes));
        let sz_hand_off = std::mem::size_of_val(&turn.hand_off(None));

        assert!(sz_run <= 1024, "Agent::run future grew to {sz_run} bytes");
        assert!(
            sz_run_with_options <= 1024,
            "Agent::run_with_options future grew to {sz_run_with_options} bytes"
        );
        assert!(
            sz_run_until <= 1024,
            "Agent::run_until future grew to {sz_run_until} bytes"
        );
        assert!(
            sz_run_loop <= 8192,
            "run_loop future grew to {sz_run_loop} bytes"
        );
        assert!(
            sz_turn_run <= 12288,
            "Turn::run future grew to {sz_turn_run} bytes"
        );
        assert!(
            sz_plan_round <= 8192,
            "Turn::plan_round future grew to {sz_plan_round} bytes"
        );
        assert!(
            sz_hand_off <= 2048,
            "Turn::hand_off future grew to {sz_hand_off} bytes"
        );
        assert!(
            sz_recover_tools <= 2048,
            "Agent::recover_tools future grew to {sz_recover_tools} bytes"
        );
    }

    #[test]
    fn agent_run_with_options_completes_on_a_one_mib_worker_stack() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("note.txt"), "hello from tight stack\n").unwrap();
        let root = dir.path().to_path_buf();
        let home_path = home.path().to_path_buf();

        let handle = std::thread::Builder::new()
            .name("tight-stack-agent".into())
            .stack_size(1024 * 1024)
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                runtime.block_on(async move {
                    let profile = Profile::default();
                    let mut store = Store::open(&home_path).unwrap();
                    let session = store
                        .create("tight-stack", "local", &root, "system")
                        .unwrap();
                    store
                        .append(&session, &Message::text(Role::User, "read note.txt"))
                        .unwrap();
                    let mut agent = Agent::new(
                        ToolThenAnswer {
                            calls: AtomicUsize::new(0),
                        },
                        profile,
                        Workspace::unenforced(&root).unwrap(),
                        session.clone(),
                        ApprovalMode::Trust,
                        None,
                    );
                    let mut emit = |_: AgentEvent| {};
                    let mut approve = |_: &Approval<'_>| true;
                    agent
                        .run_with_options(
                            &mut store,
                            &mut emit,
                            &mut approve,
                            RunOptions::default(),
                        )
                        .await
                        .unwrap();
                    let messages = store.messages(&session).unwrap();
                    assert_eq!(
                        messages.last().and_then(|m| m.content.as_deref()),
                        Some("done")
                    );
                });
            })
            .unwrap();
        handle.join().unwrap();
    }
}
