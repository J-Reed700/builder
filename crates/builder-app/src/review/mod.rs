//! Code review as a checklist the run must close.
//!
//! `/review` checks the change out where the user's checkout cannot be
//! touched ([`intake`]), turns the project's checklist and the diff's new
//! symbols into numbered items ([`checklist`], [`derive`]), and accepts the
//! review only as a `review_report` ([`report`]): every item gets a status,
//! and every finding cites the ids of the tool calls that show it. Each
//! finding is then checked against its evidence in a fresh context, and one
//! the evidence does not support is sent back. A final answer before an
//! accepted report is sent back too, as research's completion gate does.

pub mod checklist;
pub mod derive;
pub mod intake;
pub mod panel;
pub mod report;
#[cfg(test)]
mod tests;

use crate::agent::Agent;
use builder_core::domain::protocol::{Message, Role};
use builder_core::text::clip;
use std::path::Path;

/// Opens the request that starts a review, so the run can find where the
/// review's own evidence begins.
pub const HEADER: &str = "Buildog code review:";

/// Whether `text` is the request that starts a review, in a chat saved before
/// Builder was renamed as well.
pub fn is_review_request(text: &str) -> bool {
    text.starts_with(HEADER) || text.starts_with("Builder code review:")
}

/// Where an item came from: the built-in list, the project's
/// `.buildog/review.md`, or a new symbol in the diff.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Builtin,
    Project,
    Diff,
}

impl Source {
    fn prefix(self) -> char {
        match self {
            Self::Builtin => 'B',
            Self::Project => 'P',
            Self::Diff => 'D',
        }
    }
}

/// One thing the review must settle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    /// `B1`, `P2`, `D3`: stable for the review, cited by the report.
    pub id: String,
    pub text: String,
    pub source: Source,
}

impl Item {
    /// Numbers `texts` from 1 under `source`'s prefix.
    pub fn numbered(source: Source, texts: impl IntoIterator<Item = String>) -> Vec<Self> {
        texts
            .into_iter()
            .enumerate()
            .map(|(index, text)| Self {
                id: format!("{}{}", source.prefix(), index + 1),
                text,
                source,
            })
            .collect()
    }
}

/// The review a run is doing: what is reviewed and the items it must settle.
#[derive(Debug, Clone)]
pub struct Brief {
    pub label: String,
    pub items: Vec<Item>,
}

impl Brief {
    pub fn item(&self, id: &str) -> Option<&Item> {
        self.items
            .iter()
            .find(|item| item.id.eq_ignore_ascii_case(id.trim()))
    }

    /// The request that starts the review: the rules, every item, and the
    /// diff as far as `diff_bytes` allows.
    pub fn prompt(&self, intake: &intake::Intake, diff_bytes: usize) -> String {
        let place = if intake.worktree.is_some() {
            "Your workspace is a detached checkout of the head, made for this review; the user's own checkout is untouched and out of reach."
        } else {
            "Your workspace is the user's checkout, and the change is its uncommitted work: read it, never change it."
        };
        let items = self
            .items
            .iter()
            .map(|item| format!("{}. {}", item.id, item.text))
            .collect::<Vec<_>>()
            .join("\n");
        let (diff, cut) = clip(&intake.diff, diff_bytes);
        let more = if cut {
            format!(
                "\n[Diff cut at {diff_bytes} bytes. Read the rest with `git diff {} {} -- <path>` or read the files.]",
                intake.base, intake.head_spec
            )
        } else {
            String::new()
        };
        format!(
            "{HEADER} {label}\n\
             Base {base} → head {head}. {place}\n\n\
             Rules:\n\
             - Review only: do not edit files, switch branches, check anything out, or commit.\n\
             - Every claim needs a tool call in this review that shows it: a read of the lines that do it, or a search that shows something present or absent. Cite those calls' ids; never claim from memory or from the description.\n\
             - Trace both branches of a conditional, its early returns and defaults, before saying what it does.\n\
             - For a value shown to the user, find where it is written: its units, timezone and format.\n\
             - Settle every checklist item: checked (cite the calls), not_applicable (say why) or not_checked (say why).\n\
             - Finish with review_report. Then give the user the accepted report: findings first, then what was not checked.\n\n\
             Checklist:\n{items}\n\n\
             Changed files:\n{stat}\n\n\
             Diff:\n{diff}{more}",
            label = self.label,
            base = intake.base,
            head = intake.head,
            stat = intake.stat.trim_end(),
        )
    }
}

/// What [`enter`] set aside, for [`leave`] to put back.
#[must_use = "Pass Saved to review::leave, or prefer ReviewGuard for automatic RAII restoration"]
pub struct Saved {
    workspace: Option<builder_tools::Workspace>,
    memory: Option<Option<crate::memory::MemoryRuntime>>,
}

/// RAII scope guard that enters a `/review` session on an [`Agent`] and
/// automatically restores `agent.review`, `agent.workspace`, and `agent.memory`
/// on drop — including on early `?` returns and panic unwinds — so `agent` can
/// never be left pointing at a deleted review worktree or with `memory = None`.
pub struct ReviewGuard<'a, P> {
    agent: &'a mut Agent<P>,
    saved: Option<Saved>,
}

impl<'a, P> ReviewGuard<'a, P> {
    /// Enter `brief` on `agent`, optionally switching `agent.workspace` to
    /// `checkout` and setting aside `agent.memory` until this guard is dropped
    /// or [`Self::leave`] is called.
    pub fn enter(
        agent: &'a mut Agent<P>,
        brief: Brief,
        checkout: Option<&Path>,
    ) -> anyhow::Result<Self> {
        let saved = enter(agent, brief, checkout)?;
        Ok(Self {
            agent,
            saved: Some(saved),
        })
    }

    /// Take the structured [`report::AcceptedReport`] captured during this review.
    pub fn take_report(&self) -> Option<report::AcceptedReport> {
        take_report(self.agent)
    }

    /// Explicitly end the review and restore `agent`, disarming [`Drop`].
    pub fn leave(mut self) {
        if let Some(saved) = self.saved.take() {
            leave(self.agent, saved);
        }
    }
}

impl<P> std::ops::Deref for ReviewGuard<'_, P> {
    type Target = Agent<P>;

    fn deref(&self) -> &Self::Target {
        self.agent
    }
}

impl<P> std::ops::DerefMut for ReviewGuard<'_, P> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.agent
    }
}

impl<P> Drop for ReviewGuard<'_, P> {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            leave(self.agent, saved);
        }
    }
}

/// Starts `brief` on `agent`. With `checkout`, the agent's tools work there
/// under the agent's own rules ([`builder_tools::Workspace::child_at`]) until
/// [`leave`], and memory is set aside: its project scope is the workspace,
/// and nothing learned in a disposable checkout belongs to the project.
///
/// Prefer [`ReviewGuard::enter`] when the borrow can stay scoped to the review.
pub fn enter<P>(
    agent: &mut Agent<P>,
    brief: Brief,
    checkout: Option<&Path>,
) -> anyhow::Result<Saved> {
    let mut saved = Saved {
        workspace: None,
        memory: None,
    };
    if let Some(root) = checkout {
        let workspace = agent.workspace.child_at(root)?;
        saved.workspace = Some(std::mem::replace(&mut agent.workspace, workspace));
        saved.memory = Some(agent.memory.take());
    }
    agent.review = Some(brief);
    *agent
        .review_report
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    Ok(saved)
}

/// Take the structured [`report::AcceptedReport`] captured during the most
/// recent `/review` run on `agent`, if one was accepted.
pub fn take_report<P>(agent: &Agent<P>) -> Option<report::AcceptedReport> {
    agent
        .review_report
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

/// Ends the review [`enter`] started and puts back what it set aside.
pub fn leave<P>(agent: &mut Agent<P>, saved: Saved) {
    agent.review = None;
    if let Some(workspace) = saved.workspace {
        agent.workspace = workspace;
    }
    if let Some(memory) = saved.memory {
        agent.memory = memory;
    }
}

/// Where the review's own messages start in `history`: just after its
/// request. `None` when no review request is in the journal.
pub fn start(history: &[Message]) -> Option<usize> {
    history
        .iter()
        .rposition(|message| {
            message.role == Role::User && message.content.as_deref().is_some_and(is_review_request)
        })
        .map(|index| index + 1)
}
