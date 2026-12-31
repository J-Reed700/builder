//! Mechanical secret redaction for tool and subprocess outputs.
//!
//! Applied before returning shell output, background logs, search hits, hook
//! feedback, or spilled tool artifacts to the model so credentials never leave
//! the local trust boundary unredacted.

use regex::{Captures, Regex, RegexSet};
use std::{borrow::Cow, sync::OnceLock};

/// Credential formats with a fixed shape, replaced wholesale by a label.
const TOKEN_RULES: &[(&str, &str)] = &[
    (r"\bsk-ant-[A-Za-z0-9_-]{16,}\b", "[REDACTED:ANTHROPIC_KEY]"),
    (
        r"\bsk-(?:proj-|svcacct-|live-|test-)?[A-Za-z0-9_-]{20,}\b",
        "[REDACTED:API_KEY]",
    ),
    (
        r"\b(?:(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})\b",
        "[REDACTED:GITHUB_TOKEN]",
    ),
    (r"\bglpat-[A-Za-z0-9_-]{20,}", "[REDACTED:GITLAB_TOKEN]"),
    (
        r"\b(?:AKIA|ASIA|AIDA|AROA)[0-9A-Z]{16}\b",
        "[REDACTED:AWS_ACCESS_KEY]",
    ),
    (r"\bxox[abprs]-[A-Za-z0-9-]{10,}", "[REDACTED:SLACK_TOKEN]"),
    (r"\b[sr]k_live_[A-Za-z0-9]{16,}", "[REDACTED:STRIPE_KEY]"),
    (r"\bAIza[0-9A-Za-z_-]{35}", "[REDACTED:GOOGLE_API_KEY]"),
    (
        r"(?i)(\bBearer\s+)[A-Za-z0-9._~+/-]{16,}=*",
        "${1}[REDACTED:BEARER_TOKEN]",
    ),
    (
        r#"(?i)((?:Proxy-)?Authorization["']?\s*:\s*["']?Basic\s+)[A-Za-z0-9+/=_-]{6,}"#,
        "${1}[REDACTED:BASIC_AUTH]",
    ),
    // Three base64url segments whose header and payload are encoded JSON.
    (
        r"\beyJ[A-Za-z0-9_-]{8,}\.eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}",
        "[REDACTED:JWT]",
    ),
];

/// Identifier names (including hyphenated HTTP/config headers like `X-API-Key`)
/// whose assigned value is treated as a secret.
const SECRET_KEY_NAME: &str = r"(?:[A-Z0-9_][A-Z0-9_-]*)?(?:API[_-]KEY|ACCESS[_-]KEY|SECRET[_-]KEY|PRIVATE[_-]KEY|BASIC[_-]AUTH|AUTH[_-]TOKEN|SECRET|TOKEN|PASSWORD|PASSWD|KEY)";

struct SecretPatterns {
    /// Single-pass quick-reject prefilter across all secret patterns:
    /// index `0` = PEM private key, `1..=TOKEN_RULES.len()` = token rules,
    /// `TOKEN_RULES.len() + 1` = URL userinfo, `TOKEN_RULES.len() + 2` = env/key assignment.
    quick_set: RegexSet,
    pem_private_key: Regex,
    pem_begin: Regex,
    pem_end: Regex,
    tokens: Vec<(Regex, &'static str)>,
    url_userinfo: Regex,
    env_assignment: Regex,
    /// A line that ends in `KEY:` or `KEY=` with its value on a later line.
    dangling_assignment: Regex,
    /// Exact match for a JSON object key name that carries a secret value.
    secret_key_exact: Regex,
}

fn patterns() -> &'static SecretPatterns {
    static PATTERNS: OnceLock<SecretPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| {
        let pem_pattern = r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?:[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|[\s\S]*)";
        let url_pattern = r"(\b[A-Za-z][A-Za-z0-9+.-]*://[^\s/:@]*:)([^\s/]+)(@)";
        let env_pattern = format!(
            r#"(?i)\b({SECRET_KEY_NAME})(["']?\s*[:=]\s*)(?:"([^"\r\n]{{8,}})"|'([^'\r\n]{{8,}})'|([^\s"'`,;)}}\]]{{8,}}))"#
        );
        let mut set_patterns: Vec<&str> = Vec::with_capacity(TOKEN_RULES.len() + 3);
        set_patterns.push(pem_pattern);
        set_patterns.extend(TOKEN_RULES.iter().map(|(pattern, _)| *pattern));
        set_patterns.push(url_pattern);
        set_patterns.push(&env_pattern);
        // Without the word boundaries, which only ever makes the set match
        // more: a Unicode `\b` moves the whole set to the slowest regex engine
        // as soon as the text holds one character outside ASCII.
        let quick_set = RegexSet::new(set_patterns.iter().map(|p| p.replace(r"\b", ""))).expect("valid secret quick-reject RegexSet");

        SecretPatterns {
            quick_set,
            pem_private_key: Regex::new(pem_pattern).expect("valid private key block regex"),
            pem_begin: Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")
                .expect("valid private key begin regex"),
            pem_end: Regex::new(r"-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----")
                .expect("valid private key end regex"),
            tokens: TOKEN_RULES
                .iter()
                .map(|(pattern, label)| (Regex::new(pattern).expect("valid token regex"), *label))
                .collect(),
            url_userinfo: Regex::new(url_pattern).expect("valid URL userinfo regex"),
            env_assignment: Regex::new(&env_pattern).expect("valid secret assignment regex"),
            dangling_assignment: Regex::new(&format!(
                r#"(?i)\b{SECRET_KEY_NAME}["']?\s*[:=]\s*$"#
            ))
            .expect("valid dangling assignment regex"),
            secret_key_exact: Regex::new(&format!(r"^(?i){SECRET_KEY_NAME}$"))
                .expect("valid secret key regex"),
        }
    })
}

/// Redact known secret formats and high-entropy secret assignments from `input`.
///
/// This is the single redaction engine. Text redacted whole also catches an
/// assignment whose value is on the next line; file reads and searches stream
/// line by line through [`LineRedactor`], which carries private key blocks and
/// such an assignment across lines the same way. Redaction never changes the number of line breaks; a
/// private key block's replacement is followed by the block's newlines, so
/// line numbers in the redacted text still match the source.
pub fn redact_secrets(input: &str) -> Cow<'_, str> {
    if input.is_empty() {
        return Cow::Borrowed(input);
    }
    let p = patterns();
    let matched = p.quick_set.matches(input);
    if !matched.matched_any() {
        return Cow::Borrowed(input);
    }
    let mut current: Cow<'_, str> = Cow::Borrowed(input);

    macro_rules! apply {
        ($re:expr, $replacement:expr) => {
            // `replace_all` allocates whenever the pattern matched, even when
            // the replacement kept the text; only a real change counts.
            if let Cow::Owned(next) = $re.replace_all(&current, $replacement)
                && next != *current
            {
                current = Cow::Owned(next);
            }
        };
    }

    let url_idx = TOKEN_RULES.len() + 1;
    let env_idx = TOKEN_RULES.len() + 2;

    if matched.matched(0) {
        apply!(p.pem_private_key, |caps: &Captures<'_>| {
            let lines_spanned = caps[0].matches('\n').count();
            format!("[REDACTED:PEM_PRIVATE_KEY]{}", "\n".repeat(lines_spanned))
        });
    }
    for (idx, (re, replacement)) in p.tokens.iter().enumerate() {
        if matched.matched(idx + 1) {
            apply!(re, *replacement);
        }
    }
    if matched.matched(url_idx) {
        apply!(p.url_userinfo, |caps: &Captures<'_>| {
            if is_reference(&caps[2], "password") {
                caps[0].to_owned()
            } else {
                format!("{}[REDACTED:URL_PASSWORD]{}", &caps[1], &caps[3])
            }
        });
    }
    if matched.matched(env_idx) {
        apply!(p.env_assignment, |caps: &Captures<'_>| {
            let key = caps.get(1).map_or("", |m| m.as_str());
            let sep = caps.get(2).map_or("=", |m| m.as_str());
            let (quote, val) = if let Some(m) = caps.get(3) {
                ("\"", m.as_str())
            } else if let Some(m) = caps.get(4) {
                ("'", m.as_str())
            } else if let Some(m) = caps.get(5) {
                // `password: Option<String>,` declares a type; it holds no secret.
                // Only a `:` annotates a type; after `=` a CamelCase word is a value.
                if sep.contains(':') && starts_with_type_expression(&current[m.start()..]) {
                    return caps[0].to_owned();
                }
                ("", m.as_str())
            } else {
                return caps[0].to_owned();
            };

            if should_redact_assignment(key, val, quote.is_empty()) {
                format!("{key}{sep}{quote}[REDACTED:SECRET]{quote}")
            } else {
                caps[0].to_owned()
            }
        });
    }

    current
}

/// Line-by-line secret redactor that redacts what [`redact_secrets`] would
/// across lines, a private key block and a `KEY:` whose value is on a later
/// line, without loading an entire file into memory.
#[derive(Default)]
pub struct LineRedactor {
    in_pem: bool,
    /// The `KEY:` that ended an earlier line, until a non-blank line follows.
    dangling: Option<String>,
}

impl LineRedactor {
    /// Redacts one line, given without its line break.
    pub fn redact_line<'a>(&mut self, line: &'a str) -> Cow<'a, str> {
        let Some(key) = self.dangling.take() else {
            return self.redact_own_line(line);
        };
        if line.trim().is_empty() {
            self.dangling = Some(key);
            return Cow::Borrowed(line);
        }
        // Redact the key and this line together, as one text would be, then
        // keep this line's part: redaction never rewrites a key it keeps.
        let joined = format!("{key}{line}");
        match self.redact_own_line(&joined) {
            Cow::Borrowed(_) => Cow::Borrowed(line),
            Cow::Owned(redacted) => Cow::Owned(match redacted.strip_prefix(key.as_str()) {
                Some(rest) => rest.to_owned(),
                None => redact_secrets(line).into_owned(),
            }),
        }
    }

    fn redact_own_line<'a>(&mut self, line: &'a str) -> Cow<'a, str> {
        let p = patterns();
        if self.in_pem {
            if let Some(end) = p.pem_end.find(line) {
                self.in_pem = false;
                let rest = &line[end.end()..];
                return if rest.is_empty() {
                    Cow::Borrowed("")
                } else {
                    Cow::Owned(self.redact_line(rest).into_owned())
                };
            }
            return Cow::Borrowed("");
        }
        if let Some(begin) = p.pem_begin.find(line) {
            if p.pem_end.find(&line[begin.end()..]).is_none() {
                self.in_pem = true;
            }
            return redact_secrets(line);
        }
        let redacted = redact_secrets(line);
        self.dangling = p
            .dangling_assignment
            .find(&redacted)
            .map(|key| redacted[key.start()..].to_owned());
        redacted
    }
}

/// Returns true if `redact_secrets(input)` would modify `input`, without
/// allocating a redacted copy.
pub fn contains_secret(input: &str) -> bool {
    if input.is_empty() {
        return false;
    }
    let p = patterns();
    let matched = p.quick_set.matches(input);
    if !matched.matched_any() {
        return false;
    }
    let url_idx = TOKEN_RULES.len() + 1;
    let env_idx = TOKEN_RULES.len() + 2;
    // PEM blocks and fixed-shape token rules always redact unconditionally.
    if matched.iter().any(|idx| idx < url_idx) {
        return true;
    }
    if matched.matched(url_idx)
        && p.url_userinfo
            .captures_iter(input)
            .any(|caps| !is_reference(&caps[2], "password"))
    {
        return true;
    }
    if matched.matched(env_idx) {
        for caps in p.env_assignment.captures_iter(input) {
            let key = caps.get(1).map_or("", |m| m.as_str());
            let sep = caps.get(2).map_or("=", |m| m.as_str());
            let (unquoted, val) = if let Some(m) = caps.get(3) {
                (false, m.as_str())
            } else if let Some(m) = caps.get(4) {
                (false, m.as_str())
            } else if let Some(m) = caps.get(5) {
                if sep.contains(':') && starts_with_type_expression(&input[m.start()..]) {
                    continue;
                }
                (true, m.as_str())
            } else {
                continue;
            };
            if should_redact_assignment(key, val, unquoted) {
                return true;
            }
        }
    }
    false
}

/// Recursively redact secrets in every string leaf of a JSON value in-place,
/// preserving JSON structure without ever failing open on serialization/parsing.
pub fn redact_json_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(s) => {
            if let Cow::Owned(redacted) = redact_secrets(s) {
                *s = redacted;
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        serde_json::Value::Object(map) => {
            let p = patterns();
            for (key, val) in map.iter_mut() {
                match val {
                    serde_json::Value::String(s) => {
                        if let Cow::Owned(redacted) = redact_secrets(s) {
                            *s = redacted;
                        }
                        if key.eq_ignore_ascii_case("authorization")
                            || key.eq_ignore_ascii_case("proxy-authorization")
                        {
                            if let Some(redacted) = redact_auth_header_value(s) {
                                *s = redacted;
                            }
                        } else if p.secret_key_exact.is_match(key)
                            && should_redact_assignment(key, s, false)
                        {
                            *s = "[REDACTED:SECRET]".to_owned();
                        }
                    }
                    other => redact_json_value(other),
                }
            }
        }
        _ => {}
    }
}

fn redact_auth_header_value(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() || is_reference(trimmed, "token") {
        return None;
    }
    if let Some((scheme, rest)) = trimmed.split_once(char::is_whitespace) {
        let cred = rest.trim_start();
        if cred.is_empty() || is_reference(cred, "token") {
            return None;
        }
        let label = if scheme.eq_ignore_ascii_case("basic") {
            "[REDACTED:BASIC_AUTH]"
        } else if scheme.eq_ignore_ascii_case("bearer") {
            "[REDACTED:BEARER_TOKEN]"
        } else {
            "[REDACTED:SECRET]"
        };
        Some(format!("{scheme} {label}"))
    } else {
        Some("[REDACTED:SECRET]".to_owned())
    }
}

/// The shortest value redacted as a secret. A value with less text than this
/// around its references holds no secret of its own.
const MIN_SECRET_CHARS: usize = 8;

/// A value that refers to a secret instead of containing one: a template, a
/// variable, a command substitution or a format string (`${{ secrets.TOKEN }}`,
/// `{{ .Values.password }}`, `$db_password`, `$(cat token)`, `%s:%s`), or text
/// this engine already replaced. `key` is the name the value is assigned to.
///
/// The value has to start with a reference, and what is left between its
/// references has to be too short to be a secret, so a real password that only
/// starts like one (`$uperSecret`, `%21SuperSecret`, a `$2b$12$...` hash) is
/// not taken for a reference.
fn is_reference(value: &str, key: &str) -> bool {
    if value.starts_with("[REDACTED") || (value.starts_with('<') && value.ends_with('>')) {
        return true;
    }
    let Some(mut rest) = strip_reference(value, key) else {
        return false;
    };
    let mut literal = 0;
    while let Some(next) = rest.chars().next() {
        if let Some(after) = strip_reference(rest, key) {
            rest = after;
            continue;
        }
        if !matches!(
            next,
            ':' | '/' | '@' | '.' | ',' | ';' | '=' | '-' | '_' | '|' | '&' | '+' | ' '
        ) {
            literal += 1;
            if literal >= MIN_SECRET_CHARS {
                return false;
            }
        }
        rest = &rest[next.len_utf8()..];
    }
    true
}

/// What follows the reference `text` starts with, or `None` when it starts
/// with none. An unquoted value is cut at its first `}`, so a brace left open
/// at the end of the text still closes a reference.
fn strip_reference<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    let after =
        |inner: &'a str, close: &str| inner.split_once(close).map_or("", |(_, after)| after);
    if let Some(inner) = text.strip_prefix("${{").or_else(|| text.strip_prefix("{{")) {
        return Some(after(inner, "}}"));
    }
    if let Some(inner) = text.strip_prefix("{%") {
        return Some(after(inner, "%}"));
    }
    if let Some(inner) = text.strip_prefix("${") {
        return starts_with_parameter(inner).then(|| after_balanced(inner, '{', '}').unwrap_or(""));
    }
    if let Some(inner) = text.strip_prefix("$(") {
        return after_balanced(inner, '(', ')');
    }
    if let Some(name) = text.strip_prefix('$') {
        return strip_variable(name, key);
    }
    if let Some(verb) = text.strip_prefix('%') {
        return strip_format_verb(verb);
    }
    text.strip_prefix('{').and_then(strip_format_field)
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

fn starts_a_name(text: &str) -> bool {
    text.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
}

/// `text` split after its leading letters, digits and underscores.
fn split_word(text: &str) -> (&str, &str) {
    text.split_at(text.find(|c| !is_word_char(c)).unwrap_or(text.len()))
}

/// The inside of a `${...}`: a name or expression (`DB_PASSWORD:-none`,
/// `cfg.password`), or a script's argument (`1:?usage`).
fn starts_with_parameter(inner: &str) -> bool {
    let name = inner.strip_prefix(['!', '#']).unwrap_or(inner);
    let (word, _) = split_word(name);
    starts_a_name(name) || (word.len() == 1 && word.as_bytes()[0].is_ascii_digit())
}

/// What follows the `close` that ends a group whose `open` came just before
/// `inner`, or `None` when nothing ends it.
fn after_balanced(inner: &str, open: char, close: char) -> Option<&str> {
    let mut depth = 1usize;
    for (at, c) in inner.char_indices() {
        if c == open {
            depth += 1;
        } else if c == close {
            depth -= 1;
            if depth == 0 {
                return Some(&inner[at + close.len_utf8()..]);
            }
        }
    }
    None
}

/// What follows a variable whose `$` came just before `name`: `$TOKEN`,
/// `$db_password`, `$1`, `$env:API_KEY`, an escaped `$$TOKEN`, a member of one
/// (`$this->token`).
fn strip_variable<'a>(name: &'a str, key: &str) -> Option<&'a str> {
    let name = name.strip_prefix('$').unwrap_or(name);
    let name = name.strip_prefix("env:").unwrap_or(name);
    let (word, mut after) = split_word(name);
    if !is_variable_name(word, key) {
        return None;
    }
    while let Some(member) = after.strip_prefix("->") {
        let (word, rest) = split_word(member);
        if !starts_a_name(word) || word.contains(|c: char| c.is_ascii_digit()) {
            break;
        }
        after = rest;
    }
    Some(after)
}

/// Whether `word`, found after a `$`, is a variable's name and not the rest of
/// a password: `TOKEN`, `gh_token`, `password` or a script's argument `1`. A
/// name in mixed case (`dbPassword`) says nothing by its shape, so it has to
/// name what `key` does; `uperSecret` for a `password` does not.
fn is_variable_name(word: &str, key: &str) -> bool {
    if !starts_a_name(word) {
        return word.len() == 1 && word.as_bytes()[0].is_ascii_digit();
    }
    let has = |class: fn(&char) -> bool| word.chars().any(|c| class(&c));
    let digits = has(char::is_ascii_digit);
    match (has(char::is_ascii_uppercase), has(char::is_ascii_lowercase)) {
        (_, false) => true,
        (false, true) => !digits || word.contains('_'),
        (true, true) => {
            let plain = |name: &str| name.to_ascii_lowercase().replace(['_', '-'], "");
            !digits && plain(word).contains(&plain(key))
        }
    }
}

/// What follows a printf verb (`%s`), a Python field (`%(password)s`) or a
/// Windows variable (`%DB_PASSWORD%`) whose `%` came just before `verb`.
fn strip_format_verb(verb: &str) -> Option<&str> {
    if let Some(rest) = verb.strip_prefix(['s', 'd', 'v', 'q', 'x', '@'])
        && !rest.starts_with(is_word_char)
    {
        return Some(rest);
    }
    if let Some(field) = verb.strip_prefix('(') {
        let (_, rest) = field.split_once(')')?;
        return rest.strip_prefix(['s', 'r', 'd']);
    }
    let (word, rest) = split_word(verb);
    starts_a_name(word)
        .then(|| rest.strip_prefix('%'))
        .flatten()
}

/// What follows a format string's field whose `{` came just before `field`:
/// `{}`, `{0}`, `{password}`, `{cfg.password!r}`, `{token:?}`.
fn strip_format_field(field: &str) -> Option<&str> {
    let path = field
        .find(|c| !(is_word_char(c) || matches!(c, '.' | '-')))
        .unwrap_or(field.len());
    let (name, rest) = field.split_at(path);
    let index = name.chars().all(|c| c.is_ascii_digit());
    if !(starts_a_name(name) || index) {
        return None;
    }
    if rest.is_empty() {
        return (!name.is_empty()).then_some(rest);
    }
    if let Some(after) = rest.strip_prefix('}') {
        return Some(after);
    }
    let spec = rest.strip_prefix([':', '!'])?;
    let end = spec.find(|c: char| c == '{' || c == '}' || c == '"' || c.is_whitespace())?;
    spec[end..].strip_prefix('}')
}

/// Unquoted source expressions such as `self.password`, `config::TOKEN`,
/// `args->token`, `read(path)` or `secrets[0]`. Quoted literals never count.
fn looks_like_code_expression(value: &str) -> bool {
    if value.contains("::") || value.contains("->") || value.contains(['(', ')', '[']) {
        return true;
    }
    // A dotted path of identifiers is code; a dotted token with digit-led
    // segments or random mixed characters is a credential.
    let is_identifier_path = value.contains('.')
        && value.split('.').all(|segment| {
            let mut chars = segment.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        });
    is_identifier_path || (value.contains('.') && !looks_high_entropy(value))
}

/// Whether `text`, the rest of a line starting at an unquoted value, begins
/// with a type expression such as `Option<String>,`, `CancellationToken)` or
/// `std::sync::Arc<Mutex<Vec<u8>>>;`: a path whose last segment is a CamelCase
/// identifier, optional balanced `<...>` generics, then a character that ends a
/// type in a declaration (`,` `)` `>` `;` `{` `}` `=`) or the end of the line.
/// A credential is never mistaken for one: a CamelCase identifier holds no
/// digits and does not alternate case from one letter to the next.
fn starts_with_type_expression(text: &str) -> bool {
    let mut rest = text;
    let last = loop {
        let end = rest.find(|c: char| !is_word_char(c)).unwrap_or(rest.len());
        let (segment, after) = rest.split_at(end);
        match after.strip_prefix("::") {
            Some(next) => rest = next,
            None => {
                rest = after;
                break segment;
            }
        }
    };
    if !is_camel_case_identifier(last) {
        return false;
    }
    if let Some(generics) = rest.strip_prefix('<') {
        let mut depth = 1usize;
        let mut close = None;
        for (at, c) in generics.char_indices() {
            match c {
                '<' => depth += 1,
                '>' => {
                    depth -= 1;
                    if depth == 0 {
                        close = Some(at + 1);
                        break;
                    }
                }
                c if is_word_char(c) || matches!(c, ':' | ',' | ' ' | '&' | '\'') => {}
                _ => return false,
            }
        }
        let Some(close) = close else {
            return false;
        };
        rest = &generics[close..];
    }
    matches!(
        rest.trim_start_matches([' ', '\t']).chars().next(),
        None | Some(',' | ')' | '>' | ';' | '{' | '}' | '=' | '\r' | '\n')
    )
}

/// `CancellationToken`, `ApiKeyProvider`, `HTTPClient`: letters only, an
/// uppercase start, and mostly runs of the same case. `Zk3Qf9Xt` and
/// `ZkQfXtMpVlNr` are token-shaped, not type-shaped.
fn is_camel_case_identifier(word: &str) -> bool {
    let mut chars = word.chars();
    if !chars.next().is_some_and(|c| c.is_ascii_uppercase())
        || !word.chars().all(|c| c.is_ascii_alphabetic())
        || !word.chars().any(|c| c.is_ascii_lowercase())
    {
        return false;
    }
    let case_switches = word
        .as_bytes()
        .windows(2)
        .filter(|pair| pair[0].is_ascii_uppercase() != pair[1].is_ascii_uppercase())
        .count();
    case_switches * 2 < word.len()
}

fn should_redact_assignment(key: &str, value: &str, unquoted: bool) -> bool {
    let trimmed = value.trim();
    if trimmed.len() < MIN_SECRET_CHARS {
        return false;
    }
    if is_reference(trimmed, key) || trimmed.starts_with("env:") {
        return false;
    }
    if unquoted && looks_like_code_expression(trimmed) {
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

    let key_upper = key.to_ascii_uppercase().replace('-', "_");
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
        // Uppercase env-style keys, hyphenated names of a credential
        // (`X-API-Key`, `client-secret`) and quoted literals redact outright;
        // any other unquoted value needs mixed characters or high entropy. A
        // lowercase `next-token` is as often a cursor or a design token, where
        // a header is written `Private-Token`.
        let names_a_credential = key.contains('-')
            && (key_upper.starts_with("X_")
                || key_upper.ends_with("AUTH_TOKEN")
                || !key_upper.ends_with("TOKEN")
                || key.contains(|c: char| c.is_ascii_uppercase()));
        let is_env_key = key
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_');
        // A quoted literal assigned to a secret-named key is a secret whatever
        // its shape: `"password": "correct horse battery staple"`.
        if is_env_key || !unquoted || names_a_credential {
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
    fn a_line_redactor_redacts_an_assignment_whose_value_is_on_a_later_line() {
        let text = "db:\n  password:\n\n    hunter2hunter2\n  name: builder-app-name\n";
        let whole = redact_secrets(text).into_owned();
        let mut redactor = LineRedactor::default();
        let lines: Vec<String> = text
            .split('\n')
            .map(|line| redactor.redact_line(line).into_owned())
            .collect();
        assert_eq!(lines.join("\n"), whole);
        assert!(!whole.contains("hunter2hunter2"), "{whole}");
        assert!(whole.contains("builder-app-name"), "{whole}");

        // A short or placeholder value on the next line is kept, as it is in whole text.
        let mut redactor = LineRedactor::default();
        assert_eq!(redactor.redact_line("token ="), "token =");
        assert_eq!(redactor.redact_line("  ${TOKEN}"), "  ${TOKEN}");
        assert_eq!(redactor.redact_line("plain text here"), "plain text here");
    }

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
                     BUILDOG_BASIC_AUTH=admin:supersecretpass\n\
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
            redacted.contains("BUILDOG_BASIC_AUTH=[REDACTED:SECRET]"),
            "{redacted}"
        );
        // Normal identifiers and placeholders stay intact.
        assert!(redacted.contains("SORT_KEY=created_at_timestamp"));
        assert!(redacted.contains("let token = parse_token(input);"));
        assert!(redacted.contains("API_KEY=your_api_key_here"));
    }

    #[test]
    fn pem_block_is_redacted_whole_and_keeps_its_line_count() {
        let source = "before\n-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1rZXk\nAAAAB3NzaC1yc2E\n-----END OPENSSH PRIVATE KEY-----\nafter";
        let redacted = redact_secrets(source);
        assert!(!redacted.contains("b3BlbnNzaC1rZXk"), "{redacted}");
        assert_eq!(redacted.lines().count(), source.lines().count());
        let lines: Vec<&str> = redacted.lines().collect();
        assert_eq!(lines[0], "before");
        assert_eq!(lines[1], "[REDACTED:PEM_PRIVATE_KEY]");
        assert_eq!(lines[5], "after");
    }

    #[test]
    fn source_expressions_are_not_mistaken_for_secrets() {
        for code in [
            "password: self.password,",
            "token: args.token_value,",
            "api_key: self.config.api_key.clone(),",
            "let secret = std::env::var(name);",
            "password_file: args.password_file_path,",
            "let token = creds->access_token;",
            "secret = secrets[index_value]",
        ] {
            assert!(
                matches!(redact_secrets(code), Cow::Borrowed(_)),
                "{code} was redacted"
            );
        }
    }

    #[test]
    fn quoted_literals_and_high_entropy_tokens_stay_redacted() {
        for secret in [
            "password = \"hunter2(real)pass\"",
            "PASSWORD=Zk3.9fQ.xT2mP7vL4n",
            "db_password: \"self.password\"",
        ] {
            assert!(contains_secret(secret), "{secret} was not redacted");
        }
    }

    #[test]
    fn url_userinfo_redacts_only_the_password() {
        let redacted =
            redact_secrets("DATABASE_URL=postgres://app_user:hunter2pass@db.internal:5432/app");
        assert_eq!(
            redacted,
            "DATABASE_URL=postgres://app_user:[REDACTED:URL_PASSWORD]@db.internal:5432/app"
        );
        for harmless in [
            "https://example.com:8080/path@x",
            "ssh://git@github.com/org/repo",
            "postgres://user:${DB_PASSWORD}@host/db",
            "postgres://user:<password>@host/db",
        ] {
            assert!(
                matches!(redact_secrets(harmless), Cow::Borrowed(_)),
                "{harmless} was redacted"
            );
        }
    }

    #[test]
    fn provider_token_formats_are_redacted_and_lookalikes_are_not() {
        // The Slack fixtures are split so secret scanners do not take them for live tokens.
        let secrets = [
            (
                concat!("xoxb", "-123456789012-abcdefghijklmnop"),
                "[REDACTED:SLACK_TOKEN]",
            ),
            (
                concat!("xoxp", "-123456789012-abcdefghijklmnop"),
                "[REDACTED:SLACK_TOKEN]",
            ),
            ("sk_live_abcdefghijklmnop1234", "[REDACTED:STRIPE_KEY]"),
            ("rk_live_abcdefghijklmnop1234", "[REDACTED:STRIPE_KEY]"),
            (
                "AIzaSyA1234567890abcdefghijklmnopqrstuv",
                "[REDACTED:GOOGLE_API_KEY]",
            ),
            (
                "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dBjftJeZ4CVPmB92K27uhbUJU1p1r",
                "[REDACTED:JWT]",
            ),
            ("glpat-abcdefghij1234567890", "[REDACTED:GITLAB_TOKEN]"),
        ];
        for (secret, label) in secrets {
            let text = format!("value {secret} end");
            assert_eq!(
                redact_secrets(&text),
                format!("value {label} end"),
                "{secret}"
            );
        }
        for harmless in [
            "xoxb-short",
            "sk_test_abcdefghijklmnop1234",
            "AIzaShort",
            "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIx",
            "glpat-short",
            "the xoxo-hugs-and-kisses token",
        ] {
            assert!(
                matches!(redact_secrets(harmless), Cow::Borrowed(_)),
                "{harmless} was redacted"
            );
        }
    }

    #[test]
    fn type_annotations_are_not_mistaken_for_secrets() {
        for code in [
            "pub password: Option<String>,",
            "pub token: CancellationToken,",
            "api_key: ApiKeyProvider,",
            "password: SecretString,",
            "fn new(token: CancellationToken) -> Self {",
            "password: HashMap<String, String>,",
            "token: std::sync::Arc<Mutex<TokenSource>>;",
            "password: SecretString = Default::default()",
            "struct Login { password: SecretString }",
            "secret: HTTPClientFactory",
            "pub api_key: Option<ApiKeyProvider>\r\n",
        ] {
            assert!(
                matches!(redact_secrets(code), Cow::Borrowed(_)),
                "{code} was redacted"
            );
        }
    }

    #[test]
    fn token_shaped_values_are_redacted_even_where_a_type_could_stand() {
        for secret in [
            "token: Zk3Qf9Xt2Mp7Vl4N,",
            "api_key: AbCd1234EfGh5678,",
            "password: ZkQfXtMpVlNrBcDw;",
            "password: Option<String>x7Qm2Zp9Lk4Wv8",
            "SECRET_TOKEN=CancellationToken",
        ] {
            assert!(contains_secret(secret), "{secret} was not redacted");
        }
    }

    #[test]
    fn json_and_yaml_quoted_keys_are_redacted() {
        for (input, expected) in [
            (
                r#""password": "s3cr3tValue99xx""#,
                r#""password": "[REDACTED:SECRET]""#,
            ),
            (
                r#"{"api_key": "abcdef1234567890abcdef"}"#,
                r#"{"api_key": "[REDACTED:SECRET]"}"#,
            ),
            (
                r#"password: "correct horse battery staple""#,
                r#"password: "[REDACTED:SECRET]""#,
            ),
            (
                "'token': 'aB3dE6gH9jK2mN5p'",
                "'token': '[REDACTED:SECRET]'",
            ),
            (
                r#""db_password" : "hunter2hunter2""#,
                r#""db_password" : "[REDACTED:SECRET]""#,
            ),
        ] {
            assert_eq!(redact_secrets(input), expected, "{input}");
        }
        for harmless in [
            r#""password": "${DB_PASSWORD}""#,
            r#""password": """#,
            r#""api_key": "your_api_key_here""#,
            r#""token_count": "123456789""#,
            r#""sort_key": "created_at_timestamp""#,
            r#""password": "short""#,
        ] {
            assert!(
                matches!(redact_secrets(harmless), Cow::Borrowed(_)),
                "{harmless} was redacted"
            );
        }
    }

    #[test]
    fn url_userinfo_covers_an_empty_user_and_an_at_sign_in_the_password() {
        assert_eq!(
            redact_secrets("redis://:pw123456@cache.internal:6379/0"),
            "redis://:[REDACTED:URL_PASSWORD]@cache.internal:6379/0"
        );
        assert_eq!(
            redact_secrets("https://user:p@ss@host.example/x"),
            "https://user:[REDACTED:URL_PASSWORD]@host.example/x"
        );
        for harmless in [
            "http://:8080/path",
            "redis://cache.internal:6379/0",
            "redis://:${REDIS_PASSWORD}@host",
        ] {
            assert!(
                matches!(redact_secrets(harmless), Cow::Borrowed(_)),
                "{harmless} was redacted"
            );
        }
    }

    #[test]
    fn pgp_and_unterminated_private_blocks_are_redacted_keeping_lines() {
        let pgp = "x\n-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nlQdGBF4AAAA\n=abcd\n-----END PGP PRIVATE KEY BLOCK-----\ny";
        let redacted = redact_secrets(pgp);
        assert!(!redacted.contains("lQdGBF4AAAA"), "{redacted}");
        assert_eq!(redacted.lines().count(), pgp.lines().count());
        assert!(redacted.ends_with("\ny"), "{redacted}");

        for unterminated in [
            "before\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\nmoreBody\n",
            "before\n-----BEGIN PGP PRIVATE KEY BLOCK-----\nlQdGBF4AAAA\nmoreBody",
        ] {
            let redacted = redact_secrets(unterminated);
            assert!(
                !redacted.contains("MIIEpAIBAAKCAQEA") && !redacted.contains("lQdGBF4AAAA"),
                "{redacted}"
            );
            assert!(!redacted.contains("moreBody"), "{redacted}");
            assert_eq!(
                redacted.matches('\n').count(),
                unterminated.matches('\n').count()
            );
            assert!(redacted.starts_with("before\n[REDACTED:PEM_PRIVATE_KEY]"));
        }

        // A YAML block scalar holding a key is covered by its BEGIN line.
        let yaml = "private_key: |\n  -----BEGIN PRIVATE KEY-----\n  MIIEvQIBADAN\n  -----END PRIVATE KEY-----\nnext: 1";
        let redacted = redact_secrets(yaml);
        assert!(!redacted.contains("MIIEvQIBADAN"), "{redacted}");
        assert!(redacted.ends_with("next: 1"), "{redacted}");

        // A public key block is not private material.
        let public =
            "-----BEGIN PGP PUBLIC KEY BLOCK-----\nmQINBF4\n-----END PGP PUBLIC KEY BLOCK-----";
        assert!(matches!(redact_secrets(public), Cow::Borrowed(_)));
    }

    #[test]
    fn clean_text_returns_borrowed_without_allocation() {
        let clean = "fn main() { println!(\"hello world\"); }";
        assert!(!contains_secret(clean));
        assert!(matches!(redact_secrets(clean), Cow::Borrowed(_)));
    }

    #[test]
    fn redacts_basic_auth_and_hyphenated_secret_headers() {
        let basic = "Authorization: Basic dXNlcjpzZWNyZXRwYXNz\nProxy-Authorization: Basic YWRtaW46cGFzc3dvcmQ=";
        let redacted = redact_secrets(basic);
        assert_eq!(
            redacted,
            "Authorization: Basic [REDACTED:BASIC_AUTH]\nProxy-Authorization: Basic [REDACTED:BASIC_AUTH]"
        );
        assert_eq!(
            redact_secrets(r#"{"Authorization": "Basic dXNlcjpzZWNyZXQ="}"#),
            r#"{"Authorization": "Basic [REDACTED:BASIC_AUTH]"}"#
        );
        // Harmless prose and placeholders are untouched.
        for harmless in [
            "Basic authentication is disabled",
            "Authorization: Basic ${BASIC_CREDS}",
            "Authorization: Basic <base64>",
        ] {
            assert!(
                matches!(redact_secrets(harmless), Cow::Borrowed(_)),
                "{harmless} was redacted"
            );
        }

        // Hyphenated headers like X-API-Key and X-Auth-Token are redacted.
        for (input, expected) in [
            (
                "X-API-Key: supersecretkey123",
                "X-API-Key: [REDACTED:SECRET]",
            ),
            (
                "X-Auth-Token: aB3dE6gH9jK2mN5p",
                "X-Auth-Token: [REDACTED:SECRET]",
            ),
            ("api-key: my-secret-value", "api-key: [REDACTED:SECRET]"),
        ] {
            assert_eq!(redact_secrets(input), expected, "{input}");
        }
        // Generic hyphenated non-secret keys and template placeholders stay intact.
        for harmless in [
            "sort-key: created_at_timestamp",
            "X-API-Key: ${API_KEY}",
            "X-API-Key: $API_KEY",
            "X-API-Key: your_api_key_here",
        ] {
            assert!(
                matches!(redact_secrets(harmless), Cow::Borrowed(_)),
                "{harmless} was redacted"
            );
        }
    }

    #[test]
    fn dollar_and_percent_prefixed_real_secrets_are_redacted_while_templates_stay_intact() {
        let bcrypt = "$2b$12$R9h/cIPz0gi.URNNX3kh2OPST9/PgBkqquzi.Ss7KIUgO2t0jWMUW";
        let bcrypt_line = format!("PASSWORD={bcrypt}");
        assert_eq!(redact_secrets(&bcrypt_line), "PASSWORD=[REDACTED:SECRET]");
        assert_eq!(
            redact_secrets("postgres://user:$uperSecret@db.internal/app"),
            "postgres://user:[REDACTED:URL_PASSWORD]@db.internal/app"
        );
        assert_eq!(
            redact_secrets("postgres://user:%21SuperSecret@db.internal/app"),
            "postgres://user:[REDACTED:URL_PASSWORD]@db.internal/app"
        );
        assert_eq!(
            redact_secrets("DB_PASSWORD=$uperSecret123"),
            "DB_PASSWORD=[REDACTED:SECRET]"
        );
        assert_eq!(
            redact_secrets("DB_PASSWORD=%21SuperSecret"),
            "DB_PASSWORD=[REDACTED:SECRET]"
        );

        // Template variables and env references still stay untouched.
        for template in [
            "DB_PASSWORD=$HOME",
            "DB_PASSWORD=$DB_PASSWORD",
            "DB_PASSWORD=${DB_PASSWORD}",
            "DB_PASSWORD=${DB_PASSWORD:-fallback}",
            "DB_PASSWORD=%DB_PASSWORD%",
            "DB_PASSWORD=%(password)s",
            "postgres://user:$DB_PASSWORD@host/db",
            "postgres://user:${DB_PASSWORD}@host/db",
            "postgres://user:%DB_PASSWORD%@host/db",
            "postgres://user:<password>@host/db",
        ] {
            assert!(
                matches!(redact_secrets(template), Cow::Borrowed(_)),
                "{template} was redacted"
            );
        }
    }

    #[test]
    fn references_to_a_secret_stay_readable_and_editable() {
        for line in [
            r#"token: "${{ secrets.GITHUB_TOKEN }}""#,
            "GITHUB_TOKEN: ${{ secrets.GITHUB_TOKEN }}",
            "NPM_TOKEN: ${{secrets.NPM_TOKEN}}",
            r#"password = "${var.db_password}""#,
            r#"password="${project.property}""#,
            "password: ${spring.datasource.password}",
            r#"password: "{{ .Values.db.password }}""#,
            r#"password: "{{ lookup('env', 'DB_PASSWORD') }}""#,
            r#"password: "{{ db.password | b64encode }}""#,
            r#"TOKEN="$token_value""#,
            r#"API_KEY="$api_key""#,
            "export GITHUB_TOKEN=$gh_token",
            "DB_PASSWORD=$db_password2",
            r#"TOKEN="${1:?usage: deploy TOKEN}""#,
            r#"TOKEN="${TOKEN:-${CI_TOKEN:-}}""#,
            r#"PASSWORD="$(cat /run/secrets/db)""#,
            r#"password = "$dbPassword""#,
            r#"$token = "$this->token""#,
            r#"$API_KEY = "$env:API_KEY""#,
            "login(password: $password) { id }",
            r#""password": "%s:%s:%s""#,
            r#"password = "{user}:{password!r}""#,
            r#"AUTH_TOKEN="$user:$password""#,
            r#"psql "postgres://$db_user:$db_password@localhost/app""#,
            "const url = `postgres://${user}:${cfg.password}@${host}/db`",
            r#"format!("postgres://{user}:{password}@{host}/db")"#,
            "next-token: pagination-cursor",
        ] {
            assert!(
                matches!(redact_secrets(line), Cow::Borrowed(_)),
                "{line} became {}",
                redact_secrets(line)
            );
        }
    }

    #[test]
    fn a_secret_that_only_starts_like_a_reference_is_redacted() {
        for value in [
            "$uperSecret123",
            "$uperSecretPassphrase",
            "$dbPassword2024",
            "$ecret99password",
            "$6$rounds=5000$saltsalt$Zk3Qf9XtLm2Np7Rs",
            "$argon2id$v=19$m=65536,t=3,p=4$c29tZXNhbHQ",
            "${9f8e7d6c5b4a}",
            "$HOME-Zk3Qf9XtLm2Np7Rs",
            "${PREFIX}Zk3Qf9XtLm2Np7Rs",
            "{{ prefix }}Zk3Qf9XtLm2Np7Rs",
            "%s3cretPassw0rd",
            "%p@ssword-2024",
            "{9f8e7d6c5b4a!}",
        ] {
            let line = format!("password = \"{value}\"");
            assert_eq!(
                redact_secrets(&line),
                "password = \"[REDACTED:SECRET]\"",
                "{value}"
            );
        }
        for key in [
            "client-secret",
            "PRIVATE-TOKEN",
            "Private-Token",
            "x-vault-token",
        ] {
            assert_eq!(
                redact_secrets(&format!("{key}: plain-words-only")),
                format!("{key}: [REDACTED:SECRET]")
            );
        }
    }

    #[test]
    fn redact_json_value_redacts_in_place_without_failing_open() {
        let mut value = serde_json::json!({
            "message": "bad \"quoted\" token=sk-ant-api03-abcdefghijklmnop1234567890\n-----BEGIN RSA PRIVATE KEY-----\nMIIEpAIBAAKCAQEA\n-----END RSA PRIVATE KEY-----",
            "nested": [{"api_key": "plain-secret-value-12345", "ok": "hello"}],
            "count": 42
        });
        redact_json_value(&mut value);
        let msg = value["message"].as_str().unwrap();
        assert!(!msg.contains("sk-ant-api03"), "{msg}");
        assert!(!msg.contains("MIIEpAIBAAKCAQEA"), "{msg}");
        assert!(msg.contains("[REDACTED:ANTHROPIC_KEY]"), "{msg}");
        assert!(msg.contains("[REDACTED:PEM_PRIVATE_KEY]"), "{msg}");
        assert_eq!(value["nested"][0]["api_key"], "[REDACTED:SECRET]");
        assert_eq!(value["nested"][0]["ok"], "hello");
        assert_eq!(value["count"], 42);
    }

    #[test]
    fn redact_json_value_redacts_authorization_and_proxy_authorization_headers() {
        let mut value = serde_json::json!({
            "headers": {
                "Authorization": "Basic dXNlcjpzZWNyZXQ=",
                "Proxy-Authorization": "Basic cHJveHk6c2VjcmV0",
                "authorization": "Bearer short-secret",
                "raw": {
                    "Authorization": "raw-credential-value"
                },
                "template": {
                    "Authorization": "Bearer ${API_TOKEN}",
                    "Proxy-Authorization": "${PROXY_AUTH}"
                }
            }
        });
        redact_json_value(&mut value);
        assert_eq!(
            value["headers"]["Authorization"],
            "Basic [REDACTED:BASIC_AUTH]"
        );
        assert_eq!(
            value["headers"]["Proxy-Authorization"],
            "Basic [REDACTED:BASIC_AUTH]"
        );
        assert_eq!(
            value["headers"]["authorization"],
            "Bearer [REDACTED:BEARER_TOKEN]"
        );
        assert_eq!(
            value["headers"]["raw"]["Authorization"],
            "[REDACTED:SECRET]"
        );
        assert_eq!(
            value["headers"]["template"]["Authorization"],
            "Bearer ${API_TOKEN}"
        );
        assert_eq!(
            value["headers"]["template"]["Proxy-Authorization"],
            "${PROXY_AUTH}"
        );
    }
}
