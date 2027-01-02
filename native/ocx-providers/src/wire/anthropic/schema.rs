//! Iterative, bounded Anthropic `input_schema` normalization and tool catalog serialization.
//! Mirrors `src/adapters/anthropic-input-schema.ts` and `toolsToAnthropicFormat`.

use std::collections::HashSet;

use ocx_wire::{JsonDoc, JsonObject, JsonValue, ParsedRequest, Tool};

use crate::definition::ProviderConfig;
use crate::quirks::schema::strip_responses_only_encrypted_marker;
use crate::wire::anthropic::messages::to_wire_tool_name;
use crate::wire::{WireError, namespaced_tool_name};

const ROOT_COMPOSITION_EXPANSION_LIMIT: usize = 4096;
const MAX_INLINED_SCHEMA_BYTES: usize = 1024 * 1024;
const COMPOSITION_KEYS: &[&str] = &["oneOf", "anyOf", "allOf"];

fn percent_decode_utf8(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// RFC 6901 local JSON pointer lookup with URI percent-decoding and canonical array indices.
fn resolve_local_pointer<'a>(root: &'a JsonValue, pointer: &str) -> Option<&'a JsonObject> {
    let raw = pointer.strip_prefix("#/")?;
    let decoded = percent_decode_utf8(raw)?;
    let mut node = root;
    for segment in decoded.split('/') {
        let token = segment.replace("~1", "/").replace("~0", "~");
        match node {
            JsonValue::Array(arr) => {
                if token.is_empty()
                    || (token.len() > 1 && token.starts_with('0'))
                    || !token.bytes().all(|b| b.is_ascii_digit())
                {
                    return None;
                }
                let idx = token.parse::<usize>().ok()?;
                node = arr.get(idx)?;
            }
            JsonValue::Object(obj) => {
                node = obj.get(&token)?;
            }
            _ => return None,
        }
    }
    node.as_object()
}

fn conjoin_schemas(existing: &JsonValue, next: &JsonValue) -> JsonValue {
    if existing == next {
        return existing.clone();
    }
    let mut members = vec![existing.clone()];
    members.push(next.clone());
    let mut obj = JsonObject::new();
    obj.set("allOf", JsonValue::Array(members));
    JsonValue::Object(obj)
}

fn merge_ref_siblings(resolved: &JsonObject, siblings: &JsonObject) -> JsonObject {
    let mut merged = resolved.clone();
    for (k, v) in siblings.iter() {
        let ks = k.to_string_lossy();
        if ks != "$ref" {
            merged.set(ks.as_ref(), v.clone());
        }
    }

    let res_props = resolved.get("properties").and_then(JsonValue::as_object);
    let sib_props = siblings.get("properties").and_then(JsonValue::as_object);
    if res_props.is_some() || sib_props.is_some() {
        let mut props = res_props.cloned().unwrap_or_default();
        if let Some(sp) = sib_props {
            for (k, v) in sp.iter() {
                let ks = k.to_string_lossy();
                let merged_val = match props.get(ks.as_ref()) {
                    Some(existing) => conjoin_schemas(existing, v),
                    None => v.clone(),
                };
                props.set(ks.as_ref(), merged_val);
            }
        }
        merged.set("properties", JsonValue::Object(props));
    }

    let mut req_seen: HashSet<String> = HashSet::new();
    let mut req_out: Vec<JsonValue> = Vec::new();
    for src in [resolved.get("required"), siblings.get("required")] {
        if let Some(arr) = src.and_then(JsonValue::as_array) {
            for item in arr {
                if let Some(s) = item.as_str()
                    && req_seen.insert(s.to_owned())
                {
                    req_out.push(JsonValue::from(s));
                }
            }
        }
    }
    if !req_out.is_empty() {
        merged.set("required", JsonValue::Array(req_out));
    } else {
        merged.remove("required");
    }

    let mut all_of: Vec<JsonValue> = Vec::new();
    for src in [resolved, siblings] {
        if let Some(arr) = src.get("allOf").and_then(JsonValue::as_array) {
            all_of.extend(arr.iter().cloned());
        }
    }
    for key in ["oneOf", "anyOf"] {
        if let (Some(a), Some(b)) = (
            resolved.get(key).and_then(JsonValue::as_array),
            siblings.get(key).and_then(JsonValue::as_array),
        ) {
            let mut left = JsonObject::new();
            left.set(key, JsonValue::Array(a.to_vec()));
            let mut right = JsonObject::new();
            right.set(key, JsonValue::Array(b.to_vec()));
            all_of.push(JsonValue::Object(left));
            all_of.push(JsonValue::Object(right));
            merged.remove(key);
        }
    }
    if !all_of.is_empty() {
        merged.set("allOf", JsonValue::Array(all_of));
    }
    merged
}

fn deref_local_object(
    node: &JsonObject,
    root_val: &JsonValue,
    chain: &HashSet<String>,
    steps: &mut usize,
    inlined_bytes: &mut usize,
) -> Result<(JsonObject, HashSet<String>), WireError> {
    let mut current = node.clone();
    let mut seen = chain.clone();
    while let Some(ref_str) = current
        .get("$ref")
        .and_then(JsonValue::as_str)
        .filter(|s| s.starts_with("#/"))
        .map(str::to_owned)
    {
        if !seen.insert(ref_str.clone()) {
            break;
        }
        *steps += 1;
        if *steps > ROOT_COMPOSITION_EXPANSION_LIMIT {
            return Err(WireError::budget_exceeded(
                "tool input schema reference expansion exceeded the supported limit",
            ));
        }
        let Some(target) = resolve_local_pointer(root_val, &ref_str) else {
            break;
        };
        let target_bytes = JsonDoc::from_value(JsonValue::Object(target.clone()))
            .to_json_string()
            .len();
        *inlined_bytes = inlined_bytes.saturating_add(target_bytes);
        if *inlined_bytes > MAX_INLINED_SCHEMA_BYTES {
            return Err(WireError::budget_exceeded(
                "tool input schema reference byte budget exceeded",
            ));
        }
        current = merge_ref_siblings(target, &current);
    }
    Ok((current, seen))
}

fn normalize_input_schema_with_budget(
    schema: &JsonObject,
    inlined_bytes: &mut usize,
) -> Result<JsonObject, WireError> {
    let stripped = strip_responses_only_encrypted_marker(&JsonValue::Object(schema.clone()));
    let root_obj = stripped.as_object().cloned().unwrap_or_default();
    let root_val = JsonValue::Object(root_obj.clone());

    let mut steps = 0usize;
    let empty_chain = HashSet::new();
    let (root, root_chain) = deref_local_object(
        &root_obj,
        &root_val,
        &empty_chain,
        &mut steps,
        inlined_bytes,
    )?;
    let has_composition = COMPOSITION_KEYS
        .iter()
        .any(|k| root.get(k).and_then(JsonValue::as_array).is_some());
    if !has_composition {
        let mut out = root;
        out.set("type", JsonValue::from("object"));
        if !matches!(out.get("properties"), Some(JsonValue::Object(_))) {
            out.set("properties", JsonValue::Object(JsonObject::new()));
        }
        return Ok(out);
    }

    let mut properties = root
        .get("properties")
        .and_then(JsonValue::as_object)
        .cloned()
        .unwrap_or_default();
    let mut required: Vec<String> = Vec::new();
    let mut required_set: HashSet<String> = HashSet::new();
    if let Some(req) = root.get("required").and_then(JsonValue::as_array) {
        for item in req {
            if let Some(s) = item.as_str()
                && required_set.insert(s.to_owned())
            {
                required.push(s.to_owned());
            }
        }
    }

    let mut stack: Vec<(JsonObject, HashSet<String>, bool)> =
        vec![(root.clone(), root_chain, true)];
    while let Some((node, chain, merge_req)) = stack.pop() {
        for &comp_key in COMPOSITION_KEYS {
            let Some(variants) = node.get(comp_key).and_then(JsonValue::as_array) else {
                continue;
            };
            let branch_merge_req = merge_req && comp_key == "allOf";
            for variant in variants {
                let Some(v_obj) = variant.as_object() else {
                    continue;
                };
                if let Some(ref_str) = v_obj.get("$ref").and_then(JsonValue::as_str)
                    && chain.contains(ref_str)
                {
                    continue;
                }
                steps += 1;
                if steps > ROOT_COMPOSITION_EXPANSION_LIMIT {
                    return Err(WireError::budget_exceeded(
                        "tool input schema reference expansion exceeded the supported limit",
                    ));
                }
                let (resolved, next_chain) =
                    deref_local_object(v_obj, &root_val, &chain, &mut steps, inlined_bytes)?;
                if let Some(props) = resolved.get("properties").and_then(JsonValue::as_object) {
                    for (k, v) in props.iter() {
                        let ks = k.to_string_lossy();
                        let next_val = match properties.get(ks.as_ref()) {
                            Some(existing) if branch_merge_req => conjoin_schemas(existing, v),
                            _ => v.clone(),
                        };
                        properties.set(ks.as_ref(), next_val);
                    }
                }
                if branch_merge_req
                    && let Some(req) = resolved.get("required").and_then(JsonValue::as_array)
                {
                    for item in req {
                        if let Some(s) = item.as_str()
                            && required_set.insert(s.to_owned())
                        {
                            required.push(s.to_owned());
                        }
                    }
                }
                if COMPOSITION_KEYS
                    .iter()
                    .any(|k| resolved.get(k).and_then(JsonValue::as_array).is_some())
                {
                    stack.push((resolved, next_chain, branch_merge_req));
                }
            }
        }
    }

    let mut out = JsonObject::new();
    for (k, v) in root.iter() {
        let ks = k.to_string_lossy();
        if matches!(
            ks.as_ref(),
            "oneOf" | "anyOf" | "allOf" | "type" | "properties" | "required"
        ) {
            continue;
        }
        out.set(ks.as_ref(), v.clone());
    }
    out.set("type", JsonValue::from("object"));
    out.set("properties", JsonValue::Object(properties));
    if !required.is_empty() {
        out.set(
            "required",
            JsonValue::Array(required.into_iter().map(JsonValue::from).collect()),
        );
    }
    Ok(out)
}

/// Iterative, bounded Anthropic `input_schema` normalizer: strips `encrypted`, dereferences local
/// `#/` `$ref`s, flattens root `oneOf`/`anyOf`/`allOf` into `{ type: "object", properties, ... }`.
pub fn normalize_anthropic_input_schema(schema: &JsonObject) -> Result<JsonObject, WireError> {
    let mut inlined_bytes = 0usize;
    normalize_input_schema_with_budget(schema, &mut inlined_bytes)
}

fn is_anthropic_callable_tool(tool: &Tool) -> bool {
    !tool.web_search && !tool.image_generation && !tool.video_generation && !tool.advisor
}

/// Converts declared IR tools into Anthropic `tools` array with a shared 1 MiB catalog schema budget.
pub fn tools_to_anthropic_format(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
) -> Result<Option<Vec<JsonValue>>, WireError> {
    let mut out = Vec::new();
    let mut catalog_inlined_bytes = 0usize;
    for tool in &parsed.context.tools {
        if !is_anthropic_callable_tool(tool) {
            continue;
        }
        let flat = namespaced_tool_name(tool.namespace.as_deref(), &tool.name);
        let wire_name = to_wire_tool_name(provider, &flat);
        let schema =
            normalize_input_schema_with_budget(&tool.parameters, &mut catalog_inlined_bytes)?;
        let mut obj = JsonObject::new();
        obj.set("name", JsonValue::from(wire_name));
        obj.set("description", JsonValue::from(tool.description.as_str()));
        obj.set("input_schema", JsonValue::Object(schema));
        if tool.strict == Some(true) {
            obj.set("strict", JsonValue::Bool(true));
        }
        if let Some(ref callers) = tool.allowed_callers {
            obj.set(
                "allowed_callers",
                JsonValue::Array(
                    callers
                        .iter()
                        .map(|s| JsonValue::from(s.as_str()))
                        .collect(),
                ),
            );
        }
        out.push(JsonValue::Object(obj));
    }
    Ok((!out.is_empty()).then_some(out))
}
