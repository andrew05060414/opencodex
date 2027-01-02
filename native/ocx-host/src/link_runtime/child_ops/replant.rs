use serde_json::Value;

use super::super::crypto_codec::hex_encode_lower;
use super::super::fs_io::sha256_bytes;
use super::super::store::{LinkRecord, RemotePlatform};
use super::super::validation::{
    StrictSemver, is_valid_link_id, is_valid_sha256_hex, is_valid_ssh_alias,
};
use super::plan_parse::{SshOutput, SshTransportError};
pub use super::replant_contract::{
    DOWNGRADE_CHECK_MAX_AGE_MS, DowngradeChild, HomeDowngradeGuard, ReplantSwapResult,
    execute_replant_contract, guard_home_downgrade,
};
use super::{ChildItemState, ChildReason, ChildTrigger, ItemOutcome, LinkWireState};

pub const REPLANT_SCHEMA: &str = "ocx-child-replant/1";
pub const REPLANT_TIMEOUT_MS: u64 = 180_000;
pub const MAX_REPLANT_ARTIFACT_BYTES: usize = 32 * 1024 * 1024;
pub const FORGET_BUILD_MAX_ATTEMPTS: usize = 3;

pub const REPLANT_EXIT_OK: i32 = 0;
pub const REPLANT_EXIT_FAILED: i32 = 1;
pub const REPLANT_EXIT_USAGE: i32 = 2;
pub const REPLANT_EXIT_UNSAFE: i32 = 3;
pub const REPLANT_EXIT_DIGEST: i32 = 4;
pub const REPLANT_EXIT_LINK: i32 = 5;
pub const REPLANT_EXIT_BUSY: i32 = 6;
pub const REPLANT_EXIT_ROLLED_BACK: i32 = 7;
pub const REPLANT_EXIT_RECORDS: i32 = 8;

const NO_IDLE_RECHECK_MARKER: &str = "ocx-replant-error:no_idle_recheck";
const PLANT_HASH_TOOL_UNAVAILABLE_MARKER: &str = "ocx-plant-error:hash_tool_unavailable";

pub const REPLANT_NO_IDLE_RECHECK_HINT: &str = "Neither the build sent nor the one on the Child checks for a running turn at the swap; nothing was changed.";
pub const REPLANT_RELAY_DOWN_HINT: &str = "This Child has no running relay. Run ocx link update for it again, or run ocx-child restart on the Child.";
pub const REPLANT_RECORDS_HINT: &str =
    "The build this Home sent cannot read the Child's saved link state. The Child was not changed.";
pub const REPLANT_SWAP_RECORD_HINT: &str =
    "The record of an interrupted update on the Child cannot be used; nothing was changed.";
pub const REPLANT_BUILD_HINT: &str =
    "No verified ocx-child build for this Child's platform is on this Home.";
pub const REPLANT_WINDOWS_HINT: &str =
    "A Windows ocx-child is updated manually by revoking with --purge and re-planting.";
pub const REPLANT_RECORD_HINT: &str =
    "This Home could not clear its recorded Child version, so nothing was sent.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplantOutcome {
    Replanted,
    Restarted,
    UpToDate,
    Refused,
    RolledBack,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplantReport {
    pub outcome: ReplantOutcome,
    pub reason: Option<String>,
    pub build_version: Option<String>,
    pub to_sha256: Option<String>,
}

/// Parses the unique `ocx-child-replant/1` JSON line from stdout, validating all untrusted fields.
pub fn parse_replant_report(stdout: &str) -> Option<ReplantReport> {
    let mut found: Option<ReplantReport> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') || trimmed.len() > 4096 {
            continue;
        }
        let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if map.get("schema").and_then(Value::as_str) != Some(REPLANT_SCHEMA) {
            continue;
        }
        let Some(raw_outcome) = map.get("outcome").and_then(Value::as_str) else {
            continue;
        };
        let outcome = match raw_outcome {
            "replanted" => ReplantOutcome::Replanted,
            "restarted" => ReplantOutcome::Restarted,
            "up-to-date" => ReplantOutcome::UpToDate,
            "refused" => ReplantOutcome::Refused,
            "rolled-back" => ReplantOutcome::RolledBack,
            "failed" => ReplantOutcome::Failed,
            _ => continue,
        };
        if found.is_some() {
            return None;
        }
        let reason = map
            .get("reason")
            .and_then(Value::as_str)
            .and_then(extract_reason_prefix);
        let build_version = map
            .get("buildVersion")
            .and_then(Value::as_str)
            .filter(|v| !v.ends_with("+source") && StrictSemver::parse(v).is_some())
            .map(ToOwned::to_owned);
        let to_sha256 = map
            .get("toSha256")
            .and_then(Value::as_str)
            .filter(|s| is_valid_sha256_hex(s))
            .map(ToOwned::to_owned);
        found = Some(ReplantReport {
            outcome,
            reason,
            build_version,
            to_sha256,
        });
    }
    found
}

fn extract_reason_prefix(raw: &str) -> Option<String> {
    let prefix: String = raw
        .chars()
        .take(48)
        .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .collect();
    (!prefix.is_empty()).then_some(prefix)
}

/// Classifies `ocx-child replant` exit codes `0..=8` and SSH mid-flight disconnect (`255`) into
/// closed tokens. Mid-flight SSH disconnect always yields `Uncertain` (never blind retry).
pub fn classify_replant(output: &SshOutput, expected_sha256: &str) -> ItemOutcome {
    if output.stderr.contains(NO_IDLE_RECHECK_MARKER) {
        let mut out = ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::ReplantNoIdleRecheck),
        );
        out.hint = Some(REPLANT_NO_IDLE_RECHECK_HINT.to_owned());
        return out;
    }
    if output.stderr.contains(PLANT_HASH_TOOL_UNAVAILABLE_MARKER) {
        return ItemOutcome::simple(
            ChildItemState::OwnerAction,
            Some(ChildReason::ReplantHashToolUnavailable),
        );
    }

    let Some(report) = parse_replant_report(&output.stdout) else {
        if output.code == 255 {
            return ItemOutcome::simple(ChildItemState::Uncertain, Some(ChildReason::SshFailed));
        }
        let (state, reason) = match output.code {
            REPLANT_EXIT_USAGE => (ChildItemState::Failed, ChildReason::ReplantUnsupportedBuild),
            REPLANT_EXIT_UNSAFE => (ChildItemState::Refused, ChildReason::ReplantRefused),
            REPLANT_EXIT_DIGEST => (
                ChildItemState::Refused,
                ChildReason::ReplantStagedDigestMismatch,
            ),
            REPLANT_EXIT_LINK => (ChildItemState::Refused, ChildReason::ChildLinkMismatch),
            REPLANT_EXIT_BUSY => (ChildItemState::Busy, ChildReason::ReplantRelayBusy),
            REPLANT_EXIT_ROLLED_BACK => (ChildItemState::Failed, ChildReason::ReplantRolledBack),
            REPLANT_EXIT_RECORDS => (
                ChildItemState::Refused,
                ChildReason::ReplantRecordUnreadable,
            ),
            _ => (ChildItemState::Failed, ChildReason::ReplantStagingFailed),
        };
        return ItemOutcome::simple(state, Some(reason));
    };

    let mut out = match report.outcome {
        ReplantOutcome::Replanted | ReplantOutcome::Restarted => {
            if output.code == REPLANT_EXIT_OK
                && report.to_sha256.as_deref() == Some(expected_sha256)
            {
                ItemOutcome::simple(ChildItemState::Succeeded, None)
            } else if output.code == 255 {
                ItemOutcome::simple(ChildItemState::Uncertain, Some(ChildReason::SshFailed))
            } else {
                ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::ReplantUnverified))
            }
        }
        ReplantOutcome::UpToDate => {
            if output.code == REPLANT_EXIT_OK {
                ItemOutcome::simple(ChildItemState::UpToDate, None)
            } else if output.code == 255 {
                ItemOutcome::simple(ChildItemState::Uncertain, Some(ChildReason::SshFailed))
            } else {
                ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::ReplantUnverified))
            }
        }
        ReplantOutcome::Refused => classify_replant_refusal(output.code, report.reason.as_deref()),
        ReplantOutcome::RolledBack => {
            ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::ReplantRolledBack))
        }
        ReplantOutcome::Failed => {
            let relay_down = matches!(
                report.reason.as_deref(),
                Some("relay-restart-failed" | "rollback-restart-failed" | "rollback-relay-down")
            );
            let mut o = ItemOutcome::simple(
                ChildItemState::Failed,
                Some(if relay_down {
                    ChildReason::ReplantRelayDown
                } else {
                    ChildReason::ReplantFailed
                }),
            );
            if relay_down {
                o.hint = Some(REPLANT_RELAY_DOWN_HINT.to_owned());
            }
            o
        }
    };
    if matches!(
        out.state,
        ChildItemState::Succeeded | ChildItemState::UpToDate
    ) {
        out.to_version = report.build_version;
    }
    out
}

fn classify_replant_refusal(exit_code: i32, reason: Option<&str>) -> ItemOutcome {
    match reason {
        Some("child-link-mismatch") => ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::ChildLinkMismatch),
        ),
        Some("relay-busy") => {
            ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::ReplantRelayBusy))
        }
        Some("activity-unknown") => ItemOutcome::simple(
            ChildItemState::Busy,
            Some(ChildReason::ReplantActivityUnknown),
        ),
        Some("plant-in-use") => {
            ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::ReplantPlantInUse))
        }
        Some("child-state-unreadable") => {
            let mut o = ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::ReplantChildStateUnreadable),
            );
            o.hint = Some(REPLANT_RECORDS_HINT.to_owned());
            o
        }
        Some("child-journal-unreadable") => {
            let mut o = ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::ReplantChildJournalUnreadable),
            );
            o.hint = Some(REPLANT_RECORDS_HINT.to_owned());
            o
        }
        Some("replant-record-unreadable") => {
            let mut o = ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::ReplantRecordUnreadable),
            );
            o.hint = Some(REPLANT_SWAP_RECORD_HINT.to_owned());
            o
        }
        Some("staged-digest-mismatch") => ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::ReplantStagedDigestMismatch),
        ),
        _ => match (exit_code, reason) {
            (REPLANT_EXIT_DIGEST, _) => ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::ReplantStagedDigestMismatch),
            ),
            (REPLANT_EXIT_LINK, _) => ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::ChildLinkMismatch),
            ),
            (REPLANT_EXIT_BUSY, None) => {
                ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::ReplantRelayBusy))
            }
            (REPLANT_EXIT_RECORDS, _) => ItemOutcome::simple(
                ChildItemState::Refused,
                Some(ChildReason::ReplantRecordUnreadable),
            ),
            _ => ItemOutcome::simple(ChildItemState::Refused, Some(ChildReason::ReplantRefused)),
        },
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplantArtifact {
    pub sha256: String,
    pub bytes: Vec<u8>,
}

/// Host-side port for orchestrating an `ocx-child` binary replant.
pub trait ReplantContractPort {
    fn wire_state(&self, link_id: &str) -> Option<LinkWireState>;
    fn activity_in_flight(&self, link_id: &str) -> Option<usize>;
    fn detect_platform(&mut self, record: &LinkRecord)
    -> Result<RemotePlatform, SshTransportError>;
    fn inspect_remote_runtime(
        &mut self,
        record: &LinkRecord,
    ) -> Result<Option<(bool, Option<String>)>, SshTransportError>;
    fn resolve_build(&mut self, target_triple: &str) -> Option<ReplantArtifact>;
    fn forget_build(&mut self, link_id: &str) -> bool;
    fn run_replant_ssh(
        &mut self,
        record: &LinkRecord,
        artifact: &ReplantArtifact,
        ignore_activity: bool,
    ) -> Result<SshOutput, SshTransportError>;
    fn record_installed_version(&mut self, link_id: &str, version: &str);
}

pub fn forget_recorded_build<F>(mut clear_once: F) -> bool
where
    F: FnMut() -> bool,
{
    for _ in 0..FORGET_BUILD_MAX_ATTEMPTS {
        if clear_once() {
            return true;
        }
    }
    false
}

/// Runs a manual `ocx-child` binary replant enforcing Windows manual-only, double idle-check,
/// pre-send `forget_build`, and `Uncertain` classification on mid-flight SSH disconnect.
pub fn run_replant_item<P: ReplantContractPort>(
    record: &LinkRecord,
    trigger: ChildTrigger,
    ignore_activity: bool,
    port: &mut P,
) -> ItemOutcome {
    if trigger != ChildTrigger::Manual {
        return ItemOutcome::simple(ChildItemState::Unsupported, Some(ChildReason::Ephemeral));
    }
    if let Some(offline) = check_replant_wire(port.wire_state(&record.id)) {
        return offline;
    }

    let platform = match record.remote_platform {
        Some(p) => p,
        None => match port.detect_platform(record) {
            Ok(p) => p,
            Err(SshTransportError::Timeout) => {
                return ItemOutcome::simple(ChildItemState::Offline, Some(ChildReason::SshTimeout));
            }
            Err(_) => {
                return ItemOutcome::simple(
                    ChildItemState::Failed,
                    Some(ChildReason::PlatformProbeFailed),
                );
            }
        },
    };
    if platform == RemotePlatform::Windows {
        let mut out = ItemOutcome::simple(ChildItemState::OwnerAction, Some(ChildReason::OcxChild));
        out.hint = Some(REPLANT_WINDOWS_HINT.to_owned());
        return out;
    }

    if !ignore_activity && port.activity_in_flight(&record.id).unwrap_or(1) > 0 {
        return ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::LinkActive));
    }

    let inspected = match port.inspect_remote_runtime(record) {
        Ok(Some(info)) => info,
        Ok(None) => {
            return ItemOutcome::simple(
                ChildItemState::Failed,
                Some(ChildReason::ReplantInspectFailed),
            );
        }
        Err(SshTransportError::Timeout) => {
            return ItemOutcome::simple(ChildItemState::Offline, Some(ChildReason::SshTimeout));
        }
        Err(_) => {
            return ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::SshRunnerFailed));
        }
    };
    if !inspected.0 {
        return ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::ReplantNotOcxChild),
        );
    }
    let Some(triple) = inspected.1.as_deref() else {
        return ItemOutcome::simple(
            ChildItemState::Unsupported,
            Some(ChildReason::ReplantUnsupportedTarget),
        );
    };
    let Some(artifact) = port.resolve_build(triple) else {
        let mut out = ItemOutcome::simple(
            ChildItemState::OwnerAction,
            Some(ChildReason::ReplantBuildUnavailable),
        );
        out.hint = Some(REPLANT_BUILD_HINT.to_owned());
        return out;
    };

    if !is_valid_link_id(&record.id) || !is_valid_ssh_alias(&record.alias) {
        return ItemOutcome::simple(
            ChildItemState::Failed,
            Some(ChildReason::SshArgumentInvalid),
        );
    }
    if !(1..=MAX_REPLANT_ARTIFACT_BYTES).contains(&artifact.bytes.len())
        || !is_valid_sha256_hex(&artifact.sha256)
        || hex_encode_lower(&sha256_bytes(&artifact.bytes)) != artifact.sha256
    {
        return ItemOutcome::simple(
            ChildItemState::Refused,
            Some(ChildReason::ReplantStagedDigestMismatch),
        );
    }

    if !forget_recorded_build(|| port.forget_build(&record.id)) {
        let mut out = ItemOutcome::simple(
            ChildItemState::Busy,
            Some(ChildReason::ReplantRecordNotCleared),
        );
        out.hint = Some(REPLANT_RECORD_HINT.to_owned());
        return out;
    }

    if let Some(offline) = check_replant_wire(port.wire_state(&record.id)) {
        return offline;
    }
    if !ignore_activity && port.activity_in_flight(&record.id).unwrap_or(1) > 0 {
        return ItemOutcome::simple(ChildItemState::Busy, Some(ChildReason::LinkActive));
    }

    let output = match port.run_replant_ssh(record, &artifact, ignore_activity) {
        Ok(out) => out,
        Err(SshTransportError::Spawn) => {
            return ItemOutcome::simple(ChildItemState::Failed, Some(ChildReason::SshSpawnFailed));
        }
        Err(SshTransportError::Timeout) => {
            return ItemOutcome::simple(
                ChildItemState::Uncertain,
                Some(ChildReason::DeadlineExceeded),
            );
        }
        Err(_) => {
            return ItemOutcome::simple(
                ChildItemState::Uncertain,
                Some(ChildReason::SshRunnerFailed),
            );
        }
    };

    let outcome = classify_replant(&output, &artifact.sha256);
    if matches!(
        outcome.state,
        ChildItemState::Succeeded | ChildItemState::UpToDate
    ) && let Some(ver) = outcome.to_version.as_deref()
        && !ver.ends_with("+source")
        && StrictSemver::parse(ver).is_some()
    {
        port.record_installed_version(&record.id, ver);
    }
    outcome
}

fn check_replant_wire(state: Option<LinkWireState>) -> Option<ItemOutcome> {
    let reason = match state {
        None => ChildReason::LinkNotInRuntime,
        Some(LinkWireState::Connected) => return None,
        Some(LinkWireState::Disconnected) => ChildReason::TunnelDisconnected,
        Some(LinkWireState::Connecting) => ChildReason::TunnelConnecting,
        Some(LinkWireState::Reconnecting) => ChildReason::TunnelReconnecting,
        Some(LinkWireState::Failed) => ChildReason::TunnelFailed,
    };
    Some(ItemOutcome::simple(ChildItemState::Offline, Some(reason)))
}
