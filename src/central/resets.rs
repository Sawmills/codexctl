//! Reset inventory and durable redemption. Credentials remain with the refresh owner.
use super::{managed::AccountServer, owner::TokenRequest};
use crate::MutexExt;
use crate::api;
use anyhow::{Context, Result};
use axum::{
    Json,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

mod shared;
pub(super) use shared::{apply, view};

#[derive(Default)]
struct CachedExpiry {
    revision: String,
    attempted: Option<Instant>,
    observation: ResetObservation,
}
#[derive(Clone, Default)]
pub(super) struct ResetObservation {
    pub count: Option<i64>,
    pub qualifying_credit: bool,
    pub nearest_expiry: Option<i64>,
    pub stale: bool,
}
type ExpiryEntries = Arc<Mutex<BTreeMap<String, Arc<tokio::sync::Mutex<CachedExpiry>>>>>;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    pub user_id: String,
    pub accounts: Vec<Account>,
}

#[derive(Serialize, Deserialize)]
pub struct Account {
    pub alias: String,
    #[serde(flatten)]
    pub outcome: Outcome,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub enum Outcome {
    Read {
        available: i64,
        applicable: i64,
        credits: Vec<api::ResetCredit>,
    },
    Failed {
        error: String,
    },
}

#[derive(Clone)]
pub(super) struct Reader {
    client: reqwest::Client,
    usage_url: String,
    credits_url: String,
    expiry_entries: ExpiryEntries,
}
impl Reader {
    pub(super) fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .timeout(Duration::from_secs(15))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            usage_url: api::USAGE_URL.into(),
            credits_url: api::RESET_CREDITS_URL.into(),
            expiry_entries: Arc::default(),
        })
    }

    #[cfg(test)]
    pub(super) fn with_base(base: &str) -> Self {
        let mut reader = Self::new().unwrap();
        reader.usage_url = format!("{base}/usage");
        reader.credits_url = format!("{base}/credits");
        reader
    }

    /// Dashboard reads use the saved access credential only, with a shared 60-second
    /// cooldown on success and failure. They never start the refresh owner.
    pub(super) async fn dashboard_expiry(
        &self,
        key: &str,
        revision: &str,
        token: Option<&str>,
        account: &str,
    ) -> ResetObservation {
        let entry = self
            .expiry_entries
            .lock_unpoisoned()
            .entry(key.into())
            .or_default()
            .clone();
        let mut entry = entry.lock().await;
        if entry.revision != revision {
            *entry = CachedExpiry {
                revision: revision.into(),
                ..Default::default()
            };
        }
        if token.is_none_or(api::is_token_expired) {
            return ResetObservation {
                stale: true,
                ..entry.observation.clone()
            };
        }
        if entry
            .attempted
            .is_none_or(|at| at.elapsed() >= super::catalog::TTL)
        {
            let result = api::fetch_reset_credits_at(
                &self.client,
                &self.credits_url,
                token.unwrap_or_default(),
                Some(account),
            )
            .await;
            entry.attempted = Some(Instant::now());
            match result {
                Ok(details) => {
                    let now = chrono::Utc::now().timestamp();
                    entry.observation.count = Some(details.available_count);
                    entry.observation.qualifying_credit = details.credits.iter().any(|c| {
                        c.is_available() && c.expires_at_timestamp().is_none_or(|at| at > now)
                    });
                    entry.observation.nearest_expiry = details
                        .credits
                        .iter()
                        .filter(|c| c.is_available())
                        .filter_map(api::ResetCredit::expires_at_timestamp)
                        .filter(|at| *at > now)
                        .min();
                    entry.observation.stale = false;
                }
                Err(_) => entry.observation.stale = true,
            }
        }
        entry.observation.clone()
    }

    async fn read(&self, token: &str, account: &str) -> Result<Outcome> {
        let usage =
            api::fetch_usage_at(&self.client, &self.usage_url, token, Some(account)).await?;
        let details =
            api::fetch_reset_credits_at(&self.client, &self.credits_url, token, Some(account))
                .await?;
        Ok(Outcome::Read {
            available: usage.reset_credits_available().max(details.available_count),
            applicable: usage.reset_credits_applicable(),
            credits: details.credits,
        })
    }
}

pub(super) async fn list(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
) -> Result<Response, super::managed::HttpError> {
    if broker.shared_store().is_some() {
        return shared::list(&broker, &headers).await;
    }
    if let Some(error) = broker.reject_unshared_workflow("reset_unavailable") {
        return Err(error);
    }
    let device = broker.authorize(&headers).await?;
    let owners: Vec<_> = broker
        .owners
        .read()
        .await
        .values()
        .filter(|(identity, _)| identity.user == device.user)
        .map(|(identity, owner)| (identity.alias.clone(), owner.clone()))
        .collect();
    if owners.is_empty()
        && broker
            .ownership_unresolved
            .load(std::sync::atomic::Ordering::Acquire)
    {
        return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "recovery_failed"));
    }
    let tasks = owners.into_iter().map(|(alias, owner)| {
        let broker = broker.clone();
        let user = device.user.clone();
        tokio::spawn(async move {
            // A canceled HTTP request must not interrupt credential persistence.
            let result = async {
                let _permit = broker.work.acquire().await?;
                let mut request = TokenRequest::default();
                let mut retried = false;
                loop {
                    let token = {
                        let mut owner = owner.lock().await;
                        anyhow::ensure!(owner.vault.user == user, "account user mismatch");
                        owner
                            .tokens(request)
                            .await
                            .map_err(|_| anyhow::anyhow!("owner unavailable"))?
                    };
                    anyhow::ensure!(
                        token.native_routing_supported,
                        "unsupported workspace routing"
                    );
                    let result = broker
                        .reset_reader
                        .read(&token.access_token, &token.chatgpt_account_id)
                        .await;
                    if !retried
                        && result
                            .as_ref()
                            .is_err_and(|error| error.is::<api::AuthExpired>())
                    {
                        broker.record_failure(
                            "reset_auth_rejected",
                            "resets",
                            StatusCode::UNAUTHORIZED,
                        );
                        retried = true;
                        request = TokenRequest {
                            previous_revision: Some(token.revision),
                            account_id: Some(token.chatgpt_account_id),
                            ..Default::default()
                        };
                        continue;
                    }
                    return result;
                }
            }
            .await;
            let outcome = match result {
                Ok(outcome) => outcome,
                Err(_) => {
                    broker.record_failure("reset_read_failed", "resets", StatusCode::BAD_GATEWAY);
                    Outcome::Failed {
                        error: "reset_read_failed".into(),
                    }
                }
            };
            Account { alias, outcome }
        })
    });
    let mut accounts = Vec::new();
    for task in futures::future::join_all(tasks).await {
        accounts.push(
            task.map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "reset_read_failed"))?,
        );
    }
    accounts.sort_by(|a, b| a.alias.cmp(&b.alias));
    broker.authorize(&headers).await?;
    Ok((
        [("cache-control", "no-store")],
        Json(Inventory {
            user_id: device.user,
            accounts,
        }),
    )
        .into_response())
}

pub(super) fn routes() -> axum::Router<AccountServer> {
    axum::Router::new()
        .route("/v1/resets", axum::routing::get(list))
        .route("/v1/resets/redeem", axum::routing::post(redeem))
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Redemption {
    pub alias: String,
    pub redeem_request_id: String,
}

async fn redeem(
    State(broker): State<AccountServer>,
    headers: HeaderMap,
    body: Result<Json<Redemption>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, super::managed::HttpError> {
    if broker.shared_store().is_some() {
        let device = broker.authorize(&headers).await?;
        let Json(request) =
            body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
        let caller = super::relogin::shared::Caller {
            user: device.user,
            authority: super::storage::login::LoginAuthority::Machine(device.id),
            dashboard_actor: None,
        };
        let response = shared::apply(&broker, caller, request).await?;
        return Ok(([("cache-control", "no-store")], Json(response)).into_response());
    }
    if let Some(error) = broker.reject_unshared_workflow("reset_unavailable") {
        return Err(error);
    }
    let device = broker.authorize(&headers).await?;
    let Json(request) =
        body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    if request.redeem_request_id.is_empty() || request.redeem_request_id.len() > 128 {
        return Err(broker.error(StatusCode::BAD_REQUEST, "invalid_request"));
    }
    let owner = broker.owner(&device, &request.alias).await?;
    if broker.read_only || broker.stopping.load(std::sync::atomic::Ordering::Acquire) {
        return Err(broker.error(StatusCode::SERVICE_UNAVAILABLE, "reset_unavailable"));
    }
    let permit = broker
        .work
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "server_stopping"))?;
    let worker = broker.clone();
    // Complete persistence even if the requesting machine disconnects.
    let response = tokio::spawn(async move {
        let _permit = permit;
        let mut owner = owner.lock().await;
        worker.authorize(&headers).await?;
        if owner.vault.user != device.user {
            return Err(worker.error(StatusCode::NOT_FOUND, "account_not_found"));
        }
        // A rename can re-key this owner while the request waits; never spend
        // a credit for an alias that no longer names it.
        if !owner
            .vault
            .alias
            .trim()
            .eq_ignore_ascii_case(request.alias.trim())
        {
            return Err(
                super::rename::renamed_error(&worker, &device.user, &request.alias)
                    .unwrap_or_else(|| worker.error(StatusCode::NOT_FOUND, "account_not_found")),
            );
        }
        worker
            .reset_reader
            .redeem(&mut owner, &request)
            .await
            .map_err(|error| match error {
                ResetError::Refusal(reason) => worker.error(StatusCode::CONFLICT, reason),
                ResetError::TerminalRejection(reason) => {
                    let mut detail = reason;
                    redact_auth_strings(&owner.vault.auth, &mut detail);
                    let detail: String = detail.chars().take(4096).collect();
                    eprintln!(
                        "{}",
                        serde_json::json!({"operation":"reset_redemption","stage":"redeem","error":detail})
                    );
                    worker.error(StatusCode::UNPROCESSABLE_ENTITY, "reset_rejected")
                }
                ResetError::Other(error) => {
                    let mut detail = format!("{error:#}");
                    redact_auth_strings(&owner.vault.auth, &mut detail);
                    let detail: String = detail.chars().take(4096).collect();
                    eprintln!(
                        "{}",
                        serde_json::json!({"operation":"reset_redemption","stage":"redeem","error":detail})
                    );
                    worker.error(StatusCode::BAD_GATEWAY, "reset_redeem_failed")
                }
            })
    })
    .await
    .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "reset_redeem_failed"))??;
    Ok(([("cache-control", "no-store")], Json(response)).into_response())
}

// RefreshOwner errors can carry a dependency's diagnostics. Keep stored credentials out
// of those logs and bound the payload while retaining the useful cause chain.
pub(super) fn redact_auth_strings(value: &serde_json::Value, detail: &mut String) {
    match value {
        serde_json::Value::String(secret) if !secret.is_empty() => {
            *detail = detail.replace(secret, "[redacted]");
        }
        serde_json::Value::Object(fields) => {
            for value in fields.values() {
                redact_auth_strings(value, detail);
            }
        }
        serde_json::Value::Array(values) => {
            for value in values {
                redact_auth_strings(value, detail);
            }
        }
        _ => {}
    }
}

#[derive(Debug)]
pub(in crate::central) enum ResetError {
    Refusal(&'static str),
    TerminalRejection(String),
    Other(anyhow::Error),
}
impl std::fmt::Display for ResetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refusal(reason) => f.write_str(reason),
            Self::TerminalRejection(reason) => f.write_str(reason),
            Self::Other(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for ResetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}
impl From<anyhow::Error> for ResetError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}
impl From<std::io::Error> for ResetError {
    fn from(error: std::io::Error) -> Self {
        Self::Other(error.into())
    }
}
impl From<serde_json::Error> for ResetError {
    fn from(error: serde_json::Error) -> Self {
        Self::Other(error.into())
    }
}
impl From<tokio_postgres::Error> for ResetError {
    fn from(error: tokio_postgres::Error) -> Self {
        Self::Other(error.into())
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Pending {
    request_id: String,
    credit_id: String,
    upstream_id: String,
    #[serde(default)]
    actor: Option<String>,
    #[serde(default)]
    joined_requests: std::collections::BTreeSet<String>,
}
const RECEIPT_LIMIT: usize = 256;

impl Pending {
    fn join(&mut self, request: &str) -> std::result::Result<bool, ResetError> {
        if request == self.request_id || self.joined_requests.contains(request) {
            return Ok(false);
        }
        // Reserve a receipt for the original request and every accepted join.
        if self.joined_requests.len() >= RECEIPT_LIMIT - 1 {
            return Err(ResetError::Refusal("reset_busy"));
        }
        Ok(self.joined_requests.insert(request.into()))
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Journal {
    pending: Option<Pending>,
    completed: std::collections::BTreeMap<String, api::ConsumeResetResponse>,
    #[serde(default)]
    completed_order: std::collections::VecDeque<String>,
}
impl Journal {
    fn complete(
        &mut self,
        requests: impl IntoIterator<Item = String>,
        response: &api::ConsumeResetResponse,
    ) -> Result<()> {
        // Keep every accepted request in this settlement. New joins are bounded,
        // but an already-persisted pending batch may be larger.
        let requests: std::collections::BTreeSet<_> = requests.into_iter().collect();
        let limit = RECEIPT_LIMIT.max(requests.len());
        for request in requests {
            if self
                .completed
                .insert(request.clone(), response.clone())
                .is_none()
            {
                self.completed_order.push_back(request);
            }
        }
        // Unknown-age receipts cannot be ordered by their IDs. Keep them until
        // a full new replay window can replace them with ordered completions.
        if self.completed.len() > limit && self.completed_order.len() >= limit {
            let ordered: std::collections::BTreeSet<_> = self.completed_order.iter().collect();
            self.completed
                .retain(|request, _| ordered.contains(request));
        }
        while self.completed_order.len() > limit {
            let oldest = self
                .completed_order
                .pop_front()
                .context("reset receipt order missing")?;
            self.completed.remove(&oldest);
        }
        Ok(())
    }
}
impl Reader {
    async fn redeem(
        &self,
        owner: &mut super::owner::RefreshOwner,
        request: &Redemption,
    ) -> std::result::Result<api::ConsumeResetResponse, ResetError> {
        let path = owner.state.join("reset-redemptions.json");
        let mut journal: Journal = if path.try_exists()? {
            serde_json::from_slice(&super::vault::private_read(&path)?)?
        } else {
            Journal::default()
        };
        if let Some(response) = journal.completed.get(&request.redeem_request_id) {
            if response.code == api::ConsumeResetCode::Unknown {
                return Err(ResetError::TerminalRejection(
                    "provider rejected this operation".into(),
                ));
            }
            let mut response = response.clone();
            if matches!(
                response.code,
                api::ConsumeResetCode::Reset | api::ConsumeResetCode::AlreadyRedeemed
            ) {
                response.code = api::ConsumeResetCode::AlreadyRedeemed;
            }
            return Ok(response);
        }
        // An authorized machine may resolve another machine's uncertain attempt,
        // but it must reuse that attempt's credit and provider key.
        if let Some(pending) = journal.pending.as_mut()
            && pending.join(&request.redeem_request_id)?
        {
            crate::store::atomic_write(&path, &serde_json::to_vec(&journal)?)?;
        }
        let mut token_request = TokenRequest::default();
        for attempt in 0..2 {
            let token = owner
                .tokens(token_request)
                .await
                .map_err(|error| match error {
                    super::owner::TokenFailure::Unavailable(error)
                    | super::owner::TokenFailure::Retryable(error) => {
                        error.context("refresh owner token request failed")
                    }
                    super::owner::TokenFailure::AccountMismatch => {
                        anyhow::anyhow!("refresh owner account mismatch")
                    }
                    super::owner::TokenFailure::RefreshDisabled => {
                        anyhow::anyhow!("refresh owner is disabled")
                    }
                    super::owner::TokenFailure::UnsupportedRouting => {
                        anyhow::anyhow!("refresh owner workspace routing is unsupported")
                    }
                })?;
            if !token.native_routing_supported {
                return Err(anyhow::anyhow!("unsupported workspace routing").into());
            }
            enum AttemptOutcome {
                RetryAuth,
                Done(std::result::Result<api::ConsumeResetResponse, ResetError>),
            }
            let outcome: AttemptOutcome = async {
                if journal.pending.is_none() {
                    let usage = match api::fetch_usage_at(
                        &self.client,
                        &self.usage_url,
                        &token.access_token,
                        Some(&token.chatgpt_account_id),
                    )
                    .await
                    {
                        Ok(usage) => usage,
                        Err(error) if attempt == 0 && error.is::<api::AuthExpired>() => {
                            return AttemptOutcome::RetryAuth;
                        }
                        Err(error) => return AttemptOutcome::Done(Err(error.into())),
                    };
                    if usage.reset_credits_applicable() <= 0 {
                        return AttemptOutcome::Done(Err(ResetError::Refusal("nothing_to_reset")));
                    }
                    let details = match api::fetch_reset_credits_at(
                        &self.client,
                        &self.credits_url,
                        &token.access_token,
                        Some(&token.chatgpt_account_id),
                    )
                    .await
                    {
                        Ok(details) => details,
                        Err(error) if attempt == 0 && error.is::<api::AuthExpired>() => {
                            return AttemptOutcome::RetryAuth;
                        }
                        Err(error) => return AttemptOutcome::Done(Err(error.into())),
                    };
                    let Some(credit) = details
                        .credits
                        .iter()
                        .filter(|c| c.is_available())
                        .filter(|c| {
                            c.expires_at_timestamp()
                                .is_none_or(|t| t > chrono::Utc::now().timestamp())
                        })
                        .min_by_key(|c| c.expires_at_timestamp().unwrap_or(i64::MAX))
                    else {
                        return AttemptOutcome::Done(Err(ResetError::Refusal("no_reset_credit")));
                    };
                    let upstream_id = match serde_json::to_vec(&(
                        &owner.vault.user,
                        &owner.vault.alias,
                        &request.redeem_request_id,
                    )) {
                        Ok(bytes) => super::vault::digest(&bytes),
                        Err(error) => return AttemptOutcome::Done(Err(error.into())),
                    };
                    journal.pending = Some(Pending {
                        actor: None,
                        request_id: request.redeem_request_id.clone(),
                        joined_requests: std::collections::BTreeSet::new(),
                        credit_id: credit.id.clone(),
                        upstream_id,
                    });
                    // A crash or timeout after this point retries this exact credit and key.
                    let written = serde_json::to_vec(&journal)
                        .map_err(ResetError::from)
                        .and_then(|bytes| {
                            crate::store::atomic_write(&path, &bytes).map_err(ResetError::from)
                        });
                    if let Err(error) = written {
                        return AttemptOutcome::Done(Err(error));
                    }
                }
                let Some(pending) = journal.pending.as_ref() else {
                    return AttemptOutcome::Done(Err(anyhow::anyhow!(
                        "missing redemption journal"
                    )
                    .into()));
                };
                let response = api::consume_reset_credit_at(
                    &self.client,
                    &self.credits_url,
                    &token.access_token,
                    Some(&token.chatgpt_account_id),
                    &pending.upstream_id,
                    Some(&pending.credit_id),
                )
                .await;
                let (response, rejection) = match response {
                    Ok(response) if response.code == api::ConsumeResetCode::Unknown => (
                        response,
                        Some("provider returned an unrecognized redemption code".to_owned()),
                    ),
                    Ok(response) => (response, None),
                    Err(api::ResetConsumeError::AuthExpired) if attempt == 0 => {
                        return AttemptOutcome::RetryAuth;
                    }
                    Err(
                        error @ (api::ResetConsumeError::Rejected(_)
                        | api::ResetConsumeError::AuthExpired),
                    ) => (
                        api::ConsumeResetResponse {
                            code: api::ConsumeResetCode::Unknown,
                            windows_reset: 0,
                        },
                        Some(error.to_string()),
                    ),
                    Err(api::ResetConsumeError::Other(error)) => {
                        return AttemptOutcome::Done(Err(error.into()));
                    }
                };
                let Some(completed) = journal.pending.take() else {
                    return AttemptOutcome::Done(Err(anyhow::anyhow!(
                        "missing redemption journal"
                    )
                    .into()));
                };
                if let Err(error) = journal.complete(
                    completed
                        .joined_requests
                        .into_iter()
                        .chain([completed.request_id, request.redeem_request_id.clone()]),
                    &response,
                ) {
                    return AttemptOutcome::Done(Err(error.into()));
                }
                if let Err(error) = serde_json::to_vec(&journal)
                    .map_err(ResetError::from)
                    .and_then(|bytes| {
                        crate::store::atomic_write(&path, &bytes).map_err(ResetError::from)
                    })
                {
                    return AttemptOutcome::Done(Err(error));
                }
                if let Some(reason) = rejection {
                    return AttemptOutcome::Done(Err(ResetError::TerminalRejection(reason)));
                }
                AttemptOutcome::Done(Ok(response))
            }
            .await;
            match outcome {
                AttemptOutcome::RetryAuth => {
                    token_request = TokenRequest {
                        previous_revision: Some(token.revision),
                        account_id: Some(token.chatgpt_account_id),
                        ..Default::default()
                    };
                    continue;
                }
                AttemptOutcome::Done(result) => return result,
            }
        }
        unreachable!("bounded authentication retry returns on its second attempt")
    }
}
