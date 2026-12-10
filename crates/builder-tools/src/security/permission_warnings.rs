//! Things in `[permissions]` that are valid but probably not what was meant,
//! for `builder config validate`.
//!
//! What a tool's calls risk is decided in one place, [`Action::risk`]. The
//! tools that only read, and those that write files, are found by building a
//! sample call of every tool in [`crate::definitions`] and asking it, so this
//! module cannot drift from it.

use crate::{Action, Risk};
use builder_core::{
    config::PermissionsConfig,
    domain::protocol::{Function, ToolCall},
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

/// Tools with some operations that are reads and some that are not: only the
/// others are ever asked about.
const MIXED_RISK_TOOLS: &[&str] = &["research", "subagent"];

/// A sample call of tool `name`: every required argument given a value of its
/// declared type.
fn sample(definition: &Value) -> Option<Action> {
    let function = definition.get("function")?;
    let name = function.get("name")?.as_str()?;
    let schema = function.get("parameters")?;
    let properties = schema.get("properties")?.as_object()?;
    let required = schema.get("required")?.as_array()?;
    let mut arguments = serde_json::Map::new();
    for key in required.iter().filter_map(Value::as_str) {
        let kind = properties.get(key)?.get("type")?.as_str()?;
        arguments.insert(
            key.to_owned(),
            match kind {
                "string" => json!("a"),
                "integer" | "number" => json!(1),
                "boolean" => json!(false),
                "array" => json!([]),
                _ => json!({}),
            },
        );
    }
    Action::from_call(&ToolCall {
        id: "sample".into(),
        kind: "function".into(),
        function: Function {
            name: name.to_owned(),
            arguments: Value::Object(arguments).to_string(),
        },
    })
    .ok()
}

/// Every built-in tool definition, memory tools included.
fn defined() -> Vec<Value> {
    let mut tools = crate::definitions();
    tools.extend(crate::memory_definitions());
    tools.push(crate::extensions::skills::read_skill_tool_definition());
    tools
}

/// The built-in tools, with what a sample call of each risks and whether it
/// rewrites a file. A tool no sample can be built for is not listed.
fn built_in_tools() -> Vec<(String, Risk, bool)> {
    defined()
        .iter()
        .filter_map(sample)
        .map(|action| {
            (
                action.tool_name().to_owned(),
                action.risk(),
                action.is_file_mutation(),
            )
        })
        .collect()
}

/// The tools every call of which is a read, so that reading is never put to
/// the user.
pub fn read_only_tools() -> BTreeSet<String> {
    built_in_tools()
        .into_iter()
        .filter(|(name, risk, _)| *risk == Risk::Read && !MIXED_RISK_TOOLS.contains(&name.as_str()))
        .map(|(name, ..)| name)
        .collect()
}

/// The tools that rewrite a workspace file.
pub fn file_writing_tools() -> BTreeSet<String> {
    built_in_tools()
        .into_iter()
        .filter(|(_, _, writes)| *writes)
        .map(|(name, ..)| name)
        .collect()
}

/// What is wrong with the tool lists of `config`, one message per finding:
///
/// - an `ask_tools` entry for a tool that only reads never asks, because
///   reading is never put to the user (`deny_tools` does refuse a read);
/// - `deny_tools` or `ask_tools` that names some of the tools that write
///   files and not all, which leaves the others to do the same job;
/// - a name that is no tool, which can never match.
pub fn permission_warnings(config: &PermissionsConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    let reads = read_only_tools();
    let writers = file_writing_tools();
    let tools = built_in_tools();
    let defined_names: BTreeSet<String> = defined()
        .iter()
        .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_owned))
        .collect();
    for entry in &config.ask_tools {
        let tool = entry.trim().to_ascii_lowercase();
        if reads.contains(&tool) {
            warnings.push(format!(
                "ask_tools entry `{entry}` has no effect: `{tool}` counts as a read, and a read is never put to you. Use deny_tools to refuse it"
            ));
        } else if MIXED_RISK_TOOLS.contains(&tool.as_str()) {
            warnings.push(format!(
                "ask_tools entry `{entry}` only asks about the calls of `{tool}` that run commands or change files; its reads are never put to you"
            ));
        }
    }
    for (key, list) in [
        ("deny_tools", &config.deny_tools),
        ("ask_tools", &config.ask_tools),
    ] {
        let named: BTreeSet<String> = list
            .iter()
            .map(|entry| entry.trim().to_ascii_lowercase())
            .filter(|tool| writers.contains(tool))
            .collect();
        if !named.is_empty() && named != writers {
            let missing: Vec<&str> = writers.difference(&named).map(String::as_str).collect();
            warnings.push(format!(
                "{key} names {} but not {}, which also write files",
                join(&named),
                missing.join(", ")
            ));
        }
        for entry in list {
            let tool = entry.trim().to_ascii_lowercase();
            if tool.starts_with("mcp__")
                || tools.iter().any(|(name, ..)| *name == tool)
                || defined_names.contains(&tool)
            {
                continue;
            }
            if MIXED_RISK_TOOLS.contains(&tool.as_str()) {
                continue;
            }
            let near = tools
                .iter()
                .map(|(name, ..)| name.as_str())
                .find(|name| distance(name, &tool) <= 2);
            warnings.push(match near {
                Some(near) => format!(
                    "{key} entry `{entry}` names no tool, so it never matches. Did you mean `{near}`?"
                ),
                None => format!("{key} entry `{entry}` names no tool, so it never matches"),
            });
        }
    }
    warnings
}

fn join(names: &BTreeSet<String>) -> String {
    names.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// Edit distance, for a typo hint.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (previous + usize::from(x != *y))
                .min(row[j] + 1)
                .min(above + 1);
            previous = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(ask: &[&str], deny: &[&str]) -> PermissionsConfig {
        PermissionsConfig {
            ask_tools: ask.iter().map(|tool| (*tool).into()).collect(),
            deny_tools: deny.iter().map(|tool| (*tool).into()).collect(),
            ..Default::default()
        }
    }

    /// Every tool that is defined gets a sample call, so a new tool cannot
    /// escape the lists, and the lists are what `Action::risk` says.
    #[test]
    fn every_defined_tool_is_classified_from_its_own_risk() {
        let defined: BTreeSet<String> = defined()
            .iter()
            .filter_map(|definition| definition["function"]["name"].as_str().map(str::to_owned))
            .collect();
        let sampled: BTreeSet<String> = built_in_tools()
            .into_iter()
            .map(|(name, ..)| name)
            .collect();
        // `research` takes a nested request, and it is mixed whatever the sample.
        let unsampled: Vec<&String> = defined
            .difference(&sampled)
            .filter(|name| !MIXED_RISK_TOOLS.contains(&name.as_str()))
            .collect();
        assert!(
            unsampled.is_empty(),
            "a tool no sample call can be built for: {unsampled:?}"
        );
        let reads = read_only_tools();
        for tool in [
            "list_files",
            "read_file",
            "search",
            "code_search",
            "memory_search",
            "memory_get",
            "memory_upsert",
            "todo_write",
            "shell_logs",
            "read_skill",
        ] {
            assert!(reads.contains(tool), "{tool} is a read: {reads:?}");
        }
        for tool in ["shell", "shell_bg", "write_file", "research", "subagent"] {
            assert!(!reads.contains(tool), "{tool} is not read-only");
        }
        assert_eq!(
            file_writing_tools().into_iter().collect::<Vec<_>>(),
            ["apply_patch", "edit_file", "multi_edit", "write_file"]
        );
    }

    #[test]
    fn an_ask_for_a_tool_that_only_reads_is_reported_as_inert() {
        let warnings = permission_warnings(&config(
            &["Read_File", "memory_upsert", "research", "shell"],
            &[],
        ));
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert!(warnings[0].contains("Read_File") && warnings[0].contains("no effect"));
        assert!(warnings[1].contains("memory_upsert"));
        assert!(warnings[2].contains("research") && warnings[2].contains("only asks"));
        assert!(permission_warnings(&PermissionsConfig::default()).is_empty());
    }

    #[test]
    fn denying_some_of_the_file_writing_tools_names_the_others() {
        let warnings = permission_warnings(&config(&[], &["edit_file"]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("deny_tools names edit_file")
                && warnings[0].contains("apply_patch, multi_edit, write_file"),
            "{warnings:?}"
        );
        let all = ["edit_file", "write_file", "multi_edit", "apply_patch"];
        assert!(permission_warnings(&config(&all, &all)).is_empty());
        assert_eq!(permission_warnings(&config(&["write_file"], &[])).len(), 1);
    }

    #[test]
    fn a_name_that_is_no_tool_is_reported_with_a_hint() {
        let warnings = permission_warnings(&config(&[], &["shel", "mcp__x__y", "shell_bg"]));
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("`shel`") && warnings[0].contains("Did you mean `shell`"));
    }
}
