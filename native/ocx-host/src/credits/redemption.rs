//! Paid redemption coordinator for ChatGPT reset-credit, Anthropic reset-grant, and
//! Grok reset-coupon redemptions with strict at-most-once external send guarantees (P15-16).

use std::collections::BTreeMap;

use serde_json::Value;

use crate::quota_runtime::{
    QuotaClock, QuotaHttpMethod, QuotaHttpRequest, QuotaHttpTransport, parse_strict_https_url,
};
use crate::secret::SecretString;

use super::wire::{
    VendorRedeemClassification, classify_vendor_response, encode_grok_redeem_reset_envelope,
};
use super::{
    RedemptionLedgerError, RedemptionLedgerStore, RedemptionOpenDecision, RedemptionOpenRequest,
    RedemptionState, RedemptionTerminalOutcome, RedemptionVendor, anthropic_org_digest,
    codex_manual_physical_account_key, codex_manual_target_key, grok_account_key,
    is_valid_anthropic_grant_id, is_valid_codex_credit_id, is_valid_grok_token_id,
    is_valid_uuid_any, is_valid_uuid_v4,
};

const CHATGPT_CONSUME_PATH: &str = "/backend-api/wham/rate-limit-reset-credits/consume";
const CHATGPT_CONSUME_URL: &str =
    "https://chatgpt.com/backend-api/wham/rate-limit-reset-credits/consume";
const ANTHROPIC_API_HOST: &str = "api.anthropic.com";
const GROK_REDEEM_RESET_PATH: &str = "/prod_mc_billing.ConsumerUiSvc/RedeemReset";
const GROK_REDEEM_RESET_URL: &str = "https://grok.com/prod_mc_billing.ConsumerUiSvc/RedeemReset";
const DEFAULT_REDEEM_TIMEOUT_MS: u64 = 10_000;
const ANTHROPIC_REDEEM_TIMEOUT_MS: u64 = 25_000;

#[derive(Clone)]
pub struct ChatGptResetCreditRequest {
    pub operation_id: String,
    pub chatgpt_account_id: String,
    pub access_token: SecretString,
    pub credit_id: Option<String>,
    pub endpoint_override: Option<String>,
}

#[derive(Clone)]
pub struct AnthropicResetGrantRequest {
    pub operation_id: String,
    pub account_id: String,
    pub organization_uuid: String,
    pub grant_id: String,
    pub access_token: SecretString,
    pub origin_override: Option<String>,
}

#[derive(Clone)]
pub struct GrokResetCouponRequest {
    pub operation_id: String,
    pub account_id: String,
    pub token_id: String,
    pub access_token: SecretString,
    pub endpoint_override: Option<String>,
}

#[derive(Clone)]
pub enum RedemptionRequest {
    ChatGptResetCredit(ChatGptResetCreditRequest),
    AnthropicResetGrant(AnthropicResetGrantRequest),
    GrokResetCoupon(GrokResetCouponRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedemptionRejection {
    InvalidRequest(String),
    HostPinRejected(String),
    IdentityMismatch,
    TargetMismatch,
    LedgerUnavailable(String),
    LedgerCapacity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedemptionOutcome {
    Settled {
        operation_id: String,
        outcome: RedemptionTerminalOutcome,
        /// True when upstream confirmed the spend but the final ledger settle write failed.
        /// Callers must NEVER resend externally; the ledger keeps the operation `Dispatched`.
        ledger_settle_pending: bool,
    },
    Replayed {
        operation_id: String,
        outcome: RedemptionTerminalOutcome,
    },
    Blocked {
        blocking_operation_id: String,
        blocking_state: RedemptionState,
        same_operation: bool,
    },
    Uncertain {
        operation_id: String,
        reason: String,
    },
    Rejected(RedemptionRejection),
}

pub struct PaidRedemptionCoordinator<L, T, C> {
    ledger: L,
    transport: T,
    clock: C,
}

impl<L: RedemptionLedgerStore, T: QuotaHttpTransport, C: QuotaClock>
    PaidRedemptionCoordinator<L, T, C>
{
    pub fn new(ledger: L, transport: T, clock: C) -> Self {
        Self {
            ledger,
            transport,
            clock,
        }
    }

    pub fn ledger(&self) -> &L {
        &self.ledger
    }

    /// Execute one paid redemption with strict at-most-once external send guarantees.
    pub async fn execute(&self, request: RedemptionRequest) -> RedemptionOutcome {
        let prepared = match prepare_request(request) {
            Ok(p) => p,
            Err(rej) => return RedemptionOutcome::Rejected(rej),
        };

        let now = self.clock.now_ms();
        let decision = match self.ledger.open_or_inspect(&prepared.open, now) {
            Ok(d) => d,
            Err(err) => {
                return RedemptionOutcome::Rejected(RedemptionRejection::LedgerUnavailable(
                    err.to_string(),
                ));
            }
        };

        let operation_id = match decision {
            RedemptionOpenDecision::Execute { operation_id, .. } => operation_id,
            RedemptionOpenDecision::Replay(record) => {
                return match record.outcome {
                    Some(outcome) => RedemptionOutcome::Replayed {
                        operation_id: record.operation_id,
                        outcome,
                    },
                    None => RedemptionOutcome::Blocked {
                        blocking_operation_id: record.operation_id,
                        blocking_state: record.state,
                        same_operation: true,
                    },
                };
            }
            RedemptionOpenDecision::IdentityMismatch => {
                return RedemptionOutcome::Rejected(RedemptionRejection::IdentityMismatch);
            }
            RedemptionOpenDecision::TargetMismatch => {
                return RedemptionOutcome::Rejected(RedemptionRejection::TargetMismatch);
            }
            RedemptionOpenDecision::BlockedUnresolvedPrior {
                prior_operation_id,
                prior_state,
            } => {
                return RedemptionOutcome::Blocked {
                    blocking_operation_id: prior_operation_id,
                    blocking_state: prior_state,
                    same_operation: false,
                };
            }
            RedemptionOpenDecision::BlockedUnresolvedSelf {
                operation_id,
                state,
            } => {
                return RedemptionOutcome::Blocked {
                    blocking_operation_id: operation_id,
                    blocking_state: state,
                    same_operation: true,
                };
            }
            RedemptionOpenDecision::Capacity => {
                return RedemptionOutcome::Rejected(RedemptionRejection::LedgerCapacity);
            }
        };

        // Durably transition Reserved -> Dispatched BEFORE any byte touches the transport.
        // If this fails (crash/disk error or concurrent winner), abort with 0 external sends.
        if let Err(err) = self
            .ledger
            .mark_dispatched(&operation_id, self.clock.now_ms())
        {
            if matches!(err, RedemptionLedgerError::InvalidTransition(_))
                && let Ok(Some(current)) = self.ledger.get(&operation_id)
            {
                if current.state == RedemptionState::Settled
                    && let Some(outcome) = current.outcome
                {
                    return RedemptionOutcome::Replayed {
                        operation_id: current.operation_id,
                        outcome,
                    };
                }
                if current.state.is_unresolved_dispatch() {
                    return RedemptionOutcome::Blocked {
                        blocking_operation_id: current.operation_id,
                        blocking_state: current.state,
                        same_operation: true,
                    };
                }
            }
            return RedemptionOutcome::Rejected(RedemptionRejection::LedgerUnavailable(
                err.to_string(),
            ));
        }

        let response = match self.transport.send(prepared.http).await {
            Ok(resp) => resp,
            Err(err) => {
                let reason = err.to_string();
                let _ = self
                    .ledger
                    .mark_uncertain(&operation_id, &reason, self.clock.now_ms());
                return RedemptionOutcome::Uncertain {
                    operation_id,
                    reason,
                };
            }
        };

        match classify_vendor_response(prepared.open.vendor, &response) {
            VendorRedeemClassification::Terminal(outcome) => {
                match self
                    .ledger
                    .settle(&operation_id, &outcome, self.clock.now_ms())
                {
                    Ok(_) => RedemptionOutcome::Settled {
                        operation_id,
                        outcome,
                        ledger_settle_pending: false,
                    },
                    Err(_) => RedemptionOutcome::Settled {
                        operation_id,
                        outcome,
                        ledger_settle_pending: true,
                    },
                }
            }
            VendorRedeemClassification::Uncertain(reason) => {
                let _ = self
                    .ledger
                    .mark_uncertain(&operation_id, &reason, self.clock.now_ms());
                RedemptionOutcome::Uncertain {
                    operation_id,
                    reason,
                }
            }
        }
    }
}

struct PreparedRedemption {
    open: RedemptionOpenRequest,
    http: QuotaHttpRequest,
}

fn prepare_request(request: RedemptionRequest) -> Result<PreparedRedemption, RedemptionRejection> {
    match request {
        RedemptionRequest::ChatGptResetCredit(req) => prepare_chatgpt(req),
        RedemptionRequest::AnthropicResetGrant(req) => prepare_anthropic(req),
        RedemptionRequest::GrokResetCoupon(req) => prepare_grok(req),
    }
}

fn prepare_chatgpt(
    req: ChatGptResetCreditRequest,
) -> Result<PreparedRedemption, RedemptionRejection> {
    if !is_valid_uuid_v4(&req.operation_id) {
        return Err(RedemptionRejection::InvalidRequest(
            "ChatGPT reset-credit operation_id must be a lowercase RFC-4122 v4 UUID".to_owned(),
        ));
    }
    let Some(account_key) = codex_manual_physical_account_key(&req.chatgpt_account_id) else {
        return Err(RedemptionRejection::InvalidRequest(
            "chatgpt_account_id must not be empty".to_owned(),
        ));
    };
    let target_key = match &req.credit_id {
        Some(id) => {
            if !is_valid_codex_credit_id(id) {
                return Err(RedemptionRejection::InvalidRequest(
                    "invalid ChatGPT credit_id".to_owned(),
                ));
            }
            codex_manual_target_key(id)
        }
        None => None,
    };
    let url = req
        .endpoint_override
        .as_deref()
        .unwrap_or(CHATGPT_CONSUME_URL);
    let parsed = parse_strict_https_url(url, false)
        .map_err(|e| RedemptionRejection::HostPinRejected(e.reason))?;
    if parsed.host != "chatgpt.com" || parsed.path != CHATGPT_CONSUME_PATH {
        return Err(RedemptionRejection::HostPinRejected(
            "ChatGPT reset-credit endpoint must match canonical host and path".to_owned(),
        ));
    }
    let canonical_url = parsed.canonical_url();

    let mut body_obj = serde_json::Map::new();
    body_obj.insert(
        "redeem_request_id".to_owned(),
        Value::String(req.operation_id.clone()),
    );
    if let Some(cid) = &req.credit_id {
        body_obj.insert("credit_id".to_owned(), Value::String(cid.clone()));
    }
    let headers = BTreeMap::from([
        ("Accept".to_owned(), "application/json".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        (
            "ChatGPT-Account-Id".to_owned(),
            req.chatgpt_account_id.trim().to_owned(),
        ),
    ]);
    let http = QuotaHttpRequest {
        method: QuotaHttpMethod::Post,
        url: canonical_url,
        headers,
        secret_headers: vec![(
            "Authorization".to_owned(),
            SecretString::new(format!("Bearer {}", req.access_token.expose_secret())),
        )],
        body: Value::Object(body_obj).to_string().into_bytes(),
        timeout_ms: DEFAULT_REDEEM_TIMEOUT_MS,
    };
    Ok(PreparedRedemption {
        open: RedemptionOpenRequest {
            operation_id: req.operation_id,
            vendor: RedemptionVendor::ChatGptResetCredit,
            account_key,
            target_key,
        },
        http,
    })
}

fn prepare_anthropic(
    req: AnthropicResetGrantRequest,
) -> Result<PreparedRedemption, RedemptionRejection> {
    if !is_valid_uuid_v4(&req.operation_id) {
        return Err(RedemptionRejection::InvalidRequest(
            "Anthropic reset-grant operation_id must be a lowercase RFC-4122 v4 UUID".to_owned(),
        ));
    }
    if req.account_id.trim().is_empty() {
        return Err(RedemptionRejection::InvalidRequest(
            "account_id must not be empty".to_owned(),
        ));
    }
    if !is_valid_uuid_any(&req.organization_uuid) {
        return Err(RedemptionRejection::InvalidRequest(
            "invalid Anthropic organization_uuid".to_owned(),
        ));
    }
    if !is_valid_anthropic_grant_id(&req.grant_id) {
        return Err(RedemptionRejection::InvalidRequest(
            "invalid Anthropic grant_id".to_owned(),
        ));
    }
    let Some(org_digest) = anthropic_org_digest(&req.organization_uuid) else {
        return Err(RedemptionRejection::InvalidRequest(
            "invalid Anthropic organization_uuid".to_owned(),
        ));
    };
    let origin = req
        .origin_override
        .as_deref()
        .unwrap_or("https://api.anthropic.com");
    let parsed_origin = parse_strict_https_url(origin, false)
        .map_err(|e| RedemptionRejection::HostPinRejected(e.reason))?;
    if parsed_origin.host != ANTHROPIC_API_HOST || !parsed_origin.path.is_empty() {
        return Err(RedemptionRejection::HostPinRejected(
            "Anthropic reset-grant origin must be exact https://api.anthropic.com".to_owned(),
        ));
    }
    let url = format!(
        "{}/api/organizations/{}/reset_rate_limits",
        parsed_origin.origin(),
        req.organization_uuid.to_ascii_lowercase()
    );
    let canonical_url = parse_strict_https_url(&url, false)
        .map_err(|e| RedemptionRejection::HostPinRejected(e.reason))?
        .canonical_url();

    let payload = serde_json::json!({
        "program": "cedar_ember",
        "grant_id": req.grant_id,
        "request_id": req.operation_id,
    });
    let headers = BTreeMap::from([
        ("Accept".to_owned(), "application/json".to_owned()),
        ("Content-Type".to_owned(), "application/json".to_owned()),
        ("anthropic-beta".to_owned(), "oauth-2025-04-20".to_owned()),
    ]);
    let http = QuotaHttpRequest {
        method: QuotaHttpMethod::Post,
        url: canonical_url,
        headers,
        secret_headers: vec![(
            "Authorization".to_owned(),
            SecretString::new(format!("Bearer {}", req.access_token.expose_secret())),
        )],
        body: payload.to_string().into_bytes(),
        timeout_ms: ANTHROPIC_REDEEM_TIMEOUT_MS,
    };
    let account_key = format!("{}:{org_digest}", req.account_id.trim());
    Ok(PreparedRedemption {
        open: RedemptionOpenRequest {
            operation_id: req.operation_id,
            vendor: RedemptionVendor::AnthropicResetGrant,
            account_key,
            target_key: Some(req.grant_id),
        },
        http,
    })
}

fn prepare_grok(req: GrokResetCouponRequest) -> Result<PreparedRedemption, RedemptionRejection> {
    if !is_valid_uuid_v4(&req.operation_id) {
        return Err(RedemptionRejection::InvalidRequest(
            "Grok reset-coupon operation_id must be a lowercase RFC-4122 v4 UUID".to_owned(),
        ));
    }
    let Some(account_key) = grok_account_key(&req.account_id) else {
        return Err(RedemptionRejection::InvalidRequest(
            "account_id must not be empty".to_owned(),
        ));
    };
    if !is_valid_grok_token_id(&req.token_id) {
        return Err(RedemptionRejection::InvalidRequest(
            "invalid Grok coupon token_id".to_owned(),
        ));
    }
    let url = req
        .endpoint_override
        .as_deref()
        .unwrap_or(GROK_REDEEM_RESET_URL);
    let parsed = parse_strict_https_url(url, false)
        .map_err(|e| RedemptionRejection::HostPinRejected(e.reason))?;
    if parsed.host != "grok.com" || parsed.path != GROK_REDEEM_RESET_PATH {
        return Err(RedemptionRejection::HostPinRejected(
            "Grok reset-coupon endpoint must match canonical host and path".to_owned(),
        ));
    }
    let canonical_url = parsed.canonical_url();

    let envelope = encode_grok_redeem_reset_envelope(&req.token_id);
    let headers = BTreeMap::from([
        (
            "Content-Type".to_owned(),
            "application/grpc-web+proto".to_owned(),
        ),
        ("X-Grpc-Web".to_owned(), "1".to_owned()),
        ("Accept".to_owned(), "application/grpc-web+proto".to_owned()),
        ("x-xai-token-auth".to_owned(), "xai-grok-cli".to_owned()),
    ]);
    let http = QuotaHttpRequest {
        method: QuotaHttpMethod::Post,
        url: canonical_url,
        headers,
        secret_headers: vec![(
            "Authorization".to_owned(),
            SecretString::new(format!("Bearer {}", req.access_token.expose_secret())),
        )],
        body: envelope,
        timeout_ms: DEFAULT_REDEEM_TIMEOUT_MS,
    };
    Ok(PreparedRedemption {
        open: RedemptionOpenRequest {
            operation_id: req.operation_id,
            vendor: RedemptionVendor::GrokResetCoupon,
            account_key,
            target_key: Some(req.token_id),
        },
        http,
    })
}
