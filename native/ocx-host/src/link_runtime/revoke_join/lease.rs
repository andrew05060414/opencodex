use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use super::super::child_ops::format_iso8601_utc_ms;
use super::super::crypto_codec::{constant_time_eq, hex_encode_lower};
use super::super::fs_io::{PrivateFsError, csprng_hex, sha256_bytes};
use super::super::store::{
    LinkChildKind, LinkDirection, LinkLease, LinkOverrides, LinkRecord, LinkStore, LinkStoreError,
    LinkStoreHandle, new_link_id,
};
use super::super::validation::{is_valid_instance_id, is_valid_link_port};
use super::retirement::read_link_retirement;

pub const LEASE_TTL_MIN_SECONDS: u64 = 30;
pub const LEASE_TTL_MAX_SECONDS: u64 = 30 * 24 * 60 * 60;
pub const LEASE_SWEEP_INTERVAL_MS: u64 = 5_000;
pub const MAX_EPHEMERAL_LEASES: usize = 32;
const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

/// One-time ephemeral link key returned ONCE in the issue response and NEVER persisted in plaintext.
#[derive(Clone, PartialEq, Eq)]
pub struct OneTimeLeaseKey(String);

impl OneTimeLeaseKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Debug for OneTimeLeaseKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("OneTimeLeaseKey(<redacted>)")
    }
}

/// Public lease status projection — omits `key_fingerprint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LinkLeaseStatus {
    pub instance_id: String,
    pub generation: u64,
    pub expires_at: String,
}

impl From<&LinkLease> for LinkLeaseStatus {
    fn from(lease: &LinkLease) -> Self {
        Self {
            instance_id: lease.instance_id.clone(),
            generation: lease.generation,
            expires_at: lease.expires_at.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IssuedEphemeralLease {
    pub link_id: String,
    pub api_key_id: String,
    pub key: OneTimeLeaseKey,
    pub lease: LinkLeaseStatus,
    pub replaced_link_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenewedEphemeralLease {
    pub link_id: String,
    pub lease: LinkLeaseStatus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EphemeralIssueRefusal {
    GenerationStale,
    GenerationExists,
    LinkExists,
    LeaseLimit,
    RetirementInProgress,
    LeaseNotFound,
    LeaseExpired,
    GenerationMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EphemeralIssuePlan {
    Allow { prior_link_id: Option<String> },
    Refuse(EphemeralIssueRefusal),
}

#[derive(Debug)]
pub enum LeaseError {
    InvalidInstanceId,
    InvalidGeneration,
    InvalidTtlSeconds,
    InvalidTunnelPort,
    Refused(EphemeralIssueRefusal),
    Store(LinkStoreError),
    Fs(PrivateFsError),
}

impl fmt::Display for LeaseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInstanceId => write!(f, "invalid ephemeral lease instanceId"),
            Self::InvalidGeneration => write!(f, "invalid ephemeral lease generation"),
            Self::InvalidTtlSeconds => write!(f, "ephemeral lease TTL out of bounds (30s..=30d)"),
            Self::InvalidTunnelPort => write!(f, "invalid tunnel port for ephemeral lease"),
            Self::Refused(code) => write!(f, "ephemeral lease refused: {code:?}"),
            Self::Store(err) => write!(f, "{err}"),
            Self::Fs(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for LeaseError {}

impl From<LinkStoreError> for LeaseError {
    fn from(err: LinkStoreError) -> Self {
        Self::Store(err)
    }
}

impl From<PrivateFsError> for LeaseError {
    fn from(err: PrivateFsError) -> Self {
        Self::Fs(err)
    }
}

pub fn lease_key_fingerprint(raw_key: &str) -> String {
    hex_encode_lower(&sha256_bytes(raw_key.as_bytes()))
}

/// Constant-time key verification rejecting expired leases immediately without waiting for sweep.
pub fn verify_lease_key(record: &LinkRecord, presented_key: &str, now_ms: i64) -> bool {
    let Some(lease) = &record.lease else {
        return false;
    };
    if record.is_lease_expired(now_ms) {
        return false;
    }
    let presented_fp = lease_key_fingerprint(presented_key);
    constant_time_eq(presented_fp.as_bytes(), lease.key_fingerprint.as_bytes())
}

/// Decides whether issuing `(instance_id, generation)` creates, replaces a prior lease, or refuses.
pub fn plan_ephemeral_issue(
    store: &LinkStore,
    instance_id: &str,
    generation: u64,
    now_ms: i64,
) -> EphemeralIssuePlan {
    let prior = store.links.iter().find(|link| {
        link.lease
            .as_ref()
            .is_some_and(|l| l.instance_id == instance_id)
    });

    if let Some(existing) = prior {
        let existing_gen = existing.lease.as_ref().expect("checked").generation;
        if existing_gen == generation {
            return EphemeralIssuePlan::Refuse(EphemeralIssueRefusal::GenerationExists);
        }
        if existing_gen > generation {
            return EphemeralIssuePlan::Refuse(EphemeralIssueRefusal::GenerationStale);
        }
    } else if store
        .links
        .iter()
        .any(|l| l.direction == LinkDirection::ClientInitiated && l.alias == instance_id)
    {
        return EphemeralIssuePlan::Refuse(EphemeralIssueRefusal::LinkExists);
    }

    let prior_live = prior.is_some_and(|p| !p.is_lease_expired(now_ms));
    let other_live = store
        .links
        .iter()
        .filter(|link| {
            link.lease.is_some()
                && prior.is_none_or(|p| p.id != link.id)
                && !link.is_lease_expired(now_ms)
        })
        .count();
    if !prior_live && other_live + 1 > MAX_EPHEMERAL_LEASES {
        return EphemeralIssuePlan::Refuse(EphemeralIssueRefusal::LeaseLimit);
    }
    EphemeralIssuePlan::Allow {
        prior_link_id: prior.map(|p| p.id.clone()),
    }
}

fn retirement_blocks_link(link_dir: Option<&Path>, link_id: &str) -> bool {
    let Some(dir) = link_dir else {
        return false;
    };
    // Fail closed: both an existing receipt and an unreadable receipt block replacement/renewal.
    !matches!(read_link_retirement(dir, link_id), Ok(None))
}

/// Issues an ephemeral device lease atomically in `links.json`. The raw `ocx_data_<40hex>` key
/// is returned ONCE in `IssuedEphemeralLease`; only its SHA-256 fingerprint is stored on disk.
pub fn issue_ephemeral_lease(
    store_handle: &LinkStoreHandle,
    instance_id: &str,
    generation: u64,
    ttl_seconds: u64,
    tunnel_port: u16,
    now_ms: i64,
) -> Result<IssuedEphemeralLease, LeaseError> {
    let link_dir = store_handle.path().parent();
    issue_ephemeral_lease_with_hooks(
        link_dir,
        store_handle,
        instance_id,
        generation,
        ttl_seconds,
        tunnel_port,
        now_ms,
        None,
        |_| {},
    )
}

#[allow(clippy::too_many_arguments)]
pub fn issue_ephemeral_lease_with_hooks<F>(
    link_dir: Option<&Path>,
    store_handle: &LinkStoreHandle,
    instance_id: &str,
    generation: u64,
    ttl_seconds: u64,
    tunnel_port: u16,
    now_ms: i64,
    overrides: Option<LinkOverrides>,
    mut on_replaced: F,
) -> Result<IssuedEphemeralLease, LeaseError>
where
    F: FnMut(&str),
{
    if !is_valid_instance_id(instance_id) {
        return Err(LeaseError::InvalidInstanceId);
    }
    if !(1..=MAX_SAFE_INTEGER).contains(&generation) {
        return Err(LeaseError::InvalidGeneration);
    }
    if !(LEASE_TTL_MIN_SECONDS..=LEASE_TTL_MAX_SECONDS).contains(&ttl_seconds) {
        return Err(LeaseError::InvalidTtlSeconds);
    }
    if !is_valid_link_port(tunnel_port) {
        return Err(LeaseError::InvalidTunnelPort);
    }

    let rev = store_handle.load()?;
    let prior_link_id = match plan_ephemeral_issue(&rev.store, instance_id, generation, now_ms) {
        EphemeralIssuePlan::Allow { prior_link_id } => prior_link_id,
        EphemeralIssuePlan::Refuse(code) => return Err(LeaseError::Refused(code)),
    };
    if let Some(ref prior_id) = prior_link_id
        && retirement_blocks_link(link_dir, prior_id)
    {
        return Err(LeaseError::Refused(
            EphemeralIssueRefusal::RetirementInProgress,
        ));
    }

    let mut link_id = new_link_id()?;
    let mut attempts = 0;
    while rev.store.links.iter().any(|l| l.id == link_id) {
        attempts += 1;
        if attempts > 8 {
            return Err(LeaseError::Refused(EphemeralIssueRefusal::LinkExists));
        }
        link_id = new_link_id()?;
    }

    let key_hex = csprng_hex(20)?;
    let raw_key = format!("ocx_data_{key_hex}");
    let key_fingerprint = lease_key_fingerprint(&raw_key);
    let api_key_id = format!("lease_{}", csprng_hex(12)?);
    let created_at = format_iso8601_utc_ms(now_ms);
    let expires_at = format_iso8601_utc_ms(
        now_ms.saturating_add(
            i64::try_from(ttl_seconds)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000),
        ),
    );

    let lease = LinkLease {
        instance_id: instance_id.to_owned(),
        generation,
        expires_at: expires_at.clone(),
        key_fingerprint,
    };
    let status = LinkLeaseStatus::from(&lease);

    let new_record = LinkRecord {
        id: link_id.clone(),
        alias: instance_id.to_owned(),
        direction: LinkDirection::ClientInitiated,
        host_key_fingerprint: None,
        tunnel_port,
        api_key_id: api_key_id.clone(),
        created_at,
        remote_platform: None,
        child_kind: Some(LinkChildKind::Ephemeral),
        routes: None,
        explicit_route: None,
        exclusive: None,
        lease: Some(lease),
        overrides,
    };

    let mut next_store = rev.store;
    if let Some(ref prior_id) = prior_link_id {
        next_store.links.retain(|l| &l.id != prior_id);
    }
    next_store.links.push(new_record);
    store_handle.compare_and_swap(rev.revision, &next_store)?;
    if let Some(ref prior_id) = prior_link_id {
        on_replaced(prior_id);
    }

    Ok(IssuedEphemeralLease {
        link_id,
        api_key_id,
        key: OneTimeLeaseKey(raw_key),
        lease: status,
        replaced_link_id: prior_link_id,
    })
}

/// Renews an active ephemeral lease's TTL in place when generation matches, refusing expired
/// or retiring leases (fail-closed if retirement receipt is present or unreadable).
pub fn renew_ephemeral_lease(
    link_dir: Option<&Path>,
    store_handle: &LinkStoreHandle,
    link_id: &str,
    generation: u64,
    ttl_seconds: u64,
    now_ms: i64,
) -> Result<RenewedEphemeralLease, LeaseError> {
    if !(1..=MAX_SAFE_INTEGER).contains(&generation) {
        return Err(LeaseError::InvalidGeneration);
    }
    if !(LEASE_TTL_MIN_SECONDS..=LEASE_TTL_MAX_SECONDS).contains(&ttl_seconds) {
        return Err(LeaseError::InvalidTtlSeconds);
    }
    if retirement_blocks_link(link_dir, link_id) {
        return Err(LeaseError::Refused(
            EphemeralIssueRefusal::RetirementInProgress,
        ));
    }

    let rev = store_handle.load()?;
    let mut next_store = rev.store;
    let Some(record) = next_store.links.iter_mut().find(|l| l.id == link_id) else {
        return Err(LeaseError::Refused(EphemeralIssueRefusal::LeaseNotFound));
    };
    if record.is_lease_expired(now_ms) {
        return Err(LeaseError::Refused(EphemeralIssueRefusal::LeaseExpired));
    }
    let Some(lease) = record.lease.as_mut() else {
        return Err(LeaseError::Refused(EphemeralIssueRefusal::LeaseNotFound));
    };
    if lease.generation != generation {
        return Err(LeaseError::Refused(
            EphemeralIssueRefusal::GenerationMismatch,
        ));
    }
    let expires_at = format_iso8601_utc_ms(
        now_ms.saturating_add(
            i64::try_from(ttl_seconds)
                .unwrap_or(i64::MAX)
                .saturating_mul(1_000),
        ),
    );
    lease.expires_at = expires_at;
    let status = LinkLeaseStatus::from(&*lease);
    store_handle.compare_and_swap(rev.revision, &next_store)?;
    Ok(RenewedEphemeralLease {
        link_id: link_id.to_owned(),
        lease: status,
    })
}

/// Removes every expired ephemeral lease not currently owned by an unfinished retirement receipt.
pub fn sweep_expired_ephemeral_links<F>(
    store_handle: &LinkStoreHandle,
    now_ms: i64,
    has_retirement: F,
) -> Result<Vec<String>, LeaseError>
where
    F: Fn(&str) -> bool,
{
    let rev = store_handle.load()?;
    let removed: Vec<String> = rev
        .store
        .links
        .iter()
        .filter(|link| link.is_lease_expired(now_ms) && !has_retirement(&link.id))
        .map(|link| link.id.clone())
        .collect();
    if removed.is_empty() {
        return Ok(removed);
    }
    let mut next = rev.store;
    next.links.retain(|link| !removed.contains(&link.id));
    store_handle.compare_and_swap(rev.revision, &next)?;
    Ok(removed)
}
