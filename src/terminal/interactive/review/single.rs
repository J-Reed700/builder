//! Single-model in-place `/review` (used for `/review --current` or when no
//! `review_panel` and no `routing.reviewer` are configured).

use super::panel::prepare_brief;
use crate::interactive::{driver::drive_foreground, mark_turn, start_idle_work};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{Agent, in_journal, pending},
    maintenance::{self, IdleWorker},
    review::{self, intake},
    session,
};
use builder_core::domain::session::{JournalRepository, TurnRepository};
use builder_provider::Endpoint;
use builder_store::Store;
use console::style;

pub(super) async fn run_single_review(
    raw_arguments: &str,
    target: intake::Target,
    plain: bool,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    idle_work: &mut Option<IdleWorker>,
) -> Result<()> {
    ensure!(
        agent.profile.tools,
        "/review needs tools, and this profile has them off"
    );
    maintenance::stop(idle_work).await;
    tui_eprintln!(
        "{}",
        style(format!(
            "Preparing a review of {}…",
            ui::safe(&target.to_string())
        ))
        .dim()
    );
    let root = agent.workspace.root().to_path_buf();
    let gathered = tokio::task::spawn_blocking(move || intake::prepare(&root, &target)).await??;
    let (brief, prompt) = prepare_brief(&gathered, agent.workspace.root())?;
    let checkout = gathered
        .worktree
        .as_ref()
        .map(|worktree| worktree.workspace_root());
    let saved = review::enter(agent, brief, checkout.as_deref())?;
    let submitted = agent.submit(store, &prompt);
    if in_journal(&submitted) {
        mark_turn(store, &agent.session);
    }
    state.person_sent(&submitted);
    let result = match submitted {
        Ok(()) => {
            // No subagent manager: a managed subagent may go on in the
            // background, past the checkout this review removes when it
            // ends. Without one each subagent runs inside the turn.
            let mode = builder::terminal::FrontendMode::resolve(true, plain);
            drive_foreground(agent, store, mode, state, idle_work, None).await
        }
        Err(error) => Err(error),
    };
    review::leave(agent, saved);
    // Dropping the intake removes the review's checkout.
    let had_checkout = gathered.worktree.is_some();
    drop(gathered);
    // A review paused or stopped before its end must not go on as an
    // ordinary turn: with a checkout of its own, its tools would read the
    // user's checkout, not the change.
    if pending(&store.messages(&agent.session)?) {
        store.interrupt_turn(&agent.session, None)?;
        let command = if raw_arguments.is_empty() {
            "/review".to_owned()
        } else {
            format!("/review {raw_arguments}")
        };
        tui_eprintln!(
            "{} The review stopped before its report{}. Run {} again to restart it.",
            style("!").yellow(),
            if had_checkout {
                ", and its checkout is removed"
            } else {
                ""
            },
            ui::safe(&command)
        );
    }
    if idle_work.is_none() {
        *idle_work = start_idle_work(agent, state);
    }
    result
}
