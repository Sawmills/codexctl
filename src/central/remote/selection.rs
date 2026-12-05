//! Automatic server account selection, rate-limit recovery, reset planning,
//! and model-aware capacity planning.

use super::{catalog, check, resets, secret};
use crate::api;
use crate::central::{
    capacity, loans, managed::Account, native, resets::Outcome as ResetOutcome, transport,
};
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::time::{Duration, Instant};

const RATE_LIMIT_SWITCH_THRESHOLD: f64 = 95.0;

fn at_switch_threshold(account: &Account) -> bool {
    [account.primary_used, account.secondary_used]
        .into_iter()
        .flatten()
        .any(|used| used.is_finite() && used >= RATE_LIMIT_SWITCH_THRESHOLD)
}

/// Owned accounts rank first; a borrowed account enters below the borrower backoff.
pub fn select(accounts: &[Account]) -> Result<String> {
    loans::owned_then_borrowed(accounts, select_included)
}

fn select_included(accounts: &[Account]) -> Result<String> {
    let most = std::env::var("CODEXCTL_SELECT").ok().is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "most-available" | "most_available" | "headroom" | "legacy" | "off" | "false"
        )
    });
    let score = |a: &Account| a.usage_score.unwrap_or(f64::MAX);
    let eligible: Vec<_> = accounts
        .iter()
        .filter(|a| {
            a.available
                && !a.usage_stale
                && a.billing_class == api::BillingClass::RateLimited
                && (a.primary_used.is_some() || a.secondary_used.is_some())
        })
        .collect();
    // Rate-limited accounts are the no-bill class. Keep it ahead of accounts
    // that need credit billing, and avoid moving to a nearly exhausted seat
    // while another rate-limited seat still has headroom.
    let has_below_switch_threshold = eligible.iter().any(|a| !at_switch_threshold(a));
    eligible
        .into_iter()
        .filter(|a| !has_below_switch_threshold || !at_switch_threshold(a))
        .min_by(|a, b| {
            let by_score = score(a).total_cmp(&score(b));
            let exhausted_a = score(a) >= 500.0;
            let exhausted_b = score(b) >= 500.0;
            exhausted_a.cmp(&exhausted_b).then_with(|| {
                if most || exhausted_a {
                    by_score
                } else {
                    a.resets_at
                        .unwrap_or(i64::MAX)
                        .cmp(&b.resets_at.unwrap_or(i64::MAX))
                        .then(by_score)
                }
            })
        })
        .map(|a| a.alias.clone())
        .context("no available account with verified included usage; select an alias explicitly to approve credit billing")
}

/// Select an included account for a fresh `codexctl codex` launch.
///
/// Launches spread across the accounts that the server says are currently in
/// use. Usage-based accounts and exhausted windows never enter this list.
pub fn select_for_codex(accounts: &[Account]) -> Result<String> {
    select_for_codex_excluding(accounts, &[])
}

pub(super) fn select_for_codex_excluding(
    accounts: &[Account],
    excluded: &[String],
) -> Result<String> {
    loans::owned_then_borrowed(accounts, |accounts| select_least_loaded(accounts, excluded))
}

fn select_least_loaded(accounts: &[Account], excluded: &[String]) -> Result<String> {
    accounts
        .iter()
        .filter(|account| {
            !excluded
                .iter()
                .any(|alias| alias.eq_ignore_ascii_case(&account.alias))
                && account.available
                && account.live_sessions.is_some()
                && !account.usage_stale
                && account.billing_class == api::BillingClass::RateLimited
                && [account.primary_used, account.secondary_used]
                    .into_iter()
                    .flatten()
                    .next()
                    .is_some()
                && [account.primary_used, account.secondary_used]
                    .into_iter()
                    .flatten()
                    .all(|used| used.is_finite() && used < 100.0)
        })
        .min_by(|left, right| {
            left.live_sessions
                .cmp(&right.live_sessions)
                .then_with(|| {
                    left.recent_429_rate
                        .unwrap_or(f64::MAX)
                        .total_cmp(&right.recent_429_rate.unwrap_or(f64::MAX))
                })
                .then_with(|| {
                    left.usage_score
                        .unwrap_or(f64::MAX)
                        .total_cmp(&right.usage_score.unwrap_or(f64::MAX))
                })
                .then_with(|| left.alias.cmp(&right.alias))
        })
        .map(|account| account.alias.clone())
        .context("no available included account with rate-limit headroom")
}

pub(crate) fn select_codex_account() -> Result<String> {
    let catalog = catalog()?.context("codex launch requires a connected account server")?;
    let mut accounts = catalog.accounts;
    let rates = recent_429_rates(accounts.iter().map(|account| account.alias.as_str()));
    for account in &mut accounts {
        account.recent_429_rate = rates.get(&account.alias).copied();
    }
    select_for_codex(&accounts)
}

fn recent_429_rates<'a>(
    aliases: impl IntoIterator<Item = &'a str>,
) -> std::collections::BTreeMap<String, f64> {
    let wanted: std::collections::BTreeSet<_> = aliases.into_iter().collect();
    let Ok(report) = recent_429_report() else {
        return std::collections::BTreeMap::new();
    };
    report
        .get("accounts")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| {
            let alias = row.get("account")?.as_str()?;
            wanted
                .contains(alias)
                .then_some((alias.to_owned(), row.get("rate_429")?.as_f64()?))
        })
        .collect()
}

fn recent_429_report() -> Result<Value> {
    use std::{io::Seek, os::unix::process::CommandExt, process::Stdio};

    // A regular file cannot fill a pipe or wait for a descendant to close it.
    let mut output = tempfile::tempfile()?;
    let signals = native::LaunchSignals::register()?;
    let result = (|| {
        let mut child = std::process::Command::new(std::env::current_exe()?)
            .args(["rate", "--json", "--minutes", "10"])
            .process_group(0)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(Stdio::null())
            .spawn()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let signal = signals.received();
            if signal != 0 {
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                child.wait().context("reap cancelled rate collector")?;
                bail!("rate collection cancelled");
            }
            match child.try_wait() {
                Ok(Some(status)) => {
                    if !status.success() {
                        bail!("rate collection failed");
                    }
                    output.rewind()?;
                    return serde_json::from_reader(output).context("invalid rate report");
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                result => {
                    // Include rate's status/ps children, which may hold network or DB waits.
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                    child.wait().context("reap rate collector")?;
                    result.context("wait for rate collector")?;
                    bail!("rate collection timed out");
                }
            }
        }
    })();
    signals.reraise()?;
    result
}

/// Find the next server account for a 429 recovery. This deliberately shares
/// the fresh-launch ordering and never offers a reset as a recovery action.
pub(crate) fn find_rate_limit_recovery_candidate(tried: &[String]) -> Result<Option<String>> {
    let Some(catalog) = catalog()? else {
        return Ok(None);
    };
    let mut accounts = catalog.accounts;
    let rates = recent_429_rates(accounts.iter().map(|account| account.alias.as_str()));
    for account in &mut accounts {
        account.recent_429_rate = rates.get(&account.alias).copied();
    }
    Ok(select_for_codex_excluding(&accounts, tried).ok())
}

/// Plan a reset only after included headroom is unavailable. Spending is deferred
/// until native activation has checked the home and account migration fences.
pub(in crate::central) fn select_for_activation(
    accounts: &[Account],
    allow_resets: bool,
) -> Result<(String, bool)> {
    let ready: Vec<_> = accounts
        .iter()
        .filter(|a| {
            [a.primary_used, a.secondary_used]
                .into_iter()
                .flatten()
                .all(|used| used.is_finite() && (0.0..100.0).contains(&used))
        })
        .cloned()
        .collect();
    if let Ok(alias) = select(&ready) {
        return Ok((alias, false));
    }
    if !allow_resets {
        return select(accounts).map(|alias| (alias, false));
    }
    let inventory = resets()?.context("account server disconnected")?;
    let mut candidates = Vec::new();
    for account in accounts {
        // Only the lender redeems a banked reset (ADR 0004).
        if account.loan.is_some()
            || !account.available
            || account.usage_stale
            || account.billing_class == api::BillingClass::UsageBased
            || !account
                .plan
                .as_deref()
                .is_some_and(api::is_known_rate_limited_plan)
            || ![account.primary_used, account.secondary_used]
                .into_iter()
                .flatten()
                .any(|used| used.is_finite() && used >= 100.0)
        {
            continue;
        }
        let Some(reset) = inventory.accounts.iter().find(|r| r.alias == account.alias) else {
            continue;
        };
        if let ResetOutcome::Read {
            applicable,
            credits,
            ..
        } = &reset.outcome
            && *applicable > 0
            && let Some(expiry) = credits
                .iter()
                .filter(|c| c.is_available())
                .filter(|c| {
                    c.expires_at_timestamp()
                        .is_none_or(|t| t > chrono::Utc::now().timestamp())
                })
                .map(|c| c.expires_at_timestamp().unwrap_or(i64::MAX))
                .min()
        {
            candidates.push((expiry, account.alias.clone()));
        }
    }
    candidates.sort();
    candidates
        .into_iter()
        .next()
        .map(|(_, alias)| (alias, true))
        .context("no included headroom or qualifying banked reset is available")
}

/// Resolve a model only when the CLI or configuration names it exactly.
pub(crate) fn effective_model(args: &[String]) -> Result<Option<String>> {
    let paths = crate::config::default_paths()?;
    let path = paths.codex_home().join("config.toml");
    let doc = if path.try_exists()? {
        std::fs::read_to_string(path)?.parse::<toml_edit::DocumentMut>()?
    } else {
        toml_edit::DocumentMut::new()
    };
    let profile = doc.get("profile").and_then(toml_edit::Item::as_str);
    let mut model = profile
        .and_then(|p| doc.get("profiles")?.get(p)?.get("model")?.as_str())
        .or_else(|| doc.get("model").and_then(toml_edit::Item::as_str))
        .map(str::to_owned);
    let normalized = native::pinned_arguments(args)?;
    let mut arguments = normalized.iter();
    while let Some(arg) = arguments.next() {
        if arg == "--" {
            break;
        }
        if arg == "--model" || arg == "-m" {
            model = arguments.next().cloned();
        } else if let Some(value) = arg
            .strip_prefix("--model=")
            .or_else(|| arg.strip_prefix("-m").filter(|v| !v.is_empty()))
        {
            model = Some(value.into());
        } else if (arg == "-c" || arg == "--config")
            && let Some(value) = arguments.next()
        {
            let parsed = value.parse::<toml_edit::DocumentMut>();
            if let Some((key, raw)) = value.split_once('=')
                && key.trim() == "model"
            {
                model = Some(
                    parsed
                        .ok()
                        .and_then(|doc| {
                            doc.get("model")
                                .and_then(toml_edit::Item::as_str)
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| raw.trim().to_owned()),
                );
            }
        }
    }
    Ok(model.filter(|m| crate::RELAY_KNOWN_MODELS.contains(&m.as_str())))
}

fn capacity_plan(
    args: &[String],
    session: Option<&str>,
    tried: &[String],
) -> Result<Option<String>> {
    let model =
        effective_model(args)?.context("capacity recovery requires an exact known model")?;
    let catalog = catalog()?.context("capacity recovery requires an account server")?;
    let connection = catalog.connection;
    let rates = recent_429_rates(catalog.accounts.iter().map(|a| a.alias.as_str()));
    let input = capacity::PlanRequest {
        model,
        session_id: session.map(str::to_owned),
        failed_alias: tried.last().cloned(),
        tried: tried.to_vec(),
        recent_429_rates: rates,
    };
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        transport::origin(&connection.server)?;
        let response: capacity::Plan = check(
            transport::blocking()?
                .post(format!(
                    "{}/v1/capacity/plan",
                    connection.server.trim_end_matches('/')
                ))
                .timeout(Duration::from_secs(3))
                .bearer_auth(secret(&connection)?)
                .json(&input)
                .send()?,
        )?
        .json()?;
        if let Some(alias) = response.alias {
            return Ok(Some(alias));
        }
        if session.is_some()
            && response.reason.as_deref() == Some("evidence_pending")
            && Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        bail!(
            "capacity policy stopped: {}",
            response.reason.as_deref().unwrap_or("invalid_plan")
        );
    }
}

pub(crate) fn select_codex_account_for_model(args: &[String]) -> Result<String> {
    if effective_model(args)?.is_none() {
        return select_codex_account();
    }
    capacity_plan(args, None, &[])?.context("capacity policy: no available included account")
}

pub(crate) fn capacity_recovery_candidate(
    args: &[String],
    session: &str,
    tried: &[String],
) -> Result<Option<String>> {
    capacity_plan(args, Some(session), tried)
}
