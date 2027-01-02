//! P15-42 (Ollama-Cloud, WorkBuddy-AI, Command-Code) bounded NDJSON,
//! zero-pre-terminal tool dispatch, and remote-request isolation tests.

use ocx_wire::json_doc::JsonDoc;
use ocx_wire::vendor_streams::ollama_cloud::{
    OLLAMA_MAX_PENDING_TOOL_CALLS, OllamaEndpointKind, OllamaNativeStreamDecoder,
    OllamaPolicyError, OllamaStreamError, OllamaStreamEvent, OllamaUsage,
    decode_ollama_native_response, ollama_native_chat_url, ollama_native_endpoint_kind,
    validate_ollama_remote_request,
};
use ocx_wire::vendor_streams::workbuddy_command::{
    CommandCodeRefusal, CommandCodeStreamDecoder, CommandCodeStreamError, CommandCodeStreamEvent,
    RemoteRequestPolicyError, WORKBUDDY_HEADER_MAX_LEN, WorkBuddyPolicyError,
    classify_command_code_refusal, format_workbuddy_error, is_valid_workbuddy_header_value,
    normalize_workbuddy_tool_parameters, validate_remote_request_policy,
    validate_workbuddy_destination,
};
use ocx_wire::vendor_streams::{BoundedLineSplitter, LineLimits, LineSplitError};

#[test]
fn bounded_ndjson_splitter_accepts_large_multi_line_chunk_and_rejects_oversized_line_or_buffer() {
    let mut splitter = BoundedLineSplitter::new(LineLimits::new(32, 32));
    // Single 100-byte chunk with 4 lines each <= 25 bytes succeeds despite chunk > 32.
    let multi = format!(
        "{}\n{}\n{}\n{}\n",
        "a".repeat(24),
        "b".repeat(24),
        "c".repeat(24),
        "d".repeat(24)
    );
    assert!(multi.len() > 32);
    let lines = splitter.push_bytes(multi.as_bytes()).expect("valid lines");
    assert_eq!(lines.len(), 4);
    assert_eq!(splitter.finish(), Ok(None));

    // Single line 1 byte over limit fails closed.
    let mut splitter = BoundedLineSplitter::new(LineLimits::new(32, 32));
    let over_line = format!("{}\n", "x".repeat(33));
    assert_eq!(
        splitter.push_bytes(over_line.as_bytes()),
        Err(LineSplitError::LineLimitExceeded {
            actual: 33,
            limit: 32,
        })
    );
    assert_eq!(
        splitter.push_bytes(b"ok\n"),
        Err(LineSplitError::StreamFailed)
    );

    // Incomplete residual exceeding buffer cap fails closed before newline arrives.
    let mut splitter = BoundedLineSplitter::new(LineLimits::new(64, 16));
    assert!(splitter.push_bytes(b"0123456789").unwrap().is_empty());
    assert_eq!(
        splitter.push_bytes(b"abcdefg"),
        Err(LineSplitError::BufferLimitExceeded {
            actual: 17,
            limit: 16,
        })
    );

    // Invalid UTF-8 fails closed.
    let mut splitter = BoundedLineSplitter::new(LineLimits::new(64, 64));
    assert!(matches!(
        splitter.push_bytes(b"\xff\xfe\n"),
        Err(LineSplitError::InvalidUtf8 { valid_up_to: 0 })
    ));
}

#[test]
fn ollama_cloud_never_dispatches_tool_calls_before_done_true() {
    let tool_frame = r#"{"model":"glm","message":{"role":"assistant","content":"","tool_calls":[{"id":"call_1","type":"function","function":{"index":0,"name":"shell","arguments":{"cmd":"ls"}}}]},"done":false}"#;

    // 1. Streaming tool call with done:false emits ONLY Heartbeat; EOF without done:true drops it.
    let mut dec = OllamaNativeStreamDecoder::new();
    let events = dec
        .push_bytes(format!("{tool_frame}\n").as_bytes())
        .expect("buffered tool call");
    assert_eq!(events, vec![OllamaStreamEvent::Heartbeat]);
    assert_eq!(dec.pending_tool_call_count(), 1);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OllamaStreamEvent::ToolCall { .. }))
    );
    assert_eq!(
        dec.finish(),
        Err(OllamaStreamError::MissingTerminalDone { saw_partial: true })
    );
    assert_eq!(dec.pending_tool_call_count(), 0);

    // 2. Upstream error after buffered tool call drops it with ZERO tool dispatch.
    let mut dec = OllamaNativeStreamDecoder::new();
    let ev1 = dec
        .push_bytes(format!("{tool_frame}\n").as_bytes())
        .expect("buffered");
    assert_eq!(ev1, vec![OllamaStreamEvent::Heartbeat]);
    let err = dec
        .push_bytes(b"{\"error\":{\"message\":\"upstream crashed\"}}\n")
        .unwrap_err();
    assert_eq!(
        err,
        OllamaStreamError::UpstreamError("upstream crashed".to_owned())
    );
    assert_eq!(dec.pending_tool_call_count(), 0);

    // 3. Confirmed done:true flushes tool calls in arrival order, then emits Done with usage.
    let mut dec = OllamaNativeStreamDecoder::new();
    let first = dec
        .push_bytes(
            concat!(
                r#"{"message":{"role":"assistant","thinking":"plan"},"done":false}"#,
                "\n",
                r#"{"message":{"role":"assistant","tool_calls":[{"type":"function","function":{"index":0,"name":"lookup","arguments":{"q":"a"}}}]},"done":false}"#,
                "\n",
                r#"{"message":{"role":"assistant","tool_calls":[{"id":"call_a","type":"function","function":{"index":0,"name":"lookup","arguments":{"q":"ab"}}}]},"done":false}"#,
                "\n",
            )
            .as_bytes(),
        )
        .expect("pre-terminal frames");
    assert_eq!(
        first,
        vec![
            OllamaStreamEvent::ThinkingDelta("plan".to_owned()),
            OllamaStreamEvent::Heartbeat,
            OllamaStreamEvent::Heartbeat,
        ]
    );
    let final_evs = dec
        .push_bytes(
            concat!(
                r#"{"message":{"role":"assistant","content":""},"done":true,"done_reason":"length","prompt_eval_count":10,"prompt_eval_cached_count":4,"eval_count":6}"#,
                "\n",
            )
            .as_bytes(),
        )
        .expect("terminal frame");
    assert_eq!(
        final_evs,
        vec![
            OllamaStreamEvent::ToolCall {
                id: "call_a".to_owned(),
                name: "lookup".to_owned(),
                arguments_json: r#"{"q":"ab"}"#.to_owned(),
            },
            OllamaStreamEvent::Done {
                usage: Some(OllamaUsage {
                    input_tokens: 10,
                    output_tokens: 6,
                    cached_input_tokens: Some(4),
                }),
                stop_reason: Some("max_tokens".to_owned()),
            },
        ]
    );
    assert!(dec.finish().expect("clean finish").is_empty());

    // Data after terminal done:true fails closed.
    let mut dec = OllamaNativeStreamDecoder::new();
    dec.push_bytes(b"{\"done\":true}\n").expect("done");
    assert_eq!(
        dec.push_bytes(b"{\"message\":{\"content\":\"late\"}}\n"),
        Err(OllamaStreamError::DataAfterTerminal)
    );
}

#[test]
fn ollama_cloud_buffered_response_parallel_limit_and_pending_cap() {
    // Buffered response suppresses text & tool calls unless done:true.
    for bad in [
        r#"{"message":{"role":"assistant","content":"hi","tool_calls":[{"id":"c1","function":{"name":"f","arguments":{}}}]},"done":false}"#,
        r#"{"message":{"role":"assistant","content":"hi"}}"#,
        r#"{"message":{"role":"assistant","content":"hi"},"done":"yes"}"#,
    ] {
        assert!(matches!(
            decode_ollama_native_response(bad.as_bytes(), 4096, true),
            Err(OllamaStreamError::MalformedPayload(_))
        ));
    }

    let ok = r#"{"message":{"role":"assistant","content":"hi","tool_calls":[{"id":"c1","function":{"name":"f","arguments":{"x":1}}}]},"done":true,"done_reason":"stop"}"#;
    let events = decode_ollama_native_response(ok.as_bytes(), 4096, true).expect("valid buffered");
    assert_eq!(events.len(), 4);
    assert_eq!(events[0], OllamaStreamEvent::TextDelta("hi".to_owned()));
    assert_eq!(events[1], OllamaStreamEvent::Heartbeat);
    assert_eq!(
        events[2],
        OllamaStreamEvent::ToolCall {
            id: "c1".to_owned(),
            name: "f".to_owned(),
            arguments_json: r#"{"x":1}"#.to_owned(),
        }
    );
    assert!(matches!(events[3], OllamaStreamEvent::Done { .. }));

    // parallel_tool_calls: false rejects a second distinct tool call.
    let mut dec = OllamaNativeStreamDecoder::with_limits(LineLimits::new(4096, 4096), false);
    let two_calls = r#"{"message":{"role":"assistant","tool_calls":[{"id":"a","function":{"name":"f1","arguments":{}}},{"id":"b","function":{"name":"f2","arguments":{}}}]},"done":false}"#;
    assert_eq!(
        dec.push_bytes(format!("{two_calls}\n").as_bytes()),
        Err(OllamaStreamError::ParallelToolCallsDisabled)
    );

    // Pending tool calls capped at 128.
    let mut dec = OllamaNativeStreamDecoder::new();
    for i in 0..OLLAMA_MAX_PENDING_TOOL_CALLS {
        let line = format!(
            r#"{{"message":{{"role":"assistant","tool_calls":[{{"id":"c{i}","function":{{"name":"f","arguments":{{}}}}}}]}},"done":false}}"#
        );
        dec.push_bytes(format!("{line}\n").as_bytes())
            .expect("within 128");
    }
    let overflow = r#"{"message":{"role":"assistant","tool_calls":[{"id":"c_over","function":{"name":"f","arguments":{}}}]},"done":false}"#;
    assert_eq!(
        dec.push_bytes(format!("{overflow}\n").as_bytes()),
        Err(OllamaStreamError::PendingToolCallLimitExceeded { limit: 128 })
    );
}

#[test]
fn ollama_cloud_remote_url_and_security_policy() {
    assert_eq!(
        ollama_native_endpoint_kind("https://ollama.com/v1"),
        Ok(OllamaEndpointKind::Cloud)
    );
    assert_eq!(
        ollama_native_chat_url("https://ollama.com/v1"),
        Ok("https://ollama.com/api/chat".to_owned())
    );
    assert_eq!(
        ollama_native_endpoint_kind("http://127.0.0.1:11434/v1"),
        Ok(OllamaEndpointKind::Local)
    );
    assert_eq!(
        ollama_native_endpoint_kind("https://www.ollama.com/v1"),
        Err(OllamaPolicyError::RejectedCloudAlias)
    );
    assert_eq!(
        ollama_native_endpoint_kind("http://ollama.com/api"),
        Err(OllamaPolicyError::CloudRequiresHttps)
    );
    assert_eq!(
        ollama_native_endpoint_kind("https://ollama.com:8443/api"),
        Err(OllamaPolicyError::CloudRejectsNonDefaultPort)
    );
    assert_eq!(
        validate_ollama_remote_request(
            "http://remote.example/api",
            Some("key"),
            true,
            false,
            &[],
            false,
            &[]
        ),
        Err(OllamaPolicyError::PlaintextRemoteCredential)
    );
    assert_eq!(
        validate_ollama_remote_request(
            "https://ollama.com/api",
            Some("key"),
            true,
            false,
            &[],
            true,
            &[]
        ),
        Err(OllamaPolicyError::CloudStructuredOutputUnsupported)
    );
    assert_eq!(
        validate_ollama_remote_request(
            "https://ollama.com/api",
            Some("key"),
            true,
            false,
            &[],
            false,
            &["https://evil.example/img.png"]
        ),
        Err(OllamaPolicyError::RemoteImageUrlUnsupported)
    );
    assert_eq!(
        validate_ollama_remote_request(
            "https://ollama.com/api",
            Some("forward"),
            true,
            false,
            &[],
            false,
            &[]
        ),
        Err(OllamaPolicyError::ForwardedAuthUnsupported)
    );
}

#[test]
fn workbuddy_destination_schema_and_error_contracts() {
    assert!(validate_workbuddy_destination("https://www.workbuddy.ai/v2").is_ok());
    assert!(validate_workbuddy_destination("https://www.workbuddy.ai/v2/chat/completions").is_ok());
    for bad in [
        "http://www.workbuddy.ai/v2",
        "https://other.example/v2",
        "https://www.workbuddy.ai:8443/v2",
        "https://user@www.workbuddy.ai/v2",
        "https://www.workbuddy.ai/v2?x=1",
        "https://www.workbuddy.ai/evil",
    ] {
        assert_eq!(
            validate_workbuddy_destination(bad),
            Err(WorkBuddyPolicyError::InvalidDestination)
        );
    }

    assert!(is_valid_workbuddy_header_value(
        "uid-123",
        WORKBUDDY_HEADER_MAX_LEN
    ));
    assert!(!is_valid_workbuddy_header_value(
        "",
        WORKBUDDY_HEADER_MAX_LEN
    ));
    assert!(!is_valid_workbuddy_header_value(
        "bad value",
        WORKBUDDY_HEADER_MAX_LEN
    ));
    assert!(!is_valid_workbuddy_header_value(
        "bad\r\n",
        WORKBUDDY_HEADER_MAX_LEN
    ));

    let schema_doc = JsonDoc::parse_str(
        r#"{"anyOf":[{"properties":{"x":{"enum":[1,"one"]},"y":{"items":[{"type":"String"},false],"pattern":"a\\0b\\\\0"}}}],"default":{"type":"String"}}"#,
    )
    .expect("schema");
    let normalized = normalize_workbuddy_tool_parameters(schema_doc.root()).expect("normalize");
    assert_eq!(
        normalized.get("type").and_then(|v| v.as_str()),
        Some("object")
    );
    assert!(normalized.get("anyOf").is_none());
    let serialized = ocx_wire::json_doc::JsonValue::Object(normalized).to_json_string();
    assert!(serialized.contains("\"anyOf\""));
    assert!(serialized.contains("\"type\":\"string\""));
    assert!(serialized.contains("\\u0000"));

    // Depth cap 64 rejects overly nested schemas.
    let mut deep = "{\"type\":\"object\"}".to_owned();
    for _ in 0..70 {
        deep = format!("{{\"items\":{deep}}}");
    }
    let deep_doc = JsonDoc::parse_str(&deep).expect("parse deep");
    assert_eq!(
        normalize_workbuddy_tool_parameters(deep_doc.root()),
        Err(WorkBuddyPolicyError::SchemaDepthExceeded { max_depth: 64 })
    );

    assert!(format_workbuddy_error(400, r#"{"code":11128,"msg":"secret"}"#).contains("11128"));
    assert!(format_workbuddy_error(403, r#"{"code":11140}"#).contains("11140"));
    assert!(format_workbuddy_error(402, r#"{"code":14018}"#).contains("14018"));
    assert!(!format_workbuddy_error(401, "fixture-secret-tok").contains("fixture-secret-tok"));
}

#[test]
fn command_code_bounded_ndjson_zero_pre_terminal_tools_and_remote_policy_isolation() {
    // 1. Tool calls stay buffered until clean finish; EOF / error / failure finishReason drop them.
    let call =
        r#"{"type":"tool-call","toolCallId":"call_1","toolName":"lookup","input":{"q":"x"}}"#;
    let mut dec = CommandCodeStreamDecoder::new();
    let pre = dec
        .push_bytes(format!("data: {call}\n").as_bytes())
        .expect("buffered");
    assert!(pre.is_empty());
    assert_eq!(dec.pending_tool_call_count(), 1);
    assert_eq!(dec.finish(), Err(CommandCodeStreamError::TruncatedStream));
    assert_eq!(dec.pending_tool_call_count(), 0);

    // finishReason: "other" without rawFinishReason fails as truncated and drops tool calls.
    let mut dec = CommandCodeStreamDecoder::new();
    dec.push_bytes(format!("{call}\n").as_bytes()).unwrap();
    assert_eq!(
        dec.push_bytes(b"{\"type\":\"finish\",\"finishReason\":\"other\"}\n"),
        Err(CommandCodeStreamError::TruncatedStream)
    );

    // finishReason: "connection_error" fails closed and drops tool calls.
    let mut dec = CommandCodeStreamDecoder::new();
    dec.push_bytes(format!("{call}\n").as_bytes()).unwrap();
    assert!(matches!(
        dec.push_bytes(b"{\"type\":\"finish\",\"finishReason\":\"connection_error\"}\n"),
        Err(CommandCodeStreamError::UpstreamError { .. })
    ));

    // Clean finish flushes buffered tool calls and stops before unread trailing junk.
    let mut dec = CommandCodeStreamDecoder::new();
    let wire = format!(
        "{call}\n{{\"type\":\"finish\",\"finishReason\":\"other\",\"rawFinishReason\":\"pause_turn\",\"totalUsage\":{{\"inputTokens\":7,\"outputTokens\":3}}}}\n{{\"type\":\"error\",\"error\":\"late\"}}\n"
    );
    let evs = dec.push_bytes(wire.as_bytes()).expect("clean finish");
    assert_eq!(evs.len(), 2);
    assert_eq!(
        evs[0],
        CommandCodeStreamEvent::ToolCall {
            id: "call_1".to_owned(),
            name: "lookup".to_owned(),
            arguments_json: r#"{"q":"x"}"#.to_owned(),
        }
    );
    assert!(matches!(
        evs[1],
        CommandCodeStreamEvent::Done {
            stop_reason: Some(ref sr),
            ..
        } if sr == "pause_turn"
    ));
    assert!(dec.finish().expect("clean finish").is_empty());

    // Bounded NDJSON cap enforcement on Command Code stream.
    let mut dec = CommandCodeStreamDecoder::with_limits(LineLimits::new(32, 32));
    assert!(matches!(
        dec.push_bytes(format!("{}\n", "a".repeat(33)).as_bytes()),
        Err(CommandCodeStreamError::LineLimitExceeded {
            actual: 33,
            limit: 32
        })
    ));

    // Refusal classification (oauth vs key, plan refusal, strict semver upgrade_required).
    let credits = r#"{"success":false,"error":{"code":"BAD_REQUEST","message":"You have insufficient credits to make this request."}}"#;
    assert_eq!(
        classify_command_code_refusal(400, true, credits),
        CommandCodeRefusal::InsufficientCredits {
            rewritten_status: 429
        }
    );
    assert_eq!(
        classify_command_code_refusal(400, false, credits),
        CommandCodeRefusal::PassThrough
    );
    assert_eq!(
        classify_command_code_refusal(
            403,
            true,
            r#"{"success":false,"error":{"code":"FORBIDDEN","message":"MODEL_NOT_IN_PLAN: pro only"}}"#
        ),
        CommandCodeRefusal::ModelNotInPlan {
            rewritten_status: 400
        }
    );
    assert_eq!(
        classify_command_code_refusal(
            403,
            true,
            r#"{"success":false,"error":{"code":"upgrade_required","minVersion":"2.4.1-rc.1"}}"#
        ),
        CommandCodeRefusal::UpgradeRequired {
            rewritten_status: 400,
            min_version: Some("2.4.1-rc.1".to_owned()),
        }
    );
    assert_eq!(
        classify_command_code_refusal(
            403,
            true,
            r#"{"success":false,"error":{"code":"upgrade_required","minVersion":"2.4.1-rate_limit"}}"#
        ),
        CommandCodeRefusal::UpgradeRequired {
            rewritten_status: 400,
            min_version: None,
        }
    );

    // Remote-request policy MUST reject local workspace/git/project-context metadata injection!
    let clean_doc = JsonDoc::parse_str(
        r#"{"config":{"date":"2027-01-02"},"memory":"","taste":null,"skills":null,"params":{"model":"m"}}"#,
    )
    .expect("clean");
    assert!(
        validate_remote_request_policy(
            true,
            &[("content-type", "application/json")],
            clean_doc.root().as_object().unwrap()
        )
        .is_ok()
    );
    assert_eq!(
        validate_remote_request_policy(
            true,
            &[("x-project-slug", "secret-repo")],
            clean_doc.root().as_object().unwrap()
        ),
        Err(RemoteRequestPolicyError::ForbiddenLocalHeader {
            header: "x-project-slug".to_owned(),
        })
    );
    for (injected, expected_path) in [
        (
            r#"{"config":{"workingDir":"/srv/example/repo"}}"#,
            "config.workingDir",
        ),
        (
            r#"{"config":{"isGitRepo":true,"currentBranch":"main"}}"#,
            "config.isGitRepo",
        ),
        (
            r#"{"config":{"gitStatus":"M secret.env"}}"#,
            "config.gitStatus",
        ),
        (
            r#"{"config":{"recentCommits":["abc123 init"]}}"#,
            "config.recentCommits",
        ),
        (
            r#"{"config":{"structure":["src","secrets"]}}"#,
            "config.structure",
        ),
    ] {
        let doc = JsonDoc::parse_str(injected).expect("parse injected");
        assert_eq!(
            validate_remote_request_policy(true, &[], doc.root().as_object().unwrap()),
            Err(RemoteRequestPolicyError::ForbiddenLocalWorkspaceField {
                path: expected_path.to_owned(),
            })
        );
        // Same payload is allowed on explicit local (non-remote) requests.
        assert!(
            validate_remote_request_policy(false, &[], doc.root().as_object().unwrap()).is_ok()
        );
    }
    let ctx_injected = JsonDoc::parse_str(r#"{"memory":"AGENTS.md private notes"}"#).unwrap();
    assert_eq!(
        validate_remote_request_policy(true, &[], ctx_injected.root().as_object().unwrap()),
        Err(RemoteRequestPolicyError::ForbiddenLocalProjectContext {
            field: "memory".to_owned(),
        })
    );
}
