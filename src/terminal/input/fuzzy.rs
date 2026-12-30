//! Shared case-insensitive fuzzy matching for the command palette, `@file`
//! autocomplete, and interactive modal pickers.

/// Score `candidate` against `query` using case-insensitive subsequence fuzzy
/// matching. Higher scores rank better; `None` means `query` is not a
/// subsequence of `candidate`.
pub fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    fuzzy_match_indices(query, candidate).map(|(score, _)| score)
}

/// Score `candidate` against `query` and return the matched character indices
/// inside `candidate` for highlight rendering.
pub fn fuzzy_match_indices(query: &str, candidate: &str) -> Option<(i32, Vec<usize>)> {
    let query = query.trim();
    if query.is_empty() {
        return Some((0, Vec::new()));
    }
    let q_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    let c_orig: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = c_orig
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();

    if q_chars.len() > c_lower.len() {
        return None;
    }

    let cand_lower_str: String = c_lower.iter().collect();
    let query_lower_str: String = q_chars.iter().collect();

    let mut qi = 0usize;
    let mut score = 0i32;
    let mut prev_match: Option<usize> = None;
    let mut consecutive = 0i32;
    let mut indices = Vec::with_capacity(q_chars.len());

    for (ci, &ch) in c_lower.iter().enumerate() {
        if qi < q_chars.len() && ch == q_chars[qi] {
            score += 10;
            if let Some(prev) = prev_match {
                if ci == prev + 1 {
                    consecutive += 1;
                    score += 15 + (consecutive * 4).min(24);
                } else {
                    consecutive = 0;
                    let gap = (ci - prev - 1) as i32;
                    score -= gap.min(12);
                }
            } else {
                score += (20 - ci as i32).max(0);
            }
            if is_word_boundary(&c_orig, ci) {
                score += 18;
            }
            indices.push(ci);
            prev_match = Some(ci);
            qi += 1;
        }
    }

    if qi != q_chars.len() {
        return None;
    }

    if cand_lower_str == query_lower_str {
        score += 200;
    } else if cand_lower_str.starts_with(&query_lower_str) {
        score += 100;
    } else if cand_lower_str.contains(&query_lower_str) {
        score += 45;
    }

    score -= (c_lower.len() as i32).min(120) / 4;
    Some((score, indices))
}

/// Path-aware fuzzy score that gives an extra boost when the query matches the
/// file's basename directly (e.g. `@buf` strongly prefers `.../buffer.rs`).
pub fn fuzzy_path_score(query: &str, path: &str) -> Option<i32> {
    fuzzy_path_match(query, path).map(|(score, _)| score)
}

/// Path-aware fuzzy score plus matched character indices in `path`.
pub fn fuzzy_path_match(query: &str, path: &str) -> Option<(i32, Vec<usize>)> {
    let (base_score, indices) = fuzzy_match_indices(query, path)?;
    let query = query.trim();
    if query.is_empty() {
        return Some((base_score, indices));
    }
    let basename = path.rsplit('/').next().unwrap_or(path);
    let bonus = if !query.contains('/') {
        fuzzy_score(query, basename).map_or(0, |s| (s / 2).max(20) + 40)
    } else {
        0
    };
    Some((base_score + bonus, indices))
}

fn is_word_boundary(chars: &[char], idx: usize) -> bool {
    if idx == 0 {
        return true;
    }
    let prev = chars[idx - 1];
    let curr = chars[idx];
    matches!(prev, '/' | '\\' | '.' | '-' | '_' | ' ' | ':' | '@')
        || (prev.is_lowercase() && curr.is_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_ranks_exact_and_prefix_above_scattered_matches() {
        let exact = fuzzy_score("status", "/status").unwrap();
        let prefix = fuzzy_score("sta", "/status").unwrap();
        let scattered = fuzzy_score("sta", "/settings-and-tabs").unwrap();
        assert!(exact > scattered);
        assert!(prefix > scattered);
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
        let direct = fuzzy_path_score("buf", "src/terminal/input/buffer.rs").unwrap();
        let nested = fuzzy_path_score("buf", "src/build/utils/format.rs").unwrap();
        assert!(direct > nested, "direct={direct} nested={nested}");
    }
}
