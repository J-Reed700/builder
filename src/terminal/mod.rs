//! The terminal frontend: line input, rendering, and the full-screen Ratatui
//! workspace. The interactive session loop in `interactive/` belongs to the
//! binary, and `main.rs` declares it.
pub mod input;
pub mod tui;
pub mod ui;

/// Execution/rendering mode for a terminal session, collapsing the former
/// `(interactive, plain, tui_mode)` boolean matrix into three explicit states.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrontendMode {
    /// Interactive session with the full-screen Ratatui workspace active.
    FullscreenTui,
    /// Interactive session on a plain/cooked line terminal (`--plain`,
    /// `TERM=dumb`, or alternate-screen entry failed). Never emits animated
    /// spinners, OSC 9;4 progress escapes, or ANSI cursor-up docks.
    PlainInteractive,
    /// Non-interactive one-shot execution (`buildog run`).
    Headless,
}

impl FrontendMode {
    /// Resolve the active frontend mode from interactive/plain flags and
    /// whether the full-screen TUI workspace is currently active.
    pub fn resolve(interactive: bool, plain: bool) -> Self {
        Self::resolve_with_tui(interactive, plain, tui::is_active())
    }

    /// Pure resolver for deterministic testing.
    pub const fn resolve_with_tui(interactive: bool, plain: bool, tui_active: bool) -> Self {
        if !interactive {
            Self::Headless
        } else if !plain && tui_active {
            Self::FullscreenTui
        } else {
            Self::PlainInteractive
        }
    }

    /// Whether this mode drives an interactive session (streaming prose,
    /// prompting for approvals, and rendering tool rows).
    pub const fn is_interactive(self) -> bool {
        !matches!(self, Self::Headless)
    }

    /// Whether this mode operates in plain cooked line I/O without full-screen
    /// raw-mode chrome.
    pub const fn is_plain(self) -> bool {
        !matches!(self, Self::FullscreenTui)
    }

    /// Whether the full-screen Ratatui workspace owns rendering and input.
    pub const fn is_tui(self) -> bool {
        matches!(self, Self::FullscreenTui)
    }
}

#[cfg(test)]
mod tests {
    use super::FrontendMode;

    #[test]
    fn frontend_mode_collapses_interactive_plain_and_tui_states() {
        assert_eq!(
            FrontendMode::resolve_with_tui(false, false, false),
            FrontendMode::Headless
        );
        assert_eq!(
            FrontendMode::resolve_with_tui(false, false, true),
            FrontendMode::Headless
        );
        assert_eq!(
            FrontendMode::resolve_with_tui(true, true, true),
            FrontendMode::PlainInteractive
        );
        assert_eq!(
            FrontendMode::resolve_with_tui(true, false, false),
            FrontendMode::PlainInteractive
        );
        assert_eq!(
            FrontendMode::resolve_with_tui(true, false, true),
            FrontendMode::FullscreenTui
        );

        assert!(FrontendMode::FullscreenTui.is_interactive());
        assert!(FrontendMode::FullscreenTui.is_tui());
        assert!(!FrontendMode::FullscreenTui.is_plain());

        assert!(FrontendMode::PlainInteractive.is_interactive());
        assert!(!FrontendMode::PlainInteractive.is_tui());
        assert!(FrontendMode::PlainInteractive.is_plain());

        assert!(!FrontendMode::Headless.is_interactive());
        assert!(!FrontendMode::Headless.is_tui());
        assert!(FrontendMode::Headless.is_plain());
    }
}
