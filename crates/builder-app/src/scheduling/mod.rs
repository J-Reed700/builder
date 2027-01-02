//! Local automation execution. The journal owns scheduling state, a process
//! lifetime lock owns dispatch, and the ordinary agent owns tool semantics.
use crate::{
    agent::{Agent, ApprovalMode, Repositories, pending},
    memory::MemoryRuntime,
};
use anyhow::{Context, Result, ensure};
use builder_config::{
    Config, ProfileOverrides, SessionInputs, SessionProfileRepository, TypedFlags,
};
use builder_core::domain::{
    markers::SCHEDULED_PROMPT_HEADER,
    schedule::{Access, Run, RunStatus, Schedule, ScheduleRepository},
    session::{SessionApproval, SessionLocks},
};
use builder_provider::Endpoint;
use builder_tools::{Workspace, WorkspacePolicy};
use std::{path::Path, time::Duration};

pub fn now() -> i64 {
    chrono::Utc::now().timestamp()
}

/// One worker deliberately serializes scheduled work across workspaces. Scale
/// only when workspace ownership and model capacity can be enforced together.
///
/// `store` is the journal of the home `home` names, which the caller opened;
/// `safe` makes a schedule's name and a run's detail safe to print: the
/// caller's terminal sanitizer, since this layer has no terminal of its own.
pub async fn serve<S>(
    store: &mut S,
    home: &Path,
    config_home: &Path,
    once: bool,
    safe: fn(&str) -> String,
) -> Result<()>
where
    S: Repositories + ScheduleRepository + SessionLocks + SessionProfileRepository,
{
    let owner = store.scheduler_lock()?;
    let recovered = store.schedule_recover(&owner, now())?;
    eprintln!(
        "Scheduler ready · {} · {recovered} interrupted runs paused",
        home.display()
    );
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        if let Some((schedule, run)) = store.schedule_claim(&owner, now())? {
            eprintln!(
                "Running {} · {}",
                crate::short_id(&run.id),
                safe(&schedule.definition.name)
            );
            let outcome = {
                let task = execute(store, config_home, &schedule, &run);
                tokio::pin!(task);
                tokio::select! {
                    biased;
                    signal = &mut shutdown => { signal?; None },
                    result = tokio::time::timeout(Duration::from_secs(schedule.definition.timeout_seconds), &mut task) => {
                        Some(match result {
                            Ok(result) => result,
                            Err(_) => Err(anyhow::anyhow!("Run exceeded its deadline; inspect the session before retrying")),
                        })
                    }
                }
            };
            // Drop the agent future before recording interruption, so tools no
            // longer own subprocesses when the journal reports the terminal state.
            if let Some(session) = store.schedule_run(&run.id)?.session_id {
                store.interrupt_attempts(&session)?;
            }
            let (status, detail) = match &outcome {
                None => (
                    RunStatus::Interrupted,
                    "Runner stopped; inspect the saved session before retrying".to_owned(),
                ),
                Some(Err(error)) => (RunStatus::Failed, format!("{error:#}")),
                Some(Ok((status, detail))) => (*status, detail.clone()),
            };
            store.schedule_finish(&run.id, status, &detail, now())?;
            eprintln!(
                "{} · {:?} · {}",
                crate::short_id(&run.id),
                status,
                safe(&detail)
            );
            if outcome.is_none() || once {
                return Ok(());
            }
        } else if once {
            return Ok(());
        }
        tokio::select! {
            signal = &mut shutdown => { signal?; return Ok(()); },
            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
        }
    }
}
async fn execute<S>(
    store: &mut S,
    config_home: &Path,
    schedule: &Schedule,
    run: &Run,
) -> Result<(RunStatus, String)>
where
    S: Repositories + ScheduleRepository + SessionLocks + SessionProfileRepository,
{
    let definition = &schedule.definition;
    let config = Config::load(config_home)?;
    // The one read of the workspace's gated files for this run: the project
    // settings, hooks and MCP servers all come from it.
    let gate = builder_config::Gate::read(&definition.workspace, &config.trusted_workspaces)?;
    let mut overrides = ProfileOverrides::default();
    if let Some(model) = definition
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
    {
        overrides.set_model(model)?;
    }
    let (stack, _) =
        crate::bootstrap::startup::open_stack(&config, &gate, Some(&definition.profile))?;
    let resolved = stack.resolve(overrides.clone(), &ProfileOverrides::default())?;
    stack.config().check_run(stack.name(), &resolved.profile)?;
    let profile = resolved.profile;
    ensure!(
        profile.supports_chat(),
        "Scheduled profile must support chat"
    );
    let workspace = Workspace::open(
        &definition.workspace,
        &gate,
        config_home,
        WorkspacePolicy::of(stack.config()),
    )?;
    // What an unattended run ignored or could not load, kept in its history.
    let notices = workspace.notices();
    let system = crate::bootstrap::startup::system_prompt(
        &stack,
        workspace.root(),
        config_home,
        Some(
            "This is an unattended scheduled task. Follow only the saved instruction within its permissions. Do not assume a human is watching or invent additional recurring work.",
        ),
    );
    let session = store.create(
        &definition.name,
        &definition.profile,
        workspace.root(),
        &system,
    )?;
    store.schedule_attach_session(&run.id, &session)?;
    let _guard = store.lock(&session)?;
    if !overrides.is_empty() {
        crate::session::save_record(
            store,
            &session,
            &definition.profile,
            stack.base(),
            &overrides,
        )?;
    }
    let inputs = SessionInputs::shared(&overrides, TypedFlags::default());
    let small = crate::session::targets::utility_target(
        &stack,
        &config,
        &profile,
        &SessionInputs::read(&inputs),
        None,
    )?;
    let mut agent = Agent::new(
        Endpoint::new(profile.clone())?,
        profile,
        workspace,
        session,
        match definition.access {
            Access::ReadOnly => ApprovalMode::ReadOnly,
            Access::Trust => ApprovalMode::Trust,
        },
        None,
    )
    .with_memory(MemoryRuntime::from_config(&config)?);
    agent.route_utility_to(small)?;
    // The mode `builder resume` of this session starts in, saved before the
    // run so a deadline or a shutdown that drops it does not lose it; unlocked,
    // since the person resuming it is there to choose.
    let approval = SessionApproval {
        mode: agent.approval,
        locked: false,
    };
    store.save_approval(&agent.session, &approval)?;
    agent.submit(
        store,
        &format!("{SCHEDULED_PROMPT_HEADER}{}", definition.prompt),
    )?;
    let mut router = crate::session::router_for(
        &definition.profile,
        &agent.profile,
        stack.config(),
        &resolved.overrides,
        crate::session::targets::admission(&stack, &config, inputs, None),
    );
    let ran = agent
        .run_with_options(
            store,
            &mut |_| {},
            &mut |_| false,
            crate::agent::RunOptions {
                router: Some(&mut router),
                subagents: None,
            },
        )
        .await;
    // If cross-profile routing moved the agent during the run, persist the
    // updated session profile record alongside routing so `builder resume`
    // reopens on the profile where the run ended.
    let profile_saved = sync_scheduled_profile(
        store,
        &agent.session,
        &definition.profile,
        stack.config(),
        &router,
    );
    // What `builder resume` of this session picks up: where routing stood
    // (also saved as it changed) and what the model has read.
    let saved = crate::session::SavedState::default().save(
        store,
        &agent.session,
        &router,
        &agent.workspace,
        None,
    );
    ran?;
    profile_saved?;
    saved?;
    ensure!(
        !pending(&store.messages(&agent.session)?),
        "Agent stopped with unfinished work; inspect the session"
    );
    let assessment = crate::agent::completion::assess_in_detail(
        store,
        &agent.session,
        &agent.workspace,
        &agent.profile.pipeline,
    )?;
    let outcome = assessment.outcome;
    let notices = notices
        .iter()
        .cloned()
        .chain(assessment.note())
        .collect::<Vec<_>>();
    let status = match outcome {
        crate::agent::completion::Outcome::Verified => RunStatus::Succeeded,
        // Nobody reads an unattended run's note: a failed call it did not
        // rerun stops the schedule for inspection.
        crate::agent::completion::Outcome::Unverified if !assessment.requires_attention(false) => {
            RunStatus::Unverified
        }
        crate::agent::completion::Outcome::Blocked if assessment.finished_read_only() => {
            RunStatus::Unverified
        }
        crate::agent::completion::Outcome::Unverified
        | crate::agent::completion::Outcome::Failed => RunStatus::Failed,
        _ => RunStatus::Blocked,
    };
    Ok((
        status,
        format!(
            "Task outcome: {outcome:?}. Session {}{}{}",
            agent.session,
            if matches!(status, RunStatus::Succeeded | RunStatus::Unverified) {
                ""
            } else {
                ". Schedule paused; inspect the recorded evidence before resuming."
            },
            notices
                .iter()
                .map(|notice| format!(" Notice: {notice}"))
                .collect::<String>()
        ),
    ))
}
fn sync_scheduled_profile(
    store: &mut dyn SessionProfileRepository,
    session: &str,
    starting_profile: &str,
    config: &Config,
    router: &crate::agent::MacroPhaseRouter,
) -> Result<()> {
    let active = router.active_profile_name();
    if active == starting_profile {
        return Ok(());
    }
    if let Some(base) = config.profiles.get(active) {
        crate::session::save_record(store, session, active, base, &ProfileOverrides::default())?;
    }
    Ok(())
}

async fn shutdown_signal() -> Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result.context("Could not listen for Ctrl-C"),
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c()
        .await
        .context("Could not listen for Ctrl-C")
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Profile, RoleRouting, RoleTarget};
    use builder_core::domain::session::SessionRepository;
    use builder_store::Store;

    #[test]
    fn sync_scheduled_profile_persists_moved_profile_record() {
        let home = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("sched", "local", ws.path(), "system").unwrap();

        let local = Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "local-m".into(),
            routing: RoleRouting {
                reviewer: Some(RoleTarget::parse("cloud/cloud-m").unwrap()),
                ..Default::default()
            },
            ..Profile::default()
        };
        let cloud = Profile {
            base_url: "https://cloud.example/v1".into(),
            model: "cloud-m".into(),
            ..Profile::default()
        };
        let mut config = Config::default();
        config.profiles.insert("local".into(), local.clone());
        config.profiles.insert("cloud".into(), cloud.clone());

        let stack = builder_config::Stack::open(&config, &[], Some("local")).unwrap();
        let inputs = SessionInputs::shared(&ProfileOverrides::default(), TypedFlags::default());
        let mut router = crate::session::router_for(
            "local",
            &local,
            &config,
            &ProfileOverrides::default(),
            crate::session::targets::admission(&stack, &config, inputs, None),
        );
        let proposal = router.propose_escalation(None).unwrap();
        router.commit(proposal).unwrap();
        assert_eq!(router.active_profile_name(), "cloud");

        sync_scheduled_profile(&mut store, &session, "local", &config, &router).unwrap();
        let loaded = store.session(&session).unwrap();
        assert_eq!(loaded.profile, "cloud");
        assert_eq!(
            store.session_endpoint(&session).unwrap(),
            cloud.endpoint_key()
        );
    }

    #[test]
    fn short_id_is_panic_safe_for_short_and_multibyte_ids() {
        assert_eq!(crate::short_id("1234567890"), "12345678");
        assert_eq!(crate::short_id("abc"), "abc");
        assert_eq!(crate::short_id(""), "");
        assert_eq!(crate::short_id("ééééééééé"), "éééééééé");
    }
}
