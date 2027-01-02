//! Vendor image request construction and response parsing (`P15-45`).

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::secret::SecretString;

use super::budget_guard::{
    CanonicalEndpoint, CompatibleHostAllowlist, DEFAULT_MAX_IMAGE_ARTIFACT_BYTES, ImageFormat,
    MediaError, MediaHttpMethod, MediaHttpRequest, MediaVendor,
};

pub const XAI_DEFAULT_IMAGE_MODEL: &str = "grok-imagine-image-2.0";
pub const XAI_MAX_EDIT_IMAGES: usize = 5;
pub const CCA_IMAGE_MODEL: &str = "gemini-3.1-flash-image";
pub const DEFAULT_IMAGE_TIMEOUT: Duration = Duration::from_secs(60);

const XAI_ASPECT_RATIOS: [(&str, f64); 7] = [
    ("1:1", 1.0),
    ("3:4", 0.75),
    ("4:3", 4.0 / 3.0),
    ("9:16", 0.5625),
    ("16:9", 16.0 / 9.0),
    ("2:3", 2.0 / 3.0),
    ("3:2", 1.5),
];

const XAI_EXTRA_RATIOS: [&str; 8] = [
    "9:19.5", "19.5:9", "9:20", "20:9", "1:2", "2:1", "21:9", "5:2",
];

#[derive(Clone)]
pub enum ImageProviderRoute {
    OpenAiApi {
        base_url: String,
        api_key: SecretString,
    },
    OpenAiChatGpt {
        base_url: String,
        bearer: SecretString,
    },
    Xai {
        base_url: String,
        bearer: SecretString,
    },
    GoogleGeminiCca {
        base_url: String,
        bearer: SecretString,
        project_id: String,
    },
    GoogleImagen {
        base_url: String,
        api_key: SecretString,
    },
    AnthropicOrCompatible {
        base_url: String,
        api_key: SecretString,
        allowlist: CompatibleHostAllowlist,
    },
}

impl ImageProviderRoute {
    pub fn vendor(&self) -> MediaVendor {
        match self {
            Self::OpenAiApi { .. } | Self::OpenAiChatGpt { .. } => MediaVendor::OpenAi,
            Self::Xai { .. } => MediaVendor::Xai,
            Self::GoogleGeminiCca { .. } | Self::GoogleImagen { .. } => MediaVendor::GoogleGemini,
            Self::AnthropicOrCompatible { .. } => MediaVendor::AnthropicCompatible,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ImageGenRequest {
    pub request_id: String,
    pub prompt: String,
    pub model: Option<String>,
    pub count: u8,
    pub size: Option<String>,
    pub quality: Option<String>,
    pub aspect_ratio: Option<String>,
    pub edit_image_urls: Vec<String>,
    pub estimated_microdollars: u64,
    pub max_artifact_bytes: usize,
    pub timeout: Duration,
}

impl ImageGenRequest {
    pub fn new(request_id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            request_id: request_id.into(),
            prompt: prompt.into(),
            model: None,
            count: 1,
            size: None,
            quality: None,
            aspect_ratio: None,
            edit_image_urls: Vec::new(),
            estimated_microdollars: 0,
            max_artifact_bytes: DEFAULT_MAX_IMAGE_ARTIFACT_BYTES,
            timeout: DEFAULT_IMAGE_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GeneratedImage {
    pub bytes: Option<Vec<u8>>,
    pub format: Option<ImageFormat>,
    pub url: Option<String>,
    pub revised_prompt: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageGenResponse {
    pub vendor: MediaVendor,
    pub model: String,
    pub images: Vec<GeneratedImage>,
}

pub(super) fn build_image_http_request(
    route: &ImageProviderRoute,
    req: &ImageGenRequest,
) -> Result<(MediaHttpRequest, String), MediaError> {
    match route {
        ImageProviderRoute::OpenAiApi { base_url, api_key } => {
            let endpoint = CanonicalEndpoint::parse_and_pin(MediaVendor::OpenAi, base_url, None)?;
            if endpoint.host != "api.openai.com" {
                return Err(MediaError::UnpinnedHost {
                    vendor: MediaVendor::OpenAi,
                    host: endpoint.host,
                });
            }
            let suffix = if req.edit_image_urls.is_empty() {
                "/v1/images/generations"
            } else {
                "/v1/images/edits"
            };
            let url = endpoint.url_with_v1_path(suffix)?;
            let model = req
                .model
                .clone()
                .unwrap_or_else(|| "gpt-image-1".to_owned());
            Ok((
                post_json_req(
                    MediaVendor::OpenAi,
                    url,
                    endpoint.host,
                    Some(api_key.clone()),
                    None,
                    build_openai_image_body(req, &model),
                    req.timeout,
                ),
                model,
            ))
        }
        ImageProviderRoute::OpenAiChatGpt { base_url, bearer } => {
            let endpoint = CanonicalEndpoint::parse_and_pin(MediaVendor::OpenAi, base_url, None)?;
            if endpoint.host != "chatgpt.com" {
                return Err(MediaError::UnpinnedHost {
                    vendor: MediaVendor::OpenAi,
                    host: endpoint.host,
                });
            }
            let suffix = if req.edit_image_urls.is_empty() {
                "/images/generations"
            } else {
                "/images/edits"
            };
            let url = endpoint.url_with_path(suffix)?;
            let model = req
                .model
                .clone()
                .unwrap_or_else(|| "gpt-image-1".to_owned());
            Ok((
                post_json_req(
                    MediaVendor::OpenAi,
                    url,
                    endpoint.host,
                    Some(bearer.clone()),
                    None,
                    build_openai_image_body(req, &model),
                    req.timeout,
                ),
                model,
            ))
        }
        ImageProviderRoute::Xai { base_url, bearer } => {
            let endpoint = CanonicalEndpoint::parse_and_pin(MediaVendor::Xai, base_url, None)?;
            let sources = dedup_edit_sources(&req.edit_image_urls)?;
            if sources.len() > XAI_MAX_EDIT_IMAGES {
                return Err(MediaError::InvalidRequest(
                    "xAI image edits accept at most 5 images".to_owned(),
                ));
            }
            let suffix = if sources.is_empty() {
                "/images/generations"
            } else {
                "/images/edits"
            };
            let url = endpoint.url_with_path(suffix)?;
            let model = req
                .model
                .clone()
                .unwrap_or_else(|| XAI_DEFAULT_IMAGE_MODEL.to_owned());
            Ok((
                post_json_req(
                    MediaVendor::Xai,
                    url,
                    endpoint.host,
                    Some(bearer.clone()),
                    None,
                    build_xai_image_body(req, &model, &sources),
                    req.timeout,
                ),
                model,
            ))
        }
        ImageProviderRoute::GoogleGeminiCca {
            base_url,
            bearer,
            project_id,
        } => {
            if !req.edit_image_urls.is_empty() || req.count != 1 {
                return Err(MediaError::InvalidRequest(
                    "CCA Gemini image generation supports generations with n=1 only".to_owned(),
                ));
            }
            if project_id.trim().is_empty() {
                return Err(MediaError::InvalidRequest(
                    "CCA Gemini image generation requires a project_id".to_owned(),
                ));
            }
            let endpoint =
                CanonicalEndpoint::parse_and_pin(MediaVendor::GoogleGemini, base_url, None)?;
            if endpoint.host != "daily-cloudcode-pa.googleapis.com" {
                return Err(MediaError::UnpinnedHost {
                    vendor: MediaVendor::GoogleGemini,
                    host: endpoint.host,
                });
            }
            let url = endpoint.url_with_path("/v1internal:generateContent")?;
            let model = req
                .model
                .clone()
                .unwrap_or_else(|| CCA_IMAGE_MODEL.to_owned());
            let body = serde_json::to_vec(&json!({
                "model": model,
                "userAgent": "antigravity",
                "requestType": "agent",
                "project": project_id,
                "requestId": format!("agent-{}", req.request_id),
                "request": {
                    "contents": [{ "role": "user", "parts": [{ "text": req.prompt }] }],
                    "generationConfig": { "responseModalities": ["TEXT", "IMAGE"] },
                },
            }))
            .map_err(|err| MediaError::InvalidRequest(err.to_string()))?;
            Ok((
                post_json_req(
                    MediaVendor::GoogleGemini,
                    url,
                    endpoint.host,
                    Some(bearer.clone()),
                    None,
                    body,
                    req.timeout,
                ),
                model,
            ))
        }
        ImageProviderRoute::GoogleImagen { base_url, api_key } => {
            let endpoint =
                CanonicalEndpoint::parse_and_pin(MediaVendor::GoogleGemini, base_url, None)?;
            if endpoint.host != "generativelanguage.googleapis.com" {
                return Err(MediaError::UnpinnedHost {
                    vendor: MediaVendor::GoogleGemini,
                    host: endpoint.host,
                });
            }
            let model = req
                .model
                .clone()
                .unwrap_or_else(|| "imagen-3.0-generate-002".to_owned());
            validate_model_segment(&model)?;
            let url = endpoint.url_with_path(&format!("/v1beta/models/{model}:predict"))?;
            let mut params = Map::new();
            params.insert("sampleCount".to_owned(), json!(req.count));
            if let Some(ratio) = &req.aspect_ratio {
                params.insert("aspectRatio".to_owned(), json!(ratio));
            }
            let body = serde_json::to_vec(&json!({
                "instances": [{ "prompt": req.prompt }],
                "parameters": params,
            }))
            .map_err(|err| MediaError::InvalidRequest(err.to_string()))?;
            Ok((
                post_json_req(
                    MediaVendor::GoogleGemini,
                    url,
                    endpoint.host,
                    None,
                    Some(("x-goog-api-key".to_owned(), api_key.clone())),
                    body,
                    req.timeout,
                ),
                model,
            ))
        }
        ImageProviderRoute::AnthropicOrCompatible {
            base_url,
            api_key,
            allowlist,
        } => {
            let endpoint = CanonicalEndpoint::parse_and_pin(
                MediaVendor::AnthropicCompatible,
                base_url,
                Some(allowlist),
            )?;
            let suffix = if req.edit_image_urls.is_empty() {
                "/v1/images/generations"
            } else {
                "/v1/images/edits"
            };
            let url = endpoint.url_with_v1_path(suffix)?;
            let model = req
                .model
                .clone()
                .unwrap_or_else(|| "gpt-image-1".to_owned());
            Ok((
                post_json_req(
                    MediaVendor::AnthropicCompatible,
                    url,
                    endpoint.host,
                    None,
                    Some(("x-api-key".to_owned(), api_key.clone())),
                    build_openai_image_body(req, &model),
                    req.timeout,
                ),
                model,
            ))
        }
    }
}

fn post_json_req(
    vendor: MediaVendor,
    url: String,
    host: String,
    bearer: Option<SecretString>,
    api_key_header: Option<(String, SecretString)>,
    body: Vec<u8>,
    timeout: Duration,
) -> MediaHttpRequest {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());
    MediaHttpRequest {
        vendor,
        method: MediaHttpMethod::Post,
        url,
        host,
        bearer,
        api_key_header,
        headers,
        body: Some(body),
        timeout,
    }
}

fn validate_model_segment(model: &str) -> Result<(), MediaError> {
    if model.is_empty()
        || model.len() > 128
        || model == "."
        || model == ".."
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(MediaError::InvalidRequest("invalid model id".to_owned()));
    }
    Ok(())
}

fn build_openai_image_body(req: &ImageGenRequest, model: &str) -> Vec<u8> {
    let mut obj = Map::new();
    obj.insert("model".to_owned(), json!(model));
    obj.insert("prompt".to_owned(), json!(req.prompt));
    obj.insert("n".to_owned(), json!(req.count));
    if let Some(size) = &req.size {
        obj.insert("size".to_owned(), json!(size));
    }
    if let Some(quality) = &req.quality {
        obj.insert("quality".to_owned(), json!(quality));
    }
    if !req.edit_image_urls.is_empty() {
        obj.insert("image".to_owned(), json!(req.edit_image_urls));
    }
    serde_json::to_vec(&Value::Object(obj)).unwrap_or_default()
}

fn build_xai_image_body(req: &ImageGenRequest, model: &str, sources: &[String]) -> Vec<u8> {
    let mut obj = Map::new();
    obj.insert("model".to_owned(), json!(model));
    obj.insert("prompt".to_owned(), json!(req.prompt));
    obj.insert("n".to_owned(), json!(req.count));
    if let Some(ratio) = resolve_xai_aspect_ratio(req.aspect_ratio.as_deref(), req.size.as_deref())
    {
        obj.insert("aspect_ratio".to_owned(), json!(ratio));
    }
    if let Some(res) = map_xai_resolution(req.quality.as_deref()) {
        obj.insert("resolution".to_owned(), json!(res));
    }
    if let Some(q) = map_xai_quality(model, req.quality.as_deref()) {
        obj.insert("quality".to_owned(), json!(q));
    }
    if sources.len() == 1 {
        obj.insert(
            "image".to_owned(),
            json!({ "url": sources[0], "type": "image_url" }),
        );
    } else if sources.len() > 1 {
        let items = sources
            .iter()
            .map(|u| json!({ "url": u, "type": "image_url" }))
            .collect();
        obj.insert("images".to_owned(), Value::Array(items));
    }
    serde_json::to_vec(&Value::Object(obj)).unwrap_or_default()
}

fn dedup_edit_sources(urls: &[String]) -> Result<Vec<String>, MediaError> {
    let mut out = Vec::new();
    for raw in urls {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !trimmed.starts_with("https://") && !trimmed.starts_with("data:image/") {
            return Err(MediaError::InvalidRequest(
                "xAI edit source must be https:// or data:image/".to_owned(),
            ));
        }
        if !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    Ok(out)
}

fn resolve_xai_aspect_ratio(aspect_ratio: Option<&str>, size: Option<&str>) -> Option<String> {
    if let Some(raw) = aspect_ratio.map(str::trim).filter(|s| !s.is_empty()) {
        if raw == "auto" {
            return None;
        }
        return (XAI_ASPECT_RATIOS.iter().any(|(l, _)| *l == raw)
            || XAI_EXTRA_RATIOS.contains(&raw))
        .then(|| raw.to_owned());
    }
    let (w_str, h_str) = size?.split_once('x')?;
    let (w, h): (f64, f64) = (w_str.parse().ok()?, h_str.parse().ok()?);
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let ratio = w / h;
    XAI_ASPECT_RATIOS
        .iter()
        .min_by(|(_, a), (_, b)| (ratio / a).ln().abs().total_cmp(&(ratio / b).ln().abs()))
        .map(|(label, _)| (*label).to_owned())
}

fn map_xai_resolution(quality: Option<&str>) -> Option<&'static str> {
    match quality?.to_ascii_lowercase().as_str() {
        "hd" | "high" => Some("2k"),
        "standard" | "low" | "auto" => Some("1k"),
        _ => None,
    }
}

fn map_xai_quality(model: &str, quality: Option<&str>) -> Option<&'static str> {
    if model != XAI_DEFAULT_IMAGE_MODEL {
        return None;
    }
    match quality?.to_ascii_lowercase().as_str() {
        "low" | "standard" => Some("low"),
        "medium" | "high" | "hd" => Some("medium"),
        "auto" => Some("auto"),
        _ => None,
    }
}
