use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

use ocx_host::catalog::CatalogModel;
use ocx_host::catalog::gather::{CatalogGatherer, ProviderGatherInput, ProviderOutcomeState};
use ocx_host::catalog::provider_fetch::{
    BoxFetchFuture, ProviderFetchError, ProviderFetchRequest, ProviderFetchResult, ProviderFetcher,
};
use ocx_host::secret::SecretString;

struct AuthorityAwareMockFetcher {
    calls: AtomicUsize,
}

impl AuthorityAwareMockFetcher {
    fn new() -> Self {
        Self {
            calls: AtomicUsize::new(0),
        }
    }
}

impl ProviderFetcher for AuthorityAwareMockFetcher {
    fn fetch_models<'a>(
        &'a self,
        request: &'a ProviderFetchRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFetchFuture<'a> {
        let base_url = request.base_url.clone();
        let key = request
            .api_key
            .as_ref()
            .map(|s| s.expose_secret().to_owned())
            .unwrap_or_default();
        let prov = request.provider_name.clone();
        self.calls.fetch_add(1, Ordering::SeqCst);
        Box::pin(async move {
            if base_url.contains("broken") || key == "bad-key" {
                return Err(ProviderFetchError::HttpStatus {
                    status: 401,
                    message: "unauthorized".to_owned(),
                });
            }
            let model_id = format!("{}-{}", base_url.trim_end_matches('/'), key);
            let mut model = CatalogModel::minimal(&prov, model_id);
            model.context_window = Some(200_000);
            Ok(ProviderFetchResult {
                models: vec![model],
                raw_count: 1,
                skipped_invalid_rows: 0,
            })
        })
    }
}

#[tokio::test]
async fn authority_change_invalidates_fresh_stale_and_cooldown_caches() {
    let fetcher = Arc::new(AuthorityAwareMockFetcher::new());
    let gatherer = CatalogGatherer::new(Arc::clone(&fetcher) as Arc<dyn ProviderFetcher>)
        .with_ttl_ms(60_000)
        .with_cooldown_ms(60_000);
    let cancel = CancellationToken::new();

    // 1. Initial gather under URL-1 + key-1.
    let mut p1 = ProviderGatherInput::new("acme", "openai-chat", "https://one.example.test/v1");
    p1.api_key = Some(SecretString::new("key-1".to_owned()));
    p1.configured_models = vec!["fallback-only".to_owned()];

    let r1 = gatherer
        .gather_routed_models(&[p1.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    assert!(
        r1.models
            .iter()
            .any(|m| m.id == "https://one.example.test/v1-key-1")
    );

    // 2. Identical authority hits fresh cache without another probe.
    let r1_cached = gatherer
        .gather_routed_models(&[p1.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 1);
    assert!(
        r1_cached
            .models
            .iter()
            .any(|m| m.id == "https://one.example.test/v1-key-1")
    );

    // 3. Changing base_url MUST invalidate cache and re-probe upstream.
    let mut p2 = p1.clone();
    p2.base_url = "https://two.example.test/v1".to_owned();
    let r2 = gatherer
        .gather_routed_models(&[p2.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        2,
        "changing base_url must invalidate cached models"
    );
    assert!(
        r2.models
            .iter()
            .any(|m| m.id == "https://two.example.test/v1-key-1")
    );
    assert!(
        !r2.models
            .iter()
            .any(|m| m.id == "https://one.example.test/v1-key-1")
    );

    // 4. Changing api_key MUST invalidate cache and re-probe upstream.
    let mut p3 = p2.clone();
    p3.api_key = Some(SecretString::new("key-2".to_owned()));
    let r3 = gatherer
        .gather_routed_models(&[p3.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        3,
        "changing api_key must invalidate cached models"
    );
    assert!(
        r3.models
            .iter()
            .any(|m| m.id == "https://two.example.test/v1-key-2")
    );

    // 5. Failed probe on a broken URL MUST NOT fall back to previous authority's stale models,
    //    and its failure cooldown MUST NOT block a subsequent valid authority.
    let mut p_broken = p3.clone();
    p_broken.base_url = "https://broken.example.test/v1".to_owned();
    let r_broken = gatherer
        .gather_routed_models(&[p_broken.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 4);
    assert_eq!(
        r_broken.provider_outcomes[0].state,
        ProviderOutcomeState::Degraded
    );
    assert!(
        !r_broken
            .models
            .iter()
            .any(|m| m.id == "https://two.example.test/v1-key-2"),
        "degraded fallback under a new authority must never serve prior authority's stale models"
    );
    assert_eq!(
        r_broken
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["fallback-only"]
    );

    // Same broken authority IS cooled down (no duplicate probe).
    let _ = gatherer
        .gather_routed_models(&[p_broken], &cancel)
        .await
        .unwrap();
    assert_eq!(fetcher.calls.load(Ordering::SeqCst), 4);

    // Switching to a fresh valid credential/URL MUST bypass the prior authority's cooldown.
    let mut p_recovered = p3;
    p_recovered.api_key = Some(SecretString::new("key-3".to_owned()));
    p_recovered.context_cap = Some(32_000);
    let r_rec = gatherer
        .gather_routed_models(&[p_recovered.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        5,
        "new authority must not be blocked by prior authority's cooldown"
    );
    assert_eq!(
        r_rec.provider_outcomes[0].state,
        ProviderOutcomeState::Authoritative
    );
    assert_eq!(
        r_rec
            .models
            .iter()
            .find(|m| m.id == "https://two.example.test/v1-key-3")
            .and_then(|m| m.context_window),
        Some(32_000)
    );

    // Clearing/raising context_cap MUST invalidate stale capped cached models.
    let mut p_uncapped = p_recovered;
    p_uncapped.context_cap = None;
    let r_uncapped = gatherer
        .gather_routed_models(&[p_uncapped.clone()], &cancel)
        .await
        .unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        6,
        "clearing context_cap must invalidate capped cached rows"
    );
    assert_eq!(
        r_uncapped
            .models
            .iter()
            .find(|m| m.id == "https://two.example.test/v1-key-3")
            .and_then(|m| m.context_window),
        Some(200_000)
    );

    // Toggling allow_private_network MUST invalidate authority/cooldown.
    let mut p_priv = p_uncapped;
    p_priv.allow_private_network = true;
    let _ = gatherer
        .gather_routed_models(&[p_priv], &cancel)
        .await
        .unwrap();
    assert_eq!(
        fetcher.calls.load(Ordering::SeqCst),
        7,
        "toggling allow_private_network must invalidate cached authority"
    );
}

struct GatedRaceFetcher {
    old_started: Arc<Notify>,
    release_old: Arc<Notify>,
    fail_old: bool,
    new_calls: AtomicUsize,
}

impl ProviderFetcher for GatedRaceFetcher {
    fn fetch_models<'a>(
        &'a self,
        request: &'a ProviderFetchRequest,
        _cancel: &'a CancellationToken,
    ) -> BoxFetchFuture<'a> {
        let base_url = request.base_url.clone();
        let prov = request.provider_name.clone();
        let old_started = Arc::clone(&self.old_started);
        let release_old = Arc::clone(&self.release_old);
        let fail_old = self.fail_old;
        let is_old = base_url.contains("old");
        if !is_old {
            self.new_calls.fetch_add(1, Ordering::SeqCst);
        }
        Box::pin(async move {
            if is_old {
                old_started.notify_one();
                release_old.notified().await;
                if fail_old {
                    return Err(ProviderFetchError::HttpStatus {
                        status: 500,
                        message: "old failed".to_owned(),
                    });
                }
                return Ok(ProviderFetchResult {
                    models: vec![CatalogModel::minimal(&prov, "stale-old-model")],
                    raw_count: 1,
                    skipped_invalid_rows: 0,
                });
            }
            Ok(ProviderFetchResult {
                models: vec![CatalogModel::minimal(&prov, "fresh-new-model")],
                raw_count: 1,
                skipped_invalid_rows: 0,
            })
        })
    }
}

#[tokio::test]
async fn stale_in_flight_probe_cannot_publish_or_cool_down_under_new_authority() {
    for fail_old in [false, true] {
        let old_started = Arc::new(Notify::new());
        let release_old = Arc::new(Notify::new());
        let fetcher = Arc::new(GatedRaceFetcher {
            old_started: Arc::clone(&old_started),
            release_old: Arc::clone(&release_old),
            fail_old,
            new_calls: AtomicUsize::new(0),
        });
        let gatherer = Arc::new(
            CatalogGatherer::new(Arc::clone(&fetcher) as Arc<dyn ProviderFetcher>)
                .with_ttl_ms(60_000)
                .with_cooldown_ms(60_000),
        );

        let mut old_prov =
            ProviderGatherInput::new("acme", "openai-chat", "https://old.example.test/v1");
        old_prov.api_key = Some(SecretString::new("key-old".to_owned()));
        let mut new_prov =
            ProviderGatherInput::new("acme", "openai-chat", "https://new.example.test/v1");
        new_prov.api_key = Some(SecretString::new("key-new".to_owned()));

        let g_old = Arc::clone(&gatherer);
        let p_old = vec![old_prov];
        #[expect(
            clippy::disallowed_methods,
            reason = "Test spawns a concurrent stale in-flight probe and awaits its handle before return"
        )]
        let old_handle = tokio::spawn(async move {
            let cancel = CancellationToken::new();
            g_old.gather_routed_models(&p_old, &cancel).await.unwrap()
        });

        old_started.notified().await;

        // While old probe is in-flight, new authority completes and publishes.
        let cancel = CancellationToken::new();
        let new_res = gatherer
            .gather_routed_models(&[new_prov.clone()], &cancel)
            .await
            .unwrap();
        assert_eq!(
            new_res.provider_outcomes[0].state,
            ProviderOutcomeState::Authoritative
        );
        assert!(new_res.provider_outcomes[0].observed_fresh);
        assert_eq!(fetcher.new_calls.load(Ordering::SeqCst), 1);

        // Now release stale in-flight old probe.
        release_old.notify_one();
        let old_res = old_handle.await.unwrap();
        assert!(
            !old_res.provider_outcomes[0].observed_fresh,
            "stale in-flight probe (fail_old={fail_old}) must not commit under new authority"
        );
        assert_eq!(
            old_res.provider_outcomes[0].state,
            ProviderOutcomeState::Degraded
        );

        // Subsequent gather under new authority must still hit fresh-new-model from cache (no clobber, no cooldown).
        let after = gatherer
            .gather_routed_models(&[new_prov], &cancel)
            .await
            .unwrap();
        assert_eq!(fetcher.new_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            after.provider_outcomes[0].state,
            ProviderOutcomeState::Authoritative
        );
        assert_eq!(
            after
                .models
                .iter()
                .map(|m| m.id.as_str())
                .collect::<Vec<_>>(),
            vec!["fresh-new-model"]
        );
    }
}

#[tokio::test]
async fn stale_probe_finishing_before_new_in_flight_probe_is_still_fenced() {
    struct DualGatedFetcher {
        old_started: Arc<Notify>,
        new_started: Arc<Notify>,
        release_old: Arc<Notify>,
        release_new: Arc<Notify>,
    }
    impl ProviderFetcher for DualGatedFetcher {
        fn fetch_models<'a>(
            &'a self,
            request: &'a ProviderFetchRequest,
            _cancel: &'a CancellationToken,
        ) -> BoxFetchFuture<'a> {
            let is_old = request.base_url.contains("old");
            let prov = request.provider_name.clone();
            let old_started = Arc::clone(&self.old_started);
            let new_started = Arc::clone(&self.new_started);
            let release_old = Arc::clone(&self.release_old);
            let release_new = Arc::clone(&self.release_new);
            Box::pin(async move {
                if is_old {
                    old_started.notify_one();
                    release_old.notified().await;
                    Ok(ProviderFetchResult {
                        models: vec![CatalogModel::minimal(&prov, "stale-old")],
                        raw_count: 1,
                        skipped_invalid_rows: 0,
                    })
                } else {
                    new_started.notify_one();
                    release_new.notified().await;
                    Ok(ProviderFetchResult {
                        models: vec![CatalogModel::minimal(&prov, "authoritative-new")],
                        raw_count: 1,
                        skipped_invalid_rows: 0,
                    })
                }
            })
        }
    }

    let old_started = Arc::new(Notify::new());
    let new_started = Arc::new(Notify::new());
    let release_old = Arc::new(Notify::new());
    let release_new = Arc::new(Notify::new());
    let gatherer = Arc::new(
        CatalogGatherer::new(Arc::new(DualGatedFetcher {
            old_started: Arc::clone(&old_started),
            new_started: Arc::clone(&new_started),
            release_old: Arc::clone(&release_old),
            release_new: Arc::clone(&release_new),
        }))
        .with_ttl_ms(60_000),
    );

    let old_prov = ProviderGatherInput::new("acme", "openai-chat", "https://old.example.test/v1");
    let new_prov = ProviderGatherInput::new("acme", "openai-chat", "https://new.example.test/v1");

    let g1 = Arc::clone(&gatherer);
    let p1 = vec![old_prov];
    #[expect(
        clippy::disallowed_methods,
        reason = "Test spawns old in-flight probe and awaits its handle before return"
    )]
    let h1 = tokio::spawn(async move {
        g1.gather_routed_models(&p1, &CancellationToken::new())
            .await
            .unwrap()
    });
    old_started.notified().await;

    let g2 = Arc::clone(&gatherer);
    let p2 = vec![new_prov];
    #[expect(
        clippy::disallowed_methods,
        reason = "Test spawns new in-flight probe and awaits its handle before return"
    )]
    let h2 = tokio::spawn(async move {
        g2.gather_routed_models(&p2, &CancellationToken::new())
            .await
            .unwrap()
    });
    new_started.notified().await;

    release_old.notify_one();
    let old_res = h1.await.unwrap();
    assert!(!old_res.provider_outcomes[0].observed_fresh);
    assert_eq!(
        old_res.provider_outcomes[0].state,
        ProviderOutcomeState::Degraded
    );

    release_new.notify_one();
    let new_res = h2.await.unwrap();
    assert!(new_res.provider_outcomes[0].observed_fresh);
    assert_eq!(
        new_res.provider_outcomes[0].state,
        ProviderOutcomeState::Authoritative
    );
    assert_eq!(
        new_res
            .models
            .iter()
            .map(|m| m.id.as_str())
            .collect::<Vec<_>>(),
        vec!["authoritative-new"]
    );
}
