//! New versions of the app. One is downloaded while the app is used and waits
//! until the user restarts, so an update never gets in the way of a run.

use crate::projects::{self, Desktop, locked};
use serde_json::json;
use std::{sync::Mutex, time::Duration};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Update, UpdaterExt};

const FIRST_CHECK: Duration = Duration::from_secs(10);
const BETWEEN_CHECKS: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Default)]
pub struct Updates {
    /// The version that is downloaded and ready to install.
    ready: Mutex<Option<(Update, Vec<u8>)>>,
    /// Held while one is looked for, so that asking twice downloads it once.
    checking: tokio::sync::Mutex<()>,
}

impl Updates {
    pub fn version(&self) -> Option<String> {
        let ready = locked(&self.ready);
        ready.as_ref().map(|(update, _)| update.version.clone())
    }
}

/// Look for a new version now and then, unless the user turned that off. A
/// build for development is left alone.
pub fn watch(app: &AppHandle) {
    if cfg!(debug_assertions) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK).await;
        loop {
            if app.state::<Desktop>().checks_for_updates()
                && let Err(error) = fetch(&app).await
            {
                eprintln!("Could not check for updates: {error}");
            }
            tokio::time::sleep(BETWEEN_CHECKS).await;
        }
    });
}

/// Download the newest version, if it is not this one, and tell the pages.
/// Returns the version that is ready.
async fn fetch(app: &AppHandle) -> tauri_plugin_updater::Result<Option<String>> {
    let updates = app.state::<Updates>();
    let _one_at_a_time = updates.checking.lock().await;
    let handle = app.clone();
    let updater = app
        .updater_builder()
        // Windows ends the app as soon as the installer starts.
        .on_before_exit(move || projects::shut_down(&handle))
        .build()?;
    let Some(update) = updater.check().await? else {
        return Ok(updates.version());
    };
    let version = update.version.clone();
    if updates.version().as_ref() != Some(&version) {
        let bytes = update.download(|_, _| {}, || {}).await?;
        *locked(&updates.ready) = Some((update, bytes));
        projects::tell_all(app, json!({ "type": "update", "version": version }));
    }
    Ok(Some(version))
}

/// The menu's "Check for Updates…", which always answers.
pub fn check(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let (kind, title, text) = match fetch(&app).await {
            Ok(Some(version)) => return offer(&app, &version),
            Ok(None) => (
                MessageDialogKind::Info,
                "Buildog is up to date",
                format!("You have version {}.", app.package_info().version),
            ),
            Err(error) => (
                MessageDialogKind::Error,
                "Could not check for updates",
                error.to_string(),
            ),
        };
        let message = app.dialog().message(text).title(title).kind(kind);
        projects::message(&app, message, |_| {});
    });
}

fn offer(app: &AppHandle, version: &str) {
    let handle = app.clone();
    let question = app
        .dialog()
        .message("Restart Buildog to finish the update.")
        .title(format!("Buildog {version} is ready"))
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Restart".into(),
            "Later".into(),
        ));
    projects::message(app, question, move |restart| {
        if restart {
            install(&handle);
        }
    });
}

/// Install the version that is ready and start it, after asking when a run
/// would stop.
pub fn install(app: &AppHandle) {
    let handle = app.clone();
    projects::when_idle(app, "Stop and Update", move || {
        // The system may ask for a password, which must not block the windows.
        tauri::async_runtime::spawn_blocking(move || {
            let ready = locked(&handle.state::<Updates>().ready).take();
            let Some((update, bytes)) = ready else { return };
            match update.install(&bytes) {
                Ok(()) => handle.request_restart(),
                Err(error) => {
                    *locked(&handle.state::<Updates>().ready) = Some((update, bytes));
                    let problem = handle
                        .dialog()
                        .message(error.to_string())
                        .title("Could not install the update")
                        .kind(MessageDialogKind::Error);
                    projects::message(&handle, problem, |_| {});
                }
            }
        });
    });
}
