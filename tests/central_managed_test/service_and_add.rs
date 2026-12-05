use super::loans_app_auth_and_resume::app_auth_home;
use super::*;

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
fn same_device_resumes_but_other_devices_cannot_read_or_cancel() {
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
            .args([
                "--exact",
                "service_and_add::server_failure_diagnostics_probe",
                "--nocapture",
            ])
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
