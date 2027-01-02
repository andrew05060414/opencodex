//! Phase 14e (P14-34..P14-39, P14-56, P14-60) data-plane text inference endpoints
//! and diagnostics snapshot dispatcher for `ocx-host`.

pub mod chat;
mod chat_sse;
mod chat_support;
pub mod diagnostics;
mod embeddings_parse;
pub mod gemini;
pub mod interactions;
pub mod messages;
mod messages_settle;
mod messages_sse;
mod metrics;
pub mod models_embeddings;
pub mod ollama;
pub mod responses;
mod responses_sse;
pub mod stream_util;
pub mod types;

use std::sync::Arc;

use serde_json::json;

use crate::endpoints::chat::{ReasoningReplayCache, handle_chat_completions};
use crate::endpoints::diagnostics::DataPlaneDiagnostics;
use crate::endpoints::gemini::{handle_gemini_route, parse_gemini_native_path};
use crate::endpoints::interactions::{InteractionsStore, InteractionsStoreLimits};
use crate::endpoints::messages::handle_messages;
use crate::endpoints::models_embeddings::{
    EmbeddingBufferGate, handle_get_models, handle_post_embeddings,
};
use crate::endpoints::ollama::{handle_ollama_route, match_ollama_path};
use crate::endpoints::responses::handle_responses;
use crate::endpoints::stream_util::WorkflowSendTracker;
use crate::endpoints::types::{
    Clock, DefaultJsonCodec, EndpointCodec, EndpointConfig, EndpointRequest, EndpointResponse,
    ModelCatalogProvider, SystemClock, UpstreamTransport, UsageCommitGuard, UsageSink,
};

/// Result of dispatching a request through the data-plane endpoint router.
#[derive(Debug)]
pub enum DispatchOutcome {
    /// Request matched a Phase 14e data-plane endpoint and was handled.
    Handled(EndpointResponse),
    /// Non-Ollama `/api/*` request that MUST fall through to the management router.
    FallthroughToManagement,
    /// Unmatched path outside data-plane and `/api/*`.
    NotFound,
}

/// Composable transport-trait & codec-trait dispatcher owning all Phase 14e endpoints.
pub struct EndpointDispatcher {
    config: EndpointConfig,
    transport: Arc<dyn UpstreamTransport>,
    codec: Arc<dyn EndpointCodec>,
    catalog: Arc<dyn ModelCatalogProvider>,
    usage_sink: Arc<dyn UsageSink>,
    clock: Arc<dyn Clock>,
    diagnostics: Arc<DataPlaneDiagnostics>,
    interactions: Arc<InteractionsStore>,
    embedding_buffers: Arc<EmbeddingBufferGate>,
    workflow: Arc<WorkflowSendTracker>,
    reasoning_cache: Arc<ReasoningReplayCache>,
}

impl EndpointDispatcher {
    pub fn new(
        config: EndpointConfig,
        transport: Arc<dyn UpstreamTransport>,
        catalog: Arc<dyn ModelCatalogProvider>,
        usage_sink: Arc<dyn UsageSink>,
    ) -> Self {
        let clock: Arc<dyn Clock> = Arc::new(SystemClock);
        let start_secs = (clock.now_ms() as f64) / 1000.0;
        let metrics_enabled = config.metrics_enabled;
        Self {
            config,
            transport,
            codec: Arc::new(DefaultJsonCodec),
            catalog,
            usage_sink,
            clock,
            diagnostics: Arc::new(DataPlaneDiagnostics::new(metrics_enabled, start_secs)),
            interactions: Arc::new(InteractionsStore::default()),
            embedding_buffers: Arc::new(EmbeddingBufferGate::default()),
            workflow: Arc::new(WorkflowSendTracker::default()),
            reasoning_cache: Arc::new(ReasoningReplayCache::default()),
        }
    }

    pub fn with_codec(mut self, codec: Arc<dyn EndpointCodec>) -> Self {
        self.codec = codec;
        self
    }

    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        let start_secs = (clock.now_ms() as f64) / 1000.0;
        self.diagnostics = Arc::new(DataPlaneDiagnostics::new(
            self.config.metrics_enabled,
            start_secs,
        ));
        self.clock = clock;
        self
    }

    pub fn with_interactions_limits(mut self, limits: InteractionsStoreLimits) -> Self {
        self.interactions = Arc::new(InteractionsStore::with_limits(limits));
        self
    }

    pub fn with_embedding_buffer_slots(mut self, slots: usize) -> Self {
        self.embedding_buffers = Arc::new(EmbeddingBufferGate::new(slots));
        self
    }

    pub fn diagnostics(&self) -> &Arc<DataPlaneDiagnostics> {
        &self.diagnostics
    }

    pub fn interactions(&self) -> &Arc<InteractionsStore> {
        &self.interactions
    }

    pub fn reasoning_cache(&self) -> &Arc<ReasoningReplayCache> {
        &self.reasoning_cache
    }

    pub fn workflow(&self) -> &Arc<WorkflowSendTracker> {
        &self.workflow
    }

    /// Dispatch a data-plane request. Only the 5 exact Ollama `/api/*` paths are handled
    /// before management auth; all other `/api/*` paths return `FallthroughToManagement`.
    pub async fn dispatch_data_plane(&self, req: &EndpointRequest) -> DispatchOutcome {
        let usage_guard = UsageCommitGuard::new(Arc::clone(&self.usage_sink));
        self.dispatch_data_plane_with_guard(req, &usage_guard).await
    }

    /// Same as `dispatch_data_plane`, allowing an outer caller to supply a shared
    /// `UsageCommitGuard` to enforce single-owner usage emission end-to-end.
    pub async fn dispatch_data_plane_with_guard(
        &self,
        req: &EndpointRequest,
        usage_guard: &UsageCommitGuard,
    ) -> DispatchOutcome {
        // 1. Exact 5 Ollama data-plane routes precede management auth.
        if let Some(ollama_kind) = match_ollama_path(&req.path) {
            let resp = handle_ollama_route(
                ollama_kind,
                req,
                &self.config,
                self.catalog.as_ref(),
                self.transport.as_ref(),
                self.codec.as_ref(),
                usage_guard,
                self.diagnostics.as_ref(),
                self.workflow.as_ref(),
                self.reasoning_cache.as_ref(),
                self.clock.as_ref(),
            )
            .await;
            return DispatchOutcome::Handled(resp);
        }

        // 2. All other `/api` and `/api/*` paths fall through cleanly to the management router.
        if req.path == "/api" || req.path.starts_with("/api/") {
            return DispatchOutcome::FallthroughToManagement;
        }

        // 3. OpenAI & Anthropic data-plane endpoints.
        match req.path.as_str() {
            "/v1/responses" => {
                if !req.method.eq_ignore_ascii_case("POST") {
                    return DispatchOutcome::Handled(method_not_allowed("POST"));
                }
                let resp = handle_responses(
                    req,
                    &self.config,
                    self.transport.as_ref(),
                    self.codec.as_ref(),
                    usage_guard,
                    self.diagnostics.as_ref(),
                    self.clock.as_ref(),
                )
                .await;
                return DispatchOutcome::Handled(resp);
            }
            "/v1/chat/completions" => {
                if !req.method.eq_ignore_ascii_case("POST") {
                    return DispatchOutcome::Handled(method_not_allowed("POST"));
                }
                let resp = handle_chat_completions(
                    req,
                    &self.config,
                    self.transport.as_ref(),
                    self.codec.as_ref(),
                    usage_guard,
                    self.diagnostics.as_ref(),
                    self.workflow.as_ref(),
                    self.reasoning_cache.as_ref(),
                    self.clock.as_ref(),
                )
                .await;
                return DispatchOutcome::Handled(resp);
            }
            "/v1/messages" | "/v1/messages/count_tokens" => {
                if !req.method.eq_ignore_ascii_case("POST") {
                    return DispatchOutcome::Handled(method_not_allowed("POST"));
                }
                let resp = handle_messages(
                    req,
                    &self.config,
                    self.transport.as_ref(),
                    self.codec.as_ref(),
                    usage_guard,
                    self.diagnostics.as_ref(),
                    self.clock.as_ref(),
                )
                .await;
                return DispatchOutcome::Handled(resp);
            }
            "/v1/models" => {
                let resp = handle_get_models(req, &self.config, self.catalog.as_ref());
                return DispatchOutcome::Handled(resp);
            }
            "/v1/embeddings" => {
                if !req.method.eq_ignore_ascii_case("POST") {
                    return DispatchOutcome::Handled(method_not_allowed("POST"));
                }
                let resp = handle_post_embeddings(
                    req,
                    &self.config,
                    self.transport.as_ref(),
                    self.embedding_buffers.as_ref(),
                    usage_guard,
                    self.diagnostics.as_ref(),
                    self.clock.as_ref(),
                )
                .await;
                return DispatchOutcome::Handled(resp);
            }
            _ => {}
        }

        // 4. Gemini Native & Interactions endpoints.
        if let Some(gemini_route) = parse_gemini_native_path(&req.path) {
            let resp = handle_gemini_route(
                gemini_route,
                req,
                &self.config,
                self.catalog.as_ref(),
                self.transport.as_ref(),
                self.codec.as_ref(),
                self.interactions.as_ref(),
                usage_guard,
                self.diagnostics.as_ref(),
                self.workflow.as_ref(),
                self.reasoning_cache.as_ref(),
                self.clock.as_ref(),
            )
            .await;
            return DispatchOutcome::Handled(resp);
        }

        DispatchOutcome::NotFound
    }

    /// Handle the 4 Phase-14 management diagnostic routes (caller enforces management auth).
    pub fn dispatch_diagnostics(&self, req: &EndpointRequest) -> Option<EndpointResponse> {
        self.diagnostics.handle_route(req)
    }
}

fn method_not_allowed(allow: &str) -> EndpointResponse {
    EndpointResponse::json(
        405,
        &json!({
            "error": {
                "type": "invalid_request_error",
                "code": "method_not_allowed",
                "message": "Method not allowed",
            }
        }),
    )
    .with_header("allow", allow)
}
