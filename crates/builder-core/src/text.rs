//! Cutting text to a byte budget. Every such cut in the workspace goes through
//! here, so none splits a UTF-8 character, and a budget means the same thing at
//! every call: what comes back, its marker included, fits in it.

use serde::Serialize;
use std::{borrow::Cow, io};

/// Serialized JSON byte length of `value` without allocating a buffer.
pub fn json_byte_len<T: Serialize + ?Sized>(value: &T) -> Result<usize, serde_json::Error> {
    struct ByteCounter(usize);

    impl io::Write for ByteCounter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += buf.len();
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    let mut counter = ByteCounter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}

/// What marks a cut inside a line.
pub const ELLIPSIS: &str = "…";

/// Room [`excerpt`] needs around its marker to keep a head and a tail worth
/// reading.
const MIN_EXCERPT_ROOM: usize = 64;

/// `text` cut to at most `limit` bytes on a character boundary, and whether
/// anything was cut.
pub fn clip(text: &str, limit: usize) -> (&str, bool) {
    if text.len() <= limit {
        (text, false)
    } else {
        (&text[..text.floor_char_boundary(limit)], true)
    }
}

/// `text` within `limit` bytes: whole when it fits, otherwise cut on a
/// character boundary and followed by `marker`, which counts toward the limit.
/// A limit too small for the marker keeps the part of the marker that fits.
pub fn clip_marked<'a>(text: &'a str, limit: usize, marker: &str) -> Cow<'a, str> {
    if text.len() <= limit {
        return Cow::Borrowed(text);
    }
    let (kept, _) = clip(text, limit.saturating_sub(marker.len()));
    let (marker, _) = clip(marker, limit - kept.len());
    Cow::Owned([kept, marker].concat())
}

/// `text` as one line within `limit` bytes: surrounding whitespace trimmed,
/// line breaks made spaces, and a cut marked with [`ELLIPSIS`].
pub fn one_line(text: &str, limit: usize) -> String {
    let line = text.trim().replace(['\r', '\n'], " ");
    if line.len() <= limit {
        line
    } else {
        clip_marked(&line, limit, ELLIPSIS).into_owned()
    }
}

/// The first at most `head` bytes of `text` and its last at most `tail`, each
/// moved to a line break when one is within half its budget, so the lines
/// kept stay whole. `None` when the two would meet and nothing would be left
/// out.
pub fn head_and_tail(text: &str, head: usize, tail: usize) -> Option<(&str, &str)> {
    let mut head_end = text.floor_char_boundary(head);
    if let Some(newline) = text[..head_end].rfind('\n')
        && newline >= head / 2
    {
        head_end = newline;
    }
    let mut tail_start = text.ceil_char_boundary(text.len().saturating_sub(tail));
    if let Some(newline) = text[tail_start..].find('\n')
        && newline <= tail / 2
    {
        tail_start += newline + 1;
    }
    (head_end < tail_start).then(|| (&text[..head_end], &text[tail_start..]))
}

/// `text` within `limit` bytes: whole when it fits, otherwise its head and
/// tail ([`head_and_tail`], half the room each) around `marker`. A limit
/// with too little room around the marker keeps the part of the marker that
/// fits.
pub fn excerpt<'a>(text: &'a str, limit: usize, marker: &str) -> Cow<'a, str> {
    if text.len() <= limit {
        return Cow::Borrowed(text);
    }
    let room = limit.saturating_sub(marker.len());
    let head = room / 2;
    match (room >= MIN_EXCERPT_ROOM)
        .then(|| head_and_tail(text, head, room - head))
        .flatten()
    {
        Some((head, tail)) => Cow::Owned([head, marker, tail].concat()),
        None => Cow::Owned(clip(marker, limit).0.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clip_backs_up_to_a_character_boundary() {
        assert_eq!(clip("abc", 3), ("abc", false));
        assert_eq!(clip("abcdef", 3), ("abc", true));
        // 'é' is two bytes: a cut inside it backs up to the previous boundary.
        assert_eq!(clip("aé", 2), ("a", true));
    }

    #[test]
    fn a_marked_clip_fits_its_marker_within_the_limit() {
        assert_eq!(clip_marked("abc", 3, ELLIPSIS), "abc");
        assert_eq!(clip_marked("abcdef", 5, ELLIPSIS), "ab…");
        // Two bytes before the marker would end inside the first 'é'.
        assert_eq!(clip_marked("aééé", 5, ELLIPSIS), "a…");
        let long = "é".repeat(10);
        let cut = clip_marked(&long, 19, "\n[cut]");
        assert!(cut.len() <= 19, "{}", cut.len());
        assert_eq!(cut, format!("{}\n[cut]", "é".repeat(6)));
        // No room for the marker: the part of it that fits.
        assert_eq!(clip_marked("abcdef", 2, "[cut]"), "[c");
    }

    #[test]
    fn one_line_joins_lines_and_marks_a_cut() {
        assert_eq!(one_line("  short\nline  ", 100), "short line");
        assert_eq!(
            one_line(&"é".repeat(100), 13),
            format!("{}…", "é".repeat(5))
        );
    }

    #[test]
    fn head_and_tail_keep_whole_lines_and_leave_out_the_middle() {
        let text = "first line\nsecond line\nmiddle\nlast but one\nlast line";
        let (head, tail) = head_and_tail(text, 16, 14).unwrap();
        assert_eq!(head, "first line");
        assert_eq!(tail, "last line");
        assert_eq!(head_and_tail("short", 10, 10), None);
    }

    #[test]
    fn an_excerpt_keeps_both_ends_within_the_limit_on_char_boundaries() {
        let marker = "\n[cut]\n";
        let text = format!("HEAD{}TAIL", "é".repeat(500));
        let out = excerpt(&text, 200, marker);
        assert!(out.len() <= 200, "{}", out.len());
        assert!(out.starts_with("HEAD") && out.ends_with("TAIL"), "{out}");
        assert!(out.contains(marker));
        assert_eq!(excerpt("short", 200, marker), "short");
        // No room around the marker: only the start of the marker survives.
        assert_eq!(excerpt(&text, 4, marker), "\n[cu");
    }

    #[test]
    fn json_byte_len_matches_serialized_bytes() {
        let value = serde_json::json!({
            "role": "assistant",
            "content": "héllo\n\"world\" — café",
            "nested": [1, true, null, {"k": "v"}]
        });
        assert_eq!(
            json_byte_len(&value).unwrap(),
            serde_json::to_vec(&value).unwrap().len()
        );
    }
}
