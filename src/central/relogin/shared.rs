//! PostgreSQL renewal uses shared receipts; only execution homes are replica-local.
use super::*;
use crate::central::storage::{
    CentralStore,
    login::{
        AddAdmission, LoginAuthority, LoginKind, LoginOperation, LoginPayload, LoginPhase,
        StartLookup,
    },
};
use std::{process::Stdio, time::Duration};
#[cfg(target_os = "linux")]
use tokio::io::AsyncWriteExt;
use tokio::{io::AsyncReadExt, process::Command};

pub(in crate::central) struct Caller {
    pub user: String,
    pub authority: LoginAuthority,
    pub dashboard_actor: Option<String>,
}
async fn machine(broker: &AccountServer, headers: &HeaderMap) -> Result<Caller, HttpError> {
    let device = broker.authorize(headers).await?;
    Ok(Caller {
        user: device.user,
        authority: LoginAuthority::Machine(device.id),
        dashboard_actor: None,
    })
}

type Body = Result<Json<Request>, axum::extract::rejection::JsonRejection>;
fn failure(broker: &AccountServer) -> HttpError {
    broker.error(StatusCode::SERVICE_UNAVAILABLE, "relogin_failed")
}
fn database(broker: &AccountServer) -> Result<&CentralStore, HttpError> {
    broker.central.as_ref().ok_or_else(|| failure(broker))
}
fn view(op: &LoginOperation) -> Response {
    let status = match op.phase {
        LoginPhase::Candidate | LoginPhase::Verifying => "verifying",
        LoginPhase::Unresolved | LoginPhase::Rejected => "failed",
        LoginPhase::ReplicaLost => "expired",
        phase => phase.as_str(),
    };
    (
        [("cache-control", "no-store")],
        Json(json!({
            "id":op.id,"alias":op.alias,"userId":op.user,"status":status,
            "verificationUrl":if op.phase == LoginPhase::Pending {Some(URL)} else {None},
            "userCode":if op.phase == LoginPhase::Pending {op.payload.code.as_deref()} else {None},
            "error":if op.phase == LoginPhase::ReplicaLost && !op.polling_clear {
                Some("login_expired_requires_recovery")
            } else {op.payload.error.as_deref()},
            "landedAlias":op.payload.landed,
        })),
    )
        .into_response()
}
fn owned(
    broker: &AccountServer,
    device: &Caller,
    request: &Request,
    op: &LoginOperation,
) -> Result<(), HttpError> {
    if op.user != device.user
        || (!(request.alias.is_empty() && matches!(device.authority, LoginAuthority::Browser(_)))
            && !op.alias.eq_ignore_ascii_case(request.alias.trim()))
    {
        return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
    }
    if std::mem::discriminant(&op.authority) != std::mem::discriminant(&device.authority) {
        return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
    }
    if op.authority != device.authority {
        if matches!(device.authority, LoginAuthority::Browser(_)) {
            return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
        }
        return Err(broker.error(StatusCode::CONFLICT, "login_belongs_to_another_device"));
    }
    Ok(())
}
/// The reporter is the holder that observed the failure: a worker reports as
/// the holder it ran under, a recovery read as the current login holder.
/// A `grantless` claim counts only when the durable receipt proves no grant.
async fn record_login_failure(
    broker: &AccountServer,
    op: &mut LoginOperation,
    reporter: &str,
    grantless: bool,
) -> Result<(), HttpError> {
    if op.failure_reported {
        return Ok(());
    }
    let db = database(broker)?;
    let claimed = if grantless {
        db.login_take_grantless_failure(op, reporter).await
    } else {
        db.login_take_failure(op, reporter).await
    };
    if claimed.map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"))? {
        let reason = if op.payload.error.as_deref() == Some("account_identity_unresolved")
            || ((op.phase == LoginPhase::Unresolved
                || (op.phase == LoginPhase::ReplicaLost && !op.polling_clear))
                && op.payload.candidate.is_none())
        {
            "relogin_identity_unresolved"
        } else {
            "relogin_failed"
        };
        eprintln!(
            "{}",
            json!({"operation":"login_recovery","stage":"polling_settlement","reason":reason})
        );
        broker.record_failure(
            reason,
            "polling_settlement",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    Ok(())
}
async fn recover(broker: &AccountServer, op: &mut LoginOperation) -> Result<(), HttpError> {
    if op.lease_expired && matches!(op.phase, LoginPhase::Starting | LoginPhase::Pending) {
        *op = database(broker)?
            .login_get(&op.user, &op.id)
            .await
            .map_err(|_| failure(broker))?
            .ok_or_else(|| broker.error(StatusCode::NOT_FOUND, "relogin_not_found"))?;
    }
    database(broker)?
        .login_audit_terminal(op)
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "dashboard_audit_failed"))?;
    let holder_id = broker.login_holder();
    if matches!(op.phase, LoginPhase::Rejected | LoginPhase::Unresolved)
        || (op.phase == LoginPhase::ReplicaLost && !op.polling_clear)
    {
        record_login_failure(broker, op, &holder_id, false).await?;
    }
    // The same database read that returns the receipt observes lease expiry.
    // Live receipts must not queue behind admission or settlement work.
    if !op.lease_expired && !(op.phase == LoginPhase::Candidate && op.holder == holder_id) {
        return Ok(());
    }
    if database(broker)?
        .login_recover_polling(op, &holder_id)
        .await
        .map_err(|_| failure(broker))?
    {
        eprintln!(
            "{}",
            json!({"operation":"login_recovery","stage":"device_polling","reason":"replica_lost"})
        );
        record_login_failure(broker, op, &holder_id, false).await?;
    }
    // A live holder settles its own receipt only after its local worker exits.
    let own = op.holder == holder_id;
    let guard = if own {
        WorkerGuard::claim(broker, op)?
    } else {
        None
    };
    let settled = (!own || guard.is_some())
        && database(broker)?
            .login_recover_unresolved(op, &holder_id)
            .await
            .map_err(|_| failure(broker))?;
    drop(guard);
    if settled {
        eprintln!(
            "{}",
            json!({"operation":"login_recovery","stage":"verification","reason":"replica_lost"})
        );
        record_login_failure(broker, op, &holder_id, false).await?;
    }
    if op.phase == LoginPhase::Candidate
        && !broker.read_only
        && !broker.stopping.load(Ordering::Acquire)
        && !broker.ownership_unresolved.load(Ordering::Acquire)
        && broker.login_holder_live.load(Ordering::Acquire)
        && let Ok(permit) = broker.work.clone().try_acquire_owned()
        && let Some(guard) = WorkerGuard::claim(broker, op)?
        && database(broker)?
            .login_takeover_candidate(op, &holder_id)
            .await
            .map_err(|_| failure(broker))?
    {
        spawn_claimed_worker(broker.clone(), op.clone(), permit, guard);
    }
    Ok(())
}
async fn lookup(
    broker: &AccountServer,
    headers: &HeaderMap,
    body: Body,
    kind: LoginKind,
) -> Result<LoginOperation, HttpError> {
    let device = machine(broker, headers).await?;
    let Json(request) =
        body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    let db = database(broker)?;
    let op = if request.id.is_empty() {
        let alias = managed::normalize_alias(&request.alias)
            .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_alias"))?;
        db.login_active_alias(&device.user, alias).await
    } else {
        db.login_get(&device.user, &request.id).await
    }
    .map_err(|_| failure(broker))?
    .ok_or_else(|| broker.error(StatusCode::NOT_FOUND, "relogin_not_found"))?;
    if op.kind != kind {
        return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
    }
    owned(broker, &device, &request, &op)?;
    Ok(op)
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::central) struct BrowserView {
    pub id: String,
    pub alias: String,
    #[serde(skip)]
    pub kind: LoginKind,
    pub status: &'static str,
    pub verification_url: Option<&'static str>,
    pub user_code: Option<String>,
    pub landed_alias: Option<String>,
    pub error: Option<String>,
}
impl From<&LoginOperation> for BrowserView {
    fn from(op: &LoginOperation) -> Self {
        let expired_polling =
            op.lease_expired && matches!(op.phase, LoginPhase::Starting | LoginPhase::Pending);
        Self {
            id: op.id.clone(),
            alias: op.alias.clone(),
            kind: op.kind,
            status: if expired_polling {
                "expired"
            } else {
                match op.phase {
                    LoginPhase::Candidate | LoginPhase::Verifying => "verifying",
                    LoginPhase::Unresolved | LoginPhase::Rejected => "failed",
                    LoginPhase::ReplicaLost => "expired",
                    phase => phase.as_str(),
                }
            },
            verification_url: (op.phase == LoginPhase::Pending && !expired_polling).then_some(URL),
            user_code: if op.phase == LoginPhase::Pending && !expired_polling {
                op.payload.code.clone()
            } else {
                None
            },
            landed_alias: op.payload.landed.clone(),
            error: op.payload.error.clone(),
        }
    }
}
pub(in crate::central) enum BrowserAction {
    Read,
    Poll,
    Cancel,
}
pub(in crate::central) async fn browser_renew_alias(
    broker: &AccountServer,
    caller: &Caller,
    alias: &str,
) -> Result<String, HttpError> {
    if !matches!(caller.authority, LoginAuthority::Browser(_)) {
        return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
    }
    let alias = managed::normalize_alias(alias)
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_alias"))?;
    database(broker)?
        .lookup_active_account_alias(&caller.user, alias)
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
        .map(|record| record.alias)
        .ok_or_else(|| broker.error(StatusCode::NOT_FOUND, "account_not_found"))
}

pub(in crate::central) enum BrowserStart {
    Add {
        request: Request,
        label: Option<String>,
    },
    Renew(Request),
}
pub(in crate::central) async fn browser_start(
    broker: AccountServer,
    caller: Caller,
    start: BrowserStart,
) -> Result<BrowserView, HttpError> {
    if !matches!(caller.authority, LoginAuthority::Browser(_)) {
        return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
    }
    let actor = caller.dashboard_actor.clone().ok_or_else(|| {
        broker.error(
            StatusCode::SERVICE_UNAVAILABLE,
            "dashboard_guard_unavailable",
        )
    })?;
    let (request, kind, label) = match start {
        BrowserStart::Add { request, label } => (request, LoginKind::Add, label),
        BrowserStart::Renew(request) => (request, LoginKind::Renewal, None),
    };
    let operation = match kind {
        LoginKind::Add => crate::central::storage::DashboardOperation::AccountAdd,
        LoginKind::Renewal => crate::central::storage::DashboardOperation::AccountRenew,
    };
    let target = format!("unresolved:{}", vault::digest(request.alias.as_bytes()));
    let result = if broker.browser_logins_enabled {
        start_for(broker.clone(), caller, request, kind, label).await
    } else {
        Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "dashboard_login_disabled"))
    };
    match result {
        Ok(op) => Ok(BrowserView::from(&op)),
        Err(error) => {
            let attempt = format!(
                "login-refusal:{}",
                vault::digest(&crate::central::enrollment::random_bytes())
            );
            let result = format!(
                "{}:{}",
                if error.status.is_client_error() || error.reason == "dashboard_login_disabled" {
                    "refused"
                } else {
                    "failed"
                },
                error.reason
            );
            database(&broker)?
                .dashboard_audit(
                    crate::central::storage::DashboardAudit {
                        operation,
                        actor: &actor,
                        attempt: &attempt,
                    },
                    &target,
                    &result,
                )
                .await
                .map_err(|cause| {
                    managed::log_dashboard_failure("login_audit", &cause);
                    broker.error(StatusCode::SERVICE_UNAVAILABLE, "dashboard_audit_failed")
                })?;
            Err(error)
        }
    }
}

pub(in crate::central) async fn browser_receipt(
    broker: &AccountServer,
    caller: &Caller,
    request: &Request,
    action: BrowserAction,
) -> Result<BrowserView, HttpError> {
    let db = database(broker)?;
    let LoginAuthority::Browser(session) = &caller.authority else {
        return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
    };
    let mut op = db
        .login_browser_get(&caller.user, session, &request.id)
        .await
        .map_err(|_| failure(broker))?
        .ok_or_else(|| broker.error(StatusCode::NOT_FOUND, "relogin_not_found"))?;
    owned(broker, caller, request, &op)?;
    if !matches!(action, BrowserAction::Read) {
        op = db
            .login_get(&caller.user, &request.id)
            .await
            .map_err(|_| failure(broker))?
            .ok_or_else(|| broker.error(StatusCode::NOT_FOUND, "relogin_not_found"))?;
    }
    if matches!(action, BrowserAction::Cancel) {
        db.login_cancel(&op).await.map_err(|_| failure(broker))?;
    }
    if !matches!(action, BrowserAction::Read) {
        recover(broker, &mut op).await?;
    }
    Ok(BrowserView::from(&op))
}

pub(super) async fn status(
    broker: AccountServer,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, HttpError> {
    let mut op = lookup(&broker, &headers, body, LoginKind::Renewal).await?;
    recover(&broker, &mut op).await?;
    Ok(view(&op))
}
pub(super) async fn cancel(
    broker: AccountServer,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, HttpError> {
    let op = lookup(&broker, &headers, body, LoginKind::Renewal).await?;
    database(&broker)?
        .login_cancel(&op)
        .await
        .map_err(|_| failure(&broker))?;
    Ok(view(&op))
}
pub(super) async fn start(
    broker: AccountServer,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, HttpError> {
    start_kind(broker, headers, body, LoginKind::Renewal, None).await
}
pub(super) async fn add_status(
    broker: AccountServer,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, HttpError> {
    let mut op = lookup(&broker, &headers, body, LoginKind::Add).await?;
    recover(&broker, &mut op).await?;
    Ok(view(&op))
}
pub(super) async fn add_cancel(
    broker: AccountServer,
    headers: HeaderMap,
    body: Body,
) -> Result<Response, HttpError> {
    let op = lookup(&broker, &headers, body, LoginKind::Add).await?;
    database(&broker)?
        .login_cancel(&op)
        .await
        .map_err(|_| failure(&broker))?;
    Ok(view(&op))
}
pub(super) async fn start_kind(
    broker: AccountServer,
    headers: HeaderMap,
    body: Body,
    kind: LoginKind,
    label: Option<String>,
) -> Result<Response, HttpError> {
    let device = machine(&broker, &headers).await?;
    let Json(request) =
        body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    let op = start_for(broker, device, request, kind, label).await?;
    Ok(view(&op))
}

async fn start_for(
    broker: AccountServer,
    device: Caller,
    request: Request,
    kind: LoginKind,
    label: Option<String>,
) -> Result<LoginOperation, HttpError> {
    validate_id(&request.id)
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    let label = label
        .as_deref()
        .map(store::validate_label)
        .transpose()
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_label"))?
        .flatten()
        .map(str::to_owned);
    let db = database(&broker)?;
    // Receipts precede availability and alias checks, including completed retries.
    if let Some(mut op) = db
        .login_start_lookup(&device.user, StartLookup::Id(&request.id))
        .await
        .map_err(|_| failure(&broker))?
    {
        if op.kind != kind {
            return Err(broker.error(StatusCode::NOT_FOUND, "relogin_not_found"));
        }
        owned(&broker, &device, &request, &op)?;
        recover(&broker, &mut op).await?;
        return Ok(op);
    }
    if broker.read_only
        || broker.stopping.load(Ordering::Acquire)
        || broker.ownership_unresolved.load(Ordering::Acquire)
        || !broker.login_holder_live.load(Ordering::Acquire)
    {
        return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "relogin_unavailable"));
    }
    let alias = managed::normalize_alias(&request.alias)
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_alias"))?;
    if let Some(mut active) = db
        .login_start_lookup(&device.user, StartLookup::Alias(alias))
        .await
        .map_err(|_| failure(&broker))?
    {
        if active.kind != kind {
            return Err(broker.error(StatusCode::CONFLICT, "relogin_reserved"));
        }
        let different_authority_kind =
            std::mem::discriminant(&active.authority) != std::mem::discriminant(&device.authority);
        // Browser starts leave machine evidence untouched. Machine starts keep
        // company-user cleanup of stale polling receipts during rollback.
        if different_authority_kind && matches!(device.authority, LoginAuthority::Browser(_)) {
            return Err(broker.error(StatusCode::CONFLICT, "relogin_reserved"));
        }
        if active.phase == LoginPhase::ReplicaLost
            || (active.lease_expired
                && matches!(active.phase, LoginPhase::Starting | LoginPhase::Pending))
        {
            // A fresh request belongs to its caller. Cleanup uses company-user
            // authorization and does not expose another machine's old receipt.
            recover(&broker, &mut active).await?;
        } else {
            if different_authority_kind {
                return Err(broker.error(StatusCode::CONFLICT, "relogin_reserved"));
            }
            owned(&broker, &device, &request, &active)?;
            recover(&broker, &mut active).await?;
            return Ok(active);
        }
    }
    if kind == LoginKind::Add
        && db
            .renamed_alias(&device.user, alias)
            .await
            .map_err(|_| failure(&broker))?
            .is_some()
    {
        return Err(broker.error(StatusCode::CONFLICT, "alias_renamed"));
    }
    let resolved = broker.resolve_alias(&device.user, alias).await?;
    let account = if kind == LoginKind::Add {
        if resolved.is_some() {
            return Err(broker.error(StatusCode::CONFLICT, "alias_exists"));
        }
        None
    } else {
        Some(
            resolved
                .ok_or_else(|| broker.error(StatusCode::NOT_FOUND, "account_not_found"))?
                .0,
        )
    };
    if let Some(account) = account.as_deref()
        && db
            .login_active_account(account)
            .await
            .map_err(|_| failure(&broker))?
            .is_some()
    {
        return Err(broker.error(StatusCode::CONFLICT, "relogin_reserved"));
    }
    let permit = broker
        .work
        .clone()
        .try_acquire_owned()
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "server_busy"))?;
    let op = LoginOperation {
        kind,
        user: device.user.clone(),
        id: request.id.clone(),
        account_id: account.clone(),
        alias: alias.into(),
        authority: device.authority.clone(),
        phase: LoginPhase::Starting,
        sequence: 0,
        holder: broker.login_holder(),
        epoch: 1,
        payload: LoginPayload {
            dashboard_actor: device.dashboard_actor.clone(),
            label,
            ..Default::default()
        },
        polling_clear: false,
        lease_expired: false,
        failure_reported: false,
    };
    if !db.login_create(&op).await.map_err(|error| {
        if error.is::<crate::central::storage::AccountRemoved>() {
            broker.error(StatusCode::NOT_FOUND, "account_removed")
        } else if error.is::<crate::central::storage::login::LoginAuthorityEnded>() {
            broker.error(StatusCode::UNAUTHORIZED, "login_authority_ended")
        } else if error
            .downcast_ref::<crate::central::resets::Refusal>()
            .is_some_and(|refusal| refusal.0 == "reset_in_progress")
        {
            broker.error(StatusCode::SERVICE_UNAVAILABLE, "reset_in_progress")
        } else {
            failure(&broker)
        }
    })? {
        let existing = db
            .login_start_lookup(&device.user, StartLookup::Id(&request.id))
            .await
            .map_err(|_| failure(&broker))?;
        let existing = match existing {
            Some(op) => Some(op),
            None => db
                .login_start_lookup(&device.user, StartLookup::Alias(alias))
                .await
                .map_err(|_| failure(&broker))?,
        };
        let existing = match existing {
            Some(existing) => Some(existing),
            None => match account.as_deref() {
                Some(account) => db
                    .login_active_account(account)
                    .await
                    .map_err(|_| failure(&broker))?,
                None => None,
            },
        };
        let existing = existing.ok_or_else(|| failure(&broker))?;
        if existing.kind != kind || !existing.alias.eq_ignore_ascii_case(alias) {
            return Err(broker.error(StatusCode::CONFLICT, "relogin_reserved"));
        }
        owned(&broker, &device, &request, &existing)?;
        return Ok(existing);
    }
    spawn_worker(broker.clone(), op.clone(), permit)?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    loop {
        let current = db
            .login_get(&op.user, &op.id)
            .await
            .map_err(|_| failure(&broker))?
            .ok_or_else(|| failure(&broker))?;
        if current.phase != LoginPhase::Starting || tokio::time::Instant::now() >= deadline {
            if !db
                .login_authority_live(&current)
                .await
                .map_err(|_| failure(&broker))?
            {
                return Err(broker.error(StatusCode::UNAUTHORIZED, "login_authority_ended"));
            }
            return Ok(current);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}
struct WorkerGuard {
    broker: AccountServer,
    key: (String, String),
}
impl WorkerGuard {
    fn claim(broker: &AccountServer, op: &LoginOperation) -> Result<Option<Self>, HttpError> {
        let key = (op.user.clone(), op.id.clone());
        let mut workers = broker
            .shared_login_workers
            .lock()
            .map_err(|_| failure(broker))?;
        if !workers.insert(key.clone()) {
            return Ok(None);
        }
        Ok(Some(Self {
            broker: broker.clone(),
            key,
        }))
    }
}
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        if let Ok(mut workers) = self.broker.shared_login_workers.lock() {
            workers.remove(&self.key);
        }
    }
}
fn spawn_worker(
    worker: AccountServer,
    worker_op: LoginOperation,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<(), HttpError> {
    if let Some(guard) = WorkerGuard::claim(&worker, &worker_op)? {
        spawn_claimed_worker(worker, worker_op, permit, guard);
    }
    Ok(())
}
async fn report_worker_failure(broker: &AccountServer, op: &mut LoginOperation, grantless: bool) {
    let reporter = op.holder.clone();
    if let Err(error) = record_login_failure(broker, op, &reporter, grantless).await {
        eprintln!(
            "{}",
            json!({"operation":"login_failure_report","stage":"settlement","reason":"report_unavailable","status":error.status.as_u16()})
        );
    }
}
fn spawn_claimed_worker(
    worker: AccountServer,
    mut worker_op: LoginOperation,
    permit: tokio::sync::OwnedSemaphorePermit,
    guard: WorkerGuard,
) {
    tokio::spawn(async move {
        let _permit = permit;
        let _guard = guard;
        if let Err(error) = run(&worker, &mut worker_op).await {
            let mut detail = format!("{error:#}");
            if let Some(auth) = worker_op.payload.candidate.as_ref() {
                crate::central::resets::redact_auth_strings(auth, &mut detail);
            }
            let detail: String = detail.chars().take(4096).collect();
            eprintln!(
                "{}",
                json!({"operation":if worker_op.kind == LoginKind::Add {"login_add"} else {"login_renewal"},"stage":worker_op.phase.as_str(),"error":detail})
            );
            if matches!(
                worker_op.phase,
                LoginPhase::Completed
                    | LoginPhase::Failed
                    | LoginPhase::Canceled
                    | LoginPhase::Rejected
                    | LoginPhase::ReplicaLost
            ) {
                report_worker_failure(&worker, &mut worker_op, false).await;
                return;
            }
            worker_op
                .payload
                .error
                .get_or_insert_with(|| "relogin_interrupted_retry".into());
            let phase = if matches!(
                worker_op.phase,
                LoginPhase::Verifying | LoginPhase::Unresolved
            ) {
                LoginPhase::Unresolved
            } else if worker_op.payload.candidate.is_some() {
                // Candidate capture proves device-login exit. No verifier started.
                LoginPhase::Rejected
            } else {
                LoginPhase::Failed
            };
            if let Ok(db) = database(&worker) {
                // A transient database error must not leave a stale receipt.
                // Report a durable outcome. After a fenced save, recovery decides
                // between resume and an unresolved failure for a grant.
                for attempt in 1..=3 {
                    let Err(error) = db.login_save(&mut worker_op, phase).await else {
                        report_worker_failure(&worker, &mut worker_op, false).await;
                        break;
                    };
                    if attempt < 3 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                    let mut detail = format!("{error:#}");
                    if let Some(auth) = worker_op.payload.candidate.as_ref() {
                        crate::central::resets::redact_auth_strings(auth, &mut detail);
                    }
                    eprintln!(
                        "{}",
                        json!({"operation":"login_settlement","stage":"terminal_save","reason":"save_unavailable","error":detail})
                    );
                    // Without a grant the attempt cannot resume as a success. The
                    // worker may have missed a committed grant, so the database
                    // decides from the durable receipt.
                    if worker_op.payload.candidate.is_none() {
                        report_worker_failure(&worker, &mut worker_op, true).await;
                    }
                }
            }
        }
    });
}
async fn run(broker: &AccountServer, op: &mut LoginOperation) -> Result<()> {
    let db = database(broker).map_err(|_| anyhow::anyhow!("shared store unavailable"))?;
    if op.phase == LoginPhase::Candidate {
        return continue_candidate(broker, op).await;
    }
    let root = std::fs::canonicalize(&broker.state)?
        .join("shared-logins")
        .join(&op.id);
    store::ensure_private_dir(&root)?;
    let home = tempfile::Builder::new()
        .prefix("login-")
        .tempdir_in(&root)?
        .keep();
    // Keep local evidence on every uncertain exit. Shared publication, not task
    // lifetime, determines when this isolated credential home can be removed.
    store::ensure_private_dir(&home)?;
    store::atomic_write(
        &home.join("operation.json"),
        &serde_json::to_vec(&json!({
            "user":op.user,"id":op.id,"accountId":op.account_id,
            "holder":op.holder,"epoch":op.epoch,
        }))?,
    )?;
    let binary = process::owner_binary(&broker.binary)?;
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("supervise-login")
            .arg("--state")
            .arg(std::fs::canonicalize(&broker.state)?)
            .arg("--key-file")
            .arg(std::fs::canonicalize(&broker.key)?)
            .arg("--codex-bin")
            .arg(binary);
        command.process_group(0);
        command
    };
    #[cfg(not(target_os = "linux"))]
    let mut command = {
        let mut command = Command::new(binary);
        command.args(process::LOGIN_ARGS);
        process::isolate(&mut command);
        command
    };
    command
        .env("CODEX_HOME", &home)
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("OPENAI_API_KEY")
        // The supervisor opens relative connection configuration from the
        // server cwd. Its native child still runs inside the private home.
        .current_dir(if cfg!(target_os = "linux") {
            std::env::current_dir()?
        } else {
            home.clone()
        })
        .stdin(if cfg!(target_os = "linux") {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(if cfg!(target_os = "linux") {
            Stdio::inherit()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    if db.login_heartbeat(op).await? {
        db.login_save(op, LoginPhase::Canceled).await?;
        std::fs::remove_dir_all(&home)?;
        return Ok(());
    }
    let mut child = command.spawn()?;
    #[cfg(target_os = "linux")]
    let mut heartbeat = child.stdin.take();
    let mut output = child.stdout.take().context("missing login output")?;
    let mut bytes = Vec::new();
    let mut output_open = true;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let started = tokio::time::Instant::now();
    let result: Result<bool> = async {
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    let canceled = db.login_heartbeat(op).await? || broker.stopping.load(Ordering::Acquire) || !db.login_authority_live(op).await?;
                    if canceled { return Ok(false); }
                    #[cfg(target_os = "linux")]
                    if let Err(error) = heartbeat.as_mut().context("polling heartbeat pipe missing")?.write_all(b"H").await {
                        if error.kind() != std::io::ErrorKind::BrokenPipe {return Err(error.into());}
                        if child.wait().await?.success() {return Ok(true);}
                        bail!("native login failed");
                    }
                    #[cfg(target_os = "linux")]
                    if let Some(current) = db.login_get(&op.user, &op.id).await? {
                        if current.holder != op.holder || current.epoch != op.epoch {bail!("polling incarnation fenced");}
                        *op = current;
                    }
                    if started.elapsed() > DEADLINE || (op.phase == LoginPhase::Starting && started.elapsed() > Duration::from_secs(30)) { bail!("login deadline expired"); }
                }
                status = child.wait() => { if !status?.success() { bail!("native login failed"); } return Ok(true); }
                byte = output.read_u8(), if output_open => {
                    match byte {
                        Ok(byte) => {
                            bytes.push(byte);
                            if bytes.len() > 32768 { bail!("login output exceeds bound"); }
                            #[cfg(not(target_os = "linux"))]
                            if byte == b'\n' && op.phase == LoginPhase::Starting && let Some(code) = challenge(&bytes)? {
                                op.payload.code = Some(code);
                                db.login_save(op,LoginPhase::Pending).await?;
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => output_open=false,
                        Err(error) => return Err(error.into()),
                    }
                }
            }
        }
    }.await;
    #[cfg(target_os = "linux")]
    let result =
        if matches!(op.authority, LoginAuthority::Browser(_)) && matches!(result, Ok(false)) {
            // The supervisor must distinguish a requested stop from a lost parent
            // when it commits the browser's grantless terminal outcome.
            db.login_cancel(op).await.map(|()| false)
        } else {
            result
        };
    // Await exit even on DB loss. A dropped RPC future alone is not settlement.
    if !matches!(result, Ok(true))
        && let Err(error) = async {
            #[cfg(target_os = "linux")]
            {
                drop(heartbeat.take());
                tokio::time::timeout(Duration::from_secs(12), child.wait())
                    .await
                    .map_err(|_| std::io::Error::other("polling supervisor did not settle"))??;
            }
            #[cfg(not(target_os = "linux"))]
            {
                child.start_kill()?;
                child.wait().await?;
            }
            Ok::<_, std::io::Error>(())
        }
        .await
    {
        op.phase = LoginPhase::Unresolved;
        return Err(error.into());
    }
    #[cfg(target_os = "linux")]
    {
        if let Some(current) = db
            .login_get(&op.user, &op.id)
            .await
            .inspect_err(|_| op.phase = LoginPhase::Unresolved)?
            && current.holder == op.holder
            && current.epoch == op.epoch
        {
            *op = current;
        }
        if op.phase == LoginPhase::Canceled && op.polling_clear && op.payload.candidate.is_none() {
            std::fs::remove_dir_all(&home)?;
            return Ok(());
        }
        // Once published, PostgreSQL owns the grant. Loss or damage of the
        // local copy must never erase its identity or remove its refresh fence.
        if op.payload.candidate.is_some() {
            // The publication commit may have completed even when the
            // supervisor response was interrupted. The durable phase is the
            // authority once the candidate is visible in PostgreSQL.
            if op.phase != LoginPhase::Candidate {
                bail!("polling grant retained after interruption");
            }
            if let Err(error) = std::fs::remove_dir_all(&home)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                return Err(error.into());
            }
            return continue_candidate(broker, op).await;
        }
        let settled: Result<()> = async {
            // A durable absence receipt also covers spawn failure and exit
            // before a live process identity could be recorded.
            if op.polling_clear {
                return Ok(());
            }
            let native: process::Process =
                serde_json::from_slice(&vault::private_read(&home.join("process.json"))?)?;
            tokio::time::timeout(Duration::from_secs(2), async {
                while native.alive()? {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await
            .context("native polling exit unproven")??;
            Ok(())
        }
        .await;
        if let Err(error) = settled {
            op.phase = LoginPhase::Unresolved;
            return Err(error);
        }
    }
    // A child can save an issued grant and then fail or be canceled. Capture it
    // after confirmed exit before classifying the process outcome.
    let path = home.join("auth.json");
    let captured = (|| -> Result<Option<Value>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let auth: Value = serde_json::from_slice(&vault::private_read(&path)?)?;
        vault::validate_auth(&auth)?;
        Ok(Some(auth))
    })();
    op.payload.candidate = captured.inspect_err(|_| {
        // An unreadable grant is not evidence that no grant was issued.
        op.phase = LoginPhase::Unresolved;
    })?;
    if op.payload.candidate.is_none() {
        db.login_polling_clear(op).await?;
    }
    if !result? {
        op.payload.code = None;
        let phase = if op.payload.candidate.is_some() {
            op.payload.error = Some("login_stopped_account_requires_relogin".into());
            LoginPhase::Rejected
        } else {
            LoginPhase::Canceled
        };
        db.login_save(op, phase).await?;
        std::fs::remove_dir_all(&home)?;
        return Ok(());
    }
    if op.payload.candidate.is_none() {
        bail!("native login did not save credentials");
    }
    op.payload.code = None;
    if op.phase == LoginPhase::Unresolved {
        bail!("polling grant publication unresolved");
    }
    if op.phase != LoginPhase::Candidate {
        db.login_save(op, LoginPhase::Candidate).await?;
    }
    std::fs::remove_dir_all(&home)?;
    continue_candidate(broker, op).await
}
async fn continue_candidate(broker: &AccountServer, op: &mut LoginOperation) -> Result<()> {
    let db = database(broker).map_err(|_| anyhow::anyhow!("shared store unavailable"))?;
    if op.kind == LoginKind::Add
        && op.account_id.is_none()
        && let AddAdmission::Refused(reason) = db.login_admit_add(op).await?
    {
        op.payload.error = Some(reason.into());
        if matches!(reason, "account_identity_unresolved" | "login_canceled") {
            db.login_save(op, LoginPhase::Rejected).await?;
            if reason == "account_identity_unresolved" {
                let reporter = op.holder.clone();
                record_login_failure(broker, op, &reporter, false)
                    .await
                    .map_err(|_| anyhow::anyhow!("login failure report unavailable"))?;
            }
        } else {
            op.payload.candidate = None;
            db.login_save(op, LoginPhase::Failed).await?;
            eprintln!(
                "{}",
                json!({"operation":"login_add","stage":"admission","reason":reason})
            );
            broker.record_failure(
                "relogin_failed",
                "relogin_add_admission",
                StatusCode::CONFLICT,
            );
        }
        return Ok(());
    }
    broker.verify_shared_renewal(op).await
}
