//! Slash-command argument tokenizer with quote, escape, and JSON-literal support.

use anyhow::{Result, ensure};
use std::iter::Peekable;
use std::str::Chars;

/// Split a slash-command argument tail into tokens, respecting single/double
/// quotes, backslash escapes, and unquoted JSON `{...}` / `[...]` values.
pub(crate) fn split_args(input: &str) -> Result<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            c if c.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            '{' | '[' => {
                in_token = true;
                consume_json_value(ch, &mut chars, &mut current)?;
            }
            '\'' => {
                in_token = true;
                consume_single_quoted(&mut chars, &mut current)?;
            }
            '"' => {
                in_token = true;
                consume_double_quoted(&mut chars, &mut current)?;
            }
            '\\' => {
                in_token = true;
                current.push(chars.next().unwrap_or('\\'));
            }
            other => {
                in_token = true;
                current.push(other);
            }
        }
    }
    if in_token {
        args.push(current);
    }
    Ok(args)
}

fn consume_json_value(
    opening: char,
    chars: &mut Peekable<Chars<'_>>,
    current: &mut String,
) -> Result<()> {
    current.push(opening);
    let mut depth = 1usize;
    let mut in_json_str = false;
    let mut escaped = false;
    for inner in chars.by_ref() {
        current.push(inner);
        if in_json_str {
            if escaped {
                escaped = false;
            } else if inner == '\\' {
                escaped = true;
            } else if inner == '"' {
                in_json_str = false;
            }
            continue;
        }
        match inner {
            '"' => in_json_str = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
    }
    ensure!(
        !in_json_str && depth == 0,
        "Unclosed JSON value in command arguments"
    );
    Ok(())
}

fn consume_single_quoted(chars: &mut Peekable<Chars<'_>>, current: &mut String) -> Result<()> {
    let mut closed = false;
    for inner in chars.by_ref() {
        if inner == '\'' {
            closed = true;
            break;
        }
        current.push(inner);
    }
    ensure!(closed, "Unclosed single quote in command arguments");
    Ok(())
}

fn consume_double_quoted(chars: &mut Peekable<Chars<'_>>, current: &mut String) -> Result<()> {
    let mut closed = false;
    while let Some(inner) = chars.next() {
        if inner == '"' {
            closed = true;
            break;
        }
        if inner == '\\'
            && let Some(&next) = chars.peek()
            && matches!(next, '"' | '\\')
            && let Some(consumed) = chars.next()
        {
            current.push(consumed);
        } else {
            current.push(inner);
        }
    }
    ensure!(closed, "Unclosed double quote in command arguments");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_args_handles_quotes_escapes_and_json_values() {
        assert_eq!(
            split_args(r#"model=qwen4 reasoning_effort=none extra_body.chat_template_kwargs={"enable_thinking":false} stop="END, STOP" single='a b'"#).unwrap(),
            vec![
                "model=qwen4",
                "reasoning_effort=none",
                r#"extra_body.chat_template_kwargs={"enable_thinking":false}"#,
                "stop=END, STOP",
                "single=a b",
            ]
        );
        assert_eq!(
            split_args(r#"extra_body.chat_template_kwargs='{"enable_thinking": false}'"#).unwrap(),
            vec![r#"extra_body.chat_template_kwargs={"enable_thinking": false}"#]
        );
        assert_eq!(
            split_args(r#"completion.stop=["<|im_end|>", "END"] extra_body.chat_template_kwargs={"enable_thinking": false}"#).unwrap(),
            vec![
                r#"completion.stop=["<|im_end|>", "END"]"#,
                r#"extra_body.chat_template_kwargs={"enable_thinking": false}"#,
            ]
        );
        assert!(split_args("stop=\"unclosed").is_err());
        assert!(split_args("stop='unclosed").is_err());
        assert!(split_args("extra_body.x={\"a\":1").is_err());
    }
}
