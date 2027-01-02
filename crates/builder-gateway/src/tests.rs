use super::*;
use axum::{
    body::Body,
    extract::State,
    http::{Request, StatusCode},
};
use builder_remote_protocol::{Credential, GatewayMessage, HostMessage, PROTOCOL_VERSION};
use futures_util::{SinkExt, StreamExt};
use reqwest::Client;
use serde_json::json;
use tokio_tungstenite::{connect_async, tungstenite::Message as ClientMessage};
use uuid::Uuid;

#[tokio::test]
async fn cancelled_proxy_releases_capacity_without_replaying_the_request() {
    let data = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    let shared = gateway.shared;
    let (outgoing, mut host) = mpsc::channel(MAX_PENDING_REQUESTS);
    let token_hash = security::hash(&security::secret());
    *shared.device.lock().unwrap() = Some(storage::DeviceRecord {
        version: 1,
        id: "device".into(),
        name: "test computer".into(),
        owner: "user".into(),
        token_hash: token_hash.clone(),
    });
    *shared.connection.lock().unwrap() = Some(Connection {
        generation: "connection".into(),
        device_id: "device".into(),
        owner: "user".into(),
        token_hash,
        outgoing,
        events: broadcast::channel(16).0,
        sse_subscribers: Arc::new(AtomicUsize::new(0)),
    });

    // More cancellations than the registry capacity must leave room for a
    // subsequent request. Each mutation reaches the host exactly once here;
    // cancelling the response does not authorize any replay.
    for _ in 0..=MAX_PENDING_REQUESTS {
        let request = Request::builder()
            .method("POST")
            .uri("/api/chats")
            .header("Remote-User", "user")
            .header("Origin", "https://buildog.example.com")
            .body(Body::from("{}"))
            .unwrap();
        let mut response = Box::pin(proxy::proxy(State(shared.clone()), request));
        let dispatched = tokio::select! {
            _ = &mut response => panic!("Proxy returned before the host responded"),
            message = host.recv() => message.unwrap(),
        };
        assert!(matches!(dispatched, GatewayMessage::Request { .. }));
        assert_eq!(shared.pending.lock().unwrap().len(), 1);
        drop(response);
        assert!(shared.pending.lock().unwrap().is_empty());
        assert!(
            host.try_recv().is_err(),
            "Cancellation must not replay a mutation"
        );
    }
}

async fn start() -> (tempfile::TempDir, String, tokio::task::JoinHandle<()>) {
    start_with(connection::HOST_LIMITS).await
}

async fn start_with(
    limits: connection::HostLimits,
) -> (tempfile::TempDir, String, tokio::task::JoinHandle<()>) {
    start_custom(limits, None, None, Vec::new()).await
}

async fn start_custom(
    limits: connection::HostLimits,
    proxy_secret: Option<String>,
    proxy_secret_header: Option<String>,
    trusted_proxies: Vec<String>,
) -> (tempfile::TempDir, String, tokio::task::JoinHandle<()>) {
    let data = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let mut gateway = Gateway::new(GatewayOptions {
        origin: origin.clone(),
        identity_header: Some("Remote-User".into()),
        proxy_secret,
        proxy_secret_header,
        trusted_proxies,
        data: data.path().into(),
    })
    .unwrap();
    Arc::get_mut(&mut gateway.shared).unwrap().host_limits = limits;
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            gateway
                .router()
                .into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
        .unwrap();
    });
    (data, origin, server)
}

async fn invitation(client: &Client, origin: &str) -> String {
    let value: serde_json::Value = client
        .post(format!("{origin}/api/gateway/invitations"))
        .header("Remote-User", "owner")
        .header("Origin", origin)
        .json(&json!({}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    value["command"]
        .as_str()
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .into()
}

#[tokio::test]
async fn pairing_relay_and_lost_mutation_fail_closed_without_replay() {
    let (_data, origin, server) = start().await;
    let client = Client::new();
    assert_eq!(
        client
            .get(format!("{origin}/api/gateway/status"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(format!("{origin}/api/gateway/invitations"))
            .header("Remote-User", "owner")
            .header("Origin", "https://attacker.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    let device_id = Uuid::new_v4().to_string();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: device_id.clone(),
            device_name: "test computer".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let ready: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    let GatewayMessage::Ready {
        device_token: Some(device_token),
        ..
    } = ready
    else {
        panic!("expected enrollment credential")
    };

    let request_client = client.clone();
    let request_origin = origin.clone();
    let browser = tokio::spawn(async move {
        request_client
            .post(format!("{request_origin}/api/run"))
            .header("Remote-User", "owner")
            .header("Origin", &request_origin)
            .json(&json!({"request_id":Uuid::new_v4().to_string()}))
            .send()
            .await
            .unwrap()
    });
    let request: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(matches!(request, GatewayMessage::Request { ref method, .. } if method == "POST"));
    drop(host);
    let failed = browser.await.unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    assert!(failed.text().await.unwrap().contains("inspect the chat"));

    let (mut reconnected, _) = connect_async(&socket_url).await.unwrap();
    reconnected
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Hello {
                protocol: PROTOCOL_VERSION,
                device_id,
                device_name: "test computer".into(),
                credential: Credential::Device {
                    token: device_token,
                },
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let ready = reconnected.next().await.unwrap().unwrap();
    assert!(matches!(
        serde_json::from_str::<GatewayMessage>(ready.into_text().unwrap().as_str()).unwrap(),
        GatewayMessage::Ready {
            device_token: None,
            ..
        }
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(150), reconnected.next())
            .await
            .is_err(),
        "The disconnected mutation must not be replayed"
    );

    let request_client = client.clone();
    let request_origin = origin.clone();
    let browser = tokio::spawn(async move {
        request_client
            .get(format!("{request_origin}/api/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
    });
    let request: GatewayMessage = serde_json::from_str(
        reconnected
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    let GatewayMessage::Request { request_id, .. } = request else {
        panic!("expected explicit read request")
    };
    reconnected
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Response {
                request_id,
                status: 200,
                body: json!({"workspace":"fixture"}).to_string(),
                content_type: None,
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    assert_eq!(browser.await.unwrap().status(), StatusCode::OK);
    server.abort();
}

async fn connected(client: &Client, origin: &str) -> bool {
    let status: serde_json::Value = client
        .get(format!("{origin}/api/gateway/status"))
        .header("Remote-User", "owner")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    status["connected"] == true
}

#[tokio::test]
async fn a_host_that_stops_answering_goes_offline_and_its_requests_fail_fast() {
    let (_data, origin, server) = start_with(connection::HostLimits {
        heartbeat: Duration::from_millis(100),
        silence: Duration::from_millis(400),
        write: Duration::from_secs(1),
    })
    .await;
    let client = Client::new();
    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: Uuid::new_v4().to_string(),
            device_name: "test computer".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    assert!(matches!(
        host.next().await.unwrap().unwrap(),
        ClientMessage::Text(_)
    ));
    assert!(connected(&client, &origin).await);

    // The host keeps its TCP connection open but stops reading, so the
    // gateway's pings go unanswered: the half-open link a NAT or tunnel
    // restart leaves behind.
    let started = std::time::Instant::now();
    while connected(&client, &origin).await {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "a silent host must be dropped after the silence limit"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let response = client
        .get(format!("{origin}/api/status"))
        .header("Remote-User", "owner")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    drop(host);
    server.abort();
}

#[test]
fn trusted_proxy_cidr_parsing_and_matching_cover_ipv4_ipv6_and_loopback() {
    use std::net::IpAddr;

    let nets = security::IpNet::parse_entries(&[
        "loopback".into(),
        "172.18.0.2, 10.20.0.0/16".into(),
        "fd00:1234::/32".into(),
    ])
    .unwrap();
    for allowed in [
        "127.0.0.1",
        "127.1.2.3",
        "::1",
        "::ffff:127.0.0.1",
        "172.18.0.2",
        "::ffff:172.18.0.2",
        "10.20.5.9",
        "fd00:1234::cafe",
    ] {
        let ip: IpAddr = allowed.parse().unwrap();
        assert!(
            nets.iter().any(|net| net.contains(ip)),
            "expected {allowed} to match trusted proxies"
        );
    }
    for denied in ["172.18.0.3", "10.21.0.1", "192.168.1.1", "fd00:9999::1"] {
        let ip: IpAddr = denied.parse().unwrap();
        assert!(
            !nets.iter().any(|net| net.contains(ip)),
            "expected {denied} to be rejected"
        );
    }
    for invalid in ["not-an-ip", "127.0.0.1/33", "::1/129", "10.0.0.1/abc"] {
        assert!(
            security::IpNet::parse_entries(&[invalid.into()]).is_err(),
            "expected {invalid:?} to fail parsing"
        );
    }
}

#[test]
fn gateway_warns_only_when_header_auth_has_neither_secret_nor_trusted_proxies() {
    let data = tempfile::tempdir().unwrap();
    let unhardened = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    assert!(
        unhardened
            .security_warning()
            .is_some_and(|w| w.contains("BUILDOG_GATEWAY_PROXY_SECRET")),
        "unhardened header auth must warn on startup"
    );

    let with_secret = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: Some("super-secret-proxy-token".into()),
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    assert!(with_secret.security_warning().is_none());

    let with_proxies = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: vec!["loopback".into()],
        data: data.path().into(),
    })
    .unwrap();
    assert!(with_proxies.security_warning().is_none());

    let local_none = Gateway::new(GatewayOptions {
        origin: "http://127.0.0.1:8080".into(),
        identity_header: None,
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    assert!(local_none.security_warning().is_none());

    assert!(
        Gateway::new(GatewayOptions {
            origin: "https://buildog.example.com".into(),
            identity_header: Some("Remote-User".into()),
            proxy_secret: Some("   ".into()),
            proxy_secret_header: None,
            trusted_proxies: Vec::new(),
            data: data.path().into(),
        })
        .is_err()
    );
    assert!(
        Gateway::new(GatewayOptions {
            origin: "https://buildog.example.com".into(),
            identity_header: Some("Remote-User".into()),
            proxy_secret: Some("valid-proxy-secret-value".into()),
            proxy_secret_header: Some("bad header name".into()),
            trusted_proxies: Vec::new(),
            data: data.path().into(),
        })
        .is_err()
    );
}

#[test]
fn proxy_secret_must_be_long_enough_and_free_of_edge_whitespace() {
    let data = tempfile::tempdir().unwrap();
    let build = |secret: &str| {
        Gateway::new(GatewayOptions {
            origin: "https://buildog.example.com".into(),
            identity_header: Some("Remote-User".into()),
            proxy_secret: Some(secret.into()),
            proxy_secret_header: None,
            trusted_proxies: Vec::new(),
            data: data.path().into(),
        })
    };
    assert!(build("exactly-16-bytes").is_ok());
    for (secret, why) in [
        ("short-secret", "shorter than 16 bytes"),
        (" leading-whitespace-secret", "leading whitespace"),
        ("trailing-whitespace-secret\n", "trailing whitespace"),
    ] {
        assert!(build(secret).is_err(), "{why}");
    }
}

#[tokio::test]
async fn proxy_secret_fails_closed_on_missing_or_mismatched_header_and_allows_exact_match() {
    let (_data, origin, server) = start_custom(
        connection::HOST_LIMITS,
        Some("shared-proxy-secret-value".into()),
        Some("X-Custom-Proxy-Secret".into()),
        Vec::new(),
    )
    .await;
    let client = Client::new();

    // Missing secret is rejected with 403 even with a spoofed Remote-User header.
    assert_eq!(
        client
            .get(format!("{origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // Wrong secret is rejected with 403.
    assert_eq!(
        client
            .post(format!("{origin}/api/gateway/invitations"))
            .header("Remote-User", "owner")
            .header("Origin", &origin)
            .header("X-Custom-Proxy-Secret", "wrong-secret")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // Relayed /api/* requests also fail closed without the proxy secret.
    assert_eq!(
        client
            .get(format!("{origin}/api/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // /healthz stays accessible for container health checks without proxy auth.
    assert_eq!(
        client
            .get(format!("{origin}/healthz"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Matching secret + Remote-User succeeds for status and invitation creation.
    assert_eq!(
        client
            .get(format!("{origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .header("X-Custom-Proxy-Secret", "shared-proxy-secret-value")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(format!("{origin}/api/gateway/invitations"))
            .header("Remote-User", "owner")
            .header("Origin", &origin)
            .header("X-Custom-Proxy-Secret", "shared-proxy-secret-value")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    // Matching secret without Remote-User still returns 401.
    assert_eq!(
        client
            .get(format!("{origin}/api/gateway/status"))
            .header("X-Custom-Proxy-Secret", "shared-proxy-secret-value")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    server.abort();
}

#[tokio::test]
async fn trusted_proxy_allowlist_enforces_peer_ip_and_fails_closed_without_connect_info() {
    // Allowlist that excludes loopback (127.0.0.1) rejects local requests with 403.
    let (_data, denied_origin, denied_server) = start_custom(
        connection::HOST_LIMITS,
        None,
        None,
        vec!["10.200.0.0/16".into()],
    )
    .await;
    let client = Client::new();
    assert_eq!(
        client
            .get(format!("{denied_origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    denied_server.abort();

    // Allowlist including loopback AND a shared secret enforces BOTH.
    let (_data, allowed_origin, allowed_server) = start_custom(
        connection::HOST_LIMITS,
        Some("both-required-secret".into()),
        None,
        vec!["loopback".into()],
    )
    .await;
    assert_eq!(
        client
            .get(format!("{allowed_origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .get(format!("{allowed_origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .header("X-Buildog-Proxy-Secret", "both-required-secret")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    allowed_server.abort();

    // Direct in-process invocation without ConnectInfo fails closed when trusted_proxies is set.
    let data = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: vec!["loopback".into()],
        data: data.path().into(),
    })
    .unwrap();
    let request = Request::builder()
        .method("GET")
        .uri("/api/status")
        .header("Remote-User", "owner")
        .body(Body::empty())
        .unwrap();
    let response = proxy::proxy(State(gateway.shared), request).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn repairing_revokes_prior_device_code_replay_and_mismatched_connection() {
    let (_data, origin, server) = start().await;
    let client = Client::new();
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";

    // Pair Device A with Code 1.
    let code_a = invitation(&client, &origin).await;
    let device_a = Uuid::new_v4().to_string();
    let (mut host_a, _) = connect_async(&socket_url).await.unwrap();
    host_a
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Hello {
                protocol: PROTOCOL_VERSION,
                device_id: device_a.clone(),
                device_name: "device A".into(),
                credential: Credential::Enroll {
                    code: code_a.clone(),
                },
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let ready_a: GatewayMessage = serde_json::from_str(
        host_a
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    let GatewayMessage::Ready {
        device_token: Some(token_a),
        ..
    } = ready_a
    else {
        panic!("expected enrollment for device A")
    };
    assert!(connected(&client, &origin).await);

    // Pair Device B with Code 2.
    let code_b = invitation(&client, &origin).await;
    let device_b = Uuid::new_v4().to_string();
    let (mut host_b, _) = connect_async(&socket_url).await.unwrap();
    host_b
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Hello {
                protocol: PROTOCOL_VERSION,
                device_id: device_b.clone(),
                device_name: "device B".into(),
                credential: Credential::Enroll { code: code_b },
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let ready_b: GatewayMessage = serde_json::from_str(
        host_b
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(matches!(
        ready_b,
        GatewayMessage::Ready {
            device_token: Some(_),
            ..
        }
    ));

    // Device A cannot replay its original pairing code OR its revoked token.
    for credential in [
        Credential::Enroll { code: code_a },
        Credential::Device { token: token_a },
    ] {
        let (mut replay, _) = connect_async(&socket_url).await.unwrap();
        replay
            .send(ClientMessage::Text(
                serde_json::to_string(&HostMessage::Hello {
                    protocol: PROTOCOL_VERSION,
                    device_id: device_a.clone(),
                    device_name: "device A".into(),
                    credential,
                })
                .unwrap()
                .into(),
            ))
            .await
            .unwrap();
        let reply: GatewayMessage = serde_json::from_str(
            replay
                .next()
                .await
                .unwrap()
                .unwrap()
                .into_text()
                .unwrap()
                .as_str(),
        )
        .unwrap();
        assert!(
            matches!(reply, GatewayMessage::Error { .. }),
            "revoked device must be rejected, got {reply:?}"
        );
    }

    drop(host_a);
    drop(host_b);
    server.abort();
}

#[tokio::test]
async fn proxy_rejects_connection_whose_device_id_does_not_match_enrolled_device() {
    let data = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    let shared = gateway.shared;
    let (outgoing, _host) = mpsc::channel(MAX_PENDING_REQUESTS);
    let token_hash = security::hash(&security::secret());
    *shared.device.lock().unwrap() = Some(storage::DeviceRecord {
        version: 1,
        id: "device-b".into(),
        name: "current".into(),
        owner: "user".into(),
        token_hash: token_hash.clone(),
    });
    *shared.connection.lock().unwrap() = Some(Connection {
        generation: "stale-gen".into(),
        device_id: "device-a".into(),
        owner: "user".into(),
        token_hash: token_hash.clone(),
        outgoing,
        events: broadcast::channel(16).0,
        sse_subscribers: Arc::new(AtomicUsize::new(0)),
    });
    let request = Request::builder()
        .method("GET")
        .uri("/api/status")
        .header("Remote-User", "user")
        .body(Body::empty())
        .unwrap();
    let response = proxy::proxy(State(shared.clone()), request).await;
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Same `device_id` with a rotated/stale `token_hash` is also rejected by both
    // `proxy` and `gateway_status`.
    let (outgoing_rotated, _host_rotated) = mpsc::channel(MAX_PENDING_REQUESTS);
    *shared.connection.lock().unwrap() = Some(Connection {
        generation: "rotated-gen".into(),
        device_id: "device-b".into(),
        owner: "user".into(),
        token_hash: security::hash(&security::secret()),
        outgoing: outgoing_rotated,
        events: broadcast::channel(16).0,
        sse_subscribers: Arc::new(AtomicUsize::new(0)),
    });
    let request = Request::builder()
        .method("GET")
        .uri("/api/status")
        .header("Remote-User", "user")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        proxy::proxy(State(shared.clone()), request).await.status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let mut headers = axum::http::HeaderMap::new();
    headers.insert("Remote-User", "user".parse().unwrap());
    let status_resp =
        pairing::gateway_status(State(shared), headers, axum::http::Extensions::new()).await;
    let body = axum::body::to_bytes(status_resp.into_body(), 16 * 1024)
        .await
        .unwrap();
    let status_json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(status_json["connected"], false);
}

#[tokio::test]
async fn install_connection_fails_only_older_generations_and_keeps_active_generation() {
    let data = tempfile::tempdir().unwrap();
    let gateway = Gateway::new(GatewayOptions {
        origin: "https://buildog.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    let shared = gateway.shared;
    let token_hash = security::hash(&security::secret());
    *shared.device.lock().unwrap() = Some(storage::DeviceRecord {
        version: 1,
        id: "dev".into(),
        name: "current".into(),
        owner: "owner".into(),
        token_hash: token_hash.clone(),
    });
    let (tx1, _rx1) = mpsc::channel(1);
    let (tx2, _rx2) = mpsc::channel(1);
    let (tx_stale, _rx_stale) = mpsc::channel(1);
    let (reply_old, mut rx_old) = oneshot::channel();
    let (reply_new, mut rx_new) = oneshot::channel();
    assert!(connection::install_connection(
        &shared,
        Connection {
            generation: "gen-1".into(),
            device_id: "dev".into(),
            owner: "owner".into(),
            token_hash: token_hash.clone(),
            outgoing: tx1,
            events: broadcast::channel(16).0,
            sse_subscribers: Arc::new(AtomicUsize::new(0)),
        },
    ));
    shared.pending.lock().unwrap().insert(
        "req-old".into(),
        PendingRequest {
            generation: "gen-1".into(),
            reply: reply_old,
        },
    );
    shared.pending.lock().unwrap().insert(
        "req-new".into(),
        PendingRequest {
            generation: "gen-2".into(),
            reply: reply_new,
        },
    );
    assert!(connection::install_connection(
        &shared,
        Connection {
            generation: "gen-2".into(),
            device_id: "dev".into(),
            owner: "owner".into(),
            token_hash: token_hash.clone(),
            outgoing: tx2,
            events: broadcast::channel(16).0,
            sse_subscribers: Arc::new(AtomicUsize::new(0)),
        },
    ));
    // A stale host with a rotated token hash or different device_id is refused
    // and cannot displace gen-2 or fail its pending requests.
    assert!(!connection::install_connection(
        &shared,
        Connection {
            generation: "gen-stale".into(),
            device_id: "dev".into(),
            owner: "owner".into(),
            token_hash: security::hash(&security::secret()),
            outgoing: tx_stale,
            events: broadcast::channel(16).0,
            sse_subscribers: Arc::new(AtomicUsize::new(0)),
        },
    ));
    assert!(rx_old.try_recv().is_err());
    assert!(shared.pending.lock().unwrap().contains_key("req-new"));
    assert!(!shared.pending.lock().unwrap().contains_key("req-old"));
    assert_eq!(
        shared
            .connection
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .generation,
        "gen-2"
    );
    // Receiver for req-new is still open (its sender was retained).
    assert!(matches!(
        rx_new.try_recv(),
        Err(oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn pre_pairing_invitation_from_another_owner_cannot_hijack_gateway_after_enrollment() {
    let (_data, origin, server) = start().await;
    let client = Client::new();
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";

    let mint = |user: &str| {
        let client = client.clone();
        let origin = origin.clone();
        let user = user.to_owned();
        async move {
            let value: serde_json::Value = client
                .post(format!("{origin}/api/gateway/invitations"))
                .header("Remote-User", user)
                .header("Origin", &origin)
                .json(&json!({}))
                .send()
                .await
                .unwrap()
                .json()
                .await
                .unwrap();
            value["command"]
                .as_str()
                .unwrap()
                .split_whitespace()
                .last()
                .unwrap()
                .to_owned()
        }
    };

    // Before pairing, both Alice and Bob mint invitations.
    let code_alice = mint("alice").await;
    let code_bob = mint("bob").await;

    // Alice enrolls first and claims the gateway.
    let device_alice = Uuid::new_v4().to_string();
    let (mut host_alice, _) = connect_async(&socket_url).await.unwrap();
    host_alice
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Hello {
                protocol: PROTOCOL_VERSION,
                device_id: device_alice.clone(),
                device_name: "alice host".into(),
                credential: Credential::Enroll { code: code_alice },
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let ready: GatewayMessage = serde_json::from_str(
        host_alice
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(matches!(
        ready,
        GatewayMessage::Ready {
            device_token: Some(_),
            ..
        }
    ));

    // Bob's pre-pairing invitation can no longer enroll or hijack the gateway.
    let (mut host_bob, _) = connect_async(&socket_url).await.unwrap();
    host_bob
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Hello {
                protocol: PROTOCOL_VERSION,
                device_id: Uuid::new_v4().to_string(),
                device_name: "bob host".into(),
                credential: Credential::Enroll { code: code_bob },
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let reply: GatewayMessage = serde_json::from_str(
        host_bob
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(
        matches!(reply, GatewayMessage::Error { .. }),
        "cross-owner pre-pairing code must be rejected, got {reply:?}"
    );

    // Same-device token rotation: Alice mints a new code and re-enrolls the
    // same `device_id`; her old token is immediately rejected and her old
    // connection is evicted.
    let code_rotate = mint("alice").await;
    let (mut host_rotated, _) = connect_async(&socket_url).await.unwrap();
    host_rotated
        .send(ClientMessage::Text(
            serde_json::to_string(&HostMessage::Hello {
                protocol: PROTOCOL_VERSION,
                device_id: device_alice,
                device_name: "alice host".into(),
                credential: Credential::Enroll { code: code_rotate },
            })
            .unwrap()
            .into(),
        ))
        .await
        .unwrap();
    let rotated_ready: GatewayMessage = serde_json::from_str(
        host_rotated
            .next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(matches!(
        rotated_ready,
        GatewayMessage::Ready {
            device_token: Some(_),
            ..
        }
    ));

    drop(host_alice);
    drop(host_bob);
    drop(host_rotated);
    server.abort();
}

#[tokio::test]
async fn silent_connections_give_way_to_newer_ones_and_are_bounded() {
    let (_data, origin, server) = start().await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let mut held = Vec::new();
    for _ in 0..MAX_PREAUTH_CONNECTIONS {
        let (ws, _) = connect_async(&socket_url).await.unwrap();
        held.push(ws);
    }
    // One more is heard: it gets an answer to what it says, and the oldest of
    // the silent ones is closed for it.
    let (mut newest, _) = connect_async(&socket_url).await.unwrap();
    newest
        .send(tokio_tungstenite::tungstenite::Message::Text(
            "not a hello".into(),
        ))
        .await
        .unwrap();
    let answer = newest.next().await.unwrap().unwrap().into_text().unwrap();
    assert!(answer.contains("Expected a Buildog host hello"), "{answer}");
    let closed = tokio::time::timeout(Duration::from_secs(5), held[0].next())
        .await
        .expect("the oldest silent connection was kept");
    assert!(!matches!(closed, Some(Ok(_))), "{closed:?}");
    // The others still wait.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), held[1].next())
            .await
            .is_err()
    );
    drop(held);
    server.abort();
}

#[tokio::test]
async fn duplicate_auth_secret_or_origin_headers_are_rejected() {
    let (_data, origin, server) = start_custom(
        connection::HOST_LIMITS,
        Some("shared-proxy-secret-value".into()),
        None,
        Vec::new(),
    )
    .await;
    let client = Client::new();

    // Duplicate proxy secret header is rejected with 403.
    assert_eq!(
        client
            .get(format!("{origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .header("X-Buildog-Proxy-Secret", "shared-proxy-secret-value")
            .header("X-Buildog-Proxy-Secret", "shared-proxy-secret-value")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    // Duplicate identity header is rejected with 400.
    assert_eq!(
        client
            .get(format!("{origin}/api/gateway/status"))
            .header("Remote-User", "owner")
            .header("Remote-User", "attacker")
            .header("X-Buildog-Proxy-Secret", "shared-proxy-secret-value")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Duplicate Origin header is rejected with 403.
    assert_eq!(
        client
            .post(format!("{origin}/api/gateway/invitations"))
            .header("Remote-User", "owner")
            .header("X-Buildog-Proxy-Secret", "shared-proxy-secret-value")
            .header("Origin", &origin)
            .header("Origin", "https://attacker.example")
            .json(&json!({}))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    server.abort();
}

#[tokio::test]
async fn mcp_apps_frame_uses_html_content_type_and_isolated_csp_while_main_page_stays_locked() {
    let (_data, origin, server) = start().await;
    let client = Client::new();

    // Main page keeps x-frame-options: DENY, frame-ancestors 'none', and adds frame-src 'self'.
    let index = client
        .get(&origin)
        .header("Remote-User", "owner")
        .send()
        .await
        .unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(index.headers()["x-frame-options"], "DENY");
    let main_csp = index.headers()["content-security-policy"].to_str().unwrap();
    assert!(main_csp.contains("frame-ancestors 'none'"), "{main_csp}");
    assert!(main_csp.contains("frame-src 'self'"), "{main_csp}");

    // Connect a mock host so the gateway proxies /api/mcp/apps/frame cleanly.
    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: Uuid::new_v4().to_string(),
            device_name: "test computer".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = host.next().await.unwrap().unwrap();

    let req_client = client.clone();
    let req_origin = origin.clone();
    let browser = tokio::spawn(async move {
        req_client
            .get(format!("{req_origin}/api/mcp/apps/frame"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
    });
    let req: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    let GatewayMessage::Request {
        request_id, path, ..
    } = req
    else {
        panic!("expected gateway request");
    };
    assert_eq!(path, "/api/mcp/apps/frame");
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Response {
            request_id,
            status: 200,
            body: "<!doctype html><html><body>frame</body></html>".into(),
            content_type: Some("text/html; charset=utf-8".into()),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let frame = browser.await.unwrap();
    assert_eq!(frame.status(), StatusCode::OK);
    assert_eq!(frame.headers()["content-type"], "text/html; charset=utf-8");
    assert!(
        !frame.headers().contains_key("x-frame-options"),
        "frame must omit x-frame-options: DENY"
    );
    let frame_csp = frame.headers()["content-security-policy"].to_str().unwrap();
    assert!(frame_csp.contains("frame-ancestors 'self'"), "{frame_csp}");
    assert!(frame_csp.contains("default-src 'none'"), "{frame_csp}");
    assert!(frame_csp.contains("form-action 'none'"), "{frame_csp}");

    drop(host);
    server.abort();
}

#[tokio::test]
async fn gateway_ignores_additive_host_frames_and_matches_host_security_headers() {
    let (_data, origin, server) = start().await;
    let client = Client::new();

    // Non-MCP-frame responses must emit Permissions-Policy and COOP matching the direct host.
    let page = client.get(&origin).send().await.unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    assert_eq!(page.headers()["cross-origin-opener-policy"], "same-origin");
    assert_eq!(page.headers()["x-frame-options"], "DENY");
    assert!(
        page.headers()["permissions-policy"]
            .to_str()
            .unwrap()
            .contains("camera=()"),
        "gateway must emit permissions-policy"
    );

    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: Uuid::new_v4().to_string(),
            device_name: "test computer".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = host.next().await.unwrap().unwrap();

    // Send an unknown additive JSON frame; the gateway must ignore it without dropping the link.
    host.send(ClientMessage::Text(
        r#"{"type":"future_telemetry","seq":42}"#.into(),
    ))
    .await
    .unwrap();

    // A subsequent relayed request must still succeed and preserve custom content_type.
    let req_client = client.clone();
    let req_origin = origin.clone();
    let browser = tokio::spawn(async move {
        req_client
            .get(format!("{req_origin}/api/custom-text"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
    });
    let req: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    let GatewayMessage::Request { request_id, .. } = req else {
        panic!("expected gateway request after additive frame");
    };
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Response {
            request_id,
            status: 200,
            body: "plain payload".into(),
            content_type: Some("text/plain; charset=utf-8".into()),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let resp = browser.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["content-type"], "text/plain; charset=utf-8");
    assert_eq!(resp.text().await.unwrap(), "plain payload");

    // A response the gateway cannot read fails its request at once.
    let browser = tokio::spawn(async move {
        client
            .get(format!("{origin}/api/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
    });
    let asked = host.next().await.unwrap().unwrap().into_text().unwrap();
    let GatewayMessage::Request { request_id, .. } = serde_json::from_str(&asked).unwrap() else {
        panic!("expected a relayed request");
    };
    let unread = serde_json::json!({
        "type": "response", "request_id": request_id, "status": 200, "body": "{}", "later": 1,
    });
    host.send(ClientMessage::Text(unread.to_string().into()))
        .await
        .unwrap();
    let resp = tokio::time::timeout(std::time::Duration::from_secs(5), browser)
        .await
        .expect("an unreadable response must not leave its request waiting")
        .unwrap();
    assert!(resp.status().is_server_error(), "{}", resp.status());

    drop(host);
    server.abort();
}

#[test]
fn gateway_proxy_content_type_allowlist_and_legacy_frame_fallback() {
    // Legacy host omitting content_type on 200 OK /api/mcp/apps/frame gets HTML.
    assert_eq!(
        proxy::resolve_content_type(true, StatusCode::OK, None),
        "text/html; charset=utf-8"
    );
    // Non-200 /api/mcp/apps/frame falls back to JSON even if host sends text/html.
    assert_eq!(
        proxy::resolve_content_type(
            true,
            StatusCode::NOT_FOUND,
            Some("text/html; charset=utf-8")
        ),
        "application/json; charset=utf-8"
    );
    // Non-frame /api/* endpoints reject text/html and SVG spoofing, falling back to JSON.
    for spoofed in [
        "text/html",
        "text/html; charset=utf-8",
        "image/svg+xml",
        "application/javascript",
        "application/json; charset=utf-16",
    ] {
        assert_eq!(
            proxy::resolve_content_type(false, StatusCode::OK, Some(spoofed)),
            "application/json; charset=utf-8",
            "spoofed content-type {spoofed} must fall back to JSON"
        );
    }
    // Plain text and JSON remain allowed on non-frame endpoints.
    assert_eq!(
        proxy::resolve_content_type(false, StatusCode::OK, Some("text/plain; charset=utf-8")),
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        proxy::resolve_content_type(false, StatusCode::OK, Some("application/json")),
        "application/json; charset=utf-8"
    );
}

#[tokio::test]
async fn gateway_relay_enforces_content_type_allowlist_and_legacy_frame_fallback_end_to_end() {
    let (_data, origin, server) = start().await;
    let client = Client::new();
    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: Uuid::new_v4().to_string(),
            device_name: "legacy host".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = host.next().await.unwrap().unwrap();

    // 1. Legacy host sends content_type: None on GET /api/mcp/apps/frame -> gets text/html.
    let req_client = client.clone();
    let req_origin = origin.clone();
    let frame_req = tokio::spawn(async move {
        req_client
            .get(format!("{req_origin}/api/mcp/apps/frame"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
    });
    let GatewayMessage::Request { request_id, .. } = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap() else {
        panic!("expected frame request");
    };
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Response {
            request_id,
            status: 200,
            body: "<!doctype html><html></html>".into(),
            content_type: None,
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let frame_resp = frame_req.await.unwrap();
    assert_eq!(frame_resp.status(), StatusCode::OK);
    assert_eq!(
        frame_resp.headers()["content-type"],
        "text/html; charset=utf-8"
    );

    // 2. Host attempting to spoof text/html on a non-frame endpoint is forced to application/json.
    let req_client = client.clone();
    let req_origin = origin.clone();
    let spoof_req = tokio::spawn(async move {
        req_client
            .get(format!("{req_origin}/api/status"))
            .header("Remote-User", "owner")
            .send()
            .await
            .unwrap()
    });
    let GatewayMessage::Request { request_id, .. } = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap() else {
        panic!("expected status request");
    };
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Response {
            request_id,
            status: 200,
            body: "<script>alert(1)</script>".into(),
            content_type: Some("text/html; charset=utf-8".into()),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let spoof_resp = spoof_req.await.unwrap();
    assert_eq!(spoof_resp.status(), StatusCode::OK);
    assert_eq!(
        spoof_resp.headers()["content-type"],
        "application/json; charset=utf-8"
    );

    drop(host);
    server.abort();
}

#[tokio::test]
async fn post_api_run_accepts_bodies_over_128k_while_other_routes_enforce_128k() {
    let (_data, origin, server) = start().await;
    let client = Client::new();
    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: Uuid::new_v4().to_string(),
            device_name: "image host".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = host.next().await.unwrap().unwrap();

    // 1. POST /api/run with a >128 KiB payload (simulating an inline base64 image) succeeds.
    let large_payload = json!({
        "request_id": Uuid::new_v4().to_string(),
        "operation": {"action": "message", "prompt": "Describe this image"},
        "inline_images": [{"name": "shot.png", "data": "A".repeat(256 * 1024)}]
    })
    .to_string();
    assert!(large_payload.len() > MAX_REQUEST_BODY);

    let req_client = client.clone();
    let req_origin = origin.clone();
    let run_body = large_payload.clone();
    let run_req = tokio::spawn(async move {
        req_client
            .post(format!("{req_origin}/api/run"))
            .header("Remote-User", "owner")
            .header("Origin", &req_origin)
            .header("Content-Type", "application/json")
            .body(run_body)
            .send()
            .await
            .unwrap()
    });
    let GatewayMessage::Request {
        request_id,
        method,
        path,
        body,
    } = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap()
    else {
        panic!("expected relayed POST /api/run request");
    };
    assert_eq!(method, "POST");
    assert_eq!(path, "/api/run");
    assert_eq!(body.len(), large_payload.len());
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Response {
            request_id,
            status: 202,
            body: r#"{"run_id":"r1","session":"s1"}"#.into(),
            content_type: Some("application/json; charset=utf-8".into()),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let run_resp = run_req.await.unwrap();
    assert_eq!(run_resp.status(), StatusCode::ACCEPTED);

    // 2. Other routes (e.g. POST /api/pause) still enforce the 128 KiB limit with 413.
    let pause_resp = client
        .post(format!("{origin}/api/pause"))
        .header("Remote-User", "owner")
        .header("Origin", &origin)
        .header("Content-Type", "application/json")
        .body(large_payload)
        .send()
        .await
        .unwrap();
    assert_eq!(pause_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 3. Adversarial control-character body on POST /api/run whose JSON wire encoding
    //    exceeds MAX_WIRE_MESSAGE is rejected with 413 without dropping the host link.
    let escaping_bomb = "\u{0001}".repeat(3 * 1024 * 1024);
    let bomb_resp = client
        .post(format!("{origin}/api/run"))
        .header("Remote-User", "owner")
        .header("Origin", &origin)
        .header("Content-Type", "application/json")
        .body(escaping_bomb)
        .send()
        .await
        .unwrap();
    assert_eq!(bomb_resp.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Confirm the host WebSocket is still alive after rejecting the wire-limit bomb.
    let status = client
        .get(format!("{origin}/api/gateway/status"))
        .header("Remote-User", "owner")
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap();
    assert_eq!(status["connected"], true);

    drop(host);
    server.abort();
}

#[tokio::test]
async fn gateway_get_requests_reject_foreign_and_duplicate_origin_headers() {
    let (_data, origin, server) = start().await;
    let client = Client::new();

    for path in ["/api/gateway/status", "/api/status"] {
        // Matching Origin on GET is allowed (gateway/status returns 200; /api/status returns 503 offline).
        let ok = client
            .get(format!("{origin}{path}"))
            .header("Remote-User", "owner")
            .header("Origin", &origin)
            .send()
            .await
            .unwrap();
        assert_ne!(
            ok.status(),
            StatusCode::FORBIDDEN,
            "matching origin on GET {path} must not be forbidden"
        );

        // Foreign Origin on GET is rejected with 403.
        let foreign = client
            .get(format!("{origin}{path}"))
            .header("Remote-User", "owner")
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(
            foreign.status(),
            StatusCode::FORBIDDEN,
            "foreign origin on GET {path} must be 403"
        );

        // Duplicate Origin headers on GET are rejected with 403 even if the first matches.
        let dup = client
            .get(format!("{origin}{path}"))
            .header("Remote-User", "owner")
            .header("Origin", &origin)
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(
            dup.status(),
            StatusCode::FORBIDDEN,
            "duplicate origin on GET {path} must be 403"
        );
    }

    server.abort();
}

#[tokio::test]
async fn gateway_serves_web_assets_with_etag_304_gzip_and_cache_policy() {
    let (_data, origin, server) = start().await;
    let client = Client::new();

    let index = client.get(&origin).send().await.unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    assert_eq!(index.headers()["cache-control"], "no-store");
    let etag = index.headers()["etag"].to_str().unwrap().to_owned();
    assert!(etag.starts_with('"') && etag.ends_with('"'));

    let not_modified = client
        .get(&origin)
        .header("if-none-match", &etag)
        .send()
        .await
        .unwrap();
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(not_modified.headers()["cache-control"], "no-store");

    let js_gz = client
        .get(format!("{origin}/js/app.js"))
        .header("accept-encoding", "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(js_gz.status(), StatusCode::OK);
    assert_eq!(js_gz.headers()["content-encoding"], "gzip");
    assert_eq!(js_gz.headers()["vary"], "accept-encoding");
    let compressed = js_gz.bytes().await.unwrap();
    assert_eq!(&compressed[..3], &[0x1f, 0x8b, 0x08]);

    server.abort();
}

#[tokio::test]
async fn gateway_relays_live_sse_events_and_falls_back_501_for_legacy_hosts() {
    let (_data, origin, server) = start().await;
    let client = Client::new();
    let code = invitation(&client, &origin).await;
    let socket_url = origin.replace("http://", "ws://") + "/api/gateway/connect";
    let (mut host, _) = connect_async(&socket_url).await.unwrap();
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Hello {
            protocol: PROTOCOL_VERSION,
            device_id: Uuid::new_v4().to_string(),
            device_name: "stream host".into(),
            credential: Credential::Enroll { code },
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let _ = host.next().await.unwrap().unwrap();

    // 1. Live streaming host answers EventSubscribe with status + delta frames.
    let sse_client = client.clone();
    let sse_origin = origin.clone();
    let browser = tokio::spawn(async move {
        sse_client
            .get(format!("{sse_origin}/api/events"))
            .header("Remote-User", "owner")
            .header("Last-Event-ID", "10")
            .send()
            .await
            .unwrap()
    });
    let sub: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(matches!(
        sub,
        GatewayMessage::EventSubscribe {
            last_event_id: Some(ref id),
        } if id == "10"
    ));
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Event {
            id: Some("11".into()),
            event: "delta".into(),
            data: r#"{"seq":11,"field":"preview","append":"hi"}"#.into(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();

    let mut resp = browser.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()["x-accel-buffering"], "no");
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    let chunk = tokio::time::timeout(Duration::from_secs(2), resp.chunk())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&chunk);
    assert!(text.contains("event: delta"), "{text}");
    assert!(text.contains("id: 11"), "{text}");
    assert!(text.contains("\"append\":\"hi\""), "{text}");

    // Dropping the last browser SSE client sends EventUnsubscribe to the host.
    drop(resp);
    let unsub: GatewayMessage = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(Ok(ClientMessage::Text(text))) = host.next().await {
                break serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(unsub, GatewayMessage::EventUnsubscribe));

    // 2. Multi-tab join: a second subscriber joining an active stream sends
    //    `last_event_id: None` so existing tabs stay in sync and unsubscribe
    //    fires only after the last tab disconnects.
    let tab1_req = tokio::spawn({
        let client = client.clone();
        let origin = origin.clone();
        async move {
            client
                .get(format!("{origin}/api/events"))
                .header("Remote-User", "owner")
                .header("Last-Event-ID", "10")
                .send()
                .await
                .unwrap()
        }
    });
    let sub1: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(matches!(
        sub1,
        GatewayMessage::EventSubscribe {
            last_event_id: Some(ref id),
        } if id == "10"
    ));
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Event {
            id: Some("11".into()),
            event: "status".into(),
            data: r#"{"workspace":"w"}"#.into(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut tab1 = tab1_req.await.unwrap();
    assert_eq!(tab1.status(), StatusCode::OK);
    let _ = tab1.chunk().await.unwrap().unwrap();

    let tab2_req = tokio::spawn({
        let client = client.clone();
        let origin = origin.clone();
        async move {
            client
                .get(format!("{origin}/api/events"))
                .header("Remote-User", "owner")
                .header("Last-Event-ID", "99")
                .send()
                .await
                .unwrap()
        }
    });
    let sub2: GatewayMessage = serde_json::from_str(
        host.next()
            .await
            .unwrap()
            .unwrap()
            .into_text()
            .unwrap()
            .as_str(),
    )
    .unwrap();
    assert!(
        matches!(
            sub2,
            GatewayMessage::EventSubscribe {
                last_event_id: None
            }
        ),
        "second subscriber must request full status resync, got {sub2:?}"
    );
    host.send(ClientMessage::Text(
        serde_json::to_string(&HostMessage::Event {
            id: Some("12".into()),
            event: "status".into(),
            data: r#"{"workspace":"w","synced":true}"#.into(),
        })
        .unwrap()
        .into(),
    ))
    .await
    .unwrap();
    let mut tab2 = tab2_req.await.unwrap();
    assert_eq!(tab2.status(), StatusCode::OK);
    let tab1_sync = String::from_utf8_lossy(&tab1.chunk().await.unwrap().unwrap()).into_owned();
    let tab2_sync = String::from_utf8_lossy(&tab2.chunk().await.unwrap().unwrap()).into_owned();
    assert!(tab1_sync.contains("\"synced\":true"), "{tab1_sync}");
    assert!(tab2_sync.contains("\"synced\":true"), "{tab2_sync}");

    // Dropping Tab 1 while Tab 2 remains open must NOT unsubscribe the host.
    drop(tab1);
    assert!(
        tokio::time::timeout(Duration::from_millis(120), host.next())
            .await
            .is_err(),
        "must not send EventUnsubscribe while another subscriber is still connected"
    );
    // Dropping Tab 2 (the last subscriber) sends EventUnsubscribe.
    drop(tab2);
    let final_unsub: GatewayMessage = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(Ok(ClientMessage::Text(text))) = host.next().await {
                break serde_json::from_str(&text).unwrap();
            }
        }
    })
    .await
    .unwrap();
    assert!(matches!(final_unsub, GatewayMessage::EventUnsubscribe));

    // 3. Legacy host that ignores EventSubscribe yields a clean 501 fallback.
    let legacy_req = tokio::spawn({
        let client = client.clone();
        let origin = origin.clone();
        async move {
            client
                .get(format!("{origin}/api/events"))
                .header("Remote-User", "owner")
                .send()
                .await
                .unwrap()
        }
    });
    let _ = host.next().await.unwrap().unwrap();
    let legacy_resp = tokio::time::timeout(Duration::from_secs(4), legacy_req)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(legacy_resp.status(), StatusCode::NOT_IMPLEMENTED);

    drop(host);
    server.abort();
}
