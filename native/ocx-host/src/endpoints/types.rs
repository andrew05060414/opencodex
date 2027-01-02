//! Shared transport, codec, catalog, usage-settlement, and request/response
//! contracts for `ocx-host` data-plane endpoints (P14-34..P14-39, P14-56, P14-60).

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::secret::SecretString;
use crate::state::UsageTotals;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Clock abstraction so TTLs, timestamps, and stall windows are deterministic in tests.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;
}

#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        crate::usage_store::unix_now_ms()
    }
}

/// Caller identity & admission metadata resolved prior to endpoint dispatch.
#[derive(Debug, Clone)]
pub struct CallerContext {
    pub request_id: String,
    pub is_loopback: bool,
    pub api_key_presented: Option<SecretString>,
    pub auth_via_x_api_key: bool,
    pub session_affinity: Option<String>,
    pub thread_id: Option<String>,
    pub allowed_models: Option<Vec<String>>,
    pub cancel: CancellationToken,
}

impl Default for CallerContext {
    fn default() -> Self {
        Self {
            request_id: "req_default".to_owned(),
            is_loopback: true,
            api_key_presented: None,
            auth_via_x_api_key: false,
            session_affinity: None,
            thread_id: None,
            allowed_models: None,
            cancel: CancellationToken::new(),
        }
    }
}

impl CallerContext {
    pub fn allows_model(&self, selector: &str) -> bool {
        match &self.allowed_models {
            None => true,
            Some(list) => list
                .iter()
                .any(|allowed| allowed == selector || allowed == "*"),
        }
    }
}

/// Inbound HTTP-like request passed to endpoint handlers or `EndpointDispatcher`.
#[derive(Debug, Clone)]
pub struct EndpointRequest {
    pub method: String,
    pub path: String,
    pub query: BTreeMap<String, String>,
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
    pub caller: CallerContext,
}

impl EndpointRequest {
    pub fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == target)
            .map(|(_, v)| v.as_str())
    }

    pub fn query_param(&self, name: &str) -> Option<&str> {
        self.query.get(name).map(String::as_str)
    }
}

/// Outbound response produced by an endpoint handler.
#[derive(Debug, Clone)]
pub struct EndpointResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
}

impl EndpointResponse {
    pub fn json(status: u16, value: &Value) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), "application/json".to_owned());
        Self {
            status,
            headers,
            body: Bytes::from(value.to_string()),
        }
    }

    pub fn text(status: u16, content_type: &str, body: impl Into<Bytes>) -> Self {
        let mut headers = BTreeMap::new();
        headers.insert("content-type".to_owned(), content_type.to_owned());
        Self {
            status,
            headers,
            body: body.into(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers
            .insert(name.into().to_ascii_lowercase(), value.into());
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .get(&name.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn json_body(&self) -> Result<Value, serde_json::Error> {
        serde_json::from_slice(&self.body)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderAuthKind {
    ApiKey,
    Forward,
    OAuth,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProviderAdapterKind {
    OpenAiResponses,
    OpenAiChat,
    AnthropicMessages,
    GeminiNative,
}

#[derive(Debug, Clone)]
pub struct EndpointProvider {
    pub id: String,
    pub base_url: String,
    pub adapter: ProviderAdapterKind,
    pub auth_kind: ProviderAuthKind,
    pub api_key: Option<SecretString>,
    pub models: Vec<String>,
    pub embedding_models: Vec<String>,
    pub live_models: bool,
    pub disabled: bool,
    pub local_upstream: bool,
    pub stall_timeout_sec: Option<u64>,
    pub max_retries: u32,
    pub preserve_reasoning: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedModelRow {
    pub provider: String,
    pub id: String,
    pub owned_by: Option<String>,
    pub context_window: Option<u64>,
    pub max_input_tokens: Option<u64>,
    pub max_output_tokens: Option<u64>,
    pub reasoning_efforts: Vec<String>,
    pub default_reasoning_effort: Option<String>,
    pub input_modalities: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ModelCatalogSnapshot {
    pub cached_providers: Vec<String>,
    pub rows: Vec<CachedModelRow>,
}

pub trait ModelCatalogProvider: Send + Sync {
    fn snapshot(&self) -> ModelCatalogSnapshot;
}

#[derive(Debug, Default)]
pub struct StaticCatalogProvider {
    snapshot: Mutex<ModelCatalogSnapshot>,
}

impl StaticCatalogProvider {
    pub fn new(snapshot: ModelCatalogSnapshot) -> Self {
        Self {
            snapshot: Mutex::new(snapshot),
        }
    }

    pub fn update(&self, snapshot: ModelCatalogSnapshot) {
        *self.snapshot.lock().unwrap_or_else(|e| e.into_inner()) = snapshot;
    }
}

impl ModelCatalogProvider for StaticCatalogProvider {
    fn snapshot(&self) -> ModelCatalogSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

#[derive(Debug, Clone)]
pub struct EndpointConfig {
    pub providers: BTreeMap<String, EndpointProvider>,
    pub default_provider: Option<String>,
    pub proxy_admission_secrets: Vec<SecretString>,
    pub max_inbound_body_bytes: usize,
    pub max_workflow_sends: Option<u32>,
    pub max_pool_tokens: Option<u64>,
    pub gemini_enabled: bool,
    pub anthropic_native_passthrough: bool,
    pub anthropic_base_url: String,
    pub metrics_enabled: bool,
    pub draining: bool,
    pub version: String,
}

impl Default for EndpointConfig {
    fn default() -> Self {
        Self {
            providers: BTreeMap::new(),
            default_provider: None,
            proxy_admission_secrets: Vec::new(),
            max_inbound_body_bytes: 16 * 1024 * 1024,
            max_workflow_sends: None,
            max_pool_tokens: None,
            gemini_enabled: true,
            anthropic_native_passthrough: true,
            anthropic_base_url: "https://api.anthropic.com".to_owned(),
            metrics_enabled: true,
            draining: false,
            version: crate::management::VERSION.to_owned(),
        }
    }
}

impl EndpointConfig {
    pub fn is_proxy_admission_secret(&self, candidate: &str) -> bool {
        self.proxy_admission_secrets.iter().any(|s| s == candidate)
    }

    pub fn resolve_provider_model(&self, requested: &str) -> Option<(&EndpointProvider, String)> {
        let trimmed = requested.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((provider_id, model_id)) = trimmed.split_once('/') {
            let model_id = model_id.trim();
            if model_id.is_empty() {
                return None;
            }
            let provider = self.providers.get(provider_id)?;
            return (!provider.disabled).then(|| (provider, model_id.to_owned()));
        }
        if let Some(default_id) = &self.default_provider
            && let Some(provider) = self.providers.get(default_id)
            && !provider.disabled
        {
            return Some((provider, trimmed.to_owned()));
        }
        self.providers
            .values()
            .find(|p| !p.disabled && p.models.iter().any(|m| m == trimmed))
            .map(|p| (p, trimmed.to_owned()))
    }
}

#[derive(Debug, Clone)]
pub struct UpstreamRequest {
    pub provider_id: String,
    pub url: String,
    pub method: String,
    pub headers: BTreeMap<String, String>,
    pub body: Bytes,
    pub stream: bool,
    pub follow_redirects: bool,
}

#[derive(Debug, Clone)]
pub enum UpstreamStreamItem {
    Chunk(Bytes),
    Delay(Duration),
    Error(String),
}

pub enum UpstreamBody {
    Buffered(Bytes),
    Stream(mpsc::Receiver<UpstreamStreamItem>),
}

pub struct UpstreamResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub body: UpstreamBody,
}

impl UpstreamResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        let target = name.to_ascii_lowercase();
        self.headers
            .iter()
            .find(|(k, _)| k.to_ascii_lowercase() == target)
            .map(|(_, v)| v.as_str())
    }

    pub fn is_event_stream(&self) -> bool {
        self.header("content-type")
            .is_some_and(|v| v.to_ascii_lowercase().contains("text/event-stream"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TransportError {
    Connect(String),
    HeaderTimeout(u64),
    Cancelled,
}

pub trait UpstreamTransport: Send + Sync {
    fn send<'a>(
        &'a self,
        req: UpstreamRequest,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<UpstreamResponse, TransportError>>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CanonicalRequest {
    pub model: String,
    pub stream: bool,
    pub messages: Vec<Value>,
    pub tools: Vec<Value>,
    pub extra: BTreeMap<String, Value>,
}

pub trait EndpointCodec: Send + Sync {
    fn name(&self) -> &'static str;
    fn decode_inbound(&self, raw: &Value) -> Result<CanonicalRequest, String>;
    fn encode_outbound(&self, canonical: &CanonicalRequest, target_model: &str) -> Value;
}

#[derive(Debug, Default)]
pub struct DefaultJsonCodec;

impl EndpointCodec for DefaultJsonCodec {
    fn name(&self) -> &'static str {
        "default-json"
    }

    fn decode_inbound(&self, raw: &Value) -> Result<CanonicalRequest, String> {
        let obj = raw
            .as_object()
            .ok_or_else(|| "request body must be a JSON object".to_owned())?;
        let model = obj
            .get("model")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "missing required model field".to_owned())?
            .to_owned();
        let stream = obj.get("stream").and_then(Value::as_bool).unwrap_or(false);
        let messages = obj
            .get("messages")
            .or_else(|| obj.get("input"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let tools = obj
            .get("tools")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut extra = BTreeMap::new();
        for (k, v) in obj {
            if !matches!(
                k.as_str(),
                "model" | "stream" | "messages" | "input" | "tools"
            ) {
                extra.insert(k.clone(), v.clone());
            }
        }
        Ok(CanonicalRequest {
            model,
            stream,
            messages,
            tools,
            extra,
        })
    }

    fn encode_outbound(&self, canonical: &CanonicalRequest, target_model: &str) -> Value {
        let mut map = serde_json::Map::new();
        map.insert("model".to_owned(), json!(target_model));
        map.insert("stream".to_owned(), json!(canonical.stream));
        if !canonical.messages.is_empty() {
            map.insert(
                "messages".to_owned(),
                Value::Array(canonical.messages.clone()),
            );
        }
        if !canonical.tools.is_empty() {
            map.insert("tools".to_owned(), Value::Array(canonical.tools.clone()));
        }
        for (k, v) in &canonical.extra {
            map.insert(k.clone(), v.clone());
        }
        Value::Object(map)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EndpointProtocol {
    Responses,
    Chat,
    Messages,
    Unknown,
}

impl EndpointProtocol {
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Responses => "responses",
            Self::Chat => "chat",
            Self::Messages => "messages",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UsageRecord {
    pub request_id: String,
    pub protocol: EndpointProtocol,
    pub provider: String,
    pub model: String,
    pub requested_model: String,
    pub status: u16,
    pub duration_ms: u64,
    pub first_output_ms: Option<u64>,
    pub close_reason: String,
    pub physical_sends: u32,
    pub usage: Option<UsageTotals>,
    pub error_code: Option<String>,
    pub failure_cause: Option<String>,
    pub recovery_kinds: Vec<String>,
}

pub trait UsageSink: Send + Sync {
    fn record(&self, entry: UsageRecord);
}

#[derive(Debug, Default)]
pub struct InMemoryUsageSink {
    records: Mutex<Vec<UsageRecord>>,
}

impl InMemoryUsageSink {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Vec<UsageRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl UsageSink for InMemoryUsageSink {
    fn record(&self, entry: UsageRecord) {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(entry);
    }
}

/// Single-owner commit guard preventing double usage emission across layered wrappers.
pub struct UsageCommitGuard {
    committed: AtomicBool,
    sink: Arc<dyn UsageSink>,
}

impl UsageCommitGuard {
    pub fn new(sink: Arc<dyn UsageSink>) -> Self {
        Self {
            committed: AtomicBool::new(false),
            sink,
        }
    }

    pub fn commit_once(&self, entry: UsageRecord) -> bool {
        if self
            .committed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.sink.record(entry);
            true
        } else {
            false
        }
    }

    pub fn is_committed(&self) -> bool {
        self.committed.load(Ordering::Acquire)
    }
}
