//! Billing every model call to the session's cost ledger, and refusing the
//! next one once the session's cap is spent.
//!
//! A call is billed from the `Event::Usage` the provider reported for each of
//! its responses, at the price of the model that answered, so a response that
//! was then rejected or cut off still counts: the provider charged for it.
//! One [`Tally`] collects a call's reports; [`charge`] writes them down. Every
//! call that spends the user's money goes through these two and
//! [`ensure_within_cap`]: a run's rounds, a subagent's rounds and report,
//! compaction, user-memory handoffs, memory extraction and research analysis.
use anyhow::{Result, ensure};
use builder_core::protocol::Message;
use builder_core::{config::Profile, protocol::Usage, store::Store};
use builder_provider::{Event, Provider};
use serde_json::Value;
use std::cell::RefCell;

/// The usage reports of one model call, to bill once the call is over.
#[derive(Default)]
pub struct Tally(Vec<Usage>);

impl Tally {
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
/// analysis). Take the tally back with [`Metered::into_tally`] to bill it.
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

/// Bill what `tally` collected to `session`'s ledger, at the price of the
/// model `profile` runs. A model with no known price adds its tokens and no
/// cost, which the ledger records as unpriced.
pub fn charge(store: &mut Store, session: &str, profile: &Profile, tally: Tally) -> Result<()> {
    let pricing = profile.effective_for_model(&profile.model).pricing;
    for usage in tally.0 {
        let usd = pricing.as_ref().map(|pricing| pricing.cost_of(&usage));
        store.record_cost(session, &profile.model, &usage, usd)?;
    }
    Ok(())
}

/// Refuse a request when the session has already spent what `profile` caps it
/// at. A cap on a model with no price could never be reached, so that is
/// refused too: this is the profile's own check, which also runs when an
/// agent starts, repeated here because the model can change mid-session.
pub fn ensure_within_cap(store: &Store, session: &str, profile: &Profile) -> Result<()> {
    let priced = profile.effective_for_model(&profile.model);
    priced.check_cost_cap()?;
    let Some(cap) = priced.max_cost_usd else {
        return Ok(());
    };
    let spent = store.session_spend(session)?;
    ensure!(
        spent < cap,
        "This session has spent ${spent:.4} of its ${cap:.2} max_cost_usd, so no further request is sent. Raise the cap with `/set max_cost_usd=<usd>` or start a new session; /cost shows where it went."
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::protocol::Role;

    struct Reports;

    impl Provider for Reports {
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
        let provider = Reports;
        let metered = Metered::new(&provider);
        metered.complete(&[], &[], &mut |_| {}).await.unwrap();
        metered
            .complete_with_budget(&[], &[], 1, &mut |_| {})
            .await
            .unwrap();
        assert_eq!(
            metered.into_tally().0.len(),
            2,
            "empty reports are not billed"
        );
    }
}
