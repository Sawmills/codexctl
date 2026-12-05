use super::resets_and_status::automatic_reset_attempt;
use super::*;

#[test]
fn explicit_pinned_capacity_stop_is_reported_once_without_switching_accounts() {
    pinned_capacity_receipt("json");
}

#[test]
fn explicit_pinned_capacity_stop_from_real_codex_tui_is_reported_once() {
    pinned_capacity_receipt("tui");
}

#[test]
fn explicit_pinned_historical_redraw_cannot_confirm_a_current_turn() {
    pinned_capacity_receipt("historical");
}

#[test]
fn explicit_pinned_completion_survives_a_later_turn_success() {
    pinned_capacity_receipt("laterturn");
}

#[test]
fn explicit_pinned_missing_native_state_is_visible_without_changing_launch_status() {
    pinned_capacity_receipt("missingstate");
}

#[test]
fn explicit_pinned_startup_native_state_race_does_not_emit_unconfirmed_stop() {
    pinned_capacity_receipt("startup_race");
}

#[test]
fn explicit_pinned_nonmatching_native_state_report_is_ignored() {
    pinned_capacity_receipt("nonmatching");
}

#[test]
#[ignore = "manual installed Codex protocol proof; set SAW13482_REAL_CODEX to the native binary"]
fn explicit_pinned_real_native_capacity_completion() {
    assert!(std::env::var_os("SAW13482_REAL_CODEX").is_some());
    pinned_capacity_receipt("realnative");
}

fn pinned_capacity_receipt(presentation: &str) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    server.import(&server.amir, "other", "other-login", "other-seat");
    let home = server.connected_home();
    store::ensure_private_dir(&home.path().join(".codexctl")).unwrap();
    let upstream = TcpListener::bind("127.0.0.1:0").unwrap();
    let upstream_url = format!("http://{}", upstream.local_addr().unwrap());
    upstream.set_nonblocking(true).unwrap();
    let total_requests = match presentation {
        "laterturn" => 6,
        "realnative" => 16,
        _ => 5,
    };
    let real_native = presentation == "realnative";
    let requests = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        let mut paths = Vec::new();
        let mut response_posts = 0;
        for index in 0..total_requests {
            let mut socket = loop {
                match upstream.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        assert!(std::time::Instant::now() < deadline, "missing native retry");
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    Err(error) => panic!("{error}"),
                }
            };
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut reader = BufReader::new(socket.try_clone().unwrap());
            let mut headers = String::new();
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
                headers.push_str(&line);
            }
            assert!(
                !headers
                    .to_ascii_lowercase()
                    .contains("x-codexctl-launch-id")
            );
            let mut body = vec![0; length];
            paths.push(
                headers
                    .lines()
                    .next()
                    .unwrap()
                    .split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" "),
            );
            reader.read_exact(&mut body).unwrap();
            let is_get = headers.starts_with("GET ");
            let body: &[u8] = if real_native && is_get {
                br#"{"models":[]}"#
            } else {
                br#"{"error":{"code":"server_is_overloaded","message":"Selected model is at capacity. Please try a different model."}}"#
            };
            let status = if (real_native && !is_get) || (!real_native && index < 3) {
                "503 Service Unavailable"
            } else {
                "200 OK"
            };
            write!(socket, "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            socket.write_all(body).unwrap();
            if real_native && !is_get {
                response_posts += 1;
                if response_posts == 3 {
                    break;
                }
            }
        }
        paths
    });
    let port = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = port.local_addr().unwrap().to_string();
    drop(port);
    let relay = relay_fixture::TestRelay::start_upstream(home.path(), &address, &upstream_url);
    let enabled = server.cli(
        home.path(),
        &["relay", "enable", "--listen", &relay.address],
    );
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    if presentation == "realnative" {
        let path = home.path().join(".codex/config.toml");
        let mut config: toml_edit::DocumentMut = std::fs::read_to_string(&path)
            .unwrap_or_default()
            .parse()
            .unwrap();
        config["model_providers"]["codexctl-central"]["request_max_retries"] = toml_edit::value(2);
        config["model_providers"]["codexctl-central"]["stream_max_retries"] = toml_edit::value(0);
        store::atomic_write(&path, config.to_string().as_bytes()).unwrap();
    }
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, hashlib, hmac, json, os, re, sqlite3, sys, time, urllib.error, urllib.request
from pathlib import Path
values = dict(arg.split('=', 1) for arg in sys.argv[1:] if arg.startswith('model_providers.codexctl-central.') and '=' in arg)
url = json.loads(values['model_providers.codexctl-central.base_url']) + '/responses'
headers = dict(re.findall(r'([A-Za-z-]+)\s*=\s*"([^"]*)"', values['model_providers.codexctl-central.http_headers']))
assert os.environ['CODEXCTL_PINNED_ALIAS'] == 'lane'
connection = Path(os.environ['CODEXCTL_PINNED_CONNECTION'])
assert json.loads(connection.read_text())['alias'] == 'lane'
Path.home().joinpath('connection-path').write_text(str(connection))
thread = '11111111-2222-4333-8444-555555555555'
turn = '11111111-2222-4333-8444-666666666666'
headers['thread-id'] = thread
headers['x-codex-turn-metadata'] = json.dumps({'turn_id':turn,'request_kind':'turn','thread_source':'user'})
native = Path.home() / '.codex'
rollout = native / 'sessions' / 'synthetic.jsonl'
rollout.parent.mkdir(parents=True, exist_ok=True)
with sqlite3.connect(native / 'state_5.sqlite') as db:
    db.execute('CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL)')
    db.execute('INSERT INTO threads VALUES (?, ?)', (thread,str(rollout)))
rollout.write_text('')
if os.environ['PRESENTATION'] == 'missingstate':
    (native / 'state_5.sqlite').rename(native / 'state_6.sqlite')
print('SYNTHETIC-STDERR-WARNING', file=sys.stderr, flush=True)
if os.environ['PRESENTATION'] == 'json':
    print('{"type":"thread.started","thread_id":"11111111-2222-4333-8444-555555555555"}', flush=True)
    print('{"type":"turn.started"}', flush=True)
for _ in range(3):
    try:
        urllib.request.urlopen(urllib.request.Request(url, data=b'{"model":"gpt-6.1-sol"}', headers=headers)).read()
    except urllib.error.HTTPError as error:
        assert error.code == 503
        error.read()
if os.environ['PRESENTATION'] == 'startup_race':
    (native / 'state_5.sqlite').rename(native / 'state_6.sqlite')
    diagnostics = Path.home() / '.codexctl' / 'terminal-capacity.jsonl'
    deadline = time.time() + 2
    while time.time() < deadline and (not diagnostics.exists() or 'native_state_unavailable' not in diagnostics.read_text()):
        time.sleep(0.05)
    assert diagnostics.exists() and 'native_state_unavailable' in diagnostics.read_text()
    (native / 'state_6.sqlite').rename(native / 'state_5.sqlite')
if os.environ['PRESENTATION'] == 'nonmatching':
    receipt = json.dumps({
        'thread_id': '99999999-2222-4333-8444-555555555555',
        'launch_id': headers['X-Codexctl-Launch-Id'],
        'turn_id': '99999999-2222-4333-8444-666666666666',
        'action': 'native_state_unavailable',
    }, separators=(',', ':')).encode()
    identity = next((Path.home() / '.codexctl' / 'relay' / 'identity').glob('v1-*.key')).read_bytes()
    address = url.split('/backend-api', 1)[0].removeprefix('http://')
    mac = hmac.new(identity, b'codexctl-terminal-capacity-v1\0' + address.encode() + b'\0' + receipt, hashlib.sha256).digest()
    signature = base64.urlsafe_b64encode(mac).rstrip(b'=').decode()
    response = urllib.request.urlopen(urllib.request.Request(
        url.split('/backend-api', 1)[0] + '/v1/terminal-capacity',
        data=receipt,
        headers={'content-type': 'application/json', 'x-codexctl-receipt': signature},
    ))
    assert response.status == 204
# Unrelated successful traffic must not clear this thread's pending failure.
urllib.request.urlopen(urllib.request.Request(url, data=b'{}', headers=dict(headers, **{'thread-id':'99999999-2222-4333-8444-555555555555'}))).read()
urllib.request.urlopen(urllib.request.Request(url.replace('/responses','/models'), headers=headers)).read()
if os.environ['PRESENTATION'] == 'laterturn':
    later = dict(headers)
    later['x-codex-turn-metadata'] = json.dumps({'turn_id':'99999999-2222-4333-8444-666666666666','request_kind':'turn','thread_source':'user'})
    urllib.request.urlopen(urllib.request.Request(url, data=b'{}', headers=later)).read()
completion = json.loads(Path(os.environ['COMPLETION']).read_text())
completion['payload']['turn_id'] = turn if os.environ['PRESENTATION'] != 'historical' else '99999999-2222-4333-8444-666666666666'
rollout.write_text(json.dumps(completion) + '\n')
if os.environ['PRESENTATION'] == 'json':
    event = '{"type":"turn.failed","error":{"message":"Selected model is at capacity. Please try a different model."}}'
    print(event, flush=True)
    print(event, flush=True)
else:
    data = json.loads(Path(os.environ['TRANSCRIPT']).read_text())['output'].encode()
    # Long terminal redraws, a tall cursor coordinate and repainting an old
    # error are deliberately irrelevant to authoritative native completion.
    sys.stdout.buffer.write(b'\x1b[75;1H' * 10000)
    for offset in range(0, len(data), 97):
        sys.stdout.buffer.write(data[offset:offset+97]); sys.stdout.buffer.flush()
sys.exit(17)
"##).unwrap();
    if presentation == "realnative" {
        store::atomic_write(
            &bin.join("codex"),
            b"#!/bin/sh\nexec \"$SAW13482_REAL_CODEX\" \"$@\"\n",
        )
        .unwrap();
    }
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args([
            "codex",
            "--account",
            "lane",
            "exec",
            "--json",
            "--skip-git-repo-check",
            "--sandbox",
            "read-only",
            "-m",
            "gpt-6.1-sol",
            "synthetic prompt",
        ])
        .env("HOME", home.path())
        .env("PRESENTATION", presentation)
        .env(
            "COMPLETION",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/capacity-native-completion.json"
            ),
        )
        .env(
            "TRANSCRIPT",
            concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/capacity-terminal-tui.json"
            ),
        )
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert_eq!(
        launched.status.code(),
        Some(if presentation == "realnative" { 1 } else { 17 }),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    let paths = requests.join().unwrap();
    if presentation == "realnative" {
        println!("synthetic native paths: {paths:?}");
    }
    if presentation != "realnative" {
        assert!(String::from_utf8_lossy(&launched.stderr).contains("SYNTHETIC-STDERR-WARNING"));
    }
    assert!(!String::from_utf8_lossy(&launched.stdout).contains("SYNTHETIC-STDERR-WARNING"));
    let expected = if presentation == "historical" { 0 } else { 1 };
    let expected_reason = if presentation == "missingstate" {
        "capacity_unconfirmed"
    } else {
        "capacity"
    };
    let metrics = server
        .http
        .get(format!("http://{}/metrics", relay.address))
        .send()
        .unwrap()
        .text()
        .unwrap();
    assert!(
        metrics.contains(&format!(
            "codexctl_relay_lane_stops_total{{reason=\"{expected_reason}\"}} {expected}\n"
        )),
        "{metrics}"
    );
    if presentation == "missingstate" {
        assert!(
            metrics.contains("codexctl_relay_capacity_confirm_unavailable_total 1\n"),
            "{metrics}"
        );
        assert!(
            metrics
                .contains("codexctl_relay_lane_stops_total{reason=\"capacity_unconfirmed\"} 1\n"),
            "{metrics}"
        );
        assert!(
            !metrics.contains("codexctl_relay_lane_stops_total{reason=\"capacity\"} 1\n"),
            "{metrics}"
        );
        assert!(
            !String::from_utf8_lossy(&launched.stderr).contains("terminal_capacity_report_failed")
        );
        let diagnostics =
            std::fs::read_to_string(home.path().join(".codexctl/terminal-capacity.jsonl")).unwrap();
        assert_eq!(
            diagnostics
                .lines()
                .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
                .filter(|row| row["reason"] == "native_state_unavailable")
                .count(),
            1
        );
    } else if matches!(presentation, "startup_race" | "nonmatching") {
        assert!(
            !metrics
                .contains("codexctl_relay_lane_stops_total{reason=\"capacity_unconfirmed\"} 1\n"),
            "{metrics}"
        );
        if presentation == "startup_race" {
            let diagnostics =
                std::fs::read_to_string(home.path().join(".codexctl/terminal-capacity.jsonl"))
                    .unwrap();
            assert!(diagnostics.contains("native_state_unavailable"));
        }
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        let metrics = server
            .http
            .get(format!("{}/metrics", server.url))
            .bearer_auth("synthetic-monitoring-credential-only")
            .send()
            .unwrap()
            .text()
            .unwrap();
        if metrics.contains(&format!(
            "codexctl_central_lane_stops_total{{reason=\"{expected_reason}\"}} {expected}\n"
        )) {
            break;
        }
        assert!(std::time::Instant::now() < deadline, "{metrics}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if presentation != "realnative" {
        let connection = std::fs::read_to_string(home.path().join("connection-path")).unwrap();
        assert!(
            !std::path::Path::new(&connection).exists(),
            "private connection retained"
        );
    }
    assert!(
        !home
            .path()
            .join(".codexctl/central/.active-account")
            .exists()
    );
    assert!(!home.path().join(".codex/auth.json").exists());
}

#[test]
fn relay_enabled_account_launches_keep_the_supported_route_and_private_auth() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let relay = relay_fixture::TestRelay::start(home.path());
    let relay_url = format!("http://{}/backend-api/codex", relay.address);
    let enabled = server.cli(
        home.path(),
        &["relay", "enable", "--listen", &relay.address],
    );
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
    let path = home.path().join(".codex/config.toml");
    let config: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        config["model_providers"]["codexctl-central"]["stream_max_retries"]
            .as_integer()
            .unwrap(),
        12,
        "enabling the relay must preserve the client retry limit for other stream errors"
    );
    assert!(
        config["model_providers"]["codexctl-central"]["http_headers"]
            .as_inline_table()
            .unwrap()
            .is_empty(),
        "the rotating active helper cannot carry a static account label"
    );
    assert_eq!(
        config["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some(relay_url.as_str())
    );
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let after: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        after["model_providers"]["codexctl-central"]["base_url"].as_str(),
        config["model_providers"]["codexctl-central"]["base_url"].as_str()
    );
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before_pointer = std::fs::read(&pointer).unwrap();
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import json, os, subprocess, sys
values = dict(arg.split('=', 1) for arg in sys.argv[1:] if arg.startswith('model_providers.codexctl-central.') and '=' in arg)
assert json.loads(values['model_providers.codexctl-central.base_url']) == os.environ['EXPECTED_RELAY_URL']
assert 'X-Codexctl-Account-Alias' in values['model_providers.codexctl-central.http_headers']
assert 'X-Codexctl-Account-Class' in values['model_providers.codexctl-central.http_headers']
assert values['model_providers.codexctl-central.requires_openai_auth'] == 'false'
assert int(values['model_providers.codexctl-central.stream_max_retries']) == int(os.environ['EXPECTED_STREAM_RETRIES'])
command = json.loads(values['model_providers.codexctl-central.auth.command'])
args = json.loads(values['model_providers.codexctl-central.auth.args'])
assert '--connection' in args and '--active' not in args
import pathlib
alias = json.loads(pathlib.Path(args[args.index('--connection') + 1]).read_text())['alias']
assert json.dumps(alias) in values['model_providers.codexctl-central.http_headers']
result = subprocess.run([command] + args, capture_output=True)
assert result.returncode == 0
print('RELAY-PRIVATE-AUTH-OK')
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    for (args, retries) in [
        (
            &["codex", "--account", "lane", "exec", "synthetic prompt"][..],
            1_i64,
        ),
        (&["codex", "exec", "synthetic prompt"][..], 32_i64),
    ] {
        let mut config: toml_edit::DocumentMut =
            std::fs::read_to_string(&path).unwrap().parse().unwrap();
        config["model_providers"]["codexctl-central"]["stream_max_retries"] =
            toml_edit::value(retries);
        store::atomic_write(&path, config.to_string().as_bytes()).unwrap();
        for action in [
            &["relay", "disable"][..],
            &["relay", "enable", "--listen", relay.address.as_str()][..],
            &["use", "host"][..],
        ] {
            let changed = server.cli(home.path(), action);
            assert!(
                changed.status.success(),
                "{}",
                String::from_utf8_lossy(&changed.stderr)
            );
            let projected: toml_edit::DocumentMut =
                std::fs::read_to_string(&path).unwrap().parse().unwrap();
            assert_eq!(
                projected["model_providers"]["codexctl-central"]["stream_max_retries"].as_integer(),
                Some(retries)
            );
        }
        let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(args)
            .env("HOME", home.path())
            .env(
                "PATH",
                std::env::join_paths(
                    std::iter::once(bin.clone())
                        .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
                )
                .unwrap(),
            )
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env("EXPECTED_STREAM_RETRIES", retries.to_string())
            .env("EXPECTED_RELAY_URL", &relay_url)
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap();
        assert!(
            launched.status.success(),
            "{}",
            String::from_utf8_lossy(&launched.stderr)
        );
        assert!(String::from_utf8_lossy(&launched.stdout).contains("RELAY-PRIVATE-AUTH-OK"));
        assert_eq!(std::fs::read(&pointer).unwrap(), before_pointer);
    }
    drop(relay);
    let refused = server.cli(home.path(), &["use", "host"]);
    assert!(
        !refused.status.success(),
        "activation used a relay that no longer proved identity"
    );
    let after_stop: toml_edit::DocumentMut =
        std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        after_stop["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some(relay_url.as_str())
    );
    let disabled = server.cli(home.path(), &["relay", "disable"]);
    assert!(
        disabled.status.success(),
        "{}",
        String::from_utf8_lossy(&disabled.stderr)
    );
    let restored: toml_edit::DocumentMut = std::fs::read_to_string(&path).unwrap().parse().unwrap();
    assert_eq!(
        restored["model_providers"]["codexctl-central"]["base_url"].as_str(),
        Some("https://chatgpt.com/backend-api/codex")
    );
    assert_eq!(
        restored["model_providers"]["codexctl-central"]["stream_max_retries"].as_integer(),
        Some(32)
    );
}

#[test]
fn a_nested_plain_codex_uses_its_parent_pinned_server_account() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    server.import(&server.amir, "other", "other-login", "other-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let unchanged = [
        ".codex/config.toml",
        ".codex/auth.json",
        ".codexctl/central/.native-active.json",
        ".codexctl/central/.active-account",
    ];
    let before: Vec<_> = unchanged
        .iter()
        .map(|path| std::fs::read(home.path().join(path)).ok())
        .collect();
    let shared_config: toml_edit::DocumentMut =
        std::fs::read_to_string(home.path().join(".codex/config.toml"))
            .unwrap()
            .parse()
            .unwrap();
    let helper = &shared_config["model_providers"]["codexctl-central"]["auth"];
    let shared_helper = json!({
        "command": helper["command"].as_str().unwrap(),
        "args": helper["args"].as_array().unwrap().iter()
            .map(|arg| arg.as_str().unwrap()).collect::<Vec<_>>()
    });
    store::atomic_write(
        &home.path().join("nested-config.json"),
        &serde_json::to_vec(&shared_helper).unwrap(),
    )
    .unwrap();
    let bin = home.path().join("bin");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, json, os, pathlib, subprocess, sys
if sys.argv[1:] == ['nested']:
    helper = json.loads((pathlib.Path.home() / 'nested-config.json').read_text())
    result = subprocess.run([helper['command']] + helper['args'], capture_output=True, text=True)
    assert result.returncode == 0, 'nested token helper refused: ' + result.stderr
    payload = result.stdout.strip().split('.')[1]
    claims = json.loads(base64.urlsafe_b64decode(payload + '=' * (-len(payload) % 4)))
    assert claims['https://api.openai.com/auth']['chatgpt_account_id'] == 'lane-seat', 'nested child escaped its account pin'
    print('NESTED-PIN-OK')
else:
    result = subprocess.run([sys.argv[0], 'nested'], capture_output=True, text=True)
    assert result.returncode == 0, result.stderr
    print(result.stdout, end='')
    # Simulate another unpinned shell switching the shared account while this
    # pinned parent stays alive. The nested child still receives lane-seat.
    helper = json.loads((pathlib.Path.home() / 'nested-config.json').read_text())
    unpinned = os.environ.copy()
    unpinned.pop('CODEXCTL_PINNED_ALIAS', None)
    unpinned.pop('CODEXCTL_PINNED_CONNECTION', None)
    for alias in ['other', 'host']:
        changed = subprocess.run([helper['command'], 'use', alias], env=unpinned, capture_output=True, text=True)
        assert changed.returncode == 0, changed.stderr
        pointer = pathlib.Path.home() / '.codexctl/central/.active-account'
        assert pointer.read_text().strip() == alias
        result = subprocess.run([sys.argv[0], 'nested'], capture_output=True, text=True)
        assert result.returncode == 0, result.stderr
    print('NESTED-PIN-SURVIVES-SWITCH')
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let launched = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["codex", "--account", "lane", "exec", "synthetic prompt"])
        .env("HOME", home.path())
        .env(
            "PATH",
            std::env::join_paths(
                std::iter::once(bin)
                    .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
            )
            .unwrap(),
        )
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(
        launched.status.success(),
        "{}",
        String::from_utf8_lossy(&launched.stderr)
    );
    assert!(String::from_utf8_lossy(&launched.stdout).contains("NESTED-PIN-OK"));
    assert!(String::from_utf8_lossy(&launched.stdout).contains("NESTED-PIN-SURVIVES-SWITCH"));
    for (path, before) in unchanged.iter().zip(before) {
        assert_eq!(std::fs::read(home.path().join(path)).ok(), before, "{path}");
    }
}

#[test]
fn b21_lane_account_launch_pins_one_child_without_switching_the_host() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let config = home.path().join(".codex/config.toml");
    let marker = home.path().join(".codexctl/central/.native-active.json");
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before_config = std::fs::read(&config).unwrap();
    let before_marker = std::fs::read(&marker).unwrap();
    let before_pointer = std::fs::read(&pointer).ok();
    let auth_file = home.path().join(".codex/auth.json");
    let before_auth = std::fs::read(&auth_file).ok();
    let bin = home.path().join("bin");
    let cwd = home.path().join("project");
    std::fs::create_dir(&cwd).unwrap();
    let capture = home.path().join("child.json");
    store::atomic_write(&bin.join("codex"), br##"#!/usr/bin/env python3
import base64, json, os, pathlib, subprocess, sys
args = sys.argv[1:]
connection = None
helper_command = None
for arg in args:
    command_prefix = 'model_providers.codexctl-central.auth.command='
    if arg.startswith(command_prefix):
        helper_command = json.loads(arg[len(command_prefix):])
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
        if '--connection' in helper:
            saved = json.loads(pathlib.Path(helper[helper.index('--connection') + 1]).read_text())
            connection = {'alias': saved.get('alias'), 'account_id': saved['account_id']}
token = subprocess.run([helper_command] + helper, capture_output=True, text=True)
assert token.returncode == 0, token.stderr
payload = token.stdout.strip().split('.')[1]
claims = json.loads(base64.urlsafe_b64decode(payload + '=' * (-len(payload) % 4)))
assert claims['https://api.openai.com/auth']['chatgpt_account_id'] == 'lane-seat'
active = subprocess.run([helper_command, 'central-token', '--active'], capture_output=True)
assert active.returncode == 0 and active.stdout == token.stdout.encode(), active.stderr
pathlib.Path(os.environ['B21_MODE']).write_text('exhausted-weekly')
# Exercise a new native billing observation beyond the recent-token guard.
clock = pathlib.Path(os.environ['B21_MODE']).with_name('retry-clock')
clock.write_text(str(int(clock.read_text()) + 61000))
exhausted = subprocess.run([helper_command] + helper, capture_output=True, text=True)
assert exhausted.returncode == 1 and 'exhausted' in exhausted.stderr, exhausted.stderr
pathlib.Path(os.environ['B21_MODE']).write_text('normal')
pathlib.Path(os.environ['B21_CAPTURE']).write_text(json.dumps({'args': args, 'cwd': os.getcwd(), 'connection': connection}))
sys.exit(23)
"##).unwrap();
    std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let search_path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    // Match Codex's real global Append option. Clap propagates the deepest
    // subcommand's values upwards; config flags at different levels do not merge.
    let config_arg = clap::Arg::new("config")
        .short('c')
        .long("config")
        .action(clap::ArgAction::Append)
        .global(true);
    let session_command = |name| {
        clap::Command::new(name)
            .arg(clap::Arg::new("session"))
            .arg(clap::Arg::new("prompt"))
    };
    let parser = clap::Command::new("codex")
        .arg(config_arg)
        .arg(clap::Arg::new("cd").long("cd").global(true))
        .arg(clap::Arg::new("model").short('m').global(true))
        .arg(clap::Arg::new("prompt"))
        .subcommand(session_command("resume"))
        .subcommand(clap::Command::new("exec").subcommand(session_command("resume")));
    for args in [
        vec!["resume", "old-session", "--", "keep this prompt"],
        vec!["new prompt"],
        vec![
            "resume",
            "old-session",
            "-m",
            "gpt-6-astra",
            "-c",
            "model_reasoning_effort=high",
        ],
        vec![
            "exec",
            "resume",
            "old-session",
            "--config=model_reasoning_effort=high",
        ],
        vec!["resume", "old-session", "-c=model_reasoning_effort=high"],
        vec![
            "resume",
            "old-session",
            "--config",
            "model_reasoning_effort=high",
        ],
        vec![
            "-cmodel_reasoning_effort=low",
            "resume",
            "old-session",
            "-c",
            "model_reasoning_effort=high",
            "--",
            "-c literal prompt",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(["codex", "--account", "lane"])
            .args(&args)
            .env("HOME", home.path())
            .env("PATH", &search_path)
            .env("B21_CAPTURE", &capture)
            .env("B21_MODE", server.root.path().join("mode"))
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .current_dir(&cwd)
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(23),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let child: Value = serde_json::from_slice(&std::fs::read(&capture).unwrap()).unwrap();
        assert_eq!(
            child["connection"],
            json!({"alias":"lane", "account_id":"lane-seat"})
        );
        let argv: Vec<&str> = child["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let parsed = parser
            .clone()
            .try_get_matches_from(std::iter::once("codex").chain(argv.iter().copied()))
            .unwrap();
        let effective: Vec<&str> = parsed
            .get_many::<String>("config")
            .unwrap()
            .map(String::as_str)
            .collect();
        assert!(
            effective
                .iter()
                .any(|value| value.starts_with("model_providers.codexctl-central.auth.args=")),
            "Codex lost the private helper overrides: {effective:?}"
        );
        if args
            .iter()
            .any(|arg| arg.contains("model_reasoning_effort=high"))
        {
            assert_eq!(
                effective
                    .iter()
                    .rfind(|value| value.starts_with("model_reasoning_effort=")),
                Some(&"model_reasoning_effort=high")
            );
        }
        let mut leaf = &parsed;
        while let Some((_, subcommand)) = leaf.subcommand() {
            leaf = subcommand;
        }
        if args.contains(&"--") {
            assert_eq!(
                leaf.get_one::<String>("prompt").map(String::as_str),
                args.last().copied()
            );
        }
        assert!(!argv.contains(&"--account"));
        assert!(argv.contains(&"model_provider=\"codexctl-central\""));
        assert!(!argv.iter().any(|a| a.contains("ChatGPT-Account-ID")));
        assert_eq!(child["cwd"], cwd.canonicalize().unwrap().to_str().unwrap());
        assert_eq!(std::fs::read(&config).unwrap(), before_config);
        assert_eq!(std::fs::read(&marker).unwrap(), before_marker);
        assert_eq!(std::fs::read(&pointer).ok(), before_pointer);
        assert_eq!(std::fs::read(&auth_file).ok(), before_auth);
    }
}

#[test]
fn b21_rate_reads_a_fixture_database_without_writing_it_or_inventing_token_rates() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"rate-distinct-reset").unwrap();
    server.import(
        &server.amir,
        "unattributed",
        "personal-login",
        "personal-seat",
    );
    let home = server.connected_home();
    let status = server.cli(home.path(), &["status", "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_ne!(
        status["accounts"][0]["primary_resets_at"],
        status["accounts"][0]["secondary_resets_at"]
    );
    let database = home.path().join(".codex/logs_2.sqlite");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let fixture = Command::new("python3").args(["-c", r#"
import sqlite3, sys, time
now = int(time.time())
db = sqlite3.connect(sys.argv[1])
db.execute('CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)')
db.executemany('INSERT INTO logs VALUES (?, ?, ?)', [
    (now-2000, 'pid:300:00000000-0000-0000-0000-000000000000', '/codex/responses status=429'),
    (now-15, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102444800"}'),
    (now-10, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/codex/responses status=429'),
    (now-8, 'pid:302:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb', '/codex/responses status=429'),
    (now-7, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/codex/responses status=500'),
    (now-5, 'pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa', '/other/endpoint status=200'),
])
db.commit()
db.close()
"#]).arg(&database).output().unwrap();
    assert!(fixture.status.success());
    let before = std::fs::read(&database).unwrap();
    let output = server.cli(home.path(), &["rate", "--json", "--minutes", "10"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report.as_object().unwrap().len(), 4);
    assert_eq!(report["window_minutes"], 10);
    assert!(!report["host"].as_str().unwrap().is_empty());
    assert!(chrono::DateTime::parse_from_rfc3339(report["generated_at"].as_str().unwrap()).is_ok());
    let rows = report["accounts"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows.iter()
            .find(|r| r["account"] == "unattributed")
            .unwrap(),
        &json!({
            "account":"unattributed", "weekly_used_percent":37.0, "responses_ok":1,
            "responses_429":1, "rate_429":0.5, "processes":1, "pids":[301], "owned_pids":[]
        })
    );
    assert_eq!(
        rows.iter()
            .find(|r| r["account"] == ".unattributed")
            .unwrap(),
        &json!({
            "account":".unattributed", "weekly_used_percent":null, "responses_ok":0,
            "responses_429":1, "rate_429":1.0, "processes":1, "pids":[302], "owned_pids":[]
        })
    );
    assert_eq!(std::fs::read(&database).unwrap(), before);
    assert!(
        !home
            .path()
            .join(".codexctl/central/.native-active.json")
            .exists()
    );
    assert!(
        !home
            .path()
            .join(".codexctl/central/.active-account")
            .exists()
    );
}

#[test]
fn b30_lane_account_scopes_billing_consent_and_allows_approved_exhaustion() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, plan, allow_billing, message) in [
        ("open-spend-cap", "business", false, "--allow-billing"),
        ("open-spend-cap", "business", true, ""),
        ("exhausted-weekly", "pro", false, "exhausted"),
        ("exhausted-weekly", "pro", true, ""),
    ] {
        let server = Server::start();
        server.import(&server.amir, "host", "host-login", "host-seat");
        let home = server.connected_home();
        assert!(server.cli(home.path(), &["use", "host"]).status.success());
        let mut selected_auth = auth("lane-login", "lane-seat");
        let access = selected_auth["tokens"]["access_token"].as_str().unwrap();
        let mut claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(access.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap();
        claims["https://api.openai.com/auth"]["chatgpt_plan_type"] = json!(plan);
        selected_auth["tokens"]["access_token"] = json!(format!(
            "header.{}.",
            URL_SAFE_NO_PAD.encode(serde_json::to_vec(&claims).unwrap())
        ));
        let imported = server
            .http
            .post(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .json(&json!({"alias":"lane", "auth":selected_auth}))
            .send()
            .unwrap();
        assert_eq!(imported.status(), 200);
        store::atomic_write(&server.root.path().join("mode"), mode.as_bytes()).unwrap();
        let config = home.path().join(".codex/config.toml");
        let before = std::fs::read(&config).unwrap();
        let bin = home.path().join("bin");
        let capture = home.path().join("child-launched");
        store::atomic_write(
            &bin.join("codex"),
            br#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys
for arg in sys.argv:
    prefix = 'model_providers.codexctl-central.auth.command='
    if arg.startswith(prefix):
        command = json.loads(arg[len(prefix):])
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
for _ in range(2):
    token = subprocess.run([command] + helper, capture_output=True, text=True)
    assert token.returncode == 0, token.stderr
    assert token.stdout.strip()
pathlib.Path(os.environ['B21_CAPTURE']).touch()
"#,
        )
        .unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let search_path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
        command.args(["codex", "--account", "lane"]);
        if allow_billing {
            command.arg("--allow-billing");
        }
        let output = command
            .arg("a prompt")
            .env("HOME", home.path())
            .env("PATH", search_path)
            .env("B21_CAPTURE", &capture)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(if message.is_empty() { 0 } else { 1 }),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains(message));
        assert_eq!(capture.exists(), message.is_empty());
        assert!(!home.path().join(".codexctl/central/lane.json").exists());
        if message.is_empty() {
            let unapproved = server.cli(home.path(), &["codex", "--account", "lane", "a prompt"]);
            assert_eq!(unapproved.status.code(), Some(1));
            let refusal = if mode == "exhausted-weekly" {
                "server account lane is exhausted; choose another account (no reset was redeemed)"
            } else {
                "--allow-billing"
            };
            assert!(String::from_utf8_lossy(&unapproved.stderr).contains(refusal));
        }
        if mode == "exhausted-weekly" && allow_billing {
            assert!(String::from_utf8_lossy(&output.stderr).contains(
                "codexctl: lane is exhausted; running on ChatGPT credits (--allow-billing)"
            ));
        }
        assert_eq!(std::fs::read(&config).unwrap(), before);
    }
}

#[test]
fn b21_rate_reads_wal_and_keeps_ambiguous_or_missing_process_evidence_unattributed() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "first", "first-login", "first-seat");
    server.import(&server.amir, "second", "second-login", "second-seat");
    let home = server.connected_home();
    let database = home.path().join(".codex/logs_2.sqlite");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(&database).unwrap();
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT);",
    )
    .unwrap();
    let now = chrono::Utc::now().timestamp();
    for (process, body) in [
        (
            Some("pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
            "/codex/responses status=200 headers={\"x-codex-primary-reset-at\": \"4102444800\"}",
        ),
        (
            Some("pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa"),
            "/codex/responses status=429",
        ),
        (
            Some("pid:301:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb"),
            "/codex/responses status=429",
        ),
        (None, "/codex/responses status=429"),
        (Some("unknown-format"), "/codex/responses status=201"),
    ] {
        db.execute(
            "INSERT INTO logs VALUES (?1, ?2, ?3)",
            rusqlite::params![now, process, body],
        )
        .unwrap();
    }
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["accounts"],
        json!([{
            "account":".unattributed", "weekly_used_percent":null,
            "responses_ok":2, "responses_429":3, "rate_429":0.6,
            "processes":3, "pids":[301], "owned_pids":[]
        },
        {"account":"first", "weekly_used_percent":37.0, "responses_ok":0, "responses_429":0, "rate_429":0.0, "processes":0, "pids":[], "owned_pids":[]},
        {"account":"second", "weekly_used_percent":37.0, "responses_ok":0, "responses_429":0, "rate_429":0.0, "processes":0, "pids":[], "owned_pids":[]}
        ])
    );
    // Keep the writer open until after the command so the response rows are in WAL.
    drop(db);
}

struct B21Lane {
    launcher: std::process::Child,
    child_pid: i32,
    connection: std::path::PathBuf,
}

impl B21Lane {
    fn start(home: &std::path::Path, name: &str) -> Self {
        Self::start_with_mode(home, name, false)
    }

    fn start_with_mode(home: &std::path::Path, name: &str, automatic: bool) -> Self {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        store::atomic_write(&bin.join("codex"), br#"#!/usr/bin/env python3
import json, os, pathlib, signal, sys, time
if os.environ.get('B29_IGNORE_HUP') == '1':
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
for arg in sys.argv:
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
        path = helper[helper.index('--connection') + 1]
pathlib.Path(os.environ['B21_READY']).write_text(json.dumps({'pid': os.getpid(), 'connection': path}))
while True: time.sleep(0.1)
"#).unwrap();
        std::fs::set_permissions(bin.join("codex"), std::fs::Permissions::from_mode(0o700))
            .unwrap();
        let ready = home.join(name);
        let path = std::env::join_paths(
            std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
        )
        .unwrap();
        let mut launcher = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(if automatic {
                vec!["codex", "a prompt"]
            } else {
                vec!["codex", "--account", "lane", "--allow-billing", "a prompt"]
            })
            .env("HOME", home)
            .env("PATH", path)
            .env("B21_READY", &ready)
            .env(
                "B29_IGNORE_HUP",
                if name == "orphan-lease" { "1" } else { "0" },
            )
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .spawn()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let data: Value = loop {
            if let Ok(bytes) = std::fs::read(&ready)
                && let Ok(data) = serde_json::from_slice(&bytes)
            {
                break data;
            }
            assert!(
                launcher.try_wait().unwrap().is_none(),
                "launcher exited before child ready"
            );
            assert!(std::time::Instant::now() < deadline, "child did not start");
            std::thread::sleep(Duration::from_millis(20));
        };
        Self {
            launcher,
            child_pid: data["pid"].as_i64().unwrap() as i32,
            connection: data["connection"].as_str().unwrap().into(),
        }
    }

    fn signal_and_wait(&mut self, signal: i32) -> std::process::ExitStatus {
        assert_eq!(unsafe { libc::kill(self.launcher.id() as i32, signal) }, 0);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = self.launcher.try_wait().unwrap() {
                return status;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "launcher ignored signal"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for B21Lane {
    fn drop(&mut self) {
        let _ = self.launcher.kill();
        let _ = self.launcher.wait();
        unsafe {
            libc::kill(self.child_pid, libc::SIGKILL);
        }
    }
}

#[test]
fn nested_helpers_refuse_mismatched_and_expired_server_launch_pins() {
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let mut first = B21Lane::start(home.path(), "first");
    let mut second = B21Lane::start(home.path(), "second");
    let helper =
        |args: &[&str], alias: Option<&str>, pin: Option<&std::path::Path>, local: bool| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
            command
                .args(args)
                .env("HOME", home.path())
                .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
                .env_remove("CODEX_HOME")
                .env_remove("CODEXCTL_PINNED_ALIAS")
                .env_remove("CODEXCTL_PINNED_CONNECTION");
            if let Some(alias) = alias {
                command.env("CODEXCTL_PINNED_ALIAS", alias);
            }
            if let Some(pin) = pin {
                command.env("CODEXCTL_PINNED_CONNECTION", pin);
            }
            if local {
                command.env("CODEX_HOME", home.path().join("local-home"));
            }
            command.output().unwrap()
        };
    let active = ["central-token", "--active"];
    let token = helper(&active, Some("lane"), Some(&first.connection), false);
    assert!(
        token.status.success(),
        "{}",
        String::from_utf8_lossy(&token.stderr)
    );
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(
                std::str::from_utf8(&token.stdout)
                    .unwrap()
                    .trim()
                    .split('.')
                    .nth(1)
                    .unwrap(),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        claims["https://api.openai.com/auth"]["chatgpt_account_id"],
        "lane-seat"
    );
    let missing = first.connection.with_file_name("missing.json");
    for (alias, pin, local) in [
        (Some("host"), Some(first.connection.as_path()), false),
        (None, Some(first.connection.as_path()), false),
        (Some("lane"), None, false),
        (Some("lane"), Some(missing.as_path()), false),
        (Some("lane"), Some(first.connection.as_path()), true),
    ] {
        let refused = helper(&active, alias, pin, local);
        assert!(
            !refused.status.success(),
            "invalid pin returned credentials"
        );
        assert!(refused.stdout.is_empty(), "invalid pin printed credentials");
    }
    // Even another live launch of this alias has its own consent and lifetime.
    let refused = helper(
        &[
            "central-token",
            "--connection",
            second.connection.to_str().unwrap(),
        ],
        Some("lane"),
        Some(&first.connection),
        false,
    );
    assert!(!refused.status.success());
    assert!(refused.stdout.is_empty());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("another pinned connection"));
    assert_eq!(first.signal_and_wait(libc::SIGTERM).code(), Some(143));
    let refused = helper(&active, Some("lane"), Some(&first.connection), false);
    assert!(
        !refused.status.success(),
        "expired pin used the active account"
    );
    assert!(refused.stdout.is_empty());
    assert_eq!(second.signal_and_wait(libc::SIGTERM).code(), Some(143));
}

#[test]
fn b21_signals_remove_launch_approval_and_reap_the_child() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    for signal in [libc::SIGHUP, libc::SIGTERM] {
        let mut lane = B21Lane::start(home.path(), &format!("ready-{signal}"));
        let status = lane.signal_and_wait(signal);
        assert!(
            !lane.connection.parent().unwrap().exists(),
            "signal left launch approval behind"
        );
        assert_eq!(status.code(), Some(128 + signal));
        assert_ne!(
            unsafe { libc::kill(lane.child_pid, 0) },
            0,
            "child was not reaped"
        );
    }
}

#[test]
fn b21_launch_and_disconnect_sweep_orphans_but_keep_live_lanes() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let mut orphan = B21Lane::start(home.path(), "orphan");
    orphan.signal_and_wait(libc::SIGKILL);
    assert!(orphan.connection.exists());
    let output = server.cli(
        home.path(),
        &[
            "central-token",
            "--connection",
            orphan.connection.to_str().unwrap(),
        ],
    );
    assert!(
        !output.status.success(),
        "orphaned approval remained usable"
    );
    let mut live = B21Lane::start(home.path(), "live");
    assert!(!orphan.connection.parent().unwrap().exists());
    let mut second = B21Lane::start(home.path(), "second");
    assert!(live.connection.exists(), "sweep removed a live lane");
    second.signal_and_wait(libc::SIGKILL);
    let disconnected = server.cli(home.path(), &["disconnect"]);
    assert!(
        disconnected.status.success(),
        "{}",
        String::from_utf8_lossy(&disconnected.stderr)
    );
    assert!(!second.connection.parent().unwrap().exists());
    assert!(
        live.connection.exists(),
        "disconnect sweep removed a live lane"
    );
    live.signal_and_wait(libc::SIGTERM);
}

#[test]
fn b21_signal_reaps_child_even_when_cleanup_fails() {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let mut lane = B21Lane::start(home.path(), "cleanup-failure");
    let directory = lane.connection.parent().unwrap().to_owned();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    let status = lane.signal_and_wait(libc::SIGTERM);
    // Restore permissions even when the regression fails, so test cleanup works.
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(status.code(), Some(1), "cleanup error must be reported");
    assert_ne!(
        unsafe { libc::kill(lane.child_pid, 0) },
        0,
        "cleanup error stranded the child"
    );
    let helper = server.cli(
        home.path(),
        &[
            "central-token",
            "--connection",
            lane.connection.to_str().unwrap(),
        ],
    );
    assert!(
        !helper.status.success(),
        "failed cleanup left a usable approval"
    );
}

#[test]
fn b21b_rate_attributes_declared_five_hour_and_weekly_windows() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"rate-distinct-reset").unwrap();
    server.import(&server.amir, "standard", "standard-login", "standard-seat");
    let home = server.connected_home();
    let status = server.cli(home.path(), &["status", "--json"]);
    let status: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(status["accounts"][0]["primary_window_seconds"], 18000);
    assert_eq!(status["accounts"][0]["secondary_window_seconds"], 604800);
    let database = home.path().join(".codex/logs_2.sqlite");
    std::fs::create_dir_all(database.parent().unwrap()).unwrap();
    let db = rusqlite::Connection::open(database).unwrap();
    db.execute_batch("CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)")
        .unwrap();
    let now = chrono::Utc::now().timestamp();
    for (process, body) in [
        (
            "pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            r#"/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102440000", "x-codex-primary-window-minutes": "300"}"#,
        ),
        (
            "pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            "/codex/responses status=429",
        ),
        (
            "pid:302:bbbbbbbb-bbbb-bbbb-bbbb-bbbbbbbbbbbb",
            r#"/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102444800", "x-codex-primary-window-minutes": "10080"}"#,
        ),
        // The reset matches the short window but the declared duration does not.
        (
            "pid:303:cccccccc-cccc-cccc-cccc-cccccccccccc",
            r#"/codex/responses status=429 headers={"x-codex-primary-reset-at": "4102440000", "x-codex-primary-window-minutes": "10080"}"#,
        ),
        // Missing duration can use a known reset; a malformed duration cannot.
        (
            "pid:301:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa",
            r#"/codex/responses status=200 headers={"x-codex-primary-reset-at": "4102440000"}"#,
        ),
        (
            "pid:303:cccccccc-cccc-cccc-cccc-cccccccccccc",
            r#"/codex/responses status=429 headers={"x-codex-primary-reset-at": "4102440000", "x-codex-primary-window-minutes": "invalid"}"#,
        ),
    ] {
        db.execute(
            "INSERT INTO logs VALUES (?1, ?2, ?3)",
            rusqlite::params![now, process, body],
        )
        .unwrap();
    }
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        report["accounts"],
        json!([
            {"account":".unattributed", "weekly_used_percent":null, "responses_ok":0,
             "responses_429":2, "rate_429":1.0, "processes":1, "pids":[303], "owned_pids":[]},
            {"account":"standard", "weekly_used_percent":37.0, "responses_ok":3,
             "responses_429":1, "rate_429":0.25, "processes":2, "pids":[301,302], "owned_pids":[]}
        ])
    );
}

#[test]
fn b21d_rate_lists_every_server_account_without_traffic_or_a_log_database() {
    let server = Server::start();
    server.import(&server.amir, "idle-a", "login-a", "seat-a");
    server.import(&server.amir, "idle-b", "login-b", "seat-b");
    let home = server.connected_home();
    let database = home.path().join(".codex/logs_2.sqlite");
    for with_database in [false, true] {
        if with_database {
            std::fs::create_dir_all(database.parent().unwrap()).unwrap();
            rusqlite::Connection::open(&database)
                .unwrap()
                .execute_batch(
                    "CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)",
                )
                .unwrap();
        }
        let output = server.cli(home.path(), &["rate", "--json"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        let rows = report["accounts"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for (row, alias) in rows.iter().zip(["idle-a", "idle-b"]) {
            assert_eq!(row["account"], alias);
            assert_eq!(row["responses_ok"], 0);
            assert_eq!(row["responses_429"], 0);
            assert_eq!(row["rate_429"], 0.0);
            assert_eq!(row["processes"], 0);
            assert_eq!(row["pids"], json!([]));
        }
        assert_eq!(database.exists(), with_database);
    }
}

#[test]
fn b21d_rate_keeps_live_launch_and_host_ownership_without_responses() {
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let mut lane = B21Lane::start(home.path(), "ownership-ready");
    // A real, idle process named codex, with the same host environment.
    let plain_bin = home.path().join("plain");
    std::fs::create_dir(&plain_bin).unwrap();
    std::fs::copy("/bin/sleep", plain_bin.join("codex")).unwrap();
    let plain = Command::new(plain_bin.join("codex"))
        .arg("120")
        .env("HOME", home.path())
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let plain = ChildGuard(plain);
    let output = server.cli(home.path(), &["rate", "--json", "--minutes", "1"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let rows = report["accounts"].as_array().unwrap();
    let host = rows.iter().find(|r| r["account"] == "host").unwrap();
    let pinned = rows.iter().find(|r| r["account"] == "lane").unwrap();
    assert_eq!(
        host["owned_pids"],
        json!([{"pid":plain.0.id(),"source":"host-default"}])
    );
    assert_eq!(
        pinned["owned_pids"],
        json!([{"pid":lane.child_pid,"source":"launch"}])
    );
    for row in rows {
        assert_eq!(row["responses_ok"], 0);
        assert_eq!(row["processes"], 0);
    }
    // Even a held lock must not make a reused launcher PID authoritative.
    let owner_file = lane.connection.with_file_name("owner.json");
    let original = std::fs::read(&owner_file).unwrap();
    let mut owner: Value = serde_json::from_slice(&original).unwrap();
    owner["incarnation"] = json!("previous-incarnation");
    store::atomic_write(&owner_file, &serde_json::to_vec(&owner).unwrap()).unwrap();
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["accounts"][1]["owned_pids"], json!([]));
    store::atomic_write(&owner_file, &original).unwrap();

    // The host pointer moves the default process, while the launch stays pinned.
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["accounts"][0]["owned_pids"], json!([]));
    let owned = report["accounts"][1]["owned_pids"].as_array().unwrap();
    assert_eq!(owned.len(), 2);
    assert!(owned.contains(&json!({"pid":lane.child_pid,"source":"launch"})));
    assert!(owned.contains(&json!({"pid":plain.0.id(),"source":"host-default"})));
    let pids: Vec<_> = owned
        .iter()
        .map(|row| row["pid"].as_u64().unwrap())
        .collect();
    assert!(pids.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(server.cli(home.path(), &["use", "host"]).status.success());

    // A crash leaves the child and directory alive, but the ownership is stale.
    lane.signal_and_wait(libc::SIGKILL);
    let output = server.cli(home.path(), &["rate", "--json"]);
    assert!(output.status.success());
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    let pinned = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["account"] == "lane")
        .unwrap();
    assert_eq!(pinned["owned_pids"], json!([]));
}

#[test]
fn b21d_log_ownership_requires_a_live_process_and_evidence_from_its_lifetime() {
    let server = Server::start();
    store::atomic_write(&server.root.path().join("mode"), b"status-reset").unwrap();
    server.import(&server.amir, "legacy", "legacy-login", "legacy-seat");
    let home = server.connected_home();
    let binary = home.path().join("codex");
    std::fs::copy("/bin/sleep", &binary).unwrap();
    let child = Command::new(binary)
        .arg("120")
        .env("HOME", home.path())
        .env("CODEXCTL_PINNED_ALIAS", "legacy")
        .env_remove("CODEX_HOME")
        .spawn()
        .unwrap();
    struct ChildGuard(std::process::Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut child = ChildGuard(child);
    std::fs::create_dir_all(home.path().join(".codex")).unwrap();
    let db = rusqlite::Connection::open(home.path().join(".codex/logs_2.sqlite")).unwrap();
    db.execute_batch("CREATE TABLE logs (ts INTEGER, process_uuid TEXT, feedback_log_body TEXT)")
        .unwrap();
    let process = format!("pid:{}:aaaaaaaa-aaaa-aaaa-aaaa-aaaaaaaaaaaa", child.0.id());
    let header = r#"/codex/responses status=200 headers={"x-codex-primary-reset-at":"4102444800"}"#;
    db.execute(
        "INSERT INTO logs VALUES (?1, ?2, ?3)",
        rusqlite::params![chrono::Utc::now().timestamp() - 3600, process, header],
    )
    .unwrap();
    let read = || {
        let output = server.cli(home.path(), &["rate", "--json", "--minutes", "120"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    // Reused PID in historical traffic is not current ownership.
    assert_eq!(read()["accounts"][0]["owned_pids"], json!([]));
    // Keep the live row strictly after the process start second. A row in the
    // same second is intentionally ambiguous under the PID reuse guard.
    std::thread::sleep(Duration::from_secs(2));
    db.execute(
        "INSERT INTO logs VALUES (?1, ?2, ?3)",
        rusqlite::params![chrono::Utc::now().timestamp(), process, header],
    )
    .unwrap();
    let report = read();
    assert_eq!(
        report["accounts"][0]["owned_pids"],
        json!([{"pid":child.0.id(),"source":"log"}])
    );
    assert_eq!(report["accounts"][0]["responses_ok"], 2);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        let bin = home.path().join("broken-bin");
        std::fs::create_dir(&bin).unwrap();
        store::atomic_write(&bin.join("ps"), b"#!/bin/sh\nexit 127\n").unwrap();
        std::fs::set_permissions(bin.join("ps"), std::fs::Permissions::from_mode(0o700)).unwrap();
        let fallback = Command::new(env!("CARGO_BIN_EXE_codexctl"))
            .args(["rate", "--json", "--minutes", "120"])
            .env("HOME", home.path())
            .env("PATH", &bin)
            .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
            .env_remove("CODEX_HOME")
            .env_remove("CODEXCTL_PINNED_ALIAS")
            .output()
            .unwrap();
        assert!(
            fallback.status.success(),
            "{}",
            String::from_utf8_lossy(&fallback.stderr)
        );
        let fallback_report: Value = serde_json::from_slice(&fallback.stdout).unwrap();
        assert_eq!(
            fallback_report["accounts"][0]["owned_pids"],
            json!([{"pid":child.0.id(),"source":"log"}])
        );
    }
    child.0.kill().unwrap();
    child.0.wait().unwrap();
    let report = read();
    assert_eq!(report["accounts"][0]["owned_pids"], json!([]));
    assert_eq!(report["accounts"][0]["pids"], json!([child.0.id()]));
}

#[test]
fn b21d_rate_waits_for_a_launch_to_finish_creating_its_owner_lock() {
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let lanes = home.path().join(".codexctl/central/lanes");
    std::fs::create_dir_all(&lanes).unwrap();
    let sweep = std::fs::File::create(lanes.join("sweep.lock")).unwrap();
    sweep.lock().unwrap();
    // Reproduce the launcher's create-file -> acquire-lock interval, with the
    // same sweep lease held by run_pinned_codex throughout directory creation.
    let launch = lanes.join("launch-in-progress");
    std::fs::create_dir(&launch).unwrap();
    let owner = std::fs::File::create(launch.join("owner.lock")).unwrap();
    let mut report = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["rate", "--json"])
        .env("HOME", home.path())
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    while std::time::Instant::now() < deadline {
        assert!(
            report.try_wait().unwrap().is_none(),
            "rate read a half-created launch without the sweep lease"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    owner
        .try_lock()
        .expect("rate must not take a new launch's owner lock");
    sweep.unlock().unwrap();
    let output = report.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
#[cfg(target_os = "linux")]
fn b21d_rate_warns_and_keeps_launch_ownership_when_ps_is_unavailable() {
    check_rate_with_unavailable_ps(true);
}

#[test]
#[cfg(not(target_os = "linux"))]
fn b21d_rate_warns_without_claiming_the_launcher_when_ps_is_unavailable() {
    check_rate_with_unavailable_ps(false);
}

fn check_rate_with_unavailable_ps(expect_child: bool) {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    let mut lane = B21Lane::start(home.path(), "ps-missing-ready");
    let bin = home.path().join("broken-bin");
    std::fs::create_dir(&bin).unwrap();
    store::atomic_write(
        &bin.join("ps"),
        b"#!/bin/sh
exit 127
",
    )
    .unwrap();
    std::fs::set_permissions(bin.join("ps"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["rate", "--json"])
        .env("HOME", home.path())
        .env("PATH", &bin)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["warnings"]
            .as_array()
            .is_some_and(|warnings| !warnings.is_empty())
    );
    let lane_row = report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == "lane")
        .unwrap();
    assert_eq!(
        lane_row["owned_pids"],
        if expect_child {
            json!([{"pid":lane.child_pid,"source":"launch"}])
        } else {
            json!([])
        }
    );
    let text = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .args(["rate"])
        .env("HOME", home.path())
        .env("PATH", &bin)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .output()
        .unwrap();
    assert!(text.status.success());
    assert!(String::from_utf8_lossy(&text.stderr).contains("warning:"));
    assert!(String::from_utf8_lossy(&text.stdout).contains("Owned PIDs"));
    if expect_child {
        assert!(String::from_utf8_lossy(&text.stdout).contains(&lane.child_pid.to_string()));
    }
    lane.signal_and_wait(libc::SIGTERM);
}

#[test]
fn dashboard_review_snapshot_failure_has_html_recovery() {
    let issuer = EnrollmentServer::start(company_identity());
    let cookie = issuer.dashboard_cookie();
    for registry in ["devices.json", "users.json"] {
        let path = issuer.server.root.path().join("state").join(registry);
        let original = std::fs::read(&path).unwrap_or_else(|_| b"[]".to_vec());
        store::atomic_write(&path, b"invalid registry").unwrap();
        let response = issuer
            .server
            .http
            .get(format!("{}/accounts", issuer.server.url))
            .header("cookie", &cookie)
            .send()
            .unwrap();
        assert_eq!(response.status(), 503);
        assert!(
            response.headers()["content-type"]
                .to_str()
                .unwrap()
                .starts_with("text/html"),
            "snapshot failures must render HTML"
        );
        assert_eq!(response.headers()["cache-control"], "no-store");
        let csp = response.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .to_owned();
        let html = response.text().unwrap();
        if let Ok(directory) = std::env::var("B22_RENDER_DIR") {
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(std::path::Path::new(&directory).join("error.html"), &html).unwrap();
            std::fs::write(std::path::Path::new(&directory).join("error.html.csp"), csp).unwrap();
        }
        assert!(html.contains("Your accounts could not be loaded"));
        assert!(html.contains("Retry now"));
        assert!(html.contains("/accounts/sign-in"));
        store::atomic_write(&path, &original).unwrap();
        assert_eq!(
            issuer
                .server
                .http
                .get(format!("{}/accounts", issuer.server.url))
                .header("cookie", &cookie)
                .send()
                .unwrap()
                .status(),
            200
        );
    }
}

#[test]
fn dashboard_review_landing_readiness_matches_ready_endpoint() {
    let issuer = EnrollmentServer::start(company_identity());
    for registry in ["users.json", "devices.json"] {
        let path = issuer.server.root.path().join("state").join(registry);
        let original = std::fs::read(&path).unwrap_or_else(|_| b"[]".to_vec());
        for healthy in [true, false, true] {
            store::atomic_write(
                &path,
                if healthy {
                    &original
                } else {
                    b"invalid registry"
                },
            )
            .unwrap();
            let ready = issuer
                .server
                .http
                .get(format!("{}/ready", issuer.server.url))
                .send()
                .unwrap();
            assert_eq!(ready.status(), if healthy { 200 } else { 503 });
            let landing = issuer
                .server
                .http
                .get(format!("{}/", issuer.server.url))
                .send()
                .unwrap()
                .text()
                .unwrap();
            assert!(landing.contains(if healthy {
                "Account server ready"
            } else {
                "Account server not ready"
            }));
            if !healthy {
                assert!(!landing.contains("Account server ready"));
            }
        }
    }
}

#[test]
fn b29_automatic_launch_rejects_overrides_before_token_delivery() {
    let server = Server::start();
    server.import(&server.amir, "host", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let catalog = || {
        server
            .http
            .get(format!("{}/v1/accounts", server.url))
            .bearer_auth(&server.amir)
            .send()
            .unwrap()
            .json::<Value>()
            .unwrap()
    };
    let before = catalog()[0]["liveSessions"].clone();
    for args in [
        vec!["codex", "resume", "--last", "-c", "model_provider=other"],
        vec!["codex", "--profile", "work"],
    ] {
        let output = server.cli(home.path(), &args);
        assert!(!output.status.success());
        assert_eq!(
            catalog()[0]["liveSessions"],
            before,
            "rejected arguments must not prepare a launch or deliver a token"
        );
    }
}

#[test]
fn b29_catalog_counts_launches_and_scopes_session_ids_to_machines() {
    let server = Server::start();
    server.import(&server.amir, "seat", "login", "workspace");
    let other_file = server.root.path().join("other.token");
    central::register(
        &server.root.path().join("state"),
        "other-machine",
        "sawmills",
        "amir",
        &other_file,
    )
    .unwrap();
    let other = std::fs::read_to_string(other_file).unwrap();
    for (token, session) in [
        (&server.amir, "a"),
        (&server.amir, "b"),
        (&server.amir, "a"),
        (&other, "a"),
    ] {
        assert_eq!(
            server
                .http
                .post(format!("{}/v1/token", server.url))
                .bearer_auth(token)
                .header("x-codexctl-session", session)
                .json(&json!({"alias":"seat","billing":true}))
                .send()
                .unwrap()
                .status(),
            200
        );
    }
    assert_eq!(server.accounts(&server.amir)[0]["liveSessions"], 3);
}

#[test]
fn session_header_is_bounded_before_token_delivery() {
    let server = Server::start();
    server.import(&server.amir, "seat", "login", "workspace");
    let before = server.accounts(&server.amir)[0]["liveSessions"].clone();
    let response = server
        .http
        .post(format!("{}/v1/token", server.url))
        .bearer_auth(&server.amir)
        .header("x-codexctl-session", "x".repeat(129))
        .json(&json!({"alias":"seat", "billing":true}))
        .send()
        .unwrap();
    assert_eq!(response.status(), 400);
    assert_eq!(
        response.json::<Value>().unwrap()["error"],
        "invalid_session_id"
    );
    assert_eq!(server.accounts(&server.amir)[0]["liveSessions"], before);
    for session in [String::new(), "x".repeat(128)] {
        assert_eq!(
            server
                .http
                .post(format!("{}/v1/token", server.url))
                .bearer_auth(&server.amir)
                .header("x-codexctl-session", session)
                .json(&json!({"alias":"seat", "billing":true}))
                .send()
                .unwrap()
                .status(),
            200
        );
    }
}

#[test]
fn b29_automatic_signals_remove_launch_approval_and_reap_child() {
    let server = Server::start();
    server.import(&server.amir, "lane", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    for signal in [libc::SIGHUP, libc::SIGTERM] {
        let mut lane = B21Lane::start_with_mode(home.path(), &format!("automatic-{signal}"), true);
        let status = lane.signal_and_wait(signal);
        assert!(
            !lane.connection.parent().unwrap().exists(),
            "signal left launch approval behind"
        );
        assert_eq!(status.code(), Some(128 + signal));
        assert_ne!(
            unsafe { libc::kill(lane.child_pid, 0) },
            0,
            "child was not reaped"
        );
    }
}

#[test]
fn b29_automatic_recovery_keeps_arguments_and_closes_each_private_launch() {
    b29_recovery_scenario(false);
}

#[test]
fn b29_signal_during_recovery_prevents_another_child() {
    b29_recovery_scenario(true);
}

fn b29_recovery_scenario(interrupt: bool) {
    use std::os::unix::fs::PermissionsExt;
    let server = Server::start();
    server.import(&server.amir, "host", "host-login", "host-seat");
    server.import(&server.amir, "lane", "lane-login", "lane-seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "host"]).status.success());
    let pointer = home.path().join(".codexctl/central/.active-account");
    let before = std::fs::read(&pointer).unwrap();
    let bin = home.path().join("bin/codex");
    store::atomic_write(&bin, br#"#!/usr/bin/env python3
import json, os, pathlib, sys, time
args = sys.argv[1:]
for arg in args:
    prefix = 'model_providers.codexctl-central.auth.args='
    if arg.startswith(prefix):
        helper = json.loads(arg[len(prefix):])
        connection = pathlib.Path(helper[helper.index('--connection') + 1])
record = {'args': args, 'connection': str(connection), 'alias': json.loads(connection.read_text())['alias'], 'session': json.loads(connection.read_text())['session_id']}
log = pathlib.Path(os.environ['HOME']) / 'launches.json'
prior = json.loads(log.read_text()) if log.exists() else []
assert all(not pathlib.Path(row['connection']).exists() for row in prior)
log.write_text(json.dumps(prior + [record]))
if not prior:
    if os.environ.get('B29_INTERRUPT') == '1':
        (pathlib.Path(os.environ['HOME']) / 'recovery-pid').write_text(str(os.getppid()))
    print('To continue, run codex resume 019e8489-aa28-7071-ab90-16b81c7cfd1d', flush=True)
    print('\u2502 exceeded retry limit, last status: 429 \u2502', flush=True)
    time.sleep(30)
else:
    print('recovered', flush=True)
"#).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
    if interrupt {
        let ps = bin.with_file_name("ps");
        store::atomic_write(
            &ps,
            br#"#!/usr/bin/env python3
import os, pathlib, signal, sys
marker = pathlib.Path(os.environ['HOME']) / 'recovery-pid'
if marker.exists():
    pid = int(marker.read_text())
    marker.unlink()
    os.kill(pid, signal.SIGTERM)
os.execv('/bin/ps', ['/bin/ps'] + sys.argv[1:])
"#,
        )
        .unwrap();
        std::fs::set_permissions(ps, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin.parent().unwrap().to_path_buf())
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(env!("CARGO_BIN_EXE_codexctl"));
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = command
        .env("HOME", home.path())
        .env("PATH", path)
        .env("B29_INTERRUPT", if interrupt { "1" } else { "0" })
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .args([
            "codex",
            "resume",
            "019e8489-aa28-7071-ab90-16b81c7cfd1d",
            "-c",
            "model=synthetic",
        ])
        .current_dir(home.path())
        .output()
        .unwrap();
    let launches: Value = serde_json::from_slice(
        &std::fs::read(home.path().join("launches.json")).unwrap_or_else(|error| {
            panic!(
                "missing launch records: {error}; stderr: {}",
                String::from_utf8_lossy(&output.stderr)
            )
        }),
    )
    .unwrap();
    if interrupt {
        assert_eq!(
            output.status.code(),
            Some(128 + libc::SIGTERM),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            launches.as_array().unwrap().len(),
            1,
            "signal must prevent recovery launch"
        );
    } else {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("recovered"));
        assert_eq!(launches.as_array().unwrap().len(), 2);
        assert_eq!(launches[1]["alias"], "host");
    }
    assert_eq!(launches[0]["alias"], "lane");
    for launch in launches.as_array().unwrap() {
        assert!(!launch["session"].as_str().unwrap().is_empty());
        assert!(!std::path::Path::new(launch["connection"].as_str().unwrap()).exists());
        let args = launch["args"].as_array().unwrap();
        let resume = args.iter().position(|arg| arg == "resume").unwrap();
        assert_eq!(args[resume + 1], "019e8489-aa28-7071-ab90-16b81c7cfd1d");
        assert!(args[..resume].iter().any(|arg| arg == "model=synthetic"));
        assert!(!args[resume..].iter().any(|arg| arg == "-c"));
        assert!(
            args[..resume]
                .iter()
                .any(|arg| arg == "model_provider=\"codexctl-central\"")
        );
    }
    assert_eq!(std::fs::read(pointer).unwrap(), before);
}

#[test]
fn b29_fallback_warns_and_never_redeems_a_reset() {
    for (used, fence) in [(100.0, "codex"), (20.0, "codex-stale")] {
        let (resets, output) = automatic_reset_attempt(
            &["codex", "--allow-billing", "--allow-resets"],
            "pro",
            used,
            Some(fence),
        );
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("using the current account"));
        assert!(String::from_utf8_lossy(&output.stdout).contains("current account launched"));
        assert_eq!(resets, 0);
    }
}

#[test]
fn b29_token_policy_change_falls_back_without_new_billing_approval() {
    let (resets, output) = automatic_reset_attempt(
        &["codex", "--allow-billing", "--allow-resets"],
        "pro",
        20.0,
        Some("codex"),
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("no longer has verified included billing")
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("using the current account"));
    assert!(String::from_utf8_lossy(&output.stdout).contains("current account launched"));
    assert_eq!(resets, 0);
}

#[test]
fn b29_failed_prepare_preserves_fallback_termination_signals() {
    use std::os::unix::process::ExitStatusExt;
    for (fence, signal) in [("codex-term", libc::SIGTERM), ("codex-hup", libc::SIGHUP)] {
        let (resets, output) = automatic_reset_attempt(&["codex"], "pro", 20.0, Some(fence));
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(
            error.contains("no longer has verified included billing"),
            "{error}"
        );
        assert!(error.contains("using the current account"), "{error}");
        assert_eq!(output.status.signal(), Some(signal), "{error}");
        assert_eq!(resets, 0);
    }
}

#[test]
fn b29_failed_prepare_preserves_an_inherited_ignored_hangup() {
    let (resets, output) =
        automatic_reset_attempt(&["codex"], "pro", 20.0, Some("codex-ignore-hup"));
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(
        error.contains("no longer has verified included billing"),
        "{error}"
    );
    assert!(output.status.success(), "{error}");
    assert_eq!(resets, 0);
}

#[test]
fn b29_automatic_launch_bounds_rate_collection() {
    b29_rate_collection(None);
}

#[test]
fn b29_cancelling_rate_collection_stops_descendants() {
    for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
        b29_rate_collection(Some(signal));
    }
}

fn b29_rate_collection(signal: Option<i32>) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::ExitStatusExt;
    let server = Server::start();
    server.import(&server.amir, "lane", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    let bin = home.path().join("bin");
    store::atomic_write(
        &bin.join("codex"),
        b"#!/bin/sh\nprintf 'launched %s\\n' \"$CODEXCTL_PINNED_ALIAS\"\n",
    )
    .unwrap();
    store::atomic_write(
        &bin.join("ps"),
        br#"#!/usr/bin/env python3
import os, pathlib, sys, time
if '-u' in sys.argv:
    (pathlib.Path(os.environ['HOME']) / 'rate-started').write_text(f'{os.getpid()} {os.getppid()}')
    time.sleep(12)
os.execv('/bin/ps', ['/bin/ps'] + sys.argv[1:])
"#,
    )
    .unwrap();
    for name in ["codex", "ps"] {
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let path = std::env::join_paths(
        std::iter::once(bin).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let mut launcher = Command::new(env!("CARGO_BIN_EXE_codexctl"))
        .arg("codex")
        .env("HOME", home.path())
        .env("PATH", path)
        .env("CODEXCTL_ALLOW_INSECURE_LOOPBACK", "1")
        .env_remove("CODEX_HOME")
        .env_remove("CODEXCTL_PINNED_ALIAS")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if let Some(signal) = signal {
        let deadline = std::time::Instant::now() + Duration::from_secs(4);
        while !home.path().join("rate-started").exists() {
            assert!(
                launcher.try_wait().unwrap().is_none(),
                "launcher exited before rate started"
            );
            assert!(std::time::Instant::now() < deadline, "rate did not start");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(unsafe { libc::kill(launcher.id() as i32, signal) }, 0);
    }
    let output = launcher.wait_with_output().unwrap();
    if let Some(signal) = signal {
        assert_eq!(
            output.status.signal(),
            Some(signal),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("launched lane"));
    } else {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("launched lane"));
    }
    assert!(
        home.path().join("rate-started").exists(),
        "rate did not reach the stalled child"
    );
    assert!(
        started.elapsed() < Duration::from_secs(9),
        "optional rate data blocked launch for {:?}",
        started.elapsed()
    );
    let processes = std::fs::read_to_string(home.path().join("rate-started")).unwrap();
    let (pid, collector) = processes.split_once(' ').unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(2);
    loop {
        let process = Command::new("/bin/ps")
            .args(["-p", pid, "-o", "stat="])
            .output()
            .unwrap();
        let state = String::from_utf8_lossy(&process.stdout);
        if state.trim().is_empty() || state.trim().starts_with('Z') {
            break;
        }
        if std::time::Instant::now() >= deadline {
            // Keep the red cancellation test from leaving an orphaned process group.
            unsafe { libc::kill(-collector.parse::<i32>().unwrap(), libc::SIGKILL) };
            panic!("rate descendant survived cancellation or timeout: {state}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn b29_automatic_child_retains_mode_lease_if_launcher_is_killed() {
    let server = Server::start();
    server.import(&server.amir, "lane", "login", "seat");
    let home = server.connected_home();
    assert!(server.cli(home.path(), &["use", "lane"]).status.success());
    let mut lane = B21Lane::start_with_mode(home.path(), "orphan-lease", true);
    lane.signal_and_wait(libc::SIGKILL);
    assert_eq!(unsafe { libc::kill(lane.child_pid, 0) }, 0);
    let lease = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(home.path().join(".codexctl/central/mode.lock"))
        .unwrap();
    assert!(
        matches!(lease.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "a surviving child must still block mode changes"
    );
}
