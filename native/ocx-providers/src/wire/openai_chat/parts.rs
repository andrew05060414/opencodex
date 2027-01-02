//! OpenAI-Chat content-part conversion, tool-result media/text helpers, and destination helpers.
//! Mirrors `src/adapters/openai-chat/messages.ts`.

use ocx_wire::ir::request::AudioFormat;
use ocx_wire::{ContentPart, JsonDoc, JsonObject, JsonValue, MessageContent, ToolCall};
use url::Url;

use crate::definition::ProviderConfig;
use crate::quirks::destination::ark::is_volcengine_ark_payg_destination;
use crate::quirks::tools::strip_bracketed_model_suffix;
use crate::wire::namespaced_tool_name;

pub const EMPTY_TOOL_OUTPUT_ANNOTATION: &str = "[tool executed successfully with empty output]";

pub(crate) fn is_native_openai_chat_host(base_url: &str) -> bool {
    Url::parse(base_url.trim())
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| h.eq_ignore_ascii_case("api.openai.com"))
        })
        .unwrap_or(false)
}

fn audio_format_str(fmt: AudioFormat) -> &'static str {
    match fmt {
        AudioFormat::Mp3 => "mp3",
        AudioFormat::Wav => "wav",
    }
}

fn is_kimi_k31_pro(model_id: &str) -> bool {
    if model_id == "kimi-k3-1-pro" {
        return true;
    }
    if let Some(suffix) = model_id.strip_prefix("kimi-k3-1-pro-") {
        return suffix.len() == 6 && suffix.bytes().all(|b| b.is_ascii_digit());
    }
    false
}

pub(crate) fn empty_assistant_content(provider: &ProviderConfig, model_id: &str) -> JsonValue {
    let upstream_model = if provider.model_suffix_bracket_strip == Some(true) {
        strip_bracketed_model_suffix(model_id)
    } else {
        model_id
    };
    if is_volcengine_ark_payg_destination(&provider.base_url) && !is_kimi_k31_pro(upstream_model) {
        let mut part = JsonObject::new();
        part.set("type", JsonValue::from("text"));
        part.set("text", JsonValue::from(""));
        JsonValue::Array(vec![JsonValue::Object(part)])
    } else {
        JsonValue::from("")
    }
}

pub(crate) fn reasoning_detail_segment_for_wire(text: &str) -> JsonValue {
    let mut obj = JsonObject::new();
    obj.set("type", JsonValue::from("reasoning.text"));
    obj.set("id", JsonValue::from("reasoning-text-1"));
    obj.set("format", JsonValue::from("MiniMax-response-v1"));
    obj.set("index", JsonValue::from(0_u64));
    obj.set("text", JsonValue::from(text));
    JsonValue::Object(obj)
}

pub(crate) fn mistral_thinking_content(thinking: &str, text: Option<&str>) -> JsonValue {
    let mut inner = JsonObject::new();
    inner.set("type", JsonValue::from("text"));
    inner.set("text", JsonValue::from(thinking));
    let mut thinking_block = JsonObject::new();
    thinking_block.set("type", JsonValue::from("thinking"));
    thinking_block.set("thinking", JsonValue::Array(vec![JsonValue::Object(inner)]));
    let mut blocks = vec![JsonValue::Object(thinking_block)];
    if let Some(t) = text
        && !t.is_empty()
    {
        let mut text_block = JsonObject::new();
        text_block.set("type", JsonValue::from("text"));
        text_block.set("text", JsonValue::from(t));
        blocks.push(JsonValue::Object(text_block));
    }
    JsonValue::Array(blocks)
}

pub(crate) fn safe_tool_name(name: &str) -> String {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return "tool_result".to_owned();
    }
    trimmed
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
                ch
            } else {
                '_'
            }
        })
        .collect()
}

fn is_whitespace_only_text_parts(parts: &[ContentPart]) -> bool {
    if parts.is_empty() {
        return true;
    }
    let mut saw_text = false;
    for part in parts {
        match part {
            ContentPart::Text { text } => {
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

pub(crate) fn tool_result_text_for_wire(content: &MessageContent, annotate_empty: bool) -> String {
    match content {
        MessageContent::Text(s) => {
            if annotate_empty && s.trim().is_empty() {
                EMPTY_TOOL_OUTPUT_ANNOTATION.to_owned()
            } else {
                s.clone()
            }
        }
        MessageContent::Parts(parts) => {
            if annotate_empty && (parts.is_empty() || is_whitespace_only_text_parts(parts)) {
                return EMPTY_TOOL_OUTPUT_ANNOTATION.to_owned();
            }
            let mut text = String::new();
            let mut untransportable_images = 0usize;
            for p in parts {
                match p {
                    ContentPart::Text { text: t } => text.push_str(t),
                    ContentPart::Image { image_url, .. } if image_url.is_empty() => {
                        untransportable_images += 1;
                    }
                    _ => {}
                }
            }
            if !text.is_empty() {
                for _ in 0..untransportable_images {
                    text.push_str("[image]");
                }
                return text;
            }
            let mut fallback = String::new();
            for p in parts {
                match p {
                    ContentPart::Text { text: t } => fallback.push_str(t),
                    ContentPart::Image { .. } => fallback.push_str("[image]"),
                    ContentPart::Video { .. } => fallback.push_str("[video]"),
                    ContentPart::Document { text: t, .. } => {
                        fallback.push_str(if t.is_empty() { "[document]" } else { t });
                    }
                    ContentPart::Audio { text: t, .. } => {
                        fallback.push_str(if t.is_empty() { "[audio]" } else { t });
                    }
                }
            }
            fallback
        }
    }
}

pub(crate) fn tool_result_image_chat_parts(content: &MessageContent) -> Vec<JsonValue> {
    let MessageContent::Parts(parts) = content else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in parts {
        if let ContentPart::Image { image_url, detail } = p
            && !image_url.is_empty()
        {
            let mut img = JsonObject::new();
            img.set("url", JsonValue::from(image_url.as_str()));
            if let Some(d) = detail {
                img.set("detail", JsonValue::from(d.as_str()));
            }
            let mut wrapper = JsonObject::new();
            wrapper.set("type", JsonValue::from("image_url"));
            wrapper.set("image_url", JsonValue::Object(img));
            out.push(JsonValue::Object(wrapper));
        }
    }
    out
}

pub(crate) fn tool_result_audio_chat_parts(content: &MessageContent) -> Vec<JsonValue> {
    let MessageContent::Parts(parts) = content else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for p in parts {
        if let ContentPart::Audio { data, format, .. } = p {
            let mut audio = JsonObject::new();
            audio.set("data", JsonValue::from(data.as_str()));
            audio.set("format", JsonValue::from(audio_format_str(*format)));
            let mut wrapper = JsonObject::new();
            wrapper.set("type", JsonValue::from("input_audio"));
            wrapper.set("input_audio", JsonValue::Object(audio));
            out.push(JsonValue::Object(wrapper));
        }
    }
    out
}

pub(crate) fn part_to_chat_value(part: &ContentPart) -> JsonValue {
    match part {
        ContentPart::Text { text } => {
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("text"));
            obj.set("text", JsonValue::from(text.as_str()));
            JsonValue::Object(obj)
        }
        ContentPart::Image { image_url, detail } => {
            let mut img = JsonObject::new();
            img.set("url", JsonValue::from(image_url.as_str()));
            if let Some(d) = detail {
                img.set("detail", JsonValue::from(d.as_str()));
            }
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("image_url"));
            obj.set("image_url", JsonValue::Object(img));
            JsonValue::Object(obj)
        }
        ContentPart::Audio { data, format, .. } => {
            let mut audio = JsonObject::new();
            audio.set("data", JsonValue::from(data.as_str()));
            audio.set("format", JsonValue::from(audio_format_str(*format)));
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("input_audio"));
            obj.set("input_audio", JsonValue::Object(audio));
            JsonValue::Object(obj)
        }
        ContentPart::Document {
            media_type,
            data,
            filename,
            ..
        } => {
            let mut file = JsonObject::new();
            file.set(
                "file_data",
                JsonValue::from(format!("data:{media_type};base64,{data}")),
            );
            if let Some(name) = filename {
                file.set("filename", JsonValue::from(name.as_str()));
            }
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("file"));
            obj.set("file", JsonValue::Object(file));
            JsonValue::Object(obj)
        }
        ContentPart::Video {
            video_url,
            processing,
        } => {
            let mut vid = JsonObject::new();
            vid.set("url", JsonValue::from(video_url.as_str()));
            if let Some(proc_mode) = processing {
                vid.set("processing", JsonValue::from(proc_mode.as_str()));
            }
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("video_url"));
            obj.set("video_url", JsonValue::Object(vid));
            JsonValue::Object(obj)
        }
    }
}

pub(crate) fn wire_tool_call_object(tc: &ToolCall, wire_id: &str) -> JsonValue {
    let args_json = JsonDoc::from_value(JsonValue::Object(tc.arguments.clone())).to_json_string();
    let flat_name = namespaced_tool_name(tc.namespace.as_deref(), &tc.name);
    let mut func = JsonObject::new();
    func.set("name", JsonValue::from(flat_name));
    func.set("arguments", JsonValue::from(args_json));
    let mut call = JsonObject::new();
    call.set("id", JsonValue::from(wire_id));
    call.set("type", JsonValue::from("function"));
    call.set("function", JsonValue::Object(func));
    if let Some(sig) = tc
        .provider_metadata
        .as_ref()
        .and_then(|m| m.google.as_ref())
        .and_then(|g| g.thought_signature.as_deref())
        .or_else(|| tc.thought_signature.as_ref().and_then(|o| o.as_str()))
    {
        let mut google = JsonObject::new();
        google.set("thought_signature", JsonValue::from(sig));
        let mut extra = JsonObject::new();
        extra.set("google", JsonValue::Object(google));
        call.set("extra_content", JsonValue::Object(extra));
    }
    JsonValue::Object(call)
}
