//! `/approval`, `/plan` and `/escalate`: the approval mode and the routing
//! moves the user asks for, carried through a model gate when one is in the way.

use crate::interactive::{
    TerminalSession,
    overrides::{await_gate_swap, split_args},
};
use anyhow::{Result, bail, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{
        Agent, ApprovalMode, AutomatedPlanWorkflow, RouteProposal, RouteTransition,
        TransitionReason, switch_kind,
    },
    session::{self, ApplyTransition},
};
use builder_config::MAX_REVIEW_CYCLES_LIMIT;
use builder_provider::Endpoint;
use builder_store::Store;
use std::{future::Future, pin::Pin};

/// Handle `/approval [ask|read-only|trust]`: show or change how this session
/// treats actions that need approval, persisting any change to the session
/// store immediately. A session started with `--approval read-only` stays
/// read-only.
pub(in crate::interactive) fn handle_approval_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let modes = ApprovalMode::ALL.map(ApprovalMode::name);
    let usage = format!("Usage: /approval [{}]", modes.join("|"));
    let args = split_args(arg_str)?;
    ensure!(args.len() <= 1, "{usage}");
    let Some(arg) = args.first() else {
        tui_println!(
            "\n  Approval mode: {}{}\n  {usage}\n",
            ui::approval_label(agent.approval),
            if state.approval_ceiling.is_some() {
                " (locked: this session started read-only)"
            } else {
                ""
            }
        );
        return Ok(());
    };
    let mode: ApprovalMode = arg
        .parse()
        .map_err(|_| anyhow::anyhow!("Unknown approval mode '{arg}'. {usage}"))?;
    let next = session::admit_approval(mode, state.approval_ceiling).map_err(|_| {
        anyhow::anyhow!(
            "Session is locked read-only (--approval read-only). Resume with --approval ask or trust to change it."
        )
    })?;
    let previous = agent.approval;
    agent.approval = next;
    if let Err(error) = state.save_state(store, agent) {
        agent.approval = previous;
        return Err(error);
    }
    tui_println!(
        "\n  Approval mode: {}\n",
        ui::approval_label(agent.approval)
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

#[derive(Debug, PartialEq, Eq)]
struct AutoExecuteArgs {
    max_cycles: Option<u8>,
    instructions: String,
}

#[derive(Debug, PartialEq, Eq)]
enum PlanCommand {
    Toggle,
    On,
    Off,
    Status,
    Execute(Option<AutoExecuteArgs>),
}

fn parse_plan_command(args: &[String]) -> Result<PlanCommand> {
    match args.first().map(|s| s.to_ascii_lowercase()).as_deref() {
        None => Ok(PlanCommand::Toggle),
        Some("on") => {
            ensure!(args.len() == 1, "{PLAN_USAGE}");
            Ok(PlanCommand::On)
        }
        Some("off") => {
            ensure!(args.len() == 1, "{PLAN_USAGE}");
            Ok(PlanCommand::Off)
        }
        Some("status") => {
            ensure!(args.len() == 1, "{PLAN_USAGE}");
            Ok(PlanCommand::Status)
        }
        Some("execute") => Ok(PlanCommand::Execute(parse_execute_args(&args[1..])?)),
        Some(other) => bail!("Unknown /plan argument '{other}'. {PLAN_USAGE}"),
    }
}

fn parse_execute_args(rest: &[String]) -> Result<Option<AutoExecuteArgs>> {
    if rest.is_empty() {
        return Ok(None);
    }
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
                    anyhow::anyhow!(
                        "--max-cycles requires a value (1..={MAX_REVIEW_CYCLES_LIMIT}). {PLAN_USAGE}"
                    )
                })?;
                max_cycles = Some(parse_max_cycles(raw)?);
                i += 2;
            }
            other if other.starts_with("--max-cycles=") => {
                let raw = &other["--max-cycles=".len()..];
                max_cycles = Some(parse_max_cycles(raw)?);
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
    Ok(Some(AutoExecuteArgs {
        max_cycles,
        instructions: instructions.join(" "),
    }))
}

fn parse_max_cycles(raw: &str) -> Result<u8> {
    let parsed: u8 = raw.parse().map_err(|_| {
        anyhow::anyhow!(
            "Invalid --max-cycles value '{raw}'; expected 1..={MAX_REVIEW_CYCLES_LIMIT}."
        )
    })?;
    ensure!(
        (1..=MAX_REVIEW_CYCLES_LIMIT).contains(&parsed),
        "--max-cycles must be between 1 and {MAX_REVIEW_CYCLES_LIMIT}."
    );
    Ok(parsed)
}

fn print_plan_status(agent: &Agent<Endpoint>, state: &session::Session) {
    tui_println!(
        "Plan mode is {} (active: {} · {}).",
        if state.router.plan_mode() {
            "ON"
        } else {
            "OFF"
        },
        ui::safe(&state.profile_name),
        ui::safe(&agent.profile.model),
    );
}

fn build_auto_execute_plan(
    agent: &Agent<Endpoint>,
    state: &session::Session,
    opts: AutoExecuteArgs,
) -> AutoExecutePlan {
    let max_cycles = opts
        .max_cycles
        .unwrap_or(state.router.routing().max_review_cycles);
    let reviewer_target = state.router.routing().reviewer.as_ref();
    let has_reviewer = reviewer_target.is_some();
    if let Some(reviewer) = reviewer_target {
        tui_println!(
            "\n  Auto-executing plan: {} · {} → reviewer {}, max {max_cycles} cycle{}.\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
            ui::safe(&reviewer.to_string()),
            if max_cycles == 1 { "" } else { "s" },
        );
    } else {
        tui_println!(
            "\n  Auto-executing plan: {} · {} (no reviewer configured).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    }
    let prompt = if opts.instructions.trim().is_empty() {
        "Execute the approved plan cleanly and verify your changes.".to_owned()
    } else {
        format!(
            "Execute the approved plan cleanly and verify your changes.\n\nAdditional instructions: {}",
            opts.instructions.trim()
        )
    };
    AutoExecutePlan {
        prompt,
        workflow: AutomatedPlanWorkflow::new(max_cycles, has_reviewer),
    }
}

fn print_plan_mode_banner(agent: &Agent<Endpoint>, state: &session::Session) {
    if state.router.plan_mode() {
        tui_println!(
            "\n  Plan mode ON — read-only until /plan off ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    } else {
        tui_println!(
            "\n  Plan mode OFF — edits and commands enabled ({} · {}).\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
    }
}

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
    let command = parse_plan_command(&args)?;
    if matches!(command, PlanCommand::Status) {
        print_plan_status(agent, state);
        return Ok(None);
    }

    let was_enabled = state.router.plan_mode();
    let toggled = matches!(command, PlanCommand::Toggle);
    let (next_enabled, execute, auto_opts) = match command {
        PlanCommand::Toggle => (!was_enabled, false, None),
        PlanCommand::On => (true, false, None),
        PlanCommand::Off => (false, false, None),
        PlanCommand::Execute(opts) => (false, true, opts),
        PlanCommand::Status => unreachable!("handled above"),
    };

    state.refresh_config_from_disk();
    let proposal = if execute {
        state.router.propose_execution()?
    } else {
        state.router.propose_plan_mode(next_enabled)?
    };
    if let Some(transition) = proposal.transition() {
        tui_println!(
            "\n  {}\n",
            plan_transition_notice(was_enabled, next_enabled, toggled, transition)
        );
    }
    carry_out(agent, store, state, proposal).await?;

    if let Some(opts) = auto_opts {
        return Ok(Some(build_auto_execute_plan(agent, state, opts)));
    }
    print_plan_mode_banner(agent, state);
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
        tui_println!(
            "\n  Already on the reviewer: {} · {}\n",
            ui::safe(&state.profile_name),
            ui::safe(&agent.profile.model),
        );
        return Ok(());
    };
    tui_println!(
        "\n  Escalated to reviewer: {} · {} ({}) · conversation preserved\n  It stays on the reviewer until you move it; /plan execute goes to the implementer.\n",
        ui::safe(&state.profile_name),
        ui::safe(&agent.profile.model),
        switch_kind(transition.same_endpoint),
    );
    Ok(())
}

/// Explicit pre-swap message for `/plan` whenever the command is about to
/// switch models or profiles, so the user sees both the current plan-mode
/// state and which role is being loaded before a potentially slow gate swap.
pub(super) fn plan_transition_notice(
    was_enabled: bool,
    next_enabled: bool,
    toggled: bool,
    transition: &RouteTransition,
) -> String {
    let target = format!(
        "{} · {}",
        ui::safe(&transition.to_profile),
        ui::safe(&transition.to_model),
    );
    match (was_enabled, next_enabled, toggled) {
        (true, false, true) => format!(
            "Plan mode ON → OFF · switching to implementer ({target}; Ctrl+C keeps plan mode ON)."
        ),
        (true, false, false) => {
            format!("Plan mode ON → OFF · switching to implementer ({target}).")
        }
        (false, true, true) => format!("Plan mode OFF → ON · switching to planner ({target})."),
        (false, true, false) => format!("Plan mode OFF → ON · switching to planner ({target})."),
        (true, true, _) => format!("Plan mode ON · switching to planner ({target})."),
        (false, false, _) => format!("Plan mode OFF · switching to implementer ({target})."),
    }
}

/// Error reported when the user cancels a `llama-gate` model swap with Ctrl+C:
/// for `/plan` transitions, explicitly reiterates that plan mode did not
/// change and tailors the retry hint to the cancelled direction.
pub(super) fn cancelled_gate_message(
    transition: &RouteTransition,
    plan_mode_before: bool,
) -> String {
    let from = ui::safe(&transition.from_model);
    match (transition.reason, plan_mode_before) {
        (TransitionReason::PlanModeExited, true) => format!(
            "Cancelled · plan mode is still ON (staying on {from}; run `/plan off` to leave)."
        ),
        (TransitionReason::PlanModeEntered, true) => format!(
            "Cancelled · plan mode is still ON (staying on {from}; run `/plan on` to retry)."
        ),
        (TransitionReason::PlanModeEntered, false) => format!(
            "Cancelled · plan mode is still OFF (staying on {from}; run `/plan on` to retry)."
        ),
        (TransitionReason::PlanModeExited, false) => format!(
            "Cancelled · plan mode is still OFF (staying on {from}; run `/plan execute` to retry)."
        ),
        _ => format!("Cancelled · staying on {from}."),
    }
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
    let progress = GateProgress {
        plan_mode_before: state.router.plan_mode(),
    };
    let carried = state.carry_out(agent, store, proposal, &progress).await;
    state.tell();
    carried
}

/// [`Agent::apply_transition`], with a gate's model load shown and skippable.
pub(super) struct GateProgress {
    plan_mode_before: bool,
}

impl ApplyTransition for GateProgress {
    fn apply<'a>(
        &'a self,
        agent: &'a mut Agent<Endpoint>,
        transition: &'a RouteTransition,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + 'a>> {
        let plan_mode_before = self.plan_mode_before;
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
                None => bail!("{}", cancelled_gate_message(transition, plan_mode_before)),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(input: &str) -> Result<PlanCommand> {
        parse_plan_command(&split_args(input)?)
    }

    #[test]
    fn plan_command_parser_handles_subcommands_flags_and_errors() {
        assert_eq!(parse("").unwrap(), PlanCommand::Toggle);
        assert_eq!(parse("ON").unwrap(), PlanCommand::On);
        assert_eq!(parse("Off").unwrap(), PlanCommand::Off);
        assert_eq!(parse("STATUS").unwrap(), PlanCommand::Status);
        assert_eq!(parse("execute").unwrap(), PlanCommand::Execute(None));
        assert_eq!(
            parse("EXECUTE --auto --max-cycles 2 run tests").unwrap(),
            PlanCommand::Execute(Some(AutoExecuteArgs {
                max_cycles: Some(2),
                instructions: "run tests".into(),
            }))
        );
        assert_eq!(
            parse("execute --auto --max-cycles=3").unwrap(),
            PlanCommand::Execute(Some(AutoExecuteArgs {
                max_cycles: Some(3),
                instructions: String::new(),
            }))
        );
        assert!(parse("on extra").is_err());
        assert!(parse("off extra").is_err());
        assert!(parse("status extra").is_err());
        assert!(parse("execute run tests").is_err());
        assert!(parse("execute --auto --unknown").is_err());
        assert!(parse("execute --auto --max-cycles 0").is_err());
        assert!(parse("execute --auto --max-cycles").is_err());
        assert!(parse("bogus").is_err());
    }
}
