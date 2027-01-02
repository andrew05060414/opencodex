//! Combo stream preflight buffering:
//! - Required-tool contract gate (`required_tool_contract_unsatisfied`)
//! - 1-second injectable-clock reasoning/progress prelude buffer (`0.9s` switches, `1.1s` commits)
//! - D12 first-output boundary enforcement via `ocx_protocol::TurnCoordinatorState`

use std::collections::BTreeSet;
use std::sync::Arc;

use bytes::Bytes;
use ocx_protocol::{
    DEFAULT_MAX_SSE_FRAME_BYTES, SealReason, TurnCoordinatorState, max_sse_frames_per_feed,
};
use serde_json::{Value, json};

use super::Clock;
use super::preflight_classify::{
    MESSAGE_TEXT_EVENTS, classify_incomplete_terminal, extract_error_fields, has_refusal_in_output,
    incomplete_is_retryable, is_commentary_message_item, is_control_event, is_minimal_keepalive,
    is_reasoning_event, is_replay_unsafe, is_text_or_commentary_event,
    item_done_satisfies_contract,
};
pub use super::required_tool::{
    COMBO_DEGENERATE_COMPLETION_CODE, REQUIRED_TOOL_CONTRACT_CODE, RequiredToolContract,
    RequiredToolVerdict, judge_buffered_required_tool, required_tool_contract_of,
};
use super::required_tool::{item_is_hosted_call, item_satisfies_contract};

pub const COMBO_STREAM_PRELUDE_HOLD_MS: u64 = 1_000;

#[derive(Debug, Clone)]
pub struct PreflightConfig {
    pub required_tool: Option<RequiredToolContract>,
    pub prelude_hold_ms: u64,
    pub degenerate_prelude: bool,
    pub max_bytes: usize,
    pub max_chunks: usize,
}

impl Default for PreflightConfig {
    fn default() -> Self {
        Self {
            required_tool: None,
            prelude_hold_ms: COMBO_STREAM_PRELUDE_HOLD_MS,
            degenerate_prelude: true,
            max_bytes: DEFAULT_MAX_SSE_FRAME_BYTES,
            max_chunks: max_sse_frames_per_feed(DEFAULT_MAX_SSE_FRAME_BYTES),
        }
    }
}

#[derive(Debug, Clone)]
pub struct StreamEvent {
    pub raw_bytes: Bytes,
    pub payload: Option<Value>,
}

impl StreamEvent {
    pub fn from_json(value: Value) -> Self {
        let event_name = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("message");
        let raw = format!("event: {event_name}\ndata: {value}\n\n");
        Self {
            raw_bytes: Bytes::from(raw),
            payload: Some(value),
        }
    }

    pub fn keepalive_comment() -> Self {
        Self {
            raw_bytes: Bytes::from_static(b": keepalive\n\n"),
            payload: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PreflightDecision {
    Hold,
    CommitAndFlush {
        frames: Vec<Bytes>,
    },
    FailOver {
        status: u16,
        code: String,
        retry_after: Option<String>,
        quota_exhausted: bool,
    },
    TerminalPassThrough {
        frames: Vec<Bytes>,
        status: u16,
        code: Option<String>,
    },
}

/// Pure, clock-injectable preflight state machine for one combo target attempt.
pub struct ComboStreamPreflight {
    config: PreflightConfig,
    clock: Arc<dyn Clock>,
    buffered: Vec<Bytes>,
    buffered_bytes: usize,
    hold_started_ms: Option<u64>,
    commentary_item_ids: BTreeSet<String>,
    required_tool_satisfied: bool,
    hosted_side_effect: bool,
    committed: bool,
}

impl ComboStreamPreflight {
    pub fn new(config: PreflightConfig, clock: Arc<dyn Clock>) -> Self {
        Self {
            config,
            clock,
            buffered: Vec::new(),
            buffered_bytes: 0,
            hold_started_ms: None,
            commentary_item_ids: BTreeSet::new(),
            required_tool_satisfied: false,
            hosted_side_effect: false,
            committed: false,
        }
    }

    pub fn is_committed(&self) -> bool {
        self.committed
    }

    pub fn buffered_len(&self) -> usize {
        self.buffered.len()
    }

    /// Check whether the 1.0s reasoning/progress hold deadline has elapsed.
    pub fn check_hold_expiry(&mut self, coord: &mut TurnCoordinatorState) -> Option<Vec<Bytes>> {
        if self.committed || self.config.required_tool.is_some() {
            return None;
        }
        let start = self.hold_started_ms?;
        if self.clock.now_mono_ms().saturating_sub(start) >= self.config.prelude_hold_ms {
            return Some(self.commit_and_drain(coord));
        }
        None
    }

    pub fn flush_on_eof(&mut self, coord: &mut TurnCoordinatorState) -> Option<Vec<Bytes>> {
        if self.buffered.is_empty() {
            return None;
        }
        Some(self.commit_and_drain(coord))
    }

    fn commit_and_drain(&mut self, coord: &mut TurnCoordinatorState) -> Vec<Bytes> {
        self.committed = true;
        coord.seal_non_replayable();
        std::mem::take(&mut self.buffered)
    }

    fn hold_or_commit(
        &mut self,
        raw: Bytes,
        coord: &mut TurnCoordinatorState,
    ) -> PreflightDecision {
        self.buffered_bytes = self.buffered_bytes.saturating_add(raw.len());
        self.buffered.push(raw);
        if self.buffered_bytes >= self.config.max_bytes
            || self.buffered.len() >= self.config.max_chunks
        {
            PreflightDecision::CommitAndFlush {
                frames: self.commit_and_drain(coord),
            }
        } else {
            PreflightDecision::Hold
        }
    }

    pub fn feed(
        &mut self,
        event: StreamEvent,
        coord: &mut TurnCoordinatorState,
    ) -> PreflightDecision {
        if self.committed {
            return self.feed_after_commit(Vec::new(), event, coord);
        }
        if let Some(flushed) = self.check_hold_expiry(coord) {
            return self.feed_after_commit(flushed, event, coord);
        }
        let Some(payload) = event.payload else {
            return self.hold_or_commit(event.raw_bytes, coord);
        };
        if is_replay_unsafe(&payload) {
            let mut prefix = self.commit_and_drain(coord);
            return self.feed_after_commit(
                std::mem::take(&mut prefix),
                StreamEvent {
                    raw_bytes: event.raw_bytes,
                    payload: Some(payload),
                },
                coord,
            );
        }
        if is_minimal_keepalive(&payload) {
            return self.hold_or_commit(event.raw_bytes, coord);
        }
        if let Ok(raw_str) = serde_json::to_string(&payload)
            && ocx_protocol::is_body_replay_veto(&raw_str)
        {
            let prefix = self.commit_and_drain(coord);
            return self.feed_after_commit(
                prefix,
                StreamEvent {
                    raw_bytes: event.raw_bytes,
                    payload: Some(payload),
                },
                coord,
            );
        }
        let Some(ty) = payload.get("type").and_then(Value::as_str) else {
            self.buffered.push(event.raw_bytes);
            return PreflightDecision::CommitAndFlush {
                frames: self.commit_and_drain(coord),
            };
        };

        if self.config.required_tool.is_none()
            && self.hold_started_ms.is_none()
            && (is_control_event(ty)
                || is_reasoning_event(&payload, ty)
                || self.is_degenerate_commentary(&payload, ty))
        {
            self.hold_started_ms = Some(self.clock.now_mono_ms());
        }

        if matches!(ty, "error" | "response.failed" | "response.incomplete") {
            return self.handle_error_or_incomplete(&payload, ty, event.raw_bytes, coord);
        }
        if ty == "response.completed" {
            return self.handle_completed(&payload, event.raw_bytes, coord);
        }
        if let Some(contract) = self.config.required_tool.clone() {
            return self.handle_required_tool_event(
                &payload,
                ty,
                event.raw_bytes,
                &contract,
                coord,
            );
        }

        if is_control_event(ty)
            || is_reasoning_event(&payload, ty)
            || self.is_degenerate_commentary(&payload, ty)
            || (ty == "response.output_text.delta"
                && payload
                    .get("delta")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty))
        {
            return self.hold_or_commit(event.raw_bytes, coord);
        }

        self.buffered.push(event.raw_bytes);
        PreflightDecision::CommitAndFlush {
            frames: self.commit_and_drain(coord),
        }
    }

    fn feed_after_commit(
        &mut self,
        mut prefix: Vec<Bytes>,
        event: StreamEvent,
        coord: &mut TurnCoordinatorState,
    ) -> PreflightDecision {
        if let Some(payload) = event.payload.as_ref()
            && let Some(ty) = payload.get("type").and_then(Value::as_str)
        {
            if let Some(contract) = self.config.required_tool.clone()
                && ty == "response.output_item.done"
                && let Some(item) = payload.get("item")
            {
                if item_is_hosted_call(item) {
                    self.hosted_side_effect = true;
                }
                if item_done_satisfies_contract(item, &contract) {
                    self.required_tool_satisfied = true;
                }
            }
            if ty == "response.incomplete" {
                prefix.push(event.raw_bytes);
                let (status, code) = classify_incomplete_terminal(payload);
                return PreflightDecision::TerminalPassThrough {
                    frames: prefix,
                    status,
                    code,
                };
            }
            if matches!(ty, "error" | "response.failed") {
                prefix.push(event.raw_bytes);
                let (status, code, _) = extract_error_fields(payload);
                return PreflightDecision::TerminalPassThrough {
                    frames: prefix,
                    status,
                    code: Some(code),
                };
            }
            if ty == "response.completed" {
                match self.handle_completed(payload, event.raw_bytes, coord) {
                    PreflightDecision::TerminalPassThrough {
                        frames,
                        status,
                        code,
                    } => {
                        prefix.extend(frames);
                        return PreflightDecision::TerminalPassThrough {
                            frames: prefix,
                            status,
                            code,
                        };
                    }
                    other => return other,
                }
            }
        }
        prefix.push(event.raw_bytes);
        PreflightDecision::CommitAndFlush { frames: prefix }
    }

    fn is_degenerate_commentary(&mut self, payload: &Value, ty: &str) -> bool {
        if !self.config.degenerate_prelude {
            return false;
        }
        if matches!(
            ty,
            "response.output_item.added" | "response.output_item.done"
        ) && let Some(item) = payload.get("item")
            && is_commentary_message_item(item)
        {
            if let Some(id) = item.get("id").and_then(Value::as_str) {
                self.commentary_item_ids.insert(id.to_owned());
            }
            return true;
        }
        MESSAGE_TEXT_EVENTS.contains(&ty)
            && payload
                .get("item_id")
                .and_then(Value::as_str)
                .is_some_and(|id| self.commentary_item_ids.contains(id))
    }

    fn handle_required_tool_event(
        &mut self,
        payload: &Value,
        ty: &str,
        raw: Bytes,
        contract: &RequiredToolContract,
        coord: &mut TurnCoordinatorState,
    ) -> PreflightDecision {
        if ty == "response.output_item.added"
            && let Some(item) = payload.get("item")
        {
            if item_is_hosted_call(item) {
                self.hosted_side_effect = true;
                self.buffered.push(raw);
                return PreflightDecision::CommitAndFlush {
                    frames: self.commit_and_drain(coord),
                };
            }
            if item_satisfies_contract(item, contract) {
                return self.hold_or_commit(raw, coord);
            }
        }
        if ty == "response.output_item.done"
            && let Some(item) = payload.get("item")
        {
            if item_is_hosted_call(item) {
                self.hosted_side_effect = true;
            }
            if item_done_satisfies_contract(item, contract) {
                self.required_tool_satisfied = true;
                self.buffered.push(raw);
                return PreflightDecision::CommitAndFlush {
                    frames: self.commit_and_drain(coord),
                };
            }
            if item_satisfies_contract(item, contract) {
                return self.hold_or_commit(raw, coord);
            }
        }
        if matches!(
            ty,
            "response.function_call_arguments.delta" | "response.function_call_arguments.done"
        ) || is_control_event(ty)
            || is_reasoning_event(payload, ty)
            || is_text_or_commentary_event(payload, ty)
        {
            return self.hold_or_commit(raw, coord);
        }
        self.buffered.push(raw);
        PreflightDecision::CommitAndFlush {
            frames: self.commit_and_drain(coord),
        }
    }

    fn handle_error_or_incomplete(
        &mut self,
        payload: &Value,
        ty: &str,
        raw: Bytes,
        coord: &mut TurnCoordinatorState,
    ) -> PreflightDecision {
        if ty == "response.incomplete" {
            let can_retry = coord.can_replay() && !self.committed && !self.hosted_side_effect;
            if can_retry && let Some(reason) = incomplete_is_retryable(payload) {
                let (classified_status, _) = classify_incomplete_terminal(payload);
                let status = if matches!(classified_status, 429 | 402) {
                    classified_status
                } else {
                    502
                };
                self.buffered.clear();
                self.buffered_bytes = 0;
                return PreflightDecision::FailOver {
                    status,
                    code: reason,
                    retry_after: payload
                        .get("retry_after")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    quota_exhausted: status == 429 || status == 402,
                };
            }
            let (status, code) = classify_incomplete_terminal(payload);
            self.buffered.push(raw);
            let frames = self.commit_and_drain(coord);
            return PreflightDecision::TerminalPassThrough {
                frames,
                status,
                code,
            };
        }
        let (status, code, retryable) = extract_error_fields(payload);
        let quota_exhausted = status == 429 || status == 402 || code == "insufficient_quota";
        let can_failover =
            coord.can_replay() && !self.committed && !self.hosted_side_effect && retryable;
        if can_failover {
            self.buffered.clear();
            self.buffered_bytes = 0;
            return PreflightDecision::FailOver {
                status,
                code,
                retry_after: payload
                    .get("retry_after")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned),
                quota_exhausted,
            };
        }
        self.buffered.push(raw);
        let frames = self.commit_and_drain(coord);
        PreflightDecision::TerminalPassThrough {
            frames,
            status,
            code: Some(code),
        }
    }

    fn handle_completed(
        &mut self,
        payload: &Value,
        raw: Bytes,
        coord: &mut TurnCoordinatorState,
    ) -> PreflightDecision {
        let output = payload
            .get("response")
            .and_then(|r| r.get("output"))
            .and_then(Value::as_array);
        if let Some(contract) = &self.config.required_tool {
            let output_satisfies = output.is_some_and(|items| {
                items
                    .iter()
                    .any(|item| item_done_satisfies_contract(item, contract))
            });
            let refused = output.is_some_and(|items| has_refusal_in_output(items));
            if !self.required_tool_satisfied && !output_satisfies && !refused {
                let hosted = self.hosted_side_effect
                    || output.is_some_and(|items| items.iter().any(item_is_hosted_call));
                if !hosted && !self.committed && coord.can_replay() {
                    self.buffered.clear();
                    self.buffered_bytes = 0;
                    return PreflightDecision::FailOver {
                        status: 502,
                        code: REQUIRED_TOOL_CONTRACT_CODE.to_owned(),
                        retry_after: None,
                        quota_exhausted: false,
                    };
                }
                coord.seal_non_replayable();
                self.committed = true;
                self.buffered.clear();
                let fail_frame = StreamEvent::from_json(json!({
                    "type": "response.failed",
                    "response": {
                        "status": "failed",
                        "error": {
                            "type": "upstream_error",
                            "code": REQUIRED_TOOL_CONTRACT_CODE,
                            "message": "Target completed the response without the tool call required by tool_choice",
                            "retryable": false,
                        }
                    }
                }))
                .raw_bytes;
                return PreflightDecision::TerminalPassThrough {
                    frames: vec![fail_frame],
                    status: 400,
                    code: Some(REQUIRED_TOOL_CONTRACT_CODE.to_owned()),
                };
            }
        }
        self.buffered.push(raw);
        let frames = self.commit_and_drain(coord);
        PreflightDecision::TerminalPassThrough {
            frames,
            status: 200,
            code: None,
        }
    }
}

pub fn seal_reason_prevents_failover(reason: Option<SealReason>) -> bool {
    reason.is_some()
}
