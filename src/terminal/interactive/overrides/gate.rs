//! `llama-gate` model-swap wait and pre-warm helpers.

use anyhow::Result;
use builder::terminal::ui;
use builder_provider::{Endpoint, GateStatus, GateSwitchError, Provider};
use console::style;
use std::future::Future;
use std::time::Instant;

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
    let _busy = builder::terminal::tui::start_working_task(msg);
    let cancel_raw = async {
        if !builder::terminal::tui::is_active() {
            std::future::pending::<()>().await;
        }
        loop {
            builder::terminal::tui::tick_working();
            let cancelled = tokio::task::spawn_blocking(|| {
                use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
                if event::poll(std::time::Duration::from_millis(60)).unwrap_or(false)
                    && let Ok(Event::Key(key)) = event::read()
                    && key.kind != KeyEventKind::Release
                {
                    let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
                        && matches!(key.code, KeyCode::Char('c' | 'C'));
                    return ctrl_c || key.code == KeyCode::Esc;
                }
                false
            })
            .await
            .unwrap_or(false);
            if cancelled {
                return;
            }
        }
    };
    tokio::select! {
        result = swap => Ok(Some(result)),
        _ = cancel_raw => Ok(None),
        signal = tokio::signal::ctrl_c() => {
            signal?;
            Ok(None)
        }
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
