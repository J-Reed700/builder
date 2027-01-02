//! Interactive terminal handler for the structured `ask_user` tool.

use super::permissions::{next_for_modal, one_line};
use anyhow::{Result, bail};
use builder::terminal::{
    input::plain::{PlainLine, read_line},
    tui, ui,
};
use builder_app::agent::UserQuestionHandler;
use builder_tools::{UserQuestion, UserQuestionAnswer};
use console::style;
use crossterm::event::{Event, KeyCode, KeyModifiers};
#[cfg(test)]
use std::io::BufRead;
use std::io::{self, IsTerminal, Write};

/// Terminal implementation of [`UserQuestionHandler`] for interactive REPL sessions.
pub(crate) struct TerminalQuestionHandler {
    pub plain: bool,
}

/// The user pressed Ctrl+C at a question: the turn stops.
#[derive(Debug)]
pub(crate) struct QuestionInterrupted;

impl std::fmt::Display for QuestionInterrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The user interrupted the question")
    }
}

impl std::error::Error for QuestionInterrupted {}

impl UserQuestionHandler for TerminalQuestionHandler {
    fn ask_user(&self, questions: &[UserQuestion]) -> Result<Vec<UserQuestionAnswer>> {
        if !io::stdin().is_terminal() {
            bail!("ask_user requires an interactive terminal; stdin is not a TTY");
        }
        if !self.plain && tui::is_active() {
            return prompt_questions_tui(questions);
        }
        let mut output = io::stderr();
        prompt_questions(questions, &mut Typed, &mut output)
    }
}

/// Where answers come from.
trait Answers {
    fn line(&mut self, prompt: &str, output: &mut dyn Write) -> Result<String>;
}

/// Lines typed at the terminal.
struct Typed;

impl Answers for Typed {
    fn line(&mut self, prompt: &str, output: &mut dyn Write) -> Result<String> {
        write!(output, "  {prompt} ")?;
        output.flush()?;
        match read_line()? {
            PlainLine::Text(line) => Ok(line),
            PlainLine::End => bail!("Input closed before answering clarification question"),
            PlainLine::Interrupted => {
                writeln!(output)?;
                Err(QuestionInterrupted.into())
            }
        }
    }
}

/// Lines from a reader, in place of a terminal's.
#[cfg(test)]
struct Cooked<R>(R);

#[cfg(test)]
impl<R: BufRead> Answers for Cooked<R> {
    fn line(&mut self, prompt: &str, output: &mut dyn Write) -> Result<String> {
        write!(output, "  {prompt} ")?;
        output.flush()?;
        let mut line = String::new();
        if self.0.read_line(&mut line)? == 0 {
            bail!("Input closed before answering clarification question");
        }
        Ok(line)
    }
}

fn prompt_questions_tui(questions: &[UserQuestion]) -> Result<Vec<UserQuestionAnswer>> {
    tui::events::discard_waiting();
    let mut answers = Vec::with_capacity(questions.len());
    for (idx, q) in questions.iter().enumerate() {
        let progress = (questions.len() > 1).then(|| format!("[{}/{}]", idx + 1, questions.len()));
        let answer = prompt_one_tui(progress, q)?;
        answers.push(answer);
    }
    tui::set_ask_user_modal(None);
    Ok(answers)
}

fn prompt_one_tui(progress: Option<String>, q: &UserQuestion) -> Result<UserQuestionAnswer> {
    let hint = match (q.multi_select, q.allow_other) {
        (true, true) => format!("Choose (e.g. 1,2) or 'o' [1-{}]:", q.options.len()),
        (true, false) => format!("Choose (e.g. 1,2) [1-{}]:", q.options.len()),
        (false, true) => format!("↑↓ + Enter, 1-{}, or 'o':", q.options.len()),
        (false, false) => format!("↑↓ + Enter or 1-{}:", q.options.len()),
    };
    let options: Vec<String> = q.options.iter().map(|o| o.trim().to_owned()).collect();
    let mut selected_idx = 0usize;
    let mut typed = String::new();
    let mut error_note: Option<String> = None;

    let view = AskView {
        progress: &progress,
        q,
        options: &options,
        hint: &hint,
    };

    for _attempt in 0..5 {
        let raw = read_tui_question_input(&view, None, &mut selected_idx, &mut typed, &error_note)?;
        let effective = if raw.trim().is_empty() && !options.is_empty() {
            (selected_idx + 1).to_string()
        } else {
            raw
        };
        match parse_selection(effective.trim(), q) {
            Ok(Selection::Chosen {
                selected,
                needs_other,
            }) => {
                let other = if needs_other {
                    let mut custom_typed = String::new();
                    let custom = read_tui_question_input(
                        &view,
                        Some("Enter custom answer:"),
                        &mut selected_idx,
                        &mut custom_typed,
                        &None,
                    )?;
                    let trimmed = custom.trim().to_owned();
                    if trimmed.is_empty() && selected.is_empty() {
                        error_note = Some("Please enter a non-empty answer.".into());
                        continue;
                    }
                    (!trimmed.is_empty()).then_some(trimmed)
                } else {
                    None
                };
                tui::set_ask_user_modal(None);
                return Ok(UserQuestionAnswer {
                    question: q.question.clone(),
                    selected,
                    other,
                });
            }
            Ok(Selection::InlineOther(text)) => {
                tui::set_ask_user_modal(None);
                return Ok(UserQuestionAnswer {
                    question: q.question.clone(),
                    selected: Vec::new(),
                    other: Some(text),
                });
            }
            Err(msg) => {
                error_note = Some(msg);
            }
        }
    }
    tui::set_ask_user_modal(None);
    bail!("Too many invalid responses to clarification prompt")
}

struct AskView<'a> {
    progress: &'a Option<String>,
    q: &'a UserQuestion,
    options: &'a [String],
    hint: &'a str,
}

fn read_tui_question_input(
    view: &AskView<'_>,
    custom_prompt: Option<&str>,
    selected_idx: &mut usize,
    typed: &mut String,
    error_note: &Option<String>,
) -> Result<String> {
    let mut modal = tui::state::AskUserModalState {
        progress: view.progress.clone(),
        question: view.q.question.trim().to_owned(),
        options: view.options.to_vec(),
        allow_other: view.q.allow_other,
        selected_idx: *selected_idx,
        scroll: Some(0),
        hint: view.hint.to_owned(),
        typed: typed.clone(),
        custom_prompt: custom_prompt.map(str::to_owned),
        error_note: error_note.clone(),
    };
    loop {
        modal.selected_idx = *selected_idx;
        modal.typed.clone_from(typed);
        let event = next_for_modal(|| tui::set_ask_user_modal(Some(modal.clone())))?;
        if let Some(lines) = tui::events::scrolls(&event) {
            let (columns, height) = tui::terminal_size();
            let rows = modal.rows(tui::state::AskUserModalState::inner_width(columns));
            let (start, visible) = modal.window(&rows, height);
            let last = rows.len() - visible;
            modal.scroll = Some(start.saturating_add_signed(lines).min(last));
            continue;
        }
        match event {
            Event::Paste(text) => typed.push_str(&one_line(&text)),
            Event::Mouse(mouse) => {
                if let Some(tui::state::ClickTarget::ModalOption(idx)) = tui::handle_mouse(mouse)
                    && custom_prompt.is_none()
                {
                    if idx < view.options.len() {
                        *selected_idx = idx;
                        modal.scroll = None;
                        return Ok((idx + 1).to_string());
                    } else if view.q.allow_other && idx == view.options.len() {
                        return Ok("o".to_owned());
                    }
                }
            }
            Event::Key(key) if key.kind != crossterm::event::KeyEventKind::Release => {
                let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                if ctrl {
                    match key.code {
                        KeyCode::Char('c' | 'C') => {
                            tui::set_ask_user_modal(None);
                            return Err(QuestionInterrupted.into());
                        }
                        KeyCode::Char('d' | 'D') => {
                            tui::set_ask_user_modal(None);
                            bail!("The user closed the question without answering it");
                        }
                        KeyCode::Char('u' | 'U') => typed.clear(),
                        _ => {}
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Esc => {
                        tui::set_ask_user_modal(None);
                        bail!("The user closed the question without answering it");
                    }
                    KeyCode::Up if custom_prompt.is_none() && !view.options.is_empty() => {
                        *selected_idx = selected_idx.saturating_sub(1);
                        modal.scroll = None;
                    }
                    KeyCode::Down if custom_prompt.is_none() && !view.options.is_empty() => {
                        *selected_idx = (*selected_idx + 1).min(view.options.len() - 1);
                        modal.scroll = None;
                    }
                    KeyCode::Enter => return Ok(std::mem::take(typed)),
                    KeyCode::Backspace => {
                        typed.pop();
                    }
                    KeyCode::Char(c) => typed.push(c),
                    _ => {}
                }
            }
            _ => {}
        }
    }
}

fn prompt_questions(
    questions: &[UserQuestion],
    input: &mut dyn Answers,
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
    input: &mut dyn Answers,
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
            "Choose one or more (e.g. 1,2), or 'o' for custom [1-{}]:",
            q.options.len()
        ),
        (true, false) => format!("Choose one or more (e.g. 1,2) [1-{}]:", q.options.len()),
        (false, true) => format!("Choose 1-{} or 'o' for custom answer:", q.options.len()),
        (false, false) => format!("Choose 1-{}:", q.options.len()),
    };

    for _attempt in 0..5 {
        let line = input.line(&hint, output)?;
        match parse_selection(line.trim(), q) {
            Ok(Selection::Chosen {
                selected,
                needs_other,
            }) => {
                let other = if needs_other {
                    let custom = input.line("Enter custom answer:", output)?;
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
        let mut input = Cooked(io::Cursor::new("2\n1,3,o\nRedis\n9\n1\n"));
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
        let mut input = Cooked(io::Cursor::new("Use in-memory HashMap\n"));
        let mut out = Vec::new();
        let answers = prompt_questions(&questions, &mut input, &mut out).unwrap();
        assert!(answers[0].selected.is_empty());
        assert_eq!(answers[0].other.as_deref(), Some("Use in-memory HashMap"));
    }

    #[test]
    fn eof_fails_cleanly_without_panicking() {
        let questions = vec![sample_question(false, true)];
        let mut input = Cooked(io::Cursor::new(""));
        let mut out = Vec::new();
        let err = prompt_questions(&questions, &mut input, &mut out).unwrap_err();
        assert!(err.to_string().contains("Input closed"), "{err:#}");
    }
}
