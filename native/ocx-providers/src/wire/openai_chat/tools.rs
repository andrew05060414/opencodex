//! OpenAI-Chat tool catalog, `tool_choice`, `response_format`, and max-tokens helpers.
//! Mirrors `src/adapters/openai-chat/tool-schema.ts` and `src/adapters/openai-chat/summary-budget.ts`.

use ocx_wire::ir::request::{AllowedToolsMode, TextFormat, TextFormatType};
use ocx_wire::{JsonObject, JsonValue, ParsedRequest, Tool, ToolChoice};

use crate::definition::ProviderConfig;
use crate::resolve_merge::legacy_model_value;
use crate::wire::namespaced_tool_name;

fn is_chat_callable_tool(tool: &Tool) -> bool {
    !tool.web_search && !tool.image_generation && !tool.video_generation && !tool.advisor
}

fn tool_matches_choice(tool: &Tool, choice: &ToolChoice) -> bool {
    let flat = namespaced_tool_name(tool.namespace.as_deref(), &tool.name);
    match choice {
        ToolChoice::AllowedTools {
            allowed_tools,
            qualified_tool_names,
            ..
        } => {
            allowed_tools.iter().any(|n| n == &tool.name || n == &flat)
                || qualified_tool_names.iter().any(|n| n == &flat)
        }
        _ => true,
    }
}

/// Converts declared IR tools into Chat Completions `tools` array (pre-schema-sanitization).
pub fn tools_to_chat_array(parsed: &ParsedRequest) -> Option<Vec<JsonValue>> {
    if parsed.context.tools.is_empty() {
        return None;
    }
    let choice = parsed.options.tool_choice.as_ref();
    let mut out = Vec::new();
    for tool in &parsed.context.tools {
        if !is_chat_callable_tool(tool) {
            continue;
        }
        if let Some(tc) = choice
            && !tool_matches_choice(tool, tc)
        {
            continue;
        }
        let flat = namespaced_tool_name(tool.namespace.as_deref(), &tool.name);
        let mut func = JsonObject::new();
        func.set("name", JsonValue::from(flat));
        if !tool.description.is_empty() {
            func.set("description", JsonValue::from(tool.description.as_str()));
        }
        func.set("parameters", JsonValue::Object(tool.parameters.clone()));
        if let Some(strict) = tool.strict {
            func.set("strict", JsonValue::Bool(strict));
        }
        let mut entry = JsonObject::new();
        entry.set("type", JsonValue::from("function"));
        entry.set("function", JsonValue::Object(func));
        out.push(JsonValue::Object(entry));
    }
    (!out.is_empty()).then_some(out)
}

/// Converts IR `ToolChoice` into Chat Completions `tool_choice`.
pub fn tool_choice_to_chat_value(parsed: &ParsedRequest) -> Option<JsonValue> {
    let choice = parsed.options.tool_choice.as_ref()?;
    match choice {
        ToolChoice::Auto => Some(JsonValue::from("auto")),
        ToolChoice::None => Some(JsonValue::from("none")),
        ToolChoice::Required => Some(JsonValue::from("required")),
        ToolChoice::Named {
            name,
            qualified_tool_names,
        } => {
            let wire_name = qualified_tool_names
                .first()
                .map(String::as_str)
                .unwrap_or(name.as_str());
            let mut func = JsonObject::new();
            func.set("name", JsonValue::from(wire_name));
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("function"));
            obj.set("function", JsonValue::Object(func));
            Some(JsonValue::Object(obj))
        }
        ToolChoice::AllowedTools { mode, .. } => Some(JsonValue::from(match mode {
            AllowedToolsMode::Required => "required",
            AllowedToolsMode::Auto => "auto",
        })),
    }
}

/// Converts IR `TextFormat` into Chat Completions `response_format`.
pub fn response_format_to_chat_value(format: &TextFormat) -> JsonValue {
    match format.format_type {
        TextFormatType::JsonObject => {
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("json_object"));
            JsonValue::Object(obj)
        }
        TextFormatType::JsonSchema => {
            let mut js = JsonObject::new();
            js.set(
                "name",
                JsonValue::from(format.name.as_deref().unwrap_or("response")),
            );
            if let Some(ref desc) = format.description {
                js.set("description", JsonValue::from(desc.as_str()));
            }
            if let Some(ref schema) = format.schema {
                js.set("schema", JsonValue::Object(schema.clone()));
            }
            if let Some(strict) = format.strict {
                js.set("strict", JsonValue::Bool(strict));
            }
            let mut obj = JsonObject::new();
            obj.set("type", JsonValue::from("json_schema"));
            obj.set("json_schema", JsonValue::Object(js));
            JsonValue::Object(obj)
        }
    }
}

/// Resolves outbound `max_tokens` mirroring `resolveMaxTokens` (`summary-budget.ts`).
pub fn resolve_chat_max_tokens(provider: &ProviderConfig, parsed: &ParsedRequest) -> Option<u64> {
    if let Some(explicit) = parsed.options.max_output_tokens {
        return Some(explicit);
    }
    if let Some(&model_max) =
        legacy_model_value(provider.model_max_output_tokens.as_ref(), &parsed.model_id)
        && model_max.is_finite()
        && model_max > 0.0
    {
        return Some(model_max as u64);
    }
    provider
        .default_max_output_tokens
        .filter(|v| v.is_finite() && *v > 0.0)
        .map(|v| v as u64)
}
