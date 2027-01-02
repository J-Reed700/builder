//! Builder's settings and chats, from before it was called Buildog. The app
//! offers to bring them over, since a start that finds none of them looks like
//! a start that lost them.

use crate::projects::{self, Desktop};
use anyhow::Result;
use builder_config::migrate::{MigrationOptions, MigrationReport, pending};
use tauri::{AppHandle, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

/// Offer to import what Builder left, unless there is nothing or the user said
/// no before, and go on with `then`.
pub fn offer(app: &AppHandle, then: impl FnOnce(&AppHandle) + Send + 'static) {
    let desktop = app.state::<Desktop>();
    if desktop.declined_import() || pending(&desktop.legacy()).is_empty() {
        return then(app);
    }
    let handle = app.clone();
    let question = app
        .dialog()
        .message(
            "Builder is now called Buildog. Your model servers, settings, chats and memories are still in Builder's folders.\n\nBuildog can copy them here. Builder's own files stay as they are.",
        )
        .title("Bring over your settings and chats?")
        .kind(MessageDialogKind::Info)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Bring Them Over".into(),
            "Not Now".into(),
        ));
    projects::message(app, question, move |yes| {
        if yes {
            run(&handle, then);
        } else {
            handle
                .state::<Desktop>()
                .save(|saved| saved.declined_import = true);
            then(&handle);
        }
    });
}

/// Import from the menu, which also works after "Not Now". The chats can only
/// be replaced while no project has them open.
pub fn ask(app: &AppHandle) {
    let desktop = app.state::<Desktop>();
    let message = if pending(&desktop.legacy()).is_empty() {
        "There is nothing from Builder left to bring over."
    } else if projects::any_open(app) {
        "Close the open projects first, then choose this again from the File menu."
    } else {
        desktop.save(|saved| saved.declined_import = false);
        return offer(app, |_| ());
    };
    say(
        app,
        "Import from Builder",
        message,
        MessageDialogKind::Info,
        |_| (),
    );
}

fn run(app: &AppHandle, then: impl FnOnce(&AppHandle) + Send + 'static) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let worker = app.clone();
        let done =
            tauri::async_runtime::spawn_blocking(move || worker.state::<Desktop>().bring_over())
                .await;
        let (title, message, kind) = match done {
            Ok(Ok(report)) => {
                projects::reload_start(&app);
                match kept(&report) {
                    Some(kept) => (
                        "Brought over, with exceptions",
                        kept,
                        MessageDialogKind::Info,
                    ),
                    None => return then(&app),
                }
            }
            Ok(Err(error)) => (
                "Could not bring everything over",
                format!(
                    "{error:#}\n\nNothing of Builder's was changed. Buildog asks again when it next starts."
                ),
                MessageDialogKind::Error,
            ),
            Err(error) => (
                "Could not bring everything over",
                error.to_string(),
                MessageDialogKind::Error,
            ),
        };
        say(&app, title, &message, kind, then);
    });
}

fn say(
    app: &AppHandle,
    title: &str,
    message: &str,
    kind: MessageDialogKind,
    then: impl FnOnce(&AppHandle) + Send + 'static,
) {
    let handle = app.clone();
    let message = app.dialog().message(message).title(title).kind(kind);
    projects::message(app, message, move |_| then(&handle));
}

/// What was left alone because Buildog already had its own.
fn kept(report: &MigrationReport) -> Option<String> {
    let has = |name: &str| {
        report
            .skipped_existing
            .iter()
            .any(|path| path.file_name().is_some_and(|file| file == name))
    };
    let what = match (has("buildog.sqlite3"), has("config.toml")) {
        (true, true) => "chats and settings",
        (true, false) => "chats",
        (false, true) => "settings",
        (false, false) => return None,
    };
    Some(format!(
        "Buildog already has {what} of its own, so Builder's {what} were not copied over them. To replace them, close Buildog and run `buildog migrate --force` in a terminal."
    ))
}

impl Desktop {
    /// Import, and use the list of projects that came with it.
    fn bring_over(&self) -> Result<MigrationReport> {
        let report = builder::legacy::bring_over(&self.legacy(), MigrationOptions::default())?;
        self.adopt_projects();
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_was_kept_is_named() {
        let report = |files: &[&str]| MigrationReport {
            skipped_existing: files
                .iter()
                .map(|file| format!("/x/{file}").into())
                .collect(),
            ..MigrationReport::default()
        };
        assert_eq!(kept(&report(&["desktop.json", "remote-token"])), None);
        assert!(
            kept(&report(&["config.toml"]))
                .unwrap()
                .contains("Builder's settings")
        );
        let both = report(&["config.toml", "buildog.sqlite3"]);
        assert!(kept(&both).unwrap().contains("chats and settings"));
    }
}
