//! Verification of a shared renewal after device-login candidate publication.
use super::*;
use crate::central::storage::{
    Lease,
    identity::CandidateIdentityMismatch,
    login::{LoginAuthority, LoginKind, LoginOperation, LoginPhase},
};

impl AccountServer {
    async fn check_login_authority(&self, op: &LoginOperation) -> Result<()> {
        let central = self
            .central
            .as_ref()
            .context("shared renewal needs PostgreSQL")?;
        if central.login_heartbeat(op).await? || self.stopping.load(Ordering::Acquire) {
            bail!("login canceled");
        }
        if !central.login_authority_live(op).await? {
            bail!("machine revoked");
        }
        Ok(())
    }

    async fn acquire_renewal_owner_and_lease<'a>(
        &'a self,
        central: &CentralStore,
        op: &LoginOperation,
        owner_ref: &'a Arc<Mutex<RefreshOwner>>,
    ) -> Result<(
        tokio::sync::MutexGuard<'a, ()>,
        tokio::sync::MutexGuard<'a, RefreshOwner>,
        Lease,
    )> {
        loop {
            self.check_login_authority(op).await?;
            let Ok(imports) =
                tokio::time::timeout(std::time::Duration::from_secs(1), self.imports.lock()).await
            else {
                continue;
            };
            let Ok(owner) =
                tokio::time::timeout(std::time::Duration::from_secs(1), owner_ref.lock()).await
            else {
                continue;
            };
            if let Some(lease) = central.login_account_lease(op, &self.holder_id).await? {
                return Ok((imports, owner, lease));
            }
            // Settlement needs the owner lock to publish and release its lease.
            // Unrelated account work also needs the imports lock.
            drop(owner);
            drop(imports);
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn monitor_renewal_lease(
        &self,
        central: &CentralStore,
        authority: &LoginOperation,
        lease: &Lease,
    ) -> Result<()> {
        loop {
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            if self.stopping.load(Ordering::Acquire) {
                bail!("server stopping");
            }
            if central.login_heartbeat(authority).await? {
                bail!("login canceled");
            }
            if !central.renew(lease, IMPORT_LEASE_TTL).await? {
                bail!("renewal refresh lease lost");
            }
            if !central.login_authority_live(authority).await? {
                bail!("machine revoked");
            }
        }
    }

    async fn execute_renewal_verification<'a>(
        &'a self,
        central: &CentralStore,
        op: &mut LoginOperation,
        lease: &Lease,
        imports: tokio::sync::MutexGuard<'a, ()>,
        owner_ref: &'a Arc<Mutex<RefreshOwner>>,
        owner: &mut Option<tokio::sync::MutexGuard<'a, RefreshOwner>>,
    ) -> Result<()> {
        // Settlement holds only this account's mutex. Retain that guard in
        // the outer scope so cancellation can terminate the child directly.
        drop(imports);
        {
            let held = &mut **owner.as_mut().context("renewal owner lock missing")?;
            reconcile_owner_from_central(self, held, op.account()?)
                .await
                .map_err(|_| anyhow::anyhow!("cannot reconcile renewal account"))?;
            if let Some(rpc) = held.rpc.as_mut() {
                rpc.settle_and_stop().await?;
            } else {
                previous_owner_exited(&held.home)?;
            }
            held.rpc = None;
        }
        // Release the stopped owner before reacquiring imports, preserving
        // the common imports-before-owner order without blocking other seats.
        drop(owner.take());
        let imports = self.imports.lock().await;
        *owner = Some(owner_ref.lock().await);
        let held = &mut **owner.as_mut().context("renewal owner lock missing")?;
        reconcile_owner_from_central(self, held, op.account()?)
            .await
            .map_err(|_| anyhow::anyhow!("cannot reconcile renewal account"))?;
        let candidate = op
            .payload
            .candidate
            .clone()
            .context("missing shared candidate")?;
        let identity = central.validate_login_candidate(op).await;
        if let Err(error) = identity {
            if error.is::<CandidateIdentityMismatch>() {
                op.payload.error = Some("wrong_account".into());
            }
            return Err(error);
        }
        let before = held.vault.clone();
        // A failed refresh publication can leave local evidence ahead of
        // PostgreSQL. Keep that evidence for settlement, but compare the
        // final commit against the shared revision read under this lease.
        let committed_revision = central
            .account_state(op.account()?)
            .await?
            .active()?
            .context("renewal account missing")?
            .revision;
        let identities = central.retained_identities().await?;
        let agreement = (|| -> Result<()> {
            let identity = identities
                .get(op.account()?)
                .context("shared verification identity missing")?;
            identity.validate(&held.vault.auth)?;
            identity.validate(&retained_auth(&held.home)?)
        })();
        if let Err(error) = agreement {
            held.available = false;
            held.routing_refused = true;
            held.shared_revision = None;
            return Err(error);
        }
        // This is durable before initialize, which can itself rotate credentials.
        central.login_begin_verification(op, lease).await?;
        held.vault.auth = candidate.clone();
        held.vault.revision = before
            .revision
            .checked_add(1)
            .context("credential revision exhausted")?;
        held.vault.verified = false;
        held.vault.import_rejected = false;
        held.verification_input = Some(candidate.clone());
        held.available = true;
        held.routing_refused = false;
        held.refresh_enabled = true;
        vault::save(&held.state, &held.key, &held.vault)?;
        store::atomic_write(
            &held.home.join("auth.json"),
            &serde_json::to_vec(&candidate)?,
        )?;
        let proof = relogin::identity_inventory(&held.state, &self.key, &held.home)
            .clear_for_shared_launch(
                held,
                relogin::AdmissionKind::Renewal,
                &imports,
                &identities,
            )?;
        spawn_owner(held, &self.binary, proof)?;
        // Account authority and durable spawn evidence now cover initialization.
        drop(imports);
        initialize_owner(held).await?;
        let revision = held.snapshot()?.revision;
        let browser = matches!(op.authority, LoginAuthority::Browser(_));
        // Browser verification uses the candidate's checked identity claims
        // plus a cached native read matching the expected routing account.
        // This is its intended proof: verified_login requires forced refresh,
        // so Browser never uses it or requests rotation or billing reads.
        let request = if browser {
            TokenRequest::default()
        } else {
            TokenRequest {
                previous_revision: Some(revision),
                billing: true,
                ..Default::default()
            }
        };
        let observed = held
            .tokens(request)
            .await
            .map_err(|_| anyhow::anyhow!("renewal verification failed"))?;
        let verified = if browser {
            observed.native_routing_supported && held.routing_observed
        } else {
            held.rpc.as_ref().is_some_and(Rpc::verified_login)
        };
        if !verified {
            bail!("renewal login not verified");
        }
        held.vault.verified = true;
        let record = settled_owner_record(held, &before).await?;
        self.check_login_authority(op).await?;
        central
            .login_complete(op, lease, &record, committed_revision)
            .await?;
        held.shared_revision = Some(record.revision);
        held.verification_input = None;
        Ok(())
    }

    async fn cleanup_failed_renewal(
        &self,
        central: &CentralStore,
        op: &mut LoginOperation,
        owner: &mut RefreshOwner,
    ) -> bool {
        let mut release_proven = previous_owner_exited(&owner.home).is_ok();
        if op.phase == LoginPhase::Verifying || owner.rpc.is_some() || !release_proven {
            let rejected = op.phase == LoginPhase::Verifying
                && !owner.vault.verified
                && owner.vault.import_rejected;
            terminate_lost_import(owner).await;
            release_proven = previous_owner_exited(&owner.home).is_ok();
            // Only a completed rejection with an unchanged final journal is
            // repairable. An interrupted provider call remains unresolved.
            let rejected = rejected
                && release_proven
                && owner.verification_input.as_ref().is_some_and(|input| {
                    retained_auth(&owner.home).is_ok_and(|auth| &auth == input)
                });
            op.payload.error = Some(
                if rejected {
                    "relogin_verification_rejected"
                } else if op.phase == LoginPhase::Verifying {
                    "relogin_verification_unresolved"
                } else {
                    "relogin_settlement_unresolved"
                }
                .into(),
            );
            let phase = if rejected {
                LoginPhase::Rejected
            } else {
                LoginPhase::Unresolved
            };
            let _ = central.login_save(op, phase).await;
        }
        release_proven
    }

    pub(in crate::central) async fn verify_shared_renewal(
        &self,
        op: &mut LoginOperation,
    ) -> Result<()> {
        let central = self
            .central
            .as_ref()
            .context("shared renewal needs PostgreSQL")?;
        self.check_login_authority(op).await?;
        // Reject a wrong login before waiting on reservations that it may itself
        // have created for another renewal's selected account.
        let shared = central
            .account_state(op.account()?)
            .await?
            .active()?
            .context("renewal account missing")?;
        let _: Vault = serde_json::from_value(shared.vault)?;
        let identity = central.validate_login_candidate(op).await;
        if let Err(error) = identity {
            if error.is::<CandidateIdentityMismatch>() {
                op.payload.error = Some("wrong_account".into());
                central.login_save(op, LoginPhase::Rejected).await?;
            }
            return Err(error);
        }
        if op.kind == LoginKind::Renewal && !central.login_reserve_renewal(op).await? {
            op.payload.error = Some("relogin_reserved".into());
            central.login_save(op, LoginPhase::Rejected).await?;
            return Ok(());
        }
        let owner_ref = self
            .owner_for_company_user(&op.user, op.payload.landed.as_deref().unwrap_or(&op.alias))
            .await
            .map_err(|_| anyhow::anyhow!("renewal account missing"))?;
        let (imports, mut held_owner, lease) = self
            .acquire_renewal_owner_and_lease(central, op, &owner_ref)
            .await?;
        // The renewed lease transfers settlement responsibility to this worker.
        // Older callbacks must not mutate or stop the replacement owner.
        held_owner.recovery_generation = held_owner.recovery_generation.wrapping_add(1);
        let mut owner = Some(held_owner);
        let authority = op.clone();
        let result = tokio::select! {
            result = self.execute_renewal_verification(central, op, &lease, imports, &owner_ref, &mut owner) => result,
            result = self.monitor_renewal_lease(central, &authority, &lease) => result,
        };
        let mut release_proven = result.is_ok();
        if result.is_err() {
            if owner.is_none() {
                owner = Some(owner_ref.lock().await);
            }
            let held = &mut **owner.as_mut().context("renewal owner lock missing")?;
            release_proven = self.cleanup_failed_renewal(central, op, held).await;
        }
        if release_proven {
            central.release_lease(&lease).await?;
        }
        result
    }
}
