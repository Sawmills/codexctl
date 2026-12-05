//! Bounded SSE frame parsing, streaming JSON field scanning, and retry-advice
//! frame rewriting.

use std::collections::BTreeMap;

use serde_json::{Value, json};

use super::evidence;

pub(super) const MAX_PARTIAL_FAILURE_INSPECTION: usize = 256;

#[derive(Default)]
struct JsonContainer {
    via: Option<String>,
    key: Option<String>,
    expecting_key: bool,
    array: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum Capture {
    Key,
    Kind,
    Code,
    RetryAfter,
    RetryAfterMs,
    ShouldRetry,
    Skip,
}

#[derive(Default)]
pub(super) struct PartialTypeScanner {
    started: bool,
    containers: Vec<JsonContainer>,
    overflow_depth: usize,
    capture_value: Option<Capture>,
    capture: Vec<u8>,
    capture_truncated: bool,
    pub(super) hint: Option<String>,
    pub(super) code: Option<String>,
    pub(super) retry_headers: BTreeMap<String, String>,
    string_escape: bool,
}

impl PartialTypeScanner {
    pub(super) fn feed(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if let Some(mode) = self.capture_value {
                if byte == b'"' && !self.string_escape {
                    let value = (!self.capture_truncated && mode != Capture::Skip)
                        .then(|| {
                            let mut quoted = Vec::with_capacity(self.capture.len() + 2);
                            quoted.push(b'"');
                            quoted.extend_from_slice(&self.capture);
                            quoted.push(b'"');
                            serde_json::from_slice::<String>(&quoted).ok()
                        })
                        .flatten();
                    match mode {
                        Capture::Key => {
                            if let Some(container) = self.containers.last_mut() {
                                container.key = value;
                                container.expecting_key = false;
                            }
                        }
                        Capture::Kind => self.hint = value,
                        Capture::Code => self.code = value,
                        Capture::RetryAfter | Capture::RetryAfterMs | Capture::ShouldRetry => {
                            let name = match mode {
                                Capture::RetryAfter => "retry-after",
                                Capture::RetryAfterMs => "retry-after-ms",
                                _ => "x-should-retry",
                            };
                            if let Some(value) =
                                value.and_then(|value| evidence::retry_header(name, &value))
                            {
                                self.retry_headers.insert(name.into(), value);
                            }
                        }
                        Capture::Skip => {}
                    }
                    self.capture_value = None;
                    self.capture.clear();
                    self.capture_truncated = false;
                    continue;
                }
                if mode != Capture::Skip {
                    if self.capture.len() < 64 {
                        self.capture.push(byte);
                    } else {
                        self.capture_truncated = true;
                    }
                }
                if self.string_escape {
                    self.string_escape = false;
                } else if byte == b'\\' {
                    self.string_escape = true;
                }
                continue;
            }
            if !self.started {
                if byte == b'{' {
                    self.started = true;
                    self.containers.push(JsonContainer {
                        expecting_key: true,
                        ..JsonContainer::default()
                    });
                }
                continue;
            }
            match byte {
                b'"' => {
                    let container = self.containers.last();
                    let mode = if self.overflow_depth != 0 {
                        Capture::Skip
                    } else if container
                        .is_some_and(|container| container.expecting_key && !container.array)
                    {
                        Capture::Key
                    } else if self.containers.len() == 1
                        && container.and_then(|container| container.key.as_deref()) == Some("type")
                    {
                        Capture::Kind
                    } else if self.containers.len() == 3
                        && self.containers[1].via.as_deref() == Some("response")
                        && self.containers[2].via.as_deref() == Some("error")
                        && container.and_then(|container| container.key.as_deref()) == Some("code")
                    {
                        Capture::Code
                    } else if self.containers.len() == 4
                        && self.containers[1].via.as_deref() == Some("response")
                        && self.containers[2].via.as_deref() == Some("error")
                        && self.containers[3].via.as_deref() == Some("headers")
                    {
                        match container
                            .and_then(|container| container.key.as_deref())
                            .map(str::to_ascii_lowercase)
                            .as_deref()
                        {
                            Some("retry-after") => Capture::RetryAfter,
                            Some("retry-after-ms") => Capture::RetryAfterMs,
                            Some("x-should-retry") => Capture::ShouldRetry,
                            _ => Capture::Skip,
                        }
                    } else {
                        Capture::Skip
                    };
                    self.capture_value = Some(mode);
                    self.capture.clear();
                    self.capture_truncated = false;
                }
                b'{' | b'[' => {
                    if self.overflow_depth > 0 || self.containers.len() == 64 {
                        self.overflow_depth += 1;
                    } else {
                        let via = self
                            .containers
                            .last()
                            .filter(|container| !container.array)
                            .and_then(|container| container.key.clone());
                        self.containers.push(JsonContainer {
                            via,
                            array: byte == b'[',
                            expecting_key: byte == b'{',
                            ..JsonContainer::default()
                        });
                    }
                }
                b'}' | b']' => {
                    if self.overflow_depth > 0 {
                        self.overflow_depth -= 1;
                    } else {
                        self.containers.pop();
                    }
                }
                b',' if self.overflow_depth == 0 => {
                    if let Some(container) = self.containers.last_mut() {
                        container.expecting_key = !container.array;
                        container.key = None;
                    }
                }
                _ => {}
            }
        }
    }

    pub(super) fn take_hint(&mut self) -> Option<String> {
        self.hint.take()
    }

    pub(super) fn reset(&mut self) {
        *self = Self::default();
    }
}

/// Events that carry model output or a completed response.
pub(super) fn is_output(kind: &str) -> bool {
    kind == "response.completed"
        || [
            "response.output_item.",
            "response.output_text.",
            "response.reasoning",
            "response.content_part.",
            "response.audio.",
            "response.audio_transcript.",
            "response.function_call_arguments.",
            "response.refusal.",
        ]
        .iter()
        .any(|prefix| kind.starts_with(prefix))
}

/// Numeric `error.headers["retry-after"]` sent by upstream on a streamed error.
pub(super) fn upstream_event_secs(event: &Value) -> Option<u64> {
    event
        .pointer("/response/error/headers")?
        .as_object()?
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("retry-after"))
        .and_then(|(_, value)| match value {
            Value::String(text) => text.trim().parse().ok(),
            Value::Number(number) => number.as_u64(),
            _ => None,
        })
}

/// Index just past the blank line that ends the first frame (LF or CRLF).
pub(super) fn find_frame_end(buffer: &[u8]) -> Option<usize> {
    let lf = buffer.windows(2).position(|w| w == b"\n\n").map(|i| i + 2);
    let crlf = buffer
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4);
    match (lf, crlf) {
        (Some(lf), Some(crlf)) => Some(lf.min(crlf)),
        (lf, crlf) => lf.or(crlf),
    }
}

pub(super) fn frame_data(frame: &[u8]) -> Option<Value> {
    let text = std::str::from_utf8(frame).ok()?;
    let data: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("data:"))
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect();
    if data.is_empty() {
        return None;
    }
    serde_json::from_str(&data.join("\n")).ok()
}

fn collect_sse_data(frame: &[u8], max_bytes: usize) -> Vec<u8> {
    let mut payload = Vec::with_capacity(max_bytes);
    for line in frame.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(data) = line.strip_prefix(b"data:") else {
            continue;
        };
        let data = data.strip_prefix(b" ").unwrap_or(data);
        let remaining = max_bytes.saturating_sub(payload.len());
        payload.extend_from_slice(&data[..data.len().min(remaining)]);
        if payload.len() >= max_bytes {
            break;
        }
        payload.push(b'\n');
    }
    payload
}

/// Reads at most 256 bytes of SSE `data:` payload to identify the top-level
/// `"type"` field. Trigger frames are parsed fully only after this bounded scan.
pub(super) fn scan_event_type(frame: &[u8]) -> Option<String> {
    let payload = collect_sse_data(frame, 256);
    let mut cursor = 0;
    skip_json_whitespace(&payload, &mut cursor);
    scan_object_path(&payload, &mut cursor, &["type"])
}

pub(super) fn scan_sse_event_name(frame: &[u8]) -> Option<String> {
    frame
        .split_inclusive(|byte| *byte == b'\n')
        .find_map(|line| {
            // A chunk can stop midway through a name. Only a complete line proves
            // that this frame is ordinary output rather than response.failed.
            let line = line.strip_suffix(b"\n")?;
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let name = line.strip_prefix(b"event:")?.trim_ascii();
            (!name.is_empty())
                .then(|| std::str::from_utf8(name).ok().map(str::to_owned))
                .flatten()
        })
}

pub(super) fn scan_failure_code(data: &[u8]) -> Option<String> {
    let payload = collect_sse_data(data, MAX_PARTIAL_FAILURE_INSPECTION);
    let mut cursor = 0;
    skip_json_whitespace(&payload, &mut cursor);
    scan_object_path(&payload, &mut cursor, &["response", "error", "code"])
}

fn scan_object_path(data: &[u8], cursor: &mut usize, path: &[&str]) -> Option<String> {
    if data.get(*cursor) != Some(&b'{') || path.is_empty() {
        return None;
    }
    *cursor += 1;
    loop {
        skip_json_whitespace(data, cursor);
        if data.get(*cursor) == Some(&b'}') {
            return None;
        }
        let key = parse_json_string(data, cursor)?;
        skip_json_whitespace(data, cursor);
        if data.get(*cursor) != Some(&b':') {
            return None;
        }
        *cursor += 1;
        skip_json_whitespace(data, cursor);
        if key == path[0] {
            if path.len() == 1 {
                return parse_json_string(data, cursor);
            }
            return scan_object_path(data, cursor, &path[1..]);
        }
        *cursor = skip_json_value(data, *cursor)?;
        skip_json_whitespace(data, cursor);
        match data.get(*cursor) {
            Some(b',') => *cursor += 1,
            Some(b'}') => return None,
            _ => return None,
        }
    }
}

fn skip_json_whitespace(data: &[u8], cursor: &mut usize) {
    while data.get(*cursor).is_some_and(u8::is_ascii_whitespace) {
        *cursor += 1;
    }
}

fn parse_json_string(data: &[u8], cursor: &mut usize) -> Option<String> {
    let start = *cursor;
    if data.get(*cursor) != Some(&b'"') {
        return None;
    }
    *cursor += 1;
    let mut escaped = false;
    while let Some(&byte) = data.get(*cursor) {
        *cursor += 1;
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return serde_json::from_slice(&data[start..*cursor]).ok();
        }
    }
    None
}

fn skip_json_value(data: &[u8], mut cursor: usize) -> Option<usize> {
    let opening = *data.get(cursor)?;
    if opening == b'"' {
        parse_json_string(data, &mut cursor)?;
        return Some(cursor);
    }
    if opening == b'{' || opening == b'[' {
        let mut stack = vec![opening];
        cursor += 1;
        let mut escaped = false;
        while let Some(&byte) = data.get(cursor) {
            cursor += 1;
            if escaped {
                escaped = false;
                continue;
            }
            if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                while let Some(&inner) = data.get(cursor) {
                    cursor += 1;
                    if inner == b'\\' {
                        cursor += 1;
                    } else if inner == b'"' {
                        break;
                    }
                }
            } else if byte == b'{' || byte == b'[' {
                stack.push(byte);
            } else if byte == b'}' || byte == b']' {
                let expected = if byte == b'}' { b'{' } else { b'[' };
                if stack.pop()? != expected {
                    return None;
                }
                if stack.is_empty() {
                    return Some(cursor);
                }
            }
        }
        return None;
    }
    while data
        .get(cursor)
        .is_some_and(|byte| !matches!(byte, b',' | b'}' | b']'))
    {
        cursor += 1;
    }
    Some(cursor)
}

pub(super) fn contains_failure_marker(frame: &[u8]) -> bool {
    [
        b"response.failed".as_slice(),
        b"response.incomplete",
        b"response.completed",
        b"\"error\"",
    ]
    .iter()
    .any(|marker| frame.windows(marker.len()).any(|window| window == *marker))
}

/// Rebuilds the frame so every Codex version retries it after `secs`.
///
/// Codex 0.162.0-alpha.8 and later read `error.headers["retry-after"]`. Codex
/// 0.161.0 ignores advice on `server_is_overloaded` but reads "try again in
/// N s" from a `rate_limit_exceeded` message, so the code and message change
/// too. Temporary: SAW-12575 removes this rewrite once lanes run Codex 0.162
/// stable. Newer Codex reads the header first for that code, so both agree. The
/// final stop after the budget is the original frame, unchanged. Other lines
/// keep their order and text.
pub(super) fn with_retry_advice(frame: &[u8], mut event: Value, secs: u64) -> Vec<u8> {
    let Some(error) = event
        .pointer_mut("/response/error")
        .and_then(Value::as_object_mut)
    else {
        return frame.to_vec();
    };
    error.insert("code".into(), Value::String("rate_limit_exceeded".into()));
    let message = error
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("Selected model is at capacity.")
        .to_owned();
    error.insert(
        "message".into(),
        Value::String(format!("{message} Please try again in {secs}s.")),
    );
    let headers = error.entry("headers").or_insert_with(|| json!({}));
    let Some(headers) = headers.as_object_mut() else {
        return frame.to_vec();
    };
    headers.insert("retry-after".into(), Value::String(secs.to_string()));
    rebuild_frame(frame, &event)
}

/// The exhausted stop: the original frame, minus any upstream retry advice,
/// so Codex stops and the board takes over.
pub(super) fn without_retry_advice(frame: Vec<u8>, mut event: Value) -> Vec<u8> {
    let removed = event
        .pointer_mut("/response/error/headers")
        .and_then(Value::as_object_mut)
        .and_then(|headers| {
            let names: Vec<String> = headers
                .keys()
                .filter(|name| {
                    ["retry-after", "retry-after-ms", "x-should-retry"]
                        .iter()
                        .any(|known| name.eq_ignore_ascii_case(known))
                })
                .cloned()
                .collect();
            names.iter().for_each(|name| {
                headers.remove(name);
            });
            (!names.is_empty()).then_some(())
        });
    match removed {
        Some(()) => rebuild_frame(&frame, &event),
        None => frame,
    }
}

/// Writes `event` as the frame's data line; other lines keep their order.
fn rebuild_frame(frame: &[u8], event: &Value) -> Vec<u8> {
    let text = String::from_utf8_lossy(frame);
    let mut out = String::with_capacity(frame.len() + 32);
    let mut wrote_data = false;
    for line in text.lines() {
        if line.starts_with("data:") {
            if !wrote_data {
                out.push_str("data: ");
                out.push_str(&event.to_string());
                out.push('\n');
                wrote_data = true;
            }
        } else if !line.is_empty() {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.push('\n');
    out.into_bytes()
}
