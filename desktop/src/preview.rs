//! The live preview: the user's own app, from their own server, next to the
//! chat. Clicking an element in it adds that element to the next message.

use crate::projects::{Desktop, Project, locked, open_outside, page_of, tell, window_of};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    net::{Ipv4Addr, Ipv6Addr},
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tauri::{
    AppHandle, LogicalSize, Manager, PhysicalPosition, PhysicalSize, Rect, Webview, WebviewUrl,
    webview::{NewWindowResponse, PageLoadEvent, WebviewBuilder},
};
use tokio::net::TcpStream;
use url::{Host, Url};

/// The smallest window that holds both sides, in logical pixels.
const SMALLEST: (f64, f64) = (900.0, 480.0);
/// The chat's share of the window stays within these, so neither side vanishes.
const SHARES: std::ops::RangeInclusive<f64> = 0.3..=0.7;
/// Highlights the element under the pointer and reports the one clicked.
const PICK: &str = include_str!("pick.js");
/// Opens links to other sites in the user's browser.
const LINKS: &str = include_str!("links.js");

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

/// Common localhost development server ports probed in parallel.
pub const DEV_PORTS: &[u16] = &[
    3000, 3001, 4000, 4173, 4200, 5000, 5173, 5174, 8000, 8080, 8787, 8888,
];
const PORT_PROBE_TIMEOUT: Duration = Duration::from_millis(120);

/// The address a person means by `3000`, `localhost:3000/cart` or a full URL.
/// Only this computer's own servers: this is a preview, not a browser.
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
    // Servers also print the address they listen on, which is not always one to
    // visit. `capabilities/preview.json` knows the two names left here.
    if !is_loopback_origin(&url) {
        bail!("The preview shows apps running on this computer, such as http://localhost:3000");
    }
    if url.host_str() != Some("127.0.0.1") {
        url.set_host(Some("localhost"))?;
    }
    Ok(url)
}

pub fn needs_server_check(url: &Url) -> bool {
    matches!(url.scheme(), "http" | "https")
}

/// A web view shows nothing at all for a server that is not running, so check.
async fn check(url: &Url) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    let port = url.port_or_known_default().unwrap_or(80);
    let connected = tokio::time::timeout(Duration::from_secs(3), TcpStream::connect((host, port)));
    if !matches!(connected.await, Ok(Ok(_))) {
        bail!("Nothing is running at {host}:{port}. Start your app's server, then try again.");
    }
    Ok(())
}

async fn probe_port(port: u16, timeout: Duration) -> bool {
    tokio::time::timeout(timeout, async move {
        tokio::select! {
            Ok(_) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)) => true,
            Ok(_) = TcpStream::connect((Ipv6Addr::LOCALHOST, port)) => true,
            else => false,
        }
    })
    .await
    .unwrap_or(false)
}

/// Concurrently probe `ports` on loopback within `timeout`, returning active URLs.
pub async fn probe_ports(ports: &[u16], timeout: Duration) -> Vec<String> {
    let tasks: Vec<_> = ports
        .iter()
        .copied()
        .map(|port| {
            tauri::async_runtime::spawn(async move {
                probe_port(port, timeout)
                    .await
                    .then(|| format!("http://localhost:{port}"))
            })
        })
        .collect();
    let mut urls = Vec::new();
    for task in tasks {
        if let Ok(Some(url)) = task.await {
            urls.push(url);
        }
    }
    urls
}

pub async fn detect_ports() -> Vec<String> {
    probe_ports(DEV_PORTS, PORT_PROBE_TIMEOUT).await
}

fn view(app: &AppHandle, id: u32) -> Option<Webview> {
    app.get_webview(&format!("preview-{id}"))
}

/// The address the preview shows, if it is open.
pub fn showing(app: &AppHandle, id: u32) -> Option<String> {
    Some(view(app, id)?.url().ok()?.into())
}

/// Clear an armed picker state and notify the chat page (`pick-ended`) if
/// picking was active.
fn cancel_picking(app: &AppHandle, project: &Project) {
    if project.consume_pick() {
        tell(app, project.id, json!({ "type": "pick-ended" }));
    }
}

/// Show `typed` in the project's preview, opening it if needed.
pub async fn open(app: &AppHandle, project: &Arc<Project>, typed: &str) -> Result<String> {
    let url = address(typed)?;
    check(&url).await?;
    app.state::<Desktop>().save(|saved| {
        saved.opened(&project.workspace).preview = Some(url.to_string());
    });
    match view(app, project.id) {
        Some(view) => {
            cancel_picking(app, project);
            view.navigate(url.clone())?;
        }
        None => create(app, project, url.clone())?,
    }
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

    // Compute the target physical room directly instead of reading `page.size()`
    // right after `window.set_size()`, which can lag before child auto-resize runs.
    let room = target_room(window.inner_size().unwrap_or(current), smallest, scale);
    let chat = chat_width(room.width, *locked(&project.share));
    let (handle, asked) = (app.clone(), app.clone());
    let visit = Mutex::new(Visit {
        last: url.clone(),
        left: None,
    });
    let loading = project.clone();
    let preview = WebviewBuilder::new(format!("preview-{id}"), WebviewUrl::External(url))
        .initialization_script(PICK)
        .initialization_script_for_all_frames(LINKS)
        .auto_resize()
        // Let HTML5 drag-and-drop work inside the user's previewed app.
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
    let (position, rest) = right_of(room, chat);
    window.add_child(preview, position, rest)?;
    place(&page, 0, chat, room.height)
}

/// Close the preview and give its room back to the chat.
pub fn close(app: &AppHandle, project: &Project) -> Result<()> {
    cancel_picking(app, project);
    let Some(view) = view(app, project.id) else {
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
    place(&page, 0, room.width, room.height)
}

/// Move the divider to `x`, in the chat page's own pixels.
pub fn split(app: &AppHandle, project: &Project, x: f64) -> Result<()> {
    let preview = view(app, project.id).context("The preview is closed")?;
    let page = page_of(app, project.id).context("The project was closed")?;
    let (left, right) = (page.size()?, preview.size()?);
    let room = window_of(app, project.id)
        .and_then(|window| window.inner_size().ok())
        .filter(|size| size.width > 0 && size.height > 0)
        .unwrap_or_else(|| PhysicalSize::new(left.width + right.width, left.height));
    let scale = page.window().scale_factor()? * *locked(&project.zoom);
    let share = (x * scale / f64::from(room.width)).clamp(*SHARES.start(), *SHARES.end());
    *locked(&project.share) = share;
    let chat = chat_width(room.width, share);
    let (position, rest) = right_of(room, chat);
    place(&page, 0, chat, room.height)?;
    place(&preview, position.x, rest.width, rest.height)
}

fn chat_width(room: u32, share: f64) -> u32 {
    (f64::from(room) * share.clamp(*SHARES.start(), *SHARES.end())).round() as u32
}

fn right_of(room: PhysicalSize<u32>, chat: u32) -> (PhysicalPosition<i32>, PhysicalSize<u32>) {
    (
        PhysicalPosition::new(chat as i32, 0),
        PhysicalSize::new(room.width - chat, room.height),
    )
}

/// Both sides then keep their share when the window is resized.
fn place(view: &Webview, x: i32, width: u32, height: u32) -> Result<()> {
    Ok(view.set_bounds(Rect {
        position: PhysicalPosition::new(x, 0).into(),
        size: PhysicalSize::new(width, height).into(),
    })?)
}

/// Start or stop choosing an element.
pub fn pick(app: &AppHandle, project: &Project, on: bool) -> Result<()> {
    if !on {
        project.set_picking(false);
        if let Some(view) = view(app, project.id) {
            view.eval("window.__buildogPick?.(false)")?;
        }
        return Ok(());
    }
    let view = view(app, project.id).context("The preview is closed")?;
    view.eval("window.__buildogPick?.(true)")?;
    // So that Esc reaches it. Picking counts as started only once both worked.
    if let Err(error) = view.set_focus() {
        let _ = view.eval("window.__buildogPick?.(false)");
        project.set_picking(false);
        return Err(error.into());
    }
    project.set_picking(true);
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

/// An element the user picked, as `pick.js` describes it.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Element {
    /// Matches this element alone in its page.
    pub selector: String,
    /// Its opening tag.
    pub tag: String,
    pub text: String,
    /// The component that renders it, when the framework says.
    pub component: String,
    /// The file and line that write it, when the framework says.
    pub source: String,
    pub size: String,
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
        Self {
            selector: line(self.selector),
            tag: line(self.tag),
            text: line(self.text),
            component: line(self.component),
            source: line(within(&self.source, workspace)),
            size: line(self.size),
        }
    }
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
    fn an_address_can_be_typed_short() {
        for (typed, url) in [
            ("3000", "http://localhost:3000/"),
            (":5173", "http://localhost:5173/"),
            (
                " localhost:8080/cart?x=1 ",
                "http://localhost:8080/cart?x=1",
            ),
            ("127.0.0.1:4000", "http://127.0.0.1:4000/"),
            ("http://0.0.0.0:8000/a", "http://localhost:8000/a"),
            ("https://localhost:3000", "https://localhost:3000/"),
            ("http://[::1]:3000", "http://localhost:3000/"),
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
    fn port_detection_finds_listening_loopback_servers_in_order() {
        tauri::async_runtime::block_on(async {
            let first = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let second = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let p1 = first.local_addr().unwrap().port();
            let p2 = second.local_addr().unwrap().port();
            let closed = dead.local_addr().unwrap().port();
            drop(dead);

            let detected = probe_ports(&[p1, closed, p2], Duration::from_millis(120)).await;
            assert_eq!(
                detected,
                vec![
                    format!("http://localhost:{p1}"),
                    format!("http://localhost:{p2}"),
                ]
            );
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
    fn narrow_window_target_room_expands_to_scaled_minimum() {
        let smallest = LogicalSize::<f64>::from(SMALLEST);
        // Narrow 600x700 logical window at 2x Retina (1200x1400 physical) must
        // expand to 1800x1400 before computing the split pane widths.
        let room = target_room(PhysicalSize::new(1200, 1400), smallest, 2.0);
        assert_eq!(room, PhysicalSize::new(1800, 1400));
        // Wide window keeps its actual physical width and height.
        let wide = target_room(PhysicalSize::new(2560, 1600), smallest, 2.0);
        assert_eq!(wide, PhysicalSize::new(2560, 1600));
    }

    #[test]
    fn what_a_page_says_about_an_element_is_kept_short() {
        let element = Element {
            selector: "#pay".into(),
            text: format!("Pay\n\n  now\u{7} {}", "x".repeat(500)),
            source: "/work/site/src/Pay.tsx:12".into(),
            ..Default::default()
        }
        .bounded(Path::new("/work/site"));
        assert_eq!(Path::new(&element.source), Path::new("src/Pay.tsx:12"));
        assert_eq!(element.selector, "#pay");
        assert!(element.text.starts_with("Pay now x"));
        assert_eq!(element.text.chars().count(), 300);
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
        // The web view may report the site it is leaving once more.
        visit.finished(&elsewhere);
        visit.finished(&cart);

        // An app that leaves whenever it loads is not loaded forever.
        let soon = start + Duration::from_secs(1);
        assert_eq!(visit.started(&elsewhere, soon), Some(blank.clone()));
        assert_eq!(visit.started(&blank, soon), None);
        visit.finished(&blank);
        let later = soon + LEAVES_AGAIN;
        assert_eq!(visit.started(&elsewhere, later), Some(cart));
    }
}
