//! Background and on-demand recovery for unhealthy refresh owners.

use super::super::*;
use super::native_read::initialize_owner;
use super::settlement::{
    BackgroundRecovery, SettlementRecovery, fence_background_owner, fence_background_probe,
    settle_background_recovery,
};

pub(in super::super) async fn recover_unhealthy_owners(broker: &AccountServer) {
    recover_owners(broker, None).await;
}

pub(super) async fn recover_owners(
    broker: &AccountServer,
    requested: Option<Arc<Mutex<RefreshOwner>>>,
) {
    let on_demand = requested.is_some();
    if broker.read_only
        || broker.stopping.load(Ordering::Acquire)
        || broker.ownership_unresolved.load(Ordering::Acquire)
    {
        return;
    }
    let owners = match requested {
        Some(owner) => vec![owner],
        None => broker
            .owners
            .read()
            .await
            .values()
            .map(|(_, owner)| owner.clone())
            .collect(),
    };
    for owner_ref in owners {
        if broker.stopping.load(Ordering::Acquire) {
            return;
        }
        let permit = tokio::select! {
            _ = broker.recovery_stop.notified() => return,
            permit = broker.work.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return,
            },
        };
        if broker.stopping.load(Ordering::Acquire) {
            drop(permit);
            return;
        }
        recover_single_owner(broker, owner_ref, permit, on_demand).await;
    }
}

fn spawn_recovery_lease_renewer(
    central: Option<CentralStore>,
    lease: Option<crate::central::storage::Lease>,
    renew_done: Arc<AtomicBool>,
) -> Option<tokio::task::JoinHandle<()>> {
    match (central, lease) {
        (Some(central), Some(lease)) => Some(tokio::spawn(async move {
            while !renew_done.load(Ordering::Acquire) {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                if renew_done.load(Ordering::Acquire) {
                    break;
                }
                match central
                    .renew(&lease, std::time::Duration::from_secs(120))
                    .await
                {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(error) => eprintln!("central background lease renewal: {error:#}"),
                }
            }
        })),
        _ => None,
    }
}

async fn release_recovery_resources(
    central: Option<&CentralStore>,
    lease: Option<&crate::central::storage::Lease>,
    renew_done: &AtomicBool,
    renew_task: Option<tokio::task::JoinHandle<()>>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    renew_done.store(true, Ordering::Release);
    if let Some(task) = renew_task {
        task.abort();
    }
    if let (Some(central), Some(lease)) = (central, lease) {
        let _ = central.release_lease(lease).await;
    }
    drop(permit);
}

async fn relaunch_recovery_owner(
    broker: &AccountServer,
    owner_ref: &Arc<Mutex<RefreshOwner>>,
    central: Option<&CentralStore>,
    on_demand: bool,
) -> Option<Result<()>> {
    // Reacquire in the established imports -> RefreshOwner order. Never await the
    // imports mutex while retaining a RefreshOwner guard.
    let imports = broker.imports.lock().await;
    let mut owner = owner_ref.lock().await;
    let lifecycle = match central {
        Some(central) => stop_if_removed(central, &mut owner).await,
        None => Ok(false),
    };
    if !matches!(lifecycle, Ok(false)) {
        if let Err(error) = lifecycle {
            eprintln!("central recovery launch lifecycle: {error:#}");
        }
        return None;
    }
    if !owner.vault.verified
        || owner.available
        || !owner.retryable_unavailable
        || owner.routing_refused
        || (if on_demand {
            owner.on_demand_cooldown_active()
        } else {
            owner.retry_cooldown_active()
        })
    {
        return None;
    }
    if on_demand {
        owner.retry_started = Some(owner.retry_clock_now());
    }
    let identities = if let Some(central) = central.filter(|s| s.is_shared()) {
        central.retained_identities().await.map(Some)
    } else {
        Ok(None)
    };
    let result = match identities {
        Err(error) => Err(error),
        Ok(identities) => {
            let inventory = relogin::identity_inventory(&owner.state, &owner.key, &owner.home);
            let clearance = if let Some(identities) = identities.as_ref() {
                inventory.clear_for_shared_launch(
                    &owner,
                    relogin::AdmissionKind::Restore,
                    &imports,
                    identities,
                )
            } else {
                inventory.clear_for_launch(&owner, relogin::AdmissionKind::Restore, &imports)
            };
            match clearance {
                Ok(proof) => {
                    let spawned = spawn_owner(&mut owner, &broker.binary, proof);
                    drop(imports);
                    match spawned {
                        Ok(()) => initialize_owner(&mut owner).await,
                        Err(error) => Err(error),
                    }
                }
                Err(error) => {
                    owner.routing_refused = true;
                    Err(error)
                }
            }
        }
    };
    Some(result)
}

async fn write_recovery_record(
    owner: &RefreshOwner,
    central: Option<&CentralStore>,
    lease: Option<&crate::central::storage::Lease>,
) -> bool {
    let (Some(central), Some(lease)) = (central, lease) else {
        return true;
    };
    let lease_valid = central
        .renew(lease, std::time::Duration::from_secs(120))
        .await
        .unwrap_or(false);
    match (lease_valid, AccountServer::owner_record(owner)) {
        (true, Ok(record)) => match central.fenced_write(lease, &record).await {
            Ok(written) => written,
            Err(error) => {
                eprintln!("central background owner fenced write: {error:#}");
                false
            }
        },
        (false, _) => false,
        (true, Err(error)) => {
            eprintln!("central background owner record: {error:#}");
            false
        }
    }
}

struct RecoveryContext {
    owner_ref: Arc<Mutex<RefreshOwner>>,
    central: Option<CentralStore>,
    lease: Option<crate::central::storage::Lease>,
    before: Vault,
    permit: tokio::sync::OwnedSemaphorePermit,
    renew_done: Arc<AtomicBool>,
    renew_task: Option<tokio::task::JoinHandle<()>>,
    on_demand: bool,
}

async fn probe_and_publish_recovery(
    broker: &AccountServer,
    mut owner: tokio::sync::MutexGuard<'_, RefreshOwner>,
    mut ctx: RecoveryContext,
) {
    // Launching proves only that a child exists. Keep the owner fenced until
    // the same account probe that failed succeeds on this new RPC.
    owner.refresh_enabled = true;
    owner.available = true;
    let billing_probe = owner.retry_requires_billing;
    let probe = owner
        .tokens(TokenRequest {
            billing: billing_probe,
            ..Default::default()
        })
        .await;
    let probe = match probe {
        Err(TokenFailure::Unavailable(error))
            if owner.available
                && !owner.routing_refused
                && owner.rpc.as_ref().is_some_and(Rpc::retryable_owner_read) =>
        {
            Err(TokenFailure::Retryable(error))
        }
        result => result,
    };
    let auth_changed = owner.vault.auth != ctx.before.auth;
    let mut local_saved = true;
    if auth_changed {
        owner.vault.revision = ctx.before.revision.saturating_add(1).max(1);
        if let Err(error) = vault::save(&owner.state, &owner.key, &owner.vault) {
            local_saved = false;
            fence_background_owner(&mut owner);
            owner.retryable_unavailable = false;
            eprintln!("central background owner vault save: {error:#}");
        }
    }
    let probe_pending = owner.rpc.as_ref().is_some_and(Rpc::completion_pending);
    let probe_ok = probe.is_ok();
    if !probe_ok || !local_saved {
        crate::central::refresh_control::recovery_failed(&owner.vault.alias, &owner.vault.user);
        if ctx.on_demand {
            crate::central::refresh_control::recovery(
                crate::central::refresh_control::Recovery::Failed,
            );
        }
    }
    if probe_pending || !local_saved || ctx.lease.is_some() {
        if matches!(probe, Err(TokenFailure::Retryable(_))) {
            owner.retryable_unavailable = owner.vault.verified;
            owner.retry_failures = owner.retry_failures.saturating_add(1);
            if owner.retry_started.is_none() {
                owner.retry_started = Some(owner.retry_clock_now());
            }
        }
        let recovery = if probe_ok && local_saved {
            SettlementRecovery::Available
        } else if local_saved && owner.retryable_unavailable && !owner.routing_refused {
            SettlementRecovery::Retryable
        } else {
            SettlementRecovery::Fenced
        };
        if ctx.lease.is_some() || !local_saved {
            // Reserve this owner until settlement finishes. A second
            // same-holder acquire would invalidate the retained epoch.
            fence_background_owner(&mut owner);
        } else {
            fence_background_probe(&mut owner);
        }
        let recovery_generation = owner.recovery_generation;
        drop(owner);
        tokio::spawn(settle_background_recovery(BackgroundRecovery {
            owner_ref: ctx.owner_ref,
            settlements: broker.settlements.clone(),
            central: ctx.central,
            lease: ctx.lease,
            lease_window: None,
            before: ctx.before,
            recovery,
            recovery_generation,
            permit: ctx.permit,
            renew_done: ctx.renew_done,
            renew_task: ctx.renew_task.take(),
            stopping: broker.stopping.clone(),
        }));
        return;
    }
    let written = write_recovery_record(&owner, ctx.central.as_ref(), ctx.lease.as_ref()).await;
    if written && ctx.central.is_some() {
        owner.shared_revision = Some(owner.vault.revision.max(1));
    }
    match (probe, local_saved, written) {
        (Ok(_), true, true) => {
            owner.available = true;
            owner.refresh_enabled = true;
            owner.routing_refused = false;
            owner.retryable_unavailable = false;
            owner.retry_requires_billing = false;
            owner.retry_started = None;
            owner.retry_failures = 0;
            if ctx.on_demand {
                crate::central::refresh_control::recovery(
                    crate::central::refresh_control::Recovery::Recovered,
                );
            }
        }
        (Ok(_), true, false) => {
            fence_background_owner(&mut owner);
            let recovery_generation = owner.recovery_generation;
            drop(owner);
            tokio::spawn(settle_background_recovery(BackgroundRecovery {
                owner_ref: ctx.owner_ref,
                settlements: broker.settlements.clone(),
                central: ctx.central,
                lease: ctx.lease,
                lease_window: None,
                before: ctx.before,
                recovery: SettlementRecovery::Available,
                recovery_generation,
                permit: ctx.permit,
                renew_done: ctx.renew_done,
                renew_task: ctx.renew_task.take(),
                stopping: broker.stopping.clone(),
            }));
            return;
        }
        (Err(TokenFailure::Retryable(error)), true, true) => {
            owner.available = false;
            owner.refresh_enabled = false;
            owner.retryable_unavailable = owner.vault.verified;
            owner.retry_failures = owner.retry_failures.saturating_add(1);
            if owner.retry_started.is_none() {
                owner.retry_started = Some(owner.retry_clock_now());
            }
            eprintln!("central background owner probe failed: {error:#}");
        }
        (Err(_), true, true) => {
            owner.available = false;
            owner.refresh_enabled = false;
            owner.retryable_unavailable = false;
            owner.retry_started = None;
            eprintln!("central background owner probe refused");
        }
        (Err(_), true, false) => {
            fence_background_owner(&mut owner);
            let recovery_generation = owner.recovery_generation;
            drop(owner);
            tokio::spawn(settle_background_recovery(BackgroundRecovery {
                owner_ref: ctx.owner_ref,
                settlements: broker.settlements.clone(),
                central: ctx.central,
                lease: ctx.lease,
                lease_window: None,
                before: ctx.before,
                recovery: SettlementRecovery::Fenced,
                recovery_generation,
                permit: ctx.permit,
                renew_done: ctx.renew_done,
                renew_task: ctx.renew_task.take(),
                stopping: broker.stopping.clone(),
            }));
            return;
        }
        (_, false, _) => unreachable!("local save failure enters settlement path"),
    }
    drop(owner);
    release_recovery_resources(
        ctx.central.as_ref(),
        ctx.lease.as_ref(),
        &ctx.renew_done,
        ctx.renew_task.take(),
        ctx.permit,
    )
    .await;
}

async fn recover_single_owner(
    broker: &AccountServer,
    owner_ref: Arc<Mutex<RefreshOwner>>,
    permit: tokio::sync::OwnedSemaphorePermit,
    on_demand: bool,
) {
    let mut owner = owner_ref.lock().await;
    if let Some(central) = broker.central.as_ref() {
        match stop_if_removed(central, &mut owner).await {
            Ok(true) => return,
            Ok(false) => {}
            Err(error) => {
                eprintln!("central recovery lifecycle: {error:#}");
                return;
            }
        }
    }
    let pending = owner.rpc.as_ref().is_some_and(Rpc::completion_pending);
    let exited = owner.rpc.as_mut().is_some_and(Rpc::process_exited);
    if !owner.vault.verified
        || owner.available
        || !owner.retryable_unavailable
        || owner.routing_refused
    {
        return;
    }
    let cooldown = if on_demand {
        owner.on_demand_cooldown_active()
    } else {
        owner.retry_cooldown_active()
    };
    if cooldown {
        if on_demand {
            crate::central::refresh_control::recovery(
                crate::central::refresh_control::Recovery::Backoff,
            );
        }
        return;
    }
    if pending && !exited {
        return;
    }
    if let Some(rpc) = owner.rpc.as_mut()
        && !rpc.retryable_or_timed_out()
        && !rpc.process_exited()
    {
        return;
    }
    let central = broker.central.clone();
    let account_id = account_key(&owner.vault.user, &owner.vault.alias);
    let lease = if let Some(central) = central.as_ref() {
        match central
            .acquire_lease(
                &account_id,
                &broker.holder_id,
                std::time::Duration::from_secs(120),
            )
            .await
        {
            Ok(lease) => Some(lease),
            Err(error) => {
                if error.is::<crate::central::storage::AccountRemoved>() {
                    let _ = stop_removed_owner(&mut owner).await;
                }
                eprintln!("central background owner lease: {error:#}");
                return;
            }
        }
    } else {
        None
    };
    if let (Some(central), Some(lease)) = (central.as_ref(), lease.as_ref())
        && let Err(error) = broker.ensure_owner_record(&mut owner).await
    {
        eprintln!("central background owner record: {error:#}");
        let _ = central.release_lease(lease).await;
        drop(permit);
        return;
    }
    // Capture the committed baseline before stopping or relaunching the child.
    let before = owner.vault.clone();
    let renew_done = Arc::new(AtomicBool::new(false));
    let mut renew_task =
        spawn_recovery_lease_renewer(central.clone(), lease.clone(), renew_done.clone());
    if let Some(mut rpc) = owner.rpc.take()
        && !rpc.process_exited()
    {
        rpc.terminate().await;
    }
    owner.refresh_enabled = false;
    if !on_demand && owner.retry_started.is_none() {
        owner.retry_started = Some(owner.retry_clock_now());
    }
    drop(owner);
    let Some(launched) =
        relaunch_recovery_owner(broker, &owner_ref, central.as_ref(), on_demand).await
    else {
        release_recovery_resources(
            central.as_ref(),
            lease.as_ref(),
            &renew_done,
            renew_task.take(),
            permit,
        )
        .await;
        return;
    };
    let mut owner = owner_ref.lock().await;
    match launched {
        Ok(()) => {
            probe_and_publish_recovery(
                broker,
                owner,
                RecoveryContext {
                    owner_ref: Arc::clone(&owner_ref),
                    central,
                    lease,
                    before,
                    permit,
                    renew_done,
                    renew_task,
                    on_demand,
                },
            )
            .await;
        }
        Err(error) => {
            eprintln!("central background owner identity or launch failure: {error:#}");
            crate::central::refresh_control::recovery_failed(&owner.vault.alias, &owner.vault.user);
            if on_demand {
                crate::central::refresh_control::recovery(
                    crate::central::refresh_control::Recovery::Failed,
                );
            }
            owner.available = false;
            owner.retry_failures = owner.retry_failures.saturating_add(1);
            if owner.retry_started.is_none() {
                owner.retry_started = Some(owner.retry_clock_now());
            }
            eprintln!("central background owner recovery failed: {error:#}");
            if lease.is_some() {
                let recovery = if owner.retryable_unavailable && !owner.routing_refused {
                    SettlementRecovery::Retryable
                } else {
                    SettlementRecovery::Fenced
                };
                fence_background_owner(&mut owner);
                let recovery_generation = owner.recovery_generation;
                drop(owner);
                tokio::spawn(settle_background_recovery(BackgroundRecovery {
                    owner_ref,
                    settlements: broker.settlements.clone(),
                    central,
                    lease,
                    lease_window: None,
                    before,
                    recovery,
                    recovery_generation,
                    permit,
                    renew_done,
                    renew_task: renew_task.take(),
                    stopping: broker.stopping.clone(),
                }));
                return;
            }
            drop(owner);
            release_recovery_resources(
                central.as_ref(),
                lease.as_ref(),
                &renew_done,
                renew_task.take(),
                permit,
            )
            .await;
        }
    }
}
