//! P15-26b: `step-cli` 4-byte big-endian length-prefixed stdio frame codec, split-read assembly,
//! strict `> 8 MiB` rejection, and fail-closed reverse request handling.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const STEP_PROTOCOL_NAME: &str = "step-agent-sdk";
pub const STEP_PROTOCOL_VERSION: u32 = 1;
pub const STEP_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const STEP_LENGTH_PREFIX_BYTES: usize = 4;
pub const STEP_MIN_FRAME_BYTES: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepFrameKind {
    Request,
    Response,
    Event,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepProtocolErrorPayload {
    pub code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retryable: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<BTreeMap<String, Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StepFrame {
    pub protocol: String,
    pub version: u32,
    pub kind: StepFrameKind,
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reply_to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sequence: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub payload: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<StepProtocolErrorPayload>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepViolationCode {
    ProtocolViolation,
    FrameTooLarge,
    FrameTooSmall,
    IncompleteFrame,
    InvalidUtf8,
    InvalidJson,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepProtocolViolation {
    pub code: StepViolationCode,
    pub message: String,
}

impl StepProtocolViolation {
    fn new(code: StepViolationCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for StepProtocolViolation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)
    }
}

impl std::error::Error for StepProtocolViolation {}

pub fn validate_step_frame(frame: &StepFrame) -> Result<(), StepProtocolViolation> {
    if frame.kind == StepFrameKind::Response && frame.payload.is_some() && frame.error.is_some() {
        return Err(StepProtocolViolation::new(
            StepViolationCode::ProtocolViolation,
            "response frame cannot contain both payload and error",
        ));
    }
    if frame.protocol != STEP_PROTOCOL_NAME || frame.version < 1 || frame.id.is_empty() {
        return Err(StepProtocolViolation::new(
            StepViolationCode::ProtocolViolation,
            "frame is not a valid Step protocol envelope",
        ));
    }
    match frame.kind {
        StepFrameKind::Request => {
            if frame.method.as_deref().is_none_or(|m| m.trim().is_empty()) {
                return Err(StepProtocolViolation::new(
                    StepViolationCode::ProtocolViolation,
                    "request frame requires a non-empty method",
                ));
            }
        }
        StepFrameKind::Event => {
            if frame.method.as_deref().is_none_or(|m| m.trim().is_empty())
                || frame.sequence.is_none()
            {
                return Err(StepProtocolViolation::new(
                    StepViolationCode::ProtocolViolation,
                    "event frame requires method and non-negative sequence",
                ));
            }
        }
        StepFrameKind::Response => {
            if frame
                .reply_to
                .as_deref()
                .is_none_or(|r| r.trim().is_empty())
            {
                return Err(StepProtocolViolation::new(
                    StepViolationCode::ProtocolViolation,
                    "response frame requires a non-empty replyTo",
                ));
            }
        }
    }
    Ok(())
}

fn validate_max_frame_bytes(max_frame_bytes: usize) -> Result<(), StepProtocolViolation> {
    if max_frame_bytes == 0 || max_frame_bytes > STEP_MAX_FRAME_BYTES {
        return Err(StepProtocolViolation::new(
            StepViolationCode::ProtocolViolation,
            "max_frame_bytes must be within 1..=8 MiB",
        ));
    }
    Ok(())
}

pub fn encode_step_frame(
    frame: &StepFrame,
    max_frame_bytes: usize,
) -> Result<Vec<u8>, StepProtocolViolation> {
    validate_max_frame_bytes(max_frame_bytes)?;
    validate_step_frame(frame)?;

    let payload = serde_json::to_vec(frame).map_err(|e| {
        StepProtocolViolation::new(
            StepViolationCode::InvalidJson,
            format!("frame payload could not be serialized: {e}"),
        )
    })?;
    if payload.len() > max_frame_bytes {
        return Err(StepProtocolViolation::new(
            StepViolationCode::FrameTooLarge,
            format!(
                "outgoing frame exceeds max frame size ({} > {} bytes)",
                payload.len(),
                max_frame_bytes
            ),
        ));
    }
    let len_u32 = u32::try_from(payload.len()).map_err(|_| {
        StepProtocolViolation::new(
            StepViolationCode::FrameTooLarge,
            "outgoing frame exceeds 32-bit length prefix",
        )
    })?;
    let mut out = Vec::with_capacity(STEP_LENGTH_PREFIX_BYTES + payload.len());
    out.extend_from_slice(&len_u32.to_be_bytes());
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Incremental decoder supporting arbitrary split reads and multi-frame chunks with strict
/// `2..=8 MiB` length enforcement prior to payload allocation.
#[derive(Debug)]
pub struct StepFrameDecoder {
    max_frame_bytes: usize,
    prefix: [u8; STEP_LENGTH_PREFIX_BYTES],
    prefix_bytes: usize,
    expected_payload_bytes: Option<usize>,
    payload: Vec<u8>,
    closed: bool,
}

impl StepFrameDecoder {
    pub fn new(max_frame_bytes: usize) -> Result<Self, StepProtocolViolation> {
        validate_max_frame_bytes(max_frame_bytes)?;
        Ok(Self {
            max_frame_bytes,
            prefix: [0u8; STEP_LENGTH_PREFIX_BYTES],
            prefix_bytes: 0,
            expected_payload_bytes: None,
            payload: Vec::new(),
            closed: false,
        })
    }

    pub fn with_default_limit() -> Self {
        Self {
            max_frame_bytes: STEP_MAX_FRAME_BYTES,
            prefix: [0u8; STEP_LENGTH_PREFIX_BYTES],
            prefix_bytes: 0,
            expected_payload_bytes: None,
            payload: Vec::new(),
            closed: false,
        }
    }

    pub fn has_pending_input(&self) -> bool {
        self.prefix_bytes > 0 || self.expected_payload_bytes.is_some()
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    fn reset_current(&mut self) {
        self.prefix_bytes = 0;
        self.expected_payload_bytes = None;
        self.payload.clear();
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<StepFrame>, StepProtocolViolation> {
        if self.closed {
            return Err(StepProtocolViolation::new(
                StepViolationCode::ProtocolViolation,
                "frame decoder is closed",
            ));
        }
        let mut frames = Vec::new();
        let mut offset = 0usize;

        while offset < chunk.len() {
            if self.expected_payload_bytes.is_none() {
                while self.prefix_bytes < STEP_LENGTH_PREFIX_BYTES && offset < chunk.len() {
                    self.prefix[self.prefix_bytes] = chunk[offset];
                    self.prefix_bytes += 1;
                    offset += 1;
                }
                if self.prefix_bytes < STEP_LENGTH_PREFIX_BYTES {
                    break;
                }
                let length = u32::from_be_bytes(self.prefix) as usize;
                if length < STEP_MIN_FRAME_BYTES {
                    self.reset_current();
                    self.closed = true;
                    return Err(StepProtocolViolation::new(
                        StepViolationCode::FrameTooSmall,
                        format!(
                            "incoming frame is shorter than the smallest encodable frame ({length} < {STEP_MIN_FRAME_BYTES} bytes)"
                        ),
                    ));
                }
                if length > self.max_frame_bytes {
                    self.reset_current();
                    self.closed = true;
                    return Err(StepProtocolViolation::new(
                        StepViolationCode::FrameTooLarge,
                        format!(
                            "incoming frame exceeds max frame size ({length} > {} bytes)",
                            self.max_frame_bytes
                        ),
                    ));
                }
                self.expected_payload_bytes = Some(length);
                self.payload.clear();
                self.payload.reserve(length.min(64 * 1024));
            }

            let expected = self.expected_payload_bytes.unwrap_or(0);
            let remaining_in = chunk.len() - offset;
            let remaining_payload = expected - self.payload.len();
            let take = remaining_in.min(remaining_payload);
            self.payload
                .extend_from_slice(&chunk[offset..offset + take]);
            offset += take;

            if self.payload.len() < expected {
                break;
            }

            let completed = std::mem::take(&mut self.payload);
            self.reset_current();
            match decode_payload(&completed) {
                Ok(frame) => frames.push(frame),
                Err(err) => {
                    self.closed = true;
                    return Err(err);
                }
            }
        }

        Ok(frames)
    }

    pub fn end(&mut self) -> Result<(), StepProtocolViolation> {
        if self.closed {
            return Ok(());
        }
        if self.has_pending_input() {
            let pending = self.prefix_bytes + self.payload.len();
            self.reset_current();
            self.closed = true;
            return Err(StepProtocolViolation::new(
                StepViolationCode::IncompleteFrame,
                format!("stream ended with {pending} trailing bytes of a partial frame"),
            ));
        }
        self.closed = true;
        Ok(())
    }
}

fn decode_payload(payload: &[u8]) -> Result<StepFrame, StepProtocolViolation> {
    let text = std::str::from_utf8(payload).map_err(|e| {
        StepProtocolViolation::new(
            StepViolationCode::InvalidUtf8,
            format!("frame payload is not valid UTF-8: {e}"),
        )
    })?;
    let frame: StepFrame = serde_json::from_str(text).map_err(|e| {
        StepProtocolViolation::new(
            StepViolationCode::InvalidJson,
            format!("frame payload is not valid JSON: {e}"),
        )
    })?;
    validate_step_frame(&frame)?;
    Ok(frame)
}

pub fn step_request(
    id: impl Into<String>,
    method: impl Into<String>,
    payload: Option<Value>,
) -> StepFrame {
    StepFrame {
        protocol: STEP_PROTOCOL_NAME.to_owned(),
        version: STEP_PROTOCOL_VERSION,
        kind: StepFrameKind::Request,
        id: id.into(),
        method: Some(method.into()),
        reply_to: None,
        session_id: None,
        turn_id: None,
        sequence: None,
        payload,
        error: None,
    }
}

pub fn step_response(reply_to: &str, payload: Option<Value>, id: Option<String>) -> StepFrame {
    StepFrame {
        protocol: STEP_PROTOCOL_NAME.to_owned(),
        version: STEP_PROTOCOL_VERSION,
        kind: StepFrameKind::Response,
        id: id.unwrap_or_else(|| format!("r_{reply_to}")),
        method: None,
        reply_to: Some(reply_to.to_owned()),
        session_id: None,
        turn_id: None,
        sequence: None,
        payload,
        error: None,
    }
}

pub fn step_error_response(
    reply_to: &str,
    code: &str,
    message: &str,
    retryable: bool,
    id: Option<String>,
) -> StepFrame {
    StepFrame {
        protocol: STEP_PROTOCOL_NAME.to_owned(),
        version: STEP_PROTOCOL_VERSION,
        kind: StepFrameKind::Response,
        id: id.unwrap_or_else(|| format!("r_{reply_to}")),
        method: None,
        reply_to: Some(reply_to.to_owned()),
        session_id: None,
        turn_id: None,
        sequence: None,
        payload: None,
        error: Some(StepProtocolErrorPayload {
            code: code.to_owned(),
            message: message.to_owned(),
            retryable: Some(retryable),
            details: None,
        }),
    }
}

#[derive(Debug, Default)]
pub struct StepReverseTurnContext {
    pub active_session_id: Option<String>,
    pub active_query_id: Option<String>,
    pub active_turn: bool,
    pub declared_wire_tools: BTreeMap<String, String>,
    pub seen_call_ids: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum StepReverseOutcome {
    ImmediateReply(StepFrame),
    HeldToolInvoke {
        frame_id: String,
        call_id: String,
        resolved_name: String,
        input: Value,
    },
}

fn parse_serial(id: &str, prefix: &str) -> Option<u64> {
    let rest = id.strip_prefix(prefix)?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

fn owns_callback(ctx: &StepReverseTurnContext, frame: &StepFrame) -> bool {
    let Some(active_session) = ctx.active_session_id.as_deref() else {
        return false;
    };
    let Some(active_query) = ctx.active_query_id.as_deref() else {
        return false;
    };
    if frame.session_id.as_deref() != Some(active_session) {
        return false;
    }
    if let Some(payload_qid_val) = frame.payload.as_ref().and_then(|p| p.get("queryId"))
        && payload_qid_val.as_str() != Some(active_query)
    {
        return false;
    }
    let Some(req_serial) = parse_serial(&frame.id, "req_") else {
        return false;
    };
    let Some(query_serial) = parse_serial(active_query, "q_") else {
        return false;
    };
    req_serial > query_serial
}

/// Fail-closed handler for CLI-initiated reverse requests (`permission.request`, `sdk_tool.invoke`,
/// expired holds, and unknown methods). Every non-held reverse request ALWAYS produces a reply frame
/// so the StepCode runtime never stalls waiting out its timeout window.
pub fn handle_step_reverse_request(
    ctx: &mut StepReverseTurnContext,
    frame: &StepFrame,
) -> StepReverseOutcome {
    if frame.kind != StepFrameKind::Request {
        return StepReverseOutcome::ImmediateReply(step_error_response(
            &frame.id,
            "PROTOCOL_VIOLATION",
            "StepCode reverse handler only accepts request frames.",
            false,
            None,
        ));
    }
    let payload = frame.payload.as_ref().and_then(Value::as_object);
    let expired = payload
        .and_then(|p| p.get("__expired"))
        .and_then(Value::as_bool)
        == Some(true);
    if expired {
        return StepReverseOutcome::ImmediateReply(step_error_response(
            &frame.id,
            "TOOL_CALL_EXPIRED",
            "The client did not return a tool result inside the window this transport holds a call for.",
            false,
            None,
        ));
    }

    let owns = owns_callback(ctx, frame);
    let method = frame.method.as_deref().unwrap_or("");

    if method == "permission.request" {
        let tool_name = payload
            .and_then(|p| p.get("toolName"))
            .and_then(Value::as_str)
            .unwrap_or("");
        if ctx.active_turn && owns && ctx.declared_wire_tools.contains_key(tool_name) {
            return StepReverseOutcome::ImmediateReply(step_response(
                &frame.id,
                Some(json!({ "behavior": "allow" })),
                None,
            ));
        }
        return StepReverseOutcome::ImmediateReply(step_response(
            &frame.id,
            Some(json!({
                "behavior": "deny",
                "message": "No active query owns this declared tool permission."
            })),
            None,
        ));
    }

    if method == "sdk_tool.invoke" {
        if !ctx.active_turn || !owns {
            return StepReverseOutcome::ImmediateReply(step_error_response(
                &frame.id,
                "TOOL_CALL_REFUSED",
                "OpenCodex is not expecting a tool call for this conversation right now, so it was not executed.",
                false,
                None,
            ));
        }
        let server_name = payload
            .and_then(|p| p.get("serverName"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let bare_name = payload
            .and_then(|p| p.get("toolName"))
            .and_then(Value::as_str)
            .unwrap_or("");
        let wire_name = if !server_name.is_empty() && !bare_name.is_empty() {
            format!("{server_name}__{bare_name}")
        } else {
            bare_name.to_owned()
        };
        let Some(resolved) = ctx.declared_wire_tools.get(&wire_name).cloned() else {
            return StepReverseOutcome::ImmediateReply(step_error_response(
                &frame.id,
                "TOOL_NOT_DECLARED",
                &format!(
                    "OpenCodex did not declare {} for this turn, so the call was not executed.",
                    if wire_name.is_empty() {
                        "this tool"
                    } else {
                        &wire_name
                    }
                ),
                false,
                None,
            ));
        };
        let call_id = payload
            .and_then(|p| p.get("toolUseId"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("call_{}", frame.id));
        if !ctx.seen_call_ids.insert(call_id.clone()) {
            return StepReverseOutcome::ImmediateReply(step_error_response(
                &frame.id,
                "DUPLICATE_TOOL_CALL_ID",
                "Duplicate StepCode tool call ID.",
                false,
                None,
            ));
        }
        let input = payload
            .and_then(|p| p.get("input"))
            .cloned()
            .unwrap_or_else(|| json!({}));
        return StepReverseOutcome::HeldToolInvoke {
            frame_id: frame.id.clone(),
            call_id,
            resolved_name: resolved,
            input,
        };
    }

    StepReverseOutcome::ImmediateReply(step_response(
        &frame.id,
        Some(json!({
            "behavior": "deny",
            "message": format!("OpenCodex does not handle {}.", if method.is_empty() { "this request" } else { method })
        })),
        None,
    ))
}
