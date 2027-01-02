//! Runtime JEV decision engine, separate judgment-vs-turn counters, and
//! `POST /api/combos/decision-test` handler matching `src/combos/jev*.ts`
//! and `src/server/management/decision-routes.ts`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub use super::jev_pin::{
    JEV_SESSION_PIN_CAPACITY, JevSessionPinConfig, JevSessionPinReason, JevSessionPinStore,
    PinReuseOutcome, PinStartSnapshot,
};
use super::jev_pure::{
    CANONICAL_JEV_PROVIDER_ID, JEV_MAX_REQUEST_BYTES, JevCandidate, JevDecisionBackend, JevGate,
    build_jev_state, candidates_fit_request_bounds, fallback_effort_at_or_below_medium,
    has_jev_decision_state, is_system_one_endpoint, parse_jev_decision,
    resolve_decision_timeout_ms, validate_decision_timeout_ms, validate_self_hosted_api_key,
};
use super::{Clock, ComboDispatchLedger};

pub const PROBE_TASK: &str = "Verify the configured decision method with a two-option probe.";
pub const MAX_DECISION_MODEL_CHARS: usize = 512;

/// Strict separation of JEV judgment dispatches vs actual turn dispatches.
#[derive(Debug, Default)]
pub struct JevDispatchCounters {
    judgment_dispatches: AtomicU64,
    turn_dispatches: AtomicU64,
}

impl JevDispatchCounters {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inc_judgment(&self) -> u64 {
        self.judgment_dispatches.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn inc_turn(&self) -> u64 {
        self.turn_dispatches.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub fn judgment_count(&self) -> u64 {
        self.judgment_dispatches.load(Ordering::SeqCst)
    }

    pub fn turn_count(&self) -> u64 {
        self.turn_dispatches.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Clone)]
pub struct JevJudgmentRequest {
    pub backend: JevDecisionBackend,
    pub state: Value,
    pub candidates: Vec<JevCandidate>,
    pub serialized_body: String,
    pub timeout_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JevBackendError {
    Timeout,
    Network(String),
    Redirect,
    Http(u16),
    Malformed(String),
    MissingKey,
    DisabledProvider(String),
}

pub type JevFuture<'a> = Pin<Box<dyn Future<Output = Result<Value, JevBackendError>> + Send + 'a>>;

pub trait JevDecisionBackendClient: Send + Sync {
    fn backend_kind(&self) -> JevDecisionBackend;
    fn judge<'a>(&'a self, req: JevJudgmentRequest) -> JevFuture<'a>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct JevDecision {
    pub backend: JevDecisionBackend,
    pub target_key: String,
    pub effort: Option<String>,
    pub gate: JevGate,
    pub latency_ms: u64,
    pub confidence: Option<f64>,
    pub chosen_probability: Option<f64>,
    pub pinned: bool,
    pub pin_reason: Option<JevSessionPinReason>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JevResolveError {
    Cancelled,
    DisabledProvider(String),
}

pub struct JevDecisionRequest {
    pub body: Value,
    pub candidates: Vec<JevCandidate>,
    pub subscription_fallback: bool,
    pub timeout_ms: Option<u64>,
    pub session_pin: Option<(JevSessionPinConfig, PinStartSnapshot)>,
    pub cancel: CancellationToken,
}

pub struct JevDecisionEngine {
    clock: Arc<dyn Clock>,
    pins: Arc<JevSessionPinStore>,
    counters: Arc<JevDispatchCounters>,
    backend: Arc<dyn JevDecisionBackendClient>,
}

impl JevDecisionEngine {
    pub fn new(
        clock: Arc<dyn Clock>,
        pins: Arc<JevSessionPinStore>,
        counters: Arc<JevDispatchCounters>,
        backend: Arc<dyn JevDecisionBackendClient>,
    ) -> Self {
        Self {
            clock,
            pins,
            counters,
            backend,
        }
    }

    pub fn counters(&self) -> &Arc<JevDispatchCounters> {
        &self.counters
    }

    pub fn pins(&self) -> &Arc<JevSessionPinStore> {
        &self.pins
    }

    pub fn commit_pin_completion(
        &self,
        snapshot: &PinStartSnapshot,
        completed_target_key: &str,
        decision: &JevDecision,
    ) {
        self.pins.commit_completion(
            snapshot,
            completed_target_key,
            decision.gate,
            &decision.target_key,
            decision.effort.clone(),
            decision.backend,
        );
    }

    pub async fn decide(&self, req: &JevDecisionRequest) -> Result<JevDecision, JevResolveError> {
        self.decide_with_ledger(req, None).await
    }

    /// Run a JEV decision while recording judgment dispatches onto the shared turn
    /// [`ComboDispatchLedger`] (keeping judgment counters strictly separated from turn dispatches).
    pub async fn decide_with_ledger(
        &self,
        req: &JevDecisionRequest,
        ledger: Option<&ComboDispatchLedger>,
    ) -> Result<JevDecision, JevResolveError> {
        if req.cancel.is_cancelled() {
            return Err(JevResolveError::Cancelled);
        }
        let started_ms = self.clock.now_mono_ms();
        let backend_kind = self.backend.backend_kind();

        let Some(first) = pick_first_eligible(&req.candidates, req.subscription_fallback) else {
            return Ok(fallback_decision(
                backend_kind,
                String::new(),
                None,
                JevGate::NoChoices,
                0,
                false,
                None,
            ));
        };
        let mut fallback_key = first.key.clone();
        let mut fallback_effort = fallback_effort_at_or_below_medium(&first.reasoning_efforts);
        let mut query_candidates: Vec<JevCandidate> = req.candidates.clone();
        let mut pin_locked = false;
        let mut pin_reason = None;

        if let Some((pin_cfg, ref snap)) = req.session_pin {
            match self.pins.try_reuse(snap, pin_cfg, &req.candidates) {
                PinReuseOutcome::Hit {
                    target_key,
                    effort,
                    backend,
                } if !pin_cfg.per_turn_effort => {
                    return Ok(JevDecision {
                        backend,
                        target_key,
                        effort,
                        gate: JevGate::Apply,
                        latency_ms: 0,
                        confidence: None,
                        chosen_probability: None,
                        pinned: true,
                        pin_reason: Some(JevSessionPinReason::Session),
                    });
                }
                PinReuseOutcome::Hit {
                    target_key,
                    effort,
                    backend,
                } => {
                    if let Some(pinned_cand) = req.candidates.iter().find(|c| c.key == target_key) {
                        if pinned_cand.options().len() <= 1 {
                            return Ok(JevDecision {
                                backend,
                                target_key,
                                effort,
                                gate: JevGate::Apply,
                                latency_ms: 0,
                                confidence: None,
                                chosen_probability: None,
                                pinned: true,
                                pin_reason: Some(JevSessionPinReason::SessionEffort),
                            });
                        }
                        query_candidates = vec![pinned_cand.clone()];
                        fallback_key = target_key;
                        fallback_effort = effort;
                        pin_locked = true;
                        pin_reason = Some(JevSessionPinReason::SessionEffort);
                    }
                }
                PinReuseOutcome::Released(reason) => pin_reason = Some(reason),
                PinReuseOutcome::Miss => {}
            }
        }

        let latency = || self.clock.now_mono_ms().saturating_sub(started_ms);
        if !candidates_fit_request_bounds(&query_candidates) {
            return Ok(fallback_decision(
                backend_kind,
                fallback_key,
                fallback_effort,
                JevGate::Invalid,
                latency(),
                pin_locked,
                pin_reason,
            ));
        }

        let state = build_jev_state(&req.body, &query_candidates);
        if !has_jev_decision_state(&state) {
            return Ok(fallback_decision(
                backend_kind,
                fallback_key,
                fallback_effort,
                JevGate::NoState,
                latency(),
                pin_locked,
                pin_reason,
            ));
        }

        let timeout_ms = resolve_decision_timeout_ms(req.timeout_ms);
        let serialized_body = json!({
            "state": state,
            "candidates": query_candidates.iter().map(|c| &c.key).collect::<Vec<_>>(),
        })
        .to_string();
        if serialized_body.len() > JEV_MAX_REQUEST_BYTES {
            return Ok(fallback_decision(
                backend_kind,
                fallback_key,
                fallback_effort,
                JevGate::Invalid,
                latency(),
                pin_locked,
                pin_reason,
            ));
        }

        self.counters.inc_judgment();
        if let Some(l) = ledger {
            l.record_judgment_dispatch();
        }
        let fut = self.backend.judge(JevJudgmentRequest {
            backend: backend_kind,
            state,
            candidates: query_candidates.clone(),
            serialized_body,
            timeout_ms,
        });
        let outcome = tokio::select! {
            biased;
            _ = req.cancel.cancelled() => return Err(JevResolveError::Cancelled),
            res = tokio::time::timeout(Duration::from_millis(timeout_ms), fut) => res,
        };

        let payload = match outcome {
            Err(_) => {
                return Ok(fallback_decision(
                    backend_kind,
                    fallback_key,
                    fallback_effort,
                    JevGate::Timeout,
                    latency(),
                    pin_locked,
                    pin_reason,
                ));
            }
            Ok(Err(JevBackendError::DisabledProvider(msg))) => {
                return Err(JevResolveError::DisabledProvider(msg));
            }
            Ok(Err(err)) => {
                let gate = match err {
                    JevBackendError::Timeout => JevGate::Timeout,
                    JevBackendError::Network(_) => JevGate::Network,
                    JevBackendError::Redirect => JevGate::Redirect,
                    JevBackendError::Http(_) => JevGate::Http,
                    JevBackendError::Malformed(_) => JevGate::Malformed,
                    JevBackendError::MissingKey => JevGate::MissingKey,
                    JevBackendError::DisabledProvider(_) => unreachable!(),
                };
                return Ok(fallback_decision(
                    backend_kind,
                    fallback_key,
                    fallback_effort,
                    gate,
                    latency(),
                    pin_locked,
                    pin_reason,
                ));
            }
            Ok(Ok(val)) => val,
        };

        if req.cancel.is_cancelled() {
            return Err(JevResolveError::Cancelled);
        }

        match parse_jev_decision(&payload, &query_candidates) {
            Ok(parsed) => Ok(JevDecision {
                backend: backend_kind,
                target_key: parsed.target_key,
                effort: parsed.effort,
                gate: JevGate::Apply,
                latency_ms: latency(),
                confidence: parsed.confidence,
                chosen_probability: parsed.chosen_probability,
                pinned: pin_locked,
                pin_reason,
            }),
            Err(_) => Ok(fallback_decision(
                backend_kind,
                fallback_key,
                fallback_effort,
                JevGate::Invalid,
                latency(),
                pin_locked,
                pin_reason,
            )),
        }
    }
}

fn fallback_decision(
    backend: JevDecisionBackend,
    target_key: String,
    effort: Option<String>,
    gate: JevGate,
    latency_ms: u64,
    pinned: bool,
    pin_reason: Option<JevSessionPinReason>,
) -> JevDecision {
    JevDecision {
        backend,
        target_key,
        effort,
        gate,
        latency_ms,
        confidence: None,
        chosen_probability: None,
        pinned,
        pin_reason,
    }
}

fn pick_first_eligible(
    candidates: &[JevCandidate],
    subscription_fallback: bool,
) -> Option<&JevCandidate> {
    if subscription_fallback && let Some(unmetered) = candidates.iter().find(|c| !c.metered) {
        return Some(unmetered);
    }
    candidates.first()
}

#[derive(Debug, Clone)]
pub struct DecisionProviderRow {
    pub adapter: String,
    pub base_url: Option<String>,
    pub default_model: Option<String>,
    pub api_key: Option<String>,
    pub disabled: bool,
}

#[derive(Debug, Default, Clone)]
pub struct DecisionTestConfig {
    pub providers: HashMap<String, DecisionProviderRow>,
}

/// `POST /api/combos/decision-test` handler logic matching `src/server/management/decision-routes.ts`.
pub async fn handle_decision_test_request(
    raw_body: &[u8],
    config: &DecisionTestConfig,
    engine: &JevDecisionEngine,
    cancel: CancellationToken,
) -> (u16, Value) {
    let Ok(parsed) = serde_json::from_slice::<Value>(raw_body) else {
        return (400, json!({ "error": "invalid JSON body" }));
    };
    let Some(obj) = parsed.as_object() else {
        return (400, json!({ "error": "request body must be an object" }));
    };
    let decision_provider = match parse_optional_str(obj, "decisionProvider") {
        Ok(v) => v,
        Err(msg) => return (400, json!({ "error": msg })),
    };
    let decision_model = match parse_optional_str(obj, "decisionModel") {
        Ok(v) => v,
        Err(msg) => return (400, json!({ "error": msg })),
    };
    if let Err(msg) = parse_optional_str(obj, "comboId") {
        return (400, json!({ "error": msg }));
    }
    if decision_provider.is_some() && decision_model.is_some() {
        return (
            400,
            json!({ "error": "choose either decisionProvider or decisionModel, not both" }),
        );
    }

    let timeout_ms = match obj.get("decisionTimeoutMs") {
        None | Some(Value::Null) => None,
        Some(v) => {
            let Some(n) = v.as_i64() else {
                return (
                    400,
                    json!({ "error": "decisionTimeoutMs must be an integer from 1000 to 120000" }),
                );
            };
            match validate_decision_timeout_ms(Some(n)) {
                Ok(valid) => Some(valid),
                Err(msg) => return (400, json!({ "error": msg })),
            }
        }
    };

    if let Some(ref prov_id) = decision_provider
        && let Some(err) = validate_provider_for_test(prov_id, config)
    {
        return (400, err);
    }
    if let Some(ref dm) = decision_model
        && dm.len() > MAX_DECISION_MODEL_CHARS
    {
        return (400, json!({ "error": "decisionModel is too long" }));
    }

    let req = JevDecisionRequest {
        body: json!({ "input": PROBE_TASK }),
        candidates: vec![JevCandidate {
            key: "probe/decision".to_owned(),
            provider: "probe".to_owned(),
            model: "decision".to_owned(),
            reasoning_efforts: vec!["low".to_owned(), "high".to_owned()],
            model_profile: None,
            cost_tier: None,
            quota_tier: None,
            metered: false,
        }],
        subscription_fallback: false,
        timeout_ms,
        session_pin: None,
        cancel,
    };

    match engine.decide(&req).await {
        Ok(decision) => {
            let mut body = serde_json::Map::new();
            body.insert("ok".to_owned(), json!(decision.gate == JevGate::Apply));
            body.insert("backend".to_owned(), json!(decision.backend));
            body.insert("gate".to_owned(), json!(decision.gate));
            body.insert("latencyMs".to_owned(), json!(decision.latency_ms));
            if decision.gate == JevGate::Apply
                && let Some(effort) = decision.effort
            {
                body.insert("effort".to_owned(), json!(effort));
            }
            (200, Value::Object(body))
        }
        Err(JevResolveError::Cancelled) => (499, json!({ "error": "cancelled" })),
        Err(JevResolveError::DisabledProvider(msg)) => (403, json!({ "error": msg })),
    }
}

fn validate_provider_for_test(prov_id: &str, config: &DecisionTestConfig) -> Option<Value> {
    if prov_id == CANONICAL_JEV_PROVIDER_ID {
        if config.providers.get(prov_id).is_some_and(|r| r.disabled) {
            return Some(
                json!({ "error": format!("decisionProvider \"{prov_id}\" is not usable (disabled)"), "issue": "disabled" }),
            );
        }
        return None;
    }
    let Some(row) = config.providers.get(prov_id) else {
        return Some(
            json!({ "error": format!("decisionProvider \"{prov_id}\" is not a configured decision service") }),
        );
    };
    if row.adapter != "jev-decision" {
        return Some(
            json!({ "error": format!("decisionProvider \"{prov_id}\" is not a configured decision service") }),
        );
    }
    if row.disabled {
        return Some(
            json!({ "error": format!("decisionProvider \"{prov_id}\" is not usable (disabled)"), "issue": "disabled" }),
        );
    }
    if !is_system_one_endpoint(row.base_url.as_deref().unwrap_or("")) {
        return Some(
            json!({ "error": format!("decisionProvider \"{prov_id}\" is not usable (endpoint)"), "issue": "endpoint" }),
        );
    }
    if row
        .default_model
        .as_deref()
        .map(str::trim)
        .unwrap_or("")
        .is_empty()
    {
        return Some(
            json!({ "error": format!("decisionProvider \"{prov_id}\" is not usable (model)"), "issue": "model" }),
        );
    }
    if let Err(err) = validate_self_hosted_api_key(prov_id, row.api_key.as_deref()) {
        return Some(json!({ "error": err }));
    }
    None
}

fn parse_optional_str(
    obj: &serde_json::Map<String, Value>,
    key: &str,
) -> Result<Option<String>, &'static str> {
    match obj.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
        }
        _ => Err("decisionProvider, decisionModel and comboId must be strings"),
    }
}
