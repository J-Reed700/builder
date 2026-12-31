//! Sensitive secret-file path policy for workspace boundaries.
//!
//! Prevents unapproved `Risk::Read` (and accidental indexing/search/list)
//! access to `.env` files, private keys, and credential files while still
//! allowing safe template files like `.env.example` or public `*.pub` keys.
//!
//! This guards the file tools only. A `shell` command runs with the user's
//! permissions and can still `cat` any of these files; only the optional
//! sandbox (`sandbox.rs`) hides credential files and directories from commands.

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
    ".envrc",
    ".vault-token",
    // Terraform state holds every resource attribute, secrets included.
    "terraform.tfstate",
    "terraform.tfstate.backup",
];

/// OpenSSH private-key file name prefixes: `id_rsa`, `id_ed25519_sk`,
/// `id_rsa_github`, and so on (public `.pub` halves are allowed earlier). A
/// name that continues past the prefix with a dotted extension is a source
/// file or note about keys (`id_ed25519.rs`), except for backup copies.
const SSH_KEY_PREFIXES: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "id_xmss"];

const SENSITIVE_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "jks", "keystore", "ppk", "kdbx", "gpg",
];

/// Extensions that mark a copy of a private key (`id_rsa.bak`).
const BACKUP_EXTENSIONS: &[&str] = &["bak", "old", "orig", "backup"];

/// Whether `path` (absolute and canonical) is Builder's user configuration
/// directory `config_dir` or inside it. Wherever that directory lives
/// (`--home`, `BUILDOG_HOME`, `XDG_CONFIG_HOME`, the default), a workspace that
/// contains it must not let file tools read the provider keys or rewrite the
/// trusted-workspace list, hooks and MCP servers there.
pub(super) fn is_user_config_path(path: &Path, config_dir: &Path) -> bool {
    path.starts_with(config_dir)
}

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

    // Protect `.gnupg`, `.azure`, `.terraform.d` in full (matching sandbox.rs).
    if components
        .iter()
        .any(|c| matches!(c.as_str(), ".gnupg" | ".azure" | ".terraform.d"))
    {
        return true;
    }

    // Protect `.aws/credentials` and its SSO token cache, `.docker/config.json`
    // (registry auth), `.kube/config` (cluster tokens), `.config/gh/hosts.yml`
    // (GitHub tokens), `.config/gcloud` and `.config/hub` (matching sandbox.rs),
    // `.cargo/credentials*` (registry tokens), Builder's
    // `.buildog/{config.local.toml,hooks.toml,mcp.json}` and `.ssh/*`
    // except public keys, `known_hosts`, and `config`.
    for pair in components.windows(2) {
        if matches!(
            (pair[0].as_str(), pair[1].as_str()),
            (".aws", "credentials" | "config" | "sso")
                | (".docker", "config.json")
                | (".kube", "config")
                | (".config", "gcloud" | "hub" | "builder")
                | ("gh", "hosts.yml")
                | (".cargo", "credentials" | "credentials.toml")
                // Builder's own project files: a local profile may hold an
                // `api_key`, and hooks and MCP servers carry commands and tokens.
                | (".buildog" | ".builder", "config.local.toml" | "hooks.toml" | "mcp.json")
        ) {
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

    // `id_rsa`, `id_ed25519_sk`, `id_rsa_github`, ... (`.pub` allowed above).
    if SSH_KEY_PREFIXES
        .iter()
        .filter_map(|prefix| file_name.strip_prefix(prefix))
        .any(|rest| {
            !rest.contains('.')
                || rest
                    .rsplit_once('.')
                    .is_some_and(|(_, ext)| BACKUP_EXTENSIONS.contains(&ext))
        })
    {
        return true;
    }

    // `.envrc.local` and friends: direnv files that export credentials.
    if file_name.starts_with(".envrc.") {
        return true;
    }

    // Extensionless key files such as `deploy_key` or `signing_key`, and
    // Terraform variable files, which routinely carry credentials.
    if file_name.ends_with("_key")
        || file_name.ends_with(".tfvars")
        || file_name.ends_with(".tfvars.json")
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
            "id_rsa_github",
            "keys/id_ed25519_sk",
            "id_ecdsa_sk",
            "deploy_key",
            "keys/signing_key",
            "client.key",
            ".envrc",
            "app/.envrc",
            ".docker/config.json",
            "home/.kube/config",
            "prod.tfvars",
            "terraform.tfvars",
            "infra/terraform.tfvars.json",
            "id_rsa.bak",
            "terraform.tfstate",
            "infra/terraform.tfstate.backup",
            ".envrc.local",
            ".vault-token",
            "home/.config/gh/hosts.yml",
            ".cargo/credentials.toml",
            ".cargo/credentials",
            ".aws/config",
            ".aws/sso/cache/token.json",
            "secret.gpg",
            ".buildog/config.local.toml",
            "app/.buildog/hooks.toml",
            ".buildog/mcp.json",
            ".builder/config.local.toml",
            "home/.config/builder/config.toml",
            ".gnupg/secring.gpg",
            ".gnupg/private-keys-v1.d/key.key",
            "home/.gnupg/trustdb.gpg",
            ".config/gcloud/credentials.db",
            "home/.config/gcloud/application_default_credentials.json",
            ".azure/accessTokens.json",
            "home/.azure/msal_token_cache.json",
            ".terraform.d/credentials.tfrc.json",
            ".config/hub",
            "home/.config/hub/config",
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
            "id_rsa_github.pub",
            "id_ed25519_sk.pub",
            "src/api_key.rs",
            "docs/key_rotation.md",
            ".docker/daemon.json",
            "kube/config.yaml",
            "main.tf",
            "variables.tf",
            "src/main.rs",
            "src/key_handler.rs",
            "docs/env.md",
            "Cargo.toml",
            "src/id_ed25519.rs",
            "docs/id_rsa_notes.md",
            "tests/id_ecdsa_verify.rs",
            "src/id_rsa.rs",
            ".config/gh/config.yml",
            "docs/credentials.md",
            ".cargo/config.toml",
        ] {
            assert!(
                !is_sensitive_path(Path::new(allowed)),
                "expected {allowed} to be allowed"
            );
        }
    }
}
