mod definition_tests {
    use super::super::setup::build_static_tool_definitions;
    use builder_config::Profile;

    #[test]
    fn a_read_only_run_is_not_offered_the_tools_that_write_memory() {
        let offered = |read_only| {
            build_static_tool_definitions(&Profile::default(), true, read_only)
                .iter()
                .filter_map(|tool| tool["function"]["name"].as_str())
                .filter(|name| name.starts_with("memory_"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
        };
        assert_eq!(offered(true), ["memory_search", "memory_get"]);
        assert_eq!(
            offered(false),
            [
                "memory_search",
                "memory_get",
                "memory_upsert",
                "memory_forget"
            ]
        );
    }
}

mod markup_tests {
    use super::super::{response::contains_tool_call_markup, setup::prompt_cache_key_for_session};

    #[test]
    fn a_tool_call_written_as_text_is_recognized_in_either_template_form() {
        let qwen = "I'll read it.\n<tool_call>\n<function=read_file>\n<parameter=path>\nsrc/main.rs\n</parameter>\n</function>\n</tool_call>";
        assert!(contains_tool_call_markup(qwen));
        assert!(contains_tool_call_markup(
            "<function=shell><parameter=command>ls</parameter></function>"
        ));
        let hermes = "<tool_call>\n{\"name\": \"read_file\", \"arguments\": {\"path\": \"a\"}}\n</tool_call>";
        assert!(contains_tool_call_markup(hermes));
    }

    #[test]
    fn prose_that_only_names_the_tags_is_an_answer() {
        assert!(!contains_tool_call_markup(
            "Qwen wraps calls in <tool_call> tags, and the server parses them."
        ));
        assert!(!contains_tool_call_markup("Use the <function=...> form."));
        assert!(!contains_tool_call_markup("All done: the tests pass."));
        // Prose about the format, with the tags but not a call's structure.
        assert!(!contains_tool_call_markup(
            "A call starts <function=name> and ends </function>, with <parameter=key> in between."
        ));
        assert!(!contains_tool_call_markup(
            "Hermes puts <tool_call>{a JSON object with \"name\"}</tool_call> around it."
        ));
    }

    #[test]
    fn markup_shown_as_code_is_an_answer() {
        let fenced = "The parser expects:\n```xml\n<tool_call>\n<function=read_file>\n<parameter=path>\na\n</parameter>\n</function>\n</tool_call>\n```\nThat is all.";
        assert!(!contains_tool_call_markup(fenced));
        let tilde = "~~~\n<tool_call>{\"name\": \"read_file\"}</tool_call>\n~~~";
        assert!(!contains_tool_call_markup(tilde));
        assert!(!contains_tool_call_markup(
            "Write `<function=shell><parameter=command>ls</parameter></function>` to call it."
        ));
        assert!(!contains_tool_call_markup(
            "Or ``<tool_call>{\"name\": \"shell\"}</tool_call>`` in Hermes."
        ));
        // Outside the code, a call is still one.
        assert!(contains_tool_call_markup(
            "```\nexample\n```\n<function=shell>\n<parameter=command>ls</parameter>\n</function>"
        ));
    }

    #[test]
    fn prompt_cache_key_for_session_is_stable_and_bounded() {
        let short = prompt_cache_key_for_session("2bc461f7-0000-4000-8000-000000000000");
        assert_eq!(short, "builder-2bc461f7-0000-4000-8000-000000000000");
        assert!(short.len() <= 64);

        let long_id = "a".repeat(120);
        let bounded = prompt_cache_key_for_session(&long_id);
        assert_eq!(bounded.len(), 64);
        assert!(bounded.starts_with("builder-"));
    }
}
