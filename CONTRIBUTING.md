# Contributing to `codexctl`

Thank you for contributing to `codexctl`. Before opening a pull request, read [GLOSSARY.md](GLOSSARY.md) for canonical domain terminology, [CODING_STANDARDS.md](CODING_STANDARDS.md) for code review standards, and [docs/adr/](docs/adr/) for recorded architectural decisions.

## Prerequisites

- Rust `1.89+` (edition 2024)
- Optional for PostgreSQL HA tests: local PostgreSQL 16 (`DATABASE_URL`)
- Optional for linting: [Trunk CLI](https://docs.trunk.io/cli) (`trunk check`)
- Optional for re-rendering the demo video: Node.js `20+`, `pnpm`, and `ffmpeg`

## Local Verification

Run the standard Rust checks before opening a pull request:

```sh
cargo fmt --all -- --check
cargo clippy --all-targets
cargo test --all-targets
```

If your changes touch the account server or PostgreSQL storage layer, also verify the real-database test suite and the `--no-default-features` local build:

```sh
cargo clippy --locked --all-targets --no-default-features
cargo test --locked --all-targets --no-default-features
```

When Trunk is installed locally, run `trunk check` to catch formatting, YAML, or advisory issues before CI runs.

## Design Invariants

Keep these core invariants intact when modifying account storage, recovery, or launching:

1. **Composite identity.** Identify accounts by workspace and login claims together. Require positive agreement before replacing stored credentials.
2. **Explicit billing and reset boundaries.** Recovery must never auto-select usage-based accounts. `--allow-billing` never implies `--allow-resets`.
3. **Isolated homes.** Preserve `~/.codexctl/login-homes/<alias>` and `~/.codexctl/exec-homes/<alias>`. Keep `codexctl use` local and offline; never let `codexctl exec` mutate `~/.codex/auth.json` or the active marker.
4. **No secret leakage.** Never log raw OAuth tokens, refresh tokens, or device bearer secrets. Tests must use temporary directories and never read or mutate real user auth stores.

## Re-rendering the Demo Video and Social Preview

The README GIF, 1080p MP4 walkthrough, and 1280x640 GitHub social preview are built programmatically with [Remotion](https://www.remotion.dev/) in [`demo-video/`](demo-video/):

```sh
cd demo-video
pnpm install
pnpm run render:all
ffmpeg -y -i ../docs/assets/codexctl-demo.mp4 \
  -vf "fps=12,scale=960:-1:flags=lanczos,split[s0][s1];[s0]palettegen=max_colors=128:stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3" \
  ../docs/assets/codexctl-demo.gif
```

## Pull Requests

- Use the pull request template (`Summary`, `Evidence`, `Merge Danger`).
- Keep commits focused and reference any related issues.
- Report security issues privately through [SECURITY.md](SECURITY.md) rather than a public pull request or issue.
