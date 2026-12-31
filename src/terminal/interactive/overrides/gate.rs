//! `llama-gate` model-swap wait and pre-warm helpers.

use anyhow::Result;
use builder::terminal::{
    tui::{self, events},
    ui,
};
use builder_provider::{Endpoint, GateStatus, GateSwitchError, Provider};
use console::style;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use std::future::Future;
use std::time::{Duration, Instant};

/// Await `swap`, the load of `model` on a `llama-gate`, telling the user it is
/// under way. Ctrl+C abandons the wait: `None`, with the swap dropped. That is
/// safe, because the endpoint does not know which model the host serves after
/// a swap that did not finish and checks before its next request.
pub(crate) async fn await_gate_swap<T>(
    model: &str,
    swap: impl Future<Output = T>,
) -> Result<Option<T>> {
    await_gate_swap_with_label(model, "skip", swap).await
}

/// Same as [`await_gate_swap`], naming the Ctrl+C action (e.g. `"skip"` for
/// pre-warm, `"stop"` for a `/review` panel).
pub(crate) async fn await_gate_swap_with_label<T>(
    model: &str,
    cancel_label: &str,
    swap: impl Future<Output = T>,
) -> Result<Option<T>> {
    let msg = format!(
        "Switching llama-gate to {} (~1–2 min; Ctrl+C to {cancel_label})…",
        ui::safe(model)
    );
    tui_eprintln!("  {msg}");
    let _busy = tui::start_working_task(msg);
    tokio::select! {
        result = swap => Ok(Some(result)),
        () = cancelled_by_key() => Ok(None),
        signal = tokio::signal::ctrl_c() => {
            signal?;
            Ok(None)
        }
    }
}

/// Resolves when Ctrl+C or Esc is pressed in the full-screen chat, where Ctrl+C
/// is a key and not a signal, and keeps the working banner moving meanwhile.
/// What else is typed is left for the message box.
pub(crate) async fn cancelled_by_key() {
    if !tui::is_active() {
        return std::future::pending().await;
    }
    let mut typed = StashedKeys::new();
    loop {
        if poll_cancel_key(Duration::from_millis(60), &mut typed).await {
            return;
        }
    }
}

/// Poll once for up to `wait` in TUI raw mode, returning `true` when the user
/// pressed Ctrl+C or Esc. Any other typed keys or pastes are preserved in
/// `stashed` and returned to the event queue on flush/drop.
///
/// Always awaits the single `spawn_blocking` poll to completion so callers in
/// polling loops never spawn overlapping stdin polls or race interactive prompts.
pub(crate) async fn poll_cancel_key(wait: Duration, stashed: &mut StashedKeys) -> bool {
    tui::tick_working();
    let ready = tokio::task::spawn_blocking(move || events::poll(wait));
    if !matches!(ready.await, Ok(Ok(true))) {
        return false;
    }
    match events::read() {
        Ok(Some(Event::Key(key))) if key.kind != KeyEventKind::Release => {
            let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('c' | 'C'));
            if ctrl_c || key.code == KeyCode::Esc {
                return true;
            }
            stashed.0.push(Event::Key(key));
        }
        Ok(Some(event @ Event::Paste(_))) => stashed.0.push(event),
        _ => {}
    }
    false
}

/// Keys read while waiting, given back when flushed or when the wait ends.
pub(crate) struct StashedKeys(Vec<Event>);

impl StashedKeys {
    pub(crate) fn new() -> Self {
        Self(Vec::new())
    }

    pub(crate) fn flush(&mut self) {
        if !self.0.is_empty() {
            events::unread(self.0.drain(..));
        }
    }
}

impl Drop for StashedKeys {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Pre-warm `llama-gate` for `chosen` when `gate` says a swap would load it.
/// Ctrl+C cancels waiting and leaves the session override intact for lazy
/// switching on the next request.
pub(crate) async fn prewarm_gate_if_needed(
    endpoint: &Endpoint,
    gate: Option<&GateStatus>,
    chosen: &str,
) -> Result<()> {
    if !gate.is_some_and(|gate| gate.would_load(chosen)) {
        return Ok(());
    }
    let started = Instant::now();
    match await_gate_swap(chosen, endpoint.switch_model(chosen)).await? {
        Some(Ok(true)) => {
            tui_println!(
                "  Switched llama-gate to '{}' in {:.1}s.",
                ui::safe(chosen),
                started.elapsed().as_secs_f64()
            );
            Ok(())
        }
        Some(Ok(false)) => {
            tui_println!("  Model '{}' is already loaded.", ui::safe(chosen));
            Ok(())
        }
        Some(Err(err)) => {
            if matches!(
                err.downcast_ref::<GateSwitchError>(),
                Some(GateSwitchError::InvalidModel { .. })
            ) {
                Err(err)
            } else {
                tui_eprintln!(
                    "  {} llama-gate switch failed: {} (continuing with session selection)",
                    style("!").yellow(),
                    ui::safe(&format!("{err:#}"))
                );
                Ok(())
            }
        }
        None => {
            tui_println!(
                "  Skipped pre-warm; {} will load on next request.",
                ui::safe(chosen)
            );
            Ok(())
        }
    }
}
