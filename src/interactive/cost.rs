//! `/cost`: what the session has spent, from the store's cost ledger.
use anyhow::Result;
use builder::{agent::Agent, ui};
use builder_core::store::{ModelCost, Store};
use builder_provider::Endpoint;

pub(super) fn print_cost_panel(agent: &Agent<Endpoint>, store: &Store) -> Result<()> {
    let costs = store.session_costs(&agent.session)?;
    let cap = agent.profile.max_cost_usd;
    let rows = cost_rows(&costs, cap);
    println!(
        "\n{}",
        ui::panel::render(
            "Cost",
            &format!(
                "session {}",
                agent.session.chars().take(8).collect::<String>()
            ),
            &rows,
            ui::panel::width()
        )
    );
    Ok(())
}

fn cost_rows(costs: &[ModelCost], cap: Option<f64>) -> Vec<ui::panel::Row> {
    let spent: f64 = costs.iter().map(|cost| cost.usd).sum();
    let mut rows = vec![ui::panel::section("Spent")];
    rows.push(ui::panel::field(
        "Total",
        match cap {
            Some(cap) => format!("${spent:.4} of ${cap:.2} max_cost_usd"),
            None => format!("${spent:.4} (no max_cost_usd set)"),
        },
    ));
    if costs.is_empty() {
        rows.push(ui::panel::note("No model calls billed yet."));
        return rows;
    }
    rows.push(ui::panel::section("By model"));
    for cost in costs {
        let unpriced = if cost.unpriced_calls > 0 {
            format!(
                "; {} of {} calls had no pricing and cost nothing here",
                cost.unpriced_calls, cost.calls
            )
        } else {
            String::new()
        };
        rows.push(ui::panel::field(
            ui::safe(&cost.model),
            format!(
                "${:.4} · {} calls · {} prompt ({} cached) · {} output tokens{unpriced}",
                cost.usd,
                cost.calls,
                ui::panel::count(cost.prompt_tokens as usize),
                ui::panel::count(cost.cached_tokens as usize),
                ui::panel::count(cost.output_tokens as usize),
            ),
        ));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cost(model: &str, calls: u64, unpriced: u64, usd: f64) -> ModelCost {
        ModelCost {
            model: model.into(),
            calls,
            unpriced_calls: unpriced,
            prompt_tokens: 1000,
            cached_tokens: 100,
            output_tokens: 50,
            usd,
        }
    }

    fn text(rows: &[ui::panel::Row]) -> String {
        ui::panel::render("Cost", "", rows, 120)
    }

    #[test]
    fn the_panel_totals_the_models_against_the_cap() {
        let rows = cost_rows(&[cost("a", 2, 0, 0.5), cost("b", 1, 1, 0.25)], Some(1.0));
        let out = text(&rows);
        assert!(out.contains("$0.7500 of $1.00 max_cost_usd"), "{out}");
        assert!(out.contains("1 of 1 calls had no pricing"), "{out}");
    }

    #[test]
    fn an_empty_ledger_says_so() {
        let out = text(&cost_rows(&[], None));
        assert!(
            out.contains("no max_cost_usd set") && out.contains("No model calls"),
            "{out}"
        );
    }
}
