//! Command-Code bounded NDJSON stream decoder matching `src/adapters/command-code.ts`.

use std::fmt;

use crate::json_doc::{JsonDoc, JsonValue};
use crate::vendor_streams::{BoundedLineSplitter, LineLimits, LineSplitError};

pub const COMMAND_CODE_MAX_LINE_BYTES: usize = 32 * 1024 * 1024;
pub const COMMAND_CODE_MAX_PENDING_TOOL_CALLS: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandCodeUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub cached_input_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
}

/// Decoded Command-Code stream event.
/// `ToolCall` events are buffered and emitted ONLY after clean terminal confirmation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandCodeStreamEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolCall {
        id: String,
        name: String,
        arguments_json: String,
    },
    Done {
        usage: Option<CommandCodeUsage>,
        stop_reason: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandCodeStreamError {
    LineLimitExceeded {
        actual: usize,
        limit: usize,
    },
    BufferLimitExceeded {
        actual: usize,
        limit: usize,
    },
    InvalidUtf8 {
        valid_up_to: usize,
    },
    PendingToolCallLimitExceeded {
        limit: usize,
    },
    UpstreamError {
        message: String,
        retryable: Option<bool>,
    },
    TruncatedStream,
    StreamFailed,
}

impl fmt::Display for CommandCodeStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineLimitExceeded { actual, limit } => {
                write!(
                    f,
                    "Command Code NDJSON line {actual} exceeded limit {limit}"
                )
            }
            Self::BufferLimitExceeded { actual, limit } => {
                write!(
                    f,
                    "Command Code residual buffer {actual} exceeded limit {limit}"
                )
            }
            Self::InvalidUtf8 { valid_up_to } => {
                write!(
                    f,
                    "Command Code stream contained invalid UTF-8 at byte {valid_up_to}"
                )
            }
            Self::PendingToolCallLimitExceeded { limit } => {
                write!(f, "Command Code stream exceeded {limit} pending tool calls")
            }
            Self::UpstreamError { message, .. } => f.write_str(message),
            Self::TruncatedStream => {
                write!(
                    f,
                    "upstream stream ended without a terminal signal — possible truncation"
                )
            }
            Self::StreamFailed => write!(f, "Command Code stream already failed closed"),
        }
    }
}

impl std::error::Error for CommandCodeStreamError {}

#[derive(Debug, Clone)]
struct BufferedCommandCodeToolCall {
    id: String,
    name: String,
    arguments_json: String,
}

/// Bounded NDJSON stream decoder for Command-Code `/v1/generate`.
/// Guarantees zero tool-call execution dispatch prior to clean terminal confirmation
/// (`finish` / `finish-step`) and stops at the first terminal event.
#[derive(Debug, Clone)]
pub struct CommandCodeStreamDecoder {
    splitter: BoundedLineSplitter,
    pending_tool_calls: Vec<BufferedCommandCodeToolCall>,
    synthetic_call_seq: usize,
    terminal: bool,
    failed: bool,
}

impl Default for CommandCodeStreamDecoder {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandCodeStreamDecoder {
    pub fn new() -> Self {
        Self::with_limits(LineLimits::new(
            COMMAND_CODE_MAX_LINE_BYTES,
            COMMAND_CODE_MAX_LINE_BYTES,
        ))
    }

    pub fn with_limits(limits: LineLimits) -> Self {
        Self {
            splitter: BoundedLineSplitter::new(limits),
            pending_tool_calls: Vec::new(),
            synthetic_call_seq: 0,
            terminal: false,
            failed: false,
        }
    }

    pub fn pending_tool_call_count(&self) -> usize {
        self.pending_tool_calls.len()
    }

    pub fn is_terminal(&self) -> bool {
        self.terminal
    }

    pub fn push_bytes(
        &mut self,
        chunk: &[u8],
    ) -> Result<Vec<CommandCodeStreamEvent>, CommandCodeStreamError> {
        if self.failed {
            return Err(CommandCodeStreamError::StreamFailed);
        }
        if self.terminal {
            return Ok(Vec::new());
        }
        let mut events = Vec::new();
        let mut pos = 0usize;
        while pos < chunk.len() && !self.terminal {
            let tail = &chunk[pos..];
            let step_end = match tail.iter().position(|&b| b == b'\n') {
                Some(rel_nl) => pos + rel_nl + 1,
                None => chunk.len(),
            };
            let lines = self
                .splitter
                .push_bytes(&chunk[pos..step_end])
                .map_err(|err| self.map_split_error(err))?;
            pos = step_end;
            for line in lines {
                if self.terminal {
                    break;
                }
                events.extend(self.process_line(&line)?);
            }
        }
        Ok(events)
    }

    pub fn finish(&mut self) -> Result<Vec<CommandCodeStreamEvent>, CommandCodeStreamError> {
        if self.failed {
            return Err(CommandCodeStreamError::StreamFailed);
        }
        if self.terminal {
            return Ok(Vec::new());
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
            self.pending_tool_calls.clear();
            self.failed = true;
            return Err(CommandCodeStreamError::TruncatedStream);
        }
        Ok(events)
    }

    fn process_line(
        &mut self,
        line: &str,
    ) -> Result<Vec<CommandCodeStreamEvent>, CommandCodeStreamError> {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let stripped = trimmed
            .strip_prefix("data:")
            .map(str::trim)
            .unwrap_or(trimmed);
        let Ok(doc) = JsonDoc::parse_str(stripped) else {
            return Ok(Vec::new());
        };
        let Some(obj) = doc.root().as_object() else {
            return Ok(Vec::new());
        };
        let Some(kind) = obj.get("type").and_then(JsonValue::as_str) else {
            return Ok(Vec::new());
        };
        match kind {
            "text-delta" => {
                if let Some(text) = obj.get("text").and_then(JsonValue::as_str) {
                    return Ok(vec![CommandCodeStreamEvent::TextDelta(text.to_owned())]);
                }
            }
            "reasoning-delta" => {
                if let Some(text) = obj.get("text").and_then(JsonValue::as_str) {
                    return Ok(vec![CommandCodeStreamEvent::ThinkingDelta(text.to_owned())]);
                }
            }
            "tool-call" => {
                if self.pending_tool_calls.len() >= COMMAND_CODE_MAX_PENDING_TOOL_CALLS {
                    self.pending_tool_calls.clear();
                    self.failed = true;
                    return Err(CommandCodeStreamError::PendingToolCallLimitExceeded {
                        limit: COMMAND_CODE_MAX_PENDING_TOOL_CALLS,
                    });
                }
                let id = obj
                    .get("toolCallId")
                    .and_then(JsonValue::as_str)
                    .map(str::to_owned)
                    .unwrap_or_else(|| {
                        self.synthetic_call_seq += 1;
                        format!("cc_call_{}", self.synthetic_call_seq)
                    });
                let name = obj
                    .get("toolName")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("tool")
                    .to_owned();
                let arguments_json = match obj
                    .get("input")
                    .filter(|v| !v.is_null())
                    .or_else(|| obj.get("args").filter(|v| !v.is_null()))
                {
                    Some(JsonValue::String(s)) => s.as_str().unwrap_or("{}").to_owned(),
                    Some(other) => other.to_json_string(),
                    None => "{}".to_owned(),
                };
                self.pending_tool_calls.push(BufferedCommandCodeToolCall {
                    id,
                    name,
                    arguments_json,
                });
            }
            "finish-step" | "finish" => {
                let raw = clean_reason(obj.get("rawFinishReason"));
                let reason = clean_reason(obj.get("finishReason"));
                let failure = [raw.as_deref(), reason.as_deref()]
                    .into_iter()
                    .flatten()
                    .find(|v| is_failure_finish_reason(v));
                if let Some(fail_reason) = failure {
                    self.pending_tool_calls.clear();
                    self.failed = true;
                    return Err(CommandCodeStreamError::UpstreamError {
                        message: format!(
                            "Command Code upstream ended the turn with finishReason \"{fail_reason}\""
                        ),
                        retryable: None,
                    });
                }
                if raw.is_none() && reason.as_deref() == Some("other") {
                    self.pending_tool_calls.clear();
                    self.failed = true;
                    return Err(CommandCodeStreamError::TruncatedStream);
                }
                self.terminal = true;
                let mut out = Vec::with_capacity(self.pending_tool_calls.len() + 1);
                for call in std::mem::take(&mut self.pending_tool_calls) {
                    out.push(CommandCodeStreamEvent::ToolCall {
                        id: call.id,
                        name: call.name,
                        arguments_json: call.arguments_json,
                    });
                }
                let usage = obj
                    .get("totalUsage")
                    .filter(|v| !v.is_null())
                    .or_else(|| obj.get("usage").filter(|v| !v.is_null()))
                    .and_then(parse_command_code_usage);
                out.push(CommandCodeStreamEvent::Done {
                    usage,
                    stop_reason: raw.or(reason),
                });
                return Ok(out);
            }
            "error" => {
                self.pending_tool_calls.clear();
                self.failed = true;
                let err_val = obj.get("error");
                let message = err_val
                    .and_then(JsonValue::as_str)
                    .or_else(|| {
                        err_val
                            .and_then(JsonValue::as_object)
                            .and_then(|o| o.get("message"))
                            .and_then(JsonValue::as_str)
                    })
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Command Code stream error")
                    .to_owned();
                let retryable = err_val
                    .and_then(JsonValue::as_object)
                    .and_then(|o| o.get("retryable"))
                    .and_then(JsonValue::as_bool);
                return Err(CommandCodeStreamError::UpstreamError { message, retryable });
            }
            _ => {}
        }
        Ok(Vec::new())
    }

    fn map_split_error(&mut self, err: LineSplitError) -> CommandCodeStreamError {
        self.pending_tool_calls.clear();
        self.failed = true;
        match err {
            LineSplitError::LineLimitExceeded { actual, limit } => {
                CommandCodeStreamError::LineLimitExceeded { actual, limit }
            }
            LineSplitError::BufferLimitExceeded { actual, limit } => {
                CommandCodeStreamError::BufferLimitExceeded { actual, limit }
            }
            LineSplitError::InvalidUtf8 { valid_up_to } => {
                CommandCodeStreamError::InvalidUtf8 { valid_up_to }
            }
            LineSplitError::StreamFailed => CommandCodeStreamError::StreamFailed,
        }
    }
}

fn clean_reason(value: Option<&JsonValue>) -> Option<String> {
    let s = value?.as_str()?.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

fn is_failure_finish_reason(reason: &str) -> bool {
    matches!(
        reason.to_ascii_lowercase().as_str(),
        "error"
            | "networkerror"
            | "network_error"
            | "network-error"
            | "network error"
            | "connectionerror"
            | "connection_error"
            | "connection-error"
            | "connection error"
            | "upstreamerror"
            | "upstream_error"
            | "upstream-error"
            | "upstream error"
    )
}

fn parse_command_code_usage(value: &JsonValue) -> Option<CommandCodeUsage> {
    let row = value.as_object()?;
    let read_u64 = |obj: &crate::json_doc::JsonObject, key: &str| {
        obj.get(key)
            .and_then(JsonValue::as_f64)
            .filter(|n| n.is_finite() && *n >= 0.0)
            .map(|n| n as u64)
    };
    let input_tokens = read_u64(row, "inputTokens").unwrap_or(0);
    let output_tokens = read_u64(row, "outputTokens").unwrap_or(0);
    let details = row.get("inputTokenDetails").and_then(JsonValue::as_object);
    Some(CommandCodeUsage {
        input_tokens,
        output_tokens,
        total_tokens: input_tokens.saturating_add(output_tokens),
        cached_input_tokens: details.and_then(|d| read_u64(d, "cacheReadTokens")),
        cache_creation_input_tokens: details.and_then(|d| read_u64(d, "cacheWriteTokens")),
    })
}
