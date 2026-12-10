//! The host serves one model at a time. A swap that is abandoned partway (a
//! cancelled subagent's) must never leave the parent talking to the wrong
//! model, even where nothing could await a swap back.
use crate::support;

use builder_core::{
    config::{Profile, SessionRuntimeConfig},
    domain::protocol::{Message, Role},
};
use builder_provider::{Endpoint, Provider};
use std::{sync::atomic::Ordering, time::Duration};
use support::{ServedGate, Shared};

struct Host {
    served: ServedGate,
    gate: Shared,
    endpoint: Endpoint,
}

impl Host {
    fn profile(&self, model: &str) -> Profile {
        Profile {
            base_url: self.served.url.clone(),
            model: model.into(),
            stream: false,
            ..Profile::default()
        }
    }

    async fn start(child_swap_reply: Duration) -> Self {
        let served = ServedGate::start(child_swap_reply).await;
        let endpoint = Endpoint::new(Profile {
            base_url: served.url.clone(),
            model: "parent".into(),
            stream: false,
            ..Profile::default()
        })
        .unwrap();
        Self {
            gate: served.gate.clone(),
            served,
            endpoint,
        }
    }

    /// One completion as the parent agent would send it.
    async fn parent_completion(&self) {
        self.completion("parent").await;
    }

    /// One completion for `model`, as an agent running it would send it.
    async fn completion(&self, model: &str) {
        let runtime = SessionRuntimeConfig::from_profile(&Profile {
            model: model.into(),
            stream: false,
            ..Profile::default()
        });
        self.endpoint
            .complete_with_runtime(
                &runtime,
                &[Message::text(Role::User, "hi")],
                &[],
                64,
                &mut |_| {},
            )
            .await
            .unwrap();
    }

    fn log(&self) -> Vec<String> {
        self.served.log()
    }
}

#[tokio::test]
async fn the_parents_next_request_switches_back_after_a_swap_was_cancelled() {
    let host = Host::start(Duration::from_secs(30)).await;

    // A child's swap is dropped after the host has started serving the child.
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        host.endpoint.switch_model("child"),
    )
    .await;
    assert!(cancelled.is_err(), "the swap should still be in flight");
    assert_eq!(*host.gate.active.lock().unwrap(), "child");

    host.parent_completion().await;

    assert_eq!(
        host.log().last().map(String::as_str),
        Some("completion:parent:on=parent"),
        "{:?}",
        host.log()
    );
    assert!(
        host.log().contains(&"switch:parent".to_owned()),
        "{:?}",
        host.log()
    );
}

#[tokio::test]
async fn a_swap_that_finished_costs_later_requests_nothing() {
    let host = Host::start(Duration::ZERO).await;

    assert!(host.endpoint.switch_model("child").await.unwrap());
    assert!(host.endpoint.switch_model("parent").await.unwrap());
    let before = host.log().len();
    host.parent_completion().await;
    host.parent_completion().await;

    assert_eq!(
        host.log()[before..],
        ["completion:parent:on=parent", "completion:parent:on=parent"],
        "no status probe or swap may precede a request once the host is known to be right"
    );
}

#[tokio::test]
async fn a_swap_to_the_model_the_endpoint_is_about_to_serve_leaves_nothing_to_confirm() {
    let host = Host::start(Duration::ZERO).await;
    // The gate has been seen, then answers `/gate/status` with 503.
    assert!(host.endpoint.gate_status().await.is_some());

    // As a profile transition does: swap the host first, reconfigure after.
    assert!(host.endpoint.switch_model("child").await.unwrap());
    host.endpoint
        .sync_runtime(&SessionRuntimeConfig::from_profile(&host.profile("child")));
    host.gate.status_down.store(true, Ordering::SeqCst);
    let before = host.log().len();

    host.completion("child").await;
    host.completion("child").await;

    assert_eq!(
        host.log()[before..],
        ["completion:child:on=child", "completion:child:on=child"],
        "a finished swap to the endpoint's new model must not make requests probe the gate"
    );
}

#[tokio::test]
async fn a_model_the_endpoint_is_given_lazily_is_not_swapped_to_by_the_endpoint() {
    let host = Host::start(Duration::ZERO).await;
    assert!(host.endpoint.gate_status().await.is_some());
    assert!(host.endpoint.switch_model("child").await.unwrap());

    // The user then chooses another model without loading it (`/model --lazy`):
    // the gate loads it when the request arrives, which is not a swap the
    // endpoint asks for.
    host.endpoint
        .sync_runtime(&SessionRuntimeConfig::from_profile(&host.profile("other")));
    host.gate.status_down.store(true, Ordering::SeqCst);
    let before = host.log().len();
    host.completion("other").await;

    assert_eq!(host.log()[before..], ["completion:other:on=child"]);
}

#[tokio::test]
async fn a_rebuilt_transport_forgets_where_the_old_host_was() {
    let mut host = Host::start(Duration::ZERO).await;
    // The old server was left on the child, and a gate was seen on it.
    assert!(host.endpoint.switch_model("child").await.unwrap());

    // A different request timeout forces a new transport.
    let moved = Profile {
        request_timeout_secs: 77,
        ..host.profile("parent")
    };
    assert!(!host.endpoint.can_reuse_transport(&moved));
    host.endpoint.switch_profile(&moved).await.unwrap();
    let before = host.log().len();

    host.gate.status_down.store(true, Ordering::SeqCst);
    host.parent_completion().await;

    assert_eq!(
        host.log()[before..],
        ["completion:parent:on=child"],
        "a new transport has seen no gate and has no swap to confirm"
    );
}

#[tokio::test]
async fn the_parents_next_request_switches_back_after_a_child_was_cancelled_mid_run() {
    let host = Host::start(Duration::ZERO).await;

    // The child's swap finished and the child is running when it is dropped:
    // nothing swaps back.
    assert!(host.endpoint.switch_model("child").await.unwrap());
    host.completion("child").await;
    host.completion("child").await;
    assert_eq!(*host.gate.active.lock().unwrap(), "child");

    host.parent_completion().await;

    assert_eq!(
        host.log().last().map(String::as_str),
        Some("completion:parent:on=parent"),
        "{:?}",
        host.log()
    );
    assert!(
        host.log().contains(&"switch:parent".to_owned()),
        "{:?}",
        host.log()
    );
}

#[tokio::test]
async fn a_gate_that_never_answered_status_does_not_fail_a_swap_or_request() {
    let host = Host::start(Duration::ZERO).await;
    host.gate.status_down.store(true, Ordering::SeqCst);

    // No gate has been seen on this transport, so a failed probe is no gate.
    assert!(!host.endpoint.switch_model("child").await.unwrap());
    host.parent_completion().await;
    host.parent_completion().await;
    let probes = host.log().iter().filter(|e| *e == "status").count();
    host.parent_completion().await;
    assert_eq!(
        host.log().iter().filter(|e| *e == "status").count(),
        probes,
        "a swap that moved nothing must not leave later requests probing: {:?}",
        host.log()
    );
}

#[tokio::test]
async fn a_gate_that_stops_answering_status_after_being_seen_fails_the_swap() {
    let host = Host::start(Duration::ZERO).await;
    assert!(host.endpoint.gate_status().await.is_some());
    host.gate.status_down.store(true, Ordering::SeqCst);

    let error = host.endpoint.switch_model("child").await.unwrap_err();

    assert!(
        format!("{error:#}").contains("did not report which model"),
        "{error:#}"
    );
}

#[tokio::test]
async fn a_swap_that_finds_the_host_already_serving_the_model_ends_the_doubt() {
    let host = Host::start(Duration::from_secs(30)).await;
    // A child's swap is dropped after the host started serving the child, so
    // where the host is stays unknown.
    let cancelled = tokio::time::timeout(
        Duration::from_millis(500),
        host.endpoint.switch_model("child"),
    )
    .await;
    assert!(cancelled.is_err());

    // The next request is for the child, which the host already serves.
    host.completion("child").await;
    let probes = host.log().iter().filter(|e| *e == "status").count();
    host.completion("child").await;
    host.completion("child").await;

    assert_eq!(
        host.log().iter().filter(|e| *e == "status").count(),
        probes,
        "a host found serving the model must not be asked again: {:?}",
        host.log()
    );
}

#[tokio::test]
async fn concurrent_swaps_run_one_after_the_other() {
    let host = Host::start(Duration::from_millis(300)).await;

    let (to_child, to_parent) = tokio::join!(
        host.endpoint.switch_model("child"),
        host.endpoint.switch_model("parent")
    );

    assert!(to_child.unwrap() && to_parent.unwrap());
    assert_eq!(
        host.log(),
        ["status", "switch:child", "status", "switch:parent"],
        "each swap reads the host and moves it before the next begins"
    );
}
