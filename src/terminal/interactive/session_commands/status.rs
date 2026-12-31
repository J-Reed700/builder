//! `/status`: the session panel.

use anyhow::Result;
use builder::terminal::{tui, ui};
use builder_app::maintenance::{IdleWorker, configured_index_update_mode};
use builder_app::{
    agent::{Agent, pending},
    session,
};
use builder_config::PipelineSettings;
use builder_core::domain::{
    code_index::{CodeIndexStatus, CodeQuerySummary},
    protocol::Message,
    session::JournalRepository,
};
use builder_provider::{Endpoint, GateStatus};
use builder_store::Store;

pub(in crate::interactive) async fn print_status_panel(
    agent: &Agent<Endpoint>,
    store: &Store,
    state: &session::Session,
    idle_work: Option<&IdleWorker>,
) -> Result<()> {
    let rows = build_status_rows(agent, store, state, idle_work).await?;
    let w = tui::panel_width();
    let rendered = ui::panel::render(
        "Status",
        &format!(
            "session {}",
            agent.session.chars().take(8).collect::<String>()
        ),
        &rows,
        w,
    );
    tui::out::card("Status", tui::state::SystemTone::Accent, &rendered);
    Ok(())
}

async fn build_status_rows(
    agent: &Agent<Endpoint>,
    store: &Store,
    state: &session::Session,
    idle_work: Option<&IdleWorker>,
) -> Result<Vec<ui::panel::Row>> {
    let messages = store.messages(&agent.session)?;
    let gate_status = agent.provider.gate_status().await;
    let index_status = builder_app::code_index::status(store, &agent.workspace)?;
    let coverage = builder_app::code_index::coverage(
        store,
        &agent.workspace,
        agent.memory.as_ref().map(|memory| memory.embeddings()),
    )?;
    let query_summary = builder_app::code_index::query_summary(store, &agent.workspace)?;
    let update_mode = idle_work.map_or_else(
        || configured_index_update_mode(&agent.profile),
        IdleWorker::index_update_description,
    );
    let memory_status = resolve_memory_status(agent, idle_work);
    let limit = agent.effective_context().await;
    let accounting = agent.context_accounting(store, &messages, limit);

    let mut rows = Vec::new();
    rows.extend(context_section(agent, &messages, accounting));
    rows.extend(session_section(agent, state, limit, gate_status.as_ref()));
    rows.extend(code_index_section(
        index_status.as_ref(),
        coverage,
        &update_mode,
        &query_summary,
    ));
    rows.extend(memory_section(&memory_status));
    rows.extend(guards_section(&agent.profile.pipeline));
    Ok(rows)
}

fn resolve_memory_status(agent: &Agent<Endpoint>, idle_work: Option<&IdleWorker>) -> String {
    idle_work
        .and_then(IdleWorker::memory_status)
        .unwrap_or_else(|| {
            if agent.memory.is_some() {
                "enabled; worker idle or paused".into()
            } else {
                "disabled".into()
            }
        })
}

fn context_section(
    agent: &Agent<Endpoint>,
    messages: &[Message],
    accounting: builder_core::domain::context::ContextAccounting,
) -> Vec<ui::panel::Row> {
    let percent = accounting.budget_percent();
    let basis = if accounting.calibrated {
        "calibrated"
    } else {
        "estimated"
    };
    let history_detail = if accounting.images > 0 {
        format!(
            "{} tokens ({} text + {} images, {basis})",
            ui::panel::count(accounting.history()),
            ui::panel::count(accounting.conversation),
            ui::panel::count(accounting.images),
        )
    } else {
        format!(
            "{} tokens ({basis})",
            ui::panel::count(accounting.history())
        )
    };
    vec![
        ui::panel::section("Context"),
        ui::panel::field("Messages", ui::panel::count(messages.len())),
        ui::panel::meter_field_with_level(
            "Budget",
            format!(
                "{} of {} tokens",
                ui::panel::count(accounting.budget_used()),
                ui::panel::count(accounting.window),
            ),
            percent,
            accounting.level(),
            12,
            format!("{percent}%"),
        ),
        ui::panel::field("History", history_detail),
        ui::panel::field(
            "Reserved",
            format!(
                "{} output tokens",
                ui::panel::count(accounting.reserved_output)
            ),
        ),
        ui::panel::field(
            "Compaction",
            if agent.profile.auto_compact {
                format!(
                    "auto at {}% ({} tokens)",
                    accounting.compact_at_percent,
                    ui::panel::count(accounting.compact_threshold()),
                )
            } else {
                "manual (/compact)".into()
            },
        ),
        ui::panel::field(
            "State",
            if pending(messages) {
                "paused; send a follow-up, /retry, /cancel, or /rewind"
            } else {
                "ready"
            },
        ),
    ]
}

fn session_section(
    agent: &Agent<Endpoint>,
    state: &session::Session,
    limit: usize,
    gate_status: Option<&GateStatus>,
) -> Vec<ui::panel::Row> {
    let mut rows = vec![
        ui::panel::section("Session"),
        ui::panel::field("Profile", format_profile_row(agent, state)),
    ];
    if let Some(effort) = agent.profile.reasoning_effort {
        rows.push(ui::panel::field("Effort", effort.to_string()));
    }
    rows.extend([
        ui::panel::field(
            "Approval",
            crate::interactive::approval_label(agent.approval),
        ),
        ui::panel::field(
            "Rounds per run",
            agent
                .max_rounds
                .map_or("until done".to_owned(), |rounds| rounds.to_string()),
        ),
        ui::panel::field("Workspace", ui::short_path(agent.workspace.root())),
    ]);
    if let Some(branch) = ui::git_branch(agent.workspace.root()) {
        rows.push(ui::panel::field("Git branch", branch));
    }
    rows.push(ui::panel::field("Storage", ui::short_path(&state.home)));
    if state.router.plan_mode() {
        rows.push(ui::panel::field(
            "Mode",
            "plan (writes & shell blocked; /plan off to execute)",
        ));
    }
    // A review `/escalate <profile>` asked for routes without any roles.
    if state.router.is_configured() || state.router.reviewing() {
        rows.push(ui::panel::field("Routing", format_routing_row(state)));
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
    if let Some(gate) = gate_status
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
    rows
}

fn format_profile_row(agent: &Agent<Endpoint>, state: &session::Session) -> String {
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
    }
}

fn format_routing_row(state: &session::Session) -> String {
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
    )
}

fn code_index_section(
    index_status: Option<&CodeIndexStatus>,
    coverage: Option<(usize, usize)>,
    update_mode: &str,
    query_summary: &CodeQuerySummary,
) -> Vec<ui::panel::Row> {
    let mut rows = vec![ui::panel::section("Code index")];
    match index_status {
        None => rows.push(ui::panel::field("Build", "not built yet")),
        Some(status) => {
            rows.push(ui::panel::field(
                "Build",
                format!(
                    "{} · {} · generation {}{}",
                    counted(status.files, "file"),
                    counted(status.chunks, "chunk"),
                    status.generation,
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
                    ago(&status.completed_at, chrono::Utc::now())
                ),
            ));
            rows.push(ui::panel::field("Updates", ui::safe(update_mode)));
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
    rows
}

fn counted(count: usize, what: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{} {what}{plural}", ui::panel::count(count))
}

/// How long before `now` the stored time `at` was.
fn ago(at: &str, now: chrono::DateTime<chrono::Utc>) -> String {
    let Ok(at) = chrono::DateTime::parse_from_rfc3339(at) else {
        return ui::safe(at);
    };
    match now.signed_duration_since(at).num_minutes() {
        ..1 => "just now".to_owned(),
        minutes @ 1..60 => format!("{minutes} min ago"),
        minutes @ 60..1440 => format!("{} h ago", minutes / 60),
        minutes => format!("{} d ago", minutes / 1440),
    }
}

fn memory_section(memory_status: &str) -> Vec<ui::panel::Row> {
    vec![
        ui::panel::section("Memory"),
        ui::panel::field("Status", ui::safe(memory_status)),
    ]
}

fn guards_section(pipeline: &PipelineSettings) -> Vec<ui::panel::Row> {
    vec![
        ui::panel::section("Guards"),
        ui::panel::field(
            "Stall",
            format!(
                "after {} calls without progress",
                pipeline.progress_check_calls
            ),
        ),
        ui::panel::field(
            "Failures",
            format!(
                "recovery after {} consecutive failures",
                pipeline.failure_check_calls
            ),
        ),
        ui::panel::field(
            "Tool limits",
            format!(
                "{} per response · {} identical shell calls",
                pipeline.tool_calls_per_response, pipeline.identical_shell_calls
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_app::agent::ApprovalMode;
    use builder_config::{Config, ProfileOverrides};
    use builder_core::domain::session::SessionRepository;
    use builder_tools::Workspace;

    #[test]
    fn a_stored_time_is_told_by_its_age() {
        let now = "2026-12-30T12:00:00Z".parse().unwrap();
        for (at, said) in [
            ("2026-12-30T11:59:30.234343+00:00", "just now"),
            ("2026-12-30T12:00:05+00:00", "just now"),
            ("2026-12-30T11:15:00+00:00", "45 min ago"),
            ("2026-12-30T07:00:00+00:00", "5 h ago"),
            ("2026-12-27T12:00:00+00:00", "3 d ago"),
            ("unknown", "unknown"),
        ] {
            assert_eq!(ago(at, now), said);
        }
    }

    #[tokio::test]
    async fn status_panel_renders_all_sections_and_reuses_approval_labels() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("s", "local", home.path(), "system").unwrap();
        let config = Config::default();
        let state = crate::interactive::session_for_tests(
            home.path(),
            config.clone(),
            "local",
            ProfileOverrides::default(),
        );
        let profile = config.profiles["local"].clone();
        for mode in ApprovalMode::ALL {
            let agent = Agent::new(
                Endpoint::new(profile.clone()).unwrap(),
                profile.clone(),
                Workspace::unenforced(home.path()).unwrap(),
                session.clone(),
                mode,
                None,
            );
            let rows = build_status_rows(&agent, &store, &state, None)
                .await
                .unwrap();
            let rendered = ui::panel::render("Status", "session test", &rows, 80);
            for heading in ["Context", "Session", "Code index", "Memory", "Guards"] {
                assert!(rendered.contains(heading), "missing {heading}: {rendered}");
            }
            assert!(
                rendered.contains(crate::interactive::approval_label(mode)),
                "missing approval label for {mode:?}: {rendered}"
            );
        }
    }
}
