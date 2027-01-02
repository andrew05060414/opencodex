use ocx_host::vendor_adapters::antigravity::{
    ANTIGRAVITY_CLI_VERSION, ANTIGRAVITY_IDE_VERSION, JsJsonValue, ProviderTlsProfileConfig,
    Wtf16String, antigravity_canonical_json_bounded, antigravity_cli_user_agent,
    antigravity_function_call_key, antigravity_function_call_key_from_json,
    antigravity_ide_user_agent, antigravity_replay_key, antigravity_replay_key_utf16,
    antigravity_session_id, antigravity_supports_thought_signature_sentinel,
    antigravity_user_agent_for_wire_model, evaluate_tls_profile_switch_blocker,
    is_canonical_antigravity_url, is_likely_real_thought_signature, parse_js_json,
};
use ocx_host::vendor_adapters::google_vertex::{
    AdcHttpRequest, AdcMetadataTransport, AdcTokenManager, AdcTokenPayload, AdcTransportResponse,
    GOOGLE_TRANSIENT_RETRY_MAX_ATTEMPTS, GoogleRetryDecision, GoogleRetryState,
    GoogleToolSchemaEndpointClass, GoogleToolSchemaLossCategory, GoogleToolSchemaPolicy,
    GoogleToolSchemaProfile, GoogleVertexError, METADATA_FLAVOR_HEADER_NAME,
    METADATA_FLAVOR_HEADER_VALUE, METADATA_TOKEN_URL, VertexConfiguredCredentialKind,
    VertexEndpointInput, VertexEndpointSelection, gcp_credential_marker_account,
    has_google_429_body_retry_evidence, is_quota_exhausted_body, parse_gcp_credential_json,
    sanitize_gemini_tool_parameters_with_policy, sanitize_gemini_tool_parameters_with_report,
    select_vertex_endpoint, vertex_configured_credential_kind, vertex_host_for_location,
    vertex_inference_url, vertex_replay_model_key,
};
use serde_json::json;

#[test]
fn p15_36_google_schema_sanitization_and_three_retry_cap() {
    let schema = json!({
        "$defs": {
            "Node": { "type": "object", "properties": { "next": { "$ref": "#/$defs/Node" } } },
            "Tag": { "type": "string", "minLength": 2 }
        },
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "tag": { "$ref": "#/$defs/Tag" },
            "maybe": { "anyOf": [{ "type": "string" }, { "type": "null" }] },
            "items_only": { "type": "array" },
            "cycle": { "$ref": "#/$defs/Node" }
        },
        "required": ["tag", "missing_field"]
    });
    let profile = GoogleToolSchemaProfile {
        endpoint_class: GoogleToolSchemaEndpointClass::Vertex,
    };
    let sanitized = sanitize_gemini_tool_parameters_with_report(Some(&schema), profile);
    assert!(sanitized.loss_report.lossy);
    assert!(
        sanitized
            .loss_report
            .categories
            .contains_key(&GoogleToolSchemaLossCategory::RecursiveRefWidened)
    );
    assert!(
        sanitized
            .loss_report
            .categories
            .contains_key(&GoogleToolSchemaLossCategory::SizeBoundDropped)
    );
    let props = sanitized.parameters["properties"].as_object().unwrap();
    assert_eq!(props["maybe"]["nullable"], json!(true));
    assert_eq!(props["items_only"]["items"]["type"], json!("string"));
    assert_eq!(sanitized.parameters["required"], json!(["tag"]));

    assert!(
        sanitize_gemini_tool_parameters_with_policy(
            Some(&schema),
            profile,
            GoogleToolSchemaPolicy::RejectLossy
        )
        .is_err()
    );

    assert_eq!(
        vertex_host_for_location("global"),
        "aiplatform.googleapis.com"
    );
    assert_eq!(
        vertex_host_for_location("us"),
        "aiplatform.us.rep.googleapis.com"
    );
    assert_eq!(
        vertex_host_for_location("us-central1"),
        "us-central1-aiplatform.googleapis.com"
    );
    let sel = select_vertex_endpoint(&VertexEndpointInput {
        project: Some("my-proj".to_owned()),
        location: Some("us-central1".to_owned()),
        has_api_key: false,
        ..Default::default()
    })
    .unwrap();
    assert_eq!(
        vertex_replay_model_key(&sel, "gemini-3-pro"),
        "vertex:project:my-proj:us-central1:gemini-3-pro"
    );
    assert!(vertex_inference_url(&sel, "../evil", true).is_err());
    assert_eq!(
        select_vertex_endpoint(&VertexEndpointInput {
            has_api_key: true,
            ..Default::default()
        })
        .unwrap(),
        VertexEndpointSelection::Express
    );

    let mut retry = GoogleRetryState::default();
    assert_eq!(retry.max_attempts, GOOGLE_TRANSIENT_RETRY_MAX_ATTEMPTS);
    assert_eq!(
        retry.on_response(400, None, "invalid", true),
        GoogleRetryDecision::RetryCompatRepair
    );
    assert!(matches!(
        retry.on_response(503, None, "unavailable", false),
        GoogleRetryDecision::RetryTransient {
            next_attempt: 2,
            ..
        }
    ));
    assert!(matches!(
        retry.on_response(429, None, "rate limit per minute", false),
        GoogleRetryDecision::RetryTransient {
            next_attempt: 3,
            ..
        }
    ));
    assert_eq!(
        retry.on_response(503, None, "unavailable", false),
        GoogleRetryDecision::Stop
    );

    let mut quota_retry = GoogleRetryState::default();
    assert_eq!(
        quota_retry.on_response(429, None, "exceeded your current quota", false),
        GoogleRetryDecision::Stop
    );

    // Structured QUOTA_EXHAUSTED stops even when Retry-After and retryDelay are present,
    // including top-level array-wrapped streaming errors.
    let mut structured_quota = GoogleRetryState::default();
    let structured_body = r#"{"error":{"status":"RESOURCE_EXHAUSTED","message":"try again later","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"},{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"2s"}]}}"#;
    assert_eq!(
        structured_quota.on_response(429, Some(2_000), structured_body, false),
        GoogleRetryDecision::Stop
    );
    let array_quota_body = r#"[{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"try again later","details":[{"@type":"type.googleapis.com/google.rpc.ErrorInfo","reason":"QUOTA_EXHAUSTED"}]}}]"#;
    assert!(is_quota_exhausted_body(array_quota_body, None));
    assert_eq!(
        GoogleRetryState::default().on_response(429, Some(2_000), array_quota_body, false),
        GoogleRetryDecision::Stop
    );
    let untyped_quota_body = r#"{"error":{"code":429,"status":"RESOURCE_EXHAUSTED","message":"try again later","details":[{"reason":"QUOTA_EXHAUSTED"}]}}"#;
    assert!(!is_quota_exhausted_body(untyped_quota_body, None));
    assert!(has_google_429_body_retry_evidence(untyped_quota_body));
    assert!(!has_google_429_body_retry_evidence(
        r#"["try again later"]"#
    ));
    assert!(!has_google_429_body_retry_evidence(
        r#"{"broken":"try again later""#
    ));

    // Lossless $ref overlay with reordered required + uppercase type stays lossless under RejectLossy.
    let lossless_overlay = json!({
        "$defs": {
            "Base": { "type": "object", "properties": { "a": { "type": "string" }, "b": { "type": "integer" } }, "required": ["a", "b"] }
        },
        "$ref": "#/$defs/Base",
        "type": "OBJECT",
        "required": ["b", "a"]
    });
    assert!(
        sanitize_gemini_tool_parameters_with_policy(
            Some(&lossless_overlay),
            profile,
            GoogleToolSchemaPolicy::RejectLossy
        )
        .is_ok()
    );
}

struct MockAdcTransport {
    requests: Vec<AdcHttpRequest>,
    responses: Vec<AdcTransportResponse>,
}

impl AdcMetadataTransport for MockAdcTransport {
    fn execute(&mut self, request: &AdcHttpRequest) -> AdcTransportResponse {
        self.requests.push(request.clone());
        if self.responses.is_empty() {
            AdcTransportResponse::TransportError
        } else {
            self.responses.remove(0)
        }
    }
}

#[test]
fn p15_36_mockable_adc_metadata_exchange_zero_network_calls() {
    assert_eq!(
        gcp_credential_marker_account(Some("gcp-sa:prod-acct")).unwrap(),
        Some("prod-acct".to_owned())
    );
    assert_eq!(
        gcp_credential_marker_account(Some("gcp-sa:   ")).unwrap_err(),
        GoogleVertexError::MalformedCredentialMarker
    );
    assert_eq!(
        vertex_configured_credential_kind(Some("gcp-sa:a")),
        VertexConfiguredCredentialKind::Marker
    );
    assert!(
        parse_gcp_credential_json(
            r#"{"type":"authorized_user","client_id":"c","client_secret":"s","refresh_token":"r"}"#
        )
        .is_some()
    );

    let mut transport = MockAdcTransport {
        requests: Vec::new(),
        responses: vec![
            AdcTransportResponse::HttpStatus(503),
            AdcTransportResponse::Ok(AdcTokenPayload {
                access_token: "ya29.mock-metadata-token".to_owned(),
                expires_in: 3600,
                token_type: Some("Bearer".to_owned()),
            }),
        ],
    };
    let mut mgr = AdcTokenManager::new(60_000);
    let auth = mgr
        .exchange_metadata_token(&mut transport, 1_000_000, 1, false)
        .expect("retries once on 503 and succeeds");
    assert_eq!(auth.token.expose_secret(), "ya29.mock-metadata-token");
    assert_eq!(transport.requests.len(), 2);
    assert_eq!(transport.requests[0].url, METADATA_TOKEN_URL);
    assert_eq!(
        transport.requests[0].headers[0],
        (
            METADATA_FLAVOR_HEADER_NAME.to_owned(),
            METADATA_FLAVOR_HEADER_VALUE.to_owned()
        )
    );

    let cached = mgr
        .exchange_metadata_token(&mut transport, 1_100_000, 1, false)
        .unwrap();
    assert_eq!(cached.token.expose_secret(), "ya29.mock-metadata-token");
    assert_eq!(transport.requests.len(), 2);

    // Debug output on ADC request/payload must redact secrets.
    let secret_payload = AdcTokenPayload {
        access_token: "ya29.super-secret-adc-token".to_owned(),
        expires_in: 3600,
        token_type: Some("Bearer".to_owned()),
    };
    assert!(!format!("{secret_payload:?}").contains("ya29.super-secret-adc-token"));
    let secret_req = AdcHttpRequest {
        method: "POST".to_owned(),
        url: "https://oauth2.googleapis.com/token".to_owned(),
        headers: vec![("Authorization".to_owned(), "Bearer top-secret".to_owned())],
        form_body: Some("client_secret=my-secret&refresh_token=my-refresh".to_owned()),
    };
    let req_dbg = format!("{secret_req:?}");
    assert!(!req_dbg.contains("top-secret"));
    assert!(!req_dbg.contains("my-secret"));
    assert!(!req_dbg.contains("my-refresh"));

    let mut fail_transport = MockAdcTransport {
        requests: Vec::new(),
        responses: vec![AdcTransportResponse::HttpStatus(401)],
    };
    let err = mgr
        .exchange_metadata_token(&mut fail_transport, 1_100_000, 2, true)
        .unwrap_err();
    assert_eq!(err, GoogleVertexError::AdcExchangeFailed { status: 401 });
    assert_eq!(fail_transport.requests.len(), 1);
}

#[test]
fn p15_37_antigravity_ts_bit_for_bit_emoji_and_unpaired_surrogate_keys_ua_and_tls_blocker() {
    assert_eq!(
        antigravity_replay_key("gemini-3-pro", "-12345"),
        "ce7f206aebdbb1722720132ca7b830b09cbf74117481b54915caeabc21113ce3"
    );
    assert_eq!(
        antigravity_replay_key("a\0b", "c"),
        "92d56db9dbb24f74cb425ca55262b5b1fd2d58fa8050e2d78e9ae5521fc1033d"
    );
    assert_eq!(
        antigravity_replay_key("a", "b\0c"),
        "d7715b4eba2207e164fa0aa95796c1472d934606579e98b539aa9ae2cc93ad0e"
    );
    assert_eq!(
        antigravity_replay_key("gemini-3-pro", "pair\u{1F386}ok"),
        "c76bd6aff472832991fa5df5128b415ff5dd08b1b15366a7e9064a6142635352"
    );

    let model_u16 = Wtf16String::from_utf8_str("gemini-3-pro");
    let lone_high = Wtf16String::from_units(vec![
        b'b' as u16,
        b'a' as u16,
        b'd' as u16,
        0xD800,
        b'a' as u16,
        b'r' as u16,
        b'g' as u16,
    ]);
    let lone_low = Wtf16String::from_units(vec![
        b'b' as u16,
        b'a' as u16,
        b'd' as u16,
        0xDFFF,
        b'a' as u16,
        b'r' as u16,
        b'g' as u16,
    ]);
    let fffd = Wtf16String::from_utf8_str("bad\u{FFFD}arg");

    assert_eq!(
        antigravity_replay_key_utf16(model_u16.as_units(), lone_high.as_units()),
        "a4f7592384ba84e216d813deb6e22cb25852243f0d291ed8315f2e9fcaa6786b"
    );
    assert_eq!(
        antigravity_replay_key_utf16(model_u16.as_units(), lone_low.as_units()),
        "cef05b5df870732bf01af58857021543f52779569f8e0ada9fdf031e32673b3c"
    );
    assert_eq!(
        antigravity_replay_key_utf16(model_u16.as_units(), fffd.as_units()),
        "3f01b5a257ba4c63e6ca7e4473166525368ced1fa908e2667fee5484de29a239"
    );

    let fname = Wtf16String::from_utf8_str("f");
    let read_name = Wtf16String::from_utf8_str("read");
    assert_eq!(
        antigravity_function_call_key_from_json(&read_name, r#"{"b":2,"a":1}"#)
            .unwrap()
            .as_deref(),
        Some("4a0bf93c5cb183fec9e126922869c399cb25803a9d227d65117fd9a88f036ab7")
    );
    assert_eq!(
        antigravity_function_call_key_from_json(&fname, r#"{"k":"pair🎆ok"}"#)
            .unwrap()
            .as_deref(),
        Some("96881c3638db6c3c70b66b7441d7d21b7b472dfb8fbb5bd1306f1d6edc3ec7ea")
    );
    let key_lone_high = antigravity_function_call_key_from_json(&fname, r#"{"k":"bad\ud800arg"}"#)
        .unwrap()
        .unwrap();
    let key_lone_low = antigravity_function_call_key_from_json(&fname, r#"{"k":"bad\udfffarg"}"#)
        .unwrap()
        .unwrap();
    let key_fffd = antigravity_function_call_key_from_json(&fname, r#"{"k":"bad\ufffdarg"}"#)
        .unwrap()
        .unwrap();
    assert_eq!(
        key_lone_high,
        "a745de57b7657f46c4add8fce0a3250156d04dfec86389004f242307f05f6bbf"
    );
    assert_eq!(
        key_lone_low,
        "1d124f7a88a1b4532fc311f18603dc10a3dd8938f0716a9b631381e63d21b61b"
    );
    assert_eq!(
        key_fffd,
        "45cba143652c1fdb235daac9a38eeb459cf209d72650428de89d31e9b1797198"
    );
    assert_ne!(key_lone_high, key_fffd);

    let parsed_lone = parse_js_json(r#"{"k":"bad\ud800arg"}"#).unwrap();
    let canon = antigravity_canonical_json_bounded(&parsed_lone, 4096).unwrap();
    assert_eq!(canon.to_utf8_string().unwrap(), r#"{"k":"bad\ud800arg"}"#);

    // Exact ECMA-262 Number::toString parity with TS (0, -0.0, 1.0, 1e-6, 1e-7, 1.1e19, 1e20, 1e21, 1.5e21).
    let nums_json =
        r#"{"a":0,"b":-0.0,"c":1.0,"d":1e-6,"e":1e-7,"f":1.1e19,"g":1e20,"h":1e21,"i":1.5e21}"#;
    let parsed_nums = parse_js_json(nums_json).unwrap();
    let canon_nums = antigravity_canonical_json_bounded(&parsed_nums, 4096)
        .unwrap()
        .to_utf8_string()
        .unwrap();
    assert_eq!(
        canon_nums,
        r#"{"a":0,"b":0,"c":1,"d":0.000001,"e":1e-7,"f":11000000000000000000,"g":100000000000000000000,"h":1e+21,"i":1.5e+21}"#
    );
    let nums_name = Wtf16String::from_utf8_str("nums");
    assert_eq!(
        antigravity_function_call_key_from_json(&nums_name, nums_json)
            .unwrap()
            .as_deref(),
        Some("f76395a9f019ec117c12ba61c3b12f97c4991c27088fe63e02134a0057eaabfc")
    );

    let mut nasty_units: Vec<u16> = "quo\"te\\back\x08slash\x0cform\nnew\rline\ttab\x01é한🎆"
        .encode_utf16()
        .collect();
    nasty_units.push(0xD800);
    let nasty = Wtf16String::from_units(nasty_units);
    let nasty_args = JsJsonValue::Object(vec![(
        Wtf16String::from_utf8_str("k"),
        JsJsonValue::Str(nasty.clone()),
    )]);
    assert_eq!(
        antigravity_function_call_key(nasty.as_units(), &nasty_args).as_deref(),
        Some("aaa5fed557651a0763b1a5fbe9ccb7a53077ba23963af0dc948aa53bcaaeed26")
    );

    assert_eq!(
        antigravity_ide_user_agent(ANTIGRAVITY_IDE_VERSION, "oauth", None),
        "antigravity/ide/2.5.5 (os_type=windows; arch=amd64; aidev_client; auth_method=oauth)"
    );
    assert_eq!(
        antigravity_cli_user_agent(ANTIGRAVITY_CLI_VERSION, "oauth"),
        "antigravity/cli/1.3.4 (os_type=darwin; arch=arm64; aidev_client; auth_method=oauth)"
    );
    assert_eq!(
        antigravity_user_agent_for_wire_model("gemini-4-neon-high", None),
        antigravity_cli_user_agent(ANTIGRAVITY_CLI_VERSION, "oauth")
    );
    assert_eq!(
        antigravity_user_agent_for_wire_model("gemini-3-pro", None),
        antigravity_ide_user_agent(ANTIGRAVITY_IDE_VERSION, "oauth", None)
    );
    assert!(antigravity_supports_thought_signature_sentinel(
        "vertex:express:gemini-3-pro"
    ));
    assert!(!antigravity_supports_thought_signature_sentinel(
        "claude-sonnet-4-6"
    ));
    assert!(is_likely_real_thought_signature(
        "QWERTYUIOPASDFGHJKL123456=="
    ));
    assert!(!is_likely_real_thought_signature("fc_1234567890abcdef"));
    assert!(
        antigravity_session_id(Some("hello"), None, None, None)
            .unwrap()
            .starts_with('-')
    );

    assert!(is_canonical_antigravity_url(
        "https://daily-cloudcode-pa.googleapis.com"
    ));
    assert!(!is_canonical_antigravity_url("https://evil.googleapis.com"));
    let tls_cfg = ProviderTlsProfileConfig {
        adapter: "google".to_owned(),
        auth_mode: Some("oauth".to_owned()),
        google_mode: Some("cloud-code-assist".to_owned()),
        base_url: "https://cloudcode-pa.googleapis.com".to_owned(),
        tls_profile: Some("antigravity-browser".to_owned()),
    };
    let blocker = evaluate_tls_profile_switch_blocker("google-antigravity", &tls_cfg)
        .expect("configured tlsProfile MUST emit an explicit switch blocker");
    assert_eq!(blocker.code, "unsupported_tls_profile");
    assert_eq!(blocker.feature, "tlsProfile");

    let mut no_tls = tls_cfg;
    no_tls.tls_profile = None;
    assert!(evaluate_tls_profile_switch_blocker("google-antigravity", &no_tls).is_none());
}
