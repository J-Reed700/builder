//! Safe, cross-platform wrappers around OS-specific desktop APIs so the main
//! `buildog-desktop` crate can maintain `#![forbid(unsafe_code)]`.

#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::time::Duration;
use tauri::{AppHandle, Rect, Webview, Window};

#[cfg(any(target_os = "macos", target_os = "windows"))]
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(5);

/// Tactile feedback pattern for supported platforms (macOS Force Touch trackpads).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HapticKind {
    Selection,
    Impact,
    Success,
}

impl HapticKind {
    pub fn parse(kind: &str) -> Option<Self> {
        match kind.trim().to_ascii_lowercase().as_str() {
            "selection" => Some(Self::Selection),
            "impact" => Some(Self::Impact),
            "success" => Some(Self::Success),
            _ => None,
        }
    }
}

/// Enable native macOS window tabbing on `window` with a shared group identifier.
/// Safe no-op on Windows and Linux.
pub fn configure_native_tabbing(window: &Window, identifier: &str) {
    #[cfg(target_os = "macos")]
    {
        let window_handle = window.clone();
        let ident = identifier.to_owned();
        let _ = window.run_on_main_thread(move || {
            macos::configure_tabbing(&window_handle, &ident);
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, identifier);
    }
}

/// Trigger subtle native trackpad haptic feedback on macOS.
/// Safe no-op on Windows and Linux.
pub fn trigger_haptic(app: &AppHandle, kind: HapticKind) {
    #[cfg(target_os = "macos")]
    {
        let _ = app.run_on_main_thread(move || {
            macos::perform_haptic(kind);
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, kind);
    }
}

/// Update both the chat webview and preview webview bounds atomically in a single
/// native compositor transaction (macOS `CATransaction`, Windows `BeginDeferWindowPos`).
pub fn place_split_atomic(
    app: &AppHandle,
    page: &Webview,
    page_rect: Rect,
    preview: &Webview,
    preview_rect: Rect,
) -> tauri::Result<()> {
    let page = page.clone();
    let preview = preview.clone();
    app.run_on_main_thread(move || {
        #[cfg(target_os = "macos")]
        {
            macos::with_catransaction(|| {
                let _ = page.set_bounds(page_rect);
                let _ = preview.set_bounds(preview_rect);
            });
        }
        #[cfg(target_os = "windows")]
        {
            if !windows_impl::place_split_deferred(&page, page_rect, &preview, preview_rect) {
                let _ = page.set_bounds(page_rect);
                let _ = preview.set_bounds(preview_rect);
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            let _ = page.set_bounds(page_rect);
            let _ = preview.set_bounds(preview_rect);
        }
    })
}

/// Capture a PNG screenshot of `webview` using native platform APIs
/// (`WKWebView.takeSnapshot` on macOS, `ICoreWebView2.CapturePreview` on Windows).
pub async fn snapshot_webview_png(webview: &Webview) -> Result<Vec<u8>, String> {
    #[cfg(target_os = "macos")]
    {
        macos::snapshot_png(webview).await
    }
    #[cfg(target_os = "windows")]
    {
        windows_impl::snapshot_png(webview).await
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = webview;
        Err("Preview screenshots are not supported on this platform yet.".to_owned())
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{HapticKind, SNAPSHOT_TIMEOUT};
    use block2::RcBlock;
    use objc2_app_kit::{
        NSBitmapImageFileType, NSBitmapImageRep, NSHapticFeedbackManager, NSHapticFeedbackPattern,
        NSHapticFeedbackPerformanceTime, NSHapticFeedbackPerformer, NSImage, NSView,
        NSWindowTabbingMode,
    };
    use objc2_foundation::{NSDictionary, NSError, NSString};
    use objc2_quartz_core::CATransaction;
    use objc2_web_kit::WKWebView;
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::sync::{Arc, Mutex};
    use tauri::{Webview, Window};
    use tokio::sync::oneshot;

    struct TransactionGuard;

    impl Drop for TransactionGuard {
        fn drop(&mut self) {
            CATransaction::commit();
        }
    }

    pub fn with_catransaction<R>(f: impl FnOnce() -> R) -> R {
        CATransaction::begin();
        CATransaction::setDisableActions(true);
        let _guard = TransactionGuard;
        f()
    }

    pub fn configure_tabbing(window: &Window, identifier: &str) {
        let Ok(handle) = window.window_handle() else {
            return;
        };
        let RawWindowHandle::AppKit(appkit) = handle.as_raw() else {
            return;
        };
        let view_ptr = appkit.ns_view.as_ptr().cast::<NSView>();
        if view_ptr.is_null() {
            return;
        }
        // SAFETY: `ns_view` comes from Tauri's live AppKit window handle and we are on the main thread.
        let ns_window = unsafe { (*view_ptr).window() };
        if let Some(ns_window) = ns_window {
            ns_window.setTabbingMode(NSWindowTabbingMode::Preferred);
            let ident = NSString::from_str(identifier);
            ns_window.setTabbingIdentifier(&ident);
        }
    }

    pub fn perform_haptic(kind: HapticKind) {
        let pattern = match kind {
            HapticKind::Selection => NSHapticFeedbackPattern::Alignment,
            HapticKind::Impact => NSHapticFeedbackPattern::Generic,
            HapticKind::Success => NSHapticFeedbackPattern::LevelChange,
        };
        let performer = NSHapticFeedbackManager::defaultPerformer();
        performer
            .performFeedbackPattern_performanceTime(pattern, NSHapticFeedbackPerformanceTime::Now);
    }

    pub async fn snapshot_png(webview: &Webview) -> Result<Vec<u8>, String> {
        let (tx, rx) = oneshot::channel::<Result<Vec<u8>, String>>();
        let sender = Arc::new(Mutex::new(Some(tx)));
        let sender_for_err = sender.clone();
        let dispatch = webview.with_webview(move |platform_webview| {
            let ptr = platform_webview.inner().cast::<WKWebView>();
            if ptr.is_null() {
                if let Some(tx) = sender.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send(Err("Preview webview is unavailable.".to_owned()));
                }
                return;
            }
            let completion_sender = sender.clone();
            let block = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
                let result = if !error.is_null() {
                    // SAFETY: WebKit invokes the completion handler with a valid NSError pointer when non-null.
                    let desc = unsafe { (&*error).localizedDescription().to_string() };
                    Err(format!("Could not capture preview screenshot: {desc}"))
                } else if image.is_null() {
                    Err("Preview screenshot returned an empty image.".to_owned())
                } else {
                    // SAFETY: WebKit invokes the completion handler on the main thread with a valid NSImage.
                    unsafe { nsimage_to_png(&*image) }
                };
                if let Some(tx) = completion_sender.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send(result);
                }
            });
            // SAFETY: `ptr` is a live `WKWebView` owned by Tauri on the main thread.
            unsafe {
                (&*ptr).takeSnapshotWithConfiguration_completionHandler(None, &block);
            }
        });
        if let Err(error) = dispatch {
            if let Some(tx) = sender_for_err.lock().ok().and_then(|mut s| s.take()) {
                let _ = tx.send(Err(format!("Could not access preview webview: {error}")));
            }
            return Err(format!("Could not access preview webview: {error}"));
        }
        match tokio::time::timeout(SNAPSHOT_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Preview screenshot was cancelled.".to_owned()),
            Err(_) => Err("Preview screenshot timed out.".to_owned()),
        }
    }

    unsafe fn nsimage_to_png(image: &NSImage) -> Result<Vec<u8>, String> {
        let Some(tiff) = image.TIFFRepresentation() else {
            return Err("Could not encode preview image.".to_owned());
        };
        let Some(bitmap) = NSBitmapImageRep::imageRepWithData(&tiff) else {
            return Err("Could not decode preview bitmap.".to_owned());
        };
        let properties = NSDictionary::new();
        // SAFETY: Empty properties dictionary is valid for PNG encoding.
        let png = unsafe {
            bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &properties)
        };
        let Some(png) = png else {
            return Err("Could not encode preview PNG.".to_owned());
        };
        Ok(png.to_vec())
    }
}

#[cfg(target_os = "windows")]
mod windows_impl {
    use super::SNAPSHOT_TIMEOUT;
    use std::{
        ffi::c_void,
        sync::{
            Arc, Mutex,
            atomic::{AtomicUsize, Ordering},
        },
    };
    use tauri::{Rect, Webview};
    use tokio::sync::oneshot;
    use webview2_com::{
        CapturePreviewCompletedHandler,
        Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    use windows::Win32::{
        Foundation::{HWND, RECT},
        System::Com::{IStream, STREAM_SEEK_SET},
        UI::{
            Shell::SHCreateMemStream,
            WindowsAndMessaging::{
                BeginDeferWindowPos, DeferWindowPos, EndDeferWindowPos, SWP_NOACTIVATE,
                SWP_NOZORDER,
            },
        },
    };

    const MAX_SNAPSHOT_BYTES: usize = 32 * 1024 * 1024;

    pub fn place_split_deferred(
        page: &Webview,
        page_rect: Rect,
        preview: &Webview,
        preview_rect: Rect,
    ) -> bool {
        let scale = page.window().scale_factor().unwrap_or(1.0);
        let page_pos = page_rect.position.to_physical::<i32>(scale);
        let page_size = page_rect.size.to_physical::<i32>(scale);
        let prev_pos = preview_rect.position.to_physical::<i32>(scale);
        let prev_size = preview_rect.size.to_physical::<i32>(scale);

        let page_hwnd_slot = Arc::new(AtomicUsize::new(0));
        let prev_hwnd_slot = Arc::new(AtomicUsize::new(0));
        let page_hwnd_out = page_hwnd_slot.clone();
        let prev_hwnd_out = prev_hwnd_slot.clone();

        let ok1 = page
            .with_webview(move |wv| {
                let controller = wv.controller();
                let mut hwnd = HWND::default();
                // SAFETY: `controller` is a live `ICoreWebView2Controller` on the UI thread.
                unsafe {
                    let _ = controller.SetBounds(RECT {
                        left: 0,
                        top: 0,
                        right: page_size.width,
                        bottom: page_size.height,
                    });
                    if controller.ParentWindow(&mut hwnd).is_ok() && !hwnd.0.is_null() {
                        page_hwnd_out.store(hwnd.0 as usize, Ordering::Release);
                    }
                }
            })
            .is_ok();
        let ok2 = preview
            .with_webview(move |wv| {
                let controller = wv.controller();
                let mut hwnd = HWND::default();
                // SAFETY: `controller` is a live `ICoreWebView2Controller` on the UI thread.
                unsafe {
                    let _ = controller.SetBounds(RECT {
                        left: 0,
                        top: 0,
                        right: prev_size.width,
                        bottom: prev_size.height,
                    });
                    if controller.ParentWindow(&mut hwnd).is_ok() && !hwnd.0.is_null() {
                        prev_hwnd_out.store(hwnd.0 as usize, Ordering::Release);
                    }
                }
            })
            .is_ok();

        if !(ok1 && ok2) {
            return false;
        }
        let page_raw = page_hwnd_slot.load(Ordering::Acquire);
        let prev_raw = prev_hwnd_slot.load(Ordering::Acquire);
        if page_raw == 0 || prev_raw == 0 {
            return false;
        }
        let page_hwnd = HWND(page_raw as *mut c_void);
        let prev_hwnd = HWND(prev_raw as *mut c_void);

        // SAFETY: Both child HWNDs belong to live WebView2 instances on the UI thread.
        unsafe {
            let Ok(hdwp) = BeginDeferWindowPos(2) else {
                return false;
            };
            let Ok(hdwp) = DeferWindowPos(
                hdwp,
                page_hwnd,
                None,
                page_pos.x,
                page_pos.y,
                page_size.width,
                page_size.height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            ) else {
                return false;
            };
            let Ok(hdwp) = DeferWindowPos(
                hdwp,
                prev_hwnd,
                None,
                prev_pos.x,
                prev_pos.y,
                prev_size.width,
                prev_size.height,
                SWP_NOACTIVATE | SWP_NOZORDER,
            ) else {
                return false;
            };
            EndDeferWindowPos(hdwp).is_ok()
        }
    }

    pub async fn snapshot_png(webview: &Webview) -> Result<Vec<u8>, String> {
        let (tx, rx) = oneshot::channel::<Result<Vec<u8>, String>>();
        let sender = Arc::new(Mutex::new(Some(tx)));
        let sender_err = sender.clone();

        let dispatch = webview.with_webview(move |wv| {
            // SAFETY: `controller` is a live WebView2 controller on the UI thread.
            let core = match unsafe { wv.controller().CoreWebView2() } {
                Ok(core) => core,
                Err(error) => {
                    if let Some(tx) = sender.lock().ok().and_then(|mut s| s.take()) {
                        let _ = tx.send(Err(format!("Could not access WebView2: {error}")));
                    }
                    return;
                }
            };
            // SAFETY: `SHCreateMemStream(None)` creates a fresh empty COM memory stream.
            let Some(stream) = (unsafe { SHCreateMemStream(None) }) else {
                if let Some(tx) = sender.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send(Err("Could not allocate screenshot stream.".to_owned()));
                }
                return;
            };
            let stream_for_cb = stream.clone();
            let cb_sender = sender.clone();
            let handler = CapturePreviewCompletedHandler::create(Box::new(move |status| {
                let result = match status {
                    Ok(()) => read_stream_bytes(&stream_for_cb),
                    Err(error) => Err(format!("Could not capture preview screenshot: {error}")),
                };
                if let Some(tx) = cb_sender.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send(result);
                }
                Ok(())
            }));
            // SAFETY: `core`, `stream`, and `handler` are valid COM objects on the UI thread.
            if let Err(error) = unsafe {
                core.CapturePreview(
                    COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                    &stream,
                    &handler,
                )
            } {
                if let Some(tx) = sender.lock().ok().and_then(|mut s| s.take()) {
                    let _ = tx.send(Err(format!("Could not start preview screenshot: {error}")));
                }
            }
        });

        if let Err(error) = dispatch {
            if let Some(tx) = sender_err.lock().ok().and_then(|mut s| s.take()) {
                let _ = tx.send(Err(format!("Could not access preview webview: {error}")));
            }
            return Err(format!("Could not access preview webview: {error}"));
        }

        match tokio::time::timeout(SNAPSHOT_TIMEOUT, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err("Preview screenshot was cancelled.".to_owned()),
            Err(_) => Err("Preview screenshot timed out.".to_owned()),
        }
    }

    fn read_stream_bytes(stream: &IStream) -> Result<Vec<u8>, String> {
        // SAFETY: Seeking and reading from the memory stream created by `SHCreateMemStream`.
        unsafe {
            stream
                .Seek(0, STREAM_SEEK_SET, None)
                .map_err(|error| format!("Could not rewind screenshot stream: {error}"))?;
            let mut out = Vec::new();
            let mut chunk = [0u8; 8192];
            loop {
                let mut read = 0u32;
                let hr = stream.Read(
                    chunk.as_mut_ptr().cast::<c_void>(),
                    chunk.len() as u32,
                    Some(&mut read),
                );
                if hr.is_err() {
                    return Err(format!("Could not read screenshot stream: {hr:?}"));
                }
                if read == 0 {
                    break;
                }
                if out.len() + read as usize > MAX_SNAPSHOT_BYTES {
                    return Err("Preview screenshot exceeded maximum size.".to_owned());
                }
                out.extend_from_slice(&chunk[..read as usize]);
            }
            Ok(out)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn haptic_kind_parses_known_values_case_insensitively() {
        assert_eq!(HapticKind::parse("selection"), Some(HapticKind::Selection));
        assert_eq!(HapticKind::parse("IMPACT"), Some(HapticKind::Impact));
        assert_eq!(HapticKind::parse(" Success "), Some(HapticKind::Success));
        assert_eq!(HapticKind::parse("heavy"), None);
        assert_eq!(HapticKind::parse(""), None);
    }
}
