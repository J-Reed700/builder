//! Buildog in a native window. Each project has a window, and the window shows
//! the browser client served by a `RemoteControl` host inside this process, so
//! chats behave as they do in a browser. This package adds what a browser tab
//! lacks: opening projects, native menus, vibrancy, tabbing, system tray, the
//! Dock, haptics, and Live Preview 2.0.

mod commands;
mod menu;
mod preview;
mod projects;
mod saved;
#[cfg(unix)]
pub mod shell_env;
mod tray;
mod updates;

use anyhow::{Context, Result};
use projects::Desktop;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, RunEvent};
#[cfg(any(target_os = "macos", test))]
use url::Url;

pub fn run() -> Result<()> {
    let desktop = Desktop::load()?;
    let app = tauri::Builder::default()
        // First, so a second `buildog-desktop path` hands its path over and quits.
        .plugin(tauri_plugin_single_instance::init(
            |app, args, folder| match requested(args.into_iter().skip(1), Path::new(&folder)) {
                Some(path) => projects::open(app, path),
                None => projects::focus_any(app),
            },
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(desktop)
        .manage(menu::MenuState::default())
        .manage(tray::TrayState::default())
        .manage(updates::Updates::default())
        .menu(menu::build)
        .on_menu_event(|app, event| menu::chosen(app, event.id().as_ref()))
        .invoke_handler(tauri::generate_handler![
            commands::start_projects,
            commands::start_open,
            commands::start_pin_project,
            commands::start_remove_project,
            commands::start_reveal,
            commands::start_theme,
            commands::page_ready,
            commands::page_theme,
            commands::page_activity,
            commands::page_haptic,
            commands::page_projects,
            commands::page_open_project,
            commands::page_reveal,
            commands::update_install,
            commands::update_skip,
            commands::preview_open,
            commands::preview_close,
            commands::preview_reload,
            commands::preview_pick,
            commands::preview_split,
            commands::preview_detect_ports,
            commands::preview_navigate,
            commands::preview_open_devtools,
            commands::preview_set_viewport,
            commands::preview_snapshot,
            commands::preview_picked,
            commands::preview_pick_ended,
            commands::preview_report_console,
            commands::preview_report_network_error,
        ])
        .on_window_event(projects::on_window_event)
        .setup(|app| {
            tray::init(app.handle());
            open_first(app.handle());
            updates::watch(app.handle());
            #[cfg(unix)]
            shell_env::refresh_in_background();
            Ok(())
        })
        .build(tauri::generate_context!())
        .context("Could not start the desktop app")?;
    app.run(|app, event| match event {
        // A Mac app stays in the Dock when its last window closes.
        #[cfg(target_os = "macos")]
        RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        #[cfg(target_os = "macos")]
        RunEvent::Reopen {
            has_visible_windows: false,
            ..
        } => projects::focus_any(app),
        // Drag-and-drop folders (or files inside a folder) onto the Dock / Finder icon.
        #[cfg(target_os = "macos")]
        RunEvent::Opened { urls } => {
            for path in paths_from_opened_urls(&urls) {
                projects::open(app, path);
            }
        }
        RunEvent::Exit => projects::shut_down(app),
        _ => {}
    });
    Ok(())
}

/// Resolve file URLs dropped onto the macOS Dock/Finder icon into project folder paths.
#[cfg(any(target_os = "macos", test))]
fn paths_from_opened_urls(urls: &[Url]) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    for url in urls {
        if url.scheme() != "file" {
            continue;
        }
        let Ok(path) = url.to_file_path() else {
            continue;
        };
        let folder = if path.is_dir() {
            path
        } else if let Some(parent) = path.parent() {
            parent.to_path_buf()
        } else {
            continue;
        };
        if folder.is_dir() && !folders.contains(&folder) {
            folders.push(folder);
        }
    }
    folders
}

/// The project named on the command line, else the one used last.
fn open_first(app: &AppHandle) {
    let folder = std::env::current_dir().unwrap_or_default();
    let path = requested(std::env::args().skip(1), &folder)
        .or_else(|| app.state::<Desktop>().recent().into_iter().next());
    match path {
        Some(path) => projects::open(app, path),
        None => projects::show_start(app),
    }
}

/// The folder a command line asks for, seen from the folder it was typed in.
/// Older versions of macOS add a `-psn_…` argument of their own.
fn requested(args: impl Iterator<Item = String>, folder: &Path) -> Option<PathBuf> {
    args.into_iter()
        .find(|arg| !arg.starts_with('-'))
        .map(|path| folder.join(path))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_is_read_from_the_folder_it_was_typed_in() {
        let ask = |args: &[&str]| {
            requested(
                args.iter().map(|arg| arg.to_string()),
                Path::new("/work/site"),
            )
        };
        assert_eq!(ask(&["api"]), Some(PathBuf::from("/work/site/api")));
        assert_eq!(ask(&["/other"]), Some(PathBuf::from("/other")));
        assert_eq!(ask(&["-psn_0_1"]), None);
        assert_eq!(ask(&[]), None);
    }

    #[test]
    fn opened_file_urls_resolve_folders_and_deduplicate_files_in_same_folder() {
        let root = tempfile::tempdir().unwrap();
        let proj = root.path().join("demo");
        std::fs::create_dir_all(&proj).unwrap();
        let file_a = proj.join("README.md");
        let file_b = proj.join("Cargo.toml");
        std::fs::write(&file_a, "hi").unwrap();
        std::fs::write(&file_b, "").unwrap();

        let urls = vec![
            Url::from_file_path(&file_a).unwrap(),
            Url::from_file_path(&proj).unwrap(),
            Url::from_file_path(&file_b).unwrap(),
            Url::parse("https://example.com/not-a-file").unwrap(),
        ];
        assert_eq!(paths_from_opened_urls(&urls), vec![proj]);
    }
}
