fn main() {
    // Every command is closed to every page until a capability opens it.
    let commands = tauri_build::AppManifest::new().commands(&[
        "start_projects",
        "start_open",
        "start_pin_project",
        "start_remove_project",
        "start_reveal",
        "start_theme",
        "page_ready",
        "page_theme",
        "page_activity",
        "page_projects",
        "page_open_project",
        "page_reveal",
        "update_install",
        "preview_open",
        "preview_close",
        "preview_reload",
        "preview_pick",
        "preview_split",
        "preview_detect_ports",
        "preview_navigate",
        "preview_picked",
        "preview_pick_ended",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(commands))
        .expect("build the desktop app");
}
