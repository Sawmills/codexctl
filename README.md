# codexctl

[![CI](https://github.com/Sawmills/codexctl/actions/workflows/ci.yml/badge.svg)](https://github.com/Sawmills/codexctl/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Sawmills/codexctl)](https://github.com/Sawmills/codexctl/releases/latest)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue.svg)](LICENSE)

**Multi-account manager, usage monitor, and recovery launcher for OpenAI Codex CLI.**

Run multiple Codex accounts across laptops, remote workers, and the Codex desktop app without juggling `auth.json` files, hitting silent spend caps, or leaking refresh tokens across machines.

```text
❯ codexctl status
┌──────────────┬────────┬───────────┬─────────────────────────────┬────────┬───────────────────────────┬────────┬───────────┐
│ Account      ┆ Plan   ┆ Long used ┆ Window resets               ┆ Resets ┆ Credits                   ┆ State  ┆ Pace      │
╞══════════════╪════════╪═══════════╪═════════════════════════════╪════════╪═══════════════════════════╪════════╪═══════════╡
│ personal     ┆ pro    ┆ 12%       ┆ in 5d 14h (Mon Dec 07 18:00)┆ 2/0    ┆ 43,320 credits available  ┆ server ┆ -8 behind │
│ work         ┆ promax ┆ 24%       ┆ in 5d 14h (Mon Dec 07 18:00)┆ -      ┆ 71,210 credits available  ┆ server ┆ +4 ahead  │
│ backup       ┆ pro    ┆ 4%        ┆ in 6d 20h (Wed Dec 09 00:00)┆ -      ┆ 61,710 credits available  ┆ server ┆ -1 behind │
│ Fleet        ┆        ┆           ┆                             ┆        ┆                           ┆        ┆ -2 behind │
└──────────────┴────────┴───────────┴─────────────────────────────┴────────┴───────────────────────────┴────────┴───────────┘
```

---

## Why `codexctl`

- **Stay in flow past rate limits and spend caps.** Spreads new Codex sessions across least-loaded included accounts and automatically resumes interrupted sessions when a lane hits 429s or a spend cap.
- **Keep refresh tokens on one owner.** Store credentials centrally on a private account server (with company SSO and short-lived token delivery) or locally in isolated profile homes — never duplicated across machines.
- **No silent billing.** Usage-based accounts are never auto-selected during recovery. Credit billing (`--allow-billing`) and banked rate-limit resets (`--allow-resets`) require separate, explicit approval.
- **Direct inference to OpenAI.** Prompts, code, and tool execution stay on your machine. Even in account-server mode, Codex sends inference requests directly to OpenAI.

```mermaid
flowchart LR
    U[You / Codex CLI / Desktop App] -->|Short-lived access token| C[codexctl]
    C <-->|Company SSO + device token| S[Account Server<br/>Encrypted Vault & Refresh Owner]
    U <-->|Direct Responses API<br/>code & tools stay local| O[OpenAI]
```

## Operating Modes

Choose the mode that fits your setup — both work with the same CLI.

| Capability                   | Account Server (Team / Multi-machine)                                                   | Local Profiles (Single machine)                                   |
| ---------------------------- | --------------------------------------------------------------------------------------- | ----------------------------------------------------------------- |
| Credential storage           | Encrypted server vault; refresh tokens stay off laptops                                 | Local `~/.codexctl/profiles/` store                               |
| Authentication               | Company SSO (`codexctl connect`)                                                        | Direct browser/device login (`codexctl login --local`)            |
| Switching accounts           | `codexctl use` updates the active pointer; unpinned running sessions refresh within 60s | Offline `~/.codex/auth.json` swap (no network call)               |
| Per-session isolation        | `codexctl codex --account <alias>` (private connection)                                 | `codexctl exec --account <alias> -- <cmd>` (isolated `exec-home`) |
| Desktop app ChatGPT features | `codexctl app-auth enable --account <alias>`                                            | Built-in `openai` provider                                        |
| Teammate lending & web UI    | `codexctl loans` and browser dashboard                                                  | —                                                                 |

---

## Install

Install [OpenAI Codex CLI](https://developers.openai.com/codex/cli) first, then install `codexctl`:

### Homebrew (macOS & Linux)

```sh
brew install Sawmills/tap/codexctl
```

### Cargo (from source)

```sh
cargo install --git https://github.com/Sawmills/codexctl --locked
```

### Prebuilt Binaries

Download archives with SHA-256 checksums for macOS (`arm64`, `x86_64`) and Linux (`arm64`, `x86_64`) from the [latest GitHub Release](https://github.com/Sawmills/codexctl/releases/latest).

### Shell Completions

Homebrew installs completions automatically. For manual installs:

```sh
mkdir -p "${fpath[1]}" && codexctl completions zsh  > "${fpath[1]}/_codexctl"
mkdir -p ~/.local/share/bash-completion/completions && codexctl completions bash > ~/.local/share/bash-completion/completions/codexctl
mkdir -p ~/.config/fish/completions && codexctl completions fish > ~/.config/fish/completions/codexctl.fish
```

---

## Quick Start

### With a Team Account Server

Ask your server operator for the HTTPS URL, enroll this machine with company SSO, and confirm the browser and terminal codes match:

```sh
codexctl connect --server https://YOUR-SERVER
codexctl status          # View accounts, weekly windows, resets, and fleet pace
codexctl use             # Activate the best available included account
codexctl codex           # Launch Codex on the least-loaded included account
```

Add or renew a server account's OpenAI login with `codexctl login work`. To transfer existing local profiles onto the server, follow the [migration guide](docs/central-server.md#transfer-existing-accounts) after stopping all previous credential owners.

### Local Only (Single Machine)

```sh
codexctl login work                        # Log in via an isolated login home
codexctl login personal                    # Add a second profile
codexctl status                            # Inspect rate-limit windows across profiles
codexctl use work                          # Offline swap of ~/.codex/auth.json
codexctl codex                             # Launch Codex with spend-cap recovery
```

---

## Core Workflows

### Launch, Pin, and Recover Sessions

```sh
codexctl codex                                        # Auto-select least-loaded included account
codexctl codex -- "implement the parser"              # Forward arguments directly to codex
codexctl codex --account work                         # Pin one session without switching other sessions
codexctl codex --account work resume SESSION_ID       # Resume a codexctl-central session on work
codexctl codex --account work fork SESSION_ID         # Fork an openai/desktop-app session onto work
```

> **Note on Codex `>= 0.171` and `resume` vs `fork`:** Modern Codex refuses to change a thread's saved `model_provider` during `resume`. To continue an `openai` session (for example, a pre-migration rollout or a thread started in the Codex desktop app under `app-auth`) on a server account, use `fork` — `codexctl` checks the rollout before launch and prints the exact `fork` command if the providers differ. In central mode without `app-auth`, you can also rewrite saved rollouts in place with `codexctl session-provider rewrite`.

See [Launching and Recovery](docs/launching.md) for load-balanced account selection, 429/spend-cap recovery, and billing flags.

### Pin the Codex Desktop App (`app-auth`)

The `codexctl-central` provider keeps refresh tokens off disk, which hides ChatGPT desktop features (apps, Meetings, web search). On a Mac running the Codex desktop app, `app-auth` supplies a server account through Codex's built-in `openai` provider using short-lived `chatgptAuthTokens` refreshed by a background launchd agent:

```sh
codexctl app-auth enable --account work --allow-billing
# If your Codex version is newer than the tested allowlist, add --allow-codex-version:
codexctl app-auth enable --account work --allow-billing --allow-codex-version
codexctl app-auth status
codexctl app-auth disable
```

See [Pin the Codex Desktop App](docs/central-server.md#pin-the-codex-desktop-app) for version checks and safety rules.

### Monitor Usage, Rate Limits, and Shell Prompts

```sh
codexctl status               # Usage windows, resets, credits, state, and fleet pace
codexctl status --watch       # Live-refreshing terminal fleet view (default 15s)
codexctl status --json        # Stable machine-readable JSON for scripts
codexctl rate --minutes 10    # Per-account response and 429 counts from local Codex logs
codexctl statusline           # Compact cached active-account usage for shell/tmux prompts
codexctl whoami --json        # Current active account (server, app-auth, or local)
codexctl doctor               # Diagnose Codex CLI, mode, app-auth, server, and state
```

- [Status table columns](docs/status.md)
- [JSON schema](docs/status-json.md)
- [Terminal status bar integration](docs/statusline.md)

### Banked Rate-Limit Resets

```sh
codexctl resets                 # List banked resets and expiry across accounts
codexctl resets --redeem work   # Redeem one banked reset for an exhausted account
codexctl reset work             # Alias for redeeming the soonest-expiring reset
codexctl resets --claim         # Claim resets about to lapse on exhausted accounts
```

Banked resets are only redeemed when an account has an exhausted window, spending the qualifying reset closest to expiry by default (local `codexctl reset --credit <ID>` can target a specific credit). Explicit account selection (`use`, `switch`, `--account`) never redeems a reset. See [Banked Resets](docs/resets.md).

### Lend Server Accounts to Teammates

```sh
codexctl loans lend personal --to teammate@company.com
codexctl loans list
codexctl loans end <LOAN_ID>
codexctl loans audit
```

Borrowed accounts automatically back off so the lender's lanes come first.

### Local Profiles, Pinned Commands, and State Maintenance

```sh
codexctl login --local work                     # Save a local profile (even when connected to a server)
codexctl switch                                 # Interactive fuzzy account picker
codexctl exec --account work -- codex           # Run one command with a pinned ~/.codexctl/exec-homes/work
codexctl state cap --max-bytes 21474836480      # Dry-run report of local ~/.codex SQLite/rollout size
```

`codexctl state cap --max-bytes 21474836480 --apply` compresses cold rollouts safely and indexes them so `codexctl codex resume` and `codexctl codex fork` restore them automatically before launching Codex. See [Local Profiles](docs/local-profiles.md) and [Cap Local Codex State](docs/launching.md#cap-local-codex-state).

---

## Safety & Billing Guarantees

- **Composite account identity.** Accounts are identified by workspace and login together — never by alias alone, and never overwriting credentials without positive identity agreement.
- **Strict billing boundaries.** Recovery never auto-selects usage-based accounts. Non-interactive switches that may bill credits fail closed unless `--allow-billing` is explicitly passed.
- **Separate reset approval.** `--allow-billing` never implies `--allow-resets`.
- **Non-destructive isolation.** Local `use` never contacts OpenAI. `exec` never modifies `~/.codex/auth.json` or the active account pointer. Pinned `--account` launches never move other running sessions.

---

## Command Reference

| Group                   | Commands                                                                                        |
| ----------------------- | ----------------------------------------------------------------------------------------------- |
| **Server & SSO**        | `connect`, `disconnect`, `migrate`, `devices`, `app-auth`, `loans`, `relay`, `session-provider` |
| **Launching**           | `codex` (auto-select, recovery, `--account`), `exec` (local pinned home)                        |
| **Switching**           | `use`, `switch`, `whoami`, `list`, `label`, `rename`, `remove`                                  |
| **Auth & Profiles**     | `login`, `save`                                                                                 |
| **Usage & Diagnostics** | `status` (`--watch`, `--json`), `doctor`, `statusline`, `rate`, `resets`, `reset`               |
| **Maintenance**         | `state cap`, `completions`                                                                      |

Run `codexctl --help` or `codexctl <command> --help` for full syntax and flags.

---

## Documentation

| Guide                                          | Covers                                                                                          |
| ---------------------------------------------- | ----------------------------------------------------------------------------------------------- |
| [Account Server Guide](docs/central-server.md) | Enrollment, migration, `app-auth`, `session-provider`, server administration                    |
| [Launching & Recovery](docs/launching.md)      | Automatic selection, 429/spend-cap recovery, `--account` pinning, `state cap`                   |
| [Local Profiles](docs/local-profiles.md)       | Single-machine workflows, labels, identity checks, daemon restarts, `exec`                      |
| [Status & Pace](docs/status.md)                | Table columns, fleet pace, [JSON output](docs/status-json.md), [statusline](docs/statusline.md) |
| [Banked Resets](docs/resets.md)                | Eligibility, expiry order, redemption flags                                                     |
| [Loopback Relay](docs/relay.md)                | Capacity-stop detection and retry advice for Codex lanes                                        |
| [Web Dashboard](docs/web-dashboard.md)         | Browser account overview and self-service operations                                            |
| [High Availability](docs/central-ha.md)        | PostgreSQL-backed HA account server deployment                                                  |
| [Glossary](GLOSSARY.md) & [ADRs](docs/adr/)    | Domain terminology, architecture decisions, and [coding standards](CODING_STANDARDS.md)         |

---

## License

[Apache-2.0](LICENSE)
