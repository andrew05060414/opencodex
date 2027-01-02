//! Codex / Responses Compaction v1 & v2 framing and `ocx1:` envelope codec.
//!
//! Authority: `src/responses/compaction.ts`, `src/adapters/openai-responses/passthrough.ts`.

use serde_json::{Map, Value, json};

use super::codex::{
    CODEX_RESPONSES_LITE_HEADER, CODEX_RESPONSES_LITE_METADATA_KEY, CODEX_ROUTING_HINT_HEADER,
    CODEX_TURN_METADATA_HEADER, CODEX_TURN_STATE_HEADER, CodexPolicyError,
};
use super::origin_guard::OrderedHeaders;

const MAX_ROUTING_MODEL_BYTES: usize = 256;
const MAX_ROUTING_TIER_BYTES: usize = 64;

pub(crate) fn escape_non_ascii_json(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        let code = ch as u32;
        if code >= 0x7f {
            let mut buf = [0u16; 2];
            for unit in ch.encode_utf16(&mut buf) {
                out.push_str(&format!("\\u{unit:04x}"));
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn is_routing_hint_component(value: &str, max_bytes: usize) -> bool {
    !value.is_empty()
        && value.len() <= max_bytes
        && value
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && b != b';' && b != b'=')
}

pub fn apply_codex_routing_hint(
    headers: &mut OrderedHeaders,
    model: &str,
    service_tier: Option<&str>,
) {
    headers.remove_case_insensitive(CODEX_ROUTING_HINT_HEADER);
    if !is_routing_hint_component(model, MAX_ROUTING_MODEL_BYTES) {
        return;
    }
    if let Some(tier) = service_tier {
        if !is_routing_hint_component(tier, MAX_ROUTING_TIER_BYTES) {
            return;
        }
        if tier != "default" {
            headers.set(
                CODEX_ROUTING_HINT_HEADER,
                format!("model={model};tier={tier}"),
            );
            return;
        }
    }
    headers.set(CODEX_ROUTING_HINT_HEADER, format!("model={model}"));
}

pub(crate) fn codex_responses_lite_selected(headers: &OrderedHeaders, body: &Value) -> bool {
    if let Some(lite) = headers.get_case_insensitive(CODEX_RESPONSES_LITE_HEADER) {
        if lite == "true" {
            return true;
        }
        if lite == "false" {
            return false;
        }
    }
    body.get("client_metadata")
        .and_then(Value::as_object)
        .is_some_and(|cm| {
            cm.values().all(Value::is_string)
                && cm
                    .get(CODEX_RESPONSES_LITE_METADATA_KEY)
                    .and_then(Value::as_str)
                    == Some("true")
        })
}

pub(crate) fn apply_codex_ws_lite_metadata(
    body: &mut Value,
    headers: &OrderedHeaders,
) -> Result<(), CodexPolicyError> {
    let Some(obj) = body.as_object_mut() else {
        return Ok(());
    };
    let mut meta = match obj.get("client_metadata") {
        None => Map::new(),
        Some(Value::Object(map)) if map.values().all(Value::is_string) => map.clone(),
        Some(_) => return Err(CodexPolicyError::InvalidWsClientMetadata),
    };
    let mut changed = false;
    if let Some(lite) = headers.get_case_insensitive(CODEX_RESPONSES_LITE_HEADER)
        && (lite == "true" || lite == "false")
    {
        meta.insert(
            CODEX_RESPONSES_LITE_METADATA_KEY.to_owned(),
            Value::String(lite.to_owned()),
        );
        changed = true;
    }
    for &name in &[CODEX_TURN_STATE_HEADER, CODEX_TURN_METADATA_HEADER] {
        if let Some(value) = headers.get_case_insensitive(name)
            && !meta.contains_key(name)
        {
            meta.insert(name.to_owned(), Value::String(value.to_owned()));
            changed = true;
        }
    }
    if changed {
        obj.insert("client_metadata".to_owned(), Value::Object(meta));
    }
    Ok(())
}

pub const OCX_COMPACTION_PREFIX: &str = "ocx1:";
pub const COMPACT_V1_RETAINED_CHAR_BUDGET: usize = 20_000 * 4;
pub const COMPACT_PROMPT: &str = "You are performing a CONTEXT CHECKPOINT COMPACTION. Create a handoff summary for another LLM that will resume the task.\n\nInclude:\n- Current progress and key decisions made\n- Important context, constraints, or user preferences\n- What remains to be done (clear next steps)\n- Any critical data, examples, or references needed to continue\n\nBe concise, structured, and focused on helping the next LLM seamlessly continue the work.";
pub const SUMMARY_PREFIX: &str = "Another language model started to solve this problem and produced a summary of its thinking process. You also have access to the state of the tools that were used by that language model. Use this to build on the work that has already been done and avoid duplicating work. Here is the summary produced by the other language model, use the information in this summary to assist with your own analysis:";
pub const OPAQUE_COMPACTION_NOTE: &str = "[earlier conversation was compacted; the summary is stored in a format this model cannot read]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionVersion {
    V1,
    V2,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionFramingMode {
    NativeV1Endpoint,
    NativeV2Trigger,
    RoutedV2Fallback,
}

fn strip_input_images_deep(value: &Value) -> Value {
    match value {
        Value::Array(arr) => Value::Array(arr.iter().map(strip_input_images_deep).collect()),
        Value::Object(map) => {
            if map.get("type").and_then(Value::as_str) == Some("input_image") {
                return json!({
                    "type": "input_text",
                    "text": "[image omitted for compaction]"
                });
            }
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), strip_input_images_deep(v));
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// Rewrites a v2 compaction turn for routed providers lacking native `compaction_trigger` support.
pub fn build_routed_compaction_v2_body(body: &Value, responses_lite: bool, prompt: &str) -> Value {
    let Some(obj) = body.as_object() else {
        return body.clone();
    };
    let mut out = Map::new();
    for (k, v) in obj {
        if matches!(
            k.as_str(),
            "tools" | "tool_choice" | "parallel_tool_calls" | "text" | "input"
        ) {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    if responses_lite {
        out.insert("parallel_tool_calls".to_owned(), Value::Bool(false));
    }
    let mut next_input: Vec<Value> = obj
        .get("input")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|item| {
            !matches!(
                item.get("type").and_then(Value::as_str),
                Some("compaction_trigger" | "additional_tools")
            )
        })
        .map(strip_input_images_deep)
        .collect();
    next_input.push(json!({
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": prompt }]
    }));
    out.insert("input".to_owned(), Value::Array(next_input));
    Value::Object(out)
}

pub fn is_compaction_item_type(item_type: &str) -> bool {
    matches!(
        item_type,
        "compaction" | "compaction_summary" | "context_compaction"
    )
}

pub fn encode_compaction_summary(summary: &str) -> String {
    format!(
        "{OCX_COMPACTION_PREFIX}{}",
        base64_encode(summary.as_bytes())
    )
}

pub fn decode_compaction_summary(encrypted_content: &str) -> Option<String> {
    let b64 = encrypted_content.strip_prefix(OCX_COMPACTION_PREFIX)?;
    let bytes = base64_decode(b64)?;
    String::from_utf8(bytes).ok()
}

pub fn build_compact_v1_output(user_messages: &[String], summary: &str) -> Vec<Value> {
    let mut selected: Vec<String> = Vec::new();
    let mut remaining = COMPACT_V1_RETAINED_CHAR_BUDGET;
    for msg in user_messages.iter().rev() {
        if remaining == 0 {
            break;
        }
        let unit_len = msg.encode_utf16().count();
        if unit_len <= remaining {
            selected.push(msg.clone());
            remaining -= unit_len;
        } else {
            let skip_units = unit_len - remaining;
            let mut seen = 0usize;
            let mut start_byte = msg.len();
            for (byte_idx, ch) in msg.char_indices() {
                if seen >= skip_units {
                    start_byte = byte_idx;
                    break;
                }
                seen += ch.len_utf16();
            }
            selected.push(msg[start_byte..].to_owned());
            break;
        }
    }
    selected.reverse();
    let summary_text = if summary.trim().is_empty() {
        "(no summary available)".to_owned()
    } else {
        format!("{SUMMARY_PREFIX}\n{summary}")
    };
    let mut items: Vec<Value> = selected
        .into_iter()
        .map(|text| json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": text }] }))
        .collect();
    items.push(json!({ "type": "message", "role": "user", "content": [{ "type": "input_text", "text": summary_text }] }));
    items
}

fn base64_encode(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if !clean.len().is_multiple_of(4) {
        return None;
    }
    let val = |b: u8| -> Option<u32> {
        match b {
            b'A'..=b'Z' => Some((b - b'A') as u32),
            b'a'..=b'z' => Some((b - b'a' + 26) as u32),
            b'0'..=b'9' => Some((b - b'0' + 52) as u32),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::with_capacity((clean.len() / 4) * 3);
    let num_chunks = clean.len() / 4;
    for (idx, chunk) in clean.chunks_exact(4).enumerate() {
        let is_last = idx + 1 == num_chunks;
        if chunk[0] == b'=' || chunk[1] == b'=' {
            return None;
        }
        if !is_last && (chunk[2] == b'=' || chunk[3] == b'=') {
            return None;
        }
        if chunk[2] == b'=' && chunk[3] != b'=' {
            return None;
        }
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let c = if chunk[2] == b'=' { 0 } else { val(chunk[2])? };
        let d = if chunk[3] == b'=' { 0 } else { val(chunk[3])? };
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        if chunk[2] != b'=' {
            out.push(((n >> 8) & 0xff) as u8);
        }
        if chunk[3] != b'=' {
            out.push((n & 0xff) as u8);
        }
    }
    Some(out)
}
