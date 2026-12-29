# Wave 0/1 Foundation Evidence & SQR-91 Storage-Hint Audit Tracker

> **Purpose and merge rule.** This document is the structured Wave 0/1 evidence and
> tracker record for the SQLite-retirement plan
> (`docs/development/plan/plan-20261227-sqlite-retirement.md`). This tracker records
> the integrated Wave 0/1 branch state in `/Volumes/Data/sqr-work/integration`; plan
> status tables in `plan-20261227-sqlite-retirement.md` are merged centrally after
> full nextest & CI acceptance.
>
> - **Integrated branch and version:** `feat/sqr-wave-1-foundation` in `/Volumes/Data/sqr-work/integration` (version `0.30.812`, pending post-review release bump)
> - **Protected read-only paths never touched:** `/Volumes/Data/libra`, `/Volumes/Data/sqr-work/ro-test-repo`
> - **Evidence honesty rule:** Local sandbox/integration verification is reported separately from formal plan-card release closure (`SQR-92`, CI, signed tags, and full `SQR-91` command-doc wave). Nothing below claims a tag, release, signed rollout, or SQLite removal that has not actually happened.

---

## Wave 0/1 Execution and Release-Control Summary

This section is the consolidated **`SQR-92`** isolated-execution and release-control
summary for Wave 0/1, cross-referencing `SQR-470`, `SQR-471`, `SQR-472`, `SQR-01`,
`SQR-02`, `SQR-75`, `SQR-04`, `SQR-29`, `SQR-67`, and `SQR-443` (plus `SQR-481`,
`SQR-106`, and `SQR-180`, which `SQR-92` itself depends on).

### 1. SQR-92 card role vs Wave 1 sandbox scope

In the plan, `SQR-92` (`汇总首个隔离执行与受控发布版本`, release type, plan lines
8954–9024) is the **sole integration/release point of REL-01** (`family release
point of REL-01`, rollback `immutable-release`). Its binding contract is:

- **Inputs it consumes:**
  - Independent local commits of `SQR-470` (GC-14 test identity / workflow isolation),
    `SQR-471` (single-use release permits / per-action authorization), and `SQR-472`
    (candidate source vs approved source qualification).
  - Valid snapshots of `SQR-106` (independent release-control failure takeover and
    write-permission verification) and `SQR-180` (tag receipt vs run-trigger pending-state
    verification), whose C/D are carried by `SQR-92`.
  - The **unique, currently valid frozen-combination audit snapshot** from `SQR-481`
    (independent read-only audit of the exact three local commits `SQR-470`+`SQR-471`+`SQR-472`
    by a non-release operator in an isolated environment). Expired, altered, or
    non-matching `SQR-481` receipts must be rejected.
  - First-release independent trust roster: signed, frozen snapshot of the `SQR-01`
    generation-by-generation roster delivered by `DEP-SQR-04` from external originals
    (old-version upgrade trust lifetime, generation-by-generation upgrade protocol
    capability, and installation error notices), without waiting for the full
    inventory card to close.
- **Three isolation feature configurations** (exact `sqr92_` plan verification filters):

  | Configuration | Feature set (`--no-default-features` + `--features`) | Guard command (plan card) |
  |---|---|---|
  | Dual engine + queue | `storage-sqlite,storage-redb,storage-queue` | `cargo nextest run --no-tests=fail -p libra --no-default-features --features storage-sqlite,storage-redb,storage-queue --test compat_suite sqr92_` |
  | Pure Redb + queue | `storage-redb,storage-queue` | `cargo nextest run --no-tests=fail -p libra --no-default-features --features storage-redb,storage-queue --test compat_suite sqr92_` |
  | Pure SQLite | `storage-sqlite` | `cargo nextest run --no-tests=fail -p libra --no-default-features --features storage-sqlite --test compat_suite sqr92_` |

- **Two-stage isolation summary (`两次隔离汇总`).** PR and `main` verify their own
  workflows only. Post-tag stages belong to D and are ordered by `release.yml`
  `needs`: (1) isolated build + isolated signing + pre-upload verification, and
  (2) `build-and-upload` trusted upload plus channel-by-channel publication and
  post-publish D verification. Summaries are collected by a trusted observer even
  when upstream jobs fail or cancel; an unavailable terminal state blocks release.
  Permits are checked per step (PR, main, signing, shared scripts, stable/beta
  channels) and unapproved incompatible changes may not ride along.
- **Release boundary (`immutable-release` forward-only).** C is actual release and
  D is completion/cold-install receipt on the same tree containing the three final
  child commits (with forced dual-environment full suite under ER-04 C). On
  failure, freeze exit paths, keep verified supported versions locked, and ship a
  higher fix release in the same compatibility window — never reuse permits, tags,
  or overwrite published history.

**Wave 1 status (honest separation):** Wave 1 delivers the *foundational scripts,
helpers, unit/pytest/integration tests, and evidence registries* inside isolated
local sandboxes. It does **not** push tags, trigger `release.yml`, sign release
artifacts, publish to stable/beta manifests, or close `SQR-92`'s formal release
acceptance (or `SQR-481`'s formal independent audit sign-off). Formal `SQR-92` release state: **PENDING / NO-GO**.
`docs/development/internal/storage-isolation-release.md` (plan write set for
`SQR-92`) is not in the Wave 1 `pi-5` write set and remains to be authored by the
central integrator when `SQR-92` C/D actually runs.

### 2. Wave 0 baseline and isolated environment facts

- **Wave 0 / `SQR-01` static baseline already recorded** in
  `/Volumes/Data/sqr-work/handoffs/w1-sqr01.md` (audited checkout commit
  `a783f7912a29d550b9771e6b06d9b8e97825a11f`, version `0.30.812`, read-only):
  - Root `libra` `default = ["storage-sqlite", "gui"]`; `libra-core`, `libra-ai`,
    `libra-cloud`, `libra-protocol`, `libra-gui`, `libra-migrate` all default to
    `["storage-sqlite"]`; `libra-model` has no backend features.
  - Even under `--no-default-features --features storage-redb,storage-queue`,
    `libsqlite3-sys v0.30.1` is still linked because `sea-orm` (`sqlx-sqlite`) and
    `libvault` (`storage_sqlite`) are non-optional dependencies. Therefore
    **absence of `storage-sqlite` does not mean a binary has zero SQLite linkage**;
    "pure SQLite online backend disabled" is a feature/routing statement, not proof
    that `vault.db` or SQLite dynamic libraries disappear.
  - `REDB_RUNTIME_UNLOCKED = true`; at baseline, `compiled_default()` returned
    `Redb` whenever `storage-redb` was compiled (`crates/libra-core/src/storage/backend.rs`).
    In the integrated Wave 1 tree (`SQR-29`), `compiled_default()` and
    `compiled_release_channel()` respect `stable-channel` and `redb-default` across all
    seven valid recipes (`stable` + dual-engine without `redb-default` defaults to
    `Sqlite`; `redb-default` or `beta` defaults to `Redb`; pure `storage-redb` always
    defaults to `Redb`).
  - Release matrix builds `--bin libra` only (`stable` = `storage-sqlite,gui,keyring`,
    `beta` = `storage-sqlite,storage-redb,storage-queue,gui,keyring`), 4 targets
    (`linux/amd64`, `linux/arm64`, `darwin/arm64`, `windows/amd64`); Intel macOS
    (`darwin/arm64` → prebuilt binary; `darwin/amd64` → Intel macOS uses source builds).
  - Storage-role gaps baseline: 7 `agent_mcp_*` tables and non-canonical reference
    tables omitted from current R migration (`agent_mcp_link` `sqlite_sequence`
    not in `McpStoreSnapshot`), W (`WorktreeConfig`) explicitly rejected by
    `libra-migrate` (`validate_any_migration_role` / `validate_forward_migration_role`),
    and D role `memory_episode_fts` (SQLite FTS5) has no Redb equivalent
    (`LBR-MEMORY-004`). Baseline `SQR-01` census recorded **981** `storage-sqlite` `cfg`
    lines across **97** test files (19 file-level, 4 module-level, 76 additional
    item/import-level); the integrated Wave 1 ledger records **45** Cargo targets,
    **101** `storage-sqlite`-referencing file rows (including 4 `runtime-cfg` files),
    **146** total rows, and **13,676** concrete baseline tests (`libra.storage-coverage-baseline.json`, v2 schema; including **516** macro-expanded cases, `0` `$` placeholders; reconciled after rebasing onto `880bcf9` — PR `#1475` removed 12 retired UI tests and `main` added `clone_and_checkout_many_files_under_low_nofile_limit`) in
    `tests/storage_coverage_baseline.json`.
- **GC-14 sandbox isolation used in Wave 1** (per agent `X`):
  - Private `HOME=/Volumes/Data/sqr-work/homes/<agent>` and
    `TMPDIR=/Volumes/Data/sqr-work/tmp/<agent>` (never host `$HOME`).
  - Isolated `XDG_CONFIG_HOME`, `XDG_CACHE_HOME`, and explicit
    `LIBRA_CONFIG_GLOBAL_DB` / `LIBRA_CONFIG_SYSTEM_DB` paths under the agent home
    (outside repository `cwd` so test repositories never discover host or parent
    configs).
  - Per-agent isolated `CARGO_TARGET_DIR=/Volumes/Data/sqr-work/targets/<agent>`
    (or sandbox-local target) to avoid cross-sandbox build-tree contention.
  - `/Volumes/Data/sqr-work/ro-test-repo` plus its SHA-256 manifest
    `ro-test-repo-manifest.sha256` is read-only; writes or identity drift are
    preflight failures.
  - Historical seed commit frozen by `SQR-75`: `25732c703164fd4d652b613613c15502bcea69a7`
    (`--no-default-features --features storage-sqlite`), run only with isolated HOME,
    config, and designated test root; never placed on `PATH` for daily VCS use.

### 3. Wave 0/1 card-to-deliverable registry

| Card | Axis / responsibility | Wave 1 owner (brief) | Wave 1 sandbox deliverables | Wave 1 verification surface | Status at tracker authoring |
|---|---|---|---|---|---|
| `SQR-01` (Wave 0 baseline) | Freeze backend capabilities, historical data roles, static entry points, trust/source-install rosters (`no-release`) | Wave 0 SQR-01 worker (handoff `w1-sqr01.md`); formal card still needs external trust originals | `w1-sqr01.md` static inventory (read-only) | `cargo metadata --locked --no-deps --format-version 1`, `cargo tree --locked --offline --no-default-features --features storage-redb,storage-queue -e normal -i libsqlite3-sys` | Static baseline recorded; formal card AC (incl. independently signed trust roster & SQR-481 dep) remains `pending` |
| `SQR-470` | GC-14 test identity & subprocess/HOME isolation; workflow isolation (`windows-regression-test` + `build-candidates` / trusted `build-and-upload` split, 14 expanded release jobs), `sqr92_empty_cwd`, `sqr92_no_checkout`, `sqr92_reject_public_home` | Batch-integrated (`codex-2` / `pi-2` / `pi-3` / coordinator) | `tests/helpers/gc14.rs` (`Gc14IdentityGuard` + `atexit`), `tests/gc14_preflight.py`, `tests/gc14_launcher_audit.py`, `tests/test_gc14_preflight.py`, `tests/test_gc14_launcher_audit.py`, `.github/workflows/release.yml`, `tests/harness/release-runbook.sh`, `tests/compat/sqr92_isolation.rs`, `tests/sqr470_identity_isolation_test.rs`, 28+ isolated direct-launcher Rust test suites | `cargo test --test sqr470_identity_isolation_test`, `cargo test --test compat_suite -- sqr92_` (3 configs), `python3 -B tests/gc14_preflight.py --audit-launchers` (0 findings), `python3 -B tests/gc14_preflight.py --workflow-cases --isolation`, `pytest` (`test_gc14_preflight.py` + `test_gc14_launcher_audit.py`) | Integrated & locally verified in `feat/sqr-wave-1-foundation` (CI workflow runs pending) |
| `SQR-471` | Limit each release action to consuming one authorization exactly once (strict `scope`/`channel`, POSIX dir `fsync`, `--expect-head`) | `pi-1` / `pi-2` | `tests/gc14_release_permits.py` (`issue`, `consume`, `verify`, `status`; `fcntl.flock` + atomic `os.replace`), `tests/test_gc14_release_permits.py` | `/Volumes/Data/sqr-work/venv/bin/pytest -v tests/test_gc14_release_permits.py` (`scope`/`channel` mismatch, replay, stale `--expect-head`, `fsync` fail-closed) | Integrated & pytest-verified (40 passed; formal release-controller wiring pending `SQR-92`) |
| `SQR-472` | Distinguish public source candidates from installable approved source; approved-source verifier contract (commit, roster, `Cargo.lock` digest, expiry, pause) | `pi-1` / `pi-4` / `pi-5` | `tests/check_sqr472_source.py` + `tests/test_approved_source_distinction.py` + `tests/test_sqr472_source.py`; README & installation docs updated with verified-source path-bound commands, `SOURCE_VERIFY`, and pause/revocation/help paths | `/Volumes/Data/sqr-work/venv/bin/pytest -v tests/test_approved_source_distinction.py tests/test_sqr472_source.py tests/test_sqr91_doc_hints.py`; `python3 tests/test_sqr472_source.py --all` | Integrated & verified locally (signed external `SOURCE_VERIFY` binary roster owed by `DEP-SQR-04`) |
| `SQR-02` | Backend-accounted test ledger, crate-level `redb-only` classification, macro-expanded coverage & `cfg_attr` accuracy | `pi-2` / `pi-5` | `tests/backend-test-ledger.tsv`, `tests/storage_coverage_baseline.json`, `tests/check_backend_test_accountability.py`, `tests/check_storage_coverage.py`, `tests/test_backend_test_accountability.py`, `docs/development/testing/backend-test-inventory.md` | `python3 -B tests/check_backend_test_accountability.py --strict --summary`, `python3 -B tests/check_storage_coverage.py --baseline tests/storage_coverage_baseline.json --strict --adapter-baseline --nextest-manifest sqlite=... --nextest-manifest redb=... --nextest-manifest dual=... --summary`, `pytest -v tests/test_backend_test_accountability.py` | Integrated & verified (`45` targets / `101` file rows / `146` ledger rows / `13,676` v2 baseline tests [`12,707` ungated, `902` `sqlite-only`, `57` `redb-only`, `10` `dual-only`, `0` `$` placeholders; post-`880bcf9` delta: `-12` retired UI tests, `+1` `clone_and_checkout_many_files_under_low_nofile_limit`] / `2,105` adapter predicates checked [`773` pure storage tests, `0` errors]; historical pre-rebase 3-lane live `nextest` manifests PASS [`sqlite=15,525`, `redb=14,698`, `dual=15,610`]) |
| `SQR-75` | Reproducible synthetic legacy SQLite fixtures across R, A, G, S, W with ownership-marker `--clean` guard and `SQR-29` invalid feature gate | `pi-3` / `pi-1` | `tests/generate_legacy_sqlite_fixtures.py`, `tests/test_generate_legacy_sqlite_fixtures.py`, `tests/check_sqr29_invalid.py` (`--missing-redb`) | `pytest -v tests/test_generate_legacy_sqlite_fixtures.py`; `python3 tests/check_sqr29_invalid.py --missing-redb` | Integrated & verified (`134 passed` incl. strict sidecar refusal, O_NOFOLLOW/inode re-check, case-insensitive manifest collision guard, bidirectional file/directory prefix conflict guard, pre-publish re-validation & truthful partial-cleanup abort guidance incl. `unlink()` failures; frozen-source `25732c7` seed replay stays external/isolated) |
| `SQR-04` | Re-runnable concurrency and capacity baseline (`P1`, `P3` queue/reopen, frozen memory-query comparison, GC-14 allowlist, bounded workers) | `pi-4` / `codex-1` | `benchmark/sqr04_storage_benchmark.py`, `tests/sqr04_concurrency_baseline_test.rs`, `tests/command/sqr04_baseline_test.rs`, `tests/fixtures/sqr04_workload.json`, `tests/test_sqr04_benchmark.py` | `cargo test --test sqr04_concurrency_baseline_test` (default & pure-Redb), `cargo nextest run ... --test command_test sqr04_`, `pytest -v tests/test_sqr04_benchmark.py` | Integrated & verified (`sqr04_concurrency_baseline_test`, `sqr04_frozen_identity_fails_closed` non-ignored negative test, current-smoke in SQLite & Redb, and `test_sqr04_benchmark.py` `57 passed`; frozen-artifact historical sampling receipts run externally with supplied binaries) |
| `SQR-29` | Channel vs default-engine build truth table (`stable-channel`, `redb-default`), 2-line `--version` output accuracy across all 7 valid recipes | `codex-1` / `codex-2` / `pi-3` | `Cargo.toml` & `crates/libra-core/Cargo.toml` feature flags, `backend.rs` `*_for_caps` helpers + 7-recipe tests, `compile_error!` on `redb-default` without `storage-redb`, `src/cli.rs` `LONG_VERSION`, `tests/sqr29_channel_truth_table_test.rs`, `tests/command/sqr29_channel_test.rs`, `tests/command/{cli_error_test,rev_parse_test,clone_test}.rs` | 7-recipe `command_test` matrix + `cargo test --test sqr29_channel_truth_table_test` + `tests/check_sqr29_invalid.py --missing-redb` | Integrated & verified across all 7 recipes in Batch C |
| `SQR-67` | Repository file format v2 barrier (`META_SCHEMA` role/version pair, read-only classification, tombstone priority, 32-case role matrix) | `codex-1` / `codex-2` | `crates/libra-core/src/storage/meta.rs` / `schema.rs` / `role.rs`, `crates/libra-migrate/src/storage/migrate.rs` (`WorktreeConfig` rejection), `tests/fixtures/sqr67_roles.json`, `tests/sqr67_repo_v2_barrier_test.rs` | `cargo test -p libra-core --lib sqr67_` (redb & dual+bridge), `cargo test --test sqr67_repo_v2_barrier_test`, `cargo test -p libra-migrate --lib validate_` | Integrated & verified (`sqr67_` 2/2, `migrate` 1/1) |
| `SQR-443` | Reject Redb reflog IDs > `i64::MAX` (`next_reflog_id`, 4 writers, atomic rollback, 2-thread race, frozen reader & CLI exhaustion) | `codex-1` / `codex-2` | `crates/libra-core/src/storage/redb/git_store.rs` checked conversion + `sqr443_{writers,atomic,read}_*`, `tests/fixtures/sqr443_reflog.json`, `tests/command/sqr443_cli_test.rs`, `tests/sqr443_reflog_barrier_test.rs` | `cargo test -p libra-core --lib sqr443_` (redb & dual), `cargo nextest run ... sqr443_cli_`, `cargo test --test sqr443_reflog_barrier_test` | Integrated & verified (`libra-core` 6/6, `sqr443_cli_` in Redb & dual, barrier 2/2) |
| `SQR-91` (Wave 1 slice) | Storage-hint & CLI/docs wording audit matrix; align READMEs and installation pages with exact 2-line `libra --version` and Wave 1 transition facts | `pi-5` / `pi-4` | `docs/development/plan/sqr-evidence/wave-0-1-foundation.md` (§SQR-91 matrix), `README.md`, `README.zh-CN.md`, `docs/installation.md`, `docs/installation.zh-CN.md`, `tests/test_sqr91_doc_hints.py` | `/Volumes/Data/sqr-work/venv/bin/pytest -v tests/test_sqr91_doc_hints.py`; `python3 -I tests/tools/doc_section_check.py --self-test` | Integrated & verified (`test_sqr472_source.py --all`: `67 unittest cases OK` + `80 CLI/guide scenarios PASS` [78 scenario + 2 README guide checks]; 10 Wave 1 pytest suites: `482 passed`; full `SQR-91` `switch.rs`/`service.rs`/`config.rs` code & ~250 command/website docs queued for later wave) |
| `SQR-92` (pi-5 slice) | Consolidated Wave 0/1 isolated execution & release-control summary (this section) | `pi-5` (summary only) | This file §Wave 0/1 Execution and Release-Control Summary | `tests/test_sqr91_doc_hints.py` section/token checks | Summary recorded; formal `SQR-92` release remains `PENDING / NO-GO` |
| `SQR-448` (pi-5 slice) | Downstream cutover readiness & user authorization registry (Wave 0–7 cadence + technical GO gates) | `pi-5` (registry only) | This file §SQR-448 Downstream Cutover Readiness and Authorization Registry | `tests/test_sqr91_doc_hints.py` section/token checks | Registry recorded; `tests/check_sqr448_window.py` and `tests/fixtures/sqr448_window.json` **not implemented in Wave 1** and no group is eligible for cutover |

### 4. Aggregation gate checklist before any real SQR-92 release point

All items below must be independently evidenced before an orchestrator can promote
Wave 1 sandbox work toward the plan's `SQR-92` release point (none is waived by
sandbox-local success):

1. Final local signed+DCO commits of `SQR-470`, `SQR-471`, `SQR-472` (and any
   integrated dependency commits) proven to belong to the single frozen candidate
   tree, with no uncommitted substitutions.
2. `SQR-481` independent frozen-combination audit snapshot verified current (not
   expired, not revoked, exact commit/tree match) and consuming a single-use permit.
3. Three-configuration isolation guard suites (`sqr92_` under pure SQLite, pure
   Redb+queue, and dual engine+queue) and original matrix/ignored targets run to
   expected named terminal states (not just count parity).
4. `python3 -B tests/gc14_preflight.py --workflow-cases`, source qualification
   gate (`SQR-472`), and launcher audit (`tests/gc14_preflight.py --audit-launchers`)
   green in isolated environments; shadow PR/main/tag trigger chains verified
   without publishing to public channels.
5. First-release trust roster snapshot signed and handed over by `DEP-SQR-04` from
   `SQR-01`'s platform-held originals (trust windows, generation protocols, error
   notices, `SOURCE_VERIFY` independent verifier and signed source roster).
6. External owner approvals for old-end write scopes before first upgrade
   (Windows command forwarding write scope, shared upgrade settings isolation,
   install write vs preservation separation).
7. Two-stage isolation summaries green (PR/main stage before any public upload;
   upload/post-publish stage before D and subsequent rollout batches), each
   consuming its own single-use permit bound to exact `(version, target_sha, action_kind, permit_id)`.

---

## SQR-448 Downstream Cutover Readiness and Authorization Registry

This section is the **`SQR-448`** downstream cutover readiness and user
authorization registry: it records the user/orchestrator-authorized **code-first
Wave 0–7 cadence** alongside the non-negotiable technical GO gates, group-scoped
30-day observation windows, named approvals, candidate-vs-approved source checks,
and single-use permit rules. It explicitly distinguishes **authorization to build
code in cadence** from **authorization to cut over production behavior**.

### 1. Authorized code-first Wave 0–7 cadence (user / orchestrator authorization)

The user and orchestrator authorized executing the SQLite-retirement roadmap in a
**code-first, wave-parallel cadence** across Waves 0–7: agents implement disjoint
code, test, script, and documentation slices concurrently in isolated sandboxes
without stopping for human merge review after every individual card, and the
orchestrator centrally resolves/merges write sets, updates plan card status
(`plan-20261227-sqlite-retirement.md`), and sequences releases.

| Wave | Cadence scope (code-first) | Key cards / tracks | Exit evidence for advancing implementation | Current state |
|---|---|---|---|---|
| **Wave 0** | Read-only baseline & environment freeze: static backend/schema/role census, read-only reference checkout and SHA-256 manifest, isolated homes/tmp/target dirs | `SQR-01` static portion (role, schema, `cfg` census), GC-13/GC-14 isolation setup | `w1-sqr01.md` census; reproducible baseline commit `a783f791...` and `0.30.812` version baseline; `ro-test-repo` manifest | Completed static baseline (`w1-sqr01.md`); full plan `SQR-01` card remains gated by external signed trust roster & `SQR-481` |
| **Wave 1** (current) | Isolation & trust foundations + backend capability/barrier truth tables + storage/docs baseline audit, built in parallel sandboxes | `SQR-470` (codex-2), `SQR-471`/`SQR-472` (pi-1), `SQR-02` (pi-2), `SQR-75` synthetic fixtures + `SQR-29` invalid check (pi-3), `SQR-04` (pi-4), `SQR-29`/`SQR-67`/`SQR-443` (codex-1), `SQR-91` audit + `SQR-92`/`SQR-448` evidence tracker (pi-5) | Disjoint write sets respected; per-sandbox pytest/cargo/fmt/clippy gates green; handoffs under `/Volumes/Data/sqr-work/handoffs/`; central integration tree verified before commit | Wave 1 in progress (`pi-5` deliverables verified locally; sibling handoffs tracked above) |
| **Wave 2** | Central integration of Wave 1 outputs, feature-matrix CI enforcement, build-truth table consumers (`version`, upgrade channel detection) and remaining GC-14 launcher/workflow wiring in branches | `SQR-29` consumers, `SQR-93` initial CI gates, `SQR-470` workflow/launcher wiring, `SQR-471`/`SQR-472` integration into `release.yml`/`base.yml` staging | Green PR/main CI on integrated tree; three-feature-config guards (`sqlite`, `redb,queue`, `sqlite,redb,queue`) pass; zero unaccounted `storage-sqlite` test gates | Planned (not started / not claimed) |
| **Wave 3** | Migration & capture fidelity hardening: historical oracle samples, forward/round-trip verification, pending-operation recovery, config/worktree/MCP roles | `SQR-75` historical source generator completion, `SQR-32`, `SQR-36`, `SQR-03` preflight/fidelity, MCP/config role mappings from `SQR-01` | Migration fidelity gates on synthetic + authorized historical fixtures; zero silent data loss; idempotent resume on synthetic breakpoints | Planned (indicative grouping; plan card dependencies govern exact order) |
| **Wave 4** | Built-in storage/management command surface and permission gating; transition announcements and tooling readiness (`SQR-74` release barriers) | `SQR-33`–`SQR-38` dry-run/status/verify/migrate surface, `SQR-35`/`SQR-36` gated rollout, `SQR-74` release-profile guards | Four-platform signed transition candidates + D cold-install verification; announcement obligations satisfied | Planned (indicative grouping) |
| **Wave 5** | Connection-permission qualification preparation and subcrate default-announcement windows opened (`SQR-348` announcements, `SQR-349` qualification gates staged in isolation) | `SQR-349` (connection callers) prep, `SQR-348` external-client contracts, group announcements for `SQR-50` and `SQR-51` | Continuous public announcement + signed transition binary availability clocks started and logged per group (minimum 30 complete days, not calendar approximations) | Planned (indicative grouping) |
| **Wave 6** | Root-package dual-engine / Redb-default promotion candidate (`SQR-40` bridge default promotion after prerequisites), bridge `stable-channel` + `redb-default` matrix, recovery-release equivalence | `SQR-40` (and `SQR-473` signed pilot snapshots), root default switches for new init/clone only; existing repos keep authority | `SQR-473` valid signed snapshot, green CI on `sqr40_` + A029 truth table, dual-engine equivalence on new defaults, public GO & single-use release permits | Planned (not active in `v0.30.812` docs) |
| **Wave 7** | Downstream cutover & retirement closure: per-group default/connection cutovers and root online SQLite retirement after each group's independent window and approval | `SQR-349` (`--before-cut`), `SQR-50` (`core, ai, protocol`), `SQR-51` (`cloud, gui, migrate`), `SQR-49` (root online SQLite retirement / `SQR-43` SQLite-new-repo ban prerequisites) | **All six technical GO gates below PLUS `SQR-448` two-gate credential per group** at cut time, rechecked before cut, pre-publish, and D | Planned; **strictly NOT authorized to run in Wave 1** and NOT claimed by any README/install page |

*Cadence interpretation note:* the Wave 0–7 labels above are the orchestrator's
code-first execution waves. Exact plan card dependency edges, announcement windows,
release boundaries (REL-01..major), and recovery-release (`默认值的连续性与恢复发行`)
expectations in `plan-20261227-sqlite-retirement.md` always take precedence over
wave labels. Promoting a card to a later wave never relaxes its prerequisites.

### 2. Six technical GO gates (must all hold simultaneously for any cutover/release GO)

User authorization of the code-first Wave 0–7 cadence **never** substitutes for
technical GO gates. Every cutover or release GO must independently satisfy all six:

| Gate ID | Name | Objective pass criteria | Authoritative evidence / enforcing tool(s) | Failure / negative-control rule |
|---|---|---|---|---|
| **GO-1** | **Green CI** (green CI) | Formatting (`cargo +nightly fmt --all --check`), strict Clippy (`cargo clippy --all-targets --all-features -- -D warnings`), version-surface guards (`compat_version_surface_sync`), affected-feature build matrix (`storage-sqlite`, `storage-redb,storage-queue`, dual) and required nextest suites pass on the **exact frozen candidate SHA** | CI run receipts tied to exact `target_sha` and tree digest; `tests/gc14_preflight.py` workflow cases; `SQR-92` three-config `sqr92_` guards | Red, cancelled, timed-out, unknown terminal state, or receipts from an older commit = **NO-GO**. Never rely on `cargo test --all` alone as plan acceptance |
| **GO-2** | **Dual-engine equivalence** (dual-engine equivalence) | Same logical inputs yield equivalent observable business results on `storage-sqlite` and `storage-redb,storage-queue` (and dual builds with explicit selection); every intentional divergence is explicitly classified and bound to an approved phase expectation | Cross-backend matrix runs (`sqr29_`, `A029` independent vectors, backend-parameterized suites, `sqr91_wave` once landed); `SQR-02` `tests/backend-test-ledger.tsv` | Assuming `compiled_default` from a single feature or comparing unaligned schemas = **NO-GO**. Divergence may not be waived by "the other backend passed" |
| **GO-3** | **Migration fidelity** (migration fidelity) | Lossless, atomic or recoverable migration of in-scope roles (R, A, G, S, W, MCP where enabled), preserving column values (NULL vs empty distinction), `sqlite_sequence`/sequence high-water marks, ref/reflog generations, tombstones, index/FTS freshness contracts; reopen and post-migration append verified | `SQR-75` fixtures + independent manifests/digests; `SQR-32`/`SQR-36` row/column verifiers (`sqr32_values_`, `sqr36_values_`, MCP `sqr434_mcp_*`); independent read-back comparisons | Missing `agent_mcp_*` columns, unverified `sqlite_sequence`, unhandled FTS5 gap (`LBR-MEMORY-004`), or interruption leaving half-consumed state = **NO-GO**; keep original engine authoritative |
| **GO-4** | **Zero silent skip** (zero silent skip) | Every expected test/scenario name appears with a real terminal pass state; no test disappears via unaccounted `#![cfg(feature = "storage-sqlite")]`, early return on wrong backend, skipped `--run-ignored` target, or empty shard; `--no-tests=fail` (nextest) enforced | `SQR-02` `tests/check_backend_test_accountability.py --strict` against `tests/backend-test-ledger.tsv` + `tests/check_storage_coverage.py --strict` against `tests/storage_coverage_baseline.json`; `SQR-448`/`SQR-92` named-roster reconciliation; `matrix_alignment` receipts | Missing name, 0-test shard, ignored test counted as executed, or "same count, different test names" = **NO-GO**. Count parity never substitutes for name-set equality |
| **GO-5** | **Candidate vs approved source check** (candidate vs approved source) | Public branches/tags/archives are treated only as source candidates. Installable ordinary source requires a valid public GO and signed `RELEASE_ID` record bound to exact commit, version, `Cargo.lock` digest, recipe, expiry and non-revoked status, verified by independent `SOURCE_VERIFY verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary` before Cargo runs; binary installs use Ed25519-signed channel manifests and sha256/size checks (no `test-upgrade` feature in release builds) | `SQR-472` `tests/check_sqr472_source.py`; external `SOURCE_VERIFY` verifier from `DEP-SQR-04`; `install.sh`/`install.ps1` signed manifest verification; `compat_version_surface_sync` | Tag pushed without GO, self-verification script from candidate tree, moved tag, changed lockfile or extra source file, revoked/expired record, `test-upgrade` in release recipe = **NO-GO** and zero Cargo invocations |
| **GO-6** | **Single-use permits** (single-use permits) | Every release/cutover action consumes exactly one bound permit exactly once. Permits bind `(version, target_sha, action_kind, permit_id)` (and for `SQR-448` group cutovers additionally group, scope, event digest, approval generation, candidate digest, and attempt ID). Atomic ledger locking prevents concurrent double-spend; revocation and expiry checked at consumption time | `SQR-471` `tests/gc14_release_permits.py` (`issue`/`consume`/`verify`/`status` with `fcntl.flock` + `os.replace`) + `tests/test_gc14_release_permits.py`; trusted cutover barrier permit ledger | Permit replay, different `target_sha`/`version`/group/action, expired or revoked permit, or cross-group permit reuse = **NO-GO**, fail closed with ledger receipt of rejection |

### 3. SQR-448 cutover qualification model (plan card contract)

`SQR-448` (`逐组核实下游切换的观察时长和独立审批`, plan lines 9421–9490, split from
`SQR-349`) enforces **two independent sub-judgments** on every downstream cutover
request, delivered by `tests/check_sqr448_window.py` with synthetic/offline
self-checks in `tests/fixtures/sqr448_window.json`:

- **Time / observation sub-judgment:** continuous, independently attested
  availability (`UTC` source from trusted time/event records, not a timestamp
  supplied by the applicant or permit signer) of all required items — announcement
  visible at both ends, four-platform signed transition binaries on stable and beta,
  signed source archive where applicable, and working named replacement — for at
  least **30 complete days**. Fewer than 30 complete days fails: **1 second short**
  fails, any single day of unavailability fails, and after an interruption,
  withdrawal, replacement, scope change, or re-signing the effective start resets
  to the latest post-interruption valid start (never an earlier start).
- **Named approval sub-judgment:** explicit, named-person scope approval satisfying
  `DEP-SQR-06` (named person, decision, applicable group/scope, version, approval
  generation/代次, revocation status, and expiry). Even when 30 days are complete,
  missing approval, revoked approval replay, replaced approver without re-approval,
  or borrowing another group's approval must fail. Both independent results and
  their specific missing-reason codes are retained even when the other sub-judgment
  fails (no short-circuit hiding which factor failed).
- **Use-time re-verification and binding:** at `--before-cut` (`SQR-349`) or
  `--package-cut` (`SQR-50`, `SQR-51`, `SQR-49`), the trusted control process invokes
  the approved checker interface, re-fetches independent evidence and revocation
  status, and issues a short-lived record binding **group, scope, event digest,
  approval generation, candidate digest, and attempt ID**. Any candidate digest
  change, tree change, group mismatch, or stale record invalidates the credential.
  Cutover credentials never authorize public upload, binary installation, or data
  mutation by themselves.

### 4. Downstream group registry and authorization matrix

The four groups are **non-substitutable**: approval, observation time, or GO of one
group never licenses another group.

| Group ID | Scope (crates / connection surface) | Cutover entry / target | Required window & announcement source | Required named approval | Current readiness state |
|---|---|---|---|---|---|
| `GRP-CONN` (`SQR-349`) | Connection-permission qualification across callers (`--before-cut`); retiring uncontrolled borrowed-connection usage | `SQR-349` cutover (`--before-cut`) | Independent 30 complete days from the group's own qualifying public-connection announcement + signed transition binaries + supported replacement availability; `SQR-348` transition handoff per plan | `DEP-SQR-06` named scope approval covering connection callers (not package default approval) | **NOT ELIGIBLE** — 0 qualifying observation days recorded; checker not implemented in Wave 1 |
| `GRP-PKG-A` (`SQR-50`) | Subcrate default features group A: `libra-core`, `libra-ai`, `libra-protocol` (default `storage-sqlite` → `storage-redb` per independent major) | `SQR-50` independent major `--package-cut` | Group A's own 30 complete days from announcement, transition artifacts, and executable replacement max-UTC availability (`SQR-348` handoff); no borrowing group B's clock | `DEP-SQR-06` named approval for group A + independent GO | **NOT ELIGIBLE** — window not started/completed; zero permits issued |
| `GRP-PKG-B` (`SQR-51`) | Subcrate default features group B: `libra-cloud`, `libra-migrate` (`libra-gui` was removed by PR `#1475` on `880bcf9`) (default `storage-sqlite` → `storage-redb` per independent major) | `SQR-51` independent major `--package-cut` | Group B's own 30 complete days (same max-UTC rule; separate announcement and approval even if group A also cuts) | `DEP-SQR-06` named approval for group B + independent GO | **NOT ELIGIBLE** — window not started/completed; zero permits issued |
| `GRP-ROOT` (`SQR-49`) | Root `libra` package default features and online SQLite retirement / root re-exports | `SQR-49` root default & online-backend cutover | Group's own window plus root window B where required; SQR-40/43/47/50/51 prerequisites per plan (`独立依赖的默认特性` §2: root also needs B) | `DEP-SQR-06` named approval for root + independent public GO + root dual-engine CI matrix | **NOT ELIGIBLE** — root still defaults to SQLite in Wave 1 (`Cargo.toml` `default = ["storage-sqlite"]`) |

### 5. User authorization registry — what is granted vs what requires a separate GO

| Authorization item | Granted by user/orchestrator? | Scope and constraints | Registry status |
|---|---|---|---|
| Code-first Wave 0–7 implementation cadence (parallel sandbox authoring without per-card user pause) | **YES** | Agents write only within their assigned disjoint write sets in `/Volumes/Data/sqr-work/sandboxes/<agent>`; no touching `/Volumes/Data/libra`, `integration`, `ro-test-repo`, or sibling-owned files; no `libra push`, `gh` release, tag creation, or secret access | Active for Wave 1; tracker records handoffs centrally |
| Central orchestrator integration & plan-status merging | **YES** | Orchestrator resolves integration conflicts, merges `sqr-evidence/*` updates into `plan-20261227-sqlite-retirement.md`, and runs central gates on the integrated tree | Active |
| Local sandbox verification (cargo check/test/clippy/fmt, pytest, synthetic fixture generation in isolated HOME/TMPDIR/CARGO_TARGET_DIR) | **YES** | Uses isolated env vars and disposable synthetic fixtures only; never real user `~/.libra` repos or real agent session stores | Active and verified per deliverable |
| Public tag push / GitHub release publish / website deploy / channel manifest write | **NO (requires explicit per-action release GO)** | Requires green `SQR-92` C/D gates, external trust roster & release-control approvals, and a fresh **single-use permit** consumed once via `SQR-471` ledger. Candidate-push permission never doubles as public-GO or website-deploy permission | Not granted in Wave 1; no pushes/tags performed |
| Group cutover (`SQR-349`, `SQR-50`, `SQR-51`, `SQR-49`) or default-engine change in released binaries | **NO (requires group-specific technical GO + SQR-448 credential)** | Requires all six technical GO gates above plus 30 complete days + `DEP-SQR-06` named scope approval + valid unexpired single-use group cutover record. Code-first cadence authorization is explicitly **not** cutover authorization | Blocked; 0 groups eligible |
| Production user repository migration or destructive cleanup of legacy SQLite stores | **NO** | Never authorized by code-first cadence. Requires owner confirmation, independent backup & reopen, explicit `--repo`, `--dry-run`, stop-writers protocol, and current-phase approved migration capability | Prohibited by default |

### 6. SQR-448 plan verification surface and Wave 1 gap tracking

When `SQR-448` itself is scheduled for code implementation in a future wave, its
card-pinned verification commands (currently **not implemented / not run in Wave 1**
because `tests/check_sqr448_window.py` and `tests/fixtures/sqr448_window.json` are
outside Wave 1 write sets) are:

1. `python3 tests/test_check_sqr448_window.py --elapsed tests/fixtures/sqr448_window.json` (30-day boundary: 1 second short, gap reset) — status: `pending implementation`
2. `python3 tests/test_check_sqr448_window.py --approval tests/fixtures/sqr448_window.json` (missing named approval) — status: `pending implementation`
3. `python3 tests/test_check_sqr448_window.py --gap tests/fixtures/sqr448_window.json` (availability interruption resets effective start) — status: `pending implementation`
4. `python3 tests/test_check_sqr448_window.py --group tests/fixtures/sqr448_window.json` (cross-group record substitution rejected) — status: `pending implementation`
5. `python3 tests/test_check_sqr448_window.py --replacement tests/fixtures/sqr448_window.json` (candidate digest change invalidates credential) — status: `pending implementation`
6. `python3 tests/test_check_sqr448_window.py --revoked tests/fixtures/sqr448_window.json` (revoked approval replay rejected) — status: `pending implementation`
7. `python3 tests/check_sqr448_window.py --permitted tests/fixtures/sqr448_window.json` (positive control: offline read-only self-check against sealed good fixture; synthetic output never enters trusted flow) — status: `pending implementation`
8. `python3 tests/check_sqr448_window.py --denied tests/fixtures/sqr448_window.json` (negative control: zero credentials emitted for bad fixture; exit/read-only status matches expectation) — status: `pending implementation`

---

## SQR-91 Storage-Hint and CLI/Docs Audit Matrix

This section is the **`SQR-91`** storage-hint, help-text, and CLI/docs wording audit
matrix across `src/`, `crates/`, `README*.md`, `docs/installation*.md`, and
`docs/commands/*.md`. In Wave 1, `pi-5` edits **only** the four README/installation
files plus this evidence file and its pytest guard; code strings and other command
pages are recorded with exact owners/status so the full `SQR-91` implementation
card can execute them without inventing scope.

### 1. Three axes that must never be conflated

| Axis | Valid values / identifiers | Authoritative source of truth | What it is **not** |
|---|---|---|---|
| **Axis A — Actual repo storage engine (physical backend)** | `sqlite` vs `redb` (`StorageBackendKind`) | `.libra/storage-format.json` manifest (`StorageAuthority`) or legacy `.libra/libra.db` presence; resolved via `StorageBackendKind::resolve` / `detect_repo_backend` (`crates/libra-core/src/storage/backend.rs`, `runtime.rs`) | Not `vault.db` (always SQLite via `libvault`), not `default-ref-storage-format: files`, not `extensions.refstorage`, not the build channel name |
| **Axis B — Build / release channel & compiled capabilities** | `stable` vs `beta` (`UpgradeChannel`, release.yml jobs) | Release build recipe (`.github/workflows/release.yml:114-117,173-175`) and compiled Cargo features; `libra --version` line 2 (`LONG_VERSION` in `src/cli.rs`); internal channel `StorageBackendKind::compiled_release_channel()` | Channel label does not force-convert an existing repo; `beta` binary still contains SQLite code and can open/create SQLite repos when explicitly selected |
| **Axis C — Logical ref-storage format (`extensions.refstorage`)** | `files`, `reftable`, `sqlite`, `redb` (`src/internal/ref_storage_format.rs` `RefStorageFormat`); `version --build-options` reports `default-ref-storage-format: files` | `src/command/version.rs` (`default-ref-storage-format: files`), `init`/`clone` `--ref-storage-format` (`RefStorageFormat::parse`), `rev-parse --show-ref-storage-format` (`resolve_ref_storage_format` reading `CONFIG_KEY_REF_STORAGE`) | `default-ref-storage-format: files` is the Git `test-lib.sh` logical ref-format probe, **never** proof of physical Redb or SQLite metadata storage |

Additional **non-repository-engine SQLite usages** (excluded from backend hints):
`vault.db` (`libvault` signing/encryption store, SQLite on all backends),
Hermes observer external `state.db` (`crates/libra-ai/src/observed_agents/builtin/hermes.rs`),
Codex closed offline index copy (`crates/libra-ai/src/provider_index_io.rs`), and
Cloudflare D1 remote REST storage (`crates/libra-core/src/utils/d1_client.rs`).
`libsqlite3-sys` also stays in the link graph via non-optional `sea-orm` (`sqlx-sqlite`)
even in `--no-default-features --features storage-redb,storage-queue` builds.

### 2. Channel / default / output truth tables (pre-SQR-29 baseline vs integrated Wave 1)

| Binary build recipe | Features compiled (storage subset) | Pre-SQR-29 baseline `libra --version` line 2 | Integrated Wave 1 `libra --version` line 2 (`SQR-29`) | Default for fresh repo without manifest/`libra.db` |
|---|---|---|---|---|
| Official `stable` release (`.github/workflows/release.yml`) | `storage-sqlite` (`storage-sqlite,keyring`; pre-PR-`#1475` historical: included `gui`) | `channel: stable (default storage: sqlite)` | `channel: stable (default storage: sqlite)` | `sqlite` |
| Official `beta` release (`.github/workflows/release.yml`) | `storage-redb` + `storage-sqlite` + `storage-queue` (`storage-sqlite,storage-redb,storage-queue,keyring`; pre-PR-`#1475` historical: included `gui`) | `channel: beta (default storage: redb)` | `channel: beta (default storage: redb)` | `redb` |
| Default Cargo source build (`default = ["storage-sqlite"]`; pre-PR-`#1475` historical: `["storage-sqlite", "gui"]`) | `storage-sqlite` | `channel: stable (default storage: sqlite)` | `channel: stable (default storage: sqlite)` | `sqlite` |
| Dual + `stable-channel` (without `redb-default`) | `storage-sqlite,storage-redb,storage-queue,stable-channel` | N/A | `channel: stable (default storage: sqlite)` | `sqlite` |
| Dual + `stable-channel` + `redb-default` | `storage-sqlite,storage-redb,storage-queue,stable-channel,redb-default` | N/A | `channel: stable (default storage: redb)` | `redb` |
| Pure Redb (`storage-redb,storage-queue`) | `storage-redb,storage-queue` | `channel: beta (default storage: redb)` | `channel: beta (default storage: redb)` | `redb` |
| Pure Redb + `stable-channel` (with or without `redb-default`) | `storage-redb,storage-queue,stable-channel[,redb-default]` | N/A | `channel: stable (default storage: redb)` | `redb` |

**Integrated SQR-29 status:** `src/cli.rs` (`LONG_VERSION`) and
`crates/libra-core/src/storage/backend.rs` (`compiled_release_channel()`,
`compiled_default()`) now implement the full seven-recipe truth table using exact
two-line formatting (`libra <CARGO_PKG_VERSION>\nchannel: <ch> (default storage: <engine>)`),
while `version --build-options` (`src/command/version.rs:17-23`) and `libra -V`
deliberately omit channel and backend fields (`libsqlite3-sys` remains in the link graph
via `sea-orm`/`libvault`, per `w1-sqr01.md` §1.2).

### 3. Code & crate audit matrix (`src/` and `crates/`)

| ID | File:line(s) | Current string / behavior (verified) | Classification of defect / risk | Accurate v0.30.812 fact & minimal fix direction | Wave 1 disposition |
|---|---|---|---|---|---|
| `A-01` | `src/command/switch.rs:468-476` (used at `496-528`; delegated from `src/command/checkout.rs:1244`) | `previous_checkout_read_error` returns `CliError::fatal("failed to read the current worktree HEAD reflog: ...")` + `IoReadFailed` (`LBR-IO-001`, exit 128), with hint `"check .libra/libra.db permissions and retry."` | **Single-backend hint on backend-neutral read path** (`GAP-SQR-06`). Code already branches `detect_current_repo_backend()` into Redb (`open_current_git_store_read_only` + `Reflog::find_latest_navigation_with_store`) vs SQLite (`find_latest_navigation`), but error hint names only `.libra/libra.db` | Hint must be backend-neutral and point to current repository metadata readability/permissions (e.g. `check the current repository metadata (libra.db or .libra/redb/) permissions and readability, then retry`) while preserving `CliError::fatal` exit 128, message, and `StableErrorCode::IoReadFailed` (`LBR-IO-001`). Note: unit test `previous_checkout_errors_pin_messages_and_codes` (`switch.rs:7026-7038`) pins message and stable_code, not hint — hint change will not break that test's assertions | **Deferred code fix** (outside `pi-5` write set; `SQR-91` full card / `src/command/switch.rs` owner; pair with `switch_error_test.rs` under all three feature configs) |
| `A-02` | `src/command/service.rs:86-90` | `NOTES:` ends with `(durable facts live in SQLite; re-read state after a resync event).` | **Unqualified SQLite attribution** for service durable/advisory facts without naming current worktree scope; plan `SQR-91` AC requires help to point to the current worktree's persistent marker and re-reading after `resync` | Describe persistent/advisory state against the current worktree and metadata store (`libra.db` or active Redb store per repo backend), and explicitly instruct consumers to re-read state after a `resync` event. Keep loopback-only and `0600` token text unchanged | **Deferred code fix** (`src/command/service.rs` outside `pi-5` write set; belongs with `docs/commands/service.md` sync) |
| `A-03` | `src/command/config.rs:335` vs `src/command/config.rs:5616` (`handle_edit`) | Clap doc comment: `/// Open config in editor (not supported — SQLite storage)` generates `--help` text, yet `handle_edit` is implemented via `ScopedConfig::list_all(scope)` and editor flow | **Stale `--help` contradicting implemented behavior.** Misstates both capability and backend scope (scoped config is backend-neutral) | Replace help doc with the existing edit contract (opens current scoped configuration in `$EDITOR`/`vis` editor flow; describe read-only/export fallback behavior actually in `handle_edit` lines 5616+) and sync `docs/commands/config.md` + zh-CN + dev page. Removing the false `(not supported — SQLite storage)` string is mandatory | **Deferred code fix** (`src/command/config.rs` outside `pi-5` write set; plan `SQR-91` explicitly calls for this) |
| `A-04` | `src/cli.rs:903-912` | `LONG_VERSION` previously inferred channel from `storage-redb` alone; now delegates to `compiled_release_channel()` and `compiled_default()` (`stable-channel` + `redb-default` aware) | **Resolved SQR-29 channel inference gap** (`GAP-SQR-06`) across all 7 valid build recipes | Kept line 1 (`libra <CARGO_PKG_VERSION>`) and `version --build-options` / `-V` byte-identical; verified across all 7 `command_test` feature recipes | **Integrated & verified in Wave 1** (`src/cli.rs:903-911`) |
| `A-05` | `src/command/version.rs:17-23` | Emits `libra <ver>` and with `--build-options` `default-hash: sha1` and `default-ref-storage-format: files`; performs zero repository I/O | **Correct — reference anchor, not a defect.** Do not add backend output here or change `files` | Preserve verbatim. Explain in docs that `default-ref-storage-format: files` is logical Git ref-format metadata for `test-lib.sh`, not physical backend | No change (`pi-5` explicitly forbidden to edit this file) |
| `A-06` | `src/command/upgrade.rs:312-331,459-461,895-900,937-940` (cited in plan line 658 and SQR-91 evidence) | Switching `beta` → `stable` suggests bare `libra-migrate --to sqlite` (no `--repo`, so upward directory discovery can select an unintended repo and continue pending writes / reverse migration) | **Unsafe migration hint coupled to channel switch** (treats channel switch as backend migration and omits scope preflight) | Stop presenting channel switch as repo conversion; never show bare `libra-migrate --to ...` without `--repo`, `--dry-run` preflight, independent backup, and approved-capability caveat | **Deferred code fix** (`upgrade.rs` not in `pi-5` write set); `pi-5` removed the bare `libra-migrate --to sqlite` advice from both READMEs |
| `A-07` | `src/internal/ref_storage_format.rs:1-118` and `src/command/clone.rs:3023-3031,3505` | `--ref-storage-format` accepts `files`, `reftable`, `sqlite`, `redb`; module doc states refs are persisted in the repo DB (SQLite or Redb) while `extensions.refstorage` + `core.repositoryformatversion=1` is Git compat metadata for `files`/`reftable` | **Correct code — contradicts stale docs** (see `D-04` below) | Keep code contract; align command docs to state all four parsed values and explain `extensions.refstorage` vs physical engine | Code unchanged; `pi-5` README/install pages state `files` vs physical backend correctly |
| `A-08` | `crates/libra-core/src/storage/backend.rs:24-86,114-258` | `LIBRA_STORAGE_BACKEND` env (`sqlite`/`redb`, case-insensitive); `compiled_default()` = `Redb` iff `has_redb_backend()`; existing manifest or `libra.db` authoritative, conflicting env fails closed (`LBR-CLI-003`); `redb` env request without `storage-redb` fails closed | **Correct behavior** — must be documented precisely (conflict fails, is not silently ignored; manifest wins on existing repos) | Document `LIBRA_STORAGE_BACKEND` as new-repo-only selector with fail-closed conflict on existing repos | Documented in `pi-5` READMEs and installation pages |

### 4. Docs, READMEs, and compatibility surface audit matrix

| ID | File:line(s) | Current wording (verified at baseline) | Issue category | Accurate replacement / required alignment | Wave 1 disposition |
|---|---|---|---|---|---|
| `D-01` | `README.md:58,64,73,102-104,169` and `README.zh-CN.md:57,64,85-86,143` | Install block correctly distinguished stable/SQLite vs beta/Redb but simplified beta to "(Redb default storage backend)" without noting dual-compiled backends; upgrade line said `switch back to SQLite (migrate Redb repos via: libra-migrate --to sqlite)`; `.libra/` tree showed `libra.db` as unconditional VCS metadata store | **Channel ↔ backend conflation and unsafe bare migration hint** | Clarify `stable` = SQLite-only recipe & default, `beta` = dual-compiled with Redb default; channel switch never converts repos; remove bare `libra-migrate --to sqlite` from README; qualify `libra.db` as SQLite-backend file, `storage-format.json` for Redb; explain `libra --version` vs `libra version --build-options` and `default-ref-storage-format: files` | **Fixed in Wave 1 by `pi-5`** (both EN and ZH-CN) |
| `D-02` | `README.md` source block (old lines 76-83) & `README.zh-CN.md` (old lines 79-86) | `cargo build --release --locked` + `cargo install --path . --locked` with no `--bin`, no feature explanation, and no independent source-verification step (plan `源码候选与正式安装` rule: tag-only install without verification must error) | **Tag/candidate treated as approved installable source**; implicit target set & unstated default SQLite features | Add `--bin libra` (`cargo build --release --locked --bin libra`, `cargo install --path . --locked --bin libra`); state default features are SQLite-default and give exact beta recipe `storage-sqlite,storage-redb,storage-queue,keyring` (pre-PR-`#1475` historical snapshot included `gui`); add `SOURCE_VERIFY verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary`, pause/revocation/stop rules, help paths, and current `SOURCE_VERIFY` rollout status | **Fixed in Wave 1 by `pi-5`** (EN and ZH-CN) |
| `D-03` | `docs/installation.md` and `docs/installation.zh-CN.md` (old entire files) | Documented script trust model under `### Trust model: the signed stable channel` only; listed `-v` as bypassing stable manifest without stating `beta` channel flags or that `beta` forbids `LIBRA_ALLOW_FALLBACK`; had no storage-backend table, no `libra --version` vs `version --build-options` explanation, and no source-build vs approved-binary channel guidance | **Missing channel & storage coverage; stable-only framing could be misread as applying to beta** | Add `### Release channels and storage backends` (ZH `### 发布通道与存储后端`) with build recipes, `manifest-v1.json` per channel, strict beta verification (no `LIBRA_ALLOW_FALLBACK`), `upgrade.channel` persistence, `LIBRA_STORAGE_BACKEND` semantics, `libra --version` vs `version --build-options`; add source-build section with `verify-source` flow and `--bin libra` recipes | **Fixed in Wave 1 by `pi-5`** (EN and ZH-CN) |
| `D-04` | `docs/commands/clone.md:36` and `clone.md:259-263` vs `clone.md:1061` and `src/command/clone.rs:3023-3031` | Line 36: `Clone creates a .libra directory with a SQLite-backed metadata store`. Lines 259-263: ``Libra stores refs in SQLite, so `sqlite` is accepted as a no-op and every other format fails closed — `files` and `reftable` are unimplemented (`LBR-UNSUPPORTED-001`)``. Line 1061 instead lists `files`, `reftable`, `sqlite`, `redb` supported | **Unconditional SQLite backend claim + internal contradiction on `--ref-storage-format`** (code at `clone.rs:3023` parses all four via `RefStorageFormat::parse`, delegates to `InitArgs::with_ref_storage_format` at `3505`, and only rejects unknown values with `LBR-CLI-002`-style usage error) | State that clone creates a metadata store on the repo's selected backend (`sqlite` default on stable builds, `redb` default on beta builds); `--ref-storage-format` accepts `files`, `reftable`, `sqlite`, `redb` (unknown → usage error `LBR-CLI-002`), and `rev-parse --show-ref-storage-format` reports the configured/backend value | **Recorded for full SQR-91 card** (`clone.md` is outside `pi-5` write set; `pi-5` states correct `--ref-storage-format` behavior in installation docs) |
| `D-05` | `docs/commands/init.md:14-26` vs `init.md:428-440` (`Design Rationale`) and `init.md:310,323` | Top of page accurately says SQLite `.libra/libra.db` default on `stable` and Redb on `beta` via `storage-format.json`/`redb/`. Design rationale says unconditionally `Libra stores all metadata (config, refs, reflogs, rebase state) in a single SQLite database at .libra/libra.db`. Permissions examples mention only `libra.db` | **Unconditional single-backend generalization in Design Rationale** despite accurate intro | Mark SQLite single-file layout as the SQLite-backend layout (and/or historical rationale), add Redb layout (`redb/git.gen-*.redb`, `private/capture.gen-*.redb`, `storage-format.json`), and qualify `libra.db` permission examples with "on SQLite repositories (Redb files on Redb repositories)" | **Recorded for full SQR-91 card** (`init.md` outside `pi-5` write set; read-only inspection performed) |
| `D-06` | `docs/commands/version.md:29,31` and `docs/commands/zh-CN/version.md` (same lines) | Explicitly states `default-ref-storage-format: files` is logical Git reference format, **not** Libra's SQLite or Redb storage backend name, and that `libra -V` is identity-only while `libra --version` adds channel/storage info | **Correct and exemplary — preserve as reference wording** | No correction needed; future `SQR-29`/`SQR-37` updates to `version.md` should keep this exact distinction and add an example of `libra --version` line 2 once bridge channels land | Verified read-only by `pi-5` (must not edit `src/command/version.rs` or change `version.md` outside write set) |
| `D-07` | `docs/commands/switch.md:332`, `docs/commands/zh-CN/switch.md:331`, `docs/commands/checkout.md:357`, `docs/commands/zh-CN/reflog.md:17`, `docs/commands/reflog.md:18,121` | Per `SQR-91` `Current evidence` (GAP-SQR-06): manuals restrict HEAD navigation or reflog persistence to SQLite/`.libra/libra.db` | **Backend-restricted manual claims on dual-backend features** | Describe reflog/HEAD-navigation storage against current repo backend (`libra.db` on SQLite, Redb git store on Redb); align with `A-01` code fix so help, error hints, EN/ZH manuals, and website match | **Recorded for full SQR-91 card** (owned by full `SQR-91` write set, not `pi-5`) |
| `D-08` | `docs/commands/service.md:42`, `docs/commands/automation.md:118`, `docs/commands/zh-CN/automation.md:106`, `docs/development/commands/service.md:30`, `automation.md:27` | Service help and manuals describe persistent facts/automation history as SQLite-only | **Backend-restricted persistence claims** | Align with `A-02` (`service --help` current-worktree persistent state + `resync` re-read) and verified automation storage capabilities per phase (`SQR-01` roles) | **Recorded for full SQR-91 card** |
| `D-09` | `docs/commands/status.md:849`, `alternates.md:78`, `cat-file.md:404`, `branch.md:30`, `log.md:1269`, `for-each-ref.md:5`, `show-ref.md:54`, `tag.md:20`, `notes.md:238`, `deps.md:33`, `metadata.md:22`, `layer.md:18`, `sparse-view.md:40`, `revision.md:18`, `op.md:308`, `bisect.md:27`, `cherry-pick.md:33`, `rebase.md:47`, `remote.md:22`, `fetch.md:227`, `pull.md:125`, `push.md:77`, `commit.md:63`, `agent.md:253`, `memory.md:79` (and zh-CN mirrors) | Listed in plan `SQR-91` Current evidence as either wrongly SQLite-only scoped or unconditionally promising both SQLite & Redb capabilities | **Mixed over-claim / under-claim** (`GAP-SQR-06`) — cannot be fixed by blanket search-replace; each command needs runtime backend check per phase | Follow plan §`逐版本核对存储支持范围` and `命令中的后端指引`: test against actual current channel/backend table, keep verified version-specific exceptions, never promise both backends unconditionally | **Out of Wave 1 `pi-5` write set — recorded for full SQR-91 card & `check_storage_guidance.py`** |
| `D-10` | `docs/commands/fast-import.md:45`, `docs/commands/config.md:623` | `fast-import` described without separating SQLite single transaction vs Redb stepwise write boundary; `config edit` docs tied to SQLite limitation | **Transaction-model & edit-contract mismatch** | State SQLite transaction vs Redb stepwise/commit-point behavior explicitly for fast-import; document real `config edit` editor contract consistent with `A-03` | **Recorded for full SQR-91 card** (sync with `src/command/config.rs` help change) |
| `D-11` | `COMPATIBILITY.md:26,40-48,220,258,336-349,473`, `docs/error-codes.md:125,172,373`, `tests/INDEX.md` | Plan flags stale SQLite-only limits in compatibility matrix vs command bodies, and `error-codes.md` / `INDEX.md` entries needing per-version support scope | **Cross-surface drift between compat table, error docs, and test index** | Update compat matrix rows and `error-codes.md` alongside code changes under `SQR-91` ER-06/06a; orchestrator adds `[[test]]` and `tests/INDEX.md` rows centrally for new Wave 1 test targets | **Central merge / full SQR-91 card** (`COMPATIBILITY.md` and `tests/INDEX.md` intentionally untouched by `pi-5` to avoid multi-writer conflicts) |
| `D-12` | `docs/development/commands/graph.md:16,45`, `docs/development/commands/usage.md:16,48`, `docs/development/commands/_general.md:51,68`, `docs/development/integration/integration-test-plan.md:81-88,108,252-255,484,519`, `integration-scenarios/*` | Dev pages for removed `graph`/`usage` (removed in 0.23.0) lack removal notice at top; integration plan references current-tree-missing `tools/integration-runner`; integration YAML/scenarios assert `libra.db` unconditionally on default recipes | **Removed-command docs presented as live + stale integration default layout** | Add 0.23.0 removal notice at top of `graph.md`/`usage.md` and mark SQLite paths historical; replace `tools/integration-runner` claims with actual cargo/nextest entry points; parameterize default layout expectations by active channel/recipe (`stable` SQLite vs `beta` Redb until Wave 7 cutover) | **Recorded for full SQR-91 card** (outside `pi-5` write set; `pi-5` docs explicitly state Wave 1 defaults are unchanged) |
| `D-13` | `Cargo.toml:16` package `description` (`... SQLite-backed metadata ...`) and `Cargo.toml:27` `default = ["storage-sqlite"]` (pre-PR-`#1475` historical snapshot had `default = ["storage-sqlite", "gui"]`) | Still describes SQLite-backed metadata and defaults to `storage-sqlite` in Wave 1 | **Correct for Wave 1 — premature change is the hazard** | Per plan `SQR-40` (`plan line 33647`), `description` and root default change to Redb only at the approved `SQR-40` promotion version (with `sqr40_root_description` test), not in Wave 1 | **Intentionally left unchanged by `pi-5`** (`Cargo.toml` version/feature strings protected); docs explain current state explicitly |

### 5. Negative-control checklist for `SQR-91` wording

The companion pytest file (`tests/test_sqr91_doc_hints.py`) enforces these rules on
the four aligned user-facing files and this evidence file:

1. No claim that SQLite has already been removed, retired, or disabled in Wave 1.
2. `stable` default storage is not asserted to be `redb` for current v0.30.812 release
   builds, and `channel: beta (default storage: redb)` is not paired with SQLite-only
   recipes.
3. `default-ref-storage-format: files` is always distinguished from the physical
   `sqlite`/`redb` backend (never presented as the backend name).
4. Both EN and zh-CN READMEs and installation pages contain the storage-backend,
   release-channel, `libra --version`, `libra version --build-options`, and
   source-verification (`SOURCE_VERIFY` / `verify-source` / `--purpose ordinary`)
   facts, using `doc_section_check.py` section extraction (sibling sections cannot
   satisfy required tokens).

---

## Source and Revision Notes

- `DOC_SECTION_FOOTER_ANCHOR_XYZ` (unique footer token used by negative-leak tests).
- Sources inspected directly in this sandbox: `Cargo.toml`, `.github/workflows/release.yml`,
  `install.sh`, `install.ps1`, `src/cli.rs` (read-only), `src/command/version.rs` (read-only),
  `src/command/switch.rs`, `src/command/checkout.rs`, `src/command/service.rs`,
  `src/command/config.rs`, `src/command/clone.rs`, `src/internal/ref_storage_format.rs`,
  `crates/libra-core/src/storage/backend.rs`, `crates/libra-core/src/internal/reflog.rs`,
  `docs/commands/version.md`, `docs/commands/init.md`, `docs/commands/clone.md`,
  and `/Volumes/Data/sqr-work/handoffs/w1-sqr01.md` plus the sibling Wave 1 briefs in
  `/Volumes/Data/sqr-work/briefs/`. System-installed `libra 0.30.812` was used read-only
  (`libra --version`, `libra version --build-options`, `libra status`, `libra rev-parse HEAD`).
