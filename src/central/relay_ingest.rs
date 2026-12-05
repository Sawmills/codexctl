//! Relay capacity, stop, and selection event validation, rate limiting, and
//! Prometheus metric state ingested by the account server.

use serde::Deserialize;
use std::collections::BTreeMap;

const RELAY_EVENT_BUCKET_CAPACITY: f64 = 32.0;
const RELAY_EVENT_BUCKET_REFILL_PER_SECOND: f64 = 1.0;
const RELAY_EVENT_KINDS: &[&str] = &["rate_429", "overloaded"];
const RELAY_EVENT_ACCOUNT_CLASSES: &[&str] = &["included", "credit", "unknown"];
const RELAY_EVENT_OUTCOMES: &[&str] =
    &["advised", "recovered", "exhausted", "terminal_passthrough"];

#[derive(Clone, Debug, Ord, PartialOrd, Eq, PartialEq)]
pub(super) struct RelayMetricKey {
    pub(super) kind: String,
    pub(super) model: String,
    pub(super) account_class: String,
    pub(super) outcome: String,
}

pub(super) struct RelayMetrics {
    pub(super) accepted: BTreeMap<RelayMetricKey, u64>,
    pub(super) event_timestamps: BTreeMap<RelayMetricKey, i64>,
    pub(super) rejected: BTreeMap<&'static str, u64>,
    pub(super) buckets: BTreeMap<String, RelayTokenBucket>,
}

impl Default for RelayMetrics {
    fn default() -> Self {
        let mut accepted = BTreeMap::new();
        for kind in RELAY_EVENT_KINDS {
            for model in crate::RELAY_KNOWN_MODELS
                .iter()
                .copied()
                .chain(std::iter::once("other"))
            {
                for account_class in RELAY_EVENT_ACCOUNT_CLASSES {
                    accepted.insert(
                        RelayMetricKey {
                            kind: (*kind).into(),
                            model: model.into(),
                            account_class: (*account_class).into(),
                            outcome: "exhausted".into(),
                        },
                        0,
                    );
                }
            }
        }
        Self {
            accepted,
            event_timestamps: BTreeMap::new(),
            rejected: BTreeMap::new(),
            buckets: BTreeMap::new(),
        }
    }
}

pub(super) struct RelayTokenBucket {
    tokens: f64,
    last: std::time::Instant,
    capacity: f64,
    refill: f64,
}

impl RelayTokenBucket {
    pub(super) fn new() -> Self {
        Self::with_limits(
            RELAY_EVENT_BUCKET_CAPACITY,
            RELAY_EVENT_BUCKET_REFILL_PER_SECOND,
        )
    }

    pub(super) fn with_limits(capacity: f64, refill: f64) -> Self {
        Self {
            tokens: capacity,
            last: std::time::Instant::now(),
            capacity,
            refill,
        }
    }

    pub(super) fn take(&mut self) -> bool {
        let now = std::time::Instant::now();
        let elapsed = now.duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill).min(self.capacity);
        self.last = now;
        if self.tokens < 1.0 {
            return false;
        }
        self.tokens -= 1.0;
        true
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RelayCapacityEvent {
    kind: String,
    model: String,
    account_class: String,
    outcome: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(super) enum RelayEvent {
    AccountCapacity(super::capacity::Report),
    Capacity(RelayCapacityEvent),
    Stop(crate::outcomes::StopReport),
    Selection(crate::outcomes::SelectionReport),
}

pub(super) enum AcceptedRelayEvent {
    AccountCapacity(super::capacity::Report),
    Capacity(RelayMetricKey),
    Stop(crate::outcomes::StopReport),
    Selection(crate::outcomes::SelectionReport),
}

impl RelayEvent {
    pub(super) fn validate(self) -> Option<AcceptedRelayEvent> {
        match self {
            Self::AccountCapacity(report) => report
                .account_capacity
                .validate()
                .ok()
                .map(|_| AcceptedRelayEvent::AccountCapacity(report)),
            Self::Capacity(event) => event.validate().ok().map(AcceptedRelayEvent::Capacity),
            Self::Stop(report) => Some(AcceptedRelayEvent::Stop(report)),
            Self::Selection(report) => Some(AcceptedRelayEvent::Selection(report)),
        }
    }
}

impl RelayCapacityEvent {
    fn validate(self) -> Result<RelayMetricKey, ()> {
        if !RELAY_EVENT_KINDS.contains(&self.kind.as_str())
            || !RELAY_EVENT_ACCOUNT_CLASSES.contains(&self.account_class.as_str())
            || !RELAY_EVENT_OUTCOMES.contains(&self.outcome.as_str())
        {
            return Err(());
        }
        let model = if crate::RELAY_KNOWN_MODELS.contains(&self.model.as_str()) {
            self.model
        } else {
            "other".into()
        };
        Ok(RelayMetricKey {
            kind: self.kind,
            model,
            account_class: self.account_class,
            outcome: self.outcome,
        })
    }
}
