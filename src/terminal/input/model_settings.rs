//! Interactive per-model settings editor (`[profiles.<name>.models."<id>"]`),
//! opened from `/routing` (key `t`) on any role's resolved target.
//!
//! Built on [`super::menu`]: shares the outer [`Screen`] so opening and closing
//! never flashes the terminal, separates pure state/view logic from terminal IO
//! for full unit testability, and validates every draft through
//! [`ModelSettings::validate`] before accepting a save.
use super::menu::{self, Row, Screen, Value, View};
use crate::terminal::ui::safe;
use builder_config::{Api, ModelSettings, Profile, ReasoningEffort, ReasoningHistory};
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use std::io;

/// What the editor returns when closed.
#[derive(Debug, Clone, PartialEq)]
pub enum EditOutcome {
    /// Save these settings (empty removes the model entry from `config.toml`).
    Save(ModelSettings),
    /// Discard edits and leave `config.toml` untouched.
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    ReasoningEffort,
    ReasoningHistory,
    ReasoningBudget,
    Temperature,
    TopP,
    TopK,
    MinP,
    PresencePenalty,
    FrequencyPenalty,
    ContextTokens,
    MaxOutputTokens,
    Stream,
    Tools,
}

const FIELDS: &[Field] = &[
    Field::ReasoningEffort,
    Field::ReasoningHistory,
    Field::ReasoningBudget,
    Field::Temperature,
    Field::TopP,
    Field::TopK,
    Field::MinP,
    Field::PresencePenalty,
    Field::FrequencyPenalty,
    Field::ContextTokens,
    Field::MaxOutputTokens,
    Field::Stream,
    Field::Tools,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Entry {
    Field(Field),
    Save,
    ClearAll,
    Cancel,
}

impl Field {
    fn section(self) -> &'static str {
        match self {
            Self::ReasoningEffort | Self::ReasoningHistory | Self::ReasoningBudget => "Reasoning",
            Self::Temperature
            | Self::TopP
            | Self::TopK
            | Self::MinP
            | Self::PresencePenalty
            | Self::FrequencyPenalty => "Sampling",
            Self::ContextTokens | Self::MaxOutputTokens | Self::Stream | Self::Tools => {
                "Limits & transport"
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::ReasoningEffort => "Reasoning effort",
            Self::ReasoningHistory => "Reasoning history",
            Self::ReasoningBudget => "Reasoning budget",
            Self::Temperature => "Temperature",
            Self::TopP => "Top P",
            Self::TopK => "Top K",
            Self::MinP => "Min P",
            Self::PresencePenalty => "Presence penalty",
            Self::FrequencyPenalty => "Frequency penalty",
            Self::ContextTokens => "Context tokens",
            Self::MaxOutputTokens => "Max output tokens",
            Self::Stream => "Streaming",
            Self::Tools => "Tool calling",
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::ReasoningEffort => "How hard this model reasons (none disables thinking).",
            Self::ReasoningHistory => {
                "How prior thinking is replayed: current_turn, strip (fixes looping), or send."
            }
            Self::ReasoningBudget => "Per-turn cap on hidden thinking tokens (enter exact count).",
            Self::Temperature => "Sampling temperature (0.0–2.0).",
            Self::TopP => "Nucleus sampling threshold (0.0–1.0).",
            Self::TopK => "Top-K sampling cutoff (0 disables).",
            Self::MinP => "Minimum relative token probability (0.0–1.0, e.g. 0.005).",
            Self::PresencePenalty => "Penalty for repeating already-used tokens (-2.0–2.0).",
            Self::FrequencyPenalty => "Penalty scaled by token frequency (-2.0–2.0).",
            Self::ContextTokens => "Context window override for this model (tokens).",
            Self::MaxOutputTokens => "Maximum output tokens reserved per request.",
            Self::Stream => "Stream tokens as they arrive.",
            Self::Tools => "Advertise tool definitions to this model.",
        }
    }

    fn is_numeric(self) -> bool {
        matches!(
            self,
            Self::ReasoningBudget
                | Self::Temperature
                | Self::TopP
                | Self::TopK
                | Self::MinP
                | Self::PresencePenalty
                | Self::FrequencyPenalty
                | Self::ContextTokens
                | Self::MaxOutputTokens
        )
    }

    fn allows_decimal(self) -> bool {
        matches!(
            self,
            Self::Temperature
                | Self::TopP
                | Self::MinP
                | Self::PresencePenalty
                | Self::FrequencyPenalty
        )
    }

    fn allows_negative(self) -> bool {
        matches!(self, Self::PresencePenalty | Self::FrequencyPenalty)
    }
}

const BUDGET_PRESETS: &[usize] = &[1024, 1536, 2048, 2560, 3072, 4096, 6144, 8192, 16384];
const TOP_K_PRESETS: &[u32] = &[0, 10, 20, 40, 50, 64, 100];
const MIN_P_PRESETS: &[f64] = &[0.0, 0.005, 0.01, 0.02, 0.05, 0.1];
const CONTEXT_PRESETS: &[usize] = &[
    32_768, 65_536, 131_072, 196_608, 245_760, 262_144, 524_288, 1_048_576,
];
const MAX_OUTPUT_PRESETS: &[usize] = &[4_096, 8_192, 16_384, 24_576, 32_768, 65_536];
const HISTORY_ALL: &[ReasoningHistory] = &[
    ReasoningHistory::CurrentTurn,
    ReasoningHistory::Strip,
    ReasoningHistory::Send,
];

fn history_str(history: ReasoningHistory) -> &'static str {
    match history {
        ReasoningHistory::CurrentTurn => "current_turn",
        ReasoningHistory::Strip => "strip",
        ReasoningHistory::Send => "send",
    }
}

fn format_float(value: f64) -> String {
    let rounded = (value * 10_000.0).round() / 10_000.0;
    let clean = if rounded == 0.0 { 0.0 } else { rounded };
    let text = format!("{clean:.4}");
    let trimmed = text.trim_end_matches('0');
    if let Some(whole) = trimmed.strip_suffix('.') {
        format!("{whole}.0")
    } else {
        trimmed.to_owned()
    }
}

/// Concise one-line summary of tuned fields on a model (e.g.
/// `effort=high · history=strip · budget=2560 · temp=1.0 · min_p=0.005`).
pub fn summarize(settings: &ModelSettings) -> Option<String> {
    if settings.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(effort) = settings.reasoning_effort {
        parts.push(format!("effort={}", effort.as_str()));
    }
    if let Some(history) = settings.reasoning_history {
        parts.push(format!("history={}", history_str(history)));
    }
    if let Some(budget) = settings.reasoning_budget_tokens {
        parts.push(format!("budget={budget}"));
    }
    if let Some(temp) = settings.completion.temperature {
        parts.push(format!("temp={}", format_float(temp)));
    }
    if let Some(top_p) = settings.completion.top_p {
        parts.push(format!("top_p={}", format_float(top_p)));
    }
    if let Some(top_k) = settings.completion.top_k {
        parts.push(format!("top_k={top_k}"));
    }
    if let Some(min_p) = settings.completion.min_p {
        parts.push(format!("min_p={}", format_float(min_p)));
    }
    if let Some(p) = settings.completion.presence_penalty {
        parts.push(format!("presence={}", format_float(p)));
    }
    if let Some(f) = settings.completion.frequency_penalty {
        parts.push(format!("freq={}", format_float(f)));
    }
    if let Some(ctx) = settings.context_tokens {
        parts.push(format!("ctx={ctx}"));
    }
    if let Some(out) = settings.max_output_tokens {
        parts.push(format!("max_out={out}"));
    }
    if let Some(stream) = settings.stream {
        parts.push(format!("stream={}", if stream { "on" } else { "off" }));
    }
    if let Some(tools) = settings.tools {
        parts.push(format!("tools={}", if tools { "on" } else { "off" }));
    }
    if !settings.completion.stop.is_empty() {
        parts.push(format!("stop({})", settings.completion.stop.len()));
    }
    if !settings.extra_body.is_empty() {
        parts.push(format!("extra_body({})", settings.extra_body.len()));
    }
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// Interactive editor for one model's [`ModelSettings`] overlay.
pub struct ModelSettingsMenu {
    profile_name: String,
    model: String,
    api: Api,
    /// Base profile values (without this model's entry) so inherited defaults
    /// can be displayed beside unset fields.
    base: Profile,
    original: ModelSettings,
    draft: ModelSettings,
    selected: usize,
    scroll: usize,
    editing: Option<String>,
    note: String,
    alert: bool,
}

enum Step {
    Continue,
    Done(EditOutcome),
}

impl ModelSettingsMenu {
    pub fn new(
        profile_name: impl Into<String>,
        model: impl Into<String>,
        base: &Profile,
        current: ModelSettings,
    ) -> Self {
        Self {
            profile_name: profile_name.into(),
            model: model.into(),
            api: base.api,
            base: base.clone(),
            original: current.clone(),
            draft: current,
            selected: 0,
            scroll: 0,
            editing: None,
            note: String::new(),
            alert: false,
        }
    }

    /// Run the interactive menu inside the active alternate screen.
    pub fn run(&mut self) -> io::Result<EditOutcome> {
        let _screen = Screen::enter()?;
        loop {
            self.draw()?;
            let Some(key) = menu::read_key(self.editing.is_some())? else {
                continue;
            };
            if let Some(outcome) = self.key(key) {
                return Ok(outcome);
            }
        }
    }

    /// Say why the settings [`Self::run`] returned were not saved. The edit is
    /// still there for the next [`Self::run`].
    pub fn refuse(&mut self, reason: impl Into<String>) {
        self.report(reason, true);
    }

    fn entries() -> Vec<Entry> {
        FIELDS
            .iter()
            .copied()
            .map(Entry::Field)
            .chain([Entry::Save, Entry::ClearAll, Entry::Cancel])
            .collect()
    }

    fn current_entry(&self) -> Entry {
        let entries = Self::entries();
        entries[self.selected.min(entries.len() - 1)]
    }

    fn changed(&self) -> bool {
        self.draft != self.original
    }

    fn tuned_count(&self) -> usize {
        self.draft.set_keys().len()
    }

    fn clear_note(&mut self) {
        self.note.clear();
        self.alert = false;
    }

    fn report(&mut self, note: impl Into<String>, alert: bool) {
        self.note = note.into();
        self.alert = alert;
    }

    fn inherited_label(&self, field: Field) -> String {
        match field {
            Field::ReasoningEffort => self
                .base
                .reasoning_effort
                .map(|e| e.as_str().to_owned())
                .unwrap_or_else(|| "auto".into()),
            Field::ReasoningHistory => history_str(self.base.reasoning_history).into(),
            Field::ReasoningBudget => self
                .base
                .reasoning_budget_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "uncapped".into()),
            Field::Temperature => self
                .base
                .completion
                .temperature
                .map(format_float)
                .unwrap_or_else(|| "server".into()),
            Field::TopP => self
                .base
                .completion
                .top_p
                .map(format_float)
                .unwrap_or_else(|| "server".into()),
            Field::TopK => self
                .base
                .completion
                .top_k
                .map(|v| v.to_string())
                .unwrap_or_else(|| "server".into()),
            Field::MinP => self
                .base
                .completion
                .min_p
                .map(format_float)
                .unwrap_or_else(|| "server".into()),
            Field::PresencePenalty => self
                .base
                .completion
                .presence_penalty
                .map(format_float)
                .unwrap_or_else(|| "server".into()),
            Field::FrequencyPenalty => self
                .base
                .completion
                .frequency_penalty
                .map(format_float)
                .unwrap_or_else(|| "server".into()),
            Field::ContextTokens => self
                .base
                .context_tokens
                .map(|v| v.to_string())
                .unwrap_or_else(|| "server".into()),
            Field::MaxOutputTokens => self.base.max_output_tokens.to_string(),
            Field::Stream => if self.base.stream { "On" } else { "Off" }.into(),
            Field::Tools => if self.base.tools { "On" } else { "Off" }.into(),
        }
    }

    fn field_value(&self, field: Field) -> Value {
        if let (Some(buf), Entry::Field(active)) = (&self.editing, self.current_entry())
            && active == field
        {
            return Value::Number(format!("{buf}_"));
        }
        let inherit = || Value::Text(format!("inherit ({})", self.inherited_label(field)));
        match field {
            Field::ReasoningEffort => match self.draft.reasoning_effort {
                Some(v) => Value::Number(v.as_str().to_owned()),
                None => inherit(),
            },
            Field::ReasoningHistory => match self.draft.reasoning_history {
                Some(v) => Value::Number(history_str(v).to_owned()),
                None => inherit(),
            },
            Field::ReasoningBudget => match self.draft.reasoning_budget_tokens {
                Some(v) => Value::Number(v.to_string()),
                None => inherit(),
            },
            Field::Temperature => match self.draft.completion.temperature {
                Some(v) => Value::Number(format_float(v)),
                None => inherit(),
            },
            Field::TopP => match self.draft.completion.top_p {
                Some(v) => Value::Number(format_float(v)),
                None => inherit(),
            },
            Field::TopK => match self.draft.completion.top_k {
                Some(v) => Value::Number(v.to_string()),
                None => inherit(),
            },
            Field::MinP => match self.draft.completion.min_p {
                Some(v) => Value::Number(format_float(v)),
                None => inherit(),
            },
            Field::PresencePenalty => match self.draft.completion.presence_penalty {
                Some(v) => Value::Number(format_float(v)),
                None => inherit(),
            },
            Field::FrequencyPenalty => match self.draft.completion.frequency_penalty {
                Some(v) => Value::Number(format_float(v)),
                None => inherit(),
            },
            Field::ContextTokens => match self.draft.context_tokens {
                Some(v) => Value::Number(v.to_string()),
                None => inherit(),
            },
            Field::MaxOutputTokens => match self.draft.max_output_tokens {
                Some(v) => Value::Number(v.to_string()),
                None => inherit(),
            },
            Field::Stream => match self.draft.stream {
                Some(true) => Value::On,
                Some(false) => Value::Off,
                None => inherit(),
            },
            Field::Tools => match self.draft.tools {
                Some(true) => Value::On,
                Some(false) => Value::Off,
                None => inherit(),
            },
        }
    }

    fn rows(&self) -> (Vec<Row>, usize) {
        let current = self.current_entry();
        let mut rows = Vec::new();
        let mut selected = 0;
        let mut section = "";
        for &field in FIELDS {
            if field.section() != section {
                section = field.section();
                rows.push(menu::heading(section));
            }
            if Entry::Field(field) == current {
                selected = rows.len();
            }
            rows.push(menu::item(field.label(), self.field_value(field)));
        }
        rows.push(menu::heading("Apply"));
        if current == Entry::Save {
            selected = rows.len();
        }
        let save_val = if self.changed() {
            Value::Number("unsaved changes".into())
        } else {
            Value::Action
        };
        rows.push(menu::item("Save to config.toml", save_val));
        if current == Entry::ClearAll {
            selected = rows.len();
        }
        let clear_val = match self.tuned_count() {
            0 => Value::Action,
            n => Value::Text(format!("{n} tuned")),
        };
        rows.push(menu::item("Clear all (inherit profile)", clear_val));
        if current == Entry::Cancel {
            selected = rows.len();
        }
        rows.push(menu::item("Cancel", Value::Action));
        (rows, selected)
    }

    fn subtitle(&self) -> String {
        let count = self.tuned_count();
        let base = if count == 0 {
            format!("{} · profile defaults", safe(&self.profile_name))
        } else {
            format!("{} · {count} tuned", safe(&self.profile_name))
        };
        if self.changed() {
            format!("{base} · unsaved · s saves")
        } else {
            base
        }
    }

    fn detail(&self) -> (String, bool) {
        if !self.note.is_empty() {
            return (self.note.clone(), self.alert);
        }
        let text = match self.current_entry() {
            Entry::Field(field) => format!(
                "{} Profile default: {}.",
                field.description(),
                self.inherited_label(field)
            ),
            Entry::Save if self.changed() => format!(
                "Write [profiles.{}.models.\"{}\"] to config.toml and apply immediately.",
                self.profile_name, self.model
            ),
            Entry::Save => "No changes to save.".into(),
            Entry::ClearAll => {
                "Clear all per-model overrides so this model inherits from its profile (save to apply)."
                    .into()
            }
            Entry::Cancel => "Discard edits and return to /routing.".into(),
        };
        (text, false)
    }

    fn hint(&self) -> &'static str {
        if self.editing.is_some() {
            return "type value · enter accept · esc keep current";
        }
        match self.current_entry() {
            Entry::Field(f) if f.is_numeric() => {
                "↑↓ move · ←→ step · enter type · u inherit · s save · esc cancel"
            }
            Entry::Field(_) => "↑↓ move · ←→/space cycle · u inherit · s save · esc cancel",
            Entry::Save | Entry::ClearAll | Entry::Cancel => "↑↓ move · enter select · esc cancel",
        }
    }

    fn draw(&mut self) -> io::Result<()> {
        let (rows, selected) = self.rows();
        let (note, alert) = self.detail();
        let title = format!("Model settings · {}", self.model);
        let subtitle = self.subtitle();
        menu::draw(
            &View {
                title: &title,
                subtitle: &subtitle,
                note: &note,
                alert,
                hint: self.hint(),
                rows: &rows,
                selected,
            },
            &mut self.scroll,
        )
    }

    /// Process one key event. Returns `Some(EditOutcome)` when the menu closes.
    pub fn key(&mut self, key: KeyEvent) -> Option<EditOutcome> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'd'))
        {
            return Some(EditOutcome::Cancel);
        }
        let step = if self.editing.is_some() {
            self.edit_key(key)
        } else {
            self.list_key(key)
        };
        match step {
            Step::Continue => None,
            Step::Done(outcome) => Some(outcome),
        }
    }

    fn list_key(&mut self, key: KeyEvent) -> Step {
        if matches!(key.code, KeyCode::Char(_))
            && key
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            return Step::Continue;
        }
        let entry = self.current_entry();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Step::Done(EditOutcome::Cancel),
            KeyCode::Up | KeyCode::BackTab | KeyCode::Char('k') => self.move_selection(-1),
            KeyCode::Down | KeyCode::Tab | KeyCode::Char('j') => self.move_selection(1),
            KeyCode::Home => {
                self.selected = 0;
                self.clear_note();
            }
            KeyCode::End => {
                self.selected = Self::entries().len() - 1;
                self.clear_note();
            }
            KeyCode::Char('s') => return self.try_save(),
            KeyCode::Char('c') => self.clear_all(),
            KeyCode::Char('u') | KeyCode::Backspace | KeyCode::Delete => {
                if let Entry::Field(field) = entry {
                    self.unset_field(field);
                }
            }
            KeyCode::Left | KeyCode::Char('h' | '-') => {
                if let Entry::Field(field) = entry {
                    self.step_field(field, -1);
                }
            }
            KeyCode::Right | KeyCode::Char('l' | '+' | '=') => {
                if let Entry::Field(field) = entry {
                    self.step_field(field, 1);
                }
            }
            KeyCode::Char(' ') => match entry {
                Entry::Field(field) => self.step_field(field, 1),
                Entry::Save => return self.try_save(),
                Entry::ClearAll => self.clear_all(),
                Entry::Cancel => return Step::Done(EditOutcome::Cancel),
            },
            KeyCode::Enter => match entry {
                Entry::Field(field) if field.is_numeric() => {
                    self.editing = Some(String::new());
                    self.report(
                        format!(
                            "Enter value for {} (empty or esc keeps current).",
                            field.label()
                        ),
                        false,
                    );
                }
                Entry::Field(field) => self.step_field(field, 1),
                Entry::Save => return self.try_save(),
                Entry::ClearAll => self.clear_all(),
                Entry::Cancel => return Step::Done(EditOutcome::Cancel),
            },
            _ => {}
        }
        Step::Continue
    }

    fn edit_key(&mut self, key: KeyEvent) -> Step {
        let Entry::Field(field) = self.current_entry() else {
            self.editing = None;
            return Step::Continue;
        };
        let Some(buf) = self.editing.as_mut() else {
            return Step::Continue;
        };
        match key.code {
            KeyCode::Esc => {
                self.editing = None;
                self.clear_note();
            }
            KeyCode::Enter => {
                let raw = buf.trim().to_owned();
                self.editing = None;
                if raw.is_empty() {
                    self.clear_note();
                } else {
                    self.apply_parsed(field, &raw);
                }
            }
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let ok = c.is_ascii_digit()
                    || (c == '.' && field.allows_decimal() && !buf.contains('.'))
                    || (c == '-' && field.allows_negative() && buf.is_empty());
                if ok && buf.len() < 16 {
                    buf.push(c);
                }
            }
            _ => {}
        }
        Step::Continue
    }

    fn move_selection(&mut self, delta: isize) {
        let len = Self::entries().len();
        self.selected = (self.selected.min(len - 1) + len).saturating_add_signed(delta) % len;
        self.clear_note();
    }

    fn clear_all(&mut self) {
        self.draft = ModelSettings::default();
        self.report(
            "Cleared all overrides for this model (press s or Save to persist).",
            false,
        );
    }

    fn unset_field(&mut self, field: Field) {
        match field {
            Field::ReasoningEffort => self.draft.reasoning_effort = None,
            Field::ReasoningHistory => self.draft.reasoning_history = None,
            Field::ReasoningBudget => self.draft.reasoning_budget_tokens = None,
            Field::Temperature => self.draft.completion.temperature = None,
            Field::TopP => self.draft.completion.top_p = None,
            Field::TopK => self.draft.completion.top_k = None,
            Field::MinP => self.draft.completion.min_p = None,
            Field::PresencePenalty => self.draft.completion.presence_penalty = None,
            Field::FrequencyPenalty => self.draft.completion.frequency_penalty = None,
            Field::ContextTokens => self.draft.context_tokens = None,
            Field::MaxOutputTokens => self.draft.max_output_tokens = None,
            Field::Stream => self.draft.stream = None,
            Field::Tools => self.draft.tools = None,
        }
        self.report(
            format!("{} reset to profile default.", field.label()),
            false,
        );
    }

    fn step_field(&mut self, field: Field, delta: isize) {
        self.clear_note();
        match field {
            Field::ReasoningEffort => {
                self.draft.reasoning_effort =
                    cycle_option(self.draft.reasoning_effort, &ReasoningEffort::ALL, delta);
            }
            Field::ReasoningHistory => {
                self.draft.reasoning_history =
                    cycle_option(self.draft.reasoning_history, HISTORY_ALL, delta);
            }
            Field::ReasoningBudget => {
                self.draft.reasoning_budget_tokens =
                    step_usize_presets(self.draft.reasoning_budget_tokens, BUDGET_PRESETS, delta);
            }
            Field::Temperature => {
                self.draft.completion.temperature = step_float_range(
                    self.draft.completion.temperature,
                    self.base.completion.temperature.unwrap_or(1.0),
                    0.0,
                    2.0,
                    0.05,
                    delta,
                );
            }
            Field::TopP => {
                self.draft.completion.top_p = step_float_range(
                    self.draft.completion.top_p,
                    self.base.completion.top_p.unwrap_or(0.95),
                    0.05,
                    1.0,
                    0.05,
                    delta,
                );
            }
            Field::TopK => {
                self.draft.completion.top_k =
                    step_u32_presets(self.draft.completion.top_k, TOP_K_PRESETS, delta);
            }
            Field::MinP => {
                self.draft.completion.min_p =
                    step_float_presets(self.draft.completion.min_p, MIN_P_PRESETS, delta);
            }
            Field::PresencePenalty => {
                self.draft.completion.presence_penalty = step_float_range(
                    self.draft.completion.presence_penalty,
                    self.base.completion.presence_penalty.unwrap_or(0.0),
                    -2.0,
                    2.0,
                    0.1,
                    delta,
                );
            }
            Field::FrequencyPenalty => {
                self.draft.completion.frequency_penalty = step_float_range(
                    self.draft.completion.frequency_penalty,
                    self.base.completion.frequency_penalty.unwrap_or(0.0),
                    -2.0,
                    2.0,
                    0.1,
                    delta,
                );
            }
            Field::ContextTokens => {
                self.draft.context_tokens =
                    step_usize_presets(self.draft.context_tokens, CONTEXT_PRESETS, delta);
            }
            Field::MaxOutputTokens => {
                self.draft.max_output_tokens =
                    step_usize_presets(self.draft.max_output_tokens, MAX_OUTPUT_PRESETS, delta);
            }
            Field::Stream => {
                self.draft.stream = cycle_bool_option(self.draft.stream, delta);
            }
            Field::Tools => {
                self.draft.tools = cycle_bool_option(self.draft.tools, delta);
            }
        }
    }

    fn apply_parsed(&mut self, field: Field, raw: &str) {
        let mut candidate = self.draft.clone();
        let parsed: Result<(), String> = match field {
            Field::ReasoningBudget => raw
                .parse::<usize>()
                .map_err(|_| "Expected a positive integer token budget (e.g. 2560).".into())
                .map(|v| candidate.reasoning_budget_tokens = Some(v)),
            Field::Temperature => raw
                .parse::<f64>()
                .map_err(|_| "Expected a number between 0.0 and 2.0.".into())
                .map(|v| candidate.completion.temperature = Some(v)),
            Field::TopP => raw
                .parse::<f64>()
                .map_err(|_| "Expected a number between 0.0 and 1.0.".into())
                .map(|v| candidate.completion.top_p = Some(v)),
            Field::TopK => raw
                .parse::<u32>()
                .map_err(|_| "Expected a non-negative integer (0 disables).".into())
                .map(|v| candidate.completion.top_k = Some(v)),
            Field::MinP => raw
                .parse::<f64>()
                .map_err(|_| "Expected a number between 0.0 and 1.0 (e.g. 0.005).".into())
                .map(|v| candidate.completion.min_p = Some(v)),
            Field::PresencePenalty => raw
                .parse::<f64>()
                .map_err(|_| "Expected a number between -2.0 and 2.0.".into())
                .map(|v| candidate.completion.presence_penalty = Some(v)),
            Field::FrequencyPenalty => raw
                .parse::<f64>()
                .map_err(|_| "Expected a number between -2.0 and 2.0.".into())
                .map(|v| candidate.completion.frequency_penalty = Some(v)),
            Field::ContextTokens => raw
                .parse::<usize>()
                .map_err(|_| "Expected a positive integer context window.".into())
                .map(|v| candidate.context_tokens = Some(v)),
            Field::MaxOutputTokens => raw
                .parse::<usize>()
                .map_err(|_| "Expected a positive integer token limit.".into())
                .map(|v| candidate.max_output_tokens = Some(v)),
            _ => Ok(()),
        };
        if let Err(message) = parsed {
            self.report(message, true);
            return;
        }
        if let Err(error) = candidate.validate(&self.model, self.api) {
            self.report(format!("{error:#}"), true);
            return;
        }
        self.draft = candidate;
        self.clear_note();
    }

    fn try_save(&mut self) -> Step {
        if let Err(error) = self.draft.validate(&self.model, self.api) {
            self.report(format!("{error:#}"), true);
            return Step::Continue;
        }
        let mut preview = self.base.clone();
        if self.draft.is_empty() {
            preview.models.remove(&self.model);
        } else {
            preview
                .models
                .insert(self.model.clone(), self.draft.clone());
        }
        if let Err(error) = preview.validate() {
            self.report(format!("{error:#}"), true);
            return Step::Continue;
        }
        Step::Done(EditOutcome::Save(self.draft.clone()))
    }
}

fn cycle_option<T: Copy + PartialEq>(current: Option<T>, values: &[T], delta: isize) -> Option<T> {
    let total = values.len() + 1; // index 0 = None (inherit)
    let pos = match current {
        None => 0,
        Some(v) => values.iter().position(|x| *x == v).map_or(0, |i| i + 1),
    };
    let next = (pos + total).saturating_add_signed(delta) % total;
    if next == 0 {
        None
    } else {
        Some(values[next - 1])
    }
}

fn cycle_bool_option(current: Option<bool>, delta: isize) -> Option<bool> {
    cycle_option(current, &[true, false], delta)
}

fn step_usize_presets(current: Option<usize>, presets: &[usize], delta: isize) -> Option<usize> {
    match current {
        None => Some(if delta >= 0 {
            presets[0]
        } else {
            *presets.last().unwrap()
        }),
        Some(val) if delta > 0 => presets.iter().copied().find(|&p| p > val),
        Some(val) => presets.iter().copied().rev().find(|&p| p < val),
    }
}

fn step_u32_presets(current: Option<u32>, presets: &[u32], delta: isize) -> Option<u32> {
    match current {
        None => Some(if delta >= 0 {
            presets[0]
        } else {
            *presets.last().unwrap()
        }),
        Some(val) if delta > 0 => presets.iter().copied().find(|&p| p > val),
        Some(val) => presets.iter().copied().rev().find(|&p| p < val),
    }
}

fn step_float_presets(current: Option<f64>, presets: &[f64], delta: isize) -> Option<f64> {
    const EPS: f64 = 1e-6;
    match current {
        None => Some(if delta >= 0 {
            presets[0]
        } else {
            *presets.last().unwrap()
        }),
        Some(val) if delta > 0 => presets.iter().copied().find(|&p| p > val + EPS),
        Some(val) => presets.iter().copied().rev().find(|&p| p < val - EPS),
    }
}

fn step_float_range(
    current: Option<f64>,
    seed: f64,
    min: f64,
    max: f64,
    step: f64,
    delta: isize,
) -> Option<f64> {
    let base = current.unwrap_or(seed);
    let next = if current.is_none() {
        base.clamp(min, max)
    } else {
        (base + (delta as f64) * step).clamp(min, max)
    };
    let rounded = (next * 100.0).round() / 100.0;
    Some(if rounded == 0.0 { 0.0 } else { rounded })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn base_profile() -> Profile {
        Profile {
            model: "default-model".into(),
            context_tokens: Some(131_072),
            max_output_tokens: 32_768,
            ..Profile::default()
        }
    }

    #[test]
    fn cycles_reasoning_and_steps_numeric_presets_then_saves() {
        let base = base_profile();
        let mut menu =
            ModelSettingsMenu::new("local", "nemochonk-ultra", &base, ModelSettings::default());

        // Effort: inherit -> none -> minimal -> low -> medium -> high
        for _ in 0..5 {
            assert!(menu.key(key(KeyCode::Right)).is_none());
        }
        assert_eq!(menu.draft.reasoning_effort, Some(ReasoningEffort::High));

        // Down to Reasoning history -> cycle to current_turn -> strip
        menu.key(key(KeyCode::Down));
        menu.key(key(KeyCode::Right));
        menu.key(key(KeyCode::Right));
        assert_eq!(menu.draft.reasoning_history, Some(ReasoningHistory::Strip));

        // Down to Reasoning budget -> inline edit "2560"
        menu.key(key(KeyCode::Down));
        menu.key(key(KeyCode::Enter));
        for ch in "2560".chars() {
            menu.key(key(KeyCode::Char(ch)));
        }
        menu.key(key(KeyCode::Enter));
        assert_eq!(menu.draft.reasoning_budget_tokens, Some(2560));

        // Save shortcut validates and returns the edited settings.
        let outcome = menu.key(key(KeyCode::Char('s')));
        assert_eq!(outcome, Some(EditOutcome::Save(menu.draft.clone())));
    }

    #[test]
    fn rejects_invalid_numeric_input_and_preserves_prior_value() {
        let base = base_profile();
        let mut menu =
            ModelSettingsMenu::new("local", "nemochonk-ultra", &base, ModelSettings::default());

        // Move to ReasoningBudget (index 2) and enter invalid "0".
        menu.key(key(KeyCode::Down));
        menu.key(key(KeyCode::Down));
        menu.key(key(KeyCode::Enter));
        menu.key(key(KeyCode::Char('0')));
        menu.key(key(KeyCode::Enter));
        assert_eq!(menu.draft.reasoning_budget_tokens, None);
        assert!(menu.alert, "zero budget must alert instead of saving");
    }

    #[test]
    fn unset_and_clear_all_return_fields_to_inherited() {
        let base = base_profile();
        let mut initial = ModelSettings {
            reasoning_history: Some(ReasoningHistory::Strip),
            reasoning_budget_tokens: Some(2560),
            ..ModelSettings::default()
        };
        initial.completion.min_p = Some(0.005);

        let mut menu = ModelSettingsMenu::new("local", "nemochonk-ultra", &base, initial);
        assert_eq!(menu.tuned_count(), 3);

        // Unset reasoning_history (index 1).
        menu.key(key(KeyCode::Down));
        menu.key(key(KeyCode::Char('u')));
        assert_eq!(menu.draft.reasoning_history, None);
        assert_eq!(menu.tuned_count(), 2);

        // Clear all returns an empty ModelSettings so persistence removes the entry.
        menu.key(key(KeyCode::Char('c')));
        assert!(menu.draft.is_empty());
        assert_eq!(
            menu.key(key(KeyCode::Char('s'))),
            Some(EditOutcome::Save(ModelSettings::default()))
        );
    }

    #[test]
    fn inline_decimal_min_p_and_summary_format_cleanly() {
        let base = base_profile();
        let mut menu =
            ModelSettingsMenu::new("local", "nemochonk-ultra", &base, ModelSettings::default());

        // Move to MinP (index 6) and type 0.005.
        for _ in 0..6 {
            menu.key(key(KeyCode::Down));
        }
        menu.key(key(KeyCode::Enter));
        for ch in "0.005".chars() {
            menu.key(key(KeyCode::Char(ch)));
        }
        menu.key(key(KeyCode::Enter));
        assert_eq!(menu.draft.completion.min_p, Some(0.005));
        assert_eq!(summarize(&menu.draft).as_deref(), Some("min_p=0.005"));
    }

    #[test]
    fn escape_cancels_without_saving() {
        let base = base_profile();
        let mut menu =
            ModelSettingsMenu::new("local", "nemochonk-ultra", &base, ModelSettings::default());
        menu.key(key(KeyCode::Right));
        assert!(menu.changed());
        assert_eq!(menu.key(key(KeyCode::Esc)), Some(EditOutcome::Cancel));
    }

    #[test]
    fn a_refused_save_keeps_the_edit_and_says_why() {
        let base = base_profile();
        let mut menu =
            ModelSettingsMenu::new("local", "nemochonk-ultra", &base, ModelSettings::default());
        menu.key(key(KeyCode::Right));
        let Some(EditOutcome::Save(sent)) = menu.key(key(KeyCode::Char('s'))) else {
            panic!("s saves");
        };
        menu.refuse("changed elsewhere");
        assert_eq!(menu.detail(), ("changed elsewhere".to_owned(), true));
        assert_eq!(
            menu.key(key(KeyCode::Char('s'))),
            Some(EditOutcome::Save(sent))
        );
    }

    #[test]
    fn a_summary_names_settings_the_editor_does_not_list() {
        let mut settings = ModelSettings::default();
        settings.completion.stop = vec!["END".into()];
        assert_eq!(summarize(&settings).as_deref(), Some("stop(1)"));
    }
}
