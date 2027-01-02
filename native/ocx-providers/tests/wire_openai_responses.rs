#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;

use ocx_providers::definition::{ProviderAuthKind, ProviderConfig, ResponsesTerminalRepairPolicy};
use ocx_providers::quirks::destination::StreamTerminationPolicy;
use ocx_providers::state::ProviderCatalog;
use ocx_providers::wire::WireErrorKind;
use ocx_providers::wire::openai_responses::{
    OMLX_STEPPED_EFFORTS, OpenAiResponsesStreamDecoder, OpenAiResponsesWireOptions,
    build_azure_openai_request, build_azure_responses_url, build_openai_responses_request,
    decode_openai_responses_body, map_stepped_reasoning_effort,
};
use ocx_wire::ir::request::{Context, Message, MessageContent, RequestOptions};
use ocx_wire::{AdapterEvent, JsonDoc, JsonValue, ParsedRequest};

const GROUP_C1_8_ROWS: &[&str] = &[
    "openai-apikey",
    "meta-model",
    "omlx",
    "zai",
    "zhipu-bigmodel-responses",
    "volcengine-coding-plan",
    "volcengine-agent-plan",
    "subq",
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
        .replace("{resource}", "my-azure-res")
        .replace("{deployment}", "gpt-5-dep");
    let mut cfg = ProviderConfig {
        adapter: entry.adapter.clone(),
        base_url,
        auth_mode: Some(entry.auth_kind),
        responses_path: entry.responses_path.clone(),
        stateless_responses: entry.stateless_responses,
        requires_adjacent_responses_tool_results: entry.requires_adjacent_responses_tool_results,
        requires_paired_responses_tool_results: entry.requires_paired_responses_tool_results,
        drop_responses_reasoning_items: entry.drop_responses_reasoning_items,
        preserve_responses_reasoning_content: entry.preserve_responses_reasoning_content,
        annotate_empty_tool_outputs: entry.annotate_empty_tool_outputs,
        reasoning_efforts: entry.reasoning_efforts.clone(),
        model_reasoning_efforts: entry.model_reasoning_efforts.clone(),
        supports_service_tier: entry.supports_service_tier,
        model_capabilities: entry.model_capabilities.clone(),
        ..ProviderConfig::default()
    };
    if let Some(ref sh) = entry.static_headers {
        cfg.headers = Some(sh.clone());
    }
    cfg
}

fn parsed_with_raw_body(model: &str, raw_json: &str) -> ParsedRequest {
    let mut req = ParsedRequest::from_client(
        model,
        None,
        Context {
            system_prompt: Vec::new(),
            proxy_system_prompt: Vec::new(),
            messages: vec![Message::User {
                content: MessageContent::Text("hi".to_owned()),
                timestamp: 1,
            }],
            tools: Vec::new(),
        },
        true,
        RequestOptions::default(),
    );
    req.facts_mut().ingress.raw_body = Some(JsonDoc::parse_str(raw_json).expect("raw body"));
    req
}

#[test]
fn all_8_group_c1_rows_and_azure_build_valid_responses_requests() {
    let catalog = load_catalog();
    assert_eq!(GROUP_C1_8_ROWS.len(), 8);

    for &id in GROUP_C1_8_ROWS {
        let entry = catalog
            .get_entry(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        assert_eq!(entry.adapter, "openai-responses", "{id}");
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
            .unwrap_or("gpt-5");
        let raw = format!(
            r#"{{"model":"{model}","stream":true,"store":true,"previous_response_id":"resp_prev","input":[{{"type":"message","role":"user","content":[{{"type":"input_text","text":"hello"}}]}}]}}"#
        );
        let parsed = parsed_with_raw_body(model, &raw);
        let api_key = (entry.auth_kind != ProviderAuthKind::Local).then_some("resp-key-123");

        let plan = build_openai_responses_request(
            &parsed,
            &cfg,
            &OpenAiResponsesWireOptions {
                provider_name: Some(id),
                api_key,
                registry_entry: Some(entry),
                message_phase_inference: id == "omlx",
                ..OpenAiResponsesWireOptions::default()
            },
        )
        .unwrap_or_else(|e| panic!("row {id} failed: {e}"));

        assert_eq!(plan.method, "POST", "{id}");
        assert!(plan.url.ends_with("/responses"), "{id}: {}", plan.url);
        if entry.auth_kind == ProviderAuthKind::Local {
            assert!(plan.headers.get("Authorization").is_none(), "{id}");
        } else {
            assert_eq!(
                plan.headers.get("Authorization").map(String::as_str),
                Some("Bearer resp-key-123"),
                "{id}"
            );
        }
        if entry.stateless_responses == Some(true) {
            assert_eq!(
                plan.body.get("store").and_then(JsonValue::as_bool),
                Some(false),
                "{id} must pin store:false"
            );
            assert!(
                plan.body.get("previous_response_id").is_none(),
                "{id} must strip previous_response_id"
            );
        }
        if id == "omlx" {
            assert!(plan.metadata.message_phase_inference);
        }
    }

    // Group E azure-openai
    let azure_entry = catalog.get_entry("azure-openai").expect("azure-openai");
    let azure_cfg = provider_config_from_entry(&catalog, "azure-openai");
    let parsed = parsed_with_raw_body(
        "gpt-5",
        r#"{"model":"gpt-5","stream":true,"max_output_tokens":32,"include":["output.encrypted_content"],"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}]}"#,
    );
    let plan = build_openai_responses_request(
        &parsed,
        &azure_cfg,
        &OpenAiResponsesWireOptions {
            provider_name: Some("azure-openai"),
            api_key: Some("az-secret"),
            registry_entry: Some(azure_entry),
            min_max_output_tokens: Some(128),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("azure plan");
    assert_eq!(
        plan.url,
        "https://my-azure-res.openai.azure.com/openai/v1/responses"
    );
    assert_eq!(
        plan.headers.get("api-key").map(String::as_str),
        Some("az-secret")
    );
    assert!(plan.headers.get("Authorization").is_none());
    assert_eq!(
        plan.body
            .get("max_output_tokens")
            .and_then(JsonValue::as_f64),
        Some(128.0)
    );
    assert!(
        plan.body.get("include").is_none(),
        "azure strips output.encrypted_content include"
    );
}

#[test]
fn stateless_adjacency_pairing_and_reasoning_strip_vs_preserve() {
    let catalog = load_catalog();

    // 1. Adjacency + repeated call_id merging + paired missing output synthesis
    let mut strict_cfg = provider_config_from_entry(&catalog, "zai");
    strict_cfg.stateless_responses = Some(true);
    strict_cfg.requires_adjacent_responses_tool_results = Some(true);
    strict_cfg.requires_paired_responses_tool_results = Some(true);
    strict_cfg.preserve_responses_reasoning_content = Some(true);

    let raw = r#"{
        "model":"glm-4.7",
        "stream":true,
        "store":true,
        "conversation":"conv_1",
        "background":true,
        "metadata":{"k":"v"},
        "input":[
            {"type":"function_call","call_id":"call_a","name":"read","arguments":"{}"},
            {"type":"function_call","call_id":"call_b","name":"write","arguments":"{}"},
            {"type":"message","role":"user","content":[{"type":"input_text","text":"interleaved"}]},
            {"type":"function_call_output","call_id":"call_a","output":"part1"},
            {"type":"function_call_output","call_id":"call_a","output":"part2"},
            {"type":"function_call_output","call_id":"orphan_id","output":"stale"}
        ]
    }"#;
    let parsed = parsed_with_raw_body("glm-4.7", raw);
    let plan = build_openai_responses_request(
        &parsed,
        &strict_cfg,
        &OpenAiResponsesWireOptions {
            provider_name: Some("zai"),
            api_key: Some("zai-key"),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("strict stateless plan");

    assert_eq!(
        plan.body.get("store").and_then(JsonValue::as_bool),
        Some(false)
    );
    assert!(plan.body.get("conversation").is_none());
    assert!(plan.body.get("background").is_none());
    assert!(plan.body.get("metadata").is_none());
    let input = plan
        .body
        .get("input")
        .and_then(JsonValue::as_array)
        .expect("input");
    // Orphan removed, call_b missing output synthesized, call_a repeated outputs merged and placed adjacent,
    // and bare tool-call turn backfilled with plaintext reasoning_text item.
    assert!(
        !input.iter().any(|i| i
            .as_object()
            .and_then(|o| o.get("call_id"))
            .and_then(JsonValue::as_str)
            == Some("orphan_id")),
        "orphaned output must be removed"
    );
    let call_a_outputs: Vec<&JsonValue> = input
        .iter()
        .filter(|i| {
            i.as_object()
                .and_then(|o| o.get("type"))
                .and_then(JsonValue::as_str)
                == Some("function_call_output")
                && i.as_object()
                    .and_then(|o| o.get("call_id"))
                    .and_then(JsonValue::as_str)
                    == Some("call_a")
        })
        .collect();
    assert_eq!(
        call_a_outputs.len(),
        1,
        "repeated outputs for call_a merged"
    );
    assert!(
        input.iter().any(|i| {
            i.as_object()
                .and_then(|o| o.get("type"))
                .and_then(JsonValue::as_str)
                == Some("function_call_output")
                && i.as_object()
                    .and_then(|o| o.get("call_id"))
                    .and_then(JsonValue::as_str)
                    == Some("call_b")
        }),
        "missing call_b output synthesized"
    );
    assert!(
        input.iter().any(|i| i
            .as_object()
            .and_then(|o| o.get("type"))
            .and_then(JsonValue::as_str)
            == Some("reasoning")),
        "plaintext-required bare tool turn receives reasoning backfill"
    );

    // 2. Reasoning strip (volcengine-coding-plan drops reasoning items) vs preserve
    let volc_cfg = provider_config_from_entry(&catalog, "volcengine-coding-plan");
    let with_reasoning = parsed_with_raw_body(
        "doubao-seed-code",
        r#"{"model":"doubao-seed-code","stream":true,"input":[{"type":"reasoning","id":"rs_1","status":"completed","summary":[],"content":[{"type":"reasoning_text","text":"secret thought"}],"encrypted_content":"ocxr1:abc"},{"type":"message","role":"user","content":[{"type":"input_text","text":"go"}]}]}"#,
    );
    let volc_plan = build_openai_responses_request(
        &with_reasoning,
        &volc_cfg,
        &OpenAiResponsesWireOptions {
            provider_name: Some("volcengine-coding-plan"),
            api_key: Some("volc-key"),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("volcengine plan");
    let volc_input = volc_plan
        .body
        .get("input")
        .and_then(JsonValue::as_array)
        .expect("input");
    if volc_cfg.drop_responses_reasoning_items == Some(true) {
        assert!(!volc_input.iter().any(|i| {
            i.as_object()
                .and_then(|o| o.get("type"))
                .and_then(JsonValue::as_str)
                == Some("reasoning")
        }));
    }

    // OpenAI key row strips ocxr1 envelope, output status, and blanks raw reasoning_text by default
    let openai_cfg = provider_config_from_entry(&catalog, "openai-apikey");
    let openai_plan = build_openai_responses_request(
        &with_reasoning,
        &openai_cfg,
        &OpenAiResponsesWireOptions {
            provider_name: Some("openai-apikey"),
            api_key: Some("sk-openai"),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("openai plan");
    let r_item = openai_plan
        .body
        .get("input")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .expect("reasoning item");
    assert!(
        r_item.get("encrypted_content").is_none(),
        "ocxr1 envelope stripped"
    );
    assert!(
        r_item.get("status").is_none(),
        "output-only status stripped"
    );
    assert_eq!(
        r_item
            .get("content")
            .and_then(JsonValue::as_array)
            .map(|a| a.len()),
        Some(0),
        "raw reasoning_text blanked when preserve_responses_reasoning_content is false"
    );

    // Explicit preserve_responses_reasoning_content keeps reasoning_text
    let mut preserve_cfg = openai_cfg;
    preserve_cfg.preserve_responses_reasoning_content = Some(true);
    let preserve_plan = build_openai_responses_request(
        &with_reasoning,
        &preserve_cfg,
        &OpenAiResponsesWireOptions {
            provider_name: Some("openai-apikey"),
            api_key: Some("sk-openai"),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("preserve plan");
    let pr_item = preserve_plan
        .body
        .get("input")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .expect("preserved reasoning item");
    assert_eq!(
        pr_item
            .get("content")
            .and_then(JsonValue::as_array)
            .map(|a| a.len()),
        Some(1)
    );
}

#[test]
fn omlx_stepped_reasoning_and_azure_deployment_url_and_guardrails() {
    let catalog = load_catalog();
    let omlx_cfg = provider_config_from_entry(&catalog, "omlx");
    assert_eq!(
        map_stepped_reasoning_effort("xhigh", &["low", "medium", "high"]).as_deref(),
        Some("high")
    );
    assert_eq!(
        map_stepped_reasoning_effort("minimal", &["low", "high"]).as_deref(),
        Some("low")
    );
    assert_eq!(
        map_stepped_reasoning_effort("medium", OMLX_STEPPED_EFFORTS).as_deref(),
        Some("medium")
    );

    let raw = r#"{"model":"qwen-local","stream":true,"reasoning":{"effort":"xhigh","summary":"none","enabled":true},"input":[{"type":"message","role":"user","content":[{"type":"input_text","text":"solve"}]}]}"#;
    let parsed = parsed_with_raw_body("qwen-local", raw);
    let plan = build_openai_responses_request(
        &parsed,
        &omlx_cfg,
        &OpenAiResponsesWireOptions {
            provider_name: Some("omlx"),
            stepped_reasoning_efforts: Some(&["low", "medium", "high"]),
            message_phase_inference: true,
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("omlx plan");
    assert!(plan.metadata.message_phase_inference);
    let reasoning = plan
        .body
        .get("reasoning")
        .and_then(JsonValue::as_object)
        .expect("reasoning");
    assert_eq!(
        reasoning.get("effort").and_then(JsonValue::as_str),
        Some("high")
    );
    assert!(reasoning.get("summary").is_none(), "summary:none stripped");
    assert!(
        reasoning.get("enabled").is_none(),
        "internal reasoning.enabled stripped"
    );

    // Azure deployment + api-version URL & fail-closed checks
    assert_eq!(
        build_azure_responses_url(
            "https://myres.openai.azure.com/openai",
            None,
            Some("gpt-5-prod"),
            Some("2025-04-01-preview"),
        )
        .expect("azure deployment url"),
        "https://myres.openai.azure.com/openai/deployments/gpt-5-prod/responses?api-version=2025-04-01-preview"
    );
    assert_eq!(
        build_azure_responses_url(
            "https://myres.openai.azure.com/openai/responses",
            None,
            Some("gpt-5-prod"),
            None,
        )
        .expect("azure strips trailing /responses"),
        "https://myres.openai.azure.com/openai/deployments/gpt-5-prod/responses"
    );
    assert_eq!(
        build_azure_responses_url(
            "https://{resource}.openai.azure.com/openai",
            None,
            None,
            None
        )
        .expect_err("placeholder")
        .kind,
        WireErrorKind::UnresolvedUrlPlaceholder
    );
    assert_eq!(
        build_azure_responses_url("https://myres.openai.azure.com/openai}", None, None, None)
            .expect_err("stray brace")
            .kind,
        WireErrorKind::UnresolvedUrlPlaceholder
    );

    let forward_azure = ProviderConfig {
        adapter: "azure-openai".to_owned(),
        base_url: "https://myres.openai.azure.com/openai".to_owned(),
        auth_mode: Some(ProviderAuthKind::Forward),
        ..ProviderConfig::default()
    };
    assert_eq!(
        build_azure_openai_request(
            &parsed,
            &forward_azure,
            &OpenAiResponsesWireOptions {
                api_key: Some("k"),
                ..OpenAiResponsesWireOptions::default()
            }
        )
        .expect_err("forward unsupported")
        .kind,
        WireErrorKind::UnsupportedAuthMode
    );
}

#[test]
fn responses_terminal_normalization_and_stream_decoding() {
    let mut decoder = OpenAiResponsesStreamDecoder::new(
        Some(ResponsesTerminalRepairPolicy { grace_ms: 500 }),
        false,
    );
    let sse = concat!(
        "event: response.created\n",
        "data: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_1\"}}\n\n",
        "event: response.output_item.added\n",
        "data: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"content\":[]}}\n\n",
        "event: response.output_text.delta\n",
        "data: {\"type\":\"response.output_text.delta\",\"item_id\":\"msg_1\",\"output_index\":0,\"content_index\":0,\"delta\":\"hello world\"}\n\n",
        "event: response.output_item.done\n",
        "data: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"id\":\"msg_1\",\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"hello world\"}]}}\n\n"
    );
    let mut events = decoder.push(sse);
    assert!(decoder.is_output_graph_complete());
    // Upstream EOF without response.completed repairs cleanly when grace window elapses
    events.extend(decoder.finish(600));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::TextDelta { text, .. } if text == "hello world"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::Done { .. }))
    );

    // Strict mode (no terminal repair) fails closed on missing terminal event
    let mut strict_decoder = OpenAiResponsesStreamDecoder::new(None, false);
    let mut strict_events = strict_decoder.push(sse);
    strict_events.extend(strict_decoder.finish(0));
    assert!(
        strict_events
            .iter()
            .any(|e| matches!(e, AdapterEvent::Error { .. }))
    );

    // Non-streaming response decode with usage
    let body = r#"{"id":"resp_2","status":"completed","output":[{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]}],"usage":{"input_tokens":50,"output_tokens":10,"input_tokens_details":{"cached_tokens":20},"output_tokens_details":{"reasoning_tokens":3}}}"#;
    let decoded = decode_openai_responses_body(body);
    assert!(
        decoded
            .iter()
            .any(|e| matches!(e, AdapterEvent::TextDelta { text, .. } if text == "done"))
    );
    let usage = decoded
        .iter()
        .find_map(|e| match e {
            AdapterEvent::Done { usage, .. } => usage.clone(),
            _ => None,
        })
        .expect("usage");
    assert_eq!(usage.input_tokens, 50);
    assert_eq!(usage.output_tokens, 10);
    assert_eq!(usage.cached_input_tokens, Some(20));
    assert_eq!(usage.reasoning_output_tokens, Some(3));

    // Confirm termination policy reflects configured terminal repair
    let cfg = ProviderConfig {
        adapter: "openai-responses".to_owned(),
        base_url: "https://api.openai.com/v1".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        ..ProviderConfig::default()
    };
    let parsed = parsed_with_raw_body("gpt-5", r#"{"model":"gpt-5","stream":true,"input":[]}"#);
    let plan = build_openai_responses_request(
        &parsed,
        &cfg,
        &OpenAiResponsesWireOptions {
            api_key: Some("sk-1"),
            terminal_repair: Some(ResponsesTerminalRepairPolicy { grace_ms: 1500 }),
            ..OpenAiResponsesWireOptions::default()
        },
    )
    .expect("plan");
    assert_eq!(
        plan.termination,
        StreamTerminationPolicy::ResponsesTerminalRepair { grace_ms: 1500 }
    );
}
