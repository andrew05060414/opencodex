//! Irreversible paid redemption coordinator and abstract ledger store boundary (P15-16).
//! Decoupled from concrete storage so Wave 6D `ledgers::redemptions` plugs in without conflict.

pub mod redemption;
pub mod wire;

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::quota_runtime::sha256_domain_hex;

pub use redemption::{
    AnthropicResetGrantRequest, ChatGptResetCreditRequest, GrokResetCouponRequest,
    PaidRedemptionCoordinator, RedemptionOutcome, RedemptionRejection, RedemptionRequest,
};
pub use wire::{decode_grpc_web_confirmed_status, encode_grok_redeem_reset_envelope};

pub const DEFAULT_MAX_LEDGER_OPERATIONS: usize = 4_096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedemptionVendor {
    ChatGptResetCredit,
    AnthropicResetGrant,
    GrokResetCoupon,
}

impl RedemptionVendor {
    pub fn as_domain_str(self) -> &'static str {
        match self {
            Self::ChatGptResetCredit => "chatgpt-reset-credit",
            Self::AnthropicResetGrant => "anthropic-reset-grant",
            Self::GrokResetCoupon => "grok-reset-coupon",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RedemptionState {
    /// Reserved in durable ledger before any external dispatch (safe to resume on crash).
    Reserved,
    /// Durably marked dispatched immediately before external send (never auto-resend).
    Dispatched,
    /// Post-dispatch outcome unknown (timeout, 5xx, redirect, crash after send); blocks new spends.
    Uncertain,
    /// Confirmed terminal outcome persisted.
    Settled,
}

impl RedemptionState {
    pub fn is_unresolved_dispatch(self) -> bool {
        matches!(self, Self::Dispatched | Self::Uncertain)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedemptionTerminalOutcome {
    pub code: String,
    pub spent: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_left: Option<u64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cleared_windows: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RedemptionRecord {
    pub operation_id: String,
    pub vendor: RedemptionVendor,
    pub account_key: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_key: Option<String>,
    pub state: RedemptionState,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub outcome: Option<RedemptionTerminalOutcome>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uncertain_reason: Option<String>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RedemptionOpenRequest {
    pub operation_id: String,
    pub vendor: RedemptionVendor,
    pub account_key: String,
    pub target_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedemptionOpenDecision {
    Execute {
        operation_id: String,
        resumed_from_reserved: bool,
    },
    Replay(RedemptionRecord),
    IdentityMismatch,
    TargetMismatch,
    BlockedUnresolvedPrior {
        prior_operation_id: String,
        prior_state: RedemptionState,
    },
    BlockedUnresolvedSelf {
        operation_id: String,
        state: RedemptionState,
    },
    Capacity,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedemptionLedgerError {
    Busy,
    Unavailable(String),
    WriteFailed(String),
    NotFound,
    InvalidTransition(String),
}

impl fmt::Display for RedemptionLedgerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => f.write_str("redemption ledger lock busy"),
            Self::Unavailable(msg) => write!(f, "redemption ledger unavailable: {msg}"),
            Self::WriteFailed(msg) => write!(f, "redemption ledger write failed: {msg}"),
            Self::NotFound => f.write_str("redemption operation not found"),
            Self::InvalidTransition(msg) => write!(f, "invalid redemption state transition: {msg}"),
        }
    }
}

impl std::error::Error for RedemptionLedgerError {}

/// Abstract durable ledger store boundary (implemented by Wave 6D `ledgers::redemptions` or
/// `InMemoryRedemptionLedger` in offline tests).
pub trait RedemptionLedgerStore: Send + Sync {
    fn open_or_inspect(
        &self,
        request: &RedemptionOpenRequest,
        now_ms: u64,
    ) -> Result<RedemptionOpenDecision, RedemptionLedgerError>;

    fn mark_dispatched(&self, operation_id: &str, now_ms: u64)
    -> Result<(), RedemptionLedgerError>;

    fn mark_uncertain(
        &self,
        operation_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<(), RedemptionLedgerError>;

    fn settle(
        &self,
        operation_id: &str,
        outcome: &RedemptionTerminalOutcome,
        now_ms: u64,
    ) -> Result<RedemptionRecord, RedemptionLedgerError>;

    fn get(&self, operation_id: &str) -> Result<Option<RedemptionRecord>, RedemptionLedgerError>;
}

/// Exact TS digest parity: `sha256("codex-reset-credit-operation\0" + account_id)`.
pub fn codex_recovery_account_key(account_id: &str) -> String {
    sha256_domain_hex("codex-reset-credit-operation", account_id)
}

/// Exact TS digest parity: `sha256("codex-reset-credit-manual-physical\0" + chatgpt_account_id.trim())`.
pub fn codex_manual_physical_account_key(chatgpt_account_id: &str) -> Option<String> {
    let trimmed = chatgpt_account_id.trim();
    (!trimmed.is_empty()).then(|| sha256_domain_hex("codex-reset-credit-manual-physical", trimmed))
}

/// Exact TS digest parity: `sha256("codex-reset-credit-manual-target\0" + credit_id)`.
pub fn codex_manual_target_key(credit_id: &str) -> Option<String> {
    is_valid_codex_credit_id(credit_id)
        .then(|| sha256_domain_hex("codex-reset-credit-manual-target", credit_id))
}

/// Exact TS digest parity: `sha256("opencodex-anthropic-reset-org\0" + org_uuid.to_lowercase())`.
pub fn anthropic_org_digest(organization_uuid: &str) -> Option<String> {
    is_valid_uuid_any(organization_uuid).then(|| {
        sha256_domain_hex(
            "opencodex-anthropic-reset-org",
            &organization_uuid.to_ascii_lowercase(),
        )
    })
}

pub fn grok_account_key(account_id: &str) -> Option<String> {
    let trimmed = account_id.trim();
    (!trimmed.is_empty()).then(|| sha256_domain_hex("grok-reset-coupon-operation", trimmed))
}

/// Deterministic cross-engine RFC-4122 v4-formatted operation ID derived from canonical inputs.
/// Both TS and Rust produce the exact same lowercase UUIDv4 string for identical inputs.
pub fn deterministic_operation_id_v4(
    vendor: RedemptionVendor,
    account_key: &str,
    target_key: Option<&str>,
    nonce: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"opencodex-redemption-op-v1\0");
    hasher.update(vendor.as_domain_str().as_bytes());
    hasher.update([0u8]);
    hasher.update(account_key.as_bytes());
    hasher.update([0u8]);
    hasher.update(target_key.unwrap_or("").as_bytes());
    hasher.update([0u8]);
    hasher.update(nonce.as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15],
    )
}

pub fn is_valid_uuid_v4(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    for (idx, &b) in bytes.iter().enumerate() {
        if matches!(idx, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return false;
            }
        } else if idx == 14 {
            if b != b'4' {
                return false;
            }
        } else if idx == 19 {
            if !matches!(b, b'8' | b'9' | b'a' | b'b') {
                return false;
            }
        } else if !matches!(b, b'0'..=b'9' | b'a'..=b'f') {
            return false;
        }
    }
    true
}

pub fn is_valid_uuid_any(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return false;
    }
    bytes.iter().enumerate().all(|(idx, &b)| {
        if matches!(idx, 8 | 13 | 18 | 23) {
            b == b'-'
        } else {
            b.is_ascii_hexdigit()
        }
    })
}

pub fn is_valid_codex_credit_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

pub fn is_valid_anthropic_grant_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 40
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

pub fn is_valid_grok_token_id(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

#[derive(Debug, Default, Clone)]
pub struct LedgerFaultConfig {
    pub fail_open: bool,
    pub fail_mark_dispatched: bool,
    pub fail_settle: bool,
}

/// Thread-safe reference `RedemptionLedgerStore` implementing strict at-most-once state rules.
#[derive(Debug)]
pub struct InMemoryRedemptionLedger {
    max_entries: usize,
    records: Mutex<HashMap<String, RedemptionRecord>>,
    faults: Mutex<LedgerFaultConfig>,
}

impl Default for InMemoryRedemptionLedger {
    fn default() -> Self {
        Self::new(DEFAULT_MAX_LEDGER_OPERATIONS)
    }
}

impl InMemoryRedemptionLedger {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries,
            records: Mutex::new(HashMap::new()),
            faults: Mutex::new(LedgerFaultConfig::default()),
        }
    }

    pub fn set_faults(&self, config: LedgerFaultConfig) {
        *self.faults.lock().unwrap_or_else(|e| e.into_inner()) = config;
    }

    pub fn all_records(&self) -> Vec<RedemptionRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .cloned()
            .collect()
    }
}

impl RedemptionLedgerStore for InMemoryRedemptionLedger {
    fn open_or_inspect(
        &self,
        request: &RedemptionOpenRequest,
        now_ms: u64,
    ) -> Result<RedemptionOpenDecision, RedemptionLedgerError> {
        if self
            .faults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_open
        {
            return Err(RedemptionLedgerError::Unavailable(
                "injected open failure".to_owned(),
            ));
        }
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(&request.operation_id) {
            if existing.vendor != request.vendor || existing.account_key != request.account_key {
                return Ok(RedemptionOpenDecision::IdentityMismatch);
            }
            if existing.target_key != request.target_key {
                return Ok(RedemptionOpenDecision::TargetMismatch);
            }
            return Ok(match existing.state {
                RedemptionState::Settled => RedemptionOpenDecision::Replay(existing.clone()),
                RedemptionState::Reserved => RedemptionOpenDecision::Execute {
                    operation_id: existing.operation_id.clone(),
                    resumed_from_reserved: true,
                },
                state @ (RedemptionState::Dispatched | RedemptionState::Uncertain) => {
                    RedemptionOpenDecision::BlockedUnresolvedSelf {
                        operation_id: existing.operation_id.clone(),
                        state,
                    }
                }
            });
        }

        if let Some(prior) = guard.values().find(|rec| {
            rec.vendor == request.vendor
                && rec.account_key == request.account_key
                && rec.state != RedemptionState::Settled
        }) {
            return Ok(RedemptionOpenDecision::BlockedUnresolvedPrior {
                prior_operation_id: prior.operation_id.clone(),
                prior_state: prior.state,
            });
        }

        if guard.len() >= self.max_entries {
            return Ok(RedemptionOpenDecision::Capacity);
        }

        let record = RedemptionRecord {
            operation_id: request.operation_id.clone(),
            vendor: request.vendor,
            account_key: request.account_key.clone(),
            target_key: request.target_key.clone(),
            state: RedemptionState::Reserved,
            outcome: None,
            uncertain_reason: None,
            created_at: now_ms,
            updated_at: now_ms,
        };
        guard.insert(request.operation_id.clone(), record);
        Ok(RedemptionOpenDecision::Execute {
            operation_id: request.operation_id.clone(),
            resumed_from_reserved: false,
        })
    }

    fn mark_dispatched(
        &self,
        operation_id: &str,
        now_ms: u64,
    ) -> Result<(), RedemptionLedgerError> {
        if self
            .faults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_mark_dispatched
        {
            return Err(RedemptionLedgerError::WriteFailed(
                "injected pre-dispatch commit failure".to_owned(),
            ));
        }
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let (vendor, account_key) = {
            let record = guard
                .get(operation_id)
                .ok_or(RedemptionLedgerError::NotFound)?;
            if record.state != RedemptionState::Reserved {
                return Err(RedemptionLedgerError::InvalidTransition(format!(
                    "cannot mark_dispatched from {:?}",
                    record.state
                )));
            }
            (record.vendor, record.account_key.clone())
        };
        if guard.values().any(|other| {
            other.operation_id != operation_id
                && other.vendor == vendor
                && other.account_key == account_key
                && other.state.is_unresolved_dispatch()
        }) {
            return Err(RedemptionLedgerError::InvalidTransition(
                "another operation for this account is already unresolved".to_owned(),
            ));
        }
        let record = guard
            .get_mut(operation_id)
            .ok_or(RedemptionLedgerError::NotFound)?;
        record.state = RedemptionState::Dispatched;
        record.updated_at = record.updated_at.max(now_ms);
        Ok(())
    }

    fn mark_uncertain(
        &self,
        operation_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<(), RedemptionLedgerError> {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let record = guard
            .get_mut(operation_id)
            .ok_or(RedemptionLedgerError::NotFound)?;
        if record.state == RedemptionState::Settled {
            return Err(RedemptionLedgerError::InvalidTransition(
                "cannot mark settled operation uncertain".to_owned(),
            ));
        }
        record.state = RedemptionState::Uncertain;
        record.uncertain_reason = Some(reason.to_owned());
        record.updated_at = record.updated_at.max(now_ms);
        Ok(())
    }

    fn settle(
        &self,
        operation_id: &str,
        outcome: &RedemptionTerminalOutcome,
        now_ms: u64,
    ) -> Result<RedemptionRecord, RedemptionLedgerError> {
        if self
            .faults
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .fail_settle
        {
            return Err(RedemptionLedgerError::WriteFailed(
                "injected settle failure".to_owned(),
            ));
        }
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let record = guard
            .get_mut(operation_id)
            .ok_or(RedemptionLedgerError::NotFound)?;
        if record.state == RedemptionState::Settled {
            return Ok(record.clone());
        }
        record.state = RedemptionState::Settled;
        record.outcome = Some(outcome.clone());
        record.uncertain_reason = None;
        record.updated_at = record.updated_at.max(now_ms);
        Ok(record.clone())
    }

    fn get(&self, operation_id: &str) -> Result<Option<RedemptionRecord>, RedemptionLedgerError> {
        let guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        Ok(guard.get(operation_id).cloned())
    }
}

impl<L: RedemptionLedgerStore + ?Sized> RedemptionLedgerStore for Arc<L> {
    fn open_or_inspect(
        &self,
        request: &RedemptionOpenRequest,
        now_ms: u64,
    ) -> Result<RedemptionOpenDecision, RedemptionLedgerError> {
        (**self).open_or_inspect(request, now_ms)
    }

    fn mark_dispatched(
        &self,
        operation_id: &str,
        now_ms: u64,
    ) -> Result<(), RedemptionLedgerError> {
        (**self).mark_dispatched(operation_id, now_ms)
    }

    fn mark_uncertain(
        &self,
        operation_id: &str,
        reason: &str,
        now_ms: u64,
    ) -> Result<(), RedemptionLedgerError> {
        (**self).mark_uncertain(operation_id, reason, now_ms)
    }

    fn settle(
        &self,
        operation_id: &str,
        outcome: &RedemptionTerminalOutcome,
        now_ms: u64,
    ) -> Result<RedemptionRecord, RedemptionLedgerError> {
        (**self).settle(operation_id, outcome, now_ms)
    }

    fn get(&self, operation_id: &str) -> Result<Option<RedemptionRecord>, RedemptionLedgerError> {
        (**self).get(operation_id)
    }
}
