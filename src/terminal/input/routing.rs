//! The interactive `/routing` screen, built on [`super::menu`]: every role,
//! stall escalation and the review cycles on one screen that stays open while
//! the user changes them.
//!
//! A pure view: it shows the routing the caller hands it and returns what the
//! user asked for as a [`Command`]. The caller makes the change (opening the
//! model picker for a role, writing the override, saving) and draws the screen
//! again from the router's own table, so what is shown is what a run would do.
use super::menu::{self, Row, Value, View};
use builder_config::MAX_REVIEW_CYCLES_LIMIT;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io;

/// The profile and model a role's target resolves to, and its endpoint.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Resolved {
    pub profile: String,
    pub model: String,
    pub base_url: String,
}

/// One role as the router sees it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoleLine {
    pub role: String,
    /// The target as written (`model`, `profile/model` or `profile/`), if set.
    pub target: Option<String>,
    pub resolved: Option<Resolved>,
    /// Why the session would not adopt this target, if it would not.
    pub refusal: Option<String>,
    /// Set in this session rather than read from config.toml.
    pub session: bool,
    /// Number of tuned per-model settings on the resolved target, if any.
    pub tuned_count: usize,
    /// Concise summary of the resolved target's tuned settings, if any.
    pub tuned: Option<String>,
}

/// The session's routing, as the screen shows it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RoutingView {
    /// The session's profile, whose routing this is.
    pub profile: String,
    pub roles: Vec<RoleLine>,
    /// Ordered `profile/model` list saved in `config.toml` (`review_panel`)
    /// for sequential multi-model `/review`.
    pub review_panel: Vec<String>,
    pub stall: bool,
    pub stall_session: bool,
    pub cycles: u8,
    pub cycles_session: bool,
    /// Routing values set in this session: what save writes and reset drops.
    pub session_changes: usize,
}

/// What the user asked for. The screen changes nothing itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Choose the role's target from the model menu.
    Choose(String),
    /// Open the per-model settings editor for the role's target.
    Tune(String),
    Unset(String),
    /// Open the multi-select picker to configure `review_panel` in run order.
    ChoosePanel,
    /// Clear the saved `review_panel` list.
    ClearPanel,
    Stall(bool),
    Cycles(u8),
    Save,
    Reset,
    Done,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Role(usize),
    ReviewPanel,
    Stall,
    Cycles,
    Save,
    Reset,
    Done,
}

fn entries(view: &RoutingView) -> Vec<Entry> {
    (0..view.roles.len())
        .map(Entry::Role)
        .chain([
            Entry::ReviewPanel,
            Entry::Stall,
            Entry::Cycles,
            Entry::Save,
            Entry::Reset,
            Entry::Done,
        ])
        .collect()
}

/// A role's menu label, what it routes, and what happens while it is unset.
fn describe(role: &str) -> (&str, &str, &str) {
    match role {
        "planner" => ("Planner", "Plan mode.", "Unset: uses the session model."),
        "implementer" => (
            "Implementer",
            "Implementation and review fixes.",
            "Unset: uses the session model.",
        ),
        "reviewer" => (
            "Reviewer",
            "/escalate, stall escalation, auto-reviews, and single-model /review.",
            "Unset: /escalate requires a profile name.",
        ),
        "small" => (
            "Small (utility)",
            "Compaction and memory extraction.",
            "Unset: uses the session model.",
        ),
        other => (other, "", ""),
    }
}

/// The role's name as a sentence starts it.
pub fn role_label(role: &str) -> &str {
    describe(role).0
}

const SESSION: &str = " [session]";

fn plural(count: usize) -> &'static str {
    if count == 1 { "" } else { "s" }
}

fn role_value(line: &RoleLine) -> Value {
    let marker = if line.session { SESSION } else { "" };
    let tuned = if line.tuned_count > 0 {
        format!(" · tuned ({})", line.tuned_count)
    } else {
        String::new()
    };
    let Some(target) = &line.target else {
        return Value::Text(format!("unset{tuned}{marker}"));
    };
    match (&line.resolved, &line.refusal) {
        (Some(resolved), None) => Value::Number(format!(
            "{} · {}{tuned}{marker}",
            resolved.profile, resolved.model
        )),
        (Some(resolved), Some(_)) => Value::Text(format!(
            "{} · {} · refused{marker}",
            resolved.profile, resolved.model
        )),
        (None, _) => Value::Text(format!("{target} · unresolved{marker}")),
    }
}

/// The screen's selection and footer note. The routing itself is passed in
/// on every call, so the screen can never show a stale copy of it.
#[derive(Debug, Default)]
pub struct RoutingMenu {
    selected: usize,
    scroll: usize,
    note: String,
    alert: bool,
}

impl RoutingMenu {
    /// Show `note` in the footer until the selection moves: what the last
    /// command did, or why it failed when `alert` is set.
    pub fn report(&mut self, note: impl Into<String>, alert: bool) {
        self.note = note.into();
        self.alert = alert;
    }

    /// Draw the screen with `note` while the caller waits on something, such
    /// as a server listing its models. The caller holds the [`menu::Screen`].
    pub fn busy(&mut self, view: &RoutingView, note: &str) -> io::Result<()> {
        self.report(note, false);
        self.draw(view)
    }

    /// Draw the screen and read keys until the user asks for a [`Command`].
    /// The caller holds the [`menu::Screen`] across calls, so the screen stays
    /// up while the caller acts on each command.
    pub fn next(&mut self, view: &RoutingView) -> io::Result<Command> {
        loop {
            self.draw(view)?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if let Some(command) = self.key(key, view) {
                return Ok(command);
            }
        }
    }

    fn entry(&self, view: &RoutingView) -> Entry {
        let entries = entries(view);
        entries[self.selected.min(entries.len() - 1)]
    }

    fn draw(&mut self, view: &RoutingView) -> io::Result<()> {
        let (rows, selected) = self.rows(view);
        let (note, alert) = self.detail(view);
        let title = format!("Role routing · {}", view.profile);
        menu::draw(
            &View {
                title: &title,
                subtitle: &subtitle(view),
                note: &note,
                alert,
                hint: hint(self.entry(view)),
                rows: &rows,
                selected,
            },
            &mut self.scroll,
        )
    }

    /// The menu rows, and the index of the highlighted one.
    fn rows(&self, view: &RoutingView) -> (Vec<Row>, usize) {
        let current = self.entry(view);
        let mut rows = Vec::new();
        let mut selected = 0;
        let mut push = |rows: &mut Vec<Row>, entry: Entry, row: Row| {
            if entry == current {
                selected = rows.len();
            }
            rows.push(row);
        };
        rows.push(menu::heading("Roles"));
        for (index, line) in view.roles.iter().enumerate() {
            let label = role_label(&line.role);
            push(
                &mut rows,
                Entry::Role(index),
                menu::item(label, role_value(line)),
            );
        }
        rows.push(menu::heading("Review"));
        let panel_value = if view.review_panel.is_empty() {
            Value::Text("unset".into())
        } else {
            Value::Number(format_panel_summary(&view.review_panel, &view.profile))
        };
        push(
            &mut rows,
            Entry::ReviewPanel,
            menu::item("Review panel", panel_value),
        );
        let stall = match (view.stall, view.stall_session) {
            (on, true) => Value::Text(format!("{}{SESSION}", if on { "On" } else { "Off" })),
            (true, false) => Value::On,
            (false, false) => Value::Off,
        };
        push(
            &mut rows,
            Entry::Stall,
            menu::item("Escalate on stall", stall),
        );
        let cycles = if view.cycles_session {
            Value::Text(format!("{}{SESSION}", view.cycles))
        } else {
            Value::Number(view.cycles.to_string())
        };
        push(
            &mut rows,
            Entry::Cycles,
            menu::item("Max review cycles", cycles),
        );
        rows.push(menu::heading("Apply"));
        let save = match view.session_changes {
            0 => Value::Action,
            n => Value::Text(format!("{n} session change{}", plural(n))),
        };
        push(
            &mut rows,
            Entry::Save,
            menu::item("Save to config.toml", save),
        );
        push(
            &mut rows,
            Entry::Reset,
            menu::item("Reset to config.toml", Value::Action),
        );
        push(&mut rows, Entry::Done, menu::item("Done", Value::Action));
        (rows, selected)
    }

    /// The footer: the last command's report, or what the highlighted row
    /// is. A refused role always alerts.
    fn detail(&self, view: &RoutingView) -> (String, bool) {
        if !self.note.is_empty() {
            return (self.note.clone(), self.alert);
        }
        let n = view.session_changes;
        let text = match self.entry(view) {
            Entry::Role(index) => {
                let line = &view.roles[index];
                let (_, routes, unset) = describe(&line.role);
                if let Some(reason) = &line.refusal {
                    return (format!("Refused: {reason}"), true);
                }
                match (&line.target, &line.resolved) {
                    (None, _) => match &line.tuned {
                        Some(summary) => format!("{routes} {unset} Tuned: {summary}."),
                        None => format!("{routes} {unset}"),
                    },
                    (Some(_), Some(resolved)) => match &line.tuned {
                        Some(summary) => format!(
                            "{} on '{}' · tuned: {summary}.",
                            resolved.model, resolved.profile
                        ),
                        None => format!(
                            "{} on '{}' @ {}. {routes}",
                            resolved.model, resolved.profile, resolved.base_url
                        ),
                    },
                    (Some(target), None) => format!("{target} does not resolve. {routes}"),
                }
            }
            Entry::ReviewPanel => {
                if view.review_panel.is_empty() {
                    "Ordered models for /review (runs sequentially on fresh contexts). Unset: uses Reviewer.".into()
                } else {
                    format!(
                        "Runs in order on /review: {}. Saved in config.toml.",
                        view.review_panel.join(" → ")
                    )
                }
            }
            Entry::Stall => "Escalate to reviewer on repeated stalls.".into(),
            Entry::Cycles => format!(
                "Max implement/review cycles for /plan execute --auto (1–{MAX_REVIEW_CYCLES_LIMIT})."
            ),
            Entry::Save if n > 0 => format!(
                "Save {n} routing change{} to '{}' in config.toml.",
                plural(n),
                view.profile
            ),
            Entry::Save => "No session changes to save.".into(),
            Entry::Reset if n > 0 => format!(
                "Drop {n} routing change{} and revert to config.toml.",
                plural(n)
            ),
            Entry::Reset => "No session changes to reset.".into(),
            Entry::Done => "Close (changes apply now; save to keep in config.toml).".into(),
        };
        (text, false)
    }

    fn step(&mut self, delta: isize, view: &RoutingView) {
        let len = entries(view).len();
        self.selected = (self.selected.min(len - 1) + len).saturating_add_signed(delta) % len;
        self.report("", false);
    }

    fn select(&mut self, entry: Entry, view: &RoutingView) {
        if let Some(index) = entries(view).iter().position(|e| *e == entry) {
            self.selected = index;
            self.report("", false);
        }
    }

    /// Act on one key: move the highlight, or return the user's request.
    pub fn key(&mut self, key: KeyEvent, view: &RoutingView) -> Option<Command> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd'))
        {
            return Some(Command::Done);
        }
        // The letter keys are bare: Ctrl+R or Alt+S is not a reset or a save.
        if matches!(key.code, KeyCode::Char(_))
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return None;
        }
        let entry = self.entry(view);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => Some(Command::Done),
            KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => {
                self.step(-1, view);
                None
            }
            KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => {
                self.step(1, view);
                None
            }
            KeyCode::Home => {
                self.select(Entry::Role(0), view);
                None
            }
            KeyCode::End => {
                self.select(Entry::Done, view);
                None
            }
            KeyCode::Char(c @ '1'..='9') => {
                let index = c as usize - '1' as usize;
                if index < view.roles.len() {
                    self.select(Entry::Role(index), view);
                }
                None
            }
            KeyCode::Char('s') => Some(Command::Save),
            KeyCode::Char('r') => Some(Command::Reset),
            KeyCode::Char('t' | 'e') => match entry {
                Entry::Role(index) => Some(Command::Tune(view.roles[index].role.clone())),
                _ => None,
            },
            KeyCode::Char('u') | KeyCode::Backspace | KeyCode::Delete => self.unset(entry, view),
            KeyCode::Left | KeyCode::Char('h' | '-') => self.adjust(entry, -1, view),
            KeyCode::Right | KeyCode::Char('l' | '+' | '=') => self.adjust(entry, 1, view),
            KeyCode::Enter | KeyCode::Char(' ') => Some(match entry {
                Entry::Role(index) => Command::Choose(view.roles[index].role.clone()),
                Entry::ReviewPanel => Command::ChoosePanel,
                Entry::Stall => Command::Stall(!view.stall),
                Entry::Cycles => Command::Cycles(view.cycles % MAX_REVIEW_CYCLES_LIMIT + 1),
                Entry::Save => Command::Save,
                Entry::Reset => Command::Reset,
                Entry::Done => Command::Done,
            }),
            _ => None,
        }
    }

    fn unset(&mut self, entry: Entry, view: &RoutingView) -> Option<Command> {
        match entry {
            Entry::Role(index) => {
                let line = &view.roles[index];
                if line.target.is_none() {
                    self.report(format!("{} is not routed.", role_label(&line.role)), false);
                    return None;
                }
                Some(Command::Unset(line.role.clone()))
            }
            Entry::ReviewPanel => {
                if view.review_panel.is_empty() {
                    self.report("Review panel is unset.", false);
                    return None;
                }
                Some(Command::ClearPanel)
            }
            _ => None,
        }
    }

    fn adjust(&mut self, entry: Entry, delta: i8, view: &RoutingView) -> Option<Command> {
        match entry {
            Entry::ReviewPanel if delta > 0 => Some(Command::ChoosePanel),
            Entry::Stall => ((delta > 0) != view.stall).then_some(Command::Stall(delta > 0)),
            Entry::Cycles => {
                let next = view
                    .cycles
                    .saturating_add_signed(delta)
                    .clamp(1, MAX_REVIEW_CYCLES_LIMIT);
                if next == view.cycles {
                    self.report(
                        format!("Review cycles run from 1 to {MAX_REVIEW_CYCLES_LIMIT}."),
                        false,
                    );
                    return None;
                }
                Some(Command::Cycles(next))
            }
            Entry::Role(index) if delta > 0 => {
                Some(Command::Choose(view.roles[index].role.clone()))
            }
            _ => None,
        }
    }
}

fn format_panel_summary(entries: &[String], home_profile: &str) -> String {
    let labels: Vec<&str> = entries
        .iter()
        .map(|entry| {
            entry
                .split_once('/')
                .and_then(|(profile, model)| (profile == home_profile).then_some(model))
                .unwrap_or(entry.as_str())
        })
        .collect();
    labels.join(" → ")
}

fn subtitle(view: &RoutingView) -> String {
    match view.session_changes {
        0 => "as in config.toml".into(),
        n => format!("{n} session change{} · s saves", plural(n)),
    }
}

fn hint(entry: Entry) -> &'static str {
    match entry {
        Entry::Role(_) => "↑↓ move · enter choose · t tune · u unset · s save · r reset · esc done",
        Entry::ReviewPanel => "↑↓ move · enter pick models · u clear · esc done",
        Entry::Stall => "↑↓ move · space toggle · s save · r reset · esc done",
        Entry::Cycles => "↑↓ move · ←→ change · s save · r reset · esc done",
        Entry::Save | Entry::Reset | Entry::Done => "↑↓ move · enter select · esc done",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn view() -> RoutingView {
        let line = |role: &str| RoleLine {
            role: role.into(),
            ..RoleLine::default()
        };
        RoutingView {
            profile: "local".into(),
            roles: vec![
                line("planner"),
                line("implementer"),
                RoleLine {
                    target: Some("cloud/".into()),
                    resolved: Some(Resolved {
                        profile: "cloud".into(),
                        model: "big".into(),
                        base_url: "https://cloud.example/v1".into(),
                    }),
                    session: true,
                    ..line("reviewer")
                },
                line("small"),
            ],
            review_panel: Vec::new(),
            stall: false,
            stall_session: false,
            cycles: 3,
            cycles_session: false,
            session_changes: 1,
        }
    }

    fn plain(value: &Value) -> String {
        match value {
            Value::On => "On".into(),
            Value::Off => "Off".into(),
            Value::Number(text) | Value::Text(text) => text.clone(),
            Value::Action => String::new(),
        }
    }

    fn labels(menu: &RoutingMenu, view: &RoutingView) -> Vec<String> {
        menu.rows(view)
            .0
            .iter()
            .map(|row| match row {
                Row::Heading(title) => format!("# {title}"),
                Row::Item { label, value } => format!("{label}: {}", plain(value)),
            })
            .collect()
    }

    #[test]
    fn every_role_and_setting_is_on_one_screen() {
        let view = view();
        let menu = RoutingMenu::default();
        assert_eq!(
            labels(&menu, &view),
            [
                "# Roles",
                "Planner: unset",
                "Implementer: unset",
                "Reviewer: cloud · big [session]",
                "Small (utility): unset",
                "# Review",
                "Review panel: unset",
                "Escalate on stall: Off",
                "Max review cycles: 3",
                "# Apply",
                "Save to config.toml: 1 session change",
                "Reset to config.toml: ",
                "Done: ",
            ]
        );
        // The highlight starts on the first role, under its heading.
        assert_eq!(menu.rows(&view).1, 1);
    }

    #[test]
    fn enter_on_a_role_asks_for_its_model_and_digits_jump_to_a_role() {
        let view = view();
        let mut menu = RoutingMenu::default();
        assert_eq!(
            menu.key(key(KeyCode::Enter), &view),
            Some(Command::Choose("planner".into()))
        );
        assert_eq!(menu.key(key(KeyCode::Char('3')), &view), None);
        assert_eq!(
            menu.key(key(KeyCode::Char(' ')), &view),
            Some(Command::Choose("reviewer".into()))
        );
        assert_eq!(
            menu.key(key(KeyCode::Right), &view),
            Some(Command::Choose("reviewer".into()))
        );
        assert_eq!(
            menu.key(key(KeyCode::Char('u')), &view),
            Some(Command::Unset("reviewer".into()))
        );
        // An unset role is not unset again; the footer says why nothing happened.
        menu.key(key(KeyCode::Up), &view);
        assert_eq!(menu.key(key(KeyCode::Char('u')), &view), None);
        assert_eq!(menu.detail(&view).0, "Implementer is not routed.");
        // Moving clears the report.
        menu.key(key(KeyCode::Down), &view);
        assert!(menu.detail(&view).0.contains("big on 'cloud'"));
    }

    #[test]
    fn stall_toggles_and_cycles_step_within_their_bounds() {
        let mut view = view();
        let mut menu = RoutingMenu::default();
        // 4 roles -> ReviewPanel -> Stall
        for _ in 0..5 {
            menu.key(key(KeyCode::Down), &view);
        }
        assert_eq!(
            menu.key(key(KeyCode::Enter), &view),
            Some(Command::Stall(true))
        );
        assert_eq!(menu.key(key(KeyCode::Left), &view), None, "already off");
        assert_eq!(
            menu.key(key(KeyCode::Right), &view),
            Some(Command::Stall(true))
        );
        menu.key(key(KeyCode::Down), &view);
        assert_eq!(
            menu.key(key(KeyCode::Right), &view),
            Some(Command::Cycles(4))
        );
        assert_eq!(
            menu.key(key(KeyCode::Left), &view),
            Some(Command::Cycles(2))
        );
        view.cycles = 1;
        assert_eq!(menu.key(key(KeyCode::Left), &view), None);
        assert!(menu.detail(&view).0.contains("1 to 10"));
        view.cycles = MAX_REVIEW_CYCLES_LIMIT;
        assert_eq!(menu.key(key(KeyCode::Right), &view), None);
        // Enter steps forward and wraps.
        assert_eq!(
            menu.key(key(KeyCode::Enter), &view),
            Some(Command::Cycles(1))
        );
    }

    #[test]
    fn save_reset_and_leaving_are_one_key_from_anywhere() {
        let view = view();
        let mut menu = RoutingMenu::default();
        assert_eq!(
            menu.key(key(KeyCode::Char('s')), &view),
            Some(Command::Save)
        );
        assert_eq!(
            menu.key(key(KeyCode::Char('r')), &view),
            Some(Command::Reset)
        );
        assert_eq!(menu.key(key(KeyCode::Esc), &view), Some(Command::Done));
        assert_eq!(
            menu.key(
                KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
                &view
            ),
            Some(Command::Done)
        );
        // Only the bare letters act: Ctrl+R, Ctrl+S, Alt+U and Ctrl+Q do nothing.
        for (c, modifiers) in [
            ('r', KeyModifiers::CONTROL),
            ('s', KeyModifiers::CONTROL),
            ('u', KeyModifiers::ALT),
            ('q', KeyModifiers::CONTROL),
        ] {
            assert_eq!(
                menu.key(KeyEvent::new(KeyCode::Char(c), modifiers), &view),
                None
            );
        }
        // Shift is how `+` is typed, not a modifier to refuse: on a role it
        // opens the model menu, as → does.
        assert_eq!(
            menu.key(
                KeyEvent::new(KeyCode::Char('+'), KeyModifiers::SHIFT),
                &view
            ),
            Some(Command::Choose("planner".into()))
        );
        // The list wraps both ways, and End lands on Done.
        menu.key(key(KeyCode::Up), &view);
        assert_eq!(menu.key(key(KeyCode::Enter), &view), Some(Command::Done));
        menu.key(key(KeyCode::Home), &view);
        menu.key(key(KeyCode::End), &view);
        assert_eq!(menu.key(key(KeyCode::Enter), &view), Some(Command::Done));
    }

    #[test]
    fn a_refused_target_alerts_and_says_why() {
        let mut view = view();
        view.roles[0] = RoleLine {
            role: "planner".into(),
            target: Some("ghost/".into()),
            refusal: Some("profile 'ghost' does not exist".into()),
            session: true,
            ..RoleLine::default()
        };
        let menu = RoutingMenu::default();
        assert_eq!(
            labels(&menu, &view)[1],
            "Planner: ghost/ · unresolved [session]"
        );
        let (note, alert) = menu.detail(&view);
        assert!(alert && note.contains("ghost"), "{note}");
    }

    #[test]
    fn t_key_opens_model_settings_for_the_selected_role_and_badges_tuned_roles() {
        let mut v = view();
        v.roles[2].tuned_count = 3;
        v.roles[2].tuned = Some("effort=high · history=strip · budget=2560".into());

        let mut menu = RoutingMenu::default();
        menu.key(key(KeyCode::Char('3')), &v);
        assert_eq!(
            menu.key(key(KeyCode::Char('t')), &v),
            Some(Command::Tune("reviewer".into()))
        );
        assert_eq!(
            menu.key(key(KeyCode::Char('e')), &v),
            Some(Command::Tune("reviewer".into()))
        );

        let (rows, selected) = menu.rows(&v);
        let Row::Item { value, .. } = &rows[selected] else {
            panic!("selected row must be an item");
        };
        assert!(plain(value).contains("tuned (3)"), "{}", plain(value));
        let (detail, alert) = menu.detail(&v);
        assert!(!alert);
        assert!(
            detail.contains("effort=high · history=strip · budget=2560"),
            "{detail}"
        );

        menu.select(Entry::Stall, &v);
        assert_eq!(menu.key(key(KeyCode::Char('t')), &v), None);
    }

    #[test]
    fn review_panel_row_renders_ordered_models_and_supports_choose_and_clear() {
        let mut v = view();
        v.review_panel = vec![
            "local/muse-glimmer".into(),
            "local/nemotron".into(),
            "cloud/qwen-27b".into(),
        ];
        let mut menu = RoutingMenu::default();
        menu.select(Entry::ReviewPanel, &v);
        let (rows, selected) = menu.rows(&v);
        let Row::Item { label, value } = &rows[selected] else {
            panic!("selected row must be Review panel");
        };
        assert_eq!(label, "Review panel");
        assert_eq!(plain(value), "muse-glimmer → nemotron → cloud/qwen-27b");
        assert_eq!(
            menu.key(key(KeyCode::Enter), &v),
            Some(Command::ChoosePanel)
        );
        assert_eq!(
            menu.key(key(KeyCode::Right), &v),
            Some(Command::ChoosePanel)
        );
        assert_eq!(
            menu.key(key(KeyCode::Char('u')), &v),
            Some(Command::ClearPanel)
        );
        v.review_panel.clear();
        assert_eq!(menu.key(key(KeyCode::Char('u')), &v), None);
        assert_eq!(menu.detail(&v).0, "Review panel is unset.");
    }
}
