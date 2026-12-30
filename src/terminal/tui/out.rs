//! Orthogonal output router for interactive commands.
//!
//! When the full-screen Ratatui workspace is active, command output and notices
//! flow cleanly into the scrollable transcript instead of writing raw text over
//! the alternate screen. In `--plain`, piped, headless, and unit-test runs, the
//! exact same calls write directly to `stdout` / `stderr`.

use super::{is_active, push_output_text, push_system_card, state::SystemTone};

/// Emit a standard line of command output (`stdout` when plain, transcript when TUI).
pub fn println(text: impl AsRef<str>) {
    let text = text.as_ref();
    if is_active() {
        push_output_text(text, SystemTone::Info);
    } else {
        println!("{text}");
    }
}

/// Emit a status / diagnostic line (`stderr` when plain, transcript when TUI).
pub fn eprintln(text: impl AsRef<str>) {
    let text = text.as_ref();
    if is_active() {
        push_output_text(text, SystemTone::Info);
    } else {
        eprintln!("{text}");
    }
}

/// Emit a highlighted notice (`stderr` when plain, accent card when TUI).
pub fn notice(text: impl AsRef<str>) {
    let text = text.as_ref();
    if is_active() {
        push_output_text(text, SystemTone::Accent);
    } else {
        eprintln!("{text}");
    }
}

/// Emit a warning notice.
pub fn warning(text: impl AsRef<str>) {
    let text = text.as_ref();
    if is_active() {
        push_output_text(text, SystemTone::Warning);
    } else {
        eprintln!("{text}");
    }
}

/// Emit a titled system card in TUI mode (or print the body when plain).
pub fn card(title: impl Into<String>, tone: SystemTone, body: &str) {
    if is_active() {
        let lines: Vec<String> = body.lines().map(str::to_owned).collect();
        push_system_card(Some(title.into()), tone, lines);
    } else {
        println!("\n{body}");
    }
}
