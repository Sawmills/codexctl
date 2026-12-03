use anyhow::Result;
use serde::Serialize;

use crate::commands::daemon_sync;
use crate::config;
use crate::profile;

#[derive(Debug, Serialize)]
struct WhoamiJson {
    mode: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    token_expires_in_minutes: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_refresh_ok: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_refresh_detail: Option<String>,
}

pub fn run(json: bool) -> Result<()> {
    #[cfg(feature = "central-prototype")]
    if let Some(alias) = codexctl::central::native::active_alias()? {
        if json {
            let doc = WhoamiJson {
                mode: "server",
                alias: Some(alias),
                provider: Some("codexctl-central"),
                email: None,
                plan: None,
                label: None,
                token_expires_in_minutes: None,
                last_refresh_ok: None,
                last_refresh_detail: None,
            };
            println!("{}", serde_json::to_string_pretty(&doc)?);
        } else {
            println!("{alias} [server]");
        }
        return Ok(());
    }

    #[cfg(feature = "central-prototype")]
    if let Some(app_auth) = codexctl::central::native::app_auth_snapshot()? {
        if app_auth.file_is_ours {
            if json {
                let doc = WhoamiJson {
                    mode: "app_auth",
                    alias: Some(app_auth.alias),
                    provider: Some("openai"),
                    email: None,
                    plan: None,
                    label: None,
                    token_expires_in_minutes: app_auth.token_expires_in_minutes,
                    last_refresh_ok: app_auth.last_ok,
                    last_refresh_detail: app_auth.last_detail,
                };
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                let expiry = app_auth
                    .token_expires_in_minutes
                    .map(|m| format!(", token expires in {m} min"))
                    .unwrap_or_default();
                println!("{} [app-auth] (openai provider{expiry})", app_auth.alias);
                if app_auth.last_ok == Some(false)
                    && let Some(detail) = app_auth.last_detail.as_deref()
                {
                    eprintln!("warning: last app-auth refresh failed: {detail}");
                }
            }
            return Ok(());
        }
        if !json {
            eprintln!(
                "warning: app-auth state for {} is stale (~/.codex/auth.json is {})",
                app_auth.alias, app_auth.file_status
            );
        }
    }

    let active = profile::get_active()?;
    match active {
        Some(alias) => {
            let p = profile::get_profile(&alias)?;
            if json {
                let doc = WhoamiJson {
                    mode: "local",
                    alias: Some(alias),
                    provider: Some("openai"),
                    email: p.meta.email,
                    plan: p.meta.plan,
                    label: p.meta.label,
                    token_expires_in_minutes: None,
                    last_refresh_ok: None,
                    last_refresh_detail: None,
                };
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                let email = p.meta.email.as_deref().unwrap_or("-");
                let plan = p.meta.plan.as_deref().unwrap_or("-");
                let label = p
                    .meta
                    .label
                    .as_deref()
                    .map(|label| format!(" — {label}"))
                    .unwrap_or_default();
                println!("{alias}{label} ({email}) [{plan}]");
                daemon_sync::warn_if_stale(&alias, &config::codex_auth_json()?);
            }
        }
        None => {
            if json {
                let doc = WhoamiJson {
                    mode: "none",
                    alias: None,
                    provider: None,
                    email: None,
                    plan: None,
                    label: None,
                    token_expires_in_minutes: None,
                    last_refresh_ok: None,
                    last_refresh_detail: None,
                };
                println!("{}", serde_json::to_string_pretty(&doc)?);
            } else {
                println!("no active profile. Use 'codexctl save' or 'codexctl use <alias>'.");
            }
        }
    }
    Ok(())
}
