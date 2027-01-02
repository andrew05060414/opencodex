use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use hyper::HeaderMap;
use ocx_host::combo::ManualClock;
use ocx_host::subagent::collaboration::{
    CollabSurface, ManagedSubagentDefaults, ParentSessionAffinityStore, ToolDecl,
    detect_collab_surface, is_thread_spawn_request, transform_managed_subagent_defaults,
};
use ocx_host::subagent::fallback::{
    DEFAULT_SUBAGENT_MODEL_FALLBACK_POLL_MS, PrefetchStatus, SingleFlightQuotaPrefetch,
    SubagentCandidateState, SubagentFallbackConfig, SubagentModelHealthStore,
    SubagentRequestContext, SubagentResolution, build_subagent_model_chain,
    resolve_subagent_request,
};
use ocx_host::subagent::policy::{
    FallbackEventRing, FallbackPolicyConfig, FallbackSwitches, HEADER_FALLBACK,
};
use serde_json::{Value, json};
use tokio::sync::Notify;

fn spawn_headers() -> HeaderMap {
    let mut h = HeaderMap::new();
    h.insert("x-openai-subagent", "collab_spawn".parse().unwrap());
    h
}

fn candidate(
    selector: &str,
    provider: &str,
    model: &str,
    exhausted: bool,
) -> SubagentCandidateState {
    SubagentCandidateState {
        selector: selector.to_owned(),
        provider: provider.to_owned(),
        model: model.to_owned(),
        disabled: false,
        provider_disabled: false,
        pool_scoped: provider == "openai",
        account_paused: false,
        account_usable: true,
        quota_exhausted: exhausted,
    }
}

#[test]
fn normal_requests_pass_model_bytes_untouched_while_spawn_rewrites_unavailable_primary() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let health = SubagentModelHealthStore::new(clock.clone());
    let affinity = ParentSessionAffinityStore::new(clock.clone());
    let ring = FallbackEventRing::new();

    let mut candidates = HashMap::new();
    candidates.insert(
        "gpt-5.6-codex".into(),
        candidate("gpt-5.6-codex", "openai", "gpt-5.6-codex", true),
    );
    candidates.insert(
        "anthropic/claude-sonnet".into(),
        candidate(
            "anthropic/claude-sonnet",
            "anthropic",
            "claude-sonnet",
            false,
        ),
    );
    let cfg = SubagentFallbackConfig {
        global_chain: vec!["anthropic/claude-sonnet".into()],
        by_model: BTreeMap::new(),
        account_namespaces: BTreeSet::new(),
        fallback_policy: None,
    };

    // Exact formatting & whitespace preserved byte-for-byte on normal request.
    let raw_bytes = Bytes::from_static(b"{  \"model\" : \"gpt-5.6-codex\" , \"input\" : \"hi\" }");
    let normal_headers = HeaderMap::new();
    assert!(!is_thread_spawn_request(&normal_headers));
    let normal_res = resolve_subagent_request(&SubagentRequestContext {
        headers: &normal_headers,
        raw_body: &raw_bytes,
        primary_model: "gpt-5.6-codex",
        device_ids: &[],
        fallback_account_id: Some("acct-1"),
        candidates: &candidates,
        config: &cfg,
        health: &health,
        affinity: &affinity,
        ring: Some(&ring),
        now_ms: 1_700_000_000_000,
    });
    assert_eq!(
        normal_res,
        SubagentResolution::PassThrough {
            raw_body: raw_bytes.clone()
        }
    );

    // Subagent spawn via x-codex-turn-metadata also triggers detection and fallback rewrite.
    let mut meta_headers = HeaderMap::new();
    meta_headers.insert(
        "x-codex-turn-metadata",
        r#"{"subagent_kind":"thread_spawn"}"#.parse().unwrap(),
    );
    assert!(is_thread_spawn_request(&meta_headers));
    let spawn_res = resolve_subagent_request(&SubagentRequestContext {
        headers: &meta_headers,
        raw_body: &raw_bytes,
        primary_model: "gpt-5.6-codex",
        device_ids: &[],
        fallback_account_id: Some("acct-1"),
        candidates: &candidates,
        config: &cfg,
        health: &health,
        affinity: &affinity,
        ring: Some(&ring),
        now_ms: 1_700_000_000_000,
    });
    match spawn_res {
        SubagentResolution::Rewritten {
            from,
            to,
            rewritten_body,
            skipped,
            ..
        } => {
            assert_eq!(from, "gpt-5.6-codex");
            assert_eq!(to, "anthropic/claude-sonnet");
            assert_eq!(skipped, vec!["gpt-5.6-codex"]);
            let parsed: Value = serde_json::from_slice(&rewritten_body).unwrap();
            assert_eq!(parsed["model"], "anthropic/claude-sonnet");
        }
        other => panic!("expected Rewritten, got {other:?}"),
    }
}

#[test]
fn policy_denied_subagent_fallback_fails_closed_with_503() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let health = SubagentModelHealthStore::new(clock.clone());
    let affinity = ParentSessionAffinityStore::new(clock.clone());
    let ring = FallbackEventRing::new();

    let mut candidates = HashMap::new();
    candidates.insert(
        "gpt-5.6-codex".into(),
        candidate("gpt-5.6-codex", "openai", "gpt-5.6-codex", true),
    );
    candidates.insert(
        "anthropic/claude-sonnet".into(),
        candidate(
            "anthropic/claude-sonnet",
            "anthropic",
            "claude-sonnet",
            false,
        ),
    );

    let mut routes = BTreeMap::new();
    routes.insert(
        "gpt-5.6-codex".to_owned(),
        FallbackSwitches {
            provider: Some(false),
            model: None,
        },
    );
    let cfg = SubagentFallbackConfig {
        global_chain: vec!["anthropic/claude-sonnet".into()],
        by_model: BTreeMap::new(),
        account_namespaces: BTreeSet::new(),
        fallback_policy: Some(FallbackPolicyConfig {
            provider: None,
            model: None,
            devices: BTreeMap::new(),
            routes,
            providers: BTreeMap::new(),
        }),
    };

    let raw = Bytes::from(json!({"model": "gpt-5.6-codex"}).to_string());
    let res = resolve_subagent_request(&SubagentRequestContext {
        headers: &spawn_headers(),
        raw_body: &raw,
        primary_model: "gpt-5.6-codex",
        device_ids: &[],
        fallback_account_id: Some("acct-1"),
        candidates: &candidates,
        config: &cfg,
        health: &health,
        affinity: &affinity,
        ring: Some(&ring),
        now_ms: 1_700_000_000_000,
    });
    match res {
        SubagentResolution::PolicyDenied {
            status,
            headers,
            body,
            event,
        } => {
            assert_eq!(status, 503);
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == HEADER_FALLBACK && v == "refused")
            );
            assert_eq!(body["error"]["code"], "fallback_refused");
            assert_eq!(event.outcome, "refused");
            assert_eq!(ring.recent().len(), 1);
        }
        other => panic!("expected PolicyDenied 503, got {other:?}"),
    }
}

#[test]
fn parent_session_account_affinity_preserved_for_children_and_isolated_by_caller() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let affinity = ParentSessionAffinityStore::new(clock.clone());

    let mut parent_headers = HeaderMap::new();
    parent_headers.insert("authorization", "Bearer caller-A".parse().unwrap());
    parent_headers.insert("session-id", "sess-root-1".parse().unwrap());
    parent_headers.insert("thread-id", "thr-root-1".parse().unwrap());
    affinity
        .bind_account(&parent_headers, "acct-parent-alpha")
        .expect("bound");

    // Child subagent spawn carrying x-codex-parent-thread-id inherits parent's account.
    let mut child_headers = spawn_headers();
    child_headers.insert("authorization", "Bearer caller-A".parse().unwrap());
    child_headers.insert("x-codex-parent-thread-id", "thr-root-1".parse().unwrap());
    child_headers.insert("thread-id", "thr-child-1".parse().unwrap());
    assert_eq!(
        affinity.resolve_parent_account(&child_headers).as_deref(),
        Some("acct-parent-alpha")
    );

    // Grandchild inherits the same cohort account.
    let mut grandchild_headers = spawn_headers();
    grandchild_headers.insert("authorization", "Bearer caller-A".parse().unwrap());
    grandchild_headers.insert("x-codex-parent-thread-id", "thr-child-1".parse().unwrap());
    grandchild_headers.insert("thread-id", "thr-grandchild-1".parse().unwrap());
    assert_eq!(
        affinity
            .resolve_parent_account(&grandchild_headers)
            .as_deref(),
        Some("acct-parent-alpha")
    );

    // Different authenticated caller with identical thread ids CANNOT read caller-A's affinity.
    let mut other_caller = spawn_headers();
    other_caller.insert("authorization", "Bearer caller-B".parse().unwrap());
    other_caller.insert("x-codex-parent-thread-id", "thr-root-1".parse().unwrap());
    other_caller.insert("thread-id", "thr-child-1".parse().unwrap());
    assert_eq!(affinity.resolve_parent_account(&other_caller), None);
}

#[tokio::test]
async fn single_flight_quota_prefetch_coalesces_concurrent_spawns_to_one_lookup() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let prefetch = Arc::new(SingleFlightQuotaPrefetch::new(
        clock.clone(),
        DEFAULT_SUBAGENT_MODEL_FALLBACK_POLL_MS,
    ));
    let lookup_calls = Arc::new(AtomicUsize::new(0));
    let gate = Arc::new(Notify::new());
    let started = Arc::new(Notify::new());

    // Launch 16 concurrent subagent spawns via JoinSet (tracked task owner, no bare tokio::spawn).
    let mut tasks = tokio::task::JoinSet::new();
    for i in 0..16 {
        let p = prefetch.clone();
        let calls = lookup_calls.clone();
        let g = gate.clone();
        let s = started.clone();
        tasks.spawn(async move {
            p.maybe_prime(false, false, move || async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if i < 16 {
                    s.notify_one();
                }
                g.notified().await;
                true
            })
            .await
        });
    }

    // Wait until the single leader enters the lookup, yield so all 15 followers attach, then release.
    started.notified().await;
    tokio::time::sleep(Duration::from_millis(25)).await;
    gate.notify_waiters();

    let mut statuses = Vec::new();
    while let Some(res) = tasks.join_next().await {
        statuses.push(res.unwrap());
    }

    assert_eq!(
        lookup_calls.load(Ordering::SeqCst),
        1,
        "16 concurrent spawns must execute exactly 1 quota lookup"
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|&&s| s == PrefetchStatus::LeaderSuccess)
            .count(),
        1
    );
    assert_eq!(
        statuses
            .iter()
            .filter(|&&s| s == PrefetchStatus::CoalescedSuccess || s == PrefetchStatus::FreshCache)
            .count(),
        15
    );

    // Subsequent call within poll interval uses FreshCache without calling lookup again.
    let cached = prefetch.maybe_prime(false, false, || async { true }).await;
    assert_eq!(cached, PrefetchStatus::FreshCache);
    assert_eq!(lookup_calls.load(Ordering::SeqCst), 1);
}

#[test]
fn collab_surface_chain_dedupe_and_managed_defaults_ownership() {
    assert_eq!(
        detect_collab_surface(&[
            ToolDecl {
                name: "spawn_agent".into(),
                namespace: None,
            },
            ToolDecl {
                name: "send_message".into(),
                namespace: None,
            },
        ]),
        Some(CollabSurface::V2)
    );
    assert_eq!(
        detect_collab_surface(&[
            ToolDecl {
                name: "spawn_agent".into(),
                namespace: Some("collab".into()),
            },
            ToolDecl {
                name: "send_input".into(),
                namespace: None,
            },
        ]),
        Some(CollabSurface::V1)
    );

    let ns = BTreeSet::from(["WorkAcct".to_owned()]);
    let chain = build_subagent_model_chain(
        "WorkAcct/gpt-5.6",
        &["workacct/gpt-5.6".into(), "WorkAcct/GPT-5.6".into()],
        &["anthropic/claude".into()],
        &[],
        &ns,
    );
    assert_eq!(
        chain,
        vec!["WorkAcct/gpt-5.6", "workacct/gpt-5.6", "anthropic/claude"]
    );

    let updated = transform_managed_subagent_defaults(
        "[model]\nname = \"gpt-5.6\"\n",
        Some(&ManagedSubagentDefaults {
            model: "anthropic/claude".into(),
            reasoning_effort: Some("medium".into()),
        }),
    )
    .unwrap();
    assert!(updated.contains("default_subagent_model = \"anthropic/claude\""));

    // User-owned entry without opencodex marker is never overwritten.
    let conflict = transform_managed_subagent_defaults(
        "[agents]\ndefault_subagent_model = \"user/custom\"\n",
        Some(&ManagedSubagentDefaults {
            model: "anthropic/claude".into(),
            reasoning_effort: None,
        }),
    );
    assert!(conflict.is_err());

    // TOML: [[array]] exits [agents]; prefix keys don't false-conflict; None drops empty owned [agents].
    let cfg = "[agents]\ndefault_subagent_model_extra = \"keep\"\n[[mcp]]\nname = \"x\"\n";
    let added = transform_managed_subagent_defaults(
        cfg,
        Some(&ManagedSubagentDefaults {
            model: "gpt-5.6-codex".into(),
            reasoning_effort: None,
        }),
    )
    .unwrap();
    assert!(added.contains("default_subagent_model = \"gpt-5.6-codex\""));

    let owned = transform_managed_subagent_defaults(
        "foo = 1\n",
        Some(&ManagedSubagentDefaults {
            model: "gpt-5.6-codex".into(),
            reasoning_effort: None,
        }),
    )
    .unwrap();
    let cleared = transform_managed_subagent_defaults(&owned, None).unwrap();
    assert!(!cleared.contains("[agents]"));
    assert_eq!(cleared, "foo = 1\n");
}

#[tokio::test]
async fn single_flight_prefetch_recovers_after_failure_and_leader_cancellation() {
    let clock = Arc::new(ManualClock::new(1_700_000_000_000));
    let prefetch = Arc::new(SingleFlightQuotaPrefetch::new(clock, 60_000));
    let calls = Arc::new(AtomicUsize::new(0));

    // 1. Failed lookup returns Failed and allows immediate retry (no stale cache or poison).
    let s1 = prefetch
        .maybe_prime(false, false, || {
            let c = calls.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                false
            }
        })
        .await;
    assert_eq!(s1, PrefetchStatus::Failed);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // 2. Leader cancelled mid-flight wakes waiting follower with Failed and leaves slot clean.
    let started = Arc::new(Notify::new());
    let gate = Arc::new(Notify::new());
    let cancel_leader = Arc::new(Notify::new());

    let leader_branch = async {
        tokio::select! {
            _ = cancel_leader.notified() => PrefetchStatus::Skipped,
            res = prefetch.maybe_prime(false, false, || {
                let c = calls.clone();
                let st = started.clone();
                let gt = gate.clone();
                async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    st.notify_one();
                    gt.notified().await;
                    true
                }
            }) => res,
        }
    };
    let follower_branch = async {
        started.notified().await;
        let fut = prefetch.maybe_prime(false, false, || async { true });
        tokio::pin!(fut);
        // Poll follower until it registers on watch::Receiver, then cancel leader.
        let mut notified_cancel = false;
        loop {
            tokio::select! {
                status = &mut fut => break status,
                _ = tokio::time::sleep(Duration::from_millis(5)), if !notified_cancel => {
                    notified_cancel = true;
                    cancel_leader.notify_one();
                }
            }
        }
    };

    let (leader_res, follower_res) = tokio::join!(leader_branch, follower_branch);
    assert_eq!(leader_res, PrefetchStatus::Skipped);
    assert_eq!(follower_res, PrefetchStatus::Failed);

    // 3. Subsequent caller becomes fresh leader and succeeds cleanly.
    let s3 = prefetch
        .maybe_prime(false, false, || {
            let c = calls.clone();
            async move {
                c.fetch_add(1, Ordering::SeqCst);
                true
            }
        })
        .await;
    assert_eq!(s3, PrefetchStatus::LeaderSuccess);
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}
