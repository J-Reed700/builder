//! Bounded result trimming for untrusted LSP payloads.

use anyhow::Result;
use serde_json::Value;

/// Bytes of language-server result one query returns at most.
pub(super) const RESULT_BYTES: usize = 20_000;

/// Fit a language server's result within [`RESULT_BYTES`]: a list (of
/// references, definitions or diagnostics — whether bare or inside a JSON-RPC
/// `result` or `payload.diagnostics` envelope) keeps the leading entries that
/// fit, and the count of the rest is returned; long text is shortened. A large
/// result is never refused, since the query has already run.
pub(super) fn fit_result(mut result: Value) -> Result<(Value, usize)> {
    if builder_core::text::json_byte_len(&result)? <= RESULT_BYTES {
        return Ok((result, 0));
    }
    let omitted = if let Some(items) = result.as_array_mut() {
        trim_array_in_place(items, 2)?
    } else if result.get("result").is_some_and(Value::is_array) {
        trim_envelope_array(&mut result, |root| {
            root.get_mut("result").and_then(Value::as_array_mut)
        })?
    } else if result
        .get("payload")
        .and_then(|payload| payload.get("diagnostics"))
        .is_some_and(Value::is_array)
    {
        trim_envelope_array(&mut result, |root| {
            root.get_mut("payload")
                .and_then(|payload| payload.get_mut("diagnostics"))
                .and_then(Value::as_array_mut)
        })?
    } else {
        0
    };
    if builder_core::text::json_byte_len(&result)? > RESULT_BYTES {
        crate::code::research::fit_output(&mut result, RESULT_BYTES)?;
    }
    Ok((result, omitted))
}

fn trim_envelope_array(
    root: &mut Value,
    locate: impl Fn(&mut Value) -> Option<&mut Vec<Value>>,
) -> Result<usize> {
    let mut items = {
        let Some(slot) = locate(root) else {
            return Ok(0);
        };
        std::mem::take(slot)
    };
    let overhead = builder_core::text::json_byte_len(root)?;
    let omitted = trim_array_in_place(&mut items, overhead)?;
    if let Some(slot) = locate(root) {
        *slot = items;
    }
    Ok(omitted)
}

/// Keep the longest prefix of `items` (at least one entry when non-empty)
/// whose serialized JSON fits within [`RESULT_BYTES`] given `overhead` bytes
/// for the enclosing structure (including the array's `[]` brackets).
fn trim_array_in_place(items: &mut Vec<Value>, overhead: usize) -> Result<usize> {
    if items.is_empty() {
        return Ok(0);
    }
    let mut used = overhead;
    let mut kept = 0usize;
    for (index, item) in items.iter().enumerate() {
        let added = builder_core::text::json_byte_len(item)? + usize::from(index > 0);
        if index > 0 && used.saturating_add(added) > RESULT_BYTES {
            break;
        }
        used = used.saturating_add(added);
        kept = index + 1;
    }
    let omitted = items.len() - kept;
    items.truncate(kept);
    Ok(omitted)
}
