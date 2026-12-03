// These process fixtures isolate credentials through HOME. Windows resolves the
// profile through Known Folders instead, so HOME cannot isolate these tests.
#![cfg(unix)]

use assert_cmd::Command;

#[cfg(unix)]
#[test]
fn an_unreadable_transfer_marker_cannot_be_bypassed_by_adoption() {
    use base64::Engine;
    use std::os::unix::fs::PermissionsExt;
    let tmp = tempfile::tempdir().unwrap();
    let paths = codexctl::config::Paths::from_home(tmp.path().into());
    let claims = r#"{"sub":"synthetic-login","https://api.openai.com/profile":{"email":"synthetic@example.test"},"https://api.openai.com/auth":{"chatgpt_account_id":"synthetic-seat"}}"#;
    let token = format!(
        "header.{}.sig",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims)
    );
    let credentials = serde_json::to_vec(&serde_json::json!({"access_token": token})).unwrap();
    codexctl::store::atomic_write(&paths.codex_auth_json(), &credentials).unwrap();
    codexctl::profile::save_profile_to(&paths, "transferred", None, &paths.codex_auth_json())
        .unwrap();
    let dir = paths.profiles_dir().join("transferred");
    codexctl::store::atomic_write(&dir.join(".central-transfer.json"), b"{}").unwrap();
    std::fs::remove_file(dir.join("auth.json")).unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o0)).unwrap();
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", tmp.path())
        .env_remove("CODEX_HOME")
        .args(["save", "transferred", "--allow-adopt"])
        .write_stdin("")
        .output()
        .unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!output.status.success());
    assert!(!dir.join("auth.json").exists());
    assert!(dir.join(".central-transfer.json").exists());
    assert_eq!(std::fs::read(paths.codex_auth_json()).unwrap(), credentials);
}

#[test]
fn help_shows_all_subcommands() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    let output = cmd.arg("--help").output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("status"));
    assert!(stdout.contains("login"));
    assert!(stdout.contains("save"));
    assert!(stdout.contains("use"));
    assert!(stdout.contains("switch"));
    assert!(stdout.contains("list"));
    assert!(stdout.contains("remove"));
    assert!(stdout.contains("whoami"));
    assert!(stdout.contains("codex"));
    assert!(stdout.contains("state"));
    assert!(stdout.contains("exec"));
    assert!(stdout.contains("resets"));
    assert!(stdout.contains("reset"));
    assert!(stdout.contains("label"));
    assert!(stdout.contains("completions"));
}

// === Labels ===

const JWT_HDR: &str = "eyJhbGciOiJub25lIn0";

/// Build an unsigned JWT carrying `claims`. Every claim is synthetic; no real
/// token value enters a fixture.
fn synthetic_token(claims: &str) -> String {
    use base64::Engine;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    format!("{JWT_HDR}.{payload}.sig")
}

fn seat_token(email: &str, account_id: &str, plan: &str) -> String {
    synthetic_token(&format!(
        r#"{{"sub":"seat-{account_id}",
             "https://api.openai.com/profile":{{"email":"{email}"}},
             "https://api.openai.com/auth":{{
                "chatgpt_account_id":"{account_id}",
                "chatgpt_user_id":"user-1",
                "chatgpt_plan_type":"{plan}"}}}}"#
    ))
}

fn write_profile(home: &std::path::Path, alias: &str, token: &str, meta: &str) {
    let dir = home.join(".codexctl/profiles").join(alias);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("auth.json"),
        format!(r#"{{"access_token":"{token}"}}"#),
    )
    .unwrap();
    std::fs::write(dir.join("meta.json"), meta).unwrap();
}

fn run(home: &std::path::Path, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home)
        .args(args)
        .output()
        .unwrap()
}

fn stdout_of(output: &std::process::Output) -> String {
    String::from_utf8(output.stdout.clone()).unwrap()
}

#[test]
fn label_sets_and_clears_a_profile_label() {
    let tmp = tempfile::tempdir().unwrap();
    let token = seat_token("amir@sawmills.ai", "acct-team", "business");
    write_profile(
        tmp.path(),
        "amir-team",
        &token,
        r#"{"alias":"amir-team","email":"amir@sawmills.ai","plan":"business","saved_at":"2026-01-01T00:00:00Z"}"#,
    );

    // Label text shares no substring with the alias, so matching it proves the
    // label was rendered rather than the Account column.
    assert!(
        run(tmp.path(), &["label", "amir-team", "sawmills seat"])
            .status
            .success()
    );
    let listed = stdout_of(&run(tmp.path(), &["list"]));
    assert!(listed.contains("Label"), "label column missing: {listed}");
    assert!(
        listed.contains("sawmills seat"),
        "label missing from list: {listed}"
    );

    // Omitting the text clears the label.
    assert!(run(tmp.path(), &["label", "amir-team"]).status.success());
    let cleared = stdout_of(&run(tmp.path(), &["list"]));
    assert!(
        !cleared.contains("Label"),
        "cleared label still shown: {cleared}"
    );
}

#[test]
fn label_fails_for_an_unknown_alias() {
    let tmp = tempfile::tempdir().unwrap();

    assert!(
        !run(tmp.path(), &["label", "missing", "team"])
            .status
            .success()
    );
}

/// Until a label exists the tables must look exactly as they did before, so an
/// operator who never labels anything sees no new empty column.
#[test]
fn list_hides_the_label_column_until_a_label_exists() {
    let tmp = tempfile::tempdir().unwrap();
    let token = seat_token("amir@sawmills.ai", "acct-personal", "pro");
    write_profile(
        tmp.path(),
        "amir@sawmills.ai",
        &token,
        r#"{"alias":"amir@sawmills.ai","email":"amir@sawmills.ai","plan":"pro","saved_at":"2026-01-01T00:00:00Z"}"#,
    );

    let bare = stdout_of(&run(tmp.path(), &["list"]));
    assert!(bare.contains("Account"), "list is not a table: {bare}");
    assert!(!bare.contains("Label"), "empty label column shown: {bare}");

    run(tmp.path(), &["label", "amir@sawmills.ai", "personal"]);

    let labeled = stdout_of(&run(tmp.path(), &["list"]));
    assert!(labeled.contains("Label"), "label column missing: {labeled}");
    assert!(labeled.contains("personal"), "label missing: {labeled}");
}

/// Two profiles on one email are the case this whole feature exists for: the
/// email cannot tell them apart, so the label has to.
#[test]
fn list_distinguishes_two_profiles_that_share_one_email() {
    let tmp = tempfile::tempdir().unwrap();
    // Label text deliberately shares no substring with the alias, so matching
    // it proves the label column is rendered rather than the alias.
    for (alias, account, plan, label) in [
        ("amir-1", "acct-personal", "pro", "my own"),
        ("amir-2", "acct-team", "business", "sawmills seat"),
    ] {
        let token = seat_token("amir@sawmills.ai", account, plan);
        write_profile(
            tmp.path(),
            alias,
            &token,
            &format!(
                r#"{{"alias":"{alias}","email":"amir@sawmills.ai","plan":"{plan}","account_id":"{account}","saved_at":"2026-01-01T00:00:00Z"}}"#
            ),
        );
        run(tmp.path(), &["label", alias, label]);
    }

    let listed = stdout_of(&run(tmp.path(), &["list"]));

    assert!(listed.contains("Label"), "{listed}");
    assert!(listed.contains("my own"), "{listed}");
    assert!(listed.contains("sawmills seat"), "{listed}");
    // One email, two rows: the address alone cannot separate them.
    assert_eq!(listed.matches("amir@sawmills.ai").count(), 2, "{listed}");
}

#[test]
fn whoami_shows_the_label_of_the_active_profile() {
    let tmp = tempfile::tempdir().unwrap();
    write_profile(
        tmp.path(),
        "amir-2",
        &seat_token("amir@sawmills.ai", "acct-team", "business"),
        r#"{"alias":"amir-2","label":"sawmills seat","email":"amir@sawmills.ai","plan":"business","saved_at":"2026-01-01T00:00:00Z"}"#,
    );
    std::fs::write(tmp.path().join(".codexctl/active"), "amir-2").unwrap();

    let out = stdout_of(&run(tmp.path(), &["whoami"]));

    assert!(out.contains("sawmills seat"), "label missing: {out}");
    assert!(out.contains("amir@sawmills.ai"), "email missing: {out}");
}

/// An invalid label must fail before the save switches the live auth file,
/// otherwise the active account changes under an error exit.
#[test]
fn save_rejects_an_invalid_label_without_touching_the_store() {
    let tmp = tempfile::tempdir().unwrap();
    let codex_dir = tmp.path().join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("auth.json"),
        format!(
            r#"{{"access_token":"{}"}}"#,
            seat_token("amir@sawmills.ai", "acct-team", "business")
        ),
    )
    .unwrap();

    let output = run(
        tmp.path(),
        &[
            "save",
            "--label",
            "wildly over the forty byte limit for a label",
        ],
    );

    assert!(!output.status.success());
    assert!(
        !tmp.path()
            .join(".codexctl/profiles/amir@sawmills.ai")
            .exists()
    );
    assert!(!tmp.path().join(".codexctl/active").exists());
}

/// Telling an operator who already chose an alias to "pass an explicit alias"
/// describes what they just did.
#[test]
fn save_refusal_names_a_usable_remedy_for_an_explicit_alias() {
    let tmp = tempfile::tempdir().unwrap();
    write_profile(
        tmp.path(),
        "work",
        &seat_token("amir@sawmills.ai", "acct-personal", "pro"),
        r#"{"alias":"work","email":"amir@sawmills.ai","plan":"pro","account_id":"acct-personal","saved_at":"2026-01-01T00:00:00Z"}"#,
    );
    let codex_dir = tmp.path().join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("auth.json"),
        format!(
            r#"{{"access_token":"{}"}}"#,
            seat_token("amir@sawmills.ai", "acct-team", "business")
        ),
    )
    .unwrap();

    let output = run(tmp.path(), &["save", "work"]);

    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("codexctl remove work"),
        "no usable remedy: {stderr}"
    );
    assert!(
        !stderr.contains("Pass an explicit alias"),
        "advice repeats what was already done: {stderr}"
    );
}

#[test]
fn save_and_login_accept_a_label() {
    for command in ["save", "login"] {
        let output = Command::cargo_bin("codexctl")
            .unwrap()
            .args([command, "--help"])
            .output()
            .unwrap();
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(stdout.contains("--label"), "{command} lacks --label");
    }
}

/// The hazard that makes a duplicate-email account dangerous: `save` with no
/// alias targets the existing profile, and one keystroke at the overwrite
/// prompt would destroy the other account's tokens.
#[test]
fn save_refuses_to_overwrite_a_profile_holding_a_different_account() {
    let tmp = tempfile::tempdir().unwrap();
    write_profile(
        tmp.path(),
        "amir@sawmills.ai",
        &seat_token("amir@sawmills.ai", "acct-personal", "pro"),
        r#"{"alias":"amir@sawmills.ai","email":"amir@sawmills.ai","plan":"pro","account_id":"acct-personal","saved_at":"2026-01-01T00:00:00Z"}"#,
    );
    let codex_dir = tmp.path().join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let incoming = seat_token("amir@sawmills.ai", "acct-team", "business");
    std::fs::write(
        codex_dir.join("auth.json"),
        format!(r#"{{"access_token":"{incoming}"}}"#),
    )
    .unwrap();

    let output = run(tmp.path(), &["save"]);

    assert!(!output.status.success(), "save did not refuse");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("different account"),
        "unhelpful refusal: {stderr}"
    );
    // The stored tokens must be untouched.
    let stored = std::fs::read_to_string(
        tmp.path()
            .join(".codexctl/profiles/amir@sawmills.ai/auth.json"),
    )
    .unwrap();
    assert!(
        !stored.contains(&incoming),
        "personal profile was clobbered"
    );
}

#[test]
fn reset_accepts_an_alias_and_unattended_flags() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    let output = cmd.args(["reset", "--help"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("[ALIAS]"), "alias is optional: {stdout}");
    assert!(stdout.contains("--yes"));
    assert!(stdout.contains("--credit"));
}

/// Spending banked resets and spending credits are separate approvals, so the
/// wrapper must expose a separate flag for each.
#[test]
fn codex_has_independent_reset_and_billing_flags() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    let output = cmd.args(["codex", "--help"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("--allow-billing"));
    assert!(stdout.contains("--allow-resets"));
}

#[test]
fn use_keeps_reset_approval_but_hides_obsolete_billing_approval() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    let output = cmd.args(["use", "--help"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("--allow-resets"));
    assert!(!stdout.contains("--allow-billing"));

    let mut compatibility_cmd = Command::cargo_bin("codexctl").unwrap();
    let output = compatibility_cmd
        .args(["use", "--allow-billing", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
}

/// Installed builds need to be able to report their own version, so an upgrade
/// can be confirmed from the binary rather than from the package manager.
#[test]
fn version_flag_reports_the_package_version() {
    for flag in ["--version", "-V"] {
        let mut cmd = Command::cargo_bin("codexctl").unwrap();
        let output = cmd.arg(flag).output().unwrap();
        assert!(output.status.success(), "{flag} should exit zero");
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert_eq!(
            stdout.trim(),
            format!("codexctl {}", env!("CARGO_PKG_VERSION"))
        );
    }
}

#[test]
fn unknown_subcommand_fails() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    cmd.arg("nonexistent").assert().failure();
}

#[test]
fn codex_help_uses_safe_recovery_prompt_default() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    let output = cmd.args(["codex", "--help"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Continue the previous request."));
    assert!(!stdout.contains("[default: resume]"));
}

#[test]
fn status_accepts_rate_limited_flag() {
    let mut cmd = Command::cargo_bin("codexctl").unwrap();
    let output = cmd.args(["status", "--help"]).output().unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("--rate-limited"));
    assert!(stdout.contains("--usage-based"));
}

#[test]
fn informational_and_invalid_commands_do_not_create_profile_state() {
    let commands: &[&[&str]] = &[
        &["--help"],
        &["--version"],
        &["-V"],
        &["completions", "bash"],
        &["nonexistent"],
    ];

    for args in commands {
        let tmp = tempfile::tempdir().unwrap();
        let mut command = Command::cargo_bin("codexctl").unwrap();
        let output = command
            .env("HOME", tmp.path())
            .args(*args)
            .output()
            .unwrap();
        let expect_failure = *args == ["nonexistent"];
        assert_eq!(
            output.status.success(),
            !expect_failure,
            "unexpected status for {args:?}: {:?}",
            output.status
        );
        assert!(
            !tmp.path().join(".codexctl").exists(),
            "created state for {args:?}"
        );
    }
}

#[test]
fn stateful_command_initializes_private_store() {
    let tmp = tempfile::tempdir().unwrap();
    let mut command = Command::cargo_bin("codexctl").unwrap();

    command
        .env("HOME", tmp.path())
        .arg("list")
        .assert()
        .success();

    assert!(tmp.path().join(".codexctl/profiles").is_dir());

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for dir in [".codexctl", ".codexctl/profiles"] {
            let mode = std::fs::metadata(tmp.path().join(dir))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700, "{dir} is not private");
        }
    }
}

/// A profile the store cannot identify needs an answer, and an unattended run
/// has nobody to give one. That must fail: exiting 0 having saved nothing would
/// tell a script the account was captured when it was not.
#[test]
fn save_without_a_terminal_fails_rather_than_reporting_success() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    // A profile whose token declares a login but no workspace — what every
    // profile written before workspaces were recorded looks like.
    let legacy = "eyJhbGciOiJub25lIn0.eyJzdWIiOiJzZWF0QSJ9.sig";
    let dir = home.join(".codexctl").join("profiles").join("legacy");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("auth.json"),
        format!(r#"{{"access_token":"{legacy}"}}"#),
    )
    .unwrap();
    std::fs::write(
        dir.join("meta.json"),
        r#"{"alias":"legacy","email":null,"plan":null,"saved_at":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();

    // The live file: the same login, now carrying a workspace.
    let claims =
        r#"{"sub":"seatA","https://api.openai.com/auth":{"chatgpt_account_id":"acct-team"}}"#;
    use base64::Engine;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    let incoming = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
    let codex = home.join(".codex");
    std::fs::create_dir_all(&codex).unwrap();
    std::fs::write(
        codex.join("auth.json"),
        format!(r#"{{"access_token":"{incoming}"}}"#),
    )
    .unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home)
        .args(["save", "legacy"])
        .write_stdin("")
        .output()
        .unwrap();

    assert!(
        !output.status.success(),
        "an unanswerable save reported success: {output:?}"
    );
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("--allow-adopt"), "{stderr}");
    assert!(
        std::fs::read_to_string(dir.join("auth.json"))
            .unwrap()
            .contains(legacy),
        "the profile was replaced without approval"
    );

    // The same command with the answer supplied ahead of time does save.
    Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home)
        .args(["save", "legacy", "--allow-adopt"])
        .write_stdin("")
        .assert()
        .success();
    assert!(
        std::fs::read_to_string(dir.join("auth.json"))
            .unwrap()
            .contains(&incoming),
        "the approved save did not land"
    );
}

/// `--allow-adopt` approves replacing a profile. Without an alias, `save`
/// derives one from the token's email claim, so the flag would consent to
/// whatever that resolves to — a target the operator never named. One login can
/// hold seats in several workspaces behind one address, so that is the same
/// hazard the prompt exists to prevent, re-entered through the flag.
#[test]
fn save_requires_an_explicit_alias_to_pre_approve_adoption() {
    let tmp = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", tmp.path())
        .args(["save", "--allow-adopt"])
        .write_stdin("")
        .output()
        .unwrap();

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("name the one you are approving"),
        "{stderr}"
    );
}

/// One account, one profile. A mistyped alias is free by definition, so nothing
/// about the name stops a second copy being written — and the fork it leaves is
/// what every later lookup reports as ambiguous.
///
/// `save` refuses rather than writing to the profile that holds the account:
/// that profile has its own state — a possibly newer credential, its own
/// recorded address — and deciding all of that on the operator's behalf is what
/// naming the alias settles.
#[test]
fn save_refuses_a_second_alias_for_an_account_it_already_holds() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    use base64::Engine;
    // The email claim is present so `save` never falls back to the `/me`
    // endpoint: a test that reaches the network is slow offline and depends on
    // a service it is not trying to exercise.
    let claims = r#"{"sub":"seatA","https://api.openai.com/profile":{"email":"amir@sawmills.ai"},"https://api.openai.com/auth":{"chatgpt_account_id":"acct-team","chatgpt_user_id":"user-a"}}"#;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    let token = format!("eyJhbGciOiJub25lIn0.{payload}.sig");
    std::fs::write(
        home.join(".codex").join("auth.json"),
        format!(r#"{{"access_token":"{token}"}}"#),
    )
    .unwrap();

    Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home)
        .args(["save", "amir@sawmills.ai"])
        .write_stdin("")
        .assert()
        .success();

    // The same account again, under a mistyped alias.
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home)
        .args(["save", "amir@sawmils.ai"])
        .write_stdin("y\n")
        .output()
        .unwrap();

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(
        stderr.contains("already saved as 'amir@sawmills.ai'"),
        "{stderr}"
    );

    let mut aliases: Vec<String> = std::fs::read_dir(home.join(".codexctl").join("profiles"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    aliases.sort();
    assert_eq!(
        aliases,
        vec!["amir@sawmills.ai"],
        "one account was saved twice under different aliases"
    );
}

/// End-to-end cover for what `save` writes into `meta.json` when the arriving
/// token names no address: the profile's established one survives a same-account
/// save, and never follows an adoption onto a different account.
///
/// The `/me` fallback is what makes this case reachable, so the proxy is pointed
/// at a closed port: the lookup fails at once instead of reaching the real
/// service, which would make the suite slow and dependent on it.
#[test]
fn save_writes_the_right_email_when_the_token_names_none() {
    use base64::Engine;
    // Deliberately no profile/email claim — that is the case under test.
    let claims = r#"{"sub":"seatA","https://api.openai.com/auth":{"chatgpt_account_id":"acct-team","chatgpt_user_id":"user-a"}}"#;
    let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims);
    let token = format!("eyJhbGciOiJub25lIn0.{payload}.sig");

    let run = |stored_auth: String, meta: &str, args: &[&str]| {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().to_path_buf();
        std::fs::create_dir_all(home.join(".codex")).unwrap();
        std::fs::write(
            home.join(".codex").join("auth.json"),
            format!(r#"{{"access_token":"{token}"}}"#),
        )
        .unwrap();
        let dir = home.join(".codexctl").join("profiles").join("real");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), stored_auth).unwrap();
        std::fs::write(dir.join("meta.json"), meta).unwrap();
        let output = Command::cargo_bin("codexctl")
            .unwrap()
            .env("HOME", &home)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .args(args)
            .write_stdin("y\n")
            .output()
            .unwrap();
        // Without this the assertions read a file the command never touched: the
        // starting metadata already satisfies one of them, so a save that failed
        // early would pass for the wrong reason.
        assert!(output.status.success(), "{args:?} failed: {output:?}");
        assert!(
            std::fs::read_to_string(dir.join("auth.json"))
                .unwrap()
                .contains(&token),
            "{args:?} did not write the credential"
        );
        std::fs::read_to_string(dir.join("meta.json")).unwrap()
    };

    // Settled as the same account: the established address survives the write.
    let meta = run(
        format!(r#"{{"access_token":"{token}"}}"#),
        r#"{"alias":"real","email":"amir@sawmills.ai","plan":"team","account_id":"acct-team","user_id":"user-a","saved_at":"2026-01-01T00:00:00Z"}"#,
        &["save", "real"],
    );
    assert!(
        meta.contains("amir@sawmills.ai"),
        "the established email was erased: {meta}"
    );

    // Adopted: the previous occupant cannot be shown to be this account, so its
    // address must not label the arriving credential.
    let meta = run(
        "{ not json".to_string(),
        r#"{"alias":"real","email":"someone-else@example.com","plan":null,"saved_at":"2026-01-01T00:00:00Z"}"#,
        &["save", "real", "--allow-adopt"],
    );
    assert!(
        !meta.contains("someone-else@example.com"),
        "an adopted account inherited the old occupant's address: {meta}"
    );
}

/// Claims are not the only proof of ownership. An opaque or pre-claims token
/// gives the seat lookup nothing to match on, so without honouring the exact
/// token the same credential lands under a second alias — the duplicate this
/// whole change exists to prevent.
#[test]
fn save_refuses_a_second_alias_for_an_identical_opaque_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    std::fs::write(
        home.join(".codex").join("auth.json"),
        r#"{"access_token":"opaque-not-a-jwt"}"#,
    )
    .unwrap();

    let save = |alias: &str| {
        Command::cargo_bin("codexctl")
            .unwrap()
            .env("HOME", home)
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .args(["save", alias])
            .write_stdin("y\n")
            .output()
            .unwrap()
    };

    assert!(save("alias-a").status.success());
    let second = save("alias-b");
    assert!(!second.status.success(), "{second:?}");
    let stderr = String::from_utf8(second.stderr).unwrap();
    assert!(stderr.contains("already saved as 'alias-a'"), "{stderr}");

    let mut aliases: Vec<String> = std::fs::read_dir(home.join(".codexctl").join("profiles"))
        .unwrap()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .collect();
    aliases.sort();
    assert_eq!(aliases, vec!["alias-a"], "one credential was saved twice");
}

/// Two profiles already holding one credential is a reason to refuse a third,
/// not a reason to behave as though none held it. A lookup that reports "no
/// single owner" for both cases loses exactly that distinction.
#[test]
fn save_refuses_a_third_alias_for_an_already_duplicated_credential() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path();
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let auth = r#"{"access_token":"opaque-not-a-jwt"}"#;
    std::fs::write(home.join(".codex").join("auth.json"), auth).unwrap();
    // Two aliases already hold it, as an older codexctl could leave them.
    for alias in ["alias-a", "alias-b"] {
        let dir = home.join(".codexctl").join("profiles").join(alias);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("auth.json"), auth).unwrap();
        std::fs::write(
            dir.join("meta.json"),
            format!(
                r#"{{"alias":"{alias}","email":null,"plan":null,"saved_at":"2026-01-01T00:00:00Z"}}"#
            ),
        )
        .unwrap();
    }

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home)
        .env("HTTPS_PROXY", "http://127.0.0.1:1")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("ALL_PROXY", "http://127.0.0.1:1")
        .args(["save", "alias-c"])
        .write_stdin("y\n")
        .output()
        .unwrap();

    assert!(!output.status.success(), "{output:?}");
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("more than one alias"), "{stderr}");
    assert!(
        !home
            .join(".codexctl")
            .join("profiles")
            .join("alias-c")
            .exists(),
        "a third copy was created"
    );
}

#[test]
fn resets_reports_an_incomplete_total_when_a_local_profile_has_no_auth() {
    let home = tempfile::tempdir().unwrap();
    let profile = home.path().join(".codexctl/profiles/broken");
    codexctl::store::ensure_private_dir(&profile).unwrap();
    codexctl::store::atomic_write(
        &profile.join("meta.json"),
        br#"{"alias":"broken","saved_at":"2036-01-01"}"#,
    )
    .unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .arg("resets")
        .output()
        .unwrap();

    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("bad auth.json"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("total is incomplete"));
}

#[test]
fn status_json_returns_one_empty_document_without_messages() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["status", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"version": 2, "accounts": [], "fleet_pace_points": null})
    );
}

#[test]
fn status_json_keeps_failed_profiles_and_unknown_billing() {
    let home = tempfile::tempdir().unwrap();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let dir = paths.profiles_dir().join("broken");
    codexctl::store::atomic_write(
        &dir.join("meta.json"),
        br#"{"alias":"broken","label":"Personal","plan":"pro","saved_at":"2026-10-02T00:00:00Z"}"#,
    )
    .unwrap();
    codexctl::store::atomic_write(&dir.join("auth.json"), b"{}").unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["status", "--json", "--rate-limited"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"version":2,"fleet_pace_points":null,"accounts":[{
            "alias":"broken","label":"Personal","plan":"pro","source":"local",
            "state":"unavailable","pace_points":null,"elapsed_percent":null,"primary_used_percent":null,"secondary_used_percent":null,
            "primary_window_seconds":null,"secondary_window_seconds":null,
            "primary_resets_at":null,"secondary_resets_at":null,
            "resets_at":null,"resets_banked":null,"resets_redeemable":null,"resets_next_expiry":null,"billing_class":"unknown","error":"bad auth.json","usage_age_seconds":null,"usage_stale":null
        }]})
    );
}

#[test]
fn list_json_keeps_local_metadata_without_reading_credentials() {
    let home = tempfile::tempdir().unwrap();
    let paths = codexctl::config::Paths::from_home(home.path().into());
    let dir = paths.profiles_dir().join("offline");
    codexctl::store::atomic_write(
        &dir.join("meta.json"),
        br#"{"alias":"offline","saved_at":"2026-10-02T00:00:00Z"}"#,
    )
    .unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["list", "--json"])
        .output()
        .unwrap();

    assert!(output.status.success(), "{output:?}");
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap(),
        serde_json::json!({"version":2,"fleet_pace_points":null,"accounts":[{
            "alias":"offline","label":null,"plan":null,"source":"local",
            "state":"local","pace_points":null,"elapsed_percent":null,"primary_used_percent":null,"secondary_used_percent":null,
            "primary_window_seconds":null,"secondary_window_seconds":null,
            "primary_resets_at":null,"secondary_resets_at":null,
            "resets_at":null,"resets_banked":null,"resets_redeemable":null,"resets_next_expiry":null,"billing_class":"unknown","error":null,"usage_age_seconds":null,"usage_stale":null
        }]})
    );
}

#[test]
fn local_codex_preserves_split_utf8_and_does_not_recover_429() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    let script = bin.join("codex");
    std::fs::write(
        &script,
        br#"#!/usr/bin/env python3
import os, termios, time
settings = termios.tcgetattr(1)
settings[1] &= ~termios.OPOST
termios.tcsetattr(1, termios.TCSANOW, settings)
for part in [b'\xe2', b'\x94', b'\x82 split\r', b'\n', b'\rX\r']:
    os.write(1, part)
    time.sleep(0.03)
os.write(1, '\n\u2502 exceeded retry limit, last status: 429 \u2502\n'.encode())
time.sleep(0.1)
os.write(1, b'local child completed\n')
"#,
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
    let auth = home.path().join(".codex/auth.json");
    std::fs::create_dir(auth.parent().unwrap()).unwrap();
    std::fs::write(&auth, b"{}").unwrap();
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env("PATH", path)
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .args(["codex", "a prompt"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout).unwrap(),
        "│ split\n\rX\n│ exceeded retry limit, last status: 429 │\nlocal child completed\n"
    );
    assert_eq!(std::fs::read(auth).unwrap(), b"{}");
}

#[test]
fn doctor_json_reports_structured_checks() {
    let home = tempfile::tempdir().unwrap();
    let codex_dir = home.path().join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    std::fs::write(
        codex_dir.join("config.toml"),
        "model_provider = \"openai\"\n",
    )
    .unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["doctor", "--json"])
        .output()
        .unwrap();

    let doc: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("doctor --json must emit valid JSON");
    assert_eq!(
        doc["ok"].as_bool(),
        Some(output.status.success()),
        "doctor JSON `ok` must match exit code"
    );
    let checks = doc["checks"].as_array().expect("checks array");
    assert!(
        checks
            .iter()
            .any(|c| c["id"] == "active_mode" && c["status"] == "warn")
    );
    assert!(
        checks
            .iter()
            .any(|c| c["id"] == "codex_state" && c["status"] == "ok")
    );
}

#[test]
fn whoami_json_reports_none_and_local_modes() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["whoami", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["mode"], "none");

    let work_dir = home.path().join(".codexctl/profiles/work");
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(
        work_dir.join("meta.json"),
        r#"{"alias":"work","email":"a@example.com","plan":"pro","label":"team","saved_at":"2026-12-01T00:00:00Z"}"#,
    )
    .unwrap();
    std::fs::write(home.path().join(".codexctl/active"), "work\n").unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["whoami", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let doc: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(doc["mode"], "local");
    assert_eq!(doc["alias"], "work");
    assert_eq!(doc["email"], "a@example.com");
    assert_eq!(doc["plan"], "pro");
    assert_eq!(doc["label"], "team");
}

#[test]
fn switch_fails_cleanly_without_a_terminal() {
    let home = tempfile::tempdir().unwrap();
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .arg("switch")
        .output()
        .unwrap();
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("interactive terminal"),
        "expected non-TTY refusal in stderr: {stderr}"
    );
}

#[test]
fn unknown_local_profile_suggests_close_alias() {
    let home = tempfile::tempdir().unwrap();
    let work_dir = home.path().join(".codexctl/profiles/work");
    std::fs::create_dir_all(&work_dir).unwrap();
    std::fs::write(
        work_dir.join("meta.json"),
        r#"{"alias":"work","email":"a@example.com","saved_at":"2026-12-01T00:00:00Z"}"#,
    )
    .unwrap();

    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .args(["use", "wrok"])
        .output()
        .unwrap();

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("did you mean: work?"),
        "expected alias suggestion in stderr: {stderr}"
    );
}

#[test]
fn zsh_completions_include_central_aliases_and_codex_account() {
    let output = Command::cargo_bin("codexctl")
        .unwrap()
        .args(["completions", "zsh"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("codexctl complete-aliases"));
    assert!(
        stdout.contains("Pin this launch to one server account without switching other sessions]:ACCOUNT:_codexctl_profiles")
            || stdout.contains("Pin this launch to one server account without switching other sessions.]:ACCOUNT:_codexctl_profiles"),
        "expected codex --account to wire up _codexctl_profiles"
    );
}
