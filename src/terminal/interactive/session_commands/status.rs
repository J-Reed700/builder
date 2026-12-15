//! `/status`: the session panel.

use crate::interactive::maintenance::{MemoryTask, configured_index_update_mode};
use anyhow::Result;
use builder::terminal::ui;
use builder_app::{
    agent::{Agent, ApprovalMode, estimate_history_tokens, pending},
    session,
};
use builder_core::domain::session::JournalRepository;
use builder_provider::Endpoint;
use builder_store::Store;

pub(in crate::interactive) async fn print_status_panel(
    agent: &Agent<Endpoint>,
    store: &Store,
    state: &session::Session,
    memory_task: Option<&MemoryTask>,
) -> Result<()> {
    let messages = store.messages(&agent.session)?;
    let gate_status = agent.provider.gate_status().await;
    let index_status = builder_app::code_index::status(store, &agent.workspace)?;
    let coverage = builder_app::code_index::coverage(
        store,
        &agent.workspace,
        agent.memory.as_ref().map(|memory| memory.embeddings()),
    )?;
    let query_summary = builder_app::code_index::query_summary(store, &agent.workspace)?;
    let update_mode = memory_task.map_or_else(
        || configured_index_update_mode(&agent.profile),
        MemoryTask::index_update_description,
    );
    let memory_status = memory_task
        .and_then(MemoryTask::memory_status)
        .unwrap_or_else(|| {
            if agent.memory.is_some() {
                "enabled; worker idle or paused".into()
            } else {
                "disabled".into()
            }
        });
    let used = estimate_history_tokens(&messages, &agent.profile);
    let limit = agent.effective_context().await;
    let percent = used.saturating_mul(100) / limit.max(1);
    let pipeline = &agent.profile.pipeline;
    let mut rows = vec![
        ui::panel::section("Context"),
        ui::panel::field("Messages", ui::panel::count(messages.len())),
        ui::panel::field(
            "History",
            format!(
                "{} of {} tokens  {}  {percent}%",
                ui::panel::count(used),
                ui::panel::count(limit),
                ui::panel::meter(percent, 12)
            ),
        ),
        ui::panel::field(
            "Reserved",
            format!(
                "{} output tokens; tool schemas are counted separately",
                ui::panel::count(agent.fitted_output(limit))
            ),
        ),
        ui::panel::field(
            "Compaction",
            if agent.profile.auto_compact {
                format!(
                    "automatic at {}% · originals retained",
                    agent.profile.compact_at_percent
                )
            } else {
                "off · /compact summarizes on request".into()
            },
        ),
        ui::panel::field(
            "State",
            if pending(&messages) {
                "paused; send a follow-up, /retry, /cancel, or /rewind"
            } else {
                "ready"
            },
        ),
        ui::panel::section("Session"),
        ui::panel::field(
            "Profile",
            if state.overrides().get("model").is_some() {
                format!(
                    "{} · {} (override; config: {})",
                    ui::safe(&state.profile_name),
                    ui::safe(&agent.profile.model),
                    ui::safe(&state.stack.base().model),
                )
            } else {
                format!(
                    "{} · {}",
                    ui::safe(&state.profile_name),
                    ui::safe(&agent.profile.model)
                )
            },
        ),
        ui::panel::field(
            "Approval",
            match agent.approval {
                ApprovalMode::Ask => "approve changes",
                ApprovalMode::ReadOnly => "read only",
                ApprovalMode::Trust => "auto · all tools approved",
            },
        ),
        ui::panel::field(
            "Rounds per run",
            agent
                .max_rounds
                .map_or("until done".to_owned(), |rounds| rounds.to_string()),
        ),
        ui::panel::field("Workspace", ui::short_path(agent.workspace.root())),
        ui::panel::field("Storage", ui::short_path(&state.home)),
    ];
    if state.router.plan_mode() {
        rows.push(ui::panel::field(
            "Mode",
            "plan (writes & shell blocked; /plan off to execute)",
        ));
    }
    // A review `/escalate <profile>` asked for routes without any roles.
    if state.router.is_configured() || state.router.reviewing() {
        rows.push(ui::panel::field(
            "Routing",
            format!(
                "phase: {} · {} model swap{} · {} profile switch{}",
                state.router.phase(),
                state.router.model_swaps(),
                if state.router.model_swaps() == 1 {
                    ""
                } else {
                    "s"
                },
                state.router.profile_switches(),
                if state.router.profile_switches() == 1 {
                    ""
                } else {
                    "es"
                },
            ),
        ));
    }
    if let Some(session_allows) = state.permissions.session_summary() {
        rows.push(ui::panel::field(
            "Session allows",
            ui::safe(&session_allows),
        ));
    }
    if !state.overrides().is_empty() {
        let list: Vec<String> = state
            .overrides()
            .iter()
            .map(|(key, action)| builder_config::describe_override(&key, &action))
            .collect();
        rows.push(ui::panel::field("Overrides", ui::safe(&list.join(", "))));
    }
    // What the profile asks of a request that will not reach the model.
    for note in agent.request_notes(limit) {
        rows.push(ui::panel::field("Not sent", ui::safe(&note)));
    }
    if let Some(gate) = &gate_status
        && let Some(row) = builder::presentation::format_gate_status_row(gate)
    {
        rows.push(ui::panel::field("llama-gate", ui::safe(&row)));
        if !gate.switcher_models.is_empty() && agent.profile.idle_timeout_secs < 240 {
            rows.push(ui::panel::field(
                "Timeout tip",
                format!(
                    "idle_timeout_secs={}s (< 240s); /set idle_timeout_secs=300 avoids cold-swap timeouts",
                    agent.profile.idle_timeout_secs
                ),
            ));
        }
    }
    rows.push(ui::panel::section("Code index"));
    match index_status {
        None => rows.push(ui::panel::field("Build", "not built yet")),
        Some(status) => {
            rows.push(ui::panel::field(
                "Build",
                format!(
                    "generation {} · {} files · {} chunks{}",
                    status.generation,
                    ui::panel::count(status.files),
                    ui::panel::count(status.chunks),
                    coverage
                        .map(|(indexed, total)| format!(" · semantic {indexed}/{total}"))
                        .unwrap_or_default()
                ),
            ));
            rows.push(ui::panel::field(
                "State",
                format!(
                    "{} · {} skipped · refreshed {}",
                    ui::safe(&status.status),
                    status.skipped,
                    ui::safe(&status.completed_at)
                ),
            ));
            rows.push(ui::panel::field("Updates", ui::safe(&update_mode)));
            rows.push(ui::panel::field(
                "Queries",
                format!(
                    "{} · {} abstained · {} stale suppressed · {}ms average",
                    query_summary.queries,
                    query_summary.abstentions,
                    query_summary.stale_suppressions,
                    query_summary.average_elapsed_ms
                ),
            ));
        }
    }
    rows.extend([
        ui::panel::section("Memory"),
        ui::panel::field("Status", ui::safe(&memory_status)),
        ui::panel::section("Guards"),
        ui::panel::field(
            "Progress",
            format!(
                "focus after {} tool calls; tool-free conclusion at {}; full context preserved",
                pipeline.progress_check_calls,
                pipeline.max_no_progress_calls()
            ),
        ),
        ui::panel::field(
            "Failures",
            format!(
                "recovery guidance after {} consecutive failures",
                pipeline.failure_check_calls
            ),
        ),
        ui::panel::field(
            "Tool limits",
            format!(
                "{} per response; {} completed identical shell calls",
                pipeline.tool_calls_per_response, pipeline.identical_shell_calls
            ),
        ),
    ]);
    println!(
        "\n{}",
        ui::panel::render(
            "Status",
            &format!(
                "session {}",
                agent.session.chars().take(8).collect::<String>()
            ),
            &rows,
            ui::panel::width()
        )
    );
    Ok(())
}
