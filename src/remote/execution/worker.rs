use super::{
    approvals::prompt_browser,
    events::{event_update, push_notice},
    http::{RunAction, RunRequest},
    policy::{ForgetUngranted, settle_grants},
    prepare::{RunInput, open_agent},
};
use crate::remote::{FinishRun, Phase, Run, Shared, files::Attachments, locked};
use anyhow::{Context, Result};
use builder_app::agent::{
    Agent, AgentEvent, ApprovalMode, AutomatedPlanWorkflow, RunOptions,
    permissions::{ApprovalChoice, PolicyDecision, shell_grant},
};
use builder_core::domain::{
    execution::ExecutionRepository, session::JournalRepository, subagent::SubagentRepository,
};
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::{Action, Workspace, security::redact::redact_secrets};
use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::Duration,
};
use tokio::sync::{oneshot, watch};

/// Stack size for the remote execution worker thread and its Tokio worker
/// threads (8 MiB, matching the standard Linux/macOS main-thread stack).
/// Windows defaults to a smaller stack that deep debug agent futures overflow
/// with `STATUS_STACK_OVERFLOW`.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// Drive `input` on a thread and runtime of its own, holding the host's
/// `permit` until it ends; `started` says whether the message was accepted.
pub(super) fn spawn_worker(
    shared: Arc<Shared>,
    run: Arc<Run>,
    input: RunInput,
    cancel: watch::Receiver<bool>,
    started: oneshot::Sender<std::result::Result<(), String>>,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("buildog-remote".into())
        .stack_size(WORKER_STACK_BYTES)
        .spawn(move || {
            let finish = FinishRun(run.clone());
            let _permit = permit;
            let wake = Arc::clone(&shared.subagent_wake);
            let publish_shared = Arc::clone(&shared);
            let result =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| -> Result<()> {
                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(2)
                        .thread_stack_size(WORKER_STACK_BYTES)
                        .enable_all()
                        .build()?;
                    let result =
                        runtime.block_on(drive(shared, run.clone(), input, cancel, started));
                    // Local inference may finish on a blocking worker after its
                    // caller is cancelled. It must not retain the session lock
                    // or delay the next foreground run while the runtime drops.
                    runtime.shutdown_background();
                    result
                }));
            // `drive` owned the journal and the session lock and has released
            // both by now, so the run is done before a failure is published.
            drop(finish);
            if let Err(error) = result.unwrap_or_else(|_| {
                Err(anyhow::anyhow!(
                    "Host worker stopped unexpectedly; inspect the saved session before retrying"
                ))
            }) {
                {
                    let mut state = locked(&run.snapshot);
                    state.phase = Phase::Failed;
                    state.error = Some(
                        publish_shared
                            .paths
                            .scrub(&redact_secrets(&format!("{error:#}"))),
                    );
                    state.approval = None;
                    state.reply = None;
                    state.preview.clear();
                    state.preview_limited = false;
                    state.thinking.clear();
                }
                publish_shared.publish_run_state_for(&run);
            }
            wake.notify_one();
        })
        .map(drop)
}

pub(crate) async fn cancelled(receiver: &mut watch::Receiver<bool>) {
    loop {
        if *receiver.borrow() {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

/// Run `input` to its end. A run that fails keeps the chat's grants, but a
/// chat that has none keeps no policy entry for it either.
pub(super) async fn drive(
    shared: Arc<Shared>,
    run: Arc<Run>,
    input: RunInput,
    cancel: watch::Receiver<bool>,
    started: oneshot::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let session = locked(&run.snapshot).session.clone().unwrap();
    let _forget = ForgetUngranted {
        shared: &shared,
        session: &session,
    };
    drive_run(&shared, run, input, cancel, started).await
}

async fn drive_run(
    shared: &Shared,
    run: Arc<Run>,
    input: RunInput,
    mut cancel: watch::Receiver<bool>,
    started: oneshot::Sender<std::result::Result<(), String>>,
) -> Result<()> {
    let RunInput {
        mut store,
        guard,
        config,
        mut state,
        profile,
        small,
        extraction,
        request,
        workspace,
        trust_gate,
        approval,
        attachments,
    } = input;
    let session = locked(&run.snapshot).session.clone().unwrap();
    if profile.tools && profile.pipeline.todos {
        match store.todos(&session) {
            Ok(todos) => locked(&run.snapshot).todos = todos,
            Err(error) => {
                let _ = started.send(Err(format!("{error:#}")));
                return Err(error);
            }
        }
    }
    let policy = shared.policy(&session, &config.permissions);
    let opened = Workspace::open(
        &workspace,
        &trust_gate,
        &shared.options.config_home,
        builder_tools::WorkspacePolicy::of(&config),
    )
    .and_then(|workspace| {
        open_agent(
            shared, &config, workspace, profile, small, &session, approval,
        )
    });
    let (mut agent, notices) = match opened {
        Ok(opened) => opened,
        Err(error) => {
            let _ = started.send(Err(format!("{error:#}")));
            return Err(error);
        }
    };
    locked(&policy).set_workspace_root(agent.workspace.root().to_path_buf());
    {
        let mut state = locked(&run.snapshot);
        for notice in notices {
            push_notice(&mut state, notice);
        }
    }

    let outcome = drive_opened(
        OpenedRun {
            shared,
            run: &run,
            store: &mut store,
            state: &mut state,
            policy: &policy,
            request: &request,
            attachments: &attachments,
            extraction: extraction.as_ref(),
            approval,
            session: &session,
        },
        &mut agent,
        &mut cancel,
        started,
    )
    .await;

    // Always shut down MCP extensions once `open_agent` succeeded, even when
    // `begin`, `save_state`, or another step returned early with `?`.
    if let Some(extensions) = &agent.extensions {
        extensions.shutdown().await;
    }
    // Release this run's `Arc` handle to the policy before `settle_grants`
    // checks `Arc::strong_count == 1`.
    drop(policy);
    let ending = outcome?;
    // A terminal phase tells the browser the chat can be managed or continued,
    // so release the chat before publishing it: close the journal, drop the
    // session lock, then mark the run done. Publishing first left a window in
    // which `manage_chat` and `start` saw a finished phase but still found the
    // chat running; on Windows, closing the database kept that window open
    // long enough for both to reject the request.
    settle_grants(shared, &store, &session);
    drop(store);
    drop(guard);
    run.done.store(true, Ordering::Release);
    let (compact, notices) = {
        let mut state = locked(&run.snapshot);
        state.phase = ending.phase;
        state.error = ending
            .error
            .map(|msg| shared.paths.scrub(&redact_secrets(&msg)));
        let notices = (!state.notices.is_empty()).then(|| state.notices.iter().cloned().collect());
        (state.compact_state(), notices)
    };
    shared.publish_run_state(compact);
    if let Some(notices) = notices {
        shared.publish_notice(Some(&session), notices);
    }
    Ok(())
}

struct OpenedRun<'a> {
    shared: &'a Shared,
    run: &'a Arc<Run>,
    store: &'a mut Store,
    state: &'a mut builder_app::session::Session,
    policy: &'a Arc<Mutex<builder_app::agent::permissions::PermissionPolicy>>,
    request: &'a RunRequest,
    attachments: &'a Attachments,
    extraction: Option<&'a builder_config::Profile>,
    approval: ApprovalMode,
    session: &'a str,
}

async fn drive_opened(
    ctx: OpenedRun<'_>,
    agent: &mut Agent<Endpoint>,
    cancel: &mut watch::Receiver<bool>,
    started: oneshot::Sender<std::result::Result<(), String>>,
) -> Result<Ending> {
    let OpenedRun {
        shared,
        run,
        store,
        state,
        policy,
        request,
        attachments,
        extraction,
        approval,
        session,
    } = ctx;
    let begun = begin(run, state, agent, store, policy, request, attachments).await;
    let waiting = match begun {
        Ok(waiting) => waiting,
        Err(error) => {
            let _ = started.send(Err(format!("{error:#}")));
            return Err(error);
        }
    };
    // The caller receives 202 only after the submitted user message is durable.
    // One that has gone (a reloaded page, a slow start) does not stop the run:
    // only `cancel` does, below, where it ends as paused with its message saved.
    let _ = started.send(Ok(()));
    if let Some(error) = waiting {
        state.save_state(store, agent)?;
        return Err(error);
    }
    let (initial_version, run_id) = {
        let mut snap = locked(&run.snapshot);
        if matches!(request.operation, RunAction::Message { .. }) {
            snap.transcript_version += 1;
        }
        (snap.transcript_version, snap.run_id.clone())
    };
    if let Ok(messages) = store.messages(session) {
        let window = agent.effective_context().await;
        locked(&run.snapshot).context = Some(agent.context_accounting(&*store, &messages, window));
    }
    shared.publish_run_state_for(run);
    if matches!(request.operation, RunAction::Message { .. }) {
        shared.publish_transcript_dirty(Some(session), initial_version);
    }
    let mut emit = |event: AgentEvent| {
        locked(policy).end_grants_on(&event);
        let emission = event_update(run, event);
        emission.publish(shared, Some(session), run_id.as_deref());
    };
    let approval_cancel = cancel.clone();
    let switches_before = state.router.profile_switches();
    let mut approve = |asked: &builder_app::agent::Approval<'_>| {
        // Never hold `Mutex<PermissionPolicy>` across the browser approval wait:
        // evaluate briefly, prompt unlocked, then record the answer briefly.
        if asked.ask_reason.is_none() {
            match locked(policy).evaluate(approval, asked.action) {
                PolicyDecision::Allow => return true,
                PolicyDecision::Deny => return false,
                PolicyDecision::Prompt => {}
            }
        }
        let grant = match asked.action {
            Action::Shell { command, .. } | Action::ShellBg { command } => shell_grant(command),
            _ => None,
        };
        let choice = prompt_browser(
            run,
            asked.action,
            grant.as_ref(),
            &approval_cancel,
            Some(shared),
        );
        let mut choice = Some(choice);
        locked(policy).ask_with(asked.action, |_, _| {
            choice.take().unwrap_or(ApprovalChoice::No)
        })
    };
    let result = tokio::select! {
        biased;
        _ = cancelled(cancel) => None,
        result = tokio::time::timeout(Duration::from_secs(3600), async {
            if matches!(request.operation, RunAction::Compact) { agent.compact(store, &mut emit).await.map(|_| ()) }
            else {
                agent
                    .run_with_options(
                        store,
                        &mut emit,
                        &mut approve,
                        RunOptions {
                            router: Some(&mut state.router),
                            subagents: Some(Arc::clone(&shared.subagents)),
                        },
                    )
                    .await
            }
        }) => Some(result.context("Run exceeded its one-hour deadline; inspect before retrying").and_then(|r| r)),
    };
    store.interrupt_attempts(session)?;
    // A run whose routing left the chat's endpoint makes where it ended the
    // chat's profile, as in the terminal; then what changed is saved (a remote
    // run's approval mode is the request's, not the chat's to keep).
    state.sync_after_run(agent, store, switches_before).await;
    tell(run, state);
    state.save_state(store, agent)?;
    if let Ok(messages) = store.messages(session) {
        let window = agent.effective_context().await;
        locked(&run.snapshot).context = Some(agent.context_accounting(&*store, &messages, window));
    }
    let assessment =
        if matches!(result, Some(Ok(()))) && !matches!(request.operation, RunAction::Compact) {
            Some(builder_app::agent::completion::assess_in_detail(
                store,
                session,
                &agent.workspace,
                &agent.profile.pipeline,
            )?)
        } else {
            None
        };
    let ending = Ending::of(result, assessment.as_ref());
    let maintenance = ending.phase == Phase::Complete && agent.memory.is_some();
    let (had_preview, had_thinking, finished_version, notices) =
        ending.show(run, assessment.as_ref(), maintenance);
    if had_preview {
        shared.publish_delta(
            Some(session),
            run_id.as_deref(),
            "preview",
            None,
            true,
            false,
        );
    }
    if had_thinking {
        shared.publish_delta(
            Some(session),
            run_id.as_deref(),
            "thinking",
            None,
            true,
            false,
        );
    }
    shared.publish_transcript_dirty(Some(session), finished_version);
    if let Some(notices) = notices {
        shared.publish_notice(Some(session), notices);
    }
    shared.publish_run_state_for(run);
    if maintenance {
        // A completed run stays complete when its upkeep cannot start; the
        // chat says why, as the terminal's status does.
        tokio::select! {
            biased;
            _ = cancelled(cancel) => {},
            passed = idle_pass(agent, extraction, store, session) => {
                if let Err(error) = passed {
                    push_notice(
                        &mut locked(&run.snapshot),
                        format!("Memory maintenance could not start: {error:#}"),
                    );
                }
            },
        }
    }
    Ok(ending)
}

/// Bring the chat to where the request starts its run: its routing and the
/// files its model has seen restored, plan mode and the workflow as the
/// request has them, and its message saved. `Err` refuses the request;
/// `Ok(Some)` is a message saved while its turn waits for an inspection, the
/// reason the run ends at once.
///
/// A pause does not cut it short: a prompt hook may still refuse the message,
/// so it can be neither saved nor dropped before the hooks have had their say.
pub(super) async fn begin(
    run: &Run,
    state: &mut builder_app::session::Session,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    policy: &Mutex<builder_app::agent::permissions::PermissionPolicy>,
    request: &RunRequest,
    attachments: &Attachments,
) -> Result<Option<anyhow::Error>> {
    // Validate message preconditions before mutating profile, router, or grants
    // so a rejected submission never leaves side effects behind.
    let prepared_message = match &request.operation {
        RunAction::Message { prompt } => {
            anyhow::ensure!(!prompt.trim().is_empty(), "Prompt is empty");
            let images = attachments.attach_images()?;
            builder_core::domain::image::check_total(images.iter().map(|image| image.bytes))
                .map_err(anyhow::Error::msg)?;
            Some((prompt.as_str(), images))
        }
        RunAction::Retry | RunAction::Compact => None,
    };
    // The person's own message passes the prompt hooks, as in the terminal;
    // subagent reports are not one. A hook that blocks it refuses the request.
    let hook_context = match &prepared_message {
        Some((prompt, _)) if request.reports.is_empty() => {
            agent.run_user_prompt_hooks(prompt).await?
        }
        _ => None,
    };
    // The chat's routing as its last run or escalation left it, and the file
    // contents its model has seen; this run's workspace is new.
    state.resume_state(store, agent)?;
    // Plan mode is the router's, set by the person's runs: the same proposal
    // `/plan on` (or `/plan off`) makes, applied before the message is sent.
    // A run that does not say leaves it as it stands, as do a compaction and
    // a delivery of subagent reports; executing a plan ends it.
    let by_person = request.reports.is_empty() && !matches!(request.operation, RunAction::Compact);
    if by_person {
        let carried = if request.auto_execute {
            Some(state.execute_for_run(agent, store).await)
        } else if let Some(on) = request.plan_mode {
            Some(state.plan_mode_for_run(agent, store, on).await)
        } else {
            None
        };
        if let Some(carried) = carried {
            tell(run, state);
            // At once: what follows can still refuse the request, and the
            // profile has moved by then.
            if carried? {
                locked(policy).clear_session_grants();
            }
        }
    }
    // The workflow is the router's and saved with the chat's routing:
    // `auto_execute` starts one, a retry goes on with a paused one, and a new
    // message from the person ends it. Subagent reports are not one.
    if request.auto_execute {
        let workflow = AutomatedPlanWorkflow::new(
            state.router.routing().max_review_cycles,
            state.router.routing().reviewer.is_some(),
        );
        state.router.start_workflow(workflow);
    } else if matches!(request.operation, RunAction::Message { .. }) && by_person {
        state.router.end_workflow();
    }
    // The browser's context meter shows the fitted window through the
    // compaction events, so no separate notice is needed here.
    let Some((prompt, images)) = prepared_message else {
        return Ok(None);
    };
    let context: Vec<String> = hook_context
        .into_iter()
        .chain(attachments.context())
        .collect();
    let context = (!context.is_empty()).then(|| context.join("\n\n"));
    let submitted = agent.submit_with_images_and_context(store, prompt, images, context.as_deref());
    // Saved, though the turn waits for an inspection: the message is in the
    // journal, so the caller is told it was accepted, and the run ends with
    // the reason.
    if !builder_app::agent::in_journal(&submitted) {
        return Err(submitted.unwrap_err());
    }
    // Delivered with the message that carries them, under the chat's lock, so
    // no other delivery or recovery takes them again.
    if let Err(error) = store.set_subagents_delivered(&request.reports, true) {
        push_notice(
            &mut locked(&run.snapshot),
            format!(
                "Subagent reports were delivered but could not be marked so; a restart may deliver them again: {error:#}"
            ),
        );
    }
    Ok(submitted.err())
}

/// Where a finished run leaves the chat.
struct Ending {
    phase: Phase,
    error: Option<String>,
    task_outcome: Option<builder_app::agent::completion::Outcome>,
}

impl Ending {
    /// The end of a run that came to `result` (`None` when it was paused),
    /// as its completion `assessment` judged it.
    fn of(
        result: Option<Result<()>>,
        assessment: Option<&builder_app::agent::completion::Assessment>,
    ) -> Self {
        let task_outcome = assessment.map(|assessment| assessment.outcome);
        let (phase, error) = match (result, task_outcome) {
            (None, _) => (Phase::Paused, None),
            (Some(Ok(())), Some(outcome)) if outcome.requires_attention() => (
                Phase::Failed,
                Some(format!(
                    "Task outcome: {outcome:?}. Inspect the saved evidence before retrying."
                )),
            ),
            (Some(Ok(())), _) => (Phase::Complete, None),
            (Some(Err(error)), _) => (Phase::Failed, Some(format!("{error:#}"))),
        };
        Self {
            phase,
            error,
            task_outcome,
        }
    }

    /// Show the run's outcome and clear what only a live run shows; the phase
    /// is published once the chat is released, or now as maintaining when
    /// idle `maintenance` follows.
    fn show(
        &self,
        run: &Run,
        assessment: Option<&builder_app::agent::completion::Assessment>,
        maintenance: bool,
    ) -> (bool, bool, u64, Option<Vec<String>>) {
        let mut state = locked(&run.snapshot);
        state.task_outcome = self.task_outcome;
        let mut added_notice = false;
        if let Some(note) = assessment.and_then(|assessment| assessment.note()) {
            push_notice(&mut state, note);
            added_notice = true;
        }
        state.approval = None;
        state.reply = None;
        state.compacting = false;
        // A preview is never represented as a committed answer.
        let had_preview = !state.preview.is_empty() || state.preview_limited;
        let had_thinking = !state.thinking.is_empty();
        state.preview.clear();
        state.preview_limited = false;
        state.thinking.clear();
        state.transcript_version += 1;
        if maintenance {
            state.phase = Phase::Maintaining;
        }
        let notices = added_notice.then(|| state.notices.iter().cloned().collect());
        (had_preview, had_thinking, state.transcript_version, notices)
    }
}

/// One idle memory pass after a completed run, within a deadline.
async fn idle_pass(
    agent: &Agent<Endpoint>,
    extraction: Option<&builder_config::Profile>,
    store: &mut Store,
    session: &str,
) -> Result<()> {
    let Some(memory) = &agent.memory else {
        return Ok(());
    };
    let idle = builder_app::memory::IdleExtraction::new(
        extraction,
        &agent.profile,
        agent.utility_profile(),
    )?;
    let _ = tokio::time::timeout(
        Duration::from_secs(105),
        memory.idle_pass(&idle, store, session, &agent.workspace),
    )
    .await;
    Ok(())
}

/// Show what the session's use cases had to say as the run's notices.
fn tell(run: &Run, state: &mut builder_app::session::Session) {
    let notices = state.take_notices();
    if notices.is_empty() {
        return;
    }
    let mut snapshot = locked(&run.snapshot);
    for notice in notices {
        push_notice(
            &mut snapshot,
            match notice {
                builder_app::session::Notice::Note(note) => note,
                builder_app::session::Notice::Problem(error) => format!("{error:#}"),
            },
        );
    }
}
