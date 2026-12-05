//! Bounded, secret-free diagnostic sanitization for relay error logs and
//! evidence records.

use std::{collections::BTreeMap, sync::OnceLock};

use axum::http::HeaderMap;
use regex::Regex;
use serde_json::{Value, json};

use super::evidence;

const MAX_ERROR_KEYS: usize = 32;

pub(super) fn normalized_type(kind: &str) -> String {
    if (1..=64).contains(&kind.len())
        && kind.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'_'
        })
    {
        kind.to_owned()
    } else {
        "other".to_owned()
    }
}

pub(super) fn failure_kind(kind: &str, event: Option<&Value>) -> &'static str {
    match kind {
        "error" => "error_event",
        "response.incomplete" => "incomplete",
        "response.failed" => match event
            .and_then(|event| event.pointer("/response/error/code"))
            .and_then(Value::as_str)
        {
            Some("server_is_overloaded") => "overloaded",
            Some("rate_limit_exceeded" | "slow_down") => "rate_limited",
            _ => "other_code",
        },
        _ => "other_code",
    }
}

pub(super) fn partial_failure_event(kind: &str, code: Option<String>) -> Value {
    match code {
        Some(code) if kind == "response.failed" => {
            json!({"type": kind, "response": {"error": {"code": code}}})
        }
        _ => json!({"type": kind}),
    }
}

pub(super) fn failure_detail(event: &Value) -> Value {
    let mut detail = serde_json::Map::new();
    let event_type = event.get("type").and_then(Value::as_str).unwrap_or("other");
    detail.insert("type".into(), Value::String(normalized_type(event_type)));
    let mut error_keys = Vec::new();
    if let Some(response) = event.get("response").and_then(Value::as_object) {
        let mut response_detail = serde_json::Map::new();
        if let Some(value) = response
            .get("status")
            .and_then(Value::as_u64)
            .filter(|status| *status <= 999)
        {
            response_detail.insert("status".into(), json!(value));
        }
        if let Some(error) = response.get("error").and_then(Value::as_object) {
            response_detail.insert("error".into(), error_fields(error));
            error_keys.extend(
                error
                    .keys()
                    .filter_map(|key| allowlisted_error_key(key).map(str::to_owned))
                    .take(MAX_ERROR_KEYS),
            );
        }
        if let Some(reason) = response
            .get("incomplete_details")
            .and_then(Value::as_object)
            .and_then(|details| details.get("reason"))
        {
            response_detail.insert(
                "incomplete_details".into(),
                json!({"reason": bounded_detail_value(reason)}),
            );
        }
        if !response_detail.is_empty() {
            detail.insert("response".into(), Value::Object(response_detail));
        }
    }
    if let Some(error) = event.get("error").and_then(Value::as_object) {
        detail.insert("error".into(), top_level_error_fields(error));
        error_keys.extend(
            error
                .keys()
                .filter_map(|key| allowlisted_error_key(key).map(str::to_owned))
                .take(MAX_ERROR_KEYS),
        );
    } else if event_type == "error"
        && let Some(error) = event.as_object()
    {
        detail.insert("error".into(), top_level_error_fields(error));
        error_keys.extend(
            ["code", "type", "message", "param"]
                .into_iter()
                .filter(|key| error.contains_key(*key))
                .map(str::to_owned),
        );
    }
    if !error_keys.is_empty() {
        error_keys.sort_unstable();
        error_keys.dedup();
        error_keys.truncate(MAX_ERROR_KEYS);
        detail.insert(
            "error_keys".into(),
            Value::Array(error_keys.into_iter().map(Value::String).collect()),
        );
    }
    Value::Object(detail)
}

fn allowlisted_error_key(key: &str) -> Option<&'static str> {
    match key {
        "code" => Some("code"),
        "type" => Some("type"),
        "message" => Some("message"),
        "param" => Some("param"),
        "incomplete_details" => Some("incomplete_details"),
        "headers" => Some("headers"),
        _ => None,
    }
}

pub(super) fn http_failure_detail(body: &Value) -> Value {
    let mut detail = serde_json::Map::new();
    if let Some(error) = body.get("error").and_then(Value::as_object) {
        detail.insert("error".into(), error_fields(error));
    }
    Value::Object(detail)
}

fn error_fields(error: &serde_json::Map<String, Value>) -> Value {
    let mut fields = serde_json::Map::new();
    for key in ["code", "type"] {
        if let Some(value) = error.get(key) {
            fields.insert(key.into(), bounded_detail_value(value));
        }
    }
    insert_message_metadata(error, &mut fields);
    if let Some(reason) = error
        .get("incomplete_details")
        .and_then(Value::as_object)
        .and_then(|details| details.get("reason"))
    {
        fields.insert(
            "incomplete_details".into(),
            json!({"reason": bounded_detail_value(reason)}),
        );
    }
    Value::Object(fields)
}

fn top_level_error_fields(error: &serde_json::Map<String, Value>) -> Value {
    let mut fields = serde_json::Map::new();
    for key in ["code", "type"] {
        if let Some(value) = error.get(key) {
            fields.insert(key.into(), bounded_detail_value(value));
        }
    }
    insert_message_metadata(error, &mut fields);
    Value::Object(fields)
}

fn bounded_detail_value(value: &Value) -> Value {
    let Some(value) = value.as_str() else {
        return Value::String("other".into());
    };
    let value = redact_message(value);
    if (1..=64).contains(&value.len())
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        Value::String(value)
    } else {
        Value::String("other".into())
    }
}

fn insert_message_metadata(
    error: &serde_json::Map<String, Value>,
    fields: &mut serde_json::Map<String, Value>,
) {
    let Some(message) = error.get("message").and_then(Value::as_str) else {
        return;
    };
    let stripped = crate::ansi::strip_escapes_and_controls(message);
    let guarded = redact_message(&stripped);
    fields.insert("message_len".into(), json!(stripped.chars().count()));
    fields.insert("message_class".into(), json!(message_class(&guarded)));
}

fn message_class(message: &str) -> &'static str {
    let message = message.to_ascii_lowercase();
    if message.contains("capacity") || message.contains("overloaded") {
        "capacity"
    } else if message.contains("rate limit") || message.contains("try again") {
        "rate_limit"
    } else {
        "other"
    }
}

pub(super) fn redact_message(text: &str) -> String {
    static SECRET: OnceLock<Regex> = OnceLock::new();
    let secret = SECRET.get_or_init(|| {
        Regex::new(concat!(
            r"eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+",
            r"|\b(?:rt|sk|sess|at)[-_][A-Za-z0-9_-]{16,}",
            r"|(?i:\b(?:basic|bearer)\s+[A-Za-z0-9._~+/=-]{8,})",
            r"|(?i:\b(?:api[_-]?key|token|secret|credential)\s*[:=]\s*[A-Za-z0-9._~+/=-]{8,})",
            r"|(?i:\b(?:cookie|set-cookie)\s*:\s*[A-Za-z0-9._~+/=-]+)",
            r"|[A-Za-z0-9_-]{32,}",
        ))
        .expect("valid regex")
    });
    let plain = crate::ansi::strip_escapes_and_controls(text);
    let cleaned = secret.replace_all(&plain, "[redacted]");
    let mut short: String = cleaned.chars().take(300).collect();
    if cleaned.chars().count() > 300 {
        short.push('…');
    }
    short
}

pub(super) fn evidence_error_code(event: &Value) -> Option<&str> {
    event
        .pointer("/response/error/code")
        .or_else(|| event.pointer("/error/code"))
        .or_else(|| event.pointer("/error/type"))
        .or_else(|| event.get("code"))
        .and_then(Value::as_str)
}

pub(super) fn retry_headers(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for name in ["retry-after", "retry-after-ms", "x-should-retry"] {
        if let Some(value) =
            super::header_str(headers, name).and_then(|value| evidence::retry_header(name, value))
        {
            values.insert(name.into(), value);
        }
    }
    values
}

pub(super) fn failure_retry_headers(
    headers: &HeaderMap,
    event: Option<&Value>,
) -> BTreeMap<String, String> {
    let mut values = retry_headers(headers);
    if let Some(embedded) = event
        .and_then(|event| event.pointer("/response/error/headers"))
        .and_then(Value::as_object)
    {
        for (name, value) in embedded {
            let name = name.to_ascii_lowercase();
            if let Some(value) = value
                .as_str()
                .and_then(|value| evidence::retry_header(&name, value))
            {
                values.insert(name, value);
            }
        }
    }
    values
}
