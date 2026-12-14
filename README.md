<div align="center">

# codexctl

**Multi-account manager, fleet usage monitor, and automatic recovery launcher for OpenAI Codex CLI.**

[![CI](https://github.com/Sawmills/codexctl/actions/workflows/ci.yml/badge.svg)](https://github.com/Sawmills/codexctl/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Sawmills/codexctl?label=release)](https://github.com/Sawmills/codexctl/releases/latest)
[![Rust](https://img.shields.io/badge/rust-1.89%2B-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platforms-macOS%20%7C%20Linux-lightgrey.svg)](https://github.com/Sawmills/codexctl/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

Run multiple Codex accounts across laptops, remote machines, and the Codex desktop app without juggling `auth.json` files, hitting silent credit bills, or duplicating refresh tokens.

[Install](#install) · [Quick Start](#quick-start) · [Workflows](#workflows) · [How It Works](#how-it-works) · [Commands](#command-reference) · [Docs](#documentation) · [Contributing](#contributing)

<br />

<a href="docs/assets/codexctl-demo.mp4">
  <img src="docs/assets/codexctl-demo.gif" alt="codexctl animated walkthrough showing fleet usage status, automatic 429 recovery, banked resets, and PostgreSQL HA account server" width="880" />
</a>

<sub>
  <a href="docs/assets/codexctl-demo.mp4">Watch 1080p MP4 (25s)</a> ·
  <a href="docs/assets/social-preview.png">Social preview banner</a> ·
  <a href="demo-video/">Remotion source</a>
</sub>

</div>

---

```text
❯ codexctl status
┌──────────┬────────┬───────────┬──────────────────────────────┬────────┬──────────────────────────┬────────┬───────────┐
│ Account  ┆ Plan   ┆ Long used ┆ Window resets                ┆ Resets ┆ Credits                  ┆ State  ┆ Pace      │
╞══════════╪════════╪═══════════╪══════════════════════════════╪════════╪══════════════════════════╪════════╪═══════════╡
│ personal ┆ pro    ┆ 12%       ┆ in 5d 14h (Mon Dec 07 18:00) ┆ 2/0    ┆ 43,320 credits available ┆ server ┆ -8 behind │
│ work     ┆ promax ┆ 24%       ┆ in 5d 14h (Mon Dec 07 18:00) ┆ -      ┆ 71,210 credits available ┆ server ┆ +4 ahead  │
│ backup   ┆ pro    ┆ 4%        ┆ in 6d 20h (Wed Dec 09 00:00) ┆ -      ┆ 61,710 credits available ┆ server ┆ -1 behind │
│ Fleet    ┆        ┆           ┆                              ┆        ┆                          ┆        ┆ -2 behind │
└──────────┴────────┴───────────┴──────────────────────────────┴────────┴──────────────────────────┴────────┴───────────┘

❯ codexctl doctor
✔ Codex CLI: codex-cli 0.173.0
✔ Active mode: account server (`codexctl-central` provider), active `work`
✔ Account server: connected to https://codexctl.example.com (3/3 available)
✔ Local profiles: 1 saved
✔ Codex home: ~/.codex (SQLite state: 412.6 MiB, sessions: present)
```

## Why `codexctl`

- **Stay in flow past rate limits and spend caps.** Spreads new Codex launches across least-loaded included accounts and automatically resumes interrupted sessions when a lane hits 429s or a workspace spend cap.
- **One refresh owner per account.** Keep OpenAI refresh tokens in a private account server (company SSO + short-lived access tokens) or in isolated local profile homes — never copied across machines.
- **No silent billing.** Recovery never auto-selects usage-based accounts. Credit billing (`--allow-billing`) and banked resets (`--allow-resets`) require separate, explicit approval and fail closed in non-interactive shells.
- **Direct inference, local code.** Prompts, source code, and tool execution stay on your machine. Even in account-server mode, Codex sends inference traffic straight to OpenAI.
- **Built for daily terminal ergonomics.** Live `--watch` monitoring, fuzzy `switch` picker, `--json` output for scripts, typo suggestions on unknown aliases, offline tab completions, and one-command `doctor` diagnostics.

## Operating Modes

Use the mode that matches your setup — both run through the same CLI and can coexist on one machine.

| Capability                   | Account Server (Team / Multi-machine)                                                   | Local Profiles (Single machine)                                  |
| ---------------------------- | --------------------------------------------------------------------------------------- | ---------------------------------------------------------------- |
| Credential storage           | Encrypted account-server vault; refresh tokens stay off machines                        | Local `~/.codexctl/profiles/` store                              |
| Sign-in & login renewal      | Company SSO (`codexctl connect`) + `codexctl login <alias>`                             | Isolated browser/device login (`codexctl login --local <alias>`) |
| Switching accounts           | `codexctl use` updates the active pointer; unpinned running sessions refresh within 60s | Offline `~/.codex/auth.json` swap (zero network calls)           |
| Per-session isolation        | `codexctl codex --account <alias>` (private connection)                                 | `codexctl exec --account <alias> -- <cmd>` (isolated exec home)  |
| Desktop app ChatGPT features | `codexctl app-auth enable --account <alias>`                                            | Built-in `openai` provider                                       |
| Teammate lending & web UI    | `codexctl loans` and browser dashboard                                                  | —                                                                |

---

## Install

Install [OpenAI Codex CLI](https://developers.openai.com/codex/cli) first, then install `codexctl`:

### Homebrew (macOS & Linux)

```sh
brew install Sawmills/tap/codexctl
# Upgrade later:
brew upgrade codexctl
```

Homebrew installs the binary and shell completions automatically.

### Cargo (from source)

Requires Rust `1.89+`:

```sh
cargo install --git https://github.com/Sawmills/codexctl --locked
```

### Prebuilt Binaries

Download release archives and SHA-256 checksums for macOS (`arm64`, `x86_64`) and Linux (`arm64`, `x86_64`) from the [latest GitHub Release](https://github.com/Sawmills/codexctl/releases/latest).

<details>
<summary>Manual shell completions (zsh, bash, fish)</summary>

Zsh and fish completions use an offline alias resolver covering local profiles, cached server accounts, and borrowed accounts:

```sh
# zsh
mkdir -p "${fpath[1]}" && codexctl completions zsh > "${fpath[1]}/_codexctl"

# bash
mkdir -p ~/.local/share/bash-completion/completions && codexctl completions bash > ~/.local/share/bash-completion/completions/codexctl

# fish
mkdir -p ~/.config/fish/completions && codexctl completions fish > ~/.config/fish/completions/codexctl.fish
```

</details>

---

## Quick Start

### Team Account Server

Get the HTTPS server URL from your operator, connect this machine with company SSO, and confirm the browser and terminal codes match:

```sh
codexctl connect --server https://YOUR-SERVER
codexctl doctor          # Verify Codex CLI, mode, server health, and local state
codexctl status          # View server accounts, weekly windows, resets, and fleet pace
codexctl codex           # Launch Codex on the least-loaded included account
```

Add a server account or run a login renewal with `codexctl login work`. To migrate existing local profiles onto the server, stop all existing refresh owners first and follow the [migration guide](docs/central-server.md#transfer-existing-accounts).

### Local Profiles (Single Machine)

```sh
codexctl login work      # Sign in via an isolated login home
codexctl login personal  # Add a second profile
codexctl status          # Inspect rate-limit windows across profiles
codexctl switch          # Fuzzy-pick an account (or: codexctl use work)
codexctl codex           # Launch Codex with automatic spend-cap recovery
```

---

## Workflows

### Launch, Pin, and Recover Sessions

```sh
codexctl codex                                    # Auto-select least-loaded included account
codexctl codex -- "implement the parser"          # Forward arguments directly to codex
codexctl codex --account work                     # Pin one session without moving other sessions
codexctl codex --account work resume SESSION_ID   # Resume a codexctl-central session on work
codexctl codex --account work fork SESSION_ID     # Fork an openai/desktop-app session onto work
codexctl switch                                   # Interactive fuzzy picker (server + local)
```

> [!NOTE]
> **Codex `>= 0.171` and `resume` vs `fork`:** Modern Codex refuses to change a thread's saved `model_provider` during `resume`. To continue an `openai` session (such as a pre-migration rollout or a thread created in the Codex desktop app under `app-auth`) on a server account, use `fork` — `codexctl` checks the rollout before launching and prints the exact `fork` command when providers differ. In account-server mode without `app-auth`, you can also rewrite saved rollouts in place with `codexctl session-provider rewrite`.

See [Launching & Recovery](docs/launching.md) for load balancing, 429 and spend-cap failover, and billing policies.

### Pin the Codex Desktop App (`app-auth`)

The `codexctl-central` provider keeps refresh tokens off disk, which hides ChatGPT desktop features (apps, Meetings, web search). On macOS, `app-auth` supplies a server account through Codex's built-in `openai` provider using access tokens updated by a background launchd agent.

```sh
codexctl app-auth enable --account work --allow-billing
# If your Codex version is newer than the tested allowlist:
codexctl app-auth enable --account work --allow-billing --allow-codex-version

codexctl app-auth status
codexctl whoami          # Shows active app-auth alias, provider, and token lifetime
codexctl app-auth disable
```

If Local Work reports `executor authentication changed` on an existing pin, use
`codexctl app-auth refresh --mode local-work` and quit and reopen the desktop app.
To revert, run `codexctl app-auth refresh --mode external` and restart the desktop app again.
The refresh agent must run a version that supports both modes.

See [Pin the Codex Desktop App](docs/central-server.md#pin-the-codex-desktop-app) for allowlist checks and safety rules.

### Monitor Usage, Prompts, and Health

```sh
codexctl status             # Weekly windows, resets, credits, state, and fleet pace
codexctl status --watch     # Live-refreshing terminal dashboard (default 15s)
codexctl status --json      # Stable JSON output for scripts and dashboards
codexctl rate --minutes 10  # Per-account responses and 429 counts from local Codex logs
codexctl doctor --json      # Structured diagnostics for CLI, mode, app-auth, and server
codexctl whoami --json      # Current active account (server, app-auth, or local)
codexctl statusline         # Offline cached usage for tmux, Starship, zsh, or HerdR
```

Add `codexctl statusline` to tmux (`~/.tmux.conf`) or Starship (`~/.config/starship.toml`) for low-latency offline prompt usage (`work 76% wk · 5d14h`):

```tmux
set -g status-interval 15
set -g status-right '#(codexctl statusline)'
```

See [Status & Pace](docs/status.md), [JSON Schema](docs/status-json.md), and [Terminal Status Bars](docs/statusline.md).

### Banked Rate-Limit Resets

```sh
codexctl resets                 # List banked resets and expiry across accounts
codexctl resets --redeem work   # Redeem one banked reset for an exhausted account
codexctl reset work             # Alias for redeeming the soonest-expiring reset
codexctl resets --claim         # Claim resets about to lapse on exhausted accounts
```

Banked resets are only redeemed when an account has an exhausted window, spending the qualifying reset closest to expiry by default (local `codexctl reset --credit <ID>` targets a specific credit). Explicit account selection (`use`, `switch`, `--account`) never redeems a reset. See [Banked Resets](docs/resets.md).

### Lend Server Accounts to Teammates

```sh
codexctl loans lend personal --to teammate@company.com
codexctl loans list
codexctl loans end <LOAN_ID>
codexctl loans audit
```

Borrowed accounts automatically back off so the lender's lanes always take priority. See [Lend a Server Account](docs/central-server.md#lend-a-server-account).

### Local Profiles, Pinned Commands, and State Maintenance

```sh
codexctl login --local work                     # Save a profile locally (even when connected)
codexctl exec --account work -- codex           # Run with pinned ~/.codexctl/exec-homes/work
codexctl state cap --max-bytes 21474836480      # Dry-run report of ~/.codex SQLite & rollouts
codexctl state cap --max-bytes 21474836480 --apply
```

`state cap --apply` checkpoints idle SQLite databases and compresses cold rollouts into an indexed archive. `codexctl codex resume`, `codexctl codex fork`, and `codexctl exec` restore archived sessions automatically before launching Codex. See [Local Profiles](docs/local-profiles.md) and [Cap Local Codex State](docs/launching.md#cap-local-codex-state).

---

## How It Works

```mermaid
flowchart LR
    CLI["Codex CLI"] -->|"Short-lived token"| CTL["codexctl"]
    APP["Codex Desktop App (app-auth)"] -->|"access token"| CTL
    CTL <-->|"Company SSO + device token"| SRV["Account Server (Encrypted Vault & Single Refresh Owner)"]
    SRV <-->|"Multi-replica state & leases"| PG["PostgreSQL (Optional HA)"]
    CLI <-->|"Direct Responses API (code & tools stay local)"| OAI["OpenAI"]
    APP <-->|"Direct Responses API"| OAI
```

### Safety & Billing Guarantees

- **Composite account identity.** Accounts are matched by workspace and login together — never by alias alone, and stored credentials are never overwritten without positive identity agreement.
- **Strict billing boundaries.** Recovery never auto-selects usage-based accounts. Non-interactive operations that may draw credits fail closed unless `--allow-billing` is passed explicitly.
- **Separate reset approval.** `--allow-billing` never implies `--allow-resets`.
- **Non-destructive isolation.** Local `use` never contacts OpenAI. `exec` never touches `~/.codex/auth.json` or the active account pointer. Pinned `--account` launches never move other running sessions.

---

## Troubleshooting

- **Something looks off with auth, mode, or server state?** Run `codexctl doctor` first — it inspects the Codex binary, active mode, `app-auth` refresh health, server account availability, local profiles, and `~/.codex` state size, and prints concrete `fix:` steps.
- **Codex desktop app stuck on startup or 401/432 errors?** Check `codexctl app-auth status`. If the pinned account needs a login renewal, run `codexctl login <alias>` followed by `codexctl app-auth refresh` (or switch accounts with `codexctl app-auth enable --account <alias>`) and restart the desktop app.
- **`Cannot change this thread's model provider` when resuming?** On Codex `>= 0.171`, switch `resume` to `fork` (`codexctl codex --account <alias> fork <SESSION_ID>`), or rewrite rollouts with `codexctl session-provider rewrite` if you are not using `app-auth`.
- **Unattended scripts or CI jobs failing on prompts?** Pass `--allow-billing` and/or `--allow-resets` explicitly where intended, and use `--json` on `status`, `whoami`, `doctor`, and `rate` for stable machine parsing.
- **Mistyped an alias?** `codexctl` suggests the closest matching aliases automatically; run `codexctl list` to see all server accounts and local profiles.

<details>
<summary>Local paths and environment variables</summary>

| Path / Variable                   | Purpose                                                                       |
| --------------------------------- | ----------------------------------------------------------------------------- |
| `~/.codexctl/profiles/`           | Saved local profiles and metadata                                             |
| `~/.codexctl/login-homes/<alias>` | Isolated `CODEX_HOME` used during local `codexctl login`                      |
| `~/.codexctl/exec-homes/<alias>`  | Isolated `CODEX_HOME` for `codexctl exec --account <alias>`                   |
| `~/.codexctl/statusline.json`     | Local credential-free usage cache read by `codexctl statusline`               |
| `CODEX_HOME`                      | Inherited Codex home; `codexctl exec` refuses to overwrite it silently        |
| `CODEXCTL_PINNED_ALIAS`           | Exported to pinned children so recovery excludes the already-selected account |
| `CODEXCTL_SELECT`                 | Optional reset-aware selection policy override for `use`                      |
| `NO_COLOR`                        | Any non-empty value disables ANSI styling in `status` and `doctor`            |

</details>

---

## Command Reference

| Group                   | Commands                                                                                           |
| ----------------------- | -------------------------------------------------------------------------------------------------- |
| **Daily & Launching**   | `codex`, `status` (`--watch`, `--json`), `use`, `switch`, `whoami` (`--json`), `doctor` (`--json`) |
| **Accounts & Profiles** | `list`, `login`, `save`, `rename`, `label`, `remove`                                               |
| **Resets & Lending**    | `resets`, `reset`, `loans`                                                                         |
| **Server & Desktop**    | `connect`, `disconnect`, `migrate`, `devices`, `app-auth`, `session-provider`, `relay`             |
| **Metrics & Tooling**   | `rate`, `statusline`, `state cap`, `exec`, `completions`                                           |

Run `codexctl --help` or `codexctl <command> --help` for full usage and flags.

---

## Documentation

| Guide                                          | Covers                                                                                          |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| [Account Server Guide](docs/central-server.md) | Enrollment, migration, `app-auth`, lending, `session-provider`, server administration           |
| [Launching & Recovery](docs/launching.md)      | Load-balanced selection, 429/spend-cap recovery, `--account` pinning, `state cap`               |
| [Local Profiles](docs/local-profiles.md)       | Single-machine workflows, labels, identity checks, daemon restarts, `exec`                      |
| [Status & Pace](docs/status.md)                | Table columns, fleet pace, [JSON schema](docs/status-json.md), [statusline](docs/statusline.md) |
| [Banked Resets](docs/resets.md)                | Eligibility, expiry order, redemption flags                                                     |
| [Loopback Relay](docs/relay.md)                | Capacity-stop detection and retry advice for Codex lanes                                        |
| [Web Dashboard](docs/web-dashboard.md)         | Browser overview and self-service operations                                                    |
| [High Availability](docs/central-ha.md)        | PostgreSQL-backed HA account server deployment                                                  |
| [Glossary](GLOSSARY.md) & [ADRs](docs/adr/)    | Domain terminology, architecture decisions, and [coding standards](CODING_STANDARDS.md)         |

---

## Companion Tools

`codexctl` is part of the Sawmills multi-account AI CLI suite:

| Tool                                               | Target Agent               | Shared Architecture                                                           |
| -------------------------------------------------- | -------------------------- | ----------------------------------------------------------------------------- |
| **codexctl** (this repo)                           | OpenAI Codex CLI & Desktop | Fleet pace, loopback relay recovery, banked resets, `app-auth`, PostgreSQL HA |
| [claudectl](https://github.com/Sawmills/claudectl) | Anthropic Claude Code      | Earliest-weekly-reset selector, plain `claude` shim, holds, PostgreSQL HA     |
| [agyctl](https://github.com/Sawmills/agyctl)       | Google Antigravity (`agy`) | Per-model quota tracking, local proxy failover, resets, IDE & App integration |

---

## Contributing & Security

Contributions are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md), [GLOSSARY.md](GLOSSARY.md), and [CODING_STANDARDS.md](CODING_STANDARDS.md) before opening a pull request, then verify locally:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets
cargo test --all-targets
```

Report security issues privately by following [SECURITY.md](SECURITY.md). Release history lives in [docs/releases/](docs/releases/).

## License

[Apache-2.0](LICENSE)
