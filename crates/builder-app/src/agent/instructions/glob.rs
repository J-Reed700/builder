//! Workspace-relative glob matcher with brace expansion, `**` DP segment
//! matching, `?`, and character classes.

const MAX_GLOB_EXPANSIONS: usize = 32;

/// Match a workspace-relative path against a glob pattern.
///
/// Supports `*` (within segment), `**` (zero or more segments), `?`, `[abc]`/`[a-z]`/`[!a]`,
/// and `{a,b}` brace alternation. Patterns without `/` match either full path or basename;
/// patterns with a leading `/` are anchored strictly at workspace root.
pub fn glob_matches(pattern: &str, path: &str) -> bool {
    let raw_pat = pattern.trim().replace('\\', "/");
    let path = path
        .trim()
        .replace('\\', "/")
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned();
    if raw_pat.is_empty() || path.is_empty() {
        return false;
    }

    let anchored = raw_pat.starts_with('/') || raw_pat.starts_with("./");
    let cleaned_pat = raw_pat
        .trim_start_matches("./")
        .trim_start_matches('/')
        .to_owned();

    let expanded = expand_braces(&cleaned_pat, MAX_GLOB_EXPANSIONS);
    let basename = path.rsplit('/').next().unwrap_or(&path);

    expanded.iter().any(|pat| {
        if !anchored && !pat.contains('/') {
            glob_match_segments(pat, &path) || glob_match_segments(pat, basename)
        } else {
            glob_match_segments(pat, &path)
        }
    })
}

fn expand_braces(pattern: &str, limit: usize) -> Vec<String> {
    let mut results = vec![pattern.to_owned()];
    let mut idx = 0;
    while idx < results.len() && results.len() < limit {
        let current = results[idx].clone();
        let Some((open, close)) = find_first_brace_group(&current) else {
            idx += 1;
            continue;
        };
        let prefix = &current[..open];
        let body = &current[open + 1..close];
        let suffix = &current[close + 1..];
        let options: Vec<&str> = body.split(',').collect();
        results.remove(idx);
        for option in options {
            if results.len() >= limit {
                break;
            }
            results.insert(idx, format!("{prefix}{option}{suffix}"));
            idx += 1;
        }
        idx = 0;
    }
    results
}

fn find_first_brace_group(s: &str) -> Option<(usize, usize)> {
    let mut open = None;
    for (i, ch) in s.char_indices() {
        if ch == '{' {
            open = Some(i);
        } else if ch == '}'
            && let Some(start) = open
        {
            return Some((start, i));
        }
    }
    None
}

fn glob_match_segments(pattern: &str, path: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_segs: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    match_segments_dp(&pat_segs, &path_segs)
}

fn match_segments_dp(pat: &[&str], path: &[&str]) -> bool {
    let m = pat.len();
    let n = path.len();
    let mut dp = vec![vec![false; n + 1]; m + 1];
    dp[0][0] = true;
    for i in 1..=m {
        if pat[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=m {
        for j in 1..=n {
            if pat[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if match_segment(pat[i - 1], path[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[m][n]
}

fn match_segment(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    match_chars(&p, &t)
}

fn match_chars(p: &[char], t: &[char]) -> bool {
    let mut pi = 0;
    let mut ti = 0;
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if pi < p.len() && p[pi] == '?' {
            pi += 1;
            ti += 1;
        } else if pi < p.len()
            && p[pi] == '['
            && let Some((matched, next_pi)) = match_char_class(p, pi, t[ti])
        {
            if matched {
                pi = next_pi;
                ti += 1;
            } else if let Some(sp) = star_pi {
                star_ti += 1;
                ti = star_ti;
                pi = sp + 1;
            } else {
                return false;
            }
        } else if pi < p.len() && p[pi] == t[ti] {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp + 1;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

fn match_char_class(p: &[char], start: usize, target: char) -> Option<(bool, usize)> {
    let mut i = start + 1;
    if i >= p.len() {
        return None;
    }
    let negated = p[i] == '!' || p[i] == '^';
    if negated {
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            let result = if negated { !matched } else { matched };
            return Some((result, i + 1));
        }
        first = false;
        if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
            let lo = p[i];
            let hi = p[i + 2];
            if target >= lo && target <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if p[i] == target {
                matched = true;
            }
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_matcher_supports_double_star_wildcards_classes_and_braces() {
        assert!(glob_matches("src/**/*.rs", "src/lib.rs"));
        assert!(glob_matches("src/**/*.rs", "src/memory/extraction.rs"));
        assert!(!glob_matches("src/**/*.rs", "tests/memory.rs"));
        assert!(glob_matches("src/*.rs", "src/lib.rs"));
        assert!(!glob_matches("src/*.rs", "src/memory/extraction.rs"));
        assert!(glob_matches("*.rs", "src/lib.rs"));
        assert!(glob_matches("*.rs", "lib.rs"));
        assert!(!glob_matches("*.rs", "README.md"));
        assert!(glob_matches("/Cargo.toml", "Cargo.toml"));
        assert!(!glob_matches("/Cargo.toml", "crates/core/Cargo.toml"));
        assert!(glob_matches("src/**/*.{ts,tsx}", "src/ui/App.tsx"));
        assert!(glob_matches("src/v[0-9]/*.rs", "src/v2/mod.rs"));
        assert!(!glob_matches("src/v[!0-9]/*.rs", "src/v2/mod.rs"));
        assert!(glob_matches("src/a?c.rs", "src/abc.rs"));
    }
}
