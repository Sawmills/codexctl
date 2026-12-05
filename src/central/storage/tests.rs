use super::*;
use crate::central::storage::test_support::bootstrap;

fn record(id: &str, revision: i64) -> CredentialRecord {
    CredentialRecord {
        account_id: id.into(),
        user_id: Some("user".into()),
        alias: "seat".into(),
        workspace: Some("workspace".into()),
        login: Some(id.into()),
        vault: serde_json::json!({"refresh":"secret"}),
        revision,
    }
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_refresh_claim_and_publication_share_account_first_lock_order() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[46; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    shared.save_account(&record("seat", 1)).await.unwrap();
    let lease = shared
        .acquire_lease("seat", "publisher", Duration::from_secs(60))
        .await
        .unwrap();
    // Pause the contender after its account read but before its lease row
    // lock. Publication must not take the lease while waiting on that read.
    control
        .batch_execute(
            r#"
        CREATE FUNCTION hold_claim() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
            PERFORM pg_advisory_xact_lock(hashtextextended(current_schema(),13276));
            RETURN NEW;
        END $$;
        CREATE TRIGGER hold_claim BEFORE INSERT ON account_refresh_leases
            FOR EACH ROW EXECUTE FUNCTION hold_claim();
    "#,
        )
        .await
        .unwrap();
    control
        .batch_execute(
            "BEGIN; SELECT pg_advisory_xact_lock(hashtextextended(current_schema(),13276))",
        )
        .await
        .unwrap();
    let blocker: i32 = control
        .query_one("SELECT pg_backend_pid()", &[])
        .await
        .unwrap()
        .get(0);
    let claimant = shared.clone();
    let claim = tokio::spawn(async move {
        claimant
            .acquire_lease("seat", "contender", Duration::from_secs(60))
            .await
    });
    let claim_pid: i32 = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(row) = control.query_opt(
                "SELECT pid FROM pg_locks WHERE NOT granted AND $1=ANY(pg_blocking_pids(pid)) LIMIT 1", &[&blocker]
            ).await.unwrap() { break row.get(0); }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("stage: contender reaches lease insertion gate");
    let publisher = shared.clone();
    let publication =
        tokio::spawn(async move { publisher.fenced_write(&lease, &record("seat", 2)).await });
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let waiting: bool = control.query_one(
                "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE NOT granted AND $1=ANY(pg_blocking_pids(pid)))", &[&claim_pid]
            ).await.unwrap().get(0);
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }).await.expect("stage: publication waits for contender's account read");
    control.batch_execute("COMMIT").await.unwrap();
    let published = tokio::time::timeout(Duration::from_secs(5), publication)
        .await
        .expect("stage: publication finishes after claim gate releases")
        .unwrap();
    assert!(
        matches!(published, Ok(true)),
        "publication must avoid lock inversion: {published:?}"
    );
    let claimed = tokio::time::timeout(Duration::from_secs(5), claim)
        .await
        .expect("stage: contending claim finishes")
        .unwrap();
    let error = claimed.expect_err("live publisher keeps its lease");
    assert!(
        format!("{error:#}").contains("refresh lease is held"),
        "claim must report contention, not deadlock: {error:?}"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_refresh_claim_does_not_wait_on_login_admission() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[45; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    shared
        .save_account(&record("active-seat", 1))
        .await
        .unwrap();
    let mut unrelated = record("unrelated-seat", 1);
    unrelated.alias = "other-seat".into();
    shared.save_account(&unrelated).await.unwrap();
    let CentralStore::Postgres(db) = &shared else {
        unreachable!()
    };
    let admission = db.admission_client().await.unwrap();
    control
        .batch_execute(
            "BEGIN; SELECT pg_advisory_xact_lock(hashtextextended(current_schema(),12484)); SELECT account_id FROM central_accounts WHERE account_id='unrelated-seat' FOR UPDATE",
        )
        .await
        .unwrap();
    let claimed = tokio::time::timeout(
        Duration::from_secs(1),
        shared.acquire_lease(
            "active-seat",
            "independent-refresh",
            Duration::from_secs(60),
        ),
    )
    .await;
    control.batch_execute("ROLLBACK").await.unwrap();
    drop(admission);
    let lease = claimed
        .expect("normal refresh claim must not wait for login admission or another account's row")
        .unwrap();
    assert!(shared.release_lease(&lease).await.unwrap());
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_removed_account_never_decrypts_or_falls_back_to_a_stale_file_copy() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[44; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    shared
        .save_account(&record("removed-seat", 1))
        .await
        .unwrap();
    control.execute(
        "UPDATE central_accounts SET deleted_at=clock_timestamp(),encrypted_vault=decode('00','hex') WHERE account_id='removed-seat'", &[]
    ).await.unwrap();
    assert!(matches!(
        shared.account_state("removed-seat").await.unwrap(),
        AccountState::Removed
    ));
    assert!(matches!(
        shared.account_by_alias_state("user", "seat").await.unwrap(),
        AccountState::Removed
    ));
    assert!(shared.load_account("removed-seat").await.unwrap().is_none());
    assert!(
        shared
            .save_account(&record("removed-seat", 2))
            .await
            .err()
            .unwrap()
            .is::<AccountRemoved>()
    );
    assert!(matches!(
        shared.account_state("never-saved").await.unwrap(),
        AccountState::Missing
    ));
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_removed_account_cannot_keep_or_acquire_refresh_custody() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[43; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    shared
        .save_account(&record("removed-seat", 1))
        .await
        .unwrap();
    let lease = shared
        .acquire_lease("removed-seat", "first", Duration::from_secs(60))
        .await
        .unwrap();
    control.execute("UPDATE central_accounts SET deleted_at=clock_timestamp() WHERE account_id='removed-seat'",&[]).await.unwrap();
    assert!(
        !shared.renew(&lease, Duration::from_secs(60)).await.unwrap(),
        "a removed account cannot extend refresh custody"
    );
    assert!(
        shared.release_lease(&lease).await.unwrap(),
        "custody can still be safely released"
    );
    assert!(
        shared
            .acquire_lease("removed-seat", "second", Duration::from_secs(60))
            .await
            .is_err(),
        "a removed account cannot acquire refresh custody"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn token_evidence_follows_the_lease_and_the_credential_revision() {
    use super::super::fast_path::{Billing, Observation};
    use crate::api;
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[23; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    shared.save_account(&record("a", 1)).await.unwrap();
    let lease = shared
        .acquire_lease("a", "holder", Duration::from_secs(60))
        .await
        .unwrap();
    let billing = Billing {
        class: api::BillingClass::RateLimited,
        plan_type: Some("plus".into()),
        usage: Some(crate::statusline::Usage {
            age_seconds: 0,
            weekly_used_percent: Some(12.0),
            weekly_resets_at: Some(4_102_444_800),
            five_hour_used_percent: Some(40.0),
            five_hour_resets_at: None,
            allowed: Some(true),
            limit_reached: Some(false),
            max_used_percent: Some(40.0),
        }),
        peak_used_percent: Some(40.0),
        age: Duration::from_secs(1),
    };
    let observed = |auth: &str, routing: u64, billing: Option<Billing>| Observation {
        auth_revision: auth.into(),
        routing_age: Duration::from_secs(routing),
        billing,
    };
    // A changed credential publishes its evidence.
    assert!(
        shared
            .fenced_write_with_evidence(
                &lease,
                &record("a", 2),
                Some(&observed("rev-2", 2, Some(billing.clone())))
            )
            .await
            .unwrap()
    );
    let read = shared
        .fast_token_read("a")
        .await
        .unwrap()
        .active()
        .unwrap()
        .expect("account");
    assert_eq!((read.revision, read.alias.as_str()), (2, "seat"));
    assert!(!read.fenced);
    assert!(read.now > 1_700_000_000);
    let evidence = read.evidence.expect("evidence");
    assert_eq!(
        (evidence.auth_revision.as_str(), evidence.account_revision),
        ("rev-2", 2)
    );
    assert!(evidence.routing_supported);
    assert!(evidence.routing_age >= Duration::from_secs(2));
    assert!(evidence.routing_age < Duration::from_secs(30));
    let cached = evidence.billing.expect("billing evidence");
    assert_eq!(cached.class, api::BillingClass::RateLimited);
    assert!(cached.age >= Duration::from_secs(1));
    let usage = cached.usage.expect("typed usage");
    assert_eq!(
        (
            usage.five_hour_used_percent,
            usage.max_used_percent,
            usage.weekly_resets_at
        ),
        (Some(40.0), Some(40.0), Some(4_102_444_800))
    );
    // An unchanged credential commits fresh routing and keeps billing.
    assert!(
        shared
            .fenced_write_with_evidence(&lease, &record("a", 2), Some(&observed("rev-2", 0, None)))
            .await
            .unwrap()
    );
    let evidence = shared
        .fast_token_read("a")
        .await
        .unwrap()
        .active()
        .unwrap()
        .unwrap()
        .evidence
        .unwrap();
    assert!(evidence.routing_age < Duration::from_secs(2));
    assert_eq!(
        evidence.billing.unwrap().class,
        api::BillingClass::RateLimited
    );
    // A new credential revision without a billing read drops old billing.
    assert!(
        shared
            .fenced_write_with_evidence(&lease, &record("a", 3), Some(&observed("rev-3", 0, None)))
            .await
            .unwrap()
    );
    let evidence = shared
        .fast_token_read("a")
        .await
        .unwrap()
        .active()
        .unwrap()
        .unwrap()
        .evidence
        .unwrap();
    assert_eq!(
        (evidence.auth_revision.as_str(), evidence.account_revision),
        ("rev-3", 3)
    );
    assert!(evidence.billing.is_none());
    // Withdrawal leaves a tombstone that reads ignore; a new observation
    // under the lease reactivates the row without the old billing.
    shared.clear_token_evidence("a").await.unwrap();
    assert!(
        shared
            .fast_token_read("a")
            .await
            .unwrap()
            .active()
            .unwrap()
            .unwrap()
            .evidence
            .is_none()
    );
    let tombstoned: bool = control
        .query_one(
            "SELECT deleted_at IS NOT NULL FROM central_token_evidence WHERE account_id='a'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert!(tombstoned, "withdrawal must not delete the row");
    assert!(
        shared
            .fenced_write_with_evidence(&lease, &record("a", 3), Some(&observed("rev-3", 0, None)))
            .await
            .unwrap()
    );
    let evidence = shared
        .fast_token_read("a")
        .await
        .unwrap()
        .active()
        .unwrap()
        .unwrap()
        .evidence
        .unwrap();
    assert_eq!(evidence.auth_revision, "rev-3");
    assert!(evidence.billing.is_none());
    // A lost lease publishes neither credential nor evidence.
    assert!(shared.release_lease(&lease).await.unwrap());
    assert!(
        !shared
            .fenced_write_with_evidence(&lease, &record("a", 3), Some(&observed("rev-x", 0, None)))
            .await
            .unwrap()
    );
    let evidence = shared
        .fast_token_read("a")
        .await
        .unwrap()
        .active()
        .unwrap()
        .unwrap()
        .evidence
        .unwrap();
    assert_eq!(evidence.auth_revision, "rev-3");
    // A tombstoned account is never read.
    control
        .execute(
            "UPDATE central_accounts SET deleted_at=clock_timestamp() WHERE account_id='a'",
            &[],
        )
        .await
        .unwrap();
    assert!(matches!(
        shared.fast_token_read("a").await.unwrap(),
        AccountState::Removed
    ));
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[tokio::test]
async fn file_store_fences_stale_lease_and_consumes_challenge_once() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[3; 32]).unwrap();
    let store = CentralStore::File(FileStore {
        state: root.path().into(),
        key: key.clone(),
    });
    bootstrap(&store).await.unwrap();
    store.save_account(&record("a", 1)).await.unwrap();
    let first = store
        .acquire_lease("a", "one", Duration::from_secs(60))
        .await
        .unwrap();
    assert!(store.renew(&first, Duration::from_secs(120)).await.unwrap());
    assert!(store.fenced_write(&first, &record("a", 2)).await.unwrap());
    let bumped = store
        .acquire_lease("a", "one", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(bumped.epoch, first.epoch + 1);
    let second = store
        .acquire_lease("a", "two", Duration::from_secs(60))
        .await;
    assert!(second.is_err());
    store
        .create_enrollment("challenge", b"payload", Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(
        store.consume_enrollment("challenge").await.unwrap(),
        Some(b"payload".to_vec())
    );
    assert_eq!(store.consume_enrollment("challenge").await.unwrap(), None);
}

#[tokio::test]
async fn two_file_instances_have_one_live_lease_holder() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[4; 32]).unwrap();
    let first = CentralStore::File(FileStore {
        state: root.path().into(),
        key: key.clone(),
    });
    let second = first.clone();
    bootstrap(&first).await.unwrap();
    first
        .save_account(&record("lease-account", 1))
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        first.acquire_lease("lease-account", "pod-a:boot-a", Duration::from_secs(60)),
        second.acquire_lease("lease-account", "pod-b:boot-b", Duration::from_secs(60)),
    );
    assert!(
        left.is_ok() ^ right.is_ok(),
        "exactly one instance may hold a live lease"
    );
}

#[tokio::test]
async fn releasing_a_lease_allows_a_restarted_holder_to_refresh_immediately() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[7; 32]).unwrap();
    let first = CentralStore::File(FileStore {
        state: root.path().into(),
        key: key.clone(),
    });
    let restarted = first.clone();
    bootstrap(&first).await.unwrap();
    first
        .save_account(&record("restart-account", 1))
        .await
        .unwrap();
    let lease = first
        .acquire_lease("restart-account", "pod-a:boot-a", Duration::from_secs(120))
        .await
        .unwrap();
    assert!(first.release_lease(&lease).await.unwrap());
    let replacement = restarted
        .acquire_lease("restart-account", "pod-b:boot-b", Duration::from_secs(120))
        .await
        .unwrap();
    assert_eq!(replacement.holder_id, "pod-b:boot-b");
}

#[tokio::test]
async fn distinct_owner_keys_preserve_two_users_in_one_workspace() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[5; 32]).unwrap();
    let store = CentralStore::File(FileStore {
        state: root.path().into(),
        key: key.clone(),
    });
    bootstrap(&store).await.unwrap();
    let mut first = record("user-a/seat", 10);
    first.user_id = Some("user-a".into());
    first.workspace = Some("shared-workspace".into());
    let mut second = record("user-b/seat", 10);
    second.user_id = Some("user-b".into());
    second.workspace = Some("shared-workspace".into());
    store.save_account(&first).await.unwrap();
    store.save_account(&second).await.unwrap();
    assert!(store.load_account("user-a/seat").await.unwrap().is_some());
    assert!(store.load_account("user-b/seat").await.unwrap().is_some());
}

#[tokio::test]
async fn credential_revision_rejects_a_skewed_unleased_write() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[6; 32]).unwrap();
    let store = CentralStore::File(FileStore {
        state: root.path().into(),
        key: key.clone(),
    });
    bootstrap(&store).await.unwrap();
    store.save_account(&record("skewed", 200)).await.unwrap();
    store.save_account(&record("skewed", 100)).await.unwrap();
    assert_eq!(
        store
            .load_account("skewed")
            .await
            .unwrap()
            .unwrap()
            .revision,
        200
    );
}

#[cfg(feature = "central-real-db-tests")]
fn claims_auth(subject: Option<&str>, uid: Option<&str>) -> Value {
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    let mut claims =
        serde_json::json!({"https://api.openai.com/auth":{"chatgpt_account_id":"claim-workspace"}});
    if let Some(sub) = subject {
        claims["sub"] = serde_json::json!(sub);
    }
    if let Some(uid) = uid {
        claims["https://api.openai.com/auth"]["chatgpt_user_id"] = serde_json::json!(uid);
    }
    serde_json::json!({"tokens":{"account_id":"claim-workspace","access_token":format!("header.{}.",URL_SAFE_NO_PAD.encode(claims.to_string())),"refresh_token":"synthetic"}})
}
#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_migration_retains_login_claims_when_a_later_capture_omits_them() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[21; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    let mut original = record("original", 1);
    original.workspace = Some("claim-workspace".into());
    original.login = Some("stable-sub".into());
    original.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),Some("stable-uid"))});
    shared.save_account(&original).await.unwrap();
    // The prior schema stored the token, but had no namespaced claim table.
    control
        .batch_execute(
            "DROP TABLE central_account_claims; DROP TABLE central_account_identity_claims; DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE central_identity_migration_progress",
        )
        .await
        .unwrap();
    bootstrap(&shared).await.unwrap();
    original.revision = 2;
    original.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),None)});
    shared.save_account(&original).await.unwrap();
    let mut duplicate = record("duplicate", 1);
    duplicate.workspace = Some("claim-workspace".into());
    duplicate.login = None;
    duplicate.vault = serde_json::json!({"auth":claims_auth(None,Some("stable-uid"))});
    assert!(
        shared.save_account(&duplicate).await.is_err(),
        "migration must retain the UID proof after the current token omits it"
    );
    assert!(
        shared.load_account("duplicate").await.unwrap().is_none(),
        "refusal must roll back account creation"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_migration_preserves_claim_history_after_legacy_account_cascade() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[23; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    let mut original = record("original", 1);
    original.workspace = Some("claim-workspace".into());
    original.login = Some("stable-sub".into());
    original.vault =
        serde_json::json!({"auth":claims_auth(Some("stable-sub"),Some("retained-uid"))});
    shared.save_account(&original).await.unwrap();
    original.revision = 2;
    original.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),None)});
    shared.save_account(&original).await.unwrap();
    // An installed migration-4 FK must remain compatible. Its cascade may
    // remove the legacy projection, but cannot erase authoritative history.
    control.batch_execute("ALTER TABLE central_account_claims DROP CONSTRAINT IF EXISTS central_account_claims_account_id_fkey; ALTER TABLE central_account_claims ADD CONSTRAINT central_account_claims_account_id_fkey FOREIGN KEY(account_id) REFERENCES central_accounts(account_id) ON DELETE CASCADE").await.unwrap();
    control
        .batch_execute("DROP TABLE IF EXISTS central_account_identity_claims; DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE central_identity_migration_progress")
        .await
        .unwrap();
    bootstrap(&shared).await.unwrap();
    bootstrap(&shared).await.unwrap();
    control
        .execute(
            "DELETE FROM central_accounts WHERE account_id='original'",
            &[],
        )
        .await
        .unwrap();
    let mut copy = record("copy", 1);
    copy.workspace = Some("claim-workspace".into());
    copy.login = None;
    copy.vault = serde_json::json!({"auth":claims_auth(None,Some("retained-uid"))});
    assert!(
        shared.save_account(&copy).await.is_err(),
        "a legacy cascade must not free a retained identity claim"
    );
    assert!(shared.load_account("copy").await.unwrap().is_none());
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_account_save_ignores_only_its_own_identity_reservation() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[24; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    let mut original = record("original", 1);
    original.workspace = Some("claim-workspace".into());
    original.login = Some("stable-sub".into());
    original.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),None)});
    shared.save_account(&original).await.unwrap();
    control.batch_execute("INSERT INTO central_login_operations(user_id,id,account_id,alias,device_id,phase,holder_id,expires_at,encrypted_payload) VALUES('user','own-reservation','original','original','machine','candidate','holder',clock_timestamp()+interval '30 seconds','\\x00'); INSERT INTO central_login_identity_reservations(workspace,namespace,claim,user_id,id) VALUES('claim-workspace','sub','stable-sub','user','own-reservation')").await.unwrap();
    original.revision = 2;
    shared
        .save_account(&original)
        .await
        .expect("the selected account must not conflict with its own reservation");
    assert_eq!(
        shared
            .load_account("original")
            .await
            .unwrap()
            .unwrap()
            .revision,
        2
    );
    let mut copy = original.clone();
    copy.account_id = "copy".into();
    copy.alias = "copy".into();
    copy.revision = 1;
    assert!(
        shared.save_account(&copy).await.is_err(),
        "another account remains fenced"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_current_identity_helpers_exclude_deleted_accounts_but_retain_proof() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[30; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    let mut saved = record("deleted-seat", 1);
    saved.workspace = Some("claim-workspace".into());
    saved.login = Some("stable-sub".into());
    saved.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),Some("stable-uid"))});
    shared.save_account(&saved).await.unwrap();
    let sql = "SELECT central_login_identity_agrees('claim-workspace','stable-uid','stable-sub','deleted-seat'),central_login_identity_matches('claim-workspace','stable-uid','stable-sub','deleted-seat'),central_login_identity_agrees('claim-workspace','{\"uid\":\"stable-uid\",\"sub\":\"stable-sub\"}'::jsonb,'deleted-seat'),central_login_identity_matches('claim-workspace','{\"uid\":\"stable-uid\",\"sub\":\"stable-sub\"}'::jsonb,'deleted-seat')";
    let live = control.query_one(sql, &[]).await.unwrap();
    for column in 0..4 {
        assert!(live.get::<_, bool>(column));
    }
    control.execute("UPDATE central_accounts SET deleted_at=clock_timestamp() WHERE account_id='deleted-seat'", &[]).await.unwrap();
    let deleted = control.query_one(sql, &[]).await.unwrap();
    for column in 0..4 {
        assert!(
            !deleted.get::<_, bool>(column),
            "deleted accounts cannot match current operations"
        );
    }
    saved.account_id = "copy".into();
    saved.alias = "copy".into();
    assert!(
        shared.save_account(&saved).await.is_err(),
        "deletion must not free retained proof"
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_migration_rolls_back_layout_when_schema_version_recording_fails() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[29; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    control.batch_execute("DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE central_identity_migration_progress; ALTER TABLE central_login_operations ALTER COLUMN account_id SET NOT NULL; CREATE FUNCTION fail_schema_version() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.version=6 THEN RAISE EXCEPTION 'synthetic schema version failure'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_schema_version BEFORE INSERT ON central_schema_migrations FOR EACH ROW EXECUTE FUNCTION fail_schema_version()").await.unwrap();
    assert!(bootstrap(&shared).await.is_err());
    let unchanged = control.query_one("SELECT (SELECT max(version) FROM central_schema_migrations), (SELECT attnotnull FROM pg_attribute WHERE attrelid='central_login_operations'::regclass AND attname='account_id'), to_regclass('central_identity_migration_progress') IS NULL", &[]).await.unwrap();
    assert_eq!(unchanged.get::<_, i32>(0), 3);
    assert!(unchanged.get::<_, bool>(1), "failed layout must roll back");
    assert!(
        unchanged.get::<_, bool>(2),
        "failed source fence must roll back"
    );
    control
        .batch_execute("DROP TRIGGER fail_schema_version ON central_schema_migrations")
        .await
        .unwrap();
    bootstrap(&shared).await.unwrap();
    shared.require_identity_ready().await.unwrap();
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_identity_migration_bounds_each_committed_backfill_batch() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[25; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    for index in 0..100 {
        let mut saved = record(&format!("batch-{index:03}"), 1);
        saved.workspace = Some("claim-workspace".into());
        saved.login = Some(format!("batch-sub-{index:03}"));
        saved.vault = serde_json::json!({"auth":claims_auth(saved.login.as_deref(),Some(&format!("batch-uid-{index:03}")))});
        shared.save_account(&saved).await.unwrap();
    }
    // Simulate the supported legacy database before migration readiness.
    control.batch_execute("TRUNCATE central_account_identity_claims; DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE IF EXISTS central_identity_migration_progress").await.unwrap();
    control.batch_execute("CREATE TABLE batch_observations(xid BIGINT PRIMARY KEY,claim_writes INTEGER NOT NULL); CREATE FUNCTION check_batch_bound() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE writes INTEGER; BEGIN INSERT INTO batch_observations VALUES(txid_current(),1) ON CONFLICT(xid) DO UPDATE SET claim_writes=batch_observations.claim_writes+1 RETURNING claim_writes INTO writes; IF writes>64 THEN RAISE EXCEPTION 'migration transaction exceeded bounded claim work'; END IF; RETURN NEW; END $$; CREATE TRIGGER check_batch_bound BEFORE INSERT ON central_account_identity_claims FOR EACH ROW EXECUTE FUNCTION check_batch_bound()").await.unwrap();
    bootstrap(&shared)
        .await
        .expect("migration must commit bounded batches rather than the entire inventory");
    let observed = control
        .query_one(
            "SELECT count(*),max(claim_writes) FROM batch_observations",
            &[],
        )
        .await
        .unwrap();
    assert!(
        observed.get::<_, i64>(0) > 1,
        "inventory must span several committed transactions"
    );
    assert!(observed.get::<_, i32>(1) <= 64);
    let retained: i64 = control
        .query_one(
            "SELECT count(*) FROM central_account_identity_claims WHERE deleted_at IS NULL",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(
        retained, 200,
        "all UID and subject facts survive the bounded copy"
    );
    bootstrap(&shared).await.unwrap();
    assert_eq!(
        control
            .query_one("SELECT count(*) FROM central_account_identity_claims", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        200
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_identity_migration_resumes_after_a_failed_batch_before_readiness() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[26; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    for index in 0..50 {
        let mut saved = record(&format!("resume-{index:03}"), 1);
        saved.workspace = Some("claim-workspace".into());
        saved.login = Some(format!("resume-sub-{index:03}"));
        saved.vault = serde_json::json!({"auth":claims_auth(saved.login.as_deref(),Some(&format!("resume-uid-{index:03}")))});
        shared.save_account(&saved).await.unwrap();
    }
    control.batch_execute("TRUNCATE central_account_identity_claims; DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE central_identity_migration_progress; CREATE FUNCTION fail_second_batch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN IF NEW.claim='resume-sub-040' THEN RAISE EXCEPTION 'synthetic migration interruption'; END IF; RETURN NEW; END $$; CREATE TRIGGER fail_second_batch BEFORE INSERT ON central_account_identity_claims FOR EACH ROW EXECUTE FUNCTION fail_second_batch()").await.unwrap();
    assert!(bootstrap(&shared).await.is_err());
    assert!(
        shared.require_identity_ready().await.is_err(),
        "a partial migration must not enable serving"
    );
    let partial: i64 = control
        .query_one("SELECT count(*) FROM central_account_identity_claims", &[])
        .await
        .unwrap()
        .get(0);
    assert!(
        partial > 0 && partial < 100,
        "the earlier batch commits while the interrupted one rolls back"
    );
    let checkpoint: i64 = control
        .query_one(
            "SELECT records FROM central_identity_migration_progress WHERE stage='claims'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(checkpoint, partial, "proof and progress commit together");
    assert!(
        control
            .execute(
                "UPDATE central_accounts SET revision=revision+1 WHERE account_id='resume-000'",
                &[]
            )
            .await
            .is_err(),
        "source mutations must refuse while cutover is incomplete"
    );
    control
        .batch_execute("DROP TRIGGER fail_second_batch ON central_account_identity_claims")
        .await
        .unwrap();
    bootstrap(&shared).await.unwrap();
    shared.require_identity_ready().await.unwrap();
    control
        .batch_execute("SET search_path TO pg_catalog")
        .await
        .unwrap();
    let allowed=control.execute(&format!("UPDATE {schema}.central_accounts SET revision=revision WHERE account_id='resume-000'"),&[]).await;
    control
        .batch_execute(&format!("SET search_path TO {schema}"))
        .await
        .unwrap();
    allowed.expect("the schema-qualified trigger must use its own migration state");
    assert_eq!(
        control
            .query_one("SELECT count(*) FROM central_account_identity_claims", &[])
            .await
            .unwrap()
            .get::<_, i64>(0),
        100
    );
    assert_eq!(
        shared
            .load_account("resume-000")
            .await
            .unwrap()
            .unwrap()
            .revision,
        1
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_migration_preserves_legacy_candidate_proof_and_receipt_fences() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[27; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    let mut saved = record("legacy-seat", 1);
    saved.workspace = Some("claim-workspace".into());
    saved.login = Some("stable-sub".into());
    saved.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),None)});
    shared.save_account(&saved).await.unwrap();
    let grant = claims_auth(Some("stable-sub"), Some("candidate-uid"));
    let payload = vault::encrypt_bytes(
        &key,
        &serde_json::to_vec(&serde_json::json!({"candidate":grant})).unwrap(),
    )
    .unwrap();
    control.execute("INSERT INTO central_login_operations(user_id,id,account_id,alias,device_id,phase,sequence,holder_id,epoch,expires_at,encrypted_payload,candidate_workspace,candidate_login) VALUES('user','legacy-operation','legacy-seat','seat','machine','rejected',42,'old-holder',7,clock_timestamp()-interval '1 second',$1,'claim-workspace','stable-sub')",&[&payload]).await.unwrap();
    control.batch_execute("INSERT INTO central_login_identity_reservations(workspace,namespace,claim,user_id,id) VALUES('claim-workspace','uid','candidate-uid','user','legacy-operation'),('claim-workspace','sub','stable-sub','user','legacy-operation'); DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE central_identity_migration_progress").await.unwrap();
    bootstrap(&shared).await.unwrap();
    bootstrap(&shared).await.unwrap();
    let migrated = shared
        .login_get("user", "legacy-operation")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(migrated.phase, login::LoginPhase::Rejected);
    assert_eq!(migrated.sequence, 42);
    assert_eq!(migrated.epoch, 7);
    assert_eq!(migrated.payload.candidate, Some(grant));
    let typed=control.query_one("SELECT candidate_uid,candidate_sub FROM central_login_operations WHERE id='legacy-operation'",&[]).await.unwrap();
    assert_eq!(typed.get::<_, String>(0), "candidate-uid");
    assert_eq!(typed.get::<_, String>(1), "stable-sub");
    let legacy=control.query_one("SELECT account_id,encrypted_payload,sequence FROM central_login_operations WHERE id='legacy-operation'",&[]).await.unwrap();
    assert_eq!(legacy.get::<_, String>(0), "legacy-seat");
    assert_eq!(legacy.get::<_, Vec<u8>>(1), payload);
    assert_eq!(legacy.get::<_, i64>(2), 42);
    assert!(
        shared
            .acquire_lease("legacy-seat", "new-owner", Duration::from_secs(60))
            .await
            .is_err(),
        "expired rejected evidence keeps refresh fenced"
    );
    assert_eq!(
        control
            .query_one(
                "SELECT count(*) FROM central_login_identity_reservations WHERE deleted_at IS NULL",
                &[]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
        2
    );
    assert_eq!(control.query_one("SELECT count(*) FROM central_login_identity_reservation_history WHERE deleted_at IS NULL",&[]).await.unwrap().get::<_,i64>(0),2);
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_identity_migration_refuses_inventory_above_the_row_guard() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[28; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    shared.save_account(&record("guard-seat", 1)).await.unwrap();
    let payload = vault::encrypt_bytes(&key, b"{}").unwrap();
    control.execute("INSERT INTO central_login_operations(user_id,id,account_id,alias,device_id,phase,holder_id,expires_at,encrypted_payload) SELECT 'user',lpad(to_hex(i),64,'0'),'guard-seat','seat','machine','completed','old-holder',clock_timestamp(),$1 FROM generate_series(1,5001) i",&[&payload]).await.unwrap();
    control.batch_execute("DELETE FROM central_schema_migrations WHERE version>=4; DROP TABLE central_identity_migration_progress").await.unwrap();
    let error = bootstrap(&shared)
        .await
        .expect_err("over-budget source inventory must refuse");
    assert!(
        error
            .to_string()
            .contains("identity migration inventory exceeds 5000 source rows"),
        "{error:#}"
    );
    assert!(shared.require_identity_ready().await.is_err());
    assert_eq!(
        control
            .query_one(
                "SELECT count(*) FROM central_login_operations WHERE candidate_uid IS NOT NULL",
                &[]
            )
            .await
            .unwrap()
            .get::<_, i64>(0),
        0
    );
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_fenced_writes_preserve_each_learned_login_claim() {
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[22; 32]).unwrap();
    let shared = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (shared, control, schema) = shared.isolated_test_schema().await.unwrap();
    bootstrap(&shared).await.unwrap();
    let mut original = record("original", 1);
    original.workspace = Some("claim-workspace".into());
    original.login = Some("stable-sub".into());
    original.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),None)});
    shared.save_account(&original).await.unwrap();
    let lease = shared
        .acquire_lease("original", "holder", Duration::from_secs(60))
        .await
        .unwrap();
    for (revision, uid) in [(2, Some("learned-uid")), (3, None)] {
        original.revision = revision;
        original.vault = serde_json::json!({"auth":claims_auth(Some("stable-sub"),uid)});
        assert!(shared.fenced_write(&lease, &original).await.unwrap());
    }
    original.revision = 4;
    original.vault =
        serde_json::json!({"auth":claims_auth(Some("stable-sub"),Some("conflicting-uid"))});
    assert!(
        !shared.fenced_write(&lease, &original).await.unwrap(),
        "a learned UID must not change even if the subject agrees"
    );
    assert_eq!(
        shared
            .load_account("original")
            .await
            .unwrap()
            .unwrap()
            .revision,
        3
    );
    let mut duplicate = record("duplicate", 1);
    duplicate.workspace = Some("claim-workspace".into());
    duplicate.login = None;
    duplicate.vault = serde_json::json!({"auth":claims_auth(None,Some("learned-uid"))});
    assert!(
        shared.save_account(&duplicate).await.is_err(),
        "fenced credential writes must retain learned UID proof"
    );
    assert!(shared.load_account("duplicate").await.unwrap().is_none());
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_relay_bucket_does_not_wait_on_admission_connection() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[9; 32]).unwrap();
    let store = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (store, control, schema) = store.isolated_test_schema().await.unwrap();
    bootstrap(&store).await.unwrap();
    let CentralStore::Postgres(db) = &store else {
        unreachable!();
    };
    let _admission = db.admission_client().await.unwrap();
    let result = tokio::time::timeout(
        Duration::from_millis(250),
        store.relay_event_allowed("independent-device"),
    )
    .await;
    assert!(result.is_ok(), "relay bucket must use the general client");
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_relay_bucket_retirement_tombstones_and_cannot_revive_device() {
    if std::env::var("DATABASE_URL").is_err() {
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[9; 32]).unwrap();
    let store = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (store, control, schema) = store.isolated_test_schema().await.unwrap();
    bootstrap(&store).await.unwrap();
    assert!(store.relay_event_allowed("retired-device").await.unwrap());
    store
        .retire_relay_event_limiter("retired-device")
        .await
        .unwrap();
    let client = match &store {
        CentralStore::Postgres(db) => db.client().await.unwrap(),
        _ => unreachable!(),
    };
    let retired: bool = client
        .query_one(
            "SELECT deleted_at IS NOT NULL FROM central_relay_rate_limits WHERE device_id=$1",
            &[&"retired-device"],
        )
        .await
        .unwrap()
        .get(0);
    assert!(retired, "device limiter must retain a retirement tombstone");
    assert!(
        !store.relay_event_allowed("retired-device").await.unwrap(),
        "a retired limiter row must not be silently revived"
    );
    let still_retired: bool = client
        .query_one(
            "SELECT deleted_at IS NOT NULL FROM central_relay_rate_limits WHERE device_id=$1",
            &[&"retired-device"],
        )
        .await
        .unwrap()
        .get(0);
    assert!(still_retired);
    store
        .retire_relay_event_limiter("never-reported-device")
        .await
        .unwrap();
    assert!(
        !store
            .relay_event_allowed("never-reported-device")
            .await
            .unwrap(),
        "retiring before the first event must fence a late in-flight event"
    );
    let pre_retired: bool = client
        .query_one(
            "SELECT deleted_at IS NOT NULL FROM central_relay_rate_limits WHERE device_id=$1",
            &[&"never-reported-device"],
        )
        .await
        .unwrap()
        .get(0);
    assert!(pre_retired);
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}

#[cfg(feature = "central-real-db-tests")]
#[tokio::test]
async fn postgres_real_store_scenarios() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    if std::env::var("DATABASE_URL").is_err() {
        if std::env::var("CI").ok().as_deref() == Some("true") {
            panic!("DATABASE_URL must be set for PostgreSQL scenarios in CI");
        }
        return;
    }
    let root = tempfile::tempdir().unwrap();
    let key = root.path().join("key");
    vault::create_secret(&key, &[9; 32]).unwrap();
    let first = CentralStore::from_mode(StoreMode::Postgres, root.path(), &key)
        .await
        .unwrap();
    let (first, control, schema) = first.isolated_backfill_test_schema().await.unwrap();
    bootstrap(&first).await.unwrap();
    for _ in 0..32 {
        assert!(first.relay_event_allowed("shared-device").await.unwrap());
    }
    let mut replica = first.clone();
    if let CentralStore::Postgres(db) = &first {
        db.client()
            .await
            .unwrap()
            .execute(
                "UPDATE central_relay_rate_limits SET tokens=0,updated_at=clock_timestamp() WHERE device_id=$1",
                &[&"shared-device"],
            )
            .await
            .unwrap();
    }
    if let CentralStore::Postgres(db) = &mut replica {
        db.reset_connections();
    }
    assert!(
        !replica.relay_event_allowed("shared-device").await.unwrap(),
        "the per-device bucket must be shared across HA replicas"
    );
    if let CentralStore::Postgres(db) = &first {
        let client = db.client().await.unwrap();
        let query = "SELECT oid FROM pg_constraint WHERE conrelid='account_live_sessions'::regclass AND conname='account_live_sessions_account_id_fkey'";
        let before: u32 = client.query_one(query, &[]).await.unwrap().get(0);
        bootstrap(&first).await.unwrap();
        let after: u32 = client.query_one(query, &[]).await.unwrap().get(0);
        assert_eq!(
            before, after,
            "startup must not rebuild a valid live-session foreign key"
        );
    }

    let legacy_state = root.path().join("accounts").join("legacy-seat");
    crate::store::ensure_private_dir(&legacy_state).unwrap();
    let legacy_vault = crate::central::vault::Vault {
        last_rotation_ms: None,
        alias: "legacy-seat".into(),
        tenant: "sawmills".into(),
        user: "legacy-user".into(),
        auth: serde_json::json!({"access_token":"legacy-access","account_id":"legacy-account"}),
        label: None,
        verified: false,
        import_rejected: false,
        revision: 0,
    };
    crate::central::vault::save(&legacy_state, &key, &legacy_vault).unwrap();
    let result = first
        .backfill(root.path(), &key, Some(BackfillScanException::B33A5))
        .await;
    if chrono::Utc::now().date_naive() > chrono::NaiveDate::from_ymd_opt(2026, 10, 20).unwrap() {
        assert!(result.unwrap_err().to_string().contains("expired"));
        control
            .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
            .await
            .unwrap();
        return;
    }
    let counts = result.unwrap();
    assert_eq!(counts.accounts, 1);
    let legacy_id = crate::central::managed::account_key("legacy-user", "legacy-seat");
    let imported = first.load_account(&legacy_id).await.unwrap().unwrap();
    assert_eq!(imported.revision, 1);
    assert_eq!(imported.vault["revision"], serde_json::json!(1));
    let repeated = first
        .backfill(root.path(), &key, Some(BackfillScanException::B33A5))
        .await
        .unwrap();
    assert_eq!(repeated.accounts, 0);
    let mut second = first.clone();
    if let CentralStore::Postgres(db) = &mut second {
        db.reset_connections();
    }
    let id = format!(
        "test-{}",
        vault::digest(&crate::central::enrollment::random_bytes())
    );
    first.save_account(&record(&id, 1)).await.unwrap();
    first
        .record_live_session(&id, "user", "seat", "launch-a")
        .await
        .unwrap();
    first
        .record_live_session(&id, "user", "seat", "launch-b")
        .await
        .unwrap();
    first
        .record_live_session(&id, "user", "seat", "launch-a")
        .await
        .unwrap();
    assert_eq!(
        second
            .live_session_count(&id, Duration::from_secs(60))
            .await
            .unwrap(),
        2
    );
    if let CentralStore::Postgres(db) = &first {
        assert!(
            db.client()
                .await
                .unwrap()
                .execute("DELETE FROM central_accounts WHERE account_id=$1", &[&id])
                .await
                .is_err(),
            "session rows must not cascade-delete with their account"
        );
        db.client().await.unwrap().execute(
            "UPDATE account_live_sessions SET deleted_at=now() WHERE account_id=$1 AND device_id='launch-a'",
            &[&id],
        ).await.unwrap();
    }
    first
        .record_live_session(&id, "user", "seat", "launch-a")
        .await
        .unwrap();
    assert_eq!(
        second
            .live_session_count(&id, Duration::from_secs(60))
            .await
            .unwrap(),
        1,
        "a routine heartbeat must not restore a tombstoned session"
    );
    if let CentralStore::Postgres(db) = &first {
        let client = db.client().await.unwrap();
        for (other_id, user) in [
            (format!("{id}-other-user"), "other-user"),
            (format!("{id}-other-account"), "user"),
        ] {
            first.save_account(&record(&other_id, 1)).await.unwrap();
            first
                .record_live_session(&other_id, user, "seat", "old")
                .await
                .unwrap();
            client.execute("UPDATE account_live_sessions SET last_seen=now()-interval '2 days' WHERE account_id=$1", &[&other_id]).await.unwrap();
        }
        client.execute(
            "UPDATE account_live_sessions SET last_seen=now()-interval '2 days' WHERE account_id=$1",
            &[&id],
        ).await.unwrap();
        first
            .record_live_session(&id, "user", "seat", "launch-c")
            .await
            .unwrap();
        first.prune_live_sessions(&id, "wrong-user").await.unwrap();
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM account_live_sessions WHERE account_id=$1",
                &[&id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(count, 3, "mismatched owner must not prune any rows");
        first.prune_live_sessions(&id, "user").await.unwrap();
        for other_id in [format!("{id}-other-user"), format!("{id}-other-account")] {
            let count: i64 = client
                .query_one(
                    "SELECT COUNT(*) FROM account_live_sessions WHERE account_id=$1",
                    &[&other_id],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(
                count, 1,
                "retention must not delete another account's observations"
            );
        }
        let rows = client.query(
            "SELECT device_id,deleted_at IS NOT NULL FROM account_live_sessions WHERE account_id=$1 ORDER BY device_id",
            &[&id],
        ).await.unwrap();
        let retained: Vec<(String, bool)> =
            rows.iter().map(|row| (row.get(0), row.get(1))).collect();
        assert_eq!(
            retained,
            vec![("launch-a".into(), true), ("launch-c".into(), false)],
            "retention must remove expired live rows while preserving tombstones and fresh sessions"
        );
        first
            .record_live_session(&id, "user", "seat", "launch-a")
            .await
            .unwrap();
        assert_eq!(
            second
                .live_session_count(&id, Duration::from_secs(60))
                .await
                .unwrap(),
            1
        );
        client.execute("UPDATE account_live_sessions SET deleted_at=now()-interval '11 minutes' WHERE account_id=$1 AND device_id='launch-a'", &[&id]).await.unwrap();
        first.prune_live_sessions(&id, "user").await.unwrap();
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM account_live_sessions WHERE account_id=$1",
                &[&id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            count, 1,
            "expired tombstones outside the live window must be reclaimed"
        );
        client.execute("INSERT INTO account_live_sessions(account_id,user_id,alias,device_id,last_seen) SELECT $1,'user','seat','expired-' || n,now()-interval '2 days' FROM generate_series(1,1005) n", &[&id]).await.unwrap();
        first.prune_live_sessions(&id, "user").await.unwrap();
        let count: i64 = client
            .query_one(
                "SELECT COUNT(*) FROM account_live_sessions WHERE account_id=$1",
                &[&id],
            )
            .await
            .unwrap()
            .get(0);
        assert_eq!(
            count, 6,
            "one cleanup must reclaim at most 1,000 observations"
        );
        first.prune_live_sessions(&id, "user").await.unwrap();
        first
            .record_live_session(&id, "user", "seat", "launch-a")
            .await
            .unwrap();
        assert_eq!(
            first
                .live_session_count(&id, Duration::from_secs(60))
                .await
                .unwrap(),
            2,
            "after physical expiry an authenticated same-ID heartbeat is a fresh observation"
        );
    }
    let (a, b) = tokio::join!(
        first.acquire_lease(&id, "a", Duration::from_secs(60)),
        second.acquire_lease(&id, "b", Duration::from_secs(60))
    );
    assert!(a.is_ok() ^ b.is_ok());
    let upstream_refreshes = AtomicUsize::new(0);
    let refreshed = |counter: &AtomicUsize| {
        counter.fetch_add(1, Ordering::Relaxed);
        record(&id, 2)
    };
    let (lease, refreshed_record) = match (a, b) {
        (Ok(lease), Err(_)) => (lease, refreshed(&upstream_refreshes)),
        (Err(_), Ok(lease)) => (lease, refreshed(&upstream_refreshes)),
        _ => unreachable!("lease race must have exactly one winner"),
    };
    assert_eq!(upstream_refreshes.load(Ordering::Relaxed), 1);
    assert!(first.fenced_write(&lease, &refreshed_record).await.unwrap());
    assert!(first.renew(&lease, Duration::from_secs(120)).await.unwrap());
    assert!(first.fenced_write(&lease, &record(&id, 3)).await.unwrap());
    let renewed = first
        .acquire_lease(&id, &lease.holder_id, Duration::from_secs(60))
        .await
        .unwrap();
    assert_eq!(renewed.epoch, lease.epoch + 1);
    let stale = Lease {
        epoch: lease.epoch - 1,
        ..lease.clone()
    };
    assert!(!second.fenced_write(&stale, &record(&id, 4)).await.unwrap());
    // A second broker must observe the committed credential revision before
    // it attempts another refresh, rather than using its startup snapshot.
    assert_eq!(second.load_account(&id).await.unwrap().unwrap().revision, 3);
    let registry_id = format!("registry-{}", vault::digest(id.as_bytes()));
    let device = vault::Device {
        id: registry_id.clone(),
        tenant: "sawmills".into(),
        user: "user".into(),
        token_hash: vault::digest(b"synthetic-device-token"),
        revoked: true,
    };
    let device_bytes = serde_json::to_vec(&device).unwrap();
    first
        .save_device_entity_cas("sawmills", &registry_id, &device_bytes, None)
        .await
        .unwrap();
    let seen = second
        .load_device_entity_revisions("sawmills")
        .await
        .unwrap();
    assert!(seen.iter().any(|(id, _, _)| id == &registry_id));
    let other_registry_id = format!("other-{}", vault::digest(id.as_bytes()));
    let other_device = vault::Device {
        id: other_registry_id.clone(),
        tenant: "other-tenant".into(),
        user: "other-user".into(),
        token_hash: vault::digest(b"other-device-token"),
        revoked: false,
    };
    first
        .save_device_entity_cas(
            "other-tenant",
            &other_registry_id,
            &serde_json::to_vec(&other_device).unwrap(),
            None,
        )
        .await
        .unwrap();
    assert!(
        second
            .load_device_entity_revisions("sawmills")
            .await
            .unwrap()
            .iter()
            .all(|(device_id, _, _)| device_id != &other_registry_id)
    );
    assert!(
        second
            .load_device_entity_revisions("other-tenant")
            .await
            .unwrap()
            .iter()
            .any(|(device_id, _, _)| device_id == &other_registry_id)
    );
    first
        .create_enrollment(&id, b"once", Duration::from_secs(60))
        .await
        .unwrap();
    let (left, right) = tokio::join!(
        first.consume_enrollment(&id),
        second.consume_enrollment(&id)
    );
    assert_eq!(
        left.unwrap().is_some() as u8 + right.unwrap().is_some() as u8,
        1
    );
    if let CentralStore::Postgres(db) = &first {
        let client = db.client().await.unwrap();
        client
            .execute(
                "DELETE FROM enrollment_challenges WHERE challenge_hash=$1",
                &[&vault::digest(id.as_bytes())],
            )
            .await
            .unwrap();
        client
            .execute(
                "DELETE FROM account_refresh_leases WHERE account_id=$1",
                &[&id],
            )
            .await
            .unwrap();
        client
            .execute(
                "DELETE FROM account_live_sessions WHERE account_id=$1",
                &[&id],
            )
            .await
            .unwrap();
        client
            .execute("DELETE FROM central_accounts WHERE account_id=$1", &[&id])
            .await
            .unwrap();
        client
            .execute("DELETE FROM central_devices WHERE id=$1", &[&registry_id])
            .await
            .unwrap();
        client
            .execute(
                "DELETE FROM central_devices WHERE id=$1",
                &[&other_registry_id],
            )
            .await
            .unwrap();
        client
            .execute(
                "DELETE FROM central_accounts WHERE account_id=$1",
                &[&legacy_id],
            )
            .await
            .unwrap();
    }
    control
        .batch_execute(&format!("DROP SCHEMA {schema} CASCADE"))
        .await
        .unwrap();
}
