use super::*;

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

pub(super) fn automatic_reset_attempt(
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
