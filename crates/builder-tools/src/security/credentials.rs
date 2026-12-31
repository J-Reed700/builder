//! Single source of truth for sensitive credential files and directories
//! shared by workspace file-tool policy (`workspace::policy`) and the OS
//! sandbox (`security::sandbox`).

/// Credential directories under `$HOME` hidden from sandboxed commands.
pub const HIDDEN_HOME_DIRS: &[&str] = &[
    ".ssh",
    ".aws",
    ".config/gcloud",
    ".config/gh",
    ".config/hub",
    // Provider keys that `buildog migrate` leaves in Builder's old directory.
    ".config/builder",
    ".kube",
    ".docker",
    ".gnupg",
    ".azure",
    ".terraform.d",
];

/// Credential directories under `$XDG_CONFIG_HOME` when set outside `$HOME/.config`.
pub const HIDDEN_XDG_CONFIG_DIRS: &[&str] = &["gcloud", "gh", "hub", "builder"];

/// Credential files under `$CARGO_HOME` when set outside `$HOME/.cargo`.
pub const HIDDEN_CARGO_FILES: &[&str] = &["credentials.toml", "credentials"];

/// Credential files under `$HOME` hidden or replaced with an empty read-only file.
pub const HIDDEN_HOME_FILES: &[&str] = &[
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".config/hub",
    ".cargo/credentials.toml",
    ".cargo/credentials",
];

/// Additional macOS-specific credential directories under `$HOME`.
pub const MACOS_HIDDEN_HOME_DIRS: &[&str] = &[
    "Library/Keychains",
    "Library/Application Support/gcloud",
    "Library/Application Support/gh",
    "Library/Cookies",
    "Library/Accounts",
];

/// System-wide macOS credential directories outside `$HOME`.
pub const MACOS_HIDDEN_SYSTEM_DIRS: &[&str] = &["/Library/Keychains"];

/// Directory names protected in full anywhere inside a workspace.
pub const PROTECTED_DIR_NAMES: &[&str] = &[".gnupg", ".azure", ".terraform.d"];

/// Exact credential filenames blocked from workspace reads/listings/searches.
pub const SENSITIVE_EXACT_NAMES: &[&str] = &[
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

/// Safe `.env.*` template suffixes allowed through workspace policy.
pub const SAFE_ENV_SUFFIXES: &[&str] = &[
    ".example",
    ".sample",
    ".template",
    ".dist",
    ".schema",
    ".defaults",
    ".default",
];

/// OpenSSH private-key file name prefixes (`id_rsa`, `id_ed25519_sk`, etc.).
pub const SSH_KEY_PREFIXES: &[&str] = &["id_rsa", "id_dsa", "id_ecdsa", "id_ed25519", "id_xmss"];

/// Extensions denoting private keys, keystores, or encrypted keyrings.
pub const SENSITIVE_EXTENSIONS: &[&str] = &[
    "pem", "key", "p12", "pfx", "jks", "keystore", "ppk", "kdbx", "gpg",
];

/// Extensions that mark a backup copy of a private key (`id_rsa.bak`).
pub const BACKUP_EXTENSIONS: &[&str] = &["bak", "old", "orig", "backup"];

/// Two-component `(parent, child)` credential path pairs protected in workspaces.
pub fn is_sensitive_path_pair(parent: &str, child: &str) -> bool {
    matches!(
        (parent, child),
        (".aws", "credentials" | "config" | "sso")
            | (".docker", "config.json")
            | (".kube", "config")
            | (".config", "gcloud" | "hub" | "builder")
            | ("gh", "hosts.yml")
            | (".cargo", "credentials" | "credentials.toml")
            | (
                ".buildog" | ".builder",
                "config.local.toml" | "hooks.toml" | "mcp.json"
            )
    ) || (parent == ".ssh"
        && !child.ends_with(".pub")
        && child != "known_hosts"
        && child != "config")
}
