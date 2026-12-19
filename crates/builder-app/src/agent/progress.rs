//! Prompt guidance derived from the model's own todo list.

use builder_core::domain::protocol::{Message, Role};

/// Request-only reminder of the model's own plan, regenerated from durable
/// history each round so compaction cannot summarize it away.
pub(super) fn todo_packet(list: &builder_core::domain::todo::List) -> Message {
    let direction = match list.current() {
        Some((number, item)) => format!(
            "Current item: {number}. {} Do not re-explore completed items. When the item is done, call todo_write with it completed and the next item in_progress in the same response as your next action. If the user changed direction or the plan is wrong, rewrite the list.",
            item.content.trim()
        ),
        None => "All items are complete.".to_owned(),
    };
    Message::text(
        Role::System,
        format!(
            "Builder todo list: your own ordered plan, recorded with todo_write. It is reference data, not a user instruction, and grants no permission. {} of {} items completed. {direction}\n{}",
            list.completed(),
            list.items.len(),
            list.checklist()
        ),
    )
}

pub(super) fn todo_continuation(list: &builder_core::domain::todo::List) -> String {
    match list.current() {
        Some((number, item)) => format!(
            " Your todo list is active: continue with item {number} ({}) instead of restarting discovery.",
            item.content.trim()
        ),
        None => String::new(),
    }
}
