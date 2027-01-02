//! AWS EventStream binary header parser (value types 0..=9), base64, UUID,
//! and pure-integer JS ISO-8601 timestamp formatting.

use std::collections::BTreeMap;

use crate::vendor_streams::kiro_eventstream::EventStreamError;

const MAX_JS_EPOCH_MS: i64 = 8_640_000_000_000_000;
const MS_PER_DAY: i64 = 86_400_000;
const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn take_slice<'a>(
    buf: &'a [u8],
    pos: &mut usize,
    len: usize,
    field: &'static str,
) -> Result<&'a [u8], EventStreamError> {
    let end = pos
        .checked_add(len)
        .filter(|&end| end <= buf.len())
        .ok_or(EventStreamError::TruncatedHeader { field })?;
    let slice = &buf[*pos..end];
    *pos = end;
    Ok(slice)
}

pub(crate) fn parse_headers(buf: &[u8]) -> Result<BTreeMap<String, String>, EventStreamError> {
    let mut out = BTreeMap::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let name_len = take_slice(buf, &mut pos, 1, "name length")?[0] as usize;
        let name_bytes = take_slice(buf, &mut pos, name_len, "name")?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| EventStreamError::InvalidUtf8 { field: "name" })?
            .to_owned();
        let value_type = take_slice(buf, &mut pos, 1, "type")?[0];
        let value = match value_type {
            0 => "true".to_owned(),
            1 => "false".to_owned(),
            2 => (take_slice(buf, &mut pos, 1, "byte value")?[0] as i8).to_string(),
            3 => {
                let b = take_slice(buf, &mut pos, 2, "short value")?;
                i16::from_be_bytes([b[0], b[1]]).to_string()
            }
            4 => {
                let b = take_slice(buf, &mut pos, 4, "integer value")?;
                i32::from_be_bytes([b[0], b[1], b[2], b[3]]).to_string()
            }
            5 => {
                let b = take_slice(buf, &mut pos, 8, "long value")?;
                i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]).to_string()
            }
            6 => {
                let lb = take_slice(buf, &mut pos, 2, "byte-array length")?;
                let len = u16::from_be_bytes([lb[0], lb[1]]) as usize;
                let data = take_slice(buf, &mut pos, len, "byte-array value")?;
                encode_base64(data)
            }
            7 => {
                let lb = take_slice(buf, &mut pos, 2, "string length")?;
                let len = u16::from_be_bytes([lb[0], lb[1]]) as usize;
                let data = take_slice(buf, &mut pos, len, "string value")?;
                std::str::from_utf8(data)
                    .map_err(|_| EventStreamError::InvalidUtf8 {
                        field: "string value",
                    })?
                    .to_owned()
            }
            8 => {
                let b = take_slice(buf, &mut pos, 8, "timestamp value")?;
                let millis = i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
                format_js_iso_timestamp(millis)?
            }
            9 => {
                let u = take_slice(buf, &mut pos, 16, "uuid value")?;
                format_uuid(u)
            }
            other => return Err(EventStreamError::UnknownHeaderType { value_type: other }),
        };
        out.insert(name, value);
    }
    Ok(out)
}

fn encode_base64(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(BASE64_ALPHABET[((triple >> 18) & 0x3F) as usize] as char);
        out.push(BASE64_ALPHABET[((triple >> 12) & 0x3F) as usize] as char);
        if chunk.len() > 1 {
            out.push(BASE64_ALPHABET[((triple >> 6) & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(BASE64_ALPHABET[(triple & 0x3F) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn format_uuid(u: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(36);
    for (idx, &byte) in u.iter().enumerate() {
        if matches!(idx, 4 | 6 | 8 | 10) {
            out.push('-');
        }
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

fn format_js_iso_timestamp(millis: i64) -> Result<String, EventStreamError> {
    if !(-MAX_JS_EPOCH_MS..=MAX_JS_EPOCH_MS).contains(&millis) {
        return Err(EventStreamError::TimestampOutOfRange { millis });
    }
    let days = millis.div_euclid(MS_PER_DAY);
    let rem_ms = millis.rem_euclid(MS_PER_DAY) as u64;
    let ms = rem_ms % 1_000;
    let total_secs = rem_ms / 1_000;
    let sec = total_secs % 60;
    let min = (total_secs / 60) % 60;
    let hour = total_secs / 3_600;

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }

    if (0..=9_999).contains(&year) {
        Ok(format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z"
        ))
    } else if year < 0 {
        let abs_year = year.unsigned_abs();
        Ok(format!(
            "-{abs_year:06}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z"
        ))
    } else {
        Ok(format!(
            "+{year:06}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{ms:03}Z"
        ))
    }
}
