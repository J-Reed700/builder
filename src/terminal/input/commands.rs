//! Upgraded `/` command palette with `nucleo-matcher` optimal fuzzy matching,
//! frecency ranking, matched-character highlight indices, dynamic column
//! widths, 8–10 visible rows, and subcommand/argument completion.

use super::file_picker::FrecencyTable;
use super::fuzzy::fuzzy_match_indices;
use crate::presentation::command_table::COMMANDS;
use crate::terminal::ui::viewport::PopupRow;
use std::sync::{Mutex, OnceLock};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Maximum visible rows shown in the composer autocomplete popup.
pub const MAX_VISIBLE_ROWS: usize = 9;
/// Minimum and maximum column width for the left command/token column.
const MIN_COL_WIDTH: usize = 10;
const MAX_COL_WIDTH: usize = 36;

static COMMAND_FRECENCY: OnceLock<Mutex<FrecencyTable>> = OnceLock::new();

fn command_frecency() -> &'static Mutex<FrecencyTable> {
    COMMAND_FRECENCY.get_or_init(|| Mutex::new(FrecencyTable::default()))
}

/// Record a chosen `/` command so frequently/recently used commands float higher.
pub fn record_command_pick(command: &str) {
    let key = command.split_whitespace().next().unwrap_or(command).trim();
    if key.starts_with('/')
        && let Ok(mut table) = command_frecency().lock()
    {
        table.record(key);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Text inserted into the composer buffer when accepted.
    pub insert: String,
    /// Display label in the left column of the palette.
    pub label: String,
    /// Short description in the right column.
    pub description: &'static str,
    /// Matched grapheme indices within `label` (or empty if matched only in description).
    pub label_matches: Vec<usize>,
    /// Matched grapheme indices within `description` (when matched on summary).
    pub desc_matches: Vec<usize>,
}

/// Compute matching `/` command or subcommand completions for `input`.
pub fn command_suggestions(input: &str) -> Vec<Suggestion> {
    let input = input.trim_start_matches(' ');
    if !input.starts_with('/') || input.contains('\n') || input.len() > 128 {
        return Vec::new();
    }

    // Subcommand / argument completion once the user has typed a space after a command.
    if let Some((cmd, rest)) = input.split_once(' ') {
        return subcommand_suggestions(cmd, rest);
    }

    let query = &input[1..];
    if query.is_empty() {
        return COMMANDS
            .iter()
            .map(|command| Suggestion {
                insert: command.completion(),
                label: command.name.to_owned(),
                description: command.summary,
                label_matches: Vec::new(),
                desc_matches: Vec::new(),
            })
            .collect();
    }

    let frecency = command_frecency().lock().ok();
    let mut ranked: Vec<(i32, usize, Suggestion)> = COMMANDS
        .iter()
        .enumerate()
        .filter_map(|(idx, command)| {
            let name_match = fuzzy_match_indices(query, &command.name[1..]);
            let summary_match =
                fuzzy_match_indices(query, command.summary).map(|(s, idxs)| (s - 65, idxs));
            let (base_score, label_matches, desc_matches) = match (name_match, summary_match) {
                (Some((a, a_idx)), Some((b, b_idx))) => {
                    if a >= b {
                        (a, a_idx.into_iter().map(|i| i + 1).collect(), Vec::new())
                    } else {
                        (b, Vec::new(), b_idx)
                    }
                }
                (Some((a, a_idx)), None) => {
                    (a, a_idx.into_iter().map(|i| i + 1).collect(), Vec::new())
                }
                (None, Some((b, b_idx))) => (b, Vec::new(), b_idx),
                (None, None) => return None,
            };
            let bonus = frecency
                .as_ref()
                .map_or(0, |table| table.bonus(command.name) / 2);
            Some((
                base_score.saturating_add(bonus),
                idx,
                Suggestion {
                    insert: command.completion(),
                    label: command.name.to_owned(),
                    description: command.summary,
                    label_matches,
                    desc_matches,
                },
            ))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

/// Render up to `max_rows` (capped to [`MAX_VISIBLE_ROWS`]) formatted menu rows
/// with dynamic column widths aligned to the visible entries.
pub fn format_menu(suggestions: &[Suggestion], selected: usize, max_rows: usize) -> Vec<String> {
    format_popup_rows_limited(suggestions, selected, max_rows)
        .into_iter()
        .map(|row| row.text)
        .collect()
}

/// Format ranked command suggestions as [`PopupRow`]s for the autocomplete menu
/// and floating Command Palette, carrying grapheme-accurate match highlight indices.
pub fn format_popup_rows(options: &[Suggestion], selected: usize) -> Vec<PopupRow> {
    format_popup_rows_limited(options, selected, MAX_VISIBLE_ROWS)
}

fn format_popup_rows_limited(
    suggestions: &[Suggestion],
    selected: usize,
    max_rows: usize,
) -> Vec<PopupRow> {
    if suggestions.is_empty() || max_rows == 0 {
        return Vec::new();
    }
    let visible = max_rows.min(MAX_VISIBLE_ROWS).min(suggestions.len());
    let selected = selected % suggestions.len();
    let half = visible / 2;
    let start = selected
        .saturating_sub(half)
        .min(suggestions.len().saturating_sub(visible));
    let slice = &suggestions[start..start + visible];
    let col_width = slice
        .iter()
        .map(|s| s.label.width())
        .max()
        .unwrap_or(MIN_COL_WIDTH)
        .clamp(MIN_COL_WIDTH, MAX_COL_WIDTH);

    slice
        .iter()
        .enumerate()
        .map(|(offset, item)| {
            let is_selected = start + offset == selected;
            let marker = if is_selected { "›" } else { " " };
            let pad = col_width.saturating_sub(item.label.width()) + 2;
            let text = if item.description.is_empty() {
                format!("{marker} {}", item.label)
            } else {
                format!(
                    "{marker} {}{}{}",
                    item.label,
                    " ".repeat(pad),
                    item.description
                )
            };
            // Prefix is `"› "` or `"  "` (always 2 graphemes).
            let mut match_indices: Vec<usize> =
                item.label_matches.iter().map(|&idx| idx + 2).collect();
            if !item.desc_matches.is_empty() && !item.description.is_empty() {
                let desc_offset = 2 + item.label.graphemes(true).count() + pad;
                match_indices.extend(item.desc_matches.iter().map(|&idx| idx + desc_offset));
            }
            PopupRow {
                text,
                selected: is_selected,
                anchor_hint: None,
                match_indices,
            }
        })
        .collect()
}

fn subcommand_suggestions(cmd: &str, rest: &str) -> Vec<Suggestion> {
    let Some(command) = crate::presentation::command_table::find(cmd) else {
        return Vec::new();
    };
    let specs = command.subcommands();
    if specs.is_empty() {
        return Vec::new();
    }
    let query = rest.trim_start();
    let arg_offset = cmd.graphemes(true).count() + 1;
    let make = |spec: &crate::presentation::command_table::SubcommandOption,
                arg_matches: Vec<usize>| {
        let mut insert = format!("{cmd} {}", spec.arg);
        if spec.trailing_space {
            insert.push(' ');
        }
        Suggestion {
            insert,
            label: format!("{cmd} {}", spec.arg),
            description: spec.description,
            label_matches: arg_matches.into_iter().map(|i| i + arg_offset).collect(),
            desc_matches: Vec::new(),
        }
    };
    if query.is_empty() {
        return specs.iter().map(|spec| make(spec, Vec::new())).collect();
    }
    let mut ranked: Vec<(i32, usize, Suggestion)> = specs
        .iter()
        .enumerate()
        .filter_map(|(idx, spec)| {
            let (score, idxs) = fuzzy_match_indices(query, spec.arg)?;
            Some((score, idx, make(spec, idxs)))
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    ranked.into_iter().map(|(_, _, item)| item).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_slash_lists_in_canonical_order_with_up_to_nine_rows() {
        let items = command_suggestions("/");
        assert!(items.len() >= MAX_VISIBLE_ROWS);
        assert_eq!(items[0].label, "/help");
        assert_eq!(items[1].label, "/status");
        assert_eq!(items[2].label, "/cost");

        let menu = format_menu(&items, 0, MAX_VISIBLE_ROWS);
        assert_eq!(menu.len(), MAX_VISIBLE_ROWS);
        assert!(menu[0].starts_with("› /help"));
        assert!(menu.iter().any(|l| l.contains("/cost")));
    }

    #[test]
    fn fuzzy_and_case_insensitive_command_matching_works_with_highlight_indices() {
        let upper = command_suggestions("/STA");
        assert_eq!(upper[0].label, "/status");

        let fuzzy = command_suggestions("/rvw");
        assert_eq!(fuzzy[0].label, "/review");
        let rows = format_popup_rows(&fuzzy, 0);
        assert!(!rows[0].match_indices.is_empty(), "{:?}", rows[0]);
        let graphemes: Vec<&str> = rows[0].text.graphemes(true).collect();
        let matched: String = rows[0]
            .match_indices
            .iter()
            .map(|&i| graphemes[i])
            .collect();
        assert_eq!(matched, "rvw");

        let routing = command_suggestions("/rtg");
        assert_eq!(routing[0].label, "/routing");

        let leading_space = command_suggestions(" /rou");
        assert_eq!(leading_space[0].label, "/routing");
    }

    #[test]
    fn subcommand_completion_covers_plan_approval_effort_model_and_routing() {
        let plan = command_suggestions("/plan ex");
        assert!(plan.iter().any(|s| s.insert == "/plan execute"));
        assert!(plan.iter().any(|s| s.insert == "/plan execute --auto"));

        let approval = command_suggestions("/approval ro");
        assert_eq!(approval[0].insert, "/approval read-only");

        let effort = command_suggestions("/effort xh");
        assert_eq!(effort[0].insert, "/effort xhigh");

        let model = command_suggestions("/model res");
        assert_eq!(model[0].insert, "/model reset");

        let routing = command_suggestions("/routing imp");
        assert_eq!(routing[0].insert, "/routing implementer ");
    }

    #[test]
    fn dynamic_column_width_aligns_long_labels_cleanly() {
        let items = command_suggestions("/plan ");
        let menu = format_menu(&items, 0, MAX_VISIBLE_ROWS);
        // Every row's description should start at the same column (past longest label).
        let longest = items.iter().map(|s| s.label.width()).max().unwrap();
        let expected_desc_start = 2 + longest.clamp(MIN_COL_WIDTH, MAX_COL_WIDTH) + 2;
        for (row, item) in menu.iter().zip(items.iter()) {
            let desc_at = row.find(item.description).unwrap();
            let prefix_width = row[..desc_at].width();
            assert_eq!(prefix_width, expected_desc_start, "row={row:?}");
        }
    }
}
