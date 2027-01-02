use std::fs;
use std::path::PathBuf;

use ocx_host::vendor_adapters::OrderedHeaders;
use ocx_host::vendor_adapters::github_copilot::{
    Copilot401Decision, Copilot401Phase, Copilot401RetryGuard, CopilotAutoAdapter, CopilotModelRow,
    GITHUB_COPILOT_API_VERSION, GITHUB_COPILOT_DEFAULT_API_BASE, GITHUB_COPILOT_DEFAULT_HOST,
    GithubCopilotError, build_github_device_verify_url, copilot_requires_auto,
    github_copilot_endpoints, is_allowed_github_device_verify_url, normalize_github_copilot_host,
    resolve_copilot_api_base_url, resolve_github_copilot_transport, select_copilot_auto_route,
    validate_copilot_api_base_url,
};
use ocx_host::vendor_adapters::xai_kimi_muse::{
    InboundWireKind, KIMI_CLI_VERSION, MUSE_USER_AGENT, VendorAuthMode, WireFormat,
    XAI_CONV_ID_HEADER, XAI_GROK_CLI_BASE_URL, XAI_REQ_ID_HEADER, XAI_TOKEN_AUTH_HEADER,
    XaiDeltaMode, XaiDeltaNormalizer, derive_xai_conv_id, is_xai_grok_cli_responses_destination,
    is_xai_responses_destination, kimi_common_headers, load_or_create_kimi_device_id,
    muse_static_headers, normalize_xai_tool_parameters, resolve_xai_transport,
    select_vendor_wire_format, validate_muse_api_key_format,
};
use serde_json::json;

#[test]
fn p15_40_xai_delta_normalization_kimi_device_id_and_model_wire_selection() {
    assert_eq!(
        derive_xai_conv_id("cache-key-123"),
        "318a71fe2016c3adafbe416212362435"
    );
    assert!(is_xai_responses_destination("https://api.x.ai/v1"));
    assert!(is_xai_responses_destination("https://us.api.x.ai/v1"));
    assert!(is_xai_grok_cli_responses_destination(XAI_GROK_CLI_BASE_URL));
    assert!(!is_xai_grok_cli_responses_destination(
        "https://api.x.ai/v1"
    ));

    let mut public_norm = XaiDeltaNormalizer::for_base_url("https://api.x.ai/v1");
    assert_eq!(public_norm.mode(), XaiDeltaMode::IncrementalPublicApi);
    let mut public_out = String::new();
    for chunk in ["ha", "ha"] {
        if let Some(d) = public_norm.normalize_delta(0, 0, chunk) {
            public_out.push_str(&d);
        }
    }
    assert_eq!(public_out, "haha");

    let mut proxy_norm = XaiDeltaNormalizer::for_base_url(XAI_GROK_CLI_BASE_URL);
    assert_eq!(proxy_norm.mode(), XaiDeltaMode::CumulativeProxy);
    let mut proxy_out = String::new();
    for snap in ["ha", "ha", "haha", "haha!"] {
        if let Some(d) = proxy_norm.normalize_delta(0, 0, snap) {
            proxy_out.push_str(&d);
        }
    }
    assert_eq!(proxy_out, "haha!");
    assert_eq!(proxy_norm.accumulated_text(0, 0), "haha!");

    let xai = resolve_xai_transport(
        "https://api.x.ai/v1",
        true,
        Some("cache-key-123"),
        &OrderedHeaders::new(),
        Some("pinned-req-1"),
    );
    assert_eq!(xai.base_url, XAI_GROK_CLI_BASE_URL);
    assert_eq!(xai.delta_mode, XaiDeltaMode::CumulativeProxy);
    assert_eq!(
        xai.headers.get_exact(XAI_CONV_ID_HEADER),
        Some("318a71fe2016c3adafbe416212362435")
    );
    assert_eq!(
        xai.headers.get_exact(XAI_REQ_ID_HEADER),
        Some("pinned-req-1")
    );
    assert_eq!(
        xai.headers.get_exact(XAI_TOKEN_AUTH_HEADER),
        Some("xai-grok-cli")
    );

    let flattened = normalize_xai_tool_parameters(&json!({
        "oneOf": [
            { "type": "object", "properties": { "mode": { "const": "auto" }, "v": { "type": "string" } }, "required": ["mode", "v"] },
            { "type": "object", "properties": { "mode": { "type": "integer" }, "v": { "type": "string" } }, "required": ["mode", "v"] }
        ]
    }))
    .expect("disjoint literal-vs-type root union flattens cleanly");
    assert_eq!(flattened["type"], json!("object"));
    assert!(flattened["properties"]["mode"].get("anyOf").is_some());

    assert_eq!(
        select_vendor_wire_format(
            "xai",
            "grok-5-beta",
            InboundWireKind::Responses,
            VendorAuthMode::OAuth
        ),
        WireFormat::OpenAiResponses
    );
    assert_eq!(
        select_vendor_wire_format(
            "xai",
            "grok-5-beta",
            InboundWireKind::Chat,
            VendorAuthMode::Key
        ),
        WireFormat::OpenAiChat
    );
    assert_eq!(
        select_vendor_wire_format(
            "xai",
            "grok-4.20-multi-agent-0309",
            InboundWireKind::Anthropic,
            VendorAuthMode::Key
        ),
        WireFormat::OpenAiResponses
    );
    assert_eq!(
        select_vendor_wire_format(
            "kimi",
            "kimi-k2",
            InboundWireKind::Responses,
            VendorAuthMode::OAuth
        ),
        WireFormat::OpenAiChat
    );
    assert_eq!(
        select_vendor_wire_format(
            "kimi-responses",
            "kimi-k2",
            InboundWireKind::Responses,
            VendorAuthMode::OAuth
        ),
        WireFormat::OpenAiResponses
    );
    assert_eq!(
        select_vendor_wire_format(
            "meta-muse",
            "muse-spark-1.3",
            InboundWireKind::Responses,
            VendorAuthMode::OAuth
        ),
        WireFormat::OpenAiResponses
    );
    assert_eq!(
        select_vendor_wire_format(
            "github-copilot",
            "gpt-5.4",
            InboundWireKind::Responses,
            VendorAuthMode::OAuth
        ),
        WireFormat::OpenAiResponses
    );
    assert_eq!(
        select_vendor_wire_format(
            "github-copilot",
            "claude-sonnet-4",
            InboundWireKind::Responses,
            VendorAuthMode::OAuth
        ),
        WireFormat::OpenAiChat
    );

    let tmp_dir: PathBuf =
        std::env::temp_dir().join(format!("ocx-kimi-device-test-{}-w6r", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    let first_id = load_or_create_kimi_device_id(&tmp_dir).unwrap();
    assert_eq!(first_id.len(), 32);
    assert!(first_id.bytes().all(|b| b.is_ascii_hexdigit()));
    let second_id = load_or_create_kimi_device_id(&tmp_dir).unwrap();
    assert_eq!(first_id, second_id);
    let kh = kimi_common_headers(&first_id, "host-a", "Linux 6.0 x64", "Linux");
    assert_eq!(
        kh.get_exact("User-Agent"),
        Some(format!("KimiCLI/{KIMI_CLI_VERSION}").as_str())
    );
    assert_eq!(kh.get_exact("X-Msh-Device-Id"), Some(first_id.as_str()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let sym_dir = tmp_dir.join("sym-check");
        let _ = fs::create_dir_all(&sym_dir);
        let target = sym_dir.join("outside.txt");
        let _ = fs::write(&target, "not-a-device-id\n");
        let _ = symlink(&target, sym_dir.join("kimi-device-id"));
        assert!(load_or_create_kimi_device_id(&sym_dir).is_err());
    }
    let _ = fs::remove_dir_all(&tmp_dir);

    assert_eq!(
        muse_static_headers().get_exact("User-Agent"),
        Some(MUSE_USER_AGENT)
    );
    assert!(validate_muse_api_key_format(concat!(
        "LLM|",
        "12345|AbCdEfGhIj123"
    )));
    assert!(!validate_muse_api_key_format("sk-not-muse"));
}

#[test]
fn p15_41_github_copilot_per_account_host_allowlist_auto_and_single_401_retry_cap() {
    assert_eq!(
        normalize_github_copilot_host("GITHUB.COM").as_deref(),
        Some(GITHUB_COPILOT_DEFAULT_HOST)
    );
    assert_eq!(
        normalize_github_copilot_host("acme.ghe.com").as_deref(),
        Some("acme.ghe.com")
    );
    assert!(normalize_github_copilot_host("sub.acme.ghe.com").is_none());
    assert!(normalize_github_copilot_host("evil.com").is_none());

    let ghe_ep = github_copilot_endpoints(Some("acme.ghe.com")).unwrap();
    assert_eq!(ghe_ep.default_api_base, "https://copilot-api.acme.ghe.com");
    assert_eq!(
        validate_copilot_api_base_url(
            Some("https://copilot-api.acme.ghe.com"),
            Some("acme.ghe.com")
        )
        .as_deref(),
        Some("https://copilot-api.acme.ghe.com")
    );
    assert!(
        validate_copilot_api_base_url(Some("https://api.githubcopilot.com"), Some("acme.ghe.com"))
            .is_none()
    );
    assert!(
        validate_copilot_api_base_url(
            Some("https://copilot-api.other.ghe.com"),
            Some("acme.ghe.com")
        )
        .is_none()
    );
    assert!(validate_copilot_api_base_url(Some("http://api.githubcopilot.com"), None).is_none());
    assert!(validate_copilot_api_base_url(Some("https://127.0.0.1"), None).is_none());
    assert!(
        resolve_copilot_api_base_url(Some("https://api.githubcopilot.com"), Some("acme.ghe.com"))
            .is_err()
    );

    let transport = resolve_github_copilot_transport(
        true,
        Some("github.com"),
        Some("https://evil.example"),
        None,
        &OrderedHeaders::new(),
    )
    .unwrap();
    assert_eq!(transport.base_url, GITHUB_COPILOT_DEFAULT_API_BASE);
    assert_eq!(
        transport.headers.get_exact("Copilot-Integration-Id"),
        Some("vscode-chat")
    );

    let verify = build_github_device_verify_url("ABCD-1234", Some("acme.ghe.com")).unwrap();
    assert!(is_allowed_github_device_verify_url(
        &verify,
        Some("acme.ghe.com")
    ));
    assert!(!is_allowed_github_device_verify_url(
        &verify,
        Some("github.com")
    ));

    let models = vec![CopilotModelRow {
        id: "gpt-5.4".to_owned(),
        model_picker_enabled: Some(false),
        supported_endpoints: vec!["/responses".to_owned()],
    }];
    assert!(copilot_requires_auto(&models));
    let selected = select_copilot_auto_route(
        &models,
        "sess-token-xyz",
        20_000,
        10_000,
        &["gpt-5.4".to_owned()],
        &["unlisted".to_owned(), "gpt-5.4".to_owned()],
    )
    .unwrap();
    assert_eq!(selected.adapter, CopilotAutoAdapter::OpenAiResponses);
    assert_eq!(selected.api_version, GITHUB_COPILOT_API_VERSION);

    let mut guard = Copilot401RetryGuard::new("acme.ghe.com", true).unwrap();
    assert_eq!(
        guard.evaluate_401(Copilot401Phase::AutoNegotiation, 401, false, false),
        Copilot401Decision::RefreshAndRetryOnce
    );
    assert_eq!(guard.retries_used(), 1);
    assert_eq!(
        guard.evaluate_401(Copilot401Phase::AutoNegotiation, 401, false, false),
        Copilot401Decision::StopRetryCapReached
    );
    assert_eq!(
        guard.evaluate_401(Copilot401Phase::Inference, 401, false, false),
        Copilot401Decision::StopRetryCapReached
    );
    assert!(matches!(
        guard.validate_refreshed_origin(Some("https://api.githubcopilot.com")),
        Err(GithubCopilotError::EndpointOutsideTenant(_))
    ));
    assert_eq!(
        guard
            .validate_refreshed_origin(Some("https://copilot-proxy.acme.ghe.com"))
            .unwrap(),
        "https://copilot-proxy.acme.ghe.com"
    );

    let mut perm_guard = Copilot401RetryGuard::new("github.com", true).unwrap();
    assert_eq!(
        perm_guard.evaluate_401(Copilot401Phase::Inference, 401, true, false),
        Copilot401Decision::StopNotEligible
    );
}
