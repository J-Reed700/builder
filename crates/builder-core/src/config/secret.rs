use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// Whether `name` is a POSIX-style environment variable identifier.
pub(crate) fn is_valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// One span of a literal secret: text kept as written, or the environment
/// variable that supplies the span.
enum Span<'a> {
    Text(&'a str),
    Var(&'a str),
}

/// Split a literal secret into spans. A literal that is wholly `env:VAR`
/// reads that variable; otherwise every `${VAR}` inside it does. Anything
/// else is plain text, so a literal key that happens to contain `$` is fine,
/// but one that contains `${` must be a well-formed reference.
fn spans(value: &str) -> Result<Vec<Span<'_>>> {
    if let Some(var) = value.strip_prefix("env:").map(str::trim) {
        ensure!(
            is_valid_env_var_name(var),
            "Invalid environment variable reference 'env:{var}'"
        );
        return Ok(vec![Span::Var(var)]);
    }
    let mut spans = Vec::new();
    let mut rest = value;
    while let Some(start) = rest.find("${") {
        spans.push(Span::Text(&rest[..start]));
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            bail!("Unclosed environment variable placeholder in secret; expected ${{VAR}}");
        };
        let var = after[..end].trim();
        ensure!(
            is_valid_env_var_name(var),
            "Invalid environment variable name '{var}' in ${{...}}"
        );
        spans.push(Span::Var(var));
        rest = &after[end + 1..];
    }
    spans.push(Span::Text(rest));
    Ok(spans)
}

fn read_env(var: &str) -> Result<String> {
    std::env::var(var).with_context(|| format!("Set environment variable {var} for this profile"))
}

/// A literal credential or a reference resolved only when constructing
/// transport. A literal may itself reference the environment: `env:VAR` for
/// the whole value, or `${VAR}` anywhere in it (`Bearer ${TOKEN}`). Both are
/// for the user's own config only; a repository's config never supplies them.
#[derive(Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Secret {
    Literal(String),
    Environment { env: String },
}
impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret([redacted])")
    }
}
impl Secret {
    pub fn resolve(&self) -> Result<String> {
        match self {
            Self::Literal(value) => spans(value)?
                .into_iter()
                .map(|span| match span {
                    Span::Text(text) => Ok(text.to_owned()),
                    Span::Var(var) => read_env(var),
                })
                .collect(),
            Self::Environment { env } => {
                ensure!(
                    !env.is_empty(),
                    "Credential environment variable cannot be empty"
                );
                read_env(env)
            }
        }
    }
    /// Check a literal's `env:` / `${}` syntax without reading the environment.
    pub fn validate(&self) -> Result<()> {
        if let Self::Literal(value) = self {
            spans(value)?;
        }
        Ok(())
    }
    /// A copy that is safe to show: a literal's text is hidden, and only the
    /// variable names it reads remain (`<env:A,B>`). One convention for every
    /// reference form.
    pub fn redacted(&self) -> Self {
        let Self::Literal(value) = self else {
            return self.clone();
        };
        let vars: Vec<&str> = spans(value)
            .into_iter()
            .flatten()
            .filter_map(|span| match span {
                Span::Var(var) => Some(var),
                Span::Text(_) => None,
            })
            .collect();
        if vars.is_empty() {
            Self::Literal("[redacted]".into())
        } else {
            Self::Literal(format!("<env:{}>", vars.join(",")))
        }
    }
    /// Support the local environment forms used by Continue and OpenCode.
    pub fn imported(value: String) -> Result<Self> {
        let trimmed = value.trim();
        let env = trimmed
            .strip_prefix("{env:")
            .and_then(|s| s.strip_suffix('}'))
            .or_else(|| {
                trimmed
                    .strip_prefix("${{")
                    .and_then(|s| s.strip_suffix("}}"))
                    .map(str::trim)
                    .and_then(|s| s.strip_prefix("secrets."))
            });
        if let Some(env) = env {
            ensure!(
                !env.is_empty() && env.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'),
                "Invalid credential environment reference"
            );
            return Ok(Self::Environment { env: env.into() });
        }
        ensure!(
            !value.contains("${{") && !value.contains("{env:") && !value.contains("{file:"),
            "Unsupported credential template; use a whole-value environment reference or a literal"
        );
        Ok(Self::Literal(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn literal(value: &str) -> Secret {
        Secret::Literal(value.into())
    }

    #[test]
    fn literals_without_references_resolve_to_themselves() {
        for value in ["plain-token", "pa$$word", "cost$5", "{not}a{ref}", "env"] {
            assert_eq!(literal(value).resolve().unwrap(), value);
        }
    }

    #[test]
    fn env_and_placeholder_references_read_the_environment() {
        // PATH is set wherever the tests run; the variable is only read.
        let path = std::env::var("PATH").unwrap();
        assert_eq!(literal("env:PATH").resolve().unwrap(), path);
        assert_eq!(literal("env: PATH ").resolve().unwrap(), path);
        assert_eq!(
            literal("Bearer ${PATH}!").resolve().unwrap(),
            format!("Bearer {path}!")
        );
        assert_eq!(
            literal("${PATH}${PATH}").resolve().unwrap(),
            format!("{path}{path}")
        );
    }

    #[test]
    fn a_missing_variable_names_itself_in_the_error() {
        for value in [
            "env:BUILDER_TEST_UNSET_VAR",
            "Bearer ${BUILDER_TEST_UNSET_VAR}",
        ] {
            let error = literal(value).resolve().unwrap_err().to_string();
            assert!(error.contains("BUILDER_TEST_UNSET_VAR"), "{error}");
        }
    }

    #[test]
    fn malformed_references_fail_validation_and_resolution() {
        for value in ["Bearer ${UNCLOSED", "Bearer ${123BAD}", "env:123BAD", "${}"] {
            assert!(literal(value).validate().is_err(), "{value}");
            assert!(literal(value).resolve().is_err(), "{value}");
        }
        literal("Bearer ${OK_1}").validate().unwrap();
    }

    #[test]
    fn redaction_shows_only_variable_names_in_one_convention() {
        for (value, shown) in [
            ("sk-live-secret", "[redacted]"),
            ("env:A_B", "<env:A_B>"),
            ("Bearer ${A}", "<env:A>"),
            ("${A}${B}", "<env:A,B>"),
            ("broken ${", "[redacted]"),
        ] {
            let Secret::Literal(text) = literal(value).redacted() else {
                panic!("a literal stays a literal");
            };
            assert_eq!(text, shown, "{value}");
        }
        let environment = Secret::Environment { env: "KEY".into() };
        assert!(matches!(environment.redacted(), Secret::Environment { env } if env == "KEY"));
        assert_eq!(format!("{:?}", literal("hunter2")), "Secret([redacted])");
    }
}
