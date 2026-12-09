//! Extensible `PreToolUse` and `PostToolUse` hook runner.
//!
//! Loads optional hook definitions from `<workspace>/.builder/hooks.toml` and
//! `~/.config/builder/hooks.toml` (skipped when absent so default execution is
//! a zero-overhead no-op).
//!
//! - `PreToolUse` hooks inspect tool name, target path, and arguments, and may
//!   allow or block execution with a clear reason message.
//! - `PostToolUse` hooks run after tool execution (for example `cargo check` or
//!   a linter after file edits) and return compact, secret-redacted feedback.
//!
//! Every hook runs in a secret-scrubbed environment with a bounded timeout and
//! process-group cleanup on cancellation or expiry.

use crate::{env, redact};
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
const MAX_STDIN_PAYLOAD_BYTES: usize = 16 * 1024;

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
}

impl HookRunner {
    /// Create a no-op hook runner with no configured hooks.
    pub fn empty() -> Self {
        Self::default()
    }

    /// Parse hooks from TOML source text.
    pub fn from_toml(source: &str) -> Result<Self> {
        let config: HookConfig = toml::from_str(source).context("Invalid hooks TOML")?;
        validate_config(&config)?;
        Ok(Self { config })
    }

    /// Construct directly from a [`HookConfig`].
    pub fn from_config(config: HookConfig) -> Result<Self> {
        validate_config(&config)?;
        Ok(Self { config })
    }

    /// Load hooks from `<workspace_root>/.builder/hooks.toml` only.
    /// Returns an empty runner if the file does not exist.
    pub fn load_workspace_only(workspace_root: &Path) -> Result<Self> {
        let path = workspace_root.join(".builder/hooks.toml");
        if !path.exists() {
            return Ok(Self::empty());
        }
        verify_not_symlink(workspace_root, &path)?;
        let raw = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        Self::from_toml(&raw)
    }

    /// Load hooks from both user-global (`~/.config/builder/hooks.toml`, unless
    /// `BUILDER_DISABLE_USER_HOOKS=1`) and workspace-local
    /// (`<workspace_root>/.builder/hooks.toml`). Missing files are ignored;
    /// invalid files are skipped only when loading optional defaults — call
    /// [`Self::load_workspace_only`] if you want parse errors surfaced.
    pub fn load_for_workspace(workspace_root: &Path) -> Self {
        let mut combined = HookConfig::default();

        if std::env::var("BUILDER_DISABLE_USER_HOOKS").ok().as_deref() != Some("1")
            && let Some(user_path) = user_hooks_path()
            && user_path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&user_path)
            && let Ok(parsed) = toml::from_str::<HookConfig>(&raw)
            && validate_config(&parsed).is_ok()
        {
            combined.pre_tool_use.extend(parsed.pre_tool_use);
            combined.post_tool_use.extend(parsed.post_tool_use);
        }

        if let Ok(local) = Self::load_workspace_only(workspace_root) {
            combined.pre_tool_use.extend(local.config.pre_tool_use);
            combined.post_tool_use.extend(local.config.post_tool_use);
        }

        Self { config: combined }
    }

    /// Returns true if no `PreToolUse` or `PostToolUse` hooks are configured.
    pub fn is_empty(&self) -> bool {
        self.config.pre_tool_use.is_empty() && self.config.post_tool_use.is_empty()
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
    ) -> Result<PreToolDecision> {
        if self.config.pre_tool_use.is_empty() {
            return Ok(PreToolDecision::Allow);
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
                        return Ok(PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason: format!("hook timed out after {timeout}s"),
                        });
                    }
                    // Structured JSON decision on stdout overrides exit 0 if decision=="block".
                    if let Some(block_reason) = parse_json_block(&outcome.stdout) {
                        return Ok(PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason: block_reason,
                        });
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
                        return Ok(PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason,
                        });
                    }
                }
                Err(error) => {
                    if hook.fail_open {
                        continue;
                    }
                    return Ok(PreToolDecision::Block {
                        hook: hook.name.clone(),
                        reason: format!("hook failed to execute: {error:#}"),
                    });
                }
            }
        }

        Ok(PreToolDecision::Allow)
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
        let redacted_excerpt =
            truncate_bytes(&redact::redact_secrets(tool_output), MAX_HOOK_OUTPUT_BYTES);
        let payload = build_payload(
            "post_tool_use",
            ctx,
            Some(succeeded),
            Some(&redacted_excerpt),
        );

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

fn build_payload(
    event: &str,
    ctx: &HookContext,
    succeeded: Option<bool>,
    output_excerpt: Option<&str>,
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
    if let Some(excerpt) = output_excerpt {
        obj["output_excerpt"] = Value::String(excerpt.to_owned());
    }
    let serialized = serde_json::to_string(&obj).unwrap_or_else(|_| "{}".to_owned());
    let redacted = redact::redact_secrets(&serialized);
    truncate_bytes(&redacted, MAX_STDIN_PAYLOAD_BYTES).into_bytes()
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

fn truncate_bytes(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_owned();
    }
    let mut cut = limit;
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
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
            .await
            .unwrap();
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
            .await
            .unwrap();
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
            .await
            .unwrap();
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
            .await
            .unwrap();
        assert!(matches!(
            decision,
            PreToolDecision::Block { hook, reason }
                if hook == "slow-hook" && reason.contains("timed out")
        ));
    }
}
