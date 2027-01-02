//! The panel of subagents and research runs, below the conversation and above
//! the composer.

use super::dock_list::{DockList, ListRow};
use super::format::SPINNER_FRAMES;
use super::theme::{Color, Theme};
use super::{compact_count, safe};
use crate::terminal::input::subagents::{AgentRow, AgentRowStatus, SlotSummaryRow, format_context};
use std::collections::{HashMap, HashSet};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Instant;

/// Unicode braille sparkline glyph ramp from quiet floor (`⠀`) to full peak (`⣿`).
const BRAILLE_RAMP: [char; 8] = ['⠀', '⣀', '⣄', '⣤', '⣦', '⣶', '⣷', '⣿'];

/// Render a compact Unicode braille sparkline (`⣀⣤⣶⣿`) over `samples`,
/// keeping the most recent `width` values scaled to their window max.
pub fn braille_sparkline(samples: &[f64], width: usize) -> String {
    if samples.is_empty() || width == 0 {
        return String::new();
    }
    let slice = if samples.len() > width {
        &samples[samples.len() - width..]
    } else {
        samples
    };
    let peak = slice
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v > 0.0)
        .fold(0.0_f64, f64::max);
    if peak <= 0.0 {
        return "⠀".repeat(slice.len());
    }
    let mut out = String::with_capacity(slice.len() * 3);
    for &val in slice {
        let ratio = (val.max(0.0) / peak).clamp(0.0, 1.0);
        let idx = ((ratio * 7.0).round() as usize).min(7);
        out.push(BRAILLE_RAMP[idx]);
    }
    out
}

/// Render a compact slot utilization bar (`█░`) of `width` cells.
pub fn slot_utilization_bar(in_use: usize, limit: usize, width: usize) -> String {
    if limit == 0 || width == 0 {
        return String::new();
    }
    let filled = (in_use.min(limit) * width).div_ceil(limit).min(width);
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

pub const RESEARCH_TOOL: &str = "research";
const MAX_MONITOR_ENTRIES: usize = 16;
const MAX_VISIBLE_ROWS: usize = 6;

/// What a row of the panel is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorKind {
    Subagent,
    Research,
}

impl MonitorKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Subagent => "Subagent",
            Self::Research => "Research",
        }
    }

    pub fn from_tool_name(name: &str) -> Option<Self> {
        if name == builder_tools::SUBAGENT_TOOL {
            Some(Self::Subagent)
        } else if name == RESEARCH_TOOL {
            Some(Self::Research)
        } else {
            None
        }
    }
}

/// Live lifecycle state of a monitored entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MonitorState {
    Running,
    WaitingForSlot,
    WaitingApproval,
    Done,
    Failed,
    Cancelled,
}

impl MonitorState {
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Running | Self::WaitingForSlot | Self::WaitingApproval
        )
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Running => "working",
            Self::WaitingForSlot => "waiting for slot",
            Self::WaitingApproval => "needs approval",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One monitored subagent or research call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MonitorEntry {
    pub id: String,
    pub kind: MonitorKind,
    pub title: String,
    pub model: String,
    pub activity: String,
    pub note: Option<String>,
    pub state: MonitorState,
    pub actions: usize,
    pub round: usize,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub wait_elapsed_ms: u64,
    pub slot_in_use: Option<usize>,
    pub slot_limit: Option<usize>,
    pub queue_position: Option<usize>,
}

impl MonitorEntry {
    /// Whether this is a started subagent call whose id is not known yet
    /// ([`SubagentMonitor::record_tool_started`]).
    fn is_unclaimed(&self) -> bool {
        self.kind == MonitorKind::Subagent
            && self.state.is_active()
            && self.id.starts_with("subagent:")
    }
}

/// Structured live progress payload forwarded from `Renderer` into [`SubagentMonitor`].
#[derive(Clone, Debug)]
pub struct SubagentProgressInput<'a> {
    pub call_id: &'a str,
    pub description: &'a str,
    pub model: &'a str,
    pub activity: &'a str,
    pub actions: usize,
    pub round: usize,
    pub reporting: bool,
    pub context_used: usize,
    pub context_window: Option<usize>,
    pub total_tokens: u64,
    pub elapsed_ms: u64,
    pub waiting_approval: bool,
    pub slot_wait: Option<(usize, usize, usize)>,
}

/// Ordered monitor state tracking active and recent subagents/research runs.
/// Starts closed: the footer has the count, and `^T` opens the list.
#[derive(Debug)]
pub struct SubagentMonitor {
    entries: Vec<MonitorEntry>,
    started_at: HashMap<String, Instant>,
    queued_at: HashMap<String, Instant>,
    manager_ids: HashSet<String>,
    slot_summary: Vec<SlotSummaryRow>,
    collapsed: bool,
    spinner_frame: usize,
}

impl Default for SubagentMonitor {
    fn default() -> Self {
        Self {
            entries: Vec::new(),
            started_at: HashMap::new(),
            queued_at: HashMap::new(),
            manager_ids: HashSet::new(),
            slot_summary: Vec::new(),
            collapsed: true,
            spinner_frame: 0,
        }
    }
}

impl SubagentMonitor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn collapsed(&self) -> bool {
        self.collapsed
    }

    pub fn toggle_collapsed(&mut self) -> bool {
        self.collapsed = !self.collapsed;
        self.collapsed
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.started_at.clear();
        self.queued_at.clear();
        self.manager_ids.clear();
        self.slot_summary.clear();
        self.spinner_frame = 0;
    }

    /// Forget what has finished: a new turn starts.
    pub fn drop_finished(&mut self) {
        self.keep(|entry| entry.state.is_active());
    }

    /// Forget the calls of a turn that has ended, which a stopped one leaves
    /// unanswered. Subagents still at work have their own rows by now.
    pub fn end_calls(&mut self) {
        self.keep(|entry| {
            !entry.is_unclaimed()
                && (entry.kind != MonitorKind::Research || !entry.state.is_active())
        });
    }

    fn keep(&mut self, wanted: impl Fn(&MonitorEntry) -> bool) {
        self.entries.retain(wanted);
        let entries = &self.entries;
        let kept = |id: &str| entries.iter().any(|entry| entry.id == id);
        self.started_at.retain(|id, _| kept(id));
        self.queued_at.retain(|id, _| kept(id));
        self.manager_ids.retain(|id| kept(id));
    }

    pub fn entries(&self) -> &[MonitorEntry] {
        &self.entries
    }

    pub fn slot_summary(&self) -> &[SlotSummaryRow] {
        &self.slot_summary
    }

    pub fn sync_slot_summary(&mut self, slots: &[SlotSummaryRow]) {
        self.slot_summary = slots.to_vec();
    }

    pub fn advance_spinner(&mut self) {
        self.spinner_frame = self.spinner_frame.wrapping_add(1);
    }

    pub fn record_tool_started(&mut self, name: &str, detail: &str) {
        let Some(kind) = MonitorKind::from_tool_name(name) else {
            return;
        };
        let title = clean_title(kind, detail);
        let id = format!("{name}:{title}:{}", self.entries.len());
        self.started_at.insert(id.clone(), Instant::now());
        self.entries.push(MonitorEntry {
            id,
            kind,
            title,
            model: String::new(),
            activity: match kind {
                MonitorKind::Subagent => "starting".to_owned(),
                MonitorKind::Research => "running".to_owned(),
            },
            note: None,
            state: MonitorState::Running,
            actions: 0,
            round: 0,
            context_used: 0,
            context_window: None,
            total_tokens: 0,
            elapsed_ms: 0,
            wait_elapsed_ms: 0,
            slot_in_use: None,
            slot_limit: None,
            queue_position: None,
        });
        self.trim_overflow();
    }

    pub fn record_subagent_progress(&mut self, input: SubagentProgressInput<'_>) {
        let SubagentProgressInput {
            call_id,
            description,
            model,
            activity,
            actions,
            round,
            reporting,
            context_used,
            context_window,
            total_tokens,
            elapsed_ms,
            waiting_approval,
            slot_wait,
        } = input;

        let clean_desc = clean_title(MonitorKind::Subagent, description);
        let clean_model = clean_inline(model);
        let clean_act = clean_inline(activity);
        let state = if waiting_approval {
            MonitorState::WaitingApproval
        } else if slot_wait.is_some() {
            MonitorState::WaitingForSlot
        } else {
            MonitorState::Running
        };
        if state == MonitorState::Running {
            self.advance_spinner();
        }

        let idx = self
            .entries
            .iter()
            .position(|e| e.id == call_id)
            .or_else(|| self.unclaimed(&clean_desc))
            .or_else(|| self.entries.iter().position(MonitorEntry::is_unclaimed));

        let step = format_progress_step(
            &clean_act,
            actions,
            round,
            reporting,
            context_used,
            context_window,
        );

        let now = Instant::now();
        if let Some(i) = idx {
            let old_id = self.entries[i].id.clone();
            if old_id != call_id {
                if let Some(start) = self.started_at.remove(&old_id) {
                    self.started_at.insert(call_id.to_owned(), start);
                }
                if let Some(q) = self.queued_at.remove(&old_id) {
                    self.queued_at.insert(call_id.to_owned(), q);
                }
                if self.manager_ids.remove(&old_id) {
                    self.manager_ids.insert(call_id.to_owned());
                }
                self.entries[i].id = call_id.to_owned();
            }
            let entry = &mut self.entries[i];
            if !clean_desc.is_empty() {
                entry.title = clean_desc;
            }
            if !clean_model.is_empty() {
                entry.model = clean_model;
            }
            entry.activity = step;
            entry.state = state;
            entry.actions = actions;
            entry.round = round;
            entry.context_used = context_used;
            entry.context_window = context_window;
            if total_tokens > 0 {
                entry.total_tokens = total_tokens;
            }
            if let Some((in_use, limit, pos)) = slot_wait {
                entry.slot_in_use = Some(in_use);
                entry.slot_limit = Some(limit);
                entry.queue_position = Some(pos);
                // While waiting for a slot, keep active working timer frozen at 0
                // and track queue wait time independently.
                let q_start = self.queued_at.entry(call_id.to_owned()).or_insert(now);
                self.started_at.remove(call_id);
                entry.elapsed_ms = 0;
                entry.wait_elapsed_ms = q_start.elapsed().as_millis() as u64;
            } else {
                self.queued_at.remove(call_id);
                entry.queue_position = None;
                let work_start = self.started_at.entry(call_id.to_owned()).or_insert(now);
                let measured = work_start.elapsed().as_millis() as u64;
                entry.elapsed_ms = elapsed_ms.max(measured);
            }
        } else {
            let (work_ms, wait_ms) = if slot_wait.is_some() {
                self.queued_at.insert(call_id.to_owned(), now);
                (0, 0)
            } else {
                self.started_at.insert(call_id.to_owned(), now);
                (elapsed_ms, 0)
            };
            self.entries.push(MonitorEntry {
                id: call_id.to_owned(),
                kind: MonitorKind::Subagent,
                title: clean_desc,
                model: clean_model,
                activity: step,
                note: None,
                state,
                actions,
                round,
                context_used,
                context_window,
                total_tokens,
                elapsed_ms: work_ms,
                wait_elapsed_ms: wait_ms,
                slot_in_use: slot_wait.map(|(u, _, _)| u),
                slot_limit: slot_wait.map(|(_, l, _)| l),
                queue_position: slot_wait.map(|(_, _, p)| p),
            });
            self.trim_overflow();
        }
    }

    pub fn record_tool_finished(
        &mut self,
        name: &str,
        detail: &str,
        note: Option<&str>,
        failed: bool,
        elapsed_ms: u64,
    ) {
        let Some(kind) = MonitorKind::from_tool_name(name) else {
            return;
        };
        let title = clean_title(kind, detail);
        let state = if failed {
            MonitorState::Failed
        } else {
            MonitorState::Done
        };
        let summary_note = note
            .and_then(|n| n.lines().find(|l| !l.trim().is_empty()))
            .map(clean_inline)
            .filter(|s| !s.is_empty());

        let idx = self
            .entries
            .iter()
            .rposition(|e| e.kind == kind && e.state.is_active() && e.title == title)
            .or_else(|| {
                (kind == MonitorKind::Subagent)
                    .then(|| {
                        self.entries
                            .iter()
                            .rposition(|e| e.kind == kind && e.title == title)
                    })
                    .flatten()
            })
            .or_else(|| {
                self.entries
                    .iter()
                    .rposition(|e| e.kind == kind && e.state.is_active())
            });

        // A subagent that ran in this call has reported progress under its id.
        // One that has not went to the background: its own row says how it goes.
        if let Some(i) = idx
            && !failed
            && self.entries[i].is_unclaimed()
        {
            let placeholder = self.entries.remove(i);
            self.started_at.remove(&placeholder.id);
            return;
        }

        if let Some(i) = idx {
            let entry = &mut self.entries[i];
            self.queued_at.remove(&entry.id);
            let measured = self
                .started_at
                .remove(&entry.id)
                .map_or(0, |t| t.elapsed().as_millis() as u64);
            let was_active = entry.state.is_active();
            entry.state = state;
            if kind == MonitorKind::Subagent {
                if self.manager_ids.contains(&entry.id) {
                    if was_active && entry.elapsed_ms == 0 && entry.wait_elapsed_ms == 0 {
                        entry.elapsed_ms = measured;
                    }
                } else if entry.wait_elapsed_ms > 0 {
                    // Queued subagent never inherits the parent batch's wall time.
                    if entry.elapsed_ms == 0 {
                        entry.elapsed_ms = measured;
                    }
                } else if entry.elapsed_ms == 0 {
                    entry.elapsed_ms = if measured > 0 { measured } else { elapsed_ms };
                } else if measured > entry.elapsed_ms {
                    entry.elapsed_ms = measured;
                }
            } else {
                entry.elapsed_ms = elapsed_ms.max(measured);
            }
            if let Some(n) = &summary_note {
                entry.activity = n.clone();
                entry.note = Some(n.clone());
            } else if entry.activity == "starting"
                || entry.activity == "running"
                || entry.activity.starts_with("waiting for slot")
            {
                entry.activity = if failed {
                    "failed".to_owned()
                } else {
                    "completed".to_owned()
                };
            }
        } else {
            let id = format!("{name}:{title}:{}", self.entries.len());
            self.entries.push(MonitorEntry {
                id,
                kind,
                title,
                model: String::new(),
                activity: summary_note
                    .clone()
                    .unwrap_or_else(|| if failed { "failed" } else { "completed" }.to_owned()),
                note: summary_note,
                state,
                actions: 0,
                round: 0,
                context_used: 0,
                context_window: None,
                total_tokens: 0,
                elapsed_ms,
                wait_elapsed_ms: 0,
                slot_in_use: None,
                slot_limit: None,
                queue_position: None,
            });
            self.trim_overflow();
        }
    }

    /// Merge live or finished `AgentRow` snapshots from `SubagentManager`.
    pub fn sync_panel_rows(&mut self, rows: &[AgentRow]) {
        let mut any_running = false;
        let mut seen_indices = Vec::new();
        for row in rows.iter().filter(|r| !r.is_main) {
            let state = match row.status {
                AgentRowStatus::WaitingForSlot => MonitorState::WaitingForSlot,
                AgentRowStatus::Running => {
                    any_running = true;
                    MonitorState::Running
                }
                AgentRowStatus::WaitingApproval => MonitorState::WaitingApproval,
                AgentRowStatus::Idle => MonitorState::Done,
                AgentRowStatus::Failed => MonitorState::Failed,
                AgentRowStatus::Stopped => MonitorState::Cancelled,
            };
            let title = clean_title(MonitorKind::Subagent, &row.description);
            let clean_model = clean_inline(&row.model);
            let clean_act = clean_inline(&row.activity);
            let step = format_progress_step(
                &clean_act,
                row.actions,
                0,
                false,
                row.context_used,
                row.context_window,
            );
            // Two subagents can share a description, so only the id says which
            // row is whose. A finished one that has no row left stays away.
            let known = self.entries.iter().position(|e| e.id == row.id);
            if known.is_none() && !state.is_active() {
                continue;
            }
            if let Some(pos) = known.or_else(|| self.unclaimed(&title)) {
                let old_id = self.entries[pos].id.clone();
                if old_id != row.id {
                    self.started_at.remove(&old_id);
                    self.queued_at.remove(&old_id);
                    self.manager_ids.remove(&old_id);
                    self.entries[pos].id = row.id.clone();
                }
                self.manager_ids.insert(row.id.clone());
                let existing = &mut self.entries[pos];
                if !clean_model.is_empty() {
                    existing.model = clean_model;
                }
                existing.state = state;
                existing.actions = row.actions;
                existing.context_used = row.context_used;
                existing.context_window = row.context_window;
                if row.total_tokens > 0 {
                    existing.total_tokens = row.total_tokens;
                }
                existing.slot_in_use = row.slot_in_use;
                existing.slot_limit = row.slot_limit;
                existing.queue_position = row.queue_position;
                match state {
                    MonitorState::WaitingForSlot => {
                        self.started_at.remove(&row.id);
                        existing.elapsed_ms = 0;
                        existing.wait_elapsed_ms =
                            row.wait_elapsed_ms.max(existing.wait_elapsed_ms);
                    }
                    MonitorState::Running | MonitorState::WaitingApproval => {
                        self.queued_at.remove(&row.id);
                        existing.queue_position = None;
                        existing.elapsed_ms = row.elapsed_ms;
                        if row.wait_elapsed_ms > 0 {
                            existing.wait_elapsed_ms = row.wait_elapsed_ms;
                        }
                    }
                    MonitorState::Done | MonitorState::Failed | MonitorState::Cancelled => {
                        self.started_at.remove(&row.id);
                        self.queued_at.remove(&row.id);
                        existing.queue_position = None;
                        existing.elapsed_ms = row.elapsed_ms;
                        if row.wait_elapsed_ms > 0 {
                            existing.wait_elapsed_ms = row.wait_elapsed_ms;
                        }
                    }
                }
                if !step.is_empty() {
                    existing.activity = step;
                }
                seen_indices.push(pos);
            } else {
                self.manager_ids.insert(row.id.clone());
                self.entries.push(MonitorEntry {
                    id: row.id.clone(),
                    kind: MonitorKind::Subagent,
                    title,
                    model: clean_model,
                    activity: step,
                    note: None,
                    state,
                    actions: row.actions,
                    round: 0,
                    context_used: row.context_used,
                    context_window: row.context_window,
                    total_tokens: row.total_tokens,
                    elapsed_ms: if state == MonitorState::WaitingForSlot {
                        0
                    } else {
                        row.elapsed_ms
                    },
                    wait_elapsed_ms: row.wait_elapsed_ms,
                    slot_in_use: row.slot_in_use,
                    slot_limit: row.slot_limit,
                    queue_position: row.queue_position,
                });
                seen_indices.push(self.entries.len() - 1);
            }
        }
        // `SubagentManager::panel_snapshots` immediately drops `Completed` entries
        // while keeping `Running`, `WaitingForSlot`, `WaitingApproval`, and recent
        // `Failed`/`Stopped`. Any active `Subagent` entry missing from `rows`
        // has completed, save a call it has not heard of yet.
        for (idx, entry) in self.entries.iter_mut().enumerate() {
            if entry.kind == MonitorKind::Subagent
                && entry.state.is_active()
                && !entry.is_unclaimed()
                && !seen_indices.contains(&idx)
            {
                self.queued_at.remove(&entry.id);
                self.started_at.remove(&entry.id);
                entry.state = MonitorState::Done;
                entry.queue_position = None;
                if entry.activity.starts_with("waiting")
                    || entry.activity == "starting"
                    || entry.activity == "running"
                {
                    entry.activity = "completed".to_owned();
                }
            }
        }
        if any_running {
            self.advance_spinner();
        }
        self.trim_overflow();
    }

    /// The row of a call named `title` that has not said its id yet.
    fn unclaimed(&self, title: &str) -> Option<usize> {
        self.entries
            .iter()
            .position(|entry| entry.is_unclaimed() && entry.title == title)
    }

    fn trim_overflow(&mut self) {
        while self.entries.len() > MAX_MONITOR_ENTRIES {
            if let Some(done_idx) = self.entries.iter().position(|e| !e.state.is_active()) {
                let removed = self.entries.remove(done_idx);
                self.started_at.remove(&removed.id);
                self.queued_at.remove(&removed.id);
                self.manager_ids.remove(&removed.id);
            } else {
                let removed = self.entries.remove(0);
                self.started_at.remove(&removed.id);
                self.queued_at.remove(&removed.id);
                self.manager_ids.remove(&removed.id);
            }
        }
    }

    fn count(&self, state: MonitorState) -> usize {
        self.entries.iter().filter(|e| e.state == state).count()
    }

    fn all_research(&self) -> bool {
        !self.entries.is_empty() && self.entries.iter().all(|e| e.kind == MonitorKind::Research)
    }

    fn panel_title(&self) -> &'static str {
        if self.all_research() {
            "Research"
        } else {
            "Agents"
        }
    }

    /// What the footer says: `3 agents done`, `1 research failed`, or what is still going on.
    pub fn label(&self) -> String {
        let of_entries = |matching: Vec<&MonitorEntry>, what: &str| {
            let count = matching.len();
            let noun = if !matching.is_empty()
                && matching.iter().all(|e| e.kind == MonitorKind::Research)
            {
                "research"
            } else if count == 1 {
                "agent"
            } else {
                "agents"
            };
            format!("{count} {noun} {what}")
        };
        let by_state = |state: MonitorState| -> Vec<&MonitorEntry> {
            self.entries.iter().filter(|e| e.state == state).collect()
        };
        let running = by_state(MonitorState::Running);
        let waiting = by_state(MonitorState::WaitingForSlot);
        let approval = by_state(MonitorState::WaitingApproval);
        let failed = by_state(MonitorState::Failed);
        match running.len() {
            0 if self.entries.is_empty() => String::new(),
            _ if !approval.is_empty() => {
                let what = if approval.len() == 1 {
                    "needs approval"
                } else {
                    "need approval"
                };
                of_entries(approval, what)
            }
            0 if !waiting.is_empty() => of_entries(waiting, "waiting"),
            0 if !failed.is_empty() => of_entries(failed, "failed"),
            0 => of_entries(self.entries.iter().collect(), "done"),
            _ if !waiting.is_empty() => {
                format!(
                    "{}, {} waiting",
                    of_entries(running, "working"),
                    waiting.len()
                )
            }
            _ => of_entries(running, "working"),
        }
    }

    /// The list for a terminal without the workspace: one line while closed.
    pub fn render_lines(&self, width: usize, theme: Theme, styled: bool) -> Vec<String> {
        if self.collapsed && !self.entries.is_empty() && width >= 16 {
            let (mark, color) = self.overall_mark(theme);
            let row = ListRow {
                selected: false,
                mark,
                mark_color: color,
                title: self.panel_title(),
                detail: &self.summary(),
                time: "^T show",
            };
            return vec![
                DockList {
                    width,
                    theme,
                    styled,
                }
                .row(&row),
            ];
        }
        self.render_open(width, theme, styled, None)
    }

    /// The list in the workspace: nothing while it is closed, unless the arrow
    /// keys are in it. The footer has the count.
    pub fn render_dock_lines(
        &self,
        width: usize,
        theme: Theme,
        styled: bool,
        selected_id: Option<&str>,
    ) -> Vec<String> {
        if self.collapsed && selected_id.is_none() {
            return Vec::new();
        }
        self.render_open(width, theme, styled, selected_id)
    }

    fn overall_mark(&self, theme: Theme) -> (&'static str, Color) {
        let state = [
            MonitorState::Running,
            MonitorState::WaitingApproval,
            MonitorState::WaitingForSlot,
            MonitorState::Failed,
        ]
        .into_iter()
        .find(|&state| self.count(state) > 0)
        .unwrap_or(MonitorState::Done);
        state_mark(state, self.spinner_frame, theme)
    }

    fn summary(&self) -> String {
        let working = self.count(MonitorState::Running);
        let waiting = self.count(MonitorState::WaitingForSlot);
        let approval = self.count(MonitorState::WaitingApproval);
        let done = self.entries.len() - working - waiting - approval;
        let total_tokens = self.entries.iter().map(|e| e.total_tokens).sum();
        format_header_summary(
            &self.slot_summary,
            &self.entries,
            working,
            waiting,
            done,
            total_tokens,
        )
    }

    fn render_open(
        &self,
        width: usize,
        theme: Theme,
        styled: bool,
        selected_id: Option<&str>,
    ) -> Vec<String> {
        if self.entries.is_empty() || width < 16 {
            return Vec::new();
        }
        let list = DockList {
            width,
            theme,
            styled,
        };
        let mut out = vec![list.header(self.panel_title(), &self.summary(), "^T hide")];
        let shown = select_visible_entries(&self.entries, MAX_VISIBLE_ROWS, selected_id);
        let hidden = self.entries.len().saturating_sub(shown.len());
        for entry in shown {
            let selected = selected_id.is_some_and(|id| id == entry.id);
            out.push(render_entry_row(entry, self.spinner_frame, list, selected));
        }
        if hidden > 0 {
            out.push(list.note(&format!("… +{hidden} more")));
        }
        out
    }
}

fn select_visible_entries<'a>(
    entries: &'a [MonitorEntry],
    max_rows: usize,
    selected_id: Option<&str>,
) -> Vec<&'a MonitorEntry> {
    if entries.len() <= max_rows {
        return entries.iter().collect();
    }
    let mut selected: Vec<&MonitorEntry> = Vec::with_capacity(max_rows);
    for entry in entries.iter().filter(|e| e.state.is_active()) {
        if selected.len() >= max_rows {
            break;
        }
        selected.push(entry);
    }
    if selected.len() < max_rows {
        let remaining = max_rows - selected.len();
        let completed: Vec<&MonitorEntry> = entries
            .iter()
            .filter(|e| !e.state.is_active())
            .rev()
            .take(remaining)
            .collect();
        selected.extend(completed.into_iter().rev());
    }
    // The row the arrow keys stand on is always one of those shown.
    if let Some(id) = selected_id
        && !selected.iter().any(|entry| entry.id == id)
        && let Some(entry) = entries.iter().find(|entry| entry.id == id)
        && let Some(last) = selected.last_mut()
    {
        *last = entry;
    }
    selected
}

fn state_mark(state: MonitorState, spinner_frame: usize, theme: Theme) -> (&'static str, Color) {
    let palette = theme.palette;
    match state {
        MonitorState::Running => (
            SPINNER_FRAMES[spinner_frame % SPINNER_FRAMES.len()],
            palette.accent,
        ),
        MonitorState::WaitingForSlot => ("○", palette.warning),
        MonitorState::WaitingApproval => ("◇", palette.warning),
        MonitorState::Done => ("✓", palette.success),
        MonitorState::Failed => ("!", palette.danger),
        MonitorState::Cancelled => ("–", palette.muted),
    }
}

fn render_entry_row(
    entry: &MonitorEntry,
    spinner_frame: usize,
    list: DockList,
    selected: bool,
) -> String {
    let (mark, mark_color) = state_mark(entry.state, spinner_frame, list.theme);
    let activity = clean_inline(&entry.activity);
    let mut detail: Vec<String> = Vec::new();
    // The mark and the activity already say how a working or finished one is
    // doing.
    if !matches!(entry.state, MonitorState::Running | MonitorState::Done)
        && !activity.starts_with(entry.state.label())
    {
        detail.push(entry.state.label().to_owned());
    }
    if entry.kind == MonitorKind::Research {
        detail.push("research".to_owned());
    }
    let (step, rest) = activity.split_once(" · ").unwrap_or((&activity, ""));
    let told = match step {
        "completed" | "done" | "running" => rest,
        _ => &activity,
    };
    if !told.is_empty() {
        detail.push(told.to_owned());
    }
    let model = clean_inline(&entry.model);
    if !model.is_empty() {
        detail.push(model);
    }
    let time = match entry.state {
        MonitorState::WaitingForSlot if entry.wait_elapsed_ms > 0 => {
            format!("wait {}", format_elapsed_ms(entry.wait_elapsed_ms))
        }
        MonitorState::WaitingForSlot => String::new(),
        _ => format_elapsed_ms(entry.elapsed_ms),
    };
    list.row(&ListRow {
        selected,
        mark,
        mark_color,
        title: &clean_inline(&entry.title),
        detail: &detail.join(" · "),
        time: &time,
    })
}

fn format_header_summary(
    slots: &[SlotSummaryRow],
    entries: &[MonitorEntry],
    working: usize,
    waiting: usize,
    done: usize,
    total_tokens: u64,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let total_in_use: usize = slots.iter().map(|s| s.in_use).sum();
    let total_limit: usize = slots.iter().map(|s| s.limit).sum();
    let total_queued: usize = slots.iter().map(|s| s.queued).sum();

    let mut slot_bar: Option<String> = None;
    if working + waiting == 0 {
        // Nothing holds a slot; how it went is what there is to say.
    } else if total_limit > 0 {
        parts.push(format!("{total_in_use}/{total_limit} slots busy"));
        slot_bar = Some(slot_utilization_bar(
            total_in_use,
            total_limit,
            total_limit.clamp(4, 8),
        ));
        let w = waiting.max(total_queued);
        if w > 0 {
            parts.push(format!("{w} waiting"));
        }
    } else if let Some((in_use, limit)) = entries
        .iter()
        .find_map(|e| e.slot_in_use.zip(e.slot_limit))
        .filter(|&(_, l)| l > 0)
    {
        parts.push(format!("{in_use}/{limit} slots busy"));
        slot_bar = Some(slot_utilization_bar(in_use, limit, limit.clamp(4, 8)));
        if waiting > 0 {
            parts.push(format!("{waiting} waiting"));
        }
    } else {
        if working > 0 {
            parts.push(format!("{working} working"));
        }
        if waiting > 0 {
            parts.push(format!("{waiting} waiting"));
        }
    }
    if done > 0 && (working + waiting == 0 || total_limit == 0) {
        parts.push(format!("{done} done"));
    }
    if parts.is_empty() {
        parts.push(format!("{} total", entries.len()));
    }
    if total_tokens > 0 {
        parts.push(format!("{} tok", compact_count(total_tokens)));
    }
    if let Some(bar) = slot_bar {
        parts.push(bar);
    }
    parts.join(" · ")
}

fn clean_inline(raw: &str) -> String {
    safe(raw).split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_title(kind: MonitorKind, raw: &str) -> String {
    let cleaned = clean_inline(raw);
    if cleaned.is_empty() {
        kind.label().to_owned()
    } else {
        cleaned
    }
}

fn format_progress_step(
    activity: &str,
    actions: usize,
    round: usize,
    reporting: bool,
    context_used: usize,
    context_window: Option<usize>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if round > 0 && reporting {
        parts.push("reporting".to_owned());
    } else if !activity.is_empty() {
        parts.push(activity.to_owned());
    }
    if actions > 0 {
        parts.push(format!(
            "{actions} action{}",
            if actions == 1 { "" } else { "s" }
        ));
    }
    if context_used > 0
        && let Some(ctx) = format_context(context_used, context_window)
    {
        parts.push(format!("{ctx} ctx"));
    }
    parts.join(" · ")
}

fn format_elapsed_ms(ms: u64) -> String {
    if ms == 0 {
        String::new()
    } else if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let secs = ms / 1000;
        format!("{}m {:02}s", secs / 60, secs % 60)
    }
}

static SESSION_MONITOR: OnceLock<Mutex<SubagentMonitor>> = OnceLock::new();
static MONITOR_VERSION: AtomicU64 = AtomicU64::new(0);
static HAS_ACTIVE_ENTRIES: AtomicBool = AtomicBool::new(false);

fn sync_monitor_flags(mon: &SubagentMonitor) {
    let active = mon.entries.iter().any(|e| e.state.is_active());
    HAS_ACTIVE_ENTRIES.store(active, Ordering::Relaxed);
    MONITOR_VERSION.fetch_add(1, Ordering::Relaxed);
}

/// Lock-free monotonic version counter for avoiding redundant dock rebuilds.
pub fn session_version() -> u64 {
    MONITOR_VERSION.load(Ordering::Relaxed)
}

/// Lock-free check for whether any subagent or research task is actively running.
pub fn has_active_entries() -> bool {
    HAS_ACTIVE_ENTRIES.load(Ordering::Relaxed)
}

fn session_monitor_slot() -> &'static Mutex<SubagentMonitor> {
    SESSION_MONITOR.get_or_init(|| Mutex::new(SubagentMonitor::new()))
}

pub fn record_tool_started(name: &str, detail: &str) {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.record_tool_started(name, detail);
        sync_monitor_flags(&mon);
    }
}

pub fn record_subagent_progress(input: SubagentProgressInput<'_>) {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.record_subagent_progress(input);
        sync_monitor_flags(&mon);
    }
}

pub fn record_tool_finished(
    name: &str,
    detail: &str,
    note: Option<&str>,
    failed: bool,
    elapsed_ms: u64,
) {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.record_tool_finished(name, detail, note, failed, elapsed_ms);
        sync_monitor_flags(&mon);
    }
}

pub fn sync_panel_rows(rows: &[AgentRow]) {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.sync_panel_rows(rows);
        sync_monitor_flags(&mon);
    }
}

pub fn sync_slot_summary(slots: &[SlotSummaryRow]) {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.sync_slot_summary(slots);
        sync_monitor_flags(&mon);
    }
}

pub fn toggle_session_collapsed() -> bool {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        let collapsed = mon.toggle_collapsed();
        sync_monitor_flags(&mon);
        collapsed
    } else {
        false
    }
}

/// Whether the session monitor currently tracks any active or recent subagents.
pub fn has_session_entries() -> bool {
    session_monitor_slot()
        .lock()
        .is_ok_and(|mon| !mon.is_empty())
}

/// Leave out the calls of a turn that has ended.
pub fn end_calls() {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.end_calls();
        sync_monitor_flags(&mon);
    }
}

/// Leave only what still runs: a new turn starts.
pub fn drop_finished() {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.drop_finished();
        sync_monitor_flags(&mon);
    }
}

pub fn clear_session_monitor() {
    if let Ok(mut mon) = session_monitor_slot().lock() {
        mon.clear();
        sync_monitor_flags(&mon);
    }
}

/// The list for a terminal without the workspace.
pub fn render_session_dock_lines(width: usize, active_theme: Theme, styled: bool) -> Vec<String> {
    session_monitor_slot().lock().map_or_else(
        |_| Vec::new(),
        |mon| mon.render_lines(width, active_theme, styled),
    )
}

/// The open list in the workspace, with the row `selected_id` chosen.
pub fn render_session_dock_lines_in_workspace(
    width: usize,
    active_theme: Theme,
    styled: bool,
    selected_id: Option<&str>,
) -> Vec<String> {
    session_monitor_slot().lock().map_or_else(
        |_| Vec::new(),
        |mon| mon.render_dock_lines(width, active_theme, styled, selected_id),
    )
}

/// What the footer says about the agents.
pub fn session_label() -> String {
    session_monitor_slot()
        .lock()
        .map_or_else(|_| String::new(), |mon| mon.label())
}

/// Owned snapshot of monitored entries and slot usage for the TUI sidebar.
#[derive(Clone, Debug, Default)]
pub struct SessionSnapshot {
    pub entries: Vec<MonitorEntry>,
    pub slots: Vec<SlotSummaryRow>,
}

/// Snapshot the current session monitor state for read-only rendering.
pub fn session_snapshot() -> SessionSnapshot {
    session_monitor_slot().lock().map_or_else(
        |_| SessionSnapshot::default(),
        |mon| SessionSnapshot {
            entries: mon.entries().to_vec(),
            slots: mon.slot_summary().to_vec(),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    #[test]
    fn monitor_tracks_running_progress_done_failed_and_collapse_toggle() {
        let mut mon = SubagentMonitor::new();
        mon.record_tool_started("research", "plan");
        mon.record_tool_started("subagent", "Diagnose helper verdict forgery");
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "call_1",
            description: "Diagnose helper verdict forgery",
            model: "sonnet-4",
            activity: "reading auth.rs",
            actions: 3,
            round: 2,
            reporting: false,
            context_used: 12_000,
            context_window: Some(64_000),
            total_tokens: 4_500,
            elapsed_ms: 1_400,
            waiting_approval: false,
            slot_wait: None,
        });

        assert_eq!(mon.len(), 2);
        assert_eq!(mon.entries()[0].kind, MonitorKind::Research);
        assert_eq!(mon.entries()[0].state, MonitorState::Running);
        assert_eq!(mon.entries()[1].id, "call_1");
        assert_eq!(mon.entries()[1].state, MonitorState::Running);
        assert_eq!(mon.entries()[1].model, "sonnet-4");
        assert_eq!(mon.entries()[1].total_tokens, 4_500);
        assert!(mon.entries()[1].activity.starts_with("reading auth.rs"));

        let dark = Theme::dark_truecolor();
        // Defaults to minimized so the drawer starts as a 1-row strip.
        assert!(mon.collapsed());
        let initial_collapsed = mon.render_lines(110, dark, false);
        assert_eq!(initial_collapsed.len(), 1);
        assert!(
            initial_collapsed[0].ends_with("^T show"),
            "{initial_collapsed:?}"
        );
        assert!(mon.render_dock_lines(110, dark, false, None).is_empty());
        assert_eq!(mon.label(), "2 agents working");
        assert!(!mon.toggle_collapsed());

        let expanded = mon.render_lines(110, dark, false);
        assert_eq!(expanded.len(), 3, "{expanded:?}");
        assert!(
            expanded[0].contains("Agents  2 working · 4.5k tok"),
            "{expanded:?}"
        );
        assert!(expanded[1].contains("plan  research"), "{expanded:?}");
        assert!(
            expanded[2].contains("Diagnose helper verdict forgery  reading auth.rs · 3 actions"),
            "{expanded:?}"
        );
        assert!(expanded[2].contains("sonnet-4"), "{expanded:?}");
        assert!(expanded[2].contains("1.4s"), "{expanded:?}");

        mon.record_tool_finished("research", "plan", Some("3 findings"), false, 420);
        mon.record_tool_finished(
            "subagent",
            "Diagnose helper verdict forgery",
            Some("exit failed"),
            true,
            2_100,
        );
        assert_eq!(mon.entries()[0].state, MonitorState::Done);
        assert_eq!(mon.entries()[1].state, MonitorState::Failed);

        let updated = mon.render_lines(110, dark, false);
        assert!(updated[0].contains("Agents  2 done"), "{updated:?}");
        assert!(updated[1].contains("✓ plan  research"), "{updated:?}");
        assert!(
            updated[2].contains("! Diagnose helper verdict forgery  failed"),
            "{updated:?}"
        );
        assert_eq!(mon.label(), "1 agent failed");

        assert!(mon.toggle_collapsed());
        let collapsed = mon.render_lines(110, dark, false);
        assert_eq!(collapsed.len(), 1);
        assert!(collapsed[0].ends_with("^T show"), "{collapsed:?}");
        assert!(!mon.toggle_collapsed());
    }

    #[test]
    fn research_only_monitor_labels_panel_and_footer_as_research() {
        let mut mon = SubagentMonitor::new();
        mon.record_tool_started("research", "observe");
        mon.record_tool_started("research", "status");
        assert_eq!(mon.label(), "2 research working");

        mon.record_tool_finished("research", "observe", Some("ambiguous anchor"), true, 400);
        mon.record_tool_finished("research", "status", None, false, 400);
        assert_eq!(mon.label(), "1 research failed");

        let dark = Theme::dark_truecolor();
        let collapsed = mon.render_lines(110, dark, false);
        assert!(collapsed[0].contains("Research  2 done"), "{collapsed:?}");

        mon.toggle_collapsed();
        let expanded = mon.render_lines(110, dark, false);
        assert!(expanded[0].contains("Research  2 done"), "{expanded:?}");
    }

    #[test]
    fn control_center_distinguishes_waiting_for_slot_from_working_and_freezes_work_timer() {
        let mut mon = SubagentMonitor::new();
        mon.toggle_collapsed();
        mon.sync_slot_summary(&[SlotSummaryRow {
            endpoint_key: "local".into(),
            in_use: 1,
            limit: 1,
            queued: 1,
        }]);
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "c_work",
            description: "Inspect auth",
            model: "sonnet-4",
            activity: "thinking",
            actions: 2,
            round: 1,
            reporting: false,
            context_used: 8_000,
            context_window: Some(100_000),
            total_tokens: 12_400,
            elapsed_ms: 11_200,
            waiting_approval: false,
            slot_wait: None,
        });
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "c_wait",
            description: "Inspect billing",
            model: "haiku-4",
            activity: "waiting for slot (1/1 slots busy · #1)",
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: Some(100_000),
            total_tokens: 0,
            elapsed_ms: 9_999,
            waiting_approval: false,
            slot_wait: Some((1, 1, 1)),
        });

        // Waiting-for-slot must keep active working timer frozen at 0!
        assert_eq!(mon.entries()[0].state, MonitorState::Running);
        assert_eq!(mon.entries()[0].elapsed_ms, 11_200);
        assert_eq!(mon.entries()[1].state, MonitorState::WaitingForSlot);
        assert_eq!(mon.entries()[1].elapsed_ms, 0);

        let lines = mon.render_dock_lines(110, Theme::dark_truecolor(), false, Some("c_wait"));
        let joined = lines.join("\n");
        assert!(
            joined.contains("Agents  1/1 slots busy · 1 waiting · 12.4k tok"),
            "{joined}"
        );
        assert!(joined.contains("8.0k/100k ctx · sonnet-4"), "{joined}");
        assert_eq!(mon.label(), "1 agent working, 1 waiting");
        assert!(joined.contains("11.2s"), "{joined}");
        assert!(
            joined.contains("› ○ Inspect billing  waiting for slot"),
            "{joined}"
        );
        assert!(!joined.contains("10.0s"), "{joined}");
    }

    #[test]
    fn control_center_sanitizes_controls_and_stays_in_its_width() {
        let mut mon = SubagentMonitor::new();
        mon.toggle_collapsed();
        mon.sync_slot_summary(&[SlotSummaryRow {
            endpoint_key: "local".into(),
            in_use: 1,
            limit: 2,
            queued: 1,
        }]);
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "c_esc",
            description: "Inspect\nauth\tmodule\x1b[31m!\x1b[0m",
            model: "sonnet\n-4\x1b]0;bad\x07",
            activity: "read\tfile\nline\x1b[2J",
            actions: 2,
            round: 1,
            reporting: false,
            context_used: 4_000,
            context_window: Some(100_000),
            total_tokens: 3_200,
            elapsed_ms: 1_500,
            waiting_approval: false,
            slot_wait: None,
        });
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "c_wait_esc",
            description: "Queue\nworker\t2",
            model: "haiku\t4",
            activity: "waiting\nfor\tslot",
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: None,
            total_tokens: 0,
            elapsed_ms: 0,
            waiting_approval: false,
            slot_wait: Some((1, 2, 1)),
        });

        let width = 100usize;
        let lines = mon.render_lines(width, Theme::dark_truecolor(), false);
        assert_eq!(lines.len(), 3, "{lines:?}");
        for (i, line) in lines.iter().enumerate() {
            assert!(!line.contains('\n'), "line {i} contained newline: {line:?}");
            assert!(!line.contains('\r'), "line {i} contained CR: {line:?}");
            assert!(!line.contains('\t'), "line {i} contained tab: {line:?}");
            assert!(!line.contains('\x1b'), "line {i} contained ESC: {line:?}");
            assert!(!line.contains('\x07'), "line {i} contained BEL: {line:?}");
            assert!(line.width() <= width, "line {i} is too wide: {line:?}");
        }
        assert_eq!(lines[0].width(), width);
    }

    #[test]
    fn queued_subagent_never_inherits_parent_batch_wall_time() {
        let mut mon = SubagentMonitor::new();
        mon.record_tool_started("subagent", "fg1");
        mon.record_tool_started("subagent", "fg2");

        // fg2 sits waiting for slot while fg1 executes for 2 seconds.
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "call_fg1",
            description: "fg1",
            model: "sonnet-4",
            activity: "thinking",
            actions: 1,
            round: 1,
            reporting: false,
            context_used: 4_000,
            context_window: Some(100_000),
            total_tokens: 1_200,
            elapsed_ms: 2_000,
            waiting_approval: false,
            slot_wait: None,
        });
        mon.record_subagent_progress(SubagentProgressInput {
            call_id: "call_fg2",
            description: "fg2",
            model: "sonnet-4",
            activity: "waiting for slot (1/1 slots busy · #1)",
            actions: 0,
            round: 0,
            reporting: false,
            context_used: 0,
            context_window: Some(100_000),
            total_tokens: 0,
            elapsed_ms: 0,
            waiting_approval: false,
            slot_wait: Some((1, 1, 1)),
        });

        // Simulated manager sync records fg2 finished with 90ms active work time
        // (and 2000ms wait time), then parent batch ToolFinished arrives with wall_ms=2100.
        mon.sync_panel_rows(&[
            AgentRow {
                id: "call_fg1".into(),
                session_id: "s1".into(),
                description: "fg1".into(),
                model: "sonnet-4".into(),
                activity: "done".into(),
                actions: 1,
                context_used: 4_000,
                context_window: Some(100_000),
                total_tokens: 1_200,
                elapsed_ms: 2_000,
                wait_elapsed_ms: 0,
                slot_in_use: None,
                slot_limit: None,
                queue_position: None,
                status: AgentRowStatus::Idle,
                is_main: false,
            },
            AgentRow {
                id: "call_fg2".into(),
                session_id: "s2".into(),
                description: "fg2".into(),
                model: "sonnet-4".into(),
                activity: "done".into(),
                actions: 1,
                context_used: 2_000,
                context_window: Some(100_000),
                total_tokens: 450,
                elapsed_ms: 90,
                wait_elapsed_ms: 2_000,
                slot_in_use: None,
                slot_limit: None,
                queue_position: None,
                status: AgentRowStatus::Idle,
                is_main: false,
            },
        ]);

        // Parent batch ToolFinished fires with 2100ms wall time for both!
        mon.record_tool_finished("subagent", "fg1", Some("ok"), false, 2_100);
        mon.record_tool_finished("subagent", "fg2", Some("ok"), false, 2_100);

        assert_eq!(mon.entries().len(), 2, "{:?}", mon.entries());
        assert_eq!(mon.entries()[0].elapsed_ms, 2_000);
        assert_eq!(mon.entries()[1].elapsed_ms, 90);
        assert_eq!(mon.entries()[1].total_tokens, 450);
    }

    fn row(id: &str, title: &str, status: AgentRowStatus) -> AgentRow {
        AgentRow {
            id: id.into(),
            session_id: format!("session-{id}"),
            description: title.into(),
            model: String::new(),
            activity: String::new(),
            actions: 0,
            context_used: 0,
            context_window: None,
            total_tokens: 0,
            elapsed_ms: 0,
            wait_elapsed_ms: 0,
            slot_in_use: None,
            slot_limit: None,
            queue_position: None,
            status,
            is_main: false,
        }
    }

    #[test]
    fn subagents_of_one_name_keep_a_row_each_until_the_next_turn() {
        let ids = |mon: &SubagentMonitor| -> Vec<String> {
            mon.entries().iter().map(|e| e.id.clone()).collect()
        };
        let mut mon = SubagentMonitor::new();
        mon.record_tool_started("subagent", "review");
        mon.record_tool_started("subagent", "review");
        let running = [
            row("a", "review", AgentRowStatus::Running),
            row("b", "review", AgentRowStatus::Running),
        ];
        mon.sync_panel_rows(&running);
        assert_eq!(ids(&mon), ["a", "b"]);

        let later = [
            row("a", "review", AgentRowStatus::Idle),
            row("b", "review", AgentRowStatus::Running),
        ];
        mon.sync_panel_rows(&later);
        assert_eq!(mon.entries()[0].state, MonitorState::Done);
        mon.drop_finished();
        mon.sync_panel_rows(&later);
        assert_eq!(ids(&mon), ["b"], "what finished last turn stays away");
    }

    #[test]
    fn a_background_subagent_has_one_row() {
        let mut monitor = SubagentMonitor::new();
        monitor.record_tool_started("subagent", "helper");
        monitor.record_tool_finished("subagent", "helper", None, false, 2);
        monitor.sync_panel_rows(&[row("a", "helper", AgentRowStatus::Running)]);
        assert_eq!(monitor.len(), 1);
        assert_eq!(monitor.entries()[0].state, MonitorState::Running);
    }

    #[test]
    fn a_call_the_manager_has_not_heard_of_yet_is_not_done() {
        let mut monitor = SubagentMonitor::new();
        monitor.record_tool_started("subagent", "first");
        monitor.record_tool_started("subagent", "second");
        let first = row("a", "first", AgentRowStatus::Running);
        let second = row("b", "second", AgentRowStatus::WaitingForSlot);
        monitor.sync_panel_rows(std::slice::from_ref(&first));
        assert!(
            monitor
                .entries()
                .iter()
                .all(|entry| entry.state.is_active())
        );
        monitor.sync_panel_rows(&[first, second]);
        assert_eq!(monitor.len(), 2);
    }

    #[test]
    fn a_stopped_turn_leaves_no_call_behind() {
        let mut monitor = SubagentMonitor::new();
        monitor.record_tool_started("subagent", "never started");
        monitor.record_tool_started("research", "review");
        monitor.record_tool_started("subagent", "helper");
        monitor.sync_panel_rows(&[row("a", "helper", AgentRowStatus::Running)]);
        monitor.end_calls();
        let left: Vec<_> = monitor.entries().iter().map(|e| e.id.as_str()).collect();
        assert_eq!(left, ["a"]);
    }

    #[test]
    fn the_selected_subagent_is_always_shown() {
        let mut mon = SubagentMonitor::new();
        mon.toggle_collapsed();
        let rows: Vec<_> = (0..9)
            .map(|i| {
                row(
                    &format!("c{i}"),
                    &format!("job {i}"),
                    AgentRowStatus::Running,
                )
            })
            .collect();
        mon.sync_panel_rows(&rows);
        let shown = |id| {
            mon.render_dock_lines(100, Theme::dark_truecolor(), false, Some(id))
                .join("\n")
        };
        assert!(!shown("c0").contains("job 8"));
        let last = shown("c8");
        assert!(last.contains("job 8") && last.contains("+3 more"), "{last}");
    }
}
