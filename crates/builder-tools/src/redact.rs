//! Mechanical secret redaction for tool and subprocess outputs.
//!
//! Applied before returning shell output, background logs, search hits, hook
//! feedback, or spilled tool artifacts to the model so credentials never leave
//! the local trust boundary unredacted.

use regex::{Captures, Regex};
use std::{borrow::Cow, sync::OnceLock};

struct SecretPatterns {
    pem_private_key: Regex,
    anthropic_key: Regex,
    openai_sk_key: Regex,
    github_token: Regex,
    aws_access_key: Regex,
    bearer_token: Regex,
    env_assignment: Regex,
}

fn patterns() -> &'static SecretPatterns {
    static PATTERNS: OnceLock<SecretPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| SecretPatterns {
        pem_private_key: Regex::new(
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("valid PEM regex"),
        anthropic_key: Regex::new(r"\bsk-ant-[A-Za-z0-9_-]{16,}\b")
            .expect("valid Anthropic key regex"),
        openai_sk_key: Regex::new(r"\bsk-(?:proj-|svcacct-|live-|test-)?[A-Za-z0-9_-]{20,}\b")
            .expect("valid sk- key regex"),
        github_token: Regex::new(
            r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
        )
        .expect("valid GitHub token regex"),
        aws_access_key: Regex::new(r"\b(?:AKIA|ASIA|AIDA|AROA)[0-9A-Z]{16}\b")
            .expect("valid AWS access key regex"),
        bearer_token: Regex::new(r"(?i)(\bBearer\s+)[A-Za-z0-9._~+/-]{16,}=*")
            .expect("valid Bearer token regex"),
        // Matches KEY=value or "password": "value" / password=value assignments
        // for secret-bearing identifier names. Value filtering further rejects
        // placeholders and source expressions.
        env_assignment: Regex::new(
            r#"(?i)\b([A-Z0-9_]*(?:API_KEY|ACCESS_KEY|SECRET_KEY|PRIVATE_KEY|BASIC_AUTH|AUTH_TOKEN|SECRET|TOKEN|PASSWORD|PASSWD|KEY))(\s*[:=]\s*)(?:"([^"\r\n]{8,})"|'([^'\r\n]{8,})'|([^\s"'`,;)}\]]{8,}))"#,
        )
        .expect("valid secret assignment regex"),
    })
}

/// Redact known secret formats and high-entropy secret assignments from `input`.
pub fn redact_secrets(input: &str) -> Cow<'_, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }
    let p = patterns();
    let mut current: Cow<'_, str> = Cow::Borrowed(input);

    macro_rules! apply_static {
        ($re:expr, $replacement:expr) => {
            if let Cow::Owned(next) = $re.replace_all(&current, $replacement) {
                current = Cow::Owned(next);
            }
        };
    }

    apply_static!(p.pem_private_key, "[REDACTED:PEM_PRIVATE_KEY]");
    apply_static!(p.anthropic_key, "[REDACTED:ANTHROPIC_KEY]");
    apply_static!(p.openai_sk_key, "[REDACTED:API_KEY]");
    apply_static!(p.github_token, "[REDACTED:GITHUB_TOKEN]");
    apply_static!(p.aws_access_key, "[REDACTED:AWS_ACCESS_KEY]");
    apply_static!(p.bearer_token, "${1}[REDACTED:BEARER_TOKEN]");

    if let Cow::Owned(next) = p
        .env_assignment
        .replace_all(&current, |caps: &Captures<'_>| {
            let key = caps.get(1).map_or("", |m| m.as_str());
            let sep = caps.get(2).map_or("=", |m| m.as_str());
            let (quote, val) = if let Some(m) = caps.get(3) {
                ("\"", m.as_str())
            } else if let Some(m) = caps.get(4) {
                ("'", m.as_str())
            } else if let Some(m) = caps.get(5) {
                ("", m.as_str())
            } else {
                return caps[0].to_owned();
            };

            if should_redact_assignment(key, val) {
                format!("{key}{sep}{quote}[REDACTED:SECRET]{quote}")
            } else {
                caps[0].to_owned()
            }
        })
    {
        current = Cow::Owned(next);
    }

    current
}

/// Returns true if `redact_secrets(input)` modifies `input`.
pub fn contains_secret(input: &str) -> bool {
    matches!(redact_secrets(input), Cow::Owned(_))
}

fn should_redact_assignment(key: &str, value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.len() < 8 {
        return false;
    }
    // Already redacted or clearly an interpolation/template/code expression.
    if trimmed.starts_with("[REDACTED")
        || trimmed.starts_with('$')
        || trimmed.starts_with('<')
        || trimmed.starts_with("env:")
        || trimmed.contains('(')
        || trimmed.contains(')')
        || trimmed.contains("::")
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    for placeholder in [
        "changeme",
        "change_me",
        "example",
        "placeholder",
        "your_",
        "your-",
        "replace_me",
        "dummy",
        "test_value",
        "xxxxxxxx",
        "********",
        "redacted",
        "undefined",
        "localhost",
    ] {
        if lower.contains(placeholder) {
            return false;
        }
    }
    if trimmed
        .chars()
        .all(|c| c == '*' || c == 'x' || c == 'X' || c == '.')
    {
        return false;
    }

    let key_upper = key.to_ascii_uppercase();
    // Avoid false positives on generic `key = ...` unless the key name is a
    // clearly secret-bearing suffix or the value has genuinely high entropy.
    let explicit_secret_key = key_upper.ends_with("API_KEY")
        || key_upper.ends_with("ACCESS_KEY")
        || key_upper.ends_with("SECRET_KEY")
        || key_upper.ends_with("PRIVATE_KEY")
        || key_upper.ends_with("BASIC_AUTH")
        || key_upper.ends_with("PASSWORD")
        || key_upper.ends_with("PASSWD")
        || key_upper.ends_with("SECRET")
        || key_upper.ends_with("TOKEN");

    if explicit_secret_key {
        // Uppercase env-style or explicit secret keys with non-placeholder
        // values of >= 8 chars and mixed characters or length >= 12.
        let is_env_key = key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        if is_env_key {
            return true;
        }
        return looks_high_entropy(trimmed) || has_mixed_classes(trimmed);
    }

    // Generic `*_KEY` (not API_KEY/SECRET_KEY/etc.): require high entropy so
    // normal config keys like `SORT_KEY=created_at` are untouched.
    looks_high_entropy(trimmed)
}

fn has_mixed_classes(s: &str) -> bool {
    let mut classes = 0u8;
    if s.chars().any(|c| c.is_ascii_lowercase()) {
        classes += 1;
    }
    if s.chars().any(|c| c.is_ascii_uppercase()) {
        classes += 1;
    }
    if s.chars().any(|c| c.is_ascii_digit()) {
        classes += 1;
    }
    if s.chars()
        .any(|c| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
    {
        classes += 1;
    }
    classes >= 2
}

fn looks_high_entropy(s: &str) -> bool {
    if s.len() < 12 {
        return false;
    }
    // Reject obvious snake_case or kebab-case identifier words with no digits.
    let has_digit = s.chars().any(|c| c.is_ascii_digit());
    let has_upper = s.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = s.chars().any(|c| c.is_ascii_lowercase());
    if !has_digit && !(has_upper && has_lower) {
        return false;
    }
    shannon_entropy(s) >= 3.2
}

fn shannon_entropy(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return 0.0;
    }
    for &b in bytes {
        counts[b as usize] += 1;
    }
    let len = bytes.len() as f64;
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / len;
            -p * p.log2()
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_anthropic_openai_github_aws_bearer_and_pem() {
        let pem = "-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA1234567890\n-----END RSA PRIVATE KEY-----";
        let sample = format!(
            "ant=sk-ant-api03-abcdefghijklmnop1234567890\n\
             oai=sk-proj-1234567890abcdefghijklmnop\n\
             gh1=ghp_1234567890abcdefghij1234567890ab\n\
             gh2=github_pat_11AAAAAA_1234567890abcdefghij\n\
             aws=AKIAIOSFODNN7EXAMPLE\n\
             auth=Authorization: Bearer eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.abc.def\n\
             {pem}"
        );
        let redacted = redact_secrets(&sample);
        assert!(redacted.contains("[REDACTED:ANTHROPIC_KEY]"), "{redacted}");
        assert!(redacted.contains("[REDACTED:API_KEY]"), "{redacted}");
        assert!(redacted.contains("[REDACTED:GITHUB_TOKEN]"), "{redacted}");
        assert!(redacted.contains("[REDACTED:AWS_ACCESS_KEY]"), "{redacted}");
        assert!(
            redacted.contains("Authorization: Bearer [REDACTED:BEARER_TOKEN]"),
            "{redacted}"
        );
        assert!(
            redacted.contains("[REDACTED:PEM_PRIVATE_KEY]"),
            "{redacted}"
        );
        assert!(!redacted.contains("sk-ant-"));
        assert!(!redacted.contains("sk-proj-"));
        assert!(!redacted.contains("ghp_"));
        assert!(!redacted.contains("github_pat_"));
        assert!(!redacted.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!redacted.contains("MIIEpAIBAAKCAQEA"));
    }

    #[test]
    fn redacts_secret_env_assignments_without_corrupting_normal_code() {
        let input = "DB_PASSWORD=s3cr3tP@ssword99\n\
                     SERVICE_TOKEN=\"aB3dE6gH9jK2mN5pQ8\"\n\
                     BUILDER_BASIC_AUTH=admin:supersecretpass\n\
                     SORT_KEY=created_at_timestamp\n\
                     let token = parse_token(input);\n\
                     API_KEY=your_api_key_here\n";
        let redacted = redact_secrets(input);
        assert!(
            redacted.contains("DB_PASSWORD=[REDACTED:SECRET]"),
            "{redacted}"
        );
        assert!(
            redacted.contains("SERVICE_TOKEN=\"[REDACTED:SECRET]\""),
            "{redacted}"
        );
        assert!(
            redacted.contains("BUILDER_BASIC_AUTH=[REDACTED:SECRET]"),
            "{redacted}"
        );
        // Normal identifiers and placeholders stay intact.
        assert!(redacted.contains("SORT_KEY=created_at_timestamp"));
        assert!(redacted.contains("let token = parse_token(input);"));
        assert!(redacted.contains("API_KEY=your_api_key_here"));
    }

    #[test]
    fn clean_text_returns_borrowed_without_allocation() {
        let clean = "fn main() { println!(\"hello world\"); }";
        assert!(!contains_secret(clean));
        assert!(matches!(redact_secrets(clean), Cow::Borrowed(_)));
    }
}
