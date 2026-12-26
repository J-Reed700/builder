//! Shared JSON-RPC 2.0 stdio framing helpers for LSP and MCP transports.
//!
//! Unifies `Content-Length` header parsing, size/header limits, and framed
//! reading/writing so `code::semantic` (LSP) and `extensions::mcp` (MCP) share
//! one protocol implementation instead of maintaining diverging copies.

use crate::security::redact;
use anyhow::{Context, Result, bail, ensure};
use builder_core::text::{ELLIPSIS, clip_marked};
use serde_json::Value;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt,
};

/// Parse a `Content-Length` header block and validate that exactly one
/// `Content-Length` header is present and within `max_body_bytes`.
pub(crate) fn parse_content_length_headers(
    header_block: &str,
    max_body_bytes: usize,
) -> Result<usize> {
    let mut lengths = header_block
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim().eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| {
            value
                .trim()
                .parse::<usize>()
                .context("Invalid Content-Length header")
        });
    let length = lengths.next().context("Missing Content-Length header")??;
    ensure!(
        lengths.next().is_none(),
        "Duplicate Content-Length header in JSON-RPC frame"
    );
    ensure!(
        length <= max_body_bytes,
        "JSON-RPC Content-Length frame ({length} bytes) exceeds limit ({max_body_bytes})"
    );
    Ok(length)
}

/// Write a JSON-RPC 2.0 message framed with `Content-Length: <n>\r\n\r\n`.
pub(crate) async fn write_content_length_frame(
    sink: &mut (impl AsyncWrite + Unpin),
    value: &Value,
) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    sink.write_all(format!("Content-Length: {}\r\n\r\n", bytes.len()).as_bytes())
        .await?;
    sink.write_all(&bytes).await?;
    sink.flush().await?;
    Ok(())
}

/// Write a newline-delimited JSON-RPC 2.0 message (standard MCP stdio framing).
pub(crate) async fn write_json_line(
    sink: &mut (impl AsyncWrite + Unpin),
    value: &Value,
) -> Result<()> {
    let mut bytes = serde_json::to_vec(value)?;
    bytes.push(b'\n');
    sink.write_all(&bytes).await?;
    sink.flush().await?;
    Ok(())
}

/// Cancel-safe `Content-Length` JSON-RPC frame reader backed by a persistent
/// byte buffer.
///
/// If dropped mid-await (for example on a bounded timeout), all bytes already
/// read remain intact in `buf` so subsequent reads resume cleanly on the exact
/// frame boundary without desynchronizing or killing a warm server.
pub(crate) async fn read_content_length_frame_buffered(
    output: &mut (impl AsyncRead + Unpin),
    buf: &mut Vec<u8>,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> Result<Value> {
    loop {
        if let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            ensure!(
                header_end + 4 <= max_header_bytes,
                "JSON-RPC headers exceed {max_header_bytes}-byte limit"
            );
            let header = std::str::from_utf8(&buf[..header_end + 4])?;
            let length = parse_content_length_headers(header, max_body_bytes)?;
            let frame_len = header_end + 4 + length;
            if buf.len() >= frame_len {
                let body = buf[header_end + 4..frame_len].to_vec();
                buf.drain(..frame_len);
                return Ok(serde_json::from_slice(&body)?);
            }
        } else {
            ensure!(
                buf.len() < max_header_bytes,
                "JSON-RPC headers exceed {max_header_bytes}-byte limit"
            );
        }
        let mut tmp = [0u8; 4096];
        let n = output.read(&mut tmp).await?;
        ensure!(n > 0, "JSON-RPC server closed stdout unexpectedly");
        buf.extend_from_slice(&tmp[..n]);
    }
}

/// Read one JSON-RPC 2.0 message from `reader`, supporting both:
/// - newline-delimited JSON (primary MCP stdio framing), and
/// - `Content-Length: <n>\r\n\r\n<body>` framing (validated through the same
///   [`parse_content_length_headers`] rules as LSP).
pub(crate) async fn read_line_or_content_length_frame(
    reader: &mut (impl AsyncBufRead + Unpin),
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> Result<Value> {
    loop {
        let mut line = Vec::new();
        let n = read_bounded_line(reader, &mut line, max_body_bytes).await?;
        if n == 0 {
            bail!("MCP server closed stdout unexpectedly (EOF)");
        }
        let text = std::str::from_utf8(&line).context("MCP server emitted non-UTF-8 output")?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Standard MCP stdio newline-delimited JSON.
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            return serde_json::from_str(trimmed)
                .context("Invalid JSON-RPC message from MCP server");
        }

        // Tolerate LSP-style Content-Length headers (with optional Content-Type).
        if is_jsonrpc_header_line(trimmed) {
            ensure!(
                line.len() <= max_header_bytes,
                "MCP headers exceed {max_header_bytes} bytes"
            );
            let mut header_block = String::from(text);
            let mut header_bytes = line.len();
            loop {
                let mut hdr = Vec::new();
                let hn = read_bounded_line(reader, &mut hdr, max_header_bytes).await?;
                if hn == 0 {
                    bail!("MCP server closed stdout mid-headers");
                }
                header_bytes += hn;
                ensure!(
                    header_bytes <= max_header_bytes,
                    "MCP headers exceed {max_header_bytes} bytes"
                );
                if hdr == b"\r\n" || hdr == b"\n" {
                    break;
                }
                let hdr_text = std::str::from_utf8(&hdr)
                    .context("MCP server emitted non-UTF-8 header output")?;
                header_block.push_str(hdr_text);
            }
            let length = parse_content_length_headers(&header_block, max_body_bytes)?;
            let mut body = vec![0u8; length];
            reader
                .read_exact(&mut body)
                .await
                .context("MCP server closed stdout mid-frame")?;
            return serde_json::from_slice(&body)
                .context("Invalid Content-Length JSON-RPC body from MCP server");
        }

        bail!(
            "MCP server emitted unexpected non-JSON line on stdout: {}",
            clip_marked(&redact::redact_secrets(trimmed), 200, ELLIPSIS)
        );
    }
}

fn is_jsonrpc_header_line(trimmed: &str) -> bool {
    trimmed.split_once(':').is_some_and(|(key, _)| {
        let key = key.trim();
        key.eq_ignore_ascii_case("content-length") || key.eq_ignore_ascii_case("content-type")
    })
}

async fn read_bounded_line(
    reader: &mut (impl AsyncBufRead + Unpin),
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<usize> {
    let mut total = 0usize;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(total);
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            ensure!(
                total + take <= limit,
                "JSON-RPC line exceeds {limit}-byte limit"
            );
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(total + take);
        }
        let len = available.len();
        ensure!(
            total + len <= limit,
            "JSON-RPC line exceeds {limit}-byte limit"
        );
        buf.extend_from_slice(available);
        reader.consume(len);
        total += len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use tokio::io::BufReader;

    #[test]
    fn parse_content_length_headers_validates_single_bounded_length() {
        assert_eq!(
            parse_content_length_headers("Content-Length: 42\r\n\r\n", 1024).unwrap(),
            42
        );
        assert_eq!(
            parse_content_length_headers(
                "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\ncontent-length: 17\r\n\r\n",
                1024
            )
            .unwrap(),
            17
        );
        assert!(
            parse_content_length_headers("Content-Type: application/json\r\n\r\n", 1024).is_err()
        );
        assert!(
            parse_content_length_headers("Content-Length: 10\r\nContent-Length: 20\r\n\r\n", 1024)
                .is_err()
        );
        assert!(parse_content_length_headers("Content-Length: 2048\r\n\r\n", 1024).is_err());
    }

    #[tokio::test]
    async fn content_length_buffered_roundtrip_handles_multiple_frames() {
        let mut wire = Vec::new();
        let first = json!({"jsonrpc": "2.0", "id": 1, "result": "one"});
        let second = json!({"jsonrpc": "2.0", "id": 2, "result": "two"});
        write_content_length_frame(&mut wire, &first).await.unwrap();
        write_content_length_frame(&mut wire, &second)
            .await
            .unwrap();

        let mut cursor = std::io::Cursor::new(wire);
        let mut buf = Vec::new();
        let got1 = read_content_length_frame_buffered(&mut cursor, &mut buf, 8192, 1024 * 1024)
            .await
            .unwrap();
        let got2 = read_content_length_frame_buffered(&mut cursor, &mut buf, 8192, 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(got1, first);
        assert_eq!(got2, second);
        assert!(buf.is_empty());
    }

    #[tokio::test]
    async fn line_or_content_length_reads_both_formats_and_rejects_duplicate_headers() {
        let mut wire = Vec::new();
        let msg1 = json!({"jsonrpc": "2.0", "id": 1, "result": {"ok": true}});
        let msg2 = json!({"jsonrpc": "2.0", "id": 2, "result": {"framed": true}});
        write_json_line(&mut wire, &msg1).await.unwrap();
        write_content_length_frame(&mut wire, &msg2).await.unwrap();

        let mut reader = BufReader::new(std::io::Cursor::new(wire));
        assert_eq!(
            read_line_or_content_length_frame(&mut reader, 8192, 1024 * 1024)
                .await
                .unwrap(),
            msg1
        );
        assert_eq!(
            read_line_or_content_length_frame(&mut reader, 8192, 1024 * 1024)
                .await
                .unwrap(),
            msg2
        );

        let dup = b"Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}";
        let mut dup_reader = BufReader::new(std::io::Cursor::new(dup.as_slice()));
        let err = read_line_or_content_length_frame(&mut dup_reader, 8192, 1024 * 1024)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Duplicate"), "{err:#}");

        // Unexpected non-JSON stdout redacts secrets in the error message.
        let bad = b"debug key=sk-ant-api03-abcdefghijklmnop1234567890\n";
        let mut bad_reader = BufReader::new(std::io::Cursor::new(bad.as_slice()));
        let err = read_line_or_content_length_frame(&mut bad_reader, 8192, 1024 * 1024)
            .await
            .unwrap_err();
        assert!(!err.to_string().contains("sk-ant-api03"), "{err:#}");
        assert!(
            err.to_string().contains("[REDACTED:ANTHROPIC_KEY]"),
            "{err:#}"
        );
    }
}
