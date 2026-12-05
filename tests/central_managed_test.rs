#![cfg(feature = "central-prototype")]
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

use codexctl::{central, store};

use serde_json::{Value, json};

use std::{
    io::{BufRead, BufReader},
    path::PathBuf,
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Server {
    root: tempfile::TempDir,
    child: Child,
    url: String,
    http: reqwest::blocking::Client,
    amir: String,
    alex: String,
}

#[path = "fixtures/readiness.rs"]
mod readiness;

#[path = "fixtures/relay.rs"]
mod relay_fixture;

#[path = "central_managed_test/identity_and_renewal.rs"]
mod identity_and_renewal;
#[path = "central_managed_test/loans_app_auth_and_resume.rs"]
mod loans_app_auth_and_resume;
#[path = "central_managed_test/multi_user_and_migration.rs"]
mod multi_user_and_migration;
#[path = "central_managed_test/owner_recovery.rs"]
mod owner_recovery;
#[path = "central_managed_test/pinned_and_rate.rs"]
mod pinned_and_rate;
#[path = "central_managed_test/relay_and_metrics.rs"]
mod relay_and_metrics;
#[path = "central_managed_test/resets_and_status.rs"]
mod resets_and_status;
#[path = "central_managed_test/service_and_add.rs"]
mod service_and_add;
#[path = "central_managed_test/sso_enrollment.rs"]
mod sso_enrollment;
fn auth(subject: &str, account: &str) -> Value {
    auth_with_expiry(subject, account, 4102444800)
}

fn auth_with_expiry(subject: &str, account: &str, expires: i64) -> Value {
    let payload=URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"sub":subject,"iat":2000000000_u64,"exp":expires,"https://api.openai.com/auth":{"chatgpt_account_id":account,"chatgpt_plan_type":"pro"}})).unwrap());
    json!({"tokens":{"access_token":format!("header.{payload}."),"refresh_token":"synthetic-refresh","account_id":account}})
}

impl Server {
    fn login_request(
        &self,
        token: &str,
        operation: &str,
        alias: &str,
        id: &str,
    ) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/relogin/{operation}", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"id":id}))
            .send()
            .unwrap()
    }
    fn add_request(
        &self,
        token: &str,
        operation: &str,
        alias: &str,
        id: &str,
        label: Option<&str>,
    ) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/accounts/login/{operation}", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"id":id,"label":label}))
            .send()
            .unwrap()
    }
    fn await_add(&self, token: &str, alias: &str, id: &str, terminal: &str) -> Value {
        for _ in 0..500 {
            let status: Value = self
                .add_request(token, "status", alias, id, None)
                .json()
                .unwrap();
            if status["status"] == terminal {
                return status;
            }
            if matches!(
                status["status"].as_str(),
                Some("completed" | "failed" | "canceled")
            ) {
                panic!("unexpected add result: {status}");
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("add did not finish");
    }
    fn add_state(&self, user: &str, alias: &str) -> PathBuf {
        let key = digest(&format!("{user}\0{}", alias.to_ascii_lowercase()));
        self.root.path().join("state/account-logins").join(key)
    }
    fn user_of(&self, token: &str) -> &'static str {
        if token == self.alex { "alex" } else { "amir" }
    }
    fn add_home(&self, token: &str, alias: &str, id: &str) -> PathBuf {
        self.add_state(self.user_of(token), alias)
            .join(format!("relogin/{id}/home"))
    }
    fn add_record(&self, token: &str, alias: &str, id: &str) -> Value {
        let path = self
            .add_state(self.user_of(token), alias)
            .join(format!("relogin/{id}/record.json"));
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }
    fn add_operations(&self, token: &str, alias: &str) -> usize {
        std::fs::read_dir(self.add_state(self.user_of(token), alias).join("relogin"))
            .map(|entries| entries.count())
            .unwrap_or(0)
    }
    fn release_login(&self, subject: &str, account: &str) {
        store::atomic_write(
            &self.root.path().join("login-release"),
            &serde_json::to_vec(&auth(subject, account)).unwrap(),
        )
        .unwrap();
    }
    fn register(&self, device: &str, user: &str) -> String {
        let path = self.root.path().join(format!("{device}.token"));
        central::register(
            &self.root.path().join("state"),
            device,
            "sawmills",
            user,
            &path,
        )
        .unwrap();
        std::fs::read_to_string(path).unwrap()
    }
    fn await_login(&self, token: &str, alias: &str, id: &str, terminal: &str) -> Value {
        for _ in 0..200 {
            let status: Value = self
                .login_request(token, "status", alias, id)
                .json()
                .unwrap();
            if status["status"] == terminal {
                return status;
            }
            if matches!(
                status["status"].as_str(),
                Some("completed" | "failed" | "canceled")
            ) {
                panic!("unexpected login result: {}", status["status"]);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("login did not finish");
    }
    fn start() -> Self {
        Self::start_with_metrics_token(true)
    }
    fn start_with_metrics_token(configured: bool) -> Self {
        let root = tempfile::tempdir().unwrap();
        let state = root.path().join("state");
        let key = root.path().join("key");
        central::managed::setup(&state, &key).unwrap();
        store::atomic_write(
            &state.join("users.json"),
            &serde_json::to_vec(&vec![
                central::managed::User {
                    id: "amir".into(),
                    email: "amir@sawmills.ai".into(),
                    enabled: true,
                    oidc_identity: None,
                },
                central::managed::User {
                    id: "alex".into(),
                    email: "alex@sawmills.ai".into(),
                    enabled: true,
                    oidc_identity: None,
                },
            ])
            .unwrap(),
        )
        .unwrap();
        central::register(
            &state,
            "amir-laptop",
            "sawmills",
            "amir",
            &root.path().join("amir.token"),
        )
        .unwrap();
        central::register(
            &state,
            "alex-laptop",
            "sawmills",
            "alex",
            &root.path().join("alex.token"),
        )
        .unwrap();
        if configured {
            store::atomic_write(
                &root.path().join("metrics.token"),
                b"synthetic-monitoring-credential-only",
            )
            .unwrap();
        }
        store::atomic_write(&root.path().join("mode"), b"").unwrap();
        store::atomic_write(&root.path().join("count"), b"0").unwrap();
        store::atomic_write(&root.path().join("retry-clock"), b"0").unwrap();
        store::atomic_write(&root.path().join("launch-count"), b"0").unwrap();
        let (child, url) = Self::spawn(&root);
        let amir = std::fs::read_to_string(root.path().join("amir.token")).unwrap();
        let alex = std::fs::read_to_string(root.path().join("alex.token")).unwrap();
        Self {
            root,
            child,
            url,
            http: reqwest::blocking::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap(),
            amir,
            alex,
        }
    }
    fn spawn(root: &tempfile::TempDir) -> (Child, String) {
        Self::spawn_binary(
            root,
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py"),
        )
    }
    fn spawn_binary(root: &tempfile::TempDir, binary: &std::path::Path) -> (Child, String) {
        Self::spawn_binary_with_flags(root, binary, &[])
    }
    fn spawn_binary_with_flags(
        root: &tempfile::TempDir,
        binary: &std::path::Path,
        flags: &[&str],
    ) -> (Child, String) {
        Self::spawn_binary_with_recovery(root, binary, flags, Some("1"))
    }
    fn spawn_binary_with_recovery(
        root: &tempfile::TempDir,
        binary: &std::path::Path,
        flags: &[&str],
        recovery: Option<&str>,
    ) -> (Child, String) {
        let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl-central"));
        command.env_remove("CODEXCTL_CENTRAL_BACKGROUND_RECOVERY");
        if let Some(value) = recovery {
            command.env("CODEXCTL_CENTRAL_BACKGROUND_RECOVERY", value);
        }
        command
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .args(["serve", "--state"])
            .arg(root.path().join("state"))
            .arg("--key-file")
            .arg(root.path().join("key"));
        if root.path().join("metrics.token").exists() {
            command
                .arg("--metrics-token-file")
                .arg(root.path().join("metrics.token"));
        }
        let mut child = command
            .args([
                "--listen",
                "127.0.0.1:0",
                "--public-url",
                "http://127.0.0.1:8787",
                "--codex-bin",
            ])
            .arg(binary)
            .args(flags)
            // Synthetic access credentials must never reach an external usage API.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("https_proxy", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .env("CENTRAL_TEST_MODE_FILE", root.path().join("mode"))
            .env("CENTRAL_TEST_REFRESH_COUNTER", root.path().join("count"))
            .env("CENTRAL_TEST_RETRY_CLOCK", root.path().join("retry-clock"))
            .env(
                "CENTRAL_TEST_LAUNCH_COUNTER",
                root.path().join("launch-count"),
            )
            .env("CENTRAL_TEST_KEY_FILE", root.path().join("key"))
            .env("CENTRAL_TEST_OWNER_CWD_FILE", root.path().join("owner-cwd"))
            .env("CENTRAL_TEST_RECOVERY_INTERVAL_MS", "20")
            .stdout(Stdio::piped())
            .stderr(std::fs::File::create(root.path().join("server.stderr")).unwrap())
            .spawn()
            .unwrap();
        let mut line = String::new();
        let listening = BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .map_err(|error| format!("stdout_read ({:?})", error.kind()))
            .and_then(|_| {
                serde_json::from_str::<Value>(&line).map_err(|_| "invalid_json".to_owned())
            })
            .and_then(|ready| {
                ready["listening"]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| "missing_listening".to_owned())
            });
        let listening = match listening {
            Ok(listening) => listening,
            Err(reason) => {
                let _ = child.kill();
                let _ = child.wait();
                eprintln!(
                    "server.stderr (sanitized tail):\n{}",
                    Self::stderr_tail(root.path())
                );
                panic!("managed server must start ({reason})");
            }
        };
        (child, format!("http://{listening}"))
    }
    fn import(
        &self,
        token: &str,
        alias: &str,
        subject: &str,
        account: &str,
    ) -> reqwest::blocking::Response {
        self.import_auth(token, alias, auth(subject, account))
    }
    fn import_expiring(
        &self,
        token: &str,
        alias: &str,
        subject: &str,
        account: &str,
    ) -> reqwest::blocking::Response {
        self.import_auth(
            token,
            alias,
            auth_with_expiry(subject, account, chrono::Utc::now().timestamp() + 1800),
        )
    }
    fn import_auth(&self, token: &str, alias: &str, auth: Value) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/accounts", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"label":"Personal","auth":auth}))
            .send()
            .unwrap()
    }
    fn import_expired(
        &self,
        token: &str,
        alias: &str,
        subject: &str,
        account: &str,
    ) -> reqwest::blocking::Response {
        self.import_auth(token, alias, auth_with_expiry(subject, account, 1))
    }
    fn accounts(&self, token: &str) -> Value {
        self.http
            .get(format!("{}/v1/accounts", self.url))
            .bearer_auth(token)
            .send()
            .unwrap()
            .json()
            .unwrap()
    }
    fn token(
        &self,
        token: &str,
        alias: &str,
        previous: Option<&str>,
    ) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/token", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"previousRevision":previous,"billing":true}))
            .send()
            .unwrap()
    }
    fn token_without_billing(&self, token: &str, alias: &str) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/token", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias}))
            .send()
            .unwrap()
    }
    fn token_with_account(
        &self,
        token: &str,
        alias: &str,
        account_id: &str,
    ) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/token", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"accountId":account_id,"billing":true}))
            .send()
            .unwrap()
    }
    fn advance_rotation_clock(&self) {
        let path = self.root.path().join("retry-clock");
        let now: u64 = std::fs::read_to_string(&path)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        store::atomic_write(&path, (now + 61_000).to_string().as_bytes()).unwrap();
    }

    fn stderr_tail(root: &std::path::Path) -> String {
        use std::io::{Read, Seek, SeekFrom};

        let read_tail = || -> std::io::Result<(u64, Vec<u8>)> {
            let mut file = std::fs::File::open(root.join("server.stderr"))?;
            let start = file.metadata()?.len().saturating_sub(4096);
            file.seek(SeekFrom::Start(start))?;
            let mut bytes = Vec::new();
            file.take(4096).read_to_end(&mut bytes)?;
            Ok((start, bytes))
        };
        let Ok((start, bytes)) = read_tail() else {
            return "[stderr unavailable]".into();
        };
        let text = String::from_utf8_lossy(&bytes);
        let text = if start > 0 {
            text.split_once('\n').map_or("", |(_, rest)| rest)
        } else {
            &text
        };
        let mut lines: Vec<_> = text.lines().rev().take(16).collect();
        lines.reverse();
        let mut output = Vec::new();
        for line in lines {
            let Ok(record) = serde_json::from_str::<Value>(line) else {
                output.push("[unstructured stderr omitted]".into());
                continue;
            };
            let mut safe = serde_json::Map::new();
            // Only fixed diagnostic vocabulary may reach CI; credentials and
            // arbitrary detail strings are never copied from the log.
            for key in ["operation", "stage", "reason", "failure_class", "sqlstate"] {
                if let Some(value) = record.get(key).and_then(Value::as_str) {
                    const DIAGNOSTIC_VALUES: &str = "
                        55P03
                        abandoned_release_failed account_already_owned account_catalog account_changed
                        account_import_retained account_login_unavailable account_mismatch account_not_found
                        account_reconcile account_rename_unavailable account_renamed account_unavailable
                        acquire_lease admission alias_exists alias_identity_conflict alias_renamed alias_required
                        ambiguous_alias backfill borrowed borrowed_usage borrower_ambiguous broker broker_request
                        browser_sessions browser_sessions_probe_failed browser_sessions_unavailable
                        browser_sign_in_required catalog_task_failed catalog_usage central_store_mirror child
                        cleanup clear clear_failed company_identity_required connect_timeout consume_enrollment
                        dashboard_actions_unavailable dashboard_already_revoked dashboard_audit_failed
                        dashboard_auth_time_refused dashboard_failure dashboard_form_refused
                        dashboard_guard_unavailable dashboard_machine_not_found dashboard_origin_refused
                        dashboard_registry_changed db_error ddl deadline device_not_found device_polling
                        enrollment_capacity enrollment_expired enrollment_unavailable failed fenced_write
                        forbidden forced_refresh heartbeat http http_rejected identity_link_refused
                        identity_migration import_unavailable initialize invalid_alias invalid_approval
                        invalid_auth invalid_browser_login invalid_browser_origin invalid_device_name
                        invalid_label invalid_relay_event invalid_request invalid_session_id invalid_sso_state
                        journal_identity_unresolved lease_lost lease_recovered lease_recovery_retry
                        lease_renewal_retry live_session live_session_failed live_session_queue loan loan_ended
                        loan_exists loan_not_found loan_paused loan_retire_failed loan_store_failed lock_timeout
                        login_add login_belongs_to_another_device login_failure_report login_holder login_pending
                        login_polling login_recovery login_settlement machine_revoke metrics_unauthorized native
                        owner owner_child owner_refresh owner_settlement owner_unavailable persistence_failed
                        polling_settlement provider recovery_failed redeem refresh refresh_disabled refresh_failed
                        refresh_fenced refresh_in_progress registry_busy registry_changed registry_unavailable
                        relay_event_rate_limited relay_rate_limiter_unavailable relogin relogin_add_admission
                        relogin_commit_pending relogin_failed relogin_identity_unresolved relogin_not_found
                        relogin_reserved relogin_stopped relogin_unavailable rename rename_blocked_by_loan
                        rename_relaunch_failed renew replica_lost report_unavailable reset_auth_rejected
                        reset_read_failed reset_redeem_failed reset_redemption reset_rejected reset_unavailable
                        resets retire save_account save_unavailable schema_migration server_busy server_stopping
                        session_capacity settlement settlement_killed shared_revision_unreadable slow_down
                        sso_denied sso_unavailable startup statement_timeout stderr terminal_save token_evidence
                        token_evidence_clear_failed token_request unauthorized unsupported_workspace_routing
                        user_disabled user_unavailable verification verification_requires_refresh
                    ";
                    let value = if DIAGNOSTIC_VALUES
                        .split_ascii_whitespace()
                        .any(|known| known == value)
                    {
                        value
                    } else {
                        "[redacted]"
                    };
                    safe.insert(key.into(), json!(value));
                }
            }
            if let Some(status @ 100..=599) = record.get("status").and_then(Value::as_u64) {
                safe.insert("status".into(), json!(status));
            }
            output.push(if safe.is_empty() {
                "[stderr record omitted]".into()
            } else {
                Value::Object(safe).to_string()
            });
        }
        let mut output = output.join("\n");
        output.truncate(output.len().min(4096));
        output
    }

    fn stop(&mut self) {
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        assert!(self.child.wait().unwrap().success());
    }
    fn restart(&mut self) {
        let (child, url) = Self::spawn(&self.root);
        self.child = child;
        self.url = url;
    }
    fn cli(&self, home: &std::path::Path, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .args(args)
            .env("HOME", home)
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap()
    }
    #[cfg(unix)]
    fn cli_from_fresh_parent(&self, home: &std::path::Path, args: &[&str]) -> std::process::Output {
        // Keep the shell alive while the helper runs, so it is a distinct Codex parent.
        Command::new("sh")
            .args(["-c", "\"$@\"; exit \"$?\"", "token-parent"])
            .arg(env!("CARGO_BIN_EXE_codexctl"))
            .args(args)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("HOME", home)
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap()
    }
    fn connected_home(&self) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".codexctl/central");
        store::ensure_private_dir(&directory).unwrap();
        let token = directory.join(".device.token");
        store::atomic_write(&token, self.amir.as_bytes()).unwrap();
        store::atomic_write(
            &directory.join(".server.json"),
            &serde_json::to_vec(&json!({"server":self.url,"token_file":token,"user_id":"amir"}))
                .unwrap(),
        )
        .unwrap();
        home
    }
}

impl Server {
    fn rename(&self, token: &str, alias: &str, new_alias: &str) -> reqwest::blocking::Response {
        self.http
            .post(format!("{}/v1/accounts/rename", self.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"newAlias":new_alias}))
            .send()
            .unwrap()
    }
    fn aliases(&self, token: &str) -> Vec<String> {
        let mut aliases: Vec<String> = self
            .accounts(token)
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a["alias"].as_str().unwrap().to_owned())
            .collect();
        aliases.sort();
        aliases
    }
}

fn digest(alias: &str) -> String {
    use sha2::Digest;
    format!("{:x}", sha2::Sha256::digest(alias.as_bytes()))
}

fn assert_no_refresh_token(root: &std::path::Path) {
    for entry in walk(root) {
        let bytes = std::fs::read(&entry).unwrap_or_default();
        assert!(
            !String::from_utf8_lossy(&bytes).contains("synthetic-refresh"),
            "client file holds a refresh token: {}",
            entry.display()
        );
    }
}

fn walk(root: &std::path::Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            files.extend(walk(&path));
        } else {
            files.push(path);
        }
    }
    files
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if std::thread::panicking() {
            eprintln!(
                "server.stderr (sanitized tail):\n{}",
                Self::stderr_tail(self.root.path())
            );
        }
    }
}

fn local_profile(home: &std::path::Path, alias: &str) -> PathBuf {
    let directory = home.join(".codexctl/profiles").join(alias);
    store::atomic_write(
        &directory.join("meta.json"),
        &serde_json::to_vec(&json!({"alias":alias,"saved_at":"2026-10-02T00:00:00Z"})).unwrap(),
    )
    .unwrap();
    // An unreadable credential must still leave the profile visible.
    store::atomic_write(&directory.join("auth.json"), b"{}").unwrap();
    directory
}

fn api_read_fails(path: &std::path::Path) -> bool {
    codexctl::api::read_auth_json(path).is_err()
}

struct EnrollmentServer {
    server: Server,
    issuer: Child,
}

impl EnrollmentServer {
    fn start(identity: Value) -> Self {
        Self::with_sso(identity, json!({}))
    }
    fn with_sso(identity: Value, extra: Value) -> Self {
        Self::with_setup(identity, extra, |_, _| {})
    }
    fn with_setup(
        identity: Value,
        extra: Value,
        setup: impl FnOnce(&Server, &readiness::ReadyChild),
    ) -> Self {
        let mut server = Server::start();
        server.stop();
        store::atomic_write(
            &server.root.path().join("identity.json"),
            &serde_json::to_vec(&identity).unwrap(),
        )
        .unwrap();
        let issuer = readiness::ReadyChild::start(
            Command::new("python3")
                .arg(
                    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                        .join("tests/fixtures/company_oidc.py"),
                )
                .arg(server.root.path()),
            &server.root.path().join("oidc-startup.log"),
            Duration::from_secs(20),
        )
        .unwrap_or_else(|error| panic!("OIDC issuer must start: {error}"));
        setup(&server, &issuer);
        let ready = &issuer.ready;
        let secret = server.root.path().join("oidc.secret");
        store::atomic_write(&secret, b"synthetic-company-client-secret").unwrap();
        let mut configuration = json!({"issuer":ready["issuer"],"client_id":"codexctl-test","client_secret_file":secret,"allowed_domains":["sawmills.ai"]});
        configuration
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let sso = server.root.path().join("sso.json");
        store::atomic_write(&sso, &serde_json::to_vec(&configuration).unwrap()).unwrap();
        Self::spawn_broker(&mut server);
        Self {
            server,
            issuer: issuer.into_child(),
        }
    }
    fn spawn_broker(server: &mut Server) {
        let address = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        Self::spawn_broker_at(server, address);
    }
    fn spawn_broker_at(server: &mut Server, mut address: std::net::SocketAddr) {
        for attempt in 1..=3 {
            match Self::try_spawn_broker_at(server, address) {
                Ok(()) => return,
                Err(error) => {
                    if !error.bind_conflict() || attempt == 3 {
                        panic!("SSO server must start: {error}");
                    }
                    address = std::net::TcpListener::bind("127.0.0.1:0")
                        .unwrap()
                        .local_addr()
                        .unwrap();
                }
            }
        }
    }
    fn try_spawn_broker_at(
        server: &mut Server,
        address: std::net::SocketAddr,
    ) -> Result<(), readiness::StartupFailure> {
        let sso = server.root.path().join("sso.json");
        let url = format!("http://{address}");
        let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl-central"));
        command
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .args(["serve", "--state"])
            .arg(server.root.path().join("state"))
            .arg("--key-file")
            .arg(server.root.path().join("key"))
            .arg("--listen")
            .arg(address.to_string())
            .arg("--public-url")
            .arg(&url)
            // Keep all synthetic OpenAI reads on a closed loopback proxy.
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("https_proxy", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("no_proxy", "127.0.0.1,localhost")
            .arg("--sso-config")
            .arg(&sso)
            .arg("--metrics-token-file")
            .arg(server.root.path().join("metrics.token"))
            .arg("--codex-bin")
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py"))
            .env("CENTRAL_TEST_MODE_FILE", server.root.path().join("mode"))
            .env(
                "CENTRAL_TEST_REFRESH_COUNTER",
                server.root.path().join("count"),
            );
        let started = readiness::ReadyChild::start(
            &mut command,
            &server.root.path().join("sso-audit.log"),
            Duration::from_secs(20),
        )?;
        server.child = started.into_child();
        server.url = url;
        Ok(())
    }
    fn challenge(&self) -> Value {
        self.server
            .http
            .post(format!("{}/v1/enrollment/start", self.server.url))
            .json(&json!({"name":"Amir MacBook"}))
            .send()
            .unwrap()
            .json()
            .unwrap()
    }
    fn browser(&self, url: &str) -> reqwest::blocking::Response {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap()
            .get(url)
            .send()
            .unwrap()
    }
    fn approve(&self, html: &str) -> reqwest::blocking::Response {
        let approval = html
            .split("name=\"approval\" value=\"")
            .nth(1)
            .unwrap()
            .split('"')
            .next()
            .unwrap();
        self.server
            .http
            .post(format!("{}/auth/approve", self.server.url))
            .form(&[("approval", approval)])
            .send()
            .unwrap()
    }
    fn poll(&self, challenge: &Value) -> reqwest::blocking::Response {
        self.server
            .http
            .post(format!("{}/v1/enrollment/poll", self.server.url))
            .json(&json!({"device_code":challenge["deviceCode"]}))
            .send()
            .unwrap()
    }
}

impl Drop for EnrollmentServer {
    fn drop(&mut self) {
        let _ = self.issuer.kill();
        let _ = self.issuer.wait();
    }
}

fn company_identity() -> Value {
    json!({"sub":"company-amir","email":"amir@sawmills.ai"})
}

fn assert_startup_failure_reaped(failure: &readiness::StartupFailure) {
    // ReadyChild obtains this status only from its owned Child::wait/try_wait.
    assert!(
        failure.pid > 0 && failure.status.is_some(),
        "startup failure must retain a successful owned wait: {failure}"
    );
}

fn clerk_user_id() -> String {
    use sha2::{Digest, Sha256};
    format!(
        "{:x}",
        Sha256::digest(b"https://clerk.sawmills.ai\0company-amir")
    )
}

fn google_migration_server(identity: Value) -> EnrollmentServer {
    EnrollmentServer::with_setup(
        identity,
        json!({
            "allowed_hosted_domains": ["sawmills.ai"],
            "clerk_migration": {
                "users": [{"user_id": clerk_user_id(), "email": "amir@sawmills.ai"}]
            }
        }),
        |server, _issuer| {
            // Synthetic legacy registry, including a machine credential issued before cutover.
            let state = server.root.path().join("state");
            let mut users: Value =
                serde_json::from_slice(&std::fs::read(state.join("users.json")).unwrap()).unwrap();
            users[0]["id"] = json!(clerk_user_id());
            store::atomic_write(
                &state.join("users.json"),
                &serde_json::to_vec(&users).unwrap(),
            )
            .unwrap();
            let mut devices: Value =
                serde_json::from_slice(&std::fs::read(state.join("devices.json")).unwrap())
                    .unwrap();
            for device in devices.as_array_mut().unwrap() {
                if device["user"] == "amir" {
                    device["user"] = json!(clerk_user_id());
                }
            }
            store::atomic_write(
                &state.join("devices.json"),
                &serde_json::to_vec(&devices).unwrap(),
            )
            .unwrap();
        },
    )
}

fn google_identity() -> Value {
    json!({"sub": "google-amir", "email": "amir@sawmills.ai", "hd": "sawmills.ai"})
}

fn enroll(issuer: &EnrollmentServer) -> String {
    let challenge = issuer.challenge();
    let page = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(page.status(), 200);
    assert_eq!(issuer.approve(&page.text().unwrap()).status(), 200);
    issuer.poll(&challenge).json::<Value>().unwrap()["deviceToken"]
        .as_str()
        .unwrap()
        .into()
}

/// (account, reason, count) per series; each series also carries a
/// 12-character account_key so two users' equal aliases stay apart.
fn owner_refresh_failures(metrics: &str) -> Vec<(String, String, u64)> {
    let pattern = regex::Regex::new(
        r#"^codexctl_central_owner_refresh_failed_total\{account="([^"]+)",account_key="[0-9a-f]{12}",reason="([a-z_]+)"\} (\d+)$"#,
    )
    .unwrap();
    metrics
        .lines()
        .filter(|line| line.starts_with("codexctl_central_owner_refresh_failed_total"))
        .map(|line| {
            let c = pattern
                .captures(line)
                .unwrap_or_else(|| panic!("bad series: {line}"));
            (c[1].to_owned(), c[2].to_owned(), c[3].parse().unwrap())
        })
        .collect()
}

fn retry_import(server: &Server) -> reqwest::blocking::Response {
    retry_import_for(server, &server.amir, "personal", "amir-login", "amir-seat")
}

fn restart_after_crash(server: &mut Server) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut child = Command::new(env!("CARGO_BIN_EXE_codexctl-central"))
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .args(["serve", "--state"])
            .arg(server.root.path().join("state"))
            .arg("--key-file")
            .arg(server.root.path().join("key"))
            .args([
                "--listen",
                "127.0.0.1:0",
                "--public-url",
                "http://127.0.0.1:8787",
                "--codex-bin",
            ])
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py"))
            .env("CENTRAL_TEST_MODE_FILE", server.root.path().join("mode"))
            .env(
                "CENTRAL_TEST_REFRESH_COUNTER",
                server.root.path().join("count"),
            )
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        if let Ok(ready) = serde_json::from_str::<Value>(&line) {
            server.url = format!("http://{}", ready["listening"].as_str().unwrap());
            server.child = child;
            return;
        }
        child.wait().unwrap();
        assert!(
            std::time::Instant::now() < deadline,
            "restart did not recover"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_refresh(server: &Server) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.root.path().join("refresh-started").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn account_directory(server: &Server, user: &str, alias: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    server.root.path().join("state/accounts").join(format!(
        "{:x}",
        Sha256::digest(format!("{user}\0{}", alias.to_lowercase()).as_bytes())
    ))
}

fn retry_import_for(
    server: &Server,
    device: &str,
    alias: &str,
    login: &str,
    seat: &str,
) -> reqwest::blocking::Response {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let result = server.import(device, alias, login, seat);
        if result.status().is_success() || std::time::Instant::now() >= deadline {
            return result;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn auth_with_uid(subject: &str, account: &str, uid: &str) -> Value {
    let mut value = auth(subject, account);
    let token = value["tokens"]["access_token"].as_str().unwrap();
    let mut claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    claims["https://api.openai.com/auth"]["chatgpt_user_id"] = json!(uid);
    value["tokens"]["access_token"] = json!(format!(
        "header.{}.",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    ));
    value
}

fn saved_vault(server: &Server, directory: &std::path::Path) -> Value {
    use aes_gcm::{
        Aes256Gcm,
        aead::{Aead, KeyInit},
    };
    let key = std::fs::read(server.root.path().join("key")).unwrap();
    let bytes = std::fs::read(directory.join("vault.enc")).unwrap();
    let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
    let plain = cipher.decrypt(bytes[..12].into(), &bytes[12..]).unwrap();
    serde_json::from_slice(&plain).unwrap()
}

fn wait_for_renewal_error(server: &Server, alias: &str, id: &str) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let result: Value = server
            .login_request(&server.amir, "status", alias, id)
            .json()
            .unwrap();
        if result["error"] == "relogin_failed" {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "login renewal did not fail"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

impl EnrollmentServer {
    fn dashboard_cookie(&self) -> String {
        let http = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let start = http
            .get(format!("{}/accounts/sign-in", self.server.url))
            .send()
            .unwrap();
        assert_eq!(start.status(), 303);
        let binding = start.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let authorize = http
            .get(start.headers()["location"].to_str().unwrap())
            .send()
            .unwrap();
        let callback = http
            .get(authorize.headers()["location"].to_str().unwrap())
            .header("cookie", binding)
            .send()
            .unwrap();
        assert_eq!(callback.status(), 303);
        let cookie = callback
            .headers()
            .get_all("set-cookie")
            .iter()
            .find(|c| c.to_str().unwrap().contains("session="))
            .unwrap()
            .to_str()
            .unwrap();
        assert!(cookie.contains("HttpOnly; SameSite=Lax; Max-Age=3600"));
        cookie.split(';').next().unwrap().to_owned()
    }
    fn enrolled_token(&self) -> String {
        let challenge = self.challenge();
        let approval = self
            .browser(challenge["verificationUrl"].as_str().unwrap())
            .text()
            .unwrap();
        assert_eq!(self.approve(&approval).status(), 200);
        self.poll(&challenge).json::<Value>().unwrap()["deviceToken"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}
