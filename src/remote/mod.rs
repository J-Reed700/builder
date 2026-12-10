//! Authenticated application adapter. The existing agent owns all durable execution semantics.

mod auth;
mod catalog;
mod ceiling;
mod commands;
pub mod connection;
mod diagnostics;
mod error;
mod execution;
mod files;
mod memory;
mod schedules;
mod session;

use self::auth::{authenticate, headers, load_token};
use crate::agent::{
    ApprovalMode,
    permissions::{ApprovalChoice, PermissionPolicy},
};
use anyhow::{Context, Result, ensure};
use axum::{Router, extract::DefaultBodyLimit, http::HeaderValue, middleware, routing::get};
use builder_core::config::{
    Admission, Config, PermissionsConfig, Profile, ProfileOverrides, SessionInputs, Stack,
};
use builder_remote_protocol::WEB_CLIENT;
use serde::Serialize;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    path::{Path as FilePath, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Duration,
};
use tokio::sync::{Semaphore, watch};

pub struct RemoteOptions {
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub workspace: PathBuf,
    pub profile: Option<String>,
    /// Command-line `--model`, `--base-url`, `--set` and `--pipeline`
    /// overrides; see [`RemoteOptions::effective_profile`] for where they apply.
    pub overrides: ProfileOverrides,
    pub approval: ApprovalMode,
    pub max_rounds: Option<usize>,
    pub origin: String,
    /// The profile the host started on, which `overrides` were typed for. Set
    /// once when the host starts ([`RemoteControl::new`]); until then, and for
    /// a host built without one, it is `profile`, else the config's default.
    pub started_on: Option<String>,
}

/// Whether `fixed`, the profile a host is started on with `--profile`, is
/// another than `name`.
fn fixes_another(fixed: Option<&str>, name: &str) -> bool {
    fixed.is_some_and(|fixed| fixed != name)
}

impl RemoteOptions {
    /// Whether the host fixes the endpoint profile (`--profile`) to one other
    /// than `name`.
    pub(crate) fn fixes_another_than(&self, name: &str) -> bool {
        fixes_another(self.profile.as_deref(), name)
    }

    /// [`Stack::admission`] for a chat on `stack`, under the profile the host
    /// fixes: no role, fallback or escalation may move the chat to another
    /// profile, as no request may select one. The chat's own profile stays
    /// allowed, since it was admitted when the chat started.
    pub(crate) fn admission(
        &self,
        stack: &Stack,
        user: &Config,
        inputs: Arc<Mutex<SessionInputs>>,
    ) -> Admission {
        let fixed = self.profile.clone();
        let own = stack.name().to_owned();
        let admission = stack.admission(user.clone(), inputs);
        Admission::new(move |name, profile, same_endpoint| {
            ensure!(
                name == own || !fixes_another(fixed.as_deref(), name),
                "The host fixes the endpoint profile"
            );
            admission.check(name, profile, same_endpoint)
        })
    }

    /// Whether the host fixes the endpoint profile to one other than `name`
    /// and `name` is not the chat's own: a call there would move the chat to
    /// a profile no request may select ([`Self::admission`]).
    fn pins_away_from(&self, stack: &Stack, name: &str) -> bool {
        name != stack.name() && self.fixes_another_than(name)
    }

    /// [`Stack::utility_target`] under the profile the host fixes: a
    /// `routing.small` that names another profile is not used, as the router
    /// refuses a role that would move the chat there ([`Self::admission`]),
    /// and the chat's own profile serves its utility calls.
    pub(crate) fn utility_target(
        &self,
        stack: &Stack,
        user: &Config,
        running: &Profile,
        inputs: &SessionInputs,
    ) -> Result<Option<Profile>> {
        let elsewhere = running
            .routing
            .small
            .as_ref()
            .and_then(|target| target.profile.as_deref())
            .is_some_and(|name| self.pins_away_from(stack, name));
        if elsewhere {
            return Ok(None);
        }
        stack.utility_target(user, running, inputs)
    }

    /// [`Stack::extraction_target`] under the profile the host fixes, the way
    /// [`Self::utility_target`] is: a `memory.extraction_profile` that names
    /// another profile is not used, and extraction runs on the utility
    /// profile, as it does when the setting is unset.
    pub(crate) fn extraction_target(
        &self,
        stack: &Stack,
        user: &Config,
        inputs: &SessionInputs,
    ) -> Result<Option<Profile>> {
        let elsewhere = user
            .memory
            .extraction_profile
            .as_deref()
            .map(str::trim)
            .is_some_and(|name| self.pins_away_from(stack, name));
        if elsewhere {
            return Ok(None);
        }
        stack.extraction_target(user, inputs)
    }

    /// The command-line overrides that apply to a chat on the configured
    /// profile `name`, to resolve through the config stack as its flags.
    /// Endpoint-bound overrides ([`ProfileOverrides::is_endpoint_bound`]:
    /// `--model`, `--base-url`, and the `--set` keys that describe a model or
    /// server) apply only to the profile the host was started on: `--profile`,
    /// else the default. A chat that selects another profile keeps that
    /// profile's own endpoint. Overrides about how this host drives any model
    /// (`stream`, `tools`, compaction, timeouts, retries, `pipeline.*`) apply
    /// to every profile.
    pub(crate) fn flags_for(&self, config: &Config, name: &str) -> Result<ProfileOverrides> {
        let started_on = self
            .started_on
            .as_deref()
            .or(self.profile.as_deref())
            .unwrap_or(&config.default_profile);
        let mut flags = self.overrides.clone();
        if name != started_on {
            let _ = flags.retain_portable()?;
        }
        Ok(flags)
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    Idle,
    Running,
    AwaitingApproval,
    Maintaining,
    Complete,
    Paused,
    Failed,
}

/// What the approval card may offer beyond allowing this one action: exactly
/// what [`PermissionPolicy`] would remember, in its own words.
#[derive(Clone, Serialize)]
struct GrantOffer {
    label: String,
}

#[derive(Clone, Serialize)]
struct ApprovalRequest {
    id: String,
    tool: String,
    description: String,
    /// `None` when the policy offers no session grant for this action.
    grant: Option<GrantOffer>,
}

/// The latest response's token use and speed, as the model server reported it.
#[derive(Clone, Default, Serialize)]
struct SnapshotUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    tok_per_sec: Option<f64>,
}

#[derive(Default, Serialize)]
struct Snapshot {
    phase: Phase,
    /// Transport completion is separate from evidence-backed task completion.
    task_outcome: Option<crate::agent::completion::Outcome>,
    /// Approval mode this run was started with.
    approval_mode: Option<&'static str>,
    /// The operation currently represented by this run. The browser combines
    /// this with `compacting` to identify where a queued message belongs.
    operation: Option<&'static str>,
    /// True while this run is inside context compaction. Automatic compaction
    /// happens inside an ordinary message run, so the operation name alone is
    /// not enough for clients to identify this window.
    compacting: bool,
    run_id: Option<String>,
    session: Option<String>,
    preview: String,
    preview_limited: bool,
    /// Reasoning streamed for the response in progress, shown beside the preview.
    thinking: String,
    /// Moves whenever something other than streamed text may have changed the
    /// saved transcript. The browser refetches history only when it moves,
    /// not on every poll while a run is busy.
    transcript_version: u64,
    notices: VecDeque<String>,
    /// The session's current todo list, refreshed whenever the agent records one.
    todos: Option<builder_core::domain::todo::List>,
    approval: Option<ApprovalRequest>,
    usage: SnapshotUsage,
    error: Option<String>,
    /// What answering the pending approval with `scope: "grant"` records.
    #[serde(skip)]
    offered: Option<ApprovalChoice>,
    #[serde(skip)]
    reply: Option<mpsc::SyncSender<ApprovalChoice>>,
    #[serde(skip)]
    cancel: Option<watch::Sender<bool>>,
}

const MAX_RUNS: u32 = 4;
const MAX_RETAINED_CHATS: usize = 64;

struct Run {
    snapshot: Mutex<Snapshot>,
    done: AtomicBool,
}
struct FinishRun(Arc<Run>);
impl Drop for FinishRun {
    fn drop(&mut self) {
        self.0.done.store(true, Ordering::Release);
    }
}
#[derive(Default)]
struct Registry {
    runs: HashMap<String, Arc<Run>>,
    order: VecDeque<String>,
    requests: HashSet<String>,
}

struct Shared {
    options: RemoteOptions,
    /// The host's own paths, to keep out of what a browser is shown.
    paths: error::HostPaths,
    token: String,
    registry: Mutex<Registry>,
    /// Session approvals, one policy per chat. They are kept in memory only: a
    /// host restart forgets them. See [`Shared::policy`].
    policies: Mutex<HashMap<String, Arc<Mutex<PermissionPolicy>>>>,
    starts: Arc<Semaphore>,
    closing: AtomicBool,
    worker: Arc<Semaphore>,
    readers: Arc<Semaphore>,
    /// Memory searches in flight, which may call the embedding endpoint.
    searches: Arc<Semaphore>,
}

impl Shared {
    /// The approvals granted in `session` and the config's allow lists as
    /// they are now. A chat keeps its policy from one run to the next, so a
    /// grant lasts for the chat, while the allow lists follow the config that
    /// each run reads.
    fn policy(
        &self,
        session: &str,
        permissions: &PermissionsConfig,
    ) -> Arc<Mutex<PermissionPolicy>> {
        let policy = self
            .policies
            .lock()
            .unwrap()
            .entry(session.to_owned())
            .or_default()
            .clone();
        policy.lock().unwrap().reload_config(permissions);
        policy
    }
    /// End every grant of `session`: they were given for the profile it was
    /// on.
    fn end_grants(&self, session: &str) {
        if let Some(policy) = self.policies.lock().unwrap().get(session) {
            policy.lock().unwrap().clear_session_grants();
        }
    }
    /// Drop `session`'s policy when it holds no grant, so a chat that never
    /// asked for one leaves nothing in the map.
    fn forget_ungranted(&self, session: &str) {
        // Poisoned locks are read through: this runs while a panic unwinds.
        let mut policies = self
            .policies
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ungranted = policies.get(session).is_some_and(|policy| {
            policy
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .session_summary()
                .is_none()
        });
        if ungranted {
            policies.remove(session);
        }
    }
    /// Drop `session`'s policy, with its grants, when the chat is archived or
    /// gone, so the map follows the chats that can still run.
    fn forget_grants(&self, session: &str) {
        self.policies.lock().unwrap().remove(session);
    }
}

/// Dropping the owner cancels the host worker, including a pending approval.
pub struct RemoteControl {
    shared: Arc<Shared>,
}
impl RemoteControl {
    pub fn new(mut options: RemoteOptions) -> Result<Self> {
        options.workspace = options
            .workspace
            .canonicalize()
            .context("Workspace does not exist")?;
        ensure!(options.workspace.is_dir(), "Workspace must be a directory");
        ensure!(
            options.origin.starts_with("http://") || options.origin.starts_with("https://"),
            "Origin must start with http:// or https://"
        );
        let authority = options.origin.split_once("://").unwrap().1;
        ensure!(
            !authority.is_empty()
                && !authority.contains(['/', '?', '#', '@'])
                && !authority.chars().any(char::is_whitespace),
            "Origin must be an exact browser origin without a path or trailing slash"
        );
        HeaderValue::from_str(&options.origin).context("Invalid origin")?;
        let config = Config::load(&options.config_home)?;
        let gate =
            builder_core::config::Gate::read(&options.workspace, &config.trusted_workspaces)?;
        let (stack, _) =
            crate::agent::startup::open_stack(&config, &gate, options.profile.as_deref())?;
        // Pinned here: a later change of `default_profile` in config.toml must
        // not move the command-line overrides to another profile.
        options.started_on = Some(stack.name().to_owned());
        let resolved = stack.resolve(
            ProfileOverrides::default(),
            &options.flags_for(&config, stack.name())?,
        )?;
        stack.config().check_run(stack.name(), &resolved.profile)?;
        let token = load_token(&options.home)?;
        Ok(Self {
            shared: Arc::new(Shared {
                paths: error::HostPaths::of(&options),
                options,
                token,
                registry: Mutex::new(Registry::default()),
                policies: Mutex::new(HashMap::new()),
                starts: Arc::new(Semaphore::new(1)),
                closing: AtomicBool::new(false),
                worker: Arc::new(Semaphore::new(MAX_RUNS as usize)),
                readers: Arc::new(Semaphore::new(16)),
                searches: Arc::new(Semaphore::new(memory::MAX_SEARCHES)),
            }),
        })
    }
    pub fn workspace(&self) -> &FilePath {
        &self.shared.options.workspace
    }
    pub fn token_path(&self) -> PathBuf {
        self.shared.options.home.join("remote-token")
    }
    pub(crate) fn token(&self) -> &str {
        &self.shared.token
    }
    pub fn router(&self) -> Router {
        let api = Router::new()
            .merge(catalog::router())
            .merge(commands::router())
            .merge(execution::router())
            .merge(memory::router())
            .merge(diagnostics::router())
            .merge(files::router())
            .merge(schedules::router())
            .layer(DefaultBodyLimit::max(128 * 1024))
            .route_layer(middleware::from_fn_with_state(
                self.shared.clone(),
                authenticate,
            ))
            .layer(middleware::from_fn_with_state(
                self.shared.clone(),
                error::normalize,
            ));
        // The client's files are routes on the API router, not a second router
        // merged in: merging would replace the fallback that answers an
        // unknown API path with a JSON error.
        WEB_CLIENT
            .iter()
            .fold(Router::new().merge(api), |router, &(path, kind, body)| {
                router.route(
                    path,
                    get(move || async move { ([("content-type", kind)], body) }),
                )
            })
            .layer(middleware::from_fn(headers))
            .with_state(self.shared.clone())
    }
    pub async fn shutdown(&self) {
        self.cancel();
        // Wait for every worker's RAII cleanup, not just the last selected chat.
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            self.shared.worker.acquire_many(MAX_RUNS),
        )
        .await;
    }
    fn cancel(&self) {
        self.shared.closing.store(true, Ordering::Release);
        for run in self.shared.registry.lock().unwrap().runs.values() {
            if let Some(cancel) = &run.snapshot.lock().unwrap().cancel {
                let _ = cancel.send(true);
            }
        }
    }
}
impl Drop for RemoteControl {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::config::{Profile, ReasoningHistory, Stack};

    fn options(profile: Option<&str>, assignments: &[&str]) -> RemoteOptions {
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(
                &assignments
                    .iter()
                    .map(|a| a.to_string())
                    .collect::<Vec<_>>(),
            )
            .unwrap();
        RemoteOptions {
            home: PathBuf::new(),
            config_home: PathBuf::new(),
            workspace: PathBuf::new(),
            profile: profile.map(str::to_owned),
            overrides,
            approval: ApprovalMode::Ask,
            max_rounds: None,
            origin: "http://127.0.0.1:1".into(),
            started_on: None,
        }
    }

    fn config() -> Config {
        let mut config = Config::default();
        let mut cloud = config.profiles["local"].clone();
        cloud.base_url = "https://api.example.com/v1".into();
        cloud.model = "cloud-model".into();
        config.profiles.insert("cloud".into(), cloud);
        config
    }

    /// The profile a chat on `name` runs, through the stack.
    fn effective(host: &RemoteOptions, config: &Config, name: &str) -> Profile {
        Stack::open(config, &[], Some(name))
            .unwrap()
            .resolve(
                ProfileOverrides::default(),
                &host.flags_for(config, name).unwrap(),
            )
            .unwrap()
            .profile
    }

    #[test]
    fn a_host_started_with_a_profile_lets_no_role_reach_another() {
        let config = config();
        let set = ["routing.planner=cloud/".to_owned()];
        let edit = session::OverrideEdit {
            set: &set,
            ..Default::default()
        };
        for (profile, allowed) in [(Some("local"), false), (Some("cloud"), true), (None, true)] {
            let host = options(profile, &[]);
            let stack = Stack::open(&config, &[], Some("local")).unwrap();
            let mut overrides = ProfileOverrides::default();
            let result = session::edit_overrides(&host, &config, &stack, &mut overrides, &edit);
            assert_eq!(result.is_ok(), allowed, "{profile:?}");
            assert_eq!(overrides.is_empty(), !allowed, "{profile:?}");
            let targets = session::routing_view(&host, &config, &stack, &overrides).unwrap();
            let offered: Vec<&str> = targets["targets"]
                .as_array()
                .unwrap()
                .iter()
                .map(|target| target["profile"].as_str().unwrap())
                .collect();
            let expected: &[&str] = if profile == Some("local") {
                &["local"]
            } else {
                &["cloud", "local"]
            };
            assert_eq!(offered, expected, "{profile:?}");
        }
    }

    #[test]
    fn a_pinned_host_does_not_send_utility_calls_to_another_profile() {
        let mut config = config();
        config.profiles.get_mut("local").unwrap().routing.small =
            Some(builder_core::config::RoleTarget::parse("cloud/").unwrap());
        let utility = |host: &RemoteOptions| {
            let stack = Stack::open(&config, &[], Some("local")).unwrap();
            let running = effective(host, &config, "local");
            let inputs = SessionInputs::read(&SessionInputs::fixed(
                &ProfileOverrides::default(),
                &host.flags_for(&config, "local").unwrap(),
            ));
            host.utility_target(&stack, &config, &running, &inputs)
                .unwrap()
                .map(|profile| profile.model)
        };
        assert_eq!(utility(&options(None, &[])).as_deref(), Some("cloud-model"));
        assert_eq!(
            utility(&options(Some("cloud"), &[])).as_deref(),
            Some("cloud-model")
        );
        assert_eq!(utility(&options(Some("local"), &[])), None);
    }

    #[test]
    fn a_pinned_host_does_not_send_memory_extraction_to_another_profile() {
        let mut config = config();
        config.memory.extraction_profile = Some("cloud".into());
        let extraction = |host: &RemoteOptions| {
            let stack = Stack::open(&config, &[], Some("local")).unwrap();
            let inputs = SessionInputs::read(&SessionInputs::fixed(
                &ProfileOverrides::default(),
                &host.flags_for(&config, "local").unwrap(),
            ));
            host.extraction_target(&stack, &config, &inputs)
                .unwrap()
                .map(|profile| profile.model)
        };
        assert_eq!(
            extraction(&options(None, &[])).as_deref(),
            Some("cloud-model")
        );
        assert_eq!(
            extraction(&options(Some("cloud"), &[])).as_deref(),
            Some("cloud-model")
        );
        assert_eq!(extraction(&options(Some("local"), &[])), None);
    }

    #[test]
    fn an_unset_role_is_a_chat_setting_that_hides_the_one_in_config_toml() {
        let mut config = config();
        config.profiles.get_mut("local").unwrap().routing.planner =
            Some(builder_core::config::RoleTarget::parse("cloud/").unwrap());
        let host = options(None, &[]);
        let stack = Stack::open(&config, &[], Some("local")).unwrap();
        let planner = |overrides: &ProfileOverrides| {
            let view = session::routing_view(&host, &config, &stack, overrides).unwrap();
            view["roles"][0]["target"].clone()
        };
        let mut overrides = ProfileOverrides::default();
        assert_eq!(planner(&overrides), "cloud/");
        let set = ["routing.planner=unset".to_owned()];
        let edit = session::OverrideEdit {
            set: &set,
            ..Default::default()
        };
        session::edit_overrides(&host, &config, &stack, &mut overrides, &edit).unwrap();
        assert!(planner(&overrides).is_null());
        // Resetting the key is the other thing: it returns to config.toml.
        let unset = ["routing.planner".to_owned()];
        let edit = session::OverrideEdit {
            unset: &unset,
            ..Default::default()
        };
        session::edit_overrides(&host, &config, &stack, &mut overrides, &edit).unwrap();
        assert_eq!(planner(&overrides), "cloud/");
    }

    #[test]
    fn the_profile_the_host_started_on_is_pinned_against_a_later_default() {
        let mut config = config();
        let mut host = options(None, &["model=local-override"]);
        // Pinned once, as `RemoteControl::new` does.
        host.started_on = Some("local".into());
        assert_eq!(effective(&host, &config, "local").model, "local-override");
        // config.toml now names another default: the flags still belong to the
        // profile the host started on, and the new default is not given them.
        config.default_profile = "cloud".into();
        assert_eq!(effective(&host, &config, "local").model, "local-override");
        assert_eq!(effective(&host, &config, "cloud").model, "cloud-model");
        // Unpinned, they would have followed the default.
        host.started_on = None;
        assert_eq!(effective(&host, &config, "cloud").model, "local-override");
    }

    #[test]
    fn endpoint_overrides_reach_only_the_profile_the_host_started_on() {
        let config = config();
        let host = options(
            None,
            &[
                "model=local-override",
                "base_url=http://127.0.0.1:9000/v1",
                "context_tokens=32768",
                "temperature=0.2",
                "stream=false",
                "pipeline.enabled=false",
            ],
        );
        let local = effective(&host, &config, "local");
        assert_eq!(local.model, "local-override");
        assert_eq!(local.base_url, "http://127.0.0.1:9000/v1");
        assert_eq!(local.context_tokens, 32768);
        assert!(!local.stream);

        // A chat on another profile keeps its own endpoint, model, window and
        // sampling, so its credentials never go to the local server...
        let cloud = effective(&host, &config, "cloud");
        assert_eq!(cloud.model, "cloud-model");
        assert_eq!(cloud.base_url, "https://api.example.com/v1");
        assert_eq!(
            cloud.context_tokens,
            config.profiles["cloud"].context_tokens
        );
        assert_eq!(cloud.completion, config.profiles["cloud"].completion);
        // ...but still follows how this host was told to drive models.
        assert!(!cloud.stream);
        assert!(!cloud.pipeline.enabled);
    }

    #[test]
    fn server_capabilities_and_model_specific_settings_stay_on_the_started_profile() {
        let config = config();
        let host = options(None, &["stream_usage=false", "reasoning_history=send"]);
        let local = effective(&host, &config, "local");
        assert!(!local.stream_usage);
        assert_eq!(local.reasoning_history, ReasoningHistory::Send);

        let cloud = effective(&host, &config, "cloud");
        assert!(config.profiles["cloud"].stream_usage);
        assert_eq!(cloud.stream_usage, config.profiles["cloud"].stream_usage);
        assert_eq!(
            cloud.reasoning_history,
            config.profiles["cloud"].reasoning_history
        );
    }

    #[test]
    fn a_fixed_profile_receives_every_override() {
        let config = config();
        let host = options(Some("cloud"), &["model=pinned", "stream=false"]);
        let cloud = effective(&host, &config, "cloud");
        assert_eq!(cloud.model, "pinned");
        assert!(!cloud.stream);
        // The default profile is not the one the host was started on.
        let local = effective(&host, &config, "local");
        assert_eq!(local.model, config.profiles["local"].model);
    }
}
