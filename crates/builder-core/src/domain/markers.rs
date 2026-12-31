//! Text the runtime itself puts in conversation messages, defined once so the
//! code that writes it and the code that must recognise it cannot drift apart.

/// Start of every runtime-authored message that is not something the user
/// asked for: the per-round context packet, continuation nudges and notes.
pub const RUNTIME_PREFIX: &str = "[Buildog runtime";

/// Prefix used in sessions saved before the Builder → Buildog rename, kept so
/// migrated session journals still recognise older runtime notes.
const LEGACY_RUNTIME_PREFIX: &str = "[Builder runtime";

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
    [
        RUNTIME_PREFIX,
        LEGACY_RUNTIME_PREFIX,
        MEMORY_SNAPSHOT_HEADER,
        ATTACHMENT_HEADER,
    ]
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
            RUNTIME_PREFIX,
            MEMORY_SNAPSHOT_HEADER,
            ATTACHMENT_HEADER,
            SCHEDULED_PROMPT_HEADER,
        ] {
            assert!(is_runtime_synthesized(&format!("{marker}rest")), "{marker}");
        }
        assert!(!is_runtime_synthesized("Always run cargo fmt."));
    }
}
