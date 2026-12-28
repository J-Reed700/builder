use super::schema::{McpToolSpec, check_tool_spec, is_valid_function_name, resolve_listing};
use serde_json::json;

fn spec(name: &str, padding: usize) -> McpToolSpec {
    McpToolSpec {
        server: "s".into(),
        name: name.into(),
        description: String::new(),
        input_schema: json!({"type": "object", "properties": {}, "pad": "x".repeat(padding)}),
    }
}

#[test]
fn same_named_tools_resolve_the_same_way_whatever_order_the_server_lists_them() {
    let mut small = spec("dup", 1);
    small.description = "small".into();
    let mut large = spec("dup", 100);
    large.description = "large".into();
    let other = spec("other", 0);

    let resolve = |listing: Vec<McpToolSpec>| {
        let mut specs = listing;
        let mut warnings = Vec::new();
        resolve_listing(&mut specs, &mut warnings);
        (specs, warnings)
    };
    let (forward, forward_warnings) = resolve(vec![small.clone(), large.clone(), other.clone()]);
    let (reversed, reversed_warnings) = resolve(vec![other, large, small.clone()]);

    assert_eq!(forward, reversed);
    assert_eq!(forward.len(), 2);
    assert_eq!(forward[0], small, "the smaller schema sorts first and wins");
    assert_eq!(forward_warnings, reversed_warnings);
    assert_eq!(forward_warnings.len(), 1, "{forward_warnings:?}");
    assert!(forward_warnings[0].contains("duplicate tool name"));
}

#[test]
fn server_schema_budget_skips_a_tool_that_does_not_fit_and_admits_smaller_later_ones() {
    // Each schema is ~15 KiB, under the per-tool cap; nine exceed the 128 KiB budget.
    let mut specs: Vec<McpToolSpec> = (0..10)
        .rev()
        .map(|i| spec(&format!("tool{i}"), 15 * 1024))
        .collect();
    // Sorts after the tools that overflow the budget, yet still fits.
    specs.push(spec("zz", 0));
    assert!(specs.iter().all(|s| check_tool_spec(s).is_ok()));
    let mut warnings = Vec::new();
    resolve_listing(&mut specs, &mut warnings);
    let kept: Vec<&str> = specs.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(
        kept,
        [
            "tool0", "tool1", "tool2", "tool3", "tool4", "tool5", "tool6", "tool7", "zz"
        ]
    );
    assert_eq!(warnings.len(), 2, "{warnings:?}");
}

#[test]
fn function_names_are_checked_after_namespacing() {
    assert!(is_valid_function_name("mcp__srv__tool-1"));
    assert!(!is_valid_function_name("mcp__srv__bad.tool"));
    // A 64-character tool name overflows once `mcp__<server>__` is prepended.
    assert!(check_tool_spec(&spec(&"t".repeat(60), 0)).is_err());
    assert!(check_tool_spec(&spec(&"t".repeat(50), 0)).is_ok());
}
