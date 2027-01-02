//! Optimal Smith-Waterman Unicode fuzzy matching powered by `nucleo-matcher`
//! for the command palette, `@file` autocomplete, and interactive modal pickers.
//!
//! Converts `nucleo-matcher`'s char indices into exact **grapheme cluster
//! indices** so combining marks and ZWJ emoji never shift rendered highlights.

use nucleo_matcher::{Config, Matcher, Utf32Str};
use std::cell::RefCell;
use unicode_segmentation::UnicodeSegmentation;

struct Matchers {
    general: Matcher,
    paths: Matcher,
    hay_buf: Vec<char>,
    needle_buf: Vec<char>,
    raw_indices: Vec<u32>,
}

impl Default for Matchers {
    fn default() -> Self {
        Self {
            general: Matcher::new(Config::DEFAULT),
            paths: Matcher::new(Config::DEFAULT.match_paths()),
            hay_buf: Vec::with_capacity(256),
            needle_buf: Vec::with_capacity(64),
            raw_indices: Vec::with_capacity(64),
        }
    }
}

thread_local! {
    static MATCHERS: RefCell<Matchers> = RefCell::new(Matchers::default());
}

/// Score `candidate` against `query` using optimal Smith-Waterman Unicode fuzzy
/// matching. Higher scores rank better; `None` means `query` is not a match.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let query = query.trim();
    if query.is_empty() {
        return Some(0);
    }
    let lowered = query.to_lowercase();
    MATCHERS.with(|cell| {
        let mut m = cell.borrow_mut();
        let Matchers {
            general,
            hay_buf,
            needle_buf,
            ..
        } = &mut *m;
        let haystack = build_grapheme_utf32(candidate, hay_buf);
        let needle = build_grapheme_utf32(&lowered, needle_buf);
        let score = general.fuzzy_match(haystack, needle)?;
        Some(i32::from(score) + exact_prefix_bonus(query, candidate))
    })
}

/// Score `candidate` against `query` and return the matched **grapheme cluster
/// indices** inside `candidate` for highlight rendering (combining-mark and
/// ZWJ-emoji safe).
pub fn fuzzy_match_indices(query: &str, candidate: &str) -> Option<(i32, Vec<usize>)> {
    match_with_mode(query, candidate, false)
}

/// Path-aware optimal fuzzy score plus matched **grapheme cluster indices** in
/// `path`. Uses `nucleo-matcher`'s `match_paths()` scoring plus a basename
/// preference bonus (`@buf` ranks `.../buffer.rs` ahead of scattered path hits).
pub fn fuzzy_path_match(query: &str, path: &str) -> Option<(i32, Vec<usize>)> {
    let (base_score, indices) = match_with_mode(query, path, true)?;
    let query = query.trim();
    if query.is_empty() {
        return Some((base_score, indices));
    }
    let basename = path.rsplit('/').next().unwrap_or(path);
    let bonus = if !query.contains('/') {
        fuzzy_score(query, basename).map_or(0, |s| (s / 2).max(25) + 60)
    } else {
        0
    };
    Some((base_score + bonus, indices))
}

fn match_with_mode(query: &str, candidate: &str, path_mode: bool) -> Option<(i32, Vec<usize>)> {
    let query = query.trim();
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let lowered = query.to_lowercase();
    MATCHERS.with(|cell| {
        let mut m = cell.borrow_mut();
        let Matchers {
            general,
            paths,
            hay_buf,
            needle_buf,
            raw_indices,
        } = &mut *m;
        raw_indices.clear();

        let haystack = build_grapheme_utf32(candidate, hay_buf);
        let needle = build_grapheme_utf32(&lowered, needle_buf);
        let matcher = if path_mode { paths } else { general };
        let score = matcher.fuzzy_indices(haystack, needle, raw_indices)?;

        let mut grapheme_indices: Vec<usize> = raw_indices.iter().map(|&i| i as usize).collect();
        grapheme_indices.sort_unstable();
        grapheme_indices.dedup();
        Some((
            i32::from(score) + exact_prefix_bonus(query, candidate),
            grapheme_indices,
        ))
    })
}

/// Build a `Utf32Str` with a strict 1-to-1 correspondence to `text.graphemes(true)`.
///
/// Pure ASCII strings without `\r` take the zero-copy `Utf32Str::Ascii` fast
/// path. Non-ASCII strings populate `buf` with one representative `char` per
/// extended grapheme cluster and return `Utf32Str::Unicode(buf)` directly so
/// combining marks and ZWJ emoji never shift match indices.
fn build_grapheme_utf32<'a>(text: &'a str, buf: &'a mut Vec<char>) -> Utf32Str<'a> {
    if text.is_ascii() && !text.contains('\r') {
        Utf32Str::Ascii(text.as_bytes())
    } else {
        buf.clear();
        buf.extend(
            text.graphemes(true)
                .map(|g| g.chars().next().unwrap_or('\0')),
        );
        Utf32Str::Unicode(buf.as_slice())
    }
}

fn exact_prefix_bonus(query: &str, candidate: &str) -> i32 {
    if candidate.eq_ignore_ascii_case(query) {
        120
    } else if candidate.len() >= query.len()
        && candidate.is_char_boundary(query.len())
        && candidate[..query.len()].eq_ignore_ascii_case(query)
    {
        60
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_ranks_exact_and_prefix_above_scattered_matches() {
        let exact = fuzzy_score("status", "/status").unwrap();
        let prefix = fuzzy_score("sta", "/status").unwrap();
        let scattered = fuzzy_score("sta", "/settings-and-tabs").unwrap();
        assert!(exact > scattered, "exact={exact} scattered={scattered}");
        assert!(prefix > scattered, "prefix={prefix} scattered={scattered}");
        assert!(fuzzy_score("xyz", "/status").is_none());
    }

    #[test]
    fn fuzzy_is_case_insensitive_and_handles_subsequences() {
        assert!(fuzzy_score("RVW", "/review").is_some());
        assert!(fuzzy_score("plon", "/plan on").is_some());
        assert!(fuzzy_score("mdl", "/model").is_some());
        assert_eq!(fuzzy_score("", "anything"), Some(0));
    }

    #[test]
    fn path_score_prefers_basename_match() {
        let direct = fuzzy_path_match("buf", "src/terminal/input/buffer.rs")
            .unwrap()
            .0;
        let nested = fuzzy_path_match("buf", "src/build/utils/format.rs")
            .unwrap()
            .0;
        assert!(direct > nested, "direct={direct} nested={nested}");
    }

    #[test]
    fn highlight_indices_align_to_graphemes_across_combining_marks_and_zwj_emoji() {
        // "cafe\u{301}_rs" has 7 graphemes: c(0), a(1), f(2), é(3), _(4), r(5), s(6)
        // whereas char indices are r=6, s=7!
        let candidate = "cafe\u{301}_rs";
        let (_, indices) = fuzzy_match_indices("rs", candidate).unwrap();
        let graphemes: Vec<&str> = candidate.graphemes(true).collect();
        let highlighted: String = indices.iter().map(|&i| graphemes[i]).collect();
        assert_eq!(
            highlighted, "rs",
            "indices={indices:?} graphemes={graphemes:?}"
        );

        // ZWJ family emoji is 1 grapheme (index 0) despite 7 scalar chars!
        let emoji_path = "👨‍👩‍👧‍👦/app.rs";
        let (_, e_indices) = fuzzy_path_match("app", emoji_path).unwrap();
        let e_graphemes: Vec<&str> = emoji_path.graphemes(true).collect();
        let e_highlighted: String = e_indices.iter().map(|&i| e_graphemes[i]).collect();
        assert_eq!(
            e_highlighted, "app",
            "indices={e_indices:?} graphemes={e_graphemes:?}"
        );
    }
}
