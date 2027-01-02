//! Text the runtime itself puts in conversation messages, defined once so the
//! code that writes it and the code that must recognise it cannot drift apart.

/// Start of every runtime-authored message that is not something the user
/// asked for: the per-round context packet, continuation nudges and notes.
pub const RUNTIME_PREFIX: &str = "[Buildog runtime";

/// Start of the notes an automated workflow (`/plan execute --auto`) writes:
/// the handoff that opens each stage, and the reminder to hand off.
pub const WORKFLOW_PREFIX: &str = "[Automated workflow";

/// Start of the note that opens a stage of an automated workflow.
pub const WORKFLOW_HANDOFF_PREFIX: &str = "[Automated workflow handoff";

/// Every prefix a saved runtime note may start with: [`RUNTIME_PREFIX`], the
/// one written before Builder was renamed, which migrated chats still hold,
/// and an automated workflow's.
/// Code that recognises a note uses this or [`is_runtime_note`].
pub const RUNTIME_PREFIXES: [&str; 3] = [RUNTIME_PREFIX, "[Builder runtime", WORKFLOW_PREFIX];

/// Whether the runtime, not the user, wrote this user-role message.
pub fn is_runtime_note(content: &str) -> bool {
    RUNTIME_PREFIXES
        .iter()
        .any(|prefix| content.starts_with(prefix))
}

/// Header of the user-role message that carries the source-backed memory
/// snapshot, followed by its JSON.
pub const MEMORY_SNAPSHOT_HEADER: &str = "[Source-backed user memory v1]\n";

/// Header of the user-role message `/attach` stores around a file's contents.
pub const ATTACHMENT_HEADER: &str = "Attached file: ";

/// Header of the user-role message a scheduled run starts from: the saved
/// instruction, run unattended rather than typed by a person.
pub const SCHEDULED_PROMPT_HEADER: &str = "Scheduled task instruction:\n";

/// Whether a user-role message is a runtime-injected marker that does NOT
/// begin a new user task turn (unlike `SCHEDULED_PROMPT_HEADER`, which starts
/// a real scheduled task turn).
pub fn is_non_turn_user_marker(content: &str) -> bool {
    is_runtime_note(content)
        || [MEMORY_SNAPSHOT_HEADER, ATTACHMENT_HEADER]
            .iter()
            .any(|marker| content.starts_with(marker))
}

/// Whether a user-role message is one the runtime stored on the user's behalf.
/// Its text is not something the user typed, so it never counts as the user
/// stating a preference or correcting the agent.
pub fn is_runtime_synthesized(content: &str) -> bool {
    is_non_turn_user_marker(content) || content.starts_with(SCHEDULED_PROMPT_HEADER)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_marker_is_recognised_and_typed_text_is_not() {
        for marker in [
            RUNTIME_PREFIXES[0],
            RUNTIME_PREFIXES[1],
            RUNTIME_PREFIXES[2],
            MEMORY_SNAPSHOT_HEADER,
            ATTACHMENT_HEADER,
            SCHEDULED_PROMPT_HEADER,
        ] {
            assert!(is_runtime_synthesized(&format!("{marker}rest")), "{marker}");
        }
        assert!(!is_runtime_synthesized("Always run cargo fmt."));
    }
}
