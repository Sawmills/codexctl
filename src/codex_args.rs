//! Minimal Codex CLI argument parsing shared across session restore and provider checks.

/// A Codex subcommand that targets an existing saved session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionCommand {
    Resume,
    Fork,
}

/// Parsed session target for `codex [exec|e] <resume|fork> ...`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionInvocation {
    pub command: SessionCommand,
    pub is_exec: bool,
    pub has_last: bool,
    pub session_id: Option<String>,
}

/// Parse an explicit `resume` or `fork` subcommand (including under `exec`/`e`).
pub fn parse_session_invocation(args: &[String]) -> Option<SessionInvocation> {
    let mut index = 0;
    let mut is_exec = false;

    let command = loop {
        let arg = args.get(index)?;
        if arg == "--" {
            return None;
        }
        if arg.starts_with("--") {
            if !arg.contains('=') && long_option_takes_value(arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if arg.starts_with('-') {
            if short_option_takes_value(arg) {
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if !is_exec && matches!(arg.as_str(), "exec" | "e") {
            is_exec = true;
            index += 1;
            continue;
        }
        break match arg.as_str() {
            "resume" => SessionCommand::Resume,
            "fork" => SessionCommand::Fork,
            _ => return None,
        };
    };

    index += 1;
    let mut has_last = false;
    let mut first_positional: Option<String> = None;
    let mut after_terminator = false;

    while let Some(arg) = args.get(index) {
        if !after_terminator {
            if arg == "--" {
                after_terminator = true;
                index += 1;
                continue;
            }
            if arg == "--last" {
                has_last = true;
                index += 1;
                continue;
            }
            if arg.starts_with("--") {
                if !arg.contains('=') && long_option_takes_value(arg) {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
            if arg.starts_with('-') {
                if short_option_takes_value(arg) {
                    index += 2;
                } else {
                    index += 1;
                }
                continue;
            }
        }

        if first_positional.is_none() {
            first_positional = Some(arg.clone());
        }
        index += 1;
    }

    let session_id = if has_last {
        None
    } else {
        first_positional.filter(|arg| is_session_id(arg))
    };

    Some(SessionInvocation {
        command,
        is_exec,
        has_last,
        session_id,
    })
}

pub fn long_option_takes_value(arg: &str) -> bool {
    matches!(
        arg,
        "--config"
            | "--remote"
            | "--remote-auth-token-env"
            | "--image"
            | "--model"
            | "--local-provider"
            | "--profile"
            | "--sandbox"
            | "--cd"
            | "--add-dir"
            | "--ask-for-approval"
            | "--enable"
            | "--disable"
            | "--thread-source"
            | "--cyber-access-program"
            | "--output-schema"
            | "--color"
            | "--output-last-message"
    )
}

pub fn short_option_takes_value(arg: &str) -> bool {
    matches!(arg, "-c" | "-i" | "-m" | "-p" | "-s" | "-C" | "-a" | "-o")
}

pub fn is_session_id(candidate: &str) -> bool {
    let bytes = candidate.as_bytes();
    bytes.len() == 36
        && [8, 13, 18, 23].iter().all(|i| bytes[*i] == b'-')
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| [8, 13, 18, 23].contains(&i) || b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vec_s(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    const SID: &str = "01a2197a-727c-7122-af0d-73c2af26b346";
    const OTHER_SID: &str = "01a2197a-727c-7122-af0d-73c2af26b347";

    #[test]
    fn parses_resume_and_fork_variants() {
        assert_eq!(
            parse_session_invocation(&vec_s(&["--cd", "/tmp", "resume", SID])),
            Some(SessionInvocation {
                command: SessionCommand::Resume,
                is_exec: false,
                has_last: false,
                session_id: Some(SID.into()),
            })
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&["fork", "--all", SID, "follow up"])),
            Some(SessionInvocation {
                command: SessionCommand::Fork,
                is_exec: false,
                has_last: false,
                session_id: Some(SID.into()),
            })
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&[
                "exec",
                "--skip-git-repo-check",
                "resume",
                "--ephemeral",
                SID,
                "prompt",
            ])),
            Some(SessionInvocation {
                command: SessionCommand::Resume,
                is_exec: true,
                has_last: false,
                session_id: Some(SID.into()),
            })
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&["e", "fork", "-o", "/tmp/out", SID])),
            Some(SessionInvocation {
                command: SessionCommand::Fork,
                is_exec: true,
                has_last: false,
                session_id: Some(SID.into()),
            })
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&["fork", "--last"])),
            Some(SessionInvocation {
                command: SessionCommand::Fork,
                is_exec: false,
                has_last: true,
                session_id: None,
            })
        );
    }

    #[test]
    fn ignores_non_session_commands_and_prompt_uuids() {
        assert_eq!(
            parse_session_invocation(&vec_s(&["--", "resume", SID])),
            None
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&["exec", "review", SID])),
            None
        );
        // Thread name consumes the session slot; UUID in prompt must not be misread.
        assert_eq!(
            parse_session_invocation(&vec_s(&["resume", "my-thread-name", OTHER_SID])),
            Some(SessionInvocation {
                command: SessionCommand::Resume,
                is_exec: false,
                has_last: false,
                session_id: None,
            })
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&["resume", "--last", OTHER_SID])),
            Some(SessionInvocation {
                command: SessionCommand::Resume,
                is_exec: false,
                has_last: true,
                session_id: None,
            })
        );
        assert_eq!(
            parse_session_invocation(&vec_s(&["resume", SID, "--last"])),
            Some(SessionInvocation {
                command: SessionCommand::Resume,
                is_exec: false,
                has_last: true,
                session_id: None,
            })
        );
    }
}
