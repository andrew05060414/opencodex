//! D12 zero-output failover typestate (`UnsealedTurn` -> `SealedTurn`), account-change
//! conversation-state scrubbing, and parked tool / parallel batch coordination primitives.
//!
//! Mirrors `src/lib/turn-replay-gate.ts` and `src/server/responses/account-change-state.ts`.
//! Failover ONLY accepts `UnsealedTurn` by value: after any emitted byte, visible text,
//! reasoning delta, tool call, or replay veto, `UnsealedTurn` transitions into `SealedTurn`
//! and cannot be passed to `failover_to_account` at compile time.

use std::collections::{BTreeMap, BTreeSet};

use ocx_protocol::{
    BudgetDenial, CommitDecision, DispatchIntent, ExecutionBudgetPolicy, OutputCommitGateOptions,
    SealReason, SendClass, TurnCoordinatorState,
};
use serde_json::Value;

pub const ACCOUNT_CHANGE_FILE_SCOPE_MESSAGE: &str = "This conversation is now being served by a different account than the one its uploaded files were sent to, and an uploaded file can only be read by the account that received it. The request was not sent upstream, and no file was removed from it.";

pub const DEFAULT_SAME_ACCOUNT_TRANSIENT_LIMIT: u32 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountChangeScrubError {
    UploadedFileScopeRefusal {
        file_ids: Vec<String>,
        message: &'static str,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AccountChangeScrubReport {
    pub stripped_previous_response_id: bool,
    pub stripped_conversation: bool,
    pub stripped_turn_state_header: bool,
    pub stripped_turn_state_metadata: bool,
    pub stripped_encrypted_content_count: usize,
    pub dropped_foreign_reasoning_ids: usize,
}

fn collect_uploaded_file_ids(body: &Value) -> Vec<String> {
    let mut ids = Vec::new();
    let Some(input) = body.get("input").and_then(Value::as_array) else {
        return ids;
    };
    for item in input {
        let Some(obj) = item.as_object() else {
            continue;
        };
        if let Some(fid) = obj.get("file_id").and_then(Value::as_str)
            && !fid.trim().is_empty()
        {
            ids.push(fid.to_owned());
        }
        if let Some(fids) = obj.get("file_ids").and_then(Value::as_array) {
            for val in fids {
                if let Some(fid) = val.as_str()
                    && !fid.trim().is_empty()
                {
                    ids.push(fid.to_owned());
                }
            }
        }
        for key in ["content", "output"] {
            let Some(parts) = obj.get(key).and_then(Value::as_array) else {
                continue;
            };
            for part in parts {
                if let Some(fid) = part.get("file_id").and_then(Value::as_str)
                    && !fid.trim().is_empty()
                {
                    ids.push(fid.to_owned());
                }
            }
        }
    }
    ids
}

/// Scrub account-bound conversation continuation state before retrying on a different account:
/// - Refuses bodies carrying uploaded `file_id` / `file_ids`.
/// - Strips `previous_response_id`, `conversation`, `x-codex-turn-state` header & metadata.
/// - Strips `encrypted_content` (and foreign reasoning item `id` / `status`) from `input` items
///   and nested `content`/`output` parts while keeping readable user/summary/tool history intact.
pub fn scrub_for_account_change(
    body: &mut Value,
    headers: &mut BTreeMap<String, String>,
) -> Result<AccountChangeScrubReport, AccountChangeScrubError> {
    let file_ids = collect_uploaded_file_ids(body);
    if !file_ids.is_empty() {
        return Err(AccountChangeScrubError::UploadedFileScopeRefusal {
            file_ids,
            message: ACCOUNT_CHANGE_FILE_SCOPE_MESSAGE,
        });
    }

    let mut report = AccountChangeScrubReport::default();
    let header_keys: Vec<String> = headers
        .keys()
        .filter(|k| k.eq_ignore_ascii_case("x-codex-turn-state"))
        .cloned()
        .collect();
    for k in header_keys {
        headers.remove(&k);
        report.stripped_turn_state_header = true;
    }

    let Some(obj) = body.as_object_mut() else {
        return Ok(report);
    };
    if obj
        .get("previous_response_id")
        .is_some_and(Value::is_string)
    {
        obj.remove("previous_response_id");
        report.stripped_previous_response_id = true;
    }
    if obj.get("conversation").is_some_and(|v| !v.is_null()) {
        obj.remove("conversation");
        report.stripped_conversation = true;
    }
    if let Some(cm) = obj
        .get_mut("client_metadata")
        .and_then(Value::as_object_mut)
        && cm.remove("x-codex-turn-state").is_some()
    {
        report.stripped_turn_state_metadata = true;
    }

    if let Some(input) = obj.get_mut("input").and_then(Value::as_array_mut) {
        for item in input.iter_mut() {
            let Some(item_obj) = item.as_object_mut() else {
                continue;
            };
            let is_reasoning = item_obj.get("type").and_then(Value::as_str) == Some("reasoning");
            if item_obj.remove("encrypted_content").is_some() {
                report.stripped_encrypted_content_count += 1;
            }
            if is_reasoning {
                if item_obj.remove("id").is_some() {
                    report.dropped_foreign_reasoning_ids += 1;
                }
                item_obj.remove("status");
            }
            for key in ["content", "output"] {
                let Some(parts) = item_obj.get_mut(key).and_then(Value::as_array_mut) else {
                    continue;
                };
                for part in parts.iter_mut() {
                    if let Some(part_obj) = part.as_object_mut()
                        && part_obj.remove("encrypted_content").is_some()
                    {
                        report.stripped_encrypted_content_count += 1;
                    }
                }
            }
        }
    }
    Ok(report)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum D12FailoverError {
    SiwcRotationBlocked,
    SameAccountTarget,
    BudgetDenied(BudgetDenial),
    SameAccountRetryLimitExceeded,
    AccountChangeScrub(AccountChangeScrubError),
    TurnAlreadySealed(SealReason),
}

/// Irreversibly sealed turn. Deliberately has NO failover method and NO conversion
/// back to [`UnsealedTurn`], making post-output failover impossible to compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedTurn {
    reason: SealReason,
    final_account_id: String,
    dispatched_accounts: Vec<String>,
    attempt_epoch: u64,
}

impl SealedTurn {
    pub fn seal_reason(&self) -> SealReason {
        self.reason
    }

    pub fn final_account_id(&self) -> &str {
        &self.final_account_id
    }

    pub fn dispatched_accounts(&self) -> &[String] {
        &self.dispatched_accounts
    }

    pub fn attempt_epoch(&self) -> u64 {
        self.attempt_epoch
    }
}

/// Result of observing upstream headers, SSE events, or raw emitted bytes on an [`UnsealedTurn`].
#[derive(Debug)]
pub enum TurnTransition {
    StillUnsealed(UnsealedTurn),
    Sealed(SealedTurn),
}

/// Typestate representing a turn that has emitted ZERO bytes/text/reasoning/tool calls
/// and has NOT been vetoed or sealed. Deliberately neither `Clone` nor `Copy`.
///
/// ```compile_fail
/// use std::collections::BTreeMap;
/// use ocx_host::account_pool::d12_attempt::{TurnTransition, UnsealedTurn};
/// let turn = UnsealedTurn::begin("acct-a").unwrap();
/// let sealed = match turn.observe_emitted_bytes(b"hello") {
///     TurnTransition::Sealed(s) => s,
///     TurnTransition::StillUnsealed(_) => unreachable!(),
/// };
/// let mut body = serde_json::json!({});
/// let mut headers = BTreeMap::new();
/// // Compile error: `SealedTurn` has no `failover_to_account` method!
/// let _ = sealed.failover_to_account("acct-b", &mut body, &mut headers);
/// ```
#[derive(Debug)]
pub struct UnsealedTurn {
    coordinator: Box<TurnCoordinatorState>,
    active_account_id: String,
    dispatched_accounts: Vec<String>,
    attempt_epoch: u64,
    same_account_sends: u32,
    same_account_limit: u32,
    siwc_locked: bool,
}

impl UnsealedTurn {
    pub fn begin(initial_account_id: impl Into<String>) -> Result<Self, D12FailoverError> {
        Self::begin_with_policy(
            initial_account_id,
            ExecutionBudgetPolicy::codex_text_guarded(),
            DEFAULT_SAME_ACCOUNT_TRANSIENT_LIMIT,
            false,
        )
    }

    /// Begin an unsealed turn with the multi-account pool failover budget (1 initial + 3 failovers = 4 physical sends).
    pub fn begin_pool_failover(
        initial_account_id: impl Into<String>,
    ) -> Result<Self, D12FailoverError> {
        let mut policy = ExecutionBudgetPolicy::codex_text_guarded();
        policy.max_alternate_target_sends = 3;
        policy.max_target_transitions = 3;
        Self::begin_with_policy(
            initial_account_id,
            policy,
            DEFAULT_SAME_ACCOUNT_TRANSIENT_LIMIT,
            false,
        )
    }

    pub fn begin_with_policy(
        initial_account_id: impl Into<String>,
        policy: ExecutionBudgetPolicy,
        same_account_limit: u32,
        siwc_locked: bool,
    ) -> Result<Self, D12FailoverError> {
        let initial_account_id = initial_account_id.into();
        let mut coordinator =
            TurnCoordinatorState::with_config(policy, OutputCommitGateOptions::default());
        let permit = coordinator
            .reserve_dispatch(&DispatchIntent::new(
                SendClass::Initial,
                initial_account_id.as_str(),
            ))
            .map_err(D12FailoverError::BudgetDenied)?;
        if !coordinator.confirm_dispatch(&permit) {
            return Err(D12FailoverError::TurnAlreadySealed(
                coordinator
                    .seal()
                    .refusal()
                    .unwrap_or(SealReason::NonReplayable),
            ));
        }
        Ok(Self {
            coordinator: Box::new(coordinator),
            dispatched_accounts: vec![initial_account_id.clone()],
            active_account_id: initial_account_id,
            attempt_epoch: 1,
            same_account_sends: 1,
            same_account_limit: same_account_limit.max(1),
            siwc_locked,
        })
    }

    pub fn active_account_id(&self) -> &str {
        &self.active_account_id
    }

    pub fn attempt_epoch(&self) -> u64 {
        self.attempt_epoch
    }

    pub fn dispatched_accounts(&self) -> &[String] {
        &self.dispatched_accounts
    }

    /// True if an incoming frame belongs to the currently active attempt epoch (D12-5).
    pub fn accepts_frame_epoch(&self, frame_epoch: u64) -> bool {
        frame_epoch == self.attempt_epoch
    }

    pub fn into_sealed(mut self, reason: SealReason) -> SealedTurn {
        let effective = match reason {
            SealReason::NonReplayable => self.coordinator.seal_non_replayable(),
            _ => self.coordinator.seal().refusal().unwrap_or(reason),
        };
        SealedTurn {
            reason: effective,
            final_account_id: self.active_account_id,
            dispatched_accounts: self.dispatched_accounts,
            attempt_epoch: self.attempt_epoch,
        }
    }

    /// Observe any emitted downstream bytes: a single non-empty byte irreversibly seals the turn.
    pub fn observe_emitted_bytes(self, bytes: &[u8]) -> TurnTransition {
        if bytes.is_empty() {
            return TurnTransition::StillUnsealed(self);
        }
        TurnTransition::Sealed(self.into_sealed(SealReason::CommittedOutput))
    }

    /// Observe `x-should-retry` response header (`"false"` irreversibly seals `HeaderVeto`).
    pub fn observe_response_headers(mut self, should_retry_header: Option<&str>) -> TurnTransition {
        if let Some(reason) = self
            .coordinator
            .observe_response_headers(should_retry_header)
        {
            return TurnTransition::Sealed(self.into_sealed(reason));
        }
        TurnTransition::StillUnsealed(self)
    }

    /// Observe one decoded SSE event from the active attempt epoch.
    /// Frames from an older epoch are discarded without sealing or emitting (D12-5).
    pub fn observe_sse_event(
        mut self,
        frame_epoch: u64,
        event_name: Option<&str>,
        data: &str,
        raw_bytes: usize,
    ) -> (Option<CommitDecision>, TurnTransition) {
        if frame_epoch != self.attempt_epoch {
            return (None, TurnTransition::StillUnsealed(self));
        }
        let decision = self
            .coordinator
            .observe_sse_event(event_name, data, raw_bytes);
        if let Some(reason) = self.coordinator.seal().refusal() {
            return (
                Some(decision),
                TurnTransition::Sealed(self.into_sealed(reason)),
            );
        }
        (Some(decision), TurnTransition::StillUnsealed(self))
    }

    /// Fail over to a different account. ONLY callable on `UnsealedTurn` (compile-time enforced).
    /// Validates target, SIWC guard, uploaded-file scope, and budget admission BEFORE mutating
    /// `body`/`headers`, so a denied failover leaves the caller's request untouched.
    pub fn failover_to_account(
        mut self,
        next_account_id: impl Into<String>,
        body: &mut Value,
        headers: &mut BTreeMap<String, String>,
    ) -> Result<(Self, AccountChangeScrubReport), (SealedTurn, D12FailoverError)> {
        let next_account_id = next_account_id.into();
        if next_account_id == self.active_account_id {
            return Err((
                self.into_sealed(SealReason::NonReplayable),
                D12FailoverError::SameAccountTarget,
            ));
        }
        if self.siwc_locked {
            return Err((
                self.into_sealed(SealReason::NonReplayable),
                D12FailoverError::SiwcRotationBlocked,
            ));
        }
        let file_ids = collect_uploaded_file_ids(body);
        if !file_ids.is_empty() {
            return Err((
                self.into_sealed(SealReason::NonReplayable),
                D12FailoverError::AccountChangeScrub(
                    AccountChangeScrubError::UploadedFileScopeRefusal {
                        file_ids,
                        message: ACCOUNT_CHANGE_FILE_SCOPE_MESSAGE,
                    },
                ),
            ));
        }

        let intent = DispatchIntent::new(SendClass::AccountFailover, next_account_id.as_str());
        let permit = match self.coordinator.reserve_dispatch(&intent) {
            Ok(p) => p,
            Err(denial) => {
                return Err((
                    self.into_sealed(SealReason::NonReplayable),
                    D12FailoverError::BudgetDenied(denial),
                ));
            }
        };
        if !self.coordinator.confirm_dispatch(&permit) {
            let reason = self
                .coordinator
                .seal()
                .refusal()
                .unwrap_or(SealReason::NonReplayable);
            return Err((
                self.into_sealed(reason),
                D12FailoverError::TurnAlreadySealed(reason),
            ));
        }

        let scrub_report = match scrub_for_account_change(body, headers) {
            Ok(report) => report,
            Err(err) => {
                return Err((
                    self.into_sealed(SealReason::NonReplayable),
                    D12FailoverError::AccountChangeScrub(err),
                ));
            }
        };
        self.active_account_id = next_account_id.clone();
        self.dispatched_accounts.push(next_account_id);
        self.attempt_epoch = self.attempt_epoch.saturating_add(1);
        self.same_account_sends = 1;
        Ok((self, scrub_report))
    }

    /// Retry on the same login for a transient failure, bounded by `same_account_limit` (D12-9).
    pub fn retry_same_account(mut self) -> Result<Self, (SealedTurn, D12FailoverError)> {
        if self.same_account_sends >= self.same_account_limit {
            return Err((
                self.into_sealed(SealReason::NonReplayable),
                D12FailoverError::SameAccountRetryLimitExceeded,
            ));
        }
        let intent = DispatchIntent::new(SendClass::Transient, self.active_account_id.as_str());
        let permit = match self.coordinator.reserve_dispatch(&intent) {
            Ok(p) => p,
            Err(denial) => {
                return Err((
                    self.into_sealed(SealReason::NonReplayable),
                    D12FailoverError::BudgetDenied(denial),
                ));
            }
        };
        if !self.coordinator.confirm_dispatch(&permit) {
            let reason = self
                .coordinator
                .seal()
                .refusal()
                .unwrap_or(SealReason::NonReplayable);
            return Err((
                self.into_sealed(reason),
                D12FailoverError::TurnAlreadySealed(reason),
            ));
        }
        self.same_account_sends += 1;
        self.attempt_epoch = self.attempt_epoch.saturating_add(1);
        self.dispatched_accounts
            .push(self.active_account_id.clone());
        Ok(self)
    }
}

/// Parallel tool batch collector for D12-6: waits for every expected `call_id` before
/// releasing the batch and deduplicates repeated tool outputs by `call_id`.
#[derive(Debug, Clone)]
pub struct ParallelToolBatch {
    expected_call_ids: Vec<String>,
    results: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParallelBatchError {
    IncompleteBatch { missing: Vec<String> },
    UnexpectedCallId(String),
}

impl ParallelToolBatch {
    pub fn new(expected_call_ids: Vec<String>) -> Self {
        Self {
            expected_call_ids,
            results: BTreeMap::new(),
        }
    }

    pub fn submit_outputs(
        &mut self,
        outputs: &[(String, String)],
    ) -> Result<Vec<(String, String)>, ParallelBatchError> {
        let expected_set: BTreeSet<&str> =
            self.expected_call_ids.iter().map(String::as_str).collect();
        for (call_id, output) in outputs {
            if !expected_set.contains(call_id.as_str()) {
                return Err(ParallelBatchError::UnexpectedCallId(call_id.clone()));
            }
            // Deduplicate: keep first recorded effect for each `call_id`.
            self.results
                .entry(call_id.clone())
                .or_insert_with(|| output.clone());
        }
        let missing: Vec<String> = self
            .expected_call_ids
            .iter()
            .filter(|id| !self.results.contains_key(*id))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(ParallelBatchError::IncompleteBatch { missing });
        }
        Ok(self
            .expected_call_ids
            .iter()
            .map(|id| (id.clone(), self.results[id].clone()))
            .collect())
    }
}
