//! `/cost`: what the session has used of each model, from the store's ledger.
use anyhow::Result;
use builder::terminal::{tui, ui};
use builder_app::agent::Agent;
use builder_core::domain::usage::UsageRepository;
use builder_provider::Endpoint;
use builder_store::{ModelUsage, Store};

pub(super) fn print_cost_panel(agent: &Agent<Endpoint>, store: &Store) -> Result<()> {
    let usage = store.session_usage(&agent.session)?;
    let rows = usage_rows(&usage);
    let w = if tui::is_active() {
        (usize::from(tui::terminal_size().0).saturating_sub(8)).clamp(32, 92)
    } else {
        ui::panel::width()
    };
    let rendered = ui::panel::render(
        "Usage",
        &format!(
            "session {}",
            agent.session.chars().take(8).collect::<String>()
        ),
        &rows,
        w,
    );
    tui::out::card("Usage", tui::state::SystemTone::Accent, &rendered);
    Ok(())
}

/// `calls · prompt (cached) · output tokens` for one line of the panel.
fn describe(calls: u64, prompt: u64, cached: u64, output: u64) -> String {
    format!(
        "{calls} calls · {} prompt ({} cached) · {} output tokens",
        ui::panel::count(prompt as usize),
        ui::panel::count(cached as usize),
        ui::panel::count(output as usize),
    )
}

fn usage_rows(usage: &[ModelUsage]) -> Vec<ui::panel::Row> {
    if usage.is_empty() {
        return vec![ui::panel::note("No model calls recorded yet.")];
    }
    let total = |count: fn(&ModelUsage) -> u64| usage.iter().map(count).sum::<u64>();
    let mut rows = vec![
        ui::panel::section("Total"),
        ui::panel::field(
            "All models",
            describe(
                total(|u| u.calls),
                total(|u| u.prompt_tokens),
                total(|u| u.cached_tokens),
                total(|u| u.output_tokens),
            ),
        ),
        ui::panel::section("By model"),
    ];
    for model in usage {
        rows.push(ui::panel::field(
            ui::safe(&model.model),
            describe(
                model.calls,
                model.prompt_tokens,
                model.cached_tokens,
                model.output_tokens,
            ),
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(model: &str, calls: u64) -> ModelUsage {
        ModelUsage {
            model: model.into(),
            calls,
            prompt_tokens: 1000,
            cached_tokens: 100,
            output_tokens: 50,
        }
    }

    fn text(rows: &[ui::panel::Row]) -> String {
        ui::panel::render("Usage", "", rows, 120)
    }

    #[test]
    fn the_panel_shows_tokens_per_model_and_no_dollars() {
        let out = text(&usage_rows(&[usage("a", 2), usage("b", 1)]));
        assert!(out.contains("By model"), "{out}");
        assert!(
            out.contains("2 calls") && out.contains("1 calls"),
            "each model's calls: {out}"
        );
        assert!(
            out.contains("1,000 prompt (100 cached)") || out.contains("1000 prompt (100 cached)"),
            "{out}"
        );
        assert!(out.contains("50 output tokens"), "{out}");
        // The total adds the models up.
        assert!(out.contains("3 calls"), "{out}");
        assert!(!out.contains('$'), "no dollar figure: {out}");
    }

    #[test]
    fn an_empty_ledger_says_so() {
        let out = text(&usage_rows(&[]));
        assert!(out.contains("No model calls"), "{out}");
    }
}
