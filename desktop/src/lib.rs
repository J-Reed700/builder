//! Buildog in a native window. Each project has a window, and the window shows
//! the browser client served by a `RemoteControl` host inside this process, so
//! chats behave as they do in a browser. This package adds what a browser tab
//! lacks: opening projects, menus, the Dock, and a live preview of the user's app.

mod commands;
mod import;
mod menu;
mod preview;
mod projects;
mod saved;
#[cfg(unix)]
pub mod shell_env;
mod updates;

use anyhow::{Context, Result};
use projects::Desktop;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, RunEvent};

pub fn run() -> Result<()> {
    let desktop = Desktop::load()?;
    let builder = tauri::Builder::default();
    #[cfg(target_os = "macos")]
    let builder = builder.on_web_content_process_terminate(projects::revive);
    let app = builder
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
            commands::page_projects,
            commands::page_open_project,
            commands::page_reveal,
            commands::update_install,
            commands::preview_open,
            commands::preview_close,
            commands::preview_reload,
            commands::preview_pick,
            commands::preview_split,
            commands::preview_detect_ports,
            commands::preview_navigate,
            commands::preview_picked,
            commands::preview_pick_ended,
        ])
        .on_window_event(projects::on_window_event)
        .setup(|app| {
            import::offer(app.handle(), open_first);
            updates::watch(app.handle());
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
        RunEvent::Exit => projects::shut_down(app),
        _ => {}
    });
    Ok(())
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
}
