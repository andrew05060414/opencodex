//! OpenAI-Chat message serialization (`ParsedRequest` -> Chat Completions `messages`).
//! Mirrors `src/adapters/openai-chat/messages.ts`.

use std::collections::{HashMap, HashSet};

use ocx_wire::{
    AssistantPart, ContentPart, JsonDoc, JsonObject, JsonValue, Message, MessageContent,
    ParsedRequest, ToolCall,
};

use crate::definition::{ProviderConfig, ProviderRegistryEntry};
use crate::quirks::cache::prepare_chat_images;
use crate::quirks::destination::mistral::is_canonical_mistral_chat;
use crate::quirks::reasoning_replay::{chat_reasoning_replay_policy, is_reflection_thinking_model};
use crate::quirks::roles::{
    apply_single_leading_system_messages, translated_chat_developer_wire_role,
};
use crate::quirks::tools::strip_bracketed_model_suffix;
use crate::resolve_merge::model_in_list;
use crate::wire::identity::identify_routed_model;
use crate::wire::nudge::{
    build_non_openai_tool_catalog_nudge, should_inject_non_openai_tool_catalog_nudge,
};
use crate::wire::openai_chat::parts::{
    empty_assistant_content, is_native_openai_chat_host, mistral_thinking_content,
    part_to_chat_value, reasoning_detail_segment_for_wire, safe_tool_name,
    tool_result_audio_chat_parts, tool_result_image_chat_parts, tool_result_text_for_wire,
    wire_tool_call_object,
};
use crate::wire::{WireError, namespaced_tool_name};

pub use crate::wire::openai_chat::parts::EMPTY_TOOL_OUTPUT_ANNOTATION;

struct PendingToolCall {
    id: String,
    name: String,
}

fn flush_media_followups(
    out: &mut Vec<JsonValue>,
    pending_images: &mut Vec<JsonValue>,
    pending_audio: &mut Vec<JsonValue>,
) {
    if !pending_images.is_empty() {
        let mut header = JsonObject::new();
        header.set("type", JsonValue::from("text"));
        header.set(
            "text",
            JsonValue::from("[ocx] image output from the preceding tool result(s):"),
        );
        let mut parts = Vec::with_capacity(pending_images.len() + 1);
        parts.push(JsonValue::Object(header));
        parts.append(pending_images);
        let mut msg = JsonObject::new();
        msg.set("role", JsonValue::from("user"));
        msg.set("content", JsonValue::Array(parts));
        out.push(JsonValue::Object(msg));
    }
    if !pending_audio.is_empty() {
        let mut header = JsonObject::new();
        header.set("type", JsonValue::from("text"));
        header.set(
            "text",
            JsonValue::from("[ocx] audio output from the preceding tool result(s):"),
        );
        let mut parts = Vec::with_capacity(pending_audio.len() + 1);
        parts.push(JsonValue::Object(header));
        parts.append(pending_audio);
        let mut msg = JsonObject::new();
        msg.set("role", JsonValue::from("user"));
        msg.set("content", JsonValue::Array(parts));
        out.push(JsonValue::Object(msg));
    }
}

fn flush_pending_calls(
    out: &mut Vec<JsonValue>,
    pending_calls: &mut Vec<PendingToolCall>,
    pending_images: &mut Vec<JsonValue>,
    pending_audio: &mut Vec<JsonValue>,
    deferred_barriers: &mut Vec<JsonValue>,
) {
    if pending_calls.is_empty() {
        return;
    }
    for call in pending_calls.drain(..) {
        let mut tool_msg = JsonObject::new();
        tool_msg.set("role", JsonValue::from("tool"));
        tool_msg.set("tool_call_id", JsonValue::from(call.id));
        tool_msg.set(
            "content",
            JsonValue::from(format!(
                "[ocx] no tool result was recorded for \"{}\"; execution status unknown — do not treat this as success, failure, or user-provided input.",
                call.name
            )),
        );
        out.push(JsonValue::Object(tool_msg));
    }
    flush_media_followups(out, pending_images, pending_audio);
    out.append(deferred_barriers);
}

/// Converts a canonical `ParsedRequest` into Chat Completions `messages`, applying developer-role
/// folding, single-leading-system consolidation, reasoning replay, tool pairing, and image limits.
pub fn messages_to_chat_array(
    parsed: &ParsedRequest,
    provider: &ProviderConfig,
    registry_entry: Option<&ProviderRegistryEntry>,
    cached_reasoning_by_call_id: &HashMap<String, String>,
) -> Result<Vec<JsonValue>, WireError> {
    let mut out: Vec<JsonValue> = Vec::new();
    let mistral_thinking = is_canonical_mistral_chat(provider);
    let replay_policy = chat_reasoning_replay_policy(provider, &parsed.model_id);
    let wire_serializes_thinking = (mistral_thinking
        && provider.preserve_reasoning_content_models.is_none())
        || replay_policy.preserve;
    let native_openai = is_native_openai_chat_host(&provider.base_url);
    let developer_wire_role = translated_chat_developer_wire_role(provider);

    let mut system_parts = parsed.context.system_prompt.clone();
    if should_inject_non_openai_tool_catalog_nudge(&provider.base_url)
        && let Some(nudge) = build_non_openai_tool_catalog_nudge(
            &parsed.context.tools,
            parsed.options.tool_choice.as_ref(),
            |t| namespaced_tool_name(t.namespace.as_deref(), &t.name),
            str::to_owned,
        )
    {
        system_parts.push(nudge);
    }
    if !system_parts.is_empty() {
        let wire_model_id = if provider.model_suffix_bracket_strip == Some(true) {
            strip_bracketed_model_suffix(&parsed.model_id)
        } else {
            parsed.model_id.as_str()
        };
        let content = identify_routed_model(&system_parts.join("\n\n"), wire_model_id);
        let mut sys = JsonObject::new();
        sys.set("role", JsonValue::from("system"));
        sys.set("content", JsonValue::from(content));
        out.push(JsonValue::Object(sys));
    }

    let mut pending_calls: Vec<PendingToolCall> = Vec::new();
    let mut deferred_barriers: Vec<JsonValue> = Vec::new();
    let mut pending_images: Vec<JsonValue> = Vec::new();
    let mut pending_audio: Vec<JsonValue> = Vec::new();
    let mut seen_wire_ids: HashSet<String> = HashSet::new();
    let mut answered_tool_idx: HashMap<String, usize> = HashMap::new();
    let mut minted_seq: u64 = 0;

    let mut mint_call_id = |seen: &mut HashSet<String>| -> String {
        loop {
            minted_seq += 1;
            let candidate = format!("call_ocx_minted_{minted_seq}");
            if seen.insert(candidate.clone()) {
                return candidate;
            }
        }
    };

    for msg in &parsed.context.messages {
        match msg {
            Message::User { content, .. } | Message::Developer { content, .. } => {
                let is_dev = matches!(msg, Message::Developer { .. });
                let sink = if pending_calls.is_empty() {
                    &mut out
                } else {
                    &mut deferred_barriers
                };
                if let Some(m) = build_user_or_dev_message(
                    content,
                    is_dev,
                    native_openai,
                    developer_wire_role,
                    provider.single_leading_system_message == Some(true),
                    sink,
                ) {
                    if !pending_calls.is_empty() {
                        deferred_barriers.push(m);
                    } else {
                        out.push(m);
                    }
                }
            }
            Message::Assistant { content, .. } => {
                let mut text_joined = String::new();
                let mut has_text = false;
                let mut thinking_joined = String::new();
                let mut has_thinking = false;
                let mut tool_calls: Vec<&ToolCall> = Vec::new();

                for part in content {
                    match part {
                        AssistantPart::Text { text } => {
                            has_text = true;
                            text_joined.push_str(text);
                        }
                        AssistantPart::Thinking { thinking, .. } => {
                            has_thinking = true;
                            thinking_joined.push_str(thinking);
                        }
                        AssistantPart::ToolCall(tc) => tool_calls.push(tc),
                    }
                }

                let mut chat_msg = JsonObject::new();
                chat_msg.set("role", JsonValue::from("assistant"));
                if has_text {
                    chat_msg.set("content", JsonValue::from(text_joined.as_str()));
                }

                let is_empty_pending_carrier = !pending_calls.is_empty()
                    && text_joined.is_empty()
                    && tool_calls.is_empty()
                    && !has_thinking;
                let reflection_placeholder = is_reflection_thinking_model(&parsed.model_id)
                    && replay_policy.placeholder
                    && !is_empty_pending_carrier;

                if thinking_joined.is_empty()
                    && (!tool_calls.is_empty() || has_thinking || reflection_placeholder)
                    && wire_serializes_thinking
                {
                    let mut seen_text = HashSet::new();
                    let mut cached_parts = Vec::new();
                    for tc in &tool_calls {
                        if let Some(text) = cached_reasoning_by_call_id.get(&tc.id)
                            && !text.is_empty()
                            && seen_text.insert(text.as_str())
                        {
                            cached_parts.push(text.as_str());
                        }
                    }
                    if !cached_parts.is_empty() {
                        thinking_joined = cached_parts.join("\n");
                    } else if !mistral_thinking && replay_policy.placeholder {
                        thinking_joined = " ".to_owned();
                    }
                }

                let mut has_replayed_reasoning = false;
                if !thinking_joined.is_empty() && wire_serializes_thinking {
                    has_replayed_reasoning = true;
                    if mistral_thinking {
                        let visible = has_text.then_some(text_joined.as_str());
                        chat_msg.set(
                            "content",
                            mistral_thinking_content(&thinking_joined, visible),
                        );
                    } else if model_in_list(
                        provider.reasoning_details_models.as_deref(),
                        &parsed.model_id,
                    ) {
                        chat_msg.set(
                            "reasoning_details",
                            JsonValue::Array(vec![reasoning_detail_segment_for_wire(
                                &thinking_joined,
                            )]),
                        );
                    } else {
                        chat_msg.set("reasoning_content", JsonValue::from(thinking_joined));
                    }
                }

                let content_empty = match chat_msg.get("content") {
                    None => true,
                    Some(JsonValue::String(s)) => s.is_empty(),
                    Some(JsonValue::Array(a)) => a.is_empty(),
                    _ => false,
                };
                if content_empty
                    && tool_calls.is_empty()
                    && !has_replayed_reasoning
                    && (chat_msg.get("content").is_none() || !pending_calls.is_empty())
                {
                    continue;
                }

                flush_pending_calls(
                    &mut out,
                    &mut pending_calls,
                    &mut pending_images,
                    &mut pending_audio,
                    &mut deferred_barriers,
                );

                let mut wire_calls = Vec::with_capacity(tool_calls.len());
                let mut next_pending = Vec::with_capacity(tool_calls.len());
                for tc in tool_calls {
                    let wire_id = if tc.id.is_empty() {
                        mint_call_id(&mut seen_wire_ids)
                    } else {
                        seen_wire_ids.insert(tc.id.clone());
                        tc.id.clone()
                    };
                    wire_calls.push(wire_tool_call_object(tc, &wire_id));
                    next_pending.push(PendingToolCall {
                        id: wire_id,
                        name: namespaced_tool_name(tc.namespace.as_deref(), &tc.name),
                    });
                }
                if !wire_calls.is_empty() {
                    chat_msg.set("tool_calls", JsonValue::Array(wire_calls));
                    if content_empty {
                        chat_msg.set(
                            "content",
                            empty_assistant_content(provider, &parsed.model_id),
                        );
                    }
                } else if has_replayed_reasoning && chat_msg.get("content").is_none() {
                    chat_msg.set(
                        "content",
                        empty_assistant_content(provider, &parsed.model_id),
                    );
                }

                out.push(JsonValue::Object(chat_msg));
                pending_calls = next_pending;
            }
            Message::ToolResult {
                tool_call_id,
                tool_name,
                content,
                ..
            } => {
                let text = tool_result_text_for_wire(
                    content,
                    provider.annotate_empty_tool_outputs == Some(true),
                );
                let match_idx = if !tool_call_id.is_empty() {
                    pending_calls.iter().position(|c| c.id == *tool_call_id)
                } else {
                    None
                };

                if let Some(idx) = match_idx {
                    let mut tool_msg = JsonObject::new();
                    tool_msg.set("role", JsonValue::from("tool"));
                    tool_msg.set("tool_call_id", JsonValue::from(tool_call_id.as_str()));
                    tool_msg.set("content", JsonValue::from(text));
                    let pos = out.len();
                    out.push(JsonValue::Object(tool_msg));
                    answered_tool_idx.insert(tool_call_id.clone(), pos);
                    pending_images.extend(tool_result_image_chat_parts(content));
                    pending_audio.extend(tool_result_audio_chat_parts(content));
                    pending_calls.remove(idx);
                    if pending_calls.is_empty() {
                        flush_media_followups(&mut out, &mut pending_images, &mut pending_audio);
                        out.append(&mut deferred_barriers);
                    }
                } else if !tool_call_id.is_empty()
                    && let Some(&ans_idx) = answered_tool_idx.get(tool_call_id)
                    && !pending_calls.iter().any(|c| c.id == *tool_call_id)
                {
                    if out.len() == ans_idx + 1 && deferred_barriers.is_empty() {
                        if let Some(ans_obj) = out[ans_idx].as_object_mut()
                            && !text.is_empty()
                        {
                            let next_content =
                                match ans_obj.get("content").and_then(JsonValue::as_str) {
                                    Some(cur) if !cur.is_empty() => format!("{cur}\n\n{text}"),
                                    _ => text,
                                };
                            ans_obj.set("content", JsonValue::from(next_content));
                        }
                        pending_images.extend(tool_result_image_chat_parts(content));
                        pending_audio.extend(tool_result_audio_chat_parts(content));
                        if pending_calls.is_empty() {
                            flush_media_followups(
                                &mut out,
                                &mut pending_images,
                                &mut pending_audio,
                            );
                        }
                    } else {
                        let mut parts = Vec::new();
                        let mut hdr = JsonObject::new();
                        hdr.set("type", JsonValue::from("text"));
                        hdr.set(
                            "text",
                            JsonValue::from(format!(
                                "[ocx] additional output for tool call {tool_call_id}:\n{text}"
                            )),
                        );
                        parts.push(JsonValue::Object(hdr));
                        parts.extend(tool_result_image_chat_parts(content));
                        parts.extend(tool_result_audio_chat_parts(content));
                        let mut carrier = JsonObject::new();
                        carrier.set("role", JsonValue::from("user"));
                        carrier.set("content", JsonValue::Array(parts));
                        if !pending_calls.is_empty() {
                            deferred_barriers.push(JsonValue::Object(carrier));
                        } else {
                            out.push(JsonValue::Object(carrier));
                        }
                    }
                } else {
                    let wire_id = if tool_call_id.is_empty() {
                        format!("call_orphan_{}", out.len())
                    } else {
                        tool_call_id.clone()
                    };
                    flush_pending_calls(
                        &mut out,
                        &mut pending_calls,
                        &mut pending_images,
                        &mut pending_audio,
                        &mut deferred_barriers,
                    );
                    let mut synth = JsonObject::new();
                    synth.set("role", JsonValue::from("assistant"));
                    synth.set(
                        "content",
                        empty_assistant_content(provider, &parsed.model_id),
                    );
                    let orphan_reasoning = if wire_serializes_thinking {
                        cached_reasoning_by_call_id
                            .get(&wire_id)
                            .filter(|s| !s.is_empty())
                            .map(String::as_str)
                            .or_else(|| {
                                (!mistral_thinking && replay_policy.placeholder).then_some(" ")
                            })
                    } else {
                        None
                    };
                    if let Some(r) = orphan_reasoning {
                        if mistral_thinking {
                            synth.set("content", mistral_thinking_content(r, None));
                        } else if model_in_list(
                            provider.reasoning_details_models.as_deref(),
                            &parsed.model_id,
                        ) {
                            synth.set(
                                "reasoning_details",
                                JsonValue::Array(vec![reasoning_detail_segment_for_wire(r)]),
                            );
                        } else {
                            synth.set("reasoning_content", JsonValue::from(r));
                        }
                    }
                    let mut func = JsonObject::new();
                    func.set("name", JsonValue::from(safe_tool_name(tool_name)));
                    func.set("arguments", JsonValue::from("{}"));
                    let mut tc_obj = JsonObject::new();
                    tc_obj.set("id", JsonValue::from(wire_id.as_str()));
                    tc_obj.set("type", JsonValue::from("function"));
                    tc_obj.set("function", JsonValue::Object(func));
                    synth.set(
                        "tool_calls",
                        JsonValue::Array(vec![JsonValue::Object(tc_obj)]),
                    );
                    out.push(JsonValue::Object(synth));
                    seen_wire_ids.insert(wire_id.clone());

                    let mut tool_msg = JsonObject::new();
                    tool_msg.set("role", JsonValue::from("tool"));
                    tool_msg.set("tool_call_id", JsonValue::from(wire_id.as_str()));
                    tool_msg.set("content", JsonValue::from(text));
                    let pos = out.len();
                    out.push(JsonValue::Object(tool_msg));
                    answered_tool_idx.insert(wire_id, pos);
                    pending_images.extend(tool_result_image_chat_parts(content));
                    pending_audio.extend(tool_result_audio_chat_parts(content));
                    flush_media_followups(&mut out, &mut pending_images, &mut pending_audio);
                }
            }
        }
    }

    flush_pending_calls(
        &mut out,
        &mut pending_calls,
        &mut pending_images,
        &mut pending_audio,
        &mut deferred_barriers,
    );

    let mut wrapper = JsonObject::new();
    wrapper.set("messages", JsonValue::Array(out));
    let mut doc = JsonDoc::from_value(JsonValue::Object(wrapper));
    apply_single_leading_system_messages(&mut doc, provider)
        .map_err(WireError::invalid_configuration)?;
    prepare_chat_images(&mut doc, provider, registry_entry, &parsed.model_id);
    Ok(doc
        .get("messages")
        .and_then(JsonValue::as_array)
        .map(<[JsonValue]>::to_vec)
        .unwrap_or_default())
}

fn build_user_or_dev_message(
    content: &MessageContent,
    is_dev: bool,
    native_openai: bool,
    developer_wire_role: &'static str,
    single_leading_system: bool,
    instruction_sink: &mut Vec<JsonValue>,
) -> Option<JsonValue> {
    match content {
        MessageContent::Text(s) => {
            if is_dev && !native_openai && s.is_empty() {
                return None;
            }
            let mut obj = JsonObject::new();
            obj.set(
                "role",
                JsonValue::from(if is_dev { developer_wire_role } else { "user" }),
            );
            obj.set("content", JsonValue::from(s.as_str()));
            Some(JsonValue::Object(obj))
        }
        MessageContent::Parts(parts) => {
            let has_images = parts.iter().any(|p| matches!(p, ContentPart::Image { .. }));
            let has_audio = parts.iter().any(|p| matches!(p, ContentPart::Audio { .. }));
            let has_video = !is_dev && parts.iter().any(|p| matches!(p, ContentPart::Video { .. }));
            let has_doc = parts
                .iter()
                .any(|p| matches!(p, ContentPart::Document { .. }));
            let has_structured = has_images || has_audio || has_video || has_doc;

            if !has_structured {
                let text: String = parts
                    .iter()
                    .filter_map(|p| match p {
                        ContentPart::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect();
                if is_dev && !native_openai && text.is_empty() {
                    return None;
                }
                let mut obj = JsonObject::new();
                obj.set(
                    "role",
                    JsonValue::from(if is_dev { developer_wire_role } else { "user" }),
                );
                obj.set("content", JsonValue::from(text));
                return Some(JsonValue::Object(obj));
            }

            let chat_parts: Vec<JsonValue> = parts.iter().map(part_to_chat_value).collect();
            let role = if is_dev && !has_images && !has_audio && !has_video {
                developer_wire_role
            } else {
                "user"
            };
            if single_leading_system && role != "user" {
                let mut text_parts = Vec::new();
                let mut other_parts = Vec::new();
                for part in chat_parts {
                    if part
                        .as_object()
                        .and_then(|o| o.get("type"))
                        .and_then(JsonValue::as_str)
                        == Some("text")
                    {
                        text_parts.push(part);
                    } else {
                        other_parts.push(part);
                    }
                }
                if !text_parts.is_empty() {
                    let mut inst = JsonObject::new();
                    inst.set("role", JsonValue::from(developer_wire_role));
                    inst.set("content", JsonValue::Array(text_parts));
                    instruction_sink.push(JsonValue::Object(inst));
                }
                let mut usr = JsonObject::new();
                usr.set("role", JsonValue::from("user"));
                usr.set("content", JsonValue::Array(other_parts));
                return Some(JsonValue::Object(usr));
            }
            let mut obj = JsonObject::new();
            obj.set("role", JsonValue::from(role));
            obj.set("content", JsonValue::Array(chat_parts));
            Some(JsonValue::Object(obj))
        }
    }
}
