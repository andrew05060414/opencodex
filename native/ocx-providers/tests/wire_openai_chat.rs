#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;

use ocx_providers::definition::{ProviderAuthKind, ProviderConfig};
use ocx_providers::quirks::destination::StreamTerminationPolicy;
use ocx_providers::state::ProviderCatalog;
use ocx_providers::transport::compression::{CompressionCodec, CompressionDecision};
use ocx_providers::transport::vercel_gateway::{VercelGatewayRouting, VercelGatewaySort};
use ocx_providers::wire::openai_chat::{
    OpenAiChatStreamDecoder, OpenAiChatWireOptions, build_openai_chat_request,
    decode_openai_chat_response, openai_chat_completions_url, orcarouter_oauth_401_retry_policy,
};
use ocx_providers::wire::{Auth401RetryPolicy, WireErrorKind};
use ocx_wire::ir::request::{
    AssistantPart, Context, Message, MessageContent, RequestOptions, Tool, ToolCall, ToolChoice,
};
use ocx_wire::{AdapterEvent, JsonDoc, JsonObject, JsonValue, ParsedRequest};

const GROUP_A_43_ROWS: &[&str] = &[
    // 37 pure zero-quirk key rows
    "cline",
    "orcarouter",
    "packycode",
    "groq",
    "cerebras",
    "deepinfra",
    "hyperbolic",
    "atlara",
    "opendesign-go",
    "together",
    "fireworks",
    "firepass",
    "huggingface",
    "synthetic",
    "siliconflow",
    "qwen-cloud",
    "tencent-coding-plan",
    "qianfan",
    "alibaba",
    "parallel",
    "zenmux",
    "litellm",
    "opper",
    "runapi",
    "modelflare",
    "aistupidlevel",
    "abliteratedllm",
    "notholy",
    "modapi",
    "nodecode",
    "nodehelix",
    "openlux",
    "kilo",
    "mimo",
    "cloudflare-workers-ai",
    "gitlab-duo",
    "stepfun",
    // 4 local rows
    "ollama",
    "vllm",
    "lm-studio",
    "rapid-mlx",
    // 1 staticHeaders-only key row
    "aimlapi",
    // 1 Group A' Vercel AI Gateway row
    "vercel-ai-gateway",
];

fn load_catalog() -> ProviderCatalog {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../data/providers");
    let reg = fs::read_to_string(dir.join("registry.v1.json")).expect("read registry.v1.json");
    let cap =
        fs::read_to_string(dir.join("capability-map.json")).expect("read capability-map.json");
    let eng =
        fs::read_to_string(dir.join("engine-state.v1.json")).expect("read engine-state.v1.json");
    ProviderCatalog::load(&reg, &cap, Some(&eng)).expect("load catalog")
}

fn provider_config_from_entry(catalog: &ProviderCatalog, id: &str) -> ProviderConfig {
    let entry = catalog
        .get_entry(id)
        .unwrap_or_else(|| panic!("missing registry entry {id}"));
    let base_url = entry
        .base_url
        .replace("{account-id}", "acct123")
        .replace("{account_id}", "acct123")
        .replace("{gateway}", "gw1");
    let mut cfg = ProviderConfig {
        adapter: entry.adapter.clone(),
        base_url,
        auth_mode: Some(entry.auth_kind),
        single_leading_system_message: entry.single_leading_system_message,
        fold_developer_role_to_system: entry.fold_developer_role_to_system,
        openai_chat_eof_tolerance: entry.openai_chat_eof_tolerance,
        chat_completions_path: entry.chat_completions_path.clone(),
        annotate_empty_tool_outputs: entry.annotate_empty_tool_outputs,
        ..ProviderConfig::default()
    };
    if let Some(ref sh) = entry.static_headers {
        cfg.headers = Some(sh.clone());
    }
    cfg
}

fn sample_parsed(model: &str, stream: bool) -> ParsedRequest {
    let mut params = JsonObject::new();
    params.set("type", JsonValue::from("object"));
    let mut props = JsonObject::new();
    let mut city = JsonObject::new();
    city.set("type", JsonValue::from("string"));
    props.set("city", JsonValue::Object(city));
    params.set("properties", JsonValue::Object(props));

    ParsedRequest::from_client(
        model,
        None,
        Context {
            system_prompt: vec!["You are concise.".to_owned()],
            proxy_system_prompt: Vec::new(),
            messages: vec![Message::User {
                content: MessageContent::Text("Check weather in Seoul.".to_owned()),
                timestamp: 1,
            }],
            tools: vec![Tool {
                name: "get_weather".to_owned(),
                namespace: None,
                description: "Get city weather".to_owned(),
                parameters: params,
                strict: None,
                allowed_callers: None,
                freeform: false,
                tool_search: false,
                loaded_from_tool_search: false,
                cursor_structured_edit: false,
                web_search: false,
                image_generation: false,
                video_generation: false,
                advisor: false,
            }],
        },
        stream,
        RequestOptions {
            max_output_tokens: Some(1024),
            temperature: Some(0.2),
            tool_choice: Some(ToolChoice::Auto),
            ..RequestOptions::default()
        },
    )
}

#[test]
fn all_43_group_a_rows_build_valid_openai_chat_requests() {
    let catalog = load_catalog();
    assert_eq!(GROUP_A_43_ROWS.len(), 43);

    for &id in GROUP_A_43_ROWS {
        let entry = catalog
            .get_entry(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(entry.adapter, "openai-chat", "row {id} adapter");
        let cfg = provider_config_from_entry(&catalog, id);
        let model = entry
            .default_model
            .as_deref()
            .or_else(|| {
                entry
                    .models
                    .as_ref()
                    .and_then(|m| m.first())
                    .map(String::as_str)
            })
            .unwrap_or("test-model");
        let parsed = sample_parsed(model, true);
        let api_key = (entry.auth_kind != ProviderAuthKind::Local).then_some("test-key-123");

        let plan = build_openai_chat_request(
            &parsed,
            &cfg,
            &OpenAiChatWireOptions {
                provider_name: Some(id),
                api_key,
                registry_entry: Some(entry),
                catalog: Some(&catalog),
                ..OpenAiChatWireOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("row {id} failed: {e}"));

        assert_eq!(plan.method, "POST", "{id}");
        assert!(
            plan.url.ends_with("/chat/completions"),
            "{id}: {}",
            plan.url
        );
        assert_eq!(
            plan.headers.get("Content-Type").map(String::as_str),
            Some("application/json"),
            "{id}"
        );
        if entry.auth_kind == ProviderAuthKind::Local {
            assert!(plan.headers.get("Authorization").is_none(), "{id}");
        } else {
            assert_eq!(
                plan.headers.get("Authorization").map(String::as_str),
                Some("Bearer test-key-123"),
                "{id}"
            );
        }
        assert_eq!(
            plan.body.get("model").and_then(JsonValue::as_str),
            Some(model),
            "{id}"
        );
        assert_eq!(
            plan.body.get("stream").and_then(JsonValue::as_bool),
            Some(true),
            "{id}"
        );
        assert_eq!(plan.auth_retry_401, Auth401RetryPolicy::None, "{id}");
        assert_eq!(
            plan.termination,
            StreamTerminationPolicy::StrictOpenAiChat,
            "{id}"
        );

        if id == "aimlapi" {
            assert_eq!(
                plan.headers.get("X-AIMLAPI-Source").map(String::as_str),
                Some("agent/opencodex")
            );
        }
    }
}

#[test]
fn vercel_ai_gateway_routing_block_applies_only_on_canonical_host() {
    let catalog = load_catalog();
    let entry = catalog
        .get_entry("vercel-ai-gateway")
        .expect("vercel entry");
    let cfg = provider_config_from_entry(&catalog, "vercel-ai-gateway");
    let parsed = sample_parsed("openai/gpt-5", true);

    let routing = VercelGatewayRouting {
        order: Some(vec!["openai".to_owned(), "azure".to_owned()]),
        only: None,
        sort: Some(VercelGatewaySort::Ttft),
    };

    let plan = build_openai_chat_request(
        &parsed,
        &cfg,
        &OpenAiChatWireOptions {
            provider_name: Some("vercel-ai-gateway"),
            api_key: Some("vgw-key"),
            registry_entry: Some(entry),
            vercel_routing: Some(&routing),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("canonical vercel plan");
    assert!(plan.metadata.vercel_gateway_routing_applied);
    let provider_obj = plan
        .body
        .get("provider")
        .and_then(JsonValue::as_object)
        .expect("body.provider routing block");
    assert_eq!(
        provider_obj.get("sort").and_then(JsonValue::as_str),
        Some("ttft")
    );

    let mut lookalike = cfg.clone();
    lookalike.base_url = "https://ai-gateway.vercel.sh.evil.test/v1".to_owned();
    let lookalike_plan = build_openai_chat_request(
        &parsed,
        &lookalike,
        &OpenAiChatWireOptions {
            provider_name: Some("vercel-ai-gateway"),
            api_key: Some("vgw-key"),
            registry_entry: Some(entry),
            vercel_routing: Some(&routing),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("lookalike plan");
    assert!(!lookalike_plan.metadata.vercel_gateway_routing_applied);
    assert!(lookalike_plan.body.get("provider").is_none());
}

#[test]
fn synthetic_plain_openai_chat_row_works_with_zero_rust_changes() {
    let synthetic = ProviderConfig {
        adapter: "openai-chat".to_owned(),
        base_url: "https://api.synthetic-brand-new-vendor.example.test/v1".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        ..ProviderConfig::default()
    };
    let parsed = sample_parsed("brand-new-model-70b", false);

    let plan = build_openai_chat_request(
        &parsed,
        &synthetic,
        &OpenAiChatWireOptions {
            provider_name: Some("synthetic-brand-new-vendor"),
            api_key: Some("sk-synthetic-test"),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("synthetic plain row must succeed purely from data");

    assert_eq!(
        plan.url,
        "https://api.synthetic-brand-new-vendor.example.test/v1/chat/completions"
    );
    assert_eq!(
        plan.headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-synthetic-test")
    );
    assert_eq!(
        plan.body.get("model").and_then(JsonValue::as_str),
        Some("brand-new-model-70b")
    );
    assert_eq!(
        plan.body.get("stream").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(plan.body.get("stream_options").is_none());
    assert_eq!(
        plan.body
            .get("messages")
            .and_then(JsonValue::as_array)
            .map(|a| a.len()),
        Some(2)
    );
    assert_eq!(
        plan.body
            .get("tools")
            .and_then(JsonValue::as_array)
            .map(|a| a.len()),
        Some(1)
    );
}

#[test]
fn orcarouter_oauth_401_single_retry_and_nanogpt_4mib_gzip_policies() {
    let catalog = load_catalog();
    let orca_oauth_entry = catalog
        .get_entry("orcarouter-oauth")
        .expect("orcarouter-oauth");
    let orca_oauth_cfg = provider_config_from_entry(&catalog, "orcarouter-oauth");
    let parsed = sample_parsed("deepseek/deepseek-chat", true);

    let plan = build_openai_chat_request(
        &parsed,
        &orca_oauth_cfg,
        &OpenAiChatWireOptions {
            provider_name: Some("orcarouter-oauth"),
            api_key: Some("orca-durable-token"),
            registry_entry: Some(orca_oauth_entry),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("orcarouter-oauth plan");
    assert_eq!(
        plan.auth_retry_401,
        Auth401RetryPolicy::SingleRetry {
            provider_id: "orcarouter-oauth".to_owned(),
            max_retries: 1,
            durable_key_terminal: true,
            reconnect_command: Some("ocx login orcarouter-oauth".to_owned()),
        }
    );

    let key_cfg = provider_config_from_entry(&catalog, "orcarouter");
    assert_eq!(
        orcarouter_oauth_401_retry_policy(
            Some("orcarouter"),
            &key_cfg,
            catalog.get_entry("orcarouter")
        ),
        Auth401RetryPolicy::None
    );

    // NanoGPT >4 MiB gzip hook
    let nanogpt_entry = catalog.get_entry("nanogpt").expect("nanogpt");
    let nanogpt_cfg = provider_config_from_entry(&catalog, "nanogpt");

    let small_plan = build_openai_chat_request(
        &parsed,
        &nanogpt_cfg,
        &OpenAiChatWireOptions {
            provider_name: Some("nanogpt"),
            api_key: Some("nano-key"),
            registry_entry: Some(nanogpt_entry),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("small nanogpt");
    assert_eq!(small_plan.compression, CompressionDecision::None);

    let big_text = "x".repeat(4 * 1024 * 1024 + 512);
    let big_parsed = ParsedRequest::from_client(
        "gpt-5",
        None,
        Context {
            system_prompt: Vec::new(),
            proxy_system_prompt: Vec::new(),
            messages: vec![Message::User {
                content: MessageContent::Text(big_text),
                timestamp: 1,
            }],
            tools: Vec::new(),
        },
        true,
        RequestOptions::default(),
    );
    let big_plan = build_openai_chat_request(
        &big_parsed,
        &nanogpt_cfg,
        &OpenAiChatWireOptions {
            provider_name: Some("nanogpt"),
            api_key: Some("nano-key"),
            registry_entry: Some(nanogpt_entry),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("large nanogpt");
    assert_eq!(
        big_plan.compression,
        CompressionDecision::Background(CompressionCodec::Gzip)
    );

    let pre_encoded = build_openai_chat_request(
        &big_parsed,
        &nanogpt_cfg,
        &OpenAiChatWireOptions {
            provider_name: Some("nanogpt"),
            api_key: Some("nano-key"),
            registry_entry: Some(nanogpt_entry),
            has_content_encoding: true,
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("pre-encoded nanogpt");
    assert_eq!(pre_encoded.compression, CompressionDecision::None);

    let mut lookalike_nano = nanogpt_cfg.clone();
    lookalike_nano.base_url = "https://nano-gpt.com.evil.test/api/v1".to_owned();
    let lookalike_big = build_openai_chat_request(
        &big_parsed,
        &lookalike_nano,
        &OpenAiChatWireOptions {
            provider_name: Some("nanogpt"),
            api_key: Some("nano-key"),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("lookalike nanogpt");
    assert_eq!(lookalike_big.compression, CompressionDecision::None);
}

#[test]
fn openai_chat_validation_and_stream_and_response_decoding() {
    let key_cfg = ProviderConfig {
        adapter: "openai-chat".to_owned(),
        base_url: "https://api.groq.com/openai/v1".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        ..ProviderConfig::default()
    };
    let parsed = sample_parsed("llama-3.3-70b-versatile", true);

    let missing_err =
        build_openai_chat_request(&parsed, &key_cfg, &OpenAiChatWireOptions::default())
            .expect_err("missing key must fail closed");
    assert_eq!(missing_err.kind, WireErrorKind::MissingCredential);

    let placeholder_err = openai_chat_completions_url("https://api.example.test/{tenant}/v1", None)
        .expect_err("placeholder must fail closed");
    assert_eq!(
        placeholder_err.kind,
        WireErrorKind::UnresolvedUrlPlaceholder
    );

    assert_eq!(
        openai_chat_completions_url("https://api.groq.com/openai/v1/chat/completions/", None)
            .expect("dedup endpoint"),
        "https://api.groq.com/openai/v1/chat/completions"
    );

    // Streaming SSE decode with reasoning, text, tool call, and usage.
    let mut decoder = OpenAiChatStreamDecoder::new(&key_cfg, "llama-3.3-70b-versatile");
    let sse = concat!(
        "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"think...\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"Hello \"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"city\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"Seoul\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":25,\"prompt_tokens_details\":{\"cached_tokens\":40},\"completion_tokens_details\":{\"reasoning_tokens\":10}}}\n\n",
        "data: [DONE]\n\n"
    );
    let mut events = decoder.push(sse);
    events.extend(decoder.finish());

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::ReasoningRawDelta { text } if text == "think..."))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::TextDelta { text, .. } if text == "Hello "))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AdapterEvent::ToolCallStart { id, name, .. } if id == "call_1" && name == "get_weather"
    )));
    let tool_args: String = events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::ToolCallDelta { arguments } => Some(arguments.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_args, "{\"city\":\"Seoul\"}");
    let done_usage = events.iter().find_map(|e| match e {
        AdapterEvent::Done { usage, .. } => usage.clone(),
        _ => None,
    });
    let usage = done_usage.expect("Done event with usage");
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.output_tokens, 25);
    assert_eq!(usage.cached_input_tokens, Some(40));
    assert_eq!(usage.reasoning_output_tokens, Some(10));

    // Non-streaming JSON decode
    let body = r#"{"choices":[{"message":{"content":"Hi","tool_calls":[{"id":"c1","type":"function","function":{"name":"get_weather","arguments":"{}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":12,"completion_tokens":4}}"#;
    let non_stream = decode_openai_chat_response(&key_cfg, "llama-3.3-70b-versatile", body);
    assert!(
        non_stream
            .iter()
            .any(|e| matches!(e, AdapterEvent::TextDelta { text, .. } if text == "Hi"))
    );
    assert!(
        non_stream
            .iter()
            .any(|e| matches!(e, AdapterEvent::ToolCallStart { id, .. } if id == "c1"))
    );

    // Tool result ordering & empty tool output annotation
    let mut tool_req = sample_parsed("deepseek-chat", false);
    tool_req.context.messages.push(Message::Assistant {
        content: vec![AssistantPart::ToolCall(ToolCall {
            id: "call_empty".to_owned(),
            name: "run_cmd".to_owned(),
            namespace: None,
            arguments: JsonObject::new(),
            custom_wire_name: None,
            thought_signature: None,
            provider_metadata: None,
        })],
        phase: None,
        model: None,
        timestamp: 2,
        kiro_redacted_reasoning: None,
    });
    tool_req.context.messages.push(Message::ToolResult {
        tool_call_id: "call_empty".to_owned(),
        tool_name: "run_cmd".to_owned(),
        tool_namespace: None,
        content: MessageContent::Text(String::new()),
        contains_encrypted_content: false,
        is_error: false,
        timestamp: 3,
    });
    let mut annotate_cfg = key_cfg;
    annotate_cfg.annotate_empty_tool_outputs = Some(true);
    let plan = build_openai_chat_request(
        &tool_req,
        &annotate_cfg,
        &OpenAiChatWireOptions {
            api_key: Some("k"),
            cached_reasoning_by_call_id: Some(&HashMap::new()),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("tool result plan");
    let serialized = JsonDoc::parse_str(&plan.body_json).expect("valid json");
    let msgs = serialized
        .get("messages")
        .and_then(JsonValue::as_array)
        .expect("messages");
    let tool_msg = msgs
        .iter()
        .find(|m| {
            m.as_object()
                .and_then(|o| o.get("role"))
                .and_then(JsonValue::as_str)
                == Some("tool")
        })
        .expect("tool message");
    assert!(
        tool_msg
            .as_object()
            .and_then(|o| o.get("content"))
            .and_then(JsonValue::as_str)
            .is_some_and(|s| !s.is_empty())
    );
}
