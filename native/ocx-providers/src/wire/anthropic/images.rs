//! Anthropic image constraint validation & header metadata sniffing (dimensions, format,
//! JPEG EXIF orientation, per-image/per-request count & byte limits — zero re-encoding).
//! Mirrors `src/adapters/anthropic-image-guard.ts`.

use std::collections::BTreeSet;

use ocx_wire::{JsonObject, JsonValue};

pub const MANY_IMAGE_THRESHOLD: usize = 20;
pub const MANY_IMAGE_MAX_DIMENSION: u32 = 2000;
pub const ABSOLUTE_MAX_DIMENSION: u32 = 8000;
pub const MAX_IMAGES_PER_REQUEST: usize = 100;
pub const MAX_IMAGE_BASE64_LENGTH: usize = 5 * 1024 * 1024;
pub const TOTAL_IMAGE_BASE64_BUDGET: usize = 20 * 1024 * 1024;
pub const STABLE_IMAGE_EVICTION_BLOCK: usize = 20;
const HEADER_SNIFF_BASE64_PREFIX: usize = 65_536;

const OMITTED_TEXT: &str = "[image omitted: Anthropic request exceeded the 20-image limit for large images; older screenshots were dropped]";
const OVERSIZED_TEXT: &str = "[image omitted: exceeds Anthropic's 8000px per-side limit]";
const PER_IMAGE_TOO_LARGE_TEXT: &str = "[image omitted: exceeds Anthropic's 5MB per-image limit]";
const BYTE_BUDGET_TEXT: &str = "[image omitted: total image payload exceeded Anthropic's 32MB request limit; older screenshots were dropped]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Gif,
    Webp,
}

impl ImageFormat {
    pub fn media_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg => "image/jpeg",
            Self::Gif => "image/gif",
            Self::Webp => "image/webp",
        }
    }

    pub fn from_media_type(media_type: &str) -> Option<Self> {
        match media_type.trim().to_ascii_lowercase().as_str() {
            "image/png" => Some(Self::Png),
            "image/jpeg" => Some(Self::Jpeg),
            "image/gif" => Some(Self::Gif),
            "image/webp" => Some(Self::Webp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImageMetadata {
    pub format: ImageFormat,
    /// Raw coded pixel width from the image header.
    pub raw_width: u32,
    /// Raw coded pixel height from the image header.
    pub raw_height: u32,
    /// EXIF orientation tag (1..=8) when present on JPEG; `None` for other formats/absent EXIF.
    pub exif_orientation: Option<u16>,
    /// Display width after EXIF orientation (swapped for orientations 5..=8).
    pub width: u32,
    /// Display height after EXIF orientation (swapped for orientations 5..=8).
    pub height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageConstraintViolation {
    UnsupportedMediaType(String),
    FormatMismatch {
        declared: String,
        detected: ImageFormat,
    },
    ZeroDimensions,
    ExceedsMaxDimension {
        width: u32,
        height: u32,
        max_dimension: u32,
    },
    ExceedsPerImageByteLimit {
        base64_len: usize,
        limit: usize,
    },
    InvalidBase64Header,
}

fn u16_be(b: &[u8], o: usize) -> Option<u16> {
    let slice = b.get(o..o.checked_add(2)?)?;
    Some(u16::from_be_bytes([slice[0], slice[1]]))
}

fn u32_be(b: &[u8], o: usize) -> Option<u32> {
    let slice = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_be_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u16_le(b: &[u8], o: usize) -> Option<u16> {
    let slice = b.get(o..o.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn u32_le(b: &[u8], o: usize) -> Option<u32> {
    let slice = b.get(o..o.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

fn u24_le(b: &[u8], o: usize) -> Option<u32> {
    let slice = b.get(o..o.checked_add(3)?)?;
    Some(u32::from(slice[0]) | (u32::from(slice[1]) << 8) | (u32::from(slice[2]) << 16))
}

fn b64_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' => Some(62),
        b'/' => Some(63),
        _ => None,
    }
}

/// Decodes up to the first 64 KiB of standard base64 into raw header bytes.
pub fn decode_base64_prefix(base64: &str) -> Option<Vec<u8>> {
    let clean: Vec<u8> = base64
        .bytes()
        .take(HEADER_SNIFF_BASE64_PREFIX)
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    let usable_len = clean.len() - (clean.len() % 4);
    if usable_len == 0 {
        return None;
    }
    let mut out = Vec::with_capacity((usable_len / 4) * 3);
    for chunk in clean[..usable_len].chunks_exact(4) {
        let a = b64_val(chunk[0])?;
        let b = b64_val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if chunk[3] != b'=' {
                return None;
            }
            break;
        }
        let c = b64_val(chunk[2])?;
        out.push((b << 4) | (c >> 2));
        if chunk[3] == b'=' {
            break;
        }
        let d = b64_val(chunk[3])?;
        out.push((c << 6) | d);
    }
    Some(out)
}

fn parse_exif_orientation(app1_payload: &[u8]) -> Option<u16> {
    if app1_payload.len() < 14 || &app1_payload[..6] != b"Exif\0\0" {
        return None;
    }
    let tiff = &app1_payload[6..];
    let little_endian = match &tiff[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let read_u16 = |off: usize| {
        if little_endian {
            u16_le(tiff, off)
        } else {
            u16_be(tiff, off)
        }
    };
    let read_u32 = |off: usize| {
        if little_endian {
            u32_le(tiff, off)
        } else {
            u32_be(tiff, off)
        }
    };
    if read_u16(2) != Some(42) {
        return None;
    }
    let ifd0_off = usize::try_from(read_u32(4)?).ok()?;
    let entry_count = usize::from(read_u16(ifd0_off)?).min(128);
    let entries_start = ifd0_off.checked_add(2)?;
    for idx in 0..entry_count {
        let off = entries_start.checked_add(idx.checked_mul(12)?)?;
        let tag = read_u16(off)?;
        if tag == 0x0112 {
            let ty = read_u16(off.checked_add(2)?)?;
            let count = read_u32(off.checked_add(4)?)?;
            if ty == 3 && count == 1 {
                let orient = read_u16(off.checked_add(8)?)?;
                return (1..=8).contains(&orient).then_some(orient);
            }
        }
    }
    None
}

fn sniff_png(b: &[u8]) -> Option<ImageMetadata> {
    if b.len() < 24 || &b[..4] != b"\x89PNG" {
        return None;
    }
    let w = u32_be(b, 16)?;
    let h = u32_be(b, 20)?;
    Some(ImageMetadata {
        format: ImageFormat::Png,
        raw_width: w,
        raw_height: h,
        exif_orientation: None,
        width: w,
        height: h,
    })
}

fn sniff_jpeg(b: &[u8]) -> Option<ImageMetadata> {
    if b.len() < 4 || b[0] != 0xff || b[1] != 0xd8 {
        return None;
    }
    let mut o = 2usize;
    let mut orientation: Option<u16> = None;
    while o.checked_add(3).is_some_and(|end| end <= b.len()) {
        if b[o] != 0xff {
            o += 1;
            continue;
        }
        let marker = b[o + 1];
        if marker == 0xff {
            o += 1;
            continue;
        }
        if marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
            o += 2;
            continue;
        }
        if marker == 0xd9 || marker == 0xda {
            return None;
        }
        let seg_len = usize::from(u16_be(b, o + 2)?);
        if seg_len < 2 {
            return None;
        }
        if marker == 0xe1 && orientation.is_none() {
            let start = o.checked_add(4)?;
            let end = o.checked_add(2)?.checked_add(seg_len)?;
            if end <= b.len() {
                orientation = parse_exif_orientation(&b[start..end]);
            }
        }
        if (0xc0..=0xcf).contains(&marker) && !matches!(marker, 0xc4 | 0xc8 | 0xcc) {
            let raw_h = u32::from(u16_be(b, o + 5)?);
            let raw_w = u32::from(u16_be(b, o + 7)?);
            let swapped = orientation.is_some_and(|orient| (5..=8).contains(&orient));
            let (width, height) = if swapped {
                (raw_h, raw_w)
            } else {
                (raw_w, raw_h)
            };
            return Some(ImageMetadata {
                format: ImageFormat::Jpeg,
                raw_width: raw_w,
                raw_height: raw_h,
                exif_orientation: orientation,
                width,
                height,
            });
        }
        o = o.checked_add(2)?.checked_add(seg_len)?;
    }
    None
}

fn sniff_gif(b: &[u8]) -> Option<ImageMetadata> {
    if b.len() < 10 || (&b[..6] != b"GIF87a" && &b[..6] != b"GIF89a") {
        return None;
    }
    let w = u32::from(u16_le(b, 6)?);
    let h = u32::from(u16_le(b, 8)?);
    Some(ImageMetadata {
        format: ImageFormat::Gif,
        raw_width: w,
        raw_height: h,
        exif_orientation: None,
        width: w,
        height: h,
    })
}

fn sniff_webp(b: &[u8]) -> Option<ImageMetadata> {
    if b.len() < 30 || &b[..4] != b"RIFF" || &b[8..12] != b"WEBP" {
        return None;
    }
    let (w, h) = match &b[12..16] {
        b"VP8X" => (
            u24_le(b, 24)?.checked_add(1)?,
            u24_le(b, 27)?.checked_add(1)?,
        ),
        b"VP8 " => {
            if b[23] != 0x9d || b[24] != 0x01 || b[25] != 0x2a {
                return None;
            }
            (
                u32::from(u16_le(b, 26)? & 0x3fff),
                u32::from(u16_le(b, 28)? & 0x3fff),
            )
        }
        b"VP8L" => {
            if b[20] != 0x2f {
                return None;
            }
            let raw = u32_le(b, 21)?;
            ((raw & 0x3fff) + 1, ((raw >> 14) & 0x3fff) + 1)
        }
        _ => return None,
    };
    Some(ImageMetadata {
        format: ImageFormat::Webp,
        raw_width: w,
        raw_height: h,
        exif_orientation: None,
        width: w,
        height: h,
    })
}

/// Sniffs format, raw dimensions, EXIF orientation, and oriented dimensions from raw header bytes.
pub fn sniff_image_bytes(bytes: &[u8]) -> Option<ImageMetadata> {
    sniff_png(bytes)
        .or_else(|| sniff_jpeg(bytes))
        .or_else(|| sniff_gif(bytes))
        .or_else(|| sniff_webp(bytes))
}

/// Sniffs format, dimensions, and EXIF orientation from a base64-encoded image string.
pub fn sniff_image_base64(base64: &str) -> Option<ImageMetadata> {
    let bytes = decode_base64_prefix(base64)?;
    sniff_image_bytes(&bytes)
}

/// Validates a single base64 image block against Anthropic's format, size, and dimension constraints.
pub fn validate_anthropic_image(
    declared_media_type: &str,
    base64: &str,
) -> Result<ImageMetadata, ImageConstraintViolation> {
    let declared = ImageFormat::from_media_type(declared_media_type).ok_or_else(|| {
        ImageConstraintViolation::UnsupportedMediaType(declared_media_type.to_owned())
    })?;
    if base64.len() > MAX_IMAGE_BASE64_LENGTH {
        return Err(ImageConstraintViolation::ExceedsPerImageByteLimit {
            base64_len: base64.len(),
            limit: MAX_IMAGE_BASE64_LENGTH,
        });
    }
    let meta = sniff_image_base64(base64).ok_or(ImageConstraintViolation::InvalidBase64Header)?;
    if meta.format != declared {
        return Err(ImageConstraintViolation::FormatMismatch {
            declared: declared_media_type.to_owned(),
            detected: meta.format,
        });
    }
    if meta.width == 0 || meta.height == 0 {
        return Err(ImageConstraintViolation::ZeroDimensions);
    }
    if meta.width > ABSOLUTE_MAX_DIMENSION || meta.height > ABSOLUTE_MAX_DIMENSION {
        return Err(ImageConstraintViolation::ExceedsMaxDimension {
            width: meta.width,
            height: meta.height,
            max_dimension: ABSOLUTE_MAX_DIMENSION,
        });
    }
    Ok(meta)
}

#[derive(Debug, Clone, Copy)]
enum BlockPath {
    MessageContent {
        msg_idx: usize,
        block_idx: usize,
    },
    ToolResultContent {
        msg_idx: usize,
        tool_idx: usize,
        inner_idx: usize,
    },
}

struct ImageEntry {
    path: BlockPath,
    base64_len: Option<usize>,
    meta: Option<ImageMetadata>,
}

fn eviction_count(needed: usize, available: usize, stable_history: bool) -> usize {
    if needed == 0 {
        return 0;
    }
    if !stable_history {
        return needed.min(available);
    }
    let blocks = needed.div_ceil(STABLE_IMAGE_EVICTION_BLOCK);
    available.min(blocks.saturating_mul(STABLE_IMAGE_EVICTION_BLOCK))
}

fn textify_at(messages: &mut [JsonValue], path: BlockPath, text: &str) {
    let slot = match path {
        BlockPath::MessageContent { msg_idx, block_idx } => messages
            .get_mut(msg_idx)
            .and_then(JsonValue::as_object_mut)
            .and_then(|m| m.get_mut("content"))
            .and_then(JsonValue::as_array_mut)
            .and_then(|arr| arr.get_mut(block_idx)),
        BlockPath::ToolResultContent {
            msg_idx,
            tool_idx,
            inner_idx,
        } => messages
            .get_mut(msg_idx)
            .and_then(JsonValue::as_object_mut)
            .and_then(|m| m.get_mut("content"))
            .and_then(JsonValue::as_array_mut)
            .and_then(|arr| arr.get_mut(tool_idx))
            .and_then(JsonValue::as_object_mut)
            .and_then(|tr| tr.get_mut("content"))
            .and_then(JsonValue::as_array_mut)
            .and_then(|inner| inner.get_mut(inner_idx)),
    };
    let Some(target) = slot else {
        return;
    };
    let cc = target
        .as_object()
        .and_then(|o| o.get("cache_control"))
        .cloned();
    let mut replacement = JsonObject::new();
    replacement.set("type", JsonValue::from("text"));
    replacement.set("text", JsonValue::from(text));
    if let Some(cache_control) = cc {
        replacement.set("cache_control", cache_control);
    }
    *target = JsonValue::Object(replacement);
}

/// Enforces all 5 Anthropic image guard rules in place over wire `messages`, preserving any
/// `cache_control` breakpoint attached to a replaced image block.
/// Mirrors `enforceAnthropicImageLimits` (`src/adapters/anthropic-image-guard.ts`).
pub fn enforce_anthropic_image_limits(messages: &mut [JsonValue], stable_history: bool) -> bool {
    let mut entries: Vec<ImageEntry> = Vec::new();
    for (msg_idx, msg) in messages.iter().enumerate() {
        let Some(content) = msg
            .as_object()
            .and_then(|o| o.get("content"))
            .and_then(JsonValue::as_array)
        else {
            continue;
        };
        for (block_idx, block) in content.iter().enumerate() {
            let Some(bo) = block.as_object() else {
                continue;
            };
            match bo.get("type").and_then(JsonValue::as_str) {
                Some("image") => {
                    let b64 = bo
                        .get("source")
                        .and_then(JsonValue::as_object)
                        .filter(|s| s.get("type").and_then(JsonValue::as_str) == Some("base64"))
                        .and_then(|s| s.get("data"))
                        .and_then(JsonValue::as_str);
                    entries.push(ImageEntry {
                        path: BlockPath::MessageContent { msg_idx, block_idx },
                        base64_len: b64.map(str::len),
                        meta: b64.and_then(sniff_image_base64),
                    });
                }
                Some("tool_result") => {
                    if let Some(inner_arr) = bo.get("content").and_then(JsonValue::as_array) {
                        for (inner_idx, inner) in inner_arr.iter().enumerate() {
                            if let Some(io) = inner.as_object()
                                && io.get("type").and_then(JsonValue::as_str) == Some("image")
                            {
                                let b64 = io
                                    .get("source")
                                    .and_then(JsonValue::as_object)
                                    .filter(|s| {
                                        s.get("type").and_then(JsonValue::as_str) == Some("base64")
                                    })
                                    .and_then(|s| s.get("data"))
                                    .and_then(JsonValue::as_str);
                                entries.push(ImageEntry {
                                    path: BlockPath::ToolResultContent {
                                        msg_idx,
                                        tool_idx: block_idx,
                                        inner_idx,
                                    },
                                    base64_len: b64.map(str::len),
                                    meta: b64.and_then(sniff_image_base64),
                                });
                            }
                        }
                    }
                }
                _ => {}
            }
        }
    }

    if entries.is_empty() {
        return false;
    }

    let mut live: BTreeSet<usize> = (0..entries.len()).collect();
    let mut changed = false;

    // Rule 1: > 8000px per side (oriented).
    for (i, entry) in entries.iter().enumerate() {
        if let Some(meta) = entry.meta
            && (meta.width > ABSOLUTE_MAX_DIMENSION || meta.height > ABSOLUTE_MAX_DIMENSION)
        {
            textify_at(messages, entry.path, OVERSIZED_TEXT);
            live.remove(&i);
            changed = true;
        }
    }

    // Rule 1b: > 5 MiB per-image base64 cap.
    let rule1b_candidates: Vec<usize> = live.iter().copied().collect();
    for i in rule1b_candidates {
        if entries[i]
            .base64_len
            .is_some_and(|len| len > MAX_IMAGE_BASE64_LENGTH)
        {
            textify_at(messages, entries[i].path, PER_IMAGE_TOO_LARGE_TEXT);
            live.remove(&i);
            changed = true;
        }
    }

    // Rule 2: > 20 images when any live image has unknown dims or > 2000px side.
    let has_risky_for_many = live.iter().any(|&i| {
        entries[i].meta.is_none_or(|m| {
            m.width > MANY_IMAGE_MAX_DIMENSION || m.height > MANY_IMAGE_MAX_DIMENSION
        })
    });
    if has_risky_for_many && live.len() > MANY_IMAGE_THRESHOLD {
        let to_check: Vec<usize> = live.iter().copied().collect();
        for i in to_check {
            if live.len() <= MANY_IMAGE_THRESHOLD {
                break;
            }
            textify_at(messages, entries[i].path, OMITTED_TEXT);
            live.remove(&i);
            changed = true;
        }
    }

    // Rule 3: hard cap of 100 images per request.
    if live.len() > MAX_IMAGES_PER_REQUEST {
        let mut remaining = eviction_count(
            live.len() - MAX_IMAGES_PER_REQUEST,
            live.len(),
            stable_history,
        );
        let to_check: Vec<usize> = live.iter().copied().collect();
        for i in to_check {
            if remaining == 0 {
                break;
            }
            textify_at(messages, entries[i].path, OMITTED_TEXT);
            live.remove(&i);
            remaining -= 1;
            changed = true;
        }
    }

    // Rule 4: total base64 payload <= 20 MiB (oldest base64 dropped first; URL images exempt).
    let mut base64_sum: usize = live.iter().fold(0usize, |acc, &i| {
        acc.saturating_add(entries[i].base64_len.unwrap_or(0))
    });
    if base64_sum > TOTAL_IMAGE_BASE64_BUDGET {
        let to_check: Vec<usize> = live.iter().copied().collect();
        for i in to_check {
            if base64_sum <= TOTAL_IMAGE_BASE64_BUDGET {
                break;
            }
            let Some(len) = entries[i].base64_len else {
                continue;
            };
            textify_at(messages, entries[i].path, BYTE_BUDGET_TEXT);
            live.remove(&i);
            base64_sum = base64_sum.saturating_sub(len);
            changed = true;
        }
    }

    changed
}
