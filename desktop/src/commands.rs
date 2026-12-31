//! What the pages may ask of the app. `capabilities/` says which page may ask
//! for what.

use crate::{
    preview::{self, Element},
    projects::{self, Desktop, Project, id_of, note_activity, page_of, tell, window_of},
    updates::{self, Updates},
};
use serde::Serialize;
use serde_json::json;
use std::{path::PathBuf, sync::Arc};
use tauri::{AppHandle, Manager, State, Theme, Webview};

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

#[derive(Serialize)]
pub struct Recent {
    name: String,
    path: PathBuf,
}

#[tauri::command]
pub fn start_projects(desktop: State<'_, Desktop>) -> Vec<Recent> {
    let name = |path: &PathBuf| match path.file_name() {
        Some(name) => name.to_string_lossy().into_owned(),
        None => path.display().to_string(),
    };
    desktop
        .recent()
        .into_iter()
        .map(|path| Recent {
            name: name(&path),
            path,
        })
        .collect()
}

/// Open one of the listed projects, or ask for a folder.
#[tauri::command]
pub fn start_open(app: AppHandle, path: Option<PathBuf>) {
    match path {
        Some(path) => projects::open(&app, path),
        None => projects::choose(&app),
    }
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
    preview::reload(webview.app_handle(), project.id)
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

/// The user clicked an element in the preview.
#[tauri::command]
pub async fn preview_picked(webview: Webview, element: Element) -> Answer<()> {
    let project = asking(&webview)?;
    if !preview::take_picking(&project.picking) {
        return Err("Preview element picker is not active".into());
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
    if !preview::take_picking(&project.picking) {
        return Err("Preview element picker is not active".into());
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
