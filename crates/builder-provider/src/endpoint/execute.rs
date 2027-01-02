//! Request execution, retry/backoff policy, fallback handling (declined
//! `tool_choice` / provider state / reasoning-only nudges), and embeddings.

use super::Endpoint;
use crate::endpoint::failure::{
    Failure, TimedOut, Unusable, describe_transport_error, extract_http_error_detail,
    is_local_connection_refused, parse_retry_after, retry_after_delay_ms,
};
use crate::endpoint::transport::Deadlines;
use crate::protocol::Options;
use crate::protocol::reply::Reply;
use crate::{Event, OutputLimit, Provider, TransientFailure};
use anyhow::{Context, Result, ensure};
use builder_config::{ReasoningEffort, SessionRuntimeConfig, ToolChoice};
use builder_core::domain::{
    markers::RUNTIME_PREFIX,
    protocol::{Message, Role},
};
use serde_json::{Value, json};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const ERROR_BODY_LIMIT: usize = 64 * 1024;

/// The server rejected the optional `tool_choice` field; the request is sent
/// again without it.
#[derive(Debug)]
struct ToolChoiceRejected(String);

impl std::fmt::Display for ToolChoiceRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ToolChoiceRejected {}

/// The server refused the provider state replayed with the history; the
/// request is sent again without it.
#[derive(Debug)]
struct StateRejected(String);

impl std::fmt::Display for StateRejected {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for StateRejected {}

/// How one request differs from another: JSON mode, and whether its history
/// carries provider state.
#[derive(Clone, Copy)]
struct Shape {
    json_mode: bool,
    state: StateReplay,
}

/// Whether the history of a request still carries its provider state, so a
/// refusal of it can be answered by sending it again without.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StateReplay {
    Sent,
    Stripped,
}

/// The note a retry ends with after a whole reply that neither answered nor
/// acted: `reply`, the last of the `discarded` ones. `reasoning` is the end of
/// the discarded reasoning, which no other request carries. The note is for
/// this response only and is never saved.
fn carry_on(reply: &Unusable, discarded: usize, reasoning: &str, tools: bool) -> Message {
    let act = match reply {
        _ if !tools => "give your answer",
        Unusable::MalformedCall(_) => {
            "make the call again, with its arguments as one complete JSON object"
        }
        _ => {
            "make the next tool call, or give your answer if the work is done. A tool call written inside the reasoning does not run"
        }
    };
    let was = reply.was();
    let what = if discarded > 1 {
        format!("Your last {discarded} replies were discarded. The latest was {was}.")
    } else {
        format!("Your last reply was {was}, so it was discarded.")
    };
    let next = if reasoning.is_empty() {
        "Continue now"
    } else {
        "Do not work it out again. Act on what you worked out now"
    };
    let mut text = format!("{RUNTIME_PREFIX}, not a new request] {what} {next}: {act}.");
    if !reasoning.is_empty() {
        text.push_str("\n\nThe discarded reasoning ended with:\n");
        text.push_str(reasoning);
    }
    Message::text(Role::User, text)
}

/// `messages` with every turn's provider state removed.
fn without_provider_state(messages: &[Message]) -> Vec<Message> {
    messages
        .iter()
        .cloned()
        .map(|mut message| {
            message.provider_state = None;
            message
        })
        .collect()
}

impl Endpoint {
    /// A bounded, read-only embedding request. Never logs response bodies or credentials.
    pub async fn embed(&self, input: &str) -> Result<Vec<f32>> {
        ensure!(
            self.transport.protocol.has_server_extensions(),
            "This profile's API has no embeddings endpoint; use a local or OpenAI-compatible embedding profile"
        );
        ensure!(
            !input.is_empty() && input.len() <= 8192,
            "Embedding input must be 1–8192 bytes"
        );
        self.ensure_local_ready().await?;
        let model = self.runtime().model;
        let response = self
            .request(reqwest::Method::POST, "embeddings")
            .timeout(Duration::from_secs(8))
            .json(&json!({"model": model, "input": input, "encoding_format": "float"}))
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "Embedding transport: {}",
                    describe_transport_error(
                        e,
                        &self.effective_base_url_str(),
                        self.is_managed_local(),
                    )
                )
            })?;
        ensure!(
            response.status().is_success(),
            "Embedding endpoint returned HTTP {}",
            response.status()
        );
        let bytes =
            Self::read_bounded_bytes(response, 512 * 1024, "Embedding response exceeds 512 KiB")
                .await?;
        let value: Value = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid embedding response JSON"))?;
        let data = value["data"].as_array().context("Missing embedding data")?;
        ensure!(
            data.len() == 1 && data[0]["index"] == 0,
            "Expected exactly one indexed embedding"
        );
        let values = data[0]["embedding"]
            .as_array()
            .context("Embedding must be float values")?;
        let vector = values
            .iter()
            .map(|v| {
                v.as_f64()
                    .map(|f| f as f32)
                    .context("Invalid embedding value")
            })
            .collect::<Result<Vec<_>>>()?;
        builder_core::domain::memory::validate_vector(&vector)?;
        Ok(vector)
    }

    /// Send `body` once on `client`, which was built with `deadlines`.
    async fn attempt(
        &self,
        client: &reqwest::Client,
        deadlines: Deadlines,
        path: &str,
        body: &Value,
        runtime: &SessionRuntimeConfig,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Reply, Failure> {
        if let Err(error) = self.ensure_local_ready().await {
            return Err(Failure::permanent(format!("{error:#}")));
        }
        let started = Instant::now();
        let mut outcome = self.exchange(client, path, body, runtime, emit).await;
        if let Err(failure) = &mut outcome
            && let Some(timed_out) = failure.timed_out
            && let Some(reason) = deadlines.ran_out(timed_out, started.elapsed())
        {
            failure.reason = reason;
        }
        outcome
    }

    async fn exchange(
        &self,
        client: &reqwest::Client,
        path: &str,
        body: &Value,
        runtime: &SessionRuntimeConfig,
        emit: &mut dyn FnMut(Event),
    ) -> std::result::Result<Reply, Failure> {
        let response = self
            .request_on(client, reqwest::Method::POST, path)
            .json(body)
            .send()
            .await
            .map_err(|e| {
                let timed_out = TimedOut::of(&e);
                let base_url = self.effective_base_url_str();
                let managed_local = self.is_managed_local();
                let not_running = !managed_local
                    && !self.answered.load(Ordering::Relaxed)
                    && is_local_connection_refused(&e, &base_url);
                let reason = describe_transport_error(e, &base_url, managed_local);
                if managed_local {
                    self.invalidate_local_live();
                }
                Failure {
                    timed_out,
                    not_running,
                    ..Failure::transient(reason)
                }
            })?;
        self.answered.store(true, Ordering::Relaxed);
        let status = response.status();
        if !status.is_success() {
            let retry_after = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|s| s.to_str().ok())
                .and_then(parse_retry_after);
            let detail =
                Self::read_bounded_bytes(response, ERROR_BODY_LIMIT, "error body too large")
                    .await
                    .ok()
                    .and_then(|bytes| extract_http_error_detail(&bytes));
            return Err(Failure::status(status, retry_after, detail));
        }
        emit(Event::Activity(crate::Activity::Connected));
        self.transport
            .protocol
            .decode(response, runtime.stream, runtime, emit)
            .await
    }

    /// Send a request, and when the server rejects the optional `tool_choice`
    /// field (400 or 422 naming it), send it again without the field and stop
    /// sending it to this server. The field only asks the model not to call
    /// tools; a server that cannot take it must not lose the whole response,
    /// and a session must not wedge on the same rejection at every retry.
    ///
    /// The second request has a different body, so it is a request of its own,
    /// not another attempt at the first: it announces its own prompt size and
    /// starts again at attempt 1 with the profile's whole attempt budget.
    pub(super) async fn respond(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        json_mode: bool,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Reply> {
        self.check_served(&runtime.model)?;
        // A swap that never finished or was never swapped back (a cancelled
        // subagent's) may have left the host on another model. Asking for this
        // request's model is a no-op when it is already loaded.
        if self.host_lock().needs_swap_for(&runtime.model) {
            Provider::switch_model(self, &runtime.model)
                .await
                .with_context(|| {
                    format!(
                        "Could not confirm the host is serving model '{}' after an interrupted model swap",
                        runtime.model
                    )
                })?;
        }
        let mut runtime = runtime.clone();
        if self.tool_choice_declined.load(Ordering::Relaxed) {
            runtime.tool_choice = ToolChoice::Auto;
        }
        // The history without the provider state it carries, for a server that
        // has refused it. Built only then.
        let mut stripped: Option<Vec<Message>> = None;
        if self.state_declined.load(Ordering::Relaxed) {
            stripped = Some(without_provider_state(messages));
        }
        loop {
            let history = stripped.as_deref().unwrap_or(messages);
            match self
                .respond_once(
                    &runtime,
                    history,
                    tools,
                    max_output_tokens,
                    Shape {
                        json_mode,
                        state: if stripped.is_none() {
                            StateReplay::Sent
                        } else {
                            StateReplay::Stripped
                        },
                    },
                    emit,
                )
                .await
            {
                Err(error) if stripped.is_none() && error.is::<StateRejected>() => {
                    // The signature or encrypted item was refused: the model or
                    // key changed since it was made, or the history was edited.
                    // It is only an aid to the next request, so send the
                    // history without it, once, and keep doing so.
                    self.state_declined.store(true, Ordering::Relaxed);
                    stripped = Some(without_provider_state(messages));
                    emit(Event::Retry {
                        delay_ms: 0,
                        reason: "The server refused the saved reasoning state; sending the history without it"
                            .into(),
                    });
                }
                Err(error)
                    if runtime.tool_choice == ToolChoice::None
                        && error.is::<ToolChoiceRejected>() =>
                {
                    self.tool_choice_declined.store(true, Ordering::Relaxed);
                    runtime.tool_choice = ToolChoice::Auto;
                }
                result => return result,
            }
        }
    }

    async fn respond_once(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        shape: Shape,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Reply> {
        let Shape { json_mode, state } = shape;
        let mut options = Options {
            max_output_tokens,
            json_mode,
            suppress_thinking: self.suppress_thinking,
            // Probe only when it can change the request: llama.cpp is told to
            // think no more through its chat template, and a stream is asked
            // to report prompt processing.
            llama_cpp: (runtime.stream
                || self.suppress_thinking
                || runtime.reasoning_effort == Some(ReasoningEffort::None))
                && self.props_for_model(&runtime.model).await.is_some(),
        };
        let mut request = self
            .transport
            .protocol
            .encode(runtime, messages, tools, &options)?;
        let path = self.transport.protocol.generate_path(runtime)?;
        emit(Event::Prompt {
            bytes: request.prompt_bytes,
        });
        // What failed decides what the next attempt changes. A whole reply that
        // neither answered nor acted is asked for again with a note saying so,
        // and an attempt that ran out of time gets longer. The same request
        // goes out again only when it was not at fault: the server was busy,
        // failing or gone. Partial output never enters the durable conversation
        // and can never dispatch a tool.
        let profile_deadlines = self.transport.deadlines;
        let mut deadlines = profile_deadlines;
        let mut client = self.transport.client.clone();
        let can_call_tools =
            runtime.tools && !tools.is_empty() && runtime.tool_choice != ToolChoice::None;
        let mut last_reasoning = String::new();
        let mut discarded = 0;
        let mut questioned = false;
        let max_attempts = runtime.max_attempts.clamp(1, 20);
        for number in 1..=max_attempts {
            emit(Event::Attempt {
                number,
                maximum: max_attempts,
            });
            let mut outcome = self
                .attempt(&client, deadlines, &path, &request.body, runtime, emit)
                .await;
            // Asked about once: a model that says the same again means it, as
            // when the user wants exactly that JSON.
            if !questioned
                && number < max_attempts
                && can_call_tools
                && !json_mode
                && let Ok(reply) = &outcome
                && let Some(failure) = Failure::error_as_answer(&reply.message)
            {
                questioned = true;
                outcome = Err(failure);
            }
            match outcome {
                Ok(reply) => return Ok(reply),
                Err(failure) => {
                    // A refusal of images does not wait out a backoff: the
                    // agent drops the images and asks again.
                    let images = messages.iter().any(|m| !m.images.is_empty());
                    let next_deadlines = match failure.timed_out {
                        Some(timed_out) => deadlines.after(timed_out, profile_deadlines),
                        None => Some(deadlines),
                    };
                    let last = !failure.retries(images) || number == max_attempts;
                    let Some(next_deadlines) = next_deadlines.filter(|_| !last) else {
                        if failure.output_limit {
                            return Err(OutputLimit.into());
                        }
                        if runtime.tool_choice == ToolChoice::None
                            && failure.rejects_field("tool_choice")
                        {
                            return Err(ToolChoiceRejected(failure.reason).into());
                        }
                        if images && failure.rejects_images() {
                            return Err(crate::ImagesRejected(failure.reason).into());
                        }
                        if state == StateReplay::Sent
                            && failure.rejects_provider_state()
                            && messages.iter().any(|m| m.provider_state.is_some())
                        {
                            return Err(StateRejected(failure.reason).into());
                        }
                        let enough = if last {
                            ""
                        } else {
                            ", and waiting as long again is unlikely to help"
                        };
                        let message = format!(
                            "{}{enough} (attempt {number}/{max_attempts}). Conversation saved; resume to retry.",
                            failure.reason
                        );
                        return Err(if failure.retry {
                            TransientFailure(message).into()
                        } else {
                            anyhow::anyhow!(message)
                        });
                    };
                    let ceiling = 500u64.saturating_mul(1u64 << (number - 1)).min(30_000);
                    let jitter = rand::random_range(ceiling / 2..=ceiling);
                    let delay_ms = failure
                        .retry_after
                        .map(|seconds| retry_after_delay_ms(seconds, 300))
                        .unwrap_or(jitter);
                    let mut reason = failure.reason;
                    if next_deadlines != deadlines {
                        client = self.transport.client_with(next_deadlines)?;
                        reason.push_str(&if next_deadlines.connect == deadlines.connect {
                            format!(
                                ". Allowing {}s of silence and {}s in all this time",
                                next_deadlines.idle, next_deadlines.total
                            )
                        } else {
                            format!(". Allowing {}s this time", next_deadlines.connect)
                        });
                        deadlines = next_deadlines;
                    }
                    if let Some(reply) = failure.unusable {
                        discarded += 1;
                        reason.truncate(reason.trim_end_matches('.').len());
                        reason.push_str(match &reply {
                            Unusable::MalformedCall(_) if can_call_tools => {
                                ". Asking it to make the call again"
                            }
                            Unusable::MalformedCall(_) | Unusable::Empty => ". Asking it to answer",
                            Unusable::OnlyReasoning(_) | Unusable::ErrorText { .. } => {
                                ". Asking it to carry on from there"
                            }
                        });
                        // Asked again unchanged, a local model thinks for
                        // minutes and stops the same way. Tell it to act on
                        // what it worked out, and turn thinking off for the
                        // rest of this response where the server has a switch.
                        if let Some(reasoning) = reply.reasoning() {
                            if !reasoning.is_empty() {
                                last_reasoning = reasoning.to_owned();
                            }
                            options.suppress_thinking = true;
                            options.llama_cpp = options.llama_cpp
                                || self.is_managed_local()
                                || self.props_for_model(&runtime.model).await.is_some();
                        }
                        let mut nudged = messages.to_vec();
                        nudged.push(carry_on(&reply, discarded, &last_reasoning, can_call_tools));
                        request = self
                            .transport
                            .protocol
                            .encode(runtime, &nudged, tools, &options)?;
                        emit(Event::Prompt {
                            bytes: request.prompt_bytes,
                        });
                    }
                    emit(Event::Retry { delay_ms, reason });
                    tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                }
            }
        }
        unreachable!("profile validates a nonzero attempt count")
    }

    /// Execute a completion and return both the validated [`Message`] and
    /// optional server [`builder_core::domain::protocol::Usage`] / timings.
    pub async fn complete_reply(
        &self,
        runtime: &SessionRuntimeConfig,
        messages: &[Message],
        tools: &[Value],
        max_output_tokens: usize,
        emit: &mut dyn FnMut(Event),
    ) -> Result<Reply> {
        self.respond(runtime, messages, tools, max_output_tokens, false, emit)
            .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use builder_config::Profile;

    #[tokio::test]
    async fn respond_once_clamps_zero_and_oversized_max_attempts_without_panicking() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let endpoint = Endpoint::new(Profile {
            base_url: format!("http://{addr}/v1"),
            ..Profile::default()
        })
        .unwrap();
        let mut runtime = endpoint.runtime();
        runtime.max_attempts = 0;
        let mut attempts = 0u32;
        let err = endpoint
            .complete_reply(
                &runtime,
                &[Message::text(Role::User, "hi")],
                &[],
                64,
                &mut |event| {
                    if let Event::Attempt { maximum, .. } = event {
                        attempts = maximum;
                    }
                },
            )
            .await
            .unwrap_err();
        assert_eq!(attempts, 1, "{err:#}");
    }

    #[tokio::test]
    async fn a_local_server_that_never_answered_is_asked_once_and_may_be_replaced() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener);
        let endpoint = Endpoint::new(Profile {
            base_url: format!("http://{addr}/v1"),
            ..Profile::default()
        })
        .unwrap();
        let mut runtime = endpoint.runtime();
        runtime.max_attempts = 5;
        let mut attempts = 0u32;
        let messages = [Message::text(Role::User, "hi")];
        let mut count = |event| {
            if let Event::Attempt { .. } = event {
                attempts += 1;
            }
        };
        let err = endpoint
            .complete_reply(&runtime, &messages, &[], 64, &mut count)
            .await
            .unwrap_err();
        assert!(err.is::<TransientFailure>(), "a fallback may run: {err:#}");
        let text = format!("{err:#}");
        assert_eq!(
            attempts, 1,
            "should not retry unmanaged local refusal: {text}"
        );
        assert!(text.contains("buildog local setup"), "{text}");
        assert!(
            text.contains("buildog config connect <preset> --default"),
            "{text}"
        );

        // One that has answered is restarting, and is waited for.
        endpoint.answered.store(true, Ordering::Relaxed);
        runtime.max_attempts = 2;
        let mut attempts = 0u32;
        endpoint
            .complete_reply(&runtime, &messages, &[], 64, &mut |event| {
                if let Event::Attempt { .. } = event {
                    attempts += 1;
                }
            })
            .await
            .unwrap_err();
        assert_eq!(attempts, 2);
    }
}
