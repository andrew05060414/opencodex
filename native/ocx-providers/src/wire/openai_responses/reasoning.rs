//! OpenAI-Responses reasoning sanitization, strip vs preserve policy, stepped effort mapping,
//! and summary/verbosity/include stripping.
//! Mirrors `src/adapters/openai-responses/reasoning.ts` and `request-strips.ts`.

use std::collections::HashSet;

use ocx_wire::{JsonDoc, JsonObject, JsonValue};

use crate::definition::{ProviderAuthKind, ProviderConfig};
use crate::quirks::reasoning::map_reasoning_effort;
use crate::resolve_merge::legacy_model_value;

const OCX_REASONING_PREFIX: &str = "ocxr1:";
const MODEL_TOOL_CALL_TYPES: &[&str] = &[
    "function_call",
    "custom_tool_call",
    "local_shell_call",
    "shell_call",
];

/// Stepped reasoning ladder resolution for local/routed Responses providers (including `omlx`).
/// Maps arbitrary requested efforts onto the nearest declared step at or below the requested rank.
pub const OMLX_STEPPED_EFFORTS: &[&str] = &["minimal", "low", "medium", "high", "xhigh", "max"];

#[derive(Debug, Clone, Default)]
pub struct SanitizeReasoningOptions {
    pub preserve_raw_reasoning_content: bool,
    pub drop_null_content_channel: bool,
    pub strip_encrypted_content: bool,
    pub drop_foreign_item_id: bool,
    pub require_plaintext_reasoning: bool,
}

/// Drops all `type: "reasoning"` items from `input` (e.g., `volcengine-coding-plan`).
pub fn drop_responses_reasoning_input_items(doc: &mut JsonDoc) -> bool {
    let Some(input) = doc.get("input").and_then(JsonValue::as_array) else {
        return false;
    };
    let filtered: Vec<JsonValue> = input
        .iter()
        .filter(|item| {
            item.as_object()
                .and_then(|o| o.get("type"))
                .and_then(JsonValue::as_str)
                != Some("reasoning")
        })
        .cloned()
        .collect();
    if filtered.len() == input.len() {
        return false;
    }
    let _ = doc.set("input", JsonValue::Array(filtered));
    true
}

fn has_plaintext_reasoning_content(content: Option<&JsonValue>) -> bool {
    content.and_then(JsonValue::as_array).is_some_and(|arr| {
        arr.iter().any(|part| {
            part.as_object().is_some_and(|o| {
                o.get("type").and_then(JsonValue::as_str) == Some("reasoning_text")
                    && o.get("text")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|s| !s.is_empty())
            })
        })
    })
}

fn plaintext_reasoning_backfill(obj: &JsonObject) -> JsonValue {
    let mut from_summary = Vec::new();
    if let Some(summary) = obj.get("summary").and_then(JsonValue::as_array) {
        for part in summary {
            if let Some(po) = part.as_object()
                && po.get("type").and_then(JsonValue::as_str) == Some("summary_text")
                && let Some(text) = po.get("text").and_then(JsonValue::as_str)
                && !text.is_empty()
            {
                let mut rt = JsonObject::new();
                rt.set("type", JsonValue::from("reasoning_text"));
                rt.set("text", JsonValue::from(text));
                from_summary.push(JsonValue::Object(rt));
            }
        }
    }
    if !from_summary.is_empty() {
        return JsonValue::Array(from_summary);
    }
    let mut placeholder = JsonObject::new();
    placeholder.set("type", JsonValue::from("reasoning_text"));
    placeholder.set("text", JsonValue::from(" "));
    JsonValue::Array(vec![JsonValue::Object(placeholder)])
}

fn is_assistant_turn_item(item: &JsonValue) -> bool {
    let Some(obj) = item.as_object() else {
        return false;
    };
    let ty = obj
        .get("type")
        .and_then(JsonValue::as_str)
        .or_else(|| obj.contains_key("role").then_some("message"));
    match ty {
        Some("reasoning") => true,
        Some("message") => obj.get("role").and_then(JsonValue::as_str) == Some("assistant"),
        Some(other) => other.ends_with("_call"),
        None => false,
    }
}

fn is_client_tool_call_item(item: &JsonValue) -> bool {
    item.as_object()
        .and_then(|o| o.get("type"))
        .and_then(JsonValue::as_str)
        .is_some_and(|ty| MODEL_TOOL_CALL_TYPES.contains(&ty))
}

fn backfill_bare_tool_call_turn_reasoning(input: &[JsonValue]) -> Option<Vec<JsonValue>> {
    let mut bare_starts: HashSet<usize> = HashSet::new();
    let mut turn_start: Option<usize> = None;
    let mut has_reasoning = false;
    let mut has_tool_call = false;

    for (idx, item) in input.iter().enumerate() {
        if !is_assistant_turn_item(item) {
            if let Some(start) = turn_start
                && has_tool_call
                && !has_reasoning
            {
                bare_starts.insert(start);
            }
            turn_start = None;
            has_reasoning = false;
            has_tool_call = false;
            continue;
        }
        if turn_start.is_none() {
            turn_start = Some(idx);
        }
        if item
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(JsonValue::as_str)
            == Some("reasoning")
        {
            has_reasoning = true;
        }
        if is_client_tool_call_item(item) {
            has_tool_call = true;
        }
    }
    if let Some(start) = turn_start
        && has_tool_call
        && !has_reasoning
    {
        bare_starts.insert(start);
    }
    if bare_starts.is_empty() {
        return None;
    }

    let mut out = Vec::with_capacity(input.len() + bare_starts.len());
    for (idx, item) in input.iter().enumerate() {
        if bare_starts.contains(&idx) {
            let mut rt = JsonObject::new();
            rt.set("type", JsonValue::from("reasoning_text"));
            rt.set("text", JsonValue::from(" "));
            let mut r = JsonObject::new();
            r.set("type", JsonValue::from("reasoning"));
            r.set("summary", JsonValue::Array(Vec::new()));
            r.set("content", JsonValue::Array(vec![JsonValue::Object(rt)]));
            out.push(JsonValue::Object(r));
        }
        out.push(item.clone());
    }
    Some(out)
}

/// Sanitizes replayed `reasoning` input items per destination preserve/strip/plaintext contract.
/// Mirrors `sanitizeReasoningInputContent` (`src/adapters/openai-responses/reasoning.ts`).
pub fn sanitize_reasoning_input_content(
    doc: &mut JsonDoc,
    opts: &SanitizeReasoningOptions,
) -> bool {
    let Some(input) = doc.get("input").and_then(JsonValue::as_array) else {
        return false;
    };
    let mut changed = false;
    let mut next_input: Vec<JsonValue> = Vec::with_capacity(input.len());

    for item in input {
        let Some(obj) = item.as_object() else {
            next_input.push(item.clone());
            continue;
        };
        if obj.get("type").and_then(JsonValue::as_str) != Some("reasoning") {
            next_input.push(item.clone());
            continue;
        }
        let has_raw_content = obj
            .get("content")
            .and_then(JsonValue::as_array)
            .is_some_and(|a| !a.is_empty());
        let has_ocx_envelope = obj
            .get("encrypted_content")
            .and_then(JsonValue::as_str)
            .is_some_and(|s| s.starts_with(OCX_REASONING_PREFIX));
        let has_status = obj.contains_key("status");
        let has_enc = obj.contains_key("encrypted_content");
        let missing_summary = !obj.contains_key("summary");
        let strip_enc = has_ocx_envelope || (opts.strip_encrypted_content && has_enc);
        let drop_id = opts.drop_foreign_item_id && obj.contains_key("id");
        let drop_null_content = opts.drop_null_content_channel
            && obj.contains_key("content")
            && obj.get("content").and_then(JsonValue::as_array).is_none();
        let blank_content = !drop_null_content
            && !opts.preserve_raw_reasoning_content
            && (has_raw_content || has_ocx_envelope);
        let missing_plaintext = opts.require_plaintext_reasoning
            && !has_plaintext_reasoning_content(obj.get("content"));

        if !blank_content
            && !has_status
            && !strip_enc
            && !drop_null_content
            && !missing_summary
            && !drop_id
            && !missing_plaintext
        {
            next_input.push(item.clone());
            continue;
        }

        changed = true;
        let mut next = obj.clone();
        if missing_summary {
            next.set("summary", JsonValue::Array(Vec::new()));
        }
        if drop_null_content {
            next.remove("content");
        }
        if has_status {
            next.remove("status");
        }
        if strip_enc {
            next.remove("encrypted_content");
        }
        if drop_id {
            next.remove("id");
        }
        if blank_content {
            next.set("content", JsonValue::Array(Vec::new()));
        }
        if missing_plaintext {
            let backfill = plaintext_reasoning_backfill(&next);
            next.set("content", backfill);
        }
        next_input.push(JsonValue::Object(next));
    }

    if opts.require_plaintext_reasoning
        && let Some(with_backfill) = backfill_bare_tool_call_turn_reasoning(&next_input)
    {
        next_input = with_backfill;
        changed = true;
    }

    if changed {
        let _ = doc.set("input", JsonValue::Array(next_input));
    }
    changed
}

/// Applies the routed provider's reasoning effort ladder (including `omlx` stepped reasoning
/// when configured with explicit/default effort steps) to `reasoning.effort`.
pub fn map_routed_responses_reasoning_effort(
    doc: &mut JsonDoc,
    provider: &ProviderConfig,
    model_id: &str,
    stepped_ladder: Option<&[&str]>,
) -> bool {
    if provider.auth_mode == Some(ProviderAuthKind::Forward) {
        return false;
    }
    let Some(reasoning_obj) = doc.get("reasoning").and_then(JsonValue::as_object) else {
        return false;
    };
    let declared_efforts = legacy_model_value(provider.model_reasoning_efforts.as_ref(), model_id)
        .map(Vec::as_slice)
        .or(provider.reasoning_efforts.as_deref());
    if declared_efforts.is_some_and(|e| e.is_empty()) && reasoning_obj.contains_key("effort") {
        let mut next = reasoning_obj.clone();
        next.remove("effort");
        if next.is_empty() {
            let _ = doc.remove("reasoning");
        } else {
            let _ = doc.set("reasoning", JsonValue::Object(next));
        }
        return true;
    }
    let Some(requested) = reasoning_obj
        .get("effort")
        .and_then(JsonValue::as_str)
        .map(str::to_owned)
    else {
        return false;
    };

    let has_configured_ladder = declared_efforts.is_some()
        || legacy_model_value(provider.model_reasoning_effort_map.as_ref(), model_id).is_some()
        || provider.reasoning_effort_map.is_some();

    let mapped = if has_configured_ladder {
        map_reasoning_effort(provider, model_id, Some(&requested))
    } else if let Some(steps) = stepped_ladder {
        map_stepped_reasoning_effort(&requested, steps)
    } else {
        return false;
    };

    match mapped {
        Some(ref m) if m != &requested => {
            if let Some(r_mut) = doc.get_mut("reasoning").and_then(JsonValue::as_object_mut) {
                r_mut.set("effort", JsonValue::from(m.as_str()));
                return true;
            }
            false
        }
        None if has_configured_ladder
            && matches!(requested.as_str(), "persistent" | "disabled") =>
        {
            let mut next = reasoning_obj.clone();
            next.remove("effort");
            if next.is_empty() {
                let _ = doc.remove("reasoning");
            } else {
                let _ = doc.set("reasoning", JsonValue::Object(next));
            }
            true
        }
        _ => false,
    }
}

/// Stepped reasoning helper (e.g., `omlx` stepped reasoning): clamps arbitrary requested effort
/// strings (`ultra` -> `max`, `none` -> `None`, stepped nearest lower/equal rank).
pub fn map_stepped_reasoning_effort(requested: &str, steps: &[&str]) -> Option<String> {
    if steps.is_empty() {
        return None;
    }
    let norm = requested.trim().to_ascii_lowercase();
    if norm == "none" || norm.is_empty() {
        return None;
    }
    let canonical = if norm == "ultra" {
        "max"
    } else {
        norm.as_str()
    };
    if let Some(&exact) = steps.iter().find(|&&s| s == canonical) {
        return Some(exact.to_owned());
    }
    let req_idx = OMLX_STEPPED_EFFORTS.iter().position(|&e| e == canonical)?;
    let best = steps
        .iter()
        .filter_map(|&s| {
            OMLX_STEPPED_EFFORTS
                .iter()
                .position(|&e| e == s)
                .map(|rank| (s, rank))
        })
        .filter(|&(_, rank)| rank <= req_idx)
        .max_by_key(|&(_, rank)| rank)
        .map(|(s, _)| s)
        .unwrap_or(steps[0]);
    Some(best.to_owned())
}

/// Strips `reasoning.summary: "none"` (internal hide-thinking sentinel).
pub fn strip_none_reasoning_summary(doc: &mut JsonDoc) -> bool {
    let Some(r) = doc.get("reasoning").and_then(JsonValue::as_object) else {
        return false;
    };
    if r.get("summary").and_then(JsonValue::as_str) != Some("none") {
        return false;
    }
    let mut next = r.clone();
    next.remove("summary");
    if next.is_empty() {
        let _ = doc.remove("reasoning");
    } else {
        let _ = doc.set("reasoning", JsonValue::Object(next));
    }
    true
}

/// Strips `reasoning.summary`, `reasoning.generate_summary`, and `stream_options.reasoning_summary_delivery`
/// when `modelSupportsReasoningSummaries[modelId] == false` (e.g., `subq`).
pub fn strip_disabled_reasoning_summaries(
    doc: &mut JsonDoc,
    provider: &ProviderConfig,
    model_id: &str,
) -> bool {
    if legacy_model_value(
        provider.model_supports_reasoning_summaries.as_ref(),
        model_id,
    ) != Some(&false)
    {
        return false;
    }
    let mut changed = false;
    if let Some(so) = doc.get("stream_options").and_then(JsonValue::as_object)
        && so.contains_key("reasoning_summary_delivery")
    {
        let mut next = so.clone();
        next.remove("reasoning_summary_delivery");
        if next.is_empty() {
            let _ = doc.remove("stream_options");
        } else {
            let _ = doc.set("stream_options", JsonValue::Object(next));
        }
        changed = true;
    }
    if let Some(r) = doc.get("reasoning").and_then(JsonValue::as_object)
        && (r.contains_key("summary") || r.contains_key("generate_summary"))
    {
        let mut next = r.clone();
        next.remove("summary");
        next.remove("generate_summary");
        if next.is_empty() {
            let _ = doc.remove("reasoning");
        } else {
            let _ = doc.set("reasoning", JsonValue::Object(next));
        }
        changed = true;
    }
    changed
}

/// Strips `text.verbosity` when `modelSupportsVerbosity[modelId] == false`.
pub fn strip_disabled_verbosity(
    doc: &mut JsonDoc,
    provider: &ProviderConfig,
    model_id: &str,
) -> bool {
    let disabled = legacy_model_value(provider.model_supports_verbosity.as_ref(), model_id)
        .copied()
        == Some(false);
    if !disabled {
        return false;
    }
    let Some(text) = doc.get("text").and_then(JsonValue::as_object) else {
        return false;
    };
    if !text.contains_key("verbosity") {
        return false;
    }
    let mut next = text.clone();
    next.remove("verbosity");
    if next.is_empty() {
        let _ = doc.remove("text");
    } else {
        let _ = doc.set("text", JsonValue::Object(next));
    }
    true
}

/// Strips `reasoning.enabled` (OCX inbound compatibility extension, not an OpenAI Responses field).
pub fn strip_internal_reasoning_enabled(doc: &mut JsonDoc) -> bool {
    let Some(r) = doc.get("reasoning").and_then(JsonValue::as_object) else {
        return false;
    };
    if !r.contains_key("enabled") {
        return false;
    }
    let mut next = r.clone();
    next.remove("enabled");
    if next.is_empty() {
        let _ = doc.remove("reasoning");
    } else {
        let _ = doc.set("reasoning", JsonValue::Object(next));
    }
    true
}

/// Removes `"output.encrypted_content"` from `include` (rejected by Azure, Meta, xAI, etc.).
pub fn strip_unsupported_output_include(doc: &mut JsonDoc) -> bool {
    let Some(include) = doc.get("include").and_then(JsonValue::as_array) else {
        return false;
    };
    let filtered: Vec<JsonValue> = include
        .iter()
        .filter(|item| item.as_str() != Some("output.encrypted_content"))
        .cloned()
        .collect();
    if filtered.len() == include.len() {
        return false;
    }
    if filtered.is_empty() {
        let _ = doc.remove("include");
    } else {
        let _ = doc.set("include", JsonValue::Array(filtered));
    }
    true
}
