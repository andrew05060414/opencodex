//! Pure Layer-1 vendor stream codecs, framing, and retry/policy classifiers
//! for P15-42 (Ollama-Cloud, WorkBuddy-AI, Command-Code), P15-43 (Kiro AWS
//! EventStream CRC32 & retry/refusal policy), and P15-44 (Zed 4-vendor wrapper).
//!
//! No I/O, clocks, RNG, `unsafe`, or `serde_json`.

mod command_code_stream;
mod kiro_error_classify;
pub mod kiro_eventstream;
mod kiro_eventstream_headers;
pub mod kiro_retry;
pub mod ollama_cloud;
mod ollama_policy;
pub mod redact;
mod remote_policy;
pub mod workbuddy_command;
pub mod zed;

use std::fmt;

/// Explicit byte ceilings for bounded NDJSON/line stream splitting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineLimits {
    pub max_line_bytes: usize,
    pub max_buffer_bytes: usize,
}

impl LineLimits {
    pub const fn new(max_line_bytes: usize, max_buffer_bytes: usize) -> Self {
        Self {
            max_line_bytes,
            max_buffer_bytes,
        }
    }
}

/// Fail-closed error produced by [`BoundedLineSplitter`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineSplitError {
    LineLimitExceeded { actual: usize, limit: usize },
    BufferLimitExceeded { actual: usize, limit: usize },
    InvalidUtf8 { valid_up_to: usize },
    StreamFailed,
}

impl fmt::Display for LineSplitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LineLimitExceeded { actual, limit } => {
                write!(f, "stream line length {actual} exceeded limit {limit}")
            }
            Self::BufferLimitExceeded { actual, limit } => {
                write!(f, "stream residual buffer {actual} exceeded limit {limit}")
            }
            Self::InvalidUtf8 { valid_up_to } => {
                write!(f, "stream contained invalid UTF-8 at byte {valid_up_to}")
            }
            Self::StreamFailed => write!(f, "stream already failed closed"),
        }
    }
}

impl std::error::Error for LineSplitError {}

/// Incremental bounded newline splitter for UTF-8 NDJSON/SSE frames.
///
/// Accepts chunks larger than `max_line_bytes` when every individual line and
/// trailing residual stay within their caps; fails closed on any oversized line,
/// oversized residual, or invalid UTF-8 byte sequence.
#[derive(Debug, Clone)]
pub struct BoundedLineSplitter {
    limits: LineLimits,
    residual: Vec<u8>,
    failed: bool,
}

impl BoundedLineSplitter {
    pub fn new(limits: LineLimits) -> Self {
        Self {
            limits,
            residual: Vec::new(),
            failed: false,
        }
    }

    pub fn limits(&self) -> LineLimits {
        self.limits
    }

    pub fn residual_len(&self) -> usize {
        self.residual.len()
    }

    pub fn push_bytes(&mut self, chunk: &[u8]) -> Result<Vec<String>, LineSplitError> {
        if self.failed {
            return Err(LineSplitError::StreamFailed);
        }
        let mut lines = Vec::new();
        let mut start = 0usize;

        while start < chunk.len() {
            let tail = &chunk[start..];
            if let Some(rel_nl) = tail.iter().position(|&b| b == b'\n') {
                let line = self.assemble_complete_line(&tail[..rel_nl])?;
                lines.push(line);
                start += rel_nl + 1;
            } else {
                let next_len = self.residual.len().saturating_add(tail.len());
                let maybe_split_crlf = self.limits.max_buffer_bytes >= self.limits.max_line_bytes
                    && self.limits.max_line_bytes.checked_add(1) == Some(next_len)
                    && tail.last() == Some(&b'\r');
                if !maybe_split_crlf {
                    if next_len > self.limits.max_buffer_bytes {
                        self.fail_closed();
                        return Err(LineSplitError::BufferLimitExceeded {
                            actual: next_len,
                            limit: self.limits.max_buffer_bytes,
                        });
                    }
                    if next_len > self.limits.max_line_bytes {
                        self.fail_closed();
                        return Err(LineSplitError::LineLimitExceeded {
                            actual: next_len,
                            limit: self.limits.max_line_bytes,
                        });
                    }
                }
                self.residual.extend_from_slice(tail);
                break;
            }
        }
        Ok(lines)
    }

    pub fn finish(&mut self) -> Result<Option<String>, LineSplitError> {
        if self.failed {
            return Err(LineSplitError::StreamFailed);
        }
        if self.residual.is_empty() {
            return Ok(None);
        }
        let mut bytes = std::mem::take(&mut self.residual);
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
        if bytes.len() > self.limits.max_line_bytes {
            self.fail_closed();
            return Err(LineSplitError::LineLimitExceeded {
                actual: bytes.len(),
                limit: self.limits.max_line_bytes,
            });
        }
        let text = String::from_utf8(bytes).map_err(|err| {
            self.fail_closed();
            LineSplitError::InvalidUtf8 {
                valid_up_to: err.utf8_error().valid_up_to(),
            }
        })?;
        Ok(Some(text))
    }

    fn assemble_complete_line(&mut self, seg: &[u8]) -> Result<String, LineSplitError> {
        let seg_clean = seg.strip_suffix(b"\r").unwrap_or(seg);
        let strip_cr_from_residual = seg.is_empty() && self.residual.last() == Some(&b'\r');
        let residual_len = if strip_cr_from_residual {
            self.residual.len() - 1
        } else {
            self.residual.len()
        };
        let total_len = residual_len.saturating_add(seg_clean.len());
        if total_len > self.limits.max_line_bytes {
            self.fail_closed();
            return Err(LineSplitError::LineLimitExceeded {
                actual: total_len,
                limit: self.limits.max_line_bytes,
            });
        }

        if self.residual.is_empty() {
            let text = std::str::from_utf8(seg_clean).map_err(|err| {
                self.fail_closed();
                LineSplitError::InvalidUtf8 {
                    valid_up_to: err.valid_up_to(),
                }
            })?;
            return Ok(text.to_owned());
        }

        let mut buf = std::mem::take(&mut self.residual);
        if strip_cr_from_residual {
            buf.pop();
        }
        buf.extend_from_slice(seg_clean);
        String::from_utf8(buf).map_err(|err| {
            self.fail_closed();
            LineSplitError::InvalidUtf8 {
                valid_up_to: err.utf8_error().valid_up_to(),
            }
        })
    }

    fn fail_closed(&mut self) {
        self.residual.clear();
        self.failed = true;
    }
}
