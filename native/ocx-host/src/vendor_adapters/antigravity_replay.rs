//! Antigravity WTF-16 / JsJsonValue canonicalization and thought-signature replay keys.
//!
//! Authority: `src/adapters/google-antigravity-replay.ts`.
//! Preserves emojis (UTF-16 surrogate pairs) and unpaired surrogates (`0xD800..=0xDFFF`) so
//! TS and Rust derive bit-for-bit identical 64-hex SHA-256 replay keys.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use serde_json::Value;
use sha2::{Digest, Sha256};

use super::origin_guard::hex_lower;

pub const ANTIGRAVITY_REPLAY_MAX_CANONICAL_ARGS_BYTES: usize = 64 * 1024;
pub const ANTIGRAVITY_CANONICAL_MAX_DEPTH: usize = 128;
pub const ANTIGRAVITY_CANONICAL_MAX_KEYS_PER_OBJECT: usize =
    ANTIGRAVITY_REPLAY_MAX_CANONICAL_ARGS_BYTES / 4;

/// WTF-16 string (JavaScript UTF-16 code units), preserving both valid surrogate pairs (emojis)
/// and unpaired high/low surrogates (`0xD800..=0xDFFF`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct Wtf16String(pub Vec<u16>);

impl Wtf16String {
    pub fn from_utf8_str(s: &str) -> Self {
        Self(s.encode_utf16().collect())
    }

    pub fn from_units(units: Vec<u16>) -> Self {
        Self(units)
    }

    pub fn as_units(&self) -> &[u16] {
        &self.0
    }

    pub fn len_units(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Encodes this WTF-16 string using ES2019 `JSON.stringify` rules matching TS
    /// `writeJsonStringEscaped`: lone surrogates emit `\ud800`..`\udfff` (never collapsing
    /// to U+FFFD), while valid surrogate pairs emit the raw astral character's two UTF-16 units.
    pub fn to_json_escaped_wtf16(&self) -> Self {
        let mut out: Vec<u16> = Vec::with_capacity(self.0.len() + 2);
        out.push(b'"' as u16);
        let units = &self.0;
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if (0xD800..=0xDBFF).contains(&u)
                && i + 1 < units.len()
                && (0xDC00..=0xDFFF).contains(&units[i + 1])
            {
                out.push(u);
                out.push(units[i + 1]);
                i += 2;
                continue;
            }
            match u {
                0x22 => push_ascii(&mut out, "\\\""),
                0x5C => push_ascii(&mut out, "\\\\"),
                0x08 => push_ascii(&mut out, "\\b"),
                0x0C => push_ascii(&mut out, "\\f"),
                0x0A => push_ascii(&mut out, "\\n"),
                0x0D => push_ascii(&mut out, "\\r"),
                0x09 => push_ascii(&mut out, "\\t"),
                0x00..=0x1F | 0xD800..=0xDFFF => {
                    let esc = format!("\\u{u:04x}");
                    push_ascii(&mut out, &esc);
                }
                _ => out.push(u),
            }
            i += 1;
        }
        out.push(b'"' as u16);
        Self(out)
    }

    pub fn utf8_encoded_len(&self) -> usize {
        let units = &self.0;
        let mut bytes = 0usize;
        let mut i = 0;
        while i < units.len() {
            let u = units[i];
            if u < 0x80 {
                bytes += 1;
                i += 1;
            } else if u < 0x800 {
                bytes += 2;
                i += 1;
            } else if (0xD800..=0xDBFF).contains(&u)
                && i + 1 < units.len()
                && (0xDC00..=0xDFFF).contains(&units[i + 1])
            {
                bytes += 4;
                i += 2;
            } else {
                bytes += 3;
                i += 1;
            }
        }
        bytes
    }

    pub fn to_utf8_string(&self) -> Result<String, std::char::DecodeUtf16Error> {
        char::decode_utf16(self.0.iter().copied()).collect()
    }
}

impl Ord for Wtf16String {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

impl PartialOrd for Wtf16String {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn push_ascii(buf: &mut Vec<u16>, s: &str) {
    buf.extend(s.bytes().map(u16::from));
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsJsonValue {
    Null,
    Bool(bool),
    Number(String),
    Str(Wtf16String),
    Array(Vec<Option<JsJsonValue>>),
    Object(Vec<(Wtf16String, JsJsonValue)>),
}

impl JsJsonValue {
    pub fn from_serde_value(val: &Value) -> Self {
        match val {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                if let Some(f) = n.as_f64() {
                    Self::Number(format_js_number(f))
                } else {
                    Self::Number(n.to_string())
                }
            }
            Value::String(s) => Self::Str(Wtf16String::from_utf8_str(s)),
            Value::Array(arr) => Self::Array(
                arr.iter()
                    .map(|v| Some(Self::from_serde_value(v)))
                    .collect(),
            ),
            Value::Object(map) => Self::Object(
                map.iter()
                    .map(|(k, v)| (Wtf16String::from_utf8_str(k), Self::from_serde_value(v)))
                    .collect(),
            ),
        }
    }
}

/// Parses a JSON wire string into `JsJsonValue`, preserving `\uD800`..`\uDFFF` lone surrogates.
pub fn parse_js_json(input: &str) -> Result<JsJsonValue, String> {
    let mut parser = JsJsonParser {
        bytes: input.as_bytes(),
        pos: 0,
    };
    let val = parser.parse_value(0)?;
    parser.skip_ws();
    if parser.pos != parser.bytes.len() {
        return Err("trailing characters in JSON".to_owned());
    }
    Ok(val)
}

struct JsJsonParser<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsJsonParser<'a> {
    fn skip_ws(&mut self) {
        while self.pos < self.bytes.len()
            && matches!(self.bytes[self.pos], b' ' | b'\n' | b'\r' | b'\t')
        {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn parse_value(&mut self, depth: usize) -> Result<JsJsonValue, String> {
        if depth > ANTIGRAVITY_CANONICAL_MAX_DEPTH + 16 {
            return Err("JSON nesting depth exceeded".to_owned());
        }
        self.skip_ws();
        match self.peek() {
            Some(b'n') => self.expect_literal(b"null").map(|()| JsJsonValue::Null),
            Some(b't') => self
                .expect_literal(b"true")
                .map(|()| JsJsonValue::Bool(true)),
            Some(b'f') => self
                .expect_literal(b"false")
                .map(|()| JsJsonValue::Bool(false)),
            Some(b'"') => self.parse_string().map(JsJsonValue::Str),
            Some(b'[') => self.parse_array(depth + 1),
            Some(b'{') => self.parse_object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.parse_number(),
            _ => Err("unexpected token in JSON".to_owned()),
        }
    }

    fn expect_literal(&mut self, lit: &[u8]) -> Result<(), String> {
        if self.bytes[self.pos..].starts_with(lit) {
            self.pos += lit.len();
            Ok(())
        } else {
            Err("invalid JSON literal".to_owned())
        }
    }

    fn parse_number(&mut self) -> Result<JsJsonValue, String> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        while let Some(b) = self.peek() {
            if b.is_ascii_digit() || matches!(b, b'.' | b'e' | b'E' | b'+' | b'-') {
                self.pos += 1;
            } else {
                break;
            }
        }
        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
            .map_err(|_| "invalid UTF-8 number".to_owned())?;
        let parsed: f64 = raw.parse().map_err(|_| "invalid JSON number".to_owned())?;
        if !parsed.is_finite() {
            return Err("non-finite JSON number".to_owned());
        }
        Ok(JsJsonValue::Number(format_js_number(parsed)))
    }

    fn parse_string(&mut self) -> Result<Wtf16String, String> {
        if self.peek() != Some(b'"') {
            return Err("expected '\"'".to_owned());
        }
        self.pos += 1;
        let mut units = Vec::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Ok(Wtf16String(units));
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = self
                    .peek()
                    .ok_or_else(|| "unterminated escape".to_owned())?;
                self.pos += 1;
                match esc {
                    b'"' => units.push(b'"' as u16),
                    b'\\' => units.push(b'\\' as u16),
                    b'/' => units.push(b'/' as u16),
                    b'b' => units.push(0x08),
                    b'f' => units.push(0x0C),
                    b'n' => units.push(0x0A),
                    b'r' => units.push(0x0D),
                    b't' => units.push(0x09),
                    b'u' => {
                        if self.pos + 4 > self.bytes.len() {
                            return Err("short \\u escape".to_owned());
                        }
                        let hex = std::str::from_utf8(&self.bytes[self.pos..self.pos + 4])
                            .map_err(|_| "invalid \\u escape".to_owned())?;
                        let code = u16::from_str_radix(hex, 16)
                            .map_err(|_| "invalid hex in \\u escape".to_owned())?;
                        units.push(code);
                        self.pos += 4;
                    }
                    _ => return Err("invalid JSON escape".to_owned()),
                }
            } else {
                let s = std::str::from_utf8(&self.bytes[self.pos..])
                    .map_err(|_| "invalid UTF-8 in JSON string".to_owned())?;
                let ch = s
                    .chars()
                    .next()
                    .ok_or_else(|| "unexpected EOF".to_owned())?;
                if (ch as u32) < 0x20 {
                    return Err("unescaped control character in JSON string".to_owned());
                }
                let mut buf = [0u16; 2];
                units.extend_from_slice(ch.encode_utf16(&mut buf));
                self.pos += ch.len_utf8();
            }
        }
        Err("unterminated JSON string".to_owned())
    }

    fn parse_array(&mut self, depth: usize) -> Result<JsJsonValue, String> {
        self.pos += 1;
        let mut items = Vec::new();
        self.skip_ws();
        if self.peek() == Some(b']') {
            self.pos += 1;
            return Ok(JsJsonValue::Array(items));
        }
        loop {
            items.push(Some(self.parse_value(depth)?));
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(JsJsonValue::Array(items));
                }
                _ => return Err("expected ',' or ']' in array".to_owned()),
            }
        }
    }

    fn parse_object(&mut self, depth: usize) -> Result<JsJsonValue, String> {
        self.pos += 1;
        let mut map: BTreeMap<Wtf16String, JsJsonValue> = BTreeMap::new();
        self.skip_ws();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Ok(JsJsonValue::Object(Vec::new()));
        }
        loop {
            self.skip_ws();
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                return Err("expected ':' in object".to_owned());
            }
            self.pos += 1;
            let val = self.parse_value(depth)?;
            map.insert(key, val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(JsJsonValue::Object(map.into_iter().collect()));
                }
                _ => return Err("expected ',' or '}' in object".to_owned()),
            }
        }
    }
}

/// Formats a finite `f64` identically to ECMA-262 `Number::toString` / `JSON.stringify`.
pub fn format_js_number(value: f64) -> String {
    if !value.is_finite() {
        return "null".to_owned();
    }
    if value == 0.0 {
        return "0".to_owned();
    }
    let sign = if value.is_sign_negative() { "-" } else { "" };
    let ryu_str = serde_json::Number::from_f64(value.abs())
        .map(|n| n.to_string())
        .unwrap_or_else(|| value.abs().to_string());
    let (mantissa, exp_part) = match ryu_str.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().unwrap_or(0)),
        None => (ryu_str.as_str(), 0),
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    let raw_digits = format!("{int_part}{frac_part}");
    let leading_zeros = raw_digits.bytes().take_while(|&b| b == b'0').count();
    let trimmed = raw_digits[leading_zeros..].trim_end_matches('0');
    if trimmed.is_empty() {
        return "0".to_owned();
    }
    let k = trimmed.len() as i32;
    let n = (int_part.len() as i32) - (leading_zeros as i32) + exp_part;

    if k <= n && n <= 21 {
        let zeros = "0".repeat((n - k) as usize);
        format!("{sign}{trimmed}{zeros}")
    } else if n > 0 && n <= 21 {
        let split = n as usize;
        format!("{sign}{}.{}", &trimmed[..split], &trimmed[split..])
    } else if n > -6 && n <= 0 {
        let zeros = "0".repeat((-n) as usize);
        format!("{sign}0.{zeros}{trimmed}")
    } else {
        let exp = n - 1;
        let exp_sign = if exp >= 0 { "+" } else { "-" };
        let exp_abs = exp.unsigned_abs();
        if k == 1 {
            format!("{sign}{trimmed}e{exp_sign}{exp_abs}")
        } else {
            format!(
                "{sign}{}.{}e{exp_sign}{exp_abs}",
                &trimmed[..1],
                &trimmed[1..]
            )
        }
    }
}

fn update_hash_with_utf16(hasher: &mut Sha256, units: &[u16]) {
    hasher.update(units.len().to_string().as_bytes());
    hasher.update([0]);
    for &u in units {
        hasher.update(u.to_le_bytes());
    }
}

pub fn antigravity_replay_key_utf16(model: &[u16], session_id: &[u16]) -> String {
    let mut hasher = Sha256::new();
    update_hash_with_utf16(&mut hasher, model);
    update_hash_with_utf16(&mut hasher, session_id);
    hex_lower(&hasher.finalize())
}

pub fn antigravity_replay_key(model: &str, session_id: &str) -> String {
    let m = Wtf16String::from_utf8_str(model);
    let s = Wtf16String::from_utf8_str(session_id);
    antigravity_replay_key_utf16(m.as_units(), s.as_units())
}

pub fn antigravity_canonical_json_bounded(
    value: &JsJsonValue,
    max_bytes: usize,
) -> Option<Wtf16String> {
    let mut out = Vec::new();
    let mut written_bytes = 0usize;
    write_canonical(value, 0, max_bytes, &mut written_bytes, &mut out).ok()?;
    Some(Wtf16String(out))
}

fn push_bounded(
    units: &[u16],
    byte_len: usize,
    max_bytes: usize,
    written_bytes: &mut usize,
    out: &mut Vec<u16>,
) -> Result<(), ()> {
    *written_bytes = written_bytes.saturating_add(byte_len);
    if *written_bytes > max_bytes {
        return Err(());
    }
    out.extend_from_slice(units);
    Ok(())
}

fn write_canonical(
    value: &JsJsonValue,
    depth: usize,
    max_bytes: usize,
    written_bytes: &mut usize,
    out: &mut Vec<u16>,
) -> Result<(), ()> {
    if depth > ANTIGRAVITY_CANONICAL_MAX_DEPTH {
        return Err(());
    }
    match value {
        JsJsonValue::Null => push_bounded(
            &[b'n' as u16, b'u' as u16, b'l' as u16, b'l' as u16],
            4,
            max_bytes,
            written_bytes,
            out,
        ),
        JsJsonValue::Bool(true) => push_bounded(
            &[b't' as u16, b'r' as u16, b'u' as u16, b'e' as u16],
            4,
            max_bytes,
            written_bytes,
            out,
        ),
        JsJsonValue::Bool(false) => push_bounded(
            &[
                b'f' as u16,
                b'a' as u16,
                b'l' as u16,
                b's' as u16,
                b'e' as u16,
            ],
            5,
            max_bytes,
            written_bytes,
            out,
        ),
        JsJsonValue::Number(num) => {
            let w = Wtf16String::from_utf8_str(num);
            push_bounded(w.as_units(), num.len(), max_bytes, written_bytes, out)
        }
        JsJsonValue::Str(s) => {
            let escaped = s.to_json_escaped_wtf16();
            let byte_len = escaped.utf8_encoded_len();
            push_bounded(escaped.as_units(), byte_len, max_bytes, written_bytes, out)
        }
        JsJsonValue::Array(items) => {
            push_bounded(&[b'[' as u16], 1, max_bytes, written_bytes, out)?;
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    push_bounded(&[b',' as u16], 1, max_bytes, written_bytes, out)?;
                }
                if let Some(elem) = item {
                    write_canonical(elem, depth + 1, max_bytes, written_bytes, out)?;
                }
            }
            push_bounded(&[b']' as u16], 1, max_bytes, written_bytes, out)
        }
        JsJsonValue::Object(entries) => {
            if entries.len() > ANTIGRAVITY_CANONICAL_MAX_KEYS_PER_OBJECT {
                return Err(());
            }
            let mut sorted: Vec<(&Wtf16String, &JsJsonValue)> =
                entries.iter().map(|(k, v)| (k, v)).collect();
            sorted.sort_by_key(|(a, _)| *a);
            push_bounded(&[b'{' as u16], 1, max_bytes, written_bytes, out)?;
            for (idx, (k, v)) in sorted.iter().enumerate() {
                if idx > 0 {
                    push_bounded(&[b',' as u16], 1, max_bytes, written_bytes, out)?;
                }
                let escaped_key = k.to_json_escaped_wtf16();
                let key_bytes = escaped_key.utf8_encoded_len();
                push_bounded(
                    escaped_key.as_units(),
                    key_bytes,
                    max_bytes,
                    written_bytes,
                    out,
                )?;
                push_bounded(&[b':' as u16], 1, max_bytes, written_bytes, out)?;
                write_canonical(v, depth + 1, max_bytes, written_bytes, out)?;
            }
            push_bounded(&[b'}' as u16], 1, max_bytes, written_bytes, out)
        }
    }
}

pub fn antigravity_function_call_key(name: &[u16], args: &JsJsonValue) -> Option<String> {
    if name.is_empty() {
        return None;
    }
    let canonical =
        antigravity_canonical_json_bounded(args, ANTIGRAVITY_REPLAY_MAX_CANONICAL_ARGS_BYTES)?;
    let mut hasher = Sha256::new();
    update_hash_with_utf16(&mut hasher, name);
    update_hash_with_utf16(&mut hasher, canonical.as_units());
    Some(hex_lower(&hasher.finalize()))
}

pub fn antigravity_function_call_key_from_json(
    name: &Wtf16String,
    args_json: &str,
) -> Result<Option<String>, String> {
    let args = parse_js_json(args_json)?;
    Ok(antigravity_function_call_key(name.as_units(), &args))
}
