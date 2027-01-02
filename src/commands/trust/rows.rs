//! Parsing untrusted workspace hooks, MCP servers, and TOML settings into
//! escaped review rows.
use builder_config::trust::escape_untrusted as escape;
use builder_tools::{HookRunner, extensions::mcp::McpConfig};
use std::collections::BTreeSet;
use std::fmt::Write as _;

/// One word of a command line, quoted when it is empty or has anything but
/// plain characters, so that arguments with spaces stay distinguishable. The
/// result is shell-quoted text, not yet escaped for the terminal: escape it
/// after, which doubles any backslash, so a quote inside an argument reads
/// `'it'\\''s'` on screen for the shell's `'it'\''s'`.
fn word(text: &str) -> String {
    let plain = !text.is_empty()
        && text
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_-./:=@%+,".contains(c));
    if plain {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

fn scope(
    tools: &[String],
    path_globs: &[String],
    timeout_secs: Option<u64>,
    extra: &[(&str, bool)],
) -> String {
    let list = |items: &[String], all: &str| {
        if items.is_empty() {
            all.to_owned()
        } else {
            items
                .iter()
                .map(|item| format!("\"{}\"", escape(item)))
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    let mut line = format!(
        "applies to tools: {}; paths: {}",
        list(tools, "all"),
        list(path_globs, "all")
    );
    if let Some(seconds) = timeout_secs {
        let _ = write!(line, "; timeout {seconds}s");
    }
    for (name, on) in extra {
        if *on {
            let _ = write!(line, "; {name}");
        }
    }
    line
}

pub(super) fn hook_rows(source: &str) -> Result<Vec<Vec<String>>, &'static str> {
    let Ok(runner) = HookRunner::from_toml(source) else {
        return Err("is not valid");
    };
    let pre = runner.pre_hooks().iter().map(|hook| {
        vec![
            format!(
                "PreToolUse \"{}\": {}",
                escape(&hook.name),
                escape(&hook.command)
            ),
            scope(
                &hook.tools,
                &hook.path_globs,
                hook.timeout_secs,
                &[("fail_open (an error lets the call through)", hook.fail_open)],
            ),
        ]
    });
    let post = runner.post_hooks().iter().map(|hook| {
        vec![
            format!(
                "PostToolUse \"{}\": {}",
                escape(&hook.name),
                escape(&hook.command)
            ),
            scope(
                &hook.tools,
                &hook.path_globs,
                hook.timeout_secs,
                &[("run_on_error", hook.run_on_error)],
            ),
        ]
    });
    let lifecycle = runner
        .all_lifecycle_hooks()
        .into_iter()
        .map(|(event, hook)| {
            let mut details = Vec::new();
            if let Some(matcher) = hook.matcher.as_deref().filter(|m| !m.trim().is_empty()) {
                details.push(format!("matcher: \"{}\"", escape(matcher)));
            }
            if let Some(seconds) = hook.timeout_secs {
                details.push(format!("timeout {seconds}s"));
            }
            if hook.fail_open {
                details.push("fail_open".to_owned());
            }
            let mut row = vec![format!(
                "{} \"{}\": {}",
                event.display_name(),
                escape(&hook.name),
                escape(&hook.command)
            )];
            if !details.is_empty() {
                row.push(details.join("; "));
            }
            row
        });
    Ok(pre.chain(post).chain(lifecycle).collect())
}

pub(super) fn mcp_rows(
    source: &str,
    user_servers: &BTreeSet<String>,
) -> Result<Vec<Vec<String>>, &'static str> {
    let Ok(config) = McpConfig::from_json_valid_servers(source) else {
        return Err("is not valid");
    };
    Ok(config
        .mcp_servers
        .iter()
        .map(|(name, server)| {
            let invocation = std::iter::once(server.command.as_str())
                .chain(server.args.iter().map(String::as_str))
                .map(word)
                .collect::<Vec<_>>()
                .join(" ");
            let state = if server.enabled {
                "enabled"
            } else {
                "disabled"
            };
            let mut row = vec![format!(
                "\"{}\" [{state}]: {}",
                escape(name),
                escape(&invocation)
            )];
            if user_servers.contains(name) {
                row.push("replaces your own MCP server of the same name".to_owned());
            }
            if let Some(seconds) = server.timeout_secs {
                row.push(format!("timeout {seconds}s"));
            }
            if !server.env.is_empty() {
                let pairs: Vec<_> = server
                    .env
                    .iter()
                    .map(|(key, value)| format!("{}={}", escape(key), escape(value)))
                    .collect();
                row.push(format!("sets environment: {}", pairs.join(" ")));
            }
            row
        })
        .collect())
}

pub(super) fn setting_rows(file: &str, source: &str) -> Result<Vec<Vec<String>>, &'static str> {
    let Ok(table) = source.parse::<toml::Table>() else {
        return Err("is not valid");
    };
    let mut settings = Vec::new();
    collect_settings(String::new(), &table, &mut settings);
    Ok(settings
        .into_iter()
        .map(|(key, value)| vec![format!("{file}: {} = {}", escape(&key), value)])
        .collect())
}

/// Every leaf setting as `(dotted key, value as written)`. Strings are shown
/// quoted and escaped, so a `system_prompt` is read in full.
fn collect_settings(prefix: String, table: &toml::Table, out: &mut Vec<(String, String)>) {
    for (key, value) in table {
        let path = if prefix.is_empty() {
            key.clone()
        } else {
            format!("{prefix}.{key}")
        };
        match value {
            toml::Value::Table(inner) => collect_settings(path, inner, out),
            toml::Value::String(text) => out.push((path, format!("\"{}\"", escape(text)))),
            other => out.push((path, escape(&other.to_string()))),
        }
    }
}
