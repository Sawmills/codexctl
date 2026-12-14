//! Local Work can reject a valid managed login. Only report recent observations
//! from the running desktop process. Never copy log lines into doctor output.
use super::{CheckResult, Severity};
use chrono::{DateTime, Utc};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, PartialEq)]
enum Observation {
    Connected,
    AuthChanged,
    Disconnected,
}

fn latest(text: &str, now: DateTime<Utc>) -> Option<(DateTime<Utc>, Observation)> {
    text.lines().rev().find_map(|line| {
        let (stamp, message) = line.split_once(" [tpp-local-executor] Local Work executor ")?;
        let time = stamp
            .split_whitespace()
            .next()?
            .parse::<DateTime<Utc>>()
            .ok()?;
        if !(0..=120).contains(&(now - time).num_seconds()) {
            return None;
        }
        let state = if message.starts_with("exited ")
            && message.contains("executor authentication changed")
        {
            Observation::AuthChanged
        } else if message.starts_with("connected to rendezvous ")
            || message
                .strip_prefix("connection observation connectedMs=")
                .and_then(|s| s.split_whitespace().next()?.parse::<f64>().ok())
                .is_some_and(|ms| ms > 0.0 && !message.contains("openAgeMs="))
        {
            Observation::Connected
        } else if message.starts_with("exited ")
            || message.starts_with("startup failed ")
            || message.starts_with("rendezvous unavailable ")
        {
            Observation::Disconnected
        } else {
            return None;
        };
        Some((time, state))
    })
}

fn read_tail(path: &Path, now: DateTime<Utc>) -> Option<(DateTime<Utc>, Observation)> {
    let mut file = std::fs::File::open(path).ok()?;
    let offset = file.metadata().ok()?.len().saturating_sub(512 * 1024);
    file.seek(SeekFrom::Start(offset)).ok()?;
    let mut bytes = Vec::new();
    file.take(512 * 1024).read_to_end(&mut bytes).ok()?;
    latest(&String::from_utf8_lossy(&bytes), now)
}

fn observation(root: &Path, pid: u32, now: DateTime<Utc>) -> Option<Observation> {
    let marker = format!("-{pid}-t0-");
    let today = now.date_naive();
    let first = (now - chrono::Duration::seconds(120)).date_naive();
    [Some(today), (first != today).then_some(first)]
        .into_iter()
        .flatten()
        .filter_map(|date| std::fs::read_dir(root.join(date.format("%Y/%m/%d").to_string())).ok())
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("codex-desktop-")
                && name.contains(&marker)
                && name.ends_with(".log")
                && entry.file_type().is_ok_and(|kind| kind.is_file())
        })
        .filter_map(|entry| read_tail(&entry.path(), now))
        .max_by_key(|(time, _)| *time)
        .map(|(_, state)| state)
}

#[cfg(target_os = "macos")]
pub(super) fn check(home: &Path) -> Option<CheckResult> {
    // macOS ps reports the executable path in comm without exposing argv.
    let output = std::process::Command::new("/bin/ps")
        .args([
            "-U",
            &unsafe { libc::getuid() }.to_string(),
            "-o",
            "pid=,comm=",
        ])
        .output()
        .ok()?;
    let pid = std::str::from_utf8(&output.stdout)
        .ok()?
        .lines()
        .find_map(|line| {
            let (pid, path) = line.trim().split_once(' ')?;
            (path.trim() == "/Applications/ChatGPT.app/Contents/MacOS/ChatGPT")
                .then(|| pid.parse().ok())
                .flatten()
        })?;
    let state = observation(&home.join("Library/Logs/com.openai.codex"), pid, Utc::now())?;
    Some(report(state))
}

fn report(state: Observation) -> CheckResult {
    let (status, detail, fix) = match state {
        Observation::Connected => (Severity::Ok, "executor connected", None),
        Observation::AuthChanged => (
            Severity::Warn,
            "executor rejected desktop authentication",
            Some(
                "Run `codexctl app-auth refresh --mode local-work`, then quit and reopen the desktop app",
            ),
        ),
        Observation::Disconnected => (
            Severity::Warn,
            "executor disconnected",
            Some("Check the desktop connection and retry Local Work"),
        ),
    };
    CheckResult {
        id: "local_work",
        label: "Local Work",
        status,
        detail: detail.into(),
        fix: fix.map(String::from),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_recent_events_for_the_active_pid_count_across_midnight() {
        let dir = tempfile::tempdir().unwrap();
        let now = "2026-12-14T00:00:30Z".parse().unwrap();
        let old = dir.path().join("2026/12/13");
        let new = dir.path().join("2026/12/14");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        let failure = "warning [tpp-local-executor] Local Work executor exited attempt=1 executor authentication changed";
        let file = old.join("codex-desktop-a-42-t0-x.log");
        std::fs::write(&file, format!("2026-12-13T23:55:00Z {failure}")).unwrap();
        assert_eq!(observation(dir.path(), 42, now), None);
        std::fs::write(&file, format!("2026-12-13T23:59:58Z {failure}")).unwrap();
        let connected = "2026-12-14T00:00:04Z info [tpp-local-executor] Local Work executor connected to rendezvous attempt=2";
        std::fs::write(new.join("codex-desktop-b-142-t0-x.log"), connected).unwrap();
        let failed = report(observation(dir.path(), 42, now).unwrap());
        assert_eq!(failed.status, Severity::Warn);
        assert!(failed.fix.unwrap().contains("--mode local-work"));
        std::fs::write(new.join("codex-desktop-b-42-t0-x.log"), connected).unwrap();
        assert_eq!(
            observation(dir.path(), 42, now),
            Some(Observation::Connected)
        );
    }
}
