//! Pure-Rust AWS EventStream binary frame encoder/decoder and IEEE 802.3 CRC32
//! matching `src/lib/eventstream-decoder.ts` (P15-43).

use std::collections::BTreeMap;
use std::fmt;

use crate::vendor_streams::kiro_eventstream_headers::parse_headers;

pub const PRELUDE_LEN: usize = 8;
pub const PRELUDE_CRC_LEN: usize = 4;
pub const HEADER_BLOCK_OFFSET: usize = PRELUDE_LEN + PRELUDE_CRC_LEN;
pub const MESSAGE_CRC_LEN: usize = 4;
pub const MIN_MESSAGE_LEN: usize = HEADER_BLOCK_OFFSET + MESSAGE_CRC_LEN;
pub const MAX_MESSAGE_LEN: usize = 16 * 1024 * 1024;
pub const MAX_HEADERS_LEN: usize = 128 * 1024;

const fn build_crc32_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

const CRC32_TABLE: [u32; 256] = build_crc32_table();

/// Unsigned IEEE 802.3 CRC32 checksum.
pub fn crc32(bytes: &[u8]) -> u32 {
    crc32_with_seed(bytes, 0)
}

/// Unsigned IEEE 802.3 CRC32 checksum continuing from a previous checksum seed.
pub fn crc32_with_seed(bytes: &[u8], seed: u32) -> u32 {
    let mut crc = !seed;
    for &byte in bytes {
        let idx = ((crc ^ u32::from(byte)) & 0xFF) as usize;
        crc = CRC32_TABLE[idx] ^ (crc >> 8);
    }
    !crc
}

/// Decoded AWS EventStream frame with verbatim header casing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventStreamMessage {
    pub headers: BTreeMap<String, String>,
    pub payload: Vec<u8>,
}

impl EventStreamMessage {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(String::as_str)
    }

    pub fn message_type(&self) -> Option<&str> {
        self.header(":message-type")
    }

    pub fn event_type(&self) -> Option<&str> {
        self.header(":event-type")
    }
}

/// Fail-closed AWS EventStream framing and header decoding errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventStreamError {
    FrameTooShort {
        actual: usize,
    },
    FrameLengthMismatch {
        framed: usize,
        actual: usize,
    },
    TotalLengthBelowMinimum {
        total: usize,
    },
    TotalLengthExceedsMaximum {
        total: usize,
        max: usize,
    },
    PreludeCrcMismatch {
        expected: u32,
        actual: u32,
    },
    HeadersLengthExceedsMaximum {
        headers_len: usize,
        max: usize,
    },
    HeadersLengthExceedsPayload {
        headers_len: usize,
        available: usize,
    },
    MessageCrcMismatch {
        expected: u32,
        actual: u32,
    },
    TruncatedHeader {
        field: &'static str,
    },
    InvalidUtf8 {
        field: &'static str,
    },
    UnknownHeaderType {
        value_type: u8,
    },
    TimestampOutOfRange {
        millis: i64,
    },
    TruncatedEndOfStream {
        remaining_bytes: usize,
    },
    DecoderFailed,
    EncodeLimitExceeded {
        detail: &'static str,
    },
}

impl fmt::Display for EventStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::FrameTooShort { actual } => {
                write!(f, "eventstream: frame too short ({actual} bytes)")
            }
            Self::FrameLengthMismatch { framed, actual } => {
                write!(f, "eventstream: framed length {framed} != buffer {actual}")
            }
            Self::TotalLengthBelowMinimum { total } => {
                write!(f, "eventstream: total length {total} below minimum")
            }
            Self::TotalLengthExceedsMaximum { total, max } => {
                write!(f, "eventstream: total length {total} exceeds maximum {max}")
            }
            Self::PreludeCrcMismatch { expected, actual } => {
                write!(
                    f,
                    "eventstream: prelude CRC mismatch (expected {expected:#010x}, got {actual:#010x})"
                )
            }
            Self::HeadersLengthExceedsMaximum { headers_len, max } => {
                write!(
                    f,
                    "eventstream: headers length {headers_len} exceeds maximum {max}"
                )
            }
            Self::HeadersLengthExceedsPayload {
                headers_len,
                available,
            } => {
                write!(
                    f,
                    "eventstream: headers length {headers_len} exceeds frame payload ({available})"
                )
            }
            Self::MessageCrcMismatch { expected, actual } => {
                write!(
                    f,
                    "eventstream: message CRC mismatch (expected {expected:#010x}, got {actual:#010x})"
                )
            }
            Self::TruncatedHeader { field } => write!(f, "eventstream: truncated header {field}"),
            Self::InvalidUtf8 { field } => {
                write!(f, "eventstream: invalid UTF-8 in header {field}")
            }
            Self::UnknownHeaderType { value_type } => {
                write!(f, "eventstream: unknown header value type {value_type}")
            }
            Self::TimestampOutOfRange { millis } => {
                write!(f, "eventstream: timestamp {millis} out of JS Date range")
            }
            Self::TruncatedEndOfStream { remaining_bytes } => {
                write!(
                    f,
                    "eventstream: truncated message at end of stream ({remaining_bytes} trailing bytes)"
                )
            }
            Self::DecoderFailed => write!(f, "eventstream: decoder already failed closed"),
            Self::EncodeLimitExceeded { detail } => {
                write!(f, "eventstream: encode limit exceeded ({detail})")
            }
        }
    }
}

impl std::error::Error for EventStreamError {}

fn read_u32_be(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

fn validate_total_len(bytes: &[u8]) -> Result<usize, EventStreamError> {
    let total = read_u32_be(bytes, 0) as usize;
    if total < MIN_MESSAGE_LEN {
        return Err(EventStreamError::TotalLengthBelowMinimum { total });
    }
    if total > MAX_MESSAGE_LEN {
        return Err(EventStreamError::TotalLengthExceedsMaximum {
            total,
            max: MAX_MESSAGE_LEN,
        });
    }
    Ok(total)
}

fn validate_prelude(bytes: &[u8], total: usize) -> Result<usize, EventStreamError> {
    let headers_len = read_u32_be(bytes, 4) as usize;
    let prelude_crc = read_u32_be(bytes, 8);
    let computed_prelude_crc = crc32(&bytes[..PRELUDE_LEN]);
    if computed_prelude_crc != prelude_crc {
        return Err(EventStreamError::PreludeCrcMismatch {
            expected: prelude_crc,
            actual: computed_prelude_crc,
        });
    }
    if headers_len > MAX_HEADERS_LEN {
        return Err(EventStreamError::HeadersLengthExceedsMaximum {
            headers_len,
            max: MAX_HEADERS_LEN,
        });
    }
    let available = total - MIN_MESSAGE_LEN;
    if headers_len > available {
        return Err(EventStreamError::HeadersLengthExceedsPayload {
            headers_len,
            available,
        });
    }
    Ok(headers_len)
}

/// Decode one complete AWS EventStream binary frame, verifying prelude CRC,
/// header bounds, and full-message CRC before parsing headers.
pub fn decode_message(frame: &[u8]) -> Result<EventStreamMessage, EventStreamError> {
    if frame.len() < MIN_MESSAGE_LEN {
        return Err(EventStreamError::FrameTooShort {
            actual: frame.len(),
        });
    }
    let total = read_u32_be(frame, 0) as usize;
    if total != frame.len() {
        return Err(EventStreamError::FrameLengthMismatch {
            framed: total,
            actual: frame.len(),
        });
    }
    if total > MAX_MESSAGE_LEN {
        return Err(EventStreamError::TotalLengthExceedsMaximum {
            total,
            max: MAX_MESSAGE_LEN,
        });
    }
    let headers_len = validate_prelude(frame, total)?;
    let msg_crc_offset = total - MESSAGE_CRC_LEN;
    let msg_crc = read_u32_be(frame, msg_crc_offset);
    let computed_msg_crc = crc32(&frame[..msg_crc_offset]);
    if computed_msg_crc != msg_crc {
        return Err(EventStreamError::MessageCrcMismatch {
            expected: msg_crc,
            actual: computed_msg_crc,
        });
    }
    let headers_end = HEADER_BLOCK_OFFSET + headers_len;
    let headers = parse_headers(&frame[HEADER_BLOCK_OFFSET..headers_end])?;
    let payload = frame[headers_end..msg_crc_offset].to_vec();
    Ok(EventStreamMessage { headers, payload })
}

/// Encode string headers and payload into a valid AWS EventStream binary frame.
pub fn encode_message(
    headers: &[(&str, &str)],
    payload: &[u8],
) -> Result<Vec<u8>, EventStreamError> {
    let mut header_bytes = Vec::new();
    for &(name, value) in headers {
        let name_b = name.as_bytes();
        let val_b = value.as_bytes();
        if name_b.len() > u8::MAX as usize {
            return Err(EventStreamError::EncodeLimitExceeded {
                detail: "header name exceeds 255 bytes",
            });
        }
        if val_b.len() > u16::MAX as usize {
            return Err(EventStreamError::EncodeLimitExceeded {
                detail: "header string value exceeds 65535 bytes",
            });
        }
        header_bytes.push(name_b.len() as u8);
        header_bytes.extend_from_slice(name_b);
        header_bytes.push(7u8);
        header_bytes.extend_from_slice(&(val_b.len() as u16).to_be_bytes());
        header_bytes.extend_from_slice(val_b);
        if header_bytes.len() > MAX_HEADERS_LEN {
            return Err(EventStreamError::HeadersLengthExceedsMaximum {
                headers_len: header_bytes.len(),
                max: MAX_HEADERS_LEN,
            });
        }
    }
    let total = HEADER_BLOCK_OFFSET
        .checked_add(header_bytes.len())
        .and_then(|v| v.checked_add(payload.len()))
        .and_then(|v| v.checked_add(MESSAGE_CRC_LEN))
        .ok_or(EventStreamError::TotalLengthExceedsMaximum {
            total: usize::MAX,
            max: MAX_MESSAGE_LEN,
        })?;
    if total > MAX_MESSAGE_LEN {
        return Err(EventStreamError::TotalLengthExceedsMaximum {
            total,
            max: MAX_MESSAGE_LEN,
        });
    }
    let mut frame = Vec::with_capacity(total);
    frame.extend_from_slice(&(total as u32).to_be_bytes());
    frame.extend_from_slice(&(header_bytes.len() as u32).to_be_bytes());
    let prelude_crc = crc32(&frame[..PRELUDE_LEN]);
    frame.extend_from_slice(&prelude_crc.to_be_bytes());
    frame.extend_from_slice(&header_bytes);
    frame.extend_from_slice(payload);
    let msg_crc = crc32(&frame);
    frame.extend_from_slice(&msg_crc.to_be_bytes());
    Ok(frame)
}

/// Incremental AWS EventStream decoder supporting arbitrary chunk fragmentation
/// without upfront allocation of unverified advertised frame lengths.
#[derive(Debug, Default)]
pub struct EventStreamDecoder {
    carry: Vec<u8>,
    expected_total: usize,
    prelude_validated: bool,
    failed: bool,
}

impl EventStreamDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn buffered_bytes(&self) -> usize {
        self.carry.len()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<EventStreamMessage>, EventStreamError> {
        if self.failed {
            return Err(EventStreamError::DecoderFailed);
        }
        let mut messages = Vec::new();
        let mut offset = 0usize;

        while offset < chunk.len() {
            if self.carry.is_empty() && chunk.len() - offset >= HEADER_BLOCK_OFFSET {
                let rem = &chunk[offset..];
                let total = match validate_total_len(rem) {
                    Ok(t) => t,
                    Err(err) => return self.fail(err),
                };
                if let Err(err) = validate_prelude(rem, total) {
                    return self.fail(err);
                }
                if rem.len() >= total {
                    match decode_message(&rem[..total]) {
                        Ok(msg) => messages.push(msg),
                        Err(err) => return self.fail(err),
                    }
                    offset += total;
                    continue;
                }
                self.expected_total = total;
                self.prelude_validated = true;
                self.carry.extend_from_slice(rem);
                break;
            }

            if self.carry.len() < 4 {
                let take = (4 - self.carry.len()).min(chunk.len() - offset);
                self.carry.extend_from_slice(&chunk[offset..offset + take]);
                offset += take;
                if self.carry.len() < 4 {
                    continue;
                }
                self.expected_total = match validate_total_len(&self.carry) {
                    Ok(t) => t,
                    Err(err) => return self.fail(err),
                };
            }

            if !self.prelude_validated {
                let take = (HEADER_BLOCK_OFFSET - self.carry.len()).min(chunk.len() - offset);
                self.carry.extend_from_slice(&chunk[offset..offset + take]);
                offset += take;
                if self.carry.len() < HEADER_BLOCK_OFFSET {
                    continue;
                }
                if let Err(err) = validate_prelude(&self.carry, self.expected_total) {
                    return self.fail(err);
                }
                self.prelude_validated = true;
            }

            let need = self.expected_total - self.carry.len();
            let take = need.min(chunk.len() - offset);
            self.carry.extend_from_slice(&chunk[offset..offset + take]);
            offset += take;
            if self.carry.len() == self.expected_total {
                let frame = std::mem::take(&mut self.carry);
                self.expected_total = 0;
                self.prelude_validated = false;
                match decode_message(&frame) {
                    Ok(msg) => messages.push(msg),
                    Err(err) => return self.fail(err),
                }
            }
        }
        Ok(messages)
    }

    pub fn finish(&mut self) -> Result<(), EventStreamError> {
        if self.failed {
            return Err(EventStreamError::DecoderFailed);
        }
        if !self.carry.is_empty() {
            let remaining_bytes = self.carry.len();
            return self.fail(EventStreamError::TruncatedEndOfStream { remaining_bytes });
        }
        Ok(())
    }

    fn fail<T>(&mut self, err: EventStreamError) -> Result<T, EventStreamError> {
        self.carry.clear();
        self.expected_total = 0;
        self.prelude_validated = false;
        self.failed = true;
        Err(err)
    }
}
