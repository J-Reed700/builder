//! How a profile reaches its endpoint: CA bundle, client certificate and proxy.

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

/// Per-profile HTTP transport: an HTTP(S) proxy and an extra root
/// certificate. Both are endpoint-bound: they decide who sees the traffic, so
/// only the user's own config may set them.
#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TransportOptions {
    /// `http://` or `https://` proxy for every request of this profile. May
    /// carry `user:password@`; that part is never shown (see
    /// [`Self::redacted`]). SOCKS is not supported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub proxy_url: Option<String>,
    /// PEM file of an additional root certificate to trust, for a TLS-
    /// intercepting proxy or a private CA.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ca_cert_path: Option<String>,
}

impl TransportOptions {
    pub fn is_empty(&self) -> bool {
        self.proxy_url.is_none() && self.ca_cert_path.is_none()
    }

    pub fn validate(&self) -> Result<()> {
        if let Some(proxy) = &self.proxy_url {
            let url = url::Url::parse(proxy).context("Invalid transport.proxy_url")?;
            ensure!(
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some(),
                "transport.proxy_url must be an http:// or https:// URL; SOCKS proxies are not supported"
            );
        }
        ensure!(
            self.ca_cert_path
                .as_deref()
                .is_none_or(|path| !path.trim().is_empty()),
            "transport.ca_cert_path cannot be empty"
        );
        Ok(())
    }

    /// The proxy URL with its credentials replaced by `redacted`, which is
    /// the only form that may appear in output or errors.
    pub fn redacted_proxy_url(&self) -> Option<String> {
        self.proxy_url.as_deref().map(|proxy| {
            let Ok(mut url) = url::Url::parse(proxy) else {
                return "[invalid proxy_url]".into();
            };
            if !url.username().is_empty() || url.password().is_some() {
                let _ = url.set_username("redacted");
                let _ = url.set_password(None);
            }
            url.to_string()
        })
    }

    pub fn redacted(&self) -> Self {
        Self {
            proxy_url: self.redacted_proxy_url(),
            ca_cert_path: self.ca_cert_path.clone(),
        }
    }
}

impl std::fmt::Debug for TransportOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransportOptions")
            .field("proxy_url", &self.redacted_proxy_url())
            .field("ca_cert_path", &self.ca_cert_path)
            .finish()
    }
}
