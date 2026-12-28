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
    data: String,
    has_data: bool,
}

const LIMIT: usize = 4 * 1024 * 1024;

fn process_line(
    data: &mut String,
    has_data: &mut bool,
    line: &str,
    events: &mut Vec<String>,
) -> anyhow::Result<()> {
    if line.is_empty() {
        if *has_data {
            events.push(std::mem::take(data));
            *has_data = false;
        }
    } else if let Some(value) = line.strip_prefix("data:") {
        let value = value.strip_prefix(' ').unwrap_or(value);
        // Joining data lines adds a newline even when a line is empty.
        // Account for it so empty data fields cannot bypass the bound.
        let next_len = data
            .len()
            .saturating_add(value.len())
            .saturating_add(usize::from(*has_data));
        anyhow::ensure!(next_len <= LIMIT, "SSE event exceeds 4 MiB");
        if *has_data {
            data.push('\n');
        }
        data.push_str(value);
        *has_data = true;
    }
    Ok(())
}

impl SseDecoder {
    pub(crate) fn push_into(
        &mut self,
        chunk: &[u8],
        events: &mut Vec<String>,
    ) -> anyhow::Result<()> {
        self.buffer.extend_from_slice(chunk);
        anyhow::ensure!(self.buffer.len() <= LIMIT, "SSE buffer exceeds 4 MiB");
        let mut start = 0usize;
        let mut result = Ok(());
        while let Some(rel_end) = self.buffer[start..].iter().position(|&b| b == b'\n') {
            let end = start + rel_end;
            let line_bytes = &self.buffer[start..=end];
            start = end + 1;
            match std::str::from_utf8(line_bytes) {
                Ok(text) => {
                    let line = text.trim_end_matches(['\r', '\n']);
                    if let Err(err) = process_line(&mut self.data, &mut self.has_data, line, events)
                    {
                        result = Err(err);
                        break;
                    }
                }
                Err(err) => {
                    result = Err(err.into());
                    break;
                }
            }
        }
        if start > 0 {
            self.buffer.drain(..start);
        }
        result
    }

    pub fn push(&mut self, chunk: &[u8]) -> anyhow::Result<Vec<String>> {
        let mut events = Vec::new();
        self.push_into(chunk, &mut events)?;
        Ok(events)
    }

    pub(crate) fn finish_into(&mut self, events: &mut Vec<String>) -> anyhow::Result<()> {
        if !self.buffer.is_empty() {
            let bytes = std::mem::take(&mut self.buffer);
            let line = std::str::from_utf8(&bytes)
                .map_err(|_| TruncatedUtf8)?
                .trim_end_matches(['\r', '\n']);
            process_line(&mut self.data, &mut self.has_data, line, events)?;
        }
        if self.has_data {
            events.push(std::mem::take(&mut self.data));
            self.has_data = false;
        }
        Ok(())
    }

    /// Flush any final buffered line and pending SSE `data:` frame at EOF, even
    /// when the server closed the stream without a trailing blank line (`\n\n`).
    ///
    /// The flushed event may be a fragment of one the server never finished:
    /// the decoder cannot tell, so the caller must check that it is complete.
    /// A last line cut inside a UTF-8 sequence is [`TruncatedUtf8`].
    pub fn finish(&mut self) -> anyhow::Result<Vec<String>> {
        let mut events = Vec::new();
        self.finish_into(&mut events)?;
        Ok(events)
    }
}
