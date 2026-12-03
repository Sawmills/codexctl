use std::io::{IsTerminal, Write};

use anyhow::{Result, bail};
use dialoguer::FuzzySelect;

use crate::api;
use crate::commands::codex;
use crate::commands::daemon_sync;
#[cfg(feature = "central-prototype")]
use crate::commands::use_profile;
use crate::config;
use crate::profile;

pub fn run() -> Result<()> {
    #[cfg(feature = "central-prototype")]
    codexctl::central::native::refuse_while_enabled("codexctl switch")?;

    #[cfg(feature = "central-prototype")]
    if codexctl::central::remote::connection()?.is_some() {
        if !std::io::stdin().is_terminal() {
            bail!("codexctl switch requires an interactive terminal; use `codexctl use <alias>`");
        }
        return run_server_switch();
    }

    let paths = config::default_paths()?;
    #[cfg(feature = "central-prototype")]
    let _operation = codexctl::central::native::local_operation(&paths)?;
    if !std::io::stdin().is_terminal() {
        bail!("codexctl switch requires an interactive terminal; use `codexctl use <alias>`");
    }

    let profiles = profile::list_profiles()?;
    if profiles.is_empty() {
        println!("no profiles saved. Use 'codexctl save' to save the current account.");
        return Ok(());
    }

    let active = profile::get_active_from(&paths)?;

    let show_progress = std::io::stderr().is_terminal();
    if show_progress {
        let _ = write!(std::io::stderr(), "Fetching account usage...");
        let _ = std::io::stderr().flush();
    }
    let items: Vec<String> = std::thread::scope(|scope| {
        let handles: Vec<_> = profiles
            .iter()
            .map(|p| {
                let paths = &paths;
                let active = active.as_deref();
                scope.spawn(move || {
                    let auth_path = profile::auth_json_path_for_profile_from(paths, p, active);
                    let usage_info = api::read_auth_json(&auth_path)
                        .ok()
                        .and_then(|auth| {
                            api::fetch_usage(&auth.access_token, auth.account_id.as_deref()).ok()
                        })
                        .map(|usage| usage_summary(&usage))
                        .unwrap_or_default();

                    picker_row(p, &usage_info, active == Some(&p.meta.alias))
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap_or_default())
            .collect()
    });
    if show_progress {
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }

    let selection = FuzzySelect::new()
        .with_prompt("Select account")
        .items(&items)
        .default(0)
        .interact_opt()?;

    match selection {
        Some(idx) => {
            let alias = &profiles[idx].meta.alias;
            let email = profile::switch_to(alias)?;
            println!("switched to {} ({})", alias, email);
            daemon_sync::require_resumed(daemon_sync::after_switch(
                alias,
                &paths.codex_auth_json(),
                daemon_sync::Restart::for_switch(false),
                None,
                codex::DEFAULT_RECOVERY_PROMPT,
            )?)?;
        }
        None => {
            println!("cancelled");
        }
    }
    Ok(())
}

#[cfg(feature = "central-prototype")]
fn run_server_switch() -> Result<()> {
    let show_progress = std::io::stderr().is_terminal();
    if show_progress {
        let _ = write!(std::io::stderr(), "Fetching server accounts...");
        let _ = std::io::stderr().flush();
    }
    let accounts = codexctl::central::remote::catalog_accounts()?;
    if show_progress {
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }
    let Some(mut accounts) = accounts else {
        println!("not connected to an account server. Run `codexctl connect --server <url>`.");
        return Ok(());
    };
    if accounts.is_empty() {
        println!("no server accounts available. Run `codexctl login <alias>` to add one.");
        return Ok(());
    }
    let active = codexctl::central::native::active_alias()?;
    accounts.sort_by(|a, b| a.alias.cmp(&b.alias));

    let items: Vec<String> = accounts
        .iter()
        .map(|account| server_picker_row(account, active.as_deref() == Some(&account.alias)))
        .collect();
    let default_idx = active
        .as_deref()
        .and_then(|name| accounts.iter().position(|a| a.alias == name))
        .unwrap_or(0);

    let selection = FuzzySelect::new()
        .with_prompt("Select server account")
        .items(&items)
        .default(default_idx)
        .interact_opt()?;

    match selection {
        Some(idx) => {
            let account = &accounts[idx];
            if !account.available {
                bail!(
                    "server account {} is unavailable; renew it with `codexctl login {}`",
                    account.alias,
                    account.alias
                );
            }
            use_profile::run(Some(&account.alias), false, false, false)
        }
        None => {
            println!("cancelled");
            Ok(())
        }
    }
}

#[cfg(feature = "central-prototype")]
fn server_picker_row(account: &codexctl::central::managed::Account, is_active: bool) -> String {
    let label = account
        .label
        .as_deref()
        .map(|l| format!(" — {l}"))
        .unwrap_or_default();
    let plan = account.plan.as_deref().unwrap_or("-");
    let usage = if !account.available {
        " — unavailable".to_owned()
    } else if let Some(used) = account.secondary_used.or(account.primary_used) {
        let reset = codexctl::status_format::format_window_reset(account.resets_at);
        if reset == "-" {
            format!(" — {used:.0}% used")
        } else {
            format!(" — {used:.0}% used ({reset})")
        }
    } else {
        String::new()
    };
    let marker = if is_active { " *" } else { "" };
    format!("{}{label} [{plan}]{usage}{marker}", account.alias)
}

/// One row of the fuzzy picker.
///
/// The label goes in the text because the picker matches on it: typing `team`
/// has to find the profile labeled `team`. This is the only place a label
/// influences selection, and the operator still confirms the highlighted row.
fn picker_row(p: &profile::Profile, usage_info: &str, is_active: bool) -> String {
    let email = p.meta.email.as_deref().unwrap_or("-");
    let plan = p.meta.plan.as_deref().unwrap_or("-");
    let label = p
        .meta
        .label
        .as_deref()
        .map(|label| format!(" — {label}"))
        .unwrap_or_default();
    let marker = if is_active { " *" } else { "" };
    format!(
        "{}{label} ({email}) [{plan}]{usage_info}{marker}",
        p.meta.alias
    )
}

fn usage_summary(usage: &api::RateLimitResponse) -> String {
    let Some(rate_limit) = &usage.rate_limit else {
        return String::new();
    };
    let windows: Vec<_> = rate_limit
        .windows()
        .map(|(position, window)| {
            let label = window.duration_label().unwrap_or_else(|| {
                if position == 0 {
                    "primary".to_string()
                } else {
                    "secondary".to_string()
                }
            });
            format!("{label}: {:.0}%", window.used_percent)
        })
        .collect();
    if windows.is_empty() {
        String::new()
    } else {
        format!(" — {}", windows.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile_with(alias: &str, label: Option<&str>) -> profile::Profile {
        profile::Profile {
            meta: profile::Meta {
                alias: alias.to_string(),
                label: label.map(str::to_string),
                email: Some("amir@sawmills.ai".to_string()),
                account_id: None,
                user_id: None,
                plan: Some("pro".to_string()),
                saved_at: "2026-12-02T00:00:00Z".to_string(),
            },
            dir: std::path::PathBuf::from("/tmp/profile"),
        }
    }

    #[test]
    fn picker_row_includes_label_so_fuzzy_search_matches_it() {
        let row = picker_row(&profile_with("work", Some("personal")), "", false);
        assert_eq!(row, "work — personal (amir@sawmills.ai) [pro]");
    }

    #[test]
    fn picker_row_omits_label_separator_when_unlabeled() {
        let row = picker_row(&profile_with("work", None), "", true);
        assert_eq!(row, "work (amir@sawmills.ai) [pro] *");
    }
}
