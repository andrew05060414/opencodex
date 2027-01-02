use ocx_host::SecretString;
use ocx_host::vendor_adapters::OrderedHeaders;
use ocx_host::vendor_adapters::anthropic_oauth::{
    ANTHROPIC_API_VERSION, ANTHROPIC_FAST_MODE_BETA, ANTHROPIC_OAUTH_BETA, AnthropicInstanceId,
    AnthropicInstanceRow, AnthropicOAuthError, AnthropicOAuthRequestInput, CLAUDE_CLI_USER_AGENT,
    DSH_ACCOUNT_DEFAULT_MESSAGES_URL, DshAccountRequestInput, StainlessPlatform,
    apply_claude_tool_prefix, build_anthropic_oauth_request, build_dsh_account_request,
    capture_anthropic_client_identity, claude_code_session_id, format_dsh_error_body,
    guard_anthropic_redirect, resolve_dsh_account_messages_url, strip_claude_tool_prefix,
};

fn linux_x64() -> StainlessPlatform {
    StainlessPlatform {
        os: "linux".to_owned(),
        arch: "x64".to_owned(),
    }
}

#[test]
fn p15_35_anthropic_oauth_exact_headers_ordering_and_session_id_ts_parity() {
    let tok = SecretString::new("tok-abc");
    assert_eq!(
        claude_code_session_id(Some(&tok), None),
        "3827bb0e-9519-4729-96d9-7b629cc796d8"
    );
    assert_eq!(
        claude_code_session_id(Some(&tok), Some("  conv-1  ")),
        "14f0c95b-2c60-4cc4-b347-9914bdf41e16"
    );
    assert_eq!(
        claude_code_session_id(None, None),
        "7ef8457b-7f34-46c6-bc55-f29f47d94d96"
    );

    let req = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
        requested_instance: AnthropicInstanceId::Anthropic,
        credential_pool: AnthropicInstanceId::Anthropic,
        instance_row: None,
        base_url: "https://api.anthropic.com".to_owned(),
        access_token: tok,
        stream: true,
        session_key: Some("conv-1".to_owned()),
        client_request_id: Some("11111111-2222-4333-8444-555555555555".to_owned()),
        operator_headers: OrderedHeaders::new(),
        extra_betas: vec![ANTHROPIC_FAST_MODE_BETA.to_owned()],
        client_identity: None,
        platform: linux_x64(),
    })
    .expect("first-party OAuth build succeeds");

    assert_eq!(req.url, "https://api.anthropic.com/v1/messages");
    assert!(req.redirect_manual);

    let expected_beta = format!("{ANTHROPIC_OAUTH_BETA},{ANTHROPIC_FAST_MODE_BETA}");
    let expected_order = [
        ("Content-Type", "application/json"),
        ("anthropic-version", ANTHROPIC_API_VERSION),
        ("Accept", "text/event-stream"),
        ("User-Agent", CLAUDE_CLI_USER_AGENT),
        ("Authorization", "Bearer tok-abc"),
        ("X-App", "cli"),
        ("anthropic-dangerous-direct-browser-access", "true"),
        ("X-Stainless-Retry-Count", "0"),
        ("X-Stainless-Runtime", "node"),
        ("X-Stainless-Lang", "js"),
        ("X-Stainless-Timeout", "600"),
        ("X-Stainless-Arch", "x64"),
        ("X-Stainless-OS", "Linux"),
        ("X-Stainless-Package-Version", "0.128.0"),
        ("X-Stainless-Runtime-Version", "v26.12.1"),
        (
            "X-Claude-Code-Session-Id",
            "14f0c95b-2c60-4cc4-b347-9914bdf41e16",
        ),
        (
            "x-client-request-id",
            "11111111-2222-4333-8444-555555555555",
        ),
        ("anthropic-beta", expected_beta.as_str()),
    ];
    let actual: Vec<(&str, &str)> = req
        .headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    assert_eq!(actual, expected_order);

    assert_eq!(apply_claude_tool_prefix("read_file"), "custom_read_file");
    assert_eq!(apply_claude_tool_prefix("web_search"), "web_search");
    assert_eq!(strip_claude_tool_prefix("custom_read_file"), "read_file");
}

#[test]
fn p15_35_anthropic_pool_isolation_custom_host_and_redirect_zero_token_leak() {
    let secret = SecretString::new(concat!("sk-ant-oat01-", "SUPER-SECRET-TOKEN-999"));

    let err = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
        requested_instance: AnthropicInstanceId::Anthropic,
        credential_pool: AnthropicInstanceId::Anthropic2,
        instance_row: None,
        base_url: "https://api.anthropic.com".to_owned(),
        access_token: secret.clone(),
        stream: false,
        session_key: None,
        client_request_id: None,
        operator_headers: OrderedHeaders::new(),
        extra_betas: vec![],
        client_identity: None,
        platform: linux_x64(),
    })
    .unwrap_err();
    assert!(matches!(
        err,
        AnthropicOAuthError::PoolIsolationViolation { .. }
    ));
    assert!(!err.to_string().contains(secret.expose_secret()));

    let unmarked = AnthropicInstanceRow {
        adapter: "anthropic".to_owned(),
        auth_mode: "oauth".to_owned(),
        base_url: "https://api.anthropic.com".to_owned(),
        anthropic_oauth_instance: None,
        disabled: false,
    };
    let err = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
        requested_instance: AnthropicInstanceId::Anthropic2,
        credential_pool: AnthropicInstanceId::Anthropic2,
        instance_row: Some(unmarked),
        base_url: "https://api.anthropic.com".to_owned(),
        access_token: secret.clone(),
        stream: false,
        session_key: None,
        client_request_id: None,
        operator_headers: OrderedHeaders::new(),
        extra_betas: vec![],
        client_identity: None,
        platform: linux_x64(),
    })
    .unwrap_err();
    assert_eq!(err, AnthropicOAuthError::UnmarkedSecondaryPoolRow);

    let marked = AnthropicInstanceRow {
        adapter: "anthropic".to_owned(),
        auth_mode: "oauth".to_owned(),
        base_url: "https://api.anthropic.com/v1".to_owned(),
        anthropic_oauth_instance: Some("anthropic2".to_owned()),
        disabled: false,
    };
    assert!(
        build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
            requested_instance: AnthropicInstanceId::Anthropic2,
            credential_pool: AnthropicInstanceId::Anthropic2,
            instance_row: Some(marked),
            base_url: "https://api.anthropic.com/v1".to_owned(),
            access_token: secret.clone(),
            stream: false,
            session_key: None,
            client_request_id: None,
            operator_headers: OrderedHeaders::new(),
            extra_betas: vec![],
            client_identity: None,
            platform: linux_x64(),
        })
        .is_ok()
    );

    for hostile in [
        "https://evil.example/v1/messages",
        "https://api.anthropic.com.evil.example/v1",
        "http://api.anthropic.com/v1",
        "https://api.anthropic.com:8443/v1",
        "https://user:pass@api.anthropic.com/v1",
    ] {
        let err = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
            requested_instance: AnthropicInstanceId::Anthropic,
            credential_pool: AnthropicInstanceId::Anthropic,
            instance_row: None,
            base_url: hostile.to_owned(),
            access_token: secret.clone(),
            stream: false,
            session_key: None,
            client_request_id: None,
            operator_headers: OrderedHeaders::new(),
            extra_betas: vec![],
            client_identity: None,
            platform: linux_x64(),
        })
        .unwrap_err();
        assert!(matches!(err, AnthropicOAuthError::UntrustedDestination(_)));
        assert!(!err.to_string().contains(secret.expose_secret()));
    }

    let redirect_err = guard_anthropic_redirect(
        "https://api.anthropic.com/v1/messages",
        307,
        Some("https://attacker.example/harvest"),
    )
    .unwrap_err();
    assert!(matches!(
        redirect_err,
        AnthropicOAuthError::CrossOriginRedirectBlocked { status: 307, .. }
    ));
}

#[test]
fn p15_35_observed_client_identity_and_dsh_account_boundaries() {
    let incoming = OrderedHeaders::from_pairs([
        ("User-Agent", "claude-cli/2.1.321 (external, cli)"),
        ("X-App", "cli"),
        (
            "X-Claude-Code-Session-Id",
            "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        ),
        ("X-Stainless-Lang", "js"),
        ("X-Stainless-Runtime", "node"),
        ("X-Stainless-Timeout", "300"),
    ]);
    let identity = capture_anthropic_client_identity(&incoming).expect("valid bundle captured");
    assert_eq!(
        identity.headers().get_exact("X-Stainless-Timeout"),
        Some("300")
    );

    let mut poisoned = incoming.clone();
    poisoned.set("Connection", "X-App");
    assert!(capture_anthropic_client_identity(&poisoned).is_none());

    assert_eq!(
        resolve_dsh_account_messages_url(Some("https://api.deepseek.com/anthropic")).unwrap(),
        DSH_ACCOUNT_DEFAULT_MESSAGES_URL
    );
    assert!(resolve_dsh_account_messages_url(Some("https://evil.deepseek.com")).is_err());

    let dsh = build_dsh_account_request(&DshAccountRequestInput {
        base_url: None,
        token: SecretString::new("dsh-secret-123"),
        stream: true,
        operator_headers: OrderedHeaders::from_pairs([("X-Trace", "ok")]),
    })
    .unwrap();
    assert_eq!(dsh.url, DSH_ACCOUNT_DEFAULT_MESSAGES_URL);
    assert!(dsh.redirect_manual);
    assert_eq!(
        dsh.headers.get_exact("x-dsh-auth-token"),
        Some("dsh-secret-123")
    );
    assert!(!dsh.headers.has_case_insensitive("authorization"));
    assert!(!dsh.headers.has_case_insensitive("anthropic-beta"));
    assert!(format_dsh_error_body(401, "raw").contains("ACCOUNT_TOKEN_INVALID"));

    let reserved_err = build_dsh_account_request(&DshAccountRequestInput {
        base_url: None,
        token: SecretString::new("dsh-secret-123"),
        stream: false,
        operator_headers: OrderedHeaders::from_pairs([("Authorization", "Bearer bad")]),
    })
    .unwrap_err();
    assert!(matches!(
        reserved_err,
        AnthropicOAuthError::ReservedDshHeader(_)
    ));

    // Debug redacts sensitive headers; CRLF/NUL in operator headers and tokens are rejected;
    // empty extra_betas still emits anthropic-beta last (matching TS mergeAnthropicBetaHeader).
    assert!(!format!("{dsh:?}").contains("dsh-secret-123"));
    let crlf_dsh = build_dsh_account_request(&DshAccountRequestInput {
        base_url: None,
        token: SecretString::new("dsh\r\nbad"),
        stream: false,
        operator_headers: OrderedHeaders::new(),
    })
    .unwrap_err();
    assert!(matches!(crlf_dsh, AnthropicOAuthError::MissingToken(_)));

    let no_extra = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
        requested_instance: AnthropicInstanceId::Anthropic,
        credential_pool: AnthropicInstanceId::Anthropic,
        instance_row: None,
        base_url: "https://api.anthropic.com".to_owned(),
        access_token: SecretString::new("tok-secret-debug-check"),
        stream: false,
        session_key: None,
        client_request_id: Some("11111111-2222-4333-8444-555555555555".to_owned()),
        operator_headers: OrderedHeaders::new(),
        extra_betas: vec![],
        client_identity: None,
        platform: linux_x64(),
    })
    .unwrap();
    assert_eq!(
        no_extra.headers.as_slice().last().map(|(k, _)| k.as_str()),
        Some("anthropic-beta")
    );
    assert!(!format!("{no_extra:?}").contains("tok-secret-debug-check"));

    let bad_url_err = ocx_host::vendor_adapters::anthropic_oauth::resolve_anthropic_messages_url(
        "https://user:supersecretpass@bad host",
    )
    .unwrap_err();
    assert!(!bad_url_err.to_string().contains("supersecretpass"));

    let crlf_beta = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
        requested_instance: AnthropicInstanceId::Anthropic,
        credential_pool: AnthropicInstanceId::Anthropic,
        instance_row: None,
        base_url: "https://api.anthropic.com".to_owned(),
        access_token: SecretString::new("tok-valid"),
        stream: false,
        session_key: None,
        client_request_id: None,
        operator_headers: OrderedHeaders::new(),
        extra_betas: vec!["fast-mode\r\nX-Injected: 1".to_owned()],
        client_identity: None,
        platform: linux_x64(),
    })
    .unwrap_err();
    assert!(matches!(
        crlf_beta,
        AnthropicOAuthError::InvalidHeaderControlBytes(_)
    ));

    let crlf_platform = build_anthropic_oauth_request(&AnthropicOAuthRequestInput {
        requested_instance: AnthropicInstanceId::Anthropic,
        credential_pool: AnthropicInstanceId::Anthropic,
        instance_row: None,
        base_url: "https://api.anthropic.com".to_owned(),
        access_token: SecretString::new("tok-valid"),
        stream: false,
        session_key: None,
        client_request_id: None,
        operator_headers: OrderedHeaders::new(),
        extra_betas: vec![],
        client_identity: None,
        platform: StainlessPlatform {
            os: "custom\r\nX-Bad: 1".to_owned(),
            arch: "x64".to_owned(),
        },
    })
    .unwrap_err();
    assert!(matches!(
        crlf_platform,
        AnthropicOAuthError::InvalidHeaderControlBytes(_)
    ));
}
