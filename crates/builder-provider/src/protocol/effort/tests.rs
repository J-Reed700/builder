use super::*;
use ReasoningEffort::{High, Low, Max, Medium, Minimal, None as Off, Xhigh};
use serde_json::json;

static NO_BODY: BTreeMap<String, Value> = BTreeMap::new();

#[test]
fn chat_sends_the_level_or_flips_the_llama_cpp_template() {
    assert_eq!(chat("m", Medium, false), Chat::Field("medium"));
    assert_eq!(chat("m", Off, false), Chat::Field("none"));
    assert_eq!(chat("m", Off, true), Chat::TemplateOff);
    // Only `none` has a template form; the rest is the field even on llama.cpp.
    assert_eq!(chat("m", High, true), Chat::Field("high"));
    assert_eq!(chat("m", Max, false), Chat::Field("xhigh"));
}

#[test]
fn openai_models_clamp_to_the_levels_they_accept() {
    for (model, asked, sent) in [
        ("o3", Off, "low"),
        ("o4-mini", Minimal, "low"),
        ("o3", Max, "high"),
        ("gpt-5", Off, "minimal"),
        ("gpt-5-mini", Xhigh, "high"),
        ("gpt-5.1", Off, "none"),
        ("gpt-5.2", Max, "xhigh"),
        ("gpt-4.1", Low, "low"),
        ("qwen3:8b", Off, "none"),
        ("deepseek-reasoner", Medium, "medium"),
    ] {
        assert_eq!(
            chat(model, asked, false),
            Chat::Field(sent),
            "{model} {asked}"
        );
        assert_eq!(
            responses(model, Some(asked), false),
            if model.starts_with("gpt-4") {
                Responses::NotReasoning
            } else {
                Responses::Effort(sent)
            },
            "{model} {asked}"
        );
    }
    assert_eq!(responses("o3", None, false), Responses::ModelDefault);
    assert!(!responses("gpt-4.1", None, false).sends_reasoning());
}

#[test]
fn anthropic_budgets_stay_below_max_tokens_and_never_ask_for_room_that_is_not_there() {
    const M: &str = "claude-sonnet-4-5";
    assert_eq!(anthropic_budget(M, Off, 64_000), None);
    assert_eq!(anthropic_budget(M, Minimal, 64_000), Some(1024));
    assert_eq!(anthropic_budget(M, High, 64_000), Some(24576));
    assert_eq!(anthropic_budget(M, Max, 64_000), Some(49152));
    // Clamped to leave the reply 1024 tokens.
    assert_eq!(anthropic_budget(M, High, 8192), Some(7168));
    // No room for the 1024 minimum plus a reply: no thinking at all.
    assert_eq!(anthropic_budget(M, Low, 2047), None);
    assert_eq!(anthropic_budget(M, Low, 2048), Some(1024));
    // Claude 3.5 and older have no extended thinking to ask for.
    assert_eq!(
        anthropic_budget("claude-3-5-sonnet-latest", High, 64_000),
        None
    );
    assert_eq!(
        anthropic_budget("claude-3-7-sonnet-latest", High, 64_000),
        Some(24576)
    );
}

#[test]
fn gemini_budgets_follow_the_model_family_and_the_output_allowance() {
    let budget = |model: &str, effort, max_output| {
        gemini(model, effort, max_output).map(|thinking| match thinking {
            Thinking::Budget(n) => n.to_string(),
            Thinking::Level(level) => level.to_owned(),
        })
    };
    // 2.5 Pro cannot be switched off: `none` is its minimum.
    assert_eq!(
        budget("gemini-2.5-pro", Off, 65_536).as_deref(),
        Some("128")
    );
    assert_eq!(
        budget("gemini-2.5-flash", Off, 65_536).as_deref(),
        Some("0")
    );
    assert_eq!(
        budget("gemini-2.5-flash-lite", Off, 65_536).as_deref(),
        Some("0")
    );
    // Flash tops out at 24576; Pro at 32768.
    assert_eq!(
        budget("gemini-2.5-flash", Max, 65_536).as_deref(),
        Some("24576")
    );
    assert_eq!(
        budget("gemini-2.5-pro", Max, 65_536).as_deref(),
        Some("32768")
    );
    assert_eq!(
        budget("models/gemini-2.5-pro", Medium, 65_536).as_deref(),
        Some("10240")
    );
    // Thinking counts toward maxOutputTokens: keep 1024 for the reply.
    assert_eq!(
        budget("gemini-2.5-pro", High, 16_384).as_deref(),
        Some("15360")
    );
    // Gemini 3 thinks by level; Flash has more of them.
    assert_eq!(
        budget("gemini-3-pro", Minimal, 8192).as_deref(),
        Some("low")
    );
    assert_eq!(
        budget("gemini-3-flash", Minimal, 8192).as_deref(),
        Some("minimal")
    );
    assert_eq!(
        budget("gemini-3-flash", Medium, 8192).as_deref(),
        Some("medium")
    );
    assert_eq!(budget("gemini-3-pro", Max, 8192).as_deref(), Some("high"));
    // No thinking control: nothing to send.
    assert_eq!(budget("gemini-2.0-flash", High, 8192), None);
    assert!(
        Thinking::Budget(0)
            .config()
            .get("includeThoughts")
            .is_none()
    );
}

#[test]
fn every_level_has_a_description_on_every_api() {
    for api in Api::ALL {
        for level in ReasoningEffort::ALL {
            let text = describe(api, "gpt-5.1", level, 8192, &NO_BODY);
            assert!(
                !text.is_empty() && !text.contains("unreachable"),
                "{api} {level}"
            );
        }
    }
    assert!(describe(Api::OpenAiResponses, "o3", Off, 8192, &NO_BODY).contains("\"low\""));
    assert!(
        describe(Api::OpenAiResponses, "gpt-5.1", Off, 8192, &NO_BODY)
            .contains("turns reasoning off")
    );
    assert!(
        describe(Api::Gemini, "gemini-2.0-flash", High, 8192, &NO_BODY).starts_with("no effect")
    );
}

/// The numbers `describe` prints are the ones the encoder sends, at an
/// allowance far below the old hard-coded 64k and 65k.
#[test]
fn describe_gives_the_numbers_the_encoded_body_carries_at_a_small_allowance() {
    use crate::protocol::{Options, Protocol};
    use builder_core::domain::protocol::{Message, Role};
    let options = |max_output_tokens| Options {
        max_output_tokens,
        json_mode: false,
        suppress_thinking: false,
        llama_cpp: false,
    };
    let runtime = |model: &str| SessionRuntimeConfig {
        model: model.into(),
        reasoning_effort: Some(High),
        ..SessionRuntimeConfig::from_profile(&builder_config::Profile::default())
    };
    let messages = [Message::text(Role::User, "hi")];
    for max in [4096, 8192] {
        let anthropic = Protocol::Anthropic
            .encode(&runtime("claude-sonnet-4-5"), &messages, &[], &options(max))
            .unwrap()
            .body;
        let budget = anthropic["thinking"]["budget_tokens"].as_u64().unwrap();
        let text = describe(Api::Anthropic, "claude-sonnet-4-5", High, max, &NO_BODY);
        assert!(
            text.contains(&format!("budget_tokens={budget}")),
            "{max}: {text}"
        );
        assert_eq!(budget as usize, max - OUTPUT_RESERVE);

        let gemini = Protocol::Gemini
            .encode(&runtime("gemini-2.5-pro"), &messages, &[], &options(max))
            .unwrap()
            .body;
        let budget = gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"]
            .as_u64()
            .unwrap();
        let text = describe(Api::Gemini, "gemini-2.5-pro", High, max, &NO_BODY);
        assert!(
            text.contains(&format!("thinkingBudget={budget}")),
            "{max}: {text}"
        );
        assert_eq!(budget as usize, max - OUTPUT_RESERVE);
    }
    // No room at all: both say so.
    let text = describe(Api::Anthropic, "claude-sonnet-4-5", High, 1500, &NO_BODY);
    assert!(text.contains("no room"), "{text}");
}

#[test]
fn effort_clamps_to_the_levels_each_model_family_takes() {
    for (model, asked, sent) in [
        ("gpt-5-codex", Minimal, "low"),
        ("gpt-5-codex", Off, "low"),
        ("gpt-5-pro", Low, "high"),
        ("gpt-5.1", Minimal, "low"),
        ("gpt-5.1", Xhigh, "high"),
        ("gpt-5.1-codex-max", Xhigh, "xhigh"),
        ("gpt-5.1-codex", Off, "low"),
        ("gpt-5.2-pro", Low, "medium"),
        ("openai/o3", Off, "low"),
    ] {
        assert_eq!(
            chat(model, asked, false),
            Chat::Field(sent),
            "{model} {asked}"
        );
    }
}

#[test]
fn sampling_is_dropped_only_where_the_api_rejects_it() {
    let names = |api, model, on| rejected_sampling(api, model, on).to_vec();
    // Anthropic with thinking: the three it rejects.
    assert_eq!(
        names(Api::Anthropic, "claude-sonnet-4-5", true),
        ["temperature", "top_p", "top_k"]
    );
    assert!(names(Api::Anthropic, "claude-sonnet-4-5", false).is_empty());
    // OpenAI reasoning families, on both OpenAI APIs.
    for api in [Api::OpenAi, Api::OpenAiResponses] {
        for model in [
            "o1",
            "o3-mini",
            "o4-mini",
            "gpt-5",
            "gpt-5.1",
            "codex-mini-latest",
            "openai/gpt-5-mini",
        ] {
            assert_eq!(names(api, model, true), ALL_SAMPLING, "{api} {model}");
            // `reasoning.effort = none` takes sampling again.
            assert!(names(api, model, false).is_empty(), "{api} {model}");
        }
        for model in [
            "gpt-4o",
            "gpt-5-chat-latest",
            "chatgpt-4o-latest",
            "qwen3-32b",
        ] {
            assert!(names(api, model, true).is_empty(), "{api} {model}");
        }
    }
    // Gemini and Chat Completions to anything else keep everything.
    assert!(names(Api::Gemini, "gemini-2.5-pro", true).is_empty());
    assert!(names(Api::OpenAi, "qwen3-32b", true).is_empty());
    assert!(names(Api::OpenAi, "deepseek-reasoner", true).is_empty());
}

#[test]
fn the_note_names_what_is_not_sent_and_why() {
    let completion = CompletionOptions {
        temperature: Some(0.3),
        top_k: Some(20),
        min_p: Some(0.05),
        ..CompletionOptions::default()
    };
    let note =
        |api, model, effort| sampling_note(api, model, effort, None, 8192, &completion, &NO_BODY);
    let text = note(Api::Anthropic, "claude-sonnet-4-5", Some(High)).unwrap();
    assert!(
        text.contains("temperature, top_k not sent: extended thinking"),
        "{text}"
    );
    assert!(text.contains("min_p not sent"), "{text}");
    // Thinking off: only what the API has no field for.
    let text = note(Api::Anthropic, "claude-sonnet-4-5", None).unwrap();
    assert!(!text.contains("temperature"), "{text}");
    let text = note(Api::OpenAi, "o3", None).unwrap();
    assert!(
        text.contains("temperature, min_p not sent: o3 reasons"),
        "{text}"
    );
    assert!(note(Api::OpenAi, "qwen3-32b", Some(High)).is_none());
    assert!(note(Api::OpenAi, "o3", Some(High)).is_some());
    // `gpt-5.1` does not reason unless asked to, so it is told nothing by default.
    assert!(note(Api::OpenAi, "gpt-5.1", None).is_none());
    assert!(note(Api::OpenAi, "gpt-5.1", Some(Low)).is_some());
    let text = note(Api::Gemini, "gemini-2.5-pro", Some(High)).unwrap();
    assert!(!text.contains("temperature"), "{text}");
    assert!(
        sampling_note(
            Api::OpenAi,
            "o3",
            None,
            None,
            8192,
            &CompletionOptions::default(),
            &NO_BODY
        )
        .is_none()
    );
}

/// The note and the encoder answer "is thinking on" from the same inputs:
/// an `extra_body.thinking` the user wrote counts, as it does in the body.
#[test]
fn the_note_reads_extra_body_thinking_like_the_encoder() {
    let completion = CompletionOptions {
        temperature: Some(0.3),
        ..CompletionOptions::default()
    };
    let mut body = BTreeMap::new();
    body.insert(
        "thinking".into(),
        json!({"type": "enabled", "budget_tokens": 2048}),
    );
    let text = sampling_note(
        Api::Anthropic,
        "claude-sonnet-4-5",
        None,
        None,
        8192,
        &completion,
        &body,
    )
    .expect("thinking is on through extra_body");
    assert!(text.contains("temperature not sent"), "{text}");
    body.insert("thinking".into(), json!({"type": "disabled"}));
    assert!(
        sampling_note(
            Api::Anthropic,
            "claude-sonnet-4-5",
            Some(High),
            None,
            8192,
            &completion,
            &body
        )
        .is_none_or(|text| !text.contains("temperature")),
    );
    // `describe` says when the user's own key replaces the translation.
    let text = describe(Api::Anthropic, "claude-sonnet-4-5", High, 8192, &body);
    assert!(text.contains("extra_body.thinking"), "{text}");
}

/// The Anthropic id shapes it goes by on Bedrock, Vertex and OpenRouter,
/// parsed by one normaliser in either order of family and version.
#[test]
fn the_anthropic_gate_reads_every_wrapper_of_a_claude_id() {
    let (budget, adaptive) = ("B", "A");
    const TOO_OLD: &str = "O";
    const UNKNOWN: &str = "U";
    for (id, expected) in [
        // Bedrock, with region, vendor, date, `-v` and `:N`.
        ("anthropic.claude-3-5-sonnet-20241022-v2:0", TOO_OLD),
        ("us.anthropic.claude-3-5-sonnet-20241022-v2:0", TOO_OLD),
        ("eu.anthropic.claude-3-7-sonnet-20250219-v1:0", budget),
        ("apac.anthropic.claude-sonnet-4-20250514-v1:0", budget),
        ("bedrock/anthropic.claude-3-opus-20240229-v1:0", TOO_OLD),
        // Vertex, with `@date`.
        ("claude-3-5-sonnet-v2@20241022", TOO_OLD),
        ("claude-3-5-sonnet@20240620", TOO_OLD),
        ("claude-sonnet-4@20250514", budget),
        ("vertex/claude-opus-4-1@20250805", budget),
        // OpenRouter, dotted versions and variants.
        ("anthropic/claude-3.5-sonnet", TOO_OLD),
        ("anthropic/claude-3.7-sonnet:thinking", budget),
        ("anthropic/claude-sonnet-4.5", budget),
        // Direct ids, family first or version first.
        ("claude-3-5-sonnet", TOO_OLD),
        ("claude-3.5-sonnet", TOO_OLD),
        ("claude-3-7-sonnet", budget),
        ("claude-3-7-sonnet-latest", budget),
        ("claude-3-haiku-20240307", TOO_OLD),
        ("claude-3-opus", TOO_OLD),
        ("claude-haiku-4-5", budget),
        ("claude-haiku-4-5-20251001", budget),
        ("claude-opus-4-1", budget),
        ("claude-sonnet-4-6", adaptive),
        ("CLAUDE-SONNET-4-5", budget),
        // 4.7 and later take adaptive thinking and answer 400 to a budget.
        ("claude-opus-4-7", adaptive),
        ("claude-opus-5-5", adaptive),
        ("claude-sonnet-5", adaptive),
        // Not family-and-version: unknown, so no thinking block.
        ("claude-v2", UNKNOWN),
        ("claude-2.1", UNKNOWN),
        ("claude-instant-1.2", UNKNOWN),
        ("claude", UNKNOWN),
        ("my-deployment", UNKNOWN),
        ("claude-sonnet", UNKNOWN),
    ] {
        let kind = match claude_mode(id) {
            ClaudeMode::Off => TOO_OLD,
            ClaudeMode::Budget { .. } => budget,
            ClaudeMode::Adaptive { .. } => adaptive,
            ClaudeMode::Unknown => UNKNOWN,
        };
        assert_eq!(kind, expected, "{id}");
        assert_eq!(
            anthropic_budget(id, High, 64_000).is_some(),
            expected == budget,
            "{id}"
        );
    }
    // An unknown id is told, once, that the effort is ignored.
    let notes = request_notes(
        Api::Anthropic,
        "my-deployment",
        Some(High),
        None,
        8192,
        &CompletionOptions::default(),
        &NO_BODY,
    );
    assert!(
        notes
            .iter()
            .any(|n| n.contains("reasoning_effort high is ignored")),
        "{notes:?}"
    );
    // ...unless the user wrote the thinking block themselves.
    let mut body = BTreeMap::new();
    body.insert(
        "thinking".into(),
        json!({"type": "enabled", "budget_tokens": 2048}),
    );
    assert!(
        request_notes(
            Api::Anthropic,
            "my-deployment",
            Some(High),
            None,
            8192,
            &CompletionOptions::default(),
            &body
        )
        .is_empty()
    );
}

/// OpenAI families by explicit grammar: look-alike ids are not families.
#[test]
fn openai_families_are_an_explicit_grammar_not_a_prefix() {
    for yes in [
        "o1",
        "o3",
        "o3-mini",
        "o4-mini",
        "o4-mini-2025-04-16",
        "o3-pro",
        "o3-deep-research",
        "o1-preview",
        "openai/o3",
        "gpt-5",
        "gpt-5-mini",
        "gpt-5.1",
        "gpt-5.2-pro",
        "gpt-5-codex",
        "gpt-5.1-codex-max",
        "gpt-5-2025-08-07",
        "codex-mini-latest",
    ] {
        assert!(is_reasoning_family(yes), "{yes}");
    }
    for no in [
        "o1-like-local",
        "o200k",
        "o3pro",
        "o-lora",
        "gpt-5-chat-latest",
        "gpt-5.1-chat-latest",
        "gpt-4o",
        "gpt-4.1",
        "chatgpt-4o-latest",
        "gpt-50",
        "gpt-5.x",
        "gpt-5-llama-merge",
        "qwen3-32b",
        "deepseek-reasoner",
        "codex-experimental",
        "my-azure-o3",
        "prod-gpt5",
    ] {
        assert!(!is_reasoning_family(no), "{no}");
    }
    // An effort on another vendor's `-chat` model is the user's opt-in.
    assert_eq!(
        responses("qwen-chat", Some(High), false),
        Responses::Effort("high")
    );
    assert_eq!(
        responses("deepseek-chat", Some(Low), false),
        Responses::Effort("low")
    );
    assert_eq!(
        responses("gpt-5-chat-latest", Some(High), false),
        Responses::NotReasoning
    );
    assert_eq!(
        responses("gpt-4o", Some(High), false),
        Responses::NotReasoning
    );
}

#[test]
fn claude_budget_and_gemini_budget_clamp_to_valid_ranges() {
    assert_eq!(
        claude_budget("claude-sonnet-4-5-20250929", 3072, 16384),
        Some(json!({"type": "enabled", "budget_tokens": 3072}))
    );
    assert_eq!(
        claude_budget("claude-sonnet-4-5-20250929", 20_000, 4096),
        Some(json!({"type": "enabled", "budget_tokens": 3072}))
    );
    assert_eq!(
        claude_budget("claude-sonnet-4-5-20250929", 512, 16384),
        Some(json!({"type": "enabled", "budget_tokens": 1024}))
    );
    assert_eq!(claude_budget("claude-sonnet-4-5-20250929", 512, 1500), None);

    assert_eq!(
        gemini_budget("gemini-2.5-pro", 3072, 16384),
        Some(Thinking::Budget(3072))
    );
    assert_eq!(
        gemini_budget("gemini-2.5-pro", 64, 16384),
        Some(Thinking::Budget(128))
    );
    assert_eq!(gemini_budget("gemini-3-pro-preview", 3072, 16384), None);

    // Without room for the model's least budget, a model that must think
    // gets that one and any other does not think. Sending none would leave
    // the budget to the model, which can use up the whole reply.
    for (model, max_output, sent) in [
        ("gemini-2.5-pro", 512, 128),
        ("gemini-2.5-pro", 1151, 128),
        ("gemini-2.5-pro", 1153, 129),
        ("gemini-2.5-flash", 512, 0),
        ("gemini-2.5-flash", 1024, 0),
        ("gemini-2.5-flash", 1025, 1),
        ("gemini-2.5-flash-lite", 1535, 0),
        ("gemini-2.5-flash-lite", 1536, 512),
    ] {
        let sent = Some(Thinking::Budget(sent));
        assert_eq!(
            gemini(model, High, max_output),
            sent,
            "{model} {max_output}"
        );
        assert_eq!(
            gemini_budget(model, 4096, max_output),
            sent,
            "{model} {max_output}"
        );
    }
    for max_output in [100, 16384] {
        assert_eq!(
            gemini("gemini-2.5-pro", Off, max_output),
            Some(Thinking::Budget(128))
        );
        assert_eq!(
            gemini("gemini-2.5-flash", Off, max_output),
            Some(Thinking::Budget(0))
        );
    }
}

/// `/effort` and the notes say what the encoders do with a budget.
#[test]
fn a_budget_is_described_as_sent_or_noted_as_ignored() {
    let describe =
        |api, model, effort| describe_reasoning(api, model, effort, Some(3072), 16_384, &NO_BODY);
    let claude = describe(Api::Anthropic, "claude-sonnet-4-5", Some(High));
    assert!(claude.contains("budget_tokens=3072"), "{claude}");
    assert!(!claude.contains("budget_tokens=15360"), "{claude}");
    let gemini = describe(Api::Gemini, "gemini-2.5-pro", None);
    assert!(gemini.contains("thinkingBudget=3072"), "{gemini}");
    let chat = describe(Api::OpenAi, "qwen3-32b", Some(High));
    assert!(chat.contains("reasoning_effort=\"high\""), "{chat}");
    assert!(chat.contains("reasoning_budget_tokens=3072"), "{chat}");

    let sampling = CompletionOptions {
        temperature: Some(0.3),
        ..CompletionOptions::default()
    };
    let notes = |api, model, effort| {
        request_notes(api, model, effort, Some(3072), 16_384, &sampling, &NO_BODY)
    };
    for (api, model, effort) in [
        (Api::Anthropic, "claude-opus-4-7", None),
        (Api::Anthropic, "claude-sonnet-4-5", Some(Off)),
        (Api::Gemini, "gemini-3-pro-preview", None),
        (Api::OpenAiResponses, "gpt-5", None),
        (Api::OpenAi, "o3", None),
    ] {
        let notes = notes(api, model, effort);
        assert!(
            notes
                .iter()
                .any(|n| n.starts_with("reasoning_budget_tokens 3072 is ignored")),
            "{model}: {notes:?}"
        );
    }
    // The budget alone turns thinking on, which drops the temperature.
    let notes = notes(Api::Anthropic, "claude-sonnet-4-5", None);
    assert_eq!(notes.len(), 1, "{notes:?}");
    assert!(notes[0].contains("temperature"), "{notes:?}");
}
