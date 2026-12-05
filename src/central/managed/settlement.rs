//! Refresh-owner child settlement, lease-loss fencing, and deferred
//! background publication of rotated credentials.

use super::super::*;
use super::native_read::NATIVE_DEADLINE;

const FAILED_SETTLEMENT_DEADLINE: std::time::Duration = std::time::Duration::from_secs(1);
const MAX_FAILED_SETTLEMENTS: u8 = 3;

#[derive(Clone, Copy)]
pub(in super::super) enum SettlementRecovery {
    Available,
    Retryable,
    Fenced,
}

pub(in super::super) struct LeaseWindow {
    pub(super) deadline: Arc<Mutex<std::time::Instant>>,
    pub(super) lost: Arc<AtomicBool>,
    pub(super) signal: Arc<Notify>,
}

pub(in super::super) fn fence_background_owner(owner: &mut RefreshOwner) {
    owner.available = false;
    owner.refresh_enabled = false;
    owner.routing_refused = true;
}

pub(super) fn fence_background_probe(owner: &mut RefreshOwner) {
    owner.available = false;
    owner.refresh_enabled = false;
}

async fn wait_for_lease_loss(lost: Arc<AtomicBool>, signal: Arc<Notify>) {
    loop {
        let notified = signal.notified();
        if lost.load(Ordering::Acquire) {
            return;
        }
        notified.await;
    }
}

/// Race lease-bounded work against lease expiry/loss so a fenced worker stops
/// before publishing under an expired epoch.
pub(in super::super) async fn lease_guarded_verification<T, F>(
    work: F,
    lost: Arc<AtomicBool>,
    signal: Arc<Notify>,
) -> Result<T, HttpError>
where
    F: Future<Output = Result<T, HttpError>>,
{
    tokio::select! {
        biased;
        _ = wait_for_lease_loss(lost, signal) => Err(HttpError {
            retry_after: None,
            status: StatusCode::SERVICE_UNAVAILABLE,
            reason: "refresh_fenced",
            alias: None,
        }),
        result = work => result,
    }
}

pub(in super::super) async fn terminate_lost_import(owner: &mut RefreshOwner) {
    // Closing the RPC is the first action after lease loss. This prevents an
    // in-flight account/read from rotating credentials after a successor
    // acquires the account lease.
    if let Some(rpc) = owner.rpc.take() {
        rpc.terminate().await;
    }
    fence_background_owner(owner);
}

// Settlement may finish a refresh after the request deadline. Keep the stopped
// RPC attached through snapshot so its final journal is read as this owner's
// output (including refresh-only rotations with unchanged access claims).
pub(super) async fn settled_owner_record(
    owner: &mut RefreshOwner,
    before: &Vault,
) -> Result<CredentialRecord> {
    if let Some(rpc) = owner.rpc.as_mut()
        && !rpc.process_exited()
    {
        rpc.settle_and_stop().await?;
    }
    stopped_owner_record(owner, before)
}

fn stopped_owner_record(owner: &mut RefreshOwner, before: &Vault) -> Result<CredentialRecord> {
    owner.snapshot()?;
    if serde_json::to_value(&owner.vault)? != serde_json::to_value(before)? {
        owner.vault.revision = owner
            .vault
            .revision
            .max(before.revision.saturating_add(1))
            .max(1);
    }
    vault::save(&owner.state, &owner.key, &owner.vault)?;
    let record = AccountServer::owner_record(owner)?;
    owner.rpc = None;
    owner.refresh_enabled = false;
    Ok(record)
}

/// Child settlement failures spend the budget; journal or database failures
/// retain the dead child's output and never spend a child termination budget.
#[derive(Default)]
struct BackgroundSettlement {
    failed_attempts: u8,
}

impl BackgroundSettlement {
    async fn record(
        &mut self,
        owner: &mut RefreshOwner,
        before: &Vault,
    ) -> Result<CredentialRecord> {
        if let Some(rpc) = owner.rpc.as_mut() {
            if self.failed_attempts >= MAX_FAILED_SETTLEMENTS {
                if rpc.kill_and_reap().await? {
                    crate::central::refresh_control::settlement_killed(&before.alias, &before.user);
                    eprintln!(
                        "{}",
                        json!({"operation":"owner_settlement","stage":"child","reason":"settlement_killed","account":before.alias.to_ascii_lowercase(),"account_key":account_key(&before.user, &before.alias),"failed_attempts":self.failed_attempts})
                    );
                }
            } else if !rpc.process_exited() {
                let result = tokio::time::timeout(NATIVE_DEADLINE, rpc.settle_and_stop())
                    .await
                    .context("owner settlement timed out; runtime retained")
                    .and_then(|result| result);
                if let Err(error) = result {
                    self.failed_attempts += 1;
                    return Err(error);
                }
            }
        }
        stopped_owner_record(owner, before)
    }
}

pub(super) async fn settle_foreground(
    owner: &mut RefreshOwner,
    before: &Vault,
) -> Result<CredentialRecord> {
    tokio::time::timeout(
        FAILED_SETTLEMENT_DEADLINE,
        settled_owner_record(owner, before),
    )
    .await
    .context("owner settlement deferred; runtime retained")?
}

async fn abandon_background_recovery(
    owner_ref: Arc<Mutex<RefreshOwner>>,
    recovery_generation: u64,
    renew_done: Arc<AtomicBool>,
    renew_task: Option<tokio::task::JoinHandle<()>>,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let mut owner = owner_ref.lock().await;
    if owner.recovery_generation == recovery_generation {
        fence_background_owner(&mut owner);
    }
    drop(owner);
    renew_done.store(true, Ordering::Release);
    if let Some(task) = renew_task {
        task.abort();
    }
    drop(permit);
}

enum SettleRecordStep {
    Record(CredentialRecord),
    LeaseExpired,
    GenerationChanged,
    Retry(anyhow::Error),
}

async fn settle_record_under_window(
    owner_ref: &Arc<Mutex<RefreshOwner>>,
    settlement: &mut BackgroundSettlement,
    before: &Vault,
    recovery_generation: u64,
    lease_window: Option<&Arc<LeaseWindow>>,
) -> SettleRecordStep {
    let settle = async {
        let mut owner = owner_ref.lock().await;
        if owner.recovery_generation != recovery_generation {
            return Ok(None);
        }
        settlement.record(&mut owner, before).await.map(Some)
    };
    let result = if let Some(window) = lease_window {
        let mut settle = Box::pin(settle);
        loop {
            let remaining = window
                .deadline
                .lock()
                .await
                .saturating_duration_since(std::time::Instant::now());
            if remaining <= IMPORT_LEASE_SAFETY_MARGIN {
                drop(settle);
                return SettleRecordStep::LeaseExpired;
            }
            let check_after = IMPORT_LEASE_RENEW_INTERVAL
                .min(remaining.saturating_sub(IMPORT_LEASE_SAFETY_MARGIN));
            tokio::select! {
                record = &mut settle => break record,
                _ = wait_for_lease_loss(window.lost.clone(), window.signal.clone()) => {
                    drop(settle);
                    return SettleRecordStep::LeaseExpired;
                }
                _ = tokio::time::sleep(check_after) => {}
            }
        }
    } else {
        settle.await
    };
    match result {
        Ok(Some(record)) => SettleRecordStep::Record(record),
        Ok(None) => SettleRecordStep::GenerationChanged,
        Err(error) => SettleRecordStep::Retry(error),
    }
}

enum PublishOutcome {
    Published,
    Rejected,
    Retry,
}

async fn publish_settled_record(
    owner_ref: &Arc<Mutex<RefreshOwner>>,
    central: Option<&CentralStore>,
    lease: Option<&crate::central::storage::Lease>,
    record: &CredentialRecord,
    recovery_generation: u64,
) -> PublishOutcome {
    let (Some(central), Some(lease)) = (central, lease) else {
        return PublishOutcome::Published;
    };
    match central
        .renew(lease, std::time::Duration::from_secs(120))
        .await
    {
        Ok(true) => match central.fenced_write(lease, record).await {
            Ok(true) => PublishOutcome::Published,
            Ok(false) => {
                // A tombstone or newer credential is definitive rejection,
                // not an uncertain query. Stop renewing and let shutdown
                // drain without ever reopening this owner.
                let _ = central.release_lease(lease).await;
                PublishOutcome::Rejected
            }
            Err(error) => {
                eprintln!("central settlement write retry: {error:#}");
                PublishOutcome::Retry
            }
        },
        Ok(false) => {
            // Removal may have committed after the loop's first read.
            let mut owner = owner_ref.lock().await;
            if owner.recovery_generation == recovery_generation
                && stop_if_removed(central, &mut owner).await.unwrap_or(false)
            {
                let _ = central.release_lease(lease).await;
            }
            PublishOutcome::Rejected
        }
        Err(error) => {
            // A failed query is not proof that another holder owns
            // the lease. Retry while retaining the unpublished journal.
            eprintln!("central settlement renewal retry: {error:#}");
            PublishOutcome::Retry
        }
    }
}

async fn apply_post_settlement_state(
    owner_ref: &Arc<Mutex<RefreshOwner>>,
    has_central: bool,
    record_revision: i64,
    recovery: SettlementRecovery,
    recovery_generation: u64,
) {
    let mut owner = owner_ref.lock().await;
    if owner.recovery_generation != recovery_generation {
        return;
    }
    if has_central {
        owner.shared_revision = Some(record_revision);
    }
    match recovery {
        SettlementRecovery::Available => {
            owner.available = true;
            owner.refresh_enabled = true;
            owner.routing_refused = false;
            owner.retryable_unavailable = false;
            owner.retry_requires_billing = false;
            owner.retry_started = None;
            owner.retry_failures = 0;
        }
        SettlementRecovery::Retryable => {
            // Settlement cleared the temporary lease fence. A retryable
            // failure still needs its normal recovery probe before serving.
            owner.routing_refused = false;
        }
        SettlementRecovery::Fenced => {}
    }
}

/// Owned state transferred to deferred background settlement for a refresh owner.
pub(in super::super) struct BackgroundRecovery {
    pub(in super::super) owner_ref: Arc<Mutex<RefreshOwner>>,
    pub(in super::super) settlements: Arc<Settlements>,
    pub(in super::super) central: Option<CentralStore>,
    pub(in super::super) lease: Option<crate::central::storage::Lease>,
    pub(in super::super) lease_window: Option<Arc<LeaseWindow>>,
    pub(in super::super) before: Vault,
    pub(in super::super) recovery: SettlementRecovery,
    pub(in super::super) recovery_generation: u64,
    pub(in super::super) permit: tokio::sync::OwnedSemaphorePermit,
    pub(in super::super) renew_done: Arc<AtomicBool>,
    pub(in super::super) renew_task: Option<tokio::task::JoinHandle<()>>,
    pub(in super::super) stopping: Arc<AtomicBool>,
}

/// Keep a recovery lease until the stopped child has been settled and its
/// credentials are durably published. The work permit is held by the caller
/// or transferred to this task, so shutdown drains this work instead of
/// cancelling it.
pub(in super::super) async fn settle_background_recovery(task: BackgroundRecovery) {
    let BackgroundRecovery {
        owner_ref,
        settlements,
        central,
        lease,
        lease_window,
        before,
        recovery,
        recovery_generation,
        permit,
        renew_done,
        renew_task,
        stopping,
    } = task;
    let _settlement = settlements.mark(&owner_ref);
    let mut settlement = BackgroundSettlement::default();
    loop {
        // Authority reads can fail for an entire outage. Custody expiry must
        // still terminate an unsettled child before retrying those reads.
        if let Some(window) = lease_window.as_ref() {
            let remaining = window
                .deadline
                .lock()
                .await
                .saturating_duration_since(std::time::Instant::now());
            if window.lost.load(Ordering::Acquire) || remaining <= IMPORT_LEASE_SAFETY_MARGIN {
                let mut owner = owner_ref.lock().await;
                if owner.recovery_generation == recovery_generation {
                    terminate_lost_import(&mut owner).await;
                }
                drop(owner);
                abandon_background_recovery(
                    owner_ref,
                    recovery_generation,
                    renew_done,
                    renew_task,
                    permit,
                )
                .await;
                return;
            }
        }
        if let Some(central) = central.as_ref() {
            let removed = {
                let mut owner = owner_ref.lock().await;
                if owner.recovery_generation != recovery_generation {
                    Ok(false)
                } else {
                    stop_if_removed(central, &mut owner).await
                }
            };
            match removed {
                Ok(true) => {
                    // Only a positively stopped child releases custody. A
                    // failed stop keeps the lease and retained evidence.
                    if let Some(lease) = lease.as_ref() {
                        let _ = central.release_lease(lease).await;
                    }
                    abandon_background_recovery(
                        owner_ref,
                        recovery_generation,
                        renew_done,
                        renew_task,
                        permit,
                    )
                    .await;
                    return;
                }
                Ok(false) => {}
                Err(error) => {
                    eprintln!("central settlement lifecycle retry: {error:#}");
                }
            }
        }
        // Shared-store shutdown must drain the child's final rotation to the
        // database before releasing its lease and the shutdown work permit.
        if central.is_none() && stopping.load(Ordering::Acquire) {
            abandon_background_recovery(
                owner_ref,
                recovery_generation,
                renew_done,
                renew_task,
                permit,
            )
            .await;
            return;
        }
        let record = match settle_record_under_window(
            &owner_ref,
            &mut settlement,
            &before,
            recovery_generation,
            lease_window.as_ref(),
        )
        .await
        {
            SettleRecordStep::Record(record) => record,
            SettleRecordStep::LeaseExpired => {
                let mut owner = owner_ref.lock().await;
                if owner.recovery_generation == recovery_generation {
                    terminate_lost_import(&mut owner).await;
                }
                drop(owner);
                abandon_background_recovery(
                    owner_ref,
                    recovery_generation,
                    renew_done,
                    renew_task,
                    permit,
                )
                .await;
                return;
            }
            SettleRecordStep::GenerationChanged => {
                abandon_background_recovery(
                    owner_ref,
                    recovery_generation,
                    renew_done,
                    renew_task,
                    permit,
                )
                .await;
                return;
            }
            SettleRecordStep::Retry(error) => {
                crate::central::refresh_control::recovery_failed(&before.alias, &before.user);
                eprintln!("central child settlement retry: {error:#}");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        match publish_settled_record(
            &owner_ref,
            central.as_ref(),
            lease.as_ref(),
            &record,
            recovery_generation,
        )
        .await
        {
            PublishOutcome::Published => {}
            PublishOutcome::Rejected => {
                abandon_background_recovery(
                    owner_ref,
                    recovery_generation,
                    renew_done,
                    renew_task,
                    permit,
                )
                .await;
                return;
            }
            PublishOutcome::Retry => {
                crate::central::refresh_control::recovery_failed(&before.alias, &before.user);
                if central.is_none() && stopping.load(Ordering::Acquire) {
                    abandon_background_recovery(
                        owner_ref,
                        recovery_generation,
                        renew_done,
                        renew_task,
                        permit,
                    )
                    .await;
                    return;
                }
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        }
        if let (Some(central), Some(lease)) = (central.as_ref(), lease.as_ref()) {
            let _ = central.release_lease(lease).await;
        }
        apply_post_settlement_state(
            &owner_ref,
            central.is_some(),
            record.revision,
            recovery,
            recovery_generation,
        )
        .await;
        renew_done.store(true, Ordering::Release);
        if let Some(task) = renew_task {
            task.abort();
        }
        drop(permit);
        return;
    }
}
