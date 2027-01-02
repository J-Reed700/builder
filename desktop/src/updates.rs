//! New versions of the app. One is downloaded while the app is used and waits
//! until the user restarts, so an update never gets in the way of a run.
//! Download progress and release notes stream to pages via structured desktop
//! events, and users may skip a version persistently.

use crate::projects::{self, Desktop, locked};
use serde_json::json;
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_updater::{Update, UpdaterExt};

const FIRST_CHECK: Duration = Duration::from_secs(10);
const BETWEEN_CHECKS: Duration = Duration::from_secs(24 * 60 * 60);
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(80);

struct ReadyUpdate {
    update: Update,
    bytes: Vec<u8>,
}

#[derive(Default)]
pub struct Updates {
    /// The version that is downloaded and ready to install.
    ready: Mutex<Option<ReadyUpdate>>,
    /// Held while one is looked for, so that asking twice downloads it once.
    checking: tokio::sync::Mutex<()>,
}

impl Updates {
    pub fn version(&self) -> Option<String> {
        let ready = locked(&self.ready);
        ready.as_ref().map(|item| item.update.version.clone())
    }

    pub fn body(&self) -> Option<String> {
        let ready = locked(&self.ready);
        ready.as_ref().and_then(|item| item.update.body.clone())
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
                && let Err(error) = fetch(&app, false).await
            {
                eprintln!("Could not check for updates: {error}");
            }
            tokio::time::sleep(BETWEEN_CHECKS).await;
        }
    });
}

/// Download the newest version, if it is not this one (and not skipped during
/// background checks), streaming progress to all pages. Returns the ready version.
async fn fetch(app: &AppHandle, interactive: bool) -> tauri_plugin_updater::Result<Option<String>> {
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
    let body = update.body.clone();
    let desktop = app.state::<Desktop>();
    if !interactive && desktop.skipped_update_version().as_deref() == Some(version.as_str()) {
        return Ok(None);
    }
    if interactive && desktop.skipped_update_version().as_deref() == Some(version.as_str()) {
        desktop.save(|saved| saved.skipped_update_version = None);
    }

    if updates.version().as_ref() != Some(&version) {
        let downloaded = Arc::new(AtomicU64::new(0));
        let last_emit = Arc::new(Mutex::new(Instant::now() - PROGRESS_EMIT_INTERVAL));
        let app_progress = app.clone();
        let version_progress = version.clone();
        let body_progress = body.clone();
        let downloaded_progress = downloaded.clone();
        let last_emit_progress = last_emit.clone();

        projects::tell_all(
            app,
            json!({
                "type": "update-progress",
                "version": version,
                "body": body,
                "downloaded": 0u64,
                "total": Option::<u64>::None,
                "phase": "downloading",
            }),
        );

        let download_result = update
            .download(
                move |chunk_length, content_length| {
                    let so_far = downloaded_progress
                        .fetch_add(chunk_length as u64, Ordering::Relaxed)
                        + chunk_length as u64;
                    let mut last = locked(&last_emit_progress);
                    let now = Instant::now();
                    if now.duration_since(*last) >= PROGRESS_EMIT_INTERVAL
                        || content_length.is_some_and(|total| so_far >= total)
                    {
                        *last = now;
                        projects::tell_all(
                            &app_progress,
                            json!({
                                "type": "update-progress",
                                "version": version_progress,
                                "body": body_progress,
                                "downloaded": so_far,
                                "total": content_length,
                                "phase": "downloading",
                            }),
                        );
                    }
                },
                || {},
            )
            .await;

        let bytes = match download_result {
            Ok(bytes) => bytes,
            Err(error) => {
                let so_far = downloaded.load(Ordering::Relaxed);
                projects::tell_all(
                    app,
                    json!({
                        "type": "update-progress",
                        "version": version,
                        "body": body,
                        "downloaded": so_far,
                        "total": Option::<u64>::None,
                        "phase": "error",
                        "error": error.to_string(),
                    }),
                );
                return Err(error);
            }
        };

        let total_bytes = bytes.len() as u64;
        *locked(&updates.ready) = Some(ReadyUpdate { update, bytes });
        projects::tell_all(
            app,
            json!({
                "type": "update-progress",
                "version": version,
                "body": body,
                "downloaded": total_bytes,
                "total": total_bytes,
                "phase": "ready",
            }),
        );
        projects::tell_all(
            app,
            json!({ "type": "update", "version": version, "body": body }),
        );
    }
    Ok(Some(version))
}

/// Persist the skipped update version and hide the ready banner across pages.
pub fn skip(app: &AppHandle, version: &str) {
    let trimmed = version.trim();
    if trimmed.is_empty() {
        return;
    }
    app.state::<Desktop>()
        .save(|saved| saved.skipped_update_version = Some(trimmed.to_owned()));
    {
        let updates = app.state::<Updates>();
        let mut ready = locked(&updates.ready);
        if ready
            .as_ref()
            .is_some_and(|item| item.update.version == trimmed)
        {
            *ready = None;
        }
    }
    projects::tell_all(app, json!({ "type": "update", "version": null }));
}

/// The menu's "Check for Updates…", which always answers.
pub fn check(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let (kind, title, text) = match fetch(&app, true).await {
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
        app.dialog()
            .message(text)
            .title(title)
            .kind(kind)
            .show(|_| {});
    });
}

fn offer(app: &AppHandle, version: &str) {
    let handle = app.clone();
    app.dialog()
        .message("Restart Buildog to finish the update.")
        .title(format!("Buildog {version} is ready"))
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Restart".into(),
            "Later".into(),
        ))
        .show(move |restart| {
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
            let Some(item) = ready else { return };
            match item.update.install(&item.bytes) {
                Ok(()) => handle.request_restart(),
                Err(error) => {
                    *locked(&handle.state::<Updates>().ready) = Some(item);
                    handle
                        .dialog()
                        .message(error.to_string())
                        .title("Could not install the update")
                        .kind(MessageDialogKind::Error)
                        .show(|_| {});
                }
            }
        });
    });
}
