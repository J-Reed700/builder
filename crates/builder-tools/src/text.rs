//! Small text helpers shared across tool modules. Every byte-bounded cut of
//! text in this crate goes through here or `str::floor_char_boundary`, so no cut
//! can split a UTF-8 character.

/// Truncate `s` to at most `limit` bytes on a UTF-8 boundary, appending `…`
/// when anything was cut.
pub(crate) fn truncate_bytes(s: &str, limit: usize) -> String {
    if s.len() <= limit {
        return s.to_owned();
    }
    format!("{}…", &s[..s.floor_char_boundary(limit)])
}

/// Keep the head and tail of `text` within `limit` bytes, joined by `marker`.
/// Head and tail snap to line boundaries when one is close, so lines stay
/// readable. When `limit` leaves too little room around `marker`, only the
/// start of `marker` is returned.
pub(crate) fn head_tail_excerpt(text: &str, limit: usize, marker: &str) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let available = limit.saturating_sub(marker.len());
    if available < 64 {
        return marker[..marker.floor_char_boundary(limit)].to_owned();
    }

    let head_budget = available / 2;
    let tail_budget = available - head_budget;

    let mut head_end = text.floor_char_boundary(head_budget);
    if let Some(nl) = text[..head_end].rfind('\n')
        && nl >= head_budget / 2
    {
        head_end = nl;
    }
    let mut tail_start = text.ceil_char_boundary(text.len() - tail_budget);
    if let Some(nl) = text[tail_start..].find('\n')
        && nl <= tail_budget / 2
    {
        tail_start += nl + 1;
    }

    format!("{}{marker}{}", &text[..head_end], &text[tail_start..])
}

/// The candidate closest to `word` within `max` single-character edits, for a
/// "did you mean" hint; the first of equally close ones. Letter case is no
/// edit: a name typed in the wrong case is that name.
pub fn nearest<'a>(
    word: &str,
    candidates: impl IntoIterator<Item = &'a str>,
    max: usize,
) -> Option<&'a str> {
    candidates
        .into_iter()
        .map(|candidate| (distance(word, candidate), candidate))
        .filter(|(edits, _)| *edits <= max)
        .min_by_key(|(edits, _)| *edits)
        .map(|(_, candidate)| candidate)
}

/// Levenshtein distance in characters, ignoring ASCII case.
fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (previous + usize::from(!x.eq_ignore_ascii_case(y)))
                .min(row[j] + 1)
                .min(above + 1);
            previous = above;
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::{head_tail_excerpt, nearest, truncate_bytes};

    #[test]
    fn nearest_is_the_closest_name_within_reach_in_any_case() {
        let names = ["/plan", "/help", "/clear"];
        assert_eq!(nearest("/hlep", names, 2), Some("/help"));
        assert_eq!(nearest("/PLAN", names, 0), Some("/plan"));
        assert_eq!(nearest("/zzzzz", names, 2), None);
        // Of equally close names, the first.
        assert_eq!(nearest("ab", ["ac", "ad"], 1), Some("ac"));
    }

    #[test]
    fn truncates_on_char_boundaries_and_marks_the_cut() {
        assert_eq!(truncate_bytes("abc", 3), "abc");
        assert_eq!(truncate_bytes("abcdef", 3), "abc…");
        // 'é' is two bytes: a cut inside it backs up to the previous boundary.
        assert_eq!(truncate_bytes("aé", 2), "a…");
        assert_eq!(truncate_bytes("é", 0), "…");
    }

    #[test]
    fn excerpt_keeps_both_ends_within_the_limit_on_char_boundaries() {
        let marker = "\n[cut]\n";
        let text = format!("HEAD{}TAIL", "é".repeat(500));
        let out = head_tail_excerpt(&text, 200, marker);
        assert!(out.len() <= 200, "{}", out.len());
        assert!(out.starts_with("HEAD") && out.ends_with("TAIL"), "{out}");
        assert!(out.contains(marker));
        assert_eq!(head_tail_excerpt("short", 200, marker), "short");
        // No room around the marker: only the start of the marker survives.
        assert_eq!(head_tail_excerpt(&text, 4, marker), "\n[cu");
    }
}
