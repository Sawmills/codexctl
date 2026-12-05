use super::*;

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
