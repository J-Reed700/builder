//! Text helpers shared across tool modules. Cutting text to a byte budget is
//! `builder_core::text`'s.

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

/// Single-character edit distance (insertions, deletions, substitutions), ignoring ASCII case.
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
    use super::nearest;

    #[test]
    fn nearest_is_the_closest_name_within_reach_in_any_case() {
        let names = ["/plan", "/help", "/clear"];
        assert_eq!(nearest("/hlep", names, 2), Some("/help"));
        assert_eq!(nearest("/PLAN", names, 0), Some("/plan"));
        assert_eq!(nearest("/zzzzz", names, 2), None);
        // Of equally close names, the first.
        assert_eq!(nearest("ab", ["ac", "ad"], 1), Some("ac"));
    }
}
