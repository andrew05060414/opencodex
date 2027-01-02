//! OCP1 OAuth token refresh coordinator: single-flight coalescing, WAL zero-retransmit
//! state machine, rotated-token settlement, and generation-fenced relogin preservation.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::sync::watch;

use crate::security::generate_uuid_v4;

use super::store::same_login_generation;
pub use super::store::{AccountPoolStore, AccountRecord, AccountSlotKey, CasCommitOutcome};
use super::transport::{BoxFuture, OAuthHttpTransport};
pub use super::wal::{GrantWalRecord, GrantWalStore, is_valid_grant_hash};
use super::{
    CredentialPolicyClass, ExchangeFailureKind, OAuthCredentials, OAuthProviderId,
    OmittedRefreshPolicy, ProviderRefreshPolicy, RefreshError, RotatedCallback, RotatedTokenNotice,
    credential_grant_hash,
};

pub const MAX_IN_FLIGHT_REFRESHES: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefreshOutcome {
    Refreshed(AccountRecord),
    Coalesced(AccountRecord),
    SupersededByRelogin(AccountRecord),
}

struct InFlightEntry {
    tx: watch::Sender<Option<Result<RefreshOutcome, RefreshError>>>,
}

impl InFlightEntry {
    fn new() -> Self {
        let (tx, _rx) = watch::channel(None);
        Self { tx }
    }

    /// Always stores the outcome even if no follower has subscribed yet (`send_replace`).
    fn finish(&self, outcome: Result<RefreshOutcome, RefreshError>) {
        let _ = self.tx.send_replace(Some(outcome));
    }

    /// Immune to lost wakeups: `watch::Receiver::wait_for` atomically observes the
    /// latest state before suspending.
    async fn wait(&self, provider: OAuthProviderId) -> Result<RefreshOutcome, RefreshError> {
        let mut rx = self.tx.subscribe();
        match rx.wait_for(|slot| slot.is_some()).await {
            Ok(guard) => guard
                .clone()
                .unwrap_or(Err(RefreshError::Cancelled { provider })),
            Err(_) => Err(RefreshError::Cancelled { provider }),
        }
    }
}

struct CancelRotationContext {
    store: Arc<AccountPoolStore>,
    wal: Arc<GrantWalStore>,
    key: AccountSlotKey,
    snapshot: AccountRecord,
    policy: ProviderRefreshPolicy,
    grant: String,
    rotated_notice: Arc<Mutex<Option<RotatedTokenNotice>>>,
}

struct FlightGuard<'a> {
    flights: &'a Mutex<HashMap<AccountSlotKey, Arc<InFlightEntry>>>,
    key: AccountSlotKey,
    flight: Arc<InFlightEntry>,
    provider: OAuthProviderId,
    cancel_ctx: Arc<Mutex<Option<CancelRotationContext>>>,
    settled: bool,
}

impl Drop for FlightGuard<'_> {
    fn drop(&mut self) {
        if !self.settled {
            if let Some(ctx) = self
                .cancel_ctx
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                && let Some(notice) = ctx
                    .rotated_notice
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
            {
                let next_grant = credential_grant_hash(ctx.policy.issuer, &notice.refresh_token);
                if next_grant != ctx.grant {
                    let outcome = ctx.store.commit_rotated_refresh_cas(
                        &ctx.key,
                        &ctx.snapshot,
                        notice.refresh_token,
                        notice.needs_login,
                    );
                    if !matches!(outcome, CasCommitOutcome::Paused)
                        && ctx.wal.retire_grant(&ctx.grant, Some(next_grant)).is_ok()
                    {
                        let _ = ctx.wal.delete_record(&ctx.grant);
                    }
                }
            }
            let mut map = self.flights.lock().unwrap_or_else(|e| e.into_inner());
            map.remove(&self.key);
            drop(map);
            self.flight.finish(Err(RefreshError::Cancelled {
                provider: self.provider,
            }));
        }
    }
}

/// Coordinates single-flight, WAL-protected, generation-fenced OAuth refreshes
/// across all accounts without acquiring unrelated config locks.
pub struct RefreshCoordinator {
    store: Arc<AccountPoolStore>,
    wal: Arc<GrantWalStore>,
    transport: Arc<dyn OAuthHttpTransport>,
    flights: Mutex<HashMap<AccountSlotKey, Arc<InFlightEntry>>>,
}

impl RefreshCoordinator {
    pub fn new(
        store: Arc<AccountPoolStore>,
        wal: Arc<GrantWalStore>,
        transport: Arc<dyn OAuthHttpTransport>,
    ) -> Self {
        Self {
            store,
            wal,
            transport,
            flights: Mutex::new(HashMap::new()),
        }
    }

    pub fn store(&self) -> &Arc<AccountPoolStore> {
        &self.store
    }

    pub fn wal(&self) -> &Arc<GrantWalStore> {
        &self.wal
    }

    pub fn transport(&self) -> &Arc<dyn OAuthHttpTransport> {
        &self.transport
    }

    /// Execute a single-flight, WAL-protected, generation-fenced refresh for `(provider, account_id)`.
    pub async fn refresh_account<F>(
        &self,
        provider: OAuthProviderId,
        account_id: &str,
        now_ms: u64,
        execute: F,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        F: for<'a> FnOnce(
            &'a AccountRecord,
            &'a dyn OAuthHttpTransport,
            RotatedCallback<'a>,
        ) -> BoxFuture<'a, Result<OAuthCredentials, RefreshError>>,
    {
        let key = AccountSlotKey::new(provider, account_id.to_owned());

        let (flight, is_leader) = {
            let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = flights.get(&key) {
                (Arc::clone(existing), false)
            } else if flights.len() >= MAX_IN_FLIGHT_REFRESHES {
                return Err(RefreshError::FlightBusy { provider });
            } else {
                let created = Arc::new(InFlightEntry::new());
                flights.insert(key.clone(), Arc::clone(&created));
                (created, true)
            }
        };

        if !is_leader {
            return match flight.wait(provider).await {
                Ok(RefreshOutcome::Refreshed(rec)) => Ok(RefreshOutcome::Coalesced(rec)),
                other => other,
            };
        }

        let cancel_ctx = Arc::new(Mutex::new(None));
        let mut guard = FlightGuard {
            flights: &self.flights,
            key: key.clone(),
            flight: Arc::clone(&flight),
            provider,
            cancel_ctx: Arc::clone(&cancel_ctx),
            settled: false,
        };

        let outcome = self
            .run_leader_refresh(&key, provider, now_ms, &cancel_ctx, execute)
            .await;

        {
            let mut flights = self.flights.lock().unwrap_or_else(|e| e.into_inner());
            flights.remove(&key);
        }
        guard.settled = true;
        flight.finish(outcome.clone());
        outcome
    }

    async fn run_leader_refresh<F>(
        &self,
        key: &AccountSlotKey,
        provider: OAuthProviderId,
        now_ms: u64,
        cancel_ctx: &Arc<Mutex<Option<CancelRotationContext>>>,
        execute: F,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        F: for<'a> FnOnce(
            &'a AccountRecord,
            &'a dyn OAuthHttpTransport,
            RotatedCallback<'a>,
        ) -> BoxFuture<'a, Result<OAuthCredentials, RefreshError>>,
    {
        let mut snapshot = self
            .store
            .get(key)
            .ok_or(RefreshError::AccountUnavailable {
                provider,
                reason: "account not found",
            })?;
        if snapshot.paused {
            return Err(RefreshError::AccountUnavailable {
                provider,
                reason: "account paused",
            });
        }
        if snapshot.credential.refresh.is_empty() {
            return Err(RefreshError::AccountUnavailable {
                provider,
                reason: "missing refresh token",
            });
        }

        let policy = provider.effective_policy(&snapshot.credential.refresh);
        if policy.class == CredentialPolicyClass::Durable {
            return self
                .run_durable_refresh(key, provider, snapshot, policy, now_ms, execute)
                .await;
        }

        let mut grant = credential_grant_hash(policy.issuer, &snapshot.credential.refresh);
        if let Some(recovered) = self.recover_pending_rotated(key, &snapshot, policy, &grant)? {
            match recovered {
                PendingRecovery::Advanced(updated) => {
                    snapshot = updated;
                    grant = credential_grant_hash(policy.issuer, &snapshot.credential.refresh);
                }
                PendingRecovery::Superseded(current) => {
                    return Ok(RefreshOutcome::SupersededByRelogin(current));
                }
            }
        }

        let attempt_id = generate_uuid_v4().map_err(|_| RefreshError::NotSent {
            provider,
            reason: "CSPRNG failure generating attempt id",
        })?;

        if let Err(reason) =
            self.wal
                .begin_dispatch(policy.issuer, &grant, attempt_id.clone(), now_ms)
        {
            return Err(RefreshError::GrantHeld { provider, reason });
        }

        if let Some(latest) = self.store.get(key) {
            if !same_login_generation(&latest, &snapshot) {
                let _ = self.wal.delete_unsent_record(&grant);
                return Ok(RefreshOutcome::SupersededByRelogin(latest));
            }
        } else {
            let _ = self.wal.delete_unsent_record(&grant);
            return Err(RefreshError::AccountUnavailable {
                provider,
                reason: "account removed before dispatch",
            });
        }

        let rotated_notice: Arc<Mutex<Option<RotatedTokenNotice>>> = Arc::new(Mutex::new(None));
        *cancel_ctx.lock().unwrap_or_else(|e| e.into_inner()) = Some(CancelRotationContext {
            store: Arc::clone(&self.store),
            wal: Arc::clone(&self.wal),
            key: key.clone(),
            snapshot: snapshot.clone(),
            policy,
            grant: grant.clone(),
            rotated_notice: Arc::clone(&rotated_notice),
        });

        let rotated_slot = Arc::clone(&rotated_notice);
        let wal_for_cb = Arc::clone(&self.wal);
        let grant_for_cb = grant.clone();
        let attempt_for_cb = attempt_id.clone();

        let on_rotated: RotatedCallback<'_> = Box::new(move |notice: RotatedTokenNotice| {
            // Retain notice BEFORE fallible WAL persistence so settlement never loses a known
            // successor or overwrites a rotated WAL record with `Unknown`.
            *rotated_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(notice.clone());
            wal_for_cb
                .record_rotated(policy.issuer, &grant_for_cb, &attempt_for_cb, notice)
                .map_err(|reason| RefreshError::Ambiguous {
                    provider,
                    status: None,
                    reason,
                })?;
            Ok(())
        });

        let result = execute(&snapshot, self.transport.as_ref(), on_rotated).await;
        let _ = cancel_ctx.lock().unwrap_or_else(|e| e.into_inner()).take();
        let saw_rotation = rotated_notice
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        match result {
            Ok(fresh) => {
                if policy.omitted_refresh == OmittedRefreshPolicy::Rejected
                    && (fresh.refresh.is_empty() || fresh.refresh == snapshot.credential.refresh)
                {
                    self.wal
                        .mark_unknown_and_retire(policy.issuer, &grant, &attempt_id);
                    self.store.mark_needs_reauth_cas(key, &snapshot);
                    return Err(RefreshError::EndpointRejected {
                        provider,
                        status: None,
                        oauth_error: Some("refresh_token_reused".to_owned()),
                        terminal: true,
                        refresh_attention: false,
                    });
                }

                let next_grant = credential_grant_hash(policy.issuer, &fresh.refresh);
                let rotated_differs = next_grant != grant;
                if saw_rotation.is_none() {
                    let _ = self.wal.record_rotated(
                        policy.issuer,
                        &grant,
                        &attempt_id,
                        RotatedTokenNotice {
                            refresh_token: fresh.refresh.clone(),
                            needs_login: false,
                            unverified: false,
                        },
                    );
                }

                match self.store.commit_refresh_cas(key, &snapshot, fresh, now_ms) {
                    CasCommitOutcome::Committed(updated) => {
                        if !rotated_differs
                            || self.wal.retire_grant(&grant, Some(next_grant)).is_ok()
                        {
                            let _ = self.wal.delete_record(&grant);
                        }
                        Ok(RefreshOutcome::Refreshed(updated))
                    }
                    CasCommitOutcome::Superseded(current) => {
                        if !rotated_differs
                            || self.wal.retire_grant(&grant, Some(next_grant)).is_ok()
                        {
                            let _ = self.wal.delete_record(&grant);
                        }
                        Ok(RefreshOutcome::SupersededByRelogin(current))
                    }
                    CasCommitOutcome::Paused => {
                        // Preserve rotated successor in WAL so it recovers once unpaused.
                        if !rotated_differs {
                            let _ = self.wal.delete_record(&grant);
                        }
                        Err(RefreshError::AccountUnavailable {
                            provider,
                            reason: "account paused during refresh",
                        })
                    }
                    CasCommitOutcome::Removed => {
                        if !rotated_differs
                            || self.wal.retire_grant(&grant, Some(next_grant)).is_ok()
                        {
                            let _ = self.wal.delete_record(&grant);
                        }
                        Err(RefreshError::AccountUnavailable {
                            provider,
                            reason: "account removed during refresh",
                        })
                    }
                }
            }
            Err(err) => {
                self.settle_failed_exchange(
                    key,
                    &snapshot,
                    policy,
                    &grant,
                    &attempt_id,
                    saw_rotation,
                    &err,
                );
                Err(err)
            }
        }
    }

    async fn run_durable_refresh<F>(
        &self,
        key: &AccountSlotKey,
        provider: OAuthProviderId,
        snapshot: AccountRecord,
        policy: ProviderRefreshPolicy,
        now_ms: u64,
        execute: F,
    ) -> Result<RefreshOutcome, RefreshError>
    where
        F: for<'a> FnOnce(
            &'a AccountRecord,
            &'a dyn OAuthHttpTransport,
            RotatedCallback<'a>,
        ) -> BoxFuture<'a, Result<OAuthCredentials, RefreshError>>,
    {
        let on_rotated: RotatedCallback<'_> = Box::new(|_| Ok(()));
        match execute(&snapshot, self.transport.as_ref(), on_rotated).await {
            Ok(fresh) => match self.store.commit_refresh_cas(key, &snapshot, fresh, now_ms) {
                CasCommitOutcome::Committed(updated) => Ok(RefreshOutcome::Refreshed(updated)),
                CasCommitOutcome::Superseded(current) => {
                    Ok(RefreshOutcome::SupersededByRelogin(current))
                }
                CasCommitOutcome::Paused => Err(RefreshError::AccountUnavailable {
                    provider,
                    reason: "account paused during refresh",
                }),
                CasCommitOutcome::Removed => Err(RefreshError::AccountUnavailable {
                    provider,
                    reason: "account removed during refresh",
                }),
            },
            Err(err) => {
                if err.is_terminal(policy) {
                    self.store.mark_needs_reauth_cas(key, &snapshot);
                }
                Err(err)
            }
        }
    }

    fn recover_pending_rotated(
        &self,
        key: &AccountSlotKey,
        snapshot: &AccountRecord,
        policy: ProviderRefreshPolicy,
        grant: &str,
    ) -> Result<Option<PendingRecovery>, RefreshError> {
        let Some(pending) = self.wal.pending_rotated(grant) else {
            return Ok(None);
        };
        let next_grant = credential_grant_hash(policy.issuer, &pending.refresh_token);
        if next_grant == grant {
            return Ok(None);
        }
        match self.store.commit_rotated_refresh_cas(
            key,
            snapshot,
            pending.refresh_token,
            pending.needs_login,
        ) {
            CasCommitOutcome::Committed(updated) => {
                if self.wal.retire_grant(grant, Some(next_grant)).is_ok() {
                    let _ = self.wal.delete_record(grant);
                }
                if updated.needs_reauth {
                    return Err(RefreshError::EndpointRejected {
                        provider: key.provider,
                        status: None,
                        oauth_error: Some("invalid_grant".to_owned()),
                        terminal: true,
                        refresh_attention: false,
                    });
                }
                Ok(Some(PendingRecovery::Advanced(updated)))
            }
            CasCommitOutcome::Superseded(current) => {
                if self.wal.retire_grant(grant, Some(next_grant)).is_ok() {
                    let _ = self.wal.delete_record(grant);
                }
                Ok(Some(PendingRecovery::Superseded(current)))
            }
            CasCommitOutcome::Paused => Err(RefreshError::AccountUnavailable {
                provider: key.provider,
                reason: "account paused",
            }),
            CasCommitOutcome::Removed => {
                if self.wal.retire_grant(grant, Some(next_grant)).is_ok() {
                    let _ = self.wal.delete_record(grant);
                }
                Err(RefreshError::AccountUnavailable {
                    provider: key.provider,
                    reason: "account removed",
                })
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn settle_failed_exchange(
        &self,
        key: &AccountSlotKey,
        snapshot: &AccountRecord,
        policy: ProviderRefreshPolicy,
        grant: &str,
        attempt_id: &str,
        saw_rotation: Option<RotatedTokenNotice>,
        err: &RefreshError,
    ) {
        if let Some(notice) = saw_rotation {
            // Foreign account tokens MUST NEVER be written to the target account slot.
            if matches!(err, RefreshError::ForeignAccount { .. }) {
                self.wal
                    .mark_unknown_and_retire(policy.issuer, grant, attempt_id);
                self.store.mark_needs_reauth_cas(key, snapshot);
                return;
            }
            let next_grant = credential_grant_hash(policy.issuer, &notice.refresh_token);
            let mark_reauth = notice.needs_login || err.is_terminal(policy);
            if next_grant != grant {
                // Ensure the WAL retains the rotated notice if the initial write failed,
                // then promote via generation-fenced CAS.
                if self.wal.pending_rotated(grant).is_none() {
                    let _ =
                        self.wal
                            .record_rotated(policy.issuer, grant, attempt_id, notice.clone());
                }
                let outcome = self.store.commit_rotated_refresh_cas(
                    key,
                    snapshot,
                    notice.refresh_token,
                    mark_reauth,
                );
                if !matches!(outcome, CasCommitOutcome::Paused)
                    && self.wal.retire_grant(grant, Some(next_grant)).is_ok()
                {
                    let _ = self.wal.delete_record(grant);
                }
            } else {
                if mark_reauth {
                    self.store.mark_needs_reauth_cas(key, snapshot);
                }
                if !err.is_terminal(policy) {
                    self.wal
                        .mark_unknown_and_retire(policy.issuer, grant, attempt_id);
                } else if self.wal.retire_grant(grant, None).is_ok() {
                    let _ = self.wal.delete_record(grant);
                }
            }
            return;
        }

        match err.classify(policy) {
            ExchangeFailureKind::NotSent => {
                let _ = self.wal.delete_unsent_record(grant);
            }
            ExchangeFailureKind::Uncertain => {
                self.wal
                    .mark_unknown_and_retire(policy.issuer, grant, attempt_id);
            }
            ExchangeFailureKind::Refused { terminal: true } => {
                self.store.mark_needs_reauth_cas(key, snapshot);
                if self.wal.retire_grant(grant, None).is_ok() {
                    let _ = self.wal.delete_record(grant);
                }
            }
            ExchangeFailureKind::Refused { terminal: false } => {
                if matches!(
                    err,
                    RefreshError::EndpointRejected {
                        refresh_attention: true,
                        ..
                    }
                ) {
                    self.store.mark_refresh_attention_cas(key, snapshot);
                }
                let _ = self.wal.delete_unsent_record(grant);
            }
        }
    }
}

enum PendingRecovery {
    Advanced(AccountRecord),
    Superseded(AccountRecord),
}
