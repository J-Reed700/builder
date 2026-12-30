//! Interactive `/effort` command parsing and runtime override handling.

use super::args::split_args;
use anyhow::{Result, ensure};
use builder::terminal::ui;
use builder_app::{agent::Agent, session};
use builder_config::ReasoningEffort;
use builder_provider::{Endpoint, describe_reasoning};
use builder_store::Store;

/// What `/effort` was asked: nothing (show it), a level, or `unset`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EffortRequest {
    Show,
    Set(ReasoningEffort),
    Unset,
}

pub(crate) fn parse_effort(arg_str: &str) -> Result<EffortRequest> {
    let args = split_args(arg_str)?;
    ensure!(
        args.len() <= 1,
        "Usage: /effort [{}|unset]",
        effort_levels()
    );
    let Some(arg) = args.first() else {
        return Ok(EffortRequest::Show);
    };
    if matches!(arg.to_ascii_lowercase().as_str(), "unset" | "auto") {
        return Ok(EffortRequest::Unset);
    }
    Ok(EffortRequest::Set(arg.parse()?))
}

/// `/effort [level|unset]`: the session's reasoning effort as an override of
/// its profile, then what the level sends.
pub(crate) async fn handle_effort_command(
    arg_str: &str,
    agent: &mut Agent<Endpoint>,
    store: &mut Store,
    state: &mut session::Session,
) -> Result<()> {
    let mut candidate = state.overrides().clone();
    match parse_effort(arg_str)? {
        EffortRequest::Show => {
            print_effort(agent).await;
            return Ok(());
        }
        EffortRequest::Set(level) => candidate.set_reasoning_effort(level),
        EffortRequest::Unset => {
            candidate.unset_field("reasoning_effort")?;
        }
    }
    state
        .apply_override_candidate(candidate, agent, store)
        .await?;
    print_effort(agent).await;
    Ok(())
}

fn effort_levels() -> String {
    let names: Vec<&str> = ReasoningEffort::ALL.iter().map(|e| e.as_str()).collect();
    names.join("|")
}

/// What the session's reasoning effort sends, in the words of the table the
/// encoders use.
async fn print_effort(agent: &Agent<Endpoint>) {
    let profile = &agent.profile;
    // The window requests are sized to: the server's when it reports less. A
    // run's allowance can grow after an output-limit cut-off.
    let allowance = agent.fitted_output(agent.effective_context().await);
    let effect = describe_reasoning(
        profile.api,
        &profile.model,
        profile.reasoning_effort,
        profile.reasoning_budget_tokens,
        allowance,
        &profile.extra_body,
    );
    let notes: String = builder_provider::request_notes(
        profile.api,
        &profile.model,
        profile.reasoning_effort,
        profile.reasoning_budget_tokens,
        allowance,
        &profile.completion,
        &profile.extra_body,
    )
    .iter()
    .map(|note| format!("  Not sent: {}\n", ui::safe(note)))
    .collect();
    tui_println!(
        "\n  Reasoning effort on {} · {}: {}\n{notes}  Usage: /effort [{}|unset]\n",
        agent.profile.api.as_str(),
        ui::safe(&agent.profile.model),
        ui::safe(&effect),
        effort_levels()
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn effort_requests_parse_to_a_level_unset_or_a_look() {
        assert_eq!(parse_effort("").unwrap(), EffortRequest::Show);
        assert_eq!(
            parse_effort("HIGH").unwrap(),
            EffortRequest::Set(ReasoningEffort::High)
        );
        for clear in ["unset", "auto"] {
            assert_eq!(parse_effort(clear).unwrap(), EffortRequest::Unset);
        }
        assert!(parse_effort("high low").is_err());
        let error = format!("{:#}", parse_effort("turbo").unwrap_err());
        assert!(error.contains("xhigh"), "{error}");
    }

    /// The `/effort` help row must stay in step with `parse_effort`: every
    /// level and synonym the parser accepts has its own option row.
    #[test]
    fn the_help_row_documents_every_effort_level_the_parser_accepts() {
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == "/effort")
            .expect("the /effort row is in the command table");
        let terms: Vec<&str> = row.options.iter().map(|option| option.term).collect();
        for effort in ReasoningEffort::ALL {
            assert!(
                terms.contains(&effort.as_str()),
                "`/effort` help omits level option {}",
                effort.as_str()
            );
            assert!(matches!(
                parse_effort(effort.as_str()),
                Ok(EffortRequest::Set(_))
            ));
        }
        // The row's other documented forms parse as documented.
        assert!(matches!(parse_effort(""), Ok(EffortRequest::Show)));
        for clear in ["unset", "auto"] {
            assert!(terms.contains(&clear), "`/effort` help omits {clear:?}");
            assert!(matches!(parse_effort(clear), Ok(EffortRequest::Unset)));
        }
        assert_eq!(terms.len(), ReasoningEffort::ALL.len() + 2);
        // A level the parser refuses is not documented.
        assert!(parse_effort("extreme").is_err());
    }
}
