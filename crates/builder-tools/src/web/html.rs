//! Pure-Rust HTML-to-readable-Markdown extractor and focused section selector.
//!
//! Strips non-content chrome (`<script>`, `<style>`, `<noscript>`, `<svg>`,
//! `<template>`, `<nav>`, `<footer>`, `<header>`, `<aside>`, `<iframe>`),
//! preserves semantic structure (headings, lists, blockquotes, links, inline
//! code, fenced code blocks, tables), and decodes HTML character references.

use url::Url;

/// Extracted document title and readable Markdown body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtractedHtml {
    pub title: Option<String>,
    pub markdown: String,
}

/// Deepest nesting of dropped elements that is tracked. A page is untrusted, and
/// closing a tag searches the stack.
const MAX_IGNORED_DEPTH: usize = 256;

/// The longest character reference that is decoded, without `&` and `;`.
const MAX_ENTITY_BYTES: usize = 12;

/// Convert raw HTML into clean, readable Markdown, resolving relative link
/// `href` values against `base_url` when supplied.
pub fn html_to_markdown(html: &str, base_url: Option<&Url>) -> ExtractedHtml {
    let mut converter = Converter::new(base_url);
    converter.parse(html);
    converter.finish()
}

/// Decode common named and numeric (`&#NNN;`, `&#xHHH;`) HTML entities.
pub fn decode_entities(input: &str) -> String {
    if !input.contains('&') {
        return input.to_owned();
    }
    let mut out = String::with_capacity(input.len());
    let bytes = input.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&'
            && let Some(semi_rel) = bytes[i + 1..]
                .iter()
                .take(MAX_ENTITY_BYTES + 1)
                .position(|b| *b == b';')
            && semi_rel > 0
        {
            let entity = &input[i + 1..i + 1 + semi_rel];
            if let Some(decoded) = decode_entity(entity) {
                out.push_str(&decoded);
                i += semi_rel + 2;
                continue;
            }
        }
        let ch = input[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn decode_entity(entity: &str) -> Option<String> {
    if let Some(hex) = entity
        .strip_prefix("#x")
        .or_else(|| entity.strip_prefix("#X"))
    {
        let code = u32::from_str_radix(hex, 16).ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    if let Some(dec) = entity.strip_prefix('#') {
        let code = dec.parse::<u32>().ok()?;
        return char::from_u32(code).map(|c| c.to_string());
    }
    let mapped = match entity {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => " ",
        "mdash" => "—",
        "ndash" => "–",
        "hellip" => "…",
        "lsquo" | "rsquo" => "'",
        "ldquo" | "rdquo" => "\"",
        "bull" => "•",
        "middot" => "·",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "laquo" => "«",
        "raquo" => "»",
        "rarr" => "→",
        "larr" => "←",
        _ => return None,
    };
    Some(mapped.to_owned())
}

/// Raw-text HTML5 elements whose body must not be parsed for nested `<` tags
/// (JS comparison operators like `i < 10` or quotes like `don't` would
/// otherwise swallow the closing tag).
fn is_raw_text_ignored_tag(tag: &str) -> bool {
    matches!(tag, "script" | "style")
}

/// Find the byte offset immediately after the matching closing tag `</tag...>`
/// (case-insensitive) starting from `slice`, or `slice.len()` if unclosed.
fn skip_raw_text_element(slice: &str, tag: &str) -> usize {
    let bytes = slice.as_bytes();
    let tag_bytes = tag.as_bytes();
    let mut i = 0;
    while i + 2 + tag_bytes.len() <= bytes.len() {
        if bytes[i] == b'<'
            && bytes[i + 1] == b'/'
            && bytes[i + 2..i + 2 + tag_bytes.len()].eq_ignore_ascii_case(tag_bytes)
        {
            let after_name = i + 2 + tag_bytes.len();
            let valid_delim = bytes
                .get(after_name)
                .is_some_and(|&b| b == b'>' || b == b'/' || b.is_ascii_whitespace());
            if valid_delim {
                return match slice[after_name..].find('>') {
                    Some(gt_rel) => after_name + gt_rel + 1,
                    None => bytes.len(),
                };
            }
        }
        i += 1;
    }
    bytes.len()
}

/// Tags whose entire subtree is dropped (scripts, styles, and navigation chrome).
fn is_ignored_tag(tag: &str) -> bool {
    matches!(
        tag,
        "script"
            | "style"
            | "noscript"
            | "svg"
            | "template"
            | "nav"
            | "footer"
            | "header"
            | "aside"
            | "iframe"
            | "object"
            | "canvas"
            | "form"
            | "button"
    )
}

fn is_void_tag(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}

struct ActiveLink {
    href: String,
    text: String,
}

struct Converter<'a> {
    base_url: Option<&'a Url>,
    title: String,
    in_title: bool,
    out: String,
    ignored_stack: Vec<String>,
    pre_depth: usize,
    code_depth: usize,
    blockquote_depth: usize,
    active_link: Option<ActiveLink>,
}

impl<'a> Converter<'a> {
    fn new(base_url: Option<&'a Url>) -> Self {
        Self {
            base_url,
            title: String::new(),
            in_title: false,
            out: String::new(),
            ignored_stack: Vec::new(),
            pre_depth: 0,
            code_depth: 0,
            blockquote_depth: 0,
            active_link: None,
        }
    }

    fn parse(&mut self, html: &str) {
        let bytes = html.as_bytes();
        let mut ends = tag_ends(bytes);
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'<' {
                if html[i..].starts_with("<!--") {
                    i = match html[i + 4..].find("-->") {
                        Some(rel) => i + 4 + rel + 3,
                        None => bytes.len(),
                    };
                    continue;
                }
                while ends.last().is_some_and(|(start, _)| *start < i) {
                    ends.pop();
                }
                if let Some((_, end)) = ends.pop_if(|(start, _)| *start == i) {
                    let raw_tag = &html[i + 1..end];
                    let after_tag = end + 1;
                    if let Some(raw_elem) = self.handle_tag(raw_tag) {
                        i = after_tag + skip_raw_text_element(&html[after_tag..], raw_elem);
                    } else {
                        i = after_tag;
                    }
                    continue;
                }
            }
            // A `<` that opens no tag is text, up to the next one.
            let from = i + usize::from(bytes[i] == b'<');
            let next_lt = html[from..].find('<').map_or(bytes.len(), |rel| from + rel);
            let text = &html[i..next_lt];
            self.handle_text(text);
            i = next_lt;
        }
    }

    /// Process a single tag; returns `Some("script")` or `Some("style")` when
    /// the caller should skip raw-text content until the matching end tag.
    fn handle_tag(&mut self, raw: &str) -> Option<&'static str> {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('!') || trimmed.starts_with('?') {
            return None;
        }
        let closing = trimmed.starts_with('/');
        let body = if closing {
            trimmed[1..].trim_start()
        } else {
            trimmed
        };
        let self_closing = !closing && body.ends_with('/');
        let name_end = body
            .find(|c: char| c.is_ascii_whitespace() || c == '/')
            .unwrap_or(body.len());
        let name = body[..name_end].to_ascii_lowercase();
        let attrs = &body[name_end..];
        if name.is_empty() {
            return None;
        }

        if name == "title" {
            self.in_title = !closing && !self_closing;
            return None;
        }

        // Raw-text elements (`<script>`, `<style>`) must be skipped verbatim
        // even when nested inside another ignored container (e.g. `<header>`).
        if !closing && !self_closing && is_raw_text_ignored_tag(&name) {
            return Some(if name == "script" { "script" } else { "style" });
        }

        if !self.ignored_stack.is_empty() {
            if closing {
                if let Some(pos) = self.ignored_stack.iter().rposition(|t| t == &name) {
                    self.ignored_stack.truncate(pos);
                }
            } else if !self_closing
                && !is_void_tag(&name)
                && is_ignored_tag(&name)
                && self.ignored_stack.len() < MAX_IGNORED_DEPTH
            {
                self.ignored_stack.push(name);
            }
            return None;
        }

        if !closing && is_ignored_tag(&name) {
            if !self_closing && !is_void_tag(&name) {
                self.ignored_stack.push(name);
            }
            return None;
        }

        if closing {
            self.handle_close_tag(&name);
        } else {
            self.handle_open_tag(&name, attrs, self_closing);
        }
        None
    }

    fn handle_open_tag(&mut self, name: &str, attrs: &str, self_closing: bool) {
        match name {
            "h1" => self.start_block("\n\n# "),
            "h2" => self.start_block("\n\n## "),
            "h3" => self.start_block("\n\n### "),
            "h4" => self.start_block("\n\n#### "),
            "h5" => self.start_block("\n\n##### "),
            "h6" => self.start_block("\n\n###### "),
            "p" | "div" | "section" | "article" | "main" | "table" | "ul" | "ol" | "dl" => {
                self.ensure_paragraph_break();
            }
            "br" => self.push_raw("\n"),
            "hr" => self.start_block("\n\n---\n\n"),
            "li" => self.start_block("\n- "),
            "tr" => self.start_block("\n"),
            "td" | "th" => {
                if !self.out.ends_with('\n') && !self.out.is_empty() {
                    self.push_raw(" | ");
                }
            }
            "blockquote" => {
                self.blockquote_depth += 1;
                self.start_block("\n\n> ");
            }
            "pre" => {
                self.pre_depth += 1;
                if self.pre_depth == 1 {
                    self.start_block("\n\n```\n");
                }
            }
            "code" => {
                self.code_depth += 1;
                if self.pre_depth == 0 && self.code_depth == 1 {
                    self.push_raw("`");
                }
            }
            "a" if !self_closing => {
                if let Some(href) = extract_attr(attrs, "href")
                    && let Some(resolved) = resolve_safe_href(&href, self.base_url)
                {
                    self.active_link = Some(ActiveLink {
                        href: resolved,
                        text: String::new(),
                    });
                }
            }
            _ => {}
        }
    }

    fn handle_close_tag(&mut self, name: &str) {
        match name {
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" | "p" | "div" | "section" | "article"
            | "main" | "table" | "ul" | "ol" | "dl" => {
                self.ensure_paragraph_break();
            }
            "li" | "tr" => {
                if !self.out.ends_with('\n') {
                    self.push_raw("\n");
                }
            }
            "blockquote" => {
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                self.ensure_paragraph_break();
            }
            "pre" => {
                if self.pre_depth == 1 {
                    if !self.out.ends_with('\n') {
                        self.out.push('\n');
                    }
                    self.out.push_str("```\n\n");
                }
                self.pre_depth = self.pre_depth.saturating_sub(1);
            }
            "code" => {
                if self.pre_depth == 0 && self.code_depth == 1 {
                    self.push_raw("`");
                }
                self.code_depth = self.code_depth.saturating_sub(1);
            }
            "a" => {
                if let Some(link) = self.active_link.take() {
                    let label = collapse_whitespace(&link.text);
                    if !label.is_empty() {
                        if label == link.href {
                            self.out.push_str(&link.href);
                        } else {
                            self.out.push_str(&format!("[{label}]({})", link.href));
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn handle_text(&mut self, raw: &str) {
        if self.in_title {
            self.title.push_str(&decode_entities(raw));
            return;
        }
        if !self.ignored_stack.is_empty() {
            return;
        }
        let decoded = decode_entities(raw);
        if self.pre_depth > 0 {
            self.push_raw(&decoded);
            return;
        }
        let collapsed = collapse_inline_whitespace(&decoded);
        if collapsed.is_empty() {
            return;
        }
        if let Some(link) = self.active_link.as_mut() {
            if !link.text.is_empty()
                && !link.text.ends_with(' ')
                && !collapsed.starts_with(' ')
                && !collapsed.starts_with([',', '.', ';', ':', '!', '?', ')'])
            {
                link.text.push(' ');
            }
            link.text.push_str(&collapsed);
            return;
        }
        if collapsed == " " {
            if !self.out.is_empty()
                && !self.out.ends_with([' ', '\n', '(', '[', '`'])
                && !self.out.ends_with("> ")
            {
                self.out.push(' ');
            }
            return;
        }
        let to_push = if self.out.ends_with(['\n', ' ']) {
            collapsed.trim_start()
        } else {
            collapsed.as_str()
        };
        if self.blockquote_depth > 0 && self.out.ends_with('\n') && !self.out.ends_with("\n\n") {
            self.out.push_str("> ");
        }
        self.out.push_str(to_push);
    }

    fn start_block(&mut self, prefix: &str) {
        if self.active_link.is_some() {
            return;
        }
        if self.out.is_empty() {
            self.out.push_str(prefix.trim_start_matches('\n'));
        } else {
            self.out.push_str(prefix);
        }
    }

    fn ensure_paragraph_break(&mut self) {
        if self.active_link.is_some() || self.out.is_empty() {
            return;
        }
        if !self.out.ends_with("\n\n") {
            if self.out.ends_with('\n') {
                self.out.push('\n');
            } else {
                self.out.push_str("\n\n");
            }
        }
    }

    fn push_raw(&mut self, s: &str) {
        if let Some(link) = self.active_link.as_mut() {
            link.text.push_str(s);
        } else {
            self.out.push_str(s);
        }
    }

    fn finish(self) -> ExtractedHtml {
        let title = collapse_whitespace(&self.title);
        let title = (!title.is_empty()).then_some(title);
        let markdown = normalize_markdown(&self.out);
        ExtractedHtml { title, markdown }
    }
}

/// Whether `<` followed by this byte opens a tag; in `5 < 6` it is text.
fn opens_tag(next: u8) -> bool {
    next.is_ascii_alphabetic() || matches!(next, b'/' | b'!' | b'?')
}

/// Where the tag that each `<` opens ends: `(start, end)` pairs in descending
/// order of `start`, `end` being the first `>` outside quotes. A `<` with none
/// is left out. Found in one pass from the end: scanning ahead from every `<`
/// takes quadratic time on a page made of unclosed tags.
fn tag_ends(html: &[u8]) -> Vec<(usize, usize)> {
    let mut ends = Vec::new();
    // The end of a tag read from here on: outside quotes, in `"`, and in `'`.
    let (mut outside, mut in_double, mut in_single) = (None, None, None);
    for (at, byte) in html.iter().enumerate().rev() {
        match byte {
            b'"' => std::mem::swap(&mut outside, &mut in_double),
            b'\'' => std::mem::swap(&mut outside, &mut in_single),
            b'>' => outside = Some(at),
            b'<' if html.get(at + 1).is_some_and(|next| opens_tag(*next)) => {
                ends.extend(outside.map(|end| (at, end)));
            }
            _ => {}
        }
    }
    ends
}

/// Extract an HTML attribute value (quoted or unquoted) case-insensitively.
pub(crate) fn extract_attr(attrs: &str, name: &str) -> Option<String> {
    let bytes = attrs.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && !bytes[i].is_ascii_whitespace()
            && bytes[i] != b'='
            && bytes[i] != b'/'
        {
            i += 1;
        }
        let key = &attrs[key_start..i];
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let value = if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let q = bytes[i];
                i += 1;
                let val_start = i;
                while i < bytes.len() && bytes[i] != q {
                    i += 1;
                }
                let val = &attrs[val_start..i];
                if i < bytes.len() {
                    i += 1;
                }
                Some(val)
            } else {
                let val_start = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                Some(&attrs[val_start..i])
            }
        } else {
            None
        };
        if key.eq_ignore_ascii_case(name) {
            return value.map(decode_entities);
        }
    }
    None
}

fn resolve_safe_href(raw: &str, base_url: Option<&Url>) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('#') {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("javascript:")
        || lower.starts_with("data:")
        || lower.starts_with("vbscript:")
        || lower.starts_with("mailto:")
    {
        return None;
    }
    if let Ok(abs) = Url::parse(trimmed) {
        return matches!(abs.scheme(), "http" | "https").then(|| abs.to_string());
    }
    if let Some(base) = base_url
        && let Ok(joined) = base.join(trimmed)
        && matches!(joined.scheme(), "http" | "https")
    {
        return Some(joined.to_string());
    }
    None
}

fn collapse_inline_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

pub(crate) fn collapse_whitespace(input: &str) -> String {
    collapse_inline_whitespace(input).trim().to_owned()
}

fn normalize_markdown(raw: &str) -> String {
    let mut lines: Vec<&str> = Vec::new();
    let mut blank_run = 0usize;
    let mut in_fence = false;
    for line in raw.lines() {
        let trimmed = if in_fence { line } else { line.trim_end() };
        if trimmed.trim_start().starts_with("```") {
            in_fence = !in_fence;
            blank_run = 0;
            lines.push(trimmed);
            continue;
        }
        if !in_fence && trimmed.trim().is_empty() {
            blank_run += 1;
            if blank_run <= 1 && !lines.is_empty() {
                lines.push("");
            }
        } else {
            blank_run = 0;
            lines.push(trimmed);
        }
    }
    while lines.last().is_some_and(|l| l.is_empty()) {
        lines.pop();
    }
    lines.join("\n")
}

/// Extract sections of `markdown` most relevant to `focus` (bounded by
/// `max_bytes`). Preserves original section order and falls back to the
/// opening excerpt if no focus terms match.
pub fn extract_focused_sections(markdown: &str, focus: &str, max_bytes: usize) -> String {
    let terms: Vec<String> = focus
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .map(str::to_ascii_lowercase)
        .filter(|t| t.len() >= 2)
        .collect();
    if terms.is_empty() || markdown.len() <= max_bytes {
        return markdown.to_owned();
    }

    let sections = split_sections(markdown);
    let mut scored: Vec<(usize, usize, &str)> = sections
        .iter()
        .enumerate()
        .map(|(idx, section)| {
            let lower = section.to_ascii_lowercase();
            let first_line = lower.lines().next().unwrap_or("");
            let mut score = 0usize;
            for term in &terms {
                let hits = lower.matches(term.as_str()).count();
                if hits > 0 {
                    score += hits.min(6) + 3;
                    if first_line.contains(term.as_str()) {
                        score += 5;
                    }
                }
            }
            (idx, score, *section)
        })
        .filter(|(_, score, _)| *score > 0)
        .collect();

    if scored.is_empty() {
        let (head, _) = builder_core::text::clip(markdown, max_bytes);
        return format!("[Focus `{focus}` matched 0 sections; showing opening excerpt]\n\n{head}");
    }

    scored.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut selected: Vec<(usize, &str)> = Vec::new();
    let mut used = 0usize;
    for (idx, _, section) in scored {
        let needed = section.len() + 2;
        if !selected.is_empty() && used + needed > max_bytes {
            continue;
        }
        selected.push((idx, section));
        used += needed;
        if used >= max_bytes {
            break;
        }
    }
    selected.sort_by_key(|(idx, _)| *idx);

    let mut out = format!(
        "[Focused on `{focus}` — showing {} of {} sections]\n\n",
        selected.len(),
        sections.len()
    );
    for (i, (_, section)) in selected.into_iter().enumerate() {
        if i > 0 {
            out.push_str("\n\n");
        }
        out.push_str(section);
    }
    out
}

fn split_sections(markdown: &str) -> Vec<&str> {
    let mut sections = Vec::new();
    let mut start = 0usize;
    let mut offset = 0usize;
    for line in markdown.split_inclusive('\n') {
        let is_heading = line.starts_with('#') && offset > start;
        if is_heading {
            let chunk = markdown[start..offset].trim();
            if !chunk.is_empty() {
                sections.push(chunk);
            }
            start = offset;
        }
        offset += line.len();
    }
    let tail = markdown[start..].trim();
    if !tail.is_empty() {
        sections.push(tail);
    }
    // If the document has no headings and is one big section, split by paragraph.
    if sections.len() <= 1 && markdown.contains("\n\n") {
        return markdown
            .split("\n\n")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
    }
    sections
}
