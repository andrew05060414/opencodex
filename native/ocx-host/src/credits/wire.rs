//! Wire encoders/decoders and upstream response classifiers for paid redemptions.

use serde_json::Value;

use crate::quota_runtime::QuotaHttpResponse;

use super::{RedemptionTerminalOutcome, RedemptionVendor};

const MAX_REDEEM_RESPONSE_BYTES: usize = 512 * 1024;

pub(crate) enum VendorRedeemClassification {
    Terminal(RedemptionTerminalOutcome),
    Uncertain(String),
}

pub(crate) fn classify_vendor_response(
    vendor: RedemptionVendor,
    response: &QuotaHttpResponse,
) -> VendorRedeemClassification {
    if (300..400).contains(&response.status) {
        return VendorRedeemClassification::Uncertain(format!(
            "redirect {} refused after dispatch",
            response.status
        ));
    }
    if response.body.len() > MAX_REDEEM_RESPONSE_BYTES {
        return VendorRedeemClassification::Uncertain("oversized redemption response".to_owned());
    }
    match vendor {
        RedemptionVendor::ChatGptResetCredit => classify_chatgpt_response(response),
        RedemptionVendor::AnthropicResetGrant => classify_anthropic_response(response),
        RedemptionVendor::GrokResetCoupon => classify_grok_response(response),
    }
}

fn classify_chatgpt_response(response: &QuotaHttpResponse) -> VendorRedeemClassification {
    if !(200..300).contains(&response.status) {
        return VendorRedeemClassification::Uncertain(format!("upstream HTTP {}", response.status));
    }
    let Ok(body) = serde_json::from_slice::<Value>(&response.body) else {
        return VendorRedeemClassification::Uncertain(
            "invalid JSON in ChatGPT reset-credit response".to_owned(),
        );
    };
    let Some(code) = body.get("code").and_then(Value::as_str) else {
        return VendorRedeemClassification::Uncertain(
            "missing code in ChatGPT reset-credit response".to_owned(),
        );
    };
    match code {
        "reset" | "already_redeemed" => {
            VendorRedeemClassification::Terminal(RedemptionTerminalOutcome {
                code: code.to_owned(),
                spent: true,
                resets_left: None,
                cleared_windows: Vec::new(),
            })
        }
        "nothing_to_reset" | "no_credit" => {
            VendorRedeemClassification::Terminal(RedemptionTerminalOutcome {
                code: code.to_owned(),
                spent: false,
                resets_left: None,
                cleared_windows: Vec::new(),
            })
        }
        _ => VendorRedeemClassification::Uncertain(
            "unrecognized ChatGPT reset-credit consume code".to_owned(),
        ),
    }
}

fn classify_anthropic_response(response: &QuotaHttpResponse) -> VendorRedeemClassification {
    // 429 and 401/403 prove the Anthropic claim did not spend (`claimAnthropicResetGrant` in TS).
    if response.status == 429 {
        return VendorRedeemClassification::Terminal(RedemptionTerminalOutcome {
            code: "rate_limited".to_owned(),
            spent: false,
            resets_left: None,
            cleared_windows: Vec::new(),
        });
    }
    if response.status == 401 || response.status == 403 {
        return VendorRedeemClassification::Terminal(RedemptionTerminalOutcome {
            code: "auth_error".to_owned(),
            spent: false,
            resets_left: None,
            cleared_windows: Vec::new(),
        });
    }
    if !(200..300).contains(&response.status) {
        return VendorRedeemClassification::Uncertain(format!("upstream HTTP {}", response.status));
    }
    let Ok(body) = serde_json::from_slice::<Value>(&response.body) else {
        return VendorRedeemClassification::Uncertain(
            "invalid JSON in Anthropic reset-grant response".to_owned(),
        );
    };
    let Some(result) = body.get("result").and_then(Value::as_str) else {
        return VendorRedeemClassification::Uncertain(
            "missing result in Anthropic reset-grant response".to_owned(),
        );
    };
    let spent = match result {
        "reset" | "already_used" => true,
        "not_limited" | "cooldown" | "ineligible" | "unavailable" => false,
        _ => {
            return VendorRedeemClassification::Uncertain(
                "unrecognized Anthropic reset-grant result".to_owned(),
            );
        }
    };
    let resets_left = body.get("resets_left").and_then(Value::as_u64);
    let cleared_windows = body
        .get("cleared")
        .and_then(Value::as_array)
        .map(|items| {
            ["five_hour", "seven_day", "seven_day_overage_included"]
                .into_iter()
                .filter(|canonical| items.iter().any(|item| item.as_str() == Some(*canonical)))
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();
    VendorRedeemClassification::Terminal(RedemptionTerminalOutcome {
        code: result.to_owned(),
        spent,
        resets_left,
        cleared_windows,
    })
}

fn classify_grok_response(response: &QuotaHttpResponse) -> VendorRedeemClassification {
    if !(200..300).contains(&response.status) {
        return VendorRedeemClassification::Uncertain(format!("upstream HTTP {}", response.status));
    }
    match decode_grpc_web_confirmed_status(&response.body) {
        Ok(0) => VendorRedeemClassification::Terminal(RedemptionTerminalOutcome {
            code: "redeemed".to_owned(),
            spent: true,
            resets_left: None,
            cleared_windows: Vec::new(),
        }),
        Ok(status) => VendorRedeemClassification::Uncertain(format!(
            "Grok RedeemReset non-zero gRPC status {status}"
        )),
        Err(reason) => VendorRedeemClassification::Uncertain(reason),
    }
}

fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
    while value >= 0x80 {
        out.push(((value as u8) & 0x7f) | 0x80);
        value >>= 7;
    }
    out.push((value as u8) & 0x7f);
}

/// Encode `RedeemResetRequest { string token_id = 1; }` inside a 5-byte gRPC-Web data frame.
pub fn encode_grok_redeem_reset_envelope(token_id: &str) -> Vec<u8> {
    let token_bytes = token_id.as_bytes();
    let mut proto = Vec::with_capacity(token_bytes.len() + 12);
    encode_varint((1 << 3) | 2, &mut proto);
    encode_varint(token_bytes.len() as u64, &mut proto);
    proto.extend_from_slice(token_bytes);

    let len = u32::try_from(proto.len()).unwrap_or(u32::MAX);
    let mut envelope = Vec::with_capacity(5 + proto.len());
    envelope.push(0x00);
    envelope.extend_from_slice(&len.to_be_bytes());
    envelope.extend_from_slice(&proto);
    envelope
}

/// Strictly decode gRPC-Web framing and require an explicit, consistent `grpc-status` trailer
/// (`assertConfirmedCouponStatus` in `src/grok/reset-coupons.ts`).
pub fn decode_grpc_web_confirmed_status(bytes: &[u8]) -> Result<u32, String> {
    let mut offset = 0usize;
    let mut first_trailer: Option<&[u8]> = None;
    let mut status_values: Vec<String> = Vec::new();

    while offset + 5 <= bytes.len() {
        let flag = bytes[offset];
        let len = u32::from_be_bytes([
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
            bytes[offset + 4],
        ]) as usize;
        let frame_start = offset + 5;
        let Some(frame_end) = frame_start.checked_add(len) else {
            return Err("gRPC-Web frame length overflow".to_owned());
        };
        if frame_end > bytes.len() {
            return Err("incomplete gRPC-Web frame".to_owned());
        }
        let payload = &bytes[frame_start..frame_end];
        match flag {
            0x00 => {
                if first_trailer.is_some() {
                    return Err("gRPC-Web data frame appeared after trailer".to_owned());
                }
            }
            0x80 => {
                if let Some(prev) = first_trailer {
                    if prev != payload {
                        return Err("conflicting gRPC-Web trailer frames".to_owned());
                    }
                } else {
                    first_trailer = Some(payload);
                }
                let text = std::str::from_utf8(payload)
                    .map_err(|_| "non-UTF8 gRPC-Web trailer".to_owned())?;
                for line in text.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.trim().eq_ignore_ascii_case("grpc-status")
                    {
                        status_values.push(v.trim().to_owned());
                    }
                }
            }
            _ => return Err("unknown gRPC-Web frame flag".to_owned()),
        }
        offset = frame_end;
    }

    if offset != bytes.len() {
        return Err("trailing truncated bytes in gRPC-Web response".to_owned());
    }
    let Some(first) = status_values.first() else {
        return Err("missing grpc-status trailer".to_owned());
    };
    if !first.bytes().all(|b| b.is_ascii_digit()) || first.is_empty() {
        return Err("malformed grpc-status value".to_owned());
    }
    if status_values.iter().any(|v| v != first) {
        return Err("inconsistent grpc-status trailers".to_owned());
    }
    first
        .parse::<u32>()
        .map_err(|_| "grpc-status integer overflow".to_owned())
}
