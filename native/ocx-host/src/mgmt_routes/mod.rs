//! Batch 1 read-only Management API route handlers:
//! System & Runtime (`system.rs`, `runtime.rs`, `feature_safety.rs`),
//! Config & Diagnostics (`config.rs`), and Usage & Storage (`usage_storage.rs`).

pub mod config;
pub mod feature_safety;
pub mod runtime;
pub mod sanitize;
pub mod system;
pub mod usage_storage;

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

use hyper::{HeaderMap, Method, Response, Uri};

use crate::auth::RequestAdmission;
use crate::auth::principal::ManagementPrincipal;
use crate::auth::session::GuiSessionIssuance;
use crate::management::RespBody;
use crate::peer_scope::{
    ProxyDeclaration, RequestPeerSnapshot, has_desktop_forwarding_headers, has_forwarding_headers,
};
use crate::router::ContractRoute;
use crate::state::HostState;

pub struct MgmtRouteContext<'a> {
    pub state: &'a HostState,
    pub method: &'a Method,
    pub uri: &'a Uri,
    pub path: &'a str,
    pub headers: &'a HeaderMap,
    pub peer: RequestPeerSnapshot,
    pub admission: &'a RequestAdmission,
    pub trusted_loopback: bool,
}

impl MgmtRouteContext<'_> {
    /// Parity with TS `isLocalRuntimeCaller` (`src/server/management/runtime-routes.ts`):
    /// tailscale/forwarded/proxy headers or non-trusted-loopback ingress reduce to remote scope,
    /// while `local-read-capability` stays local unless forwarding headers are present.
    pub fn is_local_runtime_caller(&self) -> bool {
        if self.admission.gui_issuance == Some(GuiSessionIssuance::TailscaleIdentity) {
            return false;
        }
        if has_desktop_forwarding_headers(self.headers) || has_forwarding_headers(self.headers) {
            return false;
        }
        if self.admission.principal == ManagementPrincipal::LocalReadCapability {
            return true;
        }
        if !self.trusted_loopback {
            return false;
        }
        match self.state.proxy_declaration() {
            ProxyDeclaration::None => true,
            ProxyDeclaration::Invalid => false,
            ProxyDeclaration::Declared(proxy) => {
                let v4_loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
                let v6_loopback = IpAddr::V6(Ipv6Addr::LOCALHOST);
                !proxy.addresses.contains(&v4_loopback) && !proxy.addresses.contains(&v6_loopback)
            }
        }
    }
}

/// Resolve the required auth class for a management request, covering both
/// `contracts/management-routes.json` and Batch 1 routes not yet present in the
/// committed route ledger (fail-closed principal enforcement).
pub fn route_auth_class<'a>(
    method: &Method,
    path: &str,
    contract_route: Option<&'a ContractRoute>,
) -> Option<&'a str> {
    if let Some(route) = contract_route {
        return Some(route.auth.as_str());
    }
    if *method != Method::GET {
        return None;
    }
    match path {
        "/api/system/runtime" => Some("management-or-local-read"),
        "/api/system/status"
        | "/api/system/engine"
        | "/api/config/schema-version"
        | "/api/diagnostics/summary"
        | "/api/usage/summary"
        | "/api/usage/recent"
        | "/api/storage/summary" => Some("management"),
        _ => None,
    }
}

/// Dispatch Batch 1 management routes. Returns `None` for routes handled
/// elsewhere or unported (which fall through to `501 engine_route_unported`
/// when in `contracts/management-routes.json`, or `404 not_found`).
pub async fn try_dispatch(ctx: &MgmtRouteContext<'_>) -> Option<Response<RespBody>> {
    if *ctx.method != Method::GET {
        return None;
    }
    match ctx.path {
        // System & Runtime
        "/api/system/status" => Some(system::handle_system_status(ctx.state)),
        "/api/system/health" => Some(system::handle_system_health(ctx.state)),
        "/api/system/runtime" => Some(system::handle_system_runtime(ctx)),
        "/api/system/engine" => Some(system::handle_system_engine(ctx.state)),
        "/api/feature-safety" => Some(system::handle_feature_safety(ctx.state)),
        // Config & Diagnostics
        "/api/config" => Some(config::handle_config(ctx.state)),
        "/api/config/schema-version" => Some(config::handle_config_schema_version(ctx.state)),
        "/api/diagnostics/summary" => Some(config::handle_diagnostics_summary(ctx.state)),
        // Usage & Storage
        "/api/usage/summary" => Some(usage_storage::handle_usage_summary(ctx.state, ctx.uri).await),
        "/api/usage/recent" => Some(usage_storage::handle_usage_recent(ctx.state, ctx.uri).await),
        "/api/storage/summary" => Some(usage_storage::handle_storage_summary(ctx.state)),
        _ => None,
    }
}
