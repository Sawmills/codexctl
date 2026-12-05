//! Codex `config.toml` provider editing, activation marker state, and
//! transactional pointer/configuration rollback.

use super::{
    Connection, PROVIDER,
    history::{
        PointerCause, alias_from_pointer_bytes, append_active_history,
        remove_active_pointer_audited,
    },
    read_connection,
};
use crate::central::vault;
use crate::config::write_codex_config as write_config;
use crate::{config, store};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use toml_edit::{DocumentMut, Item, Table, value};

#[derive(Serialize, Deserialize)]
pub(super) struct Activation {
    pub(super) home: PathBuf,
    pub(super) original_provider: Option<String>,
}

pub(super) fn document(home: &Path) -> Result<DocumentMut> {
    match std::fs::read_to_string(home.join("config.toml")) {
        Ok(text) => Ok(text.parse()?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DocumentMut::new()),
        Err(e) => Err(e.into()),
    }
}

pub(super) fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn restore_optional_file(path: &Path, previous: Option<&[u8]>) -> Result<()> {
    match previous {
        Some(bytes) => store::atomic_write(path, bytes),
        None => match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error.into()),
        },
    }
}

pub(super) fn restore_config(path: &Path, previous: Option<&[u8]>, attempted: &[u8]) -> Result<()> {
    let current = read_optional_file(path)?;
    if current.as_deref() == previous {
        return Ok(());
    }
    if current.as_deref() != Some(attempted) {
        bail!("Codex configuration changed during activation; preserving the newer file");
    }
    match previous {
        Some(bytes) => write_config(path, bytes),
        None => restore_optional_file(path, None),
    }
}

pub(super) fn restore_active_pointer(
    pointer: &Path,
    previous_pointer: Option<&[u8]>,
) -> Result<()> {
    let current = read_optional_file(pointer)?;
    if current.as_deref() == previous_pointer {
        return Ok(());
    }
    match previous_pointer {
        Some(bytes) => {
            store::atomic_write(pointer, bytes)?;
            append_active_history(
                pointer.parent().context("active pointer has no parent")?,
                alias_from_pointer_bytes(current.as_deref()),
                alias_from_pointer_bytes(Some(bytes)),
                PointerCause::Rollback,
            )
        }
        None => {
            remove_active_pointer_with(pointer, |path| std::fs::remove_file(path))?;
            append_active_history(
                pointer.parent().context("active pointer has no parent")?,
                alias_from_pointer_bytes(current.as_deref()),
                None,
                PointerCause::Rollback,
            )
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ActivationRollback<'a> {
    pub(super) connection_path: &'a Path,
    pub(super) previous_connection: &'a [u8],
    pub(super) config: &'a Path,
    pub(super) previous_config: Option<&'a [u8]>,
    pub(super) attempted_config: &'a [u8],
    pub(super) marker: &'a Path,
    pub(super) previous_marker: Option<&'a [u8]>,
    pub(super) pointer: &'a Path,
    pub(super) previous_pointer: Option<&'a [u8]>,
}

pub(super) fn rollback_activation(state: ActivationRollback<'_>) -> Result<()> {
    let mut failures = Vec::new();
    if let Err(error) = restore_active_pointer(state.pointer, state.previous_pointer) {
        failures.push(format!("active account pointer: {error:#}"));
    }
    if let Err(error) = restore_config(state.config, state.previous_config, state.attempted_config)
    {
        failures.push(format!("Codex configuration: {error:#}"));
    }
    if let Err(error) = restore_optional_file(state.marker, state.previous_marker) {
        failures.push(format!("remote activation marker: {error:#}"));
    }
    if let Err(error) = store::atomic_write(state.connection_path, state.previous_connection) {
        failures.push(format!("saved remote connection: {error:#}"));
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!("activation rollback failed: {}", failures.join("; "))
    }
}

pub(super) fn rollback_or_context(
    error: anyhow::Error,
    state: ActivationRollback<'_>,
) -> anyhow::Error {
    match rollback_activation(state) {
        Ok(()) => error,
        Err(rollback_error) => {
            error.context(format!("activation rollback failed: {rollback_error:#}"))
        }
    }
}

pub(super) fn write_pointer_after_connection(
    connection_path: &Path,
    expected_connection: &Connection,
    pointer: &Path,
    pointer_bytes: &[u8],
    write_pointer: impl FnOnce(&Path, &[u8]) -> Result<()>,
) -> Result<()> {
    let saved = read_connection(connection_path)?;
    if saved != *expected_connection {
        bail!("activation approval was not saved before moving the active account pointer");
    }
    write_pointer(pointer, pointer_bytes)
}

pub(super) fn write_pointer_with_rollback(
    connection_path: &Path,
    expected_connection: &Connection,
    pointer: &Path,
    pointer_bytes: &[u8],
    previous_pointer: Option<&[u8]>,
    cause: PointerCause,
    write_pointer: impl FnOnce(&Path, &[u8]) -> Result<()>,
) -> Result<()> {
    if previous_pointer == Some(pointer_bytes) {
        let saved = read_connection(connection_path)?;
        if saved != *expected_connection {
            bail!("activation approval was not saved before moving the active account pointer");
        }
        return Ok(());
    }
    if let Err(error) = write_pointer_after_connection(
        connection_path,
        expected_connection,
        pointer,
        pointer_bytes,
        write_pointer,
    ) {
        return match restore_active_pointer(pointer, previous_pointer) {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(error.context(format!(
                "active account pointer rollback failed: {rollback_error:#}"
            ))),
        };
    }
    if let Err(error) = append_active_history(
        pointer.parent().context("active pointer has no parent")?,
        alias_from_pointer_bytes(previous_pointer),
        alias_from_pointer_bytes(Some(pointer_bytes)),
        cause,
    ) {
        let rollback = restore_active_pointer(pointer, previous_pointer);
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(error.context(format!(
                "active account pointer rollback failed: {rollback_error:#}"
            ))),
        };
    }
    Ok(())
}

pub(super) fn remove_active_pointer_with(
    pointer: &Path,
    remove: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<()> {
    match remove(pointer) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "failed to remove active account pointer {}",
                pointer.display()
            )
        }),
    }
}

#[cfg(test)]
pub(super) fn remove_pointer_then_marker_with(
    pointer: &Path,
    marker: &Path,
    remove_pointer: impl FnOnce(&Path) -> std::io::Result<()>,
    remove_marker: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<()> {
    remove_active_pointer_with(pointer, remove_pointer)?;
    remove_marker(marker).context("failed to remove prepared remote activation")?;
    Ok(())
}

pub(super) fn remove_pointer_then_marker_audited(
    pointer: &Path,
    marker: &Path,
    cause: PointerCause,
) -> Result<()> {
    let previous = read_optional_file(pointer)?;
    remove_active_pointer_audited(pointer, cause)?;
    if let Err(error) =
        std::fs::remove_file(marker).context("failed to remove prepared remote activation")
    {
        let rollback = restore_active_pointer(pointer, previous.as_deref());
        return match rollback {
            Ok(()) => Err(error),
            Err(rollback_error) => Err(error.context(format!(
                "deactivation pointer rollback failed: {rollback_error:#}"
            ))),
        };
    }
    Ok(())
}

/// Build the updated `config.toml` document and activation marker for remote mode.
pub(super) fn prepare_provider_document(
    paths: &config::Paths,
    home: &Path,
    marker: &Path,
    switching_server: bool,
    route_proof: &crate::relay::RouteProof,
) -> Result<(DocumentMut, Activation)> {
    let mut doc = document(home)?;
    if let Some(selected_profile) = doc.get("profile").and_then(Item::as_str)
        && doc
            .get("profiles")
            .and_then(|profiles| profiles.get(selected_profile))
            .and_then(|profile| profile.get("model_provider"))
            .is_some()
    {
        bail!(
            "selected Codex profile overrides model_provider; remove that override before remote activation"
        );
    }
    // Disconnect or local selection can restore the provider during token fetch.
    // A shared lease must never turn that into a fresh activation from local mode.
    if switching_server && !marker.try_exists()? {
        bail!("remote provider was disconnected during selection; retry codexctl use");
    }
    let activation = if marker.try_exists()? {
        let active: Activation = serde_json::from_slice(&vault::private_read(marker)?)?;
        if active.home != home {
            bail!("remote provider is active in another Codex home");
        }
        if doc.get("model_provider").and_then(Item::as_str) != Some(PROVIDER) {
            bail!("Codex provider changed since remote activation; reconcile configuration first");
        }
        active
    } else {
        if doc
            .get("model_providers")
            .and_then(|t| t.get(PROVIDER))
            .is_some()
        {
            bail!("reserved central provider already exists");
        }
        Activation {
            home: home.to_path_buf(),
            original_provider: doc
                .get("model_provider")
                .map(|i| i.as_str().context("model_provider must be a string"))
                .transpose()?
                .map(str::to_owned),
        }
    };
    let helper = std::env::current_exe()?;
    let existing_provider = doc
        .get("model_providers")
        .and_then(|providers| providers.get(PROVIDER))
        .cloned();
    let mut provider = Table::new();
    let route = crate::relay::central_provider(paths, None, None, route_proof)?;
    let stream_retries = existing_provider
        .as_ref()
        .and_then(|item| item.get("stream_max_retries"))
        .and_then(Item::as_integer)
        .unwrap_or(12);
    provider["name"] = value("Central Codex");
    provider["base_url"] = value(route.url);
    provider["http_headers"] = value(route.headers);
    provider["wire_api"] = value("responses");
    provider["requires_openai_auth"] = value(false);
    provider["auth"]["command"] = value(helper.to_str().context("helper path must be UTF-8")?);
    let mut args = toml_edit::Array::new();
    args.push("central-token");
    args.push("--active");
    provider["auth"]["args"] = value(args);
    // Codex checks cached helper-token age before requests. This bounds normal
    // reuse to one minute; it does not cancel in-flight work or revoke tokens.
    provider["auth"]["refresh_interval_ms"] = value(60_000);
    provider["auth"]["timeout_ms"] = value(210_000);
    // These limits cover 5xx responses, dropped streams and network errors.
    // Codex does not retry an HTTP 429 or a "model at capacity" stop unless
    // the server sends retry advice; `codexctl relay` adds that advice.
    // Preserve stream limits: Codex also uses them for unrelated failures
    // whose client backoff is unbounded.
    provider["request_max_retries"] = existing_provider
        .as_ref()
        .and_then(|item| item.get("request_max_retries"))
        .cloned()
        .unwrap_or_else(|| value(12));
    provider["stream_max_retries"] = value(stream_retries);
    if let Some(inline) = doc.get("model_providers").and_then(Item::as_inline_table) {
        doc["model_providers"] = Item::Table(inline.clone().into_table());
    } else if doc.get("model_providers").is_none() {
        doc["model_providers"] = Item::Table(Table::new());
    } else if !doc["model_providers"].is_table() {
        bail!("model_providers must be a table");
    }
    doc["model_provider"] = value(PROVIDER);
    doc["model_providers"][PROVIDER] = Item::Table(provider);
    Ok((doc, activation))
}
