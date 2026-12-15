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
    agent::{
        Agent, ApprovalMode, AutomatedPlanWorkflow, RouteProposal, RouteTransition, switch_kind,
    },
    session::{self, ApplyTransition},
};
use builder_config::MAX_REVIEW_CYCLES_LIMIT;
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
            "This session is locked read-only: it was started with --approval read-only, which /approval cannot lift. Resume it with --approval ask or trust to change the mode."
        )
    })?;
    println!(
        "\n  Approval mode: {}\n",
        crate::interactive::approval_label(agent.approval)
    );
    Ok(())
}

/// Automated Implement <-> Review workflow launch returned when the user runs
/// `/plan execute --auto`.
pub(in crate::interactive) struct AutoExecutePlan {
    pub prompt: String,
    pub workflow: AutomatedPlanWorkflow,
}

const PLAN_USAGE: &str =
    "Usage: /plan [on|off|execute [--auto [--max-cycles N] [instructions]]|status]";

/// Handle `/plan [on|off|execute [--auto [--max-cycles N] [instructions]]|status]`:
/// interactive planning mode with mechanical write/execute blocking, seamless
/// macro-phase handoff, and opt-in automated Implement <-> Review execution.
pub(in crate::interactive) async fn handle_plan_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<Option<AutoExecutePlan>> {
    let args = split_args(arg_str)?;
    let (next_enabled, auto_opts) = match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None => (!state.router.plan_mode(), None),
        Some("on") => {
            ensure!(args.len() == 1, "{PLAN_USAGE}");
            (true, None)
        }
        Some("off") => {
            ensure!(args.len() == 1, "{PLAN_USAGE}");
            (false, None)
        }
        Some("execute") => {
            let rest = &args[1..];
            if rest.is_empty() {
                (false, None)
            } else {
                let mut auto = false;
                let mut max_cycles: Option<u8> = None;
                let mut instructions: Vec<String> = Vec::new();
                let mut i = 0;
                while i < rest.len() {
                    match rest[i].as_str() {
                        "--auto" => {
                            auto = true;
                            i += 1;
                        }
                        "--max-cycles" => {
                            let raw = rest.get(i + 1).ok_or_else(|| {
                                anyhow::anyhow!("--max-cycles requires a value (1..={MAX_REVIEW_CYCLES_LIMIT}). {PLAN_USAGE}")
                            })?;
                            let parsed: u8 = raw.parse().map_err(|_| {
                                anyhow::anyhow!(
                                    "Invalid --max-cycles value '{raw}'; expected 1..={MAX_REVIEW_CYCLES_LIMIT}."
                                )
                            })?;
                            ensure!(
                                (1..=MAX_REVIEW_CYCLES_LIMIT).contains(&parsed),
                                "--max-cycles must be between 1 and {MAX_REVIEW_CYCLES_LIMIT}."
                            );
                            max_cycles = Some(parsed);
                            i += 2;
                        }
                        other if other.starts_with("--max-cycles=") => {
                            let raw = &other["--max-cycles=".len()..];
                            let parsed: u8 = raw.parse().map_err(|_| {
                                anyhow::anyhow!(
                                    "Invalid --max-cycles value '{raw}'; expected 1..={MAX_REVIEW_CYCLES_LIMIT}."
                                )
                            })?;
                            ensure!(
                                (1..=MAX_REVIEW_CYCLES_LIMIT).contains(&parsed),
                                "--max-cycles must be between 1 and {MAX_REVIEW_CYCLES_LIMIT}."
                            );
                            max_cycles = Some(parsed);
                            i += 1;
                        }
                        other if other.starts_with('-') => {
                            bail!("Unknown /plan execute option '{other}'. {PLAN_USAGE}");
                        }
                        word => {
                            instructions.push(word.to_owned());
                            i += 1;
                        }
                    }
                }
                ensure!(
                    auto,
                    "Extra arguments on `/plan execute` require `--auto`. {PLAN_USAGE}"
                );
                (false, Some((max_cycles, instructions.join(" "))))
            }
        }
        Some("status") => {
            ensure!(args.len() == 1, "{PLAN_USAGE}");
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
            return Ok(None);
        }
        Some(other) => {
            bail!("Unknown /plan argument '{other}'. {PLAN_USAGE}")
        }
    };

    state.refresh_config_from_disk();
    let proposal = state.router.propose_plan_mode(next_enabled)?;
    carry_out(agent, store, state, proposal).await?;

    if let Some((override_cycles, extra)) = auto_opts {
        let max_cycles = override_cycles.unwrap_or(state.router.routing().max_review_cycles);
        let reviewer_target = state.router.routing().reviewer.as_ref();
        let has_reviewer = reviewer_target.is_some();
        if let Some(reviewer) = reviewer_target {
            println!(
                "\n  Plan execute --auto — implementer ({} · {}) → reviewer ({}), up to {max_cycles} review cycle{}.\n",
                ui::safe(&state.profile_name),
                ui::safe(&agent.profile.model),
                ui::safe(&reviewer.to_string()),
                if max_cycles == 1 { "" } else { "s" },
            );
        } else {
            println!(
                "\n  Plan execute --auto — implementer ({} · {}); routing.reviewer is unset so no automatic review pass will run.\n",
                ui::safe(&state.profile_name),
                ui::safe(&agent.profile.model),
            );
        }
        let prompt = if extra.trim().is_empty() {
            "Execute the approved plan cleanly and verify your changes.".to_owned()
        } else {
            format!(
                "Execute the approved plan cleanly and verify your changes.\n\nAdditional instructions: {}",
                extra.trim()
            )
        };
        return Ok(Some(AutoExecutePlan {
            prompt,
            workflow: AutomatedPlanWorkflow::new(max_cycles, has_reviewer),
        }));
    }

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
    Ok(None)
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
