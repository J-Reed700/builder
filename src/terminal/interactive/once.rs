//! `builder run`: one message (or an NDJSON stream of messages) driven to its
//! end without the interactive terminal, as a session like any other. Supports
//! `text`, `json`, and `stream-json` output formats, `text` and `stream-json`
//! input formats, `--json-schema` validation, and `--max-budget-usd` capping.

use super::{
    Attach, SessionOptions,
    driver::drive_session,
    sdk::{
        NdjsonEmitter, RunSdkOptions, estimate_usage_cost_usd, load_json_schema,
        parse_stream_json_prompts, schema_prompt_instruction, total_session_cost_usd,
        usage_summary_json, validate_json_output,
    },
};
use crate::cli::{InputFormat, OutputFormat};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{Agent, AgentEvent, Approval, RunOptions, permissions::PolicyDecision},
    session,
};
use builder_core::domain::{
    session::{JournalRepository, TurnRepository},
    subagent::SubagentRepository,
    usage::UsageRepository,
};
use builder_provider::{Endpoint, Event};
use builder_store::Store;
use std::time::Instant;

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
    let result = run_once_inner(agent, store, prompt, images, options, &sdk, started).await;
    if let Err(ref error) = result {
        match sdk.output_format {
            OutputFormat::StreamJson => {
                NdjsonEmitter::stdout().emit_error(&format!("{error:#}"));
            }
            OutputFormat::Json => {
                let usage = store.session_usage(&agent.session).unwrap_or_default();
                let payload = serde_json::json!({
                    "type": "result",
                    "session_id": agent.session,
                    "model": agent.profile.model,
                    "text": "",
                    "error": format!("{error:#}"),
                    "usage": usage_summary_json(&usage),
                    "cost_usd": total_session_cost_usd(&usage),
                    "duration_ms": started.elapsed().as_millis() as u64,
                    "is_error": true,
                });
                println!("{}", serde_json::to_string(&payload).unwrap_or_default());
            }
            OutputFormat::Text => {}
        }
    }
    result
}

async fn run_once_inner(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    prompt: &str,
    images: &[String],
    options: SessionOptions,
    sdk: &RunSdkOptions,
    started: Instant,
) -> Result<()> {
    if let Some(budget) = sdk.max_budget_usd {
        ensure!(
            budget.is_finite() && budget > 0.0,
            "--max-budget-usd must be a finite positive number"
        );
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

    let mut run: Result<()> = Ok(());
    for (idx, item) in prompts.iter().enumerate() {
        if let Some(budget) = sdk.max_budget_usd {
            let spent = total_session_cost_usd(&store.session_usage(&agent.session)?);
            if spent >= budget {
                run = Err(anyhow::anyhow!(
                    "Budget limit reached (${spent:.4} >= ${budget:.4})"
                ));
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
        let sent = super::submit_prepared_with_context(agent, store, prepared, turn_ctx.as_deref());
        state.person_sent(&sent);
        if let Err(error) = sent {
            run = Err(error);
            break;
        }

        run = match sdk.output_format {
            OutputFormat::Text if sdk.max_budget_usd.is_none() => {
                drive_session(agent, store, false, true, &mut state, None).await
            }
            _ => {
                drive_headless_turn(
                    agent,
                    store,
                    &mut state,
                    emitter.as_mut(),
                    sdk.max_budget_usd,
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
    run?;
    saved?;

    let final_text = store
        .messages(&agent.session)?
        .last()
        .and_then(|m| m.content.clone())
        .unwrap_or_default();

    if let Some(schema) = &schema {
        validate_json_output(&final_text, schema)?;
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
                "cost_usd": total_session_cost_usd(&usage),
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
    mut emitter: Option<&mut NdjsonEmitter>,
    max_budget_usd: Option<f64>,
) -> Result<()> {
    let switches_before = state.router.profile_switches();
    let baseline_cost = total_session_cost_usd(&store.session_usage(&agent.session)?);
    let active_model = agent.profile.model.clone();
    let approval_mode = agent.approval;
    let mut cumulative_cost = baseline_cost;
    let mut budget_exceeded: Option<f64> = None;
    let mut budget_cancelled = false;

    let (budget_tx, mut budget_rx) = tokio::sync::watch::channel(false);
    let permissions = std::cell::RefCell::new(&mut state.permissions);

    let run_result = {
        let mut emit = |event: AgentEvent| {
            permissions.borrow_mut().end_grants_on(&event);
            if let AgentEvent::Model(Event::Usage(ref u)) = event {
                let delta = estimate_usage_cost_usd(
                    &active_model,
                    u.effective_prompt_tokens().unwrap_or(0),
                    u.cached_tokens.unwrap_or(0),
                    u.completion_tokens.unwrap_or(0),
                );
                cumulative_cost += delta;
                if let Some(cap) = max_budget_usd
                    && cumulative_cost > cap
                {
                    budget_exceeded = Some(cumulative_cost);
                    let _ = budget_tx.send(true);
                }
            }
            if let Some(em) = emitter.as_deref_mut() {
                em.emit_agent_event(&active_model, &event);
            }
        };
        let mut approve = |approval: &Approval<'_>| {
            approval.ask_reason.is_none()
                && permissions
                    .borrow()
                    .evaluate(approval_mode, approval.action)
                    == PolicyDecision::Allow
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
            res = &mut task => res,
            () = budget_hit => {
                budget_cancelled = true;
                Err(anyhow::anyhow!("Budget limit exceeded"))
            }
        }
    };

    if budget_cancelled {
        let _ = store.interrupt_turn(&agent.session, None);
    }
    state.sync_after_run(agent, store, switches_before).await;

    if let (Some(spent), Some(cap)) = (budget_exceeded, max_budget_usd) {
        anyhow::bail!(
            "Budget limit exceeded: estimated spend ${spent:.4} > --max-budget-usd ${cap:.4}"
        );
    }
    if let Some(cap) = max_budget_usd {
        let actual = total_session_cost_usd(&store.session_usage(&agent.session)?);
        if actual > cap {
            anyhow::bail!(
                "Budget limit exceeded: estimated spend ${actual:.4} > --max-budget-usd ${cap:.4}"
            );
        }
    }
    run_result
}

fn combine_turn_context(a: Option<&str>, b: Option<&str>) -> Option<String> {
    match (a, b) {
        (Some(x), Some(y)) => Some(format!("{x}\n\n{y}")),
        (Some(x), None) => Some(x.to_owned()),
        (None, Some(y)) => Some(y.to_owned()),
        (None, None) => None,
    }
}
