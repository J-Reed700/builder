//! Read clipboard text and macOS clipboard images directly, plus validate
//! pasted/dropped image file paths for immediate chip rendering in the composer.
use builder_core::domain::image::{check_size, dimensions, has_image_extension, read_image};
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
};
#[cfg(any(target_os = "macos", all(test, unix)))]
use std::{process::Stdio, time::Duration};
#[cfg(any(target_os = "macos", all(test, unix)))]
use tokio::{io::AsyncReadExt, process::Command};

/// Filename prefix for temporary PNGs materialized from the macOS clipboard so
/// the image attachment pipeline can give them a clean name and clean them up.
pub const CLIPBOARD_IMAGE_PREFIX: &str = "builder-clipboard-";

/// A validated image discovered from pasted/dropped paths, `@file` completion,
/// or the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetectedImage {
    /// Token inserted into the prompt so `interactive::images::extract` attaches it.
    pub raw_token: String,
    /// Resolved filesystem path of the image (for cleanup of clipboard temps).
    pub path: PathBuf,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// Whether a backslash in an unquoted path escapes the next character, matching
/// how macOS and Linux terminals write dragged paths containing spaces.
const BACKSLASH_ESCAPES: bool = cfg!(not(windows));

pub fn read(limit: usize) -> io::Result<String> {
    #[cfg(target_os = "macos")]
    {
        let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let task = runtime.spawn(async move {
            let result = read_command(
                Command::new("/usr/bin/pbpaste"),
                limit,
                Duration::from_secs(2),
            )
            .await;
            let _ = send.send(result);
        });
        // This synchronous composer runs on the multi-thread runtime's main
        // thread. The subprocess runs on a worker; queued terminal input stays
        // in order until the clipboard insertion finishes.
        let result = receive
            .recv_timeout(Duration::from_secs(3))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Clipboard read timed out"));
        task.abort();
        result?
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = limit;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Direct clipboard paste is macOS-only; use your terminal's paste shortcut",
        ))
    }
}

/// Attempt to read an image from the macOS clipboard (PNG, TIFF, or NSImage)
/// into a validated temporary PNG file. Returns `Ok(None)` when the clipboard
/// holds no image or on non-macOS platforms.
pub fn read_image_clipboard() -> io::Result<Option<DetectedImage>> {
    #[cfg(target_os = "macos")]
    {
        let runtime = tokio::runtime::Handle::try_current().map_err(io::Error::other)?;
        let (send, receive) = std::sync::mpsc::sync_channel(1);
        let task = runtime.spawn(async move {
            let result = read_macos_clipboard_image(Duration::from_secs(3)).await;
            let _ = send.send(result);
        });
        let result = receive
            .recv_timeout(Duration::from_secs(4))
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Clipboard image read timed out"));
        task.abort();
        result?
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(None)
    }
}

#[cfg(target_os = "macos")]
async fn read_macos_clipboard_image(timeout: Duration) -> io::Result<Option<DetectedImage>> {
    let dest = std::env::temp_dir().join(format!(
        "{CLIPBOARD_IMAGE_PREFIX}{}.png",
        uuid::Uuid::new_v4()
    ));
    // Pre-create with 0600 permissions before osascript writes into it.
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&dest)?;
    }

    // JXA script using AppKit's NSPasteboard to extract PNG directly or convert
    // TIFF/NSImage screenshots into PNG bytes at argv[0]. Uses non-atomic write
    // so it writes directly into the pre-created 0600 file without replacing it
    // with a default-umask sibling.
    const JXA_SCRIPT: &str = r#"
ObjC.import('AppKit');
ObjC.import('Foundation');
function run(argv) {
  var dest = argv[0];
  var pb = $.NSPasteboard.generalPasteboard;
  var png = pb.dataForType('public.png');
  if (png && png.length > 0) {
    if (!png.writeToFileAtomically(dest, false)) {
      return 'none';
    }
    return 'ok';
  }
  var img = $.NSImage.alloc.initWithPasteboard(pb);
  if (!img || img.isNil()) {
    return 'none';
  }
  var tiff = img.TIFFRepresentation;
  if (!tiff || tiff.isNil()) {
    return 'none';
  }
  var rep = $.NSBitmapImageRep.imageRepWithData(tiff);
  if (!rep || rep.isNil()) {
    return 'none';
  }
  var data = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $());
  if (!data || data.isNil()) {
    return 'none';
  }
  if (!data.writeToFileAtomically(dest, false)) {
    return 'none';
  }
  return 'ok';
}
"#;

    let mut command = Command::new("/usr/bin/osascript");
    command
        .arg("-l")
        .arg("JavaScript")
        .arg("-e")
        .arg(JXA_SCRIPT)
        .arg(&dest);

    let output = read_command(command, 64, timeout).await;
    let ok = matches!(output, Ok(stdout) if stdout.trim() == "ok");
    if !ok {
        let _ = std::fs::remove_file(&dest);
        return Ok(None);
    }
    // Enforce 0600 explicitly after writing.
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600));
    }

    match validate_image_file(&dest) {
        Some((width, height)) => {
            let raw_token = quote_if_needed(&dest.to_string_lossy());
            Ok(Some(DetectedImage {
                raw_token,
                path: dest,
                width,
                height,
            }))
        }
        None => {
            let _ = std::fs::remove_file(&dest);
            Ok(None)
        }
    }
}

/// Validate a workspace-relative path chosen from `@file` autocomplete as an
/// image attachment. Returns `Some` only when the path has an image extension
/// and valid image bytes so it can be inserted as a live `Atom::Image` chip
/// carrying a plain (non-`@`) path token that `interactive::images::extract`
/// attaches cleanly.
pub fn validate_workspace_image(cwd: &Path, rel_path: &str) -> Option<DetectedImage> {
    let path = cwd.join(rel_path);
    if !has_image_extension(&path) {
        return None;
    }
    let (width, height) = validate_image_file(&path)?;
    Some(DetectedImage {
        raw_token: quote_if_needed(rel_path),
        path,
        width,
        height,
    })
}

/// If `text` consists exclusively of one or more valid image file paths (such
/// as drag-and-drop from Finder or pasting an image path), validate each file
/// and return them so the composer renders live `[image N · W×H]` chips.
pub fn detect_pasted_images(
    text: &str,
    cwd: &Path,
    home: Option<&Path>,
) -> Option<Vec<DetectedImage>> {
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > 8 * 1024 {
        return None;
    }
    let tokens = split_path_tokens(trimmed);
    if tokens.is_empty() {
        return None;
    }
    let mut detected = Vec::with_capacity(tokens.len());
    for (raw_token, candidate) in tokens {
        let path = resolve_candidate_path(&candidate, cwd, home)?;
        if !has_image_extension(&path) {
            return None;
        }
        let (width, height) = validate_image_file(&path)?;
        detected.push(DetectedImage {
            raw_token,
            path,
            width,
            height,
        });
    }
    Some(detected)
}

fn validate_image_file(path: &Path) -> Option<(Option<u32>, Option<u32>)> {
    let meta = std::fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    check_size(&name, meta.len()).ok()?;
    let file = File::open(path).ok()?;
    let data = read_image(&name, &[], file).ok()?;
    let dims = dimensions(&data);
    Some((dims.map(|d| d.0), dims.map(|d| d.1)))
}

fn split_path_tokens(text: &str) -> Vec<(String, String)> {
    let mut tokens = Vec::new();
    let mut at = 0;
    while at < text.len() {
        let Some(c) = text[at..].chars().next() else {
            break;
        };
        if c.is_whitespace() {
            at += c.len_utf8();
            continue;
        }
        if let Some(quote @ ('"' | '\'')) = text[at..].chars().next()
            && let Some(close) = text[at + 1..].find(quote)
        {
            let end = at + close + 2;
            let raw = text[at..end].to_owned();
            let inner = text[at + 1..at + 1 + close].to_owned();
            tokens.push((raw, inner));
            at = end;
            continue;
        }
        let end = plain_token_end(text, at);
        let raw = text[at..end].to_owned();
        let unescaped = unescape_token(&raw);
        tokens.push((raw, unescaped));
        at = end;
    }
    tokens
}

fn plain_token_end(text: &str, at: usize) -> usize {
    let mut chars = text[at..].char_indices();
    while let Some((i, c)) = chars.next() {
        if BACKSLASH_ESCAPES && c == '\\' {
            chars.next();
        } else if c.is_whitespace() {
            return at + i;
        }
    }
    text.len()
}

fn unescape_token(token: &str) -> String {
    if !BACKSLASH_ESCAPES {
        return token.to_owned();
    }
    let mut out = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let Some(hex) = text.get(i + 1..i + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn resolve_candidate_path(candidate: &str, cwd: &Path, home: Option<&Path>) -> Option<PathBuf> {
    if let Some(url) = candidate.strip_prefix("file://") {
        Some(PathBuf::from(percent_decode(
            url.strip_prefix("localhost").unwrap_or(url),
        )))
    } else if candidate == "~" || candidate.starts_with("~/") {
        let home = home?;
        Some(home.join(candidate[1..].trim_start_matches('/')))
    } else {
        Some(cwd.join(candidate))
    }
}

fn quote_if_needed(path: &str) -> String {
    if path.chars().any(char::is_whitespace) {
        format!("\"{path}\"")
    } else {
        path.to_owned()
    }
}

#[cfg(any(target_os = "macos", all(test, unix)))]
async fn read_command(mut command: Command, limit: usize, timeout: Duration) -> io::Result<String> {
    tokio::time::timeout(timeout, async {
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .expect("piped stdout")
            .take(limit as u64 + 1)
            .read_to_end(&mut bytes)
            .await?;
        if bytes.len() > limit {
            return Err(io::Error::other(
                "Clipboard exceeds the remaining 4 MiB draft limit",
            ));
        }
        if !child.wait().await?.success() {
            return Err(io::Error::other("Could not read clipboard text"));
        }
        String::from_utf8(bytes).map_err(|_| io::Error::other("Clipboard text is not valid UTF-8"))
    })
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "Clipboard read timed out"))?
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn test_png(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(width.to_be_bytes());
        data.extend(height.to_be_bytes());
        data.extend([8, 6, 0, 0, 0]);
        data
    }

    #[tokio::test]
    async fn preserves_text_and_rejects_oversized_clipboard_in_full() {
        let text = "  /exit\r\n🦀\n".repeat(65536);
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(file.path(), &text).unwrap();
        let command = || {
            let mut command = Command::new("/bin/cat");
            command.arg(file.path());
            command
        };
        assert_eq!(
            read_command(command(), text.len(), Duration::from_secs(1))
                .await
                .unwrap(),
            text
        );
        assert!(
            read_command(command(), 4, Duration::from_secs(1))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn clipboard_failure_and_hang_are_bounded() {
        assert!(
            read_command(Command::new("/usr/bin/false"), 100, Duration::from_secs(1))
                .await
                .is_err()
        );
        let mut command = Command::new("/bin/sleep");
        command.arg("10");
        let error = read_command(command, 100, Duration::from_millis(30))
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn detects_dropped_and_pasted_image_paths_with_dimensions() {
        let dir = tempfile::tempdir().unwrap();
        let shot = dir.path().join("My Shot.png");
        std::fs::write(&shot, test_png(1024, 768)).unwrap();
        let fake = dir.path().join("fake.png");
        std::fs::write(&fake, "not an image").unwrap();

        let escaped = format!("{}/My\\ Shot.png ", dir.path().display());
        let found = detect_pasted_images(&escaped, dir.path(), None).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].width, Some(1024));
        assert_eq!(found[0].height, Some(768));

        let url = format!("file://{}/My%20Shot.png", dir.path().display());
        assert_eq!(
            detect_pasted_images(&url, dir.path(), None).unwrap().len(),
            1
        );

        // Non-image or mixed prose stays plain text paste.
        assert!(detect_pasted_images(&fake.display().to_string(), dir.path(), None).is_none());
        assert!(detect_pasted_images("look at My\\ Shot.png", dir.path(), None).is_none());
    }
}
