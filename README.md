# RuneAgent

**AI coding agent for your terminal.** Local-first, bring your own key, runs on
Linux, macOS and Windows.

[![Rune CI](https://github.com/AtorynLabs/rune/actions/workflows/rune-ci.yml/badge.svg)](https://github.com/AtorynLabs/rune/actions/workflows/rune-ci.yml)
[![License: Apache-2.0](https://img.shields.io/badge/License-Apache%202.0-blue.svg)](LICENSE)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-lightgrey.svg)](https://atoryn.com/Studio)

Rune works inside your terminal: it reads and edits your code, runs commands
under sandboxed permissions, and talks directly from your machine to the model
provider you choose. Your sessions, history, files and API keys stay yours.

**[Website](https://atoryn.com/Studio) ·
[Manual](https://atoryn.com/Studio/docs) ·
[Changelog](https://atoryn.com/Studio/changelog)**

No screenshots here: a recorded session replays live on the
[website](https://atoryn.com/Studio) — watch Rune plan, edit, run and approve
in a real terminal.

## Install

Linux and macOS:

```bash
curl -fsSL https://atoryn.com/Studio/install.sh | sh
```

Windows (PowerShell):

```powershell
irm https://atoryn.com/Studio/install.ps1 | iex
```

Self-contained binaries — no runtime dependencies, no account, no shell profile
edits. On Linux and macOS the installer links `rune` into a folder already on
`PATH`, so the window that ran it can use `rune` at once. Releases are signed
(ECDSA P-256 over SHA-256) and the installers verify the checksum list before
anything is installed.

## Quick start

```bash
rune                            # open the current folder as a workspace
rune -p "fix the login bug"     # run one prompt and exit
rune -session                   # pick up a past session
```

Inside the app: `/help` lists every command, `/settings` picks the provider and
model, `/rewind` steps back without losing history. On first run, add a
connection (`rune -provider add <name> -key <key>` or the settings screen) —
keys go into an encrypted vault, never into config files.

## Highlights

- **Local-first** — sessions, project memory, checkpoints and credentials live
  in your own home directory. No account, no login.
- **Bring your own key** — hosted providers or any OpenAI-compatible and
  Anthropic-compatible endpoint, including local servers and gateways.
- **Parallel sub-agents** — spawn isolated workers for research, refactors and
  multi-part tasks; watch them from a side panel, steer them, read their logs.
- **Computer use** — operate desktop apps and browsers through a
  permission-gated action ladder, with a human anchor window on every OS.
- **Rewind and branches** — rewind any turn, branch a session, replay the
  transcript; nothing is silently rewritten.
- **Sandboxed tools** — file writes, commands and network access go through
  single security gates with per-tool permission modes.
- **Skills** — shareable, versioned workflows under `.rune/skills/`,
  installable per project or per user.
- **MCP** — connect external tool servers to extend what Rune can do.

## Configuration

Workspace settings live in `rune.toml` (nothing secret) and credentials in the
encrypted vault. `rune -settings` shows what is in force for the workspace;
`rune -config check` validates your configuration and `rune -config explain`
explains every key. The
[manual](https://atoryn.com/Studio/docs) carries the full reference.

## Documentation

- Manual: <https://atoryn.com/Studio/docs>
- Changelog: <https://atoryn.com/Studio/changelog>
- Installers and releases: <https://atoryn.com/Studio>

## Development

The baseline toolchain for local builds and CI is `rust-toolchain.toml`
(with `rustfmt` and `clippy`). From a clone:

```bash
git clone https://github.com/AtorynLabs/rune.git
cd rune
mkdir -p target/test-tmp
cargo build --workspace --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings

# Never test against your live ~/.rune
RUNE_HOME="$PWD/target/ci-rune-home" \
  cargo test --workspace --locked --no-fail-fast
```

`python3 scripts/check_git_policy.py --check-tracked` and
`python3 -B scripts/test_git_policy.py` hold the repository's file policy.
GitHub Actions runs the same quality gate plus release builds on Linux
(glibc and musl, x86_64 and arm64), macOS (Apple silicon and Intel) and
Windows (x64 and arm64).

## Contributing

Issues and pull requests are welcome. The loop is short:

1. Fork and create a branch.
2. Make the change with a regression test that fails without it.
3. Run the gate above (fmt, clippy, tests, policy checks) — CI runs exactly
   the same steps.
4. Open a pull request against `main`.

Rune is pre-1.0: changes between minor versions are expected, and stored data
is migrated automatically on upgrade.

## Repository layout

| Path | Contents |
| --- | --- |
| `Engine/` | Agent engine: tools, permissions, sandbox, provider clients, store |
| `Cli/` | The `rune` binary: terminal UI, host protocol, bundled assets |
| `docs/` | Architecture, git policy and provider contracts |
| `scripts/` | Release builds, smoke tests and repository policy checks |
| `.github/workflows/rune-ci.yml` | Rune CI: quality gate on every push, release matrix on tags and `rune/*` |
| `.rune/skills/` | Skills shipped with the project |

## License

Source code is licensed under the [Apache License 2.0](LICENSE). The official
RuneAgent binaries published at atoryn.com/Studio remain governed by the
RUNEAGENT LICENSE shipped with each release.
