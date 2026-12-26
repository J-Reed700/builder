//! LSP JSON-RPC protocol exchange, diagnostic caching, and server-request replies.

use crate::{jsonrpc, security::redact};
use anyhow::{Result, bail};
use serde_json::{Value, json};
use std::{collections::HashMap, time::Duration};
use tokio::io::{AsyncRead, AsyncWrite};

pub(super) const MAX_CACHED_DIAGNOSTICS: usize = 256;
/// How long to look for notifications sent before an edit is announced.
const LEFTOVER_WAIT: Duration = Duration::from_millis(10);
const MAX_HEADER_BYTES: usize = 8192;
const MAX_BODY_BYTES: usize = 1024 * 1024;

/// One error-severity diagnostic returned by an already-warm LSP session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WarmDiagnostic {
    pub line: usize,
    pub col: usize,
    pub message: String,
}

/// Bounded map of latest `textDocument/publishDiagnostics` payloads keyed by
/// URI, evicting the oldest-updated entry when full.
pub(super) struct BoundedDiagnostics {
    entries: HashMap<String, (u64, Option<i64>, Value)>,
    seq: u64,
    cap: usize,
}

impl BoundedDiagnostics {
    pub(super) fn new(cap: usize) -> Self {
        Self {
            entries: HashMap::new(),
            seq: 0,
            cap: cap.max(1),
        }
    }

    pub(super) fn insert(&mut self, uri: String, version: Option<i64>, payload: Value) {
        if !self.entries.contains_key(&uri)
            && self.entries.len() >= self.cap
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, (seq, _, _))| *seq)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.seq = self.seq.wrapping_add(1);
        self.entries.insert(uri, (self.seq, version, payload));
    }

    pub(super) fn get(&self, uri: &str) -> Option<(Option<i64>, &Value)> {
        self.entries.get(uri).map(|(_, ver, val)| (*ver, val))
    }

    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.entries.len()
    }
}

pub(super) async fn send(input: &mut (impl AsyncWrite + Unpin), value: Value) -> Result<()> {
    jsonrpc::write_content_length_frame(input, &value).await
}

pub(super) async fn receive(
    output: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
) -> Result<Value> {
    jsonrpc::read_content_length_frame_buffered(output, buf, MAX_HEADER_BYTES, MAX_BODY_BYTES).await
}

pub(super) fn extract_warm_error_diagnostics(payload: &Value) -> Option<Vec<WarmDiagnostic>> {
    let diags: Vec<WarmDiagnostic> = payload["diagnostics"]
        .as_array()?
        .iter()
        .filter(|d| d["severity"].as_u64() == Some(1))
        .take(10)
        .filter_map(|d| {
            let start = &d["range"]["start"];
            let line = usize::try_from(start["line"].as_u64()?).ok()? + 1;
            let col = usize::try_from(start["character"].as_u64()?).ok()? + 1;
            let raw = redact::redact_secrets(d["message"].as_str()?);
            let message = raw
                .lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .collect::<Vec<_>>()
                .join(" ");
            (!message.is_empty()).then_some(WarmDiagnostic { line, col, message })
        })
        .collect();
    Some(diags)
}

/// Take in what the server has already sent, up to a pause of
/// [`LEFTOVER_WAIT`]. Only the reads are timed: they can be cut off safely, but
/// a reply cut off midway would break the stream.
pub(super) async fn read_leftovers(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut (impl AsyncRead + Unpin),
    read_buf: &mut Vec<u8>,
    published_diagnostics: &mut BoundedDiagnostics,
) -> Result<()> {
    for _ in 0..128 {
        // A closed stream is left for the request that follows to report.
        let Ok(Ok(message)) = tokio::time::timeout(LEFTOVER_WAIT, receive(output, read_buf)).await
        else {
            break;
        };
        if message["method"] == "textDocument/publishDiagnostics"
            && let Some(uri) = message["params"]["uri"].as_str()
        {
            let version = message["params"].get("version").and_then(Value::as_i64);
            published_diagnostics.insert(uri.to_owned(), version, message["params"].clone());
        }
        answer_server_request(input, &message).await?;
    }
    Ok(())
}

/// Answer a request the server makes of the client; anything else is ignored.
async fn answer_server_request(
    input: &mut (impl AsyncWrite + Unpin),
    message: &Value,
) -> Result<()> {
    if message.get("method").is_some() && message.get("id").is_some() {
        let result = if message["method"] == "workspace/configuration" {
            json!({"jsonrpc":"2.0","id":message["id"],"result":message["params"]["items"].as_array().map(|a|vec![Value::Null;a.len().min(128)])})
        } else {
            json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"Client does not execute server requests"}})
        };
        send(input, result).await?;
    }
    Ok(())
}

pub(super) async fn response(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut (impl AsyncRead + Unpin),
    read_buf: &mut Vec<u8>,
    published_diagnostics: &mut BoundedDiagnostics,
    id: u64,
    diagnostics: Option<(&str, Option<i64>)>,
) -> Result<Value> {
    for _ in 0..128 {
        let message = receive(output, read_buf).await?;
        if message["method"] == "textDocument/publishDiagnostics"
            && let Some(uri) = message["params"]["uri"].as_str()
        {
            let version = message["params"].get("version").and_then(Value::as_i64);
            published_diagnostics.insert(uri.to_owned(), version, message["params"].clone());
            if let Some((target_uri, expected_version)) = diagnostics
                && uri == target_uri
            {
                let version_matches = match expected_version {
                    // Per LSP spec, `PublishDiagnosticsParams.version` is optional:
                    // accept unversioned notifications and matching versions, and
                    // reject only explicit stale versions (`Some(v)` where `v != expected`).
                    Some(expected) => version.is_none() || version == Some(expected),
                    None => true,
                };
                if version_matches {
                    return Ok(message["params"].clone());
                }
            }
            continue;
        }
        if message.get("method").is_none() && message["id"] == id {
            return Ok(message);
        }
        answer_server_request(input, &message).await?;
    }
    bail!("LSP notification budget exceeded")
}
