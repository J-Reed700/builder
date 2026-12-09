//! Wire protocols. Each one owns exactly three concerns for its API: how a
//! credential becomes request headers, how the conversation becomes a request
//! body, and how a response (streamed or not) becomes a validated [`Reply`].
//! Transport, retries, and capability probes stay in [`crate::Endpoint`].
mod anthropic;
mod openai;

use crate::{Event, SseDecoder, failure::Failure, reply::Reply, sse::TruncatedUtf8};
use anyhow::Result;
use builder_core::config::{Api, Profile, SessionRuntimeConfig};
use builder_core::protocol::Message;
use futures_util::StreamExt;
use reqwest::header::HeaderMap;
use serde_json::Value;

/// Upper bound on one response, streamed or buffered.
pub(crate) const RESPONSE_LIMIT: usize = 16 * 1024 * 1024;

/// Per-request choices made by the endpoint, independent of wire format.
pub(crate) struct Options {
    pub max_output_tokens: usize,
    /// Constrain the reply to one JSON object where the protocol can.
    pub json_mode: bool,
    /// Spend no output budget on hidden reasoning (memory extraction).
    pub suppress_thinking: bool,
    /// The server answered the llama.cpp `/props` probe.
    pub llama_cpp: bool,
}

/// An encoded request and the size of its conversation payload.
pub(crate) struct Request {
    pub body: Value,
    pub prompt_bytes: usize,
}

/// The wire protocol a profile's endpoint speaks, with any per-connection
/// state the protocol derives from its credential.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Protocol {
    OpenAi,
    Anthropic { oauth: bool },
}

impl Protocol {
    /// Select the protocol for `profile` and add its authentication headers.
    /// Explicit `Authorization` headers already in `headers` always win.
    pub(crate) fn connect(profile: &Profile, headers: &mut HeaderMap) -> Result<Self> {
        Ok(match profile.api {
            Api::OpenAi => {
                openai::authorize(profile, headers)?;
                Self::OpenAi
            }
            Api::Anthropic => Self::Anthropic {
                oauth: anthropic::authorize(profile, headers)?,
            },
        })
    }

    /// Generation path relative to the profile's base URL.
    pub(crate) fn generate_path(self) -> &'static str {
        match self {
            Self::OpenAi => "chat/completions",
            Self::Anthropic { .. } => "messages",
        }
    }

    /// OpenAI-compatible servers may be llama.cpp and expose `/props` and
    /// `/embeddings`; hosted Claude has neither.
    pub(crate) fn has_server_extensions(self) -> bool {
        matches!(self, Self::OpenAi)
    }

    pub(crate) fn encode(
        self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        options: &Options,
    ) -> Result<Request> {
        match self {
            Self::OpenAi => openai::encode(runtime, messages, tools, options),
            Self::Anthropic { oauth } => {
                anthropic::encode(runtime, messages, tools, options, oauth)
            }
        }
    }

    pub(crate) async fn decode(
        self,
        response: reqwest::Response,
        stream: bool,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Reply, Failure> {
        match (self, stream) {
            (Self::OpenAi, true) => openai::stream(response, emit).await,
            (Self::Anthropic { .. }, true) => anthropic::stream(response, emit).await,
            (Self::OpenAi, false) => openai::parse(&read_json(response).await?, emit),
            (Self::Anthropic { .. }, false) => anthropic::parse(&read_json(response).await?, emit),
        }
    }
}

/// How far a streamed reply has got, as judged by the protocol after each
/// event. Ordered: later states imply the earlier ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Progress {
    /// No finish or stop reason yet: the content may still be incomplete.
    Streaming,
    /// The finish or stop reason has arrived, so the content is complete. Only
    /// trailing bookkeeping (usage, the stop event) can still follow.
    Finished,
    /// The protocol's terminal event (`[DONE]`, `message_stop`) arrived.
    Terminal,
}

/// Feed every SSE event of a streamed response to `on_event` until it reports
/// [`Progress::Terminal`] or the connection closes. Returns the last progress
/// reported.
///
/// A connection that closes mid-event is a transient failure, never a
/// permanent one: the server did not send garbage, the network cut it off. At
/// EOF an unterminated trailing event is only dispatched when it is complete,
/// meaning `[DONE]` or a whole JSON document. The one exception is a cut after
/// [`Progress::Finished`]: the reply is already complete, so the incomplete
/// trailing event (usage, the stop event) is dropped instead of discarding the
/// generation and retrying it.
async fn read_events(
    response: reqwest::Response,
    mut on_event: impl FnMut(&str) -> std::result::Result<Progress, Failure>,
) -> std::result::Result<Progress, Failure> {
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    let mut received = 0usize;
    let mut progress = Progress::Streaming;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| Failure::transient(e.without_url().to_string()))?;
        received += bytes.len();
        if received > RESPONSE_LIMIT {
            return Err(Failure::permanent("Response exceeds 16 MiB"));
        }
        for event in decoder
            .push(&bytes)
            .map_err(|e| Failure::permanent(e.to_string()))?
        {
            progress = on_event(&event)?;
            if progress == Progress::Terminal {
                return Ok(progress);
            }
        }
    }
    // A cut inside an event is fatal only while the reply may be incomplete.
    let cut = |progress| {
        if progress >= Progress::Finished {
            Ok(progress)
        } else {
            Err(Failure::transient("Connection ended mid-event"))
        }
    };
    let trailing = match decoder.finish() {
        Ok(trailing) => trailing,
        Err(error) if error.is::<TruncatedUtf8>() => return cut(progress),
        Err(error) => return Err(Failure::permanent(error.to_string())),
    };
    for event in trailing {
        if event != "[DONE]" && serde_json::from_str::<Value>(&event).is_err() {
            return cut(progress);
        }
        progress = on_event(&event)?;
        if progress == Progress::Terminal {
            break;
        }
    }
    Ok(progress)
}

/// Buffer a whole non-streaming response under [`RESPONSE_LIMIT`].
async fn read_json(response: reqwest::Response) -> std::result::Result<Value, Failure> {
    let mut stream = response.bytes_stream();
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| Failure::transient(e.without_url().to_string()))?;
        if bytes.len().saturating_add(chunk.len()) > RESPONSE_LIMIT {
            return Err(Failure::permanent("Response exceeds 16 MiB"));
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes)
        .map_err(|_| Failure::transient("Endpoint returned incomplete or invalid JSON"))
}

/// Mark a header value sensitive so it never appears in debug output.
fn sensitive(value: &str, what: &str) -> Result<reqwest::header::HeaderValue> {
    let mut value = reqwest::header::HeaderValue::from_str(value)
        .map_err(|_| anyhow::anyhow!("Invalid {what} header value"))?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn decode(protocol: Protocol, body: &[u8]) -> std::result::Result<Reply, Failure> {
        let response = reqwest::Response::from(http::Response::new(body.to_vec()));
        protocol.decode(response, true, &mut |_| {}).await
    }

    const ANTHROPIC: Protocol = Protocol::Anthropic { oauth: false };

    fn openai_stream(tail: &str) -> Vec<u8> {
        format!("data: {{\"choices\":[{{\"delta\":{{\"content\":\"hi\"}}}}]}}\n\n{tail}")
            .into_bytes()
    }

    fn anthropic_stream(tail: &str) -> Vec<u8> {
        format!(
            "data: {{\"type\":\"content_block_delta\",\"index\":0,\"delta\":{{\"type\":\"text_delta\",\"text\":\"hi\"}}}}\n\n{tail}"
        )
        .into_bytes()
    }

    #[tokio::test]
    async fn a_stream_cut_mid_event_is_transient_for_both_protocols() {
        let cut_in_json_openai = openai_stream("data: {\"choices\":[{\"delta\":{\"con");
        let cut_in_json_anthropic = anthropic_stream("data: {\"type\":\"message_de");
        let mut cut_in_char_openai =
            openai_stream("data: {\"choices\":[{\"delta\":{\"content\":\"");
        cut_in_char_openai.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut cut_in_char_anthropic = anthropic_stream("data: {\"type\":\"ping\",\"x\":\"");
        cut_in_char_anthropic.extend_from_slice(&"🦀".as_bytes()[..2]);
        for (protocol, body) in [
            (Protocol::OpenAi, cut_in_json_openai),
            (ANTHROPIC, cut_in_json_anthropic),
            (Protocol::OpenAi, cut_in_char_openai),
            (ANTHROPIC, cut_in_char_anthropic),
        ] {
            let failure = decode(protocol, &body).await.unwrap_err();
            assert!(failure.retry, "{protocol:?}: {}", failure.reason);
            assert!(failure.reason.contains("mid-event"), "{}", failure.reason);
        }
    }

    #[tokio::test]
    async fn a_cut_after_the_finish_reason_keeps_the_complete_reply_for_both_protocols() {
        let openai_finish = "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
        let anthropic_finish =
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}\n\n";
        let mut openai_char =
            openai_stream(&format!("{openai_finish}data: {{\"usage\":{{\"x\":\""));
        openai_char.extend_from_slice(&"🦀".as_bytes()[..2]);
        let mut anthropic_char = anthropic_stream(&format!(
            "{anthropic_finish}data: {{\"type\":\"ping\",\"x\":\""
        ));
        anthropic_char.extend_from_slice(&"🦀".as_bytes()[..2]);
        for (protocol, body) in [
            (
                Protocol::OpenAi,
                openai_stream(&format!("{openai_finish}data: {{\"usage\":{{\"prompt_tok")),
            ),
            (Protocol::OpenAi, openai_char),
            (
                ANTHROPIC,
                anthropic_stream(&format!("{anthropic_finish}data: {{\"type\":\"message_st")),
            ),
            (ANTHROPIC, anthropic_char),
        ] {
            let reply = decode(protocol, &body).await.unwrap_or_else(|failure| {
                panic!("{protocol:?}: {}", failure.reason);
            });
            assert_eq!(reply.message.content.as_deref(), Some("hi"), "{protocol:?}");
            assert!(reply.usage.is_none(), "{protocol:?}");
        }
    }

    #[tokio::test]
    async fn a_complete_unterminated_final_event_is_still_dispatched() {
        let openai =
            openai_stream("data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}");
        let reply = decode(Protocol::OpenAi, &openai).await.unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("hi"));
        let anthropic = anthropic_stream(
            "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"}}",
        );
        let reply = decode(ANTHROPIC, &anthropic).await.unwrap();
        assert_eq!(reply.message.content.as_deref(), Some("hi"));
    }
}
