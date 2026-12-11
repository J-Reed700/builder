//! Pictures through a real endpoint: a server that cannot see refuses them
//! with an HTTP error body, the agent retries once with text markers, and a
//! lost or oversized picture never fails the request.
use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use builder_app::agent::{Agent, AgentEvent, ApprovalMode};
use builder_config::Profile;
use builder_core::domain::image::ImageRef;
use builder_core::domain::session::{JournalRepository, SessionRepository};
use builder_provider::Endpoint;
use builder_store::Store;
use builder_tools::Workspace;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

type Requests = Arc<Mutex<Vec<Value>>>;

/// Replies to a request that carries `image_url` with `refusal` (status 200:
/// accept it), as a server does, and to any other with an answer.
async fn server(refusal: (u16, &'static str)) -> (String, Requests) {
    let requests: Requests = Arc::new(Mutex::new(Vec::new()));
    let app = Router::new()
        .route(
            "/v1/chat/completions",
            post(
                move |State(requests): State<Requests>, Json(body): Json<Value>| async move {
                    let pictured = body.to_string().contains("image_url");
                    requests.lock().unwrap().push(body);
                    if pictured && refusal.0 != 200 {
                        return (
                            StatusCode::from_u16(refusal.0).unwrap(),
                            Json(json!({"error": {"message": refusal.1}})),
                        );
                    }
                    (
                        StatusCode::OK,
                        Json(json!({"choices":[{"message":{"role":"assistant","content":"I read the text."},"finish_reason":"stop"}]})),
                    )
                },
            ),
        )
        .with_state(requests.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (url, requests)
}

fn profile(url: &str, model: &str) -> Profile {
    Profile {
        base_url: url.into(),
        model: model.into(),
        stream: false,
        // A 500 is retryable by status; a refusal must still not be retried.
        max_attempts: 3,
        ..Profile::default()
    }
}

fn png() -> Vec<u8> {
    let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    data.extend(8u32.to_be_bytes());
    data.extend(8u32.to_be_bytes());
    data.extend([8, 6, 0, 0, 0]);
    data
}

struct Session {
    _dir: tempfile::TempDir,
    store: Store,
    agent: Agent<Endpoint>,
    notices: Vec<String>,
    sizes: Vec<usize>,
}

impl Session {
    fn new(url: &str, model: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(dir.path()).unwrap();
        let workspace = Workspace::unenforced(dir.path()).unwrap();
        let session = store.create("img", "local", dir.path(), "system").unwrap();
        let agent = Agent::new(
            Endpoint::new(profile(url, model)).unwrap(),
            profile(url, model),
            workspace,
            session,
            ApprovalMode::Trust,
            Some(5),
        );
        Self {
            _dir: dir,
            store,
            agent,
            notices: Vec::new(),
            sizes: Vec::new(),
        }
    }

    async fn send(
        &mut self,
        text: &str,
        images: Vec<builder_core::domain::image::ImageRef>,
    ) -> anyhow::Result<()> {
        self.agent
            .submit_with_images(&mut self.store, text, images)?;
        let (notices, sizes) = (&mut self.notices, &mut self.sizes);
        let mut approve = |_: &builder_app::agent::Approval<'_>| true;
        self.agent
            .run(
                &mut self.store,
                &mut |event| match event {
                    AgentEvent::MemoryNotice(text) => notices.push(text),
                    AgentEvent::PromptSize { tokens } => sizes.push(tokens),
                    _ => {}
                },
                &mut approve,
            )
            .await
            .map(|_| ())
    }

    fn picture(&mut self, name: &str) -> ImageRef {
        ImageRef::attach(name, &png()).unwrap()
    }
}

fn pictured(requests: &Requests) -> Vec<bool> {
    requests
        .lock()
        .unwrap()
        .iter()
        .map(|body| body.to_string().contains("image_url"))
        .collect()
}

#[tokio::test]
async fn a_refusal_retries_once_with_markers_and_is_remembered() {
    // Each server's own wording, as an HTTP error body; the 500 is retryable
    // by status and must not be backed off and retried.
    for refusal in [
        (
            400,
            "Invalid content type. image_url is only supported by certain models.",
        ),
        (400, "unknown variant `image_url`, expected `text`"),
        (400, "At most 0 image(s) may be provided in one request."),
        (
            500,
            "image input is not supported - hint: provide the mmproj",
        ),
    ] {
        let (url, requests) = server(refusal).await;
        let mut s = Session::new(&url, "text-only");
        let shot = s.picture("shot.png");
        s.send("what is [image: shot.png]?", vec![shot])
            .await
            .unwrap();
        assert_eq!(
            pictured(&requests),
            [true, false],
            "{refusal:?}: one refusal, one retry"
        );
        let retry = requests.lock().unwrap()[1].to_string();
        assert!(retry.contains("[image omitted: shot.png"), "{retry}");
        assert!(s.agent.images_refused());
        assert_eq!(
            s.notices
                .iter()
                .filter(|n| n.contains("does not accept images"))
                .count(),
            1
        );
        // The journal still holds the reference, not the marker.
        assert!(
            s.store
                .messages(&s.agent.session)
                .unwrap()
                .iter()
                .any(|m| m.images.len() == 1)
        );
        // The next turn sends the marker straight away.
        let again = s.picture("again.png");
        s.send("and now?", vec![again]).await.unwrap();
        assert_eq!(pictured(&requests), [true, false, false]);
    }
}

#[tokio::test]
async fn another_model_on_the_same_server_is_not_silenced() {
    let (url, requests) = server((400, "image_url is only supported by certain models")).await;
    let mut s = Session::new(&url, "blind");
    let shot = s.picture("a.png");
    s.send("look", vec![shot]).await.unwrap();
    assert!(s.agent.images_refused());
    s.agent
        .reconfigure(
            profile(&url, "sighted"),
            Endpoint::new(profile(&url, "sighted")).unwrap(),
        )
        .await
        .unwrap();
    assert!(!s.agent.images_refused(), "keyed by server and model");
    let shot = s.picture("b.png");
    s.send("and this", vec![shot]).await.unwrap();
    // The new model was sent the picture, was refused in turn, and retried.
    assert_eq!(pictured(&requests), [true, false, true, false]);
}

#[tokio::test]
async fn an_error_about_a_picture_is_reported_and_does_not_switch_images_off() {
    for (status, message) in [
        (400, "image exceeds 5 MB maximum: 7340032 bytes"),
        (413, "Request entity too large; too many images"),
        (400, "ZeroDivisionError: division by zero (image_url)"),
    ] {
        let (url, requests) = server((status, message)).await;
        let mut s = Session::new(&url, "m");
        let shot = s.picture("shot.png");
        let error = s.send("look", vec![shot]).await.unwrap_err();
        assert!(
            format!("{error:#}").contains(message.split(';').next().unwrap()),
            "{error:#}"
        );
        assert_eq!(pictured(&requests).len(), 1, "no retry with markers");
        assert!(!s.agent.images_refused());
    }
}

#[tokio::test]
async fn a_missing_or_damaged_blob_is_a_marker_with_one_notice_not_an_error() {
    let (url, requests) = server((200, "")).await;
    let mut s = Session::new(&url, "m");
    // Missing: the reference names a blob the store does not hold.
    let mut gone = s.picture("gone.png");
    gone.hash = "0".repeat(64);
    // A reference as the journal holds it: the blob is not in the store.
    gone.data = None;
    // Damaged: same length, other bytes, so only the hash can tell.
    let mut damaged = s.picture("damaged.png");
    let mut altered = png();
    *altered.last_mut().unwrap() ^= 1;
    rusqlite::Connection::open(s._dir.path().join("builder.sqlite3"))
        .unwrap()
        .execute(
            "INSERT INTO image_blobs(hash,media_type,data,last_used) VALUES (?1,'image/png',?2,0)",
            rusqlite::params![damaged.hash, altered],
        )
        .unwrap();
    damaged.data = None;
    s.send("look at both", vec![gone, damaged]).await.unwrap();
    s.send("and again", vec![]).await.unwrap();
    let bodies = requests.lock().unwrap();
    assert_eq!(bodies.len(), 2, "every request was sent");
    let first = bodies[0].to_string();
    assert!(first.contains("[image no longer stored: gone.png]"));
    assert!(first.contains("[image no longer stored: damaged.png]"));
    assert!(!first.contains("image_url"));
    drop(bodies);
    assert_eq!(
        s.notices
            .iter()
            .filter(|n| n.contains("image no longer stored"))
            .count(),
        1,
        "once per session, not per request"
    );
}

#[tokio::test]
async fn a_request_carries_the_newest_twenty_images_and_the_rest_as_markers() {
    let (url, requests) = server((200, "")).await;
    let mut s = Session::new(&url, "m");
    for turn in 0..3 {
        let mut images = Vec::new();
        for n in 0..9 {
            // Distinct bytes, so each is its own blob.
            let mut data = png();
            data.push((turn * 9 + n) as u8);
            images.push(ImageRef::attach(&format!("p{}.png", turn * 9 + n), &data).unwrap());
        }
        s.send("here", images).await.unwrap();
    }
    let last = requests.lock().unwrap().pop().unwrap().to_string();
    assert_eq!(last.matches("data:image/png").count(), 20, "20 pictures");
    // 27 were attached: p0..p6 are the oldest seven.
    for old in 0..7 {
        assert!(
            last.contains(&format!("[earlier image omitted: p{old}.png]")),
            "p{old}"
        );
    }
    assert!(!last.contains("[earlier image omitted: p7.png]"));
    assert_eq!(
        s.notices
            .iter()
            .filter(|n| n.contains("earlier image omitted"))
            .count(),
        1
    );
}

#[tokio::test]
async fn a_lost_picture_does_not_use_up_the_budget_of_an_older_one() {
    let (url, requests) = server((200, "")).await;
    let mut s = Session::new(&url, "m");
    let mut images = Vec::new();
    for n in 0..20 {
        let mut data = png();
        data.push(n as u8);
        images.push(ImageRef::attach(&format!("p{n}.png"), &data).unwrap());
    }
    s.send("here", images).await.unwrap();
    let mut gone = s.picture("gone.png");
    gone.hash = "0".repeat(64);
    // A reference as the journal holds it: the blob is not in the store.
    gone.data = None;
    s.send("and a lost one", vec![gone]).await.unwrap();
    let last = requests.lock().unwrap().pop().unwrap().to_string();
    assert!(last.contains("[image no longer stored: gone.png]"));
    assert_eq!(last.matches("data:image/png").count(), 20);
    assert!(!last.contains("earlier image omitted"));
}

#[tokio::test]
async fn the_size_estimate_counts_only_the_pictures_that_are_sent() {
    let (url, _requests) = server((200, "")).await;
    let size_with = |count: usize| {
        let url = url.clone();
        async move {
            let mut s = Session::new(&url, "m");
            let mut images = Vec::new();
            for n in 0..count {
                let mut data = png();
                data.push(n as u8);
                images.push(ImageRef::attach(&format!("p{n:02}.png"), &data).unwrap());
            }
            // A turn takes at most 20 attachments; split the rest.
            let rest = images.split_off(images.len().min(20));
            s.send("here", images).await.unwrap();
            if !rest.is_empty() {
                s.send("more", rest).await.unwrap();
            }
            *s.sizes.last().unwrap()
        }
    };
    let twenty = size_with(20).await;
    let thirty = size_with(30).await;
    // Ten older pictures went as markers: they cost a line of text each, far
    // less than the 255 tokens a picture of this size is estimated at.
    assert!(thirty - twenty < 255, "{twenty} vs {thirty}");
}
