//! What the profile asks of a request that will not reach the model, said once.
//!
//! `builder_provider::request_notes` computes the lines (sampling fields an
//! API rejects, a reasoning effort or budget a model ignores) from the same predicates
//! the encoders use. This module is where a session that starts, or switches
//! to, a profile shows them: through the notice every other warning uses, once
//! per (server, model, line), whoever asks and however often.
use super::{Agent, AgentEvent};
use builder_config::Profile;
use std::collections::HashSet;
use std::sync::Mutex;

/// The notes for `profile`, for a request window of `window` tokens (the
/// output allowance a request may carry follows from it).
pub fn notes_for(profile: &Profile, window: usize) -> Vec<String> {
    builder_provider::request_notes(
        profile.api,
        &profile.model,
        profile.reasoning_effort,
        profile.reasoning_budget_tokens,
        super::allowance::fit_output(window, profile.max_output_tokens),
        &profile.completion,
        &profile.extra_body,
    )
}

/// Emit the notes `profile` has not yet shown for its server and model.
pub(crate) fn announce(
    shown: &Shown,
    profile: &Profile,
    window: usize,
    emit: &mut dyn FnMut(AgentEvent),
) {
    let key = (profile.endpoint_key(), profile.model.clone());
    for note in notes_for(profile, window) {
        if shown.first_time(&key, &note) {
            // The model id comes from a server's list: no control bytes.
            let model: String = key.1.chars().filter(|c| !c.is_control()).collect();
            emit(AgentEvent::MemoryNotice(format!("{model}: {note}")));
        }
    }
}

impl<P> Agent<P> {
    pub fn request_notes(&self, window: usize) -> Vec<String> {
        notes_for(&self.profile, window)
    }
}

/// The (server, model, line) triples one agent has shown.
#[derive(Debug, Default)]
pub struct Shown(Mutex<HashSet<(String, String, String)>>);

impl Shown {
    /// Whether `note` is new for `key`; remembers it.
    pub(super) fn first_time(&self, key: &(String, String), note: &str) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).insert((
            key.0.clone(),
            key.1.clone(),
            note.to_owned(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::{Api, Profile, ReasoningEffort};

    fn profile_on(model: &str, base_url: &str) -> Profile {
        Profile {
            api: Api::OpenAi,
            base_url: base_url.into(),
            model: model.into(),
            reasoning_effort: Some(ReasoningEffort::High),
            completion: builder_config::CompletionOptions {
                temperature: Some(0.3),
                ..Default::default()
            },
            ..Profile::default()
        }
    }

    fn announced_by(shown: &Shown, profile: &Profile) -> Vec<String> {
        let mut seen = Vec::new();
        announce(shown, profile, 32_768, &mut |event| {
            if let AgentEvent::MemoryNotice(text) = event {
                seen.push(text);
            }
        });
        seen
    }

    /// Once per (server, model, line): again for another model or server, not
    /// for the same one however often it is asked, and never with the model id's
    /// control bytes.
    #[test]
    fn a_note_is_shown_once_per_server_and_model() {
        let shown = Shown::default();
        let a = profile_on("o3", "https://notes-a.example/v1");
        let first = announced_by(&shown, &a);
        assert_eq!(first.len(), 1, "{first:?}");
        assert!(
            first[0].starts_with("o3: temperature not sent"),
            "{first:?}"
        );
        assert!(
            announced_by(&shown, &a).is_empty(),
            "the same server and model, again"
        );
        let other_model = announced_by(&shown, &profile_on("gpt-5", "https://notes-a.example/v1"));
        assert_eq!(other_model.len(), 1, "another model has its own note");
        assert!(other_model[0].starts_with("gpt-5: "));
        assert_eq!(
            announced_by(&shown, &profile_on("o3", "https://notes-b.example/v1")).len(),
            1,
            "another server has its own note"
        );
        let hostile = announced_by(
            &shown,
            &profile_on("o3\u{1b}[2J", "https://notes-c.example/v1"),
        );
        assert!(hostile.is_empty() || !hostile[0].contains('\u{1b}'));
    }

    /// One process hosts many agents (the remote host, subagents, the
    /// scheduler): a note one has shown is still shown by the next.
    #[test]
    fn two_agents_in_one_process_each_show_the_note() {
        let profile = profile_on("o3", "https://notes-two-agents.example/v1");
        let (first, second) = (Shown::default(), Shown::default());
        assert_eq!(announced_by(&first, &profile).len(), 1);
        assert_eq!(announced_by(&second, &profile).len(), 1);
        assert!(announced_by(&first, &profile).is_empty());
    }

    #[test]
    fn a_profile_with_nothing_unsent_says_nothing() {
        let profile = Profile {
            model: "qwen3-32b".into(),
            ..Profile::default()
        };
        assert!(notes_for(&profile, 32_768).is_empty());
    }
}
