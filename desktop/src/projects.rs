//! The open projects: a window and a host for each.

use crate::{
    commands, menu,
    preview::{self, ViewportState},
    saved::{Saved, ThemePreference, WindowBounds},
    tray,
};
use anyhow::{Context, Result, bail, ensure};
use builder::remote::{RemoteControl, RemoteOptions, has_uncommitted_changes};
use builder_app::agent::ApprovalMode;
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    net::Ipv4Addr,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, DragDropEvent, Emitter, EventTarget, LogicalPosition, LogicalSize, Manager, Theme,
    UserAttentionType, Webview, WebviewUrl, Window, WindowEvent,
    async_runtime::JoinHandle,
    utils::config::BackgroundThrottlingPolicy,
    webview::{DownloadEvent, NewWindowResponse, PageLoadEvent, WebviewBuilder},
    window::{Color, WindowBuilder},
};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tokio::{net::TcpListener, sync::Semaphore};
use url::Url;

const START: &str = "start";
const START_SIZE: (f64, f64) = (680.0, 580.0);
const START_SMALLEST: (f64, f64) = (540.0, 460.0);
const DEFAULT_SIZE: (f64, f64) = (1280.0, 840.0);
pub const SMALLEST: (f64, f64) = (560.0, 480.0);
const GIT_CACHE_TTL: Duration = Duration::from_secs(15);
const MAX_CONCURRENT_GIT_PROBES: usize = 4;
const SHOW_FALLBACK_TIMEOUT: Duration = Duration::from_secs(2);
const TELEMETRY_WINDOW: Duration = Duration::from_secs(2);
const TELEMETRY_MAX_PER_WINDOW: usize = 30;
const MACOS_TABBING_ID: &str = "dev.buildog.project";

/// The page's own background in each theme, matched directly to `--studio-bg`
/// so the title bar, launcher, project window, and preview share zero-flash paint.
const DARK: Color = Color(0x09, 0x0b, 0x10, 0xff);
const LIGHT: Color = Color(0xf6, 0xf7, 0xfb, 0xff);

pub fn background(light: bool) -> Color {
    if light { LIGHT } else { DARK }
}

/// Build cross-platform subtle native window vibrancy effects:
/// - macOS: `NSVisualEffectMaterial::UnderWindowBackground`
/// - Windows: Mica (dark/light aware)
/// - Linux: empty (safe no-op)
pub fn vibrancy_effects(
    preference: ThemePreference,
    is_light: bool,
) -> Option<tauri::utils::config::WindowEffectsConfig> {
    #[cfg(target_os = "macos")]
    {
        use tauri::window::{Effect, EffectState, EffectsBuilder};
        let _ = (preference, is_light);
        Some(
            EffectsBuilder::new()
                .effect(Effect::UnderWindowBackground)
                .state(EffectState::FollowsWindowActiveState)
                .build(),
        )
    }
    #[cfg(target_os = "windows")]
    {
        use tauri::window::{Effect, EffectsBuilder};
        let effect = match preference {
            ThemePreference::Dark => Effect::MicaDark,
            ThemePreference::Light => Effect::MicaLight,
            ThemePreference::System => {
                if is_light {
                    Effect::MicaLight
                } else {
                    Effect::MicaDark
                }
            }
        };
        Some(EffectsBuilder::new().effect(effect).build())
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (preference, is_light);
        None
    }
}

pub fn apply_window_theme(window: &Window, preference: ThemePreference, is_light: bool) {
    let tauri_theme = match preference {
        ThemePreference::System => None,
        ThemePreference::Dark => Some(Theme::Dark),
        ThemePreference::Light => Some(Theme::Light),
    };
    let _ = window.set_theme(tauri_theme);
    let _ = window.set_background_color(Some(background(is_light)));
    if let Some(effects) = vibrancy_effects(preference, is_light) {
        let _ = window.set_effects(effects);
    }
}

pub fn apply_webview_window_theme(
    window: &tauri::WebviewWindow,
    preference: ThemePreference,
    is_light: bool,
) {
    let tauri_theme = match preference {
        ThemePreference::System => None,
        ThemePreference::Dark => Some(Theme::Dark),
        ThemePreference::Light => Some(Theme::Light),
    };
    let _ = window.set_theme(tauri_theme);
    let _ = window.set_background_color(Some(background(is_light)));
    if let Some(effects) = vibrancy_effects(preference, is_light) {
        let _ = window.set_effects(effects);
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ListedProject {
    pub name: String,
    pub path: String,
    pub short_path: String,
    pub pinned: bool,
    pub last_opened: Option<i64>,
    pub git_branch: Option<String>,
    pub git_dirty: bool,
    pub open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MonitorRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Validate saved window bounds against available monitors so a window never
/// restores off-screen (e.g. after disconnecting an external monitor).
pub fn validate_window_bounds(
    bounds: WindowBounds,
    monitors: &[MonitorRect],
    min_size: (f64, f64),
) -> Option<WindowBounds> {
    if !(bounds.x.is_finite()
        && bounds.y.is_finite()
        && bounds.width.is_finite()
        && bounds.height.is_finite())
    {
        return None;
    }
    let width = bounds.width.max(min_size.0);
    let height = bounds.height.max(min_size.1);
    if monitors.is_empty() {
        return Some(WindowBounds {
            x: bounds.x,
            y: bounds.y,
            width,
            height,
        });
    }
    // Check that at least a 120×40 logical-px titlebar grab region overlaps a live monitor.
    let matched = monitors.iter().find(|mon| {
        let overlap_x = (bounds.x + width).min(mon.x + mon.width) - bounds.x.max(mon.x);
        let title_bottom = bounds.y + 60.0_f64.min(height);
        let overlap_y = title_bottom.min(mon.y + mon.height) - bounds.y.max(mon.y);
        overlap_x >= 120.0 && overlap_y >= 24.0
    })?;

    let clamped_w = width.min(matched.width).max(min_size.0.min(matched.width));
    let clamped_h = height
        .min(matched.height)
        .max(min_size.1.min(matched.height));
    let max_x = matched.x + matched.width - 120.0_f64.min(clamped_w);
    let min_x = matched.x - clamped_w + 120.0_f64.min(clamped_w);
    let max_y = matched.y + matched.height - 60.0_f64.min(clamped_h);
    let clamped_x = bounds.x.clamp(min_x, max_x.max(min_x));
    let clamped_y = bounds.y.clamp(matched.y, max_y.max(matched.y));
    Some(WindowBounds {
        x: clamped_x,
        y: clamped_y,
        width: clamped_w,
        height: clamped_h,
    })
}

pub fn accept_split_seq(last: &AtomicU64, seq: u64) -> bool {
    let mut current = last.load(Ordering::Acquire);
    loop {
        if seq <= current {
            return false;
        }
        match last.compare_exchange_weak(current, seq, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => return true,
            Err(observed) => current = observed,
        }
    }
}

pub fn consume_pick_nonce(slot: &Mutex<Option<String>>, nonce: &str) -> bool {
    if nonce.is_empty() {
        return false;
    }
    let mut guard = locked(slot);
    if guard.as_deref() == Some(nonce) {
        *guard = None;
        true
    } else {
        false
    }
}

pub struct Project {
    pub id: u32,
    pub workspace: PathBuf,
    pub control: RemoteControl,
    pub zoom: Mutex<f64>,
    /// The chat's share of the window while the preview is open.
    pub share: Mutex<f64>,
    /// Active preview device viewport preset.
    pub viewport: Mutex<ViewportState>,
    /// Monotonic sequence guard for `preview_split` IPC calls.
    pub split_seq: AtomicU64,
    /// Per-pick cryptographic nonce while element picking is armed.
    pick_nonce: Mutex<Option<String>>,
    /// Per-preview-session cryptographic nonce authorizing console/network capture.
    telemetry_nonce: Mutex<Option<String>>,
    /// Sliding window timestamps for rate-limiting preview telemetry events.
    telemetry_times: Mutex<VecDeque<Instant>>,
    /// Latest rendered theme polarity for this window (`true` = light).
    light_theme: AtomicBool,
    /// Requests that wait for the user's approval.
    waiting: AtomicUsize,
    /// Whether the page reported an active run (combined with `control.is_working()`).
    working_reported: AtomicBool,
    server: JoinHandle<()>,
}

impl Project {
    pub fn name(&self) -> String {
        folder_name(&self.workspace)
    }

    pub fn arm_pick(&self, nonce: String) {
        *locked(&self.pick_nonce) = Some(nonce);
    }

    pub fn clear_pick(&self) -> bool {
        locked(&self.pick_nonce).take().is_some()
    }

    pub fn consume_pick_nonce(&self, nonce: &str) -> bool {
        consume_pick_nonce(&self.pick_nonce, nonce)
    }

    pub fn set_telemetry_nonce(&self, nonce: Option<String>) {
        *locked(&self.telemetry_nonce) = nonce;
        locked(&self.telemetry_times).clear();
    }

    pub fn authorize_telemetry(&self, nonce: &str) -> bool {
        if nonce.is_empty() {
            return false;
        }
        let valid = locked(&self.telemetry_nonce).as_deref() == Some(nonce);
        if !valid {
            return false;
        }
        let now = Instant::now();
        let mut times = locked(&self.telemetry_times);
        while times
            .front()
            .is_some_and(|t| now.duration_since(*t) > TELEMETRY_WINDOW)
        {
            times.pop_front();
        }
        if times.len() >= TELEMETRY_MAX_PER_WINDOW {
            return false;
        }
        times.push_back(now);
        true
    }

    pub fn accept_split_seq(&self, seq: u64) -> bool {
        accept_split_seq(&self.split_seq, seq)
    }

    pub fn is_light(&self) -> bool {
        self.light_theme.load(Ordering::Relaxed)
    }

    pub fn set_light(&self, light: bool) {
        self.light_theme.store(light, Ordering::Relaxed);
    }

    pub fn set_working_reported(&self, working: bool) {
        self.working_reported.store(working, Ordering::Relaxed);
    }

    pub fn is_actively_working(&self) -> bool {
        self.control.is_working() || self.working_reported.load(Ordering::Relaxed)
    }

    /// Stop what runs, let it save, and close the port.
    async fn stop(&self) {
        self.control.shutdown().await;
        self.server.abort();
    }
}

pub fn folder_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

/// Replace `home` at the start of `path` with `~`.
pub fn shorten_path(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if let Ok(relative) = path.strip_prefix(home) {
            return format_home_relative(relative);
        }
        if let Ok(canonical_home) = dunce::canonicalize(home)
            && let Ok(relative) = path.strip_prefix(&canonical_home)
        {
            return format_home_relative(relative);
        }
    }
    path.display().to_string()
}

fn format_home_relative(relative: &Path) -> String {
    if relative.as_os_str().is_empty() {
        "~".to_owned()
    } else {
        // Joined again so a path given with `/` reads the same on Windows.
        relative
            .components()
            .fold("~".to_owned(), |mut shown, component| {
                shown.push(std::path::MAIN_SEPARATOR);
                shown.push_str(&component.as_os_str().to_string_lossy());
                shown
            })
    }
}

fn resolve_git_dir(workspace: &Path) -> Option<(PathBuf, PathBuf)> {
    let repo_root = workspace
        .ancestors()
        .find(|ancestor| ancestor.join(".git").exists())?;
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some((repo_root.to_path_buf(), dot_git));
    }
    let contents = std::fs::read_to_string(&dot_git).ok()?;
    let gitdir = contents.trim().strip_prefix("gitdir:")?.trim();
    let resolved = repo_root.join(gitdir);
    resolved
        .is_dir()
        .then(|| (repo_root.to_path_buf(), resolved))
}

pub fn parse_git_head(head_contents: &str) -> Option<String> {
    let head = head_contents.trim();
    if head.is_empty() {
        return None;
    }
    if let Some(reference) = head.strip_prefix("ref:") {
        let reference = reference.trim();
        let branch = reference
            .strip_prefix("refs/heads/")
            .or_else(|| reference.strip_prefix("refs/remotes/"))
            .or_else(|| reference.strip_prefix("refs/"))
            .unwrap_or(reference);
        return (!branch.is_empty()).then(|| branch.to_owned());
    }
    if head.len() >= 7 && head.chars().all(|ch| ch.is_ascii_hexdigit()) {
        return Some(head[..7].to_owned());
    }
    None
}

pub fn git_branch_of(workspace: &Path) -> Option<String> {
    let (_, git_dir) = resolve_git_dir(workspace)?;
    let head = std::fs::read_to_string(git_dir.join("HEAD")).ok()?;
    parse_git_head(&head)
}

pub fn git_info(workspace: &Path) -> (Option<String>, bool) {
    let Some((repo_root, git_dir)) = resolve_git_dir(workspace) else {
        return (None, false);
    };
    let branch = std::fs::read_to_string(git_dir.join("HEAD"))
        .ok()
        .and_then(|head| parse_git_head(&head));
    (branch, has_uncommitted_changes(&repo_root))
}

/// Resolve `requested` relative to `workspace` and verify its canonical path
/// remains inside `workspace`.
pub fn resolve_reveal_target(workspace: &Path, requested: Option<&str>) -> Result<PathBuf> {
    let root = dunce::canonicalize(workspace)
        .with_context(|| format!("{} does not exist", workspace.display()))?;
    let Some(raw) = requested.map(str::trim).filter(|path| !path.is_empty()) else {
        return Ok(root);
    };
    let relative = Path::new(raw);
    if relative.is_absolute() && !relative.starts_with(&root) {
        bail!("Path is outside the project workspace");
    }
    let candidate = if relative.is_absolute() {
        relative.to_path_buf()
    } else {
        root.join(relative)
    };
    let canonical = dunce::canonicalize(&candidate)
        .with_context(|| format!("{} does not exist", candidate.display()))?;
    ensure!(
        canonical.starts_with(&root),
        "Path is outside the project workspace"
    );
    Ok(canonical)
}

/// Reveal `path` in Finder on macOS, Explorer on Windows, or the file manager on Linux.
pub fn reveal(path: &Path) -> Result<()> {
    let target =
        dunce::canonicalize(path).with_context(|| format!("{} does not exist", path.display()))?;
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("-R")
            .arg(&target)
            .spawn()
            .with_context(|| format!("Could not reveal {}", target.display()))?;
    }
    #[cfg(target_os = "windows")]
    {
        Command::new("explorer")
            .arg(format!("/select,{}", target.display()))
            .spawn()
            .with_context(|| format!("Could not reveal {}", target.display()))?;
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let folder = if target.is_dir() {
            target.as_path()
        } else {
            target.parent().unwrap_or(target.as_path())
        };
        Command::new("xdg-open")
            .arg(folder)
            .spawn()
            .with_context(|| format!("Could not reveal {}", target.display()))?;
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct CachedGitStatus {
    branch: Option<String>,
    dirty: bool,
    updated_at: Instant,
}

pub struct Desktop {
    home: PathBuf,
    config_home: PathBuf,
    pub saved: Mutex<Saved>,
    projects: Mutex<BTreeMap<u32, Arc<Project>>>,
    /// Non-blocking TTL cache for git dirty status so the Launcher paints instantly
    /// without spawning dozens of synchronous git subprocesses.
    git_cache: Arc<Mutex<HashMap<PathBuf, CachedGitStatus>>>,
    git_probe_limiter: Arc<Semaphore>,
    /// Ensures background `expire_images` runs once per process off the project-open path.
    images_expired: AtomicBool,
    /// The project window focused most recently, or `None` when the launcher
    /// was focused last or that project closed.
    last_focused: Mutex<Option<u32>>,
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

fn push_closing_handle(handles: &mut Vec<JoinHandle<()>>, handle: JoinHandle<()>) {
    handles.retain(|existing| !existing.inner().is_finished());
    handles.push(handle);
}

impl Desktop {
    /// Find Buildog's folders and tidy them, as the command line does.
    pub fn load() -> Result<Self> {
        let chosen = std::env::var_os("BUILDOG_HOME").map(PathBuf::from);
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
            git_cache: Arc::new(Mutex::new(HashMap::new())),
            git_probe_limiter: Arc::new(Semaphore::new(MAX_CONCURRENT_GIT_PROBES)),
            images_expired: AtomicBool::new(false),
            last_focused: Mutex::default(),
            closing: Mutex::default(),
            next: AtomicU32::new(1),
            opening: tokio::sync::Mutex::default(),
        })
    }

    /// Run `expire_images` asynchronously off the synchronous project-open critical path.
    pub fn schedule_image_expiry(&self) {
        if self.images_expired.swap(true, Ordering::AcqRel) {
            return;
        }
        let home = self.home.clone();
        let config_home = self.config_home.clone();
        tauri::async_runtime::spawn_blocking(move || {
            if let Ok(config) = builder_config::Config::load(&config_home)
                && let Ok(mut store) = builder_store::Store::open(&home)
            {
                builder_app::bootstrap::startup::expire_images(&mut store, &config);
            }
        });
    }

    pub fn project(&self, id: u32) -> Option<Arc<Project>> {
        locked(&self.projects).get(&id).cloned()
    }

    pub fn open_projects(&self) -> Vec<Arc<Project>> {
        self.all()
    }

    fn all(&self) -> Vec<Arc<Project>> {
        locked(&self.projects).values().cloned().collect()
    }

    pub fn last_focused(&self) -> Option<u32> {
        *locked(&self.last_focused)
    }

    pub fn set_last_focused(&self, id: Option<u32>) {
        *locked(&self.last_focused) = id;
    }

    pub fn clear_last_focused_if(&self, id: u32) {
        let mut last = locked(&self.last_focused);
        if *last == Some(id) {
            *last = None;
        }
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

    pub fn theme_preference(&self) -> ThemePreference {
        locked(&self.saved).theme_preference()
    }

    pub fn skipped_update_version(&self) -> Option<String> {
        locked(&self.saved).skipped_update_version.clone()
    }

    /// Projects with full launcher metadata, pinned entries first.
    /// Returns immediately without blocking on git subprocesses: `.git/HEAD` is
    /// read directly in microseconds and stale dirty-state entries refresh in a
    /// bounded background pool (notifying `start` when done).
    pub async fn listed_projects(
        &self,
        app: Option<&AppHandle>,
        include_unsaved_open: bool,
    ) -> Vec<ListedProject> {
        let open_workspaces: Vec<PathBuf> = self
            .all()
            .into_iter()
            .map(|project| project.workspace.clone())
            .collect();
        let mut raw_entries: Vec<(PathBuf, bool, Option<i64>)> = locked(&self.saved)
            .projects
            .iter()
            .map(|project| (project.path.clone(), project.pinned, project.last_opened))
            .collect();
        raw_entries.retain(|(path, _, _)| path.is_dir());

        if include_unsaved_open {
            for workspace in &open_workspaces {
                let known = raw_entries.iter().any(|(path, _, _)| {
                    path == workspace
                        || dunce::canonicalize(path)
                            .ok()
                            .is_some_and(|canonical| &canonical == workspace)
                });
                if !known && workspace.is_dir() {
                    raw_entries.insert(0, (workspace.clone(), false, None));
                }
            }
        }

        raw_entries.sort_by_key(|(_, pinned, _)| !*pinned);

        let home = user_home();
        let now = Instant::now();
        let mut listed = Vec::with_capacity(raw_entries.len());
        let mut to_refresh = Vec::new();

        for (path, pinned, last_opened) in raw_entries {
            let is_open = open_workspaces.contains(&path)
                || dunce::canonicalize(&path)
                    .ok()
                    .is_some_and(|canonical| open_workspaces.contains(&canonical));
            let short_path = shorten_path(&path, home.as_deref());
            let name = folder_name(&path);

            let cached = locked(&self.git_cache).get(&path).cloned();
            let (git_branch, git_dirty, stale) = match cached {
                Some(entry) if now.duration_since(entry.updated_at) <= GIT_CACHE_TTL => {
                    (entry.branch, entry.dirty, false)
                }
                Some(entry) => (git_branch_of(&path).or(entry.branch), entry.dirty, true),
                None => (git_branch_of(&path), false, true),
            };
            if stale && git_branch.is_some() {
                to_refresh.push(path.clone());
            }

            listed.push(ListedProject {
                name,
                path: path.to_string_lossy().into_owned(),
                short_path,
                pinned,
                last_opened,
                git_branch,
                git_dirty,
                open: is_open,
            });
        }

        if !to_refresh.is_empty() {
            let cache = self.git_cache.clone();
            let limiter = self.git_probe_limiter.clone();
            let notify_app = app.cloned();
            for probe_path in to_refresh {
                let cache = cache.clone();
                let limiter = limiter.clone();
                let notify_app = notify_app.clone();
                tauri::async_runtime::spawn(async move {
                    let Ok(_permit) = limiter.acquire_owned().await else {
                        return;
                    };
                    let path_for_probe = probe_path.clone();
                    let Ok((branch, dirty)) =
                        tauri::async_runtime::spawn_blocking(move || git_info(&path_for_probe))
                            .await
                    else {
                        return;
                    };
                    let changed = {
                        let mut map = locked(&cache);
                        let prev = map.get(&probe_path);
                        let changed = prev.is_none_or(|p| p.branch != branch || p.dirty != dirty);
                        map.insert(
                            probe_path.clone(),
                            CachedGitStatus {
                                branch: branch.clone(),
                                dirty,
                                updated_at: Instant::now(),
                            },
                        );
                        changed
                    };
                    if changed && let Some(app) = notify_app {
                        let _ = app.emit_to(
                            EventTarget::labeled(START),
                            "start-projects-updated",
                            serde_json::json!({
                                "path": probe_path.to_string_lossy(),
                                "git_branch": branch,
                                "git_dirty": dirty,
                            }),
                        );
                    }
                });
            }
        }

        listed
    }

    pub fn set_pinned(&self, path: &Path, pinned: bool) -> bool {
        let mut saved = locked(&self.saved);
        let changed = saved.set_pinned(path, pinned)
            || dunce::canonicalize(path)
                .ok()
                .is_some_and(|canonical| saved.set_pinned(&canonical, pinned));
        if changed {
            saved.store(&self.home);
        }
        changed
    }

    pub fn remove_project(&self, path: &Path) -> bool {
        let mut saved = locked(&self.saved);
        let removed = saved.remove(path)
            || dunce::canonicalize(path)
                .ok()
                .is_some_and(|canonical| saved.remove(&canonical));
        if removed {
            saved.store(&self.home);
        }
        removed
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

    fn record_closing(&self, stopping: JoinHandle<()>) {
        let mut handles = locked(&self.closing);
        push_closing_handle(&mut handles, stopping);
    }

    fn host(&self, workspace: PathBuf, origin: String) -> Result<RemoteControl> {
        // Off the synchronous open critical path: expire old images once in background.
        self.schedule_image_expiry();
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

/// Tell a project's page that something happened via Tauri's structured `Emitter`
/// (bridged cleanly to `window.dispatchEvent(new CustomEvent('desktop', ...))`
/// inside `introduction()`).
pub fn tell(app: &AppHandle, id: u32, message: serde_json::Value) {
    let label = format!("page-{id}");
    if app.get_webview(&label).is_some() {
        let _ = app.emit_to(EventTarget::webview(label), "desktop", message);
    }
}

/// Tell every project's page.
pub fn tell_all(app: &AppHandle, message: serde_json::Value) {
    for project in app.state::<Desktop>().all() {
        tell(app, project.id, message.clone());
    }
}

/// Decide which project owns menu commands given the launcher's state, live
/// focus, last recorded focus, and open project IDs.
pub fn resolve_front_project(
    start_open: bool,
    start_focused: bool,
    live_focused: Option<u32>,
    last_focused: Option<u32>,
    open_ids: &[u32],
) -> Option<u32> {
    if start_focused {
        return None;
    }
    if let Some(id) = live_focused.filter(|id| open_ids.contains(id)) {
        return Some(id);
    }
    if let Some(id) = last_focused.filter(|id| open_ids.contains(id)) {
        return Some(id);
    }
    if !start_open && open_ids.len() == 1 {
        return Some(open_ids[0]);
    }
    None
}

/// The project in front, for a menu command. Returns `None` while the launcher
/// is focused so launcher shortcuts never bleed into background project windows,
/// and falls back to the last focused project when an open menu steals focus.
pub fn in_front(app: &AppHandle) -> Option<Arc<Project>> {
    let desktop = app.state::<Desktop>();
    let all = desktop.all();
    let start = app.get_window(START);
    let start_open = start.is_some();
    let start_focused = start.is_some_and(|window| window.is_focused().unwrap_or(false));
    let live_focused = all.iter().find_map(|project| {
        window_of(app, project.id)
            .is_some_and(|window| window.is_focused().unwrap_or(false))
            .then_some(project.id)
    });
    let open_ids: Vec<u32> = all.iter().map(|project| project.id).collect();
    let chosen = resolve_front_project(
        start_open,
        start_focused,
        live_focused,
        desktop.last_focused(),
        &open_ids,
    )?;
    all.into_iter().find(|project| project.id == chosen)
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

fn start_init_script(preference: ThemePreference) -> String {
    let mut script = String::from(
        "(() => {\n\
           const internals = window.__TAURI_INTERNALS__;\n\
           if (internals && typeof internals.transformCallback === 'function') {\n\
             const active = [];\n\
             let tornDown = false;\n\
             for (const ev of ['start-drag', 'start-projects-updated']) {\n\
               const cb = internals.transformCallback(e => {\n\
                 if (e && e.payload !== undefined) {\n\
                   window.dispatchEvent(new CustomEvent(ev, { detail: e.payload }));\n\
                 }\n\
               });\n\
               const entry = { ev, cb, id: null };\n\
               active.push(entry);\n\
               internals.invoke('plugin:event|listen', {\n\
                 event: ev,\n\
                 target: { kind: 'AnyLabel', label: 'start' },\n\
                 handler: cb,\n\
               }).then(eventId => {\n\
                 if (tornDown) {\n\
                   internals.invoke('plugin:event|unlisten', { event: ev, eventId }).catch(() => {});\n\
                 } else {\n\
                   entry.id = eventId;\n\
                 }\n\
               }).catch(() => {});\n\
             }\n\
             window.addEventListener('pagehide', () => {\n\
               if (tornDown) return;\n\
               tornDown = true;\n\
               for (const entry of active) {\n\
                 if (entry.id !== null) {\n\
                   internals.invoke('plugin:event|unlisten', { event: entry.ev, eventId: entry.id }).catch(() => {});\n\
                   entry.id = null;\n\
                 }\n\
                 internals.unregisterCallback?.(entry.cb);\n\
               }\n\
             }, { once: true });\n\
           }\n\
         })();",
    );
    if let Some(theme_script) = start_theme_script(preference.explicit_light()) {
        script.push('\n');
        script.push_str(&theme_script);
    }
    script
}

fn start_theme_script(light: Option<bool>) -> Option<String> {
    let light = light?;
    let theme = if light { "light" } else { "dark" };
    Some(format!(
        "if (!sessionStorage.getItem('themed')) {{ \
           sessionStorage.setItem('themed', '1'); \
           try {{ localStorage.setItem('buildog-remote-theme', '{theme}'); }} catch {{}} \
           if (document.documentElement) {{ \
             document.documentElement.setAttribute('data-theme', '{theme}'); \
           }} else {{ \
             document.addEventListener('DOMContentLoaded', () => {{ \
               document.documentElement?.setAttribute('data-theme', '{theme}'); \
             }}, {{ once: true }}); \
           }} \
         }}"
    ))
}

async fn start_window(app: &AppHandle) -> Option<Window> {
    if let Some(existing) = app.get_window(START) {
        app.state::<Desktop>().set_last_focused(None);
        focus(&existing);
        menu::sync_preview_state(app);
        return Some(existing);
    }

    let preference = app.state::<Desktop>().theme_preference();
    let is_light = preference.explicit_light().unwrap_or(false);
    let revealed = Arc::new(AtomicBool::new(false));
    let revealed_on_load = revealed.clone();
    let app_for_load = app.clone();

    let mut builder = tauri::WebviewWindowBuilder::new(app, START, WebviewUrl::default())
        .title("Buildog")
        .inner_size(START_SIZE.0, START_SIZE.1)
        .min_inner_size(START_SMALLEST.0, START_SMALLEST.1)
        .resizable(true)
        .background_color(background(is_light))
        // Hidden until first paint finishes so there is zero cold-start flash.
        .visible(false)
        .center()
        .initialization_script(start_init_script(preference))
        .on_page_load(move |window, load| {
            if load.event() == PageLoadEvent::Finished
                && !revealed_on_load.swap(true, Ordering::AcqRel)
            {
                app_for_load.state::<Desktop>().set_last_focused(None);
                let _ = window.unminimize();
                let _ = window.show();
                let _ = window.set_focus();
                menu::sync_preview_state(&app_for_load);
            }
        });
    if let Some(light) = preference.explicit_light() {
        builder = builder.theme(Some(if light { Theme::Light } else { Theme::Dark }));
    }
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Transparent)
            .hidden_title(true);
    }
    if let Some(effects) = vibrancy_effects(preference, is_light) {
        builder = builder.effects(effects);
    }

    match builder.build() {
        Ok(webview_window) => {
            let fallback_window = webview_window.clone();
            let app_for_fallback = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(SHOW_FALLBACK_TIMEOUT).await;
                if !revealed.swap(true, Ordering::AcqRel) {
                    app_for_fallback.state::<Desktop>().set_last_focused(None);
                    let _ = fallback_window.show();
                    let _ = fallback_window.set_focus();
                }
            });
        }
        Err(error) => {
            eprintln!("Could not open the window: {error}");
        }
    }
    app.state::<Desktop>().set_last_focused(None);
    menu::sync_preview_state(app);
    app.get_window(START)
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

/// Open or focus `path`, returning any failure to the calling command.
pub async fn open_checked(app: &AppHandle, path: &Path) -> Result<()> {
    open_project(app, path).await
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
            desktop.set_last_focused(Some(open.id));
            focus(&window);
        }
        desktop.save(|saved| {
            saved.opened(&workspace);
        });
        menu::refresh(app);
        menu::sync_preview_state(app);
        if let Some(start) = app.get_window(START) {
            let _ = start.close();
        }
        return Ok(());
    }

    let (port, saved_share, saved_preview_restore, preference) = {
        let saved = locked(&desktop.saved);
        let proj = saved.project(&workspace);
        let restore = proj
            .filter(|p| p.preview_open)
            .and_then(|p| p.preview.clone());
        let share = proj
            .and_then(|p| p.share)
            .unwrap_or(0.5)
            .clamp(*preview::SHARES.start(), *preview::SHARES.end());
        (
            proj.and_then(|p| p.port),
            share,
            restore,
            saved.theme_preference(),
        )
    };
    let listener = listen(port).await?;
    let port = listener.local_addr()?.port();
    let origin = Url::parse(&format!("http://{}:{port}/", Ipv4Addr::LOCALHOST))?;
    let control = desktop.host(workspace.clone(), origin.origin().ascii_serialization())?;
    let router = control.router();
    let id = desktop.next.fetch_add(1, Ordering::Relaxed);
    let server_app = app.clone();
    let server_workspace = workspace.clone();
    let project = Arc::new(Project {
        id,
        workspace: workspace.clone(),
        control,
        zoom: Mutex::new(1.0),
        share: Mutex::new(saved_share),
        viewport: Mutex::new(ViewportState::default()),
        split_seq: AtomicU64::new(0),
        pick_nonce: Mutex::new(None),
        telemetry_nonce: Mutex::new(None),
        telemetry_times: Mutex::new(VecDeque::new()),
        light_theme: AtomicBool::new(preference.explicit_light().unwrap_or(false)),
        waiting: AtomicUsize::new(0),
        working_reported: AtomicBool::new(false),
        server: tauri::async_runtime::spawn(async move {
            let outcome = axum::serve(listener, router).await;
            if server_app.state::<Desktop>().project(id).is_none() {
                return;
            }
            let detail = match outcome {
                Ok(()) => "The project's local server exited unexpectedly.".to_owned(),
                Err(error) => format!("The project's local server stopped: {error}"),
            };
            eprintln!("Project {id} ({}): {detail}", server_workspace.display());
            tell(
                &server_app,
                id,
                serde_json::json!({ "type": "notice", "text": detail }),
            );
            if let Some(window) = window_of(&server_app, id) {
                let _ = window.show();
                server_app
                    .dialog()
                    .message(detail)
                    .title(format!(
                        "{} lost its local server",
                        folder_name(&server_workspace)
                    ))
                    .kind(MessageDialogKind::Error)
                    .parent(&window)
                    .show(|_| {});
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
    menu::sync_preview_state(app);
    if let Some(start) = app.get_window(START) {
        let _ = start.close();
    }

    // Quietly restore the preview pane if it was open last time and its local server is alive.
    if let Some(saved_url) = saved_preview_restore {
        let restore_app = app.clone();
        let restore_project = project.clone();
        tauri::async_runtime::spawn(async move {
            if let Ok(parsed) = preview::address(&saved_url)
                && preview::is_reachable(&parsed).await
            {
                let _ = preview::open(&restore_app, &restore_project, parsed.as_str()).await;
            }
        });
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

fn available_monitor_rects(window: &Window) -> Vec<MonitorRect> {
    window
        .available_monitors()
        .unwrap_or_default()
        .into_iter()
        .map(|mon| {
            let scale = mon.scale_factor();
            let pos = mon.position().to_logical::<f64>(scale);
            let size = mon.size().to_logical::<f64>(scale);
            MonitorRect {
                x: pos.x,
                y: pos.y,
                width: size.width,
                height: size.height,
            }
        })
        .collect()
}

fn open_window(app: &AppHandle, project: &Project, origin: &Url) -> Result<()> {
    let id = project.id;
    let (saved_bounds, fallback_size, preference) = {
        let desktop = app.state::<Desktop>();
        let saved = locked(&desktop.saved);
        (
            saved.project(&project.workspace).and_then(|p| p.bounds),
            saved.window.unwrap_or(DEFAULT_SIZE),
            saved.theme_preference(),
        )
    };
    let is_light = preference.explicit_light().unwrap_or(false);
    let initial_size = saved_bounds
        .map(|b| (b.width.max(SMALLEST.0), b.height.max(SMALLEST.1)))
        .unwrap_or(fallback_size);

    let mut builder = WindowBuilder::new(app, format!("project-{id}"))
        .title(project.name())
        .inner_size(initial_size.0, initial_size.1)
        .min_inner_size(SMALLEST.0, SMALLEST.1)
        .background_color(background(is_light))
        // Shown once the page is there, so that no blank window flashes.
        .visible(false);
    if let Some(light) = preference.explicit_light() {
        builder = builder.theme(Some(if light { Theme::Light } else { Theme::Dark }));
    }
    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Transparent)
            .hidden_title(true);
    }
    if let Some(effects) = vibrancy_effects(preference, is_light) {
        builder = builder.effects(effects);
    }
    let window = builder.build()?;

    // Validate and apply persisted per-project window bounds against live monitors.
    if let Some(bounds) = saved_bounds {
        let monitors = available_monitor_rects(&window);
        if let Some(valid) = validate_window_bounds(bounds, &monitors, SMALLEST) {
            let _ = window.set_size(LogicalSize::new(valid.width, valid.height));
            let _ = window.set_position(LogicalPosition::new(valid.x, valid.y));
        }
    }

    // Enable native macOS window tabbing (`NSWindow.tabbingMode = preferred`).
    buildog_desktop_platform::configure_native_tabbing(&window, MACOS_TABBING_ID);

    let (own, downloads, shown) = (origin.clone(), app.clone(), window.clone());
    let revealed = Arc::new(AtomicBool::new(false));
    let revealed_on_load = revealed.clone();
    let page = WebviewBuilder::new(format!("page-{id}"), WebviewUrl::External(origin.clone()))
        .initialization_script(introduction(project, preference))
        .background_color(background(is_light))
        .auto_resize()
        // Tauri's own handler keeps a dropped file from the page, which takes
        // images for the next message. A file dropped elsewhere would replace
        // the page, and `on_navigation` refuses that.
        .disable_drag_drop_handler()
        // Allow `navigator.clipboard.writeText` on Linux (WebKitGTK) and Windows (WebView2).
        .enable_clipboard_access()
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
            if load.event() == PageLoadEvent::Finished
                && !revealed_on_load.swap(true, Ordering::AcqRel)
            {
                let _ = shown.show();
            }
        });
    if let Err(error) = window.add_child(page, LogicalPosition::new(0.0, 0.0), window.inner_size()?)
    {
        let _ = window.destroy();
        return Err(error.into());
    }
    let fallback_window = window.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(SHOW_FALLBACK_TIMEOUT).await;
        if !revealed.swap(true, Ordering::AcqRel) {
            let _ = fallback_window.show();
        }
    });
    Ok(())
}

/// What the page knows before it starts. The presence of `buildogDesktop` is
/// how it knows that it runs in this app. Bridges Tauri's structured `Emitter`
/// `"desktop"` events onto `window.dispatchEvent(new CustomEvent('desktop', ...))`
/// so `web/src/lib/desktop.ts` remains 100% compatible without raw JSON-in-`eval`.
fn introduction(project: &Project, preference: ThemePreference) -> String {
    let token = serde_json::json!(project.control.token());
    let label = serde_json::json!(format!("page-{}", project.id));
    let mut script = format!(
        "Object.defineProperty(window, 'buildogDesktop', {{ value: Object.freeze({{ \
           token: {token}, \
           invoke: (command, args) => window.__TAURI_INTERNALS__.invoke(command, args) }}) }});\n\
         (() => {{\n\
           const internals = window.__TAURI_INTERNALS__;\n\
           if (internals && typeof internals.transformCallback === 'function') {{\n\
             const cb = internals.transformCallback(event => {{\n\
               if (event && event.payload) {{\n\
                 window.dispatchEvent(new CustomEvent('desktop', {{ detail: event.payload }}));\n\
               }}\n\
             }});\n\
             let listenerId = null;\n\
             let tornDown = false;\n\
             internals.invoke('plugin:event|listen', {{\n\
               event: 'desktop',\n\
               target: {{ kind: 'Webview', label: {label} }},\n\
               handler: cb,\n\
             }}).then(eventId => {{\n\
               if (tornDown) {{\n\
                 internals.invoke('plugin:event|unlisten', {{ event: 'desktop', eventId }}).catch(() => {{}});\n\
               }} else {{\n\
                 listenerId = eventId;\n\
               }}\n\
             }}).catch(() => {{}});\n\
             window.addEventListener('pagehide', () => {{\n\
               if (tornDown) return;\n\
               tornDown = true;\n\
               if (listenerId !== null) {{\n\
                 internals.invoke('plugin:event|unlisten', {{ event: 'desktop', eventId: listenerId }}).catch(() => {{}});\n\
                 listenerId = null;\n\
               }}\n\
               internals.unregisterCallback?.(cb);\n\
             }}, {{ once: true }});\n\
           }}\n\
         }})();"
    );
    if let Some(light) = preference.explicit_light() {
        // The page keeps its theme by address, and each project has its own. A
        // window starts with the theme chosen last in any of them.
        let theme = if light { "light" } else { "dark" };
        script.push_str(&format!(
            "\nif (!sessionStorage.getItem('themed')) {{ \
               sessionStorage.setItem('themed', '1'); \
               try {{ localStorage.setItem('buildog-remote-theme', '{theme}'); }} catch {{}} }}"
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

fn forward_start_drag(app: &AppHandle, drag: &DragDropEvent) {
    if app.get_webview(START).is_none() {
        return;
    }
    let detail = match drag {
        DragDropEvent::Enter { paths, .. } => {
            let list: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
            serde_json::json!({ "type": "enter", "paths": list })
        }
        DragDropEvent::Over { .. } => serde_json::json!({ "type": "over" }),
        DragDropEvent::Drop { paths, .. } => {
            let list: Vec<_> = paths.iter().map(|p| p.to_string_lossy()).collect();
            serde_json::json!({ "type": "drop", "paths": list })
        }
        DragDropEvent::Leave => serde_json::json!({ "type": "leave" }),
        _ => return,
    };
    let _ = app.emit_to(EventTarget::labeled(START), "start-drag", detail);
}

fn record_window_bounds(desktop: &Desktop, project: &Project, window: &Window) {
    if window.is_fullscreen().unwrap_or(false) || window.is_minimized().unwrap_or(false) {
        return;
    }
    let (Ok(size), Ok(scale)) = (window.inner_size(), window.scale_factor()) else {
        return;
    };
    let logical_size = size.to_logical::<f64>(scale);
    if logical_size.width < SMALLEST.0 || logical_size.height < SMALLEST.1 {
        return;
    }
    let mut saved = locked(&desktop.saved);
    saved.window = Some((logical_size.width, logical_size.height));
    if let Ok(pos) = window.outer_position() {
        let logical_pos = pos.to_logical::<f64>(scale);
        if let Some(entry) = saved.project_mut(&project.workspace) {
            entry.bounds = Some(WindowBounds {
                x: logical_pos.x,
                y: logical_pos.y,
                width: logical_size.width,
                height: logical_size.height,
            });
        }
    }
}

pub fn on_window_event(window: &Window, event: &WindowEvent) {
    let (app, label) = (window.app_handle(), window.label());
    if label == START {
        match event {
            WindowEvent::DragDrop(drag) => forward_start_drag(app, drag),
            WindowEvent::Focused(true) => {
                app.state::<Desktop>().set_last_focused(None);
                menu::sync_preview_state(app);
            }
            _ => {}
        }
        return;
    }
    let desktop = app.state::<Desktop>();
    let Some(project) = id_of(label).and_then(|id| desktop.project(id)) else {
        return;
    };
    match event {
        WindowEvent::Focused(true) => {
            desktop.set_last_focused(Some(project.id));
            menu::sync_preview_state(app);
        }
        WindowEvent::Resized(_) => {
            record_window_bounds(&desktop, &project, window);
            preview::relayout(app, &project);
        }
        WindowEvent::Moved(_) => {
            record_window_bounds(&desktop, &project, window);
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
            desktop.clear_last_focused_if(project.id);
            desktop.save(|_| ());
            menu::sync_preview_state(app);
            tray::refresh(app);
            let stopping = tauri::async_runtime::spawn(async move { project.stop().await });
            desktop.record_closing(stopping);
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
    fn dark_background_matches_studio_bg_token() {
        assert_eq!(background(false), Color(0x09, 0x0b, 0x10, 0xff));
        assert_eq!(background(true), Color(0xf6, 0xf7, 0xfb, 0xff));
    }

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
    fn window_bounds_validation_clamps_and_rejects_offscreen_monitors() {
        let primary = MonitorRect {
            x: 0.0,
            y: 0.0,
            width: 1512.0,
            height: 982.0,
        };
        let valid = WindowBounds {
            x: 100.0,
            y: 80.0,
            width: 1280.0,
            height: 840.0,
        };
        assert_eq!(
            validate_window_bounds(valid, &[primary], SMALLEST),
            Some(valid)
        );

        // Disconnected external monitor at x = 2560 is rejected cleanly.
        let offscreen = WindowBounds {
            x: 2560.0,
            y: 100.0,
            width: 1280.0,
            height: 840.0,
        };
        assert_eq!(
            validate_window_bounds(offscreen, &[primary], SMALLEST),
            None
        );

        // Oversized window gets clamped to monitor dimensions.
        let huge = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 3000.0,
            height: 2000.0,
        };
        let clamped = validate_window_bounds(huge, &[primary], SMALLEST).unwrap();
        assert_eq!(clamped.width, 1512.0);
        assert_eq!(clamped.height, 982.0);
    }

    #[test]
    fn split_seq_guard_drops_stale_or_duplicate_frames() {
        let last = AtomicU64::new(0);
        assert!(accept_split_seq(&last, 1));
        assert!(!accept_split_seq(&last, 1));
        assert!(accept_split_seq(&last, 5));
        assert!(!accept_split_seq(&last, 3));
        assert!(!accept_split_seq(&last, 5));
        assert!(accept_split_seq(&last, 6));
    }

    #[test]
    fn pick_nonce_gates_preview_picked_and_rejects_wrong_or_replayed_nonces() {
        let slot = Mutex::new(None);
        assert!(!consume_pick_nonce(&slot, "abc"));
        assert!(!consume_pick_nonce(&slot, ""));

        *locked(&slot) = Some("nonce-123".to_owned());
        assert!(!consume_pick_nonce(&slot, "wrong"));
        assert!(!consume_pick_nonce(&slot, ""));
        // Wrong nonce did not disarm the valid nonce.
        assert!(consume_pick_nonce(&slot, "nonce-123"));
        // Replay fails once consumed.
        assert!(!consume_pick_nonce(&slot, "nonce-123"));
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
            let mut again = listen(Some(port)).await.unwrap();
            for _ in 0..100 {
                if again.local_addr().unwrap().port() == port {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
                again = listen(Some(port)).await.unwrap();
            }
            assert_eq!(again.local_addr().unwrap().port(), port);
        });
    }

    #[test]
    fn home_paths_are_shortened_with_tilde_without_matching_sibling_prefixes() {
        let home = Path::new("/Users/alice");
        assert_eq!(
            shorten_path(Path::new("/Users/alice/Code/buildog"), Some(home)),
            format!(
                "~{}Code{}buildog",
                std::path::MAIN_SEPARATOR,
                std::path::MAIN_SEPARATOR
            )
        );
        assert_eq!(shorten_path(Path::new("/Users/alice"), Some(home)), "~");
        assert_eq!(
            shorten_path(Path::new("/Users/alice2/Code"), Some(home)),
            "/Users/alice2/Code"
        );
        assert_eq!(shorten_path(Path::new("/opt/app"), None), "/opt/app");
    }

    #[test]
    fn git_branch_detection_reads_standard_heads_worktrees_and_detached_commits() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(git_branch_of(root.path()), None);

        let repo = root.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::write(
            repo.join(".git/HEAD"),
            "ref: refs/heads/swarm/desktop-native\n",
        )
        .unwrap();
        assert_eq!(
            git_branch_of(&repo),
            Some("swarm/desktop-native".to_owned())
        );

        let nested = repo.join("crates/core");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(
            git_branch_of(&nested),
            Some("swarm/desktop-native".to_owned())
        );

        std::fs::write(
            repo.join(".git/HEAD"),
            "70d205c2aabbccddeeff00112233445566778899\n",
        )
        .unwrap();
        assert_eq!(git_branch_of(&repo), Some("70d205c".to_owned()));

        let gitdir = root.path().join("worktree-gitdir");
        let worktree = root.path().join("worktree");
        std::fs::create_dir_all(&gitdir).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();
        std::fs::write(gitdir.join("HEAD"), "ref: refs/heads/feat/launcher\n").unwrap();
        std::fs::write(
            worktree.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        assert_eq!(git_branch_of(&worktree), Some("feat/launcher".to_owned()));
    }

    #[test]
    fn git_info_reports_dirty_state_for_initialized_repository() {
        let dir = tempfile::tempdir().unwrap();
        let init = Command::new("git")
            .args(["init", "-q"])
            .current_dir(dir.path())
            .status();
        if !init.is_ok_and(|status| status.success()) {
            return;
        }
        let (branch, dirty_clean) = git_info(dir.path());
        assert!(branch.is_some());
        assert!(!dirty_clean);

        std::fs::write(dir.path().join("README.md"), "hello\n").unwrap();
        let (_, dirty_after) = git_info(dir.path());
        assert!(dirty_after);
    }

    #[test]
    fn reveal_target_must_stay_within_project_workspace() {
        let outer = tempfile::tempdir().unwrap();
        let workspace = outer.path().join("project");
        let outside = outer.path().join("secret.txt");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        std::fs::write(workspace.join("src/lib.rs"), "// ok").unwrap();
        std::fs::write(&outside, "top secret").unwrap();

        let canonical_ws = dunce::canonicalize(&workspace).unwrap();
        assert_eq!(
            resolve_reveal_target(&workspace, None).unwrap(),
            canonical_ws
        );
        assert_eq!(
            resolve_reveal_target(&workspace, Some("  ")).unwrap(),
            canonical_ws
        );
        assert_eq!(
            resolve_reveal_target(&workspace, Some("src/lib.rs")).unwrap(),
            dunce::canonicalize(workspace.join("src/lib.rs")).unwrap()
        );

        assert!(resolve_reveal_target(&workspace, Some("../secret.txt")).is_err());
        assert!(resolve_reveal_target(&workspace, Some(&outside.to_string_lossy())).is_err());
        assert!(resolve_reveal_target(&workspace, Some("src/missing.rs")).is_err());

        #[cfg(unix)]
        {
            let link = workspace.join("src/escape_link.txt");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(resolve_reveal_target(&workspace, Some("src/escape_link.txt")).is_err());
        }
    }

    #[test]
    fn closing_handles_prune_finished_tasks() {
        tauri::async_runtime::block_on(async {
            let mut handles = Vec::new();
            let done = tauri::async_runtime::spawn(async {});
            while !done.inner().is_finished() {
                tokio::task::yield_now().await;
            }
            handles.push(done);

            let (tx, rx) = tokio::sync::oneshot::channel::<()>();
            let pending = tauri::async_runtime::spawn(async move {
                let _ = rx.await;
            });
            push_closing_handle(&mut handles, pending);
            assert_eq!(handles.len(), 1);
            let _ = tx.send(());
            for handle in handles {
                let _ = handle.await;
            }
        });
    }

    #[test]
    fn front_project_tracks_multi_window_focus_and_blocks_launcher_bleed() {
        assert_eq!(resolve_front_project(true, true, None, None, &[1]), None);
        assert_eq!(
            resolve_front_project(true, true, Some(1), Some(1), &[1]),
            None
        );
        assert_eq!(resolve_front_project(true, false, None, None, &[1]), None);
        assert_eq!(
            resolve_front_project(false, false, None, Some(2), &[1, 2]),
            Some(2)
        );
        assert_eq!(
            resolve_front_project(false, false, Some(1), Some(2), &[1, 2]),
            Some(1)
        );
        assert_eq!(
            resolve_front_project(false, false, None, Some(99), &[1, 2]),
            None
        );
        assert_eq!(
            resolve_front_project(false, false, None, None, &[7]),
            Some(7)
        );
    }

    #[test]
    fn start_theme_script_seeds_storage_and_document_attribute() {
        assert_eq!(start_theme_script(None), None);
        let light = start_theme_script(Some(true)).unwrap();
        assert!(light.contains("buildog-remote-theme', 'light'"));
        assert!(light.contains("setAttribute('data-theme', 'light')"));
        let dark = start_theme_script(Some(false)).unwrap();
        assert!(dark.contains("buildog-remote-theme', 'dark'"));
        assert!(dark.contains("setAttribute('data-theme', 'dark')"));
    }

    #[test]
    fn event_target_json_matches_init_script_contract() {
        let target = serde_json::to_value(EventTarget::webview("page-7")).unwrap();
        assert_eq!(
            target,
            serde_json::json!({ "kind": "Webview", "label": "page-7" })
        );
        let start_target = serde_json::to_value(EventTarget::labeled(START)).unwrap();
        assert_eq!(
            start_target,
            serde_json::json!({ "kind": "AnyLabel", "label": "start" })
        );
    }

    #[test]
    fn start_init_script_cleans_up_event_listeners_on_pagehide() {
        let script = start_init_script(ThemePreference::System);
        assert!(script.contains("plugin:event|listen"));
        assert!(script.contains("plugin:event|unlisten"));
        assert!(script.contains("pagehide"));
    }

    #[test]
    fn capabilities_grant_transparent_titlebar_drag_and_maximize() {
        for raw in [
            include_str!("../capabilities/start.json"),
            include_str!("../capabilities/page.json"),
        ] {
            let cap: serde_json::Value = serde_json::from_str(raw).unwrap();
            let perms: Vec<&str> = cap["permissions"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|v| v.as_str())
                .collect();
            assert!(perms.contains(&"core:window:allow-start-dragging"));
            assert!(perms.contains(&"core:window:allow-internal-toggle-maximize"));
            assert!(perms.contains(&"core:event:allow-listen"));
            assert!(perms.contains(&"core:event:allow-unlisten"));
        }
    }
}
