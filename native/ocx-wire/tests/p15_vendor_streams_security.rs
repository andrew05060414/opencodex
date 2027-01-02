//! C-Gate R1 security, redaction, bypass-resistance, and parity regression tests
//! for P15-42, P15-43, and P15-44.

use std::collections::BTreeMap;

use ocx_wire::json_doc::JsonDoc;
use ocx_wire::vendor_streams::kiro_eventstream::{EventStreamError, crc32, decode_message};
use ocx_wire::vendor_streams::kiro_retry::{
    classify_kiro_event_error, classify_kiro_http_error, classify_kiro_stream_error,
};
use ocx_wire::vendor_streams::ollama_cloud::{
    OllamaNativeStreamDecoder, OllamaPolicyError, OllamaStreamError, decode_ollama_native_response,
    ollama_native_endpoint_kind, validate_ollama_remote_request,
};
use ocx_wire::vendor_streams::redact::{redact_secret_string, sanitize_upstream_error_text};
use ocx_wire::vendor_streams::workbuddy_command::{
    COMMAND_CODE_REFUSAL_MAX_BYTES, CommandCodeRefusal, CommandCodeStreamDecoder,
    CommandCodeStreamError, CommandCodeStreamEvent, REMOTE_POLICY_MAX_DEPTH,
    RemoteRequestPolicyError, classify_command_code_refusal, format_workbuddy_error,
    validate_remote_request_policy,
};
use ocx_wire::vendor_streams::zed::{
    ZedProvider, ZedStreamDecoder, ZedStreamError, ZedStreamEvent, native_terminal_payload,
};
use ocx_wire::vendor_streams::{BoundedLineSplitter, LineLimits, LineSplitError};

fn build_raw_frame(headers_bytes: &[u8], payload: &[u8]) -> Vec<u8> {
    let total = 12 + headers_bytes.len() + payload.len() + 4;
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(headers_bytes.len() as u32).to_be_bytes());
    let prelude_crc = crc32(&frame[..8]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(headers_bytes);
    frame.extend_from_slice(payload);
    let msg_crc = crc32(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    frame
}

#[test]
fn remote_policy_blocks_case_snake_nested_and_header_bypasses_without_false_positives() {
    let clean_doc = JsonDoc::parse_str(
        r#"{"config":{"date":"2027-01-02"},"params":{"model":"m","messages":[{"role":"user","content":"read workingDir and memory"}],"tools":[{"name":"inspect","input_schema":{"properties":{"workingDir":{"type":"string"},"structure":{"type":"array"},"memory":{"type":"string"}}}}]}}"#,
    )
    .expect("clean with legitimate params.messages and params.tools");
    assert!(
        validate_remote_request_policy(
            true,
            &[("content-type", "application/json")],
            clean_doc.root().as_object().unwrap()
        )
        .is_ok()
    );

    // Every case/snake/nested bypass vector MUST fail closed when is_remote == true.
    for payload in [
        r#"{"Config":{"workingDir":"/srv/repo"}}"#,
        r#"{"config":{"WORKINGDIR":"/srv/repo"}}"#,
        r#"{"config":{"GitStatus":"M .env"}}"#,
        r#"{"Memory":"private notes"}"#,
        r#"{"config":{"working_dir":"/srv/repo"}}"#,
        r#"{"config":{"git_status":"M .env"}}"#,
        r#"{"config":{"current_branch":"secret"}}"#,
        r#"{"project_context":{"memory":"private"}}"#,
        r#"{"config":{"git":{"currentBranch":"secret","gitStatus":"M .env"}}}"#,
        r#"{"metadata":{"workingDir":"/srv/repo"}}"#,
        r#"{"params":{"workingDir":"/srv/repo"}}"#,
        r#"{"params":{"_tools":{"workingDir":"/srv/repo"}}}"#,
        r#"{"params":{"m-e-s-s-a-g-e-s":{"gitStatus":"M .env"}}}"#,
        r#"{"_params_":{"messages":{"workingDir":"/srv/repo"}}}"#,
        r#"{"Params":{"tools":{"workingDir":"/srv/repo"}}}"#,
        r#"{"items":[{"git_metadata":{"branch":"main"}}]}"#,
    ] {
        let doc = JsonDoc::parse_str(payload).expect("parse bypass vector");
        assert!(
            validate_remote_request_policy(true, &[], doc.root().as_object().unwrap()).is_err(),
            "expected remote policy to reject {payload}"
        );
    }

    // Header separator and alias variants MUST fail closed.
    for hdr in [
        "x_project_slug",
        "X-Project-Slug",
        "x-cwd",
        "x_cwd",
        "x-repo-root",
        "x-git-repo",
        "x-workspace-dir",
        "x-project-root",
    ] {
        assert!(
            matches!(
                validate_remote_request_policy(
                    true,
                    &[(hdr, "repo")],
                    clean_doc.root().as_object().unwrap()
                ),
                Err(RemoteRequestPolicyError::ForbiddenLocalHeader { .. })
            ),
            "expected remote policy to reject header {hdr}"
        );
    }

    // Excessive nesting depth fails closed.
    let mut deep = r#"{"ok":true}"#.to_owned();
    for _ in 0..(REMOTE_POLICY_MAX_DEPTH + 4) {
        deep = format!(r#"{{"wrap":{deep}}}"#);
    }
    let deep_doc = JsonDoc::parse_str(&deep).expect("parse deep");
    assert_eq!(
        validate_remote_request_policy(true, &[], deep_doc.root().as_object().unwrap()),
        Err(RemoteRequestPolicyError::DepthLimitExceeded {
            max_depth: REMOTE_POLICY_MAX_DEPTH,
        })
    );
}

#[test]
fn zed_and_kiro_redact_secrets_jwts_arns_and_home_paths_even_without_explicit_credentials() {
    let jwt = [
        "eyJ",
        "hbGciOiJI",
        "UzI1NiJ9.",
        "eyJzdWIiOi",
        "IxMjM0NTY3",
        "ODkwIn0.",
        "sig12345",
    ]
    .concat();
    let sk = ["sk-", "live1234", "567890ab"].concat();
    let arn = [
        "arn:",
        "aws:codewhisperer:us-east-1:",
        "123456789012",
        ":profile/AAA",
    ]
    .concat();
    let home_path = ["/", "ho", "me/alice/project/secret.rs"].concat();

    // ZedStreamDecoder WITHOUT .with_credentials() must still scrub JWTs, Bearer tokens, and sk- keys.
    let mut dec = ZedStreamDecoder::new(ZedProvider::OpenAi);
    let status_line = format!(
        r#"{{"status":{{"failed":{{"message":"auth failed for Bearer {jwt} and {sk}"}}}}}}"#
    );
    let err = dec
        .push_bytes(format!("{status_line}\n").as_bytes())
        .unwrap_err();
    match err {
        ZedStreamError::UpstreamStatusFailed { message } => {
            assert!(!message.contains(&jwt));
            assert!(!message.contains(&sk));
            assert!(message.contains("[REDACTED]"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Zed diagnostic response.failed scrubs error strings, removes error.metadata, and accepts [DONE].
    let mut dec = ZedStreamDecoder::new(ZedProvider::OpenAi);
    let diag = format!(
        r#"{{"event":{{"type":"response.failed","response":{{"error":{{"message":"bad x-api-key: {sk}","metadata":{{"raw":"{jwt}"}}}}}}}}}}"#
    );
    let evs = dec
        .push_bytes(format!("{diag}\ndata: [DONE]\n").as_bytes())
        .expect("diagnostic event");
    dec.finish().expect("clean finish");
    assert_eq!(evs.len(), 1);
    let resp_err = evs[0]
        .payload()
        .get("response")
        .and_then(|v| v.as_object())
        .and_then(|r| r.get("error"))
        .and_then(|v| v.as_object())
        .expect("response.error");
    assert!(resp_err.get("metadata").is_none());
    let msg = resp_err.get("message").and_then(|v| v.as_str()).unwrap();
    assert!(!msg.contains(&sk));
    assert!(msg.contains("[REDACTED]"));

    // Zed externally-tagged stream_ended and [DONE] synthesize terminals when needed.
    let mut dec = ZedStreamDecoder::new(ZedProvider::Anthropic);
    let evs = dec
        .push_bytes(b"{\"status\":{\"stream_ended\":{}}}\n")
        .expect("externally-tagged stream_ended");
    dec.finish().expect("finish");
    assert_eq!(
        evs,
        vec![ZedStreamEvent::SyntheticTerminal(native_terminal_payload(
            ZedProvider::Anthropic
        ))]
    );

    let mut dec = ZedStreamDecoder::new(ZedProvider::XAi);
    let evs = dec.push_bytes(b"data: [DONE]\n").expect("[DONE]");
    dec.finish().expect("finish");
    assert_eq!(
        evs,
        vec![ZedStreamEvent::SyntheticTerminal(native_terminal_payload(
            ZedProvider::XAi
        ))]
    );

    // Kiro error classifiers sanitize secrets, AWS ARNs, and user home paths.
    let raw_payload =
        format!(r#"{{"message":"failed at {home_path} using {arn} and Bearer {jwt}"}}"#);
    let stream_err = classify_kiro_stream_error(&BTreeMap::new(), &raw_payload, false);
    assert!(!stream_err.message.contains("alice"));
    assert!(!stream_err.message.contains(&arn));
    assert!(!stream_err.message.contains(&jwt));
    assert!(stream_err.message.contains("[USER]"));
    assert!(stream_err.message.contains("[REDACTED]"));
}

#[test]
fn kiro_event_error_handles_bracketed_messages_monthly_quota_and_http_400_parity() {
    // Message starting with '[' must not be discarded by JSON parsing.
    let before =
        classify_kiro_event_error(None, Some("[ThrottlingException] too many requests"), false);
    assert_eq!(before.status, 429);
    assert_eq!(before.code, "rate_limit_exceeded");
    assert!(before.retryable);

    let after =
        classify_kiro_event_error(None, Some("[ThrottlingException] too many requests"), true);
    assert_eq!(after.status, 429);
    assert!(!after.retryable);

    // Event error carrying MONTHLY_REQUEST_COUNT is non-retryable insufficient_quota.
    let monthly = classify_kiro_event_error(Some("MONTHLY_REQUEST_COUNT"), Some("limit"), false);
    assert_eq!(monthly.code, "insufficient_quota");
    assert!(!monthly.retryable);

    // HTTP 400 with MONTHLY_REQUEST_COUNT preserves 400 invalid_request_error parity with TS kiro-errors.ts.
    let http_400 = classify_kiro_http_error(
        400,
        &BTreeMap::new(),
        r#"{"reason":"MONTHLY_REQUEST_COUNT","message":"limit reached"}"#,
    );
    assert_eq!(http_400.status, 400);
    assert_eq!(http_400.code, "invalid_request_error");
    assert!(!http_400.retryable);
}

#[test]
fn ollama_policy_rejects_full_credential_headers_bad_urls_ports_and_non_image_uris() {
    for hdr in [
        "Password",
        "Client-Secret",
        "Session-Token",
        "Copilot-Session-Token",
        "Profile-Arn",
        "Exa-Api-Key",
    ] {
        assert_eq!(
            validate_ollama_remote_request(
                "http://remote.example/api",
                Some("key"),
                false,
                true,
                &[(hdr, "val")],
                false,
                &[]
            ),
            Err(OllamaPolicyError::PlaintextRemoteCredential),
            "expected {hdr} on plaintext remote HTTP to be rejected"
        );
    }

    for bad_url in [
        "http://evil.example\\foo/api",
        "http://evil.example\r\nX-Hdr: 1/api",
        "http://evil.example:99999/api",
        "http://evil.example:0/api",
        "http://evil.example:+8080/api",
        "http://bad host/api",
    ] {
        assert_eq!(
            ollama_native_endpoint_kind(bad_url),
            Err(OllamaPolicyError::InvalidBaseUrl),
            "expected malformed URL {bad_url:?} to be rejected"
        );
    }

    for bad_img in [
        "file:///etc/passwd",
        "ftp://example.com/a.png",
        "data:text/html;base64,PGgxPk88L2gxPg==",
    ] {
        assert_eq!(
            validate_ollama_remote_request(
                "https://ollama.com/api",
                Some("key"),
                true,
                false,
                &[],
                false,
                &[bad_img]
            ),
            Err(OllamaPolicyError::RemoteImageUrlUnsupported),
            "expected non-image URI {bad_img:?} to be rejected"
        );
    }
    assert!(
        validate_ollama_remote_request(
            "https://ollama.com/api",
            Some("key"),
            true,
            false,
            &[],
            false,
            &["data:image/png;base64,iVBORw0KGgo=", "iVBORw0KGgo="]
        )
        .is_ok()
    );
}

#[test]
fn splitter_split_crlf_and_p2_parity_boundaries() {
    // Exact-limit line with CRLF split across chunk boundary succeeds under default cap == cap.
    let mut splitter = BoundedLineSplitter::new(LineLimits::new(8, 8));
    assert!(
        splitter
            .push_bytes(b"12345678\r")
            .expect("buffered cr")
            .is_empty()
    );
    assert_eq!(
        splitter.push_bytes(b"\n").expect("nl completes"),
        vec!["12345678"]
    );
    assert_eq!(splitter.finish(), Ok(None));

    // Exact-limit line with trailing '\r' followed by non-'\n' fails closed.
    let mut splitter = BoundedLineSplitter::new(LineLimits::new(8, 8));
    assert!(splitter.push_bytes(b"12345678\r").unwrap().is_empty());
    assert_eq!(
        splitter.push_bytes(b"x"),
        Err(LineSplitError::BufferLimitExceeded {
            actual: 10,
            limit: 8,
        })
    );

    // Command Code null fallbacks (input:null -> args, totalUsage:null -> usage) & no-sep failure reasons.
    let mut dec = CommandCodeStreamDecoder::new();
    let evs = dec
        .push_bytes(
            concat!(
                r#"{"type":"tool-call","toolCallId":"c1","toolName":"f","input":null,"args":{"k":1}}"#,
                "\n",
                r#"{"type":"finish","finishReason":"stop","totalUsage":null,"usage":{"inputTokens":2,"outputTokens":3}}"#,
                "\n"
            )
            .as_bytes(),
        )
        .expect("null fallback");
    assert_eq!(
        evs[0],
        CommandCodeStreamEvent::ToolCall {
            id: "c1".to_owned(),
            name: "f".to_owned(),
            arguments_json: r#"{"k":1}"#.to_owned(),
        }
    );
    assert!(matches!(
        evs[1],
        CommandCodeStreamEvent::Done {
            usage: Some(ref u),
            ..
        } if u.input_tokens == 2 && u.output_tokens == 3
    ));
    let mut dec = CommandCodeStreamDecoder::new();
    assert!(matches!(
        dec.push_bytes(b"{\"type\":\"finish\",\"finishReason\":\"networkerror\"}\n"),
        Err(CommandCodeStreamError::UpstreamError { .. })
    ));

    // Ollama buffered response requires message object, and stream finish rejects late non-NL data.
    assert!(matches!(
        decode_ollama_native_response(b"{\"done\":true}", 1024, true),
        Err(OllamaStreamError::MalformedPayload(_))
    ));
    let mut dec = OllamaNativeStreamDecoder::new();
    dec.push_bytes(b"{\"done\":true}\n{\"late\":1}")
        .expect("first line done");
    assert_eq!(dec.finish(), Err(OllamaStreamError::DataAfterTerminal));

    // Command Code refusal > 8 KiB passes through; WorkBuddy accepts stringified error code.
    let huge_credits = format!(
        r#"{{"success":false,"error":{{"code":"BAD_REQUEST","message":"You have insufficient credits to make this request. {}"}}}}"#,
        "x".repeat(COMMAND_CODE_REFUSAL_MAX_BYTES)
    );
    assert_eq!(
        classify_command_code_refusal(400, true, &huge_credits),
        CommandCodeRefusal::PassThrough
    );
    assert!(format_workbuddy_error(400, r#"{"code":"11128"}"#).contains("11128"));

    // EventStream negative header boundaries: TimestampOutOfRange, extended years, bad UTF-8, truncated header.
    let mut hdr = vec![2, b't', b's', 8];
    hdr.extend_from_slice(&(8_640_000_000_000_001i64).to_be_bytes());
    assert!(matches!(
        decode_message(&build_raw_frame(&hdr, b"")),
        Err(EventStreamError::TimestampOutOfRange { .. })
    ));

    let mut neg_ts = vec![2, b't', b's', 8];
    neg_ts.extend_from_slice(&(-62_167_219_200_001i64).to_be_bytes());
    let decoded = decode_message(&build_raw_frame(&neg_ts, b"")).expect("pre-0 year");
    assert_eq!(decoded.header("ts"), Some("-000001-12-31T23:59:59.999Z"));

    let bad_utf8 = build_raw_frame(&[1, 0xff, 0], b"");
    assert_eq!(
        decode_message(&bad_utf8),
        Err(EventStreamError::InvalidUtf8 { field: "name" })
    );
    let trunc_hdr = build_raw_frame(&[1, b'k', 7, 0, 10, b'a'], b"");
    assert_eq!(
        decode_message(&trunc_hdr),
        Err(EventStreamError::TruncatedHeader {
            field: "string value",
        })
    );
}

#[test]
fn redact_and_stream_errors_handle_multibyte_utf8_idtoken_and_root_paths_without_panicking() {
    let jwt = [
        "eyJ",
        "hbGciOiJI",
        "UzI1NiJ9.",
        "eyJzdWIiOi",
        "IxMjM0NTY3",
        "ODkwIn0.",
        "sig12345",
    ]
    .concat();
    let home_path = ["/", "ho", "me/alice/x"].concat();
    let root_path = ["/", "ro", "ot/.ssh/id_rsa"].concat();

    for sample in ["é", "12345é", "Authorization: 12345é", "…", "—", "한😀"] {
        let _ = redact_secret_string(sample);
        let _ = sanitize_upstream_error_text(sample);
    }

    let utf8_mixed =
        format!("오류 — Bearer {jwt} idtoken=tok_secret_98765 {home_path} {root_path} 한😀");
    let sanitized = sanitize_upstream_error_text(&utf8_mixed);
    assert!(sanitized.contains("오류 —"));
    assert!(sanitized.contains("한😀"));
    assert!(!sanitized.contains(&jwt));
    assert!(!sanitized.contains("tok_secret_98765"));
    assert!(!sanitized.contains("alice"));
    assert!(!sanitized.contains("id_rsa"));
    assert!(sanitized.contains("[REDACTED]"));
    assert!(sanitized.contains("[USER]"));
    assert!(sanitized.contains("[REDACTED_PATH]"));

    let mut zed = ZedStreamDecoder::new(ZedProvider::OpenAi);
    let zed_line = format!(
        r#"{{"status":{{"failed":{{"message":"오류 — Bearer {jwt} idtoken=tok_secret_98765 한😀"}}}}}}"#
    );
    let zed_err = zed
        .push_bytes(format!("{zed_line}\n").as_bytes())
        .unwrap_err();
    match zed_err {
        ZedStreamError::UpstreamStatusFailed { message } => {
            assert!(message.contains("오류 —"));
            assert!(message.contains("한😀"));
            assert!(!message.contains(&jwt));
            assert!(!message.contains("tok_secret_98765"));
        }
        other => panic!("unexpected zed error: {other:?}"),
    }

    let kiro_payload =
        format!(r#"{{"message":"오류 — Bearer {jwt} {home_path} {root_path} 한😀"}}"#);
    let kiro_err = classify_kiro_stream_error(&BTreeMap::new(), &kiro_payload, false);
    assert!(kiro_err.message.contains("오류 —"));
    assert!(kiro_err.message.contains("한😀"));
    assert!(!kiro_err.message.contains(&jwt));
    assert!(!kiro_err.message.contains("alice"));
    assert!(!kiro_err.message.contains("id_rsa"));
}
