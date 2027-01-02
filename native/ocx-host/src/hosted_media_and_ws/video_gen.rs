//! Hosted video generation submit, cancellable polling, and bounded download (`P15-45`).

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::secret::redact_text;

use super::budget_guard::{
    CanonicalEndpoint, DEFAULT_MAX_METADATA_JSON_BYTES, HostedMediaBlockerTracker, MediaError,
    MediaTransport, MediaTransportError, SpendGuard, SpendRequest, SpendReservation,
    read_bounded_stream, reject_redirect, sniff_video_format, validate_google_operation_name,
    validate_video_job_id,
};
pub use super::video_codecs::{
    DEFAULT_VIDEO_DOWNLOAD_TIMEOUT, DEFAULT_VIDEO_POLL_REQUEST_TIMEOUT,
    DEFAULT_VIDEO_SUBMIT_TIMEOUT, DEFAULT_VIDEO_TOTAL_TIMEOUT, GOOGLE_DEFAULT_VIDEO_MODEL,
    VideoArtifact, VideoGenRequest, VideoGenResponse, VideoPollConfig, VideoPollState,
    VideoProviderRoute, XAI_DEFAULT_VIDEO_MODEL, openai_video_size,
};
use super::video_codecs::{
    OPENAI_CONTENT_VARIANTS, build_video_download_request, build_video_poll_request,
    build_video_submit_request, resolve_video_endpoint,
};

pub struct VideoGenClient {
    transport: Arc<dyn MediaTransport>,
    spend_guard: Arc<dyn SpendGuard>,
    blocker: Arc<HostedMediaBlockerTracker>,
}

impl VideoGenClient {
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

    pub async fn generate_and_poll(
        &self,
        route: &VideoProviderRoute,
        request: &VideoGenRequest,
        poll_config: &VideoPollConfig,
        cancel: CancellationToken,
    ) -> Result<VideoGenResponse, MediaError> {
        if cancel.is_cancelled() {
            return Err(MediaError::Cancelled);
        }
        if request.prompt.trim().is_empty() && request.first_frame_image.is_none() {
            return Err(MediaError::InvalidRequest(
                "video prompt or first_frame_image is required".to_owned(),
            ));
        }
        if let Some(secs) = request.duration_seconds
            && !(1..=15).contains(&secs)
        {
            return Err(MediaError::InvalidRequest(
                "duration must be between 1 and 15 seconds".to_owned(),
            ));
        }
        if let Some(variant) = &request.content_variant
            && !OPENAI_CONTENT_VARIANTS.contains(&variant.as_str())
        {
            return Err(MediaError::InvalidRequest(
                "unsupported video content variant".to_owned(),
            ));
        }

        let endpoint = resolve_video_endpoint(route)?;
        let submit_req = build_video_submit_request(route, &endpoint, request)?;
        let vendor = route.vendor();
        let spend_req = SpendRequest {
            request_id: request.request_id.clone(),
            vendor,
            operation: "video_submit",
            estimated_microdollars: request.estimated_microdollars,
            max_artifact_bytes: request.max_artifact_bytes,
        };
        let mut reservation = SpendReservation::acquire(Arc::clone(&self.spend_guard), &spend_req)?;
        let _job_guard = self.blocker.enter_job();

        reservation.mark_dispatched();
        let submit_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                reservation.mark_uncertain();
                return Err(MediaError::Cancelled);
            }
            res = self.transport.send(submit_req, cancel.clone()) => res,
        };
        let (submit_meta, submit_stream) = match submit_res {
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
                    operation: "video_submit",
                    detail: redact_text(&detail),
                });
            }
        };

        if let Err(err) = reject_redirect(submit_meta.status) {
            let mut s = submit_stream;
            s.abort();
            reservation.mark_uncertain();
            return Err(err);
        }

        let submit_bytes = match read_bounded_stream(
            &submit_meta,
            submit_stream,
            DEFAULT_MAX_METADATA_JSON_BYTES,
            &cancel,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(MediaError::PollTimeout) => {
                reservation.mark_uncertain();
                return Err(MediaError::UncertainPaidGeneration {
                    vendor,
                    operation: "video_submit",
                    detail: "timed out reading video submit response".to_owned(),
                });
            }
            Err(MediaError::InvalidResponse(detail)) => {
                reservation.mark_uncertain();
                return Err(MediaError::UncertainPaidGeneration {
                    vendor,
                    operation: "video_submit",
                    detail,
                });
            }
            Err(err) => {
                reservation.mark_uncertain();
                return Err(err);
            }
        };

        if !(200..300).contains(&submit_meta.status) {
            if (400..500).contains(&submit_meta.status) {
                reservation.release_pre_send();
            } else {
                reservation.mark_uncertain();
            }
            return Err(MediaError::UpstreamStatus {
                status: submit_meta.status,
                detail: extract_error_detail(&submit_bytes),
            });
        }

        let job_id = match parse_submit_job_id(route, &submit_bytes) {
            Ok(id) => id,
            Err(err) => {
                reservation.mark_uncertain();
                return Err(err);
            }
        };

        let (polls_executed, download_url) = match self
            .poll_until_done(route, &endpoint, &job_id, poll_config, &cancel)
            .await
        {
            Ok(result) => result,
            Err(err) => {
                reservation.mark_uncertain();
                return Err(err);
            }
        };

        let artifact = match self
            .download_video(
                route,
                &endpoint,
                &job_id,
                download_url.as_deref(),
                request.content_variant.as_deref(),
                request.max_artifact_bytes,
                poll_config.download_timeout,
                &cancel,
            )
            .await
        {
            Ok(art) => art,
            Err(err) => {
                reservation.mark_uncertain();
                return Err(err);
            }
        };

        reservation.commit(request.estimated_microdollars);
        Ok(VideoGenResponse {
            vendor,
            job_id,
            polls_executed,
            artifact,
        })
    }

    async fn poll_until_done(
        &self,
        route: &VideoProviderRoute,
        endpoint: &CanonicalEndpoint,
        job_id: &str,
        cfg: &VideoPollConfig,
        cancel: &CancellationToken,
    ) -> Result<(usize, Option<String>), MediaError> {
        let start = Instant::now();
        let mut interval = cfg.initial_interval.max(Duration::from_millis(1));
        let max_interval = cfg.max_interval.max(interval);
        let mut polls = 0usize;

        loop {
            if cancel.is_cancelled() {
                return Err(MediaError::Cancelled);
            }
            if start.elapsed() >= cfg.total_timeout {
                return Err(MediaError::PollTimeout);
            }

            let poll_req =
                build_video_poll_request(route, endpoint, job_id, cfg.poll_request_timeout)?;
            polls += 1;
            let poll_send = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MediaError::Cancelled),
                res = self.transport.send(poll_req, cancel.clone()) => res,
            };

            match poll_send {
                Ok((meta, stream)) => {
                    if let Err(err) = reject_redirect(meta.status) {
                        let mut s = stream;
                        s.abort();
                        return Err(err);
                    }
                    let bytes =
                        read_bounded_stream(&meta, stream, DEFAULT_MAX_METADATA_JSON_BYTES, cancel)
                            .await?;
                    if !(200..300).contains(&meta.status) {
                        if (400..500).contains(&meta.status) && meta.status != 429 {
                            return Err(MediaError::UpstreamStatus {
                                status: meta.status,
                                detail: extract_error_detail(&bytes),
                            });
                        }
                    } else {
                        match parse_poll_state(route, &bytes)? {
                            VideoPollState::Done { download_url } => {
                                return Ok((polls, download_url));
                            }
                            VideoPollState::Failed { code, detail } => {
                                return Err(MediaError::PollFailed { code, detail });
                            }
                            VideoPollState::Expired => return Err(MediaError::PollExpired),
                            VideoPollState::Processing { .. } => {}
                        }
                    }
                }
                Err(MediaTransportError::Cancelled) => return Err(MediaError::Cancelled),
                Err(_) => {}
            }

            let remaining = cfg.total_timeout.saturating_sub(start.elapsed());
            if remaining.is_zero() {
                return Err(MediaError::PollTimeout);
            }
            let sleep_for = interval.min(remaining);
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(MediaError::Cancelled),
                _ = tokio::time::sleep(sleep_for) => {}
            }
            let grown_ms = (((interval.as_millis() as f64) * 1.5).ceil() as u64).max(1);
            interval = Duration::from_millis(grown_ms).min(max_interval);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_video(
        &self,
        route: &VideoProviderRoute,
        endpoint: &CanonicalEndpoint,
        job_id: &str,
        download_url: Option<&str>,
        variant: Option<&str>,
        max_artifact_bytes: usize,
        timeout: Duration,
        cancel: &CancellationToken,
    ) -> Result<VideoArtifact, MediaError> {
        let req =
            build_video_download_request(route, endpoint, job_id, download_url, variant, timeout)?;
        let send_res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(MediaError::Cancelled),
            res = self.transport.send(req, cancel.clone()) => res,
        };
        let (meta, stream) = send_res.map_err(|err| match err {
            MediaTransportError::Cancelled => MediaError::Cancelled,
            MediaTransportError::PreSendConnect(m)
            | MediaTransportError::UncertainAfterSend(m)
            | MediaTransportError::Protocol(m) => MediaError::UncertainPaidGeneration {
                vendor: route.vendor(),
                operation: "video_download",
                detail: redact_text(&m),
            },
        })?;
        if let Err(err) = reject_redirect(meta.status) {
            let mut s = stream;
            s.abort();
            return Err(err);
        }
        if !(200..300).contains(&meta.status) {
            let mut s = stream;
            s.abort();
            return Err(MediaError::UpstreamStatus {
                status: meta.status,
                detail: "video content download failed".to_owned(),
            });
        }
        let bytes = read_bounded_stream(&meta, stream, max_artifact_bytes, cancel).await?;
        let format = sniff_video_format(&bytes).ok_or_else(|| {
            MediaError::InvalidArtifactFormat(
                "unrecognized video format (expected MP4 or WebM magic)".to_owned(),
            )
        })?;
        Ok(VideoArtifact { bytes, format })
    }
}

fn parse_submit_job_id(route: &VideoProviderRoute, body: &[u8]) -> Result<String, MediaError> {
    let payload: Value = serde_json::from_slice(body).map_err(|_| {
        MediaError::InvalidResponse("video submit returned invalid JSON".to_owned())
    })?;
    match route {
        VideoProviderRoute::GoogleVeo { .. } => {
            let name = payload.get("name").and_then(Value::as_str).ok_or_else(|| {
                MediaError::InvalidResponse("Google Veo submit missing operation name".to_owned())
            })?;
            validate_google_operation_name(name)?;
            Ok(name.to_owned())
        }
        _ => {
            let id = payload
                .get("request_id")
                .or_else(|| payload.get("id"))
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    MediaError::InvalidResponse("video submit did not return a job id".to_owned())
                })?;
            validate_video_job_id(id)?;
            Ok(id.to_owned())
        }
    }
}

fn parse_poll_state(route: &VideoProviderRoute, body: &[u8]) -> Result<VideoPollState, MediaError> {
    let payload: Value = serde_json::from_slice(body)
        .map_err(|_| MediaError::InvalidResponse("video poll returned invalid JSON".to_owned()))?;
    if matches!(route, VideoProviderRoute::GoogleVeo { .. }) {
        if payload.get("done").and_then(Value::as_bool) != Some(true) {
            return Ok(VideoPollState::Processing { progress: None });
        }
        if let Some(err) = payload.get("error") {
            return Ok(VideoPollState::Failed {
                code: err
                    .get("code")
                    .map(|c| sanitize_bounded_text(&c.to_string(), 64)),
                detail: sanitize_bounded_text(
                    err.get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("veo operation failed"),
                    200,
                ),
            });
        }
        let uri = payload
            .get("response")
            .and_then(|r| r.get("generateVideoResponse"))
            .and_then(|g| g.get("generatedSamples"))
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|s| s.get("video"))
            .and_then(|v| v.get("uri"))
            .and_then(Value::as_str)
            .map(ToOwned::to_owned);
        return Ok(VideoPollState::Done { download_url: uri });
    }

    let raw = payload
        .get("status")
        .or_else(|| payload.get("state"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    let progress = payload
        .get("progress")
        .and_then(Value::as_u64)
        .and_then(|p| u8::try_from(p).ok());
    match raw.as_str() {
        "done" | "completed" | "succeeded" => {
            let url = payload
                .get("video")
                .and_then(|v| v.get("url"))
                .and_then(Value::as_str)
                .or_else(|| {
                    payload
                        .get("videos")
                        .and_then(Value::as_array)
                        .and_then(|a| a.first())
                        .and_then(|v| v.get("url"))
                        .and_then(Value::as_str)
                })
                .map(ToOwned::to_owned);
            Ok(VideoPollState::Done { download_url: url })
        }
        "failed" | "error" | "cancelled" | "canceled" => Ok(VideoPollState::Failed {
            code: payload
                .get("error")
                .and_then(|e| e.get("code"))
                .and_then(Value::as_str)
                .map(|s| sanitize_bounded_text(s, 64)),
            detail: sanitize_bounded_text(
                payload
                    .get("error")
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("video generation failed"),
                200,
            ),
        }),
        "expired" | "timeout" => Ok(VideoPollState::Expired),
        _ => Ok(VideoPollState::Processing { progress }),
    }
}

fn sanitize_bounded_text(raw: &str, max_chars: usize) -> String {
    let scrubbed = redact_text(raw);
    scrubbed.chars().take(max_chars).collect()
}

fn extract_error_detail(body: &[u8]) -> String {
    let raw = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| {
            v.get("error")
                .and_then(|e| e.get("message").and_then(Value::as_str))
                .or_else(|| v.get("message").and_then(Value::as_str))
                .map(|s| s.chars().take(200).collect::<String>())
        })
        .unwrap_or_else(|| "upstream rejected video request".to_owned());
    redact_text(&raw)
}
