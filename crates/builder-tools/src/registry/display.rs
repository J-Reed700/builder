use crate::{ASK_USER_TOOL, PHASE_HANDOFF_TOOL, SUBAGENT_EVIDENCE, SUBAGENT_TOOL};
use serde_json::Value;

/// One bounded, single-line description of a requested call, for status display.
/// Built from raw arguments so a malformed request still shows what was asked.
/// The text is untrusted data; callers sanitize and clip it for their terminal.
pub fn call_summary(name: &str, arguments: &str) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or(Value::Null);
    let field = |key: &str| args[key].as_str().unwrap_or_default().trim();
    let summary = match name {
        "read_file" => match (
            field("path"),
            args["start_line"].as_u64(),
            args["end_line"].as_u64(),
        ) {
            (path, Some(start), Some(end)) => format!("{path}:{start}-{end}"),
            (path, _, _) => path.to_owned(),
        },
        "list_files" => match field("glob") {
            "" => "**/*".to_owned(),
            glob => glob.to_owned(),
        },
        "search" => match (field("query"), field("glob")) {
            (query, "") => query.to_owned(),
            (query, glob) => format!("{query} in {glob}"),
        },
        "code_search" => field("query").to_owned(),
        SUBAGENT_TOOL => {
            let desc = field("description");
            if field("isolation") == "worktree" {
                format!("{desc} [worktree]")
            } else {
                desc.to_owned()
            }
        }
        "write_file" | "edit_file" => field("path").to_owned(),
        "apply_patch" | "multi_edit" => {
            let path = match field("path") {
                "" => args["edits"]
                    .as_array()
                    .and_then(|items| items.first())
                    .or_else(|| args["edits"].as_object().map(|_| &args["edits"]))
                    .and_then(|edit| edit.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim(),
                path => path,
            };
            let count = if let Some(items) = args["edits"].as_array() {
                Some(items.len())
            } else if args["edits"].is_object()
                || (args["patch"].as_str().is_none_or(|p| p.trim().is_empty())
                    && (args.get("new").is_some()
                        || args.get("new_text").is_some()
                        || args.get("new_string").is_some()))
            {
                Some(1)
            } else {
                None
            };
            match count {
                Some(count) if !path.is_empty() => format!("{path} · {count} edits"),
                Some(count) => format!("{count} edits"),
                None => path.to_owned(),
            }
        }
        "shell" | "shell_bg" => field("command").to_owned(),
        "shell_logs" => match args["wait_secs"].as_u64() {
            Some(secs) => format!("{} · wait {secs}s", field("id")),
            None => field("id").to_owned(),
        },
        "shell_stop" => field("id").to_owned(),
        "web_fetch" => match (field("url"), field("focus")) {
            (url, "") => url.to_owned(),
            (url, focus) => format!("{url} · {focus}"),
        },
        "web_search" => field("query").to_owned(),
        ASK_USER_TOOL => {
            let count = args["questions"].as_array().map_or(0, Vec::len);
            let first = args["questions"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(|q| q["question"].as_str())
                .unwrap_or_default()
                .trim();
            if first.is_empty() {
                format!("{count} question{}", if count == 1 { "" } else { "s" })
            } else if count <= 1 {
                first.to_owned()
            } else {
                format!("{count} questions · {first}")
            }
        }
        "lsp" => match (
            field("operation"),
            field("path"),
            args["line"].as_u64(),
            args["character"].as_u64(),
            field("query"),
        ) {
            (op, path, Some(line), Some(ch), _) if !path.is_empty() => {
                format!("{op} · {path}:{line}:{ch}")
            }
            (op, path, _, _, _) if !path.is_empty() => format!("{op} · {path}"),
            (op, _, _, _, query) if !query.is_empty() => format!("{op} · {query}"),
            (op, ..) => op.to_owned(),
        },
        "read_skill" => match field("file") {
            "" => field("name").to_owned(),
            file => format!("{} · {file}", field("name")),
        },
        PHASE_HANDOFF_TOOL => match (field("outcome"), field("summary")) {
            (outcome, "") => outcome.to_owned(),
            (outcome, summary) => format!("{outcome} · {summary}"),
        },
        "memory_search" => field("query").to_owned(),
        crate::REVIEW_TOOL => format!(
            "{} items · {} findings",
            args["items"].as_array().map_or(0, Vec::len),
            args["findings"].as_array().map_or(0, Vec::len)
        ),
        "memory_get" | "memory_upsert" | "memory_forget" => field("key").to_owned(),
        builder_core::domain::todo::TOOL => {
            match serde_json::from_value::<builder_core::domain::todo::List>(args["todos"].clone())
            {
                Ok(list) if list.items.is_empty() => "clear".to_owned(),
                Ok(list) => match list.current() {
                    Some((_, item)) => format!(
                        "{}/{} · {}",
                        list.completed(),
                        list.items.len(),
                        item.content.trim()
                    ),
                    None => format!("{0}/{0} done", list.items.len()),
                },
                Err(_) => String::new(),
            }
        }
        "research" => {
            let request = &args["request"];
            // One given beside the request is taken as its own (see
            // `Action::from_call`).
            let operation = request["operation"]
                .as_str()
                .or_else(|| args["operation"].as_str())
                .unwrap_or("?");
            match request["criterion"]
                .as_str()
                .or_else(|| request["query"].as_str())
                .or_else(|| request["command"].as_str())
                .or_else(|| request["claim"].as_str())
                .or_else(|| request["question"].as_str())
                .or_else(|| request["key"].as_str())
                .or_else(|| request["outcome"].as_str())
            {
                Some(detail) => format!("{operation} · {}", detail.trim()),
                None => operation.to_owned(),
            }
        }
        name if crate::extensions::mcp::is_mcp_tool_name(name) => match &args {
            Value::Object(map) if map.is_empty() => String::new(),
            Value::Null => String::new(),
            other => other.to_string(),
        },
        _ => String::new(),
    };
    one_line(&summary, 240)
}

/// A short outcome note for a completed call: the reason a call failed, or the
/// shape of what a successful call returned. Never a claim the tool succeeded.
pub fn result_note(name: &str, result: &str) -> Option<String> {
    for prefix in ["ERROR:", "DENIED:"] {
        if let Some(reason) = result.strip_prefix(prefix) {
            return Some(one_line(reason, 160));
        }
    }
    let note = match name {
        // Shell reports its own exit status; a nonzero exit is a successful
        // execution with a failing command, and the distinction must be visible.
        // A clean exit needs no note; the nonzero case is the one a user must
        // not mistake for success just because the tool call itself worked.
        "shell" => match result
            .strip_prefix("exit: ")
            .and_then(|rest| rest.split('\n').next())
        {
            Some("0" | "exit status: 0" | "exit code: 0") | None => return None,
            Some(status) => format!(
                "exit {}",
                status
                    .strip_prefix("exit status: ")
                    .or_else(|| status.strip_prefix("exit code: "))
                    .unwrap_or(status)
            ),
        },
        SUBAGENT_TOOL => {
            let header = result.lines().next()?;
            let calls = header
                .split(" · ")
                .find(|part| part.ends_with(" tool calls"))?;
            if header.starts_with(SUBAGENT_EVIDENCE) {
                format!("{calls} · no written report, evidence returned")
            } else {
                calls.to_owned()
            }
        }
        "search" if result.starts_with(crate::workspace::NO_MATCHES) => "no matches".to_owned(),
        "search" | "list_files" if result.starts_with(crate::workspace::NO_FILES) => {
            "no files matched the glob".to_owned()
        }
        "read_file" | "search" | "list_files" | "code_search" => {
            let lines = result.lines().filter(|line| !line.is_empty()).count();
            format!("{lines} lines")
        }
        _ => return None,
    };
    Some(one_line(&note, 160))
}

fn one_line(text: &str, max: usize) -> String {
    let mut out = String::with_capacity(text.len().min(max + 1));
    let mut space = true;
    for c in text.trim().chars() {
        if out.chars().count() >= max {
            out.push('…');
            break;
        }
        if c.is_whitespace() {
            if !space {
                out.push(' ');
                space = true;
            }
        } else {
            out.push(c);
            space = false;
        }
    }
    out.trim_end().to_owned()
}
