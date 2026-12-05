use super::*;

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
        // Advance the server rotation guard between repeated helper checks
        // from the same parent so the guard cannot hide an unnecessary forced refresh.
        for _ in 0..2 {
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
