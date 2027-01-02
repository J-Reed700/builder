//! Native menu-bar / system tray quick-switch icon showing recent projects,
//! active run count, waiting approval count, and quick show/hide controls.

use crate::projects::{self, Desktop, folder_name, locked};
use std::{path::PathBuf, sync::Mutex};
use tauri::{
    AppHandle, Manager,
    menu::{Menu, MenuBuilder, MenuItemBuilder},
    tray::{TrayIcon, TrayIconBuilder},
};

const TRAY_ID: &str = "buildog-tray";
const MAX_TRAY_PROJECTS: usize = 8;
pub const TRAY_PREFIX: &str = "tray:";
const TRAY_RECENT_PREFIX: &str = "tray:open:";

#[derive(Clone, Debug, PartialEq, Eq)]
struct TraySnapshot {
    active_runs: usize,
    waiting: usize,
    open_paths: Vec<PathBuf>,
    recent_paths: Vec<PathBuf>,
}

pub struct TrayState {
    icon: Mutex<Option<TrayIcon<tauri::Wry>>>,
    last: Mutex<Option<TraySnapshot>>,
}

impl Default for TrayState {
    fn default() -> Self {
        Self {
            icon: Mutex::new(None),
            last: Mutex::new(None),
        }
    }
}

fn snapshot(app: &AppHandle) -> TraySnapshot {
    let desktop = app.state::<Desktop>();
    let open = desktop.open_projects();
    let active_runs = open.iter().filter(|p| p.is_actively_working()).count();
    let waiting = projects::waiting(app);
    let mut open_paths: Vec<PathBuf> = open.iter().map(|p| p.workspace.clone()).collect();
    open_paths.sort();
    let recent_paths: Vec<PathBuf> = desktop
        .recent()
        .into_iter()
        .take(MAX_TRAY_PROJECTS)
        .collect();
    TraySnapshot {
        active_runs,
        waiting,
        open_paths,
        recent_paths,
    }
}

fn status_label(state: &TraySnapshot) -> String {
    match (state.active_runs, state.waiting) {
        (0, 0) if state.open_paths.is_empty() => "Buildog — Idle".to_owned(),
        (0, 0) => format!(
            "Buildog — {} open",
            plural(state.open_paths.len(), "project")
        ),
        (active, 0) => format!("Buildog — {} running", plural(active, "run")),
        (0, waiting) => format!("Buildog — {} awaiting approval", plural(waiting, "request")),
        (active, waiting) => format!("Buildog — {active} running · {waiting} waiting"),
    }
}

fn plural(count: usize, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

fn build_menu(app: &AppHandle, state: &TraySnapshot) -> tauri::Result<Menu<tauri::Wry>> {
    let status = MenuItemBuilder::with_id("tray:status", status_label(state))
        .enabled(false)
        .build(app)?;
    let mut builder = MenuBuilder::new(app)
        .item(&status)
        .separator()
        .text("tray:show", "Show / Focus Buildog")
        .text("tray:hide", "Hide Windows")
        .text("tray:launcher", "Project Launcher…")
        .text("tray:open", "Open Project…");

    if !state.recent_paths.is_empty() {
        builder = builder.separator();
        for path in &state.recent_paths {
            let is_open = state.open_paths.contains(path);
            let title = if is_open {
                format!("● {}", folder_name(path))
            } else {
                folder_name(path)
            };
            let id = format!("{TRAY_RECENT_PREFIX}{}", path.display());
            builder = builder.text(id, title);
        }
    }

    builder
        .separator()
        .text("tray:quit", "Quit Buildog")
        .build()
}

/// Create the system tray icon once during app startup. Fails softly on
/// headless environments (such as Linux Xvfb CI) without interrupting boot.
pub fn init(app: &AppHandle) {
    let initial = snapshot(app);
    let Ok(menu) = build_menu(app, &initial) else {
        return;
    };
    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .menu(&menu)
        .tooltip(status_label(&initial))
        .show_menu_on_left_click(true);
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    match builder.build(app) {
        Ok(tray) => {
            let state = app.state::<TrayState>();
            *locked(&state.icon) = Some(tray);
            *locked(&state.last) = Some(initial);
        }
        Err(error) => {
            eprintln!("System tray unavailable: {error}");
        }
    }
}

/// Refresh tray menu & tooltip only when active runs, waiting count, open
/// projects, or recent project order actually changed.
pub fn refresh(app: &AppHandle) {
    let Some(state) = app.try_state::<TrayState>() else {
        return;
    };
    let current = snapshot(app);
    {
        let mut last = locked(&state.last);
        if last.as_ref() == Some(&current) {
            return;
        }
        *last = Some(current.clone());
    }
    let Some(tray) = locked(&state.icon).clone() else {
        return;
    };
    let tip = status_label(&current);
    let _ = tray.set_tooltip(Some(tip));
    if let Ok(menu) = build_menu(app, &current) {
        let _ = tray.set_menu(Some(menu));
    }
}

/// Handle a menu event originating from the system tray. Returns `true` if the
/// ID belonged to the tray.
pub fn handle_menu_event(app: &AppHandle, id: &str) -> bool {
    if !id.starts_with(TRAY_PREFIX) {
        return false;
    }
    if let Some(path) = id.strip_prefix(TRAY_RECENT_PREFIX) {
        projects::open(app, PathBuf::from(path));
        return true;
    }
    match id {
        "tray:show" => projects::focus_any(app),
        "tray:hide" => {
            for window in app.windows().into_values() {
                let _ = window.hide();
            }
        }
        "tray:launcher" => projects::show_start(app),
        "tray:open" => projects::choose(app),
        "tray:quit" => projects::quit(app),
        _ => {}
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_status_label_summarizes_idle_active_and_waiting_states() {
        let snap = |active_runs, waiting, open| TraySnapshot {
            active_runs,
            waiting,
            open_paths: (0..open)
                .map(|i| PathBuf::from(format!("/work/p{i}")))
                .collect(),
            recent_paths: vec![],
        };
        assert_eq!(status_label(&snap(0, 0, 0)), "Buildog — Idle");
        assert_eq!(status_label(&snap(0, 0, 1)), "Buildog — 1 project open");
        assert_eq!(status_label(&snap(0, 0, 3)), "Buildog — 3 projects open");
        assert_eq!(status_label(&snap(1, 0, 1)), "Buildog — 1 run running");
        assert_eq!(
            status_label(&snap(0, 2, 1)),
            "Buildog — 2 requests awaiting approval"
        );
        assert_eq!(
            status_label(&snap(2, 1, 2)),
            "Buildog — 2 running · 1 waiting"
        );
    }
}
