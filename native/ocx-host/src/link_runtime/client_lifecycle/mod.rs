pub mod catalog;
pub mod disconnect_receipt;
pub mod hub_state;
pub mod hub_usage;
pub mod native_handoff;
pub mod session;
pub mod teardown;

use std::path::PathBuf;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use super::child_ops::format_iso8601_utc_ms;
use super::clock::LinkClock;
use super::crypto_codec::hex_encode_lower;
use super::fs_io::{PrivateFsError, sha256_bytes};

pub use catalog::{
    AppliedCatalog, CatalogRestoreOutcome, CatalogSnapshot, ClientCatalogSync,
    ClientFileEditWorker, TokenRemoveOutcome, catalog_digest_hex, catalog_fingerprint_base64url,
    standard_base64_decode, standard_base64_encode,
};
pub use hub_state::{
    HUB_STATE_SCHEMA_VERSION, HubStateAuthMode, HubStateDto, HubStateError, HubStateOAuthEntry,
    HubStateOwner, HubStateProvider, HubStateResolution, HubStateSource, MAX_CACHE_BYTES,
    MAX_HUB_STATE_BYTES, MAX_HUB_STATE_OAUTH_PROVIDERS, MAX_HUB_STATE_PROVIDERS,
    MAX_HUB_STATE_STRING_CHARS, MAX_HUB_STATE_SUBAGENT_MODELS, RawHubOAuthInput,
    RawHubProviderInput, hub_state_cache_path, parse_hub_state_body, project_hub_state,
    read_cached_hub_state, remove_hub_state_cache, resolve_hub_state, write_cached_hub_state,
};
pub use hub_usage::{
    HubUsageDayRow, HubUsageFilter, HubUsageModelRow, HubUsageProviderRow, HubUsageRange,
    HubUsageReport, HubUsageSummary, HubUsageSurface, MAX_HUB_USAGE_BYTES, RawUsageInput,
    project_usage_relay,
};
pub use native_handoff::{
    ClientStopOwner, ClientStopOwnerStatus, ClientSyncRuntimeError, EndpointSource, HostPlatform,
    NativeTeardownDecision, NativeTeardownVerifier, PendingTeardownEndpoint,
    PendingTeardownEvidence, PendingTeardownReceipt, RuntimeOwnerScope, RuntimePortRecord,
    StaleRuntimeProbe, StaleStoppingVerdict, assert_route_intent_port, client_sync_runtime_guard,
    inherited_teardown_digest, init_pid_namespace_scope, link_native_teardown_decision,
    same_runtime_pid_space, stale_stopping_runtime_verdict, valid_creation_identity,
};
pub use session::{
    DEFAULT_RENEWAL_INTERVAL_MS, HUB_RELAY_READ_PREFIX, HUB_RELAY_REFRESH_METHOD,
    HUB_RELAY_REFRESH_TARGET, HUB_RELAY_TOKEN_PREFIX, HUB_SESSION_FILE_NAME, HubAdmissionFences,
    HubCredentialOwner, HubCredentialState, HubRelayAdmission, HubRelayCredential,
    HubRelayOperation, HubSessionRenewer, MAX_HUB_SESSION_BYTES, build_hub_relay_admission,
    hub_relay_digest, hub_relay_enrollment_proof, hub_relay_read_allowed,
    hub_relay_revoke_proof_for_token, hub_session_file_path, is_valid_hub_relay_token,
    owner_fingerprint, parse_hub_credential_bytes, read_hub_credential, remove_hub_credential,
    write_hub_credential,
};
pub use teardown::{
    CatalogAfterState, ClientTunnelRegistry, DISCONNECT_RECEIPT_DIR, DISCONNECT_RECEIPT_FILE,
    DesktopRemoteOwner, DesktopStoreInspection, DisconnectError, DisconnectOutcome,
    DisconnectPhase, DisconnectReceipt, InMemoryTunnelRegistry, MAX_RECEIPT_BYTES,
    disconnect_client_resumable, disconnect_receipt_path, read_disconnect_receipt,
    write_disconnect_receipt,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuntimeRole {
    Standalone,
    Hub,
    Client,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClientTransport {
    Hub,
    Link,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientLinkMetadata {
    pub tunnel_port: u16,
    pub link_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClientConnectionOwner {
    pub server_url: String,
    pub management_url: String,
    pub api_key_id: String,
    pub connected_at: String,
    pub token_fingerprint: String,
}

impl ClientConnectionOwner {
    pub fn same_owner(&self, other: &Self) -> bool {
        self.server_url == other.server_url
            && self.api_key_id == other.api_key_id
            && self.connected_at == other.connected_at
    }

    pub fn desktop_remote_owner(&self) -> DesktopRemoteOwner {
        DesktopRemoteOwner {
            server_url: self.server_url.clone(),
            api_key_id: self.api_key_id.clone(),
            connected_at: self.connected_at.clone(),
        }
    }

    pub fn hub_credential_owner(&self) -> HubCredentialOwner {
        HubCredentialOwner {
            management_url: self.management_url.clone(),
            api_key_id: self.api_key_id.clone(),
            connected_at: self.connected_at.clone(),
            token_fingerprint: self.token_fingerprint.clone(),
        }
    }

    pub fn hub_state_owner(&self) -> HubStateOwner {
        HubStateOwner {
            server_url: self.server_url.clone(),
            api_key_id: self.api_key_id.clone(),
            connected_at: self.connected_at.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientConnectionConfig {
    pub owner: ClientConnectionOwner,
    pub transport: ClientTransport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<ClientLinkMetadata>,
    pub selected_clients: Vec<String>,
    /// Unpadded base64url SHA-256 matching TS `client.catalogFingerprint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub catalog_fingerprint: Option<String>,
    /// Standard padded base64 matching TS `client.priorCatalog`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prior_catalog: Option<String>,
    #[serde(default)]
    pub pending_operation: bool,
}

impl ClientConnectionConfig {
    pub fn is_link_connection(&self) -> bool {
        self.transport == ClientTransport::Link || self.link.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientLifecyclePhase {
    Disconnected,
    Connecting,
    Connected,
    Disconnecting,
}

#[derive(Debug)]
pub enum ClientLifecycleError {
    NotClientRole,
    AlreadyConnected,
    NotConnected,
    DisconnectPending,
    SessionUnavailable,
    CatalogError(String),
    Disconnect(DisconnectError),
    Fs(PrivateFsError),
}

impl std::fmt::Display for ClientLifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotClientRole => write!(f, "runtimeRole must be client"),
            Self::AlreadyConnected => write!(f, "client runtime is already connected"),
            Self::NotConnected => write!(f, "client runtime is not connected"),
            Self::DisconnectPending => write!(f, "client disconnect is already pending"),
            Self::SessionUnavailable => write!(f, "hub session credential is unavailable"),
            Self::CatalogError(msg) => write!(f, "client catalog sync failed: {msg}"),
            Self::Disconnect(err) => write!(f, "client disconnect failed: {err}"),
            Self::Fs(err) => write!(f, "client filesystem error: {err}"),
        }
    }
}

impl std::error::Error for ClientLifecycleError {}

impl From<DisconnectError> for ClientLifecycleError {
    fn from(err: DisconnectError) -> Self {
        Self::Disconnect(err)
    }
}

impl From<PrivateFsError> for ClientLifecycleError {
    fn from(err: PrivateFsError) -> Self {
        Self::Fs(err)
    }
}

/// Top-level `runtimeRole: "client"` lifecycle controller coordinating connect/disconnect,
/// Home session keepalive/renewal, hub-state relay caching, catalog sync, and zero-leftover tunnel cleanup.
pub struct ClientRuntimeLifecycle<T: ClientTunnelRegistry> {
    config_dir: PathBuf,
    role: RuntimeRole,
    phase: ClientLifecyclePhase,
    clock: Arc<dyn LinkClock>,
    connection: Option<ClientConnectionConfig>,
    renewer: HubSessionRenewer,
    catalog_sync: ClientCatalogSync,
    tunnels: T,
}

impl<T: ClientTunnelRegistry> ClientRuntimeLifecycle<T> {
    pub fn new(
        config_dir: impl Into<PathBuf>,
        role: RuntimeRole,
        clock: Arc<dyn LinkClock>,
        tunnels: T,
    ) -> Self {
        Self {
            config_dir: config_dir.into(),
            role,
            phase: ClientLifecyclePhase::Disconnected,
            clock: Arc::clone(&clock),
            connection: None,
            renewer: HubSessionRenewer::new(clock),
            catalog_sync: ClientCatalogSync::default(),
            tunnels,
        }
    }

    pub fn role(&self) -> RuntimeRole {
        self.role
    }

    pub fn phase(&self) -> ClientLifecyclePhase {
        self.phase
    }

    pub fn connection(&self) -> Option<&ClientConnectionConfig> {
        self.connection.as_ref()
    }

    pub fn tunnels(&self) -> &T {
        &self.tunnels
    }

    pub fn tunnels_mut(&mut self) -> &mut T {
        &mut self.tunnels
    }

    pub fn renewer(&self) -> &HubSessionRenewer {
        &self.renewer
    }

    pub fn catalog_sync(&self) -> &ClientCatalogSync {
        &self.catalog_sync
    }

    pub fn connect(
        &mut self,
        mut config: ClientConnectionConfig,
        initial_relay_credential: Option<HubRelayCredential>,
        initial_catalog: Option<(&str, &str)>,
        worker: &mut dyn ClientFileEditWorker,
    ) -> Result<(), ClientLifecycleError> {
        if self.role != RuntimeRole::Client {
            return Err(ClientLifecycleError::NotClientRole);
        }
        if self.phase != ClientLifecyclePhase::Disconnected {
            return Err(ClientLifecycleError::AlreadyConnected);
        }
        if read_disconnect_receipt(&self.config_dir)?
            .is_some_and(|r| r.phase != DisconnectPhase::Complete)
        {
            return Err(ClientLifecycleError::DisconnectPending);
        }
        self.phase = ClientLifecyclePhase::Connecting;

        let mut applied_catalog: Option<AppliedCatalog> = None;
        if let Some((catalog_json, etag)) = initial_catalog {
            match self
                .catalog_sync
                .apply_remote_catalog(catalog_json, etag, worker)
            {
                Ok(applied) => {
                    config.catalog_fingerprint = Some(applied.applied_fingerprint.clone());
                    config.prior_catalog = Some(applied.prior_catalog.clone());
                    applied_catalog = Some(applied);
                }
                Err(err) => {
                    self.phase = ClientLifecyclePhase::Disconnected;
                    return Err(ClientLifecycleError::CatalogError(err));
                }
            }
        }

        if let Some(ref cred) = initial_relay_credential
            && let Err(err) =
                write_hub_credential(&self.config_dir, cred, &config.owner.hub_credential_owner())
        {
            if let Some(applied) = &applied_catalog {
                let _ = ClientCatalogSync::restore_prior_catalog(
                    Some(&applied.applied_fingerprint),
                    Some(&applied.prior_catalog),
                    worker,
                );
            }
            self.phase = ClientLifecyclePhase::Disconnected;
            return Err(ClientLifecycleError::Fs(err));
        }
        if initial_relay_credential.is_some() {
            self.renewer
                .record_issued(&config.owner.hub_credential_owner());
        }

        if let Some(link) = &config.link {
            self.tunnels
                .register_tunnel(&link.link_id, link.tunnel_port);
        }

        self.connection = Some(config);
        self.phase = ClientLifecyclePhase::Connected;
        Ok(())
    }

    /// Passive 60s refresh (`HEAD /api/hub-relay/read/api/codex-auth/active`), or explicit re-issue.
    pub fn refresh_home_session<F>(&mut self, refresh_fn: F) -> Result<bool, ClientLifecycleError>
    where
        F: FnOnce(&HubCredentialOwner, &str, &str) -> Result<Option<HubRelayCredential>, String>,
    {
        if self.phase != ClientLifecyclePhase::Connected {
            return Err(ClientLifecycleError::NotConnected);
        }
        let Some(conn) = self.connection.as_ref() else {
            return Err(ClientLifecycleError::NotConnected);
        };
        if conn.pending_operation || conn.is_link_connection() {
            return Ok(false);
        }
        if read_disconnect_receipt(&self.config_dir)?
            .is_some_and(|r| r.phase != DisconnectPhase::Complete)
        {
            return Err(ClientLifecycleError::DisconnectPending);
        }
        let owner = conn.owner.hub_credential_owner();
        if !self.renewer.needs_renewal(&owner) {
            return Ok(false);
        }
        let maybe_new = refresh_fn(&owner, HUB_RELAY_REFRESH_METHOD, HUB_RELAY_REFRESH_TARGET)
            .map_err(|_| ClientLifecycleError::SessionUnavailable)?;
        if let Some(cred) = maybe_new {
            write_hub_credential(&self.config_dir, &cred, &owner)?;
        }
        self.renewer.record_refreshed(&owner);
        Ok(true)
    }

    pub fn sync_catalog(
        &mut self,
        catalog_json: &str,
        etag: &str,
        worker: &mut dyn ClientFileEditWorker,
    ) -> Result<String, ClientLifecycleError> {
        if self.phase != ClientLifecyclePhase::Connected {
            return Err(ClientLifecycleError::NotConnected);
        }
        let Some(conn) = self.connection.as_mut() else {
            return Err(ClientLifecycleError::NotConnected);
        };
        let applied = self
            .catalog_sync
            .apply_remote_catalog(catalog_json, etag, worker)
            .map_err(ClientLifecycleError::CatalogError)?;
        conn.catalog_fingerprint = Some(applied.applied_fingerprint.clone());
        Ok(applied.applied_fingerprint)
    }

    pub fn resolve_hub_state_view<F>(
        &self,
        fetch: F,
    ) -> Result<HubStateResolution, ClientLifecycleError>
    where
        F: FnOnce() -> Result<HubStateDto, HubStateError>,
    {
        if self.phase != ClientLifecyclePhase::Connected {
            return Err(ClientLifecycleError::NotConnected);
        }
        let Some(conn) = self.connection.as_ref() else {
            return Err(ClientLifecycleError::NotConnected);
        };
        let owner = conn.owner.hub_state_owner();
        Ok(resolve_hub_state(
            &self.config_dir,
            &owner,
            self.clock.wall_ms(),
            true,
            true,
            fetch,
        ))
    }

    /// Runs crash-resumable teardown (including resuming an orphaned `ClearingConnection` receipt
    /// when `self.connection` is already `None`), delegates all local file restoration through
    /// `worker`, clears hub session & cache, and stops every tracked tunnel (0 leftover tunnels).
    pub fn disconnect(
        &mut self,
        keep_catalog: bool,
        worker: &mut dyn ClientFileEditWorker,
    ) -> Result<DisconnectOutcome, ClientLifecycleError> {
        let conn = self.connection.clone();
        if conn.is_none() {
            let has_resumable = read_disconnect_receipt(&self.config_dir)?.is_some_and(|r| {
                r.phase >= DisconnectPhase::ClearingConnection
                    && r.phase != DisconnectPhase::Complete
            });
            if !has_resumable {
                return Err(ClientLifecycleError::NotConnected);
            }
        }
        self.phase = ClientLifecyclePhase::Disconnecting;
        let outcome = disconnect_client_resumable(
            &self.config_dir,
            conn.as_ref(),
            keep_catalog,
            worker,
            &mut self.tunnels,
        );
        match outcome {
            Ok(done) => {
                self.connection = None;
                self.renewer.clear();
                self.phase = ClientLifecyclePhase::Disconnected;
                Ok(done)
            }
            Err(err) => {
                if err.was_rolled_back() && self.connection.is_some() {
                    self.phase = ClientLifecyclePhase::Connected;
                } else {
                    self.phase = ClientLifecyclePhase::Disconnecting;
                }
                Err(ClientLifecycleError::Disconnect(err))
            }
        }
    }

    pub fn connected_at_now(&self) -> String {
        format_iso8601_utc_ms(self.clock.wall_ms())
    }
}

pub(crate) fn token_sha256_hex(token: &str) -> String {
    hex_encode_lower(&sha256_bytes(token.as_bytes()))
}
