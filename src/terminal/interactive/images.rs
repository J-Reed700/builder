//! Pictures named in a message the user typed or dropped into the terminal.
//!
//! Dragging a file into a terminal pastes its path: backslash-escaped spaces,
//! quotes, or a `file://` URL. In the interactive composer, and only there,
//! a token that has an image extension and names an existing file whose bytes
//! are an image is attached. The text keeps the path and gains a note,
//! `/tmp/logo.png [image attached]`, so the model still knows where the file
//! lives. Anything else stays plain text and never blocks the message: a
//! path in prose that is missing, not an image, unreadable, or a picture that
//! cannot be shrunk to what the models accept is just words. Only
//! `/image PATH` and `--image PATH` check strictly and report why.
//!
//! The user chose the path, so it may lie outside the workspace; the model's
//! own file tools stay workspace-bound. Relative paths resolve against the
//! session's workspace, not the process's directory.
use anyhow::{Result, ensure};
use builder::terminal::ui::{
    image_render::{ImageCapabilities, ImagePreview},
    safe,
};
use builder_core::domain::image::{
    ImageRef, check_size, check_total, has_image_extension, read_image,
};
use std::{
    fs::File,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
};

/// Render an attached [`ImageRef`] using Kitty APC `_G`, Unicode half-blocks,
/// or plain badge fallback depending on terminal capabilities and `plain`.
pub(crate) fn render_attachment_preview(image: &ImageRef, plain: bool) -> String {
    let caps = ImageCapabilities::detect(io::stderr().is_terminal(), plain);
    render_attachment_preview_with_caps(image, caps)
}

pub(crate) fn render_attachment_preview_with_caps(
    image: &ImageRef,
    caps: ImageCapabilities,
) -> String {
    if let Some(bytes) = image.data.as_deref()
        && let Ok(preview) = ImagePreview::from_bytes(&image.name, bytes, caps)
    {
        return preview.render_inline_preview(32, 6);
    }
    match (image.width, image.height) {
        (Some(w), Some(h)) => format!("  [Image: {} {w}x{h}]", safe(&image.name)),
        _ => format!("  [Image: {}]", safe(&image.name)),
    }
}

/// What the model is told follows a path that was attached.
const ATTACHED: &str = " [image attached]";

/// A message with its pictures.
#[derive(Debug)]
pub struct Prepared {
    pub text: String,
    pub images: Vec<ImageRef>,
}

impl Prepared {
    /// Text with nothing attached: what a script or a pipe sent.
    pub fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            images: Vec::new(),
        }
    }
}

/// Where relative paths and `~` resolve from.
pub struct Origin<'a> {
    /// The session's workspace root.
    pub cwd: &'a Path,
    pub home: Option<&'a Path>,
}

/// Attach the images the user typed or dropped into the composer. Never an
/// error: a path that cannot be attached stays text.
pub fn extract(text: &str, origin: &Origin<'_>) -> Prepared {
    let mut images = Vec::new();
    let text = scan(text, origin, &mut images);
    Prepared { text, images }
}

/// `/image PATH [text]`: the first token must be an image, and why not is
/// said. The rest of the text is read as in the composer.
pub fn extract_explicit(args: &str, origin: &Origin<'_>) -> Result<Prepared> {
    let args = args.trim_start();
    ensure!(!args.is_empty(), "Usage: /image PATH [message]");
    let (end, token) = token_at(args, 0);
    let first = load(&candidate_path(&token, origin)?)?;
    let mut text = format!("{}{ATTACHED}", &args[..end]);
    let mut images = vec![first];
    text.push_str(&scan(&args[end..], origin, &mut images));
    check_images(&images)?;
    Ok(Prepared { text, images })
}

/// `--image PATH`, repeatable: each must be an image, and why not is said.
/// Each is named on its own line after `text`.
pub fn attach_paths(text: &str, paths: &[String], origin: &Origin<'_>) -> Result<Prepared> {
    let mut out = text.to_owned();
    let mut images = Vec::new();
    for path in paths {
        images.push(load(&candidate_path(path, origin)?)?);
        out.push_str(&format!("\n{path}{ATTACHED}"));
    }
    check_images(&images)?;
    Ok(Prepared { text: out, images })
}

/// The message caps, counting the bytes that will be stored: the shrunk
/// pictures, not the files they came from.
fn check_images(images: &[ImageRef]) -> Result<()> {
    check_total(images.iter().map(|i| i.bytes)).map_err(anyhow::Error::msg)
}

/// Walk `text` for tokens that name an image; each one found is added to
/// `images` and followed by a note. Everything else is copied as it is. A
/// picture that cannot be attached, or would take the message over its caps,
/// stays plain text.
fn scan(text: &str, origin: &Origin<'_>, images: &mut Vec<ImageRef>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < text.len() {
        let c = text[at..].chars().next().expect("in bounds");
        if c.is_whitespace() {
            out.push(c);
            at += c.len_utf8();
            continue;
        }
        match image_at(text, at, origin) {
            Some((path_end, end, picture))
                if check_total(images.iter().map(|i| i.bytes).chain([picture.bytes])).is_ok() =>
            {
                out.push_str(&text[at..path_end]);
                out.push_str(ATTACHED);
                out.push_str(&text[path_end..end]);
                images.push(picture);
                at = end;
            }
            _ => {
                let end = plain_end(text, at);
                out.push_str(&text[at..end]);
                at = end;
            }
        }
    }
    out
}

/// Whether a backslash in an unquoted path escapes the next character, as
/// macOS and Linux terminals write a dragged path with spaces in it. On
/// Windows it separates the path's parts and is kept as typed.
const BACKSLASH_ESCAPES: bool = cfg!(not(windows));

/// Punctuation that may follow a path in prose: "see /tmp/a.png?".
const TRAILING: [char; 9] = ['.', ',', ';', ':', '!', '?', ')', '"', '\''];

/// The token at `at` that is an image: where the path as typed ends, where the
/// token ends (the punctuation that trailed the path lies between), and the
/// image. Both ends are offsets into `text`, so what was typed is kept as it
/// was.
fn image_at(text: &str, at: usize, origin: &Origin<'_>) -> Option<(usize, usize, ImageRef)> {
    let (end, path, quoted) = token_span(text, at);
    let raw = &text[path.clone()];
    let lenient = |raw: &str| {
        let candidate = if quoted {
            raw.to_owned()
        } else {
            unescape(raw)
        };
        let path = candidate_path(&candidate, origin).ok()?;
        has_image_extension(&path)
            .then(|| load(&path).ok())
            .flatten()
    };
    if let Some(found) = lenient(raw) {
        return Some((end, end, found));
    }
    let kept = trim_trailing(raw);
    if kept < raw.len()
        && let Some(found) = lenient(&raw[..kept])
    {
        return Some((path.start + kept, end, found));
    }
    None
}

/// How much of `raw` is the path, with trailing punctuation cut off. A
/// character escaped with a backslash belongs to the path, where a backslash
/// escapes.
fn trim_trailing(raw: &str) -> usize {
    let mut end = raw.len();
    while let Some(c) = raw[..end].chars().next_back()
        && TRAILING.contains(&c)
    {
        let before = end - c.len_utf8();
        let slashes = raw[..before]
            .bytes()
            .rev()
            .take_while(|b| *b == b'\\')
            .count();
        if BACKSLASH_ESCAPES && slashes % 2 == 1 {
            break;
        }
        end = before;
    }
    end
}

/// The token at `at` and where it ends: quoted, or up to the next whitespace
/// that is not escaped with a backslash (see [`BACKSLASH_ESCAPES`]).
fn token_at(text: &str, at: usize) -> (usize, String) {
    let (end, path, quoted) = token_span(text, at);
    let raw = &text[path];
    (
        end,
        if quoted {
            raw.to_owned()
        } else {
            unescape(raw)
        },
    )
}

/// Where the token at `at` ends, which part of it is the path as typed (inside
/// the quotes, when it is quoted), and whether it is quoted.
fn token_span(text: &str, at: usize) -> (usize, std::ops::Range<usize>, bool) {
    if let Some(quote @ ('"' | '\'')) = text[at..].chars().next()
        && let Some(close) = text[at + 1..].find(quote)
    {
        return (at + close + 2, at + 1..at + 1 + close, true);
    }
    let end = plain_end(text, at);
    (end, at..end, false)
}

/// The end of the unquoted token at `at`.
fn plain_end(text: &str, at: usize) -> usize {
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

fn unescape(token: &str) -> String {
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

/// Where `candidate` points: `file://` URLs and `~` as written, an absolute
/// path as it is, and anything else (`./x`, `../x`, `x`) from the workspace.
fn candidate_path(candidate: &str, origin: &Origin<'_>) -> Result<PathBuf> {
    Ok(if let Some(url) = candidate.strip_prefix("file://") {
        PathBuf::from(percent_decode(url.strip_prefix("localhost").unwrap_or(url)))
    } else if candidate == "~" || candidate.starts_with("~/") {
        let home = origin.home;
        let home = home.ok_or_else(|| anyhow::anyhow!("Cannot resolve ~: no home directory"))?;
        home.join(candidate[1..].trim_start_matches('/'))
    } else {
        // An absolute path replaces the workspace in a join.
        origin.cwd.join(candidate)
    })
}

/// Read the image at `path` once and attach it, shrunk if the models would
/// shrink it, within the caps; the error says why not.
fn load(path: &Path) -> Result<ImageRef> {
    let shown = path.display();
    let meta = std::fs::metadata(path).map_err(|e| anyhow::anyhow!("Cannot read {shown}: {e}"))?;
    ensure!(meta.is_file(), "{shown} is not a regular file");
    let is_clipboard_temp = is_clipboard_temp_image(path);
    let name = if is_clipboard_temp {
        "clipboard-image.png".to_owned()
    } else {
        path.file_name()
            .map_or_else(|| shown.to_string(), |n| n.to_string_lossy().into_owned())
    };
    check_size(&name, meta.len()).map_err(anyhow::Error::msg)?;
    let file = File::open(path).map_err(|e| anyhow::anyhow!("Cannot read {shown}: {e}"))?;
    let data = read_image(&name, &[], file).map_err(anyhow::Error::msg)?;
    let attached = ImageRef::attach(&name, &data).map_err(anyhow::Error::msg)?;
    if is_clipboard_temp {
        let _ = std::fs::remove_file(path);
    }
    Ok(attached)
}

fn is_clipboard_temp_image(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if !file_name.starts_with(builder::terminal::input::clipboard::CLIPBOARD_IMAGE_PREFIX)
        || !file_name.ends_with(".png")
    {
        return false;
    }
    let temp = dunce::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    let candidate = dunce::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    candidate.starts_with(temp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_core::domain::image::ImageRepository;
    use builder_core::domain::session::JournalRepository;
    use builder_core::domain::session::SessionRepository;
    use builder_store::Store;

    fn png() -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(2u32.to_be_bytes());
        data.extend(2u32.to_be_bytes());
        data.extend([8, 6, 0, 0, 0]);
        data
    }

    struct Fixture {
        _home: tempfile::TempDir,
        store: Store,
        outside: tempfile::TempDir,
        workspace: tempfile::TempDir,
        user: tempfile::TempDir,
    }

    fn fixture() -> Fixture {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path()).unwrap();
        let outside = tempfile::tempdir().unwrap();
        let workspace = tempfile::tempdir().unwrap();
        let user = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("My Shot.png"), png()).unwrap();
        std::fs::write(user.path().join("pic.PNG"), png()).unwrap();
        Fixture {
            _home: home,
            store,
            outside,
            workspace,
            user,
        }
    }

    fn run(f: &mut Fixture, text: &str) -> Prepared {
        let origin = Origin {
            cwd: f.workspace.path(),
            home: Some(f.user.path()),
        };
        extract(text, &origin)
    }

    fn dropped(f: &Fixture) -> String {
        format!("{}/My\\ Shot.png", f.outside.path().display())
    }

    #[cfg(not(windows))]
    #[test]
    fn a_dragged_path_with_escaped_spaces_outside_the_workspace_is_attached_and_keeps_its_path() {
        let mut f = fixture();
        let path = dropped(&f);
        let sent = run(&mut f, &format!("what is {path} doing?"));
        // The model still sees where the file lives.
        assert_eq!(sent.text, format!("what is {path} [image attached] doing?"));
        assert_eq!(sent.images.len(), 1);
        assert_eq!(sent.images[0].name, "My Shot.png");
    }

    #[test]
    fn quotes_file_urls_and_tilde_work() {
        let mut f = fixture();
        let quoted = format!("look '{}/My Shot.png'", f.outside.path().display());
        let quoted_run = run(&mut f, &quoted);
        assert_eq!(quoted_run.text, format!("{quoted} [image attached]"));
        let url = format!("file://{}/My%20Shot.png", f.outside.path().display());
        let url_run = run(&mut f, &url);
        assert_eq!(url_run.text, format!("{url} [image attached]"));
        let tilde = run(&mut f, "see ~/pic.PNG, please");
        assert_eq!(tilde.text, "see ~/pic.PNG [image attached], please");
        // The same picture under two names is one blob, stored with the
        // message that carries the pictures.
        assert_eq!(f.store.image_count().unwrap(), 0);
        let images = [quoted_run.images, url_run.images, tilde.images].concat();
        let id = f
            .store
            .create("img", "local", f.workspace.path(), "system")
            .unwrap();
        f.store
            .append(
                &id,
                &builder_core::domain::protocol::Message::text(
                    builder_core::domain::protocol::Role::User,
                    "look",
                )
                .with_images(images),
            )
            .unwrap();
        assert_eq!(f.store.image_count().unwrap(), 1);
    }

    #[test]
    fn what_trails_a_path_is_kept_as_typed_after_the_note() {
        let mut f = fixture();
        let plain = format!("{}/pic.png", f.outside.path().display());
        std::fs::write(&plain, png()).unwrap();
        let spaced = dropped(&f);
        let quoted = format!("{}/My Shot.png", f.outside.path().display());
        let mut cases = vec![
            (
                format!("\"{plain}.\""),
                format!("\"{plain} [image attached].\""),
            ),
            (
                format!("\"{plain}\"."),
                format!("\"{plain}\" [image attached]."),
            ),
            (
                format!("(see {plain}?)"),
                format!("(see {plain} [image attached]?)"),
            ),
            (
                format!("'{quoted}'."),
                format!("'{quoted}' [image attached]."),
            ),
            (
                format!("\"{quoted}.\""),
                format!("\"{quoted} [image attached].\""),
            ),
        ];
        // A backslash escapes only where terminals write one (see BACKSLASH_ESCAPES).
        if BACKSLASH_ESCAPES {
            cases.extend([
                (format!("{spaced}."), format!("{spaced} [image attached].")),
                (
                    format!("{spaced}?!"),
                    format!("{spaced} [image attached]?!"),
                ),
            ]);
        }
        for (text, expected) in cases {
            let sent = run(&mut f, &text);
            assert_eq!(sent.images.len(), 1, "{text}");
            assert_eq!(sent.text, expected, "{text}");
        }
        if !BACKSLASH_ESCAPES {
            return;
        }
        // A name that really ends in punctuation, escaped, is the path itself.
        let odd = f.outside.path().join("odd!.png");
        std::fs::write(&odd, png()).unwrap();
        let text = format!("{}/odd\\!.png.", f.outside.path().display());
        let sent = run(&mut f, &text);
        assert_eq!(sent.images.len(), 1);
        assert_eq!(
            sent.text,
            format!(
                "{}/odd\\!.png [image attached].",
                f.outside.path().display()
            )
        );
    }

    #[test]
    fn relative_paths_resolve_against_the_workspace_not_the_process() {
        let mut f = fixture();
        std::fs::create_dir(f.workspace.path().join("assets")).unwrap();
        std::fs::write(f.workspace.path().join("assets/logo.png"), png()).unwrap();
        std::fs::write(f.workspace.path().join("top.png"), png()).unwrap();
        for (text, shows) in [
            ("Resize ./assets/logo.png now", "./assets/logo.png"),
            ("Resize assets/logo.png now", "assets/logo.png"),
            ("see assets/../top.png", "assets/../top.png"),
        ] {
            let sent = run(&mut f, text);
            assert_eq!(sent.images.len(), 1, "{text}");
            assert!(
                sent.text.contains(&format!("{shows} [image attached]")),
                "{}",
                sent.text
            );
        }
        // `..` is the workspace's parent, whatever directory this process is in.
        std::fs::create_dir(f.workspace.path().join("sub")).unwrap();
        let origin = Origin {
            cwd: &f.workspace.path().join("sub"),
            home: None,
        };
        let sent = extract("fix ../top.png", &origin);
        assert_eq!(sent.text, "fix ../top.png [image attached]");
    }

    #[test]
    fn only_an_existing_image_file_with_an_image_name_is_attached() {
        let mut f = fixture();
        let text = "don't read /etc/hosts or foo.png (not here) -- it's fine";
        let sent = run(&mut f, text);
        assert_eq!(sent.text, text);
        assert!(sent.images.is_empty());
    }

    #[test]
    fn a_path_that_cannot_be_attached_is_plain_text_and_never_blocks_the_message() {
        let mut f = fixture();
        let fake = f.outside.path().join("fake.png");
        std::fs::write(&fake, "just text").unwrap();
        let missing = f.outside.path().join("gone.png");
        let big = f.outside.path().join("big.png");
        let mut data = png();
        data.resize(builder_core::domain::image::MAX_IMAGE_BYTES as usize + 1, 0);
        std::fs::write(&big, data).unwrap();
        let dir = f.outside.path().join("dir.png");
        std::fs::create_dir(&dir).unwrap();
        // Named like an image or not, an image by its bytes or not: only
        // an image extension on an image file attaches.
        std::fs::write(f.outside.path().join("Screenshot"), png()).unwrap();
        let shot = f.outside.path().join("Screenshot");
        for path in [&fake, &missing, &big, &dir, &shot] {
            let text = format!("save it to {} please ~/nope.png", path.display());
            let sent = run(&mut f, &text);
            assert_eq!(sent.text, text);
            assert!(sent.images.is_empty());
        }
    }

    /// A PNG whose header says 4000x4000 but whose pixels are cut off.
    fn truncated_png() -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        data.extend(4000u32.to_be_bytes());
        data.extend(4000u32.to_be_bytes());
        data.extend([8, 6, 0, 0, 0]);
        data
    }

    #[test]
    fn a_picture_that_cannot_be_shrunk_is_text_in_prose_and_an_error_when_explicit() {
        let mut f = fixture();
        let broken = f.outside.path().join("broken.png");
        std::fs::write(&broken, truncated_png()).unwrap();
        let text = format!("what is wrong with {}?", broken.display());
        let sent = run(&mut f, &text);
        assert_eq!(sent.text, text);
        assert!(sent.images.is_empty());
        let origin = Origin {
            cwd: f.workspace.path(),
            home: None,
        };
        let path = broken.display().to_string();
        let error = extract_explicit(&path, &origin).unwrap_err().to_string();
        assert!(error.contains("could not be read"), "{error}");
        assert!(attach_paths("x", &[path], &origin).is_err());
    }

    #[test]
    fn the_message_cap_counts_the_bytes_that_are_stored() {
        let mut f = fixture();
        let big = f.outside.path().join("big.png");
        let picture = image::RgbImage::from_fn(3000, 2000, |x, y| {
            image::Rgb([(x / 40 % 256) as u8, (y / 30 % 256) as u8, 90])
        });
        picture.save(&big).unwrap();
        let sent = run(&mut f, &big.display().to_string());
        assert_eq!(sent.images.len(), 1);
        assert_eq!(
            sent.images[0].bytes,
            sent.images[0].data.as_ref().unwrap().len() as u64
        );
        assert!(sent.images[0].bytes < std::fs::metadata(&big).unwrap().len());
    }

    #[test]
    fn pictures_beyond_the_message_cap_stay_plain_text() {
        let mut f = fixture();
        let mut big = png();
        big.resize(builder_core::domain::image::MAX_IMAGE_BYTES as usize - 1, 7);
        let mut text = String::new();
        for n in 0..5 {
            let mut data = big.clone();
            data.push(n);
            let path = f.outside.path().join(format!("b{n}.png"));
            std::fs::write(&path, data).unwrap();
            text.push_str(&format!("{} ", path.display()));
        }
        // Four of exactly 5 MiB fit in 20 MiB; the fifth is just a path.
        let sent = run(&mut f, &text);
        assert_eq!(sent.images.len(), 4);
        assert_eq!(
            sent.text.matches("[image attached]").count(),
            sent.images.len()
        );
    }

    #[test]
    fn the_explicit_forms_say_why_a_path_is_not_an_image() {
        let f = fixture();
        let origin = Origin {
            cwd: f.workspace.path(),
            home: Some(f.user.path()),
        };
        let sent = extract_explicit("~/pic.PNG what is this", &origin).unwrap();
        assert_eq!(sent.text, "~/pic.PNG [image attached] what is this");
        // Judged by content, so a dropped file without an extension is fine.
        std::fs::write(f.outside.path().join("Screenshot"), png()).unwrap();
        let path = format!("{}/Screenshot", f.outside.path().display());
        assert_eq!(extract_explicit(&path, &origin).unwrap().images.len(), 1);
        let fake = f.outside.path().join("fake.png");
        std::fs::write(&fake, "just text").unwrap();
        let error = |args: &str| extract_explicit(args, &origin).unwrap_err().to_string();
        assert!(error(&fake.display().to_string()).contains("not a PNG, JPEG, GIF or WebP"));
        assert!(error("nowhere.png").contains("Cannot read"));
        assert!(error("").contains("Usage"));
        // `--image PATH` is the same check, repeatable.
        let both = attach_paths("review", &["~/pic.PNG".into(), path.clone()], &origin).unwrap();
        assert_eq!(both.images.len(), 2);
        assert_eq!(
            both.text,
            format!("review\n~/pic.PNG [image attached]\n{path} [image attached]")
        );
        assert!(attach_paths("x", &["nowhere.png".into()], &origin).is_err());
    }

    #[test]
    fn clipboard_temp_images_use_clean_name_and_clean_up_temp_file() {
        let f = fixture();
        let temp_img =
            std::env::temp_dir().join(format!("builder-clipboard-{}.png", uuid::Uuid::new_v4()));
        std::fs::write(&temp_img, png()).unwrap();
        let origin = Origin {
            cwd: f.workspace.path(),
            home: Some(f.user.path()),
        };
        let sent = extract(&temp_img.display().to_string(), &origin);
        assert_eq!(sent.images.len(), 1);
        assert_eq!(sent.images[0].name, "clipboard-image.png");
        assert!(!temp_img.exists(), "temp clipboard image was cleaned up");
    }

    #[test]
    fn at_file_image_completion_token_attaches_through_images_extract() {
        let f = fixture();
        std::fs::create_dir_all(f.workspace.path().join("assets")).unwrap();
        std::fs::write(f.workspace.path().join("assets/my logo.png"), png()).unwrap();
        let detected = builder::terminal::input::clipboard::validate_workspace_image(
            f.workspace.path(),
            "assets/my logo.png",
        )
        .expect("workspace image validated");
        let origin = Origin {
            cwd: f.workspace.path(),
            home: Some(f.user.path()),
        };
        let sent = extract(&format!("check {} ", detected.raw_token), &origin);
        assert_eq!(sent.images.len(), 1);
        assert_eq!(sent.images[0].name, "my logo.png");
        assert!(sent.text.contains("[image attached]"), "{}", sent.text);
    }

    #[test]
    fn attachment_preview_renders_kitty_halfblocks_and_plain_badge() {
        let mut cursor = std::io::Cursor::new(Vec::new());
        let rgb = image::RgbImage::from_fn(2, 2, |_, _| image::Rgb([125, 207, 255]));
        rgb.write_to(&mut cursor, image::ImageFormat::Png).unwrap();
        let real_png = cursor.into_inner();

        let img = ImageRef::attach("shot.png", &real_png).unwrap();
        let kitty = render_attachment_preview_with_caps(&img, ImageCapabilities::kitty());
        assert!(kitty.contains("\x1b_Ga=T,f=100,"), "{kitty:?}");
        let half = render_attachment_preview_with_caps(&img, ImageCapabilities::halfblocks());
        assert!(half.contains('▀'), "{half:?}");
        let plain = render_attachment_preview_with_caps(&img, ImageCapabilities::plain_badge());
        assert_eq!(plain, "  [Image: shot.png 2x2]");
    }
}
