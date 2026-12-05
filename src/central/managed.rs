//! Multi-user account server. Refresh owners keep every refresh token inside the server boundary.
use crate::MutexExt;
mod http;
mod import;
mod owner_request;
mod startup;

use http::{LocalOwner, fast_token, observe, refresh_legacy_usage};
pub(super) use http::{
    RevokeDevice, RevokeOutcome, account_catalog, api_routes, log_dashboard_failure, readiness,
    revoke_machine,
};
#[cfg(test)]
use http::{accounts, catalog_needs_reconcile};
use startup::spawn_owner;
pub use startup::{ServeConfig, serve};
pub(super) use startup::{
    definitely_not_started, launch_owner, prepare_owner, previous_owner_exited, retained_auth,
};

use owner_request::{initialize_owner, recover_unhealthy_owners, token};
// Existing authority/epoch tests exercise private implementation seams only.
#[cfg(test)]
use owner_request::{
    BackgroundRecovery, SettlementRecovery, fence_background_owner, lease_guarded_verification,
    settle_background_recovery, terminate_lost_import,
};

use super::{
    catalog, enrollment, fast_path,
    owner::{RefreshOwner, TokenFailure, TokenRequest, TokenResponse},
    relay_ingest::{AcceptedRelayEvent, RelayEvent, RelayMetrics, RelayTokenBucket},
    relogin,
    rpc::Rpc,
    storage::{CentralStore, CredentialRecord},
    transport,
    vault::{self, Vault},
};
use crate::{api, store};
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header::RETRY_AFTER},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    future::Future,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex as StdMutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::sync::{Mutex, Notify, RwLock, Semaphore};

const IMPORT_LEASE_TTL: std::time::Duration = std::time::Duration::from_secs(120);
const IMPORT_LEASE_RENEW_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);
const IMPORT_LEASE_RETRY_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);
const IMPORT_LEASE_SAFETY_MARGIN: std::time::Duration = std::time::Duration::from_secs(30);
const LOGIN_HOLDER_RENEWAL_RETRY_WINDOW: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Clone, Serialize, Deserialize)]
pub struct User {
    pub id: String,
    pub email: String,
    pub enabled: bool,
    /// A replacement OIDC identity; the company-user ID and all ownership stay stable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oidc_identity: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub user_id: String,
    pub alias: String,
    pub label: Option<String>,
    pub account_id: String,
    pub plan: Option<String>,
    pub billing_class: api::BillingClass,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credits: Option<api::Credits>,
    pub primary_used: Option<f64>,
    pub secondary_used: Option<f64>,
    pub primary_window_seconds: Option<u64>,
    pub secondary_window_seconds: Option<u64>,
    pub primary_resets_at: Option<i64>,
    pub resets_at: Option<i64>,
    pub available: bool,
    pub usage_score: Option<f64>,
    #[serde(default)]
    pub usage_age_seconds: Option<u64>,
    #[serde(default)]
    pub usage_stale: bool,
    #[serde(default)]
    pub usage_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub statusline_usage: Option<crate::statusline::Usage>,
    /// Recent launch sessions, or None if the session store could not be read.
    #[serde(default = "legacy_live_sessions")]
    pub live_sessions: Option<usize>,
    /// Recent 429 ratio reported by a client, when available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recent_429_rate: Option<f64>,
    /// Set when the account is borrowed from another company user.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loan: Option<LoanInfo>,
}
/// The loan behind a borrowed catalog entry.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LoanInfo {
    pub id: String,
    pub lender_email: String,
    pub ends_at: i64,
    /// A bounded reason when the loan cannot issue tokens now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<String>,
}
// Older account servers do not report load; preserve their zero-load tie-break.
fn legacy_live_sessions() -> Option<usize> {
    Some(0)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Import {
    pub alias: String,
    pub label: Option<String>,
    pub auth: Value,
}
#[derive(Default)]
struct Failure {
    count: u64,
    last: i64,
}
#[derive(Clone)]
pub(super) struct AccountIndex {
    pub(super) user: String,
    pub(super) alias: String,
}
type Owners = BTreeMap<String, (AccountIndex, Arc<Mutex<RefreshOwner>>)>;
// Overlap retains a seat reservation even if UID evidence is missing or conflicts.
// It is never permission to replace credentials.
pub(super) fn overlaps(left: &Value, right: &Value) -> bool {
    if vault::account(left).ok() != vault::account(right).ok() {
        return false;
    }
    let left = api::token_logins(vault::token(left).unwrap_or(""));
    let right = api::token_logins(vault::token(right).unwrap_or(""));
    let uid = left.uid.as_ref().zip(right.uid.as_ref());
    let sub = left.sub.as_ref().zip(right.sub.as_ref());
    uid.is_some_and(|(a, b)| a == b)
        || sub.is_some_and(|(a, b)| a == b)
        || (uid.is_none() && sub.is_none())
}

#[derive(Clone)]
pub(super) struct AccountServer {
    pub state: PathBuf,
    pub key: PathBuf,
    pub(super) binary: PathBuf,
    pub(super) read_only: bool,
    pub(super) ownership_unresolved: Arc<AtomicBool>,
    pub(super) owners: Arc<RwLock<Owners>>,
    pub(super) imports: Arc<Mutex<()>>,
    pub(super) settlements: Arc<Settlements>,
    pub sso: Option<Arc<enrollment::Sso>>,
    pub(super) browser_sessions_available: bool,
    pub(super) browser_logins_enabled: bool,
    pub(super) browser_remove_enabled: bool,
    pub(super) browser_resets_enabled: bool,
    pub(super) activity: Arc<super::activity::Activity>,
    pub(super) reset_reader: super::resets::Reader,
    pub(super) catalog: Arc<catalog::Reader>,
    failures: Arc<StdMutex<BTreeMap<&'static str, Failure>>>,
    relay_metrics: Arc<StdMutex<RelayMetrics>>,
    pub(super) outcomes: crate::outcomes::Outcomes,
    pub(super) work: Arc<Semaphore>,
    pub(super) session_writes: Arc<Semaphore>,
    pub(super) stopping: Arc<AtomicBool>,
    pub(super) recovery_stop: Arc<tokio::sync::Notify>,
    pub(super) background_recovery: bool,
    pub(super) relogins: Arc<StdMutex<BTreeMap<String, Arc<AtomicBool>>>>,
    pub(super) shared_login_workers: Arc<StdMutex<BTreeSet<(String, String)>>>,
    pub(super) central: Option<CentralStore>,
    /// Stable for the process: refresh leases outlive a login holder outage.
    pub(super) holder_id: String,
    /// Login incarnation. It changes when a lost holder lease recovers.
    pub(super) login_holder: Arc<StdMutex<String>>,
    pub(super) login_holder_live: Arc<AtomicBool>,
    pub(super) registry: Option<Arc<std::sync::RwLock<RegistryState>>>,
}
impl AccountServer {
    /// Returns the shared PostgreSQL HA store when running in shared mode,
    /// or `None` when running on local single-host file storage.
    pub(super) fn shared_store(&self) -> Option<&CentralStore> {
        self.central.as_ref().filter(|store| store.is_shared())
    }

    fn relay_reject(&self, reason: &'static str) {
        *self
            .relay_metrics
            .lock_unpoisoned()
            .rejected
            .entry(reason)
            .or_default() += 1;
    }

    async fn relay_accept(
        &self,
        device: &vault::Device,
        event: AcceptedRelayEvent,
    ) -> std::result::Result<bool, HttpError> {
        let capacity = matches!(&event, AcceptedRelayEvent::AccountCapacity(_));
        let allowed = match self.shared_store() {
            Some(store) => {
                let allowed = if capacity {
                    store.capacity_event_allowed(&device.id).await
                } else {
                    store.relay_event_allowed(&device.id).await
                };
                allowed.map_err(|_| {
                    self.error(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "relay_rate_limiter_unavailable",
                    )
                })?
            }
            None => {
                let mut metrics = self.relay_metrics.lock_unpoisoned();
                let bucket = metrics
                    .buckets
                    .entry(if capacity {
                        format!("capacity:{}", device.id)
                    } else {
                        device.id.clone()
                    })
                    .or_insert_with(|| {
                        if capacity {
                            RelayTokenBucket::with_limits(256.0, 64.0)
                        } else {
                            RelayTokenBucket::new()
                        }
                    });
                bucket.take()
            }
        };
        if !allowed {
            return Ok(false);
        }
        let key = match event {
            AcceptedRelayEvent::AccountCapacity(report) => {
                super::capacity::accept(self, device, report).await?;
                return Ok(true);
            }
            AcceptedRelayEvent::Capacity(key) => key,
            AcceptedRelayEvent::Stop(report) => {
                self.outcomes.stopped(&report);
                return Ok(true);
            }
            AcceptedRelayEvent::Selection(report) => {
                self.outcomes.selected(report);
                return Ok(true);
            }
        };
        let mut metrics = self.relay_metrics.lock_unpoisoned();
        *metrics.accepted.entry(key.clone()).or_default() += 1;
        if key.outcome == "exhausted" {
            metrics
                .event_timestamps
                .insert(key, chrono::Utc::now().timestamp());
        }
        Ok(true)
    }

    pub(super) fn login_holder(&self) -> String {
        self.login_holder.lock_unpoisoned().clone()
    }

    fn replace_login_holder(&self, holder: String) {
        *self.login_holder.lock_unpoisoned() = holder;
    }
}
#[derive(Clone)]
pub(super) struct RegistryState {
    pub users: Vec<User>,
    pub devices: Vec<vault::Device>,
}
pub(super) struct HttpError {
    pub(super) status: StatusCode,
    pub(super) reason: &'static str,
    /// The current alias, for `account_renamed`.
    pub(super) alias: Option<String>,
    pub(super) retry_after: Option<u64>,
}
impl IntoResponse for HttpError {
    fn into_response(self) -> Response {
        let body = match self.alias {
            Some(alias) => json!({"error":self.reason,"alias":alias}),
            None => json!({"error":self.reason}),
        };
        let mut response = (self.status, Json(body)).into_response();
        if let Some(seconds) = self.retry_after {
            response
                .headers_mut()
                .insert(RETRY_AFTER, HeaderValue::from(seconds));
        }
        response.extensions_mut().insert(FailureReason);
        response
    }
}
#[derive(Clone)]
struct FailureReason;

pub fn setup(state: &Path, key: &Path) -> Result<()> {
    let _lock = vault::lock(state, "owner.lock")?;
    if state.join("users.json").try_exists()? || state.join("vault.enc").try_exists()? {
        bail!("server state already initialized");
    }
    if key.try_exists()? {
        if vault::private_read(key)?.len() != 32 {
            bail!("vault key must contain exactly 32 bytes");
        }
    } else {
        vault::create_secret(key, &enrollment::random_bytes())?;
    }
    store::ensure_private_dir(&state.join("accounts"))?;
    vault::save_devices(state, &[])?;
    // The pod initializer treats this registry as the completion marker.
    store::atomic_write(&state.join("users.json"), b"[]")
}
pub fn users(state: &Path) -> Result<Vec<User>> {
    Ok(serde_json::from_slice(&vault::private_read(
        &state.join("users.json"),
    )?)?)
}
pub fn set_user(state: &Path, id: &str, enabled: bool) -> Result<()> {
    let _lock = vault::registry_lock(state, "users.lock")?;
    let mut users = users(state)?;
    let user = users
        .iter_mut()
        .find(|u| u.id == id)
        .context("user not found")?;
    user.enabled = enabled;
    store::atomic_write(&state.join("users.json"), &serde_json::to_vec(&users)?)
}

/// Mutate one user in PostgreSQL using its entity revision.  The local file is
/// not consulted in PostgreSQL mode, so a stale pod cannot replace another
/// instance's concurrent enrollment or revocation changes.
pub async fn set_user_central(state: &Path, key: &Path, id: &str, enabled: bool) -> Result<()> {
    let central = super::storage::runtime_store(state, key).await?;
    let rows = central.load_registry_entity_revisions("users").await?;
    let Some((_, payload, revision)) = rows.iter().find(|(entity_id, _, _)| entity_id == id) else {
        bail!("user not found");
    };
    let mut user: User = serde_json::from_slice(payload)?;
    user.enabled = enabled;
    let updated = central
        .save_registry_entity_cas("users", id, &serde_json::to_vec(&user)?, Some(*revision))
        .await?;
    if !updated {
        bail!("user changed concurrently; retry");
    }
    Ok(())
}

pub async fn list_users_central(state: &Path, key: &Path) -> Result<Vec<User>> {
    let central = super::storage::runtime_store(state, key).await?;
    central_registry_users(&central).await
}
pub(super) enum UserEnrollment {
    Recorded,
    Disabled,
}
pub(super) fn record_user(state: &Path, id: &str, email: &str) -> Result<UserEnrollment> {
    let _lock = vault::registry_lock(state, "users.lock")?;
    let mut users = users(state)?;
    if let Some(user) = users.iter_mut().find(|u| u.id == id) {
        if !user.enabled {
            return Ok(UserEnrollment::Disabled);
        }
        user.email = email.into();
    } else {
        users.push(User {
            id: id.into(),
            email: email.into(),
            enabled: true,
            oidc_identity: None,
        });
    }
    store::atomic_write(&state.join("users.json"), &serde_json::to_vec(&users)?)?;
    Ok(UserEnrollment::Recorded)
}
pub(super) fn normalize_alias(alias: &str) -> Result<&str> {
    store::validate_alias(alias)
}
pub fn account_key(user: &str, alias: &str) -> String {
    vault::digest(format!("{user}\0{}", alias.to_ascii_lowercase()).as_bytes())
}

fn instance_holder_id() -> String {
    let host = std::env::var("HOSTNAME")
        .or_else(|_| std::fs::read_to_string("/etc/hostname").map(|v| v.trim().to_owned()))
        .unwrap_or_else(|_| "unknown-host".into());
    let boot_nonce = vault::digest(&enrollment::random_bytes());
    vault::digest(format!("{host}:{}:{boot_nonce}", std::process::id()).as_bytes())
}

fn holder_renewal_lost(renewed: &Result<bool>, since_last_success: std::time::Duration) -> bool {
    match renewed {
        Ok(true) => false,
        Ok(false) => true,
        Err(_) => since_last_success >= LOGIN_HOLDER_RENEWAL_RETRY_WINDOW,
    }
}

fn shared_login_ready(
    local: bool,
    reachable: Option<bool>,
    central: bool,
    holder_live: bool,
) -> bool {
    local && reachable.is_none_or(|value| value) && (!central || holder_live)
}

pub(super) fn account_summary(owner: &RefreshOwner) -> Account {
    let limits = owner.limits.as_ref().map(|v| &v["rateLimits"]);
    let usage = owner
        .limits
        .as_ref()
        .and_then(|v| super::owner::usage(v).ok());
    let windows = usage.as_ref().and_then(|u| u.rate_limit.as_ref());
    let billing = owner
        .limits
        .as_ref()
        .map(super::owner::billing_class)
        .unwrap_or(api::BillingClass::Unknown);
    Account {
        user_id: owner.vault.user.clone(),
        alias: owner.vault.alias.trim().to_owned(),
        label: owner.vault.label.clone(),
        account_id: vault::account(&owner.vault.auth).unwrap_or_default(),
        plan: limits
            .and_then(|v| v["planType"].as_str())
            .map(str::to_owned)
            .or_else(|| {
                api::token_identity(vault::token(&owner.vault.auth).ok()?).and_then(|i| i.plan)
            }),
        billing_class: billing,
        credits: usage.as_ref().and_then(|u| u.credits.clone()),
        statusline_usage: None,
        primary_used: windows
            .and_then(|r| r.short_window())
            .map(|w| w.used_percent),
        secondary_used: windows
            .and_then(|r| r.long_window())
            .map(|w| w.used_percent),
        primary_window_seconds: windows
            .and_then(api::RateLimit::short_window)
            .and_then(api::RateLimitWindow::duration_seconds),
        secondary_window_seconds: windows
            .and_then(api::RateLimit::long_window)
            .and_then(api::RateLimitWindow::duration_seconds),
        primary_resets_at: windows
            .and_then(api::RateLimit::short_window)
            .and_then(api::RateLimitWindow::reset_timestamp),
        resets_at: windows
            .and_then(|r| r.long_window())
            .and_then(|w| w.reset_timestamp()),
        available: owner.selectable(),
        usage_age_seconds: owner
            .limits_observed
            .as_ref()
            .map(|(at, _)| at.elapsed().as_secs()),
        usage_stale: owner
            .limits_observed
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= catalog::TTL),
        usage_error: None,
        usage_score: owner
            .limits
            .as_ref()
            .and_then(|v| super::owner::usage(v).ok())
            .and_then(|u| u.rate_limit.map(|r| r.availability_score())),
        live_sessions: Some(0),
        recent_429_rate: None,
        loan: None,
    }
}

pub(super) async fn central_registry_users(central: &CentralStore) -> Result<Vec<User>> {
    let entities = central.load_registry_entities("users").await?;
    entities
        .into_iter()
        .map(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .collect()
}

pub(super) async fn central_registry_devices_for_tenant(
    central: &CentralStore,
    tenant: &str,
) -> Result<Vec<vault::Device>> {
    central
        .load_device_entity_revisions(tenant)
        .await?
        .into_iter()
        .map(|(_, bytes, _)| Ok(serde_json::from_slice(&bytes)?))
        .collect()
}

impl AccountServer {
    pub(super) fn reject_unshared_workflow(&self, reason: &'static str) -> Option<HttpError> {
        self.shared_store()
            .map(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, reason))
    }

    async fn ensure_refresh_owner(
        &self,
        owner: &mut RefreshOwner,
        imports: tokio::sync::MutexGuard<'_, ()>,
    ) -> Result<(), HttpError> {
        if owner.refresh_enabled && owner.rpc.is_some() {
            return Ok(());
        }
        // Shared-store token paths hold imports before RefreshOwner, matching import
        // workflows. File mode never takes this lock or launches on demand.
        if self.read_only
            || self.stopping.load(Ordering::Acquire)
            || self.ownership_unresolved.load(Ordering::Acquire)
            || !owner.available
            || owner.routing_refused
        {
            return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
        }
        let inventory = relogin::identity_inventory(&owner.state, &self.key, &owner.home);
        let proof = if let Some(central) = self.shared_store() {
            let identities = central
                .retained_identities()
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
            inventory.clear_for_shared_launch(
                owner,
                relogin::AdmissionKind::Restore,
                &imports,
                &identities,
            )
        } else {
            inventory.clear_for_launch(owner, relogin::AdmissionKind::Restore, &imports)
        }
        .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        spawn_owner(owner, &self.binary, proof)
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        // Admission and PID evidence are complete. Initialization is covered by
        // the account lease and owner mutex, not the replica-wide import lock.
        drop(imports);
        initialize_owner(owner)
            .await
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        owner.refresh_enabled = true;
        owner.available = true;
        Ok(())
    }

    pub(super) async fn record_user_central(
        &self,
        id: &str,
        email: &str,
    ) -> Result<UserEnrollment> {
        let central = self
            .central
            .as_ref()
            .context("central store is not configured")?;
        let rows = central.load_registry_entity_revisions("users").await?;
        if let Some((_, payload, revision)) = rows.iter().find(|(entity_id, _, _)| entity_id == id)
        {
            let mut user: User = serde_json::from_slice(payload)?;
            if !user.enabled {
                return Ok(UserEnrollment::Disabled);
            }
            user.email = email.to_owned();
            if !central
                .save_registry_entity_cas("users", id, &serde_json::to_vec(&user)?, Some(*revision))
                .await?
            {
                bail!("user changed concurrently; retry");
            }
            return Ok(UserEnrollment::Recorded);
        }
        let user = User {
            id: id.to_owned(),
            email: email.to_owned(),
            enabled: true,
            oidc_identity: None,
        };
        if !central
            .save_registry_entity_cas("users", id, &serde_json::to_vec(&user)?, None)
            .await?
        {
            bail!("user was enrolled concurrently; retry");
        }
        Ok(UserEnrollment::Recorded)
    }

    pub(super) async fn record_device_central(&self, device: &vault::Device) -> Result<()> {
        let central = self
            .central
            .as_ref()
            .context("central store is not configured")?;
        if !central
            .save_device_entity_cas(
                &device.tenant,
                &device.id,
                &serde_json::to_vec(device)?,
                None,
            )
            .await?
        {
            bail!("device was enrolled concurrently; retry");
        }
        Ok(())
    }

    pub(super) async fn sync_registry(&self) -> Result<()> {
        let local_users = users(&self.state)?;
        let local_devices = vault::devices(&self.state)?;
        let (users, devices) = if let Some(central) = self.central.as_ref() {
            (central_registry_users(central).await?, Vec::new())
        } else {
            (local_users, local_devices)
        };
        if let Some(registry) = self.registry.as_ref() {
            *registry
                .write()
                .map_err(|_| anyhow::anyhow!("registry lock poisoned"))? = RegistryState {
                users,
                // PostgreSQL device authorization is queried per request.
                // Keep no cross-tenant device snapshot in the in-memory registry.
                devices,
            };
        }
        Ok(())
    }

    async fn save_owner_record(&self, owner: &mut RefreshOwner) -> Result<()> {
        let Some(central) = self.central.as_ref() else {
            return Ok(());
        };
        central.save_account(&Self::owner_record(owner)?).await?;
        owner.persist_shared_revision(owner.vault.revision.max(1))?;
        Ok(())
    }

    fn owner_record(owner: &RefreshOwner) -> Result<CredentialRecord> {
        Ok(CredentialRecord {
            account_id: account_key(&owner.vault.user, &owner.vault.alias),
            user_id: Some(owner.vault.user.clone()),
            alias: owner.vault.alias.clone(),
            workspace: Some(vault::account(&owner.vault.auth)?),
            login: vault::token(&owner.vault.auth)
                .ok()
                .and_then(api::token_subject),
            vault: serde_json::to_value(&owner.vault)?,
            revision: owner.vault.revision.max(1),
        })
    }

    async fn ensure_owner_record(&self, owner: &mut RefreshOwner) -> Result<()> {
        let Some(central) = self.central.as_ref() else {
            return Ok(());
        };
        let account_id = account_key(&owner.vault.user, &owner.vault.alias);
        let record = match central.account_state(&account_id).await? {
            super::storage::AccountState::Active(record) => Some(record),
            super::storage::AccountState::Missing => None,
            super::storage::AccountState::Removed => {
                stop_removed_owner(owner).await?;
                return Err(super::storage::AccountRemoved.into());
            }
        };
        if let Some(record) = record {
            if central.is_shared() {
                reconcile_owner_from_central(self, owner, &account_id)
                    .await
                    .map_err(|error| {
                        if error.reason == "account_removed" {
                            anyhow::Error::new(super::storage::AccountRemoved)
                        } else {
                            anyhow::anyhow!("cannot reconcile shared account")
                        }
                    })?;
                return Ok(());
            }
            if record.revision > owner.vault.revision {
                let committed: Vault = serde_json::from_value(record.vault)?;
                vault::validate_auth(&committed.auth)?;
                vault::save(&owner.state, &owner.key, &committed)?;
                store::atomic_write(
                    &owner.home.join("auth.json"),
                    &serde_json::to_vec(&committed.auth)?,
                )?;
                owner.vault = committed;
                owner.vault.revision = record.revision;
                if let Some(rpc) = owner.rpc.as_mut() {
                    rpc.shutdown().await?;
                }
                owner.rpc = None;
                owner.refresh_enabled = false;
            }
            owner.persist_shared_revision(record.revision)?;
            return Ok(());
        }
        owner.vault.revision = owner.vault.revision.max(1);
        self.save_owner_record(owner).await
    }

    pub(super) fn record_failure(
        &self,
        reason: &'static str,
        stage: &'static str,
        status: StatusCode,
    ) {
        let mut failures = crate::lock_unpoisoned(&self.failures);
        let failure = failures.entry(reason).or_default();
        failure.count += 1;
        failure.last = chrono::Utc::now().timestamp();
        drop(failures);
        eprintln!(
            "{}",
            json!({"operation":"broker_request","stage":stage,"reason":reason,"status":status.as_u16()})
        );
    }
    fn on_demand_recovery(&self) -> bool {
        !self.background_recovery && self.shared_store().is_none()
    }

    pub fn error(&self, status: StatusCode, reason: &'static str) -> HttpError {
        self.record_failure(reason, "broker", status);
        HttpError {
            retry_after: None,
            status,
            reason,
            alias: None,
        }
    }
    pub async fn authorize(&self, headers: &HeaderMap) -> Result<vault::Device, HttpError> {
        let bearer = headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .ok_or_else(|| self.error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
        let (devices, users) =
            if let Some(central) = self.shared_store() {
                let hash = vault::digest(bearer.as_bytes());
                let Some(device) = central.authorized_device(&hash).await.map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
                })?
                else {
                    return Err(self.error(StatusCode::UNAUTHORIZED, "unauthorized"));
                };
                let enabled = central.enabled_user(&device.user).await.map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
                })?;
                if !enabled {
                    return Err(self.error(StatusCode::FORBIDDEN, "user_disabled"));
                }
                return Ok(device);
            } else {
                (
                    match self.registry.as_ref() {
                        Some(registry) => registry
                            .read()
                            .map_err(|_| {
                                self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
                            })?
                            .devices
                            .clone(),
                        None => vault::devices(&self.state).map_err(|_| {
                            self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
                        })?,
                    },
                    match self.registry.as_ref() {
                        Some(registry) => registry
                            .read()
                            .map_err(|_| {
                                self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
                            })?
                            .users
                            .clone(),
                        None => users(&self.state).map_err(|_| {
                            self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable")
                        })?,
                    },
                )
            };
        let hash = vault::digest(bearer.as_bytes());
        let device = devices
            .into_iter()
            .find(|d| d.token_hash == hash && !d.revoked && d.tenant == "sawmills")
            .ok_or_else(|| self.error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
        if !users.iter().any(|u| u.id == device.user && u.enabled) {
            return Err(self.error(StatusCode::FORBIDDEN, "user_disabled"));
        }
        Ok(device)
    }
    pub(super) async fn owner(
        &self,
        device: &vault::Device,
        alias: &str,
    ) -> Result<Arc<Mutex<RefreshOwner>>, HttpError> {
        self.owner_for_company_user(&device.user, alias).await
    }
    pub(super) async fn owner_for_company_user(
        &self,
        user: &str,
        alias: &str,
    ) -> Result<Arc<Mutex<RefreshOwner>>, HttpError> {
        self.resolve_alias(user, alias)
            .await?
            .map(|(_, refresh)| refresh)
            .ok_or_else(|| {
                if self.ownership_unresolved.load(Ordering::Acquire) {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed")
                } else {
                    super::rename::renamed_error(self, user, alias)
                        .unwrap_or_else(|| self.error(StatusCode::NOT_FOUND, "account_not_found"))
                }
            })
    }
    pub(super) async fn resolve_alias(
        &self,
        user: &str,
        alias: &str,
    ) -> Result<Option<(String, Arc<Mutex<RefreshOwner>>)>, HttpError> {
        let alias = normalize_alias(alias)
            .map_err(|_| self.error(StatusCode::BAD_REQUEST, "invalid_alias"))?;
        let entries = self.owners.read().await;
        let mut selected = None;
        // Retain the physical key for server accounts saved before normalization.
        // Ambiguous historical aliases require repair; never choose one silently.
        for (key, (identity, refresh)) in entries.iter() {
            if identity.user != user {
                continue;
            }
            if identity.alias.eq_ignore_ascii_case(alias) {
                if selected.is_some() {
                    return Err(self.error(StatusCode::CONFLICT, "ambiguous_alias"));
                }
                selected = Some((key.clone(), refresh.clone()));
            }
        }
        drop(entries);
        if let Some((id, owner)) = &selected
            && let Some(central) = self.shared_store()
        {
            let states = central
                .account_lifecycles(std::slice::from_ref(id))
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
            if matches!(states.get(id), Some(super::storage::AccountState::Removed)) {
                if let Ok(mut held) = owner.try_lock() {
                    stop_removed_owner(&mut held).await.map_err(|_| {
                        self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                    })?;
                }
                return Err(self.error(StatusCode::NOT_FOUND, "account_removed"));
            }
        }
        if selected.is_none()
            && let Some(central) = self.shared_store()
        {
            let record = central
                .account_by_alias_state(user, alias)
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
                .active()
                .map_err(|error| self.storage_admission_failure(error))?;
            if let Some(record) = record {
                let account_state = self
                    .state
                    .join("accounts")
                    .join(account_key(user, &record.alias));
                let account_vault: Vault = serde_json::from_value(record.vault).map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?;
                vault::validate_auth(&account_vault.auth).map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?;
                store::ensure_private_dir(&account_state).map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?;
                vault::save(&account_state, &self.key, &account_vault).map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?;
                let owner = Arc::new(Mutex::new(
                    prepare_owner(&account_state, &self.key, self.read_only).map_err(|_| {
                        self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                    })?,
                ));
                let key = account_key(user, &record.alias);
                let mut owners = self.owners.write().await;
                if let Some((_, existing)) = owners.get(&key) {
                    selected = Some((key, existing.clone()));
                } else {
                    owners.insert(
                        key.clone(),
                        (
                            AccountIndex {
                                user: user.to_owned(),
                                alias: record.alias.trim().to_owned(),
                            },
                            owner.clone(),
                        ),
                    );
                    selected = Some((key, owner));
                }
            }
        }
        Ok(selected)
    }
    fn owner_failure(&self, error: TokenFailure) -> HttpError {
        match error {
            TokenFailure::AccountMismatch => self.error(StatusCode::CONFLICT, "account_mismatch"),
            TokenFailure::RefreshDisabled => self.error(StatusCode::CONFLICT, "refresh_disabled"),
            TokenFailure::UnsupportedRouting => {
                self.error(StatusCode::CONFLICT, "unsupported_workspace_routing")
            }
            TokenFailure::Unavailable(_) | TokenFailure::Retryable(_) => {
                self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
            }
        }
    }
}

pub(super) async fn stop_removed_owner(owner: &mut RefreshOwner) -> Result<()> {
    owner_request::fence_background_owner(owner);
    owner.retryable_unavailable = false;
    if let Some(rpc) = owner.rpc.as_mut() {
        rpc.kill_and_reap().await?;
        owner.snapshot()?;
        owner.rpc = None;
    }
    previous_owner_exited(&owner.home)?;
    Ok(())
}

/// Refuse durable deletion without loading credentials or treating a query
/// failure as absence. The owner keeps its journal and process evidence.
async fn stop_if_removed(central: &CentralStore, owner: &mut RefreshOwner) -> Result<bool> {
    if !central.is_shared() {
        return Ok(false);
    }
    let id = account_key(&owner.vault.user, &owner.vault.alias);
    let states = central
        .account_lifecycles(std::slice::from_ref(&id))
        .await?;
    if matches!(states.get(&id), Some(super::storage::AccountState::Removed)) {
        stop_removed_owner(owner).await?;
        return Ok(true);
    }
    Ok(false)
}

async fn reconcile_owner_from_central(
    broker: &AccountServer,
    owner: &mut RefreshOwner,
    account_id: &str,
) -> Result<bool, HttpError> {
    let Some(central) = broker.shared_store() else {
        return Ok(false);
    };
    let record = match central
        .account_state(account_id)
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
    {
        super::storage::AccountState::Active(record) => record,
        super::storage::AccountState::Missing => return Ok(false),
        super::storage::AccountState::Removed => {
            stop_removed_owner(owner)
                .await
                .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
            return Err(broker.error(StatusCode::NOT_FOUND, "account_removed"));
        }
    };
    // Failed startup preparation has no trustworthy revision baseline. Keep
    // its retained evidence quarantined instead of repairing it through a token request.
    if owner.routing_refused && owner.shared_revision.is_none() {
        return Ok(false);
    }
    // Local snapshots can advance without publication. Renewal evidence must
    // be newer than the last shared revision, not the unpublished local one.
    let shared_revision = owner.shared_revision.unwrap_or(owner.vault.revision);
    let committed: vault::Vault = serde_json::from_value(record.vault)
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    vault::validate_auth(&committed.auth)
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    // A committed renewal is positive evidence that a prior local rejection is
    // obsolete, even if another replica has since advanced the credential revision.
    let renewed = central.is_shared()
        && committed.verified
        && !committed.import_rejected
        && record.revision > shared_revision
        && central
            .login_completed_after(account_id, shared_revision, record.revision)
            .await
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    if record.revision <= owner.vault.revision && !renewed {
        owner
            .persist_shared_revision(record.revision)
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        return Ok(false);
    }
    if central.is_shared() {
        let identities = central
            .retained_identities()
            .await
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        let agreement = (|| -> Result<()> {
            let identity = identities
                .get(account_id)
                .context("completed login identity missing")?;
            identity.validate(&owner.vault.auth)?;
            identity.validate(&committed.auth)?;
            if owner.home.try_exists()? {
                previous_owner_exited(&owner.home)?;
                identity.validate(&retained_auth(&owner.home)?)?;
            }
            Ok(())
        })();
        if agreement.is_err() {
            owner.available = false;
            owner.routing_refused = true;
            owner.shared_revision = None;
            return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
        }
    }
    // The old child may have cached the spent refresh token. Stop it before
    // replacing local vault/auth files so a shutdown failure cannot leave a
    // half-applied vault alongside a live child.
    if let Some(rpc) = owner.rpc.as_mut() {
        rpc.shutdown()
            .await
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
    }
    owner.rpc = None;
    owner.refresh_enabled = false;
    vault::save(&owner.state, &owner.key, &committed)
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    store::atomic_write(
        &owner.home.join("auth.json"),
        &serde_json::to_vec(&committed.auth)
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?,
    )
    .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    owner.vault = committed;
    owner.vault.revision = record.revision;
    // A retained settlement callback belongs to the preceding credential state.
    owner.recovery_generation = owner.recovery_generation.wrapping_add(1);
    if renewed {
        owner.verification_input = None;
        owner.available = true;
        owner.routing_refused = false;
        owner.retryable_unavailable = false;
        owner.retry_requires_billing = false;
        owner.retry_started = None;
        owner.retry_failures = 0;
    }
    owner
        .persist_shared_revision(record.revision)
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    Ok(true)
}

#[derive(Default)]
pub(super) struct Settlements {
    owners: StdMutex<Vec<Weak<Mutex<RefreshOwner>>>>,
    changed: Notify,
}

struct SettlementGuard {
    registry: Arc<Settlements>,
    owner: Weak<Mutex<RefreshOwner>>,
}

impl Settlements {
    fn mark(self: &Arc<Self>, owner: &Arc<Mutex<RefreshOwner>>) -> SettlementGuard {
        let owner = Arc::downgrade(owner);
        self.owners.lock_unpoisoned().push(owner.clone());
        self.changed.notify_waiters();
        SettlementGuard {
            registry: self.clone(),
            owner,
        }
    }

    async fn admit<T>(
        &self,
        owner: &Arc<Mutex<RefreshOwner>>,
        admission: impl Future<Output = T>,
    ) -> Result<T, ()> {
        let owner = Arc::downgrade(owner);
        tokio::pin!(admission);
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            if self
                .owners
                .lock_unpoisoned()
                .iter()
                .any(|entry| entry.ptr_eq(&owner))
            {
                return Err(());
            }
            tokio::select! {
                biased;
                _ = &mut changed => {},
                result = &mut admission => return Ok(result),
            }
        }
    }
}

impl Drop for SettlementGuard {
    fn drop(&mut self) {
        let mut owners = crate::lock_unpoisoned(&self.registry.owners);
        if let Some(index) = owners.iter().position(|owner| owner.ptr_eq(&self.owner)) {
            owners.remove(index);
        }
    }
}

impl AccountServer {
    /// A file-mode broker over prepared owners, for tests outside this module.
    #[cfg(test)]
    pub(super) fn testing(
        state: PathBuf,
        key: PathBuf,
        owners: Vec<(String, AccountIndex, RefreshOwner)>,
        catalog: catalog::Reader,
    ) -> Self {
        Self {
            state,
            key,
            binary: "unused".into(),
            read_only: true,
            ownership_unresolved: Arc::new(AtomicBool::new(false)),
            owners: Arc::new(RwLock::new(
                owners
                    .into_iter()
                    .map(|(key, index, owner)| (key, (index, Arc::new(Mutex::new(owner)))))
                    .collect(),
            )),
            imports: Arc::new(Mutex::new(())),
            sso: None,
            browser_sessions_available: true,
            browser_logins_enabled: false,
            browser_remove_enabled: false,
            browser_resets_enabled: false,
            activity: Arc::default(),
            reset_reader: super::resets::Reader::new().expect("reset reader"),
            catalog: Arc::new(catalog),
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
            holder_id: "test-holder".into(),
            login_holder: Arc::new(StdMutex::new("test-holder".into())),
            login_holder_live: Arc::new(AtomicBool::new(true)),
            registry: None,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn fenced_shared_login_replica_is_not_ready() {
        assert!(!super::shared_login_ready(true, Some(true), true, false));
        assert!(super::shared_login_ready(true, Some(true), true, true));
        assert!(super::shared_login_ready(true, None, false, false));
    }

    #[test]
    fn transient_holder_renewal_error_keeps_admission_live_within_lease_window() {
        let error = Err(anyhow::Error::msg("database unavailable"));

        assert!(!super::holder_renewal_lost(
            &error,
            std::time::Duration::from_secs(19),
        ));
        assert!(super::holder_renewal_lost(
            &error,
            std::time::Duration::from_secs(20),
        ));
        assert!(super::holder_renewal_lost(
            &Ok(false),
            std::time::Duration::ZERO,
        ));
        assert!(!super::holder_renewal_lost(
            &Ok(true),
            std::time::Duration::ZERO,
        ));
    }

    #[test]
    fn holder_id_changes_for_each_boot() {
        assert_ne!(super::instance_holder_id(), super::instance_holder_id());
    }

    #[test]
    fn interrupted_registry_setup_keeps_the_completion_marker_absent_and_can_retry() {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let key = root.path().join("key");
        std::fs::create_dir_all(state.join("devices.json")).unwrap();
        assert!(super::setup(&state, &key).is_err());
        assert!(!state.join("users.json").exists());
        let original_key = std::fs::read(&key).unwrap();
        std::fs::remove_dir(state.join("devices.json")).unwrap();
        super::setup(&state, &key).unwrap();
        assert_eq!(std::fs::read(&key).unwrap(), original_key);
        assert!(super::users(&state).unwrap().is_empty());
        assert!(crate::central::vault::devices(&state).unwrap().is_empty());
    }

    use super::*;
    #[tokio::test]
    async fn catalog_discovery_cannot_take_an_import_before_owner_initialization() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let key = root.path().join("key");
        setup(&state, &key).unwrap();
        record_user(&state, "test-user", "synthetic@sawmills.ai").unwrap();
        let credential = root.path().join("device");
        crate::central::register(&state, "device", "sawmills", "test-user", &credential).unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(
            "authorization",
            format!(
                "Bearer {}",
                std::fs::read_to_string(credential).unwrap().trim()
            )
            .parse()
            .unwrap(),
        );
        let mode = root.path().join("mode");
        let counter = root.path().join("counter");
        store::atomic_write(&mode, b"").unwrap();
        store::atomic_write(&counter, b"0").unwrap();
        let binary = root.path().join("synthetic-codex");
        let quoted = |p: &Path| format!("'{}'", p.to_str().unwrap().replace('\'', "'\"'\"'"));
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        store::atomic_write(&binary,format!("#!/bin/sh\nexport CENTRAL_TEST_MODE_FILE={}\nexport CENTRAL_TEST_REFRESH_COUNTER={}\nexec {} \"$@\"\n",quoted(&mode),quoted(&counter),quoted(&fixture)).as_bytes()).unwrap();
        std::fs::set_permissions(&binary, std::fs::Permissions::from_mode(0o700)).unwrap();
        let central =
            CentralStore::from_mode(crate::central::storage::StoreMode::File, &state, &key)
                .await
                .unwrap();
        central.migrate().await.unwrap();
        let broker = AccountServer {
            state,
            key,
            binary,
            read_only: false,
            ownership_unresolved: Arc::new(AtomicBool::new(false)),
            owners: Arc::new(RwLock::new(BTreeMap::new())),
            imports: Arc::new(Mutex::new(())),
            sso: None,
            browser_sessions_available: true,
            browser_logins_enabled: false,
            browser_remove_enabled: false,
            browser_resets_enabled: false,
            activity: Arc::default(),
            reset_reader: crate::central::resets::Reader::new().unwrap(),
            catalog: Arc::new(catalog::Reader::new().unwrap()),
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
            central: Some(central),
            holder_id: "test-holder".into(),
            login_holder: Arc::new(StdMutex::new("test-holder".into())),
            login_holder_live: Arc::new(AtomicBool::new(true)),
            registry: None,
        };
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let claims = json!({"sub":"synthetic-login","iat":2000000000_u64,"exp":4102444800_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-seat","chatgpt_plan_type":"pro"}});
        let auth = json!({"tokens":{"access_token":format!("header.{}.",URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())),"refresh_token":"synthetic-refresh","account_id":"synthetic-seat"}});
        let mut imported = Box::pin(broker.import_account(
            broker.work.clone().acquire_owned().await.unwrap(),
            "test-user",
            Import {
                alias: "personal".into(),
                label: None,
                auth,
            },
        ));
        // Force scheduler preemption at publication's last lock boundary. A catalog
        // task has a fresh cooperative budget and can run before import resumes.
        tokio::task::yield_now().await;
        for _ in 0..125 {
            tokio::task::consume_budget().await;
        }
        assert!(futures::poll!(&mut imported).is_pending());
        let catalog_broker = broker.clone();
        let catalog = tokio::spawn(async move { accounts(State(catalog_broker), headers).await })
            .await
            .unwrap();
        assert!(catalog.is_ok());
        let result = imported.await;
        assert!(
            result.is_ok(),
            "catalog discovery invalidated an initializing import"
        );
        assert!(result.unwrap_or_else(|_| unreachable!()).available);
        for (_, owner) in broker.owners.read().await.values() {
            if let Some(rpc) = owner.lock().await.rpc.as_mut() {
                rpc.shutdown().await.unwrap();
            }
        }
    }

    pub(super) fn recovery_auth(generation: Option<i64>, refresh: &str) -> Value {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let claims = serde_json::json!({"sub":"synthetic-login", "iat":generation, "https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-seat"}});
        serde_json::json!({"tokens":{"access_token":format!("header.{}.",URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())),"refresh_token":refresh,"account_id":"synthetic-seat"}})
    }
    fn recovery_fixture(saved: Value, journal: Value) -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let key = root.path().join("key");
        vault::create_secret(&key, &[7; 32]).unwrap();
        vault::save(
            root.path(),
            &key,
            &vault::Vault {
                last_rotation_ms: None,
                alias: "test".into(),
                tenant: "test".into(),
                user: "user".into(),
                auth: saved,
                label: None,
                verified: true,
                import_rejected: false,
                revision: 0,
            },
        )
        .unwrap();
        store::atomic_write(
            &root.path().join("runtime/auth.json"),
            &serde_json::to_vec(&journal).unwrap(),
        )
        .unwrap();
        (root, key)
    }
    #[test]
    fn recovery_preserves_the_newer_vault_and_reseeds_the_dead_journal() {
        let newer = recovery_auth(Some(2), "new-refresh");
        let (root, key) = recovery_fixture(newer.clone(), recovery_auth(Some(1), "old-refresh"));
        let owner = prepare_owner(root.path(), &key, true).unwrap();
        assert_eq!(owner.vault.auth, newer);
        assert_eq!(vault::load(root.path(), &key).unwrap().auth, newer);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &vault::private_read(&root.path().join("runtime/auth.json")).unwrap()
            )
            .unwrap(),
            newer
        );
    }
    #[test]
    fn recovery_refuses_unordered_credentials_without_overwriting_either_copy() {
        let saved = recovery_auth(None, "saved-refresh");
        let journal = recovery_auth(None, "journal-refresh");
        let (root, key) = recovery_fixture(saved.clone(), journal.clone());
        assert!(prepare_owner(root.path(), &key, true).is_err());
        assert_eq!(vault::load(root.path(), &key).unwrap().auth, saved);
        assert_eq!(
            serde_json::from_slice::<Value>(
                &vault::private_read(&root.path().join("runtime/auth.json")).unwrap()
            )
            .unwrap(),
            journal
        );
    }
    #[tokio::test]
    async fn a_definite_spawn_failure_allows_retry_without_relaxing_unknown_process_fences() {
        let auth = recovery_auth(Some(1), "refresh");
        let (root, key) = recovery_fixture(auth.clone(), auth);
        store::atomic_write(&root.path().join("runtime/spawn-failed"), b"not-started").unwrap();
        let mut owner = prepare_owner(root.path(), &key, true).unwrap();
        let lock = Mutex::new(());
        let guard = lock.lock().await;
        let proof = relogin::identity_inventory(&owner.state, &key, &owner.home)
            .clear_for_launch(&owner, relogin::AdmissionKind::Restore, &guard)
            .unwrap();
        assert!(
            launch_owner(&mut owner, &root.path().join("missing-codex"), proof)
                .await
                .is_err()
        );
        assert!(owner.rpc.is_none());
        assert!(previous_owner_exited(&owner.home).is_ok());
        assert!(prepare_owner(root.path(), &key, false).is_ok());
    }
    #[tokio::test]
    async fn replacement_launch_invalidates_the_previous_process_record_before_spawn() {
        let auth = recovery_auth(Some(1), "refresh");
        let (root, key) = recovery_fixture(auth.clone(), auth);
        let home = root.path().join("runtime");
        store::atomic_write(
            &home.join("pid"),
            &serde_json::to_vec(
                &serde_json::json!({"pid":std::process::id(),"incarnation":"dead-incarnation"}),
            )
            .unwrap(),
        )
        .unwrap();
        let mut owner = prepare_owner(root.path(), &key, false).unwrap();
        let lock = Mutex::new(());
        let guard = lock.lock().await;
        let proof = relogin::identity_inventory(&owner.state, &key, &owner.home)
            .clear_for_launch(&owner, relogin::AdmissionKind::Restore, &guard)
            .unwrap();
        assert!(
            launch_owner(&mut owner, &root.path().join("missing-codex"), proof)
                .await
                .is_err()
        );
        assert!(!home.join("pid").exists());
        assert!(previous_owner_exited(&home).is_ok());
    }
    #[tokio::test]
    async fn launch_clearance_rejects_changed_journal_before_invalidating_exit_evidence() {
        let auth = recovery_auth(Some(1), "refresh");
        let (root, key) = recovery_fixture(auth.clone(), auth);
        store::atomic_write(&root.path().join("runtime/spawn-failed"), b"not-started").unwrap();
        let mut refresh = prepare_owner(root.path(), &key, true).unwrap();
        let lock = Mutex::new(());
        let guard = lock.lock().await;
        let proof = relogin::identity_inventory(&refresh.state, &key, &refresh.home)
            .clear_for_launch(&refresh, relogin::AdmissionKind::Restore, &guard)
            .unwrap();
        let changed = recovery_auth(Some(2), "unexpected-refresh");
        store::atomic_write(
            &refresh.home.join("auth.json"),
            &serde_json::to_vec(&changed).unwrap(),
        )
        .unwrap();
        let error = launch_owner(&mut refresh, &root.path().join("missing-codex"), proof)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("journal changed"));
        assert!(refresh.rpc.is_none());
        assert!(previous_owner_exited(&refresh.home).is_ok());
    }

    #[test]
    fn surviving_process_identity_blocks_recovery_even_without_an_rpc_handle() {
        let root = tempfile::tempdir().unwrap();
        let process = super::super::process::Process::capture(std::process::id()).unwrap();
        store::atomic_write(
            &root.path().join("pid"),
            &serde_json::to_vec(&process).unwrap(),
        )
        .unwrap();
        assert!(previous_owner_exited(root.path()).is_err());
    }
    #[test]
    fn missing_process_identity_blocks_recovery_of_an_existing_journal() {
        let root = tempfile::tempdir().unwrap();
        store::atomic_write(&root.path().join("auth.json"), b"{}").unwrap();
        assert!(previous_owner_exited(root.path()).is_err());
    }
}

#[cfg(test)]
#[path = "reset_tests.rs"]
mod reset_tests;

#[cfg(test)]
mod catalog_tests;
