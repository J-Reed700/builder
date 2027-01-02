//! The menu bar. Commands about a chat go to the page of the project in front.

use crate::{
    import,
    projects::{self, Desktop, Project, in_front, locked, open_outside, page_of, tell},
    updates,
};
use serde_json::json;
use tauri::{
    AppHandle, Manager,
    menu::{CheckMenuItemBuilder, Menu, MenuBuilder, MenuItemBuilder, SubmenuBuilder},
};
use tauri_plugin_dialog::DialogExt;
use url::Url;

const DOCUMENTATION: &str = "https://github.com/J-Reed700/buildog#readme";
const RECENT: &str = "recent:";

pub fn build(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let item = |id: &str, text: &str, keys: &str| {
        MenuItemBuilder::with_id(id, text)
            .accelerator(keys)
            .build(app)
    };
    let mut recent = SubmenuBuilder::new(app, "Open Recent");
    let paths = app
        .try_state::<Desktop>()
        .map(|desktop| desktop.recent())
        .unwrap_or_default();
    for path in &paths {
        let path = path.display().to_string();
        recent = recent.text(format!("{RECENT}{path}"), path);
    }
    let recent = recent.enabled(!paths.is_empty()).build()?;

    let file = SubmenuBuilder::new(app, "File")
        .item(&item("new-chat", "New Chat", "CmdOrCtrl+N")?)
        .separator()
        .item(&item("open", "Open Project…", "CmdOrCtrl+O")?)
        .item(&recent)
        .text("import", "Import from Builder…")
        .separator()
        .close_window();
    #[cfg(not(target_os = "macos"))]
    let file = file
        .separator()
        .item(&item("settings", "Settings…", "CmdOrCtrl+,")?)
        .item(&item("quit", "Quit", "CmdOrCtrl+Q")?);
    let view = SubmenuBuilder::new(app, "View")
        .item(&item("preview-toggle", "Preview", "CmdOrCtrl+Shift+P")?)
        .item(&item("preview-reload", "Reload Preview", "CmdOrCtrl+R")?)
        .separator()
        .item(&item("zoom-in", "Zoom In", "CmdOrCtrl+=")?)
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

    let menu = MenuBuilder::new(app);
    #[cfg(target_os = "macos")]
    let menu = menu.item(
        &SubmenuBuilder::new(app, "Buildog")
            .about(None)
            .separator()
            .item(&item("settings", "Settings…", "Cmd+,")?)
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

/// Rebuild the menu after the list of projects changed.
pub fn refresh(app: &AppHandle) {
    if let Err(error) = build(app).and_then(|menu| app.set_menu(menu)) {
        eprintln!("Could not update the menu: {error}");
    }
}

pub fn chosen(app: &AppHandle, id: &str) {
    if let Some(path) = id.strip_prefix(RECENT) {
        return projects::open(app, path.into());
    }
    match id {
        "open" => return projects::choose(app),
        "quit" => return projects::quit(app),
        "import" => return import::ask(app),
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
    let Some(project) = in_front(app) else {
        if id == "settings" {
            let message = app
                .dialog()
                .message("Open a project to see its settings and your model servers.")
                .title("No project is open");
            projects::message(app, message, |_| ());
        }
        return;
    };
    match id {
        "zoom-in" => zoom(app, &project, |zoom| (zoom + 0.1).min(2.0)),
        "zoom-out" => zoom(app, &project, |zoom| (zoom - 0.1).max(0.6)),
        "zoom-reset" => zoom(app, &project, |_| 1.0),
        "reload" => {
            if let Some(page) = page_of(app, project.id) {
                let _ = page.reload();
            }
        }
        // `settings`, `new-chat`, `preview-toggle` and `preview-reload` are the
        // page's to do.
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
