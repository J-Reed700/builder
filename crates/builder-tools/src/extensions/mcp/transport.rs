//! MCP stdio JSON-RPC 2.0 framing adapter backed by `crate::jsonrpc`.

use crate::jsonrpc;
use anyhow::Result;
use serde_json::Value;
use tokio::io::{AsyncBufRead, AsyncWrite};

/// Maximum single JSON-RPC frame size accepted from a server (4 MiB).
const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Maximum header block size when tolerating `Content-Length` framing (8 KiB).
const MAX_HEADER_BYTES: usize = 8 * 1024;

pub(super) async fn write_json_line(
    sink: &mut (impl AsyncWrite + Unpin),
    value: &Value,
) -> Result<()> {
    jsonrpc::write_json_line(sink, value).await
}

pub(super) async fn read_json_frame(reader: &mut (impl AsyncBufRead + Unpin)) -> Result<Value> {
    jsonrpc::read_line_or_content_length_frame(reader, MAX_HEADER_BYTES, MAX_FRAME_BYTES).await
}
