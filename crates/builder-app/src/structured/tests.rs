use super::*;
use serde_json::json;
use std::sync::Mutex;

/// Replies in order; `None` is a reply cut off at its output limit. Records
/// each request's messages and output room.
struct Scripted {
    replies: Mutex<Vec<Option<String>>>,
    requests: Mutex<Vec<(Vec<Message>, usize)>>,
}

impl Scripted {
    fn new(replies: &[Option<&str>]) -> Self {
        Self {
            replies: Mutex::new(replies.iter().rev().map(|r| r.map(str::to_owned)).collect()),
            requests: Mutex::new(Vec::new()),
        }
    }

    fn requests(&self) -> Vec<(Vec<Message>, usize)> {
        self.requests.lock().unwrap().clone()
    }
}

impl Provider for Scripted {
    async fn complete_with_budget(
        &self,
        messages: &[Message],
        _: &[Value],
        room: usize,
        _: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        self.requests
            .lock()
            .unwrap()
            .push((messages.to_vec(), room));
        match self
            .replies
            .lock()
            .unwrap()
            .pop()
            .expect("a scripted reply")
        {
            Some(text) => Ok(Message::text(Role::Assistant, text)),
            None => Err(OutputLimit.into()),
        }
    }

    async fn complete(
        &self,
        _: &[Message],
        _: &[Value],
        _: &mut dyn FnMut(Event),
    ) -> Result<Message> {
        unreachable!("structured calls state their room")
    }
}

#[derive(Debug, Deserialize, PartialEq)]
struct Pin {
    seq: i64,
    quote: String,
}

#[derive(Debug, Deserialize)]
struct Update {
    add: Entries<Pin>,
    #[serde(default)]
    retire: Entries<Pin>,
    #[serde(default)]
    note: Option<String>,
}

impl Answer for Update {
    fn set_aside(&self) -> Vec<Problem> {
        let mut problems = self.add.problems("add");
        problems.extend(self.retire.problems("retire"));
        problems
    }
}

fn task() -> Vec<Message> {
    vec![
        Message::text(Role::System, "Return only JSON."),
        Message::text(Role::User, "sources"),
    ]
}

async fn run(
    provider: &Scripted,
    check: impl Fn(&Update) -> Vec<Problem>,
) -> Result<Answered<Update>> {
    let messages = task();
    let call = Call {
        messages: &messages,
        output_tokens: 100,
        output_ceiling: 400,
        context_tokens: 100_000,
    };
    ask::<Update, _>(provider, call, check, &mut |_| {}).await
}

fn none(_: &Update) -> Vec<Problem> {
    Vec::new()
}

fn last_ask(provider: &Scripted) -> String {
    let requests = provider.requests();
    let (messages, _) = requests.last().unwrap();
    messages.last().unwrap().content.clone().unwrap()
}

#[tokio::test]
async fn optional_fields_default_and_prose_around_the_object_is_ignored() {
    let provider = Scripted::new(&[Some(
        "Here it is:\n```json\n{\"add\":[{\"seq\":1,\"quote\":\"Do not deploy.\"}],\"extra\":true}\n```",
    )]);
    let answered = run(&provider, none).await.unwrap();
    assert_eq!(answered.answer.add.len(), 1);
    assert!(answered.answer.retire.is_empty());
    assert_eq!(answered.answer.note, None);
    assert!(answered.problems.is_empty());
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn a_missing_required_field_is_asked_for_alone_and_merged() {
    let provider = Scripted::new(&[
        Some(r#"{"retire":[{"seq":1,"quote":"old"}],"note":"kept"}"#),
        Some(r#"{"add":[{"seq":2,"quote":"new"}]}"#),
    ]);
    let answered = run(&provider, none).await.unwrap();
    assert_eq!(answered.answer.add.iter().next().unwrap().quote, "new");
    assert_eq!(
        answered.answer.retire.len(),
        1,
        "the first reply's retire stands"
    );
    assert_eq!(answered.answer.note.as_deref(), Some("kept"));
    let ask = last_ask(&provider);
    assert!(ask.contains("- add: required, but missing"), "{ask}");
    assert!(ask.contains(r#"holding only "add""#), "{ask}");
    // The correction continues the conversation with the answer so far.
    let requests = provider.requests();
    assert_eq!(requests[1].0.len(), 4);
    assert_eq!(requests[1].0[2].role, Role::Assistant);
}

#[tokio::test]
async fn a_broken_entry_is_named_by_path_and_set_aside_if_it_stays_broken() {
    let broken = r#"{"add":[{"seq":1,"quote":"kept"},{"seq":2}]}"#;
    let provider = Scripted::new(&[Some(broken), Some(broken)]);
    let answered = run(&provider, none).await.unwrap();
    assert_eq!(answered.answer.add.len(), 1);
    assert_eq!(
        answered.problems,
        vec![Problem::new("add[1].quote", "required, but missing")]
    );
    // An unchanged reply ends the corrections early.
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn the_callers_check_is_corrected_like_the_readers_problems() {
    let provider = Scripted::new(&[
        Some(r#"{"add":[{"seq":1,"quote":"paraphrase"}]}"#),
        Some(r#"{"add":[{"seq":1,"quote":"exact"}]}"#),
    ]);
    let answered = run(&provider, |update: &Update| {
        update
            .add
            .indexed()
            .filter(|(_, pin)| pin.quote != "exact")
            .map(|(index, _)| Problem::new(format!("add[{index}].quote"), "not an exact passage"))
            .collect()
    })
    .await
    .unwrap();
    assert!(answered.problems.is_empty());
    assert!(last_ask(&provider).contains("add[0].quote: not an exact passage"));
}

#[tokio::test]
async fn no_object_after_a_correction_is_unusable() {
    let provider = Scripted::new(&[Some("I cannot help."), Some("Still prose.")]);
    let error = run(&provider, none).await.unwrap_err();
    let unusable = error.downcast_ref::<Unusable>().expect("unusable");
    assert_eq!(unusable.problems[0].path, ".");
    assert!(last_ask(&provider).contains("whole JSON object"));
}

#[tokio::test]
async fn a_reply_that_reads_after_one_correction_ends_the_call() {
    let provider = Scripted::new(&[Some("{}"), Some(r#"{"add":[]}"#)]);
    let answered = run(&provider, none).await.unwrap();
    assert!(answered.answer.add.is_empty());
    assert_eq!(provider.requests().len(), 2);
}

#[tokio::test]
async fn a_cut_off_reply_is_sent_once_more_with_twice_the_room() {
    let provider = Scripted::new(&[None, Some(r#"{"add":[]}"#)]);
    run(&provider, none).await.unwrap();
    let rooms: Vec<_> = provider.requests().iter().map(|(_, room)| *room).collect();
    assert_eq!(rooms, vec![100, 200]);
}

#[tokio::test]
async fn a_correction_that_does_not_fit_restates_the_task() {
    // Showing this long first answer again would overflow the window.
    let first = json!({"retire": [{"seq": 1, "quote": "x".repeat(4000)}]}).to_string();
    let provider = Scripted::new(&[Some(&first), Some(r#"{"add":[]}"#)]);
    let messages = task();
    let call = Call {
        messages: &messages,
        output_tokens: 100,
        output_ceiling: 100,
        context_tokens: estimate_tokens(&messages) + 400,
    };
    ask::<Update, _>(&provider, call, none, &mut |_| {})
        .await
        .unwrap();
    let requests = provider.requests();
    // The answer so far is left out, and the problems join the task's own
    // user message: strict chat templates refuse two user turns in a row.
    assert_eq!(requests[1].0.len(), 2);
    assert_eq!(requests[1].0[1].role, Role::User);
    let ask = last_ask(&provider);
    assert!(
        ask.starts_with("sources\n\n") && ask.contains("whole JSON object"),
        "{ask}"
    );
}

#[tokio::test]
async fn a_correction_the_window_cannot_hold_is_not_sent() {
    let provider = Scripted::new(&[Some(r#"{"retire":[]}"#)]);
    let messages = task();
    let call = Call {
        messages: &messages,
        output_tokens: 100,
        output_ceiling: 100,
        context_tokens: estimate_tokens(&messages) + 100,
    };
    let error = ask::<Update, _>(&provider, call, none, &mut |_| {})
        .await
        .unwrap_err();
    assert!(error.is::<Unusable>());
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn a_partial_correction_takes_only_what_it_asked_for() {
    // The model echoes the whole schema with empty placeholders.
    let provider = Scripted::new(&[
        Some(r#"{"add":[{"seq":1,"quote":"kept"}],"retire":[{"seq":2}],"note":"kept"}"#),
        Some(r#"{"add":[],"retire":[{"seq":2,"quote":"fixed"}],"note":""}"#),
    ]);
    let answered = run(&provider, none).await.unwrap();
    assert_eq!(answered.answer.add.iter().next().unwrap().quote, "kept");
    assert_eq!(answered.answer.retire.iter().next().unwrap().quote, "fixed");
    assert_eq!(answered.answer.note.as_deref(), Some("kept"));
}

#[tokio::test]
async fn an_empty_reply_is_not_shown_back_as_an_empty_turn() {
    let provider = Scripted::new(&[Some("  "), Some(r#"{"add":[]}"#)]);
    run(&provider, none).await.unwrap();
    let requests = provider.requests();
    assert!(requests[1].0.iter().all(|message| {
        message
            .content
            .as_deref()
            .is_some_and(|text| !text.trim().is_empty())
    }));
    assert_eq!(requests[1].0.len(), 2);
}

#[tokio::test]
async fn a_cut_off_reply_is_given_more_until_the_ceiling() {
    for (replies, answered) in [
        (vec![None, None, None, Some(r#"{"add":[]}"#)], true),
        (vec![None; 8], false),
    ] {
        let provider = Scripted::new(&replies);
        let messages = task();
        let call = Call {
            messages: &messages,
            output_tokens: 100,
            output_ceiling: 700,
            context_tokens: estimate_tokens(&messages) + 10_000,
        };
        let reply = ask::<Update, _>(&provider, call, none, &mut |_| {}).await;
        assert_eq!(reply.is_ok(), answered);
        let rooms: Vec<_> = provider.requests().iter().map(|(_, room)| *room).collect();
        assert_eq!(rooms, vec![100, 200, 400, 700]);
    }
}

#[tokio::test]
async fn a_larger_retry_stays_within_the_window() {
    let provider = Scripted::new(&[None, Some(r#"{"add":[]}"#)]);
    let messages = task();
    let call = Call {
        messages: &messages,
        output_tokens: 100,
        output_ceiling: 400,
        context_tokens: estimate_tokens(&messages) + 150,
    };
    ask::<Update, _>(&provider, call, none, &mut |_| {})
        .await
        .unwrap();
    let rooms: Vec<_> = provider.requests().iter().map(|(_, room)| *room).collect();
    assert_eq!(rooms, vec![100, 150]);
}

#[test]
fn the_document_is_found_wherever_the_reply_put_it() {
    let object = r#"{"findings":[{"key":"a","text":"use {} and \"quotes\""}],"next_action":"d"}"#;
    for reply in [
        object.to_owned(),
        format!("```json\n{object}\n```"),
        format!("Here is the extraction:\n\n{object}\n"),
        format!("<think>I will emit {{findings}} and {{}}.</think>\n{object}"),
        format!("```\n{object}\n```\nThat covers it."),
    ] {
        let value = document(&reply).unwrap_or_else(|| panic!("no object in {reply:?}"));
        assert_eq!(value["findings"][0]["text"], "use {} and \"quotes\"");
        assert_eq!(value["next_action"], "d");
    }
    // Reasoning is left out, and braces inside a parsed object use no candidates.
    let thinking = format!(
        "<think>The input was {{\"findings\":[{{\"key\":\"a much longer quoted example\",\"text\":\"x\"}}]}} {}</think>{{\"findings\":[]}}",
        "{} ".repeat(20)
    );
    assert_eq!(document(&thinking), Some(json!({"findings": []})));
    let answer = json!({"findings": [{"key": "k", "text": "t".repeat(200)}]});
    let braces = format!("{{\"code\":\"{}\"}} then {answer}", "{".repeat(100));
    assert_eq!(document(&braces), Some(answer));
    assert!(document("I could not extract anything useful.").is_none());
    assert!(document(r#"{"findings":[{"key":"a"#).is_none());
}

#[test]
fn entries_read_one_at_a_time() {
    let entries: Entries<Pin> =
        serde_json::from_value(json!([{"seq":1,"quote":"a"},"bad",{"seq":"x","quote":"b"}]))
            .unwrap();
    assert_eq!(entries.indexed().map(|(i, _)| i).collect::<Vec<_>>(), [0]);
    let problems = entries.problems("add");
    assert_eq!(problems[0].path, "add[1]");
    assert_eq!(problems[1].path, "add[2].seq");
    let lone: Entries<Pin> = serde_json::from_value(json!({"seq":1,"quote":"a"})).unwrap();
    assert_eq!(lone.len(), 1);
    let null: Entries<Pin> = serde_json::from_value(Value::Null).unwrap();
    assert!(null.is_empty());
    // A scalar is a malformed field, not an empty list.
    let error = decode::<Update>(&json!({"add": "none"})).unwrap_err();
    assert_eq!(error.path, "add");
}

#[test]
fn a_nullable_field_reads_null_as_absent() {
    #[derive(Debug, Deserialize)]
    struct Review {
        #[serde(default, deserialize_with = "nullable")]
        reason: String,
    }
    let review: Review = serde_json::from_value(json!({"reason": null})).unwrap();
    assert_eq!(review.reason, "");
}
