//! Explicit refresh-ownership migration from local profiles to the account server
//! and local-holder retirement verification.

use super::{Connection, check, connection, require_current_connection, root, secret};
use crate::central::{
    managed::{Account, Import},
    native, transport, vault,
};
use crate::{api, config, profile, store};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize)]
struct Transfer {
    server: String,
    user_id: String,
    alias: String,
    account_id: String,
    confirmed: bool,
}

pub(crate) fn migrate(all: bool, exclusive_owner: bool) -> Result<()> {
    if !all || !exclusive_owner {
        bail!(
            "migration requires --all --exclusive-owner; first stop every Codex session and login owner using these accounts on all machines"
        );
    }
    if std::env::var_os("CODEX_HOME").is_some()
        || std::env::var_os("CODEXCTL_PINNED_ALIAS").is_some()
    {
        bail!("migration requires the normal unpinned home");
    }
    let paths = config::default_paths()?;
    let _mode = native::exclusive_mode(&paths)?;
    if crate::daemon::running_pid(&paths.codex_home()).is_some() {
        bail!("finish Codex sessions and stop the Codex daemon before migration");
    }
    require_stopped_owners(&paths)?;
    let connection = connection()?.context("run codexctl connect first")?;
    connection.token_file.file()?;
    // Reject an unsafe persisted origin before any credential is retired.
    transport::origin(&connection.server)?;
    let _store = store::lock(&paths)?;
    let profiles = profile::list_profiles_from(&paths)?;
    if profiles.is_empty() {
        bail!("no local profiles to migrate");
    }
    // Validate every source before changing ownership for the first account.
    let prepared = profiles
        .iter()
        .map(|p| prepare_auth(&paths, p))
        .collect::<Result<Vec<_>>>()?;
    let mut seats = std::collections::HashSet::new();
    for auth in &prepared {
        if !seats.insert((
            vault::account(auth)?,
            api::token_subject(vault::token(auth)?),
        )) {
            bail!(
                "local aliases share an account; select one alias for that account before migration"
            );
        }
    }
    for (p, auth) in profiles.into_iter().zip(prepared) {
        vault::validate_auth(&auth)?;
        let marker = p.dir.join(".central-transfer.json");
        let mut transfer = Transfer {
            server: connection.server.clone(),
            user_id: connection.user_id.clone(),
            alias: p.meta.alias.clone(),
            account_id: vault::account(&auth)?,
            confirmed: false,
        };
        if marker.try_exists()? {
            let prior: Transfer = serde_json::from_slice(&vault::private_read(&marker)?)?;
            if prior.server != transfer.server
                || prior.user_id != transfer.user_id
                || prior.alias != transfer.alias
                || prior.account_id != transfer.account_id
            {
                bail!("profile already transferred to another server or user");
            }
            transfer.confirmed = prior.confirmed;
        }
        // Fence local refresh before sending credentials. Uncertain HTTP completion stays fenced.
        store::atomic_write(
            &p.dir.join(".central-source.json"),
            &serde_json::to_vec(&auth)?,
        )?;
        store::atomic_write(&marker, &serde_json::to_vec(&transfer)?)?;
        retire_local_holders(&paths, &p, &auth)?;
        let input = Import {
            alias: p.meta.alias.clone(),
            label: p.meta.label.clone(),
            auth,
        };
        let result: Account = check(
            transport::blocking()?
                .post(format!("{}/v1/accounts", connection.server))
                .bearer_auth(secret(&connection)?)
                .json(&input)
                .send()
                .context("migration completion unknown; rerun the same migration to reconcile")?,
        )?
        .json()?;
        if result.user_id != transfer.user_id
            || result.account_id != transfer.account_id
            || !result.available
        {
            bail!("server has not verified this account; local refresh remains fenced");
        }
        transfer.confirmed = true;
        store::atomic_write(&marker, &serde_json::to_vec(&transfer)?)?;
        let _lock = vault::lock(&root()?, "native.lock")?;
        require_current_connection(&connection)?;
        native::sync_account(&connection, &result)?;
        println!("Transferred {}", p.meta.alias);
    }
    {
        let _lock = native::native_lock(&root()?)?;
        if !native::repair_sessions_if_active(native::SessionProviderAction::Rewrite)
            .context("accounts transferred; session repair failed; resolve the reported cause and retry codexctl session-provider rewrite")? {
            println!("Session providers: deferred until codexctl use activates a server account.");
        }
    }
    println!(
        "Migration complete. Run codexctl use, then codexctl codex. Resume old sessions with codexctl codex resume <session-id>. Keep other machines from refreshing their old credential copies."
    );
    Ok(())
}

pub(super) fn same_seat(left: &Value, right: &Value) -> Result<bool> {
    // app-auth's desktop file carries a server access token and no refresh
    // token: it owns nothing to migrate, hand off, or retire.
    let external = right["auth_mode"] == "chatgptAuthTokens";
    let local_work = right["auth_mode"] == "chatgpt"
        && right["tokens"]["refresh_token"] == ""
        && right["tokens"]["access_token"]
            .as_str()
            .is_some_and(|t| !t.is_empty())
        && right["tokens"]["access_token"] == right["tokens"]["id_token"];
    if (external || local_work)
        && right
            .pointer("/tokens/refresh_token")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Ok(false);
    }
    if right.get("tokens").is_none_or(Value::is_null)
        && right.get("access_token").is_none_or(Value::is_null)
        && right
            .get("OPENAI_API_KEY")
            .and_then(Value::as_str)
            .is_some_and(|k| !k.is_empty())
    {
        return Ok(false);
    }
    let account = vault::account(left)?;
    let candidate_account = vault::account(right).ok();
    let login = api::token_logins(vault::token(left)?);
    let candidate_login = api::token_logins(vault::token(right)?);
    if candidate_account
        .as_ref()
        .is_some_and(|other| other != &account)
        || login.differs(&candidate_login)
    {
        return Ok(false);
    }
    if candidate_account.is_none() || !login.same(&candidate_login) {
        bail!(
            "cannot prove workspace or login of a local credential copy; reconcile local homes before migration"
        );
    }
    Ok(true)
}

fn holders(paths: &config::Paths) -> Result<Vec<PathBuf>> {
    let mut holders = vec![paths.codex_auth_json()];
    // Recovery can install another account under an exec home's original alias.
    // Match credentials by identity across every known home, not by directory name.
    for root in [
        paths.profiles_dir(),
        paths.login_homes_dir(),
        paths.exec_homes_dir(),
    ] {
        if !root
            .try_exists()
            .context("cannot inspect local credential home")?
        {
            continue;
        }
        if std::fs::symlink_metadata(&root)?.file_type().is_symlink() {
            bail!("managed home root must be a real directory");
        }
        for entry in std::fs::read_dir(root)? {
            let entry = entry?;
            if entry.file_type()?.is_symlink() {
                bail!("managed home must be a real directory");
            }
            if !entry.file_type()?.is_dir() {
                continue;
            }
            holders.push(entry.path().join("auth.json"));
            for session in std::fs::read_dir(entry.path())? {
                let session = session?;
                if session
                    .file_name()
                    .to_string_lossy()
                    .starts_with("session-")
                {
                    if !session.file_type()?.is_dir() {
                        bail!("isolated login session must be a real directory");
                    }
                    holders.push(session.path().join("auth.json"));
                }
            }
        }
    }
    holders.sort();
    holders.dedup();
    Ok(holders)
}

fn existing_holders(paths: &config::Paths) -> Result<Vec<PathBuf>> {
    let mut present = Vec::new();
    for path in holders(paths)? {
        // Only NotFound means absence. Inaccessible copies may still own refresh.
        if path
            .try_exists()
            .context("cannot inspect local credential path")?
        {
            present.push(path);
        }
    }
    Ok(present)
}

pub(super) fn prepare_auth(paths: &config::Paths, p: &profile::Profile) -> Result<Value> {
    let source = if p.dir.join(".central-transfer.json").try_exists()?
        && p.dir.join(".central-source.json").try_exists()?
    {
        p.dir.join(".central-source.json")
    } else {
        p.auth_json_path()
    };
    let mut auth: Value = serde_json::from_slice(&vault::private_read(&source)?)?;
    vault::validate_auth(&auth)?;
    for path in existing_holders(paths)? {
        let candidate: Value = serde_json::from_slice(&vault::private_read(&path)?)?;
        if !same_seat(&auth, &candidate)? {
            continue;
        }
        vault::validate_auth(&candidate)?;
        let a = vault::token(&auth)?;
        let b = vault::token(&candidate)?;
        let order = api::token_issued_at(a)
            .zip(api::token_issued_at(b))
            .or_else(|| api::token_expiry(a).zip(api::token_expiry(b)));
        match order {
            Some((old, new)) if new > old => auth = candidate,
            Some((old, new)) if new < old => {}
            _ if auth != candidate => bail!(
                "cannot determine the latest credentials for {}; reconcile local homes first",
                p.meta.alias
            ),
            _ => {}
        }
    }
    Ok(auth)
}

pub(super) fn retire_local_holders(
    paths: &config::Paths,
    p: &profile::Profile,
    auth: &Value,
) -> Result<()> {
    for path in existing_holders(paths)? {
        let contents = vault::private_read(&path)?;
        let candidate: Value = serde_json::from_slice(&contents)?;
        if same_seat(auth, &candidate)? {
            let backup = p
                .dir
                .join(format!(".retired-{}.json", vault::digest(&contents)));
            if !backup.try_exists()? {
                vault::create_secret(&backup, &contents)?;
                store::sync_directory(&p.dir)?;
            }
            if path == paths.codex_auth_json() && paths.active_file().try_exists()? {
                // Clear the marker first: interruption may leave credentials
                // with no marker, but must not leave a marker without credentials.
                std::fs::remove_file(paths.active_file())?;
                store::sync_directory(&paths.codexctl_dir())?;
            }
            std::fs::remove_file(&path)?;
            store::sync_directory(path.parent().context("credential file has no parent")?)?;
        }
    }
    Ok(())
}

pub(in crate::central) fn require_local_handoff(
    paths: &config::Paths,
    remote: &Value,
) -> Result<()> {
    for path in existing_holders(paths)? {
        let local: Value = serde_json::from_slice(&vault::private_read(&path)?)?;
        if !same_seat(remote, &local)? {
            continue;
        }
        bail!(
            "local credentials may own this remote account; migrate them with --all --exclusive-owner before selection"
        );
    }
    Ok(())
}

pub(in crate::central) fn local_alias_matches(
    device: &Connection,
    account: &Account,
    dir: &Path,
) -> Result<bool> {
    if !dir.try_exists()? {
        return Ok(true);
    }
    let marker = dir.join(".central-transfer.json");
    if !marker.try_exists()? {
        return Ok(false);
    }
    let transfer: Transfer = serde_json::from_slice(&vault::private_read(&marker)?)?;
    Ok(transfer.server == device.server
        && transfer.user_id == device.user_id
        && transfer.alias == account.alias
        && transfer.account_id == account.account_id
        && transfer.confirmed)
}

fn require_stopped_owners(paths: &config::Paths) -> Result<()> {
    let processes = std::process::Command::new("ps")
        .args(["-A", "-o", "pid=,comm="])
        .output()
        .context("cannot check running Codex owners")?;
    if !processes.status.success() {
        bail!("cannot check running Codex owners");
    }
    for line in String::from_utf8_lossy(&processes.stdout).lines() {
        let mut fields = line.trim().splitn(2, char::is_whitespace);
        let pid = fields.next().context("invalid process list")?;
        let command = fields.next().unwrap_or("").trim();
        if !std::path::Path::new(command)
            .file_name()
            .is_some_and(|n| n == "codex")
        {
            continue;
        }
        #[cfg(target_os = "linux")]
        let environment = match std::fs::read(format!("/proc/{pid}/environ")) {
            Ok(v) => String::from_utf8_lossy(&v).replace('\0', " "),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => bail!("cannot identify a running Codex home"),
        };
        #[cfg(not(target_os = "linux"))]
        let environment = {
            let result = std::process::Command::new("ps")
                .args(["eww", "-p", pid, "-o", "command="])
                .output()?;
            if result.stdout.is_empty() {
                continue;
            }
            if !result.status.success() {
                bail!("cannot identify a running Codex home");
            }
            String::from_utf8_lossy(&result.stdout).into_owned()
        };
        let home = paths.home.to_str().context("home path must be UTF-8")?;
        // Inspect only ownership. Never print process environments or command arguments.
        if environment.contains(&format!("HOME={home}"))
            || environment.contains(&format!("CODEX_HOME={home}/"))
        {
            bail!("stop every Codex process using this home before transferring refresh ownership");
        }
    }
    Ok(())
}
