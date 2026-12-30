[中文](README.zh-CN.md) | English

![Libra](docs/image/libra-banner.png)

<div align="center">

# Libra — An AI-native Extended VCS Built for Agents

**Versioning the entire software creation lifecycle, not just code.**

</div>

Libra is an AI-native version control system that combines Git-compatible code history with capture of external AI coding sessions. It records supported agents' session and checkpoint metadata and, when transcript content is available, stores redacted snapshots in `refs/libra/traces`, so developers can inspect the context behind changes and carry that history with a repository.

Libra fits into existing developer workflows through Git-compatible objects and wire protocols. Its capture hooks support Claude Code, Codex, and OpenCode; those tools run the coding agents, while Libra records their work.

<div align="center">

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![CI](https://github.com/libra-tools/libra/actions/workflows/base.yml/badge.svg)](https://github.com/libra-tools/libra/actions/workflows/base.yml)
[![Discord](https://img.shields.io/badge/Discord-join-%235865F2?logo=discord&logoColor=white)](https://discord.gg/MTbb5rDYsC)
[![X](https://img.shields.io/badge/X-%40git_mono_AI-%231DA1F2?logo=x&logoColor=white)](https://x.com/git_mono_AI)
[![Docs](https://img.shields.io/badge/docs-docs.libra.tools-29B1FF)](https://docs.libra.tools)

</div>

---


> **Coverage-v2 source version:** The coverage-v2 descriptions below refer to the Libra 0.30.50 source line and later compatible versions. This is not a stable-release announcement; check the [official releases](https://github.com/libra-tools/libra/releases) and `libra --version` for installed support. Other sections retain their own version requirements. Coverage-v2 does not prove native origin or authorize native reasoning artifacts.

In Libra 0.30.50, coverage-v2 capture retains supported
visible OpenCode reasoning as redacted typed turns while preserving ordinary v1
bytes. An interrupted old action settles first; a new action can recapture that
reasoning once. A rejected source in a session with v2 history stops capture;
inspect `libra agent doctor` and start a new session. Native proof fields still
require independent source verification. See the [capture reference](docs/commands/agent.md#coverage-v2-capture-libra-03050).


## Key Differentiators

| Capability | Traditional VCS (Git) | Libra |
|-----------|----------------------|-------|
| **Versioned Artifacts** | Code history | Code history + captured agent checkpoints and redacted transcripts |
| **AI Collaboration** | Manual commit messages | External-agent session and checkpoint history |
| **Knowledge Reuse** | Code snapshots | Inspectable captured context alongside repository history |
| **Security** | External GPG/SSH setup | Built-in vault with per-repo key isolation |
| **Agent Integrations** | N/A | Capture hooks for Claude Code, Codex, and OpenCode |
| **Automation** | External CI/CD | Repository rules for cron and VCS events |

---

## Quick Start

### Install

```bash
# macOS (Apple Silicon) / Linux (amd64, arm64) — recommended (default channel: stable; SQLite default backend)
# Intel macOS has no prebuilt binary; build from source from the source-build notes below.
# The installer verifies an Ed25519-signed release manifest and the binary's
# sha256/size before installing; see docs/installation.md for the trust model.
curl -fsSL https://download.libra.tools/install.sh | sh

# Beta channel (compiles SQLite + Redb backends and defaults NEW repos to Redb; strict Ed25519 verification, no unverified fallback)
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --channel beta
# Or via environment variable: curl -fsSL https://download.libra.tools/install.sh | LIBRA_CHANNEL=beta sh

# Windows (PowerShell) — stable (default) or beta
# irm https://download.libra.tools/install.ps1 | iex
# & ([scriptblock]::Create((irm https://download.libra.tools/install.ps1))) -Channel beta
# Or via environment variable: $env:LIBRA_CHANNEL="beta"; irm https://download.libra.tools/install.ps1 | iex

# Homebrew (macOS / Linux — tracks stable / SQLite)
brew install libra-tools/libra/libra
```

<!-- verify-source-approval -->
**Source builds are candidates until independently verified.** A public branch,
tag, or source archive only identifies a *source candidate*, not an approved
installable release. Official ordinary source installation requires selecting the
channel, platform, exact version, and release record `RELEASE_ID` from that
version's entry on the official release/install page and running an independently
obtained verifier before Cargo starts:
`"$SOURCE_VERIFY" verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary`
(`SOURCE_VERIFY` is an absolute path to the independently verified verifier binary
and `SOURCE` is an isolated read-only source directory outside this repository).
If verification fails, is paused, or is revoked/expired, stop immediately: do not
substitute another or "latest" tag, do not overwrite an existing binary, and keep
the previous working version. Help paths: see [docs/installation.md](docs/installation.md)
and the [official releases page](https://github.com/libra-tools/libra/releases); when
reporting a failure, include platform, exact version/commit, and error code. Until
an official `SOURCE_VERIFY` verifier and signed source-approval record are
available for a release, source builds remain local candidate builds (they are not
marked official and never auto-upgrade).

```bash
# From source (requires Rust; default Cargo features build SQLite-default libra only).
# SOURCE_VERIFY above must have approved the read-only tree at /path/to/verified-source
# (including its Cargo.lock digest) before Cargo starts; a checkout or tag alone is
# still an unapproved source candidate.
# Run Cargo from an empty scratch directory, never from inside the source tree, so
# the checkout's own .cargo/config.toml cannot alter the verified recipe.
cd /path/to/empty-scratch-dir
CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --bin libra
```

The build writes `/path/to/external-target/release/libra`; run that binary directly,
or install it into a fresh, dedicated `CARGO_INSTALL_ROOT` from the same empty
scratch directory with
`CARGO_TARGET_DIR=/path/to/external-target CARGO_INSTALL_ROOT=/path/to/fresh-empty-root cargo install --path /path/to/verified-source --locked --bin libra`
(which places the binary at `/path/to/fresh-empty-root/bin/libra`). Do not run a bare
`cargo build`/`cargo install` from the checkout directory: Cargo discovers its
configuration from the current directory, not from `--manifest-path`, and the
`.cargo/config.toml` of an unverified tree would silently change what is built.
Plain Cargo default features (`default = ["storage-sqlite", "gui"]`) make a default
source build SQLite-default, and it reports exactly two lines in `libra --version`:
`libra <version>` then `channel: stable (default storage: sqlite)`. To build a
Redb-default binary with both backends compiled (matching the `beta` release
recipe), pass `--no-default-features --features storage-sqlite,storage-redb,storage-queue,gui,keyring`.

Current main source builds support native Windows Agent Session Capture on
local NTFS drives with OpenCode 2.x. This support is not included in the
v0.30.50 release binaries. See the [Windows capture setup](docs/commands/agent.md#native-windows-capture)
for exporter trust and the Windows sandbox limitations.

The script installer also creates the optional shorthand
`~/.libra/bin/lba -> libra` as a relative symlink. Re-running the same version
repairs a missing alias without replacing the binary. Use `--no-alias` or
`LIBRA_NO_ALIAS=1` to opt out; an existing user-owned `lba` is never
overwritten. See [installer behavior and options](docs/installation.md).

#### Auto-upgrade (opt-in)

Official script installs can opt in to automatic upgrades:

```bash
libra config set --global upgrade.mode auto        # auto | manual | off (default off)
libra config set --global upgrade.channel beta     # stable (default, SQLite default) | beta (Redb default)
libra upgrade --channel beta                       # switch update channel explicitly (--allow-downgrade for older targets)
libra upgrade --channel stable                     # switch update channel back to stable (does NOT convert existing repos)
```

When `auto` is set, Libra checks a signed release manifest at
`https://download.libra.tools` alongside your normal commands and installs a
newer signed release in the background; the check is throttled, budget-limited,
and never affects your command's outcome. First-phase support is Linux
x86_64/aarch64 and macOS aarch64; Windows is published but auto-upgrade returns
`UnsupportedPlatform` and leaves the binary untouched. Third-party and manual
installs (Homebrew, from-source, package managers) never auto-upgrade and are
never marked official. Failed upgrades roll back to the previous version
automatically. The mode lives in `{LIBRA_HOME}/upgrade/settings.json`, not in
the SQLite config. See [auto-upgrade](docs/auto-upgrade.md).

Official script installers install `libra` (plus the optional `lba` alias); they do
not install `libra-migrate`, which is not part of the four-platform release binary
matrix. Switching channels or upgrading never converts an existing repository's
physical backend. If you must migrate a Redb repository to SQLite or back, do not
rely on switching channels or run a bare `libra-migrate --to ...` that discovers a
parent directory: use an approved, verified migration build and specify the exact
repository (`--repo`), `--dry-run` preflight, and an independent backup first.

### Storage backends and release channels

In the current `v0.30.812` transition state, three separate concepts must not be
conflated:

1. **Physical repository storage backend (`sqlite` vs `redb`)** — where repository
   metadata lives:
   - SQLite-backed repositories store metadata in `.libra/libra.db` (plus capture
     storage). Pure `storage-sqlite` builds, the `stable` release channel, and
     dual-backend `stable-channel` builds without `redb-default` all default new
     repositories to `sqlite`.
   - Redb-backed repositories store `.libra/redb/git.gen-00000001.redb`,
     `.libra/private/capture.gen-00000001.redb`, and `.libra/storage-format.json`.
   - Only two recipes default **new** repositories to `redb`: the dual-backend
     `beta` recipe (`storage-sqlite,storage-redb,storage-queue`, compiled without
     `stable-channel`) and any build that explicitly enables `redb-default`. A
     dual-backend build compiled with the `stable-channel` feature but **without**
     `redb-default` keeps defaulting new repositories to `sqlite` and reports
     `channel: stable (default storage: sqlite)`, while still accepting
     `--ref-storage-format=redb` and, once the Redb runtime unlock is active in that
     build, `LIBRA_STORAGE_BACKEND=redb` for a new repository.
   - Wherever `redb` is the compiled default, a new repository can still override it
     with `LIBRA_STORAGE_BACKEND=sqlite`; existing repositories always open with
     their recorded backend authority, and a conflicting `LIBRA_STORAGE_BACKEND`
     fails closed (`LBR-CLI-003`) rather than overriding or migrating them.
   - `vault.db` (encrypted signing keys and credentials) is SQLite-backed via
     `libvault` on **every** repository backend; its presence does not mean the
     repository engine is SQLite.
2. **Build / release channel (`stable` vs `beta`)** — which release recipe and
   binary capabilities you installed (not the Git ref format and not an automatic
   migration command):
   - `stable` release binaries are compiled with `--no-default-features --features
     storage-sqlite,gui,keyring` (SQLite only; default storage `sqlite`).
   - `beta` release binaries are compiled with `--no-default-features --features
     storage-sqlite,storage-redb,storage-queue,gui,keyring` (both engines compiled;
     default new-repo storage `redb`).
   - A dual-backend build compiled with `stable-channel` (so it reports `stable`)
     without `redb-default` keeps `sqlite` as the new-repository default; only
     `redb-default` or the `beta` recipe switches the new-repository default to `redb`.
   - `LIBRA_STORAGE_BACKEND=sqlite` (or `redb`, if compiled into the binary)
     selects the backend only for a *new* repository with no existing manifest,
     `libra.db`, or Redb fragments; on an existing repository a conflicting value
     fails closed (`LBR-CLI-003`) and never silently switches engines.
   - Later SQLite retirement milestones (not yet active in `v0.30.812` / Wave 1) may
     change channel defaults; SQLite has **not** been removed in Wave 1.
3. **Logical ref-storage format** — Git reference-format compatibility metadata
   (`extensions.refstorage`), distinct from the physical engine. Libra persists refs
   inside the repository database on either backend; `--ref-storage-format` accepts
   `files`, `reftable`, `sqlite`, or `redb`.

Check which binary you have:

```bash
libra -V                      # prints only: libra <version>
libra version                 # same identity line as -V
libra --version               # prints exactly two lines: libra <version>, then channel: <stable|beta> (default storage: <sqlite|redb>)
# e.g. stable release: libra 0.30.812 / channel: stable (default storage: sqlite)
# e.g. beta release:   libra 0.30.812 / channel: beta (default storage: redb)
libra version --build-options # identity + default-hash: sha1 + default-ref-storage-format: files
```

The `beta` release recipe (both engines, no `stable-channel` feature) prints
`channel: beta (default storage: redb)`. A dual-backend `stable-channel` build without
`redb-default` prints `channel: stable (default storage: sqlite)` exactly like the
SQLite-only stable release; with `redb-default` it keeps the `stable` channel name but
its default storage is `redb`. `libra --version` is the authority for the compiled
default of the binary you actually run.

`libra version --build-options` reports `default-ref-storage-format: files` for
upstream Git `test-lib.sh` discovery; that `files` value is the Git-compatible
logical reference-format probe and is **not** the SQLite or Redb storage backend.
Use `libra --version` to inspect compiled channel/storage defaults, and inspect
`.libra/storage-format.json` (or the repository manifest) to confirm an existing
repository's physical backend.

### Initialize Your First Repository

```bash
# Create a new Libra repository
libra init my-project
cd my-project

# Or convert an existing Git repository
libra init --from-git-repository /path/to/existing/git/repo
```

### Use Agent Capture

```bash
# Trust the OpenCode exporter (adjust this directory for your installation)
libra agent rpc trust --dir "$HOME/.opencode/bin"
libra agent rpc trust opencode

# Install this repository's capture plugin, then check the installation
libra agent add opencode
libra agent list
libra agent doctor

# Run OpenCode in this repository, complete a turn, then exit
opencode

# Inspect captured sessions and checkpoints
libra agent session list
libra agent checkpoint list
```

Use the directory containing your actual OpenCode executable if it differs from
the path above. Start OpenCode after installing the plugin; `--pure` /
`OPENCODE_PURE=1` disables capture.

> See the [agent command guide](docs/commands/agent.md) for supported agents, provider setup, and session management.

---

## Core Features

### 🧠 External Agent Capture & Trace History

`libra agent` records sessions and checkpoints from supported external coding agents. Checkpoint metadata is indexed locally; when transcript content is available, redacted snapshots are stored as repository objects reachable from `refs/libra/traces`. Use `libra agent session`, `checkpoint`, and `doctor` to inspect captured state, and `libra agent push` to share traces with a remote.

`libra review` and `libra investigate` run supported external agent CLIs in isolated workspaces for read-only reviews and investigations. `libra agent bridge --stdio` exposes the repository-scoped DeepSeek Harness bridge over JSON-RPC. See the [review](docs/commands/review.md), [investigate](docs/commands/investigate.md), and [agent](docs/commands/agent.md) guides.

The former `libra code` UI/runtime and `libra publish` site host were removed in 0.23.x. External-agent capture uses `libra agent`; repository backup uses `libra cloud`.

```
.libra/
├── libra.db              # SQLite-backed repos: VCS state (Redb repos use redb/ + private/capture.gen-*.redb)
├── storage-format.json   # Present on Redb repos: manifest / backend authority record
├── vault.db              # Encrypted signing keys and credentials (SQLite via libvault on all backends)
├── objects/              # Object store (loose + pack, compatible with Git)
└── sessions/agent/       # Local agent capture event logs
```

### 🔄 Git-Compatible Foundation

Libra uses Git-compatible objects, index and pack formats, and supports Git remote workflows with servers such as GitHub, GitLab and Gitea. Command and flag coverage varies; consult the [compatibility matrix](COMPATIBILITY.md) for supported behavior and limitations.

Key difference: Git manages files. Libra manages **creation**.

### 🔐 Vault-Backed Security

By default, `libra init` creates a per-repository encrypted vault and generates a **GPG signing key**. Generate **SSH authentication keys** separately with `libra config generate-ssh-key --remote origin`. Signing and authentication keys are isolated per repository. See the [configuration guide](docs/commands/config.md).

### 🛡️ Sandbox Diagnostics

`libra sandbox status` reports the backend and enforcement available for Libra operations that request its internal sandbox. External coding agents keep their own execution and safety policies.

### ☁️ Tiered Cloud Storage & Backup

- **Tiered storage**: Offload large objects to S3/R2/RustFS with local LRU caching
- **Cloud backup**: Sync repository objects, references and captured agent history to Cloudflare D1 + R2
- **Portable**: Restore backed-up repository state and captured context on another machine

---

### Remote Mega2 browser

`libra mega2 browser --server http://127.0.0.1:9000` opens a terminal with a
directory tree on the left and read-only file content on the right. Expand
directories with Enter/Right, select a file to preview it, and use Tab to switch
panes. Previews highlight recognized code/configuration types; `--no-color`
disables syntax colors. Text previews are limited to 256 KiB. No clone or local repository is
required; `--list`/`--json` still return one directory level for scripts.
See the [browser guide](docs/commands/mega2.md) for keys and limits.
Use `a` to create a directory, `m` to move a file or directory, `e` to rename
a directory, or `t` then `a` to create a tag; these shortcuts do not require
Shift. Names and tag messages are entered in centered popup dialogs. Moving
uses a separate destination-folder picker: Right browses, the first Enter
chooses a destination, and the second Enter confirms; Esc goes back or cancels.

## Supported External Agents

The supported capture roster is **Claude Code**, **Codex**, and **OpenCode**. Use `libra agent list --schema-version 2 --json` to inspect installation state and import/export capabilities.

The current macOS ordinary OpenCode capture baseline is official **OpenCode 2.0.29** with **Libra 0.30.49**. Session-directory filtering, native executable selection behind supported package-manager launchers, and the empty metadata-only export warning require **Libra 0.30.50 or later**. Follow the [exporter-trust and capture-plugin setup](docs/commands/agent.md#opencode-ordinary-capture-on-macos-libra-03049); `opencode --pure` disables capture. Unsupported reasoning state, its timing, and readable reasoning text are retained in a safe ordinary checkpoint. The checkpoint remains `Unproven` / `Partial`. Historical imports containing unsupported reasoning state still fail with `LBR-AGENT-020`. This ordinary path does not admit native `signature`, `redactedData` or `reasoningEncryptedContent` artifacts or prove complete reasoning coverage; native source proof remains unproven.

> See the [agent command guide](docs/commands/agent.md) for provider setup, capture boundaries, and session management.

---

## Community & Resources

| Resource | Link |
|----------|------|
| **Website** | [libra.tools](https://www.libra.tools) |
| **Documentation** | [docs.libra.tools](https://docs.libra.tools) |
| **Discord** | [Join the community](https://discord.gg/MTbb5rDYsC) |
| **X / Twitter** | [@git_mono_AI](https://x.com/git_mono_AI) |
---

## Contributing

We welcome contributions from developers, AI researchers, and anyone passionate about the future of software creation. Before submitting a Pull Request, please ensure your code passes our quality checks:

```bash
# Run clippy with all warnings treated as errors
cargo clippy --all-targets --all-features -- -D warnings

# Check code formatting (requires nightly toolchain)
cargo +nightly fmt --all --check

# Fix formatting automatically if needed
cargo +nightly fmt --all

# Run the default acceptance suite
cargo test --all
```

For Windows installation, see the [Windows installation instructions](docs/installation.md#windows).

For detailed contribution guidelines, see [docs/contributing.md](docs/contributing.md).

---

## License

MIT License — see [LICENSE](LICENSE) for details.

Copyright (c) 2025-2026 Web3 Infrastructure Foundation.

Copyright (c) 2026 GitMono Limited.

---

<div align="center">

**[Get Started](https://docs.libra.tools/en/docs/getting-started) · [Join Discord](https://discord.gg/MTbb5rDYsC) · [Follow on X](https://x.com/git_mono_AI)**

</div>
