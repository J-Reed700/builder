//! OAuth 2.0 / Bearer token acquisition, caching, and refresh for remote MCP servers.
//!
//! Never logs or includes secret token values, client secrets, or raw sensitive
//! bodies in error messages.

use super::config::McpOAuthConfig;
use crate::security::redact;
use anyhow::{Context, Result, anyhow, bail, ensure};
use futures_util::StreamExt;
use serde::Deserialize;
use std::time::{Duration, Instant};

/// Refresh a cached OAuth access token when fewer than 30 seconds remain.
const EXPIRY_SKEW: Duration = Duration::from_secs(30);
/// Maximum size of an OAuth token endpoint response body (64 KiB).
const MAX_TOKEN_RESPONSE_BYTES: usize = 64 * 1024;

#[derive(Clone)]
struct CachedToken {
    access_token: String,
    expires_at: Option<Instant>,
}

#[derive(Deserialize)]
struct TokenEndpointResponse {
    access_token: String,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    refresh_token: Option<String>,
}

/// Manages Bearer tokens and OAuth 2.0 refresh / client-credentials exchanges
/// for one remote MCP server.
pub(super) struct OAuthTokenManager {
    server_name: String,
    config: McpOAuthConfig,
    http: reqwest::Client,
    timeout: Duration,
    cached: Option<CachedToken>,
    rotated_refresh_token: Option<String>,
}

impl OAuthTokenManager {
    pub(super) fn new(
        server_name: String,
        config: McpOAuthConfig,
        http: reqwest::Client,
        timeout: Duration,
    ) -> Self {
        Self {
            server_name,
            config,
            http,
            timeout,
            cached: None,
            rotated_refresh_token: None,
        }
    }

    /// Returns whether this manager can actively refresh a token on HTTP 401.
    pub(super) fn can_refresh(&self) -> bool {
        self.config.token_url.is_some()
            && (self.rotated_refresh_token.is_some()
                || self.config.refresh_token.is_some()
                || (self.config.client_id.is_some() && self.config.client_secret.is_some()))
    }

    /// Drop any cached access token so the next request fetches a fresh one.
    pub(super) fn invalidate(&mut self) {
        self.cached = None;
    }

    /// Return a `Bearer <token>` Authorization header value, refreshing via
    /// `token_url` when expired or missing.
    pub(super) async fn bearer_header(&mut self) -> Result<String> {
        if let Some(cached) = &self.cached
            && cached
                .expires_at
                .is_none_or(|exp| Instant::now() + EXPIRY_SKEW < exp)
        {
            return Ok(format!("Bearer {}", cached.access_token));
        }

        // If an initial static access_token was provided and we haven't
        // invalidated it yet (and no token_url exchange is forced yet), use it.
        if self.cached.is_none()
            && self.rotated_refresh_token.is_none()
            && let Some(static_token) = &self.config.access_token
            && !self.can_refresh()
        {
            let token = static_token.resolve().with_context(|| {
                format!(
                    "MCP server '{}' failed to resolve oauth.access_token",
                    self.server_name
                )
            })?;
            ensure!(
                !token.trim().is_empty(),
                "MCP server '{}' oauth.access_token resolved to an empty string",
                self.server_name
            );
            return Ok(format!("Bearer {}", token.trim()));
        }

        if self.can_refresh() {
            let token = self.exchange_token().await?;
            return Ok(format!("Bearer {token}"));
        }

        if let Some(static_token) = &self.config.access_token {
            let token = static_token.resolve().with_context(|| {
                format!(
                    "MCP server '{}' failed to resolve oauth.access_token",
                    self.server_name
                )
            })?;
            return Ok(format!("Bearer {}", token.trim()));
        }

        bail!(
            "MCP server '{}' OAuth configuration has neither an access_token nor a refreshable grant",
            self.server_name
        )
    }

    async fn exchange_token(&mut self) -> Result<String> {
        let token_url = self.config.token_url.as_deref().ok_or_else(|| {
            anyhow!(
                "MCP server '{}' oauth.token_url is required to refresh tokens",
                self.server_name
            )
        })?;

        let mut form: Vec<(&str, String)> = Vec::new();
        let refresh = match &self.rotated_refresh_token {
            Some(tok) => Some(tok.clone()),
            None => match &self.config.refresh_token {
                Some(secret) => Some(secret.resolve().with_context(|| {
                    format!(
                        "MCP server '{}' failed to resolve oauth.refresh_token",
                        self.server_name
                    )
                })?),
                None => None,
            },
        };

        if let Some(refresh_token) = refresh {
            form.push(("grant_type", "refresh_token".into()));
            form.push(("refresh_token", refresh_token));
        } else {
            form.push(("grant_type", "client_credentials".into()));
        }

        if let Some(client_id) = &self.config.client_id {
            let id = client_id.resolve().with_context(|| {
                format!(
                    "MCP server '{}' failed to resolve oauth.client_id",
                    self.server_name
                )
            })?;
            form.push(("client_id", id));
        }
        if let Some(client_secret) = &self.config.client_secret {
            let secret = client_secret.resolve().with_context(|| {
                format!(
                    "MCP server '{}' failed to resolve oauth.client_secret",
                    self.server_name
                )
            })?;
            form.push(("client_secret", secret));
        }
        if !self.config.scopes.is_empty() {
            form.push(("scope", self.config.scopes.join(" ")));
        }

        let response = tokio::time::timeout(
            self.timeout,
            self.http
                .post(token_url)
                .header(reqwest::header::ACCEPT, "application/json")
                .form(&form)
                .send(),
        )
        .await
        .with_context(|| {
            format!(
                "MCP server '{}' OAuth token request timed out",
                self.server_name
            )
        })?
        .map_err(|err| {
            anyhow!(
                "MCP server '{}' OAuth token request failed: {}",
                self.server_name,
                redact::redact_secrets(&err.without_url().to_string())
            )
        })?;

        let status = response.status();
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        tokio::time::timeout(self.timeout, async {
            while let Some(chunk) = stream.next().await {
                let chunk = chunk.map_err(|err| {
                    anyhow!(
                        "MCP server '{}' failed reading OAuth response: {}",
                        self.server_name,
                        redact::redact_secrets(&err.without_url().to_string())
                    )
                })?;
                ensure!(
                    bytes.len().saturating_add(chunk.len()) <= MAX_TOKEN_RESPONSE_BYTES,
                    "MCP server '{}' OAuth token response exceeded {} bytes",
                    self.server_name,
                    MAX_TOKEN_RESPONSE_BYTES
                );
                bytes.extend_from_slice(&chunk);
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .with_context(|| {
            format!(
                "MCP server '{}' OAuth token response timed out",
                self.server_name
            )
        })??;
        if !status.is_success() {
            let raw_body = String::from_utf8_lossy(&bytes);
            let safe_body = redact::redact_secrets(&raw_body);
            bail!(
                "MCP server '{}' OAuth token endpoint returned HTTP {}: {}",
                self.server_name,
                status.as_u16(),
                safe_body.chars().take(256).collect::<String>()
            );
        }

        let parsed: TokenEndpointResponse = serde_json::from_slice(&bytes).with_context(|| {
            format!(
                "MCP server '{}' returned invalid OAuth token JSON",
                self.server_name
            )
        })?;
        ensure!(
            !parsed.access_token.trim().is_empty(),
            "MCP server '{}' OAuth token endpoint returned an empty access_token",
            self.server_name
        );

        let expires_at = parsed
            .expires_in
            .and_then(|secs| Instant::now().checked_add(Duration::from_secs(secs)));
        if let Some(new_refresh) = parsed.refresh_token.filter(|r| !r.trim().is_empty()) {
            self.rotated_refresh_token = Some(new_refresh);
        }
        let access_token = parsed.access_token;
        self.cached = Some(CachedToken {
            access_token: access_token.clone(),
            expires_at,
        });
        Ok(access_token)
    }
}
