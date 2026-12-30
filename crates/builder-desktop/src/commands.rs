//! Tauri v2 IPC commands and desktop state container.

use crate::inspect::{
    InspectState, InspectedElement, PREVIEW_WEBVIEW_LABEL, PreviewBounds, sync_preview_webview,
};
use crate::session_bridge::{
    ActiveAgentsState, ApprovalDecision, DesktopEvent, DesktopEventSink, DesktopSessionHost,
    GatewayStatus, OpenSessionRequest, StopSubagentResult, SubagentTranscriptDetail,
    WorkspaceSnapshot, read_gateway_status,
};
use builder_app::agent::ApprovalMode;
use serde::Serialize;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager, State};

pub const DESKTOP_EVENT_CHANNEL: &str = "desktop://event";
pub const INSPECT_UPDATED_CHANNEL: &str = "desktop://inspect-updated";

/// Event sink forwarding `DesktopEvent`s to Tauri's frontend event bus.
pub struct TauriEventSink {
    app: AppHandle,
}

impl TauriEventSink {
    pub fn new(app: AppHandle) -> Self {
        Self { app }
    }
}

impl DesktopEventSink for TauriEventSink {
    fn emit(&self, event: DesktopEvent) {
        let _ = self.app.emit(DESKTOP_EVENT_CHANNEL, event);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct DesktopStateSnapshot {
    #[serde(flatten)]
    pub session: WorkspaceSnapshot,
    pub inspect: InspectState,
}

pub struct DesktopAppState {
    pub host: DesktopSessionHost,
    pub inspect: Arc<Mutex<InspectState>>,
    pub home: PathBuf,
    pub config_home: PathBuf,
    pub default_workspace: Mutex<Option<PathBuf>>,
}

impl DesktopAppState {
    pub fn new(
        sink: Arc<dyn DesktopEventSink>,
        home: PathBuf,
        config_home: PathBuf,
        default_workspace: Option<PathBuf>,
    ) -> Self {
        Self {
            host: DesktopSessionHost::spawn(sink),
            inspect: Arc::new(Mutex::new(InspectState::default())),
            home,
            config_home,
            default_workspace: Mutex::new(default_workspace),
        }
    }

    pub fn inspect_snapshot(&self) -> InspectState {
        self.inspect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub async fn get_snapshot_inner(
        &self,
        workspace: Option<PathBuf>,
    ) -> anyhow::Result<DesktopStateSnapshot> {
        let ws = workspace.or_else(|| {
            self.default_workspace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        });
        let session = self
            .host
            .snapshot(self.home.clone(), self.config_home.clone(), ws)
            .await?;
        Ok(DesktopStateSnapshot {
            session,
            inspect: self.inspect_snapshot(),
        })
    }

    pub async fn open_session_inner(
        &self,
        workspace: PathBuf,
        session_id: Option<String>,
        title: Option<String>,
        profile: Option<String>,
        approval: Option<ApprovalMode>,
    ) -> anyhow::Result<DesktopStateSnapshot> {
        {
            let mut guard = self
                .default_workspace
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            *guard = Some(workspace.clone());
        }
        let session = self
            .host
            .open_session(OpenSessionRequest {
                workspace,
                home: self.home.clone(),
                config_home: self.config_home.clone(),
                session_id,
                title,
                profile,
                approval: approval.unwrap_or(ApprovalMode::Ask),
                max_rounds: None,
            })
            .await?;
        Ok(DesktopStateSnapshot {
            session,
            inspect: self.inspect_snapshot(),
        })
    }

    pub async fn send_prompt_inner(&self, prompt: &str) -> anyhow::Result<DesktopStateSnapshot> {
        let (full_prompt, images) = {
            let guard = self
                .inspect
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.build_prompt_with_pinned(prompt)?
        };
        let session = self.host.send_prompt(full_prompt, images).await?;
        Ok(DesktopStateSnapshot {
            session,
            inspect: self.inspect_snapshot(),
        })
    }

    pub fn gateway_status_inner(&self) -> GatewayStatus {
        read_gateway_status(&self.home, self.host.pending_approval_count())
    }

    pub async fn get_active_agents_inner(&self) -> anyhow::Result<ActiveAgentsState> {
        self.host.get_active_agents().await
    }

    pub async fn stop_subagent_inner(
        &self,
        subagent_id: &str,
    ) -> anyhow::Result<StopSubagentResult> {
        self.host.stop_subagent(subagent_id).await
    }

    pub async fn inspect_subagent_inner(
        &self,
        session_id: &str,
    ) -> anyhow::Result<SubagentTranscriptDetail> {
        self.host.inspect_subagent(session_id).await
    }
}

fn err_str(err: impl std::fmt::Display) -> String {
    format!("{err:#}")
}

#[tauri::command]
pub async fn get_workspace_snapshot(
    state: State<'_, DesktopAppState>,
    workspace: Option<String>,
) -> Result<DesktopStateSnapshot, String> {
    state
        .get_snapshot_inner(workspace.map(PathBuf::from))
        .await
        .map_err(err_str)
}

#[tauri::command]
pub async fn open_session(
    state: State<'_, DesktopAppState>,
    workspace: String,
    session_id: Option<String>,
    title: Option<String>,
    profile: Option<String>,
    approval: Option<ApprovalMode>,
) -> Result<DesktopStateSnapshot, String> {
    state
        .open_session_inner(
            PathBuf::from(workspace),
            session_id,
            title,
            profile,
            approval,
        )
        .await
        .map_err(err_str)
}

#[tauri::command]
pub async fn send_prompt(
    state: State<'_, DesktopAppState>,
    prompt: String,
) -> Result<DesktopStateSnapshot, String> {
    state.send_prompt_inner(&prompt).await.map_err(err_str)
}

#[tauri::command]
pub async fn respond_approval(
    state: State<'_, DesktopAppState>,
    approval_id: String,
    decision: ApprovalDecision,
) -> Result<(), String> {
    state
        .host
        .respond_approval(&approval_id, decision)
        .map_err(err_str)
}

#[tauri::command]
pub async fn set_preview_url(
    app: AppHandle,
    state: State<'_, DesktopAppState>,
    url: String,
    bounds: Option<PreviewBounds>,
) -> Result<InspectState, String> {
    let (parsed, snapshot) = {
        let mut guard = state
            .inspect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let parsed = guard.set_preview_url(&url).map_err(err_str)?;
        (parsed, guard.clone())
    };
    if let Some(window) = app.get_window("main")
        && (bounds.is_some() || window.get_webview(PREVIEW_WEBVIEW_LABEL).is_some())
    {
        sync_preview_webview(&window, &parsed, snapshot.inspect_mode, bounds).map_err(err_str)?;
    }
    let _ = app.emit(INSPECT_UPDATED_CHANNEL, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn set_inspect_mode(
    app: AppHandle,
    state: State<'_, DesktopAppState>,
    enabled: bool,
) -> Result<InspectState, String> {
    let snapshot = {
        let mut guard = state
            .inspect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.set_inspect_mode(enabled);
        guard.clone()
    };
    if let Some(webview) = app.get_webview(PREVIEW_WEBVIEW_LABEL) {
        let _ = webview.eval(format!("window.__BUILDER_SET_INSPECT_MODE__?.({enabled});"));
    }
    let _ = app.emit(INSPECT_UPDATED_CHANNEL, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn pin_inspected_element(
    app: AppHandle,
    state: State<'_, DesktopAppState>,
    element: InspectedElement,
) -> Result<InspectState, String> {
    let snapshot = {
        let mut guard = state
            .inspect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pin_element(element).map_err(err_str)?;
        guard.clone()
    };
    let _ = app.emit(INSPECT_UPDATED_CHANNEL, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn unpin_element(
    app: AppHandle,
    state: State<'_, DesktopAppState>,
    index: Option<usize>,
    selector: Option<String>,
) -> Result<InspectState, String> {
    let snapshot = {
        let mut guard = state
            .inspect
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.unpin_element(index, selector.as_deref());
        guard.clone()
    };
    let _ = app.emit(INSPECT_UPDATED_CHANNEL, &snapshot);
    Ok(snapshot)
}

#[tauri::command]
pub async fn get_gateway_status(
    state: State<'_, DesktopAppState>,
) -> Result<GatewayStatus, String> {
    Ok(state.gateway_status_inner())
}

#[tauri::command]
pub async fn get_active_agents(
    state: State<'_, DesktopAppState>,
) -> Result<ActiveAgentsState, String> {
    state.get_active_agents_inner().await.map_err(err_str)
}

#[tauri::command]
pub async fn stop_subagent(
    state: State<'_, DesktopAppState>,
    subagent_id: String,
) -> Result<StopSubagentResult, String> {
    state
        .stop_subagent_inner(&subagent_id)
        .await
        .map_err(err_str)
}

#[tauri::command]
pub async fn inspect_subagent(
    state: State<'_, DesktopAppState>,
    session_id: String,
) -> Result<SubagentTranscriptDetail, String> {
    state
        .inspect_subagent_inner(&session_id)
        .await
        .map_err(err_str)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspect::ElementRect;
    use crate::session_bridge::ChannelEventSink;
    use axum::{Json, Router, routing::post};
    use builder_config::{Config, Profile, TrustedWorkspace};
    use serde_json::{Value, json};
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    #[tokio::test]
    async fn send_prompt_inner_includes_pinned_inspect_context_into_session() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let config_home = tmp.path().join("config");
        let ws = tmp.path().join("ws");
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(&ws).unwrap();

        let captured_prompt = Arc::new(Mutex::new(String::new()));
        let captured_clone = Arc::clone(&captured_prompt);

        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(payload): Json<Value>| {
                let captured = Arc::clone(&captured_clone);
                async move {
                    *captured.lock().unwrap() = payload.to_string();
                    Json(json!({
                        "id": "r1",
                        "choices": [{
                            "index": 0,
                            "message": { "role": "assistant", "content": "Updated PayButton." },
                            "finish_reason": "stop"
                        }]
                    }))
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let mut config = Config::default();
        config.profiles.insert(
            "local".into(),
            Profile {
                base_url: format!("http://127.0.0.1:{}/v1", addr.port()),
                model: "test-model".into(),
                stream: false,
                ..Profile::default()
            },
        );
        config
            .trusted_workspaces
            .push(TrustedWorkspace::Path(dunce::canonicalize(&ws).unwrap()));
        config.save(&config_home).unwrap();

        let (ev_tx, _ev_rx) = mpsc::unbounded_channel();
        let state = DesktopAppState::new(
            Arc::new(ChannelEventSink::new(ev_tx)),
            home,
            config_home,
            Some(ws.clone()),
        );

        state
            .open_session_inner(ws, None, Some("Inspect Flow".into()), None, None)
            .await
            .unwrap();
        {
            let mut inspect = state.inspect.lock().unwrap();
            inspect
                .set_preview_url("http://127.0.0.1:3000/checkout")
                .unwrap();
            inspect.set_inspect_mode(true);
            inspect
                .pin_element(InspectedElement {
                    url: String::new(),
                    source_hint: "PayButton.tsx:42".into(),
                    selector: "button.pay-cta".into(),
                    tag: "button".into(),
                    styles_summary: "14px · #6c8cff".into(),
                    text_excerpt: "Pay $29.00".into(),
                    rect: ElementRect {
                        x: 12.0,
                        y: 320.0,
                        width: 280.0,
                        height: 44.0,
                    },
                    screenshot_base64: None,
                })
                .unwrap();
        }

        let snap = state
            .send_prompt_inner("Make this button full-width")
            .await
            .unwrap();
        assert_eq!(snap.inspect.pinned.len(), 1);
        let sent = captured_prompt.lock().unwrap().clone();
        assert!(sent.contains("PayButton.tsx:42"));
        assert!(sent.contains("button.pay-cta"));
        assert!(sent.contains("Make this button full-width"));

        let gw = state.gateway_status_inner();
        assert_eq!(
            gw.protocol_version,
            builder_remote_protocol::PROTOCOL_VERSION
        );
        assert!(!gw.paired);

        state.host.close_session().await.unwrap();
        server.abort();
    }
}
