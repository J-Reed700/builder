//! What the pages may ask of the app. `capabilities/` says which page may ask
//! for what.

use crate::{
    menu,
    preview::{self, Element},
    projects::{
        self, Desktop, ListedProject, Project, id_of, note_activity, page_of, tell, window_of,
    },
    updates::{self, Updates},
};
use serde::Serialize;
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tauri::{AppHandle, Manager, State, Theme, Webview, WebviewWindow};

type Answer<T> = Result<T, String>;

fn said(error: anyhow::Error) -> String {
    format!("{error:#}")
}

/// The project whose page or preview is asking.
fn asking(webview: &Webview) -> Answer<Arc<Project>> {
    id_of(webview.label())
        .and_then(|id| webview.state::<Desktop>().project(id))
        .ok_or_else(|| "The project was closed".into())
}

#[tauri::command]
pub async fn start_projects(desktop: State<'_, Desktop>) -> Answer<Vec<ListedProject>> {
    Ok(desktop.listed_projects(false).await)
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

/// Match the launcher window's title bar and background to its theme, and
/// remember the choice for other desktop windows when the user changed it.
#[tauri::command]
pub fn start_theme(
    app: AppHandle,
    window: WebviewWindow,
    light: bool,
    remember: bool,
) -> Answer<()> {
    if remember {
        app.state::<Desktop>()
            .save(|saved| saved.light = Some(light));
    }
    let _ = window.set_theme(Some(if light { Theme::Light } else { Theme::Dark }));
    let _ = window.set_background_color(Some(projects::background(light)));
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
}

/// The page has started. It may have been reloaded beside an open preview.
#[tauri::command]
pub fn page_ready(webview: Webview, desktop: State<'_, Desktop>) -> Answer<Ready> {
    let project = asking(&webview)?;
    eprintln!("Opened {}", project.workspace.display());
    Ok(Ready {
        preview: preview::showing(webview.app_handle(), project.id),
        last_preview: desktop.last_preview(&project.workspace),
        update: webview.state::<Updates>().version(),
    })
}

/// Match the title bar to the page's theme, and keep one the user chose.
#[tauri::command]
pub fn page_theme(webview: Webview, desktop: State<'_, Desktop>, light: bool, chosen: bool) {
    if chosen {
        desktop.save(|saved| saved.light = Some(light));
    }
    let window = webview.window();
    let _ = window.set_theme(Some(if light { Theme::Light } else { Theme::Dark }));
    let _ = window.set_background_color(Some(projects::background(light)));
}

/// How many requests wait for an answer, and whether a run just ended. When the
/// window is not in front, the Dock or taskbar says so.
#[tauri::command]
pub fn page_activity(webview: Webview, waiting: usize, finished: bool) -> Answer<()> {
    let project = asking(&webview)?;
    let attention = note_activity(&project, waiting, finished);
    let app = webview.app_handle();
    if attention.is_some()
        && let Some(window) = window_of(app, project.id)
        && !window.is_focused().unwrap_or(false)
    {
        let _ = window.request_user_attention(attention);
    }
    show_waiting(app);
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
        projects: desktop.listed_projects(true).await,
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

/// Move the divider between the chat and the preview.
#[tauri::command]
pub async fn preview_split(webview: Webview, x: f64) -> Answer<()> {
    let project = asking(&webview)?;
    preview::split(webview.app_handle(), &project, x).map_err(said)
}

#[derive(Serialize)]
pub struct DetectedPorts {
    pub urls: Vec<String>,
}

#[tauri::command]
pub async fn preview_detect_ports(webview: Webview) -> Answer<DetectedPorts> {
    let _ = asking(&webview)?;
    Ok(DetectedPorts {
        urls: preview::detect_ports().await,
    })
}

#[tauri::command]
pub async fn preview_navigate(webview: Webview, direction: String) -> Answer<()> {
    let project = asking(&webview)?;
    preview::navigate(webview.app_handle(), &project, &direction).map_err(said)
}

/// The user clicked an element in the preview.
#[tauri::command]
pub async fn preview_picked(webview: Webview, element: Element) -> Answer<()> {
    let project = asking(&webview)?;
    if !project.consume_pick() {
        return Ok(());
    }
    let app = webview.app_handle();
    // The address comes from the web view, not from the page in it.
    let url = webview.url().map_err(|error| error.to_string())?;
    tell(
        app,
        project.id,
        json!({ "type": "picked", "url": url, "element": element.bounded(&project.workspace) }),
    );
    back_to_chat(app, project.id);
    Ok(())
}

/// The user pressed Esc in the preview.
#[tauri::command]
pub async fn preview_pick_ended(webview: Webview) -> Answer<()> {
    let project = asking(&webview)?;
    if !project.consume_pick() {
        return Ok(());
    }
    let app = webview.app_handle();
    tell(app, project.id, json!({ "type": "pick-ended" }));
    back_to_chat(app, project.id);
    Ok(())
}

fn back_to_chat(app: &AppHandle, id: u32) {
    if let (Some(window), Some(page)) = (window_of(app, id), page_of(app, id)) {
        let _ = window.set_focus();
        let _ = page.set_focus();
    }
}
