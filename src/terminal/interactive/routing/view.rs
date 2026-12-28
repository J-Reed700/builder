//! Read-only routing table rendering and interactive screen view-model building.
use super::mutate::session_keys;
use builder::terminal::{
    input::{
        model_settings,
        routing::{Resolved, RoleLine, RoutingView},
    },
    ui,
};
use builder_app::{agent::RoleRow, session};
use builder_config::ModelSettings;

/// The role table, as the router sees the session's roles.
pub(super) fn print_table(state: &session::Session) {
    let table = state.router.role_table();
    let session = session_keys(state);
    let origin = |key: &str| {
        if session.iter().any(|set| set == key) {
            " [session]"
        } else {
            ""
        }
    };
    println!("\n  Role routing for '{}'", ui::safe(&state.profile_name));
    for row in &table.rows {
        println!(
            "{}",
            row_line(row, origin(&format!("routing.{}", row.role)))
        );
        if let Some(reason) = &row.refusal {
            println!("    {:<12} refused: {}", "", ui::safe(reason));
        } else if let Some(resolved) = &row.resolved
            && let Some(summary) = model_settings_for(state, &resolved.profile, &resolved.model)
                .and_then(|s| model_settings::summarize(&s))
        {
            println!("    {:<12} tuned: {}", "", ui::safe(&summary));
        }
    }
    let panel_line = if state.config.review_panel.is_empty() {
        "(unset)".to_owned()
    } else {
        state.config.review_panel.join(" → ")
    };
    println!("    {:<12} {}", "panel", ui::safe(&panel_line));
    println!(
        "    {:<12} {}{}",
        "stall",
        if table.escalate_on_stall { "on" } else { "off" },
        origin("routing.escalate_on_stall")
    );
    println!(
        "    {:<12} {}{}",
        "cycles",
        table.max_review_cycles,
        origin("routing.max_review_cycles")
    );
    if let Some(note) = plan_mode_note(state) {
        println!("\n  {note}");
    }
    println!();
}

/// While plan mode is active, remind the user right below the routing table
/// what model is currently running and whether the next turn or only `/plan on`
/// will switch to `routing.planner`. Queries the router directly so `/model`
/// and `/escalate` choices made inside plan mode never promise a next-turn
/// switch the router will not make.
pub(super) fn plan_mode_note(state: &session::Session) -> Option<String> {
    if !state.router.plan_mode() {
        return None;
    }
    let active = format!(
        "{} · {}",
        ui::safe(state.router.active_profile_name()),
        ui::safe(state.router.active_model()),
    );
    let next_turn_to_planner = state
        .router
        .propose_round(builder_app::agent::RoundSignal::default())
        .ok()
        .and_then(|proposal| proposal.transition().cloned())
        .filter(|transition| transition.to_phase == builder_app::agent::MacroPhase::Plan);
    if let Some(transition) = next_turn_to_planner {
        return Some(format!(
            "Plan mode is ON (active: {active}) — next turn or `/plan on` will switch to planner ({} · {}).",
            ui::safe(&transition.to_profile),
            ui::safe(&transition.to_model),
        ));
    }
    let manual_to_planner = state
        .router
        .propose_plan_mode(true)
        .ok()
        .and_then(|proposal| proposal.transition().cloned());
    if let Some(transition) = manual_to_planner {
        return Some(format!(
            "Plan mode is ON (active: {active}) — run `/plan on` to switch to planner ({} · {}).",
            ui::safe(&transition.to_profile),
            ui::safe(&transition.to_model),
        ));
    }
    Some(format!(
        "Plan mode is ON (active: {active}; use `/plan off` or `/plan execute` to leave plan mode).",
    ))
}

/// The table line of one role, with `marker` after its target (or after
/// `(unset)`, since an unset role can be the session's own change too).
pub(super) fn row_line(row: &RoleRow, marker: &str) -> String {
    let Some(target) = &row.target else {
        return format!("    {:<12} (unset){marker}", row.role);
    };
    match &row.resolved {
        Some(resolved) => format!(
            "    {:<12} {}{marker} -> {} · {} @ {}",
            row.role,
            ui::safe(target),
            ui::safe(&resolved.profile),
            ui::safe(&resolved.model),
            ui::safe(&resolved.base_url)
        ),
        None => format!(
            "    {:<12} {}{marker} -> unresolved",
            row.role,
            ui::safe(target)
        ),
    }
}

/// The routing screen's view of the session, from the router's own table.
pub(super) fn view_of(state: &session::Session) -> RoutingView {
    let table = state.router.role_table();
    let session = session_keys(state);
    let set = |key: &str| session.iter().any(|k| k == key);
    RoutingView {
        profile: state.profile_name.clone(),
        roles: table
            .rows
            .into_iter()
            .map(|row| {
                let settings = runs_on(&row, state)
                    .and_then(|(profile, model)| model_settings_for(state, &profile, &model));
                let tuned_count = settings.as_ref().map_or(0, |s| s.set_keys().len());
                let tuned = settings.as_ref().and_then(model_settings::summarize);
                RoleLine {
                    session: set(&format!("routing.{}", row.role)),
                    role: row.role.to_owned(),
                    target: row.target,
                    resolved: row.resolved.map(|resolved| Resolved {
                        profile: resolved.profile,
                        model: resolved.model,
                        base_url: resolved.base_url,
                    }),
                    refusal: row.refusal,
                    tuned_count,
                    tuned,
                }
            })
            .collect(),
        review_panel: state.config.review_panel.clone(),
        stall: table.escalate_on_stall,
        stall_session: set("routing.escalate_on_stall"),
        cycles: table.max_review_cycles,
        cycles_session: set("routing.max_review_cycles"),
        session_changes: session.len(),
    }
}

pub(super) fn model_settings_for(
    state: &session::Session,
    profile_name: &str,
    model: &str,
) -> Option<ModelSettings> {
    let profile = if profile_name == state.profile_name {
        state.stack.base()
    } else {
        state.config.profiles.get(profile_name)?
    };
    profile.models.get(model).cloned()
}

/// The profile and model a role runs on: its target's, or, for a role that is
/// unset, the model of the profile whose roles these are. `None` when its
/// target does not resolve, and for an unset reviewer, which nothing runs on.
pub(super) fn runs_on(row: &RoleRow, state: &session::Session) -> Option<(String, String)> {
    match (&row.target, &row.resolved) {
        (_, Some(resolved)) => Some((resolved.profile.clone(), resolved.model.clone())),
        (None, None) if row.role != "reviewer" => Some((
            state.router.home_profile_name().to_owned(),
            state.router.home_model().to_owned(),
        )),
        _ => None,
    }
}
