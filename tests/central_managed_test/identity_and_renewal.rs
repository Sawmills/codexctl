use super::*;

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
