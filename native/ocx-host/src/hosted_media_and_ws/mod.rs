//! Phase 15e/15f vendor modules: account-scoped upstream WebSocket session binding
//! and pre/post-send HTTP fallback (`P15-39`), plus hosted image/video generation
//! with spend guards, streaming byte caps, host pinning, and engine blocker
//! metadata (`P15-45`).

pub mod budget_guard;
pub mod image_codecs;
pub mod image_gen;
pub mod media_endpoints;
pub mod video_codecs;
pub mod video_gen;
pub mod ws_account_binding;
pub mod ws_destination;
pub mod ws_fallback;
pub mod ws_lease;

pub use budget_guard::{
    HOSTED_MEDIA_ACTIVE_BLOCKER_ID, HostedMediaBlockerTracker, HostedMediaEngineBlocker,
    HostedMediaJobGuard, InMemorySpendGuard, MediaByteStream, MediaHttpMethod, MediaHttpRequest,
    MediaHttpResponseMeta, MediaStreamError, MediaTransport, MediaTransportError, SpendError,
    SpendGuard, SpendRequest, SpendReservation, SpendSnapshot, SpendToken,
};
pub use image_gen::{
    GeneratedImage, ImageGenClient, ImageGenRequest, ImageGenResponse, ImageProviderRoute,
};
pub use media_endpoints::{
    CanonicalEndpoint, CompatibleHostAllowlist, ImageFormat, MediaError, MediaVendor, VideoFormat,
};
pub use video_gen::{
    VideoArtifact, VideoGenClient, VideoGenRequest, VideoGenResponse, VideoPollConfig,
    VideoPollState, VideoProviderRoute,
};
pub use ws_account_binding::{WsAccountPoolConfig, WsAccountSessionPool, WsSessionLease};
pub use ws_destination::{
    BoxFuture, CODEX_RESPONSES_HTTP_URL, CODEX_RESPONSES_WS_URL, OPENAI_API_RESPONSES_HTTP_URL,
    OPENAI_API_RESPONSES_WS_URL, WsAccountBindingKey, WsBindingError, WsBindingRequest,
    WsDestination, WsDialError, WsDialRequest, WsInboundFrame, WsRecvError, WsSendError,
    WsSessionDialer, WsSessionHandle,
};
pub use ws_fallback::{
    DEFAULT_CREATE_FRAME_LIMIT_BYTES, MAX_CLIENT_SSE_FRAME_BYTES, MAX_CREATE_FRAME_BYTES,
    PreSendFallbackReason, PreSendOutcome, WsExchangeOutcome, WsExchangePostSend,
    WsExchangePreSend, WsFailureStage, WsFallbackError, WsRelayedEvent,
    execute_ws_with_strict_fallback, frame_exceeds_send_limit, inbound_frame_exceeds_limit,
};
