//! A scripted `llama-gate` for tests that need a host serving one model at a time.
use axum::{Json, Router, extract::State, http::StatusCode, routing::post};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

/// A scripted `llama-gate`: it records every request, and a swap to `child`
/// takes effect on arrival but is answered only after `child_swap_reply`.
pub struct Gate {
    pub active: Mutex<String>,
    pub log: Mutex<Vec<String>>,
    pub child_swap_reply: Duration,
    /// `/gate/status` answers 503, as a gate under load may.
    pub status_down: AtomicBool,
}

pub type Shared = Arc<Gate>;

async fn status(State(gate): State<Shared>) -> Result<Json<Value>, StatusCode> {
    gate.log.lock().unwrap().push("status".into());
    if gate.status_down.load(Ordering::SeqCst) {
        return Err(StatusCode::SERVICE_UNAVAILABLE);
    }
    let active = gate.active.lock().unwrap().clone();
    Ok(Json(json!({"switcher": {
        "active_model": active, "models": ["parent", "child"], "switching_to": null
    }})))
}

async fn switch(State(gate): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let model = body["model"].as_str().unwrap().to_owned();
    gate.log.lock().unwrap().push(format!("switch:{model}"));
    *gate.active.lock().unwrap() = model.clone();
    if model == "child" {
        tokio::time::sleep(gate.child_swap_reply).await;
    }
    Json(json!({"status": "switched", "model": model, "elapsed_s": 0.1}))
}

async fn completions(State(gate): State<Shared>, Json(body): Json<Value>) -> Json<Value> {
    let active = gate.active.lock().unwrap().clone();
    gate.log.lock().unwrap().push(format!(
        "completion:{}:on={active}",
        body["model"].as_str().unwrap()
    ));
    Json(json!({"choices": [{"index": 0, "finish_reason": "stop",
        "message": {"role": "assistant", "content": "ok"}}]}))
}

/// A running [`Gate`], served at `url` until dropped.
pub struct ServedGate {
    pub url: String,
    pub gate: Shared,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for ServedGate {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl ServedGate {
    /// Serve a gate on `parent`; a swap to `child` is answered after `child_swap_reply`.
    pub async fn start(child_swap_reply: Duration) -> Self {
        let gate = Arc::new(Gate {
            active: Mutex::new("parent".into()),
            log: Mutex::new(Vec::new()),
            child_swap_reply,
            status_down: AtomicBool::new(false),
        });
        let app = Router::new()
            .route("/gate/status", axum::routing::get(status))
            .route("/gate/switch", post(switch))
            .route("/v1/chat/completions", post(completions))
            .with_state(gate.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self { url, gate, task }
    }

    pub fn log(&self) -> Vec<String> {
        self.gate.log.lock().unwrap().clone()
    }
}
