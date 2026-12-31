//! YAML frontmatter parser for `.buildog/rules/*.md` files.
use anyhow::{Result, bail};
use builder_core::frontmatter::{ParseOptions, parse_document};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedRule {
    pub globs: Vec<String>,
    pub always_apply: bool,
    pub description: Option<String>,
    pub body: String,
}

/// Parse the YAML frontmatter of a `.buildog/rules/*.md` file.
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
    let parsed = parse_document(
        raw,
        &ParseOptions {
            required: false,
            known_keys: &[
                "globs",
                "paths",
                "always_apply",
                "alwaysApply",
                "description",
            ],
            list_keys: &["globs", "paths"],
            reject_stray_indented: true,
            skip_unkeyed_lines: false,
            reject_empty_list_items: true,
            label: "rule file",
        },
    )?;

    let mut globs = Vec::new();
    for key in ["globs", "paths"] {
        if let Some(items) = parsed.list(&[key]) {
            globs.extend(items);
        }
    }

    let mut always_apply = false;
    for key in ["always_apply", "alwaysApply"] {
        if let Some(val) = parsed.scalar(&[key]) {
            always_apply = match val.to_ascii_lowercase().as_str() {
                "true" => true,
                "false" => false,
                _ => bail!("Invalid boolean for {key}: {val}"),
            };
        }
    }

    let description = parsed.scalar(&["description"]).map(str::to_owned);

    Ok(ParsedRule {
        globs,
        always_apply,
        description,
        body: parsed.body.trim().to_owned(),
    })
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
