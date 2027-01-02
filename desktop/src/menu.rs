//! The menu bar. Commands about a chat go to the page of the project in front.
//! Recent project entries and Preview Reload shortcut state are updated in-place
//! without tearing down and rebuilding the entire application menu.

use crate::{
    preview,
    projects::{self, Desktop, Project, in_front, locked, open_outside, page_of, tell},
    tray, updates,
};
use serde_json::json;
use std::{
    path::PathBuf,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tauri::{
    AppHandle, Manager,
    menu::{
        CheckMenuItemBuilder, Menu, MenuBuilder, MenuItem, MenuItemBuilder, Submenu, SubmenuBuilder,
    },
};
use url::Url;

const DOCUMENTATION: &str = "https://github.com/J-Reed700/buildog#readme";
const RECENT: &str = "recent:";

/// Live handles to dynamic menu items so we can mutate them in-place without
/// unnecessary full menu rebuild churn.
#[derive(Default)]
pub struct MenuState {
    recent_submenu: Mutex<Option<Submenu<tauri::Wry>>>,
    recent_paths: Mutex<Vec<PathBuf>>,
    preview_reload: Mutex<Option<MenuItem<tauri::Wry>>>,
    preview_reload_enabled: AtomicBool,
}

fn build_item(
    app: &AppHandle,
    id: &str,
    text: &str,
    keys: Option<&str>,
) -> tauri::Result<MenuItem<tauri::Wry>> {
    let mut builder = MenuItemBuilder::with_id(id, text);
    if let Some(keys) = keys {
        builder = builder.accelerator(keys);
    }
    builder.build(app)
}

pub fn build(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let item = |id: &str, text: &str, keys: &str| build_item(app, id, text, Some(keys));

    let paths = app
        .try_state::<Desktop>()
        .map(|desktop| desktop.recent())
        .unwrap_or_default();
    let mut recent = SubmenuBuilder::new(app, "Open Recent");
    for path in &paths {
        let display = path.display().to_string();
        recent = recent.text(format!("{RECENT}{display}"), display);
    }
    let recent = recent.enabled(!paths.is_empty()).build()?;

    let file = SubmenuBuilder::new(app, "File")
        .item(&item("new-chat", "New Chat", "CmdOrCtrl+N")?)
        .separator()
        .item(&item("open", "Open Project…", "CmdOrCtrl+O")?)
        .item(&recent)
        .separator()
        .close_window();
    #[cfg(not(target_os = "macos"))]
    let file = file.item(&item("quit", "Quit", "CmdOrCtrl+Q")?);

    // Disabled without Cmd+R when preview is closed so Cmd+R is never stolen.
    let preview_reload = MenuItemBuilder::with_id("preview-reload", "Reload Preview")
        .enabled(false)
        .build(app)?;
    let zoom_in_plus = MenuItemBuilder::with_id("zoom-in-plus", "Zoom In (+)")
        .accelerator("CmdOrCtrl+Shift+=")
        .build(app)?;
    let zoom_in_numpad = MenuItemBuilder::with_id("zoom-in-numpad", "Zoom In (Numpad +)")
        .accelerator("CmdOrCtrl+NumpadAdd")
        .build(app)?;

    let view = SubmenuBuilder::new(app, "View")
        .item(&item("preview-toggle", "Preview", "CmdOrCtrl+Shift+P")?)
        .item(&preview_reload)
        .item(&item(
            "preview-devtools",
            "Inspect Preview",
            "CmdOrCtrl+Alt+I",
        )?)
        .separator()
        .item(&item("zoom-in", "Zoom In", "CmdOrCtrl+=")?)
        .item(&zoom_in_plus)
        .item(&zoom_in_numpad)
        .item(&item("zoom-out", "Zoom Out", "CmdOrCtrl+-")?)
        .item(&item("zoom-reset", "Actual Size", "CmdOrCtrl+0")?)
        .separator()
        .item(&item("reload", "Reload Window", "CmdOrCtrl+Shift+R")?)
        .fullscreen()
        .build()?;

    let window = SubmenuBuilder::new(app, "Window")
        .minimize()
        .maximize()
        .build()?;

    let checks = app
        .try_state::<Desktop>()
        .is_none_or(|desktop| desktop.checks_for_updates());
    let help = SubmenuBuilder::new(app, "Help")
        .text("documentation", "Buildog Documentation")
        .separator()
        .text("update-check", "Check for Updates…")
        .item(
            &CheckMenuItemBuilder::with_id("update-checks", "Check Automatically")
                .checked(checks)
                .build(app)?,
        )
        .build()?;

    if let Some(state) = app.try_state::<MenuState>() {
        *locked(&state.recent_submenu) = Some(recent);
        *locked(&state.recent_paths) = paths;
        *locked(&state.preview_reload) = Some(preview_reload);
        state.preview_reload_enabled.store(false, Ordering::Relaxed);
    }

    let menu = MenuBuilder::new(app);
    #[cfg(target_os = "macos")]
    let menu = menu.item(
        &SubmenuBuilder::new(app, "Buildog")
            .about(None)
            .separator()
            .services()
            .separator()
            .hide()
            .hide_others()
            .show_all()
            .separator()
            // Not the system's own item, which quits without asking.
            .item(&item("quit", "Quit Buildog", "Cmd+Q")?)
            .build()?,
    );
    let menu = menu.item(&file.build()?);
    // Elsewhere the web view handles these keys itself, and a menu would take
    // them from it.
    #[cfg(target_os = "macos")]
    let menu = menu.item(
        &SubmenuBuilder::new(app, "Edit")
            .undo()
            .redo()
            .separator()
            .cut()
            .copy()
            .paste()
            .select_all()
            .build()?,
    );
    menu.items(&[&view, &window, &help]).build()
}

/// Update the "Open Recent" submenu in-place only when the list of recent
/// projects actually changed, avoiding full menu rebuild churn.
pub fn refresh(app: &AppHandle) {
    tray::refresh(app);
    let Some(state) = app.try_state::<MenuState>() else {
        return;
    };
    let paths = app
        .try_state::<Desktop>()
        .map(|desktop| desktop.recent())
        .unwrap_or_default();
    {
        let mut previous = locked(&state.recent_paths);
        if *previous == paths {
            return;
        }
        *previous = paths.clone();
    }
    let Some(submenu) = locked(&state.recent_submenu).clone() else {
        return;
    };
    if let Ok(existing) = submenu.items() {
        for item in existing {
            let _ = submenu.remove(&item);
        }
    }
    for path in &paths {
        let display = path.display().to_string();
        if let Ok(entry) =
            MenuItemBuilder::with_id(format!("{RECENT}{display}"), display).build(app)
        {
            let _ = submenu.append(&entry);
        }
    }
    let _ = submenu.set_enabled(!paths.is_empty());
}

/// Enable or disable the `Reload Preview` (`CmdOrCtrl+R`) menu accelerator to
/// match whether the front project currently has an open preview.
pub fn sync_preview_state(app: &AppHandle) {
    let Some(state) = app.try_state::<MenuState>() else {
        return;
    };
    let open = in_front(app).is_some_and(|project| preview::is_open(app, project.id));
    let previous = state.preview_reload_enabled.swap(open, Ordering::AcqRel);
    if previous == open {
        return;
    }
    if let Some(item) = locked(&state.preview_reload).clone() {
        let _ = item.set_enabled(open);
        let _ = item.set_accelerator(open.then_some("CmdOrCtrl+R"));
    }
}

pub fn chosen(app: &AppHandle, id: &str) {
    if tray::handle_menu_event(app, id) {
        return;
    }
    if let Some(path) = id.strip_prefix(RECENT) {
        return projects::open(app, path.into());
    }
    match id {
        "open" => return projects::choose(app),
        "quit" => return projects::quit(app),
        "update-check" => return updates::check(app),
        "update-checks" => {
            return app
                .state::<Desktop>()
                .save(|saved| saved.no_update_checks = !saved.no_update_checks);
        }
        "documentation" => {
            return open_outside(&Url::parse(DOCUMENTATION).expect("a valid address"));
        }
        _ => {}
    }
    let Some(project) = in_front(app) else { return };
    match id {
        "zoom-in" | "zoom-in-plus" | "zoom-in-numpad" => {
            zoom(app, &project, |zoom| (zoom + 0.1).min(2.0));
        }
        "zoom-out" => zoom(app, &project, |zoom| (zoom - 0.1).max(0.6)),
        "zoom-reset" => zoom(app, &project, |_| 1.0),
        "reload" => {
            if let Some(page) = page_of(app, project.id) {
                let _ = page.reload();
            }
        }
        "preview-devtools" => {
            let _ = preview::open_devtools(app, &project);
        }
        "preview-reload" => {
            // Never fire a stale preview reload when preview is closed.
            if preview::is_open(app, project.id) {
                tell(app, project.id, json!({ "type": id }));
            }
        }
        // `new-chat` and `preview-toggle` are the page's to do.
        _ => tell(app, project.id, json!({ "type": id })),
    }
}

fn zoom(app: &AppHandle, project: &Project, change: impl Fn(f64) -> f64) {
    let level = {
        let mut zoom = locked(&project.zoom);
        *zoom = change(*zoom);
        *zoom
    };
    if let Some(page) = page_of(app, project.id) {
        let _ = page.set_zoom(level);
    }
}
