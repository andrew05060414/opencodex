//! Regression tests covering Wave 6U C-Gate Round 1 P0/P1/P2 findings across
//! P16-16 (Combo preflight/cooldown/pin), P16-17 (JEV), and P16-18 (Subagent).

use std::collections::VecDeque;
use std::sync::Arc;

use ocx_host::combo::executor::{
    ComboTargetDispatcher, ComboTurnExecutor, ComboTurnRequest, TargetAttemptResult, TargetStream,
    UpstreamStep,
};
use ocx_host::combo::jev::{
    JevBackendError, JevDecisionBackendClient, JevDecisionEngine, JevDecisionRequest,
    JevDispatchCounters, JevFuture, JevJudgmentRequest, JevSessionPinConfig, JevSessionPinReason,
    JevSessionPinStore,
};
use ocx_host::combo::jev_pure::{
    JevCandidate, JevDecisionBackend, JevGate, fallback_effort_at_or_below_medium,
    parse_jev_decision,
};
use ocx_host::combo::jev_state::build_jev_state;
use ocx_host::combo::pin::ToolLoopRecallStore;
use ocx_host::combo::preflight::{
    COMBO_STREAM_PRELUDE_HOLD_MS, ComboStreamPreflight, PreflightConfig, PreflightDecision,
    REQUIRED_TOOL_CONTRACT_CODE, StreamEvent,
};
use ocx_host::combo::required_tool::required_tool_contract_of;
use ocx_host::combo::store::{PersistedCooldownStore, StoredCooldownRow, cooldown_map_key};
use ocx_host::combo::{ComboDispatchLedger, ComboTargetSpec, ManualClock};
use ocx_protocol::TurnCoordinatorState;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

struct ScriptedDispatcher {
    attempts: VecDeque<TargetAttemptResult>,
    dispatched: Vec<String>,
}

struct ClockAdvancingStream {
    clock: Arc<ManualClock>,
    steps: VecDeque<(u64, UpstreamStep)>,
}

impl TargetStream for ClockAdvancingStream {
    fn next_step(&mut self) -> Option<UpstreamStep> {
        let (advance_ms, step) = self.steps.pop_front()?;
        if advance_ms > 0 {
            self.clock.advance_ms(advance_ms);
        }
        Some(step)
    }
}

impl ComboTargetDispatcher for ScriptedDispatcher {
    fn dispatch(&mut self, target: &ComboTargetSpec, _body: &Value) -> TargetAttemptResult {
        self.dispatched.push(target.target_key());
        self.attempts.pop_front().expect("scripted attempt missing")
    }
}

struct MockJev {
    response: Value,
}

impl JevDecisionBackendClient for MockJev {
    fn backend_kind(&self) -> JevDecisionBackend {
        JevDecisionBackend::Typesafe
    }

    fn judge<'a>(&'a self, _req: JevJudgmentRequest) -> JevFuture<'a> {
        let resp = self.response.clone();
        Box::pin(async move { Ok(resp) })
    }
}

struct FailingJev;

impl JevDecisionBackendClient for FailingJev {
    fn backend_kind(&self) -> JevDecisionBackend {
        JevDecisionBackend::Typesafe
    }

    fn judge<'a>(&'a self, _req: JevJudgmentRequest) -> JevFuture<'a> {
        Box::pin(async { Err(JevBackendError::Timeout) })
    }
}

#[test]
fn preflight_enforces_replay_unsafe_and_post_1s_sse_error_status() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let mut coord = TurnCoordinatorState::new();
    let mut pf = ComboStreamPreflight::new(PreflightConfig::default(), clock.clone());

    // Control event carrying replayUnsafe: true commits & seals immediately.
    let d1 = pf.feed(
        StreamEvent::from_json(json!({
            "type": "response.in_progress",
            "replayUnsafe": true,
            "response": {"status": "in_progress", "output": []}
        })),
        &mut coord,
    );
    assert!(matches!(d1, PreflightDecision::CommitAndFlush { .. }));
    assert!(pf.is_committed());
    assert!(!coord.can_replay());

    // Subsequent SSE error after commit returns TerminalPassThrough with real status (NOT 200).
    let d2 = pf.feed(
        StreamEvent::from_json(json!({
            "type": "error",
            "error": {"code": "server_is_overloaded", "message": "busy"}
        })),
        &mut coord,
    );
    assert!(matches!(
        d2,
        PreflightDecision::TerminalPassThrough { status: 503, .. }
    ));

    // Post-1.1s expiry SSE error also reports non-200 and does NOT pin failed target.
    let clock2 = Arc::new(ManualClock::new(1_700_000_000_000));
    let cooldowns = Arc::new(PersistedCooldownStore::in_memory(clock2.clone()));
    let recall = Arc::new(ToolLoopRecallStore::new(clock2.clone()));
    let exec = ComboTurnExecutor::new(clock2.clone(), cooldowns, recall.clone());
    let mut disp = ScriptedDispatcher {
        attempts: VecDeque::from([TargetAttemptResult::Stream {
            should_retry_header: None,
            stream: Box::new(ClockAdvancingStream {
                clock: clock2.clone(),
                steps: VecDeque::from([
                    (
                        0,
                        UpstreamStep::Event(StreamEvent::from_json(json!({
                            "type": "response.reasoning_text.delta",
                            "delta": "thinking..."
                        }))),
                    ),
                    (
                        1_100,
                        UpstreamStep::Event(StreamEvent::from_json(json!({
                            "type": "error",
                            "error": {"code": "rate_limit_exceeded"}
                        }))),
                    ),
                ]),
            }),
        }]),
        dispatched: Vec::new(),
    };
    let mut ledger = ComboDispatchLedger::new();
    let out = exec.execute(
        &ComboTurnRequest {
            combo_id: "c_sse".into(),
            body: json!({"model": "combo/c_sse", "input": "hi"}),
            targets: vec![
                ComboTargetSpec::new("openai", "m1"),
                ComboTargetSpec::new("anthropic", "m2"),
            ],
            allow_paid: false,
            quota_only: false,
            lane: Some("lane-err".into()),
            prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
        },
        &mut disp,
        &mut ledger,
    );
    assert_eq!(out.status, 429);
    assert_eq!(disp.dispatched, vec!["openai/m1"]);
    assert!(recall.recall_target("lane-err", "c_sse").is_none());
}

#[test]
fn preflight_required_tool_rejects_failed_item_hosted_side_effect_and_non_retryable_incomplete() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let body = json!({
        "tools": [{"type": "function", "name": "lookup"}],
        "tool_choice": {"type": "function", "name": "lookup"}
    });
    let contract = required_tool_contract_of(&body);
    assert!(contract.is_some());

    // 1. output_item.added followed by output_item.done status=failed does NOT satisfy contract.
    let mut coord = TurnCoordinatorState::new();
    let mut pf = ComboStreamPreflight::new(
        PreflightConfig {
            required_tool: contract.clone(),
            ..PreflightConfig::default()
        },
        clock.clone(),
    );
    assert_eq!(
        pf.feed(
            StreamEvent::from_json(json!({
                "type": "response.output_item.added",
                "item": {"type": "function_call", "name": "lookup", "status": "in_progress"}
            })),
            &mut coord,
        ),
        PreflightDecision::Hold
    );
    assert_eq!(
        pf.feed(
            StreamEvent::from_json(json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "name": "lookup", "status": "failed"}
            })),
            &mut coord,
        ),
        PreflightDecision::Hold
    );
    assert!(matches!(
        pf.feed(
            StreamEvent::from_json(json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": []}
            })),
            &mut coord,
        ),
        PreflightDecision::FailOver { status: 502, ref code, .. }
            if code == REQUIRED_TOOL_CONTRACT_CODE
    ));

    // 2. Hosted side effect commits; subsequent response.completed without required tool yields 400 non-replayable.
    let mut coord2 = TurnCoordinatorState::new();
    let mut pf2 = ComboStreamPreflight::new(
        PreflightConfig {
            required_tool: contract,
            ..PreflightConfig::default()
        },
        clock.clone(),
    );
    assert!(matches!(
        pf2.feed(
            StreamEvent::from_json(json!({
                "type": "response.output_item.added",
                "item": {"type": "web_search_call"}
            })),
            &mut coord2,
        ),
        PreflightDecision::CommitAndFlush { .. }
    ));
    assert!(matches!(
        pf2.feed(
            StreamEvent::from_json(json!({
                "type": "response.completed",
                "response": {"status": "completed", "output": []}
            })),
            &mut coord2,
        ),
        PreflightDecision::TerminalPassThrough { status: 400, code: Some(ref c), .. }
            if c == REQUIRED_TOOL_CONTRACT_CODE
    ));

    // 3. response.incomplete with content_filter yields 502 (not 400); max_output_tokens after commit yields 200.
    let mut coord3 = TurnCoordinatorState::new();
    let mut pf3 = ComboStreamPreflight::new(PreflightConfig::default(), clock.clone());
    assert!(matches!(
        pf3.feed(
            StreamEvent::from_json(json!({
                "type": "response.incomplete",
                "response": {"output": [], "incomplete_details": {"reason": "content_filter"}}
            })),
            &mut coord3,
        ),
        PreflightDecision::TerminalPassThrough { status: 502, code: Some(ref c), .. }
            if c == "content_filter"
    ));

    // 4. Non-terminal replay-veto control frame commits without aborting; post-commit max_output_tokens yields 200.
    let mut coord4 = TurnCoordinatorState::new();
    let mut pf4 = ComboStreamPreflight::new(PreflightConfig::default(), clock.clone());
    assert!(matches!(
        pf4.feed(
            StreamEvent::from_json(json!({
                "type": "response.in_progress",
                "response": {"status": "in_progress", "retryable": false, "output": []}
            })),
            &mut coord4,
        ),
        PreflightDecision::CommitAndFlush { .. }
    ));
    assert!(matches!(
        pf4.feed(
            StreamEvent::from_json(json!({
                "type": "response.incomplete",
                "response": {"output": [{"type": "message"}], "incomplete_details": {"reason": "max_output_tokens"}}
            })),
            &mut coord4,
        ),
        PreflightDecision::TerminalPassThrough { status: 200, code: None, .. }
    ));

    let mut coord5 = TurnCoordinatorState::new();
    let mut pf5 = ComboStreamPreflight::new(PreflightConfig::default(), clock);
    assert!(matches!(
        pf5.feed(
            StreamEvent::from_json(json!({
                "type": "error",
                "status": 200,
                "error": {"code": "invalid_request_error", "message": "bad param"}
            })),
            &mut coord5,
        ),
        PreflightDecision::TerminalPassThrough { status: 400, .. }
    ));
}

#[tokio::test]
async fn jev_per_turn_effort_pin_shared_ledger_array_probs_and_envelope_tails() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let pins = Arc::new(JevSessionPinStore::new(clock.clone()));
    let counters = Arc::new(JevDispatchCounters::new());
    let cands = vec![
        JevCandidate {
            key: "openai/m1".into(),
            provider: "openai".into(),
            model: "m1".into(),
            reasoning_efforts: vec!["low".into(), "high".into()],
            model_profile: None,
            cost_tier: None,
            quota_tier: None,
            metered: false,
        },
        JevCandidate {
            key: "anthropic/m2".into(),
            provider: "anthropic".into(),
            model: "m2".into(),
            reasoning_efforts: vec!["high".into(), "xhigh".into()],
            model_profile: None,
            cost_tier: None,
            quota_tier: None,
            metered: false,
        },
    ];

    // Highest rung <= medium else lowest rung above medium ("high" for ["high", "xhigh"]).
    assert_eq!(
        fallback_effort_at_or_below_medium(&cands[1].reasoning_efforts).as_deref(),
        Some("high")
    );

    // Array-form probabilities parse cleanly.
    let array_prob_payload = json!({
        "answers": {
            "route": {
                "choice": "openai/m1:high",
                "probabilities": [
                    {"choice": "openai/m1:low", "probability": 0.2},
                    {"choice": "openai/m1:high", "probability": 0.8}
                ]
            }
        }
    });
    let parsed = parse_jev_decision(&array_prob_payload, &cands[0..1]).unwrap();
    assert_eq!(parsed.target_key, "openai/m1");
    assert_eq!(parsed.effort.as_deref(), Some("high"));

    // Shared ComboDispatchLedger tracks judgment vs turn dispatches independently.
    let mut shared_ledger = ComboDispatchLedger::new();
    let engine = JevDecisionEngine::new(
        clock.clone(),
        pins.clone(),
        counters.clone(),
        Arc::new(MockJev {
            response: json!({"answers": {"route": {"choice": "openai/m1:low"}}}),
        }),
    );
    let pin_cfg = JevSessionPinConfig::validated(180_000, true).unwrap();
    let snap = pins.snapshot_for_request("ns", "c1", "lane1");
    let first = engine
        .decide_with_ledger(
            &JevDecisionRequest {
                body: json!({"input": "initial task"}),
                candidates: cands.clone(),
                subscription_fallback: false,
                timeout_ms: Some(4_000),
                session_pin: Some((pin_cfg, snap.clone())),
                cancel: CancellationToken::new(),
            },
            Some(&shared_ledger),
        )
        .await
        .unwrap();
    engine.commit_pin_completion(&snap, "openai/m1", &first);
    assert_eq!(shared_ledger.judgment_dispatch_count(), 1);
    assert_eq!(shared_ledger.turn_dispatch_count(), 0);

    // Execute a real turn on the exact same ledger -> 1 judgment + 1 turn dispatch, plus quota_only route_identity pin.
    let cooldowns = Arc::new(PersistedCooldownStore::in_memory(clock.clone()));
    let recall = Arc::new(ToolLoopRecallStore::new(clock.clone()));
    let exec = ComboTurnExecutor::new(clock.clone(), cooldowns, recall);
    let mut disp = ScriptedDispatcher {
        attempts: VecDeque::from([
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
        dispatched: Vec::new(),
    };
    let targets = vec![
        ComboTargetSpec::new("openai", "m1").with_route_identity("route-v1"),
        ComboTargetSpec::new("anthropic", "m2").with_route_identity("route-v2"),
    ];
    let turn1 = exec.execute(
        &ComboTurnRequest {
            combo_id: "c1".into(),
            body: json!({"model": "combo/c1", "input": "initial task"}),
            targets: targets.clone(),
            allow_paid: false,
            quota_only: true,
            lane: Some("lane-q".into()),
            prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
        },
        &mut disp,
        &mut shared_ledger,
    );
    assert_eq!(turn1.status, 200);
    assert_eq!(shared_ledger.judgment_dispatch_count(), 1);
    assert_eq!(shared_ledger.turn_dispatch_count(), 1);

    let mut turn2_ledger = ComboDispatchLedger::new();
    let turn2 = exec.execute(
        &ComboTurnRequest {
            combo_id: "c1".into(),
            body: json!({
                "model": "combo/c1",
                "input": [{"type": "function_call_output", "call_id": "k1", "output": "ok"}]
            }),
            targets,
            allow_paid: false,
            quota_only: true,
            lane: Some("lane-q".into()),
            prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
        },
        &mut disp,
        &mut turn2_ledger,
    );
    assert!(turn2.pinned);
    assert_eq!(turn2.selected_target.as_deref(), Some("openai/m1"));

    // Second turn with per_turn_effort=true queries ONLY the pinned target and emits SessionEffort.
    let engine_high = JevDecisionEngine::new(
        clock.clone(),
        pins.clone(),
        counters.clone(),
        Arc::new(MockJev {
            response: json!({"answers": {"route": {"choice": "openai/m1:high"}}}),
        }),
    );
    let snap2 = pins.snapshot_for_request("ns", "c1", "lane1");
    let second = engine_high
        .decide_with_ledger(
            &JevDecisionRequest {
                body: json!({"input": "harder step"}),
                candidates: cands.clone(),
                subscription_fallback: false,
                timeout_ms: Some(4_000),
                session_pin: Some((pin_cfg, snap2.clone())),
                cancel: CancellationToken::new(),
            },
            Some(&shared_ledger),
        )
        .await
        .unwrap();
    assert!(second.pinned);
    assert_eq!(second.pin_reason, Some(JevSessionPinReason::SessionEffort));
    assert_eq!(second.target_key, "openai/m1");
    assert_eq!(second.effort.as_deref(), Some("high"));

    // Timeout on per_turn_effort falls back to pinned target + effort.
    let engine_fail =
        JevDecisionEngine::new(clock.clone(), pins.clone(), counters, Arc::new(FailingJev));
    let third = engine_fail
        .decide_with_ledger(
            &JevDecisionRequest {
                body: json!({"input": "step 3"}),
                candidates: cands.clone(),
                subscription_fallback: false,
                timeout_ms: Some(4_000),
                session_pin: Some((pin_cfg, snap2)),
                cancel: CancellationToken::new(),
            },
            Some(&shared_ledger),
        )
        .await
        .unwrap();
    assert!(third.pinned);
    assert_eq!(third.pin_reason, Some(JevSessionPinReason::SessionEffort));
    assert_eq!(third.target_key, "openai/m1");
    assert_eq!(third.effort.as_deref(), Some("low"));
    assert_eq!(third.gate, JevGate::Timeout);

    // Assistant/tool tails NEVER leak <codex_internal_context>; structured tool output IS extracted.
    let st = build_jev_state(
        &json!({
            "input": [
                {"role": "user", "content": "fix bug"},
                {"role": "assistant", "content": "<codex_internal_context>INTERNAL_SECRET_GOAL</codex_internal_context>"},
                {"type": "function_call_output", "call_id": "c1", "output": [{"type": "text", "text": "structured result ok"}]}
            ]
        }),
        &cands,
    );
    assert!(st.get("previous_assistant").is_none());
    assert_eq!(
        st["step"]["last_tool_output_tail"].as_str(),
        Some("structured result ok")
    );
}

#[test]
fn cooldown_flock_contention_and_crash_safe_release() {
    let now = 1_700_000_000_000u64;
    // Cooldown flush returns Ok(false) and preserves dirty state when OS flock is held.
    let dir = std::env::temp_dir().join(format!(
        "ocx-p16-lock-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let lock_file = dir.join("combo-cooldowns.json.lock");
    let held_lock = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&lock_file)
        .unwrap();
    held_lock.try_lock().unwrap();
    let clock = Arc::new(ManualClock::new(now));
    let store = PersistedCooldownStore::with_dir(&dir, clock.clone());
    let key = cooldown_map_key("c", "openai", "m1");
    store.set(
        key.clone(),
        StoredCooldownRow {
            cooldown_until: now + 60_000,
            status: Some(429),
            quota_exhausted: Some(true),
            exhaustion_only: None,
        },
    );
    assert!(!store.flush().unwrap());
    // Dropping the handle releases the OS flock without deleting the lock file (crash-safe).
    drop(held_lock);
    assert!(lock_file.exists());
    assert!(store.flush().unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}
