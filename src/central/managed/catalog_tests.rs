use super::*;
use crate::central::server::TokenResponse;
use crate::central::storage::test_support::bootstrap;
use std::{sync::atomic::AtomicUsize, time::Duration};

struct Fixture {
    _root: tempfile::TempDir,
    broker: Broker,
    headers: HeaderMap,
    requests: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    hold: Arc<AtomicBool>,
    modern: Arc<AtomicBool>,
    seen_account: Arc<StdMutex<Option<String>>>,
    started: Arc<Semaphore>,
    release: Arc<Semaphore>,
    http: tokio::task::JoinHandle<()>,
}

impl Fixture {
    async fn new(timeout: Duration) -> Self {
        Self::with_expiry(timeout, None).await
    }

    async fn with_expiry(timeout: Duration, expires: Option<i64>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let key = root.path().join("key");
        setup(&state, &key).unwrap();
        record_user(&state, "test", "test@example.invalid").unwrap();
        let device = root.path().join("device");
        crate::central::register(&state, "fixture", "sawmills", "test", &device).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!("Bearer {}", std::fs::read_to_string(device).unwrap())
                .parse()
                .unwrap(),
        );
        let account = state.join("accounts").join(account_key("test", "fixture"));
        store::ensure_private_dir(&account).unwrap();
        let mut auth = super::tests::recovery_auth(Some(2000000000), "synthetic-refresh");
        if let Some(expires) = expires {
            use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
            let payload = auth["tokens"]["access_token"]
                .as_str()
                .unwrap()
                .split('.')
                .nth(1)
                .unwrap();
            let mut claims: Value =
                serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
            claims["exp"] = json!(expires);
            auth["tokens"]["access_token"] = json!(format!(
                "header.{}.",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            ));
        }
        vault::save(
            &account,
            &key,
            &Vault {
                last_rotation_ms: None,
                user: "test".into(),
                tenant: "sawmills".into(),
                alias: "fixture".into(),
                label: None,
                auth,
                verified: true,
                import_rejected: false,
                revision: 0,
            },
        )
        .unwrap_or_else(|_| panic!("token response failed"));
        let owner = prepare_owner(&account, &key, true).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let fail = Arc::new(AtomicBool::new(false));
        let hold = Arc::new(AtomicBool::new(false));
        let modern = Arc::new(AtomicBool::new(false));
        let seen_account = Arc::new(StdMutex::new(None));
        let started = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let app = Router::new().route("/usage", get({
            let (requests, fail, hold, modern, seen_account, started, release) = (requests.clone(), fail.clone(), hold.clone(), modern.clone(), seen_account.clone(), started.clone(), release.clone());
            move |headers: HeaderMap| {
                let (requests, fail, hold, modern, seen_account, started, release) = (requests.clone(), fail.clone(), hold.clone(), modern.clone(), seen_account.clone(), started.clone(), release.clone());
                async move {
                    requests.fetch_add(1, Ordering::SeqCst);
                    started.add_permits(1);
                    if hold.load(Ordering::SeqCst) { release.acquire().await.unwrap().forget(); }
                    if fail.load(Ordering::SeqCst) { return StatusCode::BAD_GATEWAY.into_response(); }
                    let account = headers.get("chatgpt-account-id").and_then(|v| v.to_str().ok()).map(str::to_owned);
                    *seen_account.lock().unwrap() = account;
                    if modern.load(Ordering::SeqCst) {
                        if headers.get("chatgpt-account-id").and_then(|v| v.to_str().ok()) != Some("synthetic-seat") { return StatusCode::BAD_REQUEST.into_response(); }
                        Json(json!({"plan_type":"promax","rate_limit":{"allowed":true,"limit_reached":false,"primary_window":{"used_percent":100,"limit_window_seconds":604800}},"rate_limit_reset_credits":{"available_count":2,"applicable_available_count":0}})).into_response()
                    } else {
                        Json(json!({"plan_type":"pro","credits":{"has_credits":false,"unlimited":false,"balance":"0","overage_limit_reached":false},"rate_limit_reset_credits":{"available_count":2,"applicable_available_count":0},"rate_limit":{"primary":{"used_percent":25,"window_minutes":300}}})).into_response()
                    }
                }
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}/usage", listener.local_addr().unwrap());
        let http = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let broker = Broker {
            state,
            key,
            binary: "unused".into(),
            read_only: true,
            ownership_unresolved: Arc::new(AtomicBool::new(false)),
            owners: Arc::new(RwLock::new(BTreeMap::from([(
                "fixture".into(),
                (
                    AccountIndex {
                        user: "test".into(),
                        alias: "fixture".into(),
                    },
                    Arc::new(Mutex::new(owner)),
                ),
            )]))),
            imports: Arc::new(Mutex::new(())),
            sso: None,
            browser_sessions_available: true,
            browser_logins_enabled: false,
            browser_remove_enabled: false,
            browser_resets_enabled: false,
            activity: Arc::default(),
            reset_reader: crate::central::resets::Reader::new().unwrap(),
            catalog: Arc::new(catalog::Reader::testing(endpoint, timeout)),
            failures: Arc::new(StdMutex::new(BTreeMap::new())),
            relay_metrics: Arc::new(StdMutex::new(RelayMetrics::default())),
            outcomes: crate::outcomes::Outcomes::default(),
            work: Arc::new(Semaphore::new(128)),
            session_writes: Arc::new(Semaphore::new(32)),
            stopping: Arc::new(AtomicBool::new(false)),
            recovery_stop: Arc::new(tokio::sync::Notify::new()),
            background_recovery: false,
            relogins: Arc::new(StdMutex::new(BTreeMap::new())),
            settlements: Arc::default(),
            shared_login_workers: Arc::new(StdMutex::new(Default::default())),
            central: None,
            login_holder_live: Arc::new(AtomicBool::new(true)),
            holder_id: "test-holder".into(),
            login_holder: Arc::new(StdMutex::new("test-holder".into())),
            registry: None,
        };
        Self {
            _root: root,
            broker,
            headers,
            requests,
            fail,
            hold,
            modern,
            seen_account,
            started,
            release,
            http,
        }
    }

    async fn list(&self) -> Value {
        list(self.broker.clone(), self.headers.clone()).await
    }

    async fn token(&self) -> StatusCode {
        self.token_with_billing(true).await
    }

    async fn plain_token(&self) -> StatusCode {
        self.token_with_billing(false).await
    }

    async fn token_with_billing(&self, billing: bool) -> StatusCode {
        token(
            State(self.broker.clone()),
            self.headers.clone(),
            Ok(Json(TokenRequest {
                alias: Some("fixture".into()),
                billing,
                ..Default::default()
            })),
        )
        .await
        .unwrap_or_else(IntoResponse::into_response)
        .status()
    }

    fn spawn_list(&self) -> tokio::task::JoinHandle<Value> {
        tokio::spawn(list(self.broker.clone(), self.headers.clone()))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.http.abort();
    }
}

#[tokio::test]
#[cfg(target_os = "linux")]
async fn refresh_fixture_restarts_while_a_fork_holds_a_temporary_script_writable() {
    use std::os::unix::fs::PermissionsExt;

    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    let temporary_script = fixture._root.path().join("codex");
    store::atomic_write(&temporary_script, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&temporary_script, std::fs::Permissions::from_mode(0o700)).unwrap();
    fixture.attach_refresh_store("refresh-only").await;
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    let home = {
        let mut owner = owner_ref.lock().await;
        owner.rpc.as_mut().unwrap().shutdown().await.unwrap();
        owner.rpc = None;
        owner.home.clone()
    };
    let holder = crate::central::launcher_test_support::WriterHolder::hold(&temporary_script);
    let started = Rpc::start(&fixture.broker.binary, &home).await;
    let mut rpc = started.expect("fixture restart must not execute a writable temporary inode");
    rpc.call("account/read", json!({"refreshToken":true}))
        .await
        .unwrap();
    drop(holder);
    rpc.shutdown().await.unwrap();
    assert_eq!(
        std::fs::read_to_string(fixture._root.path().join("count")).unwrap(),
        "1"
    );
}

#[tokio::test]
async fn refresh_fixture_modes_and_counters_stay_private_across_restart() {
    let (mut first, mut second) = tokio::join!(
        Fixture::new(Duration::from_secs(1)),
        Fixture::new(Duration::from_secs(1)),
    );
    tokio::join!(
        first.attach_refresh_store("routing-us"),
        second.attach_refresh_store("routing-us_cr")
    );
    let first_ref = first.broker.owners.read().await["fixture"].1.clone();
    let second_ref = second.broker.owners.read().await["fixture"].1.clone();
    let mut first_owner = first_ref.lock().await;
    let mut second_owner = second_ref.lock().await;
    let (first_result, second_result) = tokio::join!(
        first_owner
            .rpc
            .as_mut()
            .unwrap()
            .call("account/read", json!({"refreshToken":true})),
        second_owner
            .rpc
            .as_mut()
            .unwrap()
            .call("account/read", json!({"refreshToken":true})),
    );
    assert_eq!(
        first_result.unwrap()["workspaceRouting"]["accountRoutingOverride"],
        "us"
    );
    assert_eq!(
        second_result.unwrap()["workspaceRouting"]["accountRoutingOverride"],
        "us_cr"
    );
    assert_eq!(
        std::fs::read_to_string(first._root.path().join("count")).unwrap(),
        "1"
    );
    assert_eq!(
        std::fs::read_to_string(second._root.path().join("count")).unwrap(),
        "1"
    );

    store::atomic_write(&first._root.path().join("mode"), b"routing-regional").unwrap();
    first_owner.rpc.as_mut().unwrap().shutdown().await.unwrap();
    let home = first_owner.home.clone();
    first_owner.rpc = Some(Rpc::start(&first.broker.binary, &home).await.unwrap());
    let (first_result, second_result) = tokio::join!(
        first_owner
            .rpc
            .as_mut()
            .unwrap()
            .call("account/read", json!({"refreshToken":true})),
        second_owner
            .rpc
            .as_mut()
            .unwrap()
            .call("account/read", json!({"refreshToken":false})),
    );
    assert_eq!(
        first_result.unwrap()["workspaceRouting"]["backendOrigin"],
        "https://regional.chatgpt.com"
    );
    assert_eq!(
        second_result.unwrap()["workspaceRouting"]["accountRoutingOverride"],
        "us_cr"
    );
    assert_eq!(
        std::fs::read_to_string(first._root.path().join("count")).unwrap(),
        "2"
    );
    assert_eq!(
        std::fs::read_to_string(second._root.path().join("count")).unwrap(),
        "1"
    );
    first_owner.rpc.as_mut().unwrap().shutdown().await.unwrap();
    second_owner.rpc.as_mut().unwrap().shutdown().await.unwrap();
}

#[tokio::test]
async fn lease_loss_terminates_import_verification_before_provider_rotation() {
    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    fixture.attach_refresh_store("lease-loss-hold").await;
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    let mut owner = owner_ref.lock().await;
    let revision = owner.snapshot().unwrap().revision;
    let lost = Arc::new(AtomicBool::new(false));
    let signal = Arc::new(tokio::sync::Notify::new());
    let mut verification = Box::pin(lease_guarded_verification(
        async {
            owner
                .tokens(TokenRequest {
                    previous_revision: Some(revision),
                    ..Default::default()
                })
                .await
                .map(|_| ())
                .map_err(|_| {
                    fixture
                        .broker
                        .error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                })
        },
        lost.clone(),
        signal.clone(),
    ));
    let started = fixture._root.path().join("refresh-started");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if started.exists() {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "verification did not start"
        );
        tokio::select! {
            result = &mut verification => panic!("verification completed before lease loss: {}", result.is_ok()),
            _ = tokio::time::sleep(Duration::from_millis(10)) => {}
        }
    }
    lost.store(true, Ordering::Release);
    signal.notify_waiters();
    let result = verification.await;
    assert!(result.is_err(), "lease loss must reject verification");
    terminate_lost_import(&mut owner).await;
    assert!(
        owner.rpc.is_none(),
        "the lost import RPC must be terminated"
    );
    assert!(!owner.available);
    assert!(owner.routing_refused);
    assert_eq!(
        std::fs::read_to_string(fixture._root.path().join("count")).unwrap(),
        "0"
    );
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn import_account_fences_when_lease_is_lost_during_verification() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    let initial = CentralStore::from_mode(
        StoreMode::Postgres,
        &fixture.broker.state,
        &fixture.broker.key,
    )
    .await
    .unwrap();
    let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
    fixture
        .attach_refresh_store_using(central.clone(), "lease-loss-hold")
        .await;
    {
        let mut owners = fixture.broker.owners.write().await;
        let owner = owners.remove("fixture").unwrap();
        owners.insert(account_key("test", "fixture"), owner);
    }
    let auth = fixture.broker.owners.read().await[&account_key("test", "fixture")]
        .1
        .lock()
        .await
        .vault
        .auth
        .clone();
    let account = account_key("test", "fixture");
    let worker = fixture.broker.clone();
    let task = tokio::spawn(async move {
        let permit = worker.work.clone().acquire_owned().await.unwrap();
        worker
            .import_account(
                permit,
                "test",
                Import {
                    alias: "fixture".into(),
                    label: None,
                    auth,
                },
            )
            .await
    });
    let started = fixture._root.path().join("refresh-started");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !started.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "import verification did not start"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    control
        .execute(
            "UPDATE account_refresh_leases SET expires_at=now() WHERE account_id=$1",
            &[&account],
        )
        .await
        .unwrap();
    let result = tokio::time::timeout(Duration::from_secs(12), task)
        .await
        .expect("lease loss must stop import verification")
        .unwrap();
    assert!(
        result.is_err(),
        "expired import lease must fence verification"
    );
    let successor = central
        .acquire_lease(&account, "successor", IMPORT_LEASE_TTL)
        .await
        .unwrap();
    central.release_lease(&successor).await.unwrap();
    let owner_ref = fixture.broker.owners.read().await[&account_key("test", "fixture")]
        .1
        .clone();
    let owner = owner_ref.lock().await;
    assert!(
        owner.rpc.is_none(),
        "expired import child must be terminated"
    );
    assert!(!owner.available);
    assert!(owner.routing_refused);
    assert_eq!(
        std::fs::read_to_string(fixture._root.path().join("count")).unwrap(),
        "0"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn deferred_recovery_does_not_reopen_a_newer_owner_fence() {
    let fixture = Fixture::new(Duration::from_secs(1)).await;
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    let before = owner_ref.lock().await.vault.clone();
    let permits = Arc::new(Semaphore::new(1));
    let permit = permits.clone().acquire_owned().await.unwrap();
    let renew_done = Arc::new(AtomicBool::new(false));
    {
        let mut owner = owner_ref.lock().await;
        owner.fence(false);
    }
    settle_background_recovery(
        owner_ref.clone(),
        fixture.broker.settlements.clone(),
        None,
        None,
        None,
        before,
        SettlementRecovery::Available,
        0,
        permit,
        renew_done,
        None,
        Arc::new(AtomicBool::new(false)),
    )
    .await;
    assert!(!owner_ref.lock().await.available);
    assert!(permits.try_acquire().is_ok());
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn rejected_shared_settlement_releases_lease_and_shutdown_permit() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    for rejection in ["deleted_at = now()", "revision = revision + 1"] {
        for stopping in [false, true] {
            let fixture = Fixture::new(Duration::from_secs(1)).await;
            let initial = CentralStore::from_mode(
                StoreMode::Postgres,
                &fixture.broker.state,
                &fixture.broker.key,
            )
            .await
            .unwrap();
            let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
            bootstrap(&central).await.unwrap();
            let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
            let (before, record) = {
                let owner = owner_ref.lock().await;
                (owner.vault.clone(), Broker::owner_record(&owner).unwrap())
            };
            central.save_account(&record).await.unwrap();
            let lease = central
                .acquire_lease(&record.account_id, "settling", Duration::from_secs(120))
                .await
                .unwrap();
            control
                .batch_execute(&format!("UPDATE {schema}.central_accounts SET {rejection}"))
                .await
                .unwrap();
            let work = Arc::new(Semaphore::new(1));
            let permit = work.clone().acquire_owned().await.unwrap();
            let renew_done = Arc::new(AtomicBool::new(false));
            tokio::time::timeout(
                Duration::from_secs(3),
                settle_background_recovery(
                    owner_ref.clone(),
                    fixture.broker.settlements.clone(),
                    Some(central.clone()),
                    Some(lease.clone()),
                    None,
                    before,
                    SettlementRecovery::Available,
                    0,
                    permit,
                    renew_done.clone(),
                    None,
                    Arc::new(AtomicBool::new(stopping)),
                ),
            )
            .await
            .expect("definitive rejection must finish settlement, including shutdown");
            assert!(
                !owner_ref.lock().await.available,
                "rejected owner must stay fenced"
            );
            assert!(renew_done.load(Ordering::Acquire));
            assert_eq!(work.available_permits(), 1, "shutdown work must drain");
            let released: bool = control.query_one(
                "SELECT released AND expires_at<=clock_timestamp() FROM account_refresh_leases WHERE account_id=$1",
                &[&record.account_id],
            ).await.unwrap().get(0);
            assert!(
                released,
                "rejected lease must be released even after removal"
            );
            let successor = central
                .acquire_lease(&record.account_id, "successor", Duration::from_secs(120))
                .await;
            if rejection.starts_with("deleted_at") {
                assert!(
                    successor
                        .err()
                        .unwrap()
                        .is::<super::super::storage::AccountRemoved>(),
                    "a stopped removed account must never gain a successor"
                );
            } else {
                central.release_lease(&successor.unwrap()).await.unwrap();
            }
            control
                .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
                .await
                .unwrap();
        }
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn retryable_token_failure_can_recover_after_deferred_child_shutdown() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    let mut fixture = Fixture::with_expiry(Duration::from_secs(1), Some(1)).await;
    let initial = CentralStore::from_mode(
        StoreMode::Postgres,
        &fixture.broker.state,
        &fixture.broker.key,
    )
    .await
    .unwrap();
    let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
    fixture
        .attach_refresh_store_using(central.clone(), "billing-error-slow-exit")
        .await;
    assert_eq!(fixture.token().await, StatusCode::SERVICE_UNAVAILABLE);
    let drained = tokio::time::timeout(
        Duration::from_secs(40),
        fixture.broker.work.clone().acquire_many_owned(128),
    )
    .await
    .expect("deferred shutdown must settle")
    .unwrap();
    drop(drained);
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    {
        let mut owner = owner_ref.lock().await;
        assert!(
            !owner.available,
            "retryable failure still needs a successful probe"
        );
        assert!(owner.retryable_unavailable);
        assert!(
            !owner.routing_refused,
            "settlement must not invent a permanent refusal"
        );
        owner.retry_started = Some(owner.retry_clock_now().saturating_sub(60_000));
    }
    store::atomic_write(&fixture._root.path().join("mode"), b"startup").unwrap();
    recover_unhealthy_owners(&fixture.broker).await;
    let drained = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.broker.work.clone().acquire_many_owned(128),
    )
    .await
    .unwrap()
    .unwrap();
    drop(drained);
    assert!(
        owner_ref.lock().await.available,
        "a successful recovery probe must reopen the owner"
    );
    central.settle_test_observations().await.unwrap();
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn transient_token_write_errors_preserve_the_settled_recovery_outcome() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    for mode in ["startup", "billing-error-marked", "routing-missing"] {
        let mut fixture = Fixture::with_expiry(Duration::from_secs(1), Some(1)).await;
        let initial = CentralStore::from_mode(
            StoreMode::Postgres,
            &fixture.broker.state,
            &fixture.broker.key,
        )
        .await
        .unwrap();
        let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
        fixture
            .attach_refresh_store_using(central.clone(), mode)
            .await;
        control.batch_execute(&format!("CREATE SEQUENCE {schema}.write_attempts;
            CREATE FUNCTION {schema}.fail_three_writes() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN IF nextval('{schema}.write_attempts') <= 3 THEN RAISE EXCEPTION 'synthetic transient write failure'; END IF; RETURN NULL; END $$;
            CREATE TRIGGER fail_three_writes BEFORE UPDATE ON {schema}.central_accounts FOR EACH STATEMENT EXECUTE FUNCTION {schema}.fail_three_writes();")).await.unwrap();
        assert_eq!(fixture.token().await, StatusCode::SERVICE_UNAVAILABLE);
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.broker.work.clone().acquire_many_owned(128),
        )
        .await
        .unwrap()
        .unwrap();
        drop(drained);
        let attempts: i64 = control
            .query_one(
                &format!("SELECT last_value FROM {schema}.write_attempts"),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        assert!(
            attempts >= 4,
            "three failed writes must reach deferred settlement"
        );
        let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
        {
            let mut owner = owner_ref.lock().await;
            assert_eq!(
                owner.available,
                mode == "startup",
                "{mode}: settlement availability"
            );
            assert_eq!(
                owner.routing_refused,
                mode == "routing-missing",
                "{mode}: preserve only a real routing refusal"
            );
            let committed = central
                .load_account(&account_key("test", "fixture"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(committed.vault, serde_json::to_value(&owner.vault).unwrap());
            owner.retry_clock = Some(Arc::new(|| 60_000));
            owner.retry_started = Some(0);
        }
        store::atomic_write(&fixture._root.path().join("mode"), b"startup").unwrap();
        if mode == "billing-error-marked" {
            recover_unhealthy_owners(&fixture.broker).await;
            let drained = tokio::time::timeout(
                Duration::from_secs(5),
                fixture.broker.work.clone().acquire_many_owned(128),
            )
            .await
            .unwrap()
            .unwrap();
            drop(drained);
        }
        assert_eq!(
            fixture.token().await,
            if mode == "routing-missing" {
                StatusCode::SERVICE_UNAVAILABLE
            } else {
                StatusCode::OK
            }
        );
        let drained = fixture
            .broker
            .session_writes
            .clone()
            .acquire_many_owned(32)
            .await
            .unwrap();
        central.settle_test_observations().await.unwrap();
        drop(drained);
        control
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn pending_background_settlement_cannot_reacquire_its_own_lease() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    for mode in ["startup", "billing-error-marked", "startup-error"] {
        let mut fixture = Fixture::new(Duration::from_secs(1)).await;
        let initial = CentralStore::from_mode(
            StoreMode::Postgres,
            &fixture.broker.state,
            &fixture.broker.key,
        )
        .await
        .unwrap();
        let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
        fixture
            .attach_refresh_store_using(central.clone(), "")
            .await;
        let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
        {
            let mut owner = owner_ref.lock().await;
            owner.rpc.as_mut().unwrap().shutdown().await.unwrap();
            owner.rpc = None;
            owner.fence(true);
            owner.retry_requires_billing = true;
            owner.retry_started = Some(0);
            owner.retry_clock = Some(Arc::new(|| 1_000_000));
        }
        store::atomic_write(&fixture._root.path().join("mode"), mode.as_bytes()).unwrap();
        control.batch_execute(&format!("CREATE SEQUENCE {schema}.write_attempts;
            CREATE FUNCTION {schema}.fail_settlement() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN PERFORM nextval('{schema}.write_attempts'); RAISE EXCEPTION 'synthetic persistent write failure'; END $$;
            CREATE TRIGGER fail_settlement BEFORE UPDATE ON {schema}.central_accounts FOR EACH STATEMENT EXECUTE FUNCTION {schema}.fail_settlement();")).await.unwrap();
        recover_unhealthy_owners(&fixture.broker).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let attempted: bool = control
                    .query_one(
                        &format!("SELECT is_called FROM {schema}.write_attempts"),
                        &[],
                    )
                    .await
                    .unwrap()
                    .get(0);
                if attempted {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let epoch: i64 = control
            .query_one(
                &format!("SELECT epoch FROM {schema}.account_refresh_leases"),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        owner_ref.lock().await.retry_started = Some(0);
        recover_unhealthy_owners(&fixture.broker).await;
        let after: i64 = control
            .query_one(
                &format!("SELECT epoch FROM {schema}.account_refresh_leases"),
                &[],
            )
            .await
            .unwrap()
            .get(0);
        control
            .batch_execute(&format!(
                "DROP TRIGGER fail_settlement ON {schema}.central_accounts"
            ))
            .await
            .unwrap();
        let drained = tokio::time::timeout(
            Duration::from_secs(5),
            fixture.broker.work.clone().acquire_many_owned(128),
        )
        .await
        .unwrap()
        .unwrap();
        drop(drained);
        assert_eq!(
            after, epoch,
            "{mode}: recovery must not replace an unsettled epoch"
        );
        assert!(
            !owner_ref.lock().await.routing_refused,
            "{mode}: settlement must preserve future recovery"
        );
        if mode != "startup" {
            store::atomic_write(&fixture._root.path().join("mode"), b"startup").unwrap();
            owner_ref.lock().await.retry_started = Some(0);
            recover_unhealthy_owners(&fixture.broker).await;
            let drained = tokio::time::timeout(
                Duration::from_secs(5),
                fixture.broker.work.clone().acquire_many_owned(128),
            )
            .await
            .unwrap()
            .unwrap();
            drop(drained);
        }
        assert!(
            owner_ref.lock().await.available,
            "{mode}: owner must recover after persistence returns"
        );
        control
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn shared_reimport_fences_the_owner_already_resolved_by_a_token_request() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    let initial = CentralStore::from_mode(
        StoreMode::Postgres,
        &fixture.broker.state,
        &fixture.broker.key,
    )
    .await
    .unwrap();
    let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
    fixture
        .attach_refresh_store_using(central.clone(), "startup")
        .await;
    {
        let mut owners = fixture.broker.owners.write().await;
        let owner = owners.remove("fixture").unwrap();
        owners.insert(account_key("test", "fixture"), owner);
    }
    let old_owners = fixture.broker.owners.read().await.clone();
    let old_owner = old_owners[&account_key("test", "fixture")].1.clone();
    let auth = old_owner.lock().await.vault.auth.clone();
    fixture
        .broker
        .import_account(
            fixture.broker.work.clone().acquire_owned().await.unwrap(),
            "test",
            Import {
                alias: "fixture".into(),
                label: None,
                auth,
            },
        )
        .await
        .unwrap_or_else(|_| panic!("verified reimport must succeed"));
    assert!(!Arc::ptr_eq(
        &old_owner,
        &fixture.broker.owners.read().await[&account_key("test", "fixture")].1
    ));
    let count = std::fs::read_to_string(fixture._root.path().join("count")).unwrap();
    // A request can resolve the old Arc before waiting for import admission.
    // Keep that exact registry snapshot and exercise the public token handler.
    let current = fixture.broker.owners.clone();
    fixture.broker.owners = Arc::new(RwLock::new(old_owners));
    assert_eq!(
        fixture.token().await,
        StatusCode::SERVICE_UNAVAILABLE,
        "the replaced owner must never regain the same-holder database lease"
    );
    assert_eq!(
        std::fs::read_to_string(fixture._root.path().join("count")).unwrap(),
        count,
        "the orphan must not refresh credentials"
    );
    fixture.broker.owners = current;
    assert_eq!(
        fixture.token().await,
        StatusCode::OK,
        "the replacement remains usable"
    );
    let drained = fixture
        .broker
        .session_writes
        .clone()
        .acquire_many_owned(32)
        .await
        .unwrap();
    central.settle_test_observations().await.unwrap();
    drop(drained);
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn verified_reimport_retryable_probe_recovers_after_settlement() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    let mut fixture = Fixture::with_expiry(Duration::from_secs(1), Some(1)).await;
    let initial = CentralStore::from_mode(
        StoreMode::Postgres,
        &fixture.broker.state,
        &fixture.broker.key,
    )
    .await
    .unwrap();
    let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
    fixture
        .attach_refresh_store_using(central, "billing-error-marked")
        .await;
    {
        let mut owners = fixture.broker.owners.write().await;
        let owner = owners.remove("fixture").unwrap();
        owners.insert(account_key("test", "fixture"), owner);
    }
    let auth = fixture.broker.owners.read().await[&account_key("test", "fixture")]
        .1
        .lock()
        .await
        .vault
        .auth
        .clone();
    assert!(
        fixture
            .broker
            .import_account(
                fixture.broker.work.clone().acquire_owned().await.unwrap(),
                "test",
                Import {
                    alias: "fixture".into(),
                    label: None,
                    auth
                }
            )
            .await
            .is_err()
    );
    let drained = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.broker.work.clone().acquire_many_owned(128),
    )
    .await
    .unwrap()
    .unwrap();
    drop(drained);
    let owner_ref = fixture.broker.owners.read().await[&account_key("test", "fixture")]
        .1
        .clone();
    {
        let mut owner = owner_ref.lock().await;
        assert!(!owner.available, "probe must succeed before token delivery");
        assert!(owner.retryable_unavailable);
        assert!(
            !owner.routing_refused,
            "settled verified reimport must remain recoverable"
        );
        owner.retry_clock = Some(Arc::new(|| 60_000));
        owner.retry_started = Some(0);
    }
    store::atomic_write(&fixture._root.path().join("mode"), b"startup").unwrap();
    recover_unhealthy_owners(&fixture.broker).await;
    let drained = tokio::time::timeout(
        Duration::from_secs(5),
        fixture.broker.work.clone().acquire_many_owned(128),
    )
    .await
    .unwrap()
    .unwrap();
    drop(drained);
    assert!(
        owner_ref.lock().await.available,
        "a successful probe must recover the verified import"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn disconnected_import_waiting_for_admission_does_not_leave_detached_work() {
    let fixture = Fixture::new(Duration::from_secs(1)).await;
    let auth = fixture.broker.owners.read().await["fixture"]
        .1
        .lock()
        .await
        .vault
        .auth
        .clone();
    let occupied = fixture
        .broker
        .work
        .clone()
        .acquire_many_owned(128)
        .await
        .unwrap();
    let mut request = Box::pin(import(
        State(fixture.broker.clone()),
        fixture.headers.clone(),
        Ok(Json(Import {
            alias: "fixture".into(),
            label: None,
            auth,
        })),
    ));
    assert!(futures::poll!(&mut request).is_pending());
    tokio::task::yield_now().await;
    // Disconnect before admission, then release the entire work gate. A task
    // spawned before admission would remain queued and run after disconnect.
    drop(request);
    drop(occupied);
    let drained = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.broker.work.clone().acquire_many_owned(128),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        !fixture
            .broker
            .failures
            .lock()
            .unwrap()
            .contains_key("verification_requires_refresh"),
        "an import that disconnected before admission must not reach import_account"
    );
    drop(drained);
}

async fn list(broker: Broker, headers: HeaderMap) -> Value {
    let response = accounts(State(broker), headers)
        .await
        .unwrap_or_else(IntoResponse::into_response);
    let body = axum::body::to_bytes(response.into_body(), 65536)
        .await
        .unwrap();
    serde_json::from_slice::<Value>(&body).unwrap()[0].clone()
}

#[tokio::test]
async fn legacy_usage_refresh_replaces_fields_and_failure_preserves_delivery() {
    let fixture = Fixture::new(Duration::from_secs(1)).await;
    fixture.modern.store(true, Ordering::SeqCst);
    let mut refreshed = TokenResponse {
        access_token: "token".into(),
        chatgpt_account_id: "synthetic-seat".into(),
        chatgpt_plan_type: Some("pro".into()),
        revision: "revision".into(),
        billing_class: Some(api::BillingClass::Unknown),
        native_routing_supported: false,
        statusline_usage: Some(crate::statusline::Usage {
            age_seconds: 0,
            weekly_used_percent: Some(100.0),
            weekly_resets_at: None,
            five_hour_used_percent: None,
            five_hour_resets_at: None,
            allowed: None,
            limit_reached: None,
            max_used_percent: None,
        }),
        user_id: None,
        label: None,
    };
    super::refresh_legacy_usage(&fixture.broker, &mut refreshed, false).await;
    assert_eq!(
        refreshed.billing_class,
        Some(api::BillingClass::RateLimited)
    );
    assert_eq!(refreshed.chatgpt_plan_type.as_deref(), Some("promax"));
    assert_eq!(
        refreshed.statusline_usage.as_ref().unwrap().allowed,
        Some(true)
    );
    assert_eq!(
        refreshed.statusline_usage.as_ref().unwrap().limit_reached,
        Some(false)
    );
    assert_eq!(
        refreshed
            .statusline_usage
            .as_ref()
            .unwrap()
            .weekly_used_percent,
        Some(100.0)
    );
    assert_eq!(
        fixture.seen_account.lock().unwrap().as_deref(),
        Some("synthetic-seat")
    );
    fixture.fail.store(true, Ordering::SeqCst);
    let before = refreshed.clone();
    super::refresh_legacy_usage(&fixture.broker, &mut refreshed, false).await;
    assert_eq!(refreshed.billing_class, before.billing_class);
}

#[tokio::test]
async fn b8_usage_5xx_keeps_the_owner_available_and_counts_one_attempt() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    fixture.fail.store(true, Ordering::SeqCst);

    let failed = fixture.list().await;
    let repeated = fixture.list().await;
    let token = fixture.plain_token().await;

    assert_eq!(
        (
            failed["available"].clone(),
            failed["usageStale"].clone(),
            failed["usageError"].clone()
        ),
        (json!(true), json!(true), json!("catalog_usage_failed"))
    );
    assert_eq!(
        (
            repeated["usageAgeSeconds"].clone(),
            token,
            fixture.requests.load(Ordering::SeqCst)
        ),
        (Value::Null, StatusCode::OK, 1)
    );
    assert_eq!(
        fixture.broker.failures.lock().unwrap()["catalog_usage_failed"].count,
        1
    );
}

#[tokio::test]
async fn b8_usage_timeout_keeps_token_delivery_working() {
    let fixture = Fixture::new(Duration::from_millis(100)).await;
    fixture.hold.store(true, Ordering::SeqCst);

    let failed = fixture.list().await;
    let token = fixture.plain_token().await;

    assert_eq!(
        (
            failed["available"].clone(),
            failed["usageError"].clone(),
            token
        ),
        (json!(true), json!("catalog_usage_timeout"), StatusCode::OK)
    );
    assert_eq!(
        fixture.broker.failures.lock().unwrap()["catalog_usage_timeout"].count,
        1
    );
}

#[tokio::test]
async fn b8_slow_usage_does_not_hold_the_token_lock() {
    let fixture = Fixture::new(Duration::from_secs(5)).await;
    fixture.hold.store(true, Ordering::SeqCst);
    let listing = fixture.spawn_list();
    tokio::time::timeout(Duration::from_secs(2), fixture.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();

    let token = tokio::time::timeout(Duration::from_millis(500), fixture.plain_token()).await;
    fixture.release.add_permits(1);
    let summary = listing.await.unwrap();

    assert_eq!(token.unwrap(), StatusCode::OK);
    assert_eq!(
        (summary["available"].clone(), summary["usageStale"].clone()),
        (json!(true), json!(false))
    );
}

#[tokio::test]
async fn b8_concurrent_polls_share_one_usage_request() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;

    let (first, second, third) = tokio::join!(fixture.list(), fixture.list(), fixture.list());

    assert_eq!(
        (
            first["primaryUsed"].clone(),
            second["primaryUsed"].clone(),
            third["primaryUsed"].clone()
        ),
        (json!(25.0), json!(25.0), json!(25.0))
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn b8_expired_cache_refreshes_once_and_reports_age() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    fixture.list().await;
    fixture.broker.catalog.expire().await;

    let (first, second) = tokio::join!(fixture.list(), fixture.list());

    assert_eq!(
        (
            first["usageStale"].clone(),
            second["usageAgeSeconds"].clone()
        ),
        (json!(false), json!(0))
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 2);
    assert_eq!(
        first["statuslineUsage"]["five_hour_used_percent"],
        json!(25.0)
    );
}

#[tokio::test]
async fn b8_failed_refresh_retains_stale_usage_without_selection_permission() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    assert_eq!(fixture.list().await["credits"]["balance"], "0");
    fixture.broker.catalog.expire().await;
    fixture.fail.store(true, Ordering::SeqCst);

    let stale = fixture.list().await;

    assert_eq!(
        (
            stale["primaryUsed"].clone(),
            stale["usageStale"].clone(),
            stale["available"].clone()
        ),
        (json!(25.0), json!(true), json!(true))
    );
    assert!(stale["usageAgeSeconds"].as_u64().unwrap() >= 60);
    assert!(stale.get("credits").is_none());
    assert_eq!(
        (
            stale["billingClass"].clone(),
            stale["usageScore"].clone(),
            stale["statuslineUsage"].clone()
        ),
        (json!("unknown"), Value::Null, Value::Null)
    );
}

#[tokio::test]
async fn b8_usage_recovers_after_the_failed_attempt_cooldown() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    fixture.fail.store(true, Ordering::SeqCst);
    fixture.list().await;
    fixture.broker.catalog.expire().await;
    fixture.fail.store(false, Ordering::SeqCst);

    let recovered = fixture.list().await;

    assert_eq!(
        (
            recovered["available"].clone(),
            recovered["usageStale"].clone(),
            recovered["usageError"].clone()
        ),
        (json!(true), json!(false), Value::Null)
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn b8_credential_rotation_discards_inflight_usage_evidence() {
    let fixture = Fixture::new(Duration::from_secs(5)).await;
    fixture.hold.store(true, Ordering::SeqCst);
    let listing = fixture.spawn_list();
    tokio::time::timeout(Duration::from_secs(2), fixture.started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    fixture.broker.owners.read().await["fixture"]
        .1
        .lock()
        .await
        .vault
        .auth = super::tests::recovery_auth(Some(2000000001), "synthetic-new-refresh");

    fixture.release.add_permits(1);
    let summary = listing.await.unwrap();

    assert_eq!(
        (
            summary["usageStale"].clone(),
            summary["usageError"].clone(),
            summary["billingClass"].clone(),
            summary["statuslineUsage"].clone()
        ),
        (
            json!(true),
            json!("credentials_changed"),
            json!("unknown"),
            Value::Null
        )
    );
}

#[tokio::test]
async fn b8_listing_never_recovers_an_unavailable_owner() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    fixture.broker.owners.read().await["fixture"]
        .1
        .lock()
        .await
        .available = false;

    let summary = fixture.list().await;
    let token = fixture.token().await;

    assert_eq!(
        (
            summary["available"].clone(),
            summary["usageStale"].clone(),
            token
        ),
        (json!(false), json!(true), StatusCode::SERVICE_UNAVAILABLE)
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn b8_known_routing_refusal_prevents_selection_with_fresh_usage() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    fixture.list().await;
    fixture.broker.owners.read().await["fixture"]
        .1
        .lock()
        .await
        .routing_refused = true;

    let summary = fixture.list().await;
    let account: Account = serde_json::from_value(summary.clone()).unwrap();

    assert_eq!(
        (summary["available"].clone(), summary["usageStale"].clone()),
        (json!(false), json!(false))
    );
    assert!(super::super::remote::select(&[account]).is_err());
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn b8_expired_access_does_not_fetch_or_alert() {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    let claims = json!({"sub":"synthetic-login","exp":1,"https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-seat"}});
    fixture.broker.owners.read().await["fixture"]
        .1
        .lock()
        .await
        .vault
        .auth["tokens"]["access_token"] = json!(format!(
        "header.{}.",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    ));

    let summary = fixture.list().await;

    assert_eq!(
        (
            summary["available"].clone(),
            summary["usageStale"].clone(),
            summary["usageError"].clone()
        ),
        (json!(true), json!(true), json!("access_expired"))
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    assert!(fixture.broker.failures.lock().unwrap().is_empty());
}

#[tokio::test]
async fn catalog_carries_declared_duration_through_fresh_and_stale_samples() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    let fresh = fixture.list().await;
    assert_eq!(fresh["primaryWindowSeconds"], 18000);
    assert_eq!(fresh.get("secondaryWindowSeconds"), Some(&Value::Null));
    assert_eq!(fresh.get("primaryResetsAt"), Some(&Value::Null));

    fixture.broker.catalog.expire().await;
    fixture.fail.store(true, Ordering::SeqCst);
    let stale = fixture.list().await;
    assert_eq!(stale["primaryWindowSeconds"], 18000);
    assert_eq!(stale["usageStale"], true);
}

#[tokio::test]
async fn dashboard_caches_usage_and_reset_expiry_without_refreshing_credentials() {
    let mut f = Fixture::new(Duration::from_secs(2)).await;
    f.broker.sso = Some(Arc::new(enrollment::Sso::testing_session("test")));
    let credits_requests = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    f.broker.reset_reader = super::super::resets::Reader::with_base(&format!(
        "http://{}",
        listener.local_addr().unwrap()
    ));
    let credits = Router::new().route("/credits", get({ let requests = credits_requests.clone(); move || {
        requests.fetch_add(1, Ordering::SeqCst);
        async { Json(json!({"available_count":2,"credits":[
            {"id":"private-reset-id","status":"available","expires_at":"2099-12-01T00:00:00Z"},
            {"id":"spent-id","status":"consumed","expires_at":"2099-01-01T00:00:00Z"},
            {"id":"second-id","status":"available","expires_at":"2099-11-01T00:00:00Z"}
        ]})) }
    }}));
    let credits_task = tokio::spawn(async move {
        axum::serve(listener, credits).await.unwrap();
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/accounts/data", listener.local_addr().unwrap());
    let app =
        super::super::dashboard::routes("https://accounts.example").with_state(f.broker.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    for _ in 0..2 {
        let response = client
            .get(&url)
            .header("cookie", "codexctl-session=synthetic-session")
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.text().await.unwrap();
        assert!(!body.contains("private-reset-id"));
        let data: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(data["accounts"][0]["banked_resets"]["count"], 2);
        assert_eq!(data["accounts"][0]["credits"]["balance"], "0");
        assert_eq!(data["accounts"][0]["banked_resets"]["redeemable_now"], 0);
        assert_eq!(
            data["accounts"][0]["banked_resets"]["nearest_expiry"],
            4097174400_i64
        );
    }
    assert_eq!(f.requests.load(Ordering::SeqCst), 1);
    assert_eq!(credits_requests.load(Ordering::SeqCst), 1);
    // A CLI catalog read retains its 60-second cache, while the browser must
    // refresh the same observation with enough validity left for the response.
    f.broker.catalog.age(Duration::from_secs(45)).await;
    f.list().await;
    assert_eq!(f.requests.load(Ordering::SeqCst), 1);
    let read = || {
        client
            .get(&url)
            .header("cookie", "codexctl-session=synthetic-session")
            .send()
    };
    let (first, second) = tokio::join!(read(), read());
    for response in [first.unwrap(), second.unwrap()] {
        let data: Value = response.json().await.unwrap();
        assert_eq!(data["accounts"][0]["usage_stale"], false);
        assert!(data["accounts"][0]["usage_age_seconds"].as_u64().unwrap() < 5);
    }
    assert_eq!(
        f.requests.load(Ordering::SeqCst),
        2,
        "early refresh is deduplicated"
    );
    f.broker.catalog.age(Duration::from_secs(45)).await;
    f.fail.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        let data: Value = read().await.unwrap().json().await.unwrap();
        assert_eq!(data["accounts"][0]["usage_stale"], true);
        assert!(data["accounts"][0].get("credits").is_none());
    }
    assert_eq!(
        f.requests.load(Ordering::SeqCst),
        3,
        "failure cooldown survives early browser requests"
    );
    credits_task.abort();
    server.abort();
}

#[tokio::test]
async fn dashboard_omits_credits_when_credentials_change_during_snapshot() {
    dashboard_omits_credits_after_late_staleness(true).await;
}

#[tokio::test]
async fn dashboard_omits_credits_when_usage_expires_during_snapshot() {
    dashboard_omits_credits_after_late_staleness(false).await;
}

async fn dashboard_omits_credits_after_late_staleness(change_credentials: bool) {
    let mut f = Fixture::new(Duration::from_secs(2)).await;
    f.broker.sso = Some(Arc::new(enrollment::Sso::testing_session("test")));
    let started = Arc::new(Semaphore::new(0));
    let release = Arc::new(Semaphore::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    f.broker.reset_reader = super::super::resets::Reader::with_base(&base);
    let routes = if change_credentials {
        super::super::dashboard::routes(&base)
    } else {
        // Model a delayed snapshot without waiting for its real 60-second TTL.
        super::super::dashboard::testing_routes(&base, |_| Duration::from_secs(61))
    };
    let app = routes
        .route(
            "/credits",
            get({
                let (started, release) = (started.clone(), release.clone());
                move || {
                    let (started, release) = (started.clone(), release.clone());
                    async move {
                        started.add_permits(1);
                        release.acquire().await.unwrap().forget();
                        Json(json!({"available_count":0,"credits":[]}))
                    }
                }
            }),
        )
        .with_state(f.broker.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let response = tokio::spawn(async move {
        reqwest::Client::new()
            .get(format!("{base}/accounts/data"))
            .header("cookie", "codexctl-session=synthetic-session")
            .send()
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(5), started.acquire())
        .await
        .unwrap()
        .unwrap()
        .forget();
    let owner = f.broker.owners.read().await["fixture"].1.clone();
    let mut current = owner.lock().await;
    if change_credentials {
        current.vault.auth["changed"] = json!(true);
    }
    release.add_permits(1);
    drop(current);
    let response = response.await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let data: Value = response.json().await.unwrap();
    assert_eq!(data["accounts"][0]["usage_stale"], true);
    assert_eq!(data["accounts"][0]["banked_resets"]["stale"], true);
    assert!(data["accounts"][0].get("credits").is_none());
    if !change_credentials {
        assert!(data["accounts"][0]["usage_age_seconds"].as_u64().unwrap() >= 61);
    }
    server.abort();
}

#[tokio::test]
async fn dashboard_redirects_if_session_ends_during_snapshot() {
    let mut f = Fixture::new(Duration::from_secs(5)).await;
    f.broker.sso = Some(Arc::new(enrollment::Sso::testing_session("test")));
    f.hold.store(true, Ordering::SeqCst);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    f.broker.reset_reader = super::super::resets::Reader::with_base(&base);
    let app = super::super::dashboard::routes(&base)
        .route(
            "/credits",
            get(|| async { Json(json!({"available_count":0,"credits":[]})) }),
        )
        .with_state(f.broker.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = tokio::spawn(async move {
        client
            .get(format!("{base}/accounts"))
            .header("cookie", "codexctl-session=synthetic-session")
            .send()
            .await
            .unwrap()
    });
    f.started.acquire().await.unwrap().forget();
    let mut headers = HeaderMap::new();
    headers.insert(
        "cookie",
        "codexctl-session=synthetic-session".parse().unwrap(),
    );
    headers.insert("origin", "http://127.0.0.1".parse().unwrap());
    let signed_out = enrollment::accounts_sign_out(State(f.broker.clone()), headers)
        .await
        .unwrap_or_else(IntoResponse::into_response);
    assert_eq!(signed_out.status(), StatusCode::SEE_OTHER);
    f.release.add_permits(1);
    let response = response.await.unwrap();
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert_eq!(response.headers()["location"], "/accounts/sign-in");
    assert_eq!(response.headers()["cache-control"], "no-store");
    assert!(
        !response
            .text()
            .await
            .unwrap()
            .contains("browser_sign_in_required")
    );
    server.abort();
}

impl Fixture {
    async fn attach_refresh_store(&mut self, mode: &str) -> CentralStore {
        self.attach_refresh_store_with_mode(super::super::storage::StoreMode::File, mode)
            .await
    }

    async fn attach_refresh_store_with_mode(
        &mut self,
        store_mode: super::super::storage::StoreMode,
        mode: &str,
    ) -> CentralStore {
        let central = CentralStore::from_mode(store_mode, &self.broker.state, &self.broker.key)
            .await
            .unwrap();
        self.attach_refresh_store_using(central, mode).await
    }

    async fn attach_refresh_store_using(
        &mut self,
        central: CentralStore,
        mode: &str,
    ) -> CentralStore {
        let store_mode = central.mode();
        bootstrap(&central).await.unwrap();
        self.broker.central = Some(central.clone());
        self.broker.read_only = false;
        if store_mode != super::super::storage::StoreMode::File {
            let user = users(&self.broker.state)
                .unwrap()
                .into_iter()
                .find(|user| user.id == "test")
                .unwrap();
            central
                .save_registry_entity_cas(
                    "users",
                    &user.id,
                    &serde_json::to_vec(&user).unwrap(),
                    None,
                )
                .await
                .unwrap();
            let device = vault::devices(&self.broker.state)
                .unwrap()
                .into_iter()
                .find(|device| device.user == "test")
                .unwrap();
            central
                .save_device_entity_cas(
                    &device.tenant,
                    &device.id,
                    &serde_json::to_vec(&device).unwrap(),
                    None,
                )
                .await
                .unwrap();
        }
        let owner_ref = self.broker.owners.read().await["fixture"].1.clone();
        let mut owner = owner_ref.lock().await;
        owner.retry_clock = Some(Arc::new(|| 60_000));
        owner.vault.revision = 1;
        vault::save(&owner.state, &owner.key, &owner.vault).unwrap();
        central
            .save_account(&Broker::owner_record(&owner).unwrap())
            .await
            .unwrap();
        let root = self._root.path();
        store::atomic_write(&root.join("mode"), mode.as_bytes()).unwrap();
        store::atomic_write(&root.join("count"), b"0").unwrap();
        store::atomic_write(
            &owner.state.join("catalog-fixture.json"),
            &serde_json::to_vec(&json!({
                "mode_file": root.join("mode"),
                "refresh_counter": root.join("count"),
            }))
            .unwrap(),
        )
        .unwrap();
        let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        self.broker.binary = binary.clone();
        owner.rpc = Some(Rpc::start(&binary, &owner.home).await.unwrap());
        owner.refresh_enabled = true;
        central
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn session_observation_outage_does_not_delay_tokens_and_dual_keeps_local_counts() {
    use super::super::storage::StoreMode;
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    for mode in [StoreMode::Dual, StoreMode::Postgres] {
        let mut fixture = Fixture::new(Duration::from_secs(1)).await;
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let claims = json!({"sub":"synthetic-login","iat":2000000000_u64,"exp":4102444800_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-seat","chatgpt_plan_type":"pro"}});
        {
            let owners = fixture.broker.owners.read().await;
            let mut owner = owners["fixture"].1.lock().await;
            owner.vault.auth["tokens"]["access_token"] = json!(format!(
                "header.{}.",
                URL_SAFE_NO_PAD.encode(claims.to_string())
            ));
            store::atomic_write(
                &owner.home.join("auth.json"),
                &serde_json::to_vec(&owner.vault.auth).unwrap(),
            )
            .unwrap();
        }
        let initial = CentralStore::from_mode(mode, &fixture.broker.state, &fixture.broker.key)
            .await
            .unwrap();
        let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
        fixture
            .attach_refresh_store_using(central.clone(), "")
            .await;
        {
            let mut owners = fixture.broker.owners.write().await;
            let owner = owners.remove("fixture").unwrap();
            owners.insert(account_key("test", "fixture"), owner);
        }
        assert_eq!(fixture.token().await, StatusCode::OK);
        let account = account_key("test", "fixture");
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while central
            .live_session_count(&account, Duration::from_secs(60))
            .await
            .unwrap()
            != 1
        {
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let initial = fixture
            .broker
            .session_writes
            .clone()
            .acquire_many_owned(32)
            .await
            .unwrap();
        central.settle_test_observations().await.unwrap();
        drop(initial);
        control
            .batch_execute("BEGIN; LOCK TABLE account_live_sessions IN ACCESS EXCLUSIVE MODE")
            .await
            .unwrap();
        fixture
            .headers
            .insert("x-codexctl-session", "other-launch".parse().unwrap());
        let response = tokio::time::timeout(Duration::from_secs(1), fixture.token()).await;
        assert_eq!(
            response.expect("optional session write delayed token delivery"),
            StatusCode::OK
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        loop {
            let waiting: bool = control.query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE relation='account_live_sessions'::regclass AND NOT granted)",
                &[],
            ).await.unwrap().get(0);
            if waiting {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), fixture.token())
                .await
                .expect("blocked observation delayed the next token"),
            StatusCode::OK
        );
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        loop {
            if fixture
                .broker
                .failures
                .lock()
                .unwrap()
                .get("live_session_failed")
                .is_some_and(|f| f.count == 2)
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "background failure was not counted once"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let permits = fixture
            .broker
            .session_writes
            .clone()
            .acquire_many_owned(32)
            .await
            .unwrap();
        central.settle_test_observations().await.unwrap();
        let listing = fixture.spawn_list();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let waiting: bool = control.query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE relation='account_live_sessions'::regclass AND NOT granted AND mode='AccessShareLock')",
                &[],
            ).await.unwrap().get(0);
            if waiting {
                break;
            }
            assert!(std::time::Instant::now() < deadline);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), fixture.token())
                .await
                .expect("blocked session count delayed token delivery"),
            StatusCode::OK
        );
        let account = listing.await.unwrap();
        assert_eq!(
            account["liveSessions"],
            if mode == StoreMode::Dual {
                json!(2)
            } else {
                Value::Null
            }
        );
        assert_eq!(
            fixture.broker.failures.lock().unwrap()["live_session_failed"].count,
            4
        );
        control.batch_execute("ROLLBACK").await.unwrap();
        assert_eq!(
            fixture.list().await["liveSessions"],
            if mode == StoreMode::Dual {
                json!(2)
            } else {
                json!(1)
            },
            "a stale successful database read must preserve the Dual local lower bound"
        );
        let summary = account.clone();
        let account: Account = serde_json::from_value(account).unwrap();
        assert_eq!(
            crate::central::remote::select_for_codex(&[account]).is_ok(),
            mode == StoreMode::Dual,
            "{summary}"
        );
        assert_eq!(fixture.token().await, StatusCode::OK);
        assert_eq!(
            fixture.broker.failures.lock().unwrap()["live_session_failed"].count,
            5,
            "a full observation queue must count one dropped write without blocking delivery"
        );
        drop(permits);
        control.batch_execute(
            "CREATE FUNCTION fail_session_cleanup() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'synthetic cleanup failure'; END $$; CREATE TRIGGER fail_session_cleanup BEFORE DELETE ON account_live_sessions FOR EACH STATEMENT EXECUTE FUNCTION fail_session_cleanup()"
        ).await.unwrap();
        assert_eq!(fixture.token().await, StatusCode::OK);
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if fixture.broker.failures.lock().unwrap()["live_session_failed"].count == 6 {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "cleanup failure was not counted"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(
            central
                .live_session_count(&account_key("test", "fixture"), Duration::from_secs(60))
                .await
                .unwrap(),
            2,
            "cleanup failure must preserve the successfully stored observation"
        );
        control
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_background_recovery_recovers_after_unhealthy_rpc() {
    if std::env::var("DATABASE_URL").is_err() {
        if std::env::var("CI").ok().as_deref() == Some("true") {
            panic!("DATABASE_URL must be set for PostgreSQL managed retry scenarios in CI");
        }
        return;
    }
    let mut fixture = Fixture::with_expiry(Duration::from_secs(2), Some(1)).await;
    let central = fixture
        .attach_refresh_store_with_mode(super::super::storage::StoreMode::Postgres, "rpc-unhealthy")
        .await;

    assert_eq!(fixture.token().await, StatusCode::SERVICE_UNAVAILABLE);
    store::atomic_write(&fixture._root.path().join("mode"), b"startup").unwrap();
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    let mut owner = owner_ref.lock().await;
    let now = owner.retry_clock_now();
    owner.retry_started = Some(now.saturating_sub(60_000));
    drop(owner);
    recover_unhealthy_owners(&fixture.broker).await;
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let owner = owner_ref.lock().await;
            if owner.available {
                assert!(
                    owner.rpc.is_none(),
                    "recovery must stop the child before making the account available"
                );
                break;
            }
            drop(owner);
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let id = account_key("test", "fixture");
    let committed = central.load_account(&id).await.unwrap().unwrap();
    assert_eq!(
        committed.revision, 2,
        "recovery must publish initialization-time rotation"
    );
    let peer = central
        .acquire_lease(&id, "peer-after-recovery", Duration::from_secs(60))
        .await
        .unwrap();
    central.release_lease(&peer).await.unwrap();
    assert_eq!(fixture.token().await, StatusCode::OK);
    // A central reconcile can stop a stale child while the owner remains
    // available. The pre-existing shared-store launch path must recreate it.
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    {
        let mut owner = owner_ref.lock().await;
        owner.rpc = None;
        owner.refresh_enabled = false;
        owner.available = true;
    }
    assert_eq!(fixture.token().await, StatusCode::OK);
    let committed = central
        .load_account(&account_key("test", "fixture"))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(committed.vault["revision"], committed.revision);
}

#[tokio::test]
async fn late_native_completion_is_published_before_another_holder_gets_the_lease() {
    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    let central = fixture.attach_refresh_store("late-error").await;
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    let revision = owner_ref.lock().await.snapshot().unwrap().revision;
    let response = token(
        State(fixture.broker.clone()),
        fixture.headers.clone(),
        Ok(Json(TokenRequest {
            alias: Some("fixture".into()),
            previous_revision: Some(revision),
            ..Default::default()
        })),
    )
    .await
    .unwrap_or_else(IntoResponse::into_response);
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let id = account_key("test", "fixture");
    let peer_lease = central
        .acquire_lease(&id, "peer", Duration::from_secs(60))
        .await
        .unwrap();
    let committed = central.load_account(&id).await.unwrap().unwrap();
    assert_eq!(committed.revision, 2);
    assert_eq!(committed.vault["revision"], 2);
    assert_eq!(
        committed.vault["auth"]["tokens"]["refresh_token"],
        "synthetic-rotated-refresh"
    );
    assert_eq!(
        std::fs::read_to_string(fixture._root.path().join("count")).unwrap(),
        "1"
    );
    assert!(owner_ref.lock().await.rpc.is_none());
    central.release_lease(&peer_lease).await.unwrap();
}

#[tokio::test]
async fn retry_keeps_recovery_epoch_after_the_native_process_stops() {
    let mut fixture = Fixture::new(Duration::from_secs(1)).await;
    let central = fixture.attach_refresh_store("").await;
    let id = account_key("test", "fixture");
    let lease = central
        .acquire_lease(&id, &fixture.broker.holder_id, Duration::from_secs(60))
        .await
        .unwrap();
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    {
        let mut owner = owner_ref.lock().await;
        owner.rpc.as_mut().unwrap().shutdown().await.unwrap();
        owner.rpc = None;
        owner.available = false;
        owner.routing_refused = true;
    }
    assert_eq!(fixture.token().await, StatusCode::SERVICE_UNAVAILABLE);
    assert!(
        central
            .renew(&lease, Duration::from_secs(60))
            .await
            .unwrap()
    );
    assert!(
        central
            .acquire_lease(&id, "peer", Duration::from_secs(60))
            .await
            .is_err()
    );
    central.release_lease(&lease).await.unwrap();
}

#[tokio::test]
async fn capacity_http_requires_authorized_account_and_shares_selection_policy() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let app = api_routes().with_state(fixture.broker.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let client = reqwest::Client::new();
    let report = |alias: &str, id: &str| {
        json!({"account_capacity":{
            "alias":alias,"model":"gpt-6.1-sol","event_id":id,"outcome":"overloaded","session_id":null,"observed_at":chrono::Utc::now().timestamp()
        }})
    };
    let event_url = format!("{address}/v1/relay/capacity-events");
    assert_eq!(
        client
            .post(&event_url)
            .json(&report("fixture", "one"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        client
            .post(&event_url)
            .headers(fixture.headers.clone())
            .json(&report("someone-else", "one"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let plan_url = format!("{address}/v1/capacity/plan");
    let plan =
        |model: &str| json!({"model":model,"session_id":null,"failed_alias":null,"tried":[]});
    for _ in 0..4 {
        assert_eq!(
            client
                .post(&event_url)
                .headers(fixture.headers.clone())
                .json(&report("fixture", "one"))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let response: Value = client
        .post(&plan_url)
        .headers(fixture.headers.clone())
        .json(&plan("gpt-6.1-sol"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        response["alias"], "fixture",
        "duplicate delivery must not cool the account"
    );
    for id in ["two", "three"] {
        assert_eq!(
            client
                .post(&event_url)
                .headers(fixture.headers.clone())
                .json(&report("fixture", id))
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::NO_CONTENT
        );
    }
    let cooled: Value = client
        .post(&plan_url)
        .headers(fixture.headers.clone())
        .json(&plan("gpt-6.1-sol"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cooled["alias"].is_null());
    assert_eq!(cooled["reason"], "no_included_alternate");
    let unaffected: Value = client
        .post(&plan_url)
        .headers(fixture.headers.clone())
        .json(&plan("gpt-6-sol"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(unaffected["alias"], "fixture");
    task.abort();
}

#[tokio::test]
async fn capacity_success_reports_do_not_consume_stop_report_budget() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    let device = fixture
        .broker
        .authorize(&fixture.headers)
        .await
        .map_err(|e| e.reason)
        .unwrap();
    for i in 0..40 {
        let report: RelayEvent=serde_json::from_value(json!({"account_capacity":{
            "alias":"fixture","model":"gpt-6.1-sol","event_id":format!("completed-{i}"),"outcome":"completed","session_id":null,"observed_at":chrono::Utc::now().timestamp()
        }})).unwrap();
        assert!(
            fixture
                .broker
                .relay_accept(&device, report.validate().unwrap())
                .await
                .map_err(|e| e.reason)
                .unwrap()
        );
    }
    let stop: RelayEvent = serde_json::from_value(
        json!({"lane_stop":"capacity","http_status":200,"error_code":"server_is_overloaded"}),
    )
    .unwrap();
    assert!(
        fixture
            .broker
            .relay_accept(&device, stop.validate().unwrap())
            .await
            .map_err(|e| e.reason)
            .unwrap()
    );
}

#[tokio::test]
async fn catalog_needs_reconcile_tracks_shared_revision_and_safety_gates() {
    let fixture = Fixture::new(Duration::from_secs(2)).await;
    let owner_ref = fixture.broker.owners.read().await["fixture"].1.clone();
    let mut owner = owner_ref.lock().await;
    owner.vault.revision = 2;
    owner.shared_revision = Some(2);
    owner.routing_refused = false;

    assert!(!catalog_needs_reconcile(&owner, None, false, false));
    assert!(!catalog_needs_reconcile(&owner, Some(2), false, false));
    assert!(!catalog_needs_reconcile(&owner, Some(3), true, false));
    assert!(!catalog_needs_reconcile(&owner, Some(3), false, true));
    assert!(catalog_needs_reconcile(&owner, Some(3), false, false));

    // A replica fenced after a failed refresh still reconciles a peer renewal
    // when it has a trusted shared_revision baseline.
    owner.routing_refused = true;
    assert!(catalog_needs_reconcile(&owner, Some(3), false, false));

    // Startup quarantine (routing_refused with no shared_revision baseline) stays fenced.
    owner.shared_revision = None;
    assert!(!catalog_needs_reconcile(&owner, Some(3), false, false));

    // Unpublished local advance: reconcile only if PostgreSQL advances past shared_revision.
    owner.routing_refused = false;
    owner.vault.revision = 4;
    owner.shared_revision = Some(2);
    assert!(!catalog_needs_reconcile(&owner, Some(2), false, false));
    assert!(catalog_needs_reconcile(&owner, Some(3), false, false));
    assert!(catalog_needs_reconcile(&owner, Some(4), false, false));

    // A live child on this replica must never be reconciled by a catalog read.
    let binary = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    store::atomic_write(
        &owner.state.join("catalog-fixture.json"),
        &serde_json::to_vec(&json!({
            "mode_file": fixture._root.path().join("mode"),
            "refresh_counter": fixture._root.path().join("count"),
        }))
        .unwrap(),
    )
    .unwrap();
    store::atomic_write(&fixture._root.path().join("mode"), b"startup").unwrap();
    store::atomic_write(&fixture._root.path().join("count"), b"0").unwrap();
    owner.rpc = Some(Rpc::start(&binary, &owner.home).await.unwrap());
    assert!(!catalog_needs_reconcile(&owner, Some(5), false, false));
    if let Some(mut rpc) = owner.rpc.take() {
        rpc.shutdown().await.unwrap();
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_catalog_reconciles_peer_renewal_and_rotation_without_spawning_owner() {
    if std::env::var("DATABASE_URL").is_err() {
        assert_ne!(
            std::env::var("CI").ok().as_deref(),
            Some("true"),
            "DATABASE_URL required in CI"
        );
        return;
    }
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let with_token_expiry = |auth: &Value, exp: i64, suffix: &str| {
        let mut updated = auth.clone();
        let payload = updated["tokens"]["access_token"]
            .as_str()
            .unwrap()
            .split('.')
            .nth(1)
            .unwrap();
        let mut claims: Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(payload).unwrap()).unwrap();
        claims["exp"] = json!(exp);
        claims["jti"] = json!(suffix);
        updated["tokens"]["access_token"] = json!(format!(
            "header.{}.",
            URL_SAFE_NO_PAD.encode(claims.to_string())
        ));
        updated
    };

    let mut fixture = Fixture::with_expiry(Duration::from_secs(2), Some(1)).await;
    let initial = CentralStore::from_mode(
        StoreMode::Postgres,
        &fixture.broker.state,
        &fixture.broker.key,
    )
    .await
    .unwrap();
    let (central, control, schema) = initial.isolated_test_schema().await.unwrap();
    fixture
        .attach_refresh_store_using(central.clone(), "startup")
        .await;
    let id = account_key("test", "fixture");
    {
        let mut owners = fixture.broker.owners.write().await;
        let owner = owners.remove("fixture").unwrap();
        owners.insert(id.clone(), owner);
    }
    let owner_ref = fixture.broker.owners.read().await[&id].1.clone();
    let base_record = {
        let mut owner = owner_ref.lock().await;
        if let Some(mut rpc) = owner.rpc.take() {
            rpc.shutdown().await.unwrap();
        }
        owner.refresh_enabled = false;
        owner.persist_shared_revision(1).unwrap();
        owner.available = false;
        owner.routing_refused = false;
        Broker::owner_record(&owner).unwrap()
    };

    // 1. Baseline: no peer revision advance -> listing keeps owner unavailable with 0 usage fetches.
    let baseline = fixture.list().await;
    assert_eq!(baseline["available"], json!(false));
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);

    // 2. Peer commits revision 2 WITHOUT a completed login renewal -> credential updates,
    //    but owner stays unavailable.
    let mut rotated_record = base_record.clone();
    rotated_record.revision = 2;
    rotated_record.vault["revision"] = json!(2);
    rotated_record.vault["auth"] =
        with_token_expiry(&base_record.vault["auth"], 4_102_444_800, "v2-rot");
    central.save_account(&rotated_record).await.unwrap();
    let after_non_renewal = fixture.list().await;
    assert_eq!(after_non_renewal["available"], json!(false));
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 0);
    {
        let owner = owner_ref.lock().await;
        assert_eq!(owner.vault.revision, 2);
        assert_eq!(owner.shared_revision, Some(2));
        assert!(owner.rpc.is_none());
    }

    // 3. Peer commits revision 3 WITH a completed login renewal -> listing reconciles
    //    from PostgreSQL, restores availability, and fetches fresh usage without spawning an owner.
    let mut renewed_record = base_record.clone();
    renewed_record.revision = 3;
    renewed_record.vault["revision"] = json!(3);
    renewed_record.vault["auth"] =
        with_token_expiry(&base_record.vault["auth"], 4_102_444_800, "v3-renew");
    central.save_account(&renewed_record).await.unwrap();
    control
        .execute(
            &format!(
                "INSERT INTO {schema}.central_login_operations \
                 (user_id, id, account_id, alias, device_id, phase, holder_id, expires_at, encrypted_payload, selected_reserved, completed_revision) \
                 VALUES ('test', 'peer-renewal-1', $1, 'fixture', 'dev-1', 'completed', 'peer-replica', clock_timestamp() + interval '60 seconds', E'\\\\x00', false, 3)"
            ),
            &[&id],
        )
        .await
        .unwrap();

    let after_renewal = fixture.list().await;
    assert_eq!(
        (
            after_renewal["available"].clone(),
            after_renewal["usageStale"].clone(),
        ),
        (json!(true), json!(false)),
        "listing on a non-renewal replica must reconcile a peer renewal"
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 1);
    {
        let owner = owner_ref.lock().await;
        assert_eq!(owner.vault.revision, 3);
        assert_eq!(owner.shared_revision, Some(3));
        assert!(owner.available);
        assert!(
            owner.rpc.is_none() && !owner.refresh_enabled,
            "catalog reconciliation must never spawn a refresh owner"
        );
    }

    // 4. Healthy owner with locally expired token reconciles peer rotation at revision 4.
    {
        let mut owner = owner_ref.lock().await;
        owner.vault.auth = with_token_expiry(&owner.vault.auth, 1, "v3-stale-local");
    }
    let mut rotated_healthy = base_record;
    rotated_healthy.revision = 4;
    rotated_healthy.vault["revision"] = json!(4);
    rotated_healthy.vault["auth"] = with_token_expiry(
        &rotated_healthy.vault["auth"],
        4_102_444_800,
        "v4-fresh-rot",
    );
    central.save_account(&rotated_healthy).await.unwrap();
    let after_rotation = fixture.list().await;
    assert_eq!(
        (
            after_rotation["available"].clone(),
            after_rotation["usageStale"].clone(),
            after_rotation["usageError"].clone(),
        ),
        (json!(true), json!(false), json!(null)),
        "listing must reconcile peer token rotations instead of reporting access_expired"
    );
    assert_eq!(fixture.requests.load(Ordering::SeqCst), 2);

    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
