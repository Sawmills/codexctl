//! PostgreSQL implementation of central storage and connection-slot management.

use super::{
    AccountRemoved, AccountState, ActiveAccountAlias, CredentialRecord, DB_CONNECT_TIMEOUT,
    DB_TIMEOUT, Lease, bounded_db, capacity, identity, loans, login, migration, resets, vault,
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{
    future::Future,
    io::BufReader,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Reusable shared PostgreSQL client slot for pipelined concurrent queries.
/// Automatically evicts closed clients and enforces `DB_CONNECT_TIMEOUT`.
#[derive(Clone)]
struct SharedConnectionSlot(Arc<tokio::sync::Mutex<Option<Arc<tokio_postgres::Client>>>>);

impl SharedConnectionSlot {
    fn new() -> Self {
        Self(Arc::new(tokio::sync::Mutex::new(None)))
    }

    async fn get_or_connect<F, Fut>(&self, connect: F) -> Result<Arc<tokio_postgres::Client>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<tokio_postgres::Client>>>,
    {
        let mut slot = self.0.lock().await;
        if let Some(client) = slot.as_ref().filter(|client| !client.is_closed()) {
            return Ok(client.clone());
        }
        *slot = None;
        drop(slot);
        let client = tokio::time::timeout(DB_CONNECT_TIMEOUT, connect())
            .await
            .context("central PostgreSQL connect timed out")??;
        let mut slot = self.0.lock().await;
        if let Some(existing) = slot.as_ref().filter(|client| !client.is_closed()) {
            return Ok(existing.clone());
        }
        *slot = Some(client.clone());
        Ok(client)
    }
}

/// Reusable exclusive PostgreSQL client slot for serialized transactions.
/// Automatically evicts closed clients and enforces `DB_CONNECT_TIMEOUT`.
#[derive(Clone)]
struct ExclusiveConnectionSlot(Arc<tokio::sync::Mutex<Option<tokio_postgres::Client>>>);

impl ExclusiveConnectionSlot {
    fn new() -> Self {
        Self(Arc::new(tokio::sync::Mutex::new(None)))
    }

    async fn lock_or_connect<F, Fut>(
        &self,
        connect: F,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, tokio_postgres::Client>>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<Arc<tokio_postgres::Client>>>,
    {
        let mut slot = self.0.lock().await;
        if slot.as_ref().is_none_or(tokio_postgres::Client::is_closed) {
            let client = tokio::time::timeout(DB_CONNECT_TIMEOUT, connect())
                .await
                .context("central PostgreSQL connect timed out")??;
            *slot = Some(
                Arc::try_unwrap(client)
                    .map_err(|_| anyhow::anyhow!("transaction connection is shared"))?,
            );
        }
        tokio::sync::MutexGuard::try_map(slot, Option::as_mut)
            .map_err(|_| anyhow::anyhow!("transaction connection is absent"))
    }
}

#[derive(Clone)]
pub struct PostgresStore {
    pub(super) url: String,
    pub(super) tls_enabled: bool,
    primary: SharedConnectionSlot,
    observation: SharedConnectionSlot,
    admission: ExclusiveConnectionSlot,
    browser_logins: ExclusiveConnectionSlot,
    browser_sessions: ExclusiveConnectionSlot,
    pub(super) key: PathBuf,
}

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS central_schema_migrations (
    version INTEGER PRIMARY KEY,
    applied_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS central_accounts (
    account_id TEXT PRIMARY KEY,
    user_id TEXT,
    alias TEXT NOT NULL,
    workspace TEXT,
    login TEXT,
    encrypted_vault BYTEA NOT NULL,
    revision BIGINT NOT NULL,
    deleted_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
ALTER TABLE central_accounts ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ;
CREATE TABLE IF NOT EXISTS account_refresh_leases (
    account_id TEXT PRIMARY KEY REFERENCES central_accounts(account_id) ON DELETE CASCADE,
    holder_id TEXT NOT NULL,
    epoch BIGINT NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
CREATE TABLE IF NOT EXISTS account_live_sessions (
    account_id TEXT NOT NULL,
    user_id TEXT NOT NULL,
    alias TEXT NOT NULL,
    device_id TEXT NOT NULL,
    last_seen TIMESTAMPTZ NOT NULL DEFAULT now(),
    deleted_at TIMESTAMPTZ,
    PRIMARY KEY (account_id, device_id)
);
ALTER TABLE account_live_sessions ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ;
DO $$ BEGIN
    IF EXISTS (SELECT 1 FROM pg_constraint
        WHERE conrelid='account_live_sessions'::regclass
        AND conname='account_live_sessions_account_id_fkey' AND confdeltype='c') THEN
        ALTER TABLE account_live_sessions DROP CONSTRAINT account_live_sessions_account_id_fkey;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM pg_constraint
        WHERE conrelid='account_live_sessions'::regclass
        AND conname='account_live_sessions_account_id_fkey') THEN
        ALTER TABLE account_live_sessions
            ADD CONSTRAINT account_live_sessions_account_id_fkey
            FOREIGN KEY (account_id) REFERENCES central_accounts(account_id);
    END IF;
END $$;
CREATE INDEX IF NOT EXISTS account_live_sessions_recent_idx
    ON account_live_sessions (account_id, last_seen) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS account_live_sessions_retention_idx
    ON account_live_sessions (account_id, last_seen);
CREATE TABLE IF NOT EXISTS enrollment_challenges (
    challenge_hash TEXT PRIMARY KEY,
    encrypted_payload BYTEA NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL,
    consumed_at TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS enrollment_challenges_expiry_idx ON enrollment_challenges (expires_at);
CREATE TABLE IF NOT EXISTS browser_sessions (
    token_hash TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    signed_in_at TIMESTAMPTZ NOT NULL,
    expires_at TIMESTAMPTZ NOT NULL
);
ALTER TABLE browser_sessions ADD COLUMN IF NOT EXISTS auth_time_verified BOOLEAN NOT NULL DEFAULT false;
CREATE TABLE IF NOT EXISTS dashboard_audit (
    id BIGSERIAL PRIMARY KEY,
    at BIGINT NOT NULL,
    actor TEXT NOT NULL,
    operation TEXT NOT NULL CHECK (operation IN ('account_add','account_renew','account_remove','machine_revoke')),
    target TEXT NOT NULL,
    result TEXT NOT NULL,
    deleted_at TIMESTAMPTZ
);
ALTER TABLE dashboard_audit ADD COLUMN IF NOT EXISTS coalesce_key TEXT;
ALTER TABLE dashboard_audit ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ;
CREATE UNIQUE INDEX IF NOT EXISTS dashboard_audit_coalesce_idx ON dashboard_audit (coalesce_key);
CREATE INDEX IF NOT EXISTS dashboard_audit_at_idx ON dashboard_audit (at);
CREATE INDEX IF NOT EXISTS browser_sessions_expiry_idx ON browser_sessions (expires_at);
CREATE TABLE IF NOT EXISTS central_users (
    id TEXT PRIMARY KEY,
    email TEXT NOT NULL,
    enabled BOOLEAN NOT NULL,
    oidc_identity TEXT,
    revision BIGINT NOT NULL DEFAULT 0,
    deleted_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS central_devices (
    id TEXT PRIMARY KEY,
    tenant TEXT NOT NULL,
    user_id TEXT NOT NULL,
    token_hash TEXT NOT NULL,
    revoked BOOLEAN NOT NULL,
    revision BIGINT NOT NULL DEFAULT 0,
    deleted_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS central_devices_authorize_idx
    ON central_devices (tenant, token_hash) WHERE deleted_at IS NULL AND revoked = false;
CREATE INDEX IF NOT EXISTS central_users_enabled_idx
    ON central_users (id) WHERE deleted_at IS NULL AND enabled = true;
CREATE TABLE IF NOT EXISTS central_relay_rate_limits (
    device_id TEXT PRIMARY KEY,
    tokens DOUBLE PRECISION NOT NULL,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    allowed BOOLEAN NOT NULL DEFAULT true,
    deleted_at TIMESTAMPTZ
);
ALTER TABLE central_relay_rate_limits
    ADD COLUMN IF NOT EXISTS allowed BOOLEAN NOT NULL DEFAULT true;
ALTER TABLE central_relay_rate_limits
    ADD COLUMN IF NOT EXISTS deleted_at TIMESTAMPTZ;
-- Evidence the lease path observed on one credential revision (layout 8).
CREATE TABLE IF NOT EXISTS central_token_evidence (
    account_id TEXT PRIMARY KEY REFERENCES central_accounts(account_id),
    account_revision BIGINT NOT NULL,
    auth_revision TEXT NOT NULL,
    routing_supported BOOLEAN NOT NULL,
    routing_observed_at TIMESTAMPTZ NOT NULL,
    billing_class TEXT,
    plan_type TEXT,
    usage_weekly_used_percent DOUBLE PRECISION,
    usage_weekly_resets_at BIGINT,
    usage_five_hour_used_percent DOUBLE PRECISION,
    usage_five_hour_resets_at BIGINT,
    usage_allowed BOOLEAN,
    usage_limit_reached BOOLEAN,
    usage_max_used_percent DOUBLE PRECISION,
    usage_present BOOLEAN NOT NULL DEFAULT false,
    peak_used_percent DOUBLE PRECISION,
    billing_observed_at TIMESTAMPTZ,
    deleted_at TIMESTAMPTZ
);
"#;

impl PostgresStore {
    pub(super) async fn connect(key: &Path) -> Result<Self> {
        let url = std::env::var("DATABASE_URL").unwrap_or_default();
        let tls_enabled = std::env::var("CODEXCTL_CENTRAL_DB_TLS")
            .map(|value| value != "0" && value != "false" && value != "disable")
            .unwrap_or(true);
        let store = Self {
            url,
            tls_enabled,
            primary: SharedConnectionSlot::new(),
            observation: SharedConnectionSlot::new(),
            admission: ExclusiveConnectionSlot::new(),
            browser_logins: ExclusiveConnectionSlot::new(),
            browser_sessions: ExclusiveConnectionSlot::new(),
            key: key.into(),
        };
        let _ = store.client().await?;
        store.check_schema_version(migration::READY_VERSION).await?;
        Ok(store)
    }

    /// Detach all connection slots so cloned test replicas open independent connections.
    #[cfg(all(test, feature = "central-real-db-tests"))]
    pub(super) fn reset_connections(&mut self) {
        self.primary = SharedConnectionSlot::new();
        self.observation = SharedConnectionSlot::new();
        self.admission = ExclusiveConnectionSlot::new();
        self.browser_logins = ExclusiveConnectionSlot::new();
        self.browser_sessions = ExclusiveConnectionSlot::new();
    }

    pub(super) async fn establish(&self) -> Result<Arc<tokio_postgres::Client>> {
        let mut config =
            if self.url.is_empty() {
                let mut config = tokio_postgres::Config::new();
                config.host(&std::env::var("DB_HOST").context(
                    "DATABASE_URL or DB_HOST is required for PostgreSQL central storage",
                )?);
                config.port(
                    std::env::var("DB_PORT")
                        .context("DB_PORT is required when DATABASE_URL is unset")?
                        .parse()
                        .context("invalid DB_PORT for PostgreSQL central storage")?,
                );
                config.dbname(
                    &std::env::var("DB_NAME")
                        .context("DB_NAME is required when DATABASE_URL is unset")?,
                );
                config.user(
                    &std::env::var("DB_USER")
                        .context("DB_USER is required when DATABASE_URL is unset")?,
                );
                config.password(
                    std::env::var("DB_PASSWORD")
                        .context("DB_PASSWORD is required when DATABASE_URL is unset")?,
                );
                config
            } else {
                self.url
                    .parse()
                    .context("invalid DATABASE_URL for PostgreSQL central storage")?
            };
        config.connect_timeout(DB_TIMEOUT);
        config.keepalives(true);
        config.keepalives_idle(Duration::from_secs(10));
        let client = if self.tls_enabled {
            if !self.url.is_empty()
                && config.get_ssl_mode() != tokio_postgres::config::SslMode::Require
            {
                bail!(
                    "TLS is enabled for central PostgreSQL; DATABASE_URL must set sslmode=require"
                );
            }
            config.ssl_mode(tokio_postgres::config::SslMode::Require);
            let (client, connection) = config
                .connect(tls_connector()?)
                .await
                .context("connect to central PostgreSQL over TLS")?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("central PostgreSQL connection: {error}");
                }
            });
            client
        } else {
            config.ssl_mode(tokio_postgres::config::SslMode::Disable);
            let (client, connection) = config
                .connect(tokio_postgres::NoTls)
                .await
                .context("connect to central PostgreSQL")?;
            tokio::spawn(async move {
                if let Err(error) = connection.await {
                    eprintln!("central PostgreSQL connection: {error}");
                }
            });
            client
        };
        tokio::time::timeout(
            DB_TIMEOUT,
            client.batch_execute("SET statement_timeout = '2s'"),
        )
        .await
        .context("central PostgreSQL statement timeout setup timed out")??;
        Ok(Arc::new(client))
    }

    pub(super) async fn client(&self) -> Result<Arc<tokio_postgres::Client>> {
        self.primary.get_or_connect(|| self.establish()).await
    }

    pub(super) async fn observation_client(&self) -> Result<Arc<tokio_postgres::Client>> {
        self.observation.get_or_connect(|| self.establish()).await
    }

    pub(super) async fn admission_client(
        &self,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, tokio_postgres::Client>> {
        self.admission.lock_or_connect(|| self.establish()).await
    }

    pub(super) async fn browser_login_client(
        &self,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, tokio_postgres::Client>> {
        self.browser_logins
            .lock_or_connect(|| self.establish())
            .await
    }

    pub(super) async fn browser_session_client(
        &self,
    ) -> Result<tokio::sync::MappedMutexGuard<'_, tokio_postgres::Client>> {
        self.browser_sessions
            .lock_or_connect(|| self.establish())
            .await
    }

    pub(super) async fn renew(&self, lease: &Lease, ttl: Duration) -> Result<bool> {
        let client = self.client().await?;
        let changed = client
            .execute(
                "UPDATE account_refresh_leases SET expires_at=now()+($3::bigint * interval '1 second') WHERE account_id=$1 AND holder_id=$2 AND epoch=$4 AND expires_at > now() AND EXISTS(SELECT 1 FROM central_accounts WHERE account_id=$1 AND deleted_at IS NULL)",
                &[&lease.account_id, &lease.holder_id, &(ttl.as_secs() as i64), &lease.epoch],
            )
            .await?;
        Ok(changed == 1)
    }

    pub(super) async fn relay_event_allowed(&self, device: &str) -> Result<bool> {
        self.relay_event_allowed_with_limits(device, 32.0, 1.0)
            .await
    }

    pub(super) async fn relay_event_allowed_with_limits(
        &self,
        device: &str,
        capacity: f64,
        refill: f64,
    ) -> Result<bool> {
        bounded_db(async {
            let client = self.client().await?;
            let row = client
                .query_opt(
                    "INSERT INTO central_relay_rate_limits(device_id,tokens,updated_at,allowed,deleted_at) VALUES($1,$2::double precision-1.0,clock_timestamp(),true,NULL) ON CONFLICT(device_id) DO UPDATE SET tokens=CASE WHEN LEAST($2::double precision,central_relay_rate_limits.tokens+GREATEST(0.0,EXTRACT(EPOCH FROM (clock_timestamp()-central_relay_rate_limits.updated_at))*$3::double precision)) >= 1.0 THEN LEAST($2::double precision,central_relay_rate_limits.tokens+GREATEST(0.0,EXTRACT(EPOCH FROM (clock_timestamp()-central_relay_rate_limits.updated_at))*$3::double precision))-1.0 ELSE LEAST($2::double precision,central_relay_rate_limits.tokens+GREATEST(0.0,EXTRACT(EPOCH FROM (clock_timestamp()-central_relay_rate_limits.updated_at))*$3::double precision)) END,updated_at=clock_timestamp(),allowed=LEAST($2::double precision,central_relay_rate_limits.tokens+GREATEST(0.0,EXTRACT(EPOCH FROM (clock_timestamp()-central_relay_rate_limits.updated_at))*$3::double precision)) >= 1.0 WHERE central_relay_rate_limits.deleted_at IS NULL RETURNING allowed",
                    &[&device, &capacity, &refill],
                )
                .await?;
            Ok(row.is_some_and(|row| row.get(0)))
        })
        .await
    }

    pub(super) async fn retire_relay_event_limiter(&self, device: &str) -> Result<()> {
        bounded_db(async {
            let client = self.client().await?;
            client
                .execute(
                    "INSERT INTO central_relay_rate_limits(device_id,tokens,updated_at,allowed,deleted_at) VALUES($1,0,clock_timestamp(),false,clock_timestamp()) ON CONFLICT(device_id) DO UPDATE SET deleted_at=COALESCE(central_relay_rate_limits.deleted_at,clock_timestamp()),updated_at=clock_timestamp()",
                    &[&device],
                )
                .await?;
            Ok(())
        })
        .await
    }

    pub(super) async fn release_lease(&self, lease: &Lease) -> Result<bool> {
        let client = self.client().await?;
        let changed = client.execute(
            "UPDATE account_refresh_leases SET expires_at=now(),released=true,legacy_handoff=false WHERE account_id=$1 AND holder_id=$2 AND epoch=$3",
            &[&lease.account_id, &lease.holder_id, &lease.epoch],
        ).await?;
        Ok(changed == 1)
    }

    pub(super) async fn migrate(&self) -> Result<()> {
        bounded_db(async {
            let mut connection = self.admission_client().await?;
            let client = connection.transaction().await?;
            let _admission_timing = identity::lock_admission(&client).await?;
            client
                // Do not queue DDL ahead of serving queries for the full DB budget.
                .batch_execute("SET LOCAL lock_timeout='100ms'; SET LOCAL codexctl.identity_migration='1'")
                .await?;
            client
                .batch_execute(&format!(
                    "{SCHEMA}{}{}{}{}{}",
                    login::LOGIN_SCHEMA,
                    loans::SCHEMA,
                    migration::SCHEMA,
                    resets::SCHEMA,
                    capacity::SCHEMA
                ))
                .await
                .context("migrate central PostgreSQL schema")?;
            client.execute("INSERT INTO central_schema_migrations(version) SELECT generate_series(1,$1) ON CONFLICT DO NOTHING",&[&migration::READY_VERSION]).await?;
            client.commit().await?;
            Ok(())
        })
        .await
        .inspect_err(|error| {
            if error.chain().any(|cause| {
                cause.downcast_ref::<tokio_postgres::Error>().is_some_and(|database| {
                    database.code() == Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE)
                })
            }) {
                eprintln!("{}", serde_json::json!({"operation":"schema_migration","stage":"ddl","failure_class":"lock_timeout","sqlstate":"55P03"}));
            }
        })?;
        self.migrate_identity().await
    }

    pub(super) async fn save_account(&self, record: &CredentialRecord) -> Result<()> {
        let serialized = serde_json::to_vec(&record.vault)?;
        let encrypted = vault::encrypt_bytes(&self.key, &serialized)?;
        let claims = identity::Claims::from_record(record)?;
        let mut connection = self.admission_client().await?;
        let client = connection.transaction().await?;
        let _admission_timing = identity::lock_admission(&client).await?;
        if client
            .query_opt(
                "SELECT deleted_at IS NOT NULL FROM central_accounts WHERE account_id=$1",
                &[&record.account_id],
            )
            .await?
            .is_some_and(|row| row.get::<_, bool>(0))
        {
            bail!(AccountRemoved);
        }
        if let Some(claims) = claims.as_ref() {
            identity::check_claims(&client, &record.account_id, claims)
                .await
                .map_err(identity::IdentityCheckError::into_anyhow)?;
        }
        let changed = client.execute(
            "INSERT INTO central_accounts(account_id,user_id,alias,workspace,login,encrypted_vault,revision) VALUES($1,$2,$3,$4,$5,$6,$7) ON CONFLICT(account_id) DO UPDATE SET user_id=EXCLUDED.user_id,alias=EXCLUDED.alias,workspace=EXCLUDED.workspace,login=EXCLUDED.login,encrypted_vault=EXCLUDED.encrypted_vault,revision=EXCLUDED.revision,updated_at=now() WHERE central_accounts.revision < EXCLUDED.revision AND central_accounts.deleted_at IS NULL",
            &[&record.account_id, &record.user_id, &record.alias, &record.workspace, &record.login, &encrypted, &record.revision],
        ).await?;
        if changed == 0 {
            let current = client
                .query_opt(
                    "SELECT encrypted_vault,deleted_at IS NOT NULL FROM central_accounts WHERE account_id=$1",
                    &[&record.account_id],
                )
                .await?;
            if current.as_ref().is_some_and(|row| row.get::<_, bool>(1)) {
                bail!(AccountRemoved);
            }
            if current.is_none_or(|row| {
                let stored: Vec<u8> = row.get(0);
                vault::decrypt_bytes(&self.key, &stored)
                    .ok()
                    .is_some_and(|plain| plain == serialized)
            }) {
                client.commit().await?;
                return Ok(());
            }
            bail!("central account write was fenced or tombstoned");
        }
        if let Some(claims) = claims.as_ref() {
            identity::record_claims(&client, &record.account_id, claims).await?;
        }
        client.commit().await?;
        Ok(())
    }

    pub(super) async fn authorized_device(
        &self,
        token_hash: &str,
    ) -> Result<Option<vault::Device>> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT id,tenant,user_id,token_hash,revoked FROM central_devices WHERE tenant=$1 AND token_hash=$2 AND revoked=false AND deleted_at IS NULL",
                &[&"sawmills", &token_hash],
            )
            .await?;
        Ok(row.map(|row| vault::Device {
            id: row.get(0),
            tenant: row.get(1),
            user: row.get(2),
            token_hash: row.get(3),
            revoked: row.get(4),
        }))
    }

    pub(super) async fn enabled_user(&self, id: &str) -> Result<bool> {
        let client = self.client().await?;
        Ok(client
            .query_opt(
                "SELECT 1 FROM central_users WHERE id=$1 AND enabled=true AND deleted_at IS NULL",
                &[&id],
            )
            .await?
            .is_some())
    }

    pub(super) async fn load_registry_entities(&self, name: &str) -> Result<Vec<Vec<u8>>> {
        let client = self.client().await?;
        if name == "users" {
            let rows = client
                .query("SELECT id,email,enabled,oidc_identity FROM central_users WHERE deleted_at IS NULL ORDER BY id", &[])
                .await?;
            return rows
                .into_iter()
                .map(|row| {
                    Ok(serde_json::to_vec(&crate::central::managed::User {
                        id: row.get(0),
                        email: row.get(1),
                        enabled: row.get(2),
                        oidc_identity: row.get(3),
                    })?)
                })
                .collect();
        }
        bail!("unsupported registry entity kind: {name}; use typed entities")
    }

    pub(super) async fn load_registry_entity_revisions(
        &self,
        name: &str,
    ) -> Result<Vec<(String, Vec<u8>, i64)>> {
        let client = self.client().await?;
        if name == "users" {
            let rows = client
                .query("SELECT id,email,enabled,oidc_identity,revision FROM central_users WHERE deleted_at IS NULL ORDER BY id", &[])
                .await?;
            return rows
                .into_iter()
                .map(|row| {
                    Ok((
                        row.get(0),
                        serde_json::to_vec(&crate::central::managed::User {
                            id: row.get(0),
                            email: row.get(1),
                            enabled: row.get(2),
                            oidc_identity: row.get(3),
                        })?,
                        row.get(4),
                    ))
                })
                .collect();
        }
        bail!("unsupported registry entity kind: {name}; use typed entities")
    }

    pub(super) async fn load_device_entity_revisions(
        &self,
        tenant: &str,
    ) -> Result<Vec<(String, Vec<u8>, i64)>> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT id,tenant,user_id,token_hash,revoked,revision FROM central_devices WHERE tenant=$1 AND deleted_at IS NULL ORDER BY id",
                &[&tenant],
            )
            .await?;
        rows.into_iter()
            .map(|row| {
                Ok((
                    row.get(0),
                    serde_json::to_vec(&vault::Device {
                        id: row.get(0),
                        tenant: row.get(1),
                        user: row.get(2),
                        token_hash: row.get(3),
                        revoked: row.get(4),
                    })?,
                    row.get(5),
                ))
            })
            .collect()
    }

    pub(super) async fn load_device_entity_revision(
        &self,
        tenant: &str,
        entity_id: &str,
    ) -> Result<Option<(String, Vec<u8>, i64)>> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT id,tenant,user_id,token_hash,revoked,revision FROM central_devices WHERE tenant=$1 AND id=$2 AND deleted_at IS NULL",
                &[&tenant, &entity_id],
            )
            .await?;
        row.map(|row| {
            Ok((
                row.get(0),
                serde_json::to_vec(&vault::Device {
                    id: row.get(0),
                    tenant: row.get(1),
                    user: row.get(2),
                    token_hash: row.get(3),
                    revoked: row.get(4),
                })?,
                row.get(5),
            ))
        })
        .transpose()
    }

    pub(super) async fn save_registry_entities(
        &self,
        name: &str,
        entries: &[(String, Vec<u8>)],
    ) -> Result<()> {
        if name == "users" {
            for (id, payload) in entries {
                let inserted = self
                    .save_registry_entity_cas(name, id, payload, None)
                    .await?;
                if !inserted {
                    bail!("registry entity already exists: {name}/{id}");
                }
            }
            return Ok(());
        }
        let _ = entries;
        bail!("unsupported registry entity kind: {name}; use typed entities")
    }

    pub(super) async fn save_registry_entity_cas(
        &self,
        name: &str,
        entity_id: &str,
        payload: &[u8],
        expected_revision: Option<i64>,
    ) -> Result<bool> {
        if name == "users" {
            let user: crate::central::managed::User = serde_json::from_slice(payload)?;
            let client = self.client().await?;
            let changed = match expected_revision {
                None => client.execute(
                    "INSERT INTO central_users(id,email,enabled,oidc_identity,revision) VALUES($1,$2,$3,$4,0) ON CONFLICT(id) DO NOTHING",
                    &[&user.id, &user.email, &user.enabled, &user.oidc_identity],
                ).await?,
                Some(revision) => client.execute(
                    "UPDATE central_users SET email=$2,enabled=$3,oidc_identity=$4,revision=revision+1,updated_at=now() WHERE id=$1 AND revision=$5 AND deleted_at IS NULL",
                    &[&user.id, &user.email, &user.enabled, &user.oidc_identity, &revision],
                ).await?,
            };
            return Ok(changed == 1);
        }
        let _ = (entity_id, payload, expected_revision);
        bail!("unsupported registry entity kind: {name}; use typed entities")
    }

    pub(super) async fn save_device_entity_cas(
        &self,
        tenant: &str,
        entity_id: &str,
        payload: &[u8],
        expected_revision: Option<i64>,
    ) -> Result<bool> {
        let device: vault::Device = serde_json::from_slice(payload)?;
        if device.id != entity_id || device.tenant != tenant {
            bail!("device entity tenant or id does not match the scoped operation");
        }
        let client = self.client().await?;
        let changed = match expected_revision {
            None => client
                .execute(
                    "INSERT INTO central_devices(id,tenant,user_id,token_hash,revoked,revision) VALUES($2,$1,$3,$4,$5,0) ON CONFLICT(id) DO NOTHING",
                    &[&tenant, &device.id, &device.user, &device.token_hash, &device.revoked],
                )
                .await?,
            Some(revision) => client
                .execute(
                    "UPDATE central_devices SET user_id=$3,token_hash=$4,revoked=$5,revision=revision+1,updated_at=now() WHERE tenant=$1 AND id=$2 AND revision=$6 AND deleted_at IS NULL",
                    &[&tenant, &device.id, &device.user, &device.token_hash, &device.revoked, &revision],
                )
                .await?,
        };
        Ok(changed == 1)
    }

    pub(super) async fn account_state(
        &self,
        account_id: &str,
    ) -> Result<AccountState<CredentialRecord>> {
        let client = self.client().await?;
        let row = client.query_opt("SELECT user_id,alias,workspace,login,encrypted_vault,revision,deleted_at IS NOT NULL FROM central_accounts WHERE account_id=$1", &[&account_id]).await?;
        let Some(row) = row else {
            return Ok(AccountState::Missing);
        };
        if row.get::<_, bool>(6) {
            return Ok(AccountState::Removed);
        }
        let vault_bytes: Vec<u8> = row.get(4);
        Ok(AccountState::Active(CredentialRecord {
            account_id: account_id.into(),
            user_id: row.get(0),
            alias: row.get(1),
            workspace: row.get(2),
            login: row.get(3),
            vault: serde_json::from_slice(&vault::decrypt_bytes(&self.key, &vault_bytes)?)?,
            revision: row.get(5),
        }))
    }

    pub(super) async fn list_accounts(&self) -> Result<Vec<CredentialRecord>> {
        let client = self.client().await?;
        let rows = client.query("SELECT account_id,user_id,alias,workspace,login,encrypted_vault,revision FROM central_accounts WHERE deleted_at IS NULL ORDER BY account_id LIMIT 10001", &[]).await?;
        if rows.len() > 10_000 {
            bail!("central account hydration exceeds the 10000-account startup bound");
        }
        rows.into_iter()
            .map(|row| {
                let encrypted: Vec<u8> = row.get(5);
                Ok(CredentialRecord {
                    account_id: row.get(0),
                    user_id: row.get(1),
                    alias: row.get(2),
                    workspace: row.get(3),
                    login: row.get(4),
                    vault: serde_json::from_slice(&vault::decrypt_bytes(&self.key, &encrypted)?)?,
                    revision: row.get(6),
                })
            })
            .collect()
    }

    pub(super) async fn list_account_aliases(&self, user_id: &str) -> Result<Vec<String>> {
        let client = self.client().await?;
        let rows = client
            .query(
                "SELECT alias FROM central_accounts WHERE user_id=$1 AND deleted_at IS NULL ORDER BY alias LIMIT 10000",
                &[&user_id],
            )
            .await?;
        Ok(rows.into_iter().map(|row| row.get(0)).collect())
    }

    pub(super) async fn record_live_session(
        &self,
        account_id: &str,
        user_id: &str,
        alias: &str,
        device_id: &str,
    ) -> Result<()> {
        // A blocked observation must not queue credential queries behind it.
        let client = self.observation_client().await?;
        client
            .execute(
                "INSERT INTO account_live_sessions(account_id,user_id,alias,device_id,last_seen,deleted_at) VALUES($1,$2,$3,$4,now(),NULL) ON CONFLICT(account_id,device_id) DO UPDATE SET user_id=EXCLUDED.user_id,alias=EXCLUDED.alias,last_seen=EXCLUDED.last_seen WHERE account_live_sessions.deleted_at IS NULL",
                &[&account_id, &user_id, &alias, &device_id],
            )
            .await?;
        Ok(())
    }

    pub(super) async fn prune_live_sessions(&self, account_id: &str, user_id: &str) -> Result<()> {
        let client = self.observation_client().await?;
        // Reclaim ephemeral history after 24 hours, but keep recent deletion
        // evidence through the live window even when its last heartbeat is old.
        client.execute(
            "WITH expired AS (SELECT account_id,device_id FROM account_live_sessions WHERE account_id=$1 AND user_id=$2 AND last_seen < now()-interval '1 day' AND (deleted_at IS NULL OR deleted_at < now()-interval '10 minutes') ORDER BY last_seen LIMIT 1000 FOR UPDATE SKIP LOCKED) DELETE FROM account_live_sessions AS sessions USING expired WHERE sessions.account_id=expired.account_id AND sessions.device_id=expired.device_id AND sessions.user_id=$2",
            &[&account_id, &user_id],
        ).await?;
        Ok(())
    }

    pub(super) async fn live_session_count(
        &self,
        account_id: &str,
        window: Duration,
    ) -> Result<usize> {
        let client = self.observation_client().await?;
        let row = client
            .query_one(
                "SELECT COUNT(*)::BIGINT FROM account_live_sessions WHERE account_id=$1 AND deleted_at IS NULL AND last_seen >= now()-($2::bigint * interval '1 second')",
                &[&account_id, &(window.as_secs() as i64)],
            )
            .await?;
        let count: i64 = row.get(0);
        usize::try_from(count).context("live session count overflow")
    }

    pub(super) async fn lookup_active_account_alias(
        &self,
        user_id: &str,
        alias: &str,
    ) -> Result<Option<ActiveAccountAlias>> {
        let client = self.client().await?;
        let row = client
            .query_opt(
                "SELECT alias FROM central_accounts WHERE user_id=$1 AND lower(alias)=lower($2) AND deleted_at IS NULL",
                &[&user_id, &alias],
            )
            .await?;
        Ok(row.map(|row| ActiveAccountAlias { alias: row.get(0) }))
    }

    pub(super) async fn account_by_alias_state(
        &self,
        user_id: &str,
        alias: &str,
    ) -> Result<AccountState<CredentialRecord>> {
        let client = self.client().await?;
        let row = client
            .query_opt("SELECT account_id,alias,workspace,login,encrypted_vault,revision,deleted_at IS NOT NULL FROM central_accounts WHERE user_id=$1 AND lower(alias)=lower($2)", &[&user_id, &alias])
            .await?;
        let Some(row) = row else {
            return Ok(AccountState::Missing);
        };
        if row.get::<_, bool>(6) {
            return Ok(AccountState::Removed);
        }
        let encrypted: Vec<u8> = row.get(4);
        Ok(AccountState::Active(CredentialRecord {
            account_id: row.get(0),
            user_id: Some(user_id.into()),
            alias: row.get(1),
            workspace: row.get(2),
            login: row.get(3),
            vault: serde_json::from_slice(&vault::decrypt_bytes(&self.key, &encrypted)?)?,
            revision: row.get(5),
        }))
    }

    pub(super) async fn acquire_lease(
        &self,
        account_id: &str,
        holder_id: &str,
        ttl: Duration,
    ) -> Result<Lease> {
        self.acquire_login_lease(account_id, holder_id, ttl, None)
            .await?
            .context("refresh lease is held by another instance")
    }

    pub(super) async fn acquire_login_lease(
        &self,
        account_id: &str,
        holder_id: &str,
        ttl: Duration,
        login: Option<(&login::LoginOperation, &str)>,
    ) -> Result<Option<Lease>> {
        let login_id = login.map(|(op, _)| op.id.as_str());
        let local_holder = login.map(|(op, _)| op.holder.as_str());
        let login_epoch = login.map(|(op, _)| op.epoch);
        let refresh_holder = login.map(|(_, refresh)| refresh);
        let ttl_seconds = ttl.as_secs() as i64;
        // Expiry alone cannot prove a foreign refresh child stopped. A renewal
        // can replace its own replica's refresh lease because its worker settles
        // that child. The login holder rotates after an outage; the refresh
        // holder does not, so match the lease by the refresh holder.
        // Hold this account's row through the claim, without schema admission.
        // Removal must take FOR UPDATE on the same account before tombstoning
        // it; FOR SHARE rechecks deleted_at after an in-flight writer commits.
        // Writers that also need schema admission take it before account/lease.
        const CLAIM: &str = concat!(
            "WITH reset_guard AS MATERIALIZED (SELECT ",
            reset_mutation_guard!(),
            " AS available) INSERT INTO account_refresh_leases(account_id,holder_id,epoch,expires_at) SELECT $1,$2,1,clock_timestamp()+($3::bigint * interval '1 second') WHERE (SELECT available FROM reset_guard) AND EXISTS(SELECT 1 FROM central_accounts WHERE account_id=$1 AND deleted_at IS NULL FOR SHARE) AND ($4::text IS NULL OR EXISTS(SELECT 1 FROM central_login_operations o JOIN central_login_holders h ON h.holder_id=o.holder_id WHERE o.id=$4 AND o.account_id=$1 AND o.holder_id=$5 AND o.epoch=$6 AND o.phase='candidate' AND o.expires_at>clock_timestamp() AND h.deleted_at IS NULL AND h.expires_at>clock_timestamp())) AND NOT EXISTS (SELECT 1 FROM central_login_operations WHERE ",
            login_fence!(),
            " AND ($4::text IS NULL OR (phase<>'rejected' AND (id<>$4 OR account_id<>$1)))) ON CONFLICT(account_id) DO UPDATE SET holder_id=EXCLUDED.holder_id,epoch=account_refresh_leases.epoch+1,expires_at=EXCLUDED.expires_at,released=false,legacy_handoff=false WHERE (account_refresh_leases.expires_at <= clock_timestamp() OR account_refresh_leases.holder_id=EXCLUDED.holder_id) AND ($4::text IS NULL OR account_refresh_leases.released OR account_refresh_leases.holder_id=$7 OR account_refresh_leases.holder_id=EXCLUDED.holder_id) RETURNING epoch"
        );
        let params: [&(dyn tokio_postgres::types::ToSql + Sync); 7] = [
            &account_id,
            &holder_id,
            &ttl_seconds,
            &login_id,
            &local_holder,
            &login_epoch,
            &refresh_holder,
        ];
        let row = if login.is_some() {
            // Candidate claims retain their existing login epoch ordering.
            let mut connection = self.admission_client().await?;
            let tx = connection.transaction().await?;
            let _timing = identity::lock_admission(&tx).await?;
            let row = tx.query_opt(CLAIM, &params).await?;
            tx.commit().await?;
            row
        } else {
            // Ordinary refreshes must not queue behind login admission.
            self.client().await?.query_opt(CLAIM, &params).await?
        };
        if row.is_none() {
            // CLAIM itself rejects removal. Only a rejected claim needs an
            // additional read to distinguish durable removal from contention.
            let state = self
                .client()
                .await?
                .query_opt(
                    "SELECT deleted_at IS NOT NULL FROM central_accounts WHERE account_id=$1",
                    &[&account_id],
                )
                .await?;
            if state.is_some_and(|row| row.get::<_, bool>(0)) {
                bail!(AccountRemoved);
            }
        }
        Ok(row.map(|row| Lease {
            account_id: account_id.into(),
            holder_id: holder_id.into(),
            epoch: row.get(0),
        }))
    }

    pub(super) async fn fenced_write(
        &self,
        lease: &Lease,
        record: &CredentialRecord,
    ) -> Result<bool> {
        self.fenced_write_observed(lease, record, None).await
    }

    /// Both branches publish the observation under the same lease predicate,
    /// so evidence never outlives the credential it describes.
    pub(super) async fn fenced_write_observed(
        &self,
        lease: &Lease,
        record: &CredentialRecord,
        observation: Option<&super::super::fast_path::Observation>,
    ) -> Result<bool> {
        if lease.account_id != record.account_id {
            bail!("lease account does not match credential account")
        }
        let serialized = serde_json::to_vec(&record.vault)?;
        let encrypted = vault::encrypt_bytes(&self.key, &serialized)?;
        let claims = identity::Claims::from_record(record)?;
        let cipher = vault::cipher(&self.key)?;
        let mut connection = self.admission_client().await?;
        let client = connection.transaction().await?;
        let _admission_timing = identity::lock_admission(&client).await?;
        // Claims lock account then lease; publication must use that order too.
        let changed = client.execute(
            "WITH active_account AS MATERIALIZED (SELECT account_id FROM central_accounts WHERE account_id=$1 AND deleted_at IS NULL FOR UPDATE), valid_lease AS (SELECT account_id FROM account_refresh_leases WHERE account_id IN (SELECT account_id FROM active_account) AND holder_id=$8 AND epoch=$9 AND expires_at > clock_timestamp() FOR UPDATE) UPDATE central_accounts SET user_id=$2,alias=$3,workspace=$4,login=$5,encrypted_vault=$6,revision=$7,updated_at=clock_timestamp() WHERE central_accounts.account_id=$1 AND central_accounts.deleted_at IS NULL AND central_accounts.revision < $7 AND EXISTS (SELECT 1 FROM valid_lease WHERE valid_lease.account_id=central_accounts.account_id)",
            &[&record.account_id, &record.user_id, &record.alias, &record.workspace, &record.login, &encrypted, &record.revision, &lease.holder_id, &lease.epoch],
        ).await?;
        if changed == 1 {
            if let Some(claims) = claims.as_ref() {
                match identity::record_claims(&client, &record.account_id, claims).await {
                    Ok(()) => {}
                    Err(identity::IdentityCheckError::Denied(_)) => return Ok(false),
                    Err(identity::IdentityCheckError::Other(error)) => return Err(error),
                }
            }
            if let Some(observation) = observation {
                record_observation(&client, lease, record, observation).await?;
            }
            client.commit().await?;
            return Ok(true);
        }
        let row = client.query_opt("SELECT encrypted_vault FROM central_accounts JOIN account_refresh_leases USING(account_id) WHERE central_accounts.account_id=$1 AND central_accounts.deleted_at IS NULL AND account_refresh_leases.holder_id=$2 AND account_refresh_leases.epoch=$3 AND account_refresh_leases.expires_at > clock_timestamp() AND central_accounts.revision=$4", &[&record.account_id, &lease.holder_id, &lease.epoch, &record.revision]).await?;
        let unchanged = row.is_some_and(|row| {
            let stored: Vec<u8> = row.get(0);
            vault::decrypt_with_cipher(&cipher, &stored)
                .ok()
                .is_some_and(|plain| plain == serialized)
        });
        if unchanged && let Some(observation) = observation {
            record_observation(&client, lease, record, observation).await?;
            client.commit().await?;
        }
        Ok(unchanged)
    }

    pub(super) async fn fast_token_read(
        &self,
        account_id: &str,
    ) -> Result<AccountState<super::super::fast_path::FastRead>> {
        let row = self.client().await?.query_opt(concat!(
            "SELECT current_database() AS database,a.user_id,a.alias,a.revision,a.encrypted_vault,a.deleted_at IS NOT NULL AS removed,",
            "EXISTS(SELECT 1 FROM central_login_operations WHERE ", login_fence!(), ") AS fenced,",
            "e.auth_revision,e.account_revision,e.routing_supported,",
            "EXTRACT(EPOCH FROM clock_timestamp()-e.routing_observed_at)::float8 AS routing_age,",
            "e.billing_class,e.plan_type,e.usage_present,e.usage_weekly_used_percent,e.usage_weekly_resets_at,",
            "e.usage_five_hour_used_percent,e.usage_five_hour_resets_at,e.usage_allowed,e.usage_limit_reached,e.usage_max_used_percent,e.peak_used_percent,",
            "EXTRACT(EPOCH FROM clock_timestamp()-e.billing_observed_at)::float8 AS billing_age,",
            "EXTRACT(EPOCH FROM clock_timestamp())::bigint AS now ",
            "FROM central_accounts a LEFT JOIN central_token_evidence e ON e.account_id=a.account_id AND e.deleted_at IS NULL ",
            "WHERE a.account_id=$1"
        ), &[&account_id]).await?;
        let row = match row {
            Some(row) if row.get::<_, bool>("removed") => return Ok(AccountState::Removed),
            Some(row) => row,
            None => return Ok(AccountState::Missing),
        };
        let encrypted: Vec<u8> = row.get("encrypted_vault");
        let vault = serde_json::from_slice(&vault::decrypt_bytes(&self.key, &encrypted)?)?;
        let age = |seconds: f64| Duration::from_secs_f64(seconds.max(0.0));
        let evidence = match row.get::<_, Option<String>>("auth_revision") {
            None => None,
            Some(auth_revision) => Some(super::super::fast_path::Evidence {
                auth_revision,
                account_revision: row.get("account_revision"),
                routing_supported: row.get("routing_supported"),
                routing_age: age(row.get("routing_age")),
                billing: match (
                    row.get::<_, Option<String>>("billing_class"),
                    row.get::<_, Option<f64>>("billing_age"),
                ) {
                    (Some(class), Some(seconds)) => Some(super::super::fast_path::Billing {
                        class: serde_json::from_value(Value::String(class))?,
                        plan_type: row.get("plan_type"),
                        usage: row
                            .get::<_, Option<bool>>("usage_present")
                            .unwrap_or(false)
                            .then(|| crate::statusline::Usage {
                                age_seconds: 0,
                                weekly_used_percent: row.get("usage_weekly_used_percent"),
                                weekly_resets_at: row.get("usage_weekly_resets_at"),
                                five_hour_used_percent: row.get("usage_five_hour_used_percent"),
                                five_hour_resets_at: row.get("usage_five_hour_resets_at"),
                                allowed: row.get("usage_allowed"),
                                limit_reached: row.get("usage_limit_reached"),
                                max_used_percent: row.get("usage_max_used_percent"),
                            }),
                        peak_used_percent: row.get("peak_used_percent"),
                        age: age(seconds),
                    }),
                    _ => None,
                },
            }),
        };
        Ok(AccountState::Active(super::super::fast_path::FastRead {
            database: row.get("database"),
            user_id: row.get("user_id"),
            alias: row.get("alias"),
            revision: row.get("revision"),
            vault,
            fenced: row.get("fenced"),
            evidence,
            now: row.get("now"),
        }))
    }

    pub(super) async fn create_enrollment(
        &self,
        challenge: &str,
        payload: &[u8],
        ttl: Duration,
    ) -> Result<()> {
        let hash = vault::digest(challenge.as_bytes());
        let encrypted = vault::encrypt_bytes(&self.key, payload)?;
        let client = self.client().await?;
        client.execute("INSERT INTO enrollment_challenges(challenge_hash,encrypted_payload,expires_at) VALUES($1,$2,now()+($3::bigint * interval '1 second')) ON CONFLICT(challenge_hash) DO UPDATE SET encrypted_payload=EXCLUDED.encrypted_payload,expires_at=EXCLUDED.expires_at,consumed_at=NULL", &[&hash, &encrypted, &(ttl.as_secs() as i64)]).await?;
        Ok(())
    }

    pub(super) async fn consume_enrollment(&self, challenge: &str) -> Result<Option<Vec<u8>>> {
        let hash = vault::digest(challenge.as_bytes());
        let client = self.client().await?;
        let row = client.query_opt("UPDATE enrollment_challenges SET consumed_at=now() WHERE challenge_hash=$1 AND consumed_at IS NULL AND expires_at > now() RETURNING encrypted_payload", &[&hash]).await?;
        row.map(|row| {
            let encrypted: Vec<u8> = row.get(0);
            vault::decrypt_bytes(&self.key, &encrypted)
        })
        .transpose()
    }
}

/// Upsert evidence only while the writer's lease is valid. A billing-free
/// observation keeps billing evidence of the same revisions and drops older.
async fn record_observation(
    client: &tokio_postgres::Transaction<'_>,
    lease: &Lease,
    record: &CredentialRecord,
    observation: &super::super::fast_path::Observation,
) -> Result<()> {
    let millis = |age: Duration| age.as_millis().min(i64::MAX as u128) as i64;
    let billing = observation.billing.as_ref();
    let class = billing
        .map(|billing| serde_json::to_value(billing.class))
        .transpose()?
        .and_then(|value| value.as_str().map(str::to_owned));
    let plan = billing.and_then(|billing| billing.plan_type.clone());
    let usage = billing.and_then(|billing| billing.usage.as_ref());
    let billing_age = billing.map(|billing| millis(billing.age));
    // Billing columns follow a billing observation, or keep an active row's
    // values for the same revisions; anything else clears them.
    const KEEP: &str = "central_token_evidence.deleted_at IS NULL AND central_token_evidence.auth_revision=EXCLUDED.auth_revision AND central_token_evidence.account_revision=EXCLUDED.account_revision";
    let billing_columns = [
        "billing_class",
        "plan_type",
        "usage_weekly_used_percent",
        "usage_weekly_resets_at",
        "usage_five_hour_used_percent",
        "usage_five_hour_resets_at",
        "usage_allowed",
        "usage_limit_reached",
        "usage_max_used_percent",
        "peak_used_percent",
        "billing_observed_at",
    ]
    .map(|column| {
        format!("{column}=CASE WHEN EXCLUDED.billing_observed_at IS NOT NULL THEN EXCLUDED.{column} WHEN {KEEP} THEN central_token_evidence.{column} END")
    })
    .join(",");
    let statement = format!(
        "INSERT INTO central_token_evidence(account_id,account_revision,auth_revision,routing_supported,routing_observed_at,billing_class,plan_type,usage_weekly_used_percent,usage_weekly_resets_at,usage_five_hour_used_percent,usage_five_hour_resets_at,usage_allowed,usage_limit_reached,usage_max_used_percent,usage_present,peak_used_percent,billing_observed_at,deleted_at) SELECT $1,$2,$3,true,clock_timestamp()-($4::bigint*interval '1 millisecond'),$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$18,CASE WHEN $15::bigint IS NULL THEN NULL ELSE clock_timestamp()-($15::bigint*interval '1 millisecond') END,NULL WHERE EXISTS(SELECT 1 FROM account_refresh_leases WHERE account_id=$1 AND holder_id=$16 AND epoch=$17 AND expires_at>clock_timestamp()) ON CONFLICT(account_id) DO UPDATE SET account_revision=EXCLUDED.account_revision,auth_revision=EXCLUDED.auth_revision,routing_supported=EXCLUDED.routing_supported,routing_observed_at=EXCLUDED.routing_observed_at,{billing_columns},usage_present=CASE WHEN EXCLUDED.billing_observed_at IS NOT NULL THEN EXCLUDED.usage_present WHEN {KEEP} THEN central_token_evidence.usage_present ELSE false END,deleted_at=NULL"
    );
    client
        .execute(
            &statement,
            &[
                &record.account_id,
                &record.revision,
                &observation.auth_revision,
                &millis(observation.routing_age),
                &class,
                &plan,
                &usage.and_then(|usage| usage.weekly_used_percent),
                &usage.and_then(|usage| usage.weekly_resets_at),
                &usage.and_then(|usage| usage.five_hour_used_percent),
                &usage.and_then(|usage| usage.five_hour_resets_at),
                &usage.and_then(|usage| usage.allowed),
                &usage.and_then(|usage| usage.limit_reached),
                &usage.and_then(|usage| usage.max_used_percent),
                &usage.is_some(),
                &billing_age,
                &lease.holder_id,
                &lease.epoch,
                &billing.and_then(|billing| billing.peak_used_percent),
            ],
        )
        .await?;
    Ok(())
}

fn tls_connector() -> Result<tokio_postgres_rustls::MakeRustlsConnect> {
    let mut roots = rustls::RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    if let Ok(path) = std::env::var("CODEXCTL_CENTRAL_DB_CA_FILE") {
        let file = std::fs::File::open(&path)
            .with_context(|| format!("read CODEXCTL_CENTRAL_DB_CA_FILE {path:?}"))?;
        let reader = BufReader::new(file);
        use rustls::pki_types::pem::PemObject;
        for certificate in rustls::pki_types::CertificateDer::pem_reader_iter(reader) {
            let certificate = certificate.context("parse central PostgreSQL CA bundle")?;
            roots
                .add(certificate)
                .context("add central PostgreSQL CA certificate")?;
        }
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(tokio_postgres_rustls::MakeRustlsConnect::new(config))
}
