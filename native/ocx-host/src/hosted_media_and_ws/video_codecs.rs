//! Vendor video request construction, job-ID parsing, and poll state decoding (`P15-45`).

use std::collections::BTreeMap;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::secret::SecretString;

use super::budget_guard::{
    CanonicalEndpoint, CompatibleHostAllowlist, DEFAULT_MAX_VIDEO_ARTIFACT_BYTES, MediaError,
    MediaHttpMethod, MediaHttpRequest, MediaVendor, VideoFormat, validate_google_operation_name,
    validate_public_https_download_url, validate_video_job_id,
};

pub const XAI_DEFAULT_VIDEO_MODEL: &str = "grok-imagine-video-1.5-lite";
pub const GOOGLE_DEFAULT_VIDEO_MODEL: &str = "veo-2.0-generate-001";
pub const DEFAULT_VIDEO_SUBMIT_TIMEOUT: Duration = Duration::from_secs(60);
pub const DEFAULT_VIDEO_POLL_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
pub const DEFAULT_VIDEO_TOTAL_TIMEOUT: Duration = Duration::from_secs(300);
pub const DEFAULT_VIDEO_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
pub(super) const OPENAI_CONTENT_VARIANTS: [&str; 3] = ["video", "thumbnail", "spritesheet"];

#[derive(Clone)]
pub enum VideoProviderRoute {
    Xai {
        base_url: String,
        bearer: SecretString,
    },
    OpenAiCompatible {
        base_url: String,
        bearer: SecretString,
        allowlist: Option<CompatibleHostAllowlist>,
    },
    GoogleVeo {
        base_url: String,
        api_key: SecretString,
    },
    AnthropicOrCompatible {
        base_url: String,
        api_key: SecretString,
        allowlist: CompatibleHostAllowlist,
    },
}

impl VideoProviderRoute {
    pub fn vendor(&self) -> MediaVendor {
        match self {
            Self::Xai { .. } => MediaVendor::Xai,
            Self::OpenAiCompatible { .. } => MediaVendor::OpenAi,
            Self::GoogleVeo { .. } => MediaVendor::GoogleGemini,
            Self::AnthropicOrCompatible { .. } => MediaVendor::AnthropicCompatible,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoPollConfig {
    pub initial_interval: Duration,
    pub max_interval: Duration,
    pub total_timeout: Duration,
    pub poll_request_timeout: Duration,
    pub download_timeout: Duration,
}

impl Default for VideoPollConfig {
    fn default() -> Self {
        Self {
            initial_interval: Duration::from_secs(5),
            max_interval: Duration::from_secs(15),
            total_timeout: DEFAULT_VIDEO_TOTAL_TIMEOUT,
            poll_request_timeout: DEFAULT_VIDEO_POLL_REQUEST_TIMEOUT,
            download_timeout: DEFAULT_VIDEO_DOWNLOAD_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VideoGenRequest {
    pub request_id: String,
    pub prompt: String,
    pub model: Option<String>,
    pub duration_seconds: Option<u8>,
    pub resolution: Option<String>,
    pub aspect_ratio: Option<String>,
    pub first_frame_image: Option<String>,
    pub last_frame_image: Option<String>,
    pub reference_images: Vec<String>,
    pub content_variant: Option<String>,
    pub estimated_microdollars: u64,
    pub max_artifact_bytes: usize,
    pub submit_timeout: Duration,
}

impl VideoGenRequest {
    pub fn new(request_id: impl Into<String>, prompt: impl Into<String>) -> Self {
        Self {
            request_id: request_id.into(),
            prompt: prompt.into(),
            model: None,
            duration_seconds: None,
            resolution: None,
            aspect_ratio: None,
            first_frame_image: None,
            last_frame_image: None,
            reference_images: Vec::new(),
            content_variant: None,
            estimated_microdollars: 0,
            max_artifact_bytes: DEFAULT_MAX_VIDEO_ARTIFACT_BYTES,
            submit_timeout: DEFAULT_VIDEO_SUBMIT_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VideoPollState {
    Processing {
        progress: Option<u8>,
    },
    Done {
        download_url: Option<String>,
    },
    Failed {
        code: Option<String>,
        detail: String,
    },
    Expired,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoArtifact {
    pub bytes: Vec<u8>,
    pub format: VideoFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoGenResponse {
    pub vendor: MediaVendor,
    pub job_id: String,
    pub polls_executed: usize,
    pub artifact: VideoArtifact,
}

pub fn openai_video_size(
    resolution: Option<&str>,
    aspect_ratio: Option<&str>,
) -> Result<Option<String>, MediaError> {
    if resolution.is_none() && aspect_ratio.is_none() {
        return Ok(None);
    }
    let short: u32 = match resolution.unwrap_or("720p") {
        "480p" => 480,
        "720p" => 720,
        "1080p" => 1080,
        _ => {
            return Err(MediaError::InvalidRequest(
                "resolution cannot be expressed as an OpenAI video size".to_owned(),
            ));
        }
    };
    let ratio = aspect_ratio.unwrap_or("16:9");
    let Some((w_str, h_str)) = ratio.split_once(':') else {
        return Err(MediaError::InvalidRequest(
            "aspect_ratio cannot be expressed as an OpenAI video size".to_owned(),
        ));
    };
    let (Ok(w), Ok(h)) = (w_str.parse::<u32>(), h_str.parse::<u32>()) else {
        return Err(MediaError::InvalidRequest(
            "aspect_ratio must contain numeric dimensions".to_owned(),
        ));
    };
    if w == 0 || h == 0 || w > 99 || h > 99 {
        return Err(MediaError::InvalidRequest(
            "aspect_ratio out of supported range".to_owned(),
        ));
    }
    let long = (((short as f64) * (w.max(h) as f64) / (w.min(h) as f64)) / 2.0).round() as u32 * 2;
    Ok(Some(if w >= h {
        format!("{long}x{short}")
    } else {
        format!("{short}x{long}")
    }))
}

pub(super) fn resolve_video_endpoint(
    route: &VideoProviderRoute,
) -> Result<CanonicalEndpoint, MediaError> {
    match route {
        VideoProviderRoute::Xai { base_url, .. } => {
            CanonicalEndpoint::parse_and_pin(MediaVendor::Xai, base_url, None)
        }
        VideoProviderRoute::OpenAiCompatible {
            base_url,
            allowlist,
            ..
        } => {
            if let Ok(ep) = CanonicalEndpoint::parse_and_pin(MediaVendor::OpenAi, base_url, None) {
                return Ok(ep);
            }
            if let Some(list) = allowlist {
                let mut ep = CanonicalEndpoint::parse_and_pin(
                    MediaVendor::AnthropicCompatible,
                    base_url,
                    Some(list),
                )?;
                ep.vendor = MediaVendor::OpenAi;
                return Ok(ep);
            }
            CanonicalEndpoint::parse_and_pin(MediaVendor::OpenAi, base_url, None)
        }
        VideoProviderRoute::GoogleVeo { base_url, .. } => {
            let ep = CanonicalEndpoint::parse_and_pin(MediaVendor::GoogleGemini, base_url, None)?;
            if ep.host != "generativelanguage.googleapis.com" {
                return Err(MediaError::UnpinnedHost {
                    vendor: MediaVendor::GoogleGemini,
                    host: ep.host,
                });
            }
            Ok(ep)
        }
        VideoProviderRoute::AnthropicOrCompatible {
            base_url,
            allowlist,
            ..
        } => CanonicalEndpoint::parse_and_pin(
            MediaVendor::AnthropicCompatible,
            base_url,
            Some(allowlist),
        ),
    }
}

pub(super) fn build_video_submit_request(
    route: &VideoProviderRoute,
    endpoint: &CanonicalEndpoint,
    req: &VideoGenRequest,
) -> Result<MediaHttpRequest, MediaError> {
    let mut headers = BTreeMap::new();
    headers.insert("content-type".to_owned(), "application/json".to_owned());

    match route {
        VideoProviderRoute::Xai { bearer, .. } => {
            let mut body = Map::new();
            body.insert(
                "model".to_owned(),
                json!(req.model.as_deref().unwrap_or(XAI_DEFAULT_VIDEO_MODEL)),
            );
            body.insert("prompt".to_owned(), json!(req.prompt));
            if let Some(d) = req.duration_seconds {
                body.insert("duration".to_owned(), json!(d));
            }
            if let Some(r) = &req.resolution {
                body.insert("resolution".to_owned(), json!(r));
            }
            if let Some(a) = &req.aspect_ratio {
                body.insert("aspect_ratio".to_owned(), json!(a));
            }
            if let Some(img) = &req.first_frame_image {
                body.insert("image".to_owned(), json!({ "url": img }));
            }
            if let Some(last) = &req.last_frame_image {
                body.insert("last_frame".to_owned(), json!({ "url": last }));
            }
            if !req.reference_images.is_empty() {
                let refs = req
                    .reference_images
                    .iter()
                    .map(|u| json!({ "url": u }))
                    .collect();
                body.insert("reference_images".to_owned(), Value::Array(refs));
            }
            Ok(MediaHttpRequest {
                vendor: MediaVendor::Xai,
                method: MediaHttpMethod::Post,
                url: endpoint.url_with_path("/videos/generations")?,
                host: endpoint.host.clone(),
                bearer: Some(bearer.clone()),
                api_key_header: None,
                headers,
                body: Some(serde_json::to_vec(&Value::Object(body)).unwrap_or_default()),
                timeout: req.submit_timeout,
            })
        }
        VideoProviderRoute::OpenAiCompatible { bearer, .. }
        | VideoProviderRoute::AnthropicOrCompatible {
            api_key: bearer, ..
        } => {
            if req.last_frame_image.is_some() || !req.reference_images.is_empty() {
                return Err(MediaError::InvalidRequest(
                    "last_frame and reference_images are not supported by OpenAI Videos API"
                        .to_owned(),
                ));
            }
            let mut body = Map::new();
            body.insert("prompt".to_owned(), json!(req.prompt));
            if let Some(model) = &req.model {
                body.insert("model".to_owned(), json!(model));
            }
            if let Some(d) = req.duration_seconds {
                body.insert("seconds".to_owned(), json!(d.to_string()));
            }
            if let Some(size) =
                openai_video_size(req.resolution.as_deref(), req.aspect_ratio.as_deref())?
            {
                body.insert("size".to_owned(), json!(size));
            }
            if let Some(img) = &req.first_frame_image {
                body.insert("input_reference".to_owned(), json!({ "image_url": img }));
            }
            let is_ant = matches!(route, VideoProviderRoute::AnthropicOrCompatible { .. });
            Ok(MediaHttpRequest {
                vendor: route.vendor(),
                method: MediaHttpMethod::Post,
                url: endpoint.url_with_path("/videos")?,
                host: endpoint.host.clone(),
                bearer: (!is_ant).then(|| bearer.clone()),
                api_key_header: is_ant.then(|| ("x-api-key".to_owned(), bearer.clone())),
                headers,
                body: Some(serde_json::to_vec(&Value::Object(body)).unwrap_or_default()),
                timeout: req.submit_timeout,
            })
        }
        VideoProviderRoute::GoogleVeo { api_key, .. } => {
            let model = req.model.as_deref().unwrap_or(GOOGLE_DEFAULT_VIDEO_MODEL);
            if model.is_empty()
                || !model
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            {
                return Err(MediaError::InvalidRequest("invalid Veo model".to_owned()));
            }
            let mut params = Map::new();
            if let Some(a) = &req.aspect_ratio {
                params.insert("aspectRatio".to_owned(), json!(a));
            }
            if let Some(d) = req.duration_seconds {
                params.insert("durationSeconds".to_owned(), json!(d));
            }
            let body = serde_json::to_vec(&json!({
                "instances": [{ "prompt": req.prompt }],
                "parameters": params,
            }))
            .unwrap_or_default();
            Ok(MediaHttpRequest {
                vendor: MediaVendor::GoogleGemini,
                method: MediaHttpMethod::Post,
                url: endpoint
                    .url_with_path(&format!("/v1beta/models/{model}:predictLongRunning"))?,
                host: endpoint.host.clone(),
                bearer: None,
                api_key_header: Some(("x-goog-api-key".to_owned(), api_key.clone())),
                headers,
                body: Some(body),
                timeout: req.submit_timeout,
            })
        }
    }
}

pub(super) fn build_video_poll_request(
    route: &VideoProviderRoute,
    endpoint: &CanonicalEndpoint,
    job_id: &str,
    timeout: Duration,
) -> Result<MediaHttpRequest, MediaError> {
    match route {
        VideoProviderRoute::Xai { bearer, .. } => {
            validate_video_job_id(job_id)?;
            Ok(get_req(
                MediaVendor::Xai,
                endpoint.url_with_path(&format!("/videos/{job_id}"))?,
                endpoint.host.clone(),
                Some(bearer.clone()),
                None,
                timeout,
            ))
        }
        VideoProviderRoute::OpenAiCompatible { bearer, .. } => {
            validate_video_job_id(job_id)?;
            Ok(get_req(
                MediaVendor::OpenAi,
                endpoint.url_with_path(&format!("/videos/{job_id}"))?,
                endpoint.host.clone(),
                Some(bearer.clone()),
                None,
                timeout,
            ))
        }
        VideoProviderRoute::AnthropicOrCompatible { api_key, .. } => {
            validate_video_job_id(job_id)?;
            Ok(get_req(
                MediaVendor::AnthropicCompatible,
                endpoint.url_with_path(&format!("/videos/{job_id}"))?,
                endpoint.host.clone(),
                None,
                Some(("x-api-key".to_owned(), api_key.clone())),
                timeout,
            ))
        }
        VideoProviderRoute::GoogleVeo { api_key, .. } => {
            validate_google_operation_name(job_id)?;
            Ok(get_req(
                MediaVendor::GoogleGemini,
                endpoint.url_with_path(&format!("/v1beta/{job_id}"))?,
                endpoint.host.clone(),
                None,
                Some(("x-goog-api-key".to_owned(), api_key.clone())),
                timeout,
            ))
        }
    }
}

pub(super) fn build_video_download_request(
    route: &VideoProviderRoute,
    endpoint: &CanonicalEndpoint,
    job_id: &str,
    download_url: Option<&str>,
    variant: Option<&str>,
    timeout: Duration,
) -> Result<MediaHttpRequest, MediaError> {
    match route {
        VideoProviderRoute::Xai { .. } => {
            let raw = download_url.ok_or_else(|| {
                MediaError::InvalidResponse("xAI video job completed without video URL".to_owned())
            })?;
            let (validated, host) = validate_public_https_download_url(raw)?;
            Ok(get_req(
                MediaVendor::Xai,
                validated,
                host,
                None,
                None,
                timeout,
            ))
        }
        VideoProviderRoute::OpenAiCompatible { bearer, .. } => {
            validate_video_job_id(job_id)?;
            let suffix = match variant {
                Some(v) => format!("/videos/{job_id}/content?variant={v}"),
                None => format!("/videos/{job_id}/content"),
            };
            Ok(get_req(
                MediaVendor::OpenAi,
                endpoint.url_with_path(&suffix)?,
                endpoint.host.clone(),
                Some(bearer.clone()),
                None,
                timeout,
            ))
        }
        VideoProviderRoute::GoogleVeo { api_key, .. } => {
            let raw = download_url.ok_or_else(|| {
                MediaError::InvalidResponse(
                    "Google Veo operation completed without video URI".to_owned(),
                )
            })?;
            let (validated, host) = validate_public_https_download_url(raw)?;
            let key =
                (host == endpoint.host).then(|| ("x-goog-api-key".to_owned(), api_key.clone()));
            Ok(get_req(
                MediaVendor::GoogleGemini,
                validated,
                host,
                None,
                key,
                timeout,
            ))
        }
        VideoProviderRoute::AnthropicOrCompatible { api_key, .. } => {
            validate_video_job_id(job_id)?;
            let suffix = match variant {
                Some(v) => format!("/videos/{job_id}/content?variant={v}"),
                None => format!("/videos/{job_id}/content"),
            };
            Ok(get_req(
                MediaVendor::AnthropicCompatible,
                endpoint.url_with_path(&suffix)?,
                endpoint.host.clone(),
                None,
                Some(("x-api-key".to_owned(), api_key.clone())),
                timeout,
            ))
        }
    }
}

fn get_req(
    vendor: MediaVendor,
    url: String,
    host: String,
    bearer: Option<SecretString>,
    api_key_header: Option<(String, SecretString)>,
    timeout: Duration,
) -> MediaHttpRequest {
    MediaHttpRequest {
        vendor,
        method: MediaHttpMethod::Get,
        url,
        host,
        bearer,
        api_key_header,
        headers: BTreeMap::new(),
        body: None,
        timeout,
    }
}
