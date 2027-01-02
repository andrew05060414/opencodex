//! OpenAI-Chat usage normalization, inline `<think>` splitter, error formatting,
//! and non-streaming response decoding.
//! Mirrors `src/adapters/openai-chat/response-events.ts`, `inline-think-tags.ts`, and `errors.ts`.

use ocx_wire::{AdapterEvent, JsonDoc, JsonObject, JsonValue, Usage};

use crate::definition::ProviderConfig;
use crate::quirks::destination::mistral::is_canonical_mistral_chat;
use crate::resolve_merge::model_in_list;
use crate::wire::safe_error_detail;

const MAX_INLINE_PRE_WS_BYTES: usize = 64 * 1024;
const OPEN_TAGS: &[(&str, &str)] = &[
    ("<thinking>", "</thinking>"),
    ("<think>", "</think>"),
    ("<reasoning>", "</reasoning>"),
];

fn num_u64(val: Option<&JsonValue>) -> Option<u64> {
    let n = val?.as_f64()?;
    if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0 {
        Some(n as u64)
    } else {
        None
    }
}

/// Normalizes Chat Completions usage (including Responses-style `input_tokens`/`output_tokens`
/// aliases used by some gateways). Mirrors `usageFromOpenAIChat` (`response-events.ts`).
pub fn usage_from_openai_chat(usage: &JsonObject) -> Usage {
    let input_tokens = num_u64(usage.get("prompt_tokens"))
        .or_else(|| num_u64(usage.get("input_tokens")))
        .unwrap_or(0);
    let output_tokens = num_u64(usage.get("completion_tokens"))
        .or_else(|| num_u64(usage.get("output_tokens")))
        .unwrap_or(0);
    let cached_input_tokens = usage
        .get("prompt_tokens_details")
        .and_then(JsonValue::as_object)
        .and_then(|d| num_u64(d.get("cached_tokens")))
        .or_else(|| {
            usage
                .get("input_tokens_details")
                .and_then(JsonValue::as_object)
                .and_then(|d| num_u64(d.get("cached_tokens")))
        });
    let reasoning_output_tokens = usage
        .get("completion_tokens_details")
        .and_then(JsonValue::as_object)
        .and_then(|d| num_u64(d.get("reasoning_tokens")))
        .or_else(|| {
            usage
                .get("output_tokens_details")
                .and_then(JsonValue::as_object)
                .and_then(|d| num_u64(d.get("reasoning_tokens")))
        });
    let total_tokens = num_u64(usage.get("total_tokens"));
    Usage {
        input_tokens,
        output_tokens,
        total_tokens,
        cached_input_tokens,
        reasoning_output_tokens,
        upstream_reported: true,
        ..Usage::default()
    }
}

pub(crate) fn stop_reason_for(finish_reason: Option<&str>) -> Option<String> {
    match finish_reason {
        Some("length") => Some("max_tokens".to_owned()),
        Some("content_filter") => Some("content_filter".to_owned()),
        _ => None,
    }
}

pub(crate) fn reasoning_text_from(obj: &JsonObject) -> Option<&str> {
    if let Some(s) = obj
        .get("reasoning_content")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(s);
    }
    obj.get("reasoning")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
}

pub(crate) fn upstream_error_event(error: &JsonValue, usage: Option<Usage>) -> AdapterEvent {
    let details = error.as_object();
    let raw_msg = match error {
        JsonValue::String(s) => {
            let owned = s.to_string_lossy();
            if owned.trim().is_empty() {
                "upstream error".to_owned()
            } else {
                owned.into_owned()
            }
        }
        JsonValue::Object(o) => o
            .get("message")
            .and_then(JsonValue::as_str)
            .unwrap_or("upstream error")
            .to_owned(),
        _ => "upstream error".to_owned(),
    };
    let safe = safe_error_detail(&raw_msg);
    let message = if safe.is_empty() {
        "upstream error".to_owned()
    } else {
        safe
    };
    let code = details.and_then(|o| match o.get("code") {
        Some(JsonValue::String(s)) => Some(s.to_string_lossy().into_owned()),
        Some(JsonValue::Number(n)) if n.is_finite() && n.fract() == 0.0 => {
            Some(format!("{}", *n as i64))
        }
        _ => None,
    });
    let error_type = details
        .and_then(|o| o.get("type"))
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    let status = details
        .and_then(|o| o.get("status").or_else(|| o.get("code")))
        .and_then(JsonValue::as_f64)
        .filter(|n| n.is_finite() && n.fract() == 0.0 && (100.0..=599.0).contains(n))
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

/// Pure inline `<think>`/`<thinking>`/`<reasoning>` splitter for opt-in `inlineThinkTagModels`.
#[derive(Debug, Default)]
pub(crate) struct InlineThinkSplitter {
    enabled: bool,
    state: InlineState,
    pre_ws: String,
    pre_buf: String,
    thinking_buf: String,
    close_tag: &'static str,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum InlineState {
    #[default]
    Pre,
    Thinking,
    Streaming,
}

impl InlineThinkSplitter {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            state: if enabled {
                InlineState::Pre
            } else {
                InlineState::Streaming
            },
            ..Self::default()
        }
    }

    pub(crate) fn feed(&mut self, text: &str) -> Vec<AdapterEvent> {
        if text.is_empty() {
            return Vec::new();
        }
        if !self.enabled || self.state == InlineState::Streaming {
            return vec![AdapterEvent::TextDelta {
                text: text.to_owned(),
                phase: None,
                anthropic_thinking_signature: None,
            }];
        }
        let mut out = Vec::new();
        match self.state {
            InlineState::Pre => {
                let input = if !self.pre_buf.is_empty() {
                    let mut combined = std::mem::take(&mut self.pre_buf);
                    combined.push_str(text);
                    combined
                } else {
                    let trimmed = text.trim_start();
                    let lead = text.len() - trimmed.len();
                    if lead > 0 {
                        if self.pre_ws.len().saturating_add(lead) > MAX_INLINE_PRE_WS_BYTES {
                            self.state = InlineState::Streaming;
                            let mut combined = std::mem::take(&mut self.pre_ws);
                            combined.push_str(text);
                            out.push(AdapterEvent::TextDelta {
                                text: combined,
                                phase: None,
                                anthropic_thinking_signature: None,
                            });
                            return out;
                        }
                        self.pre_ws.push_str(&text[..lead]);
                    }
                    if trimmed.is_empty() {
                        return out;
                    }
                    trimmed.to_owned()
                };

                if let Some(&(open, close)) =
                    OPEN_TAGS.iter().find(|&&(open, _)| input.starts_with(open))
                {
                    self.pre_ws.clear();
                    self.state = InlineState::Thinking;
                    self.close_tag = close;
                    let after = &input[open.len()..];
                    if !after.is_empty() {
                        out.extend(self.feed(after));
                    }
                    return out;
                }
                if OPEN_TAGS
                    .iter()
                    .any(|&(open, _)| open.starts_with(input.as_str()) && input.len() < open.len())
                {
                    self.pre_buf = input;
                    return out;
                }
                self.state = InlineState::Streaming;
                let mut combined = std::mem::take(&mut self.pre_ws);
                combined.push_str(&input);
                out.push(AdapterEvent::TextDelta {
                    text: combined,
                    phase: None,
                    anthropic_thinking_signature: None,
                });
            }
            InlineState::Thinking => {
                self.thinking_buf.push_str(text);
                if let Some(pos) = self.thinking_buf.find(self.close_tag) {
                    let thought = self.thinking_buf[..pos].to_owned();
                    let rest = self.thinking_buf[pos + self.close_tag.len()..].to_owned();
                    self.thinking_buf.clear();
                    self.state = InlineState::Streaming;
                    if !thought.is_empty() {
                        out.push(AdapterEvent::ReasoningRawDelta { text: thought });
                    }
                    let rest_trimmed = rest.trim_start_matches('\n');
                    if !rest_trimmed.is_empty() {
                        out.push(AdapterEvent::TextDelta {
                            text: rest_trimmed.to_owned(),
                            phase: None,
                            anthropic_thinking_signature: None,
                        });
                    }
                } else {
                    let keep = self.close_tag.len().saturating_sub(1);
                    if self.thinking_buf.len() > keep {
                        let mut cut = self.thinking_buf.len() - keep;
                        while cut > 0 && !self.thinking_buf.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        if cut > 0 {
                            let emit = self.thinking_buf[..cut].to_owned();
                            self.thinking_buf.drain(..cut);
                            out.push(AdapterEvent::ReasoningRawDelta { text: emit });
                        }
                    }
                }
            }
            InlineState::Streaming => {}
        }
        out
    }

    pub(crate) fn flush(&mut self) -> Vec<AdapterEvent> {
        let mut out = Vec::new();
        match self.state {
            InlineState::Pre => {
                let mut combined = std::mem::take(&mut self.pre_ws);
                combined.push_str(&std::mem::take(&mut self.pre_buf));
                if !combined.is_empty() {
                    out.push(AdapterEvent::TextDelta {
                        text: combined,
                        phase: None,
                        anthropic_thinking_signature: None,
                    });
                }
            }
            InlineState::Thinking => {
                let rem = std::mem::take(&mut self.thinking_buf);
                if !rem.is_empty() {
                    out.push(AdapterEvent::ReasoningRawDelta { text: rem });
                }
            }
            InlineState::Streaming => {}
        }
        out
    }
}

/// Decodes a non-streaming OpenAI-Chat JSON response body into `AdapterEvent`s.
pub fn decode_openai_chat_response(
    provider: &ProviderConfig,
    model_id: &str,
    body_json: &str,
) -> Vec<AdapterEvent> {
    let Ok(doc) = JsonDoc::parse_str(body_json) else {
        return vec![AdapterEvent::Error {
            message: "malformed upstream openai-chat JSON response".to_owned(),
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
    let Some(root_raw) = doc.root().as_object() else {
        return vec![AdapterEvent::Error {
            message: "upstream openai-chat response was not a JSON object".to_owned(),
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
    let root = if root_raw
        .get("error")
        .is_some_and(|v| !matches!(v, JsonValue::Null))
        || root_raw
            .get("choices")
            .is_some_and(|v| v.as_array().is_some())
    {
        root_raw
    } else if let Some(data_obj) = root_raw.get("data").and_then(JsonValue::as_object) {
        data_obj
    } else {
        root_raw
    };

    let usage = root
        .get("usage")
        .and_then(JsonValue::as_object)
        .map(usage_from_openai_chat);

    if let Some(err) = root.get("error").or_else(|| root.get("last_error"))
        && !matches!(err, JsonValue::Null)
    {
        return vec![upstream_error_event(err, usage)];
    }
    if root.get("success").and_then(JsonValue::as_bool) == Some(false) {
        let err_val = root
            .get("message")
            .or_else(|| root.get("msg"))
            .cloned()
            .unwrap_or_else(|| JsonValue::from("upstream reported success=false"));
        return vec![upstream_error_event(&err_val, usage)];
    }

    let Some(choices) = root.get("choices").and_then(JsonValue::as_array) else {
        return vec![AdapterEvent::Error {
            message: "upstream response contained invalid choices".to_owned(),
            usage,
            status: None,
            error_type: None,
            code: None,
            api_key_recovery: false,
            retryable: None,
            retry_after_seconds: None,
            replay_safe_before_output: None,
        }];
    };
    let Some(choice) = choices.first().and_then(JsonValue::as_object) else {
        return vec![AdapterEvent::Error {
            message: "upstream response contained empty or invalid choices".to_owned(),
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

    let finish_reason = choice
        .get("finish_reason")
        .and_then(JsonValue::as_str)
        .map(str::to_owned);
    if finish_reason.as_deref() == Some("error") {
        let err_val = choice
            .get("error")
            .cloned()
            .unwrap_or_else(|| JsonValue::from("upstream ended turn with finish_reason \"error\""));
        return vec![upstream_error_event(&err_val, usage)];
    }
    let Some(msg) = choice.get("message").and_then(JsonValue::as_object) else {
        return vec![AdapterEvent::Error {
            message: "upstream response choice missing valid message object".to_owned(),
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

    let mut events = Vec::new();
    let inline_think = model_in_list(provider.inline_think_tag_models.as_deref(), model_id);
    let mut splitter = InlineThinkSplitter::new(inline_think);
    let is_mistral = is_canonical_mistral_chat(provider);

    if let Some(r) = reasoning_text_from(msg) {
        events.push(AdapterEvent::ReasoningRawDelta { text: r.to_owned() });
    }
    if let Some(content) = msg.get("content") {
        match content {
            JsonValue::String(s) => {
                let t = s.to_string_lossy();
                if !t.is_empty() {
                    events.extend(splitter.feed(&t));
                }
            }
            JsonValue::Array(blocks) if is_mistral => {
                for block in blocks {
                    let Some(obj) = block.as_object() else {
                        return vec![AdapterEvent::Error {
                            message: "unsupported Mistral content block".to_owned(),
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
                            if let Some(t) = obj.get("text").and_then(JsonValue::as_str) {
                                events.extend(splitter.feed(t));
                            }
                        }
                        Some("thinking") => {
                            if let Some(parts) = obj.get("thinking").and_then(JsonValue::as_array) {
                                for inner in parts {
                                    if let Some(t) = inner
                                        .as_object()
                                        .and_then(|o| o.get("text"))
                                        .and_then(JsonValue::as_str)
                                        && !t.is_empty()
                                    {
                                        events.push(AdapterEvent::ReasoningRawDelta {
                                            text: t.to_owned(),
                                        });
                                    }
                                }
                            }
                        }
                        _ => {
                            return vec![AdapterEvent::Error {
                                message: "unsupported Mistral content block".to_owned(),
                                usage,
                                status: Some(502),
                                error_type: Some("upstream_error".to_owned()),
                                code: None,
                                api_key_recovery: false,
                                retryable: None,
                                retry_after_seconds: None,
                                replay_safe_before_output: None,
                            }];
                        }
                    }
                }
            }
            _ => {}
        }
    }
    events.extend(splitter.flush());
    if let Some(tc_field) = msg.get("tool_calls")
        && !matches!(tc_field, JsonValue::Null)
    {
        let Some(tool_calls) = tc_field.as_array() else {
            return vec![AdapterEvent::Error {
                message: "upstream response contained invalid tool_calls".to_owned(),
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
        for (idx, tc_val) in tool_calls.iter().enumerate() {
            let Some(tc_obj) = tc_val.as_object() else {
                return vec![AdapterEvent::Error {
                    message: "upstream response contained malformed tool call entry".to_owned(),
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
            let id = tc_obj
                .get("id")
                .and_then(JsonValue::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| format!("call_ocx_{}", idx + 1));
            let Some(func) = tc_obj.get("function").and_then(JsonValue::as_object) else {
                return vec![AdapterEvent::Error {
                    message: "upstream tool call missing function object".to_owned(),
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
            let name = func
                .get("name")
                .and_then(JsonValue::as_str)
                .map(str::trim)
                .unwrap_or("");
            if name.is_empty() {
                return vec![AdapterEvent::Error {
                    message: "upstream tool call had blank function name".to_owned(),
                    usage,
                    status: Some(502),
                    error_type: Some("upstream_error".to_owned()),
                    code: None,
                    api_key_recovery: false,
                    retryable: None,
                    retry_after_seconds: None,
                    replay_safe_before_output: None,
                }];
            }
            let args = func
                .get("arguments")
                .and_then(JsonValue::as_str)
                .unwrap_or("{}")
                .to_owned();
            events.push(AdapterEvent::ToolCallStart {
                id,
                name: name.to_owned(),
                provider_metadata: None,
            });
            events.push(AdapterEvent::ToolCallDelta { arguments: args });
            events.push(AdapterEvent::ToolCallEnd { incomplete: false });
        }
    }

    events.push(AdapterEvent::Done {
        usage,
        compaction_encrypted_content: None,
        stop_reason: stop_reason_for(finish_reason.as_deref()),
        end_turn: None,
        provider_state: None,
    });
    events
}
