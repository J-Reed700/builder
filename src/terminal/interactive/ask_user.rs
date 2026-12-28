//! Interactive terminal handler for the structured `ask_user` tool.

use anyhow::{Result, bail};
use builder::terminal::ui;
use builder_app::agent::UserQuestionHandler;
use builder_tools::{UserQuestion, UserQuestionAnswer};
use console::style;
use std::io::{self, BufRead, IsTerminal, Write};

/// Terminal implementation of [`UserQuestionHandler`] for interactive REPL sessions.
pub(crate) struct TerminalQuestionHandler;

impl UserQuestionHandler for TerminalQuestionHandler {
    fn ask_user(&self, questions: &[UserQuestion]) -> Result<Vec<UserQuestionAnswer>> {
        if !io::stdin().is_terminal() {
            bail!("ask_user requires an interactive terminal; stdin is not a TTY");
        }
        let stdin = io::stdin();
        let mut input = stdin.lock();
        let mut output = io::stderr();
        prompt_questions(questions, &mut input, &mut output)
    }
}

fn prompt_questions(
    questions: &[UserQuestion],
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<Vec<UserQuestionAnswer>> {
    // Clear any in-progress spinner line before rendering the prompt block.
    let _ = write!(output, "\r\x1b[2K\n");
    writeln!(
        output,
        "  {}",
        style("? clarification requested").cyan().bold()
    )?;

    let mut answers = Vec::with_capacity(questions.len());
    for (idx, q) in questions.iter().enumerate() {
        let answer = prompt_one(idx + 1, questions.len(), q, input, output)?;
        answers.push(answer);
    }
    writeln!(output)?;
    let _ = output.flush();
    Ok(answers)
}

fn prompt_one(
    index: usize,
    total: usize,
    q: &UserQuestion,
    input: &mut dyn BufRead,
    output: &mut dyn Write,
) -> Result<UserQuestionAnswer> {
    let prefix = if total > 1 {
        format!("[{index}/{total}] ")
    } else {
        String::new()
    };
    writeln!(
        output,
        "\n  {}{}",
        style(&prefix).dim(),
        style(ui::safe(q.question.trim())).bold()
    )?;
    for (i, option) in q.options.iter().enumerate() {
        writeln!(output, "    {}. {}", i + 1, ui::safe(option.trim()))?;
    }
    if q.allow_other {
        writeln!(output, "    o. Other (enter custom answer)")?;
    }

    let hint = match (q.multi_select, q.allow_other) {
        (true, true) => format!(
            "Choose one or more (e.g. 1,2), or 'o' for custom [1-{}]: ",
            q.options.len()
        ),
        (true, false) => format!("Choose one or more (e.g. 1,2) [1-{}]: ", q.options.len()),
        (false, true) => format!("Choose 1-{} or 'o' for custom answer: ", q.options.len()),
        (false, false) => format!("Choose 1-{}: ", q.options.len()),
    };

    for _attempt in 0..5 {
        write!(output, "  {hint}")?;
        output.flush()?;
        let mut line = String::new();
        let read = input.read_line(&mut line)?;
        if read == 0 {
            bail!("Input closed before answering clarification question");
        }
        match parse_selection(line.trim(), q) {
            Ok(Selection::Chosen {
                selected,
                needs_other,
            }) => {
                let other = if needs_other {
                    write!(output, "  Enter custom answer: ")?;
                    output.flush()?;
                    let mut custom = String::new();
                    let n = input.read_line(&mut custom)?;
                    if n == 0 {
                        bail!("Input closed before entering custom answer");
                    }
                    let trimmed = custom.trim().to_owned();
                    if trimmed.is_empty() && selected.is_empty() {
                        writeln!(output, "  Please enter a non-empty answer.")?;
                        continue;
                    }
                    (!trimmed.is_empty()).then_some(trimmed)
                } else {
                    None
                };
                return Ok(UserQuestionAnswer {
                    question: q.question.clone(),
                    selected,
                    other,
                });
            }
            Ok(Selection::InlineOther(text)) => {
                return Ok(UserQuestionAnswer {
                    question: q.question.clone(),
                    selected: Vec::new(),
                    other: Some(text),
                });
            }
            Err(msg) => {
                writeln!(output, "  {msg}")?;
            }
        }
    }
    bail!("Too many invalid responses to clarification prompt")
}

enum Selection {
    Chosen {
        selected: Vec<String>,
        needs_other: bool,
    },
    InlineOther(String),
}

fn parse_selection(raw: &str, q: &UserQuestion) -> std::result::Result<Selection, String> {
    if raw.is_empty() {
        return Err("Please enter a choice.".into());
    }
    if q.allow_other && (raw.eq_ignore_ascii_case("o") || raw.eq_ignore_ascii_case("other")) {
        return Ok(Selection::Chosen {
            selected: Vec::new(),
            needs_other: true,
        });
    }

    let tokens: Vec<&str> = if q.multi_select {
        raw.split([',', ' '])
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect()
    } else {
        vec![raw]
    };

    let mut selected = Vec::new();
    let mut needs_other = false;
    let mut all_valid_tokens = true;
    for token in &tokens {
        if q.allow_other && (token.eq_ignore_ascii_case("o") || token.eq_ignore_ascii_case("other"))
        {
            needs_other = true;
            continue;
        }
        if let Ok(num) = token.parse::<usize>()
            && num >= 1
            && num <= q.options.len()
        {
            let opt = q.options[num - 1].trim().to_owned();
            if !selected.contains(&opt) {
                selected.push(opt);
            }
        } else {
            all_valid_tokens = false;
            break;
        }
    }

    if all_valid_tokens && (!selected.is_empty() || needs_other) {
        return Ok(Selection::Chosen {
            selected,
            needs_other,
        });
    }

    // When `allow_other` is enabled, let the user type a custom answer directly
    // instead of forcing an extra "o" round-trip.
    if q.allow_other {
        return Ok(Selection::InlineOther(raw.to_owned()));
    }

    Err(format!(
        "Invalid selection `{raw}`. Enter a number between 1 and {}.",
        q.options.len()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_question(multi_select: bool, allow_other: bool) -> UserQuestion {
        UserQuestion {
            question: "Which database?".into(),
            options: vec!["SQLite".into(), "Postgres".into(), "DuckDB".into()],
            multi_select,
            allow_other,
        }
    }

    #[test]
    fn prompts_single_select_multi_select_and_custom_other_cleanly() {
        let questions = vec![
            sample_question(false, true),
            sample_question(true, true),
            sample_question(false, false),
        ];
        let mut input = io::Cursor::new("2\n1,3,o\nRedis\n9\n1\n");
        let mut out = Vec::new();
        let answers = prompt_questions(&questions, &mut input, &mut out).unwrap();

        assert_eq!(answers.len(), 3);
        assert_eq!(answers[0].selected, vec!["Postgres"]);
        assert_eq!(answers[0].other, None);

        assert_eq!(answers[1].selected, vec!["SQLite", "DuckDB"]);
        assert_eq!(answers[1].other.as_deref(), Some("Redis"));

        // Question 3 rejected "9" (allow_other=false) and accepted "1".
        assert_eq!(answers[2].selected, vec!["SQLite"]);
        assert_eq!(answers[2].other, None);
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("Invalid selection `9`"), "{rendered}");
    }

    #[test]
    fn inline_custom_answer_works_when_allow_other_is_true() {
        let questions = vec![sample_question(false, true)];
        let mut input = io::Cursor::new("Use in-memory HashMap\n");
        let mut out = Vec::new();
        let answers = prompt_questions(&questions, &mut input, &mut out).unwrap();
        assert!(answers[0].selected.is_empty());
        assert_eq!(answers[0].other.as_deref(), Some("Use in-memory HashMap"));
    }

    #[test]
    fn eof_fails_cleanly_without_panicking() {
        let questions = vec![sample_question(false, true)];
        let mut input = io::Cursor::new("");
        let mut out = Vec::new();
        let err = prompt_questions(&questions, &mut input, &mut out).unwrap_err();
        assert!(err.to_string().contains("Input closed"), "{err:#}");
    }
}
