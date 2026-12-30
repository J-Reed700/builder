//! Live preview loopback guard, click-to-inspect payload normalization, and
//! Tauri v2 child webview bridge helpers.

use anyhow::{Context, Result, bail, ensure};
use base64::Engine;
use builder_core::domain::image::{ImageRef, check_total};
use serde::{Deserialize, Serialize};
use std::net::{Ipv4Addr, Ipv6Addr};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
use url::{Host, Url};

pub const PREVIEW_WEBVIEW_LABEL: &str = "preview";
pub const MAX_PREVIEW_URL_BYTES: usize = 2048;
pub const MAX_PINNED_ELEMENTS: usize = 8;
const MAX_SCREENSHOT_BASE64_BYTES: usize = 8 * 1024 * 1024;

/// JavaScript inspect-mode overlay bridge injected into loopback preview views.
/// Uses a pointer-transparent fixed overlay so target application DOM nodes and
/// inline styles are never mutated.
pub const INSPECT_BRIDGE_SCRIPT: &str = r##"(function () {
  const host = (window.location && window.location.hostname || "").toLowerCase();
  if (host !== "127.0.0.1" && host !== "localhost" && host !== "[::1]" && host !== "::1") {
    return;
  }
  if (window.__BUILDER_INSPECT_INSTALLED__) {
    return;
  }
  window.__BUILDER_INSPECT_INSTALLED__ = true;
  window.__BUILDER_INSPECT_MODE__ = false;

  let overlay = null;
  let badge = null;

  function ensureOverlay() {
    if (overlay) return;
    overlay = document.createElement("div");
    overlay.id = "__builder_inspect_overlay";
    overlay.style.cssText = [
      "position:fixed",
      "pointer-events:none",
      "z-index:2147483647",
      "border:2px solid #7dcfff",
      "background:rgba(108,140,255,0.14)",
      "border-radius:4px",
      "display:none",
      "box-sizing:border-box",
      "transition:all 60ms ease-out"
    ].join(";");
    badge = document.createElement("div");
    badge.style.cssText = [
      "position:fixed",
      "pointer-events:none",
      "z-index:2147483647",
      "background:#0b0d12",
      "color:#7dcfff",
      "border:1px solid rgba(125,207,255,0.55)",
      "border-radius:4px",
      "padding:2px 6px",
      "font:11px/1.3 'JetBrains Mono', ui-monospace, monospace",
      "display:none",
      "max-width:320px",
      "white-space:nowrap",
      "overflow:hidden",
      "text-overflow:ellipsis"
    ].join(";");
    document.documentElement.appendChild(overlay);
    document.documentElement.appendChild(badge);
  }

  function hideOverlay() {
    if (overlay) overlay.style.display = "none";
    if (badge) badge.style.display = "none";
  }

  function computeSelector(el) {
    if (!el || el.nodeType !== 1) return "";
    if (el.id) return "#" + el.id;
    const parts = [];
    let cur = el;
    while (cur && cur.nodeType === 1 && parts.length < 4) {
      let part = cur.tagName.toLowerCase();
      if (cur.id) {
        parts.unshift("#" + cur.id);
        break;
      }
      if (cur.classList && cur.classList.length > 0) {
        const cls = Array.from(cur.classList).slice(0, 2).join(".");
        if (cls) part += "." + cls;
      }
      parts.unshift(part);
      cur = cur.parentElement;
    }
    return parts.join(" > ");
  }

  function detectSourceHint(el) {
    const direct = el.getAttribute("data-source") || el.getAttribute("data-src") || el.getAttribute("data-component");
    if (direct) return direct;
    for (const key of Object.keys(el)) {
      if (key.startsWith("__reactFiber$") || key.startsWith("__reactInternalInstance$")) {
        const fiber = el[key];
        const src = fiber && (fiber._debugSource || (fiber.return && fiber.return._debugSource));
        if (src && src.fileName) {
          return src.fileName + ":" + (src.lineNumber || 1);
        }
      }
    }
    return computeSelector(el);
  }

  function summarizeStyles(el) {
    const cs = window.getComputedStyle(el);
    return [
      cs.display,
      cs.fontSize,
      cs.color,
      cs.backgroundColor,
      "pad:" + cs.padding
    ].filter(Boolean).join(" · ");
  }

  function buildPayload(el) {
    const r = el.getBoundingClientRect();
    return {
      url: window.location.href,
      source_hint: detectSourceHint(el),
      selector: computeSelector(el),
      tag: el.tagName.toLowerCase(),
      styles_summary: summarizeStyles(el),
      text_excerpt: (el.innerText || el.textContent || "").trim().slice(0, 200),
      rect: { x: r.x, y: r.y, width: r.width, height: r.height },
      screenshot_base64: null
    };
  }

  window.__BUILDER_SET_INSPECT_MODE__ = function (enabled) {
    window.__BUILDER_INSPECT_MODE__ = Boolean(enabled);
    if (!window.__BUILDER_INSPECT_MODE__) {
      hideOverlay();
    }
  };

  window.addEventListener("message", function (ev) {
    if (ev.data && ev.data.type === "builder_set_inspect_mode") {
      window.__BUILDER_SET_INSPECT_MODE__(Boolean(ev.data.enabled));
    }
  });

  document.addEventListener("mousemove", function (ev) {
    if (!window.__BUILDER_INSPECT_MODE__) return;
    const target = ev.target;
    if (!target || target === overlay || target === badge || target === document.documentElement) {
      hideOverlay();
      return;
    }
    ensureOverlay();
    const r = target.getBoundingClientRect();
    overlay.style.display = "block";
    overlay.style.left = r.left + "px";
    overlay.style.top = r.top + "px";
    overlay.style.width = r.width + "px";
    overlay.style.height = r.height + "px";
    badge.style.display = "block";
    badge.style.left = Math.max(4, r.left) + "px";
    badge.style.top = Math.max(4, r.top - 22) + "px";
    badge.textContent = detectSourceHint(target);
  }, true);

  document.addEventListener("click", function (ev) {
    if (!window.__BUILDER_INSPECT_MODE__) return;
    const target = ev.target;
    if (!target || target === overlay || target === badge) return;
    ev.preventDefault();
    ev.stopPropagation();
    const element = buildPayload(target);
    if (window.__TAURI_INTERNALS__ && typeof window.__TAURI_INTERNALS__.invoke === "function") {
      window.__TAURI_INTERNALS__.invoke("pin_inspected_element", { element }).catch(function () {});
    } else if (window.parent && window.parent !== window) {
      window.parent.postMessage({ type: "builder_inspect_pin", element }, "*");
    }
  }, true);
})();"##;

/// Validate that `raw` is a loopback HTTP URL (`http://127.0.0.1[:port]/...`
/// or `http://localhost[:port]/...` or `http://[::1][:port]/...`).
pub fn validate_preview_url(raw: &str) -> Result<Url> {
    let trimmed = raw.trim();
    ensure!(!trimmed.is_empty(), "Preview URL cannot be empty");
    ensure!(
        trimmed.len() <= MAX_PREVIEW_URL_BYTES,
        "Preview URL exceeds {MAX_PREVIEW_URL_BYTES} bytes"
    );
    ensure!(
        !trimmed
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace()),
        "Preview URL cannot contain whitespace or control characters"
    );
    let url = Url::parse(trimmed).context("Invalid preview URL")?;
    ensure!(
        url.scheme() == "http",
        "Preview URL must use http:// on localhost or 127.0.0.1"
    );
    ensure!(
        url.username().is_empty() && url.password().is_none(),
        "Preview URL cannot contain embedded credentials"
    );
    let is_loopback = match url.host() {
        Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip == Ipv6Addr::LOCALHOST,
        None => false,
    };
    ensure!(
        is_loopback,
        "Preview URL must target loopback only (localhost or 127.0.0.1)"
    );
    Ok(url)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ElementRect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl ElementRect {
    fn sanitized(self) -> Self {
        let clean = |v: f64| if v.is_finite() { v } else { 0.0 };
        Self {
            x: clean(self.x),
            y: clean(self.y),
            width: clean(self.width).max(0.0),
            height: clean(self.height).max(0.0),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InspectedElement {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub source_hint: String,
    #[serde(default)]
    pub selector: String,
    #[serde(default)]
    pub tag: String,
    #[serde(default)]
    pub styles_summary: String,
    #[serde(default)]
    pub text_excerpt: String,
    #[serde(default)]
    pub rect: ElementRect,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_base64: Option<String>,
}

impl InspectedElement {
    pub fn sanitize_and_bound(&mut self, fallback_url: Option<&str>) -> Result<()> {
        let raw_url = if self.url.trim().is_empty() {
            fallback_url.context("Inspected element requires a loopback preview URL")?
        } else {
            self.url.as_str()
        };
        let validated = validate_preview_url(raw_url)?;
        self.url = validated.to_string();
        self.source_hint = sanitize_bounded_text(&self.source_hint, 256);
        self.selector = sanitize_bounded_text(&self.selector, 256);
        self.tag = sanitize_bounded_text(&self.tag, 64);
        self.styles_summary = sanitize_bounded_text(&self.styles_summary, 512);
        self.text_excerpt = sanitize_bounded_text(&self.text_excerpt, 512);
        self.rect = self.rect.sanitized();
        if self.selector.is_empty() && self.source_hint.is_empty() && self.tag.is_empty() {
            bail!("Inspected element must identify a selector, tag, or source hint");
        }
        if let Some(b64) = &self.screenshot_base64 {
            let trimmed = b64.trim();
            if trimmed.is_empty() {
                self.screenshot_base64 = None;
            } else {
                ensure!(
                    trimmed.len() <= MAX_SCREENSHOT_BASE64_BYTES,
                    "Inspected element screenshot exceeds size limit"
                );
                self.screenshot_base64 = Some(trimmed.to_owned());
                let _ = self.decode_screenshot(0)?;
            }
        }
        Ok(())
    }

    fn decode_screenshot(&self, index: usize) -> Result<Option<ImageRef>> {
        let Some(raw) = &self.screenshot_base64 else {
            return Ok(None);
        };
        let encoded = match raw.split_once(";base64,") {
            Some((prefix, payload)) if prefix.starts_with("data:image/") => payload,
            Some(_) => bail!("Unsupported screenshot data URL prefix"),
            None => raw.as_str(),
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded.trim())
            .context("Invalid base64 screenshot payload")?;
        let image = ImageRef::attach(&format!("inspect-{}.png", index + 1), &bytes)
            .map_err(anyhow::Error::msg)?;
        Ok(Some(image))
    }
}

fn sanitize_bounded_text(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for ch in input.chars() {
        if ch.is_control() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !last_space {
                out.push(' ');
                last_space = true;
            }
        } else {
            out.push(ch);
            last_space = false;
        }
        if out.chars().count() >= max_chars {
            break;
        }
    }
    out.trim().to_owned()
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InspectState {
    pub preview_url: Option<String>,
    pub inspect_mode: bool,
    pub pinned: Vec<InspectedElement>,
}

impl InspectState {
    pub fn set_preview_url(&mut self, raw: &str) -> Result<Url> {
        let url = validate_preview_url(raw)?;
        self.preview_url = Some(url.to_string());
        Ok(url)
    }

    pub fn set_inspect_mode(&mut self, enabled: bool) {
        self.inspect_mode = enabled;
    }

    pub fn pin_element(&mut self, mut element: InspectedElement) -> Result<InspectedElement> {
        element.sanitize_and_bound(self.preview_url.as_deref())?;
        if let Some(existing) = self
            .pinned
            .iter_mut()
            .find(|item| item.url == element.url && item.selector == element.selector)
        {
            *existing = element.clone();
            return Ok(element);
        }
        if self.pinned.len() >= MAX_PINNED_ELEMENTS {
            self.pinned.remove(0);
        }
        self.pinned.push(element.clone());
        Ok(element)
    }

    pub fn unpin_element(&mut self, index: Option<usize>, selector: Option<&str>) -> bool {
        if let Some(idx) = index {
            if idx < self.pinned.len() {
                self.pinned.remove(idx);
                return true;
            }
            return false;
        }
        if let Some(sel) = selector {
            let before = self.pinned.len();
            self.pinned.retain(|item| item.selector != sel);
            return self.pinned.len() != before;
        }
        let had_items = !self.pinned.is_empty();
        self.pinned.clear();
        had_items
    }

    /// Format pinned DOM/CSS/source metadata and decoded PNG screenshots into a
    /// `Session` prompt turn payload.
    pub fn build_prompt_with_pinned(&self, user_prompt: &str) -> Result<(String, Vec<ImageRef>)> {
        let trimmed = user_prompt.trim();
        ensure!(!trimmed.is_empty(), "Prompt is empty");
        if self.pinned.is_empty() {
            return Ok((trimmed.to_owned(), Vec::new()));
        }
        let mut images = Vec::new();
        let mut lines = vec!["[Pinned Live Preview Context]".to_owned()];
        for (idx, item) in self.pinned.iter().enumerate() {
            let title = if item.source_hint.is_empty() {
                &item.selector
            } else {
                &item.source_hint
            };
            lines.push(format!(
                "{}. {} (tag: <{}>, selector: {})",
                idx + 1,
                title,
                if item.tag.is_empty() {
                    "element"
                } else {
                    item.tag.as_str()
                },
                item.selector
            ));
            lines.push(format!("   url: {}", item.url));
            if !item.styles_summary.is_empty() {
                lines.push(format!("   styles: {}", item.styles_summary));
            }
            lines.push(format!(
                "   rect: x={:.1}, y={:.1}, width={:.1}, height={:.1}",
                item.rect.x, item.rect.y, item.rect.width, item.rect.height
            ));
            if !item.text_excerpt.is_empty() {
                lines.push(format!("   text: \"{}\"", item.text_excerpt));
            }
            if let Some(image) = item.decode_screenshot(idx)? {
                lines.push(format!("   screenshot: {}", image.summary()));
                images.push(image);
            }
        }
        check_total(images.iter().map(|img| img.bytes)).map_err(anyhow::Error::msg)?;
        let prompt = format!("{}\n\nUser request:\n{trimmed}", lines.join("\n"));
        Ok((prompt, images))
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct PreviewBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Attach or update the child `Webview` over Pane 3 in Tauri v2, injecting
/// `INSPECT_BRIDGE_SCRIPT` and guarding all navigations to loopback origins.
pub fn sync_preview_webview<R: tauri::Runtime>(
    window: &tauri::Window<R>,
    url: &Url,
    inspect_mode: bool,
    bounds: Option<PreviewBounds>,
) -> Result<()> {
    use tauri::Manager;

    validate_preview_url(url.as_str())?;
    let bounds = bounds.unwrap_or(PreviewBounds {
        x: 840.0,
        y: 96.0,
        width: 580.0,
        height: 760.0,
    });
    if let Some(webview) = window.get_webview(PREVIEW_WEBVIEW_LABEL) {
        webview.navigate(url.clone())?;
        webview.set_position(tauri::LogicalPosition::new(bounds.x, bounds.y))?;
        webview.set_size(tauri::LogicalSize::new(bounds.width, bounds.height))?;
        let mode_js = format!("window.__BUILDER_SET_INSPECT_MODE__?.({inspect_mode});");
        let _ = webview.eval(mode_js);
        return Ok(());
    }
    let builder = tauri::webview::WebviewBuilder::new(
        PREVIEW_WEBVIEW_LABEL,
        tauri::WebviewUrl::External(url.clone()),
    )
    .initialization_script(INSPECT_BRIDGE_SCRIPT)
    .on_navigation(|target| validate_preview_url(target.as_str()).is_ok());

    let webview = window.add_child(
        builder,
        tauri::LogicalPosition::new(bounds.x, bounds.y),
        tauri::LogicalSize::new(bounds.width, bounds.height),
    )?;
    let mode_js = format!("window.__BUILDER_SET_INSPECT_MODE__?.({inspect_mode});");
    let _ = webview.eval(mode_js);
    Ok(())
}

/// Headless loopback HTTP preview server for automated inspect-bridge tests
/// and standalone preview smoke checks.
pub struct LoopbackPreviewServer {
    pub url: Url,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl LoopbackPreviewServer {
    pub async fn start(body_html: impl Into<String>) -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let url = validate_preview_url(&format!("http://127.0.0.1:{}/", addr.port()))?;
        let html = format!(
            "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><title>Preview</title></head><body>{}<script>{}</script></body></html>",
            body_html.into(),
            INSPECT_BRIDGE_SCRIPT
        );
        let (shutdown_tx, mut shutdown_rx) = oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = &mut shutdown_rx => break,
                    accepted = listener.accept() => {
                        let Ok((mut stream, _)) = accepted else {
                            break;
                        };
                        let payload = html.clone();
                        tokio::spawn(async move {
                            let mut buf = [0u8; 2048];
                            let _ = stream.read(&mut buf).await;
                            let response = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                payload.len(),
                                payload
                            );
                            let _ = stream.write_all(response.as_bytes()).await;
                            let _ = stream.shutdown().await;
                        });
                    }
                }
            }
        });
        Ok(Self {
            url,
            shutdown_tx: Some(shutdown_tx),
        })
    }

    pub fn stop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for LoopbackPreviewServer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;

    fn tiny_rgba_png_base64() -> String {
        // 1x1 RGBA PNG
        let bytes: &[u8] = &[
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ];
        base64::engine::general_purpose::STANDARD.encode(bytes)
    }

    #[test]
    fn validate_preview_url_accepts_loopback_and_rejects_remote_origins() {
        assert!(validate_preview_url("http://127.0.0.1:3000/checkout").is_ok());
        assert!(validate_preview_url("http://localhost:5173/").is_ok());
        assert!(validate_preview_url("http://localhost/app?tab=1").is_ok());
        assert!(validate_preview_url("http://[::1]:8080/").is_ok());

        for bad in [
            "",
            "   ",
            "https://example.com",
            "http://example.com:3000",
            "http://169.254.169.254/latest/meta-data",
            "http://192.168.1.10:3000",
            "http://127.0.0.2:3000",
            "http://localhost.evil.com:3000",
            "http://user:pass@127.0.0.1:3000",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "http://127.0.0.1:3000/bad path",
        ] {
            assert!(
                validate_preview_url(bad).is_err(),
                "expected rejection for {bad:?}"
            );
        }
    }

    #[test]
    fn pin_and_build_prompt_formats_metadata_and_attaches_screenshot() {
        let mut state = InspectState::default();
        state
            .set_preview_url("http://127.0.0.1:3000/checkout")
            .unwrap();
        state.set_inspect_mode(true);
        state
            .pin_element(InspectedElement {
                url: String::new(),
                source_hint: "PayButton.tsx:42\n\x07".into(),
                selector: "button.pay-cta".into(),
                tag: "button".into(),
                styles_summary: "inline-flex · 14px · #6c8cff".into(),
                text_excerpt: "Pay $29.00".into(),
                rect: ElementRect {
                    x: 10.0,
                    y: 20.0,
                    width: 240.0,
                    height: 40.0,
                },
                screenshot_base64: Some(format!(
                    "data:image/png;base64,{}",
                    tiny_rgba_png_base64()
                )),
            })
            .unwrap();

        let (prompt, images) = state
            .build_prompt_with_pinned("Make this button full-width with loading spinner")
            .unwrap();
        assert!(prompt.contains("[Pinned Live Preview Context]"));
        assert!(prompt.contains("PayButton.tsx:42"));
        assert!(prompt.contains("button.pay-cta"));
        assert!(prompt.contains("inline-flex · 14px · #6c8cff"));
        assert!(prompt.contains("Make this button full-width with loading spinner"));
        assert!(!prompt.contains('\x07'));
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].media_type, "image/png");
    }

    #[test]
    fn unpin_removes_by_selector_or_index() {
        let mut state = InspectState::default();
        state.set_preview_url("http://localhost:3000").unwrap();
        state
            .pin_element(InspectedElement {
                url: String::new(),
                source_hint: "A.tsx:1".into(),
                selector: ".a".into(),
                tag: "div".into(),
                styles_summary: String::new(),
                text_excerpt: String::new(),
                rect: ElementRect::default(),
                screenshot_base64: None,
            })
            .unwrap();
        state
            .pin_element(InspectedElement {
                url: String::new(),
                source_hint: "B.tsx:2".into(),
                selector: ".b".into(),
                tag: "button".into(),
                styles_summary: String::new(),
                text_excerpt: String::new(),
                rect: ElementRect::default(),
                screenshot_base64: None,
            })
            .unwrap();
        assert_eq!(state.pinned.len(), 2);
        assert!(state.unpin_element(None, Some(".a")));
        assert_eq!(state.pinned.len(), 1);
        assert!(state.unpin_element(Some(0), None));
        assert!(state.pinned.is_empty());
    }

    #[test]
    fn pin_element_rejects_invalid_base64_or_malformed_data_url_eagerly() {
        let mut state = InspectState::default();
        state.set_preview_url("http://127.0.0.1:3000").unwrap();

        let make_el = |screenshot: &str| InspectedElement {
            url: String::new(),
            source_hint: "Btn.tsx:9".into(),
            selector: "button.btn".into(),
            tag: "button".into(),
            styles_summary: String::new(),
            text_excerpt: String::new(),
            rect: ElementRect::default(),
            screenshot_base64: Some(screenshot.to_owned()),
        };

        assert!(
            state.pin_element(make_el("not valid base64!!")).is_err(),
            "invalid raw base64 must be rejected at pin time"
        );
        assert!(
            state
                .pin_element(make_el(&format!(
                    "data:text/plain;base64,{}",
                    tiny_rgba_png_base64()
                )))
                .is_err(),
            "non-image data URL prefix must be rejected at pin time"
        );
        assert!(
            state
                .pin_element(make_el(&format!(
                    "data:image/png;base64,{}",
                    base64::engine::general_purpose::STANDARD.encode(b"not a png")
                )))
                .is_err(),
            "non-image bytes must be rejected at pin time"
        );
        assert!(
            state.pinned.is_empty(),
            "rejected pins must not mutate InspectState::pinned"
        );
    }

    #[tokio::test]
    async fn loopback_preview_server_injects_inspect_bridge_script() {
        let mut server = LoopbackPreviewServer::start(
            "<button data-source='PayButton.tsx:42' class='pay-cta'>Pay</button>",
        )
        .await
        .unwrap();
        let addr = format!(
            "{}:{}",
            server.url.host_str().unwrap(),
            server.url.port().unwrap()
        );
        let mut stream = TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut body = String::new();
        stream.read_to_string(&mut body).await.unwrap();
        assert!(body.contains("200 OK"));
        assert!(body.contains("__BUILDER_SET_INSPECT_MODE__"));
        assert!(body.contains("PayButton.tsx:42"));
        server.stop();
    }
}
