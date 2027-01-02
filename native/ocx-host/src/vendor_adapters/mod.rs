//! Pure vendor adapter protocols (PRD Phase 15e: P15-35..38, P15-40, P15-41).
//!
//! Pure, deterministic request-framing, host-allowlist, credential-isolation, retry-cap,
//! thought-signature replay-key, and wire-format-selection protocols matching TypeScript
//! authorities without modifying the default Bun TS shipping runtime.

mod anthropic_identity;
mod antigravity_replay;
mod codex_compaction;
mod dsh_account;
mod gcp_adc;
mod google_schema;
mod google_schema_ref;
mod xai_schema;

pub mod anthropic_oauth;
pub mod antigravity;
pub mod codex;
pub mod github_copilot;
pub mod google_vertex;
pub mod origin_guard;
pub mod xai_kimi_muse;

pub use origin_guard::{OrderedHeaders, ParsedUrl, SwitchBlocker};
