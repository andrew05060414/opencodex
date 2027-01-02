//! OpenAI-Responses input transformations: stateless normalization, orphan tool recovery,
//! empty tool output annotation, item-ID stripping, and Z.AI image detail degradation.
//! Mirrors `src/adapters/openai-responses/tool-output-recovery.ts`, `canonical-forward.ts`,
//! `request-strips.ts`, and `zai-input.ts`.

use std::collections::{HashMap, HashSet};

use ocx_wire::{JsonDoc, JsonObject, JsonValue};

use crate::wire::openai_chat::parts::EMPTY_TOOL_OUTPUT_ANNOTATION;

const ZAI_RESPONSES_URL: &str = "https://api.z.ai/api/v1/responses";
const STATEFUL_ONLY_KEYS: &[&str] = &[
    "previous_response_id",
    "conversation",
    "background",
    "metadata",
    "prompt",
];
const UNSTORED_ID_KEEPING_TYPES: &[&str] =
    &["web_search_call", "video_metadata_call", "video_read_call"];

/// Drops stateless-incompatible top-level keys and pins `store: false`.
pub fn strip_stateful_responses_params(doc: &mut JsonDoc) -> bool {
    let mut changed = false;
    for key in STATEFUL_ONLY_KEYS {
        if doc.remove(key).ok().flatten().is_some() {
            changed = true;
        }
    }
    if doc.get("store").and_then(JsonValue::as_bool) != Some(false) {
        let _ = doc.set("store", JsonValue::Bool(false));
        changed = true;
    }
    changed
}

/// Removes `previous_response_id` when `strip` is true.
pub fn strip_previous_response_id(doc: &mut JsonDoc, strip: bool) -> bool {
    if !strip {
        return false;
    }
    doc.remove("previous_response_id").ok().flatten().is_some()
}

/// Strips `id` from input items when `store == false` (except hosted search/video cells).
pub fn strip_item_ids_when_unstored(doc: &mut JsonDoc, preserve_ids: bool) -> bool {
    if preserve_ids || doc.get("store").and_then(JsonValue::as_bool) != Some(false) {
        return false;
    }
    let Some(input) = doc.get_mut("input").and_then(JsonValue::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in input.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let ty = obj.get("type").and_then(JsonValue::as_str).unwrap_or("");
        if UNSTORED_ID_KEEPING_TYPES.contains(&ty) {
            continue;
        }
        if obj.remove("id").is_some() {
            changed = true;
        }
    }
    changed
}

fn is_whitespace_only_output_parts(parts: &[JsonValue]) -> bool {
    if parts.is_empty() {
        return true;
    }
    let mut saw_text = false;
    for part in parts {
        let Some(obj) = part.as_object() else {
            return false;
        };
        let ty = obj.get("type").and_then(JsonValue::as_str).unwrap_or("");
        match ty {
            "input_text" | "output_text" | "text" => {
                let Some(text) = obj.get("text").and_then(JsonValue::as_str) else {
                    return false;
                };
                saw_text = true;
                if !text.trim().is_empty() {
                    return false;
                }
            }
            "refusal" => {
                let Some(text) = obj.get("refusal").and_then(JsonValue::as_str) else {
                    return false;
                };
                saw_text = true;
                if !text.trim().is_empty() {
                    return false;
                }
            }
            _ => return false,
        }
    }
    saw_text
}

fn is_tool_output_empty(output: Option<&JsonValue>) -> bool {
    match output {
        Some(JsonValue::String(s)) => s.to_string_lossy().trim().is_empty(),
        Some(JsonValue::Array(parts)) => is_whitespace_only_output_parts(parts),
        _ => false,
    }
}

/// Rewrites present-but-empty `function_call_output` / `custom_tool_call_output` values to
/// `EMPTY_TOOL_OUTPUT_ANNOTATION` when enabled.
pub fn annotate_empty_responses_tool_outputs(doc: &mut JsonDoc, enabled: bool) -> bool {
    if !enabled {
        return false;
    }
    let Some(input) = doc.get_mut("input").and_then(JsonValue::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in input.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        let ty = obj.get("type").and_then(JsonValue::as_str);
        if !matches!(ty, Some("function_call_output" | "custom_tool_call_output")) {
            continue;
        }
        if is_tool_output_empty(obj.get("output")) {
            obj.set("output", JsonValue::from(EMPTY_TOOL_OUTPUT_ANNOTATION));
            changed = true;
        }
    }
    changed
}

fn is_repairable_tool_output(output: Option<&JsonValue>) -> bool {
    match output {
        Some(JsonValue::String(_)) => true,
        Some(JsonValue::Array(parts)) => parts.iter().all(|p| {
            let Some(o) = p.as_object() else {
                return false;
            };
            match o.get("type").and_then(JsonValue::as_str) {
                Some("output_text" | "text" | "input_text") => {
                    o.get("text").and_then(JsonValue::as_str).is_some()
                }
                Some("refusal") => o.get("refusal").and_then(JsonValue::as_str).is_some(),
                Some("encrypted_content") => o
                    .get("encrypted_content")
                    .and_then(JsonValue::as_str)
                    .is_some(),
                Some("input_image") => {
                    let has_url = o
                        .get("image_url")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let has_file = o
                        .get("file_id")
                        .and_then(JsonValue::as_str)
                        .is_some_and(|s| !s.is_empty());
                    let valid_detail = match o.get("detail") {
                        None => true,
                        Some(v) => matches!(v.as_str(), Some("auto" | "low" | "high" | "original")),
                    };
                    (has_url || has_file) && valid_detail
                }
                _ => false,
            }
        }),
        _ => false,
    }
}

fn orphaned_tool_output_user_message(output: Option<&JsonValue>, call_id: &str) -> JsonValue {
    let label = if call_id.is_empty() {
        "unknown call"
    } else {
        call_id
    };
    let marker = format!("[tool output for {label}]");
    let content = match output {
        Some(JsonValue::String(s)) => {
            let mut part = JsonObject::new();
            part.set("type", JsonValue::from("input_text"));
            part.set(
                "text",
                JsonValue::from(format!("{marker}\n{}", s.to_string_lossy())),
            );
            vec![JsonValue::Object(part)]
        }
        Some(JsonValue::Array(parts)) => {
            let mut out = Vec::with_capacity(parts.len() + 1);
            let mut hdr = JsonObject::new();
            hdr.set("type", JsonValue::from("input_text"));
            hdr.set("text", JsonValue::from(marker));
            out.push(JsonValue::Object(hdr));
            for part in parts {
                let Some(o) = part.as_object() else {
                    continue;
                };
                match o.get("type").and_then(JsonValue::as_str) {
                    Some("input_image") => out.push(part.clone()),
                    Some("encrypted_content") => {
                        let mut p = JsonObject::new();
                        p.set("type", JsonValue::from("input_text"));
                        p.set("text", JsonValue::from("[encrypted content omitted]"));
                        out.push(JsonValue::Object(p));
                    }
                    Some("refusal") => {
                        if let Some(r) = o.get("refusal").and_then(JsonValue::as_str) {
                            let mut p = JsonObject::new();
                            p.set("type", JsonValue::from("input_text"));
                            p.set("text", JsonValue::from(format!("[refusal] {r}")));
                            out.push(JsonValue::Object(p));
                        }
                    }
                    _ => {
                        if let Some(t) = o.get("text").and_then(JsonValue::as_str) {
                            let mut p = JsonObject::new();
                            p.set("type", JsonValue::from("input_text"));
                            p.set("text", JsonValue::from(t));
                            out.push(JsonValue::Object(p));
                        }
                    }
                }
            }
            out
        }
        _ => {
            let mut part = JsonObject::new();
            part.set("type", JsonValue::from("input_text"));
            part.set("text", JsonValue::from(marker));
            vec![JsonValue::Object(part)]
        }
    };
    let mut msg = JsonObject::new();
    msg.set("type", JsonValue::from("message"));
    msg.set("role", JsonValue::from("user"));
    msg.set("content", JsonValue::Array(content));
    JsonValue::Object(msg)
}

/// Repairs orphaned tool outputs (downgrading to labeled user messages) and synthesizes missing
/// tool outputs for unpaired calls when `synthesize_missing_call_outputs` is enabled.
pub fn repair_orphaned_input_items(
    doc: &mut JsonDoc,
    drop_reasoning: bool,
    synthesize_missing_call_outputs: bool,
    repair_orphan_outputs: bool,
) -> bool {
    let Some(input) = doc.get("input").and_then(JsonValue::as_array) else {
        return false;
    };

    let mut fn_call_ids: HashSet<String> = HashSet::new();
    let mut custom_call_ids: HashSet<String> = HashSet::new();
    let mut fn_out_ids: HashSet<String> = HashSet::new();
    let mut custom_out_ids: HashSet<String> = HashSet::new();

    for item in input {
        let Some(o) = item.as_object() else { continue };
        let Some(call_id) = o.get("call_id").and_then(JsonValue::as_str) else {
            continue;
        };
        match o.get("type").and_then(JsonValue::as_str) {
            Some("function_call" | "local_shell_call" | "shell_call") => {
                fn_call_ids.insert(call_id.to_owned());
            }
            Some("custom_tool_call") => {
                custom_call_ids.insert(call_id.to_owned());
            }
            Some("function_call_output" | "local_shell_call_output" | "shell_call_output") => {
                fn_out_ids.insert(call_id.to_owned());
            }
            Some("custom_tool_call_output") => {
                custom_out_ids.insert(call_id.to_owned());
            }
            _ => {}
        }
    }

    let mut changed = false;
    let mut repaired: Vec<JsonValue> = Vec::with_capacity(input.len());
    let mut pending_synthetic: Vec<JsonValue> = Vec::new();
    let mut synthetic_keys: HashSet<String> = HashSet::new();

    for item in input {
        let Some(o) = item.as_object() else {
            repaired.append(&mut pending_synthetic);
            repaired.push(item.clone());
            continue;
        };
        let ty = o.get("type").and_then(JsonValue::as_str);
        if drop_reasoning && ty == Some("reasoning") {
            changed = true;
            continue;
        }
        if matches!(
            ty,
            Some(
                "function_call_output"
                    | "custom_tool_call_output"
                    | "shell_call_output"
                    | "local_shell_call_output"
            )
        ) {
            repaired.append(&mut pending_synthetic);
            let call_id = o.get("call_id").and_then(JsonValue::as_str).unwrap_or("");
            let is_custom = ty == Some("custom_tool_call_output");
            let paired = if is_custom {
                custom_call_ids.contains(call_id)
            } else {
                fn_call_ids.contains(call_id)
            };
            let known_null =
                !call_id.is_empty() && matches!(o.get("output"), None | Some(JsonValue::Null));
            if repair_orphan_outputs
                && !paired
                && (known_null || is_repairable_tool_output(o.get("output")))
            {
                changed = true;
                repaired.push(orphaned_tool_output_user_message(o.get("output"), call_id));
                continue;
            }
        }
        let is_fn_call = matches!(
            ty,
            Some("function_call" | "local_shell_call" | "shell_call")
        );
        let is_custom_call = ty == Some("custom_tool_call");
        if is_fn_call || is_custom_call {
            repaired.push(item.clone());
            if synthesize_missing_call_outputs {
                let call_id = o.get("call_id").and_then(JsonValue::as_str).unwrap_or("");
                let has_out = if is_fn_call {
                    fn_out_ids.contains(call_id)
                } else {
                    custom_out_ids.contains(call_id)
                };
                if !has_out && !call_id.is_empty() {
                    changed = true;
                    let synth_key = if is_fn_call {
                        format!("function:{call_id}")
                    } else {
                        format!("custom:{call_id}")
                    };
                    synthetic_keys.insert(synth_key);
                    let name = o
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(call_id);
                    let mut synth = JsonObject::new();
                    synth.set(
                        "type",
                        JsonValue::from(if is_fn_call {
                            "function_call_output"
                        } else {
                            "custom_tool_call_output"
                        }),
                    );
                    synth.set("call_id", JsonValue::from(call_id));
                    synth.set(
                        "output",
                        JsonValue::from(format!(
                            "[ocx] no tool result was recorded for \"{name}\"; execution status unknown — do not treat this as success, failure, or user-provided input."
                        )),
                    );
                    pending_synthetic.push(JsonValue::Object(synth));
                }
            }
            continue;
        }
        repaired.append(&mut pending_synthetic);
        repaired.push(item.clone());
    }
    repaired.append(&mut pending_synthetic);

    if changed {
        let reordered = reorder_batch_outputs(&repaired, &synthetic_keys);
        let _ = doc.set("input", JsonValue::Array(reordered));
    }
    changed
}

fn batch_call_key(item: &JsonValue) -> Option<String> {
    let o = item.as_object()?;
    let call_id = o.get("call_id").and_then(JsonValue::as_str)?;
    match o.get("type").and_then(JsonValue::as_str) {
        Some("function_call" | "local_shell_call" | "shell_call") => {
            Some(format!("function:{call_id}"))
        }
        Some("custom_tool_call") => Some(format!("custom:{call_id}")),
        _ => None,
    }
}

fn batch_output_key(item: &JsonValue) -> Option<String> {
    let o = item.as_object()?;
    let call_id = o.get("call_id").and_then(JsonValue::as_str)?;
    match o.get("type").and_then(JsonValue::as_str) {
        Some("function_call_output" | "shell_call_output" | "local_shell_call_output") => {
            Some(format!("function:{call_id}"))
        }
        Some("custom_tool_call_output") => Some(format!("custom:{call_id}")),
        _ => None,
    }
}

/// Reorders outputs of any call batch that received a synthetic output so every call in the batch
/// is followed by its outputs in call order (matching TS `reorderBatchOutputs`).
fn reorder_batch_outputs(items: &[JsonValue], synthetic_keys: &HashSet<String>) -> Vec<JsonValue> {
    if synthetic_keys.is_empty() {
        return items.to_vec();
    }
    let mut output_buckets: HashMap<String, (Vec<usize>, usize)> = HashMap::new();
    for (idx, item) in items.iter().enumerate() {
        if let Some(key) = batch_output_key(item) {
            output_buckets.entry(key).or_default().0.push(idx);
        }
    }
    let mut claimed: HashSet<usize> = HashSet::new();
    let mut ordered: Vec<JsonValue> = Vec::with_capacity(items.len());
    let mut idx = 0;
    while idx < items.len() {
        if claimed.contains(&idx) {
            idx += 1;
            continue;
        }
        if batch_call_key(&items[idx]).is_none() {
            ordered.push(items[idx].clone());
            idx += 1;
            continue;
        }
        let mut batch: Vec<JsonValue> = Vec::new();
        let mut batch_keys: Vec<String> = Vec::new();
        let mut cursor = idx;
        while cursor < items.len() {
            let Some(k) = batch_call_key(&items[cursor]) else {
                break;
            };
            batch.push(items[cursor].clone());
            batch_keys.push(k);
            cursor += 1;
        }
        if !batch_keys.iter().any(|k| synthetic_keys.contains(k)) {
            ordered.extend(batch);
            idx = cursor;
            continue;
        }
        let mut batch_outputs: Vec<JsonValue> = Vec::new();
        for key in &batch_keys {
            let Some((indexes, offset)) = output_buckets.get_mut(key) else {
                continue;
            };
            while *offset < indexes.len() && indexes[*offset] < cursor {
                *offset += 1;
            }
            while *offset < indexes.len() {
                let out_idx = indexes[*offset];
                *offset += 1;
                if claimed.insert(out_idx) {
                    batch_outputs.push(items[out_idx].clone());
                    break;
                }
            }
        }
        ordered.extend(batch);
        ordered.extend(batch_outputs);
        idx = cursor;
    }
    ordered
}

/// Degrades `input_image` `detail: "original"` to `"high"` strictly on `https://api.z.ai/api/v1/responses`.
pub fn normalize_zai_responses_input(doc: &mut JsonDoc, url: &str) -> bool {
    if url != ZAI_RESPONSES_URL {
        return false;
    }
    let Some(input) = doc.get_mut("input").and_then(JsonValue::as_array_mut) else {
        return false;
    };
    let mut changed = false;
    for item in input.iter_mut() {
        let Some(obj) = item.as_object_mut() else {
            continue;
        };
        for field in ["content", "output"] {
            if let Some(parts) = obj.get_mut(field).and_then(JsonValue::as_array_mut) {
                for part in parts.iter_mut() {
                    if let Some(p_obj) = part.as_object_mut()
                        && p_obj.get("type").and_then(JsonValue::as_str) == Some("input_image")
                        && p_obj.get("detail").and_then(JsonValue::as_str) == Some("original")
                    {
                        p_obj.set("detail", JsonValue::from("high"));
                        changed = true;
                    }
                }
            }
        }
    }
    changed
}
