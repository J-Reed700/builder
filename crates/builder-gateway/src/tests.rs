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
        origin: "https://builder.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: None,
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    let shared = gateway.shared;
    let (outgoing, mut host) = mpsc::channel(MAX_PENDING_REQUESTS);
    *shared.connection.lock().unwrap() = Some(Connection {
        generation: "connection".into(),
        device_id: "device".into(),
        owner: "user".into(),
        outgoing,
    });

    // More cancellations than the registry capacity must leave room for a
    // subsequent request. Each mutation reaches the host exactly once here;
    // cancelling the response does not authorize any replay.
    for _ in 0..=MAX_PENDING_REQUESTS {
        let request = Request::builder()
            .method("POST")
            .uri("/api/chats")
            .header("Remote-User", "user")
            .header("Origin", "https://builder.example.com")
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
        origin: "https://builder.example.com".into(),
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
            .is_some_and(|w| w.contains("BUILDER_GATEWAY_PROXY_SECRET")),
        "unhardened header auth must warn on startup"
    );

    let with_secret = Gateway::new(GatewayOptions {
        origin: "https://builder.example.com".into(),
        identity_header: Some("Remote-User".into()),
        proxy_secret: Some("super-secret-proxy-token".into()),
        proxy_secret_header: None,
        trusted_proxies: Vec::new(),
        data: data.path().into(),
    })
    .unwrap();
    assert!(with_secret.security_warning().is_none());

    let with_proxies = Gateway::new(GatewayOptions {
        origin: "https://builder.example.com".into(),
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
            origin: "https://builder.example.com".into(),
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
            origin: "https://builder.example.com".into(),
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
            origin: "https://builder.example.com".into(),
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
            .header("X-Builder-Proxy-Secret", "both-required-secret")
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
        origin: "https://builder.example.com".into(),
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
