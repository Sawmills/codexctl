//! SSE stream tracing and frame-rewriting state machine for the local relay.

use super::*;

pub(super) struct StreamTrace {
    pub(super) started: Instant,
    pub(super) first_output: Option<Instant>,
    types: Vec<(String, u64)>,
    pub(super) counts: BTreeMap<String, u64>,
    pub(super) truncated: bool,
    pub(super) terminal: bool,
    pub(super) failure_recorded: bool,
}

impl StreamTrace {
    pub(super) fn new(started: Instant) -> Self {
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

    pub(super) fn record_type(&mut self, kind: &str, now: Instant) {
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

    pub(super) fn types_json(&self) -> Value {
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
pub(super) struct FrameRewriter {
    relay: Relay,
    outcome: RequestOutcome,
    labels: Labels,
    request_id: Option<String>,
    headers: HeaderMap,
    pub(super) pending: Vec<u8>,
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
    pub(super) fn new(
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
    pub(super) fn wrap(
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
    pub(super) fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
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
                .lock_unpoisoned()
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
