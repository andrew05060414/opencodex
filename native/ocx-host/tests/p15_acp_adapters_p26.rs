//! Integration & negative security tests for P15-26 (`codebuddy`/`codebuddy-cn`,
//! `qoder`/`qoder-cn`, and `step-cli` stdio frame codec).

use std::collections::BTreeMap;

use ocx_host::acp_adapters::codebuddy_qoder::{
    AdapterRegion, CODEBUDDY_CN_PROFILE, CODEBUDDY_GLOBAL_PROFILE, QODER_CN_PROFILE,
    QODER_GLOBAL_PROFILE, QoderFailureClass, RegionCredential, RegionIsolationError,
    RegionProviderFamily, build_codebuddy_child_env, build_qoder_child_env,
    classify_qoder_vendor_code, is_qoder_cn_quota_pricing_failure,
};
use ocx_host::acp_adapters::step_frames::{
    STEP_MAX_FRAME_BYTES, STEP_PROTOCOL_NAME, STEP_PROTOCOL_VERSION, StepFrame, StepFrameDecoder,
    StepFrameKind, StepProtocolErrorPayload, StepReverseOutcome, StepReverseTurnContext,
    StepViolationCode, encode_step_frame, handle_step_reverse_request, step_request, step_response,
};
use serde_json::json;

#[test]
fn p15_26_codebuddy_and_qoder_strict_region_key_isolation() {
    let mut host = BTreeMap::new();
    host.insert("CODEBUDDY_API_KEY".into(), "host-cb-leak".into());
    host.insert(
        "QODER_PERSONAL_ACCESS_TOKEN".into(),
        "host-qoder-global-leak".into(),
    );
    host.insert(
        "QODERCN_PERSONAL_ACCESS_TOKEN".into(),
        "host-qoder-cn-leak".into(),
    );
    host.insert("OPENAI_API_KEY".into(), "host-openai-leak".into());

    let cb_global_cred = RegionCredential::new(
        RegionProviderFamily::CodeBuddy,
        AdapterRegion::Global,
        "cb-global-key",
    );
    let cb_cn_cred = RegionCredential::new(
        RegionProviderFamily::CodeBuddy,
        AdapterRegion::Cn,
        "cb-cn-key",
    );

    let cb_g_env = build_codebuddy_child_env(
        &CODEBUDDY_GLOBAL_PROFILE,
        &cb_global_cred,
        "https://www.codebuddy.ai",
        &host,
        "/tmp/cb",
    )
    .expect("cb global");
    assert_eq!(
        cb_g_env.get("CODEBUDDY_API_KEY").map(String::as_str),
        Some("cb-global-key")
    );
    assert_eq!(
        cb_g_env
            .get("CODEBUDDY_INTERNET_ENVIRONMENT")
            .map(String::as_str),
        Some("public")
    );
    assert!(!cb_g_env.contains_key("QODER_PERSONAL_ACCESS_TOKEN"));

    let cb_cn_env = build_codebuddy_child_env(
        &CODEBUDDY_CN_PROFILE,
        &cb_cn_cred,
        "https://www.codebuddy.cn",
        &host,
        "/tmp/cb-cn",
    )
    .expect("cb cn");
    assert_eq!(
        cb_cn_env
            .get("CODEBUDDY_INTERNET_ENVIRONMENT")
            .map(String::as_str),
        Some("internal")
    );

    assert!(matches!(
        build_codebuddy_child_env(
            &CODEBUDDY_CN_PROFILE,
            &cb_global_cred,
            "https://www.codebuddy.cn",
            &host,
            "/tmp/cb",
        ),
        Err(RegionIsolationError::CrossRegionCredentialBlocked { .. })
    ));
    assert!(matches!(
        build_codebuddy_child_env(
            &CODEBUDDY_GLOBAL_PROFILE,
            &cb_cn_cred,
            "https://www.codebuddy.ai",
            &host,
            "/tmp/cb",
        ),
        Err(RegionIsolationError::CrossRegionCredentialBlocked { .. })
    ));

    let q_global_cred = RegionCredential::new(
        RegionProviderFamily::Qoder,
        AdapterRegion::Global,
        "q-global-tok",
    );
    let q_cn_cred =
        RegionCredential::new(RegionProviderFamily::Qoder, AdapterRegion::Cn, "q-cn-tok");

    let q_g_env = build_qoder_child_env(
        &QODER_GLOBAL_PROFILE,
        &q_global_cred,
        "https://qoder.com",
        &host,
        "/tmp/q",
    )
    .expect("qoder global");
    assert_eq!(
        q_g_env
            .get("QODER_PERSONAL_ACCESS_TOKEN")
            .map(String::as_str),
        Some("q-global-tok")
    );
    assert!(!q_g_env.contains_key("QODERCN_PERSONAL_ACCESS_TOKEN"));

    let q_cn_env = build_qoder_child_env(
        &QODER_CN_PROFILE,
        &q_cn_cred,
        "https://qoder.cn",
        &host,
        "/tmp/q-cn",
    )
    .expect("qoder cn");
    assert_eq!(
        q_cn_env
            .get("QODERCN_PERSONAL_ACCESS_TOKEN")
            .map(String::as_str),
        Some("q-cn-tok")
    );
    assert!(!q_cn_env.contains_key("QODER_PERSONAL_ACCESS_TOKEN"));

    assert!(matches!(
        build_qoder_child_env(
            &QODER_CN_PROFILE,
            &q_global_cred,
            "https://qoder.cn",
            &host,
            "/tmp/q",
        ),
        Err(RegionIsolationError::CrossRegionCredentialBlocked { .. })
    ));
    assert!(matches!(
        build_qoder_child_env(
            &QODER_GLOBAL_PROFILE,
            &q_global_cred,
            "https://qoder.cn",
            &host,
            "/tmp/q",
        ),
        Err(RegionIsolationError::NonCanonicalBaseUrl { .. })
    ));

    assert!(is_qoder_cn_quota_pricing_failure(
        r#"inference.remoteChat.stream failed (403): {"pricingUrl":"https://qoder.com.cn/pricing","code":403}"#
    ));
    assert!(!is_qoder_cn_quota_pricing_failure(
        r#"inference.remoteChat.stream failed (403): {"pricingUrl":"https://qoder.com.cn/pricing","message":"account banned"}"#
    ));
    assert_eq!(
        classify_qoder_vendor_code(&json!("105")),
        QoderFailureClass::InvalidApiKey
    );
    assert_eq!(
        classify_qoder_vendor_code(&json!("110")),
        QoderFailureClass::InsufficientQuota {
            api_key_recovery: true
        }
    );
    assert_eq!(
        classify_qoder_vendor_code(&json!(114)),
        QoderFailureClass::PermissionDenied
    );
}

#[test]
fn p15_26_step_cli_stdio_frames_split_reads_8mib_limit_and_reverse_requests() {
    let f1 = step_request("req_10", "query.start", Some(json!({ "text": "hi" })));
    let f2 = step_response("req_10", Some(json!({ "ok": true })), None);

    let mut wire = encode_step_frame(&f1, STEP_MAX_FRAME_BYTES).expect("encode f1");
    wire.extend_from_slice(&encode_step_frame(&f2, STEP_MAX_FRAME_BYTES).expect("encode f2"));

    let mut decoder = StepFrameDecoder::with_default_limit();
    let mut decoded = Vec::new();
    for byte in wire {
        decoded.extend(decoder.push(&[byte]).expect("push 1 byte"));
    }
    decoder.end().expect("clean eof");
    assert_eq!(decoded, vec![f1, f2]);

    let mut oversize_dec = StepFrameDecoder::with_default_limit();
    let too_big_len = (STEP_MAX_FRAME_BYTES as u32) + 1;
    let err = oversize_dec
        .push(&too_big_len.to_be_bytes())
        .expect_err("must reject > 8 MiB");
    assert_eq!(err.code, StepViolationCode::FrameTooLarge);
    assert!(oversize_dec.is_closed());
    assert_eq!(
        oversize_dec.push(&[0, 0, 0, 2]).unwrap_err().code,
        StepViolationCode::ProtocolViolation
    );

    let mut tiny_dec = StepFrameDecoder::with_default_limit();
    assert_eq!(
        tiny_dec.push(&1u32.to_be_bytes()).unwrap_err().code,
        StepViolationCode::FrameTooSmall
    );
    assert!(tiny_dec.is_closed());

    let mut eof_dec = StepFrameDecoder::with_default_limit();
    eof_dec.push(&[0, 0, 0]).unwrap();
    assert_eq!(
        eof_dec.end().unwrap_err().code,
        StepViolationCode::IncompleteFrame
    );

    let ambiguous = StepFrame {
        protocol: STEP_PROTOCOL_NAME.into(),
        version: STEP_PROTOCOL_VERSION,
        kind: StepFrameKind::Response,
        id: "r1".into(),
        method: None,
        reply_to: Some("q1".into()),
        session_id: None,
        turn_id: None,
        sequence: None,
        payload: Some(json!({})),
        error: Some(StepProtocolErrorPayload {
            code: "ERR".into(),
            message: "bad".into(),
            retryable: Some(false),
            details: None,
        }),
    };
    assert_eq!(
        encode_step_frame(&ambiguous, STEP_MAX_FRAME_BYTES)
            .unwrap_err()
            .code,
        StepViolationCode::ProtocolViolation
    );

    let mut ctx = StepReverseTurnContext {
        active_session_id: Some("s1".into()),
        active_query_id: Some("q_5".into()),
        active_turn: true,
        declared_wire_tools: [("ocx__read".into(), "read_file".into())]
            .into_iter()
            .collect(),
        ..Default::default()
    };

    let mut perm_req = step_request(
        "req_6",
        "permission.request",
        Some(json!({ "toolName": "ocx__read" })),
    );
    perm_req.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &perm_req) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.reply_to.as_deref(), Some("req_6"));
            assert_eq!(reply.payload.unwrap()["behavior"], "allow");
        }
        other => panic!("expected allow reply, got {other:?}"),
    }

    let mut stale_req = step_request(
        "req_4",
        "permission.request",
        Some(json!({ "toolName": "ocx__read" })),
    );
    stale_req.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &stale_req) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.payload.unwrap()["behavior"], "deny");
        }
        other => panic!("expected deny reply, got {other:?}"),
    }

    let mut non_str_qid = step_request(
        "req_6",
        "permission.request",
        Some(json!({ "toolName": "ocx__read", "queryId": null })),
    );
    non_str_qid.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &non_str_qid) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.payload.unwrap()["behavior"], "deny");
        }
        other => panic!("expected deny on non-string queryId, got {other:?}"),
    }

    let mut non_req_frame = step_response("req_6", Some(json!({ "toolName": "ocx__read" })), None);
    non_req_frame.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &non_req_frame) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.error.unwrap().code, "PROTOCOL_VIOLATION");
        }
        other => panic!("expected protocol violation on non-request frame, got {other:?}"),
    }

    let mut invoke = step_request(
        "req_7",
        "sdk_tool.invoke",
        Some(json!({
            "serverName": "ocx",
            "toolName": "read",
            "toolUseId": " tu_1 ",
            "input": { "p": "a" }
        })),
    );
    invoke.session_id = Some("s1".into());
    assert!(matches!(
        handle_step_reverse_request(&mut ctx, &invoke),
        StepReverseOutcome::HeldToolInvoke { ref call_id, ref resolved_name, .. }
            if call_id == "tu_1" && resolved_name == "read_file"
    ));
    let mut dup_invoke = step_request(
        "req_7",
        "sdk_tool.invoke",
        Some(json!({
            "serverName": "ocx",
            "toolName": "read",
            "toolUseId": "tu_1",
            "input": { "p": "a" }
        })),
    );
    dup_invoke.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &dup_invoke) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.error.unwrap().code, "DUPLICATE_TOOL_CALL_ID");
        }
        other => panic!("expected duplicate refusal, got {other:?}"),
    }

    let mut expired = step_request(
        "req_8",
        "sdk_tool.invoke",
        Some(json!({ "__expired": true })),
    );
    expired.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &expired) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.error.unwrap().code, "TOOL_CALL_EXPIRED");
        }
        other => panic!("expected expiry reply, got {other:?}"),
    }

    let mut unknown = step_request("req_9", "custom.unknown", Some(json!({})));
    unknown.session_id = Some("s1".into());
    match handle_step_reverse_request(&mut ctx, &unknown) {
        StepReverseOutcome::ImmediateReply(reply) => {
            assert_eq!(reply.reply_to.as_deref(), Some("req_9"));
            assert_eq!(reply.payload.unwrap()["behavior"], "deny");
        }
        other => panic!("expected deny reply, got {other:?}"),
    }
}
