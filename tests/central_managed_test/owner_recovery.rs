use super::*;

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
