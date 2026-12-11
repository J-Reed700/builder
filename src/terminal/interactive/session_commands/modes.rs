//! `/approval`, `/plan` and `/escalate`: the approval mode and the routing
//! moves the user asks for, carried through a model gate when one is in the way.

use crate::cli::Approval;
use crate::interactive::{
    TerminalSession,
    overrides::{await_gate_swap, split_args},
};
use anyhow::{Result, bail, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{Agent, ApprovalMode, RouteProposal, RouteTransition, switch_kind},
    session::{self, ApplyTransition},
};
use builder_provider::Endpoint;
use builder_store::Store;
use std::{future::Future, pin::Pin};

/// Handle `/approval [ask|read-only|trust]`: show or change how this session
/// treats actions that need approval. A session started with `--approval
/// read-only` stays read-only.
pub(in crate::interactive) fn handle_approval_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    state: &session::Session,
) -> Result<()> {
    use clap::ValueEnum;
    let modes: Vec<String> = Approval::value_variants()
        .iter()
        .filter_map(|mode| mode.to_possible_value())
        .map(|value| value.get_name().to_owned())
        .collect();
    let usage = format!("Usage: /approval [{}]", modes.join("|"));
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "{usage}");
    let Some(arg) = args.first() else {
        println!(
            "\n  Approval mode: {}{}\n  {usage}\n",
            crate::interactive::approval_label(agent.approval),
            if state.approval_ceiling.is_some() {
                " (locked: this session started read-only)"
            } else {
                ""
            }
        );
        return Ok(());
    };
    let mode: ApprovalMode = Approval::from_str(arg, true)
        .map_err(|_| anyhow::anyhow!("Unknown approval mode '{arg}'. {usage}"))?
        .into();
    agent.approval = session::admit_approval(mode, state.approval_ceiling).map_err(|_| {
        anyhow::anyhow!(
            "This session started with --approval read-only, which /approval cannot lift. Restart without it to change the mode."
        )
    })?;
    println!(
        "\n  Approval mode: {}\n",
        crate::interactive::approval_label(agent.approval)
    );
    Ok(())
}

/// Handle `/plan [on|off|execute|status]`: interactive planning mode with
/// mechanical write/execute blocking and seamless macro-phase handoff.
pub(in crate::interactive) async fn handle_plan_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "Usage: /plan [on|off|execute|status]");
    let next_enabled = match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None => !state.router.plan_mode(),
        Some("on") => true,
        Some("off" | "execute") => false,
        Some("status") => {
            println!(
                "Plan mode is {} (active: {} · {}).",
                if state.router.plan_mode() {
                    "ON"
                } else {
                    "OFF"
                },
                ui::safe(&state.profile_name),
                ui::safe(&agent.profile.model),
            );
            return Ok(());
        }
        Some(other) => {
            bail!("Unknown /plan argument '{other}'. Usage: /plan [on|off|execute|status]")
        }
    };

    state.refresh_config_from_disk();
    let proposal = state.router.propose_plan_mode(next_enabled)?;
    carry_out(agent, store, state, proposal).await?;

    if state.router.plan_mode() {
        println!(
            "\n  Plan mode ON — writes and shell execution are blocked until /plan off ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    } else {
        println!(
            "\n  Plan mode OFF — implementation mode active; edits and commands enabled ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    }
    Ok(())
}

/// Handle `/escalate [profile]`: explicitly switch to `routing.reviewer` (or a
/// named profile) without touching the local model when it is another profile.
pub(in crate::interactive) async fn handle_escalate_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "Usage: /escalate [profile]");
    state.refresh_config_from_disk();
    let explicit_profile = args.first().map(String::as_str);
    let proposal = state.router.propose_escalation(explicit_profile)?;
    let Some(transition) = carry_out(agent, store, state, proposal).await? else {
        println!(
            "\n  Already on the reviewer: {} · {}\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
        return Ok(());
    };
    println!(
        "\n  Escalated to reviewer: {} · {} ({}) · conversation preserved\n",
        ui::safe(&state.profile_name),
        ui::safe(&agent.profile.model),
        switch_kind(transition.same_endpoint),
    );
    Ok(())
}

/// [`session::Session::carry_out`] for `/plan` or `/escalate`, then what the
/// terminal shows of it. When the move asks a `llama-gate` to load another
/// model, the user is told and may skip the wait with Ctrl+C
/// ([`GateProgress`]): the command is then cancelled, and the session stays as
/// it was.
pub(super) async fn carry_out(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    proposal: RouteProposal,
) -> Result<Option<RouteTransition>> {
    let carried = state.carry_out(agent, store, proposal, &GateProgress).await;
    state.tell();
    carried
}

/// [`Agent::apply_transition`], with a gate's model load shown and skippable.
pub(super) struct GateProgress;

impl ApplyTransition for GateProgress {
    fn apply<'a>(
        &'a self,
        agent: &'a mut Agent<Endpoint>,
        transition: &'a RouteTransition,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        Box::pin(async move {
            let loads = transition.same_endpoint
                && agent
                    .provider
                    .gate_status()
                    .await
                    .is_some_and(|gate| gate.would_load(&transition.to_model));
            if !loads {
                return agent.apply_transition(transition).await;
            }
            match await_gate_swap(&transition.to_model, agent.apply_transition(transition)).await? {
                Some(applied) => applied,
                None => bail!(
                    "Cancelled; staying on {}. llama-gate will load that model again before the next request",
                    transition.from_model
                ),
            }
        })
    }
}
