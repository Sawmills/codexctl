//! Codex CLI argument inspection, session rollout discovery, and paused-goal
//! detection on disk.

use std::collections::HashSet;
use std::io::BufRead;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result};

use crate::commands::exec;
use crate::config::Paths;
use crate::profile;
use codexctl::codex_args::{
    SessionCommand, long_option_takes_value, parse_session_invocation, short_option_takes_value,
};
use codexctl::state_cap;

use super::{CodexInvocation, SessionStore};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionGoalStatus {
    Active,
    Paused,
    Blocked,
    UsageLimited,
    BudgetLimited,
    Complete,
}

impl SessionGoalStatus {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "active" => Some(Self::Active),
            "paused" => Some(Self::Paused),
            "blocked" => Some(Self::Blocked),
            "usage_limited" | "usageLimited" => Some(Self::UsageLimited),
            "budget_limited" | "budgetLimited" => Some(Self::BudgetLimited),
            "complete" => Some(Self::Complete),
            _ => None,
        }
    }

    pub(super) fn prompts_on_quiet_resume(self) -> bool {
        matches!(self, Self::Paused | Self::Blocked | Self::UsageLimited)
    }
}

pub(super) fn resume_args_with_recovery_prompt(
    args: &[String],
    recovery_prompt: &str,
) -> Vec<String> {
    let mut args = args.to_vec();
    if recovery_prompt.trim().is_empty() {
        return args;
    }

    if let Some(prompt_index) = resume_prompt_index(&args) {
        args[prompt_index] = recovery_prompt.to_string();
    } else {
        args.push(recovery_prompt.to_string());
    }
    args
}

pub(super) fn resume_args_for_session(
    mut preserved_options: Vec<String>,
    session_id: &str,
    recovery_prompt: &str,
) -> Vec<String> {
    let mut args = Vec::with_capacity(preserved_options.len() + 3);
    args.append(&mut preserved_options);
    args.push("resume".to_string());
    args.push(session_id.to_string());
    append_recovery_prompt(&mut args, recovery_prompt);
    args
}

fn append_recovery_prompt(args: &mut Vec<String>, recovery_prompt: &str) {
    if !recovery_prompt.trim().is_empty() {
        args.push(recovery_prompt.to_string());
    }
}

pub(super) fn invocation_args_for_cwd(args: &[String], cwd: &std::path::Path) -> Vec<String> {
    if codex_args_set_cwd(args) {
        return args.to_vec();
    }

    let mut invocation_args = Vec::with_capacity(args.len() + 2);
    invocation_args.push("--cd".to_string());
    invocation_args.push(cwd.display().to_string());
    invocation_args.extend(args.iter().cloned());
    invocation_args
}

fn codex_args_set_cwd(args: &[String]) -> bool {
    cwd_from_codex_args(args).is_some()
}

pub(super) fn preserved_codex_options(args: &[String]) -> Vec<String> {
    let mut preserved = Vec::new();
    let mut index = 0;

    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if let Some(name) = arg.strip_prefix("--") {
            let option_name = name.split_once('=').map_or(name, |(name, _)| name);
            let long_name = format!("--{option_name}");

            if long_option_takes_value(&long_name) {
                preserved.push(arg.clone());
                if !arg.contains('=')
                    && let Some(value) = args.get(index + 1)
                {
                    preserved.push(value.clone());
                    index += 2;
                    continue;
                }
            } else if long_option_is_preserved_flag(&long_name) {
                preserved.push(arg.clone());
            }

            index += 1;
            continue;
        }

        if short_option_takes_value(arg) {
            preserved.push(arg.clone());
            if let Some(value) = args.get(index + 1) {
                preserved.push(value.clone());
                index += 2;
                continue;
            }
        } else if short_option_is_preserved_flag(arg) {
            preserved.push(arg.clone());
        }

        index += 1;
    }

    preserved
}

fn long_option_is_preserved_flag(arg: &str) -> bool {
    matches!(
        arg,
        "--strict-config"
            | "--oss"
            | "--dangerously-bypass-approvals-and-sandbox"
            | "--dangerously-bypass-hook-trust"
            | "--search"
            | "--no-alt-screen"
            | "--full-auto"
            | "--skip-git-repo-check"
    )
}

fn short_option_is_preserved_flag(_arg: &str) -> bool {
    false
}

pub(crate) fn restore_before_codex_resume(root: &Path, args: &[String]) -> Result<()> {
    let Some(invocation) = parse_session_invocation(args) else {
        return Ok(());
    };
    let action = match invocation.command {
        SessionCommand::Resume => "resume",
        SessionCommand::Fork => "fork",
    };
    if invocation.has_last {
        let restored = state_cap::restore_indexed_rollouts_before_last(root)?;
        if restored > 0 {
            eprintln!(
                "codexctl: restored {restored} archived sessions before native --last selection"
            );
        }
    } else if let Some(session_id) = invocation.session_id.as_deref()
        && state_cap::restore_indexed_rollout(root, session_id)?
    {
        eprintln!("codexctl: restored archived session {session_id} before {action}");
    }
    Ok(())
}

pub(crate) fn session_id_from_codex_args(args: &[String]) -> Option<String> {
    parse_session_invocation(args)
        .filter(|invocation| invocation.command == SessionCommand::Resume)
        .and_then(|invocation| invocation.session_id)
}

pub(super) fn resume_command_index(args: &[String]) -> Option<usize> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            return None;
        }
        if arg.starts_with("--") {
            if !arg.contains('=') && long_option_takes_value(arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if arg.starts_with('-') {
            if short_option_takes_value(arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }

        return (arg == "resume").then_some(index);
    }

    None
}

fn resume_prompt_index(args: &[String]) -> Option<usize> {
    let shape = resume_args_shape(args)?;
    if shape.has_last {
        shape.positionals.first().copied()
    } else {
        shape.positionals.get(1).copied()
    }
}

struct ResumeArgsShape {
    has_last: bool,
    positionals: Vec<usize>,
}

fn resume_args_shape(args: &[String]) -> Option<ResumeArgsShape> {
    let mut index = resume_command_index(args)? + 1;
    let mut has_last = false;
    let mut positionals = Vec::new();
    let mut after_terminator = false;

    while index < args.len() {
        let arg = &args[index];
        if !after_terminator {
            if arg == "--" {
                after_terminator = true;
                index += 1;
                continue;
            }
            if arg == "--last" {
                has_last = true;
                index += 1;
                continue;
            }
            if arg.starts_with("--") {
                if !arg.contains('=') && long_option_takes_value(arg) {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            if arg.starts_with('-') {
                if short_option_takes_value(arg) {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
        }

        positionals.push(index);
        index += 1;
    }

    Some(ResumeArgsShape {
        has_last,
        positionals,
    })
}

pub(super) struct FilesystemSessionStore {
    sessions_dir: PathBuf,
    seen: HashSet<PathBuf>,
}

impl FilesystemSessionStore {
    pub(super) fn new(paths: &Paths) -> Result<Self> {
        let codex_home = codex_home_for_child(paths);
        let sessions_dir = codex_home.join("sessions");
        let seen = session_files(&sessions_dir)?;
        Ok(Self { sessions_dir, seen })
    }
}

impl SessionStore for FilesystemSessionStore {
    fn discover_latest_session_id(
        &mut self,
        invocation: &CodexInvocation,
    ) -> Result<Option<String>> {
        let expected_cwd = invocation_session_cwd(invocation);
        let mut newest: Option<(SystemTime, String)> = None;
        for path in session_files(&self.sessions_dir)? {
            if self.seen.contains(&path) {
                continue;
            }
            let modified = std::fs::metadata(&path)
                .and_then(|metadata| metadata.modified())
                .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
            let meta = match session_meta_from_file(&path) {
                Ok(Some(meta)) => meta,
                Ok(None) => continue,
                Err(e) => {
                    eprintln!(
                        "warning: failed to inspect codex session file {}: {e:#}",
                        path.display()
                    );
                    continue;
                }
            };
            if meta.is_subagent {
                continue;
            }
            if !session_cwd_matches(meta.cwd.as_deref(), &expected_cwd) {
                continue;
            };
            if newest
                .as_ref()
                .is_none_or(|(newest_modified, _)| modified > *newest_modified)
            {
                newest = Some((modified, meta.id));
            }
        }

        Ok(newest.map(|(_, session_id)| session_id))
    }

    fn goal_status_for_session_id(
        &mut self,
        session_id: &str,
    ) -> Result<Option<SessionGoalStatus>> {
        let mut candidates = Vec::new();
        for path in session_files(&self.sessions_dir)? {
            let meta = match session_meta_from_file(&path) {
                Ok(Some(meta)) => meta,
                Ok(None) => continue,
                Err(_) => continue,
            };
            if meta.is_subagent {
                continue;
            }
            if meta.thread_ids.contains(session_id) {
                let modified = std::fs::metadata(&path)
                    .and_then(|metadata| metadata.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                candidates.push((modified, path));
            }
        }

        candidates.sort_by(|(left, _), (right, _)| right.cmp(left));
        for (_, path) in candidates {
            match session_goal_state_from_file(&path, session_id)? {
                SessionGoalState::Status(status) => return Ok(Some(status)),
                SessionGoalState::Cleared | SessionGoalState::MatchedGoalWithoutStatus => {
                    return Ok(None);
                }
                SessionGoalState::Unknown => continue,
            }
        }

        Ok(None)
    }
}

pub(super) fn codex_auth_json_for_child(paths: &Paths) -> PathBuf {
    codex_home_for_child(paths).join("auth.json")
}

fn codex_home_for_child(paths: &Paths) -> PathBuf {
    std::env::var_os("CODEX_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| paths.home.join(".codex"))
}

pub(super) fn failed_alias_for_child_auth(paths: &Paths) -> Option<String> {
    let auth_json = codex_auth_json_for_child(paths);
    // A pinned launch names the account it selected. Reading it back beats
    // inferring it from the token, which is ambiguous when one seat is saved
    // under two aliases — and an alias recovery cannot identify is an alias it
    // will happily switch back to after that account just failed.
    let pinned_alias = std::env::var(exec::PINNED_ALIAS_ENV).ok();
    profile::alias_for_auth_json_with_hint(paths, &auth_json, pinned_alias.as_deref()).or_else(
        || {
            if auth_json == paths.codex_auth_json() {
                profile::get_active_from(paths).ok().flatten()
            } else {
                None
            }
        },
    )
}

pub(super) fn invocation_session_cwd(invocation: &CodexInvocation) -> PathBuf {
    let cwd = cwd_from_codex_args(&invocation.args).unwrap_or_else(|| invocation.cwd.clone());
    let cwd = if cwd.is_absolute() {
        cwd
    } else {
        invocation.cwd.join(cwd)
    };
    normalize_cwd(cwd)
}

fn cwd_from_codex_args(args: &[String]) -> Option<PathBuf> {
    let mut index = 0;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            break;
        }
        if let Some(value) = arg.strip_prefix("--cd=") {
            return Some(PathBuf::from(value));
        }
        if arg == "--cd" || arg == "-C" {
            return args.get(index + 1).map(PathBuf::from);
        }
        if arg.starts_with("--") {
            if !arg.contains('=') && long_option_takes_value(arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if arg.starts_with('-') {
            if short_option_takes_value(arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }

        index += 1;
    }

    None
}

fn normalize_cwd(cwd: PathBuf) -> PathBuf {
    std::fs::canonicalize(&cwd).unwrap_or(cwd)
}

fn session_cwd_matches(session_cwd: Option<&Path>, expected_cwd: &Path) -> bool {
    session_cwd
        .map(|cwd| normalize_cwd(cwd.to_path_buf()) == expected_cwd)
        .unwrap_or(false)
}

struct SessionMeta {
    id: String,
    thread_ids: HashSet<String>,
    cwd: Option<PathBuf>,
    is_subagent: bool,
}

fn session_files(root: &std::path::Path) -> Result<HashSet<PathBuf>> {
    let mut files = HashSet::new();
    if !root.exists() {
        return Ok(files);
    }

    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("failed to read {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("rollout-") && name.ends_with(".jsonl"))
            {
                files.insert(path);
            }
        }
    }
    Ok(files)
}

fn session_meta_from_file(path: &std::path::Path) -> Result<Option<SessionMeta>> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open session file {}", path.display()))?;
    let mut lines = std::io::BufReader::new(file).lines();
    let Some(line) = lines.next().transpose()? else {
        return Ok(None);
    };
    let value: serde_json::Value = serde_json::from_str(&line)
        .with_context(|| format!("failed to parse session file {}", path.display()))?;
    let Some(payload) = value.get("payload") else {
        return Ok(None);
    };
    let Some(id) = payload
        .get("id")
        .and_then(|id| id.as_str())
        .map(str::to_string)
    else {
        return Ok(None);
    };
    let thread_ids = session_thread_ids_from_payload(payload);
    let cwd = payload
        .get("cwd")
        .and_then(|cwd| cwd.as_str())
        .map(PathBuf::from);
    let is_subagent = payload
        .get("thread_source")
        .and_then(|thread_source| thread_source.as_str())
        .is_some_and(|thread_source| thread_source == "subagent")
        || payload
            .get("source")
            .and_then(|source| source.get("subagent"))
            .is_some();

    Ok(Some(SessionMeta {
        id,
        thread_ids,
        cwd,
        is_subagent,
    }))
}

#[cfg(test)]
pub(super) fn session_goal_status_from_file(
    path: &std::path::Path,
    session_id: &str,
) -> Result<Option<SessionGoalStatus>> {
    match session_goal_state_from_file(path, session_id)? {
        SessionGoalState::Status(status) => Ok(Some(status)),
        SessionGoalState::Cleared
        | SessionGoalState::MatchedGoalWithoutStatus
        | SessionGoalState::Unknown => Ok(None),
    }
}

enum SessionGoalState {
    Unknown,
    Cleared,
    MatchedGoalWithoutStatus,
    Status(SessionGoalStatus),
}

fn session_goal_state_from_file(
    path: &std::path::Path,
    session_id: &str,
) -> Result<SessionGoalState> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("failed to open session file {}", path.display()))?;
    let mut accepted_thread_ids = HashSet::from([session_id.to_string()]);
    let mut latest = SessionGoalState::Unknown;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else {
            continue;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let Some(payload) = value.get("payload") else {
            continue;
        };
        if value
            .get("type")
            .and_then(|event_type| event_type.as_str())
            .is_some_and(|event_type| event_type == "session_meta")
        {
            add_session_goal_thread_aliases(payload, session_id, &mut accepted_thread_ids);
        }
        if goal_clear_matches_session(payload, &accepted_thread_ids) {
            latest = SessionGoalState::Cleared;
            continue;
        }
        let Some(goal) = payload.get("goal") else {
            continue;
        };
        let matches_session = payload
            .get("threadId")
            .and_then(|thread_id| thread_id.as_str())
            .is_some_and(|thread_id| accepted_thread_ids.contains(thread_id))
            || goal
                .get("threadId")
                .and_then(|thread_id| thread_id.as_str())
                .is_some_and(|thread_id| accepted_thread_ids.contains(thread_id));
        if !matches_session {
            continue;
        }

        latest = SessionGoalState::MatchedGoalWithoutStatus;
        let Some(status) = goal
            .get("status")
            .and_then(|status| status.as_str())
            .and_then(SessionGoalStatus::parse)
        else {
            continue;
        };
        latest = SessionGoalState::Status(status);
    }

    Ok(latest)
}

fn goal_clear_matches_session(
    payload: &serde_json::Value,
    accepted_thread_ids: &HashSet<String>,
) -> bool {
    let is_clear = [
        &["type"][..],
        &["method"][..],
        &["notification", "type"][..],
        &["notification", "method"][..],
    ]
    .into_iter()
    .filter_map(|path| string_at_path(payload, path))
    .any(is_goal_clear_marker);
    if !is_clear {
        return false;
    }

    [
        &["threadId"][..],
        &["thread_id"][..],
        &["params", "threadId"][..],
        &["params", "thread_id"][..],
        &["notification", "threadId"][..],
        &["notification", "thread_id"][..],
        &["notification", "params", "threadId"][..],
        &["notification", "params", "thread_id"][..],
    ]
    .into_iter()
    .filter_map(|path| string_at_path(payload, path))
    .any(|thread_id| accepted_thread_ids.contains(thread_id))
}

fn is_goal_clear_marker(value: &str) -> bool {
    matches!(
        value,
        "thread_goal_cleared" | "thread/goal/cleared" | "ThreadGoalCleared"
    )
}

fn add_session_goal_thread_aliases(
    payload: &serde_json::Value,
    session_id: &str,
    accepted_thread_ids: &mut HashSet<String>,
) {
    let thread_ids = session_thread_ids_from_payload(payload);
    if !thread_ids.contains(session_id) {
        return;
    }
    accepted_thread_ids.extend(thread_ids);
}

fn session_thread_ids_from_payload(payload: &serde_json::Value) -> HashSet<String> {
    let mut thread_ids = HashSet::new();
    for path in [
        &["id"][..],
        &["forked_from_id"][..],
        &["parent_thread_id"][..],
        &["source", "subagent", "thread_spawn", "parent_thread_id"][..],
        &["source", "thread_spawn", "parent_thread_id"][..],
    ] {
        if let Some(thread_id) = string_at_path(payload, path) {
            thread_ids.insert(thread_id.to_string());
        }
    }
    thread_ids
}

fn string_at_path<'a>(value: &'a serde_json::Value, path: &[&str]) -> Option<&'a str> {
    let mut current = value;
    for key in path {
        current = current.get(*key)?;
    }
    current.as_str()
}
