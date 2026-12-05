//! HTTP handlers, account catalog queries, device management, and `/metrics`
//! for the managed account server.

use super::*;

/// How the fast path sees this replica's own owner.
pub(super) enum LocalOwner<'a> {
    /// Probe it without waiting; a busy owner hides its fence, so it misses.
    Probe(&'a Arc<Mutex<RefreshOwner>>),
    /// The caller holds the owner lock; the read still checks its local fence.
    Locked(&'a RefreshOwner),
}

/// Serve a committed token from PostgreSQL without the lease or a child. The
/// row must carry the expected user and alias, and no fence may cover it.
pub(super) async fn fast_token(
    broker: &AccountServer,
    local: LocalOwner<'_>,
    account_id: &str,
    user: &str,
    alias: &str,
    request: &TokenRequest,
    policy: fast_path::Policy,
) -> Result<(TokenResponse, String), fast_path::Miss> {
    use fast_path::Miss;
    let central = broker.central.as_ref().ok_or(Miss::Disabled)?;
    let read = match central.fast_token_read(account_id).await {
        Ok(super::super::storage::AccountState::Active(read)) => read,
        Ok(super::super::storage::AccountState::Removed) => return Err(Miss::Removed),
        Ok(super::super::storage::AccountState::Missing) => return Err(Miss::Identity),
        Err(_) => return Err(Miss::ReadFailed),
    };
    if read.fenced {
        return Err(Miss::Fenced);
    }
    if read.user_id.as_deref() != Some(user) || !read.alias.trim().eq_ignore_ascii_case(alias) {
        return Err(Miss::Identity);
    }
    let vault: Vault = serde_json::from_value(read.vault).map_err(|_| Miss::Identity)?;
    if !vault.verified {
        return Err(Miss::Fenced);
    }
    if let Some(requested) = request.account_id.as_deref()
        && vault::account(&vault.auth).ok().as_deref() != Some(requested)
    {
        return Err(Miss::Identity);
    }
    let fenced = match local {
        LocalOwner::Probe(owner) => owner
            .try_lock()
            .map(|owner| !owner.available || owner.routing_refused)
            .map_err(|_| Miss::Busy)?,
        LocalOwner::Locked(owner) => !owner.available || owner.routing_refused,
    };
    if fenced {
        return Err(Miss::Fenced);
    }
    let token = fast_path::decide(
        &fast_path::Candidate {
            database: &read.database,
            auth: &vault.auth,
            account_revision: read.revision,
            label: vault.label.clone(),
            now: read.now,
            evidence: read.evidence.as_ref(),
        },
        request,
        policy,
    )?;
    Ok((token, read.alias))
}

/// `need_all_windows`: a borrowed token's placement checks need the
/// all-window maximum, which native usage cannot give.
pub(super) async fn refresh_legacy_usage(
    broker: &AccountServer,
    token: &mut TokenResponse,
    need_all_windows: bool,
) {
    let Some(usage) = token.statusline_usage.as_ref() else {
        return;
    };
    if usage.allowed.is_some()
        && usage.limit_reached.is_some()
        && (!need_all_windows || usage.max_used_percent.is_some())
    {
        return;
    }
    let authoritative = match broker
        .catalog
        .fetch_direct(&token.access_token, &token.chatgpt_account_id)
        .await
    {
        Ok(usage) => usage,
        Err(reason) => {
            eprintln!("central token usage refresh failed reason={reason}");
            return;
        }
    };
    token.billing_class = Some(super::super::owner::usage_billing_class(&authoritative));
    token.chatgpt_plan_type = authoritative
        .plan_type
        .clone()
        .or(token.chatgpt_plan_type.take());
    token.statusline_usage = Some(crate::statusline::Usage::from_usage(&authoritative));
}

pub(super) async fn accounts(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
) -> Result<Response, HttpError> {
    let device = broker.authorize(&headers).await?;
    let result = account_catalog(&broker, &device.user, catalog::Freshness::Cached).await?;
    broker.authorize(&headers).await?;
    Ok(([("cache-control", "no-store")], Json(result)).into_response())
}

pub(super) fn catalog_needs_reconcile(
    owner: &RefreshOwner,
    committed_revision: Option<i64>,
    read_only: bool,
    stopping: bool,
) -> bool {
    let Some(committed_revision) = committed_revision else {
        return false;
    };
    if read_only || stopping || owner.rpc.is_some() {
        return false;
    }
    if owner.routing_refused && owner.shared_revision.is_none() {
        return false;
    }
    let local_shared = owner.shared_revision.unwrap_or(owner.vault.revision);
    committed_revision > owner.vault.revision || committed_revision > local_shared
}

type CatalogEntrySource = (
    String,
    Arc<Mutex<RefreshOwner>>,
    Option<(super::super::loans::Grant, Option<&'static str>)>,
);

async fn hydrate_user_aliases(broker: &AccountServer, user: &str) -> Result<(), HttpError> {
    let Some(central) = broker.shared_store() else {
        return Ok(());
    };
    let aliases = central
        .list_account_aliases(user)
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    // Warm, unique owners are checked by the batch below. Keep resolution
    // for hydration and ambiguous historical aliases without one authority
    // round trip per cached account.
    let mut cached = BTreeMap::<String, usize>::new();
    for (identity, _) in broker.owners.read().await.values() {
        if identity.user == user {
            *cached
                .entry(identity.alias.to_ascii_lowercase())
                .or_default() += 1;
        }
    }
    for alias in aliases {
        let normalized = normalize_alias(&alias)
            .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_alias"))?;
        if cached.get(&normalized.to_ascii_lowercase()).copied() == Some(1) {
            continue;
        }
        match broker.resolve_alias(user, &alias).await {
            // Removal can commit after the alias-list snapshot. Omit only
            // that account; database failures must still fail the listing.
            Err(error) if error.reason == "account_removed" => {}
            result => {
                let _ = result?;
            }
        }
    }
    Ok(())
}

async fn filter_active_catalog_owners(
    broker: &AccountServer,
    owners: Vec<CatalogEntrySource>,
) -> Result<(Vec<CatalogEntrySource>, BTreeMap<String, i64>), HttpError> {
    let mut shared_revisions = BTreeMap::<String, i64>::new();
    let Some(central) = broker.shared_store() else {
        return Ok((owners, shared_revisions));
    };
    let ids = owners
        .iter()
        .map(|(id, _, _)| id.clone())
        .collect::<Vec<_>>();
    let states = central
        .account_lifecycles(&ids)
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    let mut active = Vec::with_capacity(owners.len());
    for entry in owners {
        match states.get(&entry.0) {
            Some(super::super::storage::AccountState::Removed) => {
                if let Ok(mut held) = entry.1.try_lock()
                    && stop_removed_owner(&mut held).await.is_err()
                {
                    // Keep the evidence and retry stopping on later requests,
                    // but never hide unrelated accounts behind this failure.
                    broker.record_failure(
                        "catalog_owner_unavailable",
                        "catalog_removed_stop",
                        StatusCode::SERVICE_UNAVAILABLE,
                    );
                }
            }
            Some(super::super::storage::AccountState::Active(revision)) => {
                if central.is_shared() {
                    shared_revisions.insert(entry.0.clone(), *revision);
                }
                active.push(entry);
            }
            Some(super::super::storage::AccountState::Missing) | None => {
                active.push(entry);
            }
        }
    }
    Ok((active, shared_revisions))
}

async fn build_catalog_entry(
    broker: AccountServer,
    user: String,
    key: String,
    owner: Arc<Mutex<RefreshOwner>>,
    loan: Option<(super::super::loans::Grant, Option<&'static str>)>,
    shared_revision: Option<i64>,
    freshness: catalog::Freshness,
) -> Option<Account> {
    // Reconcile committed shared credentials when another replica has
    // advanced this account's revision (for example after login renewal
    // or token rotation). Listing still never spawns a refresh owner,
    // acquires a refresh lease, or contacts OpenAI's token endpoint.
    let (mut summary, revision, access, seed, account, reconcile_failed) = {
        let mut owner = owner.lock().await;
        let mut reconcile_error = None;
        if catalog_needs_reconcile(
            &owner,
            shared_revision,
            broker.read_only,
            broker.stopping.load(Ordering::Acquire),
        ) && (!owner.home.try_exists().unwrap_or(true)
            || previous_owner_exited(&owner.home).is_ok())
        {
            match reconcile_owner_from_central(&broker, &mut owner, &key).await {
                Ok(_) => {}
                Err(error) if error.reason == "account_removed" => return None,
                Err(error) => {
                    broker.record_failure(error.reason, "catalog_reconcile", error.status);
                    reconcile_error = Some(error.reason);
                }
            }
        }
        let revision = vault::digest(owner.vault.auth.to_string().as_bytes());
        let seed = owner
            .limits_observed
            .as_ref()
            .filter(|(_, observed)| observed == &revision)
            .and_then(|(at, _)| {
                Some((
                    super::super::owner::usage(owner.limits.as_ref()?).ok()?,
                    *at,
                ))
            });
        let mut summary = account_summary(&owner);
        if let Some(reason) = reconcile_error {
            summary.available = false;
            summary.usage_stale = true;
            summary.usage_error = Some(reason.into());
            summary.usage_age_seconds = None;
            summary.statusline_usage = None;
            summary.primary_used = None;
            summary.secondary_used = None;
            summary.primary_window_seconds = None;
            summary.secondary_window_seconds = None;
            summary.primary_resets_at = None;
            summary.resets_at = None;
            summary.usage_score = None;
            summary.billing_class = api::BillingClass::Unknown;
            summary.credits = None;
        }
        (
            summary,
            revision,
            vault::token(&owner.vault.auth).ok().map(str::to_owned),
            seed,
            account_key(&owner.vault.user, &owner.vault.alias),
            reconcile_error.is_some(),
        )
    };
    if !reconcile_failed {
        let failure = broker
            .catalog
            .read(
                &key,
                &revision,
                access.as_deref(),
                seed,
                &mut summary,
                freshness,
            )
            .await;
        if let Some(reason) = failure {
            broker.record_failure(reason, "catalog_usage", StatusCode::SERVICE_UNAVAILABLE);
        }
        // Renewal or a token request may have changed the credential while
        // the independent usage request was in flight. Do not publish its evidence.
        let current = owner.lock().await;
        summary.available = current.selectable();
        if vault::digest(current.vault.auth.to_string().as_bytes()) != revision {
            summary.usage_stale = true;
            summary.usage_error = Some("credentials_changed".into());
        }
        if summary.usage_stale {
            summary.statusline_usage = None;
            summary.billing_class = api::BillingClass::Unknown;
            summary.credits = None;
            summary.usage_score = None;
        }
        drop(current);
    }
    summary.live_sessions = Some(broker.activity.live_sessions(&account, 10 * 60));
    if let Some(central) = broker.shared_store() {
        match central
            .live_session_count(&key, std::time::Duration::from_secs(10 * 60))
            .await
        {
            Ok(count) => {
                summary.live_sessions = Some(count);
            }
            Err(error) => {
                broker.record_failure(
                    "live_session_failed",
                    "live_session",
                    StatusCode::SERVICE_UNAVAILABLE,
                );
                eprintln!("central live session count: {error:#}");
                summary.live_sessions = None;
            }
        }
    }
    if let Some((grant, paused)) = loan {
        // A native seed has no all-window maximum, which borrowed
        // placement needs; fetch complete usage for this entry only.
        if !summary.usage_stale
            && summary
                .statusline_usage
                .as_ref()
                .is_some_and(|usage| usage.max_used_percent.is_none())
            && let Some(access) = access.as_deref()
            && let Some(snapshot) = broker
                .complete_usage(&key, access, &summary.account_id)
                .await
        {
            summary.statusline_usage = Some(snapshot);
        }
        summary.alias = grant.reference;
        summary.user_id = user;
        if paused.is_some() {
            summary.available = false;
        }
        summary.loan = Some(LoanInfo {
            id: grant.id,
            lender_email: grant.lender_email,
            ends_at: grant.ends_at,
            paused: paused.map(str::to_owned),
        });
    }
    Some(summary)
}

pub(in super::super) async fn account_catalog(
    broker: &AccountServer,
    user: &str,
    freshness: catalog::Freshness,
) -> Result<Vec<Account>, HttpError> {
    hydrate_user_aliases(broker, user).await?;
    let mut owners: Vec<CatalogEntrySource> = broker
        .owners
        .read()
        .await
        .iter()
        .filter(|(_, (identity, _))| identity.user == user)
        .map(|(key, (_, owner))| (key.clone(), owner.clone(), None))
        .collect();
    // A loan-store fault hides borrowed entries only; owned accounts stay
    // listed. The failure is already counted, and token issue stays strict.
    match broker.borrowed_catalog(user).await {
        Ok(borrowed) => owners.extend(
            borrowed
                .into_iter()
                .map(|entry| (entry.key, entry.owner, Some((entry.grant, entry.paused)))),
        ),
        Err(error) => eprintln!(
            "{}",
            json!({"operation":"account_catalog","stage":"borrowed","error":error.reason})
        ),
    }
    // Borrowed entries count too: a borrower with no owned account can still
    // list a healthy loan while an unrelated account awaits recovery.
    let (owners, shared_revisions) = filter_active_catalog_owners(broker, owners).await?;
    if owners.is_empty() && broker.ownership_unresolved.load(Ordering::Acquire) {
        return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"));
    }
    let user = user.to_owned();
    let tasks = owners.into_iter().map(|(key, owner, loan)| {
        // Borrowed accounts have no reset action on this dashboard. Keep their
        // ordinary cache policy instead of requiring reset applicability.
        let freshness =
            if loan.is_some() && matches!(freshness, catalog::Freshness::ResetApplicability) {
                catalog::Freshness::Cached
            } else {
                freshness
            };
        let shared_revision = shared_revisions.get(&key).copied();
        tokio::spawn(build_catalog_entry(
            broker.clone(),
            user.clone(),
            key,
            owner,
            loan,
            shared_revision,
            freshness,
        ))
    });
    let mut result = Vec::new();
    for task in futures::future::join_all(tasks).await {
        if let Some(summary) =
            task.map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "catalog_task_failed"))?
        {
            result.push(summary);
        }
    }
    result.sort_by(|a, b| a.alias.cmp(&b.alias));
    Ok(result)
}

async fn me(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
) -> Result<Json<Value>, HttpError> {
    let device = broker.authorize(&headers).await?;
    Ok(Json(json!({"id":device.user})))
}

async fn devices(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
) -> Result<Json<Value>, HttpError> {
    let current = broker.authorize(&headers).await?;
    let devices = if let Some(central) = broker.shared_store() {
        central_registry_devices_for_tenant(central, &current.tenant)
            .await
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable"))?
    } else {
        vault::devices(&broker.state)
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable"))?
    };
    Ok(Json(json!(
        devices
            .into_iter()
            .filter(|d| d.user == current.user)
            .map(|d| json!({"id":d.id,"revoked":d.revoked}))
            .collect::<Vec<_>>()
    )))
}

#[derive(Deserialize, Serialize)]
pub(in super::super) struct RevokeDevice {
    pub id: String,
}

async fn revoke_device(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
    Json(input): Json<RevokeDevice>,
) -> Result<StatusCode, HttpError> {
    let current = broker.authorize(&headers).await?;
    match revoke_machine(&broker, &current.tenant, &current.user, &input.id, None)
        .await
        .map_err(|error| broker.error(error.status, error.reason))?
    {
        RevokeOutcome::NotFound => {
            return Err(broker.error(StatusCode::NOT_FOUND, "device_not_found"));
        }
        RevokeOutcome::RegistryChanged => {
            return Err(broker.error(StatusCode::CONFLICT, "registry_changed"));
        }
        RevokeOutcome::Revoked | RevokeOutcome::AlreadyRevoked => {}
    }
    broker
        .sync_registry()
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    Ok(StatusCode::NO_CONTENT)
}

pub(in super::super) use super::super::storage::MachineRevoke as RevokeOutcome;

/// Both browser and machine callers use the same scoped CAS and limiter retirement.
/// Errors are recorded by the caller so each attempt counts once under its own reasons.
pub(in super::super) async fn revoke_machine(
    broker: &AccountServer,
    tenant: &str,
    user: &str,
    id: &str,
    audit: Option<super::super::storage::DashboardAudit<'_>>,
) -> Result<RevokeOutcome, HttpError> {
    let error = |status, reason| HttpError {
        retry_after: None,
        status,
        reason,
        alias: None,
    };
    if let Some(central) = broker.shared_store() {
        return central
            .revoke_machine(tenant, user, id, audit)
            .await
            .map_err(|cause| {
                if audit.is_some() {
                    log_dashboard_failure("revoke_transaction", &cause);
                }
                error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
            });
    }
    let _lock = vault::registry_lock(&broker.state, "devices.lock")
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "registry_busy"))?;
    let mut devices = vault::devices(&broker.state)
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable"))?;
    let device = devices
        .iter_mut()
        .find(|d| d.id == id && d.user == user && d.tenant == tenant)
        .ok_or_else(|| error(StatusCode::NOT_FOUND, "device_not_found"))?;
    let outcome = if device.revoked {
        RevokeOutcome::AlreadyRevoked
    } else {
        RevokeOutcome::Revoked
    };
    device.revoked = true;
    vault::save_devices(&broker.state, &devices)
        .map_err(|_| error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    Ok(outcome)
}

/// Keep database diagnostics actionable without provider messages or SQL parameters.
pub(in super::super) fn log_dashboard_failure(stage: &'static str, error: &anyhow::Error) {
    let mut class = "other";
    let mut sqlstate = None;
    for cause in error.chain() {
        if let Some(database) = cause.downcast_ref::<tokio_postgres::Error>() {
            class = if database.as_db_error().is_some() {
                "database"
            } else {
                "connection"
            };
            sqlstate = database.code().map(|code| code.code());
            break;
        }
        if cause.is::<tokio::time::error::Elapsed>() {
            class = "timeout";
        }
    }
    eprintln!(
        "{}",
        json!({"operation":"dashboard_failure","stage":stage,"failure_class":class,"sqlstate":sqlstate})
    );
}

async fn metrics(State(broker): State<AccountServer>) -> Result<Response, HttpError> {
    let mut output: String = broker
        .failures
        .lock_unpoisoned()
        .iter()
        .map(|(reason, count)| {
            format!(
                "codexctl_central_failed_requests_total{{reason=\"{reason}\"}} {}\ncodexctl_central_last_failure_timestamp_seconds{{reason=\"{reason}\"}} {}\n",
                count.count, count.last
            )
        })
        .collect();
    output.push_str(&super::super::storage::identity::admission_metrics());
    output.push_str(&fast_path::metrics());
    output.push_str(&super::super::owner_refresh::metrics());
    output.push_str(&super::super::refresh_control::metrics());
    output.push_str(&broker.outcomes.metrics("codexctl_central"));
    output.push_str(&format!(
        "codexctl_central_ownership_unresolved{{reason=\"recovery_failed\"}} {}\n",
        u8::from(broker.ownership_unresolved.load(Ordering::Acquire))
    ));
    let relay_metrics = broker.relay_metrics.lock_unpoisoned();
    output.push_str("# TYPE codexctl_central_relay_capacity_events_total counter\n");
    for (key, count) in &relay_metrics.accepted {
        output.push_str(&format!(
            "codexctl_central_relay_capacity_events_total{{account_class=\"{}\",kind=\"{}\",model=\"{}\",outcome=\"{}\"}} {}\n",
            key.account_class, key.kind, key.model, key.outcome, count
        ));
    }
    output.push_str("# TYPE codexctl_central_relay_capacity_event_timestamp_seconds gauge\n");
    for (key, timestamp) in &relay_metrics.event_timestamps {
        output.push_str(&format!(
            "codexctl_central_relay_capacity_event_timestamp_seconds{{account_class=\"{}\",kind=\"{}\",model=\"{}\",outcome=\"{}\"}} {}\n",
            key.account_class, key.kind, key.model, key.outcome, timestamp
        ));
    }
    output.push_str("# TYPE codexctl_central_relay_events_rejected_total counter\n");
    for (reason, count) in &relay_metrics.rejected {
        output.push_str(&format!(
            "codexctl_central_relay_events_rejected_total{{reason=\"{reason}\"}} {count}\n"
        ));
    }
    Ok((
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        output,
    )
        .into_response())
}

async fn relay_capacity_event(
    State(broker): State<AccountServer>,
    request: Request,
) -> Result<StatusCode, HttpError> {
    let device = broker.authorize(request.headers()).await?;
    let body = axum::body::to_bytes(request.into_body(), 1024 * 1024)
        .await
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_relay_event"))?;
    let event = serde_json::from_slice::<RelayEvent>(&body)
        .ok()
        .and_then(RelayEvent::validate);
    let Some(event) = event else {
        broker.relay_reject("invalid_label");
        return Err(broker.error(StatusCode::BAD_REQUEST, "invalid_relay_event"));
    };
    if !broker.relay_accept(&device, event).await? {
        broker.relay_reject("rate_limited");
        return Err(broker.error(StatusCode::TOO_MANY_REQUESTS, "relay_event_rate_limited"));
    }
    Ok(StatusCode::NO_CONTENT)
}

pub(super) async fn observe(
    State(broker): State<AccountServer>,
    request: Request,
    next: Next,
) -> Response {
    let response = next.run(request).await;
    if (response.status().is_client_error() || response.status().is_server_error())
        && response.extensions().get::<FailureReason>().is_none()
    {
        broker.record_failure("http_rejected", "http", response.status());
    }
    response
}

async fn ready(State(broker): State<AccountServer>) -> Response {
    let local = users(&broker.state).is_ok() && vault::devices(&broker.state).is_ok();
    let reachable = match broker.central.as_ref() {
        Some(store) => Some(store.reachable().await),
        None => None,
    };
    let healthy = shared_login_ready(
        local,
        reachable,
        broker.central.is_some(),
        broker.login_holder_live.load(Ordering::Acquire),
    );
    let status = if healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let mode = broker
        .central
        .as_ref()
        .map_or_else(|| "file".to_owned(), |store| store.mode().to_string());
    (
        status,
        Json(json!({
            "ready": healthy,
            "storeMode": mode,
            "databaseReachable": reachable,
        })),
    )
        .into_response()
}

pub(in super::super) fn readiness(broker: &AccountServer) -> StatusCode {
    let local = users(&broker.state).is_ok() && vault::devices(&broker.state).is_ok();
    if !shared_login_ready(
        local,
        None,
        broker.central.is_some(),
        broker.login_holder_live.load(Ordering::Acquire),
    ) {
        StatusCode::SERVICE_UNAVAILABLE
    } else {
        StatusCode::OK
    }
}

/// The machine-facing API. The dashboard and enrollment routes are added by `serve`.
pub(in super::super) fn api_routes() -> Router<AccountServer> {
    Router::new()
        .route("/v1/token", post(token))
        .route("/v1/accounts", get(accounts).post(super::import::import))
        .route("/v1/accounts/rename", post(super::super::rename::rename))
        .route(
            "/v1/accounts/renamed",
            get(super::super::rename::renamed_aliases),
        )
        .merge(super::super::resets::routes())
        .merge(super::super::loans::http::routes())
        .route("/v1/me", get(me))
        .route("/v1/devices", get(devices))
        .route("/v1/devices/revoke", post(revoke_device))
        .route("/v1/relogin/start", post(relogin::start))
        .route("/v1/relogin/status", post(relogin::status))
        .route("/v1/relogin/cancel", post(relogin::cancel))
        .route("/v1/accounts/login/start", post(relogin::add::start))
        .route("/v1/accounts/login/status", post(relogin::add::status))
        .route("/v1/accounts/login/cancel", post(relogin::add::cancel))
        .route("/v1/relay/capacity-events", post(relay_capacity_event))
        .route("/v1/capacity/plan", post(super::super::capacity::plan_http))
        .route("/metrics", get(metrics))
        .route("/ready", get(ready))
        .route("/health", get(|| async { StatusCode::OK }))
}
