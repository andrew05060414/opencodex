//! OpenAI-Responses tool-result adjacency normalization and repeated-output merging.
//! Mirrors `normalizeResponsesToolResultAdjacency` and `mergeRepeatedResponsesToolOutputs`
//! (`src/adapters/openai-responses/tool-output-recovery.ts`).

use std::collections::{HashMap, HashSet};

use ocx_wire::{JsonDoc, JsonObject, JsonValue};

/// Merges repeated outputs for the same tool call and makes unambiguous tool batches contiguous.
pub fn normalize_responses_tool_result_adjacency(doc: &mut JsonDoc) -> bool {
    let mut changed = merge_repeated_responses_tool_outputs(doc);
    changed |= normalize_adjacent_tool_batches(doc);
    changed
}

pub fn merge_repeated_responses_tool_outputs(doc: &mut JsonDoc) -> bool {
    let Some(input) = doc.get("input").and_then(JsonValue::as_array) else {
        return false;
    };
    let mut calls: HashMap<String, Vec<usize>> = HashMap::new();
    let mut outputs: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, item) in input.iter().enumerate() {
        let Some(o) = item.as_object() else { continue };
        let Some(call_id) = o
            .get("call_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        match o.get("type").and_then(JsonValue::as_str) {
            Some("function_call" | "local_shell_call") => {
                calls
                    .entry(format!("function:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            Some("custom_tool_call") => {
                calls
                    .entry(format!("custom:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            Some("function_call_output") => {
                outputs
                    .entry(format!("function:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            Some("custom_tool_call_output") => {
                outputs
                    .entry(format!("custom:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            _ => {}
        }
    }

    let mut merged: HashMap<usize, JsonValue> = HashMap::new();
    let mut dropped: HashSet<usize> = HashSet::new();
    for (key, out_indices) in &outputs {
        if out_indices.len() < 2 {
            continue;
        }
        let Some(call_indices) = calls.get(key) else {
            continue;
        };
        if call_indices.len() != 1 || out_indices[0] < call_indices[0] {
            continue;
        }
        let mut all_strings = true;
        let mut readable = true;
        for &oi in out_indices {
            match input[oi].as_object().and_then(|o| o.get("output")) {
                Some(JsonValue::String(_)) => {}
                Some(JsonValue::Array(_)) => all_strings = false,
                _ => {
                    readable = false;
                    break;
                }
            }
        }
        if !readable {
            continue;
        }
        let joined = if all_strings {
            let parts: Vec<String> = out_indices
                .iter()
                .filter_map(|&oi| {
                    input[oi]
                        .as_object()
                        .and_then(|o| o.get("output"))
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
                .collect();
            JsonValue::from(parts.join("\n\n"))
        } else {
            let mut arr = Vec::new();
            for &oi in out_indices {
                match input[oi].as_object().and_then(|o| o.get("output")) {
                    Some(JsonValue::Array(items)) => arr.extend(items.iter().cloned()),
                    Some(JsonValue::String(s)) => {
                        let text = s.to_string_lossy();
                        if !text.is_empty() {
                            let mut p = JsonObject::new();
                            p.set("type", JsonValue::from("input_text"));
                            p.set("text", JsonValue::from(text.as_ref()));
                            arr.push(JsonValue::Object(p));
                        }
                    }
                    _ => {}
                }
            }
            JsonValue::Array(arr)
        };
        let first = out_indices[0];
        if let Some(mut obj) = input[first].as_object().cloned() {
            obj.set("output", joined);
            merged.insert(first, JsonValue::Object(obj));
            for &idx in &out_indices[1..] {
                dropped.insert(idx);
            }
        }
    }
    if merged.is_empty() {
        return false;
    }
    let mut next = Vec::with_capacity(input.len() - dropped.len());
    for (idx, item) in input.iter().enumerate() {
        if dropped.contains(&idx) {
            continue;
        }
        if let Some(m) = merged.remove(&idx) {
            next.push(m);
        } else {
            next.push(item.clone());
        }
    }
    let _ = doc.set("input", JsonValue::Array(next));
    true
}

fn normalize_adjacent_tool_batches(doc: &mut JsonDoc) -> bool {
    let Some(input) = doc.get("input").and_then(JsonValue::as_array) else {
        return false;
    };
    let mut calls: HashMap<String, Vec<usize>> = HashMap::new();
    let mut outputs: HashMap<String, Vec<usize>> = HashMap::new();
    let mut shell_call_ids: HashSet<String> = HashSet::new();
    let mut fn_call_ids: HashSet<String> = HashSet::new();
    for item in input {
        let Some(o) = item.as_object() else { continue };
        let Some(call_id) = o
            .get("call_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        match o.get("type").and_then(JsonValue::as_str) {
            Some("shell_call") => {
                shell_call_ids.insert(call_id.to_owned());
            }
            Some("function_call" | "local_shell_call") => {
                fn_call_ids.insert(call_id.to_owned());
            }
            _ => {}
        }
    }
    for (idx, item) in input.iter().enumerate() {
        let Some(o) = item.as_object() else { continue };
        let Some(call_id) = o
            .get("call_id")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        match o.get("type").and_then(JsonValue::as_str) {
            Some("function_call" | "local_shell_call") => {
                calls
                    .entry(format!("function:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            Some("custom_tool_call") => {
                calls
                    .entry(format!("custom:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            Some("function_call_output" | "local_shell_call_output") => {
                // Skip outputs belonging solely to a hosted `shell_call` so they do not abort
                // adjacency normalization for regular function/custom tool batches.
                if shell_call_ids.contains(call_id) && !fn_call_ids.contains(call_id) {
                    continue;
                }
                outputs
                    .entry(format!("function:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            Some("custom_tool_call_output") => {
                outputs
                    .entry(format!("custom:{call_id}"))
                    .or_default()
                    .push(idx);
            }
            _ => {}
        }
    }

    let mut pairs: Vec<(usize, usize)> = Vec::new();
    for (key, c_idx) in &calls {
        let Some(o_idx) = outputs.get(key) else {
            return false;
        };
        if c_idx.len() != 1 || o_idx.len() != 1 || o_idx[0] <= c_idx[0] {
            return false;
        }
        pairs.push((c_idx[0], o_idx[0]));
    }
    for (key, o_idx) in &outputs {
        let Some(c_idx) = calls.get(key) else {
            return false;
        };
        if c_idx.len() != 1 || o_idx.len() != 1 {
            return false;
        }
    }
    pairs.sort_by_key(|&(c, _)| c);

    let mut moved: HashSet<usize> = HashSet::new();
    let mut batch_at: HashMap<usize, Vec<JsonValue>> = HashMap::new();
    let mut cursor = 0;
    while cursor < pairs.len() {
        let mut group = vec![pairs[cursor]];
        let mut first_out = pairs[cursor].1;
        let mut next = cursor + 1;
        while next < pairs.len() && pairs[next].0 < first_out {
            group.push(pairs[next]);
            first_out = first_out.min(pairs[next].1);
            next += 1;
        }
        for i in 1..group.len() {
            if group[i].1 < group[i - 1].1 {
                return false;
            }
        }
        let anchor = group[0].0;
        let expected_indices: Vec<usize> = group
            .iter()
            .map(|&(c, _)| c)
            .chain(group.iter().map(|&(_, o)| o))
            .collect();
        let already_contiguous = expected_indices
            .iter()
            .enumerate()
            .all(|(off, &orig)| orig == anchor + off);
        if !already_contiguous {
            let batch: Vec<JsonValue> = expected_indices
                .iter()
                .map(|&idx| input[idx].clone())
                .collect();
            batch_at.insert(anchor, batch);
            for idx in expected_indices {
                moved.insert(idx);
            }
        }
        cursor = next;
    }
    if batch_at.is_empty() {
        return false;
    }
    let mut normalized = Vec::with_capacity(input.len());
    for (idx, item) in input.iter().enumerate() {
        if let Some(batch) = batch_at.remove(&idx) {
            normalized.extend(batch);
        }
        if !moved.contains(&idx) {
            normalized.push(item.clone());
        }
    }
    let _ = doc.set("input", JsonValue::Array(normalized));
    true
}
