#![forbid(unsafe_code)]

use std::fs;
use std::path::PathBuf;

use ocx_providers::definition::{ProviderAuthKind, ProviderConfig};
use ocx_providers::ordered_map::OrderedMap;
use ocx_providers::state::ProviderCatalog;
use ocx_providers::wire::WireErrorKind;
use ocx_providers::wire::anthropic::{
    ANTHROPIC_API_VERSION, ANTHROPIC_FAST_MODE_BETA, ANTHROPIC_PROGRESS_UPDATES_BETA,
    ANTHROPIC_SDK_USER_AGENT, AnthropicCacheRetention, AnthropicStreamDecoder,
    AnthropicWireOptions, COMPAT_TOOL_PREFIX, ImageConstraintViolation, ImageFormat,
    MAX_IMAGE_BASE64_LENGTH, PendingAnthropicUsage, build_anthropic_request,
    count_explicit_breakpoints, decode_anthropic_response, enforce_anthropic_image_limits,
    enforce_cache_control_limit, is_likely_real_anthropic_thinking_signature,
    normalize_ttl_ordering, resolve_anthropic_messages_url, sniff_image_bytes,
    usage_from_anthropic, validate_anthropic_image,
};
use ocx_wire::ir::request::{
    AssistantPart, Context, Message, MessageContent, Opaque, RequestOptions, TierDecision, Tool,
    ToolCall, ToolChoice,
};
use ocx_wire::{AdapterEvent, JsonDoc, JsonObject, JsonValue, ParsedRequest};

const GROUP_F1_4_ROWS: &[&str] = &[
    "anthropic-apikey",
    "umans",
    "xiaomi",
    "cloudflare-ai-gateway",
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
        .replace("{account-id}", "acct-42")
        .replace("{gateway}", "prod-gw");
    ProviderConfig {
        adapter: entry.adapter.clone(),
        base_url,
        auth_mode: Some(entry.auth_kind),
        escape_builtin_tool_names: entry.escape_builtin_tool_names,
        thinking_toggle_models: entry.thinking_toggle_models.clone(),
        no_vision_models: entry.no_vision_models.clone(),
        default_max_output_tokens: entry.default_max_output_tokens,
        model_max_output_tokens: entry.model_max_output_tokens.clone(),
        model_reasoning_efforts: entry.model_reasoning_efforts.clone(),
        model_capabilities: entry.model_capabilities.clone(),
        fast_wire: entry.fast_wire.clone(),
        ..ProviderConfig::default()
    }
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0];
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(b2 & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn minimal_png(width: u32, height: u32) -> Vec<u8> {
    let mut b = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    b.extend_from_slice(&13u32.to_be_bytes());
    b.extend_from_slice(b"IHDR");
    b.extend_from_slice(&width.to_be_bytes());
    b.extend_from_slice(&height.to_be_bytes());
    b.extend_from_slice(&[8, 2, 0, 0, 0]);
    b
}

fn minimal_jpeg_with_exif(width: u16, height: u16, orientation: u16) -> Vec<u8> {
    let mut out = vec![0xFF, 0xD8];
    // APP1 EXIF with big-endian TIFF header + 1 IFD entry (tag 0x0112 = orientation)
    let mut exif = Vec::new();
    exif.extend_from_slice(b"Exif\0\0");
    exif.extend_from_slice(b"MM");
    exif.extend_from_slice(&42u16.to_be_bytes());
    exif.extend_from_slice(&8u32.to_be_bytes());
    exif.extend_from_slice(&1u16.to_be_bytes());
    exif.extend_from_slice(&0x0112u16.to_be_bytes());
    exif.extend_from_slice(&3u16.to_be_bytes()); // SHORT
    exif.extend_from_slice(&1u32.to_be_bytes());
    exif.extend_from_slice(&orientation.to_be_bytes());
    exif.extend_from_slice(&0u16.to_be_bytes());
    let app1_len = (exif.len() + 2) as u16;
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&app1_len.to_be_bytes());
    out.extend_from_slice(&exif);
    // SOF0 marker
    out.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
    out.extend_from_slice(&height.to_be_bytes());
    out.extend_from_slice(&width.to_be_bytes());
    out.extend_from_slice(&[0x03, 0x01, 0x11, 0x00]);
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}

fn sample_anthropic_parsed(model: &str) -> ParsedRequest {
    let mut params = JsonObject::new();
    params.set("properties", JsonValue::Object(JsonObject::new()));
    ParsedRequest::from_client(
        model,
        None,
        Context {
            system_prompt: vec!["System instructions.".to_owned()],
            proxy_system_prompt: Vec::new(),
            messages: vec![
                Message::User {
                    content: MessageContent::Text("Run Bash tool.".to_owned()),
                    timestamp: 1,
                },
                Message::Assistant {
                    content: vec![
                        AssistantPart::Thinking {
                            thinking: "Let me check.".to_owned(),
                            signature: Some(Opaque::text(
                                "EqQBCgIYAhIM1234567890abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ",
                            )),
                            item_id: None,
                            redacted: Vec::new(),
                        },
                        AssistantPart::ToolCall(ToolCall {
                            id: "toolu_01".to_owned(),
                            name: "Bash".to_owned(),
                            namespace: None,
                            arguments: {
                                let mut a = JsonObject::new();
                                a.set("cmd", JsonValue::from("ls"));
                                a
                            },
                            custom_wire_name: None,
                            thought_signature: None,
                            provider_metadata: None,
                        }),
                    ],
                    phase: None,
                    model: None,
                    timestamp: 2,
                    kiro_redacted_reasoning: None,
                },
                Message::ToolResult {
                    tool_call_id: "toolu_01".to_owned(),
                    tool_name: "Bash".to_owned(),
                    tool_namespace: None,
                    content: MessageContent::Text("Cargo.toml".to_owned()),
                    contains_encrypted_content: false,
                    is_error: false,
                    timestamp: 3,
                },
            ],
            tools: vec![Tool {
                name: "Bash".to_owned(),
                namespace: None,
                description: "Execute command".to_owned(),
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
        true,
        RequestOptions {
            reasoning: Some("high".to_owned()),
            tool_choice: Some(ToolChoice::Auto),
            ..RequestOptions::default()
        },
    )
}

#[test]
fn all_4_group_f1_anthropic_rows_build_expected_urls_headers_and_bodies() {
    let catalog = load_catalog();
    assert_eq!(GROUP_F1_4_ROWS.len(), 4);

    // 1. anthropic-apikey: native 1h cache, fast mode beta, Opus 5.5 progress updates, beta merging
    let mut anth_cfg = provider_config_from_entry(&catalog, "anthropic-apikey");
    let mut op_headers = OrderedMap::new();
    op_headers.insert("anthropic-beta", "custom-beta-1".to_owned());
    anth_cfg.headers = Some(op_headers);

    let mut opus_req = sample_anthropic_parsed("claude-opus-5-5");
    opus_req.options.tier_decision = Some(TierDecision::Set("fast".to_owned()));
    let anth_plan = build_anthropic_request(
        &opus_req,
        &anth_cfg,
        &AnthropicWireOptions {
            provider_name: Some("anthropic-apikey"),
            api_key: Some("sk-ant-test"),
            registry_entry: catalog.get_entry("anthropic-apikey"),
            ..AnthropicWireOptions::default()
        },
    )
    .expect("anthropic-apikey plan");

    assert_eq!(anth_plan.url, "https://api.anthropic.com/v1/messages");
    assert_eq!(
        anth_plan.headers.get("x-api-key").map(String::as_str),
        Some("sk-ant-test")
    );
    assert_eq!(
        anth_plan
            .headers
            .get("anthropic-version")
            .map(String::as_str),
        Some(ANTHROPIC_API_VERSION)
    );
    assert_eq!(
        anth_plan.headers.get("User-Agent").map(String::as_str),
        Some(ANTHROPIC_SDK_USER_AGENT)
    );
    let beta_hdr = anth_plan
        .headers
        .get("anthropic-beta")
        .expect("merged beta header");
    assert!(beta_hdr.contains("custom-beta-1"));
    assert!(beta_hdr.contains(ANTHROPIC_FAST_MODE_BETA));
    assert!(beta_hdr.contains(ANTHROPIC_PROGRESS_UPDATES_BETA));
    assert_eq!(
        anth_plan.body.get("speed").and_then(JsonValue::as_str),
        Some("fast")
    );
    // First-party native endpoint sets top-level 1h cache_control
    let top_cc = anth_plan
        .body
        .get("cache_control")
        .and_then(JsonValue::as_object)
        .expect("top-level cache_control");
    assert_eq!(top_cc.get("ttl").and_then(JsonValue::as_str), Some("1h"));
    assert!(count_explicit_breakpoints(&anth_plan.body) <= 3);
    assert!(anth_plan.metadata.anthropic_cache_breakpoints <= 4);

    // Bearer transport option
    let mut bearer_cfg = anth_cfg.clone();
    bearer_cfg.api_key_transport = Some("bearer".to_owned());
    let bearer_plan = build_anthropic_request(
        &opus_req,
        &bearer_cfg,
        &AnthropicWireOptions {
            api_key: Some("sk-ant-bearer"),
            ..AnthropicWireOptions::default()
        },
    )
    .expect("bearer plan");
    assert_eq!(
        bearer_plan.headers.get("Authorization").map(String::as_str),
        Some("Bearer sk-ant-bearer")
    );
    assert!(bearer_plan.headers.get("x-api-key").is_none());

    // 2. umans: escapeBuiltinToolNames adds cx_ wire prefix & non-native short cache_control
    let umans_cfg = provider_config_from_entry(&catalog, "umans");
    let umans_req = sample_anthropic_parsed("umans-coder");
    let umans_plan = build_anthropic_request(
        &umans_req,
        &umans_cfg,
        &AnthropicWireOptions {
            provider_name: Some("umans"),
            api_key: Some("umans-key"),
            ..AnthropicWireOptions::default()
        },
    )
    .expect("umans plan");
    assert_eq!(umans_plan.url, "https://api.code.umans.ai/v1/messages");
    assert!(umans_plan.body.get("cache_control").is_none());
    let tool_name = umans_plan
        .body
        .get("tools")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("name"))
        .and_then(JsonValue::as_str);
    assert_eq!(tool_name, Some(&*format!("{COMPAT_TOOL_PREFIX}Bash")));
    // input_schema normalized to include type:"object"
    let schema_type = umans_plan
        .body
        .get("tools")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("input_schema"))
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("type"))
        .and_then(JsonValue::as_str);
    assert_eq!(schema_type, Some("object"));

    // 3. xiaomi: /anthropic prefix preserved + thinkingToggleModels emits {type:"enabled"} without budget_tokens
    let xiaomi_cfg = provider_config_from_entry(&catalog, "xiaomi");
    let xiaomi_req = sample_anthropic_parsed("mimo-v2.6-pro");
    let xiaomi_plan = build_anthropic_request(
        &xiaomi_req,
        &xiaomi_cfg,
        &AnthropicWireOptions {
            provider_name: Some("xiaomi"),
            api_key: Some("xiaomi-key"),
            ..AnthropicWireOptions::default()
        },
    )
    .expect("xiaomi plan");
    assert_eq!(
        xiaomi_plan.url,
        "https://api.xiaomimimo.com/anthropic/v1/messages"
    );
    let thinking = xiaomi_plan
        .body
        .get("thinking")
        .and_then(JsonValue::as_object)
        .expect("thinking toggle");
    assert_eq!(
        thinking.get("type").and_then(JsonValue::as_str),
        Some("enabled")
    );
    assert!(thinking.get("budget_tokens").is_none());

    // 4. cloudflare-ai-gateway: mid-path /v1/ preserved, unresolved placeholder rejected
    let cf_cfg = provider_config_from_entry(&catalog, "cloudflare-ai-gateway");
    let cf_req = sample_anthropic_parsed("claude-sonnet-4-5");
    let cf_plan = build_anthropic_request(
        &cf_req,
        &cf_cfg,
        &AnthropicWireOptions {
            provider_name: Some("cloudflare-ai-gateway"),
            api_key: Some("cf-key"),
            cache_retention: Some(AnthropicCacheRetention::None),
            ..AnthropicWireOptions::default()
        },
    )
    .expect("cloudflare plan");
    assert_eq!(
        cf_plan.url,
        "https://gateway.ai.cloudflare.com/v1/acct-42/prod-gw/anthropic/v1/messages"
    );
    assert_eq!(cf_plan.metadata.anthropic_cache_breakpoints, 0);

    let unresolved = resolve_anthropic_messages_url(
        "https://gateway.ai.cloudflare.com/v1/{account-id}/{gateway}/anthropic",
    )
    .expect_err("unresolved cloudflare placeholder");
    assert_eq!(unresolved.kind, WireErrorKind::UnresolvedUrlPlaceholder);
}

#[test]
fn thinking_signatures_cache_limits_and_cumulative_usage_normalization() {
    assert!(is_likely_real_anthropic_thinking_signature(Some(
        "EqQBCgIYAhIM1234567890abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ"
    )));
    assert!(!is_likely_real_anthropic_thinking_signature(Some("short")));
    assert!(!is_likely_real_anthropic_thinking_signature(Some(
        "not valid base64!!!"
    )));

    // Cache breakpoint limit enforcement (max 4, strips messages first) & TTL ordering
    let mut doc = JsonDoc::parse_str(
        r#"{
            "tools":[{"name":"t","cache_control":{"type":"ephemeral"}}],
            "system":[{"type":"text","text":"s","cache_control":{"type":"ephemeral","ttl":"1h"}}],
            "messages":[
                {"role":"user","content":[{"type":"text","text":"u1","cache_control":{"type":"ephemeral"}}]},
                {"role":"user","content":[{"type":"text","text":"u2","cache_control":{"type":"ephemeral"}}]},
                {"role":"user","content":[{"type":"text","text":"u3","cache_control":{"type":"ephemeral"}}]}
            ]
        }"#,
    )
    .expect("cache doc");
    assert_eq!(count_explicit_breakpoints(&doc), 5);
    enforce_cache_control_limit(&mut doc, 4);
    assert_eq!(count_explicit_breakpoints(&doc), 4);
    normalize_ttl_ordering(&mut doc);
    let sys_ttl = doc
        .get("system")
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("cache_control"))
        .and_then(JsonValue::as_object)
        .and_then(|o| o.get("ttl"));
    assert!(
        sys_ttl.is_none(),
        "5m tool before 1h system must normalize 1h down to 5m"
    );

    // Cumulative usage normalization across message_start + message_delta
    let mut pending = PendingAnthropicUsage::default();
    let start_u = JsonDoc::parse_str(
        r#"{"input_tokens":100,"cache_read_input_tokens":40,"cache_creation_input_tokens":20,"cache_creation":{"ephemeral_1h_input_tokens":15},"output_tokens":1}"#,
    )
    .expect("start usage");
    let delta_u = JsonDoc::parse_str(
        r#"{"output_tokens":55,"output_tokens_details":{"thinking_tokens":12}}"#,
    )
    .expect("delta usage");
    pending.merge(Some(start_u.root()));
    pending.merge(Some(delta_u.root()));
    let resolved = pending.resolve().expect("resolved cumulative usage");
    assert_eq!(resolved.input_tokens, 160);
    assert_eq!(resolved.output_tokens, 55);
    assert_eq!(resolved.cache_read_input_tokens, Some(40));
    assert_eq!(resolved.cache_creation_input_tokens, Some(20));
    assert_eq!(resolved.cache_creation_1h_input_tokens, Some(15));
    assert_eq!(resolved.reasoning_output_tokens, Some(12));

    // Negative tokens fail closed
    let bad = JsonDoc::parse_str(r#"{"input_tokens":-1,"output_tokens":1}"#).expect("bad");
    assert!(usage_from_anthropic(bad.root().as_object().expect("obj")).is_none());

    // Stream decoder: thinking + signature + cx_ unescaping on umans + cumulative usage
    let umans_cfg = ProviderConfig {
        adapter: "anthropic".to_owned(),
        base_url: "https://api.code.umans.ai".to_owned(),
        auth_mode: Some(ProviderAuthKind::Key),
        escape_builtin_tool_names: Some(true),
        ..ProviderConfig::default()
    };
    let mut decoder = AnthropicStreamDecoder::new(&umans_cfg, false);
    let sse = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":20,\"cache_read_input_tokens\":5,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"sig_abc123\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"cx_Bash\",\"input\":{}}}\n\n",
        "event: content_block_delta\n",
        "data: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"cmd\\\":\\\"pwd\\\"}\"}}\n\n",
        "event: content_block_stop\n",
        "data: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":14}}\n\n",
        "event: message_stop\n",
        "data: {\"type\":\"message_stop\"}\n\n"
    );
    let mut events = decoder.push(sse);
    events.extend(decoder.finish());

    assert!(
        events
            .iter()
            .any(|e| matches!(e, AdapterEvent::ThinkingDelta { thinking } if thinking == "plan"))
    );
    assert!(events.iter().any(|e| matches!(
        e,
        AdapterEvent::ThinkingSignature { signature, .. } if signature.as_str() == Some("sig_abc123")
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        AdapterEvent::ToolCallStart { id, name, .. } if id == "toolu_1" && name == "Bash"
    )));
    let args_joined: String = events
        .iter()
        .filter_map(|e| match e {
            AdapterEvent::ToolCallDelta { arguments } => Some(arguments.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(args_joined, "{\"cmd\":\"pwd\"}");
    let done_u = events
        .iter()
        .find_map(|e| match e {
            AdapterEvent::Done { usage, .. } => usage.clone(),
            _ => None,
        })
        .expect("done usage");
    assert_eq!(done_u.input_tokens, 25);
    assert_eq!(done_u.output_tokens, 14);

    // Non-streaming decode unescapes cx_ tool names too
    let non_stream = decode_anthropic_response(
        &umans_cfg,
        r#"{"content":[{"type":"tool_use","id":"t1","name":"cx_Read","input":{"p":"a"}}],"stop_reason":"tool_use","usage":{"input_tokens":3,"output_tokens":2}}"#,
    );
    assert!(
        non_stream
            .iter()
            .any(|e| matches!(e, AdapterEvent::ToolCallStart { name, .. } if name == "Read"))
    );
}

#[test]
fn anthropic_image_constraint_validation_dimensions_orientation_format_and_eviction() {
    // PNG header sniffing
    let png = minimal_png(640, 480);
    let meta = sniff_image_bytes(&png).expect("png meta");
    assert_eq!(meta.format, ImageFormat::Png);
    assert_eq!((meta.width, meta.height), (640, 480));

    // JPEG EXIF orientation 6 swaps width and height
    let jpeg = minimal_jpeg_with_exif(1200, 800, 6);
    let jmeta = sniff_image_bytes(&jpeg).expect("jpeg meta");
    assert_eq!(jmeta.format, ImageFormat::Jpeg);
    assert_eq!((jmeta.raw_width, jmeta.raw_height), (1200, 800));
    assert_eq!(jmeta.exif_orientation, Some(6));
    assert_eq!((jmeta.width, jmeta.height), (800, 1200));

    // Format mismatch fails closed
    let png_b64 = base64_encode(&png);
    assert!(matches!(
        validate_anthropic_image("image/jpeg", &png_b64),
        Err(ImageConstraintViolation::FormatMismatch {
            detected: ImageFormat::Png,
            ..
        })
    ));

    // >8000px fails closed
    let huge_png_b64 = base64_encode(&minimal_png(8001, 100));
    assert!(matches!(
        validate_anthropic_image("image/png", &huge_png_b64),
        Err(ImageConstraintViolation::ExceedsMaxDimension {
            width: 8001,
            max_dimension: 8000,
            ..
        })
    ));

    // >2000px allowed at <=20 images, evicted to text marker when >20 images in a request
    let med_png_b64 = base64_encode(&minimal_png(2500, 1000));
    assert!(validate_anthropic_image("image/png", &med_png_b64).is_ok());
    let mut many_blocks = Vec::new();
    for _ in 0..21 {
        let mut src = JsonObject::new();
        src.set("type", JsonValue::from("base64"));
        src.set("media_type", JsonValue::from("image/png"));
        src.set("data", JsonValue::from(med_png_b64.as_str()));
        let mut img = JsonObject::new();
        img.set("type", JsonValue::from("image"));
        img.set("source", JsonValue::Object(src));
        many_blocks.push(JsonValue::Object(img));
    }
    let mut many_msg = JsonObject::new();
    many_msg.set("role", JsonValue::from("user"));
    many_msg.set("content", JsonValue::Array(many_blocks));
    let mut many_msgs = vec![JsonValue::Object(many_msg)];
    enforce_anthropic_image_limits(&mut many_msgs, false);
    let evicted = many_msgs[0]
        .as_object()
        .and_then(|o| o.get("content"))
        .and_then(JsonValue::as_array)
        .expect("many content")
        .iter()
        .filter(|b| {
            b.as_object()
                .and_then(|o| o.get("type"))
                .and_then(JsonValue::as_str)
                == Some("text")
        })
        .count();
    assert!(evicted > 0, ">20 images >2000px must evict oldest image(s)");

    // Per-image 5 MiB base64 limit
    let giant_str = "A".repeat(MAX_IMAGE_BASE64_LENGTH + 4);
    assert!(matches!(
        validate_anthropic_image("image/png", &giant_str),
        Err(ImageConstraintViolation::ExceedsPerImageByteLimit { .. })
    ));

    // Message-level enforcement replaces oversized >8000px image with text omission marker
    let doc = JsonDoc::parse_str(&format!(
        r#"[{{"role":"user","content":[{{"type":"image","source":{{"type":"base64","media_type":"image/png","data":"{huge_png_b64}"}}}}]}}]"#
    ))
    .expect("messages");
    let mut msgs = doc.root().as_array().expect("arr").to_vec();
    enforce_anthropic_image_limits(&mut msgs, false);
    let block = msgs[0]
        .as_object()
        .and_then(|o| o.get("content"))
        .and_then(JsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(JsonValue::as_object)
        .expect("replaced block");
    assert_eq!(block.get("type").and_then(JsonValue::as_str), Some("text"));
    assert!(
        block
            .get("text")
            .and_then(JsonValue::as_str)
            .is_some_and(|t| t.contains("8000px"))
    );
}
