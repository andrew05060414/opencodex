//! Ollama-Cloud / `ollama-native` pure wire codec matching
//! `src/adapters/ollama-native.ts` and `src/adapters/ollama-native-url.ts` (P15-42).

use std::collections::BTreeSet;
use std::fmt;

use crate::json_doc::{JsonDoc, JsonObject, JsonValue};
use crate::vendor_streams::{BoundedLineSplitter, LineLimits, LineSplitError};

pub use crate::vendor_streams::ollama_policy::{
    OllamaEndpointKind, OllamaPolicyError, ollama_native_chat_url, ollama_native_endpoint_kind,
    validate_ollama_remote_request,
};
use crate::vendor_streams::ollama_policy::{
    allocate_tool_call_id, as_non_negative_u64, extract_error_detail, parse_stop_reason,
    parse_usage, valid_native_tool_call_id,
};

pub const OLLAMA_MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;
pub const OLLAMA_TOOL_ID_MAX_LEN: usize = 256;
pub const OLLAMA_TOOL_NAME_MAX_BYTES: usize = 1024;
pub const OLLAMA_MAX_PENDING_TOOL_CALLS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OllamaUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cached_input_tokens: Option<u64>,
}

/// Decoded Ollama native wire event.
/// `ToolCall` is emitted ONLY after a confirmed `done: true` record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OllamaStreamEvent {
    Heartbeat,
    ThinkingDelta(String),
    TextDelta(String),
    ToolCall {
        id: String,
        name: String,
        arguments_json: String,
    },
    Done {
        usage: Option<OllamaUsage>,
        stop_reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OllamaStreamError {
    LineLimitExceeded { actual: usize, limit: usize },
    BufferLimitExceeded { actual: usize, limit: usize },
    InvalidUtf8 { valid_up_to: usize },
    MalformedPayload(String),
    UpstreamError(String),
    ParallelToolCallsDisabled,
    PendingToolCallLimitExceeded { limit: usize },
    MissingTerminalDone { saw_partial: bool },
    DataAfterTerminal,
    StreamFailed,
}

impl fmt::Display for OllamaStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineLimitExceeded { actual, limit } => {
                write!(
                    f,
                    "Ollama native NDJSON record {actual} exceeded limit {limit}"
                )
            }
            Self::BufferLimitExceeded { actual, limit } => {
                write!(
                    f,
                    "Ollama native residual buffer {actual} exceeded limit {limit}"
                )
            }
            Self::InvalidUtf8 { valid_up_to } => {
                write!(
                    f,
                    "Ollama native stream contained invalid UTF-8 at byte {valid_up_to}"
                )
            }
            Self::MalformedPayload(msg) | Self::UpstreamError(msg) => f.write_str(msg),
            Self::ParallelToolCallsDisabled => write!(
                f,
                "ollama-native provider emitted parallel tool calls while parallelToolCalls:false was requested"
            ),
            Self::PendingToolCallLimitExceeded { limit } => {
                write!(
                    f,
                    "ollama-native response exceeded {limit} pending tool calls"
                )
            }
            Self::MissingTerminalDone { saw_partial } => {
                if *saw_partial {
                    write!(f, "Ollama native stream ended before done:true")
                } else {
                    write!(f, "Ollama native stream ended without a terminal record")
                }
            }
            Self::DataAfterTerminal => {
                write!(
                    f,
                    "Ollama native stream emitted data after its terminal record"
                )
            }
            Self::StreamFailed => write!(f, "Ollama native stream already failed closed"),
        }
    }
}

impl std::error::Error for OllamaStreamError {}

#[derive(Debug, Clone)]
struct PendingToolCall {
    fallback_key: String,
    order: usize,
    name: String,
    native_id: Option<String>,
    native_index: Option<u64>,
    arguments: JsonObject,
}

/// Bounded NDJSON stream decoder for Ollama-Cloud / `ollama-native`.
/// Buffers all tool calls until `done: true` is confirmed; premature EOF,
/// `done: false`, malformed frames, or upstream errors drop buffered calls so
/// zero unconfirmed tool calls are ever dispatched.
#[derive(Debug, Clone)]
pub struct OllamaNativeStreamDecoder {
    splitter: BoundedLineSplitter,
    allow_parallel_tool_calls: bool,
    pending_calls: Vec<PendingToolCall>,
    issued_ids: BTreeSet<String>,
    usage: Option<OllamaUsage>,
    stop_reason: Option<String>,
    saw_message: bool,
    terminal: bool,
    failed: bool,
}

impl Default for OllamaNativeStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl OllamaNativeStreamDecoder {
    pub fn new() -> Self {
        Self::with_limits(
            LineLimits::new(OLLAMA_MAX_RECORD_BYTES, OLLAMA_MAX_RECORD_BYTES),
            true,
        )
    }

    pub fn with_limits(limits: LineLimits, allow_parallel_tool_calls: bool) -> Self {
        Self {
            splitter: BoundedLineSplitter::new(limits),
            allow_parallel_tool_calls,
            pending_calls: Vec::new(),
            issued_ids: BTreeSet::new(),
            usage: None,
            stop_reason: None,
            saw_message: false,
            terminal: false,
            failed: false,
        }
    }

    pub fn pending_tool_call_count(&self) -> usize {
        self.pending_calls.len()
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub fn push_bytes(
        &mut self,
        chunk: &[u8],
    ) -> Result<Vec<OllamaStreamEvent>, OllamaStreamError> {
        if self.failed {
            return Err(OllamaStreamError::StreamFailed);
        }
        let lines = self
            .splitter
            .push_bytes(chunk)
            .map_err(|e| self.map_split_error(e))?;
        let mut events = Vec::new();
        for line in lines {
            events.extend(self.process_line(&line)?);
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<OllamaStreamEvent>, OllamaStreamError> {
        if self.failed {
            return Err(OllamaStreamError::StreamFailed);
        }
        let mut events = Vec::new();
        if let Some(line) = self
            .splitter
            .finish()
            .map_err(|e| self.map_split_error(e))?
        {
            events.extend(self.process_line(&line)?);
        }
        if !self.terminal {
            let saw_partial = self.saw_message || !self.pending_calls.is_empty();
            self.pending_calls.clear();
            self.failed = true;
            return Err(OllamaStreamError::MissingTerminalDone { saw_partial });
        }
        Ok(events)
    }

    fn process_line(&mut self, line: &str) -> Result<Vec<OllamaStreamEvent>, OllamaStreamError> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let doc = JsonDoc::parse_str(trimmed).map_err(|_| {
            self.fail(OllamaStreamError::MalformedPayload(
                "Ollama native stream contained malformed NDJSON".to_owned(),
            ))
        })?;
        let Some(obj) = doc.root().as_object() else {
            return Err(self.fail(OllamaStreamError::MalformedPayload(
                "Ollama native stream line was not a JSON object".to_owned(),
            )));
        };
        if self.terminal {
            return Err(self.fail(OllamaStreamError::DataAfterTerminal));
        }
        if let Some(err_val) = obj.get("error")
            && !err_val.is_null()
        {
            let detail = extract_error_detail(err_val)
                .unwrap_or_else(|| "Ollama native upstream error".to_owned());
            return Err(self.fail(OllamaStreamError::UpstreamError(detail)));
        }
        if let Some(u) = parse_usage(obj) {
            self.usage = Some(u);
        }
        if let Some(sr) = obj.get("done_reason").and_then(parse_stop_reason) {
            self.stop_reason = Some(sr);
        }

        let mut events = Vec::new();
        if let Some(msg_val) = obj.get("message") {
            let Some(msg) = msg_val.as_object() else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response message was missing or malformed".to_owned(),
                )));
            };
            events.extend(self.ingest_message(msg)?);
        }
        if let Some(done_val) = obj.get("done") {
            match done_val.as_bool() {
                Some(true) => {
                    self.terminal = true;
                    events.extend(self.flush_confirmed_tool_calls());
                    events.push(OllamaStreamEvent::Done {
                        usage: self.usage.clone(),
                        stop_reason: self.stop_reason.clone(),
                    });
                }
                Some(false) => {}
                None => {
                    return Err(self.fail(OllamaStreamError::MalformedPayload(
                        "Ollama native stream done flag was not boolean".to_owned(),
                    )));
                }
            }
        }
        Ok(events)
    }

    fn ingest_message(
        &mut self,
        msg: &JsonObject,
    ) -> Result<Vec<OllamaStreamEvent>, OllamaStreamError> {
        let mut events = Vec::new();
        if let Some(role) = msg.get("role")
            && role.as_str() != Some("assistant")
        {
            return Err(self.fail(OllamaStreamError::MalformedPayload(
                "ollama-native response message role was not assistant".to_owned(),
            )));
        }
        if let Some(val) = msg.get("thinking") {
            let Some(s) = val.as_str() else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response thinking was not text".to_owned(),
                )));
            };
            if !s.is_empty() {
                events.push(OllamaStreamEvent::ThinkingDelta(s.to_owned()));
            }
        }
        if let Some(val) = msg.get("content") {
            let Some(s) = val.as_str() else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response content was not text".to_owned(),
                )));
            };
            if !s.is_empty() {
                events.push(OllamaStreamEvent::TextDelta(s.to_owned()));
            }
        }
        if let Some(tc_val) = msg.get("tool_calls") {
            let Some(calls) = tc_val.as_array() else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response tool_calls was not an array".to_owned(),
                )));
            };
            self.ingest_tool_calls(calls, &mut events)?;
        }
        self.saw_message = true;
        Ok(events)
    }

    fn ingest_tool_calls(
        &mut self,
        calls: &[JsonValue],
        events: &mut Vec<OllamaStreamEvent>,
    ) -> Result<(), OllamaStreamError> {
        let mut frame_used: Vec<(usize, Option<String>)> = Vec::new();
        for (position, raw_call) in calls.iter().enumerate() {
            let Some(call_obj) = raw_call.as_object() else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response tool call was malformed".to_owned(),
                )));
            };
            let Some(fn_obj) = call_obj.get("function").and_then(JsonValue::as_object) else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response tool call was malformed".to_owned(),
                )));
            };
            let Some(name) = fn_obj
                .get("name")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.trim().is_empty())
            else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response tool call had no name".to_owned(),
                )));
            };
            if name.len() > OLLAMA_TOOL_NAME_MAX_BYTES {
                return Err(self.fail(OllamaStreamError::MalformedPayload(format!(
                    "ollama-native response tool call name exceeded {OLLAMA_TOOL_NAME_MAX_BYTES} bytes"
                ))));
            }
            let Some(args) = fn_obj.get("arguments").and_then(JsonValue::as_object) else {
                return Err(self.fail(OllamaStreamError::MalformedPayload(
                    "ollama-native response tool call arguments must be a JSON object".to_owned(),
                )));
            };
            let native_index = fn_obj.get("index").and_then(as_non_negative_u64);
            let native_id = call_obj.get("id").and_then(valid_native_tool_call_id);
            let fallback_key = match native_index {
                Some(idx) => format!("index:{idx}"),
                None => format!("position:{position}"),
            };

            let is_available = |idx: usize| -> bool {
                match frame_used.iter().find(|(used_idx, _)| *used_idx == idx) {
                    None => true,
                    Some((_, prev_id)) => native_id.is_some() && prev_id == &native_id,
                }
            };
            let existing_idx = native_id
                .as_deref()
                .and_then(|id| {
                    self.pending_calls
                        .iter()
                        .enumerate()
                        .position(|(i, c)| c.native_id.as_deref() == Some(id) && is_available(i))
                })
                .or_else(|| {
                    self.pending_calls.iter().enumerate().position(|(i, c)| {
                        c.fallback_key == fallback_key
                            && (native_id.is_none() || c.native_id.is_none())
                            && is_available(i)
                    })
                });

            if let Some(idx) = existing_idx {
                let call = &mut self.pending_calls[idx];
                if call.name != name {
                    return Err(self.fail(OllamaStreamError::MalformedPayload(
                        "ollama-native response reused a tool-call identity for another function"
                            .to_owned(),
                    )));
                }
                if call.native_id.is_none() && native_id.is_some() {
                    call.native_id = native_id.clone();
                }
                call.arguments = args.clone();
                frame_used.push((idx, native_id));
            } else {
                if !self.allow_parallel_tool_calls && !self.pending_calls.is_empty() {
                    return Err(self.fail(OllamaStreamError::ParallelToolCallsDisabled));
                }
                if self.pending_calls.len() >= OLLAMA_MAX_PENDING_TOOL_CALLS {
                    return Err(self.fail(OllamaStreamError::PendingToolCallLimitExceeded {
                        limit: OLLAMA_MAX_PENDING_TOOL_CALLS,
                    }));
                }
                let order = self.pending_calls.len();
                self.pending_calls.push(PendingToolCall {
                    fallback_key,
                    order,
                    name: name.to_owned(),
                    native_id: native_id.clone(),
                    native_index,
                    arguments: args.clone(),
                });
                frame_used.push((order, native_id));
            }
            events.push(OllamaStreamEvent::Heartbeat);
        }
        Ok(())
    }

    fn flush_confirmed_tool_calls(&mut self) -> Vec<OllamaStreamEvent> {
        let mut calls = std::mem::take(&mut self.pending_calls);
        calls.sort_by_key(|c| c.order);
        calls
            .into_iter()
            .map(|call| {
                let id = allocate_tool_call_id(
                    call.native_id.as_deref(),
                    call.native_index,
                    call.order,
                    &mut self.issued_ids,
                );
                OllamaStreamEvent::ToolCall {
                    id,
                    name: call.name,
                    arguments_json: JsonValue::Object(call.arguments).to_json_string(),
                }
            })
            .collect()
    }

    fn fail(&mut self, err: OllamaStreamError) -> OllamaStreamError {
        self.pending_calls.clear();
        self.failed = true;
        err
    }

    fn map_split_error(&mut self, err: LineSplitError) -> OllamaStreamError {
        self.pending_calls.clear();
        self.failed = true;
        match err {
            LineSplitError::LineLimitExceeded { actual, limit } => {
                OllamaStreamError::LineLimitExceeded { actual, limit }
            }
            LineSplitError::BufferLimitExceeded { actual, limit } => {
                OllamaStreamError::BufferLimitExceeded { actual, limit }
            }
            LineSplitError::InvalidUtf8 { valid_up_to } => {
                OllamaStreamError::InvalidUtf8 { valid_up_to }
            }
            LineSplitError::StreamFailed => OllamaStreamError::StreamFailed,
        }
    }
}

/// Decode a single buffered Ollama native JSON response enforcing `done: true`
/// BEFORE emitting any text or tool calls.
pub fn decode_ollama_native_response(
    body: &[u8],
    max_bytes: usize,
    allow_parallel_tool_calls: bool,
) -> Result<Vec<OllamaStreamEvent>, OllamaStreamError> {
    if body.len() > max_bytes {
        return Err(OllamaStreamError::LineLimitExceeded {
            actual: body.len(),
            limit: max_bytes,
        });
    }
    let text = std::str::from_utf8(body).map_err(|err| OllamaStreamError::InvalidUtf8 {
        valid_up_to: err.valid_up_to(),
    })?;
    let doc = JsonDoc::parse_str(text).map_err(|_| {
        OllamaStreamError::MalformedPayload("Ollama native response was not valid JSON".to_owned())
    })?;
    let Some(obj) = doc.root().as_object() else {
        return Err(OllamaStreamError::MalformedPayload(
            "Ollama native response was not a JSON object".to_owned(),
        ));
    };
    if let Some(err_val) = obj.get("error")
        && !err_val.is_null()
    {
        return Err(OllamaStreamError::UpstreamError(
            extract_error_detail(err_val)
                .unwrap_or_else(|| "Ollama native upstream error".to_owned()),
        ));
    }
    match obj.get("done").and_then(JsonValue::as_bool) {
        Some(true) => {}
        Some(false) => {
            return Err(OllamaStreamError::MalformedPayload(
                "Ollama native response reported done:false".to_owned(),
            ));
        }
        None if obj.contains_key("done") => {
            return Err(OllamaStreamError::MalformedPayload(
                "Ollama native response done flag was not boolean".to_owned(),
            ));
        }
        None => {
            return Err(OllamaStreamError::MalformedPayload(
                "Ollama native response did not include done:true".to_owned(),
            ));
        }
    }
    if obj.get("message").and_then(JsonValue::as_object).is_none() {
        return Err(OllamaStreamError::MalformedPayload(
            "ollama-native response message was missing or malformed".to_owned(),
        ));
    }
    let mut decoder = OllamaNativeStreamDecoder::with_limits(
        LineLimits::new(max_bytes, max_bytes),
        allow_parallel_tool_calls,
    );
    let mut events = decoder.process_line(text)?;
    events.extend(decoder.finish()?);
    Ok(events)
}
