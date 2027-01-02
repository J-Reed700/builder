//! OSC 9;4 native terminal progress bar emitter and capability detection.
//!
//! Supported by Ghostty, Windows Terminal (`WT_SESSION`), WezTerm, Kitty, and
//! iTerm2 (`TERM_PROGRAM`). Non-TTY stderr, `TERM=dumb`, and `NO_COLOR` never
//! receive progress escapes.

use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex};

/// Native OSC 9;4 progress state codes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum OscProgressState {
    Clear = 0,
    Normal = 1,
    Error = 2,
    Indeterminate = 3,
    Paused = 4,
}

/// Format an OSC 9;4 escape sequence (`\x1b]9;4;<state>[;<percent>]\x07`).
pub fn format_osc_9_4(state: OscProgressState, percent: Option<u8>) -> String {
    match state {
        OscProgressState::Clear => "\x1b]9;4;0\x07".to_owned(),
        OscProgressState::Indeterminate => "\x1b]9;4;3\x07".to_owned(),
        OscProgressState::Normal => {
            let pct = percent.unwrap_or(0).min(100);
            format!("\x1b]9;4;1;{pct}\x07")
        }
        OscProgressState::Error => match percent {
            Some(pct) => format!("\x1b]9;4;2;{}\x07", pct.min(100)),
            None => "\x1b]9;4;2\x07".to_owned(),
        },
        OscProgressState::Paused => match percent {
            Some(pct) => format!("\x1b]9;4;4;{}\x07", pct.min(100)),
            None => "\x1b]9;4;4\x07".to_owned(),
        },
    }
}

/// Whether stderr is connected to a terminal known to support OSC 9;4.
pub fn supports_osc_9_4() -> bool {
    supports_osc_9_4_from_env(io::stderr().is_terminal(), |key| std::env::var(key).ok())
}

/// Pure OSC 9;4 capability check for deterministic unit tests.
pub fn supports_osc_9_4_from_env(is_terminal: bool, get: impl Fn(&str) -> Option<String>) -> bool {
    if !is_terminal {
        return false;
    }
    if get("TERM").is_some_and(|term| term == "dumb") || get("NO_COLOR").is_some() {
        return false;
    }
    if get("GHOSTTY_RESOURCES_DIR").is_some()
        || get("WT_SESSION").is_some()
        || get("WEZTERM_EXECUTABLE").is_some()
        || get("KITTY_WINDOW_ID").is_some()
    {
        return true;
    }
    get("TERM_PROGRAM")
        .is_some_and(|program| matches!(program.as_str(), "ghostty" | "WezTerm" | "iTerm.app"))
}

/// RAII guard for native OSC 9;4 progress reporting.
///
/// Clears any active terminal progress indicator automatically on
/// [`Self::suspend`], [`Self::finish`], and [`Drop`].
pub struct OscProgressGuard {
    enabled: bool,
    active: bool,
    last_state: Option<(OscProgressState, Option<u8>)>,
    recorded: Option<Arc<Mutex<Vec<String>>>>,
}

impl OscProgressGuard {
    /// Create a production guard writing directly to stderr when `enabled`.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            active: false,
            last_state: None,
            recorded: None,
        }
    }

    /// Create a deterministic test guard capturing emitted sequences into `sink`.
    #[cfg(test)]
    pub(crate) fn with_recorder(enabled: bool, sink: Arc<Mutex<Vec<String>>>) -> Self {
        Self {
            enabled,
            active: false,
            last_state: None,
            recorded: Some(sink),
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn set_indeterminate(&mut self) {
        self.emit(OscProgressState::Indeterminate, None);
    }

    pub fn set_normal(&mut self, percent: u8) {
        self.emit(OscProgressState::Normal, Some(percent.min(100)));
    }

    pub fn set_error(&mut self, percent: Option<u8>) {
        self.emit(OscProgressState::Error, percent.map(|p| p.min(100)));
    }

    pub fn set_paused(&mut self, percent: Option<u8>) {
        self.emit(OscProgressState::Paused, percent.map(|p| p.min(100)));
    }

    pub fn clear(&mut self) {
        if !self.enabled || !self.active {
            return;
        }
        let seq = format_osc_9_4(OscProgressState::Clear, None);
        self.write_raw(&seq);
        self.active = false;
        self.last_state = None;
    }

    pub fn suspend(&mut self) {
        self.clear();
    }

    pub fn finish(&mut self) {
        self.clear();
    }

    fn emit(&mut self, state: OscProgressState, percent: Option<u8>) {
        if !self.enabled {
            return;
        }
        if state == OscProgressState::Clear {
            self.clear();
            return;
        }
        if self.last_state == Some((state, percent)) {
            return;
        }
        let seq = format_osc_9_4(state, percent);
        self.write_raw(&seq);
        self.active = true;
        self.last_state = Some((state, percent));
    }

    fn write_raw(&self, seq: &str) {
        if let Some(sink) = &self.recorded {
            if let Ok(mut guard) = sink.lock() {
                guard.push(seq.to_owned());
            }
            return;
        }
        let mut err = io::stderr().lock();
        let _ = err.write_all(seq.as_bytes());
        let _ = err.flush();
    }
}

impl Drop for OscProgressGuard {
    fn drop(&mut self) {
        self.clear();
    }
}

// ---------------------------------------------------------------------------
// OSC 133 — FinalTerm / Shell Integration Semantic Prompt & Output Marks
// ---------------------------------------------------------------------------

/// `OSC 133;A` — mark start of prompt.
pub const OSC_133_PROMPT_START: &str = "\x1b]133;A\x07";
/// `OSC 133;B` — mark end of prompt / start of user command input.
pub const OSC_133_COMMAND_START: &str = "\x1b]133;B\x07";
/// `OSC 133;C` — mark start of command / embedded shell output.
pub const OSC_133_COMMAND_EXECUTED: &str = "\x1b]133;C\x07";

/// `OSC 133;D[;exit_code]` — mark end of command / embedded shell output.
pub fn format_osc_133_finished(exit_code: Option<i32>) -> String {
    match exit_code {
        Some(code) => format!("\x1b]133;D;{code}\x07"),
        None => "\x1b]133;D\x07".to_owned(),
    }
}

/// Whether stdout is connected to a terminal supporting `OSC 133` shell marks.
pub fn supports_osc_133() -> bool {
    supports_osc_133_from_env(io::stdout().is_terminal(), |key| std::env::var(key).ok())
}

/// Pure `OSC 133` capability check for deterministic tests.
pub fn supports_osc_133_from_env(is_terminal: bool, get: impl Fn(&str) -> Option<String>) -> bool {
    if !is_terminal {
        return false;
    }
    if get("TERM").is_some_and(|term| term == "dumb") || get("NO_COLOR").is_some() {
        return false;
    }
    get("GHOSTTY_RESOURCES_DIR").is_some()
        || get("WT_SESSION").is_some()
        || get("WEZTERM_EXECUTABLE").is_some()
        || get("KITTY_WINDOW_ID").is_some()
        || get("VTE_VERSION").is_some()
        || get("TERM_PROGRAM").is_some_and(|program| {
            matches!(
                program.as_str(),
                "ghostty" | "WezTerm" | "iTerm.app" | "vscode" | "WarpTerminal" | "kitty"
            )
        })
}

/// Emit an `OSC 133` semantic mark to stderr (where inline tool rows stream)
/// when `enabled` is true.
pub fn emit_osc_133_stderr(seq: &str, enabled: bool) {
    if !enabled {
        return;
    }
    let mut err = io::stderr().lock();
    let _ = err.write_all(seq.as_bytes());
    let _ = err.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(pairs: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |key| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        }
    }

    #[test]
    fn formats_osc_9_4_sequences_and_clamps_percentages() {
        assert_eq!(
            format_osc_9_4(OscProgressState::Clear, None),
            "\x1b]9;4;0\x07"
        );
        assert_eq!(
            format_osc_9_4(OscProgressState::Indeterminate, None),
            "\x1b]9;4;3\x07"
        );
        assert_eq!(
            format_osc_9_4(OscProgressState::Normal, Some(42)),
            "\x1b]9;4;1;42\x07"
        );
        assert_eq!(
            format_osc_9_4(OscProgressState::Normal, Some(150)),
            "\x1b]9;4;1;100\x07"
        );
        assert_eq!(
            format_osc_9_4(OscProgressState::Error, None),
            "\x1b]9;4;2\x07"
        );
        assert_eq!(
            format_osc_9_4(OscProgressState::Error, Some(80)),
            "\x1b]9;4;2;80\x07"
        );
        assert_eq!(
            format_osc_9_4(OscProgressState::Paused, Some(60)),
            "\x1b]9;4;4;60\x07"
        );
    }

    #[test]
    fn capability_detection_checks_tty_and_supported_terminals() {
        assert!(!supports_osc_9_4_from_env(
            false,
            env(&[("TERM_PROGRAM", "ghostty")])
        ));
        assert!(!supports_osc_9_4_from_env(
            true,
            env(&[("TERM", "dumb"), ("TERM_PROGRAM", "ghostty")])
        ));
        assert!(!supports_osc_9_4_from_env(
            true,
            env(&[("NO_COLOR", "1"), ("KITTY_WINDOW_ID", "1")])
        ));
        assert!(supports_osc_9_4_from_env(
            true,
            env(&[("GHOSTTY_RESOURCES_DIR", "/Applications/Ghostty.app")])
        ));
        assert!(supports_osc_9_4_from_env(
            true,
            env(&[("WT_SESSION", "guid")])
        ));
        assert!(supports_osc_9_4_from_env(
            true,
            env(&[("WEZTERM_EXECUTABLE", "/usr/bin/wezterm")])
        ));
        assert!(supports_osc_9_4_from_env(
            true,
            env(&[("KITTY_WINDOW_ID", "7")])
        ));
        assert!(supports_osc_9_4_from_env(
            true,
            env(&[("TERM_PROGRAM", "iTerm.app")])
        ));
        assert!(!supports_osc_9_4_from_env(
            true,
            env(&[("TERM", "xterm-256color")])
        ));
    }

    #[test]
    fn guard_emits_lifecycle_and_clears_on_suspend_finish_and_drop() {
        let log = Arc::new(Mutex::new(Vec::new()));
        {
            let mut guard = OscProgressGuard::with_recorder(true, Arc::clone(&log));
            guard.set_indeterminate();
            guard.set_indeterminate(); // deduplicated
            guard.set_normal(35);
            guard.set_paused(Some(35));
            guard.suspend();
            assert!(!guard.is_active());
            guard.set_error(None);
            guard.finish();
            guard.set_normal(90);
        }
        let captured = log.lock().unwrap().clone();
        assert_eq!(
            captured,
            vec![
                "\x1b]9;4;3\x07",
                "\x1b]9;4;1;35\x07",
                "\x1b]9;4;4;35\x07",
                "\x1b]9;4;0\x07",
                "\x1b]9;4;2\x07",
                "\x1b]9;4;0\x07",
                "\x1b]9;4;1;90\x07",
                "\x1b]9;4;0\x07",
            ]
        );

        let disabled_log = Arc::new(Mutex::new(Vec::new()));
        {
            let mut disabled = OscProgressGuard::with_recorder(false, Arc::clone(&disabled_log));
            disabled.set_indeterminate();
            disabled.set_normal(50);
            disabled.clear();
        }
        assert!(disabled_log.lock().unwrap().is_empty());
    }

    #[test]
    fn formats_and_gates_osc_133_shell_integration_marks() {
        assert_eq!(OSC_133_PROMPT_START, "\x1b]133;A\x07");
        assert_eq!(OSC_133_COMMAND_START, "\x1b]133;B\x07");
        assert_eq!(OSC_133_COMMAND_EXECUTED, "\x1b]133;C\x07");
        assert_eq!(format_osc_133_finished(Some(0)), "\x1b]133;D;0\x07");
        assert_eq!(format_osc_133_finished(Some(127)), "\x1b]133;D;127\x07");
        assert_eq!(format_osc_133_finished(None), "\x1b]133;D\x07");

        assert!(supports_osc_133_from_env(
            true,
            env(&[("TERM_PROGRAM", "ghostty")])
        ));
        assert!(supports_osc_133_from_env(
            true,
            env(&[("TERM_PROGRAM", "vscode")])
        ));
        assert!(!supports_osc_133_from_env(
            false,
            env(&[("TERM_PROGRAM", "ghostty")])
        ));
        assert!(!supports_osc_133_from_env(
            true,
            env(&[("NO_COLOR", "1"), ("TERM_PROGRAM", "ghostty")])
        ));
    }
}
