//! Canonical media host pinning, redirect blocking, strict RFC 4648 base64
//! decoding, magic-byte sniffing, and job-ID validation (`P15-45`).

use std::collections::BTreeSet;
use std::fmt;
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::secret::{redact_text, redact_url_userinfo};
use crate::security::is_restricted_hostname;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaVendor {
    OpenAi,
    Xai,
    GoogleGemini,
    AnthropicCompatible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
    Gif,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoFormat {
    Mp4,
    Webm,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpendError {
    BudgetExceeded {
        requested_microdollars: u64,
        available_microdollars: u64,
    },
    ZeroCapRefused,
    Rejected(String),
}

impl fmt::Display for SpendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BudgetExceeded {
                requested_microdollars,
                available_microdollars,
            } => write!(
                f,
                "hosted media spend budget exceeded: requested {requested_microdollars}u$, available {available_microdollars}u$"
            ),
            Self::ZeroCapRefused => f.write_str("hosted media artifact byte cap must be non-zero"),
            Self::Rejected(msg) => f.write_str(&redact_text(msg)),
        }
    }
}

impl std::error::Error for SpendError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaError {
    InvalidRequest(String),
    UnsupportedVendorCapability {
        vendor: MediaVendor,
        detail: String,
    },
    UnpinnedHost {
        vendor: MediaVendor,
        host: String,
    },
    RedirectBlocked {
        status: u16,
    },
    SpendDenied(SpendError),
    PreSendTransport(String),
    UncertainPaidGeneration {
        vendor: MediaVendor,
        operation: &'static str,
        detail: String,
    },
    UpstreamStatus {
        status: u16,
        detail: String,
    },
    SafetyBlocked {
        reason: String,
    },
    ArtifactTooLarge {
        limit: usize,
        observed: usize,
    },
    InvalidArtifactFormat(String),
    InvalidResponse(String),
    PollExpired,
    PollFailed {
        code: Option<String>,
        detail: String,
    },
    PollTimeout,
    Cancelled,
}

impl MediaError {
    pub fn retry_allowed(&self) -> bool {
        matches!(self, Self::PreSendTransport(_))
    }

    pub fn status_code(&self) -> u16 {
        match self {
            Self::InvalidRequest(_)
            | Self::UnsupportedVendorCapability { .. }
            | Self::SafetyBlocked { .. } => 400,
            Self::SpendDenied(_) => 402,
            Self::UnpinnedHost { .. } | Self::RedirectBlocked { .. } => 403,
            Self::Cancelled => 499,
            Self::UpstreamStatus { status, .. } if (400..500).contains(status) => *status,
            Self::PollTimeout => 504,
            Self::PreSendTransport(_)
            | Self::UncertainPaidGeneration { .. }
            | Self::UpstreamStatus { .. }
            | Self::ArtifactTooLarge { .. }
            | Self::InvalidArtifactFormat(_)
            | Self::InvalidResponse(_)
            | Self::PollExpired
            | Self::PollFailed { .. } => 502,
        }
    }
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let raw = match self {
            Self::InvalidRequest(msg) => format!("invalid hosted media request: {msg}"),
            Self::UnsupportedVendorCapability { vendor, detail } => {
                format!("unsupported hosted media capability for {vendor:?}: {detail}")
            }
            Self::UnpinnedHost { vendor, host } => {
                format!("refused unpinned host '{host}' for vendor {vendor:?}")
            }
            Self::RedirectBlocked { status } => {
                format!("blocked {status} redirect on credentialed media request")
            }
            Self::SpendDenied(err) => format!("spend guard refused request: {err}"),
            Self::PreSendTransport(msg) => format!("pre-send transport error: {msg}"),
            Self::UncertainPaidGeneration {
                vendor,
                operation,
                detail,
            } => format!(
                "uncertain paid generation ({vendor:?}/{operation}); 0 retries performed: {detail}"
            ),
            Self::UpstreamStatus { status, detail } => {
                format!("upstream media API returned {status}: {detail}")
            }
            Self::SafetyBlocked { reason } => format!("blocked by safety filter: {reason}"),
            Self::ArtifactTooLarge { limit, observed } => {
                format!("media artifact exceeded {limit} byte cap (observed {observed} bytes)")
            }
            Self::InvalidArtifactFormat(msg) => format!("invalid media artifact: {msg}"),
            Self::InvalidResponse(msg) => format!("invalid media upstream response: {msg}"),
            Self::PollExpired => "video generation expired".to_owned(),
            Self::PollFailed { code, detail } => {
                format!("video generation failed (code={code:?}): {detail}")
            }
            Self::PollTimeout => "video generation timed out".to_owned(),
            Self::Cancelled => "hosted media request cancelled".to_owned(),
        };
        f.write_str(&redact_text(&raw))
    }
}

impl std::error::Error for MediaError {}

#[derive(Debug, Clone, Default)]
pub struct CompatibleHostAllowlist {
    hosts: BTreeSet<String>,
}

impl CompatibleHostAllowlist {
    pub fn new<I, S>(hosts: I) -> Result<Self, MediaError>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut normalized = BTreeSet::new();
        for raw in hosts {
            normalized.insert(normalize_public_https_host(raw.as_ref())?);
        }
        Ok(Self { hosts: normalized })
    }

    pub fn contains(&self, normalized_host: &str) -> bool {
        self.hosts.contains(normalized_host)
    }
}

fn is_numeric_or_hex_label(label: &str) -> bool {
    if label.bytes().all(|b| b.is_ascii_digit()) {
        return true;
    }
    if let Some(hex) = label.strip_prefix("0x") {
        return !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    false
}

fn validate_safe_path_segments(path: &str) -> Result<(), MediaError> {
    if path.is_empty() {
        return Ok(());
    }
    if !path.starts_with('/')
        || path.contains('\\')
        || path.contains('%')
        || path.contains("//")
        || path.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(MediaError::InvalidRequest(
            "invalid endpoint path".to_owned(),
        ));
    }
    for segment in path.trim_start_matches('/').split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(MediaError::InvalidRequest(
                "invalid path segment in endpoint".to_owned(),
            ));
        }
    }
    Ok(())
}

fn normalize_public_https_host(raw_host: &str) -> Result<String, MediaError> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty()
        || trimmed.ends_with('.')
        || trimmed.contains(':')
        || trimmed.contains('[')
        || trimmed.contains(']')
        || trimmed.contains('\\')
        || trimmed.contains('%')
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        || trimmed.parse::<IpAddr>().is_ok()
    {
        return Err(MediaError::InvalidRequest(format!(
            "invalid host '{trimmed}'"
        )));
    }
    let ascii = idna::domain_to_ascii(trimmed)
        .map_err(|_| MediaError::InvalidRequest(format!("invalid IDNA host '{trimmed}'")))?
        .to_ascii_lowercase();
    if ascii.is_empty()
        || ascii.len() > 253
        || ascii.ends_with('.')
        || ascii.parse::<IpAddr>().is_ok()
        || is_restricted_hostname(&ascii)
    {
        return Err(MediaError::InvalidRequest(format!(
            "restricted host '{ascii}'"
        )));
    }
    let labels: Vec<&str> = ascii.split('.').collect();
    if labels.len() < 2 {
        return Err(MediaError::InvalidRequest(format!(
            "single-label host '{ascii}' is not allowed"
        )));
    }
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(MediaError::InvalidRequest(format!(
                "invalid DNS label in host '{ascii}'"
            )));
        }
    }
    // Reject numeric/hex TLDs and all-numeric/octal/hex dotted forms (IPv4 SSRF obfuscation).
    if labels
        .last()
        .is_some_and(|tld| is_numeric_or_hex_label(tld))
        || labels.iter().all(|l| is_numeric_or_hex_label(l))
    {
        return Err(MediaError::InvalidRequest(format!(
            "numeric or IP-like host '{ascii}' is not allowed"
        )));
    }
    Ok(ascii)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalEndpoint {
    pub vendor: MediaVendor,
    pub host: String,
    pub base_url: String,
}

impl CanonicalEndpoint {
    pub fn parse_and_pin(
        vendor: MediaVendor,
        raw_base_url: &str,
        allowlist: Option<&CompatibleHostAllowlist>,
    ) -> Result<Self, MediaError> {
        let trimmed = raw_base_url.trim().trim_end_matches('/');
        let safe = redact_url_userinfo(trimmed);
        if trimmed.contains('#')
            || trimmed.contains('?')
            || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(MediaError::InvalidRequest(format!(
                "invalid media base URL '{safe}'"
            )));
        }
        let Some(rest) = trimmed.strip_prefix("https://") else {
            return Err(MediaError::UnpinnedHost { vendor, host: safe });
        };
        let (authority, path) = match rest.find(['/', '\\']) {
            Some(idx) => (&rest[..idx], &rest[idx..]),
            None => (rest, ""),
        };
        if authority.is_empty() || authority.contains('@') {
            return Err(MediaError::UnpinnedHost {
                vendor,
                host: redact_url_userinfo(authority),
            });
        }
        validate_safe_path_segments(path)?;
        let raw_host = match authority.rsplit_once(':') {
            Some((h, "443")) => h,
            Some(_) => {
                return Err(MediaError::UnpinnedHost {
                    vendor,
                    host: authority.to_owned(),
                });
            }
            None => authority,
        };
        let host = normalize_public_https_host(raw_host).map_err(|_| MediaError::UnpinnedHost {
            vendor,
            host: raw_host.to_owned(),
        })?;

        let allowed = match vendor {
            MediaVendor::OpenAi => matches!(host.as_str(), "api.openai.com" | "chatgpt.com"),
            MediaVendor::Xai => host == "api.x.ai",
            MediaVendor::GoogleGemini => matches!(
                host.as_str(),
                "generativelanguage.googleapis.com" | "daily-cloudcode-pa.googleapis.com"
            ),
            MediaVendor::AnthropicCompatible => {
                if host == "api.anthropic.com" {
                    return Err(MediaError::UnsupportedVendorCapability {
                        vendor,
                        detail: "api.anthropic.com has no native hosted media generation endpoint"
                            .to_owned(),
                    });
                }
                allowlist.is_some_and(|list| list.contains(&host))
            }
        };
        if !allowed {
            return Err(MediaError::UnpinnedHost { vendor, host });
        }

        Ok(Self {
            vendor,
            host: host.clone(),
            base_url: format!("https://{host}{path}"),
        })
    }

    pub fn url_with_path(&self, suffix: &str) -> Result<String, MediaError> {
        if !suffix.starts_with('/')
            || suffix.contains('#')
            || suffix.contains('\\')
            || suffix.bytes().any(|b| b <= 0x20 || b == 0x7f)
        {
            return Err(MediaError::InvalidRequest(
                "invalid endpoint path".to_owned(),
            ));
        }
        let (path_only, _query) = suffix.split_once('?').unwrap_or((suffix, ""));
        validate_safe_path_segments(path_only)?;
        Ok(format!("{}{}", self.base_url, suffix))
    }

    pub fn url_with_v1_path(&self, suffix: &str) -> Result<String, MediaError> {
        let trimmed = self.base_url.trim_end_matches("/v1");
        let ep = Self {
            vendor: self.vendor,
            host: self.host.clone(),
            base_url: trimmed.to_owned(),
        };
        ep.url_with_path(suffix)
    }
}

/// Validates and canonicalizes a public HTTPS download URL, returning
/// `(normalized_url, normalized_host)` with IDNA ASCII host pinned.
pub fn validate_public_https_download_url(raw_url: &str) -> Result<(String, String), MediaError> {
    let trimmed = raw_url.trim();
    if trimmed.contains('#')
        || trimmed.contains('\\')
        || trimmed.bytes().any(|b| b <= 0x20 || b == 0x7f)
    {
        return Err(MediaError::InvalidRequest(
            "invalid download URL".to_owned(),
        ));
    }
    let Some(rest) = trimmed.strip_prefix("https://") else {
        return Err(MediaError::InvalidRequest(
            "download URL must use https://".to_owned(),
        ));
    };
    let (authority, tail) = match rest.find(['/', '?']) {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, ""),
    };
    if authority.is_empty() || authority.contains('@') {
        return Err(MediaError::InvalidRequest(
            "download URL contains empty or credentialed authority".to_owned(),
        ));
    }
    let raw_host = match authority.rsplit_once(':') {
        Some((h, "443")) => h,
        Some(_) => {
            return Err(MediaError::InvalidRequest(
                "download URL must use standard HTTPS port 443".to_owned(),
            ));
        }
        None => authority,
    };
    let host = normalize_public_https_host(raw_host)?;
    Ok((format!("https://{host}{tail}"), host))
}

pub fn reject_redirect(status: u16) -> Result<(), MediaError> {
    if (300..400).contains(&status) {
        return Err(MediaError::RedirectBlocked { status });
    }
    Ok(())
}

pub fn validate_video_job_id(id: &str) -> Result<(), MediaError> {
    if id.is_empty()
        || id.len() > 256
        || id == "."
        || id == ".."
        || id
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'/' | b'\\' | b'?' | b'#' | b'%'))
    {
        return Err(MediaError::InvalidRequest(
            "video job id is not usable".to_owned(),
        ));
    }
    Ok(())
}

pub fn validate_google_operation_name(name: &str) -> Result<(), MediaError> {
    if name.is_empty()
        || name.len() > 512
        || name.starts_with('/')
        || name.ends_with('/')
        || name
            .bytes()
            .any(|b| b <= 0x20 || b == 0x7f || matches!(b, b'\\' | b'?' | b'#' | b'%'))
    {
        return Err(MediaError::InvalidRequest(
            "invalid Google operation name".to_owned(),
        ));
    }
    for segment in name.split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(MediaError::InvalidRequest(
                "invalid path segment in Google operation name".to_owned(),
            ));
        }
    }
    Ok(())
}
