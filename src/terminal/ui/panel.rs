//! Aligned, sectioned panels for read-only reports such as `/help` and `/status`.
//! Layout is width-aware and stays readable without color, so `NO_COLOR` and
//! piped output keep the same columns.
use super::{safe, theme};
use crate::terminal::input::layout::{ellipsize, wrap};
use unicode_width::UnicodeWidthStr;

pub enum Row {
    Section(&'static str),
    Field {
        label: String,
        value: String,
    },
    /// A field combining sanitized plain prefix/suffix text with a theme-colored
    /// proportion meter. The meter is painted after sanitization so untrusted
    /// values can never inject terminal escapes while the bar keeps its color.
    MeterField {
        label: String,
        prefix: String,
        percent: usize,
        level: Option<builder_core::domain::context::ContextLevel>,
        cells: usize,
        suffix: String,
    },
    Note(String),
}

pub fn section(title: &'static str) -> Row {
    Row::Section(title)
}
pub fn field(label: impl Into<String>, value: impl Into<String>) -> Row {
    Row::Field {
        label: label.into(),
        value: value.into(),
    }
}
pub fn meter_field(
    label: impl Into<String>,
    prefix: impl Into<String>,
    percent: usize,
    cells: usize,
    suffix: impl Into<String>,
) -> Row {
    Row::MeterField {
        label: label.into(),
        prefix: prefix.into(),
        percent,
        level: None,
        cells,
        suffix: suffix.into(),
    }
}
pub fn meter_field_with_level(
    label: impl Into<String>,
    prefix: impl Into<String>,
    percent: usize,
    level: builder_core::domain::context::ContextLevel,
    cells: usize,
    suffix: impl Into<String>,
) -> Row {
    Row::MeterField {
        label: label.into(),
        prefix: prefix.into(),
        percent,
        level: Some(level),
        cells,
        suffix: suffix.into(),
    }
}
pub fn note(text: impl Into<String>) -> Row {
    Row::Note(text.into())
}

const MARGIN: &str = "  ";
const INDENT: &str = "    ";
/// Columns between the label and value columns.
const GAP: usize = 2;

/// Panels share the banner's width budget so a session reads as one surface.
pub fn width() -> usize {
    (console::Term::stdout().size().1 as usize).clamp(32, 96)
}

/// Group a count into thousands so long token and file totals stay readable.
pub fn count(value: usize) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A proportion bar for a bounded resource, colored by how close it is to full.
pub fn meter(percent: usize, cells: usize) -> String {
    meter_with_theme(percent, cells, theme::current(), console::colors_enabled())
}

/// Proportion bar rendered with an explicit theme and color toggle.
pub fn meter_with_theme(
    percent: usize,
    cells: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    meter_with_level_and_theme(percent, None, cells, active_theme, styled)
}

/// Proportion bar rendered with a canonical [`ContextLevel`] (when present),
/// falling back to generic percentage bands only when `level` is `None`.
pub fn meter_with_level_and_theme(
    percent: usize,
    level: Option<builder_core::domain::context::ContextLevel>,
    cells: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    use builder_core::domain::context::ContextLevel;
    let filled = (percent.min(100) * cells).div_ceil(100).min(cells);
    let bar = "━".repeat(filled);
    let rest = "─".repeat(cells - filled);
    let painted_bar = match level {
        Some(ContextLevel::Ok) => active_theme.success_styled(&bar, styled),
        Some(ContextLevel::Warn) => active_theme.warning_styled(&bar, styled),
        Some(ContextLevel::Critical) => active_theme.danger_styled(&bar, styled),
        None => match percent {
            0..=59 => active_theme.success_styled(&bar, styled),
            60..=84 => active_theme.warning_styled(&bar, styled),
            _ => active_theme.danger_styled(&bar, styled),
        },
    };
    format!("{painted_bar}{}", active_theme.border_styled(&rest, styled))
}

/// Render a titled panel. The label column is sized from the longest label so
/// values line up, and long values wrap underneath their own column.
pub fn render(title: &str, subtitle: &str, rows: &[Row], width: usize) -> String {
    render_with_theme(
        title,
        subtitle,
        rows,
        width,
        theme::current(),
        console::colors_enabled(),
    )
}

/// Render a titled panel using an explicit theme and color toggle.
pub fn render_with_theme(
    title: &str,
    subtitle: &str,
    rows: &[Row],
    width: usize,
    active_theme: theme::Theme,
    styled: bool,
) -> String {
    let inner = width.saturating_sub(MARGIN.len() * 2).max(16);
    let labels = rows
        .iter()
        .filter_map(|row| match row {
            Row::Field { label, .. } | Row::MeterField { label, .. } => Some(safe(label).width()),
            _ => None,
        })
        .max()
        .unwrap_or(0);
    let column = labels.min(inner / 2).max(1);
    let value_width = inner
        .saturating_sub(INDENT.len() - MARGIN.len() + column + GAP)
        .max(8);

    let mut out = String::new();
    let heading = safe(title);
    let trailing = safe(subtitle);
    let spacing = inner
        .saturating_sub(heading.width() + trailing.width())
        .max(1);
    out.push_str(MARGIN);
    out.push_str(&active_theme.accent_styled(&heading, styled));
    if !trailing.is_empty() {
        out.push_str(&" ".repeat(spacing));
        out.push_str(&active_theme.muted_styled(&trailing, styled));
    }
    out.push('\n');
    out.push_str(MARGIN);
    out.push_str(&active_theme.border_styled(&"─".repeat(inner), styled));
    out.push('\n');

    for row in rows {
        match row {
            Row::Section(title) => {
                out.push('\n');
                out.push_str(MARGIN);
                out.push_str(&active_theme.title_styled(&safe(title), styled));
                out.push('\n');
            }
            Row::Field { label, value } => {
                let label = ellipsize(&safe(label), column);
                let lines = wrap(&safe(value), value_width);
                for (index, line) in lines.iter().enumerate() {
                    let label = if index == 0 { label.as_str() } else { "" };
                    out.push_str(INDENT);
                    out.push_str(&active_theme.muted_styled(label, styled));
                    out.push_str(&" ".repeat(column - label.width() + GAP));
                    out.push_str(line);
                    out.push('\n');
                }
            }
            Row::MeterField {
                label,
                prefix,
                percent,
                level,
                cells,
                suffix,
            } => {
                let label = ellipsize(&safe(label), column);
                let prefix = safe(prefix);
                let suffix = safe(suffix);
                let bar =
                    meter_with_level_and_theme(*percent, *level, *cells, active_theme, styled);
                let meter_part = if suffix.is_empty() {
                    bar
                } else {
                    format!("{bar}  {suffix}")
                };
                let meter_width = cells
                    + if suffix.is_empty() {
                        0
                    } else {
                        2 + suffix.width()
                    };
                let combined_width = if prefix.is_empty() {
                    meter_width
                } else {
                    prefix.width() + 2 + meter_width
                };

                if combined_width <= value_width || prefix.is_empty() {
                    out.push_str(INDENT);
                    out.push_str(&active_theme.muted_styled(&label, styled));
                    out.push_str(&" ".repeat(column - label.width() + GAP));
                    if !prefix.is_empty() {
                        out.push_str(&prefix);
                        out.push_str("  ");
                    }
                    out.push_str(&meter_part);
                    out.push('\n');
                } else {
                    let prefix_lines = wrap(&prefix, value_width);
                    for (index, line) in prefix_lines.iter().enumerate() {
                        let row_label = if index == 0 { label.as_str() } else { "" };
                        out.push_str(INDENT);
                        out.push_str(&active_theme.muted_styled(row_label, styled));
                        out.push_str(&" ".repeat(column - row_label.width() + GAP));
                        out.push_str(line);
                        out.push('\n');
                    }
                    out.push_str(INDENT);
                    out.push_str(&" ".repeat(column + GAP));
                    out.push_str(&meter_part);
                    out.push('\n');
                }
            }
            Row::Note(text) => {
                for line in wrap(&safe(text), inner.saturating_sub(INDENT.len())) {
                    out.push_str(INDENT);
                    out.push_str(&active_theme.muted_styled(&line, styled));
                    out.push('\n');
                }
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(text: &str) -> Vec<String> {
        console::strip_ansi_codes(text)
            .lines()
            .map(|line| line.trim_end().to_owned())
            .collect()
    }

    #[test]
    fn fields_share_one_value_column_under_a_titled_rule() {
        let rows = [
            section("Conversation"),
            field("Messages", "128"),
            field("Estimated context", "42000 / 200000"),
        ];
        let lines = plain(&render("Session", "a1b2c3d4", &rows, 48));
        assert_eq!(lines[0], "  Session                             a1b2c3d4");
        assert_eq!(lines[1], format!("  {}", "─".repeat(44)));
        assert_eq!(lines[3], "  Conversation");
        assert_eq!(lines[4], "    Messages           128");
        assert_eq!(lines[5], "    Estimated context  42000 / 200000");
    }

    #[test]
    fn long_values_wrap_under_their_column_and_control_bytes_are_removed() {
        let rows = [field(
            "Code index",
            "generation 4 \x1b[31mwith many files and chunks recorded here",
        )];
        let lines = plain(&render("Status", "", &rows, 40));
        assert!(lines.iter().all(|line| !line.contains("[31m")), "{lines:?}");
        assert!(
            lines[2].starts_with("    Code index  generation"),
            "{lines:?}"
        );
        assert_eq!(lines[3], "                files and chunks", "{lines:?}");
    }

    #[test]
    fn meter_field_preserves_theme_colors_while_sanitizing_untrusted_text() {
        let rows = [meter_field(
            "History\x1b[31m",
            "42,000 of 200,000 tokens\x1b]0;evil\x07",
            72,
            12,
            "72%\x1b[2J",
        )];
        let dark = theme::Theme::dark_truecolor();
        let styled = render_with_theme("Status", "", &rows, 80, dark, true);
        let row = styled.lines().nth(2).expect("meter row");
        // The meter bar retains its warning color escape sequence.
        assert!(
            row.contains(&dark.fg_code(dark.palette.warning)),
            "meter lost its color: {row:?}"
        );
        // Untrusted escapes injected into label/prefix/suffix were stripped.
        assert!(!row.contains("[31m"), "{row:?}");
        assert!(!row.contains("[2J"), "{row:?}");
        assert!(!row.contains('\x07'), "{row:?}");
        let stripped = console::strip_ansi_codes(row);
        assert_eq!(
            stripped,
            format!(
                "    History  42,000 of 200,000 tokens  {}{}  72%",
                "━".repeat(9),
                "─".repeat(3)
            )
        );
    }

    #[test]
    fn meter_field_wraps_cleanly_on_narrow_widths() {
        let rows = [meter_field(
            "History",
            "42,000 of 200,000 tokens",
            45,
            12,
            "45%",
        )];
        let lines = plain(&render("Status", "", &rows, 44));
        assert_eq!(lines[2], "    History  42,000 of 200,000 tokens");
        assert_eq!(
            lines[3],
            format!("             {}{}  45%", "━".repeat(6), "─".repeat(6))
        );
    }

    #[test]
    fn meter_field_with_level_follows_canonical_context_level_bands() {
        use builder_core::domain::context::ContextLevel;

        let dark = theme::Theme::dark_truecolor();
        // Low percentage (55%) at Critical (e.g., compact_at_percent = 50) uses danger color.
        let crit_rows = [meter_field_with_level(
            "Budget",
            "55k / 100k",
            55,
            ContextLevel::Critical,
            10,
            "55%",
        )];
        let crit_row = render_with_theme("Status", "", &crit_rows, 80, dark, true)
            .lines()
            .nth(2)
            .expect("meter row")
            .to_owned();
        assert!(
            crit_row.contains(&dark.fg_code(dark.palette.danger)),
            "expected danger color for ContextLevel::Critical: {crit_row:?}"
        );

        // Higher percentage (72%) at Ok (e.g., compact_at_percent = 95) uses success color.
        let ok_rows = [meter_field_with_level(
            "Budget",
            "72k / 100k",
            72,
            ContextLevel::Ok,
            10,
            "72%",
        )];
        let ok_row = render_with_theme("Status", "", &ok_rows, 80, dark, true)
            .lines()
            .nth(2)
            .expect("meter row")
            .to_owned();
        assert!(
            ok_row.contains(&dark.fg_code(dark.palette.success)),
            "expected success color for ContextLevel::Ok: {ok_row:?}"
        );
    }

    #[test]
    fn counts_are_grouped_into_thousands() {
        assert_eq!(count(0), "0");
        assert_eq!(count(999), "999");
        assert_eq!(count(1000), "1,000");
        assert_eq!(count(200_000), "200,000");
        assert_eq!(count(1_234_567), "1,234,567");
    }

    #[test]
    fn meter_fills_proportionally_and_never_overflows() {
        assert_eq!(
            console::strip_ansi_codes(&meter(0, 10)).to_string(),
            "─".repeat(10)
        );
        assert_eq!(
            console::strip_ansi_codes(&meter(100, 10)).to_string(),
            "━".repeat(10)
        );
        assert_eq!(
            console::strip_ansi_codes(&meter(240, 4)).to_string(),
            "━".repeat(4)
        );
        assert_eq!(
            console::strip_ansi_codes(&meter(45, 10)).to_string(),
            format!("{}{}", "━".repeat(5), "─".repeat(5))
        );
    }
}
