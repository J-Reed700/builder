//! `builder run`: one message (or an NDJSON stream of messages) driven to its
//! end without the interactive terminal, as a session like any other. Supports
//! `text`, `json`, and `stream-json` output formats, `text` and `stream-json`
//! input formats, `--json-schema` validation, and `--max-budget-usd` capping.

use super::{
    Attach, SessionOptions,
    driver::{drive_session, ensure_complete},
    sdk::{
        Costs, Failure, NdjsonEmitter, Reported, RunSdkOptions, load_json_schema,
        parse_stream_json_prompts, schema_prompt_instruction, unpriced, usage_summary_json,
        validate_json_output,
    },
};
use crate::cli::{InputFormat, OutputFormat};
use anyhow::{Result, ensure};
use builder::presentation::authorize_approval;
use builder::terminal::{FrontendMode, ui};
use builder_app::{
    agent::{Agent, AgentEvent, Approval, RunOptions},
    session,
};
use builder_core::domain::{
    execution::ExecutionRepository,
    protocol::Role,
    session::{JournalRepository, TurnRepository},
    subagent::SubagentRepository,
    usage::UsageRepository,
};
use builder_provider::{Endpoint, Event};
use builder_store::Store;
use std::{pin::Pin, time::Instant};

/// Send `prompt`, with the pictures `images` names, drive the run to its end,
/// and print the output in the requested [`OutputFormat`].
pub(crate) async fn run_once(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    prompt: &str,
    images: &[String],
    options: SessionOptions,
    sdk: RunSdkOptions,
) -> Result<()> {
    let started = Instant::now();
    let mut said = String::new();
    let mut costs = Costs::new(&agent.profile, &options.config);
    let result = run_once_inner(
        agent, store, prompt, images, options, &sdk, started, &mut said, &mut costs,
    )
    .await;
    let Err(error) = result else { return Ok(()) };
    let usage = store.session_usage(&agent.session).unwrap_or_default();
    Failure {
        error: &error,
        session: Some((&agent.session, &agent.profile.model, &usage, &costs)),
        text: &said,
        duration_ms: started.elapsed().as_millis() as u64,
    }
    .print(sdk.output_format);
    Err(match sdk.output_format {
        OutputFormat::Text => error,
        OutputFormat::Json | OutputFormat::StreamJson => Reported(error).into(),
    })
}

/// `said` becomes the final answer as soon as there is one, for a failure
/// that comes after it.
#[allow(clippy::too_many_arguments)]
async fn run_once_inner(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    prompt: &str,
    images: &[String],
    options: SessionOptions,
    sdk: &RunSdkOptions,
    started: Instant,
    said: &mut String,
    costs: &mut Costs,
) -> Result<()> {
    if let Some(budget) = sdk.max_budget_usd {
        ensure!(
            budget.is_finite() && budget > 0.0,
            "--max-budget-usd must be a finite positive number"
        );
        // Before anything is spent: a budget on a model whose price is not
        // known would never stop the run.
        let model = &agent.profile.model;
        ensure!(costs.of(model, 0, 0, 0).is_some(), unpriced(model));
    }
    let schema = sdk
        .json_schema
        .as_deref()
        .map(load_json_schema)
        .transpose()?;

    let prompts = match sdk.input_format {
        InputFormat::Text => vec![prompt.to_owned()],
        InputFormat::StreamJson => parse_stream_json_prompts(prompt)?,
    };

    let mut state = session::Session::new(
        options.home,
        options.config_home,
        options.config,
        options.stack,
        options.typed,
        options.overrides,
        &agent.profile,
    )
    .locked_read_only(options.approval_locked);

    state.resume_state(store, agent)?;
    store.interrupt_subagents(&agent.session, &[])?;

    let _ = agent.run_session_start_hooks().await;

    let mut emitter = (sdk.output_format == OutputFormat::StreamJson).then(NdjsonEmitter::stdout);
    if let Some(em) = emitter.as_mut() {
        em.emit_init(
            &agent.session,
            &agent.profile.model,
            &state.profile_name,
            &agent.workspace.root().display().to_string(),
        );
    }

    // One listener for all the turns, so a Ctrl+C between two is not lost.
    let interrupt = tokio::signal::ctrl_c();
    tokio::pin!(interrupt);
    let mut run: Result<()> = Ok(());
    for (idx, item) in prompts.iter().enumerate() {
        if let Some(budget) = sdk.max_budget_usd {
            run = match costs.total(&store.session_usage(&agent.session)?) {
                Ok(spent) if spent < budget => Ok(()),
                Ok(spent) => Err(anyhow::anyhow!(
                    "Budget limit reached (${spent:.4} >= ${budget:.4})"
                )),
                Err(unknown) => Err(unknown),
            };
            if run.is_err() {
                break;
            }
        }

        let attach_images = if idx == 0 { images } else { &[] };
        let prepared = match super::prepare_images(agent, item, Attach::Flags(attach_images)) {
            Ok(p) => p,
            Err(error) => {
                run = Err(error);
                break;
            }
        };
        let hook_ctx = match agent.run_user_prompt_hooks(&prepared.text).await {
            Ok(ctx) => ctx,
            Err(error) => {
                run = Err(error);
                break;
            }
        };
        let turn_ctx = combine_turn_context(
            combine_turn_context(hook_ctx.as_deref(), sdk.append_system_prompt.as_deref())
                .as_deref(),
            schema.as_ref().map(schema_prompt_instruction).as_deref(),
        );
        let sent =
            super::submit_prepared_with_context(agent, store, prepared, turn_ctx.as_deref(), None);
        state.person_sent(&sent);
        if let Err(error) = sent {
            run = Err(error);
            break;
        }

        run = match sdk.output_format {
            OutputFormat::Text if sdk.max_budget_usd.is_none() => {
                drive_session(agent, store, FrontendMode::Headless, &mut state, None).await
            }
            _ => {
                drive_headless_turn(
                    agent,
                    store,
                    &mut state,
                    costs,
                    emitter.as_mut(),
                    sdk.max_budget_usd,
                    interrupt.as_mut(),
                )
                .await
            }
        };
        if run.is_err() {
            break;
        }
    }

    let _ = agent.run_session_end_hooks().await;
    let saved = state.save_state(store, agent);
    if let Some(extensions) = &agent.extensions {
        extensions.shutdown().await;
    }
    // Also for a run that failed: an answer that a failed command keeps from
    // counting as done is still the answer.
    let mut final_text = store
        .messages(&agent.session)?
        .pop()
        .filter(|last| last.role == Role::Assistant)
        .and_then(|last| last.content)
        .unwrap_or_default();
    said.clone_from(&final_text);
    run?;
    saved?;

    if let Some(schema) = &schema {
        final_text = validate_json_output(&final_text, schema)?.to_owned();
    }

    let usage = store.session_usage(&agent.session)?;
    let duration_ms = started.elapsed().as_millis() as u64;
    match sdk.output_format {
        OutputFormat::Text => {
            println!("{}", ui::safe(&final_text));
            eprintln!("Session saved: {}", ui::short_id(&agent.session));
        }
        OutputFormat::Json => {
            let payload = serde_json::json!({
                "type": "result",
                "session_id": agent.session,
                "model": agent.profile.model,
                "text": final_text,
                "usage": usage_summary_json(&usage),
                "cost_usd": costs.total(&usage).ok(),
                "duration_ms": duration_ms,
                "is_error": false,
            });
            println!("{}", serde_json::to_string(&payload)?);
        }
        OutputFormat::StreamJson => {
            if let Some(em) = emitter.as_mut() {
                em.emit_result(
                    &agent.session,
                    &agent.profile.model,
                    &final_text,
                    &usage,
                    costs,
                    duration_ms,
                );
            }
        }
    }
    Ok(())
}

async fn drive_headless_turn(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    costs: &mut Costs,
    mut emitter: Option<&mut NdjsonEmitter>,
    max_budget_usd: Option<f64>,
    mut interrupt: Pin<&mut impl Future<Output = std::io::Result<()>>>,
) -> Result<()> {
    costs.note_route(&agent.profile.model, agent.profile.is_local());
    let switches_before = state.router.profile_switches();
    let baseline_cost = match max_budget_usd {
        Some(_) => costs.total(&store.session_usage(&agent.session)?)?,
        None => 0.0,
    };
    let mut active_model = agent.profile.model.clone();
    let approval_mode = agent.approval;
    let mut cumulative_cost = baseline_cost;
    let mut budget_exceeded: Option<f64> = None;
    let mut cancelled = false;

    let (budget_tx, mut budget_rx) = tokio::sync::watch::channel(false);
    let profiles = &state.config.profiles;
    let permissions = std::cell::RefCell::new(&mut state.permissions);

    let run_result = {
        let mut emit = |event: AgentEvent| {
            permissions.borrow_mut().end_grants_on(&event);
            if let AgentEvent::PhaseRouted {
                ref profile,
                ref model,
                same_endpoint,
                ..
            } = event
            {
                active_model.clone_from(model);
                let next_local = if same_endpoint {
                    costs.local
                } else {
                    profiles
                        .get(profile)
                        .map_or(costs.local, builder_config::Profile::is_local)
                };
                costs.note_route(model, next_local);
            }
            let spent = match &event {
                AgentEvent::Model(Event::Usage(usage)) => Some((active_model.as_str(), usage)),
                // The calls that write a summary are spent like any other, on
                // the utility target's model when there is one.
                AgentEvent::AuxiliaryUsage {
                    model,
                    local,
                    usage,
                } => {
                    costs.note_model(model, *local);
                    Some((model.as_str(), usage))
                }
                _ => None,
            };
            if let Some((model, usage)) = spent {
                let eff = usage.effective();
                let cost = costs.of(
                    model,
                    eff.prompt_tokens.unwrap_or(0),
                    eff.cached_tokens.unwrap_or(0),
                    eff.completion_tokens.unwrap_or(0),
                );
                cumulative_cost += cost.unwrap_or(0.0);
                if let Some(cap) = max_budget_usd
                    && cumulative_cost > cap
                {
                    budget_exceeded = Some(cumulative_cost);
                    let _ = budget_tx.send(true);
                }
            }
            if let Some(em) = emitter.as_deref_mut() {
                em.emit_agent_event(&active_model, costs, &event);
            }
        };
        let mut approve = |approval: &Approval<'_>| {
            authorize_approval(
                &mut permissions.borrow_mut(),
                approval_mode,
                approval,
                |_, _, _| false,
            )
        };
        let task = agent.run_with_options(
            store,
            &mut emit,
            &mut approve,
            RunOptions {
                router: Some(&mut state.router),
                subagents: None,
            },
        );
        tokio::pin!(task);
        let budget_hit = async {
            if *budget_rx.borrow() {
                return;
            }
            while budget_rx.changed().await.is_ok() {
                if *budget_rx.borrow() {
                    return;
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            biased;
            signal = &mut interrupt => {
                cancelled = true;
                Err(match signal {
                    Ok(()) => anyhow::anyhow!("Interrupted; continue with: buildog resume"),
                    Err(error) => error.into(),
                })
            }
            res = &mut task => res,
            () = budget_hit => {
                cancelled = true;
                Err(anyhow::anyhow!("Budget limit exceeded"))
            }
        }
    };

    if cancelled {
        store.interrupt_attempts(&agent.session)?;
        store.interrupt_turn(&agent.session, None)?;
    }
    state.sync_after_run(agent, store, switches_before).await;

    if let (Some(spent), Some(cap)) = (budget_exceeded, max_budget_usd) {
        anyhow::bail!(
            "Budget limit exceeded: estimated spend ${spent:.4} > --max-budget-usd ${cap:.4}"
        );
    }
    if let Some(cap) = max_budget_usd {
        // The ledger, not the running total: it knows every model the turn
        // used and the calls made for a summary.
        let actual = costs.total(&store.session_usage(&agent.session)?)?;
        if actual > cap {
            anyhow::bail!(
                "Budget limit exceeded: estimated spend ${actual:.4} > --max-budget-usd ${cap:.4}"
            );
        }
    }
    run_result?;
    ensure_complete(agent, store, false)
}

fn combine_turn_context(a: Option<&str>, b: Option<&str>) -> Option<String> {
    match (a, b) {
        (Some(x), Some(y)) => Some(format!("{x}\n\n{y}")),
        (Some(x), None) => Some(x.to_owned()),
        (None, Some(y)) => Some(y.to_owned()),
        (None, None) => None,
    }
}
