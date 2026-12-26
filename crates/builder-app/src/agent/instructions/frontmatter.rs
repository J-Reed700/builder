//! YAML frontmatter parser for `.builder/rules/*.md` files.
use anyhow::{Context, Result, bail, ensure};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRule {
    pub globs: Vec<String>,
    pub always_apply: bool,
    pub description: Option<String>,
    pub body: String,
}

/// Parse the YAML frontmatter of a `.builder/rules/*.md` file.
///
/// Supported keys:
/// - `globs` or `paths`: inline array (`["a", "b"]`), block list (`- item`), or scalar string
/// - `always_apply` or `alwaysApply`: boolean (`true` / `false`)
/// - `description`: string, including `>` and `|` block scalars
///
/// Any other key is ignored whatever its value (list, mapping, folded or
/// block scalar), so rule files written for other tools still load. Malformed
/// values of the supported keys are errors.
pub fn parse_rule_frontmatter(raw: &str) -> Result<ParsedRule> {
    /// Where an indented line or `- item` belongs.
    enum Open {
        Nothing,
        Globs,
        /// A `>` or `|` block scalar and whether lines join with spaces.
        Description {
            folded: bool,
            lines: Vec<String>,
        },
        Ignored,
    }

    let normalized = raw.replace("\r\n", "\n");
    let Some(rest) = normalized
        .strip_prefix("---\n")
        .or_else(|| (normalized == "---").then_some(""))
    else {
        return Ok(ParsedRule {
            globs: Vec::new(),
            always_apply: false,
            description: None,
            body: normalized.trim().to_owned(),
        });
    };

    let mut lines = rest.lines();
    let mut frontmatter_lines = Vec::new();
    let mut found_closing = false;
    for line in &mut lines {
        if line.trim() == "---" {
            found_closing = true;
            break;
        }
        frontmatter_lines.push(line);
    }
    ensure!(found_closing, "Unclosed YAML frontmatter in rule file");
    let body_lines: Vec<&str> = lines.collect();

    let mut globs = Vec::new();
    let mut always_apply = false;
    let mut description = None;
    let mut open = Open::Nothing;
    let finish = |open: &mut Open, description: &mut Option<String>| {
        if let Open::Description { folded, lines } = std::mem::replace(open, Open::Nothing) {
            *description = Some(lines.join(if folded { " " } else { "\n" }));
        }
    };

    for raw_line in frontmatter_lines {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let indented = raw_line.starts_with([' ', '\t']);
        if indented || trimmed.starts_with("- ") || trimmed == "-" {
            match &mut open {
                Open::Globs => {
                    let item = trimmed
                        .strip_prefix("- ")
                        .context("Expected a `- item` entry under globs/paths")?;
                    let value = parse_yaml_scalar(item.trim())?;
                    ensure!(!value.is_empty(), "Empty glob entry in rule frontmatter");
                    globs.push(value);
                }
                Open::Description { lines, .. } => lines.push(trimmed.to_owned()),
                Open::Ignored => {}
                Open::Nothing => bail!("Unexpected indented line in YAML frontmatter: {trimmed}"),
            }
            continue;
        }

        finish(&mut open, &mut description);
        let Some((key, value)) = trimmed.split_once(':') else {
            bail!("Invalid YAML frontmatter line: {trimmed}");
        };
        let (key, value) = (key.trim(), value.trim());
        ensure!(!key.is_empty(), "Empty key in YAML frontmatter");

        match key {
            "globs" | "paths" => {
                if value.is_empty() {
                    open = Open::Globs;
                } else if value.starts_with('[') {
                    globs.extend(parse_inline_yaml_list(value)?);
                } else {
                    let single = parse_yaml_scalar(value)?;
                    ensure!(!single.is_empty(), "Empty glob value in rule frontmatter");
                    globs.push(single);
                }
            }
            "always_apply" | "alwaysApply" => {
                always_apply = match value.to_ascii_lowercase().as_str() {
                    "true" => true,
                    "false" => false,
                    _ => bail!("Invalid boolean for {key}: {value}"),
                };
            }
            "description" => {
                let block = value.trim_start_matches(['>', '|']);
                if !value.is_empty() && block.chars().all(|c| matches!(c, '+' | '-' | '0'..='9')) {
                    open = Open::Description {
                        folded: value.starts_with('>'),
                        lines: Vec::new(),
                    };
                } else {
                    description = Some(parse_yaml_scalar(value)?);
                }
            }
            _ => open = Open::Ignored,
        }
    }
    finish(&mut open, &mut description);

    Ok(ParsedRule {
        globs,
        always_apply,
        description,
        body: body_lines.join("\n").trim().to_owned(),
    })
}

fn parse_inline_yaml_list(raw: &str) -> Result<Vec<String>> {
    let inner = raw
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .context("Unclosed inline YAML list in rule frontmatter")?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }
    let mut items = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut escape = false;

    for ch in inner.chars() {
        if let Some(q) = quote {
            if escape {
                current.push(ch);
                escape = false;
            } else if ch == '\\' && q == '"' {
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
            ',' => {
                let parsed = parse_yaml_scalar(current.trim())?;
                ensure!(!parsed.is_empty(), "Empty item in inline YAML list");
                items.push(parsed);
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    ensure!(quote.is_none(), "Unclosed quote in inline YAML list");
    if !current.trim().is_empty() {
        let parsed = parse_yaml_scalar(current.trim())?;
        ensure!(!parsed.is_empty(), "Empty item in inline YAML list");
        items.push(parsed);
    }
    Ok(items)
}

fn parse_yaml_scalar(raw: &str) -> Result<String> {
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
    fn frontmatter_parser_handles_inline_block_scalar_and_strict_errors() {
        let block = "---\ndescription: Rust rules\nglobs:\n  - \"src/**/*.rs\"\n  - 'crates/**/*.rs'\n---\nUse Result everywhere.\n";
        let parsed = parse_rule_frontmatter(block).unwrap();
        assert_eq!(parsed.globs, vec!["src/**/*.rs", "crates/**/*.rs"]);
        assert_eq!(parsed.description.as_deref(), Some("Rust rules"));
        assert!(!parsed.always_apply);
        assert_eq!(parsed.body, "Use Result everywhere.");

        let inline = "---\npaths: [\"tests/*.rs\", Cargo.toml]\nalwaysApply: true\n---\nKeep tests deterministic.";
        let parsed = parse_rule_frontmatter(inline).unwrap();
        assert_eq!(parsed.globs, vec!["tests/*.rs", "Cargo.toml"]);
        assert!(parsed.always_apply);
        assert_eq!(parsed.body, "Keep tests deterministic.");

        // Unclosed frontmatter must fail cleanly.
        assert!(parse_rule_frontmatter("---\nglobs: [\"*.rs\"]\nmissing close").is_err());
        // Unclosed inline list must fail cleanly.
        assert!(parse_rule_frontmatter("---\nglobs: [\"*.rs\"\n---\nbody").is_err());
    }

    #[test]
    fn frontmatter_ignores_unknown_keys_whatever_their_shape() {
        let raw = "---\n\
            title: \"Unterminated quote\n\
            tags:\n  - rust\n  - safety\n\
            labels:\n- a\n- b\n\
            owner:\n  name: Josh\n  team: core\n\
            notes: >\n  Folded text: with a colon\n  and a second line\n\
            script: |\n  echo hi\n\
            description: >-\n  Folded\n  description\n\
            globs:\n  - src/**/*.rs\n\
            alwaysApply: false\n---\nBody.";
        let parsed = parse_rule_frontmatter(raw).unwrap();
        assert_eq!(parsed.globs, vec!["src/**/*.rs"]);
        assert_eq!(parsed.description.as_deref(), Some("Folded description"));
        assert!(!parsed.always_apply);
        assert_eq!(parsed.body, "Body.");
        // Malformed values of keys we do use still fail.
        assert!(parse_rule_frontmatter("---\nalways_apply: maybe\n---\nb").is_err());
    }
}
