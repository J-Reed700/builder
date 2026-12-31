//! What a remote chat runs on. The chat's profile and runtime overrides live
//! only in the store (`save_session_profile`), so `builder resume`, a host
//! restart and the next remote run all see the same state. Callers read and
//! write them under the session lock.

use super::{RemoteOptions, error::ApiError};
use anyhow::Result;
use builder_app::agent::RoleTable;
use builder_config::{
    Config, Gate, Profile, ProfileOverrides, Resolved, SessionInputs, Stack, describe_override,
};
use builder_core::domain::session::{ChatListRepository, JournalRepository};
use builder_store::{Session, Store};
use serde_json::{Value, json};
use std::path::Path;

/// A chat's profile as it will run, through the config stack every start uses
/// (`startup::open_stack`): the user's profile and the trusted project's
/// settings, the chat's stored overrides over them, then the host's own flags
/// over those.
pub(super) struct ChatProfile {
    pub(super) stack: Stack,
    /// The chat's stored overrides.
    pub(super) overrides: ProfileOverrides,
    /// What restoring those overrides dropped, worded as the terminal prints it.
    pub(super) warnings: Vec<String>,
    pub(super) effective: Profile,
}

impl ChatProfile {
    pub(super) fn name(&self) -> &str {
        self.stack.name()
    }

    /// The stack for a chat in `workspace` on the configured profile `name`.
    pub(super) fn open(config: &Config, gate: &Gate, name: Option<&str>) -> Result<Stack> {
        Ok(builder_app::bootstrap::startup::open_stack(config, gate, name)?.0)
    }

    /// The profile `name` names, or the default when it names none. A chat
    /// that is saved has its overrides in `saved`, the store and the session
    /// id, and has none when it is new. The host's flags win over the chat's
    /// overrides.
    pub(super) fn resolve(
        options: &RemoteOptions,
        config: &Config,
        saved: Option<(&Store, &str)>,
        gate: &Gate,
        name: Option<&str>,
    ) -> Result<Self> {
        let stack = Self::open(config, gate, name)?;
        // Entries the profile can no longer take are dropped on restore, and
        // so are endpoint-bound ones saved for another server, as they are
        // when the terminal resumes.
        let (overrides, warnings) = match saved {
            Some((store, session)) => {
                builder_app::bootstrap::startup::saved_overrides(store, session, &stack)?
            }
            None => (ProfileOverrides::default(), Vec::new()),
        };
        let effective = Self::resolved(options, &stack, &overrides)?.profile;
        Ok(Self {
            stack,
            overrides,
            warnings,
            effective,
        })
    }

    /// The chat as the session service carries out its use cases on it
    /// ([`chat_session`]), its routing as the chat's last run or change left
    /// it.
    pub(super) fn session(
        self,
        options: &RemoteOptions,
        config: &Config,
        store: &Store,
        id: &str,
    ) -> Result<builder_app::session::Session> {
        let Resolved {
            profile, overrides, ..
        } = Self::resolved(options, &self.stack, &self.overrides)?;
        let mut session = chat_session(options, config, self.stack, overrides, &profile);
        session.load_routing(store, id)?;
        Ok(session)
    }

    /// The chat on `stack` with its stored `overrides`, the project's values
    /// and the host's flags for that profile: the profile it runs, and the
    /// overrides that make it, which the router reads a chosen model from.
    pub(super) fn resolved(
        options: &RemoteOptions,
        stack: &Stack,
        overrides: &ProfileOverrides,
    ) -> Result<Resolved> {
        let flags = options.flags_for(stack.config(), stack.name())?;
        stack.resolve(overrides.clone(), &flags)
    }
}

/// The step of [`Admitted::open`] that stopped, so a handler can report each
/// the way its route does.
pub(super) enum Refused {
    /// `config.toml` could not be loaded.
    Config(anyhow::Error),
    /// The folder's trust or project files could not be read.
    Workspace(anyhow::Error),
    /// The profile could not be opened or resolved for this host.
    Profile(anyhow::Error),
}

impl Refused {
    pub(super) fn into_error(self) -> anyhow::Error {
        match self {
            Self::Config(error) | Self::Workspace(error) | Self::Profile(error) => error,
        }
    }
}

impl From<Refused> for ApiError {
    fn from(refused: Refused) -> Self {
        refused.into_error().into()
    }
}

/// A chat as the session service holds it, the same [`Session`] a terminal
/// session is, so a use case on a chat follows the terminal's rules: on
/// `stack` with `overrides` (its own, the project's values and the host's
/// flags), running `running`, confined to the profile the host fixes, and with
/// an approval mode each run's own.
///
/// [`Session`]: builder_app::session::Session
pub(super) fn chat_session(
    options: &RemoteOptions,
    config: &Config,
    stack: Stack,
    overrides: ProfileOverrides,
    running: &Profile,
) -> builder_app::session::Session {
    builder_app::session::Session::new(
        options.home.clone(),
        options.config_home.clone(),
        config.clone(),
        stack,
        options.typed_flags(config),
        overrides,
        running,
    )
    .on_host_profile(options.profile.as_deref())
    .approval_per_run()
}

/// What every remote handler that looks at a chat's profile needs, read in one
/// order: the user's config, the trust gate of the chat's folder, then the
/// profile through the config stack ([`ChatProfile::resolve`]). Whether the
/// chat could start on it ([`Config::check_run`]) is a separate question, asked
/// by [`Admitted::check_run`] where a route refuses on it.
pub(super) struct Admitted {
    pub(super) config: Config,
    pub(super) gate: Gate,
    pub(super) chat: ChatProfile,
}

impl Admitted {
    /// Load the config, read the gate of `workspace` and resolve the profile
    /// `name` picks from the config (`None` is the project's or the config's
    /// default). A chat that is saved has its overrides in `saved`, the store
    /// and the session id; one that is not has none.
    pub(super) fn open(
        options: &RemoteOptions,
        saved: Option<(&Store, &str)>,
        workspace: &Path,
        name: impl FnOnce(&Config) -> Option<String>,
    ) -> Result<Self, Refused> {
        let config = Config::load(&options.config_home).map_err(Refused::Config)?;
        let gate = Gate::read(workspace, &config.trusted_workspaces).map_err(Refused::Workspace)?;
        let name = name(&config);
        let chat = ChatProfile::resolve(options, &config, saved, &gate, name.as_deref())
            .map_err(Refused::Profile)?;
        Ok(Self { config, gate, chat })
    }

    /// [`Config::check_run`] for the profile the chat would run on.
    pub(super) fn check_run(&self) -> Result<()> {
        self.chat
            .stack
            .config()
            .check_run(self.chat.name(), &self.chat.effective)
    }
}

/// What a remote client asks to change in a chat's overrides.
#[derive(Default)]
pub(super) struct OverrideEdit<'a> {
    pub(super) clear: bool,
    pub(super) unset: &'a [String],
    pub(super) set: &'a [String],
    pub(super) model: Option<&'a str>,
}

/// A remote client may drive and tune the model of its own chat. It may never
/// choose where requests go or whose credentials or certificates they carry
/// (`base_url`, `api`, `api_key_env`, `headers.*`, `extra_body.*`; the role
/// routing keys are the one exception): such a key is refused, naming it.
fn check_key(key: &str) -> Result<(), ApiError> {
    let key = key.trim();
    if !ProfileOverrides::is_remotely_settable(key) {
        return Err(ApiError::bad_request(format!(
            "'{key}' cannot be set remotely; it is not a setting of this chat's model (choose a model with `model`, or another profile with switch_profile)"
        )));
    }
    Ok(())
}

fn key_of(assignment: &str) -> Result<&str, ApiError> {
    assignment
        .split_once('=')
        .map(|(key, _)| key)
        .ok_or_else(|| ApiError::bad_request(format!("Expected key=value, got '{assignment}'")))
}

/// Most overrides one request may carry, `set` and `unset` together.
pub(super) const MAX_EDITS: usize = 32;
/// The longest value of one override, and the longest key.
const MAX_VALUE_BYTES: usize = 4096;
const MAX_KEY_BYTES: usize = 128;
/// The longest model name a chat may be given.
const MAX_MODEL_BYTES: usize = 256;

/// Check `edit` against the remote rules without changing anything. Both
/// routes that edit a chat's overrides call this one function, so the count,
/// size and key rules are written once. Values are validated by the one
/// validator `/set` uses when they are applied ([`edit_overrides`]).
pub(super) fn check_edit(edit: &OverrideEdit) -> Result<(), ApiError> {
    if edit.set.len() + edit.unset.len() > MAX_EDITS {
        return Err(ApiError::bad_request(format!(
            "At most {MAX_EDITS} overrides per request"
        )));
    }
    for key in edit.unset {
        if key.len() > MAX_KEY_BYTES {
            return Err(ApiError::bad_request("An override key is too long"));
        }
        check_key(key)?;
    }
    for assignment in edit.set {
        let key = key_of(assignment)?;
        let value = &assignment[key.len() + 1..];
        if key.len() > MAX_KEY_BYTES || value.len() > MAX_VALUE_BYTES {
            return Err(ApiError::bad_request(format!(
                "An override key may have at most {MAX_KEY_BYTES} bytes and its value {MAX_VALUE_BYTES}"
            )));
        }
        if key.trim().eq_ignore_ascii_case("model") {
            return Err(ApiError::bad_request(
                "Choose a model with the `model` field, not as an override",
            ));
        }
        check_key(key)?;
    }
    if let Some(model) = edit.model
        && (model.trim().is_empty() || model.len() > MAX_MODEL_BYTES)
    {
        return Err(ApiError::bad_request(format!(
            "A model name has 1 to {MAX_MODEL_BYTES} bytes"
        )));
    }
    Ok(())
}

/// Apply `edit` to the overrides of a chat on `profile`, in the order clear,
/// unset, set, model, and check that the profile can still run.
///
/// `model` follows the grammar of `/model` on the chat's profile
/// ([`Config::resolve_model_query`]); a model on another profile is a move to
/// it, which only `switch_profile` makes.
pub(super) fn edit_overrides(
    options: &RemoteOptions,
    user: &Config,
    stack: &Stack,
    overrides: &mut ProfileOverrides,
    edit: &OverrideEdit,
) -> Result<(), ApiError> {
    check_edit(edit)?;
    let (config, profile) = (stack.config(), stack.name());
    let mut next = overrides.clone();
    if edit.clear {
        next.clear();
    }
    for key in edit.unset {
        next.reset_key(key.trim())
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    }
    next.apply_assignments(edit.set)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    if let Some(text) = edit.model {
        let model = model_on(stack, profile, text)?;
        next.set_model(model)
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    }
    let running = ChatProfile::resolved(options, stack, &next)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?
        .profile;
    config
        .check_run(profile, &running)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    refuse_role_targets(options, user, stack, &next, edit)?;
    *overrides = next;
    Ok(())
}

/// The roles of a chat as its router would use them: the router's own table,
/// whose refusals are the admission every move the router proposes passes
/// ([`builder_app::session::targets::admission`]). Nothing here restates those
/// rules.
pub(super) fn role_table(
    options: &RemoteOptions,
    user: &Config,
    stack: &Stack,
    overrides: &ProfileOverrides,
) -> Result<RoleTable, ApiError> {
    let name = stack.name();
    let running = ChatProfile::resolved(options, stack, overrides)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    let inputs = SessionInputs::shared(overrides, options.typed_flags(user));
    let admission =
        builder_app::session::targets::admission(stack, user, inputs, options.profile.as_deref());
    Ok(builder_app::session::router_for(
        name,
        &running.profile,
        user,
        &running.overrides,
        admission,
    )
    .role_table())
}

/// A role target this edit sets must be one the router would adopt. One it
/// would refuse is rejected here and not stored; the terminal instead keeps
/// it and shows the refusal, since the user can see and fix it there.
fn refuse_role_targets(
    options: &RemoteOptions,
    user: &Config,
    stack: &Stack,
    next: &ProfileOverrides,
    edit: &OverrideEdit,
) -> Result<(), ApiError> {
    // The keys as `apply_assignments` reads them, never a second parse.
    let touched: Vec<&str> = edit
        .set
        .iter()
        .filter_map(|assignment| key_of(assignment).ok())
        .filter_map(ProfileOverrides::routing_key)
        .collect();
    if touched.is_empty() {
        return Ok(());
    }
    for row in role_table(options, user, stack, next)?.rows {
        if touched.contains(&format!("routing.{}", row.role).as_str())
            && let Some(reason) = &row.refusal
        {
            return Err(ApiError::bad_request(format!(
                "routing.{} cannot be set: {reason}",
                row.role
            )));
        }
    }
    Ok(())
}

/// The chat profiles a remote client on `stack` may route roles to, with their
/// effective configuration (including portable/matching host CLI flags).
pub(super) fn eligible_routing_profiles(
    options: &RemoteOptions,
    user: &Config,
    stack: &Stack,
) -> Vec<(String, Profile)> {
    user.profiles
        .iter()
        .filter(|(name, profile)| {
            profile.supports_chat() && (*name == stack.name() || !options.fixes_another_than(name))
        })
        .map(|(name, profile)| {
            let effective = options
                .flags_for(user, name)
                .and_then(|flags| flags.apply_to(profile))
                .unwrap_or_else(|_| profile.clone());
            (name.clone(), effective)
        })
        .collect()
}

/// The roles of a chat for the web client: each role's target and what it
/// resolves to, its refusal if any, stall escalation, and the targets the
/// client may offer (the chat profiles and the models known without asking
/// a server).
pub(super) fn routing_view(
    options: &RemoteOptions,
    user: &Config,
    stack: &Stack,
    overrides: &ProfileOverrides,
) -> Result<Value, ApiError> {
    let table = role_table(options, user, stack, overrides)?;
    let roles: Vec<Value> = table
        .rows
        .iter()
        .map(|row| {
            json!({
                "role": row.role,
                "key": format!("routing.{}", row.role),
                "target": row.target,
                "profile": row.resolved.as_ref().map(|r| &r.profile),
                "model": row.resolved.as_ref().map(|r| &r.model),
                "refusal": row.refusal,
            })
        })
        .collect();
    let targets: Vec<Value> = eligible_routing_profiles(options, user, stack)
        .into_iter()
        .map(|(name, profile)| {
            json!({
                "profile": name,
                "source": "config_fallback",
                "models": profile.known_models(),
            })
        })
        .collect();
    Ok(json!({
        "profile": stack.name(),
        "roles": roles,
        "escalate_on_stall": table.escalate_on_stall,
        "max_review_cycles": table.max_review_cycles,
        "targets": targets,
    }))
}

/// The model `text` names on `profile`. Nothing is asked of the network.
///
/// Server-reported model IDs frequently contain `/` (for example
/// `Qwen/Qwen3-32B`, `anthropic/claude-sonnet-4`, or `local/foo`). Selecting a
/// `model` on the active profile keeps any non-alias model ID verbatim rather
/// than interpreting `<prefix>/` as switching to another profile; cross-profile
/// targets belong exclusively to `switch_profile` and `routing.*`.
pub(crate) fn model_on(stack: &Stack, profile: &str, text: &str) -> Result<String, ApiError> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request("A model cannot be empty"));
    }
    if !stack.config().aliases.contains_key(trimmed) {
        return Ok(trimmed.to_owned());
    }
    let choice = stack
        .resolve_model(profile, &[], trimmed)
        .map(|resolution| resolution.choice)
        .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
    if choice.profile != profile {
        return Err(ApiError::bad_request(format!(
            "'{}' is a model on profile '{}'; this chat is on '{profile}'. Change profile with switch_profile",
            trimmed, choice.profile
        )));
    }
    Ok(choice.model)
}

/// The `key`/`value` pairs of `overrides`, a header's value shown as the
/// terminal shows it, never as stored.
pub(super) fn overrides_json(overrides: &ProfileOverrides) -> Vec<Value> {
    overrides
        .iter()
        .map(|(key, action)| {
            let text = describe_override(&key, &action);
            let value = text.strip_prefix(&format!("{key}=")).unwrap_or(&text);
            json!({"key": key, "value": value})
        })
        .collect()
}

/// The chat's state from the store, as `GET /api/sessions/{id}` returns it,
/// on the profile it runs on at this host ([`RemoteOptions::chat_profile`]).
/// A profile that no longer resolves is reported in `profile_error` and not
/// shown as a valid blank.
pub(super) fn view(
    options: &RemoteOptions,
    config: &Config,
    store: &Store,
    session: &Session,
) -> Result<Value> {
    let archived = store.chat_archived(&session.id)?;
    let tip = store.chat_tip(&session.id)?;
    let profile = options.chat_profile(session);
    let mut value = json!({
        "id": session.id,
        "title": session.title,
        "profile": profile,
        "model": null,
        "overrides": [],
        "override_warnings": [],
        "archived": archived,
        "tip": tip,
        // A chat started `--approval read-only` runs read-only whatever a
        // request asks ([`super::execution`] enforces it); the client shows it.
        "approval_locked": builder_core::domain::session::SessionStateRepository::approval(store, &session.id)?
            .is_some_and(|saved| saved.locked),
        // Plan mode as the chat's last run left it; a tab shows it on opening.
        "plan_mode": builder_core::domain::routing::RoutingRepository::routing(store, &session.id)?
            .is_some_and(|saved| saved.plan_mode),
        // What a reload shows until a run's own snapshot carries the list.
        "todos": store.todos(&session.id)?.map(|list| list.items),
    });
    match Gate::read(&session.workspace, &config.trusted_workspaces).and_then(|gate| {
        ChatProfile::resolve(
            options,
            config,
            Some((store, &session.id)),
            &gate,
            Some(profile),
        )
    }) {
        Ok(chat) => {
            value["model"] = json!(chat.effective.model);
            value["overrides"] = json!(overrides_json(&chat.overrides));
            // The read path never rewrites the record the way a terminal
            // resume does, so the warning stays until the next override edit
            // saves what is left.
            value["override_warnings"] = json!(chat.warnings);
            if let Ok(messages) = store.messages(&session.id) {
                let window = chat.effective.context_window(None);
                let accounting = builder_app::agent::session_context_accounting(
                    store,
                    &session.id,
                    &chat.effective,
                    &messages,
                    window,
                );
                value["context"] = json!(accounting);
                // This reads the store and asks no server. Without a
                // configured window the size is only the default, and the page
                // knows better from the model list.
                value["context"]["window_known"] =
                    json!(chat.effective.known_window(None).is_some());
            }
        }
        Err(error) => value["profile_error"] = json!(format!("{error:#}")),
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_literal_header_override_is_shown_to_a_client_redacted() {
        let mut overrides = ProfileOverrides::default();
        overrides
            .apply_assignments(&["headers.X-Org=plain-secret-123".into()])
            .unwrap();
        let shown = json!(overrides_json(&overrides)).to_string();
        assert!(shown.contains("headers.x-org"), "{shown}");
        assert!(!shown.contains("plain-secret"), "{shown}");
    }
}
