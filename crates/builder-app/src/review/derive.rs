//! Items the diff itself calls for: each new command, flag, setting,
//! environment variable or public symbol must be wired in, and a reviewer
//! that reads only the diff never checks that. Found by reading the added
//! lines, without parsing: a missed symbol only means one item fewer.

use std::collections::BTreeSet;

/// Derived items, at most.
pub const MAX_ITEMS: usize = 24;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Command,
    Flag,
    Setting,
    Environment,
    Symbol,
}

/// The derived items for unified diff `diff`, commands first, each naming
/// the file that adds it.
pub fn items(diff: &str) -> Vec<String> {
    let mut found: BTreeSet<(Kind, String, String)> = BTreeSet::new();
    let mut file = String::new();
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            file = path.strip_prefix("b/").unwrap_or(path).trim().to_owned();
            continue;
        }
        let Some(added) = line.strip_prefix('+') else {
            continue;
        };
        if file == "/dev/null" || is_test_path(&file) {
            continue;
        }
        let code = added.trim();
        if code.starts_with("//") || code.starts_with('#') && !file.ends_with(".rs") {
            continue;
        }
        for command in commands(code) {
            found.insert((Kind::Command, command, file.clone()));
        }
        for flag in flags(code) {
            found.insert((Kind::Flag, flag, file.clone()));
        }
        for variable in environment(code) {
            found.insert((Kind::Environment, variable, file.clone()));
        }
        if file.ends_with(".rs") {
            if let Some(symbol) = rust_symbol(code) {
                found.insert((Kind::Symbol, symbol, file.clone()));
            }
            if file.contains("builder-config/")
                && let Some(field) = setting(code)
            {
                found.insert((Kind::Setting, field, file.clone()));
            }
        } else if file.ends_with(".js")
            && let Some(symbol) = js_function(code)
        {
            found.insert((Kind::Symbol, symbol, file.clone()));
        }
    }
    // One item per name: the first file that adds it.
    let mut named = BTreeSet::new();
    found
        .into_iter()
        .filter(|(kind, name, _)| named.insert((kind.clone(), name.clone())))
        .take(MAX_ITEMS)
        .map(|(kind, name, file)| match kind {
            Kind::Command => format!(
                "New command `{name}` ({file}): dispatched, in the command table and help, documented, tested, and on remote and web where its siblings are."
            ),
            Kind::Flag => format!(
                "New flag `{name}` ({file}): parsed, has an effect, documented and tested."
            ),
            Kind::Setting => format!(
                "New setting `{name}` ({file}): read where it should take effect, defaulted, validated, documented."
            ),
            Kind::Environment => format!(
                "New environment variable `{name}` ({file}): read where it should be, documented."
            ),
            Kind::Symbol => format!(
                "New `{name}` ({file}): called from where it is needed (search for its callers), tested."
            ),
        })
        .collect()
}

fn is_test_path(path: &str) -> bool {
    path.starts_with("tests/")
        || path.contains("/tests/")
        || path.ends_with("tests.rs")
        || path.ends_with("_test.rs")
        || path.ends_with(".test.cjs")
        || path.ends_with(".test.js")
}

/// `"/name"` literals where a command is dispatched or listed.
fn commands(code: &str) -> Vec<String> {
    if !(code.contains("row(")
        || code.contains("starts_with(")
        || code.contains("==")
        || code.contains("=>"))
    {
        return Vec::new();
    }
    literals(code)
        .filter_map(|literal| {
            let name = literal.strip_prefix('/')?;
            let word = name.split(' ').next().unwrap_or_default();
            (!word.is_empty()
                && word.len() <= 24
                && word.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
            .then(|| format!("/{word}"))
        })
        .collect()
}

/// `"--name"` literals and clap's `long = "name"`.
fn flags(code: &str) -> Vec<String> {
    let mut flags: Vec<String> = literals(code)
        .filter(|literal| {
            literal.len() > 3
                && literal.starts_with("--")
                && literal[2..]
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        .map(str::to_owned)
        .collect();
    if let Some(rest) = code.split("long = \"").nth(1)
        && let Some(name) = rest.split('"').next()
        && !name.is_empty()
    {
        flags.push(format!("--{name}"));
    }
    flags
}

/// Names read with `env::var("NAME")` or `process.env.NAME`.
fn environment(code: &str) -> Vec<String> {
    let mut names = Vec::new();
    for marker in ["var(\"", "var_os(\""] {
        for part in code.split(marker).skip(1) {
            if let Some(name) = part.split('"').next()
                && is_env_name(name)
            {
                names.push(name.to_owned());
            }
        }
    }
    for part in code.split("process.env.").skip(1) {
        let name: String = part
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if is_env_name(&name) {
            names.push(name);
        }
    }
    names
}

fn is_env_name(name: &str) -> bool {
    name.len() >= 3
        && name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// A public Rust function, type, trait or constant this line declares.
fn rust_symbol(code: &str) -> Option<String> {
    let rest = code.strip_prefix("pub")?;
    let rest = if rest.starts_with('(') {
        rest.split_once(')')?.1
    } else {
        rest
    };
    let words: Vec<&str> = rest.split_whitespace().collect();
    // Qualifiers before `fn`: `pub const fn`, `pub async unsafe fn`.
    let qualifiers = words
        .iter()
        .take_while(|word| matches!(**word, "async" | "unsafe" | "const" | "extern" | "\"C\""))
        .count();
    let start = if words.get(qualifiers) == Some(&"fn") {
        qualifiers
    } else {
        0
    };
    let keyword = *words.get(start)?;
    if !matches!(
        keyword,
        "fn" | "struct" | "enum" | "trait" | "const" | "static" | "type"
    ) {
        return None;
    }
    let name: String = words
        .get(start + 1)?
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// A public field of a configuration struct: `pub name: Type,`.
fn setting(code: &str) -> Option<String> {
    let rest = code.strip_prefix("pub ")?;
    let (name, kind) = rest.split_once(':')?;
    let name = name.trim();
    (!kind.trim().is_empty()
        && !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
    .then(|| name.to_owned())
}

/// A JavaScript function this line declares.
fn js_function(code: &str) -> Option<String> {
    let rest = code.strip_prefix("export ").unwrap_or(code);
    let rest = rest.strip_prefix("async ").unwrap_or(rest);
    let rest = rest.strip_prefix("function ")?;
    let name: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_' || *c == '$')
        .collect();
    (!name.is_empty()).then_some(name)
}

/// The double-quoted string literals on `code`.
fn literals(code: &str) -> impl Iterator<Item = &str> {
    code.split('"').skip(1).step_by(2)
}
