//! `builder run`: one message driven to its end without the interactive
//! terminal, as a session like any other. It resumes where the session was
//! left, follows a run that routed it to another profile, and saves what
//! changed, through the same session service an interactive session uses.

use super::{Attach, SessionOptions, driver::drive_session};
use anyhow::Result;
use builder::terminal::ui;
use builder_app::{agent::Agent, session};
use builder_core::domain::session::JournalRepository;
use builder_core::domain::subagent::SubagentRepository;
use builder_provider::Endpoint;
use builder_store::Store;

/// Send `prompt`, with the pictures `images` names, drive the run to its end,
/// and print the last message.
pub(crate) async fn run_once(
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    prompt: &str,
    images: &[String],
    options: SessionOptions,
) -> Result<()> {
    // A path written in the prompt is just text; `--image` attaches, and one
    // that cannot be used fails the run before anything is sent.
    let prepared = super::prepare_images(agent, prompt, Attach::Flags(images))?;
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
    // Where the session's routing stood and which files its model had seen.
    state.resume_state(store, agent)?;
    // Subagents a stopped process left running are interrupted; their
    // reports wait for the next interactive resume to deliver them.
    store.interrupt_subagents(&agent.session, &[])?;
    // The prompt is a new instruction: a paused automated workflow ends once
    // it is saved. Plan mode and a review stand.
    let sent = super::submit_prepared(agent, store, prepared);
    if super::in_journal(&sent) {
        state.router.end_workflow();
    }
    let run = match sent {
        Ok(()) => drive_session(agent, store, false, &mut state, None).await,
        Err(error) => Err(error),
    };
    let saved = state.save_state(store, agent);
    if let Some(extensions) = &agent.extensions {
        extensions.shutdown().await;
    }
    run?;
    saved?;
    if let Some(message) = store.messages(&agent.session)?.last() {
        println!("{}", ui::safe(message.content.as_deref().unwrap_or("")));
    }
    eprintln!("Session saved: {}", &agent.session[..8]);
    Ok(())
}
