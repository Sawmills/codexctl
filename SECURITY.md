# Security Policy

## Reporting a Vulnerability

Do not open public GitHub issues for security vulnerabilities, token leaks, authentication bypasses, or privilege escalation bugs.

Instead, report vulnerabilities privately using [GitHub Security Advisories](https://github.com/Sawmills/codexctl/security/advisories/new) on `Sawmills/codexctl`.

Include as much of the following as you can:

- Affected `codexctl` or `codexctl-central` version and platform (macOS or Linux)
- Mode involved (local profiles, account server, `app-auth`, loopback relay, or PostgreSQL HA)
- Minimal reproduction steps or proof of concept
- Any redacted logs or `codexctl doctor --json` output (never include tokens or secrets)

## Security Boundaries

`codexctl` is built around strict credential isolation:

- **Refresh tokens stay off enrolled machines** in account-server mode. Clients receive short-lived access tokens only.
- **Direct OpenAI inference.** Prompts, source code, and tool execution stay on your machine and go directly to OpenAI.
- **Composite account identity.** Credentials are never overwritten without positive workspace and login agreement.
- **Strict file permissions.** Local stores, login homes, and exec homes are created with owner-only permissions.

## Supported Versions

Security fixes are released on the latest `0.1.x` tag from `main`.
