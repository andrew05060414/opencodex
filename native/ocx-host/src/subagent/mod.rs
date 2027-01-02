pub mod collaboration;
pub mod fallback;
pub mod policy;

pub use collaboration::{
    CollabSurface, MANAGED_AGENTS_TABLE_MARKER, MANAGED_SUBAGENT_DEFAULT_MARKER,
    ManagedSubagentDefaults, ParentSessionAffinityStore, ToolDecl, detect_collab_surface,
    is_thread_spawn_request, is_thread_spawn_turn_metadata, transform_managed_subagent_defaults,
};
pub use fallback::{
    DEFAULT_SUBAGENT_MODEL_FALLBACK_POLL_MS, SingleFlightQuotaPrefetch, SubagentCandidateState,
    SubagentFallbackConfig, SubagentModelHealthStore, SubagentRequestContext, SubagentResolution,
    build_subagent_model_chain, resolve_subagent_request,
};
pub use policy::{
    FallbackDecision, FallbackEvent, FallbackEventRing, FallbackGuardResult, FallbackHop,
    FallbackKind, FallbackPolicyConfig, FallbackScope, FallbackSite, FallbackSwitches,
    FallbackTarget, FallbackTrigger, fallback_hop_kind, guard_fallback_hop,
    resolve_fallback_policy,
};
