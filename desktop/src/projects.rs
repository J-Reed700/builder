//! The open projects: a window and a host for each.

use crate::{commands, menu, saved::Saved};
use anyhow::{Context, Result, ensure};
use builder::remote::{RemoteControl, RemoteOptions};
use builder_app::agent::ApprovalMode;
use std::{
    collections::BTreeMap,
    net::Ipv4Addr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering},
    },
};
use tauri::{
    AppHandle, LogicalPosition, Manager, UserAttentionType, Webview, WebviewUrl, Window,
    WindowEvent,
    async_runtime::JoinHandle,
    utils::config::BackgroundThrottlingPolicy,
    webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder},
    window::{Color, WindowBuilder},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::net::TcpListener;
use url::Url;

const START: &str = "start";
const DEFAULT_SIZE: (f64, f64) = (1280.0, 840.0);
pub const SMALLEST: (f64, f64) = (560.0, 480.0);
/// The page's own background in each theme, which the title bar and an empty
/// window share with it.
const DARK: Color = Color(0x0b, 0x0d, 0x12, 0xff);
const LIGHT: Color = Color(0xf6, 0xf7, 0xfb, 0xff);

pub fn background(light: bool) -> Color {
    if light { LIGHT } else { DARK }
}

pub struct Project {
    pub id: u32,
    pub workspace: PathBuf,
    pub control: RemoteControl,
    pub zoom: Mutex<f64>,
    /// The chat's share of the window while the preview is open.
    pub share: Mutex<f64>,
    /// Whether the user explicitly started element picking in the preview.
    pub picking: AtomicBool,
    /// Requests that wait for the user's approval.
    waiting: AtomicUsize,
    server: JoinHandle<()>,
}

impl Project {
    pub fn name(&self) -> String {
        self.workspace.file_name().map_or_else(
            || self.workspace.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        )
    }

    /// Stop what runs, let it save, and close the port.
    async fn stop(&self) {
        self.control.shutdown().await;
        self.server.abort();
    }
}

pub struct Desktop {
    home: PathBuf,
    config_home: PathBuf,
    saved: Mutex<Saved>,
    projects: Mutex<BTreeMap<u32, Arc<Project>>>,
    /// The closed ones, which may still be saving.
    closing: Mutex<Vec<JoinHandle<()>>>,
    next: AtomicU32,
    /// Held while a project opens, so that asking twice opens it once.
    opening: tokio::sync::Mutex<()>,
}

/// These locks are held only to read or change a value, never while talking to
/// a window: that waits for the main thread, which may be waiting for the lock.
pub fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Desktop {
    /// Find Buildog's folders and tidy them, as the command line does.
    pub fn load() -> Result<Self> {
        let chosen = std::env::var_os("BUILDER_HOME").map(PathBuf::from);
        let home = builder_config::home(chosen.clone())?;
        let config_home = builder_config::location::directory(chosen.as_deref())?;
        builder_provider::local_server::set_default_home(home.clone());
        builder_config::location::migrate_legacy(&home, &config_home)?;
        builder_config::ensure_home(&home)?;
        Ok(Self {
            saved: Mutex::new(Saved::load(&home)),
            home,
            config_home,
            projects: Mutex::default(),
            closing: Mutex::default(),
            next: AtomicU32::new(1),
            opening: tokio::sync::Mutex::default(),
        })
    }

    pub fn project(&self, id: u32) -> Option<Arc<Project>> {
        locked(&self.projects).get(&id).cloned()
    }

    fn all(&self) -> Vec<Arc<Project>> {
        locked(&self.projects).values().cloned().collect()
    }

    /// The folders opened before that still exist, the latest first.
    pub fn recent(&self) -> Vec<PathBuf> {
        let paths: Vec<_> = locked(&self.saved)
            .projects
            .iter()
            .map(|project| project.path.clone())
            .collect();
        paths.into_iter().filter(|path| path.is_dir()).collect()
    }

    pub fn last_preview(&self, workspace: &Path) -> Option<String> {
        locked(&self.saved).project(workspace)?.preview.clone()
    }

    pub fn checks_for_updates(&self) -> bool {
        !locked(&self.saved).no_update_checks
    }

    pub fn save(&self, change: impl FnOnce(&mut Saved)) {
        let mut saved = locked(&self.saved);
        change(&mut saved);
        saved.store(&self.home);
    }

    fn host(&self, workspace: PathBuf, origin: String) -> Result<RemoteControl> {
        if let Ok(config) = builder_config::Config::load(&self.config_home)
            && let Ok(mut store) = builder_store::Store::open(&self.home)
        {
            builder_app::bootstrap::startup::expire_images(&mut store, &config);
        }
        RemoteControl::new(RemoteOptions {
            home: self.home.clone(),
            config_home: self.config_home.clone(),
            workspace,
            profile: None,
            flags: Default::default(),
            // The most a chat may be given. The page starts each one on Ask.
            approval: ApprovalMode::Trust,
            max_rounds: None,
            origin,
        })
    }
}

/// The project a window or web view belongs to, by its label: `page-3` is part
/// of project 3.
pub fn id_of(label: &str) -> Option<u32> {
    let (kind, id) = label.rsplit_once('-')?;
    ["project", "page", "preview"]
        .contains(&kind)
        .then(|| id.parse().ok())?
}

pub fn window_of(app: &AppHandle, id: u32) -> Option<Window> {
    app.get_window(&format!("project-{id}"))
}

pub fn page_of(app: &AppHandle, id: u32) -> Option<Webview> {
    app.get_webview(&format!("page-{id}"))
}

/// Tell a project's page that something happened; `areas/desktop.js` listens.
pub fn tell(app: &AppHandle, id: u32, message: serde_json::Value) {
    if let Some(page) = page_of(app, id) {
        // JSON is JavaScript, so the message needs no further quoting.
        let _ = page.eval(format!(
            "window.dispatchEvent(new CustomEvent('desktop', {{ detail: {message} }}))"
        ));
    }
}

/// Tell every project's page.
pub fn tell_all(app: &AppHandle, message: serde_json::Value) {
    for project in app.state::<Desktop>().all() {
        tell(app, project.id, message.clone());
    }
}

/// The project in front, for a menu command. An open menu can hold the focus
/// itself, so a single project always counts as in front.
pub fn in_front(app: &AppHandle) -> Option<Arc<Project>> {
    let mut all = app.state::<Desktop>().all();
    let focused = all.iter().position(|project| {
        window_of(app, project.id).is_some_and(|window| window.is_focused().unwrap_or(false))
    });
    match focused {
        Some(at) => Some(all.swap_remove(at)),
        None if all.len() == 1 => all.pop(),
        None => None,
    }
}

fn focus(window: &Window) {
    let _ = window.unminimize();
    let _ = window.show();
    let _ = window.set_focus();
}

/// Bring the app to the front: a project's window, or the list of projects.
pub fn focus_any(app: &AppHandle) {
    let project = in_front(app).or_else(|| app.state::<Desktop>().all().pop());
    match project.and_then(|project| window_of(app, project.id)) {
        Some(window) => focus(&window),
        None => show_start(app),
    }
}

/// The window that lists the projects opened before.
pub fn show_start(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move { start_window(&app).await });
}

async fn start_window(app: &AppHandle) -> Option<Window> {
    if app.get_window(START).is_none() {
        let built = tauri::WebviewWindowBuilder::new(app, START, WebviewUrl::default())
            .title("Buildog")
            .inner_size(560.0, 520.0)
            .resizable(false)
            .center()
            .build();
        if let Err(error) = built {
            eprintln!("Could not open the window: {error}");
        }
    }
    let window = app.get_window(START)?;
    focus(&window);
    Some(window)
}

/// Ask for a folder and open it.
pub fn choose(app: &AppHandle) {
    let handle = app.clone();
    app.dialog()
        .file()
        .set_title("Open a project")
        .pick_folder(move |folder| {
            if let Some(path) = folder.and_then(|folder| folder.into_path().ok()) {
                open(&handle, path);
            }
        });
}

/// Open a project in its own window, or bring that window to the front.
pub fn open(app: &AppHandle, path: PathBuf) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(error) = open_project(&app, &path).await {
            let project = in_front(&app).or_else(|| app.state::<Desktop>().all().pop());
            let window = match project {
                Some(project) => window_of(&app, project.id),
                None => start_window(&app).await,
            };
            let mut message = app
                .dialog()
                .message(format!("{error:#}"))
                .title("Could not open the project")
                .kind(MessageDialogKind::Error);
            if let Some(window) = window {
                message = message.parent(&window);
            }
            message.show(|_| {});
        }
    });
}

async fn open_project(app: &AppHandle, path: &Path) -> Result<()> {
    let desktop = app.state::<Desktop>();
    let _one_at_a_time = desktop.opening.lock().await;
    let workspace =
        dunce::canonicalize(path).with_context(|| format!("{} does not exist", path.display()))?;
    ensure!(
        workspace.is_dir(),
        "{} is not a folder",
        workspace.display()
    );
    if let Some(open) = desktop.all().iter().find(|p| p.workspace == workspace) {
        if let Some(window) = window_of(app, open.id) {
            focus(&window);
        }
        return Ok(());
    }

    let port = locked(&desktop.saved)
        .project(&workspace)
        .and_then(|project| project.port);
    let listener = listen(port).await?;
    let port = listener.local_addr()?.port();
    let origin = Url::parse(&format!("http://{}:{port}/", Ipv4Addr::LOCALHOST))?;
    let control = desktop.host(workspace.clone(), origin.origin().ascii_serialization())?;
    let router = control.router();
    let project = Arc::new(Project {
        id: desktop.next.fetch_add(1, Ordering::Relaxed),
        workspace: workspace.clone(),
        control,
        zoom: Mutex::new(1.0),
        share: Mutex::new(0.5),
        picking: AtomicBool::new(false),
        waiting: AtomicUsize::new(0),
        server: tauri::async_runtime::spawn(async move {
            if let Err(error) = axum::serve(listener, router).await {
                eprintln!("The project's server stopped: {error}");
            }
        }),
    });
    locked(&desktop.projects).insert(project.id, project.clone());
    if let Err(error) = open_window(app, &project, &origin) {
        locked(&desktop.projects).remove(&project.id);
        project.stop().await;
        return Err(error);
    }
    desktop.save(|saved| saved.opened(&workspace).port = Some(port));
    menu::refresh(app);
    if let Some(start) = app.get_window(START) {
        let _ = start.close();
    }
    Ok(())
}

/// Listen on this computer only: on `port` when it is free, else on any.
async fn listen(port: Option<u16>) -> Result<TcpListener> {
    if let Some(port) = port
        && let Ok(listener) = TcpListener::bind((Ipv4Addr::LOCALHOST, port)).await
    {
        return Ok(listener);
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("Could not open a local port")
}

fn open_window(app: &AppHandle, project: &Project, origin: &Url) -> Result<()> {
    let id = project.id;
    let (size, light) = {
        let desktop = app.state::<Desktop>();
        let saved = locked(&desktop.saved);
        (saved.window.unwrap_or(DEFAULT_SIZE), saved.light)
    };
    let builder = WindowBuilder::new(app, format!("project-{id}"))
        .title(project.name())
        .inner_size(size.0, size.1)
        .min_inner_size(SMALLEST.0, SMALLEST.1)
        .background_color(background(light.unwrap_or(false)))
        // Shown once the page is there, so that no blank window flashes.
        .visible(false);
    #[cfg(target_os = "macos")]
    let builder = builder.title_bar_style(tauri::TitleBarStyle::Transparent);
    let window = builder.build()?;

    let (own, downloads, shown) = (origin.clone(), app.clone(), window.clone());
    let page = WebviewBuilder::new(format!("page-{id}"), WebviewUrl::External(origin.clone()))
        .initialization_script(introduction(project, light))
        .background_color(background(light.unwrap_or(false)))
        .auto_resize()
        .devtools(cfg!(debug_assertions))
        // Runs report themselves while the window is behind another one.
        .background_throttling(BackgroundThrottlingPolicy::Disabled)
        .on_navigation(move |to| to.origin() == own.origin() || to.scheme() == "about")
        .on_new_window(|url, _| {
            open_outside(&url);
            NewWindowResponse::Deny
        })
        .on_download(move |_, event| {
            if let DownloadEvent::Finished { success, .. } = event {
                let text = if success {
                    "Saved to your Downloads folder."
                } else {
                    "Could not save the file."
                };
                tell(
                    &downloads,
                    id,
                    serde_json::json!({ "type": "notice", "text": text }),
                );
            }
            true
        })
        .on_page_load(move |_, load| {
            if load.event() == PageLoadEvent::Finished {
                let _ = shown.show();
            }
        });
    if let Err(error) = window.add_child(page, LogicalPosition::new(0.0, 0.0), window.inner_size()?)
    {
        let _ = window.destroy();
        return Err(error.into());
    }
    Ok(())
}

/// What the page knows before it starts. The presence of `builderDesktop` is
/// how it knows that it runs in this app.
fn introduction(project: &Project, light: Option<bool>) -> String {
    let token = serde_json::json!(project.control.token());
    let mut script = format!(
        "Object.defineProperty(window, 'builderDesktop', {{ value: Object.freeze({{ \
           token: {token}, \
           invoke: (command, args) => window.__TAURI_INTERNALS__.invoke(command, args) }}) }});"
    );
    if let Some(light) = light {
        // The page keeps its theme by address, and each project has its own. A
        // window starts with the theme chosen last in any of them.
        let theme = if light { "light" } else { "dark" };
        script.push_str(&format!(
            "if (!sessionStorage.getItem('themed')) {{ \
               sessionStorage.setItem('themed', '1'); \
               localStorage.setItem('builder-remote-theme', '{theme}'); }}"
        ));
    }
    script
}

/// Open a link in the user's browser, or their mail program.
pub fn open_outside(url: &Url) {
    if matches!(url.scheme(), "http" | "https" | "mailto")
        && let Err(error) = open::that_detached(url.as_str())
    {
        eprintln!("Could not open {url}: {error}");
    }
}

pub fn on_window_event(window: &Window, event: &WindowEvent) {
    let (app, label) = (window.app_handle(), window.label());
    let desktop = app.state::<Desktop>();
    let Some(project) = id_of(label).and_then(|id| desktop.project(id)) else {
        return;
    };
    match event {
        WindowEvent::Resized(_) => {
            if let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor())
                && !window.is_fullscreen().unwrap_or(false)
                && !window.is_minimized().unwrap_or(false)
            {
                let size = size.to_logical::<f64>(scale);
                locked(&desktop.saved).window = Some((size.width, size.height));
            }
        }
        WindowEvent::CloseRequested { api, .. } if project.control.is_working() => {
            api.prevent_close();
            let closing = window.clone();
            confirm_stop(window, &project.name(), "Stop and Close", move || {
                // While there is still a window to update the icon through.
                note_activity(&project, 0, false);
                commands::show_waiting(closing.app_handle());
                let _ = closing.destroy();
            });
        }
        WindowEvent::Destroyed => {
            locked(&desktop.projects).remove(&project.id);
            desktop.save(|_| ());
            let stopping = tauri::async_runtime::spawn(async move { project.stop().await });
            let mut closing = locked(&desktop.closing);
            closing.retain(|h| !h.inner().is_finished());
            closing.push(stopping);
        }
        _ => {}
    }
}

/// Ask in `window` before stopping a run. Nothing is asked twice: `then` stops it.
fn confirm_stop(window: &Window, name: &str, stop: &str, then: impl FnOnce() + Send + 'static) {
    window
        .dialog()
        .message(
            "The run stops. Everything finished so far is saved, and you can continue it later.",
        )
        .title(format!("Buildog is still working in {name}"))
        .kind(MessageDialogKind::Warning)
        .parent(window)
        .buttons(MessageDialogButtons::OkCancelCustom(
            stop.into(),
            "Keep Working".into(),
        ))
        .show(|stop| {
            if stop {
                then();
            }
        });
}

/// Do `then`, which ends the app, after asking when a run would stop.
pub fn when_idle(app: &AppHandle, stop: &str, then: impl FnOnce() + Send + 'static) {
    let mut working = app.state::<Desktop>().all();
    working.retain(|project| project.control.is_working());
    let Some(window) = working.first().and_then(|p| window_of(app, p.id)) else {
        return then();
    };
    let names: Vec<_> = working.iter().map(|project| project.name()).collect();
    focus(&window);
    confirm_stop(&window, &names.join(" and "), stop, then);
}

pub fn quit(app: &AppHandle) {
    let handle = app.clone();
    when_idle(app, "Stop and Quit", move || handle.exit(0));
}

/// Stop every host before the process ends, so that no run is cut off while it
/// saves. Closing the last window also ends it, except on a Mac.
pub fn shut_down(app: &AppHandle) {
    let desktop = app.state::<Desktop>();
    desktop.save(|_| ());
    let projects = std::mem::take(&mut *locked(&desktop.projects));
    let mut stopping = std::mem::take(&mut *locked(&desktop.closing));
    stopping.extend(
        projects
            .into_values()
            .map(|project| tauri::async_runtime::spawn(async move { project.stop().await })),
    );
    tauri::async_runtime::block_on(async {
        for project in stopping {
            let _ = project.await;
        }
    });
}

/// How many requests wait for the user, over every project.
pub fn waiting(app: &AppHandle) -> usize {
    let all = app.state::<Desktop>().all();
    all.iter().map(|p| p.waiting.load(Ordering::Relaxed)).sum()
}

/// Note a project's activity. Returns how to get the user's attention for it.
pub fn note_activity(
    project: &Project,
    waiting: usize,
    finished: bool,
) -> Option<UserAttentionType> {
    let before = project.waiting.swap(waiting, Ordering::Relaxed);
    if waiting > before {
        // Nothing moves until they answer, and the request runs out.
        Some(UserAttentionType::Critical)
    } else if finished {
        Some(UserAttentionType::Informational)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_label_names_its_project() {
        assert_eq!(id_of("project-3"), Some(3));
        assert_eq!(id_of("page-12"), Some(12));
        assert_eq!(id_of("preview-1"), Some(1));
        assert_eq!(id_of("start"), None);
        assert_eq!(id_of("other-1"), None);
        assert_eq!(id_of("page-x"), None);
    }

    #[test]
    fn a_taken_port_is_replaced() {
        tauri::async_runtime::block_on(async {
            let first = listen(None).await.unwrap();
            let port = first.local_addr().unwrap().port();
            let second = listen(Some(port)).await.unwrap();
            assert_ne!(second.local_addr().unwrap().port(), port);
            drop(second);
            drop(first);
            let again = listen(Some(port)).await.unwrap();
            assert_eq!(again.local_addr().unwrap().port(), port);
        });
    }
}
