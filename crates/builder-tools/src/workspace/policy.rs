//! Sensitive secret-file path policy for workspace boundaries.
//!
//! Prevents unapproved `Risk::Read` (and accidental indexing/search/list)
//! access to `.env` files, private keys, and credential files while still
//! allowing safe template files like `.env.example` or public `*.pub` keys.

use std::path::Path;

const SAFE_ENV_SUFFIXES: &[&str] = &[
    ".example",
    ".sample",
    ".template",
    ".dist",
    ".schema",
    ".defaults",
    ".default",
];

const SENSITIVE_EXACT_NAMES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".pgpass",
    ".my.cnf",
    ".htpasswd",
    ".git-credentials",
    "credentials.json",
    "service-account.json",
    "service_account.json",
    "secrets.json",
    "secrets.yaml",
    "secrets.yml",
    "secrets.toml",
    "secrets.env",
    "vault.json",
    "master.key",
    "credentials.yml.enc",
    "id_rsa",
    "id_ed25519",
    "id_ecdsa",
    "id_dsa",
    "id_xmss",
];

const SENSITIVE_EXTENSIONS: &[&str] =
    &["pem", "key", "p12", "pfx", "jks", "keystore", "ppk", "kdbx"];

/// Returns `true` if `relative` points to a protected secret or credential file
/// that should be blocked from normal workspace reads, listings, and searches.
pub fn is_sensitive_path(relative: &Path) -> bool {
    let components: Vec<String> = relative
        .components()
        .filter_map(|c| c.as_os_str().to_str().map(|s| s.to_ascii_lowercase()))
        .collect();
    if components.is_empty() {
        return false;
    }

    // Protect `.aws/credentials`, `.aws/config`? Keep `.aws/credentials` blocked;
    // protect `.ssh/*` except public keys, `known_hosts`, and `config`.
    for pair in components.windows(2) {
        if pair[0] == ".aws" && pair[1] == "credentials" {
            return true;
        }
        if pair[0] == ".ssh" {
            let name = &pair[1];
            if !name.ends_with(".pub") && name != "known_hosts" && name != "config" {
                return true;
            }
        }
    }

    let Some(file_name) = components.last() else {
        return false;
    };

    // Always allow explicit public keys (e.g. `id_ed25519.pub`, `id_rsa.pub`).
    if file_name.ends_with(".pub") {
        return false;
    }

    // `.env` and `.env.*` (except safe templates like `.env.example`).
    if file_name == ".env" {
        return true;
    }
    if let Some(rest) = file_name.strip_prefix(".env.") {
        let suffix = format!(".{rest}");
        let is_safe_template = SAFE_ENV_SUFFIXES
            .iter()
            .any(|safe| suffix == *safe || suffix.ends_with(safe));
        return !is_safe_template;
    }
    // Named `*.env` files like `prod.env` or `remote.env`, excluding templates.
    if file_name.ends_with(".env") {
        let stem = file_name.trim_end_matches(".env");
        if !matches!(
            stem,
            "example" | "sample" | "template" | "dist" | "default" | "defaults"
        ) {
            return true;
        }
    }

    if SENSITIVE_EXACT_NAMES.contains(&file_name.as_str()) {
        return true;
    }

    // `id_rsa.*`, `id_ed25519.*`, etc. (`.pub` already allowed above).
    if file_name.starts_with("id_rsa.")
        || file_name.starts_with("id_ed25519.")
        || file_name.starts_with("id_ecdsa.")
        || file_name.starts_with("id_dsa.")
    {
        return true;
    }

    if let Some(ext) = Path::new(file_name).extension().and_then(|e| e.to_str())
        && SENSITIVE_EXTENSIONS.contains(&ext)
    {
        return true;
    }

    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_secret_files_and_allows_safe_templates_and_source() {
        for blocked in [
            ".env",
            ".env.local",
            ".env.production",
            "remote/.env",
            "deploy/.env.prod",
            "prod.env",
            "server.pem",
            "certs/private.key",
            "id_rsa",
            "keys/id_ed25519",
            ".netrc",
            "config/credentials.json",
            "service_account.json",
            "secrets.yaml",
            ".aws/credentials",
            ".ssh/my_key",
        ] {
            assert!(
                is_sensitive_path(Path::new(blocked)),
                "expected {blocked} to be blocked"
            );
        }

        for allowed in [
            ".env.example",
            ".env.sample",
            ".env.template",
            ".env.dist",
            "remote/.env.example",
            "example.env",
            "id_ed25519.pub",
            ".ssh/id_rsa.pub",
            "src/main.rs",
            "src/key_handler.rs",
            "docs/env.md",
            "Cargo.toml",
        ] {
            assert!(
                !is_sensitive_path(Path::new(allowed)),
                "expected {allowed} to be allowed"
            );
        }
    }
}
