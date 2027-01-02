//! Shared command surface for shell and interactive clients.
use anyhow::{Context, Result, ensure};
use builder::terminal::{
    tui,
    ui::{self, panel},
};
use builder_config::Config;
use builder_core::domain::schedule::{
    Access, CadenceInput, Definition, Run, Schedule, ScheduleRepository, ScheduleState,
    format_cadence, format_timestamp, parse_cadence,
};
use builder_store::Store;
use clap::{Args, Parser, Subcommand};
use std::path::Path;

#[derive(Debug, Args)]
pub struct ScheduleArgs {
    /// Output JSON.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub command: Option<ScheduleCommand>,
}
#[derive(Debug, Subcommand)]
pub enum ScheduleCommand {
    /// Create a scheduled task (runs via `buildog daemon`).
    Add(Add),
    /// List saved schedules and daemon status.
    List,
    /// Show a schedule and its recent runs.
    Show { id: String },
    /// Pause future runs.
    Pause { id: String },
    /// Resume a paused schedule.
    Resume { id: String },
    /// Delete a schedule (keeps run history).
    Delete { id: String },
    /// Queue a run immediately.
    Run { id: String },
    /// Show past runs and session IDs.
    History {
        id: String,
        #[arg(long, default_value_t=20, value_parser=clap::value_parser!(u16).range(1..=100))]
        limit: u16,
    },
}
#[derive(Debug, Args)]
#[group(skip)]
#[command(group(clap::ArgGroup::new("cadence").required(true).args(["every", "at", "after", "cron"])))]
pub struct Add {
    pub prompt: String,
    #[arg(long)]
    pub name: Option<String>,
    /// Repeat interval (e.g. 5m, 2h, 1d; min 1m).
    #[arg(long)]
    pub every: Option<String>,
    /// One-time RFC3339 timestamp with UTC offset.
    #[arg(long)]
    pub at: Option<String>,
    /// One-time delay (e.g. 20m, 2h).
    #[arg(long = "in")]
    pub after: Option<String>,
    /// 5-field cron expression (uses --timezone).
    #[arg(long)]
    pub cron: Option<String>,
    /// IANA timezone for --cron (default: UTC).
    #[arg(long, default_value = "UTC")]
    pub timezone: String,
    /// Allow file edits and shell commands (default: read-only).
    #[arg(long)]
    pub allow_writes: bool,
    #[arg(long, default_value_t=1800, value_parser=clap::value_parser!(u64).range(1..=86400))]
    pub timeout: u64,
}
#[derive(Parser)]
#[command(name = "/schedule", disable_version_flag = true)]
struct Slash {
    #[command(flatten)]
    args: ScheduleArgs,
}

/// Natural shortcuts preserve the instruction verbatim. Advanced options share
/// the shell parser, including quoting, so there is only one management grammar.
pub fn parse_slash(text: &str) -> Result<ScheduleArgs> {
    let rest = text
        .strip_prefix("/schedule")
        .context("Expected /schedule")?;
    ensure!(
        rest.is_empty() || rest.starts_with(char::is_whitespace),
        "Expected /schedule"
    );
    let rest = rest.trim();
    let mut tokens = rest.splitn(2, char::is_whitespace);
    let verb = tokens.next().unwrap_or("");
    let tail = tokens.next().unwrap_or("").trim_start();
    let mut tokens = tail.splitn(2, char::is_whitespace);
    let when = tokens.next().unwrap_or("");
    let prompt = tokens.next().unwrap_or("").trim_start();
    let parts = [verb, when, prompt];
    if !parts[2].is_empty() && matches!(parts[0], "every" | "in" | "at") {
        let args = vec![
            "/schedule".to_owned(),
            "add".to_owned(),
            format!("--{}", parts[0]),
            parts[1].to_owned(),
            "--".to_owned(),
            parts[2].trim().to_owned(),
        ];
        return Ok(Slash::try_parse_from(args)?.args);
    }
    let mut args = vec!["/schedule".to_owned()];
    args.extend(shell_words::split(rest).context("Unclosed quote in /schedule command")?);
    Ok(Slash::try_parse_from(args)?.args)
}

#[derive(Default, serde::Serialize)]
struct Report {
    #[serde(skip_serializing_if = "Option::is_none")]
    schedule: Option<Schedule>,
    #[serde(skip_serializing_if = "Option::is_none")]
    schedules: Option<Vec<Schedule>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runs: Option<Vec<Run>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    runner_connected: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    queued_run: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    note: Option<&'static str>,
}

pub fn handle(
    args: &ScheduleArgs,
    store: &mut Store,
    config: &Config,
    workspace: &Path,
    profile: Option<&str>,
) -> Result<()> {
    let now = builder_app::scheduling::now();
    let command = args.command.as_ref().unwrap_or(&ScheduleCommand::List);
    let value = match command {
        ScheduleCommand::Add(add) => {
            let (profile, settings) = config.profile(profile)?;
            ensure!(
                settings.supports_chat(),
                "Scheduled profile must support chat"
            );
            let cadence = parse_cadence(
                &CadenceInput {
                    every: add.every.as_deref(),
                    at: add.at.as_deref(),
                    after: add.after.as_deref(),
                    cron: add.cron.as_deref(),
                    timezone: &add.timezone,
                },
                now,
            )?;
            let schedule = store.schedule_create(
                &Definition {
                    name: add
                        .name
                        .clone()
                        .unwrap_or_else(|| add.prompt.chars().take(40).collect()),
                    prompt: add.prompt.clone(),
                    workspace: dunce::canonicalize(workspace)
                        .context("Workspace does not exist")?,
                    profile,
                    model: None,
                    cadence,
                    access: if add.allow_writes {
                        Access::Trust
                    } else {
                        Access::ReadOnly
                    },
                    timeout_seconds: add.timeout,
                },
                now,
            )?;
            Report {
                schedule: Some(schedule),
                runner_connected: Some(store.scheduler_running()?),
                ..Report::default()
            }
        }
        ScheduleCommand::List => Report {
            schedules: Some(store.schedules()?),
            runner_connected: Some(store.scheduler_running()?),
            ..Report::default()
        },
        ScheduleCommand::Show { id } => {
            let schedule = store.schedule_resolve(id)?;
            Report {
                runs: Some(store.schedule_runs(&schedule.id, 5)?),
                schedule: Some(schedule),
                runner_connected: Some(store.scheduler_running()?),
                ..Report::default()
            }
        }
        ScheduleCommand::History { id, limit } => {
            let schedule = store.schedule_resolve(id)?;
            Report {
                runs: Some(store.schedule_runs(&schedule.id, (*limit).into())?),
                ..Report::default()
            }
        }
        ScheduleCommand::Pause { id } | ScheduleCommand::Delete { id } => {
            let schedule = store.schedule_resolve(id)?;
            store.schedule_pause(
                &schedule.id,
                matches!(command, ScheduleCommand::Delete { .. }),
                now,
            )?;
            Report {
                schedule: Some(store.schedule_get(&schedule.id)?),
                note: Some(
                    "Queued work cancelled. An already-running execution finishes normally.",
                ),
                ..Report::default()
            }
        }
        ScheduleCommand::Resume { id } => {
            let schedule = store.schedule_resolve(id)?;
            store.schedule_resume(&schedule.id, now)?;
            Report {
                schedule: Some(store.schedule_get(&schedule.id)?),
                runner_connected: Some(store.scheduler_running()?),
                ..Report::default()
            }
        }
        ScheduleCommand::Run { id } => {
            let schedule = store.schedule_resolve(id)?;
            Report {
                queued_run: Some(store.schedule_enqueue(&schedule.id, now)?),
                runner_connected: Some(store.scheduler_running()?),
                ..Report::default()
            }
        }
    };
    if args.json {
        tui::out::println(serde_json::to_string_pretty(&value)?);
    } else if tui::is_active() {
        let rendered = render_with_width(&value, tui::panel_width());
        tui::out::card("Schedules", tui::state::SystemTone::Accent, &rendered);
    } else {
        tui::out::println(render(&value));
    }
    Ok(())
}
fn schedule_rows(schedule: &Schedule, detail: bool) -> Vec<panel::Row> {
    let definition = &schedule.definition;
    let cadence = format_cadence(&definition.cadence);
    let mut rows = vec![
        panel::note(format!(
            "{} · {}",
            ui::short_id(&schedule.id),
            ui::safe(&definition.name)
        )),
        panel::field(
            "State",
            format!(
                "{:?} · {}",
                schedule.state,
                match definition.access {
                    Access::ReadOnly => "read-only",
                    Access::Trust => "all tools authorized",
                }
            ),
        ),
        panel::field("When", &cadence),
        panel::field(
            "Next",
            &if matches!(schedule.state, ScheduleState::Active) {
                format_timestamp(schedule.next_due)
            } else {
                "—".into()
            },
        ),
    ];
    if detail {
        rows.extend([
            panel::field(
                "Workspace",
                ui::safe(&definition.workspace.display().to_string()),
            ),
            panel::field("Profile", ui::safe(&definition.profile)),
            panel::field("Timeout", format!("{}s", definition.timeout_seconds)),
            panel::field("Instruction", ui::safe(&definition.prompt)),
        ]);
    }
    rows
}
fn render(report: &Report) -> String {
    render_with_width(report, panel::width())
}
fn render_with_width(report: &Report, width: usize) -> String {
    let mut rows = vec![];
    if let Some(running) = report.runner_connected {
        rows.push(panel::field(
            "Runner",
            if running {
                "Connected · local background runner"
            } else {
                "Offline · start buildog daemon to execute saved tasks"
            },
        ));
    }
    if let Some(schedules) = &report.schedules {
        if schedules.is_empty() {
            rows.push(panel::field(
                "No schedules",
                "Try /schedule every 30m Review recent changes",
            ));
        }
        for schedule in schedules {
            rows.extend(schedule_rows(schedule, false));
        }
    }
    if let Some(schedule) = &report.schedule {
        rows.extend(schedule_rows(schedule, true));
    }
    if let Some(runs) = &report.runs {
        rows.push(panel::section("Recent runs"));
        if runs.is_empty() {
            rows.push(panel::field("—", "No executions yet"));
        }
        for run in runs {
            rows.push(panel::field(
                ui::short_id(&run.id),
                format!("{:?} · {}", run.status, format_timestamp(run.occurrence)),
            ));
            if let Some(session) = &run.session_id {
                rows.push(panel::field("Session", session));
            }
            if let Some(detail) = &run.detail {
                rows.push(panel::field("Result", ui::safe(detail)));
            }
        }
    }
    if let Some(run) = &report.queued_run {
        rows.push(panel::field("Queued", run));
    }
    if let Some(note) = report.note {
        rows.push(panel::field("Note", note));
    }
    panel::render("Schedules", "Local automations", &rows, width)
}

#[cfg(test)]
mod tests {
    use super::{ScheduleCommand, parse_slash};

    #[test]
    fn shell_and_slash_commands_share_validation_and_preserve_prompt() {
        let parsed =
            parse_slash("/schedule every 90m Don't edit files; say \"hello\" --allow-writes")
                .unwrap();
        let Some(ScheduleCommand::Add(add)) = parsed.command else {
            panic!("expected add")
        };
        assert_eq!(add.every.as_deref(), Some("90m"));
        assert_eq!(add.prompt, "Don't edit files; say \"hello\" --allow-writes");
        assert!(!add.allow_writes);
        assert!(parse_slash("/schedule add --every 1h --in 2h 'test'").is_err());
        assert!(parse_slash("/schedule add 'test'").is_err());
        assert!(
            parse_slash(
                "/schedule add --cron '0 9 * * MON-FRI' --timezone America/Chicago 'Review changes'"
            )
            .is_ok()
        );
        assert!(parse_slash("/schedule").unwrap().command.is_none());
        assert!(parse_slash("/scheduleevil").is_err());
        assert!(parse_slash("/schedule every   5m   Inspect files").is_ok());
    }

    /// The `/schedule` help row must stay in step with the grammar this REPL
    /// and the shell share: every documented subcommand parses, every
    /// documented `add` flag is accepted, and an undocumented flag is refused
    /// rather than silently ignored.
    #[test]
    fn the_help_row_documents_exactly_what_the_parser_accepts() {
        let row = builder::presentation::command_table::COMMANDS
            .iter()
            .find(|command| command.name == "/schedule")
            .expect("the /schedule row is in the command table");
        let terms: Vec<String> = row
            .options
            .iter()
            .map(|option| option.term.split_whitespace().next().unwrap().to_owned())
            .collect();
        // Every shortcut, subcommand, and flag the parser accepts is documented.
        let expected = [
            "every",
            "in",
            "at",
            "add",
            "--every",
            "--at",
            "--in",
            "--cron",
            "--timezone",
            "--name",
            "--allow-writes",
            "--timeout",
            "list",
            "show",
            "pause",
            "resume",
            "delete",
            "run",
            "history",
            "--limit",
            "--json",
        ];
        for item in expected {
            assert!(
                terms.contains(&item.to_owned()),
                "/schedule help omits {item}"
            );
        }
        assert_eq!(terms.len(), expected.len());
        // Each shortcut and subcommand parses, in the shape the row documents.
        for sample in [
            "/schedule",
            "/schedule every 30m check status",
            "/schedule in 20m check status",
            "/schedule at 2025-01-01T00:00:00Z check status",
            "/schedule --json list",
            "/schedule add --every 1h 'task'",
            "/schedule add --at 2025-01-01T00:00:00Z 'task'",
            "/schedule add --in 20m 'task'",
            "/schedule add --cron '0 9 * * MON-FRI' --timezone America/Chicago 'task'",
            "/schedule show id",
            "/schedule pause id",
            "/schedule resume id",
            "/schedule delete id",
            "/schedule run id",
            "/schedule history id --limit 5",
        ] {
            parse_slash(sample)
                .unwrap_or_else(|error| panic!("`{sample}` does not parse: {error}"));
        }
        // Every `add` flag the row names is accepted by the parser.
        for flag in [
            "--name nightly",
            "--allow-writes",
            "--timeout 600",
            "--timezone UTC",
        ] {
            parse_slash(&format!("/schedule add --every 1h {flag} 'task'"))
                .unwrap_or_else(|error| panic!("add flag {flag} does not parse: {error}"));
        }
        // A flag the row does not document is refused, not ignored.
        assert!(parse_slash("/schedule add --every 1h --nonsense 'task'").is_err());
    }

    #[test]
    fn render_handles_short_and_multibyte_schedule_and_run_ids_without_panicking() {
        use super::{Report, render};
        use builder_core::domain::schedule::{
            Access, Cadence, Definition, Run, RunStatus, Schedule, ScheduleState,
        };
        let report = Report {
            schedules: Some(vec![Schedule {
                id: "é1".into(),
                definition: Definition {
                    name: "short".into(),
                    prompt: "check".into(),
                    workspace: "/tmp".into(),
                    profile: "local".into(),
                    model: None,
                    cadence: Cadence::Every { seconds: 60 },
                    access: Access::ReadOnly,
                    timeout_seconds: 60,
                },
                state: ScheduleState::Active,
                next_due: 0,
            }]),
            runs: Some(vec![Run {
                id: "🔥2".into(),
                schedule_id: "é1".into(),
                occurrence: 0,
                manual: false,
                status: RunStatus::Succeeded,
                session_id: None,
                detail: Some("ok".into()),
                started_at: Some(0),
                finished_at: Some(0),
            }]),
            ..Report::default()
        };
        let rendered = render(&report);
        assert!(rendered.contains("é1"));
        assert!(rendered.contains("🔥2"));
    }
}
