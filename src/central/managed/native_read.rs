//! Native App-Server refresh-owner reads: initialization, forced-refresh guard,
//! billing/routing evidence capture, and bounded single-retry on completed errors.

use super::super::*;
use crate::central::{
    owner::{billing_class, supported_native_routing, usage},
    rpc::OwnerReadError,
};

pub(super) const NATIVE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);
const RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(250);

pub(in super::super) async fn initialize_owner(owner: &mut RefreshOwner) -> Result<()> {
    owner
        .rpc
        .as_mut()
        .context("missing owner")?
        .initialize_with_deadline(NATIVE_DEADLINE)
        .await?;
    owner.snapshot()?;
    if !owner.vault.verified {
        let status = owner
            .rpc
            .as_mut()
            .context("missing owner")?
            .remember_exportable_login(NATIVE_DEADLINE)
            .await;
        // Even the cached-status call can refresh. Persist its journal and
        // rejection evidence before returning any protocol or loading error.
        owner.snapshot()?;
        if owner.rpc.as_ref().is_some_and(|rpc| rpc.rejected_login()) {
            owner.refresh_failed(None).await;
        }
        let token = status?;
        if token != vault::token(&owner.vault.auth)? {
            bail!("native owner exported a login that differs from its journal");
        }
        owner.verification_input = Some(owner.vault.auth.clone());
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum BillingRead {
    Omit,
    Live,
    Recent,
}

impl RefreshOwner {
    pub(in crate::central) async fn tokens(
        &mut self,
        request: TokenRequest,
    ) -> Result<TokenResponse, TokenFailure> {
        NativeRead {
            owner: self,
            device: None,
            lease_lost: None,
            retried: false,
        }
        .tokens(request)
        .await
    }

    pub(in crate::central) async fn tokens_for_device(
        &mut self,
        request: TokenRequest,
        device: &str,
    ) -> Result<TokenResponse, TokenFailure> {
        NativeRead {
            owner: self,
            device: Some(device),
            lease_lost: None,
            retried: false,
        }
        .tokens(request)
        .await
    }

    /// Logs and counts a failed owner refresh with the provider's bounded
    /// reason, read before the fence can stop the child.
    pub(in crate::central) async fn refresh_failed(&mut self, error: Option<&OwnerReadError>) {
        let reason = match self.rpc.as_ref() {
            Some(rpc) => rpc.refresh_failure_reason().await,
            None => None,
        };
        if let (Some(rpc), Some(error)) = (self.rpc.as_mut(), error) {
            rpc.classify_owner_read_failure(error, reason.is_some());
        }
        let account = self.vault.alias.to_ascii_lowercase();
        if let Some(reason) = reason {
            crate::central::owner_refresh::record(&account, &self.vault.user, reason);
        }
        let mut log = json!({"operation":"owner_refresh","stage":"provider","reason":reason.unwrap_or("unclassified"),"account":account,"account_key":crate::central::managed::account_key(&self.vault.user, &self.vault.alias)});
        if reason.is_none()
            && error.is_some()
            && !self.rpc.as_ref().is_some_and(Rpc::rejected_login)
        {
            let failure = self
                .rpc
                .as_ref()
                .map(Rpc::failure_diagnostics)
                .unwrap_or_default();
            log["failure_class"] = json!(failure.failure_class);
            log["rpc_code"] = json!(failure.rpc_code);
            log["has_data_retryable"] = json!(failure.has_data_retryable);
            log["native_reason"] = json!(failure.native_reason());
            if let Some(status) = failure.http_status {
                log["http_status"] = json!(status);
            }
            crate::central::owner_refresh::record_native(
                &account,
                &self.vault.user,
                failure.native_reason(),
            );
        }
        eprintln!("{log}");
    }
}

pub(super) struct NativeRead<'a> {
    pub(super) owner: &'a mut RefreshOwner,
    pub(super) device: Option<&'a str>,
    pub(super) lease_lost: Option<&'a AtomicBool>,
    pub(super) retried: bool,
}

impl NativeRead<'_> {
    fn cached_plain_token(&self) -> Option<TokenResponse> {
        if !self.owner.vault.verified
            || self.owner.routing_refused
            || self.owner.rpc.as_ref().is_some_and(Rpc::rejected_login)
        {
            return None;
        }
        let access_token = vault::token(&self.owner.vault.auth).ok()?.to_owned();
        if !api::token_expiry(&access_token).is_some_and(|at| at > chrono::Utc::now().timestamp()) {
            return None;
        }
        let revision = vault::digest(&serde_json::to_vec(&self.owner.vault.auth).ok()?);
        if self.owner.routing_revision.as_deref() != Some(revision.as_str()) {
            return None;
        }
        Some(TokenResponse {
            user_id: None,
            chatgpt_account_id: vault::account(&self.owner.vault.auth).ok()?,
            chatgpt_plan_type: api::token_identity(&access_token)
                .and_then(|identity| identity.plan),
            access_token,
            revision,
            billing_class: None,
            native_routing_supported: true,
            statusline_usage: None,
            label: self.owner.vault.label.clone(),
        })
    }

    fn native_failure(&mut self, error: OwnerReadError, billing: bool) -> TokenFailure {
        self.owner.retry_requires_billing = billing;
        if matches!(error, OwnerReadError::RoutingPolicy) {
            return TokenFailure::UnsupportedRouting;
        }
        let error = error.into_anyhow();
        if self.owner.rpc.as_ref().is_some_and(Rpc::rejected_login) {
            self.owner.fence(false);
        } else if vault::token(&self.owner.vault.auth)
            .ok()
            .and_then(api::token_expiry)
            .is_some_and(|at| at <= chrono::Utc::now().timestamp())
        {
            let retryable = self.owner.vault.verified
                && self
                    .owner
                    .rpc
                    .as_ref()
                    .is_some_and(Rpc::retryable_owner_read);
            self.owner.fence(retryable);
            if retryable {
                return TokenFailure::Retryable(error);
            }
        }
        TokenFailure::Unavailable(error)
    }

    async fn native_read(
        &mut self,
        method: &str,
        mut params: Value,
    ) -> std::result::Result<Value, OwnerReadError> {
        loop {
            if self
                .lease_lost
                .is_some_and(|lost| lost.load(Ordering::Acquire))
            {
                return Err(anyhow::anyhow!("credential owner lease lost").into());
            }
            let before = self.owner.vault.auth.clone();
            let result = self
                .owner
                .rpc
                .as_mut()
                .context("missing credential owner")?
                .owner_read(method, params.clone(), NATIVE_DEADLINE)
                .await;
            let error = match result {
                Ok(value) => return Ok(value),
                Err(OwnerReadError::RoutingPolicy) => return Err(OwnerReadError::RoutingPolicy),
                Err(error) => error,
            };
            self.owner.refresh_failed(Some(&error)).await;
            // Even a completed error may have rotated the owner's journal.
            // Preserve it before retrying, and never force that rotation twice.
            self.owner.snapshot()?;
            let reusable = self
                .owner
                .rpc
                .as_mut()
                .is_some_and(Rpc::resume_completed_native_error);
            if self.retried || !reusable {
                return Err(error);
            }
            self.retried = true;
            if self.owner.vault.auth != before && params.get("refreshToken") == Some(&json!(true)) {
                params["refreshToken"] = json!(false);
            }
            tokio::time::sleep(RETRY_BACKOFF).await;
            if !self
                .owner
                .rpc
                .as_mut()
                .is_some_and(Rpc::resume_completed_native_error)
            {
                if self.owner.rpc.as_ref().is_some_and(Rpc::rejected_login) {
                    self.owner.refresh_failed(None).await;
                }
                return Err(error);
            }
        }
    }

    pub(super) async fn tokens(
        &mut self,
        request: TokenRequest,
    ) -> Result<TokenResponse, TokenFailure> {
        self.owner.routing_observed = false;
        let billing = if request.billing {
            BillingRead::Live
        } else {
            BillingRead::Omit
        };
        if !self.owner.available {
            return Err(TokenFailure::Unavailable(anyhow::anyhow!(
                "credential owner unavailable"
            )));
        }
        self.owner.retry_requires_billing = request.billing;
        let current = match self.owner.snapshot() {
            Ok(current) => current,
            Err(error) => {
                self.owner.fence(false);
                return Err(error.into());
            }
        };
        if let Some(previous) = request.previous_revision.as_ref() {
            if previous != &current.revision {
                return self.with_billing(current, billing).await;
            }
            if !self.owner.refresh_enabled {
                return Err(TokenFailure::RefreshDisabled);
            }
            let age_ms = self
                .owner
                .vault
                .last_rotation_ms
                .and_then(|rotated| self.owner.rotation_clock_now().checked_sub(rotated));
            // Verification and reset-auth probes must still exercise the grant.
            // Machine requests cannot force a healthy access token to rotate.
            let expiry = api::token_expiry(&current.access_token);
            let token_valid = self.device.is_some()
                && expiry.is_some_and(|expires| {
                    expires
                        >= chrono::Utc::now()
                            .timestamp()
                            .saturating_add(crate::central::fast_path::MIN_REMAINING_SECONDS)
                });
            let recent = self.device.is_some() && age_ms.is_some_and(|age| age < 60_000);
            if let Some(device) = self.device {
                crate::central::refresh_control::forced(
                    if token_valid {
                        crate::central::refresh_control::Forced::TokenValid
                    } else if expiry.is_none() {
                        crate::central::refresh_control::Forced::UnknownExpiry { recent }
                    } else if recent {
                        crate::central::refresh_control::Forced::ServedRecent
                    } else {
                        crate::central::refresh_control::Forced::Refreshed
                    },
                    &self.owner.vault.alias,
                    &self.owner.vault.user,
                    device,
                    age_ms,
                );
            }
            if token_valid || recent {
                let billing = if request.billing {
                    BillingRead::Recent
                } else {
                    BillingRead::Omit
                };
                return self.with_billing(current, billing).await;
            }
        }
        // Serialize all calls, and persist any rotated credentials even when RPC fails.
        let force = request.previous_revision.is_some();

        let result = if self.owner.refresh_enabled {
            self.native_read("account/read", json!({"refreshToken":force}))
                .await
                .map(|_| ())
        } else {
            Ok(())
        };
        if matches!(result, Err(OwnerReadError::RoutingPolicy)) {
            self.owner.routing_refused = true;
        }
        if force
            && !self.owner.vault.verified
            && let Some(rpc) = self.owner.rpc.as_mut()
            && !rpc.verified_login()
        {
            rpc.inspect_rejection(NATIVE_DEADLINE).await;
        }
        let snapshot = self.owner.snapshot();
        if snapshot.is_err() {
            self.owner.fence(false);
        }
        // Persistence/identity failure wins even for a completed routing refusal.
        let current = snapshot?;
        if let Err(error) = result {
            if self.device.is_some()
                && !request.billing
                && !matches!(error, OwnerReadError::RoutingPolicy)
                && let Some(token) = self.cached_plain_token()
            {
                return Ok(token);
            }
            return Err(self.native_failure(error, request.billing));
        }
        self.with_billing(current, billing).await
    }

    async fn with_billing(
        &mut self,
        mut token: TokenResponse,
        billing: BillingRead,
    ) -> Result<TokenResponse, TokenFailure> {
        let requested = !matches!(billing, BillingRead::Omit);
        if self.owner.rpc.is_none() {
            if requested {
                if !self.owner.refresh_enabled && self.owner.routing_revision.is_none() {
                    return Err(TokenFailure::UnsupportedRouting);
                }
                return Err(TokenFailure::Unavailable(anyhow::anyhow!(
                    "native billing evidence unavailable"
                )));
            }
            return Ok(token);
        }
        for attempt in 0..2 {
            let revision = token.revision.clone();
            let mut observed_limits = None;
            if requested {
                let cached = if matches!(billing, BillingRead::Recent) {
                    self.owner
                        .limits_observed
                        .as_ref()
                        .filter(|(at, observed_revision)| {
                            observed_revision == &revision
                                && at.elapsed() < std::time::Duration::from_secs(30)
                        })
                        .and_then(|(at, _)| {
                            self.owner
                                .limits
                                .as_ref()
                                .map(|limits| (limits.clone(), *at))
                        })
                } else {
                    None
                };
                let (limits, observed_at) = if let Some(cached) = cached {
                    cached
                } else {
                    // Rate-limit reads can refresh too. Persist on every result.
                    let result = self.native_read("account/rateLimits/read", json!({})).await;
                    let observed_at = std::time::Instant::now();
                    let snapshot = self.owner.snapshot();
                    if snapshot.is_err() {
                        self.owner.fence(false);
                    }
                    token = snapshot?;
                    let limits = match result {
                        Ok(limits) => limits,
                        Err(error) => {
                            return Err(self.native_failure(error, true));
                        }
                    };
                    (limits, observed_at)
                };
                token.billing_class = Some(billing_class(&limits));
                token.chatgpt_plan_type = limits
                    .pointer("/rateLimits/planType")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                observed_limits = Some((limits, observed_at));
            }
            // The command-auth provider bypasses first-party workspace routing.
            // Re-discover after any billing refresh, before exporting credentials.
            let result = self
                .native_read("account/read", json!({"refreshToken":false}))
                .await;
            // This routing read can refresh too, so it reports rejections.
            let snapshot = self.owner.snapshot();
            if snapshot.is_err() {
                self.owner.fence(false);
            }
            let mut current = snapshot?;
            if matches!(result, Err(OwnerReadError::RoutingPolicy)) {
                self.owner.routing_refused = true;
            }
            let account = match result {
                Ok(account) => account,
                Err(error) => {
                    if self.device.is_some()
                        && !requested
                        && !matches!(error, OwnerReadError::RoutingPolicy)
                        && let Some(token) = self.cached_plain_token()
                    {
                        return Ok(token);
                    }
                    return Err(self.native_failure(error, requested));
                }
            };
            if supported_native_routing(&account) != Some(current.chatgpt_account_id.as_str()) {
                self.owner.routing_refused = true;
                return Err(TokenFailure::UnsupportedRouting);
            }
            self.owner.routing_refused = false;
            if requested && current.revision != revision {
                // Native status, billing, and routing reads can rotate before OR
                // after fetching their evidence. Cover one stable complete auth
                // revision, or retain the latest journal and refuse delivery.
                token = current;
                if attempt == 0 {
                    continue;
                }
                return Err(TokenFailure::Unavailable(anyhow::anyhow!(
                    "credential state changed while checking billing; retry"
                )));
            }
            current.billing_class = token.billing_class;
            current.chatgpt_plan_type = token.chatgpt_plan_type;
            current.native_routing_supported = true;
            self.owner.routing_revision = Some(current.revision.clone());
            self.owner.routing_observed = true;
            if let Some((limits, observed_at)) = observed_limits {
                let parsed = usage(&limits).ok();
                current.statusline_usage =
                    parsed.as_ref().map(crate::statusline::Usage::from_usage);
                if let Some(usage) = current.statusline_usage.as_mut() {
                    usage.age_seconds = observed_at.elapsed().as_secs();
                }
                self.owner.limits = Some(limits);
                self.owner.limits_observed = Some((observed_at, current.revision.clone()));
            }
            return Ok(current);
        }
        Err(TokenFailure::Unavailable(anyhow::anyhow!(
            "credential state changed while checking billing; retry"
        )))
    }
}
