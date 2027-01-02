//! Typestate pre-send vs post-send WebSocket HTTP fallback boundary (`P15-39`).
//!
//! Only `WsExchangePreSend` can authorize a fallback to HTTP SSE. Once a create
//! frame enters `send_frame`, any uncertain write, mid-stream disconnect, or
//! timeout transitions irreversibly to fail-closed (`0` HTTP fallback retries).

use std::fmt;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::secret::redact_text;

use super::ws_account_binding::{
    BoxFuture, WsAccountSessionPool, WsBindingError, WsBindingRequest, WsDialError, WsInboundFrame,
    WsRecvError, WsSendError, WsSessionLease,
};

pub const MAX_CREATE_FRAME_BYTES: usize = 16 * 1024 * 1024;
pub const CREATE_FRAME_MARGIN_BYTES: usize = 64 * 1024;
pub const DEFAULT_CREATE_FRAME_LIMIT_BYTES: usize =
    MAX_CREATE_FRAME_BYTES - CREATE_FRAME_MARGIN_BYTES;
pub const MAX_CLIENT_SSE_FRAME_BYTES: usize = 8 * 1024 * 1024;

/// Matches `codexWsFrameExceedsMessageLimit` (`src/server/responses/codex-ws-wire.ts`):
/// advertised 101 limits are inclusive (`> advertised`); the default fallback limit
/// is exclusive (`>= DEFAULT_CREATE_FRAME_LIMIT_BYTES`).
pub fn frame_exceeds_send_limit(frame_utf8: &str, advertised_limit: Option<usize>) -> bool {
    let bytes = frame_utf8.len();
    match advertised_limit {
        Some(limit) => bytes > limit,
        None => bytes >= DEFAULT_CREATE_FRAME_LIMIT_BYTES,
    }
}

pub fn inbound_frame_exceeds_limit(frame_utf8: &str, max_inbound_bytes: usize) -> bool {
    frame_utf8.len() > max_inbound_bytes
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreSendFallbackReason {
    UpgradeTimeout,
    UpgradeRefused { status: u16 },
    PreOpenSocketError,
    FrameTooLarge,
    ProxyPolicy,
    ProvablyUnsentWrite,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WsFailureStage {
    NoUpstreamFrame,
    NoResponseEvent,
    AfterResponseStarted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsFallbackError {
    Cancelled,
    AccountInvalidated,
    LocalAdmissionRefused(String),
    UnsupportedDestination(String),
    InvalidIdentity(String),
    PostSendUncertain {
        stage: WsFailureStage,
        detail: String,
    },
    PostSendDisconnect {
        stage: WsFailureStage,
        close_code: Option<u16>,
        detail: String,
    },
    PostSendTimeout {
        stage: WsFailureStage,
    },
    InboundFrameTooLarge {
        bytes: usize,
        limit: usize,
    },
    DuplicateCompletedResponseId {
        response_id: String,
    },
    HttpFallbackFailed(String),
}

impl WsFallbackError {
    /// Post-send errors are strictly non-replayable (0 HTTP fallback retries).
    pub fn allows_http_fallback(&self) -> bool {
        false
    }

    pub fn is_non_replayable(&self) -> bool {
        matches!(
            self,
            Self::PostSendUncertain { .. }
                | Self::PostSendDisconnect { .. }
                | Self::PostSendTimeout { .. }
                | Self::InboundFrameTooLarge { .. }
                | Self::DuplicateCompletedResponseId { .. }
        )
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::Cancelled => 499,
            Self::AccountInvalidated => 401,
            Self::LocalAdmissionRefused(_)
            | Self::UnsupportedDestination(_)
            | Self::InvalidIdentity(_) => 400,
            Self::PostSendTimeout { .. } => 504,
            Self::PostSendUncertain { .. }
            | Self::PostSendDisconnect { .. }
            | Self::InboundFrameTooLarge { .. }
            | Self::DuplicateCompletedResponseId { .. }
            | Self::HttpFallbackFailed(_) => 502,
        }
    }
}

impl fmt::Display for WsFallbackError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = match self {
            Self::Cancelled => "websocket exchange cancelled".to_owned(),
            Self::AccountInvalidated => "websocket account binding invalidated".to_owned(),
            Self::LocalAdmissionRefused(msg) => format!("local admission refused: {msg}"),
            Self::UnsupportedDestination(msg) => format!("unsupported destination: {msg}"),
            Self::InvalidIdentity(msg) => format!("invalid identity: {msg}"),
            Self::PostSendUncertain { stage, detail } => {
                format!("post-send write uncertain ({stage:?}): {detail}")
            }
            Self::PostSendDisconnect {
                stage,
                close_code,
                detail,
            } => format!("post-send disconnect ({stage:?}, close={close_code:?}): {detail}"),
            Self::PostSendTimeout { stage } => format!("post-send timeout ({stage:?})"),
            Self::InboundFrameTooLarge { bytes, limit } => {
                format!("inbound websocket frame {bytes}B exceeds {limit}B limit")
            }
            Self::DuplicateCompletedResponseId { response_id } => {
                format!("reused websocket replayed already completed response id '{response_id}'")
            }
            Self::HttpFallbackFailed(msg) => format!("http fallback failed: {msg}"),
        };
        f.write_str(&redact_text(&raw))
    }
}

impl std::error::Error for WsFallbackError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsRelayedEvent {
    pub event_type: String,
    pub payload_json: String,
    pub response_id: Option<String>,
    pub terminal: bool,
    pub completed: bool,
}

pub enum PreSendOutcome {
    FallbackToHttp(PreSendFallbackReason),
    FailClosed(WsFallbackError),
}

/// Linear-phase exchange BEFORE any request bytes are sent.
/// Only this type can produce `PreSendOutcome::FallbackToHttp`.
pub struct WsExchangePreSend {
    lease: WsSessionLease,
    cancel: CancellationToken,
    max_inbound_bytes: usize,
}

impl WsExchangePreSend {
    pub fn new(lease: WsSessionLease, cancel: CancellationToken, max_inbound_bytes: usize) -> Self {
        Self {
            lease,
            cancel,
            max_inbound_bytes,
        }
    }

    pub async fn send_create<F>(
        self,
        frame_utf8: &str,
        pre_dispatch_check: F,
    ) -> Result<WsExchangePostSend, PreSendOutcome>
    where
        F: FnOnce() -> Result<(), String>,
    {
        if self.cancel.is_cancelled() {
            self.lease.dispose();
            return Err(PreSendOutcome::FailClosed(WsFallbackError::Cancelled));
        }
        if self.lease.cancel_token().is_cancelled() {
            self.lease.dispose();
            return Err(PreSendOutcome::FailClosed(
                WsFallbackError::AccountInvalidated,
            ));
        }
        let advertised = self.lease.handle().advertised_message_limit();
        if frame_exceeds_send_limit(frame_utf8, advertised) {
            self.lease.dispose();
            return Err(PreSendOutcome::FallbackToHttp(
                PreSendFallbackReason::FrameTooLarge,
            ));
        }
        if let Err(reason) = pre_dispatch_check() {
            self.lease.dispose();
            return Err(PreSendOutcome::FailClosed(
                WsFallbackError::LocalAdmissionRefused(reason),
            ));
        }

        let send_result = tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {
                self.lease.dispose();
                return Err(PreSendOutcome::FailClosed(WsFallbackError::Cancelled));
            }
            _ = self.lease.cancel_token().cancelled() => {
                self.lease.dispose();
                return Err(PreSendOutcome::FailClosed(WsFallbackError::AccountInvalidated));
            }
            res = self.lease.handle().send_frame(frame_utf8) => res,
        };

        match send_result {
            Ok(()) => Ok(WsExchangePostSend {
                lease: Some(self.lease),
                cancel: self.cancel,
                max_inbound_bytes: self.max_inbound_bytes,
                upstream_frames: 0,
                relayed_events: 0,
                terminal: false,
                completed_response_id: None,
            }),
            Err(WsSendError::ProvablyUnsent(_)) => {
                self.lease.dispose();
                Err(PreSendOutcome::FallbackToHttp(
                    PreSendFallbackReason::ProvablyUnsentWrite,
                ))
            }
            Err(WsSendError::UncertainWrite(detail)) => {
                self.lease.dispose();
                Err(PreSendOutcome::FailClosed(
                    WsFallbackError::PostSendUncertain {
                        stage: WsFailureStage::NoUpstreamFrame,
                        detail,
                    },
                ))
            }
        }
    }
}

/// Linear-phase exchange AFTER request bytes have been sent.
/// Intentionally has no fallback path: every failure is fail-closed with 0 retries.
pub struct WsExchangePostSend {
    lease: Option<WsSessionLease>,
    cancel: CancellationToken,
    max_inbound_bytes: usize,
    upstream_frames: usize,
    relayed_events: usize,
    terminal: bool,
    completed_response_id: Option<String>,
}

impl WsExchangePostSend {
    fn failure_stage(&self) -> WsFailureStage {
        if self.relayed_events > 0 {
            WsFailureStage::AfterResponseStarted
        } else if self.upstream_frames == 0 {
            WsFailureStage::NoUpstreamFrame
        } else {
            WsFailureStage::NoResponseEvent
        }
    }

    fn dispose_lease(&mut self) {
        if let Some(lease) = self.lease.take() {
            lease.dispose();
        }
    }

    pub async fn next_event(&mut self) -> Result<Option<WsRelayedEvent>, WsFallbackError> {
        if self.terminal {
            return Ok(None);
        }
        loop {
            let (handle, lease_cancel) = match self.lease.as_ref() {
                Some(lease) => (lease.handle().clone(), lease.cancel_token().clone()),
                None => return Ok(None),
            };
            let recv = tokio::select! {
                biased;
                _ = self.cancel.cancelled() => {
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::Cancelled);
                }
                _ = lease_cancel.cancelled() => {
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::AccountInvalidated);
                }
                frame = handle.recv_frame() => frame,
            };

            match recv {
                Ok(Some(WsInboundFrame::Pong)) => continue,
                Ok(Some(WsInboundFrame::Close { code, reason })) => {
                    let stage = self.failure_stage();
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::PostSendDisconnect {
                        stage,
                        close_code: code,
                        detail: reason,
                    });
                }
                Ok(None) => {
                    let stage = self.failure_stage();
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::PostSendDisconnect {
                        stage,
                        close_code: None,
                        detail: "closed before terminal Responses event".to_owned(),
                    });
                }
                Err(WsRecvError::Timeout) => {
                    let stage = self.failure_stage();
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::PostSendTimeout { stage });
                }
                Err(WsRecvError::Closed { code, reason }) => {
                    let stage = self.failure_stage();
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::PostSendDisconnect {
                        stage,
                        close_code: code,
                        detail: reason,
                    });
                }
                Err(WsRecvError::Transport(detail)) => {
                    let stage = self.failure_stage();
                    self.dispose_lease();
                    self.terminal = true;
                    return Err(WsFallbackError::PostSendDisconnect {
                        stage,
                        close_code: None,
                        detail,
                    });
                }
                Ok(Some(WsInboundFrame::Text(text))) => {
                    self.upstream_frames += 1;
                    if inbound_frame_exceeds_limit(&text, self.max_inbound_bytes) {
                        let bytes = text.len();
                        self.dispose_lease();
                        self.terminal = true;
                        return Err(WsFallbackError::InboundFrameTooLarge {
                            bytes,
                            limit: self.max_inbound_bytes,
                        });
                    }
                    let Some(event) = normalize_ws_event(&text) else {
                        continue;
                    };
                    let sse_bytes = "event: ".len()
                        + event.event_type.len()
                        + "\ndata: ".len()
                        + event.payload_json.len()
                        + "\n\n".len();
                    if sse_bytes > self.max_inbound_bytes {
                        self.dispose_lease();
                        self.terminal = true;
                        return Err(WsFallbackError::InboundFrameTooLarge {
                            bytes: sse_bytes,
                            limit: self.max_inbound_bytes,
                        });
                    }
                    if let (Some(rid), Some(lease)) = (&event.response_id, &self.lease)
                        && lease.has_completed_response(rid)
                    {
                        self.dispose_lease();
                        self.terminal = true;
                        return Err(WsFallbackError::DuplicateCompletedResponseId {
                            response_id: rid.clone(),
                        });
                    }
                    self.relayed_events += 1;
                    if event.terminal {
                        self.terminal = true;
                        if event.completed {
                            self.completed_response_id = event.response_id.clone();
                        }
                        self.finish_lease();
                    }
                    return Ok(Some(event));
                }
            }
        }
    }

    fn finish_lease(&mut self) {
        if let Some(lease) = self.lease.take() {
            if let Some(ref completed_id) = self.completed_response_id {
                lease.release_clean(Some(completed_id.clone()));
            } else {
                lease.dispose();
            }
        }
    }

    pub fn collect_all<'a>(
        &'a mut self,
    ) -> BoxFuture<'a, Result<Vec<WsRelayedEvent>, WsFallbackError>> {
        Box::pin(async move {
            let mut events = Vec::new();
            while let Some(ev) = self.next_event().await? {
                events.push(ev);
            }
            Ok(events)
        })
    }
}

fn normalize_ws_event(text: &str) -> Option<WsRelayedEvent> {
    let mut payload: Value = serde_json::from_str(text).ok()?;
    let obj = payload.as_object_mut()?;
    let raw_type = obj.get("type")?.as_str()?.to_owned();
    if raw_type.is_empty()
        || raw_type.len() > 128
        || raw_type.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return None;
    }
    let response_id = obj
        .get("response")
        .and_then(|r| r.get("id"))
        .and_then(Value::as_str)
        .or_else(|| obj.get("response_id").and_then(Value::as_str))
        .map(ToOwned::to_owned);

    let event_type = if raw_type == "response.done" {
        let status = obj
            .get("response")
            .and_then(|r| r.get("status"))
            .and_then(Value::as_str);
        match status {
            Some("completed") => "response.completed".to_owned(),
            Some("incomplete" | "cancelled") => "response.incomplete".to_owned(),
            _ => "response.failed".to_owned(),
        }
    } else {
        raw_type
    };
    obj.insert("type".to_owned(), Value::String(event_type.clone()));

    let terminal = matches!(
        event_type.as_str(),
        "response.completed" | "response.failed" | "response.incomplete" | "error"
    );
    let completed = event_type == "response.completed";
    let payload_json = serde_json::to_string(&payload).ok()?;

    Some(WsRelayedEvent {
        event_type,
        payload_json,
        response_id,
        terminal,
        completed,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WsExchangeOutcome<T> {
    ServedByWs {
        events: Vec<WsRelayedEvent>,
        reused_socket: bool,
    },
    ServedByHttpFallback {
        reason: PreSendFallbackReason,
        response: T,
    },
}

async fn run_http_fallback<T, FHttp>(
    reason: PreSendFallbackReason,
    cancel: &CancellationToken,
    http_fallback: FHttp,
) -> Result<WsExchangeOutcome<T>, WsFallbackError>
where
    FHttp: FnOnce(PreSendFallbackReason) -> BoxFuture<'static, Result<T, String>>,
{
    if cancel.is_cancelled() {
        return Err(WsFallbackError::Cancelled);
    }
    let response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(WsFallbackError::Cancelled),
        res = http_fallback(reason) => res.map_err(WsFallbackError::HttpFallbackFailed)?,
    };
    Ok(WsExchangeOutcome::ServedByHttpFallback { reason, response })
}

pub async fn execute_ws_with_strict_fallback<T, FCheck, FHttp>(
    pool: &WsAccountSessionPool,
    request: &WsBindingRequest,
    frame_utf8: &str,
    max_inbound_bytes: usize,
    cancel: CancellationToken,
    pre_dispatch_check: FCheck,
    http_fallback: FHttp,
) -> Result<WsExchangeOutcome<T>, WsFallbackError>
where
    FCheck: FnOnce() -> Result<(), String>,
    FHttp: FnOnce(PreSendFallbackReason) -> BoxFuture<'static, Result<T, String>>,
{
    let lease = match pool.acquire(request, cancel.clone()).await {
        Ok(lease) => lease,
        Err(WsBindingError::DialFailed(WsDialError::UpgradeTimeout)) => {
            return run_http_fallback(
                PreSendFallbackReason::UpgradeTimeout,
                &cancel,
                http_fallback,
            )
            .await;
        }
        Err(WsBindingError::DialFailed(WsDialError::UpgradeRefused { status })) => {
            return run_http_fallback(
                PreSendFallbackReason::UpgradeRefused { status },
                &cancel,
                http_fallback,
            )
            .await;
        }
        Err(WsBindingError::DialFailed(WsDialError::SocketError(_))) => {
            return run_http_fallback(
                PreSendFallbackReason::PreOpenSocketError,
                &cancel,
                http_fallback,
            )
            .await;
        }
        Err(WsBindingError::ProxyPolicyRequiresHttpFallback(_)) => {
            return run_http_fallback(PreSendFallbackReason::ProxyPolicy, &cancel, http_fallback)
                .await;
        }
        Err(WsBindingError::DialFailed(WsDialError::Cancelled) | WsBindingError::Cancelled) => {
            return Err(WsFallbackError::Cancelled);
        }
        Err(WsBindingError::StaleAuthEpoch { .. } | WsBindingError::AccountLoggedOut { .. }) => {
            return Err(WsFallbackError::AccountInvalidated);
        }
        Err(WsBindingError::UnsupportedDestination(msg)) => {
            return Err(WsFallbackError::UnsupportedDestination(msg));
        }
        Err(WsBindingError::InvalidIdentity(msg)) => {
            return Err(WsFallbackError::InvalidIdentity(msg));
        }
    };

    let reused_socket = lease.is_reused();
    let pre_send = WsExchangePreSend::new(lease, cancel.clone(), max_inbound_bytes);
    let mut post_send = match pre_send.send_create(frame_utf8, pre_dispatch_check).await {
        Ok(post) => post,
        Err(PreSendOutcome::FallbackToHttp(reason)) => {
            return run_http_fallback(reason, &cancel, http_fallback).await;
        }
        Err(PreSendOutcome::FailClosed(err)) => return Err(err),
    };

    let events = post_send.collect_all().await?;
    Ok(WsExchangeOutcome::ServedByWs {
        events,
        reused_socket,
    })
}
