//! Fallback policy enforcement matching `src/routing/fallback-policy.ts`.
//! One resolver, one guard, one bounded event ring; fail-closed 503 on denied proactive hops.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const FALLBACK_EVENT_RING_SIZE: usize = 20;
pub const HEADER_FALLBACK: &str = "x-opencodex-fallback";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FallbackKind {
    Provider,
    Model,
}

impl FallbackKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provider => "provider",
            Self::Model => "model",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FallbackScope {
    Device,
    Route,
    Provider,
    Global,
    Default,
}

impl FallbackScope {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Device => "device",
            Self::Route => "route",
            Self::Provider => "provider",
            Self::Global => "global",
            Self::Default => "default",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FallbackSite {
    Combo,
    Subagent,
    HardLock,
    RoutingProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FallbackTrigger {
    RateLimited,
    QuotaExhausted,
    AuthRefused,
    Upstream5xx,
    UpstreamError,
    Cooldown,
    Unavailable,
    HardLock,
}

impl FallbackTrigger {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RateLimited => "rate_limited",
            Self::QuotaExhausted => "quota_exhausted",
            Self::AuthRefused => "auth_refused",
            Self::Upstream5xx => "upstream_5xx",
            Self::UpstreamError => "upstream_error",
            Self::Cooldown => "cooldown",
            Self::Unavailable => "unavailable",
            Self::HardLock => "hard_lock",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackTarget {
    pub provider: String,
    pub model: String,
}

impl FallbackTarget {
    pub fn selector(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackSwitches {
    pub provider: Option<bool>,
    pub model: Option<bool>,
}

impl FallbackSwitches {
    fn get(self, kind: FallbackKind) -> Option<bool> {
        match kind {
            FallbackKind::Provider => self.provider,
            FallbackKind::Model => self.model,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackPolicyConfig {
    pub provider: Option<bool>,
    pub model: Option<bool>,
    #[serde(default)]
    pub devices: BTreeMap<String, FallbackSwitches>,
    #[serde(default)]
    pub routes: BTreeMap<String, FallbackSwitches>,
    #[serde(default)]
    pub providers: BTreeMap<String, FallbackSwitches>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackDecision {
    pub allowed: bool,
    pub scope: FallbackScope,
    pub scope_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FallbackEvent {
    pub at_ms: u64,
    pub site: FallbackSite,
    pub route: String,
    pub kind: FallbackKind,
    pub from: String,
    pub to: String,
    pub trigger: FallbackTrigger,
    pub outcome: &'static str,
    pub scope: FallbackScope,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct FallbackEventRing {
    events: Mutex<VecDeque<FallbackEvent>>,
}

impl FallbackEventRing {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, event: FallbackEvent) {
        let mut guard = self.events.lock().unwrap_or_else(|e| e.into_inner());
        guard.push_back(event);
        while guard.len() > FALLBACK_EVENT_RING_SIZE {
            guard.pop_front();
        }
    }

    pub fn recent(&self) -> Vec<FallbackEvent> {
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

/// Kind of a hop (`Provider` or `Model`), or `None` if target does not change.
pub fn fallback_hop_kind(from: &FallbackTarget, to: &FallbackTarget) -> Option<FallbackKind> {
    if from.provider != to.provider {
        Some(FallbackKind::Provider)
    } else if from.model != to.model {
        Some(FallbackKind::Model)
    } else {
        None
    }
}

/// Resolve one hop against configured scopes: device (deny-only) -> route -> provider -> global -> default.
pub fn resolve_fallback_policy(
    policy: Option<&FallbackPolicyConfig>,
    kind: FallbackKind,
    routes: &[String],
    provider: Option<&str>,
    device_ids: &[String],
) -> FallbackDecision {
    let Some(policy) = policy else {
        return FallbackDecision {
            allowed: true,
            scope: FallbackScope::Default,
            scope_key: None,
        };
    };
    for id in device_ids {
        if policy.devices.get(id).and_then(|s| s.get(kind)) == Some(false) {
            return FallbackDecision {
                allowed: false,
                scope: FallbackScope::Device,
                scope_key: Some(id.clone()),
            };
        }
    }
    for route in routes {
        if let Some(allowed) = policy.routes.get(route).and_then(|s| s.get(kind)) {
            return FallbackDecision {
                allowed,
                scope: FallbackScope::Route,
                scope_key: Some(route.clone()),
            };
        }
    }
    if let Some(prov) = provider
        && let Some(allowed) = policy.providers.get(prov).and_then(|s| s.get(kind))
    {
        return FallbackDecision {
            allowed,
            scope: FallbackScope::Provider,
            scope_key: Some(prov.to_owned()),
        };
    }
    let global = match kind {
        FallbackKind::Provider => policy.provider,
        FallbackKind::Model => policy.model,
    };
    if let Some(allowed) = global {
        return FallbackDecision {
            allowed,
            scope: FallbackScope::Global,
            scope_key: None,
        };
    }
    FallbackDecision {
        allowed: true,
        scope: FallbackScope::Default,
        scope_key: None,
    }
}

#[derive(Debug, Clone)]
pub struct FallbackHop {
    pub site: FallbackSite,
    pub route: String,
    pub aliases: Vec<String>,
    pub from: FallbackTarget,
    pub to: FallbackTarget,
    pub trigger: FallbackTrigger,
    pub device_ids: Vec<String>,
    pub failure_status: Option<u16>,
    pub retry_after: Option<String>,
    pub now_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FallbackGuardResult {
    Allowed {
        kind: Option<FallbackKind>,
        event: Option<FallbackEvent>,
    },
    Refused {
        kind: FallbackKind,
        decision: FallbackDecision,
        status: u16,
        headers: Vec<(String, String)>,
        body: Value,
        event: FallbackEvent,
    },
}

/// Evaluate fallback policy for a hop. Refusals are recorded immediately and return
/// fail-closed HTTP 503 (for proactive unavailable/5xx/error hops) with `code: "fallback_refused"`.
pub fn guard_fallback_hop(
    policy: Option<&FallbackPolicyConfig>,
    hop: &FallbackHop,
    ring: Option<&FallbackEventRing>,
) -> FallbackGuardResult {
    let Some(kind) = fallback_hop_kind(&hop.from, &hop.to) else {
        return FallbackGuardResult::Allowed {
            kind: None,
            event: None,
        };
    };
    let mut routes = Vec::with_capacity(1 + hop.aliases.len());
    if !hop.route.is_empty() {
        routes.push(hop.route.clone());
    }
    for alias in &hop.aliases {
        if !alias.is_empty() && !routes.contains(alias) {
            routes.push(alias.clone());
        }
    }
    let decision = resolve_fallback_policy(
        policy,
        kind,
        &routes,
        (!hop.from.provider.is_empty()).then_some(hop.from.provider.as_str()),
        &hop.device_ids,
    );
    let event = FallbackEvent {
        at_ms: hop.now_ms,
        site: hop.site,
        route: hop.route.clone(),
        kind,
        from: hop.from.selector(),
        to: hop.to.selector(),
        trigger: hop.trigger,
        outcome: if decision.allowed { "taken" } else { "refused" },
        scope: decision.scope,
        scope_key: decision.scope_key.clone(),
        device_id: hop.device_ids.first().cloned(),
    };
    if decision.allowed {
        return FallbackGuardResult::Allowed {
            kind: Some(kind),
            event: Some(event),
        };
    }
    if let Some(r) = ring {
        r.record(event.clone());
    }
    let status = match hop.failure_status {
        Some(code) if (400..=599).contains(&code) => code,
        _ => match hop.trigger {
            FallbackTrigger::Cooldown
            | FallbackTrigger::QuotaExhausted
            | FallbackTrigger::RateLimited
            | FallbackTrigger::HardLock => 429,
            _ => 503,
        },
    };
    let kind_word = match kind {
        FallbackKind::Provider => "Provider",
        FallbackKind::Model => "Model",
    };
    let scope_phrase = match (&event.scope, &event.scope_key) {
        (FallbackScope::Global, _) => "globally".to_owned(),
        (scope, Some(k)) => format!("for {} {k}", scope.as_str()),
        (scope, None) => format!("for {}", scope.as_str()),
    };
    let message = format!(
        "{}: {} failed ({}). {kind_word} fallback to {} is off {scope_phrase}, so OpenCodex did not send the request there.",
        event.route,
        event.from,
        event.trigger.as_str(),
        event.to,
    );
    let mut headers = vec![
        (HEADER_FALLBACK.to_owned(), "refused".to_owned()),
        ("cache-control".to_owned(), "no-store".to_owned()),
    ];
    if let Some(ra) = hop.retry_after.as_deref().filter(|s| !s.trim().is_empty()) {
        headers.push(("retry-after".to_owned(), ra.trim().to_owned()));
    }
    let mut fb_meta = serde_json::Map::new();
    fb_meta.insert("kind".to_owned(), json!(kind.as_str()));
    fb_meta.insert("scope".to_owned(), json!(event.scope.as_str()));
    if let Some(ref key) = event.scope_key {
        fb_meta.insert("scopeKey".to_owned(), json!(key));
    }
    fb_meta.insert("from".to_owned(), json!(event.from));
    fb_meta.insert("to".to_owned(), json!(event.to));
    fb_meta.insert("trigger".to_owned(), json!(event.trigger.as_str()));

    let body = json!({
        "error": {
            "message": message,
            "type": "fallback_refused",
            "code": "fallback_refused",
            "fallback": Value::Object(fb_meta),
        }
    });
    FallbackGuardResult::Refused {
        kind,
        decision,
        status,
        headers,
        body,
        event,
    }
}
