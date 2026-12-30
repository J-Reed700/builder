fn main() {
    // Every command is closed to every page until a capability opens it.
    let commands = tauri_build::AppManifest::new().commands(&[
        "start_projects",
        "start_open",
        "page_ready",
        "page_theme",
        "page_activity",
        "update_install",
        "preview_open",
        "preview_close",
        "preview_reload",
        "preview_pick",
        "preview_split",
        "preview_picked",
        "preview_pick_ended",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(commands))
        .expect("build the desktop app");
}
