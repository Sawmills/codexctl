//! Status and list rendering for server and local accounts (`codexctl status` / `list` / `whoami`).

use super::{catalog, resets};
use crate::central::native;
use crate::status_format::format_window_reset as reset_time;
use crate::status_json::{self, AccountStatus, Source, State};
use crate::{api, config, profile};
use anyhow::Result;

pub(super) struct DisplayRow {
    pub(super) cells: Vec<String>,
    pub(super) billing: api::BillingClass,
    pub(super) account: AccountStatus,
    pub(super) resets_redeemable: bool,
}

pub(super) fn usage_cells(usage: &api::RateLimitResponse) -> Vec<String> {
    let limits = usage.rate_limit.as_ref();
    vec![
        percentage(
            limits
                .and_then(api::RateLimit::short_window)
                .map(|w| w.used_percent),
        ),
        percentage(
            limits
                .and_then(api::RateLimit::long_window)
                .map(|w| w.used_percent),
        ),
        reset_time(
            limits
                .and_then(api::RateLimit::long_window)
                .and_then(api::RateLimitWindow::reset_timestamp),
        ),
        crate::status_json::format_credits(usage.credits.as_ref()),
    ]
}

fn percentage(value: Option<f64>) -> String {
    value.map_or("-".into(), |n| format!("{n:.0}%"))
}

pub(super) fn reset_fields(
    inventory: Option<&crate::central::resets::Inventory>,
    alias: &str,
) -> (Option<i64>, Option<i64>, Option<i64>) {
    let Some(crate::central::resets::Account {
        outcome:
            crate::central::resets::Outcome::Read {
                available,
                applicable,
                credits,
            },
        ..
    }) = inventory.and_then(|inventory| {
        inventory
            .accounts
            .iter()
            .find(|entry| entry.alias.eq_ignore_ascii_case(alias))
    })
    else {
        return (None, None, None);
    };
    (
        Some(*available),
        Some(*applicable),
        credits
            .iter()
            .filter(|credit| credit.is_available())
            .filter_map(api::ResetCredit::expires_at_timestamp)
            .min(),
    )
}

async fn local_display_rows(
    profiles: &[profile::Profile],
    paths: &config::Paths,
    active: Option<&str>,
) -> Result<Vec<DisplayRow>> {
    let client = api::http_client()?;
    futures::future::try_join_all(profiles.iter().map(|p| {
        let client = &client;
        async move {
            // A pending migration also fences local credentials. Never query a
            // retired copy or infer migration from an alias shared with the server.
            if p.dir.join(".central-transfer.json").try_exists()? {
                return Ok(None);
            }
            let mut row = DisplayRow {
                cells: vec![
                    p.meta.alias.clone(),
                    p.meta.label.clone().unwrap_or_else(|| "-".into()),
                    p.meta.plan.clone().unwrap_or_else(|| "-".into()),
                ],
                billing: api::BillingClass::Unknown,
                account: AccountStatus::local(&p.meta, false),
                resets_redeemable: false,
            };
            let auth_path = profile::auth_json_path_for_profile_from(paths, p, active);
            let usage = match api::read_auth_json(&auth_path) {
                Ok(auth) => {
                    api::fetch_usage_async(client, &auth.access_token, auth.account_id.as_deref())
                        .await
                        .map_err(|_| "usage unavailable")
                }
                Err(_) => Err("credentials unavailable"),
            };
            crate::statusline::record_local(paths, &p.meta, usage.as_ref().ok());
            match usage {
                Ok(usage) => {
                    row.account.set_usage(&usage);
                    // Local status groups unknown billing with rate-limited
                    // results for display; selection still uses the catalog.
                    row.billing = match usage.billing_class() {
                        api::BillingClass::UsageBased => api::BillingClass::UsageBased,
                        _ => api::BillingClass::RateLimited,
                    };
                    if let Some(plan) = &usage.plan_type {
                        row.cells[2] = plan.clone();
                    }
                    let mut cells = usage_cells(&usage);
                    cells.insert(3, "-".into());
                    row.cells.extend(cells);
                    row.cells.extend(["local".into(), "-".into()]);
                }
                Err(reason) => {
                    row.account.error = Some(reason.into());
                    // Match the local status command's error grouping. This is
                    // display metadata, never permission to select or bill.
                    row.billing = if p
                        .meta
                        .plan
                        .as_deref()
                        .is_some_and(|plan| plan.contains("usage_based"))
                    {
                        api::BillingClass::UsageBased
                    } else {
                        api::BillingClass::RateLimited
                    };
                    row.cells.extend([
                        "-".into(),
                        "-".into(),
                        "-".into(),
                        "-".into(),
                        "-".into(),
                        "local".into(),
                        reason.into(),
                    ]);
                }
            }
            Ok(Some(row))
        }
    }))
    .await
    .map(|rows| rows.into_iter().flatten().collect())
}

pub fn show(status: bool, filter: Option<api::BillingClass>, json: bool) -> Result<bool> {
    let Some(catalog) = catalog()? else {
        return Ok(false);
    };
    let accounts = catalog.accounts;
    let paths = config::default_paths()?;
    let profiles = profile::list_profiles_from(&paths)?;
    let local_active = profile::get_active_from(&paths)?;
    let mut rows = tokio::runtime::Runtime::new()?.block_on(local_display_rows(
        &profiles,
        &paths,
        local_active.as_deref(),
    ))?;
    // One inventory response covers every server account. Reuse it for status
    // instead of issuing a reset-credit request per row.
    let reset_inventory = status.then(|| resets().ok().flatten()).flatten();
    let show_usage = status || !rows.is_empty();
    let active = native::active_alias()?;
    for account in &accounts {
        // Summary columns do not prove window durations on an older server.
        let usage = (account.available && !account.usage_stale && account.usage_error.is_none())
            .then(|| account.statusline_usage.clone())
            .flatten();
        crate::statusline::record(
            &paths,
            crate::statusline::Selection {
                alias: account.alias.clone(),
                source: crate::statusline::Source::Server {
                    server: catalog.connection.server.clone(),
                    user_id: Some(account.user_id.clone()),
                    account_id: account.account_id.clone(),
                },
            },
            account.label.as_deref(),
            usage,
        );
    }
    let mut server_rows: Vec<_> = accounts
        .iter()
        .map(|account| {
            let (resets_banked, resets_redeemable, resets_next_expiry) =
                reset_fields(reset_inventory.as_ref(), &account.alias);
            let reset_cell = match (resets_banked, resets_redeemable) {
                (Some(banked), Some(redeemable)) if banked > 0 => format!("{banked}/{redeemable}"),
                _ => "-".into(),
            };
            let is_active = active.as_deref() == Some(&account.alias);
            let state = if !account.available {
                "unavailable"
            } else if is_active {
                "active"
            } else {
                "server"
            };
            DisplayRow {
                cells: vec![
                    display_alias(&account.alias, is_active),
                    account.label.clone().unwrap_or_else(|| "-".into()),
                    account.plan.clone().unwrap_or_else(|| "-".into()),
                    percentage(account.primary_used),
                    percentage(account.secondary_used),
                    reset_time(account.resets_at),
                    reset_cell,
                    crate::status_json::format_credits(account.credits.as_ref()),
                    state.into(),
                    if account.usage_stale {
                        match account.usage_age_seconds {
                            Some(age) => format!(
                                "usage stale ({age}s): {}",
                                account.usage_error.as_deref().unwrap_or("refresh pending")
                            ),
                            None => format!(
                                "usage unknown: {}",
                                account.usage_error.as_deref().unwrap_or("not fetched")
                            ),
                        }
                    } else {
                        "-".into()
                    },
                ],
                billing: account.billing_class,
                account: AccountStatus {
                    alias: account.alias.clone(),
                    label: account.label.clone(),
                    plan: account.plan.clone(),
                    source: Source::Server,
                    state: if !account.available {
                        State::Unavailable
                    } else if is_active {
                        State::Active
                    } else {
                        State::Server
                    },
                    primary_used_percent: account.primary_used,
                    secondary_used_percent: account.secondary_used,
                    pace_points: None,
                    elapsed_percent: None,
                    primary_window_seconds: account.primary_window_seconds,
                    secondary_window_seconds: account.secondary_window_seconds,
                    primary_resets_at: status_json::timestamp(account.primary_resets_at),
                    secondary_resets_at: status_json::timestamp(account.resets_at),
                    resets_at: status_json::timestamp(account.resets_at),
                    billing_class: account.billing_class,
                    credits: account.credits.clone(),
                    error: if !account.available {
                        Some("account unavailable".into())
                    } else if account.usage_stale {
                        Some(
                            account
                                .usage_error
                                .clone()
                                .unwrap_or_else(|| "usage stale".into()),
                        )
                    } else {
                        None
                    },
                    usage_age_seconds: account.usage_age_seconds,
                    usage_stale: Some(account.usage_stale),
                    resets_banked,
                    resets_redeemable,
                    resets_next_expiry: status_json::timestamp(resets_next_expiry),
                },
                resets_redeemable: resets_redeemable.is_some_and(|count| count > 0),
            }
        })
        .collect();
    server_rows.append(&mut rows);
    server_rows.retain(|row| filter.is_none_or(|f| row.billing == f));
    let now = chrono::Utc::now().timestamp();
    for row in &mut server_rows {
        row.account.set_pace_at(now);
        row.cells
            .push(crate::status_format::pace_cell(row.account.pace_points).content());
    }
    if json {
        let accounts: Vec<_> = server_rows.into_iter().map(|row| row.account).collect();
        status_json::print(&accounts)?;
        return Ok(true);
    }
    if !server_rows.is_empty() {
        let headers = [
            "Account",
            "Label",
            "Plan",
            "Short used",
            "Long used",
            "Window resets",
            "Resets",
            "Credits",
            "State",
            "Error",
            "Pace",
        ];
        let columns = status_columns(&server_rows, show_usage);
        let mut table = comfy_table::Table::new();
        table.load_preset(comfy_table::presets::UTF8_FULL_CONDENSED);
        table.set_header(columns.iter().map(|&i| headers[i]));
        for row in &server_rows {
            table.add_row(columns.iter().map(|&i| {
                let value = row.cells[i]
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(160)
                    .collect::<String>();
                let cell = comfy_table::Cell::new(value);
                if i == 10 {
                    crate::status_format::pace_cell(row.account.pace_points)
                } else if i == 6 && row.resets_redeemable {
                    cell.fg(comfy_table::Color::Green)
                } else {
                    cell
                }
            }));
        }
        if let Some(index) = columns.iter().position(|&index| index == 10) {
            let mut row = vec![comfy_table::Cell::new(""); columns.len()];
            row[0] = comfy_table::Cell::new("Fleet");
            row[index] = crate::status_format::pace_cell(crate::status_pace::fleet_points(
                server_rows.iter().map(|row| row.account.pace_points),
            ));
            table.add_row(row);
        }
        println!("{table}");
    } else if !accounts.is_empty() {
        println!("no matching accounts found.");
    }
    if accounts.is_empty() {
        println!("No server accounts yet. Run codexctl migrate --all on your source machine.");
    }
    Ok(true)
}

pub(super) fn status_columns(rows: &[DisplayRow], show_usage: bool) -> Vec<usize> {
    (0..11)
        .filter(|&i| {
            (show_usage || (!(3..=7).contains(&i) && i != 10))
                && (i == 0
                    || i == 8
                    || rows
                        .iter()
                        .any(|row| !row.cells[i].trim().is_empty() && row.cells[i] != "-"))
        })
        .collect()
}

fn display_alias(alias: &str, is_active: bool) -> String {
    if is_active {
        format!("* {alias}")
    } else {
        alias.to_owned()
    }
}

pub fn whoami() -> Result<bool> {
    let Some(alias) = native::active_alias()? else {
        return Ok(false);
    };
    println!("{alias} [server]");
    Ok(true)
}
