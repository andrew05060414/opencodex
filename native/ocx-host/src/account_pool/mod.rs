//! Unified multi-account pool, provider-specific routing, hashed session affinity,
//! cooldown/circuit-breaker coordination, and D12 zero-output typestate failover.

pub mod affinity;
pub mod affinity_codex;
pub mod anthropic;
pub mod anthropic_policy;
pub mod circuit_breaker;
pub mod codex;
pub mod codex_health;
pub mod cooldown;
pub mod d12_attempt;
pub mod file_store;
pub mod kernel;
pub mod policy;
pub mod select;
