//! What `/review` reviews, gathered by Builder rather than the model: the
//! diff, and a detached checkout of its head under `.builder/worktrees`. The
//! user's checkout is never switched, stashed or written; fetching a pull
//! request adds objects to the repository and updates `origin`'s tracking
//! ref of its base, as any `git fetch` does.

use crate::agent::worktree::IsolatedWorktree;
use anyhow::{Context, Result, bail, ensure};
use std::{fmt, path::Path, process::Command};

/// What to review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// The user's uncommitted changes, reviewed in place.
    Working,
    /// A GitHub pull request on `origin`.
    PullRequest(u64),
    /// A branch, tag or commit, against the default branch.
    Revision(String),
}

impl Target {
    /// `""` for the working changes; `37`, `#37` or a pull request URL; any
    /// other single word as a revision.
    pub fn parse(argument: &str) -> Result<Self> {
        let argument = argument.trim();
        if argument.is_empty() {
            return Ok(Self::Working);
        }
        ensure!(
            !argument.contains(char::is_whitespace),
            "Usage: /review [<pr number>|<pr url>|<branch>] or /review lesson <text>"
        );
        let number = argument.strip_prefix('#').unwrap_or(argument);
        if let Ok(number) = number.parse::<u64>() {
            return Ok(Self::PullRequest(number));
        }
        if argument.starts_with("http://") || argument.starts_with("https://") {
            let url = url::Url::parse(argument).context("Not a pull request URL")?;
            let segments: Vec<&str> = url
                .path_segments()
                .map(Iterator::collect)
                .unwrap_or_default();
            if let Some(position) = segments.iter().position(|segment| *segment == "pull")
                && let Some(Ok(number)) = segments.get(position + 1).map(|n| n.parse::<u64>())
            {
                return Ok(Self::PullRequest(number));
            }
            bail!("Not a pull request URL: {argument}");
        }
        ensure!(
            !argument.starts_with('-'),
            "A revision cannot start with '-': {argument}"
        );
        Ok(Self::Revision(argument.to_owned()))
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Working => f.write_str("the uncommitted changes"),
            Self::PullRequest(number) => write!(f, "pull request #{number}"),
            Self::Revision(revision) => write!(f, "{revision}"),
        }
    }
}

/// A change ready to review.
#[derive(Debug)]
pub struct Intake {
    pub label: String,
    /// The commit the change is measured from.
    pub base: String,
    /// The head, as shown to the user.
    pub head: String,
    /// The head as `git diff` names it in the review's workspace.
    pub head_spec: String,
    pub stat: String,
    pub diff: String,
    /// The head's checkout; `None` when the working changes are reviewed in
    /// place. Dropping it removes the checkout.
    pub worktree: Option<IsolatedWorktree>,
}

/// Gathers `target` for review in the repository holding `root`.
pub fn prepare(root: &Path, target: &Target) -> Result<Intake> {
    git(root, &["rev-parse", "--is-inside-work-tree"]).context("/review needs a git repository")?;
    match target {
        Target::Working => working(root),
        Target::PullRequest(number) => pull_request(root, *number),
        Target::Revision(revision) => {
            let head = commit(root, revision)?;
            let default = default_branch(root)?;
            let base = git(root, &["merge-base", &default, &head])?
                .trim()
                .to_owned();
            checked_out(root, revision.clone(), base, head)
        }
    }
}

fn working(root: &Path) -> Result<Intake> {
    let base = commit(root, "HEAD")?;
    let mut diff = git(root, &["diff", "HEAD"])?;
    let mut stat = git(root, &["diff", "--stat", "HEAD"])?;
    let untracked = git(root, &["ls-files", "--others", "--exclude-standard"])?;
    let untracked: Vec<&str> = untracked.lines().filter(|line| !line.is_empty()).collect();
    if !untracked.is_empty() {
        stat.push_str(&format!("untracked: {}\n", untracked.join(", ")));
        diff.push_str(&format!(
            "\n[Untracked files, not in the diff; read them: {}]\n",
            untracked.join(", ")
        ));
    }
    ensure!(
        !diff.trim().is_empty(),
        "No uncommitted changes to review. Name a pull request or branch: /review 42"
    );
    Ok(Intake {
        label: "uncommitted changes".into(),
        head: "the working tree".into(),
        head_spec: String::new(),
        base,
        stat,
        diff,
        worktree: None,
    })
}

fn pull_request(root: &Path, number: u64) -> Result<Intake> {
    let base_branch = pull_request_base(root, number);
    git(
        root,
        &[
            "fetch",
            "--no-tags",
            "--quiet",
            "origin",
            &format!("pull/{number}/head"),
        ],
    )
    .with_context(|| format!("Could not fetch pull request #{number} from origin"))?;
    let head = commit(root, "FETCH_HEAD")?;
    // The base as origin has it now, read from FETCH_HEAD: a remote-tracking
    // ref may be stale, or not updated by this fetch at all (a single-branch
    // clone, a custom refspec), and a stale base puts commits already merged
    // into the diff.
    let branch = match base_branch {
        Some(branch) => branch,
        None => default_branch(root)?
            .trim_start_matches("origin/")
            .to_owned(),
    };
    git(root, &["fetch", "--no-tags", "--quiet", "origin", &branch])
        .with_context(|| format!("Could not fetch {branch} from origin"))?;
    let base_tip = commit(root, "FETCH_HEAD")?;
    let base = git(root, &["merge-base", &base_tip, &head])?
        .trim()
        .to_owned();
    checked_out(root, format!("pull request #{number}"), base, head)
}

/// The pull request's base branch as `gh` reports it, when `gh` is there.
fn pull_request_base(root: &Path, number: u64) -> Option<String> {
    let output = Command::new("gh")
        .current_dir(root)
        .env_clear()
        .envs(builder_tools::security::env::scrubbed_env())
        .env("GH_PROMPT_DISABLED", "1")
        .args([
            "pr",
            "view",
            &number.to_string(),
            "--json",
            "baseRefName",
            "--jq",
            ".baseRefName",
        ])
        .output()
        .ok()?;
    let branch = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    (output.status.success() && !branch.is_empty() && !branch.starts_with('-')).then_some(branch)
}

fn checked_out(root: &Path, label: String, base: String, head: String) -> Result<Intake> {
    ensure!(
        base != head,
        "{label} has no commits beyond its base; nothing to review"
    );
    let stat = git(root, &["diff", "--stat", &base, &head])?;
    let diff = git(root, &["diff", &base, &head])?;
    let worktree = IsolatedWorktree::create_at(root, &head)
        .with_context(|| format!("Could not check out {label} for review"))?;
    Ok(Intake {
        head: format!("{} ({label})", short(&head)),
        head_spec: "HEAD".into(),
        base: short(&base).to_owned(),
        label,
        stat,
        diff,
        worktree: Some(worktree),
    })
}

/// The default branch to measure a revision from: `origin`'s, else a local
/// `main` or `master`.
fn default_branch(root: &Path) -> Result<String> {
    if let Ok(name) = git(root, &["rev-parse", "--abbrev-ref", "origin/HEAD"]) {
        let name = name.trim();
        if !name.is_empty() && name != "origin/HEAD" {
            return Ok(name.to_owned());
        }
    }
    for candidate in ["origin/main", "origin/master", "main", "master"] {
        if commit(root, candidate).is_ok() {
            return Ok(candidate.to_owned());
        }
    }
    bail!("Could not find the default branch to compare against (origin/HEAD, main or master)")
}

fn commit(root: &Path, revision: &str) -> Result<String> {
    let spec = format!("{revision}^{{commit}}");
    Ok(git(root, &["rev-parse", "--verify", "--quiet", &spec])
        .with_context(|| format!("No commit named {revision}"))?
        .trim()
        .to_owned())
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(10)]
}

/// Runs git in `root` without a terminal prompt; its output, or an error
/// naming the command and what git said.
fn git(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("git")
        .current_dir(root)
        .env_clear()
        .envs(builder_tools::security::env::scrubbed_env())
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()
        .context("Could not run git")?;
    ensure!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}
