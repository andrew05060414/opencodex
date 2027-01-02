use super::super::store::{LinkChildKind, LinkDirection, LinkRecord, RemotePlatform};
use super::super::validation::{StrictSemver, parse_iso8601_timestamp_ms};
use super::desktop_update::{DEB_UNCHANGED, DESKTOP_UNCHANGED, classify_desktop_check};
pub use super::plan_parse::{
    CHILD_DEB_CLI_PATH, ChildUpdatePlan, GatedEntryKind, GatedFraming, GatedLauncherState,
    GatedRefusal, PlanClassification, PlanInstaller, PlanReason, SshOutput, SshTransportError,
    UPDATE_PLAN_SCHEMA, classify_child_update_plan, parse_child_update_plan, read_gated_framing,
    windows_local_update_route,
};
use super::{
    ChildItemState, ChildObservation, ChildReason, InstallKind, ObservationSource,
    PlanRuntimeOwner, UpdateRoute, format_iso8601_utc_ms,
};

pub const OBSERVE_TIMEOUT_MS: u64 = 60_000;
pub const OBSERVE_MAX_OUTPUT_BYTES: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserveProbe {
    pub classification: PlanClassification,
    pub child_now_ms: Option<i64>,
    pub started_at_ms: i64,
    pub platform: RemotePlatform,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserveOutcome {
    pub state: ChildItemState,
    pub reason: Option<ChildReason>,
    pub observation: Option<ChildObservation>,
    pub probe: Option<ObserveProbe>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerReport {
    pub version: Option<String>,
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObserveInput {
    pub home_version: String,
    pub now_ms: i64,
}

/// Port separating SSH/peer I/O from the pure observe classification state machine.
pub trait ObservePort {
    fn peer_report(&self, link_id: &str) -> PeerReport;
    fn detect_platform(&mut self, record: &LinkRecord)
    -> Result<RemotePlatform, SshTransportError>;
    fn read_running_child_version(
        &mut self,
        record: &LinkRecord,
    ) -> Result<Option<String>, SshTransportError>;
    fn run_update_plan(
        &mut self,
        record: &LinkRecord,
        platform: RemotePlatform,
        home_version: &str,
    ) -> Result<SshOutput, SshTransportError>;
    fn run_desktop_check(
        &mut self,
        record: &LinkRecord,
        home_version: &str,
    ) -> Result<SshOutput, SshTransportError>;
    fn inspect_legacy_posix_version(&mut self, record: &LinkRecord) -> Option<String>;
    fn now_ms(&self) -> Option<i64> {
        None
    }
}

pub fn observe_child<P: ObservePort>(
    record: &LinkRecord,
    input: &ObserveInput,
    port: &mut P,
) -> ObserveOutcome {
    if record.direction == LinkDirection::ClientInitiated {
        let (version, observed_at_ms) = if record.child_kind == Some(LinkChildKind::Ephemeral) {
            (None, input.now_ms)
        } else {
            valid_peer_version(&port.peer_report(&record.id), input.now_ms)
        };
        let obs = make_observation(
            observed_at_ms,
            ObservationSource::Peer,
            version,
            InstallKind::Unknown,
            None,
            UpdateRoute::None,
            Some(ChildReason::ChildInitiated),
            None,
            None,
            None,
            None,
        );
        return simple_observe_outcome(
            ChildItemState::Unsupported,
            Some(ChildReason::ChildInitiated),
            Some(obs),
        );
    }

    if record.child_kind == Some(LinkChildKind::Ephemeral) {
        let platform = match record.remote_platform {
            Some(p) => Some(p),
            None => port.detect_platform(record).ok(),
        };
        let now_after = port.now_ms().unwrap_or(input.now_ms);
        return observe_ephemeral(record, now_after, platform, port);
    }

    if StrictSemver::parse(&input.home_version).is_none() {
        return simple_observe_outcome(
            ChildItemState::Failed,
            Some(ChildReason::HomeVersionInvalid),
            None,
        );
    }

    let platform = match record.remote_platform {
        Some(p) => p,
        None => match port.detect_platform(record) {
            Ok(p) => p,
            Err(_) => {
                return simple_observe_outcome(
                    ChildItemState::Offline,
                    Some(ChildReason::PlatformUnknown),
                    None,
                );
            }
        },
    };

    let output = match port.run_update_plan(record, platform, &input.home_version) {
        Ok(out) => out,
        Err(err) => return map_transport_err(err),
    };

    match read_gated_framing(&output) {
        GatedFraming::Transport(ChildReason::SshFailed) => {
            simple_observe_outcome(ChildItemState::Offline, Some(ChildReason::SshFailed), None)
        }
        GatedFraming::Transport(reason) => {
            simple_observe_outcome(ChildItemState::Failed, Some(reason), None)
        }
        GatedFraming::Refused(GatedRefusal::ChildOcxEphemeral) => {
            observe_ephemeral(record, input.now_ms, Some(platform), port)
        }
        GatedFraming::Refused(
            GatedRefusal::ChildOcxLacksOrchestratedUpdate | GatedRefusal::ChildOcxVersionUnknown,
        ) => observe_legacy(record, platform, input, port),
        GatedFraming::Refused(refusal) => {
            simple_observe_outcome(ChildItemState::Failed, Some(refusal.into_reason()), None)
        }
        GatedFraming::Invalid => simple_observe_outcome(
            ChildItemState::Failed,
            Some(ChildReason::ChildOutputInvalid),
            None,
        ),
        GatedFraming::Ran {
            code,
            entry,
            child_now_ms,
            launcher,
            payload,
            ..
        } => {
            if code != 0 {
                let reason = if code == 64 {
                    ChildReason::ContractUsage
                } else {
                    ChildReason::ChildPlanFailed
                };
                return simple_observe_outcome(ChildItemState::Failed, Some(reason), None);
            }
            let plan = match parse_child_update_plan(&payload) {
                Ok(p) => p,
                Err(reason) => {
                    return simple_observe_outcome(ChildItemState::Failed, Some(reason), None);
                }
            };
            let effective_entry = entry.or_else(|| {
                (platform == RemotePlatform::Windows).then_some(GatedEntryKind::Binary)
            });
            let plan_launcher = match launcher {
                Some(GatedLauncherState::Exec) => None,
                other => other,
            };
            let mut classification = classify_child_update_plan(
                &plan,
                &input.home_version,
                false,
                effective_entry,
                plan_launcher,
            );
            if platform == RemotePlatform::Posix {
                apply_desktop_route_check(record, &input.home_version, &mut classification, port);
            }
            let (obs_route, obs_reason) = windows_local_update_route(
                Some(platform),
                classification.update_route,
                classification.update_reason,
            );
            let obs = make_observation(
                input.now_ms,
                ObservationSource::Plan,
                classification.installed_version.clone(),
                classification.install_kind,
                Some(classification.runtime_owner),
                obs_route,
                obs_reason,
                classification.target_version.clone(),
                Some(classification.update_in_flight),
                Some(platform),
                Some(input.home_version.clone()),
            );
            ObserveOutcome {
                state: ChildItemState::Succeeded,
                reason: None,
                observation: Some(obs),
                probe: Some(ObserveProbe {
                    classification,
                    child_now_ms,
                    started_at_ms: input.now_ms,
                    platform,
                }),
            }
        }
    }
}

fn apply_desktop_route_check<P: ObservePort>(
    record: &LinkRecord,
    home_version: &str,
    classification: &mut PlanClassification,
    port: &mut P,
) {
    let unchanged = match (classification.update_route, classification.update_reason) {
        (UpdateRoute::OwnerAction, Some(ChildReason::DesktopAppOwned)) => DESKTOP_UNCHANGED,
        (UpdateRoute::OwnerAction, Some(ChildReason::DebManaged)) => DEB_UNCHANGED,
        _ => return,
    };
    let route = match port.run_desktop_check(record, home_version) {
        Ok(out) => classify_desktop_check(Some(&out), home_version, unchanged),
        Err(_) => unchanged,
    };
    classification.update_route = route.update_route;
    classification.update_reason = Some(route.update_reason);
}

fn observe_ephemeral<P: ObservePort>(
    record: &LinkRecord,
    now_ms: i64,
    platform: Option<RemotePlatform>,
    port: &mut P,
) -> ObserveOutcome {
    let mut installed_version = None;
    let mut failure: Option<(ChildItemState, ChildReason)> = platform
        .is_none()
        .then_some((ChildItemState::Offline, ChildReason::PlatformUnknown));

    if platform == Some(RemotePlatform::Posix) {
        match port.read_running_child_version(record) {
            Ok(ver) => {
                installed_version =
                    ver.filter(|v| !v.ends_with("+source") && StrictSemver::parse(v).is_some());
            }
            Err(err) => {
                let mapped = map_transport_err(err);
                failure = Some((mapped.state, mapped.reason.unwrap_or(ChildReason::SshError)));
            }
        }
    }

    let obs = make_observation(
        now_ms,
        ObservationSource::Peer,
        installed_version,
        InstallKind::OcxChild,
        None,
        UpdateRoute::Replant,
        Some(ChildReason::OcxChild),
        None,
        None,
        platform,
        None,
    );
    match failure {
        Some((state, reason)) => simple_observe_outcome(state, Some(reason), Some(obs)),
        None => simple_observe_outcome(ChildItemState::Succeeded, None, Some(obs)),
    }
}

fn observe_legacy<P: ObservePort>(
    record: &LinkRecord,
    platform: RemotePlatform,
    input: &ObserveInput,
    port: &mut P,
) -> ObserveOutcome {
    let (source, installed_version, at_ms) = if platform == RemotePlatform::Posix {
        let ver = port
            .inspect_legacy_posix_version(record)
            .map(|raw| {
                raw.trim()
                    .strip_prefix("opencodex ")
                    .unwrap_or(raw.trim())
                    .trim()
                    .to_owned()
            })
            .filter(|v| !v.ends_with("+source") && StrictSemver::parse(v).is_some());
        (
            ObservationSource::Inspect,
            ver,
            port.now_ms().unwrap_or(input.now_ms),
        )
    } else {
        let (ver, at) = valid_peer_version(&port.peer_report(&record.id), input.now_ms);
        (ObservationSource::Peer, ver, at)
    };
    let obs = make_observation(
        at_ms,
        source,
        installed_version,
        InstallKind::Unknown,
        None,
        UpdateRoute::OwnerAction,
        Some(ChildReason::LegacyOcx),
        None,
        None,
        Some(platform),
        Some(input.home_version.clone()),
    );
    simple_observe_outcome(
        ChildItemState::OwnerAction,
        Some(ChildReason::LegacyOcx),
        Some(obs),
    )
}

fn valid_peer_version(report: &PeerReport, now_ms: i64) -> (Option<String>, i64) {
    let Some(ver) = report
        .version
        .as_deref()
        .filter(|v| StrictSemver::parse(v).is_some())
    else {
        return (None, now_ms);
    };
    let Some(at_ms) = report
        .observed_at
        .as_deref()
        .and_then(parse_iso8601_timestamp_ms)
    else {
        return (None, now_ms);
    };
    if at_ms <= now_ms {
        (Some(ver.to_owned()), at_ms)
    } else {
        (None, now_ms)
    }
}

fn map_transport_err(err: SshTransportError) -> ObserveOutcome {
    match err {
        SshTransportError::OutputLimit => simple_observe_outcome(
            ChildItemState::Failed,
            Some(ChildReason::SshOutputLimit),
            None,
        ),
        SshTransportError::Decode => simple_observe_outcome(
            ChildItemState::Failed,
            Some(ChildReason::SshOutputDecode),
            None,
        ),
        SshTransportError::ArgumentInvalid => simple_observe_outcome(
            ChildItemState::Failed,
            Some(ChildReason::SshArgumentInvalid),
            None,
        ),
        SshTransportError::WindowsCommandTooLong => simple_observe_outcome(
            ChildItemState::Failed,
            Some(ChildReason::WindowsCommandTooLong),
            None,
        ),
        _ => simple_observe_outcome(ChildItemState::Offline, Some(ChildReason::SshError), None),
    }
}

fn simple_observe_outcome(
    state: ChildItemState,
    reason: Option<ChildReason>,
    observation: Option<ChildObservation>,
) -> ObserveOutcome {
    ObserveOutcome {
        state,
        reason,
        observation,
        probe: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn make_observation(
    observed_at_ms: i64,
    source: ObservationSource,
    installed_version: Option<String>,
    install_kind: InstallKind,
    runtime_owner: Option<PlanRuntimeOwner>,
    update_route: UpdateRoute,
    update_reason: Option<ChildReason>,
    target_version: Option<String>,
    update_in_flight: Option<bool>,
    platform: Option<RemotePlatform>,
    home_version: Option<String>,
) -> ChildObservation {
    ChildObservation {
        observed_at: format_iso8601_utc_ms(observed_at_ms),
        source,
        installed_version,
        install_kind,
        runtime_owner,
        update_route,
        update_reason,
        target_version,
        update_in_flight,
        platform,
        home_version,
        catalog_synced_etag: None,
        last_operation: None,
        suppressed_target: None,
        pending_update_recovery: None,
    }
}
