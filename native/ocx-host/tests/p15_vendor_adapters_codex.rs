use ocx_host::SecretString;
use ocx_host::vendor_adapters::OrderedHeaders;
use ocx_host::vendor_adapters::codex::{
    AGENT_ASSERTION_HEADER, CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER, CODEX_ATTESTATION_HEADER,
    CODEX_FORWARD_BASE_URL, CODEX_INSTALLATION_ID_HEADER, CODEX_RESPONSES_COMPACT_URL,
    CODEX_RESPONSES_HTTP_URL, CODEX_RESPONSES_WS_URL, CODEX_ROUTING_HINT_HEADER,
    CODEX_TURN_METADATA_HEADER, CODEX_WS_BETA, CodexPolicyError, CodexRequestPolicyInput,
    CodexTokenAuthority, CompactionFramingMode, CompactionVersion, OPENAI_API_BASE_URL,
    build_codex_request, build_compact_v1_output, decode_compaction_summary,
    encode_compaction_summary, is_canonical_codex_responses_url,
    rewrite_turn_metadata_installation_id,
};
use serde_json::json;

#[test]
fn p15_38_codex_host_allowlist_and_caller_vs_pool_token_isolation() {
    let caller_secret = SecretString::new("caller-jwt-secret-AAA");
    let pool_secret = SecretString::new("pool-jwt-secret-BBB");

    let incoming = OrderedHeaders::from_pairs([
        ("authorization", "Bearer caller-jwt-secret-AAA"),
        ("chatgpt-account-id", "caller-acct-1"),
        (CODEX_ATTESTATION_HEADER, "caller-attestation-blob"),
        (CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER, "prefer-caller"),
        (AGENT_ASSERTION_HEADER, "caller-agent-assertion"),
        (CODEX_INSTALLATION_ID_HEADER, "caller-install-id"),
        (
            CODEX_TURN_METADATA_HEADER,
            r#"{"installation_id":"caller-install-id","note":"café"}"#,
        ),
        ("x-codex-turn-state", "turn-state-1"),
    ]);

    let body = json!({
        "model": "gpt-5.4",
        "stream": true,
        "client_metadata": {
            "x-codex-installation-id": "caller-install-id",
            "x-codex-turn-metadata": "{\"installation_id\":\"caller-install-id\"}"
        }
    });

    let built = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::ManagedPool {
            access_token: pool_secret.clone(),
            chatgpt_account_id: "pool-acct-99".to_owned(),
            account_installation_id: "pool-install-uuid-99".to_owned(),
            is_main_pool: false,
        },
        require_pool_account: true,
        incoming_headers: incoming.clone(),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: Some("priority".to_owned()),
        body: body.clone(),
        compaction: None,
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .expect("managed pool build succeeds");

    assert_eq!(built.url, CODEX_RESPONSES_HTTP_URL);
    assert_eq!(
        built.headers.get_case_insensitive("authorization"),
        Some("Bearer pool-jwt-secret-BBB")
    );
    assert!(!built.headers.contains_secret_bytes(&caller_secret));
    assert_eq!(
        built.headers.get_case_insensitive("chatgpt-account-id"),
        Some("pool-acct-99")
    );
    assert!(!built.headers.has_case_insensitive(CODEX_ATTESTATION_HEADER));
    assert!(
        !built
            .headers
            .has_case_insensitive(CODEX_ACCOUNT_ROUTING_OVERRIDE_HEADER)
    );
    assert!(!built.headers.has_case_insensitive(AGENT_ASSERTION_HEADER));
    assert_eq!(
        built
            .headers
            .get_case_insensitive(CODEX_INSTALLATION_ID_HEADER),
        Some("pool-install-uuid-99")
    );
    let turn_meta = built
        .headers
        .get_case_insensitive(CODEX_TURN_METADATA_HEADER)
        .unwrap();
    assert!(turn_meta.contains("pool-install-uuid-99"));
    assert!(!turn_meta.contains("caller-install-id"));
    assert!(turn_meta.is_ascii());
    assert_eq!(
        built.body["client_metadata"]["x-codex-installation-id"],
        json!("pool-install-uuid-99")
    );
    assert_eq!(
        built
            .headers
            .get_case_insensitive(CODEX_ROUTING_HINT_HEADER),
        Some("model=gpt-5.4;tier=priority")
    );

    let mut lower_bearer = incoming.clone();
    lower_bearer.set("authorization", "bearer   caller-jwt-secret-AAA");
    let mix_err = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::ManagedPool {
            access_token: caller_secret.clone(),
            chatgpt_account_id: "pool-acct-99".to_owned(),
            account_installation_id: "pool-install-uuid-99".to_owned(),
            is_main_pool: false,
        },
        require_pool_account: true,
        incoming_headers: lower_bearer,
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: body.clone(),
        compaction: None,
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .unwrap_err();
    assert!(matches!(mix_err, CodexPolicyError::TokenMixingForbidden(_)));

    let api_host_err = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::OfficialApiKey {
            api_key: SecretString::new("sk-api-key-123"),
        },
        require_pool_account: false,
        incoming_headers: incoming.clone(),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: body.clone(),
        compaction: None,
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .unwrap_err();
    assert!(matches!(api_host_err, CodexPolicyError::HostNotAllowed(_)));

    let req_err = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::CallerForward {
            bearer: caller_secret.clone(),
            chatgpt_account_id: Some("caller-acct-1".to_owned()),
            agent_assertion: None,
            account_routing_override: None,
        },
        require_pool_account: true,
        incoming_headers: incoming.clone(),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: body.clone(),
        compaction: None,
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .unwrap_err();
    assert_eq!(req_err, CodexPolicyError::PoolAccountRequired);

    for hostile in [
        "https://chatgpt.com.evil.test/backend-api/codex",
        "https://evil.example/backend-api/codex",
        "http://chatgpt.com/backend-api/codex",
        "https://chatgpt.com:8443/backend-api/codex",
        "https://u:p@chatgpt.com/backend-api/codex",
        OPENAI_API_BASE_URL,
    ] {
        let err = build_codex_request(&CodexRequestPolicyInput {
            base_url: hostile.to_owned(),
            authority: CodexTokenAuthority::ManagedPool {
                access_token: pool_secret.clone(),
                chatgpt_account_id: "pool-acct-99".to_owned(),
                account_installation_id: "pool-install-uuid-99".to_owned(),
                is_main_pool: false,
            },
            require_pool_account: true,
            incoming_headers: incoming.clone(),
            operator_headers: OrderedHeaders::new(),
            model: "gpt-5.4".to_owned(),
            service_tier: None,
            body: body.clone(),
            compaction: None,
            supports_native_compaction_v2: true,
            websocket: false,
        })
        .unwrap_err();
        assert!(matches!(err, CodexPolicyError::HostNotAllowed(_)));
        assert!(!err.to_string().contains(pool_secret.expose_secret()));
    }

    let huge = "x".repeat(100_000);
    assert_eq!(
        rewrite_turn_metadata_installation_id(&huge, "pool-install-uuid-99").unwrap_err(),
        CodexPolicyError::InstallationIdUnavailable
    );

    let crlf_forwarded = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::CallerForward {
            bearer: SecretString::new("caller-token"),
            chatgpt_account_id: Some("acct-1".to_owned()),
            agent_assertion: None,
            account_routing_override: None,
        },
        require_pool_account: false,
        incoming_headers: OrderedHeaders::from_pairs([("x-codex-turn-state", "ok\r\nEvil: 1")]),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: json!({ "model": "gpt-5.4" }),
        compaction: None,
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .unwrap_err();
    assert!(matches!(
        crlf_forwarded,
        CodexPolicyError::InvalidHeaderControlBytes(_)
    ));

    let crlf_assertion = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::CallerForward {
            bearer: SecretString::new("caller-token"),
            chatgpt_account_id: Some("acct-1".to_owned()),
            agent_assertion: Some(SecretString::new("assert\r\nX-Evil: 1")),
            account_routing_override: None,
        },
        require_pool_account: false,
        incoming_headers: OrderedHeaders::new(),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: json!({ "model": "gpt-5.4" }),
        compaction: None,
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .unwrap_err();
    assert!(matches!(
        crlf_assertion,
        CodexPolicyError::InvalidHeaderControlBytes(_)
    ));
}

#[test]
fn p15_38_codex_compaction_v1_v2_and_websocket_framing() {
    assert!(is_canonical_codex_responses_url(
        CODEX_RESPONSES_COMPACT_URL
    ));

    let v1 = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::CallerForward {
            bearer: SecretString::new("caller-token"),
            chatgpt_account_id: Some("acct-1".to_owned()),
            agent_assertion: Some(SecretString::new("assert-1")),
            account_routing_override: Some("direct".to_owned()),
        },
        require_pool_account: false,
        incoming_headers: OrderedHeaders::from_pairs([("x-codex-turn-state", "ts-1")]),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: json!({ "model": "gpt-5.4", "input": [] }),
        compaction: Some(CompactionVersion::V1),
        supports_native_compaction_v2: true,
        websocket: false,
    })
    .unwrap();
    assert_eq!(v1.url, CODEX_RESPONSES_COMPACT_URL);
    assert_eq!(
        v1.compaction_mode,
        Some(CompactionFramingMode::NativeV1Endpoint)
    );
    assert_eq!(
        v1.headers.get_case_insensitive(AGENT_ASSERTION_HEADER),
        Some("assert-1")
    );

    let v2_routed = build_codex_request(&CodexRequestPolicyInput {
        base_url: OPENAI_API_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::OfficialApiKey {
            api_key: SecretString::new("sk-official-123"),
        },
        require_pool_account: false,
        incoming_headers: OrderedHeaders::new(),
        operator_headers: OrderedHeaders::new(),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: json!({
            "model": "gpt-5.4",
            "tools": [{"type": "function", "name": "bash"}],
            "tool_choice": "required",
            "input": [
                { "type": "message", "role": "user", "content": [{ "type": "input_image", "image_url": "data:image/png;base64,AA==" }] },
                { "type": "additional_tools", "tools": [] },
                { "type": "compaction_trigger" }
            ]
        }),
        compaction: Some(CompactionVersion::V2),
        supports_native_compaction_v2: false,
        websocket: false,
    })
    .unwrap();
    assert_eq!(
        v2_routed.compaction_mode,
        Some(CompactionFramingMode::RoutedV2Fallback)
    );
    assert!(v2_routed.body.get("tools").is_none());
    assert!(v2_routed.body.get("tool_choice").is_none());
    let input_items = v2_routed.body["input"].as_array().unwrap();
    assert_eq!(input_items.len(), 2);
    assert_eq!(
        input_items[0]["content"][0]["text"],
        json!("[image omitted for compaction]")
    );

    let ws = build_codex_request(&CodexRequestPolicyInput {
        base_url: CODEX_FORWARD_BASE_URL.to_owned(),
        authority: CodexTokenAuthority::CallerForward {
            bearer: SecretString::new("caller-token"),
            chatgpt_account_id: None,
            agent_assertion: None,
            account_routing_override: None,
        },
        require_pool_account: false,
        incoming_headers: OrderedHeaders::from_pairs([
            ("x-openai-internal-codex-responses-lite", "true"),
            ("x-codex-turn-state", "ts-ws-1"),
        ]),
        operator_headers: OrderedHeaders::from_pairs([("chatgpt-account-id", "stale-op-acct")]),
        model: "gpt-5.4".to_owned(),
        service_tier: None,
        body: json!({ "model": "gpt-5.4", "stream": true }),
        compaction: Some(CompactionVersion::V2),
        supports_native_compaction_v2: true,
        websocket: true,
    })
    .unwrap();
    assert_eq!(ws.url, CODEX_RESPONSES_WS_URL);
    assert_eq!(
        ws.headers.get_case_insensitive("openai-beta"),
        Some(CODEX_WS_BETA)
    );
    assert!(!ws.headers.has_case_insensitive("content-type"));
    assert!(!ws.headers.has_case_insensitive("chatgpt-account-id"));
    assert_eq!(ws.body["type"], json!("response.create"));
    assert!(ws.body.get("stream").is_none());
    assert_eq!(
        ws.body["client_metadata"]["ws_request_header_x_openai_internal_codex_responses_lite"],
        json!("true")
    );
    assert_eq!(
        ws.body["client_metadata"]["x-codex-turn-state"],
        json!("ts-ws-1")
    );

    let encoded = encode_compaction_summary("Checkpoint summary: step 3 complete.");
    assert!(encoded.starts_with("ocx1:"));
    assert_eq!(
        decode_compaction_summary(&encoded).as_deref(),
        Some("Checkpoint summary: step 3 complete.")
    );
    assert_eq!(decode_compaction_summary("ocx1:AA=A"), None);
    assert_eq!(decode_compaction_summary("opaque-openai-ciphertext"), None);
    let out = build_compact_v1_output(&["first msg".to_owned()], "done");
    assert_eq!(out.len(), 2);
}
