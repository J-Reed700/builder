//! The live preview: the user's own app, from their own server, next to the
//! chat. Clicking an element in it adds that element to the next message.

use crate::projects::{Desktop, Project, locked, open_outside, page_of, tell, window_of};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{path::Path, time::Duration};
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
    let here = match url.host() {
        Some(Host::Domain(name)) => name == "localhost",
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => ip.is_loopback() || ip.is_unspecified(),
        None => false,
    };
    if !here || !matches!(url.scheme(), "http" | "https") {
        bail!("The preview shows apps running on this computer, such as http://localhost:3000");
    }
    if url.host_str() != Some("127.0.0.1") {
        url.set_host(Some("localhost"))?;
    }
    Ok(url)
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

fn view(app: &AppHandle, id: u32) -> Option<Webview> {
    app.get_webview(&format!("preview-{id}"))
}

/// The address the preview shows, if it is open.
pub fn showing(app: &AppHandle, id: u32) -> Option<String> {
    Some(view(app, id)?.url().ok()?.into())
}

/// Show `typed` in the project's preview, opening it if needed.
pub async fn open(app: &AppHandle, project: &Project, typed: &str) -> Result<String> {
    let url = address(typed)?;
    check(&url).await?;
    app.state::<Desktop>().save(|saved| {
        saved.opened(&project.workspace).preview = Some(url.to_string());
    });
    match view(app, project.id) {
        Some(view) => view.navigate(url.clone())?,
        None => create(app, project, url.clone())?,
    }
    Ok(url.into())
}

fn create(app: &AppHandle, project: &Project, url: Url) -> Result<()> {
    let id = project.id;
    let window = window_of(app, id).context("The project was closed")?;
    let page = page_of(app, id).context("The project was closed")?;
    let smallest = LogicalSize::<f64>::from(SMALLEST);
    let size = window
        .inner_size()?
        .to_logical::<f64>(window.scale_factor()?);
    window.set_min_size(Some(smallest))?;
    if size.width < smallest.width {
        window.set_size(LogicalSize::new(smallest.width, size.height))?;
    }

    let room = page.size()?;
    let chat = chat_width(room.width, *locked(&project.share));
    let handle = app.clone();
    let preview = WebviewBuilder::new(format!("preview-{id}"), WebviewUrl::External(url))
        .initialization_script(PICK)
        .auto_resize()
        // The user is still in the chat.
        .focused(false)
        .devtools(true)
        .on_navigation(|to| matches!(to.scheme(), "http" | "https" | "about" | "blob" | "data"))
        .on_new_window(|url, _| {
            open_outside(&url);
            NewWindowResponse::Deny
        })
        .on_download(|_, _| true)
        .on_page_load(move |_, load| {
            if load.event() == PageLoadEvent::Finished {
                tell(&handle, id, json!({ "type": "preview", "url": load.url() }));
            }
        });
    let (position, rest) = right_of(room, chat);
    window.add_child(preview, position, rest)?;
    place(&page, 0, chat, room.height)
}

/// Close the preview and give its room back to the chat.
pub fn close(app: &AppHandle, id: u32) -> Result<()> {
    let Some(view) = view(app, id) else {
        return Ok(());
    };
    let page = page_of(app, id).context("The project was closed")?;
    let (left, right) = (page.size()?, view.size()?);
    view.close()?;
    if let Some(window) = window_of(app, id) {
        window.set_min_size(Some(LogicalSize::<f64>::from(crate::projects::SMALLEST)))?;
    }
    place(&page, 0, left.width + right.width, left.height)
}

/// Move the divider to `x`, in the chat page's own pixels.
pub fn split(app: &AppHandle, project: &Project, x: f64) -> Result<()> {
    let preview = view(app, project.id).context("The preview is closed")?;
    let page = page_of(app, project.id).context("The project was closed")?;
    let (left, right) = (page.size()?, preview.size()?);
    let room = PhysicalSize::new(left.width + right.width, left.height);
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
pub fn pick(app: &AppHandle, id: u32, on: bool) -> Result<()> {
    let view = view(app, id).context("The preview is closed")?;
    view.eval(format!("window.__buildogPick?.({on})"))?;
    if on {
        // So that Esc reaches it.
        view.set_focus()?;
    }
    Ok(())
}

pub async fn reload(app: &AppHandle, id: u32) -> Result<()> {
    let view = view(app, id).context("The preview is closed")?;
    check(&view.url()?).await?;
    Ok(view.reload()?)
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
            drop(listener);
            let error = check(&url).await.unwrap_err().to_string();
            assert!(error.contains(&format!("127.0.0.1:{port}")), "{error}");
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
}
