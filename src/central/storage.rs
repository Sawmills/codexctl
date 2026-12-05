//! Durable storage for the central account server.
//!
//! File storage remains the default. PostgreSQL is authoritative when
//! `CODEXCTL_CENTRAL_STORE=postgres`. The database never receives the vault key:
//! credential and enrollment payloads are nonce-prefixed AES-GCM ciphertext.

use super::vault;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

// Active reset execution is exclusive per account. Other mutations take a
// nonblocking shared transaction lock; ordinary refresh never needs schema admission.
macro_rules! reset_mutation_guard {
    () => {
        "pg_try_advisory_xact_lock_shared(hashtextextended(current_schema()||':'||$1,13322))"
    };
}

/// Login journals and identity reservations that fence account `$1`. The
/// refresh lease claim and the lease-free token read share it.
macro_rules! login_fence {
    () => {
        "(((phase='unresolved' OR (phase='replica_lost' AND NOT polling_clear)) AND candidate_workspace IS NULL AND user_id=(SELECT user_id FROM central_accounts WHERE account_id=$1)) OR (account_id=$1 AND selected_reserved) OR ((kind<>'add' OR account_id IS NOT NULL OR user_id=(SELECT user_id FROM central_accounts WHERE account_id=$1)) AND central_login_identity_matches(candidate_workspace,candidate_uid,candidate_sub,$1))) AND (phase IN ('candidate','verifying','unresolved','rejected') OR (phase='replica_lost' AND NOT polling_clear))"
    };
}

pub(in crate::central) mod identity;
pub(in crate::central) mod login;

const DB_TIMEOUT: Duration = Duration::from_secs(2);
const DB_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

mod backfill;
pub use backfill::BackfillScanException;
mod browser;
mod file;
mod postgres;
use file::FileState;
pub use file::FileStore;
pub use postgres::PostgresStore;
mod capacity;
pub(in crate::central) use browser::{
    BrowserIdentity, DashboardAudit, DashboardOperation, MachineRevoke,
};
mod loans;
pub(in crate::central) use removal::{RemovalAction, RemovalResult, RemovalTarget};
mod migration;

#[cfg(any(test, feature = "central-real-db-tests"))]
#[doc(hidden)]
pub mod test_support;

async fn bounded_db<T>(future: impl std::future::Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(DB_TIMEOUT, future)
        .await
        .context("central PostgreSQL operation timed out")?
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum StoreMode {
    File,
    Postgres,
}

impl StoreMode {
    pub fn from_env() -> Result<Self> {
        let configured = std::env::var("CODEXCTL_CENTRAL_STORE")
            .unwrap_or_else(|_| "file".into())
            .to_ascii_lowercase();
        let dual_write = std::env::var("CODEXCTL_CENTRAL_DUAL_WRITE")
            .map(|value| matches!(value.to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);
        if dual_write || configured == "dual" {
            bail!("central storage only supports file or postgres mode; dual mode is retired");
        }
        match configured.as_str() {
            "file" => Ok(Self::File),
            "postgres" => Ok(Self::Postgres),
            value => {
                bail!("invalid CODEXCTL_CENTRAL_STORE value {value:?}; use file or postgres")
            }
        }
    }
}

impl std::fmt::Display for StoreMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::File => "file",
            Self::Postgres => "postgres",
        })
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct CredentialRecord {
    /// Stable broker owner key (`account_key(user, alias)`), not the workspace.
    pub account_id: String,
    pub user_id: Option<String>,
    pub alias: String,
    pub workspace: Option<String>,
    pub login: Option<String>,
    pub vault: Value,
    pub revision: i64,
}

/// Shared account authority; absence never stands in for a durable removal.
pub(in crate::central) enum AccountState<T> {
    Active(T),
    Removed,
    Missing,
}

#[derive(Debug)]
pub(in crate::central) struct AccountRemoved;
impl std::fmt::Display for AccountRemoved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("account was removed")
    }
}
impl std::error::Error for AccountRemoved {}
impl<T> AccountState<T> {
    pub(in crate::central) fn active(self) -> Result<Option<T>> {
        match self {
            Self::Active(value) => Ok(Some(value)),
            Self::Missing => Ok(None),
            Self::Removed => Err(AccountRemoved.into()),
        }
    }
}

/// An active server account's display alias, without credential access or
/// workspace/login identity proof. Renew admission still loads its credentials.
pub(in crate::central) struct ActiveAccountAlias {
    pub alias: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lease {
    pub account_id: String,
    pub holder_id: String,
    pub epoch: i64,
}

#[derive(Clone)]
pub enum CentralStore {
    File(FileStore),
    Postgres(PostgresStore),
}

#[derive(Clone, Debug, Serialize)]
pub struct BackfillCounts {
    pub accounts: usize,
    pub users: usize,
    pub devices: usize,
    pub observed_relogins: usize,
    /// Loan grants copied with their audit events.
    pub loans: usize,
    /// Physical table counts, including retained history, before and after copy.
    pub inventory: BTreeMap<String, BackfillTableCounts>,
}

#[derive(Clone, Debug, Serialize)]
pub struct BackfillTableCounts {
    pub source: usize,
    pub target_before: usize,
    pub target: usize,
}

mod removal;
pub(in crate::central) mod resets;

impl CentralStore {
    /// File storage at the account server's state directory.
    pub(super) fn file(state: &Path, key: &Path) -> Self {
        Self::File(FileStore {
            state: state.into(),
            key: key.into(),
        })
    }

    #[cfg(all(test, feature = "central-real-db-tests"))]
    pub(super) async fn settle_test_observations(&self) -> Result<()> {
        if let Self::Postgres(db) = self {
            let client = db.observation_client().await?;
            tokio::time::timeout(Duration::from_secs(5), client.simple_query("SELECT 1")).await??;
        }
        Ok(())
    }

    #[cfg(all(test, feature = "central-real-db-tests"))]
    pub(super) async fn isolated_backfill_test_schema(
        &self,
    ) -> Result<(Self, Arc<tokio_postgres::Client>, String)> {
        let mut isolated = self.clone();
        let db = match &mut isolated {
            Self::Postgres(db) => db,
            Self::File(_) => bail!("PostgreSQL required for backfill test"),
        };
        let test_url = reqwest::Url::parse(&db.url)?;
        if !matches!(
            test_url.host_str(),
            Some("localhost" | "127.0.0.1" | "::1" | "[::1]")
        ) {
            bail!("backfill database fixtures require a loopback test server");
        }
        if let Err(error) = db
            .client()
            .await?
            .batch_execute("CREATE DATABASE codexctl_a5")
            .await
            && error.code() != Some(&tokio_postgres::error::SqlState::DUPLICATE_DATABASE)
            && error.code() != Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION)
        {
            return Err(error.into());
        }
        let mut url = reqwest::Url::parse(&db.url)?;
        url.set_path("/codexctl_a5");
        db.url = url.to_string();
        db.reset_connections();
        isolated.isolated_test_schema().await
    }

    #[cfg(all(test, feature = "central-real-db-tests"))]
    pub(super) async fn isolated_test_schema(
        &self,
    ) -> Result<(Self, Arc<tokio_postgres::Client>, String)> {
        let mut isolated = self.clone();
        let db = match &mut isolated {
            Self::Postgres(db) => db,
            Self::File(_) => bail!("PostgreSQL required for isolated schema"),
        };
        let schema = format!(
            "sessions_{}",
            &vault::digest(&super::enrollment::random_bytes())[..16]
        );
        db.client()
            .await?
            .batch_execute(&format!("CREATE SCHEMA {schema}"))
            .await?;
        let mut url = reqwest::Url::parse(&db.url)?;
        url.query_pairs_mut()
            .append_pair("options", &format!("-csearch_path={schema}"));
        db.url = url.to_string();
        db.reset_connections();
        let control = db.establish().await?;
        Ok((isolated, control, schema))
    }

    /// Open the configured backend. `file` does not require a database URL;
    /// PostgreSQL fails early when one is not configured.
    pub async fn from_env(state: &Path, key: &Path) -> Result<Self> {
        Self::from_mode(StoreMode::from_env()?, state, key).await
    }

    pub async fn from_mode(mode: StoreMode, state: &Path, key: &Path) -> Result<Self> {
        match mode {
            StoreMode::File => Ok(Self::File(FileStore {
                state: state.into(),
                key: key.into(),
            })),
            StoreMode::Postgres => Ok(Self::Postgres(PostgresStore::connect(key).await?)),
        }
    }

    pub async fn migrate(&self) -> Result<()> {
        match self {
            Self::File(file) => file.migrate(),
            Self::Postgres(db) => db.migrate().await,
        }
    }

    pub(in crate::central) async fn require_identity_ready(&self) -> Result<()> {
        let ready = match self {
            Self::File(_) => true,
            Self::Postgres(db) => db
                .identity_ready()
                .await
                .context("apply the supported identity migration before serving")?,
        };
        if !ready {
            bail!("identity migration is incomplete; keep writers drained and resume migration");
        }
        Ok(())
    }

    pub fn mode(&self) -> StoreMode {
        match self {
            Self::File(_) => StoreMode::File,
            Self::Postgres(_) => StoreMode::Postgres,
        }
    }

    /// True when this store is backed by shared PostgreSQL HA state rather than
    /// single-host local file storage.
    pub fn is_shared(&self) -> bool {
        matches!(self, Self::Postgres(_))
    }

    pub async fn reachable(&self) -> bool {
        match self {
            Self::File(file) => file.path().exists() || file.state.exists(),
            Self::Postgres(db) => bounded_db(db.client()).await.is_ok(),
        }
    }

    /// Consume one shared relay event token. PostgreSQL keeps this bucket
    /// durable so every HA replica applies the same per-device limit.
    pub async fn relay_event_allowed(&self, device: &str) -> Result<bool> {
        match self {
            Self::File(_) => Ok(true),
            Self::Postgres(db) => db.relay_event_allowed(device).await,
        }
    }

    /// Capacity evidence has a separate budget so normal completions cannot
    /// consume the diagnostic stop-report allowance.
    pub(in crate::central) async fn capacity_event_allowed(&self, device: &str) -> Result<bool> {
        let id = format!("capacity:{device}");
        match self {
            Self::File(_) => Ok(true),
            Self::Postgres(db) => db.relay_event_allowed_with_limits(&id, 256.0, 64.0).await,
        }
    }

    /// Retain a tombstone for a revoked device's relay limiter state. A
    /// tombstoned row is never eligible for a future bucket upsert.
    pub async fn retire_relay_event_limiter(&self, device: &str) -> Result<()> {
        match self {
            Self::File(_) => Ok(()),
            Self::Postgres(db) => {
                db.retire_relay_event_limiter(device).await?;
                db.retire_relay_event_limiter(&format!("capacity:{device}"))
                    .await
            }
        }
    }

    pub async fn save_registry(&self, name: &str, payload: &[u8]) -> Result<()> {
        if payload.len() > 1024 * 1024 {
            bail!("central registry payload exceeds the 1 MiB bound");
        }
        match self {
            Self::File(file) => file.save_registry(name, payload),
            Self::Postgres(_) => {
                bail!("generic registry blobs are unsupported; use typed entities")
            }
        }
    }

    /// Read typed registry entities. PostgreSQL is authoritative in shared mode.
    pub async fn load_registry_entities(&self, name: &str) -> Result<Vec<Vec<u8>>> {
        match self {
            Self::File(_) => Ok(Vec::new()),
            Self::Postgres(db) => bounded_db(db.load_registry_entities(name)).await,
        }
    }

    /// Authorize against typed, indexed PostgreSQL rows. The encrypted legacy
    /// registry blob is never used as an authorization source in shared mode.
    pub async fn authorized_device(&self, token_hash: &str) -> Result<Option<vault::Device>> {
        match self {
            Self::File(_) => Ok(None),
            Self::Postgres(db) => bounded_db(db.authorized_device(token_hash)).await,
        }
    }

    pub async fn enabled_user(&self, id: &str) -> Result<bool> {
        match self {
            Self::File(_) => Ok(false),
            Self::Postgres(db) => bounded_db(db.enabled_user(id)).await,
        }
    }

    /// Read registry entities together with their per-entity revision.  The
    /// revision is a compare-and-swap token for administrative mutations.
    pub async fn load_registry_entity_revisions(
        &self,
        name: &str,
    ) -> Result<Vec<(String, Vec<u8>, i64)>> {
        match self {
            Self::File(_) => Ok(Vec::new()),
            Self::Postgres(db) => bounded_db(db.load_registry_entity_revisions(name)).await,
        }
    }

    /// Read device entities for one authenticated tenant only. Administrative
    /// startup snapshots may enumerate all devices, but request handlers use
    /// this scoped path before listing or mutating a device.
    pub async fn load_device_entity_revisions(
        &self,
        tenant: &str,
    ) -> Result<Vec<(String, Vec<u8>, i64)>> {
        crate::store::validate_alias(tenant)?;
        match self {
            Self::File(_) => Ok(Vec::new()),
            Self::Postgres(db) => bounded_db(db.load_device_entity_revisions(tenant)).await,
        }
    }

    pub async fn load_device_entity_revision(
        &self,
        tenant: &str,
        entity_id: &str,
    ) -> Result<Option<(String, Vec<u8>, i64)>> {
        crate::store::validate_alias(tenant)?;
        crate::store::validate_alias(entity_id)?;
        match self {
            Self::File(_) => Ok(None),
            Self::Postgres(db) => {
                bounded_db(db.load_device_entity_revision(tenant, entity_id)).await
            }
        }
    }

    /// Atomically upsert each registry entity in one SQL statement. This keeps
    /// a stale pod from replacing the shared users/devices set with its local
    /// snapshot and gives every entity its own revision.
    pub async fn save_registry_entities(
        &self,
        name: &str,
        entries: &[(String, Vec<u8>)],
    ) -> Result<()> {
        if entries.is_empty() {
            return Ok(());
        }
        if entries
            .iter()
            .any(|(_, payload)| payload.len() > 1024 * 1024)
        {
            bail!("central registry entity exceeds the 1 MiB bound");
        }
        match self {
            Self::File(_) => Ok(()),
            Self::Postgres(db) => bounded_db(db.save_registry_entities(name, entries)).await,
        }
    }

    /// Update one entity without replacing a stale registry snapshot.  A
    /// missing entity is inserted; an existing entity is replaced only when
    /// `expected_revision` still matches.
    pub async fn save_registry_entity_cas(
        &self,
        name: &str,
        entity_id: &str,
        payload: &[u8],
        expected_revision: Option<i64>,
    ) -> Result<bool> {
        if payload.len() > 1024 * 1024 {
            bail!("central registry entity exceeds the 1 MiB bound");
        }
        match self {
            Self::File(_) => Ok(true),
            Self::Postgres(db) => {
                bounded_db(db.save_registry_entity_cas(name, entity_id, payload, expected_revision))
                    .await
            }
        }
    }

    pub async fn save_device_entity_cas(
        &self,
        tenant: &str,
        entity_id: &str,
        payload: &[u8],
        expected_revision: Option<i64>,
    ) -> Result<bool> {
        crate::store::validate_alias(tenant)?;
        crate::store::validate_alias(entity_id)?;
        if payload.len() > 1024 * 1024 {
            bail!("central registry entity exceeds the 1 MiB bound");
        }
        match self {
            Self::File(_) => Ok(true),
            Self::Postgres(db) => {
                bounded_db(db.save_device_entity_cas(tenant, entity_id, payload, expected_revision))
                    .await
            }
        }
    }

    pub async fn backfill(
        &self,
        state: &Path,
        key: &Path,
        scan_exception: Option<BackfillScanException>,
    ) -> Result<BackfillCounts> {
        let Some(scan_exception) = scan_exception else {
            bail!("backfill requires explicit --scan-exception authorization");
        };
        let target = match self {
            Self::Postgres(db) => db,
            Self::File(_) => bail!("backfill requires PostgreSQL central storage"),
        };
        backfill::authorize(target, scan_exception)
            .await
            .inspect_err(|_| backfill::report_failure("authorization"))?;
        let target_before = backfill::target_counts(target).await?;
        let source = backfill::source_counts(state, key)?;
        if super::relogin::add::pending_logins(state)? {
            bail!("finish pending logins in file mode before switching storage");
        }
        target
            .migrate()
            .await
            .inspect_err(|_| backfill::report_failure("schema_migration"))?;
        target
            .save_alias_tombstones(super::rename::alias_tombstones(state)?)
            .await?;
        let mut counts = BackfillCounts {
            accounts: 0,
            users: 0,
            devices: 0,
            observed_relogins: 0,
            loans: 0,
            inventory: BTreeMap::new(),
        };
        let mut account_ids = Vec::new();
        let mut user_ids = Vec::new();
        let mut device_ids: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let accounts = state.join("accounts");
        if accounts.exists() {
            for entry in std::fs::read_dir(accounts)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let account_state = entry.path();
                if !account_state.join("vault.enc").exists() {
                    continue;
                }
                let mut value = crate::central::vault::load(&account_state, key)?;
                let workspace = crate::central::vault::account(&value.auth)?;
                let login = crate::central::vault::token(&value.auth)
                    .ok()
                    .and_then(crate::api::token_subject);
                let revision = value.revision.max(1);
                value.revision = revision;
                let record = CredentialRecord {
                    account_id: crate::central::managed::account_key(&value.user, &value.alias),
                    user_id: Some(value.user.clone()),
                    alias: value.alias.clone(),
                    workspace: Some(workspace),
                    login,
                    vault: serde_json::to_value(value)?,
                    revision,
                };
                let copy = target
                    .account_state(&record.account_id)
                    .await?
                    .active()?
                    .is_none_or(|existing| existing.revision < record.revision);
                if copy {
                    target.save_account(&record).await.with_context(|| {
                        format!(
                            "backfill write failed: central_accounts row {}",
                            record.account_id
                        )
                    })?;
                }
                if target
                    .account_state(&record.account_id)
                    .await?
                    .active()?
                    .as_ref()
                    != Some(&record)
                {
                    bail!(
                        "backfill source mismatch: central_accounts row {}",
                        record.account_id
                    );
                }
                account_ids.push(record.account_id);
                counts.accounts += usize::from(copy);
            }
        }
        for (name, path) in [
            ("users", state.join("users.json")),
            ("devices", state.join("devices.json")),
        ] {
            if path.exists() {
                let bytes = crate::central::vault::private_read(&path)?;
                if name == "users" {
                    let users =
                        serde_json::from_slice::<Vec<crate::central::managed::User>>(&bytes)?;
                    for user in &users {
                        target
                            .save_registry_entity_cas(
                                "users",
                                &user.id,
                                &serde_json::to_vec(user)?,
                                None,
                            )
                            .await?;
                        let matches: bool = target.client().await?.query_one(
                            "SELECT EXISTS(SELECT 1 FROM central_users WHERE id=$1 AND email=$2 AND enabled=$3 AND oidc_identity IS NOT DISTINCT FROM $4 AND deleted_at IS NULL)",
                            &[&user.id, &user.email, &user.enabled, &user.oidc_identity],
                        ).await?.get(0);
                        if !matches {
                            bail!("backfill source mismatch: central_users row {}", user.id);
                        }
                        user_ids.push(user.id.clone());
                    }
                    counts.users = users.len();
                } else {
                    let devices =
                        serde_json::from_slice::<Vec<crate::central::vault::Device>>(&bytes)?;
                    for device in &devices {
                        let payload = serde_json::to_vec(device)?;
                        target
                            .save_device_entity_cas(&device.tenant, &device.id, &payload, None)
                            .await?;
                        if target
                            .load_device_entity_revision(&device.tenant, &device.id)
                            .await?
                            .is_none_or(|(_, stored, _)| stored != payload)
                        {
                            bail!(
                                "backfill source mismatch: central_devices row {}",
                                device.id
                            );
                        }
                        device_ids
                            .entry(device.tenant.clone())
                            .or_default()
                            .push(device.id.clone());
                    }
                    counts.devices = devices.len();
                }
            }
        }
        let relogin = state.join("relogin");
        if relogin.exists() {
            counts.observed_relogins = std::fs::read_dir(relogin)?
                .filter_map(Result::ok)
                .filter(|e| e.path().join("record.json").exists())
                .count();
        }
        let file = FileStore {
            state: state.into(),
            key: key.into(),
        };
        let file_state = if file.path().exists() {
            file.read_state()?
        } else {
            FileState::default()
        };
        backfill::target_counts(target).await?;
        backfill::verify_devices(target, &device_ids).await?;
        counts.loans = target
            .import_loans(&file_state.loans, &file_state.loan_audit)
            .await?;
        let target_after = backfill::target_counts(target).await?;
        if let Some(extra) = target.client().await?.query_opt(
            "SELECT 'central_accounts'::text,account_id FROM central_accounts WHERE deleted_at IS NULL AND NOT(account_id=ANY($1::text[])) \
             UNION ALL SELECT 'central_users',id FROM central_users WHERE deleted_at IS NULL AND NOT(id=ANY($2::text[])) LIMIT 1",
            &[&account_ids, &user_ids],
        ).await? {
            let table: &str = extra.get(0);
            let id: &str = extra.get(1);
            bail!("backfill source mismatch: {table} extra row {id}");
        }
        counts.inventory = source
            .into_iter()
            .map(|(table, source)| {
                let rows = BackfillTableCounts {
                    source,
                    target_before: target_before[&table],
                    target: target_after[&table],
                };
                (table, rows)
            })
            .collect();
        Ok(counts)
    }

    pub async fn save_account(&self, record: &CredentialRecord) -> Result<()> {
        match self {
            Self::File(file) => file.save_account(record),
            Self::Postgres(db) => bounded_db(db.save_account(record)).await,
        }
    }

    pub async fn load_account(&self, account_id: &str) -> Result<Option<CredentialRecord>> {
        Ok(match self.account_state(account_id).await? {
            AccountState::Active(record) => Some(record),
            AccountState::Removed | AccountState::Missing => None,
        })
    }

    pub(in crate::central) async fn account_state(
        &self,
        account_id: &str,
    ) -> Result<AccountState<CredentialRecord>> {
        match self {
            Self::File(file) => Ok(file
                .load_account(account_id)?
                .map_or(AccountState::Missing, AccountState::Active)),
            Self::Postgres(db) => bounded_db(db.account_state(account_id)).await,
        }
    }

    /// Batch authority metadata without reading credential bytes. Active entries
    /// carry their committed shared revision so replicas can spot stale owners.
    /// Unknown keys stay Missing; a tombstone is never replaced with local fallback data.
    pub(in crate::central) async fn account_lifecycles(
        &self,
        ids: &[String],
    ) -> Result<BTreeMap<String, AccountState<i64>>> {
        let db = match self {
            Self::Postgres(db) => db,
            Self::File(_) => bail!("shared lifecycle lookup requires PostgreSQL"),
        };
        bounded_db(async {
            let mut states = ids
                .iter()
                .map(|id| (id.clone(), AccountState::Missing))
                .collect::<BTreeMap<_, _>>();
            for row in db
                .client()
                .await?
                .query(
                    "SELECT account_id,deleted_at IS NOT NULL,revision FROM central_accounts WHERE account_id=ANY($1)",
                    &[&ids],
                )
                .await?
            {
                let state = if row.get::<_, bool>(1) {
                    AccountState::Removed
                } else {
                    AccountState::Active(row.get::<_, i64>(2))
                };
                states.insert(row.get(0), state);
            }
            Ok(states)
        })
        .await
    }

    pub(in crate::central) async fn lookup_active_account_alias(
        &self,
        user_id: &str,
        alias: &str,
    ) -> Result<Option<ActiveAccountAlias>> {
        match self {
            Self::File(_) => Ok(None),
            Self::Postgres(db) => bounded_db(db.lookup_active_account_alias(user_id, alias)).await,
        }
    }

    pub async fn load_account_by_alias(
        &self,
        user_id: &str,
        alias: &str,
    ) -> Result<Option<CredentialRecord>> {
        Ok(match self.account_by_alias_state(user_id, alias).await? {
            AccountState::Active(record) => Some(record),
            AccountState::Removed | AccountState::Missing => None,
        })
    }

    pub(in crate::central) async fn account_by_alias_state(
        &self,
        user_id: &str,
        alias: &str,
    ) -> Result<AccountState<CredentialRecord>> {
        match self {
            Self::File(_) => Ok(AccountState::Missing),
            Self::Postgres(db) => bounded_db(db.account_by_alias_state(user_id, alias)).await,
        }
    }

    pub async fn list_accounts(&self) -> Result<Vec<CredentialRecord>> {
        match self {
            Self::File(_) => Ok(Vec::new()),
            Self::Postgres(db) => bounded_db(db.list_accounts()).await,
        }
    }

    pub async fn list_account_aliases(&self, user_id: &str) -> Result<Vec<String>> {
        match self {
            Self::File(_) => Ok(Vec::new()),
            Self::Postgres(db) => bounded_db(db.list_account_aliases(user_id)).await,
        }
    }

    pub async fn record_live_session(
        &self,
        account_id: &str,
        user_id: &str,
        alias: &str,
        device_id: &str,
    ) -> Result<()> {
        match self {
            Self::File(file) => file.record_live_session(account_id, user_id, alias, device_id),
            Self::Postgres(db) => {
                bounded_db(db.record_live_session(account_id, user_id, alias, device_id)).await
            }
        }
    }

    pub(super) async fn prune_live_sessions(&self, account_id: &str, user_id: &str) -> Result<()> {
        match self {
            Self::File(_) => Ok(()),
            Self::Postgres(db) => bounded_db(db.prune_live_sessions(account_id, user_id)).await,
        }
    }

    pub async fn live_session_count(&self, account_id: &str, window: Duration) -> Result<usize> {
        match self {
            Self::File(file) => file.live_session_count(account_id, window),
            Self::Postgres(db) => bounded_db(db.live_session_count(account_id, window)).await,
        }
    }

    pub async fn acquire_lease(
        &self,
        account_id: &str,
        holder_id: &str,
        ttl: Duration,
    ) -> Result<Lease> {
        match self {
            Self::File(file) => file.acquire_lease(account_id, holder_id, ttl),
            Self::Postgres(db) => bounded_db(db.acquire_lease(account_id, holder_id, ttl)).await,
        }
    }

    /// Publish a credential, and with it the evidence the lease path observed
    /// on it, under the same lease fence.
    pub(in crate::central) async fn fenced_write_with_evidence(
        &self,
        lease: &Lease,
        record: &CredentialRecord,
        observation: Option<&super::fast_path::Observation>,
    ) -> Result<bool> {
        match (self, observation) {
            (Self::Postgres(db), Some(observation)) => {
                bounded_db(db.fenced_write_observed(lease, record, Some(observation))).await
            }
            _ => self.fenced_write(lease, record).await,
        }
    }

    /// The committed record and its evidence, for the lease-free path.
    pub(in crate::central) async fn fast_token_read(
        &self,
        account_id: &str,
    ) -> Result<AccountState<super::fast_path::FastRead>> {
        match self {
            Self::Postgres(db) => bounded_db(db.fast_token_read(account_id)).await,
            Self::File(_) => Ok(AccountState::Missing),
        }
    }

    /// Tombstone an account's evidence so no replica serves it lease-free
    /// until the lease path observes the account again and reactivates it.
    pub(in crate::central) async fn clear_token_evidence(&self, account_id: &str) -> Result<()> {
        let db = match self {
            Self::File(_) => return Ok(()),
            Self::Postgres(db) => db,
        };
        bounded_db(async {
            db.client()
                .await?
                .execute(
                    "UPDATE central_token_evidence SET deleted_at=clock_timestamp() WHERE account_id=$1 AND deleted_at IS NULL",
                    &[&account_id],
                )
                .await?;
            Ok(())
        })
        .await
    }

    /// The committed integer revision of an account, for a lease loser.
    pub(in crate::central) async fn account_revision(
        &self,
        account_id: &str,
    ) -> Result<AccountState<i64>> {
        let db = match self {
            Self::File(_) => return Ok(AccountState::Missing),
            Self::Postgres(db) => db,
        };
        bounded_db(async {
            let row = db
                .client()
                .await?
                .query_opt(
                    "SELECT revision,deleted_at IS NOT NULL FROM central_accounts WHERE account_id=$1",
                    &[&account_id],
                )
                .await?;
            Ok(match row {
                Some(row) if row.get::<_, bool>(1) => AccountState::Removed,
                Some(row) => AccountState::Active(row.get::<_, i64>(0)),
                None => AccountState::Missing,
            })
        })
        .await
    }

    /// Another holder's live, unreleased lease blocks this account.
    pub(in crate::central) async fn lease_held_elsewhere(
        &self,
        account_id: &str,
        holder_id: &str,
    ) -> Result<bool> {
        let db = match self {
            Self::File(_) => return Ok(false),
            Self::Postgres(db) => db,
        };
        bounded_db(async {
            Ok(db
                .client()
                .await?
                .query_one(
                    "SELECT EXISTS(SELECT 1 FROM account_refresh_leases WHERE account_id=$1 AND holder_id<>$2 AND NOT released AND expires_at>clock_timestamp())",
                    &[&account_id, &holder_id],
                )
                .await?
                .get(0))
        })
        .await
    }

    pub async fn fenced_write(&self, lease: &Lease, record: &CredentialRecord) -> Result<bool> {
        match self {
            Self::File(file) => file.fenced_write(lease, record),
            Self::Postgres(db) => bounded_db(db.fenced_write(lease, record)).await,
        }
    }

    pub async fn release_lease(&self, lease: &Lease) -> Result<bool> {
        match self {
            Self::File(file) => file.release_lease(lease),
            Self::Postgres(db) => bounded_db(db.release_lease(lease)).await,
        }
    }

    pub async fn create_enrollment(
        &self,
        challenge: &str,
        payload: &[u8],
        ttl: Duration,
    ) -> Result<()> {
        match self {
            Self::File(file) => file.create_enrollment(challenge, payload, ttl),
            Self::Postgres(db) => bounded_db(db.create_enrollment(challenge, payload, ttl)).await,
        }
    }

    /// Atomically consume a challenge. Exactly one concurrent caller receives
    /// the payload; expired and already-consumed challenges return `None`.
    pub async fn consume_enrollment(&self, challenge: &str) -> Result<Option<Vec<u8>>> {
        match self {
            Self::File(file) => file.consume_enrollment(challenge),
            Self::Postgres(db) => bounded_db(db.consume_enrollment(challenge)).await,
        }
    }

    pub async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<bool> {
        match self {
            Self::File(file) => file.renew(lease, ttl),
            Self::Postgres(db) => bounded_db(db.renew(lease, ttl)).await,
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

/// Open the configured runtime store (file or PostgreSQL).
pub async fn runtime_store(state: &Path, key: &Path) -> Result<CentralStore> {
    CentralStore::from_env(state, key).await
}

/// Apply the configured schema migration.
pub async fn migrate(state: &Path, key: &Path) -> Result<()> {
    let store = CentralStore::from_env(state, key).await?;
    store.migrate().await
}

#[cfg(test)]
mod tests;
