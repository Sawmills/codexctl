use std::{collections::VecDeque, future::Future, path::Path, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    time::timeout,
};

/// Typed error returned by `Rpc::owner_read` and internal app-server RPC calls.
#[derive(Debug)]
pub(super) enum OwnerReadError {
    RoutingPolicy,
    AppServer,
    RetryableUsageRead,
    Other(anyhow::Error),
}

impl std::fmt::Display for OwnerReadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RoutingPolicy => f.write_str("native workspace routing is unsupported"),
            Self::AppServer => f.write_str("app-server rejected request"),
            Self::RetryableUsageRead => {
                f.write_str("app-server usage read rejected with an explicit retry marker")
            }
            Self::Other(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for OwnerReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Other(error) => Some(error.as_ref()),
            _ => None,
        }
    }
}

impl OwnerReadError {
    pub(super) fn into_anyhow(self) -> anyhow::Error {
        match self {
            Self::Other(error) => error,
            other => anyhow::Error::new(other),
        }
    }
}

impl From<anyhow::Error> for OwnerReadError {
    fn from(error: anyhow::Error) -> Self {
        Self::Other(error)
    }
}

pub(super) trait RequestHandler {
    fn keep_notifications(&self) -> bool {
        true
    }
    fn handle(&mut self, request: Value) -> impl Future<Output = Result<Value>> + Send;
}

struct RejectRequests;
impl RequestHandler for RejectRequests {
    fn keep_notifications(&self) -> bool {
        false
    }
    async fn handle(&mut self, _request: Value) -> Result<Value> {
        Ok(json!({"error":{"code":-32601,"message":"request unavailable in this prototype"}}))
    }
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum FailureClass {
    NativeError,
    Eof,
    Timeout,
    Io,
    InvalidProtocol,
    #[default]
    Other,
}

/// Only bounded protocol metadata survives an owner read failure.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct FailureDiagnostics {
    pub(super) failure_class: FailureClass,
    pub(super) rpc_code: Option<i64>,
    pub(super) has_data_retryable: bool,
    pub(super) http_status: Option<u16>,
}

impl FailureDiagnostics {
    pub(super) fn native_reason(self) -> &'static str {
        match self.http_status {
            Some(429) => "upstream_429",
            Some(408 | 504) => "upstream_timeout",
            Some(500..=599) => "upstream_5xx",
            Some(400..=499) => "upstream_4xx",
            _ => match self.failure_class {
                FailureClass::Timeout => "upstream_timeout",
                FailureClass::NativeError if self.rpc_code == Some(-32603) => "app_server_internal",
                FailureClass::NativeError => "app_server_error",
                FailureClass::Eof | FailureClass::Io => "app_server_transport",
                FailureClass::InvalidProtocol => "app_server_protocol",
                FailureClass::Other => "app_server_unavailable",
            },
        }
    }
}

struct PendingWrite {
    bytes: Vec<u8>,
    written: usize,
}

/// A private stdio connection. Never include protocol payloads in errors or logs.
pub struct Rpc {
    _child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
    wire_bytes: Vec<u8>,
    outgoing: VecDeque<PendingWrite>,
    next_id: u64,
    healthy: bool,
    retryable_failure: bool,
    timed_out: bool,
    kill_requested: bool,
    failure_diagnostics: FailureDiagnostics,
    outstanding: Option<(u64, bool)>,
    verified_login: bool,
    rejected_login: bool,
    exportable_login: bool,
    pending: VecDeque<Value>,
    /// The provider's reason for the last rejected refresh, read from stderr.
    refresh_reason: super::owner_refresh::ReasonSlot,
}

impl Rpc {
    pub(super) fn completion_pending(&self) -> bool {
        self.outstanding.is_some()
    }

    pub(super) fn process_exited(&mut self) -> bool {
        self._child.try_wait().ok().flatten().is_some()
    }

    pub(super) async fn terminate(mut self) {
        let _ = self.input.take();
        // A failed protocol read can race with the child finishing its
        // credential journal write. Give that write a bounded grace period
        // before forcing termination.
        if timeout(Duration::from_secs(1), self._child.wait())
            .await
            .is_ok()
        {
            return;
        }
        let _ = self._child.start_kill();
        let _ = timeout(Duration::from_secs(5), self._child.wait()).await;
    }

    /// Retain the RPC on failure so its lease cannot be released without proof
    /// of child death. A later attempt can finish reaping the same killed child.
    pub(super) async fn kill_and_reap(&mut self) -> Result<bool> {
        if self
            ._child
            .try_wait()
            .context("could not inspect owner exit")?
            .is_none()
        {
            drop(self.input.take());
            if !self.kill_requested {
                self._child
                    .start_kill()
                    .context("could not kill unsettled owner; runtime retained")?;
                self.kill_requested = true;
            }
            timeout(Duration::from_secs(5), self._child.wait())
                .await
                .context("killed owner did not exit; runtime retained")?
                .context("could not confirm killed owner exit; runtime retained")?;
        }
        self.outstanding = None;
        self.healthy = false;
        Ok(std::mem::take(&mut self.kill_requested))
    }

    pub(super) fn retryable_failure(&self) -> bool {
        self.retryable_failure
    }

    pub(super) fn retryable_or_timed_out(&self) -> bool {
        self.retryable_failure() || self.timed_out
    }

    pub(super) fn retryable_owner_read(&self) -> bool {
        !self.rejected_login && self.retryable_or_timed_out()
    }

    /// An owner read may fail without Codex attaching a retry marker. A bounded
    /// provider rejection takes precedence over any transport or retry marker.
    pub(super) fn classify_owner_read_failure(
        &mut self,
        error: &OwnerReadError,
        provider_rejected: bool,
    ) {
        if provider_rejected {
            self.rejected_login = true;
        } else if matches!(error, OwnerReadError::AppServer) {
            // A completed native error leaves the protocol synchronized,
            // even when the caller has exhausted its retry budget.
            self.retryable_failure = true;
        }
    }

    pub(super) fn failure_diagnostics(&self) -> FailureDiagnostics {
        FailureDiagnostics {
            http_status: self
                .failure_diagnostics
                .http_status
                .or(self.refresh_reason.status()),
            ..self.failure_diagnostics
        }
    }

    /// A completed native error leaves the stdio protocol synchronized.
    /// Never resume an ambiguous request, dead child, or rejected grant.
    pub(super) fn resume_completed_native_error(&mut self) -> bool {
        if self.refresh_reason.reason().is_some() {
            self.rejected_login = true;
        }
        if self.outstanding.is_some()
            || self.timed_out
            || self.rejected_login
            || !matches!(
                self.failure_diagnostics.failure_class,
                FailureClass::NativeError
            )
            || self.process_exited()
        {
            return false;
        }
        self.healthy = true;
        true
    }

    pub(super) fn timed_out(&self) -> bool {
        self.timed_out
    }

    pub async fn start(binary: &Path, home: &Path) -> Result<Self> {
        let mut rpc = Self::spawn(binary, home, false)?;
        rpc.initialize().await?;
        Ok(rpc)
    }

    pub(super) fn spawn_refresh(
        binary: &Path,
        home: &Path,
        proof: super::relogin::ClearedIdentity<'_>,
    ) -> Result<Self> {
        proof.validate_home(home)?;
        Self::spawn(binary, home, true)
    }

    fn spawn(binary: &Path, home: &Path, isolate_signals: bool) -> Result<Self> {
        let home = if isolate_signals {
            std::fs::canonicalize(home).context("could not resolve credential owner home")?
        } else {
            home.to_owned()
        };
        let binary = if isolate_signals {
            super::process::owner_binary(binary)?
        } else {
            binary.to_path_buf()
        };
        let mut command = Command::new(binary);
        command
            .args([
                "app-server",
                "--stdio",
                "-c",
                "cli_auth_credentials_store=\"file\"",
                "-c",
                "features.daemon_auto_start=false",
            ])
            .env("CODEX_HOME", &home)
            .env_remove("CODEX_ACCESS_TOKEN")
            .env_remove("OPENAI_API_KEY")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            // Codex logs the token endpoint's rejection only to stderr. Only an
            // owner child (isolated, no user prompts) is read; a client
            // session's stderr is never read.
            .stderr(if isolate_signals {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true);
        if isolate_signals {
            command.current_dir(&home).args([
                "-c",
                "model_provider=\"openai\"",
                "-c",
                "forced_login_method=\"chatgpt\"",
            ]);
        }
        if isolate_signals {
            super::process::isolate(&mut command);
        }
        let mut child = command
            .spawn()
            .context("could not start Codex app-server")?;
        let input = child
            .stdin
            .take()
            .expect("configured piped app-server stdin");
        let output = BufReader::new(
            child
                .stdout
                .take()
                .expect("configured piped app-server stdout"),
        );
        let refresh_reason = super::owner_refresh::ReasonSlot::default();
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(super::owner_refresh::forward(
                stderr,
                refresh_reason.clone(),
                |line| eprintln!("{line}"),
            ));
        }
        Ok(Self {
            _child: child,
            input: Some(input),
            output,
            wire_bytes: Vec::new(),
            outgoing: VecDeque::new(),
            next_id: 0,
            healthy: true,
            retryable_failure: false,
            timed_out: false,
            kill_requested: false,
            failure_diagnostics: FailureDiagnostics::default(),
            outstanding: None,
            verified_login: false,
            rejected_login: false,
            exportable_login: false,
            pending: VecDeque::new(),
            refresh_reason,
        })
    }

    /// The provider's bounded reason for a refresh that just failed. Codex
    /// writes the stderr line before it answers, but the two pipes race, so
    /// wait briefly. `None` when Codex logged no provider rejection: the
    /// failure was something else, such as a usage read error.
    pub(super) async fn refresh_failure_reason(&self) -> Option<&'static str> {
        for _ in 0..10 {
            if let Some(reason) = self.refresh_reason.take() {
                return Some(reason);
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
        None
    }

    pub async fn initialize(&mut self) -> Result<()> {
        self.initialize_with_deadline(Duration::from_secs(90)).await
    }

    pub(super) async fn initialize_with_deadline(&mut self, deadline: Duration) -> Result<()> {
        let result = timeout(deadline, async {
            self.owner_read("initialize", json!({"clientInfo":{"name":"codexctl_central_prototype","version":"0.1.0"},"capabilities":{"experimentalApi":true}}), deadline).await?;
            self.send(json!({"method":"initialized"})).await
        }).await;
        match result {
            Ok(result) => result,
            Err(error) => {
                self.healthy = false;
                self.timed_out = true;
                self.failure_diagnostics.failure_class = FailureClass::Timeout;
                Err(error).context("app-server initialization timed out; completion is unknown")
            }
        }
    }

    pub fn pid(&self) -> Result<u32> {
        self._child.id().context("credential owner already exited")
    }

    pub fn verified_login(&self) -> bool {
        self.verified_login
    }

    pub fn rejected_login(&self) -> bool {
        self.rejected_login
    }
    fn observe_login(&mut self, verifies: bool, response: &Value) {
        if !verifies {
            return;
        }
        if response.get("error").is_none()
            && response
                .pointer("/result/account/type")
                .and_then(Value::as_str)
                == Some("chatgpt")
            && response
                .get("result")
                .and_then(super::owner::supported_native_routing)
                .is_some()
        {
            self.verified_login = true;
        }
    }

    pub(super) async fn remember_exportable_login(&mut self, deadline: Duration) -> Result<String> {
        let status = self
            .call_handled(
                "getAuthStatus",
                json!({"includeToken":true,"refreshToken":false}),
                &mut RejectRequests,
                deadline,
            )
            .await?;
        let native_chatgpt = status.get("authMethod").and_then(Value::as_str) == Some("chatgpt")
            && status.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(true);
        // Pinned file-backed ChatGPT auth suppresses export on permanent refresh
        // failure, including a proactive refresh before our first status call.
        // Empty/unreadable tokens and other auth kinds report a different method.
        self.rejected_login |= native_chatgpt && status.get("authToken") == Some(&Value::Null);
        self.exportable_login = native_chatgpt
            && status
                .get("authToken")
                .and_then(Value::as_str)
                .is_some_and(|t| !t.is_empty());
        if !self.exportable_login {
            bail!("native owner did not load the supplied cached ChatGPT login");
        }
        Ok(status["authToken"]
            .as_str()
            .context("missing exported login")?
            .to_owned())
    }

    pub(super) async fn inspect_rejection(&mut self, deadline: Duration) {
        // A completed RPC error can mean configuration or routing failure. Never
        // infer rejection from its code or message. An unfinished call stays fenced.
        if self.rejected_login || !self.exportable_login || self.outstanding.is_some() {
            return;
        }
        let healthy_before_inspection = self.healthy;
        self.healthy = true;
        let status = self
            .call_handled(
                "getAuthStatus",
                json!({"includeToken":true,"refreshToken":false}),
                &mut RejectRequests,
                deadline,
            )
            .await;
        // Require an exportable cached ChatGPT token before the force attempt.
        // Its later suppression is pinned Codex's permanent-failure evidence.
        self.rejected_login |= status.as_ref().is_ok_and(|s| {
            s.get("authMethod").and_then(Value::as_str) == Some("chatgpt")
                && s.get("authToken") == Some(&Value::Null)
                && s.get("requiresOpenaiAuth").and_then(Value::as_bool) == Some(true)
        });
        self.healthy = healthy_before_inspection && status.is_ok() && !self.rejected_login;
    }

    pub async fn shutdown(&mut self) -> Result<()> {
        if !self.settle_and_stop().await?.success() {
            bail!("owner exited unsuccessfully; runtime retained");
        }
        Ok(())
    }

    pub(super) async fn settle_and_stop(&mut self) -> Result<std::process::ExitStatus> {
        // A foreground deadline can cancel a callback reply midway through its
        // JSON line. Finish that exact write before waiting for the child.
        self.flush_pending().await?;
        // Do not close stdin while a timed-out request can still rotate credentials.
        if let Some((id, verifies)) = self.outstanding {
            timeout(Duration::from_secs(180), async {
                loop {
                    let response = self.read_wire().await?;
                    if response.get("id") == Some(&json!(id)) && response.get("method").is_none() {
                        self.outstanding = None;
                        self.observe_login(verifies, &response);
                        return Ok::<(), anyhow::Error>(());
                    }
                    if response.get("id").is_some() && response.get("method").is_some() {
                        self.send(json!({"id":response["id"],"error":{"code":-32601,"message":"server stopping"}})).await?;
                    }
                }
            }).await.context("owner request did not settle; runtime retained")??;
        }
        drop(self.input.take());
        timeout(Duration::from_secs(30), self._child.wait())
            .await
            .context("owner did not exit; runtime retained")?
            .context("could not confirm owner exit; runtime retained")
    }

    /// After an EOF/protocol failure, close stdin and wait without killing the
    /// child. This establishes the dead-child condition before its journal is
    /// used for recovery.
    pub(super) async fn wait_after_eof(&mut self) -> bool {
        drop(self.input.take());
        matches!(
            timeout(Duration::from_secs(30), self._child.wait()).await,
            Ok(Ok(_))
        )
    }

    pub async fn send(&mut self, value: Value) -> Result<()> {
        let mut bytes = serde_json::to_vec(&value)?;
        bytes.push(b'\n');
        self.outgoing.push_back(PendingWrite { bytes, written: 0 });
        self.flush_pending().await
    }

    async fn flush_pending(&mut self) -> Result<()> {
        if self.outgoing.is_empty() {
            return Ok(());
        }
        let input = self.input.as_mut().context("app-server input is closed")?;
        let result = async {
            while let Some(write) = self.outgoing.front_mut() {
                while write.written < write.bytes.len() {
                    // AsyncWriteExt::write is cancellation safe. Record each
                    // completed write before another await can be canceled.
                    let count = input.write(&write.bytes[write.written..]).await?;
                    if count == 0 {
                        return Err(std::io::Error::from(std::io::ErrorKind::WriteZero));
                    }
                    write.written += count;
                }
                input.flush().await?;
                self.outgoing.pop_front();
            }
            Ok(())
        }
        .await;
        if result.is_err() {
            self.failure_diagnostics.failure_class = FailureClass::Io;
        }
        Ok(result?)
    }

    pub async fn receive(&mut self) -> Result<Value> {
        if let Some(message) = self.pending.pop_front() {
            return Ok(message);
        }
        self.read_wire().await
    }

    async fn read_wire(&mut self) -> Result<Value> {
        let read = timeout(
            Duration::from_secs(180),
            self.output.read_until(b'\n', &mut self.wire_bytes),
        )
        .await;
        let count = match read {
            Ok(Ok(count)) => count,
            Ok(Err(error)) => {
                self.failure_diagnostics.failure_class = FailureClass::Io;
                return Err(error.into());
            }
            Err(error) => {
                self.failure_diagnostics.failure_class = FailureClass::Timeout;
                return Err(error).context("app-server notification timed out");
            }
        };
        if count == 0 {
            self.failure_diagnostics.failure_class = FailureClass::Eof;
            bail!("app-server closed its connection");
        }
        let bytes = std::mem::take(&mut self.wire_bytes);
        serde_json::from_slice(&bytes)
            .inspect_err(|_| self.failure_diagnostics.failure_class = FailureClass::InvalidProtocol)
            .context("invalid app-server protocol message")
    }

    #[cfg(test)]
    pub async fn call(&mut self, method: &str, params: Value) -> Result<Value> {
        self.call_handled(method, params, &mut RejectRequests, Duration::from_secs(90))
            .await
    }

    pub(super) async fn owner_read(
        &mut self,
        method: &str,
        params: Value,
        deadline: Duration,
    ) -> std::result::Result<Value, OwnerReadError> {
        self.call_handled_typed(method, params, &mut RejectRequests, deadline)
            .await
    }

    pub async fn call_handled(
        &mut self,
        method: &str,
        params: Value,
        handler: &mut impl RequestHandler,
        deadline: Duration,
    ) -> Result<Value> {
        self.call_handled_typed(method, params, handler, deadline)
            .await
            .map_err(OwnerReadError::into_anyhow)
    }

    async fn call_handled_typed(
        &mut self,
        method: &str,
        params: Value,
        handler: &mut impl RequestHandler,
        deadline: Duration,
    ) -> std::result::Result<Value, OwnerReadError> {
        // Permanent rejection belongs to this child and grant, even if its
        // stderr arrives after the preceding RPC reply or during retry backoff.
        // Keep it for the owner to log and count instead of discarding evidence.
        if self.refresh_reason.reason().is_some() {
            self.rejected_login = true;
        }
        if self.rejected_login {
            return Err(anyhow::anyhow!("app-server login rejected by provider").into());
        }
        self.failure_diagnostics = FailureDiagnostics::default();
        if !self.healthy {
            return Err(anyhow::anyhow!(
                "app-server connection is unavailable after a protocol failure"
            )
            .into());
        }
        self.next_id += 1;
        let id = self.next_id;
        let verifies = method == "account/read" && params.get("refreshToken") == Some(&json!(true));
        self.outstanding = Some((id, verifies));
        // Transient status metadata is call-scoped. Permanent evidence above
        // remains attached to the grant until the owner consumes it.
        self.refresh_reason.clear_status();
        let operation = async {
            self.send(json!({"id":id,"method":method,"params":params}))
                .await?;
            loop {
                let response = self.read_wire().await?;
                if response.get("id") == Some(&json!(id)) && response.get("method").is_none() {
                    self.outstanding = None;
                    self.observe_login(verifies, &response);
                    if response.get("error").is_some() {
                        self.failure_diagnostics = FailureDiagnostics {
                            failure_class: FailureClass::NativeError,
                            rpc_code: response.pointer("/error/code").and_then(Value::as_i64),
                            has_data_retryable: response.pointer("/error/data/retryable").is_some(),
                            http_status: response
                                .pointer("/error/data/http_status")
                                .and_then(Value::as_u64)
                                .filter(|status| (400..=599).contains(status))
                                .map(|status| status as u16),
                        };
                        // Only these completed, pinned policy errors are safe
                        // refusals. Never log or retain native protocol payloads.
                        if method == "account/read"
                            && response.pointer("/error/code").and_then(Value::as_i64)
                                == Some(-32603)
                            && matches!(
                                response.pointer("/error/message").and_then(Value::as_str),
                                Some(
                                    "workspace routing discovery missing backend origin"
                                        | "workspace routing discovery has invalid account routing override"
                                )
                            )
                        {
                            return Err(OwnerReadError::RoutingPolicy);
                        }
                        if method == "account/rateLimits/read"
                            && response.pointer("/error/code").and_then(Value::as_i64)
                                == Some(-32000)
                            && response.pointer("/error/data/retryable") == Some(&json!(true))
                        {
                            return Err(OwnerReadError::RetryableUsageRead);
                        }
                        return Err(OwnerReadError::AppServer);
                    }
                    return response
                        .get("result")
                        .cloned()
                        .context("app-server response has no result")
                        .map_err(OwnerReadError::Other);
                }
                if response.get("id").is_none() {
                    if !handler.keep_notifications() {
                        continue;
                    }
                    if self.pending.len() >= 1024 {
                        return Err(anyhow::anyhow!("too many app-server notifications").into());
                    }
                    self.pending.push_back(response);
                    continue;
                }
                if response.get("id").is_some() && response.get("method").is_some() {
                    let mut reply = handler.handle(response.clone()).await?;
                    reply["id"] = response["id"].clone();
                    self.send(reply).await?;
                }
            }
        };
        match timeout(deadline, operation).await {
            Ok(result) => {
                if result.as_ref().is_err_and(|error| {
                    !matches!(
                        error,
                        OwnerReadError::RoutingPolicy | OwnerReadError::AppServer
                    )
                }) {
                    self.healthy = false;
                    self.retryable_failure = true;
                }
                result
            }
            Err(_) => {
                self.healthy = false;
                self.timed_out = true;
                self.failure_diagnostics.failure_class = FailureClass::Timeout;
                Err(anyhow::anyhow!("app-server request timed out; completion is unknown").into())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    fn fixture(home: &Path) -> std::path::PathBuf {
        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        store::atomic_write(
            &home.join("rpc-fixture.json"),
            &serde_json::to_vec(&json!({
                "mode_file": home.join("mode"),
                "refresh_counter": home.join("count"),
            }))
            .unwrap(),
        )
        .unwrap();
        fixture
    }

    #[tokio::test]
    #[cfg(target_os = "linux")]
    async fn rpc_fixture_starts_while_a_fork_holds_the_old_wrapper_writable() {
        let root = tempfile::tempdir().unwrap();
        store::atomic_write(&root.path().join("mode"), b"forced-refresh-invalid-grant").unwrap();
        let binary = fixture(root.path());
        let temporary_script = root.path().join("codex");
        // Retain the legacy inode even after the fixture uses an immutable launcher.
        if !temporary_script.exists() {
            store::atomic_write(&temporary_script, b"#!/bin/sh\nexit 0\n").unwrap();
        }
        let _holder = crate::central::launcher_test_support::WriterHolder::hold(&temporary_script);
        let mut rpc = Rpc::start(&binary, root.path())
            .await
            .expect("RPC fixture must start while the fork holds the old wrapper writable");
        assert!(
            rpc.call("account/read", json!({"refreshToken":true}))
                .await
                .is_err()
        );
        assert_eq!(rpc.refresh_failure_reason().await, None);
        rpc.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn when_a_refresh_times_out_then_the_process_stays_alive_to_finish_its_write() {
        let root = tempfile::tempdir().unwrap();
        let payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"sub":"synthetic-user"})).unwrap());
        store::atomic_write(&root.path().join("auth.json"), &serde_json::to_vec(&json!({"tokens":{"access_token":format!("header.{payload}."),"refresh_token":"synthetic"}})).unwrap()).unwrap();
        store::atomic_write(&root.path().join("mode"), b"slow").unwrap();
        store::atomic_write(&root.path().join("count"), b"0").unwrap();
        let wrapper = fixture(root.path());
        let mut rpc = Rpc::start(&wrapper, root.path()).await.unwrap();

        store::atomic_write(&root.path().join("mode"), b"billing-error-private").unwrap();
        assert!(
            rpc.call("account/rateLimits/read", json!({}))
                .await
                .is_err()
        );
        let failure = rpc.failure_diagnostics();
        assert_eq!(json!(failure.failure_class), "native_error");
        assert_eq!(failure.rpc_code, Some(-32000));
        assert!(failure.has_data_retryable);
        store::atomic_write(&root.path().join("mode"), b"slow").unwrap();
        rpc.call("account/read", json!({"refreshToken":false}))
            .await
            .unwrap();
        assert_eq!(rpc.failure_diagnostics().rpc_code, None);
        assert!(!rpc.failure_diagnostics().has_data_retryable);

        let result = rpc
            .call_handled(
                "account/read",
                json!({"refreshToken":true}),
                &mut RejectRequests,
                Duration::from_millis(30),
            )
            .await;

        assert!(result.is_err());
        assert!(!rpc.retryable_failure());
        assert!(rpc.timed_out());
        let failure = rpc.failure_diagnostics();
        assert_eq!(json!(failure.failure_class), "timeout");
        assert_eq!(failure.rpc_code, None);
        assert!(!failure.has_data_retryable);
        assert!(rpc._child.try_wait().unwrap().is_none());
        assert!(
            rpc.call("account/read", json!({"refreshToken":false}))
                .await
                .is_err()
        );
        let refused = rpc.failure_diagnostics();
        assert_eq!(json!(refused.failure_class), "other");
        assert_eq!(refused.rpc_code, None);
        assert!(!refused.has_data_retryable);
        rpc.shutdown().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(root.path().join("count")).unwrap(),
            "1"
        );
        let auth: Value =
            serde_json::from_slice(&std::fs::read(root.path().join("auth.json")).unwrap()).unwrap();
        assert_eq!(auth["tokens"]["refresh_token"], "synthetic-rotated-refresh");
    }
    #[tokio::test]
    async fn an_exited_childs_broken_input_pipe_is_reported_as_io() {
        let root = tempfile::tempdir().unwrap();
        store::atomic_write(&root.path().join("mode"), b"").unwrap();
        let wrapper = fixture(root.path());
        let mut rpc = Rpc::start(&wrapper, root.path()).await.unwrap();
        rpc._child.kill().await.unwrap();
        let error = rpc
            .call("account/read", json!({"refreshToken":false}))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::BrokenPipe
        );
        let failure = rpc.failure_diagnostics();
        assert_eq!(json!(failure.failure_class), "io");
        assert_eq!(failure.rpc_code, None);
        assert!(!failure.has_data_retryable);
        assert!(rpc.retryable_failure());
    }

    #[tokio::test]
    async fn a_client_child_stderr_is_never_read() {
        // Client sessions carry user prompts; only owner children are read.
        let root = tempfile::tempdir().unwrap();
        let payload =
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"sub":"synthetic-user"})).unwrap());
        store::atomic_write(&root.path().join("auth.json"), &serde_json::to_vec(&json!({"tokens":{"access_token":format!("header.{payload}."),"refresh_token":"synthetic"}})).unwrap()).unwrap();
        store::atomic_write(&root.path().join("mode"), b"forced-refresh-invalid-grant").unwrap();
        let wrapper = fixture(root.path());
        let mut rpc = Rpc::start(&wrapper, root.path()).await.unwrap();
        assert!(
            rpc.call("account/read", json!({"refreshToken":true}))
                .await
                .is_err()
        );
        assert_eq!(rpc.refresh_failure_reason().await, None);
    }

    #[tokio::test]
    async fn when_a_client_child_starts_then_it_stays_in_the_terminal_process_group() {
        let root = tempfile::tempdir().unwrap();

        let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        let rpc = Rpc::start(&fixture, root.path()).await.unwrap();
        let child_group = unsafe { libc::getpgid(rpc._child.id().unwrap() as i32) };

        assert_eq!(child_group, unsafe { libc::getpgrp() });
    }
}
