//! Server startup hydration, owner recovery, background loops, and graceful shutdown.

use super::*;

async fn hydrate_accounts(
    state: &Path,
    key: &Path,
    central: &CentralStore,
) -> Result<std::collections::BTreeSet<String>> {
    let mut quarantined = std::collections::BTreeSet::new();
    let identities = if central.is_shared() {
        Some(central.retained_identities().await?)
    } else {
        None
    };
    for record in central.list_accounts().await? {
        let account_vault: Vault = serde_json::from_value(record.vault.clone())?;
        vault::validate_auth(&account_vault.auth)?;
        let id = account_key(&account_vault.user, &account_vault.alias);
        let account_state = state.join("accounts").join(&id);
        let replace = if account_state.join("vault.enc").exists() {
            let local = vault::load(&account_state, key)?;
            let baseline = match RefreshOwner::read_shared_revision(&account_state) {
                Ok(revision) => Some(revision.unwrap_or(local.revision)),
                Err(_) => {
                    quarantined.insert(id.clone());
                    eprintln!(
                        "{}",
                        json!({"operation":"account_reconcile","stage":"startup","reason":"shared_revision_unreadable"})
                    );
                    None
                }
            };
            let renewed = if let Some(baseline) = baseline {
                identities.is_some()
                    && account_vault.verified
                    && !account_vault.import_rejected
                    && record.revision > baseline
                    && central
                        .login_completed_after(&record.account_id, baseline, record.revision)
                        .await?
            } else {
                false
            };
            let home = account_state.join("runtime");
            let advance = local.revision < record.revision || renewed;
            if let Some(identities) = identities.as_ref() {
                let agreement = (|| -> Result<()> {
                    let identity = identities
                        .get(&record.account_id)
                        .context("shared identity missing")?;
                    identity.validate(&local.auth)?;
                    identity.validate(&account_vault.auth)?;
                    if home.try_exists()? {
                        identity.validate(&retained_auth(&home)?)?;
                        if advance {
                            previous_owner_exited(&home)?;
                        }
                    }
                    Ok(())
                })();
                if agreement.is_err() {
                    quarantined.insert(id.clone());
                    eprintln!(
                        "{}",
                        json!({"operation":"account_reconcile","stage":"startup","reason":"journal_identity_unresolved"})
                    );
                    false
                } else if quarantined.contains(&id) || !advance {
                    false
                } else {
                    if renewed && home.try_exists()? {
                        store::atomic_write(
                            &home.join("auth.json"),
                            &serde_json::to_vec(&account_vault.auth)?,
                        )?;
                    }
                    true
                }
            } else {
                !quarantined.contains(&id) && advance
            }
        } else {
            true
        };
        if replace {
            store::ensure_private_dir(&account_state)?;
            vault::save(&account_state, key, &account_vault)?;
        }
    }
    Ok(quarantined)
}

pub(in super::super) fn retained_auth(home: &Path) -> Result<Value> {
    Ok(serde_json::from_slice(&vault::private_read(
        &home.join("auth.json"),
    )?)?)
}

pub(in super::super) fn definitely_not_started(home: &Path) -> bool {
    matches!(home.join("pid").try_exists(), Ok(false))
        && vault::private_read(&home.join("spawn-failed")).is_ok_and(|v| v == b"not-started")
}

pub(in super::super) fn previous_owner_exited(home: &Path) -> Result<()> {
    if !home.try_exists()? {
        return Ok(());
    }
    if definitely_not_started(home) {
        return Ok(());
    }
    let pid_evidence = (|| -> Result<()> {
        let process: super::super::process::Process =
            serde_json::from_slice(&vault::private_read(&home.join("pid"))?)?;
        if process.alive()? {
            bail!("previous credential owner still exists");
        }
        Ok(())
    })();
    if pid_evidence.is_ok() {
        return pid_evidence;
    }
    if let Some(state) = home.parent()
        && relogin::verifier_parent_exited(state)?
    {
        return Ok(());
    }
    pid_evidence
}

pub(in super::super) fn prepare_owner(
    state: &Path,
    key: &Path,
    read_only: bool,
) -> Result<RefreshOwner> {
    let vault = vault::load(state, key)?;
    vault::validate_auth(&vault.auth)?;
    let home = state.join("runtime");
    let exists = home.try_exists()?;
    store::ensure_private_dir(&home)?;
    if exists {
        if !read_only || home.join("pid").try_exists()? {
            previous_owner_exited(&home)?;
        }
        if !home.join("auth.json").try_exists()? {
            bail!("unfinished runtime has no credentials");
        }
    } else {
        store::atomic_write(&home.join("auth.json"), &serde_json::to_vec(&vault.auth)?)?;
        store::atomic_write(&home.join("spawn-failed"), b"not-started")?;
    }
    let mut owner = RefreshOwner {
        vault,
        rpc: None,
        home,
        state: state.into(),
        key: key.into(),
        available: true,
        retryable_unavailable: false,
        retry_requires_billing: false,
        retry_started: None,
        retry_failures: 0,
        recovery_generation: 0,
        shared_revision: RefreshOwner::read_shared_revision(state)?,
        routing_refused: false,
        refresh_enabled: !read_only,
        limits: None,
        limits_observed: None,
        routing_revision: None,
        routing_observed: false,
        verification_input: None,
        import_settling: false,
        #[cfg(test)]
        retry_clock: None,
    };
    // Reconcile the latest disk credentials before any new refresh or reseeding.
    owner.snapshot()?;
    Ok(owner)
}

pub(in super::super) async fn launch_owner(
    owner: &mut RefreshOwner,
    binary: &Path,
    proof: relogin::ClearedIdentity<'_>,
) -> Result<()> {
    spawn_owner(owner, binary, proof)?;
    initialize_owner(owner).await
}

pub(super) fn spawn_owner(
    owner: &mut RefreshOwner,
    binary: &Path,
    proof: relogin::ClearedIdentity<'_>,
) -> Result<()> {
    proof.validate(owner)?;
    if !owner.vault.verified {
        owner.vault.import_rejected = false;
        owner.verification_input = Some(owner.vault.auth.clone());
        vault::save(&owner.state, &owner.key, &owner.vault)?;
    }
    let failed = owner.home.join("spawn-failed");
    // Neither a previous dead PID nor a previous failed start proves anything about
    // the next child. Invalidate both records durably before attempting spawn.
    for evidence in [&failed, &owner.home.join("pid")] {
        if evidence.try_exists()? {
            std::fs::remove_file(evidence)?;
        }
    }
    store::sync_directory(&owner.home)?;
    let rpc = match Rpc::spawn_refresh(binary, &owner.home, proof) {
        Ok(rpc) => rpc,
        Err(error) => {
            // Rpc::spawn only returns errors before a Codex process has successfully started.
            store::atomic_write(&failed, b"not-started")?;
            return Err(error);
        }
    };
    owner.rpc = Some(rpc);
    let pid = owner.rpc.as_ref().context("missing owner")?.pid()?;
    store::atomic_write(
        &owner.home.join("pid"),
        &serde_json::to_vec(&super::super::process::Process::capture(pid)?)?,
    )?;
    Ok(())
}

async fn launch_startup_owner(
    owner: &mut RefreshOwner,
    binary: &Path,
    imports: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<()> {
    let proof = relogin::identity_inventory(&owner.state, &owner.key, &owner.home)
        .clear_for_launch(owner, relogin::AdmissionKind::Restore, imports)?;
    launch_owner(owner, binary, proof).await?;
    owner.refresh_enabled = true;
    owner.available = true;
    Ok(())
}

fn recovery_interval() -> std::time::Duration {
    #[cfg(debug_assertions)]
    if let Some(milliseconds) = std::env::var("CENTRAL_TEST_RECOVERY_INTERVAL_MS")
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return std::time::Duration::from_millis(milliseconds);
    }
    std::time::Duration::from_secs(60)
}

/// Configuration for starting the multi-user account server.
pub struct ServeConfig<'a> {
    pub state: &'a Path,
    pub key: &'a Path,
    pub address: SocketAddr,
    pub binary: &'a Path,
    pub read_only: bool,
    pub public_url: &'a str,
    pub sso_config: Option<&'a Path>,
    pub metrics_token_file: Option<&'a Path>,
}

struct RecoveredOwners {
    owners: Owners,
    recovery_failures: usize,
    ownership_unresolved: bool,
}

#[derive(Default)]
struct StartupInventory {
    owners: Owners,
    recovery_failures: usize,
    ownership_unresolved: bool,
    replacements_blocked: bool,
    conflicting_journals: Vec<Value>,
    repairing: BTreeSet<String>,
}

fn fenced_owner_placeholder(account_vault: Vault, entry_path: PathBuf, key: &Path) -> RefreshOwner {
    RefreshOwner {
        vault: account_vault,
        rpc: None,
        home: entry_path.join("runtime"),
        state: entry_path,
        key: key.into(),
        available: false,
        retryable_unavailable: false,
        retry_requires_billing: false,
        retry_started: None,
        retry_failures: 0,
        recovery_generation: 0,
        shared_revision: None,
        routing_refused: true,
        refresh_enabled: false,
        limits: None,
        limits_observed: None,
        routing_revision: None,
        routing_observed: false,
        verification_input: None,
        import_settling: false,
        #[cfg(test)]
        retry_clock: None,
    }
}

async fn inventory_startup_account(
    config: &ServeConfig<'_>,
    central: Option<&CentralStore>,
    hydration_quarantines: &BTreeSet<String>,
    startup_lifecycles: &BTreeMap<String, super::super::storage::AccountState<i64>>,
    entry: std::fs::DirEntry,
    state: &mut StartupInventory,
) -> Result<()> {
    let inventory =
        relogin::identity_inventory(&entry.path(), config.key, &entry.path().join("runtime"));
    let journal_conflicts = inventory.journal_conflicts();
    let mut stopped = inventory.runtime == relogin::ProcessState::Stopped;
    match inventory.candidates {
        Ok(candidates) => state
            .conflicting_journals
            .extend(candidates.into_iter().map(|c| c.auth)),
        Err(_) => {
            state.replacements_blocked = true;
            state.ownership_unresolved = true;
        }
    }
    if matches!(
        startup_lifecycles.get(entry.file_name().to_string_lossy().as_ref()),
        Some(super::super::storage::AccountState::Removed)
    ) {
        if !stopped {
            stopped = super::super::removal::stop_retained_runtime(&entry.path().join("runtime"))
                .await
                .is_ok();
        }
        // Exclusion is not proof that retained login or journal evidence
        // cannot overlap another account. Keep incomplete inventory fenced.
        if !stopped || journal_conflicts {
            state.replacements_blocked = true;
            state.ownership_unresolved = true;
        }
        return Ok(());
    }
    let account_vault = match inventory.saved {
        Ok(v)
            if entry.file_type()?.is_dir()
                && entry.file_name() == account_key(&v.user, &v.alias).as_str() =>
        {
            v
        }
        _ => {
            state.recovery_failures += 1;
            state.ownership_unresolved = true;
            state.replacements_blocked |= !stopped;
            match inventory.journal {
                Ok(Some(auth)) => state.conflicting_journals.push(auth),
                Ok(None) => {}
                Err(_) => state.replacements_blocked = true,
            }
            return Ok(());
        }
    };
    let repair = relogin::recover(&entry.path(), config.key);
    if repair.is_err() {
        state.replacements_blocked = true;
        state.ownership_unresolved = true;
    }
    let repair = repair.unwrap_or_default();
    let pending = !account_vault.verified && !repair.verify;
    let id = account_key(&account_vault.user, &account_vault.alias);
    if repair.verify {
        state.repairing.insert(id.clone());
    }
    let prepared = if hydration_quarantines.contains(&id) {
        Err(anyhow::anyhow!("shared hydration identity unresolved"))
    } else {
        // Shared-store replicas hydrate credentials without starting a native
        // refresh owner. The token path acquires the account's database lease
        // before launching one, including its initialize call.
        prepare_owner(
            &entry.path(),
            config.key,
            config.read_only || pending || central.is_some(),
        )
    };
    let mut owner = match prepared {
        Ok(o) => o,
        Err(_) => {
            state.recovery_failures += 1;
            fenced_owner_placeholder(account_vault, entry.path(), config.key)
        }
    };
    if pending || repair.blocked || ((config.read_only || central.is_some()) && repair.verify) {
        owner.available = false;
    }
    // Use the same complete identity inventory as live import and renewal.
    if journal_conflicts {
        state.replacements_blocked |= !stopped;
        match inventory.journal {
            Ok(Some(auth)) if stopped => {
                state.conflicting_journals.push(owner.vault.auth.clone());
                state.conflicting_journals.push(auth);
            }
            _ => state.ownership_unresolved = true,
        }
    }
    let identity = AccountIndex {
        user: owner.vault.user.clone(),
        alias: owner.vault.alias.trim().into(),
    };
    state
        .owners
        .insert(id, (identity, Arc::new(Mutex::new(owner))));
    Ok(())
}

async fn recover_startup_owners(
    config: &ServeConfig<'_>,
    central: Option<&CentralStore>,
    hydration_quarantines: &BTreeSet<String>,
    startup_import: &tokio::sync::MutexGuard<'_, ()>,
) -> Result<RecoveredOwners> {
    let mut state = StartupInventory::default();
    let startup_lifecycles = if let Some(central) = central {
        let ids = std::fs::read_dir(config.state.join("accounts"))?
            .map(|entry| entry.map(|e| e.file_name().to_string_lossy().into_owned()))
            .collect::<std::io::Result<Vec<_>>>()?;
        central.account_lifecycles(&ids).await?
    } else {
        BTreeMap::new()
    };
    // Finish interrupted renames first: the inventory below requires each
    // directory name to match its vault alias.
    if super::super::rename::recover(config.state, config.key).is_err() {
        state.replacements_blocked = true;
        state.ownership_unresolved = true;
    }
    // Resolve all durable commits before inventorying quarantines from other accounts.
    for entry in std::fs::read_dir(config.state.join("accounts"))? {
        let entry = entry?;
        if matches!(
            startup_lifecycles.get(entry.file_name().to_string_lossy().as_ref()),
            Some(super::super::storage::AccountState::Removed)
        ) {
            continue;
        }
        if relogin::recover(&entry.path(), config.key).is_err() {
            state.replacements_blocked = true;
            state.ownership_unresolved = true;
        }
    }
    // A saved new-account grant fences every owner it overlaps until its
    // admission resumes. An unidentified login child can hold any identity.
    match relogin::add::recover(config.state, config.key) {
        Ok(reserved) => state.conflicting_journals.extend(reserved),
        Err(_) => {
            state.replacements_blocked = true;
            state.ownership_unresolved = true;
        }
    }
    for entry in std::fs::read_dir(config.state.join("accounts"))? {
        inventory_startup_account(
            config,
            central,
            hydration_quarantines,
            &startup_lifecycles,
            entry?,
            &mut state,
        )
        .await?;
    }
    // Inventory every retained runtime before starting replacements. An unresolved
    // process could hold any seat, so do not launch against incomplete evidence.
    for (_, owner) in state.owners.values() {
        let mut owner = owner.lock().await;
        if state.replacements_blocked
            || (!state
                .repairing
                .contains(&account_key(&owner.vault.user, &owner.vault.alias))
                && state.conflicting_journals.iter().any(|auth| {
                    // This is an overlap fence, not permission to replace auth.
                    // Missing or contradictory UID evidence cannot free a seat
                    // whose workspace and subject already agree.
                    overlaps(&owner.vault.auth, auth)
                }))
        {
            owner.available = false;
            continue;
        }
        if owner.available
            && owner.refresh_enabled
            && !state
                .repairing
                .contains(&account_key(&owner.vault.user, &owner.vault.alias))
            && launch_startup_owner(&mut owner, config.binary, startup_import)
                .await
                .is_err()
        {
            owner.available = false;
            state.recovery_failures += 1;
        }
        if owner.available
            && owner.refresh_enabled
            && relogin::needs_verification(&owner.state)?
            && relogin::verify_replacement(&mut owner, config.binary, startup_import)
                .await
                .is_err()
        {
            owner.available = false;
            state.recovery_failures += 1;
        }
    }
    Ok(RecoveredOwners {
        owners: state.owners,
        recovery_failures: state.recovery_failures,
        ownership_unresolved: state.ownership_unresolved,
    })
}

async fn seed_central_registry(
    state: &Path,
    central: Option<&CentralStore>,
) -> Result<Option<Arc<std::sync::RwLock<RegistryState>>>> {
    let Some(central) = central else {
        return Ok(None);
    };
    // Convert the phase-two array snapshot to entity rows once. After
    // this point authorization and mutations use only per-entity rows;
    // no pod can replace the shared registry with its local array.
    let existing_users = central
        .load_registry_entity_revisions("users")
        .await?
        .into_iter()
        .map(|(id, _, _)| id)
        .collect::<BTreeSet<_>>();
    for user in users(state).unwrap_or_default() {
        if !existing_users.contains(&user.id) {
            central
                .save_registry_entity_cas("users", &user.id, &serde_json::to_vec(&user)?, None)
                .await?;
        }
    }
    for device in vault::devices(state).unwrap_or_default() {
        // Insert-only CAS preserves an existing central row without
        // reading a cross-tenant device snapshot during startup.
        let _ = central
            .save_device_entity_cas(
                &device.tenant,
                &device.id,
                &serde_json::to_vec(&device)?,
                None,
            )
            .await?;
    }
    let users = central_registry_users(central).await?;
    Ok(Some(Arc::new(std::sync::RwLock::new(RegistryState {
        users,
        // PostgreSQL device authorization is queried per request.
        devices: Vec::new(),
    }))))
}

async fn probe_browser_sessions(
    central: Option<&CentralStore>,
    sso_configured: bool,
) -> Result<bool> {
    let available = match central.filter(|s| s.is_shared() && sso_configured) {
        Some(store) => match store.browser_sessions_ready().await {
            Ok(available) => available,
            Err(error) => {
                eprintln!(
                    "{}",
                    json!({"operation":"browser_sessions", "stage":"startup", "reason":"browser_sessions_probe_failed", "error":format!("{error:#}")})
                );
                return Err(error.context("browser session startup probe failed"));
            }
        },
        None => true,
    };
    if !available {
        eprintln!(
            "{}",
            json!({"operation":"browser_sessions", "stage":"startup", "reason":"browser_sessions_unavailable"})
        );
    }
    Ok(available)
}

fn validate_metrics_token_file(metrics_token_file: Option<&Path>) -> Result<()> {
    // Keep legacy launch-file validation until SAW-13160 retires deployment wiring.
    if let Some(path) = metrics_token_file {
        let bytes = vault::private_read(path)?;
        let token = std::str::from_utf8(&bytes)
            .context("metrics token must contain UTF-8 text")?
            .trim();
        if token.len() < 32 || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
            bail!("metrics token must contain at least 32 visible ASCII characters");
        }
    }
    Ok(())
}

async fn spawn_login_holder_heartbeat(
    broker: &AccountServer,
    mut holder_stop_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<Option<tokio::task::JoinHandle<()>>> {
    let Some(shared) = broker.central.as_ref() else {
        return Ok(None);
    };
    let initial_holder = broker.login_holder();
    shared.login_register_holder(&initial_holder).await?;
    let holder_store = shared.clone();
    let holder_broker = broker.clone();
    Ok(Some(tokio::spawn(async move {
        let mut last_renewal = std::time::Instant::now();
        let mut holder_id = initial_holder;
        loop {
            tokio::select! {
                _ = &mut holder_stop_rx => break,
                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {
                    let renewed = holder_store.login_renew_holder(&holder_id).await;
                    if holder_renewal_lost(&renewed, last_renewal.elapsed()) {
                        holder_broker.login_holder_live.store(false, Ordering::Release);
                        let error = match renewed {
                            Err(error) => format!("{error:#}"),
                            _ => "login holder incarnation expired".into(),
                        };
                        eprintln!("{}", json!({"operation":"login_holder","stage":"heartbeat","reason":"lease_lost","error":error}));
                        holder_broker.record_failure("relogin_failed", "login_holder", StatusCode::SERVICE_UNAVAILABLE);
                        loop {
                            tokio::select! {
                                _ = &mut holder_stop_rx => return,
                                _ = tokio::time::sleep(std::time::Duration::from_secs(5)) => {}
                            }
                            let replacement = instance_holder_id();
                            match holder_store.login_register_holder(&replacement).await {
                                Ok(()) => {
                                    // Give up the abandoned incarnation now, so other
                                    // replicas can recover its operations at once.
                                    if let Err(error) = holder_store.login_release_holder(&holder_id).await {
                                        eprintln!("{}", json!({"operation":"login_holder","stage":"heartbeat","reason":"abandoned_release_failed","error":format!("{error:#}")}));
                                    }
                                    holder_broker.replace_login_holder(replacement.clone());
                                    holder_id = replacement;
                                    last_renewal = std::time::Instant::now();
                                    holder_broker.login_holder_live.store(true, Ordering::Release);
                                    eprintln!("{}", json!({"operation":"login_holder","stage":"heartbeat","reason":"lease_recovered"}));
                                    break;
                                }
                                Err(error) => {
                                    eprintln!("{}", json!({"operation":"login_holder","stage":"heartbeat","reason":"lease_recovery_retry","error":format!("{error:#}")}));
                                }
                            }
                        }
                        continue;
                    }
                    match renewed {
                        Ok(true) => last_renewal = std::time::Instant::now(),
                        Ok(false) => {}
                        Err(error) => {
                            eprintln!("{}", json!({"operation":"login_holder","stage":"heartbeat","reason":"lease_renewal_retry","error":format!("{error:#}")}));
                        }
                    }
                }
            }
        }
    })))
}

fn spawn_background_recovery(broker: &AccountServer) -> tokio::task::JoinHandle<()> {
    let recovery_broker = broker.clone();
    tokio::spawn(async move {
        if !recovery_broker.background_recovery {
            return;
        }
        loop {
            if recovery_broker.stopping.load(Ordering::Acquire) {
                break;
            }
            tokio::select! {
                _ = recovery_broker.recovery_stop.notified() => break,
                _ = tokio::time::sleep(recovery_interval()) => {
                    if recovery_broker.stopping.load(Ordering::Acquire) {
                        break;
                    }
                    recover_unhealthy_owners(&recovery_broker).await;
                }
            }
        }
    })
}

async fn shutdown_owners_and_holder(
    broker: &AccountServer,
    recovery_task: tokio::task::JoinHandle<()>,
    holder_task: Option<tokio::task::JoinHandle<()>>,
    holder_stop: tokio::sync::oneshot::Sender<()>,
) -> Result<()> {
    broker.recovery_stop.notify_one();
    let _ = recovery_task.await;
    let _drain = broker.work.clone().acquire_many_owned(128).await?;
    let owners: Vec<_> = broker
        .owners
        .read()
        .await
        .values()
        .map(|(_, owner)| owner.clone())
        .collect();
    let tasks = owners.into_iter().map(|owner| async move {
        let mut owner = owner.lock().await;
        if !owner.available && owner.rpc.is_none() {
            return Ok(());
        }
        if let Some(rpc) = owner.rpc.as_mut() {
            rpc.shutdown().await?;
        }
        owner.snapshot()?;
        // Retain the process incarnation as evidence. A dead incarnation cannot block restart.
        Ok::<(), anyhow::Error>(())
    });
    for result in futures::future::join_all(tasks).await {
        result?;
    }
    if let Some(task) = holder_task {
        let _ = holder_stop.send(());
        task.await.context("login holder heartbeat task failed")?;
        if let Some(shared) = broker.central.as_ref() {
            let holder_id = broker.login_holder();
            shared.login_release_holder(&holder_id).await?;
        }
    }
    Ok(())
}

pub async fn serve(config: ServeConfig<'_>) -> Result<()> {
    transport::origin(config.public_url)?;
    if !config.address.ip().is_loopback()
        && reqwest::Url::parse(config.public_url)?.scheme() != "https"
    {
        bail!("network listener requires an HTTPS ingress origin");
    }
    let _lock = vault::lock(config.state, "owner.lock")?;
    // Login records are replica-local; a shared store cannot resume or retire
    // them, so it refuses to start beside one rather than strand its account.
    if super::super::storage::StoreMode::from_env()? != super::super::storage::StoreMode::File
        && (relogin::add::pending_logins(config.state)?
            || super::super::rename::pending(config.state)?)
    {
        bail!(
            "pending server login or rename operations exist; finish pending logins in file mode before switching storage"
        );
    }
    let configured = super::super::storage::runtime_store(config.state, config.key).await?;
    // File mode deliberately keeps the central store detached: the existing
    // vault remains the authoritative local path with no token-request cost.
    let central = match configured {
        CentralStore::File(_) => None,
        store => Some(store),
    };
    let hydration_quarantines = if let Some(central) = central.as_ref() {
        central.require_identity_ready().await?;
        hydrate_accounts(config.state, config.key, central).await?
    } else {
        Default::default()
    };
    let listener = tokio::net::TcpListener::bind(config.address).await?;
    users(config.state)?;
    vault::devices(config.state)?;
    let sso = match config.sso_config {
        Some(path) => Some(Arc::new(
            enrollment::Sso::load(path, config.public_url).await?,
        )),
        None if config.address.ip().is_loopback() => None,
        None => bail!("network server requires company SSO configuration"),
    };
    let imports = Arc::new(Mutex::new(()));
    let startup_import = imports.lock().await;
    let recovered = recover_startup_owners(
        &config,
        central.as_ref(),
        &hydration_quarantines,
        &startup_import,
    )
    .await?;
    drop(startup_import);
    let registry = seed_central_registry(config.state, central.as_ref()).await?;
    let holder = instance_holder_id();
    let browser_sessions_available =
        probe_browser_sessions(central.as_ref(), sso.is_some()).await?;
    validate_metrics_token_file(config.metrics_token_file)?;
    let broker = AccountServer {
        activity: Arc::default(),
        state: config.state.into(),
        key: config.key.into(),
        binary: config.binary.into(),
        read_only: config.read_only,
        ownership_unresolved: Arc::new(AtomicBool::new(recovered.ownership_unresolved)),
        owners: Arc::new(RwLock::new(recovered.owners)),
        imports,
        sso,
        browser_sessions_available,
        browser_logins_enabled: std::env::var("CODEXCTL_CENTRAL_BROWSER_LOGINS")
            .is_ok_and(|v| v == "1"),
        browser_remove_enabled: std::env::var("CODEXCTL_CENTRAL_BROWSER_REMOVE")
            .is_ok_and(|v| v == "1"),
        browser_resets_enabled: std::env::var("CODEXCTL_CENTRAL_BROWSER_RESETS")
            .is_ok_and(|v| v == "1"),
        reset_reader: super::super::resets::Reader::new()?,
        catalog: Arc::new(catalog::Reader::new()?),
        failures: Arc::new(StdMutex::new(
            [
                "owner_unavailable",
                "catalog_owner_unavailable",
                "reset_read_failed",
                "reset_redeem_failed",
                "reset_rejected",
                "reset_auth_rejected",
                "catalog_usage_failed",
                "catalog_usage_timeout",
                "live_session_failed",
                "catalog_task_failed",
                "persistence_failed",
                "registry_unavailable",
                "registry_busy",
                "import_unavailable",
                "recovery_failed",
            ]
            .into_iter()
            .map(|r| (r, Failure::default()))
            .collect(),
        )),
        relay_metrics: Arc::new(StdMutex::new(RelayMetrics::default())),
        outcomes: crate::outcomes::Outcomes::with_stop_log(|line| eprintln!("{line}")),
        work: Arc::new(Semaphore::new(128)),
        session_writes: Arc::new(Semaphore::new(32)),
        stopping: Arc::new(AtomicBool::new(false)),
        recovery_stop: Arc::new(tokio::sync::Notify::new()),
        background_recovery: background_recovery_enabled(),
        relogins: Arc::new(StdMutex::new(BTreeMap::new())),
        settlements: Arc::default(),
        shared_login_workers: Arc::new(StdMutex::new(Default::default())),
        holder_id: holder.clone(),
        login_holder: Arc::new(StdMutex::new(holder)),
        login_holder_live: Arc::new(AtomicBool::new(true)),
        registry,
        central,
    };
    let (holder_stop, holder_stop_rx) = tokio::sync::oneshot::channel();
    let holder_task = spawn_login_holder_heartbeat(&broker, holder_stop_rx).await?;
    for _ in 0..recovered.recovery_failures {
        broker.record_failure(
            "recovery_failed",
            "startup",
            StatusCode::SERVICE_UNAVAILABLE,
        );
    }
    let recovery_task = spawn_background_recovery(&broker);
    let app =
        enrollment::routes(api_routes().merge(super::super::dashboard::routes(config.public_url)))
            .layer(DefaultBodyLimit::max(1024 * 1024))
            .layer(middleware::from_fn_with_state(broker.clone(), observe))
            .with_state(broker.clone());
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    println!("{}", json!({"listening":listener.local_addr()?}));
    let stopping = broker.stopping.clone();
    let recovery_stop = broker.recovery_stop.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            #[cfg(unix)]
            {
                tokio::select! {_=term.recv()=>{},_=tokio::signal::ctrl_c()=>{}}
                stopping.store(true, Ordering::Release);
                recovery_stop.notify_one();
            }
            #[cfg(not(unix))]
            {
                let _ = tokio::signal::ctrl_c().await;
                stopping.store(true, Ordering::Release);
                recovery_stop.notify_one();
            }
        })
        .await?;
    shutdown_owners_and_holder(&broker, recovery_task, holder_task, holder_stop).await
}

fn background_recovery_enabled() -> bool {
    std::env::var("CODEXCTL_CENTRAL_BACKGROUND_RECOVERY")
        .ok()
        .is_some_and(|value| {
            matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "1" | "true" | "yes" | "on"
            )
        })
}
