//! Refresh-owner token transactions and migration verification.
//!
//! Coordinates admission, fast-path checks, lease acquisition, native reads,
//! fenced publication, and handoff to deferred settlement.

#[path = "native_read.rs"]
mod native_read;
#[path = "recovery.rs"]
mod recovery;
#[path = "renewal.rs"]
mod renewal;
#[path = "settlement.rs"]
mod settlement;

pub(super) use native_read::initialize_owner;
pub(super) use recovery::recover_unhealthy_owners;
pub(super) use settlement::fence_background_owner;
#[cfg(test)]
pub(super) use settlement::{
    BackgroundRecovery, SettlementRecovery, lease_guarded_verification, settle_background_recovery,
    terminate_lost_import,
};

use super::*;
use native_read::NativeRead;
use recovery::recover_owners;
#[cfg(not(test))]
use settlement::{
    BackgroundRecovery, SettlementRecovery, lease_guarded_verification, settle_background_recovery,
    terminate_lost_import,
};
use settlement::{LeaseWindow, settle_foreground, settled_owner_record};

/// Preserve Tokio's fair queue and expose actual pending token admissions.
/// The scope guard clears the activity gauge on acquisition or cancellation.
async fn lock_token_owner(
    owner: &Mutex<RefreshOwner>,
) -> tokio::sync::MutexGuard<'_, RefreshOwner> {
    let mut waiting = None;
    let mut lock = std::pin::pin!(owner.lock());
    let owner = std::future::poll_fn(|cx| match lock.as_mut().poll(cx) {
        std::task::Poll::Ready(owner) => std::task::Poll::Ready(owner),
        std::task::Poll::Pending => {
            waiting.get_or_insert_with(crate::central::refresh_control::owner_waiter);
            std::task::Poll::Pending
        }
    })
    .await;
    drop(waiting);
    owner
}

fn parse_session_id<'a>(
    broker: &AccountServer,
    headers: &'a HeaderMap,
) -> Result<&'a str, HttpError> {
    let session_id = match headers.get("x-codexctl-session") {
        Some(value) => value
            .to_str()
            .ok()
            .filter(|value| value.len() <= 128)
            .ok_or_else(|| broker.error(StatusCode::BAD_REQUEST, "invalid_session_id"))?,
        None => "default",
    };
    Ok(if session_id.is_empty() {
        "default"
    } else {
        session_id
    })
}

async fn maybe_recover_owner_on_demand(
    broker: &AccountServer,
    owner: &Arc<Mutex<RefreshOwner>>,
    account_id: Option<String>,
) -> Result<(), HttpError> {
    let worker = broker.clone();
    let owner_ref = owner.clone();
    // Detached work retains its permit and settles native refreshes even
    // when the requesting client disconnects.
    tokio::spawn(async move {
        let permit = worker
            .settlements
            .admit(&owner_ref, worker.work.clone().acquire_owned())
            .await
            .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?
            .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping"))?;
        {
            let owner = worker
                .settlements
                .admit(&owner_ref, lock_token_owner(&owner_ref))
                .await
                .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
            owner
                .validate_account_id(account_id.as_deref())
                .map_err(|failure| worker.owner_failure(failure))?;
            if owner.available || !owner.retryable_unavailable || owner.routing_refused {
                return Ok(());
            }
        }
        drop(permit);
        recover_owners(&worker, Some(owner_ref)).await;
        Ok::<_, HttpError>(())
    })
    .await
    .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?
}

async fn admit_token_owner<'a>(
    worker: &'a AccountServer,
    owner_ref: &'a Arc<Mutex<RefreshOwner>>,
) -> Result<
    (
        Option<tokio::sync::MutexGuard<'a, ()>>,
        tokio::sync::MutexGuard<'a, RefreshOwner>,
    ),
    HttpError,
> {
    let admission = async {
        if worker.shared_store().is_some() {
            loop {
                let imports = worker.imports.lock().await;
                if let Ok(owner) = owner_ref.try_lock() {
                    break (Some(imports), owner);
                }
                // Keep the fair RefreshOwner queue position when admission is free.
                // Never await imports with RefreshOwner held: an importer may already
                // hold imports while waiting for this RefreshOwner.
                drop(imports);
                let owner = lock_token_owner(owner_ref).await;
                if let Ok(imports) = worker.imports.try_lock() {
                    break (Some(imports), owner);
                }
                drop(owner);
            }
        } else {
            (None, lock_token_owner(owner_ref).await)
        }
    };
    worker
        .settlements
        .admit(owner_ref, admission)
        .await
        .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))
}

fn verify_token_owner_alias(
    worker: &AccountServer,
    owner: &RefreshOwner,
    lender_alias: Option<&str>,
    requested: &str,
) -> Result<(), HttpError> {
    // A rename can re-key this owner while the request waits for its lock.
    // The old alias must never be served once the rename committed.
    match lender_alias {
        // A rename of a lent account ends the borrower's access here.
        Some(expected) if !owner.vault.alias.trim().eq_ignore_ascii_case(expected) => {
            Err(worker.error(StatusCode::FORBIDDEN, "loan_ended"))
        }
        Some(_) => Ok(()),
        None if !owner.vault.alias.trim().eq_ignore_ascii_case(requested) => Err(
            crate::central::rename::renamed_error(worker, &owner.vault.user, requested)
                .unwrap_or_else(|| worker.error(StatusCode::NOT_FOUND, "account_not_found")),
        ),
        None => Ok(()),
    }
}

async fn acquire_token_lease(
    worker: &AccountServer,
    owner: &mut RefreshOwner,
    account_id: &str,
    busy_slot: &Arc<StdMutex<Option<(String, i64)>>>,
) -> Result<Option<crate::central::storage::Lease>, HttpError> {
    let Some(central) = worker.central.as_ref() else {
        return Ok(None);
    };
    // Ensure the FK target exists before the first request after cutover
    // or a locally imported account.
    worker
        .ensure_owner_record(owner)
        .await
        .map_err(|error| worker.storage_admission_failure(error))?;
    match central
        .acquire_lease(
            account_id,
            &worker.holder_id,
            std::time::Duration::from_secs(120),
        )
        .await
    {
        Ok(lease) => Ok(Some(lease)),
        Err(error) if error.is::<crate::central::storage::AccountRemoved>() => {
            stop_removed_owner(owner)
                .await
                .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
            Err(worker.storage_admission_failure(error))
        }
        Err(_) => {
            // A lease loser drops its locks and permit and waits for
            // the holder outside this task. It counts no failure yet.
            if fast_path::enabled()
                && central.is_shared()
                && central
                    .lease_held_elsewhere(account_id, &worker.holder_id)
                    .await
                    .unwrap_or(false)
                && let Ok(mut slot) = busy_slot.lock()
            {
                *slot = Some((account_id.to_owned(), owner.vault.revision));
                return Err(HttpError {
                    retry_after: None,
                    status: StatusCode::SERVICE_UNAVAILABLE,
                    reason: "refresh_in_progress",
                    alias: None,
                });
            }
            Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_in_progress"))
        }
    }
}

fn spawn_token_lease_renewer(
    central: Option<CentralStore>,
    lease: Option<crate::central::storage::Lease>,
    renew_lost: &Arc<AtomicBool>,
    lease_window: &Option<Arc<LeaseWindow>>,
) -> Option<tokio::task::JoinHandle<()>> {
    match (central, lease) {
        (Some(central), Some(lease)) => {
            let lost = renew_lost.clone();
            let window = lease_window.clone().expect("token lease window");
            Some(tokio::spawn(async move {
                loop {
                    let remaining = window
                        .deadline
                        .lock()
                        .await
                        .saturating_duration_since(std::time::Instant::now());
                    if remaining <= IMPORT_LEASE_SAFETY_MARGIN {
                        lost.store(true, Ordering::Release);
                        window.signal.notify_waiters();
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                    match central
                        .renew(&lease, std::time::Duration::from_secs(120))
                        .await
                    {
                        Ok(true) => {
                            *window.deadline.lock().await =
                                std::time::Instant::now() + IMPORT_LEASE_TTL;
                        }
                        Ok(false) => {
                            lost.store(true, Ordering::Release);
                            window.signal.notify_waiters();
                            break;
                        }
                        Err(error) => {
                            eprintln!("central lease renewal: {error:#}");
                        }
                    }
                }
            }))
        }
        _ => None,
    }
}

async fn clear_token_evidence_with_retries(worker: &AccountServer, account_id: &str) {
    let Some(central) = worker.central.as_ref() else {
        return;
    };
    let mut cleared = Err(anyhow::anyhow!("not attempted"));
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        cleared = central.clear_token_evidence(account_id).await;
        if cleared.is_ok() {
            break;
        }
    }
    if let Err(error) = cleared {
        eprintln!(
            "{}",
            json!({"operation":"token_evidence","stage":"clear","reason":"clear_failed","error":format!("{error:#}")})
        );
        worker.record_failure(
            "token_evidence_clear_failed",
            "token_evidence",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
}

async fn settle_owner_after_token_read(
    worker: &AccountServer,
    owner: &mut RefreshOwner,
    before: &Vault,
    has_lease: bool,
    token_ok: bool,
    retain_lease: &mut bool,
    restore_after_settlement: &mut bool,
) -> Result<bool, HttpError> {
    let settle_required = owner
        .rpc
        .as_mut()
        .is_some_and(|rpc| rpc.completion_pending() || rpc.process_exited());
    if settle_required && owner.rpc.is_some() {
        // File-mode recovery must relaunch only after background settlement
        // confirms exit and persists the final journal. This is a temporary
        // serialization barrier, not a rejected refresh grant.
        if owner.available && !owner.routing_refused {
            if has_lease {
                *restore_after_settlement = true;
            } else {
                owner.retryable_unavailable = true;
                owner.retry_started = None;
            }
        }
        let failed_rpc = owner.rpc.as_ref().is_some_and(Rpc::retryable_or_timed_out);
        let process_exited = owner.rpc.as_mut().is_some_and(Rpc::process_exited);
        let dead_child =
            failed_rpc && process_exited && !owner.rpc.as_ref().is_some_and(Rpc::timed_out);
        if dead_child {
            if let Some(rpc) = owner.rpc.take() {
                rpc.terminate().await;
            }
            owner.refresh_enabled = false;
            if failed_rpc {
                owner.snapshot().map_err(|error| {
                    eprintln!("central owner failed snapshot: {error:#}");
                    worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                })?;
            }
        } else {
            *retain_lease = true;
            match settle_foreground(owner, before).await {
                Ok(_) => {}
                Err(error) if failed_rpc => {
                    let exited = owner.rpc.as_mut().is_some_and(|rpc| rpc.process_exited());
                    let exited = if exited {
                        true
                    } else if let Some(rpc) = owner.rpc.as_mut().filter(|rpc| !rpc.timed_out()) {
                        tokio::time::timeout(
                            std::time::Duration::from_millis(100),
                            rpc.wait_after_eof(),
                        )
                        .await
                        .unwrap_or(false)
                    } else {
                        false
                    };
                    if !exited {
                        eprintln!("central owner settlement: {error:#}");
                        return Err(
                            worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                        );
                    }
                    if let Some(rpc) = owner.rpc.take() {
                        rpc.terminate().await;
                    }
                    owner.refresh_enabled = false;
                    owner.snapshot().map_err(|snapshot_error| {
                        eprintln!(
                            "central owner dead-child snapshot: {snapshot_error:#} (settle: {error:#})"
                        );
                        worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                    })?;
                }
                Err(error) => {
                    eprintln!("central owner settlement: {error:#}");
                    return Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
                }
            }
        }
    }
    if has_lease && owner.rpc.is_some() {
        // No refresh-capable child may outlive its lease, even after a
        // successful cached-token read. Save any exit-time rotation.
        let settlement = if token_ok && owner.routing_observed {
            settled_owner_record(owner, before).await
        } else {
            settle_foreground(owner, before).await
        };
        if let Err(error) = settlement {
            *restore_after_settlement = owner.available && !owner.routing_refused;
            eprintln!("central owner shutdown: {error:#}");
            return Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
        }
    }
    Ok(settle_required && !has_lease && owner.rpc.is_none())
}

async fn write_token_credential_record(
    worker: &AccountServer,
    owner: &RefreshOwner,
    lease: Option<&crate::central::storage::Lease>,
    record: &CredentialRecord,
    observation: Option<&fast_path::Observation>,
    retain_lease: &mut bool,
    restore_after_settlement: &mut bool,
) -> Result<bool, HttpError> {
    let Some(central) = worker.central.as_ref() else {
        return Ok(true);
    };
    let Some(lease) = lease else {
        if let Err(error) = central.save_account(record).await {
            eprintln!("central store cached-token mirror: {error:#}");
        }
        return Ok(true);
    };
    for attempt in 0..3 {
        match central
            .fenced_write_with_evidence(lease, record, observation)
            .await
        {
            Ok(written) => return Ok(written),
            Err(error) if attempt < 2 => {
                eprintln!("central fenced write retry: {error:#}");
                tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            }
            Err(error) => {
                *retain_lease = true;
                *restore_after_settlement = owner.available && !owner.routing_refused;
                eprintln!("central fenced write deferred: {error:#}");
                return Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"));
            }
        }
    }
    unreachable!("fenced write loop always returns")
}

struct LeasedTokenAttempt {
    worker: AccountServer,
    owner_ref: Arc<Mutex<RefreshOwner>>,
    permit: tokio::sync::OwnedSemaphorePermit,
    lender_alias: Option<String>,
    request: TokenRequest,
    requesting_device: String,
    fast_locked: Option<(String, String, String)>,
    policy: fast_path::Policy,
    vault_fast: bool,
    busy_slot: Arc<StdMutex<Option<(String, i64)>>>,
}

async fn try_locked_fast_token(
    worker: &AccountServer,
    owner: &mut RefreshOwner,
    account_id: &str,
    fast_locked: Option<&(String, String, String)>,
    request: &TokenRequest,
    policy: fast_path::Policy,
    vault_fast: bool,
) -> Result<Option<(TokenResponse, String, String)>, HttpError> {
    let Some((fast_account, fast_user, fast_alias)) = fast_locked else {
        return Ok(None);
    };
    if owner.routing_refused {
        return Ok(None);
    }
    let result = fast_token(
        worker,
        LocalOwner::Locked(owner),
        fast_account,
        fast_user,
        fast_alias,
        request,
        policy,
    )
    .await;
    fast_path::record(result.as_ref().map(|_| ()).map_err(|miss| *miss));
    if matches!(result, Err(fast_path::Miss::Removed)) {
        stop_removed_owner(owner)
            .await
            .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        Err(worker.error(StatusCode::NOT_FOUND, "account_removed"))
    } else if let Ok((token, alias)) = result {
        Ok(Some((token, alias, account_id.to_owned())))
    } else if vault_fast && !matches!(result, Err(fast_path::Miss::Expiring)) {
        Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))
    } else {
        Ok(None)
    }
}

async fn recheck_vault_fast_token(
    worker: &AccountServer,
    owner: &mut RefreshOwner,
    account_id: &str,
    lease: Option<&super::super::storage::Lease>,
    request: &TokenRequest,
    policy: fast_path::Policy,
) -> Result<Option<(TokenResponse, String, String)>, HttpError> {
    let result = fast_token(
        worker,
        LocalOwner::Locked(owner),
        account_id,
        &owner.vault.user,
        &owner.vault.alias,
        request,
        policy,
    )
    .await;
    match result {
        Err(fast_path::Miss::Expiring) => Ok(None),
        Err(fast_path::Miss::Removed) => {
            stop_removed_owner(owner)
                .await
                .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
            if let (Some(central), Some(lease)) = (worker.central.as_ref(), lease) {
                let _ = central.release_lease(lease).await;
            }
            Err(worker.error(StatusCode::NOT_FOUND, "account_removed"))
        }
        result => {
            if let (Some(central), Some(lease)) = (worker.central.as_ref(), lease) {
                central.release_lease(lease).await.map_err(|_| {
                    worker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?;
            }
            result
                .map(|(token, alias)| Some((token, alias, account_id.to_owned())))
                .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))
        }
    }
}

struct LeasedNativeRead<'a> {
    worker: &'a AccountServer,
    owner: &'a mut RefreshOwner,
    import_guard: Option<tokio::sync::MutexGuard<'a, ()>>,
    lease: Option<&'a super::super::storage::Lease>,
    before: &'a Vault,
    account_id: &'a str,
    request: TokenRequest,
    requesting_device: &'a str,
    renew_lost: &'a AtomicBool,
    retain_lease: &'a mut bool,
    restore_after_settlement: &'a mut bool,
}

async fn run_leased_native_token_read(
    ctx: LeasedNativeRead<'_>,
) -> Result<(TokenResponse, String, String), HttpError> {
    let LeasedNativeRead {
        worker,
        owner,
        import_guard,
        lease,
        before,
        account_id,
        request,
        requesting_device,
        renew_lost,
        retain_lease,
        restore_after_settlement,
    } = ctx;
    if lease.is_some()
        && let Some(import_guard) = import_guard
        && let Err(error) = worker.ensure_refresh_owner(owner, import_guard).await
    {
        *restore_after_settlement = owner.available && !owner.routing_refused;
        return Err(error);
    }
    let observed_from = std::time::Instant::now();
    let token_result = NativeRead {
        owner,
        device: Some(requesting_device),
        lease_lost: Some(renew_lost),
        retried: false,
    }
    .tokens(request)
    .await;
    if renew_lost.load(Ordering::Acquire) {
        terminate_lost_import(owner).await;
        return Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_fenced"));
    }
    if (token_result.is_err() || !owner.routing_observed) && lease.is_some() {
        clear_token_evidence_with_retries(worker, account_id).await;
    }
    if matches!(&token_result, Err(TokenFailure::Retryable(_))) {
        owner.fence(true);
        if owner.retry_started.is_none() {
            owner.retry_started = Some(owner.retry_clock_now());
        }
    }
    let settled_file_owner = settle_owner_after_token_read(
        worker,
        owner,
        before,
        lease.is_some(),
        token_result.is_ok(),
        retain_lease,
        restore_after_settlement,
    )
    .await?;
    if settled_file_owner && owner.available && !owner.routing_refused {
        owner.available = false;
        owner.retryable_unavailable = true;
        owner.retry_started = token_result.is_err().then(|| owner.retry_clock_now());
    }
    let auth_changed = owner.vault.auth != before.auth;
    if auth_changed {
        owner.vault.revision = before.revision.saturating_add(1).max(1);
    }
    let record = CredentialRecord {
        account_id: account_id.to_owned(),
        user_id: Some(owner.vault.user.clone()),
        alias: owner.vault.alias.clone(),
        workspace: Some(
            vault::account(&owner.vault.auth)
                .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?,
        ),
        login: vault::token(&owner.vault.auth)
            .ok()
            .and_then(api::token_subject),
        vault: serde_json::to_value(&owner.vault)
            .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?,
        revision: owner.vault.revision.max(1),
    };
    let obs = observation(owner, &token_result, observed_from);
    let written = write_token_credential_record(
        worker,
        owner,
        lease,
        &record,
        obs.as_ref(),
        retain_lease,
        restore_after_settlement,
    )
    .await?;
    if !written || renew_lost.load(Ordering::Acquire) {
        if let Some(central) = worker.central.as_ref()
            && stop_if_removed(central, owner)
                .await
                .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
        {
            *retain_lease = false;
            return Err(worker.error(StatusCode::NOT_FOUND, "account_removed"));
        }
        *retain_lease = true;
        owner.available = false;
        owner.routing_refused = true;
        owner.refresh_enabled = false;
        return Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_fenced"));
    }
    if worker.central.is_some() {
        owner.shared_revision = Some(record.revision);
    }
    if auth_changed {
        vault::save(&owner.state, &owner.key, &owner.vault)
            .map_err(|_| worker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
    }
    *retain_lease = false;
    let token = match token_result {
        Ok(token) => {
            owner.retry_failures = 0;
            owner.retry_started = None;
            if !settled_file_owner {
                owner.retryable_unavailable = false;
            }
            token
        }
        Err(error) => return Err(worker.owner_failure(error)),
    };
    Ok((
        token,
        owner.vault.alias.trim().to_owned(),
        account_id.to_owned(),
    ))
}

async fn execute_leased_token_attempt(
    attempt: LeasedTokenAttempt,
) -> Result<(TokenResponse, String, String), HttpError> {
    let LeasedTokenAttempt {
        worker,
        owner_ref,
        permit,
        lender_alias,
        mut request,
        requesting_device,
        fast_locked,
        policy,
        vault_fast,
        busy_slot,
    } = attempt;
    let (import_guard, mut owner) = admit_token_owner(&worker, &owner_ref).await?;
    let requested = request.alias.as_deref().unwrap_or_default().trim();
    verify_token_owner_alias(&worker, &owner, lender_alias.as_deref(), requested)?;
    let account_id = account_key(&owner.vault.user, &owner.vault.alias);
    if worker.shared_store().is_some() {
        reconcile_owner_from_central(&worker, &mut owner, &account_id).await?;
    }
    if !owner.vault.verified {
        return Err(worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
    }
    owner
        .validate_account_id(request.account_id.as_deref())
        .map_err(|failure| worker.owner_failure(failure))?;
    if !owner.available {
        let mut error = worker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable");
        if worker.on_demand_recovery() && owner.retryable_unavailable && !owner.routing_refused {
            error.retry_after = owner.on_demand_retry_after();
        }
        return Err(error);
    }
    // Under the owner lock the local fence is visible, so a request that
    // found the owner busy may still be served without the lease.
    if let Some(served) = try_locked_fast_token(
        &worker,
        &mut owner,
        &account_id,
        fast_locked.as_ref(),
        &request,
        policy,
        vault_fast,
    )
    .await?
    {
        return Ok(served);
    }
    let lease = acquire_token_lease(&worker, &mut owner, &account_id, &busy_slot).await?;
    let reconciled = if lease.is_some() && worker.shared_store().is_some() {
        match reconcile_owner_from_central(&worker, &mut owner, &account_id).await {
            Ok(changed) => changed,
            Err(error) => {
                if let (Some(central), Some(lease)) = (worker.central.as_ref(), lease.as_ref()) {
                    let _ = central.release_lease(lease).await;
                }
                return Err(error);
            }
        }
    } else {
        false
    };
    if reconciled {
        request.previous_revision = None;
    }
    // A different lease holder may have refreshed while this request
    // waited. Recheck the committed token before initializing native.
    if vault_fast
        && let Some(served) = recheck_vault_fast_token(
            &worker,
            &mut owner,
            &account_id,
            lease.as_ref(),
            &request,
            policy,
        )
        .await?
    {
        return Ok(served);
    }
    let renew_lost = Arc::new(AtomicBool::new(false));
    let lease_signal = Arc::new(Notify::new());
    let lease_window = lease.as_ref().map(|_| {
        Arc::new(LeaseWindow {
            deadline: Arc::new(Mutex::new(std::time::Instant::now() + IMPORT_LEASE_TTL)),
            lost: renew_lost.clone(),
            signal: lease_signal.clone(),
        })
    });
    let renew_task = spawn_token_lease_renewer(
        worker.central.clone(),
        lease.clone(),
        &renew_lost,
        &lease_window,
    );
    let mut retain_lease = lease.is_some();
    let before = owner.vault.clone();
    let mut restore_after_settlement = false;
    let native_work = run_leased_native_token_read(LeasedNativeRead {
        worker: &worker,
        owner: &mut owner,
        import_guard,
        lease: lease.as_ref(),
        before: &before,
        account_id: &account_id,
        request,
        requesting_device: &requesting_device,
        renew_lost: &renew_lost,
        retain_lease: &mut retain_lease,
        restore_after_settlement: &mut restore_after_settlement,
    });
    let mut result =
        lease_guarded_verification(native_work, renew_lost.clone(), lease_signal).await;
    if renew_lost.load(Ordering::Acquire) {
        terminate_lost_import(&mut owner).await;
        restore_after_settlement = false;
    }
    if result.is_err()
        && let Some(central) = worker.central.as_ref()
    {
        match stop_if_removed(central, &mut owner).await {
            Ok(true) => {
                retain_lease = false;
                result = Err(worker.error(StatusCode::NOT_FOUND, "account_removed"));
            }
            Ok(false) => {}
            Err(error) => eprintln!("central token lifecycle: {error:#}"),
        }
    }
    if retain_lease {
        let recovery = if restore_after_settlement {
            SettlementRecovery::Available
        } else if owner.retryable_unavailable && !owner.routing_refused {
            SettlementRecovery::Retryable
        } else {
            SettlementRecovery::Fenced
        };
        let recovery_generation = owner.recovery_generation;
        owner.available = false;
        owner.routing_refused = true;
        owner.refresh_enabled = false;
        tokio::spawn(settle_background_recovery(BackgroundRecovery {
            owner_ref: owner_ref.clone(),
            settlements: worker.settlements.clone(),
            central: worker.central.clone(),
            lease,
            lease_window,
            before,
            recovery,
            recovery_generation,
            permit,
            renew_done: Arc::new(AtomicBool::new(false)),
            renew_task,
            stopping: worker.stopping.clone(),
        }));
    } else {
        if let Some(task) = renew_task {
            task.abort();
        }
        if let (Some(central), Some(lease)) = (worker.central.as_ref(), lease.as_ref())
            && let Err(error) = central.release_lease(lease).await
        {
            eprintln!("central lease release: {error:#}");
        }
    }
    result
}

struct TokenDelivery<'a> {
    headers: &'a HeaderMap,
    device: vault::Device,
    borrowed: Option<&'a crate::central::loans::http::Borrowed>,
    token: TokenResponse,
    alias: String,
    account_id: String,
    session_id: &'a str,
}

async fn finalize_token_delivery(
    broker: &AccountServer,
    delivery: TokenDelivery<'_>,
) -> Result<Response, HttpError> {
    let TokenDelivery {
        headers,
        device,
        borrowed,
        mut token,
        alias,
        account_id,
        session_id,
    } = delivery;
    refresh_legacy_usage(broker, &mut token, borrowed.is_some()).await;
    // Revocation during a slow refresh must prevent delivery of a new access token.
    broker.authorize(headers).await?;
    // A loan that ended or paused during the refresh delivers no token either.
    let alias = match borrowed {
        Some(borrowed) => {
            broker
                .confirm_borrowed_token(&borrowed.grant, &token)
                .await?;
            // The checks above can wait; a machine revoked meanwhile gets
            // nothing. The atomic issue step is last before the response.
            broker.authorize(headers).await?;
            broker
                .issue_borrowed_token(&borrowed.grant, &device)
                .await?;
            borrowed.grant.reference.clone()
        }
        None => alias,
    };
    // A client-supplied launch ID is unique only within its authenticated machine.
    let session_id = format!("{}:{}:{session_id}", device.id.len(), device.id);
    broker.activity.delivered(
        &device,
        alias.clone(),
        session_id.clone(),
        account_id.clone(),
    );
    if let Some(central) = broker.shared_store().cloned() {
        match broker.session_writes.clone().try_acquire_owned() {
            Ok(permit) => {
                let worker = broker.clone();
                let user = device.user.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    // Keyed by the owning account, so a borrower's session
                    // counts on the lender's account too.
                    let account = account_id;
                    let failure = match central
                        .record_live_session(&account, &user, &alias, &session_id)
                        .await
                    {
                        Err(error) => Some(("write", error)),
                        Ok(()) => central
                            .prune_live_sessions(&account, &user)
                            .await
                            .err()
                            .map(|error| ("cleanup", error)),
                    };
                    if let Some((stage, error)) = failure {
                        worker.record_failure(
                            "live_session_failed",
                            "live_session",
                            StatusCode::SERVICE_UNAVAILABLE,
                        );
                        eprintln!(
                            "{}",
                            json!({"operation":"live_session", "stage":stage, "error":error.to_string()})
                        );
                    }
                });
            }
            Err(_) => broker.record_failure(
                "live_session_failed",
                "live_session_queue",
                StatusCode::SERVICE_UNAVAILABLE,
            ),
        }
    }
    token.user_id = Some(device.user);
    Ok(([("cache-control", "no-store")], Json(token)).into_response())
}

pub(super) async fn token(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
    body: Result<Json<TokenRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, HttpError> {
    let device = broker.authorize(&headers).await?;
    let session_id = parse_session_id(&broker, &headers)?;
    let Json(request) =
        body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    let alias = request
        .alias
        .as_deref()
        .ok_or_else(|| broker.error(StatusCode::BAD_REQUEST, "alias_required"))?;
    // A borrowed reference resolves only through an active grant (ADR 0004).
    let borrowed = if alias.contains('/') {
        Some(
            broker
                .borrowed_owner(&device, alias, request.loan_id.as_deref())
                .await?,
        )
    } else {
        None
    };
    let owner = match borrowed.as_ref() {
        Some(borrowed) => borrowed.owner.clone(),
        None => broker.owner(&device, alias).await?,
    };
    let policy = fast_path::Policy::configured();
    let vault_fast = policy == fast_path::Policy::Vault && broker.shared_store().is_some();
    // Canary reads must see a local fence as a refusal, never a reason to
    // initialize native during on-demand recovery.
    if !vault_fast && broker.on_demand_recovery() {
        maybe_recover_owner_on_demand(&broker, &owner, request.account_id.clone()).await?;
    }
    // The fast path and the lease wait run only behind the flag, in
    // PostgreSQL mode. File mode keeps the direct path.
    let fast_on = (fast_path::enabled() || vault_fast) && broker.shared_store().is_some();
    // The account, user, and alias the committed row must carry.
    let (fast_account, fast_user, fast_alias) = match borrowed.as_ref() {
        Some(borrowed) => (
            borrowed.grant.account_id.clone(),
            borrowed.grant.lender.clone(),
            borrowed.grant.alias.clone(),
        ),
        None => (
            account_key(&device.user, alias.trim()),
            device.user.clone(),
            alias.trim().to_owned(),
        ),
    };
    let template = request;
    let mut try_fast = fast_on;
    let mut busy_owner = false;
    let mut wait: Option<(tokio::time::Instant, tokio::time::Instant)> = None;
    let (token, alias, account_id) = loop {
        if try_fast {
            let result = fast_token(
                &broker,
                LocalOwner::Probe(&owner),
                &fast_account,
                &fast_user,
                &fast_alias,
                &template,
                policy,
            )
            .await;
            fast_path::record(result.as_ref().map(|_| ()).map_err(|miss| *miss));
            match result {
                Err(fast_path::Miss::Removed) => {
                    if let Ok(mut held) = owner.try_lock() {
                        // No lease is acquired and no new native work is admitted.
                        // A busy leased operation observes the same tombstone via
                        // its renewal/write fences before publishing a response.
                        stop_removed_owner(&mut held).await.map_err(|_| {
                            broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                        })?;
                    }
                    return Err(broker.error(StatusCode::NOT_FOUND, "account_removed"));
                }
                Ok((token, alias)) => {
                    if let Some((started, _)) = wait {
                        fast_path::Wait::Committed.record(started.elapsed());
                    }
                    break (token, alias, fast_account.clone());
                }
                Err(miss) if vault_fast && miss != fast_path::Miss::Expiring => {
                    return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
                }
                Err(miss) => busy_owner = miss == fast_path::Miss::Busy,
            }
        }
        let permit = broker
            .settlements
            .admit(&owner, broker.work.clone().acquire_owned())
            .await
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping"))?;
        // A request that found the owner busy re-checks under its lock.
        let fast_locked = (busy_owner || vault_fast)
            .then(|| (fast_account.clone(), fast_user.clone(), fast_alias.clone()));
        busy_owner = false;
        let busy = Arc::new(StdMutex::new(None::<(String, i64)>));
        let attempt = tokio::spawn(execute_leased_token_attempt(LeasedTokenAttempt {
            worker: broker.clone(),
            owner_ref: owner.clone(),
            permit,
            lender_alias: borrowed
                .as_ref()
                .map(|borrowed| borrowed.grant.alias.clone()),
            request: template.clone(),
            requesting_device: device.id.clone(),
            fast_locked,
            policy,
            vault_fast,
            busy_slot: busy.clone(),
        }))
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        let error = match attempt {
            Ok(value) => {
                if let Some((started, _)) = wait {
                    fast_path::Wait::Acquired.record(started.elapsed());
                }
                break value;
            }
            Err(error) => error,
        };
        let loser = busy.lock().ok().and_then(|mut slot| slot.take());
        let (Some((account_id, revision)), Some(central)) = (loser, broker.central.as_ref()) else {
            if let Some((started, _)) = wait {
                fast_path::Wait::Refused.record(started.elapsed());
            }
            return Err(error);
        };
        let (started, deadline) = *wait.get_or_insert_with(|| {
            let now = tokio::time::Instant::now();
            (now, now + fast_path::LEASE_WAIT)
        });
        match fast_path::wait_for_holder(
            central,
            &account_id,
            &broker.holder_id,
            revision,
            deadline,
        )
        .await
        {
            fast_path::Seen::Removed => {
                fast_path::Wait::Refused.record(started.elapsed());
                return Err(broker.error(StatusCode::NOT_FOUND, "account_removed"));
            }
            fast_path::Seen::Committed => try_fast = true,
            fast_path::Seen::Released => try_fast = false,
            fast_path::Seen::Timeout => {
                fast_path::Wait::Timeout.record(started.elapsed());
                return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_in_progress"));
            }
        }
    };
    finalize_token_delivery(
        &broker,
        TokenDelivery {
            headers: &headers,
            device,
            borrowed: borrowed.as_ref(),
            token,
            alias,
            account_id,
            session_id,
        },
    )
    .await
}

/// Evidence for the credential this request is about to publish. Only a
/// completed routing check on that exact revision counts.
fn observation(
    owner: &RefreshOwner,
    token: &Result<TokenResponse, TokenFailure>,
    observed_from: std::time::Instant,
) -> Option<fast_path::Observation> {
    let Ok(token) = token else { return None };
    let published = vault::digest(&serde_json::to_vec(&owner.vault.auth).ok()?);
    if !owner.routing_observed || !token.native_routing_supported || token.revision != published {
        return None;
    }
    let billing = token.billing_class.and_then(|class| {
        let (at, revision) = owner.limits_observed.as_ref()?;
        (revision == &token.revision).then(|| fast_path::Billing {
            class,
            plan_type: token.chatgpt_plan_type.clone(),
            usage: token.statusline_usage.clone(),
            peak_used_percent: owner.limits.as_ref().and_then(fast_path::peak_used_percent),
            age: at.elapsed(),
        })
    });
    Some(fast_path::Observation {
        auth_revision: token.revision.clone(),
        routing_age: observed_from.elapsed(),
        billing,
    })
}

fn spawn_import_lease_renewer(
    central: Option<CentralStore>,
    lease: Option<crate::central::storage::Lease>,
    renew_done: Arc<AtomicBool>,
    renew_lost: Arc<AtomicBool>,
    lease_lost_signal: Arc<Notify>,
    lease_window: Option<Arc<LeaseWindow>>,
) -> Option<tokio::task::JoinHandle<()>> {
    match (central, lease) {
        (Some(central), Some(lease)) => {
            let window = lease_window.expect("central lease window");
            Some(tokio::spawn(async move {
                while !renew_done.load(Ordering::Acquire) {
                    let remaining = window
                        .deadline
                        .lock()
                        .await
                        .saturating_duration_since(std::time::Instant::now());
                    if remaining <= IMPORT_LEASE_SAFETY_MARGIN {
                        renew_lost.store(true, Ordering::Release);
                        lease_lost_signal.notify_waiters();
                        break;
                    }
                    let wait = IMPORT_LEASE_RENEW_INTERVAL
                        .min(remaining.saturating_sub(IMPORT_LEASE_SAFETY_MARGIN));
                    tokio::time::sleep(wait).await;
                    if renew_done.load(Ordering::Acquire) {
                        break;
                    }
                    match central.renew(&lease, IMPORT_LEASE_TTL).await {
                        Ok(true) => {
                            *window.deadline.lock().await =
                                std::time::Instant::now() + IMPORT_LEASE_TTL;
                        }
                        Ok(false) => {
                            renew_lost.store(true, Ordering::Release);
                            lease_lost_signal.notify_waiters();
                            break;
                        }
                        Err(error) => {
                            eprintln!("central import lease renewal: {error:#}");
                            let remaining = window
                                .deadline
                                .lock()
                                .await
                                .saturating_duration_since(std::time::Instant::now());
                            if remaining <= IMPORT_LEASE_SAFETY_MARGIN {
                                renew_lost.store(true, Ordering::Release);
                                lease_lost_signal.notify_waiters();
                                break;
                            }
                            tokio::time::sleep(
                                IMPORT_LEASE_RETRY_INTERVAL
                                    .min(remaining.saturating_sub(IMPORT_LEASE_SAFETY_MARGIN)),
                            )
                            .await;
                        }
                    }
                }
            }))
        }
        _ => None,
    }
}

impl AccountServer {
    async fn run_migration_verification_work(
        &self,
        import_guard: &tokio::sync::MutexGuard<'_, ()>,
        owner: &mut RefreshOwner,
        state: &Path,
        before: &Vault,
        verification_lease: Option<&crate::central::storage::Lease>,
        central_published: &mut bool,
    ) -> Result<Account, HttpError> {
        if self.read_only {
            return Err(self.error(StatusCode::CONFLICT, "verification_requires_refresh"));
        }
        // The imports guard was acquired before the new RefreshOwner guard.
        let inventory = relogin::identity_inventory(&owner.state, &self.key, &owner.home);
        let proof = if let Some(central) = self.shared_store() {
            let identities = central
                .retained_identities()
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
            inventory.clear_for_shared_launch(
                owner,
                relogin::AdmissionKind::Migration,
                import_guard,
                &identities,
            )
        } else {
            inventory.clear_for_launch(owner, relogin::AdmissionKind::Migration, import_guard)
        }
        .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        launch_owner(owner, &self.binary, proof)
            .await
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        owner.refresh_enabled = true;
        let revision = owner
            .snapshot()
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
            .revision;
        let probe = owner
            .tokens(TokenRequest {
                previous_revision: Some(revision),
                billing: true,
                ..Default::default()
            })
            .await;
        if verification_lease.is_some() && matches!(&probe, Err(TokenFailure::Retryable(_))) {
            owner.fence(true);
            if owner.retry_started.is_none() {
                owner.retry_started = Some(owner.retry_clock_now());
            }
        }
        probe.map_err(|e| self.owner_failure(e))?;
        if !owner.rpc.as_ref().is_some_and(Rpc::verified_login) {
            return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
        }
        owner.vault.verified = true;
        owner.vault.revision = owner.vault.revision.saturating_add(1).max(1);
        if verification_lease.is_some() {
            // Initialization, verification, and process exit may all rotate
            // credentials. Stop and snapshot before publishing or releasing.
            settled_owner_record(owner, before)
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        }
        vault::save(state, &self.key, &owner.vault)
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        vault::save(&owner.state, &self.key, &owner.vault)
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        if let (Some(central), Some(lease)) = (self.central.as_ref(), verification_lease) {
            let written = central
                .fenced_write(
                    lease,
                    &Self::owner_record(owner).map_err(|_| {
                        self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                    })?,
                )
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
            if !written {
                return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_fenced"));
            }
            owner.shared_revision = Some(owner.vault.revision.max(1));
            *central_published = true;
        } else {
            self.save_owner_record(owner)
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        }
        relogin::retire_reservations(&self.state.join("accounts"), &owner.vault.auth, state)
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        owner.verification_input = None;
        Ok(account_summary(owner))
    }

    pub(super) async fn verify_migrated_owner(
        &self,
        import_guard: &tokio::sync::MutexGuard<'_, ()>,
        permit: tokio::sync::OwnedSemaphorePermit,
        owner_ref: Arc<Mutex<RefreshOwner>>,
        mut owner: tokio::sync::OwnedMutexGuard<RefreshOwner>,
        state: PathBuf,
    ) -> Result<Account, HttpError> {
        let verification_lease = if let Some(central) = self.shared_store() {
            self.ensure_owner_record(&mut owner)
                .await
                .map_err(|error| self.storage_admission_failure(error))?;
            Some(
                central
                    .acquire_lease(
                        &account_key(&owner.vault.user, &owner.vault.alias),
                        &self.holder_id,
                        IMPORT_LEASE_TTL,
                    )
                    .await
                    .map_err(|error| {
                        if error.is::<crate::central::storage::AccountRemoved>() {
                            self.storage_admission_failure(error)
                        } else {
                            self.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_in_progress")
                        }
                    })?,
            )
        } else {
            None
        };
        if let (Some(central), Some(lease)) = (self.central.as_ref(), verification_lease.as_ref())
            && let Err(error) =
                reconcile_owner_from_central(self, &mut owner, &lease.account_id).await
        {
            let _ = central.release_lease(lease).await;
            return Err(error);
        }
        let before = owner.vault.clone();
        let renew_lost = Arc::new(AtomicBool::new(false));
        let renew_done = Arc::new(AtomicBool::new(false));
        let lease_lost_signal = Arc::new(Notify::new());
        let lease_window = verification_lease.as_ref().map(|_| {
            Arc::new(LeaseWindow {
                deadline: Arc::new(Mutex::new(std::time::Instant::now() + IMPORT_LEASE_TTL)),
                lost: renew_lost.clone(),
                signal: lease_lost_signal.clone(),
            })
        });
        let renew_task = spawn_import_lease_renewer(
            self.central.clone(),
            verification_lease.clone(),
            renew_done.clone(),
            renew_lost.clone(),
            lease_lost_signal.clone(),
            lease_window.clone(),
        );
        let verification_required = !owner.vault.verified;
        let mut central_published = false;
        let verification_work = self.run_migration_verification_work(
            import_guard,
            &mut owner,
            &state,
            &before,
            verification_lease.as_ref(),
            &mut central_published,
        );
        let mut verification = if verification_lease.is_some() {
            lease_guarded_verification(
                verification_work,
                renew_lost.clone(),
                lease_lost_signal.clone(),
            )
            .await
        } else {
            verification_work.await
        };
        let lease_lost = renew_lost.load(Ordering::Acquire);
        if lease_lost {
            verification = Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_fenced"));
            terminate_lost_import(&mut owner).await;
            renew_done.store(true, Ordering::Release);
        }
        let removed = if verification.is_err() {
            match self.central.as_ref() {
                Some(central) => match stop_if_removed(central, &mut owner).await {
                    Ok(removed) => removed,
                    Err(error) => {
                        eprintln!("central migration lifecycle: {error:#}");
                        verification =
                            Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"));
                        false
                    }
                },
                None => false,
            }
        } else {
            false
        };
        if removed {
            verification = Err(self.error(StatusCode::NOT_FOUND, "account_removed"));
        }
        let restore_after_settlement = before.verified
            && !owner.routing_refused
            && !owner.rpc.as_ref().is_some_and(Rpc::rejected_login);
        let recovery_generation = owner.recovery_generation;
        let recovery = if restore_after_settlement && owner.retryable_unavailable {
            SettlementRecovery::Retryable
        } else if restore_after_settlement {
            SettlementRecovery::Available
        } else {
            SettlementRecovery::Fenced
        };
        if verification.is_err() && !removed {
            owner.available = false;
            if verification_required {
                if !central_published {
                    owner.vault.verified = false;
                    if vault::save(&owner.state, &self.key, &owner.vault).is_err() {
                        verification =
                            Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"));
                    }
                }
                owner.retryable_unavailable = false;
                owner.retry_started = None;
                owner.retry_failures = 0;
            }
        }
        if verification.is_err() && verification_lease.is_some() && !lease_lost && !removed {
            fence_background_owner(&mut owner);
            owner.import_settling = true;
            drop(owner);
            let central = self.central.clone();
            let stopping = self.stopping.clone();
            let settlements = self.settlements.clone();
            tokio::spawn(async move {
                settle_background_recovery(BackgroundRecovery {
                    owner_ref: owner_ref.clone(),
                    settlements,
                    central,
                    lease: verification_lease,
                    lease_window: lease_window.clone(),
                    before,
                    recovery,
                    recovery_generation,
                    permit,
                    renew_done,
                    renew_task,
                    stopping,
                })
                .await;
                owner_ref.lock().await.import_settling = false;
            });
        } else if lease_lost && !removed {
            drop(owner);
            renew_done.store(true, Ordering::Release);
            if let Some(task) = renew_task {
                task.abort();
            }
            drop(permit);
        } else {
            if let (Some(central), Some(lease)) =
                (self.central.as_ref(), verification_lease.as_ref())
                && let Err(error) = central.release_lease(lease).await
            {
                eprintln!("central import lease release: {error:#}");
            }
            renew_done.store(true, Ordering::Release);
            if let Some(task) = renew_task {
                task.abort();
            }
        }
        verification
    }
}
