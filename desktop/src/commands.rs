//! What the pages may ask of the app. `capabilities/` says which page may ask
//! for what.

use crate::{
    menu,
    preview::{self, DetectedService, Element, ViewportState},
    projects::{
        self, Desktop, ListedProject, Project, id_of, note_activity, page_of, tell, window_of,
    },
    saved::ThemePreference,
    tray,
    updates::{self, Updates},
};
use buildog_desktop_platform::HapticKind;
use serde::Serialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::Ordering},
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{
    AppHandle, Manager, State, Webview, WebviewWindow,
    window::{ProgressBarState, ProgressBarStatus},
};

type Answer<T> = Result<T, String>;

fn said(error: anyhow::Error) -> String {
    format!("{error:#}")
}

fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| u64::try_from(elapsed.as_millis()).ok())
        .unwrap_or(0)
}

/// The project whose page or preview is asking.
fn asking(webview: &Webview) -> Answer<Arc<Project>> {
    id_of(webview.label())
        .and_then(|id| webview.state::<Desktop>().project(id))
        .ok_or_else(|| "The project was closed".into())
}

fn resolve_theme_preference(light: bool, preference: Option<String>) -> ThemePreference {
    if let Some(pref) = preference.as_deref().and_then(ThemePreference::parse) {
        return pref;
    }
    if light {
        ThemePreference::Light
    } else {
        ThemePreference::Dark
    }
}

#[tauri::command]
pub async fn start_projects(
    app: AppHandle,
    desktop: State<'_, Desktop>,
) -> Answer<Vec<ListedProject>> {
    Ok(desktop.listed_projects(Some(&app), false).await)
}

/// Open one of the listed projects, or ask for a folder.
#[tauri::command]
pub async fn start_open(app: AppHandle, path: Option<PathBuf>) -> Answer<()> {
    match path {
        Some(path) => projects::open_checked(&app, &path).await.map_err(said),
        None => {
            projects::choose(&app);
            Ok(())
        }
    }
}

#[tauri::command]
pub fn start_pin_project(desktop: State<'_, Desktop>, path: String, pinned: bool) -> Answer<()> {
    desktop.set_pinned(Path::new(&path), pinned);
    Ok(())
}

#[tauri::command]
pub fn start_remove_project(
    app: AppHandle,
    desktop: State<'_, Desktop>,
    path: String,
) -> Answer<()> {
    desktop.remove_project(Path::new(&path));
    menu::refresh(&app);
    Ok(())
}

#[tauri::command]
pub fn start_reveal(path: String) -> Answer<()> {
    projects::reveal(Path::new(&path)).map_err(said)
}

/// Match the launcher window's title bar, vibrancy, and background to its theme,
/// supporting `"system" | "dark" | "light"` while staying backward compatible
/// with `{ light, remember }`.
#[tauri::command]
pub fn start_theme(
    app: AppHandle,
    window: WebviewWindow,
    light: bool,
    remember: bool,
    preference: Option<String>,
) -> Answer<()> {
    let pref = resolve_theme_preference(light, preference);
    if remember {
        app.state::<Desktop>()
            .save(|saved| saved.set_theme_preference(pref));
    }
    projects::apply_webview_window_theme(&window, pref, light);
    Ok(())
}

#[derive(Serialize)]
pub struct Ready {
    /// The address in the preview, when it is open.
    preview: Option<String>,
    /// The address it last had in this project.
    last_preview: Option<String>,
    /// The new version that is ready to install.
    update: Option<String>,
    /// Optional release notes for the ready update.
    #[serde(skip_serializing_if = "Option::is_none")]
    update_body: Option<String>,
    /// Persisted desktop theme preference (`"system" | "dark" | "light"`).
    theme: &'static str,
}

/// The page has started. It may have been reloaded beside an open preview.
#[tauri::command]
pub fn page_ready(webview: Webview, desktop: State<'_, Desktop>) -> Answer<Ready> {
    let project = asking(&webview)?;
    project.split_seq.store(0, Ordering::SeqCst);
    eprintln!("Opened {}", project.workspace.display());
    let updates = webview.state::<Updates>();
    Ok(Ready {
        preview: preview::showing(webview.app_handle(), project.id),
        last_preview: desktop.last_preview(&project.workspace),
        update: updates.version(),
        update_body: updates.body(),
        theme: desktop.theme_preference().as_str(),
    })
}

/// Match the title bar, vibrancy, and preview background to the page's theme,
/// supporting `"system" | "dark" | "light"` while staying backward compatible
/// with `{ light, chosen }`.
#[tauri::command]
pub fn page_theme(
    webview: Webview,
    desktop: State<'_, Desktop>,
    light: bool,
    chosen: bool,
    preference: Option<String>,
) {
    let pref = resolve_theme_preference(light, preference);
    if chosen {
        desktop.save(|saved| saved.set_theme_preference(pref));
    }
    if let Ok(project) = asking(&webview) {
        project.set_light(light);
        preview::set_theme_background(webview.app_handle(), project.id, light);
    }
    let window = webview.window();
    projects::apply_window_theme(&window, pref, light);
}

/// Compute native taskbar/Dock progress bar state from run activity.
pub fn progress_bar_state(
    waiting: usize,
    working: bool,
    progress: Option<u64>,
) -> ProgressBarState {
    if waiting > 0 {
        ProgressBarState {
            status: Some(ProgressBarStatus::Paused),
            progress: progress.map(|p| p.min(100)),
        }
    } else if let Some(pct) = progress {
        ProgressBarState {
            status: Some(ProgressBarStatus::Normal),
            progress: Some(pct.min(100)),
        }
    } else if working {
        ProgressBarState {
            status: Some(ProgressBarStatus::Indeterminate),
            progress: None,
        }
    } else {
        ProgressBarState {
            status: Some(ProgressBarStatus::None),
            progress: None,
        }
    }
}

/// How many requests wait for an answer, whether a run just ended, and optional
/// active-run progress for the native Dock/taskbar progress bar and tray status.
#[tauri::command]
pub fn page_activity(
    webview: Webview,
    waiting: usize,
    finished: bool,
    working: Option<bool>,
    progress: Option<u64>,
) -> Answer<()> {
    let project = asking(&webview)?;
    let attention = note_activity(&project, waiting, finished);
    let is_working = working.unwrap_or_else(|| project.control.is_working());
    project.set_working_reported(is_working);
    let app = webview.app_handle();
    if let Some(window) = window_of(app, project.id) {
        if attention.is_some() && !window.is_focused().unwrap_or(false) {
            let _ = window.request_user_attention(attention);
        }
        let _ = window.set_progress_bar(progress_bar_state(waiting, is_working, progress));
    }
    show_waiting(app);
    tray::refresh(app);
    Ok(())
}

/// Subtle native trackpad haptic feedback on macOS (`"selection" | "impact" | "success"`).
/// Safe no-op on Windows and Linux.
#[tauri::command]
pub fn page_haptic(webview: Webview, kind: String) -> Answer<()> {
    let _ = asking(&webview)?;
    let parsed = HapticKind::parse(&kind).ok_or_else(|| format!("Unknown haptic kind: {kind}"))?;
    buildog_desktop_platform::trigger_haptic(webview.app_handle(), parsed);
    Ok(())
}

#[derive(Serialize)]
pub struct PageProjects {
    pub current: String,
    pub projects: Vec<ListedProject>,
}

#[tauri::command]
pub async fn page_projects(webview: Webview, desktop: State<'_, Desktop>) -> Answer<PageProjects> {
    let project = asking(&webview)?;
    Ok(PageProjects {
        current: project.workspace.to_string_lossy().into_owned(),
        projects: desktop
            .listed_projects(Some(webview.app_handle()), true)
            .await,
    })
}

#[tauri::command]
pub async fn page_open_project(webview: Webview, path: Option<String>) -> Answer<()> {
    let _ = asking(&webview)?;
    let app = webview.app_handle();
    match path.map(|p| p.trim().to_owned()).filter(|p| !p.is_empty()) {
        Some(path) => projects::open_checked(app, Path::new(&path))
            .await
            .map_err(said),
        None => {
            projects::choose(app);
            Ok(())
        }
    }
}

#[tauri::command]
pub fn page_reveal(webview: Webview, path: Option<String>) -> Answer<()> {
    let project = asking(&webview)?;
    let target =
        projects::resolve_reveal_target(&project.workspace, path.as_deref()).map_err(said)?;
    projects::reveal(&target).map_err(said)
}

/// Put the number of waiting requests on the app's icon.
pub fn show_waiting(app: &AppHandle) {
    let waiting = projects::waiting(app);
    if let Some(window) = app.windows().into_values().next() {
        let _ = window.set_badge_count((waiting > 0).then_some(waiting as i64));
    }
}

/// Restart into the new version.
#[tauri::command]
pub fn update_install(app: AppHandle) {
    updates::install(&app);
}

/// Skip automatic notifications for a specific update version.
#[tauri::command]
pub fn update_skip(app: AppHandle, version: String) -> Answer<()> {
    updates::skip(&app, &version);
    Ok(())
}

#[tauri::command]
pub async fn preview_open(webview: Webview, address: String) -> Answer<String> {
    let project = asking(&webview)?;
    preview::open(webview.app_handle(), &project, &address)
        .await
        .map_err(said)
}

#[tauri::command]
pub async fn preview_close(webview: Webview) -> Answer<()> {
    let project = asking(&webview)?;
    preview::close(webview.app_handle(), &project).map_err(said)
}

#[tauri::command]
pub async fn preview_reload(webview: Webview) -> Answer<()> {
    let project = asking(&webview)?;
    preview::reload(webview.app_handle(), &project)
        .await
        .map_err(said)
}

#[tauri::command]
pub async fn preview_pick(webview: Webview, on: bool) -> Answer<()> {
    let project = asking(&webview)?;
    preview::pick(webview.app_handle(), &project, on).map_err(said)
}

/// Move the divider between the chat and the preview, dropping stale frames
/// when `seq` is provided and resizing both webviews atomically.
#[tauri::command]
pub async fn preview_split(webview: Webview, x: f64, seq: Option<u64>) -> Answer<()> {
    let project = asking(&webview)?;
    preview::split(webview.app_handle(), &project, x, seq).map_err(said)
}

#[derive(Serialize)]
pub struct DetectedPorts {
    pub urls: Vec<String>,
    pub services: Vec<DetectedService>,
}

#[tauri::command]
pub async fn preview_detect_ports(webview: Webview) -> Answer<DetectedPorts> {
    let _ = asking(&webview)?;
    let services = preview::detect_services().await;
    let urls = services.iter().map(|s| s.url.clone()).collect();
    Ok(DetectedPorts { urls, services })
}

#[tauri::command]
pub async fn preview_navigate(webview: Webview, direction: String) -> Answer<()> {
    let project = asking(&webview)?;
    preview::navigate(webview.app_handle(), &project, &direction).map_err(said)
}

#[tauri::command]
pub async fn preview_open_devtools(webview: Webview) -> Answer<()> {
    let project = asking(&webview)?;
    preview::open_devtools(webview.app_handle(), &project).map_err(said)
}

#[tauri::command]
pub async fn preview_set_viewport(
    webview: Webview,
    preset: String,
    width: Option<u32>,
    height: Option<u32>,
) -> Answer<ViewportState> {
    let project = asking(&webview)?;
    preview::set_viewport(webview.app_handle(), &project, &preset, width, height).map_err(said)
}

#[tauri::command]
pub async fn preview_snapshot(webview: Webview) -> Answer<String> {
    let project = asking(&webview)?;
    preview::snapshot(webview.app_handle(), &project)
        .await
        .map_err(said)
}

/// The user clicked an element (or multi-selected elements) in the preview.
/// Requires the per-pick cryptographic nonce issued by `preview_pick(true)`.
#[tauri::command]
pub async fn preview_picked(
    webview: Webview,
    nonce: String,
    element: Element,
    elements: Option<Vec<Element>>,
) -> Answer<()> {
    let project = asking(&webview)?;
    if !project.consume_pick_nonce(&nonce) {
        return Ok(());
    }
    let app = webview.app_handle();
    // The address comes from the web view, not from the page in it.
    let url = webview.url().map_err(|error| error.to_string())?;
    let bounded_primary = element.bounded(&project.workspace);
    let bounded_all: Option<Vec<Element>> = elements.map(|list| {
        list.into_iter()
            .take(16)
            .map(|el| el.bounded(&project.workspace))
            .collect()
    });
    let payload = match bounded_all {
        Some(all) if all.len() > 1 => {
            json!({ "type": "picked", "url": url, "element": bounded_primary, "elements": all })
        }
        _ => json!({ "type": "picked", "url": url, "element": bounded_primary }),
    };
    tell(app, project.id, payload);
    back_to_chat(app, project.id);
    Ok(())
}

/// The user pressed Esc in the preview. Requires the active per-pick nonce.
#[tauri::command]
pub async fn preview_pick_ended(webview: Webview, nonce: String) -> Answer<()> {
    let project = asking(&webview)?;
    if !project.consume_pick_nonce(&nonce) {
        return Ok(());
    }
    let app = webview.app_handle();
    tell(app, project.id, json!({ "type": "pick-ended" }));
    back_to_chat(app, project.id);
    Ok(())
}

/// Console error/warning or uncaught exception captured in `preview-*`.
/// Authenticated with the closure-private telemetry nonce and rate-limited.
#[tauri::command]
pub async fn preview_report_console(
    webview: Webview,
    nonce: String,
    level: String,
    message: String,
    stack: Option<String>,
    url: String,
) -> Answer<()> {
    let project = asking(&webview)?;
    if !project.authorize_telemetry(&nonce) {
        return Ok(());
    }
    let level = match level.as_str() {
        "warn" => "warn",
        _ => "error",
    };
    let clean_msg = preview::sanitize_telemetry_text(&message, 600, false);
    if clean_msg.is_empty() {
        return Ok(());
    }
    let clean_stack = stack
        .map(|s| preview::sanitize_telemetry_text(&s, 1200, true))
        .filter(|s| !s.is_empty());
    let clean_url = preview::sanitize_telemetry_text(&url, 400, false);
    tell(
        webview.app_handle(),
        project.id,
        json!({
            "type": "preview-console",
            "kind": "preview-console",
            "level": level,
            "message": clean_msg,
            "stack": clean_stack,
            "url": clean_url,
            "timestamp": unix_ms(),
        }),
    );
    Ok(())
}

/// Failed fetch/XHR (`status >= 400` or network failure) captured in `preview-*`.
#[tauri::command]
pub async fn preview_report_network_error(
    webview: Webview,
    nonce: String,
    url: String,
    status: u16,
    method: String,
    message: Option<String>,
) -> Answer<()> {
    let project = asking(&webview)?;
    if !project.authorize_telemetry(&nonce) {
        return Ok(());
    }
    let clean_url = preview::sanitize_telemetry_text(&url, 400, false);
    if clean_url.is_empty() {
        return Ok(());
    }
    let clean_method = preview::sanitize_telemetry_text(&method, 16, false).to_ascii_uppercase();
    let clean_msg = message
        .map(|m| preview::sanitize_telemetry_text(&m, 300, false))
        .filter(|m| !m.is_empty());
    tell(
        webview.app_handle(),
        project.id,
        json!({
            "type": "preview-network-error",
            "kind": "preview-network-error",
            "url": clean_url,
            "status": status,
            "method": if clean_method.is_empty() { "GET".to_owned() } else { clean_method },
            "message": clean_msg,
            "timestamp": unix_ms(),
        }),
    );
    Ok(())
}

fn back_to_chat(app: &AppHandle, id: u32) {
    if let (Some(window), Some(page)) = (window_of(app, id), page_of(app, id)) {
        let _ = window.set_focus();
        let _ = page.set_focus();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_bar_maps_waiting_determinate_indeterminate_and_idle() {
        let paused = progress_bar_state(2, true, Some(40));
        assert!(matches!(paused.status, Some(ProgressBarStatus::Paused)));
        assert_eq!(paused.progress, Some(40));

        let determinate = progress_bar_state(0, true, Some(150));
        assert!(matches!(
            determinate.status,
            Some(ProgressBarStatus::Normal)
        ));
        assert_eq!(determinate.progress, Some(100));

        let indeterminate = progress_bar_state(0, true, None);
        assert!(matches!(
            indeterminate.status,
            Some(ProgressBarStatus::Indeterminate)
        ));
        assert_eq!(indeterminate.progress, None);

        let idle = progress_bar_state(0, false, None);
        assert!(matches!(idle.status, Some(ProgressBarStatus::None)));
        assert_eq!(idle.progress, None);
    }

    #[test]
    fn resolve_theme_preference_stays_backward_compatible() {
        assert_eq!(
            resolve_theme_preference(false, Some("system".into())),
            ThemePreference::System
        );
        assert_eq!(
            resolve_theme_preference(true, Some("dark".into())),
            ThemePreference::Dark
        );
        assert_eq!(resolve_theme_preference(true, None), ThemePreference::Light);
        assert_eq!(resolve_theme_preference(false, None), ThemePreference::Dark);
    }
}
