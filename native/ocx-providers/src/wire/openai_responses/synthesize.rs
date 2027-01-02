//! Synthesizes a canonical OpenAI Responses JSON body from `ParsedRequest` IR when `raw_body`
//! is not provided (e.g., translated Chat/Anthropic inbound requests targeting Responses).

use ocx_wire::ir::request::{AllowedToolsMode, TextFormatType};
use ocx_wire::{
    AssistantPart, ContentPart, JsonDoc, JsonObject, JsonValue, Message, MessageContent,
    ParsedRequest, ToolChoice,
};

use crate::wire::namespaced_tool_name;

pub fn synthesize_responses_body_from_ir(parsed: &ParsedRequest) -> JsonDoc {
    let mut root = JsonObject::new();
    root.set("model", JsonValue::from(parsed.model_id.as_str()));
    root.set("stream", JsonValue::Bool(parsed.stream));
    if let Some(ref prev) = parsed.previous_response_id {
        root.set("previous_response_id", JsonValue::from(prev.as_str()));
    }
    if !parsed.context.system_prompt.is_empty() {
        root.set(
            "instructions",
            JsonValue::from(parsed.context.system_prompt.join("\n\n")),
        );
    }

    let mut input: Vec<JsonValue> = Vec::new();
    for msg in &parsed.context.messages {
        match msg {
            Message::User { content, .. } | Message::Developer { content, .. } => {
                let role = if matches!(msg, Message::Developer { .. }) {
                    "developer"
                } else {
                    "user"
                };
                let mut item = JsonObject::new();
                item.set("type", JsonValue::from("message"));
                item.set("role", JsonValue::from(role));
                item.set("content", ir_content_to_responses_parts(content));
                input.push(JsonValue::Object(item));
            }
            Message::Assistant { content, .. } => {
                for part in content {
                    match part {
                        AssistantPart::Thinking {
                            thinking,
                            signature,
                            item_id,
                            ..
                        } => {
                            let mut r = JsonObject::new();
                            r.set("type", JsonValue::from("reasoning"));
                            if let Some(id) = item_id {
                                r.set("id", JsonValue::from(id.as_str()));
                            }
                            r.set("summary", JsonValue::Array(Vec::new()));
                            if !thinking.is_empty() {
                                let mut rt = JsonObject::new();
                                rt.set("type", JsonValue::from("reasoning_text"));
                                rt.set("text", JsonValue::from(thinking.as_str()));
                                r.set("content", JsonValue::Array(vec![JsonValue::Object(rt)]));
                            }
                            if let Some(sig) = signature.as_ref().and_then(|o| o.as_str()) {
                                r.set("encrypted_content", JsonValue::from(sig));
                            }
                            input.push(JsonValue::Object(r));
                        }
                        AssistantPart::Text { text } => {
                            let mut ot = JsonObject::new();
                            ot.set("type", JsonValue::from("output_text"));
                            ot.set("text", JsonValue::from(text.as_str()));
                            let mut m = JsonObject::new();
                            m.set("type", JsonValue::from("message"));
                            m.set("role", JsonValue::from("assistant"));
                            m.set("content", JsonValue::Array(vec![JsonValue::Object(ot)]));
                            input.push(JsonValue::Object(m));
                        }
                        AssistantPart::ToolCall(tc) => {
                            let args = JsonDoc::from_value(JsonValue::Object(tc.arguments.clone()))
                                .to_json_string();
                            let mut fc = JsonObject::new();
                            fc.set("type", JsonValue::from("function_call"));
                            fc.set("call_id", JsonValue::from(tc.id.as_str()));
                            fc.set(
                                "name",
                                JsonValue::from(namespaced_tool_name(
                                    tc.namespace.as_deref(),
                                    &tc.name,
                                )),
                            );
                            fc.set("arguments", JsonValue::from(args));
                            input.push(JsonValue::Object(fc));
                        }
                    }
                }
            }
            Message::ToolResult {
                tool_call_id,
                content,
                ..
            } => {
                let mut fco = JsonObject::new();
                fco.set("type", JsonValue::from("function_call_output"));
                fco.set("call_id", JsonValue::from(tool_call_id.as_str()));
                match content {
                    MessageContent::Text(s) => fco.set("output", JsonValue::from(s.as_str())),
                    MessageContent::Parts(_) => {
                        fco.set("output", ir_content_to_responses_parts(content))
                    }
                };
                input.push(JsonValue::Object(fco));
            }
        }
    }
    root.set("input", JsonValue::Array(input));

    if !parsed.context.tools.is_empty() {
        let tools: Vec<JsonValue> = parsed
            .context
            .tools
            .iter()
            .filter(|t| !t.web_search && !t.image_generation && !t.video_generation && !t.advisor)
            .map(|t| {
                let mut obj = JsonObject::new();
                obj.set("type", JsonValue::from("function"));
                obj.set(
                    "name",
                    JsonValue::from(namespaced_tool_name(t.namespace.as_deref(), &t.name)),
                );
                if !t.description.is_empty() {
                    obj.set("description", JsonValue::from(t.description.as_str()));
                }
                obj.set("parameters", JsonValue::Object(t.parameters.clone()));
                if let Some(strict) = t.strict {
                    obj.set("strict", JsonValue::Bool(strict));
                }
                JsonValue::Object(obj)
            })
            .collect();
        if !tools.is_empty() {
            root.set("tools", JsonValue::Array(tools));
        }
    }
    if let Some(ref tc) = parsed.options.tool_choice {
        match tc {
            ToolChoice::Auto => {
                root.set("tool_choice", JsonValue::from("auto"));
            }
            ToolChoice::None => {
                root.set("tool_choice", JsonValue::from("none"));
            }
            ToolChoice::Required => {
                root.set("tool_choice", JsonValue::from("required"));
            }
            ToolChoice::Named { name, .. } => {
                let mut o = JsonObject::new();
                o.set("type", JsonValue::from("function"));
                o.set("name", JsonValue::from(name.as_str()));
                root.set("tool_choice", JsonValue::Object(o));
            }
            ToolChoice::AllowedTools { mode, .. } => {
                let s = match mode {
                    AllowedToolsMode::Required => "required",
                    AllowedToolsMode::Auto => "auto",
                };
                root.set("tool_choice", JsonValue::from(s));
            }
        }
    }
    if let Some(mt) = parsed.options.max_output_tokens {
        root.set("max_output_tokens", JsonValue::from(mt));
    }
    if let Some(temp) = parsed.options.temperature {
        root.set("temperature", JsonValue::Number(temp));
    }
    if let Some(top_p) = parsed.options.top_p {
        root.set("top_p", JsonValue::Number(top_p));
    }
    if let Some(ref effort) = parsed.options.reasoning {
        let mut r = JsonObject::new();
        r.set("effort", JsonValue::from(effort.as_str()));
        root.set("reasoning", JsonValue::Object(r));
    }
    if let Some(ref pck) = parsed.options.prompt_cache_key {
        root.set("prompt_cache_key", JsonValue::from(pck.as_str()));
    }
    if let Some(ref fmt) = parsed.options.text_format {
        let mut f = JsonObject::new();
        match fmt.format_type {
            TextFormatType::JsonObject => {
                f.set("type", JsonValue::from("json_object"));
            }
            TextFormatType::JsonSchema => {
                f.set("type", JsonValue::from("json_schema"));
                f.set(
                    "name",
                    JsonValue::from(fmt.name.as_deref().unwrap_or("response")),
                );
                if let Some(ref s) = fmt.schema {
                    f.set("schema", JsonValue::Object(s.clone()));
                }
                if let Some(strict) = fmt.strict {
                    f.set("strict", JsonValue::Bool(strict));
                }
            }
        }
        let mut text = JsonObject::new();
        text.set("format", JsonValue::Object(f));
        root.set("text", JsonValue::Object(text));
    }
    JsonDoc::from_value(JsonValue::Object(root))
}

fn ir_content_to_responses_parts(content: &MessageContent) -> JsonValue {
    match content {
        MessageContent::Text(s) => {
            let mut p = JsonObject::new();
            p.set("type", JsonValue::from("input_text"));
            p.set("text", JsonValue::from(s.as_str()));
            JsonValue::Array(vec![JsonValue::Object(p)])
        }
        MessageContent::Parts(parts) => {
            let arr = parts
                .iter()
                .map(|part| match part {
                    ContentPart::Text { text } => {
                        let mut p = JsonObject::new();
                        p.set("type", JsonValue::from("input_text"));
                        p.set("text", JsonValue::from(text.as_str()));
                        JsonValue::Object(p)
                    }
                    ContentPart::Image { image_url, detail } => {
                        let mut p = JsonObject::new();
                        p.set("type", JsonValue::from("input_image"));
                        p.set("image_url", JsonValue::from(image_url.as_str()));
                        if let Some(d) = detail {
                            p.set("detail", JsonValue::from(d.as_str()));
                        }
                        JsonValue::Object(p)
                    }
                    ContentPart::Document { text, .. } | ContentPart::Audio { text, .. } => {
                        let mut p = JsonObject::new();
                        p.set("type", JsonValue::from("input_text"));
                        p.set("text", JsonValue::from(text.as_str()));
                        JsonValue::Object(p)
                    }
                    ContentPart::Video { video_url, .. } => {
                        let mut p = JsonObject::new();
                        p.set("type", JsonValue::from("input_text"));
                        p.set("text", JsonValue::from(video_url.as_str()));
                        JsonValue::Object(p)
                    }
                })
                .collect();
            JsonValue::Array(arr)
        }
    }
}
