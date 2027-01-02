use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use super::super::crypto_codec::hex_encode_lower;
use super::super::fs_io::{PrivateFsError, sha256_bytes};
use super::ClientConnectionConfig;
use super::catalog::{
    CatalogRestoreOutcome, CatalogSnapshot, ClientCatalogSync, ClientFileEditWorker,
    TokenRemoveOutcome, catalog_fingerprint_base64url, standard_base64_decode,
};
pub use super::disconnect_receipt::{
    CatalogAfterState, DISCONNECT_RECEIPT_DIR, DISCONNECT_RECEIPT_FILE, DesktopRemoteOwner,
    DisconnectPhase, DisconnectReceipt, MAX_RECEIPT_BYTES, disconnect_receipt_path,
    read_disconnect_receipt, remove_disconnect_receipt, validate_disconnect_receipt,
    write_disconnect_receipt,
};
use super::hub_state::remove_hub_state_cache;
use super::session::remove_hub_credential;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopStoreInspection {
    Absent,
    Active,
    Restored,
    Conflict,
    Unsafe,
}

/// Tracks active client tunnels so disconnect guarantees 0 leftover tunnels.
pub trait ClientTunnelRegistry {
    fn register_tunnel(&mut self, link_id: &str, tunnel_port: u16);
    fn stop_all_tunnels(&mut self) -> Result<usize, String>;
    fn active_tunnel_count(&self) -> usize;
}

#[derive(Debug, Default)]
pub struct InMemoryTunnelRegistry {
    active: BTreeMap<String, u16>,
    stopped_total: usize,
}

impl InMemoryTunnelRegistry {
    pub fn stopped_total(&self) -> usize {
        self.stopped_total
    }
}

impl ClientTunnelRegistry for InMemoryTunnelRegistry {
    fn register_tunnel(&mut self, link_id: &str, tunnel_port: u16) {
        self.active.insert(link_id.to_owned(), tunnel_port);
    }

    fn stop_all_tunnels(&mut self) -> Result<usize, String> {
        let count = self.active.len();
        self.active.clear();
        self.stopped_total = self.stopped_total.saturating_add(count);
        Ok(count)
    }

    fn active_tunnel_count(&self) -> usize {
        self.active.len()
    }
}

#[derive(Debug)]
pub enum DisconnectError {
    NoRecoverableState,
    RotationRecoveryRequired,
    OwnerChanged,
    OptionsChanged,
    CatalogOwnershipChanged,
    CatalogChangedDuringDisconnect,
    TokenOwnershipChanged,
    DesktopUnsafeOrConflict,
    ReceiptConflict,
    WorkerFailed {
        step: &'static str,
        detail: String,
        rolled_back: bool,
    },
    TunnelStopFailed(String),
    Fs(PrivateFsError),
}

impl DisconnectError {
    pub fn was_rolled_back(&self) -> bool {
        matches!(
            self,
            Self::WorkerFailed {
                rolled_back: true,
                ..
            }
        )
    }
}

impl fmt::Display for DisconnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoRecoverableState => write!(f, "no recoverable connected state"),
            Self::RotationRecoveryRequired => write!(f, "client rotation recovery required"),
            Self::OwnerChanged => write!(f, "client disconnect owner changed"),
            Self::OptionsChanged => write!(f, "client disconnect options changed"),
            Self::CatalogOwnershipChanged => write!(f, "client catalog ownership changed"),
            Self::CatalogChangedDuringDisconnect => write!(f, "catalog changed during disconnect"),
            Self::TokenOwnershipChanged => write!(f, "client service token ownership changed"),
            Self::DesktopUnsafeOrConflict => write!(f, "desktop remote store unsafe or conflicted"),
            Self::ReceiptConflict => write!(f, "disconnect receipt changed concurrently"),
            Self::WorkerFailed { step, detail, .. } => write!(f, "{step} failed: {detail}"),
            Self::TunnelStopFailed(msg) => write!(f, "failed to stop client tunnels: {msg}"),
            Self::Fs(err) => write!(f, "disconnect receipt I/O error: {err}"),
        }
    }
}

impl std::error::Error for DisconnectError {}

impl From<PrivateFsError> for DisconnectError {
    fn from(err: PrivateFsError) -> Self {
        Self::Fs(err)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisconnectOutcome {
    pub restored: bool,
    pub token_removed: bool,
    pub catalog_removed: bool,
    pub catalog_restored: bool,
    pub tunnels_stopped: usize,
    pub api_key_id: String,
    pub final_phase: DisconnectPhase,
}

/// Monotonic single-step CAS update for `desktop-remote/disconnect.json`.
fn advance_disconnect_receipt(
    config_dir: &Path,
    expected_previous: &DisconnectReceipt,
    next: &DisconnectReceipt,
) -> Result<(), DisconnectError> {
    if !next.phase.is_valid_step_from(expected_previous.phase)
        || !next.owner.same_owner(&expected_previous.owner)
    {
        return Err(DisconnectError::ReceiptConflict);
    }
    let on_disk = read_disconnect_receipt(config_dir)?;
    if on_disk.as_ref() != Some(expected_previous) {
        return Err(DisconnectError::ReceiptConflict);
    }
    write_disconnect_receipt(config_dir, next)?;
    Ok(())
}

/// Crash-resumable client disconnect advancing monotonically through every durable phase:
/// `Prepared -> DesktopRestored -> CatalogSettled -> RemovingToken -> TokenRemoved
/// -> ClearingConnection -> ConnectionCleared -> Complete`, delegating all file edits through
/// `ClientFileEditWorker` and stopping all tracked tunnels (0 leftover tunnels).
pub fn disconnect_client_resumable<T: ClientTunnelRegistry>(
    config_dir: &Path,
    connection: Option<&ClientConnectionConfig>,
    keep_catalog: bool,
    worker: &mut dyn ClientFileEditWorker,
    tunnels: &mut T,
) -> Result<DisconnectOutcome, DisconnectError> {
    let previous = read_disconnect_receipt(config_dir)?;
    let (mut receipt, created) =
        prepare_receipt(config_dir, connection, previous, keep_catalog, worker)?;

    if receipt.phase < DisconnectPhase::DesktopRestored {
        if let Some(conn) = connection
            && let Some(link) = &conn.link
        {
            worker
                .cleanup_route_intent(&link.link_id)
                .map_err(|detail| DisconnectError::WorkerFailed {
                    step: "route_intent_cleanup",
                    detail,
                    rolled_back: false,
                })?;
        }
        if let Some(conn) = connection
            && let Err(detail) = worker.restore_codex_config(&conn.owner.api_key_id)
        {
            let rolled_back = abort_prepared_receipt(config_dir, created, worker)?;
            return Err(DisconnectError::WorkerFailed {
                step: "codex_restore",
                detail,
                rolled_back,
            });
        }
    }

    if receipt.phase < DisconnectPhase::DesktopRestored {
        let after_fp =
            worker
                .restore_desktop_store()
                .map_err(|detail| DisconnectError::WorkerFailed {
                    step: "desktop_restore",
                    detail,
                    rolled_back: false,
                })?;
        let mut next = receipt.clone();
        next.desktop_after_fingerprint = after_fp;
        next.phase = DisconnectPhase::DesktopRestored;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
    } else {
        let inspected = worker.inspect_desktop_store();
        let ok = if receipt.desktop_after_fingerprint.is_some()
            && receipt.phase != DisconnectPhase::Complete
        {
            inspected == DesktopStoreInspection::Restored
        } else {
            matches!(
                inspected,
                DesktopStoreInspection::Restored | DesktopStoreInspection::Absent
            )
        };
        if !ok {
            return Err(DisconnectError::DesktopUnsafeOrConflict);
        }
    }

    if receipt.phase < DisconnectPhase::CatalogSettled {
        if !keep_catalog {
            let Some(conn) = connection else {
                return Err(DisconnectError::NoRecoverableState);
            };
            let outcome = ClientCatalogSync::restore_prior_catalog(
                conn.catalog_fingerprint.as_deref(),
                conn.prior_catalog.as_deref(),
                worker,
            )
            .map_err(|detail| DisconnectError::WorkerFailed {
                step: "catalog_restore",
                detail,
                rolled_back: false,
            })?;
            if outcome == CatalogRestoreOutcome::Changed {
                return Err(DisconnectError::CatalogOwnershipChanged);
            }
        }
        let mut next = receipt.clone();
        next.catalog_after = Some(current_catalog_after(worker)?);
        next.phase = DisconnectPhase::CatalogSettled;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
    } else if receipt.catalog_after != Some(current_catalog_after(worker)?) {
        return Err(DisconnectError::CatalogChangedDuringDisconnect);
    }

    if receipt.phase < DisconnectPhase::RemovingToken {
        if let Some(current_fp) = worker.read_service_token_fingerprint().map_err(|detail| {
            DisconnectError::WorkerFailed {
                step: "token_preflight",
                detail,
                rolled_back: false,
            }
        })? && current_fp != receipt.token_fingerprint
        {
            return Err(DisconnectError::TokenOwnershipChanged);
        }
        let mut next = receipt.clone();
        next.phase = DisconnectPhase::RemovingToken;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
    }

    let token_removed = if receipt.phase < DisconnectPhase::TokenRemoved {
        let outcome = worker
            .remove_service_token_if_owned(&receipt.token_fingerprint)
            .map_err(|detail| DisconnectError::WorkerFailed {
                step: "token_remove",
                detail,
                rolled_back: false,
            })?;
        if outcome == TokenRemoveOutcome::Changed {
            return Err(DisconnectError::TokenOwnershipChanged);
        }
        let mut next = receipt.clone();
        next.phase = DisconnectPhase::TokenRemoved;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
        outcome == TokenRemoveOutcome::Removed
    } else {
        false
    };

    if receipt.phase < DisconnectPhase::ClearingConnection {
        let mut next = receipt.clone();
        next.phase = DisconnectPhase::ClearingConnection;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
    }

    if receipt.phase < DisconnectPhase::ConnectionCleared {
        worker
            .clear_client_connection_state()
            .map_err(|detail| DisconnectError::WorkerFailed {
                step: "connection_clear",
                detail,
                rolled_back: false,
            })?;
        let mut next = receipt.clone();
        next.phase = DisconnectPhase::ConnectionCleared;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
    }

    let tunnels_stopped = tunnels
        .stop_all_tunnels()
        .map_err(DisconnectError::TunnelStopFailed)?;
    let _ = worker.revoke_hub_relay_lease();
    remove_hub_credential(config_dir)?;
    remove_hub_state_cache(config_dir);
    worker
        .finish_desktop_cleanup()
        .map_err(|detail| DisconnectError::WorkerFailed {
            step: "desktop_finish",
            detail,
            rolled_back: false,
        })?;

    if receipt.phase != DisconnectPhase::Complete {
        let mut next = receipt.clone();
        next.phase = DisconnectPhase::Complete;
        advance_disconnect_receipt(config_dir, &receipt, &next)?;
        receipt = next;
    }

    let catalog_restored =
        !keep_catalog && matches!(receipt.catalog_after, Some(CatalogAfterState::File { .. }));
    Ok(DisconnectOutcome {
        restored: true,
        token_removed,
        catalog_removed: !keep_catalog,
        catalog_restored,
        tunnels_stopped,
        api_key_id: receipt.owner.api_key_id,
        final_phase: DisconnectPhase::Complete,
    })
}

fn prepare_receipt(
    config_dir: &Path,
    connection: Option<&ClientConnectionConfig>,
    previous: Option<DisconnectReceipt>,
    keep_catalog: bool,
    worker: &dyn ClientFileEditWorker,
) -> Result<(DisconnectReceipt, bool), DisconnectError> {
    let mut receipt = previous;
    let mut created = false;

    if let Some(conn) = connection {
        if conn.pending_operation {
            return Err(DisconnectError::RotationRecoveryRequired);
        }
        let desktop_owner = conn.owner.desktop_remote_owner();
        if receipt.as_ref().is_some_and(|r| {
            r.phase == DisconnectPhase::Complete && !r.owner.same_owner(&desktop_owner)
        }) {
            receipt = None;
        }
        if let Some(r) = &receipt {
            if !r.owner.same_owner(&desktop_owner) || r.phase == DisconnectPhase::Complete {
                return Err(DisconnectError::OwnerChanged);
            }
        } else {
            let desktop = worker.inspect_desktop_store();
            if matches!(
                desktop,
                DesktopStoreInspection::Unsafe | DesktopStoreInspection::Conflict
            ) {
                return Err(DisconnectError::DesktopUnsafeOrConflict);
            }
            if !keep_catalog {
                preflight_catalog(conn, worker)?;
            }
            let fresh = DisconnectReceipt {
                version: 1,
                owner: desktop_owner,
                token_fingerprint: conn.owner.token_fingerprint.clone(),
                keep_catalog,
                phase: DisconnectPhase::Prepared,
                desktop_after_fingerprint: None,
                catalog_after: None,
            };
            write_disconnect_receipt(config_dir, &fresh)?;
            receipt = Some(fresh);
            created = true;
        }
    } else if receipt
        .as_ref()
        .is_none_or(|r| r.phase < DisconnectPhase::ClearingConnection)
    {
        return Err(DisconnectError::NoRecoverableState);
    }

    let receipt = receipt.ok_or(DisconnectError::NoRecoverableState)?;
    if receipt.keep_catalog != keep_catalog {
        return Err(DisconnectError::OptionsChanged);
    }
    Ok((receipt, created))
}

fn preflight_catalog(
    conn: &ClientConnectionConfig,
    worker: &dyn ClientFileEditWorker,
) -> Result<(), DisconnectError> {
    let snap =
        ClientCatalogSync::snapshot(worker).map_err(|detail| DisconnectError::WorkerFailed {
            step: "catalog_preflight",
            detail,
            rolled_back: false,
        })?;
    let CatalogSnapshot::File {
        body, fingerprint, ..
    } = snap
    else {
        return Ok(());
    };
    let current_b64url = catalog_fingerprint_base64url(body.as_bytes());
    if conn.catalog_fingerprint.as_deref() == Some(current_b64url.as_str()) {
        return Ok(());
    }
    if let Some(prior_b64) = conn.prior_catalog.as_deref()
        && !prior_b64.is_empty()
        && let Some(bytes) = standard_base64_decode(prior_b64)
        && hex_encode_lower(&sha256_bytes(&bytes)) == fingerprint
    {
        return Ok(());
    }
    Err(DisconnectError::CatalogOwnershipChanged)
}

fn abort_prepared_receipt(
    config_dir: &Path,
    created: bool,
    worker: &dyn ClientFileEditWorker,
) -> Result<bool, DisconnectError> {
    if !created
        && !matches!(
            worker.inspect_desktop_store(),
            DesktopStoreInspection::Absent | DesktopStoreInspection::Active
        )
    {
        return Ok(false);
    }
    remove_disconnect_receipt(config_dir)?;
    Ok(true)
}

fn current_catalog_after(
    worker: &dyn ClientFileEditWorker,
) -> Result<CatalogAfterState, DisconnectError> {
    match ClientCatalogSync::snapshot(worker).map_err(|detail| DisconnectError::WorkerFailed {
        step: "catalog_verify",
        detail,
        rolled_back: false,
    })? {
        CatalogSnapshot::Absent => Ok(CatalogAfterState::Absent),
        CatalogSnapshot::File { fingerprint, .. } => Ok(CatalogAfterState::File { fingerprint }),
    }
}
