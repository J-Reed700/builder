//! Spinner, summary progress bar, and live model-activity tracking.
use super::{Renderer, format::short_duration, tool_row::tool_label};
use crate::presentation::{subagent_activity, subagent_round};
use crate::terminal::ui::safe;
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

const NO_MODEL_ACTIVITY: u64 = u64::MAX;
/// The longest model-activity label.
const WAITING: &str = "waiting for response";
/// Columns a spinner line spends around its message: the indent and glyph
/// before it, and the elapsed time after it.
const SPINNER_CHROME: usize = 14;
/// Columns the model-activity suffix adds after the elapsed time: the three
/// of " · ", then the label.
const ACTIVITY_CHROME: usize = 3 + WAITING.len();
/// The status while compacting, when a request's size would be stale or absent.
pub(super) const SUMMARIZING: &str = "Summarizing context · ctrl+c cancel";

#[derive(Clone)]
pub(super) struct ModelActivity(Arc<AtomicU64>);

impl ModelActivity {
    pub(super) fn new() -> Self {
        Self(Arc::new(AtomicU64::new(NO_MODEL_ACTIVITY)))
    }

    pub(super) fn record(&self, elapsed: std::time::Duration) {
        let millis = elapsed.as_millis().min(u128::from(u64::MAX - 1)) as u64;
        self.0.store(millis, Ordering::Relaxed);
    }

    pub(super) fn label(&self, elapsed: std::time::Duration) -> String {
        let last = self.0.load(Ordering::Relaxed);
        if last == NO_MODEL_ACTIVITY {
            return WAITING.into();
        }
        let quiet = elapsed.as_millis().saturating_sub(u128::from(last));
        if quiet < 2_000 {
            "receiving now".into()
        } else {
            format!(
                "no data for {}",
                short_duration(
                    std::time::Duration::from_millis(quiet.min(u128::from(u64::MAX)) as u64)
                        .as_secs_f64()
                )
            )
        }
    }
}

impl Renderer {
    /// The status line for running tools. A redraw keeps the group's elapsed
    /// time, and while a subagent runs it says whether its model is sending.
    pub(super) fn start_running_spinner(&mut self) {
        self.clear_spinner();
        let message = self.running_message();
        let subagent = self
            .running
            .iter()
            .any(|(name, _)| name == builder_tools::SUBAGENT_TOOL);
        self.start_spinner(message, subagent);
        if let Some(started) = self.tool_started_at {
            self.spinner = self
                .spinner
                .take()
                .map(|spinner| spinner.with_elapsed(started.elapsed()));
        }
    }

    /// One spinner line for whatever is running: a single tool, a parallel
    /// group, or subagents with their latest activity.
    pub(super) fn running_message(&self) -> String {
        let subagents = self
            .running
            .iter()
            .filter(|(name, _)| name == builder_tools::SUBAGENT_TOOL)
            .count();
        let latest = self.subagents.values().max_by_key(|status| status.actions);
        match (self.running.as_slice(), latest) {
            ([(name, detail)], None) => {
                let label = tool_label(name);
                match self.fit(detail, label.len() + 36) {
                    detail if detail.is_empty() => format!("{label} · ctrl+c cancel"),
                    detail => format!("{label}  {detail} · ctrl+c cancel"),
                }
            }
            ([_], Some(status)) => {
                let ctx = crate::terminal::input::subagents::format_context(
                    status.context_used,
                    status.context_window,
                )
                .map(|c| format!(" · {c}"))
                .unwrap_or_default();
                format!(
                    "Subagent  {} · {} · {} actions{ctx} · {} · ctrl+c cancel",
                    status.description,
                    subagent_round(status.round, status.reporting),
                    status.actions,
                    subagent_activity(&status.activity)
                )
            }
            (running, Some(status)) => {
                let ctx = crate::terminal::input::subagents::format_context(
                    status.context_used,
                    status.context_window,
                )
                .map(|c| format!(" · {c}"))
                .unwrap_or_default();
                format!(
                    "{} running ({subagents} subagents, {} actions) · {}: {}{ctx} · ctrl+c cancel",
                    running.len(),
                    self.subagents.values().map(|s| s.actions).sum::<usize>(),
                    status.description,
                    subagent_activity(&status.activity)
                )
            }
            (running, None) => format!(
                "Running {} actions in parallel · ctrl+c cancel",
                running.len()
            ),
        }
    }

    /// The current request size, calibrated by the server's last usage report
    /// when there is one. Silence during a long prompt is expected work, not a hang.
    pub(super) fn prompt_size(&self) -> String {
        match self.prompt_tokens {
            0 => "the conversation".to_owned(),
            tokens if tokens < 1000 => format!("a ~{tokens}-token prompt"),
            tokens => format!("a ~{}k-token prompt", tokens / 1000),
        }
    }

    /// Clip a spinner message so the whole spinner line, model activity
    /// included, fits one terminal row and redraws in place.
    pub(super) fn spinner_fit(&self, message: &str) -> String {
        let activity = if self.model_activity.is_some() {
            ACTIVITY_CHROME
        } else {
            0
        };
        self.fit(message, SPINNER_CHROME + activity)
    }

    /// Clip untrusted tool text to the remaining terminal width.
    pub(super) fn fit(&self, text: &str, used: usize) -> String {
        let width = (console::Term::stderr().size().1 as usize).saturating_sub(used);
        crate::terminal::input::layout::ellipsize(&safe(text), width.clamp(12, 88))
    }

    pub(super) fn clear_spinner(&mut self) {
        if let Some(spinner) = self.spinner.take() {
            spinner.finish_and_clear();
        }
        self.model_activity = None;
        self.summary_bar = false;
    }

    pub(super) fn start_summary_bar(&mut self) {
        let bar = indicatif::ProgressBar::new(1000);
        bar.set_style(
            indicatif::ProgressStyle::with_template(
                "  {spinner:.cyan} Summarizing {bar:28.117/238} {percent:>3}%  {msg:.dim} · {elapsed:.dim} · ctrl+c cancel",
            )
            .expect("static progress template")
            .progress_chars("━╸─")
            .tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]),
        );
        bar.enable_steady_tick(std::time::Duration::from_millis(120));
        self.spinner = Some(bar);
        self.summary_bar = true;
    }

    pub(super) fn start_spinner(&mut self, message: String, tracks_activity: bool) {
        let spinner = indicatif::ProgressBar::new_spinner();
        let style = if tracks_activity {
            let activity = ModelActivity::new();
            let display = activity.clone();
            self.model_activity = Some(activity);
            indicatif::ProgressStyle::with_template(
                "  {spinner:.cyan} {msg}  {elapsed:.dim} · {activity:.dim}",
            )
            .expect("static progress template")
            .with_key(
                "activity",
                move |state: &indicatif::ProgressState, writer: &mut dyn std::fmt::Write| {
                    let _ = writer.write_str(&display.label(state.elapsed()));
                },
            )
        } else {
            self.model_activity = None;
            indicatif::ProgressStyle::with_template("  {spinner:.cyan} {msg}  {elapsed:.dim}")
                .expect("static progress template")
        };
        spinner.set_style(style.tick_strings(&["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"]));
        spinner.set_message(self.spinner_fit(&message));
        spinner.enable_steady_tick(std::time::Duration::from_millis(120));
        self.spinner = Some(spinner);
    }

    pub(super) fn record_model_activity(&self) {
        if let (Some(activity), Some(spinner)) = (&self.model_activity, &self.spinner) {
            activity.record(spinner.elapsed());
            spinner.tick();
        }
    }
}
