//! PRD P15-08, P15-09, and P15-10 integration tests:
//! - Storage-order-preserving unified selector, RR cursor non-mutation on `has_remaining`,
//!   priority tiers, failover/account caps, `anthropic2` & SIWC strict exclusion.
//! - Codex/ChatGPT usage scoring, escalating avoid-windows (`30s/2m/10m/30m`),
//!   15m hard block / 6h avoid cap, single-slot RAII probe lease, native `__main__` pinning.
//! - Anthropic family-specific limits, 18-account cap ONLY on 5h/7d `rejected`,
//!   local CLI background exclusion, and `anthropic2` Pool 2 strict isolation.

use std::collections::{BTreeMap, BTreeSet};

use ocx_host::account_pool::anthropic::{
    ANTHROPIC_PROVEN_SPENT_WINDOW_MAX_ACCOUNTS, AnthropicAccount, AnthropicAccountQuota,
    AnthropicCredentialSource, AnthropicInstance, AnthropicModelFamily, AnthropicPoolRouter,
    AnthropicQuotaWindow, AnthropicRateLimitHeaders, AnthropicRateLimitKind,
    anthropic_effective_failover_limit, anthropic_model_family, classify_anthropic_429,
};
use ocx_host::account_pool::codex::{
    CODEX_MAX_QUOTA_AVOID_MS, CODEX_MAX_QUOTA_COOLDOWN_MS, CODEX_MAX_RESET_DERIVED_COOLDOWN_MS,
    CODEX_QUOTA_PROBE_INTERVAL_MS, CODEX_TRANSIENT_SOFT_AVOID_ESCALATION_MS,
    CODEX_UNKNOWN_USAGE_SCORE, CodexAccountCandidate, CodexCooldownSource, CodexForbiddenDenial,
    CodexOutcomeClass, CodexPoolHealthStore, CodexPoolPolicy, CodexQuotaScope, CodexQuotaSnapshot,
    CodexSpendableCredits, CodexUnusableReason, CodexUpstreamOutcome, MAIN_CODEX_ACCOUNT_ID,
    classify_codex_upstream_outcome, codex_account_unusable_reason, compute_codex_quota_cooldown,
    compute_codex_usage_score, select_codex_account, shares_active_codex_selection,
};
use ocx_host::account_pool::policy::{
    CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED, FailoverBudgetError,
    GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST, GENERIC_OAUTH_MAX_FAILOVERS_PER_REQUEST,
    PoolFailoverBudget, SiwcAuthKind, SiwcPolicyInput, SiwcPolicyVerdict, SiwcSelectionMode,
    SiwcSelectionTrigger, evaluate_siwc_rotation_policy, generic_pool_key, select_priority_tier,
};
use ocx_host::account_pool::select::{
    ExhaustedReason, PoolAccount, PoolKernel, PoolSelectionOutcome, PoolSelectionRequest,
    PoolStrategy, SelectionReason,
};

const T0: u64 = 1_770_000_000_000;

fn acct(id: &str, frac: Option<f64>) -> PoolAccount {
    let mut a = PoolAccount::new(id);
    a.remaining_fraction = frac;
    a
}

#[test]
fn p15_08_storage_order_never_sorted_and_has_remaining_does_not_advance_rr() {
    let accounts = vec![
        acct("z-acct", Some(0.5)),
        acct("a-acct", Some(0.5)),
        acct("m-acct", Some(0.5)),
    ];
    let req = PoolSelectionRequest::new(PoolStrategy::RoundRobin, accounts.clone(), T0);
    let mut kernel = PoolKernel::new();
    let key = generic_pool_key("gemini", None);

    // Repeated read-only `has_remaining` and `peek_round_robin` calls never advance cursor.
    let ids: Vec<String> = accounts.iter().map(|a| a.id.clone()).collect();
    for _ in 0..5 {
        assert!(kernel.has_remaining(&key, &req));
        assert_eq!(
            kernel.peek_round_robin(&key, &ids, 1, None).as_deref(),
            Some("z-acct")
        );
    }

    // Actual selections walk exact storage order: z -> a -> m -> z.
    let mut picks = Vec::new();
    for _ in 0..4 {
        match kernel.select(&key, &req) {
            PoolSelectionOutcome::Selected {
                account_id,
                reason: SelectionReason::RoundRobin,
            } => picks.push(account_id),
            other => panic!("expected round-robin selection, got {other:?}"),
        }
    }
    assert_eq!(picks, vec!["z-acct", "a-acct", "m-acct", "z-acct"]);

    // Least-used tie-breaking also preserves storage order (never sorts alphabetically).
    let lu_req = PoolSelectionRequest::new(PoolStrategy::LeastUsed, accounts, T0);
    assert_eq!(
        kernel.select(&key, &lu_req),
        PoolSelectionOutcome::Selected {
            account_id: "z-acct".to_owned(),
            reason: SelectionReason::LeastUsed,
        }
    );
}

#[test]
fn p15_08_strategies_sticky_fill_first_least_used_reset_first_and_pinned() {
    let mut kernel = PoolKernel::new();

    // Sticky-cache stays on current until unavailable, then advances in storage order.
    let mut z = acct("z", Some(0.8));
    let mut a = acct("a", Some(0.8));
    let m = acct("m", Some(0.8));
    let mut req = PoolSelectionRequest::new(
        PoolStrategy::StickyCache,
        vec![z.clone(), a.clone(), m.clone()],
        T0,
    );
    req.current_account_id = Some("a".to_owned());
    assert_eq!(
        kernel.select("sticky", &req),
        PoolSelectionOutcome::Selected {
            account_id: "a".to_owned(),
            reason: SelectionReason::Sticky,
        }
    );
    a.cooldown_until_ms = Some(T0 + 60_000);
    req.accounts = vec![z.clone(), a.clone(), m.clone()];
    assert_eq!(
        kernel.select("sticky", &req),
        PoolSelectionOutcome::Selected {
            account_id: "m".to_owned(),
            reason: SelectionReason::NextInOrder,
        }
    );

    // Fill-first switches away when current crosses auto_switch_threshold (80% used -> 0.2 left).
    z.remaining_fraction = Some(0.15);
    a.cooldown_until_ms = None;
    a.remaining_fraction = Some(0.70);
    let mut ff_req = PoolSelectionRequest::new(
        PoolStrategy::FillFirst,
        vec![z.clone(), a.clone(), m.clone()],
        T0,
    );
    ff_req.current_account_id = Some("z".to_owned());
    assert_eq!(
        kernel.select("ff", &ff_req),
        PoolSelectionOutcome::Selected {
            account_id: "a".to_owned(),
            reason: SelectionReason::FillFirst,
        }
    );

    // Reset-first picks earliest future reset_at_ms among available accounts.
    let mut r1 = acct("r1", Some(0.6));
    r1.reset_at_ms = Some(T0 + 3_600_000);
    let mut r2 = acct("r2", Some(0.4));
    r2.reset_at_ms = Some(T0 + 600_000);
    let rf_req = PoolSelectionRequest::new(PoolStrategy::ResetFirst, vec![r1, r2], T0);
    assert_eq!(
        kernel.select("rf", &rf_req),
        PoolSelectionOutcome::Selected {
            account_id: "r2".to_owned(),
            reason: SelectionReason::ResetFirst,
        }
    );

    // Pinned ignores cooldown/quota readings and stays pinned; only tried/open-circuit stops it.
    let mut p_acct = acct("pin-me", Some(0.0));
    p_acct.cooldown_until_ms = Some(T0 + 60_000);
    let mut p_req = PoolSelectionRequest::new(
        PoolStrategy::Pinned,
        vec![p_acct, acct("other", Some(1.0))],
        T0,
    );
    p_req.pinned_account_id = Some("pin-me".to_owned());
    assert_eq!(
        kernel.select("pin", &p_req),
        PoolSelectionOutcome::Selected {
            account_id: "pin-me".to_owned(),
            reason: SelectionReason::Pinned,
        }
    );

    // Elapsed reset_at_ms refills a 0.0 reading so has_headroom & fill-first keep the account.
    let mut refilled = acct("refilled", Some(0.0));
    refilled.reset_at_ms = Some(T0 - 1_000);
    assert!(refilled.has_headroom(T0, 80));
    let mut ref_req = PoolSelectionRequest::new(
        PoolStrategy::FillFirst,
        vec![refilled, acct("backup", Some(0.9))],
        T0,
    );
    ref_req.current_account_id = Some("refilled".to_owned());
    assert_eq!(
        kernel.select("refill", &ref_req),
        PoolSelectionOutcome::Selected {
            account_id: "refilled".to_owned(),
            reason: SelectionReason::FillFirst,
        }
    );
}

#[test]
fn p15_08_priority_tiers_caps_and_strict_exclusions() {
    let ids: Vec<String> = ["z", "a", "m"].into_iter().map(str::to_owned).collect();
    let prio = |id: &str| match id {
        "z" => 10,
        "a" => 5,
        _ => 5,
    };
    // Highest tier with headroom wins.
    assert_eq!(
        select_priority_tier(&ids, prio, |id| id == "z", None),
        vec!["z"]
    );
    // When all tiers are exhausted, returns input unchanged in exact storage order.
    assert_eq!(
        select_priority_tier(&ids, prio, |_| false, None),
        vec!["z", "a", "m"]
    );

    // 3 failover hops cap and 6 accounts per request cap.
    let mut budget = PoolFailoverBudget::default();
    assert_eq!(
        budget.max_failovers(),
        GENERIC_OAUTH_MAX_FAILOVERS_PER_REQUEST
    );
    assert_eq!(
        budget.max_accounts(),
        GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST
    );
    assert!(budget.record_attempt("a1", false).is_ok());
    assert!(budget.record_attempt("a2", true).is_ok());
    assert!(budget.record_attempt("a3", true).is_ok());
    assert!(budget.record_attempt("a4", true).is_ok());
    assert_eq!(
        budget.record_attempt("a5", true),
        Err(FailoverBudgetError::FailoverLimitReached)
    );

    let mut wide_budget = PoolFailoverBudget::new(10, GENERIC_OAUTH_MAX_ACCOUNTS_PER_REQUEST);
    for i in 0..6 {
        assert!(
            wide_budget
                .record_attempt(format!("acc-{i}"), i > 0)
                .is_ok()
        );
    }
    assert_eq!(
        wide_budget.record_attempt("acc-6", true),
        Err(FailoverBudgetError::AccountCapReached)
    );

    // Strict exclusion of anthropic2, anthropic, openai, and codex-app-server (SIWC).
    let mut kernel = PoolKernel::new();
    let req = PoolSelectionRequest::new(
        PoolStrategy::StickyCache,
        vec![acct("a1", Some(1.0)), acct("a2", Some(1.0))],
        T0,
    );
    for excluded in ["anthropic2", "anthropic", "openai", "codex-app-server"] {
        assert_eq!(
            kernel.select_generic_oauth(excluded, Some("oauth"), false, excluded, &req),
            PoolSelectionOutcome::Exhausted {
                reason: ExhaustedReason::ProviderExcluded,
                retry_at_ms: None,
            }
        );
    }
    assert!(matches!(
        kernel.select_generic_oauth("gemini", Some("oauth"), false, "generic:gemini", &req),
        PoolSelectionOutcome::Selected { .. }
    ));

    // D8 SIWC fail-closed guard refuses auto-rotation, pool fallback, and invalid/default slugs.
    for bad_name in [
        "default",
        ".hidden",
        "Bad_Name",
        "a12345678901234567890123456789012",
    ] {
        let bad = evaluate_siwc_rotation_policy(&SiwcPolicyInput {
            auth_kind: SiwcAuthKind::ChatGptSiwc,
            selection_mode: SiwcSelectionMode::Manual,
            profile_name: Some(bad_name.to_owned()),
            candidate_profiles: vec![bad_name.to_owned()],
            triggered_by: Some(SiwcSelectionTrigger::UserSelected),
            allow_openai_codex_pool_fallback: false,
        });
        assert!(matches!(bad, SiwcPolicyVerdict::Refused(_)), "{bad_name}");
    }
    let verdict = evaluate_siwc_rotation_policy(&SiwcPolicyInput {
        auth_kind: SiwcAuthKind::ChatGptSiwc,
        selection_mode: SiwcSelectionMode::AutoRotate,
        profile_name: Some("work".to_owned()),
        candidate_profiles: vec!["work".to_owned(), "personal".to_owned()],
        triggered_by: Some(SiwcSelectionTrigger::RateLimit),
        allow_openai_codex_pool_fallback: false,
    });
    match verdict {
        SiwcPolicyVerdict::Refused(r) => {
            assert_eq!(r.status, 403);
            assert_eq!(r.code, CODEX_APP_SERVER_SIWC_ROTATION_BLOCKED);
        }
        other => panic!("expected SIWC refusal, got {other:?}"),
    }
}

#[test]
fn p15_09_codex_scoring_escalating_avoid_caps_raii_probe_and_main_pinning() {
    // Scoring: unknown = 101, spendable credits cap at 99, elapsed short window ignored.
    assert_eq!(
        compute_codex_usage_score(None, T0, false),
        CODEX_UNKNOWN_USAGE_SCORE
    );
    let snap = CodexQuotaSnapshot {
        weekly_percent: Some(100.0),
        monthly_percent: None,
        short_percent: Some(100.0),
        short_reset_at_ms: Some(T0 - 1_000),
        short_observed_at_ms: Some(T0 - 2_000),
        credits: Some(CodexSpendableCredits {
            has_credits: true,
            unlimited: false,
            balance: Some(12.5),
            overage_limit_reached: false,
            allowed: Some(true),
            observed_at_ms: T0 - 10_000,
        }),
        is_thirty_day_only_plan: false,
    };
    assert_eq!(compute_codex_usage_score(Some(&snap), T0, false), 100.0);
    assert_eq!(compute_codex_usage_score(Some(&snap), T0, true), 99.0);

    // Outcome classification.
    assert_eq!(
        classify_codex_upstream_outcome(
            CodexUpstreamOutcome::HttpStatus(403),
            Some(CodexForbiddenDenial::Workspace)
        ),
        CodexOutcomeClass::Workspace
    );
    assert_eq!(
        classify_codex_upstream_outcome(CodexUpstreamOutcome::HttpStatus(429), None),
        CodexOutcomeClass::Quota
    );

    // Cooldown math: reset-derived hard block max 15m, avoid window max 6h, Retry-After max 24h.
    let reset_10h = T0 + 10 * 60 * 60_000;
    let cd = compute_codex_quota_cooldown(None, &[reset_10h], T0);
    assert_eq!(cd.source, CodexCooldownSource::ResetDerived);
    assert_eq!(
        cd.hard_block_until_ms,
        T0 + CODEX_MAX_RESET_DERIVED_COOLDOWN_MS
    );
    assert_eq!(cd.avoid_until_ms, T0 + CODEX_MAX_QUOTA_AVOID_MS);

    let ra_cd = compute_codex_quota_cooldown(Some("999999"), &[], T0);
    assert_eq!(ra_cd.source, CodexCooldownSource::RetryAfter);
    assert_eq!(ra_cd.hard_block_until_ms, T0 + CODEX_MAX_QUOTA_COOLDOWN_MS);

    // Retry-After: 0 and past IMF-fixdates fall through to ResetDerived/Default (not 1ms).
    let zero_ra_cd = compute_codex_quota_cooldown(Some("0"), &[reset_10h], T0);
    assert_eq!(zero_ra_cd.source, CodexCooldownSource::ResetDerived);
    assert_eq!(
        zero_ra_cd.hard_block_until_ms,
        T0 + CODEX_MAX_RESET_DERIVED_COOLDOWN_MS
    );
    let past_date_cd = compute_codex_quota_cooldown(Some("Thu, 01 Jan 1970 00:00:00 GMT"), &[], T0);
    assert_eq!(past_date_cd.source, CodexCooldownSource::Default);
    assert_eq!(past_date_cd.hard_block_until_ms, T0 + 60_000);

    // Escalating soft-avoid windows: 30s -> 2m -> 10m -> 30m (clamped).
    let health = CodexPoolHealthStore::new();
    assert!(health.record_transient_failure("acct-a", 3, T0).is_none());
    assert!(
        health
            .record_transient_failure("acct-a", 3, T0 + 1_000)
            .is_none()
    );
    let mut observed_windows = Vec::new();
    for (idx, expected) in CODEX_TRANSIENT_SOFT_AVOID_ESCALATION_MS.iter().enumerate() {
        let now = T0 + 2_000 + (idx as u64) * 1_000;
        let until = health
            .record_transient_failure("acct-a", 3, now)
            .expect("avoid window must engage");
        // Verify escalating duration from `now` (or carried max).
        assert!(until >= now + *expected);
        observed_windows.push(until - now);
    }
    assert_eq!(observed_windows[0], 30_000);
    assert_eq!(observed_windows[1], 120_000);
    assert_eq!(observed_windows[2], 600_000);
    assert_eq!(observed_windows[3], 1_800_000);

    // Single probe lease slot + RAII release on drop/cancel.
    health.record_quota_refusal("acct-p", CodexQuotaScope::Shared, None, &[reset_10h], T0);
    assert!(!health.can_acquire_probe("acct-p", CodexQuotaScope::Shared, T0 + 1_000));
    let probe_t = T0 + CODEX_QUOTA_PROBE_INTERVAL_MS;
    {
        let lease1 = health
            .try_acquire_probe_lease("acct-p", CodexQuotaScope::Shared, probe_t)
            .expect("first probe lease acquires slot");
        // Second caller is strictly blocked while lease1 is live.
        assert!(
            health
                .try_acquire_probe_lease("acct-p", CodexQuotaScope::Shared, probe_t + 1)
                .is_none()
        );
        assert!(lease1.lease_id() > 0);
        // Dropping `lease1` simulates cancel/disconnect without settling.
    }
    // Slot is immediately released after RAII drop; next probe at interval+5m acquires and recovers.
    let lease2 = health
        .try_acquire_probe_lease(
            "acct-p",
            CodexQuotaScope::Shared,
            probe_t + CODEX_QUOTA_PROBE_INTERVAL_MS,
        )
        .expect("slot released after RAII drop");
    assert!(lease2.settle_recovered(probe_t + CODEX_QUOTA_PROBE_INTERVAL_MS + 10));
    assert!(
        !health
            .get("acct-p", CodexQuotaScope::Shared)
            .unwrap()
            .is_hard_cooled(probe_t)
    );

    // Native `__main__` pinning rule & request-owned credential isolation.
    let main_cand = CodexAccountCandidate {
        id: MAIN_CODEX_ACCOUNT_ID.to_owned(),
        has_credential: true,
        priority: 0,
        quota: Some(CodexQuotaSnapshot {
            weekly_percent: Some(50.0),
            ..Default::default()
        }),
        ..Default::default()
    };
    let high_prio = CodexAccountCandidate {
        id: "acct-high".to_owned(),
        has_credential: true,
        priority: 50,
        quota: Some(CodexQuotaSnapshot {
            weekly_percent: Some(5.0),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut policy = CodexPoolPolicy {
        pinned_account_id: Some(MAIN_CODEX_ACCOUNT_ID.to_owned()),
        request_owned_main_credential: true,
        ..Default::default()
    };
    assert!(!shares_active_codex_selection(
        MAIN_CODEX_ACCOUNT_ID,
        &policy
    ));
    assert!(shares_active_codex_selection("acct-high", &policy));

    let picked = select_codex_account(
        &[main_cand.clone(), high_prio.clone()],
        &health,
        &policy,
        CodexQuotaScope::Shared,
        &BTreeSet::new(),
        T0,
    );
    assert_eq!(picked.as_deref(), Some(MAIN_CODEX_ACCOUNT_ID));

    // If pool_only is set without explicit selector, __main__ is unusable.
    policy.pool_only = true;
    assert_eq!(
        codex_account_unusable_reason(&main_cand, &policy, &BTreeSet::new()),
        Some(CodexUnusableReason::PoolOnly)
    );
}

#[test]
fn p15_10_anthropic_family_limits_18_cap_cli_background_and_pool2_isolation() {
    assert_eq!(
        anthropic_model_family(Some("anthropic/claude-opus-4-6")),
        Some(AnthropicModelFamily::Opus)
    );
    assert_eq!(
        anthropic_model_family(Some("claude-sonnet-4-5")),
        Some(AnthropicModelFamily::Sonnet)
    );
    assert_eq!(
        anthropic_model_family(Some("claude-fable-5-preview")),
        Some(AnthropicModelFamily::Fable)
    );
    assert_eq!(anthropic_model_family(Some("claude-haiku-4-5")), None);

    // 18-account cap activates ONLY when 5h or 7d unified window explicitly reports `rejected`.
    let hdr_5h = AnthropicRateLimitHeaders::new()
        .with_header("anthropic-ratelimit-unified-5h-status", "rejected");
    let hdr_7d = AnthropicRateLimitHeaders::new()
        .with_header("anthropic-ratelimit-unified-7d-status", "rejected");
    let hdr_family = AnthropicRateLimitHeaders::new()
        .with_header("anthropic-ratelimit-unified-7d_oi-status", "rejected");
    let hdr_generic = AnthropicRateLimitHeaders::new()
        .with_header("anthropic-ratelimit-unified-status", "rejected");
    let hdr_retry = AnthropicRateLimitHeaders::new().with_header("retry-after", "30");

    assert_eq!(
        anthropic_effective_failover_limit(25, 3, &hdr_5h),
        ANTHROPIC_PROVEN_SPENT_WINDOW_MAX_ACCOUNTS - 1
    );
    assert_eq!(anthropic_effective_failover_limit(10, 3, &hdr_7d), 9);
    assert_eq!(anthropic_effective_failover_limit(25, 3, &hdr_family), 3);
    assert_eq!(anthropic_effective_failover_limit(25, 3, &hdr_generic), 3);
    assert_eq!(anthropic_effective_failover_limit(25, 3, &hdr_retry), 3);
    assert_eq!(
        classify_anthropic_429(&hdr_family, T0),
        AnthropicRateLimitKind::FamilyQuota
    );
    assert_eq!(
        classify_anthropic_429(&hdr_retry, T0),
        AnthropicRateLimitKind::TransientRate
    );
    let hdr_zero = AnthropicRateLimitHeaders::new().with_header("retry-after", "0");
    assert_eq!(
        classify_anthropic_429(&hdr_zero, T0),
        AnthropicRateLimitKind::RequestScopedUnknown
    );

    let cli_p1 = AnthropicAccount {
        id: "cli-1".to_owned(),
        instance: AnthropicInstance::Primary,
        credential_source: AnthropicCredentialSource::LocalCli,
        credential_generation: "g1".to_owned(),
        expires_at_ms: T0 + 3_600_000,
        paused: false,
        needs_reauth: false,
        priority: 0,
        quota: Some(AnthropicAccountQuota {
            five_hour_percent: Some(5.0),
            weekly_percent: Some(5.0),
            family_weekly_percent: BTreeMap::new(),
        }),
    };
    let oauth_p1 = AnthropicAccount {
        id: "oauth-1".to_owned(),
        instance: AnthropicInstance::Primary,
        credential_source: AnthropicCredentialSource::OAuth,
        credential_generation: "g1".to_owned(),
        expires_at_ms: T0 + 3_600_000,
        paused: false,
        needs_reauth: false,
        priority: 0,
        quota: Some(AnthropicAccountQuota {
            five_hour_percent: Some(25.0),
            weekly_percent: Some(25.0),
            family_weekly_percent: BTreeMap::new(),
        }),
    };
    let oauth_p2 = AnthropicAccount {
        id: "pool2-1".to_owned(),
        instance: AnthropicInstance::Pool2,
        credential_source: AnthropicCredentialSource::OAuth,
        credential_generation: "g2".to_owned(),
        expires_at_ms: T0 + 3_600_000,
        paused: false,
        needs_reauth: false,
        priority: 0,
        quota: Some(AnthropicAccountQuota {
            five_hour_percent: Some(1.0),
            weekly_percent: Some(1.0),
            family_weekly_percent: BTreeMap::new(),
        }),
    };
    let cli_p2 = AnthropicAccount {
        id: "pool2-cli".to_owned(),
        instance: AnthropicInstance::Pool2,
        credential_source: AnthropicCredentialSource::LocalCli,
        credential_generation: "g2".to_owned(),
        expires_at_ms: T0 + 3_600_000,
        paused: false,
        needs_reauth: false,
        priority: 0,
        quota: None,
    };

    let all = vec![cli_p1.clone(), oauth_p1.clone(), oauth_p2.clone(), cli_p2];
    let mut p1_router = AnthropicPoolRouter::new(AnthropicInstance::Primary);
    let p2_router = AnthropicPoolRouter::new(AnthropicInstance::Pool2);

    // Foreground Pool 1 picks lowest usage (cli-1 = 5%), ignoring Pool 2 (1%).
    assert_eq!(
        p1_router
            .pick_lowest_usage(
                &all,
                Some("cli-1"),
                Some("claude-opus-4-6"),
                AnthropicQuotaWindow::MaxUtilization,
                80,
                false,
                &BTreeSet::new(),
                T0,
            )
            .as_deref(),
        Some("cli-1")
    );
    // Background Pool 1 strictly excludes local CLI account -> picks oauth-1.
    assert_eq!(
        p1_router
            .pick_lowest_usage(
                &all,
                Some("cli-1"),
                Some("claude-opus-4-6"),
                AnthropicQuotaWindow::MaxUtilization,
                80,
                true,
                &BTreeSet::new(),
                T0,
            )
            .as_deref(),
        Some("oauth-1")
    );
    // Pool 2 strictly isolates from Pool 1 AND excludes local CLI even in foreground.
    let p2_eligible: Vec<&str> = p2_router
        .eligible_accounts(
            &all,
            None,
            Some("claude-opus-4-6"),
            false,
            &BTreeSet::new(),
            T0,
        )
        .into_iter()
        .map(|a| a.id.as_str())
        .collect();
    assert_eq!(p2_eligible, vec!["pool2-1"]);

    // Family-specific 429 on Opus blocks cli-1 for Opus only, NOT for Sonnet.
    let (kind, hard_cd) =
        p1_router.record_refusal(&cli_p1, 429, &hdr_family, Some("claude-opus-4-6"), T0);
    assert_eq!(kind, Some(AnthropicRateLimitKind::FamilyQuota));
    assert!(!hard_cd);
    assert!(p1_router.is_family_rejected(&cli_p1, Some("claude-opus-4-6"), T0 + 1_000));
    assert!(!p1_router.is_family_rejected(&cli_p1, Some("claude-sonnet-4-5"), T0 + 1_000));

    // SharedQuota with Retry-After: 0 falls back to default 60s cooldown (not 1ms),
    // and shorter TransientRate pauses never shorten an active longer pause.
    let hdr_5h_zero = AnthropicRateLimitHeaders::new()
        .with_header("anthropic-ratelimit-unified-5h-status", "rejected")
        .with_header("retry-after", "0");
    assert_eq!(
        p1_router.record_refusal(&oauth_p1, 429, &hdr_5h_zero, None, T0),
        (Some(AnthropicRateLimitKind::SharedQuota), true)
    );
    assert!(p1_router.is_cooled(&oauth_p1.id, T0 + 30_000));
    let hdr_long = AnthropicRateLimitHeaders::new().with_header("retry-after", "30");
    let hdr_short = AnthropicRateLimitHeaders::new()
        .with_header("anthropic-ratelimit-unified-status", "allowed")
        .with_header("retry-after", "0");
    p1_router.record_refusal(&cli_p1, 429, &hdr_long, None, T0);
    p1_router.record_refusal(&cli_p1, 429, &hdr_short, None, T0 + 1_000);
    assert!(p1_router.is_rate_paused(&cli_p1, T0 + 20_000));
}
