use super::herdr::*;
use super::pty::*;
use super::screen::*;
use super::session::*;
use super::*;

const SESSION_ID: &str = "019e8489-aa28-7071-ab90-16b81c7cfd1d";
const JWT_HDR: &str = "eyJhbGciOiJub25lIn0";

#[test]
fn session_id_from_resume_args_reads_explicit_session() {
    let args = vec!["resume".to_string(), SESSION_ID.to_string()];

    assert_eq!(
        session_id_from_codex_args(&args).as_deref(),
        Some(SESSION_ID)
    );
}

#[test]
fn session_id_from_resume_args_skips_resume_flags() {
    let args = vec![
        "resume".to_string(),
        "--all".to_string(),
        SESSION_ID.to_string(),
    ];

    assert_eq!(
        session_id_from_codex_args(&args).as_deref(),
        Some(SESSION_ID)
    );
}

#[test]
fn session_id_from_resume_args_allows_global_codex_flags() {
    let args = vec![
        "-C".to_string(),
        "/Users/amirjakoby/Code/codexctl".to_string(),
        "resume".to_string(),
        SESSION_ID.to_string(),
    ];

    assert_eq!(
        session_id_from_codex_args(&args).as_deref(),
        Some(SESSION_ID)
    );
}

// Creating the archive requires the Unix open-file check.
#[cfg(unix)]
#[test]
fn restore_before_codex_resume_restores_archived_session_for_fork_and_exec_fork() {
    use crate::state_cap;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let sessions = root.join("sessions/2026/10/19");
    std::fs::create_dir_all(&sessions).unwrap();
    let rollout = sessions.join(format!("rollout-2026-10-19T12-00-00-{SESSION_ID}.jsonl"));
    let content = format!(
        "{{\"timestamp\":\"2026-10-19T12:00:00Z\",\"type\":\"session_meta\",\"payload\":{{\"id\":\"{SESSION_ID}\",\"model_provider\":\"openai\"}}}}\n{}\n",
        "x".repeat(4096)
    );
    std::fs::write(&rollout, &content).unwrap();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(10 * 86_400);
    std::fs::File::options()
        .write(true)
        .open(&rollout)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old_time))
        .unwrap();

    let cap = state_cap::run(&state_cap::StateCapConfig {
        root: root.to_path_buf(),
        max_bytes: 1,
        older_than: std::time::Duration::from_secs(86_400),
        min_free_bytes: 0,
        reserve_bytes: 0,
        apply: true,
    })
    .unwrap();
    assert!(cap.reclaimed_bytes > 0);
    assert!(!rollout.exists());

    restore_before_codex_resume(root, &["fork".to_string(), SESSION_ID.to_string()]).unwrap();
    assert_eq!(std::fs::read_to_string(&rollout).unwrap(), content);

    // Re-cap and confirm `exec fork` restores too.
    std::fs::File::options()
        .write(true)
        .open(&rollout)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(old_time))
        .unwrap();
    let cap2 = state_cap::run(&state_cap::StateCapConfig {
        root: root.to_path_buf(),
        max_bytes: 1,
        older_than: std::time::Duration::from_secs(86_400),
        min_free_bytes: 0,
        reserve_bytes: 0,
        apply: true,
    })
    .unwrap();
    assert!(cap2.reclaimed_bytes > 0);
    assert!(!rollout.exists());

    restore_before_codex_resume(
        root,
        &[
            "exec".to_string(),
            "fork".to_string(),
            "--ephemeral".to_string(),
            SESSION_ID.to_string(),
            "hi".to_string(),
        ],
    )
    .unwrap();
    assert_eq!(std::fs::read_to_string(&rollout).unwrap(), content);
}

#[test]
fn invocation_args_add_current_cwd_when_not_supplied() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");

    assert_eq!(
        invocation_args_for_cwd(&["resume".to_string(), SESSION_ID.to_string()], &cwd),
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
        ]
    );
}

#[test]
fn invocation_args_preserve_explicit_cwd() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");

    assert_eq!(
        invocation_args_for_cwd(
            &[
                "--cd".to_string(),
                "/tmp/other".to_string(),
                "resume".to_string(),
                SESSION_ID.to_string(),
            ],
            &cwd,
        ),
        vec![
            "--cd".to_string(),
            "/tmp/other".to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
        ]
    );
}

#[test]
fn invocation_args_ignore_cwd_after_codex_terminator() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");

    assert_eq!(
        invocation_args_for_cwd(
            &[
                "--".to_string(),
                "--cd".to_string(),
                "/tmp/prompt-text".to_string(),
                "explain".to_string(),
            ],
            &cwd,
        ),
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "--".to_string(),
            "--cd".to_string(),
            "/tmp/prompt-text".to_string(),
            "explain".to_string(),
        ]
    );
}

#[test]
fn preserved_codex_options_stop_at_codex_terminator() {
    assert_eq!(
        preserved_codex_options(&[
            "--".to_string(),
            "--cd".to_string(),
            "/tmp/prompt-text".to_string(),
        ]),
        Vec::<String>::new()
    );
}

#[test]
fn resume_command_index_ignores_prompt_after_codex_terminator() {
    assert_eq!(
        resume_command_index(&[
            "--".to_string(),
            "resume".to_string(),
            SESSION_ID.to_string()
        ]),
        None
    );
}

#[test]
fn alias_for_auth_json_matches_custom_child_auth_by_subject() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    paths.ensure_dirs().unwrap();
    let seat_a_old = format!("{JWT_HDR}.eyJzdWIiOiJzZWF0QSJ9.old");
    let seat_a_live = format!("{JWT_HDR}.eyJzdWIiOiJzZWF0QSJ9.live");
    let seat_b = format!("{JWT_HDR}.eyJzdWIiOiJzZWF0QiJ9.sig");
    write_profile_auth(&paths, "failed@test", &seat_a_old);
    write_profile_auth(&paths, "next@test", &seat_b);
    let custom_auth = tmp.path().join("custom-codex-home").join("auth.json");
    std::fs::create_dir_all(custom_auth.parent().unwrap()).unwrap();
    std::fs::write(
        &custom_auth,
        format!(r#"{{"access_token":"{seat_a_live}"}}"#),
    )
    .unwrap();

    assert_eq!(
        profile::alias_for_auth_json_from(&paths, &custom_auth)
            .unwrap()
            .as_deref(),
        Some("failed@test")
    );
}

#[test]
fn resume_hint_session_id_ignores_unrelated_screen_uuid() {
    let output = format!("run id: aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee\n{SPEND_CAP_MESSAGE}");

    assert_eq!(find_resume_hint_session_id(&output), None);
}

#[test]
fn resume_hint_session_id_reads_codex_resume_hint() {
    let output = format!("To continue, run codex resume {SESSION_ID}\n{SPEND_CAP_MESSAGE}");

    assert_eq!(
        find_resume_hint_session_id(&output).as_deref(),
        Some(SESSION_ID)
    );
}

#[test]
fn spend_cap_seen_requires_codex_error_marker() {
    let output = format!("assistant quoted: {SPEND_CAP_MESSAGE}");

    assert!(!spend_cap_seen(&output));
    assert!(spend_cap_seen(&format!("\u{25a0} {SPEND_CAP_MESSAGE}")));
    assert!(spend_cap_seen(&format!(
        "\u{25a0} {SELF_MANAGED_SPEND_CAP_MESSAGE}"
    )));
}

#[test]
fn rate_limit_detection_rejects_tool_quotes_and_accepts_error_markers() {
    assert!(!rate_limit_seen("└ exceeded retry limit, last status: 429"));
    assert!(!rate_limit_seen(
        "│ tool output: exceeded retry limit, last status: 429 │"
    ));
    assert!(rate_limit_seen("■ exceeded retry limit, last status: 429"));
}

#[test]
fn rate_limit_seen_detects_retry_limit_message() {
    assert!(!rate_limit_seen("exceeded retry limit, last status: 429"));
    assert!(!rate_limit_seen("exceeded\nretry limit, last status: 429"));
    assert!(rate_limit_seen(
        "\u{1b}[31m│ exceeded retry limit, last status: 429 │\u{1b}[0m"
    ));
    assert!(rate_limit_seen(
        "│ exceeded\n│ retry limit, last status: 429 │"
    ));
    assert!(rate_limit_seen(
        "\u{1b}[31mexceeded retry limit, last status: 429\u{2595}\u{1b}[0m"
    ));
    assert!(!rate_limit_seen(
        "assistant quoted: exceeded retry limit, last status: 429"
    ));
    assert!(!rate_limit_seen("last status: 500"));
}

#[test]
fn spend_cap_seen_detects_wrapped_bordered_box() {
    // Codex wraps the message inside a narrow bordered box, splitting it
    // across lines with right borders and padding.
    let boxed = concat!(
        "\u{25a0} You hit your spend cap set by the owner of \u{2595}\n",
        "your workspace. Ask an owner to increase your\u{2595}\n",
        "spend cap to continue.                       \u{2595}\n",
    );

    assert!(spend_cap_seen(boxed));
}

#[test]
fn spend_cap_seen_ignores_ansi_styling_around_box() {
    // Same box, but with SGR color codes and a cursor move between rows.
    let styled = concat!(
        "\u{1b}[1;31m\u{25a0}\u{1b}[0m You hit your spend cap set by the owner of \u{2595}",
        "\u{1b}[2;1Hyour workspace. Ask an owner to increase your\u{2595}",
        "\u{1b}[3;1Hspend cap to continue.                       \u{2595}",
    );

    assert!(spend_cap_seen(styled));
}

#[test]
fn spend_cap_seen_still_requires_message_after_marker() {
    // A bare marker with unrelated text must not trigger recovery.
    assert!(!spend_cap_seen("\u{25a0} build finished with warnings"));
}

#[test]
fn detect_codex_state_reports_idle_for_composer_prompt() {
    let content = concat!(
        "  Built the spend-cap recovery wrapper.\n\n",
        "▌ Ask Codex to do something\n",
        "  ⏎ send   ⌃J newline   /help\n"
    );

    assert_eq!(detect_codex_state(content), HerdrAgentState::Idle);
}

#[test]
fn detect_codex_state_reports_working_on_interrupt_hint() {
    // The live status indicator renders "Working (Xs • esc to interrupt)".
    assert_eq!(
        detect_codex_state("• Working (12s • Esc to interrupt)"),
        HerdrAgentState::Working
    );
}

#[test]
fn detect_codex_state_ignores_interrupt_mentions_in_transcript() {
    // Idle composer whose transcript merely discusses interrupting must stay
    // idle: no live "… to interrupt)" hint is present, only prose.
    let idle = concat!(
        "• The nudge is queued; I'm not interrupting the proof run.\n",
        "  shift+tab to cycle) · esc to interrupt\n",
        "› what is it working on\n",
        "  gpt-5.5 · ~/Code/needle-wide · Context 32% left\n",
    );
    assert_eq!(detect_codex_state(idle), HerdrAgentState::Idle);
}

#[test]
fn detect_codex_state_reports_idle_when_goal_is_paused() {
    // A lingering "Working (… esc to interrupt)" timer above a paused-goal
    // footer must read as idle — a paused goal is not actively pursuing.
    let paused = concat!(
        "• Working (6m 05s • esc to interrupt)\n",
        "\n",
        "› Run /review on my current changes\n",
        "  gpt-5.5 xhigh · ~/Code/needle-wide · Context 91% left · Goal paused (/goal resume)\n",
    );
    assert_eq!(detect_codex_state(paused), HerdrAgentState::Idle);
}

#[test]
fn detect_codex_state_reports_blocked_on_approval_prompts() {
    assert_eq!(
        detect_codex_state("Allow command?  cargo test"),
        HerdrAgentState::Blocked
    );
    assert_eq!(
        detect_codex_state("Run `rm`?\n  Press enter to confirm or Esc to cancel"),
        HerdrAgentState::Blocked
    );
    assert_eq!(
        detect_codex_state("Do you want to apply this change?\n  ❯ Yes   No"),
        HerdrAgentState::Blocked
    );
}

#[test]
fn detect_codex_state_keeps_resume_paused_goal_prompt_non_blocked() {
    let prompt = concat!(
        "  Resume paused goal?\n",
        "› 1. Resume goal   Mark it active and continue when idle\n",
        "  Press enter to confirm or esc to go back\n"
    );

    // Codex's own "go back" goal prompt is not a tool-approval blocker, and
    // codexctl auto-confirms it during recovery; match herdr by not flagging
    // it as Blocked.
    assert_eq!(detect_codex_state(prompt), HerdrAgentState::Idle);
}

#[test]
fn state_watcher_reports_transitions_on_the_rendered_screen() {
    let mut watcher = CodexStateWatcher::new();

    // Working frame ("•" = e2 80 a2, used by Codex's working header).
    assert_eq!(
        watcher
            .observe(b"\x1b[2J\x1b[H\xe2\x80\xa2 Working (3s \xe2\x80\xa2 Esc to interrupt)\r\n"),
        Some(HerdrAgentState::Working)
    );

    // A fresh screen ("\x1b[2J" clears it) that no longer shows the interrupt
    // hint must report Idle, never a stale Working. This is the whole reason
    // detection runs on the rendered screen instead of the byte stream.
    assert_eq!(
        watcher.observe(b"\x1b[2J\x1b[H\xe2\x96\x8c Ask Codex to do something\r\n"),
        Some(HerdrAgentState::Idle)
    );

    // Unchanged screen -> no transition reported.
    assert_eq!(watcher.observe(b"\r\n"), None);

    // Tool-approval prompt -> Blocked.
    assert_eq!(
        watcher.observe(
            b"\x1b[2J\x1b[HAllow command?\r\n  Press enter to confirm or Esc to cancel\r\n"
        ),
        Some(HerdrAgentState::Blocked)
    );
}

#[test]
fn wrapper_reports_codex_agent_to_herdr_while_child_runs() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![CodexRunOutcome::Exited(0)]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let mut reporter = FakeAgentReporter::default();
    let mut consent = DenyBillingConsent;
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        "Continue the previous request.".to_string(),
        cwd,
    );

    let exit = run_with_reporter(
        &options,
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut reporter,
        &mut consent,
        Vec::new(),
    )
    .unwrap();

    assert_eq!(exit, 0);
    assert_eq!(
        reporter.events,
        vec![
            AgentReportEvent::ReportSession {
                session_id: SESSION_ID.to_string(),
            },
            AgentReportEvent::Report {
                state: HerdrAgentState::Unknown,
                session_id: Some(SESSION_ID.to_string()),
            },
            AgentReportEvent::Release,
        ]
    );
}

#[test]
fn herdr_session_reports_use_codex_hook_source() {
    let request = herdr_report_agent_session_request("pane-1", SESSION_ID, 42);

    assert_eq!(request["method"], "pane.report_agent_session");
    assert_eq!(request["params"]["source"], "herdr:codex");
    assert_eq!(request["params"]["agent"], "codex");
    assert_eq!(request["params"]["agent_session_id"], SESSION_ID);
}

#[test]
fn continue_goal_enter_writes_carriage_return() {
    let mut bytes = Vec::new();

    assert!(write_continue_goal_enter(&mut bytes));

    assert_eq!(bytes, b"\r");
}

#[test]
fn resume_paused_goal_prompt_requires_default_resume_action() {
    let prompt = concat!(
        "  Resume paused goal?\n",
        "  Goal: Keep improving the bare goal command.\n\n",
        "› 1. Resume goal   Mark it active and continue when idle\n",
        "  2. Leave paused  Keep it paused; use /goal resume later\n\n",
        "  Press enter to confirm or esc to go back\n"
    );

    assert!(resume_paused_goal_prompt_seen(prompt));
    assert!(!resume_paused_goal_prompt_seen("Resume goal"));
}

#[test]
fn continue_goal_auto_enter_can_retry_after_replayed_prompt_text() {
    let prompt = concat!(
        "  Resume paused goal?\n",
        "  Goal: Keep improving the bare goal command.\n\n",
        "› 1. Resume goal   Mark it active and continue when idle\n",
        "  2. Leave paused  Keep it paused; use /goal resume later\n\n",
        "  Press enter to confirm or esc to go back\n"
    );
    let mut auto_enter = ContinueGoalAutoEnter::default();

    assert!(auto_enter.observe_output(prompt));
    assert!(!auto_enter.observe_output("restored transcript continues\n"));
    assert!(auto_enter.observe_output(prompt));
}

#[test]
fn spend_cap_recovery_switches_profile_and_resumes_session() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        "resume".to_string(),
        cwd.clone(),
    );

    let exit = run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(exit, 0);
    assert_eq!(switcher.switched, vec!["next@test".to_string()]);
    assert!(!runner.calls[0].continue_goal_on_start);
    assert!(!runner.calls[1].continue_goal_on_start);
    assert_eq!(
        runner.calls,
        vec![
            CodexInvocation::new(
                vec![
                    "--cd".to_string(),
                    cwd.display().to_string(),
                    "resume".to_string(),
                    SESSION_ID.to_string(),
                ],
                cwd.clone()
            ),
            CodexInvocation::new(
                vec![
                    "--cd".to_string(),
                    cwd.display().to_string(),
                    "resume".to_string(),
                    SESSION_ID.to_string(),
                    "resume".to_string()
                ],
                cwd,
            )
        ]
    );
}

#[test]
fn spend_cap_recovery_quiet_resumes_and_auto_confirms_paused_goal() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore {
        goal_status: Some(SessionGoalStatus::Paused),
        ..Default::default()
    };
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        "Continue the previous request.".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1],
        CodexInvocation::new(
            vec![
                "--cd".to_string(),
                cwd.display().to_string(),
                "resume".to_string(),
                SESSION_ID.to_string(),
            ],
            cwd,
        )
        .with_continue_goal_on_start()
    );
}

#[test]
fn spend_cap_recovery_discovers_session_for_new_run() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap { session_id: None },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore {
        discovered: Some(SESSION_ID.to_string()),
        ..Default::default()
    };
    let options = WrapperOptions::new(
        vec!["finish this".to_string()],
        "resume".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1],
        CodexInvocation::new(
            vec![
                "--cd".to_string(),
                cwd.display().to_string(),
                "resume".to_string(),
                SESSION_ID.to_string(),
                "resume".to_string()
            ],
            cwd,
        )
    );
}

#[test]
fn spend_cap_recovery_does_not_auto_continue_when_recovery_prompt_is_disabled() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore {
        goal_status: Some(SessionGoalStatus::Paused),
        ..Default::default()
    };
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        String::new(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert!(!runner.calls[1].continue_goal_on_start);
    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
        ]
    );
}

#[test]
fn spend_cap_recovery_preserves_custom_prompt_for_paused_goal() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore {
        goal_status: Some(SessionGoalStatus::Paused),
        ..Default::default()
    };
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        "do X after switching".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert!(!runner.calls[1].continue_goal_on_start);
    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
            "do X after switching".to_string(),
        ]
    );
}

#[test]
fn spend_cap_recovery_preserves_default_prompt_for_budget_limited_goal() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore {
        goal_status: Some(SessionGoalStatus::BudgetLimited),
        ..Default::default()
    };
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        DEFAULT_RECOVERY_PROMPT.to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert!(!runner.calls[1].continue_goal_on_start);
    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
            DEFAULT_RECOVERY_PROMPT.to_string(),
        ]
    );
}

#[test]
fn spend_cap_recovery_prefers_explicit_resume_id_over_detected_uuid() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let unrelated = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(unrelated.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        "Continue the previous request.".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert!(runner.calls[1].args.contains(&SESSION_ID.to_string()));
    assert!(!runner.calls[1].args.contains(&unrelated.to_string()));
}

#[test]
fn spend_cap_recovery_replaces_resume_last_prompt() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap { session_id: None },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec![
            "resume".to_string(),
            "--last".to_string(),
            "fix tests".to_string(),
        ],
        "Continue the previous request.".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            "--last".to_string(),
            "Continue the previous request.".to_string(),
        ]
    );
}

#[test]
fn spend_cap_recovery_appends_resume_last_prompt_when_missing() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap { session_id: None },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec!["resume".to_string(), "--last".to_string()],
        "Continue the previous request.".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            "--last".to_string(),
            "Continue the previous request.".to_string(),
        ]
    );
}

#[test]
fn spend_cap_recovery_replaces_named_resume_prompt() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap { session_id: None },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec![
            "resume".to_string(),
            "release-lane".to_string(),
            "fix tests".to_string(),
        ],
        "Continue the previous request.".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "resume".to_string(),
            "release-lane".to_string(),
            "Continue the previous request.".to_string(),
        ]
    );
}

#[test]
fn session_discovery_ignores_new_files_for_other_cwds() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let mut store = FilesystemSessionStore::new(&paths).unwrap();
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    write_session_file(
        &sessions.join("rollout-other.jsonl"),
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        "/tmp/other",
    );
    write_session_file(
        &sessions.join("rollout-current.jsonl"),
        SESSION_ID,
        "/Users/amirjakoby/Code/codexctl",
    );
    let invocation = CodexInvocation::new(
        vec![
            "--cd".to_string(),
            "/Users/amirjakoby/Code/codexctl".to_string(),
        ],
        PathBuf::from("/Users/amirjakoby/Code/codexctl"),
    );

    assert_eq!(
        store
            .discover_latest_session_id(&invocation)
            .unwrap()
            .as_deref(),
        Some(SESSION_ID)
    );
}

#[test]
fn session_discovery_ignores_new_subagent_files_for_same_cwd() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let mut store = FilesystemSessionStore::new(&paths).unwrap();
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    write_session_file(
        &sessions.join("rollout-current.jsonl"),
        SESSION_ID,
        "/Users/amirjakoby/Code/codexctl",
    );
    std::thread::sleep(std::time::Duration::from_millis(5));
    write_subagent_session_file(
        &sessions.join("rollout-subagent.jsonl"),
        "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        "/Users/amirjakoby/Code/codexctl",
    );
    let invocation = CodexInvocation::new(
        vec![
            "--cd".to_string(),
            "/Users/amirjakoby/Code/codexctl".to_string(),
        ],
        PathBuf::from("/Users/amirjakoby/Code/codexctl"),
    );

    assert_eq!(
        store
            .discover_latest_session_id(&invocation)
            .unwrap()
            .as_deref(),
        Some(SESSION_ID)
    );
}

#[test]
fn session_discovery_skips_invalid_new_session_files() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let mut store = FilesystemSessionStore::new(&paths).unwrap();
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    std::fs::write(sessions.join("rollout-bad.jsonl"), "{not-json\n").unwrap();
    write_session_file(
        &sessions.join("rollout-current.jsonl"),
        SESSION_ID,
        "/Users/amirjakoby/Code/codexctl",
    );
    let invocation = CodexInvocation::new(
        vec![
            "--cd".to_string(),
            "/Users/amirjakoby/Code/codexctl".to_string(),
        ],
        PathBuf::from("/Users/amirjakoby/Code/codexctl"),
    );

    assert_eq!(
        store
            .discover_latest_session_id(&invocation)
            .unwrap()
            .as_deref(),
        Some(SESSION_ID)
    );
}

#[test]
fn session_goal_status_reads_latest_thread_goal_update() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-current.jsonl");
    write_session_file(&path, SESSION_ID, "/Users/amirjakoby/Code/codexctl");
    append_goal_status_line(&path, "paused");
    append_goal_status_line(&path, "usageLimited");

    assert_eq!(
        session_goal_status_from_file(&path, SESSION_ID).unwrap(),
        Some(SessionGoalStatus::UsageLimited)
    );
    assert_eq!(
        session_goal_status_from_file(&path, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap(),
        None
    );
}

#[test]
fn session_goal_status_treats_goal_clear_as_no_goal() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-current.jsonl");
    write_session_file(&path, SESSION_ID, "/Users/amirjakoby/Code/codexctl");
    append_goal_status_line(&path, "paused");
    append_goal_clear_line_for_thread(&path, SESSION_ID);

    assert_eq!(
        session_goal_status_from_file(&path, SESSION_ID).unwrap(),
        None
    );
}

#[test]
fn session_goal_status_accepts_parent_thread_goal_updates() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("rollout-current.jsonl");
    let parent_thread_id = "019e7766-2198-7071-ab90-16b81c7cfd1d";
    write_resumed_session_file(
        &path,
        SESSION_ID,
        parent_thread_id,
        "/Users/amirjakoby/Code/codexctl",
    );
    append_goal_status_line_for_thread(&path, parent_thread_id, "usageLimited");
    append_goal_status_line_for_thread(&path, "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee", "paused");

    assert_eq!(
        session_goal_status_from_file(&path, SESSION_ID).unwrap(),
        Some(SessionGoalStatus::UsageLimited)
    );
    assert_eq!(
        session_goal_status_from_file(&path, "bbbbbbbb-cccc-dddd-eeee-ffffffffffff").unwrap(),
        None
    );
}

#[test]
fn session_store_goal_status_reads_resumed_rollout_for_explicit_parent_session() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    let resumed_session_id = "019e9480-aaaa-7071-ab90-16b81c7cfd1d";
    let path = sessions.join("rollout-resumed.jsonl");
    write_resumed_session_file(
        &path,
        resumed_session_id,
        SESSION_ID,
        "/Users/amirjakoby/Code/codexctl",
    );
    append_goal_status_line_for_thread(&path, SESSION_ID, "paused");

    let mut store = FilesystemSessionStore::new(&paths).unwrap();

    assert_eq!(
        store.goal_status_for_session_id(SESSION_ID).unwrap(),
        Some(SessionGoalStatus::Paused)
    );
}

#[test]
fn session_store_goal_status_skips_newer_rollouts_without_goal_events() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    let older_path = sessions.join("rollout-parent.jsonl");
    write_session_file(&older_path, SESSION_ID, "/Users/amirjakoby/Code/codexctl");
    append_goal_status_line_for_thread(&older_path, SESSION_ID, "paused");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let newer_path = sessions.join("rollout-resumed-empty.jsonl");
    write_resumed_session_file(
        &newer_path,
        "019e9480-cccc-7071-ab90-16b81c7cfd1d",
        SESSION_ID,
        "/Users/amirjakoby/Code/codexctl",
    );

    let mut store = FilesystemSessionStore::new(&paths).unwrap();

    assert_eq!(
        store.goal_status_for_session_id(SESSION_ID).unwrap(),
        Some(SessionGoalStatus::Paused)
    );
}

#[test]
fn session_store_goal_status_stops_at_newer_unparseable_goal_event() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    let older_path = sessions.join("rollout-parent.jsonl");
    write_session_file(&older_path, SESSION_ID, "/Users/amirjakoby/Code/codexctl");
    append_goal_status_line_for_thread(&older_path, SESSION_ID, "paused");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let newer_path = sessions.join("rollout-resumed-new-status.jsonl");
    write_resumed_session_file(
        &newer_path,
        "019e9480-dddd-7071-ab90-16b81c7cfd1d",
        SESSION_ID,
        "/Users/amirjakoby/Code/codexctl",
    );
    append_goal_status_line_for_thread(&newer_path, SESSION_ID, "newTerminalStatus");

    let mut store = FilesystemSessionStore::new(&paths).unwrap();

    assert_eq!(store.goal_status_for_session_id(SESSION_ID).unwrap(), None);
}

#[test]
fn session_store_goal_status_ignores_subagent_rollouts_for_parent_session() {
    let tmp = tempfile::tempdir().unwrap();
    let paths = Paths::from_home(tmp.path().to_path_buf());
    let sessions = paths
        .home
        .join(".codex")
        .join("sessions")
        .join("2026")
        .join("06")
        .join("04");
    std::fs::create_dir_all(&sessions).unwrap();
    let parent_path = sessions.join("rollout-parent.jsonl");
    write_session_file(&parent_path, SESSION_ID, "/Users/amirjakoby/Code/codexctl");
    append_goal_status_line_for_thread(&parent_path, SESSION_ID, "paused");
    std::thread::sleep(std::time::Duration::from_millis(5));
    let subagent_session_id = "019e9480-bbbb-7071-ab90-16b81c7cfd1d";
    let subagent_path = sessions.join("rollout-subagent.jsonl");
    write_subagent_session_file(
        &subagent_path,
        subagent_session_id,
        "/Users/amirjakoby/Code/codexctl",
    );
    append_goal_status_line_for_thread(&subagent_path, subagent_session_id, "complete");

    let mut store = FilesystemSessionStore::new(&paths).unwrap();

    assert_eq!(
        store.goal_status_for_session_id(SESSION_ID).unwrap(),
        Some(SessionGoalStatus::Paused)
    );
}

fn no_bill(alias: &str) -> use_profile::RecoveryCandidate {
    use_profile::RecoveryCandidate {
        alias: alias.to_string(),
        bills_credits: false,
        cost: use_profile::RecoveryCost::Headroom,
    }
}

fn billing(alias: &str) -> use_profile::RecoveryCandidate {
    use_profile::RecoveryCandidate {
        alias: alias.to_string(),
        bills_credits: true,
        cost: use_profile::RecoveryCost::Headroom,
    }
}

/// An exhausted account that only a banked reset can bring back.
fn needs_reset(alias: &str, expires_unused: bool) -> use_profile::RecoveryCandidate {
    use_profile::RecoveryCandidate {
        alias: alias.to_string(),
        bills_credits: false,
        cost: use_profile::RecoveryCost::ResetCredit(use_profile::ResetPlan {
            credit_id: Some(format!("credit-{alias}")),
            expires_at: None,
            expires_unused,
        }),
    }
}

fn run_with_consent(
    options: &WrapperOptions,
    runner: &mut impl CodexRunner,
    switcher: &mut impl ProfileSwitcher,
    sessions: &mut impl SessionStore,
    consent: &mut impl RecoveryConsent,
) -> Result<i32> {
    let mut reporter = None;
    run_with_reporter(
        options,
        runner,
        switcher,
        sessions,
        &mut reporter,
        consent,
        Vec::new(),
    )
}

fn resume_options() -> WrapperOptions {
    WrapperOptions::new(
        vec!["resume".to_string(), SESSION_ID.to_string()],
        DEFAULT_RECOVERY_PROMPT.to_string(),
        PathBuf::from("/Users/amirjakoby/Code/codexctl"),
    )
}

#[test]
fn recovery_loops_through_no_bill_accounts_in_turn() {
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::new(vec![no_bill("amir+2"), no_bill("amir+3")]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = DenyBillingConsent;

    let exit = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    )
    .unwrap();

    assert_eq!(exit, 0);
    assert_eq!(
        switcher.switched,
        vec!["amir+2".to_string(), "amir+3".to_string()]
    );
}

#[test]
fn rate_limit_recovery_is_bounded_to_three_attempts() {
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::RateLimited429 {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::RateLimited429 {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::RateLimited429 {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::RateLimited429 {
            session_id: Some(SESSION_ID.to_string()),
        },
    ]);
    let mut switcher = FakeProfileSwitcher::new(vec![
        no_bill("first"),
        no_bill("second"),
        no_bill("third"),
        no_bill("fourth"),
    ]);
    let mut sessions = FakeSessionStore::default();
    let error = run_with(&resume_options(), &mut runner, &mut switcher, &mut sessions)
        .expect_err("fourth 429 recovery must be refused");

    assert!(error.to_string().contains("3 attempts per hour"));
    assert_eq!(switcher.switched, vec!["first", "second", "third"]);
}

#[test]
fn rate_limit_recovery_never_switches_to_credit_account_without_consent() {
    let mut runner = FakeCodexRunner::new(vec![CodexRunOutcome::RateLimited429 {
        session_id: Some(SESSION_ID.to_string()),
    }]);
    let mut switcher = FakeProfileSwitcher::new(vec![billing("credit")]);
    let mut sessions = FakeSessionStore::default();

    let error = run_with(&resume_options(), &mut runner, &mut switcher, &mut sessions)
        .expect_err("credit recovery must require approval");

    assert!(error.to_string().contains("credit-billing account"));
    assert!(switcher.switched.is_empty());
    assert!(switcher.redeemed.is_empty());
}

#[test]
fn recovery_stops_when_only_billing_account_and_consent_declined() {
    let mut runner = FakeCodexRunner::new(vec![CodexRunOutcome::SpendCap {
        session_id: Some(SESSION_ID.to_string()),
    }]);
    let mut switcher = FakeProfileSwitcher::new(vec![billing("amir@sawmills.ai")]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = RecordingConsent {
        allow: false,
        ..Default::default()
    };

    let result = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    );

    assert!(
        result.is_err(),
        "declined billing switch must stop recovery"
    );
    assert_eq!(consent.asked, vec!["amir@sawmills.ai".to_string()]);
    assert!(
        switcher.switched.is_empty(),
        "must not switch to a billing account without consent"
    );
}

#[test]
fn recovery_switches_to_billing_account_when_consent_granted() {
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::new(vec![billing("amir@sawmills.ai")]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = RecordingConsent {
        allow: true,
        ..Default::default()
    };

    let exit = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    )
    .unwrap();

    assert_eq!(exit, 0);
    assert_eq!(consent.asked, vec!["amir@sawmills.ai".to_string()]);
    assert_eq!(switcher.switched, vec!["amir@sawmills.ai".to_string()]);
}

#[test]
fn recovery_prefers_no_bill_before_asking_for_billing_account() {
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    // No-bill candidate must be used first; the billing seat only after it.
    let mut switcher =
        FakeProfileSwitcher::new(vec![no_bill("amir+2"), billing("amir@sawmills.ai")]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = RecordingConsent {
        allow: true,
        ..Default::default()
    };

    let exit = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    )
    .unwrap();

    assert_eq!(exit, 0);
    // amir+2 (no-bill) switched silently; amir@ asked for only after it.
    assert_eq!(consent.asked, vec!["amir@sawmills.ai".to_string()]);
    assert_eq!(
        switcher.switched,
        vec!["amir+2".to_string(), "amir@sawmills.ai".to_string()]
    );
}

#[test]
fn recovery_redeems_a_banked_reset_when_no_account_has_headroom() {
    // Every account is exhausted; the only way forward is to spend a reset.
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::new(vec![needs_reset("amir+3", false)]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = RecordingConsent {
        allow: true,
        ..Default::default()
    };

    let exit = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    )
    .unwrap();

    assert_eq!(exit, 0);
    assert_eq!(consent.asked_resets, vec!["amir+3".to_string()]);
    assert_eq!(switcher.redeemed, vec!["amir+3".to_string()]);
    assert_eq!(switcher.switched, vec!["amir+3".to_string()]);
    assert!(
        consent.asked.is_empty(),
        "redeeming a reset must not be confused with billing consent"
    );
}

#[test]
fn recovery_does_not_redeem_a_reset_without_approval() {
    let mut runner = FakeCodexRunner::new(vec![CodexRunOutcome::SpendCap {
        session_id: Some(SESSION_ID.to_string()),
    }]);
    let mut switcher = FakeProfileSwitcher::new(vec![needs_reset("amir+3", false)]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = DenyBillingConsent;

    let result = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    );

    assert!(
        result.is_err(),
        "an unapproved redemption must stop recovery"
    );
    assert!(switcher.redeemed.is_empty(), "no credit may be spent");
    assert!(switcher.switched.is_empty());
}

#[test]
fn recovery_switches_before_it_redeems_when_headroom_exists() {
    // A reset costs a scarce credit, so an account that just works wins —
    // the exhausted seat is only reached on the next spend cap.
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher =
        FakeProfileSwitcher::new(vec![no_bill("amir+2"), needs_reset("amir+3", false)]);
    let mut sessions = FakeSessionStore::default();
    let mut consent = RecordingConsent {
        allow: true,
        ..Default::default()
    };

    let exit = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    )
    .unwrap();

    assert_eq!(exit, 0);
    assert_eq!(switcher.switched, vec!["amir+2".to_string()]);
    assert!(
        switcher.redeemed.is_empty(),
        "no credit spent while headroom remains"
    );
}

#[test]
fn recovery_bails_when_no_alternate_account_available() {
    let mut runner = FakeCodexRunner::new(vec![CodexRunOutcome::SpendCap {
        session_id: Some(SESSION_ID.to_string()),
    }]);
    let mut switcher = FakeProfileSwitcher::new(Vec::new());
    let mut sessions = FakeSessionStore::default();
    let mut consent = DenyBillingConsent;

    let result = run_with_consent(
        &resume_options(),
        &mut runner,
        &mut switcher,
        &mut sessions,
        &mut consent,
    );

    assert!(result.is_err(), "no usable account must stop recovery");
    assert!(switcher.switched.is_empty());
}

#[test]
fn allow_billing_flag_approves_without_prompting() {
    // With --allow-billing the consent approves up front, so it works even
    // with no terminal to prompt on (unattended runs).
    let mut consent = InteractiveConsent {
        allow_billing: true,
        allow_resets: false,
    };
    assert!(consent.allow_billing_account("amir@sawmills.ai"));
}

#[test]
fn allow_resets_flag_approves_without_prompting() {
    let mut consent = InteractiveConsent {
        allow_billing: false,
        allow_resets: true,
    };
    assert!(consent.allow_reset_credit("amir@sawmills.ai", &bankable_plan()));
}

#[test]
fn banked_reset_needs_approval_without_the_flag() {
    // No flag and no terminal to prompt on: a scarce credit must not be
    // spent behind the user's back.
    let mut consent = InteractiveConsent {
        allow_billing: true,
        allow_resets: false,
    };
    assert!(
        !consent.allow_reset_credit("amir@sawmills.ai", &bankable_plan()),
        "--allow-billing must not imply permission to spend banked resets"
    );
}

#[test]
fn lapsing_reset_is_redeemed_without_approval() {
    // The credit expires before its window resets, so holding it back
    // cannot pay off — there is nothing for the user to weigh.
    let mut consent = InteractiveConsent {
        allow_billing: false,
        allow_resets: false,
    };
    let plan = use_profile::ResetPlan {
        credit_id: Some("credit-1".to_string()),
        expires_at: None,
        expires_unused: true,
    };
    assert!(consent.allow_reset_credit("amir@sawmills.ai", &plan));
}

fn bankable_plan() -> use_profile::ResetPlan {
    use_profile::ResetPlan {
        credit_id: Some("credit-1".to_string()),
        expires_at: None,
        expires_unused: false,
    }
}

fn write_session_file(path: &std::path::Path, session_id: &str, cwd: &str) {
    let line = serde_json::json!({
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "cwd": cwd,
        }
    });
    std::fs::write(path, format!("{line}\n")).unwrap();
}

fn append_goal_status_line(path: &std::path::Path, status: &str) {
    append_goal_status_line_for_thread(path, SESSION_ID, status);
}

fn append_goal_status_line_for_thread(path: &std::path::Path, thread_id: &str, status: &str) {
    let line = serde_json::json!({
        "type": "event_msg",
        "payload": {
            "type": "thread_goal_updated",
            "threadId": thread_id,
            "goal": {
                "threadId": thread_id,
                "status": status,
                "objective": "finish the task"
            }
        }
    });
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

fn append_goal_clear_line_for_thread(path: &std::path::Path, thread_id: &str) {
    let line = serde_json::json!({
        "type": "event_msg",
        "payload": {
            "type": "thread_goal_cleared",
            "threadId": thread_id
        }
    });
    let mut file = std::fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(file, "{line}").unwrap();
}

fn write_resumed_session_file(
    path: &std::path::Path,
    session_id: &str,
    parent_thread_id: &str,
    cwd: &str,
) {
    let line = serde_json::json!({
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "cwd": cwd,
            "forked_from_id": parent_thread_id,
            "parent_thread_id": parent_thread_id
        }
    });
    std::fs::write(path, format!("{line}\n")).unwrap();
}

fn write_subagent_session_file(path: &std::path::Path, session_id: &str, cwd: &str) {
    let line = serde_json::json!({
        "type": "session_meta",
        "payload": {
            "id": session_id,
            "cwd": cwd,
            "thread_source": "subagent",
            "source": {
                "subagent": {
                    "thread_spawn": {
                        "parent_thread_id": SESSION_ID
                    }
                }
            }
        }
    });
    std::fs::write(path, format!("{line}\n")).unwrap();
}

fn write_profile_auth(paths: &Paths, alias: &str, access_token: &str) {
    let dir = paths.profiles_dir().join(alias);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("auth.json"),
        format!(r#"{{"access_token":"{access_token}"}}"#),
    )
    .unwrap();
    let meta = profile::Meta {
        alias: alias.to_string(),
        saved_at: "2026-01-01T00:00:00Z".to_string(),
        ..profile::Meta::default()
    };
    std::fs::write(
        dir.join("meta.json"),
        serde_json::to_string_pretty(&meta).unwrap(),
    )
    .unwrap();
}

#[test]
fn spend_cap_recovery_preserves_explicit_cwd_and_model() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let explicit_cwd = "/tmp/other-repo".to_string();
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec![
            "--cd".to_string(),
            explicit_cwd.clone(),
            "-m".to_string(),
            "gpt-5".to_string(),
            "finish this".to_string(),
        ],
        "Continue the previous request.".to_string(),
        cwd,
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            explicit_cwd,
            "-m".to_string(),
            "gpt-5".to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
            "Continue the previous request.".to_string(),
        ]
    );
}

#[test]
fn spend_cap_recovery_preserves_resume_relevant_codex_flags() {
    let cwd = PathBuf::from("/Users/amirjakoby/Code/codexctl");
    let mut runner = FakeCodexRunner::new(vec![
        CodexRunOutcome::SpendCap {
            session_id: Some(SESSION_ID.to_string()),
        },
        CodexRunOutcome::Exited(0),
    ]);
    let mut switcher = FakeProfileSwitcher::default();
    let mut sessions = FakeSessionStore::default();
    let options = WrapperOptions::new(
        vec![
            "--full-auto".to_string(),
            "--skip-git-repo-check".to_string(),
            "--local-provider".to_string(),
            "ollama".to_string(),
            "finish this".to_string(),
        ],
        "Continue the previous request.".to_string(),
        cwd.clone(),
    );

    run_with(&options, &mut runner, &mut switcher, &mut sessions).unwrap();

    assert_eq!(
        runner.calls[1].args,
        vec![
            "--cd".to_string(),
            cwd.display().to_string(),
            "--full-auto".to_string(),
            "--skip-git-repo-check".to_string(),
            "--local-provider".to_string(),
            "ollama".to_string(),
            "resume".to_string(),
            SESSION_ID.to_string(),
            "Continue the previous request.".to_string(),
        ]
    );
}

struct FakeProfileSwitcher {
    candidates: Vec<use_profile::RecoveryCandidate>,
    switched: Vec<String>,
    redeemed: Vec<String>,
}

impl FakeProfileSwitcher {
    fn new(candidates: Vec<use_profile::RecoveryCandidate>) -> Self {
        Self {
            candidates,
            switched: Vec::new(),
            redeemed: Vec::new(),
        }
    }
}

impl Default for FakeProfileSwitcher {
    fn default() -> Self {
        Self::new(vec![no_bill("next@test")])
    }
}

impl ProfileSwitcher for FakeProfileSwitcher {
    fn find_recovery_candidate(
        &mut self,
        tried: &[String],
    ) -> anyhow::Result<Option<use_profile::RecoveryCandidate>> {
        Ok(self
            .candidates
            .iter()
            .find(|c| !tried.iter().any(|t| t == &c.alias))
            .cloned())
    }

    fn switch_to(&mut self, alias: &str, _own_session: Option<&str>) -> anyhow::Result<()> {
        self.switched.push(alias.to_string());
        Ok(())
    }

    fn redeem_reset(&mut self, alias: &str, _plan: &use_profile::ResetPlan) -> anyhow::Result<()> {
        self.redeemed.push(alias.to_string());
        Ok(())
    }
}

pub(super) struct DenyBillingConsent;

impl RecoveryConsent for DenyBillingConsent {
    fn allow_billing_account(&mut self, _alias: &str) -> bool {
        false
    }

    fn allow_reset_credit(&mut self, _alias: &str, _plan: &use_profile::ResetPlan) -> bool {
        false
    }
}

#[derive(Default)]
struct RecordingConsent {
    allow: bool,
    asked: Vec<String>,
    asked_resets: Vec<String>,
}

impl RecoveryConsent for RecordingConsent {
    fn allow_billing_account(&mut self, alias: &str) -> bool {
        self.asked.push(alias.to_string());
        self.allow
    }

    fn allow_reset_credit(&mut self, alias: &str, _plan: &use_profile::ResetPlan) -> bool {
        self.asked_resets.push(alias.to_string());
        self.allow
    }
}

#[derive(Default)]
struct FakeSessionStore {
    discovered: Option<String>,
    goal_status: Option<SessionGoalStatus>,
}

impl SessionStore for FakeSessionStore {
    fn discover_latest_session_id(
        &mut self,
        _invocation: &CodexInvocation,
    ) -> anyhow::Result<Option<String>> {
        Ok(self.discovered.clone())
    }

    fn goal_status_for_session_id(
        &mut self,
        _session_id: &str,
    ) -> anyhow::Result<Option<SessionGoalStatus>> {
        Ok(self.goal_status)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AgentReportEvent {
    ReportSession {
        session_id: String,
    },
    Report {
        state: HerdrAgentState,
        session_id: Option<String>,
    },
    Release,
}

#[derive(Default)]
struct FakeAgentReporter {
    events: Vec<AgentReportEvent>,
}

impl AgentReporter for FakeAgentReporter {
    fn report_session(&mut self, session_id: &str) {
        self.events.push(AgentReportEvent::ReportSession {
            session_id: session_id.to_string(),
        });
    }

    fn report(&mut self, state: HerdrAgentState, session_id: Option<&str>) {
        self.events.push(AgentReportEvent::Report {
            state,
            session_id: session_id.map(str::to_string),
        });
    }

    fn release(&mut self) {
        self.events.push(AgentReportEvent::Release);
    }
}

struct FakeCodexRunner {
    calls: Vec<CodexInvocation>,
    outcomes: Vec<CodexRunOutcome>,
}

impl FakeCodexRunner {
    fn new(outcomes: Vec<CodexRunOutcome>) -> Self {
        Self {
            calls: Vec::new(),
            outcomes,
        }
    }
}

impl CodexRunner for FakeCodexRunner {
    fn run_codex(
        &mut self,
        invocation: &CodexInvocation,
        _tried: &[String],
    ) -> anyhow::Result<CodexRunOutcome> {
        self.calls.push(invocation.clone());
        Ok(self.outcomes.remove(0))
    }
}
