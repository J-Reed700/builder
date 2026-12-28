//! Hidden terminal secret input with RAII raw-mode cleanup.
use anyhow::Result;

/// RAII guard that restores terminal raw mode on every exit path, including
/// `Ctrl+C`, I/O errors, or panics, so local echo is never leaked off.
struct RawModeGuard;

impl RawModeGuard {
    fn enter() -> Result<Self> {
        crossterm::terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

/// Apply one terminal event while reading a hidden secret line.
pub(super) fn apply_secret_event(
    line: &mut String,
    event: crossterm::event::Event,
) -> Result<std::ops::ControlFlow<()>> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
    use std::ops::ControlFlow;

    match event {
        Event::Key(key) if key.kind != KeyEventKind::Release => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
            let alt = key.modifiers.contains(KeyModifiers::ALT);
            match key.code {
                KeyCode::Enter => return Ok(ControlFlow::Break(())),
                KeyCode::Char('c' | 'C') if ctrl && !alt => anyhow::bail!("Cancelled"),
                KeyCode::Char('d' | 'D') if ctrl && !alt => return Ok(ControlFlow::Break(())),
                KeyCode::Char('u' | 'U') if ctrl && !alt => line.clear(),
                KeyCode::Backspace => {
                    line.pop();
                }
                KeyCode::Char(c) if !ctrl || alt => {
                    line.push(c);
                }
                _ => {}
            }
        }
        Event::Paste(text) => {
            line.push_str(text.trim_end_matches(['\r', '\n']));
        }
        _ => {}
    }
    Ok(ControlFlow::Continue(()))
}

/// Reads one line from stdin without echo when it is a terminal (on all
/// platforms, using raw key reading with an RAII restore guard); piped input
/// (`pbpaste | builder config token`) is read as-is.
pub(super) fn read_secret(prompt: &str) -> Result<String> {
    use std::io::{BufRead, IsTerminal, Write};
    let stdin = std::io::stdin();
    let mut line = String::new();
    if stdin.is_terminal() {
        eprint!("{prompt}");
        std::io::stderr().flush()?;
        let result = (|| -> Result<()> {
            let _guard = RawModeGuard::enter()?;
            loop {
                let event = crossterm::event::read()?;
                if apply_secret_event(&mut line, event)?.is_break() {
                    return Ok(());
                }
            }
        })();
        eprintln!();
        result?;
    } else {
        stdin.lock().read_line(&mut line)?;
    }
    Ok(line.trim().to_owned())
}
