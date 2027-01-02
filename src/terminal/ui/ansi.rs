//! Styling escapes that Builder adds after sanitizing: how wide text is with
//! them in it, and which attributes they leave in force. One reader of the
//! sequence, for the wrapper that must not split or count them and for the
//! renderer that must close and reopen them at a line break.
use std::path::{Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Only allow well-formed standard schemes without whitespace or control chars
/// in OSC 8 hyperlink escapes so untrusted content can never break framing.
pub fn is_safe_osc8_url(url: &str) -> bool {
    let allowed = url.starts_with("https://")
        || url.starts_with("http://")
        || url.starts_with("mailto:")
        || url.starts_with("file://");
    allowed && !url.is_empty() && url.chars().all(|c| !c.is_control() && !c.is_whitespace())
}

/// Wrap `label` in an OSC 8 hyperlink (`\x1b]8;;<url>\x1b\\<label>\x1b]8;;\x1b\\`)
/// only when `styled && hyperlinks` and `url` passes [`is_safe_osc8_url`].
/// Any terminal control or escape characters in `label` are stripped.
pub fn hyperlink(url: &str, label: &str, styled: bool, hyperlinks: bool) -> String {
    let clean_label = super::safe(label);
    if !styled || !hyperlinks || !is_safe_osc8_url(url) || clean_label.is_empty() {
        return clean_label;
    }
    format!("\x1b]8;;{url}\x1b\\{clean_label}\x1b]8;;\x1b\\")
}

/// Build a sanitized `file://` URL for `raw_path` resolved against `workspace`
/// with optional `#L<line>` fragment.
pub(crate) fn file_url(
    workspace: Option<&Path>,
    raw_path: &str,
    line: Option<usize>,
) -> Option<String> {
    let clean = super::safe(raw_path);
    let clean = clean.trim();
    if clean.is_empty() || clean.chars().any(char::is_control) {
        return None;
    }
    let path = Path::new(clean);
    let resolved: PathBuf = if path.is_absolute() {
        path.to_path_buf()
    } else if let Some(ws) = workspace {
        ws.join(path)
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        return None;
    };
    let canonical = dunce::canonicalize(&resolved).unwrap_or(resolved);
    let path_str = canonical.to_string_lossy().replace('\\', "/");
    let mut url = String::from("file://");
    if !path_str.starts_with('/') {
        url.push('/');
    }
    for byte in path_str.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            url.push(*byte as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(url, "%{byte:02X}");
        }
    }
    if let Some(ln) = line.filter(|&n| n > 0) {
        use std::fmt::Write as _;
        let _ = write!(url, "#L{ln}");
    }
    is_safe_osc8_url(&url).then_some(url)
}

/// Build a `file://` OSC 8 hyperlink for `rel_or_abs` resolved against
/// `workspace` (with optional `#L<line>` fragment) when `styled && hyperlinks`.
pub fn file_hyperlink(
    workspace: Option<&Path>,
    rel_or_abs: &str,
    line: Option<usize>,
    styled: bool,
    hyperlinks: bool,
) -> String {
    file_hyperlink_with_label(workspace, rel_or_abs, rel_or_abs, line, styled, hyperlinks)
}

/// Build a `file://` OSC 8 hyperlink targeting `raw_path` while rendering
/// `label` (sanitized) as the visible text.
pub fn file_hyperlink_with_label(
    workspace: Option<&Path>,
    raw_path: &str,
    label: &str,
    line: Option<usize>,
    styled: bool,
    hyperlinks: bool,
) -> String {
    let clean_label = super::safe(label);
    if !styled || !hyperlinks || clean_label.is_empty() {
        return clean_label;
    }
    match file_url(workspace, raw_path, line) {
        Some(url) => hyperlink(&url, &clean_label, styled, hyperlinks),
        None => clean_label,
    }
}

#[derive(Default)]
enum State {
    #[default]
    Text,
    /// After `ESC`.
    Start,
    /// After `ESC [`, reading CSI parameters.
    Csi,
    /// After `ESC ]`, reading OSC payload until BEL (`\x07`) or ST (`ESC \`).
    Osc,
    /// Saw `ESC` inside an OSC sequence; `\` terminates it.
    OscEsc,
}

/// What one grapheme of text is.
pub enum Step<'a> {
    /// Visible, taking this many terminal cells.
    Cells(usize),
    /// Part of an escape sequence that sets no style.
    Escape,
    /// The last of a styling sequence, with its parameters (`1;38;5;153`).
    Sgr(&'a str),
    /// The end of an OSC sequence, with its payload (`8;;https://example.com`).
    Osc(&'a str),
}

/// Reads text one grapheme at a time and tells escapes from visible text.
#[derive(Default)]
pub struct Ansi {
    state: State,
    params: String,
}

impl Ansi {
    pub fn feed(&mut self, grapheme: &str) -> Step<'_> {
        match (&self.state, grapheme) {
            (State::Text, "\x1b") => {
                self.state = State::Start;
                Step::Escape
            }
            (State::Start, "[") => {
                self.state = State::Csi;
                self.params.clear();
                Step::Escape
            }
            (State::Start, "]") => {
                self.state = State::Osc;
                self.params.clear();
                Step::Escape
            }
            (State::Csi, g) => {
                if g.chars().next().is_some_and(|c| ('@'..='~').contains(&c)) {
                    self.state = State::Text;
                    if g == "m" {
                        return Step::Sgr(&self.params);
                    }
                } else {
                    self.params.push_str(g);
                }
                Step::Escape
            }
            (State::Osc, "\x07") => {
                self.state = State::Text;
                Step::Osc(&self.params)
            }
            (State::Osc, "\x1b") => {
                self.state = State::OscEsc;
                Step::Escape
            }
            (State::Osc, g) => {
                self.params.push_str(g);
                Step::Escape
            }
            (State::OscEsc, "\\") => {
                self.state = State::Text;
                Step::Osc(&self.params)
            }
            (State::OscEsc, g) => {
                self.state = State::Osc;
                self.params.push_str(g);
                Step::Escape
            }
            _ => {
                self.state = State::Text;
                Step::Cells(grapheme.width())
            }
        }
    }
}

/// The grapheme clusters of `text`. Plain ASCII (without the `\r\n` pair,
/// which is one cluster) is one cluster per byte, which skips the Unicode
/// tables for the common case.
pub fn pieces(text: &str) -> impl Iterator<Item = &str> {
    let (bytes, rest) = if text.is_ascii() && !text.contains('\r') {
        (text.len(), "")
    } else {
        (0, text)
    };
    (0..bytes)
        .map(move |i| &text[i..=i])
        .chain(rest.graphemes(true))
}

/// The text attributes and active OSC-8 hyperlink in force at some point of
/// styled text.
#[derive(Clone, Default, PartialEq, Debug)]
pub struct Sgr {
    bold: bool,
    dim: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    /// The parameters that set each colour, as they were written
    /// (`38;5;75`, `38;2;1;2;3`, `31`).
    foreground: Option<String>,
    background: Option<String>,
    /// Extended underline colour (`58;5;N` or `58;2;R;G;B`).
    underline_color: Option<String>,
    /// Active OSC-8 hyperlink destination URL, if any.
    hyperlink: Option<String>,
}

impl Sgr {
    /// What the styling escapes in `text` leave in force.
    #[cfg(test)]
    pub fn of(text: &str) -> Self {
        let mut state = Self::default();
        let mut ansi = Ansi::default();
        for grapheme in pieces(text) {
            match ansi.feed(grapheme) {
                Step::Sgr(params) => state.apply(params),
                Step::Osc(payload) => state.apply_osc(payload),
                Step::Cells(_) | Step::Escape => {}
            }
        }
        state
    }

    /// Take in one styling sequence's parameters.
    pub fn apply(&mut self, params: &str) {
        let mut codes = params.split(';');
        while let Some(code) = codes.next() {
            match code {
                "" | "0" => {
                    let link = self.hyperlink.take();
                    *self = Self::default();
                    self.hyperlink = link;
                }
                "1" => self.bold = true,
                "2" => self.dim = true,
                "3" => self.italic = true,
                "4" => self.underline = true,
                "9" => self.strike = true,
                "22" => (self.bold, self.dim) = (false, false),
                "23" => self.italic = false,
                "24" => self.underline = false,
                "29" => self.strike = false,
                "39" => self.foreground = None,
                "49" => self.background = None,
                "59" => self.underline_color = None,
                "38" => self.foreground = Self::colour(code, &mut codes),
                "48" => self.background = Self::colour(code, &mut codes),
                "58" => self.underline_color = Self::colour(code, &mut codes),
                _ => match code.parse::<u8>() {
                    Ok(30..=37 | 90..=97) => self.foreground = Some(code.to_owned()),
                    Ok(40..=47 | 100..=107) => self.background = Some(code.to_owned()),
                    _ => {}
                },
            }
        }
    }

    /// Track OSC-8 hyperlink open/close state (`8;<params>;<uri>`).
    pub fn apply_osc(&mut self, payload: &str) {
        if let Some(rest) = payload.strip_prefix("8;")
            && let Some((_, uri)) = rest.split_once(';')
        {
            self.hyperlink = (!uri.is_empty()).then(|| uri.to_owned());
        }
    }

    /// An extended colour: `5;N` (palette) or `2;R;G;B`, after `38`, `48`, or `58`.
    /// Its parameters are not attributes, so they are read here and not as
    /// codes of their own.
    fn colour<'a>(set: &str, codes: &mut impl Iterator<Item = &'a str>) -> Option<String> {
        let kind = codes.next()?;
        let count = match kind {
            "5" => 1,
            "2" => 3,
            _ => return None,
        };
        let values: Vec<&str> = codes.take(count).collect();
        (values.len() == count).then(|| format!("{set};{kind};{}", values.join(";")))
    }

    pub fn is_plain(&self) -> bool {
        !self.has_sgr() && self.hyperlink.is_none()
    }

    fn has_sgr(&self) -> bool {
        self.bold
            || self.dim
            || self.italic
            || self.underline
            || self.strike
            || self.foreground.is_some()
            || self.background.is_some()
            || self.underline_color.is_some()
    }

    /// Write the escapes that close whatever attributes and hyperlink are open.
    pub fn write_close(&self, out: &mut String) {
        if self.hyperlink.is_some() {
            out.push_str("\x1b]8;;\x1b\\");
        }
        if self.has_sgr() {
            out.push_str("\x1b[0m");
        }
    }

    /// Write the escapes that put these attributes and hyperlink back.
    pub fn write_reopen(&self, out: &mut String) {
        if self.is_plain() {
            return;
        }
        if let Some(url) = &self.hyperlink {
            out.push_str("\x1b]8;;");
            out.push_str(url);
            out.push_str("\x1b\\");
        }
        for (on, code) in [
            (self.bold, "\x1b[1m"),
            (self.dim, "\x1b[2m"),
            (self.italic, "\x1b[3m"),
            (self.underline, "\x1b[4m"),
            (self.strike, "\x1b[9m"),
        ] {
            if on {
                out.push_str(code);
            }
        }
        for colour in [&self.foreground, &self.background, &self.underline_color]
            .into_iter()
            .flatten()
        {
            out.push_str("\x1b[");
            out.push_str(colour);
            out.push('m');
        }
    }

    /// The escapes that close whatever attributes and hyperlink are open.
    #[cfg(test)]
    pub fn close(&self) -> String {
        let mut out = String::new();
        self.write_close(&mut out);
        out
    }

    /// The escapes that put these attributes and hyperlink back.
    #[cfg(test)]
    pub fn reopen(&self) -> String {
        let mut out = String::new();
        self.write_reopen(&mut out);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn widths(text: &str) -> Vec<usize> {
        let mut ansi = Ansi::default();
        pieces(text)
            .map(|g| match ansi.feed(g) {
                Step::Cells(n) => n,
                _ => 0,
            })
            .collect()
    }

    #[test]
    fn pieces_are_the_grapheme_clusters_on_either_path() {
        for text in [
            "",
            "plain ascii",
            "a\r\nb",
            "e\u{301} \u{4e2d}",
            "\x1b[1mx\x1b[0m",
        ] {
            let clusters: Vec<&str> = text.graphemes(true).collect();
            assert_eq!(pieces(text).collect::<Vec<_>>(), clusters, "{text:?}");
        }
    }

    #[test]
    fn escapes_take_no_cells_and_text_takes_its_width() {
        assert_eq!(
            widths("\x1b[1;38;5;153mhi\x1b[0m"),
            [0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0, 0]
        );
        assert_eq!(widths("a\u{4e2d}"), [1, 2]);
        // An escape that is not a sequence is not swallowed.
        assert_eq!(widths("\x1bx"), [0, 1]);
    }

    #[test]
    fn osc8_hyperlinks_take_zero_cells_and_roundtrip_state() {
        let link = "\x1b]8;;https://example.com\x1b\\hi\x1b]8;;\x1b\\";
        let total: usize = widths(link).into_iter().sum();
        assert_eq!(total, 2);
        assert!(Sgr::of(link).is_plain());

        let open = Sgr::of("\x1b]8;;https://example.com\x1b\\\x1b[38;5;75mhi");
        assert!(!open.is_plain());
        assert_eq!(open.close(), "\x1b]8;;\x1b\\\x1b[0m");
        assert_eq!(
            open.reopen(),
            "\x1b]8;;https://example.com\x1b\\\x1b[38;5;75m"
        );
    }

    #[test]
    fn the_extended_colour_forms_are_read_whole() {
        let state = Sgr::of("\x1b[38;5;75m\x1b[48;2;1;2;3m\x1b[1m");
        assert_eq!(
            state.reopen(),
            "\x1b[1m\x1b[38;5;75m\x1b[48;2;1;2;3m",
            "{state:?}"
        );
        // The parameters of a colour are not taken for attributes.
        let state = Sgr::of("\x1b[38;2;1;2;3m");
        assert_eq!(state.reopen(), "\x1b[38;2;1;2;3m");
        let state = Sgr::of("\x1b[38;5;3;4;9m");
        assert_eq!(state.reopen(), "\x1b[4m\x1b[9m\x1b[38;5;3m");
        // A cut-short colour sets nothing.
        assert!(Sgr::of("\x1b[48;2;1;2m").is_plain());
        assert!(Sgr::of("\x1b[38;5m").is_plain());
    }

    #[test]
    fn each_reset_ends_only_its_attribute() {
        let state = Sgr::of("\x1b[1;3;4;9;31;42m\x1b[22m\x1b[23m\x1b[24m\x1b[29m\x1b[39m");
        assert_eq!(state.reopen(), "\x1b[42m");
        assert!(Sgr::of("\x1b[1;38;5;1m\x1b[0m").is_plain());
        assert!(Sgr::of("\x1b[1m\x1b[m").is_plain());
        assert!(Sgr::of("\x1b[42m\x1b[49m").is_plain());
    }

    #[test]
    fn hyperlink_and_file_hyperlink_validate_schemes_and_respect_flags() {
        assert!(is_safe_osc8_url("https://example.com/a"));
        assert!(is_safe_osc8_url("file:///tmp/my%20file.rs#L12"));
        assert!(!is_safe_osc8_url("javascript:alert(1)"));
        assert!(!is_safe_osc8_url("https://evil.com/\x1b[31m"));
        assert!(!is_safe_osc8_url("file:///tmp/has space.rs"));

        assert_eq!(
            hyperlink("https://example.com", "docs", true, true),
            "\x1b]8;;https://example.com\x1b\\docs\x1b]8;;\x1b\\"
        );
        assert_eq!(
            hyperlink("https://example.com", "docs", false, true),
            "docs"
        );
        assert_eq!(
            hyperlink("https://example.com", "docs", true, false),
            "docs"
        );
        assert_eq!(hyperlink("javascript:void(0)", "docs", true, true), "docs");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("my file.rs"), "fn main() {}").unwrap();
        let linked = file_hyperlink(Some(dir.path()), "my file.rs", Some(42), true, true);
        assert!(linked.starts_with("\x1b]8;;file://"), "{linked:?}");
        assert!(
            linked.contains("my%20file.rs#L42\x1b\\my file.rs\x1b]8;;\x1b\\"),
            "{linked:?}"
        );
        assert_eq!(
            file_hyperlink(Some(dir.path()), "my file.rs", Some(42), false, true),
            "my file.rs"
        );
        // Malicious control/ESC chars in label are stripped in both styled and plain output.
        let evil_label = "docs\x1b]0;pwn\x07\x1b[31m";
        assert_eq!(
            hyperlink("https://example.com", evil_label, true, true),
            "\x1b]8;;https://example.com\x1b\\docs\x1b]8;;\x1b\\"
        );
        assert_eq!(
            hyperlink("https://example.com", evil_label, false, true),
            "docs"
        );
        assert!(
            file_hyperlink_with_label(Some(dir.path()), "my file.rs", "my…", Some(7), true, true)
                .contains("my%20file.rs#L7\x1b\\my…\x1b]8;;\x1b\\")
        );
    }
}
