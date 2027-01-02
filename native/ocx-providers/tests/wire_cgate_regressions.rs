#![forbid(unsafe_code)]

use ocx_providers::definition::{ProviderAuthKind, ProviderConfig};
use ocx_providers::wire::WireErrorKind;
use ocx_providers::wire::anthropic::{
    AnthropicStreamDecoder, AnthropicWireOptions, build_anthropic_request,
    is_likely_real_anthropic_thinking_signature, normalize_anthropic_input_schema,
    resolve_anthropic_messages_url, tools_to_anthropic_format,
};
use ocx_providers::wire::openai_chat::{
    OpenAiChatStreamDecoder, OpenAiChatWireOptions, build_openai_chat_request,
    decode_openai_chat_response,
};
use ocx_providers::wire::openai_responses::{
    OpenAiResponsesStreamDecoder, OpenAiResponsesWireOptions, build_azure_responses_url,
    build_openai_responses_request,
};
use ocx_wire::ir::request::{Context, Message, MessageContent, RequestOptions, Tool};
use ocx_wire::{AdapterEvent, JsonDoc, JsonObject, JsonValue, ParsedRequest};

#[test]
fn p0_utf8_anthropic_url_and_p1_azure_url_validation() {
    // P0-1: non-ASCII URL must never panic on char boundary in strip_trailing_ci
    assert_eq!(
        resolve_anthropic_messages_url("https://example.com/éé").expect("utf8 url"),
        "https://example.com/éé/v1/messages"
    );
    assert_eq!(
        resolve_anthropic_messages_url("https://example.com/éé/V1").expect("utf8 + /V1"),
        "https://example.com/éé/v1/messages"
    );

    // P1-4: api_version placeholder and deployment path traversal fail closed
    assert_eq!(
        build_azure_responses_url(
            "https://myres.openai.azure.com/openai",
            None,
            None,
            Some("{api-version}"),
        )
        .expect_err("placeholder api-version")
        .kind,
        WireErrorKind::UnresolvedUrlPlaceholder
    );
    for bad_dep in ["../evil", "a/b", "dep?x=1", "dep#frag", ".."] {
        assert_eq!(
            build_azure_responses_url(
                "https://myres.openai.azure.com/openai",
                None,
                Some(bad_dep),
                None,
            )
            .expect_err(bad_dep)
            .kind,
            WireErrorKind::InvalidBaseUrl
        );
    }
}

#[test]
fn p1_openai_chat_fail_closed_decoding_tool_dedup_and_bounds() {
    let cfg = ProviderConfig {
        adapter: "openai-chat".to_owned(),
        base_url: "https://api.mistral.ai/v1".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        reasoning_details_models: Some(vec!["r-model".to_owned()]),
        ..ProviderConfig::default()
    };

    // Malformed SSE JSON frame fails closed
    let mut dec = OpenAiChatStreamDecoder::new(&cfg, "r-model");
    let evs = dec.push("data: {not json\n\n");
    assert!(evs.iter().any(|e| matches!(
        e,
        AdapterEvent::Error { message, .. } if message.contains("malformed upstream SSE data frame")
    )));

    // Duplicate function.name across chunks keeps first non-empty name & does not concatenate
    let mut dec2 = OpenAiChatStreamDecoder::new(&cfg, "r-model");
    let mut evs2 = dec2.push(concat!(
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"{\\\"c\\\":\"}}]}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_override\",\"function\":{\"name\":\"get_weather\",\"arguments\":\"\\\"a\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n"
    ));
    evs2.extend(dec2.finish());
    assert!(evs2.iter().any(|e| matches!(
        e,
        AdapterEvent::ToolCallStart { id, name, .. } if id == "call_1" && name == "get_weather"
    )));

    // reasoning_details gated off for models not in reasoning_details_models
    let mut dec_ungated = OpenAiChatStreamDecoder::new(&cfg, "other-model");
    let evs_u = dec_ungated.push(
        "data: {\"choices\":[{\"delta\":{\"reasoning_details\":[{\"id\":\"r1\",\"text\":\"hidden\"}]}}]}\n\n",
    );
    assert!(
        !evs_u
            .iter()
            .any(|e| matches!(e, AdapterEvent::ReasoningRawDelta { .. }))
    );

    // Unsupported Mistral content block fails closed with 502
    let mut dec_m = OpenAiChatStreamDecoder::new(&cfg, "mistral-large");
    let evs_m = dec_m
        .push("data: {\"choices\":[{\"delta\":{\"content\":[{\"type\":\"mystery_block\"}]}}]}\n\n");
    assert!(evs_m.iter().any(|e| matches!(
        e,
        AdapterEvent::Error { status: Some(502), message, .. } if message.contains("unsupported Mistral content block")
    )));

    // Non-streaming fail-closed: empty choices, blank tool name, success=false, Bearer redaction
    assert!(
        decode_openai_chat_response(&cfg, "m", r#"{"choices":[]}"#)
            .iter()
            .any(|e| matches!(e, AdapterEvent::Error { .. }))
    );
    assert!(
        decode_openai_chat_response(
            &cfg,
            "m",
            r#"{"choices":[{"message":{"tool_calls":[{"id":"c1","function":{"name":"   ","arguments":"{}"}}]}}]}"#,
        )
        .iter()
        .any(|e| matches!(e, AdapterEvent::Error { .. }))
    );
    let bearer_err = decode_openai_chat_response(
        &cfg,
        "m",
        r#"{"success":false,"message":"Rejected Bearer eyJsecretToken999 upstream"}"#,
    );
    assert!(bearer_err.iter().any(|e| matches!(
        e,
        AdapterEvent::Error { message, .. }
            if message.contains("[REDACTED]") && !message.contains("eyJsecretToken999")
    )));
}

#[test]
fn p1_responses_interleaved_batch_reordering_shell_call_and_buffer_caps() {
    let cfg = ProviderConfig {
        adapter: "openai-responses".to_owned(),
        base_url: "https://api.z.ai/api/v1".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        stateless_responses: Some(true),
        requires_adjacent_responses_tool_results: Some(true),
        requires_paired_responses_tool_results: Some(true),
        ..ProviderConfig::default()
    };
    let raw = r#"{
        "model":"glm-4.7",
        "stream":true,
        "input":[
            {"type":"function_call","call_id":"call_a","name":"read","arguments":"{}"},
            {"type":"function_call","call_id":"call_b","name":"write","arguments":"{}"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"interleaved"}]},
            {"type":"function_call_output","call_id":"call_a","output":"ok"}
        ]
    }"#;
    let mut req = ParsedRequest::from_client(
        "glm-4.7",
        None,
        Context::default(),
        true,
        RequestOptions::default(),
    );
    req.facts_mut().ingress.raw_body = Some(JsonDoc::parse_str(raw).expect("raw"));
    let plan = build_openai_responses_request(
        &req,
        &cfg,
        &OpenAiResponsesWireOptions {
            api_key: Some("k"),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("plan");
    let input = plan
        .body
        .get("input")
        .and_then(JsonValue::as_array)
        .expect("input");
    let order: Vec<String> = input
        .iter()
        .map(|item| {
            let o = item.as_object().expect("obj");
            let ty = o.get("type").and_then(JsonValue::as_str).unwrap_or("");
            let id = o.get("call_id").and_then(JsonValue::as_str).unwrap_or("");
            format!("{ty}:{id}")
        })
        .collect();
    assert_eq!(
        order,
        vec![
            "function_call:call_a",
            "function_call:call_b",
            "function_call_output:call_a",
            "function_call_output:call_b",
            "message:",
        ]
    );

    // Phase-inferred buffered text cap fails closed on >4 MiB
    let mut rdec = OpenAiResponsesStreamDecoder::new(None, true);
    let big_delta = "a".repeat(2 * 1024 * 1024 + 64);
    let frame = format!(
        "event: response.output_text.delta\ndata: {{\"type\":\"response.output_text.delta\",\"delta\":\"{big_delta}\"}}\n\n"
    );
    let _ = rdec.push(&frame);
    let evs = rdec.push(&frame);
    assert!(evs.iter().any(|e| matches!(
        e,
        AdapterEvent::Error { code: Some(c), .. } if c == "translation_buffer_limit"
    )));
}

#[test]
fn p1_anthropic_signature_denylist_sse_events_schema_cycles_and_identity() {
    // P1-5: item-ID prefixes rejected
    for denied in [
        "rs_0123456789abcdef",
        "fc_0123456789abcdef",
        "call-0123456789abcdef",
        "tool_0123456789abcdef",
        "RS_0123456789ABCDEF",
    ] {
        assert!(
            !is_likely_real_anthropic_thinking_signature(Some(denied)),
            "{denied} must be rejected"
        );
    }

    // P1-5: SSE `event: ping`, `event: message_stop`, and `thinking` content_block_start
    let cfg = ProviderConfig {
        adapter: "anthropic".to_owned(),
        base_url: "https://api.anthropic.com".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        ..ProviderConfig::default()
    };
    let mut dec = AnthropicStreamDecoder::new(&cfg, false);
    let mut evs = dec.push(concat!(
        "event: ping\ndata: {}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"init\"}}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":2}}\n\n",
        "event: message_stop\ndata: {}\n\n"
    ));
    evs.extend(dec.finish());
    assert!(
        evs.iter()
            .any(|e| matches!(e, AdapterEvent::Heartbeat { .. }))
    );
    assert!(
        evs.iter()
            .any(|e| matches!(e, AdapterEvent::ThinkingDelta { thinking } if thinking == "init"))
    );
    assert!(evs.iter().any(|e| matches!(e, AdapterEvent::Done { .. })));

    // P1-5: Cyclic $ref breaks cleanly & sibling merging + RFC 6901 array index lookup
    let cyclic = JsonDoc::parse_str(
        r##"{
            "$defs": {
                "Node": {
                    "type": "object",
                    "properties": {"a": {"type": "string"}},
                    "required": ["a"],
                    "anyOf": [{"$ref": "#/$defs/Node"}]
                }
            },
            "$ref": "#/$defs/Node",
            "properties": {"b": {"type": "number"}},
            "required": ["b"]
        }"##,
    )
    .expect("cyclic");
    let normalized =
        normalize_anthropic_input_schema(cyclic.root().as_object().expect("obj")).expect("ok");
    let props = normalized
        .get("properties")
        .and_then(JsonValue::as_object)
        .expect("props");
    assert!(props.contains_key("a"));
    assert!(props.contains_key("b"));

    // Shared 1 MiB catalog byte budget across multiple tools fails closed
    let filler = "x".repeat(300_000);
    let big_schema_doc = JsonDoc::parse_str(&format!(
        r##"{{"$defs":{{"Big":{{"type":"object","description":"{filler}","properties":{{"x":{{"type":"string"}}}}}}}},"$ref":"#/$defs/Big"}}"##
    ))
    .expect("big");
    let big_obj = big_schema_doc.root().as_object().expect("obj").clone();
    let tools: Vec<Tool> = (0..4)
        .map(|i| Tool {
            name: format!("tool_{i}"),
            description: "d".to_owned(),
            parameters: big_obj.clone(),
            strict: None,
            allowed_callers: None,
            namespace: None,
            freeform: false,
            tool_search: false,
            loaded_from_tool_search: false,
            cursor_structured_edit: false,
            web_search: false,
            image_generation: false,
            video_generation: false,
            advisor: false,
        })
        .collect();
    let budget_req = ParsedRequest::from_client(
        "claude-sonnet-4-5",
        None,
        Context {
            system_prompt: Vec::new(),
            proxy_system_prompt: Vec::new(),
            messages: Vec::new(),
            tools,
        },
        true,
        RequestOptions::default(),
    );
    assert_eq!(
        tools_to_anthropic_format(&budget_req, &cfg)
            .expect_err("shared 1 MiB budget must fail closed")
            .kind,
        WireErrorKind::BudgetExceeded
    );

    // P1-6: identifyRoutedModel rewrites Codex GPT-5 identity in both OpenAI-Chat and Anthropic
    let id_req = ParsedRequest::from_client(
        "claude-sonnet-4-5",
        None,
        Context {
            system_prompt: vec!["You are Codex, a coding agent based on GPT-5.".to_owned()],
            proxy_system_prompt: Vec::new(),
            messages: vec![Message::User {
                content: MessageContent::Text("hi".to_owned()),
                timestamp: 1,
            }],
            tools: Vec::new(),
        },
        false,
        RequestOptions::default(),
    );
    let anth_plan = build_anthropic_request(
        &id_req,
        &cfg,
        &AnthropicWireOptions {
            api_key: Some("k"),
            ..AnthropicWireOptions::default()
        },
    )
    .expect("anth");
    let sys_text = anth_plan
        .body
        .get("system")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("text"))
        .and_then(JsonValue::as_str)
        .expect("sys text");
    assert!(sys_text.contains("powered by the claude-sonnet-4-5"));
    assert!(!sys_text.contains("based on GPT-5"));

    let chat_cfg = ProviderConfig {
        adapter: "openai-chat".to_owned(),
        base_url: "https://api.groq.com/openai/v1".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        ..ProviderConfig::default()
    };
    let chat_plan = build_openai_chat_request(
        &id_req,
        &chat_cfg,
        &OpenAiChatWireOptions {
            api_key: Some("k"),
            ..OpenAiChatWireOptions::default()
        },
    )
    .expect("chat");
    let chat_sys = chat_plan
        .body
        .get("messages")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("content"))
        .and_then(JsonValue::as_str)
        .expect("chat sys");
    assert!(chat_sys.contains("powered by the claude-sonnet-4-5"));
    assert!(!chat_sys.contains("based on GPT-5"));
    let _ = JsonObject::new();
}
