//! P15-43 (Kiro AWS EventStream CRC32 + Retry/Refusal Policy) and P15-44
//! (Zed 4-Vendor Wrapped Stream Decoder) integration tests.

use std::collections::BTreeMap;

use ocx_wire::json_doc::JsonDoc;
use ocx_wire::vendor_streams::kiro_eventstream::{
    EventStreamDecoder, EventStreamError, MAX_HEADERS_LEN, MAX_MESSAGE_LEN, crc32, crc32_with_seed,
    decode_message, encode_message,
};
use ocx_wire::vendor_streams::kiro_retry::{
    KIRO_FETCH_SEND_LIMIT, KIRO_REFUSAL_BODY_MAX_BYTES, KiroAttemptBudget,
    KiroAttemptBudgetExhausted, KiroRefusalKind, classify_kiro_event_error,
    classify_kiro_http_error, classify_kiro_refusal, classify_kiro_stream_error,
    is_kiro_account_profile_refusal, is_retryable_kiro_stream_catch_error,
    is_transient_kiro_throttle, kiro_legacy_endpoint_url, should_fallback_to_legacy_endpoint,
    should_retry_pooled_same_account,
};
use ocx_wire::vendor_streams::zed::{
    ZedProvider, ZedStreamDecoder, ZedStreamError, ZedStreamEvent, is_native_terminal_event,
    native_error_payload, native_terminal_payload, normalize_zed_provider, zed_diagnostic_usage,
};

fn refresh_message_crc(frame: &mut [u8]) {
    let total = frame.len();
    let crc = crc32(&frame[..total - 4]);
    frame[total - 4..].copy_from_slice(&crc.to_be_bytes());
}

fn refresh_both_crcs(frame: &mut [u8]) {
    let prelude_crc = crc32(&frame[..8]);
    frame[8..12].copy_from_slice(&prelude_crc.to_be_bytes());
    refresh_message_crc(frame);
}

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
fn kiro_crc32_matches_ieee_and_seeded_vectors() {
    assert_eq!(crc32(b""), 0);
    assert_eq!(crc32(b"hello"), 0x3610_a686);
    assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    assert_eq!(crc32_with_seed(b"", 0xffff_ffff), 0xffff_ffff);
    assert_eq!(crc32_with_seed(b"123456789", 1), 0xdc8f_2d65);
    assert_eq!(crc32_with_seed(b"123456789", 0x1234_5678), 0x01f4_807b);
    assert_eq!(crc32_with_seed(b"123456789", 0xffff_ffff), 0xd202_d277);

    let data = b"123456789";
    for split in 0..=data.len() {
        let prefix = crc32_with_seed(&data[..split], 0x1234_5678);
        assert_eq!(crc32_with_seed(&data[split..], prefix), 0x01f4_807b);
    }
}

#[test]
fn kiro_eventstream_matches_independent_wire_fixture_and_rejects_crc_corruption() {
    let fixture: [u8; 27] = [
        0x00, 0x00, 0x00, 0x1b, 0x00, 0x00, 0x00, 0x06, 0x9b, 0x71, 0xdc, 0xcf, 0x01, 0x78, 0x07,
        0x00, 0x01, 0x79, 0x68, 0x65, 0x6c, 0x6c, 0x6f, 0x7b, 0x87, 0x7b, 0x7b,
    ];
    let encoded = encode_message(&[("x", "y")], b"hello").expect("encode fixture");
    assert_eq!(encoded.as_slice(), &fixture);

    let decoded = decode_message(&fixture).expect("decode fixture");
    assert_eq!(decoded.header("x"), Some("y"));
    assert_eq!(decoded.payload, b"hello");

    // Corrupted prelude byte fails closed with PreludeCrcMismatch.
    let mut bad_prelude = encoded.clone();
    bad_prelude[4] ^= 0xff;
    assert!(matches!(
        decode_message(&bad_prelude),
        Err(EventStreamError::PreludeCrcMismatch { .. })
    ));

    // Corrupted prelude CRC itself fails closed.
    let mut bad_prelude_crc = encoded.clone();
    bad_prelude_crc[11] ^= 0x01;
    assert!(matches!(
        decode_message(&bad_prelude_crc),
        Err(EventStreamError::PreludeCrcMismatch { .. })
    ));

    // Corrupted payload byte fails closed with MessageCrcMismatch.
    let mut bad_payload = encoded.clone();
    let last_payload_idx = bad_payload.len() - 5;
    bad_payload[last_payload_idx] ^= 0xff;
    assert!(matches!(
        decode_message(&bad_payload),
        Err(EventStreamError::MessageCrcMismatch { .. })
    ));

    // Corrupted trailing message CRC fails closed.
    let mut bad_msg_crc = encoded;
    let last_idx = bad_msg_crc.len() - 1;
    bad_msg_crc[last_idx] ^= 0x80;
    assert!(matches!(
        decode_message(&bad_msg_crc),
        Err(EventStreamError::MessageCrcMismatch { .. })
    ));
}

#[test]
fn kiro_eventstream_enforces_frame_and_header_size_caps_early() {
    // Frame below minimum fails on 4-byte prelude check.
    let mut dec = EventStreamDecoder::new();
    let err = dec.push(&15u32.to_be_bytes()).unwrap_err();
    assert_eq!(err, EventStreamError::TotalLengthBelowMinimum { total: 15 });
    assert_eq!(dec.push(b"more"), Err(EventStreamError::DecoderFailed));

    // Oversized total length > 16 MiB fails at 4 bytes without buffering payload.
    let mut dec = EventStreamDecoder::new();
    let err = dec
        .push(&((MAX_MESSAGE_LEN as u32) + 1).to_be_bytes())
        .unwrap_err();
    assert_eq!(
        err,
        EventStreamError::TotalLengthExceedsMaximum {
            total: MAX_MESSAGE_LEN + 1,
            max: MAX_MESSAGE_LEN,
        }
    );

    // Oversized header block > 128 KiB fails at 12-byte prelude before payload arrives.
    let mut prelude = Vec::with_capacity(12);
    prelude.extend_from_slice(&(256u32 * 1024).to_be_bytes());
    prelude.extend_from_slice(&((MAX_HEADERS_LEN as u32) + 1).to_be_bytes());
    prelude.extend_from_slice(&crc32(&prelude[..8]).to_be_bytes());
    let mut dec = EventStreamDecoder::new();
    assert_eq!(
        dec.push(&prelude),
        Err(EventStreamError::HeadersLengthExceedsMaximum {
            headers_len: MAX_HEADERS_LEN + 1,
            max: MAX_HEADERS_LEN,
        })
    );

    // headers_len > total - 16 fails closed even with valid CRCs.
    let mut frame = encode_message(&[("x", "abc")], b"body").expect("encode");
    let total = frame.len() as u32;
    frame[4..8].copy_from_slice(&total.to_be_bytes());
    refresh_both_crcs(&mut frame);
    assert!(matches!(
        decode_message(&frame),
        Err(EventStreamError::HeadersLengthExceedsPayload { .. })
    ));
}

#[test]
fn kiro_eventstream_decodes_all_header_types_and_arbitrary_splits() {
    let mut hdr = Vec::new();
    let push_name = |buf: &mut Vec<u8>, name: &str, ty: u8| {
        buf.push(name.len() as u8);
        buf.extend_from_slice(name.as_bytes());
        buf.push(ty);
    };
    push_name(&mut hdr, "b_true", 0);
    push_name(&mut hdr, "b_false", 1);
    push_name(&mut hdr, "i8", 2);
    hdr.push((-42i8) as u8);
    push_name(&mut hdr, "i16", 3);
    hdr.extend_from_slice(&(-1234i16).to_be_bytes());
    push_name(&mut hdr, "i32", 4);
    hdr.extend_from_slice(&(-100_000i32).to_be_bytes());
    push_name(&mut hdr, "i64", 5);
    hdr.extend_from_slice(&(-9_007_199_254_740_993i64).to_be_bytes());
    push_name(&mut hdr, "bytes", 6);
    hdr.extend_from_slice(&3u16.to_be_bytes());
    hdr.extend_from_slice(b"foo");
    push_name(&mut hdr, "str", 7);
    hdr.extend_from_slice(&5u16.to_be_bytes());
    hdr.extend_from_slice(b"hello");
    push_name(&mut hdr, "ts", 8);
    hdr.extend_from_slice(&1_700_000_000_123i64.to_be_bytes());
    push_name(&mut hdr, "uuid", 9);
    hdr.extend_from_slice(&[
        0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0xfe, 0xdc, 0xba, 0x98, 0x76, 0x54, 0x32,
        0x10,
    ]);

    let frame = build_raw_frame(&hdr, b"{\"ok\":true}");
    let msg = decode_message(&frame).expect("decode all 10 header types");
    assert_eq!(msg.header("b_true"), Some("true"));
    assert_eq!(msg.header("b_false"), Some("false"));
    assert_eq!(msg.header("i8"), Some("-42"));
    assert_eq!(msg.header("i16"), Some("-1234"));
    assert_eq!(msg.header("i32"), Some("-100000"));
    assert_eq!(msg.header("i64"), Some("-9007199254740993"));
    assert_eq!(msg.header("bytes"), Some("Zm9v"));
    assert_eq!(msg.header("str"), Some("hello"));
    assert_eq!(msg.header("ts"), Some("2023-11-14T22:13:20.123Z"));
    assert_eq!(
        msg.header("uuid"),
        Some("01234567-89ab-cdef-fedc-ba9876543210")
    );

    // Every single split boundary decodes cleanly, and trailing partial bytes fail at finish().
    let split_frame = encode_message(&[(":event-type", "assistantResponseEvent")], b"payload")
        .expect("encode split");
    for split in 1..split_frame.len() {
        let mut dec = EventStreamDecoder::new();
        let mut out = dec.push(&split_frame[..split]).expect("first half");
        out.extend(dec.push(&split_frame[split..]).expect("second half"));
        dec.finish().expect("clean eof");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].event_type(), Some("assistantResponseEvent"));
        assert_eq!(out[0].payload, b"payload");
    }

    let mut trunc = EventStreamDecoder::new();
    assert!(
        trunc
            .push(&split_frame[..split_frame.len() - 1])
            .unwrap()
            .is_empty()
    );
    assert!(matches!(
        trunc.finish(),
        Err(EventStreamError::TruncatedEndOfStream { remaining_bytes }) if remaining_bytes == split_frame.len() - 1
    ));

    // Unknown header type fails closed.
    let bad_type = build_raw_frame(&[1, b'k', 10], b"");
    assert_eq!(
        decode_message(&bad_type),
        Err(EventStreamError::UnknownHeaderType { value_type: 10 })
    );
}

#[test]
fn kiro_retry_enforces_18_attempt_cap_and_pooled_legacy_policies() {
    assert_eq!(KIRO_FETCH_SEND_LIMIT, 18);
    let mut budget = KiroAttemptBudget::new();
    for expected in 1..=18 {
        assert_eq!(budget.try_next_attempt(), Ok(expected));
    }
    assert_eq!(budget.remaining_attempts(), 0);
    assert_eq!(
        budget.try_next_attempt(),
        Err(KiroAttemptBudgetExhausted {
            used: 18,
            limit: 18,
        })
    );

    // Custom limit cannot exceed the hard 18-attempt cap.
    let clamped = KiroAttemptBudget::with_limit(99);
    assert_eq!(clamped.max_attempts(), 18);

    assert!(should_retry_pooled_same_account(0, true, 5_000));
    assert!(!should_retry_pooled_same_account(0, true, 5_001));
    assert!(!should_retry_pooled_same_account(1, true, 1_000));
    assert!(!should_retry_pooled_same_account(0, false, 1_000));

    assert_eq!(
        kiro_legacy_endpoint_url("https://runtime.us-east-1.kiro.dev/"),
        Some("https://q.us-east-1.amazonaws.com/".to_owned())
    );
    assert_eq!(
        kiro_legacy_endpoint_url("https://runtime.us-east-1.kiro.dev/extra"),
        None
    );
    assert!(should_fallback_to_legacy_endpoint(404, ""));
    assert!(should_fallback_to_legacy_endpoint(
        400,
        "UnknownOperationException"
    ));
    assert!(!should_fallback_to_legacy_endpoint(400, "bad input"));
}

#[test]
fn kiro_http_200_mid_stream_rate_limit_distinguishes_before_vs_after_output() {
    let mut headers = BTreeMap::new();
    headers.insert(":message-type".to_owned(), "exception".to_owned());
    headers.insert(
        ":exception-type".to_owned(),
        "ThrottlingException".to_owned(),
    );
    let payload = r#"{"message":"Too Many Requests"}"#;

    // Before first emitted output: retryable!
    let before = classify_kiro_stream_error(&headers, payload, false);
    assert_eq!(before.status, 429);
    assert_eq!(before.code, "rate_limit_exceeded");
    assert!(before.retryable);
    assert!(before.note_transient_throttle);

    // After first emitted output: ZERO retries (retryable = false), cooldown still noted.
    let after = classify_kiro_stream_error(&headers, payload, true);
    assert_eq!(after.status, 429);
    assert_eq!(after.code, "rate_limit_exceeded");
    assert!(!after.retryable);
    assert!(after.note_transient_throttle);

    // Event error path enforces the same before/after output boundary.
    let ev_before =
        classify_kiro_event_error(Some("ThrottlingException"), Some("Rate limit"), false);
    let ev_after = classify_kiro_event_error(Some("ThrottlingException"), Some("Rate limit"), true);
    assert!(ev_before.retryable);
    assert!(!ev_after.retryable);

    // Catch path: transport/eventstream truncation is retryable ONLY before output.
    assert!(is_retryable_kiro_stream_catch_error(
        "eventstream: truncated message at end of stream",
        false
    ));
    assert!(!is_retryable_kiro_stream_catch_error(
        "eventstream: truncated message at end of stream",
        true
    ));
    assert!(!is_retryable_kiro_stream_catch_error(
        "invalid Kiro toolUseEvent payload: bad",
        false
    ));
}

#[test]
fn kiro_refusal_distinguishes_suspension_vs_monthly_quota_vs_rate_vs_profile() {
    // Monthly quota exhaustion (400 or 429) is distinct from rate limit and suspension.
    for reason in ["MONTHLY_REQUEST_COUNT", "OVERAGE_REQUEST_LIMIT_EXCEEDED"] {
        let body = format!(r#"{{"reason":"{reason}","message":"limit reached"}}"#);
        assert_eq!(
            classify_kiro_refusal(400, &body),
            KiroRefusalKind::MonthlyQuota
        );
        assert_eq!(
            classify_kiro_refusal(429, &body),
            KiroRefusalKind::MonthlyQuota
        );
        assert_eq!(classify_kiro_refusal(403, &body), KiroRefusalKind::Other);
        assert!(!is_transient_kiro_throttle(429, &BTreeMap::new(), &body));
    }

    // Transient 429 rate limit is distinct from monthly quota.
    let rate_body = r#"{"reason":"USER_REQUEST_RATE_EXCEEDED","message":"slow down"}"#;
    assert_eq!(classify_kiro_refusal(429, rate_body), KiroRefusalKind::Rate);
    assert!(is_transient_kiro_throttle(429, &BTreeMap::new(), rate_body));

    // Account suspension requires HTTP 403 and is distinct from monthly quota.
    assert_eq!(
        classify_kiro_refusal(403, r#"{"reason":"TEMPORARILY_SUSPENDED"}"#),
        KiroRefusalKind::Suspended
    );
    assert_eq!(
        classify_kiro_refusal(400, r#"{"reason":"TEMPORARILY_SUSPENDED"}"#),
        KiroRefusalKind::Other
    );
    for phrase in [
        "temporarily suspended",
        "temporarily is suspended",
        "locked your account",
        "locked it as a",
    ] {
        let body = format!(r#"{{"message":"Your account was {phrase} pending review"}}"#);
        assert_eq!(
            classify_kiro_refusal(403, &body),
            KiroRefusalKind::Suspended
        );
        assert_eq!(classify_kiro_refusal(429, &body), KiroRefusalKind::Rate);
    }

    // Profile refusal (400 ValidationException + Improperly formed request).
    let profile_body = r#"{"reason":"ValidationException","message":"Improperly formed request."}"#;
    assert_eq!(
        classify_kiro_refusal(400, profile_body),
        KiroRefusalKind::Profile
    );
    assert!(is_kiro_account_profile_refusal(400, profile_body));
    assert!(is_kiro_account_profile_refusal(
        400,
        "Provider error 400: Kiro invalid request: ValidationException: Improperly formed request"
    ));
    assert!(!is_kiro_account_profile_refusal(429, profile_body));

    // Oversized > 64 KiB body never convicts an account.
    let huge = format!(
        r#"{{"reason":"TEMPORARILY_SUSPENDED","pad":"{}"}}"#,
        "x".repeat(KIRO_REFUSAL_BODY_MAX_BYTES + 100)
    );
    assert_eq!(classify_kiro_refusal(403, &huge), KiroRefusalKind::Other);
    assert_eq!(classify_kiro_refusal(429, &huge), KiroRefusalKind::Rate);

    // HTTP error classifier maps context_length_exceeded and profileArn cleanly.
    let ctx = classify_kiro_http_error(
        400,
        &BTreeMap::new(),
        r#"{"reason":"CONTENT_LENGTH_EXCEEDS_THRESHOLD"}"#,
    );
    assert_eq!(ctx.code, "context_length_exceeded");
    assert!(!ctx.retryable);
}

#[test]
fn zed_four_vendors_clean_terminals_and_missing_terminal_fail_closed() {
    assert_eq!(
        normalize_zed_provider(Some("Anthropic"), "x"),
        ZedProvider::Anthropic
    );
    assert_eq!(
        normalize_zed_provider(None, "claude-opus-4-8"),
        ZedProvider::Anthropic
    );
    assert_eq!(
        normalize_zed_provider(Some("gemini"), "x"),
        ZedProvider::Google
    );
    assert_eq!(normalize_zed_provider(Some("x-ai"), "x"), ZedProvider::XAi);
    assert_eq!(
        normalize_zed_provider(None, "unknown-model"),
        ZedProvider::OpenAi
    );

    let cases: [(ZedProvider, &str, &str); 4] = [
        (
            ZedProvider::Anthropic,
            r#"{"event":{"type":"content_block_delta","delta":{"text":"hi"}}}"#,
            r#"{"event":{"type":"message_stop"}}"#,
        ),
        (
            ZedProvider::OpenAi,
            r#"{"event":{"type":"response.output_text.delta","delta":"hi"}}"#,
            r#"{"event":{"type":"response.completed","response":{"output":[]}}}"#,
        ),
        (
            ZedProvider::Google,
            r#"{"event":{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}}"#,
            r#"{"event":{"candidates":[{"finishReason":"MAX_TOKENS"}]}}"#,
        ),
        (
            ZedProvider::XAi,
            r#"{"event":{"choices":[{"delta":{"content":"hi"},"finish_reason":""}]}}"#,
            r#"{"event":{"choices":[{"delta":{},"finish_reason":"length"}]}}"#,
        ),
    ];

    for (provider, delta_line, native_terminal_line) in cases {
        // 1. Clean native terminal + clean EOF succeeds without synthesizing a duplicate stop.
        let mut dec = ZedStreamDecoder::new(provider);
        let wire = format!("{delta_line}\n{native_terminal_line}\n");
        let events = dec
            .push_bytes(wire.as_bytes())
            .expect("native terminal stream");
        dec.finish().expect("clean finish with native terminal");
        assert_eq!(events.len(), 2);
        assert!(dec.saw_native_terminal());
        assert!(is_native_terminal_event(provider, events[1].payload()));

        // 2. Native terminal followed by stream_ended preserves native finish reason (no synthetic stop).
        let mut dec = ZedStreamDecoder::new(provider);
        let wire =
            format!("{native_terminal_line}\n{{\"status\":\"stream_ended\"}}\n{{late junk\n");
        let events = dec
            .push_bytes(wire.as_bytes())
            .expect("stream_ended after native terminal");
        dec.finish().expect("finish");
        assert_eq!(events.len(), 1);

        // 3. Explicit stream_ended without native terminal synthesizes vendor terminal.
        let mut dec = ZedStreamDecoder::new(provider);
        let wire = format!("{delta_line}\n{{\"status\":\"stream_ended\"}}\n");
        let events = dec.push_bytes(wire.as_bytes()).expect("synthetic terminal");
        dec.finish().expect("finish synthetic");
        assert_eq!(events.len(), 2);
        assert_eq!(
            events[1],
            ZedStreamEvent::SyntheticTerminal(native_terminal_payload(provider))
        );

        // 4. Missing terminal at EOF MUST fail closed for EVERY vendor format!
        let mut dec = ZedStreamDecoder::new(provider);
        let events = dec
            .push_bytes(format!("{delta_line}\n").as_bytes())
            .expect("delta ok");
        assert_eq!(events.len(), 1);
        let err = dec.finish().unwrap_err();
        assert_eq!(err, ZedStreamError::MissingTerminalEvent { provider });
        assert_eq!(
            err.to_native_error_payload(provider),
            native_error_payload(provider, "Zed stream ended before completion")
        );
    }
}

#[test]
fn zed_handles_fragmentation_scrubbing_size_cap_and_malformed_frames() {
    // Split UTF-8, CRLF, SSE `data:`/`event:`/`:` keepalives, and credential scrubbing.
    let wire = ": keepalive\r\nevent: message\r\ndata: {\"event\":{\"type\":\"content_block_delta\",\"delta\":{\"text\":\"é한😀\"}}}\r\n{\"status\":{\"type\":\"failed\",\"message\":\"quota for zed-user-9 tok-xyz exhausted\"}}\n";
    let mut dec =
        ZedStreamDecoder::new(ZedProvider::Anthropic).with_credentials("zed-user-9", "tok-xyz");
    let mut emitted = Vec::new();
    let mut status_err = None;
    for chunk in wire.as_bytes().chunks(3) {
        match dec.push_bytes(chunk) {
            Ok(evs) => emitted.extend(evs),
            Err(err) => {
                status_err = Some(err);
                break;
            }
        }
    }
    assert_eq!(emitted.len(), 1);
    let err = status_err.expect("status failed must error");
    match err {
        ZedStreamError::UpstreamStatusFailed { message } => {
            assert!(!message.contains("zed-user-9"));
            assert!(!message.contains("tok-xyz"));
            assert!(message.contains("[redacted]"));
        }
        other => panic!("unexpected error: {other:?}"),
    }

    // Partial trailing frame at EOF fails closed.
    let mut dec = ZedStreamDecoder::new(ZedProvider::OpenAi);
    dec.push_bytes(b"{\"event\":{\"type\":\"ping\"}}\n{\"event\":")
        .expect("partial buffered");
    assert_eq!(dec.finish(), Err(ZedStreamError::PartialFrameAtEof));

    // Oversized frame fails closed.
    let mut dec = ZedStreamDecoder::with_max_frame_bytes(ZedProvider::Google, 64);
    assert!(matches!(
        dec.push_bytes(&[b'x'; 65]),
        Err(ZedStreamError::FrameSizeLimitExceeded {
            actual: 65,
            limit: 64
        })
    ));

    // Malformed JSON fails closed instead of skipping.
    let mut dec = ZedStreamDecoder::new(ZedProvider::XAi);
    assert_eq!(
        dec.push_bytes(b"{not json\n"),
        Err(ZedStreamError::MalformedFrame)
    );

    // OpenAI diagnostic usage strips opaque metadata and retains numeric counters only.
    let raw_usage = JsonDoc::parse_str(
        r#"{"input_tokens":4,"output_tokens":2,"total_tokens":-1,"metadata":{"secret":"tok"},"input_tokens_details":{"cached_tokens":1,"extra":"leak"},"output_tokens_details":{"reasoning_tokens":3}}"#,
    )
    .expect("parse");
    let filtered = zed_diagnostic_usage(raw_usage.root()).expect("usage object");
    assert_eq!(
        filtered.get("input_tokens").and_then(|v| v.as_f64()),
        Some(4.0)
    );
    assert_eq!(
        filtered.get("output_tokens").and_then(|v| v.as_f64()),
        Some(2.0)
    );
    assert!(filtered.get("total_tokens").is_none());
    assert!(filtered.get("metadata").is_none());
}
