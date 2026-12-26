//! Path normalization, `read_file` header/range parsing, and folded-output
//! formatting for deterministic micro-compaction.

use super::FOLD_MARKER;

const MICRO_COMPACT_FOLD_HEAD_BYTES: usize = 240;
const MICRO_COMPACT_FOLD_TAIL_BYTES: usize = 200;

#[derive(Debug, Clone)]
pub(in crate::agent) struct ReadObservation {
    pub(in crate::agent) msg_idx: usize,
    pub(in crate::agent) raw_path: String,
    pub(in crate::agent) norm_path: String,
    /// First and last line number of the result, when it has numbered lines.
    pub(in crate::agent) returned_range: Option<(usize, usize)>,
}

pub(in crate::agent) fn normalize_tool_path(path: &str) -> String {
    if !path.contains('\\') {
        return path.strip_prefix("./").unwrap_or(path).trim().to_owned();
    }
    let replaced = path.replace('\\', "/");
    replaced
        .strip_prefix("./")
        .unwrap_or(&replaced)
        .trim()
        .to_owned()
}

/// The `Source-SHA256` header line emitted by `read_file`, trusting only line 2
/// (the tool header) and never source content.
pub(in crate::agent) fn parse_source_hash(content: &str) -> Option<&str> {
    content
        .lines()
        .nth(1)
        .and_then(|line| line.strip_prefix("Source-SHA256: "))
}

/// The first and last line number a `read_file` result returned, from its
/// `{number:>5}|source`, `{number:>5}:{4-hex}|source`, or redacted
/// `{number:>5}:----|source` body lines. `None` when it has no numbered line.
pub(in crate::agent) fn parse_returned_line_range(content: &str) -> Option<(usize, usize)> {
    let mut lines = content.lines().filter_map(|line| {
        let (prefix, _) = line.trim_start().split_once('|')?;
        let number = match prefix.split_once(':') {
            Some((num, hash))
                if hash == "----"
                    || ((hash.len() == 4 || hash.len() == 2)
                        && hash.bytes().all(|b| b.is_ascii_hexdigit())) =>
            {
                num
            }
            Some(_) => return None,
            None => prefix,
        };
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        number.parse::<usize>().ok()
    });
    let first = lines.next()?;
    let last = lines.next_back().unwrap_or(first);
    Some((first, last))
}

/// How a model that offers `research` `history_read` gets an original back:
/// the exact call arguments. Without a known message, no tool is promised.
pub(in crate::agent) fn original_pointer(seq: Option<i64>) -> String {
    match seq {
        Some(seq) => format!(
            "the original is returned by the research tool with request {{\"operation\":\"history_read\",\"seq\":{seq},\"offset\":0}}"
        ),
        None => "the original stays in the saved history".to_owned(),
    }
}

/// The tombstone for a collapsed read. It records the lines the read returned.
pub(super) fn superseded_read_tombstone(
    path: &str,
    returned_range: Option<(usize, usize)>,
    seq: Option<i64>,
) -> String {
    let lines = returned_range
        .map(|(first, last)| format!(" (lines {first}-{last})"))
        .unwrap_or_default();
    format!(
        "[superseded read of {path}{lines}; a later read or edit replaced it; {}]",
        original_pointer(seq)
    )
}

pub(super) fn fold_bulky_tool_output(
    content: &str,
    tool_name: Option<&str>,
    seq: Option<i64>,
) -> String {
    let total_lines = content.lines().count();
    let total_bytes = content.len();
    let label = tool_name.unwrap_or("tool");
    let marker = format!(
        "{FOLD_MARKER}{label} output ({total_lines} lines, {total_bytes} bytes); {} ...]\n",
        original_pointer(seq)
    );

    match builder_core::text::head_and_tail(
        content,
        MICRO_COMPACT_FOLD_HEAD_BYTES,
        MICRO_COMPACT_FOLD_TAIL_BYTES,
    ) {
        Some((head, tail)) => format!("{head}{marker}{tail}"),
        None => content.to_owned(),
    }
}
