//! Structured answers: the one way Builder asks a model for a JSON object and
//! reads the reply.
//!
//! A reply is untrusted input, read leniently for form and strictly for
//! meaning:
//!
//! - The object is found wherever the reply put it: bare, in a Markdown fence,
//!   or after a sentence of prose. Closed `<think>` blocks are left out.
//! - The answer's type is its schema. A field with a default (`Option`, or
//!   `#[serde(default)]`) is optional, and its absence means empty; any other
//!   field is required. Unknown fields are ignored. An optional field that
//!   models also fill with `null` says `deserialize_with = "nullable"`.
//! - A list of independent entries is [`Entries`]: an entry that does not
//!   read is set aside with its reason, and the others stand.
//!
//! [`ask`] settles every reply by one rule. A reply cut off at its output
//! limit is sent again with twice the room each time, up to the call's
//! ceiling. A reply with a problem (no object, a required field missing or malformed, an
//! entry set aside, or a refusal from the caller's check) gets a correction
//! turn that names each problem by its JSON path and asks again only for the
//! properties concerned; only those are taken from its reply. Corrections stop
//! once the answer reads cleanly, after [`CORRECTIONS`], when one changes
//! nothing, or when the window cannot hold one. A shape that still does not
//! read is [`Unusable`]; entries still set aside are reported with the answer,
//! which stands without them. A failure to send (an outage, a cancellation)
//! says nothing about the answer: it is returned as it is, unless an earlier
//! reply already gave a usable answer, which is returned instead.

use std::{borrow::Cow, collections::BTreeSet, fmt};

use anyhow::Result;
use builder_core::domain::protocol::{Message, Role};
use builder_provider::{Event, OutputLimit, Provider};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{DeserializeOwned, Error as _},
};
use serde_json::Value;

use crate::agent::estimate_tokens;

/// Correction turns after the first reply, at most.
pub const CORRECTIONS: usize = 2;

/// Problems one correction names, at most; the rest wait for the next.
const NAMED: usize = 20;

/// Openings the reader tries when the reply is not bare JSON. An opening
/// inside an object that parsed is not counted.
const CANDIDATES: usize = 64;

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

/// How many times its reservation a cut-off reply may grow to, where the window
/// has the room.
pub const GROWTH: usize = 8;

/// One structured call: the conversation that asks, and its room.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    pub messages: &'a [Message],
    /// The answer's reservation, in tokens.
    pub output_tokens: usize,
    /// The most a cut-off reply is given when it is sent again.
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
        let Some(correction) = correction(call, value.as_ref(), &text, &problems) else {
            return usable.ok_or_else(|| Unusable { problems }.into());
        };
        text = match send(provider, call, &correction.messages, emit).await {
            Ok(text) => text,
            Err(error) => return usable.ok_or(error),
        };
        value = merged(value, document(&text), correction.asked.as_ref());
        asked = problems;
    }
    unreachable!("the last round returns")
}

/// One request, sent again with twice the room each time it is cut off, up to
/// the ceiling and the room `messages` leave in the window.
async fn send<P: Provider>(
    provider: &P,
    call: Call<'_>,
    messages: &[Message],
    emit: &mut dyn FnMut(Event),
) -> Result<String> {
    let most = call.output_ceiling.min(
        call.context_tokens
            .saturating_sub(estimate_tokens(messages)),
    );
    let mut output = call.output_tokens;
    let reply = loop {
        match provider.complete_json(messages, output, emit).await {
            Err(error) if error.is::<OutputLimit>() => {
                let larger = output.saturating_mul(2).min(most);
                if larger <= output {
                    return Err(error);
                }
                output = larger;
            }
            reply => break reply?,
        }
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

/// A correction turn: the conversation that asks it, and the properties it
/// asks for, or `None` when it asks for the whole answer.
struct Correction {
    messages: Vec<Message>,
    asked: Option<BTreeSet<String>>,
}

/// The correction of `problems`. It continues the call with the answer so far
/// when there is one to show and the window holds it; otherwise it restates
/// the task, adding the problems to its closing user message, and asks for the
/// whole answer. `None` when not even that fits.
fn correction(
    call: Call<'_>,
    value: Option<&Value>,
    text: &str,
    problems: &[Problem],
) -> Option<Correction> {
    let properties: BTreeSet<String> = problems
        .iter()
        .filter_map(Problem::property)
        .map(str::to_owned)
        .collect();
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
    let fits = |messages: &[Message]| {
        estimate_tokens(messages) + call.output_tokens <= call.context_tokens
    };
    let shown = value.map_or_else(|| text.trim().to_owned(), Value::to_string);
    if !shown.is_empty() {
        let mut continued = call.messages.to_vec();
        continued.push(Message::text(Role::Assistant, shown));
        continued.push(Message::text(Role::User, ask(!partial)));
        if fits(&continued) {
            return Some(Correction {
                messages: continued,
                asked: partial.then_some(properties),
            });
        }
    }
    let mut restated = call.messages.to_vec();
    match restated.last_mut() {
        Some(last) if last.role == Role::User => {
            let task = last.content.take().unwrap_or_default();
            last.content = Some(format!("{task}\n\n{}", ask(true)));
        }
        _ => restated.push(Message::text(Role::User, ask(true))),
    }
    fits(&restated).then_some(Correction {
        messages: restated,
        asked: None,
    })
}

/// The answer after a correction. One that asked for the whole answer takes
/// `reply` whole. One that asked for some properties takes only those from
/// `reply`, and any it lacked so far: models often echo the whole schema with
/// empty placeholders, which must not wipe what already stood.
fn merged(
    so_far: Option<Value>,
    reply: Option<Value>,
    asked: Option<&BTreeSet<String>>,
) -> Option<Value> {
    match (so_far, reply, asked) {
        (Some(Value::Object(mut so_far)), Some(Value::Object(reply)), Some(asked)) => {
            for (key, value) in reply {
                if asked.contains(&key) || !so_far.contains_key(&key) {
                    so_far.insert(key, value);
                }
            }
            Some(Value::Object(so_far))
        }
        (so_far, None, _) => so_far,
        (_, reply, _) => reply,
    }
}

/// The JSON object in a reply: the reply itself, or the largest object that
/// parses among the first [`CANDIDATES`] openings, which finds one inside a
/// fence or after prose. Closed `<think>` blocks are left out first, since
/// reasoning models discuss JSON there. Strings and escapes are tracked, so a
/// brace inside a value cannot close the object early.
pub fn document(text: &str) -> Option<Value> {
    let text = without_reasoning(text);
    let text = text.trim();
    if let Ok(value @ Value::Object(_)) = serde_json::from_str(text) {
        return Some(value);
    }
    let mut best: Option<(usize, Value)> = None;
    let mut from = 0;
    for _ in 0..CANDIDATES {
        let Some(start) = text[from..].find('{').map(|offset| from + offset) else {
            break;
        };
        let parsed = balanced(text, start).and_then(|span| {
            serde_json::from_str::<Value>(span)
                .ok()
                .filter(Value::is_object)
                .map(|value| (span.len(), value))
        });
        match parsed {
            Some((len, value)) => {
                if best.as_ref().is_none_or(|(longest, _)| len > *longest) {
                    best = Some((len, value));
                }
                from = start + len;
            }
            None => from = start + 1,
        }
    }
    best.map(|(_, value)| value)
}

/// `text` without its closed `<think>…</think>` blocks.
fn without_reasoning(text: &str) -> Cow<'_, str> {
    const OPEN: &str = "<think>";
    const CLOSE: &str = "</think>";
    let mut kept = String::new();
    let mut rest = text;
    while let Some(open) = rest.find(OPEN) {
        let Some(close) = rest[open..].find(CLOSE) else {
            break;
        };
        kept.push_str(&rest[..open]);
        rest = &rest[open + close + CLOSE.len()..];
    }
    if rest.len() == text.len() {
        return Cow::Borrowed(text);
    }
    kept.push_str(rest);
    Cow::Owned(kept)
}

/// For an optional field that models also fill with `null`:
/// `#[serde(default, deserialize_with = "structured::nullable")]` reads
/// `null` as the field's default, as it reads absence.
pub fn nullable<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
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
/// read is set aside with its reason, and the others stand. `null` is empty,
/// and a lone value that reads as an entry is a list of one; any other value
/// is a malformed field, so `"findings": "none"` cannot pass as an empty list.
/// Absence is empty only where the field says `#[serde(default)]`, as for any
/// optional field.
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
            value => match decode::<T>(&value) {
                Ok(item) => return Ok(Self::from(vec![item])),
                Err(_) => return Err(D::Error::custom("expected a list of entries")),
            },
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
