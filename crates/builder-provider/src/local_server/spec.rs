//! Resolved launch specification, safe CLI argument builder, and content-aware
//! spec fingerprinting for a managed `llama-server` daemon.

use super::discovery::{expand_tilde, resolve_binary};
use anyhow::{Context, Result, ensure};
use builder_config::Profile;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

/// Resolved, validated inputs for starting or matching a managed `llama-server`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LaunchSpec {
    pub binary: PathBuf,
    pub model_path: PathBuf,
    pub mmproj_path: Option<PathBuf>,
    pub model_alias: String,
    pub ctx_size: usize,
    pub gpu_layers: i32,
    pub parallel_slots: Option<u16>,
    pub kv_cache_quant: bool,
    pub flash_attention: Option<bool>,
    pub port: Option<u16>,
    pub startup_timeout: Duration,
    pub extra_args: Vec<String>,
    /// Deterministic SHA-256 fingerprint of this specification and model metadata.
    pub spec_hash: String,
}

impl LaunchSpec {
    /// Resolve paths, verify required files exist, and fingerprint the launch
    /// spec of the server `profile` manages. A session's own window or flags do
    /// not enter into it ([`Profile::launched_local_server`]), so they never
    /// ask for a different server.
    ///
    /// # Errors
    /// The profile manages no server, or its binary or model file is missing.
    pub fn from_profile(profile: &Profile, data_dir: Option<&Path>) -> Result<Self> {
        let local = profile
            .launched_local_server()
            .context("This profile has no local_server settings")?;
        let launch = local
            .launch
            .clone()
            .context("This profile's local_server is not resolved")?;
        local.validate()?;
        let binary = resolve_binary(local.binary.as_deref(), data_dir)?;
        let model_path = resolve_existing_file(&local.model_path, "local_server.model_path")?;
        let mmproj_path = local
            .mmproj_path
            .as_deref()
            .map(|p| resolve_existing_file(p, "local_server.mmproj_path"))
            .transpose()?;
        let ctx_size = local.effective_ctx_size(launch.context_tokens);
        let gpu_layers = local.effective_gpu_layers();
        let startup_timeout = Duration::from_secs(local.startup_timeout_secs);
        let mut spec = Self {
            binary,
            model_path,
            mmproj_path,
            model_alias: launch.model,
            ctx_size,
            gpu_layers,
            parallel_slots: local.parallel_slots,
            kv_cache_quant: local.kv_cache_quant,
            flash_attention: local.flash_attention,
            port: local.port,
            startup_timeout,
            extra_args: local.extra_args.clone(),
            spec_hash: String::new(),
        };
        spec.spec_hash = compute_spec_hash(&spec);
        Ok(spec)
    }

    /// Build the exact `llama-server` argv for loopback `port`.
    ///
    /// Security invariant: the bearer key is NEVER placed in argv (where `ps`
    /// can read it); callers pass it exclusively via the `LLAMA_API_KEY` env var.
    #[must_use]
    pub fn build_args(&self, port: u16) -> Vec<String> {
        let mut args = vec![
            "-m".to_owned(),
            self.model_path.to_string_lossy().into_owned(),
            "--alias".to_owned(),
            self.model_alias.clone(),
            "--host".to_owned(),
            "127.0.0.1".to_owned(),
            "--port".to_owned(),
            port.to_string(),
            "--no-webui".to_owned(),
            "--jinja".to_owned(),
            "-ngl".to_owned(),
            self.gpu_layers.to_string(),
            "--ctx-size".to_owned(),
            self.ctx_size.to_string(),
            "--cache-reuse".to_owned(),
            "256".to_owned(),
        ];
        if let Some(slots) = self.parallel_slots {
            args.extend(["-np".to_owned(), slots.to_string()]);
            if slots > 1 {
                // Explicit `-np N` splits `--ctx-size` per slot unless `-kvu` is set.
                args.push("-kvu".to_owned());
            }
        }
        if self.kv_cache_quant {
            args.extend([
                "-ctk".to_owned(),
                "q8_0".to_owned(),
                "-ctv".to_owned(),
                "q8_0".to_owned(),
            ]);
        }
        if let Some(fa) = self.flash_attention {
            args.extend(["-fa".to_owned(), if fa { "on" } else { "off" }.to_owned()]);
        }
        if let Some(mmproj) = &self.mmproj_path {
            args.extend(["--mmproj".to_owned(), mmproj.to_string_lossy().into_owned()]);
        }
        args.extend(self.extra_args.iter().cloned());
        args
    }
}

fn resolve_existing_file(raw: &Path, field: &str) -> Result<PathBuf> {
    let expanded = expand_tilde(raw);
    let meta = std::fs::metadata(&expanded)
        .with_context(|| format!("{field} does not exist: {}", expanded.display()))?;
    ensure!(
        meta.is_file(),
        "{field} must point to a regular file: {}",
        expanded.display()
    );
    Ok(dunce::canonicalize(&expanded).unwrap_or(expanded))
}

fn compute_spec_hash(spec: &LaunchSpec) -> String {
    let mut hasher = Sha256::new();
    let feed = |h: &mut Sha256, label: &str, value: &[u8]| {
        h.update(label.as_bytes());
        h.update([0]);
        h.update((value.len() as u64).to_le_bytes());
        h.update(value);
    };
    let canonical_bin = dunce::canonicalize(&spec.binary).unwrap_or_else(|_| spec.binary.clone());
    feed(
        &mut hasher,
        "bin",
        canonical_bin.to_string_lossy().as_bytes(),
    );
    feed(
        &mut hasher,
        "model",
        spec.model_path.to_string_lossy().as_bytes(),
    );
    if let Ok(meta) = std::fs::metadata(&spec.model_path) {
        feed(&mut hasher, "model_len", &meta.len().to_le_bytes());
        if let Ok(mtime) = meta.modified()
            && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
        {
            feed(&mut hasher, "model_mtime", &dur.as_secs().to_le_bytes());
        }
    }
    if let Some(mmproj) = &spec.mmproj_path {
        feed(&mut hasher, "mmproj", mmproj.to_string_lossy().as_bytes());
        if let Ok(meta) = std::fs::metadata(mmproj) {
            feed(&mut hasher, "mmproj_len", &meta.len().to_le_bytes());
            if let Ok(mtime) = meta.modified()
                && let Ok(dur) = mtime.duration_since(UNIX_EPOCH)
            {
                feed(&mut hasher, "mmproj_mtime", &dur.as_secs().to_le_bytes());
            }
        }
    }
    feed(&mut hasher, "alias", spec.model_alias.as_bytes());
    feed(&mut hasher, "ctx", &spec.ctx_size.to_le_bytes());
    feed(&mut hasher, "ngl", &spec.gpu_layers.to_le_bytes());
    if let Some(slots) = spec.parallel_slots {
        feed(&mut hasher, "slots", &slots.to_le_bytes());
    }
    feed(&mut hasher, "kvq", &[u8::from(spec.kv_cache_quant)]);
    if let Some(fa) = spec.flash_attention {
        feed(&mut hasher, "fa", &[u8::from(fa)]);
    }
    if let Some(p) = spec.port {
        feed(&mut hasher, "port", &p.to_le_bytes());
    }
    for arg in &spec.extra_args {
        feed(&mut hasher, "arg", arg.as_bytes());
    }
    hex_encode(&hasher.finalize())
}

pub(crate) fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::LocalServerConfig;

    #[cfg(unix)]
    fn make_stub_bin(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, b"#!/bin/sh\nexit 0\n").unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[cfg(not(unix))]
    fn make_stub_bin(path: &Path) {
        std::fs::write(path, b"stub").unwrap();
    }

    #[test]
    fn build_args_enforces_loopback_jinja_no_webui_and_never_puts_api_key_in_argv() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("llama-server");
        let model = dir.path().join("qwen3-8b.gguf");
        let mmproj = dir.path().join("mmproj.gguf");
        make_stub_bin(&bin);
        std::fs::write(&model, b"gguf").unwrap();
        std::fs::write(&mmproj, b"mmproj").unwrap();

        let local = LocalServerConfig {
            model_path: model.clone(),
            mmproj_path: Some(mmproj.clone()),
            binary: Some(bin),
            ctx_size: Some(65_536),
            gpu_layers: Some(99),
            parallel_slots: Some(4),
            kv_cache_quant: true,
            flash_attention: Some(true),
            extra_args: vec!["--metrics".to_owned()],
            ..LocalServerConfig::default()
        };
        let profile = Profile {
            model: "qwen3:8b".into(),
            local_server: Some(local),
            ..Profile::default()
        };
        let spec = LaunchSpec::from_profile(&profile, None).unwrap();
        let args = spec.build_args(18_420);

        assert!(args.windows(2).any(|w| w == ["--host", "127.0.0.1"]));
        assert!(args.windows(2).any(|w| w == ["--port", "18420"]));
        assert!(args.windows(2).any(|w| w == ["--alias", "qwen3:8b"]));
        assert!(args.windows(2).any(|w| w == ["--ctx-size", "65536"]));
        assert!(args.windows(2).any(|w| w == ["-np", "4"]));
        assert!(args.contains(&"-kvu".to_owned()));
        assert!(args.contains(&"--no-webui".to_owned()));
        assert!(args.contains(&"--jinja".to_owned()));
        assert!(args.windows(2).any(|w| w == ["-ctk", "q8_0"]));
        assert!(args.windows(2).any(|w| w == ["-ctv", "q8_0"]));
        assert!(args.windows(2).any(|w| w == ["-fa", "on"]));
        assert!(args.contains(&"--mmproj".to_owned()));
        assert!(args.contains(&"--metrics".to_owned()));
        assert!(!args.iter().any(|a| a.contains("api-key")));
    }

    #[test]
    fn spec_hash_changes_when_ctx_or_model_changes() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("llama-server");
        let model = dir.path().join("qwen3-8b.gguf");
        make_stub_bin(&bin);
        std::fs::write(&model, b"gguf-v1").unwrap();

        let profile = |ctx_size, context_tokens| Profile {
            model: "qwen3:8b".into(),
            context_tokens,
            local_server: Some(LocalServerConfig {
                model_path: model.clone(),
                binary: Some(bin.clone()),
                ctx_size,
                ..LocalServerConfig::default()
            }),
            ..Profile::default()
        };
        let hash = |profile: &Profile| LaunchSpec::from_profile(profile, None).unwrap().spec_hash;
        let stored = profile(None, Some(32_768));
        let first = hash(&stored);
        assert_ne!(first, hash(&profile(Some(65_536), Some(32_768))));
        assert_ne!(first, hash(&profile(None, Some(65_536))));

        // A session with a window of its own asks for the same server.
        let mut session = stored.effective_for_model("qwen3:8b");
        session.context_tokens = Some(60_000);
        assert_eq!(first, hash(&session));

        std::fs::write(&model, b"gguf-v2-longer").unwrap();
        assert_ne!(first, hash(&stored));
    }
}
