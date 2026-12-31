# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## ⚠️ This repository is a Libra repository — use `libra`, not `git`

This working tree is version-controlled by **Libra**, not Git: its metadata lives in `.libra/` (there is no `.git/`). Run **`libra <command>`** for all version-control operations — `git` commands will not work here.

`libra` is installed on `PATH`. If it is missing locally, install it with:

```bash
curl --proto '=https' --tlsv1.2 -sSf https://download.libra.tools/install.sh | sh
```

Its CLI is largely Git-compatible, so the everyday commands map one-to-one — just swap the binary name:

```bash
libra status              # not: git status
libra add <path>          # not: git add
libra commit -s -m "..."  # not: git commit (-s adds the required DCO trailer)
libra log                 # not: git log
libra diff                # not: git diff
libra branch / switch / checkout / merge / rebase / push / pull / fetch …
```

Compatibility is *partial* and governed by the four-tier matrix in [`COMPATIBILITY.md`](COMPATIBILITY.md) (`supported` / `partial` / `unsupported` / `intentionally-different`) — consult it before assuming a Git flag or subcommand behaves identically. Libra also adds AI-native subcommands with no Git equivalent (`automation`, `sandbox`, `agent`, `review`, `investigate`), plus further Libra-only commands graded `intentionally-different` in the matrix (`upgrade`, `op`, `cache`, `logfile`, `cloud`, `layer`, `sparse-view`, `hydrate`, `file`, `alternates`, `deps`, `metadata`, `revision`, `dirty`, `service`, `auth` / `login` / `logout` / `whoami`, and `media` in `--features fastcdc` builds). `libra --help` lists them (all but `op` also appear in a "Command Groups" row). (`code`, `code-control`, `graph`, `usage` and `publish` were removed in the 0.23.0 breaking release — external-agent capture is `libra agent`, repository backup is `libra cloud`.)

For scripted / agent use every command accepts the global `--json` (or `--json=ndjson`), `--machine`, `--quiet`, `--exit-code-on-warning`, `--no-pager`, `--color=<when>`, `--no-replace-objects` (Git's global replace-ref bypass, paired with `GIT_NO_REPLACE_OBJECTS` and `GIT_REPLACE_REF_BASE`), `--attr-source=<tree-ish>` (Git's global attribute source, overriding `GIT_ATTR_SOURCE`), and `--no-lazy-fetch` (paired with `GIT_NO_LAZY_FETCH`) flags; `libra help error-codes` prints the stable error-code table (`docs/error-codes.md` is compiled into the binary).

(Note: this constraint is about operating *in* this repo. To build/test the Libra source itself, use the `cargo` commands in **Build & Development Commands** below; to run the in-tree build of the CLI use `cargo run -- <command>`.)

## Project Overview

Libra is an **AI agent–native version control system** written in Rust. It partially implements a Git client with full on-disk format compatibility (`objects`, `index`, `pack`, `pack-index`) while using SQLite for transactional metadata (`config`, `HEAD`, `refs`). It is designed for monorepo/trunk-based development with tiered cloud storage (S3/R2) and a Cloudflare D1/R2 backup path.

The former `libra code` Web Code UI and the top-level `libra graph` / `libra usage` / `libra publish` surfaces were removed in the 0.23.0 breaking release; external-agent capture is `libra agent`, read-only `review` / `investigate`, `sandbox` and `automation` remain, and repository backup is `libra cloud`. The Git surface is governed by a four-tier compatibility matrix (`supported` / `partial` / `unsupported` / `intentionally-different`) tracked in [`COMPATIBILITY.md`](COMPATIBILITY.md); AI-only commands (`automation`, `sandbox`, `agent`, `review`, `investigate`, `cloud`) are explicitly Libra-only extensions.

The default `cargo build` embeds no Next.js export (`WebAssets` and its `build.rs` embed were removed in 0.23.x); the `web/` frontend tree and the former Publish Cloudflare Worker (`worker/`) were both fully removed in 0.23.x.

Self-upgrade and release signing: `libra upgrade` updates an official script install over the Ed25519-signed stable channel (`src/internal/upgrade/`, `docs/auto-upgrade.md`, `docs/development/internal/release-signing-auto-upgrade.md`). The `upgrade.mode` switch lives in `{LIBRA_HOME}/upgrade/settings.json`, never in SQLite. The public trust table in `src/internal/upgrade/trusted_keys.rs`, the pinned key constants in `install.sh` / `install.ps1`, and the ceremony record line in `docs/development/internal/release-signing-auto-upgrade.md` are asserted equal by a unit test — a key change must update all four files together.

## Build & Development Commands

### Essential Commands

```bash
# Format code (requires nightly toolchain)
cargo +nightly fmt --all

# Lint — all warnings must be resolved before committing (all features on)
cargo clippy --all-targets --all-features -- -D warnings

# Dependencies compile at opt-level 2 in dev profile (TA-05: kills the 5-17s
# opt-0 RSA keygen in every `libra init --vault`); first build after checkout
# recompiles deps once (+10-20 min), behavior unchanged.
# Quick compile check
cargo check
cargo build

# Run the full local suite and fail if the checkout's SQLite schema changes.
python3 tests/check_repository_schema.py -- cargo test --all

# Pre-PR affected-test runner (auto-detects libra/git diff, maps tests/INDEX.md + static guards via cargo nextest)
python3 -B tests/run_affected_tests.py

# Local accelerated full suite. Every `cargo blaze` test command, focused or
# full, must export both variables. ra-jit starts the test binary itself after
# `cargo test --no-run` and does not apply `.cargo/config.toml` `[env]`.
# 33554432 is 32 MiB. 1.99.0 is the rustc this ra-jit accelerates.
# See docs/development/integration/integration-test-plan.md section 3.4.
env RUST_MIN_STACK=33554432 RUSTUP_TOOLCHAIN=1.99.0 \
  bash -c 'set -a; source .env.test; set +a; exec python3 tests/check_repository_schema.py -- cargo blaze test --all'

# Faster full suite via cargo-nextest (one process per test; external-resource
# mutual exclusion comes from the generated .config/nextest.toml — regenerate
# with `sh tests/NEXTEST_GROUPS.sh` after touching tests/SERIAL_REGISTRY.tsv).
# Outside a task-card plan, `cargo test --all` remains the literal third gate.
# For plan-driven work, ER-13/ER-14 make dual-env nextest the authoritative
# full-suite gate; `cargo test --all` is diagnostic unless a named card adds it.
# GOV-LTR-CO-01 requires dual-env nextest; the recorded in-process
# cargo-test deferral stays diagnostic and cannot replace nextest. Pinned install:
cargo install cargo-nextest --version 0.9.143 --locked   # verify: cargo nextest --version
python3 tests/check_repository_schema.py -- cargo nextest run --all

# Local test evidence/driver artifacts (junit archives, batch logs) should go
# to a persistent scratch dir surviving reboots — set LIBRA_TEST_SCRATCH_DIR
# to a directory on durable media (system /tmp is wiped on reboot). This is a
# plan-driver convention only; nothing in-tree reads the variable.

# .cargo/config.toml sets RUST_MIN_STACK=32 MiB (33554432) for every
# cargo-launched process (debug test binaries overflow the 2 MiB default).
# The CLI itself runs on a 32 MiB thread (src/main.rs). `cargo blaze test`
# must export the same value; see integration-test-plan.md section 3.4.
# It also sets LIBSQLITE3_FLAGS to build the
# bundled SQLite with SQLITE_DEFAULT_MEMSTATUS=0 (memory statistics take a
# process-wide mutex in every allocation, which convoys in-process parallel
# tests); changing it recompiles libsqlite3-sys and everything above it.

# Run specific tests (tests/command/*.rs compile into the single `command_test` binary)
cargo test command::init_test
cargo test add_test
cargo test --test command_test add_test

# Run the CLI
cargo run -- <command>          # e.g. cargo run -- status

```

### Cargo Features

| Feature | Purpose |
|---------|---------|
| `worktree-fuse` | Enable Unix FUSE-backed worktree commands (Linux/macOS only) |
| `test-network` | Gate L2 tests requiring outbound network but no secrets |
| `test-live-ai` | Retired in 0.23.x: the Code-era live LLM targets were removed and no `[[test]]` target requires the feature |
| `test-live-cloud` | Gate L3 tests hitting real D1/R2 endpoints |
| `test-live-agent` | plan-20260713 live agent gate: real local `claude`/`codex`/`opencode` CLI data on the dev acceptance machine (requires `LIBRA_RUN_LIVE_AGENT_GATE=1`; missing stores print skipped) |
| `subagent-scaffold` | Schema-only sub-agent contract scaffold (CEX-S2-10, gated on CP-4 in production) |
| `test-upgrade` | plan-20260714 §A.11 auto-upgrade test hooks (trust-root/endpoint injection; needs `LIBRA_TEST=1` at runtime; release builds must never enable it) |
| `otlp` | OTLP trace export (lore.md 1.7): one vetted command-span to an explicitly configured collector; default binary unaffected |
| `fastcdc` | Default-OFF FastCDC LFS media transport (lore.md §6): enables the `libra media` command and `media_fastcdc_test`; must never join `default` (`compat_fastcdc_feature_gate_guard`) |
| `keyring` | OS-keyring auth backend (lore.md 2.7): release builds are built with `--features keyring` (`release.yml`); default dev builds unaffected (`auth_keyring_backend` test) |

### CI Pipeline (`.github/workflows/base.yml`)

`base.yml` runs on pull requests, pushes to `main` or `release/**`, and `workflow_dispatch` (verify the live workflow before each D mapping). Workflow-level `defaults.run.shell` is `bash`; on Windows runners this selects Git Bash. Linux jobs require `[self-hosted, Linux, X64]`, and the Windows quality gate requires `[self-hosted, Windows, X64]`. Linux `compat-clippy` and the four Linux backend test job groups tune concurrency against host/cgroup/affinity CPU limits (`tune-runner-concurrency.sh`) and manage per-runner Cargo caches (`setup-cargo-target-dir.sh`); `compat-windows-clippy` uses only `setup-cargo-target-dir.sh`, and `compat-rustfmt` uses neither helper. Internal non-fork PRs and non-protected manual dispatches reuse per-runner `i/` lanes, while fork PRs and protected `main`/`release/**` builds stay ephemeral on the shared runner pool until write-isolated runners exist.
1. **compat-rustfmt** — `cargo +nightly fmt --all --check`, the `third-party/rust/crates` redundancy check, CI helper unit tests, CI coverage-parity audit, and strict backend test accountability.
2. **compat-clippy** — `cargo clippy --all-targets --all-features -- -D warnings`, dual SQLite/Redb `cargo check --lib --bins`, and `RUSTDOCFLAGS="-D rustdoc::broken_intra_doc_links" cargo doc --no-deps --all-features`.
3. **compat-windows-clippy** — native Windows strict Clippy and rustdoc intra-doc link checks; sets `AWS_LC_SYS_PREBUILT_NASM=1` so `aws-lc-sys` can use its checked-in prebuilt NASM objects and selects a native Windows Perl with the modules required by `openssl-src`. The full offline shards remain Linux-only until the remaining Windows ACL failures tracked by #1404 are closed.
4. **compat-offline-core (1/12 .. 12/12)** — 12-shard default SQLite offline suite (`cargo-nextest 0.9.143`, partitions `1/12` through `12/12`) plus SQLite doctests on shard 1. Test steps use isolated `HOME` / `USERPROFILE` / `XDG_CONFIG_HOME` and scratch paths and require `rg` on `PATH`.
5. **compat-sqlite-gates** — compatibility-matrix drift guard, default-feature storage backend tests, OTLP telemetry, keyring auth, and auto-upgrade tests (using isolated feature sub-lanes with disk free-space sampling).
6. **compat-redb-queue (1/12 .. 12/12)** — 12-shard `storage-redb,storage-queue` suite (partitions `1/12` through `12/12`) plus Redb doctests and `storage_concurrency_stress_test` on shard 1.
7. **compat-redb-gates** — dual-feature storage/migration gates (`libra`, `libra-migrate`, `storage_concurrency_stress_test`) and pure/dual Redb keyring auth backend tests (using isolated feature sub-lanes with disk free-space sampling).
8. **ci-gate** — hosted `ubuntu-latest` gate (`if: always()`) requiring all seven job groups (`format`, `clippy`, `windows-clippy`, `compat-offline-core`, `compat-sqlite-gates`, `compat-redb-queue`, `compat-redb-gates`) to report `success`.

OpenCode Session-capture acceptance runs on the operator machine. On macOS, select the reviewed private binary explicitly and run `LIBRA_RUN_LOCAL_AGENTS=1 LIBRA_LOCAL_AGENT_SET=opencode LIBRA_OPENCODE_NATIVE_BINARY=/absolute/path/to/reviewed/opencode cargo test --test agent_ai_suite agent_local_capture_smoke_test::local_capture_smoke_opencode_macos -- --ignored --exact --test-threads=1`. The controlled bridge target requires `--features test-live-agent` and explicit `--ignored`; its Linux content cases are user-later/UNRUN until run with usable trusted bwrap and no skips. Default CI keeps offline parser, cryptographic and sandbox unit tests, plus frame-log-only plugin checks; OpenCode CLI/hook/import Session capture, checkpoint metadata and durable zero-write integration cases require explicit local `--ignored` execution.

Additional workflows: `codeql.yml` (security analysis), `cancel-stale-pr-runs.yml`, `cancel-superseded-main.yml`, and `release.yml` (release pipeline: runs on `v*` tags only, builds with `--features keyring`, uploads through the OIDC credential broker at `https://libra.tools` with no long-term R2 secrets — `compat_release_rclone_env_guard` — then requests the Ed25519-signed stable manifest).

## Test Layers

Libra tests are organised into three layers — `cargo test --all` runs L1 only; L2/L3 are silently skipped when their env vars are unset. See [`docs/development/integration/integration-test-plan.md`](docs/development/integration/integration-test-plan.md) for the canonical guide.

| Layer | Dependencies | Trigger |
|-------|--------------|---------|
| **L1 — Deterministic** | None (tempdir, in-memory stores, mock models) | `cargo test --all` |
| **L2 — Network** | GitHub token for temporary repo creation | `LIBRA_TEST_GITHUB_TOKEN` + `LIBRA_TEST_GITHUB_NAMESPACE` |
| **L3 — Live Services** | Real cloud credentials (`LIBRA_D1_*`, `LIBRA_STORAGE_*`) | Set the relevant env vars and run with `--features test-live-cloud`; the Wave 4 live-AI targets were retired in 0.23.x |

Gate L2 / L3 tests with the small `env_is_present(name) -> bool` helper (see e.g. [`tests/cloud_storage_backup_test.rs:29`](tests/cloud_storage_backup_test.rs)) followed by an early `eprintln!("skipped (...)")` return when a required var is unset — missing vars print "skipped", never fail. Copy `.env.test.example` → `.env.test` and `source` it before running the full suite (the `export` prefix is required).

## Coding Conventions

### Language & Style

- **Rust edition 2024**, 4-space indentation
- **Naming**: `snake_case` for modules/functions, `PascalCase` for types/traits, `SCREAMING_SNAKE_CASE` for constants
- **Imports**: Grouped as Standard → External → Crate per `rustfmt.toml` (`group_imports = "StdExternalCrate"`, `imports_granularity = "Crate"`); avoid wildcard imports except in tests

### Error Handling

- **CLI flows**: Use `anyhow::Result` for flexible error propagation
- **Library code**: Use `thiserror` with domain-specific error enums (e.g., `InitError`, `GitError`)
- **Command handlers**: `execute(args)` is the public async entry; may return early without Result for simple CLI feedback
- **Database operations**: `_with_conn` suffix for transaction-safe variants accepting `ConnectionTrait`
- **Avoid `unwrap()` / `expect()`**: Prefer returning `Result` and propagating errors with `?`, attaching human-readable context via `.context("...")` or `.with_context(|| format!(...))` so end-users see actionable messages instead of panics. `unwrap()`/`expect()` are acceptable only in **unit/integration tests** and where the logic is **obviously infallible** (e.g., compile-time-known constants) with a brief `// INVARIANT:` comment. All other code — including program startup and initialization — must handle errors gracefully and return actionable messages.
- **User-friendly error messages**: All errors surfaced to the user must be human-readable and actionable. Avoid exposing raw internal errors; wrap them with context that explains *what went wrong*, *which resource was affected* (path, ref, object ID), and *how to fix it*.

### Patterns

- **Command structure**: Each command in `src/command/<name>.rs` with an `Args` struct (clap derive) and `async fn execute(args)`
- **Extension traits**: `TreeExt`, `CommitExt`, `BlobExt` add methods to git-internal types
- **Builder pattern**: Used for `AgentBuilder`, with validation in builder methods returning `Result`
- **Guard pattern (RAII)**: `ChangeDirGuard` for safe directory changes in tests
- **Provider pattern**: Each AI provider has `mod.rs` + `client.rs` + `completion.rs`
- **Global hash-kind preflight**: Before dispatching most object-touching subcommands (including Git plumbing commands such as `mktree`, `diff-tree`, `diff-pairs`, `hash-object`, `write-tree`, `commit-tree`, `cat-file`, `rev-list`, and `rev-parse`), `cli.rs` reads `core.objectformat` (defaulting to `"sha1"`, also accepting `"sha256"`) and calls `git_internal::hash::set_hash_kind` so the entire process hashes consistently. New commands that read/write objects must run through this preflight rather than assuming SHA-1 or hard-coding object-ID byte lengths (20 vs 32).

### Documentation

- Module-level `//!` doc comments explaining purpose
- Function-level `///` with `# Arguments`, `# Returns`, `# Example` sections where helpful
- Architecture notes as block comments (`/* ... */`) for complex patterns like `_with_conn`
- Add comments only when control flow is non-obvious (async handling, SQLite migrations)

## Testing Guidelines

- **Integration tests** in `tests/command/` mirror real Git workflows; prefer these for new commands
- **Compatibility-surface tests** in `tests/compat/` guard CLI flag/help wording, declined features, and the production `unwrap()` audit. Register new guards in `tests/compat_suite.rs` and [`tests/compat/README.md`](tests/compat/README.md). Tests that require a standalone binary for CI, script invocation, or process isolation use an explicit `[[test]]` in `Cargo.toml` and a row in `tests/INDEX.md`. See [`docs/development/integration/integration-test-plan.md`](docs/development/integration/integration-test-plan.md).
- **Cross-cutting `--help` EXAMPLES contract**: every visible command in `src/cli.rs::Commands` ships with a `pub const <CMD>_EXAMPLES` constant wired via `#[command(after_help = …)]` (or `after_help = command::<name>::<CMD>_EXAMPLES` on the parent subcommand binding in `cli.rs` for `Subcommand`-style commands). Three compat guards protect this contract: `compat_help_examples_banner` (every `<cmd> --help` renders an EXAMPLES section), `cli::tests::root_after_help_lists_every_visible_command` (every non-hidden command appears in a Command Groups row), and `compat_command_docs_examples_section` (every `docs/commands/<name>.md` page carries an Examples / Common Commands heading). New commands must satisfy all three.
- **Test index**: `tests/INDEX.md` is the authoritative one-line index of every cargo `--test` target (`target | wave | one-line purpose | relevant src`; waves 1 command/compat, 1F feature-gated deterministic, 2 Code UI & local automation, 3 network, 4 live AI, 5 live cloud, 6 perf smoke, 7 local agent capture). Add or update its row when adding or renaming a target; reference cases as `<target>::<test_fn>`
- **Isolation**: Use `tempfile::tempdir()` and `utils::test::ChangeDirGuard` to isolate state
- **Serial execution**: Use keyed lanes — `#[serial(cwd)]`, `#[serial(env)]`, `#[serial(hash_kind)]`, or named external keys such as `cloud_live` / `workspace_failpoints` — for the process-wide resource a test really touches (plain unkeyed `#[serial]` serializes against every other unkeyed test). Every such annotation needs a matching row in `tests/SERIAL_REGISTRY.tsv`; the `compat_serial_registry` guard re-runs `tests/SERIAL_CLASSIFY.sh` and fails on drift. `.config/nextest.toml` is generated from the registry — rerun `sh tests/NEXTEST_GROUPS.sh` after touching it
- **Async tests**: Use `#[tokio::test]` (or `flavor = "multi_thread"` when needed)
- **Fixtures**: Keep small and local in `tests/data/` and `tests/fixtures/` (`tests/compat-ledger/` is the Git-compatibility evidence ledger, one row per migrated upstream scenario, schema-guarded by `compat_ledger_schema` — not a fixture directory); reuse helpers from `tests/command/mod.rs`, `tests/harness/` (local agent-capture harness), and `tests/helpers/`
- **Gating**: Use the `env_is_present(name)` helper pattern (see `tests/cloud_storage_backup_test.rs:29`) plus an early `eprintln!("skipped (set ...)")` return so missing vars print a skip notice and do not fail the test. Match the L1/L2/L3 layering and the matching `test-network` / `test-live-cloud` Cargo features (the `test-live-ai` layer was retired in 0.23.x)
- **Coverage**: Pair new commands/options with at least one end-to-end test plus a focused unit test, and an entry in `COMPATIBILITY.md` if you change the Git surface. New `StableErrorCode` variants must also be added to `docs/error-codes.md` (the `compat_error_codes_doc_sync` test guard fails otherwise).

## Quality Acceptance Criteria (质量验收标准)

A change is considered done only when all three of the following pass locally with no manual fix-ups:

1. **Formatting** — `cargo +nightly fmt --all --check` reports no formatting differences.
2. **Lint** — `cargo clippy --all-targets --all-features -- -D warnings` reports no warnings.
3. **Tests for work outside a task-card plan** — `source .env.test && cargo test --all` passes in full (L1 always runs; L2/L3 print "skipped" rather than fail when their env vars are unset — that is acceptable, an actual failure is not). Plan-driven cards use ER-13/ER-14 nextest below; `GOV-LTR-CO-01` explicitly requires the dual-env full suite, while the recorded in-process deferral remains diagnostic.

These are the local gates for work outside a task-card plan. For plan-driven work, run the actual ER-04 A/B/C gates and ER-13/ER-14 executor below before a PR; formatting and strict Clippy still apply to every pushed card.

### Layered test execution for plan-driven work (ER-13)

When the work is driven by a task-card plan under `docs/development/plan/`, the **test** gate above is layered per [`plan-template.md`](docs/development/plan/plan-template.md) **ER-13**. Formatting and lint are *not* layered — every card that gets pushed still runs both. The named `plan-20261015.md` and pending qualification work use template v2.16 code-only delivery: local Claude review and `cargo build --release` still apply, with no version bump, tag, Release, or Docker tag D. Subsequent cards may consume v2.16 only after GOV-LTR-CO-01 has applicable main D success; GOV itself runs under the user’s direct 2026-10-31 instruction.

- **Task-card execution phase** — run the ER-04 A-group focused commands for the surfaces the card actually touched, plus its own `Verification` cases. A full `source .env.test && source .env.live-test && cargo nextest run --all --no-fail-fast --retries 2` is required when the card hits an ER-13 trigger: `T-1` cross-cutting surfaces (`sql/**`, `src/cli.rs` command registration or global flags, stable error codes and `docs/error-codes.md`, shared single-source-of-truth helpers, `build.rs`, non-version `Cargo.toml` lines, `rustfmt.toml`, `.github/workflows/**`, `install.sh` / `install.ps1`), `T-2` release / aggregation cards (including a named code-only integration point), `T-3` removals or renames of public surfaces, `T-4` shared test infrastructure (`tests/harness/`, `tests/helpers/`, `tests/command/mod.rs`), `T-5` an explicit request to run the full suite, `T-6` focused failures that cannot be attributed. `cargo test --all` is diagnostic only for plan-driven full-suite acceptance.
- **Closeout phase (after every task card is done)** — formatting, strict Clippy and the dual-environment nextest full suite above are **mandatory**, and every bug they expose must be fixed: forward-fix already-pushed commits, then **re-run the full suite to green**. A failure judged pre-existing needs reproduction evidence on the plan's baseline commit plus a `FIX-*` / `DEFER-*` entry — "it was already red" is not an accepted disposition.

`.github/workflows/base.yml` currently runs on pull requests and pushes to `main` / `release/**`; actual event, ref, path filters and job conditions determine the remote D gate. Remote CI does not replace local ER-13 acceptance or the plan's final full-suite closeout.

Changes made outside a plan (one-off fixes, ad-hoc work) still run all three gates before being reported complete.

## Commit & PR Conventions

### Commit Messages

Use typed summaries with optional scope:
```
feat(status): support porcelain v2 (#82)
fix(push): record tracking reflog (#81)
refactor(ai): extract completion trait
test(merge): add three-way merge coverage
docs(readme): update provider table
```

### PR Requirements

- All CI checks pass (format, clippy zero-warnings, tests)
- State intent, linked issues, and tests run
- Include repro steps or sample CLI output for user-visible changes
- Keep changes small and cohesive
- Update README/CLI docs when adding flags or altering behavior
- Version bumps must update all three version faces together — `Cargo.toml`, `install.sh` `DEFAULT_VERSION`, `install.ps1` `$DefaultVersion` — or `compat_version_surface_sync` fails; never hand-edit `Cargo.lock`. Releases are cut by pushing a `v<version>` tag (`release.yml`)
- Commit with `libra commit -s` (DCO `Signed-off-by` trailer). New repositories leave `vault.signing` unset (unsigned by default, matching Git; enable opt-in signing via `commit.gpgSign`, `vault.signing`, or `-S`); `libra commit` accepts `-S[<keyid>]` / `--gpg-sign[=<keyid>]` to force signing (delegating to `gpg.program` for OpenPGP or `gpg.ssh.program` when `gpg.format=ssh`, and falling back to the repository's vault-generated/imported OpenPGP keys when unset — selecting by full fingerprint or 16-hex long key id and failing closed with `LBR-AUTH-001` on unknown keyid or missing SSH key/`ssh-agent`; the last explicit `-S` / `--no-gpg-sign` flag wins). Verify signatures directly with `libra verify-commit [--raw] [-v] <COMMIT>...` or inspect them via `libra log --show-signature` / `libra show --show-signature` (also honors `log.showSignature`).

## Database Schema

SQLite database at `.libra/libra.db` — inspect the concrete table set in the bootstrap SQL below (Git core, AI threads/scheduling, and AI runtime-contract groups).

Bootstrap files: `sql/sqlite_20260309_init.sql` (core + AI baseline) and `sql/sqlite_20260415_ai_runtime_contract.sql` (runtime-contract extension).

**Versioned migrations** live under `sql/migrations/` and are applied by `internal::db::migration::MigrationRunner`. Filenames follow `YYYYMMDDNN_<snake_case_name>.sql` (forward) with optional matching `*_down.sql` (rollback). Forward DDL should be idempotent (`CREATE TABLE IF NOT EXISTS …`); RENAME-based rebuilds are the exception — the runner's claim-first transaction guarantees single application. See `sql/migrations/README.md`.

## Environment Variables

### AI Providers
The internal LLM provider stack was removed with the Code runtime in 0.23.x, so no provider `*_API_KEY` / `*_BASE_URL` variable is read anymore; `libra review` / `libra investigate` drive external agent CLIs instead. The only remaining readers are secret-**redaction** patterns in `src/internal/ai/hardening.rs` / `src/internal/ai/observed_agents/redaction.rs`, which recognize names such as `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` / `MOONSHOT_API_KEY` only to scrub them from captured agent data.

### Cloud Storage (S3/R2)
`LIBRA_STORAGE_TYPE`, `LIBRA_STORAGE_BUCKET`, `LIBRA_STORAGE_ENDPOINT`, `LIBRA_STORAGE_REGION`, `LIBRA_STORAGE_ACCESS_KEY`, `LIBRA_STORAGE_SECRET_KEY`, `LIBRA_STORAGE_THRESHOLD`, `LIBRA_STORAGE_CACHE_SIZE`, `LIBRA_STORAGE_ALLOW_HTTP` (set to `"true"` to permit non-TLS HTTP endpoints, useful for local/dev S3-compatible stores). Inspect the resolved tier/threshold/cache-budget with `libra cache info` (`--json`)

### Cloud Backup (D1/R2)
`LIBRA_D1_ACCOUNT_ID`, `LIBRA_D1_API_TOKEN`, `LIBRA_D1_DATABASE_ID`; `LIBRA_D1_API_BASE_URL` overrides the Cloudflare D1 API base URL for cloud `clone`

### Build & Runtime
- `LIBRA_LOG`, `RUST_LOG` — `tracing-subscriber` env filter
- `LIBRA_LOG_FILE` — tracing sink path (append-mode by default; time-rolled when `LIBRA_LOG_ROTATION` is set)
- `LIBRA_LOG_ROTATION` — rolling strategy for `LIBRA_LOG_FILE`: `never` (default) / `minutely` / `hourly` / `daily` (`tracing-appender`, time-split only — no old-file pruning); inspect via `libra logfile info`
- `LIBRA_SYNC_DATA` — set to `1`/`true`/`yes`/`on` to fsync local object writes for power-loss durability (same as the global `--sync-data` flag)
- `LIBRA_READ_POLICY` — tiered-storage object read source: `auto` (default, local-first then remote) / `offline` / `local` (local-only) / `remote` (refresh from durable tier). An unrecognized value is a hard error (a typo must not silently re-enable remote reads). The global `--offline` flag overrides this to local-only. No-op for local-only repos
- `LIBRA_MAX_CONNECTIONS` — max concurrent remote connections/requests (positive integer; default 16), bounding remote fan-out (e.g. `exist_batch`) on large repos/CI. The global `--max-connections` flag overrides it; an invalid value is a hard error. No-op for local-only operations
- `LIBRA_FETCH_CONNECT_TIMEOUT_MS`, `LIBRA_FETCH_IDLE_TIMEOUT_MS`, `LIBRA_FETCH_FIRST_BYTE_TIMEOUT_MS` — remote fetch timeouts in milliseconds; take precedence over the `fetch.<remote>.<key>` / `fetch.<key>` config values (`connectTimeout` / `idleTimeout` / `firstByteTimeout`, whole seconds); an unparseable or `0` value falls through to the next source; the first-byte timeout applies to the `git://` transport only
- `LIBRA_PAGER` — paging policy (`always` / `never`, else `auto`); pager command resolves Git precedence `GIT_PAGER` > `core.pager` > `PAGER` > default `less` (injecting `LESS=FRX` and `LV=-c` when unset, and bypassing the pager when resolved to `""` or `"cat"`)
- `LIBRA_NO_HIDE_PASSWORD` — show password prompts in plain text (debugging)
- `LIBRA_HOME` — per-user Libra state directory (installer default `~/.libra`; any non-empty value is accepted, but use an absolute path — the upgrade install-directory lock rejects relative paths; holds `upgrade/settings.json` and upgrade state)
- `LIBRA_CONFIG_GLOBAL_DB` / `LIBRA_CONFIG_SYSTEM_DB` — override the global (`~/.libra/config.db`) / system (`/etc/libra/config.db`) config SQLite path (`LIBRA_CONFIG_GLOBAL_DB` also redirects upgrade state for test isolation)
- `LIBRA_COMMITTER_NAME` / `LIBRA_COMMITTER_EMAIL` — committer identity overrides (consulted after `GIT_COMMITTER_NAME` / `GIT_AUTHOR_NAME` and `GIT_COMMITTER_EMAIL` / `GIT_AUTHOR_EMAIL` / `EMAIL`)
- `LIBRA_SSH_COMMAND` — ssh binary used for the SSH transport (default `ssh`); `LIBRA_SSH_STRICT_HOST_KEY_CHECKING` (or `ssh.strictHostKeyChecking`) accepts `ask` / `yes` / `accept-new` / `no`. `ask` omits that SSH option so `~/.ssh/config` governs the host-key policy. Libra always passes `BatchMode=yes`, including with terminal stdin: load or unlock encrypted keys in `ssh-agent`, and verify host fingerprints through a trusted channel before updating `known_hosts` or accepting a separate interactive SSH connection. A changed-key warning remains distinct and requires verification before replacing an existing entry. SSH stderr is captured with bounded retention; see `docs/commands/config.md`.
- `LIBRA_NO_HOOKS` — set to `1`/`true`/`yes`/`on` to skip repository hooks (resolved in sandboxed `core.hooksPath` -> `.libra/hooks` -> `.git/hooks` precedence; empty `core.hooksPath` disables hooks); hook processes receive `LIBRA_HOOK_NAME`, `LIBRA_DIR`, `LIBRA_COMMON_DIR`, `LIBRA_HOOK_SOURCE`, `LIBRA_WORK_TREE`, `GIT_DIR`, `GIT_WORK_TREE`, and `GIT_EDITOR` (`CSR2-09`, `docs/commands/repository-hooks.md`)
- `LIBRA_CODE_LEASE_DURATION_MS`, `LIBRA_CODE_SESSION_WRITE_RATE_LIMIT` / `LIBRA_CODE_SESSION_WRITE_RATE_WINDOW_SECS` — removed with `libra code` in 0.23.0 (historical; ignored)
- `LIBRA_SANDBOX_ENFORCEMENT`, `LIBRA_SANDBOX_NETWORK_DISABLED`, `LIBRA_LINUX_SANDBOX_EXE`, `LIBRA_USE_LINUX_SANDBOX_BWRAP`, `LIBRA_BWRAP_BINARY` (absolute path override for `bwrap`), `LIBRA_SECCOMP_POLICY` (path to a precompiled seccomp BPF policy; unset → `~/.libra/seccomp.bpf`, auto-compiled from the bundled template on Linux when missing; an empty value disables seccomp — `docs/sandbox-seccomp.md`) — sandbox toggles (`docs/development/commands/sandbox.md`, `docs/development/tracing/sandbox.md`)
- `LIBRA_ERROR_JSON`, `LIBRA_FINE_EXIT_CODES` — stable-error-code surface toggles
- `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` / `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_SDK_DISABLED` — OTLP telemetry gate (only with `--features otlp`; no default endpoint — unset means nothing is exported)
- `LIBRA_TRACE` / `GIT_TRACE` — Git-compatible invocation tracing (`LIBRA_TRACE` takes precedence over `GIT_TRACE`; `0`/`false`, `1`/`true`, `2`, absolute path with `O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC` `0o600` file sink, or Unix fd): emits shell-quoted `trace: built-in:` (with secret/URL/query-param redaction), `trace: run_command:` / `trace: exec:`, inherits across child processes, and covers parallel `fetch` task tracing (`GIC-06`)
- `GIT_TRACE2_EVENT` / `GIT_TRACE2_PERF` — absolute paths for Git-compatible trace2 output (`GIT_TRACE2_EVENT` JSONL: `version`, `start`, `cmd_name`, `exit`, `child_start`/`child_exit` including parallel checkout `["git", "checkout--worker"]` events (`CSR2-07`/`08`) and promisor lazy fetches (`GAW-08`); `GIT_TRACE2_PERF` perf-format telemetry including `clean` `directories-visited` (`GAW-06`), `trace2::start_promisor_fetch` (`GAW-08`), and `promisor`/`fetch_count` counters in `lazy_fetch_objects` (`CFP-17`)); zero I/O when unset/empty/`0`/`false`/non-absolute, and unwritable targets are silently ignored without affecting command results (`CS-24`)
- `GIT_TRACE_PACKET` / `GIT_TRACE_PACKFILE` — wire packet trace (`clone> have`/`want`) and raw received packfile tee sink for `clone`/`fetch` (`CFP-01`)
- `GIT_ATTR_SOURCE` / `GIT_NO_LAZY_FETCH` / `GIT_REFLOG_ACTION` — Git-compatible environment overrides for global attribute tree-ish (`--attr-source` takes precedence; `GIC-09`), promisor lazy-fetch suppression (`--no-lazy-fetch`; `GIC-07`), and reflog action prefix across SQLite & Redb reflog writers (`LSD-27`)
- `LIBRA_NO_AUTO_MAINTENANCE=1` — disables post-commit automatic maintenance (`libra maintenance run --auto`) after successful non-preview commits (`ADR-CS-03` / `CS-25b`); automatically suppressed under `cargo-nextest` via `NEXTEST_RUN_ID` and injected by default by the shared command test harness (`tests/command/mod.rs::base_libra_command`, documented in `.env.test.example`)
- `GIT_DEFAULT_REF_FORMAT` — default reference storage/branch format for `libra init` when `--ref-format` is omitted (`files`, `reftable`, `strict`, `filesystem`; cleared by empty `--ref-format=`, matching Git; `R261209-01` / `#550`). Repo config also enforces `promisor.quiet=true|false` (lazy promisor fetch progress) and `uploadpack.allowfilter` / `uploadpackfilter.*` (`allow`, `<type>.allow`, `tree.maxDepth`) on `upload-pack` and local `LocalClient` filtered `clone`/`fetch` (`R261209-02` / `#686`)
- `COMPLETE=<shell>` — opt-in dynamic shell completion callback protocol (`clap_complete` `unstable-dynamic`, `plan-20260923` `CP-07..19`), intercepted in `src/main.rs` before side-effectful startup; strictly read-only SQLite + pure-Redb queries across `src/internal/completion/{context.rs,registry.rs,providers/*.rs}` (235 dynamic registrations, 100 ms provider / 250 ms process deadlines, 500-candidate cap, 2,773-row reconciled `docs/development/plan/plan-20260923-coverage.tsv` guarded by `completions_coverage_ledger_reconciled`)
- `GIT_NO_REPLACE_OBJECTS` / `GIT_REPLACE_REF_BASE` — bypass `refs/replace/*` object substitution (equivalent to global `--no-replace-objects`) or override the replace-ref namespace globally across `replace`, `load_object`, `log`, `show`, `cat-file`, `rev-parse`, `for-each-ref`, and `update-ref` (default `refs/replace/`; `CSN-03` / `LSD-15`)

The following are baked-in constants (no env-var override) — listed
here so contributors do not waste time trying to set them at runtime:

- `LIBRA_ISSUES_URL` (`src/utils/error.rs:59`) — canonical GitHub
  issues URL appended to internal-invariant error hints.

### Tests
- `LIBRA_TEST_GITHUB_TOKEN`, `LIBRA_TEST_GITHUB_NAMESPACE` — L2 GitHub gate (creates/deletes a temporary `libra-test-*` repo); the `clone_test` GitHub scenarios additionally require `LIBRA_TEST_GITHUB_LIVE=1`
- Live S3/R2 storage tests (`cloud_storage_backup_test`) reuse the `LIBRA_STORAGE_*` / `LIBRA_D1_*` variables above and require `--features test-live-cloud` (`storage_r2_test` is L1 in-memory and needs no env vars); no separate `LIBRA_TEST_S3_*` variables are read by the suite (the names in `.env.test.example` are legacy)
- `LIBRA_TEST_MEGA_SERVER` — LFS protocol live-server gate; `MEGA_FASTCDC_READY_FILE` — connection file for the ignored `mega_fastcdc_http_interop` test (`--features fastcdc`); `LIBRA_BACKEND_CHECKOUT` — sibling `libra-backend` checkout for `upgrade_publish_contract_test` (default `../libra-backend`)
- `LIBRA_TEST_MEGA2_SERVER` and `LIBRA_TEST_MEGA2_WRITE_ROOT` (both required) plus `LIBRA_TEST_MEGA2_TOKEN_FILE` (optional) — env-gated `mega2 browser` live gates against a real Mega2 storage-only instance (`command_test` cases `mega2_browser_noninteractive_test::live_gate_*`); unset prints `skipped (...)`
- `LIBRA_RUN_CAPTURE_TESTS=1` — local-only capture-queue tests (`capture_spool_*`, plan-20261116 CQ-05/CQ-06); GitHub Actions never sets it, so they print `skipped` there (the `agent_opencode_bridge_test` case is instead an ignored manual gate: `--features test-live-agent --run-ignored all`). `LIBRA_TEST=1` plus `LIBRA_TEST_CAPTURE_SPOOL_NO_CONSUMER=1` (debug builds only) makes a realtime hook queue without starting its detached consumer, so a test runs `libra __capture-spool-drain` itself
- `LIBRA_RUN_LIVE_AGENT_GATE=1` — `test-live-agent` gate (`agent_live_gate_test`; real local `claude` / `codex` / `opencode` stores); `LIBRA_RUN_LOCAL_AGENTS=1` — Wave 7 `agent_local_capture_smoke_test` (drives real local agent sessions; tuned by `LIBRA_LOCAL_AGENT_SET`)
- `LIBRA_TEST_HOME` — test-only home-directory override; `LIBRA_TEST_LOG=1` (or `RUST_LOG`) — opt-in tracing output from the shared test helpers in `src/utils/test.rs` (quiet by default); `LIBRA_TEST_OBJECT_INDEX_REPLAY_STATS_PATH` — debug-only `add` object-index batch-replay statistics hook (`GII-16` AC3 / `GIC-03`, writes `enqueued=<n> replay_tx=<m>`); `LIBRA_TEST=1` — test sentinel read by the binary (pager, maintenance lock & `LIBRA_TEST_MAINTENANCE_{PAUSE_FILE,LOCK_WAIT_MS,LOCK_WAIT_MARK,FORCE_FAIL,SPAWN_PROGRAM}` hooks, operation wrapper, `am` failpoints, debug-only `stash` / `status` seams, `pull` config-read failpoint `LIBRA_TEST_PULL_FAIL_CONFIG_READ`, `tag` failpoints, `test-upgrade` trust-root injection, commit editor nested-reentry wait bound `LIBRA_TEST_COMMIT_NESTED_WAIT_MS` and internal rendezvous/failpoint hooks `LIBRA_TEST_COMMIT_REENTRY_PAUSE_{BEFORE_CLAIM,AFTER_CLAIM,BEFORE_REVOKE}_{READY,GO}_PATH`, `LIBRA_TEST_COMMIT_NESTED_FAIL_TERMINATE`, `LIBRA_TEST_COMMIT_OUTER_FINALIZE_PAUSE_{READY,GO}_PATH`, and `LIBRA_TEST_NOTES_REWRITE_{PRE_PHASE2,POST_BASELINE}_{READY,GO}_PATH`)

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.
