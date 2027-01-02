//! Unified turn-level combo failover executor with paid-target opt-in guard,
//! persistent cooldowns, tool-loop pinning, preflight buffering, and strict D12
//! post-output failover prohibition via shared dispatch ledger + `TurnCoordinatorState`.

use std::sync::Arc;

use bytes::Bytes;
use ocx_protocol::{DispatchIntent, OutputCommitGateOptions, SendClass, TurnCoordinatorState};
use serde_json::{Value, json};

use crate::combo_cooldown::{DEFAULT_COOLDOWN, parse_retry_after};
use crate::turn_guard::combo_execution_budget_policy;

use super::pin::{PinnedPickResult, RecalledComboTarget, ToolLoopRecallStore};
use super::preflight::{
    ComboStreamPreflight, PreflightConfig, PreflightDecision, StreamEvent,
    required_tool_contract_of,
};
use super::store::{PersistedCooldownStore, StoredCooldownRow, cooldown_map_key};
use super::{Clock, ComboTargetSpec};
pub use super::{ComboDispatchLedger, DispatchRecord};

pub const PAID_CONSENT_REQUIRED_CODE: &str = "combo_metered_consent_required";
pub const COMBO_UNAVAILABLE_CODE: &str = "combo_unavailable";

#[derive(Debug, Clone)]
pub enum UpstreamStep {
    CheckHoldExpiry,
    Event(StreamEvent),
    TransportError {
        status: u16,
        code: String,
        retry_after: Option<String>,
    },
}

pub trait TargetStream {
    fn next_step(&mut self) -> Option<UpstreamStep>;
}

impl TargetStream for std::vec::IntoIter<UpstreamStep> {
    fn next_step(&mut self) -> Option<UpstreamStep> {
        self.next()
    }
}

pub enum TargetAttemptResult {
    HttpError {
        status: u16,
        code: String,
        retry_after: Option<String>,
        should_retry_header: Option<String>,
        quota_exhausted: bool,
    },
    Stream {
        should_retry_header: Option<String>,
        stream: Box<dyn TargetStream>,
    },
}

pub trait ComboTargetDispatcher {
    fn dispatch(&mut self, target: &ComboTargetSpec, request_body: &Value) -> TargetAttemptResult;
}

#[derive(Debug, Clone)]
pub struct ComboTurnRequest {
    pub combo_id: String,
    pub body: Value,
    pub targets: Vec<ComboTargetSpec>,
    pub allow_paid: bool,
    pub quota_only: bool,
    pub lane: Option<String>,
    pub prelude_hold_ms: u64,
}

#[derive(Debug, Clone)]
pub struct ComboTurnOutcome {
    pub status: u16,
    pub selected_target: Option<String>,
    pub pinned: bool,
    pub emitted_frames: Vec<Bytes>,
    pub error_code: Option<String>,
    pub error_body: Option<Value>,
}

impl ComboTurnOutcome {
    fn error(status: u16, pinned: bool, code: &str, err_type: &str, message: &str) -> Self {
        Self {
            status,
            selected_target: None,
            pinned,
            emitted_frames: Vec::new(),
            error_code: Some(code.to_owned()),
            error_body: Some(json!({
                "error": { "type": err_type, "code": code, "message": message }
            })),
        }
    }
}

pub struct ComboTurnExecutor {
    clock: Arc<dyn Clock>,
    cooldowns: Arc<PersistedCooldownStore>,
    recall: Arc<ToolLoopRecallStore>,
}

impl ComboTurnExecutor {
    pub fn new(
        clock: Arc<dyn Clock>,
        cooldowns: Arc<PersistedCooldownStore>,
        recall: Arc<ToolLoopRecallStore>,
    ) -> Self {
        Self {
            clock,
            cooldowns,
            recall,
        }
    }

    pub fn execute(
        &self,
        req: &ComboTurnRequest,
        dispatcher: &mut dyn ComboTargetDispatcher,
        ledger: &mut ComboDispatchLedger,
    ) -> ComboTurnOutcome {
        let writer_gen = self.recall.current_generation();
        let (candidates, pinned) = match self.order_candidates(req) {
            Ok(pair) => pair,
            Err(outcome) => return outcome,
        };
        let (eligible, paid_blocked_any, cooling_any) = self.filter_eligible(req, candidates);
        if eligible.is_empty() {
            return if paid_blocked_any && !cooling_any {
                ComboTurnOutcome::error(
                    403,
                    pinned,
                    PAID_CONSENT_REQUIRED_CODE,
                    "permission_error",
                    "Explicit paid consent is required before dispatching metered targets",
                )
            } else {
                ComboTurnOutcome::error(
                    503,
                    pinned,
                    COMBO_UNAVAILABLE_CODE,
                    "server_error",
                    "No available targets for combo",
                )
            };
        }

        let mut coord = TurnCoordinatorState::with_config(
            combo_execution_budget_policy(eligible.len()),
            OutputCommitGateOptions::default(),
        );
        let required_tool = required_tool_contract_of(&req.body);
        let mut last_status = 503u16;
        let mut last_code: Option<String> = Some(COMBO_UNAVAILABLE_CODE.to_owned());

        for (idx, target) in eligible.iter().enumerate() {
            if target.requires_paid_consent() && !req.allow_paid {
                continue;
            }
            if ledger.first_output_committed || !coord.can_replay() {
                break;
            }
            let send_class = if idx == 0 {
                SendClass::Initial
            } else {
                SendClass::ComboFailover
            };
            let target_key = target.target_key();
            let Ok(permit) = coord.reserve_dispatch(&DispatchIntent::new(send_class, &target_key))
            else {
                break;
            };
            if !coord.confirm_dispatch(&permit) {
                let _ = coord.release_dispatch(&permit);
                break;
            }
            ledger.note_turn_dispatch(target.requires_paid_consent());

            match dispatcher.dispatch(target, &req.body) {
                TargetAttemptResult::HttpError {
                    status,
                    code,
                    retry_after,
                    should_retry_header,
                    quota_exhausted,
                } => {
                    coord.observe_response_headers(should_retry_header.as_deref());
                    let retryable =
                        (status == 429 || status == 529 || (500..=599).contains(&status))
                            && coord.can_replay();
                    if retryable {
                        self.cool_target(
                            &req.combo_id,
                            target,
                            status,
                            retry_after.as_deref(),
                            quota_exhausted,
                        );
                    }
                    ledger.record_failed(idx, target_key.clone(), send_class, status, &code);
                    last_status = status;
                    last_code = Some(code);
                    if !retryable {
                        return ComboTurnOutcome {
                            status,
                            selected_target: Some(target_key),
                            pinned,
                            emitted_frames: Vec::new(),
                            error_code: last_code,
                            error_body: None,
                        };
                    }
                }
                TargetAttemptResult::Stream {
                    should_retry_header,
                    mut stream,
                } => {
                    coord.observe_response_headers(should_retry_header.as_deref());
                    let mut preflight = ComboStreamPreflight::new(
                        PreflightConfig {
                            required_tool: required_tool.clone(),
                            prelude_hold_ms: req.prelude_hold_ms,
                            ..PreflightConfig::default()
                        },
                        Arc::clone(&self.clock),
                    );
                    match self.drive_stream(
                        idx,
                        send_class,
                        target,
                        &mut *stream,
                        &mut preflight,
                        &mut coord,
                        ledger,
                    ) {
                        StreamDriveOutcome::Completed {
                            status,
                            emitted_frames,
                            error_code,
                        } => {
                            if status == 200
                                && let Some(lane) = &req.lane
                            {
                                self.recall.remember(
                                    lane,
                                    RecalledComboTarget {
                                        combo_id: req.combo_id.clone(),
                                        provider: target.provider.clone(),
                                        model: target.model.clone(),
                                        route_identity: target.route_identity.clone(),
                                        serving_model: Some(target.model.clone()),
                                        turn_effort: None,
                                    },
                                    &target.model,
                                    writer_gen,
                                );
                            }
                            return ComboTurnOutcome {
                                status,
                                selected_target: Some(target_key),
                                pinned,
                                emitted_frames,
                                error_code,
                                error_body: None,
                            };
                        }
                        StreamDriveOutcome::FailOver {
                            status,
                            code,
                            retry_after,
                            quota_exhausted,
                        } => {
                            self.cool_target(
                                &req.combo_id,
                                target,
                                status,
                                retry_after.as_deref(),
                                quota_exhausted,
                            );
                            last_status = status;
                            last_code = Some(code);
                        }
                    }
                }
            }
        }

        ComboTurnOutcome {
            status: last_status,
            selected_target: None,
            pinned,
            emitted_frames: Vec::new(),
            error_code: last_code,
            error_body: None,
        }
    }

    fn order_candidates(
        &self,
        req: &ComboTurnRequest,
    ) -> Result<(Vec<ComboTargetSpec>, bool), ComboTurnOutcome> {
        let pin = self.recall.resolve_tool_loop_pin(
            &req.combo_id,
            req.lane.as_deref(),
            &req.body,
            &req.targets,
            req.quota_only,
            |t| {
                (!t.requires_paid_consent() || req.allow_paid)
                    && self
                        .cooldowns
                        .is_cooling(&req.combo_id, &t.provider, &t.model)
                        .is_none()
            },
            |t| {
                self.cooldowns
                    .is_cooling(&req.combo_id, &t.provider, &t.model)
                    .is_some_and(|row| row.quota_exhausted == Some(true))
            },
            |t, recalled| recalled.is_some() && t.route_identity.as_deref() == recalled,
        );
        match pin {
            PinnedPickResult::QuotaExhausted => Err(ComboTurnOutcome::error(
                429,
                true,
                "tool_loop_quota_exhausted",
                "rate_limit_error",
                "Pinned tool-loop target is quota exhausted",
            )),
            PinnedPickResult::Pinned { target_key, .. } => {
                let mut ordered = Vec::new();
                if let Some(t) = req.targets.iter().find(|t| t.target_key() == target_key) {
                    ordered.push(t.clone());
                }
                if !req.quota_only {
                    for t in &req.targets {
                        if t.target_key() != target_key {
                            ordered.push(t.clone());
                        }
                    }
                }
                Ok((ordered, true))
            }
            PinnedPickResult::NotPinned => Ok((req.targets.clone(), false)),
        }
    }

    fn filter_eligible(
        &self,
        req: &ComboTurnRequest,
        candidates: Vec<ComboTargetSpec>,
    ) -> (Vec<ComboTargetSpec>, bool, bool) {
        let mut eligible = Vec::new();
        let (mut paid_blocked, mut cooling) = (false, false);
        for target in candidates {
            if target.disabled {
                continue;
            }
            if target.requires_paid_consent() && !req.allow_paid {
                paid_blocked = true;
                continue;
            }
            if self
                .cooldowns
                .is_cooling(&req.combo_id, &target.provider, &target.model)
                .is_some()
            {
                cooling = true;
                continue;
            }
            eligible.push(target);
        }
        (eligible, paid_blocked, cooling)
    }

    #[allow(clippy::too_many_arguments)]
    fn drive_stream(
        &self,
        ordinal: usize,
        send_class: SendClass,
        target: &ComboTargetSpec,
        stream: &mut dyn TargetStream,
        preflight: &mut ComboStreamPreflight,
        coord: &mut TurnCoordinatorState,
        ledger: &mut ComboDispatchLedger,
    ) -> StreamDriveOutcome {
        let mut emitted = Vec::new();
        let mut terminal_status = 200u16;
        let mut terminal_code: Option<String> = None;

        while let Some(step) = stream.next_step() {
            match step {
                UpstreamStep::CheckHoldExpiry => {
                    if let Some(flushed) = preflight.check_hold_expiry(coord) {
                        Self::emit_frames(flushed, &mut emitted, ledger);
                    }
                }
                UpstreamStep::TransportError {
                    status,
                    code,
                    retry_after,
                } => {
                    if let Some(flushed) = preflight.check_hold_expiry(coord) {
                        Self::emit_frames(flushed, &mut emitted, ledger);
                    }
                    if !ledger.first_output_committed
                        && !preflight.is_committed()
                        && coord.can_replay()
                    {
                        ledger.record_failed(
                            ordinal,
                            target.target_key(),
                            send_class,
                            status,
                            &code,
                        );
                        return StreamDriveOutcome::FailOver {
                            status,
                            code,
                            retry_after,
                            quota_exhausted: status == 429 || status == 402,
                        };
                    }
                    terminal_status = status;
                    terminal_code = Some(code);
                    break;
                }
                UpstreamStep::Event(event) => match preflight.feed(event, coord) {
                    PreflightDecision::Hold => {}
                    PreflightDecision::CommitAndFlush { frames } => {
                        Self::emit_frames(frames, &mut emitted, ledger);
                    }
                    PreflightDecision::FailOver {
                        status,
                        code,
                        retry_after,
                        quota_exhausted,
                    } => {
                        ledger.record_failed(
                            ordinal,
                            target.target_key(),
                            send_class,
                            status,
                            &code,
                        );
                        return StreamDriveOutcome::FailOver {
                            status,
                            code,
                            retry_after,
                            quota_exhausted,
                        };
                    }
                    PreflightDecision::TerminalPassThrough {
                        frames,
                        status,
                        code,
                    } => {
                        Self::emit_frames(frames, &mut emitted, ledger);
                        terminal_status = status;
                        terminal_code = code;
                        break;
                    }
                },
            }
        }

        if let Some(flushed) = preflight.flush_on_eof(coord) {
            Self::emit_frames(flushed, &mut emitted, ledger);
        }
        let bytes_emitted = emitted.iter().map(Bytes::len).sum();
        ledger.records.push(DispatchRecord {
            ordinal,
            target_key: target.target_key(),
            send_class,
            status: terminal_status,
            error_code: terminal_code.clone(),
            committed_output: ledger.first_output_committed,
            bytes_emitted,
        });
        StreamDriveOutcome::Completed {
            status: terminal_status,
            emitted_frames: emitted,
            error_code: terminal_code,
        }
    }

    fn emit_frames(frames: Vec<Bytes>, out: &mut Vec<Bytes>, ledger: &mut ComboDispatchLedger) {
        if frames.is_empty() {
            return;
        }
        ledger.first_output_committed = true;
        for f in frames {
            ledger.total_emitted_bytes = ledger.total_emitted_bytes.saturating_add(f.len());
            out.push(f);
        }
    }

    fn cool_target(
        &self,
        combo_id: &str,
        target: &ComboTargetSpec,
        status: u16,
        retry_after: Option<&str>,
        quota_exhausted: bool,
    ) {
        let now_sys =
            std::time::UNIX_EPOCH + std::time::Duration::from_millis(self.clock.now_epoch_ms());
        let delay = retry_after
            .and_then(|v| parse_retry_after(v, now_sys))
            .unwrap_or(DEFAULT_COOLDOWN);
        let until = self
            .clock
            .now_epoch_ms()
            .saturating_add(delay.as_millis().min(u64::MAX as u128) as u64);
        let key = cooldown_map_key(combo_id, &target.provider, &target.model);
        self.cooldowns.set(
            key,
            StoredCooldownRow {
                cooldown_until: until,
                status: Some(status),
                quota_exhausted: quota_exhausted.then_some(true),
                exhaustion_only: None,
            },
        );
    }
}

enum StreamDriveOutcome {
    Completed {
        status: u16,
        emitted_frames: Vec<Bytes>,
        error_code: Option<String>,
    },
    FailOver {
        status: u16,
        code: String,
        retry_after: Option<String>,
        quota_exhausted: bool,
    },
}
