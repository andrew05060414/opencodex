//! Stream polling, bounded byte-safe SSE framing, UTF-8 truncation, HMAC owner derivation,
//! token estimation, and workflow send tracking helpers shared by Phase 14e endpoints.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

use bytes::Bytes;
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::attestation::hmac_sha256;
use crate::endpoints::types::{Clock, UpstreamBody, UpstreamStreamItem};
use crate::secret::{SecretString, redact_text};

pub(crate) const MAX_SSE_FRAME_BYTES: usize = 1024 * 1024;
pub(crate) const MAX_SSE_OUTPUT_BYTES: usize = 64 * 1024 * 1024;

/// Byte-level bounded SSE frame buffer that never corrupts UTF-8 split across TCP chunks
/// and always splits on the earliest delimiter (`\r\n\r\n`, `\n\n`, or `\r\r`).
pub(crate) struct BoundedSseByteBuffer {
    buf: Vec<u8>,
    max_frame_bytes: usize,
}

impl BoundedSseByteBuffer {
    pub(crate) fn new(max_frame_bytes: usize) -> Self {
        Self {
            buf: Vec::new(),
            max_frame_bytes,
        }
    }

    pub(crate) fn push(&mut self, chunk: &[u8]) -> Result<(), ()> {
        if self.buf.len().saturating_add(chunk.len()) > self.max_frame_bytes {
            return Err(());
        }
        self.buf.extend_from_slice(chunk);
        Ok(())
    }

    pub(crate) fn next_frame(&mut self) -> Option<String> {
        let (idx, delim_len) = find_earliest_sse_delimiter(&self.buf)?;
        let frame_bytes = self.buf[..idx].to_vec();
        self.buf.drain(..idx + delim_len);
        Some(String::from_utf8_lossy(&frame_bytes).into_owned())
    }

    pub(crate) fn take_tail(&mut self) -> Option<String> {
        if self.buf.is_empty() {
            return None;
        }
        let tail = std::mem::take(&mut self.buf);
        Some(String::from_utf8_lossy(&tail).into_owned())
    }
}

fn find_earliest_sse_delimiter(bytes: &[u8]) -> Option<(usize, usize)> {
    let mut best: Option<(usize, usize)> = None;
    for i in 0..bytes.len() {
        let delim = if bytes[i..].starts_with(b"\r\n\r\n") {
            Some((i, 4))
        } else if bytes[i..].starts_with(b"\n\n") || bytes[i..].starts_with(b"\r\r") {
            Some((i, 2))
        } else {
            None
        };
        if let Some(hit) = delim {
            best = Some(hit);
            break;
        }
    }
    best
}

pub(crate) fn fill_csprng_salt() -> [u8; 16] {
    let mut salt = [0u8; 16];
    getrandom::fill(&mut salt).expect("OS CSPRNG unavailable for HMAC salt");
    salt
}

pub(crate) enum StreamPoll {
    Chunk(Bytes),
    Eof,
    Cancelled,
    Stalled,
    Error(String),
}

pub(crate) fn into_stream(body: UpstreamBody) -> mpsc::Receiver<UpstreamStreamItem> {
    match body {
        UpstreamBody::Stream(rx) => rx,
        UpstreamBody::Buffered(b) => {
            let (tx, rx) = mpsc::channel(2);
            let _ = tx.try_send(UpstreamStreamItem::Chunk(b));
            rx
        }
    }
}

pub(crate) async fn read_next_with_cancel_and_stall(
    rx: &mut mpsc::Receiver<UpstreamStreamItem>,
    cancel: &CancellationToken,
    stall_timeout: Option<Duration>,
) -> StreamPoll {
    let mut remaining = stall_timeout;
    loop {
        if cancel.is_cancelled() {
            return StreamPoll::Cancelled;
        }
        let item = match remaining {
            Some(Duration::ZERO) => return StreamPoll::Stalled,
            Some(limit) => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return StreamPoll::Cancelled,
                    res = tokio::time::timeout(limit, rx.recv()) => match res {
                        Ok(opt) => opt,
                        Err(_) => return StreamPoll::Stalled,
                    }
                }
            }
            None => {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return StreamPoll::Cancelled,
                    opt = rx.recv() => opt,
                }
            }
        };
        match item {
            None => return StreamPoll::Eof,
            Some(UpstreamStreamItem::Chunk(c)) => return StreamPoll::Chunk(c),
            Some(UpstreamStreamItem::Error(e)) => return StreamPoll::Error(e),
            Some(UpstreamStreamItem::Delay(d)) => {
                if let Some(lim) = remaining {
                    if d >= lim {
                        return StreamPoll::Stalled;
                    }
                    remaining = Some(lim.saturating_sub(d));
                }
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return StreamPoll::Cancelled,
                    _ = tokio::time::sleep(d) => {}
                }
            }
        }
    }
}

pub(crate) async fn collect_bounded_bytes(
    body: UpstreamBody,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Bytes, CollectFail> {
    match body {
        UpstreamBody::Buffered(b) => {
            if cancel.is_cancelled() {
                Err(CollectFail::Cancelled)
            } else if b.len() > max_bytes {
                Err(CollectFail::Other("response exceeded size cap".to_owned()))
            } else {
                Ok(b)
            }
        }
        UpstreamBody::Stream(mut rx) => {
            let mut out = Vec::new();
            loop {
                match read_next_with_cancel_and_stall(&mut rx, cancel, None).await {
                    StreamPoll::Chunk(c) => {
                        if out.len().saturating_add(c.len()) > max_bytes {
                            return Err(CollectFail::Other(
                                "response exceeded size cap".to_owned(),
                            ));
                        }
                        out.extend_from_slice(&c);
                    }
                    StreamPoll::Eof => return Ok(Bytes::from(out)),
                    StreamPoll::Cancelled => return Err(CollectFail::Cancelled),
                    StreamPoll::Stalled => {
                        return Err(CollectFail::Other("upstream stalled".to_owned()));
                    }
                    StreamPoll::Error(e) => return Err(CollectFail::Other(e)),
                }
            }
        }
    }
}

pub(crate) enum CollectFail {
    Cancelled,
    Other(String),
}

pub(crate) fn elapsed_ms(start_ms: i64, clock: &dyn Clock) -> u64 {
    clock.now_ms().saturating_sub(start_ms).max(0) as u64
}

pub fn ephemeral_tag(salt: &[u8; 16], value: &str) -> String {
    let mac = hmac_sha256(salt, value.as_bytes());
    format!("{:02x}{:02x}{:02x}{:02x}", mac[0], mac[1], mac[2], mac[3])
}

pub fn derive_owner_key(
    salt: &[u8; 16],
    api_key: Option<&SecretString>,
    is_loopback: bool,
) -> Option<String> {
    if let Some(key) = api_key.and_then(SecretString::trim_non_empty) {
        let mac = hmac_sha256(salt, key.as_bytes());
        let mut hex = String::with_capacity(64);
        for b in mac {
            hex.push_str(&format!("{b:02x}"));
        }
        return Some(format!("key:{hex}"));
    }
    is_loopback.then(|| "loopback".to_owned())
}

pub fn truncate_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    input[..end].to_owned()
}

pub fn sanitize_retry_after(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let secs = trimmed.parse::<u64>().ok()?;
    Some(secs.min(3600).to_string())
}

pub fn safe_error_message(raw: &str) -> String {
    redact_text(raw)
}

pub fn estimate_tokens_local(value: &Value) -> u64 {
    let mut chars_cjk = 0usize;
    let mut chars_latin = 0usize;
    let mut image_tokens = 0u64;
    walk_token_estimate(value, &mut chars_cjk, &mut chars_latin, &mut image_tokens);
    let cjk_toks = ((chars_cjk as f64) / 1.5).ceil() as u64;
    let latin_toks = ((chars_latin as f64) / 3.5).ceil() as u64;
    cjk_toks
        .saturating_add(latin_toks)
        .saturating_add(image_tokens)
        .max(1)
}

fn walk_token_estimate(v: &Value, cjk: &mut usize, latin: &mut usize, img: &mut u64) {
    match v {
        Value::String(s) => {
            if s.len() > 256
                && s.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
                })
            {
                let decoded_bytes = (s.len() * 3) / 4;
                *img = img.saturating_add(((decoded_bytes as u64) / 750).max(1));
                return;
            }
            for ch in s.chars() {
                if ('\u{3000}'..='\u{9FFF}').contains(&ch)
                    || ('\u{AC00}'..='\u{D7AF}').contains(&ch)
                {
                    *cjk += 1;
                } else {
                    *latin += 1;
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                walk_token_estimate(item, cjk, latin, img);
            }
        }
        Value::Object(map) => {
            for (k, val) in map {
                if k == "data"
                    && let Some(b64) = val.as_str()
                    && b64.len() >= 16
                {
                    let decoded_bytes = (b64.len() * 3) / 4;
                    *img = img.saturating_add(((decoded_bytes as u64) / 750).max(1));
                    continue;
                }
                walk_token_estimate(val, cjk, latin, img);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[derive(Debug, Default)]
pub struct WorkflowSendTracker {
    counts: Mutex<HashMap<String, u32>>,
}

impl WorkflowSendTracker {
    pub fn try_consume(&self, key: &str, max_sends: Option<u32>) -> Result<u32, u32> {
        let mut map = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        let current = map.get(key).copied().unwrap_or(0);
        if let Some(limit) = max_sends
            && current >= limit
        {
            return Err(current);
        }
        let next = current.saturating_add(1);
        map.insert(key.to_owned(), next);
        Ok(next)
    }

    pub fn count(&self, key: &str) -> u32 {
        self.counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .copied()
            .unwrap_or(0)
    }
}
