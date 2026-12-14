//! Diagnostic health checks (`codexctl doctor [--json]`).

#[cfg(all(feature = "central-prototype", any(target_os = "macos", test)))]
mod local_work;

use std::io::IsTerminal;
use std::path::Path;
use std::process::Command;

use anyhow::Result;
use serde::Serialize;

use crate::config;
use crate::profile;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Ok,
    Warn,
    Error,
}

#[derive(Debug, Clone, Serialize)]
pub struct CheckResult {
    pub id: &'static str,
    pub label: &'static str,
    pub status: Severity,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    ok: bool,
    checks: Vec<CheckResult>,
}

pub fn run(json: bool) -> Result<i32> {
    let paths = config::default_paths()?;
    let mut checks = vec![check_codex_binary(), check_active_mode(&paths)];
    #[cfg(feature = "central-prototype")]
    if let Some(app_auth_check) = check_app_auth() {
        checks.push(app_auth_check);
        #[cfg(target_os = "macos")]
        if let Some(work) = local_work::check(&paths.home) {
            checks.push(work);
        }
    }
    #[cfg(feature = "central-prototype")]
    if let Some(server_check) = check_account_server() {
        checks.push(server_check);
    }
    checks.push(check_local_profiles(&paths));
    checks.push(check_codex_state(&paths));

    let has_errors = checks.iter().any(|c| c.status == Severity::Error);
    if json {
        let report = DoctorReport {
            ok: !has_errors,
            checks,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        render_human(&checks);
    }

    Ok(if has_errors { 1 } else { 0 })
}

fn check_codex_binary() -> CheckResult {
    match Command::new("codex").arg("--version").output() {
        Ok(output) if output.status.success() => {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            let detail = if version.is_empty() {
                "installed (version unknown)".to_owned()
            } else {
                version
            };
            CheckResult {
                id: "codex_cli",
                label: "Codex CLI",
                status: Severity::Ok,
                detail,
                fix: None,
            }
        }
        Ok(output) => CheckResult {
            id: "codex_cli",
            label: "Codex CLI",
            status: Severity::Error,
            detail: format!("`codex --version` exited with {}", output.status),
            fix: Some("Reinstall OpenAI Codex CLI and confirm `codex --version` works".into()),
        },
        Err(error) => CheckResult {
            id: "codex_cli",
            label: "Codex CLI",
            status: Severity::Error,
            detail: format!("not found on PATH ({error})"),
            fix: Some("Install Codex CLI (https://developers.openai.com/codex/cli)".into()),
        },
    }
}

fn check_active_mode(paths: &config::Paths) -> CheckResult {
    let config_path = paths.codex_home().join("config.toml");
    let configured_provider = std::fs::read_to_string(&config_path).ok().and_then(|text| {
        text.lines().find_map(|line| {
            let trimmed = line.trim();
            let value = trimmed.strip_prefix("model_provider")?.trim();
            let value = value.strip_prefix('=')?.trim();
            Some(value.trim_matches(['"', '\'']).to_owned())
        })
    });

    #[cfg(feature = "central-prototype")]
    {
        match crate::central::native::active_alias() {
            Ok(Some(alias)) => {
                return CheckResult {
                    id: "active_mode",
                    label: "Active mode",
                    status: Severity::Ok,
                    detail: format!(
                        "account server (`codexctl-central`), active account `{alias}`"
                    ),
                    fix: None,
                };
            }
            Ok(None) => {}
            Err(error) => {
                return CheckResult {
                    id: "active_mode",
                    label: "Active mode",
                    status: Severity::Error,
                    detail: format!("central provider configuration is broken: {error:#}"),
                    fix: Some("Run `codexctl use <alias>` or `codexctl disconnect`".into()),
                };
            }
        }
        if let Ok(Some(app_auth)) = crate::central::native::app_auth_snapshot() {
            let effective_provider = configured_provider.as_deref().unwrap_or("openai");
            if app_auth.file_is_ours && effective_provider == "openai" {
                return CheckResult {
                    id: "active_mode",
                    label: "Active mode",
                    status: Severity::Ok,
                    detail: format!(
                        "desktop app-auth (`openai` provider), pinned to `{}`",
                        app_auth.alias
                    ),
                    fix: None,
                };
            }
            return CheckResult {
                id: "active_mode",
                label: "Active mode",
                status: Severity::Warn,
                detail: format!(
                    "app-auth configured for `{}`, but provider is `{effective_provider}` and auth.json is {}",
                    app_auth.alias, app_auth.file_status
                ),
                fix: Some(format!(
                    "Run `codexctl app-auth enable --account {}` or `codexctl app-auth disable`",
                    app_auth.alias
                )),
            };
        }
    }

    match profile::get_active_from(paths) {
        Ok(Some(alias)) => CheckResult {
            id: "active_mode",
            label: "Active mode",
            status: Severity::Ok,
            detail: format!(
                "local profile `{alias}` (provider: {})",
                configured_provider.as_deref().unwrap_or("openai")
            ),
            fix: None,
        },
        Ok(None) => CheckResult {
            id: "active_mode",
            label: "Active mode",
            status: Severity::Warn,
            detail: format!(
                "no active codexctl profile or server account (config provider: {})",
                configured_provider.as_deref().unwrap_or("default")
            ),
            fix: Some("Run `codexctl use` (server) or `codexctl save <alias>` (local)".into()),
        },
        Err(error) => CheckResult {
            id: "active_mode",
            label: "Active mode",
            status: Severity::Error,
            detail: format!("cannot read active profile marker: {error:#}"),
            fix: Some("Inspect ~/.codexctl/active and run `codexctl use <alias>`".into()),
        },
    }
}

#[cfg(feature = "central-prototype")]
fn check_app_auth() -> Option<CheckResult> {
    let snap = match crate::central::native::app_auth_snapshot() {
        Ok(Some(snap)) => snap,
        Ok(None) => return None,
        Err(error) => {
            return Some(CheckResult {
                id: "app_auth",
                label: "Desktop app-auth",
                status: Severity::Error,
                detail: format!("cannot read app-auth state: {error:#}"),
                fix: Some("Run `codexctl app-auth status` to inspect".into()),
            });
        }
    };

    if !snap.file_is_ours {
        return Some(CheckResult {
            id: "app_auth",
            label: "Desktop app-auth",
            status: Severity::Error,
            detail: format!(
                "account `{}`: auth.json is {}",
                snap.alias, snap.file_status
            ),
            fix: Some(format!(
                "Run `codexctl app-auth enable --account {}` (or `codexctl app-auth disable`)",
                snap.alias
            )),
        });
    }
    if snap.token_expires_in_minutes.is_some_and(|mins| mins <= 0) {
        return Some(CheckResult {
            id: "app_auth",
            label: "Desktop app-auth",
            status: Severity::Error,
            detail: format!("account `{}`: cached token has expired", snap.alias),
            fix: Some(format!(
                "Run `codexctl app-auth refresh` or renew with `codexctl login {}`",
                snap.alias
            )),
        });
    }
    if snap.last_ok == Some(false) {
        let expiry = snap
            .token_expires_in_minutes
            .map(|m| format!("; cached token expires in {m} min"))
            .unwrap_or_default();
        return Some(CheckResult {
            id: "app_auth",
            label: "Desktop app-auth",
            status: Severity::Warn,
            detail: format!(
                "account `{}` refresh failed: {}{expiry}",
                snap.alias,
                snap.last_detail.as_deref().unwrap_or("unknown error")
            ),
            fix: Some(format!(
                "Check `codexctl status` and re-login if needed (`codexctl login {}`), or switch with `codexctl app-auth enable --account <alias>`",
                snap.alias
            )),
        });
    }
    if !snap.agent_installed {
        return Some(CheckResult {
            id: "app_auth",
            label: "Desktop app-auth",
            status: Severity::Warn,
            detail: format!(
                "account `{}` ({}; background refresh agent not installed)",
                snap.alias, snap.file_status
            ),
            fix: Some(format!(
                "Re-enable without `--no-agent`: `codexctl app-auth enable --account {}`",
                snap.alias
            )),
        });
    }
    Some(CheckResult {
        id: "app_auth",
        label: "Desktop app-auth",
        status: Severity::Ok,
        detail: format!(
            "account `{}` ({}, agent installed)",
            snap.alias, snap.file_status
        ),
        fix: None,
    })
}

#[cfg(feature = "central-prototype")]
fn check_account_server() -> Option<CheckResult> {
    let conn = match crate::central::remote::connection() {
        Ok(Some(conn)) => conn,
        Ok(None) => return None,
        Err(error) => {
            return Some(CheckResult {
                id: "account_server",
                label: "Account server",
                status: Severity::Error,
                detail: format!("connection metadata unreadable: {error:#}"),
                fix: Some("Run `codexctl disconnect --forget` and reconnect".into()),
            });
        }
    };
    match crate::central::remote::accounts() {
        Ok(Some(accounts)) => {
            let total = accounts.len();
            let unavailable: Vec<&str> = accounts
                .iter()
                .filter(|a| !a.available)
                .map(|a| a.alias.as_str())
                .collect();
            let stale: Vec<&str> = accounts
                .iter()
                .filter(|a| a.available && a.usage_stale)
                .map(|a| a.alias.as_str())
                .collect();
            if unavailable.is_empty() && stale.is_empty() {
                Some(CheckResult {
                    id: "account_server",
                    label: "Account server",
                    status: Severity::Ok,
                    detail: format!(
                        "connected to {} ({total}/{total} accounts healthy)",
                        conn.server
                    ),
                    fix: None,
                })
            } else {
                let mut parts = Vec::new();
                if !unavailable.is_empty() {
                    parts.push(format!("unavailable: {}", unavailable.join(", ")));
                }
                if !stale.is_empty() {
                    parts.push(format!("stale usage: {}", stale.join(", ")));
                }
                let healthy = total.saturating_sub(unavailable.len());
                let first_fix = unavailable.first().copied().map(|alias| {
                    format!("Run `codexctl status` or renew with `codexctl login {alias}`")
                });
                Some(CheckResult {
                    id: "account_server",
                    label: "Account server",
                    status: Severity::Warn,
                    detail: format!(
                        "connected to {} ({healthy}/{total} available; {})",
                        conn.server,
                        parts.join("; ")
                    ),
                    fix: first_fix.or_else(|| Some("Run `codexctl status` for details".into())),
                })
            }
        }
        Ok(None) => None,
        Err(error) => Some(CheckResult {
            id: "account_server",
            label: "Account server",
            status: Severity::Error,
            detail: format!("unreachable at {}: {error:#}", conn.server),
            fix: Some("Verify network/VPN access or run `codexctl status`".into()),
        }),
    }
}

fn check_local_profiles(paths: &config::Paths) -> CheckResult {
    match profile::list_profiles_from(paths) {
        Ok(profiles) => CheckResult {
            id: "local_profiles",
            label: "Local profiles",
            status: Severity::Ok,
            detail: if profiles.is_empty() {
                "none saved".to_owned()
            } else {
                format!("{} saved", profiles.len())
            },
            fix: None,
        },
        Err(error) => CheckResult {
            id: "local_profiles",
            label: "Local profiles",
            status: Severity::Error,
            detail: format!("cannot read local profile store: {error:#}"),
            fix: Some("Inspect ~/.codexctl/profiles permissions".into()),
        },
    }
}

fn check_codex_state(paths: &config::Paths) -> CheckResult {
    let home = paths.codex_home();
    if !home.exists() {
        return CheckResult {
            id: "codex_state",
            label: "Codex home",
            status: Severity::Warn,
            detail: format!("{} does not exist yet", home.display()),
            fix: Some("Run `codex` once or `codexctl use` to initialize ~/.codex".into()),
        };
    }
    let sessions_dir = home.join("sessions");
    let has_sessions = sessions_dir.is_dir();
    let sqlite_bytes = match sqlite_total_bytes(&home) {
        Ok(bytes) => bytes,
        Err(error) => {
            return CheckResult {
                id: "codex_state",
                label: "Codex home",
                status: Severity::Error,
                detail: format!("cannot inspect {}: {error}", home.display()),
                fix: Some(format!("Check permissions on {}", home.display())),
            };
        }
    };
    let mb = sqlite_bytes as f64 / (1024.0 * 1024.0);
    let status = if sqlite_bytes > 2 * 1024 * 1024 * 1024 {
        Severity::Warn
    } else {
        Severity::Ok
    };
    let fix = (status == Severity::Warn).then(|| {
        "Run `codexctl state cap --max-bytes 21474836480` to inspect reclaimable Codex state".into()
    });
    CheckResult {
        id: "codex_state",
        label: "Codex home",
        status,
        detail: format!(
            "{} (SQLite state: {mb:.1} MiB, sessions: {})",
            home.display(),
            if has_sessions { "present" } else { "empty" }
        ),
        fix,
    }
}

fn sqlite_total_bytes(home: &Path) -> std::io::Result<u64> {
    let mut total = 0u64;
    for entry in std::fs::read_dir(home)? {
        let entry = entry?;
        let name = entry.file_name();
        if name.to_str().is_some_and(|n| n.contains(".sqlite")) {
            total = total.saturating_add(entry.metadata()?.len());
        }
    }
    Ok(total)
}

fn render_human(checks: &[CheckResult]) {
    let use_color = std::io::stdout().is_terminal()
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    for check in checks {
        let glyph = match (check.status, use_color) {
            (Severity::Ok, true) => "\x1b[32m✔\x1b[0m",
            (Severity::Ok, false) => "[ok]",
            (Severity::Warn, true) => "\x1b[33m⚠\x1b[0m",
            (Severity::Warn, false) => "[warn]",
            (Severity::Error, true) => "\x1b[31m✖\x1b[0m",
            (Severity::Error, false) => "[err]",
        };
        println!("{glyph} {}: {}", check.label, check.detail);
        if let Some(fix) = &check.fix {
            if use_color {
                println!("  \x1b[2mfix: {fix}\x1b[0m");
            } else {
                println!("  fix: {fix}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn doctor_reports_local_mode_cleanly_in_temp_home() {
        let dir = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(dir.path().to_path_buf());
        std::fs::create_dir_all(paths.codex_home()).unwrap();
        std::fs::write(
            paths.codex_home().join("config.toml"),
            "model_provider = \"openai\"\n",
        )
        .unwrap();
        let state = check_codex_state(&paths);
        assert_eq!(state.status, Severity::Ok);
        let profiles = check_local_profiles(&paths);
        assert_eq!(profiles.status, Severity::Ok);
    }
}
