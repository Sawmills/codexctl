use std::io::{IsTerminal, Write};
use std::sync::Mutex;

use anyhow::{Result, bail};
use dialoguer::FuzzySelect;

use crate::api;
use crate::commands::codex;
use crate::commands::daemon_sync;
#[cfg(feature = "central-prototype")]
use crate::commands::use_profile;
use crate::config;
use crate::profile;

const MAX_USAGE_FETCH_WORKERS: usize = 4;

pub fn run() -> Result<()> {
    #[cfg(feature = "central-prototype")]
    codexctl::central::native::refuse_while_enabled("codexctl switch")?;

    #[cfg(feature = "central-prototype")]
    if codexctl::central::remote::connection()?.is_some() {
        if !std::io::stdin().is_terminal() {
            bail!("codexctl switch requires an interactive terminal; use `codexctl use <alias>`");
        }
        return run_connected_switch();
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
    let items = fetch_local_picker_rows(&paths, &profiles, active.as_deref());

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

fn fetch_local_picker_rows(
    paths: &config::Paths,
    profiles: &[profile::Profile],
    active: Option<&str>,
) -> Vec<String> {
    let show_progress = std::io::stderr().is_terminal();
    if show_progress {
        let _ = write!(std::io::stderr(), "Fetching account usage...");
        let _ = std::io::stderr().flush();
    }
    let worker_count = profiles.len().clamp(1, MAX_USAGE_FETCH_WORKERS);
    let next_index = Mutex::new(0usize);
    let results: Mutex<Vec<Option<String>>> = Mutex::new(vec![None; profiles.len()]);
    std::thread::scope(|scope| {
        for _ in 0..worker_count {
            scope.spawn(|| {
                loop {
                    let idx = {
                        let mut guard = next_index.lock().unwrap();
                        if *guard >= profiles.len() {
                            break;
                        }
                        let i = *guard;
                        *guard += 1;
                        i
                    };
                    let p = &profiles[idx];
                    let auth_path = profile::auth_json_path_for_profile_from(paths, p, active);
                    let usage_info = api::read_auth_json(&auth_path)
                        .ok()
                        .and_then(|auth| {
                            api::fetch_usage(&auth.access_token, auth.account_id.as_deref()).ok()
                        })
                        .map(|usage| usage_summary(&usage))
                        .unwrap_or_default();
                    let row = picker_row(p, &usage_info, active == Some(&p.meta.alias));
                    results.lock().unwrap()[idx] = Some(row);
                }
            });
        }
    });
    if show_progress {
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(Option::unwrap_or_default)
        .collect()
}

#[cfg(feature = "central-prototype")]
enum ConnectedChoice {
    Server { alias: String, available: bool },
    Local { alias: String },
}

#[cfg(feature = "central-prototype")]
fn run_connected_switch() -> Result<()> {
    let show_progress = std::io::stderr().is_terminal();
    if show_progress {
        let _ = write!(std::io::stderr(), "Fetching server accounts...");
        let _ = std::io::stderr().flush();
    }
    let fetched = codexctl::central::remote::accounts();
    if show_progress {
        let _ = write!(std::io::stderr(), "\r\x1b[2K");
        let _ = std::io::stderr().flush();
    }
    let Some(mut accounts) = fetched? else {
        println!("not connected to an account server. Run `codexctl connect --server <url>`.");
        return Ok(());
    };
    let paths = config::default_paths()?;
    let local_profiles = profile::list_profiles_from(&paths).unwrap_or_default();
    if accounts.is_empty() && local_profiles.is_empty() {
        println!("no accounts available. Run `codexctl login <alias>` to add one.");
        return Ok(());
    }

    let active_server = codexctl::central::native::active_alias()?;
    let active_local = if active_server.is_none() {
        profile::get_active_from(&paths)?
    } else {
        None
    };

    accounts.sort_by(|a, b| a.alias.cmp(&b.alias));
    let mut choices = Vec::new();
    let mut items = Vec::new();
    let mut default_idx = 0usize;

    for account in &accounts {
        let is_active = active_server.as_deref() == Some(&account.alias);
        if is_active {
            default_idx = items.len();
        }
        items.push(server_picker_row(account, is_active));
        choices.push(ConnectedChoice::Server {
            alias: account.alias.clone(),
            available: account.available,
        });
    }
    for local in &local_profiles {
        if accounts
            .iter()
            .any(|a| a.alias.eq_ignore_ascii_case(&local.meta.alias))
        {
            continue;
        }
        let is_active = active_local.as_deref() == Some(&local.meta.alias);
        if is_active {
            default_idx = items.len();
        }
        items.push(format!("{} [local]", picker_row(local, "", is_active)));
        choices.push(ConnectedChoice::Local {
            alias: local.meta.alias.clone(),
        });
    }

    let selection = FuzzySelect::new()
        .with_prompt("Select account")
        .items(&items)
        .default(default_idx)
        .interact_opt()?;

    match selection {
        Some(idx) => match &choices[idx] {
            ConnectedChoice::Server { alias, available } => {
                if !available {
                    bail!(
                        "server account {alias} is unavailable; renew it with `codexctl login {alias}`"
                    );
                }
                let restart_daemon = if crate::daemon::running_pid(&paths.codex_home()).is_some() {
                    dialoguer::Confirm::new()
                        .with_prompt(
                            "Codex app-server daemon is running. Restart it to apply the switch?",
                        )
                        .default(false)
                        .interact()?
                } else {
                    false
                };
                use_profile::run(Some(alias), false, false, restart_daemon)
            }
            ConnectedChoice::Local { alias } => use_profile::run(Some(alias), false, false, false),
        },
        None => {
            println!("cancelled");
            Ok(())
        }
    }
}

#[cfg(feature = "central-prototype")]
fn sanitize_picker_text(text: &str, max_chars: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(max_chars)
        .collect()
}

#[cfg(feature = "central-prototype")]
fn server_picker_row(account: &codexctl::central::managed::Account, is_active: bool) -> String {
    let alias = sanitize_picker_text(&account.alias, 80);
    let label = account
        .label
        .as_deref()
        .map(|l| format!(" — {}", sanitize_picker_text(l, 60)))
        .unwrap_or_default();
    let plan = sanitize_picker_text(account.plan.as_deref().unwrap_or("-"), 40);
    let usage = if !account.available {
        " — unavailable".to_owned()
    } else {
        let mut parts = Vec::new();
        if let Some(short) = account.primary_used {
            parts.push(format!("5h: {short:.0}%"));
        }
        if let Some(long) = account.secondary_used {
            parts.push(format!("7d: {long:.0}%"));
        }
        if parts.is_empty() {
            String::new()
        } else {
            let reset = codexctl::status_format::format_window_reset(account.resets_at);
            if reset == "-" {
                format!(" — {}", parts.join(", "))
            } else {
                format!(" — {} ({reset})", parts.join(", "))
            }
        }
    };
    let marker = if is_active { " *" } else { "" };
    format!("{alias}{label} [{plan}]{usage}{marker}")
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
