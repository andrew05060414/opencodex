use std::collections::{BTreeMap, VecDeque};
use std::sync::Arc;

use hyper::HeaderMap;
use ocx_host::combo::executor::{
    ComboDispatchLedger, ComboTargetDispatcher, ComboTurnExecutor, ComboTurnRequest,
    PAID_CONSENT_REQUIRED_CODE, TargetAttemptResult, TargetStream, UpstreamStep,
};
use ocx_host::combo::pin::{
    RouteIdentityInput, ToolLoopRecallStore, combo_tool_loop_lane, combo_tool_loop_route_identity,
    is_tool_loop_continuation,
};
use ocx_host::combo::preflight::{
    COMBO_STREAM_PRELUDE_HOLD_MS, REQUIRED_TOOL_CONTRACT_CODE, RequiredToolVerdict, StreamEvent,
    judge_buffered_required_tool, required_tool_contract_of,
};
use ocx_host::combo::store::{
    EXHAUSTION_ONLY_MARKER_PREFIX, PersistedCooldownStore, StoredCooldownRow, combo_prefix,
    cooldown_map_key, parse_stored_rows_json, serialize_stored_rows_json,
};
use ocx_host::combo::{ComboTargetSpec, ManualClock, ProviderBilling};
use serde_json::{Value, json};

struct TimedStream {
    clock: Arc<ManualClock>,
    steps: VecDeque<(u64, UpstreamStep)>,
}

impl TargetStream for TimedStream {
    fn next_step(&mut self) -> Option<UpstreamStep> {
        let (advance_ms, step) = self.steps.pop_front()?;
        if advance_ms > 0 {
            self.clock.advance_ms(advance_ms);
        }
        Some(step)
    }
}

struct QueueDispatcher {
    responses: VecDeque<TargetAttemptResult>,
    dispatched_targets: Vec<String>,
}

impl ComboTargetDispatcher for QueueDispatcher {
    fn dispatch(&mut self, target: &ComboTargetSpec, _body: &Value) -> TargetAttemptResult {
        self.dispatched_targets.push(target.target_key());
        self.responses
            .pop_front()
            .expect("scripted target attempt present")
    }
}

fn new_executor(clock: Arc<ManualClock>) -> (ComboTurnExecutor, Arc<PersistedCooldownStore>) {
    let cooldowns = Arc::new(PersistedCooldownStore::in_memory(clock.clone()));
    let recall = Arc::new(ToolLoopRecallStore::new(clock.clone()));
    (
        ComboTurnExecutor::new(clock, cooldowns.clone(), recall),
        cooldowns,
    )
}

#[test]
fn required_tool_contract_buffers_and_fails_over_with_zero_bytes_on_missing_tool() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (exec, _cooldowns) = new_executor(clock.clone());
    let t1 = ComboTargetSpec::new("openai", "model-a");
    let t2 = ComboTargetSpec::new("anthropic", "model-b");

    // Target 1 emits reasoning + text and completes WITHOUT calling required tool.
    let s1 = TimedStream {
        clock: clock.clone(),
        steps: VecDeque::from([
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.reasoning_text.delta",
                    "delta": "thinking..."
                }))),
            ),
            (
                100,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.output_text.delta",
                    "delta": "I will answer directly instead of calling tool"
                }))),
            ),
            (
                100,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.completed",
                    "response": {
                        "status": "completed",
                        "output": [{
                            "type": "message",
                            "content": [{"type": "output_text", "text": "no tool"}]
                        }]
                    }
                }))),
            ),
        ]),
    };

    // Target 2 emits reasoning then satisfies the required function call.
    let s2 = TimedStream {
        clock: clock.clone(),
        steps: VecDeque::from([
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.reasoning_text.delta",
                    "delta": "planning tool"
                }))),
            ),
            (
                50,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.output_item.added",
                    "item": {"type": "function_call", "name": "lookup_weather"}
                }))),
            ),
            (
                50,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.completed",
                    "response": {
                        "status": "completed",
                        "output": [{"type": "function_call", "name": "lookup_weather"}]
                    }
                }))),
            ),
        ]),
    };

    let mut dispatcher = QueueDispatcher {
        responses: VecDeque::from([
            TargetAttemptResult::Stream {
                should_retry_header: None,
                stream: Box::new(s1),
            },
            TargetAttemptResult::Stream {
                should_retry_header: None,
                stream: Box::new(s2),
            },
        ]),
        dispatched_targets: Vec::new(),
    };

    let req = ComboTurnRequest {
        combo_id: "c1".to_owned(),
        body: json!({
            "model": "combo/c1",
            "tools": [{"type": "function", "name": "lookup_weather"}],
            "tool_choice": {"type": "function", "name": "lookup_weather"},
        }),
        targets: vec![t1, t2],
        allow_paid: false,
        quota_only: false,
        lane: None,
        prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
    };

    let mut ledger = ComboDispatchLedger::new();
    let outcome = exec.execute(&req, &mut dispatcher, &mut ledger);

    assert_eq!(outcome.status, 200);
    assert_eq!(
        outcome.selected_target.as_deref(),
        Some("anthropic/model-b")
    );
    assert_eq!(ledger.turn_dispatch_count(), 2);
    assert_eq!(ledger.records[0].bytes_emitted, 0);
    assert_eq!(
        ledger.records[0].error_code.as_deref(),
        Some(REQUIRED_TOOL_CONTRACT_CODE)
    );
    let combined: String = outcome
        .emitted_frames
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    assert!(!combined.contains("answer directly"));
    assert!(combined.contains("planning tool"));
    assert!(combined.contains("lookup_weather"));

    // Buffered JSON contract also refuses hosted side-effects as non-replayable 400.
    let contract = required_tool_contract_of(&req.body).expect("contract extracted");
    let verdict = judge_buffered_required_tool(
        &json!({
            "status": "completed",
            "output": [{"type": "web_search_call", "id": "ws_1"}]
        }),
        &contract,
    );
    assert!(matches!(
        verdict,
        RequiredToolVerdict::Unsatisfied {
            status: 400,
            retryable: false,
            ..
        }
    ));
}

#[test]
fn one_second_reasoning_buffer_switches_at_900ms_and_locks_at_1100ms() {
    // Case A: failure at 0.9s (900ms) -> 0 bytes emitted, switches to target 2.
    let clock_a = Arc::new(ManualClock::new(1_700_000_000_000));
    let (exec_a, _) = new_executor(clock_a.clone());
    let s1_900 = TimedStream {
        clock: clock_a.clone(),
        steps: VecDeque::from([
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.reasoning_text.delta",
                    "delta": "early thought"
                }))),
            ),
            (
                900,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "error",
                    "status": 503,
                    "error": {"code": "server_is_overloaded"}
                }))),
            ),
        ]),
    };
    let s2_ok = TimedStream {
        clock: clock_a.clone(),
        steps: VecDeque::from([
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.output_text.delta",
                    "delta": "recovered on target 2"
                }))),
            ),
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.completed",
                    "response": {"status": "completed", "output": []}
                }))),
            ),
        ]),
    };
    let mut disp_a = QueueDispatcher {
        responses: VecDeque::from([
            TargetAttemptResult::Stream {
                should_retry_header: None,
                stream: Box::new(s1_900),
            },
            TargetAttemptResult::Stream {
                should_retry_header: None,
                stream: Box::new(s2_ok),
            },
        ]),
        dispatched_targets: Vec::new(),
    };
    let req = ComboTurnRequest {
        combo_id: "c_buf".to_owned(),
        body: json!({"model": "combo/c_buf", "input": "hi"}),
        targets: vec![
            ComboTargetSpec::new("openai", "m1"),
            ComboTargetSpec::new("anthropic", "m2"),
        ],
        allow_paid: false,
        quota_only: false,
        lane: None,
        prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
    };
    let mut ledger_a = ComboDispatchLedger::new();
    let out_a = exec_a.execute(&req, &mut disp_a, &mut ledger_a);
    assert_eq!(out_a.status, 200);
    assert_eq!(out_a.selected_target.as_deref(), Some("anthropic/m2"));
    assert_eq!(ledger_a.turn_dispatch_count(), 2);
    assert_eq!(ledger_a.records[0].bytes_emitted, 0);

    // Case B: failure at 1.1s (1100ms) -> flushes reasoning in order and does NOT switch.
    let clock_b = Arc::new(ManualClock::new(1_700_000_000_000));
    let (exec_b, _) = new_executor(clock_b.clone());
    let s1_1100 = TimedStream {
        clock: clock_b.clone(),
        steps: VecDeque::from([
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.reasoning_text.delta",
                    "delta": "thought-1"
                }))),
            ),
            (
                500,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.reasoning_text.delta",
                    "delta": "thought-2"
                }))),
            ),
            (
                600,
                UpstreamStep::TransportError {
                    status: 503,
                    code: "server_is_overloaded".to_owned(),
                    retry_after: None,
                },
            ),
        ]),
    };
    let mut disp_b = QueueDispatcher {
        responses: VecDeque::from([TargetAttemptResult::Stream {
            should_retry_header: None,
            stream: Box::new(s1_1100),
        }]),
        dispatched_targets: Vec::new(),
    };
    let mut ledger_b = ComboDispatchLedger::new();
    let out_b = exec_b.execute(&req, &mut disp_b, &mut ledger_b);
    assert_eq!(out_b.status, 503);
    assert_eq!(out_b.selected_target.as_deref(), Some("openai/m1"));
    assert_eq!(ledger_b.turn_dispatch_count(), 1);
    assert!(ledger_b.first_output_committed);
    let combined_b: String = out_b
        .emitted_frames
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let i1 = combined_b.find("thought-1").expect("thought-1 flushed");
    let i2 = combined_b.find("thought-2").expect("thought-2 flushed");
    assert!(i1 < i2, "buffered frames must flush in exact order");
}

#[test]
fn paid_target_opt_in_guard_dispatches_zero_without_consent() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (exec, _) = new_executor(clock);
    let mut paid_target = ComboTargetSpec::new("openai-apikey", "gpt-5.6");
    paid_target.billing = ProviderBilling::Consent;
    paid_target.metered = true;

    let mut dispatcher = QueueDispatcher {
        responses: VecDeque::new(),
        dispatched_targets: Vec::new(),
    };
    let req = ComboTurnRequest {
        combo_id: "c_paid".to_owned(),
        body: json!({"model": "combo/c_paid", "input": "hi"}),
        targets: vec![paid_target],
        allow_paid: false,
        quota_only: false,
        lane: None,
        prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
    };
    let mut ledger = ComboDispatchLedger::new();
    let out = exec.execute(&req, &mut dispatcher, &mut ledger);
    assert_eq!(out.status, 403);
    assert_eq!(out.error_code.as_deref(), Some(PAID_CONSENT_REQUIRED_CODE));
    assert_eq!(ledger.turn_dispatch_count(), 0);
    assert_eq!(ledger.paid_dispatch_count(), 0);
    assert!(dispatcher.dispatched_targets.is_empty());
}

#[test]
fn d12_forbids_failover_after_first_output_committed() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (exec, _) = new_executor(clock.clone());
    let stream = TimedStream {
        clock,
        steps: VecDeque::from([
            (
                0,
                UpstreamStep::Event(StreamEvent::from_json(json!({
                    "type": "response.output_text.delta",
                    "delta": "partial visible answer"
                }))),
            ),
            (
                10,
                UpstreamStep::TransportError {
                    status: 502,
                    code: "upstream_reset".to_owned(),
                    retry_after: None,
                },
            ),
        ]),
    };
    let mut dispatcher = QueueDispatcher {
        responses: VecDeque::from([TargetAttemptResult::Stream {
            should_retry_header: None,
            stream: Box::new(stream),
        }]),
        dispatched_targets: Vec::new(),
    };
    let req = ComboTurnRequest {
        combo_id: "c_d12".to_owned(),
        body: json!({"model": "combo/c_d12", "input": "hi"}),
        targets: vec![
            ComboTargetSpec::new("openai", "m1"),
            ComboTargetSpec::new("anthropic", "m2"),
        ],
        allow_paid: false,
        quota_only: false,
        lane: None,
        prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
    };
    let mut ledger = ComboDispatchLedger::new();
    let out = exec.execute(&req, &mut dispatcher, &mut ledger);
    assert_eq!(out.status, 502);
    assert_eq!(ledger.turn_dispatch_count(), 1);
    assert!(ledger.first_output_committed);
    assert!(ledger.total_emitted_bytes > 0);
    assert_eq!(dispatcher.dispatched_targets, vec!["openai/m1"]);
}

#[test]
fn cooldown_store_json_schema_round_trip_and_cross_process_merge() {
    let dir = std::env::temp_dir().join(format!(
        "ocx-p16-cooldown-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));

    // TS-authored JSON with companion exhaustion-only marker round-trips cleanly.
    let k1 = cooldown_map_key("combo-a", "openai", "gpt-5.6");
    let mut rows = BTreeMap::new();
    rows.insert(
        k1.clone(),
        StoredCooldownRow {
            cooldown_until: 1_700_000_120_000,
            status: Some(429),
            quota_exhausted: Some(true),
            exhaustion_only: Some(true),
        },
    );
    let encoded = serialize_stored_rows_json(&rows);
    let raw_obj = serde_json::from_str::<serde_json::Value>(&encoded).unwrap();
    let expected_marker_key = format!("{EXHAUSTION_ONLY_MARKER_PREFIX}{k1}");
    assert!(raw_obj.get(&expected_marker_key).is_some());
    let decoded = parse_stored_rows_json(&encoded);
    assert_eq!(decoded, rows);

    // Two stores sharing one directory keep the later expiry on flush.
    let store_a = PersistedCooldownStore::with_dir(&dir, clock.clone());
    let store_b = PersistedCooldownStore::with_dir(&dir, clock.clone());
    store_a.set(
        k1.clone(),
        StoredCooldownRow {
            cooldown_until: 1_700_000_200_000,
            status: Some(429),
            quota_exhausted: Some(true),
            exhaustion_only: None,
        },
    );
    assert!(store_a.flush().unwrap());

    store_b.set(
        k1.clone(),
        StoredCooldownRow {
            cooldown_until: 1_700_000_050_000,
            status: Some(503),
            quota_exhausted: None,
            exhaustion_only: None,
        },
    );
    assert!(store_b.flush().unwrap());

    let store_c = PersistedCooldownStore::with_dir(&dir, clock.clone());
    let loaded = store_c
        .is_cooling("combo-a", "openai", "gpt-5.6")
        .expect("cooldown persisted");
    assert_eq!(loaded.cooldown_until, 1_700_000_200_000);

    // Prefix clear removes disk row on flush.
    store_c.clear_prefix_persisted(combo_prefix("combo-a"));
    assert!(store_c.flush().unwrap());
    let store_d = PersistedCooldownStore::with_dir(&dir, clock);
    assert!(store_d.is_cooling("combo-a", "openai", "gpt-5.6").is_none());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn tool_loop_pinning_detects_continuation_and_pins_prior_target() {
    assert!(is_tool_loop_continuation(&json!({
        "input": [
            {"type": "function_call_output", "call_id": "c1", "output": "ok"},
            {"role": "developer", "content": "reminder"}
        ]
    })));
    assert!(is_tool_loop_continuation(&json!({
        "messages": [
            {"role": "tool", "content": "ok"},
            {"role": "developer", "content": "note"}
        ]
    })));
    assert!(!is_tool_loop_continuation(&json!({
        "input": [{"role": "user", "content": "new turn"}]
    })));

    let mut headers = HeaderMap::new();
    headers.insert("thread-id", "thr_abc".parse().unwrap());
    let lane = combo_tool_loop_lane(&headers, false, None).expect("lane derived");
    let id1 = combo_tool_loop_route_identity(&RouteIdentityInput {
        provider_name: "openai".into(),
        model_id: "m1".into(),
        adapter: "openai-responses".into(),
        auth_mode: Some("forward".into()),
        base_url: Some("https://api.openai.com/v1".into()),
        responses_path: None,
        chat_completions_path: None,
        model_adapter: None,
        google_mode: None,
        project: None,
        location: None,
        codex_account_id: Some("acct1".into()),
        codex_account_mode: Some("pool".into()),
    });
    assert_eq!(id1.len(), 64);

    // End-to-end tool loop pins target 2 after target 1 failed on turn 1.
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let (exec, _) = new_executor(clock.clone());
    let mut disp = QueueDispatcher {
        responses: VecDeque::from([
            TargetAttemptResult::HttpError {
                status: 503,
                code: "server_is_overloaded".into(),
                retry_after: Some("1".into()),
                should_retry_header: None,
                quota_exhausted: false,
            },
            TargetAttemptResult::Stream {
                should_retry_header: None,
                stream: Box::new(
                    vec![UpstreamStep::Event(StreamEvent::from_json(json!({
                        "type": "response.completed",
                        "response": {"status": "completed", "output": []}
                    })))]
                    .into_iter(),
                ),
            },
            TargetAttemptResult::Stream {
                should_retry_header: None,
                stream: Box::new(
                    vec![UpstreamStep::Event(StreamEvent::from_json(json!({
                        "type": "response.completed",
                        "response": {"status": "completed", "output": []}
                    })))]
                    .into_iter(),
                ),
            },
        ]),
        dispatched_targets: Vec::new(),
    };
    let targets = vec![
        ComboTargetSpec::new("openai", "m1"),
        ComboTargetSpec::new("anthropic", "m2"),
    ];
    let mut ledger = ComboDispatchLedger::new();
    let t1_out = exec.execute(
        &ComboTurnRequest {
            combo_id: "c_pin".into(),
            body: json!({"model": "combo/c_pin", "input": "start"}),
            targets: targets.clone(),
            allow_paid: false,
            quota_only: false,
            lane: Some(lane.clone()),
            prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
        },
        &mut disp,
        &mut ledger,
    );
    assert_eq!(t1_out.selected_target.as_deref(), Some("anthropic/m2"));
    assert!(!t1_out.pinned);

    // Advance past target 1's 1s cooldown so target 1 is eligible again; tool continuation stays pinned on target 2.
    clock.advance_ms(2_000);
    let mut t2_ledger = ComboDispatchLedger::new();
    let t2_out = exec.execute(
        &ComboTurnRequest {
            combo_id: "c_pin".into(),
            body: json!({
                "model": "combo/c_pin",
                "input": [{"type": "function_call_output", "call_id": "c1", "output": "done"}]
            }),
            targets,
            allow_paid: false,
            quota_only: false,
            lane: Some(lane),
            prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
        },
        &mut disp,
        &mut t2_ledger,
    );
    assert_eq!(t2_out.selected_target.as_deref(), Some("anthropic/m2"));
    assert!(t2_out.pinned);
}
