//! Machine setup, account discovery, and server-managed login operations.
use super::{
    enrollment::{Challenge, Grant, Poll, Start},
    managed::{Account, RevokeDevice},
    native, transport, vault,
};
use crate::{api, config, store};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

mod display;
mod migration;
mod selection;

pub(crate) use display::show;
#[cfg(test)]
use display::{DisplayRow, reset_fields, status_columns, usage_cells};
pub(crate) use migration::migrate;
pub(super) use migration::{local_alias_matches, require_local_handoff};
#[cfg(test)]
use migration::{prepare_auth, retire_local_holders, same_seat};
pub(super) use selection::select_for_activation;
pub(crate) use selection::{
    capacity_recovery_candidate, effective_model, find_rate_limit_recovery_candidate,
    select_codex_account_for_model,
};
pub use selection::{select, select_for_codex};

#[derive(Serialize, Deserialize, Clone, PartialEq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Connection {
    pub server: String,
    pub token_file: super::service_account::MachineCredential,
    pub user_id: String,
}
fn root() -> Result<PathBuf> {
    Ok(config::default_paths()?.codexctl_dir().join("central"))
}
fn path() -> Result<PathBuf> {
    Ok(root()?.join(".server.json"))
}
fn pending_path() -> Result<PathBuf> {
    Ok(root()?.join(".pending-server.json"))
}
fn registration(path: &Path) -> Result<Option<Connection>> {
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&vault::private_read(path)?)?))
}
pub(crate) fn connection() -> Result<Option<Connection>> {
    if let Some(connection) = super::service_account::connection()? {
        return Ok(Some(connection));
    }
    registration(&path()?)
}
pub(crate) fn secret(connection: &Connection) -> Result<String> {
    transport::origin(&connection.server)?;
    connection.token_file.read_for(&connection.server)
}
fn check(response: reqwest::blocking::Response) -> Result<reqwest::blocking::Response> {
    if !response.status().is_success() {
        bail!("server request rejected (HTTP {})", response.status());
    }
    Ok(response)
}
fn request(connection: &Connection, path: &str) -> Result<reqwest::blocking::RequestBuilder> {
    transport::origin(&connection.server)?;
    Ok(transport::blocking()?
        .get(format!("{}{path}", connection.server.trim_end_matches('/')))
        .bearer_auth(secret(connection)?))
}
fn browser(url: &str) -> Result<()> {
    let program = if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(target_os = "linux") {
        "xdg-open"
    } else {
        bail!("automatic browser launch is unsupported; run connect with --no-browser");
    };
    let status = std::process::Command::new(program).arg(url).status()?;
    if !status.success() {
        bail!("browser did not open; use the printed sign-in link");
    }
    Ok(())
}

/// Server aliases renew on the server, and an alias absent from the catalog is
/// added there. Both run the OpenAI device login in a private server home.
/// Without server registration, local login retains its old contract.
pub(crate) fn login(
    alias: &str,
    label: Option<&str>,
    allow_adopt: bool,
    no_browser: bool,
    cancel: bool,
    local: bool,
) -> Result<bool> {
    let alias = store::validate_alias(alias)?;
    let Some(connection) = connection()? else {
        return Ok(false);
    };
    // A pending add resumes before catalog routing: after a lost completion the
    // alias is already in the catalog, and renewal would start a second login.
    if login_receipt(alias)?.is_some_and(|saved| {
        saved["kind"] == "add"
            && saved["server"] == connection.server
            && saved["userId"] == connection.user_id
    }) {
        if local {
            bail!(
                "a server account login for {alias} is pending; finish it or run codexctl login {alias} --cancel"
            );
        }
        if allow_adopt {
            bail!("server account login never adopts local credentials; omit --allow-adopt");
        }
        return server_login(&connection, alias, Some(label), no_browser, cancel);
    }
    // Retain prior alias evidence before discovery replaces the cache. A fresh
    // catalog can discover accounts created on another machine; failed discovery
    // must still allow unrelated local logins without weakening existing fences.
    let known = known_server_alias(&connection, alias);
    let catalog = match catalog() {
        Ok(Some(catalog)) => catalog,
        Err(error) => {
            if !known? {
                // A connected machine adds new aliases on the server. Never
                // fall back to a local login that stores a refresh token here,
                // unless the operator asked for one or renews a local profile.
                if local || local_profile(alias)? {
                    return Ok(false);
                }
                return Err(error).with_context(|| {
                    format!(
                        "cannot reach the account server to add {alias}; retry, or add --local for a local profile"
                    )
                });
            }
            return Err(error).with_context(|| {
                format!("cannot renew server account {alias}; local login is disabled")
            });
        }
        Ok(None) => {
            if !known? {
                return Ok(false);
            }
            bail!("machine registration removed; local login is disabled for this server account");
        }
    };
    let Some(account) = catalog
        .accounts
        .iter()
        .find(|a| a.alias.eq_ignore_ascii_case(alias))
    else {
        if known? {
            bail!(
                "known server account {alias} is absent from the catalog; local login is disabled; reconcile its migration or connection records"
            );
        }
        if local || (!cancel && local_profile(alias)?) {
            return Ok(false);
        }
        if cancel {
            bail!("no pending server account login for {alias}");
        }
        if allow_adopt {
            bail!("server account login never adopts local credentials; omit --allow-adopt");
        }
        return server_login(&catalog.connection, alias, Some(label), no_browser, false);
    };
    if label.is_some() || allow_adopt {
        bail!(
            "server login preserves the account identity and label; omit --label and --allow-adopt"
        );
    }
    server_login(
        &catalog.connection,
        &account.alias,
        None,
        no_browser,
        cancel,
    )
}

/// An existing local profile renews locally; only a new alias becomes a server account.
fn local_profile(alias: &str) -> Result<bool> {
    Ok(store::profile_dir(&config::default_paths()?, alias)?
        .join("auth.json")
        .try_exists()?)
}

fn login_receipt_path(alias: &str) -> Result<PathBuf> {
    Ok(root()?.join(format!(
        ".login-{}.json",
        vault::digest(alias.to_ascii_lowercase().as_bytes())
    )))
}

fn login_receipt(alias: &str) -> Result<Option<Value>> {
    let path = login_receipt_path(alias)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(serde_json::from_slice(&vault::private_read(&path)?)?))
}

fn clear_receipt_for(directory: &Path, lock_name: &str, alias: &str, id: &str) -> Result<()> {
    let _lock = vault::registry_lock(directory, lock_name)?;
    if login_receipt(alias)?.is_some_and(|saved| saved["id"] == id) {
        std::fs::remove_file(login_receipt_path(alias)?)?;
        store::sync_directory(directory)?;
    }
    Ok(())
}

struct ServerLoginSession<'a> {
    connection: &'a Connection,
    directory: PathBuf,
    lock_name: String,
    path: PathBuf,
    alias: &'a str,
    is_add: bool,
    label: Option<String>,
}

impl<'a> ServerLoginSession<'a> {
    fn endpoint(&self) -> &'static str {
        if self.is_add {
            "/v1/accounts/login"
        } else {
            "/v1/relogin"
        }
    }

    fn persist_receipt(&self, id: &str) -> Result<()> {
        let mut receipt = json!({
            "server": self.connection.server,
            "userId": self.connection.user_id,
            "alias": self.alias,
            "id": id
        });
        if self.is_add {
            receipt["kind"] = json!("add");
            receipt["label"] = json!(self.label);
        }
        store::atomic_write(&self.path, &serde_json::to_vec(&receipt)?)
    }

    fn post_operation(&self, operation: &str, id: &str) -> Result<Value> {
        require_current_connection(self.connection)?;
        let http = transport::blocking()?;
        let mut body = json!({"alias": self.alias, "id": id});
        if self.is_add {
            body["label"] = json!(self.label);
        }
        let response = http
            .post(format!(
                "{}{}/{operation}",
                self.connection.server.trim_end_matches('/'),
                self.endpoint()
            ))
            .bearer_auth(secret(self.connection)?)
            .json(&body)
            .send()?;
        if !response.status().is_success() {
            let status = response.status();
            let reason = response
                .json::<Value>()
                .ok()
                .and_then(|v| v["error"].as_str().map(str::to_owned));
            // These refusals prove the server never published this add
            // operation, so its receipt must not block later commands.
            // A known id is answered before these checks, so each one proves
            // this id was never published. Shared mode refuses every add
            // request before it looks up an id, so its 503 proves nothing and
            // the receipt stays for a retry after the server returns to file mode.
            let shared_mode = status == reqwest::StatusCode::SERVICE_UNAVAILABLE
                && reason.as_deref() == Some("account_login_unavailable");
            let unpublished = match operation {
                "start" => matches!(
                    reason.as_deref(),
                    Some("alias_exists" | "login_belongs_to_another_device")
                ),
                _ => reason.as_deref() == Some("relogin_not_found"),
            };
            if self.is_add && unpublished && !id.is_empty() {
                clear_receipt_for(&self.directory, &self.lock_name, self.alias, id)?;
            }
            let alias = self.alias;
            match reason.as_deref() {
                Some("account_login_unavailable") if shared_mode => bail!(
                    "the server cannot add accounts while it runs in shared mode; the pending login for {alias} is kept, rerun codexctl login {alias} after the server returns to file mode"
                ),
                Some("account_login_unavailable") => bail!(
                    "the server cannot start a login now; the operation is retained, rerun codexctl login {alias} later"
                ),
                Some("alias_exists") => {
                    bail!("server account {alias} already exists; run codexctl login {alias} again")
                }
                Some("login_belongs_to_another_device") => bail!(
                    "another machine has a pending login for {alias}; finish or cancel it there"
                ),
                _ => bail!(
                    "server login request rejected (HTTP {status}); the operation is retained, rerun codexctl login {alias}"
                ),
            }
        }
        let value: Value = response.json()?;
        require_current_connection(self.connection)?;
        if value["userId"] != self.connection.user_id
            || !value["alias"]
                .as_str()
                .is_some_and(|value| value.eq_ignore_ascii_case(self.alias))
        {
            bail!("server login identity changed");
        }
        let response_id = value["id"]
            .as_str()
            .context("missing server login operation")?;
        if response_id.len() != 64
            || !response_id
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            bail!("invalid server login operation");
        }
        Ok(value)
    }

    fn poll_until_done(
        &self,
        mut status: Value,
        id: &str,
        no_browser: bool,
        cancel: bool,
    ) -> Result<bool> {
        let alias = self.alias;
        let clear_receipt = || clear_receipt_for(&self.directory, &self.lock_name, alias, id);
        let started = Instant::now();
        let mut displayed = false;
        loop {
            match status["status"].as_str() {
                Some("verifying") if status["error"].is_string() => {
                    if self.is_add {
                        bail!(
                            "server could not finish verifying the new account; the operation is retained. Rerun codexctl login {alias} to retry, or add --cancel and sign in again"
                        );
                    }
                    bail!(
                        "server could not finish credential verification; the operation is retained. Retry codexctl login {alias}"
                    );
                }
                Some("completed") => {
                    clear_receipt()?;
                    match (self.is_add, status["landedAlias"].as_str()) {
                        (true, Some(landed)) => println!(
                            "This OpenAI account is already server account {landed}. Its login was renewed; no new account was added."
                        ),
                        (true, None) => {
                            println!(
                                "Server account added for {alias}. Run codexctl use {alias} to activate it."
                            );
                            if let Err(error) = catalog() {
                                eprintln!("warning: account catalog refresh failed: {error:#}");
                            }
                        }
                        _ => println!(
                            "Server login renewed for {alias}. Connected machines can keep using this account."
                        ),
                    }
                    return Ok(true);
                }
                Some("failed" | "canceled" | "expired") => {
                    clear_receipt()?;
                    let reason = match status["error"].as_str() {
                        Some("login_expired_requires_recovery") => {
                            "server login expired; the account server retains unresolved login evidence"
                        }
                        _ if status["status"] == "expired" => "server login expired",
                        Some("wrong_account") => {
                            "OpenAI returned a different account; its grant is retained on the server"
                        }
                        Some("login_stopped_account_requires_relogin") => {
                            "login stopped; the account requires a new login"
                        }
                        Some("login_canceled") => "login canceled; no account was added",
                        Some("account_import_retained") => {
                            "login canceled; the server keeps this account unverified"
                        }
                        Some("account_already_owned") => {
                            "this OpenAI account belongs to another company user; no account was added"
                        }
                        Some("alias_identity_conflict") => {
                            "this OpenAI login conflicts with a retained server account; no account was added"
                        }
                        Some("landed_renewal_failed") => {
                            let landed = status["landedAlias"]
                                .as_str()
                                .unwrap_or("the existing account");
                            bail!(
                                "this OpenAI account is already server account {landed}, and its renewal did not verify. Run codexctl login {landed} to retry"
                            );
                        }
                        Some("relogin_reserved") => {
                            "another login operation reserves this OpenAI account; no account was added"
                        }
                        _ if self.is_add => "server login failed; no account was added",
                        _ => "server login failed; the account remains unavailable",
                    };
                    bail!("{reason}. Retry with codexctl login {alias}");
                }
                Some("starting" | "verifying" | "pending") => {}
                _ => bail!("unsupported server login state; operation retained"),
            }
            if !cancel && !displayed && status["status"] == "pending" {
                if status["verificationUrl"] != "https://auth.openai.com/codex/device" {
                    bail!("unsupported OpenAI login URL");
                }
                let code = status["userCode"]
                    .as_str()
                    .context("missing OpenAI login code")?;
                if code.is_empty()
                    || code.len() > 128
                    || !code.bytes().all(|c| c.is_ascii_graphic())
                {
                    bail!("invalid OpenAI login code");
                }
                println!("Open https://auth.openai.com/codex/device and enter: {code}");
                if !no_browser {
                    browser("https://auth.openai.com/codex/device")?;
                }
                displayed = true;
            }
            if started.elapsed() > Duration::from_secs(960) {
                bail!(
                    "login status timed out; rerun codexctl login {alias} to resume, or add --cancel"
                );
            }
            std::thread::sleep(Duration::from_secs(1));
            status = self.post_operation("status", id)?;
            if status["id"] != id {
                bail!("server login operation changed");
            }
        }
    }
}

/// Run one server-managed login operation. `add` carries the requested label
/// for a new account and is `None` for renewal of an existing alias.
fn server_login(
    connection: &Connection,
    alias: &str,
    add: Option<Option<&str>>,
    no_browser: bool,
    cancel: bool,
) -> Result<bool> {
    let directory = root()?;
    store::ensure_private_dir(&directory)?;
    let lock_name = format!(
        "login-{}.lock",
        vault::digest(alias.to_ascii_lowercase().as_bytes())
    );
    let receipt_lock = vault::registry_lock(&directory, &lock_name)?;
    let path = login_receipt_path(alias)?;
    let mut label = match add {
        Some(label) => label
            .map(store::validate_label)
            .transpose()?
            .flatten()
            .map(str::to_owned),
        None => None,
    };
    let mut saved = login_receipt(alias)?;
    if saved.as_ref().is_some_and(|saved| {
        saved["kind"] == "add"
            && (saved["server"] != connection.server || saved["userId"] != connection.user_id)
    }) {
        // An add receipt holds no credential; its operation belongs to a
        // registration this machine no longer has and cannot reach.
        eprintln!("warning: discarding a pending add for {alias} from an earlier registration");
        std::fs::remove_file(&path)?;
        store::sync_directory(&directory)?;
        saved = None;
    }
    let id = if let Some(saved) = saved {
        if saved["server"] != connection.server
            || saved["userId"] != connection.user_id
            || !saved["alias"]
                .as_str()
                .is_some_and(|saved| saved.eq_ignore_ascii_case(alias))
        {
            bail!(
                "saved server login belongs to another registration; retain it until ownership is reconciled"
            );
        }
        if (saved["kind"] == "add") != add.is_some() {
            bail!(
                "saved server login for {alias} is a different operation; finish it or add --cancel"
            );
        }
        if add.is_some() {
            let saved_label = saved["label"].as_str().map(str::to_owned);
            if label.is_some() && label != saved_label {
                bail!(
                    "pending server account login for {alias} has a different label; retry with the original label"
                );
            }
            label = saved_label;
        }
        saved["id"]
            .as_str()
            .context("invalid saved login operation")?
            .to_owned()
    } else {
        vault::digest(&super::enrollment::random_bytes())
    };
    let session = ServerLoginSession {
        connection,
        directory,
        lock_name,
        path,
        alias,
        is_add: add.is_some(),
        label,
    };
    let had_receipt = session.path.try_exists()?;
    if !cancel {
        session.persist_receipt(&id)?;
    }
    drop(receipt_lock);
    let requested_id = id.clone();
    let mut status = if cancel {
        session.post_operation("status", if had_receipt { &id } else { "" })?
    } else {
        if session.is_add {
            println!(
                "Adding server account {alias}. Sign in to the OpenAI account and workspace to add."
            );
        } else {
            println!(
                "Renewing OpenAI login for server account {alias}. Sign in to that same OpenAI account and workspace."
            );
            println!("Approving a different account can invalidate its previous OpenAI login.");
        }
        session.post_operation("start", &id)?
    };
    let id = status["id"]
        .as_str()
        .context("missing login operation")?
        .to_owned();
    {
        let _lock = vault::registry_lock(&session.directory, &session.lock_name)?;
        let saved = login_receipt(alias)?;
        if saved
            .as_ref()
            .is_none_or(|value| value["id"] == requested_id)
        {
            session.persist_receipt(&id)?;
        }
    }
    if cancel {
        status = session.post_operation("cancel", &id)?;
    }
    session.poll_until_done(status, &id, no_browser, cancel)
}

/// Rename one of this user's server accounts. The account, its credentials
/// and its label stay; only the alias changes.
pub(crate) fn rename(old: &str, new: &str) -> Result<()> {
    let old = store::validate_alias(old)?;
    let new = store::validate_alias(new)?;
    let Some(connection) = connection()? else {
        bail!(
            "rename applies to server accounts; connect this machine to the account server first"
        );
    };
    for alias in [old, new] {
        if login_receipt(alias)?.is_some() {
            bail!(
                "a server login for {alias} is pending; finish it or run codexctl login {alias} --cancel"
            );
        }
    }
    native::rename_preflight(old, new)?;
    let expected = native::connection_account_id(old)?;
    require_current_connection(&connection)?;
    let response = transport::blocking()?
        .post(format!(
            "{}/v1/accounts/rename",
            connection.server.trim_end_matches('/')
        ))
        .bearer_auth(secret(&connection)?)
        .json(&json!({"alias":old,"newAlias":new,"accountId":expected}))
        .send()
        .context("server rename outcome unknown; run codexctl list before retrying")?;
    if !response.status().is_success() {
        let status = response.status();
        let reason = response
            .json::<Value>()
            .ok()
            .and_then(|v| v["error"].as_str().map(str::to_owned));
        match reason.as_deref() {
            Some("alias_exists") => bail!("server account {new} already exists"),
            Some("alias_renamed") => bail!(
                "{new} is the former name of a renamed account and cannot be reused; choose another alias"
            ),
            Some("account_changed") => bail!(
                "server account {old} is no longer the account this machine knows; run codexctl list"
            ),
            Some("account_renamed") => bail!(
                "server account {old} was already renamed to another alias; run codexctl list"
            ),
            Some("persistence_failed") => {
                bail!("server rename outcome unknown; run codexctl list before retrying")
            }
            Some("account_not_found") => bail!("server account {old} not found"),
            Some("login_pending") => {
                bail!("a server login for {old} is pending; finish or cancel it before renaming")
            }
            Some("account_rename_unavailable") => bail!(
                "the server cannot rename accounts now (shared mode, read-only, or recovering)"
            ),
            _ => bail!("server rename rejected (HTTP {status})"),
        }
    }
    let account: Account = response
        .json()
        .context("server rename outcome unknown; run codexctl list before retrying")?;
    if account.user_id != connection.user_id
        || !account.alias.eq_ignore_ascii_case(new)
        || expected
            .as_deref()
            .is_some_and(|id| id != account.account_id)
    {
        bail!("server rename returned another account; run codexctl list");
    }
    if !account.available {
        eprintln!(
            "warning: {new} is renamed, but its refresh owner did not restart; run codexctl login {new}"
        );
    }
    native::follow_rename(old, new)?;
    if let Err(error) = catalog() {
        eprintln!("warning: account catalog refresh failed: {error:#}");
    }
    println!("Renamed server account {old} to {new}. Its credentials and label are unchanged.");
    Ok(())
}

pub(crate) fn connect(server: &str, name: Option<&str>, no_browser: bool) -> Result<()> {
    transport::origin(server)?;
    if connection()?.is_some() || registration(&pending_path()?)?.is_some() {
        bail!("this machine is already connected; run codexctl disconnect --forget first");
    }
    native::require_local_mode()?;
    let name = name
        .map(str::to_owned)
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "My machine".into());
    let http = transport::blocking()?;
    let challenge: Challenge = check(
        http.post(format!(
            "{}/v1/enrollment/start",
            server.trim_end_matches('/')
        ))
        .json(&Start { name })
        .send()?,
    )?
    .json()?;
    let expected = transport::origin(server)?;
    let verification = reqwest::Url::parse(&challenge.verification_url)?;
    if verification.origin() != expected.origin()
        || verification.path() != "/enroll"
        || challenge.expires_in > 600
        || challenge.interval < 1
        || challenge.interval > 10
    {
        bail!("invalid enrollment response");
    }
    println!(
        "Sign in with company SSO: {}\nConfirm code: {}",
        challenge.verification_url, challenge.user_code
    );
    if !no_browser {
        browser(&challenge.verification_url)?;
    }
    let deadline = Instant::now() + Duration::from_secs(challenge.expires_in);
    let token = loop {
        if Instant::now() >= deadline {
            bail!("device sign-in expired; run connect again");
        }
        let response = http
            .post(format!(
                "{}/v1/enrollment/poll",
                server.trim_end_matches('/')
            ))
            .json(&Poll {
                device_code: challenge.device_code.clone(),
            })
            .send()?;
        if response.status() == reqwest::StatusCode::ACCEPTED
            || response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            std::thread::sleep(Duration::from_secs(challenge.interval));
            continue;
        }
        let grant: Grant = check(response)?.json()?;
        if grant.device_token.is_empty() {
            bail!("invalid enrollment grant");
        }
        break grant.device_token;
    };
    install(server, &token)?;
    println!(
        "Machine connected. Run codexctl migrate --all on your source machine, or codexctl use."
    );
    Ok(())
}
pub(crate) fn install(server: &str, token: &str) -> Result<()> {
    transport::origin(server)?;
    let directory = root()?;
    let _lock = vault::lock(&directory, "native.lock")?;
    if path()?.try_exists()? || pending_path()?.try_exists()? {
        bail!("machine already connected");
    }
    let me: Value = check(
        transport::blocking()?
            .get(format!("{}/v1/me", server.trim_end_matches('/')))
            .bearer_auth(token)
            .send()?,
    )?
    .json()?;
    let user_id = me["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("invalid server identity")?
        .to_owned();
    let token_file = directory.join(format!(
        ".device-{}.token",
        &vault::digest(token.as_bytes())[..16]
    ));
    let connection = Connection {
        server: server.trim_end_matches('/').into(),
        token_file: token_file.into(),
        user_id,
    };
    let registration = serde_json::to_vec(&connection)?;
    // Allocate cleanup evidence before any credential can appear on disk.
    store::atomic_write(&pending_path()?, &registration)?;
    vault::create_secret(connection.token_file.file()?, token.as_bytes())?;
    store::sync_directory(&directory)?;
    store::atomic_write(&path()?, &registration)?;
    std::fs::remove_file(pending_path()?)?;
    store::sync_directory(&directory)?;
    Ok(())
}
// This cache routes login and refuses unsupported exec. Selection and credential delivery require
// a current catalog from the account server.
#[derive(Serialize, Deserialize)]
struct KnownAliases {
    connection: Connection,
    aliases: Vec<String>,
}

fn known_server_alias(connection: &Connection, alias: &str) -> Result<bool> {
    let directory = root()?;
    let cache = directory.join(".catalog.json");
    if cache.try_exists()? {
        let known: KnownAliases = serde_json::from_slice(&vault::private_read(&cache)?)
            .context("cannot read known server aliases; local login is disabled")?;
        if known.connection == *connection
            && known
                .aliases
                .iter()
                .any(|name| name.eq_ignore_ascii_case(alias))
        {
            return Ok(true);
        }
    }
    // Retained migration and native connection records fence names even if the
    // cached catalog is absent or no longer lists them. Match aliases on Linux too.
    let profiles = config::default_paths()?.profiles_dir();
    for (parent, name, marker) in [
        (directory, format!("{alias}.json"), None),
        (profiles, alias.to_owned(), Some(".central-transfer.json")),
    ] {
        if !parent.try_exists()? {
            continue;
        }
        for entry in std::fs::read_dir(parent)? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.eq_ignore_ascii_case(&name))
                && match marker {
                    Some(marker) => entry.path().join(marker).try_exists()?,
                    None => true,
                }
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

pub(super) struct Catalog {
    pub connection: Connection,
    pub accounts: Vec<Account>,
}
pub(super) fn require_current_connection(expected: &Connection) -> Result<()> {
    let latest =
        connection()?.context("server connection removed during discovery or selection")?;
    if latest.server != expected.server
        || latest.user_id != expected.user_id
        || latest.token_file != expected.token_file
    {
        bail!("server connection changed during discovery or selection");
    }
    Ok(())
}
pub use super::resets::{Inventory as ResetInventory, Outcome as ResetOutcome};

pub(crate) fn resets() -> Result<Option<ResetInventory>> {
    let Some(connection) = connection()? else {
        return Ok(None);
    };
    let result: super::resets::Inventory = check(
        request(&connection, "/v1/resets")?
            .send()
            .context("cannot reach the account server for reset credits")?,
    )?
    .json()?;
    require_current_connection(&connection)?;
    if result.user_id != connection.user_id {
        bail!("server user identity changed");
    }
    Ok(Some(result))
}

/// Retain the operation ID until its result is known, including across CLI restarts.
pub(crate) fn redeem_reset(alias: &str) -> Result<api::ConsumeResetResponse> {
    if super::service_account::enabled()? {
        bail!("service jobs cannot redeem banked resets");
    }
    let alias = super::managed::normalize_alias(alias)?;
    let connection = connection()?.context("run codexctl connect first")?;
    let identity = vault::digest(&serde_json::to_vec(&(
        &connection.server,
        &connection.user_id,
        alias,
    ))?);
    let directory = root()?.join("reset-requests");
    let _lock = vault::lock(&directory, &format!("{identity}.lock"))?;
    require_current_connection(&connection)?;
    let pending = directory.join(format!("{identity}.json"));
    let request_id: String = if pending.try_exists()? {
        serde_json::from_slice(&vault::private_read(&pending)?)?
    } else {
        let id = api::new_redeem_request_id("server");
        store::atomic_write(&pending, &serde_json::to_vec(&id)?)?;
        id
    };
    let response = transport::blocking()?
        .post(format!(
            "{}/v1/resets/redeem",
            connection.server.trim_end_matches('/')
        ))
        .bearer_auth(secret(&connection)?)
        .json(&super::resets::Redemption {
            alias: alias.into(),
            redeem_request_id: request_id,
        })
        .send()
        .context("reset outcome unknown; rerun the same command on this machine to retry safely")?;
    if !response.status().is_success() {
        let status = response.status();
        let error: Value = response.json().unwrap_or(Value::Null);
        let reason = match error["error"].as_str() {
            Some("nothing_to_reset") => "no exhausted window; no reset was spent",
            Some("no_reset_credit") => "no qualifying banked reset is available",
            Some("reset_rejected") => {
                "provider rejected this operation; retry to start a new redemption"
            }
            _ => "reset outcome unknown; rerun the same command on this machine to retry safely",
        };
        if matches!(
            error["error"].as_str(),
            Some("nothing_to_reset" | "no_reset_credit" | "reset_rejected")
        ) {
            std::fs::remove_file(&pending)?;
            store::sync_directory(&directory)?;
        }
        bail!("{alias}: {reason} (HTTP {status})");
    }
    let result: api::ConsumeResetResponse = response
        .json()
        .context("reset outcome unknown; rerun the same command on this machine to retry safely")?;
    if result.code == api::ConsumeResetCode::Unknown {
        bail!("reset outcome unknown; rerun the same command on this machine to retry safely");
    }
    require_current_connection(&connection)?;
    std::fs::remove_file(&pending)?;
    store::sync_directory(&directory)?;
    Ok(result)
}

pub(crate) fn accounts() -> Result<Option<Vec<Account>>> {
    Ok(catalog()?.map(|c| c.accounts))
}

/// Explain unsupported pinning only for a known server alias. Local profile
/// failures retain their own diagnostics and do not require account discovery.
pub(crate) fn require_local_exec(alias: &str) -> Result<()> {
    let alias = store::validate_alias(alias)?;
    if native::known_local_alias(alias)? {
        return Ok(());
    }
    let Some(connection) = connection()? else {
        return Ok(());
    };
    let known = known_server_alias(&connection, alias)?;
    let discovered = !known
        && catalog_with_timeout(Some(Duration::from_secs(3)))
            .ok()
            .flatten()
            .is_some_and(|catalog| {
                catalog
                    .accounts
                    .iter()
                    .any(|a| a.alias.eq_ignore_ascii_case(alias))
            });
    if known || discovered {
        bail!(
            "cannot pin server account '{alias}': pinned execution of server accounts is not supported. To launch Codex with a server account, run `codexctl use <alias>` then `codexctl codex`; this changes the active account"
        );
    }
    Ok(())
}

/// Offline list of known server aliases (from `.catalog.json` and local
/// connection records) for shell completion. Never performs network I/O.
pub(crate) fn cached_aliases() -> Vec<String> {
    let Ok(directory) = root() else {
        return Vec::new();
    };
    let mut aliases = Vec::new();
    if let Ok(bytes) = vault::private_read(&directory.join(".catalog.json"))
        && let Ok(known) = serde_json::from_slice::<KnownAliases>(&bytes)
    {
        aliases.extend(known.aliases);
    }
    if let Ok(entries) = std::fs::read_dir(&directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("json")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && !stem.starts_with('.')
            {
                aliases.push(stem.to_owned());
            }
        }
    }
    let borrowed = directory.join("borrowed");
    if let Ok(lenders) = std::fs::read_dir(&borrowed) {
        for lender in lenders.flatten() {
            let Some(lender_name) = lender.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if let Ok(grants) = std::fs::read_dir(lender.path()) {
                for grant in grants.flatten() {
                    let path = grant.path();
                    if path.extension().and_then(|e| e.to_str()) == Some("json")
                        && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                        && !stem.starts_with('.')
                    {
                        aliases.push(format!("{lender_name}/{stem}"));
                    }
                }
            }
        }
    }
    aliases.sort();
    aliases.dedup();
    aliases
}

pub(super) fn catalog() -> Result<Option<Catalog>> {
    catalog_with_timeout(None)
}

fn catalog_with_timeout(timeout: Option<Duration>) -> Result<Option<Catalog>> {
    let Some(connection) = connection()? else {
        return Ok(None);
    };
    let directory = root()?;
    // Serialize discovery with its cache write so an older response cannot
    // erase a server alias that another discovery already recorded.
    let _discovery = vault::registry_lock(&directory, "catalog.lock")?;
    require_current_connection(&connection)?;
    let mut request = request(&connection, "/v1/accounts")?;
    if let Some(timeout) = timeout {
        request = request.timeout(timeout);
    }
    let response = request.send().context("cannot reach the account server")?;
    let accounts: Vec<Account> = check(response)?.json()?;
    let _lock = native::native_lock(&directory)?;
    require_current_connection(&connection)?;
    for account in &accounts {
        if account.user_id != connection.user_id {
            bail!("server user identity changed");
        }
    }
    store::atomic_write(
        &directory.join(".catalog.json"),
        &serde_json::to_vec(&KnownAliases {
            connection: connection.clone(),
            aliases: accounts
                .iter()
                .map(|account| account.alias.clone())
                .collect(),
        })?,
    )?;
    // Best effort: an older server has no rename list, and a stale record
    // only costs a clear renamed error at its next use.
    let live: Vec<String> = accounts.iter().map(|a| a.alias.clone()).collect();
    // The cleanup is optional: a local scan failure must not fail discovery.
    if let Err(error) =
        native::drop_renamed_connections(&connection.server, &connection.user_id, &live, || {
            let response = self::request(&connection, "/v1/accounts/renamed")
                .ok()?
                .timeout(Duration::from_secs(5))
                .send()
                .ok()?;
            response
                .status()
                .is_success()
                .then(|| response.json::<Vec<String>>().ok())
                .flatten()
        })
    {
        eprintln!("warning: stale connection cleanup failed: {error:#}");
    }
    Ok(Some(Catalog {
        connection,
        accounts,
    }))
}
// Display rows never enter the server catalog used by selection or recovery.
pub(crate) fn devices(revoke: Option<&str>) -> Result<()> {
    let connection = connection()?.context("not connected to an account server")?;
    if let Some(id) = revoke {
        check(
            transport::blocking()?
                .post(format!("{}/v1/devices/revoke", connection.server))
                .bearer_auth(secret(&connection)?)
                .json(&RevokeDevice { id: id.into() })
                .send()?,
        )?;
        println!("Device revoked: {id}");
    } else {
        let devices: Vec<Value> = check(request(&connection, "/v1/devices")?.send()?)?.json()?;
        for device in devices {
            println!(
                "{} {}",
                device["id"].as_str().unwrap_or("?"),
                if device["revoked"] == true {
                    "revoked"
                } else {
                    "active"
                }
            );
        }
    }
    Ok(())
}
pub(crate) fn disconnect(forget: bool) -> Result<()> {
    if super::service_account::enabled()? {
        bail!("service jobs have no saved machine connection to disconnect");
    }
    // Cleanup must remain available while migration waits on the server.
    // The native lock serializes provider restoration with activation.
    let _lock = native::native_lock(&root()?)?;
    native::deactivate_locked()?;
    native::sweep_stale_launches()?;
    if forget {
        let registrations: Vec<_> = [connection()?, registration(&pending_path()?)?]
            .into_iter()
            .flatten()
            .collect();
        for connection in &registrations {
            // Remove only this connection's files after the provider is restored.
            for path in native::connection_files(&root()?)? {
                native::remove_managed_connection(&path, connection)?;
            }
            // Keep the connection as a durable cleanup reference until its credential
            // is gone. A retry after either removal must tolerate a missing token.
            match std::fs::remove_file(connection.token_file.file()?) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
            }
            store::sync_directory(
                connection
                    .token_file
                    .file()?
                    .parent()
                    .context("missing token directory")?,
            )?;
        }
        if !registrations.is_empty() {
            for reference in [path()?, pending_path()?] {
                match std::fs::remove_file(reference) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error.into()),
                }
            }
            store::sync_directory(&root()?)?;
        }
    }
    println!("Disconnected from the remote provider.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{profile, status_json};
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};

    #[test]
    fn an_app_auth_file_is_not_a_local_holder_of_its_seat() {
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({
                "sub": "amir", "exp": 4102444800_u64,
                "https://api.openai.com/auth": {"chatgpt_account_id": "seat", "chatgpt_plan_type": "team"},
            }))
            .unwrap(),
        );
        let token = format!("h.{payload}.s");
        let server = serde_json::json!({"tokens": {"access_token": token, "refresh_token": "r", "account_id": "seat"}});
        let app_auth = serde_json::json!({"auth_mode": "chatgptAuthTokens",
            "tokens": {"access_token": token, "id_token": token, "refresh_token": "", "account_id": "seat"}});
        assert!(!same_seat(&server, &app_auth).unwrap());
        let mut local_work = app_auth.clone();
        local_work["auth_mode"] = serde_json::json!("chatgpt");
        assert!(!same_seat(&server, &local_work).unwrap());
        local_work["tokens"]["refresh_token"] = serde_json::json!("native");
        assert!(same_seat(&server, &local_work).unwrap());
        // The same seat with a refresh token is a holder.
        let login = serde_json::json!({"auth_mode": "chatgpt",
            "tokens": {"access_token": token, "refresh_token": "r", "account_id": "seat"}});
        assert!(same_seat(&server, &login).unwrap());
    }

    #[test]
    fn local_usage_keeps_a_weekly_only_window_in_the_long_column() {
        let usage = serde_json::from_value(serde_json::json!({
            "plan_type": "pro",
            "rate_limit": {"primary_window": {"used_percent": 37, "limit_window_seconds": 604800}},
            "credits": {"has_credits": true, "balance": "12.50"}
        }))
        .unwrap();

        assert_eq!(
            usage_cells(&usage),
            ["-", "37%", "-", "12.50 credits available"]
        );
    }
    #[test]
    fn connected_local_balance_is_short() {
        let usage = serde_json::from_value(serde_json::json!({
            "credits": {"has_credits": true, "balance": "55835.5394250000"}
        }))
        .unwrap();

        assert_eq!(usage_cells(&usage)[3], "55,835.54 credits available");
    }

    #[test]
    fn server_status_hides_credits_without_data_and_shows_it_with_data() {
        let row = |credit: &str| DisplayRow {
            cells: vec![
                "alias".into(),
                "-".into(),
                "pro".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                "-".into(),
                credit.into(),
                "server".into(),
                "-".into(),
                "-".into(),
            ],
            billing: api::BillingClass::RateLimited,
            account: status_json::AccountStatus::local(&profile::Meta::default(), false),
            resets_redeemable: false,
        };

        assert!(!status_columns(&[row("-")], true).contains(&7));
        assert!(status_columns(&[row("12.50 credits available")], true).contains(&7));
        assert!(!status_columns(&[row("12.50 credits available")], false).contains(&7));
    }

    #[test]
    fn server_status_uses_one_reset_inventory_for_counts_and_expiry() {
        let inventory = crate::central::resets::Inventory {
            user_id: "amir".into(),
            accounts: vec![crate::central::resets::Account {
                alias: "P5".into(),
                outcome: crate::central::resets::Outcome::Read {
                    available: 1,
                    applicable: 1,
                    credits: vec![api::ResetCredit {
                        id: "soon".into(),
                        status: "available".into(),
                        reset_type: None,
                        granted_at: None,
                        expires_at: Some("2036-10-29T00:00:00Z".into()),
                        title: None,
                        description: None,
                    }],
                },
            }],
        };

        assert_eq!(
            reset_fields(Some(&inventory), "p5"),
            (Some(1), Some(1), Some(2108851200))
        );
        assert_eq!(
            reset_fields(Some(&inventory), "missing"),
            (None, None, None)
        );
    }

    #[test]
    fn connected_local_reset_uses_relative_time_and_local_date() {
        let reset = chrono::Utc::now().timestamp() + 6 * 86400 + 3 * 3600 + 1800;
        let date = chrono::DateTime::from_timestamp(reset, 0)
            .unwrap()
            .with_timezone(&chrono::Local)
            .format("%a %b %d %H:%M")
            .to_string();
        let usage = serde_json::from_value(serde_json::json!({
            "rate_limit": {"primary_window": {
                "used_percent": 37, "limit_window_seconds": 604800, "reset_at": reset
            }}
        }))
        .unwrap();

        assert_eq!(usage_cells(&usage)[2], format!("in 6d 3h ({date})"));
    }

    fn profiles_with_refresh_only_rotation() -> (tempfile::TempDir, config::Paths, profile::Profile)
    {
        let root = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(root.path().into());
        paths.ensure_dirs().unwrap();
        store::ensure_private_dir(&paths.codex_home()).unwrap();
        let payload=URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({"sub":"amir-login","exp":4102444800_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"amir-seat"}})).unwrap());
        let mut auth = serde_json::json!({"tokens":{"access_token":format!("header.{payload}."),"refresh_token":"older-refresh","account_id":"amir-seat"}});
        store::atomic_write(
            &paths.codex_auth_json(),
            &serde_json::to_vec(&auth).unwrap(),
        )
        .unwrap();
        profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
        auth["tokens"]["refresh_token"] = serde_json::json!("newer-refresh");
        store::atomic_write(
            &paths.codex_auth_json(),
            &serde_json::to_vec(&auth).unwrap(),
        )
        .unwrap();
        let profile = profile::get_profile_from(&paths, "personal").unwrap();
        (root, paths, profile)
    }
    #[test]
    fn when_only_refresh_tokens_differ_then_migration_preserves_both_copies_and_refuses() {
        let (_root, paths, profile) = profiles_with_refresh_only_rotation();
        let result = prepare_auth(&paths, &profile);
        assert!(result.is_err());
        assert!(paths.codex_auth_json().exists());
        assert!(!profile.dir.join(".central-transfer.json").exists());
    }

    #[test]
    fn retiring_live_credentials_clears_the_active_marker() {
        let (_root, paths, profile) = profiles_with_refresh_only_rotation();
        profile::set_active_from(&paths, "personal").unwrap();
        let auth: Value =
            serde_json::from_slice(&std::fs::read(paths.codex_auth_json()).unwrap()).unwrap();
        assert_eq!(
            profile::get_active_from(&paths).unwrap().as_deref(),
            Some("personal")
        );

        retire_local_holders(&paths, &profile, &auth).unwrap();

        assert!(!paths.codex_auth_json().exists());
        assert_eq!(profile::get_active_from(&paths).unwrap(), None);
    }

    #[test]
    fn retiring_another_seat_preserves_live_credentials_and_the_active_marker() {
        let (_root, paths, profile) = profiles_with_refresh_only_rotation();
        profile::set_active_from(&paths, "personal").unwrap();
        let mut auth: Value =
            serde_json::from_slice(&std::fs::read(profile.auth_json_path()).unwrap()).unwrap();
        let claims = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&serde_json::json!({"sub":"another-login","exp":4102444800_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"another-seat"}})).unwrap());
        auth["tokens"]["access_token"] = serde_json::json!(format!("header.{claims}."));
        auth["tokens"]["account_id"] = serde_json::json!("another-seat");
        let original = std::fs::read(paths.codex_auth_json()).unwrap();

        retire_local_holders(&paths, &profile, &auth).unwrap();

        assert_eq!(std::fs::read(paths.codex_auth_json()).unwrap(), original);
        assert_eq!(
            profile::get_active_from(&paths).unwrap().as_deref(),
            Some("personal")
        );
    }
    #[test]
    fn interrupted_login_sessions_are_selected_and_retired_during_migration() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let (_root, paths, profile) = profiles_with_refresh_only_rotation();
        std::fs::remove_file(paths.codex_auth_json()).unwrap();
        let mut newer: Value =
            serde_json::from_slice(&std::fs::read(profile.auth_json_path()).unwrap()).unwrap();
        let old = vault::token(&newer).unwrap();
        let mut claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(old.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        claims["exp"] = serde_json::json!(4102444801_u64);
        newer["tokens"]["access_token"] = serde_json::json!(format!(
            "header.{}.",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        ));
        newer["tokens"]["refresh_token"] = serde_json::json!("newest-refresh");
        let session = store::login_home(&paths, "personal")
            .unwrap()
            .join("session-interrupted");
        store::ensure_private_dir(&session).unwrap();
        store::atomic_write(
            &session.join("auth.json"),
            &serde_json::to_vec(&newer).unwrap(),
        )
        .unwrap();
        assert_eq!(prepare_auth(&paths, &profile).unwrap(), newer);
        retire_local_holders(&paths, &profile, &newer).unwrap();
        assert!(!session.join("auth.json").exists());
        assert!(std::fs::read_dir(&profile.dir).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".retired-")
        }));
    }
    #[test]
    fn recovery_credentials_under_another_alias_are_selected_and_retired() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let (_root, paths, profile) = profiles_with_refresh_only_rotation();
        std::fs::remove_file(paths.codex_auth_json()).unwrap();
        let mut newer: Value =
            serde_json::from_slice(&std::fs::read(profile.auth_json_path()).unwrap()).unwrap();
        let old = vault::token(&newer).unwrap();
        let mut claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(old.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        claims["exp"] = serde_json::json!(4102444801_u64);
        newer["tokens"]["access_token"] = serde_json::json!(format!(
            "header.{}.",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        ));
        newer["tokens"]["refresh_token"] = serde_json::json!("newest-refresh");
        let exec = store::exec_home(&paths, "another-alias").unwrap();
        let session = store::login_home(&paths, "another-alias")
            .unwrap()
            .join("session-interrupted");
        for home in [&exec, &session] {
            store::ensure_private_dir(home).unwrap();
            store::atomic_write(
                &home.join("auth.json"),
                &serde_json::to_vec(&newer).unwrap(),
            )
            .unwrap();
        }
        assert_eq!(prepare_auth(&paths, &profile).unwrap(), newer);
        retire_local_holders(&paths, &profile, &newer).unwrap();
        assert!(!exec.join("auth.json").exists());
        assert!(!session.join("auth.json").exists());
        assert!(!profile.auth_json_path().exists());
    }
    #[test]
    fn metadata_less_profile_credentials_are_selected_and_retired() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let (_root, paths, profile) = profiles_with_refresh_only_rotation();
        std::fs::remove_file(paths.codex_auth_json()).unwrap();
        let mut newer: Value =
            serde_json::from_slice(&std::fs::read(profile.auth_json_path()).unwrap()).unwrap();
        let mut claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(vault::token(&newer).unwrap().split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        claims["exp"] = serde_json::json!(4102444801_u64);
        newer["tokens"]["access_token"] = serde_json::json!(format!(
            "header.{}.",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        ));
        newer["tokens"]["refresh_token"] = serde_json::json!("latest-refresh");
        let orphan = paths.profiles_dir().join("interrupted-save/auth.json");
        store::atomic_write(&orphan, &serde_json::to_vec(&newer).unwrap()).unwrap();
        assert_eq!(prepare_auth(&paths, &profile).unwrap(), newer);
        retire_local_holders(&paths, &profile, &newer).unwrap();
        assert!(!orphan.exists());
    }
    #[test]
    fn a_holder_missing_workspace_evidence_blocks_migration_before_handoff() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let root = tempfile::tempdir().unwrap();
        let paths = config::Paths::from_home(root.path().to_path_buf());
        paths.ensure_dirs().unwrap();
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({"sub":"amir-login","exp":4102444800_u64}))
                .unwrap(),
        );
        let auth = serde_json::json!({"tokens":{"access_token":format!("header.{payload}."),"refresh_token":"same-refresh","account_id":"workspace"}});
        store::atomic_write(
            &paths.codex_auth_json(),
            &serde_json::to_vec(&auth).unwrap(),
        )
        .unwrap();
        profile::save_profile_to(&paths, "personal", None, &paths.codex_auth_json()).unwrap();
        let mut claimless = auth.clone();
        claimless["tokens"]
            .as_object_mut()
            .unwrap()
            .remove("account_id");
        store::atomic_write(
            &paths.codex_auth_json(),
            &serde_json::to_vec(&claimless).unwrap(),
        )
        .unwrap();
        let profile = profile::get_profile_from(&paths, "personal").unwrap();
        assert!(
            prepare_auth(&paths, &profile)
                .unwrap_err()
                .to_string()
                .contains("workspace")
        );
        assert!(profile.auth_json_path().exists());
        assert!(paths.codex_auth_json().exists());
        assert!(!profile.dir.join(".central-transfer.json").exists());
    }
}
