mod herdr;
mod pty;
mod screen;
mod session;
#[cfg(test)]
mod tests;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
#[cfg(feature = "central-prototype")]
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

use crate::api;
use crate::commands::resets;
use crate::commands::use_profile;
use crate::config::{self, Paths};
use crate::profile;

use herdr::{AgentReporter, HerdrAgentReporter, HerdrAgentState};
use pty::PtyCodexRunner;
use session::{
    FilesystemSessionStore, SessionGoalStatus, codex_auth_json_for_child,
    failed_alias_for_child_auth, invocation_args_for_cwd, preserved_codex_options,
    resume_args_for_session, resume_args_with_recovery_prompt, resume_command_index,
};
pub(crate) use session::{restore_before_codex_resume, session_id_from_codex_args};

const SPEND_CAP_MESSAGE: &str = "You hit your spend cap set by the owner of your workspace. Ask an owner to increase your spend cap to continue.";
const SELF_MANAGED_SPEND_CAP_MESSAGE: &str =
    "You hit your spend cap set in your workspace. Increase your spend cap to continue.";
const RATE_LIMIT_MESSAGE: &str = "exceeded retry limit, last status: 429";
const USAGE_LIMIT_MESSAGE: &str = "You’ve hit your usage limit.";
pub const DEFAULT_RECOVERY_PROMPT: &str = "Continue the previous request.";

pub fn run(
    account: Option<&str>,
    args: &[String],
    recovery_prompt: &str,
    allow_billing: bool,
    allow_resets: bool,
) -> Result<i32> {
    let cwd = std::env::current_dir().context("failed to get current directory")?;
    let paths = config::default_paths()?;
    restore_before_codex_resume(&paths.codex_home(), args)?;
    #[cfg(feature = "central-prototype")]
    let service_mode = codexctl::central::service_account::enabled()?;
    #[cfg(feature = "central-prototype")]
    if service_mode && (allow_billing || allow_resets) {
        bail!("service jobs cannot approve billing or banked resets");
    }
    if let Some(alias) = account {
        #[cfg(feature = "central-prototype")]
        return codexctl::central::native::run_pinned_codex(
            alias,
            &invocation_args_for_cwd(args, &cwd),
            allow_billing,
        );
        #[cfg(not(feature = "central-prototype"))]
        bail!("server account launch for {alias} requires central support");
    }
    if let Err(error) = HerdrAgentReporter::prepare_private_pty() {
        eprintln!("codexctl: herdr agent hint skipped: {error:#}");
    }
    #[cfg(feature = "central-prototype")]
    let selected_central_launch = if service_mode
        || (codexctl::central::native::central_active()?
            && codexctl::central::remote::connection()?.is_some())
    {
        codexctl::central::native::pinned_arguments(args)?;
        codexctl::central::native::require_central_resume_compatible(
            &paths.codex_home(),
            args,
            None,
            false,
        )?;
        match codexctl::central::remote::select_codex_account_for_model(args)
            .and_then(|alias| codexctl::central::native::prepare_included_codex(&alias))
        {
            Ok(launch) => {
                eprintln!(
                    "codexctl: selected included account {} (least loaded)",
                    launch.alias()
                );
                Some(launch)
            }
            Err(error) => {
                if service_mode || codexctl::central::remote::effective_model(args)?.is_some() {
                    return Err(error);
                }
                // The lender's lanes come first: never fall back onto a
                // borrowed account at the borrower backoff.
                codexctl::central::loans::guard_borrowed_fallback()?;
                eprintln!(
                    "codexctl: automatic account selection unavailable ({error:#}); using the current account"
                );
                None
            }
        }
    } else {
        None
    };
    #[cfg(feature = "central-prototype")]
    let selected_central_alias = selected_central_launch
        .as_ref()
        .map(|launch| launch.alias().to_owned());
    #[cfg(feature = "central-prototype")]
    // Automatic central launches use a private account connection so the host
    // pointer and unrelated sessions remain unchanged while 429 recovery runs.
    let central_mode = selected_central_launch.is_some();
    #[cfg(not(feature = "central-prototype"))]
    let selected_central_alias: Option<String> = None;
    #[cfg(feature = "central-prototype")]
    let central_launch = Arc::new(Mutex::new(selected_central_launch));
    #[cfg(feature = "central-prototype")]
    if !central_mode
        && let Some(code) =
            codexctl::central::native::run_codex(&invocation_args_for_cwd(args, &cwd))?
    {
        return Ok(code);
    }
    #[cfg(feature = "central-prototype")]
    let _operation = (!central_mode)
        .then(|| codexctl::central::native::local_operation(&paths))
        .transpose()?;
    let mut reporter = HerdrAgentReporter::from_env();
    let mut runner = PtyCodexRunner::new(
        reporter.clone(),
        #[cfg(feature = "central-prototype")]
        Arc::clone(&central_launch),
    );
    let failed_alias = selected_central_alias.or_else(|| failed_alias_for_child_auth(&paths));
    let mut switcher: Box<dyn ProfileSwitcher> = {
        #[cfg(feature = "central-prototype")]
        if central_mode {
            Box::new(CentralProfileSwitcher::new(Arc::clone(&central_launch)))
        } else {
            Box::new(LocalProfileSwitcher::new(&paths))
        }
        #[cfg(not(feature = "central-prototype"))]
        Box::new(LocalProfileSwitcher::new(&paths))
    };
    let mut sessions = FilesystemSessionStore::new(&paths)?;
    let mut consent = InteractiveConsent {
        allow_billing,
        allow_resets,
    };
    let options = WrapperOptions::new(args.to_vec(), recovery_prompt.to_string(), cwd);
    // The account that hit the cap is already active; never switch back to it.
    let initial_tried: Vec<String> = failed_alias.into_iter().collect();
    let result = run_with_reporter(
        &options,
        &mut runner,
        switcher.as_mut(),
        &mut sessions,
        &mut reporter,
        &mut consent,
        initial_tried,
    );
    #[cfg(feature = "central-prototype")]
    if let Some(launch) = central_launch
        .lock()
        .map_err(|_| anyhow::anyhow!("central launch state lock poisoned"))?
        .take()
    {
        launch.close()?;
    }
    result
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CodexRunOutcome {
    Exited(i32),
    SpendCap {
        session_id: Option<String>,
    },
    RateLimited429 {
        session_id: Option<String>,
    },
    Capacity {
        session_id: Option<String>,
        alias: String,
    },
}

#[derive(Default)]
struct CapacityDecision {
    #[cfg(feature = "central-prototype")]
    generation: u64,
    selected: Option<(String, String)>,
}

trait CodexRunner {
    fn run_codex(
        &mut self,
        invocation: &CodexInvocation,
        tried: &[String],
    ) -> Result<CodexRunOutcome>;
}

trait ProfileSwitcher {
    /// Pick the next recovery account, excluding any `tried` aliases.
    fn find_recovery_candidate(
        &mut self,
        tried: &[String],
    ) -> Result<Option<use_profile::RecoveryCandidate>>;

    /// Switch the child Codex auth to `alias`. `own_session` is the session
    /// the wrapper resumes itself, so a daemon restart must not resume it too.
    fn switch_to(&mut self, alias: &str, own_session: Option<&str>) -> Result<()>;

    /// Redeem `alias`'s banked reset so its exhausted window clears.
    fn redeem_reset(&mut self, alias: &str, plan: &use_profile::ResetPlan) -> Result<()>;
}

/// Decides whether recovery may spend something the user cares about: credits
/// ($) on an overage-open account, or one of a scarce pool of banked resets.
trait RecoveryConsent {
    fn allow_billing_account(&mut self, alias: &str) -> bool;

    fn allow_reset_credit(&mut self, alias: &str, plan: &use_profile::ResetPlan) -> bool;
}

trait SessionStore {
    fn discover_latest_session_id(
        &mut self,
        invocation: &CodexInvocation,
    ) -> Result<Option<String>>;

    fn goal_status_for_session_id(&mut self, session_id: &str)
    -> Result<Option<SessionGoalStatus>>;
}

#[derive(Debug, Clone)]
struct WrapperOptions {
    args: Vec<String>,
    recovery_prompt: String,
    cwd: PathBuf,
}

impl WrapperOptions {
    fn new(args: Vec<String>, recovery_prompt: String, cwd: PathBuf) -> Self {
        Self {
            args,
            recovery_prompt,
            cwd,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CodexInvocation {
    args: Vec<String>,
    cwd: PathBuf,
    continue_goal_on_start: bool,
}

impl CodexInvocation {
    fn new(args: Vec<String>, cwd: PathBuf) -> Self {
        Self {
            args,
            cwd,
            continue_goal_on_start: false,
        }
    }

    fn from_forwarded_args(args: &[String], cwd: &std::path::Path) -> Self {
        Self::new(invocation_args_for_cwd(args, cwd), cwd.to_path_buf())
    }

    fn with_continue_goal_on_start(mut self) -> Self {
        self.continue_goal_on_start = true;
        self
    }
}

#[cfg(test)]
fn run_with(
    options: &WrapperOptions,
    runner: &mut impl CodexRunner,
    switcher: &mut impl ProfileSwitcher,
    sessions: &mut impl SessionStore,
) -> Result<i32> {
    let mut reporter = None;
    let mut consent = tests::DenyBillingConsent;
    run_with_reporter(
        options,
        runner,
        switcher,
        sessions,
        &mut reporter,
        &mut consent,
        Vec::new(),
    )
}

fn run_with_reporter(
    options: &WrapperOptions,
    runner: &mut impl CodexRunner,
    switcher: &mut (impl ProfileSwitcher + ?Sized),
    sessions: &mut impl SessionStore,
    reporter: &mut impl AgentReporter,
    consent: &mut impl RecoveryConsent,
    initial_tried: Vec<String>,
) -> Result<i32> {
    let session_id = session_id_from_codex_args(&options.args);
    if let Some(session_id) = session_id.as_deref() {
        reporter.report_session(session_id);
    }
    reporter.report(HerdrAgentState::Unknown, session_id.as_deref());
    let result = run_with_reporter_inner(
        options,
        runner,
        switcher,
        sessions,
        reporter,
        consent,
        initial_tried,
    );
    reporter.release();
    result
}

fn run_with_reporter_inner(
    options: &WrapperOptions,
    runner: &mut impl CodexRunner,
    switcher: &mut (impl ProfileSwitcher + ?Sized),
    sessions: &mut impl SessionStore,
    reporter: &mut impl AgentReporter,
    consent: &mut impl RecoveryConsent,
    mut tried: Vec<String>,
) -> Result<i32> {
    let mut invocation = CodexInvocation::from_forwarded_args(&options.args, &options.cwd);
    // The resume invocation is built once on the first stop and reused for
    // every subsequent switch, since each switch resumes the same session.
    let mut recovery: Option<CodexInvocation> = None;
    let mut rate_limit_recoveries = Vec::new();

    loop {
        match runner.run_codex(&invocation, &tried)? {
            CodexRunOutcome::Exited(code) => return Ok(code),
            outcome @ (CodexRunOutcome::SpendCap { .. }
            | CodexRunOutcome::RateLimited429 { .. }
            | CodexRunOutcome::Capacity { .. }) => {
                let capacity = matches!(outcome, CodexRunOutcome::Capacity { .. });
                let (session_id, rate_limited, capacity_alias) = match outcome {
                    CodexRunOutcome::SpendCap { session_id } => (session_id, false, None),
                    CodexRunOutcome::RateLimited429 { session_id } => (session_id, true, None),
                    CodexRunOutcome::Capacity { session_id, alias } => {
                        (session_id, false, Some(alias))
                    }
                    CodexRunOutcome::Exited(_) => unreachable!(),
                };
                if rate_limited {
                    let now = Instant::now();
                    rate_limit_recoveries
                        .retain(|at| now.duration_since(*at) < Duration::from_secs(3600));
                    if rate_limit_recoveries.len() >= 3 {
                        bail!(
                            "Codex stopped after repeated 429 responses; recovery is limited to 3 attempts per hour"
                        );
                    }
                    rate_limit_recoveries.push(now);
                }
                if recovery.is_none() {
                    let plan = recovery_plan(options, session_id, sessions)?;
                    let mut rec = CodexInvocation::from_forwarded_args(&plan.args, &options.cwd);
                    let recovery_session_id = session_id_from_codex_args(&rec.args);
                    if let Some(session_id) = recovery_session_id.as_deref() {
                        reporter.report_session(session_id);
                    }
                    reporter.report(HerdrAgentState::Unknown, recovery_session_id.as_deref());
                    if plan.continue_paused_goal_on_prompt {
                        rec = rec.with_continue_goal_on_start();
                    }
                    recovery = Some(rec);
                }

                let candidate = if capacity {
                    let alias =
                        capacity_alias.context("capacity recovery lacks an approved account")?;
                    use_profile::RecoveryCandidate {
                        alias,
                        bills_credits: false,
                        cost: use_profile::RecoveryCost::Headroom,
                    }
                } else if rate_limited {
                    loop {
                        let Some(candidate) = switcher.find_recovery_candidate(&tried)? else {
                            bail!(
                                "429 rate limit reached and no alternate included account is available"
                            );
                        };
                        if candidate.reset_plan().is_some() {
                            tried.push(candidate.alias);
                            continue;
                        }
                        break candidate;
                    }
                } else {
                    let Some(candidate) = switcher.find_recovery_candidate(&tried)? else {
                        bail!(
                            "spend cap reached and no alternate rate-limited account is available to switch to"
                        );
                    };
                    candidate
                };

                if rate_limited
                    && candidate.bills_credits
                    && !consent.allow_billing_account(&candidate.alias)
                {
                    bail!(
                        "429 rate limit reached; switching to credit-billing account {} was not approved",
                        candidate.alias
                    );
                }
                if !rate_limited && !capacity && candidate.bills_credits {
                    eprintln!("codexctl: spend cap reached; only credit-billing accounts remain.");
                    if !consent.allow_billing_account(&candidate.alias) {
                        bail!(
                            "spend cap reached; switching to credit-billing account {} was not approved",
                            candidate.alias
                        );
                    }
                } else if !rate_limited && !capacity && candidate.reset_plan().is_none() {
                    eprintln!("codexctl: spend cap detected; switching to a no-overage account");
                }

                if rate_limited {
                    eprintln!(
                        "codexctl: 429 rate limit detected; switching to least-loaded included account {}",
                        candidate.alias
                    );
                }

                if rate_limited || capacity {
                    // Capacity and 429 recovery never spend a banked reset.
                } else if let Some(plan) = candidate.reset_plan() {
                    eprintln!(
                        "codexctl: no account has rate-limit headroom left; {} can redeem a banked reset.",
                        candidate.alias
                    );
                    if !consent.allow_reset_credit(&candidate.alias, plan) {
                        bail!(
                            "spend cap reached; redeeming a banked reset for {} was not approved",
                            candidate.alias
                        );
                    }
                    switcher.redeem_reset(&candidate.alias, plan)?;
                }

                let next = recovery.clone().expect("recovery invocation set above");
                let own_session = session_id_from_codex_args(&next.args);
                switcher.switch_to(&candidate.alias, own_session.as_deref())?;
                tried.push(candidate.alias);

                eprintln!("codexctl: running `codex {}`", next.args.join(" "));
                invocation = next;
            }
        }
    }
}

struct RecoveryPlan {
    args: Vec<String>,
    continue_paused_goal_on_prompt: bool,
}

fn recovery_plan(
    options: &WrapperOptions,
    detected_session_id: Option<String>,
    sessions: &mut impl SessionStore,
) -> Result<RecoveryPlan> {
    let mut session_id = session_id_from_codex_args(&options.args).or(detected_session_id);
    if session_id.is_none() {
        let invocation = CodexInvocation::from_forwarded_args(&options.args, &options.cwd);
        session_id = sessions.discover_latest_session_id(&invocation)?;
    }

    if let Some(session_id) = session_id {
        let continue_paused_goal_on_prompt =
            should_continue_paused_goal_on_recovery(options, &session_id, sessions)?;
        let recovery_prompt = if continue_paused_goal_on_prompt {
            ""
        } else {
            &options.recovery_prompt
        };
        return Ok(RecoveryPlan {
            args: resume_args_for_session(
                preserved_codex_options(&options.args),
                &session_id,
                recovery_prompt,
            ),
            continue_paused_goal_on_prompt,
        });
    }

    if resume_command_index(&options.args).is_some() {
        return Ok(RecoveryPlan {
            args: resume_args_with_recovery_prompt(&options.args, &options.recovery_prompt),
            continue_paused_goal_on_prompt: false,
        });
    }

    bail!("spend cap detected, but no Codex session id was available to resume")
}

fn should_continue_paused_goal_on_recovery(
    options: &WrapperOptions,
    session_id: &str,
    sessions: &mut impl SessionStore,
) -> Result<bool> {
    if options.recovery_prompt.trim().is_empty() {
        return Ok(false);
    }
    if options.recovery_prompt != DEFAULT_RECOVERY_PROMPT {
        return Ok(false);
    }

    Ok(sessions
        .goal_status_for_session_id(session_id)?
        .is_some_and(SessionGoalStatus::prompts_on_quiet_resume))
}

struct LocalProfileSwitcher {
    auth_json: PathBuf,
}

impl LocalProfileSwitcher {
    fn new(paths: &Paths) -> Self {
        Self {
            auth_json: codex_auth_json_for_child(paths),
        }
    }
}

impl ProfileSwitcher for LocalProfileSwitcher {
    fn find_recovery_candidate(
        &mut self,
        tried: &[String],
    ) -> Result<Option<use_profile::RecoveryCandidate>> {
        use_profile::find_recovery_candidate(tried)
    }

    fn switch_to(&mut self, alias: &str, own_session: Option<&str>) -> Result<()> {
        // Inside a pinned lane the outgoing token is this lane's own account,
        // and the switch is about to overwrite it. Fold it back under the alias
        // the launch named first: subject alone cannot name it when one seat is
        // saved under two aliases, and by the time `exec` captures on exit the
        // home already holds the recovered account instead.
        if let Ok(pinned_alias) = std::env::var(super::exec::PINNED_ALIAS_ENV)
            && !pinned_alias.is_empty()
            && let Ok(paths) = config::default_paths()
            && let Err(error) =
                profile::capture_exec_auth_from(&paths, &self.auth_json, &pinned_alias)
        {
            eprintln!("warning: failed to capture tokens for profile '{pinned_alias}': {error:#}");
        }
        let email = profile::switch_to_auth_json(alias, &self.auth_json)?;
        eprintln!("codexctl: switched to {alias} ({email})");
        // Every session on a shared daemon runs on its one account, so the cap
        // that stopped this session stopped them all. Restart it unasked; the
        // relaunch below would otherwise attach to the old account again.
        let unresumed = super::daemon_sync::after_switch(
            alias,
            &self.auth_json,
            super::daemon_sync::Restart::Always,
            own_session,
            DEFAULT_RECOVERY_PROMPT,
        )?;
        // The daemon runs the new account now, so this session's own recovery
        // can still go ahead; the others only need a manual resume.
        if let Err(error) = super::daemon_sync::require_resumed(unresumed) {
            eprintln!("codexctl: warning: {error:#}");
        }
        Ok(())
    }

    fn redeem_reset(&mut self, alias: &str, plan: &use_profile::ResetPlan) -> Result<()> {
        redeem_local_reset(alias, plan)
    }
}

#[cfg(feature = "central-prototype")]
struct CentralProfileSwitcher {
    launch: Arc<Mutex<Option<codexctl::central::native::PinnedLaunch>>>,
}

#[cfg(feature = "central-prototype")]
impl CentralProfileSwitcher {
    fn new(launch: Arc<Mutex<Option<codexctl::central::native::PinnedLaunch>>>) -> Self {
        Self { launch }
    }
}

#[cfg(feature = "central-prototype")]
impl ProfileSwitcher for CentralProfileSwitcher {
    fn find_recovery_candidate(
        &mut self,
        tried: &[String],
    ) -> Result<Option<use_profile::RecoveryCandidate>> {
        Ok(
            codexctl::central::remote::find_rate_limit_recovery_candidate(tried)?.map(|alias| {
                use_profile::RecoveryCandidate {
                    alias,
                    bills_credits: false,
                    cost: use_profile::RecoveryCost::Headroom,
                }
            }),
        )
    }

    fn switch_to(&mut self, alias: &str, _own_session: Option<&str>) -> Result<()> {
        let mut launch = codexctl::central::native::prepare_included_codex(alias)?;
        let mut slot = self
            .launch
            .lock()
            .map_err(|_| anyhow::anyhow!("central launch state lock poisoned"))?;
        if let Some(previous) = slot.take() {
            launch = launch.replace(previous)?;
        }
        *slot = Some(launch);
        Ok(())
    }

    fn redeem_reset(&mut self, alias: &str, plan: &use_profile::ResetPlan) -> Result<()> {
        redeem_local_reset(alias, plan)
    }
}

fn redeem_local_reset(alias: &str, plan: &use_profile::ResetPlan) -> Result<()> {
    let response = resets::redeem(alias, plan.credit_id.as_deref())?;
    resets::report_outcome(alias, &response);
    if response.code != api::ConsumeResetCode::Reset {
        bail!("redeeming a banked reset for {alias} did not clear its rate limit");
    }
    // Let the cleared window land before Codex restarts against it.
    resets::settle_after_redeem(alias);
    Ok(())
}

struct InteractiveConsent {
    /// Set by `--allow-billing`: approve credit-billing accounts without asking,
    /// for unattended runs.
    allow_billing: bool,
    /// Set by `--allow-resets`: approve spending banked resets without asking.
    allow_resets: bool,
}

impl RecoveryConsent for InteractiveConsent {
    fn allow_reset_credit(&mut self, alias: &str, plan: &use_profile::ResetPlan) -> bool {
        // The same policy `codexctl use` applies, reported on stderr so it does
        // not land in the wrapped Codex output.
        resets::approve_redemption(
            alias,
            plan.expires_at,
            plan.expires_unused,
            self.allow_resets,
            &mut std::io::stderr(),
        )
    }

    fn allow_billing_account(&mut self, alias: &str) -> bool {
        if self.allow_billing {
            eprintln!("codexctl: --allow-billing set; switching to {alias} (may use credits)");
            return true;
        }
        // Only ask when a human can answer; otherwise refuse so recovery never
        // bills credits unattended.
        if !std::io::stdin().is_terminal() {
            eprintln!(
                "codexctl: not switching to {alias} (no terminal to approve credit billing; pass --allow-billing to allow)"
            );
            return false;
        }
        eprint!("codexctl: switch to {alias} and allow it to use credits? [y/N] ");
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return false;
        }
        matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
    }
}
