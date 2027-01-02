//! Anthropic Messages SSE & non-streaming response decoding, thinking signature emission,
//! and stop_reason mapping.
//! Mirrors `src/adapters/anthropic.ts` and `src/adapters/anthropic-wire.ts`.

use ocx_wire::{AdapterEvent, JsonDoc, JsonObject, JsonValue, Opaque, Usage};

use crate::definition::ProviderConfig;
use crate::wire::anthropic::messages::from_wire_tool_name;
use crate::wire::anthropic::usage::{PendingAnthropicUsage, usage_from_anthropic};
use crate::wire::{MAX_TOOL_ARGS_BYTES, SseLineParser, safe_error_detail};

fn is_content_filter_stop_reason(stop_reason: Option<&str>) -> bool {
    matches!(stop_reason, Some("refusal" | "content_filter"))
}

fn streamed_tool_args_valid(assembled: &str) -> bool {
    let trimmed = assembled.trim();
    trimmed.is_empty() || JsonDoc::parse_str(trimmed).is_ok()
}

fn tool_use_args_json(input: Option<&JsonValue>) -> String {
    match input {
        None | Some(JsonValue::Null) => "{}".to_owned(),
        Some(JsonValue::String(s)) => {
            let owned = s.to_string_lossy();
            let trimmed = owned.trim();
            if trimmed.is_empty() {
                "{}".to_owned()
            } else if JsonDoc::parse_str(trimmed).is_ok() {
                trimmed.to_owned()
            } else {
                "{}".to_owned()
            }
        }
        Some(other) => JsonDoc::from_value(other.clone()).to_json_string(),
    }
}

fn anthropic_error_event(root: &JsonObject, usage: Option<Usage>) -> AdapterEvent {
    let err = root
        .get("error")
        .or_else(|| root.get("last_error"))
        .and_then(JsonValue::as_object);
    let message = err
        .and_then(|o| o.get("message"))
        .and_then(JsonValue::as_str)
        .map(safe_error_detail)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Anthropic error".to_owned());
    let error_type = err
        .and_then(|o| o.get("type"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let code = err
        .and_then(|o| o.get("code"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let status = err
        .and_then(|o| o.get("status"))
        .and_then(JsonValue::as_f64)
        .filter(|n| n.is_finite() && n.fract() == 0.0 && (400.0..=599.0).contains(n))
        .map(|n| n as u16);
    AdapterEvent::Error {
        message,
        usage,
        status,
        error_type,
        code,
        api_key_recovery: false,
        retryable: None,
        retry_after_seconds: None,
        replay_safe_before_output: None,
    }
}

fn emit_terminal_for_stop_reason(stop_reason: Option<&str>, usage: Option<Usage>) -> AdapterEvent {
    if stop_reason == Some("error") {
        return AdapterEvent::Error {
            message: "upstream ended the turn with stop_reason \"error\"".to_owned(),
            usage,
            status: Some(502),
            error_type: Some("upstream_error".to_owned()),
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        };
    }
    if let Some(sr) = stop_reason
        && is_content_filter_stop_reason(Some(sr))
    {
        return AdapterEvent::Incomplete {
            reason: "content_filter".to_owned(),
            message: Some(format!("upstream ended the turn with stop_reason \"{sr}\"")),
            usage,
            retryable: Some(false),
            end_turn: None,
            provider_state: None,
        };
    }
    AdapterEvent::Done {
        usage,
        compaction_encrypted_content: None,
        stop_reason: stop_reason.map(str::to_owned),
        end_turn: None,
        provider_state: None,
    }
}

/// Pure, bounded-memory SSE stream decoder for Anthropic Messages responses.
pub struct AnthropicStreamDecoder {
    sse: SseLineParser,
    provider: ProviderConfig,
    eof_tolerance: bool,
    pending_usage: PendingAnthropicUsage,
    pending_stop_reason: Option<String>,
    current_block_type: String,
    current_tool_id: String,
    current_tool_json: String,
    saw_visible_text: bool,
    saw_any_output: bool,
    tool_id_seq: u64,
    terminated: bool,
}

impl AnthropicStreamDecoder {
    pub fn new(provider: &ProviderConfig, eof_tolerance: bool) -> Self {
        Self {
            sse: SseLineParser::new(),
            provider: provider.clone(),
            eof_tolerance,
            pending_usage: PendingAnthropicUsage::Empty,
            pending_stop_reason: None,
            current_block_type: String::new(),
            current_tool_id: String::new(),
            current_tool_json: String::new(),
            saw_visible_text: false,
            saw_any_output: false,
            tool_id_seq: 0,
            terminated: false,
        }
    }

    pub fn push(&mut self, chunk: &str) -> Vec<AdapterEvent> {
        if self.terminated {
            return Vec::new();
        }
        let frames = match self.sse.push(chunk) {
            Ok(f) => f,
            Err(err) => {
                self.terminated = true;
                return vec![AdapterEvent::Error {
                    message: err.message,
                    usage: self.pending_usage.resolve(),
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: Some("translation_buffer_limit".to_owned()),
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                }];
            }
        };
        let mut events = Vec::new();
        for frame in frames {
            if self.terminated {
                break;
            }
            self.handle_frame(frame.event.as_deref(), &frame.data, &mut events);
        }
        events
    }

    pub fn finish(&mut self) -> Vec<AdapterEvent> {
        if self.terminated {
            return Vec::new();
        }
        let mut events = Vec::new();
        let frames = match self.sse.finish() {
            Ok(f) => f,
            Err(err) => {
                self.terminated = true;
                return vec![AdapterEvent::Error {
                    message: err.message,
                    usage: self.pending_usage.resolve(),
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: Some("translation_buffer_limit".to_owned()),
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                }];
            }
        };
        for frame in frames {
            if self.terminated {
                break;
            }
            self.handle_frame(frame.event.as_deref(), &frame.data, &mut events);
        }
        if self.terminated {
            return events;
        }
        self.terminated = true;

        if let Some(ref sr) = self.pending_stop_reason {
            events.push(emit_terminal_for_stop_reason(
                Some(sr.as_str()),
                self.pending_usage.resolve(),
            ));
            return events;
        }

        if self.eof_tolerance {
            if !self.current_tool_id.is_empty() {
                if streamed_tool_args_valid(&self.current_tool_json) {
                    events.push(AdapterEvent::ToolCallEnd { incomplete: false });
                    events.push(emit_terminal_for_stop_reason(
                        None,
                        self.pending_usage.resolve(),
                    ));
                } else {
                    events.push(AdapterEvent::Error {
                        message: "upstream stream ended before message_stop — possible truncation"
                            .to_owned(),
                        usage: self.pending_usage.resolve(),
                        status: None,
                        error_type: None,
                        code: None,
                        api_key_recovery: false,
                        retryable: None,
                        retry_after_seconds: None,
                        replay_safe_before_output: None,
                    });
                }
                return events;
            }
            if self.saw_visible_text {
                events.push(emit_terminal_for_stop_reason(
                    None,
                    self.pending_usage.resolve(),
                ));
                return events;
            }
        }

        events.push(AdapterEvent::Error {
            message: "upstream stream ended before message_stop — possible truncation".to_owned(),
            usage: self.pending_usage.resolve(),
            status: None,
            error_type: None,
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        });
        events
    }

    fn handle_frame(
        &mut self,
        sse_event: Option<&str>,
        data: &str,
        events: &mut Vec<AdapterEvent>,
    ) {
        let trimmed = data.trim();
        let parsed_doc = if trimmed.is_empty() {
            None
        } else {
            JsonDoc::parse_str(trimmed).ok()
        };
        let root_opt = parsed_doc.as_ref().and_then(|d| d.root().as_object());
        let ev_type = sse_event
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| root_opt.and_then(|r| r.get("type").and_then(JsonValue::as_str)));
        let Some(ev_type) = ev_type else {
            return;
        };
        if ev_type == "ping" {
            events.push(AdapterEvent::Heartbeat {
                replay_unsafe: false,
                preflight_ready: false,
            });
            return;
        }
        let empty_obj = JsonObject::new();
        let root = root_opt.unwrap_or(&empty_obj);

        match ev_type {
            "message_start" => {
                if let Some(msg) = root.get("message").and_then(JsonValue::as_object) {
                    self.pending_usage.merge(msg.get("usage"));
                }
            }
            "content_block_start" => {
                let Some(block) = root.get("content_block").and_then(JsonValue::as_object) else {
                    return;
                };
                let btype = block.get("type").and_then(JsonValue::as_str).unwrap_or("");
                self.current_block_type = btype.to_owned();
                match btype {
                    "thinking" => {
                        let initial = block
                            .get("thinking")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("");
                        events.push(AdapterEvent::ThinkingDelta {
                            thinking: initial.to_owned(),
                        });
                    }
                    "tool_use" => {
                        self.saw_any_output = true;
                        let id = block
                            .get("id")
                            .and_then(JsonValue::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| {
                                self.tool_id_seq += 1;
                                format!("toolu_ocx_{}", self.tool_id_seq)
                            });
                        let raw_name = block.get("name").and_then(JsonValue::as_str).unwrap_or("");
                        let name = from_wire_tool_name(&self.provider, raw_name);
                        self.current_tool_id = id.clone();
                        self.current_tool_json.clear();
                        events.push(AdapterEvent::ToolCallStart {
                            id,
                            name,
                            provider_metadata: None,
                        });
                    }
                    "redacted_thinking" => {
                        if let Some(d) = block.get("data").and_then(JsonValue::as_str) {
                            events.push(AdapterEvent::RedactedThinking {
                                data: Opaque::redacted(d),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_delta" => {
                let Some(delta) = root.get("delta").and_then(JsonValue::as_object) else {
                    return;
                };
                match delta.get("type").and_then(JsonValue::as_str) {
                    Some("text_delta") => {
                        if let Some(t) = delta.get("text").and_then(JsonValue::as_str) {
                            if !t.is_empty() {
                                self.saw_visible_text = true;
                                self.saw_any_output = true;
                            }
                            events.push(AdapterEvent::TextDelta {
                                text: t.to_owned(),
                                phase: None,
                                anthropic_thinking_signature: None,
                            });
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(t) = delta.get("thinking").and_then(JsonValue::as_str) {
                            events.push(AdapterEvent::ThinkingDelta {
                                thinking: t.to_owned(),
                            });
                        }
                    }
                    Some("reasoning_delta") => {
                        if let Some(t) = delta.get("reasoning").and_then(JsonValue::as_str) {
                            events.push(AdapterEvent::ThinkingDelta {
                                thinking: t.to_owned(),
                            });
                        }
                    }
                    Some("signature_delta")
                        if matches!(self.current_block_type.as_str(), "thinking" | "reasoning") =>
                    {
                        if let Some(sig) = delta.get("signature").and_then(JsonValue::as_str) {
                            events.push(AdapterEvent::ThinkingSignature {
                                signature: Opaque::text(sig),
                                after_output: self.saw_any_output,
                            });
                        }
                    }
                    Some("input_json_delta") if self.current_block_type == "tool_use" => {
                        if let Some(part) = delta.get("partial_json").and_then(JsonValue::as_str) {
                            if self.current_tool_json.len().saturating_add(part.len())
                                > MAX_TOOL_ARGS_BYTES
                            {
                                self.terminated = true;
                                events.push(AdapterEvent::Error {
                                    message: "upstream translation buffer exceeded the safe limit"
                                        .to_owned(),
                                    usage: self.pending_usage.resolve(),
                                    status: Some(502),
                                    error_type: Some("upstream_error".to_owned()),
                                    code: Some("translation_buffer_limit".to_owned()),
                                    api_key_recovery: false,
                                    retryable: None,
                                    retry_after_seconds: None,
                                    replay_safe_before_output: None,
                                });
                                return;
                            }
                            self.current_tool_json.push_str(part);
                            events.push(AdapterEvent::ToolCallDelta {
                                arguments: part.to_owned(),
                            });
                        }
                    }
                    _ => {}
                }
            }
            "content_block_stop" => {
                if self.current_block_type == "tool_use" {
                    if !streamed_tool_args_valid(&self.current_tool_json) {
                        self.terminated = true;
                        events.push(AdapterEvent::Error {
                            message:
                                "Anthropic stream sent malformed tool_use arguments (invalid JSON)"
                                    .to_owned(),
                            usage: self.pending_usage.resolve(),
                            status: None,
                            error_type: None,
                            code: None,
                            api_key_recovery: false,
                            retryable: None,
                            retry_after_seconds: None,
                            replay_safe_before_output: None,
                        });
                        return;
                    }
                    events.push(AdapterEvent::ToolCallEnd { incomplete: false });
                    self.current_tool_id.clear();
                    self.current_tool_json.clear();
                }
                self.current_block_type.clear();
            }
            "message_delta" => {
                self.pending_usage.merge(root.get("usage"));
                if let Some(sr) = root
                    .get("delta")
                    .and_then(JsonValue::as_object)
                    .and_then(|d| d.get("stop_reason"))
                    .and_then(JsonValue::as_str)
                {
                    self.pending_stop_reason = Some(sr.to_owned());
                }
            }
            "message_stop" => {
                self.terminated = true;
                events.push(emit_terminal_for_stop_reason(
                    self.pending_stop_reason.as_deref(),
                    self.pending_usage.resolve(),
                ));
            }
            "ping" => {
                events.push(AdapterEvent::Heartbeat {
                    replay_unsafe: false,
                    preflight_ready: false,
                });
            }
            "error" => {
                self.terminated = true;
                self.pending_usage.merge(root.get("usage"));
                events.push(anthropic_error_event(root, self.pending_usage.resolve()));
            }
            _ => {}
        }
    }
}

/// Decodes a non-streaming Anthropic Messages JSON response into `AdapterEvent`s.
pub fn decode_anthropic_response(provider: &ProviderConfig, body_json: &str) -> Vec<AdapterEvent> {
    let Ok(doc) = JsonDoc::parse_str(body_json) else {
        return vec![AdapterEvent::Error {
            message: "anthropic response was not valid JSON".to_owned(),
            usage: None,
            status: Some(502),
            error_type: Some("upstream_error".to_owned()),
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        }];
    };
    let Some(root) = doc.root().as_object() else {
        return vec![AdapterEvent::Error {
            message: "anthropic response was not a JSON object".to_owned(),
            usage: None,
            status: Some(502),
            error_type: Some("upstream_error".to_owned()),
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        }];
    };

    let usage = root
        .get("usage")
        .and_then(JsonValue::as_object)
        .and_then(usage_from_anthropic);

    if root.get("type").and_then(JsonValue::as_str) == Some("error")
        || root
            .get("error")
            .is_some_and(|v| !matches!(v, JsonValue::Null))
        || root
            .get("last_error")
            .is_some_and(|v| !matches!(v, JsonValue::Null))
    {
        return vec![anthropic_error_event(root, usage)];
    }

    let mut events = Vec::new();
    let mut saw_output = false;
    if let Some(raw_content) = root.get("content")
        && !matches!(raw_content, JsonValue::Null)
    {
        let Some(blocks) = raw_content.as_array() else {
            return vec![AdapterEvent::Error {
                message: "anthropic response contained invalid content (content_not_array)"
                    .to_owned(),
                usage,
                status: Some(502),
                error_type: Some("upstream_error".to_owned()),
                code: None,
                api_key_recovery: false,
                retryable: None,
                retry_after_seconds: None,
                replay_safe_before_output: None,
            }];
        };
        for (idx, block) in blocks.iter().enumerate() {
            let Some(obj) = block.as_object() else {
                return vec![AdapterEvent::Error {
                    message: format!(
                        "anthropic response contained invalid content block (content_block_not_object; blockIndex={idx})"
                    ),
                    usage,
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: None,
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                }];
            };
            match obj.get("type").and_then(JsonValue::as_str) {
                Some("text") => {
                    if let Some(t) = obj.get("text").and_then(JsonValue::as_str)
                        && !t.is_empty()
                    {
                        saw_output = true;
                        events.push(AdapterEvent::TextDelta {
                            text: t.to_owned(),
                            phase: None,
                            anthropic_thinking_signature: None,
                        });
                    }
                }
                Some("thinking") => {
                    if let Some(t) = obj.get("thinking").and_then(JsonValue::as_str) {
                        events.push(AdapterEvent::ThinkingDelta {
                            thinking: t.to_owned(),
                        });
                    }
                    if let Some(sig) = obj
                        .get("signature")
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.is_empty())
                    {
                        events.push(AdapterEvent::ThinkingSignature {
                            signature: Opaque::text(sig),
                            after_output: saw_output,
                        });
                    }
                }
                Some("reasoning") => {
                    if let Some(t) = obj.get("reasoning").and_then(JsonValue::as_str) {
                        events.push(AdapterEvent::ThinkingDelta {
                            thinking: t.to_owned(),
                        });
                    }
                }
                Some("redacted_thinking") => {
                    if let Some(d) = obj.get("data").and_then(JsonValue::as_str) {
                        events.push(AdapterEvent::RedactedThinking {
                            data: Opaque::redacted(d),
                        });
                    }
                }
                Some("tool_use") => {
                    saw_output = true;
                    let id = obj
                        .get("id")
                        .and_then(JsonValue::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| format!("toolu_ocx_{idx}"));
                    let raw_name = obj.get("name").and_then(JsonValue::as_str).unwrap_or("");
                    let name = from_wire_tool_name(provider, raw_name);
                    events.push(AdapterEvent::ToolCallStart {
                        id,
                        name,
                        provider_metadata: None,
                    });
                    events.push(AdapterEvent::ToolCallDelta {
                        arguments: tool_use_args_json(obj.get("input")),
                    });
                    events.push(AdapterEvent::ToolCallEnd { incomplete: false });
                }
                _ => {}
            }
        }
    }

    let stop_reason = root.get("stop_reason").and_then(JsonValue::as_str);
    events.push(emit_terminal_for_stop_reason(stop_reason, usage));
    events
}
