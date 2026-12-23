//! Interactive pipeline settings. Storage and live agent updates stay in the app.
use super::menu::{self, Screen, Value, View};
use crate::terminal::ui::safe;
use builder_config::PipelineSettings;
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io::{self, Write};

/// Setting key, menu label, footer description, and section heading. Entries are
/// grouped by section in display order; the menu inserts a heading on each change.
type Field = (&'static str, &'static str, &'static str, &'static str);

const FIELDS: &[Field] = &[
    (
        "enabled",
        "Research pipeline",
        "Turn the structured research workflow on or off.",
        "Research workflow",
    ),
    (
        "guidance",
        "Workflow suggestions",
        "Suggest next research steps automatically.",
        "Research workflow",
    ),
    (
        "planning",
        "Acceptance plans",
        "Write down success criteria before coding.",
        "Research workflow",
    ),
    (
        "hypotheses",
        "Hypotheses",
        "Track theories and tests to prove or disprove them.",
        "Research workflow",
    ),
    (
        "verification",
        "Verification",
        "Run checks and track whether files changed since.",
        "Research workflow",
    ),
    (
        "candidates",
        "Candidate fixes",
        "Test alternative fixes before applying one (still asks for approval).",
        "Research workflow",
    ),
    (
        "review",
        "Independent review",
        "Review check coverage before marking work verified.",
        "Research workflow",
    ),
    (
        "completion_gate",
        "Completion checks",
        "Require a verified result before finishing a planned task.",
        "Research workflow",
    ),
    (
        "turn_completion_gate",
        "Turn completion gate",
        "Check todos and edited files before finishing a turn (off by default).",
        "Research workflow",
    ),
    (
        "analysis",
        "Source analysis",
        "Run focused side analyses on selected code excerpts.",
        "Research workflow",
    ),
    (
        "phase_routing",
        "Phase-based tool schemas",
        "Show only the research tools needed for the current step.",
        "Research workflow",
    ),
    (
        "code_index",
        "Code index",
        "Index this workspace for faster code search.",
        "Code intelligence",
    ),
    (
        "code_index_background",
        "Background indexing",
        "Refresh the code index while the prompt is idle.",
        "Code intelligence",
    ),
    (
        "code_index_watch",
        "Watch code changes",
        "Watch files for edits to update the index right away.",
        "Code intelligence",
    ),
    (
        "code_index_semantic",
        "Semantic code retrieval",
        "Search code by meaning using embeddings (falls back to keyword search).",
        "Code intelligence",
    ),
    (
        "code_index_auto_context",
        "Automatic code context",
        "Attach relevant code snippets to new prompts automatically.",
        "Code intelligence",
    ),
    (
        "code_index_telemetry",
        "Retrieval telemetry",
        "Record search queries, result paths and timing locally (never code or responses).",
        "Code intelligence",
    ),
    (
        "code_history",
        "Repository history",
        "Use recent git commits to rank related files higher.",
        "Code intelligence",
    ),
    (
        "observations",
        "Contract observations",
        "Track file versions and JSON fields during research.",
        "Code intelligence",
    ),
    (
        "symbols",
        "Source navigation",
        "Find symbol definitions and references in code.",
        "Code intelligence",
    ),
    (
        "semantic",
        "Language servers",
        "Use language servers (LSP) for navigation and diagnostics.",
        "Code intelligence",
    ),
    (
        "procedures",
        "Learned procedures",
        "Save and reuse multi-step procedures (requires memory enabled).",
        "Memory and history",
    ),
    (
        "auto_recall",
        "Automatic recall",
        "Include matching procedures automatically when memory is on.",
        "Memory and history",
    ),
    (
        "history",
        "History retrieval",
        "Search older archived messages from this session.",
        "Memory and history",
    ),
    (
        "todos",
        "Todo board",
        "Let the agent track multi-step work on a visible todo list.",
        "Agent",
    ),
    (
        "subagents",
        "Subagents",
        "Let the agent delegate read-only research to subagents.",
        "Agent",
    ),
    (
        "parallel_tools",
        "Parallel read-only tools",
        "Run up to 1–32 read-only tools at once (1 = one at a time).",
        "Agent",
    ),
    (
        "subagent_parallel",
        "Concurrent subagents",
        "Max subagents running at once: 0 = auto (fallback 3), or 1–8.",
        "Agent",
    ),
    (
        "progress_check_calls",
        "Stall escalation after calls",
        "Tool calls without progress before stall escalation triggers (1–1000).",
        "Loop guards",
    ),
    (
        "failure_check_calls",
        "Failure check after calls",
        "Consecutive tool failures before recovery hints appear (1–100).",
        "Loop guards",
    ),
    (
        "identical_shell_calls",
        "Identical shell calls",
        "Times the exact same shell command can repeat before rejection (1–100).",
        "Loop guards",
    ),
    (
        "tool_calls_per_response",
        "Tool calls per response",
        "Max tool calls allowed in a single model response (1–128).",
        "Loop guards",
    ),
    (
        "completion_retries",
        "Completion retries",
        "Retry attempts when a completion check fails (0–8).",
        "Research budgets",
    ),
    (
        "analysis_artifacts",
        "Analysis excerpts",
        "Max code excerpts per analysis call (1–4).",
        "Research budgets",
    ),
    (
        "analysis_timeout_secs",
        "Analysis silence limit (seconds)",
        "Seconds an analysis or review call can stay silent before timing out (1–120).",
        "Research budgets",
    ),
    (
        "analysis_output_tokens",
        "Analysis output (tokens)",
        "Max output tokens per analysis or review call (256–8192).",
        "Research budgets",
    ),
    (
        "command_timeout_secs",
        "Command time cap (seconds)",
        "Max seconds a command may run (0 = no limit).",
        "Research budgets",
    ),
    (
        "semantic_timeout_secs",
        "Language-server timeout (seconds)",
        "Max seconds for an LSP session (1–120).",
        "Research budgets",
    ),
    (
        "diagnostic_wait_secs",
        "Diagnostic wait (seconds)",
        "Seconds to wait for LSP diagnostics (1–120).",
        "Research budgets",
    ),
    (
        "code_index_max_files",
        "Index files",
        "Max source files to index (1–50000).",
        "Code index budgets",
    ),
    (
        "code_index_max_file_bytes",
        "Index file size (bytes)",
        "Skip files larger than this size (1024–2097152 bytes).",
        "Code index budgets",
    ),
    (
        "code_index_max_bytes",
        "Index total size (bytes)",
        "Max total source bytes to index (1024–268435456).",
        "Code index budgets",
    ),
    (
        "code_index_max_chunks",
        "Index chunks",
        "Max code chunks to index (1–100000).",
        "Code index budgets",
    ),
    (
        "code_index_refresh_secs",
        "Index refresh (seconds)",
        "Seconds between fallback index scans (1–3600).",
        "Code index budgets",
    ),
    (
        "code_index_debounce_ms",
        "Index debounce (milliseconds)",
        "Delay to batch rapid file edits before re-indexing (50–10000 ms).",
        "Code index budgets",
    ),
    (
        "code_index_embedding_timeout_secs",
        "Code embedding timeout (seconds)",
        "Timeout per code-embedding batch in seconds (1–600).",
        "Code index budgets",
    ),
    (
        "code_index_embedding_batch",
        "Code embedding batch size",
        "Code chunks embedded per idle batch (1–128).",
        "Code index budgets",
    ),
    (
        "code_search_results",
        "Code search results",
        "Code snippets returned per search (1–20).",
        "Code retrieval",
    ),
    (
        "code_index_lexical_candidates",
        "Lexical candidate pool",
        "Keyword matches ranked per search (1–500).",
        "Code retrieval",
    ),
    (
        "code_index_exact_candidates",
        "Exact candidate pool",
        "Exact symbol matches ranked per search (1–500).",
        "Code retrieval",
    ),
    (
        "code_index_dense_candidates",
        "Semantic candidate pool",
        "Semantic matches ranked per search (1–500).",
        "Code retrieval",
    ),
    (
        "code_index_history_results",
        "History candidate pool",
        "Git history matches used for ranking (1–100).",
        "Code retrieval",
    ),
    (
        "code_index_chunks_per_file",
        "Chunks per result file",
        "Max snippets from one file per search (1–8).",
        "Code retrieval",
    ),
    (
        "code_index_auto_candidates",
        "Automatic candidate pool",
        "Matches checked for automatic code context (1–200).",
        "Code retrieval",
    ),
    (
        "code_index_auto_files",
        "Automatic context files",
        "Max files auto-attached to a prompt (1–12).",
        "Code retrieval",
    ),
    (
        "code_index_min_similarity_percent",
        "Minimum semantic score (%)",
        "Minimum similarity score for semantic code matches (0–100%).",
        "Code retrieval",
    ),
    (
        "code_index_graph_hops",
        "Symbol graph hops",
        "Symbol-reference follow hops per search (0–3).",
        "Code retrieval",
    ),
    (
        "code_index_graph_symbols",
        "Graph symbols per hop",
        "Max symbols expanded per hop (1–32).",
        "Code retrieval",
    ),
    (
        "code_index_graph_candidates",
        "Graph candidates per hop",
        "Max symbol matches checked per hop (1–200).",
        "Code retrieval",
    ),
    (
        "code_history_commits",
        "History commits",
        "Recent git commits to index (1–5000).",
        "Code retrieval",
    ),
    (
        "code_history_timeout_secs",
        "History timeout (seconds)",
        "Timeout for reading git history in seconds (1–30).",
        "Code retrieval",
    ),
    (
        "memory_min_similarity_percent",
        "Memory semantic score (%)",
        "Minimum similarity score for semantic memory recall (0–100%).",
        "Memory retrieval",
    ),
    (
        "memory_min_margin_percent",
        "Memory semantic margin (%)",
        "Minimum gap between top two semantic memory matches (0–100%).",
        "Memory retrieval",
    ),
    (
        "procedure_results",
        "Procedure results",
        "Max procedures recalled per query (1–4).",
        "Memory retrieval",
    ),
    (
        "history_page_bytes",
        "History page size (bytes)",
        "Bytes returned per archived history page (256–8000).",
        "Memory retrieval",
    ),
    (
        "history_search_results",
        "History search results",
        "History search hits per page (1–16).",
        "Memory retrieval",
    ),
    (
        "retrieval_records",
        "Evidence window",
        "Recent evidence records kept in memory (1–256).",
        "Memory retrieval",
    ),
];

const SAVE: usize = FIELDS.len();
const RESET: usize = SAVE + 1;
const CANCEL: usize = SAVE + 2;
const ACTIONS: [(usize, &str); 3] = [
    (SAVE, "Save settings"),
    (RESET, "Restore defaults"),
    (CANCEL, "Cancel"),
];

/// Which part of the menu consumes keystrokes.
enum Focus {
    List,
    /// Narrowing the list by label or section.
    Filter,
    /// Typing a replacement number for the highlighted setting.
    Edit(String),
}

struct Menu {
    original: PipelineSettings,
    draft: PipelineSettings,
    selected: usize,
    focus: Focus,
    filter: String,
    note: String,
    alert: bool,
    scroll: usize,
}

enum Outcome {
    Continue,
    Save,
    Cancel,
}

impl Menu {
    fn new(settings: &PipelineSettings) -> Self {
        Self {
            original: settings.clone(),
            draft: settings.clone(),
            selected: 0,
            focus: Focus::List,
            filter: String::new(),
            note: String::new(),
            alert: false,
            scroll: 0,
        }
    }
    fn value(&self, index: usize) -> String {
        let value = serde_json::to_value(&self.draft).expect("typed settings serialize");
        let value = &value[FIELDS[index].0];
        if let Some(on) = value.as_bool() {
            if on { "On" } else { "Off" }.into()
        } else {
            value.to_string()
        }
    }
    fn changed(&self) -> bool {
        self.draft != self.original
    }
    /// Setting indices matching the filter, with the three actions always last
    /// so Save and Cancel stay reachable however the list is narrowed.
    fn visible(&self) -> Vec<usize> {
        let filter = self.filter.trim().to_lowercase();
        let mut visible: Vec<usize> = (0..FIELDS.len())
            .filter(|index| {
                filter.is_empty()
                    || FIELDS[*index].1.to_lowercase().contains(&filter)
                    || FIELDS[*index].3.to_lowercase().contains(&filter)
            })
            .collect();
        visible.extend(ACTIONS.map(|(index, _)| index));
        visible
    }
    /// Menu rows plus, for each row, the setting or action it selects.
    fn rows(&self) -> (Vec<menu::Row>, Vec<Option<usize>>) {
        let (mut rows, mut targets) = (Vec::new(), Vec::new());
        let mut section = "";
        for index in self.visible() {
            let (label, value) = match ACTIONS.iter().find(|(action, _)| *action == index) {
                Some((SAVE, label)) => {
                    rows.push(menu::heading("Apply"));
                    targets.push(None);
                    if self.changed() {
                        (*label, Value::Text("unsaved changes".into()))
                    } else {
                        (*label, Value::Action)
                    }
                }
                Some((_, label)) => (*label, Value::Action),
                None => {
                    if FIELDS[index].3 != section {
                        section = FIELDS[index].3;
                        rows.push(menu::heading(section));
                        targets.push(None);
                    }
                    (FIELDS[index].1, self.painted(index))
                }
            };
            rows.push(menu::item(label, value));
            targets.push(Some(index));
        }
        (rows, targets)
    }
    fn painted(&self, index: usize) -> Value {
        if let (Focus::Edit(draft), true) = (&self.focus, index == self.selected) {
            return Value::Text(format!("{draft}_"));
        }
        match self.value(index).as_str() {
            "On" => Value::On,
            "Off" => Value::Off,
            number => Value::Number(number.into()),
        }
    }
    fn detail(&self) -> String {
        if !self.note.is_empty() {
            return self.note.clone();
        }
        match self.selected {
            SAVE if self.changed() => "Save changes to this profile and apply now.".into(),
            SAVE => "No changes to save.".into(),
            RESET => "Reset all values to defaults (not saved until you save).".into(),
            CANCEL => "Discard changes and close.".into(),
            index => FIELDS[index].2.into(),
        }
    }
    fn hint(&self) -> &'static str {
        match self.focus {
            Focus::Edit(_) => "type digits · enter accept · esc keep current",
            Focus::Filter => "type to narrow · enter list · esc clear filter",
            Focus::List => "↑↓ move · space toggle · enter change · / filter · s save · esc cancel",
        }
    }
    fn subtitle(&self, profile: &str) -> String {
        let scope = format!("profile · {}", safe(profile));
        if self.changed() {
            format!("{scope} · unsaved")
        } else {
            scope
        }
    }
    /// Move `steps` selectable entries through the filtered list, wrapping.
    fn step(&mut self, steps: isize) {
        let visible = self.visible();
        let at = visible
            .iter()
            .position(|index| *index == self.selected)
            .unwrap_or(0);
        let len = visible.len();
        self.selected = visible[(at + len).saturating_add_signed(steps) % len];
    }
    fn clear_note(&mut self) {
        self.note.clear();
        self.alert = false;
    }
    fn fail(&mut self, message: impl Into<String>) {
        self.note = message.into();
        self.alert = true;
    }
    /// Keep the highlight on a visible entry after the filter changes.
    fn refocus(&mut self) {
        let visible = self.visible();
        if !visible.contains(&self.selected) {
            self.selected = visible[0];
        }
    }
    fn activate(&mut self) -> Outcome {
        self.clear_note();
        match self.selected {
            SAVE => return Outcome::Save,
            RESET => {
                self.draft = PipelineSettings::default();
                self.note = "Defaults restored in this menu; save to apply them.".into();
            }
            CANCEL => return Outcome::Cancel,
            index => {
                let value = self.value(index);
                if value == "On" || value == "Off" {
                    self.change(if value == "On" { "false" } else { "true" });
                } else {
                    self.focus = Focus::Edit(String::new());
                    self.note = format!("Current value: {value}. {}", FIELDS[index].2);
                }
            }
        }
        Outcome::Continue
    }
    fn change(&mut self, value: &str) {
        match self
            .draft
            .updated(&[format!("{}={value}", FIELDS[self.selected].0)])
        {
            Ok(settings) => {
                self.draft = settings;
                self.focus = Focus::List;
                self.clear_note();
            }
            Err(error) => self.fail(error.to_string()),
        }
    }
    fn key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Continue;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd'))
        {
            return Outcome::Cancel;
        }
        match &self.focus {
            Focus::Edit(_) => self.edit_key(key),
            Focus::Filter => self.filter_key(key),
            Focus::List => return self.list_key(key),
        }
        Outcome::Continue
    }
    fn edit_key(&mut self, key: KeyEvent) {
        let Focus::Edit(draft) = &mut self.focus else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                self.focus = Focus::List;
                self.clear_note();
            }
            KeyCode::Enter => {
                let value = draft.clone();
                if value.is_empty() {
                    self.focus = Focus::List;
                    self.clear_note();
                } else {
                    self.change(&value);
                }
            }
            KeyCode::Backspace => {
                draft.pop();
            }
            KeyCode::Char(c) if c.is_ascii_digit() && draft.len() < 20 => draft.push(c),
            _ => {}
        }
    }
    fn filter_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.filter.clear();
                self.focus = Focus::List;
                self.refocus();
            }
            KeyCode::Enter | KeyCode::Down | KeyCode::Up => self.focus = Focus::List,
            KeyCode::Backspace => {
                self.filter.pop();
                self.refocus();
            }
            KeyCode::Char(c) if self.filter.len() < 40 => {
                self.filter.push(c);
                self.refocus();
            }
            _ => {}
        }
        if self.visible().len() == ACTIONS.len() && !self.filter.is_empty() {
            self.note = format!("No setting matches “{}”.", safe(&self.filter));
            self.alert = true;
        } else {
            self.clear_note();
        }
    }
    fn list_key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.refocus();
            }
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Cancel,
            KeyCode::Up => self.step(-1),
            KeyCode::Down | KeyCode::Tab => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Home => self.selected = self.visible()[0],
            KeyCode::End => self.selected = SAVE,
            KeyCode::Char('/') => {
                self.focus = Focus::Filter;
                self.clear_note();
            }
            KeyCode::Char('s') => {
                self.selected = SAVE;
                return Outcome::Save;
            }
            KeyCode::Char('r') => {
                self.selected = RESET;
                return self.activate();
            }
            KeyCode::Enter | KeyCode::Char(' ') => return self.activate(),
            _ => {}
        }
        Outcome::Continue
    }
}

/// The save callback persists before this returns. Failure leaves the editable
/// draft in the menu; Escape never calls the callback.
pub fn edit(
    settings: &PipelineSettings,
    profile: &str,
    plain: bool,
    mut save: impl FnMut(&PipelineSettings) -> Result<(), String>,
) -> io::Result<Option<PipelineSettings>> {
    let mut menu = Menu::new(settings);
    if plain {
        return plain_menu(&mut menu, profile, &mut save);
    }
    let _screen = Screen::enter()?;
    loop {
        let (rows, targets) = menu.rows();
        let selected = targets
            .iter()
            .position(|target| *target == Some(menu.selected))
            .unwrap_or(0);
        let (subtitle, detail, hint) = (menu.subtitle(profile), menu.detail(), menu.hint());
        let title = if menu.filter.is_empty() {
            "Pipeline settings".to_owned()
        } else {
            format!("Pipeline settings · filter: {}_", safe(&menu.filter))
        };
        menu::draw(
            &View {
                title: &title,
                subtitle: &subtitle,
                note: &detail,
                alert: menu.alert,
                hint,
                rows: &rows,
                selected,
            },
            &mut menu.scroll,
        )?;
        if let Event::Key(key) = event::read()? {
            match menu.key(key) {
                Outcome::Continue => {}
                Outcome::Cancel => return Ok(None),
                Outcome::Save => match save(&menu.draft) {
                    Ok(()) => return Ok(Some(menu.draft)),
                    Err(error) => menu.fail(error),
                },
            }
        }
    }
}

fn plain_menu(
    menu: &mut Menu,
    profile: &str,
    save: &mut impl FnMut(&PipelineSettings) -> Result<(), String>,
) -> io::Result<Option<PipelineSettings>> {
    let width = FIELDS
        .iter()
        .map(|(_, label, ..)| label.len())
        .max()
        .unwrap_or(0);
    loop {
        println!(
            "\nPipeline settings · {}\nSave applies to this session and its profile.",
            safe(profile)
        );
        let mut section = "";
        for (index, (_, label, _, group)) in FIELDS.iter().enumerate() {
            if *group != section {
                section = group;
                println!("\n  {section}");
            }
            println!("{:>3}. {label:width$}  {}", index + 1, menu.value(index));
        }
        println!("\ns. Save settings   r. Restore defaults   q. Cancel");
        if !menu.note.is_empty() {
            println!("{}", safe(&menu.note));
        }
        print!("Choose an item: ");
        io::stdout().flush()?;
        let Some(choice) = menu::read_choice()? else {
            return Ok(None);
        };
        match choice.as_str() {
            "q" | "" => return Ok(None),
            "s" => match save(&menu.draft) {
                Ok(()) => return Ok(Some(menu.draft.clone())),
                Err(error) => menu.fail(error),
            },
            "r" => {
                menu.draft = PipelineSettings::default();
                menu.note = "Defaults restored; Save to apply.".into();
            }
            _ => match choice.parse::<usize>() {
                Ok(index) if (1..=FIELDS.len()).contains(&index) => {
                    menu.selected = index - 1;
                    menu.activate();
                    if matches!(menu.focus, Focus::Edit(_)) {
                        println!("{}", FIELDS[index - 1].2);
                        print!("New value (Enter keeps current): ");
                        io::stdout().flush()?;
                        let Some(value) = menu::read_choice()? else {
                            return Ok(None);
                        };
                        if !value.is_empty() {
                            menu.change(&value);
                        }
                        menu.focus = Focus::List;
                    }
                }
                Ok(_) => menu.fail("Choose a listed item."),
                Err(_) => menu.fail("Choose an item number, s, r or q."),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn typed(menu: &mut Menu, text: &str) {
        for c in text.chars() {
            menu.key(key(KeyCode::Char(c)));
        }
    }
    #[test]
    fn menu_covers_every_setting_and_cancel_does_not_change_original() {
        let original = PipelineSettings::default();
        let fields = serde_json::to_value(&original).unwrap();
        assert_eq!(FIELDS.len(), fields.as_object().unwrap().len());
        for (key, ..) in FIELDS {
            assert!(fields.get(*key).is_some(), "{key} is not a setting");
        }
        let mut menu = Menu::new(&original);
        menu.key(key(KeyCode::Enter));
        assert!(!menu.draft.enabled);
        assert!(matches!(menu.key(key(KeyCode::Esc)), Outcome::Cancel));
        assert!(original.enabled);
    }
    #[test]
    fn every_section_is_one_contiguous_group_so_headings_are_not_repeated() {
        let mut seen: Vec<&str> = vec![];
        for (.., section) in FIELDS {
            if seen.last() != Some(section) {
                assert!(!seen.contains(section), "{section} is split in two");
                seen.push(section);
            }
        }
        let (rows, targets) = Menu::new(&PipelineSettings::default()).rows();
        assert_eq!(rows.len(), FIELDS.len() + ACTIONS.len() + seen.len() + 1);
        assert_eq!(
            targets.iter().flatten().count(),
            FIELDS.len() + ACTIONS.len()
        );
    }
    #[test]
    fn number_editor_validates_and_navigation_reaches_save() {
        let mut menu = Menu::new(&PipelineSettings::default());
        menu.selected = FIELDS
            .iter()
            .position(|(key, ..)| *key == "failure_check_calls")
            .unwrap();
        menu.activate();
        menu.key(key(KeyCode::Char('0')));
        menu.key(key(KeyCode::Enter));
        assert!(matches!(menu.focus, Focus::Edit(_)));
        assert!(
            menu.alert,
            "an out-of-range value is reported: {}",
            menu.note
        );
        assert_eq!(menu.draft.failure_check_calls, 3);
        menu.key(key(KeyCode::Backspace));
        menu.key(key(KeyCode::Char('5')));
        menu.key(key(KeyCode::Enter));
        assert_eq!(menu.draft.failure_check_calls, 5);
        assert!(matches!(menu.focus, Focus::List));
        menu.key(key(KeyCode::End));
        assert!(matches!(menu.key(key(KeyCode::Enter)), Outcome::Save));
        menu.selected = RESET;
        menu.activate();
        assert_eq!(menu.draft, PipelineSettings::default());
    }
    #[test]
    fn the_filter_narrows_the_list_and_always_keeps_the_actions_reachable() {
        let mut menu = Menu::new(&PipelineSettings::default());
        menu.key(key(KeyCode::Char('/')));
        typed(&mut menu, "subagent");
        let visible = menu.visible();
        // Subagents and Concurrent subagents.
        assert_eq!(visible.len(), 2 + ACTIONS.len(), "{visible:?}");
        assert!(visible.contains(&SAVE) && visible.contains(&CANCEL));
        assert!(menu.visible().contains(&menu.selected));
        // Stepping wraps through the matches and the actions, never a hidden row.
        for _ in 0..visible.len() + 1 {
            menu.step(1);
            assert!(visible.contains(&menu.selected));
        }
        typed(&mut menu, "zzz");
        assert!(menu.alert, "an empty result is reported");
        assert_eq!(menu.selected, SAVE);
        menu.key(key(KeyCode::Esc));
        assert!(menu.filter.is_empty());
        assert_eq!(menu.visible().len(), FIELDS.len() + ACTIONS.len());
    }
    #[test]
    fn list_shortcuts_save_reset_and_report_unsaved_changes() {
        let mut menu = Menu::new(&PipelineSettings::default());
        assert!(!menu.changed());
        menu.key(key(KeyCode::Char(' ')));
        assert!(menu.changed());
        assert!(menu.subtitle("local").ends_with("· unsaved"));
        assert!(matches!(
            menu.key(key(KeyCode::Char('r'))),
            Outcome::Continue
        ));
        assert!(!menu.changed());
        assert!(matches!(menu.key(key(KeyCode::Char('s'))), Outcome::Save));
        // A letter typed into the filter is text, not a shortcut.
        menu.key(key(KeyCode::Char('/')));
        typed(&mut menu, "s");
        assert_eq!(menu.filter, "s");
    }
}
