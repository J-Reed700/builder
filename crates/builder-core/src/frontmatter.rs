//! Shared YAML frontmatter parser used across skills, custom commands,
//! custom subagents, and workspace instruction rule files.
//!
//! Supports:
//! - Optional UTF-8 BOM (`\u{feff}`) and CRLF normalization
//! - `---` opening delimiter and `---` or `...` closing delimiter
//! - Required or optional frontmatter
//! - Scalars (unquoted with trailing ` #` comments, double-quoted with
//!   `\n`/`\t`/`\"`/`\\`, single-quoted with `''`)
//! - Folded (`>`, `>-`, `>+`) and literal (`|`, `|-`, `|+`) block scalars
//! - Inline (`[a, "b", 'c']`) and block (`- item`) lists
//! - Strict validation of known keys while ignoring unknown keys (and any
//!   indented or `- ` blocks beneath them) for forward compatibility.

use crate::text::{ELLIPSIS, clip_marked};
use anyhow::{Context, Result, bail, ensure};
use std::collections::BTreeMap;

/// A parsed frontmatter field value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrontmatterValue {
    Scalar(String),
    List(Vec<String>),
}

impl FrontmatterValue {
    /// Return the scalar text if this value is a scalar, or join a single-item
    /// list when callers expect text.
    pub fn as_scalar(&self) -> Option<&str> {
        match self {
            Self::Scalar(s) => Some(s.as_str()),
            Self::List(_) => None,
        }
    }

    /// Return the value as a list of strings (a scalar becomes a 1-element list
    /// if non-empty).
    pub fn into_list(self) -> Vec<String> {
        match self {
            Self::List(items) => items,
            Self::Scalar(s) if s.is_empty() => Vec::new(),
            Self::Scalar(s) => vec![s],
        }
    }
}

/// Output of parsing a Markdown document with YAML frontmatter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedDocument {
    /// Whether a frontmatter block was present.
    pub has_frontmatter: bool,
    /// Parsed known keys (or all keys when no filter is specified).
    pub fields: BTreeMap<String, FrontmatterValue>,
    /// Markdown body following the closing frontmatter delimiter (or full
    /// normalized text when frontmatter is absent).
    pub body: String,
}

impl ParsedDocument {
    /// Look up a non-empty scalar field by any of the given alias key names.
    pub fn scalar(&self, keys: &[&str]) -> Option<&str> {
        for &key in keys {
            if let Some(FrontmatterValue::Scalar(val)) = self.fields.get(key)
                && !val.is_empty()
            {
                return Some(val.as_str());
            }
        }
        None
    }

    /// Look up a list field (or scalar coerced to a single-element list) by any
    /// of the given alias key names.
    pub fn list(&self, keys: &[&str]) -> Option<Vec<String>> {
        for &key in keys {
            if let Some(val) = self.fields.get(key) {
                return Some(val.clone().into_list());
            }
        }
        None
    }
}

/// Configuration for [`parse_document`].
#[derive(Debug, Clone, Copy)]
pub struct ParseOptions<'a> {
    /// Require the document to begin with `---`.
    pub required: bool,
    /// Top-level keys that are parsed strictly. Keys not in this list are
    /// skipped along with any indented/list continuation lines beneath them.
    /// When empty, every top-level key is parsed strictly.
    pub known_keys: &'a [&'a str],
    /// Keys whose empty value opens a block list (`- item`) and whose inline
    /// `[a, b]` value is parsed as a list.
    pub list_keys: &'a [&'a str],
    /// Reject unexpected indented lines when no key is open.
    pub reject_stray_indented: bool,
    /// Skip a line that is not `key: value` instead of rejecting the file.
    pub skip_unkeyed_lines: bool,
    /// Reject empty items inside inline or block lists.
    pub reject_empty_list_items: bool,
    /// Label used in error messages (e.g. `"SKILL.md"`, `"command file"`).
    pub label: &'a str,
}

/// Parse a Markdown document with optional or required YAML frontmatter.
pub fn parse_document(raw: &str, opts: &ParseOptions<'_>) -> Result<ParsedDocument> {
    let text = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let normalized = text.replace("\r\n", "\n");

    let mut lines = normalized.split('\n');
    let Some(first) = lines.next() else {
        if opts.required {
            bail!("Empty {}", opts.label);
        }
        return Ok(ParsedDocument {
            has_frontmatter: false,
            fields: BTreeMap::new(),
            body: String::new(),
        });
    };

    if first.trim() != "---" {
        ensure!(
            !opts.required,
            "{} must begin with YAML frontmatter delimited by '---'",
            opts.label
        );
        return Ok(ParsedDocument {
            has_frontmatter: false,
            fields: BTreeMap::new(),
            body: normalized,
        });
    }

    let mut fm_lines = Vec::new();
    let mut closed = false;
    for line in lines.by_ref() {
        let trimmed = line.trim();
        if trimmed == "---" || trimmed == "..." {
            closed = true;
            break;
        }
        fm_lines.push(line);
    }
    ensure!(
        closed,
        "Unterminated YAML frontmatter in {} (missing closing '---')",
        opts.label
    );

    let body = lines.collect::<Vec<_>>().join("\n");
    let fields = parse_frontmatter_lines(&fm_lines, opts)?;
    Ok(ParsedDocument {
        has_frontmatter: true,
        fields,
        body,
    })
}

fn is_block_scalar_indicator(val: &str) -> bool {
    let Some(rest) = val.strip_prefix(['>', '|']) else {
        return false;
    };
    rest.chars().all(|c| matches!(c, '+' | '-' | '0'..='9'))
}

fn parse_frontmatter_lines(
    lines: &[&str],
    opts: &ParseOptions<'_>,
) -> Result<BTreeMap<String, FrontmatterValue>> {
    let mut fields = BTreeMap::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }
        if line.starts_with([' ', '\t']) {
            if opts.reject_stray_indented {
                bail!("Unexpected indented line in YAML frontmatter: {trimmed}");
            }
            i += 1;
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once(':') else {
            if opts.skip_unkeyed_lines {
                i += 1;
                continue;
            }
            bail!(
                "Invalid YAML frontmatter line: '{}'",
                clip_marked(trimmed, 80, ELLIPSIS)
            );
        };
        let key = raw_key.trim();
        ensure!(!key.is_empty(), "Empty key in YAML frontmatter");
        let val = raw_val.trim();
        i += 1;

        let is_known = opts.known_keys.is_empty() || opts.known_keys.contains(&key);
        if !is_known {
            skip_ignored_block(lines, &mut i);
            continue;
        }

        let is_list_key = opts.list_keys.contains(&key);
        if is_list_key {
            let items = if val.is_empty() {
                collect_block_list(lines, &mut i, opts.reject_empty_list_items)?
            } else if val.starts_with('[') {
                parse_inline_list(val, opts.reject_empty_list_items)?
            } else {
                parse_comma_separated_items(val, opts.reject_empty_list_items, true)?
            };
            fields.insert(key.to_owned(), FrontmatterValue::List(items));
        } else if is_block_scalar_indicator(val) {
            let folded = val.starts_with('>');
            let block = collect_indented_block(lines, &mut i, folded);
            fields.insert(key.to_owned(), FrontmatterValue::Scalar(block));
        } else if !val.is_empty() {
            // `"<path>" [options]` only starts with a quote: it is plain text.
            let parsed = if is_partly_quoted(val) {
                val.to_owned()
            } else {
                parse_yaml_scalar(val)?
            };
            fields.insert(key.to_owned(), FrontmatterValue::Scalar(parsed));
        }
    }

    Ok(fields)
}

fn skip_ignored_block(lines: &[&str], idx: &mut usize) {
    while *idx < lines.len() {
        let next = lines[*idx];
        let trimmed = next.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('#')
            || next.starts_with([' ', '\t'])
            || trimmed.starts_with("- ")
            || trimmed == "-"
        {
            *idx += 1;
        } else {
            break;
        }
    }
}

fn collect_indented_block(lines: &[&str], idx: &mut usize, folded: bool) -> String {
    let mut collected = Vec::new();
    let mut base_indent: Option<usize> = None;

    while *idx < lines.len() {
        let line = lines[*idx];
        if line.trim().is_empty() {
            collected.push(String::new());
            *idx += 1;
            continue;
        }
        let indent = line
            .bytes()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count();
        if indent == 0 {
            break;
        }
        let strip = *base_indent.get_or_insert(indent);
        let stripped = &line[indent.min(strip)..];
        collected.push(stripped.to_owned());
        *idx += 1;
    }

    while collected.last().is_some_and(String::is_empty) {
        collected.pop();
    }

    if folded {
        collected
            .into_iter()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        collected.join("\n")
    }
}

fn collect_block_list(lines: &[&str], idx: &mut usize, reject_empty: bool) -> Result<Vec<String>> {
    let mut items = Vec::new();
    while *idx < lines.len() {
        let line = lines[*idx];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            *idx += 1;
            continue;
        }
        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| (trimmed == "-").then_some(""))
            .or_else(|| {
                trimmed
                    .strip_prefix('-')
                    .filter(|r| !r.starts_with('-'))
                    .filter(|_| !reject_empty)
            })
        {
            let item = parse_yaml_scalar(rest.trim())?;
            if item.is_empty() {
                if reject_empty {
                    bail!("Empty list entry in YAML frontmatter");
                }
            } else {
                items.push(item);
            }
            *idx += 1;
        } else if line.starts_with([' ', '\t']) {
            if reject_empty {
                bail!("Expected a `- item` entry in YAML block list: {trimmed}");
            }
            *idx += 1;
        } else {
            break;
        }
    }
    Ok(items)
}

/// Whether `val` opens with a quoted part and goes on after it.
fn is_partly_quoted(val: &str) -> bool {
    ['"', '\''].into_iter().any(|quote| {
        val.strip_prefix(quote)
            .is_some_and(|rest| rest.contains(quote) && !rest.ends_with(quote))
    })
}

/// Parse an inline YAML list such as `["a", 'b', c]`.
pub fn parse_inline_list(raw: &str, reject_empty: bool) -> Result<Vec<String>> {
    // A comment may follow the list.
    let list = raw.find("] #").map_or(raw, |end| &raw[..=end]);
    let inner = list
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .context("Unclosed inline YAML list in frontmatter")?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    parse_comma_separated_items(inner, reject_empty, false)
}

/// Split a comma-separated list of YAML scalars while respecting single/double
/// quotes (and, when `respect_braces` is true, `{a,b}` glob brace expansions).
pub fn parse_comma_separated_items(
    inner: &str,
    reject_empty: bool,
    respect_braces: bool,
) -> Result<Vec<String>> {
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;
    let mut brace_depth = 0usize;

    for ch in inner.chars() {
        if let Some(q) = quote {
            if escape {
                current.push(ch);
                escape = false;
            } else if ch == '\\' && q == '"' {
                current.push(ch);
                escape = true;
            } else if ch == q {
                quote = None;
                current.push(ch);
            } else {
                current.push(ch);
            }
            continue;
        }
        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '{' if respect_braces => {
                brace_depth += 1;
                current.push(ch);
            }
            '}' if respect_braces => {
                brace_depth = brace_depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if brace_depth == 0 => {
                let parsed = parse_yaml_scalar(current.trim())?;
                if parsed.is_empty() {
                    if reject_empty {
                        bail!("Empty item in inline YAML list");
                    }
                } else {
                    items.push(parsed);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    ensure!(quote.is_none(), "Unclosed quote in inline YAML list");
    if !current.trim().is_empty() {
        let parsed = parse_yaml_scalar(current.trim())?;
        if parsed.is_empty() {
            if reject_empty {
                bail!("Empty item in inline YAML list");
            }
        } else {
            items.push(parsed);
        }
    } else if reject_empty && items.is_empty() {
        bail!("Empty item in inline YAML list");
    }
    Ok(items)
}

/// Parse a single YAML scalar value (quoted or unquoted).
pub fn parse_yaml_scalar(raw: &str) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if let Some(rest) = trimmed.strip_prefix('"') {
        let inner = rest
            .strip_suffix('"')
            .context("Unclosed double-quoted string in YAML frontmatter")?;
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => bail!("Trailing backslash in double-quoted YAML string"),
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        let inner = rest
            .strip_suffix('\'')
            .context("Unclosed single-quoted string in YAML frontmatter")?;
        return Ok(inner.replace("''", "'"));
    }
    // Strip trailing inline comment on unquoted scalars (e.g. `src/*.rs # rust`).
    let without_comment = trimmed
        .split_once(" #")
        .map_or(trimmed, |(before, _)| before.trim_end());
    Ok(without_comment.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_bom_crlf_block_scalars_lists_and_ignores_unknown_keys() {
        let raw = "\u{feff}---\r\n\
            name: \"my-skill\"\r\n\
            description: >-\r\n  First line\r\n  second line\r\n\
            unknown: \"unclosed quote is ignored\r\n\
            nested:\r\n  child: 1\r\n\
            tags: [rust, 'tools', \"a, b\"]\r\n\
            globs:\r\n  - \"src/**/*.rs\"\r\n  - Cargo.toml # comment\r\n\
            ...\r\nBody text.\r\n";
        let doc = parse_document(
            raw,
            &ParseOptions {
                required: true,
                known_keys: &["name", "description", "tags", "globs"],
                list_keys: &["tags", "globs"],
                reject_stray_indented: true,
                skip_unkeyed_lines: false,
                reject_empty_list_items: true,
                label: "SKILL.md",
            },
        )
        .unwrap();
        assert!(doc.has_frontmatter);
        assert_eq!(doc.scalar(&["name"]), Some("my-skill"));
        assert_eq!(doc.scalar(&["description"]), Some("First line second line"));
        assert_eq!(doc.list(&["tags"]).unwrap(), vec!["rust", "tools", "a, b"]);
        assert_eq!(
            doc.list(&["globs"]).unwrap(),
            vec!["src/**/*.rs", "Cargo.toml"]
        );
        assert_eq!(doc.body, "Body text.\n");
    }

    #[test]
    fn enforces_required_and_strict_errors() {
        let opts = ParseOptions {
            required: true,
            known_keys: &["name", "globs"],
            list_keys: &["globs"],
            reject_stray_indented: true,
            skip_unkeyed_lines: false,
            reject_empty_list_items: true,
            label: "doc",
        };
        assert!(parse_document("no frontmatter", &opts).is_err());
        assert!(parse_document("---\nname: x\n", &opts).is_err());
        assert!(parse_document("---\nglobs: [\"a\"\n---\n", &opts).is_err());
        assert!(parse_document("---\nname: \"unclosed\n---\n", &opts).is_err());
    }

    #[test]
    fn parses_comma_separated_quoted_list_scalars_and_preserves_glob_braces() {
        let opts = ParseOptions {
            required: false,
            known_keys: &["tools", "globs"],
            list_keys: &["tools", "globs"],
            reject_stray_indented: false,
            skip_unkeyed_lines: false,
            reject_empty_list_items: false,
            label: "doc",
        };
        let both_quoted =
            parse_document("---\ntools: \"read_file\", \"search\"\n---\nBody", &opts).unwrap();
        assert_eq!(
            both_quoted.list(&["tools"]).unwrap(),
            vec!["read_file", "search"]
        );

        let mixed = parse_document("---\ntools: \"read_file\", search\n---\nBody", &opts).unwrap();
        assert_eq!(mixed.list(&["tools"]).unwrap(), vec!["read_file", "search"]);

        let braced =
            parse_document("---\nglobs: src/{a,b}.rs, Cargo.toml\n---\nBody", &opts).unwrap();
        assert_eq!(
            braced.list(&["globs"]).unwrap(),
            vec!["src/{a,b}.rs", "Cargo.toml"]
        );
    }

    #[test]
    fn hints_that_only_start_quoted_and_lists_with_a_comment_are_read() {
        let opts = ParseOptions {
            required: false,
            known_keys: &["hint", "globs"],
            list_keys: &["globs"],
            reject_stray_indented: false,
            skip_unkeyed_lines: true,
            reject_empty_list_items: false,
            label: "command file",
        };
        let doc = parse_document(
            "---\nhint: \"<path>\" [opts]\nnot a key\nglobs: [a, b] # note\n---\nbody",
            &opts,
        )
        .unwrap();
        assert_eq!(doc.scalar(&["hint"]), Some("\"<path>\" [opts]"));
        assert_eq!(doc.list(&["globs"]).unwrap(), ["a", "b"]);
        let strict = ParseOptions {
            skip_unkeyed_lines: false,
            ..opts
        };
        assert!(parse_document("---\nnot a key\n---\n", &strict).is_err());
    }

    #[test]
    fn malformed_values_are_rejected_with_the_reason() {
        let strict = ParseOptions {
            required: true,
            known_keys: &["name", "tools"],
            list_keys: &["tools"],
            reject_stray_indented: true,
            skip_unkeyed_lines: false,
            reject_empty_list_items: true,
            label: "test file",
        };
        for (front, reason) in [
            ("  stray: 1", "Unexpected indented line"),
            ("no colon here", "Invalid YAML frontmatter line"),
            (": value", "Empty key"),
            ("name: \"open", "Unclosed double-quoted"),
            ("name: 'open", "Unclosed single-quoted"),
            ("name: \"end\\\"", "Trailing backslash"),
            ("tools: [a", "Unclosed inline YAML list"),
            ("tools: [a, 'b]", "Unclosed quote"),
            ("tools: [a, , b]", "Empty item"),
            ("tools: [a, '']", "Empty item"),
            ("tools: [,]", "Empty item"),
            ("tools:\n  -", "Empty list entry"),
            ("tools:\n  nested: 1", "Expected a `- item` entry"),
        ] {
            let error = parse_document(&format!("---\n{front}\n---\nbody"), &strict)
                .expect_err(front)
                .to_string();
            assert!(error.contains(reason), "{front:?}: {error}");
        }
        for (raw, reason) in [
            ("no frontmatter", "must begin with YAML frontmatter"),
            ("---\nname: x", "Unterminated"),
        ] {
            let error = parse_document(raw, &strict).expect_err(raw).to_string();
            assert!(error.contains(reason), "{raw:?}: {error}");
        }
    }

    #[test]
    fn lenient_parsing_skips_what_strict_parsing_rejects() {
        let lenient = ParseOptions {
            required: false,
            known_keys: &["name", "note", "tools", "paths"],
            list_keys: &["tools", "paths"],
            reject_stray_indented: false,
            skip_unkeyed_lines: true,
            reject_empty_list_items: false,
            label: "test file",
        };
        let raw = "---\n  stray: 1\nno colon here\nother:\n  - skipped\n\
                   name: \"a\\tb\\n\\\\\\\"\\q\"\n\
                   note: |\n  one\n\n    two\n\n\
                   tools:\n  # comment\n  - a\n  -\n  nested\n  -b\n\
                   paths: src/*.{rs,ts}, '', \"x\\\"y\",\n---\nbody";
        let doc = parse_document(raw, &lenient).unwrap();
        assert_eq!(doc.scalar(&["title", "name"]), Some("a\tb\n\\\"\\q"));
        assert_eq!(doc.fields["note"].as_scalar(), Some("one\n\n  two"));
        assert_eq!(doc.fields["tools"].as_scalar(), None);
        assert_eq!(doc.list(&["tools"]).unwrap(), ["a", "b"]);
        assert_eq!(doc.list(&["paths"]).unwrap(), ["src/*.{rs,ts}", "x\"y"]);
        assert_eq!(doc.list(&["name"]).unwrap().len(), 1);
        assert_eq!(doc.scalar(&["missing"]), None);
        assert_eq!(doc.list(&["missing"]), None);
        assert!(
            FrontmatterValue::Scalar(String::new())
                .into_list()
                .is_empty()
        );
        assert_eq!(doc.body, "body");

        let plain = parse_document("just text", &lenient).unwrap();
        assert!(!plain.has_frontmatter);
        assert_eq!(plain.body, "just text");
    }
}
