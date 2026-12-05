use super::*;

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
