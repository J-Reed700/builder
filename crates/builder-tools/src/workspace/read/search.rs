//! Streaming redacted workspace search with regex auto-fallback and spill-to-disk.

use super::super::{SPILL_THRESHOLD_BYTES, Workspace, maybe_spill, truncate};
use super::stream::OpenedTextFile;
use crate::security::redact;
use anyhow::{Context, Result, ensure};
use builder_core::text::{ELLIPSIS, clip_marked};
use regex::RegexBuilder;
use std::{collections::VecDeque, path::Path};

const MAX_SEARCH_OUTPUT: usize = 8 * 1024;
const MAX_SEARCH_MATCHES: usize = 30;
const MAX_SEARCH_SPILL_MATCHES: usize = 500;
pub(super) const MAX_SEARCH_CONTEXT_LINES: usize = 10;
/// Opens the answer of a search that went through files and found nothing.
pub(crate) const NO_MATCHES: &str = "No matches for ";

/// What one pass over the files found.
struct SearchPass {
    output: String,
    matches: usize,
    files: usize,
    /// Source files that could not be searched to their end.
    unread: Vec<String>,
}

struct SearchAccum {
    all_rows: Vec<String>,
    inline_rows: Vec<String>,
    match_count: usize,
    matches_in_inline: usize,
    inline_limit: usize,
    hit_spill_cap: bool,
}

impl SearchAccum {
    fn new(context_lines: usize) -> Self {
        let inline_limit = if context_lines == 0 {
            MAX_SEARCH_MATCHES
        } else {
            MAX_SEARCH_MATCHES * (2 * context_lines + 1)
        };
        Self {
            all_rows: Vec::new(),
            inline_rows: Vec::new(),
            match_count: 0,
            matches_in_inline: 0,
            inline_limit,
            hit_spill_cap: false,
        }
    }
}

/// Compile the optional regex matcher for `search_files`; plain case-sensitive
/// queries use direct substring matching instead of a regex engine.
fn build_search_matcher(
    query: &str,
    is_regex: bool,
    case_insensitive: bool,
) -> Result<Option<regex::Regex>> {
    if is_regex {
        Ok(Some(
            RegexBuilder::new(query)
                .case_insensitive(case_insensitive)
                .size_limit(1 << 20)
                .build()
                .context("Invalid search regex. Put \\ before ( ) [ ] { } . * + ? | ^ $ to match them as text, or leave out regex to search for the exact text")?,
        ))
    } else if case_insensitive {
        Ok(Some(
            RegexBuilder::new(&regex::escape(query))
                .case_insensitive(true)
                .size_limit(1 << 20)
                .build()
                .context("Invalid search query")?,
        ))
    } else {
        Ok(None)
    }
}

/// The pattern a literal `query` that was found nowhere was probably meant as,
/// when it is written like one: an escape such as `\.` or `\b`, `.*`, or words
/// joined by `|`. `\|` is grep's spelling of `|`. A pattern that matches an
/// empty line would match every line, so it is not one to try.
pub(super) fn pattern_meant(query: &str, case_insensitive: bool) -> Option<regex::Regex> {
    const SIGNS: [&str; 15] = [
        ".*", ".+", r"\.", r"\(", r"\)", r"\[", r"\]", r"\{", r"\}", r"\|", r"\b", r"\s", r"\w",
        r"\d", r"\S",
    ];
    let chars: Vec<char> = query.chars().collect();
    let joined = chars.windows(3).any(|around| {
        let beside = |c: char| !c.is_whitespace() && c != '|';
        around[1] == '|' && beside(around[0]) && beside(around[2])
    });
    if !joined && !SIGNS.iter().any(|sign| query.contains(sign)) {
        return None;
    }
    build_search_matcher(&query.replace(r"\|", "|"), true, case_insensitive)
        .ok()
        .flatten()
        .filter(|pattern| !pattern.is_match(""))
}

impl Workspace {
    pub(super) fn search_files(
        &self,
        query: &str,
        glob: Option<&str>,
        is_regex: bool,
        case_insensitive: bool,
        context_lines: usize,
    ) -> Result<String> {
        ensure!(!query.is_empty(), "Search query cannot be empty");
        // Too much context is a request for the most there is, not an error
        // worth a retry: it is served at the cap, and the result says so.
        let capped = context_lines > MAX_SEARCH_CONTEXT_LINES;
        let context_lines = context_lines.min(MAX_SEARCH_CONTEXT_LINES);
        let matcher = build_search_matcher(query, is_regex, case_insensitive)?;
        let mut found = self.search_pass(query, matcher.as_ref(), glob, context_lines)?;
        // A pattern sent without regex=true finds nothing as text, and that
        // reads as proof the code is not there. Try it as the pattern it is.
        let pattern = (found.matches == 0 && found.files > 0 && !is_regex)
            .then(|| pattern_meant(query, case_insensitive))
            .flatten();
        if let Some(pattern) = &pattern {
            found = self.search_pass(query, Some(pattern), glob, context_lines)?;
        }
        if found.matches == 0 {
            let mut note = match glob {
                Some(glob) if found.files == 0 => self.no_files_note(glob),
                _ => no_matches_note(query, glob, found.files, is_regex, pattern.is_some()),
            };
            if let Some(unread) = unread_note(&found.unread) {
                note.push(' ');
                note.push_str(&unread);
            }
            return Ok(note);
        }
        let mut output = found.output;
        if let Some(unread) = unread_note(&found.unread) {
            output.push_str(&format!("\n[{unread}]"));
        }
        if pattern.is_some() {
            output.push_str(
                "\n[not found as literal text; these lines match it as a regular expression. Set regex=true for a pattern]",
            );
        }
        if capped {
            output.push_str(&format!(
                "\n[context_lines capped at {MAX_SEARCH_CONTEXT_LINES}]"
            ));
        }
        Ok(output)
    }

    /// One pass over the files `glob` names for lines that match `matcher`,
    /// or hold `query` when there is none.
    fn search_pass(
        &self,
        query: &str,
        matcher: Option<&regex::Regex>,
        glob: Option<&str>,
        context_lines: usize,
    ) -> Result<SearchPass> {
        let mut files = 0usize;
        let mut accum = SearchAccum::new(context_lines);
        let mut raw = Vec::new();
        let mut unread = Vec::new();

        for relative in self.walk_files(glob)? {
            files += 1;
            let path = self.root.join(&relative);
            let searched = OpenedTextFile::open(&path, None).and_then(|mut file| {
                search_file(
                    &relative,
                    &mut file,
                    query,
                    matcher,
                    context_lines,
                    &mut raw,
                    &mut accum,
                )
            });
            if searched.is_err() && !is_binary(&path) {
                unread.push(relative.display().to_string());
            }
            if accum.hit_spill_cap {
                accum.all_rows.push(format!(
                    "[capped at {MAX_SEARCH_SPILL_MATCHES} matches; narrow the query or glob]"
                ));
                break;
            }
        }

        let full_joined = accum.all_rows.join("\n");
        if full_joined.len() > SPILL_THRESHOLD_BYTES
            && let Ok(Some(spilled)) = maybe_spill(
                &self.root,
                "search",
                &full_joined,
                SPILL_THRESHOLD_BYTES,
                MAX_SEARCH_OUTPUT,
            )
        {
            return Ok(SearchPass {
                output: spilled.excerpt,
                matches: accum.match_count,
                files,
                unread,
            });
        }

        if accum.match_count > MAX_SEARCH_MATCHES {
            accum.inline_rows.push(format!(
                "[limited to {MAX_SEARCH_MATCHES} matches ({} found); narrow the query or glob]",
                accum.match_count
            ));
        }
        Ok(SearchPass {
            output: truncate(accum.inline_rows.join("\n"), MAX_SEARCH_OUTPUT),
            matches: accum.match_count,
            files,
            unread,
        })
    }
}

/// Whether `path` is a picture, a program or another file nobody expects to
/// search: it has a NUL byte or an image's signature near its start.
fn is_binary(path: &Path) -> bool {
    use std::io::Read as _;
    let Ok((file, _)) = crate::safe_io::open_regular_file_no_follow(path, None, "") else {
        return false;
    };
    let mut head = Vec::new();
    file.take(8192).read_to_end(&mut head).is_ok()
        && (head.contains(&0) || builder_core::domain::image::media_type(&head).is_some())
}

/// Names the files whose text a search could not read to the end, so that
/// finding nothing in them is not taken as proof.
fn unread_note(unread: &[String]) -> Option<String> {
    const NAMED: usize = 5;
    if unread.is_empty() {
        return None;
    }
    let mut names = unread[..unread.len().min(NAMED)].join(", ");
    if unread.len() > NAMED {
        names.push_str(&format!(" and {} more", unread.len() - NAMED));
    }
    Some(format!(
        "Not fully searched, because they are not valid UTF-8 or could not be opened: {names}."
    ))
}

/// Errs when the file could not be read to its end as text; the lines before
/// that were searched.
fn search_file(
    relative: &Path,
    file: &mut OpenedTextFile,
    query: &str,
    matcher: Option<&regex::Regex>,
    context_lines: usize,
    raw: &mut Vec<u8>,
    accum: &mut SearchAccum,
) -> Result<()> {
    let rel_disp = relative.display();
    let mut redactor = redact::LineRedactor::default();
    let mut bytes_read = 0u64;
    let mut line_idx = 0usize;
    let mut before: VecDeque<(usize, String)> = VecDeque::with_capacity(context_lines);
    let mut after_remaining = 0usize;
    let mut prev_emitted: Option<usize> = None;

    let mut emit = |idx: usize, line: &str, is_match: bool, accum: &mut SearchAccum| {
        if prev_emitted.is_some_and(|prev| idx <= prev) {
            return;
        }
        if context_lines > 0
            && let Some(prev) = prev_emitted
            && idx > prev + 1
        {
            accum.all_rows.push("--".to_owned());
            if accum.matches_in_inline < accum.inline_limit {
                accum.inline_rows.push("--".to_owned());
            }
        }
        let clipped = clip_marked(line, 1000, "\n[output truncated]");
        let row = if context_lines == 0 {
            format!("{rel_disp}:{}: {clipped}", idx + 1)
        } else {
            let sep = if is_match { ':' } else { '-' };
            format!("{rel_disp}{sep}{}{sep} {clipped}", idx + 1)
        };
        if accum.matches_in_inline < accum.inline_limit {
            accum.inline_rows.push(row.clone());
            accum.matches_in_inline += 1;
        }
        accum.all_rows.push(row);
        prev_emitted = Some(idx);
    };

    loop {
        let Some(read_line) = file.next_line(raw, &mut bytes_read, None)? else {
            return Ok(());
        };
        let line = read_line.text;
        // Match against what the model may see: a pattern can neither
        // find text inside a redacted secret nor reveal that it exists.
        let shown = redactor.redact_line(&line);
        let is_match = if accum.hit_spill_cap {
            false
        } else {
            match matcher {
                Some(re) => re.is_match(&shown),
                None => shown.contains(query),
            }
        };

        if is_match {
            accum.match_count += 1;
            for (prev_idx, prev_line) in before.drain(..) {
                emit(prev_idx, &prev_line, false, accum);
            }
            emit(line_idx, &shown, true, accum);
            after_remaining = context_lines;
            if accum.match_count >= MAX_SEARCH_SPILL_MATCHES {
                accum.hit_spill_cap = true;
                if after_remaining == 0 {
                    return Ok(());
                }
            }
        } else if after_remaining > 0 {
            emit(line_idx, &shown, false, accum);
            after_remaining -= 1;
            if accum.hit_spill_cap && after_remaining == 0 {
                return Ok(());
            }
        } else if context_lines > 0 {
            if before.len() == context_lines {
                before.pop_front();
            }
            before.push_back((line_idx, shown.into_owned()));
        }
        line_idx += 1;
    }
}

/// The answer of a search that went through `files` files and found nothing:
/// what was looked for and how, so that it is not read as more than it shows.
fn no_matches_note(
    query: &str,
    glob: Option<&str>,
    files: usize,
    is_regex: bool,
    tried_as_regex: bool,
) -> String {
    let mut note = format!(
        "{NO_MATCHES}`{}` as {} in {files} file{}{}. Ignored and hidden files are not searched.",
        clip_marked(query, 200, ELLIPSIS),
        match (is_regex, tried_as_regex) {
            (true, _) => "a regular expression",
            (false, true) => "literal text or as a regular expression",
            (false, false) => "literal text",
        },
        if files == 1 { "" } else { "s" },
        glob.map(|glob| format!(" matching `{}`", clip_marked(glob, 200, ELLIPSIS)))
            .unwrap_or_default(),
    );
    if is_regex && query.contains(r"\|") {
        note.push_str(r" Here \| is a literal |; write | between alternatives.");
    }
    if query.contains('\n') {
        note.push_str(" A search matches within one line, and this query spans several.");
    }
    note
}
