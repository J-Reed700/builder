//! `/rewind` and `/undo`: taking turns back, with or without the files they
//! changed.

use anyhow::{Context, Result, bail};
use builder::terminal::{tui, ui};
use builder_app::agent::{Agent, undo::UndoManager};
use builder_core::domain::session::TurnRepository;
use builder_provider::Endpoint;
use builder_store::Store;

/// Parse `/rewind [--keep-files]`. Returns `keep_files`.
pub(super) fn parse_rewind_args(command: &str) -> Result<bool> {
    let rest = command.strip_prefix("/rewind").unwrap_or("").trim();
    match rest {
        "" => Ok(false),
        "--keep-files" => Ok(true),
        other => bail!("Unknown /rewind option {other:?}. Usage: /rewind [--keep-files]"),
    }
}

/// Parse `/undo [n]`. Defaults to 1 turn.
pub(super) fn parse_undo_args(command: &str) -> Result<usize> {
    let rest = command.strip_prefix("/undo").unwrap_or("").trim();
    if rest.is_empty() {
        return Ok(1);
    }
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() != 1 {
        bail!("Usage: /undo [n] (where n is a positive integer number of turns)");
    }
    let turns: usize = parts[0]
        .parse()
        .ok()
        .filter(|&n| n >= 1)
        .context("Usage: /undo [n] (where n is a positive integer number of turns)")?;
    Ok(turns)
}

/// A rewound message comes back as text, and a picture is only a reference
/// with no path to put back: name the pictures of every message that went.
fn name_pictures(pictures: &[String]) {
    if !pictures.is_empty() {
        tui_eprintln!(
            "  The rewound {} had {} attached ({}); {} not restored. Attach again with /image PATH or by naming the path.",
            if pictures.len() == 1 {
                "message"
            } else {
                "messages"
            },
            if pictures.len() == 1 {
                "a picture"
            } else {
                "pictures"
            },
            ui::safe(&pictures.join(", ")),
            if pictures.len() == 1 {
                "it is"
            } else {
                "they are"
            },
        );
    }
}

/// Handle `/rewind [--keep-files]`: restores tracked workspace files by default
/// (opt out with `--keep-files`) and restores the previous prompt into the composer.
pub(in crate::interactive) fn handle_rewind_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
    editor: &mut builder::terminal::input::Composer,
) -> Result<()> {
    let keep_files = parse_rewind_args(command)?;
    let cutoff = store.rewind_cutoff_seq(&agent.session, 1);
    let outcome = UndoManager::new(&agent.workspace).undo_turns(
        store,
        &agent.session,
        1,
        !keep_files,
        true,
    )?;
    agent.clear_mask_watermark();
    forget_shown(cutoff);
    editor.set_draft(&outcome.prompt)?;
    if keep_files {
        tui_println!("Rewound last turn (files kept). Edit and press Enter to resend.");
    } else if outcome.files.is_empty() {
        tui_println!("Rewound last turn. Edit and press Enter to resend.");
    } else {
        tui_println!(
            "Rewound last turn. {} Edit and press Enter to resend.",
            outcome.files.format_summary()
        );
    }
    name_pictures(&outcome.pictures);
    for warning in &outcome.files.warnings {
        tui_eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        tui_eprintln!(
            "An interrupted tool had an uncertain outcome — check the workspace before resending."
        );
    }
    Ok(())
}

/// Handle `/undo [n]`: restores tracked workspace files from the last `n` turns
/// (default 1) and archives those conversation turns cleanly.
pub(in crate::interactive) fn handle_undo_command(
    command: &str,
    agent: &Agent<Endpoint>,
    store: &mut Store,
) -> Result<()> {
    let turns = parse_undo_args(command)?;
    let cutoff = store.rewind_cutoff_seq(&agent.session, turns);
    let outcome =
        UndoManager::new(&agent.workspace).undo_turns(store, &agent.session, turns, true, false)?;
    agent.clear_mask_watermark();
    forget_shown(cutoff);
    let label = if outcome.turns_undone == 1 {
        "last turn".to_owned()
    } else {
        format!("last {} turns", outcome.turns_undone)
    };
    tui_println!("Undid {label}. {}", outcome.files.format_summary());
    name_pictures(&outcome.pictures);
    for warning in &outcome.files.warnings {
        tui_eprintln!("  Warning: {}", ui::safe(warning));
    }
    if outcome.uncertain > 0 {
        tui_eprintln!(
            "An interrupted tool has an uncertain outcome. Inspect the workspace before continuing."
        );
    }
    Ok(())
}

/// Take the turns from `cutoff` on out of the full-screen transcript. Before
/// anything is said about it, or that would go with them.
fn forget_shown(cutoff: Result<i64>) {
    if let Ok(cutoff) = cutoff {
        tui::rewind_to(cutoff);
    }
}
