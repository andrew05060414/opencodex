//! Pure Layer-2 wire adapters (`P15-29` OpenAI-Chat, `P15-33` OpenAI-Responses & Azure,
//! `P15-34` Anthropic Messages).
//!
//! Zero network I/O, zero filesystem I/O, zero `serde_json`, zero `unsafe` code.

pub mod anthropic;
pub mod identity;
pub mod nudge;
pub mod openai_chat;
pub mod openai_responses;

use std::fmt;

use ocx_wire::JsonDoc;

use crate::ordered_map::OrderedMap;
use crate::quirks::destination::StreamTerminationPolicy;
use crate::transport::compression::CompressionDecision;

/// Maximum buffered bytes allowed in a single SSE stream decoder before failing closed.
pub const MAX_SSE_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Maximum accumulated JSON argument bytes for a single streamed tool call.
pub const MAX_TOOL_ARGS_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireErrorKind {
    MissingCredential,
    UnresolvedUrlPlaceholder,
    UnsupportedAuthMode,
    InvalidBaseUrl,
    InvalidConfiguration,
    BudgetExceeded,
    MalformedPayload,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WireError {
    pub kind: WireErrorKind,
    pub message: String,
}

impl WireError {
    pub fn new(kind: WireErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn missing_credential(message: impl Into<String>) -> Self {
        Self::new(WireErrorKind::MissingCredential, message)
    }

    pub fn unresolved_placeholder(message: impl Into<String>) -> Self {
        Self::new(WireErrorKind::UnresolvedUrlPlaceholder, message)
    }

    pub fn unsupported_auth_mode(message: impl Into<String>) -> Self {
        Self::new(WireErrorKind::UnsupportedAuthMode, message)
    }

    pub fn invalid_base_url(message: impl Into<String>) -> Self {
        Self::new(WireErrorKind::InvalidBaseUrl, message)
    }

    pub fn invalid_configuration(message: impl Into<String>) -> Self {
        Self::new(WireErrorKind::InvalidConfiguration, message)
    }

    pub fn budget_exceeded(message: impl Into<String>) -> Self {
        Self::new(WireErrorKind::BudgetExceeded, message)
    }
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for WireError {}

/// Pure HTTP 401 retry/refresh policy metadata attached to a wire request plan.
/// Never performs HTTP or OAuth I/O in Layer 2.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Auth401RetryPolicy {
    #[default]
    None,
    /// Single retry after credential refresh / re-validation (e.g., `orcarouter-oauth`).
    /// When `durable_key_terminal` is true, an upstream 401 cannot be refreshed via refresh
    /// token and marks the account as needing interactive reconnect (`reconnect_command`).
    SingleRetry {
        provider_id: String,
        max_retries: u8,
        durable_key_terminal: bool,
        reconnect_command: Option<String>,
    },
}

/// Optional adapter-specific pure metadata returned alongside a built wire request.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WireRequestMetadata {
    pub outbound_model_id: Option<String>,
    pub outbound_service_tier: Option<String>,
    pub outbound_previous_response_id: Option<String>,
    pub message_phase_inference: bool,
    pub progress_updates: bool,
    pub anthropic_cache_breakpoints: usize,
    pub vercel_gateway_routing_applied: bool,
    pub openrouter_routing_applied: bool,
    pub glm_summary_budget_protected: bool,
}

/// Complete, pure, transport-agnostic outbound request plan ready for Layer-3/host dispatch.
#[derive(Debug, Clone)]
pub struct WireRequestPlan {
    pub url: String,
    pub method: &'static str,
    pub headers: OrderedMap<String>,
    pub body: JsonDoc,
    pub body_json: String,
    pub compression: CompressionDecision,
    pub auth_retry_401: Auth401RetryPolicy,
    pub termination: StreamTerminationPolicy,
    pub metadata: WireRequestMetadata,
}

/// One decoded Server-Sent Events frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

/// Incremental, bounded-memory SSE parser (`\n` and `\r\n`, multi-line `data:`).
#[derive(Debug, Default)]
pub struct SseLineParser {
    line_buf: String,
    current_event: Option<String>,
    data_lines: Vec<String>,
    retained_bytes: usize,
}

impl SseLineParser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &str) -> Result<Vec<SseFrame>, WireError> {
        let next_bytes = self.retained_bytes.saturating_add(chunk.len());
        if next_bytes > MAX_SSE_BUFFER_BYTES {
            return Err(WireError::budget_exceeded(
                "upstream SSE buffer exceeded the safe limit",
            ));
        }
        self.line_buf.push_str(chunk);
        self.retained_bytes = next_bytes;

        let mut frames = Vec::new();
        while let Some(pos) = self.line_buf.find('\n') {
            let raw_line = self.line_buf[..pos].trim_end_matches('\r').to_owned();
            let drained = pos + 1;
            self.line_buf.drain(..drained);
            self.retained_bytes = self.retained_bytes.saturating_sub(drained);
            if let Some(frame) = self.process_line(&raw_line)? {
                frames.push(frame);
            }
        }
        Ok(frames)
    }

    pub fn finish(&mut self) -> Result<Vec<SseFrame>, WireError> {
        let mut frames = Vec::new();
        if !self.line_buf.is_empty() {
            let raw_line = self.line_buf.trim_end_matches('\r').to_owned();
            self.line_buf.clear();
            self.retained_bytes = 0;
            if let Some(frame) = self.process_line(&raw_line)? {
                frames.push(frame);
            }
        }
        if let Some(frame) = self.flush_frame() {
            frames.push(frame);
        }
        Ok(frames)
    }

    fn process_line(&mut self, line: &str) -> Result<Option<SseFrame>, WireError> {
        if line.is_empty() {
            return Ok(self.flush_frame());
        }
        if line.starts_with(':') {
            return Ok(None);
        }
        let (field, rest) = match line.find(':') {
            Some(idx) => {
                let value = &line[idx + 1..];
                let trimmed = value.strip_prefix(' ').unwrap_or(value);
                (&line[..idx], trimmed)
            }
            None => (line, ""),
        };
        match field {
            "event" => {
                self.current_event = Some(rest.to_owned());
            }
            "data" => {
                let next_data_bytes = self
                    .data_lines
                    .iter()
                    .map(|l| l.len() + 1)
                    .sum::<usize>()
                    .saturating_add(rest.len());
                if next_data_bytes > MAX_SSE_BUFFER_BYTES {
                    return Err(WireError::budget_exceeded(
                        "upstream SSE event payload exceeded the safe limit",
                    ));
                }
                self.data_lines.push(rest.to_owned());
            }
            _ => {}
        }
        Ok(None)
    }

    fn flush_frame(&mut self) -> Option<SseFrame> {
        if self.data_lines.is_empty() {
            self.current_event = None;
            return None;
        }
        let event = self.current_event.take();
        let data = self.data_lines.join("\n");
        self.data_lines.clear();
        Some(SseFrame { event, data })
    }
}

/// Linear scan for an unresolved `{...}` placeholder (avoids quadratic regex backtracking).
pub(crate) fn find_unresolved_placeholder(input: &str) -> Option<&str> {
    let open = input.find('{')?;
    match input[open..].find('}') {
        Some(rel_close) => Some(&input[open..=open + rel_close]),
        None => Some(&input[open..open + 1]),
    }
}

/// Linear scan for either a `{...}` placeholder or a stray `{` / `}` brace (Azure contract).
pub(crate) fn find_unresolved_placeholder_or_brace(input: &str) -> Option<&str> {
    if let Some(p) = find_unresolved_placeholder(input) {
        return Some(p);
    }
    input.find('}').map(|idx| &input[idx..idx + 1])
}

pub(crate) fn has_header_case_insensitive(headers: &OrderedMap<String>, name: &str) -> bool {
    headers.keys().any(|k| k.eq_ignore_ascii_case(name))
}

pub(crate) fn remove_header_case_insensitive(headers: &mut OrderedMap<String>, name: &str) -> bool {
    let matching: Vec<String> = headers
        .keys()
        .filter(|k| k.eq_ignore_ascii_case(name))
        .map(str::to_owned)
        .collect();
    let mut removed = false;
    for key in matching {
        if headers.remove(&key).is_some() {
            removed = true;
        }
    }
    removed
}

pub(crate) fn merge_headers_case_insensitive(
    target: &mut OrderedMap<String>,
    incoming: &OrderedMap<String>,
    skip_lower: Option<&str>,
) {
    for (name, value) in incoming.iter() {
        if let Some(skip) = skip_lower
            && name.eq_ignore_ascii_case(skip)
        {
            continue;
        }
        let existing_other_case: Vec<String> = target
            .keys()
            .filter(|k| k.eq_ignore_ascii_case(name) && *k != name)
            .map(str::to_owned)
            .collect();
        for key in existing_other_case {
            target.remove(&key);
        }
        target.insert(name.to_owned(), value.clone());
    }
}

/// Truncates and scrubs obvious bearer/key material from upstream error strings.
pub(crate) fn safe_error_detail(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len().min(400));
    let mut redact_next = false;
    for word in trimmed.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        let lower = word.to_ascii_lowercase();
        if redact_next {
            out.push_str("[REDACTED]");
            redact_next = false;
        } else if lower == "bearer" {
            out.push_str(word);
            redact_next = true;
        } else if lower.starts_with("sk-")
            || lower.starts_with("gsk_")
            || lower.starts_with("xai-")
            || lower.starts_with("bearer_")
        {
            out.push_str("[REDACTED]");
        } else {
            out.push_str(word);
        }
        if out.len() >= 400 {
            break;
        }
    }
    if out.len() > 400 {
        let mut end = 400;
        while end > 0 && !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
    }
    out
}

/// Joins optional namespace and tool name identically to TS `namespacedToolName`.
pub(crate) fn namespaced_tool_name(namespace: Option<&str>, name: &str) -> String {
    match namespace.map(str::trim).filter(|ns| !ns.is_empty()) {
        Some(ns) => format!("{ns}__{name}"),
        None => name.to_owned(),
    }
}
