//! Correct Builder's byte-based token estimate with the prompt size the
//! server counted.
//!
//! The estimate (serialized bytes ÷ 2 plus per-message overhead) is
//! deliberately conservative. Typical tokenizers average three to four bytes
//! per token on code and English, so on its own the estimate runs close to
//! twice the real prompt, and budgeting with it compacts long before the
//! window is full. The latest accepted usage report becomes the session's
//! sample for the endpoint and model that counted it, kept in the store, so
//! remote turns (a fresh agent per request), resumed sessions and a return to
//! an earlier model start calibrated. `Calibration` is pure logic over one
//! sample; the `Agent` methods load and save it.
//!
//! Only main-loop requests calibrate. A subagent's `report()` and the requests
//! that summarize compaction fragments send real prompts but take no sample:
//! they are not shaped like the request the budget is checked against (the
//! report carries no tool definitions or runtime packets, a fragment is a slice
//! of the history under a summarizer prompt), so the server's count for them
//! would not be a measurement of that request's conversation and overhead.
use super::{
    Agent, AgentEvent, allowance::reserve_output, estimate_history_text_tokens,
    estimate_image_tokens, micro_compact::MaskWatermark,
};
use anyhow::Result;
use builder_config::Profile;
use builder_core::domain::{
    context::ContextAccounting,
    memory::digest,
    protocol::Message,
    session::SessionStateRepository,
    usage::{UsageRepository, UsageSample},
};
use builder_provider::Provider;

/// A report below `1 / PARTIAL_REPORT_DIVISOR` of the estimate means more than
/// eight bytes per token (the estimate assumes two): no tokenizer is that
/// dense, so the server counted only part of the prompt.
const PARTIAL_REPORT_DIVISOR: usize = 4;
/// A report above `OVER_REPORT_FACTOR` times the estimate means more than one
/// token per byte (the estimate charges half a token per byte, plus message
/// overhead): no byte-level tokenizer does that, so the report is bogus, such
/// as a proxy counting the prompt twice.
const OVER_REPORT_FACTOR: usize = 2;
/// Per report, the measured density may fall to at most
/// `RATCHET_NUMERATOR / RATCHET_DENOMINATOR` of the previous sample's.
const RATCHET_NUMERATOR: usize = 7;
/// One eighth is slow enough that a single partial count cannot move the
/// budget far, and fast enough to follow a real change within a few requests.
const RATCHET_DENOMINATOR: usize = 8;

/// Builder's raw estimate of a request, by part.
#[derive(Clone, Copy)]
pub(super) struct RequestSize {
    /// The history as sent.
    pub(super) conversation: usize,
    /// Everything else in the request: tool definitions, runtime packets and
    /// notices.
    pub(super) overhead: usize,
    /// The pictures in the history, by the protocol's own formula. Counted as
    /// estimated: a server's total is not scaled by, and never teaches, the
    /// text density, which images would skew.
    pub(super) images: usize,
}

impl RequestSize {
    pub(super) fn total(self) -> usize {
        self.text().saturating_add(self.images)
    }

    /// The part a density is measured on.
    fn text(self) -> usize {
        self.conversation.saturating_add(self.overhead)
    }
}

/// The latest server count for this session and model, if any. It only ever
/// holds a sample with a nonzero estimate.
pub(super) struct Calibration(Option<UsageSample>);

impl Calibration {
    /// The calibration stored for `source`, or the error that kept it from
    /// being read. A row that reads but is invalid, with a zero estimate,
    /// counts as no sample; an unreadable row does not, because the sample
    /// behind it may be fine.
    fn try_stored(store: &dyn UsageRepository, session: &str, source: &str) -> Result<Self> {
        Ok(Self(
            store
                .usage_sample(session, source)?
                .filter(|sample| estimate(*sample) > 0),
        ))
    }

    /// Like `try_stored`, for reads that only count: calibration is advisory,
    /// so an unreadable store reads as uncalibrated.
    fn stored(store: &dyn UsageRepository, session: &str, source: &str) -> Self {
        Self::try_stored(store, session, source).unwrap_or(Self(None))
    }

    /// Whether this calibration holds an accepted server usage sample.
    pub(super) fn is_calibrated(&self) -> bool {
        self.0.is_some()
    }

    #[cfg(test)]
    pub(super) fn from_sample_for_test(sample: UsageSample) -> Self {
        Self(Some(sample))
    }

    /// What the server counted for the non-conversation overhead (tool
    /// definitions, runtime packets, notices) of the last calibrated request,
    /// or `0` before calibration.
    pub(super) fn overhead(&self) -> usize {
        let Some(sample) = self.0 else {
            return 0;
        };
        self.count(RequestSize {
            conversation: 0,
            overhead: sample.overhead,
            images: 0,
        })
        .overhead
    }

    /// What the server would count for each part of a request estimated at
    /// `raw`. Before any report this is `raw` itself.
    ///
    /// Both parts share one measured density. Each part is scaled by it up to
    /// its own measured share (rounded up), and growth beyond that share
    /// counts at the conservative raw rate. A part's count never depends on
    /// the other part, so a conversation size reads the same whether or not
    /// the request's overhead is included, and every notice agrees. At the
    /// anchor the total is the accepted count, or one token more from
    /// rounding both parts up.
    pub(super) fn count(&self, raw: RequestSize) -> RequestSize {
        let Some(sample) = self.0 else {
            return raw;
        };
        // Pictures count as estimated, outside the density.
        let part = |raw: usize, anchored: usize| {
            let measured =
                (sample.accepted as u128 * raw.min(anchored) as u128).div_ceil(estimate(sample));
            usize::try_from(measured)
                .unwrap_or(usize::MAX)
                .saturating_add(raw.saturating_sub(anchored))
        };
        RequestSize {
            conversation: part(raw.conversation, sample.conversation),
            overhead: part(raw.overhead, sample.overhead),
            images: raw.images,
        }
    }

    /// What the server would count for `tokens` of conversation alone.
    pub(super) fn conversation(&self, tokens: usize) -> usize {
        self.count(RequestSize {
            conversation: tokens,
            overhead: 0,
            images: 0,
        })
        .conversation
    }

    /// Minimum raw conversation tokens to shed from `raw_conversation` so that
    /// the calibrated conversation count drops by at least
    /// `calibrated_reduction`.
    ///
    /// Because `conversation(raw)` is monotonically non-decreasing (with a
    /// slope change at the anchored sample size), binary search finds the exact
    /// minimal raw reduction across both linear regions and rounding boundaries.
    pub(super) fn raw_reduction_for(
        &self,
        raw_conversation: usize,
        calibrated_reduction: usize,
    ) -> usize {
        if calibrated_reduction == 0 || raw_conversation == 0 {
            return 0;
        }
        let current = self.conversation(raw_conversation);
        let goal = current.saturating_sub(calibrated_reduction);
        if goal == 0 {
            return raw_conversation;
        }
        // Invariant: `self.conversation(lo) <= goal` and `self.conversation(hi) > goal`.
        let mut lo = 0usize;
        let mut hi = raw_conversation;
        while lo + 1 < hi {
            let mid = lo + (hi - lo) / 2;
            if self.conversation(mid) <= goal {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        raw_conversation.saturating_sub(lo)
    }

    /// The sample to save after the server reported `counted` prompt tokens
    /// for a request estimated at `raw`; `None` ignores the report.
    ///
    /// A report implying more than eight bytes per token, or more than one
    /// token per byte, is ignored outright. A smaller undercount, such as the
    /// uncached suffix of a mostly cached prompt, passes that floor, so
    /// against a previous sample the measured density may fall by at most one
    /// eighth per report. One short report then cannot shrink the budget in a
    /// single step, and a real change in density (compaction replacing code
    /// with prose, say) converges within a few requests while erring on the
    /// safe side. This cannot tell a server that persistently undercounts
    /// above the floor from a denser tokenizer: such a server is believed
    /// after a few reports. Rises are taken as reported.
    pub(super) fn next_sample(&self, raw: RequestSize, counted: usize) -> Option<UsageSample> {
        // The density is measured on the text alone: what the server counted
        // less the estimate for the pictures it was sent.
        let counted = counted.saturating_sub(raw.images);
        let total = raw.text();
        if total == 0
            || counted.saturating_mul(PARTIAL_REPORT_DIVISOR) < total
            || counted > total.saturating_mul(OVER_REPORT_FACTOR)
        {
            return None;
        }
        let counted = match self.0 {
            Some(previous) => {
                let floor = (previous.accepted as u128 * RATCHET_NUMERATOR as u128 * total as u128)
                    .div_ceil(RATCHET_DENOMINATOR as u128 * estimate(previous));
                counted.max(usize::try_from(floor).unwrap_or(usize::MAX))
            }
            None => counted,
        };
        Some(UsageSample {
            conversation: raw.conversation,
            overhead: raw.overhead,
            accepted: counted,
        })
    }
}

/// The estimated size of the request a sample was taken from.
fn estimate(sample: UsageSample) -> u128 {
    sample.conversation as u128 + sample.overhead as u128
}

/// Identifies the endpoint and model that counted a prompt. A sample means
/// nothing to another tokenizer, so a model switch starts uncalibrated, and so
/// does a change of `api` on the same URL and model: each API counts its own
/// prompt (the Responses API and Gemini report their own totals, thinking
/// included). The `api` is keyed by its config spelling, so the digest of an
/// `openai` or `anthropic` profile is the one earlier versions stored.
fn source(profile: &Profile) -> String {
    let identity = serde_json::json!([profile.api.as_str(), profile.base_url, profile.model]);
    digest(identity.to_string().as_bytes())
}

/// Compute canonical [`ContextAccounting`] for a saved session without
/// needing a live [`Agent`] (used by `GET /api/sessions/{id}` and shared with
/// [`Agent::context_accounting`]). Applies persisted observation masks when
/// `profile.auto_compact` is enabled and anchors text counts to the session's
/// stored calibration sample while keeping image tokens unscaled.
pub fn session_context_accounting(
    store: &(impl UsageRepository + SessionStateRepository),
    session: &str,
    profile: &Profile,
    messages: &[Message],
    window: usize,
) -> ContextAccounting {
    let mut masked_storage;
    let visible: &[Message] = if profile.auto_compact {
        let persisted = store.mask_watermark(session).unwrap_or_default();
        if persisted.is_empty() {
            messages
        } else {
            let mut wm = MaskWatermark::default();
            wm.replace_from_map(persisted);
            masked_storage = messages.to_vec();
            wm.apply_readonly(&mut masked_storage);
            &masked_storage
        }
    } else {
        messages
    };
    let calibration = Calibration::stored(store, session, &source(profile));
    let conversation = calibration.conversation(estimate_history_text_tokens(visible, profile));
    let images = estimate_image_tokens(visible, profile.api);
    let overhead = if profile.tools {
        calibration.overhead()
    } else {
        0
    };
    ContextAccounting {
        conversation,
        images,
        overhead,
        reserved_output: reserve_output(window, profile.max_output_tokens),
        window,
        compact_at_percent: profile.compact_at_percent,
        calibrated: calibration.is_calibrated(),
    }
}

impl<P: Provider> Agent<P> {
    /// The session's calibration for this profile's endpoint and model.
    ///
    /// Calibration only tightens the budget, so it is advisory: a store that
    /// cannot be read reads as uncalibrated, which is the conservative raw
    /// estimate, rather than failing the request.
    pub(super) fn load_calibration(&self, store: &dyn UsageRepository) -> Calibration {
        Calibration::stored(store, &self.session, &source(&self.profile))
    }

    /// Calibrated history token count: text + sent reasoning scaled by the
    /// session's text-density calibration, plus unscaled image tokens. Images
    /// are never scaled by text density.
    pub(super) fn calibrated_history(
        &self,
        calibration: &Calibration,
        messages: &[Message],
    ) -> usize {
        calibration.conversation(estimate_history_text_tokens(messages, &self.profile))
            + estimate_image_tokens(messages, self.profile.api)
    }

    /// Build canonical [`ContextAccounting`] from a calibrated [`RequestSize`]
    /// and policy reservation.
    pub(super) fn accounting_for(
        &self,
        calibration: &Calibration,
        raw: RequestSize,
        reserved_output: usize,
        window: usize,
    ) -> ContextAccounting {
        let counted = calibration.count(raw);
        ContextAccounting {
            conversation: counted.conversation,
            images: counted.images,
            overhead: counted.overhead,
            reserved_output,
            window,
            compact_at_percent: self.profile.compact_at_percent,
            calibrated: calibration.is_calibrated(),
        }
    }

    /// Canonical [`ContextAccounting`] for the saved conversation when idle or
    /// between rounds (`overhead = 0`), respecting pinned observation masks
    /// when `auto_compact` is enabled.
    pub fn context_accounting(
        &self,
        store: &dyn UsageRepository,
        messages: &[Message],
        window: usize,
    ) -> ContextAccounting {
        let mut masked_storage;
        let visible: &[Message] = if self.profile.auto_compact {
            let watermark = self
                .mask_watermark
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if watermark.is_empty() {
                messages
            } else {
                masked_storage = messages.to_vec();
                watermark.apply_readonly(&mut masked_storage);
                drop(watermark);
                &masked_storage
            }
        } else {
            messages
        };
        let calibration = self.load_calibration(store);
        let conversation =
            calibration.conversation(estimate_history_text_tokens(visible, &self.profile));
        let images = estimate_image_tokens(visible, self.profile.api);
        let overhead = if self.profile.tools {
            calibration.overhead()
        } else {
            0
        };
        ContextAccounting {
            conversation,
            images,
            overhead,
            reserved_output: self.reserved_output(window),
            window,
            compact_at_percent: self.profile.compact_at_percent,
            calibrated: calibration.is_calibrated(),
        }
    }

    /// The conversation as the server would count it in a request without
    /// tool definitions or runtime packets.
    pub(super) fn tool_free_tokens(
        &self,
        store: &dyn UsageRepository,
        messages: &[Message],
    ) -> usize {
        let calibration = self.load_calibration(store);
        self.calibrated_history(&calibration, messages)
    }

    /// Test-only helper for checking calibrated history tokens directly.
    /// Production code must use [`Self::context_accounting`] so every surface
    /// reports the same canonical occupancy scale.
    #[cfg(test)]
    pub fn context_used(&self, store: &dyn UsageRepository, messages: &[Message]) -> usize {
        let window = self.profile.context_window(None);
        self.context_accounting(store, messages, window).history()
    }

    /// Record that the server counted `reported` prompt tokens for a request
    /// estimated at `raw`, and return the calibration now in effect.
    ///
    /// An invalid stored sample reads as none and is replaced. A stored sample
    /// that cannot be read is an error and nothing is saved: without it the
    /// report would skip the ratchet and partial-report guards and overwrite a
    /// good sample, when a transient failure (a busy database) should cost only
    /// this request its calibration.
    pub(super) fn record_usage(
        &self,
        store: &mut dyn UsageRepository,
        raw: RequestSize,
        reported: usize,
    ) -> Result<Calibration> {
        let source = source(&self.profile);
        let current = Calibration::try_stored(store, &self.session, &source)?;
        let Some(sample) = current.next_sample(raw, reported) else {
            return Ok(current);
        };
        store.save_usage_sample(&self.session, &source, sample)?;
        Ok(Calibration(Some(sample)))
    }

    /// Start the subagent session `child`, which will run under
    /// `child_profile`, from this session's sample when both count with the
    /// same endpoint and model. A subagent asked for another model has its own
    /// tokenizer, so it starts uncalibrated.
    ///
    /// Seeding is advisory, like all calibration: a failure is reported as a
    /// notice and the child starts uncalibrated.
    pub(super) fn seed_calibration(
        &self,
        store: &mut dyn UsageRepository,
        child: &str,
        child_profile: &Profile,
        emit: &mut dyn FnMut(AgentEvent),
    ) {
        let shared = source(&self.profile);
        if shared != source(child_profile) {
            return;
        }
        let Some(sample) = self.load_calibration(store).0 else {
            return;
        };
        if let Err(error) = store.save_usage_sample(child, &shared, sample) {
            emit(AgentEvent::MemoryNotice(format!(
                "Prompt-size calibration not copied to the subagent: {error:#}"
            )));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Calibration, RequestSize, source};
    use crate::agent::{Agent, AgentEvent, ApprovalMode, estimate_history_tokens};
    use builder_config::{Api, Profile};
    use builder_core::domain::{
        execution::ToolOutcome,
        memory::digest,
        protocol::{Message, Role},
        session::SessionRepository,
    };
    use builder_provider::Endpoint;
    use builder_store::{Store, UsageSample};
    use builder_tools::Workspace;
    use std::collections::HashMap;

    fn agent_for(profile: &Profile, home: &std::path::Path, session: &str) -> Agent<Endpoint> {
        Agent::new(
            Endpoint::new(profile.clone()).unwrap(),
            profile.clone(),
            Workspace::unenforced(home).unwrap(),
            session.to_owned(),
            ApprovalMode::Trust,
            None,
        )
    }

    fn size(conversation: usize, overhead: usize) -> RequestSize {
        RequestSize {
            conversation,
            overhead,
            images: 0,
        }
    }

    fn parts(size: RequestSize) -> (usize, usize) {
        (size.conversation, size.overhead)
    }

    fn calibrated(conversation: usize, overhead: usize, reported: usize) -> Calibration {
        Calibration(Some(UsageSample {
            conversation,
            overhead,
            accepted: reported,
        }))
    }

    #[test]
    fn calibration_learns_from_the_text_and_counts_pictures_as_estimated() {
        let with_pictures = RequestSize {
            images: 1_600,
            ..size(9_000, 1_000)
        };
        // The server counted the 10_000 tokens of text and the pictures.
        let sample = Calibration(None)
            .next_sample(with_pictures, 11_600)
            .unwrap();
        assert_eq!(
            (sample.conversation, sample.overhead, sample.accepted),
            (9_000, 1_000, 10_000),
            "density is 1.0 on the text, not 1.16"
        );
        // A text-only request afterwards is not inflated by the pictures.
        let calibration = Calibration(Some(sample));
        assert_eq!(parts(calibration.count(size(9_000, 1_000))), (9_000, 1_000));
        // A request with pictures adds them as estimated, unscaled.
        assert_eq!(calibration.count(with_pictures).total(), 11_600);
    }

    #[test]
    fn uncalibrated_estimates_pass_through() {
        assert_eq!(
            parts(Calibration(None).count(size(93_400, 6_600))),
            (93_400, 6_600)
        );
    }

    #[test]
    fn the_anchor_request_counts_what_the_server_reported_to_within_a_rounding_token() {
        let calibration = calibrated(90_001, 9_999, 52_001);
        let total = calibration.count(size(90_001, 9_999)).total();
        assert_eq!(total, 52_002, "46_802 + 5_200: both parts round up");
        let exact = calibrated(90_000, 10_000, 50_000);
        assert_eq!(exact.count(size(90_000, 10_000)).total(), 50_000);
    }

    #[test]
    fn growth_beyond_the_anchor_stays_at_the_raw_rate() {
        let calibration = calibrated(90_000, 10_000, 50_000);
        let counted = calibration.count(size(98_000, 11_000));
        assert_eq!(counted.conversation, 45_000 + 8_000);
        assert_eq!(counted.overhead, 5_000 + 1_000);
    }

    #[test]
    fn shrunk_parts_scale_by_the_measured_density() {
        let calibration = calibrated(90_000, 10_000, 50_000);
        assert_eq!(
            parts(calibration.count(size(46_000, 10_000))),
            (23_000, 5_000)
        );
        assert_eq!(calibration.conversation(46_000), 23_000);
    }

    #[test]
    fn a_part_with_content_never_counts_as_zero() {
        let calibration = calibrated(100_000, 100_000, 150_000);
        assert_eq!(parts(calibration.count(size(1, 1))), (1, 1));
        let thin = calibrated(1_000, 1, 500);
        assert_eq!(parts(thin.count(size(0, 1))), (0, 1));
    }

    #[test]
    fn a_conversation_counts_the_same_with_or_without_the_overhead() {
        for calibration in [
            calibrated(100_000, 10_000, 55_001),
            calibrated(100_000, 1, 50_000),
            calibrated(7, 3, 5),
        ] {
            for history in (0..40).chain([999, 1_000, 99_999, 100_000, 130_000]) {
                for overhead in [0, 1, 2, 3, 7, 12_000] {
                    assert_eq!(
                        calibration.conversation(history),
                        calibration.count(size(history, overhead)).conversation,
                        "history {history} overhead {overhead}"
                    );
                }
            }
        }
    }

    #[test]
    fn counting_extreme_sizes_does_not_overflow() {
        let calibration = calibrated(usize::MAX / 2, usize::MAX / 2, usize::MAX / 2);
        // Per part: ceil(R * min(p, a) / A) + (p - a)
        //   = ceil((2^63 - 1) * (2^63 - 1) / (2^64 - 2)) + 2^63
        //   = 2^62 + 2^63, and the two parts' total saturates.
        let counted = calibration.count(size(usize::MAX, usize::MAX));
        assert_eq!(counted.conversation, 3 << 62);
        assert_eq!(counted.overhead, 3 << 62);
        assert_eq!(counted.total(), usize::MAX);
        // A raw size far beyond the anchor saturates instead of wrapping.
        let dense = calibrated(1, 0, usize::MAX);
        assert_eq!(dense.count(size(usize::MAX, 0)).conversation, usize::MAX);
    }

    #[test]
    fn a_report_of_a_fraction_of_the_estimate_is_ignored() {
        let calibration = Calibration(None);
        assert!(
            calibration
                .next_sample(size(90_000, 10_000), 24_999)
                .is_none()
        );
        assert!(
            calibration
                .next_sample(size(90_000, 10_000), 25_000)
                .is_some()
        );
        // The floor depends on the total: 1 of 4 bytes passes, 1 of 5 fails.
        assert!(calibration.next_sample(size(3, 1), 1).is_some());
        assert!(calibration.next_sample(size(4, 1), 1).is_none());
    }

    #[test]
    fn a_report_above_one_token_per_byte_is_ignored() {
        let calibration = Calibration(None);
        assert!(
            calibration
                .next_sample(size(90_000, 10_000), 200_000)
                .is_some()
        );
        assert!(
            calibration
                .next_sample(size(90_000, 10_000), 200_001)
                .is_none()
        );
        let previous = calibrated(90_000, 10_000, 50_000);
        assert!(
            previous
                .next_sample(size(90_000, 10_000), 200_001)
                .is_none()
        );
    }

    #[test]
    fn an_empty_request_is_not_a_sample() {
        assert!(Calibration(None).next_sample(size(0, 0), 10).is_none());
    }

    #[test]
    fn a_falling_density_ratchets_down_by_an_eighth_per_report() {
        // 50% density, then a server that counts only 30% of the next prompt.
        let calibration = calibrated(90_000, 10_000, 50_000);
        let sample = calibration
            .next_sample(size(95_000, 5_000), 30_000)
            .expect("plausible report");
        assert_eq!(sample.accepted, 43_750);
        assert_eq!((sample.conversation, sample.overhead), (95_000, 5_000));
        let next = Calibration(Some(sample))
            .next_sample(size(95_000, 5_000), 30_000)
            .unwrap();
        assert_eq!(next.accepted, 38_282);
    }

    #[test]
    fn the_ratchet_floor_is_pinned_on_both_sides() {
        let calibration = calibrated(90_000, 10_000, 50_000);
        // Floor at 7/8 of 50_000 is 43_750: below it the floor wins, at or
        // above it the report is taken as it is.
        for (counted, expected) in [(30_000, 43_750), (43_749, 43_750), (43_750, 43_750)] {
            let sample = calibration
                .next_sample(size(90_000, 10_000), counted)
                .unwrap();
            assert_eq!(sample.accepted, expected, "counted {counted}");
        }
        for counted in [43_751, 43_752, 50_000] {
            let sample = calibration
                .next_sample(size(90_000, 10_000), counted)
                .unwrap();
            assert_eq!(sample.accepted, counted);
        }
    }

    #[test]
    fn the_ratchet_floor_scales_with_the_new_request_over_the_previous_estimate() {
        // Previous: 50_000 for an estimate of 100_000. A request twice as
        // large keeps the same density: floor = 7/8 * 50_000 * 2 = 87_500.
        let calibration = calibrated(90_000, 10_000, 50_000);
        let sample = calibration
            .next_sample(size(180_000, 20_000), 60_000)
            .unwrap();
        assert_eq!(sample.accepted, 87_500);
        // Half the size: floor = 21_875.
        let sample = calibration
            .next_sample(size(45_000, 5_000), 15_000)
            .unwrap();
        assert_eq!(sample.accepted, 21_875);
    }

    #[test]
    fn a_rising_density_is_taken_as_reported() {
        let calibration = calibrated(90_000, 10_000, 50_000);
        let sample = calibration
            .next_sample(size(95_000, 5_000), 70_000)
            .unwrap();
        assert_eq!(sample.accepted, 70_000);
    }

    #[test]
    fn a_sample_belongs_to_the_session_endpoint_and_model_that_counted_it() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let first = store.create("a", "test", home.path(), "system").unwrap();
        let other = store.create("b", "test", home.path(), "system").unwrap();
        let profile = Profile::default();
        let agent = agent_for(&profile, home.path(), &first);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        let counted = |agent: &Agent<Endpoint>| {
            agent
                .load_calibration(&store)
                .count(size(90_000, 10_000))
                .total()
        };
        assert_eq!(counted(&agent), 50_000);

        let mut switched = profile.clone();
        switched.model = "another-model".into();
        assert_eq!(counted(&agent_for(&switched, home.path(), &first)), 100_000);
        let mut moved = profile.clone();
        moved.base_url = "http://elsewhere.invalid/v1".into();
        assert_eq!(counted(&agent_for(&moved, home.path(), &first)), 100_000);
        assert_eq!(counted(&agent_for(&profile, home.path(), &other)), 100_000);
    }

    #[test]
    fn every_api_keys_its_own_sample_and_the_old_keys_are_unchanged() {
        let on = |api| {
            source(&Profile {
                api,
                base_url: "https://api.example.com/v1".into(),
                model: "m".into(),
                ..Profile::default()
            })
        };
        let sources: std::collections::HashSet<_> = Api::ALL.into_iter().map(on).collect();
        assert_eq!(sources.len(), Api::ALL.len());
        // What `[api, base_url, model]` digested to before the new APIs.
        assert_eq!(
            on(Api::Anthropic),
            digest(br#"["anthropic","https://api.example.com/v1","m"]"#)
        );
        assert_eq!(
            on(Api::OpenAi),
            digest(br#"["openai","https://api.example.com/v1","m"]"#)
        );
    }

    #[test]
    fn the_status_line_counts_what_the_next_request_would_carry() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("a", "test", home.path(), "system").unwrap();
        let agent = agent_for(&Profile::default(), home.path(), &session);
        let big = "x".repeat(40_000);
        // Folding leaves the last four rounds alone, so only `old` can fold.
        let results = [
            ("old", &*big),
            ("new", &*big),
            ("c", "ok"),
            ("d", "ok"),
            ("e", "ok"),
        ];
        let mut messages = vec![Message::text(Role::User, "run them")];
        for (id, result) in results {
            messages.push(Message::text(Role::Assistant, "next"));
            messages.push(Message::tool(id, result.to_owned()));
        }
        let outcomes = results.map(|(id, _)| (id.to_owned(), ToolOutcome::Succeeded));
        let raw = estimate_history_tokens(&messages, &agent.profile);
        assert_eq!(agent.context_used(&store, &messages), raw);

        // The server counts half of what the bytes suggest.
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        let counted = agent.context_used(&store, &messages);
        assert!(counted.abs_diff(raw / 2) <= 1, "{counted} of {raw}");

        // A folded result counts as the model sees it, not as it is stored.
        let mut outbound = messages.clone();
        agent.mask_watermark.lock().unwrap().plan_and_pin_batch(
            &messages,
            &mut outbound,
            &HashMap::new(),
            &HashMap::from(outcomes),
            1,
        );
        assert_ne!(outbound, messages, "one result was folded");
        let folded = agent.context_used(&store, &messages);
        assert!(folded < counted * 2 / 3, "{folded} of {counted}");

        // Turning auto_compact off sends unmasked history, so context_used stops
        // counting previously pinned folds as folded.
        let mut agent = agent;
        agent.profile.auto_compact = false;
        assert_eq!(agent.context_used(&store, &messages), counted);
    }

    #[test]
    fn each_model_of_a_session_keeps_its_own_sample() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("a", "test", home.path(), "system").unwrap();
        let profile = Profile::default();
        let mut other_model = profile.clone();
        other_model.model = "another-model".into();
        let first = agent_for(&profile, home.path(), &session);
        let second = agent_for(&other_model, home.path(), &session);
        first
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        second
            .record_usage(&mut store, size(90_000, 10_000), 80_000)
            .unwrap();
        assert_eq!(first.load_calibration(&store).conversation(1_000), 500);
        assert_eq!(second.load_calibration(&store).conversation(1_000), 800);
    }

    #[test]
    fn a_child_is_seeded_with_the_parents_sample_for_the_shared_model_only() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let parent = store.create("a", "test", home.path(), "system").unwrap();
        let child = store
            .create_subagent(&parent, "call", "subagent · look", "system")
            .unwrap();
        let profile = Profile::default();
        let mut other_model = profile.clone();
        other_model.model = "another-model".into();
        let agent = agent_for(&profile, home.path(), &parent);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        agent_for(&other_model, home.path(), &parent)
            .record_usage(&mut store, size(90_000, 10_000), 80_000)
            .unwrap();
        seed(&agent, &mut store, &child, &profile);
        let child_agent = agent_for(&profile, home.path(), &child);
        assert_eq!(
            child_agent.load_calibration(&store).conversation(1_000),
            500
        );
    }

    /// Seed `child` as `agent` would for a subagent running `profile`,
    /// returning the notices emitted.
    fn seed(
        agent: &Agent<Endpoint>,
        store: &mut Store,
        child: &str,
        profile: &Profile,
    ) -> Vec<String> {
        let mut notices = vec![];
        agent.seed_calibration(store, child, profile, &mut |event| {
            if let AgentEvent::MemoryNotice(notice) = event {
                notices.push(notice);
            }
        });
        notices
    }

    #[test]
    fn a_child_session_starts_from_the_parents_sample() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let parent = store.create("a", "test", home.path(), "system").unwrap();
        let child = store
            .create_subagent(&parent, "call", "subagent · look", "system")
            .unwrap();
        let profile = Profile::default();
        let agent = agent_for(&profile, home.path(), &parent);
        let child_agent = agent_for(&profile, home.path(), &child);
        seed(&agent, &mut store, &child, &profile);
        assert_eq!(
            child_agent.load_calibration(&store).conversation(1_000),
            1_000,
            "nothing to seed before the parent has a sample"
        );
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        seed(&agent, &mut store, &child, &profile);
        assert_eq!(
            child_agent.load_calibration(&store).conversation(1_000),
            500
        );
        // Samples are per session: the child's later report leaves the
        // parent's sample alone.
        child_agent
            .record_usage(&mut store, size(90_000, 10_000), 80_000)
            .unwrap();
        assert_eq!(
            child_agent.load_calibration(&store).conversation(1_000),
            800
        );
        assert_eq!(agent.load_calibration(&store).conversation(1_000), 500);
    }

    #[test]
    fn a_child_on_another_model_is_not_seeded() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let parent = store.create("a", "test", home.path(), "system").unwrap();
        let child = store
            .create_subagent(&parent, "call", "subagent · look", "system")
            .unwrap();
        let profile = Profile::default();
        let agent = agent_for(&profile, home.path(), &parent);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();

        let mut other_model = profile.clone();
        other_model.model = "another-model".into();
        let notices = seed(&agent, &mut store, &child, &other_model);
        assert!(notices.is_empty(), "{notices:?}");
        for child_profile in [&profile, &other_model] {
            let child_agent = agent_for(child_profile, home.path(), &child);
            assert_eq!(
                child_agent.load_calibration(&store).conversation(1_000),
                1_000,
                "nothing was seeded for either model"
            );
        }
    }

    #[test]
    fn a_seed_that_cannot_be_saved_is_reported_and_the_child_starts_uncalibrated() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let parent = store.create("a", "test", home.path(), "system").unwrap();
        let profile = Profile::default();
        let agent = agent_for(&profile, home.path(), &parent);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        let notices = seed(&agent, &mut store, "missing", &profile);
        assert_eq!(notices.len(), 1, "{notices:?}");
        assert!(
            notices[0].starts_with("Prompt-size calibration not copied to the subagent"),
            "{notices:?}"
        );
    }

    #[test]
    fn a_report_that_fails_the_floor_leaves_the_stored_sample_alone() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("a", "test", home.path(), "system").unwrap();
        let agent = agent_for(&Profile::default(), home.path(), &session);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        let kept = agent
            .record_usage(&mut store, size(90_000, 10_000), 2_000)
            .unwrap();
        assert_eq!(kept.count(size(90_000, 10_000)).total(), 50_000);
        assert_eq!(
            agent
                .load_calibration(&store)
                .count(size(90_000, 10_000))
                .total(),
            50_000
        );
    }

    fn sample_rows(home: &std::path::Path) -> rusqlite::Connection {
        rusqlite::Connection::open(home.join("builder.sqlite3")).unwrap()
    }

    #[test]
    fn a_corrupt_sample_reads_as_uncalibrated_and_is_replaced_by_the_next_report() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("a", "test", home.path(), "system").unwrap();
        let agent = agent_for(&Profile::default(), home.path(), &session);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        sample_rows(home.path())
            .execute("UPDATE usage_samples SET accepted=-1", [])
            .unwrap();
        assert_eq!(agent.load_calibration(&store).conversation(1_000), 1_000);
        let healed = agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        assert_eq!(healed.conversation(1_000), 500);
        assert_eq!(agent.load_calibration(&store).conversation(1_000), 500);
    }

    #[test]
    fn a_stored_sample_of_an_empty_request_reads_as_uncalibrated() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("a", "test", home.path(), "system").unwrap();
        let agent = agent_for(&Profile::default(), home.path(), &session);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        sample_rows(home.path())
            .execute("UPDATE usage_samples SET conversation=0, overhead=0", [])
            .unwrap();
        assert_eq!(agent.load_calibration(&store).conversation(1_000), 1_000);
        let replaced = agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        assert_eq!(replaced.conversation(1_000), 500);
    }

    #[test]
    fn a_sample_that_cannot_be_read_is_never_overwritten_by_an_unguarded_report() {
        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store.create("a", "test", home.path(), "system").unwrap();
        let agent = agent_for(&Profile::default(), home.path(), &session);
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();
        // A value of the wrong type fails the read while the row stays, as a
        // transient error such as a busy database would.
        sample_rows(home.path())
            .execute("UPDATE usage_samples SET accepted='unreadable'", [])
            .unwrap();
        assert_eq!(
            agent.load_calibration(&store).conversation(1_000),
            1_000,
            "counting reads leniently"
        );
        // Unratcheted, this partial report would replace the sample.
        assert!(
            agent
                .record_usage(&mut store, size(90_000, 10_000), 25_000)
                .is_err()
        );
        let stored: String = sample_rows(home.path())
            .query_row("SELECT accepted FROM usage_samples", [], |r| r.get(0))
            .unwrap();
        assert_eq!(stored, "unreadable", "nothing was saved");
    }

    #[test]
    fn raw_reduction_for_is_the_exact_inverse_of_calibrated_conversation_count() {
        // Uncalibrated: 1:1.
        let uncal = Calibration(None);
        assert_eq!(uncal.raw_reduction_for(10_000, 2_500), 2_500);
        assert_eq!(uncal.raw_reduction_for(10_000, 0), 0);
        assert_eq!(uncal.raw_reduction_for(10_000, 20_000), 10_000);

        // Calibrated at 0.5x density up to anchor=100_000, then 1.0x above.
        let cal = Calibration(Some(UsageSample {
            conversation: 100_000,
            overhead: 0,
            accepted: 50_000,
        }));
        // Below anchor: shedding 5_000 calibrated requires shedding 10_000 raw.
        let raw_shed = cal.raw_reduction_for(80_000, 5_000);
        assert_eq!(raw_shed, 10_000);
        assert!(cal.conversation(80_000 - raw_shed) <= cal.conversation(80_000) - 5_000);
        assert!(cal.conversation(80_000 - raw_shed + 1) > cal.conversation(80_000) - 5_000);

        // Crossing the anchor (120_000 raw = 70_000 calibrated; need to drop by 30_000 -> 40_000 cal = 80_000 raw).
        let across_kink = cal.raw_reduction_for(120_000, 30_000);
        assert_eq!(across_kink, 40_000);
        assert_eq!(cal.conversation(120_000 - across_kink), 40_000);
    }

    #[test]
    fn idle_context_accounting_preserves_calibrated_overhead_when_tools_enabled() {
        use super::session_context_accounting;
        use builder_core::domain::session::JournalRepository;

        let home = tempfile::tempdir().unwrap();
        let mut store = Store::open(home.path()).unwrap();
        let session = store
            .create("idle", "local", home.path(), "system")
            .unwrap();
        store
            .append(&session, &Message::text(Role::User, "hello world"))
            .unwrap();
        let messages = store.messages(&session).unwrap();

        let tools_on = Profile {
            tools: true,
            context_tokens: Some(100_000),
            max_output_tokens: 8_000,
            ..Profile::default()
        };
        let agent = agent_for(&tools_on, home.path(), &session);
        // Record a calibrated sample with 10_000 raw overhead at 0.5x density -> 5_000 calibrated overhead.
        agent
            .record_usage(&mut store, size(90_000, 10_000), 50_000)
            .unwrap();

        let idle_agent = agent.context_accounting(&store, &messages, 100_000);
        let idle_session =
            session_context_accounting(&store, &session, &tools_on, &messages, 100_000);
        assert_eq!(idle_agent, idle_session);
        assert_eq!(idle_agent.overhead, 5_000);
        assert!(idle_agent.calibrated);

        // With `tools = false`, stale tool-schema overhead is NOT charged.
        let tools_off = Profile {
            tools: false,
            ..tools_on
        };
        let no_tools_agent = agent_for(&tools_off, home.path(), &session);
        assert_eq!(
            no_tools_agent
                .context_accounting(&store, &messages, 100_000)
                .overhead,
            0
        );
        assert_eq!(
            session_context_accounting(&store, &session, &tools_off, &messages, 100_000).overhead,
            0
        );
    }
}
