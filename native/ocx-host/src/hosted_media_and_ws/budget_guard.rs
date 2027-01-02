//! Hosted media spend guard, injectable transport + bounded streaming reader,
//! and `hosted_media_active` engine blocker tracker (`P15-45`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::secret::{SecretString, redact_url_userinfo};

pub use super::media_endpoints::{
    CanonicalEndpoint, CompatibleHostAllowlist, ImageFormat, MediaError, MediaVendor, SpendError,
    VideoFormat, reject_redirect, validate_google_operation_name,
    validate_public_https_download_url, validate_video_job_id,
};
use super::ws_destination::BoxFuture;

pub const DEFAULT_MAX_IMAGE_ARTIFACT_BYTES: usize = 50 * 1024 * 1024;
pub const DEFAULT_MAX_VIDEO_ARTIFACT_BYTES: usize = 200 * 1024 * 1024;
pub const DEFAULT_MAX_METADATA_JSON_BYTES: usize = 1024 * 1024;
pub const HOSTED_MEDIA_ACTIVE_BLOCKER_ID: &str = "hosted_media_active";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaHttpMethod {
    Get,
    Post,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaStreamError {
    Disconnected(String),
    Timeout,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaTransportError {
    PreSendConnect(String),
    UncertainAfterSend(String),
    Cancelled,
    Protocol(String),
}

#[derive(Clone)]
pub struct MediaHttpRequest {
    pub vendor: MediaVendor,
    pub method: MediaHttpMethod,
    pub url: String,
    pub host: String,
    pub bearer: Option<SecretString>,
    pub api_key_header: Option<(String, SecretString)>,
    pub headers: BTreeMap<String, String>,
    pub body: Option<Vec<u8>>,
    pub timeout: Duration,
}

impl fmt::Debug for MediaHttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaHttpRequest")
            .field("vendor", &self.vendor)
            .field("method", &self.method)
            .field("url", &redact_url_userinfo(&self.url))
            .field("host", &self.host)
            .field("bearer", &self.bearer)
            .field(
                "api_key_header",
                &self.api_key_header.as_ref().map(|(k, v)| (k, v)),
            )
            .field("body_len", &self.body.as_ref().map(Vec::len))
            .field("timeout", &self.timeout)
            .finish()
    }
}

#[derive(Debug, Clone)]
pub struct MediaHttpResponseMeta {
    pub status: u16,
    pub content_type: Option<String>,
    pub content_length: Option<u64>,
    pub headers: BTreeMap<String, String>,
}

pub trait MediaByteStream: Send {
    fn next_chunk<'a>(&'a mut self) -> BoxFuture<'a, Result<Option<Bytes>, MediaStreamError>>;
    fn abort(&mut self);
}

pub type MediaTransportResponse = (MediaHttpResponseMeta, Box<dyn MediaByteStream>);

pub trait MediaTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        request: MediaHttpRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<MediaTransportResponse, MediaTransportError>>;
}

pub async fn read_bounded_stream(
    meta: &MediaHttpResponseMeta,
    mut stream: Box<dyn MediaByteStream>,
    max_bytes: usize,
    cancel: &CancellationToken,
) -> Result<Vec<u8>, MediaError> {
    if max_bytes == 0 {
        stream.abort();
        return Err(MediaError::SpendDenied(SpendError::ZeroCapRefused));
    }
    if let Some(declared) = meta.content_length
        && declared > max_bytes as u64
    {
        stream.abort();
        return Err(MediaError::ArtifactTooLarge {
            limit: max_bytes,
            observed: usize::try_from(declared).unwrap_or(usize::MAX),
        });
    }

    let initial_cap = meta
        .content_length
        .and_then(|n| usize::try_from(n).ok())
        .map(|n| n.min(max_bytes).min(64 * 1024))
        .unwrap_or(0);
    let mut out = Vec::with_capacity(initial_cap);

    loop {
        let next = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                stream.abort();
                return Err(MediaError::Cancelled);
            }
            chunk = stream.next_chunk() => chunk,
        };
        match next {
            Ok(Some(chunk)) => {
                let new_len = out.len().saturating_add(chunk.len());
                if new_len > max_bytes {
                    stream.abort();
                    return Err(MediaError::ArtifactTooLarge {
                        limit: max_bytes,
                        observed: new_len,
                    });
                }
                out.extend_from_slice(&chunk);
            }
            Ok(None) => return Ok(out),
            Err(MediaStreamError::Cancelled) => {
                stream.abort();
                return Err(MediaError::Cancelled);
            }
            Err(MediaStreamError::Timeout) => {
                stream.abort();
                return Err(MediaError::PollTimeout);
            }
            Err(MediaStreamError::Disconnected(msg)) => {
                stream.abort();
                return Err(MediaError::InvalidResponse(msg));
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpendRequest {
    pub request_id: String,
    pub vendor: MediaVendor,
    pub operation: &'static str,
    pub estimated_microdollars: u64,
    pub max_artifact_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SpendToken(pub u64);

pub trait SpendGuard: Send + Sync {
    fn reserve(&self, request: &SpendRequest) -> Result<SpendToken, SpendError>;
    fn commit(&self, token: SpendToken, actual_microdollars: u64);
    fn hold_uncertain(&self, token: SpendToken);
    fn release_unspent(&self, token: SpendToken);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SpendSnapshot {
    pub cap_microdollars: u64,
    pub committed_microdollars: u64,
    pub reserved_microdollars: u64,
    pub uncertain_microdollars: u64,
}

struct LedgerState {
    cap_microdollars: u64,
    committed_microdollars: u64,
    uncertain_microdollars: u64,
    reserved: HashMap<u64, u64>,
}

pub struct InMemorySpendGuard {
    state: Mutex<LedgerState>,
    next_token: AtomicU64,
}

impl InMemorySpendGuard {
    pub fn new(cap_microdollars: u64) -> Self {
        Self {
            state: Mutex::new(LedgerState {
                cap_microdollars,
                committed_microdollars: 0,
                uncertain_microdollars: 0,
                reserved: HashMap::new(),
            }),
            next_token: AtomicU64::new(1),
        }
    }

    pub fn snapshot(&self) -> SpendSnapshot {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        SpendSnapshot {
            cap_microdollars: state.cap_microdollars,
            committed_microdollars: state.committed_microdollars,
            reserved_microdollars: state.reserved.values().copied().sum(),
            uncertain_microdollars: state.uncertain_microdollars,
        }
    }
}

impl SpendGuard for InMemorySpendGuard {
    fn reserve(&self, request: &SpendRequest) -> Result<SpendToken, SpendError> {
        if request.max_artifact_bytes == 0 {
            return Err(SpendError::ZeroCapRefused);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let reserved_total: u64 = state.reserved.values().copied().sum();
        let used = state
            .committed_microdollars
            .saturating_add(state.uncertain_microdollars)
            .saturating_add(reserved_total);
        let available = state.cap_microdollars.saturating_sub(used);
        if request.estimated_microdollars > available {
            return Err(SpendError::BudgetExceeded {
                requested_microdollars: request.estimated_microdollars,
                available_microdollars: available,
            });
        }
        let id = self.next_token.fetch_add(1, Ordering::Relaxed);
        state.reserved.insert(id, request.estimated_microdollars);
        Ok(SpendToken(id))
    }

    fn commit(&self, token: SpendToken, actual_microdollars: u64) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.reserved.remove(&token.0).is_some() {
            state.committed_microdollars = state
                .committed_microdollars
                .saturating_add(actual_microdollars);
        }
    }

    fn hold_uncertain(&self, token: SpendToken) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(amount) = state.reserved.remove(&token.0) {
            state.uncertain_microdollars = state.uncertain_microdollars.saturating_add(amount);
        }
    }

    fn release_unspent(&self, token: SpendToken) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.reserved.remove(&token.0);
    }
}

pub struct SpendReservation {
    guard: Arc<dyn SpendGuard>,
    token: Option<SpendToken>,
    dispatched: bool,
}

impl SpendReservation {
    pub fn acquire(guard: Arc<dyn SpendGuard>, request: &SpendRequest) -> Result<Self, MediaError> {
        let token = guard.reserve(request).map_err(MediaError::SpendDenied)?;
        Ok(Self {
            guard,
            token: Some(token),
            dispatched: false,
        })
    }

    pub fn mark_dispatched(&mut self) {
        self.dispatched = true;
    }

    pub fn commit(mut self, actual_microdollars: u64) {
        if let Some(token) = self.token.take() {
            self.guard.commit(token, actual_microdollars);
        }
    }

    pub fn mark_uncertain(mut self) {
        if let Some(token) = self.token.take() {
            self.guard.hold_uncertain(token);
        }
    }

    pub fn release_pre_send(mut self) {
        if let Some(token) = self.token.take() {
            self.guard.release_unspent(token);
        }
    }
}

impl Drop for SpendReservation {
    fn drop(&mut self) {
        if let Some(token) = self.token.take() {
            if self.dispatched {
                self.guard.hold_uncertain(token);
            } else {
                self.guard.release_unspent(token);
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedMediaEngineBlocker {
    pub kind: String,
    pub id: String,
    pub message: String,
}

pub struct HostedMediaBlockerTracker {
    active_jobs: Arc<AtomicUsize>,
    cutover_enabled: AtomicBool,
}

impl Default for HostedMediaBlockerTracker {
    fn default() -> Self {
        Self::new(false)
    }
}

impl HostedMediaBlockerTracker {
    pub fn new(cutover_enabled: bool) -> Self {
        Self {
            active_jobs: Arc::new(AtomicUsize::new(0)),
            cutover_enabled: AtomicBool::new(cutover_enabled),
        }
    }

    pub fn active_jobs(&self) -> usize {
        self.active_jobs.load(Ordering::Acquire)
    }

    pub fn cutover_enabled(&self) -> bool {
        self.cutover_enabled.load(Ordering::Acquire)
    }

    pub fn enter_job(&self) -> HostedMediaJobGuard {
        self.active_jobs.fetch_add(1, Ordering::AcqRel);
        HostedMediaJobGuard {
            active_jobs: Arc::clone(&self.active_jobs),
        }
    }

    pub fn is_blocked(&self) -> bool {
        !self.cutover_enabled() || self.active_jobs() > 0
    }

    pub fn engine_blockers(&self) -> Vec<HostedMediaEngineBlocker> {
        let active = self.active_jobs();
        if !self.cutover_enabled() {
            return vec![HostedMediaEngineBlocker {
                kind: "provider".to_owned(),
                id: HOSTED_MEDIA_ACTIVE_BLOCKER_ID.to_owned(),
                message: "Hosted media remains gated behind the TypeScript engine until cutover."
                    .to_owned(),
            }];
        }
        if active > 0 {
            return vec![HostedMediaEngineBlocker {
                kind: "provider".to_owned(),
                id: HOSTED_MEDIA_ACTIVE_BLOCKER_ID.to_owned(),
                message: format!(
                    "Hosted media has {active} active job(s); engine changes are blocked."
                ),
            }];
        }
        Vec::new()
    }
}

pub struct HostedMediaJobGuard {
    active_jobs: Arc<AtomicUsize>,
}

impl Drop for HostedMediaJobGuard {
    fn drop(&mut self) {
        self.active_jobs.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn sniff_image_format(bytes: &[u8]) -> Option<ImageFormat> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some(ImageFormat::Png);
    }
    if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        return Some(ImageFormat::Jpeg);
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(ImageFormat::Webp);
    }
    if bytes.starts_with(b"GIF8") {
        return Some(ImageFormat::Gif);
    }
    None
}

pub fn sniff_video_format(bytes: &[u8]) -> Option<VideoFormat> {
    if bytes.len() < 12 {
        return None;
    }
    if &bytes[4..8] == b"ftyp" {
        return Some(VideoFormat::Mp4);
    }
    if bytes.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        return Some(VideoFormat::Webm);
    }
    None
}

pub fn decode_strict_base64(input: &str, max_decoded_bytes: usize) -> Result<Vec<u8>, MediaError> {
    let mut non_ws_len = 0usize;
    let mut last_two = [0u8; 2];
    for b in input.bytes() {
        if !b.is_ascii_whitespace() {
            last_two[0] = last_two[1];
            last_two[1] = b;
            non_ws_len += 1;
        }
    }
    if non_ws_len == 0 || !non_ws_len.is_multiple_of(4) {
        return Err(MediaError::InvalidArtifactFormat(
            "base64 payload is empty or misaligned".to_owned(),
        ));
    }
    let padding = match last_two {
        [b'=', b'='] => 2,
        [_, b'='] => 1,
        _ => 0,
    };
    let decoded_len = (non_ws_len / 4) * 3 - padding;
    if decoded_len == 0 {
        return Err(MediaError::InvalidArtifactFormat(
            "base64 payload decoded to 0 bytes".to_owned(),
        ));
    }
    if decoded_len > max_decoded_bytes {
        return Err(MediaError::ArtifactTooLarge {
            limit: max_decoded_bytes,
            observed: decoded_len,
        });
    }

    let decode_char = |b: u8| -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };

    let mut out = Vec::with_capacity(decoded_len);
    let total_chunks = non_ws_len / 4;
    let mut iter = input.bytes().filter(|b| !b.is_ascii_whitespace());
    for idx in 0..total_chunks {
        let is_last = idx + 1 == total_chunks;
        let c0 = iter.next().unwrap_or(0);
        let c1 = iter.next().unwrap_or(0);
        let c2 = iter.next().unwrap_or(0);
        let c3 = iter.next().unwrap_or(0);
        let a = decode_char(c0)
            .ok_or_else(|| MediaError::InvalidArtifactFormat("invalid base64 byte".to_owned()))?;
        let b = decode_char(c1)
            .ok_or_else(|| MediaError::InvalidArtifactFormat("invalid base64 byte".to_owned()))?;
        if c2 == b'=' {
            if !is_last || c3 != b'=' || (b & 0x0f) != 0 {
                return Err(MediaError::InvalidArtifactFormat(
                    "non-canonical base64 padding".to_owned(),
                ));
            }
            out.push((a << 2) | (b >> 4));
            continue;
        }
        let c = decode_char(c2)
            .ok_or_else(|| MediaError::InvalidArtifactFormat("invalid base64 byte".to_owned()))?;
        if c3 == b'=' {
            if !is_last || (c & 0x03) != 0 {
                return Err(MediaError::InvalidArtifactFormat(
                    "non-canonical base64 padding".to_owned(),
                ));
            }
            out.push((a << 2) | (b >> 4));
            out.push((b << 4) | (c >> 2));
            continue;
        }
        let d = decode_char(c3)
            .ok_or_else(|| MediaError::InvalidArtifactFormat("invalid base64 byte".to_owned()))?;
        out.push((a << 2) | (b >> 4));
        out.push((b << 4) | (c >> 2));
        out.push((c << 6) | d);
    }
    Ok(out)
}
