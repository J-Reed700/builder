//! Durable schedules and occurrences. Time calculation is pure; execution belongs
//! to the application. No model or terminal dependency crosses this boundary.
//! [`ScheduleRepository`] is the port the application keeps them through.
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{path::PathBuf, str::FromStr};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Cadence {
    At {
        timestamp: i64,
    },
    Every {
        seconds: i64,
    },
    Cron {
        expression: String,
        timezone: String,
    },
}
impl Cadence {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::At { timestamp } => {
                DateTime::from_timestamp(*timestamp, 0).context("Invalid timestamp")?;
            }
            Self::Every { seconds } => ensure!(
                (60..=31_536_000).contains(seconds),
                "Interval must be between one minute and one year"
            ),
            Self::Cron {
                expression,
                timezone,
            } => {
                ensure!(
                    expression.split_whitespace().count() == 5,
                    "Use a five-field cron expression: minute hour day month weekday"
                );
                croner::Cron::from_str(expression).context("Invalid cron expression")?;
                timezone
                    .parse::<chrono_tz::Tz>()
                    .context("Use an IANA timezone, such as America/Chicago")?;
            }
        }
        Ok(())
    }
    /// Return the next occurrence strictly after `now`, preserving interval phase.
    /// Calendar times use the named timezone and the parser's Vixie-style DST policy.
    pub fn next_after(&self, previous: i64, now: i64) -> Result<Option<i64>> {
        self.validate()?;
        match self {
            Self::At { .. } => Ok(None),
            Self::Every { seconds } => {
                let steps = now.saturating_sub(previous).max(0) / seconds + 1;
                Ok(Some(
                    previous
                        .checked_add(steps.checked_mul(*seconds).context("Schedule overflow")?)
                        .context("Schedule overflow")?,
                ))
            }
            Self::Cron {
                expression,
                timezone,
            } => {
                let tz = timezone.parse::<chrono_tz::Tz>()?;
                let date = DateTime::<Utc>::from_timestamp(now, 0)
                    .context("Invalid clock")?
                    .with_timezone(&tz);
                let next = croner::Cron::from_str(expression)?
                    .find_next_occurrence(&date, false)
                    .context("Cron has no future occurrence")?;
                Ok(Some(next.timestamp()))
            }
        }
    }
    pub fn first(&self, now: i64) -> Result<i64> {
        self.validate()?;
        match self {
            Self::At { timestamp } => {
                ensure!(*timestamp > now, "One-time schedule must be in the future");
                Ok(*timestamp)
            }
            _ => self.next_after(now, now)?.context("No next occurrence"),
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    ReadOnly,
    Trust,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Definition {
    pub name: String,
    pub prompt: String,
    pub workspace: PathBuf,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub cadence: Cadence,
    pub access: Access,
    /// The wall-clock bound of an unattended run. There is no round budget.
    pub timeout_seconds: u64,
}
impl Definition {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.name.trim().is_empty() && self.name.len() <= 160,
            "Name must contain 1–160 bytes"
        );
        ensure!(
            !self.prompt.trim().is_empty() && self.prompt.len() <= 65536,
            "Prompt must contain 1–65536 bytes"
        );
        ensure!(!self.profile.is_empty(), "Profile is required");
        if let Some(model) = &self.model {
            ensure!(
                !model.trim().is_empty() && model.len() <= 256,
                "Model must contain 1–256 bytes"
            );
        }
        ensure!(
            !self.workspace.as_os_str().is_empty() && self.workspace.is_absolute(),
            "Workspace must be a non-empty absolute path"
        );
        ensure!(
            (1..=86400).contains(&self.timeout_seconds),
            "Timeout must be 1–86400 seconds"
        );
        self.cadence.validate()
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleState {
    Active,
    Paused,
    Completed,
    Deleted,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Schedule {
    pub id: String,
    pub definition: Definition,
    pub state: ScheduleState,
    pub next_due: i64,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Unverified,
    Failed,
    Interrupted,
    Blocked,
    Cancelled,
}
impl RunStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Unverified => "unverified",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Blocked => "blocked",
            Self::Cancelled => "cancelled",
        }
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Run {
    pub id: String,
    pub schedule_id: String,
    pub occurrence: i64,
    pub manual: bool,
    pub status: RunStatus,
    pub session_id: Option<String>,
    pub started_at: Option<i64>,
    pub finished_at: Option<i64>,
    pub detail: Option<String>,
}
/// Strict duration parser shared by the CLI and slash commands.
pub fn duration(text: &str) -> Result<i64> {
    let (number, unit) = text
        .split_at_checked(
            text.len()
                .checked_sub(1)
                .context("Expected a duration such as 30m")?,
        )
        .context("Use an ASCII duration such as 30m")?;
    let factor: i64 = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => anyhow::bail!("Use s, m, h, or d (for example 30m)"),
    };
    let seconds = number
        .parse::<i64>()
        .context("Invalid duration")?
        .checked_mul(factor)
        .context("Duration overflow")?;
    ensure!(seconds > 0, "Duration must be positive");
    Ok(seconds)
}

/// The ways to say when a schedule runs, one field per `builder schedule add`
/// flag. The command line, `/schedule` and the remote API all build their
/// [`Cadence`] through [`parse_cadence`], so there is one grammar.
#[derive(Debug, Clone, Copy)]
pub struct CadenceInput<'a> {
    /// `--every`: an exact fixed interval such as `5m`, `2h`, `1d`.
    pub every: Option<&'a str>,
    /// `--at`: a one-time RFC 3339 timestamp that includes its UTC offset.
    pub at: Option<&'a str>,
    /// `--in`: a one-time delay such as `20m`.
    pub after: Option<&'a str>,
    /// `--cron`: a five-field calendar expression, read in `timezone`.
    pub cron: Option<&'a str>,
    /// `--timezone`: an IANA zone, for `cron` only.
    pub timezone: &'a str,
}

impl Default for CadenceInput<'_> {
    fn default() -> Self {
        Self {
            every: None,
            at: None,
            after: None,
            cron: None,
            timezone: "UTC",
        }
    }
}

/// Build and validate the cadence `input` names, with `now` the clock a
/// relative `--in` delay counts from. Exactly one of `every`, `at`, `after` and
/// `cron` may be set: a schedule that asked for two would otherwise run on the
/// one the parser happened to prefer.
pub fn parse_cadence(input: &CadenceInput<'_>, now: i64) -> Result<Cadence> {
    let named = [
        ("--every", input.every),
        ("--in", input.after),
        ("--at", input.at),
        ("--cron", input.cron),
    ]
    .into_iter()
    .filter_map(|(flag, value)| value.map(|_| flag))
    .collect::<Vec<_>>();
    ensure!(
        named.len() <= 1,
        "Choose one of --every, --in, --at or --cron, not {}",
        named.join(" and ")
    );
    ensure!(
        input.timezone == "UTC" || input.cron.is_some(),
        "--timezone applies only to --cron; --at includes its own offset"
    );
    let cadence = if let Some(every) = input.every {
        Cadence::Every {
            seconds: duration(every)?,
        }
    } else if let Some(at) = input.at {
        Cadence::At {
            timestamp: DateTime::parse_from_rfc3339(at)
                .context("Use a timestamp with an offset, for example 2026-10-01T09:00:00-05:00")?
                .timestamp(),
        }
    } else if let Some(after) = input.after {
        Cadence::At {
            timestamp: now
                .checked_add(duration(after)?)
                .context("Schedule overflow")?,
        }
    } else {
        Cadence::Cron {
            expression: input
                .cron
                .context("Choose --every, --in, --at, or --cron")?
                .to_owned(),
            timezone: input.timezone.to_owned(),
        }
    };
    cadence.validate()?;
    Ok(cadence)
}

/// [`parse_cadence`] for a cadence written as one string, for clients that
/// have no flags: `every 30m`, `in 20m`, `at 2026-10-01T09:00:00-05:00`, or
/// `cron <five fields> [timezone]`. The keyword is required, so a bare `30m`
/// or a bare cron expression is refused rather than guessed at.
pub fn parse_cadence_text(text: &str, now: i64) -> Result<Cadence> {
    let text = text.trim();
    let (keyword, rest) = text
        .split_once(char::is_whitespace)
        .map(|(keyword, rest)| (keyword, rest.trim()))
        .unwrap_or((text, ""));
    let usage =
        "Use `every 30m`, `in 20m`, `at <RFC 3339 timestamp>` or `cron <five fields> [timezone]`";
    let input = match keyword {
        "every" => CadenceInput {
            every: Some(rest),
            ..CadenceInput::default()
        },
        "in" => CadenceInput {
            after: Some(rest),
            ..CadenceInput::default()
        },
        "at" => CadenceInput {
            at: Some(rest),
            ..CadenceInput::default()
        },
        "cron" => {
            let fields: Vec<&str> = rest.split_whitespace().collect();
            ensure!(
                matches!(fields.len(), 5 | 6),
                "Use a five-field cron expression, optionally followed by an IANA timezone"
            );
            // The expression is the first five fields, so re-slice `rest`
            // rather than re-joining them (which would normalize its spacing).
            let expression = if fields.len() == 5 {
                rest
            } else {
                rest[..rest.len() - fields[5].len()].trim_end()
            };
            return parse_cadence(
                &CadenceInput {
                    cron: Some(expression),
                    timezone: fields.get(5).copied().unwrap_or("UTC"),
                    ..CadenceInput::default()
                },
                now,
            );
        }
        _ => anyhow::bail!(usage),
    };
    ensure!(!rest.is_empty(), "{usage}");
    parse_cadence(&input, now)
}

/// A cadence as [`parse_cadence_text`] reads it, so a client can show it in an
/// editor and send it back unchanged.
pub fn cadence_text(cadence: &Cadence) -> String {
    match cadence {
        Cadence::Every { .. } => format_cadence(cadence).replacen("Every", "every", 1),
        Cadence::At { timestamp } => DateTime::from_timestamp(*timestamp, 0)
            .map(|t| t.format("at %Y-%m-%dT%H:%M:%SZ").to_string())
            .unwrap_or_default(),
        Cadence::Cron {
            expression,
            timezone,
        } => format!("cron {expression} {timezone}"),
    }
}

/// A UTC date as the schedule commands print it.
pub fn format_timestamp(timestamp: i64) -> String {
    DateTime::from_timestamp(timestamp, 0)
        .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
        .unwrap_or_else(|| "—".into())
}

/// How a cadence reads to a person, in `builder schedule` and over the remote
/// API alike.
pub fn format_cadence(cadence: &Cadence) -> String {
    match cadence {
        Cadence::Every { seconds } => {
            let interval = if seconds % 3600 == 0 {
                format!("{}h", seconds / 3600)
            } else if seconds % 60 == 0 {
                format!("{}m", seconds / 60)
            } else {
                format!("{seconds}s")
            };
            format!("Every {interval}")
        }
        Cadence::At { timestamp } => format!("Once · {}", format_timestamp(*timestamp)),
        Cadence::Cron {
            expression,
            timezone,
        } => format!("{expression} · {timezone}"),
    }
}

/// What [`ScheduleRepository::schedule_create_once`] did.
#[derive(Debug)]
pub enum RequestedSchedule {
    Created(Schedule),
    /// The request had been made before; this is the schedule it created.
    Existing(Schedule),
    /// The workspace already holds this many schedules.
    AtLimit(usize),
    /// All workspaces together already hold this many schedules.
    AtTotalLimit(usize),
}

/// Schedules and their runs. A run is claimed by the one scheduler process
/// that owns the home; times are Unix seconds supplied by the caller.
pub trait ScheduleRepository {
    /// Proof that the caller is the one scheduler process of this home.
    type Owner;

    /// Become the one scheduler process of this home, or fail when another
    /// process is. The owner keeps that until it is dropped.
    fn scheduler_lock(&self) -> Result<Self::Owner>;

    /// Save a new active schedule, first due by its cadence after `now`.
    fn schedule_create(&mut self, definition: &Definition, now: i64) -> Result<Schedule>;
    /// Create a schedule for a client that may repeat the request, such as
    /// one behind a gateway that never replays a write and so cannot know
    /// whether a lost reply meant success. `request_id` is remembered durably
    /// with the schedule it made: asking again returns that schedule and
    /// creates nothing, even after a restart and even if the schedule has
    /// since been paused or deleted. A workspace that already has
    /// `max_per_workspace` schedules (deleted ones excluded) gets no more, and
    /// neither does a store that already holds `max_total` in all.
    fn schedule_create_once(
        &mut self,
        definition: &Definition,
        now: i64,
        request_id: &str,
        max_per_workspace: usize,
        max_total: usize,
    ) -> Result<RequestedSchedule>;
    /// Every schedule that is not deleted, soonest due first.
    fn schedules(&self) -> Result<Vec<Schedule>>;
    /// The schedule with the complete ID `id`, deleted or not.
    fn schedule_get(&self, id: &str) -> Result<Schedule>;
    /// The one schedule whose ID starts with `prefix`.
    fn schedule_resolve(&self, prefix: &str) -> Result<Schedule>;
    /// Pause/delete cancel queued work, but never misrepresent an active run as stopped.
    fn schedule_pause(&mut self, id: &str, delete: bool, now: i64) -> Result<()>;
    /// Make the schedule active again, next due by its cadence after `now`.
    /// Refused for a deleted schedule or while one of its runs is queued or
    /// running.
    fn schedule_resume(&mut self, id: &str, now: i64) -> Result<()>;
    /// Replace the definition of an existing non-deleted schedule and recompute
    /// its `next_due` from `now`.
    fn schedule_update(&mut self, id: &str, definition: &Definition, now: i64) -> Result<Schedule>;
    /// Queue a manual run of the schedule and return the run's ID. The schedule
    /// itself keeps its state and next due time, so a paused one stays paused.
    fn schedule_enqueue(&mut self, id: &str, now: i64) -> Result<String>;
    /// Caller owns the daemon lock. Claim and cadence advancement are atomic.
    fn schedule_claim(&mut self, owner: &Self::Owner, now: i64) -> Result<Option<(Schedule, Run)>>;
    /// Record the session a claimed run executes in.
    fn schedule_attach_session(&mut self, run: &str, session: &str) -> Result<()>;
    /// Record how a running run ended. A run that did not succeed pauses its
    /// schedule; a successful one skips the ticks it overran.
    fn schedule_finish(
        &mut self,
        run: &str,
        status: RunStatus,
        detail: &str,
        now: i64,
    ) -> Result<()>;
    /// Only the new exclusive runner can recover abandoned claims. No replay.
    fn schedule_recover(&mut self, owner: &Self::Owner, now: i64) -> Result<usize>;
    /// The run with the complete ID `id`.
    fn schedule_run(&self, id: &str) -> Result<Run>;
    /// The schedule's newest `limit` runs, newest first.
    fn schedule_runs(&self, id: &str, limit: usize) -> Result<Vec<Run>>;
}

#[cfg(test)]
mod cadence_tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    #[test]
    fn flags_and_text_build_the_same_cadence() {
        let flag = parse_cadence(
            &CadenceInput {
                every: Some("90m"),
                ..CadenceInput::default()
            },
            NOW,
        )
        .unwrap();
        let text = parse_cadence_text("every 90m", NOW).unwrap();
        assert_eq!(format_cadence(&flag), "Every 90m");
        assert_eq!(format_cadence(&text), "Every 90m");
        let Cadence::At { timestamp } = parse_cadence_text("in 20m", NOW).unwrap() else {
            panic!("in is a one-time cadence");
        };
        assert_eq!(timestamp, NOW + 1200);
        let cron = parse_cadence_text("cron 0 9 * * 1-5 America/Chicago", NOW).unwrap();
        assert_eq!(format_cadence(&cron), "0 9 * * 1-5 · America/Chicago");
        let cron = parse_cadence_text("cron  0 9 * * *", NOW).unwrap();
        assert_eq!(format_cadence(&cron), "0 9 * * * · UTC");
    }

    #[test]
    fn cadence_text_reads_back_as_the_same_cadence() {
        for text in [
            "every 90m",
            "every 2h",
            "every 90s",
            "at 2030-01-15T09:00:30Z",
            "cron 0 9 * * MON-FRI America/Chicago",
        ] {
            let cadence = parse_cadence_text(text, NOW).unwrap();
            assert_eq!(cadence_text(&cadence), text);
        }
    }

    #[test]
    fn the_looser_forms_are_refused() {
        for text in [
            "30m",
            "0 9 * * *",
            "every",
            "every 30",
            "every 30 m",
            "daily",
            "cron 0 9 * *",
            "cron 0 9 * * * UTC extra",
            "at tomorrow",
            "every 30s",
            "cron 0 9 * * * Mars/Base",
        ] {
            assert!(parse_cadence_text(text, NOW).is_err(), "{text:?}");
        }
    }

    #[test]
    fn two_ways_to_say_when_are_refused_rather_than_one_picked() {
        let error = parse_cadence(
            &CadenceInput {
                every: Some("5m"),
                cron: Some("0 9 * * *"),
                after: Some("20m"),
                ..CadenceInput::default()
            },
            NOW,
        )
        .unwrap_err();
        assert_eq!(
            format!("{error:#}"),
            "Choose one of --every, --in, --at or --cron, not --every and --in and --cron"
        );
        let none = parse_cadence(&CadenceInput::default(), NOW).unwrap_err();
        assert!(format!("{none:#}").contains("Choose --every"), "{none:#}");
    }

    #[test]
    fn a_timezone_belongs_to_cron_only() {
        let error = parse_cadence(
            &CadenceInput {
                every: Some("5m"),
                timezone: "America/Chicago",
                ..CadenceInput::default()
            },
            NOW,
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("--timezone applies only to --cron"));
    }

    #[test]
    fn formatting_matches_what_the_schedule_commands_print() {
        assert_eq!(
            format_cadence(&Cadence::Every { seconds: 7200 }),
            "Every 2h"
        );
        assert_eq!(format_cadence(&Cadence::Every { seconds: 300 }), "Every 5m");
        assert_eq!(format_cadence(&Cadence::Every { seconds: 90 }), "Every 90s");
        assert_eq!(
            format_cadence(&Cadence::At { timestamp: 0 }),
            "Once · 1970-01-01 00:00:00 UTC"
        );
    }

    #[test]
    fn definition_validation_checks_workspace_path_purely_without_probing_disk() {
        #[cfg(windows)]
        let nonexistent_absolute = PathBuf::from(r"C:\builder-nonexistent-workspace-validation");
        #[cfg(not(windows))]
        let nonexistent_absolute = PathBuf::from("/builder-nonexistent-workspace-validation");

        let base = Definition {
            name: "Nightly check".into(),
            prompt: "Inspect status".into(),
            workspace: nonexistent_absolute,
            profile: "local".into(),
            model: None,
            cadence: Cadence::Every { seconds: 300 },
            access: Access::ReadOnly,
            timeout_seconds: 60,
        };
        assert!(base.validate().is_ok());

        let legacy: Definition = serde_json::from_str(
            r#"{"name":"Legacy","prompt":"Check","workspace":"/tmp","profile":"local","cadence":{"kind":"every","seconds":300},"access":"read_only","timeout_seconds":60}"#,
        )
        .unwrap();
        assert_eq!(legacy.model, None);

        let mut empty = base.clone();
        empty.workspace = PathBuf::new();
        assert!(empty.validate().is_err());

        let mut relative = base;
        relative.workspace = PathBuf::from("relative/workspace");
        assert!(relative.validate().is_err());
    }
}
