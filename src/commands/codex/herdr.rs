//! HerdR agent state reporting over the local HerdR Unix socket.

#[cfg(unix)]
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HerdrAgentState {
    Unknown,
    Idle,
    Working,
    Blocked,
}

impl HerdrAgentState {
    fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Idle => "idle",
            Self::Working => "working",
            Self::Blocked => "blocked",
        }
    }
}

pub(super) trait AgentReporter {
    fn report_session(&mut self, session_id: &str);
    fn report(&mut self, state: HerdrAgentState, session_id: Option<&str>);
    fn release(&mut self);
}

impl AgentReporter for Option<HerdrAgentReporter> {
    fn report_session(&mut self, session_id: &str) {
        if let Some(reporter) = self {
            reporter.report_session(session_id);
        }
    }

    fn report(&mut self, state: HerdrAgentState, session_id: Option<&str>) {
        if let Some(reporter) = self {
            reporter.report(state, session_id);
        }
    }

    fn release(&mut self) {
        if let Some(reporter) = self {
            reporter.release();
        }
    }
}

#[derive(Clone)]
pub(super) struct HerdrAgentReporter {
    #[cfg(unix)]
    socket_path: PathBuf,
    pane_id: String,
}

impl HerdrAgentReporter {
    const SOURCE: &'static str = "codexctl";
    const CODEX_SESSION_SOURCE: &'static str = "herdr:codex";
    const AGENT: &'static str = "codex";

    pub(super) fn prepare_private_pty() -> Result<()> {
        #[cfg(unix)]
        if Self::from_env().is_some()
            && std::env::var_os("HERDR_AGENT").as_deref() != Some(std::ffi::OsStr::new(Self::AGENT))
        {
            use std::os::unix::process::CommandExt;

            use anyhow::Context;

            // HerdR reads the foreground process's initial environment. Setting
            // the hint only on the private-PTY child leaves the wrapper invisible.
            let error = std::process::Command::new(
                std::env::current_exe().context("locate codexctl for HerdR agent detection")?,
            )
            .args(std::env::args_os().skip(1))
            .env("HERDR_AGENT", Self::AGENT)
            .exec();
            return Err(error).context("restart codexctl with the HerdR agent hint");
        }
        Ok(())
    }

    pub(super) fn from_env() -> Option<Self> {
        if std::env::var_os("HERDR_ENV").as_deref() != Some(std::ffi::OsStr::new("1")) {
            return None;
        }
        #[cfg(unix)]
        let socket_path = std::env::var_os("HERDR_SOCKET_PATH").map(PathBuf::from)?;
        let pane_id = std::env::var("HERDR_PANE_ID").ok()?;
        if pane_id.trim().is_empty() {
            return None;
        }
        Some(Self {
            #[cfg(unix)]
            socket_path,
            pane_id,
        })
    }

    fn report_session(&self, session_id: &str) {
        self.send(herdr_report_agent_session_request(
            &self.pane_id,
            session_id,
            herdr_seq(),
        ));
    }

    pub(super) fn report(&self, state: HerdrAgentState, session_id: Option<&str>) {
        self.send(herdr_report_agent_request(
            &self.pane_id,
            state,
            session_id,
            herdr_seq(),
        ));
    }

    fn release(&self) {
        self.send(herdr_release_agent_request(&self.pane_id, herdr_seq()));
    }

    fn send(&self, request: serde_json::Value) {
        let Ok(payload) = serde_json::to_vec(&request) else {
            return;
        };

        #[cfg(unix)]
        {
            use std::io::Write;
            use std::time::Duration;

            let Ok(mut stream) = std::os::unix::net::UnixStream::connect(&self.socket_path) else {
                return;
            };
            let _ = stream.set_write_timeout(Some(Duration::from_millis(500)));
            let _ = stream
                .write_all(&payload)
                .and_then(|_| stream.write_all(b"\n"));
        }

        #[cfg(not(unix))]
        let _ = payload;
    }
}

pub(super) fn herdr_report_agent_request(
    pane_id: &str,
    state: HerdrAgentState,
    session_id: Option<&str>,
    seq: u64,
) -> serde_json::Value {
    let mut params = serde_json::json!({
        "pane_id": pane_id,
        "source": HerdrAgentReporter::SOURCE,
        "agent": HerdrAgentReporter::AGENT,
        "state": state.as_str(),
        "seq": seq,
    });
    if let Some(session_id) = session_id {
        params["agent_session_id"] = serde_json::json!(session_id);
    }
    serde_json::json!({
        "id": format!("codexctl:report-agent:{seq}"),
        "method": "pane.report_agent",
        "params": params,
    })
}

pub(super) fn herdr_report_agent_session_request(
    pane_id: &str,
    session_id: &str,
    seq: u64,
) -> serde_json::Value {
    serde_json::json!({
        "id": format!("codexctl:report-agent-session:{seq}"),
        "method": "pane.report_agent_session",
        "params": {
            "pane_id": pane_id,
            "source": HerdrAgentReporter::CODEX_SESSION_SOURCE,
            "agent": HerdrAgentReporter::AGENT,
            "seq": seq,
            "agent_session_id": session_id,
        },
    })
}

pub(super) fn herdr_release_agent_request(pane_id: &str, seq: u64) -> serde_json::Value {
    serde_json::json!({
        "id": format!("codexctl:release-agent:{seq}"),
        "method": "pane.release_agent",
        "params": {
            "pane_id": pane_id,
            "source": HerdrAgentReporter::SOURCE,
            "agent": HerdrAgentReporter::AGENT,
            "seq": seq,
        },
    })
}

fn herdr_seq() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    u64::try_from(nanos).unwrap_or(u64::MAX)
}
