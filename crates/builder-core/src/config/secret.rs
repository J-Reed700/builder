use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

/// Whether `name` is a POSIX-style environment variable identifier.
fn is_valid_env_var_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether `name` is a plausible variable name; this grammar is the whole
/// validation of one, so no legitimate name ever invalidates a config.
fn check_name_grammar(name: &str) -> Result<()> {
    ensure!(
        is_valid_env_var_name(name),
        "Expected the name of an environment variable matching [A-Za-z_][A-Za-z0-9_]*, not a value"
    );
    Ok(())
}

/// Check that `name` can be the name of an environment variable: the POSIX
/// grammar and nothing more. The error never repeats `name`.
pub(crate) fn check_env_var_name(name: &str) -> Result<()> {
    check_name_grammar(name)
}

/// Whether an identifier-shaped name is more likely a pasted key than the name
/// of a variable. A name is only ever *shown* masked on this evidence (see
/// [`display_env_name`]); it is never rejected for it.
///
/// A key is: a well-known key prefix (`sk_live_`, `sk_test_`, `ghp_`,
/// `github_pat_`, `xox…`, `AKIA…`, `AIza…`); a long hex string; a name over 64
/// characters; or a token that switches between letters and digits so often
/// that no words are in it (`a1b2c3d4…`, `Zk3j9xQ2mP`). Upper snake case names
/// made of words (`HF_HUB_ENABLE_HF_TRANSFER`, `SK_SERVICE_ACCOUNT_KEY_PROD`)
/// and CamelCase names (`CompanyInternalProxyToken2`) are not keys.
fn looks_like_key(name: &str) -> bool {
    if name.len() > 64 {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    let after = |prefix: &str| lower.strip_prefix(prefix);
    // Prefixes whose very shape is a key, whatever follows.
    if [
        "sk_live_", "sk_test_", "rk_live_", "rk_test_", "pk_live_", "pk_test_",
    ]
    .iter()
    .any(|p| lower.starts_with(p))
    {
        return true;
    }
    let has_digit_in = |text: &str| text.bytes().any(|b| b.is_ascii_digit());
    let has_alpha_in = |text: &str| text.bytes().any(|b| b.is_ascii_alphabetic());
    // Prefixes of keys that carry a long random body.
    for (prefix, min_body) in [
        ("ghp_", 20),
        ("gho_", 20),
        ("ghs_", 20),
        ("ghu_", 20),
        ("ghr_", 20),
        ("github_pat_", 20),
        ("glpat_", 16),
        ("hf_", 30),
        ("gsk_", 30),
        ("sk_", 20),
        ("ya29", 20),
    ] {
        if let Some(body) = after(prefix)
            && body.len() >= min_body
            && has_digit_in(body)
            && has_alpha_in(body)
        {
            return true;
        }
    }
    // Slack tokens: `xoxb-…` written with underscores.
    if lower.starts_with("xox") && name.len() >= 10 && has_digit_in(name) {
        return true;
    }
    let body_is = |prefix: &str, len: usize, ok: fn(u8) -> bool| {
        name.strip_prefix(prefix)
            .is_some_and(|body| body.len() == len && body.bytes().all(ok) && has_digit_in(body))
    };
    if body_is("AKIA", 16, |b| b.is_ascii_uppercase() || b.is_ascii_digit())
        || body_is("ASIA", 16, |b| b.is_ascii_uppercase() || b.is_ascii_digit())
        || body_is("AIza", 35, |b| b.is_ascii_alphanumeric() || b == b'_')
    {
        return true;
    }
    if name.len() >= 24
        && name.bytes().all(|b| b.is_ascii_hexdigit())
        && has_digit_in(name)
        && has_alpha_in(name)
    {
        return true;
    }
    // Words are runs of letters; a name that keeps hopping between letters and
    // digits has none.
    let bytes = name.as_bytes();
    let hops = bytes
        .windows(2)
        .filter(|w| {
            w[0].is_ascii_alphabetic() != w[1].is_ascii_alphabetic() && w[0] != b'_' && w[1] != b'_'
        })
        .count();
    name.len() >= 10 && hops >= 5
}

/// A variable name as it may be shown, in every error, `<env:...>` label,
/// `config show`, `/status`, `doctor` and remote reply. A name that looks like
/// a pasted key (or is not a valid name at all) is masked to its first four
/// characters, with a hint, so a key written where a name belongs is never
/// repeated back; any other name is shown whole.
pub fn display_env_name(name: &str) -> String {
    let masked = || name.chars().take(4).collect::<String>() + "…";
    if !is_valid_env_var_name(name) {
        format!("{} (not a valid variable name)", masked())
    } else if looks_like_key(name) {
        format!("{} (this looks like a key, not a variable name)", masked())
    } else {
        name.to_owned()
    }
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
    // The import forms mean something else to another tool, and typed here
    // they would be sent as the text they are. Refuse them, and say what to
    // write; the message carries none of the value.
    ensure!(
        !(value.contains("{env:") || value.contains("{file:") || value.contains("${{")),
        "The {{env:NAME}}, {{file:PATH}} and ${{{{ secrets.NAME }}}} forms are for importing another tool's config; write env:NAME, or ${{NAME}} inside a larger value"
    );
    if let Some(var) = value.strip_prefix("env:").map(str::trim) {
        check_name_grammar(var)
            .context("Invalid environment variable reference; expected env:NAME")?;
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
        check_name_grammar(var).context("Invalid environment variable name in ${...}")?;
        spans.push(Span::Var(var));
        rest = &after[end + 1..];
    }
    spans.push(Span::Text(rest));
    Ok(spans)
}

fn read_env(var: &str) -> Result<String> {
    check_name_grammar(var)?;
    std::env::var(var).with_context(|| {
        format!(
            "Set environment variable {} for this profile",
            display_env_name(var)
        )
    })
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
        match self {
            Self::Literal(value) => {
                spans(value)?;
            }
            Self::Environment { env } => check_name_grammar(env)?,
        }
        Ok(())
    }
    /// A copy that is safe to show: a literal's text is hidden, and only the
    /// variable names it reads remain (`<env:A,B>`). One convention for every
    /// reference form.
    pub fn redacted(&self) -> Self {
        match self {
            Self::Environment { env } => Self::Environment {
                env: display_env_name(env),
            },
            Self::Literal(value) => {
                let vars: Vec<String> = spans(value)
                    .into_iter()
                    .flatten()
                    .filter_map(|span| match span {
                        Span::Var(var) => Some(display_env_name(var)),
                        Span::Text(_) => None,
                    })
                    .collect();
                if vars.is_empty() {
                    Self::Literal("[redacted]".into())
                } else {
                    Self::Literal(format!("<env:{}>", vars.join(",")))
                }
            }
        }
    }
    /// A typed value, in the one grammar for typed values: a literal, or a
    /// literal that reads the environment (`env:NAME`, `${NAME}`). A malformed
    /// reference is refused, without repeating the text.
    pub fn typed(value: &str) -> Result<Self> {
        spans(value)?;
        Ok(Self::Literal(value.to_owned()))
    }

    /// A typed value that is exactly a reference to the environment: `env:NAME`,
    /// `${NAME}`, or one scheme word before it (`Bearer ${NAME}`). The session
    /// database stores `/set` values in plain text, so anything with a literal
    /// part beyond that is refused there rather than kept: only a whole
    /// reference is guaranteed to hold no credential. The error never repeats
    /// the text.
    pub fn reference(value: &str) -> Result<Self> {
        let parts = spans(value)?;
        let scheme_word = |text: &str| {
            text.is_empty()
                || text.strip_suffix(' ').is_some_and(|word| {
                    word.starts_with(|c: char| c.is_ascii_alphabetic())
                        && word.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                })
        };
        let exact = match parts.as_slice() {
            [Span::Var(_)] => true,
            [Span::Text(before), Span::Var(_), Span::Text("")] => scheme_word(before),
            _ => false,
        };
        ensure!(
            exact,
            "Expected exactly an environment reference (env:NAME, ${{NAME}} or Bearer ${{NAME}}); a value with literal text is not stored in session overrides. Put it in the config file, or move the literal part into an environment variable"
        );
        Ok(Self::Literal(value.to_owned()))
    }

    /// Support the local environment forms used by Continue and OpenCode. For
    /// importing only: typed values use the `env:` / `${}` grammar.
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

    /// Every malformed form, with a recognisable secret inside it, fails
    /// without repeating any of its text.
    #[test]
    fn syntax_errors_never_echo_the_text() {
        let forms = [
            "env: SECRET 123",
            "env:sk-live-SECRET123",
            "sk-${live SECRET}tail",
            "sk-${SECRET-123}",
            "tok-${SECRET",
            "{env:SECRET_TOKEN_123}",
            "Bearer {env:SECRET123}",
            "{file:SECRET123}",
            "${{ secrets.SECRET123 }}",
        ];
        for form in forms {
            let secret = literal(form);
            for error in [
                secret.validate().unwrap_err(),
                secret.resolve().unwrap_err(),
                Secret::reference(form).unwrap_err(),
                Secret::typed(form).unwrap_err(),
            ] {
                assert!(
                    !format!("{error:#}").contains("SECRET"),
                    "{form}: {error:#}"
                );
            }
        }
    }

    /// The import forms typed outside an import are refused with a pointer to
    /// the typed grammar, never kept as text that would be sent as it is.
    #[test]
    fn the_import_forms_are_refused_when_typed() {
        for form in [
            "{env:HOME}",
            "Bearer {env:KEY}",
            "{file:x}",
            "${{ secrets.X }}",
        ] {
            let error = Secret::typed(form).unwrap_err().to_string();
            assert!(
                error.contains("env:NAME") && error.contains("${NAME}"),
                "{form}: {error}"
            );
        }
        // The import path itself still reads them.
        assert!(matches!(
            Secret::imported("{env:KEY}".into()).unwrap(),
            Secret::Environment { .. }
        ));
    }

    /// A pasted key is never rejected for its shape, so no real variable name
    /// invalidates a config, and every place that shows a name masks it.
    #[test]
    fn a_name_is_valid_by_grammar_alone_and_shown_masked_only_when_it_looks_like_a_key() {
        let legitimate = [
            "HF_HUB_ENABLE_HF_TRANSFER",
            "PK_REGISTRY_ACCESS_TOKEN",
            "SK_SERVICE_ACCOUNT_KEY_PROD",
            "CompanyInternalProxyToken2",
            "GitHubEnterpriseAccessToken2",
            "OPENAI_API_KEY",
            "OPENAI_BASE_URL",
            "ANTHROPIC_VERSION",
            "MY_TOKEN_COUNT",
            "azure_openai_api_key_for_prod_eu",
            "AWS_S3_KEY_ID_2",
            "_",
        ];
        for name in legitimate {
            Secret::Environment { env: name.into() }.validate().unwrap();
            literal(&format!("env:{name}")).validate().unwrap();
            literal(&format!("x ${{{name}}}")).validate().unwrap();
            assert_eq!(display_env_name(name), name, "{name} stays readable");
        }
        let keys = [
            "sk_live_abc123",
            // Split so secret scanners do not take the fixture for a live key.
            concat!("sk_test_", "4eC39HqLyjWDarjtT1zdp7dc"),
            "a1b2c3d4e5f6a7b8c9d0e1f2a3b4c5d6",
            "abcdef0123456789abcdef0123456789abcdef01",
            "Zk3j9xQ2mP",
            "AKIAIOSFODNN7EXAMPLE",
            "AIzaSyA1B2C3D4E5F6G7H8I9J0K1L2M3N4O5P6Q",
            "ghp_16C7e42F292c6912E7710c838347Ae178B4a",
            "github_pat_11ABCDEFG0abcdefghijklmnopqrstuvwxyz",
            "xoxb_1234567890_abcdefghij",
        ];
        for key in keys {
            // Valid by grammar: accepted in a config...
            Secret::Environment { env: key.into() }.validate().unwrap();
            // ...and shown only as its first four characters and a hint.
            let shown = display_env_name(key);
            assert!(shown.starts_with(&format!("{}…", &key[..4])), "{shown}");
            assert!(shown.contains("looks like a key"), "{shown}");
            assert!(!shown.contains(&key[4..]), "{key} -> {shown}");
            // The missing-variable error and the label use the same function.
            let error = format!(
                "{:#}",
                Secret::Environment { env: key.into() }
                    .resolve()
                    .unwrap_err()
            );
            assert!(!error.contains(&key[4..]), "{key}: {error}");
            let Secret::Literal(label) = literal(&format!("env:{key}")).redacted() else {
                panic!("a literal stays a literal");
            };
            assert!(!label.contains(&key[4..]), "{key}: {label}");
        }
        // Not a name at all: masked too.
        assert!(display_env_name("sk-live-SECRET123").starts_with("sk-l…"));
        assert!(!display_env_name("sk-live-SECRET123").contains("SECRET"));
    }

    /// A session-stored header is exactly a reference, or one scheme word then
    /// one: any other literal part is refused.
    #[test]
    fn a_stored_reference_is_exact() {
        for ok in [
            "env:TOKEN",
            "${TOKEN}",
            "Bearer ${TOKEN}",
            "token ${TOKEN}",
            "X-Api-Key ${TOKEN}",
        ] {
            Secret::reference(ok).unwrap_or_else(|e| panic!("{ok}: {e}"));
        }
        for bad in [
            "Bearer sk-live-REAL${SUFFIX}",
            "sk-live-REAL${SUFFIX}",
            "${A}${B}",
            "${A} tail",
            "Bearer  ${A}",
            "two words ${A}",
            "Bearer ${A}x",
            "plain",
        ] {
            let error = Secret::reference(bad).unwrap_err();
            assert!(!format!("{error:#}").contains("REAL"), "{bad}: {error:#}");
            assert!(Secret::reference(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_reference_must_read_the_environment() {
        Secret::reference("env:A_B").unwrap();
        Secret::reference("Bearer ${A_B}").unwrap();
        assert!(Secret::reference("plain-literal").is_err());
        assert!(Secret::reference("cost$5").is_err());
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
