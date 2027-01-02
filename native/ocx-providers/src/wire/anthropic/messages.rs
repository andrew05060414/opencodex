//! Anthropic Messages message conversion: thinking signature & `redacted_thinking` replay,
//! tool_use/tool_result pairing, `cx_` tool name escaping, and assistant-prefill `(continue)` guard.
//! Mirrors `messagesToAnthropicFormat` (`src/adapters/anthropic-wire.ts`).

use std::collections::{HashMap, HashSet};

use ocx_wire::{
    AssistantPart, ContentPart, JsonDoc, JsonObject, JsonValue, Message, MessageContent,
    ParsedRequest,
};

use crate::definition::ProviderConfig;
use crate::wire::identity::identify_routed_model;
use crate::wire::namespaced_tool_name;
use crate::wire::nudge::build_non_openai_tool_catalog_nudge;

pub const COMPAT_TOOL_PREFIX: &str = "cx_";

pub fn to_wire_tool_name(provider: &ProviderConfig, name: &str) -> String {
    if provider.escape_builtin_tool_names == Some(true) {
        if name.starts_with(COMPAT_TOOL_PREFIX) {
            name.to_owned()
        } else {
            format!("{COMPAT_TOOL_PREFIX}{name}")
        }
    } else {
        name.to_owned()
    }
}

pub fn from_wire_tool_name(provider: &ProviderConfig, name: &str) -> String {
    if provider.escape_builtin_tool_names == Some(true) {
        name.strip_prefix(COMPAT_TOOL_PREFIX)
            .unwrap_or(name)
            .to_owned()
    } else {
        name.to_owned()
    }
}

const THINKING_SIG_DENY_PREFIXES: &[&str] = &[
    "fc",
    "call",
    "msg",
    "rs",
    "resp",
    "reasoning",
    "item",
    "ws",
    "tool",
    "func",
    "function",
];

fn has_denied_item_id_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    THINKING_SIG_DENY_PREFIXES.iter().any(|&p| {
        bytes.len() > p.len()
            && bytes[..p.len()].eq_ignore_ascii_case(p.as_bytes())
            && matches!(bytes[p.len()], b'-' | b'_')
    })
}

/// Validates Anthropic thinking signatures before replaying them on the wire.
/// Rejects empty strings, proxy-minted `ocxr1:` envelopes, OpenAI/tool item-ID prefixes,
/// and non-base64/whitespace junk (matching `isLikelyRealAnthropicThinkingSignature`).
pub fn is_likely_real_anthropic_thinking_signature(sig: Option<&str>) -> bool {
    let Some(s) = sig.map(str::trim) else {
        return false;
    };
    if s.len() < 16 || s.starts_with("ocxr1:") || has_denied_item_id_prefix(s) {
        return false;
    }
    s.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_'))
}

fn is_valid_anthropic_tool_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct ToolIdAllocator {
    reserved: HashSet<String>,
    assigned: HashMap<String, String>,
    seq: u64,
}

impl ToolIdAllocator {
    fn new() -> Self {
        Self {
            reserved: HashSet::new(),
            assigned: HashMap::new(),
            seq: 0,
        }
    }

    fn reserve(&mut self, raw: &str) {
        if is_valid_anthropic_tool_id(raw) {
            self.reserved.insert(raw.to_owned());
        }
    }

    fn allocate(&mut self, raw: &str) -> Option<String> {
        if raw.trim().is_empty() {
            return None;
        }
        if let Some(existing) = self.assigned.get(raw) {
            return Some(existing.clone());
        }
        if is_valid_anthropic_tool_id(raw) {
            self.reserved.insert(raw.to_owned());
            self.assigned.insert(raw.to_owned(), raw.to_owned());
            return Some(raw.to_owned());
        }
        let sanitized: String = raw
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(48)
            .collect();
        loop {
            self.seq += 1;
            let candidate = format!("toolu_{sanitized}_{}", self.seq);
            let capped: String = candidate.chars().take(64).collect();
            if self.reserved.insert(capped.clone()) {
                self.assigned.insert(raw.to_owned(), capped.clone());
                return Some(capped);
            }
        }
    }

    fn lookup(&self, raw: &str) -> Option<&str> {
        self.assigned.get(raw).map(String::as_str)
    }
}

fn parse_data_url(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let media_type = meta.strip_suffix(";base64")?;
    if media_type.is_empty() || data.is_empty() {
        return None;
    }
    Some((media_type, data))
}

fn content_part_to_anthropic(part: &ContentPart) -> JsonValue {
    match part {
        ContentPart::Text { text } => {
            let mut o = JsonObject::new();
            o.set("type", JsonValue::from("text"));
            o.set("text", JsonValue::from(text.as_str()));
            JsonValue::Object(o)
        }
        ContentPart::Image { image_url, .. } => {
            let mut src = JsonObject::new();
            if let Some((media_type, data)) = parse_data_url(image_url) {
                src.set("type", JsonValue::from("base64"));
                src.set("media_type", JsonValue::from(media_type));
                src.set("data", JsonValue::from(data));
            } else {
                src.set("type", JsonValue::from("url"));
                src.set("url", JsonValue::from(image_url.as_str()));
            }
            let mut o = JsonObject::new();
            o.set("type", JsonValue::from("image"));
            o.set("source", JsonValue::Object(src));
            JsonValue::Object(o)
        }
        ContentPart::Video { .. } => {
            let mut o = JsonObject::new();
            o.set("type", JsonValue::from("text"));
            o.set("text", JsonValue::from("[video]"));
            JsonValue::Object(o)
        }
        ContentPart::Document {
            media_type,
            data,
            filename,
            ..
        } => {
            let mut src = JsonObject::new();
            src.set("type", JsonValue::from("base64"));
            src.set("media_type", JsonValue::from(media_type.as_str()));
            src.set("data", JsonValue::from(data.as_str()));
            let mut o = JsonObject::new();
            o.set("type", JsonValue::from("document"));
            o.set("source", JsonValue::Object(src));
            if let Some(name) = filename {
                o.set("title", JsonValue::from(name.as_str()));
            }
            JsonValue::Object(o)
        }
        ContentPart::Audio { text, .. } => {
            let mut o = JsonObject::new();
            o.set("type", JsonValue::from("text"));
            o.set(
                "text",
                JsonValue::from(format!(
                    "{text} (not delivered: this model cannot receive audio)"
                )),
            );
            JsonValue::Object(o)
        }
    }
}

fn non_empty_anthropic_parts(parts: &[ContentPart], empty_fallback: &str) -> JsonValue {
    let converted: Vec<JsonValue> = parts
        .iter()
        .map(content_part_to_anthropic)
        .filter(|v| {
            !(v.as_object()
                .and_then(|o| o.get("type"))
                .and_then(JsonValue::as_str)
                == Some("text")
                && v.as_object()
                    .and_then(|o| o.get("text"))
                    .and_then(JsonValue::as_str)
                    .is_some_and(str::is_empty))
        })
        .collect();
    if converted.is_empty() {
        JsonValue::from(empty_fallback)
    } else {
        JsonValue::Array(converted)
    }
}

fn conversational_content(content: &MessageContent) -> JsonValue {
    match content {
        MessageContent::Text(s) => {
            if s.is_empty() {
                JsonValue::from("(empty)")
            } else {
                JsonValue::from(s.as_str())
            }
        }
        MessageContent::Parts(parts) => non_empty_anthropic_parts(parts, "(empty)"),
    }
}

fn tool_result_block(wire_id: &str, content: &MessageContent, is_error: bool) -> JsonValue {
    let wire_content = match content {
        MessageContent::Text(s) => {
            if s.is_empty() {
                JsonValue::from("(empty tool output)")
            } else {
                JsonValue::from(s.as_str())
            }
        }
        MessageContent::Parts(parts) => non_empty_anthropic_parts(parts, "(empty tool output)"),
    };
    let mut obj = JsonObject::new();
    obj.set("type", JsonValue::from("tool_result"));
    obj.set("tool_use_id", JsonValue::from(wire_id));
    obj.set("content", wire_content);
    if is_error {
        obj.set("is_error", JsonValue::Bool(true));
    }
    JsonValue::Object(obj)
}

fn orphan_tool_result_content(
    tool_name: &str,
    call_id: &str,
    content: &MessageContent,
) -> JsonValue {
    let label = if tool_name.is_empty() {
        call_id.to_owned()
    } else {
        format!("{tool_name} ({call_id})")
    };
    match content {
        MessageContent::Text(s) => JsonValue::from(format!(
            "[tool_result without adjacent tool_use: {label}]\n{s}"
        )),
        MessageContent::Parts(parts) => {
            let mut out = Vec::with_capacity(parts.len() + 1);
            let mut hdr = JsonObject::new();
            hdr.set("type", JsonValue::from("text"));
            hdr.set(
                "text",
                JsonValue::from(format!("[tool_result without adjacent tool_use: {label}]")),
            );
            out.push(JsonValue::Object(hdr));
            for p in parts {
                let v = content_part_to_anthropic(p);
                let empty_text = v
                    .as_object()
                    .and_then(|o| o.get("type"))
                    .and_then(JsonValue::as_str)
                    == Some("text")
                    && v.as_object()
                        .and_then(|o| o.get("text"))
                        .and_then(JsonValue::as_str)
                        .is_some_and(str::is_empty);
                if !empty_text {
                    out.push(v);
                }
            }
            JsonValue::Array(out)
        }
    }
}

pub struct ConvertedAnthropicMessages {
    pub system: Vec<String>,
    pub messages: Vec<JsonValue>,
}

/// Converts IR `ParsedRequest` into Anthropic `system` blocks and `messages` array.
pub fn messages_to_anthropic_format(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
) -> ConvertedAnthropicMessages {
    let mut allocator = ToolIdAllocator::new();
    for msg in &parsed.context.messages {
        match msg {
            Message::Assistant { content, .. } => {
                for part in content {
                    if let AssistantPart::ToolCall(tc) = part {
                        allocator.reserve(&tc.id);
                    }
                }
            }
            Message::ToolResult { tool_call_id, .. } => allocator.reserve(tool_call_id),
            _ => {}
        }
    }

    let mut system_parts = parsed.context.system_prompt.clone();
    if let Some(nudge) = build_non_openai_tool_catalog_nudge(
        &parsed.context.tools,
        parsed.options.tool_choice.as_ref(),
        |t| {
            to_wire_tool_name(
                provider,
                &namespaced_tool_name(t.namespace.as_deref(), &t.name),
            )
        },
        |name| to_wire_tool_name(provider, name),
    ) {
        system_parts.push(nudge);
    }

    let system: Vec<String> = if system_parts.is_empty() {
        Vec::new()
    } else if let Some(ref raw_prefix) = parsed.facts().ingress.anthropic_system_cache_prefix
        && let Some(first_raw) = system_parts.first()
        && {
            let prefix = identify_routed_model(raw_prefix, &parsed.model_id);
            let head = identify_routed_model(first_raw, &parsed.model_id);
            head.starts_with(&format!("{prefix}\n\n"))
        }
    {
        let prefix = identify_routed_model(raw_prefix, &parsed.model_id);
        let head = identify_routed_model(&system_parts[0], &parsed.model_id);
        let rest_head = &head[prefix.len() + 2..];
        let mut tail_parts = vec![rest_head.to_owned()];
        tail_parts.extend(system_parts[1..].iter().cloned());
        let tail = identify_routed_model(&tail_parts.join("\n\n"), &parsed.model_id);
        let mut blocks = Vec::new();
        if !prefix.is_empty() {
            blocks.push(prefix);
        }
        if !tail.is_empty() {
            blocks.push(tail);
        }
        blocks
    } else {
        let joined = identify_routed_model(&system_parts.join("\n\n"), &parsed.model_id);
        if joined.is_empty() {
            Vec::new()
        } else {
            vec![joined]
        }
    };

    let strip_enc = parsed.facts().replay.strip_reasoning_encrypted_content;
    let mut messages: Vec<JsonValue> = Vec::new();
    let mut i = 0;
    while i < parsed.context.messages.len() {
        match &parsed.context.messages[i] {
            Message::User { content, .. } | Message::Developer { content, .. } => {
                let mut m = JsonObject::new();
                m.set("role", JsonValue::from("user"));
                m.set("content", conversational_content(content));
                messages.push(JsonValue::Object(m));
            }
            Message::Assistant { content, .. } => {
                let mut preface: Vec<JsonValue> = Vec::new();
                let mut tool_uses: Vec<JsonValue> = Vec::new();
                let mut original_order: Vec<JsonValue> = Vec::new();
                let mut signed = false;
                let mut tool_use_ids: Vec<String> = Vec::new();

                for part in content {
                    match part {
                        AssistantPart::Text { text } if !text.is_empty() => {
                            let mut b = JsonObject::new();
                            b.set("type", JsonValue::from("text"));
                            b.set("text", JsonValue::from(text.as_str()));
                            let v = JsonValue::Object(b);
                            preface.push(v.clone());
                            original_order.push(v);
                        }
                        AssistantPart::Thinking {
                            thinking,
                            signature,
                            redacted,
                            ..
                        } if !strip_enc => {
                            for red in redacted {
                                if let Some(data) = red.as_str() {
                                    let mut b = JsonObject::new();
                                    b.set("type", JsonValue::from("redacted_thinking"));
                                    b.set("data", JsonValue::from(data));
                                    let v = JsonValue::Object(b);
                                    preface.push(v.clone());
                                    original_order.push(v);
                                }
                            }
                            let sig_str = signature.as_ref().and_then(|o| o.as_str());
                            if is_likely_real_anthropic_thinking_signature(sig_str)
                                && let Some(sig) = sig_str
                            {
                                signed = true;
                                let mut b = JsonObject::new();
                                b.set("type", JsonValue::from("thinking"));
                                b.set("thinking", JsonValue::from(thinking.as_str()));
                                b.set("signature", JsonValue::from(sig));
                                let v = JsonValue::Object(b);
                                preface.push(v.clone());
                                original_order.push(v);
                            }
                        }
                        AssistantPart::ToolCall(tc) => {
                            let flat = namespaced_tool_name(tc.namespace.as_deref(), &tc.name);
                            let wire_name = to_wire_tool_name(provider, &flat);
                            match allocator.allocate(&tc.id) {
                                Some(wire_id) => {
                                    tool_use_ids.push(wire_id.clone());
                                    let mut b = JsonObject::new();
                                    b.set("type", JsonValue::from("tool_use"));
                                    b.set("id", JsonValue::from(wire_id));
                                    b.set("name", JsonValue::from(wire_name));
                                    b.set("input", JsonValue::Object(tc.arguments.clone()));
                                    let v = JsonValue::Object(b);
                                    tool_uses.push(v.clone());
                                    original_order.push(v);
                                }
                                None => {
                                    let args = JsonDoc::from_value(JsonValue::Object(
                                        tc.arguments.clone(),
                                    ))
                                    .to_json_string();
                                    let mut b = JsonObject::new();
                                    b.set("type", JsonValue::from("text"));
                                    b.set(
                                        "text",
                                        JsonValue::from(format!(
                                            "[tool_use without a usable id: {wire_name}]\n{args}"
                                        )),
                                    );
                                    let v = JsonValue::Object(b);
                                    preface.push(v.clone());
                                    original_order.push(v);
                                }
                            }
                        }
                        _ => {}
                    }
                }

                let final_blocks = if signed {
                    original_order
                } else {
                    preface.extend(tool_uses);
                    preface
                };
                if !final_blocks.is_empty() {
                    let mut m = JsonObject::new();
                    m.set("role", JsonValue::from("assistant"));
                    m.set("content", JsonValue::Array(final_blocks));
                    messages.push(JsonValue::Object(m));
                }

                if !tool_use_ids.is_empty() {
                    let required_ids: HashSet<&str> =
                        tool_use_ids.iter().map(String::as_str).collect();
                    let mut awaited: HashSet<String> = tool_use_ids.iter().cloned().collect();
                    let mut end = i + 1;
                    for k in (i + 1)..parsed.context.messages.len() {
                        match &parsed.context.messages[k] {
                            Message::Developer { .. } => continue,
                            Message::ToolResult { tool_call_id, .. } => {
                                let matched = allocator
                                    .lookup(tool_call_id)
                                    .is_some_and(|id| awaited.remove(id));
                                if matched || k == end {
                                    end = k + 1;
                                }
                            }
                            _ => break,
                        }
                    }

                    let mut result_blocks: Vec<JsonValue> = Vec::new();
                    let mut orphan_blocks: Vec<JsonValue> = Vec::new();
                    let mut deferred: Vec<JsonValue> = Vec::new();
                    let mut seen: HashSet<String> = HashSet::new();

                    for j in (i + 1)..end {
                        match &parsed.context.messages[j] {
                            Message::Developer { content, .. } => {
                                let mut d = JsonObject::new();
                                d.set("role", JsonValue::from("user"));
                                d.set("content", conversational_content(content));
                                deferred.push(JsonValue::Object(d));
                            }
                            Message::ToolResult {
                                tool_call_id,
                                tool_name,
                                content,
                                is_error,
                                ..
                            } => {
                                if let Some(wire_id) = allocator.lookup(tool_call_id)
                                    && required_ids.contains(wire_id)
                                    && seen.insert(wire_id.to_owned())
                                {
                                    result_blocks
                                        .push(tool_result_block(wire_id, content, *is_error));
                                } else {
                                    let orphan = orphan_tool_result_content(
                                        tool_name,
                                        tool_call_id,
                                        content,
                                    );
                                    if !deferred.is_empty() {
                                        let mut d = JsonObject::new();
                                        d.set("role", JsonValue::from("user"));
                                        d.set("content", orphan);
                                        deferred.push(JsonValue::Object(d));
                                    } else {
                                        match &orphan {
                                            JsonValue::Array(arr) => {
                                                orphan_blocks.extend(arr.iter().cloned());
                                            }
                                            JsonValue::String(s) => {
                                                let mut t = JsonObject::new();
                                                t.set("type", JsonValue::from("text"));
                                                t.set("text", JsonValue::String(s.clone()));
                                                orphan_blocks.push(JsonValue::Object(t));
                                            }
                                            _ => orphan_blocks.push(orphan),
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }

                    for id in &tool_use_ids {
                        if !seen.contains(id) {
                            let mut missing = JsonObject::new();
                            missing.set("type", JsonValue::from("tool_result"));
                            missing.set("tool_use_id", JsonValue::from(id.as_str()));
                            missing.set(
                                "content",
                                JsonValue::from(
                                    "[missing tool_result for this tool_use in history]",
                                ),
                            );
                            missing.set("is_error", JsonValue::Bool(true));
                            result_blocks.push(JsonValue::Object(missing));
                        }
                    }
                    result_blocks.extend(orphan_blocks);
                    let mut user_turn = JsonObject::new();
                    user_turn.set("role", JsonValue::from("user"));
                    user_turn.set("content", JsonValue::Array(result_blocks));
                    messages.push(JsonValue::Object(user_turn));
                    messages.extend(deferred);
                    i = end - 1;
                }
            }
            Message::ToolResult {
                tool_call_id,
                tool_name,
                content,
                ..
            } => {
                let mut m = JsonObject::new();
                m.set("role", JsonValue::from("user"));
                m.set(
                    "content",
                    orphan_tool_result_content(tool_name, tool_call_id, content),
                );
                messages.push(JsonValue::Object(m));
            }
        }
        i += 1;
    }

    let needs_continue = messages.is_empty()
        || messages
            .last()
            .and_then(JsonValue::as_object)
            .and_then(|o| o.get("role"))
            .and_then(JsonValue::as_str)
            == Some("assistant");
    if needs_continue {
        let mut cont = JsonObject::new();
        cont.set("role", JsonValue::from("user"));
        cont.set("content", JsonValue::from("(continue)"));
        messages.push(JsonValue::Object(cont));
    }

    ConvertedAnthropicMessages { system, messages }
}
