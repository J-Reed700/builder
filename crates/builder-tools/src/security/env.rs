//! Subprocess environment scrubbing.
//!
//! Child processes (`sh -c`, background shells, LSP servers, hooks, git) must
//! never inherit host secrets such as API keys, tokens, or auth credentials.
//! We clear the environment and pass only an explicit safe allowlist, further
//! gated by an explicit secret-pattern deny list.

use std::ffi::{OsStr, OsString};

/// Variables passed through to every child process.
///
/// The proxy variables are passed unchanged, userinfo included
/// (`http://user:pass@proxy:3128`): builds behind an authenticated proxy fail
/// without it. This is a decided trade-off, not an oversight. The credential
/// is masked wherever tool output shows it, because the URL-userinfo pattern in
/// [`crate::security::redact`] redacts the password; a command that deliberately encodes
/// the variable before printing it can still leak it.
const ALLOWED_EXACT: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "COLORTERM",
    "LANG",
    "LANGUAGE",
    "TMPDIR",
    "TMP",
    "TEMP",
    "CARGO_HOME",
    "CARGO_TARGET_DIR",
    "RUSTUP_HOME",
    "RUSTFLAGS",
    "RUSTDOCFLAGS",
    "RUST_BACKTRACE",
    "RUST_LOG",
    "GOPATH",
    "GOMODCACHE",
    "GOCACHE",
    "GOROOT",
    "VIRTUAL_ENV",
    "CONDA_PREFIX",
    "PYTHONPATH",
    "NODE_PATH",
    "NVM_DIR",
    "JAVA_HOME",
    // C/C++ toolchain
    "CC",
    "CXX",
    "AR",
    "PKG_CONFIG_PATH",
    // Network: proxies and CA bundles (matching is case-insensitive, so the
    // lowercase `http_proxy` forms are covered too)
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NPM_CONFIG_CACHE",
    "PNPM_HOME",
    "PWD",
    "OLDPWD",
    "NO_COLOR",
    "CLICOLOR",
    "CLICOLOR_FORCE",
    "FORCE_COLOR",
    "TZ",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "HOSTNAME",
    // Windows runtime essentials
    "SYSTEMROOT",
    "COMSPEC",
    "PATHEXT",
    "WINDIR",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    "PROGRAMDATA",
    "HOMEDRIVE",
    "HOMEPATH",
];

const ALLOWED_PREFIXES: &[&str] = &["LC_", "XDG_"];

const DENIED_SUBSTRINGS: &[&str] = &[
    "_API_KEY",
    "_TOKEN",
    "_SECRET",
    "_PASSWORD",
    "_PASSWD",
    "_PRIVATE_KEY",
    "_CREDENTIAL",
    "_CREDENTIALS",
    "BASIC_AUTH",
    "AUTH_HEADER",
];

const DENIED_PREFIXES: &[&str] = &[
    "AWS_",
    "ANTHROPIC_",
    "OPENAI_",
    "GEMINI_",
    "GOOGLE_API",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_TOKEN",
    "HF_TOKEN",
    "BUILDOG_BASIC_AUTH",
    "BUILDOG_GATEWAY_",
    "BUILDER_BASIC_AUTH",
    "BUILDER_GATEWAY_",
    "STRATA_",
    "LLAMA_GATE_",
];

/// Returns true if an environment variable name is safe to pass to child processes.
pub fn is_allowed_env_key(key: &OsStr) -> bool {
    let Some(name) = key.to_str() else {
        return false;
    };
    let upper = name.to_ascii_uppercase();

    // Explicit secret deny patterns always win.
    if DENIED_PREFIXES.iter().any(|p| upper.starts_with(p)) {
        return false;
    }
    if DENIED_SUBSTRINGS.iter().any(|s| upper.contains(s)) {
        return false;
    }
    if matches!(
        upper.as_str(),
        "API_KEY" | "TOKEN" | "SECRET" | "PASSWORD" | "PASSWD" | "PRIVATE_KEY"
    ) {
        return false;
    }

    // Explicit safe allowlist.
    if ALLOWED_EXACT.iter().any(|allowed| upper == *allowed) {
        return true;
    }
    ALLOWED_PREFIXES
        .iter()
        .any(|prefix| upper.starts_with(prefix))
}

/// Filter an arbitrary iterator of environment pairs through the safe allowlist.
pub fn filter_env<I, K, V>(vars: I) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (K, V)>,
    K: Into<OsString>,
    V: Into<OsString>,
{
    vars.into_iter()
        .filter_map(|(k, v)| {
            let k = k.into();
            if is_allowed_env_key(&k) {
                Some((k, v.into()))
            } else {
                None
            }
        })
        .collect()
}

/// Collect the current process environment scrubbed through the safe allowlist.
pub fn scrubbed_env() -> Vec<(OsString, OsString)> {
    filter_env(std::env::vars_os())
}

/// Clear all inherited environment variables on `command` and populate only
/// allowlisted non-secret variables from the current process environment.
pub fn apply_scrubbed_env(command: &mut tokio::process::Command) {
    command.env_clear();
    command.envs(scrubbed_env());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowlist_keeps_toolchain_vars_and_strips_all_secrets() {
        let input = [
            ("PATH", "/usr/bin:/bin"),
            ("HOME", "/home/user"),
            ("USER", "user"),
            ("LC_ALL", "C.UTF-8"),
            ("XDG_CACHE_HOME", "/home/user/.cache"),
            ("CARGO_HOME", "/home/user/.cargo"),
            ("RUSTUP_HOME", "/home/user/.rustup"),
            ("VIRTUAL_ENV", "/venv"),
            ("GOPATH", "/go"),
            ("NO_COLOR", "1"),
            ("RUSTFLAGS", "-C target-cpu=native"),
            ("CARGO_TARGET_DIR", "/tmp/target"),
            ("CC", "clang"),
            ("https_proxy", "http://proxy:3128"),
            ("NO_PROXY", "localhost"),
            ("SSL_CERT_FILE", "/etc/ssl/cert.pem"),
            ("JAVA_HOME", "/jdk"),
            ("ANTHROPIC_API_KEY", "sk-ant-secret"),
            ("OPENAI_API_KEY", "sk-secret"),
            ("AWS_SECRET_ACCESS_KEY", "aws-secret"),
            ("AWS_ACCESS_KEY_ID", "AKIA..."),
            ("GH_TOKEN", "ghp_secret"),
            ("GITHUB_TOKEN", "ghp_secret"),
            ("BUILDOG_BASIC_AUTH", "user:pass"),
            ("MY_CUSTOM_TOKEN", "tok"),
            ("DB_PASSWORD", "pw"),
            ("XDG_SECRET_TOKEN", "should-be-denied-even-with-xdg-prefix"),
            ("UNLISTED_RANDOM_VAR", "nope"),
        ];
        let filtered: Vec<(String, String)> = filter_env(input)
            .into_iter()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.to_string_lossy().into_owned(),
                )
            })
            .collect();
        let keys: Vec<&str> = filtered.iter().map(|(k, _)| k.as_str()).collect();
        for expected in [
            "PATH",
            "HOME",
            "USER",
            "LC_ALL",
            "XDG_CACHE_HOME",
            "CARGO_HOME",
            "RUSTUP_HOME",
            "VIRTUAL_ENV",
            "GOPATH",
            "NO_COLOR",
            "RUSTFLAGS",
            "CARGO_TARGET_DIR",
            "CC",
            "https_proxy",
            "NO_PROXY",
            "SSL_CERT_FILE",
            "JAVA_HOME",
        ] {
            assert!(keys.contains(&expected), "missing {expected} in {keys:?}");
        }
        for forbidden in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "AWS_ACCESS_KEY_ID",
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "BUILDOG_BASIC_AUTH",
            "MY_CUSTOM_TOKEN",
            "DB_PASSWORD",
            "XDG_SECRET_TOKEN",
            "UNLISTED_RANDOM_VAR",
        ] {
            assert!(!keys.contains(&forbidden), "leaked {forbidden} in {keys:?}");
        }
    }
}
