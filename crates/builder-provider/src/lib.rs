//! Provider boundary and model transport. No UI or filesystem tools.
//!
//! [`Endpoint`] is the one transport for every configured model. The wire
//! format it speaks (Chat Completions, the Responses API, Anthropic Messages
//! or Gemini) is chosen by the profile's `api` and implemented in `protocol`.
mod endpoint;
pub mod local_server;
mod protocol;

use anyhow::Result;
use builder_config::{Profile, SessionRuntimeConfig};
use builder_core::domain::protocol::{Message, Usage};
pub use endpoint::gate::{GateStatus, GateSwitchError, GateSwitchResult, is_model_mismatch};
pub use endpoint::models::{
    ModelCatalog, ModelEntry, ProfileCatalog, ProfileModel, merge_model_catalog,
};
pub use endpoint::{Endpoint, discover_profile_models};
pub use protocol::effort::{describe_reasoning, request_notes};
pub use protocol::refuse_subscription_token;
pub use protocol::reply::Reply;
pub use protocol::sse::SseDecoder;
use serde_json::Value;
use std::{future::Future, pin::Pin};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    Connected,
    Thinking,
    PreparingTools,
}

#[derive(Debug)]
pub enum Event {
    /// The serialized size of the request just sent, for measurement (evals
    /// and tests read it). The UI does not show it: the prompt size on display
    /// is the agent's calibrated `AgentEvent::PromptSize`.
    Prompt {
        bytes: usize,
    },
    Activity(Activity),
    Attempt {
        number: u32,
        maximum: u32,
    },
    Delta(String),
    /// A fragment of the model's reasoning stream. Never conversation content.
    Reasoning(String),
    Retry {
        delay_ms: u64,
        reason: String,
    },
    /// Prompt tokens the server has processed, when it reports prefill
    /// progress (llama.cpp with `return_progress`). Never conversation content.
    PromptProgress {
        processed: u64,
        total: u64,
    },
    /// Tool-call arguments streamed so far in this response. A large edit can
    /// take minutes to generate; this is the only sign of life meanwhile.
    /// Never conversation content.
    ToolProgress {
        /// Name of the call being written, once the stream has named it.
        name: String,
        calls: usize,
        bytes: usize,
    },
    /// Real token usage and optional llama.cpp/Strata inference timings reported
    /// by the model server for one response, emitted once per response even when
    /// that response is then rejected (for example at the output limit). Never
    /// conversation content.
    Usage(Usage),
}

/// A successful response is complete and validated, never a partial generation.
pub trait Provider {
    /// Synchronize request-scoped runtime settings (e.g. after `fit_context` or
    /// `/settings`) so provider probes and defaults never diverge from the agent.
    fn sync_runtime(&self, _runtime: &SessionRuntimeConfig) {}

    /// Request an explicit model swap on a dynamic switcher backend (such as
    /// `llama-gate`'s `POST /gate/switch`) when supported. Returns `Ok(true)` if
    /// an active backend model swap was executed, or `Ok(false)` when no host
    /// swap was needed or the backend does not expose a switcher.
    fn switch_model(&self, _model: &str) -> impl Future<Output = Result<bool>> {
        async { Ok(false) }
    }

    /// Replace this provider's transport and runtime settings from another
    /// configured [`Profile`] (e.g. mid-session `/profile claude` or zero-VRAM
    /// cloud stall escalation). Default implementation updates runtime settings only.
    /// Called by `Agent::switch_profile`, the one way a running session
    /// changes profile; code that has no agent yet uses
    /// [`Endpoint::reconfigure_in_place`] directly.
    fn switch_profile(&mut self, profile: &Profile) -> impl Future<Output = Result<()>> {
        self.sync_runtime(&SessionRuntimeConfig::from_profile(profile));
        async { Ok(()) }
    }

    /// How many requests the server takes at once, or `None` if it has no
    /// limit to report. A server that could not be asked just now (it timed
    /// out, or is loading another model) counts as taking one.
    fn parallel_capacity(&self) -> impl Future<Output = Option<usize>> {
        async { None }
    }
    /// The `llama-gate` status, if the server runs that switcher.
    fn gate_status(&self) -> impl Future<Output = Option<GateStatus>> {
        async { None }
    }
    /// The server's per-request context window in tokens, if it exposes one.
    /// Unknown capacity must never prevent normal generation.
    fn context_capacity(&self) -> impl Future<Output = Option<usize>> {
        async { None }
    }
    /// [`Self::context_capacity`] for `model`, which the host may be serving
    /// for a request that is not the session's own (a subagent's model).
    fn context_capacity_for(&self, _model: &str) -> impl Future<Output = Option<usize>> {
        self.context_capacity()
    }

    /// Construct an owned, `'static` provider handle for a background subagent
    /// that may outlive the current turn. Non-clonable test doubles return
    /// `Ok(None)` and continue running subagents synchronously in-turn.
    fn background_provider(
        &self,
        _profile: &Profile,
    ) -> Result<Option<Box<dyn DynProvider + Send + Sync>>> {
        Ok(None)
    }

    fn complete_with_budget(
        &self,
        messages: &[Message],
        tools: &[Value],
        _max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        self.complete(messages, tools, emit)
    }

    /// Complete using an explicit request-scoped [`SessionRuntimeConfig`] as the
    /// single source of truth for model, sampling, extra_body, and retry limits.
    fn complete_with_runtime(
        &self,
        _runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        self.complete_with_budget(messages, tools, max_output_tokens, emit)
    }

    /// A tool-free response constrained to one JSON object when the endpoint
    /// supports response_format; otherwise an ordinary completion.
    fn complete_json(
        &self,
        messages: &[Message],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>> {
        self.complete_with_budget(messages, &[], max_output_tokens, emit)
    }
    fn complete(
        &self,
        messages: &[Message],
        tools: &[Value],
        emit: &mut dyn FnMut(Event),
    ) -> impl Future<Output = Result<Message>>;
}

pub type BoxedResponse<'a> = Pin<Box<dyn Future<Output = Result<Message>> + 'a>>;

/// Object-safe view of a [`Provider`]. Work that shares one model connection
/// across nested agents (subagents) uses this to keep a single concrete agent
/// type instead of an unbounded tower of generic wrappers.
pub trait DynProvider {
    fn complete_with_runtime_boxed<'a>(
        &'a self,
        runtime: &'a SessionRuntimeConfig,
        messages: &'a [Message],
        tools: &'a [Value],
        max_output_tokens: usize,
        emit: &'a mut dyn FnMut(Event),
    ) -> BoxedResponse<'a>;
    fn complete_boxed<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [Value],
        max_output_tokens: usize,
        emit: &'a mut dyn FnMut(Event),
    ) -> BoxedResponse<'a>;
    fn complete_json_boxed<'a>(
        &'a self,
        messages: &'a [Message],
        max_output_tokens: usize,
        emit: &'a mut dyn FnMut(Event),
    ) -> BoxedResponse<'a>;
    fn context_capacity_for_boxed<'a>(
        &'a self,
        model: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<usize>> + 'a>>;
    fn parallel_capacity_boxed(&self) -> Pin<Box<dyn Future<Output = Option<usize>> + '_>>;
}

impl<P: Provider> DynProvider for P {
    fn complete_with_runtime_boxed<'a>(
        &'a self,
        runtime: &'a SessionRuntimeConfig,
        messages: &'a [Message],
        tools: &'a [Value],
        max_output_tokens: usize,
        emit: &'a mut dyn FnMut(Event),
    ) -> BoxedResponse<'a> {
        Box::pin(self.complete_with_runtime(runtime, messages, tools, max_output_tokens, emit))
    }
    fn complete_boxed<'a>(
        &'a self,
        messages: &'a [Message],
        tools: &'a [Value],
        max_output_tokens: usize,
        emit: &'a mut dyn FnMut(Event),
    ) -> BoxedResponse<'a> {
        Box::pin(self.complete_with_budget(messages, tools, max_output_tokens, emit))
    }
    fn complete_json_boxed<'a>(
        &'a self,
        messages: &'a [Message],
        max_output_tokens: usize,
        emit: &'a mut dyn FnMut(Event),
    ) -> BoxedResponse<'a> {
        Box::pin(self.complete_json(messages, max_output_tokens, emit))
    }
    fn context_capacity_for_boxed<'a>(
        &'a self,
        model: &'a str,
    ) -> Pin<Box<dyn Future<Output = Option<usize>> + 'a>> {
        Box::pin(self.context_capacity_for(model))
    }
    fn parallel_capacity_boxed(&self) -> Pin<Box<dyn Future<Output = Option<usize>> + '_>> {
        Box::pin(self.parallel_capacity())
    }
}

/// The endpoint kept failing in a way another attempt could have cured (a
/// timeout, a rate limit, a server error, a dropped stream) until the
/// profile's `max_attempts` ran out. Another endpoint may still answer, which
/// is what separates it from a rejection (a bad request, a refused key, an
/// unknown model) that every endpoint would repeat. The message is the
/// failure's own.
#[derive(Debug)]
pub struct TransientFailure(pub String);
impl std::fmt::Display for TransientFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for TransientFailure {}

/// The server refused the request because of the images in it: the model
/// cannot see. Nothing is retried here; the agent sends the request again with
/// each image replaced by a text marker, and remembers.
#[derive(Debug)]
pub struct ImagesRejected(pub String);
impl std::fmt::Display for ImagesRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for ImagesRejected {}

/// A response exhausted its generation budget. Partial output is never usable.
#[derive(Debug)]
pub struct OutputLimit;
impl std::fmt::Display for OutputLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Model hit its output limit (not the context limit); incomplete output was not committed. Increase max_output_tokens or request a smaller response.")
    }
}
impl std::error::Error for OutputLimit {}
