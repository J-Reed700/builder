//! Native desktop frontend for Builder built on Tauri v2.

pub mod commands;
pub mod inspect;
pub mod session_bridge;

use commands::{DesktopAppState, TauriEventSink};
use std::path::PathBuf;
use std::sync::Arc;
use tauri::Manager;

pub fn build_tauri_app() -> tauri::Builder<tauri::Wry> {
    tauri::Builder::default()
        .setup(|app| {
            let home = builder_config::home(None).unwrap_or_else(|_| PathBuf::from("."));
            let config_home =
                builder_config::location::directory(None).unwrap_or_else(|_| home.clone());
            let cwd = std::env::current_dir().ok();
            let sink = Arc::new(TauriEventSink::new(app.handle().clone()));
            let state = DesktopAppState::new(sink, home, config_home, cwd);
            app.manage(state);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_workspace_snapshot,
            commands::open_session,
            commands::send_prompt,
            commands::respond_approval,
            commands::set_preview_url,
            commands::set_inspect_mode,
            commands::pin_inspected_element,
            commands::unpin_element,
            commands::get_gateway_status,
            commands::get_active_agents,
            commands::stop_subagent,
            commands::inspect_subagent,
        ])
}

pub fn run() {
    build_tauri_app()
        .run(tauri::generate_context!())
        .expect("error while running Builder Desktop");
}
