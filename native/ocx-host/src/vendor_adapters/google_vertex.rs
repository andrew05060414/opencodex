//! P15-36: Google & Vertex pure protocol (tool schema, 3-retry cap, Vertex URLs, mockable ADC).
//!
//! Authority: `src/adapters/google-tool-schema.ts`, `src/adapters/google-http.ts`,
//! `src/adapters/google-errors.ts`, `src/adapters/google-vertex-endpoint.ts`,
//! `src/providers/google-vertex-location.ts`, `src/lib/gcp-adc.ts`.

use std::fmt;

use serde_json::Value;

pub use super::gcp_adc::{
    ADC_DEFAULT_REFRESH_SKEW_MS, ADC_TOKEN_MAX_ATTEMPTS, AdcFileCredentials, AdcHttpRequest,
    AdcMetadataTransport, AdcTokenAuthority, AdcTokenManager, AdcTokenPayload,
    AdcTransportResponse, CLOUD_PLATFORM_SCOPE, GCP_CREDENTIAL_MARKER_PREFIX,
    METADATA_FLAVOR_HEADER_NAME, METADATA_FLAVOR_HEADER_VALUE, METADATA_TOKEN_URL, OAUTH_TOKEN_URL,
    VertexConfiguredCredentialKind, gcp_credential_marker_account, parse_gcp_credential_json,
    vertex_configured_credential_kind,
};
pub use super::google_schema::{
    GOOGLE_TOOL_SCHEMA_LOSS_COUNT_LIMIT, GoogleToolSchemaEndpointClass,
    GoogleToolSchemaLossCategory, GoogleToolSchemaLossReport, GoogleToolSchemaPolicy,
    GoogleToolSchemaProfile, GoogleToolSchemaSanitizeResult, MAX_DEREF_DEPTH, MAX_SCHEMA_DEPTH,
    MAX_SCHEMA_NODES, sanitize_gemini_tool_parameters_with_policy,
    sanitize_gemini_tool_parameters_with_report,
};

pub const GOOGLE_TRANSIENT_RETRY_MAX_ATTEMPTS: u32 = 3;
pub const GOOGLE_HOSTED_ITERATION_SEND_LIMIT: u32 = GOOGLE_TRANSIENT_RETRY_MAX_ATTEMPTS + 1;
pub const GOOGLE_RETRY_BASE_MS: u64 = 250;
pub const GOOGLE_RETRY_MAX_MS: u64 = 2_000;
pub const GOOGLE_RETRY_AFTER_CEILING_MS: u64 = 60_000;
pub const VERTEX_PROJECT_AUTO: &str = "auto";

const GOOGLE_QUOTA_EXHAUSTED_NEEDLES: [&str; 10] = [
    "quotafailure",
    "quota exceeded",
    "exceeded your current quota",
    "billing",
    "individual quota reached",
    "quota reached",
    "enable overages",
    "exhausted your capacity",
    "daily limit reached",
    "weekly limit reached",
];

const GOOGLE_TRANSIENT_RATE_LIMIT_PATTERNS: [&str; 10] = [
    "per minute",
    "per-minute",
    "per min",
    "rpm",
    "requests per minute",
    "too many requests",
    "rate limit",
    "retry after",
    "retry-after",
    "concurrent requests",
];

const GOOGLE_ERROR_INFO_TYPE: &str = "google.rpc.ErrorInfo";
const GOOGLE_RETRY_INFO_TYPE: &str = "google.rpc.RetryInfo";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleVertexError {
    InvalidVertexProject(String),
    InvalidVertexLocation(String),
    InvalidModelPath(String),
    MalformedCredentialMarker,
    AdcUnavailable(String),
    AdcExchangeFailed { status: u16 },
    AdcResponseMissingToken,
    AdcSourceChanged,
}

impl fmt::Display for GoogleVertexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidVertexProject(msg)
            | Self::InvalidVertexLocation(msg)
            | Self::InvalidModelPath(msg)
            | Self::AdcUnavailable(msg) => f.write_str(msg),
            Self::MalformedCredentialMarker => {
                f.write_str("GCP credential marker requires a non-empty account")
            }
            Self::AdcExchangeFailed { status } => {
                write!(f, "Google OAuth token exchange failed ({status})")
            }
            Self::AdcResponseMissingToken => {
                f.write_str("Google OAuth token response has no access_token")
            }
            Self::AdcSourceChanged => {
                f.write_str("Vertex ADC source changed during token exchange")
            }
        }
    }
}

impl std::error::Error for GoogleVertexError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VertexEndpointSelection {
    Express,
    Project { project: String, location: String },
}

#[derive(Debug, Clone, Default)]
pub struct VertexEndpointInput {
    pub project: Option<String>,
    pub location: Option<String>,
    pub has_api_key: bool,
    pub env_google_cloud_project: Option<String>,
    pub env_gcloud_project: Option<String>,
    pub env_google_cloud_location: Option<String>,
}

pub fn validate_vertex_location(location: &str) -> Result<(), GoogleVertexError> {
    let bytes = location.as_bytes();
    let valid = !bytes.is_empty()
        && bytes.len() <= 63
        && bytes
            .first()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes
            .last()
            .is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    if !valid {
        return Err(GoogleVertexError::InvalidVertexLocation(
            "Vertex AI location must be a single lowercase Google Cloud location label (for example, us-central1 or global)".to_owned(),
        ));
    }
    Ok(())
}

pub fn select_vertex_endpoint(
    input: &VertexEndpointInput,
) -> Result<VertexEndpointSelection, GoogleVertexError> {
    let raw_project = input
        .project
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let configured = raw_project.map(|p| {
        if p.eq_ignore_ascii_case(VERTEX_PROJECT_AUTO) {
            VERTEX_PROJECT_AUTO
        } else {
            p
        }
    });
    if input.has_api_key {
        let Some(project) = configured else {
            return Ok(VertexEndpointSelection::Express);
        };
        let location = input
            .location
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("global");
        return Ok(VertexEndpointSelection::Project {
            project: project.to_owned(),
            location: location.to_owned(),
        });
    }
    if configured == Some(VERTEX_PROJECT_AUTO) {
        return Err(GoogleVertexError::InvalidVertexProject(
            "Vertex AI project \"auto\" requires an API key; set provider.project to a project id for ADC.".to_owned(),
        ));
    }
    let project = configured
        .or_else(|| input.env_google_cloud_project.as_deref().filter(|s| !s.is_empty()))
        .or_else(|| input.env_gcloud_project.as_deref().filter(|s| !s.is_empty()))
        .ok_or_else(|| {
            GoogleVertexError::InvalidVertexProject(
                "Vertex AI requires a project id (provider.project or GOOGLE_CLOUD_PROJECT/GCLOUD_PROJECT).".to_owned(),
            )
        })?;
    let location = input
        .location
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            input
                .env_google_cloud_location
                .as_deref()
                .filter(|s| !s.is_empty())
        })
        .ok_or_else(|| {
            GoogleVertexError::InvalidVertexLocation(
                "Vertex AI requires a location (provider.location or GOOGLE_CLOUD_LOCATION)."
                    .to_owned(),
            )
        })?;
    Ok(VertexEndpointSelection::Project {
        project: project.to_owned(),
        location: location.to_owned(),
    })
}

pub fn vertex_host_for_location(location: &str) -> String {
    if location == "global" {
        "aiplatform.googleapis.com".to_owned()
    } else if location == "us" || location == "eu" {
        format!("aiplatform.{location}.rep.googleapis.com")
    } else {
        format!("{location}-aiplatform.googleapis.com")
    }
}

fn percent_encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for b in raw.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn vertex_replay_model_key(selection: &VertexEndpointSelection, model_id: &str) -> String {
    match selection {
        VertexEndpointSelection::Express => format!("vertex:express:{model_id}"),
        VertexEndpointSelection::Project { project, location } => format!(
            "vertex:project:{}:{location}:{model_id}",
            percent_encode_component(project)
        ),
    }
}

pub fn vertex_inference_url(
    selection: &VertexEndpointSelection,
    model_id: &str,
    stream: bool,
) -> Result<String, GoogleVertexError> {
    if model_id.is_empty()
        || model_id.contains("..")
        || model_id
            .bytes()
            .any(|b| matches!(b, b'/' | b'?' | b'#' | b'\\' | b'%'))
    {
        return Err(GoogleVertexError::InvalidModelPath(
            "Vertex AI model id must be a single path segment without '/', '?', '#', '\\', '%' or '..'.".to_owned(),
        ));
    }
    let method = if stream {
        "streamGenerateContent"
    } else {
        "generateContent"
    };
    let suffix = if stream { "?alt=sse" } else { "" };
    match selection {
        VertexEndpointSelection::Express => Ok(format!(
            "https://aiplatform.googleapis.com/v1/publishers/google/models/{model_id}:{method}{suffix}"
        )),
        VertexEndpointSelection::Project { project, location } => {
            validate_vertex_location(location)?;
            let host = vertex_host_for_location(location);
            Ok(format!(
                "https://{host}/v1/projects/{}/locations/{location}/publishers/google/models/{model_id}:{method}{suffix}",
                percent_encode_component(project)
            ))
        }
    }
}

pub fn retryable_google_status(status: u16) -> bool {
    matches!(status, 429 | 500 | 502 | 503 | 504)
}

pub fn is_google_transient_rate_limit_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    GOOGLE_TRANSIENT_RATE_LIMIT_PATTERNS
        .iter()
        .any(|needle| lower.contains(needle))
}

pub fn is_google_quota_exhausted_text(text: &str) -> bool {
    if is_google_transient_rate_limit_text(text) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    GOOGLE_QUOTA_EXHAUSTED_NEEDLES
        .iter()
        .any(|needle| lower.contains(needle))
}

fn detail_type_matches(detail: &serde_json::Map<String, Value>, expected: &str) -> bool {
    let Some(raw) = detail.get("@type") else {
        return true;
    };
    let Some(s) = raw.as_str() else {
        return false;
    };
    let tail = s.rsplit_once('/').map_or(s, |(_, t)| t);
    tail == expected
}

fn google_error_envelope(payload_text: &str) -> Option<Value> {
    let trimmed = payload_text.trim();
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return None;
    }
    let parsed: Value = serde_json::from_str(trimmed).ok()?;
    let first = match &parsed {
        Value::Array(arr) => arr.first()?,
        _ => &parsed,
    };
    let root = first.as_object()?;
    match root.get("error") {
        Some(Value::Array(arr)) => arr
            .first()
            .filter(|v| v.is_object())
            .cloned()
            .or_else(|| Some(first.clone())),
        Some(Value::Object(_)) => root.get("error").cloned(),
        _ => Some(first.clone()),
    }
}

fn google_typed_error_info_reason(envelope: &Value) -> Option<&str> {
    let details = envelope.get("details")?.as_array()?;
    for detail in details.iter().take(32) {
        let Some(obj) = detail.as_object() else {
            continue;
        };
        let Some(raw_type) = obj.get("@type").and_then(Value::as_str) else {
            continue;
        };
        let tail = raw_type.rsplit_once('/').map_or(raw_type, |(_, t)| t);
        if tail != GOOGLE_ERROR_INFO_TYPE {
            continue;
        }
        if let Some(reason) = obj.get("reason").and_then(Value::as_str)
            && !reason.trim().is_empty()
        {
            return Some(reason);
        }
    }
    None
}

fn google_error_reasons(envelope: &Value) -> Vec<String> {
    let Some(details) = envelope.get("details").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut reasons = Vec::new();
    for detail in details {
        let Some(obj) = detail.as_object() else {
            continue;
        };
        if !detail_type_matches(obj, GOOGLE_ERROR_INFO_TYPE) {
            continue;
        }
        if let Some(reason) = obj
            .get("reason")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            reasons.push(reason.to_owned());
        }
    }
    reasons
}

fn is_google_retry_duration(val: Option<&Value>) -> bool {
    let Some(raw) = val.and_then(Value::as_str) else {
        return false;
    };
    let trimmed = raw.trim();
    let Some(num) = trimmed.strip_suffix(['s', 'S']) else {
        return false;
    };
    let num = num.trim();
    if num.is_empty() {
        return false;
    }
    let mut parts = num.split('.');
    let Some(whole) = parts.next() else {
        return false;
    };
    if whole.is_empty() || !whole.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match (parts.next(), parts.next()) {
        (None, None) => true,
        (Some(frac), None) => !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()),
        _ => false,
    }
}

fn has_google_retry_delay_detail(envelope: &Value) -> bool {
    let Some(details) = envelope.get("details").and_then(Value::as_array) else {
        return false;
    };
    for detail in details {
        let Some(obj) = detail.as_object() else {
            continue;
        };
        if detail_type_matches(obj, GOOGLE_RETRY_INFO_TYPE)
            && is_google_retry_duration(obj.get("retryDelay"))
        {
            return true;
        }
        if detail_type_matches(obj, GOOGLE_ERROR_INFO_TYPE)
            && let Some(meta) = obj.get("metadata").and_then(Value::as_object)
            && is_google_retry_duration(meta.get("quotaResetDelay"))
        {
            return true;
        }
    }
    false
}

fn google_message_text(payload_text: &str, envelope: Option<&Value>) -> String {
    let trimmed = payload_text.trim();
    if !trimmed.starts_with('{') && !trimmed.starts_with('[') {
        return trimmed.to_owned();
    }
    let Some(env) = envelope else {
        return String::new();
    };
    let msg = env.get("message").and_then(Value::as_str).unwrap_or("");
    let status = env.get("status").and_then(Value::as_str).unwrap_or("");
    format!("{msg} {status}").trim().to_owned()
}

pub fn is_quota_exhausted_body(payload_text: &str, label: Option<&str>) -> bool {
    let envelope = google_error_envelope(payload_text);
    if let Some(ref env) = envelope {
        if let Some(reason) = google_typed_error_info_reason(env) {
            if reason == "QUOTA_EXHAUSTED" || reason == "INSUFFICIENT_G1_CREDITS_BALANCE" {
                return true;
            }
            if reason == "RATE_LIMIT_EXCEEDED" && label == Some("Antigravity") {
                return false;
            }
        }
        if let Some(status) = env.get("status").and_then(Value::as_str)
            && status != "RESOURCE_EXHAUSTED"
        {
            return false;
        }
        let message = env
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(payload_text);
        return is_google_quota_exhausted_text(message);
    }
    is_google_quota_exhausted_text(payload_text)
}

pub fn has_google_429_body_retry_evidence(payload_text: &str) -> bool {
    let envelope = google_error_envelope(payload_text);
    if let Some(ref env) = envelope
        && has_google_retry_delay_detail(env)
    {
        return true;
    }
    let msg_text = google_message_text(payload_text, envelope.as_ref()).to_ascii_lowercase();
    if is_google_transient_rate_limit_text(&msg_text) || msg_text.contains("try again later") {
        return true;
    }
    if let Some(ref env) = envelope {
        return google_error_reasons(env).iter().any(|r| {
            matches!(
                r.as_str(),
                "RATE_LIMIT_EXCEEDED" | "QUOTA_EXCEEDED" | "RATE_LIMIT_EXCEEDED_MODEL"
            )
        });
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GoogleRetryDecision {
    Stop,
    RetryTransient { delay_ms: u64, next_attempt: u32 },
    RetryCompatRepair,
}

/// Pure 3-retry cap state machine matching `fetchGoogleWithRetry` (`TRANSIENT_RETRY_MAX_ATTEMPTS = 3`).
#[derive(Debug, Clone)]
pub struct GoogleRetryState {
    pub transient_attempts: u32,
    pub repair_used: bool,
    pub max_attempts: u32,
    pub repair_invalid_400: bool,
    pub rate_limit_retry_max_wait_ms: Option<u64>,
    pub label: Option<String>,
}

impl Default for GoogleRetryState {
    fn default() -> Self {
        Self {
            transient_attempts: 0,
            repair_used: false,
            max_attempts: GOOGLE_TRANSIENT_RETRY_MAX_ATTEMPTS,
            repair_invalid_400: true,
            rate_limit_retry_max_wait_ms: None,
            label: None,
        }
    }
}

impl GoogleRetryState {
    pub fn on_response(
        &mut self,
        status: u16,
        retry_after_ms: Option<u64>,
        body_text: &str,
        can_repair_body: bool,
    ) -> GoogleRetryDecision {
        if status == 400 && self.repair_invalid_400 && !self.repair_used && can_repair_body {
            self.repair_used = true;
            return GoogleRetryDecision::RetryCompatRepair;
        }
        self.transient_attempts = self.transient_attempts.saturating_add(1);
        if !retryable_google_status(status) || self.transient_attempts >= self.max_attempts {
            return GoogleRetryDecision::Stop;
        }
        if status == 429 {
            if is_quota_exhausted_body(body_text, self.label.as_deref()) {
                return GoogleRetryDecision::Stop;
            }
            if let (Some(max_wait), Some(ra)) = (self.rate_limit_retry_max_wait_ms, retry_after_ms)
                && ra > max_wait
            {
                return GoogleRetryDecision::Stop;
            }
            if retry_after_ms.is_none() && !has_google_429_body_retry_evidence(body_text) {
                return GoogleRetryDecision::Stop;
            }
        }
        let exp = GOOGLE_RETRY_BASE_MS
            .saturating_mul(1u64 << self.transient_attempts.saturating_sub(1).min(10))
            .min(GOOGLE_RETRY_MAX_MS);
        let delay_ms = match retry_after_ms {
            Some(ra) => ra.max(exp),
            None => exp,
        };
        if delay_ms > GOOGLE_RETRY_AFTER_CEILING_MS {
            return GoogleRetryDecision::Stop;
        }
        GoogleRetryDecision::RetryTransient {
            delay_ms,
            next_attempt: self.transient_attempts + 1,
        }
    }

    pub fn on_transport_error(&mut self) -> GoogleRetryDecision {
        self.transient_attempts = self.transient_attempts.saturating_add(1);
        if self.transient_attempts >= self.max_attempts {
            return GoogleRetryDecision::Stop;
        }
        let delay_ms = GOOGLE_RETRY_BASE_MS
            .saturating_mul(1u64 << self.transient_attempts.saturating_sub(1).min(10))
            .min(GOOGLE_RETRY_MAX_MS);
        GoogleRetryDecision::RetryTransient {
            delay_ms,
            next_attempt: self.transient_attempts + 1,
        }
    }
}
