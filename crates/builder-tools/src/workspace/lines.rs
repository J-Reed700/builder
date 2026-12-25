//! Pure line-splitting, per-line ending preservation, and dominant-EOL
//! detection shared across text replacement (`edit`) and diff/line patching
//! (`patch`).

/// One borrowed line of a file: its text without the line terminator, and its
/// original terminator (`Some("\r\n")`, `Some("\n")`, or `None` for an
/// unterminated final line).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct BorrowedLine<'a> {
    pub(super) text: &'a str,
    pub(super) eol: Option<&'static str>,
}

impl BorrowedLine<'_> {
    pub(super) fn eol_str(self) -> &'static str {
        self.eol.unwrap_or("")
    }
}

/// One owned line of a file: its text without the terminator, and that
/// terminator. `None` for newly introduced lines and for an unterminated final
/// line; both take the file's dominant ending if they end up terminated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OwnedLine {
    pub(super) text: String,
    pub(super) eol: Option<&'static str>,
}

impl OwnedLine {
    pub(super) fn new(text: &str) -> Self {
        Self {
            text: text.to_owned(),
            eol: None,
        }
    }
}

/// How to write lines back: the file's dominant line ending for lines without
/// one of their own, and whether the final line is terminated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct LineLayout {
    /// `"\r\n"` when strictly more than half of the file's terminated lines end
    /// in CRLF, otherwise `"\n"`.
    pub(super) eol: &'static str,
    pub(super) trailing_newline: bool,
}

impl LineLayout {
    pub(super) fn join(self, lines: &[OwnedLine]) -> String {
        let mut text = String::new();
        for (i, line) in lines.iter().enumerate() {
            text.push_str(&line.text);
            if i + 1 < lines.len() || self.trailing_newline {
                text.push_str(line.eol.unwrap_or(self.eol));
            }
        }
        text
    }
}

fn dominant_from_counts(crlf: usize, terminated: usize) -> &'static str {
    if crlf * 2 > terminated { "\r\n" } else { "\n" }
}

/// Detect the dominant line ending (`"\r\n"` or `"\n"`) of `text`.
pub(super) fn dominant_eol(text: &str) -> &'static str {
    let mut crlf = 0usize;
    let mut terminated = 0usize;
    for seg in text.split_inclusive('\n') {
        if seg.ends_with("\r\n") {
            crlf += 1;
            terminated += 1;
        } else if seg.ends_with('\n') {
            terminated += 1;
        }
    }
    dominant_from_counts(crlf, terminated)
}

/// Split `text` into borrowed lines with their original terminators while
/// detecting its [`LineLayout`] in a single pass.
pub(super) fn split_borrowed(text: &str) -> (Vec<BorrowedLine<'_>>, LineLayout) {
    let mut lines = Vec::new();
    let mut crlf = 0usize;
    let mut terminated = 0usize;
    for seg in text.split_inclusive('\n') {
        if let Some(body) = seg.strip_suffix("\r\n") {
            lines.push(BorrowedLine {
                text: body,
                eol: Some("\r\n"),
            });
            crlf += 1;
            terminated += 1;
        } else if let Some(body) = seg.strip_suffix('\n') {
            lines.push(BorrowedLine {
                text: body,
                eol: Some("\n"),
            });
            terminated += 1;
        } else {
            lines.push(BorrowedLine {
                text: seg,
                eol: None,
            });
        }
    }
    let layout = LineLayout {
        eol: dominant_from_counts(crlf, terminated),
        trailing_newline: text.ends_with('\n'),
    };
    (lines, layout)
}

/// Split `text` into owned mutable lines while detecting its [`LineLayout`] in
/// a single pass.
pub(super) fn split_owned(text: &str) -> (Vec<OwnedLine>, LineLayout) {
    let (borrowed, layout) = split_borrowed(text);
    let owned = borrowed
        .into_iter()
        .map(|line| OwnedLine {
            text: line.text.to_owned(),
            eol: line.eol,
        })
        .collect();
    (owned, layout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_and_dominant_eol_handle_lf_crlf_mixed_and_unterminated() {
        let (lines, layout) = split_borrowed("a\r\nb\nc\r\nd");
        assert_eq!(
            lines,
            vec![
                BorrowedLine {
                    text: "a",
                    eol: Some("\r\n")
                },
                BorrowedLine {
                    text: "b",
                    eol: Some("\n")
                },
                BorrowedLine {
                    text: "c",
                    eol: Some("\r\n")
                },
                BorrowedLine {
                    text: "d",
                    eol: None
                },
            ]
        );
        assert_eq!(layout.eol, "\r\n");
        assert!(!layout.trailing_newline);
        assert_eq!(dominant_eol("a\r\nb\nc\r\nd"), "\r\n");

        // Tie between CRLF and LF defaults to LF.
        assert_eq!(dominant_eol("a\r\nb\n"), "\n");
        let (owned, tied_layout) = split_owned("a\r\nb\n");
        assert_eq!(tied_layout.eol, "\n");
        assert!(tied_layout.trailing_newline);
        assert_eq!(tied_layout.join(&owned), "a\r\nb\n");

        // Empty text produces no lines and LF default.
        let (empty, empty_layout) = split_owned("");
        assert!(empty.is_empty());
        assert_eq!(empty_layout.eol, "\n");
        assert!(!empty_layout.trailing_newline);
    }
}
