//! Central event reporting, stream-failure log throttling, and Prometheus metrics for the relay.

use super::*;

#[derive(Clone)]
pub(super) struct CentralReporter {
    endpoint: String,
    token: String,
    client: reqwest::Client,
}

pub(super) enum CentralSendFailure {
    RateLimited,
    Failed,
}

impl CentralReporter {
    pub(super) fn new(server: &str, token: &str) -> Result<Self> {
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

    pub(super) async fn send(
        &self,
        event: &CentralEvent,
    ) -> std::result::Result<(), CentralSendFailure> {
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
pub(super) struct CapacityEvent {
    pub(super) kind: String,
    pub(super) model: String,
    pub(super) account_class: String,
    pub(super) outcome: String,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(super) enum CentralEvent {
    AccountCapacity(crate::central::capacity::Report),
    Capacity(CapacityEvent),
    Stop(StopReport),
}

pub(super) struct StreamFailureLogState {
    pub(super) window_start: Instant,
    pub(super) emitted: u64,
    pub(super) suppressed: u64,
}

pub(super) struct StreamFailureContext<'a> {
    pub(super) advised: bool,
    pub(super) event: Option<&'a Value>,
    pub(super) request_id: Option<&'a str>,
    pub(super) http_status: Option<u16>,
    pub(super) body: Option<&'a Value>,
}

impl StreamFailureLogState {
    pub(super) fn new() -> Self {
        Self {
            window_start: Instant::now(),
            emitted: 0,
            suppressed: 0,
        }
    }
}

pub(super) async fn metrics(State(relay): State<Relay>) -> Response {
    let counts = crate::lock_unpoisoned(&relay.counts);
    let mut out = String::from("# TYPE codexctl_relay_capacity_events_total counter\n");
    for ((kind, model, account_class, outcome), count) in counts.iter() {
        out.push_str(&format!(
            "codexctl_relay_capacity_events_total{{kind=\"{kind}\",model=\"{model}\",account_class=\"{account_class}\",outcome=\"{outcome}\"}} {count}\n"
        ));
    }
    out.push_str(&relay.evidence.metrics());
    out.push_str(&relay.outcomes.metrics("codexctl_relay"));
    out.push_str(&relay.terminal.lock_unpoisoned().metrics());
    out.push_str(&format!(
        "# TYPE codexctl_relay_open_streams gauge\ncodexctl_relay_open_streams {}\n",
        relay.open_streams.load(Ordering::Relaxed),
    ));
    out.push_str("# TYPE codexctl_relay_stream_failures_total counter\n");
    for ((kind, stage, model, account_class), count) in
        relay.stream_failures.lock_unpoisoned().iter()
    {
        out.push_str(&format!(
            "codexctl_relay_stream_failures_total{{kind=\"{kind}\",stage=\"{stage}\",model=\"{model}\",account_class=\"{account_class}\"}} {count}\n"
        ));
    }
    out.push_str("# TYPE codexctl_relay_central_dropped_total counter\n");
    for (reason, count) in relay.central_dropped.lock_unpoisoned().iter() {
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
