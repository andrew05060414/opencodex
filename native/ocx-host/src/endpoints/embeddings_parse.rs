//! Validation, URL sanitization, target resolution, and concurrency buffer gating
//! for `POST /v1/embeddings` (P14-37).

use std::sync::Arc;

use serde_json::Value;
use tokio::sync::Semaphore;

use crate::endpoints::types::{
    EndpointConfig, EndpointProvider, ProviderAdapterKind, ProviderAuthKind,
};
use crate::state::UsageTotals;

pub(crate) const EMBEDDING_RESPONSE_MAX_BYTES: usize = 32 * 1024 * 1024;
const EMBEDDING_BUFFER_SLOTS: usize = 4;
const MAX_INPUTS: usize = 2048;
const MAX_TOKENS: usize = 8192;
const MAX_INPUT_CHARS: usize = 1_000_000;
const MAX_DIMENSIONS: u64 = 8192;
const MAX_USER_CHARS: usize = 256;
const ALLOWED_EMBEDDING_FIELDS: &[&str] =
    &["model", "input", "dimensions", "encoding_format", "user"];

/// Concurrency buffer limiter matching TS `128 MiB / 32 MiB = 4` concurrent slots.
pub struct EmbeddingBufferGate {
    slots: Arc<Semaphore>,
}

impl Default for EmbeddingBufferGate {
    fn default() -> Self {
        Self::new(EMBEDDING_BUFFER_SLOTS)
    }
}

impl EmbeddingBufferGate {
    pub fn new(max_slots: usize) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(max_slots.max(1))),
        }
    }

    pub fn try_acquire(&self) -> Option<tokio::sync::OwnedSemaphorePermit> {
        Arc::clone(&self.slots).try_acquire_owned().ok()
    }
}

/// Sanitize an OpenAI-compatible embeddings base URL: requires `http(s)`, strips
/// userinfo/query/hash, trailing `/`, `/chat/completions`, and `/embeddings`, then appends `/embeddings`.
pub fn openai_embeddings_url(base_url: &str) -> Result<String, &'static str> {
    let trimmed = base_url.trim();
    if trimmed
        .bytes()
        .any(|b| b <= 0x20 || b == 0x7f || b == b'\\')
    {
        return Err("embedding baseUrl contains invalid characters");
    }
    let (scheme, rest) = if trimmed
        .as_bytes()
        .get(..8)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"https://"))
    {
        ("https://", &trimmed[8..])
    } else if trimmed
        .as_bytes()
        .get(..7)
        .is_some_and(|b| b.eq_ignore_ascii_case(b"http://"))
    {
        ("http://", &trimmed[7..])
    } else {
        return Err("embedding baseUrl must be http(s)");
    };
    let no_frag = rest.split('#').next().unwrap_or("");
    let no_query = no_frag.split('?').next().unwrap_or("");
    let (authority, path_raw) = match no_query.find('/') {
        Some(idx) => (&no_query[..idx], &no_query[idx..]),
        None => (no_query, ""),
    };
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
    let host = if host_port.starts_with('[') {
        host_port
            .split(']')
            .next()
            .unwrap_or("")
            .trim_start_matches('[')
    } else {
        host_port.split(':').next().unwrap_or("")
    };
    if host.is_empty() {
        return Err("embedding baseUrl missing host");
    }
    let mut path = path_raw.trim_end_matches('/');
    if let Some(stripped) = path.strip_suffix("/chat/completions") {
        path = stripped;
    } else if let Some(stripped) = path.strip_suffix("/embeddings") {
        path = stripped;
    }
    path = path.trim_end_matches('/');
    Ok(format!("{scheme}{host_port}{path}/embeddings"))
}

pub(crate) struct ParsedEmbeddings {
    pub model: String,
    pub input: Value,
    pub dimensions: Option<u64>,
    pub encoding_format: Option<String>,
    pub user: Option<String>,
}

pub(crate) fn parse_embeddings_body(val: &Value) -> Option<ParsedEmbeddings> {
    let obj = val.as_object()?;
    if obj
        .keys()
        .any(|k| !ALLOWED_EMBEDDING_FIELDS.contains(&k.as_str()))
    {
        return None;
    }
    let model = obj.get("model")?.as_str()?.trim();
    if model.is_empty() {
        return None;
    }
    let input = obj.get("input")?;
    if !is_valid_embeddings_input(input) {
        return None;
    }
    let dimensions = match obj.get("dimensions") {
        None => None,
        Some(v) => {
            let n = v.as_u64()?;
            if !(1..=MAX_DIMENSIONS).contains(&n) {
                return None;
            }
            Some(n)
        }
    };
    let encoding_format = match obj.get("encoding_format") {
        None => None,
        Some(v) => {
            let s = v.as_str()?;
            if s != "float" && s != "base64" {
                return None;
            }
            Some(s.to_owned())
        }
    };
    let user = match obj.get("user") {
        None => None,
        Some(v) => {
            let s = v.as_str()?;
            if s.is_empty() || s.chars().count() > MAX_USER_CHARS {
                return None;
            }
            Some(s.to_owned())
        }
    };
    Some(ParsedEmbeddings {
        model: model.to_owned(),
        input: input.clone(),
        dimensions,
        encoding_format,
        user,
    })
}

fn is_valid_embeddings_input(v: &Value) -> bool {
    match v {
        Value::String(s) => !s.is_empty() && s.chars().count() <= MAX_INPUT_CHARS,
        Value::Array(arr) if !arr.is_empty() => {
            if arr.iter().all(Value::is_string) {
                return arr.len() <= MAX_INPUTS
                    && arr.iter().all(|item| {
                        item.as_str()
                            .is_some_and(|s| !s.is_empty() && s.chars().count() <= MAX_INPUT_CHARS)
                    });
            }
            if arr.iter().all(|x| x.as_u64().is_some()) {
                return arr.len() <= MAX_TOKENS;
            }
            arr.len() <= MAX_INPUTS
                && arr.iter().all(|row| {
                    row.as_array().is_some_and(|r| {
                        !r.is_empty()
                            && r.len() <= MAX_TOKENS
                            && r.iter().all(|x| x.as_u64().is_some())
                    })
                })
        }
        _ => false,
    }
}

pub(crate) fn resolve_embedding_target<'a>(
    config: &'a EndpointConfig,
    requested: &str,
) -> Result<(&'a EndpointProvider, String), u16> {
    if requested.starts_with("combo/") {
        return Err(404);
    }
    let Some((provider_id, model_raw)) = requested.split_once('/') else {
        return Err(404);
    };
    let model_id = model_raw.trim();
    if provider_id.is_empty() || model_id.is_empty() {
        return Err(404);
    }
    let Some(provider) = config.providers.get(provider_id) else {
        return Err(404);
    };
    if provider.disabled || !provider.embedding_models.iter().any(|m| m == model_id) {
        return Err(404);
    }
    if provider.adapter != ProviderAdapterKind::OpenAiChat
        || matches!(
            provider.auth_kind,
            ProviderAuthKind::OAuth | ProviderAuthKind::Forward
        )
    {
        return Err(400);
    }
    Ok((provider, model_id.to_owned()))
}

pub(crate) fn extract_embeddings_usage(payload: &Value) -> Option<UsageTotals> {
    let usage = payload.get("usage")?.as_object()?;
    let prompt = usage.get("prompt_tokens")?.as_u64()?;
    let total = usage.get("total_tokens")?.as_u64()?;
    Some(UsageTotals::from_counts(prompt, 0, Some(total)))
}
