//! Asking an endpoint, or each configured profile, which models it serves.

use super::{Endpoint, probes::HttpProbe};
use crate::endpoint::failure::describe_transport_error;
use crate::endpoint::models::{
    ModelCatalog, ModelEntry, ProfileCatalog, ProfileModel, merge_model_catalog,
};
use anyhow::Result;
use builder_config::Profile;
use serde_json::Value;
use std::time::Duration;

const MODELS_BODY_LIMIT: usize = 8 * 1024 * 1024;
const MODELS_TIMEOUT: Duration = Duration::from_secs(15);

impl Endpoint {
    /// The endpoint's model list as the server serves it (`GET /models`);
    /// [`merge_model_catalog`] reads both the OpenAI and the Gemini shape. A
    /// managed local server is never started to be asked.
    pub async fn models(&self) -> Result<Value> {
        self.attach_local().await?;
        let base_url = self.effective_base_url_str();
        let managed_local = self.is_managed_local();
        // Errors drop query strings and credentials while preserving safe origin + OS cause.
        let sanitize = |e: reqwest::Error| {
            anyhow::anyhow!(describe_transport_error(e, &base_url, managed_local))
        };
        let response = self
            .request(reqwest::Method::GET, self.transport.protocol.models_path())
            .timeout(MODELS_TIMEOUT)
            .send()
            .await
            .and_then(reqwest::Response::error_for_status)
            .map_err(sanitize)?;
        Self::read_bounded_json(response, MODELS_BODY_LIMIT).await
    }

    /// Fetches `/v1/models` and optional `/gate/status` concurrently and merges
    /// them. A managed local server that is not running is not started for it:
    /// the one model it would serve is listed as its profile has it.
    pub async fn discover_models(&self) -> Result<ModelCatalog> {
        if let Some(binding) = &self.local_server
            && self.attach_local().await.is_err()
        {
            let asked = binding.config.launch.as_ref();
            return Ok(ModelCatalog {
                models: vec![ModelEntry {
                    id: binding.profile.model.clone(),
                    owned_by: None,
                    active: false,
                    switching: false,
                    switchable: false,
                    context_tokens: Some(
                        binding
                            .config
                            .effective_ctx_size(asked.and_then(|launch| launch.context_tokens)),
                    ),
                    max_output_tokens: Some(binding.profile.max_output_tokens),
                }],
                gate: None,
            });
        }
        let (models_result, gate) = tokio::join!(self.models(), self.gate_status());
        let raw_models = models_result?;
        Ok(merge_model_catalog(&raw_models, gate))
    }

    /// Resolves a model ID or alias via `GET {base_url}/models/{query}` (OpenAI-compatible only).
    pub async fn resolve_model(&self, query: &str) -> Option<String> {
        if !self.transport.protocol.has_server_extensions() {
            return None;
        }
        let query = query.trim();
        if query.is_empty() || query == "." || query == ".." {
            return None;
        }
        self.attach_local().await.ok()?;
        let url =
            Self::append_segments(self.effective_base_url().ok()?, &["models", query]).ok()?;
        let HttpProbe::Ok(value) = self.probe_json_status(url).await else {
            return None;
        };
        value
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    }
}

const PROFILE_DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);

/// What one profile can serve: its models as the server lists them, or, when
/// it cannot be asked (offline, no credential, slow), the model the profile
/// names, with the reason in `warnings`.
async fn discover_one(name: &str, profile: &Profile) -> (Vec<ProfileModel>, Option<String>) {
    let configured = || ProfileModel {
        profile: name.to_owned(),
        model: profile.model.clone(),
        active: false,
        switching: false,
        context_tokens: profile.context_tokens,
        max_output_tokens: Some(profile.max_output_tokens),
    };
    let listed = async {
        let endpoint = Endpoint::new(profile.clone())?;
        endpoint.discover_models().await
    };
    match tokio::time::timeout(PROFILE_DISCOVERY_TIMEOUT, listed).await {
        Ok(Ok(catalog)) => {
            let mut models: Vec<ProfileModel> = catalog
                .models
                .into_iter()
                .map(|entry| ProfileModel {
                    profile: name.to_owned(),
                    context_tokens: profile
                        .effective_for_model(&entry.id)
                        .known_window(entry.context_tokens),
                    model: entry.id,
                    active: entry.active,
                    switching: entry.switching,
                    max_output_tokens: entry.max_output_tokens.or(Some(profile.max_output_tokens)),
                })
                .collect();
            if !models
                .iter()
                .any(|m| m.model.eq_ignore_ascii_case(&profile.model))
            {
                models.push(configured());
            }
            (models, None)
        }
        Ok(Err(error)) => (
            vec![configured()],
            Some(format!("profile '{name}': {error:#}")),
        ),
        Err(_) => (
            vec![configured()],
            Some(format!(
                "profile '{name}': model discovery timed out after {}s",
                PROFILE_DISCOVERY_TIMEOUT.as_secs()
            )),
        ),
    }
}

/// Ask each of `profiles` (name, profile) what it serves, concurrently and
/// within a bounded time each. This sends the profile's credentials to its
/// endpoint, so callers pass only the profiles the user chose to probe: the
/// active one, one they selected, or all of them on request.
pub async fn discover_profile_models(profiles: &[(&str, &Profile)]) -> ProfileCatalog {
    let results = futures_util::future::join_all(
        profiles
            .iter()
            .map(|(name, profile)| discover_one(name, profile)),
    )
    .await;
    let mut catalog = ProfileCatalog::default();
    for (models, warning) in results {
        catalog.models.extend(models);
        catalog.warnings.extend(warning);
    }
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[tokio::test]
    async fn models_rejects_oversized_response_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf);
                let total = MODELS_BODY_LIMIT + 1024;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {total}\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let chunk = vec![b' '; 64 * 1024];
                let mut remaining = total;
                while remaining > 0 {
                    let n = remaining.min(chunk.len());
                    if stream.write_all(&chunk[..n]).is_err() {
                        break;
                    }
                    remaining -= n;
                }
            }
        });
        let endpoint = Endpoint::new(Profile {
            base_url: format!("http://{addr}/v1"),
            ..Profile::default()
        })
        .unwrap();
        let err = endpoint.models().await.unwrap_err();
        assert!(err.to_string().contains("size limit"), "{err:#}");
    }
}
