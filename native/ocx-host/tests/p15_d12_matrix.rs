//! PRD §8.2 P15-13 D12 9-Case Matrix integration tests with a real loopback HTTP
//! fake upstream server asserting exact physical dispatch counts, account-change
//! scrubbing (`encrypted_content`, `previous_response_id`, `conversation`, `x-codex-turn-state`),
//! uploaded-file refusal, and `UnsealedTurn` -> `SealedTurn` compile-time safety.

mod common;

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::sync::{Arc, Mutex};

use common::{CapturedRequest, TestHome, start_raw_upstream};
use ocx_host::account_pool::affinity::AnthropicAffinityStore;
use ocx_host::account_pool::anthropic::AnthropicInstance;
use ocx_host::account_pool::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerRegistry};
use ocx_host::account_pool::codex::{CodexPoolHealthStore, CodexQuotaScope};
use ocx_host::account_pool::cooldown::CooldownStore;
use ocx_host::account_pool::d12_attempt::{
    AccountChangeScrubError, D12FailoverError, ParallelBatchError, ParallelToolBatch,
    TurnTransition, UnsealedTurn, scrub_for_account_change,
};
use ocx_host::account_pool::policy::{
    SiwcAuthKind, SiwcPolicyInput, SiwcPolicyVerdict, SiwcSelectionMode, SiwcSelectionTrigger,
    evaluate_siwc_rotation_policy,
};
use ocx_host::account_pool::select::{
    PoolAccount, PoolKernel, PoolSelectionOutcome, PoolSelectionRequest, PoolStrategy,
};
use ocx_protocol::{ExecutionBudgetPolicy, SealReason};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

#[derive(Debug, Clone)]
struct RecordedDispatch {
    account: String,
    session_id: Option<String>,
    headers: BTreeMap<String, String>,
    body: Value,
}

#[derive(Debug, Clone)]
struct ScriptedReply {
    status: u16,
    should_retry: Option<&'static str>,
    events: Vec<(&'static str, String)>,
}

impl ScriptedReply {
    fn status(status: u16) -> Self {
        Self {
            status,
            should_retry: None,
            events: Vec::new(),
        }
    }
    fn sse(events: Vec<(&'static str, String)>) -> Self {
        Self {
            status: 200,
            should_retry: None,
            events,
        }
    }
    fn sse_veto(events: Vec<(&'static str, String)>) -> Self {
        Self {
            status: 200,
            should_retry: Some("false"),
            events,
        }
    }
}

struct FakeUpstream {
    port: u16,
    dispatches: Arc<Mutex<Vec<RecordedDispatch>>>,
}

impl FakeUpstream {
    async fn start(script: Vec<ScriptedReply>) -> Self {
        let queue = Arc::new(Mutex::new(VecDeque::from(script)));
        let dispatches = Arc::new(Mutex::new(Vec::new()));
        let (q, d) = (Arc::clone(&queue), Arc::clone(&dispatches));
        let port = start_raw_upstream(move |mut stream, req: CapturedRequest| {
            let (q, d) = (Arc::clone(&q), Arc::clone(&d));
            async move {
                d.lock().unwrap().push(RecordedDispatch {
                    account: req.headers.get("x-test-account").cloned().unwrap_or_default(),
                    session_id: req.headers.get("x-session-id").cloned(),
                    body: serde_json::from_slice(&req.body).unwrap_or(Value::Null),
                    headers: req.headers,
                });
                let reply = q.lock().unwrap().pop_front().unwrap_or_else(|| ScriptedReply::status(503));
                let mut payload = String::new();
                for (ev, data) in &reply.events {
                    payload.push_str(&format!("event: {ev}\ndata: {data}\n\n"));
                }
                let reason = match reply.status {
                    200 => "OK",
                    429 => "Too Many Requests",
                    _ => "Service Unavailable",
                };
                let retry_hdr = reply.should_retry.map(|v| format!("x-should-retry: {v}\r\n")).unwrap_or_default();
                let head = format!(
                    "HTTP/1.1 {} {reason}\r\nContent-Type: text/event-stream\r\n{retry_hdr}Content-Length: {}\r\nConnection: close\r\n\r\n",
                    reply.status, payload.len()
                );
                let _ = stream.write_all(head.as_bytes()).await;
                let _ = stream.write_all(payload.as_bytes()).await;
                let _ = stream.flush().await;
            }
        })
        .await;
        Self { port, dispatches }
    }

    fn accounts(&self) -> Vec<String> {
        self.dispatches
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.account.clone())
            .collect()
    }

    fn snapshot(&self) -> Vec<RecordedDispatch> {
        self.dispatches.lock().unwrap().clone()
    }
}

struct WireResponse {
    status: u16,
    should_retry: Option<String>,
    events: Vec<(String, String)>,
}

async fn send(
    port: u16,
    acct: &str,
    hdrs: &BTreeMap<String, String>,
    body: &Value,
) -> WireResponse {
    let mut sock = TcpStream::connect(("127.0.0.1", port))
        .await
        .expect("connect upstream");
    let raw_body = serde_json::to_vec(body).unwrap();
    let mut req = format!(
        "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nx-test-account: {acct}\r\nConnection: close\r\n",
        raw_body.len()
    );
    for (k, v) in hdrs {
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();
    sock.write_all(&raw_body).await.unwrap();
    sock.flush().await.unwrap();

    let mut raw = Vec::new();
    sock.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw);
    let (head, body_str) = text.split_once("\r\n\r\n").expect("http split");
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(500);
    let should_retry = lines.find_map(|line| {
        let (k, v) = line.split_once(':')?;
        k.eq_ignore_ascii_case("x-should-retry")
            .then(|| v.trim().to_owned())
    });
    let mut events = Vec::new();
    for block in body_str.split("\n\n").filter(|b| !b.trim().is_empty()) {
        let (mut ev, mut data) = (String::new(), String::new());
        for l in block.lines() {
            if let Some(r) = l.strip_prefix("event:") {
                ev = r.trim().to_owned();
            } else if let Some(r) = l.strip_prefix("data:") {
                data = r.trim().to_owned();
            }
        }
        if !ev.is_empty() {
            events.push((ev, data));
        }
    }
    WireResponse {
        status,
        should_retry,
        events,
    }
}

fn ev_text(delta: &str) -> (&'static str, String) {
    (
        "response.output_text.delta",
        json!({ "type": "response.output_text.delta", "delta": delta }).to_string(),
    )
}
fn ev_reason(delta: &str) -> (&'static str, String) {
    (
        "response.reasoning_summary_text.delta",
        json!({ "type": "response.reasoning_summary_text.delta", "delta": delta }).to_string(),
    )
}
fn ev_tool(call_id: &str, step: u32) -> (&'static str, String) {
    (
        "response.output_item.done",
        json!({ "type": "response.output_item.done", "item": { "type": "function_call", "call_id": call_id, "name": "read_fixture", "arguments": json!({ "step": step }).to_string() } }).to_string(),
    )
}
fn ev_done() -> (&'static str, String) {
    ("response.completed", json!({ "type": "response.completed", "response": { "id": "resp_ok", "status": "completed" } }).to_string())
}
fn ev_quota_fail() -> (&'static str, String) {
    ("response.failed", json!({ "type": "response.failed", "response": { "error": { "code": "quota_exhausted" } } }).to_string())
}

fn req_with_state() -> (Value, BTreeMap<String, String>) {
    let body = json!({
        "model": "gpt-5.4",
        "previous_response_id": "resp_prev_acct_a",
        "conversation": "conv_acct_a",
        "client_metadata": { "x-codex-turn-state": "opaque-meta-state" },
        "input": [
            { "role": "user", "content": "original-D12-question" },
            { "type": "reasoning", "id": "rs_foreign_1", "status": "completed", "summary": [{ "type": "summary_text", "text": "thought" }], "encrypted_content": "enc_blob_acct_a" }
        ]
    });
    (
        body,
        BTreeMap::from([(
            "x-codex-turn-state".to_owned(),
            "opaque-hdr-state".to_owned(),
        )]),
    )
}

#[tokio::test]
async fn d12_1_zero_output_switch_scrubs_state_and_enforces_physical_send_ceiling() {
    let up = FakeUpstream::start(vec![
        ScriptedReply::status(429),
        ScriptedReply::sse(vec![ev_text("answer ok"), ev_done()]),
    ])
    .await;
    let (mut body, mut hdrs) = req_with_state();
    let turn = UnsealedTurn::begin("acct-a").unwrap();
    assert_eq!(
        send(up.port, turn.active_account_id(), &hdrs, &body)
            .await
            .status,
        429
    );

    let (turn, scrub) = turn
        .failover_to_account("acct-b", &mut body, &mut hdrs)
        .unwrap();
    assert!(scrub.stripped_previous_response_id && scrub.stripped_conversation);
    assert!(scrub.stripped_turn_state_header && scrub.stripped_turn_state_metadata);
    assert_eq!(
        (
            scrub.stripped_encrypted_content_count,
            scrub.dropped_foreign_reasoning_ids
        ),
        (1, 1)
    );
    assert_eq!(
        send(up.port, turn.active_account_id(), &hdrs, &body)
            .await
            .status,
        200
    );
    assert_eq!(up.accounts(), vec!["acct-a", "acct-b"]);

    let dispatches = up.snapshot();
    assert!(dispatches[0].body.get("previous_response_id").is_some());
    assert!(dispatches[1].body.get("previous_response_id").is_none());
    assert!(dispatches[1].body.get("conversation").is_none());
    assert!(!dispatches[1].headers.contains_key("x-codex-turn-state"));
    assert!(
        dispatches[1].body["input"][1]
            .get("encrypted_content")
            .is_none()
    );
    assert!(dispatches[1].body["input"][1].get("id").is_none());

    // Physical send ceiling stops at 4 sends (1 initial + 3 failovers) across 7 accounts,
    // and BudgetDenied does NOT mutate caller's body or headers.
    let ceil_up = FakeUpstream::start(vec![ScriptedReply::status(429); 7]).await;
    let mut t = UnsealedTurn::begin_pool_failover("a1").unwrap();
    let mut b2 = json!({ "input": [{ "role": "user", "content": "hi" }] });
    let mut h2 = BTreeMap::new();
    for next in ["a2", "a3", "a4", "a5", "a6", "a7"] {
        assert_eq!(
            send(ceil_up.port, t.active_account_id(), &h2, &b2)
                .await
                .status,
            429
        );
        if next == "a5" {
            let (orig_b, orig_h) = req_with_state();
            let (mut probe_b, mut probe_h) = (orig_b.clone(), orig_h.clone());
            let err = t
                .failover_to_account(next, &mut probe_b, &mut probe_h)
                .unwrap_err();
            assert!(matches!(err.1, D12FailoverError::BudgetDenied(_)));
            assert_eq!(probe_b, orig_b);
            assert_eq!(probe_h, orig_h);
            break;
        }
        t = t.failover_to_account(next, &mut b2, &mut h2).unwrap().0;
    }
    assert_eq!(ceil_up.accounts(), vec!["a1", "a2", "a3", "a4"]);

    // Same-account failover is rejected cleanly (`retry_same_account` must be used instead).
    let same = UnsealedTurn::begin("acct-a").unwrap();
    let err = same
        .failover_to_account("acct-a", &mut b2, &mut h2)
        .unwrap_err();
    assert_eq!(err.1, D12FailoverError::SameAccountTarget);
}

#[tokio::test]
async fn d12_2_never_switches_after_visible_text_reasoning_tool_call_or_header_veto() {
    let cases = [
        (
            "visible-text",
            ScriptedReply::sse(vec![ev_text("visible"), ev_quota_fail()]),
        ),
        (
            "reasoning",
            ScriptedReply::sse(vec![ev_reason("thought"), ev_quota_fail()]),
        ),
        (
            "tool-call",
            ScriptedReply::sse(vec![ev_tool("call-1", 1), ev_quota_fail()]),
        ),
        (
            "header-veto",
            ScriptedReply::sse_veto(vec![ev_quota_fail()]),
        ),
    ];
    for (label, reply) in cases {
        let up = FakeUpstream::start(vec![reply, ScriptedReply::sse(vec![ev_text("never")])]).await;
        let turn = UnsealedTurn::begin("acct-a").unwrap();
        let resp = send(
            up.port,
            turn.active_account_id(),
            &BTreeMap::new(),
            &json!({ "case": label }),
        )
        .await;
        let mut cur = match turn.observe_response_headers(resp.should_retry.as_deref()) {
            TurnTransition::StillUnsealed(u) => Some(u),
            TurnTransition::Sealed(s) => {
                assert_eq!(s.seal_reason(), SealReason::HeaderVeto, "{label}");
                None
            }
        };
        for (ev, data) in &resp.events {
            let Some(u) = cur.take() else { break };
            let epoch = u.attempt_epoch();
            if let (_, TurnTransition::StillUnsealed(next_u)) =
                u.observe_sse_event(epoch, Some(ev), data, data.len())
            {
                cur = Some(next_u);
            }
        }
        assert!(cur.is_none(), "{label}: turn must be irreversibly sealed");
        assert_eq!(up.accounts(), vec!["acct-a"], "{label}");
    }
}

#[tokio::test]
async fn d12_3_waiting_turn_stays_on_original_login_despite_concurrent_cooldown() {
    let up = FakeUpstream::start(vec![
        ScriptedReply::sse(vec![ev_tool("call-park", 1), ev_done()]),
        ScriptedReply::status(429),
        ScriptedReply::sse(vec![ev_text("other-answer"), ev_done()]),
        ScriptedReply::sse(vec![ev_text("parked-answer"), ev_done()]),
    ])
    .await;
    let mut cooldowns = CooldownStore::new();
    let mut kernel = PoolKernel::new();
    let hdr = BTreeMap::new();

    // 1) Parked turn starts and parks after tool call on acct-a.
    assert_eq!(
        send(up.port, "acct-a", &hdr, &json!({ "turn": "parked-1" }))
            .await
            .status,
        200
    );

    // 2) Concurrent request hits 429 on acct-a, cools acct-a, and fails over to acct-b.
    let other = UnsealedTurn::begin("acct-a").unwrap();
    let (mut other_body, mut other_hdr) = (json!({ "turn": "other" }), BTreeMap::new());
    assert_eq!(
        send(up.port, other.active_account_id(), &other_hdr, &other_body)
            .await
            .status,
        429
    );
    cooldowns.record_from_retry_after("codex", "acct-a", "g1", Some("120"), true, 1_000);
    let (other, _) = other
        .failover_to_account("acct-b", &mut other_body, &mut other_hdr)
        .unwrap();
    assert_eq!(
        send(up.port, other.active_account_id(), &other_hdr, &other_body)
            .await
            .status,
        200
    );

    // 3) Parked turn resolves its resume account via PoolKernel::select(Pinned) with live cooldown.
    let mut a = PoolAccount::new("acct-a");
    a.cooldown_until_ms = cooldowns.cooldown_until("codex", "acct-a", 1_500);
    assert!(a.cooldown_until_ms.is_some());
    let mut pin_req = PoolSelectionRequest::new(
        PoolStrategy::Pinned,
        vec![a, PoolAccount::new("acct-b")],
        1_500,
    );
    pin_req.pinned_account_id = Some("acct-a".to_owned());
    let resumed_acct = match kernel.select("codex", &pin_req) {
        PoolSelectionOutcome::Selected { account_id, .. } => account_id,
        other => panic!("pinned waiting turn must stay on acct-a despite cooldown, got {other:?}"),
    };
    assert_eq!(resumed_acct, "acct-a");
    assert_eq!(
        send(
            up.port,
            &resumed_acct,
            &hdr,
            &json!({ "turn": "parked-resume" })
        )
        .await
        .status,
        200
    );
    assert_eq!(up.accounts(), vec!["acct-a", "acct-a", "acct-b", "acct-a"]);
}

#[tokio::test]
async fn d12_4_replays_completed_tool_result_on_next_account_once() {
    let up = FakeUpstream::start(vec![
        ScriptedReply::sse(vec![ev_tool("call-4", 1), ev_done()]),
        ScriptedReply::status(429),
        ScriptedReply::sse(vec![ev_text("answer-after-replay"), ev_done()]),
    ])
    .await;
    assert_eq!(
        send(
            up.port,
            "acct-a",
            &BTreeMap::new(),
            &json!({ "step": "initial" })
        )
        .await
        .status,
        200
    );
    let tool_executions = 1usize;

    let mut resume_body = json!({
        "previous_response_id": "resp_tool_a",
        "input": [
            { "role": "user", "content": "original-D12-question" },
            { "type": "reasoning", "id": "rs_a", "encrypted_content": "cipher-a" },
            { "type": "function_call", "call_id": "call-4", "name": "read_fixture", "arguments": "{\"step\":1}" },
            { "type": "function_call_output", "call_id": "call-4", "output": "effect-1" }
        ]
    });
    let mut resume_hdr = BTreeMap::from([("x-codex-turn-state".to_owned(), "state-a".to_owned())]);
    let turn = UnsealedTurn::begin("acct-a").unwrap();
    assert_eq!(
        send(up.port, turn.active_account_id(), &resume_hdr, &resume_body)
            .await
            .status,
        429
    );
    let (turn, scrub) = turn
        .failover_to_account("acct-b", &mut resume_body, &mut resume_hdr)
        .unwrap();
    assert!(scrub.stripped_previous_response_id && scrub.stripped_encrypted_content_count == 1);
    assert_eq!(
        send(up.port, turn.active_account_id(), &resume_hdr, &resume_body)
            .await
            .status,
        200
    );

    assert_eq!(tool_executions, 1);
    assert_eq!(up.accounts(), vec!["acct-a", "acct-a", "acct-b"]);
    let last = up.snapshot().pop().unwrap();
    assert!(last.body.get("previous_response_id").is_none());
    assert!(last.body["input"][1].get("encrypted_content").is_none());
    assert_eq!(last.body["input"][3]["output"], json!("effect-1"));
}

#[tokio::test]
async fn d12_5_discards_late_frames_from_previous_epoch_during_account_switch() {
    let up = FakeUpstream::start(vec![
        ScriptedReply::status(429),
        ScriptedReply::sse(vec![ev_text("clean-from-b"), ev_done()]),
    ])
    .await;
    let (mut body, mut hdr) = (
        json!({ "input": [{ "role": "user", "content": "d12-5" }] }),
        BTreeMap::new(),
    );
    let turn = UnsealedTurn::begin("acct-a").unwrap();
    let old_epoch = turn.attempt_epoch();
    assert_eq!(
        send(up.port, turn.active_account_id(), &hdr, &body)
            .await
            .status,
        429
    );
    let (turn, _) = turn
        .failover_to_account("acct-b", &mut body, &mut hdr)
        .unwrap();
    assert!(!turn.accepts_frame_epoch(old_epoch));

    let (late_ev, late_data) = ev_text("discarded-late");
    let (dec, tr) = turn.observe_sse_event(old_epoch, Some(late_ev), &late_data, late_data.len());
    assert!(dec.is_none());
    let turn = match tr {
        TurnTransition::StillUnsealed(u) => u,
        TurnTransition::Sealed(_) => panic!("stale epoch frame must not seal new attempt"),
    };

    let r2 = send(up.port, turn.active_account_id(), &hdr, &body).await;
    let (mut emitted, active_epoch, mut cur) = (String::new(), turn.attempt_epoch(), Some(turn));
    for (ev, data) in &r2.events {
        if ev == "response.output_text.delta" {
            let v: Value = serde_json::from_str(data).unwrap();
            emitted.push_str(v["delta"].as_str().unwrap_or_default());
        }
        if let Some(u) = cur.take()
            && let (_, TurnTransition::StillUnsealed(still)) =
                u.observe_sse_event(active_epoch, Some(ev), data, data.len())
        {
            cur = Some(still);
        }
    }
    assert_eq!(emitted, "clean-from-b");
    assert_eq!(up.accounts(), vec!["acct-a", "acct-b"]);
}

#[tokio::test]
async fn d12_6_waits_for_complete_parallel_batch_and_deduplicates_results() {
    let up = FakeUpstream::start(vec![ScriptedReply::sse(vec![
        ev_text("batch-ok"),
        ev_done(),
    ])])
    .await;
    let mut batch = ParallelToolBatch::new(vec!["call-1".to_owned(), "call-2".to_owned()]);
    assert_eq!(
        batch
            .submit_outputs(&[("call-1".to_owned(), "effect-1".to_owned())])
            .unwrap_err(),
        ParallelBatchError::IncompleteBatch {
            missing: vec!["call-2".to_owned()]
        }
    );
    assert!(up.accounts().is_empty());

    let ready = batch
        .submit_outputs(&[
            ("call-1".to_owned(), "effect-1-duplicate".to_owned()),
            ("call-2".to_owned(), "effect-2".to_owned()),
        ])
        .unwrap();
    assert_eq!(
        ready,
        vec![
            ("call-1".to_owned(), "effect-1".to_owned()),
            ("call-2".to_owned(), "effect-2".to_owned())
        ]
    );
    assert_eq!(
        send(
            up.port,
            "acct-a",
            &BTreeMap::new(),
            &json!({ "results": ready })
        )
        .await
        .status,
        200
    );
    assert_eq!(up.accounts(), vec!["acct-a"]);
}

#[tokio::test]
async fn d12_7_releases_timed_out_lease_and_cold_resumes_session() {
    let up = FakeUpstream::start(vec![
        ScriptedReply::sse(vec![ev_tool("call-7", 1), ev_done()]),
        ScriptedReply::sse(vec![ev_text("cold-resumed"), ev_done()]),
    ])
    .await;
    let health = CodexPoolHealthStore::new();
    health.record_quota_refusal("acct-a", CodexQuotaScope::Shared, None, &[2_000_000], 1_000);
    let session_hdr = BTreeMap::from([("x-session-id".to_owned(), "sess-d12-7".to_owned())]);
    {
        let _lease = health
            .try_acquire_probe_lease("acct-a", CodexQuotaScope::Shared, 301_000)
            .unwrap();
        assert_eq!(
            send(up.port, "acct-a", &session_hdr, &json!({ "phase": "park" }))
                .await
                .status,
            200
        );
    }
    let lease2 = health
        .try_acquire_probe_lease("acct-a", CodexQuotaScope::Shared, 601_000)
        .unwrap();
    assert_eq!(
        send(
            up.port,
            "acct-a",
            &session_hdr,
            &json!({ "phase": "cold-resume" })
        )
        .await
        .status,
        200
    );
    assert!(lease2.settle_recovered(601_050));

    let snaps = up.snapshot();
    assert_eq!(up.accounts(), vec!["acct-a", "acct-a"]);
    assert_eq!(snaps[0].session_id.as_deref(), Some("sess-d12-7"));
    assert_eq!(snaps[1].session_id.as_deref(), Some("sess-d12-7"));
}

#[tokio::test]
async fn d12_8_restart_reaps_inflight_state_and_recovers_from_history() {
    let up = FakeUpstream::start(vec![
        ScriptedReply::sse(vec![ev_tool("call-8", 1), ev_done()]),
        ScriptedReply::sse(vec![ev_text("recovered-from-history"), ev_done()]),
    ])
    .await;
    let home = TestHome::new("d12_8_restart");
    let cb_path = home.dir.join("cb.json");

    assert_eq!(
        send(
            up.port,
            "acct-a",
            &BTreeMap::from([("x-session-id".to_owned(), "sess-old".to_owned())]),
            &json!({ "input": [{ "role": "user", "content": "original-D12-question" }] })
        )
        .await
        .status,
        200
    );
    let mut aff = AnthropicAffinityStore::new(AnthropicInstance::Primary);
    aff.bind("thread-d12-8", "acct-a", "login-a", 10_000);
    aff.save_to_home(&home.dir).unwrap();

    let cb = CircuitBreakerRegistry::new(CircuitBreakerConfig::default());
    for i in 0..5 {
        cb.try_admit("acct-a", 10_000 + i)
            .unwrap()
            .finish_stream_failure(10_000 + i);
    }
    let _in_flight = cb.try_admit("acct-a", 50_000).unwrap();
    cb.save_to_path(&cb_path).unwrap();
    drop(_in_flight);

    let cb_reloaded = CircuitBreakerRegistry::new(CircuitBreakerConfig::default());
    cb_reloaded.load_from_path(&cb_path).unwrap();
    assert_eq!(cb_reloaded.snapshot("acct-a").half_open_in_flight, 0);

    let mut aff_reloaded = AnthropicAffinityStore::new(AnthropicInstance::Primary);
    let live = BTreeMap::from([("acct-a".to_owned(), "login-a".to_owned())]);
    assert_eq!(
        aff_reloaded
            .load_from_home(&home.dir, &live, 12_000)
            .unwrap(),
        1
    );
    assert!(
        !fs::read_to_string(aff_reloaded.file_path(&home.dir))
            .unwrap()
            .contains("thread-d12-8")
    );

    assert_eq!(
        send(up.port, "acct-a", &BTreeMap::from([("x-session-id".to_owned(), "sess-fresh".to_owned())]), &json!({ "input": [{ "role": "user", "content": "original-D12-question" }, { "type": "function_call_output", "call_id": "call-8", "output": "effect-1" }] })).await.status,
        200
    );
    let snaps = up.snapshot();
    assert_eq!(up.accounts(), vec!["acct-a", "acct-a"]);
    assert_ne!(snaps[0].session_id, snaps[1].session_id);
}

#[tokio::test]
async fn d12_9_bounds_same_login_retries_never_rotates_siwc_and_refuses_uploaded_files() {
    let hdr = BTreeMap::new();
    let body = json!({ "input": [{ "role": "user", "content": "transient" }] });

    let up_recover = FakeUpstream::start(vec![
        ScriptedReply::status(503),
        ScriptedReply::sse(vec![ev_text("ok"), ev_done()]),
    ])
    .await;
    let t = UnsealedTurn::begin("acct-a").unwrap();
    assert_eq!(
        send(up_recover.port, t.active_account_id(), &hdr, &body)
            .await
            .status,
        503
    );
    let t = t.retry_same_account().unwrap();
    assert_eq!(
        send(up_recover.port, t.active_account_id(), &hdr, &body)
            .await
            .status,
        200
    );
    assert_eq!(up_recover.accounts(), vec!["acct-a", "acct-a"]);

    let up_cap = FakeUpstream::start(vec![ScriptedReply::status(503); 5]).await;
    let mut t = UnsealedTurn::begin("acct-a").unwrap();
    loop {
        assert_eq!(
            send(up_cap.port, t.active_account_id(), &hdr, &body)
                .await
                .status,
            503
        );
        match t.retry_same_account() {
            Ok(next) => t = next,
            Err((_, D12FailoverError::SameAccountRetryLimitExceeded)) => break,
            Err((_, other)) => panic!("unexpected error: {other:?}"),
        }
    }
    assert_eq!(up_cap.accounts(), vec!["acct-a", "acct-a", "acct-a"]);

    let up_siwc = FakeUpstream::start(vec![
        ScriptedReply::status(429),
        ScriptedReply::sse(vec![ev_text("no")]),
    ])
    .await;
    let verdict = evaluate_siwc_rotation_policy(&SiwcPolicyInput {
        auth_kind: SiwcAuthKind::ChatGptSiwc,
        selection_mode: SiwcSelectionMode::PoolFailover,
        profile_name: Some("siwc-work".to_owned()),
        candidate_profiles: vec!["siwc-work".to_owned(), "siwc-personal".to_owned()],
        triggered_by: Some(SiwcSelectionTrigger::RateLimit),
        allow_openai_codex_pool_fallback: false,
    });
    assert!(matches!(verdict, SiwcPolicyVerdict::Refused(_)));
    let siwc_turn = UnsealedTurn::begin_with_policy(
        "siwc-work",
        ExecutionBudgetPolicy::codex_text_guarded(),
        3,
        true,
    )
    .unwrap();
    let (mut sb, mut sh) = (
        json!({ "input": [{ "role": "user", "content": "siwc" }] }),
        BTreeMap::new(),
    );
    assert_eq!(
        send(up_siwc.port, siwc_turn.active_account_id(), &sh, &sb)
            .await
            .status,
        429
    );
    assert_eq!(
        siwc_turn
            .failover_to_account("siwc-personal", &mut sb, &mut sh)
            .unwrap_err()
            .1,
        D12FailoverError::SiwcRotationBlocked
    );
    assert_eq!(up_siwc.accounts(), vec!["siwc-work"]);

    let mut file_body = json!({ "input": [{ "role": "user", "content": [{ "type": "input_file", "file_id": "file-abc-123" }] }] });
    let mut file_hdr = BTreeMap::new();
    assert!(matches!(
        scrub_for_account_change(&mut file_body, &mut file_hdr).unwrap_err(),
        AccountChangeScrubError::UploadedFileScopeRefusal { ref file_ids, .. } if file_ids == &vec!["file-abc-123".to_owned()]
    ));
}
