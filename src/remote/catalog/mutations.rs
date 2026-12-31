use super::scoping::scoped_session;
use crate::remote::{
    Shared,
    auth::problem,
    ceiling::{Admission, Mutation, admit},
    error::ApiError,
    locked,
    session::{self, Admitted, ChatProfile, OverrideEdit},
};
use anyhow::Result;
use axum::{
    Json,
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builder_app::{
    agent::undo::UndoManager,
    session::{NotEscalated, NotSwitched},
};
use builder_config::Config;
use builder_core::domain::session::{
    ChatListRepository, JournalRepository, SessionLocks, SessionRepository, SessionStateRepository,
    TurnRepository,
};
use builder_store::Store;
use builder_tools::Workspace;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, atomic::Ordering};

fn one() -> usize {
    1
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum ChatChange {
    Rename {
        title: String,
    },
    Archive {
        archived: bool,
    },
    Cancel {
        expected_tip: i64,
    },
    /// `/rewind`: the last turn taken back and its prompt returned as the
    /// chat's draft, with its files restored when `restore_files` (as
    /// [`ChatChange::Undo`]'s are).
    Rewind {
        expected_tip: i64,
        #[serde(default)]
        restore_files: bool,
        confirm: Option<bool>,
    },
    /// `/clear`: the conversation archived and a fresh one started in the
    /// same chat ([`Session::clear`]).
    ///
    /// [`Session::clear`]: builder_app::session::Session::clear
    Clear {
        expected_tip: i64,
    },
    SetOverrides {
        model: Option<String>,
        #[serde(default)]
        set: Vec<String>,
        #[serde(default)]
        unset: Vec<String>,
        #[serde(default)]
        clear: bool,
    },
    SwitchProfile {
        profile: String,
        model: Option<String>,
    },
    Escalate,
    /// `/plan on` or `/plan off`, saved with the chat at once, so that what
    /// goes by the saved mode without a run (a widget's tool call) follows the
    /// person's choice. Refused, like every change, while the chat runs: a
    /// running turn keeps the mode it began in.
    PlanMode {
        on: bool,
    },
    Undo {
        expected_tip: i64,
        #[serde(default = "one")]
        turns: usize,
        #[serde(default)]
        restore_files: bool,
        confirm: Option<bool>,
    },
}

/// The most turns one undo may take back.
const MAX_UNDO_TURNS: usize = 100;

pub(super) async fn manage_chat(
    State(shared): State<Arc<Shared>>,
    Path(id): Path<String>,
    Json(change): Json<ChatChange>,
) -> Response {
    let current = locked(&shared.registry).runs.get(&id).cloned();
    if current
        .as_ref()
        .is_some_and(|run| !run.done.load(Ordering::Acquire))
    {
        return problem(
            StatusCode::CONFLICT,
            "Pause this chat and wait for it to stop before changing it",
        );
    }
    let result = tokio::task::spawn_blocking(move || -> Result<Value, ApiError> {
        let mut store = Store::open(&shared.options.home)?;
        scoped_session(&store, &shared.options, &id)?;
        // Everything a change reads of the chat and writes back happens under
        // its lock, so no run starts between the two.
        let _guard = store.lock(&id)?;
        let rewrites = matches!(
            change,
            ChatChange::Cancel { .. }
                | ChatChange::Rewind { .. }
                | ChatChange::Undo { .. }
                | ChatChange::Clear { .. }
        );
        let value = apply(&shared, &mut store, &id, change)?;
        // A change to the saved transcript makes the finished run's status
        // stale. A rename or a profile change does not: the run's outcome, and
        // the error of a failed one, stay visible.
        if rewrites {
            let mut registry = locked(&shared.registry);
            registry.runs.remove(&id);
            registry.order.retain(|entry| entry != &id);
        }
        Ok(value)
    })
    .await;
    match result {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(error)) => error.into_response(),
        Err(_) => problem(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Chat update failed; inspect saved history",
        ),
    }
}

fn check_tip(store: &Store, id: &str, expected: i64, action: &str) -> Result<(), ApiError> {
    if store.chat_tip(id)? != expected {
        return Err(ApiError::conflict(format!(
            "This chat changed; refresh before {action}"
        )));
    }
    Ok(())
}

pub(super) fn apply(
    shared: &Shared,
    store: &mut Store,
    id: &str,
    change: ChatChange,
) -> Result<Value, ApiError> {
    let options = &shared.options;
    Ok(match change {
        ChatChange::Rename { title } => {
            store
                .rename_chat(id, &title)
                .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
            json!({"renamed":true})
        }
        ChatChange::Archive { archived } => {
            store.archive_chat(id, archived)?;
            if archived {
                shared.forget_grants(id);
            }
            json!({"archived":archived})
        }
        ChatChange::Cancel { expected_tip } => {
            check_tip(store, id, expected_tip, "cancelling its saved turn")?;
            let uncertain = store.interrupt_turn(id, None)?;
            builder_app::session::end_stored_workflow(store, id)?;
            json!({"cancelled":true,"uncertain":uncertain})
        }
        ChatChange::Rewind {
            expected_tip,
            restore_files,
            confirm,
        } => {
            check_tip(store, id, expected_tip, "rewinding")?;
            let rewound = undo(
                shared,
                store,
                id,
                TakeBack::Rewind,
                restore_files,
                confirm == Some(true),
            )?;
            // The turn an automated workflow drove was taken back.
            builder_app::session::end_stored_workflow(store, id)?;
            rewound
        }
        ChatChange::Clear { expected_tip } => {
            check_tip(store, id, expected_tip, "clearing")?;
            let stored = store.session(id)?;
            let Admitted { config, chat, .. } =
                Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
                    Some(options.chat_profile(&stored).to_owned())
                })?;
            let cleared = chat
                .session(options, &config, store, id)?
                .clear(store, id)?;
            // Approvals end with the conversation, as in the terminal.
            shared.end_grants(id);
            json!({"cleared":true,"archived":cleared.archived,"uncertain":cleared.uncertain})
        }
        ChatChange::SetOverrides {
            model,
            set,
            unset,
            clear,
        } => {
            let edit = OverrideEdit {
                clear,
                unset: &unset,
                set: &set,
                model: model.as_deref(),
            };
            session::check_edit(&edit)?;
            let stored = store.session(id)?;
            let Admitted {
                config, mut chat, ..
            } = Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
                Some(options.chat_profile(&stored).to_owned())
            })?;
            session::edit_overrides(options, &config, &chat.stack, &mut chat.overrides, &edit)?;
            builder_app::session::save_record(
                store,
                id,
                chat.name(),
                chat.stack.base(),
                &chat.overrides,
            )?;
            session::view(options, &config, store, &store.session(id)?)?
        }
        ChatChange::SwitchProfile { profile, model } => switch(shared, store, id, &profile, model)?,
        ChatChange::Escalate => escalate(shared, store, id)?,
        ChatChange::PlanMode { on } => plan_mode(shared, store, id, on)?,
        ChatChange::Undo {
            expected_tip,
            turns,
            restore_files,
            confirm,
        } => {
            if !(1..=MAX_UNDO_TURNS).contains(&turns) {
                return Err(ApiError::bad_request(format!(
                    "turns must be between 1 and {MAX_UNDO_TURNS}"
                )));
            }
            check_tip(store, id, expected_tip, "undoing")?;
            let undone = undo(
                shared,
                store,
                id,
                TakeBack::Undo(turns),
                restore_files,
                confirm == Some(true),
            )?;
            // The turn an automated workflow drove was undone.
            builder_app::session::end_stored_workflow(store, id)?;
            undone
        }
    })
}

/// `/profile` for a chat ([`Session::switch_stored`]): the terminal's rules,
/// so naming the chat's own profile on the server it was on reloads it and
/// keeps its overrides and approvals, and a profile whose utility target
/// cannot be resolved is refused. A chat whose own profile no longer loads
/// (it was removed from the config, say) is taken whole to `profile`.
///
/// [`Session::switch_stored`]: builder_app::session::Session::switch_stored
fn switch(
    shared: &Shared,
    store: &mut Store,
    id: &str,
    profile: &str,
    model: Option<String>,
) -> Result<Value, ApiError> {
    let options = &shared.options;
    let config = Config::load(&options.config_home)?;
    let Some(base) = config.profiles.get(profile) else {
        return Err(ApiError::not_found(format!("Unknown profile '{profile}'")));
    };
    if !base.supports_chat() {
        return Err(ApiError::bad_request(format!(
            "Profile '{profile}' is not a chat profile"
        )));
    }
    if options.fixes_another_than(profile) {
        return Err(ApiError::forbidden("The host fixes the endpoint profile"));
    }
    let stored = store.session(id)?;
    let gate = builder_config::Gate::read(&stored.workspace, &config.trusted_workspaces)?;
    let model = match model {
        Some(text) => {
            let stack = ChatProfile::open(&config, &gate, Some(profile))
                .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
            Some(session::model_on(&stack, profile, &text)?)
        }
        None => None,
    };
    let current = ChatProfile::resolve(
        options,
        &config,
        Some((&*store, id)),
        &gate,
        Some(options.chat_profile(&stored)),
    );
    let (chat, lost) = match current {
        Ok(chat) => (chat, false),
        Err(_) => (
            ChatProfile::resolve(options, &config, None, &gate, Some(profile))
                .map_err(|error| ApiError::bad_request(format!("{error:#}")))?,
            true,
        ),
    };
    let mut state = chat.session(options, &config, store, id)?;
    match state.switch_stored(store, id, profile, model.as_deref()) {
        Ok(ends_grants) => {
            if ends_grants || lost {
                shared.end_grants(id);
            }
        }
        Err(NotSwitched::Refused(error)) => {
            return Err(ApiError::bad_request(format!("{error:#}")));
        }
        Err(NotSwitched::Store(error)) => return Err(error.into()),
    }
    Ok(session::view(options, &config, store, &store.session(id)?)?)
}

/// `/escalate` for a chat ([`Session::escalate_stored`]), routed as every run
/// of the chat is. A host that fixes its profile answers a move to another one
/// with 403; every other refusal is a conflict.
///
/// [`Session::escalate_stored`]: builder_app::session::Session::escalate_stored
pub(super) fn escalate(shared: &Shared, store: &mut Store, id: &str) -> Result<Value, ApiError> {
    let options = &shared.options;
    let stored = store.session(id)?;
    let Admitted { config, chat, .. } =
        Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
            Some(options.chat_profile(&stored).to_owned())
        })?;
    let mut state = chat.session(options, &config, store, id)?;
    match state.escalate_stored(store, id) {
        Ok(escalated) => {
            if escalated.crossed {
                shared.end_grants(id);
            }
            Ok(json!({
                "profile": escalated.profile,
                "model": escalated.model,
                "overrides_cleared": escalated.crossed,
            }))
        }
        Err(NotEscalated::Refused(error)) => Err(ApiError::conflict(format!("{error:#}"))),
        Err(NotEscalated::AlreadyThere { profile, model }) => Err(ApiError::conflict(format!(
            "Already on the reviewer: {profile} · {model}"
        ))),
        Err(NotEscalated::Pinned) => {
            Err(ApiError::forbidden("The host fixes the endpoint profile"))
        }
        Err(NotEscalated::Store(error)) => Err(error.into()),
    }
}

/// `/plan on` or `/plan off` for a chat ([`Session::plan_mode_stored`]),
/// routed as every run of the chat is.
///
/// [`Session::plan_mode_stored`]: builder_app::session::Session::plan_mode_stored
fn plan_mode(shared: &Shared, store: &mut Store, id: &str, on: bool) -> Result<Value, ApiError> {
    let options = &shared.options;
    let stored = store.session(id)?;
    let Admitted { config, chat, .. } =
        Admitted::open(options, Some((&*store, id)), &stored.workspace, |_| {
            Some(options.chat_profile(&stored).to_owned())
        })?;
    let mut state = chat.session(options, &config, store, id)?;
    match state.plan_mode_stored(store, id, on) {
        Ok(crossed) => {
            if crossed {
                shared.end_grants(id);
            }
        }
        Err(NotSwitched::Refused(error)) => {
            return Err(ApiError::conflict(format!("{error:#}")));
        }
        Err(NotSwitched::Store(error)) => return Err(error.into()),
    }
    Ok(session::view(options, &config, store, &store.session(id)?)?)
}

/// What [`undo`] takes back.
#[derive(Clone, Copy)]
enum TakeBack {
    /// The last `n` turns.
    Undo(usize),
    /// The last turn, its prompt kept as the chat's draft.
    Rewind,
}

impl TakeBack {
    fn turns(self) -> usize {
        match self {
            Self::Undo(turns) => turns,
            Self::Rewind => 1,
        }
    }
}

/// `undo` and `rewind` over `UndoManager::undo_turns`, as the terminal's are.
/// Restoring files is a mutation the host's ceiling governs: refused under
/// `read-only`, put to the user as a confirmation naming the files under
/// `ask`.
fn undo(
    shared: &Shared,
    store: &mut Store,
    id: &str,
    take: TakeBack,
    restore_files: bool,
    confirmed: bool,
) -> Result<Value, ApiError> {
    let turns = take.turns();
    let options = &shared.options;
    let admission = if restore_files {
        // A chat started read-only (in the terminal) stays read-only here, as
        // its runs do: its files are not restored from a browser either.
        if SessionStateRepository::approval(store, id)?.is_some_and(|saved| saved.locked) {
            return Err(ApiError::forbidden(
                "This chat was started read-only, so restoring files is not allowed remotely",
            ));
        }
        admit(options.approval, Mutation::RestoreFiles)?
    } else {
        Admission::Allowed
    };
    let config = Config::load(&options.config_home)?;
    let session = store.session(id)?;
    let gate = builder_config::Gate::read(&session.workspace, &config.trusted_workspaces)?;
    let workspace = Workspace::open(
        &session.workspace,
        &gate,
        &options.config_home,
        builder_tools::WorkspacePolicy::of(&config),
    )?;
    if admission == Admission::NeedsApproval && !confirmed {
        // Only what a restore would really change is worth a confirmation.
        let files = UndoManager::new(&workspace)
            .files_to_restore(store, id, turns)
            .map_err(|error| ApiError::bad_request(format!("{error:#}")))?;
        if !files.is_empty() {
            let verb = match take {
                TakeBack::Undo(_) => "Undo",
                TakeBack::Rewind => "Rewinding",
            };
            return Err(ApiError::conflict(format!(
                "{verb} would restore or delete these files; repeat the request with confirm: true to continue",
            ))
            .with_body(json!({"needs_confirmation": true, "files": files})));
        }
    }
    let rewind = matches!(take, TakeBack::Rewind);
    let outcome = UndoManager::new(&workspace)
        .undo_turns(store, id, turns, restore_files, rewind)
        .map_err(|error| ApiError::conflict(format!("{error:#}")))?;
    let mut restored = outcome.files.restored;
    restored.extend(outcome.files.deleted);
    // Where changes that were not Builder's went, and what it left alone.
    let mut warnings = outcome.files.warnings;
    let saved = outcome.files.external_backups.into_iter();
    warnings.extend(saved.map(|(path, backup)| format!("{path} was saved as {backup}")));
    let tip = store.chat_tip(id)?;
    Ok(if rewind {
        // The browser takes back a draft of up to 64 KiB; a longer one stays
        // saved for the host's CLI.
        let draft = (outcome.prompt.len() <= 65536).then_some(outcome.prompt);
        json!({
            "rewound": true,
            "draft": draft,
            "uncertain": outcome.uncertain,
            "restored": restored,
            "warnings": warnings,
            "tip": tip,
        })
    } else {
        json!({
            "undone": outcome.turns_undone,
            "restored": restored,
            "warnings": warnings,
            "tip": tip,
        })
    })
}
