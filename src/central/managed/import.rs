//! Account import admission, duplicate/journal settlement, and vault upsert.

use super::*;

pub(super) async fn import(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
    body: Result<Json<Import>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, HttpError> {
    let device = broker.authorize(&headers).await?;
    let Json(input) = body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    normalize_alias(&input.alias)
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_alias"))?;
    store::validate_label(input.label.as_deref().unwrap_or(""))
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_label"))?;
    vault::validate_auth(&input.auth)
        .map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_auth"))?;
    // Only admitted imports continue on disconnect. Waiting handlers retain no
    // detached task; settlement can inherit this same permit after admission.
    let permit = broker
        .work
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping"))?;
    let worker = broker.clone();
    let result =
        tokio::spawn(async move { worker.import_account(permit, &device.user, input).await })
            .await
            .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "import_unavailable"))??;
    Ok(([("cache-control", "no-store")], Json(result)).into_response())
}

impl AccountServer {
    pub(super) fn storage_admission_failure(&self, error: anyhow::Error) -> HttpError {
        if error.is::<super::super::storage::AccountRemoved>() {
            return self.error(StatusCode::NOT_FOUND, "account_removed");
        }
        match error.downcast_ref::<super::super::storage::identity::IdentityDenied>() {
            Some(denied) => self.error(StatusCode::CONFLICT, denied.reason()),
            None => self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"),
        }
    }

    async fn lock_import_owner<'a>(
        &self,
        owner: &'a Mutex<RefreshOwner>,
    ) -> Result<tokio::sync::MutexGuard<'a, RefreshOwner>, HttpError> {
        // Admission audits every local journal, including possible identity
        // changes. Refuse an unstable inventory instead of holding imports
        // while waiting for native work; existing accounts can still serve.
        let owner = if self.shared_store().is_some() {
            owner
                .try_lock()
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_in_progress"))?
        } else {
            owner.lock().await
        };
        if owner.import_settling {
            return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "refresh_in_progress"));
        }
        Ok(owner)
    }

    pub(super) async fn import_account(
        &self,
        permit: tokio::sync::OwnedSemaphorePermit,
        user: &str,
        input: Import,
    ) -> Result<Account, HttpError> {
        // Lock order is imports, then RefreshOwner. Token requests take the same
        // imports guard before locking their selected RefreshOwner.
        let import_guard = self.imports.lock().await;
        self.import_account_locked(&import_guard, permit, user, input)
            .await
    }

    async fn resolve_import_target(
        &self,
        user: &str,
        input: &mut Import,
    ) -> Result<String, HttpError> {
        input.alias = normalize_alias(&input.alias)
            .map_err(|_| self.error(StatusCode::BAD_REQUEST, "invalid_alias"))?
            .to_owned();
        let resolved = self
            .resolve_alias(user, &input.alias)
            .await?
            .map(|(key, _)| key);
        if resolved.is_none()
            && super::super::rename::renamed_to(&self.state, user, &input.alias)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
                .is_some()
        {
            return Err(self.error(StatusCode::CONFLICT, "alias_renamed"));
        }
        if let Some(central) = self.shared_store()
            && central
                .renamed_alias(user, &input.alias)
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
                .is_some()
        {
            return Err(self.error(StatusCode::CONFLICT, "alias_renamed"));
        }
        let id = resolved.unwrap_or_else(|| account_key(user, &input.alias));
        if let Some(central) = self.shared_store() {
            central
                .check_import_identity(&id, &input.auth)
                .await
                .map_err(|error| match error {
                    super::super::storage::identity::IdentityCheckError::Denied(denied) => {
                        self.error(StatusCode::CONFLICT, denied.reason())
                    }
                    super::super::storage::identity::IdentityCheckError::Other(_) => {
                        self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                    }
                })?;
        }
        if self.read_only {
            return Err(self.error(StatusCode::CONFLICT, "verification_requires_refresh"));
        }
        if self.stopping.load(Ordering::Acquire) {
            return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping"));
        }
        if self.ownership_unresolved.load(Ordering::Acquire) {
            return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"));
        }
        Ok(id)
    }

    /// Inventory journals before filtering by a vault identity. A failed refresh
    /// can leave a different seat in the journal while its vault stays unchanged.
    async fn audit_existing_owner_journals(&self, owners: &Owners) -> Result<(), HttpError> {
        for (_, owner) in owners.values() {
            let mut owner = self.lock_import_owner(owner).await?;
            let inventory = async {
                let inventory = relogin::identity_inventory(
                    &owner.state,
                    &self.key,
                    &owner.state.join("runtime"),
                );
                inventory
                    .saved
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                inventory
                    .journal
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                inventory
                    .candidates
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("{e}"))?;
                if !inventory.journal_conflicts() {
                    return Ok(());
                }
                // Settle before trusting a conflicting journal, then inventory it
                // again through the same reader used by renewal and startup.
                owner.available = false;
                if let Some(rpc) = owner.rpc.as_mut() {
                    // A nonzero status is still a confirmed stopped owner.
                    // Unknown request completion or process exit remains fenced.
                    rpc.settle_and_stop().await?;
                } else {
                    previous_owner_exited(&owner.home)?;
                }
                owner.rpc = None;
                let settled = relogin::identity_inventory(
                    &owner.state,
                    &self.key,
                    &owner.state.join("runtime"),
                );
                if settled.runtime != relogin::ProcessState::Stopped {
                    bail!("conflicting owner did not stop");
                }
                settled.saved?;
                settled.journal?.context("missing conflicting journal")?;
                Ok::<(), anyhow::Error>(())
            }
            .await;
            if inventory.is_err() {
                self.ownership_unresolved.store(true, Ordering::Release);
                return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"));
            }
        }
        Ok(())
    }

    async fn settle_unverified_duplicate_owners(
        &self,
        owners: &Owners,
        id: &str,
        auth: &Value,
    ) -> Result<(), HttpError> {
        for (key, (_, owner)) in owners {
            if key == id {
                continue;
            }
            let mut owner = self.lock_import_owner(owner).await?;
            let same = vault::account(&owner.vault.auth).ok() == vault::account(auth).ok()
                && api::token_subject(vault::token(&owner.vault.auth).unwrap_or(""))
                    == api::token_subject(vault::token(auth).unwrap_or(""));
            if !same || owner.vault.verified {
                continue;
            }
            // Settle an unverified refresh process before the shared admission
            // rule decides whether another migration can claim its identity.
            if let Some(rpc) = owner.rpc.as_mut() {
                rpc.shutdown().await.map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                })?;
            } else {
                previous_owner_exited(&owner.home).map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                })?;
            }
            owner.available = false;
            if owner
                .home
                .try_exists()
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"))?
            {
                owner
                    .snapshot()
                    .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"))?;
            }
        }
        Ok(())
    }

    async fn clear_import_admission(
        &self,
        selected: &Path,
        auth: &Value,
    ) -> Result<bool, HttpError> {
        let identities =
            if let Some(central) = self.shared_store() {
                Some(central.retained_identities().await.map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?)
            } else {
                None
            };
        let cleared = if let Some(identities) = identities.as_ref() {
            relogin::clear_shared_registry(
                &self.state.join("accounts"),
                &self.key,
                selected,
                auth,
                relogin::AdmissionKind::Migration,
                identities,
            )
        } else {
            relogin::clear_registry(
                &self.state.join("accounts"),
                &self.key,
                selected,
                auth,
                relogin::AdmissionKind::Migration,
            )
        };
        cleared
            .map(|admission| admission.quarantine_repair)
            .map_err(|error| match error {
                relogin::AdmissionError::Denied(relogin::AdmissionDenied::Reserved) => {
                    self.error(StatusCode::CONFLICT, "relogin_reserved")
                }
                relogin::AdmissionError::Denied(relogin::AdmissionDenied::Owned) => {
                    self.error(StatusCode::CONFLICT, "account_already_owned")
                }
                relogin::AdmissionError::Denied(relogin::AdmissionDenied::IdentityConflict) => {
                    self.error(StatusCode::CONFLICT, "alias_identity_conflict")
                }
                relogin::AdmissionError::Denied(relogin::AdmissionDenied::Unsettled) => {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
                }
                relogin::AdmissionError::Storage(_) => {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed")
                }
            })
    }

    /// Retire an existing live owner for `id`, or return its verified summary
    /// immediately when local file mode already holds a healthy owner.
    async fn retire_existing_import_owner(
        &self,
        owner: &Arc<Mutex<RefreshOwner>>,
        auth: &Value,
        quarantine_repair: bool,
    ) -> Result<Option<Account>, HttpError> {
        let mut owner = self.lock_import_owner(owner).await?;
        let original_uid = api::token_identity(vault::token(&owner.vault.auth).unwrap_or(""))
            .and_then(|identity| identity.user_id);
        let incoming_uid = api::token_identity(vault::token(auth).unwrap_or(""))
            .and_then(|identity| identity.user_id);
        if vault::account(&owner.vault.auth).ok() != vault::account(auth).ok()
            || api::token_subject(vault::token(&owner.vault.auth).unwrap_or(""))
                != api::token_subject(vault::token(auth).unwrap_or(""))
            || matches!((&original_uid, &incoming_uid), (Some(a), Some(b)) if a != b)
        {
            return Err(self.error(StatusCode::CONFLICT, "alias_identity_conflict"));
        }
        if self.background_recovery
            && owner.retryable_unavailable
            && owner.retry_failures < 3
            && !owner.routing_refused
        {
            return Err(self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"));
        }
        if owner.vault.verified
            && owner.available
            && !quarantine_repair
            && self.shared_store().is_none()
        {
            // A retained proof owns the grant, but cannot establish current
            // routing or billing eligibility after a restart or policy change.
            owner
                .tokens(TokenRequest {
                    billing: true,
                    ..Default::default()
                })
                .await
                .map_err(|e| self.owner_failure(e))?;
            return Ok(Some(account_summary(&owner)));
        }
        if owner.rpc.as_mut().is_some_and(Rpc::process_exited) {
            owner.rpc.take();
        } else if let Some(rpc) = owner.rpc.as_mut() {
            rpc.shutdown()
                .await
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        } else {
            previous_owner_exited(&owner.home)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?;
        }
        if owner
            .home
            .try_exists()
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
        {
            owner
                .snapshot()
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
        }
        if self.shared_store().is_some() {
            // Requests may already hold this Arc while waiting for imports.
            // Retire it before replacement so an orphan cannot reenter the
            // holder's lease or be reopened by an older recovery task.
            owner.fence(false);
        }
        Ok(None)
    }

    async fn save_import_credential_record(&self, saved: &Vault) -> Result<(), HttpError> {
        let owner_record = CredentialRecord {
            account_id: account_key(&saved.user, &saved.alias),
            user_id: Some(saved.user.clone()),
            alias: saved.alias.clone(),
            workspace: Some(
                vault::account(&saved.auth)
                    .map_err(|_| self.error(StatusCode::BAD_REQUEST, "invalid_auth"))?,
            ),
            login: vault::token(&saved.auth).ok().and_then(api::token_subject),
            vault: serde_json::to_value(saved)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?,
            revision: saved.revision.max(1),
        };
        if let Some(central) = self.central.as_ref() {
            central
                .save_account(&owner_record)
                .await
                .map_err(|error| self.storage_admission_failure(error))?;
        }
        Ok(())
    }

    async fn upsert_import_vault(
        &self,
        state: &Path,
        user: &str,
        input: Import,
    ) -> Result<(), HttpError> {
        if state
            .try_exists()
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?
        {
            let mut saved = vault::load(state, &self.key)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
            if saved.user != user
                || !normalize_alias(&saved.alias).is_ok_and(|alias| alias == input.alias)
                || vault::account(&saved.auth).ok() != vault::account(&input.auth).ok()
                || api::token_subject(vault::token(&saved.auth).unwrap_or(""))
                    != api::token_subject(vault::token(&input.auth).unwrap_or(""))
            {
                return Err(self.error(StatusCode::CONFLICT, "alias_identity_conflict"));
            }
            let original_login = api::token_identity(vault::token(&saved.auth).unwrap_or(""))
                .and_then(|i| i.user_id);
            let incoming_login = api::token_identity(vault::token(&input.auth).unwrap_or(""))
                .and_then(|i| i.user_id);
            if matches!((&original_login, &incoming_login), (Some(a), Some(b)) if a != b) {
                return Err(self.error(StatusCode::CONFLICT, "alias_identity_conflict"));
            }
            if !saved.verified && saved.import_rejected && saved.auth != input.auth {
                // A retry retains the server's learned claims. A fresh grant must
                // also preserve a known UID before replacing those credentials.
                if original_login.is_some() && original_login != incoming_login {
                    return Err(self.error(StatusCode::CONFLICT, "alias_identity_conflict"));
                }
                // The stopped owner rejected this exact grant without changing it.
                // Preserve the new input in the journal first for crash recovery.
                store::atomic_write(
                    &state.join("runtime/auth.json"),
                    &serde_json::to_vec(&input.auth)
                        .map_err(|_| self.error(StatusCode::BAD_REQUEST, "invalid_auth"))?,
                )
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
                saved.auth = input.auth;
                saved.import_rejected = false;
                saved.label = input.label;
                saved.revision = saved.revision.saturating_add(1).max(1);
                vault::save(state, &self.key, &saved).map_err(|_| {
                    self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed")
                })?;
                self.save_import_credential_record(&saved).await?;
            }
        } else {
            store::ensure_private_dir(state)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
            let vault = Vault {
                last_rotation_ms: None,
                alias: input.alias,
                tenant: "sawmills".into(),
                user: user.into(),
                auth: input.auth,
                label: input.label,
                verified: false,
                import_rejected: false,
                revision: 1,
            };
            vault::save(state, &self.key, &vault)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "persistence_failed"))?;
            self.save_import_credential_record(&vault).await?;
        }
        Ok(())
    }

    /// Import admission for a caller that already holds the imports guard, such
    /// as a server-managed new-account login that must not release it between
    /// retiring its own reservation and admission.
    pub(in super::super) async fn import_account_locked(
        &self,
        import_guard: &tokio::sync::MutexGuard<'_, ()>,
        permit: tokio::sync::OwnedSemaphorePermit,
        user: &str,
        mut input: Import,
    ) -> Result<Account, HttpError> {
        let id = self.resolve_import_target(user, &mut input).await?;
        let selected = self.state.join("accounts").join(&id);
        let owners = self.owners.read().await.clone();
        self.audit_existing_owner_journals(&owners).await?;
        self.settle_unverified_duplicate_owners(&owners, &id, &input.auth)
            .await?;
        let quarantine_repair = self.clear_import_admission(&selected, &input.auth).await?;
        if let Some((_, owner)) = owners.get(&id)
            && let Some(existing) = self
                .retire_existing_import_owner(owner, &input.auth, quarantine_repair)
                .await?
        {
            return Ok(existing);
        }
        // Keep the reservation until the prepared replacement is inserted below.
        // Validation or preparation can still fail after this owner has stopped.
        let state = self.state.join("accounts").join(&id);
        self.upsert_import_vault(&state, user, input).await?;
        let owner = Arc::new(Mutex::new(
            prepare_owner(&state, &self.key, self.read_only)
                .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?,
        ));
        let guard = owner.clone().lock_owned().await;
        // Retain ownership before initialization or any potentially uncertain refresh.
        let identity = AccountIndex {
            user: user.into(),
            alias: guard.vault.alias.trim().into(),
        };
        self.owners
            .write()
            .await
            .insert(id, (identity, owner.clone()));
        self.verify_migrated_owner(import_guard, permit, owner, guard, state)
            .await
    }
}
