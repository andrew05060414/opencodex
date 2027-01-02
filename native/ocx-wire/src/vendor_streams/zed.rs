//! Zed 4-vendor wrapped stream decoder matching `src/adapters/zed.ts`,
//! `src/adapters/zed-diagnostic-usage.ts`, and `src/providers/zed.ts` (P15-44).

use std::fmt;

use crate::json_doc::{JsonDoc, JsonObject, JsonValue};
use crate::vendor_streams::redact::redact_secret_string;
use crate::vendor_streams::{BoundedLineSplitter, LineLimits, LineSplitError};

/// Maximum single Zed frame size before failing closed (1 MiB, matching `MAX_ZED_FRAME_CHARS`).
pub const MAX_ZED_FRAME_BYTES: usize = 1024 * 1024;

/// The four upstream provider wire formats wrapped by Zed's `/completions` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ZedProvider {
    Anthropic,
    OpenAi,
    Google,
    XAi,
}

impl ZedProvider {
    pub const ALL: [Self; 4] = [Self::Anthropic, Self::OpenAi, Self::Google, Self::XAi];

    pub const fn as_wire_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "open_ai",
            Self::Google => "google",
            Self::XAi => "x_ai",
        }
    }
}

/// Normalize a Zed catalog provider tag or model ID into one of the 4 wrapped vendors.
pub fn normalize_zed_provider(value: Option<&str>, model: &str) -> ZedProvider {
    match value.unwrap_or("").trim().to_ascii_lowercase().as_str() {
        "anthropic" => return ZedProvider::Anthropic,
        "openai" | "open_ai" => return ZedProvider::OpenAi,
        "google" | "gemini" => return ZedProvider::Google,
        "xai" | "x_ai" | "x-ai" => return ZedProvider::XAi,
        _ => {}
    }
    let lower_model = model.to_ascii_lowercase();
    if lower_model.contains("claude") {
        ZedProvider::Anthropic
    } else if lower_model.contains("gemini") {
        ZedProvider::Google
    } else if lower_model.contains("grok") || lower_model.contains("xai") {
        ZedProvider::XAi
    } else {
        ZedProvider::OpenAi
    }
}

/// Emitted decoded event from [`ZedStreamDecoder`].
#[derive(Debug, Clone, PartialEq)]
pub enum ZedStreamEvent {
    NativeEvent(JsonObject),
    SyntheticTerminal(JsonObject),
}

impl ZedStreamEvent {
    pub fn payload(&self) -> &JsonObject {
        match self {
            Self::NativeEvent(obj) | Self::SyntheticTerminal(obj) => obj,
        }
    }

    pub fn to_sse_frame(&self) -> String {
        format!(
            "data: {}\n\n",
            JsonValue::Object(self.payload().clone()).to_json_string()
        )
    }
}

/// Fail-closed error produced by [`ZedStreamDecoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ZedStreamError {
    FrameSizeLimitExceeded { actual: usize, limit: usize },
    InvalidUtf8 { valid_up_to: usize },
    MalformedFrame,
    UpstreamStatusFailed { message: String },
    PartialFrameAtEof,
    MissingTerminalEvent { provider: ZedProvider },
    StreamFailed,
}

impl ZedStreamError {
    pub fn client_message(&self) -> String {
        match self {
            Self::FrameSizeLimitExceeded { .. } => {
                "Zed stream frame exceeded the size limit".to_owned()
            }
            Self::InvalidUtf8 { .. } | Self::MalformedFrame => {
                "Zed stream sent a malformed frame".to_owned()
            }
            Self::UpstreamStatusFailed { message } => message.clone(),
            Self::PartialFrameAtEof => "Zed stream ended inside a partial frame".to_owned(),
            Self::MissingTerminalEvent { .. } => "Zed stream ended before completion".to_owned(),
            Self::StreamFailed => "Zed stream already failed closed".to_owned(),
        }
    }

    pub fn to_native_error_payload(&self, provider: ZedProvider) -> JsonObject {
        native_error_payload(provider, &self.client_message())
    }
}

impl fmt::Display for ZedStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.client_message())
    }
}

impl std::error::Error for ZedStreamError {}

/// Native error envelope matching `nativeErrorPayload` in `src/adapters/zed.ts`.
pub fn native_error_payload(provider: ZedProvider, message: &str) -> JsonObject {
    let mut err_obj = JsonObject::new();
    if provider == ZedProvider::Anthropic {
        err_obj.set("type", JsonValue::from("api_error"));
    }
    err_obj.set("message", JsonValue::from(message));

    let mut root = JsonObject::new();
    if matches!(provider, ZedProvider::Anthropic | ZedProvider::OpenAi) {
        root.set("type", JsonValue::from("error"));
    }
    root.set("error", JsonValue::Object(err_obj));
    root
}

/// Native terminal envelope matching `nativeTerminalPayload` in `src/adapters/zed.ts`.
pub fn native_terminal_payload(provider: ZedProvider) -> JsonObject {
    let mut root = JsonObject::new();
    match provider {
        ZedProvider::Anthropic => {
            root.set("type", JsonValue::from("message_stop"));
        }
        ZedProvider::Google => {
            let mut candidate = JsonObject::new();
            candidate.set("finishReason", JsonValue::from("STOP"));
            root.set(
                "candidates",
                JsonValue::Array(vec![JsonValue::Object(candidate)]),
            );
        }
        ZedProvider::OpenAi => {
            let mut response = JsonObject::new();
            response.set("output", JsonValue::Array(Vec::new()));
            root.set("type", JsonValue::from("response.completed"));
            root.set("response", JsonValue::Object(response));
        }
        ZedProvider::XAi => {
            let mut choice = JsonObject::new();
            choice.set("delta", JsonValue::Object(JsonObject::new()));
            choice.set("finish_reason", JsonValue::from("stop"));
            root.set("choices", JsonValue::Array(vec![JsonValue::Object(choice)]));
        }
    }
    root
}

/// Whether `event` is a clean or diagnostic native terminal for `provider`.
pub fn is_native_terminal_event(provider: ZedProvider, event: &JsonObject) -> bool {
    match provider {
        ZedProvider::Anthropic => {
            event.get("type").and_then(JsonValue::as_str) == Some("message_stop")
        }
        ZedProvider::OpenAi => matches!(
            event.get("type").and_then(JsonValue::as_str),
            Some("response.completed" | "response.incomplete" | "response.failed")
        ),
        ZedProvider::Google => event
            .get("candidates")
            .and_then(JsonValue::as_array)
            .is_some_and(|items| {
                items.iter().any(|c| {
                    c.as_object()
                        .and_then(|o| o.get("finishReason"))
                        .and_then(JsonValue::as_str)
                        .is_some_and(|r| !r.is_empty())
                })
            }),
        ZedProvider::XAi => event
            .get("choices")
            .and_then(JsonValue::as_array)
            .is_some_and(|items| {
                items.iter().any(|c| {
                    c.as_object()
                        .and_then(|o| o.get("finish_reason"))
                        .and_then(JsonValue::as_str)
                        .is_some_and(|r| !r.is_empty())
                })
            }),
    }
}

/// Keep only finite non-negative numeric usage counters on OpenAI diagnostic terminals.
pub fn zed_diagnostic_usage(value: &JsonValue) -> Option<JsonObject> {
    let source = value.as_object()?;
    let mut usage =
        pick_non_negative_counters(source, &["input_tokens", "output_tokens", "total_tokens"]);
    if let Some(details) = source
        .get("input_tokens_details")
        .and_then(JsonValue::as_object)
    {
        let filtered = pick_non_negative_counters(
            details,
            &[
                "cached_tokens",
                "cache_write_tokens",
                "cache_write_1h_tokens",
            ],
        );
        usage.set("input_tokens_details", JsonValue::Object(filtered));
    }
    if let Some(details) = source
        .get("output_tokens_details")
        .and_then(JsonValue::as_object)
    {
        let filtered = pick_non_negative_counters(details, &["reasoning_tokens"]);
        usage.set("output_tokens_details", JsonValue::Object(filtered));
    }
    Some(usage)
}

fn pick_non_negative_counters(source: &JsonObject, keys: &[&str]) -> JsonObject {
    let mut out = JsonObject::new();
    for &key in keys {
        if let Some(n) = source.get(key).and_then(JsonValue::as_f64)
            && n.is_finite()
            && n >= 0.0
        {
            out.set(key, JsonValue::Number(n));
        }
    }
    out
}

/// Remove account credentials and generic secret tokens from upstream diagnostic strings.
pub fn scrub_zed_credentials(
    text: &str,
    user_id: Option<&str>,
    access_token: Option<&str>,
) -> String {
    let mut scrubbed = text.to_owned();
    for secret in [access_token, user_id].into_iter().flatten() {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            scrubbed = scrubbed.replace(trimmed, "[redacted]");
        }
    }
    redact_secret_string(&scrubbed)
}

struct NormalizedStatus {
    kind: String,
    message: Option<String>,
}

fn normalize_status(value: &JsonValue) -> Option<NormalizedStatus> {
    if let Some(s) = value.as_str() {
        return Some(NormalizedStatus {
            kind: s.to_owned(),
            message: None,
        });
    }
    let obj = value.as_object()?;
    if let Some(kind) = obj.get("type").and_then(JsonValue::as_str) {
        return Some(NormalizedStatus {
            kind: kind.to_owned(),
            message: obj
                .get("message")
                .and_then(JsonValue::as_str)
                .map(str::to_owned),
        });
    }
    let (first_key, first_val) = obj.iter().next()?;
    let kind = first_key.as_str()?.to_owned();
    let message = first_val
        .as_object()
        .and_then(|body| body.get("message"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    Some(NormalizedStatus { kind, message })
}

/// Stateful pure-Rust decoder for Zed's 4-vendor wrapped NDJSON/SSE stream.
/// Verifies clean terminal completion on every vendor format and fails closed
/// whenever a stream ends without its required terminal event or inside a
/// partial/malformed/oversized frame.
#[derive(Debug, Clone)]
pub struct ZedStreamDecoder {
    provider: ZedProvider,
    splitter: BoundedLineSplitter,
    finished: bool,
    saw_native_terminal: bool,
    failed: bool,
    user_id: Option<String>,
    access_token: Option<String>,
}

impl ZedStreamDecoder {
    pub fn new(provider: ZedProvider) -> Self {
        Self::with_max_frame_bytes(provider, MAX_ZED_FRAME_BYTES)
    }

    pub fn with_max_frame_bytes(provider: ZedProvider, max_frame_bytes: usize) -> Self {
        Self {
            provider,
            splitter: BoundedLineSplitter::new(LineLimits::new(max_frame_bytes, max_frame_bytes)),
            finished: false,
            saw_native_terminal: false,
            failed: false,
            user_id: None,
            access_token: None,
        }
    }

    pub fn with_credentials(
        mut self,
        user_id: impl Into<String>,
        access_token: impl Into<String>,
    ) -> Self {
        self.user_id = Some(user_id.into());
        self.access_token = Some(access_token.into());
        self
    }

    pub fn provider(&self) -> ZedProvider {
        self.provider
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    pub fn saw_native_terminal(&self) -> bool {
        self.saw_native_terminal
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<Vec<ZedStreamEvent>, ZedStreamError> {
        if self.failed {
            return Err(ZedStreamError::StreamFailed);
        }
        if self.finished {
            return Ok(Vec::new());
        }
        let mut emitted = Vec::new();
        let mut pos = 0usize;
        while pos < chunk.len() && !self.finished {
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
                if self.finished {
                    break;
                }
                if let Some(ev) = self.process_line(&line)? {
                    emitted.push(ev);
                }
            }
        }
        Ok(emitted)
    }

    pub fn finish(&mut self) -> Result<(), ZedStreamError> {
        if self.failed {
            return Err(ZedStreamError::StreamFailed);
        }
        if self.finished {
            return Ok(());
        }
        let trailing = self
            .splitter
            .finish()
            .map_err(|err| self.map_split_error(err))?;
        if let Some(rem) = trailing
            && !rem.trim().is_empty()
        {
            self.failed = true;
            return Err(ZedStreamError::PartialFrameAtEof);
        }
        if !self.saw_native_terminal {
            self.failed = true;
            return Err(ZedStreamError::MissingTerminalEvent {
                provider: self.provider,
            });
        }
        self.finished = true;
        Ok(())
    }

    fn process_line(&mut self, line: &str) -> Result<Option<ZedStreamEvent>, ZedStreamError> {
        let mut text = line.strip_suffix('\r').unwrap_or(line).trim();
        if text.is_empty() {
            return Ok(None);
        }
        if let Some(rest) = text.strip_prefix("data:") {
            text = rest.trim_start();
        }
        if text.is_empty() || text.starts_with(':') || text.starts_with("event:") {
            return Ok(None);
        }
        if text == "[DONE]" {
            self.finished = true;
            return Ok(self.synthetic_terminal_if_needed());
        }

        let mut doc = JsonDoc::parse_str(text).map_err(|_| self.fail_malformed())?;
        let Some(mut parsed) = doc.root_mut().as_object_mut().map(std::mem::take) else {
            return Err(self.fail_malformed());
        };

        if let Some(status_val) = parsed.get("status") {
            if let Some(status) = normalize_status(status_val) {
                match status.kind.as_str() {
                    "failed" | "error" => {
                        let msg = status
                            .message
                            .as_deref()
                            .map(|m| self.scrub(m))
                            .unwrap_or_else(|| "Zed request failed".to_owned());
                        self.failed = true;
                        return Err(ZedStreamError::UpstreamStatusFailed { message: msg });
                    }
                    "stream_ended" | "completed" => {
                        self.finished = true;
                        return Ok(self.synthetic_terminal_if_needed());
                    }
                    _ => {}
                }
            }
            return Ok(None);
        }

        let event = if let Some(mut inner) = parsed.remove("event") {
            match inner.as_object_mut().map(std::mem::take) {
                Some(obj) => obj,
                None => return Err(self.fail_malformed()),
            }
        } else {
            parsed
        };

        if is_native_terminal_event(self.provider, &event) {
            self.saw_native_terminal = true;
        }
        let scrubbed = if is_diagnostic_event(&event) {
            self.scrub_diagnostic_event(&event)
        } else {
            event
        };
        Ok(Some(ZedStreamEvent::NativeEvent(scrubbed)))
    }

    fn synthetic_terminal_if_needed(&self) -> Option<ZedStreamEvent> {
        (!self.saw_native_terminal)
            .then(|| ZedStreamEvent::SyntheticTerminal(native_terminal_payload(self.provider)))
    }

    fn scrub(&self, text: &str) -> String {
        scrub_zed_credentials(text, self.user_id.as_deref(), self.access_token.as_deref())
    }

    fn scrub_fields(&self, record: &JsonObject, preserve_type: bool) -> JsonObject {
        let mut out = JsonObject::new();
        for (key, value) in record.iter() {
            let next_val = if let Some(s) = value.as_str() {
                if preserve_type && key.as_str() == Some("type") {
                    value.clone()
                } else {
                    JsonValue::from(self.scrub(s))
                }
            } else {
                value.clone()
            };
            out.set(key.into_owned(), next_val);
        }
        out
    }

    fn scrub_record(&self, record: &JsonObject, preserve_type: bool) -> JsonObject {
        let mut out = self.scrub_fields(record, preserve_type);
        if self.provider == ZedProvider::OpenAi
            && let Some(usage_val) = record.get("usage")
        {
            match zed_diagnostic_usage(usage_val) {
                Some(filtered) => {
                    out.set("usage", JsonValue::Object(filtered));
                }
                None => {
                    out.remove("usage");
                }
            }
        }
        if let Some(err_val) = record.get("error") {
            if let Some(s) = err_val.as_str() {
                out.set("error", JsonValue::from(self.scrub(s)));
            } else if let Some(err_obj) = err_val.as_object() {
                let mut scrubbed_err = self.scrub_fields(err_obj, false);
                scrubbed_err.remove("metadata");
                out.set("error", JsonValue::Object(scrubbed_err));
            }
        }
        if let Some(inc_obj) = record
            .get("incomplete_details")
            .and_then(JsonValue::as_object)
        {
            out.set(
                "incomplete_details",
                JsonValue::Object(self.scrub_fields(inc_obj, false)),
            );
        }
        out
    }

    fn scrub_diagnostic_event(&self, event: &JsonObject) -> JsonObject {
        let mut out = self.scrub_record(event, true);
        if let Some(resp_obj) = event.get("response").and_then(JsonValue::as_object) {
            out.set(
                "response",
                JsonValue::Object(self.scrub_record(resp_obj, false)),
            );
        }
        out
    }

    fn fail_malformed(&mut self) -> ZedStreamError {
        self.failed = true;
        ZedStreamError::MalformedFrame
    }

    fn map_split_error(&mut self, err: LineSplitError) -> ZedStreamError {
        self.failed = true;
        match err {
            LineSplitError::LineLimitExceeded { actual, limit }
            | LineSplitError::BufferLimitExceeded { actual, limit } => {
                ZedStreamError::FrameSizeLimitExceeded { actual, limit }
            }
            LineSplitError::InvalidUtf8 { valid_up_to } => {
                ZedStreamError::InvalidUtf8 { valid_up_to }
            }
            LineSplitError::StreamFailed => ZedStreamError::StreamFailed,
        }
    }
}

fn is_diagnostic_event(event: &JsonObject) -> bool {
    event.contains_key("error")
        || matches!(
            event.get("type").and_then(JsonValue::as_str),
            Some("response.failed" | "response.incomplete" | "error")
        )
        || event
            .get("response")
            .and_then(JsonValue::as_object)
            .is_some_and(|r| r.contains_key("error"))
}
