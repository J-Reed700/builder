//! Structured answers: the one way Builder asks a model for a JSON object and
//! reads the reply.
//!
//! A reply is untrusted input, read leniently for form and strictly for
//! meaning:
//!
//! - The object is found wherever the reply put it: bare, in a Markdown fence,
//!   or after a sentence of prose.
//! - The answer's type is its schema. A field with a default (`Option`, or
//!   `#[serde(default)]`) is optional, and its absence means empty; any other
//!   field is required. Unknown fields are ignored.
//! - A list of independent entries is [`Entries`]: an entry that does not
//!   read is set aside with its reason, and the others stand.
//!
//! [`ask`] settles every reply by one rule. A reply cut off at its output
//! limit is sent once more with twice the room, within the call's ceiling. A
//! reply with a problem (no object, a required field missing or malformed, an
//! entry set aside, or a refusal from the caller's check) gets a correction
//! turn that names each problem by its JSON path and asks again only for the
//! properties concerned, which are merged into the answer so far. Corrections
//! stop once the answer reads cleanly, after [`CORRECTIONS`], or when one
//! changes nothing. A shape that still does not read is [`Unusable`]; entries
//! still set aside are reported with the answer, which stands without them.
//! A failure to send (an outage, a cancellation) is returned as it is: it says
//! nothing about the answer.

use std::{collections::BTreeSet, fmt};

use anyhow::Result;
use builder_core::domain::protocol::{Message, Role};
use builder_provider::{Event, OutputLimit, Provider};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned};
use serde_json::Value;

use crate::agent::estimate_tokens;

/// Correction turns after the first reply, at most.
pub const CORRECTIONS: usize = 2;

/// Problems one correction names, at most; the rest wait for the next.
const NAMED: usize = 20;

/// Opening candidates the reader tries when the reply is not bare JSON.
const CANDIDATES: usize = 16;

/// One thing wrong with an answer, located by its JSON path.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Problem {
    /// `.` for the answer as a whole; otherwise a path such as
    /// `findings[2].key`.
    pub path: String,
    pub reason: String,
}

impl Problem {
    pub fn new(path: impl Into<String>, reason: impl Into<String>) -> Self {
        Self {
            path: path.into(),
            reason: reason.into(),
        }
    }

    /// The answer's top-level property the problem lies in; `None` for the
    /// answer as a whole.
    fn property(&self) -> Option<&str> {
        let head = self.path.split(['.', '[']).next().unwrap_or("");
        (!head.is_empty()).then_some(head)
    }
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.path, self.reason)
    }
}

/// What a structured call reads its reply into. See the module docs for how
/// the type states which fields are required.
pub trait Answer: DeserializeOwned {
    /// Entries set aside while reading, located from the answer's root.
    fn set_aside(&self) -> Vec<Problem> {
        Vec::new()
    }
}

/// An answer that read, with the problems it still has after the last
/// correction. The answer stands without the entries those problems name.
#[derive(Debug)]
pub struct Answered<T> {
    pub answer: T,
    pub problems: Vec<Problem>,
}

/// A reply whose shape still did not read after its corrections.
#[derive(Debug)]
pub struct Unusable {
    pub problems: Vec<Problem>,
}

impl fmt::Display for Unusable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the model's answer could not be read")?;
        for (index, problem) in self.problems.iter().enumerate() {
            f.write_str(if index == 0 { ": " } else { "; " })?;
            write!(f, "{problem}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Unusable {}

/// One structured call: the conversation that asks, and its room.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    pub messages: &'a [Message],
    /// The answer's reservation, in tokens.
    pub output_tokens: usize,
    /// The most a cut-off reply is given when it is sent once more.
    pub output_ceiling: usize,
    /// The window a correction must fit, beside its answer's reservation.
    pub context_tokens: usize,
}

/// Asks `call` for a `T`, settling the reply as the module docs describe.
/// `check` rules on what read, in the caller's own terms; its problems are
/// corrected like the reader's.
pub async fn ask<T: Answer, P: Provider>(
    provider: &P,
    call: Call<'_>,
    check: impl Fn(&T) -> Vec<Problem>,
    emit: &mut dyn FnMut(Event),
) -> Result<Answered<T>> {
    let mut text = send(provider, call, call.messages, emit).await?;
    let mut value = document(&text);
    let mut usable: Option<Answered<T>> = None;
    let mut asked: Vec<Problem> = Vec::new();
    for round in 0..=CORRECTIONS {
        let problems = match settle(value.as_ref(), &check) {
            Ok(answered) if answered.problems.is_empty() => return Ok(answered),
            Ok(answered) => {
                let problems = answered.problems.clone();
                usable = Some(answered);
                problems
            }
            Err(problems) => problems,
        };
        if round == CORRECTIONS || problems == asked {
            return usable.ok_or_else(|| Unusable { problems }.into());
        }
        let (messages, whole) = correction(call, value.as_ref(), &text, &problems);
        text = match send(provider, call, &messages, emit).await {
            Ok(text) => text,
            Err(error) => return usable.ok_or(error),
        };
        value = merged(value, document(&text), whole);
        asked = problems;
    }
    unreachable!("the last round returns")
}

/// One request, sent once more with twice the room if it is cut off.
async fn send<P: Provider>(
    provider: &P,
    call: Call<'_>,
    messages: &[Message],
    emit: &mut dyn FnMut(Event),
) -> Result<String> {
    let reply = match provider
        .complete_json(messages, call.output_tokens, emit)
        .await
    {
        Err(error) if error.is::<OutputLimit>() && call.output_tokens < call.output_ceiling => {
            let larger = call
                .output_tokens
                .saturating_mul(2)
                .min(call.output_ceiling);
            provider.complete_json(messages, larger, emit).await?
        }
        reply => reply?,
    };
    // Tool calls in reply to a tool-free request carry no answer; the reader
    // then finds no object and the correction says so.
    Ok(reply.content.unwrap_or_default())
}

/// Reads `value` as a `T`: the problems that stop it reading, or the answer
/// with the problems it still has.
fn settle<T: Answer>(
    value: Option<&Value>,
    check: &impl Fn(&T) -> Vec<Problem>,
) -> std::result::Result<Answered<T>, Vec<Problem>> {
    let value = value.ok_or_else(|| vec![Problem::new(".", "the reply holds no JSON object")])?;
    let answer = decode::<T>(value).map_err(|problem| vec![problem])?;
    let mut problems = answer.set_aside();
    problems.extend(check(&answer));
    problems.sort();
    problems.dedup();
    Ok(Answered { answer, problems })
}

/// `value` as a `T`, or the first problem located by its path.
fn decode<T: DeserializeOwned>(value: &Value) -> std::result::Result<T, Problem> {
    serde_path_to_error::deserialize(value)
        .map_err(|error| located(&error.path().to_string(), error.inner()))
}

/// A decoding error at `path` as a problem. A missing field is located at
/// the field itself, so a correction can ask for exactly that property.
fn located(path: &str, error: &serde_json::Error) -> Problem {
    let message = error.to_string();
    match message
        .strip_prefix("missing field `")
        .and_then(|rest| rest.strip_suffix('`'))
    {
        Some(field) => Problem::new(join(path, field), "required, but missing"),
        None => Problem::new(path, message),
    }
}

/// `inner` located under `outer`, both in the reader's path form.
fn join(outer: &str, inner: &str) -> String {
    match (outer, inner) {
        (".", inner) => inner.to_owned(),
        (outer, ".") => outer.to_owned(),
        (outer, inner) if inner.starts_with('[') => format!("{outer}{inner}"),
        (outer, inner) => format!("{outer}.{inner}"),
    }
}

/// The conversation that corrects `problems`, and whether it asks for the
/// whole answer. It continues the call with the answer so far when the window
/// holds it, and otherwise restates the task with the problems alone.
fn correction(
    call: Call<'_>,
    value: Option<&Value>,
    text: &str,
    problems: &[Problem],
) -> (Vec<Message>, bool) {
    let properties: BTreeSet<&str> = problems.iter().filter_map(Problem::property).collect();
    let partial = value.is_some() && problems.iter().all(|p| p.property().is_some());
    let named = problems
        .iter()
        .take(NAMED)
        .map(|problem| format!("- {problem}"))
        .collect::<Vec<_>>()
        .join("\n");
    let ask = |whole: bool| {
        let request = if whole {
            "Reply again with the whole JSON object, corrected.".to_owned()
        } else {
            let list = properties
                .iter()
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "Reply with a JSON object holding only {list}, corrected and complete; the rest of the answer stands."
            )
        };
        format!("That answer could not be used:\n{named}\n{request} Return only JSON.")
    };
    let shown = value.map_or_else(|| text.to_owned(), Value::to_string);
    let mut continued = call.messages.to_vec();
    continued.push(Message::text(Role::Assistant, shown));
    continued.push(Message::text(Role::User, ask(!partial)));
    if estimate_tokens(&continued) + call.output_tokens <= call.context_tokens {
        return (continued, !partial);
    }
    let mut restated = call.messages.to_vec();
    restated.push(Message::text(Role::User, ask(true)));
    (restated, true)
}

/// The answer after a correction: `reply` in place of the whole when the
/// correction asked for the whole, and otherwise its properties over the
/// answer so far.
fn merged(so_far: Option<Value>, reply: Option<Value>, whole: bool) -> Option<Value> {
    match (so_far, reply) {
        (Some(Value::Object(mut so_far)), Some(Value::Object(reply))) if !whole => {
            so_far.extend(reply);
            Some(Value::Object(so_far))
        }
        (so_far, None) => so_far,
        (_, reply) => reply,
    }
}

/// The JSON object in a reply: the reply itself, or the largest object that
/// parses among the first [`CANDIDATES`] openings, which finds one inside a
/// fence or after prose. Strings and escapes are tracked, so a brace inside a
/// value cannot close the object early.
pub fn document(text: &str) -> Option<Value> {
    let text = text.trim();
    if let Ok(value @ Value::Object(_)) = serde_json::from_str(text) {
        return Some(value);
    }
    text.match_indices('{')
        .take(CANDIDATES)
        .filter_map(|(start, _)| balanced(text, start))
        .filter_map(|span| match serde_json::from_str(span) {
            Ok(value @ Value::Object(_)) => Some((span.len(), value)),
            _ => None,
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, value)| value)
}

/// The balanced `{…}` opening at byte `start`, if it closes.
fn balanced(text: &str, start: usize) -> Option<&str> {
    let mut depth = 0usize;
    let mut string = false;
    let mut escape = false;
    for (offset, byte) in text.bytes().enumerate().skip(start) {
        if string {
            match byte {
                _ if escape => escape = false,
                b'\\' => escape = true,
                b'"' => string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => string = true,
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[start..=offset]);
                }
            }
            _ => {}
        }
    }
    None
}

/// A list of independent entries, read one at a time: an entry that does not
/// read is set aside with its reason, and the others stand. `null` is empty
/// and a lone value is a list of one. Absence is empty only where the field
/// says `#[serde(default)]`, as for any optional field.
#[derive(Debug, Clone, PartialEq)]
pub struct Entries<T> {
    /// The entries that read, each with its index in the reply's list.
    read: Vec<(usize, T)>,
    /// Problems located within the list, such as `[2].quote`.
    set_aside: Vec<Problem>,
}

impl<T> Default for Entries<T> {
    fn default() -> Self {
        Self {
            read: Vec::new(),
            set_aside: Vec::new(),
        }
    }
}

impl<T> From<Vec<T>> for Entries<T> {
    fn from(items: Vec<T>) -> Self {
        Self {
            read: items.into_iter().enumerate().collect(),
            set_aside: Vec::new(),
        }
    }
}

impl<T> Entries<T> {
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.read.iter().map(|(_, item)| item)
    }

    /// The entries that read, each with its index in the reply's list, which
    /// is what a problem about it should name.
    pub fn indexed(&self) -> impl Iterator<Item = (usize, &T)> {
        self.read.iter().map(|(index, item)| (*index, item))
    }

    pub fn len(&self) -> usize {
        self.read.len()
    }

    pub fn is_empty(&self) -> bool {
        self.read.is_empty()
    }

    /// The entries set aside, located under `field`.
    pub fn problems(&self, field: &str) -> Vec<Problem> {
        self.set_aside
            .iter()
            .map(|problem| Problem::new(join(field, &problem.path), problem.reason.clone()))
            .collect()
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Entries<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let values = match Value::deserialize(deserializer)? {
            Value::Null => Vec::new(),
            Value::Array(values) => values,
            value => vec![value],
        };
        let mut entries = Self::default();
        for (index, value) in values.iter().enumerate() {
            match decode::<T>(value) {
                Ok(item) => entries.read.push((index, item)),
                Err(problem) => entries.set_aside.push(Problem::new(
                    join(&format!("[{index}]"), &problem.path),
                    problem.reason,
                )),
            }
        }
        Ok(entries)
    }
}

impl<T: Serialize> Serialize for Entries<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_seq(self.iter())
    }
}

#[cfg(test)]
mod tests;
