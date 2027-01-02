//! Anthropic cumulative usage normalization across `message_start` and `message_delta`.
//! Mirrors `usageFromAnthropic` and `mergeAnthropicUsage` (`src/adapters/anthropic-wire.ts`).

use ocx_wire::{JsonObject, JsonValue, Usage};

fn parse_nonneg_u64(val: Option<&JsonValue>) -> Option<u64> {
    match val {
        None => Some(0),
        Some(v) => {
            let n = v.as_f64()?;
            if n.is_finite() && n >= 0.0 && n.fract() == 0.0 && n <= 9_007_199_254_740_991.0 {
                Some(n as u64)
            } else {
                None
            }
        }
    }
}

/// Normalizes an Anthropic `usage` object into canonical `ocx_wire::Usage`.
/// - `input_tokens` = `input_tokens + cache_read_input_tokens + cache_creation_input_tokens`
/// - `cache_creation.ephemeral_1h_input_tokens` clamped to `<= cache_creation_input_tokens`
/// - `output_tokens_details.thinking_tokens` clamped to `<= output_tokens`
/// - Returns `None` on invalid/negative/non-numeric token fields (fail-closed).
pub fn usage_from_anthropic(usage: &JsonObject) -> Option<Usage> {
    let input = parse_nonneg_u64(usage.get("input_tokens"))?;
    let output = parse_nonneg_u64(usage.get("output_tokens"))?;
    let read = parse_nonneg_u64(usage.get("cache_read_input_tokens"))?;
    let write = parse_nonneg_u64(usage.get("cache_creation_input_tokens"))?;
    let input_tokens = input.checked_add(read)?.checked_add(write)?;
    let has_cache = usage.contains_key("cache_read_input_tokens")
        || usage.contains_key("cache_creation_input_tokens");

    let reasoning_output_tokens = usage
        .get("output_tokens_details")
        .and_then(JsonValue::as_object)
        .and_then(|d| d.get("thinking_tokens"))
        .and_then(|v| parse_nonneg_u64(Some(v)))
        .filter(|&t| t <= output);

    let write_1h = usage
        .get("cache_creation")
        .and_then(JsonValue::as_object)
        .and_then(|cc| cc.get("ephemeral_1h_input_tokens"))
        .and_then(|v| parse_nonneg_u64(Some(v)))
        .map(|v| v.min(write));

    Some(Usage {
        input_tokens,
        output_tokens: output,
        reasoning_output_tokens,
        cached_input_tokens: has_cache.then_some(read),
        cache_read_input_tokens: has_cache.then_some(read),
        cache_creation_input_tokens: has_cache.then_some(write),
        cache_creation_1h_input_tokens: has_cache.then_some(write_1h).flatten(),
        upstream_reported: true,
        ..Usage::default()
    })
}

/// Cumulative usage accumulator across `message_start` and `message_delta`.
/// Later frames override per key (never double-counting), and once an invalid usage payload
/// poisons the accumulator, it remains invalid.
#[derive(Debug, Clone, Default)]
pub enum PendingAnthropicUsage {
    #[default]
    Empty,
    Valid(JsonObject),
    Invalid,
}

impl PendingAnthropicUsage {
    pub fn merge(&mut self, next: Option<&JsonValue>) {
        if matches!(self, Self::Invalid) {
            return;
        }
        let Some(next_val) = next else {
            return;
        };
        let Some(next_obj) = next_val.as_object() else {
            *self = Self::Invalid;
            return;
        };
        let mut merged = match self {
            Self::Valid(cur) => cur.clone(),
            Self::Empty => JsonObject::new(),
            Self::Invalid => return,
        };
        for (k, v) in next_obj.iter() {
            merged.set(k.to_string_lossy().as_ref(), v.clone());
        }
        if usage_from_anthropic(&merged).is_none() {
            *self = Self::Invalid;
        } else {
            *self = Self::Valid(merged);
        }
    }

    pub fn resolve(&self) -> Option<Usage> {
        match self {
            Self::Valid(obj) => usage_from_anthropic(obj),
            Self::Empty | Self::Invalid => None,
        }
    }
}
