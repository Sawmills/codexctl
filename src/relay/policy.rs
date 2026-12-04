//! Which upstream failures get retry advice, and how long a failure streak may
//! keep advising before Codex is allowed to stop.

use std::{
    collections::HashMap,
    hash::{BuildHasher, Hasher},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use serde_json::Value;

/// Base of the doubling delay schedule.
const BASE_DELAY_SECS: u64 = 2;
/// Longest single delay the relay advises.
const MAX_DELAY_SECS: u64 = 60;
/// A request this long after the advised retry time starts a new streak:
/// Codex retries at that time, so a longer gap means a later resume.
pub(crate) const STREAK_IDLE: Duration = Duration::from_secs(120);
/// Streaks idle this long are dropped so the table stays bounded.
const STREAK_EVICT: Duration = Duration::from_secs(3600);
/// Amortize the global expiry scan across incoming requests.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60);

/// Codex treats these as final (`codex-api/src/api_bridge.rs` 429 branch and
/// `sse/responses_error.rs`). A retry would hide a usage, billing or plan stop
/// from the quota guard, so they never get advice. Matched in `type` and `code`.
const TERMINAL: &[&str] = &[
    "usage_limit_reached",
    "usage_not_included",
    "insufficient_quota",
    "credit_balance_exhausted",
    "organization_spend_limit_exceeded",
    "project_spend_limit_exceeded",
    "organization_usage_limit_exceeded",
    "flex_unavailable",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Kind {
    Rate429,
    Overloaded,
}

impl Kind {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Kind::Rate429 => "rate_429",
            Kind::Overloaded => "overloaded",
        }
    }
}

/// What an HTTP 429 body means for advice.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Http429 {
    /// A rate limit Codex may retry once told when.
    Rate,
    /// A usage, billing or plan stop that must reach Codex unchanged.
    Terminal,
}

pub(crate) fn classify_429(body: &[u8]) -> Http429 {
    let error = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|body| body.get("error").cloned());
    let named = |field: &str| {
        error
            .as_ref()
            .and_then(|error| error.get(field))
            .and_then(Value::as_str)
            .is_some_and(|value| TERMINAL.contains(&value))
    };
    if named("type") || named("code") {
        Http429::Terminal
    } else {
        Http429::Rate
    }
}

/// Returns true for a `response.failed` event whose error is a model capacity
/// stop. Codex already retries the streamed rate-limit codes by itself.
pub(crate) fn is_overloaded_failure(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("response.failed")
        && event
            .pointer("/response/error/code")
            .and_then(Value::as_str)
            == Some("server_is_overloaded")
}

/// The result of one advisable failure.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Advice {
    /// Tell Codex to retry after this many seconds.
    RetryAfter { secs: u64, attempt: u32 },
    /// The streak spent its budget; Codex stops on this failure.
    Exhausted { attempt: u32 },
}

/// A recovery: an advised streak that ended in a successful response.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Recovered {
    pub(crate) kind: Kind,
    pub(crate) attempts: u32,
}

struct Streak {
    kind: Kind,
    started: Instant,
    budget: Duration,
    last_activity: Instant,
    /// When Codex is expected to retry.
    retry_at: Instant,
    attempts: u32,
    exhausted: bool,
}

/// Failure streaks per Codex thread.
pub(crate) struct Streaks {
    rate_budget: Duration,
    overloaded_budget: Duration,
    idle_reset: Duration,
    by_thread: HashMap<String, Streak>,
    in_flight: HashMap<String, usize>,
    last_pruned: Option<Instant>,
    jitter: std::collections::hash_map::RandomState,
    draws: u64,
}

impl Streaks {
    pub(crate) fn new(rate_budget: Duration, overloaded_budget: Duration) -> Self {
        Self {
            rate_budget,
            overloaded_budget,
            idle_reset: STREAK_IDLE,
            by_thread: HashMap::new(),
            in_flight: HashMap::new(),
            last_pruned: None,
            jitter: std::collections::hash_map::RandomState::new(),
            draws: 0,
        }
    }

    pub(crate) fn with_idle_reset(mut self, idle_reset: Duration) -> Self {
        self.idle_reset = idle_reset;
        self
    }

    /// Idle is measured when a request arrives, not when its stream fails.
    /// Time spent streaming output must still count against the old budget.
    fn request(&mut self, thread: &str, now: Instant) {
        self.prune(now);
        if !self.in_flight.contains_key(thread)
            && self.by_thread.get(thread).is_some_and(|streak| {
                now.saturating_duration_since(streak.retry_at) > self.idle_reset
            })
        {
            self.end(thread);
        }
        if let Some(streak) = self.by_thread.get_mut(thread) {
            streak.last_activity = streak.last_activity.max(now);
        }
        *self.in_flight.entry(thread.to_owned()).or_default() += 1;
    }

    fn finish_request(&mut self, thread: &str, now: Instant) {
        let count = self.in_flight.get_mut(thread).expect("request registered");
        *count -= 1;
        if *count == 0 {
            self.in_flight.remove(thread);
            if let Some(streak) = self.by_thread.get_mut(thread) {
                streak.last_activity = streak.last_activity.max(now);
            }
        }
    }

    fn prune(&mut self, now: Instant) {
        if self
            .last_pruned
            .is_some_and(|last| now.saturating_duration_since(last) < PRUNE_INTERVAL)
        {
            return;
        }
        self.last_pruned = Some(now);
        let evict_after = STREAK_EVICT.max(self.idle_reset);
        self.by_thread.retain(|thread, streak| {
            self.in_flight.contains_key(thread)
                || now.saturating_duration_since(streak.started) < streak.budget
                || now.saturating_duration_since(streak.last_activity.max(streak.retry_at))
                    <= evict_after
        });
    }

    /// Records one advisable failure. `upstream_secs` is the server's own
    /// numeric advice; when present it is the delay, and it counts against
    /// the budget like the relay's own.
    pub(crate) fn failure(
        &mut self,
        thread: &str,
        kind: Kind,
        now: Instant,
        upstream_secs: Option<u64>,
    ) -> Advice {
        let budget = match kind {
            Kind::Rate429 => self.rate_budget,
            Kind::Overloaded => self.overloaded_budget,
        };
        let streak = self
            .by_thread
            .entry(thread.to_owned())
            .and_modify(|streak| {
                // A kind change gets its own budget; exhaustion means Codex
                // stopped, so the next failure belongs to a resumed turn.
                if streak.kind != kind || streak.exhausted {
                    *streak = Streak::new(kind, now, budget);
                }
            })
            .or_insert_with(|| Streak::new(kind, now, budget));
        streak.last_activity = streak.last_activity.max(now);
        streak.attempts += 1;
        let attempt = streak.attempts;
        let cap = BASE_DELAY_SECS
            .saturating_mul(1u64 << (attempt - 1).min(16))
            .min(MAX_DELAY_SECS);
        let started = streak.started;
        let secs = upstream_secs.unwrap_or_else(|| self.jittered(cap));
        let streak = self
            .by_thread
            .get_mut(thread)
            .expect("streak inserted above");
        // Saturating: upstream advice is external and may be any u64.
        let delay = Duration::from_secs(secs);
        if now.saturating_duration_since(started).saturating_add(delay) > budget {
            streak.exhausted = true;
            return Advice::Exhausted { attempt };
        }
        // A budget from the command line can be huge too, so stay checked.
        if let Some(retry_at) = now.checked_add(delay) {
            streak.retry_at = retry_at;
        }
        Advice::RetryAfter { secs, attempt }
    }

    /// Ends the thread's streak. Returns a recovery when it had advised and was
    /// not exhausted.
    pub(crate) fn success(&mut self, thread: &str) -> Option<Recovered> {
        let streak = self.by_thread.remove(thread)?;
        (!streak.exhausted).then_some(Recovered {
            kind: streak.kind,
            attempts: streak.attempts,
        })
    }

    /// Ends the thread's streak without a recovery (Codex stopped on a
    /// terminal error).
    pub(crate) fn end(&mut self, thread: &str) {
        self.by_thread.remove(thread);
    }

    /// A delay in `[ceil(cap / 2), cap]`, at least one second.
    fn jittered(&mut self, cap: u64) -> u64 {
        self.draws += 1;
        let mut hasher = self.jitter.build_hasher();
        hasher.write_u64(self.draws);
        let low = cap.div_ceil(2).max(1);
        low + hasher.finish() % (cap - low + 1)
    }
}

impl Streak {
    fn new(kind: Kind, now: Instant, budget: Duration) -> Self {
        Self {
            kind,
            started: now,
            budget,
            last_activity: now,
            retry_at: now,
            attempts: 0,
            exhausted: false,
        }
    }
}

/// Holds the request's lifetime, including its streamed response and cancellation.
pub(super) struct RequestGuard {
    streaks: Arc<Mutex<Streaks>>,
    thread: String,
}

impl RequestGuard {
    pub(super) fn new(streaks: &Arc<Mutex<Streaks>>, thread: &str, now: Instant) -> Self {
        streaks.lock().expect("streak lock").request(thread, now);
        Self {
            streaks: streaks.clone(),
            thread: thread.to_owned(),
        }
    }
}

impl Drop for RequestGuard {
    fn drop(&mut self) {
        self.streaks
            .lock()
            .expect("streak lock")
            .finish_request(&self.thread, Instant::now());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pruning_preserves_live_streaks_and_removes_expired_streaks() {
        let start = Instant::now();
        let policy = Arc::new(Mutex::new(Streaks::new(
            Duration::from_secs(10),
            Duration::from_secs(7200),
        )));
        {
            let mut streaks = policy.lock().unwrap();
            streaks.failure("expired", Kind::Rate429, start, None);
            streaks.failure("cancelled", Kind::Rate429, start, None);
            streaks.failure("in-flight", Kind::Rate429, start, None);
            streaks.failure("within-budget", Kind::Overloaded, start, None);
        }
        let in_flight = RequestGuard::new(&policy, "in-flight", start + Duration::from_secs(1));
        let sibling = RequestGuard::new(&policy, "in-flight", start + Duration::from_secs(2));
        drop(sibling);
        let cancelled = RequestGuard::new(&policy, "cancelled", start + Duration::from_secs(1));
        drop(cancelled);
        {
            let mut streaks = policy.lock().unwrap();
            for thread in ["until-next-sweep", "before-next-sweep"] {
                streaks.failure(thread, Kind::Rate429, start + Duration::from_secs(30), None);
            }
        }

        // More than one hour after even the maximum first advice (2 seconds).
        let later = start + Duration::from_secs(3603);
        let unrelated = RequestGuard::new(&policy, "unrelated", later);
        let mut streaks = policy.lock().unwrap();
        assert_eq!(
            streaks.failure("in-flight", Kind::Rate429, later, None),
            Advice::Exhausted { attempt: 2 },
            "a live stream must exhaust its original budget rather than get attempt 1"
        );
        assert_eq!(
            streaks.success("expired"),
            None,
            "an idle expired streak was pruned"
        );
        assert_eq!(
            streaks.success("cancelled"),
            None,
            "dropping a request releases its protection"
        );
        assert_eq!(
            streaks.success("within-budget"),
            Some(Recovered {
                kind: Kind::Overloaded,
                attempts: 1,
            }),
            "a streak inside its own budget must survive pruning"
        );
        drop(streaks);
        drop(unrelated);

        let next = RequestGuard::new(&policy, "unrelated", start + Duration::from_secs(3633));
        assert_eq!(
            policy.lock().unwrap().success("before-next-sweep"),
            Some(Recovered {
                kind: Kind::Rate429,
                attempts: 1,
            }),
            "an intervening request must not run another full sweep"
        );
        drop(next);
        let next = RequestGuard::new(&policy, "unrelated", start + Duration::from_secs(3664));
        assert_eq!(
            policy.lock().unwrap().success("until-next-sweep"),
            None,
            "the next scheduled sweep removes entries that became idle-expired"
        );
        drop(next);
        drop(in_flight);
    }

    #[test]
    fn delays_double_with_jitter_and_stop_at_the_cap() {
        let mut streaks = Streaks::new(Duration::from_secs(86_400), Duration::from_secs(86_400));
        let now = Instant::now();
        let mut caps = vec![];
        for _ in 0..8 {
            let Advice::RetryAfter { secs, .. } = streaks.failure("t", Kind::Overloaded, now, None)
            else {
                panic!("advice expected");
            };
            caps.push(secs);
        }
        for (secs, cap) in caps.iter().zip([2u64, 4, 8, 16, 32, 60, 60, 60]) {
            assert!(
                (cap.div_ceil(2)..=cap).contains(secs),
                "{secs} not in cap {cap}"
            );
        }
    }

    #[test]
    fn budget_is_per_kind_and_exhaustion_ends_the_streak() {
        let mut streaks = Streaks::new(Duration::from_secs(180), Duration::from_secs(600));
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        for secs in [0, 100] {
            assert!(matches!(
                streaks.failure("t", Kind::Rate429, at(secs), None),
                Advice::RetryAfter { .. }
            ));
        }
        // Attempt 3 waits 4 to 8 s: 170 + 8 still fits 180 s.
        assert!(matches!(
            streaks.failure("t", Kind::Rate429, at(170), None),
            Advice::RetryAfter { .. }
        ));
        // Attempt 4 waits at least 8 s: 179 + 8 passes 180 s.
        assert_eq!(
            streaks.failure("t", Kind::Rate429, at(179), None),
            Advice::Exhausted { attempt: 4 }
        );
        assert!(
            matches!(
                streaks.failure("t", Kind::Rate429, at(185), None),
                Advice::RetryAfter { attempt: 1, .. }
            ),
            "a failure after exhaustion is a resume"
        );
        assert!(matches!(
            streaks.failure("u", Kind::Overloaded, at(0), None),
            Advice::RetryAfter { .. }
        ));
        assert!(matches!(
            streaks.failure("u", Kind::Overloaded, at(100), None),
            Advice::RetryAfter { .. }
        ));
        assert!(
            matches!(
                streaks.failure("u", Kind::Overloaded, at(200), None),
                Advice::RetryAfter { .. }
            ),
            "overloaded keeps its longer budget past 180 s"
        );
    }

    #[test]
    fn a_late_failure_starts_a_new_streak() {
        let mut streaks = Streaks::new(Duration::ZERO, Duration::ZERO);
        let start = Instant::now();
        assert!(matches!(
            streaks.failure("t", Kind::Rate429, start, None),
            Advice::Exhausted { .. }
        ));
        assert!(matches!(
            streaks.failure(
                "t",
                Kind::Rate429,
                start + STREAK_IDLE + Duration::from_secs(1),
                None
            ),
            Advice::Exhausted { attempt: 1 }
        ));
    }

    #[test]
    fn an_upstream_delay_counts_against_the_budget() {
        let mut streaks = Streaks::new(Duration::from_secs(180), Duration::from_secs(600));
        assert_eq!(
            streaks.failure("t", Kind::Rate429, Instant::now(), Some(200)),
            Advice::Exhausted { attempt: 1 }
        );
    }

    #[test]
    fn a_huge_upstream_delay_exhausts_without_overflow() {
        let mut streaks = Streaks::new(Duration::from_secs(180), Duration::from_secs(600));
        assert_eq!(
            streaks.failure("t", Kind::Rate429, Instant::now(), Some(u64::MAX)),
            Advice::Exhausted { attempt: 1 }
        );
    }

    #[test]
    fn a_long_upstream_delay_keeps_the_streak() {
        let mut streaks = Streaks::new(Duration::from_secs(3600), Duration::from_secs(600));
        let start = Instant::now();
        assert_eq!(
            streaks.failure("t", Kind::Rate429, start, Some(150)),
            Advice::RetryAfter {
                secs: 150,
                attempt: 1
            }
        );
        // Codex retries at 150 s; that is more than 120 s after the last
        // failure but still the same streak.
        assert!(matches!(
            streaks.failure("t", Kind::Rate429, start + Duration::from_secs(152), None),
            Advice::RetryAfter { attempt: 2, .. }
        ));
    }

    #[test]
    fn a_kind_change_starts_a_new_streak_with_its_own_budget() {
        let mut streaks = Streaks::new(Duration::from_secs(180), Duration::from_secs(600));
        let start = Instant::now();
        for secs in [0, 100, 200] {
            streaks.failure(
                "t",
                Kind::Overloaded,
                start + Duration::from_secs(secs),
                None,
            );
        }
        assert!(matches!(
            streaks.failure("t", Kind::Rate429, start + Duration::from_secs(260), None),
            Advice::RetryAfter { attempt: 1, .. }
        ));
    }

    #[test]
    fn a_failure_after_exhaustion_is_a_resume_and_gets_advice() {
        let mut streaks = Streaks::new(Duration::from_secs(5), Duration::from_secs(600));
        let start = Instant::now();
        streaks.failure("t", Kind::Rate429, start, None);
        assert!(matches!(
            streaks.failure("t", Kind::Rate429, start + Duration::from_secs(4), None),
            Advice::Exhausted { .. }
        ));
        // Codex stopped; the next request is a resume within 120 s.
        assert!(matches!(
            streaks.failure("t", Kind::Rate429, start + Duration::from_secs(30), None),
            Advice::RetryAfter { attempt: 1, .. }
        ));
    }

    #[test]
    fn success_reports_recovery_only_for_live_streaks() {
        let mut streaks = Streaks::new(Duration::from_secs(600), Duration::ZERO);
        let now = Instant::now();
        streaks.failure("t", Kind::Rate429, now, None);
        streaks.failure("t", Kind::Rate429, now, None);
        assert_eq!(
            streaks.success("t"),
            Some(Recovered {
                kind: Kind::Rate429,
                attempts: 2
            })
        );
        assert_eq!(streaks.success("t"), None);
        streaks.failure("u", Kind::Overloaded, now, None);
        assert_eq!(
            streaks.success("u"),
            None,
            "exhausted streaks never recover"
        );
    }

    #[test]
    fn terminal_429s_match_type_and_code() {
        for name in TERMINAL {
            for field in ["type", "code"] {
                let body = serde_json::json!({"error": {field: name}}).to_string();
                assert_eq!(
                    classify_429(body.as_bytes()),
                    Http429::Terminal,
                    "{field}={name}"
                );
            }
        }
        assert_eq!(
            classify_429(br#"{"error":{"type":"rate_limit_exceeded"}}"#),
            Http429::Rate
        );
        assert_eq!(classify_429(b"not json"), Http429::Rate);
    }
}
