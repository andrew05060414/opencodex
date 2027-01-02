//! Differential parity driver for Bun TypeScript vs Rust `ocx-providers::wire::*`.
//!
//! Line-delimited commands on stdin:
//!   `CHAT_BUILD\t<json>`
//!   `RESPONSES_BUILD\t<json>`
//!   `ANTHROPIC_BUILD\t<json>`
//!   `ANTHROPIC_USAGE\t<start_json>\t<delta_json>`
//!   `ANTHROPIC_IMAGE_GUARD\t<messages_json>\t<stable_history_bool>`
//! Emits one result line per command:
//!   `OK\t<json>` or `ERR\t<error_message>`
#![forbid(unsafe_code)]

use std::fs;
use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use ocx_providers::ordered_map::OrderedMap;
use ocx_providers::transport::compression::{CompressionCodec, CompressionDecision};
use ocx_providers::transport::vercel_gateway::{VercelGatewayRouting, VercelGatewaySort};
use ocx_providers::wire::anthropic::{
    AnthropicCacheRetention, AnthropicWireOptions, PendingAnthropicUsage, build_anthropic_request,
    enforce_anthropic_image_limits,
};
use ocx_providers::wire::openai_chat::{OpenAiChatWireOptions, build_openai_chat_request};
use ocx_providers::wire::openai_responses::{
    OpenAiResponsesWireOptions, build_openai_responses_request,
};
use ocx_providers::wire::{Auth401RetryPolicy, WireRequestPlan};
use ocx_providers::{ProviderCatalog, ProviderConfig};
use ocx_wire::ir::request::{
    AssistantPart, Context, Message, MessageContent, Opaque, RequestOptions, TierDecision, Tool,
    ToolCall, ToolChoice,
};
use ocx_wire::{JsonDoc, JsonObject, JsonValue, ParsedRequest};

fn load_catalog() -> Result<ProviderCatalog, String> {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/providers");
    let reg = fs::read_to_string(dir.join("registry.v1.json"))
        .map_err(|e| format!("read registry.v1.json: {e}"))?;
    let cap = fs::read_to_string(dir.join("capability-map.json"))
        .map_err(|e| format!("read capability-map.json: {e}"))?;
    let eng = fs::read_to_string(dir.join("engine-state.v1.json"))
        .map_err(|e| format!("read engine-state.v1.json: {e}"))?;
    ProviderCatalog::load(&reg, &cap, Some(&eng))
}

fn main() -> ExitCode {
    let catalog = match load_catalog() {
        Ok(c) => c,
        Err(err) => {
            let _ = writeln!(io::stderr(), "failed to load catalog: {err}");
            return ExitCode::FAILURE;
        }
    };
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());

    for line in stdin.lock().lines() {
        let Ok(line) = line else {
            return ExitCode::FAILURE;
        };
        if line.is_empty() {
            continue;
        }
        let response = handle_command(&catalog, &line);
        if writeln!(out, "{response}").is_err() {
            return ExitCode::FAILURE;
        }
    }
    if out.flush().is_err() {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn handle_command(catalog: &ProviderCatalog, line: &str) -> String {
    let mut parts = line.split('\t');
    let Some(cmd) = parts.next() else {
        return "ERR\tempty command".to_owned();
    };
    let res = match cmd {
        "CHAT_BUILD" => parts
            .next()
            .ok_or_else(|| "missing json".to_owned())
            .and_then(|raw| handle_chat_build(catalog, raw)),
        "RESPONSES_BUILD" => parts
            .next()
            .ok_or_else(|| "missing json".to_owned())
            .and_then(|raw| handle_responses_build(catalog, raw)),
        "ANTHROPIC_BUILD" => parts
            .next()
            .ok_or_else(|| "missing json".to_owned())
            .and_then(|raw| handle_anthropic_build(catalog, raw)),
        "ANTHROPIC_USAGE" => match (parts.next(), parts.next()) {
            (Some(start), Some(delta)) => handle_anthropic_usage(start, delta),
            _ => Err("missing usage arguments".to_owned()),
        },
        "ANTHROPIC_IMAGE_GUARD" => match (parts.next(), parts.next()) {
            (Some(msgs), Some(stable)) => handle_anthropic_image_guard(msgs, stable == "true"),
            _ => Err("missing image guard arguments".to_owned()),
        },
        other => Err(format!("unknown command: {other}")),
    };
    match res {
        Ok(json) => format!("OK\t{json}"),
        Err(err) => format!("ERR\t{err}"),
    }
}

fn parse_object(raw: &str) -> Result<JsonObject, String> {
    let doc = JsonDoc::parse_str(raw).map_err(|e| e.to_string())?;
    doc.root()
        .as_object()
        .cloned()
        .ok_or_else(|| "expected JSON object".to_owned())
}

fn parse_parsed_request(obj: &JsonObject) -> Result<ParsedRequest, String> {
    let model_id = obj
        .get("modelId")
        .and_then(JsonValue::as_str)
        .ok_or_else(|| "missing modelId".to_owned())?;
    let stream = obj
        .get("stream")
        .and_then(JsonValue::as_bool)
        .unwrap_or(true);
    let previous_response_id = obj
        .get("previousResponseId")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);

    let mut context = Context::default();
    if let Some(ctx) = obj.get("context").and_then(JsonValue::as_object) {
        if let Some(sys) = ctx.get("systemPrompt").and_then(JsonValue::as_array) {
            for s in sys {
                if let Some(t) = s.as_str() {
                    context.system_prompt.push(t.to_owned());
                }
            }
        }
        if let Some(msgs) = ctx.get("messages").and_then(JsonValue::as_array) {
            for m in msgs {
                if let Some(mo) = m.as_object() {
                    context.messages.push(parse_message(mo)?);
                }
            }
        }
        if let Some(tools) = ctx.get("tools").and_then(JsonValue::as_array) {
            for t in tools {
                if let Some(to) = t.as_object() {
                    let name = to
                        .get("name")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let description = to
                        .get("description")
                        .and_then(JsonValue::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let parameters = to
                        .get("parameters")
                        .and_then(JsonValue::as_object)
                        .cloned()
                        .unwrap_or_default();
                    let strict = to.get("strict").and_then(JsonValue::as_bool);
                    let namespace = to
                        .get("namespace")
                        .and_then(JsonValue::as_str)
                        .map(str::to_owned);
                    context.tools.push(Tool {
                        name,
                        description,
                        parameters,
                        strict,
                        allowed_callers: None,
                        namespace,
                        freeform: false,
                        tool_search: false,
                        loaded_from_tool_search: false,
                        cursor_structured_edit: false,
                        web_search: false,
                        image_generation: false,
                        video_generation: false,
                        advisor: false,
                    });
                }
            }
        }
    }

    let mut options = RequestOptions::default();
    if let Some(opts) = obj.get("options").and_then(JsonValue::as_object) {
        options.max_output_tokens = opts
            .get("maxOutputTokens")
            .and_then(JsonValue::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n as u64);
        options.temperature = opts.get("temperature").and_then(JsonValue::as_f64);
        options.top_p = opts.get("topP").and_then(JsonValue::as_f64);
        options.reasoning = opts
            .get("reasoning")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        options.thinking_enabled = opts.get("thinkingEnabled").and_then(JsonValue::as_bool);
        options.parallel_tool_calls = opts.get("parallelToolCalls").and_then(JsonValue::as_bool);
        options.service_tier = opts
            .get("serviceTier")
            .and_then(JsonValue::as_str)
            .map(str::to_owned);
        if let Some(tc) = opts.get("toolChoice").and_then(JsonValue::as_str) {
            options.tool_choice = match tc {
                "auto" => Some(ToolChoice::Auto),
                "none" => Some(ToolChoice::None),
                "required" => Some(ToolChoice::Required),
                _ => None,
            };
        }
        if let Some(td) = opts.get("tierDecision").and_then(JsonValue::as_object) {
            options.tier_decision = match td.get("kind").and_then(JsonValue::as_str) {
                Some("set") => td
                    .get("value")
                    .and_then(JsonValue::as_str)
                    .map(|v| TierDecision::Set(v.to_owned())),
                Some("drop") => Some(TierDecision::Drop),
                Some("forward-caller") => Some(TierDecision::ForwardCaller),
                _ => None,
            };
        }
    }

    let mut req =
        ParsedRequest::from_client(model_id, previous_response_id, context, stream, options);
    if let Some(raw_body) = obj.get("_rawBody") {
        req.facts_mut().ingress.raw_body = Some(JsonDoc::from_value(raw_body.clone()));
    }
    Ok(req)
}

fn parse_message(mo: &JsonObject) -> Result<Message, String> {
    let role = mo.get("role").and_then(JsonValue::as_str).unwrap_or("user");
    let ts = mo
        .get("timestamp")
        .and_then(JsonValue::as_f64)
        .unwrap_or(1.0) as u64;
    match role {
        "user" => Ok(Message::User {
            content: MessageContent::Text(
                mo.get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
            timestamp: ts,
        }),
        "developer" => Ok(Message::Developer {
            content: MessageContent::Text(
                mo.get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
            timestamp: ts,
        }),
        "assistant" => {
            let mut parts = Vec::new();
            if let Some(arr) = mo.get("content").and_then(JsonValue::as_array) {
                for p in arr {
                    let Some(po) = p.as_object() else { continue };
                    match po.get("type").and_then(JsonValue::as_str) {
                        Some("text") => parts.push(AssistantPart::Text {
                            text: po
                                .get("text")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_owned(),
                        }),
                        Some("thinking") => parts.push(AssistantPart::Thinking {
                            thinking: po
                                .get("thinking")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            signature: po
                                .get("signature")
                                .and_then(JsonValue::as_str)
                                .map(Opaque::text),
                            item_id: None,
                            redacted: Vec::new(),
                        }),
                        Some("toolCall") => parts.push(AssistantPart::ToolCall(ToolCall {
                            id: po
                                .get("id")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            name: po
                                .get("name")
                                .and_then(JsonValue::as_str)
                                .unwrap_or("")
                                .to_owned(),
                            arguments: po
                                .get("arguments")
                                .and_then(JsonValue::as_object)
                                .cloned()
                                .unwrap_or_default(),
                            custom_wire_name: None,
                            thought_signature: None,
                            provider_metadata: None,
                            namespace: None,
                        })),
                        _ => {}
                    }
                }
            }
            Ok(Message::Assistant {
                content: parts,
                phase: None,
                model: None,
                timestamp: ts,
                kiro_redacted_reasoning: None,
            })
        }
        "toolResult" => Ok(Message::ToolResult {
            tool_call_id: mo
                .get("toolCallId")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned(),
            tool_name: mo
                .get("toolName")
                .and_then(JsonValue::as_str)
                .unwrap_or("")
                .to_owned(),
            tool_namespace: None,
            content: MessageContent::Text(
                mo.get("content")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("")
                    .to_owned(),
            ),
            contains_encrypted_content: false,
            is_error: mo
                .get("isError")
                .and_then(JsonValue::as_bool)
                .unwrap_or(false),
            timestamp: ts,
        }),
        other => Err(format!("unsupported message role: {other}")),
    }
}

fn plan_to_json(plan: &WireRequestPlan) -> String {
    let mut out = JsonObject::new();
    out.set("url", JsonValue::from(plan.url.as_str()));
    out.set("method", JsonValue::from(plan.method));
    let mut hdrs = JsonObject::new();
    for (k, v) in plan.headers.iter() {
        hdrs.set(k, JsonValue::from(v.as_str()));
    }
    out.set("headers", JsonValue::Object(hdrs));
    out.set("body", plan.body.root().clone());
    let comp = match plan.compression {
        CompressionDecision::None => "none",
        CompressionDecision::Sync(CompressionCodec::Gzip) => "sync:gzip",
        CompressionDecision::Sync(CompressionCodec::Zstd) => "sync:zstd",
        CompressionDecision::Background(CompressionCodec::Gzip) => "background:gzip",
        CompressionDecision::Background(CompressionCodec::Zstd) => "background:zstd",
    };
    out.set("compression", JsonValue::from(comp));
    match &plan.auth_retry_401 {
        Auth401RetryPolicy::None => {
            out.set("authRetry401", JsonValue::Null);
        }
        Auth401RetryPolicy::SingleRetry {
            provider_id,
            max_retries,
            durable_key_terminal,
            reconnect_command,
        } => {
            let mut r = JsonObject::new();
            r.set("providerId", JsonValue::from(provider_id.as_str()));
            r.set("maxRetries", JsonValue::from(*max_retries as u64));
            r.set("durableKeyTerminal", JsonValue::Bool(*durable_key_terminal));
            if let Some(cmd) = reconnect_command {
                r.set("reconnectCommand", JsonValue::from(cmd.as_str()));
            }
            out.set("authRetry401", JsonValue::Object(r));
        }
    }
    JsonDoc::from_value(JsonValue::Object(out)).to_json_string()
}

fn parse_vercel_routing(obj: &JsonObject) -> VercelGatewayRouting {
    VercelGatewayRouting {
        order: obj.get("order").and_then(JsonValue::as_array).map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect()
        }),
        only: obj.get("only").and_then(JsonValue::as_array).map(|arr| {
            arr.iter()
                .filter_map(JsonValue::as_str)
                .map(str::to_owned)
                .collect()
        }),
        sort: obj
            .get("sort")
            .and_then(JsonValue::as_str)
            .and_then(VercelGatewaySort::parse),
    }
}

fn handle_chat_build(catalog: &ProviderCatalog, raw: &str) -> Result<String, String> {
    let root = parse_object(raw)?;
    let provider_obj = root
        .get("provider")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing provider".to_owned())?;
    let mut provider = ProviderConfig::from_json_object(provider_obj)?;
    let api_key = provider_obj
        .get("apiKey")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let provider_name = root.get("providerName").and_then(JsonValue::as_str);
    let registry_entry = root
        .get("registryEntryId")
        .and_then(JsonValue::as_str)
        .and_then(|id| catalog.get_entry(id));
    if let Some(entry) = registry_entry
        && provider.headers.is_none()
        && let Some(ref sh) = entry.static_headers
    {
        provider.headers = Some(sh.clone());
    }
    let parsed_obj = root
        .get("parsed")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing parsed".to_owned())?;
    let parsed = parse_parsed_request(parsed_obj)?;
    let vercel_routing = provider_obj
        .get("vercelGatewayRouting")
        .and_then(JsonValue::as_object)
        .map(parse_vercel_routing);
    let plan = build_openai_chat_request(
        &parsed,
        &provider,
        &OpenAiChatWireOptions {
            provider_name,
            api_key: api_key.as_deref(),
            registry_entry,
            catalog: Some(catalog),
            vercel_routing: vercel_routing.as_ref(),
            ..OpenAiChatWireOptions::default()
        },
    )
    .map_err(|e| e.message)?;
    Ok(plan_to_json(&plan))
}

fn handle_responses_build(catalog: &ProviderCatalog, raw: &str) -> Result<String, String> {
    let root = parse_object(raw)?;
    let provider_obj = root
        .get("provider")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing provider".to_owned())?;
    let provider = ProviderConfig::from_json_object(provider_obj)?;
    let api_key = provider_obj
        .get("apiKey")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let min_max_output_tokens = provider_obj
        .get("minMaxOutputTokens")
        .and_then(JsonValue::as_f64)
        .filter(|n| n.is_finite() && *n > 0.0)
        .map(|n| n as u64);
    let provider_name = root.get("providerName").and_then(JsonValue::as_str);
    let registry_entry = root
        .get("registryEntryId")
        .and_then(JsonValue::as_str)
        .and_then(|id| catalog.get_entry(id));
    let parsed_obj = root
        .get("parsed")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing parsed".to_owned())?;
    let parsed = parse_parsed_request(parsed_obj)?;
    let plan = build_openai_responses_request(
        &parsed,
        &provider,
        &OpenAiResponsesWireOptions {
            provider_name,
            api_key: api_key.as_deref(),
            registry_entry,
            min_max_output_tokens,
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .map_err(|e| e.message)?;
    Ok(plan_to_json(&plan))
}

fn handle_anthropic_build(catalog: &ProviderCatalog, raw: &str) -> Result<String, String> {
    let root = parse_object(raw)?;
    let provider_obj = root
        .get("provider")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing provider".to_owned())?;
    let provider = ProviderConfig::from_json_object(provider_obj)?;
    let api_key = provider_obj
        .get("apiKey")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let cache_retention = provider_obj
        .get("cacheRetention")
        .and_then(JsonValue::as_str)
        .and_then(|s| match s {
            "none" => Some(AnthropicCacheRetention::None),
            "short" => Some(AnthropicCacheRetention::Short),
            "long" => Some(AnthropicCacheRetention::Long),
            _ => None,
        });
    let provider_name = root.get("providerName").and_then(JsonValue::as_str);
    let registry_entry = root
        .get("registryEntryId")
        .and_then(JsonValue::as_str)
        .and_then(|id| catalog.get_entry(id));
    let parsed_obj = root
        .get("parsed")
        .and_then(JsonValue::as_object)
        .ok_or_else(|| "missing parsed".to_owned())?;
    let parsed = parse_parsed_request(parsed_obj)?;
    let plan = build_anthropic_request(
        &parsed,
        &provider,
        &AnthropicWireOptions {
            provider_name,
            api_key: api_key.as_deref(),
            registry_entry,
            cache_retention,
            ..AnthropicWireOptions::default()
        },
    )
    .map_err(|e| e.message)?;
    Ok(plan_to_json(&plan))
}

fn handle_anthropic_usage(start_raw: &str, delta_raw: &str) -> Result<String, String> {
    let start = JsonDoc::parse_str(start_raw).map_err(|e| e.to_string())?;
    let delta = JsonDoc::parse_str(delta_raw).map_err(|e| e.to_string())?;
    let mut pending = PendingAnthropicUsage::default();
    pending.merge(Some(start.root()));
    pending.merge(Some(delta.root()));
    let Some(u) = pending.resolve() else {
        return Ok("null".to_owned());
    };
    let mut out = JsonObject::new();
    out.set("inputTokens", JsonValue::from(u.input_tokens));
    out.set("outputTokens", JsonValue::from(u.output_tokens));
    if let Some(v) = u.cached_input_tokens {
        out.set("cachedInputTokens", JsonValue::from(v));
    }
    if let Some(v) = u.cache_read_input_tokens {
        out.set("cacheReadInputTokens", JsonValue::from(v));
    }
    if let Some(v) = u.cache_creation_input_tokens {
        out.set("cacheCreationInputTokens", JsonValue::from(v));
    }
    if let Some(v) = u.cache_creation_1h_input_tokens {
        out.set("cacheCreation1hInputTokens", JsonValue::from(v));
    }
    if let Some(v) = u.reasoning_output_tokens {
        out.set("reasoningOutputTokens", JsonValue::from(v));
    }
    Ok(JsonDoc::from_value(JsonValue::Object(out)).to_json_string())
}

fn handle_anthropic_image_guard(msgs_raw: &str, stable_history: bool) -> Result<String, String> {
    let doc = JsonDoc::parse_str(msgs_raw).map_err(|e| e.to_string())?;
    let mut msgs = doc
        .root()
        .as_array()
        .ok_or_else(|| "messages must be an array".to_owned())?
        .to_vec();
    enforce_anthropic_image_limits(&mut msgs, stable_history);
    let _ = OrderedMap::<String>::new();
    Ok(JsonDoc::from_value(JsonValue::Array(msgs)).to_json_string())
}
