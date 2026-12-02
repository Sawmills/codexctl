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

#[test]
fn service_environment_cannot_persist_a_desktop_app_connection() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = app_auth_home(&server, "0.161.0");
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["app-auth", "enable", "--account", "lane", "--no-agent"])
        .env("HOME", home.path())
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", home.path().join("bin").display()),
        )
        .env("CODEXCTL_APP_AUTH_APP_CODEX", "/nonexistent/codex")
        .env("CODEXCTL_SERVICE_TOKEN", &server.amir)
        .env("CODEXCTL_SERVER_URL", &server.url)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env_remove("CODEXCTL_PINNED_CONNECTION")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "service job persisted a desktop connection"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("requires a saved machine connection")
    );
    assert!(!home.path().join(".codex/auth.json").exists());
    assert!(!home.path().join(".codexctl/app-auth/state.json").exists());
}

#[test]
fn service_environment_cannot_activate_a_host_account() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["use", "lane"])
        .env("HOME", home.path())
        .env("CODEXCTL_SERVICE_TOKEN", &server.amir)
        .env("CODEXCTL_SERVER_URL", &server.url)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env_remove("CODEXCTL_PINNED_CONNECTION")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "service job activated the host provider"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("service jobs cannot activate"));
    for path in [
        ".codex/config.toml",
        ".codexctl/central/.native-active.json",
        ".codexctl/central/.active-account",
        ".codexctl/central/lane.json",
    ] {
        assert!(
            !home.path().join(path).exists(),
            "service activation wrote {path}"
        );
    }
}

#[test]
fn service_server_url_without_token_never_reuses_a_saved_machine() {
    let server = Server::start();
    let home = server.connected_home();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["devices"])
        .env("HOME", home.path())
        .env("CODEXCTL_SERVER_URL", &server.url)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEXCTL_SERVICE_TOKEN")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("CODEXCTL_SERVICE_TOKEN is required"));
}

#[test]
fn service_only_codex_exec_uses_a_private_subscription_launch() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, http.server, json, os, pathlib, subprocess, sys, threading
values = dict(arg.split('=', 1) for arg in sys.argv[1:] if arg.startswith('model_providers.codexctl-central.') and '=' in arg)
assert 'exec' in sys.argv and 'synthetic prompt' in sys.argv
assert values.get('model_providers.codexctl-central.requires_openai_auth') == 'false', 'service job fell back to human authentication'
assert os.environ['CODEXCTL_PINNED_ALIAS'] == 'lane'
command = json.loads(values['model_providers.codexctl-central.auth.command'])
args = json.loads(values['model_providers.codexctl-central.auth.args'])
connection = pathlib.Path(args[args.index('--connection') + 1])
assert json.loads(connection.read_text())['device_token_file'] is None
result = subprocess.run([command] + args, capture_output=True, text=True)
assert result.returncode == 0, 'service helper failed: ' + result.stderr
payload = result.stdout.strip().split('.')[1]
claims = json.loads(base64.urlsafe_b64decode(payload + '=' * (-len(payload) % 4)))
assert claims['https://api.openai.com/auth']['chatgpt_account_id'] == 'lane-seat'
requests = []
class OtherServer(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        requests.append(self.path)
        self.send_response(401)
        self.end_headers()
    def log_message(self, *_):
        pass
with http.server.ThreadingHTTPServer(('127.0.0.1', 0), OtherServer) as other:
    threading.Thread(target=other.serve_forever, daemon=True).start()
    metadata = json.loads(connection.read_text())
    metadata['server'] = f'http://127.0.0.1:{other.server_port}'
    connection.write_text(json.dumps(metadata))
    refused = subprocess.run([command] + args, capture_output=True, text=True)
    other.shutdown()
    assert refused.returncode != 0 and not refused.stdout
    assert 'service credential belongs to another account server' in refused.stderr
    assert not requests, 'service credential escaped its configured origin'
print('CENTRAL-SERVICE-EXEC-OK')
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["codex", "exec", "synthetic prompt"])
        .env("HOME", home.path())
        .env("CODEXCTL_SERVICE_TOKEN", &server.amir)
        .env("CODEXCTL_SERVER_URL", &server.url)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env_remove("CODEXCTL_PINNED_CONNECTION")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "service-only exec failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("CENTRAL-SERVICE-EXEC-OK"));
    assert!(!home.path().join(".codex/auth.json").exists());
    assert!(
        !home
            .path()
            .join(".codexctl/central/.native-active.json")
            .exists()
    );
    assert!(!home.path().join(".codexctl/central/.server.json").exists());
    assert!(
        !home
            .path()
            .join(".codexctl/central/.active-account")
            .exists()
    );
    for output in [&output.stdout, &output.stderr] {
        assert!(
            !output
                .windows(server.amir.len())
                .any(|chunk| chunk == server.amir.as_bytes())
        );
    }
    let mut directories = vec![home.path().to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                directories.push(entry.path());
            } else if entry.file_type().unwrap().is_file() {
                assert!(
                    !std::fs::read(entry.path())
                        .unwrap()
                        .windows(server.amir.len())
                        .any(|chunk| chunk == server.amir.as_bytes()),
                    "service credential persisted by job"
                );
            }
        }
    }
}

#[test]
fn shared_service_issue_rotates_the_machine_credential_without_a_token_file() {
    let server = Server::start();
    let issue = || {
        let output = Command::new(env!("CARGO_BIN_EXE_codexctl-central"))
            .args(["service-account", "issue", "amir", "--state"])
            .arg(server.root.path().join("state"))
            .arg("--key-file")
            .arg(server.root.path().join("key"))
            .env("CODEXCTL_CENTRAL_STORE", "file")
            .env_remove("DATABASE_URL")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "admin issue failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        let output = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            output.lines().count(),
            1,
            "admin emits one credential line only"
        );
        let token = output.trim().to_owned();
        assert_eq!(
            token.len(),
            64,
            "credential length only; do not print its value"
        );
        assert!(token.bytes().all(|b| b.is_ascii_hexdigit()));
        token
    };
    let status = |token: &str| {
        server
            .http
            .get(format!("{}/v1/me", server.url))
            .bearer_auth(token)
            .send()
            .unwrap()
            .status()
    };
    let first = issue();
    assert_eq!(status(&first), 200);
    let second = issue();
    assert!(
        first != second,
        "rotation must replace the shared credential"
    );
    assert_eq!(status(&first), 401);
    assert_eq!(status(&second), 200);
    let mut directories = vec![server.root.path().to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                directories.push(entry.path());
            } else if kind.is_file() {
                let bytes = std::fs::read(entry.path()).unwrap();
                assert!(
                    !bytes
                        .windows(first.len())
                        .any(|chunk| chunk == first.as_bytes()),
                    "first service credential persisted"
                );
                assert!(
                    !bytes
                        .windows(second.len())
                        .any(|chunk| chunk == second.as_bytes()),
                    "rotated service credential persisted"
                );
            }
        }
    }
}

#[test]
fn readiness_reports_file_mode_and_registry_health() {
    let server = Server::start();
    let ready = || {
        server
            .http
            .get(format!("{}/ready", server.url))
            .send()
            .unwrap()
    };
    let response = ready();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({
            "ready": true, "storeMode": "file", "databaseReachable": null
        })
    );
    std::fs::write(
        server.root.path().join("state/users.json"),
        b"invalid registry",
    )
    .unwrap();
    let response = ready();
    assert_eq!(response.status(), 503);
    assert_eq!(response.json::<Value>().unwrap()["ready"], false);
}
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

#[test]
fn server_relogin_rejects_and_retains_another_login_in_the_same_workspace() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "shared-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "work", "alex-login", "shared-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "other", "other-login", "other-seat")
            .status()
            .is_success()
    );
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let id = "b".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("alex-login", "shared-seat")).unwrap(),
    )
    .unwrap();
    let failed = server.await_login(&server.amir, "personal", &id, "failed");
    assert_eq!(failed["error"], "wrong_account");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.token(&server.alex, "work", None).status(), 503);
    assert_eq!(server.token(&server.alex, "other", None).status(), 200);
    assert_eq!(
        server
            .import(&server.amir, "stolen", "alex-login", "shared-seat")
            .status(),
        409
    );
    let original = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join(format!("relogin/{id}/record.json")).exists())
        .unwrap();
    let retained: Value = serde_json::from_slice(
        &std::fs::read(original.join(format!("relogin/{id}/record.json"))).unwrap(),
    )
    .unwrap();
    assert_eq!(retained["candidate"]["tokens"]["account_id"], "shared-seat");
    let original_auth: Value =
        serde_json::from_slice(&std::fs::read(original.join("runtime/auth.json")).unwrap())
            .unwrap();
    assert_eq!(
        original_auth["tokens"]["access_token"],
        before["accessToken"]
    );
    server.stop();
    server.restart();
    assert_eq!(server.token(&server.alex, "work", None).status(), 503);
    assert_eq!(server.token(&server.alex, "other", None).status(), 200);
}

#[test]
fn hq_same_device_resumes_but_other_devices_cannot_read_or_cancel() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    central::register(
        &server.root.path().join("state"),
        "amir-desktop",
        "sawmills",
        "amir",
        &server.root.path().join("desktop.token"),
    )
    .unwrap();
    let desktop = std::fs::read_to_string(server.root.path().join("desktop.token")).unwrap();
    let id = "c".repeat(64);
    let first: Value = server
        .login_request(&server.amir, "start", "personal", &id)
        .json()
        .unwrap();
    let resumed: Value = server
        .login_request(&server.amir, "start", "personal", &"d".repeat(64))
        .json()
        .unwrap();
    assert_eq!(first["id"], resumed["id"]);
    for operation in ["start", "status", "cancel"] {
        assert_eq!(
            server
                .login_request(&desktop, operation, "personal", &id)
                .status(),
            409
        );
    }
    assert_eq!(
        server
            .login_request(&server.alex, "cancel", "personal", &id)
            .status(),
        404
    );
    assert_eq!(
        server
            .login_request(&server.amir, "cancel", "personal", &id)
            .status(),
        200
    );
    server.await_login(&server.amir, "personal", &id, "canceled");
    assert_eq!(server.token(&desktop, "personal", None).status(), 503);
    assert_eq!(
        server
            .login_request(&desktop, "start", "personal", &"e".repeat(64))
            .status(),
        200
    );
    assert_eq!(
        server
            .login_request(&desktop, "cancel", "personal", &"e".repeat(64))
            .status(),
        200
    );
    server.await_login(&desktop, "personal", &"e".repeat(64), "canceled");
    server.stop();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
}

#[test]
fn server_login_uses_the_existing_cli_without_changing_local_credentials() {
    server_login_cli_scenario(false, true);
}

#[test]
fn server_login_renews_while_a_server_provider_is_active() {
    server_login_cli_scenario(true, true);
}

#[test]
fn server_login_discovers_an_alias_without_a_cached_catalog() {
    server_login_cli_scenario(false, false);
}

#[test]
fn server_adds_a_new_account_through_a_server_managed_login() {
    let server = Server::start();
    let desktop = server.register("amir-desktop", "amir");
    let id = "a1".repeat(32);
    let started: Value = server
        .add_request(&server.amir, "start", "new-account", &id, Some("Team"))
        .json()
        .unwrap();
    assert_eq!(started["status"], "pending");
    assert_eq!(started["userCode"], "TEST-LOGIN");
    server.release_login("new-login", "new-seat");
    let done = server.await_add(&server.amir, "new-account", &id, "completed");
    assert!(done["landedAlias"].is_null());
    let catalog = server.accounts(&desktop);
    let added = catalog
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["alias"] == "new-account")
        .expect("second device lists the new account");
    assert_eq!(added["label"], "Team");
    assert_eq!(server.token(&desktop, "new-account", None).status(), 200);
    assert!(!server.add_home(&server.amir, "new-account", &id).exists());

    // A lost completion is retried with the same operation and never logs in again.
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let again: Value = server
        .add_request(&server.amir, "start", "new-account", &id, Some("Team"))
        .json()
        .unwrap();
    assert_eq!(again["status"], "completed");
    assert_eq!(server.add_operations(&server.amir, "new-account"), 1);

    let existing = server.add_request(&server.amir, "start", "new-account", &"a2".repeat(32), None);
    assert_eq!(existing.status(), 409);
    assert_eq!(existing.json::<Value>().unwrap()["error"], "alias_exists");
}

#[test]
fn server_add_refuses_an_identity_owned_by_another_user_without_fencing_it() {
    let server = Server::start();
    assert!(
        server
            .import(&server.alex, "work", "alex-login", "alex-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "shared-name", "alex-other", "alex-other-seat")
            .status()
            .is_success()
    );
    let id = "b1".repeat(32);
    server.add_request(&server.amir, "start", "stolen", &id, None);
    server.release_login("alex-login", "alex-seat");
    let failed = server.await_add(&server.amir, "stolen", &id, "failed");
    assert_eq!(failed["error"], "account_already_owned");
    assert_eq!(server.token(&server.alex, "work", None).status(), 200);
    assert!(server.accounts(&server.amir).as_array().unwrap().is_empty());
    assert!(server.add_record(&server.amir, "stolen", &id)["candidate"].is_null());
    assert!(!server.add_home(&server.amir, "stolen", &id).exists());

    // Aliases are per user: another user's identical alias name does not interfere.
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let id = "b2".repeat(32);
    server.add_request(&server.amir, "start", "shared-name", &id, None);
    server.release_login("amir-login", "amir-seat");
    server.await_add(&server.amir, "shared-name", &id, "completed");
    assert_eq!(
        server.token(&server.amir, "shared-name", None).status(),
        200
    );
    assert_eq!(
        server.token(&server.alex, "shared-name", None).status(),
        200
    );
}

#[test]
fn server_add_cancel_and_revocation_leave_no_candidate() {
    let server = Server::start();
    let id = "c1".repeat(32);
    server.add_request(&server.amir, "start", "canceled", &id, None);
    assert_eq!(
        server
            .add_request(&server.amir, "cancel", "canceled", &id, None)
            .status(),
        200
    );
    server.await_add(&server.amir, "canceled", &id, "canceled");
    assert!(server.add_record(&server.amir, "canceled", &id)["candidate"].is_null());
    assert!(!server.add_home(&server.amir, "canceled", &id).exists());
    assert!(server.accounts(&server.amir).as_array().unwrap().is_empty());

    let id = "c2".repeat(32);
    server.add_request(&server.amir, "start", "revoked", &id, None);
    let response = server
        .http
        .post(format!("{}/v1/devices/revoke", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"id":"amir-laptop"}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 204);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let record = server.add_record(&server.amir, "revoked", &id);
        if record["phase"] == "canceled" {
            assert_eq!(record["child"]["status"], "exited");
            assert!(record["candidate"].is_null());
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!server.add_home(&server.amir, "revoked", &id).exists());
}

#[test]
fn server_add_of_a_held_identity_lands_on_the_existing_alias() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let id = "d1".repeat(32);
    server.add_request(&server.amir, "start", "duplicate", &id, Some("Ignored"));
    server.release_login("amir-login", "amir-seat");
    let done = server.await_add(&server.amir, "duplicate", &id, "completed");
    assert_eq!(done["landedAlias"], "personal");
    let catalog = server.accounts(&server.amir);
    let aliases: Vec<_> = catalog
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["alias"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(aliases, vec!["personal"]);
    assert_eq!(catalog[0]["label"], "Personal");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn server_add_grant_saved_before_a_crash_is_fenced_and_resumes_without_a_second_login() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    store::atomic_write(&server.root.path().join("mode"), b"login-hold-after-save").unwrap();
    let id = "e1".repeat(32);
    server.add_request(&server.amir, "start", "duplicate", &id, None);
    server.release_login("amir-login", "amir-seat");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.root.path().join("login-saved").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let record = server.add_record(&server.amir, "duplicate", &id);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    // macOS has no parent-death signal. Stop this test's recorded native child explicitly.
    unsafe {
        libc::kill(
            record["child"]["process"]["pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let status: Value = server
        .add_request(&server.amir, "status", "duplicate", &id, None)
        .json()
        .unwrap();
    assert_eq!(status["status"], "verifying");
    server.add_request(&server.amir, "start", "duplicate", &id, None);
    let done = server.await_add(&server.amir, "duplicate", &id, "completed");
    assert_eq!(done["landedAlias"], "personal");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    assert_eq!(server.add_operations(&server.amir, "duplicate"), 1);
}

#[test]
fn server_add_keeps_one_operation_per_alias() {
    let server = Server::start();
    let desktop = server.register("amir-desktop", "amir");
    let first: Value = server
        .add_request(&server.amir, "start", "single", &"f1".repeat(32), None)
        .json()
        .unwrap();
    let second: Value = server
        .add_request(&server.amir, "start", "single", &"f2".repeat(32), None)
        .json()
        .unwrap();
    assert_eq!(first["id"], second["id"]);
    let other = server.add_request(&desktop, "start", "single", &"f3".repeat(32), None);
    assert_eq!(other.status(), 409);
    assert_eq!(
        other.json::<Value>().unwrap()["error"],
        "login_belongs_to_another_device"
    );
    assert_eq!(server.add_operations(&server.amir, "single"), 1);
    server.add_request(&server.amir, "cancel", "single", &"f1".repeat(32), None);
    server.await_add(&server.amir, "single", &"f1".repeat(32), "canceled");
}

#[test]
fn server_login_adds_an_unknown_alias_without_a_client_credential() {
    let server = Server::start();
    let home = server.connected_home();
    let mut child = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args(["login", "new-account", "--no-browser", "--label", "Team"])
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = String::new();
    let mut lines = BufReader::new(child.stdout.take().unwrap());
    // Approve only after the code is shown, as a person would.
    while !stdout.contains("TEST-LOGIN") {
        assert!(lines.read_line(&mut stdout).unwrap() > 0, "{stdout}");
    }
    server.release_login("new-login", "new-seat");
    std::io::Read::read_to_string(&mut lines, &mut stdout).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("Server account added"), "{stdout}");
    assert_eq!(server.accounts(&server.amir)[0]["alias"], "new-account");
    assert_eq!(server.accounts(&server.amir)[0]["label"], "Team");
    assert!(!home.path().join(".codexctl/login-homes").exists());
    assert_no_refresh_token(home.path());

    // A receipt for a completed add resumes that operation before catalog routing.
    let id = "a3".repeat(32);
    server.release_login("second-login", "second-seat");
    server.add_request(&server.amir, "start", "second", &id, None);
    server.await_add(&server.amir, "second", &id, "completed");
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let directory = home.path().join(".codexctl/central");
    store::atomic_write(
        &directory.join(format!(".login-{}.json", digest("second"))),
        &serde_json::to_vec(&json!({
            "server":server.url,"userId":"amir","alias":"second","id":id,"kind":"add","label":null
        }))
        .unwrap(),
    )
    .unwrap();
    assert!(server.cli(home.path(), &["list"]).status.success());
    let resumed = server.cli(home.path(), &["login", "second", "--no-browser"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("Server account added"));
    assert_eq!(server.add_operations(&server.amir, "second"), 1);
    assert!(
        !directory
            .join(format!(".login-{}.json", digest("second")))
            .exists()
    );
}

#[test]
fn server_add_retry_after_failed_verification_imports_the_same_alias() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    let id = "a4".repeat(32);
    server.add_request(&server.amir, "start", "routed", &id, None);
    server.release_login("routed-login", "routed-seat");
    let mut status = Value::Null;
    for _ in 0..500 {
        status = server
            .add_request(&server.amir, "status", "routed", &id, None)
            .json()
            .unwrap();
        if status["status"] == "verifying" && status["error"].is_string() {
            break;
        }
        assert!(
            !matches!(
                status["status"].as_str(),
                Some("completed" | "failed" | "canceled")
            ),
            "{status}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(status["error"].is_string(), "{status}");
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    server.add_request(&server.amir, "start", "routed", &id, None);
    let done = server.await_add(&server.amir, "routed", &id, "completed");
    assert!(done["landedAlias"].is_null(), "{done}");
    assert_eq!(server.token(&server.amir, "routed", None).status(), 200);

    // A retained import that cannot verify ends on cancel; its alias then
    // renews through the ordinary server login.
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let id = "a0".repeat(32);
    server.add_request(&server.amir, "start", "stuck", &id, None);
    server.release_login("stuck-login", "stuck-seat");
    for _ in 0..500 {
        let status: Value = server
            .add_request(&server.amir, "status", "stuck", &id, None)
            .json()
            .unwrap();
        if status["error"].is_string() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let canceled: Value = server
        .add_request(&server.amir, "cancel", "stuck", &id, None)
        .json()
        .unwrap();
    assert_eq!(canceled["status"], "canceled");
    assert_eq!(canceled["error"], "account_import_retained");
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let renewal = "d0".repeat(32);
    server.login_request(&server.amir, "start", "stuck", &renewal);
    server.await_login(&server.amir, "stuck", &renewal, "completed");
    assert_eq!(server.token(&server.amir, "stuck", None).status(), 200);
}

#[test]
fn server_add_refusals_clear_the_client_receipt_and_never_fall_back_to_local_login() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "taken", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let home = server.connected_home();
    let directory = home.path().join(".codexctl/central");
    let receipt = directory.join(format!(".login-{}.json", digest("taken")));
    store::atomic_write(
        &receipt,
        &serde_json::to_vec(&json!({
            "server":server.url,"userId":"amir","alias":"taken","id":"a5".repeat(32),
            "kind":"add","label":null
        }))
        .unwrap(),
    )
    .unwrap();
    let refused = server.cli(home.path(), &["login", "taken", "--no-browser"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("already exists"));
    assert!(
        !receipt.exists(),
        "a refused start must not wedge the alias"
    );

    server.stop();
    let offline = server.cli(home.path(), &["login", "new-account", "--no-browser"]);
    assert!(!offline.status.success());
    assert!(
        String::from_utf8_lossy(&offline.stderr).contains("--local"),
        "{}",
        String::from_utf8_lossy(&offline.stderr)
    );
    assert!(!home.path().join(".codexctl/login-homes").exists());
    assert!(!home.path().join(".codexctl/profiles/new-account").exists());
    server.restart();
}

#[test]
fn server_add_cli_rerun_after_failed_verification_succeeds() {
    let server = Server::start();
    let home = server.connected_home();
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    server.release_login("routed-login", "routed-seat");
    let failed = server.cli(home.path(), &["login", "routed", "--no-browser"]);
    assert!(!failed.status.success());
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    // The documented remedy: rerun the same command to retry verification.
    let retried = server.cli(home.path(), &["login", "routed", "--no-browser"]);
    assert!(
        retried.status.success(),
        "{}",
        String::from_utf8_lossy(&retried.stderr)
    );
    assert!(String::from_utf8_lossy(&retried.stdout).contains("Server account added"));
    assert_eq!(server.token(&server.amir, "routed", None).status(), 200);
}

#[test]
fn server_add_saved_grant_releases_on_refusal_and_on_device_revocation() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.alex, "work", "alex-login", "alex-seat")
            .status()
            .is_success()
    );
    let desktop = server.register("amir-desktop", "amir");
    let crash = |server: &mut Server, alias: &str, id: &str, subject: &str, account: &str| {
        store::atomic_write(&server.root.path().join("mode"), b"login-hold-after-save").unwrap();
        server.add_request(&server.amir, "start", alias, id, None);
        server.release_login(subject, account);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !server.root.path().join("login-saved").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let record = server.add_record(&server.amir, alias, id);
        server.child.kill().unwrap();
        server.child.wait().unwrap();
        unsafe {
            libc::kill(
                record["child"]["process"]["pid"].as_i64().unwrap() as i32,
                libc::SIGKILL,
            );
        }
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        for file in ["login-release", "login-saved"] {
            let _ = std::fs::remove_file(server.root.path().join(file));
        }
        std::thread::sleep(Duration::from_millis(100));
        server.restart();
    };
    // A saved grant for alex's seat fences alex's account until it is refused.
    let id = "a6".repeat(32);
    crash(&mut server, "stolen", &id, "alex-login", "alex-seat");
    assert_eq!(server.token(&server.alex, "work", None).status(), 503);
    server.add_request(&server.amir, "start", "stolen", &id, None);
    let failed = server.await_add(&server.amir, "stolen", &id, "failed");
    assert_eq!(failed["error"], "account_already_owned");
    assert_eq!(server.token(&server.alex, "work", None).status(), 200);

    // A saved grant from a revoked device no longer blocks the alias.
    let id = "a7".repeat(32);
    crash(&mut server, "orphan", &id, "orphan-login", "orphan-seat");
    let response = server
        .http
        .post(format!("{}/v1/devices/revoke", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"id":"amir-laptop"}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 204);
    let next = "a8".repeat(32);
    let started: Value = server
        .add_request(&desktop, "start", "orphan", &next, None)
        .json()
        .unwrap();
    assert_eq!(started["id"], next, "{started}");
    let orphan = server.add_record(&server.amir, "orphan", &id);
    assert_eq!(orphan["error"], "device_revoked");
    assert!(!server.add_home(&server.amir, "orphan", &id).exists());
    server.add_request(&desktop, "cancel", "orphan", &next, None);
    server.await_add(&desktop, "orphan", &next, "canceled");
}

#[test]
fn server_add_landing_that_fails_verification_names_the_alias_to_renew() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    let id = "a9".repeat(32);
    server.add_request(&server.amir, "start", "duplicate", &id, None);
    server.release_login("amir-login", "amir-seat");
    let failed = server.await_add(&server.amir, "duplicate", &id, "failed");
    assert_eq!(failed["error"], "landed_renewal_failed");
    assert_eq!(failed["landedAlias"], "personal");
    // The landed alias retries through its own renewal.
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let retry = "b9".repeat(32);
    server.login_request(&server.amir, "start", "personal", &retry);
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while server.token(&server.amir, "personal", None).status() != 200 {
        assert!(
            std::time::Instant::now() < deadline,
            "personal never recovered"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn server_add_receipt_from_an_earlier_registration_does_not_block_the_alias() {
    let server = Server::start();
    let home = server.connected_home();
    let receipt = home
        .path()
        .join(format!(".codexctl/central/.login-{}.json", digest("team")));
    store::atomic_write(
        &receipt,
        &serde_json::to_vec(&json!({
            "server":"https://old.example.invalid","userId":"amir","alias":"team",
            "id":"c9".repeat(32),"kind":"add","label":null
        }))
        .unwrap(),
    )
    .unwrap();
    server.release_login("team-login", "team-seat");
    let added = server.cli(home.path(), &["login", "team", "--no-browser"]);
    assert!(
        added.status.success(),
        "{}",
        String::from_utf8_lossy(&added.stderr)
    );
    assert!(String::from_utf8_lossy(&added.stdout).contains("Server account added"));
    assert!(!receipt.exists());
}

#[test]
fn server_add_unreadable_saved_grant_fails_only_its_own_record_at_startup() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    store::atomic_write(&server.root.path().join("mode"), b"login-hold-after-save").unwrap();
    let id = "e2".repeat(32);
    server.add_request(&server.amir, "start", "garbled", &id, None);
    server.release_login("garbled-login", "garbled-seat");
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.root.path().join("login-saved").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let record = server.add_record(&server.amir, "garbled", &id);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    unsafe {
        libc::kill(
            record["child"]["process"]["pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    store::atomic_write(
        &server
            .add_home(&server.amir, "garbled", &id)
            .join("auth.json"),
        b"{not json",
    )
    .unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    let failed = server.add_record(&server.amir, "garbled", &id);
    assert_eq!(failed["phase"], "failed");
    assert_eq!(failed["error"], "unsupported_login_output");
}

#[test]
fn shared_storage_refuses_to_start_beside_a_pending_login() {
    let mut server = Server::start();
    let id = "f9".repeat(32);
    server.add_request(&server.amir, "start", "pending", &id, None);
    let record = server.add_record(&server.amir, "pending", &id);
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    unsafe {
        libc::kill(
            record["child"]["process"]["pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl-central"))
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env("CODEXCTL_CENTRAL_STORE", "postgres")
        .env_remove("DATABASE_URL")
        .args(["serve", "--state"])
        .arg(server.root.path().join("state"))
        .arg("--key-file")
        .arg(server.root.path().join("key"))
        .args([
            "--listen",
            "127.0.0.1:0",
            "--public-url",
            "http://127.0.0.1:8787",
        ])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("finish pending logins in file mode before switching storage"),
        "{error}"
    );
    // The pending record is untouched for file mode to finish.
    assert_eq!(
        server.add_record(&server.amir, "pending", &id)["phase"],
        "pending"
    );
    server.restart();
}

#[test]
fn shared_mode_refusal_keeps_the_add_receipt_until_file_mode_returns_the_result() {
    let mut server = Server::start();
    let home = server.connected_home();
    let directory = home.path().join(".codexctl/central");
    let receipt = directory.join(format!(".login-{}.json", digest("lost")));
    // The add completes, but the client never sees the response.
    let id = "e3".repeat(32);
    server.add_request(&server.amir, "start", "lost", &id, None);
    server.release_login("lost-login", "lost-seat");
    server.await_add(&server.amir, "lost", &id, "completed");
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let write_receipt = |url: &str| {
        store::atomic_write(
            &receipt,
            &serde_json::to_vec(&json!({
                "server":url,"userId":"amir","alias":"lost","id":id,"kind":"add","label":null
            }))
            .unwrap(),
        )
        .unwrap();
    };
    write_receipt(&server.url);

    // Shared mode refuses every add request with 503 before any id lookup.
    server.stop();
    let listener =
        std::net::TcpListener::bind(server.url.strip_prefix("http://").unwrap()).unwrap();
    let shared = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().unwrap();
        let mut request = [0_u8; 8192];
        let _ = stream.read(&mut request);
        let body = br#"{"error":"account_login_unavailable"}"#;
        write!(
            stream,
            "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .unwrap();
        stream.write_all(body).unwrap();
    });
    let refused = server.cli(home.path(), &["login", "lost", "--no-browser"]);
    shared.join().unwrap();
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("shared mode"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert!(
        receipt.exists(),
        "a shared-mode 503 proves nothing about the id"
    );

    // Back in file mode, the same receipt returns the completed add.
    server.restart();
    let token = directory.join(".device.token");
    store::atomic_write(
        &directory.join(".server.json"),
        &serde_json::to_vec(&json!({"server":server.url,"token_file":token,"user_id":"amir"}))
            .unwrap(),
    )
    .unwrap();
    write_receipt(&server.url);
    let resumed = server.cli(home.path(), &["login", "lost", "--no-browser"]);
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );
    assert!(String::from_utf8_lossy(&resumed.stdout).contains("Server account added"));
    assert_eq!(server.add_operations(&server.amir, "lost"), 1);
    assert!(!receipt.exists());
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

#[test]
fn server_rename_moves_the_account_and_tombstones_the_old_alias() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let desktop = server.register("amir-desktop", "amir");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    let renamed = server.rename(&server.amir, "personal", "work");
    assert_eq!(renamed.status(), 200);
    assert_eq!(renamed.json::<Value>().unwrap()["alias"], "work");
    assert_eq!(server.aliases(&desktop), vec!["work"]);
    assert_eq!(server.accounts(&desktop)[0]["label"], "Personal");
    assert_eq!(server.token(&server.amir, "work", None).status(), 200);
    let old = server.token(&server.amir, "personal", None);
    assert_eq!(old.status(), 404);
    let old: Value = old.json().unwrap();
    assert_eq!(old["error"], "account_renamed");
    assert_eq!(old["alias"], "work");

    server.stop();
    server.restart();
    assert_eq!(server.token(&server.amir, "work", None).status(), 200);
    assert_eq!(
        server
            .token(&server.amir, "personal", None)
            .json::<Value>()
            .unwrap()["error"],
        "account_renamed"
    );
}

#[test]
fn server_rename_refuses_a_taken_alias_and_a_pending_login() {
    let server = Server::start();
    for (alias, login) in [("one", "one-login"), ("two", "two-login")] {
        assert!(
            server
                .import(&server.amir, alias, login, &format!("{login}-seat"))
                .status()
                .is_success()
        );
    }
    assert!(
        server
            .import(&server.alex, "three", "alex-login", "alex-seat")
            .status()
            .is_success()
    );
    let taken = server.rename(&server.amir, "one", "TWO");
    assert_eq!(taken.status(), 409);
    assert_eq!(taken.json::<Value>().unwrap()["error"], "alias_exists");
    assert_eq!(server.rename(&server.amir, "missing", "four").status(), 404);
    // Aliases are per user: alex's "three" does not block amir.
    assert_eq!(server.rename(&server.amir, "one", "three").status(), 200);
    assert_eq!(server.aliases(&server.amir), vec!["three", "two"]);
    // A case-only rename keeps the account.
    assert_eq!(server.rename(&server.amir, "two", "Two").status(), 200);
    assert_eq!(server.aliases(&server.amir), vec!["Two", "three"]);

    let id = "9".repeat(64);
    server.login_request(&server.amir, "start", "three", &id);
    let pending = server.rename(&server.amir, "three", "five");
    assert_eq!(pending.status(), 409);
    assert_eq!(pending.json::<Value>().unwrap()["error"], "login_pending");
    server.login_request(&server.amir, "cancel", "three", &id);
    server.await_login(&server.amir, "three", &id, "canceled");
}

#[test]
fn server_rename_interrupted_after_its_intent_finishes_at_startup() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    server.stop();
    let key = digest(&format!("amir\0{}", "personal"));
    let account = server.root.path().join("state/accounts").join(key);
    store::atomic_write(
        &account.join("rename.json"),
        &serde_json::to_vec(&json!({"user":"amir","from":"personal","to":"work"})).unwrap(),
    )
    .unwrap();
    server.restart();
    assert_eq!(server.aliases(&server.amir), vec!["work"]);
    assert_eq!(server.token(&server.amir, "work", None).status(), 200);
    assert!(!account.exists());
}

#[test]
fn rename_follows_on_this_machine_and_fails_clearly_on_another() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let here = server.connected_home();
    let there = server.connected_home();
    for home in [&here, &there] {
        let selected = server.cli(home.path(), &["use", "personal", "--allow-billing"]);
        assert!(
            selected.status.success(),
            "{}",
            String::from_utf8_lossy(&selected.stderr)
        );
    }
    let renamed = server.cli(here.path(), &["rename", "personal", "work"]);
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    let central = here.path().join(".codexctl/central");
    assert_eq!(
        std::fs::read_to_string(central.join(".active-account")).unwrap(),
        "work\n"
    );
    assert!(central.join("work.json").exists());
    assert!(!central.join("personal.json").exists());
    let token = server.cli(here.path(), &["central-token", "--active"]);
    assert!(
        token.status.success(),
        "{}",
        String::from_utf8_lossy(&token.stderr)
    );

    // The other machine still names the old alias: a clear error, no switch.
    let stale = server.cli(there.path(), &["central-token", "--active"]);
    assert!(!stale.status.success());
    let error = String::from_utf8_lossy(&stale.stderr);
    assert!(
        error.contains("personal was renamed to work") && error.contains("codexctl use work"),
        "{error}"
    );
    let taken = server.cli(here.path(), &["rename", "work", "work"]);
    assert!(taken.status.success(), "a no-op rename keeps the account");
}

#[test]
fn rename_case_only_keeps_one_record_and_preflight_refuses_a_local_conflict() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let home = server.connected_home();
    let selected = server.cli(home.path(), &["use", "personal", "--allow-billing"]);
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let central = home.path().join(".codexctl/central");
    let records = || {
        std::fs::read_dir(&central)
            .unwrap()
            .filter_map(|e| e.unwrap().file_name().into_string().ok())
            .filter(|name| name.eq_ignore_ascii_case("personal.json"))
            .count()
    };
    let renamed = server.cli(home.path(), &["rename", "personal", "Personal"]);
    assert!(
        renamed.status.success(),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    assert_eq!(
        records(),
        1,
        "a case-only rename keeps one connection record"
    );
    assert_eq!(server.aliases(&server.amir), vec!["Personal"]);

    // A stray local record under the new name stops the rename before the server.
    store::atomic_write(&central.join("work.json"), b"{}").unwrap();
    let refused = server.cli(home.path(), &["rename", "Personal", "work"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("already has a server connection named work"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(server.aliases(&server.amir), vec!["Personal"]);
}

#[test]
fn renamed_alias_is_never_reused_and_a_lost_rename_response_retries_cleanly() {
    let mut server = Server::start();
    for (alias, login) in [("personal", "amir-login"), ("spare", "spare-login")] {
        assert!(
            server
                .import(&server.amir, alias, login, &format!("{login}-seat"))
                .status()
                .is_success()
        );
    }
    assert_eq!(
        server.rename(&server.amir, "personal", "work").status(),
        200
    );
    // The response was lost: the same request again returns the renamed account.
    let retried = server.rename(&server.amir, "personal", "work");
    assert_eq!(retried.status(), 200);
    assert_eq!(retried.json::<Value>().unwrap()["alias"], "work");
    for refused in [
        server.rename(&server.amir, "spare", "personal"),
        server.import(&server.amir, "personal", "other-login", "other-seat"),
        server.add_request(&server.amir, "start", "personal", &"a1".repeat(32), None),
    ] {
        assert_eq!(refused.status(), 409);
        assert_eq!(refused.json::<Value>().unwrap()["error"], "alias_renamed");
    }

    // A crash after the directory move but before the tombstone: startup
    // finishes the tombstone from the intent left in the new directory.
    server.stop();
    std::fs::remove_file(server.root.path().join("state/renames.json")).unwrap();
    let moved = server
        .root
        .path()
        .join("state/accounts")
        .join(digest(&format!("amir\0{}", "work")));
    store::atomic_write(
        &moved.join("rename.json"),
        &serde_json::to_vec(&json!({"user":"amir","from":"personal","to":"work"})).unwrap(),
    )
    .unwrap();
    server.restart();
    assert_eq!(server.token(&server.amir, "work", None).status(), 200);
    assert_eq!(
        server
            .token(&server.amir, "personal", None)
            .json::<Value>()
            .unwrap()["alias"],
        "work"
    );
    assert!(!moved.join("rename.json").exists());
}

#[test]
fn rename_preflight_refuses_a_profile_directory_and_other_machines_drop_stale_records() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let here = server.connected_home();
    let there = server.connected_home();
    for home in [&here, &there] {
        let selected = server.cli(home.path(), &["use", "personal", "--allow-billing"]);
        assert!(
            selected.status.success(),
            "{}",
            String::from_utf8_lossy(&selected.stderr)
        );
    }
    // An incomplete local profile directory still blocks the new name.
    std::fs::create_dir_all(here.path().join(".codexctl/profiles/work")).unwrap();
    let refused = server.cli(here.path(), &["rename", "personal", "work"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("local profile named work"));
    std::fs::remove_dir(here.path().join(".codexctl/profiles/work")).unwrap();
    assert!(
        server
            .cli(here.path(), &["rename", "personal", "work"])
            .status
            .success()
    );

    // The other machine moves to the new alias; its stale record goes away.
    let stale = there.path().join(".codexctl/central/personal.json");
    assert!(stale.exists());
    let moved = server.cli(there.path(), &["use", "work", "--allow-billing"]);
    assert!(
        moved.status.success(),
        "{}",
        String::from_utf8_lossy(&moved.stderr)
    );
    assert!(server.cli(there.path(), &["list"]).status.success());
    assert!(
        !stale.exists(),
        "a renamed alias's record is dropped once inactive"
    );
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

fn server_login_cli_scenario(active: bool, cached: bool) {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".codexctl/central");
    store::ensure_private_dir(&directory).unwrap();
    let token = directory.join("device.token");
    store::atomic_write(&token, server.amir.as_bytes()).unwrap();
    store::atomic_write(
        &directory.join(".server.json"),
        &serde_json::to_vec(&json!({"server":server.url,"token_file":token,"user_id":"amir"}))
            .unwrap(),
    )
    .unwrap();
    if cached {
        assert!(server.cli(home.path(), &["list"]).status.success());
    } else {
        assert!(!directory.join(".catalog.json").exists());
    }
    if active {
        let selected = server.cli(home.path(), &["use", "personal", "--allow-billing"]);
        assert!(
            selected.status.success(),
            "{}",
            String::from_utf8_lossy(&selected.stderr)
        );
    }
    let marker = directory.join(".native-active.json");
    let active_before = std::fs::read(&marker).ok();
    let config_file = home.path().join(".codex/config.toml");
    let config_before = std::fs::read(&config_file).ok();
    let auth_file = home.path().join(".codex/auth.json");
    store::ensure_private_dir(auth_file.parent().unwrap()).unwrap();
    store::atomic_write(&auth_file, b"local-auth-sentinel").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    let output = server.cli(home.path(), &["login", "personal", "--no-browser"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Server login renewed"));
    assert_eq!(std::fs::read(&marker).ok(), active_before);
    assert_eq!(std::fs::read(&config_file).ok(), config_before);
    assert_eq!(std::fs::read(auth_file).unwrap(), b"local-auth-sentinel");
    assert!(!home.path().join(".codexctl/login-homes").exists());
    if active {
        let local = server.cli(home.path(), &["login", "new-local-profile", "--local"]);
        assert!(!local.status.success());
        assert!(String::from_utf8_lossy(&local.stderr).contains("remote provider is active"));
        assert!(!home.path().join(".codexctl/login-homes").exists());
    }
}

#[test]
fn server_exec_explains_unsupported_pinning_with_an_active_provider() {
    server_exec_unsupported_scenario(true, false);
}

#[test]
fn server_exec_explains_unsupported_pinning_without_prior_discovery() {
    server_exec_unsupported_scenario(false, false);
}

#[test]
fn server_exec_explains_unsupported_pinning_when_the_cached_server_is_offline() {
    server_exec_unsupported_scenario(false, true);
}

fn server_exec_unsupported_scenario(active: bool, offline: bool) {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let home = server.connected_home();
    if active {
        let selected = server.cli(home.path(), &["use", "personal", "--allow-billing"]);
        assert!(
            selected.status.success(),
            "{}",
            String::from_utf8_lossy(&selected.stderr)
        );
    }
    if offline {
        assert!(server.cli(home.path(), &["list"]).status.success());
        server.stop();
    }
    let config = home.path().join(".codex/config.toml");
    let marker = home.path().join(".codexctl/central/.native-active.json");
    let config_before = std::fs::read(&config).ok();
    let marker_before = std::fs::read(&marker).ok();
    let auth_file = home.path().join(".codex/auth.json");
    store::ensure_private_dir(auth_file.parent().unwrap()).unwrap();
    store::atomic_write(&auth_file, b"local-auth-sentinel").unwrap();
    let result = server.cli(
        home.path(),
        &[
            "exec",
            "--account",
            "personal",
            "--",
            "sh",
            "-c",
            "echo CHILD_STARTED",
        ],
    );
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(
        error.contains("pinned execution of server accounts is not supported"),
        "{error}"
    );
    assert!(error.contains("codexctl use <alias>"), "{error}");
    assert!(error.contains("codexctl codex"), "{error}");
    assert!(error.contains("changes the active account"), "{error}");
    assert!(!String::from_utf8_lossy(&result.stdout).contains("CHILD_STARTED"));
    assert!(!home.path().join(".codexctl/exec-homes/personal").exists());
    assert_eq!(std::fs::read(&config).ok(), config_before);
    assert_eq!(std::fs::read(&marker).ok(), marker_before);
    assert_eq!(std::fs::read(&auth_file).unwrap(), b"local-auth-sentinel");
}

#[test]
fn unknown_exec_alias_keeps_the_missing_profile_error_on_a_connected_machine() {
    let server = Server::start();
    let home = server.connected_home();
    let result = server.cli(home.path(), &["exec", "--account", "missing", "--", "true"]);
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(error.contains("profile 'missing' not found"), "{error}");
    assert!(
        !error.contains("pinned execution of server accounts is not supported"),
        "{error}"
    );
    assert!(!home.path().join(".codexctl/exec-homes/missing").exists());
}

#[test]
fn local_exec_guard_does_not_claim_server_pinning_is_unsupported() {
    local_exec_error_scenario(true);
}

#[test]
fn corrupt_local_exec_metadata_keeps_its_specific_error() {
    local_exec_error_scenario(false);
}

fn local_exec_error_scenario(active: bool) {
    let server = Server::start();
    let home = server.connected_home();
    if active {
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        assert!(
            server
                .cli(home.path(), &["use", "personal", "--allow-billing"])
                .status
                .success()
        );
    }
    let profile = home.path().join(".codexctl/profiles/local");
    store::ensure_private_dir(&profile).unwrap();
    store::atomic_write(
        &profile.join("auth.json"),
        &serde_json::to_vec(&auth("local-login", "local-seat")).unwrap(),
    )
    .unwrap();
    let meta: &[u8] = if active {
        br#"{"alias":"local","saved_at":"2026-10-03T00:00:00Z"}"#
    } else {
        b"{"
    };
    store::atomic_write(&profile.join("meta.json"), meta).unwrap();
    let result = server.cli(
        home.path(),
        &["exec", "--account", "local", "--", "echo", "CHILD_STARTED"],
    );
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    if active {
        assert!(error.contains("remote provider is active"), "{error}");
    } else {
        assert!(
            error.contains("failed to parse") && error.contains("meta.json"),
            "{error}"
        );
    }
    assert!(
        !error.contains("pinned execution of server accounts is not supported"),
        "{error}"
    );
    assert!(!error.contains("codexctl use <alias>"), "{error}");
    assert!(!String::from_utf8_lossy(&result.stdout).contains("CHILD_STARTED"));
    assert!(!home.path().join(".codexctl/exec-homes/local").exists());
}

#[test]
fn server_login_revocation_stops_the_native_child_and_rejects_future_status_delivery() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status()
            .is_success()
    );
    let id = "1".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    let response = server
        .http
        .post(format!("{}/v1/devices/revoke", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"id":"amir-laptop"}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 204);
    assert_eq!(
        server
            .login_request(&server.amir, "status", "personal", &id)
            .status(),
        401
    );
    central::register(
        &server.root.path().join("state"),
        "amir-replacement",
        "sawmills",
        "amir",
        &server.root.path().join("replacement.token"),
    )
    .unwrap();
    let replacement =
        std::fs::read_to_string(server.root.path().join("replacement.token")).unwrap();
    assert_eq!(
        server
            .login_request(&replacement, "status", "personal", &id)
            .status(),
        409
    );
    let record_path = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .map(|e| e.unwrap().path().join(format!("relogin/{id}/record.json")))
        .find(|p| p.exists())
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let record: Value = serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
        if record["phase"] == "canceled" {
            assert_eq!(record["child"]["status"], "exited");
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(server.token(&server.alex, "personal", None).status(), 200);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_failed_requests_total{reason=\"relogin_stopped\"} 1")
    );
}

#[test]
fn identical_operation_ids_do_not_cross_company_user_boundaries() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status()
            .is_success()
    );
    let id = "2".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    assert_eq!(
        server
            .login_request(&server.alex, "start", "personal", &id)
            .status(),
        200
    );
    assert_eq!(
        server
            .login_request(&server.alex, "cancel", "personal", &id)
            .status(),
        200
    );
    server.await_login(&server.alex, "personal", &id, "canceled");
    let amir: Value = server
        .login_request(&server.amir, "status", "personal", &id)
        .json()
        .unwrap();
    assert_eq!(amir["status"], "pending");
    server.login_request(&server.amir, "cancel", "personal", &id);
    server.await_login(&server.amir, "personal", &id, "canceled");
}

#[test]
fn unsupported_native_login_output_is_stopped_and_can_be_retried() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    store::atomic_write(&server.root.path().join("mode"), b"login-invalid-prompt").unwrap();
    let id = "3".repeat(64);
    let result: Value = server
        .login_request(&server.amir, "start", "personal", &id)
        .json()
        .unwrap();
    assert_eq!(result["status"], "failed");
    assert!(result["userCode"].is_null());
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let retry = "4".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &retry)
            .status(),
        200
    );
    server.login_request(&server.amir, "cancel", "personal", &retry);
    server.await_login(&server.amir, "personal", &retry, "canceled");
}

#[test]
fn restarting_after_native_grant_save_recovers_it_without_another_browser_login() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    store::atomic_write(&server.root.path().join("mode"), b"login-hold-after-save").unwrap();
    let id = "5".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let native = account.join(format!("relogin/{id}/home/auth.json"));
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.root.path().join("login-saved").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(native.exists());
    let process: Value = serde_json::from_slice(
        &std::fs::read(account.join(format!("relogin/{id}/record.json"))).unwrap(),
    )
    .unwrap();
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    // macOS has no parent-death signal. Stop this test's recorded native child explicitly.
    unsafe {
        libc::kill(
            process["child"]["process"]["pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    server.restart();
    server.await_login(&server.amir, "personal", &id, "completed");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn an_interrupted_pending_login_becomes_retryable_after_server_restart() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let id = "6".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let process: Value = serde_json::from_slice(
        &std::fs::read(account.join(format!("relogin/{id}/record.json"))).unwrap(),
    )
    .unwrap();
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    unsafe {
        libc::kill(
            process["child"]["process"]["pid"].as_i64().unwrap() as i32,
            libc::SIGKILL,
        );
    }
    std::thread::sleep(Duration::from_millis(100));
    server.restart();
    let previous: Value = server
        .login_request(&server.amir, "start", "personal", &id)
        .json()
        .unwrap();
    assert_eq!(previous["status"], "failed");
    let retry = "7".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &retry)
            .status(),
        200
    );
    server.login_request(&server.amir, "cancel", "personal", &retry);
    server.await_login(&server.amir, "personal", &retry, "canceled");
}

#[test]
fn read_only_restart_never_verifies_a_pending_replacement_and_writable_restart_recovers() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    let id = "8".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let result: Value = server
            .login_request(&server.amir, "status", "personal", &id)
            .json()
            .unwrap();
        if result["error"] == "relogin_failed" {
            assert_eq!(result["status"], "verifying");
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    server.stop();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let count = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    let (child, url) = Server::spawn_binary_with_flags(&server.root, &fixture, &["--read-only"]);
    server.child = child;
    server.url = url;
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        count
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    server.stop();
    server.restart();
    server.await_login(&server.amir, "personal", &id, "completed");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn verified_replacement_finishes_quarantine_retirement_before_recovery_reports_success() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "shared-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "work", "alex-login", "shared-seat")
            .status()
            .is_success()
    );
    let wrong = "9".repeat(64);
    server.login_request(&server.amir, "start", "personal", &wrong);
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("alex-login", "shared-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &wrong, "failed");
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    let repair = "a".repeat(64);
    server.login_request(&server.alex, "start", "work", &repair);
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("alex-login", "shared-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.alex, "work", &repair, "completed");
    server.stop();
    for entry in std::fs::read_dir(server.root.path().join("state/accounts")).unwrap() {
        let account = entry.unwrap().path();
        for (id, stage) in [(&wrong, "failed"), (&repair, "retiring")] {
            let path = account.join(format!("relogin/{id}/record.json"));
            if !path.exists() {
                continue;
            }
            let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            record["phase"] = json!(stage);
            record["retired"] = json!(false);
            store::atomic_write(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
        }
    }
    server.restart();
    server.await_login(&server.alex, "work", &repair, "completed");
    assert_eq!(server.token(&server.alex, "work", None).status(), 200);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
}

#[test]
fn server_relogin_replaces_only_the_original_account_and_survives_restart() {
    let mut server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status()
            .is_success()
    );
    assert!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status()
            .is_success()
    );
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let start = server
        .http
        .post(format!("{}/v1/relogin/start", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":"personal","id":"a".repeat(64)}))
        .send()
        .unwrap();
    assert_eq!(
        start.status(),
        200,
        "server-managed re-login must be available"
    );
    let flow: Value = start.json().unwrap();
    assert_eq!(flow["status"], "pending");
    assert_eq!(
        flow["verificationUrl"],
        "https://auth.openai.com/codex/device"
    );
    assert_eq!(flow["userCode"], "TEST-LOGIN");
    let retry = server
        .import(&server.amir, "personal", "amir-login", "amir-seat")
        .status();
    if retry != 409 {
        server.login_request(
            &server.amir,
            "cancel",
            "personal",
            flow["id"].as_str().unwrap(),
        );
        server.await_login(
            &server.amir,
            "personal",
            flow["id"].as_str().unwrap(),
            "canceled",
        );
    }
    assert_eq!(
        retry, 409,
        "the selected account stays reserved before a candidate grant exists"
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.token(&server.alex, "personal", None).status(), 200);
    let forbidden = server
        .http
        .post(format!("{}/v1/relogin/status", server.url))
        .bearer_auth(&server.alex)
        .json(&json!({"alias":"personal","id":flow["id"]}))
        .send()
        .unwrap();
    assert_eq!(forbidden.status(), 404);
    let mut replacement = auth("amir-login", "amir-seat");
    let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&json!({"sub":"amir-login","iat":2000000020_u64,"exp":4102444800_u64,"generation":20,"https://api.openai.com/auth":{"chatgpt_account_id":"amir-seat","chatgpt_plan_type":"pro"}})).unwrap());
    replacement["tokens"]["access_token"] = json!(format!("header.{body}."));
    replacement["tokens"]["refresh_token"] = json!("synthetic-fresh-relogin-grant");
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&replacement).unwrap(),
    )
    .unwrap();
    let mut done = false;
    for _ in 0..200 {
        let status: Value = server
            .http
            .post(format!("{}/v1/relogin/status", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","id":flow["id"]}))
            .send()
            .unwrap()
            .json()
            .unwrap();
        if status["status"] == "completed" {
            done = true;
            break;
        }
        assert!(
            status["error"].is_null(),
            "re-login failed: {}",
            status["error"]
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(done);
    let after: Value = server.token(&server.amir, "personal", None).json().unwrap();
    assert_ne!(before["revision"], after["revision"]);
    server.stop();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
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

#[test]
fn server_failure_diagnostics_probe() {
    use std::io::Write;

    let Ok(mode) = std::env::var("CENTRAL_TEST_FAILURE_DIAGNOSTICS") else {
        return;
    };
    if mode == "startup" {
        let root = tempfile::tempdir().unwrap();
        central::managed::setup(&root.path().join("state"), &root.path().join("key")).unwrap();
        Server::spawn_binary_with_flags(
            &root,
            &PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py"),
            &["--invalid-startup-diagnostic-flag"],
        );
        panic!("startup must refuse the invalid flag");
    }
    let server = Server::start();
    if mode == "http" {
        assert_eq!(
            server
                .http
                .get(format!("{}/missing-for-diagnostics", server.url))
                .send()
                .unwrap()
                .status(),
            404
        );
        panic!("controlled rejected HTTP request");
    }
    let mut log = std::fs::OpenOptions::new()
        .append(true)
        .open(server.root.path().join("server.stderr"))
        .unwrap();
    for _ in 0..256 {
        writeln!(log, "old-diagnostic-line {}", "x".repeat(128)).unwrap();
    }
    writeln!(log, "Authorization: Bearer synthetic-opaque-credential").unwrap();
    writeln!(log, "{}", json!({"reason":"synthetic-unclassified-secret"})).unwrap();
    writeln!(log, "{}", json!({"reason":"synthetic_opaque_credential"})).unwrap();
    writeln!(log, "{}", json!({"operation":"schema_migration","stage":"ddl","failure_class":"lock_timeout","sqlstate":"55P03"})).unwrap();
    writeln!(log, "{}", json!({"operation":"broker_request","stage":"live_session","reason":"live_session_failed","status":503,"access_token":"synthetic-access-credential","detail":"eyJhbGciOiJub25lIn0.synthetic.signature","unknown":"synthetic-unclassified-secret"})).unwrap();
    drop(log);
    assert_eq!(mode, "success", "controlled fixture failure");
}

#[test]
fn server_failure_diagnostics_print_only_a_bounded_sanitized_tail() {
    for mode in ["failure", "http", "startup", "success"] {
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "server_failure_diagnostics_probe", "--nocapture"])
            .env("CENTRAL_TEST_FAILURE_DIAGNOSTICS", mode)
            .output()
            .unwrap();
        assert_eq!(output.status.success(), mode == "success");
        let stderr = String::from_utf8_lossy(&output.stderr);
        if mode == "success" {
            assert!(!stderr.contains("server.stderr"));
            continue;
        }
        assert!(stderr.contains("server.stderr (sanitized tail)"));
        if mode == "startup" {
            assert!(stderr.contains("unstructured stderr omitted"));
            assert!(stderr.contains("managed server must start (invalid_json)"));
        } else if mode == "http" {
            assert!(stderr.contains("http_rejected"));
            assert!(stderr.contains("\"stage\":\"http\""));
            assert!(stderr.contains("404"));
        } else {
            assert!(stderr.contains("live_session_failed"));
            assert!(stderr.contains("503"));
            assert!(stderr.contains("\"sqlstate\":\"55P03\""));
        }
        assert!(!stderr.contains("old-diagnostic-line"));
        for secret in [
            "synthetic-opaque-credential",
            "synthetic-access-credential",
            "eyJhbGciOiJub25lIn0.synthetic.signature",
            "synthetic-unclassified-secret",
            "synthetic_opaque_credential",
        ] {
            assert!(
                !stderr.contains(secret),
                "stderr must exclude synthetic secrets"
            );
        }
        assert!(stderr.len() < 8192);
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

#[test]
fn connected_status_before_migration_shows_local_profiles() {
    let server = Server::start();
    let home = server.connected_home();
    local_profile(home.path(), "laptop-profile");

    let output = server.cli(home.path(), &["status"]);
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    assert!(
        stdout.contains("laptop-profile") && stdout.contains("local"),
        "{stdout}"
    );
    assert!(stdout.contains("No server accounts yet") && !stdout.contains("Label"));
}

#[test]
fn connected_status_formats_server_reset() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    let date = chrono::DateTime::from_timestamp(4102444800, 0)
        .unwrap()
        .with_timezone(&chrono::Local)
        .format("%a %b %d %H:%M")
        .to_string();

    let output = server.cli(home.path(), &["status"]);
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    assert!(
        stdout.contains("Window resets") && stdout.contains("in ") && stdout.contains(&date),
        "{stdout}"
    );
}

#[test]
fn connected_server_status_and_list_mark_the_active_account() {
    let server = Server::start();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    let selected = server.cli(home.path(), &["use", "personal", "--allow-billing"]);
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );

    for command in [["status"], ["list"]] {
        let output = server.cli(home.path(), &command);
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(output.status.success(), "{command:?}: {stdout}");
        assert!(stdout.contains("* personal"), "{command:?}: {stdout}");
        if command == ["status"] {
            assert!(
                stdout.contains("State") && stdout.contains("active"),
                "{stdout}"
            );
        }
    }
}

#[test]
fn connected_list_before_migration_shows_local_profiles() {
    let server = Server::start();
    let home = server.connected_home();
    local_profile(home.path(), "laptop-profile");

    let output = server.cli(home.path(), &["list"]);
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    assert!(
        stdout.contains("laptop-profile") && stdout.contains("local"),
        "{stdout}"
    );
    assert!(stdout.contains("No server accounts yet") && !stdout.contains("Plan"));
}

#[test]
fn connected_filtered_status_keeps_local_profile_errors() {
    let server = Server::start();
    let home = server.connected_home();
    local_profile(home.path(), "laptop-profile");

    let output = server.cli(home.path(), &["status", "--rate-limited"]);
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    assert!(
        stdout.contains("laptop-profile") && stdout.contains("credentials unavailable"),
        "{stdout}"
    );
}

#[test]
fn connected_status_shows_server_and_unmigrated_profiles_with_the_same_alias() {
    let server = Server::start();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    local_profile(home.path(), "personal");
    let transferred = local_profile(home.path(), "retired-profile");
    store::atomic_write(&transferred.join(".central-transfer.json"), b"{}").unwrap();

    let output = server.cli(home.path(), &["status"]);
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    assert_eq!(stdout.matches("personal").count(), 2, "{stdout}");
    assert!(
        stdout.contains("local")
            && stdout.contains("server")
            && !stdout.contains("retired-profile")
            && !stdout.contains("No server accounts yet"),
        "{stdout}"
    );
}

#[test]
fn connected_list_fetches_local_usage_and_preserves_credentials_on_failure() {
    use std::io::Write;
    let server = Server::start();
    let home = server.connected_home();
    let directory = local_profile(home.path(), "laptop-profile");
    let credentials = serde_json::to_vec(&auth("local-login", "local-seat")).unwrap();
    store::atomic_write(&directory.join("auth.json"), &credentials).unwrap();
    let proxy = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy_address = proxy.local_addr().unwrap();
    proxy.set_nonblocking(true).unwrap();
    let request = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        let mut stream = loop {
            match proxy.accept() {
                Ok((stream, _)) => break stream,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && std::time::Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(error) => panic!("usage request did not reach proxy: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream.try_clone().unwrap())
            .read_line(&mut line)
            .unwrap();
        stream
            .write_all(
                b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        line
    });

    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .arg("list")
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env("HTTPS_PROXY", format!("http://{proxy_address}"))
        .env("https_proxy", format!("http://{proxy_address}"))
        .env("NO_PROXY", "127.0.0.1")
        .env("no_proxy", "127.0.0.1")
        .output()
        .unwrap();

    assert!(
        request
            .join()
            .unwrap()
            .starts_with("CONNECT chatgpt.com:443")
    );
    assert!(
        output.status.success()
            && String::from_utf8(output.stdout)
                .unwrap()
                .contains("usage unavailable")
    );
    assert_eq!(
        std::fs::read(directory.join("auth.json")).unwrap(),
        credentials
    );
}

#[test]
fn when_users_share_an_alias_then_each_catalog_contains_only_their_own_seat() {
    let server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    server.import(&server.alex, "personal", "alex-login", "alex-seat");
    let amir = server.accounts(&server.amir);
    let alex = server.accounts(&server.alex);
    assert_eq!(amir[0]["accountId"], "amir-seat");
    assert_eq!(alex[0]["accountId"], "alex-seat");
    assert_eq!(
        (
            amir.as_array().unwrap().len(),
            alex.as_array().unwrap().len()
        ),
        (1, 1)
    );
}
#[test]
fn when_a_user_requests_another_users_alias_then_no_access_token_is_returned() {
    let server = Server::start();
    server.import(&server.amir, "private", "amir-login", "amir-seat");
    let response = server.token(&server.alex, "private", None);
    assert_eq!(response.status(), 404);
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({"error":"account_not_found"})
    );
}
#[test]
fn when_an_import_is_retried_after_refresh_then_the_latest_credentials_are_preserved() {
    let server = Server::start();
    let original = auth_with_expiry(
        "amir-login",
        "amir-seat",
        chrono::Utc::now().timestamp() + 1800,
    );
    server.import_auth(&server.amir, "personal", original.clone());
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let refreshed: Value = server
        .token(&server.amir, "personal", initial["revision"].as_str())
        .json()
        .unwrap();
    let retry = server.import_auth(&server.amir, "personal", original);
    let after: Value = server.token(&server.amir, "personal", None).json().unwrap();
    assert_eq!(retry.status(), 200);
    assert_eq!(after["revision"], refreshed["revision"]);
}
#[test]
fn when_a_user_imports_a_seat_already_owned_by_someone_else_then_the_server_refuses() {
    let server = Server::start();
    server.import(&server.amir, "personal", "same-login", "same-seat");
    let response = server.import(&server.alex, "personal", "same-login", "same-seat");
    assert_eq!(response.status(), 409);
    assert_eq!(server.accounts(&server.alex), json!([]));
}
#[test]
fn when_a_device_is_revoked_then_it_cannot_list_or_refresh_accounts() {
    let server = Server::start();
    central::revoke(&server.root.path().join("state"), "amir-laptop").unwrap();
    let response = server.token(&server.amir, "personal", None);
    assert_eq!(response.status(), 401);
    assert_eq!(
        server.accounts(&server.amir),
        json!({"error":"unauthorized"})
    );
}
#[test]
fn when_a_user_is_disabled_then_existing_devices_lose_access() {
    let server = Server::start();
    central::managed::set_user(&server.root.path().join("state"), "amir", false).unwrap();
    let response = server.token(&server.amir, "personal", None);
    assert_eq!(response.status(), 403);
}
#[test]
fn when_the_server_restarts_then_it_preserves_the_refreshed_account() {
    let mut server = Server::start();
    server.import_expiring(&server.amir, "personal", "amir-login", "amir-seat");
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let refreshed: Value = server
        .token(&server.amir, "personal", initial["revision"].as_str())
        .json()
        .unwrap();
    server.stop();
    server.restart();
    let after: Value = server.token(&server.amir, "personal", None).json().unwrap();
    assert_eq!(after["revision"], refreshed["revision"]);
}
#[test]
fn when_multiple_clients_refresh_the_same_revision_then_the_owner_rotates_once() {
    let server = Server::start();
    server.import_expiring(&server.amir, "personal", "amir-login", "amir-seat");
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            server
                .token(&server.amir, "personal", initial["revision"].as_str())
                .json::<Value>()
                .unwrap()
        });
        let second = scope.spawn(|| {
            server
                .token(&server.amir, "personal", initial["revision"].as_str())
                .json::<Value>()
                .unwrap()
        });
        (first.join().unwrap(), second.join().unwrap())
    });
    assert_eq!(results.0["revision"], results.1["revision"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}
#[test]
fn healthy_native_token_helpers_do_not_force_a_refresh() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let connection = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec![
                "central-token",
                "--connection",
                connection.to_str().unwrap(),
            ]
        };
        assert!(server.cli(home.path(), &args).status.success());
        let count = server.root.path().join("count");
        let before = std::fs::read_to_string(&count).unwrap();
        // Exercise the actual provider interval with the same parent. Advance the
        // server guard too, so it cannot hide an unnecessary forced refresh.
        for _ in 0..2 {
            std::thread::sleep(Duration::from_secs(60));
            server.advance_rotation_clock();
            let token = server.cli(home.path(), &args);
            assert!(
                token.status.success(),
                "{}",
                String::from_utf8_lossy(&token.stderr)
            );
            assert_eq!(
                std::fs::read_to_string(&count).unwrap(),
                before,
                "scheduled helper rechecks must not rotate healthy access (active={active})"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn native_token_helpers_ignore_legacy_call_history_and_keep_serving() {
    use std::os::unix::fs::PermissionsExt;
    for active in [true, false] {
        for unreadable in [false, true] {
            let server = Server::start();
            assert_eq!(
                server
                    .import(&server.amir, "personal", "amir-login", "amir-seat")
                    .status(),
                200
            );
            let home = server.connected_home();
            assert!(
                server
                    .cli(home.path(), &["use", "personal"])
                    .status
                    .success()
            );
            let path = home.path().join(".codexctl/central/personal.json");
            let args = if active {
                vec!["central-token", "--active"]
            } else {
                vec!["central-token", "--connection", path.to_str().unwrap()]
            };
            assert!(server.cli(home.path(), &args).status.success());
            let history_path = path.with_file_name(".personal.json.token-calls.json");
            store::atomic_write(&history_path, b"invalid-json").unwrap();
            if unreadable {
                // Old history must not affect token delivery even when non-private.
                std::fs::set_permissions(&history_path, std::fs::Permissions::from_mode(0o644))
                    .unwrap();
            }
            server.advance_rotation_clock();
            let count = server.root.path().join("count");
            let before = std::fs::read_to_string(&count).unwrap();
            let token = server.cli(home.path(), &args);
            assert!(
                token.status.success(),
                "invalid advisory history must not deny tokens (active={active}, unreadable={unreadable}): {}",
                String::from_utf8_lossy(&token.stderr)
            );
            assert_eq!(std::fs::read_to_string(count).unwrap(), before);
            assert_eq!(std::fs::read(&history_path).unwrap(), b"invalid-json");
            assert_eq!(
                std::fs::metadata(history_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                if unreadable { 0o644 } else { 0o600 }
            );
        }
    }
}

#[test]
fn native_token_helpers_preserve_the_released_connection_schema() {
    // These are the fields accepted by the strict v0.1.48 connection reader.
    const RELEASED_FIELDS: &[&str] = &[
        "user_id",
        "alias",
        "server",
        "device_token_file",
        "account_id",
        "revision",
        "allow_billing",
        "launch_pinned",
        "approved_billing_plan",
        "approved_billing_class",
        "session_id",
        "loan_id",
    ];
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let path = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec!["central-token", "--connection", path.to_str().unwrap()]
        };
        let token = server.cli(home.path(), &args);
        assert!(
            token.status.success(),
            "{}",
            String::from_utf8_lossy(&token.stderr)
        );
        let connection: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(!connection["revision"].as_str().unwrap().is_empty());
        assert!(
            connection
                .as_object()
                .unwrap()
                .keys()
                .all(|key| RELEASED_FIELDS.contains(&key.as_str())),
            "token delivery must keep the connection readable by v0.1.48 (active={active})"
        );
    }
}

#[test]
fn rapid_native_token_retry_from_the_same_parent_does_not_force_a_refresh() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let connection = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec![
                "central-token",
                "--connection",
                connection.to_str().unwrap(),
            ]
        };
        let first = server.cli(home.path(), &args);
        assert!(
            first.status.success(),
            "{}",
            String::from_utf8_lossy(&first.stderr)
        );
        server.advance_rotation_clock();
        let count = server.root.path().join("count");
        let before: u32 = std::fs::read_to_string(&count).unwrap().parse().unwrap();
        let retry = server.cli(home.path(), &args);
        assert!(
            retry.status.success(),
            "{}",
            String::from_utf8_lossy(&retry.stderr)
        );
        let after: u32 = std::fs::read_to_string(count).unwrap().parse().unwrap();
        assert_eq!(
            after, before,
            "a fast retry must not rotate healthy access (active={active})"
        );
    }
}

#[test]
fn native_token_reruns_observe_another_clients_rotation_without_rotating_again() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let path = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec!["central-token", "--connection", path.to_str().unwrap()]
        };
        // B holds the prior revision and a healthy expiry hint.
        assert!(server.cli(home.path(), &args).status.success());
        let prior: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // A renews a near-expiry token; B receives the healthy replacement.
        store::atomic_write(&server.root.path().join("mode"), b"refresh-extends-expiry").unwrap();
        server.advance_rotation_clock();
        let rotated: Value = server
            .token(&server.amir, "personal", prior["revision"].as_str())
            .json()
            .unwrap();
        assert_ne!(rotated["revision"], prior["revision"]);
        let count = server.root.path().join("count");
        let before = std::fs::read_to_string(&count).unwrap();
        for _ in 0..3 {
            // B's 401 reruns must fetch A's revision, even after learning it.
            server.advance_rotation_clock();
            let token = server.cli(home.path(), &args);
            assert!(
                token.status.success(),
                "{}",
                String::from_utf8_lossy(&token.stderr)
            );
            assert_eq!(
                String::from_utf8(token.stdout).unwrap().trim(),
                rotated["accessToken"].as_str().unwrap()
            );
            let current: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            assert_eq!(current["revision"], rotated["revision"]);
            assert_eq!(
                std::fs::read_to_string(&count).unwrap(),
                before,
                "B must add zero rotations (active={active})"
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn ten_native_token_parents_rerun_three_times_without_forcing() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let path = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec!["central-token", "--connection", path.to_str().unwrap()]
        };
        let initial = server.cli(home.path(), &args);
        assert!(initial.status.success());
        let signals = tempfile::tempdir().unwrap();
        let mut parents: Vec<Child> = (0..10)
            .map(|parent| {
                Command::new("sh")
                    .args([
                        "-c",
                        r#"
                    umask 077
                    signals=$1; parent=$2; shift 2
                    for round in 0 1 2 3; do
                        attempts=0
                        if [ "$round" -gt 0 ]; then
                            until [ -f "$signals/go.$round" ]; do
                                attempts=$((attempts+1))
                                [ "$attempts" -lt 3000 ] || exit 1
                                sleep 0.01
                            done
                        fi
                        "$@" > "$signals/$parent.tmp" || exit 1
                        mv "$signals/$parent.tmp" "$signals/$parent.$round" || exit 1
                    done
                "#,
                        "token-parent",
                    ])
                    .arg(signals.path())
                    .arg(parent.to_string())
                    .arg(env!("CARGO_BIN_EXE_codexctl"))
                    .args(&args)
                    .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
                    .env("HOME", home.path())
                    .env_remove("CODEX_HOME")
                    .env_remove("CODEXCTL_PINNED_ALIAS")
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let count = server.root.path().join("count");
        let before = std::fs::read_to_string(&count).unwrap();
        for round in 0..=3 {
            if round > 0 {
                // Advance the server guard before each burst so it cannot mask forcing.
                server.advance_rotation_clock();
                std::fs::write(signals.path().join(format!("go.{round}")), b"go").unwrap();
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(30);
            while !(0..10).all(|parent| signals.path().join(format!("{parent}.{round}")).exists()) {
                if std::time::Instant::now() >= deadline {
                    for parent in &mut parents {
                        let _ = parent.kill();
                        let _ = parent.wait();
                    }
                    panic!("ten token parents did not finish round {round}");
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            for parent in 0..10 {
                assert!(
                    std::fs::read(signals.path().join(format!("{parent}.{round}"))).unwrap()
                        == initial.stdout,
                    "healthy shared access must stay current (active={active}, round={round})"
                );
            }
            assert_eq!(
                std::fs::read_to_string(&count).unwrap(),
                before,
                "ten parents must add zero rotations (active={active}, round={round})"
            );
        }
        for parent in parents {
            let output = parent.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn near_expiry_native_token_helpers_force_a_refresh() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let path = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec!["central-token", "--connection", path.to_str().unwrap()]
        };
        assert!(server.cli(home.path(), &args).status.success());
        let hint_path = path.with_file_name(".personal.json.token-expiry.json");
        let mut hint: Value = serde_json::from_slice(&std::fs::read(&hint_path).unwrap()).unwrap();
        hint["access_expires_at"] = json!(chrono::Utc::now().timestamp() + 3599);
        hint["future_metadata"] = json!(true);
        store::atomic_write(&hint_path, &serde_json::to_vec(&hint).unwrap()).unwrap();
        server.advance_rotation_clock();
        let count = server.root.path().join("count");
        let before: u32 = std::fs::read_to_string(&count).unwrap().parse().unwrap();
        let token = server.cli_from_fresh_parent(home.path(), &args);
        assert!(
            token.status.success(),
            "{}",
            String::from_utf8_lossy(&token.stderr)
        );
        let after: u32 = std::fs::read_to_string(count).unwrap().parse().unwrap();
        assert_eq!(
            after,
            before + 1,
            "near-expiry access must rotate (active={active})"
        );
    }
}

#[cfg(unix)]
#[test]
fn native_token_helpers_ignore_expiry_from_a_different_revision() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let path = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec!["central-token", "--connection", path.to_str().unwrap()]
        };
        assert!(server.cli(home.path(), &args).status.success());
        let hint_path = path.with_file_name(".personal.json.token-expiry.json");
        // An old helper or interrupted pair of writes can leave this revision behind.
        store::atomic_write(
            &hint_path,
            &serde_json::to_vec(&json!({
                "revision":"prior-helper-revision",
                "access_expires_at":chrono::Utc::now().timestamp()+3599
            }))
            .unwrap(),
        )
        .unwrap();
        server.advance_rotation_clock();
        let count = server.root.path().join("count");
        let before = std::fs::read_to_string(&count).unwrap();
        let token = server.cli_from_fresh_parent(home.path(), &args);
        assert!(
            token.status.success(),
            "{}",
            String::from_utf8_lossy(&token.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(count).unwrap(),
            before,
            "stale expiry must not force a different revision (active={active})"
        );
        let connection: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let hint: Value = serde_json::from_slice(&std::fs::read(hint_path).unwrap()).unwrap();
        assert_eq!(hint["revision"], connection["revision"]);
        assert_eq!(hint["access_expires_at"], 4102444800_i64);
    }
}

#[cfg(unix)]
#[test]
fn another_native_token_parent_does_not_force_and_old_connections_gain_an_expiry_hint() {
    for active in [true, false] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let path = home.path().join(".codexctl/central/personal.json");
        let args = if active {
            vec!["central-token", "--active"]
        } else {
            vec!["central-token", "--connection", path.to_str().unwrap()]
        };
        let first = server.cli(home.path(), &args);
        assert!(first.status.success());
        let hint_path = path.with_file_name(".personal.json.token-expiry.json");
        std::fs::remove_file(&hint_path).unwrap();
        server.advance_rotation_clock();
        let count = server.root.path().join("count");
        let before = std::fs::read_to_string(&count).unwrap();
        let second = server.cli_from_fresh_parent(home.path(), &args);
        assert!(
            second.status.success(),
            "{}",
            String::from_utf8_lossy(&second.stderr)
        );
        assert_eq!(
            std::fs::read_to_string(count).unwrap(),
            before,
            "another parent must not trigger recovery (active={active})"
        );
        let connection_text = std::fs::read_to_string(&path).unwrap();
        let connection: Value = serde_json::from_str(&connection_text).unwrap();
        assert!(connection.get("access_expires_at").is_none());
        let hint_text = std::fs::read_to_string(&hint_path).unwrap();
        let hint: Value = serde_json::from_str(&hint_text).unwrap();
        assert_eq!(hint["revision"], connection["revision"]);
        assert_eq!(hint["access_expires_at"], 4102444800_i64);
        let history_path = path.with_file_name(".personal.json.token-calls.json");
        assert!(
            !history_path.exists(),
            "helpers must not create call history"
        );
        let access = String::from_utf8(second.stdout).unwrap();
        for text in [connection_text, hint_text] {
            assert!(
                !text.contains(access.trim()),
                "access token must never be persisted"
            );
            assert!(
                !text.contains("synthetic-refresh"),
                "refresh token must never be persisted"
            );
        }
        use std::os::unix::fs::PermissionsExt;
        for private_path in [path, hint_path] {
            assert_eq!(
                std::fs::metadata(private_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
    }
}

#[cfg(unix)]
#[test]
fn rapid_native_token_calls_on_different_connections_do_not_force() {
    let server = Server::start();
    for (alias, seat) in [("personal", "amir-seat"), ("work", "work-seat")] {
        assert_eq!(
            server
                .import(&server.amir, alias, "amir-login", seat)
                .status(),
            200
        );
    }
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "work"]).status.success());
    assert!(
        server
            .cli_from_fresh_parent(home.path(), &["central-token", "--active"])
            .status
            .success()
    );
    let work: Value = serde_json::from_slice(
        &std::fs::read(home.path().join(".codexctl/central/work.json")).unwrap(),
    )
    .unwrap();
    assert!(
        !work["revision"].as_str().unwrap().is_empty(),
        "work needs a revision so an incorrect shared timer would force it"
    );
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );
    assert!(
        server
            .cli(home.path(), &["central-token", "--active"])
            .status
            .success()
    );
    assert!(server.cli(home.path(), &["use", "work"]).status.success());
    server.advance_rotation_clock();
    let count = server.root.path().join("count");
    let before = std::fs::read_to_string(&count).unwrap();
    let token = server.cli(home.path(), &["central-token", "--active"]);
    assert!(
        token.status.success(),
        "{}",
        String::from_utf8_lossy(&token.stderr)
    );
    assert_eq!(std::fs::read_to_string(count).unwrap(), before);
}

#[test]
fn when_a_machine_uses_the_server_then_the_regular_codex_provider_has_a_token_helper() {
    let server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    let home = server.connected_home();
    let output = server.cli(home.path(), &["use"]);
    let config = std::fs::read_to_string(home.path().join(".codex/config.toml")).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(config.contains("central-token"));
    assert!(!home.path().join(".codex/auth.json").exists());
}
#[test]
fn when_a_local_profile_is_migrated_then_local_refresh_is_fenced_and_remote_use_works() {
    let server = Server::start();
    let home = server.connected_home();
    let profile = home.path().join(".codexctl/profiles/personal");
    store::ensure_private_dir(&profile).unwrap();
    store::atomic_write(
        &profile.join("auth.json"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    store::atomic_write(
        &profile.join("meta.json"),
        br#"{"alias":"personal","label":"Personal","saved_at":"2026-09-29"}"#,
    )
    .unwrap();
    let paths = codexctl::config::Paths::from_home(home.path().to_owned());
    store::atomic_write(
        &paths.codex_auth_json(),
        &std::fs::read(profile.join("auth.json")).unwrap(),
    )
    .unwrap();
    codexctl::profile::set_active_from(&paths, "personal").unwrap();
    let migration = server.cli(home.path(), &["migrate", "--all", "--exclusive-owner"]);
    assert!(
        migration.status.success(),
        "{}",
        String::from_utf8_lossy(&migration.stderr)
    );
    let identity = server.cli(home.path(), &["whoami"]);
    assert!(String::from_utf8_lossy(&identity.stdout).contains("no active profile"));
    let usage = server.cli(home.path(), &["use", "personal"]);
    assert!(
        usage.status.success(),
        "{}",
        String::from_utf8_lossy(&usage.stderr)
    );
    assert!(api_read_fails(&profile.join("auth.json")));
    assert!(server.cli(home.path(), &["disconnect"]).status.success());
    let identity = server.cli(home.path(), &["whoami"]);
    assert!(String::from_utf8_lossy(&identity.stdout).contains("no active profile"));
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

#[test]
fn sso_startup_preserves_the_reason_when_its_selected_port_is_occupied() {
    let mut issuer = EnrollmentServer::start(company_identity());
    issuer.server.stop();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let failure =
        EnrollmentServer::try_spawn_broker_at(&mut issuer.server, occupied.local_addr().unwrap())
            .expect_err("an occupied listener must refuse startup");
    assert!(
        failure.bind_conflict(),
        "startup lost the bind failure: {failure}"
    );
    assert!(failure.status.is_some_and(|status| !status.success()));
    assert_startup_failure_reaped(&failure);
}

#[test]
fn sso_startup_recovers_when_another_listener_takes_its_selected_port() {
    let mut issuer = EnrollmentServer::start(company_identity());
    issuer.server.stop();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let address = occupied.local_addr().unwrap();
    EnrollmentServer::spawn_broker_at(&mut issuer.server, address);
    assert_ne!(issuer.server.url, format!("http://{address}"));
    let challenge = issuer.challenge();
    let page = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(page.status(), 200);
    assert_eq!(issuer.approve(&page.text().unwrap()).status(), 200);
    assert_eq!(issuer.poll(&challenge).status(), 200);
}

#[test]
fn sso_startup_does_not_retry_invalid_configuration_after_an_old_bind_failure() {
    let mut issuer = EnrollmentServer::start(company_identity());
    issuer.server.stop();
    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let previous =
        EnrollmentServer::try_spawn_broker_at(&mut issuer.server, occupied.local_addr().unwrap())
            .unwrap_err();
    assert!(previous.bind_conflict());
    let config = issuer.server.root.path().join("sso.json");
    let mut value: Value = serde_json::from_slice(&std::fs::read(&config).unwrap()).unwrap();
    value["allowed_domains"] = json!([]);
    store::atomic_write(&config, &serde_json::to_vec(&value).unwrap()).unwrap();
    let error = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        EnrollmentServer::spawn_broker(&mut issuer.server);
    }))
    .expect_err("invalid SSO configuration must refuse startup");
    let message = error.downcast_ref::<String>().unwrap();
    assert!(message.contains("SSO requires allowed company email domains"));
    let audit = std::fs::read_to_string(issuer.server.root.path().join("sso-audit.log")).unwrap();
    assert_eq!(
        audit
            .matches("SSO requires allowed company email domains")
            .count(),
        1
    );
}

#[test]
fn sso_startup_real_issuer_is_ready_without_reverse_dns() {
    let root = tempfile::tempdir().unwrap();
    let result = readiness::ReadyChild::start(
        Command::new("python3")
            .args([
                "-c",
                r#"import pathlib, runpy, socket, sys, time
def stalled_dns(*args):
    pathlib.Path(sys.argv[1], 'dns-entered').write_text('entered')
    time.sleep(60)
socket.getfqdn = stalled_dns
script = sys.argv.pop(1)
runpy.run_path(script, run_name='__main__')"#,
            ])
            .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/company_oidc.py"))
            .arg(root.path()),
        &root.path().join("startup.log"),
        Duration::from_secs(20),
    );
    let issuer = result.unwrap_or_else(|error| {
        panic!(
            "OIDC issuer must start without reverse DNS (resolver entered: {}): {error}",
            root.path().join("dns-entered").exists()
        )
    });
    let url = issuer.ready["issuer"].as_str().unwrap();
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let discovery: Value = http
        .get(format!("{url}/.well-known/openid-configuration"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(discovery["issuer"], url);
    let keys: Value = http
        .get(format!("{url}/keys"))
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(keys["keys"][0]["kty"], "RSA");
    assert!(!root.path().join("dns-entered").exists());
}

#[test]
fn sso_startup_deadline_reaps_a_child_with_partial_readiness() {
    let root = tempfile::tempdir().unwrap();
    let started = std::time::Instant::now();
    let error = readiness::ReadyChild::start(
        Command::new("python3")
            .args([
                "-c",
                "import pathlib,sys,time; sys.stdout.write('{'); sys.stdout.flush(); pathlib.Path(sys.argv[1]).write_text('written'); time.sleep(60)",
            ])
            .arg(root.path().join("partial-written")),
        &root.path().join("startup.log"),
        Duration::from_secs(3),
    )
    .err()
    .expect("a partial readiness line must not bypass the deadline");
    assert_eq!(error.reason, "deadline");
    assert!(root.path().join("partial-written").exists());
    assert!(started.elapsed() < Duration::from_secs(6));
    assert_startup_failure_reaped(&error);
}

#[test]
fn sso_startup_keeps_only_current_exit_diagnostics_without_echoing_stdout() {
    let root = tempfile::tempdir().unwrap();
    let log = root.path().join("startup.log");
    std::fs::write(&log, b"Address already in use (old attempt)\n").unwrap();
    let error = readiness::ReadyChild::start(
        Command::new("python3").args([
            "-c",
            "import sys; sys.stderr.write('synthetic startup fault'); sys.stdout.write('synthetic-secret-readiness-payload'); sys.exit(7)",
        ]),
        &log,
        Duration::from_secs(3),
    )
    .err()
    .expect("an early exit must fail readiness");
    assert_eq!(error.reason, "eof");
    assert_eq!(error.status.and_then(|status| status.code()), Some(7));
    assert_eq!(error.stderr, "synthetic startup fault");
    assert!(
        !error.bind_conflict(),
        "old stderr must not authorize a retry"
    );
    assert!(
        !error
            .to_string()
            .contains("synthetic-secret-readiness-payload")
    );
    assert_startup_failure_reaped(&error);
}

#[test]
fn sso_startup_reaps_a_ready_issuer_when_later_setup_panics() {
    let mut reaped_status = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        EnrollmentServer::with_setup(
            company_identity(),
            json!({"allowed_domains": []}),
            |_, issuer| reaped_status = Some(issuer.reaped_status.clone()),
        );
    }));
    assert!(result.is_err());
    let reaped_status = reaped_status.expect("setup must have received a ready issuer");
    assert!(
        reaped_status.get().is_some(),
        "the owned issuer must be waited on during unwinding"
    );
}

#[test]
fn sso_startup_rejects_a_dead_real_issuer_and_reaps_the_broker() {
    let mut issuer = EnrollmentServer::start(company_identity());
    issuer.server.stop();
    issuer.issuer.kill().unwrap();
    issuer.issuer.wait().unwrap();
    let address = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let started = std::time::Instant::now();
    let error = EnrollmentServer::try_spawn_broker_at(&mut issuer.server, address).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        error.stderr.contains("company SSO discovery failed"),
        "{error}"
    );
    assert!(!error.bind_conflict());
    assert_startup_failure_reaped(&error);
}

#[test]
fn sso_startup_bounds_the_stderr_of_an_early_exit() {
    let root = tempfile::tempdir().unwrap();
    let error = readiness::ReadyChild::start(
        Command::new("python3").args([
            "-c",
            "import sys; sys.stderr.write('x'*10000+'synthetic startup fault'); sys.exit(7)",
        ]),
        &root.path().join("startup.log"),
        Duration::from_secs(3),
    )
    .err()
    .expect("an early exit must fail readiness");
    assert!(error.stderr.len() <= 4096);
    assert!(error.stderr.ends_with("synthetic startup fault"));
    assert_startup_failure_reaped(&error);
}

#[test]
fn sso_startup_preserves_the_os_cause_of_a_log_open_failure() {
    let root = tempfile::tempdir().unwrap();
    let error = readiness::ReadyChild::start(
        Command::new("python3").arg("--version"),
        root.path(),
        Duration::from_secs(3),
    )
    .err()
    .expect("a directory cannot be used as the stderr file");
    assert_eq!(error.reason, "stderr_open");
    assert_eq!(error.io_error.unwrap().raw_os_error(), Some(libc::EISDIR));
    assert_eq!(error.pid, 0, "the log failure must precede child spawn");
}

fn assert_startup_failure_reaped(failure: &readiness::StartupFailure) {
    // ReadyChild obtains this status only from its owned Child::wait/try_wait.
    assert!(
        failure.pid > 0 && failure.status.is_some(),
        "startup failure must retain a successful owned wait: {failure}"
    );
}

#[test]
fn enrollment_pages_allow_only_their_bundled_styles_and_escape_device_names() {
    use base64::engine::general_purpose::STANDARD;
    use sha2::{Digest, Sha256};

    fn check_page(response: reqwest::blocking::Response) -> String {
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["cache-control"], "no-store");
        assert_eq!(response.headers()["referrer-policy"], "no-referrer");
        assert_eq!(response.headers()["x-content-type-options"], "nosniff");
        let policy = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let html = response.text().unwrap();
        let style = html
            .split("<style>")
            .nth(1)
            .unwrap()
            .split("</style>")
            .next()
            .unwrap();
        let hash = STANDARD.encode(Sha256::digest(style.as_bytes()));
        let script = html
            .split("<script>")
            .nth(1)
            .unwrap()
            .split("</script>")
            .next()
            .unwrap();
        let script_hash = STANDARD.encode(Sha256::digest(script.as_bytes()));
        assert_eq!(
            policy,
            format!(
                "default-src 'none'; style-src 'sha256-{hash}'; script-src 'sha256-{script_hash}'; font-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
            )
        );
        html
    }

    let issuer = EnrollmentServer::start(company_identity());
    let challenge: Value = issuer
        .server
        .http
        .post(format!("{}/v1/enrollment/start", issuer.server.url))
        .json(&json!({"name":"Mac <img src=x onerror=alert(1)> & laptop"}))
        .send()
        .unwrap()
        .json()
        .unwrap();
    let html = check_page(issuer.browser(challenge["verificationUrl"].as_str().unwrap()));
    assert!(html.contains("Mac &lt;img src=x onerror=alert(1)&gt; &amp; laptop"));
    assert!(!html.contains("<img"));
    check_page(issuer.approve(&html));
    assert_eq!(issuer.poll(&challenge).status(), 200);
}
#[test]
fn when_company_sign_in_is_confirmed_then_only_the_requesting_device_receives_a_credential() {
    let issuer = EnrollmentServer::start(company_identity());
    let challenge = issuer.challenge();
    let page = issuer
        .browser(challenge["verificationUrl"].as_str().unwrap())
        .text()
        .unwrap();
    issuer.approve(&page);
    let grant = issuer.poll(&challenge).json::<Value>().unwrap();
    let me: Value = issuer
        .server
        .http
        .get(format!("{}/v1/me", issuer.server.url))
        .bearer_auth(grant["deviceToken"].as_str().unwrap())
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert!(me["id"].as_str().is_some());
    assert_eq!(issuer.poll(&challenge).status(), 410);
}
#[test]
fn when_the_company_callback_has_not_been_confirmed_then_no_device_credential_is_issued() {
    let issuer = EnrollmentServer::start(company_identity());
    let challenge = issuer.challenge();
    issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    let response = issuer.poll(&challenge);
    assert_eq!(response.status(), 202);
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({"status":"pending"})
    );
}
// The loopback issuer signs Google-style claims; no real Google credentials are used.
#[test]
fn google_workspace_refuses_a_consumer_with_a_verified_company_email() {
    let identity = json!({"sub": "consumer", "email": "consumer@sawmills.ai"});
    let issuer = EnrollmentServer::with_sso(
        identity,
        json!({
            "allowed_hosted_domains": ["sawmills.ai"]
        }),
    );
    let challenge = issuer.challenge();
    let response = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().unwrap()["error"],
        "company_identity_required"
    );
}
#[test]
fn a_browser_gets_an_error_page_with_the_same_status() {
    let identity = json!({"sub": "consumer", "email": "consumer@sawmills.ai"});
    let issuer = EnrollmentServer::with_sso(
        identity,
        json!({
            "allowed_hosted_domains": ["sawmills.ai"]
        }),
    );
    let browser = reqwest::blocking::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let accept = "text/html,application/xhtml+xml,*/*;q=0.8";
    let challenge = issuer.challenge();
    let response = browser
        .get(challenge["verificationUrl"].as_str().unwrap())
        .header("accept", accept)
        .send()
        .unwrap();
    assert_eq!(response.status(), 403);
    assert!(
        response.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert!(response.headers().contains_key("content-security-policy"));
    let html = response.text().unwrap();
    assert!(html.contains("Use your company account"), "{html}");
    assert!(!html.contains("name=\"approval\""));
    let expired = browser
        .get(format!("{}/enroll?code=UNKNOWN", issuer.server.url))
        .header("accept", accept)
        .send()
        .unwrap();
    assert_eq!(expired.status(), 410);
    assert!(expired.text().unwrap().contains("This link has expired"));
    // CLI and API clients keep the exact JSON body and status.
    for accept in [
        None,
        Some("application/json"),
        Some("application/json, text/html;q=0"),
    ] {
        let mut request = browser.get(format!("{}/enroll?code=UNKNOWN", issuer.server.url));
        if let Some(accept) = accept {
            request = request.header("accept", accept);
        }
        let response = request.send().unwrap();
        assert_eq!(response.status(), 410);
        assert_eq!(
            response.text().unwrap(),
            r#"{"error":"enrollment_expired"}"#
        );
    }
}
#[test]
fn google_workspace_checks_the_signed_domain_and_verified_email() {
    // A personal Google account signs a token with no hd claim at all.
    for (hd, verified, status) in [
        (Some("other.example"), true, 403),
        (None, true, 403),
        (Some("sawmills.ai"), false, 403),
        (Some("sawmills.ai"), true, 200),
    ] {
        let mut identity = company_identity();
        identity["email"] = json!("workspace-member@sawmills.ai");
        if let Some(hd) = hd {
            identity["hd"] = json!(hd);
        }
        identity["verified"] = json!(verified);
        let issuer = EnrollmentServer::with_sso(
            identity,
            json!({
                "allowed_hosted_domains": ["sawmills.ai"]
            }),
        );
        let challenge = issuer.challenge();
        let start = issuer
            .server
            .http
            .get(challenge["verificationUrl"].as_str().unwrap())
            .build()
            .unwrap();
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let redirect = client.execute(start).unwrap();
        let location =
            reqwest::Url::parse(redirect.headers()["location"].to_str().unwrap()).unwrap();
        assert!(
            location
                .query_pairs()
                .any(|(key, value)| key == "hd" && value == "sawmills.ai")
        );
        let response = issuer.browser(location.as_str());
        assert_eq!(response.status(), status);
        if status == 403 {
            assert_eq!(
                response.json::<Value>().unwrap()["error"],
                "company_identity_required"
            );
        }
    }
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
#[test]
fn google_migration_links_once_and_preserves_accounts_and_machine_credentials() {
    let issuer = google_migration_server(google_identity());
    assert_eq!(
        issuer
            .server
            .import(&issuer.server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let cookie = issuer.dashboard_cookie();
    let dashboard = issuer
        .server
        .http
        .get(format!("{}/accounts/data", issuer.server.url))
        .header("cookie", cookie)
        .send()
        .unwrap();
    assert_eq!(dashboard.status(), 200);
    assert!(dashboard.text().unwrap().contains("personal"));
    let token = enroll(&issuer);
    assert_eq!(issuer.server.accounts(&token)[0]["alias"], "personal");
    assert_eq!(
        issuer.server.accounts(&issuer.server.amir)[0]["alias"],
        "personal"
    );
    assert_eq!(
        issuer
            .server
            .token(&issuer.server.amir, "personal", None)
            .status(),
        200
    );
    let me: Value = issuer
        .server
        .http
        .get(format!("{}/v1/me", issuer.server.url))
        .bearer_auth(&token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(me["id"], clerk_user_id());
    let second = enroll(&issuer);
    assert_eq!(issuer.server.accounts(&second)[0]["alias"], "personal");
    let mut other = google_identity();
    other["sub"] = json!("another-google-subject");
    store::atomic_write(
        &issuer.server.root.path().join("identity.json"),
        &serde_json::to_vec(&other).unwrap(),
    )
    .unwrap();
    let challenge = issuer.challenge();
    assert_eq!(
        issuer
            .browser(challenge["verificationUrl"].as_str().unwrap())
            .status(),
        403
    );
    let audit = std::fs::read_to_string(issuer.server.root.path().join("sso-audit.log")).unwrap();
    assert_eq!(audit.matches("SSO_IDENTITY_LINKED").count(), 1);
    assert!(!audit.contains("amir@sawmills.ai"));
}
#[test]
fn concurrent_google_sign_ins_consume_only_one_migration_authorization() {
    let issuer = google_migration_server(google_identity());
    let first = issuer.challenge();
    let second = issuer.challenge();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let callbacks: Vec<_> = [&first, &second]
            .into_iter()
            .map(|challenge| {
                let issuer = &issuer;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    issuer
                        .browser(challenge["verificationUrl"].as_str().unwrap())
                        .status()
                })
            })
            .collect();
        for callback in callbacks {
            assert_eq!(callback.join().unwrap(), 200);
        }
    });
    let audit = std::fs::read_to_string(issuer.server.root.path().join("sso-audit.log")).unwrap();
    assert_eq!(audit.matches("SSO_IDENTITY_LINKED").count(), 1);
}
#[test]
fn google_migration_survives_restart_with_the_cutover_config_removed() {
    let mut issuer = google_migration_server(google_identity());
    issuer
        .server
        .import(&issuer.server.amir, "personal", "amir-login", "amir-seat");
    let token = enroll(&issuer);
    issuer.server.child.kill().unwrap();
    issuer.server.child.wait().unwrap();
    let path = issuer.server.root.path().join("sso.json");
    let mut config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("clerk_migration");
    store::atomic_write(&path, &serde_json::to_vec(&config).unwrap()).unwrap();
    EnrollmentServer::spawn_broker(&mut issuer.server);
    let new_token = enroll(&issuer);
    for machine in [&token, &new_token, &issuer.server.amir] {
        assert_eq!(issuer.server.accounts(machine)[0]["alias"], "personal");
    }
    let audit = std::fs::read_to_string(issuer.server.root.path().join("sso-audit.log")).unwrap();
    assert_eq!(audit.matches("SSO_IDENTITY_LINKED").count(), 1);
}
#[test]
fn google_migration_refuses_the_original_subject_after_issuer_rollback() {
    let mut old_identity = company_identity();
    old_identity["email"] = json!("rollback@sawmills.ai");
    let mut original = EnrollmentServer::start(old_identity);
    let old_token = enroll(&original);
    let me: Value = original
        .server
        .http
        .get(format!("{}/v1/me", original.server.url))
        .bearer_auth(&old_token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    let path = original.server.root.path().join("sso.json");
    let old_config: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut new_identity = google_identity();
    new_identity["email"] = json!("rollback@sawmills.ai");
    let google = EnrollmentServer::with_sso(
        new_identity,
        json!({
            "allowed_hosted_domains": ["sawmills.ai"]
        }),
    );
    let google_config: Value =
        serde_json::from_slice(&std::fs::read(google.server.root.path().join("sso.json")).unwrap())
            .unwrap();
    original.server.stop();
    let mut cutover = old_config.clone();
    cutover["issuer"] = google_config["issuer"].clone();
    cutover["allowed_hosted_domains"] = json!(["sawmills.ai"]);
    cutover["clerk_migration"] = json!({
        "users": [{"user_id": me["id"], "email": "rollback@sawmills.ai"}]
    });
    store::atomic_write(&path, &serde_json::to_vec(&cutover).unwrap()).unwrap();
    EnrollmentServer::spawn_broker(&mut original.server);
    let linked_token = enroll(&original);
    let linked: Value = original
        .server
        .http
        .get(format!("{}/v1/me", original.server.url))
        .bearer_auth(&linked_token)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(linked["id"], me["id"]);

    original.server.stop();
    // Restore the actual original issuer and subject, without hosted-domain policy
    // or migration authorization: refusal must come from the consumed-source guard.
    store::atomic_write(&path, &serde_json::to_vec(&old_config).unwrap()).unwrap();
    EnrollmentServer::spawn_broker(&mut original.server);
    let challenge = original.challenge();
    let response = original.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().unwrap()["error"],
        "identity_link_refused"
    );
}
#[test]
fn google_migration_refuses_unverified_or_mismatched_company_email() {
    for (email, verified) in [("amir@sawmills.ai", false), ("alex@sawmills.ai", true)] {
        let mut identity = google_identity();
        identity["email"] = json!(email);
        identity["verified"] = json!(verified);
        let issuer = google_migration_server(identity);
        let challenge = issuer.challenge();
        assert_eq!(
            issuer
                .browser(challenge["verificationUrl"].as_str().unwrap())
                .status(),
            403
        );
    }
}
#[test]
fn google_migration_refuses_ambiguous_disabled_or_unapproved_legacy_users() {
    for mode in [
        "duplicate",
        "disabled",
        "unapproved",
        "wrong-user-id",
        "mismatched-legacy-email",
    ] {
        let mut issuer = google_migration_server(google_identity());
        issuer.server.stop();
        let state = issuer.server.root.path().join("state");
        let mut users: Value =
            serde_json::from_slice(&std::fs::read(state.join("users.json")).unwrap()).unwrap();
        match mode {
            "duplicate" => users[1]["email"] = json!("amir@sawmills.ai"),
            "disabled" => users[0]["enabled"] = json!(false),
            "mismatched-legacy-email" => users[0]["email"] = json!("someone-else@sawmills.ai"),
            _ => {
                let path = issuer.server.root.path().join("sso.json");
                let mut config: Value =
                    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
                if mode == "wrong-user-id" {
                    config["clerk_migration"]["users"][0]["user_id"] = json!("f".repeat(64));
                } else {
                    config.as_object_mut().unwrap().remove("clerk_migration");
                }
                store::atomic_write(&path, &serde_json::to_vec(&config).unwrap()).unwrap();
            }
        }
        store::atomic_write(
            &state.join("users.json"),
            &serde_json::to_vec(&users).unwrap(),
        )
        .unwrap();
        EnrollmentServer::spawn_broker(&mut issuer.server);
        let challenge = issuer.challenge();
        assert_eq!(
            issuer
                .browser(challenge["verificationUrl"].as_str().unwrap())
                .status(),
            403,
            "{mode}"
        );
    }
}
#[test]
fn when_the_oidc_nonce_is_wrong_then_sign_in_is_rejected() {
    let mut identity = company_identity();
    identity["nonce"] = json!("wrong-nonce");
    let issuer = EnrollmentServer::start(identity);
    let challenge = issuer.challenge();
    let response = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(response.status(), 401);
}
#[test]
fn when_the_oidc_audience_is_wrong_then_sign_in_is_rejected() {
    let mut identity = company_identity();
    identity["aud"] = json!("another-app");
    let issuer = EnrollmentServer::start(identity);
    let challenge = issuer.challenge();
    let response = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(response.status(), 401);
}
#[test]
fn when_the_email_is_unverified_then_company_access_is_rejected() {
    let mut identity = company_identity();
    identity["verified"] = json!(false);
    let issuer = EnrollmentServer::start(identity);
    let challenge = issuer.challenge();
    let response = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(response.status(), 403);
}
#[test]
fn when_the_email_is_outside_the_company_then_access_is_rejected() {
    let issuer = EnrollmentServer::start(json!({"sub":"external","email":"external@example.com"}));
    let challenge = issuer.challenge();
    let response = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    assert_eq!(response.status(), 403);
}
#[test]
fn when_a_user_replays_the_approval_then_the_server_refuses_a_second_device() {
    let issuer = EnrollmentServer::start(company_identity());
    let challenge = issuer.challenge();
    let page = issuer
        .browser(challenge["verificationUrl"].as_str().unwrap())
        .text()
        .unwrap();
    issuer.approve(&page);
    let replay = issuer.approve(&page);
    assert_eq!(replay.status(), 400);
}
#[test]
fn when_connect_is_run_then_the_machine_stores_only_its_own_device_credential() {
    let issuer = EnrollmentServer::start(company_identity());
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args([
            "connect",
            "--server",
            &issuer.server.url,
            "--no-browser",
            "--name",
            "Amir MacBook",
        ])
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    stdout.read_line(&mut line).unwrap();
    let url = line
        .trim()
        .strip_prefix("Sign in with company SSO: ")
        .unwrap();
    let html = issuer.browser(url).text().unwrap();
    issuer.approve(&html);
    let output = child.wait_with_output().unwrap();
    let connection =
        std::fs::read_to_string(home.path().join(".codexctl/central/.server.json")).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!connection.contains("refresh_token"));
    assert!(connection.contains("user_id"));
}

#[test]
fn when_import_verification_fails_then_it_cannot_reserve_someone_elses_account() {
    for restart in [false, true] {
        let mut server = Server::start();
        store::atomic_write(&server.root.path().join("mode"), b"error").unwrap();
        let failed = server.import(&server.alex, "claimed", "same-login", "same-seat");
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        if restart {
            server.stop();
            server.restart();
        }
        let legitimate = server.import(&server.amir, "personal", "same-login", "same-seat");
        assert_eq!(failed.status(), 503);
        assert_eq!(legitimate.status(), 200);
    }
}
#[test]
fn when_a_saved_import_failed_to_start_then_retry_reconciles_it() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"error").unwrap();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let response = retry_import(&server);
    assert_eq!(response.status(), 200);
    assert_eq!(server.accounts(&server.amir)[0]["accountId"], "amir-seat");
}

#[test]
fn marked_billing_failure_keeps_valid_plain_tokens_and_requires_live_billing_evidence() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"billing-error-marked").unwrap();
    let response = server.token(&server.amir, "personal", None);
    assert_eq!(response.status(), 503);
    assert_eq!(
        response.json::<Value>().unwrap()["error"],
        "owner_unavailable"
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], true);
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn marked_billing_retry_requires_the_billing_probe_before_recovery() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expired(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"billing-error-marked").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"120000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if server
            .token_without_billing(&server.amir, "personal")
            .status()
            == 200
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background billing probe did not recover the owner"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn failed_import_billing_probe_keeps_retry_fenced_without_billing() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"billing-error-marked").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
}

#[test]
fn account_id_validation_cannot_reopen_a_failed_import() {
    let mut server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"billing-error-marked").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .token_with_account(&server.amir, "personal", "wrong-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"billing-error-marked").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
    server.stop();
    server.restart();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
}

#[test]
fn repeated_account_id_mismatches_do_not_spend_recovery_budget() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    for _ in 0..4 {
        assert_eq!(
            server
                .token_with_account(&server.amir, "personal", "wrong-seat")
                .status(),
            409
        );
    }
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if server.token(&server.amir, "personal", None).status() == 200 {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap(),
        2
    );
}

#[test]
fn an_unhealthy_rpc_is_replaced_after_a_protocol_failure() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = server.token(&server.amir, "personal", None).status();
        if status == 200 {
            break;
        }
        assert_eq!(status, 503, "unexpected recovery response");
        assert!(
            std::time::Instant::now() < deadline,
            "replacement RPC did not recover before the deadline"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap()
            >= 2
    );
}

#[test]
fn transient_billing_failure_restarts_rpc_and_serves_a_later_token() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy-once").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status = server.token(&server.amir, "personal", None).status();
        if status == 200 {
            break;
        }
        assert_eq!(status, 503);
        assert!(
            std::time::Instant::now() < deadline,
            "background recovery timed out"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap()
            >= 2
    );
}

#[test]
fn a_future_rotation_timestamp_does_not_suppress_machine_refresh() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", initial["revision"].as_str())
        .json()
        .unwrap();
    // A backward wall-clock step must not extend the forced-refresh guard.
    store::atomic_write(&server.root.path().join("retry-clock"), b"50000").unwrap();
    let next: Value = server
        .token(&server.amir, "personal", rotated["revision"].as_str())
        .json()
        .unwrap();
    assert_ne!(next["revision"], rotated["revision"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "3"
    );
}

#[test]
fn recent_rotation_guard_survives_refresh_owner_restart() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let first: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", first["revision"].as_str())
        .json()
        .unwrap();
    server.stop();
    server.restart();
    let recent: Value = server
        .token(&server.amir, "personal", rotated["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(recent["accessToken"], rotated["accessToken"]);
    assert_eq!(recent["revision"], rotated["revision"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}

#[test]
fn served_recent_reuses_billing_evidence_without_a_live_limits_read() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.advance_rotation_clock();
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let counter = server.root.path().join("limits-count");
    store::atomic_write(&counter, b"0").unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", before["revision"].as_str())
        .json()
        .unwrap();
    assert_ne!(rotated["revision"], before["revision"]);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "1");
    // A repeated request must survive a provider failure it need not contact.
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    let response = server.token(&server.amir, "personal", rotated["revision"].as_str());
    assert_eq!(response.status(), 200);
    let recent: Value = response.json().unwrap();
    assert_eq!(recent["revision"], rotated["revision"]);
    assert_eq!(recent["accessToken"], rotated["accessToken"]);
    assert_eq!(recent["billingClass"], rotated["billingClass"]);
    assert_eq!(recent["chatgptPlanType"], rotated["chatgptPlanType"]);
    assert_eq!(recent["statuslineUsage"]["five_hour_used_percent"], 0.0);
    assert_eq!(
        recent["statuslineUsage"]["five_hour_resets_at"],
        4102444800_u64
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "1");
}

#[test]
fn served_recent_limits_expire_without_extending_the_observation_time() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.advance_rotation_clock();
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let counter = server.root.path().join("limits-count");
    store::atomic_write(&counter, b"0").unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", before["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(rotated["billingClass"], "rate_limited");
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    // The provider starts failing, but fresh evidence for this revision is reused.
    std::thread::sleep(Duration::from_secs(5));
    let recent: Value = server
        .token(&server.amir, "personal", rotated["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(recent["billingClass"], "rate_limited");
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "1");
    assert!(recent["statuslineUsage"]["age_seconds"].as_u64().unwrap() >= 5);
    // Reuse must not move the observation time forward. Now it is over 30 s old.
    std::thread::sleep(Duration::from_secs(26));
    let updated = server.token(&server.amir, "personal", rotated["revision"].as_str());
    assert_eq!(updated.status(), 503);
    assert_eq!(
        updated.json::<Value>().unwrap()["error"],
        "owner_unavailable"
    );
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "3");
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}

#[test]
fn served_recent_discards_billing_evidence_if_routing_rotates_the_revision() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.advance_rotation_clock();
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let counter = server.root.path().join("limits-count");
    store::atomic_write(&counter, b"0").unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", before["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(rotated["chatgptPlanType"], "pro");
    store::atomic_write(
        &server.root.path().join("mode"),
        b"routing-billing-change-once",
    )
    .unwrap();
    let recent = server.token(&server.amir, "personal", rotated["revision"].as_str());
    assert_eq!(recent.status(), 200);
    let recent: Value = recent.json().unwrap();
    assert_ne!(recent["revision"], rotated["revision"]);
    assert_eq!(recent["chatgptPlanType"], "business");
    assert_eq!(recent["nativeRoutingSupported"], true);
    assert_eq!(std::fs::read_to_string(&counter).unwrap(), "2");
}

#[test]
fn flat_credentials_share_recent_rotations_including_refresh_only_changes() {
    for mode in ["", "refresh-only"] {
        let mut server = Server::start();
        let flat = auth_with_expiry(
            "amir-login",
            "amir-seat",
            chrono::Utc::now().timestamp() + 1800,
        )["tokens"]
            .clone();
        let imported = server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","auth":flat}))
            .send()
            .unwrap();
        assert_eq!(imported.status(), 200, "{}", imported.text().unwrap());
        server.advance_rotation_clock();
        let first: Value = server.token(&server.amir, "personal", None).json().unwrap();
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        let rotated: Value = server
            .token(&server.amir, "personal", first["revision"].as_str())
            .json()
            .unwrap();
        assert_ne!(rotated["revision"], first["revision"], "mode={mode}");
        if mode == "refresh-only" {
            assert_eq!(rotated["accessToken"], first["accessToken"]);
        } else {
            assert_ne!(rotated["accessToken"], first["accessToken"]);
        }
        let recent: Value = server
            .token(&server.amir, "personal", rotated["revision"].as_str())
            .json()
            .unwrap();
        assert_eq!(recent["revision"], rotated["revision"], "mode={mode}");
        assert_eq!(recent["accessToken"], rotated["accessToken"]);
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "2"
        );
        server.stop();
        server.restart();
        let restored: Value = server
            .token(&server.amir, "personal", rotated["revision"].as_str())
            .json()
            .unwrap();
        assert_eq!(restored["revision"], rotated["revision"], "mode={mode}");
        server.advance_rotation_clock();
        let next: Value = server
            .token(&server.amir, "personal", restored["revision"].as_str())
            .json()
            .unwrap();
        assert_ne!(next["revision"], restored["revision"], "mode={mode}");
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "3"
        );
    }
}

#[test]
fn unknown_expiry_forces_keep_the_rotation_guard_and_report_exp_unknown() {
    for expiry in [None, Some(json!("untrusted-expiry"))] {
        let server = Server::start();
        let mut claims = json!({"sub":"amir-login","iat":2000000000_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"amir-seat","chatgpt_plan_type":"pro"}});
        if let Some(expiry) = expiry {
            claims["exp"] = expiry;
        }
        let imported = json!({"tokens":{"access_token":format!("header.{}.", URL_SAFE_NO_PAD.encode(claims.to_string())),"refresh_token":"synthetic-refresh","account_id":"amir-seat"}});
        assert_eq!(
            server
                .import_auth(&server.amir, "personal", imported)
                .status(),
            200
        );
        server.advance_rotation_clock();
        let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
        let rotated: Value = server
            .token(&server.amir, "personal", initial["revision"].as_str())
            .json()
            .unwrap();
        assert_ne!(rotated["revision"], initial["revision"]);
        let recent: Value = server
            .token(&server.amir, "personal", rotated["revision"].as_str())
            .json()
            .unwrap();
        assert_eq!(recent["revision"], rotated["revision"]);
        assert_eq!(recent["accessToken"], rotated["accessToken"]);
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "2"
        );
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        for outcome in ["refreshed", "served_recent"] {
            assert!(
                metrics.contains(&format!(
                    "codexctl_central_forced_refresh_total{{outcome=\"{outcome}\"}} 1\n"
                )),
                "{metrics}"
            );
        }
        let stderr = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
        let decisions: Vec<Value> = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .filter(|entry| entry["operation"] == "forced_refresh")
            .collect();
        assert_eq!(decisions.len(), 2, "{stderr}");
        for (entry, outcome, age) in [
            (&decisions[0], "refreshed", 61),
            (&decisions[1], "served_recent", 0),
        ] {
            assert_eq!(entry["reason"], "exp_unknown");
            assert_eq!(entry["outcome"], outcome);
            assert_eq!(entry["last_rotation_age_s"], age);
        }
        for secret in [
            server.amir.as_str(),
            "untrusted-expiry",
            initial["accessToken"].as_str().unwrap(),
            rotated["accessToken"].as_str().unwrap(),
            "synthetic-refresh",
            "synthetic-rotated-refresh",
        ] {
            assert!(!stderr.contains(secret), "secret in stderr");
            assert!(!metrics.contains(secret), "secret in metrics");
        }
    }
}

#[test]
fn forced_request_rotates_a_near_expiry_token_once_and_retries_share_it() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", initial["revision"].as_str())
        .json()
        .unwrap();
    assert_ne!(rotated["revision"], initial["revision"]);
    assert_ne!(rotated["accessToken"], initial["accessToken"]);
    for revision in [&initial["revision"], &rotated["revision"]] {
        let recent: Value = server
            .token(&server.amir, "personal", revision.as_str())
            .json()
            .unwrap();
        assert_eq!(recent["revision"], rotated["revision"]);
        assert_eq!(recent["accessToken"], rotated["accessToken"]);
    }
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_forced_refresh_total{outcome=\"refreshed\"} 1\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("codexctl_central_forced_refresh_total{outcome=\"served_recent\"} 1\n"),
        "{metrics}"
    );
}

#[test]
fn forced_request_serves_a_valid_token_without_rotating_or_reading_live_limits() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("limits-count"), b"0").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let rotations = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    let limits = std::fs::read_to_string(server.root.path().join("limits-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    // Move beyond the existing 60 s guard so it cannot conceal a forced rotation.
    server.advance_rotation_clock();
    for _ in 0..3 {
        let response = server.token(&server.amir, "personal", initial["revision"].as_str());
        assert_eq!(response.status(), 200);
        let recent: Value = response.json().unwrap();
        assert_eq!(recent["revision"], initial["revision"]);
        assert_eq!(recent["accessToken"], initial["accessToken"]);
        assert_eq!(recent["billingClass"], initial["billingClass"]);
        assert_eq!(recent["statuslineUsage"]["five_hour_used_percent"], 0.0);
        server.advance_rotation_clock();
    }
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        rotations
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("limits-count")).unwrap(),
        limits
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_forced_refresh_total{outcome=\"served_recent\"} 3\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("codexctl_central_forced_refresh_total{outcome=\"refreshed\"} 0\n"),
        "{metrics}"
    );
    let stderr = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
    let decisions: Vec<Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["operation"] == "forced_refresh")
        .collect();
    assert_eq!(decisions.len(), 3, "{stderr}");
    for entry in decisions {
        assert_eq!(entry["outcome"], "served_recent");
        assert_eq!(entry["reason"], "token_valid");
        assert_eq!(entry["account"], "personal");
        assert_eq!(entry["device"], "amir-laptop");
    }
    for secret in [
        server.amir.as_str(),
        initial["accessToken"].as_str().unwrap(),
        "synthetic-refresh",
        "synthetic-rotated-refresh",
    ] {
        assert!(!stderr.contains(secret), "secret in stderr");
        assert!(!metrics.contains(secret), "secret in metrics");
    }
}

#[test]
fn matching_forced_requests_share_one_rotation_until_sixty_seconds_pass() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let first: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let rotated: Value = server
        .token(&server.amir, "personal", first["revision"].as_str())
        .json()
        .unwrap();
    assert_ne!(rotated["revision"], first["revision"]);
    let recent: Value = server
        .token(&server.amir, "personal", rotated["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(recent["revision"], rotated["revision"]);
    assert_eq!(recent["accessToken"], rotated["accessToken"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
    // A stale revision still gets the current token without rotating.
    let stale: Value = server
        .token(&server.amir, "personal", first["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(stale["revision"], rotated["revision"]);
    store::atomic_write(&server.root.path().join("retry-clock"), b"121000").unwrap();
    let next: Value = server
        .token(&server.amir, "personal", recent["revision"].as_str())
        .json()
        .unwrap();
    assert_ne!(next["revision"], recent["revision"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "3"
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_forced_refresh_total{outcome=\"refreshed\"} 2\n"),
        "{metrics}"
    );
    assert!(
        metrics.contains("codexctl_central_forced_refresh_total{outcome=\"served_recent\"} 1\n"),
        "{metrics}"
    );
    let stderr = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
    let decisions: Vec<Value> = stderr
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|entry| entry["operation"] == "forced_refresh")
        .collect();
    assert_eq!(decisions.len(), 3, "{stderr}");
    for (entry, outcome, age) in [
        (&decisions[0], "refreshed", 60),
        (&decisions[1], "served_recent", 0),
        (&decisions[2], "refreshed", 61),
    ] {
        assert_eq!(entry["outcome"], outcome);
        assert_eq!(entry["account"], "personal");
        assert_eq!(
            entry["account_key"],
            "6ba9ac331db132b647376ae248690786b6e5958513de3490b10422fad3e7344a"
        );
        assert_eq!(entry["device"], "amir-laptop");
        assert_eq!(entry["reason"], "previous_revision_current");
        assert_eq!(entry["last_rotation_age_s"], age);
        assert_eq!(entry.as_object().unwrap().len(), 7);
    }
    for secret in [
        server.amir.as_str(),
        first["accessToken"].as_str().unwrap(),
        rotated["accessToken"].as_str().unwrap(),
        next["accessToken"].as_str().unwrap(),
        "synthetic-refresh",
        "synthetic-rotated-refresh",
        "auth.json",
    ] {
        assert!(!stderr.contains(secret), "secret in stderr");
        assert!(!metrics.contains(secret), "secret in metrics");
    }
}

#[test]
fn on_demand_refresh_owner_backoff_doubles_caps_and_resets_after_success() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import_expired(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let launches = || {
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap()
    };
    for (index, due) in [5_000u64, 15_000, 35_000, 75_000, 135_000]
        .into_iter()
        .enumerate()
    {
        store::atomic_write(
            &server.root.path().join("retry-clock"),
            (due - 1).to_string().as_bytes(),
        )
        .unwrap();
        assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
        assert_eq!(launches(), index as u32 + 1);
        store::atomic_write(
            &server.root.path().join("retry-clock"),
            due.to_string().as_bytes(),
        )
        .unwrap();
        assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
        assert_eq!(launches(), index as u32 + 2);
    }
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"194999").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(launches(), 6);
    store::atomic_write(&server.root.path().join("retry-clock"), b"195000").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"200000").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(metrics.contains("codexctl_central_owner_recovery_failed_total{account=\"personal\",account_key=\"6ba9ac331db1\"} 5\n"), "{metrics}");
    for (result, count) in [("recovered", 2), ("failed", 5), ("backoff", 6)] {
        assert!(
            metrics.contains(&format!(
                "codexctl_central_owner_recovery_total{{result=\"{result}\"}} {count}\n"
            )),
            "{metrics}"
        );
    }
}

#[test]
fn recovery_failure_metrics_distinguish_company_users_with_the_same_alias() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    for (user, alias, login, seat) in [
        (&server.amir, "Personal", "amir-login", "amir-seat"),
        (&server.alex, "personal", "alex-login", "alex-seat"),
    ] {
        assert_eq!(
            server.import_expired(user, alias, login, seat).status(),
            200
        );
    }
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    for user in [&server.amir, &server.alex] {
        assert_eq!(server.token(user, "personal", None).status(), 503);
    }
    store::atomic_write(&server.root.path().join("retry-clock"), b"5000").unwrap();
    for user in [&server.amir, &server.alex] {
        assert_eq!(server.token(user, "personal", None).status(), 503);
    }
    store::atomic_write(&server.root.path().join("retry-clock"), b"15000").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    for (key, count) in [("6ba9ac331db1", 2), ("4d8cf7dd09fa", 1)] {
        assert!(metrics.contains(&format!("codexctl_central_owner_recovery_failed_total{{account=\"personal\",account_key=\"{key}\"}} {count}\n")), "{metrics}");
    }
    for private in [
        server.amir.as_str(),
        server.alex.as_str(),
        "amir-login",
        "alex-login",
        "synthetic-refresh",
        "synthetic billing read failure",
    ] {
        assert!(!metrics.contains(private), "{metrics}");
    }
}

#[test]
fn on_demand_recovery_never_relaunches_a_provider_rejected_refresh_owner() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"refresh-reused").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"600000").unwrap();
    let rejected = server.token(&server.amir, "personal", None);
    assert_eq!(rejected.status(), 503);
    assert!(rejected.headers().get("retry-after").is_none());
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("launch-count")).unwrap(),
        "1"
    );
}

#[test]
fn token_request_recovers_retryable_refresh_owner_with_background_recovery_off() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let blocked = server.token(&server.amir, "personal", None);
    assert_eq!(blocked.status(), 503);
    assert_eq!(blocked.headers().get("retry-after").unwrap(), "5");
    store::atomic_write(&server.root.path().join("retry-clock"), b"4999").unwrap();
    std::thread::sleep(Duration::from_millis(200));
    let blocked = server.token(&server.amir, "personal", None);
    assert_eq!(blocked.status(), 503);
    assert_eq!(blocked.headers().get("retry-after").unwrap(), "1");
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
    store::atomic_write(&server.root.path().join("retry-clock"), b"5000").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn token_request_recovers_unclassified_completed_usage_failure_without_restart() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    let server_pid = server.child.id();
    assert_eq!(
        server
            .import(&server.amir, "p3", "amir-login", "amir-seat")
            .status(),
        200
    );
    // Reproduce the reported shape: a committed grant, two successful usage
    // reads, then an unmarked native failure on the third read without stderr.
    store::atomic_write(&server.root.path().join("limits-count"), b"0").unwrap();
    let before: Value = server.token(&server.amir, "p3", None).json().unwrap();
    assert_eq!(server.token(&server.amir, "p3", None).status(), 200);
    let rotations_before = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    assert_eq!(server.token(&server.amir, "p3", None).status(), 503);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("limits-count")).unwrap(),
        "4"
    );
    let stderr = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
    assert!(
        stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .any(|line| {
                line["operation"] == "owner_refresh"
                    && line["stage"] == "provider"
                    && line["reason"] == "unclassified"
                    && line["account"] == "p3"
                    && line["failure_class"] == "native_error"
                    && line["rpc_code"] == -32000
                    && line["has_data_retryable"] == false
            }),
        "{stderr}"
    );
    assert!(!stderr.contains("Failed to refresh token"), "{stderr}");
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let recovered = server.token(&server.amir, "p3", None);
    assert_eq!(recovered.status(), 200);
    let recovered: Value = recovered.json().unwrap();
    assert_eq!(recovered["revision"], before["revision"]);
    assert_eq!(recovered["accessToken"], before["accessToken"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        rotations_before
    );
    assert_eq!(server.child.id(), server_pid);
    assert!(server.child.try_wait().unwrap().is_none());
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_owner_recovery_total{result=\"recovered\"} 0\n"),
        "{metrics}"
    );
    assert!(owner_refresh_failures(&metrics).is_empty(), "{metrics}");
    for outcome in ["refreshed", "served_recent"] {
        assert!(
            metrics.contains(&format!(
                "codexctl_central_forced_refresh_total{{outcome=\"{outcome}\"}} 0\n"
            )),
            "{metrics}"
        );
    }
}

#[test]
fn unclassified_owner_logs_distinguish_eof_and_native_errors_without_payloads() {
    for (mode, failure_class, code, has_retryable) in [
        ("billing-error-private", "native_error", json!(-32000), true),
        ("billing-eof", "eof", Value::Null, false),
        ("rpc-unhealthy", "invalid_protocol", Value::Null, false),
    ] {
        let mut server = Server::start();
        server.stop();
        let binary =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        (server.child, server.url) =
            Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        assert_eq!(
            server.token(&server.amir, "personal", None).status(),
            503,
            "{mode}"
        );
        let stderr = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
        let log = stderr
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| line["operation"] == "owner_refresh" && line["reason"] == "unclassified")
            .unwrap_or_else(|| panic!("missing owner log: {stderr}"));
        assert_eq!(log["failure_class"], failure_class, "{stderr}");
        assert_eq!(log["rpc_code"], code, "{stderr}");
        assert_eq!(log["has_data_retryable"], has_retryable, "{stderr}");
        for private_text in [
            "synthetic-private-message",
            "synthetic-private-key",
            "synthetic-private-value",
        ] {
            assert!(!stderr.contains(private_text), "{stderr}");
        }
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        store::atomic_write(&server.root.path().join("retry-clock"), b"5000").unwrap();
        let recovered = server.token(&server.amir, "personal", None);
        assert_eq!(recovered.status(), 200, "{mode}");
        assert_eq!(
            recovered.json::<Value>().unwrap()["billingClass"],
            "rate_limited",
            "{mode}: recovery needs live billing evidence"
        );
    }
}

#[test]
fn owner_native_internal_error_retries_without_a_503_or_child_restart() {
    for mode in ["owner-internal-once", "owner-stderr-once"] {
        let mut server = Server::start();
        server.stop();
        let binary =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        (server.child, server.url) =
            Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
        let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        let response = server.token_without_billing(&server.amir, "personal");
        assert_eq!(
            response.status(),
            200,
            "completed internal error must retry without fencing"
        );
        let after: Value = response.json().unwrap();
        assert_eq!(after["accessToken"], before["accessToken"]);
        assert!(server.root.path().join("native-error-sent").exists());
        assert_eq!(
            std::fs::read(server.root.path().join("launch-count")).unwrap(),
            launches
        );
        assert_eq!(
            server
                .token_without_billing(&server.amir, "personal")
                .status(),
            200
        );
        let log = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
        assert!(!log.contains("synthetic-private-native-error-payload"));
        assert!(!log.contains("synthetic-private-native-data"));
        let native = log
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line).ok())
            .find(|line| line["operation"] == "owner_refresh" && line["rpc_code"] == -32603)
            .expect("bounded native-error diagnostic");
        assert_eq!(native["native_reason"], "upstream_5xx");
        assert_eq!(native["http_status"], 503);
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert!(
            metrics.lines().any(|line| line
                .starts_with("codexctl_central_owner_refresh_native_errors_total{")
                && line.contains("account=\"personal\"")
                && line.contains("reason=\"upstream_5xx\"")
                && line.ends_with(" 1")),
            "{metrics}"
        );
    }
}

#[test]
fn owner_native_repeated_errors_keep_valid_plain_tokens_but_refuse_billing() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let before: Value = server
        .token_without_billing(&server.amir, "personal")
        .json()
        .unwrap();
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-internal-always").unwrap();
    for _ in 0..2 {
        let response = server.token_without_billing(&server.amir, "personal");
        assert_eq!(
            response.status(),
            200,
            "valid token must remain available after bounded retry fails"
        );
        let after: Value = response.json().unwrap();
        assert_eq!(after["accessToken"], before["accessToken"]);
        assert_eq!(after["nativeRoutingSupported"], true);
    }
    let refused = server.token(&server.amir, "personal", None);
    assert_eq!(
        refused.status(),
        503,
        "live billing evidence must not be guessed"
    );
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
}

#[test]
fn owner_native_billing_recovers_after_repeated_completed_errors() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-internal-always").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let recovered = server.token(&server.amir, "personal", None);
    assert_eq!(
        recovered.status(),
        200,
        "billing must recover before token expiry"
    );
    let after: Value = recovered.json().unwrap();
    assert_eq!(after["accessToken"], before["accessToken"]);
    assert_eq!(after["billingClass"], "rate_limited");
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
}

#[test]
fn owner_native_retry_preserves_late_permanent_rejection_evidence() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("native-read-count"), b"0").unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-late-rejection").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503,
        "late permanent rejection must forbid retry and cached delivery"
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("native-read-count")).unwrap(),
        "1",
        "do not send another native read on a rejected grant"
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.lines().any(|line| line
            .starts_with("codexctl_central_owner_refresh_failed_total{")
            && line.contains("reason=\"refresh_token_reused\"")
            && line.ends_with(" 1")),
        "{metrics}"
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
}

#[test]
fn owner_native_recovery_probe_does_not_count_cached_delivery_as_recovered() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"owner-internal-dead").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"owner-internal-always").unwrap();
    let _ = server.token_without_billing(&server.amir, "personal");
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_owner_recovery_total{result=\"recovered\"} 0\n"),
        "failed native probe must not count as recovered"
    );
}

#[test]
fn owner_native_completed_error_from_a_dead_child_recovers_before_the_token_expires() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"owner-internal-dead").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let recovered = server.token(&server.amir, "personal", None);
    assert_eq!(
        recovered.status(),
        200,
        "confirmed exit must remain eligible for recovery"
    );
    assert_eq!(
        recovered.json::<Value>().unwrap()["billingClass"],
        "rate_limited"
    );
}

#[test]
fn owner_native_healthy_concurrent_reads_wait_without_an_admission_503() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"owner-native-hold").unwrap();
    let waiters = || {
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        metrics
            .lines()
            .find_map(|line| {
                line.strip_prefix("codexctl_central_owner_request_waiters ")?
                    .parse::<u64>()
                    .ok()
            })
            .expect("owner request waiter gauge")
    };
    std::thread::scope(|scope| {
        let first = scope.spawn(|| server.token_without_billing(&server.amir, "personal"));
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !server.root.path().join("native-started").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let second = scope.spawn(|| server.token_without_billing(&server.amir, "personal"));
        let admitted_until = std::time::Instant::now() + Duration::from_secs(2);
        while waiters() != 1 {
            assert!(
                std::time::Instant::now() < admitted_until,
                "healthy caller must enter owner queue"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        store::atomic_write(&server.root.path().join("native-release"), b"release").unwrap();
        assert_eq!(first.join().unwrap().status(), 200);
        assert_eq!(second.join().unwrap().status(), 200);
        assert_eq!(
            waiters(),
            0,
            "successful lock acquisition clears the waiter gauge"
        );
    });
}

#[test]
fn owner_native_error_after_rotation_does_not_force_the_retry_to_rotate_again() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    server.advance_rotation_clock();
    let rotations: u64 = std::fs::read_to_string(server.root.path().join("count"))
        .unwrap()
        .parse()
        .unwrap();
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-rotate-error-once").unwrap();
    let response = server.token(&server.amir, "personal", before["revision"].as_str());
    assert_eq!(response.status(), 200);
    let after: Value = response.json().unwrap();
    assert_ne!(after["accessToken"], before["accessToken"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count"))
            .unwrap()
            .parse::<u64>()
            .unwrap(),
        rotations + 1
    );
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
}

#[test]
fn owner_native_failed_retry_with_expired_token_requires_recovery() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import_auth(
                &server.amir,
                "personal",
                auth_with_expiry(
                    "amir-login",
                    "amir-seat",
                    chrono::Utc::now().timestamp() + 2
                )
            )
            .status(),
        200
    );
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        200
    );
    std::thread::sleep(Duration::from_secs(2));
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-internal-always").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503
    );
    let response = server.token_without_billing(&server.amir, "personal");
    assert_eq!(response.status(), 503);
    assert_eq!(response.headers().get("retry-after").unwrap(), "5");
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
}

#[test]
fn owner_native_hang_answers_promptly_and_settles_late_rotation_before_restart() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let before: Value = server
        .token_without_billing(&server.amir, "personal")
        .json()
        .unwrap();
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-native-hold").unwrap();
    let http = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(14))
        .build()
        .unwrap();
    let started = std::time::Instant::now();
    let response = http
        .post(format!("{}/v1/token", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":"personal","billing":false}))
        .send();
    assert!(
        response.is_ok(),
        "native hang must return before the client deadline: {response:?}"
    );
    let response = response.unwrap();
    assert!(started.elapsed() < Duration::from_secs(13));
    assert!(matches!(response.status().as_u16(), 200 | 503));
    if response.status() == 200 {
        assert_eq!(
            response.json::<Value>().unwrap()["accessToken"],
            before["accessToken"]
        );
    }
    let started = std::time::Instant::now();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "billing must not wait behind settlement"
    );
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("native-release"), b"release").unwrap();
    for _ in 0..100 {
        let response = server.token_without_billing(&server.amir, "personal");
        if response.status() == 200 {
            let after: Value = response.json().unwrap();
            assert_ne!(
                after["accessToken"], before["accessToken"],
                "late rotation must be preserved"
            );
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!(
        "owner did not recover after the outstanding call settled: {}",
        std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap()
    );
}

#[test]
fn owner_native_cached_auth_status_obeys_the_native_deadline() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"cached-status-hold").unwrap();
    let result = server
        .http
        .post(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":"personal","auth":auth("amir-login", "amir-seat")}))
        .timeout(Duration::from_secs(13))
        .send();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("native-release"), b"release").unwrap();
    assert_eq!(
        result
            .expect("cached-auth status must answer before the client deadline")
            .status(),
        503
    );
    assert!(server.root.path().join("cached-status-started").exists());
}

#[test]
fn owner_native_hung_child_recovers_billing_in_file_mode() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(
        &server.root.path().join("mode"),
        b"owner-native-hung-journal",
    )
    .unwrap();
    let result = server
        .http
        .post(format!("{}/v1/token", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":"personal","billing":true}))
        .timeout(Duration::from_secs(14))
        .send()
        .unwrap();
    assert_eq!(result.status(), 503);
    let pid: i32 = std::fs::read_to_string(server.root.path().join("native-pid"))
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(unsafe { libc::kill(pid, 0) }, 0);
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(40);
    loop {
        let response = server.token(&server.amir, "personal", None);
        if response.status() == 200 {
            let after: Value = response.json().unwrap();
            assert_ne!(after["accessToken"], before["accessToken"]);
            assert_eq!(after["billingClass"], "rate_limited");
            assert_eq!(unsafe { libc::kill(pid, 0) }, -1, "reap before relaunch");
            assert_eq!(
                std::io::Error::last_os_error().raw_os_error(),
                Some(libc::ESRCH)
            );
            let metrics = server
                .http
                .get(format!("{}/metrics", server.url))
                .bearer_auth("synthetic-monitoring-credential-only")
                .send()
                .unwrap()
                .text()
                .unwrap();
            assert!(metrics.contains("codexctl_central_owner_settlement_killed_total{account=\"personal\",account_key=\"6ba9ac331db1\"} 1\n"), "{metrics}");
            break;
        }
        assert_eq!(response.status(), 503);
        if std::time::Instant::now() >= until {
            store::atomic_write(&server.root.path().join("native-release"), b"release").unwrap();
            panic!("file-mode billing stayed unavailable after bounded settlement");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn owner_native_settlement_resumes_a_canceled_protocol_reply_before_publishing_rotation() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let before: Value = server
        .token_without_billing(&server.amir, "personal")
        .json()
        .unwrap();
    let launches = std::fs::read(server.root.path().join("launch-count")).unwrap();
    store::atomic_write(
        &server.root.path().join("mode"),
        b"owner-callback-write-hold",
    )
    .unwrap();
    let response = server
        .http
        .post(format!("{}/v1/token", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":"personal","billing":false}))
        .timeout(Duration::from_secs(14))
        .send()
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(
        std::fs::read(server.root.path().join("launch-count")).unwrap(),
        launches,
        "keep the original owner while its reply is unfinished"
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("native-release"), b"release").unwrap();
    let until = std::time::Instant::now() + Duration::from_secs(6);
    while !server.root.path().join("callback-reply-complete").exists() {
        assert!(
            std::time::Instant::now() < until,
            "settlement lost the partial JSON reply"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    for _ in 0..100 {
        let response = server.token(&server.amir, "personal", None);
        if response.status() == 200 {
            let after: Value = response.json().unwrap();
            assert_ne!(
                after["accessToken"], before["accessToken"],
                "retain the late rotation"
            );
            assert_eq!(after["billingClass"], "rate_limited");
            return;
        }
        assert_eq!(response.status(), 503);
        std::thread::sleep(Duration::from_millis(100));
    }
    panic!("billing did not resume after the complete reply and journal publication");
}

#[test]
fn unclassified_account_and_routing_reads_resume_without_a_cooldown() {
    for mode in ["unmarked-account-read-error", "unmarked-routing-read-error"] {
        let mut server = Server::start();
        server.stop();
        let binary =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
        (server.child, server.url) =
            Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
        let server_pid = server.child.id();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        assert_eq!(
            server.token(&server.amir, "personal", None).status(),
            if mode == "unmarked-routing-read-error" {
                200
            } else {
                503
            },
            "{mode}"
        );
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        let blocked = server.token(&server.amir, "personal", None);
        assert_eq!(blocked.status(), 200, "{mode}");
        assert!(blocked.headers().get("retry-after").is_none());
        store::atomic_write(&server.root.path().join("retry-clock"), b"5000").unwrap();
        assert_eq!(
            server.token(&server.amir, "personal", None).status(),
            200,
            "{mode}"
        );
        assert_eq!(server.child.id(), server_pid);
        assert!(server.child.try_wait().unwrap().is_none());
        let stderr = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
        assert!(
            !stderr.contains("synthetic-private-native-error-payload"),
            "{stderr}"
        );
    }
}

#[test]
fn provider_rejection_overrides_a_native_retry_marker() {
    let mut server = Server::start();
    server.stop();
    let binary = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    (server.child, server.url) =
        Server::spawn_binary_with_recovery(&server.root, &binary, &[], None);
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"refresh-reused-marked").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"600000").unwrap();
    let rejected = server.token(&server.amir, "personal", None);
    assert_eq!(rejected.status(), 503);
    assert!(rejected.headers().get("retry-after").is_none());
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("launch-count")).unwrap(),
        "1"
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(
        owner_refresh_failures(&metrics),
        vec![("personal".to_owned(), "refresh_token_reused".to_owned(), 1)]
    );
}

#[test]
fn background_recovery_recreates_an_unhealthy_owner() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    // Expose the fixture's truncate/write gap while the recovery observer polls.
    store::atomic_write(&server.root.path().join("counter-write-delay"), b"0.2").unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let relaunch_deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !std::fs::read_to_string(server.root.path().join("launch-count"))
        .unwrap()
        .parse::<u32>()
        .is_ok_and(|count| count >= 2)
    {
        assert!(
            std::time::Instant::now() < relaunch_deadline,
            "background task must relaunch before a token request"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_file(server.root.path().join("counter-write-delay")).unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        if server.token(&server.amir, "personal", None).status() == 200 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background recovery timed out"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap()
            >= 2
    );
}

#[test]
fn persistent_billing_failure_is_bounded_and_unavailable_during_cooldown() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let launches = || {
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap()
    };
    let wait_for_launches = |expected| {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        loop {
            let observed = launches();
            if observed == expected {
                return;
            }
            assert!(
                observed < expected,
                "background recovery reached {observed} launches before the {expected} ms retry clock"
            );
            assert!(
                std::time::Instant::now() < deadline,
                "background recovery did not reach {expected} launches"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    wait_for_launches(2);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("retry-clock"), b"300000").unwrap();
    wait_for_launches(3);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("retry-clock"), b"900000").unwrap();
    wait_for_launches(4);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("retry-clock"), b"900001").unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(launches(), 4);
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
    // Exhausting automatic recovery must still leave an explicit import able
    // to repair the owner.
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let repaired = server.import(&server.amir, "personal", "amir-login", "amir-seat");
    let repaired_status = repaired.status();
    let repaired_body = repaired.text().unwrap();
    assert_eq!(repaired_status, 200, "repair response: {repaired_body}");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn an_explicit_billing_rejection_is_permanent_without_respawn() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"billing-permanent-error").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("launch-count")).unwrap(),
        "1"
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
}

#[test]
fn an_ended_session_is_counted_once_as_a_rejected_refresh_grant() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    store::atomic_write(&server.root.path().join("native-read-count"), b"0").unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"owner-session-ended").unwrap();
    assert_eq!(
        server
            .token_without_billing(&server.amir, "personal")
            .status(),
        503,
        "a revoked refresh grant must not deliver a cached valid access token"
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("native-read-count")).unwrap(),
        "1",
        "permanent rejection must not retry the native read"
    );
    for _ in 0..2 {
        assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    }
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(
        owner_refresh_failures(&metrics),
        vec![(
            "personal".to_owned(),
            "refresh_token_invalidated".to_owned(),
            1
        )],
        "unavailable reads after the rejected attempt must not double count: {metrics}"
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
    let logs = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
    let failures: Vec<Value> = logs
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .filter(|line: &Value| line["operation"] == "owner_refresh")
        .collect();
    assert_eq!(failures.len(), 1, "{failures:?}");
    assert_eq!(failures[0]["reason"], "refresh_token_invalidated");
}

#[test]
fn structured_refresh_rejections_keep_the_provider_reason_family_bounded() {
    for (mode, reason) in [
        ("owner-refresh-reused", "refresh_token_reused"),
        ("owner-refresh-expired", "refresh_token_expired"),
        ("owner-refresh-revoked", "refresh_token_invalidated"),
        ("owner-refresh-mismatch", "account_mismatch"),
        ("owner-refresh-invalid-grant", "other"),
        ("owner-session-ended-message", "refresh_token_invalidated"),
    ] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        store::atomic_write(&server.root.path().join("native-read-count"), b"0").unwrap();
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        assert_eq!(
            server.token(&server.amir, "personal", None).status(),
            503,
            "{mode}"
        );
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert_eq!(
            owner_refresh_failures(&metrics),
            vec![("personal".to_owned(), reason.to_owned(), 1)],
            "{mode}: {metrics}"
        );
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("native-read-count")).unwrap(),
            "1",
            "{mode}"
        );
        let logs = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
        assert!(
            !logs.contains("TokenErrorDetail"),
            "raw provider detail must not be logged: {logs}"
        );
        assert!(!logs.contains("Synthetic revoked grant."), "{logs}");
    }
}

#[test]
fn structured_transient_or_unknown_refresh_errors_do_not_revoke_a_valid_grant() {
    for mode in [
        "owner-refresh-transient-code",
        "owner-refresh-unknown-code",
        "owner-session-ended-bad-request",
    ] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
        store::atomic_write(&server.root.path().join("native-read-count"), b"0").unwrap();
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        assert_eq!(
            server
                .token_without_billing(&server.amir, "personal")
                .status(),
            200,
            "{mode}"
        );
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert!(
            owner_refresh_failures(&metrics).is_empty(),
            "{mode}: {metrics}"
        );
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("native-read-count")).unwrap(),
            "2",
            "{mode}"
        );
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        assert_eq!(
            server.token(&server.amir, "personal", None).status(),
            200,
            "{mode}"
        );
    }
}

#[test]
fn a_rejected_refresh_grant_is_counted_per_account_with_its_reason() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"refresh-reused").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(
        owner_refresh_failures(&metrics),
        vec![("personal".to_owned(), "refresh_token_reused".to_owned(), 1)],
        "{metrics}"
    );
}

#[test]
fn a_rejected_forced_refresh_is_counted_too() {
    let server = Server::start();
    server.import_expiring(&server.amir, "personal", "amir-login", "amir-seat");
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    store::atomic_write(
        &server.root.path().join("mode"),
        b"forced-refresh-invalid-grant",
    )
    .unwrap();
    assert_eq!(
        server
            .token(&server.amir, "personal", initial["revision"].as_str())
            .status(),
        503
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(
        owner_refresh_failures(&metrics),
        // Codex logs the same unknown message for 400 invalid_grant.
        vec![("personal".to_owned(), "other".to_owned(), 1)],
        "{metrics}"
    );
}

#[test]
fn a_rejected_refresh_on_the_routing_read_is_counted_too() {
    let server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    store::atomic_write(&server.root.path().join("mode"), b"routing-read-reused").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(
        owner_refresh_failures(&metrics),
        vec![("personal".to_owned(), "refresh_token_reused".to_owned(), 1)],
        "{metrics}"
    );
}

#[test]
fn a_rejected_refresh_at_owner_start_is_counted() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"startup-refresh-expired").unwrap();
    let imported = server.import(&server.amir, "personal", "amir-login", "amir-seat");
    assert_ne!(imported.status(), 200);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert_eq!(
        owner_refresh_failures(&metrics),
        vec![("personal".to_owned(), "refresh_token_expired".to_owned(), 1)],
        "{metrics}"
    );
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

#[test]
fn retryable_owner_cannot_lift_a_relogin_fence() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let id = "d".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
}

#[test]
fn retry_snapshot_identity_failure_stays_fenced_after_journal_repair() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let journal = account.join("runtime/auth.json");
    let saved = std::fs::read(&journal).unwrap();
    store::atomic_write(
        &journal,
        &serde_json::to_vec(&auth("different-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    std::thread::sleep(Duration::from_millis(100));
    store::atomic_write(&journal, &saved).unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"120000").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
}

#[test]
fn failed_respawn_is_retried_with_a_real_launch_attempt() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(
        &server.root.path().join("mode"),
        b"respawn-launch-fail-once",
    )
    .unwrap();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("retry-clock"), b"60000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let launches = loop {
        let launches = std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap();
        if launches >= 2 {
            break launches;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "background retry did not launch"
        );
        std::thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(launches, 2);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(&server.root.path().join("retry-clock"), b"360000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let recovered = server.token(&server.amir, "personal", None);
        if recovered.status() == 200 {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        std::fs::read_to_string(server.root.path().join("launch-count"))
            .unwrap()
            .parse::<u32>()
            .unwrap()
            >= 3
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(metrics.contains("codexctl_central_owner_recovery_failed_total{account=\"personal\",account_key=\"6ba9ac331db1\"} 1\n"), "{metrics}");
}

fn retry_import(server: &Server) -> reqwest::blocking::Response {
    retry_import_for(server, &server.amir, "personal", "amir-login", "amir-seat")
}
#[test]
fn when_a_crash_leaves_a_newer_journal_then_restart_recovers_it() {
    let mut server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    let state = server.root.path().join("state/accounts");
    let account = std::fs::read_dir(state)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let old = std::fs::read(account.join("vault.enc")).unwrap();
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let refreshed: Value = server
        .token(&server.amir, "personal", initial["revision"].as_str())
        .json()
        .unwrap();
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    store::atomic_write(&account.join("vault.enc"), &old).unwrap();
    restart_after_crash(&mut server);
    let after: Value = server.token(&server.amir, "personal", None).json().unwrap();
    assert_eq!(after["revision"], refreshed["revision"]);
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
#[test]
fn when_another_users_refresh_is_blocked_then_your_account_catalog_still_responds() {
    let server = Server::start();
    server.import_expiring(&server.amir, "personal", "amir-login", "amir-seat");
    server.import_expiring(&server.alex, "personal", "alex-login", "alex-seat");
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.alex, "personal", None).json().unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    let response = std::thread::scope(|scope| {
        let refresh =
            scope.spawn(|| server.token(&server.alex, "personal", initial["revision"].as_str()));
        wait_for_refresh(&server);
        let response = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(1))
            .no_proxy()
            .build()
            .unwrap()
            .get(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .send();
        store::atomic_write(&server.root.path().join("release"), b"released").unwrap();
        refresh.join().unwrap();
        response
    });
    assert_eq!(
        response.unwrap().json::<Value>().unwrap()[0]["accountId"],
        "amir-seat"
    );
}
fn wait_for_refresh(server: &Server) {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.root.path().join("refresh-started").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn metrics_scrapes_need_no_bearer_and_grant_no_account_access() {
    for configured in [true, false] {
        let server = Server::start_with_metrics_token(configured);
        for bearer in [
            None,
            Some("invalid"),
            Some("synthetic-monitoring-credential-only"),
        ] {
            let mut request = server.http.get(format!("{}/metrics", server.url));
            if let Some(bearer) = bearer {
                request = request.bearer_auth(bearer);
            }
            let response = request.send().unwrap();
            assert_eq!(response.status(), 200, "configured={configured}");
            assert_eq!(
                response.headers()["content-type"],
                "text/plain; version=0.0.4; charset=utf-8"
            );
            assert!(
                response
                    .text()
                    .unwrap()
                    .contains("codexctl_central_ownership_unresolved")
            );
            for (method, path) in [
                (reqwest::Method::GET, "/v1/accounts"),
                (reqwest::Method::POST, "/v1/token"),
            ] {
                let mut request = server.http.request(method, format!("{}{path}", server.url));
                if let Some(bearer) = bearer {
                    request = request.bearer_auth(bearer);
                }
                assert_eq!(
                    request
                        .json(&json!({"alias":"unused"}))
                        .send()
                        .unwrap()
                        .status(),
                    401
                );
            }
        }
        assert_eq!(
            server
                .http
                .get(format!("{}/v1/accounts", server.url))
                .bearer_auth(&server.amir)
                .send()
                .unwrap()
                .status(),
            200
        );
    }
}

#[test]
fn metrics_scrapes_preserve_api_rejection_counts_without_creating_auth_failures() {
    let server = Server::start();
    let metrics = "synthetic-monitoring-credential-only";
    assert_eq!(
        server
            .http
            .get(format!("{}/v1/accounts", server.url))
            .bearer_auth(metrics)
            .send()
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .header("content-type", "application/json")
            .body("{")
            .send()
            .unwrap()
            .status(),
        400
    );
    let response = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth(metrics)
        .send()
        .unwrap();
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        "text/plain; version=0.0.4; charset=utf-8"
    );
    let output = response.text().unwrap();
    assert!(output.contains("reason=\"unauthorized\"} 1\n"), "{output}");
    assert!(
        output.contains("reason=\"invalid_request\"} 1\n"),
        "{output}"
    );
    assert_eq!(
        server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth(&server.amir)
            .send()
            .unwrap()
            .status(),
        200
    );
    let output = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth(metrics)
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        !output.contains("reason=\"metrics_unauthorized\"}"),
        "{output}"
    );
}

#[test]
fn relay_capacity_events_require_valid_labels_and_are_exported() {
    let server = Server::start();
    let valid = json!({
        "kind": "overloaded",
        "model": "gpt-6.1-sol",
        "account_class": "included",
        "outcome": "exhausted"
    });
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/relay/capacity-events", server.url))
            .bearer_auth(&server.amir)
            .json(&valid)
            .send()
            .unwrap()
            .status(),
        204
    );
    let unknown_model = json!({
        "kind": "overloaded",
        "model": "gpt-future-private",
        "account_class": "included",
        "outcome": "exhausted"
    });
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/relay/capacity-events", server.url))
            .bearer_auth(&server.amir)
            .json(&unknown_model)
            .send()
            .unwrap()
            .status(),
        204
    );
    let invalid = server
        .http
        .post(format!("{}/v1/relay/capacity-events", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({
            "kind": "other",
            "model": "gpt-6.1-sol",
            "account_class": "included",
            "outcome": "exhausted"
        }))
        .send()
        .unwrap();
    assert_eq!(invalid.status(), 400);
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/relay/capacity-events", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({
                "kind": "overloaded",
                "model": "gpt-6.1-sol",
                "account_class": "included",
                "outcome": "exhausted",
                "request_id": "must-not-be-accepted"
            }))
            .send()
            .unwrap()
            .status(),
        400
    );
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/relay/capacity-events", server.url))
            .json(&valid)
            .send()
            .unwrap()
            .status(),
        401
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains(
            "codexctl_central_relay_capacity_events_total{account_class=\"included\",kind=\"overloaded\",model=\"gpt-6.1-sol\",outcome=\"exhausted\"} 1"
        ),
        "{metrics}"
    );
    assert!(
        metrics.contains(
            "codexctl_central_relay_capacity_events_total{account_class=\"included\",kind=\"overloaded\",model=\"other\",outcome=\"exhausted\"} 1"
        ),
        "{metrics}"
    );
    assert!(
        metrics
            .contains("codexctl_central_relay_events_rejected_total{reason=\"invalid_label\"} 2"),
        "{metrics}"
    );
}

#[test]
fn terminal_lane_stop_reports_are_authenticated_bounded_and_counted_once() {
    let server = Server::start();
    let endpoint = format!("{}/v1/relay/capacity-events", server.url);
    let payload = json!({"lane_stop":"capacity"});
    assert_eq!(
        server
            .http
            .post(&endpoint)
            .json(&payload)
            .send()
            .unwrap()
            .status(),
        401
    );
    for reason in [
        "capacity",
        "rate_limited",
        "login_required",
        "token_refused",
    ] {
        assert_eq!(
            server
                .http
                .post(&endpoint)
                .bearer_auth(&server.amir)
                .json(&json!({"lane_stop":reason}))
                .send()
                .unwrap()
                .status(),
            204
        );
    }
    for bad in [
        json!({"lane_stop":"private-alias"}),
        json!({"lane_stop":"capacity","credential":"synthetic-secret"}),
    ] {
        assert_eq!(
            server
                .http
                .post(&endpoint)
                .bearer_auth(&server.amir)
                .json(&bad)
                .send()
                .unwrap()
                .status(),
            400
        );
    }
    for outcome in ["advised", "recovered", "exhausted"] {
        assert_eq!(server.http.post(&endpoint).bearer_auth(&server.amir)
            .json(&json!({"kind":"overloaded","model":"gpt-6.1-sol","account_class":"included","outcome":outcome}))
            .send().unwrap().status(), 204);
    }
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .send()
        .unwrap()
        .text()
        .unwrap();
    for reason in [
        "capacity",
        "rate_limited",
        "login_required",
        "token_refused",
    ] {
        assert!(
            metrics.contains(&format!(
                "codexctl_central_lane_stops_total{{reason=\"{reason}\"}} 1\n"
            )),
            "{metrics}"
        );
    }
    assert!(!metrics.contains("private-alias") && !metrics.contains("req-secret"));
}

#[test]
fn terminal_lane_stop_log_contains_safe_request_context() {
    let server = Server::start();
    let endpoint = format!("{}/v1/relay/capacity-events", server.url);
    let report = json!({
        "lane_stop": "rate_limited", "http_status": 429,
        "error_code": "rate_limit_exceeded", "account_alias": "synthetic-seat",
        "route": "/backend-api/codex/responses", "request_id": "req-synthetic-stop"
    });
    assert_eq!(
        server
            .http
            .post(&endpoint)
            .json(&report)
            .send()
            .unwrap()
            .status(),
        401
    );
    assert_eq!(
        server
            .http
            .post(&endpoint)
            .bearer_auth(&server.amir)
            .json(&report)
            .send()
            .unwrap()
            .status(),
        204
    );
    let logs = std::fs::read_to_string(server.root.path().join("server.stderr")).unwrap();
    let stops: Vec<Value> = logs
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["outcome"] == "lane_stop")
        .collect();
    assert_eq!(
        stops.len(),
        1,
        "one accepted stop, no unauthenticated log: {logs}"
    );
    assert_eq!(stops[0]["level"], "WARN");
    assert_eq!(stops[0]["reason"], "rate_limited");
    for key in [
        "http_status",
        "error_code",
        "account_alias",
        "route",
        "request_id",
    ] {
        assert_eq!(stops[0][key], report[key], "{key}: {logs}");
    }
    assert!(
        !logs.contains(&server.amir),
        "never log the reporter credential"
    );
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(metrics.contains("codexctl_central_lane_stops_total{reason=\"rate_limited\"} 1\n"));
    assert!(!metrics.contains("synthetic-seat") && !metrics.contains("req-synthetic-stop"));
}

#[test]
fn billed_selection_receipts_count_only_accepted_bounded_paths() {
    let server = Server::start();
    let metrics = || {
        server
            .http
            .get(format!("{}/metrics", server.url))
            .send()
            .unwrap()
            .text()
            .unwrap()
    };
    for path in ["auto", "explicit"] {
        assert!(metrics().contains(&format!(
            "codexctl_central_billed_selections_total{{path=\"{path}\"}} 0\n"
        )));
    }
    let endpoint = format!("{}/v1/relay/capacity-events", server.url);
    let report = json!({"billed_selection":"explicit"});
    assert_eq!(
        server
            .http
            .post(&endpoint)
            .json(&report)
            .send()
            .unwrap()
            .status(),
        401
    );
    for bad in [
        json!({"billed_selection":"alias-private"}),
        json!({"billed_selection":"auto","account":"must-not-be-a-label"}),
    ] {
        assert_eq!(
            server
                .http
                .post(&endpoint)
                .bearer_auth(&server.amir)
                .json(&bad)
                .send()
                .unwrap()
                .status(),
            400
        );
    }
    assert_eq!(
        server
            .http
            .post(&endpoint)
            .bearer_auth(&server.amir)
            .json(&report)
            .send()
            .unwrap()
            .status(),
        204
    );
    let output = metrics();
    assert!(
        output.contains("codexctl_central_billed_selections_total{path=\"explicit\"} 1\n"),
        "{output}"
    );
    assert!(
        output.contains("codexctl_central_billed_selections_total{path=\"auto\"} 0\n"),
        "{output}"
    );
    // Receipt ingestion must measure a broken client guard as well, so the
    // critical alert can see it. This does not select or authorize an account.
    assert_eq!(
        server
            .http
            .post(&endpoint)
            .bearer_auth(&server.amir)
            .json(&json!({"billed_selection":"auto"}))
            .send()
            .unwrap()
            .status(),
        204
    );
    assert!(metrics().contains("codexctl_central_billed_selections_total{path=\"auto\"} 1\n"));
}

#[test]
fn relay_capacity_event_authorizes_before_reading_a_large_body() {
    use std::io::Write;
    let server = Server::start();
    let authority = server.url.strip_prefix("http://").unwrap();
    let mut stream = std::net::TcpStream::connect(authority).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    // Wait for authorization before sending the body, as Expect requires.
    // Uploading it immediately can race the early rejection and reset the socket.
    stream.write_all(format!(
        "POST /v1/relay/capacity-events HTTP/1.1\r\nHost: {authority}\r\nContent-Type: application/json\r\nContent-Length: 1048577\r\nExpect: 100-continue\r\nConnection: close\r\n\r\n"
    ).as_bytes()).unwrap();
    let mut status = String::new();
    BufReader::new(stream).read_line(&mut status).unwrap();
    assert_eq!(status.split_whitespace().nth(1), Some("401"));
}

#[test]
fn relay_capacity_exhausted_series_exist_before_the_first_event() {
    let server = Server::start();
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    let exhausted: Vec<_> = metrics
        .lines()
        .filter(|line| {
            line.starts_with("codexctl_central_relay_capacity_events_total{")
                && line.contains("outcome=\"exhausted\"")
        })
        .collect();
    // GPT-6.2 Sol adds two event kinds across three account classes.
    assert_eq!(
        exhausted.len(),
        84,
        "all allowed exhausted series: {metrics}"
    );
    assert!(
        exhausted.iter().all(|line| line.ends_with(" 0")),
        "{metrics}"
    );
}

#[test]
fn relay_capacity_exhaustion_exports_event_time_for_a_first_scrape() {
    let server = Server::start();
    let response = server
        .http
        .post(format!("{}/v1/relay/capacity-events", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({
            "kind": "overloaded",
            "model": "gpt-6.1-sol",
            "account_class": "included",
            "outcome": "exhausted"
        }))
        .send()
        .unwrap();
    assert_eq!(response.status(), 204);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    let line = metrics
        .lines()
        .find(|line| {
            line.starts_with("codexctl_central_relay_capacity_event_timestamp_seconds{")
                && line.contains("kind=\"overloaded\"")
                && line.contains("model=\"gpt-6.1-sol\"")
                && line.contains("account_class=\"included\"")
                && line.contains("outcome=\"exhausted\"")
        })
        .expect("accepted exhaustion must export its event timestamp");
    let timestamp = line
        .rsplit_once(' ')
        .and_then(|(_, value)| value.parse::<i64>().ok())
        .expect("timestamp metric value");
    assert!(timestamp > 0, "{line}");
}

#[test]
fn relay_capacity_events_are_rate_limited_per_device() {
    let server = Server::start();
    let event = json!({
        "kind": "rate_429",
        "model": "gpt-6.1-sol",
        "account_class": "credit",
        "outcome": "advised"
    });
    let client = server.http.clone();
    let url = format!("{}/v1/relay/capacity-events", server.url);
    let token = server.amir.clone();
    let requests = std::thread::scope(|scope| {
        (0..40)
            .map(|_| {
                let client = client.clone();
                let url = url.clone();
                let token = token.clone();
                let event = event.clone();
                scope.spawn(move || {
                    client
                        .post(url)
                        .bearer_auth(token)
                        .json(&event)
                        .send()
                        .unwrap()
                        .status()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|request| request.join().unwrap())
            .collect::<Vec<_>>()
    });
    let limited = requests.into_iter().filter(|status| *status == 429).count();
    assert!(limited > 0, "the device bucket must eventually return 429");
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_relay_events_rejected_total{reason=\"rate_limited\"}"),
        "{metrics}"
    );
}

fn account_directory(server: &Server, user: &str, alias: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    server.root.path().join("state/accounts").join(format!(
        "{:x}",
        Sha256::digest(format!("{user}\0{}", alias.to_lowercase()).as_bytes())
    ))
}
#[test]
fn when_an_import_has_an_uncertain_reply_then_its_owner_finishes_before_shutdown() {
    let mut server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"late-error").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    let runtime = account_directory(&server, "amir", "personal").join("runtime");
    let process: Value =
        serde_json::from_slice(&std::fs::read(runtime.join("pid")).unwrap()).unwrap();
    assert_eq!(
        unsafe { libc::kill(process["pid"].as_u64().unwrap() as i32, 0) },
        0
    );
    server.stop();
    let auth: Value =
        serde_json::from_slice(&std::fs::read(runtime.join("auth.json")).unwrap()).unwrap();
    assert_eq!(auth["tokens"]["refresh_token"], "synthetic-rotated-refresh");
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "1"
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(retry_import(&server).status(), 200);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}
#[test]
fn when_a_client_leaves_during_import_then_shutdown_waits_for_credential_persistence() {
    use std::io::Write;
    let mut server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    let body =
        serde_json::to_string(&json!({"alias":"personal","auth":auth("alex-login","alex-seat")}))
            .unwrap();
    let mut stream =
        std::net::TcpStream::connect(server.url.trim_start_matches("http://")).unwrap();
    write!(stream, "POST /v1/accounts HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}", server.alex, body.len(), body).unwrap();
    stream.flush().unwrap();
    wait_for_refresh(&server);
    stream.shutdown(std::net::Shutdown::Both).unwrap();
    drop(stream);
    let release = server.root.path().join("release");
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            server.stop();
            tx.send(()).unwrap();
        });
        assert!(matches!(
            rx.recv_timeout(Duration::from_millis(100)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));
        store::atomic_write(&release, b"released").unwrap();
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    });
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "1"
    );
    server.restart();
    assert_eq!(server.accounts(&server.alex)[0]["available"], true);
}
#[test]
fn when_an_account_journal_is_corrupt_then_other_users_can_still_get_tokens_after_restart() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    server.stop();
    let runtime = account_directory(&server, "amir", "personal").join("runtime/auth.json");
    store::atomic_write(
        &runtime,
        &serde_json::to_vec(&auth("wrong-login", "wrong-seat")).unwrap(),
    )
    .unwrap();
    store::ensure_private_dir(&server.root.path().join("state/accounts/unfinished-import"))
        .unwrap();
    server.restart();
    assert_eq!(server.accounts(&server.amir)[0]["available"], false);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.token(&server.alex, "personal", None).status(), 200);
    let output = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        output.contains("reason=\"recovery_failed\"} 2\n"),
        "{output}"
    );
    assert_eq!(
        std::fs::read(runtime).unwrap(),
        serde_json::to_vec(&auth("wrong-login", "wrong-seat")).unwrap()
    );
}

#[test]
fn when_an_uncertain_import_matches_another_request_then_the_first_owner_settles_before_conflict() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"late-error").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(
        server
            .import(&server.amir, "personal", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "1"
    );
    assert_eq!(server.accounts(&server.alex)[0]["available"], false);
}

#[test]
fn when_pending_recovery_fails_then_overlapping_import_preserves_evidence_and_refuses() {
    let mut server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"error").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    server.stop();
    let runtime = account_directory(&server, "alex", "pending").join("runtime/auth.json");
    store::atomic_write(&runtime, b"{invalid").unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    server.restart();
    assert_eq!(
        server
            .import(&server.amir, "personal", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(std::fs::read(&runtime).unwrap(), b"{invalid");
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "0"
    );
    assert_eq!(server.accounts(&server.amir)["error"], "recovery_failed");
}

#[cfg(unix)]
#[test]
fn when_the_owner_executable_is_fixed_then_the_import_retries_after_restart() {
    let mut server = Server::start();
    server.stop();
    let executable = server.root.path().join("missing-codex");
    let (child, url) = Server::spawn_binary(&server.root, &executable);
    server.child = child;
    server.url = url;
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "0"
    );
    server.stop();
    std::os::unix::fs::symlink(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py"),
        &executable,
    )
    .unwrap();
    let (child, url) = Server::spawn_binary(&server.root, &executable);
    server.child = child;
    server.url = url;
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "1"
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], true);
}

#[test]
fn when_an_import_crashes_after_rotation_then_other_aliases_cannot_replay_the_input() {
    let mut server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"late-error").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while std::fs::read_to_string(server.root.path().join("count")).unwrap() != "1" {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    let account = account_directory(&server, "alex", "pending");
    let pid: Value =
        serde_json::from_slice(&std::fs::read(account.join("runtime/pid")).unwrap()).unwrap();
    // Stop this fixture before its broker, so Linux parent-death cleanup cannot free
    // and reuse its PID before the explicit test cleanup signal.
    unsafe { libc::kill(pid["pid"].as_i64().unwrap() as i32, libc::SIGTERM) };
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    std::thread::sleep(Duration::from_millis(100));
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    restart_after_crash(&mut server);
    assert_eq!(
        server
            .import(&server.amir, "personal", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "1"
    );
    assert!(server.accounts(&server.amir).as_array().unwrap().is_empty());
    assert_eq!(
        retry_import_for(&server, &server.alex, "pending", "same-login", "same-seat").status(),
        200
    );
    let latest: Value = server.token(&server.alex, "pending", None).json().unwrap();
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(
                latest["accessToken"]
                    .as_str()
                    .unwrap()
                    .split('.')
                    .nth(1)
                    .unwrap(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(claims["generation"], 2);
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

#[test]
fn retryable_owner_reimport_stays_reserved_without_identity_conflict() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "Personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"rpc-unhealthy").unwrap();
    assert_eq!(server.token(&server.amir, "Personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        503
    );
    assert_eq!(server.token(&server.amir, "Personal", None).status(), 503);
    assert_eq!(
        server
            .import(&server.amir, "another", "amir-login", "amir-seat")
            .status(),
        409
    );
}
#[test]
fn when_a_vault_is_unreadable_then_new_imports_are_fenced_but_healthy_accounts_work() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    server.stop();
    let account = account_directory(&server, "amir", "personal");
    let journal = std::fs::read(account.join("runtime/auth.json")).unwrap();
    store::atomic_write(&account.join("vault.enc"), b"corrupt vault").unwrap();
    server.restart();
    assert_eq!(
        server
            .import(&server.amir, "another", "amir-login", "amir-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read(account.join("runtime/auth.json")).unwrap(),
        journal
    );
    assert_eq!(server.token(&server.alex, "personal", None).status(), 200);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let missing_catalog = server
        .http
        .get(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.amir)
        .send()
        .unwrap();
    assert_eq!(missing_catalog.status(), 503);
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains("codexctl_central_ownership_unresolved{reason=\"recovery_failed\"} 1\n")
    );
    assert!(
        metrics.contains("codexctl_central_failed_requests_total{reason=\"recovery_failed\"} 4\n")
    );
}

#[test]
fn when_unreadable_ownership_has_a_live_process_then_restart_waits_before_any_replacement() {
    let mut target = Server::start();
    assert_eq!(
        target
            .import(&target.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    target.stop();
    let mut source = Server::start();
    assert_eq!(
        source
            .import(&source.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    let original = account_directory(&source, "alex", "personal");
    let unresolved = target.root.path().join("state/accounts/unresolved");
    store::atomic_write(&unresolved.join("vault.enc"), b"corrupt vault").unwrap();
    for name in ["auth.json", "pid"] {
        store::atomic_write(
            &unresolved.join("runtime").join(name),
            &std::fs::read(original.join("runtime").join(name)).unwrap(),
        )
        .unwrap();
    }
    target.restart();
    assert_eq!(target.token(&target.alex, "personal", None).status(), 503);
    assert_eq!(
        std::fs::read_to_string(target.root.path().join("count")).unwrap(),
        "1"
    );
    source.stop();
    target.stop();
    target.restart();
    assert_eq!(target.token(&target.alex, "personal", None).status(), 503);
    // A dead process settles liveness, not the unreadable vault's overlapping
    // journal. Reconcile that retained entry before releasing replacement.
    target.stop();
    std::fs::remove_dir_all(&unresolved).unwrap();
    target.restart();
    assert_eq!(target.token(&target.alex, "personal", None).status(), 200);
}

#[test]
fn when_a_migration_is_partial_then_healthy_aliases_work_and_failed_aliases_stay_fenced() {
    let server = Server::start();
    let home = server.connected_home();
    for (alias, login, seat) in [
        ("alpha", "good-login", "good-seat"),
        ("beta", "bad-login", "bad-seat"),
    ] {
        let profile = home.path().join(".codexctl/profiles").join(alias);
        store::atomic_write(
            &profile.join("auth.json"),
            &serde_json::to_vec(&auth(login, seat)).unwrap(),
        )
        .unwrap();
        store::atomic_write(
            &profile.join("meta.json"),
            &serde_json::to_vec(&json!({"alias":alias,"saved_at":"2026-09-30"})).unwrap(),
        )
        .unwrap();
    }
    store::atomic_write(&server.root.path().join("mode"), b"partial-migration").unwrap();
    assert!(
        !server
            .cli(home.path(), &["migrate", "--all", "--exclusive-owner"])
            .status
            .success()
    );
    for args in [
        &["list"][..],
        &["status"][..],
        &["use", "alpha"][..],
        &["use"][..],
    ] {
        let result = server.cli(home.path(), args);
        assert!(
            result.status.success(),
            "{:?}: {}",
            args,
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert!(!server.cli(home.path(), &["use", "beta"]).status.success());
    let failed = home.path().join(".codexctl/profiles/beta");
    assert!(api_read_fails(&failed.join("auth.json")));
    let transfer: Value =
        serde_json::from_slice(&std::fs::read(failed.join(".central-transfer.json")).unwrap())
            .unwrap();
    assert_eq!(transfer["confirmed"], false);
    assert!(!home.path().join(".codexctl/central/beta.json").exists());
}

#[test]
fn when_local_credentials_use_another_alias_then_remote_activation_requires_handoff() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "remote", "amir-login", "amir-seat")
            .status(),
        200
    );
    for relative in [
        ".codex/auth.json",
        ".codexctl/profiles/old-alias/auth.json",
        ".codexctl/exec-homes/old-alias/auth.json",
        ".codexctl/login-homes/old-alias/session-interrupted/auth.json",
    ] {
        let home = server.connected_home();
        let holder = home.path().join(relative);
        store::atomic_write(
            &holder,
            &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
        )
        .unwrap();
        let result = server.cli(home.path(), &["use", "remote"]);
        assert!(
            !result.status.success(),
            "activation reused local holder {relative}"
        );
        assert!(holder.exists());
        assert!(
            !home
                .path()
                .join(".codexctl/central/.native-active.json")
                .exists()
        );
    }
}

#[test]
fn when_a_journal_changes_identity_then_imports_cannot_start_a_competing_owner() {
    for restart in [false, true] {
        let mut server = Server::start();
        store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
        assert_eq!(
            server
                .import(&server.alex, "pending", "same-login", "same-seat")
                .status(),
            503
        );
        if restart {
            unsafe { libc::kill(server.child.id() as i32, libc::SIGTERM) };
            assert!(!server.child.wait().unwrap().success());
            server.restart();
        }
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        assert_eq!(
            server
                .import(&server.amir, "personal", "different-login", "same-seat")
                .status(),
            503
        );
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "1"
        );
    }
}

#[test]
fn when_an_import_is_definitively_rejected_then_fresh_credentials_can_repair_its_alias() {
    for restart in [false, true] {
        let mut server = Server::start();
        let mut rejected = auth("amir-login", "amir-seat");
        rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
        let response = server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","auth":rejected}))
            .send()
            .unwrap();
        assert_eq!(response.status(), 503);
        if restart {
            server.stop();
            server.restart();
        }
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "1"
        );
    }
}

#[test]
fn when_a_conflicting_journal_names_an_existing_seat_then_restart_does_not_launch_it() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "different-login", "same-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    // The bad journal must survive shutdown as evidence. Its broker exits with an error.
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    unsafe { libc::kill(server.child.id() as i32, libc::SIGTERM) };
    assert!(!server.child.wait().unwrap().success());
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}

#[test]
fn when_rejected_import_repair_stops_between_journal_and_vault_then_retry_keeps_the_new_grant() {
    let mut server = Server::start();
    let mut rejected = auth("amir-login", "amir-seat");
    rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","auth":rejected}))
            .send()
            .unwrap()
            .status(),
        503
    );
    server.stop();
    // Simulate the durable first write of an explicitly permitted replacement.
    store::atomic_write(
        &account_directory(&server, "amir", "personal").join("runtime/auth.json"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    server.restart();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "1"
    );
}

#[test]
fn when_forgetting_and_selection_race_then_no_successful_forget_leaves_a_broken_provider() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    for _ in 0..12 {
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        std::thread::scope(|scope| {
            let select = scope.spawn(|| server.cli(home.path(), &["use", "personal"]));
            let forget = scope.spawn(|| server.cli(home.path(), &["disconnect", "--forget"]));
            let _ = select.join().unwrap();
            let forgotten = forget.join().unwrap();
            assert!(
                forgotten.status.success(),
                "{}",
                String::from_utf8_lossy(&forgotten.stderr)
            );
        });
        let config: toml_edit::DocumentMut =
            std::fs::read_to_string(home.path().join(".codex/config.toml"))
                .unwrap()
                .parse()
                .unwrap();
        assert_ne!(
            config
                .get("model_provider")
                .and_then(toml_edit::Item::as_str),
            Some("codexctl-central")
        );
        assert!(!home.path().join(".codexctl/central/.server.json").exists());
        assert!(
            !home
                .path()
                .join(".codexctl/central/.native-active.json")
                .exists()
        );
    }
}

#[test]
fn when_a_holder_has_no_subject_then_migration_refuses_before_upload() {
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    store::atomic_write(
        &paths.codex_auth_json(),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    codexctl::profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
    let claims = json!({"iat":2000000000,"exp":4102444800_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"amir-seat","chatgpt_user_id":"same-uid"}});
    let mut unknown = auth("amir-login", "amir-seat");
    unknown["tokens"]["access_token"] = json!(format!(
        "header.{}.",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    ));
    let holder = paths.exec_homes_dir().join("old-name/auth.json");
    store::atomic_write(&holder, &serde_json::to_vec(&unknown).unwrap()).unwrap();
    let result = server.cli(home.path(), &["migrate", "--all", "--exclusive-owner"]);
    assert!(!result.status.success());
    assert!(holder.exists());
    assert!(paths.codex_auth_json().exists());
    assert!(
        !paths
            .profiles_dir()
            .join("personal/.central-transfer.json")
            .exists()
    );
    assert!(server.accounts(&server.amir).as_array().unwrap().is_empty());
}

#[test]
fn when_account_read_fails_for_routing_then_the_candidate_stays_reserved() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "other", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "0"
    );
    assert_eq!(
        retry_import_for(&server, &server.alex, "pending", "same-login", "same-seat").status(),
        200
    );
}

#[test]
fn persisted_plaintext_registration_refuses_migration_before_retiring_credentials() {
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let source = serde_json::to_vec(&auth("local-login", "local-seat")).unwrap();
    store::atomic_write(&paths.codex_auth_json(), &source).unwrap();
    codexctl::profile::save_profile_to(&paths, "local", None, &paths.codex_auth_json()).unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["migrate", "--all", "--exclusive-owner"])
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env_remove("CODEXCTL_ALLOW_INSECURE_LOOPBACK")
        .output()
        .unwrap();

    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("HTTPS origin"));
    assert_eq!(std::fs::read(paths.codex_auth_json()).unwrap(), source);
    assert!(
        !paths
            .profiles_dir()
            .join("local/.central-transfer.json")
            .exists()
    );
    assert!(server.accounts(&server.amir).as_array().unwrap().is_empty());
}

#[test]
fn persisted_plaintext_registration_cannot_send_device_revocation() {
    let server = Server::start();
    let home = server.connected_home();
    let result = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["devices", "--revoke", "amir-laptop"])
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env_remove("CODEXCTL_ALLOW_INSECURE_LOOPBACK")
        .output()
        .unwrap();

    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("HTTPS origin"));
    assert!(
        server
            .http
            .get(format!("{}/v1/devices", server.url))
            .bearer_auth(&server.amir)
            .send()
            .unwrap()
            .status()
            .is_success()
    );
}

#[test]
fn managed_enrollment_preserves_offline_explicit_local_selection() {
    let mut server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let source = serde_json::to_vec(&auth("local-login", "local-seat")).unwrap();
    store::atomic_write(&paths.codex_auth_json(), &source).unwrap();
    codexctl::profile::save_profile_to(&paths, "local", None, &paths.codex_auth_json()).unwrap();
    assert_eq!(
        server
            .import(&server.amir, "remote", "remote-login", "remote-seat")
            .status(),
        200
    );
    assert!(server.cli(home.path(), &["use", "remote"]).status.success());
    unsafe {
        libc::kill(server.child.id() as i32, libc::SIGTERM);
    }
    server.child.wait().unwrap();

    let result = server.cli(home.path(), &["use", "local"]);

    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert_eq!(std::fs::read(paths.codex_auth_json()).unwrap(), source);
    assert_eq!(
        std::fs::read_to_string(paths.active_file()).unwrap().trim(),
        "local"
    );
    assert!(paths.codexctl_dir().join("central/.server.json").exists());
    assert!(
        !paths
            .codexctl_dir()
            .join("central/.native-active.json")
            .exists()
    );
    assert!(
        !std::fs::read_to_string(paths.codex_home().join("config.toml"))
            .unwrap()
            .contains("codexctl-central")
    );
    let identity = server.cli(home.path(), &["whoami"]);
    assert!(identity.status.success());
    assert!(String::from_utf8_lossy(&identity.stdout).starts_with("local ("));
}

#[test]
fn when_registration_is_forgotten_during_migration_then_completion_does_not_recreate_it() {
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    store::atomic_write(
        &paths.codex_auth_json(),
        &serde_json::to_vec(&auth("alex-login", "same-seat")).unwrap(),
    )
    .unwrap();
    codexctl::profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    let child = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args(["migrate", "--all", "--exclusive-owner"])
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_refresh(&server);
    assert!(
        server
            .cli(home.path(), &["disconnect", "--forget"])
            .status
            .success()
    );
    store::atomic_write(&server.root.path().join("release"), b"released").unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(!result.status.success());
    assert!(!home.path().join(".codexctl/central/personal.json").exists());
    let transfer: Value = serde_json::from_slice(
        &std::fs::read(paths.profiles_dir().join("personal/.central-transfer.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(transfer["confirmed"], true);
}

#[test]
fn native_credential_owners_run_inside_their_private_home() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("owner-cwd")).unwrap(),
        account_directory(&server, "amir", "personal")
            .join("runtime")
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
    );
}

#[test]
fn permanent_rejection_without_an_rpc_error_still_uses_native_auth_status_evidence() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"rejected-success").unwrap();
    let mut rejected = auth("same-login", "same-seat");
    rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.alex)
            .json(&json!({"alias":"pending","auth":rejected}))
            .send()
            .unwrap()
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "same-login", "same-seat")
            .status(),
        200
    );
}

#[test]
fn non_exportable_auth_metadata_cannot_prove_that_the_candidate_was_rejected() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"non-exportable").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "other", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "0"
    );
}

#[test]
fn refresh_only_rotation_changes_the_revision_and_is_not_replayed_for_another_client() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.advance_rotation_clock();
    let before: Value = server.token(&server.amir, "personal", None).json().unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"refresh-only").unwrap();
    let after: Value = server
        .token(&server.amir, "personal", before["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(after["accessToken"], before["accessToken"]);
    assert_ne!(after["revision"], before["revision"]);
    let second: Value = server
        .token(&server.amir, "personal", before["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(second["revision"], after["revision"]);
    // A matching revision is also held: refreshing only the grant is still
    // a credential rotation, even when the access token stays the same.
    let matching: Value = server
        .token(&server.amir, "personal", after["revision"].as_str())
        .json()
        .unwrap();
    assert_eq!(matching["revision"], after["revision"]);
    assert_eq!(matching["accessToken"], after["accessToken"]);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}

#[test]
fn relative_server_state_paths_still_load_the_private_owner_home() {
    let mut server = Server::start();
    server.stop();
    let mut child = Command::new(env!("CARGO_BIN_EXE_codexctl-central"))
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .current_dir(server.root.path())
        .args([
            "serve",
            "--state",
            "state",
            "--key-file",
            "key",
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
        .env("CENTRAL_TEST_KEY_FILE", server.root.path().join("key"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let ready: Value = serde_json::from_str(&line).unwrap();
    server.child = child;
    server.url = format!("http://{}", ready["listening"].as_str().unwrap());
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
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
#[test]
fn a_verified_alias_refuses_a_conflicting_uid_even_when_the_subject_matches() {
    let server = Server::start();
    let send = |value: Value| {
        server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","auth":value}))
            .send()
            .unwrap()
    };
    assert_eq!(
        send(auth_with_uid("same-login", "same-seat", "original-uid")).status(),
        200
    );
    assert_eq!(
        send(auth_with_uid("same-login", "same-seat", "conflicting-uid")).status(),
        409
    );
}
#[test]
fn a_legacy_migration_retry_keeps_the_uid_learned_by_the_server() {
    let server = Server::start();
    let original = auth_with_expiry(
        "same-login",
        "same-seat",
        chrono::Utc::now().timestamp() + 1800,
    );
    store::atomic_write(&server.root.path().join("mode"), b"gain-uid").unwrap();
    assert_eq!(
        server
            .import_auth(&server.amir, "personal", original.clone())
            .status(),
        200
    );
    server.advance_rotation_clock();
    let token: Value = server.token(&server.amir, "personal", None).json().unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    assert_eq!(
        server
            .token(&server.amir, "personal", token["revision"].as_str())
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    // This unmarked owner-read failure is now retryable. Recover the committed
    // journal after the background cooldown before retrying the legacy import.
    store::atomic_write(&server.root.path().join("retry-clock"), b"600000").unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while server.token(&server.amir, "personal", None).status() != 200 {
        assert!(
            std::time::Instant::now() < deadline,
            "owner did not recover"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        server
            .import_auth(&server.amir, "personal", original)
            .status(),
        200
    );
    let recovered: Value = server.token(&server.amir, "personal", None).json().unwrap();
    let token = recovered["accessToken"].as_str().unwrap();
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        claims["https://api.openai.com/auth"]["chatgpt_user_id"],
        "learned-uid"
    );
}

#[test]
fn unreadable_vault_journals_block_a_matching_loaded_owner_on_restart() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    server.stop();
    let unknown = account_directory(&server, "amir", "personal");
    let healthy = account_directory(&server, "alex", "personal");
    let journal = std::fs::read(healthy.join("runtime/auth.json")).unwrap();
    store::atomic_write(&unknown.join("runtime/auth.json"), &journal).unwrap();
    store::atomic_write(&unknown.join("vault.enc"), b"corrupt vault").unwrap();
    server.restart();
    assert_eq!(server.token(&server.alex, "personal", None).status(), 503);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
    assert_eq!(
        std::fs::read(unknown.join("runtime/auth.json")).unwrap(),
        journal
    );
}
#[test]
fn a_legacy_conflicting_journal_blocks_an_owner_with_a_known_uid_on_restart() {
    let mut server = Server::start();
    let send = |token: &str, alias: &str, value: Value| {
        server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(token)
            .json(&json!({"alias":alias,"auth":value}))
            .send()
            .unwrap()
    };
    assert_eq!(
        send(
            &server.amir,
            "personal",
            auth_with_uid("amir-login", "same-seat", "known-uid")
        )
        .status(),
        200
    );
    assert_eq!(
        send(&server.alex, "other", auth("other-login", "other-seat")).status(),
        200
    );
    server.stop();
    let journal = account_directory(&server, "alex", "other").join("runtime/auth.json");
    store::atomic_write(
        &journal,
        &serde_json::to_vec(&auth("amir-login", "same-seat")).unwrap(),
    )
    .unwrap();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}
#[test]
fn a_non_exportable_baseline_never_attempts_import_refresh() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"baseline-null").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "0"
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "other", "same-login", "same-seat")
            .status(),
        503
    );
}

#[test]
fn a_conflicting_candidate_quarantines_both_identities_without_fencing_other_users() {
    for restart in [false, true] {
        let mut server = Server::start();
        store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
        assert_eq!(
            server
                .import(&server.amir, "candidate", "same-login", "same-seat")
                .status(),
            503
        );
        let directory = account_directory(&server, "amir", "candidate");
        let retained = std::fs::read(directory.join("runtime/auth.json")).unwrap();
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        if restart {
            server.child.kill().unwrap();
            server.child.wait().unwrap();
            restart_after_crash(&mut server);
        }

        assert_eq!(
            server
                .import(&server.alex, "personal", "alex-login", "alex-seat")
                .status(),
            200
        );
        assert_eq!(
            server
                .import(&server.alex, "old-seat", "same-login", "same-seat")
                .status(),
            503
        );
        assert_eq!(
            server
                .import(&server.alex, "rotated-seat", "different-login", "same-seat")
                .status(),
            503
        );
        assert_eq!(
            std::fs::read(directory.join("runtime/auth.json")).unwrap(),
            retained
        );
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "2"
        );
    }
}

#[test]
fn a_settled_conflicting_candidate_with_nonzero_exit_does_not_fence_other_users() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"identity-nonzero").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "candidate", "same-login", "same-seat")
            .status(),
        503
    );
    let directory = account_directory(&server, "amir", "candidate");
    let retained = std::fs::read(directory.join("runtime/auth.json")).unwrap();
    assert_eq!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    for login in ["same-login", "different-login"] {
        assert_eq!(
            server
                .import(&server.alex, "reserved", login, "same-seat")
                .status(),
            503
        );
    }
    assert_eq!(
        std::fs::read(directory.join("runtime/auth.json")).unwrap(),
        retained
    );
}

#[test]
fn proactive_cached_login_rotation_is_reconciled_before_import_verification() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"cached-rotation").unwrap();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(server.accounts(&server.amir)[0]["available"], true);
    let directory = account_directory(&server, "amir", "personal");
    assert!(directory.join("vault.enc").exists());
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        "2"
    );
}

#[test]
fn proactive_cached_login_rejection_allows_a_fresh_same_account_grant() {
    for restart in [false, true] {
        let mut server = Server::start();
        store::atomic_write(&server.root.path().join("mode"), b"cached-rejection").unwrap();
        let mut rejected = auth("amir-login", "amir-seat");
        rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
        let response = server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","auth":rejected}))
            .send()
            .unwrap();
        assert_eq!(response.status(), 503);
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert!(
            !metrics.contains("codexctl_central_owner_refresh_native_errors_total{"),
            "a proven rejected login is not a native transport error"
        );
        if restart {
            server.stop();
            server.restart();
        }
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
    }
}

#[test]
fn constrained_or_unknown_workspace_routes_are_refused_before_native_activation() {
    for mode in [
        "routing-us",
        "routing-us_cr",
        "routing-regional",
        "routing-missing",
    ] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();

        let output = server.cli(home.path(), &["use", "personal"]);

        assert!(
            !output.status.success(),
            "unsupported routing must refuse activation: {mode}"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("workspace routing"));
        assert!(!home.path().join(".codex/config.toml").exists());
        assert!(
            !home
                .path()
                .join(".codexctl/central/.native-active.json")
                .exists()
        );
    }
}

#[test]
fn completed_routing_policy_errors_preserve_token_and_catalog_recovery() {
    for mode in [
        "routing-policy-missing",
        "routing-policy-override",
        "billing-routing-policy-missing",
        "billing-routing-policy-override",
    ] {
        for catalog in [false, true] {
            let server = Server::start();
            assert_eq!(
                server
                    .import(&server.amir, "personal", "amir-login", "amir-seat")
                    .status(),
                200
            );
            store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
            if catalog {
                assert_eq!(server.accounts(&server.amir)[0]["available"], true);
            }
            {
                let refusal = server.token(&server.amir, "personal", None);
                assert_eq!(refusal.status(), 409);
                assert_eq!(
                    refusal.json::<Value>().unwrap()["error"],
                    "unsupported_workspace_routing"
                );
            }
            assert_eq!(server.accounts(&server.amir)[0]["available"], false);
            let directory = account_directory(&server, "amir", "personal");
            let journal: Value = serde_json::from_slice(
                &std::fs::read(directory.join("runtime/auth.json")).unwrap(),
            )
            .unwrap();
            assert_eq!(saved_vault(&server, &directory)["auth"], journal);
            let secret = std::fs::read_to_string(server.root.path().join("metrics.token")).unwrap();
            let metrics = server
                .http
                .get(format!("{}/metrics", server.url))
                .bearer_auth(secret)
                .send()
                .unwrap()
                .text()
                .unwrap();
            assert!(metrics.contains(
                "codexctl_central_failed_requests_total{reason=\"unsupported_workspace_routing\"} 1"
            ));
            assert!(metrics.contains(
                "codexctl_central_failed_requests_total{reason=\"catalog_owner_unavailable\"} 0"
            ));
            store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
            assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
            assert_eq!(server.accounts(&server.amir)[0]["available"], true);
        }
    }
}

#[test]
fn similar_errors_without_the_pinned_routing_contract_do_not_permanently_fence() {
    for mode in ["routing-policy-wrong-code", "billing-policy-wrong-method"] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    }
}

#[test]
fn a_changed_workspace_route_refuses_native_token_delivery_and_counts_one_failure() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let home = server.connected_home();
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );
    store::atomic_write(&server.root.path().join("mode"), b"routing-us").unwrap();
    let connection = home.path().join(".codexctl/central/personal.json");

    let output = server.cli(
        home.path(),
        &[
            "central-token",
            "--connection",
            connection.to_str().unwrap(),
        ],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    assert!(String::from_utf8_lossy(&output.stderr).contains("workspace routing"));
    let secret = std::fs::read_to_string(server.root.path().join("metrics.token")).unwrap();
    let metrics = server
        .http
        .get(format!("{}/metrics", server.url))
        .bearer_auth(secret)
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(metrics.contains(
        "codexctl_central_failed_requests_total{reason=\"unsupported_workspace_routing\"} 1"
    ));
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

#[test]
fn unsupported_route_imports_stay_unverified_and_recoverable_across_restart() {
    for mode in [
        "routing-us",
        "routing-us_cr",
        "routing-regional",
        "routing-missing",
        "routing-policy-missing",
        "routing-policy-override",
    ] {
        let mut server = Server::start();
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        let directory = account_directory(&server, "amir", "personal");
        for restart in [false, true] {
            if restart {
                server.stop();
                server.restart();
            }
            let response = server.import(&server.amir, "personal", "amir-login", "amir-seat");
            assert_eq!(response.status(), 409, "{mode}");
            assert_eq!(
                response.json::<Value>().unwrap()["error"],
                "unsupported_workspace_routing"
            );
            assert_eq!(saved_vault(&server, &directory)["verified"], false);
            assert_eq!(saved_vault(&server, &directory)["import_rejected"], false);
        }
        store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        assert_eq!(saved_vault(&server, &directory)["verified"], true);
    }
}

#[test]
fn a_previously_verified_alias_cannot_bypass_current_routing_on_import_retry() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.stop();
    store::atomic_write(&server.root.path().join("mode"), b"routing-us").unwrap();
    server.restart();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        409
    );
}

#[test]
fn routing_refresh_cannot_reuse_billing_evidence_for_an_older_revision() {
    for mode in ["routing-billing-change", "billing-late-change"] {
        let server = Server::start();
        assert_eq!(
            server
                .import(&server.amir, "personal", "amir-login", "amir-seat")
                .status(),
            200
        );
        let home = server.connected_home();
        assert!(
            server
                .cli(home.path(), &["use", "personal"])
                .status
                .success()
        );
        let connection = home.path().join(".codexctl/central/personal.json");
        assert!(
            server
                .cli(
                    home.path(),
                    &[
                        "central-token",
                        "--connection",
                        connection.to_str().unwrap()
                    ]
                )
                .status
                .success()
        );
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        // These native billing hooks must run beyond the recent-token guard.
        server.advance_rotation_clock();
        let output = server.cli(
            home.path(),
            &[
                "central-token",
                "--connection",
                connection.to_str().unwrap(),
            ],
        );
        assert!(
            !output.status.success(),
            "new plan must not inherit the old plan's approval: mode={mode}"
        );
        assert!(output.stdout.is_empty());
        let saved = saved_vault(&server, &account_directory(&server, "amir", "personal"));
        let token = saved["auth"]["tokens"]["access_token"].as_str().unwrap();
        assert_eq!(
            codexctl::api::token_identity(token)
                .unwrap()
                .plan
                .as_deref(),
            Some("business")
        );
    }
}
#[test]
fn device_cleanup_remains_retryable_when_removing_the_credential_fails() {
    let server = Server::start();
    let home = server.connected_home();
    let directory = home.path().join(".codexctl/central");
    let token = directory.join(".device.token");
    std::fs::remove_file(&token).unwrap();
    std::fs::create_dir(&token).unwrap();
    assert!(
        !server
            .cli(home.path(), &["disconnect", "--forget"])
            .status
            .success()
    );
    assert!(directory.join(".server.json").exists());
    std::fs::remove_dir(&token).unwrap();
    assert!(
        server
            .cli(home.path(), &["disconnect", "--forget"])
            .status
            .success()
    );
    assert!(!directory.join(".server.json").exists());
    assert!(!token.exists());
}

#[test]
fn failed_migration_retries_preserve_confirmed_transfer_receipts() {
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    store::atomic_write(
        &paths.codex_auth_json(),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    codexctl::profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
    let first = server.cli(home.path(), &["migrate", "--all", "--exclusive-owner"]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    central::managed::set_user(&server.root.path().join("state"), "amir", false).unwrap();
    assert!(
        !server
            .cli(home.path(), &["migrate", "--all", "--exclusive-owner"])
            .status
            .success()
    );
    let receipt: Value = serde_json::from_slice(
        &std::fs::read(paths.profiles_dir().join("personal/.central-transfer.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(receipt["confirmed"], true);
    central::managed::set_user(&server.root.path().join("state"), "amir", true).unwrap();
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );
}
#[test]
fn api_key_only_auth_with_null_tokens_does_not_block_migration_or_activation() {
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    store::atomic_write(
        &paths.codex_auth_json(),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    codexctl::profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
    let api_key = json!({"OPENAI_API_KEY":"synthetic-api-key-only","tokens":null});
    store::atomic_write(
        &paths.codex_auth_json(),
        &serde_json::to_vec(&api_key).unwrap(),
    )
    .unwrap();
    let migrated = server.cli(home.path(), &["migrate", "--all", "--exclusive-owner"]);
    assert!(
        migrated.status.success(),
        "{}",
        String::from_utf8_lossy(&migrated.stderr)
    );
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );
    let retained: Value =
        serde_json::from_slice(&std::fs::read(paths.codex_auth_json()).unwrap()).unwrap();
    assert_eq!(retained, api_key);
}

#[cfg(unix)]
#[test]
fn inaccessible_sessions_refuse_migration_before_any_upload() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let credentials = serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap();
    store::atomic_write(&paths.codex_auth_json(), &credentials).unwrap();
    codexctl::profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
    let session = paths.login_homes_dir().join("old-name/session-old");
    store::atomic_write(&session.join("auth.json"), &credentials).unwrap();
    std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o0)).unwrap();
    let result = server.cli(home.path(), &["migrate", "--all", "--exclusive-owner"]);
    std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!result.status.success());
    assert!(server.accounts(&server.amir).as_array().unwrap().is_empty());
    assert!(session.join("auth.json").exists());
    assert!(
        !paths
            .profiles_dir()
            .join("personal/.central-transfer.json")
            .exists()
    );
}
#[cfg(unix)]
#[test]
fn inaccessible_sessions_refuse_remote_activation() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let session = paths.exec_homes_dir().join("old-name/session-old");
    store::atomic_write(
        &session.join("auth.json"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o0)).unwrap();
    let result = server.cli(home.path(), &["use", "personal"]);
    std::fs::set_permissions(&session, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!result.status.success());
    assert!(session.join("auth.json").exists());
    assert!(
        !home
            .path()
            .join(".codexctl/central/.native-active.json")
            .exists()
    );
}

#[cfg(unix)]
#[test]
fn inaccessible_account_directories_fence_all_startup_replacements() {
    use std::os::unix::fs::PermissionsExt;
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    server.stop();
    let hidden = account_directory(&server, "amir", "personal");
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o0)).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"startup").unwrap();
    server.restart();
    let status = server.token(&server.alex, "personal", None).status();
    let count = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status, 503);
    assert_eq!(count, "2");
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    server.stop();
    server.restart();
    assert_eq!(server.token(&server.alex, "personal", None).status(), 200);
}

#[test]
fn an_interrupted_enrollment_install_keeps_a_cleanup_reference() {
    let server = Server::start();
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".codexctl/central");
    store::ensure_private_dir(&directory).unwrap();
    let destination = directory.join(".server.json");
    let mut protocol = Command::new("python3")
        .arg(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/enrollment_install.py"))
        .arg(&destination)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(protocol.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let ready: Value = serde_json::from_str(&line).unwrap();
    let result = server.cli(
        home.path(),
        &[
            "connect",
            "--server",
            ready["url"].as_str().unwrap(),
            "--no-browser",
        ],
    );
    let _ = protocol.kill();
    let _ = protocol.wait();
    assert!(!result.status.success());
    assert!(
        destination.is_dir(),
        "protocol must reach the installation write"
    );
    std::fs::remove_dir(&destination).unwrap();
    assert!(
        server
            .cli(home.path(), &["disconnect", "--forget"])
            .status
            .success()
    );
    assert!(!std::fs::read_dir(&directory).unwrap().any(|entry| {
        entry
            .unwrap()
            .path()
            .extension()
            .is_some_and(|value| value == "token")
    }));
}
#[test]
fn a_top_level_chatgpt_account_id_can_be_migrated_and_selected() {
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let mut credentials = auth("amir-login", "amir-seat");
    let token = credentials["tokens"]["access_token"].as_str().unwrap();
    let mut claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(token.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    claims["https://api.openai.com/auth"]
        .as_object_mut()
        .unwrap()
        .remove("chatgpt_account_id");
    credentials["tokens"]["access_token"] = json!(format!(
        "header.{}.",
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
    ));
    credentials["tokens"]["account_id"] = Value::Null;
    credentials["chatgpt_account_id"] = json!("amir-seat");
    store::atomic_write(
        &paths.codex_auth_json(),
        &serde_json::to_vec(&credentials).unwrap(),
    )
    .unwrap();
    codexctl::profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
    let result = server.cli(home.path(), &["migrate", "--all", "--exclusive-owner"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );
}
#[cfg(unix)]
#[test]
fn enrollment_storage_failures_return_a_monitored_service_error() {
    use std::os::unix::fs::PermissionsExt;
    let issuer = EnrollmentServer::start(company_identity());
    let challenge = issuer.challenge();
    let page = issuer
        .browser(challenge["verificationUrl"].as_str().unwrap())
        .text()
        .unwrap();
    let lock = issuer.server.root.path().join("state/users.lock");
    store::atomic_write(&lock, b"").unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    let response = issuer.approve(&page);
    let status = response.status();
    let body: Value = response.json().unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(status, 503);
    assert_eq!(body["error"], "registry_unavailable");
    assert_eq!(
        issuer
            .server
            .http
            .get(format!("{}/ready", issuer.server.url))
            .send()
            .unwrap()
            .status(),
        200
    );
    let metrics = issuer
        .server
        .http
        .get(format!("{}/metrics", issuer.server.url))
        .bearer_auth("synthetic-monitoring-credential-only")
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains(
            "codexctl_central_failed_requests_total{reason=\"registry_unavailable\"} 1\n"
        ),
        "{metrics}"
    );
    assert!(metrics.contains(
        "codexctl_central_last_failure_timestamp_seconds{reason=\"registry_unavailable\"}"
    ));
    let timestamp = metrics
        .lines()
        .find(|line| {
            line.starts_with(
                "codexctl_central_last_failure_timestamp_seconds{reason=\"registry_unavailable\"}",
            )
        })
        .unwrap()
        .split_whitespace()
        .last()
        .unwrap()
        .parse::<f64>()
        .unwrap();
    assert!(timestamp > 0.0);
}

#[test]
fn enrollment_for_a_disabled_user_remains_a_policy_denial() {
    let issuer = EnrollmentServer::start(company_identity());
    let challenge = issuer.challenge();
    let page = issuer
        .browser(challenge["verificationUrl"].as_str().unwrap())
        .text()
        .unwrap();
    assert_eq!(issuer.approve(&page).status(), 200);
    let grant: Value = issuer.poll(&challenge).json().unwrap();
    let user: Value = issuer
        .server
        .http
        .get(format!("{}/v1/me", issuer.server.url))
        .bearer_auth(grant["deviceToken"].as_str().unwrap())
        .send()
        .unwrap()
        .json()
        .unwrap();
    let challenge = issuer.challenge();
    let page = issuer
        .browser(challenge["verificationUrl"].as_str().unwrap())
        .text()
        .unwrap();
    central::managed::set_user(
        &issuer.server.root.path().join("state"),
        user["id"].as_str().unwrap(),
        false,
    )
    .unwrap();
    let response = issuer.approve(&page);
    assert_eq!(response.status(), 403);
    assert_eq!(
        response.json::<Value>().unwrap()["error"],
        "user_unavailable"
    );
}

#[cfg(unix)]
#[test]
fn an_inaccessible_activation_marker_refuses_local_profile_save() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    let home = server.connected_home();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let credentials = serde_json::to_vec(&auth("previous-login", "previous-seat")).unwrap();
    store::atomic_write(&paths.codex_auth_json(), &credentials).unwrap();
    store::atomic_write(
        &paths.codex_home().join("config.toml"),
        b"model_provider = 'codexctl-central'\n",
    )
    .unwrap();
    let central = paths.codexctl_dir().join("central");
    store::atomic_write(
        &central.join(".native-active.json"),
        &serde_json::to_vec(&json!({"home": paths.codex_home(), "original_provider": null}))
            .unwrap(),
    )
    .unwrap();
    std::fs::set_permissions(&central, std::fs::Permissions::from_mode(0o0)).unwrap();
    let result = server.cli(home.path(), &["save", "previous-local"]);
    std::fs::set_permissions(&central, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!result.status.success());
    assert!(!paths.profiles_dir().join("previous-local").exists());
    assert_eq!(std::fs::read(paths.codex_auth_json()).unwrap(), credentials);
}

#[test]
fn metrics_scrapes_accept_a_legacy_launch_file_with_a_trailing_newline() {
    let mut server = Server::start();
    server.stop();
    store::atomic_write(
        &server.root.path().join("metrics.token"),
        b"synthetic-monitoring-credential-only\n",
    )
    .unwrap();
    server.restart();
    assert_eq!(
        server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .status(),
        200
    );
}

#[cfg(unix)]
#[test]
fn server_selection_succeeds_while_a_session_or_its_orphaned_child_holds_a_lease() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    for (alias, subject, account) in [
        ("first", "first-login", "first-seat"),
        ("second", "second-login", "second-seat"),
    ] {
        assert_eq!(
            server
                .import(&server.amir, alias, subject, account)
                .status(),
            200
        );
    }
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "first"]).status.success());
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    std::fs::write(
        bin.join("codex"),
        "#!/bin/sh\nprintf 'ready\\n'\nread -r finish\n",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let mut launcher = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .arg("codex")
        .env("HOME", home.path())
        .env(
            "PATH",
            format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut output = BufReader::new(launcher.stdout.take().unwrap());
    let mut ready = String::new();
    output.read_line(&mut ready).unwrap();
    assert_eq!(ready, "ready\n");

    let selected = server.cli(home.path(), &["use", "second"]);
    launcher.kill().unwrap();
    launcher.wait().unwrap();
    // The Codex child still owns its inherited descriptor after launcher death.
    let reselected = server.cli(home.path(), &["use", "second"]);
    drop(launcher.stdin.take());
    let mut end = String::new();
    assert_eq!(output.read_line(&mut end).unwrap(), 0);

    for result in [selected, reselected] {
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let config: toml_edit::DocumentMut =
        std::fs::read_to_string(home.path().join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    let provider = &config["model_providers"]["codexctl-central"];
    assert!(
        provider
            .get("http_headers")
            .and_then(|headers| headers.get("ChatGPT-Account-ID"))
            .is_none()
    );
    assert!(
        provider["auth"]["args"]
            .as_array()
            .unwrap()
            .get(1)
            .unwrap()
            .as_str()
            .unwrap()
            == "--active"
    );
    // A running session's saved helper command follows the newly active account.
    let active = server.cli(home.path(), &["central-token", "--active"]);
    assert!(active.status.success());
    let active_payload: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(
                String::from_utf8(active.stdout)
                    .unwrap()
                    .trim()
                    .split('.')
                    .nth(1)
                    .unwrap(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        active_payload["https://api.openai.com/auth"]["chatgpt_account_id"],
        "second-seat"
    );
    // The legacy explicit helper command remains supported.
    let first = home.path().join(".codexctl/central/first.json");
    let token = server.cli(
        home.path(),
        &["central-token", "--connection", first.to_str().unwrap()],
    );
    assert!(token.status.success());
    let payload: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(
                String::from_utf8(token.stdout)
                    .unwrap()
                    .trim()
                    .split('.')
                    .nth(1)
                    .unwrap(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        payload["https://api.openai.com/auth"]["chatgpt_account_id"],
        "first-seat"
    );
}

#[cfg(unix)]
#[test]
fn a_pending_local_login_blocks_remote_activation_until_it_finishes() {
    pending_local_login_scenario(false);
}

#[cfg(unix)]
#[test]
fn a_pending_login_child_keeps_ownership_after_its_parent_is_killed() {
    pending_local_login_scenario(true);
}

#[cfg(unix)]
fn pending_local_login_scenario(kill_parent: bool) {
    use std::os::unix::fs::symlink;
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let home = server.connected_home();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    symlink(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/pending_codex_login.py"),
        bin.join("codex"),
    )
    .unwrap();
    let gate = home.path().join("login-gate");
    let start = |alias: &str, gate: &std::path::Path| {
        Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .args(["login", alias, "--local"])
            .env("HOME", home.path())
            .env(
                "PATH",
                format!("{}:{}", bin.display(), std::env::var("PATH").unwrap()),
            )
            .env("CENTRAL_TEST_LOGIN_GATE", gate)
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    let wait_ready = |gate: &std::path::Path| {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !gate.with_extension("ready").exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        gate.with_extension("ready").exists()
    };
    let mut login = start("pending", &gate);
    let ready = wait_ready(&gate);
    let killed_status = if kill_parent {
        login.kill().unwrap();
        Some(login.wait().unwrap())
    } else {
        None
    };
    let other_gate = home.path().join("other-login-gate");
    let mut other_login = (!kill_parent).then(|| start("other-pending", &other_gate));
    let other_ready = other_login.is_none() || wait_ready(&other_gate);
    let selected = server.cli(home.path(), &["use", "personal"]);
    std::fs::write(&gate, b"finish").unwrap();
    std::fs::write(&other_gate, b"finish").unwrap();
    let failed_login = killed_status.unwrap_or_else(|| login.wait().unwrap());
    if let Some(other) = other_login.as_mut() {
        assert!(!other.wait().unwrap().success());
    }
    assert!(ready, "the device login must be pending before selection");
    assert!(other_ready, "parallel local logins must remain possible");
    assert!(
        !selected.status.success(),
        "activation must not overtake a pending login"
    );
    assert!(!failed_login.success());
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );
}

#[test]
fn hq_rejected_alias_cannot_renew_an_account_owned_by_another_user() {
    let server = Server::start();
    let mut rejected = auth("same-login", "same-seat");
    rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
    let response = server
        .http
        .post(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":"rejected", "auth":rejected}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 503);
    assert_eq!(
        server
            .import(&server.alex, "owner", "same-login", "same-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .login_request(&server.amir, "start", "rejected", &"a".repeat(64))
            .status(),
        409
    );
    assert_eq!(server.token(&server.alex, "owner", None).status(), 200);
}

#[test]
fn hq_partial_native_write_does_not_poison_later_renewal_or_unrelated_import() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let interrupted = "b".repeat(64);
    server.login_request(&server.amir, "start", "personal", &interrupted);
    server.login_request(&server.amir, "cancel", "personal", &interrupted);
    server.await_login(&server.amir, "personal", &interrupted, "canceled");
    server.stop();
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    store::atomic_write(
        &account.join(format!("relogin/{interrupted}/home/auth.json")),
        b"{partial",
    )
    .unwrap();
    server.restart();
    assert_eq!(
        server
            .import(&server.alex, "other", "alex-login", "alex-seat")
            .status(),
        200
    );
    let retry = "c".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &retry)
            .status(),
        200
    );
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &retry, "completed");
    server.stop();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    assert_eq!(server.token(&server.alex, "other", None).status(), 200);
}

#[test]
fn hq_permanent_rejection_allows_a_fresh_login_after_restart() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let first = "d".repeat(64);
    server.login_request(&server.amir, "start", "personal", &first);
    let mut rejected = auth("amir-login", "amir-seat");
    rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&rejected).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &first, "failed");
    server.stop();
    std::fs::remove_file(server.root.path().join("login-release")).unwrap();
    server.restart();
    let retry = "e".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &retry)
            .status(),
        200
    );
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &retry, "completed");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn hq_cli_cancellation_can_run_while_the_original_cli_polls() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["list"]).status.success());
    let mut cli = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args(["login", "personal", "--no-browser"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    server.await_login(&server.amir, "personal", "", "pending");
    let canceled = server.cli(home.path(), &["login", "personal", "--cancel"]);
    let stderr = String::from_utf8_lossy(&canceled.stderr);
    if !stderr.contains("login stopped") {
        cli.kill().unwrap();
    }
    cli.wait().unwrap();
    assert!(stderr.contains("login stopped"), "{stderr}");
    assert_eq!(
        server
            .login_request(&server.amir, "status", "personal", "")
            .json::<Value>()
            .unwrap()["status"],
        "canceled"
    );
}

#[test]
fn hq_remote_login_normalizes_alias_before_routing() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["list"]).status.success());
    let result = server.cli(home.path(), &["login", " personal ", "--no-browser"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!home.path().join(".codexctl/login-homes").exists());
}

#[test]
fn hq_login_resolves_the_owner_after_a_concurrent_import_replaces_it() {
    let server = Server::start();
    let mut rejected = auth("amir-login", "same-seat");
    rejected["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
    assert_eq!(
        server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"personal","auth":rejected}))
            .send()
            .unwrap()
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    std::thread::scope(|scope| {
        let unrelated =
            scope.spawn(|| server.import(&server.alex, "other", "alex-login", "other-seat"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !server.root.path().join("refresh-started").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let imported =
            scope.spawn(|| server.import(&server.amir, "personal", "amir-login", "same-seat"));
        std::thread::sleep(Duration::from_millis(100));
        let login = scope
            .spawn(|| server.login_request(&server.amir, "start", "personal", &"f".repeat(64)));
        std::thread::sleep(Duration::from_millis(100));
        store::atomic_write(&server.root.path().join("release"), b"go").unwrap();
        assert_eq!(unrelated.join().unwrap().status(), 200);
        assert_eq!(imported.join().unwrap().status(), 200);
        assert_eq!(login.join().unwrap().status(), 200);
    });
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "same-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &"f".repeat(64), "completed");
}

#[test]
fn hq_late_worker_cannot_undo_another_accounts_retirement() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "same-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "work", "alex-login", "same-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"login-hold-after-save").unwrap();
    let wrong = "1".repeat(64);
    server.login_request(&server.amir, "start", "personal", &wrong);
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("alex-login", "same-seat")).unwrap(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    while !server.root.path().join("login-saved").exists() {
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    let repair = "2".repeat(64);
    std::thread::scope(|scope| {
        let request = scope.spawn(|| server.login_request(&server.alex, "start", "work", &repair));
        while !server.root.path().join("refresh-started").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        store::atomic_write(&server.root.path().join("login-exit"), b"go").unwrap();
        // The native child has exited, but its worker waits behind verification.
        std::thread::sleep(Duration::from_millis(150));
        store::atomic_write(&server.root.path().join("release"), b"go").unwrap();
        assert_eq!(request.join().unwrap().status(), 200);
    });
    server.await_login(&server.alex, "work", &repair, "completed");
    server.await_login(&server.amir, "personal", &wrong, "failed");
    assert_eq!(server.token(&server.alex, "work", None).status(), 200);
}

#[test]
fn hq_relative_state_path_uses_an_absolute_native_home() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    server.stop();
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py");
    let mut child = Command::new(env!("CARGO_BIN_EXE_codexctl-central"))
        .current_dir(server.root.path())
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .args([
            "serve",
            "--state",
            "state",
            "--key-file",
            "key",
            "--listen",
            "127.0.0.1:0",
            "--public-url",
            "http://127.0.0.1:8787",
            "--codex-bin",
        ])
        .arg(fixture)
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
    let ready: Value = serde_json::from_str(&line).unwrap();
    server.url = format!("http://{}", ready["listening"].as_str().unwrap());
    server.child = child;
    let id = "3".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &id, "completed");
}

#[cfg(target_os = "linux")]
#[test]
fn hq_linux_parent_death_covers_the_missing_child_pid_window() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let id = "4".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let path = account.join(format!("relogin/{id}/record.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let pid = record["child"]["process"]["pid"].as_u64().unwrap();
    server.child.kill().unwrap();
    server.child.wait().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
        if stat
            .as_ref()
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            || stat
                .as_ref()
                .is_ok_and(|s| s.rsplit_once(')').unwrap().1.trim_start().starts_with('Z'))
        {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "PDEATHSIG must stop the login child"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    // Retain only the broker identity, as if the crash preceded the child PID write.
    record["child"] = json!({"status":"spawning"});
    store::atomic_write(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    server.restart();
    server.await_login(&server.amir, "personal", &id, "failed");
    assert_eq!(
        server
            .import(&server.alex, "other", "alex-login", "alex-seat")
            .status(),
        200
    );
}

#[test]
fn hq_corrupt_unspawned_record_fences_only_its_account() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "other", "alex-login", "alex-seat")
            .status(),
        200
    );
    let id = "5".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    server.login_request(&server.amir, "cancel", "personal", &id);
    server.await_login(&server.amir, "personal", &id, "canceled");
    server.stop();
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.join(format!("relogin/{id}")).exists())
        .unwrap();
    let dir = account.join(format!("relogin/{id}"));
    // Model a damaged published preparation with durable proof of no spawn.
    store::atomic_write(&dir.join("home/spawn-failed"), b"not-started").unwrap();
    store::atomic_write(&dir.join("record.json"), b"{partial").unwrap();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.token(&server.alex, "other", None).status(), 200);
    assert_eq!(
        server
            .import(&server.alex, "new", "other-login", "new-seat")
            .status(),
        200
    );
}

#[test]
fn hq_rejection_after_a_partial_verification_still_allows_fresh_login() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let id = "6".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let status: Value = server
            .login_request(&server.amir, "status", "personal", &id)
            .json()
            .unwrap();
        if status["error"].is_string() {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
    store::atomic_write(&server.root.path().join("mode"), b"error").unwrap();
    let retried: Value = server
        .login_request(&server.amir, "start", "personal", &id)
        .json()
        .unwrap();
    assert_eq!(retried["status"], "failed");
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let fresh = "7".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &fresh)
            .status(),
        200
    );
    server.await_login(&server.amir, "personal", &fresh, "completed");
}

#[test]
fn hq_verifier_missing_pid_crash_keeps_unrelated_accounts_available() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let id = "a".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &id, "completed");
    let account = std::fs::read_dir(server.root.path().join("state/accounts"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let path = account.join(format!("relogin/{id}/record.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        record["verifier_broker"], record["broker"],
        "the real verifier must persist its own spawn intent"
    );
    #[cfg(not(target_os = "linux"))]
    server.stop();
    #[cfg(target_os = "linux")]
    {
        let process: Value =
            serde_json::from_slice(&std::fs::read(account.join("runtime/pid")).unwrap()).unwrap();
        let pid = process["pid"].as_u64().unwrap();
        server.child.kill().unwrap();
        server.child.wait().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"));
            if stat
                .as_ref()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                || stat
                    .as_ref()
                    .is_ok_and(|s| s.rsplit_once(')').unwrap().1.trim_start().starts_with('Z'))
            {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "PDEATHSIG must stop the verifier"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }
    // Crash after durable verifier spawn intent, before its PID is persisted.
    record["phase"] = json!("promoted");
    store::atomic_write(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    std::fs::remove_file(account.join("runtime/pid")).unwrap();
    assert!(!account.join("runtime/spawn-failed").exists());
    server.restart();
    assert_eq!(
        server
            .import(&server.alex, "other", "alex-login", "alex-seat")
            .status(),
        200,
        "unknown verifier must not fence other accounts"
    );
    #[cfg(target_os = "linux")]
    {
        server.await_login(&server.amir, "personal", &id, "completed");
        assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    }
    #[cfg(not(target_os = "linux"))]
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
}

#[test]
fn hq_known_local_login_does_not_require_the_server_catalog() {
    use std::os::unix::fs::PermissionsExt;
    let mut server = Server::start();
    let home = server.connected_home();
    let profile = home.path().join(".codexctl/profiles/local");
    store::ensure_private_dir(&profile).unwrap();
    store::atomic_write(
        &profile.join("auth.json"),
        &serde_json::to_vec(&auth("local-login", "local-seat")).unwrap(),
    )
    .unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let executable = bin.join("codex");
    std::fs::write(
        &executable,
        "#!/bin/sh\necho LOCAL_LOGIN_REACHED >&2\nexit 42\n",
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    server.stop();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(["login", "local"])
            .env("HOME", home.path())
            .env("PATH", &bin)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap()
    };
    let result = run();
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("LOCAL_LOGIN_REACHED"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    // Known remote names must never fall through to native local login.
    store::atomic_write(&profile.join(".central-transfer.json"), b"{}").unwrap();
    assert!(!String::from_utf8_lossy(&run().stderr).contains("LOCAL_LOGIN_REACHED"));
    std::fs::remove_file(profile.join(".central-transfer.json")).unwrap();
    store::atomic_write(&home.path().join(".codexctl/central/local.json"), b"{}").unwrap();
    assert!(!String::from_utf8_lossy(&run().stderr).contains("LOCAL_LOGIN_REACHED"));
}

#[test]
fn hq_renewal_refuses_a_live_conflicting_import_journal() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "different-login", "same-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let before = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    let id = "d".repeat(64);
    let result = server.login_request(&server.amir, "start", "personal", &id);
    if result.status().is_success() {
        server.login_request(&server.amir, "cancel", "personal", &id);
        server.await_login(&server.amir, "personal", &id, "canceled");
    }
    assert_eq!(
        result.status(),
        409,
        "renewal must reserve the conflicting journal before device login"
    );
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        before
    );
}

#[test]
fn hq_startup_refuses_verification_against_a_conflicting_import_journal() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "different-login", "same-seat")
            .status(),
        200
    );
    let id = "c".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("different-login", "same-seat")).unwrap(),
    )
    .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let response: Value = server
            .login_request(&server.amir, "status", "personal", &id)
            .json()
            .unwrap();
        if response["error"] == "relogin_failed" {
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(20));
    }
    store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let before = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    unsafe {
        libc::kill(server.child.id() as i32, libc::SIGTERM);
    }
    assert!(!server.child.wait().unwrap().success());
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        before,
        "startup must not launch a competing verifier"
    );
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

#[test]
fn hq5_verifier_retry_does_not_launch_a_conflicting_selected_journal() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "same-login", "same-seat")
            .status(),
        200
    );
    let id = "1".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("same-login", "same-seat")).unwrap(),
    )
    .unwrap();
    wait_for_renewal_error(&server, "personal", &id);
    let before = std::fs::read_to_string(server.root.path().join("count")).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"startup").unwrap();
    server.login_request(&server.amir, "start", "personal", &id);
    assert_eq!(
        std::fs::read_to_string(server.root.path().join("count")).unwrap(),
        before,
        "no refresh process may start against the conflicting journal"
    );
}

#[test]
fn hq5_wrong_grant_fences_a_refresh_process_identified_only_by_its_journal() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let id = "2".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(&server.root.path().join("mode"), b"identity").unwrap();
    assert_eq!(
        server
            .import(&server.alex, "pending", "same-login", "same-seat")
            .status(),
        503
    );
    let state = account_directory(&server, "alex", "pending");
    let pid: Value =
        serde_json::from_slice(&std::fs::read(state.join("runtime/pid")).unwrap()).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("different-login", "same-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &id, "failed");
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        if unsafe { libc::kill(pid["pid"].as_i64().unwrap() as i32, 0) } != 0 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "quarantined runtime refresh process is still alive"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn hq5_completed_retirement_retry_does_not_repeat_verification() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let id = "3".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("amir-login", "amir-seat")).unwrap(),
    )
    .unwrap();
    server.await_login(&server.amir, "personal", &id, "completed");
    let path =
        account_directory(&server, "amir", "personal").join(format!("relogin/{id}/record.json"));
    let mut record: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    record["phase"] = json!("retiring");
    store::atomic_write(&path, &serde_json::to_vec(&record).unwrap()).unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"routing-error").unwrap();
    let result: Value = server
        .login_request(&server.amir, "start", "personal", &id)
        .json()
        .unwrap();
    assert_eq!(result["status"], "completed");
    assert!(
        result["error"].is_null(),
        "completed recovery must not run a second failing verifier"
    );
}

#[test]
fn hq5_unauthenticated_renewal_refuses_before_waiting_for_migration_lock() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    std::thread::scope(|scope| {
        let migration =
            scope.spawn(|| server.import(&server.alex, "work", "alex-login", "alex-seat"));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !server.root.path().join("refresh-started").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        let result = reqwest::blocking::Client::new()
            .post(format!("{}/v1/relogin/start", server.url))
            .json(&json!({"alias":"work","id":"4".repeat(64)}))
            .timeout(Duration::from_millis(400))
            .send();
        store::atomic_write(&server.root.path().join("release"), b"go").unwrap();
        assert_eq!(migration.join().unwrap().status(), 200);
        assert_eq!(
            result
                .expect("authentication must not wait on migration")
                .status(),
            401
        );
    });
}

#[test]
fn hq5_migration_normalizes_the_alias_used_for_lookup() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, " personal ", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(server.accounts(&server.amir)[0]["alias"], "personal");
    assert_eq!(server.token(&server.amir, " personal ", None).status(), 200);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn hq6_legacy_whitespace_alias_keeps_its_disk_reservation_and_can_renew() {
    use aes_gcm::{
        Aes256Gcm,
        aead::{Aead, KeyInit},
    };
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "same-login", "same-seat")
            .status(),
        200
    );
    server.stop();
    let canonical = account_directory(&server, "amir", "personal");
    let legacy = account_directory(&server, "amir", " personal ");
    let mut saved = saved_vault(&server, &canonical);
    saved["alias"] = json!(" personal ");
    let key = std::fs::read(server.root.path().join("key")).unwrap();
    let cipher = Aes256Gcm::new_from_slice(&key).unwrap();
    // Synthetic fixture only; this nonce is used once with this test's random key.
    let nonce = [123_u8; 12];
    let encrypted = cipher
        .encrypt(
            (&nonce).into(),
            serde_json::to_vec(&saved).unwrap().as_slice(),
        )
        .unwrap();
    let mut bytes = nonce.to_vec();
    bytes.extend(encrypted);
    store::atomic_write(&canonical.join("vault.enc"), &bytes).unwrap();
    std::fs::rename(&canonical, &legacy).unwrap();
    server.restart();
    assert_eq!(server.accounts(&server.amir)[0]["alias"], "personal");
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
    assert_eq!(
        server
            .import(&server.amir, " personal ", "same-login", "same-seat")
            .status(),
        200
    );
    assert!(!canonical.exists());
    let id = "b".repeat(64);
    assert_eq!(
        server
            .login_request(&server.amir, "start", "personal", &id)
            .status(),
        200
    );
    assert_eq!(
        server
            .login_request(&server.amir, "status", " personal ", &id)
            .status(),
        200
    );
    assert_eq!(
        server
            .login_request(&server.amir, "cancel", "personal", &id)
            .status(),
        200
    );
    server.await_login(&server.amir, "personal", &id, "canceled");
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth("same-login", "same-seat")).unwrap(),
    )
    .unwrap();
    let machine = server.connected_home();
    assert!(server.cli(machine.path(), &["list"]).status.success());
    let renewed = server.cli(machine.path(), &["login", "personal", "--no-browser"]);
    assert!(
        renewed.status.success(),
        "{}",
        String::from_utf8_lossy(&renewed.stderr)
    );
    assert_eq!(server.token(&server.amir, "personal", None).status(), 200);
}

#[test]
fn hq6_slow_refresh_does_not_block_another_alias_of_the_same_company_user() {
    let server = Server::start();
    assert_eq!(
        server
            .import_expiring(&server.amir, "slow", "alex-login", "slow-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import_expiring(&server.amir, "fast", "amir-login", "fast-seat")
            .status(),
        200
    );
    server.advance_rotation_clock();
    let initial: Value = server.token(&server.amir, "slow", None).json().unwrap();
    store::atomic_write(&server.root.path().join("mode"), b"hold").unwrap();
    let fast = std::thread::scope(|scope| {
        let slow = scope.spawn(|| server.token(&server.amir, "slow", initial["revision"].as_str()));
        wait_for_refresh(&server);
        let fast = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(1))
            .no_proxy()
            .build()
            .unwrap()
            .post(format!("{}/v1/token", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"fast", "billing":true}))
            .send();
        store::atomic_write(&server.root.path().join("release"), b"released").unwrap();
        assert_eq!(slow.join().unwrap().status(), 200);
        fast
    });
    assert_eq!(
        fast.expect("unrelated alias waited for slow refresh")
            .status(),
        200
    );
}

#[test]
fn hq6_partial_journal_does_not_prevent_an_unrelated_verified_restart() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    assert_eq!(
        server
            .import(&server.alex, "personal", "alex-login", "alex-seat")
            .status(),
        200
    );
    server.stop();
    let journal = account_directory(&server, "amir", "personal").join("runtime/auth.json");
    store::atomic_write(&journal, b"{partial").unwrap();
    server.restart();
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    assert_eq!(server.token(&server.alex, "personal", None).status(), 200);
    assert_eq!(std::fs::read(&journal).unwrap(), b"{partial");
    assert_eq!(
        server
            .import(&server.alex, "new", "other-login", "other-seat")
            .status(),
        503
    );
}

#[test]
fn hq7_unstarted_migrations_do_not_permanently_block_each_other() {
    for cross_user in [false, true] {
        let mut server = Server::start();
        server.stop();
        let executable = server.root.path().join("missing-codex");
        let (child, url) = Server::spawn_binary(&server.root, &executable);
        server.child = child;
        server.url = url;
        assert_eq!(
            server
                .import(&server.amir, "personal", "same-login", "same-seat")
                .status(),
            503
        );
        let claimant = if cross_user {
            &server.alex
        } else {
            &server.amir
        };
        assert_eq!(
            server
                .import(claimant, "work", "same-login", "same-seat")
                .status(),
            503
        );
        std::os::unix::fs::symlink(
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/central_codex.py"),
            &executable,
        )
        .unwrap();
        assert_eq!(
            server
                .import(claimant, "work", "same-login", "same-seat")
                .status(),
            200,
            "two proven unstarted migrations must not reserve each other's grant"
        );
        assert_eq!(server.token(claimant, "work", None).status(), 200);
        assert_eq!(
            server
                .import(&server.amir, "personal", "same-login", "same-seat")
                .status(),
            409
        );
        assert_eq!(
            std::fs::read_to_string(server.root.path().join("count")).unwrap(),
            "1"
        );
    }
}

#[test]
fn hq7_migration_can_repair_quarantine_without_an_existing_server_account() {
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "shared-seat")
            .status(),
        200
    );
    let id = "c".repeat(64);
    server.login_request(&server.amir, "start", "personal", &id);
    store::atomic_write(
        &server.root.path().join("login-release"),
        &serde_json::to_vec(&auth_with_uid("alex-login", "shared-seat", "alex-uid")).unwrap(),
    )
    .unwrap();
    let failed = server.await_login(&server.amir, "personal", &id, "failed");
    assert_eq!(failed["error"], "wrong_account");
    let quarantine =
        account_directory(&server, "amir", "personal").join(format!("relogin/{id}/record.json"));
    let original: Value = serde_json::from_slice(&std::fs::read(&quarantine).unwrap()).unwrap();
    assert_eq!(original["retired"], false);
    // Neither missing nor conflicting UID claims can retire this reservation.
    for grant in [
        auth("alex-login", "shared-seat"),
        auth_with_uid("alex-login", "shared-seat", "wrong-uid"),
    ] {
        let refused = server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.alex)
            .json(&json!({"alias":"work", "auth":grant}))
            .send()
            .unwrap();
        assert_eq!(refused.status(), 409);
        assert_eq!(
            refused.json::<Value>().unwrap()["error"],
            "alias_identity_conflict"
        );
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        assert!(
            metrics
                .contains("codexctl_central_failed_requests_total{reason=\"recovery_failed\"} 0\n"),
            "{metrics}"
        );
        assert!(
            metrics.contains(
                "codexctl_central_last_failure_timestamp_seconds{reason=\"recovery_failed\"} 0\n"
            ),
            "{metrics}"
        );
        let retained: Value = serde_json::from_slice(&std::fs::read(&quarantine).unwrap()).unwrap();
        assert_eq!(retained["retired"], false);
        assert!(!account_directory(&server, "alex", "work").exists());
    }
    let mut grant = auth_with_uid("alex-login", "shared-seat", "alex-uid");
    grant["tokens"]["refresh_token"] = json!("synthetic-rejected-refresh");
    let rejected = server
        .http
        .post(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.alex)
        .json(&json!({"alias":"work", "auth":grant}))
        .send()
        .unwrap();
    assert_eq!(rejected.status(), 503);
    let retained: Value = serde_json::from_slice(&std::fs::read(&quarantine).unwrap()).unwrap();
    assert_eq!(
        retained, original,
        "rejected verification must retain the reservation"
    );
    grant["tokens"]["refresh_token"] = json!("synthetic-fresh-bootstrap-grant");
    let migrated = server
        .http
        .post(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.alex)
        .json(&json!({"alias":"work", "auth":grant}))
        .send()
        .unwrap();
    assert_eq!(
        migrated.status(),
        200,
        "a verified fresh migration must provide a quarantine repair path"
    );
    let retired: Value = serde_json::from_slice(&std::fs::read(&quarantine).unwrap()).unwrap();
    assert_eq!(retired["retired"], true);
    assert_eq!(
        retired["candidate"], original["candidate"],
        "retirement preserves quarantine evidence"
    );
    assert_eq!(server.token(&server.alex, "work", None).status(), 200);
    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    server.stop();
    // Recreate a crash after the verified vault write but before retirement.
    store::atomic_write(&quarantine, &serde_json::to_vec(&original).unwrap()).unwrap();
    server.restart();
    assert_eq!(server.token(&server.alex, "work", None).status(), 503);
    let before = std::fs::read_to_string(server.root.path().join("count"))
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let retried = server
        .http
        .post(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.alex)
        .json(&json!({"alias":"work", "auth":grant}))
        .send()
        .unwrap();
    assert_eq!(retried.status(), 200);
    let after = std::fs::read_to_string(server.root.path().join("count"))
        .unwrap()
        .parse::<u64>()
        .unwrap();
    assert_eq!(
        after,
        before + 1,
        "retry must verify again before retirement"
    );
    let retired: Value = serde_json::from_slice(&std::fs::read(&quarantine).unwrap()).unwrap();
    assert_eq!(retired["retired"], true);
    server.stop();
    server.restart();
    assert_eq!(server.token(&server.alex, "work", None).status(), 200);
}

#[test]
fn p3_new_local_login_survives_failed_discovery_but_known_server_aliases_stay_fenced() {
    use std::os::unix::fs::PermissionsExt;
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let home = server.connected_home();
    // Populate the last catalog through the production discovery path.
    assert!(server.cli(home.path(), &["list"]).status.success());
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let executable = bin.join("codex");
    std::fs::write(
        &executable,
        "#!/bin/sh\necho LOCAL_LOGIN_REACHED >&2\nexit 42\n",
    )
    .unwrap();
    std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    server.stop();
    // A listening endpoint detects even an attempted discovery request.
    let listener =
        std::net::TcpListener::bind(server.url.strip_prefix("http://").unwrap()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = done.clone();
    let probe = std::thread::spawn(move || {
        use std::io::Write;
        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
                    return true;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                Err(e) => panic!("{e}"),
            }
        }
        false
    });
    let run = |alias: &str| {
        Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(["login", alias])
            .env("HOME", home.path())
            .env("PATH", &bin)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap()
    };
    let result = run("new-profile");
    done.store(true, std::sync::atomic::Ordering::Release);
    let contacted_server = probe.join().unwrap();
    // A new alias on a connected machine is a server add; failed discovery
    // never stores a local refresh token unless --local asks for one.
    let error = String::from_utf8_lossy(&result.stderr);
    assert!(!result.status.success());
    assert!(!error.contains("LOCAL_LOGIN_REACHED"), "{error}");
    assert!(error.contains("--local"), "{error}");
    assert!(
        contacted_server,
        "login must try fresh discovery before refusing"
    );
    let result = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["login", "new-profile", "--local"])
        .env("HOME", home.path())
        .env("PATH", &bin)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("LOCAL_LOGIN_REACHED"),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let collision = home.path().join(".codexctl/profiles/personal");
    store::ensure_private_dir(&collision).unwrap();
    store::atomic_write(
        &collision.join("auth.json"),
        &serde_json::to_vec(&auth("local-login", "local-seat")).unwrap(),
    )
    .unwrap();
    for alias in ["personal", "PERSONAL"] {
        let result = run(alias);
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(!result.status.success());
        assert!(!error.contains("LOCAL_LOGIN_REACHED"));
        assert!(
            error.contains("server account") && error.contains("local login"),
            "{error}"
        );
    }
    let profile = home.path().join(".codexctl/profiles/migrated");
    store::ensure_private_dir(&profile).unwrap();
    store::atomic_write(&profile.join(".central-transfer.json"), b"{}").unwrap();
    for alias in ["migrated", "MIGRATED"] {
        assert!(!String::from_utf8_lossy(&run(alias).stderr).contains("LOCAL_LOGIN_REACHED"));
    }
    store::atomic_write(&home.path().join(".codexctl/central/connected.json"), b"{}").unwrap();
    for alias in ["connected", "CONNECTED"] {
        assert!(!String::from_utf8_lossy(&run(alias).stderr).contains("LOCAL_LOGIN_REACHED"));
    }
    let cache = home.path().join(".codexctl/central/.catalog.json");
    let mut known: Value = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
    known["connection"]["user_id"] = json!("another-company-user");
    store::atomic_write(&cache, &serde_json::to_vec(&known).unwrap()).unwrap();
    assert!(
        String::from_utf8_lossy(&run("personal").stderr).contains("LOCAL_LOGIN_REACHED"),
        "aliases cached for another registration cannot route this login"
    );
    std::fs::remove_file(&cache).unwrap();
    let local = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["login", "new-profile", "--local"])
        .env("HOME", home.path())
        .env("PATH", &bin)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&local.stderr).contains("LOCAL_LOGIN_REACHED"),
        "a new machine does not need a cached catalog to start local login"
    );
    store::atomic_write(&cache, b"{").unwrap();
    let refused = run("new-profile");
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(!error.contains("LOCAL_LOGIN_REACHED"));
    assert!(
        error.contains("cannot read known server aliases"),
        "{error}"
    );
}

#[test]
fn p3_overlapping_discoveries_preserve_the_newer_server_alias() {
    use std::io::Write;
    use std::net::{TcpListener, TcpStream};
    fn accept(listener: &TcpListener, timeout: Duration) -> Option<TcpStream> {
        let deadline = std::time::Instant::now() + timeout;
        loop {
            match listener.accept() {
                Ok((stream, _)) => return Some(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("{error}"),
            }
        }
    }
    fn reply(mut stream: TcpStream, body: &str) {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            request.read_line(&mut line).unwrap();
            if line == "\r\n" || line.is_empty() {
                break;
            }
        }
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
    }
    let mut server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    let newer = server
        .http
        .get(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.amir)
        .send()
        .unwrap()
        .text()
        .unwrap();
    let home = server.connected_home();
    server.stop();
    let listener = TcpListener::bind(server.url.strip_prefix("http://").unwrap()).unwrap();
    listener.set_nonblocking(true).unwrap();
    let spawn = || {
        Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .arg("list")
            .env("HOME", home.path())
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    let first = spawn();
    let old_request = accept(&listener, Duration::from_secs(5)).unwrap();
    let cleanup = server.cli(home.path(), &["disconnect"]);
    let second = spawn();
    // Force the newer response to complete first if discovery is not serialized.
    if let Some(new_request) = accept(&listener, Duration::from_secs(1)) {
        reply(new_request, &newer);
        assert!(second.wait_with_output().unwrap().status.success());
        reply(old_request, "[]");
        assert!(first.wait_with_output().unwrap().status.success());
    } else {
        reply(old_request, "[]");
        assert!(first.wait_with_output().unwrap().status.success());
        reply(accept(&listener, Duration::from_secs(5)).unwrap(), &newer);
        assert!(second.wait_with_output().unwrap().status.success());
    }
    drop(listener);
    assert!(
        cleanup.status.success(),
        "{}",
        String::from_utf8_lossy(&cleanup.stderr)
    );
    let login = server.cli(home.path(), &["login", "personal", "--no-browser"]);
    let error = String::from_utf8_lossy(&login.stderr);
    assert!(
        error.contains("cannot renew server account personal; local login is disabled"),
        "{error}"
    );
}

#[test]
fn when_subscription_cap_is_closed_then_catalog_allows_automatic_selection() {
    let server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    store::atomic_write(&server.root.path().join("mode"), b"closed-spend-cap").unwrap();

    let accounts = server.accounts(&server.amir);
    let selected = central::remote::select(
        &serde_json::from_value::<Vec<central::managed::Account>>(accounts).unwrap(),
    );

    assert_eq!(selected.unwrap(), "personal");
}

#[test]
fn when_subscription_has_included_headroom_then_catalog_allows_automatic_selection() {
    let server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    store::atomic_write(&server.root.path().join("mode"), b"included-weekly").unwrap();

    let accounts = server.accounts(&server.amir);
    let selected = central::remote::select(
        &serde_json::from_value::<Vec<central::managed::Account>>(accounts).unwrap(),
    );

    assert_eq!(selected.unwrap(), "personal");
}

#[test]
fn server_selection_skips_a_rate_limited_account_at_the_switch_threshold() {
    let account = |alias: &str, primary_used: f64, resets_at: i64, usage_score: f64| {
        central::managed::Account {
            user_id: "synthetic-user".into(),
            alias: alias.into(),
            label: None,
            account_id: format!("{alias}-seat"),
            plan: Some("pro".into()),
            billing_class: codexctl::api::BillingClass::RateLimited,
            credits: None,
            primary_used: Some(primary_used),
            secondary_used: Some(10.0),
            primary_window_seconds: Some(5 * 60 * 60),
            secondary_window_seconds: Some(7 * 24 * 60 * 60),
            primary_resets_at: Some(resets_at),
            resets_at: Some(resets_at),
            available: true,
            usage_score: Some(usage_score),
            usage_age_seconds: Some(1),
            usage_stale: false,
            usage_error: None,
            statusline_usage: None,
            live_sessions: Some(0),
            recent_429_rate: None,
            loan: None,
        }
    };
    let selected = central::remote::select(&[
        account("soon-but-nearly-exhausted", 97.0, 100, 3.0),
        account("headroom", 10.0, 200, 90.0),
    ])
    .unwrap();

    assert_eq!(selected, "headroom");

    assert_eq!(
        central::remote::select(&[account("mixed-windows", 97.0, 100, 3.0)]).unwrap(),
        "mixed-windows"
    );
}

#[test]
fn codex_selection_prefers_live_session_count_then_recent_429_rate() {
    let account = |alias: &str, live_sessions: usize, recent_429_rate: Option<f64>| {
        central::managed::Account {
            user_id: "synthetic-user".into(),
            alias: alias.into(),
            label: None,
            account_id: format!("{alias}-seat"),
            plan: Some("pro".into()),
            billing_class: codexctl::api::BillingClass::RateLimited,
            primary_used: Some(10.0),
            secondary_used: Some(10.0),
            primary_window_seconds: Some(5 * 60 * 60),
            secondary_window_seconds: Some(7 * 24 * 60 * 60),
            primary_resets_at: None,
            resets_at: None,
            available: true,
            usage_score: Some(10.0),
            usage_age_seconds: Some(1),
            usage_stale: false,
            usage_error: None,
            statusline_usage: None,
            live_sessions: Some(live_sessions),
            recent_429_rate,
            credits: None,
            loan: None,
        }
    };

    assert_eq!(
        central::remote::select_for_codex(&[
            account("busy", 3, Some(0.0)),
            account("idle", 0, Some(0.8)),
        ])
        .unwrap(),
        "idle"
    );
    assert_eq!(
        central::remote::select_for_codex(&[
            account("higher-429", 0, Some(0.8)),
            account("lower-429", 0, Some(0.1)),
        ])
        .unwrap(),
        "lower-429"
    );
}

#[test]
fn selection_ranks_owned_accounts_first_and_backs_off_borrowed_ones() {
    let account = |alias: &str, used: f64, borrowed: bool, billing: codexctl::api::BillingClass| {
        central::managed::Account {
            user_id: "synthetic-user".into(),
            alias: alias.into(),
            label: None,
            account_id: format!("{alias}-seat"),
            plan: Some("pro".into()),
            billing_class: billing,
            primary_used: Some(used),
            secondary_used: Some(10.0),
            primary_window_seconds: Some(5 * 60 * 60),
            secondary_window_seconds: Some(7 * 24 * 60 * 60),
            primary_resets_at: None,
            resets_at: None,
            available: true,
            usage_score: Some(used),
            usage_age_seconds: Some(1),
            usage_stale: false,
            usage_error: None,
            statusline_usage: serde_json::from_value(json!({
                "weekly_used_percent": null,
                "weekly_resets_at": null,
                "five_hour_used_percent": used,
                "max_used_percent": used
            }))
            .ok(),
            live_sessions: Some(0),
            recent_429_rate: None,
            credits: None,
            loan: borrowed.then(|| central::managed::LoanInfo {
                id: "grant".into(),
                lender_email: "alice@sawmills.ai".into(),
                ends_at: 1,
                paused: None,
            }),
        }
    };
    use codexctl::api::BillingClass::{RateLimited, UsageBased};
    let mixed = [
        account("alice/roomy", 5.0, true, RateLimited),
        account("own", 80.0, false, RateLimited),
    ];
    assert_eq!(central::remote::select(&mixed).unwrap(), "own");
    assert_eq!(central::remote::select_for_codex(&mixed).unwrap(), "own");

    let borrowed_only = [account("alice/roomy", 5.0, true, RateLimited)];
    assert_eq!(
        central::remote::select(&borrowed_only).unwrap(),
        "alice/roomy"
    );
    assert_eq!(
        central::remote::select_for_codex(&borrowed_only).unwrap(),
        "alice/roomy"
    );

    let backed_off = [account("alice/busy", 95.0, true, RateLimited)];
    assert!(central::remote::select(&backed_off).is_err());
    assert!(central::remote::select_for_codex(&backed_off).is_err());

    let usage_based = [account("alice/paid", 5.0, true, UsageBased)];
    assert!(central::remote::select(&usage_based).is_err());
    assert!(central::remote::select_for_codex(&usage_based).is_err());
}

#[test]
fn reset_listing_requires_a_registered_machine() {
    let server = Server::start();

    let response = server
        .http
        .get(format!("{}/v1/resets", server.url))
        .send()
        .unwrap();

    assert_eq!(response.status(), 401);
}

fn reset_cli(response: Value) -> std::process::Output {
    use std::io::Write;
    let server = Server::start();
    let home = server.connected_home();
    let migrated = home.path().join(".codexctl/profiles/personal");
    store::ensure_private_dir(&migrated).unwrap();
    store::atomic_write(
        &migrated.join("meta.json"),
        br#"{"alias":"personal","saved_at":"2036-01-01"}"#,
    )
    .unwrap();
    store::atomic_write(&migrated.join(".central-transfer.json"), b"{}").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let registration = home.path().join(".codexctl/central/.server.json");
    let mut connection: Value =
        serde_json::from_slice(&std::fs::read(&registration).unwrap()).unwrap();
    connection["server"] = json!(format!("http://{}", listener.local_addr().unwrap()));
    store::atomic_write(&registration, &serde_json::to_vec(&connection).unwrap()).unwrap();
    let request = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        while std::time::Instant::now() < deadline {
            if let Ok((mut stream, _)) = listener.accept() {
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(2)))
                    .unwrap();
                let mut received = String::new();
                let mut reader = BufReader::new(&mut stream);
                while !received.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut received).unwrap() == 0 {
                        break;
                    }
                }
                drop(reader);
                let body = response.to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body).unwrap();
                return received;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        String::new()
    });
    let output = server.cli(home.path(), &["resets"]);
    let request = request.join().unwrap();
    assert!(request.starts_with("GET /v1/resets "), "{request}");
    assert!(
        request
            .to_ascii_lowercase()
            .contains("authorization: bearer ")
    );
    output
}

#[test]
fn reset_listing_on_a_connected_machine_needs_no_local_auth() {
    let reply = json!({"userId":"amir", "accounts":[{"alias":"personal", "available":2, "applicable":1,
        "credits":[{"id":"later","status":"available","expires_at":"2036-08-12T12:00:00Z"},
                   {"id":"sooner","status":"available","expires_at":"2036-07-26T12:00:00Z"}]}]});

    let output = reset_cli(reply);
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(text.contains("2 banked, 1 redeemable now."), "{text}");
    assert!(text.contains("Jul 26, Aug 12"), "{text}");
}

#[test]
fn reset_listing_treats_unverified_routing_as_unknown() {
    let output = reset_cli(json!({"userId":"amir", "accounts":[
        {"alias":"known", "available":3, "applicable":1, "credits":[]},
        {"alias":"waiting", "error":"reset_routing_unverified"}
    ]}));
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        text.contains("unknown (routing not yet verified, retry)"),
        "{text}"
    );
    assert!(
        text.contains("Partial total: 3 banked, 1 redeemable"),
        "{text}"
    );
    assert!(
        text.contains("1 account(s) have unknown reset credits; retry after routing is verified."),
        "{text}"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn reset_listing_does_not_report_a_complete_zero_when_all_routes_are_unknown() {
    let output = reset_cli(json!({"userId":"amir", "accounts":[
        {"alias":"waiting", "error":"reset_routing_unverified"},
        {"alias":"also-waiting", "error":"reset_routing_unverified"}
    ]}));
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(output.status.success(), "{output:?}");
    assert!(
        text.contains("Partial total: 0 banked, 0 redeemable"),
        "{text}"
    );
    assert!(!text.contains("0 banked, 0 redeemable now."), "{text}");
    assert!(
        text.contains("2 account(s) have unknown reset credits; retry after routing is verified."),
        "{text}"
    );
    assert!(output.stderr.is_empty());
}

#[test]
fn reset_listing_keeps_real_failures_fatal_beside_unknown_routes() {
    for error in [
        "reset_read_failed",
        "owner_unavailable",
        "reset_routing_unverified_extra",
    ] {
        let output = reset_cli(json!({"userId":"amir", "accounts":[
            {"alias":"known", "available":3, "applicable":1, "credits":[]},
            {"alias":"waiting", "error":"reset_routing_unverified"},
            {"alias":"broken", "error":error}
        ]}));
        let text = String::from_utf8_lossy(&output.stdout);

        assert!(!output.status.success(), "{error}: {output:?}");
        assert!(
            text.contains("Partial total: 3 banked, 1 redeemable"),
            "{text}"
        );
        assert!(text.contains(error), "{text}");
        assert!(
            text.contains("unknown (routing not yet verified, retry)"),
            "{text}"
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("reset credits unavailable for 1 account(s); total is incomplete"),
            "{output:?}"
        );
    }
}

#[test]
fn reset_listing_failure_does_not_report_a_complete_zero_total() {
    let reply =
        json!({"userId":"amir", "accounts":[{"alias":"personal", "error":"reset_read_failed"}]});

    let output = reset_cli(reply);
    let text = String::from_utf8_lossy(&output.stdout);

    assert!(!output.status.success());
    assert!(!text.contains("0 banked, 0 redeemable now."), "{text}");
    assert!(text.contains("reset_read_failed"), "{text}");
}

#[test]
fn reset_listing_rejects_another_company_users_response() {
    let reply = json!({"userId":"alex", "accounts":[]});

    let output = reset_cli(reply);

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("server user identity changed"));
}

#[test]
fn b8_listing_cannot_disable_tokens_after_a_temporary_owner_error() {
    let server = Server::start();
    assert_eq!(
        server
            .import(&server.amir, "personal", "amir-login", "amir-seat")
            .status(),
        200
    );
    store::atomic_write(&server.root.path().join("mode"), b"billing-error").unwrap();

    let catalog = server.accounts(&server.amir);
    store::atomic_write(&server.root.path().join("mode"), b"").unwrap();
    let token = server.token(&server.amir, "personal", None);

    assert_eq!(catalog[0]["available"], true);
    assert_eq!(token.status(), 200);
}

#[test]
fn connected_status_json_preserves_server_usage_and_failed_local_duplicate() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    local_profile(home.path(), "personal");
    let retired = local_profile(home.path(), "retired");
    store::atomic_write(&retired.join(".central-transfer.json"), b"{}").unwrap();

    let output = server.cli(home.path(), &["status", "--json"]);

    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    let age = document["accounts"][0]["usage_age_seconds"]
        .as_u64()
        .unwrap();
    assert!(output.status.success() && age < 60, "{output:?}");
    assert_eq!(
        document,
        json!({
        "version":2,"fleet_pace_points":null,"accounts":[
            {"alias":"personal","label":"Personal","plan":"pro","source":"server","state":"server",
             "primary_used_percent":0.0,"secondary_used_percent":37.0,"pace_points":null,"elapsed_percent":null,
             "primary_window_seconds":18000,"secondary_window_seconds":604800,
             "primary_resets_at":"2100-01-01T00:00:00Z","secondary_resets_at":"2100-01-01T00:00:00Z",
             "resets_at":"2100-01-01T00:00:00Z","resets_banked":null,"resets_redeemable":null,"resets_next_expiry":null,"billing_class":"rate_limited","credits":{"has_credits":false,"unlimited":false,"balance":"0","overage_limit_reached":false},"error":null,"usage_age_seconds":age,"usage_stale":false},
            {"alias":"personal","label":null,"plan":null,"source":"local","state":"local","pace_points":null,"elapsed_percent":null,
             "primary_used_percent":null,"secondary_used_percent":null,
             "primary_window_seconds":null,"secondary_window_seconds":null,
             "primary_resets_at":null,"secondary_resets_at":null,
             "resets_at":null,"resets_banked":null,"resets_redeemable":null,"resets_next_expiry":null,"billing_class":"unknown","error":"credentials unavailable","usage_age_seconds":null,"usage_stale":null}
        ]})
    );
}

#[test]
fn connected_status_json_keeps_fresh_usage_error_field_null() {
    let (_, output) = automatic_reset_attempt(
        &["status", "--json"],
        "pro",
        25.0,
        Some("fresh-usage-error"),
    );
    assert!(output.status.success(), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    let row = &document["accounts"][0];
    assert_eq!(row["usage_stale"], false);
    assert_eq!(row.get("error"), Some(&Value::Null));
    assert!((row["pace_points"].as_f64().unwrap() + 40.0).abs() < 0.01);
}

#[test]
fn status_json_from_an_old_server_keeps_window_durations_unknown() {
    // This protocol fixture omits duration fields, like an older account server.
    let (_, output) = automatic_reset_attempt(&["status", "--json"], "pro", 25.0, None);
    assert!(output.status.success(), "{output:?}");
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();
    let row = &document["accounts"][0];
    assert_eq!(row.get("primary_window_seconds"), Some(&Value::Null));
    assert_eq!(row.get("secondary_window_seconds"), Some(&Value::Null));
    assert_eq!(row.get("primary_resets_at"), Some(&Value::Null));
    assert_eq!(row["secondary_resets_at"], "2033-05-18T03:33:20Z");
    assert_eq!(row["resets_at"], row["secondary_resets_at"]);
    assert_eq!(row["primary_used_percent"], 25.0);
    assert_eq!(row["secondary_used_percent"], 10.0);
    assert_eq!(row.get("pace_points"), Some(&Value::Null));
    assert_eq!(row.get("elapsed_percent"), Some(&Value::Null));
    assert_eq!(document.get("fleet_pace_points"), Some(&Value::Null));
}

#[test]
fn connected_status_table_reports_pace_and_fleet_and_hides_empty_pace() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-weekly").unwrap();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    local_profile(home.path(), "broken");

    let output = server.cli(home.path(), &["status"]);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("Pace") && stdout.contains("Fleet"),
        "{stdout}"
    );
    assert_eq!(stdout.matches("-13 behind").count(), 2, "{stdout}");
    assert!(
        stdout
            .lines()
            .any(|line| line.contains("broken") && !line.contains("ahead")),
        "{stdout}"
    );

    let (_, output) = automatic_reset_attempt(&["status"], "pro", 25.0, None);
    assert!(output.status.success(), "{output:?}");
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        !stdout.contains("Pace") && !stdout.contains("Fleet"),
        "{stdout}"
    );
}

#[test]
fn connected_list_json_returns_empty_catalog_without_prose() {
    let server = Server::start();
    let home = server.connected_home();

    let output = server.cli(home.path(), &["list", "--json"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"version":2,"accounts":[],"fleet_pace_points":null})
    );
}

#[test]
fn connected_status_json_keeps_unavailable_accounts() {
    let server = Server::start();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    store::atomic_write(&server.root.path().join("mode"), b"refresh-reused").unwrap();

    assert_eq!(server.token(&server.amir, "personal", None).status(), 503);
    let output = server.cli(home.path(), &["status", "--json"]);
    let document: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(document["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(
        (
            &document["accounts"][0]["state"],
            &document["accounts"][0]["error"]
        ),
        (&json!("unavailable"), &json!("account unavailable"))
    );
}

#[test]
fn connected_status_json_filter_matches_the_table() {
    let server = Server::start();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    local_profile(home.path(), "broken");

    let output = server.cli(home.path(), &["status", "--json", "--usage-based"]);

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout).unwrap(),
        json!({"version":2,"accounts":[],"fleet_pace_points":null})
    );
}

#[test]
fn b8_status_json_reports_stale_usage_without_disabling_the_account() {
    let mut server = Server::start();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    server.stop();
    server.restart();
    let home = server.connected_home();

    let output = server.cli(home.path(), &["status", "--json"]);
    let row = serde_json::from_slice::<Value>(&output.stdout).unwrap()["accounts"][0].clone();

    assert!(output.status.success());
    assert_eq!(
        (
            row["state"].clone(),
            row["usage_stale"].clone(),
            row["usage_age_seconds"].clone()
        ),
        (json!("server"), json!(true), Value::Null)
    );
    assert_eq!(row["error"], "catalog_usage_failed");
    assert_eq!(row.get("pace_points"), Some(&Value::Null));
    assert_eq!(row.get("elapsed_percent"), Some(&Value::Null));
}

#[test]
fn statusline_status_json_populates_only_the_active_server_account() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "personal", "server-login", "server-seat");
    let home = server.connected_home();
    assert!(
        server
            .cli(home.path(), &["use", "personal"])
            .status
            .success()
    );

    let status = server.cli(home.path(), &["status", "--json"]);
    let line = server.cli(home.path(), &["statusline"]);

    assert!(status.status.success());
    assert!(String::from_utf8_lossy(&line.stdout).starts_with("Personal 63% wk · "));
    assert!(line.stderr.is_empty());
}

#[test]
fn reset_redemption_rejects_another_company_users_account() {
    let server = Server::start();
    server.import(&server.amir, "personal", "amir-login", "amir-seat");
    let response = server
        .http
        .post(format!("{}/v1/resets/redeem", server.url))
        .bearer_auth(&server.alex)
        .json(&json!({"alias":"personal","redeem_request_id":"wrong-company-user"}))
        .send()
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        response.json::<Value>().unwrap(),
        json!({"error":"account_not_found"})
    );
}

#[test]
fn resets_redeem_command_accepts_an_alias_and_explicit_consent() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["resets", "--redeem", "missing", "--yes"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("profile 'missing' not found"), "{error}");
}

#[test]
fn server_reset_cli_retries_an_ambiguous_response_with_the_same_request_id() {
    server_reset_cli_retry(false);
}

#[test]
fn server_reset_cli_starts_a_new_operation_after_a_terminal_rejection() {
    server_reset_cli_retry(true);
}

fn server_reset_cli_retry(terminal: bool) {
    use std::io::{Read, Write};
    let server = Server::start();
    let home = server.connected_home();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let registration = home.path().join(".codexctl/central/.server.json");
    let mut connection: Value =
        serde_json::from_slice(&std::fs::read(&registration).unwrap()).unwrap();
    connection["server"] = json!(format!("http://{}", listener.local_addr().unwrap()));
    store::atomic_write(&registration, &serde_json::to_vec(&connection).unwrap()).unwrap();
    let requests = std::thread::spawn(move || {
        let mut redemptions = Vec::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(6);
        while std::time::Instant::now() < deadline {
            let Ok((mut stream, _)) = listener.accept() else {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            };
            stream.set_nonblocking(false).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut headers = String::new();
            while !headers.ends_with("\r\n\r\n") {
                if reader.read_line(&mut headers).unwrap() == 0 {
                    break;
                }
            }
            let length = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .and_then(|v| v.parse::<usize>().ok())
                })
                .unwrap_or(0);
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            drop(reader);
            let (status, response) = if headers.starts_with("GET /v1/resets ") {
                (
                    "200 OK",
                    json!({"userId":"amir","accounts":[{"alias":"personal","available":2,"applicable":1,"credits":[]}]}),
                )
            } else {
                assert!(headers.starts_with("POST /v1/resets/redeem "));
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["alias"], "personal");
                assert_eq!(body.as_object().unwrap().len(), 2);
                redemptions.push(body);
                if redemptions.len() == 1 && terminal {
                    (
                        "422 Unprocessable Entity",
                        json!({"error":"reset_rejected"}),
                    )
                } else if redemptions.len() == 1 {
                    ("502 Bad Gateway", json!({"error":"reset_redeem_failed"}))
                } else {
                    (
                        "200 OK",
                        json!({"code":"already_redeemed","windows_reset":1}),
                    )
                }
            };
            let body = response.to_string();
            write!(stream, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
            if redemptions.len() == 2 {
                break;
            }
        }
        redemptions
    });
    let first = server.cli(home.path(), &["resets", "--redeem", "personal", "--yes"]);
    assert!(!first.status.success());
    let retry = server.cli(home.path(), &["resets", "--redeem", "personal", "--yes"]);
    let requests = requests.join().unwrap();
    assert!(
        retry.status.success(),
        "{}",
        String::from_utf8_lossy(&retry.stderr)
    );
    assert_eq!(requests.len(), 2);
    if terminal {
        assert_ne!(
            requests[0]["redeem_request_id"],
            requests[1]["redeem_request_id"]
        );
    } else {
        assert_eq!(requests[0], requests[1]);
    }
}

#[test]
fn server_automatic_reset_requires_reset_approval_and_never_runs_for_explicit_aliases() {
    for (args, plan, used, expected) in [
        (vec!["use", "--allow-resets"], "pro", 100.0, 1),
        (vec!["use"], "pro", 100.0, 0),
        (vec!["use", "--allow-billing"], "pro", 100.0, 0),
        (
            vec!["use", "personal", "--allow-resets", "--allow-billing"],
            "pro",
            100.0,
            0,
        ),
        (vec!["use", "--allow-resets"], "team_usage_based", 100.0, 0),
        (vec!["use", "--allow-resets"], "pro", 20.0, 0),
    ] {
        let (count, _) = automatic_reset_attempt(&args, plan, used, None);
        assert_eq!(count, expected, "{args:?}, {plan}, {used}");
    }
}

fn automatic_reset_attempt(
    args: &[&str],
    plan: &str,
    used: f64,
    fence: Option<&str>,
) -> (usize, std::process::Output) {
    use axum::{
        Json, Router,
        routing::{get, post},
    };
    use std::sync::{Arc, Mutex};
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".codexctl/central");
    let credential = directory.join("device.token");
    store::atomic_write(&credential, b"synthetic-device").unwrap();
    let paths = codexctl::config::Paths::from_home(home.path().to_path_buf());
    let _store_lock = if fence == Some("store") {
        Some(store::lock(&paths).unwrap())
    } else {
        None
    };
    if fence == Some("daemon") {
        store::atomic_write(
            &home.path().join(".codex/app-server-daemon/daemon.pid"),
            &serde_json::to_vec(&json!({"pid": std::process::id()})).unwrap(),
        )
        .unwrap();
    }
    if fence == Some("profile") {
        store::atomic_write(
            &home.path().join(".codex/config.toml"),
            b"profile = 'blocked'\n[profiles.blocked]\nmodel_provider = 'other'\n",
        )
        .unwrap();
    }
    if fence == Some("provider") {
        store::atomic_write(
            &home.path().join(".codex/config.toml"),
            b"[model_providers.codexctl-central]\nname = 'reserved'\n",
        )
        .unwrap();
    }
    if fence == Some("handoff") {
        store::atomic_write(
            &home.path().join(".codex/auth.json"),
            &serde_json::to_vec(&auth("synthetic-login", "synthetic-seat")).unwrap(),
        )
        .unwrap();
    }
    let bin = home.path().join("bin");
    if matches!(
        fence,
        Some("codex" | "codex-stale" | "codex-term" | "codex-hup" | "codex-ignore-hup")
    ) {
        use std::os::unix::fs::PermissionsExt;
        store::atomic_write(
            &directory.join(".native-active.json"),
            &serde_json::to_vec(
                &json!({"home":home.path().join(".codex"),"original_provider":null}),
            )
            .unwrap(),
        )
        .unwrap();
        store::atomic_write(
            &home.path().join(".codex/config.toml"),
            b"model_provider = 'codexctl-central'\n",
        )
        .unwrap();
        store::atomic_write(
            &bin.join("codex"),
            b"#!/bin/sh\nprintf 'current account launched\\n'\n",
        )
        .unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        if let Some(signal) = match fence {
            Some("codex-term") => Some("TERM"),
            Some("codex-hup" | "codex-ignore-hup") => Some("HUP"),
            _ => None,
        } {
            let child_signal = if fence == Some("codex-ignore-hup") {
                "kill -HUP \"$$\"\n"
            } else {
                ""
            };
            store::atomic_write(
                &bin.join("codex"),
                format!("#!/bin/sh\n{child_signal}kill -{signal} \"$PPID\"\nsleep 0.2\n")
                    .as_bytes(),
            )
            .unwrap();
            std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
    }
    let received = Arc::new(Mutex::new(Vec::<Value>::new()));
    let requests = received.clone();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let listener = runtime
        .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
        .unwrap();
    let server = format!("http://{}", listener.local_addr().unwrap());
    store::atomic_write(
        &directory.join(".server.json"),
        &serde_json::to_vec(
            &json!({"server":server,"token_file":credential,"user_id":"synthetic-user"}),
        )
        .unwrap(),
    )
    .unwrap();
    let mut account = json!({"userId":"synthetic-user","alias":"personal","label":null,"accountId":"synthetic-seat","plan":plan,"billingClass":if used < 100.0 { "rate_limited" } else { "unknown" },"primaryUsed":used,"secondaryUsed":10.0,"resetsAt":2000000000,"available":true,"usageScore":if used < 100.0 { 20.0 } else { 600.0 },"usageStale":fence == Some("codex-stale")});
    if fence == Some("fresh-usage-error") {
        account["usageError"] = json!("previous refresh failed");
        account["secondaryWindowSeconds"] = json!(604800);
        account["resetsAt"] = json!(chrono::Utc::now().timestamp() + 302400);
    }
    let token_auth = auth("synthetic-login", "synthetic-seat");
    let token = json!({"userId":"synthetic-user","accessToken":token_auth["tokens"]["access_token"],"chatgptAccountId":"synthetic-seat","chatgptPlanType":plan,"revision":"synthetic-revision","billingClass":"unknown","nativeRoutingSupported":true});
    let token_calls = Arc::new(Mutex::new(0));
    let settles = fence == Some("settles");
    let successful_reset = settles || fence == Some("never-settles");
    let app = Router::new()
            .route("/v1/token", post(move || async move {
                let mut count = token_calls.lock().unwrap();
                *count += 1;
                let mut token = token;
                if settles && *count >= 3 { token["billingClass"] = json!("rate_limited"); }
                Json(token)
            }))
            .route("/v1/accounts", get(move || async move { Json(json!([account])) }))
            .route("/v1/resets", get(|| async { Json(json!({"userId":"synthetic-user","accounts":[{"alias":"personal","available":1,"applicable":1,"credits":[{"id":"soon","status":"available","expires_at":"2036-07-26T00:00:00Z"}]}]})) }))
            .route("/v1/resets/redeem", post(move |Json(body): Json<Value>| async move {
                requests.lock().unwrap().push(body);
                use axum::response::IntoResponse;
                if successful_reset {
                    Json(json!({"code":"reset","windows_reset":1})).into_response()
                } else { axum::http::StatusCode::BAD_GATEWAY.into_response() }
            }));
    let (stop, stopped) = tokio::sync::oneshot::channel();
    let thread = std::thread::spawn(move || {
        runtime.block_on(async {
            axum::serve(listener, app)
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        })
    });
    let child_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
    if fence == Some("codex-ignore-hup") {
        use std::os::unix::process::CommandExt;
        unsafe {
            command.pre_exec(|| {
                if libc::signal(libc::SIGHUP, libc::SIG_IGN) == libc::SIG_ERR {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    let output = command
        .env("HOME", home.path())
        .env("PATH", child_path)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .args(args)
        .output()
        .unwrap();
    stop.send(()).unwrap();
    thread.join().unwrap();
    let count = received.lock().unwrap().len();
    (count, output)
}

#[test]
fn b30_billing_approval_does_not_auto_select_exhausted_or_usage_based_accounts() {
    for (plan, used) in [("pro", 100.0), ("team_usage_based", 20.0)] {
        let (resets, output) =
            automatic_reset_attempt(&["use", "--allow-billing"], plan, used, None);
        assert!(!output.status.success(), "selected {plan} at {used}% usage");
        assert_eq!(resets, 0);
    }
}

#[test]
fn automatic_reset_waits_for_all_local_activation_fences() {
    for fence in ["profile", "store", "handoff", "provider", "daemon"] {
        let (count, output) =
            automatic_reset_attempt(&["use", "--allow-resets"], "pro", 100.0, Some(fence));
        assert!(!output.status.success());
        assert_eq!(
            count,
            0,
            "spent before {fence} refusal: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

#[test]
fn local_reset_does_not_contact_a_configured_unavailable_account_server() {
    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".codexctl");
    store::atomic_write(&directory.join("central/.server.json"), &serde_json::to_vec(&json!({"server":"http://127.0.0.1:1","token_file":directory.join("central/device.token"),"user_id":"synthetic-user"})).unwrap()).unwrap();
    store::atomic_write(&directory.join("central/device.token"), b"synthetic-device").unwrap();
    store::atomic_write(
        &directory.join("profiles/local/meta.json"),
        br#"{"alias":"local","saved_at":"2036-01-01"}"#,
    )
    .unwrap();
    store::atomic_write(&directory.join("profiles/local/auth.json"), b"{}").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("HOME", home.path())
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .args(["reset", "local", "--yes"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("access_token"),
        "local auth validation should run: {error}"
    );
    assert!(!error.contains("account server"), "{error}");
}

#[test]
fn automatic_reset_rechecks_included_usage_and_reports_a_spend_before_a_lag_refusal() {
    for (mode, success) in [("settles", true), ("never-settles", false)] {
        let (count, output) =
            automatic_reset_attempt(&["use", "--allow-resets"], "pro", 100.0, Some(mode));
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(count, 1, "{error}");
        assert_eq!(output.status.success(), success, "{mode}: {error}");
        if !success {
            assert!(error.contains("a reset was redeemed"), "{error}");
            assert!(error.contains("without --allow-resets"), "{error}");
        }
    }
}

#[test]
fn dashboard_requires_company_browser_sign_in() {
    let issuer = EnrollmentServer::start(company_identity());
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    for credential in [None, Some(issuer.server.amir.as_str())] {
        let mut request = http.get(format!("{}/accounts/data", issuer.server.url));
        if let Some(token) = credential {
            request = request.bearer_auth(token);
        }
        let response = request.send().unwrap();
        assert_eq!(response.status(), 401);
    }
    let page = http
        .get(format!("{}/accounts", issuer.server.url))
        .send()
        .unwrap();
    assert_eq!(page.status(), 303);
    assert_eq!(page.headers()["location"], "/accounts/sign-in");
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

#[test]
fn dashboard_snapshot_is_scoped_secret_free_and_preserves_unknown_windows() {
    let issuer = EnrollmentServer::start(company_identity());
    let token = issuer.enrolled_token();
    store::atomic_write(
        &issuer.server.root.path().join("mode"),
        b"dashboard-unknown",
    )
    .unwrap();
    assert_eq!(
        issuer
            .server
            .import(&token, "mine", "my-login", "private-workspace")
            .status(),
        200
    );
    assert_eq!(
        issuer
            .server
            .import(
                &issuer.server.alex,
                "not-mine",
                "other-login",
                "other-workspace"
            )
            .status(),
        200
    );
    let cookie = issuer.dashboard_cookie();
    let response = issuer
        .server
        .http
        .get(format!("{}/accounts/data?user=alex", issuer.server.url))
        .header("cookie", &cookie)
        .send()
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let body = response.text().unwrap();
    for secret in [
        &token,
        issuer.server.alex.as_str(),
        "synthetic-refresh",
        "private-workspace",
        "other-workspace",
        "not-mine",
        "alex-laptop",
        "access_token",
        "refresh_token",
        "token_hash",
        "synthetic-company-access",
    ] {
        assert!(!body.contains(secret));
    }
    let data: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(data["version"], 1);
    assert_eq!(data["accounts"].as_array().unwrap().len(), 1);
    let account = &data["accounts"][0];
    assert_eq!(account["alias"], "mine");
    assert_eq!(account["label"], "Personal");
    assert_eq!(account["state"], "available");
    assert_eq!(account["primary"]["used_percent"], 15.0);
    assert_eq!(account["primary"]["left_percent"], 85.0);
    assert!(account["primary"].get("window_seconds").unwrap().is_null());
    assert!(
        account["secondary"]
            .get("window_seconds")
            .unwrap()
            .is_null()
    );
    assert!(account["banked_resets"].get("count").unwrap().is_null());
    assert!(account["usage_age_seconds"].as_u64().unwrap() < 10);
    assert_eq!(data["machines"].as_array().unwrap().len(), 1);
    assert!(
        data["machines"][0]["name"]
            .as_str()
            .unwrap()
            .starts_with("Amir MacBook")
    );
    assert_eq!(data["machines"][0]["status"], "registered");
    assert!(data["machines"][0].get("last_seen_at").unwrap().is_null());
    assert!(data["machines"][0].get("last_used_alias").is_none());
    // Existing sessions lose access immediately when the company user is disabled.
    let user = central::managed::users(&issuer.server.root.path().join("state"))
        .unwrap()
        .into_iter()
        .find(|u| u.id != "amir" && u.id != "alex")
        .unwrap();
    central::managed::set_user(&issuer.server.root.path().join("state"), &user.id, false).unwrap();
    for path in ["/accounts", "/accounts/data"] {
        assert_eq!(
            issuer
                .server
                .http
                .get(format!("{}{path}", issuer.server.url))
                .header("cookie", &cookie)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
}

#[test]
fn dashboard_connect_command_uses_configured_origin_not_request_headers() {
    let issuer = EnrollmentServer::start(company_identity());
    let without_sso = Server::start();
    for (server, configured) in [
        (&issuer.server, issuer.server.url.as_str()),
        (&without_sso, "http://127.0.0.1:8787"),
    ] {
        let response = server
            .http
            .get(format!("{}/", server.url))
            .header("host", "untrusted.example")
            .header("forwarded", "host=untrusted.example;proto=https")
            .header("x-forwarded-host", "untrusted.example")
            .send()
            .unwrap();
        assert_eq!(response.status(), 200);
        let html = response.text().unwrap();
        let command = html
            .split("id=\"connect-command\">")
            .nth(1)
            .unwrap()
            .split("</code>")
            .next()
            .unwrap();
        assert!(
            command.contains(configured),
            "connect command must target the configured server: {command}"
        );
        assert!(!command.contains("staging.plat.sm-svc.com"));
        assert!(!command.contains("untrusted.example"));
    }
}

#[test]
fn dashboard_root_is_public_without_account_data_and_redirects_signed_in_browsers() {
    let issuer = EnrollmentServer::start(company_identity());
    issuer.server.import(
        &issuer.server.amir,
        "private-alias",
        "private-login",
        "private-seat",
    );
    let response = issuer
        .server
        .http
        .get(format!("{}/", issuer.server.url))
        .send()
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let html = response.text().unwrap();
    assert!(html.contains("Sign in with company SSO"));
    assert!(html.contains("brew install sawmills/tap/codexctl"));
    assert!(html.contains("sha256sum --check"));
    for private in [
        "private-alias",
        "private-login",
        "private-seat",
        "amir-laptop",
        "synthetic-refresh",
    ] {
        assert!(!html.contains(private));
    }
    let cookie = issuer.dashboard_cookie();
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = http
        .get(format!("{}/", issuer.server.url))
        .header("cookie", cookie)
        .send()
        .unwrap();
    assert_eq!(response.status(), 303);
    assert_eq!(response.headers()["location"], "/accounts");
}

#[test]
fn dashboard_disabled_session_can_view_public_landing_but_not_accounts() {
    let issuer = EnrollmentServer::start(company_identity());
    let cookie = issuer.dashboard_cookie();
    let state = issuer.server.root.path().join("state");
    let user = central::managed::users(&state)
        .unwrap()
        .into_iter()
        .find(|u| u.id != "amir" && u.id != "alex")
        .unwrap();
    central::managed::set_user(&state, &user.id, false).unwrap();
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let response = http
        .get(format!("{}/", issuer.server.url))
        .header("cookie", &cookie)
        .send()
        .unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let html = response.text().unwrap();
    assert!(html.contains("Sign in with company SSO"));
    assert!(html.contains("id=\"connect-command\""));
    assert!(!html.contains(&user.email));
    for path in ["/accounts", "/accounts/data"] {
        assert_eq!(
            http.get(format!("{}{path}", issuer.server.url))
                .header("cookie", &cookie)
                .send()
                .unwrap()
                .status(),
            403
        );
    }
}

#[test]
fn dashboard_pages_pin_bundled_assets_and_contain_no_credentials() {
    use base64::engine::general_purpose::STANDARD;
    use sha2::{Digest, Sha256};
    let issuer = EnrollmentServer::start(company_identity());
    let cookie = issuer.dashboard_cookie();
    for (path, filename) in [("/", "landing.html"), ("/accounts", "accounts.html")] {
        let mut request = issuer
            .server
            .http
            .get(format!("{}{path}", issuer.server.url));
        if path == "/accounts" {
            request = request.header("cookie", &cookie);
        }
        let response = request.send().unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["referrer-policy"], "same-origin");
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let html = response.text().unwrap();
        let footer = html
            .split("<footer")
            .nth(1)
            .unwrap()
            .split("</footer>")
            .next()
            .unwrap();
        assert!(
            footer.contains(&format!("codexctl v{}", env!("CARGO_PKG_VERSION"))),
            "footer must follow the binary build version"
        );
        assert!(!footer.contains("<!-- VERSION -->"));
        for tag in ["style", "script"] {
            let asset = html
                .split(&format!("<{tag}>"))
                .nth(1)
                .unwrap()
                .split(&format!("</{tag}>"))
                .next()
                .unwrap();
            assert!(csp.contains(&format!(
                "{tag}-src 'sha256-{}'",
                STANDARD.encode(Sha256::digest(asset))
            )));
        }
        assert!(csp.contains("default-src 'none'"));
        assert!(csp.contains("frame-ancestors 'none'"));
        assert!(!csp.contains("unsafe-inline"));
        for secret in [
            &cookie,
            "synthetic-company-client-secret",
            "synthetic-company-access",
            "synthetic-refresh",
            "token_hash",
        ] {
            assert!(!html.contains(secret));
        }
        if let Ok(directory) = std::env::var("B16_RENDER_DIR") {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(std::path::Path::new(&directory).join(filename), html).unwrap();
            std::fs::write(
                std::path::Path::new(&directory).join(format!("{filename}.csp")),
                csp,
            )
            .unwrap();
        }
    }
}

#[test]
fn dashboard_v3_serves_rendered_accounts_and_same_origin_fonts() {
    let issuer = EnrollmentServer::start(company_identity());
    let token = issuer.enrolled_token();
    assert_eq!(
        issuer
            .server
            .import(&token, "studio", "login", "seat")
            .status(),
        200
    );
    let cookie = issuer.dashboard_cookie();
    for path in ["/accounts", "/accounts/data"] {
        let response = issuer
            .server
            .http
            .get(format!("{}{path}", issuer.server.url))
            .header("cookie", &cookie)
            .header("accept", "text/html")
            .send()
            .unwrap();
        assert_eq!(response.status(), 200);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html")
        );
        let html = response.text().unwrap();
        assert!(
            html.contains("codexctl use studio"),
            "recommendation must be server rendered"
        );
        assert!(
            !html.contains("/accounts/machines/revoke"),
            "file-mode dashboards keep action buttons hidden"
        );
        assert!(html.contains("All accounts"));
        assert!(html.contains("Needs attention"));
        assert!(!html.contains("synthetic-refresh"));
    }
    let json: Value = issuer
        .server
        .http
        .get(format!("{}/accounts/data", issuer.server.url))
        .header("cookie", &cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(json["accounts"][0]["routing_refused"], false);
    store::atomic_write(
        &issuer.server.root.path().join("mode"),
        b"routing-policy-missing",
    )
    .unwrap();
    assert_eq!(issuer.server.token(&token, "studio", None).status(), 409);
    let refused: Value = issuer
        .server
        .http
        .get(format!("{}/accounts/data", issuer.server.url))
        .header("cookie", &cookie)
        .send()
        .unwrap()
        .json()
        .unwrap();
    assert_eq!(refused["accounts"][0]["routing_refused"], true);
    let refused = issuer
        .server
        .http
        .get(format!("{}/accounts", issuer.server.url))
        .header("cookie", &cookie)
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(refused.contains("Routing refused"));
    assert!(!refused.contains("codexctl login studio"));
    for name in ["instrument-sans", "jetbrains-mono"] {
        let response = issuer
            .server
            .http
            .get(format!("{}/assets/fonts/{name}.woff2", issuer.server.url))
            .send()
            .unwrap();
        assert_eq!(response.status(), 200);
        assert_eq!(response.headers()["content-type"], "font/woff2");
        assert!(response.bytes().unwrap().starts_with(b"wOF2"));
    }
}

#[test]
fn dashboard_v3_enrollment_and_landing_render_for_browser_checks() {
    let issuer =
        EnrollmentServer::start(json!({"sub":"fixture-engineer","email":"engineer@sawmills.ai"}));
    let challenge = issuer.challenge();
    let approval = issuer.browser(challenge["verificationUrl"].as_str().unwrap());
    let approval_csp = approval.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let approval = approval.text().unwrap();
    assert!(approval.contains("Code shown in your terminal"));
    assert!(approval.contains("method=\"post\" action=\"/auth/approve\""));
    let connected = issuer.approve(&approval);
    let connected_csp = connected.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let connected = connected.text().unwrap();
    assert!(connected.contains("is connected"));
    assert!(connected.contains("codexctl migrate"));
    let landing = issuer
        .server
        .http
        .get(format!("{}/", issuer.server.url))
        .send()
        .unwrap();
    let landing_csp = landing.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    let landing = landing.text().unwrap();
    if let Ok(directory) = std::env::var("B22_RENDER_DIR") {
        std::fs::create_dir_all(&directory).unwrap();
        for (name, html, csp) in [
            ("approval", approval, approval_csp),
            ("connected", connected, connected_csp),
            ("landing", landing, landing_csp),
        ] {
            // The one-time synthetic approval is already consumed above.
            std::fs::write(
                std::path::Path::new(&directory).join(format!("{name}.html")),
                html,
            )
            .unwrap();
            std::fs::write(
                std::path::Path::new(&directory).join(format!("{name}.html.csp")),
                csp,
            )
            .unwrap();
        }
    }
}

#[test]
fn dashboard_sign_in_errors_get_a_page_in_a_browser_and_json_elsewhere() {
    let accept = "text/html,application/xhtml+xml,*/*;q=0.8";
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    // A server without company SSO refuses to start a sign-in.
    let server = Server::start();
    let page = http
        .get(format!("{}/accounts/sign-in", server.url))
        .header("accept", accept)
        .send()
        .unwrap();
    assert_eq!(page.status(), 503);
    assert!(page.text().unwrap().contains("Something went wrong"));
    let api = http
        .get(format!("{}/accounts/sign-in", server.url))
        .send()
        .unwrap();
    assert_eq!(api.status(), 503);
    assert_eq!(api.text().unwrap(), r#"{"error":"sso_unavailable"}"#);
    // A callback without this browser's login cookie offers a new dashboard sign-in.
    let issuer = EnrollmentServer::start(company_identity());
    let start = http
        .get(format!("{}/accounts/sign-in", issuer.server.url))
        .send()
        .unwrap();
    let authorize = http
        .get(start.headers()["location"].to_str().unwrap())
        .send()
        .unwrap();
    let callback = http
        .get(authorize.headers()["location"].to_str().unwrap())
        .header("accept", accept)
        .send()
        .unwrap();
    assert_eq!(callback.status(), 401);
    let html = callback.text().unwrap();
    assert!(
        html.contains("This browser did not start this sign-in"),
        "{html}"
    );
    assert!(html.contains("href=\"/accounts/sign-in\""));
}

#[test]
fn dashboard_sign_in_refuses_a_callback_from_another_browser() {
    let issuer = EnrollmentServer::start(company_identity());
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let start = http
        .get(format!("{}/accounts/sign-in", issuer.server.url))
        .send()
        .unwrap();
    let authorize = http
        .get(start.headers()["location"].to_str().unwrap())
        .send()
        .unwrap();
    let url = authorize.headers()["location"].to_str().unwrap();
    let callback = http.get(url).send().unwrap();
    assert_eq!(callback.status(), 401);
    assert!(callback.headers().get("set-cookie").is_none());
    let replay = http
        .get(url)
        .header(
            "cookie",
            start.headers()["set-cookie"]
                .to_str()
                .unwrap()
                .split(';')
                .next()
                .unwrap(),
        )
        .send()
        .unwrap();
    assert_eq!(replay.status(), 400);
}

#[test]
fn dashboard_machine_activity_tracks_only_successful_token_delivery_with_user_isolation() {
    let issuer = EnrollmentServer::start(company_identity());
    let token = issuer.enrolled_token();
    assert_eq!(
        issuer
            .server
            .import(&token, "studio", "studio-login", "studio-seat")
            .status(),
        200
    );
    assert_eq!(
        issuer
            .server
            .import(&token, "build", "build-login", "build-seat")
            .status(),
        200
    );
    issuer.server.import(
        &issuer.server.alex,
        "alex-private",
        "alex-login",
        "alex-seat",
    );
    let cookie = issuer.dashboard_cookie();
    let data = || {
        issuer
            .server
            .http
            .get(format!("{}/accounts/data", issuer.server.url))
            .header("cookie", &cookie)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    assert!(data()["machines"][0]["last_seen_at"].is_null());
    let first = issuer.server.token(&token, "STUDIO", None);
    assert_eq!(first.status(), 200);
    let credentials: Value = first.json().unwrap();
    let delivered = data();
    assert_eq!(delivered["machines"][0]["last_used_alias"], "studio");
    assert!(
        delivered["machines"][0]["last_seen_at"].as_i64().unwrap()
            >= chrono::Utc::now().timestamp() - 10
    );
    issuer
        .server
        .token(&issuer.server.alex, "alex-private", None);
    assert_eq!(issuer.server.token(&token, "missing", None).status(), 404);
    assert_eq!(data()["machines"][0]["last_used_alias"], "studio");
    assert_eq!(issuer.server.token(&token, "build", None).status(), 200);
    let latest = data();
    assert_eq!(latest["machines"][0]["last_used_alias"], "build");
    assert_eq!(latest["machines"].as_array().unwrap().len(), 1);
    let text = latest.to_string();
    for secret in [
        credentials["accessToken"].as_str().unwrap(),
        &token,
        &issuer.server.alex,
        "alex-private",
        "alex-laptop",
        "studio-seat",
        "synthetic-refresh",
    ] {
        assert!(!text.contains(secret));
    }
}

#[test]
fn dashboard_identity_and_sign_out_are_scoped_to_the_browser_session() {
    let issuer = EnrollmentServer::start(company_identity());
    let cookie = issuer.dashboard_cookie();
    let other_session = issuer.dashboard_cookie();
    let http = reqwest::blocking::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap();
    let snapshot = || {
        http.get(format!("{}/accounts/data", issuer.server.url))
            .header("cookie", &cookie)
            .send()
            .unwrap()
    };
    let data: Value = snapshot().json().unwrap();
    assert_eq!(data["identity"]["email"], "amir@sawmills.ai");
    let public = http
        .get(format!("{}/", issuer.server.url))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(!public.contains("amir@sawmills.ai"));
    assert_eq!(
        http.get(format!("{}/accounts/sign-out", issuer.server.url))
            .header("cookie", &cookie)
            .send()
            .unwrap()
            .status(),
        405
    );
    for origin in [None, Some("https://unrelated.example")] {
        let mut request = http
            .post(format!("{}/accounts/sign-out", issuer.server.url))
            .header("cookie", &cookie);
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        assert_eq!(request.send().unwrap().status(), 403);
        assert_eq!(snapshot().status(), 200);
    }
    let signed_out = http
        .post(format!("{}/accounts/sign-out", issuer.server.url))
        .header("cookie", &cookie)
        .header("origin", &issuer.server.url)
        .send()
        .unwrap();
    assert_eq!(signed_out.status(), 303);
    assert_eq!(signed_out.headers()["location"], "/");
    assert_eq!(signed_out.headers()["cache-control"], "no-store");
    assert!(
        signed_out.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .contains("Max-Age=0")
    );
    assert_eq!(snapshot().status(), 401);
    assert_eq!(
        http.get(format!("{}/accounts/data", issuer.server.url))
            .header("cookie", other_session)
            .send()
            .unwrap()
            .status(),
        200
    );
}

// B21's public CLI seams; these regressions are prepared before B17 merges.
#[test]
fn automatic_launch_refuses_when_account_selection_fails() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before = std::fs::read(&pointer).unwrap();
    let bin = home.path().join("bin/codex");
    store::atomic_write(&bin, b"#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    // An unreadable registration must not silently reuse the active account.
    store::atomic_write(
        &home.path().join(".codexctl/central/.server.json"),
        b"invalid",
    )
    .unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("HOME", home.path())
        .env("PATH", bin.parent().unwrap())
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .arg("codex")
        .output()
        .unwrap();
    assert!(
        !output.status.success(),
        "launched despite failed selection"
    );
    assert_eq!(std::fs::read(pointer).unwrap(), before);
}

#[test]
fn relay_configuration_preserves_symlinked_config_and_permissions() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let relay = relay_fixture::TestRelay::start(home.path());
    let relay_url = format!("http://{}/backend-api/codex", relay.address);
    let config = home.path().join(".codex/config.toml");
    let target = home.path().join("dotfiles-config.toml");
    std::fs::rename(&config, &target).unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&target, &config).unwrap();
    for (args, expected) in [
        (
            vec!["relay", "enable", "--listen", relay.address.as_str()],
            relay_url.as_str(),
        ),
        (
            vec!["relay", "disable"],
            "https://chatgpt.com/backend-api/codex",
        ),
    ] {
        let result = server.cli(home.path(), &args);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(
            std::fs::symlink_metadata(&config)
                .unwrap()
                .file_type()
                .is_symlink(),
            "relay configuration must preserve the operator's config symlink"
        );
        assert_eq!(std::fs::read_link(&config).unwrap(), target);
        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o640
        );
        let document: toml_edit::DocumentMut =
            std::fs::read_to_string(&target).unwrap().parse().unwrap();
        assert_eq!(
            document["model_providers"]["codexctl-central"]["base_url"].as_str(),
            Some(expected)
        );
    }
}

#[test]
fn interrupted_relay_configuration_recovers_on_the_next_account_launch() {
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let relay = relay_fixture::TestRelay::start(home.path());
    let relay_url = format!("http://{}/backend-api/codex", relay.address);
    let setting = home.path().join(".codexctl/relay.json");
    // Force the second atomic replacement to fail after the provider write.
    std::fs::create_dir(&setting).unwrap();
    let enabled = server.cli(
        home.path(),
        &["relay", "enable", "--listen", &relay.address],
    );
    assert!(!enabled.status.success());
    std::fs::remove_dir(&setting).unwrap();
    // A new process must finish the durable transaction before selecting a route.
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let saved: Value = serde_json::from_slice(&std::fs::read(setting).unwrap()).unwrap();
    assert_eq!(saved["listen"], relay.address);
    let config: toml_edit::DocumentMut =
        std::fs::read_to_string(home.path().join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    assert_eq!(
        config["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some(relay_url.as_str())
    );
    assert!(
        config["model_providers"]["codexctl-central"]["http_headers"]
            .as_inline_table()
            .unwrap()
            .is_empty(),
        "the rotating active helper cannot carry a static account label"
    );
    assert!(!home.path().join(".codexctl/relay.pending.json").exists());
}

#[test]
fn explicit_pin_preserves_a_signal_from_the_child() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), b"#!/bin/sh\nkill -TERM $$\n").unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["codex", "--account", "lane", "exec", "synthetic prompt"])
        .env("HOME", home.path())
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert_eq!(launched.status.code(), Some(128 + libc::SIGTERM));
}

#[test]
fn explicit_pinned_capacity_stop_is_reported_once_without_switching_accounts() {
    pinned_capacity_receipt("json");
}

#[test]
fn explicit_pinned_capacity_stop_from_real_codex_tui_is_reported_once() {
    pinned_capacity_receipt("tui");
}

#[test]
fn explicit_pinned_historical_redraw_cannot_confirm_a_current_turn() {
    pinned_capacity_receipt("historical");
}

#[test]
fn explicit_pinned_completion_survives_a_later_turn_success() {
    pinned_capacity_receipt("laterturn");
}

#[test]
fn explicit_pinned_missing_native_state_is_visible_without_changing_launch_status() {
    pinned_capacity_receipt("missingstate");
}

#[test]
fn explicit_pinned_startup_native_state_race_does_not_emit_unconfirmed_stop() {
    pinned_capacity_receipt("startup_race");
}

#[test]
fn explicit_pinned_nonmatching_native_state_report_is_ignored() {
    pinned_capacity_receipt("nonmatching");
}

#[test]
#[ignore = "manual installed Codex protocol proof; set SAW13482_REAL_CODEX to the native binary"]
fn explicit_pinned_real_native_capacity_completion() {
    assert!(std::env::var_os("SAW13482_REAL_CODEX").is_some());
    pinned_capacity_receipt("realnative");
}

fn pinned_capacity_receipt(presentation: &str) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    server.import(&server.amir, "other", "other-login", "other-seat");
    let home = server.connected_home();
    store::ensure_private_dir(&home.path().join(".codexctl")).unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
    upstream.set_nonblocking(true).unwrap();
    let total_requests = match presentation {
        "laterturn" => 6,
        "realnative" => 16,
        _ => 5,
    };
    let real_native = presentation == "realnative";
    let requests = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut paths = Vec::new();
        let mut response_posts = 0;
        for index in 0..total_requests {
            let mut socket = loop {
                match upstream.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline, "missing native retry");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            assert!(
                !headers
                    .to_ascii_lowercase()
                    .contains("x-codexctl-launch-id")
            );
            let mut body = vec![0; length];
            paths.push(
                headers
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            reader.read_exact(&mut body).unwrap();
            let is_get = headers.starts_with("GET ");
            let body: &[u8] = if real_native && is_get {
                br#"{"models":[]}"#
            } else {
                br#"{"error":{"code":"server_is_overloaded","message":"Selected model is at capacity. Please try a different model."}}"#
            };
            let status = if (real_native && !is_get) || (!real_native && index < 3) {
                "503 Service Unavailable"
            } else {
                "200 OK"
            };
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            socket.write_all(body).unwrap();
            if real_native && !is_get {
                response_posts += 1;
                if response_posts == 3 {
                    break;
                }
            }
        }
        paths
    });
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = port.local_addr().unwrap().to_string();
    drop(port);
    let relay = relay_fixture::TestRelay::start_upstream(home.path(), &address, &upstream_url);
    let enabled = server.cli(
        home.path(),
        &["relay", "enable", "--listen", &relay.address],
    );
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    if presentation == "realnative" {
        let path = home.path().join(".codex/config.toml");
        let mut config: toml_edit::DocumentMut = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .parse()
            .unwrap();
        config["model_providers"]["codexctl-central"]["request_max_retries"] = toml_edit::value(2);
        config["model_providers"]["codexctl-central"]["stream_max_retries"] = toml_edit::value(0);
        store::atomic_write(&path, config.to_string().as_bytes()).unwrap();
    }
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, hashlib, hmac, json, os, re, sqlite3, sys, time, urllib.error, urllib.request
from pathlib import Path
values = dict(arg.split('=', 1) for arg in sys.argv[1:] if arg.startswith('model_providers.codexctl-central.') and '=' in arg)
url = json.loads(values['model_providers.codexctl-central.base_url']) + '/responses'
headers = dict(re.findall(r'([A-Za-z-]+)\s*=\s*"([^"]*)"', values['model_providers.codexctl-central.http_headers']))
assert os.environ['CODEXCTL_PINNED_ALIAS'] == 'lane'
connection = Path(os.environ['CODEXCTL_PINNED_CONNECTION'])
assert json.loads(connection.read_text())['alias'] == 'lane'
Path.home().joinpath('connection-path').write_text(str(connection))
thread = '11111111-2222-4333-8444-555555555555'
turn = '11111111-2222-4333-8444-666666666666'
headers['thread-id'] = thread
headers['x-codex-turn-metadata'] = json.dumps({'turn_id':turn,'request_kind':'turn','thread_source':'user'})
native = Path.home() / '.codex'
rollout = native / 'sessions' / 'synthetic.jsonl'
rollout.parent.mkdir(parents=True, exist_ok=True)
with sqlite3.connect(native / 'state_5.sqlite') as db:
    db.execute('CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL)')
    db.execute('INSERT INTO threads VALUES (?, ?)', (thread,str(rollout)))
rollout.write_text('')
if os.environ['PRESENTATION'] == 'missingstate':
    (native / 'state_5.sqlite').rename(native / 'state_6.sqlite')
print('SYNTHETIC-STDERR-WARNING', file=sys.stderr, flush=True)
if os.environ['PRESENTATION'] == 'json':
    print('{"type":"thread.started","thread_id":"11111111-2222-4333-8444-555555555555"}', flush=True)
    print('{"type":"turn.started"}', flush=True)
for _ in range(3):
    try:
        urllib.request.urlopen(urllib.request.Request(url, data=b'{"model":"gpt-6.1-sol"}', headers=headers)).read()
    except urllib.error.HTTPError as error:
        assert error.code == 503
        error.read()
if os.environ['PRESENTATION'] == 'startup_race':
    (native / 'state_5.sqlite').rename(native / 'state_6.sqlite')
    diagnostics = Path.home() / '.codexctl' / 'terminal-capacity.jsonl'
    deadline = time.time() + 2
    while time.time() < deadline and (not diagnostics.exists() or 'native_state_unavailable' not in diagnostics.read_text()):
        time.sleep(0.05)
    assert diagnostics.exists() and 'native_state_unavailable' in diagnostics.read_text()
    (native / 'state_6.sqlite').rename(native / 'state_5.sqlite')
if os.environ['PRESENTATION'] == 'nonmatching':
    receipt = json.dumps({
        'thread_id': '99999999-2222-4333-8444-555555555555',
        'launch_id': headers['X-Codexctl-Launch-Id'],
        'turn_id': '99999999-2222-4333-8444-666666666666',
        'action': 'native_state_unavailable',
    }, separators=(',', ':')).encode()
    identity = next((Path.home() / '.codexctl' / 'relay' / 'identity').glob('v1-*.key')).read_bytes()
    address = url.split('/backend-api', 1)[0].removeprefix('http://')
    mac = hmac.new(identity, b'codexctl-terminal-capacity-v1\0' + address.encode() + b'\0' + receipt, hashlib.sha256).digest()
    signature = base64.urlsafe_b64encode(mac).rstrip(b'=').decode()
    response = urllib.request.urlopen(urllib.request.Request(
        url.split('/backend-api', 1)[0] + '/v1/terminal-capacity',
        data=receipt,
        headers={'content-type': 'application/json', 'x-codexctl-receipt': signature},
    ))
    assert response.status == 204
# Unrelated successful traffic must not clear this thread's pending failure.
urllib.request.urlopen(urllib.request.Request(url, data=b'{}', headers=dict(headers, **{'thread-id':'99999999-2222-4333-8444-555555555555'}))).read()
urllib.request.urlopen(urllib.request.Request(url.replace('/responses','/models'), headers=headers)).read()
if os.environ['PRESENTATION'] == 'laterturn':
    later = dict(headers)
    later['x-codex-turn-metadata'] = json.dumps({'turn_id':'99999999-2222-4333-8444-666666666666','request_kind':'turn','thread_source':'user'})
    urllib.request.urlopen(urllib.request.Request(url, data=b'{}', headers=later)).read()
completion = json.loads(Path(os.environ['COMPLETION']).read_text())
completion['payload']['turn_id'] = turn if os.environ['PRESENTATION'] != 'historical' else '99999999-2222-4333-8444-666666666666'
rollout.write_text(json.dumps(completion) + '\n')
if os.environ['PRESENTATION'] == 'json':
    event = '{"type":"turn.failed","error":{"message":"Selected model is at capacity. Please try a different model."}}'
    print(event, flush=True)
    print(event, flush=True)
else:
    data = json.loads(Path(os.environ['TRANSCRIPT']).read_text())['output'].encode()
    # Long terminal redraws, a tall cursor coordinate and repainting an old
    # error are deliberately irrelevant to authoritative native completion.
    sys.stdout.buffer.write(b'\x1b[75;1H' * 10000)
    for offset in range(0, len(data), 97):
        sys.stdout.buffer.write(data[offset:offset+97]); sys.stdout.buffer.flush()
sys.exit(17)
"##).unwrap();
    if presentation == "realnative" {
        store::atomic_write(
            &bin.join("codex"),
            b"#!/bin/sh\nexec \"$SAW13482_REAL_CODEX\" \"$@\"\n",
        )
        .unwrap();
    }
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args([
            "codex",
            "--account",
            "lane",
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "-m",
            "gpt-6.1-sol",
            "synthetic prompt",
        ])
        .env("HOME", home.path())
        .env("PRESENTATION", presentation)
        .env(
            "COMPLETION",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/capacity-native-completion.json"
            ),
        )
        .env(
            "TRANSCRIPT",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/capacity-terminal-tui.json"
            ),
        )
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert_eq!(
        launched.status.code(),
        Some(if presentation == "realnative" { 1 } else { 17 }),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    let paths = requests.join().unwrap();
    if presentation == "realnative" {
        println!("synthetic native paths: {paths:?}");
    }
    if presentation != "realnative" {
        assert!(String::from_utf8_lossy(&launched.stderr).contains("SYNTHETIC-STDERR-WARNING"));
    }
    assert!(!String::from_utf8_lossy(&launched.stdout).contains("SYNTHETIC-STDERR-WARNING"));
    let expected = if presentation == "historical" { 0 } else { 1 };
    let expected_reason = if presentation == "missingstate" {
        "capacity_unconfirmed"
    } else {
        "capacity"
    };
    let metrics = server
        .http
        .get(format!("http://{}/metrics", relay.address))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains(&format!(
            "codexctl_relay_lane_stops_total{{reason=\"{expected_reason}\"}} {expected}\n"
        )),
        "{metrics}"
    );
    if presentation == "missingstate" {
        assert!(
            metrics.contains("codexctl_relay_capacity_confirm_unavailable_total 1\n"),
            "{metrics}"
        );
        assert!(
            metrics
                .contains("codexctl_relay_lane_stops_total{reason=\"capacity_unconfirmed\"} 1\n"),
            "{metrics}"
        );
        assert!(
            !metrics.contains("codexctl_relay_lane_stops_total{reason=\"capacity\"} 1\n"),
            "{metrics}"
        );
        assert!(
            !String::from_utf8_lossy(&launched.stderr).contains("terminal_capacity_report_failed")
        );
        let diagnostics =
            std::fs::read_to_string(home.path().join(".codexctl/terminal-capacity.jsonl")).unwrap();
        assert_eq!(
            diagnostics
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|row| row["reason"] == "native_state_unavailable")
                .count(),
            1
        );
    } else if matches!(presentation, "startup_race" | "nonmatching") {
        assert!(
            !metrics
                .contains("codexctl_relay_lane_stops_total{reason=\"capacity_unconfirmed\"} 1\n"),
            "{metrics}"
        );
        if presentation == "startup_race" {
            let diagnostics =
                std::fs::read_to_string(home.path().join(".codexctl/terminal-capacity.jsonl"))
                    .unwrap();
            assert!(diagnostics.contains("native_state_unavailable"));
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        if metrics.contains(&format!(
            "codexctl_central_lane_stops_total{{reason=\"{expected_reason}\"}} {expected}\n"
        )) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{metrics}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if presentation != "realnative" {
        let connection = std::fs::read_to_string(home.path().join("connection-path")).unwrap();
        assert!(
            !std::path::Path::new(&connection).exists(),
            "private connection retained"
        );
    }
    assert!(
        !home
            .path()
            .join(".codexctl/central/.active-account")
            .exists()
    );
    assert!(!home.path().join(".codex/auth.json").exists());
}

#[test]
fn relay_enabled_account_launches_keep_the_supported_route_and_private_auth() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let relay = relay_fixture::TestRelay::start(home.path());
    let relay_url = format!("http://{}/backend-api/codex", relay.address);
    let enabled = server.cli(
        home.path(),
        &["relay", "enable", "--listen", &relay.address],
    );
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    let path = home.path().join(".codex/config.toml");
    let config: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        config["model_providers"]["codexctl-central"]["stream_max_retries"]
            .as_integer()
            .unwrap(),
        12,
        "enabling the relay must preserve the client retry limit for other stream errors"
    );
    assert!(
        config["model_providers"]["codexctl-central"]["http_headers"]
            .as_inline_table()
            .unwrap()
            .is_empty(),
        "the rotating active helper cannot carry a static account label"
    );
    assert_eq!(
        config["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some(relay_url.as_str())
    );
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let after: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        after["model_providers"]["codexctl-central"]["base_url"].as_str(),
        config["model_providers"]["codexctl-central"]["base_url"].as_str()
    );
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before_pointer = std::fs::read(&pointer).unwrap();
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import json, os, subprocess, sys
values = dict(arg.split('=', 1) for arg in sys.argv[1:] if arg.startswith('model_providers.codexctl-central.') and '=' in arg)
assert json.loads(values['model_providers.codexctl-central.base_url']) == os.environ['EXPECTED_RELAY_URL']
assert 'X-Codexctl-Account-Alias' in values['model_providers.codexctl-central.http_headers']
assert 'X-Codexctl-Account-Class' in values['model_providers.codexctl-central.http_headers']
assert values['model_providers.codexctl-central.requires_openai_auth'] == 'false'
assert int(values['model_providers.codexctl-central.stream_max_retries']) == int(os.environ['EXPECTED_STREAM_RETRIES'])
command = json.loads(values['model_providers.codexctl-central.auth.command'])
args = json.loads(values['model_providers.codexctl-central.auth.args'])
assert '--connection' in args and '--active' not in args
import pathlib
alias = json.loads(pathlib.Path(args[args.index('--connection') + 1]).read_text())['alias']
assert json.dumps(alias) in values['model_providers.codexctl-central.http_headers']
result = subprocess.run([command] + args, capture_output=True)
assert result.returncode == 0
print('RELAY-PRIVATE-AUTH-OK')
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    for (args, retries) in [
        (
            &["codex", "--account", "lane", "exec", "synthetic prompt"][..],
            1_i64,
        ),
        (&["codex", "exec", "synthetic prompt"][..], 32_i64),
    ] {
        let mut config: toml_edit::DocumentMut =
            std::fs::read_to_string(&path).unwrap().parse().unwrap();
        config["model_providers"]["codexctl-central"]["stream_max_retries"] =
            toml_edit::value(retries);
        store::atomic_write(&path, config.to_string().as_bytes()).unwrap();
        for action in [
            &["relay", "disable"][..],
            &["relay", "enable", "--listen", relay.address.as_str()][..],
            &["use", "host"][..],
        ] {
            let changed = server.cli(home.path(), action);
            assert!(
                changed.status.success(),
                "{}",
                String::from_utf8_lossy(&changed.stderr)
            );
            let projected: toml_edit::DocumentMut =
                std::fs::read_to_string(&path).unwrap().parse().unwrap();
            assert_eq!(
                projected["model_providers"]["codexctl-central"]["stream_max_retries"].as_integer(),
                Some(retries)
            );
        }
        let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(args)
            .env("HOME", home.path())
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(bin.clone())
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("EXPECTED_STREAM_RETRIES", retries.to_string())
            .env("EXPECTED_RELAY_URL", &relay_url)
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap();
        assert!(
            launched.status.success(),
            "{}",
            String::from_utf8_lossy(&launched.stderr)
        );
        assert!(String::from_utf8_lossy(&launched.stdout).contains("RELAY-PRIVATE-AUTH-OK"));
        assert_eq!(std::fs::read(&pointer).unwrap(), before_pointer);
    }
    drop(relay);
    let refused = server.cli(home.path(), &["use", "host"]);
    assert!(
        !refused.status.success(),
        "activation used a relay that no longer proved identity"
    );
    let after_stop: toml_edit::DocumentMut =
        std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        after_stop["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some(relay_url.as_str())
    );
    let disabled = server.cli(home.path(), &["relay", "disable"]);
    assert!(
        disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    let restored: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        restored["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some("https://chatgpt.com/backend-api/codex")
    );
    assert_eq!(
        restored["model_providers"]["codexctl-central"]["stream_max_retries"].as_integer(),
        Some(32)
    );
}

#[test]
fn a_nested_plain_codex_uses_its_parent_pinned_server_account() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    server.import(&server.amir, "other", "other-login", "other-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let unchanged = [
        ".codex/config.toml",
        ".codex/auth.json",
        ".codexctl/central/.native-active.json",
        ".codexctl/central/.active-account",
    ];
    let before: Vec<_> = unchanged
        .iter()
        .map(|path| std::fs::read(home.path().join(path)).ok())
        .collect();
    let shared_config: toml_edit::DocumentMut =
        std::fs::read_to_string(home.path().join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    let helper = &shared_config["model_providers"]["codexctl-central"]["auth"];
    let shared_helper = json!({
        "command": helper["command"].as_str().unwrap(),
        "args": helper["args"].as_array().unwrap().iter()
            .map(|arg| arg.as_str().unwrap()).collect::<Vec<_>>()
    });
    store::atomic_write(
        &home.path().join("nested-config.json"),
        &serde_json::to_vec(&shared_helper).unwrap(),
    )
    .unwrap();
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, json, os, pathlib, subprocess, sys
if sys.argv[1:] == ['nested']:
    helper = json.loads((pathlib.Path.home() / 'nested-config.json').read_text())
    result = subprocess.run([helper['command']] + helper['args'], capture_output=True, text=True)
    assert result.returncode == 0, 'nested token helper refused: ' + result.stderr
    payload = result.stdout.strip().split('.')[1]
    claims = json.loads(base64.urlsafe_b64decode(payload + '=' * (-len(payload) % 4)))
    assert claims['https://api.openai.com/auth']['chatgpt_account_id'] == 'lane-seat', 'nested child escaped its account pin'
    print('NESTED-PIN-OK')
else:
    result = subprocess.run([sys.argv[0], 'nested'], capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    print(result.stdout, end='')
    # Simulate another unpinned shell switching the shared account while this
    # pinned parent stays alive. The nested child still receives lane-seat.
    helper = json.loads((pathlib.Path.home() / 'nested-config.json').read_text())
    unpinned = os.environ.copy()
    unpinned.pop('CODEXCTL_PINNED_ALIAS', None)
    unpinned.pop('CODEXCTL_PINNED_CONNECTION', None)
    for alias in ['other', 'host']:
        changed = subprocess.run([helper['command'], 'use', alias], env=unpinned, capture_output=True, text=True)
        assert changed.returncode == 0, changed.stderr
        pointer = pathlib.Path.home() / '.codexctl/central/.active-account'
        assert pointer.read_text().strip() == alias
        result = subprocess.run([sys.argv[0], 'nested'], capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
    print('NESTED-PIN-SURVIVES-SWITCH')
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["codex", "--account", "lane", "exec", "synthetic prompt"])
        .env("HOME", home.path())
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(
        launched.status.success(),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    assert!(String::from_utf8_lossy(&launched.stdout).contains("NESTED-PIN-OK"));
    assert!(String::from_utf8_lossy(&launched.stdout).contains("NESTED-PIN-SURVIVES-SWITCH"));
    for (path, before) in unchanged.iter().zip(before) {
        assert_eq!(std::fs::read(home.path().join(path)).ok(), before, "{path}");
    }
}

#[test]
fn b21_lane_account_launch_pins_one_child_without_switching_the_host() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let config = home.path().join(".codex/config.toml");
    let marker = home.path().join(".codexctl/central/.native-active.json");
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before_config = std::fs::read(&config).unwrap();
    let before_marker = std::fs::read(&marker).unwrap();
    let before_pointer = std::fs::read(&pointer).ok();
    let auth_file = home.path().join(".codex/auth.json");
    let before_auth = std::fs::read(&auth_file).ok();
    let bin = home.path().join("bin");
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let capture = home.path().join("child.json");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, json, os, pathlib, subprocess, sys
args = sys.argv[1:]
connection = None
helper_command = None
for arg in args:
    command_prefix = 'model_providers.codexctl-central.auth.command='
    if arg.startswith(command_prefix):
        helper_command = json.loads(arg[len(command_prefix):])
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
        if '--connection' in helper:
            saved = json.loads(pathlib.Path(helper[helper.index('--connection') + 1]).read_text())
            connection = {'alias': saved.get('alias'), 'account_id': saved['account_id']}
token = subprocess.run([helper_command] + helper, capture_output=True, text=True)
assert token.returncode == 0, token.stderr
payload = token.stdout.strip().split('.')[1]
claims = json.loads(base64.urlsafe_b64decode(payload + '=' * (-len(payload) % 4)))
assert claims['https://api.openai.com/auth']['chatgpt_account_id'] == 'lane-seat'
active = subprocess.run([helper_command, 'central-token', '--active'], capture_output=True)
assert active.returncode == 0 and active.stdout == token.stdout.encode(), active.stderr
pathlib.Path(os.environ['B21_MODE']).write_text('exhausted-weekly')
# Exercise a new native billing observation beyond the recent-token guard.
clock = pathlib.Path(os.environ['B21_MODE']).with_name('retry-clock')
clock.write_text(str(int(clock.read_text()) + 61000))
exhausted = subprocess.run([helper_command] + helper, capture_output=True, text=True)
assert exhausted.returncode == 1 and 'exhausted' in exhausted.stderr, exhausted.stderr
pathlib.Path(os.environ['B21_MODE']).write_text('normal')
pathlib.Path(os.environ['B21_CAPTURE']).write_text(json.dumps({'args': args, 'cwd': os.getcwd(), 'connection': connection}))
sys.exit(23)
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    // Match Codex's real global Append option. Clap propagates the deepest
    // subcommand's values upwards; config flags at different levels do not merge.
    let config_arg = clap::Arg::new("config")
        .short('c')
        .long("config")
        .action(clap::ArgAction::Append)
        .global(true);
    let session_command = |name| {
        clap::Command::new(name)
            .arg(clap::Arg::new("session"))
            .arg(clap::Arg::new("prompt"))
    };
    let parser = clap::Command::new("codex")
        .arg(config_arg)
        .arg(clap::Arg::new("cd").long("cd").global(true))
        .arg(clap::Arg::new("model").short('m').global(true))
        .arg(clap::Arg::new("prompt"))
        .subcommand(session_command("resume"))
        .subcommand(clap::Command::new("exec").subcommand(session_command("resume")));
    for args in [
        vec!["resume", "old-session", "--", "keep this prompt"],
        vec!["new prompt"],
        vec![
            "resume",
            "old-session",
            "-m",
            "gpt-6-astra",
            "-c",
            "model_reasoning_effort=high",
        ],
        vec![
            "exec",
            "resume",
            "old-session",
            "--config=model_reasoning_effort=high",
        ],
        vec!["resume", "old-session", "-c=model_reasoning_effort=high"],
        vec![
            "resume",
            "old-session",
            "--config",
            "model_reasoning_effort=high",
        ],
        vec![
            "-cmodel_reasoning_effort=low",
            "resume",
            "old-session",
            "-c",
            "model_reasoning_effort=high",
            "--",
            "-c literal prompt",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(["codex", "--account", "lane"])
            .args(&args)
            .env("HOME", home.path())
            .env("PATH", &search_path)
            .env("B21_CAPTURE", &capture)
            .env("B21_MODE", server.root.path().join("mode"))
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(23),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let child: Value = serde_json::from_slice(&std::fs::read(&capture).unwrap()).unwrap();
        assert_eq!(
            child["connection"],
            json!({"alias":"lane", "account_id":"lane-seat"})
        );
        let argv: Vec<&str> = child["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let parsed = parser
            .clone()
            .try_get_matches_from(std::iter::once("codex").chain(argv.iter().copied()))
            .unwrap();
        let effective: Vec<&str> = parsed
            .get_many::<String>("config")
            .unwrap()
            .map(String::as_str)
            .collect();
        assert!(
            effective
                .iter()
                .any(|value| value.starts_with("model_providers.codexctl-central.auth.args=")),
            "Codex lost the private helper overrides: {effective:?}"
        );
        if args
            .iter()
            .any(|arg| arg.contains("model_reasoning_effort=high"))
        {
            assert_eq!(
                effective
                    .iter()
                    .rfind(|value| value.starts_with("model_reasoning_effort=")),
                Some(&"model_reasoning_effort=high")
            );
        }
        let mut leaf = &parsed;
        while let Some((_, subcommand)) = leaf.subcommand() {
            leaf = subcommand;
        }
        if args.contains(&"--") {
            assert_eq!(
                leaf.get_one::<String>("prompt").map(String::as_str),
                args.last().copied()
            );
        }
        assert!(!argv.contains(&"--account"));
        assert!(argv.contains(&"model_provider=\"codexctl-central\""));
        assert!(!argv.iter().any(|a| a.contains("ChatGPT-Account-ID")));
        assert_eq!(child["cwd"], cwd.canonicalize().unwrap().to_str().unwrap());
        assert_eq!(std::fs::read(&config).unwrap(), before_config);
        assert_eq!(std::fs::read(&marker).unwrap(), before_marker);
        assert_eq!(std::fs::read(&pointer).ok(), before_pointer);
        assert_eq!(std::fs::read(&auth_file).ok(), before_auth);
    }
}

#[test]
fn b21_rate_reads_a_fixture_database_without_writing_it_or_inventing_token_rates() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"rate-distinct-reset").unwrap();
    server.import(
        &server.amir,
        "unattributed",
        "personal-login",
        "personal-seat",
    );
    let home = server.connected_home();
    let status = server.cli(home.path(), &["status", "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_ne!(
        status["accounts"][0]["primary_resets_at"],
        status["accounts"][0]["secondary_resets_at"]
    );
    let database = home.path().join(".codex/logs_2.sqlite");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let fixture = Command::new("python3").args(["-c", r#"
import sqlite3, sys, time
now = int(time.time())
db = sqlite3.connect(sys.argv[1])
db.execute('CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)')
db.executemany('INSERT INTO logs VALUES (?, ?, ?)', [
    (now-2000, 'pid:300:00000000-0000-0000-0000-000000000000', '/codex/responses status=429'),
    (now-15, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102444800"}'),
    (now-10, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/codex/responses status=429'),
    (now-8, 'pid:302:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb', '/codex/responses status=429'),
    (now-7, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/codex/responses status=500'),
    (now-5, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/other/endpoint status=200'),
])
db.commit()
db.close()
"#]).arg(&database).output().unwrap();
    assert!(fixture.status.success());
    let before = std::fs::read(&database).unwrap();
    let output = server.cli(home.path(), &["rate", "--json", "--minutes", "10"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report.as_object().unwrap().len(), 4);
    assert_eq!(report["window_minutes"], 10);
    assert!(!report["host"].as_str().unwrap().is_empty());
    assert!(chrono::DateTime::parse_from_rfc3339(report["generated_at"].as_str().unwrap()).is_ok());
    let rows = report["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .find(|r| r["account"] == "unattributed")
            .unwrap(),
        &json!({
            "account":"unattributed", "weekly_used_percent":37.0, "responses_ok":1,
            "responses_429":1, "rate_429":0.5, "processes":1, "pids":[301], "owned_pids":[]
        })
    );
    assert_eq!(
        rows.iter()
            .find(|r| r["account"] == ".unattributed")
            .unwrap(),
        &json!({
            "account":".unattributed", "weekly_used_percent":null, "responses_ok":0,
            "responses_429":1, "rate_429":1.0, "processes":1, "pids":[302], "owned_pids":[]
        })
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
    assert!(
        !home
            .path()
            .join(".codexctl/central/.native-active.json")
            .exists()
    );
    assert!(
        !home
            .path()
            .join(".codexctl/central/.active-account")
            .exists()
    );
}

#[test]
fn b30_lane_account_scopes_billing_consent_and_allows_approved_exhaustion() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, plan, allow_billing, message) in [
        ("open-spend-cap", "business", false, "--allow-billing"),
        ("open-spend-cap", "business", true, ""),
        ("exhausted-weekly", "pro", false, "exhausted"),
        ("exhausted-weekly", "pro", true, ""),
    ] {
        let server = Server::start();
        server.import(&server.amir, "host", "host-login", "host-seat");
        let home = server.connected_home();
        assert!(server.cli(home.path(), &["use", "host"]).status.success());
        let mut selected_auth = auth("lane-login", "lane-seat");
        let access = selected_auth["tokens"]["access_token"].as_str().unwrap();
        let mut claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(access.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        claims["https://api.openai.com/auth"]["chatgpt_plan_type"] = json!(plan);
        selected_auth["tokens"]["access_token"] = json!(format!(
            "header.{}.",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        ));
        let imported = server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"lane", "auth":selected_auth}))
            .send()
            .unwrap();
        assert_eq!(imported.status(), 200);
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        let config = home.path().join(".codex/config.toml");
        let before = std::fs::read(&config).unwrap();
        let bin = home.path().join("bin");
        let capture = home.path().join("child-launched");
        store::atomic_write(
            &bin.join("codex"),
            br#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
for arg in sys.argv:
    prefix = 'model_providers.codexctl-central.auth.command='
    if arg.startswith(prefix):
        command = json.loads(arg[len(prefix):])
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
for _ in range(2):
    token = subprocess.run([command] + helper, capture_output=True, text=True)
    assert token.returncode == 0, token.stderr
    assert token.stdout.strip()
pathlib.Path(os.environ['B21_CAPTURE']).touch()
"#,
        )
        .unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let search_path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
        command.args(["codex", "--account", "lane"]);
        if allow_billing {
            command.arg("--allow-billing");
        }
        let output = command
            .arg("a prompt")
            .env("HOME", home.path())
            .env("PATH", search_path)
            .env("B21_CAPTURE", &capture)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if message.is_empty() { 0 } else { 1 }),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        assert_eq!(capture.exists(), message.is_empty());
        assert!(!home.path().join(".codexctl/central/lane.json").exists());
        if message.is_empty() {
            let unapproved = server.cli(home.path(), &["codex", "--account", "lane", "a prompt"]);
            assert_eq!(unapproved.status.code(), Some(1));
            let refusal = if mode == "exhausted-weekly" {
                "server account lane is exhausted; choose another account (no reset was redeemed)"
            } else {
                "--allow-billing"
            };
            assert!(String::from_utf8_lossy(&unapproved.stderr).contains(refusal));
        }
        if mode == "exhausted-weekly" && allow_billing {
            assert!(String::from_utf8_lossy(&output.stderr).contains(
                "codexctl: lane is exhausted; running on ChatGPT credits (--allow-billing)"
            ));
        }
        assert_eq!(std::fs::read(&config).unwrap(), before);
    }
}

#[test]
fn b21_rate_reads_wal_and_keeps_ambiguous_or_missing_process_evidence_unattributed() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "first", "first-login", "first-seat");
    server.import(&server.amir, "second", "second-login", "second-seat");
    let home = server.connected_home();
    let database = home.path().join(".codex/logs_2.sqlite");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT);",
    )
    .unwrap();
    let now = chrono::Utc::now().timestamp();
    for (process, body) in [
        (
            Some("pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
            "/codex/responses status=200 headers={\"x-codex-primary-reset-at\": \"4102444800\"}",
        ),
        (
            Some("pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
            "/codex/responses status=429",
        ),
        (
            Some("pid:301:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
            "/codex/responses status=429",
        ),
        (None, "/codex/responses status=429"),
        (Some("unknown-format"), "/codex/responses status=201"),
    ] {
        db.execute(
            "INSERT INTO logs VALUES (?1, ?2, ?3)",
            rusqlite::params![now, process, body],
        )
        .unwrap();
    }
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["accounts"],
        json!([{
            "account":".unattributed", "weekly_used_percent":null,
            "responses_ok":2, "responses_429":3, "rate_429":0.6,
            "processes":3, "pids":[301], "owned_pids":[]
        },
        {"account":"first", "weekly_used_percent":37.0, "responses_ok":0, "responses_429":0, "rate_429":0.0, "processes":0, "pids":[], "owned_pids":[]},
        {"account":"second", "weekly_used_percent":37.0, "responses_ok":0, "responses_429":0, "rate_429":0.0, "processes":0, "pids":[], "owned_pids":[]}
        ])
    );
    // Keep the writer open until after the command so the response rows are in WAL.
    drop(db);
}

struct B21Lane {
    launcher: std::process::Child,
    child_pid: i32,
    connection: std::path::PathBuf,
}

impl B21Lane {
    fn start(home: &std::path::Path, name: &str) -> Self {
        Self::start_with_mode(home, name, false)
    }

    fn start_with_mode(home: &std::path::Path, name: &str, automatic: bool) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        store::atomic_write(&bin.join("codex"), br#"#!/usr/bin/env python3
import json, os, pathlib, signal, sys, time
if os.environ.get('B29_IGNORE_HUP') == '1':
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
for arg in sys.argv:
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
        path = helper[helper.index('--connection') + 1]
pathlib.Path(os.environ['B21_READY']).write_text(json.dumps({'pid': os.getpid(), 'connection': path}))
while True: time.sleep(0.1)
"#).unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let ready = home.join(name);
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut launcher = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(if automatic {
                vec!["codex", "a prompt"]
            } else {
                vec!["codex", "--account", "lane", "--allow-billing", "a prompt"]
            })
            .env("HOME", home)
            .env("PATH", path)
            .env("B21_READY", &ready)
            .env(
                "B29_IGNORE_HUP",
                if name == "orphan-lease" { "1" } else { "0" },
            )
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let data: Value = loop {
            if let Ok(bytes) = std::fs::read(&ready)
                && let Ok(data) = serde_json::from_slice(&bytes)
            {
                break data;
            }
            assert!(
                launcher.try_wait().unwrap().is_none(),
                "launcher exited before child ready"
            );
            assert!(std::time::Instant::now() < deadline, "child did not start");
            std::thread::sleep(Duration::from_millis(20));
        };
        Self {
            launcher,
            child_pid: data["pid"].as_i64().unwrap() as i32,
            connection: data["connection"].as_str().unwrap().into(),
        }
    }

    fn signal_and_wait(&mut self, signal: i32) -> std::process::ExitStatus {
        assert_eq!(unsafe { libc::kill(self.launcher.id() as i32, signal) }, 0);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.launcher.try_wait().unwrap() {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "launcher ignored signal"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for B21Lane {
    fn drop(&mut self) {
        let _ = self.launcher.kill();
        let _ = self.launcher.wait();
        unsafe {
            libc::kill(self.child_pid, libc::SIGKILL);
        }
    }
}

#[test]
fn nested_helpers_refuse_mismatched_and_expired_server_launch_pins() {
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let mut first = B21Lane::start(home.path(), "first");
    let mut second = B21Lane::start(home.path(), "second");
    let helper =
        |args: &[&str], alias: Option<&str>, pin: Option<&std::path::Path>, local: bool| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
            command
                .args(args)
                .env("HOME", home.path())
                .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
                .env_remove("CODEX_HOME")
                .env_remove("CODEXCTL_PINNED_ALIAS")
                .env_remove("CODEXCTL_PINNED_CONNECTION");
            if let Some(alias) = alias {
                command.env("CODEXCTL_PINNED_ALIAS", alias);
            }
            if let Some(pin) = pin {
                command.env("CODEXCTL_PINNED_CONNECTION", pin);
            }
            if local {
                command.env("CODEX_HOME", home.path().join("local-home"));
            }
            command.output().unwrap()
        };
    let active = ["central-token", "--active"];
    let token = helper(&active, Some("lane"), Some(&first.connection), false);
    assert!(
        token.status.success(),
        "{}",
        String::from_utf8_lossy(&token.stderr)
    );
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(
                std::str::from_utf8(&token.stdout)
                    .unwrap()
                    .trim()
                    .split('.')
                    .nth(1)
                    .unwrap(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        claims["https://api.openai.com/auth"]["chatgpt_account_id"],
        "lane-seat"
    );
    let missing = first.connection.with_file_name("missing.json");
    for (alias, pin, local) in [
        (Some("host"), Some(first.connection.as_path()), false),
        (None, Some(first.connection.as_path()), false),
        (Some("lane"), None, false),
        (Some("lane"), Some(missing.as_path()), false),
        (Some("lane"), Some(first.connection.as_path()), true),
    ] {
        let refused = helper(&active, alias, pin, local);
        assert!(
            !refused.status.success(),
            "invalid pin returned credentials"
        );
        assert!(refused.stdout.is_empty(), "invalid pin printed credentials");
    }
    // Even another live launch of this alias has its own consent and lifetime.
    let refused = helper(
        &[
            "central-token",
            "--connection",
            second.connection.to_str().unwrap(),
        ],
        Some("lane"),
        Some(&first.connection),
        false,
    );
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("another pinned connection"));
    assert_eq!(first.signal_and_wait(libc::SIGTERM).code(), Some(143));
    let refused = helper(&active, Some("lane"), Some(&first.connection), false);
    assert!(
        !refused.status.success(),
        "expired pin used the active account"
    );
    assert!(refused.stdout.is_empty());
    assert_eq!(second.signal_and_wait(libc::SIGTERM).code(), Some(143));
}

#[test]
fn b21_signals_remove_launch_approval_and_reap_the_child() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    for signal in [libc::SIGHUP, libc::SIGTERM] {
        let mut lane = B21Lane::start(home.path(), &format!("ready-{signal}"));
        let status = lane.signal_and_wait(signal);
        assert!(
            !lane.connection.parent().unwrap().exists(),
            "signal left launch approval behind"
        );
        assert_eq!(status.code(), Some(128 + signal));
        assert_ne!(
            unsafe { libc::kill(lane.child_pid, 0) },
            0,
            "child was not reaped"
        );
    }
}

#[test]
fn b21_launch_and_disconnect_sweep_orphans_but_keep_live_lanes() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let mut orphan = B21Lane::start(home.path(), "orphan");
    orphan.signal_and_wait(libc::SIGKILL);
    assert!(orphan.connection.exists());
    let output = server.cli(
        home.path(),
        &[
            "central-token",
            "--connection",
            orphan.connection.to_str().unwrap(),
        ],
    );
    assert!(
        !output.status.success(),
        "orphaned approval remained usable"
    );
    let mut live = B21Lane::start(home.path(), "live");
    assert!(!orphan.connection.parent().unwrap().exists());
    let mut second = B21Lane::start(home.path(), "second");
    assert!(live.connection.exists(), "sweep removed a live lane");
    second.signal_and_wait(libc::SIGKILL);
    let disconnected = server.cli(home.path(), &["disconnect"]);
    assert!(
        disconnected.status.success(),
        "{}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!second.connection.parent().unwrap().exists());
    assert!(
        live.connection.exists(),
        "disconnect sweep removed a live lane"
    );
    live.signal_and_wait(libc::SIGTERM);
}

#[test]
fn b21_signal_reaps_child_even_when_cleanup_fails() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let mut lane = B21Lane::start(home.path(), "cleanup-failure");
    let directory = lane.connection.parent().unwrap().to_owned();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    let status = lane.signal_and_wait(libc::SIGTERM);
    // Restore permissions even when the regression fails, so test cleanup works.
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status.code(), Some(1), "cleanup error must be reported");
    assert_ne!(
        unsafe { libc::kill(lane.child_pid, 0) },
        0,
        "cleanup error stranded the child"
    );
    let helper = server.cli(
        home.path(),
        &[
            "central-token",
            "--connection",
            lane.connection.to_str().unwrap(),
        ],
    );
    assert!(
        !helper.status.success(),
        "failed cleanup left a usable approval"
    );
}

#[test]
fn b21b_rate_attributes_declared_five_hour_and_weekly_windows() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"rate-distinct-reset").unwrap();
    server.import(&server.amir, "standard", "standard-login", "standard-seat");
    let home = server.connected_home();
    let status = server.cli(home.path(), &["status", "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["accounts"][0]["primary_window_seconds"], 18000);
    assert_eq!(status["accounts"][0]["secondary_window_seconds"], 604800);
    let database = home.path().join(".codex/logs_2.sqlite");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(database).unwrap();
    db.execute_batch("CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)")
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    for (process, body) in [
        (
            "pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            r#"/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102440000", "x-codex-primary-window-minutes": "300"}"#,
        ),
        (
            "pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "/codex/responses status=429",
        ),
        (
            "pid:302:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
            r#"/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102444800", "x-codex-primary-window-minutes": "10080"}"#,
        ),
        // The reset matches the short window but the declared duration does not.
        (
            "pid:303:cccccccc-cccc-cccc-cccc-cccccccccccc",
            r#"/codex/responses status=429 headers={"x-codex-primary-reset-at": "4102440000", "x-codex-primary-window-minutes": "10080"}"#,
        ),
        // Missing duration can use a known reset; a malformed duration cannot.
        (
            "pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            r#"/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102440000"}"#,
        ),
        (
            "pid:303:cccccccc-cccc-cccc-cccc-cccccccccccc",
            r#"/codex/responses status=429 headers={"x-codex-primary-reset-at": "4102440000", "x-codex-primary-window-minutes": "invalid"}"#,
        ),
    ] {
        db.execute(
            "INSERT INTO logs VALUES (?1, ?2, ?3)",
            rusqlite::params![now, process, body],
        )
        .unwrap();
    }
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["accounts"],
        json!([
            {"account":".unattributed", "weekly_used_percent":null, "responses_ok":0,
             "responses_429":2, "rate_429":1.0, "processes":1, "pids":[303], "owned_pids":[]},
            {"account":"standard", "weekly_used_percent":37.0, "responses_ok":3,
             "responses_429":1, "rate_429":0.25, "processes":2, "pids":[301,302], "owned_pids":[]}
        ])
    );
}

#[test]
fn b21d_rate_lists_every_server_account_without_traffic_or_a_log_database() {
    let server = Server::start();
    server.import(&server.amir, "idle-a", "login-a", "seat-a");
    server.import(&server.amir, "idle-b", "login-b", "seat-b");
    let home = server.connected_home();
    let database = home.path().join(".codex/logs_2.sqlite");
    for with_database in [false, true] {
        if with_database {
            std::fs::create_dir_all(database.parent().unwrap()).unwrap();
            rusqlite::Connection::open(&database)
                .unwrap()
                .execute_batch(
                    "CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)",
                )
                .unwrap();
        }
        let output = server.cli(home.path(), &["rate", "--json"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let rows = report["accounts"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for (row, alias) in rows.iter().zip(["idle-a", "idle-b"]) {
            assert_eq!(row["account"], alias);
            assert_eq!(row["responses_ok"], 0);
            assert_eq!(row["responses_429"], 0);
            assert_eq!(row["rate_429"], 0.0);
            assert_eq!(row["processes"], 0);
            assert_eq!(row["pids"], json!([]));
        }
        assert_eq!(database.exists(), with_database);
    }
}

#[test]
fn b21d_rate_keeps_live_launch_and_host_ownership_without_responses() {
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let mut lane = B21Lane::start(home.path(), "ownership-ready");
    // A real, idle process named codex, with the same host environment.
    let plain_bin = home.path().join("plain");
    std::fs::create_dir(&plain_bin).unwrap();
    std::fs::copy("/bin/sleep", plain_bin.join("codex")).unwrap();
    let plain = Command::new(plain_bin.join("codex"))
        .arg("120")
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let plain = ChildGuard(plain);
    let output = server.cli(home.path(), &["rate", "--json", "--minutes", "1"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["accounts"].as_array().unwrap();
    let host = rows.iter().find(|r| r["account"] == "host").unwrap();
    let pinned = rows.iter().find(|r| r["account"] == "lane").unwrap();
    assert_eq!(
        host["owned_pids"],
        json!([{"pid":plain.0.id(),"source":"host-default"}])
    );
    assert_eq!(
        pinned["owned_pids"],
        json!([{"pid":lane.child_pid,"source":"launch"}])
    );
    for row in rows {
        assert_eq!(row["responses_ok"], 0);
        assert_eq!(row["processes"], 0);
    }
    // Even a held lock must not make a reused launcher PID authoritative.
    let owner_file = lane.connection.with_file_name("owner.json");
    let original = std::fs::read(&owner_file).unwrap();
    let mut owner: Value = serde_json::from_slice(&original).unwrap();
    owner["incarnation"] = json!("previous-incarnation");
    store::atomic_write(&owner_file, &serde_json::to_vec(&owner).unwrap()).unwrap();
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["accounts"][1]["owned_pids"], json!([]));
    store::atomic_write(&owner_file, &original).unwrap();

    // The host pointer moves the default process, while the launch stays pinned.
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["accounts"][0]["owned_pids"], json!([]));
    let owned = report["accounts"][1]["owned_pids"].as_array().unwrap();
    assert_eq!(owned.len(), 2);
    assert!(owned.contains(&json!({"pid":lane.child_pid,"source":"launch"})));
    assert!(owned.contains(&json!({"pid":plain.0.id(),"source":"host-default"})));
    let pids: Vec<_> = owned
        .iter()
        .map(|row| row["pid"].as_u64().unwrap())
        .collect();
    assert!(pids.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(server.cli(home.path(), &["use", "host"]).status.success());

    // A crash leaves the child and directory alive, but the ownership is stale.
    lane.signal_and_wait(libc::SIGKILL);
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let pinned = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account"] == "lane")
        .unwrap();
    assert_eq!(pinned["owned_pids"], json!([]));
}

#[test]
fn b21d_log_ownership_requires_a_live_process_and_evidence_from_its_lifetime() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "legacy", "legacy-login", "legacy-seat");
    let home = server.connected_home();
    let binary = home.path().join("codex");
    std::fs::copy("/bin/sleep", &binary).unwrap();
    let child = Command::new(binary)
        .arg("120")
        .env("HOME", home.path())
        .env("CODEXCTL_PINNED_ALIAS", "legacy")
        .env_remove("CODEX_HOME")
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(child);
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let db = rusqlite::Connection::open(home.path().join(".codex/logs_2.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)")
        .unwrap();
    let process = format!("pid:{}:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", child.0.id());
    let header = r#"/codex/responses status=200 headers={"x-codex-primary-reset-at":"4102444800"}"#;
    db.execute(
        "INSERT INTO logs VALUES (?1, ?2, ?3)",
        rusqlite::params![chrono::Utc::now().timestamp() - 3600, process, header],
    )
    .unwrap();
    let read = || {
        let output = server.cli(home.path(), &["rate", "--json", "--minutes", "120"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    // Reused PID in historical traffic is not current ownership.
    assert_eq!(read()["accounts"][0]["owned_pids"], json!([]));
    // Keep the live row strictly after the process start second. A row in the
    // same second is intentionally ambiguous under the PID reuse guard.
    std::thread::sleep(Duration::from_secs(2));
    db.execute(
        "INSERT INTO logs VALUES (?1, ?2, ?3)",
        rusqlite::params![chrono::Utc::now().timestamp(), process, header],
    )
    .unwrap();
    let report = read();
    assert_eq!(
        report["accounts"][0]["owned_pids"],
        json!([{"pid":child.0.id(),"source":"log"}])
    );
    assert_eq!(report["accounts"][0]["responses_ok"], 2);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.path().join("broken-bin");
        std::fs::create_dir(&bin).unwrap();
        store::atomic_write(&bin.join("ps"), b"#!/bin/sh\nexit 127\n").unwrap();
        std::fs::set_permissions(bin.join("ps"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let fallback = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(["rate", "--json", "--minutes", "120"])
            .env("HOME", home.path())
            .env("PATH", &bin)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap();
        assert!(
            fallback.status.success(),
            "{}",
            String::from_utf8_lossy(&fallback.stderr)
        );
        let fallback_report: Value = serde_json::from_slice(&fallback.stdout).unwrap();
        assert_eq!(
            fallback_report["accounts"][0]["owned_pids"],
            json!([{"pid":child.0.id(),"source":"log"}])
        );
    }
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let report = read();
    assert_eq!(report["accounts"][0]["owned_pids"], json!([]));
    assert_eq!(report["accounts"][0]["pids"], json!([child.0.id()]));
}

#[test]
fn b21d_rate_waits_for_a_launch_to_finish_creating_its_owner_lock() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let lanes = home.path().join(".codexctl/central/lanes");
    std::fs::create_dir_all(&lanes).unwrap();
    let sweep = std::fs::File::create(lanes.join("sweep.lock")).unwrap();
    sweep.lock().unwrap();
    // Reproduce the launcher's create-file -> acquire-lock interval, with the
    // same sweep lease held by run_pinned_codex throughout directory creation.
    let launch = lanes.join("launch-in-progress");
    std::fs::create_dir(&launch).unwrap();
    let owner = std::fs::File::create(launch.join("owner.lock")).unwrap();
    let mut report = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["rate", "--json"])
        .env("HOME", home.path())
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        assert!(
            report.try_wait().unwrap().is_none(),
            "rate read a half-created launch without the sweep lease"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    owner
        .try_lock()
        .expect("rate must not take a new launch's owner lock");
    sweep.unlock().unwrap();
    let output = report.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn b21d_rate_warns_and_keeps_launch_ownership_when_ps_is_unavailable() {
    check_rate_with_unavailable_ps(true);
}

#[test]
#[cfg(not(target_os = "linux"))]
fn b21d_rate_warns_without_claiming_the_launcher_when_ps_is_unavailable() {
    check_rate_with_unavailable_ps(false);
}

fn check_rate_with_unavailable_ps(expect_child: bool) {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let mut lane = B21Lane::start(home.path(), "ps-missing-ready");
    let bin = home.path().join("broken-bin");
    std::fs::create_dir(&bin).unwrap();
    store::atomic_write(
        &bin.join("ps"),
        b"#!/bin/sh
exit 127
",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("ps"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["rate", "--json"])
        .env("HOME", home.path())
        .env("PATH", &bin)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["warnings"]
            .as_array()
            .is_some_and(|warnings| !warnings.is_empty())
    );
    let lane_row = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "lane")
        .unwrap();
    assert_eq!(
        lane_row["owned_pids"],
        if expect_child {
            json!([{"pid":lane.child_pid,"source":"launch"}])
        } else {
            json!([])
        }
    );
    let text = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["rate"])
        .env("HOME", home.path())
        .env("PATH", &bin)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(text.status.success());
    assert!(String::from_utf8_lossy(&text.stderr).contains("warning:"));
    assert!(String::from_utf8_lossy(&text.stdout).contains("Owned PIDs"));
    if expect_child {
        assert!(String::from_utf8_lossy(&text.stdout).contains(&lane.child_pid.to_string()));
    }
    lane.signal_and_wait(libc::SIGTERM);
}

#[test]
fn dashboard_review_snapshot_failure_has_html_recovery() {
    let issuer = EnrollmentServer::start(company_identity());
    let cookie = issuer.dashboard_cookie();
    for registry in ["devices.json", "users.json"] {
        let path = issuer.server.root.path().join("state").join(registry);
        let original = std::fs::read(&path).unwrap_or_else(|_| b"[]".to_vec());
        store::atomic_write(&path, b"invalid registry").unwrap();
        let response = issuer
            .server
            .http
            .get(format!("{}/accounts", issuer.server.url))
            .header("cookie", &cookie)
            .send()
            .unwrap();
        assert_eq!(response.status(), 503);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html"),
            "snapshot failures must render HTML"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let html = response.text().unwrap();
        if let Ok(directory) = std::env::var("B22_RENDER_DIR") {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(std::path::Path::new(&directory).join("error.html"), &html).unwrap();
            std::fs::write(std::path::Path::new(&directory).join("error.html.csp"), csp).unwrap();
        }
        assert!(html.contains("Your accounts could not be loaded"));
        assert!(html.contains("Retry now"));
        assert!(html.contains("/accounts/sign-in"));
        store::atomic_write(&path, &original).unwrap();
        assert_eq!(
            issuer
                .server
                .http
                .get(format!("{}/accounts", issuer.server.url))
                .header("cookie", &cookie)
                .send()
                .unwrap()
                .status(),
            200
        );
    }
}

#[test]
fn dashboard_review_landing_readiness_matches_ready_endpoint() {
    let issuer = EnrollmentServer::start(company_identity());
    for registry in ["users.json", "devices.json"] {
        let path = issuer.server.root.path().join("state").join(registry);
        let original = std::fs::read(&path).unwrap_or_else(|_| b"[]".to_vec());
        for healthy in [true, false, true] {
            store::atomic_write(
                &path,
                if healthy {
                    &original
                } else {
                    b"invalid registry"
                },
            )
            .unwrap();
            let ready = issuer
                .server
                .http
                .get(format!("{}/ready", issuer.server.url))
                .send()
                .unwrap();
            assert_eq!(ready.status(), if healthy { 200 } else { 503 });
            let landing = issuer
                .server
                .http
                .get(format!("{}/", issuer.server.url))
                .send()
                .unwrap()
                .text()
                .unwrap();
            assert!(landing.contains(if healthy {
                "Account server ready"
            } else {
                "Account server not ready"
            }));
            if !healthy {
                assert!(!landing.contains("Account server ready"));
            }
        }
    }
}

#[test]
fn b29_automatic_launch_rejects_overrides_before_token_delivery() {
    let server = Server::start();
    server.import(&server.amir, "host", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let catalog = || {
        server
            .http
            .get(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let before = catalog()[0]["liveSessions"].clone();
    for args in [
        vec!["codex", "resume", "--last", "-c", "model_provider=other"],
        vec!["codex", "--profile", "work"],
    ] {
        let output = server.cli(home.path(), &args);
        assert!(!output.status.success());
        assert_eq!(
            catalog()[0]["liveSessions"],
            before,
            "rejected arguments must not prepare a launch or deliver a token"
        );
    }
}

#[test]
fn b29_catalog_counts_launches_and_scopes_session_ids_to_machines() {
    let server = Server::start();
    server.import(&server.amir, "seat", "login", "workspace");
    let other_file = server.root.path().join("other.token");
    central::register(
        &server.root.path().join("state"),
        "other-machine",
        "sawmills",
        "amir",
        &other_file,
    )
    .unwrap();
    let other = std::fs::read_to_string(other_file).unwrap();
    for (token, session) in [
        (&server.amir, "a"),
        (&server.amir, "b"),
        (&server.amir, "a"),
        (&other, "a"),
    ] {
        assert_eq!(
            server
                .http
                .post(format!("{}/v1/token", server.url))
                .bearer_auth(token)
                .header("x-codexctl-session", session)
                .json(&json!({"alias":"seat","billing":true}))
                .send()
                .unwrap()
                .status(),
            200
        );
    }
    assert_eq!(server.accounts(&server.amir)[0]["liveSessions"], 3);
}

#[test]
fn session_header_is_bounded_before_token_delivery() {
    let server = Server::start();
    server.import(&server.amir, "seat", "login", "workspace");
    let before = server.accounts(&server.amir)[0]["liveSessions"].clone();
    let response = server
        .http
        .post(format!("{}/v1/token", server.url))
        .bearer_auth(&server.amir)
        .header("x-codexctl-session", "x".repeat(129))
        .json(&json!({"alias":"seat", "billing":true}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().unwrap()["error"],
        "invalid_session_id"
    );
    assert_eq!(server.accounts(&server.amir)[0]["liveSessions"], before);
    for session in [String::new(), "x".repeat(128)] {
        assert_eq!(
            server
                .http
                .post(format!("{}/v1/token", server.url))
                .bearer_auth(&server.amir)
                .header("x-codexctl-session", session)
                .json(&json!({"alias":"seat", "billing":true}))
                .send()
                .unwrap()
                .status(),
            200
        );
    }
}

#[test]
fn b29_automatic_signals_remove_launch_approval_and_reap_child() {
    let server = Server::start();
    server.import(&server.amir, "lane", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    for signal in [libc::SIGHUP, libc::SIGTERM] {
        let mut lane = B21Lane::start_with_mode(home.path(), &format!("automatic-{signal}"), true);
        let status = lane.signal_and_wait(signal);
        assert!(
            !lane.connection.parent().unwrap().exists(),
            "signal left launch approval behind"
        );
        assert_eq!(status.code(), Some(128 + signal));
        assert_ne!(
            unsafe { libc::kill(lane.child_pid, 0) },
            0,
            "child was not reaped"
        );
    }
}

#[test]
fn b29_automatic_recovery_keeps_arguments_and_closes_each_private_launch() {
    b29_recovery_scenario(false);
}

#[test]
fn b29_signal_during_recovery_prevents_another_child() {
    b29_recovery_scenario(true);
}

fn b29_recovery_scenario(interrupt: bool) {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before = std::fs::read(&pointer).unwrap();
    let bin = home.path().join("bin/codex");
    store::atomic_write(&bin, br#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
args = sys.argv[1:]
for arg in args:
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
        connection = pathlib.Path(helper[helper.index('--connection') + 1])
record = {'args': args, 'connection': str(connection), 'alias': json.loads(connection.read_text())['alias'], 'session': json.loads(connection.read_text())['session_id']}
log = pathlib.Path(os.environ['HOME']) / 'launches.json'
prior = json.loads(log.read_text()) if log.exists() else []
assert all(not pathlib.Path(row['connection']).exists() for row in prior)
log.write_text(json.dumps(prior + [record]))
if not prior:
    if os.environ.get('B29_INTERRUPT') == '1':
        (pathlib.Path(os.environ['HOME']) / 'recovery-pid').write_text(str(os.getppid()))
    print('To continue, run codex resume 019e8489-aa28-7071-ab90-16b81c7cfd1d', flush=True)
    print('\u2502 exceeded retry limit, last status: 429 \u2502', flush=True)
    time.sleep(30)
else:
    print('recovered', flush=True)
"#).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    if interrupt {
        let ps = bin.with_file_name("ps");
        store::atomic_write(
            &ps,
            br#"#!/usr/bin/env python3
import os, pathlib, signal, sys
marker = pathlib.Path(os.environ['HOME']) / 'recovery-pid'
if marker.exists():
    pid = int(marker.read_text())
    marker.unlink()
    os.kill(pid, signal.SIGTERM)
os.execv('/bin/ps', ['/bin/ps'] + sys.argv[1:])
"#,
        )
        .unwrap();
        std::fs::set_permissions(ps, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command
        .env("HOME", home.path())
        .env("PATH", path)
        .env("B29_INTERRUPT", if interrupt { "1" } else { "0" })
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .args([
            "codex",
            "resume",
            "019e8489-aa28-7071-ab90-16b81c7cfd1d",
            "-c",
            "model=synthetic",
        ])
        .current_dir(home.path())
        .output()
        .unwrap();
    let launches: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("launches.json")).unwrap_or_else(|error| {
            panic!(
                "missing launch records: {error}; stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        }),
    )
    .unwrap();
    if interrupt {
        assert_eq!(
            output.status.code(),
            Some(128 + libc::SIGTERM),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            launches.as_array().unwrap().len(),
            1,
            "signal must prevent recovery launch"
        );
    } else {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("recovered"));
        assert_eq!(launches.as_array().unwrap().len(), 2);
        assert_eq!(launches[1]["alias"], "host");
    }
    assert_eq!(launches[0]["alias"], "lane");
    for launch in launches.as_array().unwrap() {
        assert!(!launch["session"].as_str().unwrap().is_empty());
        assert!(!std::path::Path::new(launch["connection"].as_str().unwrap()).exists());
        let args = launch["args"].as_array().unwrap();
        let resume = args.iter().position(|arg| arg == "resume").unwrap();
        assert_eq!(args[resume + 1], "019e8489-aa28-7071-ab90-16b81c7cfd1d");
        assert!(args[..resume].iter().any(|arg| arg == "model=synthetic"));
        assert!(!args[resume..].iter().any(|arg| arg == "-c"));
        assert!(
            args[..resume]
                .iter()
                .any(|arg| arg == "model_provider=\"codexctl-central\"")
        );
    }
    assert_eq!(std::fs::read(pointer).unwrap(), before);
}

#[test]
fn b29_fallback_warns_and_never_redeems_a_reset() {
    for (used, fence) in [(100.0, "codex"), (20.0, "codex-stale")] {
        let (resets, output) = automatic_reset_attempt(
            &["codex", "--allow-billing", "--allow-resets"],
            "pro",
            used,
            Some(fence),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("using the current account"));
        assert!(String::from_utf8_lossy(&output.stdout).contains("current account launched"));
        assert_eq!(resets, 0);
    }
}

#[test]
fn b29_token_policy_change_falls_back_without_new_billing_approval() {
    let (resets, output) = automatic_reset_attempt(
        &["codex", "--allow-billing", "--allow-resets"],
        "pro",
        20.0,
        Some("codex"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no longer has verified included billing")
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("using the current account"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("current account launched"));
    assert_eq!(resets, 0);
}

#[test]
fn b29_failed_prepare_preserves_fallback_termination_signals() {
    use std::os::unix::process::ExitStatusExt;
    for (fence, signal) in [("codex-term", libc::SIGTERM), ("codex-hup", libc::SIGHUP)] {
        let (resets, output) = automatic_reset_attempt(&["codex"], "pro", 20.0, Some(fence));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("no longer has verified included billing"),
            "{error}"
        );
        assert!(error.contains("using the current account"), "{error}");
        assert_eq!(output.status.signal(), Some(signal), "{error}");
        assert_eq!(resets, 0);
    }
}

#[test]
fn b29_failed_prepare_preserves_an_inherited_ignored_hangup() {
    let (resets, output) =
        automatic_reset_attempt(&["codex"], "pro", 20.0, Some("codex-ignore-hup"));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("no longer has verified included billing"),
        "{error}"
    );
    assert!(output.status.success(), "{error}");
    assert_eq!(resets, 0);
}

#[test]
fn b29_automatic_launch_bounds_rate_collection() {
    b29_rate_collection(None);
}

#[test]
fn b29_cancelling_rate_collection_stops_descendants() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        b29_rate_collection(Some(signal));
    }
}

fn b29_rate_collection(signal: Option<i32>) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    let bin = home.path().join("bin");
    store::atomic_write(
        &bin.join("codex"),
        b"#!/bin/sh\nprintf 'launched %s\\n' \"$CODEXCTL_PINNED_ALIAS\"\n",
    )
    .unwrap();
    store::atomic_write(
        &bin.join("ps"),
        br#"#!/usr/bin/env python3
import os, pathlib, sys, time
if '-u' in sys.argv:
    (pathlib.Path(os.environ['HOME']) / 'rate-started').write_text(f'{os.getpid()} {os.getppid()}')
    time.sleep(12)
os.execv('/bin/ps', ['/bin/ps'] + sys.argv[1:])
"#,
    )
    .unwrap();
    for name in ["codex", "ps"] {
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let mut launcher = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .arg("codex")
        .env("HOME", home.path())
        .env("PATH", path)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(signal) = signal {
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !home.path().join("rate-started").exists() {
            assert!(
                launcher.try_wait().unwrap().is_none(),
                "launcher exited before rate started"
            );
            assert!(std::time::Instant::now() < deadline, "rate did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(unsafe { libc::kill(launcher.id() as i32, signal) }, 0);
    }
    let output = launcher.wait_with_output().unwrap();
    if let Some(signal) = signal {
        assert_eq!(
            output.status.signal(),
            Some(signal),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("launched lane"));
    } else {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("launched lane"));
    }
    assert!(
        home.path().join("rate-started").exists(),
        "rate did not reach the stalled child"
    );
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "optional rate data blocked launch for {:?}",
        started.elapsed()
    );
    let processes = std::fs::read_to_string(home.path().join("rate-started")).unwrap();
    let (pid, collector) = processes.split_once(' ').unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let process = Command::new("/bin/ps")
            .args(["-p", pid, "-o", "stat="])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&process.stdout);
        if state.trim().is_empty() || state.trim().starts_with('Z') {
            break;
        }
        if std::time::Instant::now() >= deadline {
            // Keep the red cancellation test from leaving an orphaned process group.
            unsafe { libc::kill(-collector.parse::<i32>().unwrap(), libc::SIGKILL) };
            panic!("rate descendant survived cancellation or timeout: {state}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn b29_automatic_child_retains_mode_lease_if_launcher_is_killed() {
    let server = Server::start();
    server.import(&server.amir, "lane", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    let mut lane = B21Lane::start_with_mode(home.path(), "orphan-lease", true);
    lane.signal_and_wait(libc::SIGKILL);
    assert_eq!(unsafe { libc::kill(lane.child_pid, 0) }, 0);
    let lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.path().join(".codexctl/central/mode.lock"))
        .unwrap();
    assert!(
        matches!(lease.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "a surviving child must still block mode changes"
    );
}

#[test]
fn b29_unknown_session_count_does_not_invalidate_verified_usage() {
    let account: central::managed::Account = serde_json::from_value(json!({
        "userId":"synthetic-user", "alias":"seat", "accountId":"workspace", "plan":"pro",
        "billingClass":"rate_limited", "primaryUsed":20.0, "secondaryUsed":30.0,
        "available":true, "usageScore":30.0, "usageStale":false, "liveSessions":null
    }))
    .unwrap();
    assert_eq!(
        central::remote::select(std::slice::from_ref(&account)).unwrap(),
        "seat"
    );
    assert!(central::remote::select_for_codex(&[account]).is_err());
}

#[test]
fn b29_host_connection_keeps_legacy_schema_after_refresh() {
    let server = Server::start();
    server.import(&server.amir, "host", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    assert!(
        server
            .cli(home.path(), &["central-token", "--active"])
            .status
            .success()
    );
    let connection: Value = serde_json::from_slice(
        &std::fs::read(home.path().join(".codexctl/central/host.json")).unwrap(),
    )
    .unwrap();
    assert!(
        connection.get("session_id").is_none(),
        "legacy helpers reject new host connection fields"
    );
}

#[test]
fn a_borrower_selects_a_loaned_account_and_loses_it_when_the_loan_ends() {
    let server = Server::start();
    assert!(
        server
            .import(&server.amir, "personal", "amir-login", "shared-seat")
            .status()
            .is_success()
    );
    // The usage API is unreachable here, so the server refuses a CLI grant.
    // Seed the grant in the server's encrypted file state instead.
    let lender_home = server.connected_home();
    let refused = server.cli(
        lender_home.path(),
        &["loans", "lend", "personal", "--to", "alex@sawmills.ai"],
    );
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("weekly_reset_unknown"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    let now = chrono::Utc::now().timestamp();
    let access = auth("amir-login", "shared-seat")["tokens"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let grant = central::loans::Grant {
        id: "synthetic-grant".into(),
        account_id: central::managed::account_key("amir", "personal"),
        lender: "amir".into(),
        borrower: "alex".into(),
        lender_email: "amir@sawmills.ai".into(),
        borrower_email: "alex@sawmills.ai".into(),
        alias: "personal".into(),
        reference: "amir/personal".into(),
        subject: central::loans::credential_subject("shared-seat", &access),
        created_at: now,
        ends_at: now + 3600,
        ended_at: None,
        ended_by: None,
        end_reason: None,
        deleted_at: None,
    };
    let seed = |grant: &central::loans::Grant| {
        tokio::runtime::Runtime::new().unwrap().block_on(async {
            let store = central::storage::CentralStore::from_mode(
                central::storage::StoreMode::File,
                &server.root.path().join("state"),
                &server.root.path().join("key"),
            )
            .await
            .unwrap();
            assert!(store.create_loan(grant).await.unwrap());
        })
    };
    seed(&grant);

    let home = tempfile::tempdir().unwrap();
    let directory = home.path().join(".codexctl/central");
    store::ensure_private_dir(&directory).unwrap();
    let token = directory.join(".device.token");
    store::atomic_write(&token, server.alex.as_bytes()).unwrap();
    store::atomic_write(
        &directory.join(".server.json"),
        &serde_json::to_vec(&json!({"server":server.url,"token_file":token,"user_id":"alex"}))
            .unwrap(),
    )
    .unwrap();

    let selected = server.cli(home.path(), &["use", "Amir/Personal", "--allow-billing"]);
    assert!(
        selected.status.success(),
        "{}",
        String::from_utf8_lossy(&selected.stderr)
    );
    let connection: Value = serde_json::from_slice(
        &std::fs::read(directory.join("borrowed/amir/personal.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(connection["loan_id"], "synthetic-grant");
    let active = server.cli(home.path(), &["central-token", "--active"]);
    assert!(
        active.status.success(),
        "{}",
        String::from_utf8_lossy(&active.stderr)
    );
    let payload: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(
                String::from_utf8(active.stdout)
                    .unwrap()
                    .trim()
                    .split('.')
                    .nth(1)
                    .unwrap(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(payload["sub"], "amir-login");

    let listed = server.cli(home.path(), &["loans", "list"]);
    let listed = String::from_utf8(listed.stdout).unwrap();
    assert!(
        listed.contains("amir/personal")
            && listed.contains("borrowed")
            && listed.contains("active"),
        "{listed}"
    );
    let ended = server.cli(home.path(), &["loans", "end", "synthetic"]);
    assert!(
        ended.status.success(),
        "{}",
        String::from_utf8_lossy(&ended.stderr)
    );
    assert!(String::from_utf8_lossy(&ended.stdout).contains("returned"));
    let refused = server.cli(home.path(), &["central-token", "--active"]);
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("the loan of this server account ended"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );

    // A renewal is a new grant. The ended selection stays refused until the
    // borrower selects the name again, which pins the new grant.
    // The new grant behind the same name serves another account in another
    // workspace; an explicit selection adopts it.
    assert!(
        server
            .import(&server.amir, "work", "amir-work-login", "work-seat")
            .status()
            .is_success()
    );
    let work_access = auth("amir-work-login", "work-seat")["tokens"]["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    seed(&central::loans::Grant {
        id: "renewed-grant".into(),
        account_id: central::managed::account_key("amir", "work"),
        alias: "work".into(),
        subject: central::loans::credential_subject("work-seat", &work_access),
        ..grant.clone()
    });
    assert!(
        !server
            .cli(home.path(), &["central-token", "--active"])
            .status
            .success()
    );
    let reselected = server.cli(home.path(), &["use", "amir/personal", "--allow-billing"]);
    assert!(
        reselected.status.success(),
        "{}",
        String::from_utf8_lossy(&reselected.stderr)
    );
    let renewed = server.cli(home.path(), &["central-token", "--active"]);
    assert!(
        renewed.status.success(),
        "{}",
        String::from_utf8_lossy(&renewed.stderr)
    );
    let connection: Value = serde_json::from_slice(
        &std::fs::read(directory.join("borrowed/amir/personal.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(connection["loan_id"], "renewed-grant");
    assert_eq!(connection["account_id"], "work-seat");

    let forgotten = server.cli(home.path(), &["disconnect", "--forget"]);
    assert!(
        forgotten.status.success(),
        "{}",
        String::from_utf8_lossy(&forgotten.stderr)
    );
    assert!(
        !directory.join("borrowed/amir/personal.json").exists(),
        "forgetting the registration removes borrowed connections too"
    );

    let by_prefix = server.cli(lender_home.path(), &["loans", "audit", "synthetic"]);
    assert!(
        by_prefix.status.success()
            && String::from_utf8_lossy(&by_prefix.stdout).contains("token_issued"),
        "{}",
        String::from_utf8_lossy(&by_prefix.stderr)
    );
    let audit = server.cli(lender_home.path(), &["loans", "audit", "--json"]);
    let events: Value = serde_json::from_slice(&audit.stdout).unwrap();
    let kinds: Vec<_> = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["kind"].as_str().unwrap())
        .collect();
    assert!(
        kinds.contains(&"token_issued") && kinds.contains(&"ended"),
        "{kinds:?}"
    );
}

// CODEX-APP-A: the desktop app reads ~/.codex/auth.json in chatgptAuthTokens
// mode, written from server tokens; the server stays the only refresh owner.
fn app_auth_token(account: &str, plan: Option<&str>, exp: u64) -> Value {
    app_auth_token_for("amir-login", account, plan, exp)
}

fn app_auth_token_for(subject: &str, account: &str, plan: Option<&str>, exp: u64) -> Value {
    let mut claims = json!({"chatgpt_account_id": account});
    if let Some(plan) = plan {
        claims["chatgpt_plan_type"] = json!(plan);
    }
    let payload = URL_SAFE_NO_PAD.encode(
        serde_json::to_vec(&json!({"sub":subject,"iat":2000000000_u64,"exp":exp,"https://api.openai.com/auth":claims}))
            .unwrap(),
    );
    json!({"tokens":{"access_token":format!("header.{payload}."),"refresh_token":"synthetic-refresh","account_id":account}})
}

fn app_auth_home(server: &Server, version: &str) -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let home = server.connected_home();
    let bin = home.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::write(
        bin.join("codex"),
        format!("#!/bin/sh\necho 'codex-cli {version}'\n"),
    )
    .unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    home
}

fn app_auth_cli(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    let mut full = vec!["app-auth"];
    full.extend_from_slice(args);
    Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env("HOME", home)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", home.join("bin").display()),
        )
        .env("CODEXCTL_APP_AUTH_APP_CODEX", "/nonexistent/codex")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .args(full)
        .output()
        .unwrap()
}

fn import_auth(server: &Server, alias: &str, auth: Value) {
    let response = server
        .http
        .post(format!("{}/v1/accounts", server.url))
        .bearer_auth(&server.amir)
        .json(&json!({"alias":alias,"label":"Team","auth":auth}))
        .send()
        .unwrap();
    assert!(
        response.status().is_success(),
        "{}",
        response.text().unwrap()
    );
}

fn read_auth(home: &std::path::Path) -> Value {
    serde_json::from_slice(&std::fs::read(home.join(".codex/auth.json")).unwrap()).unwrap()
}

fn ok(output: &std::process::Output) {
    assert!(
        output.status.success(),
        "stdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn refused(output: &std::process::Output, needle: &str) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "expected refusal: {stderr}");
    assert!(stderr.contains(needle), "{stderr}");
}

const FAR: u64 = 4102444800;

#[test]
fn app_auth_enable_writes_an_external_tokens_file_without_a_refresh_token() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    let home = app_auth_home(&server, "0.161.0");
    let enabled = app_auth_cli(
        home.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    );
    ok(&enabled);
    let auth = read_auth(home.path());
    assert_eq!(auth["auth_mode"], "chatgptAuthTokens");
    assert_eq!(auth["tokens"]["refresh_token"], "");
    assert_eq!(auth["tokens"]["account_id"], "team-seat");
    assert_eq!(auth["tokens"]["id_token"], auth["tokens"]["access_token"]);
    let mode = std::fs::metadata(home.path().join(".codex/auth.json"))
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    let token = auth["tokens"]["access_token"].as_str().unwrap();
    for stream in [&enabled.stdout, &enabled.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains(token));
    }
    let status = app_auth_cli(home.path(), &["status"]);
    ok(&status);
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("team") && !text.contains(token), "{text}");
}

#[test]
fn app_auth_refuses_a_billing_account_without_allow_billing() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    let home = app_auth_home(&server, "0.161.0");
    refused(
        &app_auth_cli(home.path(), &["enable", "--account", "team", "--no-agent"]),
        "--allow-billing",
    );
    assert!(!home.path().join(".codex/auth.json").exists());
}

#[test]
fn app_auth_refuses_a_token_without_plan_or_with_too_little_life() {
    let server = Server::start();
    import_auth(&server, "noplan", app_auth_token("noplan-seat", None, FAR));
    let home = app_auth_home(&server, "0.161.0");
    refused(
        &app_auth_cli(
            home.path(),
            &[
                "enable",
                "--account",
                "noplan",
                "--allow-billing",
                "--no-agent",
            ],
        ),
        "chatgpt_plan_type",
    );
    let soon = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + 600;
    import_auth(
        &server,
        "short",
        app_auth_token("short-seat", Some("team"), soon),
    );
    refused(
        &app_auth_cli(
            home.path(),
            &[
                "enable",
                "--account",
                "short",
                "--allow-billing",
                "--no-agent",
            ],
        ),
        "lifetime",
    );
    assert!(!home.path().join(".codex/auth.json").exists());
}

#[test]
fn app_auth_refuses_keyring_storage_and_unsupported_codex() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    let home = app_auth_home(&server, "0.161.0");
    std::fs::write(
        home.path().join(".codex/config.toml"),
        "cli_auth_credentials_store = \"auto\"\n",
    )
    .unwrap();
    refused(
        &app_auth_cli(
            home.path(),
            &[
                "enable",
                "--account",
                "team",
                "--allow-billing",
                "--no-agent",
            ],
        ),
        "cli_auth_credentials_store",
    );
    std::fs::write(
        home.path().join(".codex/config.toml"),
        "profile = \"lane\"\n[profiles.lane]\nmodel_provider = \"codexctl-central\"\n",
    )
    .unwrap();
    refused(
        &app_auth_cli(
            home.path(),
            &[
                "enable",
                "--account",
                "team",
                "--allow-billing",
                "--no-agent",
            ],
        ),
        "profile lane",
    );
    std::fs::remove_file(home.path().join(".codex/config.toml")).unwrap();
    let old = app_auth_home(&server, "0.100.0");
    refused(
        &app_auth_cli(
            old.path(),
            &[
                "enable",
                "--account",
                "team",
                "--allow-billing",
                "--no-agent",
            ],
        ),
        "0.100.0",
    );
    ok(&app_auth_cli(
        old.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
            "--allow-codex-version",
        ],
    ));
}

#[test]
fn app_auth_refuses_while_the_central_provider_is_active_and_guards_use_while_enabled() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    let home = app_auth_home(&server, "0.161.0");
    ok(&server.cli(home.path(), &["use", "team", "--allow-billing"]));
    refused(
        &app_auth_cli(
            home.path(),
            &[
                "enable",
                "--account",
                "team",
                "--allow-billing",
                "--no-agent",
            ],
        ),
        "central provider",
    );
    let other = app_auth_home(&server, "0.161.0");
    ok(&app_auth_cli(
        other.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    let before = std::fs::read(other.path().join(".codex/auth.json")).unwrap();
    refused(
        &server.cli(other.path(), &["use", "team", "--allow-billing"]),
        "app-auth",
    );
    refused(&server.cli(other.path(), &["switch"]), "app-auth");
    refused(&server.cli(other.path(), &["save", "copy"]), "app-auth");
    // A local login (no server connection) refuses before the browser step.
    let local = tempfile::tempdir().unwrap();
    store::ensure_private_dir(&local.path().join(".codexctl/app-auth")).unwrap();
    std::fs::write(local.path().join(".codexctl/app-auth/state.json"), b"{}").unwrap();
    refused(&server.cli(local.path(), &["login", "fresh"]), "app-auth");
    assert!(!local.path().join(".codexctl/login-homes/fresh").exists());
    assert_eq!(
        std::fs::read(other.path().join(".codex/auth.json")).unwrap(),
        before
    );
}

#[test]
fn app_auth_refresh_skips_an_unchanged_token_and_stops_on_a_missing_or_foreign_file() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    let home = app_auth_home(&server, "0.161.0");
    ok(&app_auth_cli(
        home.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    let path = home.path().join(".codex/auth.json");
    let written = std::fs::read(&path).unwrap();
    let refreshed = app_auth_cli(home.path(), &["refresh"]);
    ok(&refreshed);
    assert!(String::from_utf8_lossy(&refreshed.stderr).contains("unchanged"));
    assert_eq!(std::fs::read(&path).unwrap(), written);

    // Same mode and workspace, other bytes: still another login.
    let mut edited = read_auth(home.path());
    edited["tokens"]["refresh_token"] = json!("user-refresh");
    let edited = serde_json::to_vec(&edited).unwrap();
    std::fs::write(&path, &edited).unwrap();
    refused(
        &app_auth_cli(home.path(), &["refresh"]),
        "not written by app-auth",
    );
    assert_eq!(std::fs::read(&path).unwrap(), edited);
    let foreign = br#"{"auth_mode":"chatgpt","tokens":{"access_token":"x","refresh_token":"r","account_id":"team-seat","id_token":"x"}}"#;
    std::fs::write(&path, foreign).unwrap();
    refused(
        &app_auth_cli(home.path(), &["refresh"]),
        "not written by app-auth",
    );
    assert_eq!(std::fs::read(&path).unwrap(), foreign);

    std::fs::remove_file(&path).unwrap();
    refused(&app_auth_cli(home.path(), &["refresh"]), "missing");
    assert!(!path.exists());
    let status = app_auth_cli(home.path(), &["status"]);
    assert!(String::from_utf8_lossy(&status.stdout).contains("missing"));
}

#[test]
fn app_auth_disable_keeps_a_server_login_backup_unless_asked_and_restores_a_foreign_one() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    // The backed-up login is a server account: restoring its refresh token
    // would make a second refresh owner, so disable leaves it out by default.
    let home = app_auth_home(&server, "0.161.0");
    let server_login = serde_json::to_vec(&app_auth_token("team-seat", Some("team"), FAR)).unwrap();
    std::fs::write(home.path().join(".codex/auth.json"), &server_login).unwrap();
    ok(&app_auth_cli(
        home.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    ok(&app_auth_cli(home.path(), &["disable"]));
    assert!(!home.path().join(".codex/auth.json").exists());
    assert!(!home.path().join(".codexctl/app-auth/state.json").exists());
    // A second cycle keeps the backup and still knows it is a server login.
    ok(&app_auth_cli(
        home.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    ok(&app_auth_cli(home.path(), &["disable"]));
    assert!(!home.path().join(".codex/auth.json").exists());
    ok(&app_auth_cli(
        home.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    ok(&app_auth_cli(home.path(), &["disable", "--restore-login"]));
    assert_eq!(
        std::fs::read(home.path().join(".codex/auth.json")).unwrap(),
        server_login
    );

    // A login the server does not hold comes back on its own.
    let other = app_auth_home(&server, "0.161.0");
    let own_login = serde_json::to_vec(&app_auth_token("own-seat", Some("plus"), FAR)).unwrap();
    std::fs::write(other.path().join(".codex/auth.json"), &own_login).unwrap();
    ok(&app_auth_cli(
        other.path(),
        &[
            "enable",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    ok(&app_auth_cli(other.path(), &["disable"]));
    assert_eq!(
        std::fs::read(other.path().join(".codex/auth.json")).unwrap(),
        own_login
    );
}

fn write_managed_rollout(home: &std::path::Path, session_id: &str, provider: &str) {
    let dir = home.join(".codex/sessions/2026/11/26");
    std::fs::create_dir_all(&dir).unwrap();
    let rollout = dir.join(format!("rollout-2026-11-26T12-09-44-{session_id}.jsonl"));
    let meta = json!({
        "timestamp": "2026-11-26T20:10:09.140Z",
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "model_provider": provider,
        },
    });
    std::fs::write(rollout, format!("{meta}\n")).unwrap();
}

fn run_managed_codex_stub(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let codex = bin.join("codex");
    std::fs::write(
        &codex,
        "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then echo 'codex-cli 0.173.0'; exit 0; fi\nprintf '%s\\n' \"$@\"\nexit 23\n",
    )
    .unwrap();
    std::fs::set_permissions(&codex, std::fs::Permissions::from_mode(0o700)).unwrap();
    Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .arg("codex")
        .args(args)
        .current_dir(home)
        .env("HOME", home)
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap()
}

#[test]
fn pinned_account_resume_of_openai_rollout_fails_fast_with_fork_command() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let sid = "01a2197a-727c-7122-af0d-73c2af26b346";
    write_managed_rollout(home.path(), sid, "openai");

    let output = run_managed_codex_stub(home.path(), &["--account", "lane", "resume", sid]);

    assert!(!output.status.success());
    assert!(
        output.stdout.is_empty(),
        "codex must not be spawned on incompatible resume provider"
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("codexctl codex --account lane fork {sid}")),
        "expected fork suggestion in stderr: {stderr}"
    );
    assert!(
        !stderr.contains("session-provider rewrite"),
        "should not suggest session-provider rewrite when central mode is inactive: {stderr}"
    );
}

#[test]
fn pinned_account_fork_of_openai_rollout_launches_codex() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let sid = "01a2197a-727c-7122-af0d-73c2af26b346";
    write_managed_rollout(home.path(), sid, "openai");

    let output = run_managed_codex_stub(
        home.path(),
        &["--account", "lane", "--allow-billing", "fork", sid],
    );

    assert_eq!(
        output.status.code(),
        Some(23),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("model_provider=\"codexctl-central\""));
    assert!(stdout.contains(&format!("fork\n{sid}\n")));
}

#[test]
fn pinned_account_resume_of_central_rollout_launches_codex() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let sid = "01a2197a-727c-7122-af0d-73c2af26b346";
    write_managed_rollout(home.path(), sid, "codexctl-central");

    let output = run_managed_codex_stub(
        home.path(),
        &["--account", "lane", "--allow-billing", "resume", sid],
    );

    assert_eq!(
        output.status.code(),
        Some(23),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains(&format!("resume\n{sid}\n")));
}

#[test]
fn pinned_account_exec_resume_of_openai_rollout_suggests_exec_fork() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let sid = "01a2197a-727c-7122-af0d-73c2af26b346";
    write_managed_rollout(home.path(), sid, "openai");

    let output = run_managed_codex_stub(
        home.path(),
        &[
            "--account",
            "lane",
            "--allow-billing",
            "exec",
            "resume",
            sid,
            "hi",
        ],
    );

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!(
            "codexctl codex --account lane --allow-billing exec fork {sid}"
        )),
        "expected exec fork suggestion in stderr: {stderr}"
    );
}

#[test]
fn central_automatic_resume_of_openai_rollout_fails_fast_without_fallback() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(
        server
            .cli(home.path(), &["use", "lane", "--allow-billing"])
            .status
            .success()
    );
    let sid = "01a2197a-727c-7122-af0d-73c2af26b346";
    write_managed_rollout(home.path(), sid, "openai");

    let output = run_managed_codex_stub(home.path(), &["resume", sid]);

    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(&format!("codexctl codex fork {sid}")),
        "expected fork suggestion in stderr: {stderr}"
    );
    assert!(
        stderr.contains("session-provider rewrite"),
        "expected session-provider rewrite hint in stderr: {stderr}"
    );
    assert!(
        !stderr.contains("automatic account selection unavailable"),
        "must fail fast before automatic selection: {stderr}"
    );
}
