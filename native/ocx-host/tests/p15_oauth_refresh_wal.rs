#![forbid(unsafe_code)]

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ocx_host::oauth_refresh::chatgpt::{ChatGptRefreshConfig, refresh_chatgpt_token};
use ocx_host::oauth_refresh::coordinator::{
    AccountPoolStore, AccountSlotKey, GrantWalStore, RefreshCoordinator, RefreshOutcome,
    is_valid_grant_hash,
};
use ocx_host::oauth_refresh::transport::{
    BoxFuture, OAuthHttpRequest, OAuthHttpResponse, OAuthHttpTransport, TransportError,
};
use ocx_host::oauth_refresh::{
    OAuthCredentials, OAuthProviderId, RefreshError, RotatedTokenNotice, credential_grant_hash,
};
use ocx_host::secret::SecretString;
use ocx_host::security::generate_uuid_v4;

struct QueueTr(
    AtomicUsize,
    Mutex<VecDeque<Result<OAuthHttpResponse, TransportError>>>,
);

impl OAuthHttpTransport for QueueTr {
    fn send(
        &self,
        _req: OAuthHttpRequest,
    ) -> BoxFuture<'_, Result<OAuthHttpResponse, TransportError>> {
        self.0.fetch_add(1, Ordering::SeqCst);
        let next = self
            .1
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(Err(TransportError::Ambiguous("unexpected extra call")));
        Box::pin(async move { next })
    }
}

#[test]
fn disk_wal_persists_dispatched_rotated_and_retired_across_restarts() {
    let dir = std::env::temp_dir().join(format!("ocx-wal-test-{}", generate_uuid_v4().unwrap()));
    let issuer = "https://portal.nousresearch.com";
    let rt1 = SecretString::new("rt-nous-crash-secret-canary-1");
    let grant1 = credential_grant_hash(issuer, &rt1);
    let rt2 = SecretString::new("rt-nous-retired-secret-canary-2");
    let grant2 = credential_grant_hash(issuer, &rt2);

    {
        let wal1 = GrantWalStore::with_disk_dir(dir.clone());
        wal1.begin_dispatch(issuer, &grant1, "att-1".to_owned(), 100)
            .unwrap();
        wal1.retire_grant(&grant2, None)
            .expect("retire_grant persists to disk");
        let disk_raw = std::fs::read_to_string(dir.join(format!("{grant1}.json"))).unwrap();
        assert!(!disk_raw.contains("rt-nous-crash-secret-canary-1"));
        assert!(!is_valid_grant_hash("../escape"));
        assert!(
            wal1.begin_dispatch(issuer, "../escape", "att-bad".to_owned(), 100)
                .is_err()
        );
    }

    {
        let wal2 = GrantWalStore::with_disk_dir(dir.clone());
        assert!(
            wal2.begin_dispatch(issuer, &grant1, "att-2".to_owned(), 200)
                .is_err()
        );
        assert!(wal2.is_retired(&grant2));
        assert!(
            wal2.begin_dispatch(issuer, &grant2, "att-3".to_owned(), 200)
                .is_err()
        );
    }

    let grant3 = credential_grant_hash(issuer, &SecretString::new("rt-corrupt-3"));
    std::fs::write(dir.join(format!("{grant3}.json")), "{not-valid-json").unwrap();
    {
        let wal3 = GrantWalStore::with_disk_dir(dir.clone());
        assert!(
            wal3.begin_dispatch(issuer, &grant3, "att-4".to_owned(), 300)
                .is_err()
        );
    }

    // Rotated WAL recovers across restart; corrupt retired.json fails closed completely.
    let dir_rot = std::env::temp_dir().join(format!("ocx-wal-rot-{}", generate_uuid_v4().unwrap()));
    let rt_old = SecretString::new("rt-crash-old");
    let grant_old = credential_grant_hash(issuer, &rt_old);
    {
        let w1 = GrantWalStore::with_disk_dir(dir_rot.clone());
        w1.begin_dispatch(issuer, &grant_old, "att-r1".to_owned(), 100)
            .unwrap();
        w1.record_rotated(
            issuer,
            &grant_old,
            "att-r1",
            RotatedTokenNotice {
                refresh_token: SecretString::new("rt-crash-recovered"),
                needs_login: false,
                unverified: false,
            },
        )
        .unwrap();
    }
    {
        let w2 = GrantWalStore::with_disk_dir(dir_rot.clone());
        let pending = w2
            .pending_rotated(&grant_old)
            .expect("rotated token recovers across restart");
        assert_eq!(pending.refresh_token.expose_secret(), "rt-crash-recovered");
    }
    std::fs::write(
        dir_rot.join("retired.json"),
        r#"{"v":1,"retired":["not-a-valid-hash"],"successors":{}}"#,
    )
    .unwrap();
    {
        let w3 = GrantWalStore::with_disk_dir(dir_rot.clone());
        let fresh_g = credential_grant_hash(issuer, &SecretString::new("rt-fresh-blocked"));
        assert!(
            w3.begin_dispatch(issuer, &fresh_g, "att-b".to_owned(), 400)
                .is_err()
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&dir_rot);
}

#[tokio::test]
async fn pre_wire_not_sent_and_durable_copilot_gho_survive_transient_errors() {
    let store = Arc::new(AccountPoolStore::new());
    let wal = Arc::new(GrantWalStore::in_memory());
    let tr = Arc::new(QueueTr(
        AtomicUsize::new(0),
        Mutex::new(VecDeque::from([
            Err(TransportError::NotSent("DNS lookup failed")),
            Ok(OAuthHttpResponse::new(
                200,
                BTreeMap::new(),
                r#"{"access_token":"acc-ok","refresh_token":"rt-ok","expires_in":3600}"#,
            )),
        ])),
    ));
    let coord = RefreshCoordinator::new(
        Arc::clone(&store),
        Arc::clone(&wal),
        Arc::clone(&tr) as Arc<dyn OAuthHttpTransport>,
    );
    store.upsert_login(
        OAuthProviderId::ChatGpt,
        "acct-dns",
        "login-1",
        1_750_000_000_000,
        OAuthCredentials::new(
            SecretString::new("acc-init"),
            SecretString::new("rt-unused"),
            1_750_000_000_000,
        ),
    );
    for (idx, ts) in [1_750_000_010_000u64, 1_750_000_020_000u64]
        .into_iter()
        .enumerate()
    {
        let res = coord
            .refresh_account(OAuthProviderId::ChatGpt, "acct-dns", ts, |rec, t, rot| {
                Box::pin(async move {
                    refresh_chatgpt_token(
                        &rec.credential.refresh,
                        &ChatGptRefreshConfig::default(),
                        ts,
                        t,
                        rot,
                    )
                    .await
                })
            })
            .await;
        if idx == 0 {
            assert!(matches!(res, Err(RefreshError::NotSent { .. })));
        } else {
            assert!(matches!(res, Ok(RefreshOutcome::Refreshed(_))));
        }
    }
    assert_eq!(tr.0.load(Ordering::SeqCst), 2);

    // Durable GitHub Copilot `gho_` bypasses single-use WAL retirement on transient 503.
    store.upsert_login(
        OAuthProviderId::GitHubCopilot,
        "gho-acct",
        "l-gho",
        1_750_000_000_000,
        OAuthCredentials::new(
            SecretString::new("gho_reusable"),
            SecretString::new("gho_reusable"),
            1_750_000_000_000,
        ),
    );
    let err_503 = coord
        .refresh_account(
            OAuthProviderId::GitHubCopilot,
            "gho-acct",
            1_750_000_030_000,
            |_, _, _| {
                Box::pin(async {
                    Err(RefreshError::Ambiguous {
                        provider: OAuthProviderId::GitHubCopilot,
                        status: Some(503),
                        reason: "transient copilot 503",
                    })
                })
            },
        )
        .await;
    assert!(matches!(err_503, Err(RefreshError::Ambiguous { .. })));
    let ok_retry = coord
        .refresh_account(
            OAuthProviderId::GitHubCopilot,
            "gho-acct",
            1_750_000_040_000,
            |rec, _, _| {
                Box::pin(async move {
                    Ok(OAuthCredentials::new(
                        SecretString::new("cop-tok-2"),
                        rec.credential.refresh.clone(),
                        1_750_001_500_000,
                    ))
                })
            },
        )
        .await;
    assert!(matches!(ok_retry, Ok(RefreshOutcome::Refreshed(_))));
}

#[tokio::test]
async fn cancelled_and_paused_rotations_settle_or_recover_without_stranding() {
    let store = Arc::new(AccountPoolStore::new());
    let wal = Arc::new(GrantWalStore::in_memory());
    let tr = Arc::new(QueueTr(AtomicUsize::new(0), Mutex::new(VecDeque::new())));
    let coord = RefreshCoordinator::new(
        Arc::clone(&store),
        Arc::clone(&wal),
        Arc::clone(&tr) as Arc<dyn OAuthHttpTransport>,
    );

    // 1. Future dropped AFTER on_rotated succeeds -> Drop settles rotated token into store.
    let cancel_key = AccountSlotKey::new(OAuthProviderId::GitHubCopilot, "cancel-acct");
    store.upsert_login(
        OAuthProviderId::GitHubCopilot,
        "cancel-acct",
        "l-cancel",
        1_750_000_000_000,
        OAuthCredentials::new(
            SecretString::new("ghr_old_cancel"),
            SecretString::new("ghr_old_cancel"),
            1_750_000_000_000,
        ),
    );
    let cancel_fut = coord.refresh_account(
        OAuthProviderId::GitHubCopilot,
        "cancel-acct",
        1_750_000_010_000,
        |_, _, mut on_rotated| {
            Box::pin(async move {
                on_rotated(RotatedTokenNotice {
                    refresh_token: SecretString::new("ghr_new_after_cancel"),
                    needs_login: false,
                    unverified: false,
                })?;
                tokio::time::sleep(Duration::from_secs(60)).await;
                unreachable!()
            })
        },
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(25), cancel_fut)
            .await
            .is_err()
    );
    let after_cancel = store.get(&cancel_key).unwrap();
    assert_eq!(
        after_cancel.credential.refresh.expose_secret(),
        "ghr_new_after_cancel"
    );

    // 2. Account paused during refresh -> rotated token stays in WAL and recovers on unpause.
    let pause_key = AccountSlotKey::new(OAuthProviderId::ChatGpt, "pause-acct");
    store.upsert_login(
        OAuthProviderId::ChatGpt,
        "pause-acct",
        "l-pause",
        1_750_000_000_000,
        OAuthCredentials::new(
            SecretString::new("acc-pause-1"),
            SecretString::new("rt-pause-1"),
            1_750_000_000_000,
        ),
    );
    let store_ref = Arc::clone(&store);
    let pause_key_clone = pause_key.clone();
    let paused_res = coord
        .refresh_account(
            OAuthProviderId::ChatGpt,
            "pause-acct",
            1_750_000_020_000,
            move |_, _, mut on_rotated| {
                Box::pin(async move {
                    on_rotated(RotatedTokenNotice {
                        refresh_token: SecretString::new("rt-pause-2"),
                        needs_login: false,
                        unverified: false,
                    })?;
                    store_ref.set_paused(&pause_key_clone, true);
                    Ok(OAuthCredentials::new(
                        SecretString::new("acc-pause-2"),
                        SecretString::new("rt-pause-2"),
                        1_750_003_600_000,
                    ))
                })
            },
        )
        .await;
    assert!(matches!(
        paused_res,
        Err(RefreshError::AccountUnavailable { .. })
    ));

    // Unpause -> next refresh recovers `rt-pause-2` from WAL BEFORE dispatching!
    store.set_paused(&pause_key, false);
    let recovered = coord
        .refresh_account(
            OAuthProviderId::ChatGpt,
            "pause-acct",
            1_750_000_030_000,
            |rec, _, mut on_rotated| {
                Box::pin(async move {
                    assert_eq!(rec.credential.refresh.expose_secret(), "rt-pause-2");
                    on_rotated(RotatedTokenNotice {
                        refresh_token: SecretString::new("rt-pause-3"),
                        needs_login: false,
                        unverified: false,
                    })?;
                    Ok(OAuthCredentials::new(
                        SecretString::new("acc-pause-3"),
                        SecretString::new("rt-pause-3"),
                        1_750_007_200_000,
                    ))
                })
            },
        )
        .await
        .unwrap();
    let RefreshOutcome::Refreshed(final_rec) = recovered else {
        panic!("expected refreshed outcome after unpause recovery");
    };
    assert_eq!(final_rec.credential.refresh.expose_secret(), "rt-pause-3");
}
