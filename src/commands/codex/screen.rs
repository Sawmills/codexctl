//! Terminal screen emulation and output pattern matching for spend-cap,
//! rate-limit, capacity exhaustion, and HerdR agent state detection.

use codexctl::codex_args::is_session_id;
use crossterm::terminal;

use super::herdr::HerdrAgentState;
use super::pty::current_pty_size;
use super::{
    RATE_LIMIT_MESSAGE, SELF_MANAGED_SPEND_CAP_MESSAGE, SPEND_CAP_MESSAGE, USAGE_LIMIT_MESSAGE,
};

pub(super) fn spend_cap_seen(output: &str) -> bool {
    // Codex renders the error inside a bordered box, so the message is wrapped
    // across lines, padded, and interleaved with box glyphs and ANSI styling.
    // Flatten all of that and match the `■` marker immediately followed by the
    // message, so detection is independent of terminal width / wrapping.
    let normalized = normalize_spend_cap_text(output);
    [SPEND_CAP_MESSAGE, SELF_MANAGED_SPEND_CAP_MESSAGE]
        .iter()
        .any(|message| {
            let needle = format!("\u{25a0}{}", normalize_spend_cap_text(message));
            normalized.contains(&needle)
        })
}

pub(super) fn capacity_seen(output: &str) -> bool {
    const MESSAGE: &str = "Selected model is at capacity. Please try a different model.";
    let output = strip_ansi_escapes(output);
    let mut rendered = String::new();
    for line in output.split(['\n', '\r']) {
        if line.trim_start().starts_with('{') {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(line)
                && event["type"] == "turn.failed"
                && event["error"]["message"] == MESSAGE
            {
                return true;
            }
            continue;
        }
        if let Some(text) = line.trim_start().strip_prefix('■') {
            rendered = normalize_spend_cap_text(text);
        } else if !rendered.is_empty() {
            rendered.push_str(&normalize_spend_cap_text(line));
        }
        let expected = normalize_spend_cap_text(MESSAGE);
        if rendered == expected {
            return true;
        }
        if !expected.starts_with(&rendered) {
            rendered.clear();
        }
    }
    false
}

pub(super) fn rate_limit_seen(output: &str) -> bool {
    let output = strip_ansi_escapes(output);
    let mut text = String::new();
    for line in output.split(['\n', '\r']) {
        if line.trim_start().starts_with('{') {
            if let Ok(event) = serde_json::from_str::<serde_json::Value>(line)
                && event.get("type").and_then(serde_json::Value::as_str) == Some("turn.failed")
                && event
                    .pointer("/error/message")
                    .and_then(serde_json::Value::as_str)
                    .is_some_and(|message| message.starts_with(USAGE_LIMIT_MESSAGE))
            {
                return true;
            }
            continue;
        }
        text.push_str(line);
        text.push('\n');
    }
    let usage_needle = normalize_spend_cap_text(USAGE_LIMIT_MESSAGE);
    let mut usage_message = String::new();
    for line in text.lines() {
        if let Some(message) = line.trim_start().strip_prefix('■') {
            usage_message = normalize_spend_cap_text(message);
        } else if !usage_message.is_empty() {
            usage_message.push_str(&normalize_spend_cap_text(line));
        }
        if usage_message.starts_with(&usage_needle) {
            return true;
        }
        if !usage_needle.starts_with(&usage_message) {
            usage_message.clear();
        }
    }
    let needle = normalize_spend_cap_text(RATE_LIMIT_MESSAGE);
    if normalize_spend_cap_text(&text).contains(&format!("■{needle}")) {
        return true;
    }
    // Some Codex versions draw a dedicated bordered error row without a square
    // marker. Require that row's contents, not a quote in a tool-output tree.
    let mut candidate = String::new();
    for line in text.split(['\n', '\r']) {
        if !line.contains(['│', '▕'])
            || line
                .chars()
                .any(|c| is_box_drawing(c) && !matches!(c, '│' | '▕'))
        {
            candidate.clear();
            continue;
        }
        let part = normalize_spend_cap_text(line);
        candidate.push_str(&part);
        if !needle.starts_with(&candidate) {
            candidate = part;
        }
        if candidate == needle {
            return true;
        }
    }
    false
}

/// Flatten Codex's bordered error box for matching: drop ANSI escapes,
/// box-drawing/block glyphs, and all whitespace, while keeping the `■` error
/// marker (U+25A0, just past the block-element range).
fn normalize_spend_cap_text(text: &str) -> String {
    strip_ansi_escapes(text)
        .chars()
        .filter(|c| !c.is_whitespace() && !is_box_drawing(*c))
        .collect()
}

fn is_box_drawing(c: char) -> bool {
    // Box Drawing (U+2500–U+257F) and Block Elements (U+2580–U+259F), e.g. the
    // `▕` right border. The `■` marker is U+25A0, deliberately outside this range.
    ('\u{2500}'..='\u{259f}').contains(&c)
}

/// Remove ANSI escape sequences (CSI, OSC, and lone two-byte escapes) so styled,
/// cursor-positioned terminal output can be matched as plain text.
pub(super) fn strip_ansi_escapes(input: &str) -> String {
    codexctl::ansi::strip_escapes(input)
}

pub(super) fn find_resume_hint_session_id(output: &str) -> Option<String> {
    output
        .lines()
        .rev()
        .filter_map(|line| {
            line.find("codex resume")
                .map(|index| &line[index + "codex resume".len()..])
        })
        .flat_map(|line| line.split(|c: char| !(c.is_ascii_hexdigit() || c == '-')))
        .find(|token| is_session_id(token))
        .map(str::to_string)
}

/// Renders Codex's raw PTY output into a terminal screen and derives the agent
/// state from the *current* screen. Codexctl runs Codex inside its own PTY, so
/// herdr sees `codexctl` as the foreground process and can't run its own
/// detection; this watcher lets codexctl report Codex's real state instead of a
/// constant `unknown`. Working on the live screen (rather than the accumulated
/// byte stream) avoids reporting a stale `Working` after a past frame scrolls
/// off.
pub(super) struct CodexStateWatcher {
    parser: vt100::Parser,
    last: HerdrAgentState,
}

impl CodexStateWatcher {
    pub(super) fn new() -> Self {
        let size = current_pty_size();
        Self {
            parser: vt100::Parser::new(size.rows, size.cols, 0),
            last: HerdrAgentState::Unknown,
        }
    }

    /// Feed a chunk of Codex output and return the new state only when it
    /// changed, so callers report transitions instead of every frame.
    pub(super) fn observe(&mut self, chunk: &[u8]) -> Option<HerdrAgentState> {
        if let Ok((cols, rows)) = terminal::size()
            && self.parser.screen().size() != (rows, cols)
        {
            self.parser.screen_mut().set_size(rows, cols);
        }
        self.parser.process(chunk);
        let state = detect_codex_state(&self.parser.screen().contents());
        (state != self.last).then(|| {
            self.last = state;
            state
        })
    }
}

/// Classify Codex's current screen. Mirrors herdr's own `detect_codex` so a
/// wrapped Codex reports the same Working/Idle/Blocked states herdr would
/// detect for an unwrapped one.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn detect_codex_state(content: &str) -> HerdrAgentState {
    let lower = content.to_lowercase();

    if lower.contains("press enter to confirm or esc to cancel")
        || lower.contains("enter to submit answer")
        || lower.contains("enter to submit all")
        || lower.contains("allow command?")
        || lower.contains("[y/n]")
        || lower.contains("yes (y)")
        || codex_confirmation_prompt(&lower)
    {
        return HerdrAgentState::Blocked;
    }

    // A non-active goal footer — "Goal paused/blocked/… (/goal resume)" — means
    // Codex isn't actively pursuing, so report idle even if a working timer is
    // still ticking on screen.
    if lower.contains("(/goal resume)") {
        return HerdrAgentState::Idle;
    }

    if codex_interrupt_pattern(&lower) || codex_working_header(content) {
        return HerdrAgentState::Working;
    }

    HerdrAgentState::Idle
}

fn codex_confirmation_prompt(lower_content: &str) -> bool {
    if let Some(pos) = lower_content
        .find("do you want")
        .or_else(|| lower_content.find("would you like"))
    {
        let after = &lower_content[pos..];
        return after.contains("yes") || after.contains('❯');
    }
    false
}

fn codex_interrupt_pattern(lower_content: &str) -> bool {
    // Codex's live status indicator renders the interrupt hint as
    // "… • esc to interrupt)" while a turn runs. Require the closing paren so
    // transcript prose that merely mentions interrupting (e.g. "esc to
    // interrupt", "I'm not interrupting") doesn't read as working.
    lower_content.contains("to interrupt)")
}

fn codex_working_header(content: &str) -> bool {
    content.lines().any(|line| {
        let trimmed = line.trim_start();
        trimmed.starts_with('•') && trimmed.contains("Working (")
    })
}
