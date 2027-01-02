//! The live preview: the user's own app, from their own server, next to the
//! chat. Supports DevTools box-model picking with per-pick nonce hardening,
//! live console/network error capture, atomic dual-webview split resizing,
//! device viewport presets, native screenshots, and smart port discovery.

use crate::{
    menu,
    projects::{self, Desktop, Project, locked, open_outside, page_of, tell, window_of},
};
use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Rect, Webview, WebviewUrl,
    webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
};
use url::{Host, Url};

/// The smallest window that holds both sides, in logical pixels.
const SMALLEST: (f64, f64) = (900.0, 480.0);
/// The chat's share of the window stays within these, so neither side vanishes.
pub const SHARES: std::ops::RangeInclusive<f64> = 0.3..=0.7;
/// Highlights the element under the pointer and reports the one clicked.
const PICK: &str = include_str!("pick.js");
/// Opens links to other sites in the user's browser and captures console/network errors.
const LINKS: &str = include_str!("links.js");
const TELEMETRY_NONCE_PLACEHOLDER: &str = "__BUILDOG_TELEMETRY_NONCE__";

/// Common localhost development server ports probed in parallel.
pub const DEV_PORTS: &[u16] = &[
    3000, 3001, 3002, 4000, 4173, 4200, 4321, 5000, 5001, 5173, 5174, 5175, 8000, 8001, 8080, 8081,
    8787, 8888, 9000,
];
const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(150);
const TITLE_SNIFF_TIMEOUT: Duration = Duration::from_millis(160);
const TITLE_SNIFF_MAX_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ViewportPreset {
    #[default]
    Responsive,
    Desktop,
    Tablet,
    Mobile,
}

impl ViewportPreset {
    pub fn parse(value: &str) -> Result<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "responsive" | "fill" | "full" => Ok(Self::Responsive),
            "desktop" => Ok(Self::Desktop),
            "tablet" => Ok(Self::Tablet),
            "mobile" => Ok(Self::Mobile),
            other => bail!("Unknown preview viewport preset: {other}"),
        }
    }

    pub const fn default_dimensions(self) -> Option<(u32, u32)> {
        match self {
            Self::Responsive => None,
            Self::Desktop => Some((1280, 800)),
            Self::Tablet => Some((768, 1024)),
            Self::Mobile => Some((390, 844)),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ViewportState {
    pub preset: ViewportPreset,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl ViewportState {
    pub fn from_request(preset: &str, width: Option<u32>, height: Option<u32>) -> Result<Self> {
        let preset = ViewportPreset::parse(preset)?;
        let (w, h) = match preset.default_dimensions() {
            None => (None, None),
            Some((dw, dh)) => (
                Some(width.unwrap_or(dw).clamp(240, 3840)),
                Some(height.unwrap_or(dh).clamp(240, 2160)),
            ),
        };
        Ok(Self {
            preset,
            width: w,
            height: h,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct DetectedService {
    pub url: String,
    pub port: u16,
    pub title: Option<String>,
}

/// Generate a cryptographically random 128-bit hex nonce.
pub fn generate_nonce() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("CSPRNG failed: {error}"))?;
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Whether `url` points to a loopback host on this computer using `http` or `https`.
fn is_loopback_origin(url: &Url) -> bool {
    let here = match url.host() {
        Some(Host::Domain(name)) => name.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => false,
    };
    here && matches!(url.scheme(), "http" | "https")
}

/// Whether `url` is a page of another computer.
fn is_elsewhere(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https") && !is_loopback_origin(url)
}

/// Whether [`WebviewBuilder::on_navigation`] is asked about the frames of a page
/// too, which it does not tell from the page itself. On Windows it is not.
const ASKED_ABOUT_FRAMES: bool = !cfg!(windows);

/// Whether the preview may go to `to`. The user's app may show any site in a
/// frame (a video, a payment form), so where a frame looks like the page, a site
/// elsewhere is let through here and [`Visit`] brings the page itself back.
fn may_navigate(to: &Url, frames: bool) -> bool {
    match to.scheme() {
        "http" | "https" => frames || is_loopback_origin(to),
        // What a page makes itself: `srcdoc`, an empty frame, a generated file.
        "about" | "blob" | "data" => true,
        // `file:`, `javascript:` and other programs' schemes.
        _ => false,
    }
}

/// Two departures within this are a page that leaves whenever it is shown.
const LEAVES_AGAIN: Duration = Duration::from_secs(5);

/// Keeps the page of a preview on this computer.
struct Visit {
    /// The last page of the user's app that loaded.
    last: Url,
    /// When the page last went elsewhere.
    left: Option<Instant>,
}

impl Visit {
    /// Where the preview goes instead of `url`, which its page (never a frame
    /// of it) has begun to show: back to the user's app when that is a site
    /// elsewhere, or to an empty page when the app leaves again at once.
    fn started(&mut self, url: &Url, now: Instant) -> Option<Url> {
        if !is_elsewhere(url) {
            return None;
        }
        let again = self
            .left
            .replace(now)
            .is_some_and(|left| now.duration_since(left) < LEAVES_AGAIN);
        if again {
            return Url::parse("about:blank").ok();
        }
        Some(self.last.clone())
    }

    fn finished(&mut self, url: &Url) {
        if is_loopback_origin(url) {
            self.last = url.clone();
        }
    }
}

/// Say why the preview did not go to `url`. Nothing opens by itself: that the
/// user clicked is not known here, and a link they click does not get here
/// (`links.js`).
fn tell_kept(app: &AppHandle, id: u32, url: &Url) {
    let site = url.host_str().unwrap_or_default();
    let text =
        format!("The preview shows only apps running on this computer, so it did not go to {site}");
    tell(app, id, json!({ "type": "notice", "text": text }));
}

/// The address a person means by `3000`, `localhost:3000/cart` or a full URL.
/// Only this computer's own servers: this is a preview, not a browser.
/// Preserves explicit `127.0.0.1` and `[::1]` hosts while rewriting wildcard
/// bind addresses (`0.0.0.0`, `[::]`) to `localhost`.
pub fn address(typed: &str) -> Result<Url> {
    let typed = typed.trim();
    let full = if typed.contains("://") {
        typed.to_owned()
    } else if let Some(rest) = typed.strip_prefix(':') {
        format!("http://localhost:{rest}")
    } else if !typed.is_empty() && typed.chars().all(|c| c.is_ascii_digit()) {
        format!("http://localhost:{typed}")
    } else {
        format!("http://{typed}")
    };
    let mut url = Url::parse(&full).context("Type an address such as http://localhost:3000")?;
    if !is_loopback_origin(&url) {
        bail!("The preview shows apps running on this computer, such as http://localhost:3000");
    }
    match url.host() {
        Some(Host::Ipv4(ip)) if ip.is_unspecified() => url.set_host(Some("localhost"))?,
        Some(Host::Ipv6(ip)) if ip.is_unspecified() => url.set_host(Some("localhost"))?,
        Some(Host::Ipv4(ip)) if ip != Ipv4Addr::LOCALHOST => url.set_host(Some("localhost"))?,
        _ => {}
    }
    Ok(url)
}

pub fn needs_server_check(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// Connect to a preview URL's loopback host and port.
async fn connect_url(url: &Url, timeout: Duration) -> Result<TcpStream> {
    let port = url.port_or_known_default().unwrap_or(80);
    let fut = async move {
        match url.host() {
            Some(Host::Ipv4(ip)) => TcpStream::connect((ip, port)).await,
            Some(Host::Ipv6(ip)) => TcpStream::connect((ip, port)).await,
            Some(Host::Domain(name)) => TcpStream::connect((name, port)).await,
            None => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "missing host",
            )),
        }
    };
    match tokio::time::timeout(timeout, fut).await {
        Ok(Ok(stream)) => Ok(stream),
        _ => {
            let host = url.host_str().unwrap_or_default();
            bail!("Nothing is running at {host}:{port}. Start your app's server, then try again.");
        }
    }
}

/// A web view shows nothing at all for a server that is not running, so check.
pub async fn check(url: &Url) -> Result<()> {
    let _ = connect_url(url, Duration::from_secs(3)).await?;
    Ok(())
}

/// Quick reachability check used when auto-restoring a previously open preview.
pub async fn is_reachable(url: &Url) -> bool {
    connect_url(url, Duration::from_millis(250)).await.is_ok()
}

async fn connect_loopback_port(port: u16, timeout: Duration) -> Option<TcpStream> {
    tokio::time::timeout(timeout, async move {
        tokio::select! {
            Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) => Some(stream),
            Ok(stream) = TcpStream::connect((Ipv6Addr::LOCALHOST, port)) => Some(stream),
            else => None,
        }
    })
    .await
    .ok()
    .flatten()
}

/// Extract a sanitized `<title>…</title>` from an HTTP response body, if present.
pub fn extract_html_title(raw: &str) -> Option<String> {
    let lower = raw.to_ascii_lowercase();
    let start_tag = lower.find("<title")?;
    let after_open = raw[start_tag..].find('>')? + start_tag + 1;
    let end_tag = lower[after_open..].find("</title>")? + after_open;
    let inner = &raw[after_open..end_tag];
    let decoded = inner
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'");
    let collapsed: String = decoded
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .replace(char::is_control, "");
    if collapsed.is_empty() {
        return None;
    }
    Some(if collapsed.chars().count() <= 80 {
        collapsed
    } else {
        collapsed.chars().take(79).chain(['…']).collect()
    })
}

async fn sniff_title(mut stream: TcpStream, port: u16) -> Option<String> {
    tokio::time::timeout(TITLE_SNIFF_TIMEOUT, async move {
        let req = format!(
            "GET / HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\nAccept: text/html\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.ok()?;
        let mut buf = Vec::with_capacity(2048);
        let mut chunk = [0u8; 2048];
        while buf.len() < TITLE_SNIFF_MAX_BYTES {
            let n = stream.read(&mut chunk).await.ok()?;
            if n == 0 {
                break;
            }
            let take = n.min(TITLE_SNIFF_MAX_BYTES - buf.len());
            buf.extend_from_slice(&chunk[..take]);
            let text = String::from_utf8_lossy(&buf);
            if text.to_ascii_lowercase().contains("</title>") {
                return extract_html_title(&text);
            }
        }
        extract_html_title(&String::from_utf8_lossy(&buf))
    })
    .await
    .ok()
    .flatten()
}

/// Concurrently probe `ports` on loopback within `timeout`, returning active services
/// (with optional HTML `<title>` metadata) in `ports` order.
pub async fn probe_services(ports: &[u16], timeout: Duration) -> Vec<DetectedService> {
    let tasks: Vec<_> = ports
        .iter()
        .copied()
        .map(|port| {
            tauri::async_runtime::spawn(async move {
                let stream = connect_loopback_port(port, timeout).await?;
                let title = sniff_title(stream, port).await;
                Some(DetectedService {
                    url: format!("http://localhost:{port}"),
                    port,
                    title,
                })
            })
        })
        .collect();
    let mut services = Vec::new();
    for task in tasks {
        if let Ok(Some(service)) = task.await {
            services.push(service);
        }
    }
    services
}

pub async fn detect_services() -> Vec<DetectedService> {
    probe_services(DEV_PORTS, PORT_PROBE_TIMEOUT).await
}

pub fn view(app: &AppHandle, id: u32) -> Option<Webview> {
    app.get_webview(&format!("preview-{id}"))
}

pub fn is_open(app: &AppHandle, id: u32) -> bool {
    view(app, id).is_some()
}

/// The address the preview shows, if it is open.
pub fn showing(app: &AppHandle, id: u32) -> Option<String> {
    Some(view(app, id)?.url().ok()?.into())
}

/// Clear an armed picker state and notify the chat page (`pick-ended`) if
/// picking was active.
fn cancel_picking(app: &AppHandle, project: &Project) {
    if project.clear_pick() {
        tell(app, project.id, json!({ "type": "pick-ended" }));
    }
}

/// Show `typed` in the project's preview, opening it if needed.
pub async fn open(app: &AppHandle, project: &Arc<Project>, typed: &str) -> Result<String> {
    let url = address(typed)?;
    check(&url).await?;
    app.state::<Desktop>().save(|saved| {
        let entry = saved.opened(&project.workspace);
        entry.preview = Some(url.to_string());
        entry.preview_open = true;
    });
    match view(app, project.id) {
        Some(view) => {
            cancel_picking(app, project);
            view.navigate(url.clone())?;
        }
        None => create(app, project, url.clone())?,
    }
    menu::sync_preview_state(app);
    Ok(url.into())
}

fn target_room(
    current: PhysicalSize<u32>,
    smallest_logical: LogicalSize<f64>,
    scale: f64,
) -> PhysicalSize<u32> {
    let min_width = (smallest_logical.width * scale).round() as u32;
    let min_height = (smallest_logical.height * scale).round() as u32;
    PhysicalSize::new(current.width.max(min_width), current.height.max(min_height))
}

fn links_script_with_nonce(nonce: &str) -> String {
    LINKS.replace(TELEMETRY_NONCE_PLACEHOLDER, nonce)
}

fn create(app: &AppHandle, project: &Arc<Project>, url: Url) -> Result<()> {
    let id = project.id;
    let window = window_of(app, id).context("The project was closed")?;
    let page = page_of(app, id).context("The project was closed")?;
    let smallest = LogicalSize::<f64>::from(SMALLEST);
    let scale = window.scale_factor()?;
    let current = window.inner_size()?;
    let size = current.to_logical::<f64>(scale);
    window.set_min_size(Some(smallest))?;
    if size.width < smallest.width || size.height < smallest.height {
        window.set_size(LogicalSize::new(
            size.width.max(smallest.width),
            size.height.max(smallest.height),
        ))?;
    }

    let telemetry_nonce = generate_nonce()?;
    project.set_telemetry_nonce(Some(telemetry_nonce.clone()));
    let links_script = links_script_with_nonce(&telemetry_nonce);

    // Compute the target physical room directly instead of reading `page.size()`
    // right after `window.set_size()`, which can lag before child auto-resize runs.
    let room = target_room(window.inner_size().unwrap_or(current), smallest, scale);
    let share = *locked(&project.share);
    let viewport = *locked(&project.viewport);
    let (page_rect, preview_pos, preview_size) = compute_split_rects(room, share, scale, viewport);

    let bg = projects::background(project.is_light());
    let (handle, asked) = (app.clone(), app.clone());
    let visit = Mutex::new(Visit {
        last: url.clone(),
        left: None,
    });
    let loading = project.clone();
    let preview = WebviewBuilder::new(format!("preview-{id}"), WebviewUrl::External(url))
        .background_color(bg)
        .initialization_script(PICK)
        .initialization_script_for_all_frames(links_script)
        .auto_resize()
        // The user's app may take dropped files itself.
        .disable_drag_drop_handler()
        // The user is still in the chat.
        .focused(false)
        .devtools(true)
        .on_navigation(move |to| {
            let allowed = may_navigate(to, ASKED_ABOUT_FRAMES);
            if !allowed && is_elsewhere(to) {
                tell_kept(&asked, id, to);
            }
            allowed
        })
        .on_new_window(|url, _| {
            open_outside(&url);
            NewWindowResponse::Deny
        })
        .on_download(|_, _| true)
        .on_page_load(move |view, load| {
            cancel_picking(&handle, &loading);
            let url = load.url();
            match load.event() {
                PageLoadEvent::Started => {
                    let back = locked(&visit).started(url, Instant::now());
                    if let Some(back) = back {
                        tell_kept(&handle, id, url);
                        // Not from inside the web view's own report.
                        tauri::async_runtime::spawn(async move {
                            if let Err(error) = view.navigate(back) {
                                eprintln!("Could not bring the preview back: {error}");
                            }
                        });
                    }
                }
                PageLoadEvent::Finished if is_loopback_origin(url) => {
                    locked(&visit).finished(url);
                    tell(&handle, id, json!({ "type": "preview", "url": url }));
                }
                PageLoadEvent::Finished => {}
            }
        });
    window.add_child(preview, preview_pos, preview_size)?;
    page.set_bounds(page_rect)?;
    Ok(())
}

/// Close the preview and give its room back to the chat.
pub fn close(app: &AppHandle, project: &Project) -> Result<()> {
    cancel_picking(app, project);
    project.set_telemetry_nonce(None);
    project.split_seq.store(0, Ordering::SeqCst);
    *locked(&project.viewport) = ViewportState::default();
    app.state::<Desktop>().save(|saved| {
        if let Some(entry) = saved.project_mut(&project.workspace) {
            entry.preview_open = false;
        }
    });
    let Some(view) = view(app, project.id) else {
        menu::sync_preview_state(app);
        return Ok(());
    };
    let page = page_of(app, project.id).context("The project was closed")?;
    let fallback = {
        let (left, right) = (page.size()?, view.size()?);
        PhysicalSize::new(left.width + right.width, left.height)
    };
    view.close()?;
    let room = if let Some(window) = window_of(app, project.id) {
        window.set_min_size(Some(LogicalSize::<f64>::from(crate::projects::SMALLEST)))?;
        window
            .inner_size()
            .ok()
            .filter(|size| size.width > 0 && size.height > 0)
            .unwrap_or(fallback)
    } else {
        fallback
    };
    place(&page, 0, room.width, room.height)?;
    menu::sync_preview_state(app);
    Ok(())
}

/// Move the divider to `x`, in the chat page's own pixels. Drops stale
/// out-of-order updates when `seq` is provided, and updates both webviews
/// atomically in a single native compositor transaction.
pub fn split(app: &AppHandle, project: &Project, x: f64, seq: Option<u64>) -> Result<()> {
    if let Some(seq) = seq
        && !project.accept_split_seq(seq)
    {
        return Ok(());
    }
    let preview = view(app, project.id).context("The preview is closed")?;
    let page = page_of(app, project.id).context("The project was closed")?;
    let (left, right) = (page.size()?, preview.size()?);
    let room = window_of(app, project.id)
        .and_then(|window| window.inner_size().ok())
        .filter(|size| size.width > 0 && size.height > 0)
        .unwrap_or_else(|| PhysicalSize::new(left.width + right.width, left.height));
    let scale = page.window().scale_factor()?;
    let zoom = *locked(&project.zoom);
    let share = (x * scale * zoom / f64::from(room.width)).clamp(*SHARES.start(), *SHARES.end());
    *locked(&project.share) = share;
    if let Some(entry) = locked(&app.state::<Desktop>().saved).project_mut(&project.workspace) {
        entry.share = Some(share);
    }
    let viewport = *locked(&project.viewport);
    let (page_rect, preview_pos, preview_size) = compute_split_rects(room, share, scale, viewport);
    let preview_rect = Rect {
        position: preview_pos.into(),
        size: preview_size.into(),
    };
    buildog_desktop_platform::place_split_atomic(app, &page, page_rect, &preview, preview_rect)?;
    Ok(())
}

/// Re-apply split and device viewport bounds after window resize.
pub fn relayout(app: &AppHandle, project: &Project) {
    let Some(preview) = view(app, project.id) else {
        return;
    };
    let Some(page) = page_of(app, project.id) else {
        return;
    };
    let Some(window) = window_of(app, project.id) else {
        return;
    };
    let (Ok(room), Ok(scale)) = (window.inner_size(), window.scale_factor()) else {
        return;
    };
    if room.width == 0 || room.height == 0 {
        return;
    }
    let share = *locked(&project.share);
    let viewport = *locked(&project.viewport);
    let (page_rect, preview_pos, preview_size) = compute_split_rects(room, share, scale, viewport);
    let preview_rect = Rect {
        position: preview_pos.into(),
        size: preview_size.into(),
    };
    let _ =
        buildog_desktop_platform::place_split_atomic(app, &page, page_rect, &preview, preview_rect);
}

/// Open the native WebInspector / DevTools panel for the preview webview.
pub fn open_devtools(app: &AppHandle, project: &Project) -> Result<()> {
    let preview = view(app, project.id).context("The preview is closed")?;
    preview.open_devtools();
    Ok(())
}

/// Resize and center the preview webview for responsive / desktop / tablet / mobile
/// device inspection.
pub fn set_viewport(
    app: &AppHandle,
    project: &Project,
    preset: &str,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<ViewportState> {
    let state = ViewportState::from_request(preset, width, height)?;
    let preview = view(app, project.id).context("The preview is closed")?;
    let page = page_of(app, project.id).context("The project was closed")?;
    let window = window_of(app, project.id).context("The project was closed")?;
    let room = window.inner_size()?;
    let scale = window.scale_factor()?;
    *locked(&project.viewport) = state;
    let share = *locked(&project.share);
    let (page_rect, preview_pos, preview_size) = compute_split_rects(room, share, scale, state);
    let preview_rect = Rect {
        position: preview_pos.into(),
        size: preview_size.into(),
    };
    buildog_desktop_platform::place_split_atomic(app, &page, page_rect, &preview, preview_rect)?;
    Ok(state)
}

/// Capture a native PNG screenshot of the open preview as a `data:image/png;base64,…` URL.
pub async fn snapshot(app: &AppHandle, project: &Project) -> Result<String> {
    let preview = view(app, project.id).context("The preview is closed")?;
    let png = buildog_desktop_platform::snapshot_webview_png(&preview)
        .await
        .map_err(anyhow::Error::msg)?;
    Ok(format!("data:image/png;base64,{}", BASE64.encode(png)))
}

/// Update the open preview webview's backing color when theme switches.
pub fn set_theme_background(app: &AppHandle, id: u32, light: bool) {
    if let Some(preview) = view(app, id) {
        let _ = preview.set_background_color(Some(projects::background(light)));
    }
}

fn chat_width(room: u32, share: f64) -> u32 {
    (f64::from(room) * share.clamp(*SHARES.start(), *SHARES.end())).round() as u32
}

fn right_of(room: PhysicalSize<u32>, chat: u32) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    (
        PhysicalPosition::new(chat as i32, 0),
        PhysicalSize::new(room.width.saturating_sub(chat), room.height),
    )
}

pub fn compute_split_rects(
    room: PhysicalSize<u32>,
    share: f64,
    scale: f64,
    viewport: ViewportState,
) -> (Rect, PhysicalPosition<i32>, PhysicalSize<u32>) {
    let chat = chat_width(room.width, share);
    let (pane_pos, pane_size) = right_of(room, chat);
    let page_rect = Rect {
        position: PhysicalPosition::new(0, 0).into(),
        size: PhysicalSize::new(chat, room.height).into(),
    };
    let (preview_pos, preview_size) = match (viewport.width, viewport.height) {
        (Some(logical_w), Some(logical_h)) if viewport.preset != ViewportPreset::Responsive => {
            let desired_w = (f64::from(logical_w) * scale).round() as u32;
            let desired_h = (f64::from(logical_h) * scale).round() as u32;
            let target_w = desired_w.min(pane_size.width).max(1);
            let target_h = desired_h.min(pane_size.height).max(1);
            let offset_x = ((pane_size.width - target_w) / 2) as i32;
            let offset_y = ((pane_size.height - target_h) / 2) as i32;
            (
                PhysicalPosition::new(pane_pos.x + offset_x, pane_pos.y + offset_y),
                PhysicalSize::new(target_w, target_h),
            )
        }
        _ => (pane_pos, pane_size),
    };
    (page_rect, preview_pos, preview_size)
}

/// Both sides then keep their share when the window is resized.
fn place(view: &Webview, x: i32, width: u32, height: u32) -> Result<()> {
    Ok(view.set_bounds(Rect {
        position: PhysicalPosition::new(x, 0).into(),
        size: PhysicalSize::new(width, height).into(),
    })?)
}

/// Start or stop choosing an element, issuing a fresh per-pick nonce on enable.
pub fn pick(app: &AppHandle, project: &Project, on: bool) -> Result<()> {
    if !on {
        project.clear_pick();
        if let Some(view) = view(app, project.id) {
            view.eval("window.__buildogPick?.(false)")?;
        }
        return Ok(());
    }
    let view = view(app, project.id).context("The preview is closed")?;
    let nonce = generate_nonce()?;
    let script = format!(
        "window.__buildogPick?.(true, {})",
        serde_json::to_string(&nonce)?
    );
    project.arm_pick(nonce);
    if let Err(error) = view.eval(script) {
        project.clear_pick();
        return Err(error.into());
    }
    // So that Esc and Arrow keys reach it. Picking counts as started only once both worked.
    if let Err(error) = view.set_focus() {
        let _ = view.eval("window.__buildogPick?.(false)");
        project.clear_pick();
        return Err(error.into());
    }
    Ok(())
}

pub async fn reload(app: &AppHandle, project: &Project) -> Result<()> {
    let view = view(app, project.id).context("The preview is closed")?;
    let url = view.url()?;
    if url.scheme() == "about" || is_elsewhere(&url) {
        bail!("The preview is empty. Type your app's address to show it again.");
    }
    if needs_server_check(&url) {
        check(&url).await?;
    }
    cancel_picking(app, project);
    Ok(view.reload()?)
}

pub fn navigation_script(direction: &str) -> Result<&'static str> {
    match direction {
        "back" => Ok("window.history.back()"),
        "forward" => Ok("window.history.forward()"),
        _ => bail!("Unknown preview navigation direction: {direction}"),
    }
}

pub fn navigate(app: &AppHandle, project: &Project, direction: &str) -> Result<()> {
    let script = navigation_script(direction)?;
    let view = view(app, project.id).context("The preview is closed")?;
    cancel_picking(app, project);
    Ok(view.eval(script)?)
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BoxModel {
    pub margin: [u32; 4],
    pub border: [u32; 4],
    pub padding: [u32; 4],
    pub content: [u32; 2],
}

/// An element the user picked, as `pick.js` describes it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Element {
    /// Matches this element alone in its page.
    pub selector: String,
    /// Its opening tag (allow-listed attributes only).
    pub tag: String,
    pub text: String,
    /// The nearest component that renders it, when the framework says.
    pub component: String,
    /// Ordered owner/ancestor component chain (`App > Card > Button`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub component_chain: Vec<String>,
    /// The file and line that write it, when the framework says.
    pub source: String,
    pub size: String,
    /// Computed CSS box-model dimensions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub box_model: Option<BoxModel>,
}

impl Element {
    /// One short line for each part, with the source as a path in the project.
    /// The page being previewed wrote them, and they go into a message.
    pub fn bounded(self, workspace: &Path) -> Self {
        let line = |text: String| -> String {
            let words: Vec<_> = text.split_whitespace().collect();
            let clean = words.join(" ").replace(char::is_control, "");
            if clean.chars().count() <= 300 {
                return clean;
            }
            clean.chars().take(299).chain(['…']).collect()
        };
        let component_chain = self
            .component_chain
            .into_iter()
            .take(8)
            .map(line)
            .filter(|part| !part.is_empty())
            .collect();
        Self {
            selector: line(self.selector),
            tag: line(self.tag),
            text: line(self.text),
            component: line(self.component),
            component_chain,
            source: line(within(&self.source, workspace)),
            size: line(self.size),
            box_model: self.box_model,
        }
    }
}

/// Sanitize a single-line or multi-line telemetry text field from the preview.
pub fn sanitize_telemetry_text(input: &str, max_chars: usize, preserve_newlines: bool) -> String {
    let cleaned: String = input
        .chars()
        .filter(|&c| {
            if preserve_newlines && c == '\n' {
                return true;
            }
            !c.is_control()
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_owned();
    }
    trimmed
        .chars()
        .take(max_chars.saturating_sub(1))
        .chain(['…'])
        .collect()
}

fn within(source: &str, workspace: &Path) -> String {
    let path = Path::new(source);
    path.strip_prefix(workspace)
        .unwrap_or(path)
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_can_be_typed_short_and_preserves_ipv6_loopback() {
        for (typed, url) in [
            ("3000", "http://localhost:3000/"),
            (":5173", "http://localhost:5173/"),
            (
                " localhost:8080/cart?x=1 ",
                "http://localhost:8080/cart?x=1",
            ),
            ("127.0.0.1:4000", "http://127.0.0.1:4000/"),
            ("http://0.0.0.0:8000/a", "http://localhost:8000/a"),
            ("http://[::]:8000/a", "http://localhost:8000/a"),
            ("https://localhost:3000", "https://localhost:3000/"),
            ("http://[::1]:3000", "http://[::1]:3000/"),
        ] {
            assert_eq!(address(typed).unwrap().as_str(), url, "{typed}");
        }
    }

    #[test]
    fn only_this_computer_is_previewed() {
        for typed in [
            "",
            "https://example.com",
            "example.com:3000",
            "http://localhost.example.com",
            "http://192.168.1.5:3000",
            "file:///etc/passwd",
            "ftp://localhost/",
        ] {
            assert!(address(typed).is_err(), "{typed}");
        }
    }

    #[test]
    fn a_server_that_is_not_running_is_named() {
        tauri::async_runtime::block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let url = address(&format!("127.0.0.1:{port}")).unwrap();
            check(&url).await.unwrap();

            // Bound but not listening, so no other test can take the port.
            let idle = tokio::net::TcpSocket::new_v4().unwrap();
            idle.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let port = idle.local_addr().unwrap().port();
            let url = address(&format!("127.0.0.1:{port}")).unwrap();
            let error = check(&url).await.unwrap_err().to_string();
            assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");
        });
    }

    #[test]
    fn only_http_and_https_urls_check_for_a_listening_server_on_reload() {
        assert!(needs_server_check(
            &Url::parse("http://localhost:5173").unwrap()
        ));
        assert!(needs_server_check(
            &Url::parse("https://localhost:5173").unwrap()
        ));
        assert!(!needs_server_check(&Url::parse("about:blank").unwrap()));
        assert!(!needs_server_check(
            &Url::parse("data:text/html,<h1>Hi</h1>").unwrap()
        ));
        assert!(!needs_server_check(
            &Url::parse("blob:http://localhost:5173/1234").unwrap()
        ));
    }

    #[test]
    fn navigation_script_accepts_back_and_forward_only() {
        assert_eq!(navigation_script("back").unwrap(), "window.history.back()");
        assert_eq!(
            navigation_script("forward").unwrap(),
            "window.history.forward()"
        );
        assert!(navigation_script("reload").is_err());
        assert!(navigation_script("").is_err());
    }

    #[test]
    fn port_detection_finds_listening_loopback_servers_and_sniffs_html_titles() {
        tauri::async_runtime::block_on(async {
            let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let p1 = first.local_addr().unwrap().port();
            let p2 = second.local_addr().unwrap().port();
            let closed = dead.local_addr().unwrap().port();
            drop(dead);

            let srv = tauri::async_runtime::spawn(async move {
                if let Ok((mut sock, _)) = first.accept().await {
                    let mut req = [0u8; 256];
                    let _ = sock.read(&mut req).await;
                    let _ = sock
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n<html><head><title>Buildog &amp; Friends</title></head></html>",
                        )
                        .await;
                }
            });

            let services = probe_services(&[p1, closed, p2], Duration::from_millis(180)).await;
            let _ = srv.await;
            assert_eq!(services.len(), 2);
            assert_eq!(services[0].url, format!("http://localhost:{p1}"));
            assert_eq!(services[0].title.as_deref(), Some("Buildog & Friends"));
            assert_eq!(services[1].url, format!("http://localhost:{p2}"));
        });
    }

    #[test]
    fn neither_side_of_the_window_disappears() {
        assert_eq!(chat_width(1280, 0.5), 640);
        assert_eq!(chat_width(1000, 0.01), 300);
        assert_eq!(chat_width(1000, 0.99), 700);
        let (position, size) = right_of(PhysicalSize::new(1001, 700), 500);
        assert_eq!((position.x, size.width, size.height), (500, 501, 700));
    }

    #[test]
    fn viewport_presets_center_within_preview_pane_and_clamp_to_available_room() {
        let mobile = ViewportState::from_request("mobile", None, None).unwrap();
        assert_eq!(mobile.preset, ViewportPreset::Mobile);
        assert_eq!(mobile.width, Some(390));
        assert_eq!(mobile.height, Some(844));

        // 2000x1200 physical window at 1x scale, 50% split -> preview pane is x=1000, w=1000, h=1200.
        let (_, pos, size) = compute_split_rects(PhysicalSize::new(2000, 1200), 0.5, 1.0, mobile);
        assert_eq!(size, PhysicalSize::new(390, 844));
        assert_eq!(
            pos,
            PhysicalPosition::new(1000 + (1000 - 390) / 2, (1200 - 844) / 2)
        );

        // Desktop preset wider than pane clamps smoothly without overflowing.
        let desktop = ViewportState::from_request("desktop", None, None).unwrap();
        let (_, pos2, size2) = compute_split_rects(PhysicalSize::new(1600, 900), 0.5, 1.0, desktop);
        assert_eq!(size2, PhysicalSize::new(800, 800));
        assert_eq!(pos2, PhysicalPosition::new(800, 50));

        assert!(ViewportState::from_request("watch", None, None).is_err());
    }

    #[test]
    fn narrow_window_target_room_expands_to_scaled_minimum() {
        let smallest = LogicalSize::<f64>::from(SMALLEST);
        let room = target_room(PhysicalSize::new(1200, 1400), smallest, 2.0);
        assert_eq!(room, PhysicalSize::new(1800, 1400));
        let wide = target_room(PhysicalSize::new(2560, 1600), smallest, 2.0);
        assert_eq!(wide, PhysicalSize::new(2560, 1600));
    }

    #[test]
    fn what_a_page_says_about_an_element_is_kept_short() {
        let element = Element {
            selector: "#pay".into(),
            text: format!("Pay\n\n  now\u{7} {}", "x".repeat(500)),
            component: "PayButton".into(),
            component_chain: vec!["App".into(), "Checkout".into(), "PayButton".into()],
            source: "/work/site/src/Pay.tsx:12".into(),
            ..Default::default()
        }
        .bounded(Path::new("/work/site"));
        assert_eq!(Path::new(&element.source), Path::new("src/Pay.tsx:12"));
        assert_eq!(element.selector, "#pay");
        assert_eq!(
            element.component_chain,
            vec!["App", "Checkout", "PayButton"]
        );
        assert!(element.text.starts_with("Pay now x"));
        assert_eq!(element.text.chars().count(), 300);
    }

    #[test]
    fn nonces_are_unique_32_char_hex_and_injected_into_links_script() {
        let a = generate_nonce().unwrap();
        let b = generate_nonce().unwrap();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert_ne!(a, b);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        let injected = links_script_with_nonce(&a);
        assert!(injected.contains(&a));
        assert!(!injected.contains(TELEMETRY_NONCE_PLACEHOLDER));
    }

    #[test]
    fn sanitize_telemetry_text_strips_controls_and_caps_length() {
        assert_eq!(
            sanitize_telemetry_text("  err\u{7}\nline2  ", 100, false),
            "errline2"
        );
        assert_eq!(
            sanitize_telemetry_text("  err\u{7}\nline2  ", 100, true),
            "err\nline2"
        );
        let long = sanitize_telemetry_text(&"a".repeat(50), 10, false);
        assert_eq!(long.chars().count(), 10);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn ipv6_loopback_capability_pattern_matches_ipv6_urls() {
        let pattern: tauri::utils::url::UrlPattern = "http://[\\:\\:1]:*".parse().unwrap();
        assert!(pattern.test(&Url::parse("http://[::1]:3000/dashboard").unwrap()));
        assert!(!pattern.test(&Url::parse("http://example.com:3000/").unwrap()));
    }

    #[test]
    fn dev_ports_cover_modern_dev_servers() {
        for expected in [
            3000, 3002, 4173, 4321, 5001, 5173, 5175, 8001, 8081, 8787, 9000,
        ] {
            assert!(DEV_PORTS.contains(&expected), "missing port {expected}");
        }
    }

    fn urls<const N: usize>(all: [&str; N]) -> [Url; N] {
        all.map(|url| Url::parse(url).unwrap())
    }

    #[test]
    fn a_page_may_frame_any_site_and_what_it_makes_itself() {
        for url in urls([
            "http://localhost:3000/",
            "https://localhost:8443/app",
            "http://127.0.0.1:5173/page",
            "http://[::1]:3000/",
            "http://0.0.0.0:8000/",
            "about:blank",
            "about:srcdoc",
            "data:text/html,<p>hi</p>",
            "blob:http://localhost:3000/550e8400-e29b-41d4-a716-446655440000",
        ]) {
            assert!(
                may_navigate(&url, true) && may_navigate(&url, false),
                "{url}"
            );
            assert!(!is_elsewhere(&url), "{url}");
        }
        for url in urls([
            "https://example.com/",
            "http://localhost.example.com:3000/",
            "http://192.168.1.5:3000/",
        ]) {
            assert!(may_navigate(&url, true), "{url} in a frame");
            assert!(!may_navigate(&url, false), "{url} as the page");
            assert!(is_elsewhere(&url), "{url}");
        }
        for url in urls([
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@example.com",
            "vscode://file/etc/passwd",
        ]) {
            assert!(
                !may_navigate(&url, true) && !may_navigate(&url, false),
                "{url}"
            );
        }
    }

    #[test]
    fn a_page_that_leaves_this_computer_is_brought_back() {
        let [first, cart, elsewhere, blank] = urls([
            "http://localhost:3000/",
            "http://localhost:3000/cart",
            "https://example.com/pay",
            "about:blank",
        ]);
        let start = Instant::now();
        let mut visit = Visit {
            last: first.clone(),
            left: None,
        };
        assert_eq!(visit.started(&cart, start), None);
        visit.finished(&cart);
        assert_eq!(visit.started(&elsewhere, start), Some(cart.clone()));
        visit.finished(&elsewhere);
        visit.finished(&cart);

        let soon = start + Duration::from_secs(1);
        assert_eq!(visit.started(&elsewhere, soon), Some(blank.clone()));
        assert_eq!(visit.started(&blank, soon), None);
        visit.finished(&blank);
        let later = soon + LEAVES_AGAIN;
        assert_eq!(visit.started(&elsewhere, later), Some(cart));
    }
}
