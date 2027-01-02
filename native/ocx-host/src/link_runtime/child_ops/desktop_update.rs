use serde_json::Value;

use super::super::validation::{StrictSemver, is_valid_sha256_hex};
use super::plan_parse::{GatedFraming, GatedRefusal, SshOutput, read_gated_framing};
use super::update_apply::UpdateApplyVerdict;
use super::{ChildItemState, ChildReason, DesktopEvidence, DesktopOutcome, UpdateRoute};

pub const DESKTOP_RESULT_SCHEMA: &str = "ocx.desktop.headless-update/1";
pub const DESKTOP_OUTPUT_MAX_BYTES: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApplyVerdict {
    pub base: UpdateApplyVerdict,
    pub desktop: Option<DesktopEvidence>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopRoute {
    pub update_route: UpdateRoute,
    pub update_reason: ChildReason,
}

pub const DESKTOP_UNCHANGED: DesktopRoute = DesktopRoute {
    update_route: UpdateRoute::OwnerAction,
    update_reason: ChildReason::DesktopAppOwned,
};

pub const DEB_UNCHANGED: DesktopRoute = DesktopRoute {
    update_route: UpdateRoute::OwnerAction,
    update_reason: ChildReason::DebManaged,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopPlatform {
    Windows,
    Macos,
    Linux,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopCapability {
    pub supported: bool,
    pub elevation: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopDocument {
    pub outcome: DesktopOutcome,
    pub exit_code: i32,
    pub platform: Option<DesktopPlatform>,
    pub install_kind: Option<String>,
    pub installed_version: Option<String>,
    pub target_version: Option<String>,
    pub artifact_sha256: Option<String>,
    pub capability: Option<DesktopCapability>,
    pub runtime_version: Option<String>,
    pub reason: Option<String>,
}

pub fn parse_desktop_document(payload: &str) -> Option<DesktopDocument> {
    const KEYS: &[&str] = &[
        "schema",
        "outcome",
        "exitCode",
        "platform",
        "installKind",
        "installedVersion",
        "targetVersion",
        "artifact",
        "capability",
        "pendingRecovery",
        "runtime",
        "installer",
        "backup",
        "reason",
        "message",
    ];
    if payload.len() > DESKTOP_OUTPUT_MAX_BYTES {
        return None;
    }
    let text = payload.trim();
    if text.is_empty() || text.contains('\n') || text.contains('\r') {
        return None;
    }
    let Value::Object(raw) = serde_json::from_str::<Value>(text).ok()? else {
        return None;
    };
    if raw.get("schema")?.as_str()? != DESKTOP_RESULT_SCHEMA
        || !KEYS.iter().all(|k| raw.contains_key(*k))
    {
        return None;
    }
    let outcome = parse_desktop_outcome(raw.get("outcome")?.as_str()?)?;
    let exit_code = i32::try_from(raw.get("exitCode")?.as_i64()?).ok()?;
    if !matches!(exit_code, 0 | 1 | 2 | 3 | 64 | 77) {
        return None;
    }
    let platform = match raw.get("platform")? {
        Value::Null => None,
        Value::String(s) => Some(match s.as_str() {
            "windows" => DesktopPlatform::Windows,
            "macos" => DesktopPlatform::Macos,
            "linux" => DesktopPlatform::Linux,
            _ => return None,
        }),
        _ => return None,
    };
    let install_kind = match raw.get("installKind")? {
        Value::Null => None,
        Value::String(s) if s.len() <= 32 => Some(s.clone()),
        _ => return None,
    };
    let installed_raw = raw.get("installedVersion")?.as_str()?;
    if installed_raw.len() > 128 {
        return None;
    }
    let installed_version = StrictSemver::parse(installed_raw).map(|_| installed_raw.to_owned());
    let target_version = match raw.get("targetVersion")? {
        Value::Null => None,
        Value::String(s) if StrictSemver::parse(s).is_some() => Some(s.clone()),
        _ => return None,
    };
    let artifact_sha256 = parse_artifact_sha256(raw.get("artifact")?)?;
    let capability = parse_capability(raw.get("capability")?)?;
    if !matches!(raw.get("pendingRecovery")?, Value::Null | Value::Array(_)) {
        return None;
    }
    let runtime_version = parse_runtime_version(raw.get("runtime")?)?;
    if !matches!(raw.get("installer")?, Value::Null | Value::Object(_))
        || !is_nullable_bounded(raw.get("backup")?, 4096)
        || !is_nullable_bounded(raw.get("reason")?, 1024)
        || !raw.get("message")?.is_string()
    {
        return None;
    }
    let reason = raw
        .get("reason")
        .and_then(Value::as_str)
        .filter(|s| is_desktop_reason_token(s))
        .map(ToOwned::to_owned);

    Some(DesktopDocument {
        outcome,
        exit_code,
        platform,
        install_kind,
        installed_version,
        target_version,
        artifact_sha256,
        capability,
        runtime_version,
        reason,
    })
}

fn parse_artifact_sha256(val: &Value) -> Option<Option<String>> {
    match val {
        Value::Null => Some(None),
        Value::Object(a) => {
            let name = a.get("name")?.as_str()?;
            let sha = a.get("sha256")?.as_str()?;
            (name.len() <= 256 && is_valid_sha256_hex(sha)).then(|| Some(sha.to_owned()))
        }
        _ => None,
    }
}

fn parse_capability(val: &Value) -> Option<Option<DesktopCapability>> {
    match val {
        Value::Null => Some(None),
        Value::Object(c) => {
            let supported = c.get("supported")?.as_bool()?;
            let elevation = match c.get("elevation")? {
                Value::Null => None,
                Value::String(e)
                    if matches!(
                        e.as_str(),
                        "not-required" | "elevated" | "not-elevated" | "available" | "unavailable"
                    ) =>
                {
                    Some(e.clone())
                }
                _ => return None,
            };
            is_nullable_bounded(c.get("reason")?, 1024).then_some(Some(DesktopCapability {
                supported,
                elevation,
            }))
        }
        _ => None,
    }
}

fn parse_runtime_version(val: &Value) -> Option<Option<String>> {
    match val {
        Value::Null => Some(None),
        Value::Object(r) => {
            let pid_ok = match r.get("pid")? {
                Value::Null => true,
                Value::Number(n) => n
                    .as_u64()
                    .is_some_and(|p| (1..=9_007_199_254_740_991).contains(&p)),
                _ => false,
            };
            let port_ok = r
                .get("port")?
                .as_u64()
                .is_some_and(|p| (1..=65_535).contains(&p));
            if !pid_ok || !port_ok || !is_nullable_bounded(r.get("version")?, 128) {
                return None;
            }
            Some(
                r.get("version")?
                    .as_str()
                    .filter(|v| !v.ends_with("+source") && StrictSemver::parse(v).is_some())
                    .map(ToOwned::to_owned),
            )
        }
        _ => None,
    }
}

fn is_nullable_bounded(value: &Value, max: usize) -> bool {
    match value {
        Value::Null => true,
        Value::String(s) => s.len() <= max,
        _ => false,
    }
}

fn is_desktop_reason_token(s: &str) -> bool {
    let b = s.as_bytes();
    (1..=64).contains(&b.len())
        && b[0].is_ascii_lowercase()
        && b[1..]
            .iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

fn parse_desktop_outcome(s: &str) -> Option<DesktopOutcome> {
    Some(match s {
        "up-to-date" => DesktopOutcome::UpToDate,
        "available" => DesktopOutcome::Available,
        "updated" => DesktopOutcome::Updated,
        "runtime-replaced" => DesktopOutcome::RuntimeReplaced,
        "installed-stopped" => DesktopOutcome::InstalledStopped,
        "installed-restart-required" => DesktopOutcome::InstalledRestartRequired,
        "refused" => DesktopOutcome::Refused,
        "failed" => DesktopOutcome::Failed,
        "busy" => DesktopOutcome::Busy,
        "elevation-required" => DesktopOutcome::ElevationRequired,
        "installer-failed" => DesktopOutcome::InstallerFailed,
        "installer-uncertain" => DesktopOutcome::InstallerUncertain,
        "reboot-required" => DesktopOutcome::RebootRequired,
        "installed-version-mismatch" => DesktopOutcome::InstalledVersionMismatch,
        "rolled-back" => DesktopOutcome::RolledBack,
        "recovery-required" => DesktopOutcome::RecoveryRequired,
        "old-runtime-serving" => DesktopOutcome::OldRuntimeServing,
        "unsupported-installation" => DesktopOutcome::UnsupportedInstallation,
        "usage" => DesktopOutcome::Usage,
        _ => return None,
    })
}

pub fn classify_desktop_check(
    output: Option<&SshOutput>,
    home_version: &str,
    unchanged: DesktopRoute,
) -> DesktopRoute {
    let Some(output) = output else {
        return unchanged;
    };
    let GatedFraming::Ran { code, payload, .. } = read_gated_framing(output) else {
        return unchanged;
    };
    let Some(doc) = parse_desktop_document(&payload).filter(|d| d.exit_code == code) else {
        return unchanged;
    };
    if doc.outcome == DesktopOutcome::Usage {
        return unchanged;
    }
    let route = |update_route, update_reason| DesktopRoute {
        update_route,
        update_reason,
    };
    let is_deb =
        doc.platform == Some(DesktopPlatform::Linux) && doc.install_kind.as_deref() == Some("deb");
    if is_deb {
        let elev_ok = doc
            .capability
            .as_ref()
            .and_then(|c| c.elevation.as_deref())
            .is_some_and(|e| matches!(e, "elevated" | "available" | "not-required"));
        if doc.outcome == DesktopOutcome::UnsupportedInstallation
            || !doc.capability.as_ref().is_some_and(|c| c.supported)
            || !elev_ok
        {
            return if unchanged.update_reason == ChildReason::DebManaged {
                unchanged
            } else {
                route(
                    UpdateRoute::OwnerAction,
                    ChildReason::DesktopHeadlessUnsupported,
                )
            };
        }
    } else if doc.outcome == DesktopOutcome::UnsupportedInstallation
        || doc.platform != Some(DesktopPlatform::Macos)
        || doc.install_kind.as_deref() != Some("app-bundle")
        || !doc.capability.as_ref().is_some_and(|c| c.supported)
    {
        return route(
            UpdateRoute::OwnerAction,
            ChildReason::DesktopHeadlessUnsupported,
        );
    } else if doc.capability.as_ref().and_then(|c| c.elevation.as_deref()) != Some("not-required") {
        return route(
            UpdateRoute::OwnerAction,
            ChildReason::DesktopElevationRequired,
        );
    }

    if doc.outcome == DesktopOutcome::Refused && doc.reason.as_deref() == Some("version_mismatch") {
        return route(UpdateRoute::None, ChildReason::TargetMismatch);
    }
    if doc.outcome == DesktopOutcome::OldRuntimeServing {
        return route(UpdateRoute::OwnerAction, ChildReason::DesktopRuntimeStale);
    }
    if doc.outcome == DesktopOutcome::UpToDate
        && doc.installed_version.as_deref() == Some(home_version)
    {
        return route(UpdateRoute::None, ChildReason::UpToDate);
    }
    if doc.outcome == DesktopOutcome::Available
        && doc.exit_code == 0
        && doc.target_version.as_deref() == Some(home_version)
    {
        return route(UpdateRoute::DesktopRequest, ChildReason::DesktopAppOwned);
    }
    route(UpdateRoute::OwnerAction, ChildReason::DesktopCheckFailed)
}

fn verdict(
    state: ChildItemState,
    reason: Option<ChildReason>,
    from_version: Option<String>,
    to_version: Option<String>,
    suppress_target: bool,
    reobserve: bool,
    desktop: Option<DesktopEvidence>,
) -> DesktopApplyVerdict {
    DesktopApplyVerdict {
        base: UpdateApplyVerdict {
            state,
            reason,
            from_version,
            to_version,
            suppress_target,
            reobserve,
        },
        desktop,
    }
}

pub fn classify_desktop_apply(output: &SshOutput, home_version: &str) -> DesktopApplyVerdict {
    let bare =
        |state, reason, reobserve| verdict(state, Some(reason), None, None, false, reobserve, None);
    let (code, payload) = match read_gated_framing(output) {
        GatedFraming::Transport(ChildReason::SshFailed) => {
            return bare(ChildItemState::Uncertain, ChildReason::SshFailed, true);
        }
        GatedFraming::Transport(r) => return bare(ChildItemState::Failed, r, false),
        GatedFraming::Refused(GatedRefusal::ChildOcxEphemeral) => {
            return bare(ChildItemState::Unsupported, ChildReason::Ephemeral, false);
        }
        GatedFraming::Refused(other) => {
            let r = if other == GatedRefusal::ChildGateFailed {
                ChildReason::ChildGateFailed
            } else {
                ChildReason::LegacyOcx
            };
            return bare(ChildItemState::OwnerAction, r, false);
        }
        GatedFraming::Invalid => {
            return bare(
                ChildItemState::Uncertain,
                ChildReason::ChildOutputInvalid,
                true,
            );
        }
        GatedFraming::Ran { code, payload, .. } => (code, payload),
    };

    let Some(doc) = parse_desktop_document(&payload).filter(|d| d.exit_code == code) else {
        return bare(
            ChildItemState::Uncertain,
            ChildReason::ContractOutputInvalid,
            true,
        );
    };
    let ev = Some(DesktopEvidence {
        outcome: doc.outcome,
        artifact_sha256: doc.artifact_sha256.clone(),
        runtime_version: doc.runtime_version.clone(),
    });
    let from = doc.installed_version.clone();
    let v = |state, reason, to, suppress, reobserve| {
        verdict(
            state,
            reason,
            from.clone(),
            to,
            suppress,
            reobserve,
            ev.clone(),
        )
    };

    match doc.outcome {
        DesktopOutcome::Updated | DesktopOutcome::RuntimeReplaced
            if doc.exit_code == 0
                && doc.target_version.as_deref() == Some(home_version)
                && doc.runtime_version.as_deref() == Some(home_version) =>
        {
            v(
                ChildItemState::Succeeded,
                None,
                Some(home_version.to_owned()),
                false,
                false,
            )
        }
        DesktopOutcome::UpToDate if doc.installed_version.as_deref() == Some(home_version) => {
            verdict(
                ChildItemState::UpToDate,
                None,
                Some(home_version.to_owned()),
                Some(home_version.to_owned()),
                false,
                false,
                ev,
            )
        }
        DesktopOutcome::UpToDate => v(
            ChildItemState::Refused,
            Some(ChildReason::DowngradeRefused),
            None,
            false,
            false,
        ),
        DesktopOutcome::InstalledStopped => v(
            ChildItemState::OwnerAction,
            Some(ChildReason::DesktopRuntimeNotRunning),
            (doc.target_version.as_deref() == Some(home_version)).then(|| home_version.to_owned()),
            false,
            false,
        ),
        DesktopOutcome::OldRuntimeServing | DesktopOutcome::InstalledRestartRequired => v(
            ChildItemState::OwnerAction,
            Some(ChildReason::DesktopRuntimeStale),
            None,
            false,
            false,
        ),
        DesktopOutcome::Refused => classify_desktop_refusal(doc.reason.as_deref(), from, ev),
        DesktopOutcome::RolledBack
            if doc.reason.as_deref() == Some("interrupted_update_undone") =>
        {
            v(
                ChildItemState::Refused,
                Some(ChildReason::DesktopInterruptedUpdateUndone),
                None,
                false,
                false,
            )
        }
        DesktopOutcome::RolledBack => v(
            ChildItemState::Failed,
            Some(ChildReason::RolledBack),
            None,
            true,
            false,
        ),
        DesktopOutcome::InstalledVersionMismatch => v(
            ChildItemState::Failed,
            Some(ChildReason::DesktopInstalledVersionMismatch),
            None,
            true,
            false,
        ),
        DesktopOutcome::Failed if doc.exit_code == 1 => v(
            ChildItemState::Failed,
            Some(ChildReason::DesktopUpdateFailed),
            None,
            false,
            false,
        ),
        DesktopOutcome::Busy => v(
            ChildItemState::Busy,
            Some(ChildReason::UpdateInFlight),
            None,
            false,
            false,
        ),
        DesktopOutcome::ElevationRequired => v(
            ChildItemState::OwnerAction,
            Some(ChildReason::DesktopElevationRequired),
            None,
            false,
            false,
        ),
        DesktopOutcome::Usage | DesktopOutcome::UnsupportedInstallation => v(
            ChildItemState::OwnerAction,
            Some(ChildReason::DesktopHeadlessUnsupported),
            None,
            false,
            false,
        ),
        DesktopOutcome::RecoveryRequired => v(
            ChildItemState::OwnerAction,
            Some(ChildReason::DesktopRecoveryRequired),
            None,
            false,
            false,
        ),
        _ => v(
            ChildItemState::Uncertain,
            Some(ChildReason::DesktopOutcomeUnverified),
            None,
            false,
            true,
        ),
    }
}

fn classify_desktop_refusal(
    reason: Option<&str>,
    from: Option<String>,
    ev: Option<DesktopEvidence>,
) -> DesktopApplyVerdict {
    let (state, mapped, suppress) = match reason {
        Some("version_mismatch") => (
            ChildItemState::Refused,
            ChildReason::DesktopVersionMismatch,
            false,
        ),
        Some("swap_unsupported") => (
            ChildItemState::OwnerAction,
            ChildReason::DesktopSwapUnsupported,
            false,
        ),
        Some("version_unknown") => (
            ChildItemState::Failed,
            ChildReason::DesktopVersionUnknown,
            false,
        ),
        _ => (
            ChildItemState::Failed,
            ChildReason::DesktopVerificationRefused,
            true,
        ),
    };
    verdict(state, Some(mapped), from, None, suppress, false, ev)
}
