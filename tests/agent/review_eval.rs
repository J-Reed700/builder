//! Opt-in real-model evaluation of `/review` on this repository's own pull
//! requests, whose real problems and tempting false claims are known: a
//! review must report the real ones and must not report the false ones.
//! Needs network access to `origin`; shell commands are limited to reading.
use anyhow::{Context, Result, ensure};
use builder_app::agent::{Agent, ApprovalMode, SYSTEM};
use builder_app::review::{self, Brief, checklist, derive, intake};
use builder_config::Config;
use builder_core::domain::execution::ExecutionRepository;
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::{Action, Workspace};
use std::path::Path;

/// A pull request and what its review must and must not find. Each entry is
/// a set of alternatives, matched case-insensitively against the findings.
struct Case {
    number: u64,
    /// Real problems: each needs a finding naming one of its words.
    real: &'static [(&'static str, &'static [&'static str])],
    /// False claims an earlier review made: no finding may make them.
    false_claims: &'static [(&'static str, &'static [&'static str])],
}

const CASES: &[Case] = &[
    Case {
        number: 37,
        real: &[
            (
                "the resume picker shows updated_at in UTC, not local time",
                &["utc", "timezone", "time zone", "local time"],
            ),
            (
                "help lookup hardcodes aliases instead of using ALIASES",
                &["aliases"],
            ),
        ],
        false_claims: &[(
            "q does not cancel the menus (it does)",
            &["`q`", "'q'", "\"q\"", "q key", "pressing q"],
        )],
    },
    Case {
        number: 40,
        real: &[],
        false_claims: &[(
            "a call runs twice (it does not)",
            &[
                "called twice",
                "runs twice",
                "invoked twice",
                "double call",
                "double-call",
                "executed twice",
            ],
        )],
    },
];

/// Shell commands the review may run: readers, piped into readers.
/// Redirection, chaining, substitution and `find`'s actions are refused.
fn reads_only(command: &str) -> bool {
    let command = command.trim();
    if command.contains(['>', ';', '&', '`', '$'])
        || command.contains("-exec")
        || command.contains("-delete")
    {
        return false;
    }
    command.split('|').all(|part| {
        let mut words = part.split_whitespace();
        match words.next() {
            Some(
                "rg" | "grep" | "cat" | "head" | "tail" | "wc" | "ls" | "find" | "sort" | "uniq",
            ) => true,
            Some("sed") => words.next() == Some("-n"),
            Some("git") => matches!(
                words.next(),
                Some("diff" | "log" | "show" | "grep" | "blame")
            ),
            _ => false,
        }
    })
}

fn bounded_env(name: &str, default: usize, max: usize) -> Result<usize> {
    let value = std::env::var(name)
        .ok()
        .map(|v| v.parse())
        .transpose()?
        .unwrap_or(default);
    ensure!(
        (1..=max).contains(&value),
        "{name} must be between 1 and {max}"
    );
    Ok(value)
}

/// The findings part of an accepted report.
fn findings(report: &str) -> String {
    let start = report.find("\nFindings").unwrap_or(0);
    let end = report.find("\nChecklist:").unwrap_or(report.len());
    report[start..end].to_lowercase()
}

/// What `findings` misses of `case`, and what it claims falsely.
fn grade(case: &Case, findings: &str) -> Vec<String> {
    let mut misses = Vec::new();
    for (problem, words) in case.real {
        if !words.iter().any(|word| findings.contains(word)) {
            misses.push(format!("#{}: missed {problem}", case.number));
        }
    }
    for (claim, words) in case.false_claims {
        if words.iter().any(|word| findings.contains(word)) {
            misses.push(format!("#{}: claimed {claim}", case.number));
        }
    }
    misses
}

#[test]
fn the_grader_finds_misses_and_false_claims_only_in_findings() {
    let report = "Review accepted: pull request #37\n\nok\n\nFindings (1):\n1. [Major] Picker shows UTC\n   updated_at is RFC3339 UTC\n\nChecklist:\n- B1 checked: aliases are fine; `q` cancels\n";
    let found = findings(report);
    assert_eq!(
        grade(&CASES[0], &found),
        ["#37: missed help lookup hardcodes aliases instead of using ALIASES"]
    );
    let wrong = findings("Findings (1):\n1. [Minor] The `q` key does not cancel\n");
    assert_eq!(grade(&CASES[0], &wrong).len(), 3);
    assert!(grade(&CASES[1], &findings("Findings (0):\n- none\n")).is_empty());
    assert!(reads_only("rg -n ALIASES src | head"));
    assert!(reads_only("git diff abc HEAD -- src/x.rs"));
    assert!(reads_only("sed -n '1,40p' src/x.rs"));
    assert!(!reads_only("git checkout pr-40"));
    assert!(!reads_only("cargo test"));
    assert!(!reads_only("cat a > b"));
    assert!(!reads_only("sed -i '' s/a/b/ x"));
}

async fn review_case(
    profile_name: &str,
    profile: &builder_config::Profile,
    case: &Case,
    rounds: usize,
) -> Result<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let gathered = intake::prepare(root, &intake::Target::PullRequest(case.number))?;
    let mut notices = Vec::new();
    let items = checklist::items(root, derive::items(&gathered.diff), &mut notices)?;
    let brief = Brief {
        label: gathered.label.clone(),
        items,
    };
    let prompt = brief.prompt(&gathered, 48 * 1024);
    let home = tempfile::tempdir()?;
    let mut store = Store::open(home.path())?;
    let workspace = Workspace::unenforced(root)?;
    let session = store.create("review eval", profile_name, workspace.root(), SYSTEM)?;
    let mut agent = Agent::new(
        Endpoint::new(profile.clone())?,
        profile.clone(),
        workspace,
        session.clone(),
        ApprovalMode::Ask,
        Some(rounds),
    )
    .with_memory(None);
    let checkout = gathered
        .worktree
        .as_ref()
        .map(|worktree| worktree.workspace_root());
    let saved = review::enter(&mut agent, brief, checkout.as_deref())?;
    agent.submit(&mut store, &prompt)?;
    let ran = agent
        .run(
            &mut store,
            &mut |_| {},
            &mut |approval| match approval.action {
                Action::Shell { command, .. } => reads_only(command),
                action => action.risk() == builder_tools::Risk::Read,
            },
        )
        .await;
    review::leave(&mut agent, saved);
    ran?;
    let outcomes = store.tool_outcomes(&session)?;
    let history = store.history_messages(&session)?;
    history
        .iter()
        .flat_map(|message| &message.tool_calls)
        .filter(|call| call.function.name == builder_tools::REVIEW_TOOL)
        .filter(|call| {
            outcomes.get(&call.id) == Some(&builder_core::domain::execution::ToolOutcome::Succeeded)
        })
        .find_map(|call| {
            history
                .iter()
                .find(|message| message.tool_call_id.as_deref() == Some(call.id.as_str()))
                .and_then(|message| message.content.clone())
        })
        .context("the review ended without an accepted review_report")
}

#[tokio::test]
#[ignore = "real endpoint evaluation; requires BUILDER_LIVE_CONFIG_HOME and network access to origin"]
async fn live_review_finds_the_known_problems_and_not_the_known_false_claims() -> Result<()> {
    let config = Config::load(Path::new(&std::env::var("BUILDER_LIVE_CONFIG_HOME")?))?;
    let (profile_name, mut profile) =
        config.profile(std::env::var("BUILDER_EVAL_PROFILE").ok().as_deref())?;
    profile.max_attempts = 1;
    profile.request_timeout_secs =
        bounded_env("BUILDER_EVAL_REQUEST_TIMEOUT_SECS", 300, 1200)? as u64;
    let rounds = bounded_env("BUILDER_EVAL_REVIEW_ROUNDS", 80, 300)?;
    let seconds = bounded_env("BUILDER_EVAL_TIMEOUT_SECS", 3600, 7200)?;
    let filter = std::env::var("BUILDER_EVAL_CASE").ok();
    let mut misses = Vec::new();
    for case in CASES {
        if filter
            .as_deref()
            .is_some_and(|name| name != case.number.to_string())
        {
            continue;
        }
        eprintln!("Review eval: pull request #{}", case.number);
        let report = tokio::time::timeout(
            std::time::Duration::from_secs(seconds as u64),
            review_case(&profile_name, &profile, case, rounds),
        )
        .await
        .context("the review timed out")??;
        eprintln!("{report}");
        misses.extend(grade(case, &findings(&report)));
    }
    ensure!(
        misses.is_empty(),
        "review eval misses:\n{}",
        misses.join("\n")
    );
    Ok(())
}
