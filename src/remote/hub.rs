//! Single-encode typed SSE event hub with monotonic sequence IDs and a bounded
//! ring buffer supporting `Last-Event-ID` resume without per-client JSON bloat.

use super::locked;
use builder_remote_protocol::StatusResponse;
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};
use tokio::sync::broadcast;

/// Bounded replay history kept in memory for `Last-Event-ID` reconnect catch-up.
pub(crate) const EVENT_RING_CAPACITY: usize = 512;
/// Live broadcast buffer capacity shared by all connected SSE subscribers.
const EVENT_BROADCAST_CAPACITY: usize = 512;

/// One pre-encoded SSE frame shared across all connected listeners via `Arc<str>`.
#[derive(Clone, Debug)]
pub(crate) struct HubFrame {
    pub(crate) seq: u64,
    pub(crate) event: &'static str,
    pub(crate) data: Arc<str>,
}

/// Subscription plan returned atomically when an SSE client connects or resumes.
pub(crate) enum ResumePlan {
    /// Client is either caught up or all missed frames fit inside the ring buffer.
    Replay {
        frames: Vec<HubFrame>,
        last_seq: u64,
        rx: broadcast::Receiver<HubFrame>,
    },
    /// Fresh connect, stale `Last-Event-ID`, or sequence reset after host restart.
    FullSnapshot {
        seq: u64,
        rx: broadcast::Receiver<HubFrame>,
    },
}

struct HubInner {
    next_seq: u64,
    ring: VecDeque<HubFrame>,
    tx: broadcast::Sender<HubFrame>,
}

pub(crate) struct EventHub {
    inner: Mutex<HubInner>,
}

impl EventHub {
    pub(crate) fn new() -> Self {
        let (tx, _) = broadcast::channel(EVENT_BROADCAST_CAPACITY);
        Self {
            inner: Mutex::new(HubInner {
                next_seq: 1,
                ring: VecDeque::with_capacity(EVENT_RING_CAPACITY),
                tx,
            }),
        }
    }

    /// Assign the next monotonic sequence number, encode the JSON payload once,
    /// record it in the bounded ring buffer, and broadcast to all subscribers.
    pub(crate) fn publish_json(
        &self,
        event: &'static str,
        build: impl FnOnce(u64) -> Value,
    ) -> u64 {
        let mut inner = locked(&self.inner);
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        let payload = build(seq);
        let encoded: Arc<str> = serde_json::to_string(&payload).unwrap_or_default().into();
        let frame = HubFrame {
            seq,
            event,
            data: encoded,
        };
        if inner.ring.len() == EVENT_RING_CAPACITY {
            inner.ring.pop_front();
        }
        inner.ring.push_back(frame.clone());
        let _ = inner.tx.send(frame);
        seq
    }

    /// Broadcast a pre-built full `StatusResponse` frame (`event: status`),
    /// encoding JSON once before acquiring the hub mutex.
    pub(crate) fn publish_status(&self, payload: &StatusResponse) -> u64 {
        let encoded: Arc<str> = serde_json::to_string(payload).unwrap_or_default().into();
        let mut inner = locked(&self.inner);
        let seq = inner.next_seq;
        inner.next_seq = inner.next_seq.saturating_add(1);
        let frame = HubFrame {
            seq,
            event: "status",
            data: encoded,
        };
        if inner.ring.len() == EVENT_RING_CAPACITY {
            inner.ring.pop_front();
        }
        inner.ring.push_back(frame.clone());
        let _ = inner.tx.send(frame);
        seq
    }

    /// Subscribe atomically, returning either the missed frames from the ring
    /// buffer (for valid `Last-Event-ID` resumes) or instructing the caller to
    /// emit a fresh `event: status` snapshot.
    pub(crate) fn subscribe(&self, last_event_id: Option<u64>) -> ResumePlan {
        let inner = locked(&self.inner);
        let rx = inner.tx.subscribe();
        let current_seq = inner.next_seq.saturating_sub(1);
        if let Some(last_id) = last_event_id {
            if last_id == current_seq {
                return ResumePlan::Replay {
                    frames: Vec::new(),
                    last_seq: current_seq,
                    rx,
                };
            }
            if last_id < current_seq
                && let Some(oldest) = inner.ring.front()
                && last_id.saturating_add(1) >= oldest.seq
            {
                let frames = inner
                    .ring
                    .iter()
                    .filter(|frame| frame.seq > last_id)
                    .cloned()
                    .collect();
                return ResumePlan::Replay {
                    frames,
                    last_seq: current_seq,
                    rx,
                };
            }
        }
        ResumePlan::FullSnapshot {
            seq: current_seq,
            rx,
        }
    }

    pub(crate) fn current_seq(&self) -> u64 {
        locked(&self.inner).next_seq.saturating_sub(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ring_buffer_replays_recent_ids_and_falls_back_when_stale_or_ahead() {
        let hub = EventHub::new();
        assert_eq!(hub.current_seq(), 0);
        assert!(matches!(
            hub.subscribe(None),
            ResumePlan::FullSnapshot { seq: 0, .. }
        ));

        for idx in 1..=5u64 {
            let seq = hub.publish_json("delta", |s| json!({ "seq": s, "n": idx }));
            assert_eq!(seq, idx);
        }

        // Caught-up client resumes cleanly with zero replay frames.
        match hub.subscribe(Some(5)) {
            ResumePlan::Replay {
                frames, last_seq, ..
            } => {
                assert!(frames.is_empty());
                assert_eq!(last_seq, 5);
            }
            ResumePlan::FullSnapshot { .. } => panic!("expected up-to-date replay"),
        }

        // Partial resume replays strictly frames after Last-Event-ID.
        match hub.subscribe(Some(2)) {
            ResumePlan::Replay {
                frames, last_seq, ..
            } => {
                let seqs: Vec<u64> = frames.iter().map(|f| f.seq).collect();
                assert_eq!(seqs, vec![3, 4, 5]);
                assert_eq!(last_seq, 5);
            }
            ResumePlan::FullSnapshot { .. } => panic!("expected ring replay"),
        }

        // Future Last-Event-ID (e.g. host restarted) forces full snapshot.
        assert!(matches!(
            hub.subscribe(Some(999)),
            ResumePlan::FullSnapshot { seq: 5, .. }
        ));

        // Evict early entries past EVENT_RING_CAPACITY.
        for _ in 0..(EVENT_RING_CAPACITY as u64 + 10) {
            hub.publish_json("delta", |s| json!({ "seq": s }));
        }
        assert!(matches!(
            hub.subscribe(Some(1)),
            ResumePlan::FullSnapshot { .. }
        ));
        let head = hub.current_seq();
        match hub.subscribe(Some(head - 3)) {
            ResumePlan::Replay { frames, .. } => {
                assert_eq!(frames.len(), 3);
                assert_eq!(frames[0].seq, head - 2);
                assert_eq!(frames[2].seq, head);
            }
            ResumePlan::FullSnapshot { .. } => panic!("expected tail replay"),
        }
    }
}
