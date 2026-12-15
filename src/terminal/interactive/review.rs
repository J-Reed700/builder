//! `/review`: Builder gathers the change and checks it out where the user's
//! checkout cannot be touched, then runs the review until its report is
//! accepted (see [`builder_app::review`]). `/review lesson TEXT` adds to the
//! project's checklist.

use super::{
    driver::drive_foreground,
    maintenance::{MemoryTask, start_memory_task, stop_memory_task},
};
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{
    agent::{Agent, pending},
    review::{self, Brief, checklist, derive, intake},
    session,
};
use builder_core::domain::session::{JournalRepository, TurnRepository};
use builder_provider::Endpoint;
use builder_store::Store;
use console::style;

/// The diff the review's request carries, at most; the model reads the
/// rest from the checkout.
const DIFF_BYTES: usize = 48 * 1024;

pub(super) async fn handle_review_command(
    arguments: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
    memory_task: &mut Option<MemoryTask>,
) -> Result<()> {
    let arguments = arguments.trim();
    if let Some(lesson) = lesson(arguments) {
        let path = checklist::append_lesson(agent.workspace.root(), lesson)?;
        println!(
            "{} Added to {}; every /review checks it from now on.",
            style("✓").green(),
            ui::safe(&path.display().to_string())
        );
        return Ok(());
    }
    ensure!(
        agent.profile.tools,
        "/review needs tools, and this profile has them off"
    );
    stop_memory_task(memory_task).await;
    let target = intake::Target::parse(arguments)?;
    eprintln!(
        "{}",
        style(format!("Preparing a review of {target}…")).dim()
    );
    let root = agent.workspace.root().to_path_buf();
    let gathered = tokio::task::spawn_blocking(move || intake::prepare(&root, &target)).await??;
    let mut notices = Vec::new();
    let items = checklist::items(
        agent.workspace.root(),
        derive::items(&gathered.diff),
        &mut notices,
    )?;
    for notice in notices {
        eprintln!("{} {}", style("!").yellow(), ui::safe(&notice));
    }
    let counts = |source| items.iter().filter(|item| item.source == source).count();
    eprintln!(
        "{}",
        style(format!(
            "Reviewing {} with {} checklist items ({} built in, {} from {}, {} from the diff){}.",
            gathered.label,
            items.len(),
            counts(review::Source::Builtin),
            counts(review::Source::Project),
            checklist::PROJECT_FILE,
            counts(review::Source::Diff),
            match &gathered.worktree {
                Some(worktree) => format!(" in {}", worktree.path().display()),
                None => String::new(),
            }
        ))
        .dim()
    );
    let brief = Brief {
        label: gathered.label.clone(),
        items,
    };
    let prompt = brief.prompt(&gathered, DIFF_BYTES);
    let checkout = gathered
        .worktree
        .as_ref()
        .map(|worktree| worktree.workspace_root());
    let saved = review::enter(agent, brief, checkout.as_deref())?;
    let submitted = agent.submit(store, &prompt);
    if super::in_journal(&submitted) {
        state.router.end_workflow();
    }
    let result = match submitted {
        Ok(()) => {
            // No subagent manager: a managed subagent may go on in the
            // background, past the checkout this review removes when it
            // ends. Without one each subagent runs inside the turn.
            drive_foreground(agent, store, true, state, memory_task, None).await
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
        let command = if arguments.is_empty() {
            "/review".to_owned()
        } else {
            format!("/review {arguments}")
        };
        eprintln!(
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
    if memory_task.is_none() {
        *memory_task =
            start_memory_task(agent, &state.home, &state.config, state.extraction_target());
    }
    result
}

/// The text of `/review lesson TEXT`, quotes around it dropped.
fn lesson(arguments: &str) -> Option<&str> {
    let rest = arguments.strip_prefix("lesson")?;
    if !(rest.is_empty() || rest.starts_with(char::is_whitespace)) {
        return None;
    }
    let text = rest.trim();
    Some(
        text.strip_prefix('"')
            .and_then(|inner| inner.strip_suffix('"'))
            .unwrap_or(text),
    )
}

#[cfg(test)]
mod tests {
    use super::lesson;

    #[test]
    fn a_lesson_is_the_text_after_the_word_with_its_quotes_dropped() {
        assert_eq!(
            lesson("lesson \"check the timezone\""),
            Some("check the timezone")
        );
        assert_eq!(lesson("lesson check callers"), Some("check callers"));
        assert_eq!(lesson("lesson"), Some(""));
        assert_eq!(lesson("lessons-branch"), None);
        assert_eq!(lesson("42"), None);
    }
}
