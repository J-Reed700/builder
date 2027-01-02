//! Per-profile static run setup: runtime config, KV-cache-stable tool schemas,
//! and parallel batch/subagent notices.

use crate::agent::{Agent, ApprovalMode, SubagentManager, subagent_slots};
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::protocol::{Message, Role};
use builder_provider::Provider;
use serde_json::Value;

/// Stable provider prompt-cache key derived from the durable session ID
/// (capped at 64 ASCII characters for OpenAI Responses API compatibility).
pub(super) fn prompt_cache_key_for_session(session: &str) -> String {
    let prefix = "builder-";
    let max_suffix = 64 - prefix.len();
    let suffix: String = session
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .take(max_suffix)
        .collect();
    format!("{prefix}{suffix}")
}

/// What a run derives from the agent's profile and keeps for its rounds.
/// Rebuilt when a route transition changes the profile.
pub(super) struct RunSetup {
    pub(super) runtime: SessionRuntimeConfig,
    /// Tool JSON schemas, built once per setup and never filtered or mutated
    /// within it. Filtering them on phase_routing or plan_mode would
    /// invalidate Strata/llama.cpp and Anthropic KV prefix caches; all
    /// constraints are enforced via trailing runtime context and runtime call
    /// guards. Only a change of profile, which changes the model and so the
    /// cache, rebuilds them. A read-only run starts without the tools it would
    /// always refuse ([`builder_tools::offered_read_only`]), and stays
    /// read-only to its end.
    pub(super) definitions: Vec<Value>,
    pub(super) parallel_notice: Option<Message>,
}

impl RunSetup {
    pub(super) async fn build<P: Provider>(
        agent: &Agent<P>,
        allow_subagents: bool,
        include_phase_handoff: bool,
        background_subagents: bool,
    ) -> Self {
        let subagents = allow_subagents && agent.profile.pipeline.subagents;
        let capacity = if agent.profile.tools && subagents {
            agent.provider.parallel_capacity().await
        } else {
            None
        };
        let read_only = agent.approval == ApprovalMode::ReadOnly;
        let mut definitions = build_static_tool_definitions(
            &agent.profile,
            agent.memory.is_some(),
            read_only,
            allow_subagents,
        );
        if agent.question_handler.is_none() {
            definitions.retain(|tool| {
                tool["function"]["name"].as_str() != Some(builder_tools::ASK_USER_TOOL)
            });
        }
        if agent.profile.tools && agent.review.is_some() {
            definitions.push(builder_tools::review_definition());
        }
        if agent.profile.tools && include_phase_handoff {
            definitions.push(builder_tools::phase_handoff_definition());
        }
        if agent.profile.tools
            && let Some(extensions) = &agent.extensions
        {
            // Every MCP tool is refused in a read-only run, so no server is
            // started for one.
            if read_only {
                definitions.extend(extensions.skill_tool_definition());
            } else {
                definitions.extend(extensions.all_extension_tool_definitions().await);
            }
        }
        if let Some(filter) = &agent.tool_filter {
            definitions.retain(|def| {
                def["function"]["name"]
                    .as_str()
                    .is_some_and(|name| filter.permits(name))
            });
        }
        let mut runtime = SessionRuntimeConfig::from_profile(&agent.profile);
        if !agent.session.is_empty() {
            runtime.prompt_cache_key = Some(prompt_cache_key_for_session(&agent.session));
        }
        Self {
            runtime,
            definitions,
            parallel_notice: build_parallel_notice(
                &agent.profile,
                subagents,
                background_subagents,
                capacity,
            ),
        }
    }
}

/// The limits a tool batch runs under, from the profile as it stands: the
/// largest batch one response may request (a larger one is rejected whole,
/// so the model must know the number) and, with subagents, how many run at
/// once: alongside the main agent when they run in the background, in its
/// place when it waits for them.
fn build_parallel_notice(
    profile: &Profile,
    subagents: bool,
    background: bool,
    capacity: Option<usize>,
) -> Option<Message> {
    profile.tools.then(|| {
        let limit = profile.pipeline.tool_calls_per_response;
        let mut text = format!(
            "Tool batches: one response may request at most {limit} tool calls; a larger batch is rejected before any of it runs."
        );
        if subagents {
            let (slots, main_agent) = if background {
                (
                    SubagentManager::background_slot_budget(profile, capacity),
                    "Any more wait their turn. The main agent keeps working while background subagents run.",
                )
            } else {
                (
                    subagent_slots(profile, capacity),
                    "The main agent waits while they run, so it does not consume an additional inference slot.",
                )
            };
            let delegate = if slots > 1 {
                "Delegate independent, substantial investigations together in one tool response to gather information faster and preserve your context"
            } else {
                "Delegate substantial investigations one at a time to preserve your context"
            };
            let source = capacity.map_or_else(
                || "The server does not report its parallel capacity".to_owned(),
                |n| format!("The current model server takes {n} requests at once"),
            );
            text.push_str(&format!(
                "\n\nSubagent capacity: {source}. Buildog can run up to {slots} research subagents concurrently with the current settings. {main_agent} {delegate}; only their reports return. Give each a bounded question and required evidence, then use the reports to continue the task. Avoid delegation for trivial reads or dependent work. Slots are shared with other server clients and are not guaranteed to be idle."
            ));
        }
        Message::text(Role::System, text)
    })
}

pub(super) fn build_static_tool_definitions(
    profile: &Profile,
    has_memory: bool,
    read_only: bool,
    allow_subagents: bool,
) -> Vec<Value> {
    if !profile.tools {
        return vec![];
    }
    let mut tool_pipeline = profile.pipeline.clone();
    if !has_memory {
        tool_pipeline.procedures = false;
    }
    if !allow_subagents {
        tool_pipeline.subagents = false;
    }
    let mut tools = builder_tools::definitions_with_pipeline_and_phase(&tool_pipeline, None);
    if read_only {
        tools.retain(|tool| {
            tool["function"]["name"]
                .as_str()
                .is_some_and(builder_tools::offered_read_only)
        });
    }
    if has_memory {
        tools.extend(if read_only {
            builder_tools::memory_read_definitions()
        } else {
            crate::memory::definitions()
        });
    }
    tools
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::UserQuestionHandler;
    use anyhow::Result;
    use builder_provider::Event;
    use builder_tools::{ASK_USER_TOOL, UserQuestion, UserQuestionAnswer, Workspace};
    use std::sync::Arc;

    struct DummyProvider;
    impl Provider for DummyProvider {
        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            _: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            unreachable!()
        }
    }

    struct DummyQuestions;
    impl UserQuestionHandler for DummyQuestions {
        fn ask_user(&self, _: &[UserQuestion]) -> Result<Vec<UserQuestionAnswer>> {
            Ok(vec![])
        }
    }

    #[tokio::test]
    async fn run_setup_exposes_ask_user_only_when_question_handler_is_attached() {
        let dir = tempfile::tempdir().unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let headless = Agent::new(
            DummyProvider,
            Profile::default(),
            workspace,
            "s-ask-setup".into(),
            ApprovalMode::ReadOnly,
            None,
        );
        let without = RunSetup::build(&headless, true, false, false).await;
        assert!(
            !without
                .definitions
                .iter()
                .any(|t| t["function"]["name"] == ASK_USER_TOOL),
            "headless/subagent setup must not expose ask_user"
        );
        for expected in ["read_file", "web_search"] {
            assert!(
                without
                    .definitions
                    .iter()
                    .any(|t| t["function"]["name"] == expected),
                "setup must expose {expected}"
            );
        }

        let interactive = headless.with_question_handler(Arc::new(DummyQuestions));
        let with = RunSetup::build(&interactive, true, false, false).await;
        assert!(
            with.definitions
                .iter()
                .any(|t| t["function"]["name"] == ASK_USER_TOOL),
            "interactive setup must expose ask_user"
        );
    }
    #[test]
    fn the_model_is_told_how_many_subagents_really_run_at_once() {
        let profile = Profile::default();
        let notice = |background, capacity| {
            build_parallel_notice(&profile, true, background, capacity)
                .unwrap()
                .content
                .unwrap()
        };
        let background = notice(true, Some(2));
        assert!(background.contains("takes 2 requests at once"));
        assert!(background.contains("up to 1 research subagents concurrently"));
        assert!(background.contains("one at a time"));
        assert!(!background.contains("waits while they run"));

        let foreground = notice(false, Some(2));
        assert!(foreground.contains("up to 2 research subagents concurrently"));
        assert!(foreground.contains("waits while they run"));
    }
}
