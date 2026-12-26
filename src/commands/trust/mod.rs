//! Granting and revoking workspace trust: `builder trust`, `builder untrust`,
//! `/trust`, and the prompt at interactive start. All of them write through
//! [`Config::change_trust`], and a grant always pins the bytes of the
//! [`Gate`] it was made from, which are the bytes that were reviewed.
//!
//! The files a workspace asks to have trusted are untrusted text, so the
//! review treats them as hostile, and never as something to tidy:
//! - It shows what the files say, verbatim. Nothing is redacted, summarized or
//!   clipped, because the text is what is being trusted and anything the
//!   review leaves out could be the part that matters. Every command is
//!   wrapped over as many lines as it needs.
//! - Only printable ASCII is shown as itself, and a backslash is doubled.
//!   Every other character, letters and combining marks included, is shown as
//!   `\u{..}` (see [`builder_config::trust::escape_untrusted`]), so nothing can
//!   hide, reorder, overlay or erase anything, and nothing the files say
//!   reaches the terminal as a sequence it interprets. If anything unprintable
//!   were left, the review is not shown at all.
//! - Every row is shown, or the review is refused when there are more than
//!   [`review::MAX_ROWS`] (or the wrapped text passes [`review::MAX_LINES`]),
//!   and the user is sent to read the files. Refusing to display is refusing to
//!   ask.
//! - Settings show their values, and hooks and MCP servers every field that
//!   changes what runs, an MCP server's environment as `NAME=value` included:
//!   a value such as `NODE_OPTIONS=--require ./x.js` is the payload, and a
//!   changed value changes the pin. A secret committed to the user's own
//!   repository, shown on their own terminal, is not a leak.
mod review;
mod rows;
#[cfg(test)]
mod tests;

use self::review::Review;
use anyhow::{Context, Result, bail};
use builder_config::{
    Config, ConfigBaseline, Gate, TrustChange, trust::escape_untrusted as escape,
};
use builder_tools::extensions::mcp::McpConfig;
use std::collections::BTreeSet;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

/// Whether there is a person to ask: the review goes to stderr and the answer
/// comes from stdin, so both must be a terminal or the user would answer a
/// prompt they cannot see.
pub(crate) fn may_prompt(stdin_is_terminal: bool, stderr_is_terminal: bool) -> bool {
    stdin_is_terminal && stderr_is_terminal
}

/// Revoke trust for `workspace` (which need not exist any more) and say so.
pub(crate) fn revoke(
    config: &mut Config,
    baseline: Option<&mut ConfigBaseline>,
    config_home: &Path,
    workspace: &Path,
) -> Result<String> {
    let (had_entry, warning) =
        config.change_trust(config_home, baseline, TrustChange::Revoke(workspace))?;
    super::config::report_unflushed(warning);
    let shown = escape(&workspace.display().to_string());
    Ok(if had_entry {
        format!("Removed trust for {shown}.")
    } else {
        format!("{shown} was not trusted.")
    })
}

/// What `builder trust` and `/trust` did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Granted {
    /// The user was shown the review and said no.
    Declined,
    /// The workspace is pinned to the files the gate held.
    Pinned {
        root: PathBuf,
        replaced: bool,
        /// Pinned with `--yes`, with files there that nobody was shown.
        unreviewed: bool,
    },
}

impl Granted {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Declined => "Nothing was trusted.".to_owned(),
            Self::Pinned {
                root,
                replaced,
                unreviewed,
            } => {
                let root = escape(&root.display().to_string());
                let unseen = if *unreviewed {
                    " (not reviewed: --yes shows nothing)"
                } else {
                    ""
                };
                if *replaced {
                    format!("Trust for {root} now covers its current configuration files{unseen}.")
                } else {
                    format!("Trusted {root}, pinned to its current configuration files{unseen}.")
                }
            }
        }
    }
}

/// Pin trust to the files `gate` holds.
fn pin(
    config: &mut Config,
    baseline: Option<&mut ConfigBaseline>,
    config_home: &Path,
    gate: &Gate,
    unreviewed: bool,
) -> Result<Granted> {
    let (replaced, warning) =
        config.change_trust(config_home, baseline, TrustChange::Grant(gate))?;
    super::config::report_unflushed(warning);
    Ok(Granted::Pinned {
        root: gate.root().to_owned(),
        replaced,
        unreviewed,
    })
}

/// Who `builder trust` and `/trust` can ask, and whether to.
pub(crate) struct Prompt<'a> {
    /// Skip the review and the question, for scripts.
    pub yes: bool,
    /// Whether there is a person to ask (see [`may_prompt`]).
    pub can_prompt: bool,
    pub input: &'a mut dyn BufRead,
    pub output: &'a mut dyn Write,
}

/// The names of the servers in the user's own `mcp.json`, which a workspace
/// server of the same name replaces; and, when that file cannot be read, why,
/// since the review then cannot say which servers replace yours.
pub(super) fn user_servers(config_home: &Path) -> (BTreeSet<String>, Option<String>) {
    match McpConfig::load(Some(config_home), &builder_config::Gated::Absent) {
        Ok(config) => (config.mcp_servers.into_keys().collect(), None),
        Err(error) => (
            BTreeSet::new(),
            Some(escape(&format!(
                "Your own mcp.json could not be read ({error:#}), so this review cannot say \
                 which of its servers replace yours."
            ))),
        ),
    }
}

/// `builder trust` and `/trust`: read the workspace's gated files once, show
/// what they would do, and trust them if the user says so. With `yes` there
/// is no review and no question; without it there must be a person to ask.
pub(crate) fn grant(
    config: &mut Config,
    baseline: Option<&mut ConfigBaseline>,
    config_home: &Path,
    workspace: &Path,
    prompt: &mut Prompt<'_>,
) -> Result<Granted> {
    let gate = Gate::read(workspace, &config.trusted_workspaces)?;
    if !prompt.yes && !gate.present().is_empty() {
        if !prompt.can_prompt {
            bail!(
                "Trusting pins files you have not seen. Run this in a terminal to review \
                 them, or read them and pass --yes."
            );
        }
        let (names, unreadable) = user_servers(config_home);
        let review = Review::of(&gate, &names).with_note(unreadable);
        write!(prompt.output, "{}", review.render()?)?;
        if !ask(&mut prompt.input, &mut prompt.output)? {
            return Ok(Granted::Declined);
        }
    }
    pin(
        config,
        baseline,
        config_home,
        &gate,
        prompt.yes && !gate.present().is_empty(),
    )
}

/// Before an interactive session loads its workspace: if the gate found gated
/// files that are untrusted or changed, show what they would do and ask.
/// Trusting pins what `gate` holds and re-decides it from the same bytes, so
/// the files load in this same start and are the ones that were shown.
/// Whatever stops the grant (a refused review, a failed write) leaves the
/// workspace untrusted for this start, with the notice. Callers reach this
/// only for an interactive start with a terminal at both ends. `run`, `doctor`,
/// the scheduler and remote never prompt: `run` and `doctor` print the notice,
/// a scheduled run records it in its history entry and a remote run lists it
/// in its status.
pub(crate) fn offer(
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    gate: &mut Gate,
) -> Result<()> {
    offer_to(
        config,
        baseline,
        config_home,
        gate,
        &mut std::io::stdin().lock(),
        &mut std::io::stderr(),
    )
}

pub(super) fn offer_to(
    config: &mut Config,
    baseline: &mut ConfigBaseline,
    config_home: &Path,
    gate: &mut Gate,
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<()> {
    if gate.is_trusted() || gate.present().is_empty() {
        return Ok(());
    }
    let (names, unreadable) = user_servers(config_home);
    let review = match Review::of(gate, &names).with_note(unreadable).render() {
        Ok(text) => text,
        Err(error) => {
            writeln!(output, "\n{error:#}\nContinuing without it.")?;
            return Ok(());
        }
    };
    write!(output, "{review}")?;
    if !ask(input, output)? {
        return Ok(());
    }
    match pin(config, Some(baseline), config_home, gate, false) {
        Ok(granted) => {
            gate.retrust(&config.trusted_workspaces);
            writeln!(output, "{}", granted.message())?;
        }
        Err(error) => writeln!(output, "Not trusted: {error:#}\nContinuing without it.")?,
    }
    Ok(())
}

/// Read the answer to the trust prompt: only `t` or `trust` trusts, and
/// anything else, an empty line and a closed input included, is "not now".
pub(super) fn ask(input: &mut impl BufRead, output: &mut impl Write) -> Result<bool> {
    write!(output, "\n[t]rust this workspace or [n]ot now? [n] ")?;
    output.flush()?;
    let mut answer = String::new();
    input
        .read_line(&mut answer)
        .context("Could not read the answer")?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "t" | "trust"
    ))
}
