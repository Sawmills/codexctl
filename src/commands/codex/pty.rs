//! Cross-platform PTY execution, raw-mode lifecycle, input forwarding, and
//! output monitoring for supervised Codex launches.

use std::io::{IsTerminal, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(feature = "central-prototype")]
use std::time::Instant;

use anyhow::{Context, Result};
#[cfg(feature = "central-prototype")]
use codexctl::codex_args::is_session_id;
#[cfg(not(unix))]
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};

#[cfg(feature = "central-prototype")]
use super::SessionStore;
use super::herdr::{HerdrAgentReporter, HerdrAgentState};
use super::screen::{
    CodexStateWatcher, capacity_seen, find_resume_hint_session_id, rate_limit_seen, spend_cap_seen,
};
#[cfg(feature = "central-prototype")]
use super::session::{FilesystemSessionStore, session_id_from_codex_args};
use super::{CapacityDecision, CodexInvocation, CodexRunOutcome, CodexRunner};
#[cfg(feature = "central-prototype")]
use crate::config;

pub(super) struct PtyCodexRunner {
    state_reporter: Option<HerdrAgentReporter>,
    #[cfg(feature = "central-prototype")]
    central_launch: Arc<Mutex<Option<codexctl::central::native::PinnedLaunch>>>,
}

impl PtyCodexRunner {
    pub(super) fn new(
        state_reporter: Option<HerdrAgentReporter>,
        #[cfg(feature = "central-prototype")] central_launch: Arc<
            Mutex<Option<codexctl::central::native::PinnedLaunch>>,
        >,
    ) -> Self {
        Self {
            state_reporter,
            #[cfg(feature = "central-prototype")]
            central_launch,
        }
    }
}

type SharedPtyWriter = Arc<Mutex<Box<dyn Write + Send>>>;

impl CodexRunner for PtyCodexRunner {
    fn run_codex(
        &mut self,
        invocation: &CodexInvocation,
        tried: &[String],
    ) -> Result<CodexRunOutcome> {
        #[cfg(feature = "central-prototype")]
        let mut central_launch = self
            .central_launch
            .lock()
            .map_err(|_| anyhow::anyhow!("central launch state lock poisoned"))?;
        run_codex_in_pty(
            invocation,
            self.state_reporter.clone(),
            #[cfg(feature = "central-prototype")]
            central_launch.as_mut(),
            tried,
        )
    }
}

fn run_codex_in_pty(
    invocation: &CodexInvocation,
    state_reporter: Option<HerdrAgentReporter>,
    #[cfg(feature = "central-prototype")] mut central_launch: Option<
        &mut codexctl::central::native::PinnedLaunch,
    >,
    #[cfg_attr(not(feature = "central-prototype"), allow(unused_variables))] tried: &[String],
) -> Result<CodexRunOutcome> {
    let interactive = std::io::stdin().is_terminal();
    let _raw_mode = RawModeGuard::enable(interactive)?;
    let pty_system = native_pty_system();
    let pair = pty_system
        .openpty(current_pty_size())
        .context("failed to open pty")?;
    #[cfg(feature = "central-prototype")]
    let allow_rate_recovery = central_launch.is_some();
    #[cfg(feature = "central-prototype")]
    let allow_capacity_recovery = allow_rate_recovery
        && codexctl::central::remote::effective_model(&invocation.args)?.is_some();
    #[cfg(not(feature = "central-prototype"))]
    let allow_capacity_recovery = false;
    #[cfg(not(feature = "central-prototype"))]
    let allow_rate_recovery = false;
    let mut command = CommandBuilder::new("codex");
    for arg in &invocation.args {
        command.arg(arg);
    }
    command.cwd(invocation.cwd.as_os_str());
    if std::env::var_os("TERM").is_none() {
        command.env("TERM", "xterm-256color");
    }

    #[cfg(feature = "central-prototype")]
    let mut child: Box<dyn portable_pty::Child + Send + Sync> =
        if let Some(launch) = central_launch.as_deref() {
            if launch.received_signal() != 0 {
                return Ok(CodexRunOutcome::Exited(128 + launch.received_signal()));
            }
            let slave = pair.master.tty_name().context("PTY has no slave path")?;
            Box::new(launch.spawn_in_pty(&invocation.args, &invocation.cwd, &slave)?)
        } else {
            pair.slave
                .spawn_command(command)
                .context("failed to run `codex`")?
        };
    #[cfg(not(feature = "central-prototype"))]
    let mut child = pair
        .slave
        .spawn_command(command)
        .context("failed to run `codex`")?;
    drop(pair.slave);

    let stop_input = Arc::new(AtomicBool::new(false));
    let spend_cap = Arc::new(AtomicBool::new(false));
    let rate_limited = Arc::new(AtomicBool::new(false));
    let capacity = Arc::new(Mutex::new(CapacityDecision::default()));
    let mut capacity_killer = child.clone_killer();
    let mut approved_capacity = None;
    let session_id = Arc::new(Mutex::new(None));

    let master = pair.master;
    let reader = master.try_clone_reader()?;
    let writer = Arc::new(Mutex::new(master.take_writer()?));
    let mut killer = child.clone_killer();
    #[cfg(feature = "central-prototype")]
    let capacity_context = central_launch
        .as_deref()
        .filter(|_| allow_capacity_recovery)
        .map(|_| (invocation.clone(), tried.to_vec()));
    #[cfg(feature = "central-prototype")]
    let terminal_observer = central_launch
        .as_deref_mut()
        .and_then(|launch| launch.take_terminal_observer())
        .unwrap_or_else(codexctl::relay::TerminalObserver::from_env);

    let reader_thread = spawn_output_thread(
        reader,
        OutputMonitorConfig {
            spend_cap: Arc::clone(&spend_cap),
            rate_limited: Arc::clone(&rate_limited),
            capacity: Arc::clone(&capacity),
            session_id: Arc::clone(&session_id),
            stop_input: Arc::clone(&stop_input),
            continue_goal_writer: Arc::clone(&writer),
            continue_goal_on_start: invocation.continue_goal_on_start,
            normalize_newlines: !interactive,
            allow_rate_recovery,
            allow_capacity_recovery,
            #[cfg(feature = "central-prototype")]
            capacity_context,
            #[cfg(feature = "central-prototype")]
            terminal_observer,
            state_reporter,
        },
        move || {
            let _ = killer.kill();
        },
    );
    let input_thread = if interactive {
        Some(InputThread {
            handle: spawn_input_thread(writer, Arc::clone(&stop_input), master),
            join_on_stop: true,
        })
    } else {
        Some(InputThread {
            handle: spawn_pipe_input_thread(writer, Arc::clone(&stop_input)),
            join_on_stop: pipe_input_thread_is_stop_aware(),
        })
    };

    #[cfg_attr(not(feature = "central-prototype"), allow(unused_mut))]
    let mut received_signal = 0;
    #[cfg_attr(not(feature = "central-prototype"), allow(unused_mut))]
    let mut cleanup: Result<()> = Ok(());
    let status = loop {
        if approved_capacity.is_none() {
            approved_capacity = capacity
                .lock()
                .ok()
                .and_then(|mut decision| decision.selected.take());
            if approved_capacity.is_some() {
                stop_input.store(true, Ordering::SeqCst);
                let _ = capacity_killer.kill();
            }
        }

        #[cfg(feature = "central-prototype")]
        if let Some(launch) = central_launch.as_deref_mut()
            && launch.received_signal() != 0
        {
            received_signal = launch.received_signal();
            cleanup = launch.revoke();
            if let Some(pid) = child.process_id() {
                unsafe {
                    libc::kill(pid as i32, received_signal);
                }
            }
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                if child.try_wait()?.is_some() {
                    break;
                }
                if Instant::now() >= deadline {
                    if let Some(pid) = child.process_id() {
                        unsafe {
                            libc::kill(pid as i32, libc::SIGKILL);
                        }
                    }
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            break child.wait().context("failed to reap codex after signal")?;
        }
        if let Some(status) = child.try_wait().context("failed to wait for codex")? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    stop_input.store(true, Ordering::SeqCst);
    if let Some(input_thread) = input_thread
        && input_thread.join_on_stop
    {
        let _ = input_thread.handle.join();
    }
    let _ = reader_thread.join();

    cleanup?;
    if received_signal != 0 {
        return Ok(CodexRunOutcome::Exited(128 + received_signal));
    }
    if spend_cap.load(Ordering::SeqCst) {
        let session_id = session_id.lock().ok().and_then(|guard| guard.clone());
        Ok(CodexRunOutcome::SpendCap { session_id })
    } else if let Some((session, alias)) = approved_capacity.or_else(|| {
        capacity
            .lock()
            .ok()
            .and_then(|mut decision| decision.selected.take())
    }) {
        Ok(CodexRunOutcome::Capacity {
            session_id: Some(session),
            alias,
        })
    } else if rate_limited.load(Ordering::SeqCst) {
        let session_id = session_id.lock().ok().and_then(|guard| guard.clone());
        Ok(CodexRunOutcome::RateLimited429 { session_id })
    } else {
        Ok(CodexRunOutcome::Exited(status.exit_code() as i32))
    }
}

struct InputThread {
    handle: std::thread::JoinHandle<()>,
    join_on_stop: bool,
}

pub(super) fn current_pty_size() -> PtySize {
    let (cols, rows) = terminal::size().unwrap_or((80, 24));
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

struct RawModeGuard {
    enabled: bool,
}

impl RawModeGuard {
    fn enable(interactive: bool) -> Result<Self> {
        if interactive {
            terminal::enable_raw_mode().context("failed to enable terminal raw mode")?;
        }
        Ok(Self {
            enabled: interactive,
        })
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.enabled {
            let _ = terminal::disable_raw_mode();
        }
    }
}

struct OutputMonitorConfig {
    spend_cap: Arc<AtomicBool>,
    rate_limited: Arc<AtomicBool>,
    #[cfg_attr(not(feature = "central-prototype"), allow(dead_code))]
    capacity: Arc<Mutex<CapacityDecision>>,
    session_id: Arc<Mutex<Option<String>>>,
    stop_input: Arc<AtomicBool>,
    continue_goal_writer: SharedPtyWriter,
    continue_goal_on_start: bool,
    normalize_newlines: bool,
    allow_rate_recovery: bool,
    allow_capacity_recovery: bool,
    #[cfg(feature = "central-prototype")]
    capacity_context: Option<(CodexInvocation, Vec<String>)>,
    #[cfg(feature = "central-prototype")]
    terminal_observer: codexctl::relay::TerminalObserver,
    state_reporter: Option<HerdrAgentReporter>,
}

fn spawn_output_thread(
    mut reader: Box<dyn Read + Send>,
    config: OutputMonitorConfig,
    mut kill_child: impl FnMut() + Send + 'static,
) -> std::thread::JoinHandle<()> {
    let OutputMonitorConfig {
        spend_cap,
        rate_limited,
        #[cfg(feature = "central-prototype")]
        capacity,
        #[cfg(not(feature = "central-prototype"))]
            capacity: _,
        session_id,
        stop_input,
        continue_goal_writer,
        continue_goal_on_start,
        normalize_newlines,
        allow_rate_recovery,
        allow_capacity_recovery,
        #[cfg(feature = "central-prototype")]
        capacity_context,
        #[cfg(feature = "central-prototype")]
            terminal_observer: mut terminal_outcome,
        state_reporter,
    } = config;
    std::thread::spawn(move || {
        let mut stdout = std::io::stdout();
        let mut buffer = [0; 8192];
        let mut recent_bytes = Vec::new();
        let mut recent_starts_mid_line = false;
        let mut pending_cr = false;
        #[cfg(feature = "central-prototype")]
        let mut capacity_attempted = false;
        #[cfg(feature = "central-prototype")]
        let mut capacity_workers: Vec<std::thread::JoinHandle<()>> = Vec::new();
        let mut continue_goal_auto_enter = ContinueGoalAutoEnter::default();
        let mut state_watcher =
            (state_reporter.is_some() || allow_capacity_recovery).then(CodexStateWatcher::new);

        loop {
            let bytes_read = match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(_) => break,
            };
            let chunk = &buffer[..bytes_read];
            let observed_state = state_watcher
                .as_mut()
                .and_then(|watcher| watcher.observe(chunk));
            if observed_state == Some(HerdrAgentState::Working) {
                recent_bytes.clear();
                recent_starts_mid_line = false;
                #[cfg(feature = "central-prototype")]
                {
                    capacity_attempted = false;
                    if let Ok(mut decision) = capacity.lock() {
                        decision.generation += 1;
                        decision.selected = None;
                    }
                }
            }
            #[cfg(feature = "central-prototype")]
            terminal_outcome.observe(chunk);
            if normalize_newlines {
                write_normalized_chunk(&mut stdout, chunk, &mut pending_cr);
            } else {
                let _ = stdout.write_all(chunk);
            }
            let _ = stdout.flush();

            recent_bytes.extend_from_slice(chunk);
            if recent_bytes.len() > 16_384 {
                let drain_to = recent_bytes.len() - 8192;
                recent_starts_mid_line = !matches!(recent_bytes[drain_to - 1], b'\n' | b'\r');
                recent_bytes.drain(..drain_to);
            }
            // A clipped JSON record must never become a rendered error row.
            let complete_lines = if recent_starts_mid_line {
                recent_bytes
                    .iter()
                    .position(|byte| matches!(byte, b'\n' | b'\r'))
                    .map_or(&[][..], |index| &recent_bytes[index + 1..])
            } else {
                &recent_bytes
            };
            let recent = String::from_utf8_lossy(complete_lines);
            #[cfg(feature = "central-prototype")]
            if !capacity_seen(&recent) {
                capacity_attempted = false;
            }
            let chunk_text = String::from_utf8_lossy(chunk);

            if spend_cap_seen(&recent) {
                spend_cap.store(true, Ordering::SeqCst);
                if let Some(id) = find_resume_hint_session_id(&recent)
                    && let Ok(mut guard) = session_id.lock()
                {
                    *guard = Some(id);
                }
                stop_input.store(true, Ordering::SeqCst);
                kill_child();
                break;
            }

            if allow_capacity_recovery && capacity_seen(&recent) {
                #[cfg(feature = "central-prototype")]
                if !capacity_attempted && let Some((invocation, excluded)) = &capacity_context {
                    capacity_attempted = true;
                    let detected = session_id_from_codex_args(&invocation.args)
                        .or_else(|| {
                            recent
                                .lines()
                                .filter_map(|line| {
                                    serde_json::from_str::<serde_json::Value>(line).ok()
                                })
                                .find_map(|event| {
                                    (event["type"] == "thread.started")
                                        .then(|| {
                                            event["thread_id"]
                                                .as_str()
                                                .filter(|s| is_session_id(s))
                                                .map(str::to_owned)
                                        })
                                        .flatten()
                                })
                        })
                        .or_else(|| find_resume_hint_session_id(&recent))
                        .or_else(|| {
                            FilesystemSessionStore::new(&config::default_paths().ok()?)
                                .ok()?
                                .discover_latest_session_id(invocation)
                                .ok()
                                .flatten()
                        });
                    if let Some(id) = detected {
                        terminal_outcome.confirm_capacity_for_session(&id);
                        let generation = capacity
                            .lock()
                            .map(|decision| decision.generation)
                            .unwrap_or(0);
                        let capacity = Arc::clone(&capacity);
                        let args = invocation.args.clone();
                        let excluded = excluded.clone();
                        capacity_workers.retain(|worker| !worker.is_finished());
                        capacity_workers.push(std::thread::spawn(move || {
                            match codexctl::central::remote::capacity_recovery_candidate(
                                &args, &id, &excluded,
                            ) {
                                Ok(Some(alias)) => {
                                    if let Ok(mut decision) = capacity.lock()
                                        && decision.generation == generation
                                    {
                                        decision.selected = Some((id, alias));
                                    }
                                }
                                Ok(None) => {}
                                Err(_) => {
                                    codexctl::relay::TerminalObserver::record_capacity_policy_stop()
                                }
                            }
                        }));
                    }
                }
            }

            if allow_rate_recovery && rate_limit_seen(&recent) {
                rate_limited.store(true, Ordering::SeqCst);
                if let Some(id) = find_resume_hint_session_id(&recent)
                    && let Ok(mut guard) = session_id.lock()
                {
                    *guard = Some(id);
                }
                stop_input.store(true, Ordering::SeqCst);
                kill_child();
                break;
            }

            if continue_goal_on_start && continue_goal_auto_enter.observe_output(&chunk_text) {
                let _ = write_continue_goal_enter_to_pty(&continue_goal_writer);
            }

            if let (Some(reporter), Some(state)) = (state_reporter.as_ref(), observed_state) {
                reporter.report(state, None);
            }
        }
        #[cfg(feature = "central-prototype")]
        for worker in capacity_workers {
            let _ = worker.join();
        }
        if normalize_newlines && pending_cr {
            let _ = stdout.write_all(b"\r");
            let _ = stdout.flush();
        }
    })
}

pub(super) fn write_normalized_chunk(output: &mut impl Write, chunk: &[u8], pending_cr: &mut bool) {
    let mut normalized = Vec::with_capacity(chunk.len());
    for &byte in chunk {
        if *pending_cr {
            if byte == b'\n' {
                normalized.push(b'\n');
                *pending_cr = false;
                continue;
            }
            normalized.push(b'\r');
            *pending_cr = false;
        }
        if byte == b'\r' {
            *pending_cr = true;
        } else {
            normalized.push(byte);
        }
    }
    let _ = output.write_all(&normalized);
}

#[derive(Default)]
pub(super) struct ContinueGoalAutoEnter {
    recent: String,
}

impl ContinueGoalAutoEnter {
    pub(super) fn observe_output(&mut self, output: &str) -> bool {
        push_bounded_recent(&mut self.recent, output);
        if resume_paused_goal_prompt_seen(&self.recent) {
            self.recent.clear();
            return true;
        }
        false
    }
}

fn push_bounded_recent(recent: &mut String, output: &str) {
    recent.push_str(output);
    if recent.len() > 16_384 {
        let keep_from = recent.len().saturating_sub(8_192);
        let drain_to = recent
            .char_indices()
            .map(|(index, _)| index)
            .find(|index| *index >= keep_from)
            .unwrap_or(0);
        recent.drain(..drain_to);
    }
}

#[cfg(unix)]
fn pipe_input_thread_is_stop_aware() -> bool {
    true
}

#[cfg(not(unix))]
fn pipe_input_thread_is_stop_aware() -> bool {
    false
}

#[cfg(unix)]
fn spawn_pipe_input_thread(
    writer: SharedPtyWriter,
    stop_input: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let stdin_fd = stdin.as_raw_fd();
        let mut buffer = [0; 8192];
        while !stop_input.load(Ordering::SeqCst) {
            let mut pollfd = libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let result = unsafe { libc::poll(&mut pollfd, 1, 50) };
            if result < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if result == 0 {
                continue;
            }
            if pollfd.revents & libc::POLLIN == 0 {
                if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                    break;
                }
                continue;
            }

            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if !write_to_pty(&writer, &buffer[..n]) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

#[cfg(not(unix))]
fn spawn_pipe_input_thread(
    writer: SharedPtyWriter,
    stop_input: Arc<AtomicBool>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut stdin = std::io::stdin();
        let mut buffer = [0; 8192];
        while !stop_input.load(Ordering::SeqCst) {
            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if !write_to_pty(&writer, &buffer[..n]) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

#[cfg(unix)]
fn spawn_input_thread(
    writer: SharedPtyWriter,
    stop_input: Arc<AtomicBool>,
    master: Box<dyn portable_pty::MasterPty + Send>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let stdin = std::io::stdin();
        let stdin_fd = stdin.as_raw_fd();
        let mut stdin = stdin.lock();
        let mut buffer = [0; 8192];
        let mut last_size = terminal::size().ok();

        while !stop_input.load(Ordering::SeqCst) {
            resize_child_if_needed(master.as_ref(), &mut last_size);

            let mut pollfd = libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let result = unsafe { libc::poll(&mut pollfd, 1, 50) };
            if result < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
            if result == 0 {
                continue;
            }
            if pollfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 {
                break;
            }
            if pollfd.revents & libc::POLLIN == 0 {
                continue;
            }

            match stdin.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if !write_to_pty(&writer, &buffer[..n]) {
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    })
}

#[cfg(not(unix))]
fn spawn_input_thread(
    writer: SharedPtyWriter,
    stop_input: Arc<AtomicBool>,
    master: Box<dyn portable_pty::MasterPty + Send>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        while !stop_input.load(Ordering::SeqCst) {
            match event::poll(std::time::Duration::from_millis(50)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(key)) => {
                        if let Some(bytes) = key_event_bytes(key)
                            && !write_to_pty(&writer, &bytes)
                        {
                            break;
                        }
                    }
                    Ok(Event::Paste(text)) => {
                        if !write_to_pty(&writer, &paste_event_bytes(&text)) {
                            break;
                        }
                    }
                    Ok(Event::Resize(cols, rows)) => {
                        let _ = master.resize(PtySize {
                            rows,
                            cols,
                            pixel_width: 0,
                            pixel_height: 0,
                        });
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    })
}

pub(super) fn write_continue_goal_enter(writer: &mut dyn Write) -> bool {
    writer.write_all(b"\r").and_then(|_| writer.flush()).is_ok()
}

fn write_continue_goal_enter_to_pty(writer: &SharedPtyWriter) -> bool {
    writer
        .lock()
        .map(|mut writer| write_continue_goal_enter(writer.as_mut()))
        .unwrap_or(false)
}

fn write_to_pty(writer: &SharedPtyWriter, bytes: &[u8]) -> bool {
    writer
        .lock()
        .map(|mut writer| writer.write_all(bytes).and_then(|_| writer.flush()).is_ok())
        .unwrap_or(false)
}

pub(super) fn resume_paused_goal_prompt_seen(output: &str) -> bool {
    output.contains("Resume paused goal?")
        && output.contains("Resume goal")
        && output.contains("Mark it active and continue when idle")
        && output.contains("Press enter to confirm or esc to go back")
}

#[cfg(not(unix))]
fn paste_event_bytes(text: &str) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(text.len() + 12);
    bytes.extend_from_slice(b"\x1b[200~");
    bytes.extend_from_slice(text.as_bytes());
    bytes.extend_from_slice(b"\x1b[201~");
    bytes
}

#[cfg(not(unix))]
fn key_event_bytes(key: KeyEvent) -> Option<Vec<u8>> {
    if key.kind == KeyEventKind::Release {
        return None;
    }

    let mut bytes = Vec::new();
    if key.modifiers.contains(KeyModifiers::ALT) {
        bytes.push(0x1b);
    }

    match key.code {
        KeyCode::Char(c) if key.modifiers.contains(KeyModifiers::CONTROL) => {
            bytes.push(control_byte(c)?);
        }
        KeyCode::Char(c) => {
            let mut encoded = [0; 4];
            bytes.extend_from_slice(c.encode_utf8(&mut encoded).as_bytes());
        }
        KeyCode::Enter => bytes.push(b'\r'),
        KeyCode::Backspace => bytes.push(0x7f),
        KeyCode::Esc => bytes.push(0x1b),
        KeyCode::Tab => bytes.push(b'\t'),
        KeyCode::BackTab => bytes.extend_from_slice(b"\x1b[Z"),
        KeyCode::Left => bytes.extend_from_slice(b"\x1b[D"),
        KeyCode::Right => bytes.extend_from_slice(b"\x1b[C"),
        KeyCode::Up => bytes.extend_from_slice(b"\x1b[A"),
        KeyCode::Down => bytes.extend_from_slice(b"\x1b[B"),
        KeyCode::Home => bytes.extend_from_slice(b"\x1b[H"),
        KeyCode::End => bytes.extend_from_slice(b"\x1b[F"),
        KeyCode::PageUp => bytes.extend_from_slice(b"\x1b[5~"),
        KeyCode::PageDown => bytes.extend_from_slice(b"\x1b[6~"),
        KeyCode::Delete => bytes.extend_from_slice(b"\x1b[3~"),
        KeyCode::Insert => bytes.extend_from_slice(b"\x1b[2~"),
        KeyCode::F(n) => bytes.extend_from_slice(function_key_bytes(n)?),
        _ => return None,
    }

    Some(bytes)
}

#[cfg(not(unix))]
fn control_byte(c: char) -> Option<u8> {
    let lower = c.to_ascii_lowercase();
    if lower.is_ascii_alphabetic() {
        Some((lower as u8) - b'a' + 1)
    } else {
        match c {
            '[' => Some(0x1b),
            '\\' => Some(0x1c),
            ']' => Some(0x1d),
            '^' => Some(0x1e),
            '_' => Some(0x1f),
            _ => None,
        }
    }
}

#[cfg(not(unix))]
fn function_key_bytes(n: u8) -> Option<&'static [u8]> {
    match n {
        1 => Some(b"\x1bOP"),
        2 => Some(b"\x1bOQ"),
        3 => Some(b"\x1bOR"),
        4 => Some(b"\x1bOS"),
        5 => Some(b"\x1b[15~"),
        6 => Some(b"\x1b[17~"),
        7 => Some(b"\x1b[18~"),
        8 => Some(b"\x1b[19~"),
        9 => Some(b"\x1b[20~"),
        10 => Some(b"\x1b[21~"),
        11 => Some(b"\x1b[23~"),
        12 => Some(b"\x1b[24~"),
        _ => None,
    }
}

#[cfg(unix)]
fn resize_child_if_needed(
    master: &(dyn portable_pty::MasterPty + Send),
    last_size: &mut Option<(u16, u16)>,
) {
    let Ok((cols, rows)) = terminal::size() else {
        return;
    };
    if last_size.is_some_and(|size| size == (cols, rows)) {
        return;
    }
    *last_size = Some((cols, rows));
    let _ = master.resize(PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    });
}
