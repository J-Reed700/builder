//! Recording every model call's token usage in the session's ledger.
//!
//! A call is recorded from the `Event::Usage` the provider reported for each
//! of its responses, under the model that answered, so a response that was
//! then rejected or cut off still counts: the provider processed it. One
//! [`Tally`] collects a call's reports; [`record_usage`] writes them down.
//! Every model call goes through these two: a run's rounds, a subagent's
//! rounds and report, compaction, user-memory handoffs, memory extraction and
//! research analysis.
use crate::agent::{Agent, AgentEvent};
use anyhow::Result;
use builder_config::Profile;
use builder_core::domain::protocol::{Message, Usage};
use builder_core::domain::usage::UsageRepository;
use builder_provider::{Event, Provider};
use serde_json::Value;
use std::cell::RefCell;

impl<P: Provider> Agent<P> {
    /// The report of a call this agent made beside the conversation, for
    /// whoever counts what a run spends.
    pub(super) fn auxiliary_usage(&self, usage: Usage) -> AgentEvent {
        AgentEvent::AuxiliaryUsage {
            model: self.profile.model.clone(),
            local: self.profile.is_local(),
            usage,
        }
    }
}

/// The usage reports of one model call, to record once the call is over.
#[derive(Default)]
pub struct Tally(Vec<Usage>);

impl Tally {
    /// Whether any non-empty usage reports were recorded.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Note `event` if it is a usage report.
    pub fn observe(&mut self, event: &Event) {
        if let Event::Usage(usage) = event
            && !usage.is_empty()
        {
            self.0.push(usage.clone());
        }
    }
}

/// A provider that notes the usage of every call made through it, for work
/// that takes a provider and cannot carry a [`Tally`] itself (research
/// analysis). Take the tally back with [`Metered::into_tally`] to record it.
pub struct Metered<'a, P> {
    inner: &'a P,
    tally: RefCell<Tally>,
}

impl<'a, P> Metered<'a, P> {
    pub fn new(inner: &'a P) -> Self {
        Self {
            inner,
            tally: RefCell::default(),
        }
    }

    pub fn into_tally(self) -> Tally {
        self.tally.into_inner()
    }
}

impl<P: Provider> Provider for Metered<'_, P> {
    async fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.inner
            .complete_with_budget(messages, tools, max_output_tokens, &mut |event| {
                self.tally.borrow_mut().observe(&event);
                emit(event);
            })
            .await
    }

    async fn complete_json(
        &self,
        messages: &[Message],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.inner
            .complete_json(messages, max_output_tokens, &mut |event| {
                self.tally.borrow_mut().observe(&event);
                emit(event);
            })
            .await
    }

    async fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.inner
            .complete(messages, tools, &mut |event| {
                self.tally.borrow_mut().observe(&event);
                emit(event);
            })
            .await
    }
}

/// Record what `tally` collected in `session`'s ledger, under the model
/// `profile` runs.
pub fn record_usage(
    store: &mut dyn UsageRepository,
    session: &str,
    profile: &Profile,
    tally: Tally,
) -> Result<()> {
    for usage in tally.0 {
        store.record_usage(session, &profile.model, &usage)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::protocol::Role;

    struct Reports {
        json_calls: std::sync::atomic::AtomicUsize,
    }

    impl Provider for Reports {
        async fn complete_json(
            &self,
            _: &[Message],
            _: usize,
            emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            self.json_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            emit(Event::Usage(Usage {
                prompt_tokens: Some(7),
                ..Usage::default()
            }));
            Ok(Message::text(Role::Assistant, "{}"))
        }

        async fn complete(
            &self,
            _: &[Message],
            _: &[Value],
            emit: &mut dyn FnMut(Event),
        ) -> Result<Message> {
            emit(Event::Usage(Usage {
                prompt_tokens: Some(10),
                ..Usage::default()
            }));
            emit(Event::Usage(Usage::default()));
            Ok(Message::text(Role::Assistant, "ok"))
        }
    }

    #[tokio::test]
    async fn a_metered_provider_collects_the_usage_of_every_call_through_it() {
        let provider = Reports {
            json_calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let metered = Metered::new(&provider);
        metered.complete(&[], &[], &mut |_| {}).await.unwrap();
        metered
            .complete_with_budget(&[], &[], 1, &mut |_| {})
            .await
            .unwrap();
        let json_reply = metered.complete_json(&[], 128, &mut |_| {}).await.unwrap();
        assert_eq!(json_reply.content.as_deref(), Some("{}"));
        assert_eq!(
            provider
                .json_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            1,
            "Metered::complete_json must forward to inner.complete_json"
        );
        assert_eq!(
            metered.into_tally().0.len(),
            3,
            "empty reports are not recorded"
        );
    }
}
