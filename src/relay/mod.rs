//! Loopback relay for Codex lanes on the central provider.
//!
//! Codex retries a 429 or a "model at capacity" stop only when the server sends
//! retry advice. Without it the turn ends and the lane waits for a person. The
//! relay adds that advice and nothing else: it never retries by itself, never
//! changes the model or account, and never resumes a goal. When a failure
//! streak spends its budget, the relay passes the failure through unchanged
//! (and removes any upstream advice) so Codex stops and the board takes over.

pub mod cli;
mod evidence;
mod identity;
mod policy;
mod routing;
mod sanitize;
mod sse;
mod terminal;
mod watchdog;

pub use terminal::TerminalObserver;

pub(crate) use routing::{
    RouteProof, central_provider, configure as configure_central_route, preflight_configuration,
    preflight_route,
};

use std::{
    collections::BTreeMap,
    future::Future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use aes_gcm::aead::{OsRng, rand_core::RngCore};
use anyhow::{Context, Result, bail};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{DefaultBodyLimit, RawQuery, Request, State},
    http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::{Stream, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use crate::outcomes::{Outcomes, RequestOutcome, StopReport};
use policy::{Advice, Http429, Kind, Streaks};
use sanitize::{
    evidence_error_code, failure_detail, failure_kind, failure_retry_headers, http_failure_detail,
    normalized_type, partial_failure_event, retry_headers,
};
use sse::{
    MAX_PARTIAL_FAILURE_INSPECTION, PartialTypeScanner, contains_failure_marker, find_frame_end,
    frame_data, is_output, scan_event_type, scan_failure_code, scan_sse_event_name,
    upstream_event_secs, with_retry_advice, without_retry_advice,
};

/// The only remote upstream the relay forwards to.
const CHATGPT: &str = "https://chatgpt.com";
/// Only this path prefix is forwarded; the relay is not a general proxy.
const FORWARDED_PREFIX: &str = "/backend-api/codex/";
/// Lane-only header that labels metrics; it never leaves the host.
const ACCOUNT_CLASS_HEADER: &str = "x-codexctl-account-class";
/// A 429 body larger than this is not classified; it passes through without advice.
const MAX_429_BODY: usize = 64 * 1024;
/// Request bytes kept to read the model label. Codex writes `model` first.
const MODEL_PREFIX: usize = 4 * 1024;
/// Default listen address used by `codexctl relay` and the lane override.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:47631";
/// Rate limits stop after this so the board can move the account (M5).
pub const DEFAULT_RATE_BUDGET: Duration = Duration::from_secs(180);
/// Let Codex retry capacity in-request before considering account recovery.
pub const DEFAULT_OVERLOADED_BUDGET: Duration = Duration::from_secs(600);

type Log = Arc<dyn Fn(&str) + Send + Sync>;
/// kind, model, account class, outcome.
type MetricKey = (&'static str, String, &'static str, &'static str);
/// kind, stage, model, account class.
type StreamMetricKey = (&'static str, &'static str, String, &'static str);
const CENTRAL_EVENT_QUEUE_CAPACITY: usize = 256;
const CENTRAL_EVENT_SEND_TIMEOUT: Duration = Duration::from_millis(250);
const STREAM_FAILURE_LOG_LIMIT: u64 = 30;
const STREAM_FAILURE_LOG_WINDOW: Duration = Duration::from_secs(60);
const MAX_FAILURE_BODY: usize = 64 * 1024;
const MAX_PENDING_FRAME_BYTES: usize = 64 * 1024;
const MAX_HELD_FAILURE_BYTES: usize = 1024 * 1024;
const MAX_TYPE_COUNTS: usize = 64;
const HTTP_ERROR_PEEK_TIMEOUT: Duration = Duration::from_millis(50);
const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(300);

/// Relay settings. Build with [`RelayConfig::new`].
pub struct RelayConfig {
    upstream: String,
    rate_budget: Duration,
    overloaded_budget: Duration,
    idle_reset: Duration,
    read_timeout: Duration,
    log: Log,
    central: Option<CentralReporter>,
    evidence_dir: Option<std::path::PathBuf>,
    evidence_maintenance_interval: Duration,
    identity_root: std::path::PathBuf,
}

impl RelayConfig {
    /// Accepts `https://chatgpt.com` or a loopback `http://` origin (tests and
    /// local drills). Anything else is refused, so tokens reach no other host.
    pub fn new(upstream: &str) -> Result<Self> {
        let upstream = upstream.trim_end_matches('/');
        let allowed = upstream == CHATGPT
            || upstream
                .strip_prefix("http://127.0.0.1:")
                .is_some_and(|port| port.parse::<u16>().is_ok());
        if !allowed {
            bail!("relay upstream must be {CHATGPT} or http://127.0.0.1:<port>");
        }
        Ok(Self {
            upstream: upstream.to_owned(),
            rate_budget: DEFAULT_RATE_BUDGET,
            overloaded_budget: DEFAULT_OVERLOADED_BUDGET,
            idle_reset: policy::STREAK_IDLE,
            read_timeout: DEFAULT_READ_TIMEOUT,
            log: Arc::new(|line| eprintln!("{line}")),
            central: None,
            evidence_dir: None,
            evidence_maintenance_interval: evidence::DEFAULT_MAINTENANCE_INTERVAL,
            identity_root: crate::config::default_paths()?.codexctl_dir(),
        })
    }

    /// Sets the private codexctl store root used for listener identity.
    pub fn with_identity_root(mut self, root: impl Into<std::path::PathBuf>) -> Self {
        self.identity_root = root.into();
        self
    }

    /// Sets how long a 429 streak and a capacity streak may keep advising.
    pub fn with_budgets(mut self, rate: Duration, overloaded: Duration) -> Self {
        self.rate_budget = rate;
        self.overloaded_budget = overloaded;
        self
    }

    /// Sets how long a thread must stay idle past its advised retry time before
    /// the next request starts a fresh retry streak (default: 120 seconds).
    pub fn with_idle_reset(mut self, idle_reset: Duration) -> Self {
        self.idle_reset = idle_reset;
        self
    }

    /// Bounds each upstream read, not the total lifetime of an active stream.
    /// The default allows five minutes of silence between reads.
    pub fn with_read_timeout(mut self, timeout: Duration) -> Self {
        self.read_timeout = timeout;
        self
    }

    /// Retain bounded, sanitized request evidence for seven UTC days.
    pub fn with_evidence_dir(mut self, directory: impl Into<std::path::PathBuf>) -> Self {
        self.evidence_dir = Some(directory.into());
        self
    }

    /// Sets how often the background evidence worker prunes expired files
    /// (default: 60 seconds; clamped to at least 10 milliseconds).
    pub fn with_evidence_maintenance_interval(mut self, interval: Duration) -> Self {
        self.evidence_maintenance_interval = interval;
        self
    }

    /// Receives one JSON line per capacity event. The default is stderr.
    pub fn with_log(mut self, log: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.log = Arc::new(log);
        self
    }

    /// Reports bounded capacity events to an authenticated account server.
    pub fn with_central_reporter(mut self, server: &str, token: &str) -> Result<Self> {
        self.central = Some(CentralReporter::new(server, token)?);
        Ok(self)
    }

    pub(crate) fn with_active_central_reporter(mut self) -> Self {
        let connection = crate::central::remote::connection().ok().flatten();
        if let Some(connection) = connection {
            match crate::central::remote::secret(&connection)
                .and_then(|token| CentralReporter::new(&connection.server, &token))
            {
                Ok(reporter) => self.central = Some(reporter),
                Err(error) => eprintln!("relay central reporter disabled: {error:#}"),
            }
        }
        self
    }
}

#[derive(Clone)]
struct CentralReporter {
    endpoint: String,
    token: String,
    client: reqwest::Client,
}

enum CentralSendFailure {
    RateLimited,
    Failed,
}

impl CentralReporter {
    fn new(server: &str, token: &str) -> Result<Self> {
        let mut url = reqwest::Url::parse(server.trim_end_matches('/'))?;
        let host = url.host_str().context("central reporter needs a host")?;
        let loopback = host == "localhost"
            || host
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if !matches!(url.scheme(), "http" | "https") {
            bail!("central reporter needs an HTTP(S) server URL");
        }
        if url.scheme() == "http" && !loopback {
            bail!("central reporter requires HTTPS except for loopback tests");
        }
        url.set_path(&format!(
            "{}/v1/relay/capacity-events",
            url.path().trim_end_matches('/')
        ));
        Ok(Self {
            endpoint: url.to_string(),
            token: token.to_owned(),
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_millis(100))
                .build()
                .context("could not build central reporter client")?,
        })
    }

    async fn send(&self, event: &CentralEvent) -> std::result::Result<(), CentralSendFailure> {
        let response = tokio::time::timeout(
            CENTRAL_EVENT_SEND_TIMEOUT,
            self.client
                .post(&self.endpoint)
                .bearer_auth(&self.token)
                .json(event)
                .send(),
        )
        .await
        .map_err(|_| CentralSendFailure::Failed)?
        .map_err(|_| CentralSendFailure::Failed)?;
        if response.status().is_success() {
            Ok(())
        } else if response.status() == StatusCode::TOO_MANY_REQUESTS {
            Err(CentralSendFailure::RateLimited)
        } else {
            Err(CentralSendFailure::Failed)
        }
    }
}

#[derive(Serialize)]
struct CapacityEvent {
    kind: String,
    model: String,
    account_class: String,
    outcome: String,
}

#[derive(Serialize)]
#[serde(untagged)]
enum CentralEvent {
    AccountCapacity(crate::central::capacity::Report),
    Capacity(CapacityEvent),
    Stop(StopReport),
}

#[derive(Clone)]
struct Relay {
    upstream: Arc<str>,
    client: reqwest::Client,
    streaks: Arc<Mutex<Streaks>>,
    counts: Arc<Mutex<BTreeMap<MetricKey, u64>>>,
    stream_failures: Arc<Mutex<BTreeMap<StreamMetricKey, u64>>>,
    open_streams: Arc<AtomicU64>,
    stream_log: Arc<Mutex<StreamFailureLogState>>,
    log: Log,
    central_events: Option<mpsc::Sender<CentralEvent>>,
    central_dropped: Arc<Mutex<BTreeMap<&'static str, u64>>>,
    evidence: evidence::Evidence,
    outcomes: Outcomes,
    terminal: Arc<Mutex<terminal::Pending>>,
}

struct OpenStream(Arc<AtomicU64>);

impl OpenStream {
    fn new(count: Arc<AtomicU64>) -> Self {
        count.fetch_add(1, Ordering::Relaxed);
        Self(count)
    }
}

impl Drop for OpenStream {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct StreamFailureLogState {
    window_start: Instant,
    emitted: u64,
    suppressed: u64,
}

struct StreamFailureContext<'a> {
    advised: bool,
    event: Option<&'a Value>,
    request_id: Option<&'a str>,
    http_status: Option<u16>,
    body: Option<&'a Value>,
}

impl StreamFailureLogState {
    fn new() -> Self {
        Self {
            window_start: Instant::now(),
            emitted: 0,
            suppressed: 0,
        }
    }
}

/// Serves until `shutdown` completes, then drains open responses.
/// Refuses a listener that is not on a loopback address.
pub async fn serve(
    listener: tokio::net::TcpListener,
    config: RelayConfig,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let address = listener.local_addr()?;
    if !address.ip().is_loopback() {
        bail!("relay binds only to loopback, not {address}");
    }
    let identity = Arc::new(identity::Identity::open(&config.identity_root, address)?);
    // An active Responses stream may run for many minutes. Bound silence on
    // each read without imposing an overall request deadline.
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(config.read_timeout)
        .build()
        .context("could not build relay HTTP client")?;
    let central_dropped = Arc::new(Mutex::new(BTreeMap::new()));
    let (central_events, central_worker) = if let Some(reporter) = config.central {
        let (sender, mut receiver) = mpsc::channel(CENTRAL_EVENT_QUEUE_CAPACITY);
        let dropped = central_dropped.clone();
        let worker = tokio::spawn(async move {
            while let Some(event) = receiver.recv().await {
                let reason = match reporter.send(&event).await {
                    Ok(()) => continue,
                    Err(CentralSendFailure::RateLimited) => "rate_limited",
                    Err(CentralSendFailure::Failed) => "send_failed",
                };
                {
                    *dropped
                        .lock()
                        .expect("central drop metric lock")
                        .entry(reason)
                        .or_default() += 1;
                }
            }
        });
        (Some(sender), Some(worker))
    } else {
        (None, None)
    };
    let (evidence, evidence_worker) =
        evidence::Evidence::start(config.evidence_dir, config.evidence_maintenance_interval)?;
    let open_streams = Arc::new(AtomicU64::new(0));
    let _watchdog = watchdog::Watchdog::start(
        config.identity_root.join("relay/diag"),
        config.log.clone(),
        open_streams.clone(),
    )?;
    let relay = Relay {
        upstream: config.upstream.into(),
        client,
        streaks: Arc::new(Mutex::new(
            Streaks::new(config.rate_budget, config.overloaded_budget)
                .with_idle_reset(config.idle_reset),
        )),
        counts: Arc::default(),
        stream_failures: Arc::default(),
        open_streams,
        stream_log: Arc::new(Mutex::new(StreamFailureLogState::new())),
        log: config.log,
        central_events,
        central_dropped,
        evidence,
        outcomes: Outcomes::with_report_root(config.identity_root.clone()),
        terminal: Arc::default(),
    };
    let suppression_relay = relay.clone();
    let suppression_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            suppression_relay.flush_suppression_summary();
        }
    });
    let receipt_identity = identity.clone();
    let app = Router::new()
        .route(
            "/healthz",
            get(move |RawQuery(query): RawQuery| {
                let identity = identity.clone();
                async move { identity.health(query.as_deref()) }
            }),
        )
        .route("/metrics", get(metrics))
        .route(
            "/v1/terminal-capacity",
            post(
                move |State(relay): State<Relay>, headers: HeaderMap, body: Bytes| {
                    let identity = receipt_identity.clone();
                    async move { terminal::accept(&relay, &identity, &headers, &body) }
                },
            )
            .layer(DefaultBodyLimit::max(512)),
        )
        .fallback(forward)
        .layer(DefaultBodyLimit::disable())
        .with_state(relay);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await
        .context("relay stopped")?;
    suppression_task.abort();
    let _ = suppression_task.await;
    if let Some(mut worker) = evidence_worker
        && tokio::time::timeout(Duration::from_secs(2), &mut worker)
            .await
            .is_err()
    {
        worker.abort();
        let _ = worker.await;
    }
    if let Some(worker) = central_worker {
        // Capacity reporting is best effort. Do not hold relay shutdown on a
        // slow or unreachable central server while draining the queue.
        worker.abort();
        let _ = worker.await;
    }
    Ok(())
}

#[derive(Clone)]
struct Labels {
    capacity_id: String,
    capacity_observed: Arc<OnceLock<i64>>,
    thread: String,
    route: &'static str,
    model: String,
    account_class: &'static str,
    account_alias: Option<String>,
    launch_id: Option<String>,
    turn_id: Option<String>,
    terminal_request: bool,
}

async fn forward(State(relay): State<Relay>, request: Request) -> Response {
    let requested_at = Instant::now();
    let path = request
        .uri()
        .path_and_query()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_default();
    let is_responses = path.split_once('?').map_or(path.as_str(), |(path, _)| path)
        == "/backend-api/codex/responses";
    if !path.starts_with(FORWARDED_PREFIX) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let open_stream = OpenStream::new(relay.open_streams.clone());
    let (parts, body) = request.into_parts();
    let thread = header_str(&parts.headers, "thread-id")
        .or_else(|| header_str(&parts.headers, "session-id"))
        .unwrap_or("unknown")
        .to_owned();
    let guard = (parts.method == Method::POST)
        .then(|| policy::RequestGuard::new(&relay.streaks, &thread, requested_at));
    // Stream the request; keep only a bounded prefix for the model label.
    let mut body = body.into_data_stream();
    let mut head: Vec<Bytes> = Vec::new();
    let mut head_len = 0;
    while head_len < MODEL_PREFIX {
        match body.next().await {
            Some(Ok(chunk)) => {
                head_len += chunk.len();
                head.push(chunk);
            }
            Some(Err(_)) => return StatusCode::BAD_REQUEST.into_response(),
            None => break,
        }
    }
    let prefix = head.concat();
    let turn_metadata = header_str(&parts.headers, "x-codex-turn-metadata")
        .filter(|v| v.len() <= 4096)
        .and_then(|v| serde_json::from_str::<Value>(v).ok());
    let terminal_request = is_responses
        && parts.method == Method::POST
        && turn_metadata
            .as_ref()
            .is_none_or(|v| v["request_kind"] == "turn" && v["thread_source"] == "user");
    let mut capacity_id_bytes = [0u8; 32];
    OsRng.fill_bytes(&mut capacity_id_bytes);
    let labels = Labels {
        capacity_observed: Arc::new(OnceLock::new()),
        capacity_id: capacity_id_bytes
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect(),
        route: if is_responses {
            "/backend-api/codex/responses"
        } else {
            "/backend-api/codex/*"
        },
        turn_id: turn_metadata
            .as_ref()
            .and_then(|v| v["turn_id"].as_str())
            .filter(|v| terminal::valid_id(v))
            .map(str::to_owned),
        terminal_request,
        launch_id: header_str(&parts.headers, "x-codexctl-launch-id")
            .filter(|v| terminal::valid_id(v))
            .map(str::to_owned),
        account_alias: header_str(&parts.headers, "x-codexctl-account-alias")
            .and_then(capacity_alias),
        thread,
        model: relay.model_label(&parts.headers, &prefix[..prefix.len().min(MODEL_PREFIX)]),
        account_class: match header_str(&parts.headers, ACCOUNT_CLASS_HEADER) {
            Some("included") => "included",
            Some("credit") => "credit",
            _ => "unknown",
        },
    };
    let mut headers = parts.headers;
    // Content-Length stays: the streamed body is byte for byte the same.
    for name in [
        "host",
        "connection",
        "transfer-encoding",
        ACCOUNT_CLASS_HEADER,
        "x-codexctl-account-alias",
        "x-codexctl-launch-id",
    ] {
        headers.remove(name);
    }
    // The relay reads event frames, so ask for an uncompressed stream.
    headers.remove("accept-encoding");
    let upstream = relay
        .client
        .request(parts.method.clone(), format!("{}{path}", relay.upstream))
        .headers(headers)
        .body(reqwest::Body::wrap_stream(
            futures::stream::iter(head.into_iter().map(Ok)).chain(body),
        ))
        .send()
        .await;
    let upstream = match upstream {
        Ok(upstream) => upstream,
        Err(_) => return StatusCode::BAD_GATEWAY.into_response(),
    };
    let status = upstream.status();
    if labels.terminal_request && !status.is_server_error() {
        relay
            .terminal
            .lock()
            .expect("terminal receipt lock")
            .clear(&labels);
    }
    let headers_at = Instant::now();
    let mut headers = upstream.headers().clone();
    for name in ["connection", "transfer-encoding"] {
        headers.remove(name);
    }
    let request_id = header_str(&headers, "x-request-id").map(str::to_owned);
    relay.evidence.observe(evidence::Metadata {
        status: status.as_u16(),
        retry_headers: retry_headers(&headers),
        model: &labels.model,
        account_alias: labels.account_alias.as_deref(),
        account_class: labels.account_class,
        request_id: request_id.as_deref(),
        observation: evidence::Observation::Headers,
    });
    let response = if status == StatusCode::TOO_MANY_REQUESTS && parts.method == Method::POST {
        relay
            .rate_limited(upstream, headers, labels, request_id)
            .await
    } else if (status.is_client_error() || status.is_server_error()) && is_responses {
        relay
            .http_error(upstream, headers, labels, request_id, status, headers_at)
            .await
    } else {
        let is_stream = status.is_success()
            && header_str(&headers, "content-type")
                .is_some_and(|t| t.starts_with("text/event-stream"))
            && headers.get("content-encoding").is_none();
        let mut builder = Response::builder().status(status);
        if is_stream {
            headers.remove("content-length");
            let frame_headers = headers.clone();
            *builder.headers_mut().expect("fresh builder") = headers;
            let frames = FrameRewriter::new(
                relay,
                labels,
                request_id,
                frame_headers,
                headers_at,
                is_responses,
                status.as_u16(),
            );
            builder
                .body(Body::from_stream(frames.wrap(upstream.bytes_stream())))
                .expect("valid response parts")
        } else {
            *builder.headers_mut().expect("fresh builder") = headers;
            builder
                .body(Body::from_stream(upstream.bytes_stream()))
                .expect("valid response parts")
        }
    };
    let (parts, body) = response.into_parts();
    let body = futures::stream::unfold(
        (body.into_data_stream(), guard, open_stream),
        |(mut body, guard, open_stream)| async move {
            body.next()
                .await
                .map(|chunk| (chunk, (body, guard, open_stream)))
        },
    );
    Response::from_parts(parts, Body::from_stream(body))
}

impl Relay {
    fn account_capacity(
        &self,
        labels: &Labels,
        outcome: crate::central::capacity::Outcome,
        request_id: Option<&str>,
    ) {
        if !labels.terminal_request || !crate::RELAY_KNOWN_MODELS.contains(&labels.model.as_str()) {
            return;
        }
        let Some(alias) = &labels.account_alias else {
            return;
        };
        let event = crate::central::capacity::Evidence {
            alias: alias.clone(),
            model: labels.model.clone(),
            event_id: request_id
                .filter(|id| crate::central::capacity::valid_event_id(id))
                .unwrap_or(&labels.capacity_id)
                .to_owned(),
            outcome,
            session_id: Some(labels.thread.clone()),
            observed_at: Some(
                if outcome == crate::central::capacity::Outcome::Overloaded {
                    *labels
                        .capacity_observed
                        .get_or_init(|| chrono::Utc::now().timestamp())
                } else {
                    chrono::Utc::now().timestamp()
                },
            ),
            identity: None,
        };
        if event.validate().is_ok() {
            self.send_central(CentralEvent::AccountCapacity(
                crate::central::capacity::Report {
                    account_capacity: event,
                },
            ));
        }
    }

    fn lane_stop(
        &self,
        report: StopReport,
        labels: &Labels,
        request_id: Option<&str>,
        status: u16,
    ) {
        if report.lane_stop == crate::outcomes::StopReason::Capacity {
            self.account_capacity(
                labels,
                crate::central::capacity::Outcome::Terminal,
                request_id,
            );
        }
        let report = report.with_request(labels.account_alias.as_deref(), labels.route, request_id);
        // An already-counted terminal capacity response needs no second
        // confirmation, including HTTP retries without native turn metadata.
        if report.lane_stop == crate::outcomes::StopReason::Capacity {
            self.terminal
                .lock()
                .expect("terminal receipt lock")
                .counted(labels);
        }
        self.evidence.observe(evidence::Metadata {
            status,
            retry_headers: BTreeMap::new(),
            model: &labels.model,
            account_alias: labels.account_alias.as_deref(),
            account_class: labels.account_class,
            request_id,
            observation: evidence::Observation::LaneStop(report.lane_stop),
        });
        self.log_stream_failure(json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "component": "codexctl-relay",
            "outcome": "lane_stop",
            "reason": report.lane_stop,
            "request_id": request_id,
            "account_alias": labels.account_alias,
        }));
        self.send_central(CentralEvent::Stop(report));
    }

    fn send_central(&self, report: CentralEvent) {
        let reason = match &self.central_events {
            Some(sender) => match sender.try_send(report) {
                Ok(()) => return,
                Err(TrySendError::Full(_)) => "queue_full",
                Err(TrySendError::Closed(_)) => "connection_closed",
            },
            None => "no_connection",
        };
        *self
            .central_dropped
            .lock()
            .expect("central drop metric lock")
            .entry(reason)
            .or_default() += 1;
    }

    async fn http_error(
        &self,
        upstream: reqwest::Response,
        mut headers: HeaderMap,
        labels: Labels,
        request_id: Option<String>,
        status: StatusCode,
        headers_at: Instant,
    ) -> Response {
        let mut rest = upstream.bytes_stream();
        let peek_until = Instant::now() + HTTP_ERROR_PEEK_TIMEOUT;
        let mut head = Vec::new();
        let mut prefix = Vec::new();
        let mut read_error = None;
        let mut error = None;
        while prefix.len() <= MAX_FAILURE_BODY {
            let remaining = peek_until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match tokio::time::timeout(remaining, rest.next()).await {
                Ok(Some(Ok(chunk))) => {
                    if prefix.len() <= MAX_FAILURE_BODY {
                        let take = (MAX_FAILURE_BODY + 1 - prefix.len()).min(chunk.len());
                        prefix.extend_from_slice(&chunk[..take]);
                    }
                    head.push(chunk);
                    if prefix.len() <= MAX_FAILURE_BODY {
                        error = serde_json::from_slice::<Value>(&prefix).ok();
                    }
                    if error.is_some() || prefix.len() > MAX_FAILURE_BODY {
                        break;
                    }
                }
                Ok(Some(Err(error_value))) => {
                    read_error = Some(error_value.to_string());
                    break;
                }
                Ok(None) | Err(_) => break,
            }
        }
        let trace = StreamTrace::new(headers_at);
        if error.as_ref().and_then(evidence_error_code) == Some("server_is_overloaded") {
            self.account_capacity(
                &labels,
                crate::central::capacity::Outcome::Overloaded,
                request_id.as_deref(),
            );
        }
        self.terminal
            .lock()
            .expect("terminal receipt lock")
            .observe(
                &labels,
                status.as_u16(),
                error.as_ref().and_then(evidence_error_code),
                request_id.as_deref(),
            );
        if let Some(report) = self.outcomes.request().terminal(
            status.as_u16(),
            error.as_ref().and_then(evidence_error_code),
            false,
        ) {
            self.lane_stop(report, &labels, request_id.as_deref(), status.as_u16());
        }
        self.stream_failure(
            &trace,
            &labels,
            "http_error",
            &headers,
            StreamFailureContext {
                advised: false,
                event: None,
                request_id: request_id.as_deref(),
                http_status: Some(status.as_u16()),
                body: error.as_ref(),
            },
        );
        if read_error.is_some() {
            headers.remove("content-length");
        }
        let mut response = Response::builder().status(status);
        *response.headers_mut().expect("fresh builder") = headers;
        let body: std::pin::Pin<
            Box<dyn Stream<Item = std::result::Result<Bytes, std::io::Error>> + Send>,
        > = if let Some(message) = read_error {
            Box::pin(
                futures::stream::iter(head.into_iter().map(Ok)).chain(futures::stream::once(
                    async move { Err(std::io::Error::other(message)) },
                )),
            )
        } else {
            Box::pin(futures::stream::iter(head.into_iter().map(Ok)).chain(
                rest.map(|result| result.map_err(|error| std::io::Error::other(error.to_string()))),
            ))
        };
        response
            .body(Body::from_stream(body))
            .expect("valid response parts")
    }

    fn stream_failure(
        &self,
        trace: &StreamTrace,
        labels: &Labels,
        kind: &'static str,
        headers: &HeaderMap,
        context: StreamFailureContext<'_>,
    ) {
        let stage = if trace.first_output.is_some() {
            "after_output"
        } else {
            "pre_output"
        };
        *self
            .stream_failures
            .lock()
            .expect("stream failure metric lock")
            .entry((kind, stage, labels.model.clone(), labels.account_class))
            .or_default() += 1;
        let line = json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "component": "codexctl-relay",
            "kind": kind,
            "outcome": "stream_failure",
            "stage": stage,
            "advised": context.advised,
            "model": labels.model,
            "account_class": labels.account_class,
            "thread_id": labels.thread,
            "request_id": context.request_id,
            "cf_ray": header_str(headers, "cf-ray"),
            "x_oai_request_id": header_str(headers, "x-oai-request-id"),
            "ms_to_failure": trace.started.elapsed().as_millis() as u64,
            "ms_to_first_output": trace.first_output.map(|time| time.duration_since(trace.started).as_millis() as u64),
            "types": trace.types_json(),
            "truncated": trace.truncated,
            "failure": context.event.map(failure_detail).or_else(|| context.body.map(http_failure_detail)),
            "http_status": context.http_status,
            "account_alias": labels.account_alias,
            "retry_headers": failure_retry_headers(headers, context.event),
        });
        self.evidence.observe(evidence::Metadata {
            status: context.http_status.unwrap_or(200),
            retry_headers: failure_retry_headers(headers, context.event),
            model: &labels.model,
            account_alias: labels.account_alias.as_deref(),
            account_class: labels.account_class,
            request_id: context.request_id,
            observation: evidence::Observation::Failure {
                error_code: context.event.or(context.body).and_then(evidence_error_code),
                rate_429: None,
            },
        });
        self.log_stream_failure(line);
    }

    fn log_stream_failure(&self, line: Value) {
        self.flush_suppression_summary();
        let mut limiter = self.stream_log.lock().expect("stream log lock");
        if limiter.emitted < STREAM_FAILURE_LOG_LIMIT {
            limiter.emitted += 1;
            (self.log)(&line.to_string());
        } else {
            limiter.suppressed += 1;
        }
    }

    fn flush_suppression_summary(&self) {
        let suppressed = {
            let mut limiter = self.stream_log.lock().expect("stream log lock");
            if limiter.window_start.elapsed() < STREAM_FAILURE_LOG_WINDOW {
                return;
            }
            let suppressed = limiter.suppressed;
            limiter.window_start = Instant::now();
            limiter.emitted = 0;
            limiter.suppressed = 0;
            suppressed
        };
        if suppressed > 0 {
            (self.log)(
                &json!({
                    "ts": chrono::Utc::now().to_rfc3339(),
                    "component": "codexctl-relay",
                    "outcome": "stream_failure",
                    "suppressed": suppressed,
                })
                .to_string(),
            );
        }
    }

    async fn rate_limited(
        &self,
        upstream: reqwest::Response,
        mut headers: HeaderMap,
        labels: Labels,
        request_id: Option<String>,
    ) -> Response {
        // Read at most MAX_429_BODY; a longer body streams on unread.
        let mut rest = upstream.bytes_stream();
        let mut head: Vec<Bytes> = Vec::new();
        let mut head_len = 0;
        let mut oversized = false;
        while let Some(chunk) = rest.next().await {
            let Ok(chunk) = chunk else {
                return StatusCode::BAD_GATEWAY.into_response();
            };
            head_len += chunk.len();
            head.push(chunk);
            if head_len > MAX_429_BODY {
                oversized = true;
                break;
            }
        }
        // An unclassified body may be a usage or billing stop, so it gets no
        // advice and reaches Codex unchanged.
        let class = if oversized {
            Http429::Terminal
        } else {
            policy::classify_429(&head.concat())
        };
        let body = (!oversized)
            .then(|| serde_json::from_slice::<Value>(&head.concat()).ok())
            .flatten();
        self.evidence.observe(evidence::Metadata {
            status: 429,
            retry_headers: retry_headers(&headers),
            model: &labels.model,
            account_alias: labels.account_alias.as_deref(),
            account_class: labels.account_class,
            request_id: request_id.as_deref(),
            observation: evidence::Observation::Failure {
                error_code: body.as_ref().and_then(evidence_error_code),
                rate_429: Some(class == Http429::Rate),
            },
        });
        let mut retrying = false;
        match class {
            Http429::Terminal => {
                // Codex stops on this; the next request is a resume.
                self.streaks
                    .lock()
                    .expect("streak lock")
                    .end(&labels.thread);
                self.event(
                    Kind::Rate429,
                    &labels,
                    "terminal_passthrough",
                    None,
                    request_id.as_deref(),
                );
            }
            Http429::Rate => {
                // Numeric upstream advice is the delay Codex will use, so it
                // counts against the budget. Other forms are replaced.
                let upstream_secs = header_str(&headers, "retry-after")
                    .and_then(|value| value.trim().parse::<u64>().ok());
                match self.failure(Kind::Rate429, &labels, request_id.as_deref(), upstream_secs) {
                    Some(secs) => {
                        retrying = true;
                        headers.insert("retry-after", HeaderValue::from(secs));
                    }
                    None => {
                        headers.remove("retry-after");
                    }
                }
            }
        }
        if let Some(report) = self.outcomes.request().terminal(
            429,
            body.as_ref().and_then(evidence_error_code),
            retrying,
        ) {
            self.lane_stop(report, &labels, request_id.as_deref(), 429);
        }
        let mut response = Response::builder().status(StatusCode::TOO_MANY_REQUESTS);
        *response.headers_mut().expect("fresh builder") = headers;
        let body = futures::stream::iter(head.into_iter().map(Ok)).chain(rest);
        response
            .body(Body::from_stream(body))
            .expect("valid response parts")
    }

    /// Records one failure. Returns the advised delay, or `None` when the
    /// streak is exhausted and Codex must stop.
    fn failure(
        &self,
        kind: Kind,
        labels: &Labels,
        request_id: Option<&str>,
        upstream_secs: Option<u64>,
    ) -> Option<u64> {
        if matches!(kind, Kind::Overloaded) {
            self.account_capacity(
                labels,
                crate::central::capacity::Outcome::Overloaded,
                request_id,
            );
        }
        let advice = {
            let mut streaks = self.streaks.lock().expect("streak lock");
            streaks.failure(&labels.thread, kind, Instant::now(), upstream_secs)
        };
        match advice {
            Advice::RetryAfter { secs, attempt } => {
                self.event(
                    kind,
                    labels,
                    "advised",
                    Some((attempt, Some(secs))),
                    request_id,
                );
                Some(secs)
            }
            Advice::Exhausted { attempt } => {
                self.event(kind, labels, "exhausted", Some((attempt, None)), request_id);
                None
            }
        }
    }

    fn success(&self, labels: &Labels) {
        self.account_capacity(labels, crate::central::capacity::Outcome::Completed, None);
        let recovered = self
            .streaks
            .lock()
            .expect("streak lock")
            .success(&labels.thread);
        if let Some(recovered) = recovered {
            self.event(
                recovered.kind,
                labels,
                "recovered",
                Some((recovered.attempts, None)),
                None,
            );
        }
    }

    fn event(
        &self,
        kind: Kind,
        labels: &Labels,
        outcome: &'static str,
        attempt: Option<(u32, Option<u64>)>,
        request_id: Option<&str>,
    ) {
        *self
            .counts
            .lock()
            .expect("metric lock")
            .entry((
                kind.label(),
                labels.model.clone(),
                labels.account_class,
                outcome,
            ))
            .or_default() += 1;
        if outcome != "advised" {
            let report = CapacityEvent {
                kind: kind.label().into(),
                model: labels.model.clone(),
                account_class: labels.account_class.into(),
                outcome: outcome.into(),
            };
            self.send_central(CentralEvent::Capacity(report));
        }
        let line = json!({
            "ts": chrono::Utc::now().to_rfc3339(),
            "component": "codexctl-relay",
            "kind": kind.label(),
            "outcome": outcome,
            "model": labels.model,
            "account_class": labels.account_class,
            "thread_id": labels.thread,
            "attempt": attempt.map(|(attempt, _)| attempt),
            "retry_after_s": attempt.and_then(|(_, secs)| secs),
            "request_id": request_id,
        });
        (self.log)(&line.to_string());
    }

    /// A bounded model label from the fixed central allowlist, else `other`.
    fn model_label(&self, headers: &HeaderMap, prefix: &[u8]) -> String {
        static MODEL: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
        let pattern = MODEL.get_or_init(|| {
            regex::bytes::Regex::new(r#""model"\s*:\s*"([^"]{1,40})""#).expect("valid regex")
        });
        let model = (headers.get("content-encoding").is_none())
            .then(|| pattern.captures(prefix))
            .flatten()
            .and_then(|captures| String::from_utf8(captures[1].to_vec()).ok())
            .filter(|model| {
                model.starts_with("gpt-")
                    && model.len() <= 40
                    && model.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-'
                    })
            });
        model
            .filter(|model| crate::RELAY_KNOWN_MODELS.contains(&model.as_str()))
            .unwrap_or_else(|| "other".into())
    }
}

struct StreamTrace {
    started: Instant,
    first_output: Option<Instant>,
    types: Vec<(String, u64)>,
    counts: BTreeMap<String, u64>,
    truncated: bool,
    terminal: bool,
    failure_recorded: bool,
}

impl StreamTrace {
    fn new(started: Instant) -> Self {
        Self {
            started,
            first_output: None,
            types: Vec::new(),
            counts: BTreeMap::new(),
            truncated: false,
            terminal: false,
            failure_recorded: false,
        }
    }

    fn record_type(&mut self, kind: &str, now: Instant) {
        let kind = normalized_type(kind);
        if let Some(count) = self.counts.get_mut(&kind) {
            *count += 1;
        } else if self.counts.len() < MAX_TYPE_COUNTS {
            self.counts.insert(kind.clone(), 1);
        }
        if self.types.last().is_some_and(|(last, _)| last == &kind) {
            self.types.last_mut().expect("last type exists").1 += 1;
        } else if self.types.len() < 32 {
            self.types.push((kind.clone(), 1));
        } else {
            self.truncated = true;
        }
        if is_output(kind.as_str()) && self.first_output.is_none() {
            self.first_output = Some(now);
        }
        if matches!(
            kind.as_str(),
            "response.completed" | "response.failed" | "response.incomplete" | "error"
        ) {
            self.terminal = true;
        }
    }

    fn types_json(&self) -> Value {
        Value::Array(
            self.types
                .iter()
                .map(|(kind, count)| json!([kind, count]))
                .collect(),
        )
    }
}

/// Adds capacity advice while retaining output already delivered.
/// The relay never replays a request; Codex owns retry and prior output.
struct FrameRewriter {
    relay: Relay,
    outcome: RequestOutcome,
    labels: Labels,
    request_id: Option<String>,
    headers: HeaderMap,
    pending: Vec<u8>,
    forwarded: usize,
    partial_scanner: PartialTypeScanner,
    partial_scanned: usize,
    frame_search_start: usize,
    is_responses: bool,
    trace: StreamTrace,
    http_status: u16,
    pending_kind: Option<String>,
    failure_frame_truncated: bool,
}

impl FrameRewriter {
    fn new(
        relay: Relay,
        labels: Labels,
        request_id: Option<String>,
        headers: HeaderMap,
        headers_at: Instant,
        is_responses: bool,
        http_status: u16,
    ) -> Self {
        Self {
            outcome: relay.outcomes.request(),
            relay,
            labels,
            request_id,
            headers,
            pending: Vec::new(),
            forwarded: 0,
            partial_scanner: PartialTypeScanner::default(),
            partial_scanned: 0,
            frame_search_start: 0,
            is_responses,
            trace: StreamTrace::new(headers_at),
            http_status,
            pending_kind: None,
            failure_frame_truncated: false,
        }
    }

    /// Dropping the returned stream (the client left) drops the upstream
    /// response, which closes the upstream connection.
    fn wrap(
        self,
        upstream: impl Stream<Item = reqwest::Result<Bytes>> + Send + 'static,
    ) -> impl Stream<Item = std::io::Result<Bytes>> + Send + 'static {
        futures::stream::unfold(
            (Box::pin(upstream), self, false),
            |(mut upstream, mut frames, done)| async move {
                if done {
                    return None;
                }
                loop {
                    match upstream.next().await {
                        Some(Ok(chunk)) => {
                            let out = frames.push(&chunk);
                            if !out.is_empty() {
                                return Some((Ok(Bytes::from(out)), (upstream, frames, false)));
                            }
                        }
                        Some(Err(error)) => {
                            frames.finish_truncated();
                            return Some((
                                Err(std::io::Error::other(error)),
                                (upstream, frames, true),
                            ));
                        }
                        None => {
                            let rest = frames.finish_eof();
                            if !rest.is_empty() {
                                return Some((Ok(Bytes::from(rest)), (upstream, frames, true)));
                            }
                            return None;
                        }
                    }
                }
            },
        )
    }

    /// Returns the bytes ready to send. Whole frames are inspected throughout
    /// the stream; only trigger frames are parsed after output starts.
    fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let Some(end) = find_frame_end(&self.pending[self.frame_search_start..])
                .map(|end| end + self.frame_search_start)
            else {
                self.frame_search_start = self.pending.len().saturating_sub(3);
                self.scan_partial_pending();
                if self.pending_kind.is_none() {
                    self.pending_kind = scan_sse_event_name(&self.pending);
                }
                break;
            };
            self.scan_partial_pending_until(end);
            let mut frame: Vec<u8> = self.pending.drain(..end).collect();
            self.frame_search_start = 0;
            self.partial_scanned = self.partial_scanned.saturating_sub(end);
            let hinted_kind = self.partial_scanner.take_hint();
            let hinted_code = self.partial_scanner.code.take();
            if self.failure_frame_truncated
                || (frame.len() > MAX_HELD_FAILURE_BYTES
                    && hinted_kind
                        .as_deref()
                        .or(self.pending_kind.as_deref())
                        .is_none_or(|kind| {
                            matches!(kind, "response.failed" | "error" | "response.incomplete")
                        }))
            {
                let mut event = partial_failure_event(
                    "response.failed",
                    hinted_code
                        .clone()
                        .or_else(|| Some("relay_frame_too_large".into())),
                );
                event["response"]["error"]["headers"] = json!(self.partial_scanner.retry_headers);
                frame = format!("event: response.failed\ndata: {event}\n\n").into_bytes();
                self.failure_frame_truncated = false;
                self.trace.truncated = true;
            }
            self.partial_scanner.reset();
            let forwarded = self.forwarded.min(end);
            self.forwarded = self.forwarded.saturating_sub(end);
            let output = self.frame(frame, hinted_kind, hinted_code);
            self.pending_kind = None;
            if forwarded < output.len() {
                out.extend_from_slice(&output[forwarded..]);
            }
        }
        // Output fragments may stream promptly. A possible failure is held
        // until classified so its advice can be changed before it is forwarded.
        let kind = self
            .partial_scanner
            .hint
            .as_deref()
            .map(str::to_owned)
            .or_else(|| self.pending_kind.clone())
            .or_else(|| scan_sse_event_name(&self.pending));
        let ordinary = !self.failure_frame_truncated
            && kind.as_deref().is_some_and(|kind| {
                !matches!(kind, "response.failed" | "error" | "response.incomplete")
            });
        if ordinary {
            out.extend_from_slice(&self.pending[self.forwarded..]);
            self.forwarded = self.pending.len();
        }
        if ordinary && self.pending.len() > MAX_PENDING_FRAME_BYTES {
            self.scan_partial_pending();
            let flush = self.pending.len() - MAX_PENDING_FRAME_BYTES;
            if self.forwarded < flush {
                out.extend_from_slice(&self.pending[self.forwarded..flush]);
                self.forwarded = flush;
            }
            self.pending.drain(..flush);
            self.forwarded = self.forwarded.saturating_sub(flush);
            self.partial_scanned = self.partial_scanned.saturating_sub(flush);
            self.frame_search_start = self.frame_search_start.saturating_sub(flush);
        } else if !ordinary && self.pending.len() > MAX_HELD_FAILURE_BYTES {
            // Never forward a failure prefix: advice may precede a late code.
            // Keep only delimiter lookbehind and bounded metadata. No disk spool.
            let discard = self.pending.len().saturating_sub(4);
            self.pending.drain(..discard);
            self.forwarded = self.forwarded.saturating_sub(discard);
            self.partial_scanned = self.partial_scanned.saturating_sub(discard);
            self.frame_search_start = self.frame_search_start.saturating_sub(discard);
            self.failure_frame_truncated = true;
        }
        out
    }

    fn scan_partial_pending(&mut self) {
        self.scan_partial_pending_until(self.pending.len());
    }

    fn scan_partial_pending_until(&mut self, end: usize) {
        if self.partial_scanned < end {
            self.partial_scanner
                .feed(&self.pending[self.partial_scanned..end]);
            self.partial_scanned = end;
        }
    }

    fn finish_truncated(&mut self) {
        if !self.is_responses {
            return;
        }
        if !self.trace.terminal && !self.trace.failure_recorded {
            self.trace.failure_recorded = true;
            self.trace.terminal = true;
            self.relay.stream_failure(
                &self.trace,
                &self.labels,
                "truncated",
                &self.headers,
                StreamFailureContext {
                    advised: false,
                    event: None,
                    request_id: self.request_id.as_deref(),
                    http_status: Some(self.http_status),
                    body: None,
                },
            );
        }
    }

    fn finish_eof(&mut self) -> Vec<u8> {
        let rest = if self.failure_frame_truncated {
            let code = self
                .partial_scanner
                .code
                .take()
                .or_else(|| Some("relay_frame_too_large".into()));
            let mut event = partial_failure_event("response.failed", code.clone());
            event["response"]["error"]["headers"] = json!(self.partial_scanner.retry_headers);
            self.trace.truncated = true;
            self.frame(
                format!("event: response.failed\ndata: {event}\n\n").into_bytes(),
                Some("response.failed".into()),
                code,
            )
        } else {
            self.finish_truncated();
            self.pending[self.forwarded..].to_vec()
        };
        self.pending.clear();
        self.forwarded = 0;
        rest
    }

    fn frame(
        &mut self,
        frame: Vec<u8>,
        hinted_kind: Option<String>,
        hinted_code: Option<String>,
    ) -> Vec<u8> {
        let Some(kind) = scan_event_type(&frame)
            .or_else(|| scan_sse_event_name(&frame))
            .or(hinted_kind)
            .or_else(|| {
                if self.trace.first_output.is_none() || contains_failure_marker(&frame) {
                    frame_data(&frame).and_then(|event| {
                        event.get("type").and_then(Value::as_str).map(str::to_owned)
                    })
                } else {
                    None
                }
            })
        else {
            return frame;
        };
        let now = Instant::now();
        self.trace.record_type(&kind, now);
        if is_output(&kind) {
            if kind == "response.completed" {
                self.relay.success(&self.labels);
            }
            return frame;
        }
        if !matches!(
            kind.as_str(),
            "response.failed" | "error" | "response.incomplete"
        ) {
            return frame;
        }
        let parsed_event = if frame.len() <= MAX_HELD_FAILURE_BYTES {
            frame_data(&frame)
        } else {
            None
        };
        let event = parsed_event.as_ref().cloned().or_else(|| {
            Some(partial_failure_event(
                &kind,
                hinted_code.or_else(|| {
                    scan_failure_code(&frame[..frame.len().min(MAX_PARTIAL_FAILURE_INSPECTION)])
                }),
            ))
        });
        let mut advised = false;
        let mut output = frame;
        let overloaded =
            kind == "response.failed" && event.as_ref().is_some_and(policy::is_overloaded_failure);
        if !overloaded {
            self.relay
                .streaks
                .lock()
                .expect("streak lock")
                .end(&self.labels.thread);
        }
        if overloaded {
            let event_value = event.as_ref().expect("overload event exists");
            output = match self.relay.failure(
                Kind::Overloaded,
                &self.labels,
                self.request_id.as_deref(),
                upstream_event_secs(event_value),
            ) {
                Some(secs) => {
                    advised = true;
                    with_retry_advice(&output, event_value.clone(), secs)
                }
                None => without_retry_advice(output, event_value.clone()),
            };
        }
        let failure_kind = failure_kind(&kind, event.as_ref());
        if let Some(report) = self.outcome.terminal(
            self.http_status,
            event.as_ref().and_then(evidence_error_code),
            advised,
        ) {
            self.relay.lane_stop(
                report,
                &self.labels,
                self.request_id.as_deref(),
                self.http_status,
            );
        }
        if !self.trace.failure_recorded {
            self.trace.failure_recorded = true;
            self.relay.stream_failure(
                &self.trace,
                &self.labels,
                failure_kind,
                &self.headers,
                StreamFailureContext {
                    advised,
                    event: event.as_ref(),
                    request_id: self.request_id.as_deref(),
                    http_status: Some(self.http_status),
                    body: None,
                },
            );
        }
        output
    }
}

async fn metrics(State(relay): State<Relay>) -> Response {
    let counts = relay.counts.lock().expect("metric lock");
    let mut out = String::from("# TYPE codexctl_relay_capacity_events_total counter\n");
    for ((kind, model, account_class, outcome), count) in counts.iter() {
        out.push_str(&format!(
            "codexctl_relay_capacity_events_total{{kind=\"{kind}\",model=\"{model}\",account_class=\"{account_class}\",outcome=\"{outcome}\"}} {count}\n"
        ));
    }
    out.push_str(&relay.evidence.metrics());
    out.push_str(&relay.outcomes.metrics("codexctl_relay"));
    out.push_str(
        &relay
            .terminal
            .lock()
            .expect("terminal receipt lock")
            .metrics(),
    );
    out.push_str(&format!(
        "# TYPE codexctl_relay_open_streams gauge\ncodexctl_relay_open_streams {}\n",
        relay.open_streams.load(Ordering::Relaxed),
    ));
    out.push_str("# TYPE codexctl_relay_stream_failures_total counter\n");
    for ((kind, stage, model, account_class), count) in relay
        .stream_failures
        .lock()
        .expect("stream failure metric lock")
        .iter()
    {
        out.push_str(&format!(
            "codexctl_relay_stream_failures_total{{kind=\"{kind}\",stage=\"{stage}\",model=\"{model}\",account_class=\"{account_class}\"}} {count}\n"
        ));
    }
    out.push_str("# TYPE codexctl_relay_central_dropped_total counter\n");
    for (reason, count) in relay
        .central_dropped
        .lock()
        .expect("central drop metric lock")
        .iter()
    {
        out.push_str(&format!(
            "codexctl_relay_central_dropped_total{{reason=\"{reason}\"}} {count}\n"
        ));
    }
    (
        [(
            HeaderName::from_static("content-type"),
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        out,
    )
        .into_response()
}

fn capacity_alias(value: &str) -> Option<String> {
    let reference = crate::central::loans::AccountRef::parse(value).ok()?;
    value
        .split('/')
        .all(|part| crate::outcomes::alias(part).is_some())
        .then(|| reference.name())
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn central_queue_full_is_counted_without_blocking_the_relay() {
        let (sender, _receiver) = mpsc::channel(CENTRAL_EVENT_QUEUE_CAPACITY);
        let dropped = Arc::new(Mutex::new(BTreeMap::new()));
        let relay = Relay {
            upstream: Arc::from("http://127.0.0.1:1"),
            client: reqwest::Client::new(),
            streaks: Arc::new(Mutex::new(Streaks::new(
                DEFAULT_RATE_BUDGET,
                DEFAULT_OVERLOADED_BUDGET,
            ))),
            counts: Arc::default(),
            stream_failures: Arc::default(),
            open_streams: Arc::default(),
            stream_log: Arc::new(Mutex::new(StreamFailureLogState::new())),
            log: Arc::new(|_| {}),
            central_events: Some(sender),
            central_dropped: dropped.clone(),
            evidence: evidence::Evidence::start(None, evidence::DEFAULT_MAINTENANCE_INTERVAL)
                .unwrap()
                .0,
            outcomes: Outcomes::default(),
            terminal: Arc::default(),
        };
        let labels = Labels {
            capacity_observed: Arc::new(OnceLock::new()),
            capacity_id: crate::central::enrollment::random_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            thread: "thread".into(),
            route: "/backend-api/codex/responses",
            model: "gpt-6.1-sol".into(),
            account_class: "included",
            account_alias: None,
            launch_id: None,
            turn_id: None,
            terminal_request: true,
        };

        for _ in 0..=CENTRAL_EVENT_QUEUE_CAPACITY {
            relay.event(Kind::Rate429, &labels, "exhausted", None, None);
        }

        assert_eq!(
            dropped
                .lock()
                .expect("central drop metric lock")
                .get("queue_full"),
            Some(&1)
        );
    }

    #[test]
    fn central_reporter_requires_tls_for_non_loopback_servers() {
        assert!(CentralReporter::new("http://central.example", "token").is_err());
        assert!(CentralReporter::new("https://central.example", "token").is_ok());
        assert!(CentralReporter::new("http://127.0.0.1:8787", "token").is_ok());
    }

    #[test]
    fn suppression_summary_reports_the_complete_previous_window() {
        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let relay = Relay {
            upstream: Arc::from("http://127.0.0.1:1"),
            client: reqwest::Client::new(),
            streaks: Arc::new(Mutex::new(Streaks::new(
                DEFAULT_RATE_BUDGET,
                DEFAULT_OVERLOADED_BUDGET,
            ))),
            counts: Arc::default(),
            stream_failures: Arc::default(),
            stream_log: Arc::new(Mutex::new(StreamFailureLogState::new())),
            open_streams: Arc::default(),
            log: Arc::new(move |line| sink.lock().expect("test log lock").push(line.to_owned())),
            central_events: None,
            central_dropped: Arc::default(),
            evidence: evidence::Evidence::start(None, evidence::DEFAULT_MAINTENANCE_INTERVAL)
                .unwrap()
                .0,
            outcomes: Outcomes::default(),
            terminal: Arc::default(),
        };
        relay
            .stream_log
            .lock()
            .expect("stream log lock")
            .window_start = Instant::now() - STREAM_FAILURE_LOG_WINDOW - Duration::from_secs(1);
        relay.stream_log.lock().expect("stream log lock").suppressed = 10;
        relay.flush_suppression_summary();
        let lines = lines.lock().expect("test log lock");
        let summary: Value = serde_json::from_str(&lines[0]).unwrap();
        assert_eq!(summary["suppressed"], 10);
    }

    #[test]
    fn post_output_partial_frame_buffer_is_bounded_and_forwarded() {
        let relay = Relay {
            upstream: Arc::from("http://127.0.0.1:1"),
            client: reqwest::Client::new(),
            streaks: Arc::new(Mutex::new(Streaks::new(
                DEFAULT_RATE_BUDGET,
                DEFAULT_OVERLOADED_BUDGET,
            ))),
            counts: Arc::default(),
            stream_failures: Arc::default(),
            stream_log: Arc::new(Mutex::new(StreamFailureLogState::new())),
            open_streams: Arc::default(),
            log: Arc::new(|_| {}),
            central_events: None,
            central_dropped: Arc::default(),
            evidence: evidence::Evidence::start(None, evidence::DEFAULT_MAINTENANCE_INTERVAL)
                .unwrap()
                .0,
            outcomes: Outcomes::default(),
            terminal: Arc::default(),
        };
        let labels = Labels {
            capacity_observed: Arc::new(OnceLock::new()),
            capacity_id: crate::central::enrollment::random_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
            thread: "thread".into(),
            route: "/backend-api/codex/responses",
            model: "gpt-6.1-sol".into(),
            account_class: "included",
            account_alias: None,
            launch_id: None,
            turn_id: None,
            terminal_request: true,
        };
        let mut frames = FrameRewriter::new(
            relay,
            labels,
            None,
            HeaderMap::new(),
            Instant::now(),
            true,
            200,
        );
        frames.push(b"data: {\"type\":\"response.created\"}\n\n");
        frames.push(b"data: {\"type\":\"response.output_text.delta\"}\n\n");
        let mut partial = b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"".to_vec();
        partial.extend(std::iter::repeat_n(b'x', MAX_PENDING_FRAME_BYTES * 2));
        let forwarded = frames.push(&partial);
        assert!(frames.pending.len() <= MAX_PENDING_FRAME_BYTES);
        assert_eq!(forwarded.len(), partial.len());
    }
}
