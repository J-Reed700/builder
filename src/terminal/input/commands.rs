//! Upgraded `/` command palette with fuzzy matching, dynamic column widths,
//! 8–10 visible rows, and subcommand/argument completion for key commands.
use super::fuzzy::fuzzy_score;
use crate::presentation::command_table::COMMANDS;
use crate::terminal::ui::viewport::PopupRow;
use unicode_width::UnicodeWidthStr;

/// Maximum visible rows shown in the composer autocomplete popup.
pub const MAX_VISIBLE_ROWS: usize = 9;
/// Minimum and maximum column width for the left command/token column.
const MIN_COL_WIDTH: usize = 10;
const MAX_COL_WIDTH: usize = 36;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Suggestion {
    /// Text inserted into the composer buffer when accepted.
    pub insert: String,
    /// Display label in the left column of the palette.
    pub label: String,
    /// Short description in the right column.
    pub description: &'static str,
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
            })
            .collect();
    }

    let mut ranked: Vec<(i32, usize, Suggestion)> = COMMANDS
        .iter()
        .enumerate()
        .filter_map(|(idx, command)| {
            let name_score = fuzzy_score(query, &command.name[1..]);
            let summary_score = fuzzy_score(query, command.summary).map(|s| s - 35);
            let score = match (name_score, summary_score) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            }?;
            Some((
                score,
                idx,
                Suggestion {
                    insert: command.completion(),
                    label: command.name.to_owned(),
                    description: command.summary,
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
            let marker = if start + offset == selected {
                "›"
            } else {
                " "
            };
            let pad = col_width.saturating_sub(item.label.width()) + 2;
            if item.description.is_empty() {
                format!("{marker} {}", item.label)
            } else {
                format!(
                    "{marker} {}{}{}",
                    item.label,
                    " ".repeat(pad),
                    item.description
                )
            }
        })
        .collect()
}

/// Format ranked command suggestions as [`PopupRow`]s for the autocomplete menu
/// and floating Command Palette.
pub fn format_popup_rows(options: &[Suggestion], selected: usize) -> Vec<PopupRow> {
    format_menu(options, selected, MAX_VISIBLE_ROWS)
        .into_iter()
        .map(|text| PopupRow {
            selected: text.starts_with('›'),
            text,
            anchor_hint: None,
            match_indices: Vec::new(),
        })
        .collect()
}

/// Compute formatted slash-command popup rows directly from a raw input string.
pub fn command_popup_rows(input: &str, selected: usize) -> Vec<PopupRow> {
    let options = command_suggestions(input);
    format_popup_rows(&options, selected)
}

struct SubcommandSpec {
    /// Text appended after `<cmd> `.
    arg: &'static str,
    /// Whether completing this subcommand should add a trailing space because
    /// another argument follows.
    trailing_space: bool,
    description: &'static str,
}

const fn sub(arg: &'static str, trailing_space: bool, description: &'static str) -> SubcommandSpec {
    SubcommandSpec {
        arg,
        trailing_space,
        description,
    }
}

const PLAN_SUBS: &[SubcommandSpec] = &[
    sub(
        "on",
        false,
        "Enter read-only plan mode (uses routing.planner)",
    ),
    sub("off", false, "Leave plan mode and allow edits"),
    sub("execute", false, "Leave plan mode and start implementing"),
    sub(
        "execute --auto",
        false,
        "Run automated implement/review cycles",
    ),
    sub(
        "execute --auto --max-cycles",
        true,
        "Automated cycles with custom max review cycles (1–10)",
    ),
    sub("status", false, "Show whether plan mode is on"),
];

const APPROVAL_SUBS: &[SubcommandSpec] = &[
    sub("ask", false, "Ask before edits and commands"),
    sub("read-only", false, "Read-only tools only"),
    sub("trust", false, "Auto-approve edits and commands"),
];

const EFFORT_SUBS: &[SubcommandSpec] = &[
    sub("none", false, "Disable reasoning"),
    sub("minimal", false, "Minimal reasoning"),
    sub("low", false, "Low reasoning"),
    sub("medium", false, "Medium reasoning"),
    sub("high", false, "High reasoning"),
    sub("xhigh", false, "Extra-high reasoning"),
    sub("max", false, "Maximum reasoning"),
    sub("unset", false, "Use the model's default"),
    sub("auto", false, "Alias for unset"),
];

const MODEL_SUBS: &[SubcommandSpec] = &[
    sub("reset", false, "Revert session model to config.toml"),
    sub("save", false, "Save the active model to config.toml"),
    sub("--no-switch", true, "Select without pre-warming on server"),
    sub("--lazy", true, "Alias for --no-switch"),
    sub("--save", true, "Save the chosen model to config.toml"),
];

const ROUTING_SUBS: &[SubcommandSpec] = &[
    sub("planner", true, "Model or profile/model for plan mode"),
    sub(
        "implementer",
        true,
        "Model or profile/model for implementation",
    ),
    sub("reviewer", true, "Model or profile/model for reviews"),
    sub(
        "small",
        true,
        "Model or profile/model for compaction/memory",
    ),
    sub("panel", false, "Pick ordered models for sequential /review"),
    sub(
        "tune",
        false,
        "Tune per-model reasoning and sampling settings",
    ),
    sub("stall on", false, "Escalate to reviewer on repeated stalls"),
    sub("stall off", false, "Disable automatic stall escalation"),
    sub("cycles", true, "Max review cycles for /plan execute --auto"),
    sub("reset", false, "Revert session routing to config.toml"),
    sub("save", false, "Save session routing to config.toml"),
];

fn subcommand_suggestions(cmd: &str, rest: &str) -> Vec<Suggestion> {
    let specs = match cmd {
        "/plan" => PLAN_SUBS,
        "/approval" => APPROVAL_SUBS,
        "/effort" => EFFORT_SUBS,
        "/model" => MODEL_SUBS,
        "/routing" => ROUTING_SUBS,
        _ => return Vec::new(),
    };
    let query = rest.trim_start();
    let make = |spec: &SubcommandSpec| {
        let mut insert = format!("{cmd} {}", spec.arg);
        if spec.trailing_space {
            insert.push(' ');
        }
        Suggestion {
            insert,
            label: format!("{cmd} {}", spec.arg),
            description: spec.description,
        }
    };
    if query.is_empty() {
        return specs.iter().map(make).collect();
    }
    let mut ranked: Vec<(i32, usize, Suggestion)> = specs
        .iter()
        .enumerate()
        .filter_map(|(idx, spec)| {
            let score = fuzzy_score(query, spec.arg)?;
            Some((score, idx, make(spec)))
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
    fn fuzzy_and_case_insensitive_command_matching_works() {
        let upper = command_suggestions("/STA");
        assert_eq!(upper[0].label, "/status");

        let fuzzy = command_suggestions("/rvw");
        assert_eq!(fuzzy[0].label, "/review");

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
