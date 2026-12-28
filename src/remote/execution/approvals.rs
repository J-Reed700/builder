use super::{http::find_run, worker::cancelled};
use crate::remote::{ApprovalRequest, GrantOffer, Phase, Run, Shared, auth::problem, locked};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use builder_app::agent::permissions::{ApprovalChoice, ShellGrant};
use builder_tools::Action;
use serde::Deserialize;
use serde_json::json;
use std::{sync::Arc, time::Duration};
use tokio::sync::{oneshot, watch};
use uuid::Uuid;

const APPROVAL_TIMEOUT: Duration = Duration::from_secs(120);

async fn wait_for_approval(
    receive: oneshot::Receiver<ApprovalChoice>,
    cancel: &mut watch::Receiver<bool>,
    timeout: Duration,
) -> ApprovalChoice {
    if *cancel.borrow() {
        return ApprovalChoice::No;
    }
    tokio::select! {
        biased;
        _ = cancelled(cancel) => ApprovalChoice::No,
        _ = tokio::time::sleep(timeout) => ApprovalChoice::No,
        answer = receive => {
            if *cancel.borrow() {
                ApprovalChoice::No
            } else {
                answer.unwrap_or(ApprovalChoice::No)
            }
        }
    }
}

/// Put `action` to the browser. The card offers a session grant only when the
/// policy has one for this action, worded as the policy words it: for shell,
/// the command prefix or exact command `grant` is, and never anything for a
/// command that cannot be prefix-granted; for another tool, every call of it
/// at this risk.
pub(super) fn prompt_browser(
    run: &Run,
    action: &Action,
    grant: Option<&ShellGrant>,
    cancel: &watch::Receiver<bool>,
    events: Option<&watch::Sender<u64>>,
) -> ApprovalChoice {
    let description = action.description();
    // Never ask a user to authorize a clipped action.
    if description.len() > 128 * 1024 {
        return ApprovalChoice::No;
    }
    let is_shell = matches!(action, Action::Shell { .. } | Action::ShellBg { .. });
    let offer = if is_shell {
        grant.map(|grant| (grant.label(), ApprovalChoice::Prefix))
    } else {
        Some((
            format!(
                "every `{}` call at {} risk",
                action.tool_name(),
                format!("{:?}", action.risk()).to_lowercase()
            ),
            ApprovalChoice::Always,
        ))
    };
    let id = Uuid::new_v4().to_string();
    let (send, receive) = oneshot::channel();
    {
        let mut state = locked(&run.snapshot);
        state.phase = Phase::AwaitingApproval;
        state.approval = Some(ApprovalRequest {
            id,
            tool: action.tool_name().to_owned(),
            description,
            grant: offer.as_ref().map(|(label, _)| GrantOffer {
                label: label.clone(),
            }),
        });
        state.offered = offer.map(|(_, choice)| choice);
        state.reply = Some(send);
    }
    if let Some(tx) = events {
        tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }
    let choice = match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            let mut cancel = cancel.clone();
            tokio::task::block_in_place(move || {
                handle.block_on(wait_for_approval(receive, &mut cancel, APPROVAL_TIMEOUT))
            })
        }
        _ => {
            let mut cancel = cancel.clone();
            std::thread::scope(|scope| {
                scope
                    .spawn(move || {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_time()
                            .build()
                            .map(|rt| {
                                rt.block_on(wait_for_approval(
                                    receive,
                                    &mut cancel,
                                    APPROVAL_TIMEOUT,
                                ))
                            })
                            .unwrap_or(ApprovalChoice::No)
                    })
                    .join()
                    .unwrap_or(ApprovalChoice::No)
            })
        }
    };
    {
        let mut state = locked(&run.snapshot);
        state.approval = None;
        state.offered = None;
        state.reply = None;
        state.phase = Phase::Running;
    }
    if let Some(tx) = events {
        tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }
    choice
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ApprovalReply {
    run_id: String,
    approval_id: String,
    allow: bool,
    /// `once` allows this action; `grant` also records the grant the card
    /// offered. Ignored when `allow` is false.
    #[serde(default)]
    scope: ApprovalScope,
}

#[derive(Deserialize, Default, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ApprovalScope {
    #[default]
    Once,
    Grant,
}

pub(super) async fn approval(
    State(shared): State<Arc<Shared>>,
    Json(request): Json<ApprovalReply>,
) -> Response {
    if let Some(response) =
        crate::remote::subagents::try_answer_approval(&shared, &request.approval_id, request.allow)
    {
        return response;
    }
    let Some(run) = find_run(&shared, &request.run_id) else {
        return problem(StatusCode::CONFLICT, "This run is no longer current");
    };
    let mut state = locked(&run.snapshot);
    if state.run_id.as_deref() != Some(&request.run_id)
        || state.approval.as_ref().map(|a| a.id.as_str()) != Some(&request.approval_id)
        || state.cancel.as_ref().is_some_and(|cancel| *cancel.borrow())
    {
        return problem(
            StatusCode::CONFLICT,
            "Approval is stale or the run is paused",
        );
    }
    let choice = match (request.allow, request.scope) {
        (false, _) => ApprovalChoice::No,
        (true, ApprovalScope::Once) => ApprovalChoice::Yes,
        (true, ApprovalScope::Grant) => match state.offered {
            Some(offered) => offered,
            None => {
                return problem(
                    StatusCode::BAD_REQUEST,
                    "This action was offered no session grant; allow it once",
                );
            }
        },
    };
    let Some(reply) = state.reply.take() else {
        return problem(StatusCode::CONFLICT, "Approval already answered");
    };
    match reply.send(choice) {
        Ok(()) => Json(json!({"accepted":true})).into_response(),
        Err(_) => problem(StatusCode::CONFLICT, "Approval expired"),
    }
}
