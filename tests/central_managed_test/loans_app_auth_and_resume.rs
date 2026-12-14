use super::*;

#[test]
fn unknown_session_count_does_not_invalidate_verified_usage() {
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
fn host_connection_keeps_legacy_schema_after_refresh() {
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

pub(super) fn app_auth_home(server: &Server, version: &str) -> tempfile::TempDir {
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
fn app_auth_local_work_survives_refresh_rotation_and_rollback() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token(
            "team-seat",
            Some("team"),
            chrono::Utc::now().timestamp() as u64 + 1800,
        ),
    );
    let home = app_auth_home(&server, "0.161.0");
    let home = home.path();
    let enable = [
        "enable",
        "--account",
        "team",
        "--allow-billing",
        "--no-agent",
    ];
    ok(&app_auth_cli(home, &enable));
    let original = read_auth(home);
    ok(&app_auth_cli(home, &["refresh", "--mode", "local-work"]));
    let local = read_auth(home);
    assert_eq!(local["auth_mode"], "chatgpt");
    assert_eq!(local["tokens"], original["tokens"]);
    assert_eq!(local["tokens"]["refresh_token"], "");
    ok(&app_auth_cli(home, &["refresh"]));
    assert_eq!(read_auth(home), local);
    ok(&app_auth_cli(home, &enable));
    assert_eq!(read_auth(home)["auth_mode"], "chatgpt");

    let first: Value = server.token(&server.amir, "team", None).json().unwrap();
    server.advance_rotation_clock();
    let next: Value = server
        .token(&server.amir, "team", first["revision"].as_str())
        .json()
        .unwrap();
    assert_ne!(next["accessToken"], local["tokens"]["access_token"]);
    ok(&app_auth_cli(home, &["refresh"]));
    let rotated = read_auth(home);
    assert_eq!(rotated["auth_mode"], "chatgpt");
    assert_eq!(rotated["tokens"]["access_token"], next["accessToken"]);
    assert_eq!(rotated["tokens"]["refresh_token"], "");
    ok(&app_auth_cli(home, &["refresh", "--mode", "external"]));
    assert_eq!(read_auth(home)["auth_mode"], "chatgptAuthTokens");
    ok(&app_auth_cli(home, &["disable"]));
    assert!(!home.join(".codex/auth.json").exists());
}

#[test]
fn app_auth_local_work_never_replaces_a_native_login() {
    let server = Server::start();
    import_auth(
        &server,
        "team",
        app_auth_token("team-seat", Some("team"), FAR),
    );
    let home = app_auth_home(&server, "0.161.0");
    let home = home.path();
    ok(&app_auth_cli(
        home,
        &[
            "enable",
            "--mode",
            "local-work",
            "--account",
            "team",
            "--allow-billing",
            "--no-agent",
        ],
    ));
    let mut native = read_auth(home);
    assert_eq!(native["auth_mode"], "chatgpt");
    native["tokens"]["refresh_token"] = json!("native");
    std::fs::write(
        home.join(".codex/auth.json"),
        serde_json::to_vec(&native).unwrap(),
    )
    .unwrap();
    refused(
        &app_auth_cli(home, &["refresh", "--mode", "external"]),
        "not written by app-auth",
    );
    ok(&app_auth_cli(home, &["disable"]));
    assert_eq!(read_auth(home), native);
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
