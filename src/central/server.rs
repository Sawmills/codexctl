use super::{
    owner::{Owner, TokenFailure, TokenRequest},
    vault,
};
use crate::store;
use anyhow::{Context, Result, bail};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex as StdMutex},
};
use tokio::sync::Mutex;

#[derive(Clone)]
struct Broker {
    owner: Arc<Mutex<Owner>>,
    state: PathBuf,
    tenant: String,
    user: String,
    failures: Arc<StdMutex<BTreeMap<&'static str, u64>>>,
}

type HttpError = (StatusCode, Json<Value>);

impl Broker {
    fn error(&self, status: StatusCode, reason: &'static str) -> HttpError {
        *self
            .failures
            .lock()
            .expect("failure counter lock")
            .entry(reason)
            .or_default() += 1;
        eprintln!(
            "{}",
            json!({"operation":"token_request","stage":"broker","reason":reason,"status":status.as_u16()})
        );
        (status, Json(json!({"error":reason})))
    }
    fn authorize(&self, headers: &HeaderMap) -> Result<String, HttpError> {
        let bearer = headers
            .get("authorization")
            .and_then(|h| h.to_str().ok())
            .and_then(|h| h.strip_prefix("Bearer "))
            .ok_or_else(|| self.error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
        let devices = vault::devices(&self.state)
            .map_err(|_| self.error(StatusCode::SERVICE_UNAVAILABLE, "registry_unavailable"))?;
        let hash = vault::digest(bearer.as_bytes());
        let device = devices
            .iter()
            .find(|d| d.token_hash == hash && !d.revoked)
            .ok_or_else(|| self.error(StatusCode::UNAUTHORIZED, "unauthorized"))?;
        if device.tenant != self.tenant || device.user != self.user {
            return Err(self.error(StatusCode::FORBIDDEN, "forbidden"));
        }
        Ok(device.id.clone())
    }
}

async fn tokens(
    State(broker): State<Broker>,
    headers: HeaderMap,
    body: Result<Json<TokenRequest>, axum::extract::rejection::JsonRejection>,
) -> Result<Response, HttpError> {
    let device = broker.authorize(&headers)?;
    let Json(request) =
        body.map_err(|_| broker.error(StatusCode::BAD_REQUEST, "invalid_request"))?;
    // A disconnected HTTP client must not cancel a refresh after OpenAI rotates its token.
    let owner = broker.owner.clone();
    let task = tokio::spawn(async move {
        let mut owner = owner.lock().await;
        owner.validate_account_id(request.account_id.as_deref())?;
        owner.tokens_for_device(request, &device).await
    });
    let result = task
        .await
        .map_err(|_| broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable"))?
        .map_err(|error| match error {
            TokenFailure::AccountMismatch => broker.error(StatusCode::BAD_REQUEST, "account_mismatch"),
            TokenFailure::RefreshDisabled => broker.error(StatusCode::CONFLICT, "refresh_disabled"),
            TokenFailure::UnsupportedRouting => broker.error(StatusCode::CONFLICT, "unsupported_workspace_routing"),
            TokenFailure::Unavailable(error) | TokenFailure::Retryable(error) => {
                eprintln!("{}", json!({"operation":"token_request","stage":"owner","reason":"owner_unavailable","detail":error.to_string()}));
                broker.error(StatusCode::SERVICE_UNAVAILABLE, "owner_unavailable")
            }
        })?;
    Ok(([("cache-control", "no-store")], Json(result)).into_response())
}

async fn metrics(State(broker): State<Broker>, headers: HeaderMap) -> Result<Response, HttpError> {
    broker.authorize(&headers)?;
    let counters = broker.failures.lock().expect("failure counter lock");
    let mut output: String = counters
        .iter()
        .map(|(reason, count)| {
            format!("codexctl_central_failed_requests_total{{reason=\"{reason}\"}} {count}\n")
        })
        .collect();
    output.push_str(&super::owner_refresh::metrics());
    output.push_str(&super::refresh_control::metrics());
    Ok((
        [("content-type", "text/plain; version=0.0.4; charset=utf-8")],
        output,
    )
        .into_response())
}

pub async fn serve(
    state: &Path,
    key: &Path,
    address: SocketAddr,
    binary: &Path,
    read_only: bool,
) -> Result<()> {
    if !address.ip().is_loopback() {
        bail!("prototype binds only to loopback; use an SSH tunnel for other machines");
    }
    let _lock = vault::lock(state, "owner.lock")?;
    if super::storage::StoreMode::from_env()? != super::storage::StoreMode::File {
        bail!("prototype single-account server supports file storage only");
    }
    let listener = tokio::net::TcpListener::bind(address)
        .await
        .context("could not bind broker")?;
    let vault = vault::load(state, key)?;
    vault::validate_auth(&vault.auth)?;
    if std::fs::read_dir(state)?.any(|entry| {
        entry.is_ok_and(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("owner-runtime-")
        })
    }) {
        bail!("unfinished owner runtime exists; recover its refreshed auth before restarting");
    }
    let mut runtime = tempfile::Builder::new()
        .prefix("owner-runtime-")
        .tempdir_in(state)?;
    let home = runtime.path().to_path_buf();
    store::ensure_private_dir(home.as_path())?;
    store::atomic_write(
        &home.as_path().join("auth.json"),
        &serde_json::to_vec(&vault.auth)?,
    )?;
    store::atomic_write(&home.join("spawn-failed"), b"not-started")?;
    let tenant = vault.tenant.clone();
    let user = vault.user.clone();
    let mut refresh = Owner {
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
        shared_revision: None,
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
    if !read_only {
        let migration_lock = Mutex::new(());
        let guard = migration_lock.lock().await;
        let proof = super::relogin::identity_inventory(state, key, &refresh.home)
            .clear_for_launch(&refresh, super::relogin::AdmissionKind::Restore, &guard)?;
        runtime.disable_cleanup(true);
        if let Err(error) = super::managed::launch_owner(&mut refresh, binary, proof).await {
            // Retain every runtime that might have refreshed credentials. A
            // proven pre-spawn failure can safely remove this temporary copy.
            if refresh.rpc.is_none() && super::managed::definitely_not_started(&refresh.home) {
                runtime.disable_cleanup(false);
            }
            return Err(error);
        }
    }
    runtime.disable_cleanup(true);
    let broker = Broker {
        state: state.into(),
        tenant,
        user,
        owner: Arc::new(Mutex::new(refresh)),
        failures: Arc::new(StdMutex::new(BTreeMap::new())),
    };
    #[cfg(unix)]
    let mut interrupt = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    #[cfg(unix)]
    let mut hup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())?;
    println!("{}", json!({"listening": listener.local_addr()?}));
    let app = Router::new()
        .route("/v1/token", post(tokens))
        .route("/metrics", get(metrics))
        .with_state(broker.clone());
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            #[cfg(unix)] {
                tokio::select! { _ = interrupt.recv() => {}, _ = term.recv() => {}, _ = hup.recv() => {} }
            }
            #[cfg(not(unix))] { let _ = tokio::signal::ctrl_c().await; }
        })
        .await?;
    let mut owner = broker.owner.lock().await;
    if let Some(rpc) = owner.rpc.as_mut() {
        rpc.shutdown().await?;
    }
    owner.snapshot()?;
    if !owner.available {
        bail!("owner unavailable; runtime retained for credential recovery");
    }
    std::fs::remove_dir_all(owner.home.as_path())
        .context("could not remove private owner runtime")?;
    Ok(())
}
