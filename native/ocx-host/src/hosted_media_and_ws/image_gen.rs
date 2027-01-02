//! Hosted image generation orchestration behind `MediaTransport` + `SpendGuard` (`P15-45`).

use std::sync::Arc;

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::secret::redact_text;

use super::budget_guard::{
    HostedMediaBlockerTracker, ImageFormat, MediaError, MediaTransport, MediaTransportError,
    SpendGuard, SpendRequest, SpendReservation, decode_strict_base64, read_bounded_stream,
    reject_redirect, sniff_image_format, validate_public_https_download_url,
};
use super::image_codecs::build_image_http_request;
pub use super::image_codecs::{
    CCA_IMAGE_MODEL, DEFAULT_IMAGE_TIMEOUT, GeneratedImage, ImageGenRequest, ImageGenResponse,
    ImageProviderRoute, XAI_DEFAULT_IMAGE_MODEL, XAI_MAX_EDIT_IMAGES,
};

const GEMINI_BLOCKING_FINISH_REASONS: [&str; 5] = [
    "SAFETY",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "RECITATION",
];

pub struct ImageGenClient {
    transport: Arc<dyn MediaTransport>,
    spend_guard: Arc<dyn SpendGuard>,
    blocker: Arc<HostedMediaBlockerTracker>,
}

impl ImageGenClient {
    pub fn new(
        transport: Arc<dyn MediaTransport>,
        spend_guard: Arc<dyn SpendGuard>,
        blocker: Arc<HostedMediaBlockerTracker>,
    ) -> Self {
        Self {
            transport,
            spend_guard,
            blocker,
        }
    }

    pub fn blocker_tracker(&self) -> &Arc<HostedMediaBlockerTracker> {
        &self.blocker
    }

    pub async fn generate(
        &self,
        route: &ImageProviderRoute,
        request: &ImageGenRequest,
        cancel: CancellationToken,
    ) -> Result<ImageGenResponse, MediaError> {
        if cancel.is_cancelled() {
            return Err(MediaError::Cancelled);
        }
        if request.prompt.trim().is_empty() {
            return Err(MediaError::InvalidRequest(
                "prompt is required and must not be empty".to_owned(),
            ));
        }
        if request.count == 0 || request.count > 4 {
            return Err(MediaError::InvalidRequest(
                "image count n must be between 1 and 4".to_owned(),
            ));
        }

        let (http_req, effective_model) = build_image_http_request(route, request)?;
        let vendor = route.vendor();
        let spend_req = SpendRequest {
            request_id: request.request_id.clone(),
            vendor,
            operation: "image_generate",
            estimated_microdollars: request.estimated_microdollars,
            max_artifact_bytes: request.max_artifact_bytes,
        };
        let mut reservation = SpendReservation::acquire(Arc::clone(&self.spend_guard), &spend_req)?;
        let _job_guard = self.blocker.enter_job();

        reservation.mark_dispatched();
        let send_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                reservation.mark_uncertain();
                return Err(MediaError::Cancelled);
            }
            res = self.transport.send(http_req, cancel.clone()) => res,
        };
        let (meta, stream) = match send_res {
            Ok(resp) => resp,
            Err(MediaTransportError::PreSendConnect(msg)) => {
                reservation.release_pre_send();
                return Err(MediaError::PreSendTransport(redact_text(&msg)));
            }
            Err(MediaTransportError::Cancelled) => {
                reservation.mark_uncertain();
                return Err(MediaError::Cancelled);
            }
            Err(
                MediaTransportError::UncertainAfterSend(detail)
                | MediaTransportError::Protocol(detail),
            ) => {
                reservation.mark_uncertain();
                return Err(MediaError::UncertainPaidGeneration {
                    vendor,
                    operation: "image_generate",
                    detail: redact_text(&detail),
                });
            }
        };

        if let Err(err) = reject_redirect(meta.status) {
            let mut s = stream;
            s.abort();
            reservation.mark_uncertain();
            return Err(err);
        }

        let body_bytes =
            match read_bounded_stream(&meta, stream, request.max_artifact_bytes, &cancel).await {
                Ok(bytes) => bytes,
                Err(MediaError::PollTimeout) => {
                    reservation.mark_uncertain();
                    return Err(MediaError::UncertainPaidGeneration {
                        vendor,
                        operation: "image_generate",
                        detail: "timed out reading image response stream".to_owned(),
                    });
                }
                Err(MediaError::InvalidResponse(detail)) => {
                    reservation.mark_uncertain();
                    return Err(MediaError::UncertainPaidGeneration {
                        vendor,
                        operation: "image_generate",
                        detail,
                    });
                }
                Err(err) => {
                    reservation.mark_uncertain();
                    return Err(err);
                }
            };

        if !(200..300).contains(&meta.status) {
            if (400..500).contains(&meta.status) {
                reservation.release_pre_send();
            } else {
                reservation.mark_uncertain();
            }
            return Err(MediaError::UpstreamStatus {
                status: meta.status,
                detail: extract_safe_error_message(&body_bytes),
            });
        }

        let images = match parse_image_response(route, &body_bytes, request.max_artifact_bytes) {
            Ok(imgs) => imgs,
            Err(err @ MediaError::SafetyBlocked { .. }) => {
                reservation.release_pre_send();
                return Err(err);
            }
            Err(err) => {
                reservation.mark_uncertain();
                return Err(err);
            }
        };
        reservation.commit(request.estimated_microdollars);
        Ok(ImageGenResponse {
            vendor,
            model: effective_model,
            images,
        })
    }
}

fn parse_image_response(
    route: &ImageProviderRoute,
    body_bytes: &[u8],
    max_artifact_bytes: usize,
) -> Result<Vec<GeneratedImage>, MediaError> {
    let payload: Value = serde_json::from_slice(body_bytes)
        .map_err(|_| MediaError::InvalidResponse("response was not valid JSON".to_owned()))?;
    match route {
        ImageProviderRoute::GoogleGeminiCca { .. } => {
            parse_gemini_cca_images(&payload, max_artifact_bytes)
        }
        ImageProviderRoute::GoogleImagen { .. } => {
            parse_google_imagen_images(&payload, max_artifact_bytes)
        }
        _ => parse_openai_or_xai_images(&payload, max_artifact_bytes),
    }
}

fn decode_inline_image(
    b64: &str,
    remaining_bytes: usize,
) -> Result<(Vec<u8>, ImageFormat), MediaError> {
    let bytes = decode_strict_base64(b64, remaining_bytes)?;
    let format = sniff_image_format(&bytes).ok_or_else(|| {
        MediaError::InvalidArtifactFormat("unrecognized image magic bytes".to_owned())
    })?;
    Ok((bytes, format))
}

fn parse_openai_or_xai_images(
    payload: &Value,
    max_artifact_bytes: usize,
) -> Result<Vec<GeneratedImage>, MediaError> {
    let items = payload
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| MediaError::InvalidResponse("missing data array".to_owned()))?;
    let mut out = Vec::with_capacity(items.len());
    let mut spent = 0usize;
    for entry in items {
        let revised_prompt = entry
            .get("revised_prompt")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        if let Some(b64) = entry.get("b64_json").and_then(Value::as_str) {
            let (bytes, format) =
                decode_inline_image(b64, max_artifact_bytes.saturating_sub(spent))?;
            spent = spent.saturating_add(bytes.len());
            out.push(GeneratedImage {
                bytes: Some(bytes),
                format: Some(format),
                url: None,
                revised_prompt,
            });
        } else if let Some(url) = entry.get("url").and_then(Value::as_str) {
            let (validated_url, _) = validate_public_https_download_url(url)?;
            out.push(GeneratedImage {
                bytes: None,
                format: None,
                url: Some(validated_url),
                revised_prompt,
            });
        }
    }
    if out.is_empty() {
        return Err(MediaError::InvalidResponse(
            "image response contained no usable images".to_owned(),
        ));
    }
    Ok(out)
}

fn parse_gemini_cca_images(
    payload: &Value,
    max_artifact_bytes: usize,
) -> Result<Vec<GeneratedImage>, MediaError> {
    let root = payload.get("response").unwrap_or(payload);
    if let Some(reason) = root
        .get("promptFeedback")
        .and_then(|f| f.get("blockReason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let safe_reason: String = redact_text(reason).chars().take(64).collect();
        return Err(MediaError::SafetyBlocked {
            reason: format!("promptFeedback.blockReason:{safe_reason}"),
        });
    }
    let candidate = root
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|c| c.first())
        .ok_or_else(|| MediaError::InvalidResponse("missing Gemini candidates".to_owned()))?;
    if let Some(finish) = candidate.get("finishReason").and_then(Value::as_str)
        && GEMINI_BLOCKING_FINISH_REASONS.contains(&finish)
    {
        return Err(MediaError::SafetyBlocked {
            reason: format!("finishReason:{finish}"),
        });
    }
    let parts = candidate
        .get("content")
        .and_then(|c| c.get("parts"))
        .and_then(Value::as_array)
        .ok_or_else(|| MediaError::InvalidResponse("missing Gemini parts array".to_owned()))?;
    let mut out = Vec::new();
    let mut spent = 0usize;
    for part in parts {
        let data = part
            .get("inlineData")
            .or_else(|| part.get("inline_data"))
            .and_then(|d| d.get("data"))
            .and_then(Value::as_str);
        if let Some(b64) = data {
            let (bytes, format) =
                decode_inline_image(b64, max_artifact_bytes.saturating_sub(spent))?;
            spent = spent.saturating_add(bytes.len());
            out.push(GeneratedImage {
                bytes: Some(bytes),
                format: Some(format),
                url: None,
                revised_prompt: None,
            });
        }
    }
    if out.is_empty() {
        return Err(MediaError::InvalidResponse(
            "Gemini image response had no inline image data".to_owned(),
        ));
    }
    Ok(out)
}

fn parse_google_imagen_images(
    payload: &Value,
    max_artifact_bytes: usize,
) -> Result<Vec<GeneratedImage>, MediaError> {
    let predictions = payload
        .get("predictions")
        .and_then(Value::as_array)
        .ok_or_else(|| MediaError::InvalidResponse("missing Imagen predictions".to_owned()))?;
    let mut out = Vec::new();
    let mut spent = 0usize;
    for entry in predictions {
        if let Some(b64) = entry.get("bytesBase64Encoded").and_then(Value::as_str) {
            let (bytes, format) =
                decode_inline_image(b64, max_artifact_bytes.saturating_sub(spent))?;
            spent = spent.saturating_add(bytes.len());
            out.push(GeneratedImage {
                bytes: Some(bytes),
                format: Some(format),
                url: None,
                revised_prompt: None,
            });
        }
    }
    if out.is_empty() {
        return Err(MediaError::InvalidResponse(
            "Imagen response had no predictions".to_owned(),
        ));
    }
    Ok(out)
}

fn extract_safe_error_message(body: &[u8]) -> String {
    let raw = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").and_then(Value::as_str))
                .or_else(|| v.get("message").and_then(Value::as_str))
                .map(|s| s.chars().take(200).collect::<String>())
        })
        .unwrap_or_else(|| "upstream rejected image request".to_owned());
    redact_text(&raw)
}
