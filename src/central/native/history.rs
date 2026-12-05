//! Active-account pointer audit log (`active-history.jsonl`), rotation, and
//! secret-safe parent command attribution.

use super::{
    config_file::{read_optional_file, remove_active_pointer_with},
    native_lock, root,
};
use crate::central::loans::AccountRef;
use crate::store;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
};

pub(super) const ACTIVE_HISTORY: &str = "active-history.jsonl";
pub(super) const ACTIVE_HISTORY_ROTATED: &str = "active-history.jsonl.1";
pub(super) const ACTIVE_HISTORY_LIMIT: u64 = 1024 * 1024;

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PointerCause {
    Use,
    UseAuto,
    Recovery,
    Rollback,
    Deactivate,
    Rename,
}

impl PointerCause {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Use => "use",
            Self::UseAuto => "use-auto",
            Self::Recovery => "recovery",
            Self::Rollback => "rollback",
            Self::Deactivate => "deactivate",
            Self::Rename => "rename",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub(super) struct ActiveHistoryEntry {
    pub(super) at: String,
    pub(super) from_alias: Option<String>,
    pub(super) to_alias: Option<String>,
    pub(super) cause: String,
    pub(super) pid: u32,
    pub(super) ppid: u32,
    pub(super) parent_cmd: String,
    pub(super) tty: Option<String>,
    pub(super) codexctl_version: String,
}

pub(super) fn alias_from_pointer_bytes(bytes: Option<&[u8]>) -> Option<String> {
    let raw = std::str::from_utf8(bytes?).ok()?;
    let alias = raw.trim();
    if alias.is_empty()
        || (raw != alias && raw != format!("{alias}\n") && raw != format!("{alias}\r\n"))
    {
        return None;
    }
    AccountRef::parse(alias)
        .ok()
        .map(|reference| reference.name())
}

pub(super) fn render_parent_cmd(args: &[String]) -> String {
    let mut rendered = Vec::new();
    let mut redact = false;
    for arg in args.iter().flat_map(|arg| arg.split_whitespace()) {
        let lower = arg.to_ascii_lowercase();
        if redact {
            rendered.push("<redacted>".to_owned());
            redact = lower == "bearer";
        } else if lower == "bearer" {
            rendered.push("<redacted>".to_owned());
            redact = true;
        } else {
            let (name, value) = lower.split_once('=').unwrap_or((lower.as_str(), ""));
            let sensitive_name = name
                .trim_start_matches('-')
                .trim_end_matches(':')
                .replace('-', "");
            let sensitive = matches!(
                sensitive_name.as_str(),
                "token"
                    | "password"
                    | "secret"
                    | "key"
                    | "apikey"
                    | "accesstoken"
                    | "refreshtoken"
                    | "authorization"
                    | "credential"
            );
            if !value.is_empty() && sensitive {
                rendered.push(format!("{name}=<redacted>"));
            } else {
                redact = sensitive && value.is_empty();
                if lower.split('.').count() == 3 && arg.len() > 30 {
                    rendered.push("<redacted>".to_owned());
                } else {
                    rendered.push(arg.to_owned());
                }
            }
        }
    }
    // Keep only the executable token. The remaining parent argv is open-ended
    // shell input and cannot be made secret-safe with a finite denylist.
    rendered
        .into_iter()
        .next()
        .unwrap_or_default()
        .chars()
        .take(200)
        .collect()
}

fn parent_cmd() -> String {
    #[cfg(unix)]
    let ppid = unsafe { libc::getppid() };
    #[cfg(not(unix))]
    let ppid = 0;
    #[cfg(unix)]
    let args = fs::read(format!("/proc/{ppid}/cmdline"))
        .ok()
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| {
            bytes
                .split(|byte| *byte == 0)
                .filter(|arg| !arg.is_empty())
                .map(|arg| String::from_utf8_lossy(arg).into_owned())
                .collect::<Vec<_>>()
        })
        .or_else(|| {
            std::process::Command::new("ps")
                .args(["-p", &ppid.to_string(), "-o", "command="])
                .output()
                .ok()
                .filter(|output| output.status.success())
                .map(|output| {
                    String::from_utf8_lossy(&output.stdout)
                        .split_whitespace()
                        .map(str::to_owned)
                        .collect()
                })
        })
        .unwrap_or_default();
    #[cfg(not(unix))]
    let args: Vec<String> = Vec::new();
    render_parent_cmd(&args)
}

fn tty_path() -> Option<String> {
    #[cfg(unix)]
    {
        let mut bytes = [0u8; 256];
        let result = unsafe { libc::ttyname_r(0, bytes.as_mut_ptr().cast(), bytes.len()) };
        if result == 0 {
            let end = bytes
                .iter()
                .position(|byte| *byte == 0)
                .unwrap_or(bytes.len());
            return std::str::from_utf8(&bytes[..end]).ok().map(str::to_owned);
        }
    }
    None
}

pub(super) fn append_active_history(
    history_root: &Path,
    from_alias: Option<String>,
    to_alias: Option<String>,
    cause: PointerCause,
) -> Result<()> {
    store::ensure_private_dir(history_root)?;
    let path = history_root.join(ACTIVE_HISTORY);
    if path
        .metadata()
        .is_ok_and(|metadata| metadata.len() >= ACTIVE_HISTORY_LIMIT)
    {
        let rotated = history_root.join(ACTIVE_HISTORY_ROTATED);
        match fs::remove_file(&rotated) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        fs::rename(&path, &rotated)?;
        #[cfg(unix)]
        fs::set_permissions(&rotated, fs::Permissions::from_mode(0o600))?;
    }
    let entry = ActiveHistoryEntry {
        at: chrono::Utc::now().to_rfc3339(),
        from_alias,
        to_alias,
        cause: cause.as_str().to_owned(),
        pid: std::process::id(),
        ppid: {
            #[cfg(unix)]
            {
                unsafe { libc::getppid() as u32 }
            }
            #[cfg(not(unix))]
            {
                0
            }
        },
        parent_cmd: parent_cmd(),
        tty: tty_path(),
        codexctl_version: env!("CARGO_PKG_VERSION").to_owned(),
    };
    let bytes = serde_json::to_vec(&entry)?;
    let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
    #[cfg(unix)]
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    file.write_all(&bytes)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    sync_history_directory(history_root)?;
    Ok(())
}

fn sync_history_directory(path: &Path) -> Result<()> {
    #[cfg(unix)]
    fs::File::open(path)?.sync_all()?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

pub(super) fn remove_active_pointer_audited(pointer: &Path, cause: PointerCause) -> Result<()> {
    let previous = read_optional_file(pointer)?;
    remove_active_pointer_with(pointer, |path| fs::remove_file(path))?;
    if previous.is_some() {
        let append = append_active_history(
            pointer.parent().context("active pointer has no parent")?,
            alias_from_pointer_bytes(previous.as_deref()),
            None,
            cause,
        );
        if let Err(error) = append {
            let rollback = previous
                .as_deref()
                .map(|bytes| store::atomic_write(pointer, bytes))
                .transpose();
            return match rollback {
                Ok(_) => Err(error),
                Err(rollback_error) => Err(error.context(format!(
                    "active account pointer rollback failed: {rollback_error:#}"
                ))),
            };
        }
    }
    Ok(())
}

pub fn print_history(limit: usize, json: bool) -> Result<()> {
    let history_root = root()?;
    let _lock = native_lock(&history_root)?;
    let mut entries = Vec::new();
    for path in [
        history_root.join(ACTIVE_HISTORY_ROTATED),
        history_root.join(ACTIVE_HISTORY),
    ] {
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("failed to read {}", path.display()));
            }
        };
        for line in text.lines() {
            if let Ok(entry) = serde_json::from_str::<ActiveHistoryEntry>(line) {
                entries.push(entry);
            }
        }
    }
    let start = entries.len().saturating_sub(limit);
    let entries = &entries[start..];
    if json {
        println!("{}", serde_json::to_string_pretty(entries)?);
    } else {
        for entry in entries {
            println!("{}", serde_json::to_string(entry)?);
        }
    }
    Ok(())
}
