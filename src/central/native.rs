//! Native TUI credentials through Codex's command-backed provider authentication.
use super::loans::AccountRef;
use super::{
    owner::{TokenRequest, TokenResponse},
    vault,
};
use crate::config::{codex_config_path as config_path, write_codex_config as write_config};
use crate::{api, config, store};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use toml_edit::{Item, value};

mod app_auth;
mod config_file;
mod history;
mod launch;
pub(crate) use app_auth::{
    AppAuthAction, refuse_app_auth, refuse_while_enabled, run as run_app_auth,
    snapshot as app_auth_snapshot,
};
use config_file::{
    Activation, ActivationRollback, document, prepare_provider_document, read_optional_file,
    remove_pointer_then_marker_audited, restore_config, rollback_or_context,
    write_pointer_with_rollback,
};
#[cfg(test)]
use config_file::{
    remove_active_pointer_with, remove_pointer_then_marker_with, restore_active_pointer,
    write_pointer_after_connection,
};
pub(crate) use history::print_history;
#[cfg(test)]
use history::{
    ACTIVE_HISTORY, ACTIVE_HISTORY_LIMIT, ACTIVE_HISTORY_ROTATED, ActiveHistoryEntry,
    render_parent_cmd,
};
use history::{PointerCause, append_active_history, remove_active_pointer_audited};
pub(super) use launch::LaunchSignals;
#[cfg(feature = "central-prototype")]
pub(crate) use launch::pinned_arguments;
pub(super) use launch::sweep_stale_launches;
pub(crate) use launch::{PinnedLaunch, launch_owners, prepare_included_codex, run_pinned_codex};

pub(super) const PROVIDER: &str = "codexctl-central";
const ACTIVE_POINTER: &str = ".active-account";
const BILLING_SWITCH_NOTICE: &str = "ALL running Codex sessions on this machine will also move to this account within 60 seconds and may bill credits.";

fn billing_switch_prompt() -> String {
    format!("This remote account may bill credits. {BILLING_SWITCH_NOTICE} Switch?")
}

#[derive(Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
struct Connection {
    #[serde(default)]
    user_id: Option<String>,
    #[serde(default)]
    alias: Option<String>,
    server: String,
    device_token_file: super::service_account::MachineCredential,
    account_id: String,
    revision: String,
    #[serde(default)]
    allow_billing: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    launch_pinned: bool,
    #[serde(default)]
    approved_billing_plan: Option<String>,
    #[serde(default)]
    approved_billing_class: Option<api::BillingClass>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    session_id: String,
    /// The grant a borrowed account was selected with. Token requests send
    /// it, so a later grant of the same name needs a new selection.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    loan_id: Option<String>,
}
fn root() -> Result<PathBuf> {
    Ok(config::default_paths()?.codexctl_dir().join("central"))
}
fn connection_path(alias: &str) -> Result<PathBuf> {
    let reference = AccountRef::parse(alias)?;
    let path = reference.connection_file(&root()?);
    if reference.is_borrowed()
        && let Some(parent) = path.parent()
    {
        store::ensure_private_dir(parent)?;
    }
    Ok(path)
}
fn codex_home() -> Result<PathBuf> {
    Ok(config::default_paths()?.codex_home())
}
pub(super) fn native_lock(directory: &Path) -> Result<vault::Lock> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match vault::lock(directory, "native.lock") {
            Ok(file) => return Ok(file),
            Err(error)
                if error
                    .downcast_ref::<std::fs::TryLockError>()
                    .is_some_and(|e| matches!(e, std::fs::TryLockError::WouldBlock))
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10))
            }
            Err(error) => return Err(error),
        }
    }
}
pub(crate) fn require_local_mode() -> Result<()> {
    require_local_mode_from(&config::default_paths()?)
}
fn require_local_mode_from(paths: &config::Paths) -> Result<()> {
    if !paths
        .codexctl_dir()
        .join("central/.native-active.json")
        .try_exists()?
    {
        return Ok(());
    }
    let home = paths.codex_home();
    if document(&home)?
        .get("model_provider")
        .and_then(Item::as_str)
        == Some(PROVIDER)
    {
        bail!(
            "remote provider is active; run codexctl codex or disconnect before local account wrappers"
        );
    }
    Ok(())
}

#[must_use = "keep this guard alive for the complete local credential operation"]
pub(crate) struct LocalOperation {
    _guard: std::fs::File,
    paths: config::Paths,
}

pub(crate) fn local_operation(paths: &config::Paths) -> Result<LocalOperation> {
    require_local_mode_from(paths)?;
    let operation = local_lease(paths)?;
    operation.revalidate()?;
    Ok(operation)
}

/// Restore the local provider and retain a lease through its credential swap.
pub(crate) fn local_selection() -> Result<LocalOperation> {
    let operation = local_lease(&config::default_paths()?)?;
    deactivate()?;
    operation.revalidate()?;
    Ok(operation)
}

fn local_lease(paths: &config::Paths) -> Result<LocalOperation> {
    let guard = vault::mode_lock(
        &paths.codexctl_dir().join("central"),
        vault::LockMode::Shared,
    )?;
    Ok(LocalOperation {
        _guard: guard,
        paths: paths.clone(),
    })
}

impl LocalOperation {
    pub fn revalidate(&self) -> Result<()> {
        require_local_mode_from(&self.paths)
    }

    pub fn run_child(
        &self,
        command: &mut std::process::Command,
    ) -> Result<std::process::ExitStatus> {
        run_child_with_lease(&self._guard, command)
    }
}

fn run_child_with_lease(
    guard: &std::fs::File,
    command: &mut std::process::Command,
) -> Result<std::process::ExitStatus> {
    spawn_child_with_lease(guard, command)?
        .wait()
        .context("Codex process failed to wait")
}

fn spawn_child_with_lease(
    guard: &std::fs::File,
    command: &mut std::process::Command,
) -> Result<std::process::Child> {
    use std::os::{fd::AsRawFd, unix::process::CommandExt};
    let fd = guard.as_raw_fd();
    // The child retains the mode lease if its launcher dies.
    unsafe {
        command.pre_exec(move || {
            let flags = libc::fcntl(fd, libc::F_GETFD);
            if flags == -1 || libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.spawn().context("Codex process failed to run")
}

/// Whether this home's active provider is the account server.
pub(crate) fn central_active() -> Result<bool> {
    let paths = config::default_paths()?;
    let marker = paths.codexctl_dir().join("central/.native-active.json");
    if !marker.try_exists()? {
        return Ok(false);
    }
    Ok(document(&paths.codex_home())?
        .get("model_provider")
        .and_then(Item::as_str)
        == Some(PROVIDER))
}

/// Reject resuming a saved session whose rollout records another provider
/// before launching `codexctl-central`, since Codex >= 0.171 refuses to change
/// `model_provider` on `thread/resume`.
pub(crate) fn require_central_resume_compatible(
    home: &Path,
    args: &[String],
    pinned_alias: Option<&str>,
    allow_billing: bool,
) -> Result<()> {
    let active = central_active()?;
    super::sessions::require_central_resume_compatible(
        home,
        args,
        pinned_alias,
        allow_billing,
        active,
    )
}

/// Launch the active server account with `codexctl-central`.
/// Local account launches remain the caller's responsibility.
pub(crate) fn run_codex(args: &[String]) -> Result<Option<i32>> {
    use std::os::unix::process::ExitStatusExt;
    let paths = config::default_paths()?;
    let directory = paths.codexctl_dir().join("central");
    let marker = directory.join(".native-active.json");
    if !marker.try_exists()? {
        return Ok(None);
    }
    let lease = vault::mode_lock(&directory, vault::LockMode::Shared)?;
    let home = {
        let _lock = native_lock(&directory)?;
        if !marker.try_exists()? {
            return Ok(None);
        }
        let home = paths.codex_home();
        if document(&home)?
            .get("model_provider")
            .and_then(Item::as_str)
            != Some(PROVIDER)
        {
            return Ok(None);
        }
        if std::env::var_os("CODEX_HOME").is_some()
            || std::env::var_os("CODEXCTL_PINNED_ALIAS").is_some()
        {
            bail!("server account launch refuses an inherited or pinned Codex home");
        }
        let activation: Activation = serde_json::from_slice(&vault::private_read(&marker)?)?;
        if activation.home != home {
            bail!("remote provider is active in another Codex home");
        }
        home
    };
    let args = pinned_arguments(args)?;
    super::sessions::require_central_resume_compatible(&home, &args, None, false, true)?;
    // Explicitly pass the central provider before user arguments so a prompt
    // after `--` remains a prompt.
    let mut command = std::process::Command::new("codex");
    command
        .args(["-c", "model_provider=\"codexctl-central\""])
        .args(args);
    let status = run_child_with_lease(&lease, &mut command)?;
    Ok(Some(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(1)),
    ))
}

pub(super) fn exclusive_mode(paths: &config::Paths) -> Result<std::fs::File> {
    vault::mode_lock(
        &paths.codexctl_dir().join("central"),
        vault::LockMode::Exclusive,
    )
}
fn fetch(connection: &Connection, refresh: bool) -> Result<TokenResponse> {
    super::transport::origin(&connection.server)?;
    let secret = connection.device_token_file.read_for(&connection.server)?;
    let http = super::transport::blocking()?;
    let mut request = http
        .post(format!(
            "{}/v1/token",
            connection.server.trim_end_matches('/')
        ))
        .bearer_auth(secret.trim())
        .json(&TokenRequest {
            previous_revision: (refresh && !connection.revision.is_empty())
                .then(|| connection.revision.clone()),
            account_id: (!connection.account_id.is_empty()).then(|| connection.account_id.clone()),
            billing: true,
            alias: connection.alias.clone(),
            loan_id: connection.loan_id.clone(),
        });
    if !connection.session_id.is_empty() {
        request = request.header("x-codexctl-session", &connection.session_id);
    }
    let response = request.send().context("central token request failed")?;
    let status = response.status();
    if !status.is_success() {
        let body = response.json::<serde_json::Value>().ok();
        let reason = body.as_ref().and_then(|v| v["error"].as_str());
        match (status, reason) {
            (reqwest::StatusCode::CONFLICT, Some("unsupported_workspace_routing")) => bail!(
                "this account requires workspace routing that the central native provider does not yet support"
            ),
            (reqwest::StatusCode::NOT_FOUND, Some("account_renamed")) => {
                if let Some(renamed) = body.as_ref().and_then(|v| v["alias"].as_str()) {
                    // Never follow a rename silently: the operator picks the account.
                    let old = connection.alias.as_deref().unwrap_or("this account");
                    if connection.launch_pinned {
                        bail!(
                            "server account {old} was renamed to {renamed}; relaunch with codexctl codex --account {renamed}"
                        );
                    }
                    bail!(
                        "server account {old} was renamed to {renamed}; run codexctl use {renamed}"
                    );
                }
                bail!("central token request rejected (HTTP {})", status)
            }
            // A loan never moves a lane to another account by itself.
            (_, Some("loan_ended")) => bail!(
                "the loan of this server account ended; select another account with codexctl use"
            ),
            (_, Some("loan_paused")) => bail!(
                "the loan of this server account is paused: the lender is disabled or the lender's login changed"
            ),
            (_, Some("ambiguous_loan")) => {
                bail!("two active loans share this borrowed name; ask a lender to end one")
            }
            _ => bail!("central token request rejected (HTTP {})", status),
        }
    }
    let token: TokenResponse = response.json().context("invalid central token response")?;
    if !token.native_routing_supported {
        bail!("server has not verified supported workspace routing for the native provider");
    }
    if connection.user_id.is_some() && token.user_id != connection.user_id {
        bail!("server user identity changed");
    }
    if !connection.account_id.is_empty() && token.chatgpt_account_id != connection.account_id {
        bail!("central account identity changed");
    }
    if token.access_token.is_empty()
        || token.revision.is_empty()
        || token.chatgpt_account_id.is_empty()
    {
        bail!("incomplete central token response");
    }
    Ok(token)
}
fn save_connection(path: &Path, connection: &Connection) -> Result<()> {
    store::atomic_write(path, &serde_json::to_vec(connection)?)
}
fn read_connection(path: &Path) -> Result<Connection> {
    Ok(serde_json::from_slice(&vault::private_read(path)?)?)
}

pub fn connect(alias: &str, server: &str, token_file: &Path) -> Result<()> {
    let alias = store::validate_alias(alias)?;
    let path = connection_path(alias)?;
    let _lock = native_lock(&root()?)?;
    if path.try_exists()? || store::profile_dir(&config::default_paths()?, alias)?.try_exists()? {
        bail!("alias already exists");
    }
    let mut connection = Connection {
        user_id: None,
        alias: None,
        server: server.into(),
        device_token_file: std::fs::canonicalize(token_file)?.into(),
        account_id: String::new(),
        revision: String::new(),
        allow_billing: false,
        launch_pinned: false,
        approved_billing_plan: None,
        approved_billing_class: None,
        session_id: String::new(),
        loan_id: None,
    };
    drop(_lock);
    let token = fetch(&connection, false)?;
    let _lock = native_lock(&root()?)?;
    if path.try_exists()? {
        bail!("alias registered while connecting");
    }
    connection.account_id = token.chatgpt_account_id;
    connection.revision = token.revision;
    save_connection(&path, &connection)?;
    println!("registered remote account {alias}; run codexctl use {alias}");
    Ok(())
}

/// After a server rename, move this machine's connection record and active
/// pointer to the new alias. Other machines learn the rename at their next
/// catalog read or token refresh.
pub(super) fn follow_rename(old: &str, new: &str) -> Result<()> {
    let directory = root()?;
    if !directory.try_exists()? {
        return Ok(());
    }
    let _lock = native_lock(&directory)?;
    // The server matches aliases without case, so the local record may be
    // spelled differently from the request.
    let Some(old_path) = find_connection(&directory, old)? else {
        return Ok(());
    };
    let new_path = connection_path(new)?;
    if new_path.try_exists()? && !same_file(&old_path, &new_path)? {
        bail!(
            "the server renamed {old} to {new}, but this machine has another connection named {new}; remove it, then run codexctl use {new}"
        );
    }
    let mut connection = read_connection(&old_path)?;
    connection.alias = Some(new.to_owned());
    // Order for crash recovery: the new record first, then the pointer,
    // then the old record. Every prefix leaves a usable record, and a stale
    // one fails with the server's renamed message.
    store::atomic_write(&new_path, &serde_json::to_vec(&connection)?)?;
    store::sync_directory(&directory)?;
    move_active_pointer(&directory, old, new)?;
    if !same_file(&old_path, &new_path)? {
        std::fs::remove_file(&old_path)?;
        store::sync_directory(&directory)?;
    }
    Ok(())
}

/// The connection record whose alias matches `alias` without case.
fn find_connection(directory: &Path, alias: &str) -> Result<Option<PathBuf>> {
    let exact = connection_path(alias)?;
    if exact.try_exists()? {
        return Ok(Some(exact));
    }
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        let matches = path.extension().is_some_and(|e| e == "json")
            && path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(|stem| stem.eq_ignore_ascii_case(alias));
        if matches && read_connection(&path).is_ok() {
            return Ok(Some(path));
        }
    }
    Ok(None)
}

/// The workspace this machine's record names for `alias`, to bind a rename.
pub(super) fn connection_account_id(alias: &str) -> Result<Option<String>> {
    let directory = root()?;
    if !directory.try_exists()? {
        return Ok(None);
    }
    Ok(find_connection(&directory, alias)?
        .map(|path| read_connection(&path))
        .transpose()?
        .map(|connection| connection.account_id))
}

/// Refuse a rename whose new name already holds an unrelated local record,
/// before the server commits it.
pub(super) fn rename_preflight(old: &str, new: &str) -> Result<()> {
    let directory = root()?;
    if directory.try_exists()?
        && let Some(existing) = find_connection(&directory, new)?
        && find_connection(&directory, old)?
            .map(|source| same_file(&source, &existing))
            .transpose()?
            != Some(true)
    {
        bail!(
            "this machine already has a server connection named {new}; disconnect or remove it before renaming"
        );
    }
    let profile = store::profile_dir(&config::default_paths()?, new)?;
    // A confirmed transfer marker is the server account's own local trace.
    if profile.try_exists()? && !profile.join(".central-transfer.json").try_exists()? {
        bail!(
            "a local profile named {new} exists; remove or rename it before renaming the server account"
        );
    }
    Ok(())
}

/// Drop this registration's records for aliases the server renamed, except
/// the active one, which keeps reporting the server's renamed message. The
/// rename list is fetched only when a record is missing from the catalog.
/// Call under the native lock.
pub(super) fn drop_renamed_connections(
    server: &str,
    user_id: &str,
    live: &[String],
    renamed: impl FnOnce() -> Option<Vec<String>>,
) -> Result<()> {
    let directory = root()?;
    if !directory.try_exists()? {
        return Ok(());
    }
    let active = read_active_alias().ok();
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(&directory)? {
        let path = entry?.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let Ok(connection) = read_connection(&path) else {
            continue;
        };
        let alias = connection_alias(&path, &connection);
        if connection.server == server
            && connection.user_id.as_deref() == Some(user_id)
            && !connection.launch_pinned
            && !live.iter().any(|a| a.eq_ignore_ascii_case(&alias))
            && !active
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&alias))
        {
            candidates.push((path, alias));
        }
    }
    if candidates.is_empty() {
        return Ok(());
    }
    let Some(renamed) = renamed() else {
        return Ok(());
    };
    let mut removed = false;
    for (path, alias) in candidates {
        if renamed.iter().any(|a| a.eq_ignore_ascii_case(&alias)) {
            std::fs::remove_file(&path)?;
            removed = true;
        }
    }
    if removed {
        store::sync_directory(&directory)?;
    }
    Ok(())
}

fn move_active_pointer(history_root: &Path, old: &str, new: &str) -> Result<()> {
    let pointer = active_pointer_path()?;
    if !(pointer.try_exists()?
        && read_active_alias().is_ok_and(|active| active.eq_ignore_ascii_case(old)))
    {
        return Ok(());
    }
    let previous = vault::private_read(&pointer)?;
    store::atomic_write(&pointer, format!("{new}\n").as_bytes())?;
    if let Err(error) = append_active_history(
        history_root,
        Some(old.to_owned()),
        Some(new.to_owned()),
        PointerCause::Rename,
    ) {
        store::atomic_write(&pointer, &previous)?;
        return Err(error);
    }
    Ok(())
}

/// True when both paths name one file, as a case-only rename does on a
/// case-insensitive filesystem.
fn same_file(left: &Path, right: &Path) -> Result<bool> {
    if left == right {
        return Ok(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(left), std::fs::metadata(right)) {
            (Ok(a), Ok(b)) => Ok(a.dev() == b.dev() && a.ino() == b.ino()),
            _ => Ok(false),
        }
    }
    #[cfg(not(unix))]
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(a), Ok(b)) => Ok(a == b),
        _ => Ok(false),
    }
}

fn active_pointer_path() -> Result<PathBuf> {
    Ok(root()?.join(ACTIVE_POINTER))
}
fn read_active_alias() -> Result<String> {
    let path = active_pointer_path()?;
    if !path.try_exists()? {
        bail!("active account pointer is missing; run codexctl use again");
    }
    let raw = String::from_utf8(vault::private_read(&path)?)
        .context("invalid active account pointer; run codexctl use again")?;
    let alias = raw.trim();
    if alias.is_empty()
        || (raw != alias && raw != format!("{alias}\n") && raw != format!("{alias}\r\n"))
    {
        bail!("invalid active account pointer; run codexctl use again");
    }
    AccountRef::parse(alias)
        .map(|reference| reference.name())
        .map_err(|_| anyhow::anyhow!("invalid active account pointer; run codexctl use again"))
}

fn connection_alias(path: &Path, connection: &Connection) -> String {
    connection
        .alias
        .clone()
        .or_else(|| {
            path.file_stem()
                .and_then(|name| name.to_str())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "unknown".to_owned())
}

fn validate_token_account(token: &str, expected_account: &str) -> Result<()> {
    let actual = api::token_identity(token)
        .and_then(|identity| identity.account_id)
        .context("central access token has no workspace claim")?;
    if actual != expected_account {
        bail!("central access token workspace does not match the selected account");
    }
    Ok(())
}

fn billing_error(alias: &str, token: &TokenResponse) -> anyhow::Error {
    if token.billing_class == Some(api::BillingClass::Unknown)
        && token.statusline_usage.as_ref().is_some_and(|usage| {
            usage
                .five_hour_used_percent
                .is_some_and(|used| used >= 100.0)
                || usage.weekly_used_percent.is_some_and(|used| used >= 100.0)
        })
    {
        anyhow::anyhow!("remote account {alias} is exhausted; run codexctl use")
    } else {
        anyhow::anyhow!("remote billing changed; select the account again with billing approval")
    }
}

fn is_billing_approved(connection: &Connection, token: &TokenResponse) -> bool {
    connection.allow_billing
        && (connection.launch_pinned
            || (connection.approved_billing_plan == token.chatgpt_plan_type
                && connection.approved_billing_class == token.billing_class))
}

fn finish_token(
    path: &Path,
    connection: &Connection,
    token: TokenResponse,
    expected_active: Option<&str>,
) -> Result<()> {
    let alias = connection_alias(path, connection);
    validate_token_account(&token.access_token, &connection.account_id)?;
    let _launch = connection
        .launch_pinned
        .then(|| launch::lock_live_launch(path))
        .transpose()?;
    let mut latest = read_connection(path)?;
    if let Some(expected) = expected_active
        && read_active_alias()?.as_str() != expected
    {
        bail!("active account changed during token retrieval; retry");
    }
    // A borrowed connection may share its workspace with a newer grant, so
    // the grant pin is part of the identity checked before publishing.
    if latest.account_id != connection.account_id
        || latest.loan_id != connection.loan_id
        || latest.server != connection.server
        || latest.device_token_file != connection.device_token_file
    {
        bail!("remote connection changed during token retrieval");
    }
    let billing_approved = is_billing_approved(&latest, &token);
    if connection.launch_pinned && !billing_approved {
        launch::require_headroom(&alias, &token)?;
    }
    if token.billing_class != Some(api::BillingClass::RateLimited) && !billing_approved {
        return Err(billing_error(&alias, &token));
    }
    if latest.revision == connection.revision {
        latest.revision = token.revision;
        save_connection(path, &latest)?;
        let hint = TokenExpiryHint {
            revision: latest.revision.clone(),
            access_expires_at: api::token_expiry(&token.access_token),
        };
        store::atomic_write(
            &token_sidecar_path(path, "token-expiry")?,
            &serde_json::to_vec(&hint)?,
        )?;
    }
    if let (Ok(paths), Ok(selection), Some(usage)) = (
        config::default_paths(),
        statusline_identity(path, connection),
        token.statusline_usage,
    ) {
        crate::statusline::record(&paths, selection, token.label.as_deref(), Some(usage));
    }
    println!("{}", token.access_token);
    Ok(())
}
/// The directory whose native lock guards a connection file. Borrowed
/// connections share the central root lock with activation; private launch
/// connections keep their own directory's lock.
fn connection_lock_directory(path: &Path, root: &Path) -> Result<PathBuf> {
    if path.starts_with(root.join("borrowed")) {
        return Ok(root.to_owned());
    }
    Ok(path
        .parent()
        .context("missing connection directory")?
        .to_owned())
}

#[derive(Serialize, Deserialize)]
struct TokenExpiryHint {
    revision: String,
    #[serde(default)]
    access_expires_at: Option<i64>,
}

fn token_sidecar_path(path: &Path, name: &str) -> Result<PathBuf> {
    Ok(path.with_file_name(format!(
        ".{}.{name}.json",
        path.file_name()
            .context("missing connection filename")?
            .to_string_lossy()
    )))
}

// A prior helper can change the connection during rollback. Ignore expiry from
// a different revision, including a crash between the two atomic file writes.
fn token_expiry_hint(path: &Path, connection: &Connection) -> Result<Option<i64>> {
    let hint = vault::private_read(&token_sidecar_path(path, "token-expiry")?)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<TokenExpiryHint>(&bytes).ok());
    Ok(hint
        .filter(|hint| hint.revision == connection.revision)
        .and_then(|hint| hint.access_expires_at))
}

// Callers hold the native lock. A rerun after a 401 fetches the current
// revision without forcing another rotation of healthy shared credentials.
fn token_needs_refresh(path: &Path, connection: &Connection) -> Result<bool> {
    Ok(token_expiry_hint(path, connection)?
        .is_some_and(|expiry| expiry.saturating_sub(chrono::Utc::now().timestamp()) < 3600))
}

pub(crate) fn print_token(path: &Path) -> Result<()> {
    if let Some(pinned) = launch::inherited_connection()?
        && pinned != path
    {
        bail!("remote credentials cannot be supplied from another pinned connection");
    }
    let directory = connection_lock_directory(path, &root()?)?;
    let directory = directory.as_path();
    let connection = {
        let _lock = native_lock(directory)?;
        read_connection(path)?
    };
    if let Some(alias) = std::env::var_os("CODEXCTL_PINNED_ALIAS")
        && (!connection.launch_pinned
            || connection.alias.as_deref() != alias.to_str()
            || std::env::var_os("CODEX_HOME").is_some())
    {
        bail!("remote credentials cannot be supplied to this pinned launch");
    }
    if connection.launch_pinned {
        launch::require_live_launch(path)?;
    }
    let refresh = {
        let _lock = native_lock(directory)?;
        token_needs_refresh(path, &connection)?
    };
    let token = fetch(&connection, refresh)?;
    let _lock = native_lock(directory)?;
    finish_token(path, &connection, token, None)
}
pub(crate) fn print_active_token() -> Result<()> {
    if let Some(path) = launch::inherited_connection()? {
        return print_token(&path);
    }
    if std::env::var_os("CODEXCTL_PINNED_ALIAS").is_some() {
        bail!("remote credentials cannot be supplied to a pinned local launch");
    }
    let directory = root()?;
    let (alias, path, connection, refresh) = {
        let _lock = native_lock(&directory)?;
        let alias = read_active_alias()?;
        let path = connection_path(&alias)?;
        if !path.try_exists()? {
            bail!(
                "active account pointer names missing connection {alias}; run codexctl use again"
            );
        }
        let connection = read_connection(&path)?;
        let refresh = token_needs_refresh(&path, &connection)?;
        (alias, path, connection, refresh)
    };
    let token = fetch(&connection, refresh)?;
    let _lock = native_lock(&directory)?;
    finish_token(&path, &connection, token, Some(&alias))
}
/// Change the host relay route without touching account or billing selection.
pub(crate) fn configure_relay(listen: Option<std::net::SocketAddr>) -> Result<()> {
    if std::env::var_os("CODEX_HOME").is_some()
        || std::env::var_os("CODEXCTL_PINNED_ALIAS").is_some()
    {
        bail!("relay routing cannot be changed from an inherited or pinned Codex home");
    }
    let paths = config::default_paths()?;
    // Prove a requested listener before taking native/store locks. The route
    // state is compared again by the locked writer before it is applied.
    let route_proof = crate::relay::preflight_configuration(&paths, listen)?;
    paths.ensure_dirs()?;
    let _native = native_lock(&root()?)?;
    let _store = store::try_lock(&paths)?
        .context("local account store is busy; retry relay configuration")?;
    crate::relay::configure_central_route(&paths, &route_proof)
}

/// Resolve explicit unmigrated local names without requiring an online catalog.
pub(crate) fn known_local_alias(alias: &str) -> Result<bool> {
    if AccountRef::parse(alias)?.is_borrowed() {
        return Ok(false);
    }
    let paths = config::default_paths()?;
    let local = store::profile_dir(&paths, alias)?;
    if local.try_exists()? && !local.join(".central-transfer.json").try_exists()? {
        if connection_path(alias)?.try_exists()? {
            bail!("remote alias conflicts with a local profile; rename one before selection");
        }
        store::require_local_auth(&local.join("auth.json"))?;
        return Ok(true);
    }
    Ok(false)
}

pub(crate) fn activate(
    alias: Option<&str>,
    allow_billing: bool,
    allow_resets: bool,
    restart_daemon: bool,
) -> Result<bool> {
    let receipt_root = config::default_paths()?.codexctl_dir();
    crate::outcomes::with_selection_receipt(&receipt_root, |selection| {
        activate_with_receipt(
            alias,
            allow_billing,
            allow_resets,
            restart_daemon,
            selection,
        )
    })
}

struct ActivationTarget {
    alias: String,
    catalog: Option<super::remote::Catalog>,
    redeem_reset: bool,
    path: PathBuf,
}

fn resolve_activation_target(
    alias: Option<&str>,
    allow_resets: bool,
) -> Result<Option<ActivationTarget>> {
    // A borrowed reference is matched in its normalized, lowercase form.
    let normalized = alias
        .map(|alias| {
            AccountRef::parse(alias).map(|reference| {
                if reference.is_borrowed() {
                    reference.name()
                } else {
                    alias.to_owned()
                }
            })
        })
        .transpose()?;
    let alias = normalized.as_deref();
    if let Some(alias) = alias
        && known_local_alias(alias)?
    {
        return Ok(None);
    }
    let catalog = super::remote::catalog()?;
    let mut redeem_reset = false;
    let selected_remote = catalog
        .as_ref()
        .map(|catalog| {
            let accounts = &catalog.accounts;
            if let Some(alias) = alias {
                accounts
                    .iter()
                    .find(|a| a.alias == alias)
                    .map(|a| a.alias.clone())
                    .context("server account alias not found")
            } else {
                let (alias, redeem) = super::remote::select_for_activation(accounts, allow_resets)?;
                redeem_reset = redeem;
                Ok(alias)
            }
        })
        .transpose()?;
    let alias = selected_remote.as_deref().or(alias);
    let selected = match alias {
        Some(alias) => alias.to_owned(),
        None => {
            let directory = root()?;
            if !directory.try_exists()? {
                return Ok(None);
            }
            let candidates = std::fs::read_dir(&directory)?
                .collect::<std::io::Result<Vec<_>>>()?
                .into_iter()
                .map(|e| e.path())
                .filter(|p| {
                    p.extension().is_some_and(|e| e == "json")
                        && p.file_name()
                            .is_some_and(|n| !n.to_string_lossy().starts_with('.'))
                })
                .collect::<Vec<_>>();
            if candidates.is_empty() {
                return Ok(None);
            }
            if candidates.len() != 1 {
                bail!("multiple remote accounts registered; select an explicit alias");
            }
            candidates[0]
                .file_stem()
                .and_then(|s| s.to_str())
                .context("invalid remote alias")?
                .to_owned()
        }
    };
    let path = connection_path(&selected)?;
    if (catalog.is_some() || path.try_exists()?)
        && (std::env::var_os("CODEX_HOME").is_some()
            || std::env::var_os("CODEXCTL_PINNED_ALIAS").is_some())
    {
        bail!("remote activation refuses an inherited or pinned Codex home");
    }
    if catalog.is_none() && !path.try_exists()? {
        return Ok(None);
    }
    Ok(Some(ActivationTarget {
        alias: selected,
        catalog,
        redeem_reset,
        path,
    }))
}

fn enforce_activation_billing_policy(
    alias: &str,
    token: &TokenResponse,
    explicit: bool,
    allow_billing: bool,
    redeem_reset: bool,
) -> Result<bool> {
    let usage_based = token.billing_class != Some(api::BillingClass::RateLimited);
    if redeem_reset
        && !token
            .chatgpt_plan_type
            .as_deref()
            .is_some_and(api::is_known_rate_limited_plan)
    {
        bail!("automatic reset selection refuses usage-based or unknown plans");
    }
    if usage_based && !explicit && !redeem_reset {
        bail!("automatic remote selection refuses usage-based or unknown billing");
    }
    // Automatic selection rechecks the borrower backoff on fresh usage.
    if !explicit
        && AccountRef::parse(alias)?.is_borrowed()
        && !super::loans::token_below_borrower_backoff(token.statusline_usage.as_ref())
    {
        bail!(
            "borrowed account {alias} reached the borrower backoff; the lender's lanes come first"
        );
    }
    if usage_based && !allow_billing && !redeem_reset {
        use std::io::IsTerminal;
        if !std::io::stdin().is_terminal() {
            bail!(
                "remote account may bill credits; {BILLING_SWITCH_NOTICE} Use --allow-billing explicitly"
            );
        }
        if !dialoguer::Confirm::new()
            .with_prompt(billing_switch_prompt())
            .default(false)
            .interact()?
        {
            bail!("remote billing switch declined");
        }
    }
    Ok(usage_based)
}

fn redeem_reset_and_confirm_included(alias: &str, connection: &Connection) -> Result<()> {
    let response = super::remote::redeem_reset(alias)?;
    if !matches!(
        response.code,
        api::ConsumeResetCode::Reset | api::ConsumeResetCode::AlreadyRedeemed
    ) {
        bail!("banked reset did not clear the account's exhausted window");
    }
    eprintln!("codexctl: redeemed a banked reset for {alias}; checking included usage");
    for attempt in 0..4 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(1));
        }
        let refreshed = fetch(connection, false)
            .context("a reset was redeemed, but activation could not confirm included usage; wait and retry codexctl use without --allow-resets")?;
        if refreshed.billing_class == Some(api::BillingClass::RateLimited) {
            return Ok(());
        }
    }
    bail!(
        "a reset was redeemed, but included usage is not yet confirmed; activation was not completed; wait and retry codexctl use without --allow-resets"
    )
}

fn activate_with_receipt(
    alias: Option<&str>,
    allow_billing: bool,
    allow_resets: bool,
    restart_daemon: bool,
    selection: &mut crate::outcomes::SelectionReceipt,
) -> Result<bool> {
    if super::service_account::enabled()? {
        bail!("service jobs cannot activate the host account; run codexctl codex instead");
    }
    let explicit = alias.is_some();
    let Some(ActivationTarget {
        alias: selected,
        catalog,
        redeem_reset,
        path,
    }) = resolve_activation_target(alias, allow_resets)?
    else {
        return Ok(false);
    };
    let alias = selected.as_str();
    let paths = config::default_paths()?;
    let directory = root()?;
    let shared = vault::mode_lock(&directory, vault::LockMode::Shared)?;
    let switching_server = {
        let _lock = native_lock(&directory)?;
        directory.join(".native-active.json").try_exists()?
            && document(&paths.codex_home())?
                .get("model_provider")
                .and_then(Item::as_str)
                == Some(PROVIDER)
    };
    // Server sessions share the active provider and resolve the selected account
    // on each helper refresh. Only entry from local mode must exclude credential
    // owners; native.lock serializes configuration writes.
    let _mode = if switching_server {
        shared
    } else {
        drop(shared);
        exclusive_mode(&paths)?
    };
    let mut selected_loan = None;
    if let Some(catalog) = catalog.as_ref() {
        let _lock = native_lock(&root()?)?;
        super::remote::require_current_connection(&catalog.connection)?;
        let account = catalog
            .accounts
            .iter()
            .find(|a| a.alias == alias)
            .context("server account alias not found")?;
        sync_account(&catalog.connection, account)?;
        selected_loan = Some((
            account.loan.as_ref().map(|loan| loan.id.clone()),
            account.account_id.clone(),
        ));
    }
    if !path.try_exists()? {
        return Ok(false);
    }
    // A borrowed reference has no local profile namespace to collide with.
    if !AccountRef::parse(alias)?.is_borrowed() {
        let local = store::profile_dir(&config::default_paths()?, alias)?;
        if local.try_exists()? && !local.join(".central-transfer.json").try_exists()? {
            bail!("remote alias conflicts with a local profile; rename one before selection");
        }
    }
    let _lock = native_lock(&root()?)?;
    let mut connection = read_connection(&path)?;
    drop(_lock);
    let read_account_id = connection.account_id.clone();
    let read_loan_id = connection.loan_id.clone();
    // Selecting a borrowed account pins it to the current grant and its
    // account. Both are saved only with a successful activation.
    if let Some((loan_id, account_id)) = selected_loan
        && connection.loan_id != loan_id
    {
        connection.loan_id = loan_id;
        connection.account_id = account_id;
        connection.revision = String::new();
    }
    let token = fetch(&connection, false)?;
    let usage_based =
        enforce_activation_billing_policy(alias, &token, explicit, allow_billing, redeem_reset)?;
    let approve_billing = usage_based && !redeem_reset;
    let paths = config::default_paths()?;
    // Listener proof performs network I/O. Do it before native/store locks;
    // central_provider rechecks this exact route state under its relay lock.
    let route_proof = crate::relay::preflight_route(&paths)?;
    let _lock = native_lock(&root()?)?;
    if let Some(catalog) = catalog.as_ref() {
        super::remote::require_current_connection(&catalog.connection)?;
    }
    // Migration takes store then native. Never wait for the store while holding native.
    let _store =
        store::try_lock(&paths)?.context("local account store is busy; retry selection")?;
    app_auth::refuse_app_auth(&paths, "codexctl use")?;
    super::remote::require_local_handoff(
        &paths,
        &serde_json::json!({"tokens":{"access_token":token.access_token,"account_id":token.chatgpt_account_id}}),
    )?;
    let home = codex_home()?;
    if !restart_daemon && crate::daemon::running_pid(&home).is_some() {
        bail!(
            "Codex daemon is running; use --restart-daemon to apply the switch and resume its sessions, or finish its sessions and run codex app-server daemon stop before remote activation"
        );
    }
    if !home.try_exists()? {
        store::ensure_private_dir(&home)?;
    }
    let marker = root()?.join(".native-active.json");
    let pointer = active_pointer_path()?;
    let previous_pointer = read_optional_file(&pointer)?;
    let (doc, activation) =
        prepare_provider_document(&paths, &home, &marker, switching_server, &route_proof)?;
    let latest = read_connection(&path)?;
    if latest.server != connection.server
        || latest.account_id != read_account_id
        || latest.loan_id != read_loan_id
        || latest.device_token_file != connection.device_token_file
    {
        bail!("remote connection changed during activation");
    }
    let previous_connection = serde_json::to_vec(&latest)?;
    // Keep the grant and account this activation fetched with; the save below
    // commits them.
    let selected_loan = connection.loan_id.take();
    let selected_account_id = std::mem::take(&mut connection.account_id);
    connection = latest;
    if connection.loan_id != selected_loan {
        connection.loan_id = selected_loan;
        connection.account_id = selected_account_id;
        connection.revision = String::new();
    }
    connection.allow_billing = approve_billing;
    connection.approved_billing_plan = approve_billing
        .then(|| token.chatgpt_plan_type.clone())
        .flatten();
    connection.approved_billing_class = approve_billing.then_some(token.billing_class).flatten();
    let destination = config_path(&home)?;
    let activation_bytes = serde_json::to_vec(&activation)?;
    let previous_config = read_optional_file(&destination)?;
    let desired_config = doc.to_string().into_bytes();
    let previous_marker = read_optional_file(&marker)?;
    // All local refusal checks have passed. Hold both mutation locks through the
    // spend and activation so another local command cannot invalidate the checks.
    if redeem_reset {
        redeem_reset_and_confirm_included(alias, &connection)?;
    }
    let rollback = ActivationRollback {
        connection_path: &path,
        previous_connection: &previous_connection,
        config: &destination,
        previous_config: previous_config.as_deref(),
        attempted_config: &desired_config,
        marker: &marker,
        previous_marker: previous_marker.as_deref(),
        pointer: &pointer,
        previous_pointer: previous_pointer.as_deref(),
    };
    save_connection(&path, &connection).map_err(|error| rollback_or_context(error, rollback))?;
    store::atomic_write(&marker, &activation_bytes)
        .map_err(|error| rollback_or_context(error, rollback))?;
    write_config(&destination, &desired_config)
        .map_err(|error| rollback_or_context(error, rollback))?;
    write_pointer_with_rollback(
        &path,
        &connection,
        &pointer,
        format!("{alias}\n").as_bytes(),
        previous_pointer.as_deref(),
        if explicit {
            PointerCause::Use
        } else {
            PointerCause::UseAuto
        },
        store::atomic_write,
    )
    .map_err(|error| rollback_or_context(error, rollback))?;
    selection.commit(
        &connection.server,
        || connection.device_token_file.read_for(&connection.server),
        connection.approved_billing_class,
        explicit,
    );
    // Configuration, marker, connection, and pointer are committed together before
    // session repair. Keep that activation available so the operator can retry the
    // explicit repair command without exposing a half-installed provider.
    repair_sessions_if_active(SessionProviderAction::Rewrite).with_context(|| {
        format!("server account {alias} is active; session repair failed; resolve the reported cause and retry codexctl session-provider rewrite")
    })?;
    if usage_based {
        println!(
            "switched to remote account {alias}; {BILLING_SWITCH_NOTICE} Start codexctl codex (resume: codexctl codex resume <session-id>)"
        );
    } else {
        println!(
            "switched to remote account {alias}; running Codex sessions on this machine will move to it within 60 seconds. Start codexctl codex (resume: codexctl codex resume <session-id>)"
        );
    }
    Ok(true)
}

pub fn deactivate() -> Result<()> {
    let _lock = native_lock(&root()?)?;
    deactivate_locked()
}

pub(super) fn deactivate_locked() -> Result<()> {
    let marker = root()?.join(".native-active.json");
    if !marker.try_exists()? {
        let pointer = active_pointer_path()?;
        if pointer.try_exists()? {
            remove_active_pointer_audited(&pointer, PointerCause::Deactivate)?;
        }
        return Ok(());
    }
    let active: Activation = serde_json::from_slice(&vault::private_read(&marker)?)?;
    if crate::daemon::running_pid(&active.home).is_some() {
        bail!(
            "Codex daemon is running; finish its sessions and run codex app-server daemon stop before disconnecting"
        );
    }
    super::sessions::require_restored(&active.home)?;
    let mut doc = document(&active.home)?;
    if doc.get("model_provider").and_then(Item::as_str) == Some(PROVIDER) {
        match active.original_provider {
            Some(original) => doc["model_provider"] = value(original),
            None => {
                doc.remove("model_provider");
            }
        }
    }
    if let Some(providers) = doc.get_mut("model_providers").and_then(Item::as_table_mut) {
        providers.remove(PROVIDER);
        if providers.is_empty() {
            doc.remove("model_providers");
        }
    }
    let destination = config_path(&active.home)?;
    let previous_config = read_optional_file(&destination)?;
    let desired_config = doc.to_string().into_bytes();
    write_config(&destination, &desired_config)?;
    let pointer = active_pointer_path()?;
    if let Err(error) =
        remove_pointer_then_marker_audited(&pointer, &marker, PointerCause::Deactivate)
    {
        let rollback = restore_config(&destination, previous_config.as_deref(), &desired_config);
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(error.context(format!(
                "deactivation configuration rollback failed: {rollback_error:#}"
            ))),
        };
    }
    Ok(())
}

pub(super) fn sync_account(
    device: &super::remote::Connection,
    account: &super::managed::Account,
) -> Result<()> {
    device.token_file.file()?;
    if account.user_id != device.user_id {
        bail!("server user identity changed");
    }
    let path = connection_path(&account.alias)?;
    if account.loan.is_none()
        && !super::remote::local_alias_matches(
            device,
            account,
            &store::profile_dir(&config::default_paths()?, &account.alias)?,
        )?
    {
        bail!(
            "server alias {} conflicts with a local profile; migrate or rename it",
            account.alias
        );
    }
    let loan_id = account.loan.as_ref().map(|loan| loan.id.clone());
    if path.try_exists()? {
        let existing = read_connection(&path)?;
        // A new grant behind a borrowed name may serve another account.
        // Activation stages it and commits it with its rollback.
        if account.loan.is_some() && existing.loan_id != loan_id {
            return Ok(());
        }
        if existing.server != device.server
            || existing.account_id != account.account_id
            || existing.alias.as_deref() != Some(&account.alias)
            || existing.user_id.as_deref() != Some(&device.user_id)
            || existing.device_token_file != device.token_file
        {
            bail!("remote account identity changed");
        }
        // A changed grant is committed by activation, with its rollback.
        return Ok(());
    }
    save_connection(
        &path,
        &Connection {
            user_id: Some(device.user_id.clone()),
            alias: Some(account.alias.clone()),
            server: device.server.clone(),
            device_token_file: device.token_file.clone(),
            account_id: account.account_id.clone(),
            revision: String::new(),
            allow_billing: false,
            launch_pinned: false,
            approved_billing_plan: None,
            approved_billing_class: None,
            session_id: String::new(),
            loan_id,
        },
    )
}
/// Every connection file: owned ones in the root and borrowed ones under
/// `borrowed/<lender>/`.
pub(super) fn connection_files(root: &Path) -> Result<Vec<PathBuf>> {
    let visible_json = |path: &Path| {
        path.extension().is_some_and(|e| e == "json")
            && !path
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with('.'))
    };
    let mut files = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if visible_json(&path) {
            files.push(path);
        }
    }
    let borrowed = root.join("borrowed");
    if borrowed.try_exists()? {
        for lender in std::fs::read_dir(borrowed)? {
            let lender = lender?.path();
            if !lender.is_dir() {
                continue;
            }
            for entry in std::fs::read_dir(lender)? {
                let path = entry?.path();
                if visible_json(&path) {
                    files.push(path);
                }
            }
        }
    }
    Ok(files)
}
pub(super) fn remove_managed_connection(
    path: &Path,
    device: &super::remote::Connection,
) -> Result<()> {
    let connection = read_connection(path)?;
    if connection.server == device.server && connection.device_token_file == device.token_file {
        std::fs::remove_file(path)?;
    }
    Ok(())
}
pub(crate) fn active_alias() -> Result<Option<String>> {
    let home = codex_home()?;
    let doc = document(&home)?;
    if doc.get("model_provider").and_then(Item::as_str) != Some(PROVIDER) {
        return Ok(None);
    }
    let args = doc
        .get("model_providers")
        .and_then(|p| p.get(PROVIDER))
        .and_then(|p| p.get("auth"))
        .and_then(|a| a.get("args"))
        .and_then(Item::as_array)
        .context("invalid central provider command")?;
    if args.iter().any(|arg| arg.as_str() == Some("--active")) {
        return Ok(Some(read_active_alias()?));
    }
    let path = args
        .iter()
        .position(|arg| arg.as_str() == Some("--connection"))
        .and_then(|i| args.get(i + 1))
        .and_then(toml_edit::Value::as_str)
        .context("invalid central provider command")?;
    Ok(std::path::Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_owned))
}

/// Session repair has explicit actions, so a dry run can never imply a write.
#[derive(Clone, Copy, clap::Subcommand)]
pub(crate) enum SessionProviderAction {
    /// List old sessions and open-file skips without changing rollouts or backups.
    DryRun,
    /// Rewrite old providers after saving private original metadata lines.
    Rewrite,
    /// Restore original metadata lines from private backups.
    Restore,
}

pub(crate) fn session_provider(action: SessionProviderAction) -> Result<()> {
    let paths = config::default_paths()?;
    let _mode = vault::mode_lock(
        &paths.codexctl_dir().join("central"),
        vault::LockMode::Shared,
    )?;
    let _lock = native_lock(&root()?)?;
    if !repair_sessions_if_active(action)? {
        bail!("session provider repair requires an active server account in this CODEX_HOME");
    }
    Ok(())
}

// Caller holds native.lock and a mode lease. Migration already owns both locks.
pub(super) fn repair_sessions_if_active(action: SessionProviderAction) -> Result<bool> {
    let home = std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or(codex_home()?);
    let marker = root()?.join(".native-active.json");
    if !marker.try_exists()?
        || document(&home)?
            .get("model_provider")
            .and_then(Item::as_str)
            != Some(PROVIDER)
    {
        return Ok(false);
    }
    let active: Activation = serde_json::from_slice(&vault::private_read(&marker)?)?;
    if std::fs::canonicalize(&active.home)? != std::fs::canonicalize(&home)? {
        bail!("remote provider is active in another Codex home");
    }
    super::sessions::run(&home, action)?;
    Ok(true)
}

fn statusline_identity(
    path: &Path,
    connection: &Connection,
) -> Result<crate::statusline::Selection> {
    // The file stem of a borrowed connection drops the lender, so prefer the
    // recorded alias; older connections have only the file name.
    let alias = match connection.alias.as_ref() {
        Some(alias) => alias.clone(),
        None => path
            .file_stem()
            .and_then(|v| v.to_str())
            .context("invalid connection path")?
            .to_owned(),
    };
    Ok(crate::statusline::Selection {
        alias,
        source: crate::statusline::Source::Server {
            server: connection.server.clone(),
            user_id: connection.user_id.clone(),
            account_id: connection.account_id.clone(),
        },
    })
}

pub(crate) fn statusline_selection(
    paths: &config::Paths,
) -> Result<Option<crate::statusline::Selection>> {
    let doc = document(&paths.codex_home())?;
    if doc.get("model_provider").and_then(Item::as_str) != Some(PROVIDER) {
        return Ok(None);
    }
    let args = doc
        .get("model_providers")
        .and_then(|p| p.get(PROVIDER))
        .and_then(|p| p.get("auth"))
        .and_then(|p| p.get("args"))
        .and_then(Item::as_array)
        .context("invalid central provider command")?;
    let path = if args.iter().any(|arg| arg.as_str() == Some("--active")) {
        connection_path(&read_active_alias()?)?
    } else {
        let path = args
            .iter()
            .position(|arg| arg.as_str() == Some("--connection"))
            .and_then(|i| args.get(i + 1))
            .and_then(toml_edit::Value::as_str)
            .context("invalid central provider command")?;
        PathBuf::from(path)
    };
    statusline_identity(&path, &read_connection(&path)?).map(Some)
}

#[cfg(test)]
mod tests {
    use super::super::owner::TokenResponse;
    use super::{
        ACTIVE_HISTORY, ACTIVE_HISTORY_LIMIT, ACTIVE_HISTORY_ROTATED, ActivationRollback,
        ActiveHistoryEntry, BILLING_SWITCH_NOTICE, Connection, PointerCause, append_active_history,
        billing_switch_prompt, connection_lock_directory, finish_token, is_billing_approved,
        remove_active_pointer_audited, remove_active_pointer_with,
        remove_pointer_then_marker_audited, remove_pointer_then_marker_with, render_parent_cmd,
        restore_active_pointer, rollback_or_context, save_connection, statusline_identity,
        validate_token_account, write_pointer_after_connection, write_pointer_with_rollback,
    };
    use crate::api;
    use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn billing_confirmation_warns_about_all_running_sessions() {
        let prompt = billing_switch_prompt();
        assert!(prompt.contains("ALL running Codex sessions on this machine"));
        assert!(prompt.contains("move to this account within 60 seconds"));
        assert!(prompt.contains("may bill credits"));
        assert!(prompt.ends_with("Switch?"));
        assert!(prompt.contains(BILLING_SWITCH_NOTICE));
    }

    #[test]
    fn token_workspace_mismatch_is_refused_before_printing() {
        let payload = URL_SAFE_NO_PAD.encode(
            serde_json::to_vec(&serde_json::json!({
                "https://api.openai.com/auth": {"chatgpt_account_id": "workspace-b"}
            }))
            .unwrap(),
        );
        let token = format!("header.{payload}.signature");
        let error = validate_token_account(&token, "workspace-a").unwrap_err();
        assert!(error.to_string().contains("workspace does not match"));
    }

    fn changed_billing_token() -> TokenResponse {
        TokenResponse {
            user_id: None,
            access_token: "token".into(),
            chatgpt_account_id: "account".into(),
            chatgpt_plan_type: Some("team_usage_based".into()),
            revision: "new-revision".into(),
            billing_class: Some(api::BillingClass::UsageBased),
            native_routing_supported: true,
            statusline_usage: None,
            label: None,
        }
    }

    #[test]
    fn pinned_launch_keeps_billing_approval_when_refresh_metadata_changes() {
        let connection = Connection {
            user_id: None,
            alias: Some("lane".into()),
            server: "https://server.invalid".into(),
            device_token_file: "device.token".into(),
            account_id: "account".into(),
            revision: "revision".into(),
            allow_billing: true,
            launch_pinned: true,
            approved_billing_plan: Some("pro".into()),
            approved_billing_class: Some(api::BillingClass::Unknown),
            session_id: String::new(),
            loan_id: None,
        };
        assert!(is_billing_approved(&connection, &changed_billing_token()));
    }

    #[test]
    fn borrowed_connections_share_the_activation_lock() {
        let root = std::path::Path::new("/home/central");
        assert_eq!(
            connection_lock_directory(&root.join("borrowed/alice/main.json"), root).unwrap(),
            root
        );
        assert_eq!(
            connection_lock_directory(&root.join("main.json"), root).unwrap(),
            root
        );
        assert_eq!(
            connection_lock_directory(&root.join("lanes/launch-x/connection.json"), root).unwrap(),
            root.join("lanes/launch-x")
        );
    }

    #[test]
    fn a_token_fetched_under_an_earlier_grant_is_not_published() {
        use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("main.json");
        let pinned = |loan: &str| Connection {
            user_id: Some("borrower".into()),
            alias: Some("alice/main".into()),
            server: "https://server.invalid".into(),
            device_token_file: "device.token".into(),
            account_id: "shared-workspace".into(),
            revision: "revision".into(),
            allow_billing: false,
            launch_pinned: false,
            approved_billing_plan: None,
            approved_billing_class: None,
            session_id: String::new(),
            loan_id: Some(loan.into()),
        };
        // A reselection committed the second grant while the first was in flight.
        save_connection(&path, &pinned("second")).unwrap();
        let claims = serde_json::json!({"https://api.openai.com/auth":{"chatgpt_account_id":"shared-workspace"}});
        let token = TokenResponse {
            user_id: None,
            access_token: format!(
                "h.{}.",
                URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
            ),
            chatgpt_account_id: "shared-workspace".into(),
            chatgpt_plan_type: Some("pro".into()),
            revision: "new-revision".into(),
            billing_class: Some(api::BillingClass::RateLimited),
            native_routing_supported: true,
            statusline_usage: None,
            label: None,
        };
        let error = finish_token(&path, &pinned("first"), token, None).unwrap_err();
        assert!(error.to_string().contains("changed"), "{error:#}");
    }

    #[test]
    fn statusline_identity_keeps_the_borrowed_reference() {
        let connection = Connection {
            user_id: Some("borrower".into()),
            alias: Some("alice/main".into()),
            server: "https://server.invalid".into(),
            device_token_file: "device.token".into(),
            account_id: "account".into(),
            revision: "revision".into(),
            allow_billing: false,
            launch_pinned: false,
            approved_billing_plan: None,
            approved_billing_class: None,
            session_id: String::new(),
            loan_id: None,
        };
        let path = std::path::Path::new("/central/borrowed/alice/main.json");
        assert_eq!(
            statusline_identity(path, &connection).unwrap().alias,
            "alice/main"
        );
        let legacy = Connection {
            alias: None,
            ..connection
        };
        assert_eq!(statusline_identity(path, &legacy).unwrap().alias, "main");
    }

    #[test]
    fn active_refresh_still_requires_matching_billing_approval() {
        let connection = Connection {
            user_id: None,
            alias: Some("remote".into()),
            server: "https://server.invalid".into(),
            device_token_file: "device.token".into(),
            account_id: "account".into(),
            revision: "revision".into(),
            allow_billing: true,
            launch_pinned: false,
            approved_billing_plan: Some("pro".into()),
            approved_billing_class: Some(api::BillingClass::Unknown),
            session_id: String::new(),
            loan_id: None,
        };
        assert!(!is_billing_approved(&connection, &changed_billing_token()));
    }

    #[test]
    fn pointer_fsync_failure_rolls_back_after_persist() {
        let root = tempfile::tempdir().unwrap();
        let connection_path = root.path().join("remote.json");
        let pointer = root.path().join(".active-account");
        let connection = Connection {
            user_id: Some("user".into()),
            alias: Some("remote".into()),
            server: "https://server.invalid".into(),
            device_token_file: root.path().join("device.token").into(),
            account_id: "account".into(),
            revision: "revision".into(),
            allow_billing: true,
            launch_pinned: false,
            approved_billing_plan: Some("usage_based".into()),
            approved_billing_class: Some(api::BillingClass::Unknown),
            session_id: String::new(),
            loan_id: None,
        };
        save_connection(&connection_path, &connection).unwrap();
        fs::write(&pointer, b"old\n").unwrap();

        let error = write_pointer_with_rollback(
            &connection_path,
            &connection,
            &pointer,
            b"new\n",
            Some(b"old\n"),
            PointerCause::Use,
            |path, bytes| {
                fs::write(path, bytes)?;
                anyhow::bail!("synthetic late pointer fsync failure")
            },
        )
        .unwrap_err();

        assert!(error.to_string().contains("late pointer fsync"));
        assert_eq!(fs::read(pointer).unwrap(), b"old\n");
    }

    #[test]
    fn unchanged_pointer_does_not_append_history() {
        let root = tempfile::tempdir().unwrap();
        let connection_path = root.path().join("remote.json");
        let pointer = root.path().join(".active-account");
        let connection = test_connection(root.path());
        save_connection(&connection_path, &connection).unwrap();
        fs::write(&pointer, b"remote\n").unwrap();

        write_pointer_with_rollback(
            &connection_path,
            &connection,
            &pointer,
            b"remote\n",
            Some(b"remote\n"),
            PointerCause::Use,
            |path, bytes| {
                fs::write(path, bytes)?;
                Ok(())
            },
        )
        .unwrap();

        assert!(!root.path().join(ACTIVE_HISTORY).exists());
    }

    #[test]
    fn pointer_transitions_record_use_auto_and_rollback() {
        let root = tempfile::tempdir().unwrap();
        let connection_path = root.path().join("remote.json");
        let pointer = root.path().join(".active-account");
        let connection = test_connection(root.path());
        save_connection(&connection_path, &connection).unwrap();
        fs::write(&pointer, b"old\n").unwrap();

        write_pointer_with_rollback(
            &connection_path,
            &connection,
            &pointer,
            b"new\n",
            Some(b"old\n"),
            PointerCause::UseAuto,
            |path, bytes| {
                fs::write(path, bytes)?;
                Ok(())
            },
        )
        .unwrap();
        restore_active_pointer(&pointer, Some(b"old\n")).unwrap();

        let causes = fs::read_to_string(root.path().join(ACTIVE_HISTORY))
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<ActiveHistoryEntry>(line)
                    .unwrap()
                    .cause
            })
            .collect::<Vec<_>>();
        assert_eq!(causes, ["use-auto", "rollback"]);
    }

    #[test]
    fn history_records_all_pointer_causes_and_private_permissions() {
        let root = tempfile::tempdir().unwrap();
        let causes = [
            PointerCause::Use,
            PointerCause::UseAuto,
            PointerCause::Recovery,
            PointerCause::Rollback,
            PointerCause::Deactivate,
        ];
        for cause in causes {
            append_active_history(root.path(), Some("from".into()), None, cause).unwrap();
        }
        let path = root.path().join(ACTIVE_HISTORY);
        let entries = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<ActiveHistoryEntry>(line).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), causes.len());
        assert_eq!(entries[0].cause, "use");
        assert_eq!(entries[1].cause, "use-auto");
        assert_eq!(entries[2].cause, "recovery");
        assert_eq!(entries[3].cause, "rollback");
        assert_eq!(entries[4].cause, "deactivate");
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn history_rotates_at_one_mib_and_keeps_one_backup() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join(ACTIVE_HISTORY);
        fs::write(&path, vec![b'x'; ACTIVE_HISTORY_LIMIT as usize]).unwrap();
        append_active_history(root.path(), None, Some("new".into()), PointerCause::Use).unwrap();
        assert!(root.path().join(ACTIVE_HISTORY_ROTATED).exists());
        assert!(fs::metadata(&path).unwrap().len() < ACTIVE_HISTORY_LIMIT);
        append_active_history(root.path(), None, Some("newer".into()), PointerCause::Use).unwrap();
        assert!(root.path().join(ACTIVE_HISTORY_ROTATED).exists());
        #[cfg(unix)]
        assert_eq!(
            fs::metadata(root.path().join(ACTIVE_HISTORY_ROTATED))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn deactivation_audit_records_pointer_removal() {
        let root = tempfile::tempdir().unwrap();
        let pointer = root.path().join(".active-account");
        fs::write(&pointer, b"remote\n").unwrap();
        remove_active_pointer_audited(&pointer, PointerCause::Deactivate).unwrap();
        let line = fs::read_to_string(root.path().join(ACTIVE_HISTORY)).unwrap();
        let entry: ActiveHistoryEntry = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(entry.from_alias.as_deref(), Some("remote"));
        assert_eq!(entry.to_alias, None);
        assert_eq!(entry.cause, "deactivate");
    }

    #[test]
    fn deactivation_restores_pointer_when_history_append_fails() {
        let root = tempfile::tempdir().unwrap();
        let pointer = root.path().join(".active-account");
        fs::write(&pointer, b"remote\n").unwrap();
        fs::create_dir(root.path().join(ACTIVE_HISTORY)).unwrap();

        let error = remove_active_pointer_audited(&pointer, PointerCause::Deactivate).unwrap_err();

        assert!(
            error.to_string().contains("Is a directory") || error.to_string().contains("directory")
        );
        assert_eq!(fs::read(pointer).unwrap(), b"remote\n");
    }

    #[test]
    fn parent_command_redacts_secrets_and_caps_length() {
        let args = vec![
            "codexctl".to_owned(),
            "use".to_owned(),
            "--token".to_owned(),
            "access-secret".to_owned(),
            "--authorization".to_owned(),
            "Bearer".to_owned(),
            "authorization-secret".to_owned(),
            "--api-key=another-secret".to_owned(),
            "--token=attached-secret".to_owned(),
            "x".repeat(300),
        ];
        let rendered = render_parent_cmd(&args);
        assert_eq!(rendered, "codexctl");
        assert!(!rendered.contains("access-secret"));
        assert!(!rendered.contains("authorization-secret"));
        assert!(!rendered.contains("another-secret"));
        assert!(!rendered.contains("attached-secret"));
        assert!(rendered.chars().count() <= 200);
    }

    #[test]
    fn parent_command_splits_shell_scripts_before_redacting() {
        let args = vec![
            "bash".to_owned(),
            "-lc".to_owned(),
            "curl -H 'Authorization: Bearer script-secret' --token script-token && codexctl use"
                .to_owned(),
        ];
        let rendered = render_parent_cmd(&args);
        assert_eq!(rendered, "bash");
        assert!(!rendered.contains("script-secret"));
        assert!(!rendered.contains("script-token"));
    }

    #[test]
    fn deactivation_restores_pointer_when_marker_removal_fails() {
        let root = tempfile::tempdir().unwrap();
        let pointer = root.path().join(".active-account");
        let marker = root.path().join(".native-active.json");
        fs::write(&pointer, b"remote\n").unwrap();
        fs::create_dir(&marker).unwrap();

        let error = remove_pointer_then_marker_audited(&pointer, &marker, PointerCause::Deactivate)
            .unwrap_err();

        assert!(error.to_string().contains("prepared remote activation"));
        assert_eq!(fs::read(pointer).unwrap(), b"remote\n");
        assert!(marker.is_dir());
    }

    fn test_connection(root: &std::path::Path) -> Connection {
        Connection {
            user_id: Some("user".into()),
            alias: Some("remote".into()),
            server: "https://server.invalid".into(),
            device_token_file: root.join("device.token").into(),
            account_id: "account".into(),
            revision: "revision".into(),
            allow_billing: true,
            launch_pinned: false,
            approved_billing_plan: Some("usage_based".into()),
            approved_billing_class: Some(api::BillingClass::Unknown),
            session_id: String::new(),
            loan_id: None,
        }
    }

    #[test]
    fn rollback_attempts_marker_and_connection_when_config_restore_fails() {
        let root = tempfile::tempdir().unwrap();
        let connection = root.path().join("remote.json");
        let config = root.path().join("config.toml");
        let marker = root.path().join(".native-active.json");
        let pointer = root.path().join(".active-account");
        fs::create_dir(&config).unwrap();
        fs::write(&connection, b"new-connection").unwrap();
        fs::write(&marker, b"new-marker").unwrap();
        fs::write(&pointer, b"new-pointer\n").unwrap();

        let error = rollback_or_context(
            anyhow::anyhow!("original write error"),
            ActivationRollback {
                connection_path: &connection,
                previous_connection: b"old-connection",
                config: &config,
                previous_config: Some(b"old-config"),
                attempted_config: b"new-config",
                marker: &marker,
                previous_marker: Some(b"old-marker"),
                pointer: &pointer,
                previous_pointer: Some(b"old-pointer\n"),
            },
        );

        let rendered = format!("{error:#}");
        assert!(rendered.contains("original write error"));
        assert!(rendered.contains("Codex configuration"));
        assert_eq!(fs::read(connection).unwrap(), b"old-connection");
        assert_eq!(fs::read(marker).unwrap(), b"old-marker");
        assert_eq!(fs::read(pointer).unwrap(), b"old-pointer\n");
    }

    #[test]
    fn rollback_preserves_a_config_edit_outside_this_activation() {
        let root = tempfile::tempdir().unwrap();
        let connection = root.path().join("remote.json");
        let config = root.path().join("config.toml");
        let marker = root.path().join(".native-active.json");
        let pointer = root.path().join(".active-account");
        fs::write(&connection, b"new-connection").unwrap();
        fs::write(&config, b"operator-edit").unwrap();
        fs::write(&marker, b"new-marker").unwrap();
        fs::write(&pointer, b"new-pointer\n").unwrap();

        let error = rollback_or_context(
            anyhow::anyhow!("original write error"),
            ActivationRollback {
                connection_path: &connection,
                previous_connection: b"old-connection",
                config: &config,
                previous_config: Some(b"old-config"),
                attempted_config: b"new-config",
                marker: &marker,
                previous_marker: Some(b"old-marker"),
                pointer: &pointer,
                previous_pointer: Some(b"old-pointer\n"),
            },
        );

        let rendered = format!("{error:#}");
        assert!(rendered.contains("original write error"));
        assert!(rendered.contains("configuration changed"));
        assert_eq!(fs::read(config).unwrap(), b"operator-edit");
        assert_eq!(fs::read(connection).unwrap(), b"old-connection");
        assert_eq!(fs::read(marker).unwrap(), b"old-marker");
        assert_eq!(fs::read(pointer).unwrap(), b"old-pointer\n");
    }

    #[test]
    fn pointer_moves_only_after_saved_billing_approval() {
        let root = tempfile::tempdir().unwrap();
        let connection_path = root.path().join("remote.json");
        let pointer = root.path().join(".active-account");
        let connection = Connection {
            user_id: Some("user".into()),
            alias: Some("remote".into()),
            server: "https://server.invalid".into(),
            device_token_file: root.path().join("device.token").into(),
            account_id: "account".into(),
            revision: "revision".into(),
            allow_billing: true,
            launch_pinned: false,
            approved_billing_plan: Some("usage_based".into()),
            approved_billing_class: Some(api::BillingClass::Unknown),
            session_id: String::new(),
            loan_id: None,
        };
        save_connection(&connection_path, &connection).unwrap();
        fs::write(&pointer, b"old\n").unwrap();

        write_pointer_after_connection(
            &connection_path,
            &connection,
            &pointer,
            b"new\n",
            |path, bytes| {
                let saved = super::read_connection(&connection_path)?;
                assert!(saved.allow_billing);
                assert_eq!(fs::read(path)?, b"old\n");
                fs::write(path, bytes)?;
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(fs::read(pointer).unwrap(), b"new\n");
    }

    #[test]
    fn active_pointer_unlink_failure_is_reported() {
        let pointer = std::path::Path::new("/tmp/.active-account");
        let error = remove_active_pointer_with(pointer, |_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "synthetic unlink failure",
            ))
        })
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to remove active account pointer")
        );
        assert!(format!("{error:#}").contains("synthetic unlink failure"));
    }

    #[test]
    fn active_pointer_unlink_failure_leaves_marker_for_retry() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join(".native-active.json");
        let pointer = root.path().join(".active-account");
        fs::write(&marker, b"marker").unwrap();
        fs::write(&pointer, b"account\n").unwrap();

        let error = remove_pointer_then_marker_with(
            &pointer,
            &marker,
            |_| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "synthetic unlink failure",
                ))
            },
            |path| fs::remove_file(path),
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("failed to remove active account pointer")
        );
        assert!(marker.exists());
        assert!(pointer.exists());

        remove_pointer_then_marker_with(
            &pointer,
            &marker,
            |path| fs::remove_file(path),
            |path| fs::remove_file(path),
        )
        .unwrap();
        assert!(!marker.exists());
        assert!(!pointer.exists());
    }
}
