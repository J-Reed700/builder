//! Pure view-model and formatter for the live subagent panel rendered directly
//! below the interactive composer prompt. Has no dependency on providers, HTTP,
//! or SQLite (`tests/architecture/main.rs`).
use crate::terminal::ui::{safe, theme};
use crossterm::event::{KeyCode, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentRowStatus {
    Idle,
    Running,
    WaitingApproval,
    Failed,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentRow {
    pub id: String,
    pub session_id: String,
    pub description: String,
    pub activity: String,
    pub actions: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub elapsed_ms: u64,
    pub status: AgentRowStatus,
    pub is_main: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelAction {
    None,
    ReturnToPrompt,
    Inspect(String),
    Stop(String),
}

#[derive(Default)]
pub struct AgentPanel {
    pub rows: Vec<AgentRow>,
    pub focused: bool,
    pub selected: usize,
}

impl AgentPanel {
    pub fn update(&mut self, rows: Vec<AgentRow>) {
        self.rows = rows;
        if self.rows.is_empty() {
            self.focused = false;
            self.selected = 0;
        } else if self.selected >= self.rows.len() {
            self.selected = self.rows.len() - 1;
        }
    }

    pub fn is_visible(&self) -> bool {
        !self.rows.is_empty()
    }

    pub fn focus_first_subagent(&mut self) {
        if self.rows.is_empty() {
            return;
        }
        self.focused = true;
        self.selected = self.rows.iter().position(|r| !r.is_main).unwrap_or(0);
    }

    pub fn handle_key(&mut self, code: KeyCode, modifiers: KeyModifiers) -> PanelAction {
        if !self.focused || self.rows.is_empty() {
            return PanelAction::None;
        }
        match (code, modifiers) {
            (KeyCode::Esc, _) => {
                self.focused = false;
                PanelAction::ReturnToPrompt
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                if self.selected == 0 {
                    self.focused = false;
                    PanelAction::ReturnToPrompt
                } else {
                    self.selected -= 1;
                    PanelAction::None
                }
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                if self.selected + 1 < self.rows.len() {
                    self.selected += 1;
                }
                PanelAction::None
            }
            (KeyCode::Enter, _) => {
                let row = &self.rows[self.selected];
                if row.is_main {
                    self.focused = false;
                    PanelAction::ReturnToPrompt
                } else {
                    let sid = row.session_id.clone();
                    self.focused = false;
                    PanelAction::Inspect(sid)
                }
            }
            (KeyCode::Char('x'), KeyModifiers::NONE) => {
                let row = &self.rows[self.selected];
                if !row.is_main
                    && matches!(
                        row.status,
                        AgentRowStatus::Running | AgentRowStatus::WaitingApproval
                    )
                {
                    PanelAction::Stop(row.id.clone())
                } else {
                    PanelAction::None
                }
            }
            _ => PanelAction::None,
        }
    }

    /// Render the visible agent rows for `Screen::draw`, capped to `max_rows`.
    pub fn render_lines(&self, width: usize, max_rows: usize) -> Vec<String> {
        if self.rows.is_empty() || max_rows == 0 {
            return Vec::new();
        }
        let visible = self.rows.len().min(max_rows);
        let start = self.selected.saturating_sub(visible.saturating_sub(1));
        let subagent_total = self.rows.iter().filter(|r| !r.is_main).count();
        let mut subagent_seen = self.rows.iter().take(start).filter(|r| !r.is_main).count();

        let mut out = Vec::with_capacity(visible);
        for (offset, row) in self.rows.iter().skip(start).take(visible).enumerate() {
            let idx = start + offset;
            let is_selected = self.focused && idx == self.selected;
            let prefix = if row.is_main {
                "● "
            } else {
                subagent_seen += 1;
                if subagent_seen == subagent_total {
                    "└─ "
                } else {
                    "├─ "
                }
            };
            let plain = format_row_plain(prefix, row);
            let clipped = clip_width(&safe(&plain), width);
            let styled = if is_selected {
                let pad =
                    width.saturating_sub(unicode_width::UnicodeWidthStr::width(clipped.as_str()));
                theme::selected(&format!("{clipped}{}", " ".repeat(pad)))
            } else {
                match row.status {
                    AgentRowStatus::WaitingApproval => theme::warning(&clipped),
                    AgentRowStatus::Failed | AgentRowStatus::Stopped => theme::danger(&clipped),
                    AgentRowStatus::Running => theme::accent(&clipped),
                    AgentRowStatus::Idle => theme::muted(&clipped),
                }
            };
            out.push(format!("  {styled}"));
        }
        out
    }
}

pub fn format_row_plain(prefix: &str, row: &AgentRow) -> String {
    let icon = match row.status {
        AgentRowStatus::Idle => "",
        AgentRowStatus::Running => "◐ ",
        AgentRowStatus::WaitingApproval => "◇ ",
        AgentRowStatus::Failed => "✗ ",
        AgentRowStatus::Stopped => "■ ",
    };
    let mut parts = Vec::new();
    if !row.activity.is_empty() {
        parts.push(row.activity.clone());
    }
    if !row.is_main {
        parts.push(format!(
            "{} {}",
            row.actions,
            if row.actions == 1 {
                "action"
            } else {
                "actions"
            }
        ));
    }
    if let Some(ctx) = format_context(row.context_used, row.context_window) {
        parts.push(ctx);
    }
    if !row.is_main && row.elapsed_ms > 0 {
        parts.push(format_elapsed(row.elapsed_ms));
    }
    if parts.is_empty() {
        format!("{prefix}{icon}{}", row.description)
    } else {
        format!("{prefix}{icon}{} · {}", row.description, parts.join(" · "))
    }
}

pub fn format_context(used: usize, window: Option<usize>) -> Option<String> {
    match (used, window) {
        (0, None) => None,
        (u, Some(w)) if w > 0 => Some(format!("{}/{}", compact_tokens(u), compact_tokens(w))),
        (u, _) if u > 0 => Some(compact_tokens(u)),
        _ => None,
    }
}

pub fn compact_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        if k >= 10.0 {
            format!("{}k", k.round() as usize)
        } else {
            format!("{k:.1}k")
        }
    } else {
        n.to_string()
    }
}

pub fn format_elapsed(ms: u64) -> String {
    let secs = ms / 1000;
    if secs < 60 {
        format!("{secs}s")
    } else {
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

fn clip_width(text: &str, width: usize) -> String {
    if unicode_width::UnicodeWidthStr::width(text) <= width {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut used = 0;
    let limit = width.saturating_sub(1);
    for ch in text.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > limit {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_rows() -> Vec<AgentRow> {
        vec![
            AgentRow {
                id: "main".into(),
                session_id: "main-sess".into(),
                description: "Main session".into(),
                activity: "idle".into(),
                actions: 0,
                context_used: 12_000,
                context_window: Some(64_000),
                elapsed_ms: 0,
                status: AgentRowStatus::Idle,
                is_main: true,
            },
            AgentRow {
                id: "c1".into(),
                session_id: "child-1".into(),
                description: "Explore auth".into(),
                activity: "read_file src/auth.rs".into(),
                actions: 5,
                context_used: 18_400,
                context_window: Some(64_000),
                elapsed_ms: 72_000,
                status: AgentRowStatus::Running,
                is_main: false,
            },
        ]
    }

    #[test]
    fn formatting_includes_context_actions_and_elapsed() {
        let rows = sample_rows();
        let line = format_row_plain("└─ ", &rows[1]);
        assert!(line.contains("Explore auth"));
        assert!(line.contains("read_file src/auth.rs"));
        assert!(line.contains("5 actions"));
        assert!(line.contains("18k/64k"));
        assert!(line.contains("1m 12s"));
    }

    #[test]
    fn panel_navigation_inspects_stops_and_returns_to_prompt() {
        let mut panel = AgentPanel::default();
        panel.update(sample_rows());
        panel.focus_first_subagent();
        assert!(panel.focused);
        assert_eq!(panel.selected, 1);

        assert_eq!(
            panel.handle_key(KeyCode::Char('x'), KeyModifiers::NONE),
            PanelAction::Stop("c1".into())
        );
        assert_eq!(
            panel.handle_key(KeyCode::Enter, KeyModifiers::NONE),
            PanelAction::Inspect("child-1".into())
        );
        assert!(!panel.focused);

        panel.focus_first_subagent();
        assert_eq!(
            panel.handle_key(KeyCode::Up, KeyModifiers::NONE),
            PanelAction::None
        );
        assert_eq!(panel.selected, 0);
        assert_eq!(
            panel.handle_key(KeyCode::Up, KeyModifiers::NONE),
            PanelAction::ReturnToPrompt
        );
        assert!(!panel.focused);
    }
}
