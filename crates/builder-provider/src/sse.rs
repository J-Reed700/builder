/// The stream ended inside a UTF-8 sequence, so its last line is unusable.
#[derive(Debug)]
pub(crate) struct TruncatedUtf8;
impl std::fmt::Display for TruncatedUtf8 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("stream ended inside a UTF-8 sequence")
    }
}
impl std::error::Error for TruncatedUtf8 {}

/// Incremental SSE decoder. Bytes are decoded only after a complete line, so
/// multi-byte UTF-8 split across network frames is preserved. Call [`Self::finish`]
/// at EOF so a trailing event without a final blank line (`\n\n`) is not lost.
#[derive(Default)]
pub struct SseDecoder {
    buffer: Vec<u8>,
    data: Vec<String>,
    event_bytes: usize,
}

const LIMIT: usize = 4 * 1024 * 1024;

impl SseDecoder {
    fn process_line(&mut self, line: &str, events: &mut Vec<String>) -> anyhow::Result<()> {
        if line.is_empty() {
            if !self.data.is_empty() {
                events.push(self.data.join("\n"));
                self.data.clear();
            }
            self.event_bytes = 0;
        } else if let Some(value) = line.strip_prefix("data:") {
            let value = value.strip_prefix(' ').unwrap_or(value);
            // Joining data lines adds a newline even when a line is empty.
            // Account for it so empty data fields cannot bypass the bound.
            self.event_bytes = self
                .event_bytes
                .saturating_add(value.len())
                .saturating_add(usize::from(!self.data.is_empty()));
            anyhow::ensure!(self.event_bytes <= LIMIT, "SSE event exceeds 4 MiB");
            self.data.push(value.into());
        }
        Ok(())
    }

    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<String>> {
        self.buffer.extend_from_slice(chunk);
        anyhow::ensure!(self.buffer.len() <= LIMIT, "SSE buffer exceeds 4 MiB");
        let mut events = vec![];
        while let Some(end) = self.buffer.iter().position(|b| *b == b'\n') {
            let bytes: Vec<_> = self.buffer.drain(..=end).collect();
            let line = std::str::from_utf8(&bytes)?.trim_end_matches(['\r', '\n']);
            self.process_line(line, &mut events)?;
        }
        Ok(events)
    }

    /// Flush any final buffered line and pending SSE `data:` frame at EOF, even
    /// when the server closed the stream without a trailing blank line (`\n\n`).
    ///
    /// The flushed event may be a fragment of one the server never finished:
    /// the decoder cannot tell, so the caller must check that it is complete.
    /// A last line cut inside a UTF-8 sequence is [`TruncatedUtf8`].
    pub fn finish(&mut self) -> anyhow::Result<Vec<String>> {
        let mut events = vec![];
        if !self.buffer.is_empty() {
            let bytes = std::mem::take(&mut self.buffer);
            let line = std::str::from_utf8(&bytes)
                .map_err(|_| TruncatedUtf8)?
                .trim_end_matches(['\r', '\n']);
            self.process_line(line, &mut events)?;
        }
        if !self.data.is_empty() {
            events.push(self.data.join("\n"));
            self.data.clear();
        }
        self.event_bytes = 0;
        Ok(events)
    }
}
