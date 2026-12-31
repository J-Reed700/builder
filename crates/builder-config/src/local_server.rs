//! Configuration for a Builder-managed local `llama-server` daemon.
//!
//! Attached optionally to any [`Profile`](super::Profile) in user-global
//! `config.toml` (`[profiles.<name>.local_server]`). Project configs and
//! runtime overrides cannot set or alter it because it names a local binary
//! and model file to execute.

use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Default `--ctx-size` when neither `local_server.ctx_size` nor the profile's
/// `context_tokens` specifies a window.
pub const DEFAULT_LOCAL_CTX_SIZE: usize = 32_768;

/// Default `-ngl` (GPU offload layers): offload all layers when GPU backend
/// (Metal / CUDA / Vulkan) is available; set `0` for CPU-only inference.
pub const DEFAULT_LOCAL_GPU_LAYERS: i32 = 99;

/// Default maximum seconds to wait for `llama-server` `/health` on cold start.
pub const DEFAULT_STARTUP_TIMEOUT_SECS: u64 = 120;

const MIN_LOCAL_CTX_SIZE: usize = 4_096;
const MAX_LOCAL_CTX_SIZE: usize = 2_097_152;
const MAX_PARALLEL_SLOTS: u16 = 64;
const MIN_STARTUP_TIMEOUT_SECS: u64 = 5;
/// The longest `startup_timeout_secs` a profile may set.
pub const MAX_STARTUP_TIMEOUT_SECS: u64 = 600;

/// Flags owned by Builder's security, binding, and model-identity invariants.
/// `extra_args` cannot pass these (exact or `--flag=value`).
const RESERVED_LONG_FLAGS: &[&str] = &[
    "--model",
    "--model-url",
    "--hf-repo",
    "--hf-file",
    "--mmproj",
    "--mmproj-url",
    "--no-mmproj",
    "--alias",
    "--host",
    "--port",
    "--api-key",
    "--api-key-file",
    "--webui",
    "--no-webui",
    "--path",
    "--public-path",
    "--ssl-key-file",
    "--ssl-cert-file",
    "--ctx-size",
    "--parallel",
    "--n-gpu-layers",
];

/// Short forms of the flags above, sorted longest-first so longer flags
/// (`-mmu`, `-hfr`, `-hff`, `-ngl`, `-mu`, `-mm`, `-hf`, `-np`) are matched
/// before shorter prefixes (`-m`, `-a`, `-c`).
const RESERVED_SHORT_FLAGS: &[&str] = &[
    "-mmu", "-hfr", "-hff", "-ngl", "-mu", "-mm", "-hf", "-np", "-m", "-a", "-c",
];

fn default_true() -> bool {
    true
}

fn is_true(value: &bool) -> bool {
    *value
}

fn default_startup_timeout_secs() -> u64 {
    DEFAULT_STARTUP_TIMEOUT_SECS
}

/// What a managed server is launched for that the profile itself sets: the
/// name it serves its model under and the window the profile asks for. Taken
/// from the profile as `config.toml` has it, before a session's flags and
/// overrides change either, so those never describe a different server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalLaunch {
    pub model: String,
    pub context_tokens: Option<usize>,
}

/// Settings for a shared local `llama-server` daemon managed by Builder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct LocalServerConfig {
    /// Path to the `.gguf` model file (supports a leading `~/`).
    pub model_path: PathBuf,
    /// Optional multimodal projector `.gguf` (`--mmproj`) for vision models.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmproj_path: Option<PathBuf>,
    /// Explicit path to the `llama-server` binary. When omitted, Builder
    /// resolves `BUILDER_LLAMA_SERVER`, `PATH`, and standard install locations.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub binary: Option<PathBuf>,
    /// Fixed loopback port on `127.0.0.1`, or `None` to let Builder pick a free one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<u16>,
    /// Context size passed to `--ctx-size`. Falls back to the profile's
    /// `context_tokens` or [`DEFAULT_LOCAL_CTX_SIZE`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ctx_size: Option<usize>,
    /// GPU offload layers (`-ngl`). Defaults to [`DEFAULT_LOCAL_GPU_LAYERS`];
    /// set `0` for CPU-only execution.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gpu_layers: Option<i32>,
    /// Parallel request slots (`-np`). When greater than `1`, unified KV
    /// (`-kvu`) is enabled automatically so `--ctx-size` is shared cleanly.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parallel_slots: Option<u16>,
    /// Quantize the KV cache (`-ctk q8_0 -ctv q8_0`) to halve KV memory usage.
    /// Defaults to `true`; set `false` for f16 KV cache.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub kv_cache_quant: bool,
    /// Explicit flash-attention switch (`-fa on` / `-fa off`); `None` uses the
    /// server default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flash_attention: Option<bool>,
    /// Maximum seconds to wait for `/health` during cold start.
    #[serde(default = "default_startup_timeout_secs")]
    pub startup_timeout_secs: u64,
    /// Additional CLI flags appended to the `llama-server` invocation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Filled in when a session works out the profile it runs
    /// ([`Profile::effective_for_model`](super::Profile::effective_for_model));
    /// never written to `config.toml`. Read it through
    /// [`Profile::launched_local_server`](super::Profile::launched_local_server).
    #[serde(skip)]
    pub launch: Option<LocalLaunch>,
}

impl Default for LocalServerConfig {
    fn default() -> Self {
        Self {
            model_path: PathBuf::new(),
            mmproj_path: None,
            binary: None,
            port: None,
            ctx_size: None,
            gpu_layers: None,
            parallel_slots: None,
            kv_cache_quant: true,
            flash_attention: None,
            startup_timeout_secs: DEFAULT_STARTUP_TIMEOUT_SECS,
            extra_args: Vec::new(),
            launch: None,
        }
    }
}

impl LocalServerConfig {
    /// Context window used when launching `llama-server`.
    #[must_use]
    pub fn effective_ctx_size(&self, profile_context_tokens: Option<usize>) -> usize {
        self.ctx_size
            .or(profile_context_tokens)
            .unwrap_or(DEFAULT_LOCAL_CTX_SIZE)
    }

    /// GPU offload layer count used when launching `llama-server`.
    #[must_use]
    pub fn effective_gpu_layers(&self) -> i32 {
        self.gpu_layers.unwrap_or(DEFAULT_LOCAL_GPU_LAYERS)
    }

    /// Stable endpoint identity across restarts, independent of the port picked.
    #[must_use]
    pub fn endpoint_identity(&self) -> String {
        let model = self.model_path.to_string_lossy();
        let canonical = canonicalize_local_model_path(model.trim());
        match self.port {
            Some(port) => format!("127.0.0.1:{port}:{canonical}"),
            None => canonical,
        }
    }

    /// Validate configuration invariants without touching the filesystem.
    pub fn validate(&self) -> Result<()> {
        validate_path_field("local_server.model_path", &self.model_path)?;
        if let Some(mmproj) = &self.mmproj_path {
            validate_path_field("local_server.mmproj_path", mmproj)?;
        }
        if let Some(binary) = &self.binary {
            validate_path_field("local_server.binary", binary)?;
        }
        if let Some(port) = self.port {
            ensure!(
                port > 0,
                "local_server.port must be between 1 and 65535 (omit it and Buildog picks a free one)"
            );
        }
        if let Some(ctx) = self.ctx_size {
            ensure!(
                (MIN_LOCAL_CTX_SIZE..=MAX_LOCAL_CTX_SIZE).contains(&ctx),
                "local_server.ctx_size must be between {MIN_LOCAL_CTX_SIZE} and {MAX_LOCAL_CTX_SIZE}"
            );
        }
        if let Some(layers) = self.gpu_layers {
            ensure!(
                layers >= -1,
                "local_server.gpu_layers must be -1 (auto), 0 (CPU), or a positive layer count"
            );
        }
        if let Some(slots) = self.parallel_slots {
            ensure!(
                (1..=MAX_PARALLEL_SLOTS).contains(&slots),
                "local_server.parallel_slots must be between 1 and {MAX_PARALLEL_SLOTS}"
            );
        }
        ensure!(
            (MIN_STARTUP_TIMEOUT_SECS..=MAX_STARTUP_TIMEOUT_SECS)
                .contains(&self.startup_timeout_secs),
            "local_server.startup_timeout_secs must be between {MIN_STARTUP_TIMEOUT_SECS} and {MAX_STARTUP_TIMEOUT_SECS}"
        );
        for arg in &self.extra_args {
            validate_extra_arg(arg)?;
        }
        Ok(())
    }
}

fn validate_path_field(field: &str, path: &std::path::Path) -> Result<()> {
    let text = path.to_string_lossy();
    ensure!(!text.trim().is_empty(), "{field} cannot be empty");
    ensure!(
        !text.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r'),
        "{field} contains an invalid control character"
    );
    Ok(())
}

fn validate_extra_arg(arg: &str) -> Result<()> {
    let trimmed = arg.trim();
    ensure!(
        !trimmed.is_empty(),
        "local_server.extra_args cannot contain an empty argument"
    );
    ensure!(
        !arg.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r'),
        "local_server.extra_args contains an invalid control character"
    );
    let lowered = trimmed.to_ascii_lowercase();
    for flag in RESERVED_LONG_FLAGS {
        if lowered == *flag || lowered.starts_with(&format!("{flag}=")) {
            bail!(
                "local_server.extra_args cannot pass '{flag}': Buildog manages binding, authentication, and model paths directly"
            );
        }
    }
    for flag in RESERVED_SHORT_FLAGS {
        if let Some(rest) = lowered.strip_prefix(flag) {
            let conflict = if rest.is_empty() || rest.starts_with('=') {
                true
            } else {
                match *flag {
                    // Numeric flags: reject glued numeric values (`-c4096`, `-np4`,
                    // `-ngl99`, `-ngl-1`) while allowing unrelated flags like `-ctk`/`-ctv`.
                    "-c" | "-np" | "-ngl" => rest.starts_with(|ch: char| {
                        ch.is_ascii_digit() || (*flag == "-ngl" && ch == '-')
                    }),
                    // Model path flag: reject path-like glued values (`-m/other.gguf`,
                    // `-m./other.gguf`, `-m~/other.gguf`, `-mC:\...`) while allowing
                    // unrelated `-m*` flags such as `-mg` (`--main-gpu`).
                    "-m" | "-mm" => {
                        rest.starts_with('/')
                            || rest.starts_with('.')
                            || rest.starts_with('~')
                            || rest.starts_with('\\')
                            || (rest.len() >= 2
                                && rest.as_bytes()[0].is_ascii_alphabetic()
                                && rest.as_bytes()[1] == b':')
                    }
                    // Other short flags (`-a`, `-mu`, `-mmu`, `-hf`, `-hfr`, `-hff`):
                    // match exact or `=value` (already handled above) without colliding
                    // with unrelated short flags sharing a letter prefix.
                    _ => false,
                }
            };
            if conflict {
                bail!(
                    "local_server.extra_args cannot pass '{flag}': Buildog manages the model path, context size, slots, and GPU offload directly"
                );
            }
            // Stop at the longest matching reserved prefix.
            break;
        }
    }
    Ok(())
}

fn canonicalize_local_model_path(trimmed: &str) -> String {
    if trimmed.is_empty() {
        return String::new();
    }
    if let Ok(canon) = dunce::canonicalize(trimmed) {
        return canon.to_string_lossy().into_owned();
    }
    if let Some(rest) = trimmed
        .strip_prefix("~/")
        .or_else(|| trimmed.strip_prefix("~\\"))
        && let Some(dirs) = directories::BaseDirs::new()
        && let Ok(canon) = dunce::canonicalize(dirs.home_dir().join(rest))
    {
        return canon.to_string_lossy().into_owned();
    }
    // Lexical cleanup when the path does not exist on disk yet.
    let mut normalized = PathBuf::new();
    for component in std::path::Path::new(trimmed).components() {
        if !matches!(component, std::path::Component::CurDir) {
            normalized.push(component.as_os_str());
        }
    }
    let out = normalized.to_string_lossy();
    if out.is_empty() {
        trimmed.to_owned()
    } else {
        out.into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Api, Profile};

    fn sample_local() -> LocalServerConfig {
        LocalServerConfig {
            model_path: PathBuf::from("~/models/qwen3-8b.gguf"),
            ..LocalServerConfig::default()
        }
    }

    #[test]
    fn minimal_local_server_validates_and_uses_defaults() {
        let cfg = sample_local();
        cfg.validate().unwrap();
        assert_eq!(cfg.effective_ctx_size(None), DEFAULT_LOCAL_CTX_SIZE);
        assert_eq!(cfg.effective_ctx_size(Some(65_536)), 65_536);
        assert_eq!(cfg.effective_gpu_layers(), DEFAULT_LOCAL_GPU_LAYERS);
    }

    #[test]
    fn explicit_ctx_size_wins_over_profile_ceiling() {
        let mut cfg = sample_local();
        cfg.ctx_size = Some(16_384);
        assert_eq!(cfg.effective_ctx_size(Some(65_536)), 16_384);
    }

    #[test]
    fn rejects_empty_model_path_and_invalid_bounds() {
        assert!(LocalServerConfig::default().validate().is_err());

        let mut bad_port = sample_local();
        bad_port.port = Some(0);
        assert!(bad_port.validate().is_err());

        let mut bad_ctx = sample_local();
        bad_ctx.ctx_size = Some(1024);
        assert!(bad_ctx.validate().is_err());

        let mut bad_slots = sample_local();
        bad_slots.parallel_slots = Some(0);
        assert!(bad_slots.validate().is_err());

        let mut bad_layers = sample_local();
        bad_layers.gpu_layers = Some(-2);
        assert!(bad_layers.validate().is_err());

        let mut bad_timeout = sample_local();
        bad_timeout.startup_timeout_secs = 2;
        assert!(bad_timeout.validate().is_err());
    }

    #[test]
    fn rejects_reserved_security_and_binding_flags_but_allows_safe_ones() {
        for forbidden in [
            "--host",
            "--host=0.0.0.0",
            "--port",
            "--port=8080",
            "--api-key",
            "--api-key=secret",
            "--api-key-file",
            "-m",
            "-m/other.gguf",
            "-m./other.gguf",
            "-m~/other.gguf",
            "-m=/other.gguf",
            "--model",
            "--mmproj=/tmp/mm.gguf",
            "--webui",
            "--alias=foo",
            "-a",
            "-a=foo",
            "-mm",
            "-mm=/tmp/mm.gguf",
            "-mm/tmp/mm.gguf",
            "-hf",
            "--hf-repo=someone/model",
            "--model-url",
            "--ctx-size",
            "--ctx-size=8192",
            "-c",
            "-c=8192",
            "-c4096",
            "-c8192",
            "-np",
            "-np4",
            "-ngl",
            "-ngl99",
            "-ngl-1",
        ] {
            let mut cfg = sample_local();
            cfg.extra_args = vec![forbidden.to_owned()];
            assert!(
                cfg.validate().is_err(),
                "expected {forbidden} to be rejected"
            );
        }

        let mut safe = sample_local();
        safe.extra_args = vec![
            "--metrics".to_owned(),
            "--threads".to_owned(),
            "8".to_owned(),
            "--cache-prompt".to_owned(),
            "-ctk".to_owned(),
            "q8_0".to_owned(),
            "-mg".to_owned(),
            "0".to_owned(),
            "-mg=0".to_owned(),
        ];
        safe.validate().unwrap();
    }

    #[test]
    fn profile_with_local_server_requires_openai_api_and_has_stable_endpoint_key() {
        let mut profile = Profile {
            model: "qwen3-8b".into(),
            local_server: Some(sample_local()),
            ..Profile::default()
        };
        profile.validate().unwrap();
        assert!(profile.is_local());
        assert_eq!(
            profile.endpoint_key(),
            "local-server ~/models/qwen3-8b.gguf"
        );
        // Must not pull Ollama preset's default model into known_models.
        assert_eq!(profile.known_models(), vec!["qwen3-8b".to_owned()]);

        profile.api = Api::Anthropic;
        assert!(profile.validate().is_err());
    }

    #[test]
    fn a_session_never_changes_what_the_server_is_launched_for() {
        let mut stored = Profile {
            model: "qwen3-8b".into(),
            context_tokens: Some(32_768),
            max_output_tokens: 4_096,
            local_server: Some(sample_local()),
            ..Profile::default()
        };
        let launched = stored.launched_local_server();

        let mut overrides = crate::ProfileOverrides::default();
        overrides.parse_and_apply("context_tokens=60000").unwrap();
        let session = overrides.apply_to(&stored).unwrap();
        assert_eq!(session.context_tokens, Some(60_000));
        assert_eq!(session.launched_local_server(), launched);

        // Another model name would still get this server's one model.
        overrides.set_model("other").unwrap();
        let error = overrides.apply_to(&stored).unwrap_err().to_string();
        assert!(error.contains("one local model, 'qwen3-8b'"), "{error}");
        let child = stored.effective_for_model("other");
        assert!(child.check_served("other").is_err());
        assert!(child.check_served("Qwen3-8B").is_ok());

        // The profile's own file does: the name, the window, its model entry.
        stored.context_tokens = Some(60_000);
        assert_ne!(stored.launched_local_server(), launched);
        assert!(!toml::to_string(&session).unwrap().contains("launch"));
    }

    #[test]
    fn toml_round_trip_omits_optional_defaults() {
        let mut profile = Profile {
            model: "qwen3-8b".into(),
            local_server: Some(sample_local()),
            ..Profile::default()
        };
        profile.local_server.as_mut().unwrap().kv_cache_quant = false;
        let encoded = toml::to_string_pretty(&profile).unwrap();
        let decoded: Profile = toml::from_str(&encoded).unwrap();
        assert_eq!(decoded.local_server, profile.local_server);
    }
}
