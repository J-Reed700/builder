//! The session service: the use cases of a session that both frontends, the
//! terminal and the remote host, carry out the same way. Moving between
//! profiles, editing the session's overrides, routing, approval, and clearing
//! the conversation all go through here, so the rule for each is written once.
//!
//! Nothing here prints or answers a request. A use case returns its outcome,
//! an error, or [`Notice`]s for what it has to say along the way, and each
//! frontend shows them its own way: the terminal parses, prints and prompts,
//! the remote keeps its HTTP shapes and status codes.
//!
//! A terminal session lives as long as the process ([`Session`]). A remote
//! chat lives in the store: the host loads a [`Session`] for it on every
//! request ([`Session::load_routing`]), carries out the use case on it the
//! terminal's way, and the session writes back what changed.

mod approval;
mod fork;
mod overrides;
mod route;
mod state;
mod switch;
pub mod targets;

pub use approval::{AboveCeiling, admit_approval};
pub use fork::ForkedSession;
pub use overrides::effective_profile;
pub use route::{Escalated, NotEscalated, router_for};
pub use state::{SavedState, StartingApproval, end_stored_workflow, starting_approval};
pub use switch::{ApplyTransition, Moved, NotSwitched, Switch};

use crate::agent::{
    Agent, ApprovalMode, MacroPhaseRouter, in_journal, permissions::PermissionPolicy,
};
use anyhow::{Context, Result};
use builder_config::{
    Admission, Config, Profile, ProfileOverrides, SessionInputs, SessionProfileRepository, Stack,
    TypedFlags,
};
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::routing::RoutingRepository;
use builder_core::domain::session::{
    JournalRepository, SessionApproval, SessionStateRepository, TurnRepository,
};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

/// Something a use case has to tell the user besides its result, in the order
/// it happened.
#[derive(Debug)]
pub enum Notice {
    /// Information: the flags that stopped applying after a move, or why the
    /// router did not move.
    Note(String),
    /// A step that failed without failing the use case, such as a record that
    /// could not be written after the agent had already moved.
    Problem(anyhow::Error),
}

/// A session that lives as long as its process: the profile it runs, its
/// overrides and grants, and the moves between profiles that keep them
/// consistent with the agent and the router.
pub struct Session {
    pub profile_name: String,
    /// Where the session's data lives: memories and the store.
    pub home: PathBuf,
    pub config_home: PathBuf,
    /// The user's config, as last read from disk.
    pub config: Config,
    /// The config stack of the session's profile: the trusted project's
    /// settings over `config`. Every switch of profile opens it again on the
    /// new profile ([`Self::derive_switch`]), so the project's layer follows
    /// the profile it was worked out for.
    pub stack: Stack,
    /// This invocation's command-line flags. A switch to another profile keeps
    /// only the portable ones ([`ProfileOverrides::retain_portable`]).
    pub flags: ProfileOverrides,
    /// The flags as typed, with the endpoint they were typed for: every switch
    /// filters these, so they apply again on returning to that endpoint.
    typed: TypedFlags,
    /// The session's overrides with the project's values and the flags
    /// attached; only the session's own are ever saved.
    ///
    /// Read through [`Self::overrides`] and written through
    /// [`Self::overrides_mut`], which hands the new value to the shared
    /// `inputs` that router admission reads, so the two never differ.
    overrides: ProfileOverrides,
    pub router: MacroPhaseRouter,
    pub permissions: PermissionPolicy,
    /// The most `/approval` may allow ([`admit_approval`]): read-only for a
    /// session started `--approval read-only`, which it may not lift, and no
    /// ceiling otherwise.
    pub approval_ceiling: Option<ApprovalMode>,
    /// The profile a remote host fixes ([`Self::on_host_profile`]): routing,
    /// utility and extraction targets never leave it.
    fixed: Option<String>,
    /// Whether the agent's approval mode is the session's to save. A remote
    /// run's is the request's ([`Self::approval_per_run`]).
    keeps_approval: bool,
    /// The session's overrides and flags as router admission reads them. Kept
    /// equal to `overrides` and `typed` by every write to them.
    pub inputs: Arc<Mutex<SessionInputs>>,
    /// What the session's use cases had to say since the frontend last took
    /// it ([`Self::take_notices`]).
    notices: Vec<Notice>,
    /// What the session last saved of its routing, approval and seen files.
    saved: SavedState,
}

/// An edit of the session's overrides. Dropping it hands the result to the
/// inputs router admission reads, so a change is never visible to one and not
/// the other.
pub struct OverridesMut<'a> {
    overrides: &'a mut ProfileOverrides,
    inputs: &'a Mutex<SessionInputs>,
}

impl std::ops::Deref for OverridesMut<'_> {
    type Target = ProfileOverrides;
    fn deref(&self) -> &ProfileOverrides {
        self.overrides
    }
}

impl std::ops::DerefMut for OverridesMut<'_> {
    fn deref_mut(&mut self) -> &mut ProfileOverrides {
        self.overrides
    }
}

impl Drop for OverridesMut<'_> {
    fn drop(&mut self) {
        self.inputs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .overrides
            .clone_from(self.overrides);
    }
}

impl Session {
    /// `running` is the effective profile the session's agent starts on.
    pub fn new(
        home: PathBuf,
        config_home: PathBuf,
        config: Config,
        stack: Stack,
        typed: TypedFlags,
        overrides: ProfileOverrides,
        running: &Profile,
    ) -> Self {
        let profile_name = stack.name().to_owned();
        // What applies on the endpoint the session starts on.
        let here = stack.endpoint_id();
        let flags = typed
            .applied_on(&here, &here)
            .map_or_else(|_| typed.flags.clone(), |(flags, _)| flags);
        let inputs = SessionInputs::shared(&overrides, typed.clone());
        // The router reads its roles from the profile the session runs (the
        // stack's project and flag values applied), so a trusted project's
        // `[routing]` reaches it.
        let router = router_for(
            &profile_name,
            running,
            &config,
            &overrides,
            targets::admission(&stack, &config, inputs.clone(), None),
        );
        let permissions = PermissionPolicy::from_config(&stack.config().permissions);
        Self {
            profile_name,
            home,
            config_home,
            config,
            stack,
            flags,
            typed,
            overrides,
            router,
            permissions,
            approval_ceiling: None,
            fixed: None,
            keeps_approval: true,
            inputs,
            notices: Vec::new(),
            saved: SavedState::default(),
        }
    }

    /// A session on a remote host that fixes the profile `fixed`, if any: the
    /// router may not move it to another profile, and utility and extraction
    /// calls stay on it ([`targets::admission`]).
    #[must_use]
    pub fn on_host_profile(mut self, fixed: Option<&str>) -> Self {
        self.fixed = fixed.map(str::to_owned);
        self.router.set_admission(self.admission_on(&self.stack));
        self
    }

    /// The agent's approval mode is each run's, not the session's to keep: a
    /// remote run's comes from its request and the host's ceiling.
    #[must_use]
    pub fn approval_per_run(mut self) -> Self {
        self.keeps_approval = false;
        self
    }

    /// Router admission for the session on `stack`.
    fn admission_on(&self, stack: &Stack) -> Admission {
        targets::admission(
            stack,
            &self.config,
            self.inputs.clone(),
            self.fixed.as_deref(),
        )
    }

    /// Take up the routing a chat kept in the store was left with, for a use
    /// case carried out on it between runs (a switch, an escalation). A run
    /// reads it with the rest of the session's state ([`Self::resume_state`]).
    pub fn load_routing(&mut self, store: &impl RoutingRepository, session: &str) -> Result<()> {
        if let Some(saved) = store.routing(session)? {
            self.router.restore(&saved);
        }
        Ok(())
    }

    /// What the session runs: its profile with its overrides and flags.
    pub fn running(&self) -> Profile {
        self.overrides
            .apply_to(self.stack.base())
            .unwrap_or_else(|_| self.stack.base().clone())
    }

    /// A session locked read-only ([`starting_approval`]) stays read-only:
    /// `/approval` may not lift it.
    #[must_use]
    pub fn locked_read_only(mut self, locked: bool) -> Self {
        self.approval_ceiling = locked.then_some(ApprovalMode::ReadOnly);
        self
    }

    /// Take up where the session left off: its routing and the file contents
    /// its model has seen ([`SavedState::restore`]). Call before the first
    /// turn.
    pub fn resume_state<P>(
        &mut self,
        store: &(
             impl RoutingRepository + SessionStateRepository + JournalRepository + ExecutionRepository
         ),
        agent: &Agent<P>,
    ) -> Result<()> {
        self.permissions
            .set_workspace_root(agent.workspace.root().to_path_buf());
        self.saved =
            SavedState::restore(store, &agent.session, &mut self.router, &agent.workspace)?;
        agent.load_mask_watermark(store)?;
        Ok(())
    }

    /// Save the session's routing, approval mode and seen files where they
    /// changed, so a restart resumes them.
    pub fn save_state<P>(
        &mut self,
        store: &mut (impl RoutingRepository + SessionStateRepository),
        agent: &Agent<P>,
    ) -> Result<()> {
        let approval = SessionApproval {
            mode: agent.approval,
            locked: self.approval_ceiling.is_some(),
        };
        self.saved.save(
            store,
            &agent.session,
            &self.router,
            &agent.workspace,
            self.keeps_approval.then_some(approval),
        )
    }

    /// Read the user's config again, for the profiles, aliases and favorites
    /// added since. Everything is worked out first and assigned together, so
    /// a file that cannot be read, or that no longer fits the session's
    /// profile (it was removed, or a project alias now points nowhere), is an
    /// error and leaves the config, the stack and the router as they were.
    ///
    /// The session's own base profile is kept (it is what `/set save` checks
    /// the file against, and `/profile` reloads it); the stack and router follow
    /// the reloaded file. `[permissions]` does not: the workspace enforces the
    /// deny and ask rules it was opened with, and new allow rules without the
    /// new exceptions to them would run what the file says to ask about. Both
    /// halves apply from the next start.
    pub fn reload_config(&mut self) -> Result<()> {
        let latest = Config::load(&self.config_home)?;
        let stack = self
            .stack
            .moved_to(&latest, &self.profile_name)
            .map(|stack| stack.with_base(self.stack.base().clone()))
            .with_context(|| {
                format!(
                    "The reloaded config no longer fits profile '{}'; the session keeps the config it had",
                    self.profile_name
                )
            })?;
        let admission =
            targets::admission(&stack, &latest, self.inputs.clone(), self.fixed.as_deref());
        self.router.refresh_profiles(latest.profiles.clone());
        self.router.set_admission(admission);
        self.config = latest;
        self.stack = stack;
        Ok(())
    }

    /// The profile utility calls run on when the session runs `profile`
    /// ([`targets::utility_target`]).
    pub fn utility_for(&self, profile: &Profile) -> Result<Option<Profile>> {
        targets::utility_target(
            &self.stack,
            &self.config,
            profile,
            &SessionInputs::read(&self.inputs),
            self.fixed.as_deref(),
        )
    }

    /// The profile `memory.extraction_profile` names, derived like a role
    /// target ([`targets::extraction_target`]).
    pub fn extraction_target(&self) -> Result<Option<Profile>> {
        targets::extraction_target(
            &self.stack,
            &self.config,
            &SessionInputs::read(&self.inputs),
            self.fixed.as_deref(),
        )
    }

    /// Tell the router about a command that may have changed the model. Only
    /// a change of model is a choice of model, which then stands until the
    /// phase changes; any other setting leaves the phase's role to apply.
    pub fn note_model_choice(&mut self, before: &str, now: &str) {
        if before != now {
            self.router.sync_external_model(now.to_owned());
        }
    }

    /// A message from the person, as saving it went: once it is in the
    /// journal ([`in_journal`]), the automated workflow a paused turn was in
    /// ends. Plan mode and a review stand.
    pub fn person_sent(&mut self, sent: &Result<()>) {
        if in_journal(sent) {
            self.router.end_workflow();
        }
    }

    /// `/clear`: the turn left pending, if any, is closed, the conversation is
    /// archived and a fresh one starts on the same session
    /// ([`TurnRepository::clear`]). The session keeps its profile, its
    /// overrides and `/plan`, which outlive the conversation, so the routing
    /// is saved again at once; its approvals, and the routing's phase and
    /// workflow, end with the conversation. A frontend that keeps an agent
    /// between runs makes it forget the files the model had seen.
    pub fn clear(
        &mut self,
        store: &mut (impl TurnRepository + RoutingRepository),
        session: &str,
    ) -> Result<Cleared> {
        let uncertain = store.close_pending_turn(session)?;
        let archived = store.clear(session)?;
        self.router.reset_for_new_conversation();
        self.permissions.clear_session_grants();
        self.saved.cleared();
        self.saved.save_routing(store, session, &self.router)?;
        Ok(Cleared {
            archived,
            uncertain,
        })
    }

    /// What the session's use cases had to say since this was last asked, in
    /// order, for the frontend to show.
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    /// The session's overrides.
    pub fn overrides(&self) -> &ProfileOverrides {
        &self.overrides
    }

    /// The session's overrides, to change; what admission reads is updated
    /// when the edit ends.
    pub fn overrides_mut(&mut self) -> OverridesMut<'_> {
        OverridesMut {
            overrides: &mut self.overrides,
            inputs: &self.inputs,
        }
    }

    /// Write the session's profile, with the server it points at and the
    /// session's own overrides, as one record.
    pub fn save_record(
        &self,
        store: &mut dyn SessionProfileRepository,
        session: &str,
    ) -> Result<()> {
        save_record(
            store,
            session,
            &self.profile_name,
            self.stack.base(),
            &self.overrides,
        )
    }
}

/// What [`Session::clear`] left behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cleared {
    /// The messages archived.
    pub archived: usize,
    /// Tools of the turn it closed whose outcome no one can be sure of.
    pub uncertain: usize,
}

/// Write a session's record: its profile, the server that profile points at
/// (`base`'s) and its own overrides, together, so an override is never stored
/// against a profile the session has left.
pub fn save_record(
    store: &mut dyn SessionProfileRepository,
    session: &str,
    profile_name: &str,
    base: &Profile,
    overrides: &ProfileOverrides,
) -> Result<()> {
    store.save_session_profile(session, profile_name, &base.endpoint_key(), overrides)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A session on profile `local` of `config`, with no project layer and no
    /// flags, its agent running `overrides` over the profile.
    fn session_on(config: Config, overrides: ProfileOverrides) -> Session {
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let running = overrides.apply_to(stack.base()).unwrap();
        let typed = TypedFlags::for_stack(ProfileOverrides::default(), &stack);
        Session::new(
            PathBuf::new(),
            PathBuf::new(),
            config,
            stack,
            typed,
            overrides,
            &running,
        )
    }

    #[test]
    fn the_router_reads_its_roles_from_the_profile_the_stack_resolved() {
        // What a trusted project's `[routing]` becomes in the resolved stack.
        let mut overrides = ProfileOverrides::default();
        overrides
            .parse_and_apply("routing.reviewer=project-reviewer")
            .unwrap();
        let mut config = Config::default();
        config.profiles.insert("local".into(), Profile::default());
        let session = session_on(config, overrides);
        assert_eq!(
            session
                .router
                .routing()
                .reviewer
                .as_ref()
                .and_then(|t| t.model.as_deref()),
            Some("project-reviewer")
        );
    }

    #[test]
    fn a_change_to_the_overrides_reaches_what_admission_reads_without_a_publish_step() {
        let mut session = session_on(Config::default(), ProfileOverrides::default());
        session.overrides_mut().set_model("edited-model").unwrap();
        let shared = session.inputs.lock().unwrap();
        assert_eq!(shared.overrides, *session.overrides());
        assert!(shared.overrides.get("model").is_some());
    }

    #[test]
    fn a_cleared_conversation_keeps_plan_mode_and_ends_approvals_and_the_workflow() {
        use builder_core::domain::session::SessionRepository;
        let home = tempfile::tempdir().unwrap();
        let mut store = builder_store::Store::open(home.path()).unwrap();
        let id = store
            .create("hello", "local", home.path(), "system")
            .unwrap();
        for (role, text) in [
            (builder_core::domain::protocol::Role::User, "hello"),
            (builder_core::domain::protocol::Role::Assistant, "hi"),
        ] {
            store
                .append(
                    &id,
                    &builder_core::domain::protocol::Message::text(role, text),
                )
                .unwrap();
        }
        let mut session = session_on(Config::default(), ProfileOverrides::default());
        let proposal = session.router.propose_plan_mode(true).unwrap();
        session.router.commit(proposal).unwrap();
        session
            .router
            .start_workflow(crate::agent::AutomatedPlanWorkflow::new(1, false));
        session.permissions.authorize_with(
            ApprovalMode::Ask,
            &builder_tools::Action::EditFile {
                path: "a.rs".into(),
                old: "a".into(),
                new: "b".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            },
            |_, _| crate::agent::permissions::ApprovalChoice::Always,
        );

        let cleared = session.clear(&mut store, &id).unwrap();

        assert_eq!(cleared.archived, 2, "the prompt and the reply");
        assert_eq!(session.permissions.session_summary(), None);
        let saved = store.routing(&id).unwrap().expect("saved at once");
        assert!(saved.plan_mode, "/plan outlives the conversation");
        assert!(saved.workflow.is_none());
    }

    #[tokio::test]
    async fn apply_pipeline_while_agent_is_elsewhere_updates_home_without_splicing_foreign_model() {
        use builder_core::domain::session::SessionRepository;
        let home = tempfile::tempdir().unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let mut store = builder_store::Store::open(home.path()).unwrap();
        let id = store
            .create("pipe", "local", ws_dir.path(), "system")
            .unwrap();

        let local = Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "local-model".into(),
            routing: builder_config::RoleRouting {
                reviewer: Some(builder_config::RoleTarget::parse("cloud/cloud-reviewer").unwrap()),
                ..Default::default()
            },
            ..Profile::default()
        };
        let cloud = Profile {
            base_url: "https://cloud.example/v1".into(),
            model: "cloud-reviewer".into(),
            ..Profile::default()
        };
        let mut config = Config::default();
        config.profiles.insert("local".into(), local.clone());
        config.profiles.insert("cloud".into(), cloud.clone());

        let mut session = session_on(config, ProfileOverrides::default());
        // Simulate routing moving the agent onto the foreign `cloud` profile.
        let proposal = session.router.propose_escalation(None).unwrap();
        session.router.commit(proposal).unwrap();
        assert_eq!(session.router.active_profile_name(), "cloud");
        assert_eq!(session.router.active_model(), "cloud-reviewer");

        let mut agent = Agent::new(
            builder_provider::Endpoint::new(cloud.clone()).unwrap(),
            cloud.clone(),
            builder_tools::Workspace::unenforced(ws_dir.path()).unwrap(),
            id,
            ApprovalMode::ReadOnly,
            None,
        );

        let mut updated = local.pipeline.clone();
        updated.planning = false;
        session
            .apply_pipeline(updated, &mut agent, &mut store)
            .await
            .unwrap();

        // The foreign agent stays untouched on `cloud/cloud-reviewer`, and the
        // session's home profile keeps `local-model` (never spliced with
        // `cloud-reviewer`).
        assert_eq!(agent.profile.base_url, cloud.base_url);
        assert_eq!(agent.profile.model, "cloud-reviewer");
        assert_eq!(session.session_model(), "local-model");
        assert!(!session.home_profile().unwrap().pipeline.planning);
    }

    #[tokio::test]
    async fn return_agent_does_not_reapply_cli_flags_over_session_overrides() {
        let ws_dir = tempfile::tempdir().unwrap();
        let local = Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "base-model".into(),
            stream: true,
            ..Profile::default()
        };
        let mut config = Config::default();
        config.profiles.insert("local".into(), local.clone());
        let stack = Stack::open(&config, &[], Some("local")).unwrap();

        // Start with CLI flag `--set stream=false`, then user overrides it back
        // with `/set stream=true` so `overrides` reflects the user's latest edit.
        let mut cli_flags = ProfileOverrides::default();
        cli_flags.parse_and_apply("stream=false").unwrap();
        let typed = TypedFlags::for_stack(cli_flags, &stack);

        let mut overrides = ProfileOverrides::default();
        overrides.parse_and_apply("stream=true").unwrap();
        let running = overrides.apply_to(stack.base()).unwrap();
        assert!(running.stream);

        let mut session = Session::new(
            PathBuf::new(),
            PathBuf::new(),
            config,
            stack,
            typed,
            overrides,
            &running,
        );
        let mut agent = Agent::new(
            builder_provider::Endpoint::new(local.clone()).unwrap(),
            local,
            builder_tools::Workspace::unenforced(ws_dir.path()).unwrap(),
            "s1".into(),
            ApprovalMode::ReadOnly,
            None,
        );

        session.return_agent(&mut agent).await;
        assert!(
            agent.profile.stream,
            "return_agent must preserve /set overrides instead of re-applying CLI flags"
        );
    }

    fn with_large_output_sibling(mut profile: Profile) -> Profile {
        profile.context_tokens = Some(32_768);
        profile.max_output_tokens = 4_096;
        profile.models.insert(
            "unused-large-sibling".into(),
            builder_config::ModelSettings {
                max_output_tokens: Some(16_384),
                ..Default::default()
            },
        );
        // Valid as stored in config.toml so Stack::open accepts it, but lowering
        // context_tokens via runtime override makes the unused sibling fail
        // whole-profile validate() while the active model stays valid.
        profile.validate().unwrap();
        profile
    }

    #[tokio::test]
    async fn session_overrides_and_routing_ignore_invalid_unused_sibling_models() {
        use builder_core::domain::session::SessionRepository;
        let home = tempfile::tempdir().unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let mut store = builder_store::Store::open(home.path()).unwrap();
        let id = store
            .create("sibling", "local", ws_dir.path(), "system")
            .unwrap();

        let local = with_large_output_sibling(Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "local-active".into(),
            routing: builder_config::RoleRouting {
                reviewer: Some(builder_config::RoleTarget::parse("local-reviewer").unwrap()),
                ..Default::default()
            },
            ..Profile::default()
        });
        let cloud = with_large_output_sibling(Profile {
            base_url: "https://cloud.example/v1".into(),
            model: "cloud-active".into(),
            ..Profile::default()
        });
        let mut config = Config::default();
        config.profiles.insert("local".into(), local.clone());
        config.profiles.insert("cloud".into(), cloud.clone());

        // 1. Applying a runtime override (`context_tokens=16384`) leaves the
        //    active model valid while the unused sibling fails whole-profile
        //    `validate()`. `apply_override_candidate` must succeed.
        let mut session = session_on(config.clone(), ProfileOverrides::default());
        let mut agent = Agent::new(
            builder_provider::Endpoint::new(local.clone()).unwrap(),
            local.clone(),
            builder_tools::Workspace::unenforced(ws_dir.path()).unwrap(),
            id.clone(),
            ApprovalMode::ReadOnly,
            None,
        );
        let mut candidate = ProfileOverrides::default();
        candidate.parse_and_apply("context_tokens=16384").unwrap();
        let effective = candidate.apply_to(&local).unwrap();
        assert!(
            effective.validate().is_err(),
            "sanity check: full validate() must reject the unused sibling at context_tokens=16384"
        );
        session
            .apply_override_candidate(candidate.clone(), &mut agent, &mut store)
            .await
            .expect("apply_override_candidate must use validate_effective()");
        assert_eq!(agent.profile.context_tokens, Some(16_384));

        // 2. Refreshing home profile while agent is routed elsewhere also
        //    succeeds when the effective profile has an invalid unused sibling.
        let mut config_elsewhere = config.clone();
        config_elsewhere
            .profiles
            .get_mut("local")
            .unwrap()
            .routing
            .reviewer = Some(builder_config::RoleTarget::parse("cloud/cloud-active").unwrap());
        let mut elsewhere = session_on(config_elsewhere, ProfileOverrides::default());
        let proposal = elsewhere.router.propose_escalation(None).unwrap();
        elsewhere.router.commit(proposal).unwrap();
        let mut foreign_agent = Agent::new(
            builder_provider::Endpoint::new(cloud.clone()).unwrap(),
            cloud,
            builder_tools::Workspace::unenforced(ws_dir.path()).unwrap(),
            id.clone(),
            ApprovalMode::ReadOnly,
            None,
        );
        elsewhere
            .refresh_agent(&mut foreign_agent, effective)
            .await
            .expect("refresh_agent while elsewhere must use validate_effective()");

        // 3. Stored escalation on same endpoint succeeds when runtime overrides
        //    make an unused sibling invalid under whole-profile `validate()`.
        let mut stored_session = session_on(config, candidate);
        let escalated = stored_session
            .escalate_stored(&mut store, &id)
            .ok()
            .expect("escalate_stored must use validate_effective()");
        assert_eq!(escalated.profile, "local");
        assert_eq!(escalated.model, "local-reviewer");
        assert!(!escalated.crossed);
    }

    /// The next run takes up the role of the plan mode chosen in between, even
    /// on a chat whose model the user chose, and drops it with the mode.
    #[test]
    fn plan_mode_saved_between_runs_is_what_the_next_run_starts_with() {
        use builder_core::domain::{routing::RoutingRepository, session::SessionRepository};
        let home = tempfile::tempdir().unwrap();
        let ws_dir = tempfile::tempdir().unwrap();
        let mut store = builder_store::Store::open(home.path()).unwrap();
        let id = store
            .create("plan", "local", ws_dir.path(), "system")
            .unwrap();
        let mut config = Config::default();
        config.profiles.insert(
            "local".into(),
            Profile {
                base_url: "http://127.0.0.1:8080/v1".into(),
                model: "coder".into(),
                routing: builder_config::RoleRouting {
                    planner: Some(builder_config::RoleTarget::parse("thinker").unwrap()),
                    ..Default::default()
                },
                ..Profile::default()
            },
        );
        let mut chosen = ProfileOverrides::default();
        chosen.parse_and_apply("model=mine").unwrap();
        let next_run = |store: &builder_store::Store| {
            let mut session = session_on(config.clone(), chosen.clone());
            let saved = store.routing(&id).unwrap().unwrap();
            session.router.restore(&saved);
            let proposal = session.router.propose_round(Default::default()).unwrap();
            let model = proposal.transition().map(|to| to.to_model.clone());
            session.router.commit(proposal).unwrap();
            assert!(!session.router.record().role_pending);
            (session, model)
        };

        let mut session = session_on(config.clone(), chosen.clone());
        assert!(
            !session
                .plan_mode_stored(&mut store, &id, true)
                .ok()
                .unwrap()
        );
        let (mut planning, model) = next_run(&store);
        assert!(planning.router.plan_mode());
        assert_eq!(model.as_deref(), Some("thinker"));

        assert!(
            !planning
                .plan_mode_stored(&mut store, &id, false)
                .ok()
                .unwrap()
        );
        let (building, _) = next_run(&store);
        assert!(!building.router.plan_mode());
        assert_eq!(building.router.active_model(), "mine");
    }

    #[test]
    fn save_review_panel_deduplicates_validates_and_clears_entries() {
        let home = tempfile::tempdir().unwrap();
        let local = Profile {
            base_url: "http://127.0.0.1:8080/v1".into(),
            model: "local-active".into(),
            ..Profile::default()
        };
        let mut config = Config {
            default_profile: "local".into(),
            ..Config::default()
        };
        config.profiles.insert("local".into(), local.clone());
        config.save(home.path()).unwrap();
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let typed = TypedFlags::for_stack(ProfileOverrides::default(), &stack);
        let mut session = Session::new(
            home.path().to_path_buf(),
            home.path().to_path_buf(),
            config,
            stack,
            typed,
            ProfileOverrides::default(),
            &local,
        );

        session
            .save_review_panel(vec![
                "local/muse-glimmer".into(),
                "local/nemotron".into(),
                "local/MUSE-GLIMMER".into(),
            ])
            .unwrap();
        let saved = Config::load(home.path()).unwrap().review_panel;
        assert_eq!(saved, ["local/muse-glimmer", "local/nemotron"]);
        assert_eq!(session.config.review_panel, saved);

        // Reject malformed, wrong-case profile, and unknown-profile entries
        // without altering config.
        assert!(
            session
                .save_review_panel(vec!["bare-model".into()])
                .is_err()
        );
        assert!(
            session
                .save_review_panel(vec!["LOCAL/muse-glimmer".into()])
                .is_err()
        );
        assert!(
            session
                .save_review_panel(vec!["ghost/model".into()])
                .is_err()
        );
        assert_eq!(Config::load(home.path()).unwrap().review_panel, saved);

        // Clearing writes an empty list.
        session.save_review_panel(Vec::new()).unwrap();
        assert!(Config::load(home.path()).unwrap().review_panel.is_empty());
        assert!(session.config.review_panel.is_empty());
    }
}
