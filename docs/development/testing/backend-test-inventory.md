# Backend Test Accountability Inventory (`storage-sqlite` → `storage-redb`)

Status: Wave 1 (`SQR-02` integrated accountability ledger, storage coverage baseline, and checkers).
Inputs verified against `Cargo.toml`, `tests/INDEX.md`, `.github/workflows/base.yml`,
and the `SQR-01` read-only census (`w1-sqr01.md`).

This document describes the static **backend-accounted test ledger** and **per-test
storage coverage baseline** (`tests/check_backend_test_accountability.py` and
`tests/check_storage_coverage.py`). They verify static gate accountability and
detect deleted or zero-runnable tests against the frozen inventory; dynamic
`cargo nextest` execution receipts complete end-to-end verification.

---

## 1. Files & Commands

| Artifact | Purpose |
|---|---|
| `tests/backend-test-ledger.tsv` | Deterministic, sorted TSV ledger (1 header + 146 rows) |
| `tests/storage_coverage_baseline.json` | Frozen per-test `v2` baseline (`test_path`, per-lane `compiled_lanes` & `ignored_lanes`) across all 45 targets (`13,687` concrete tests) |
| `tests/check_backend_test_accountability.py` | Stdlib-only Python 3.9+ static gate audit tool (`--strict`, `--summary`, `--json`, `--repo-root`, `--ledger`, `--write-ledger`) |
| `tests/check_storage_coverage.py` | Stdlib-only Python 3.9+ per-test baseline & zero-runnable shard guard (`--baseline`, `--write-baseline`, `--strict`, `--adapter-baseline`, `--summary`, `--json`) |
| `tests/test_backend_test_accountability.py` | Pytest suite covering real-tree strict checks, crate-level `redb-only` targets, deleted-test negative controls, synthetic/mirror injections, and adapter agreement |
| `docs/development/testing/backend-test-inventory.md` | This reference |

```bash
# Gate commands (CI / local verification)
python3 tests/check_backend_test_accountability.py --strict --summary
python3 tests/check_storage_coverage.py --baseline tests/storage_coverage_baseline.json --strict --summary
python3 tests/check_storage_coverage.py --adapter-baseline

# Pytest suite
/Volumes/Data/sqr-work/venv/bin/pytest -v -p no:cacheprovider tests/test_backend_test_accountability.py

# Regenerate deterministically after intentionally adding/removing/porting gates or tests
python3 tests/check_backend_test_accountability.py --write-ledger
python3 tests/check_storage_coverage.py --write-baseline
```

Checker flags:
- `--repo-root PATH` (default: parent of `tests/`) — repository to audit.
- `--ledger PATH` (default: `<repo-root>/tests/backend-test-ledger.tsv`) — override ledger location.
- `--strict` — fail on all integrity errors (undocumented gates, stale/dangling rows,
  target mismatch, missing `[gates:N]` count tags, `tests/INDEX.md` drift) and hygiene
  warnings (non-canonical sort order).
- `--summary` — print human- and machine-parseable `key: value` summary lines.
- `--json` — emit the full audit result (including per-target silent-skip breakdown) as JSON.
- `--write-ledger` — regenerate ledger rows deterministically from `Cargo.toml` and
  current `tests/**/*.rs` gates (sorted by `(path, gate_scope, target)`), then audit.
  Always review the diff: regenerating is how a deliberate change records its new
  baseline, never a substitute for reviewing why a gate appeared.

---

## 2. What Is Accounted (1-to-1 Rules)

Every run checks four sets for exact equality with the ledger:

1. **All 45 `Cargo.toml` `[[test]]` targets** — each has exactly one `gate_scope=target`
   row whose `path` equals the target's `Cargo.toml` entry `path` and whose `gate_expr`
   records either `required-features` or any crate-level `#![cfg(feature = "storage-redb")]`
   gate (`30` `redb-covered`, `2` `redb-only` [`sqr67_repo_v2_barrier_test`,
   `sqr443_reflog_barrier_test`], `13` `feature-gated-ci`). `tests/INDEX.md` target names
   must match the `Cargo.toml` `[[test]]` name set 1-to-1 in both directions (no
   unindexed targets, no dangling index rows).
2. **All 101 `.rs` files under `tests/` referencing `storage-sqlite`** — every `.rs` file
   under `tests/` is scanned with a comment-, string-, and char-literal-aware lexer
   (raw strings `r#"..."#` included, so the `#[cfg]` snippets inside the AST audit
   fixture strings in `tests/storage_concurrency_stress_test.rs` are *not* mistaken
   for real attributes). Files are ledgered if they contain:
   - any real `#[cfg(...)]` or `#[cfg_attr(...)]` attribute mentioning `storage-sqlite`
     (97 files, 978 real attributes: 977 `cfg` + 1 `cfg_attr`), or
   - a runtime `cfg!(feature = "storage-sqlite")` branch (4 files:
     `tests/command/fixture_cache.rs`, `tests/command/init_test.rs`,
     `tests/command/sqr29_channel_test.rs`, and `tests/sqr29_channel_truth_table_test.rs`).
3. **Module-tree target ownership** — the checker walks `mod foo;`, inline
   `mod foo { ... }`, and `#[path = "..."]` declarations from each `[[test]]` root to
   compute the exact set of Cargo target names compiling each gated file. Every file
   row lists that set in `target` (comma-separated); stale or incomplete target
   mappings fail `--strict`.
4. **Exact gate fingerprint per file** — each file row's `gate_scope` (`file`, `module`,
   `item`, or `runtime-cfg`), sorted normalized `gate_expr` predicate set, and
   `[gates:N]` count tag in `rationale` must match the file's current contents.
   Adding even one more `#[cfg(feature = "storage-sqlite")]` with an *identical*
   predicate changes `N` and fails the audit. Removing a file's last gate while its
   row remains fails as a `dangling ledger entry`.

### `gate_scope` values

| `gate_scope` | Meaning | Row count |
|---|---|---:|
| `file` | File-level `#![cfg(...storage-sqlite...)]` | 19 |
| `module` | Module-level `#[cfg(...storage-sqlite...)] mod ...` present (may also have item gates) | 2 |
| `item` | Item / import / function-level `#[cfg]` or `#[cfg_attr]` only | 76 |
| `runtime-cfg` | No `#[cfg]` gates; runtime `cfg!(...)` selection only | 4 |
| `target` | `[[test]]` target row (not a file gate row) | 45 |

---

## 3. Reconciliation with `SQR-01` (`w1-sqr01.md`)

`SQR-01` reported 981 `storage-sqlite` `cfg` lines across 97 files, split into
19 file-level files, 4 module-level gates, and "76 additional" item/import-level files.
The checker reproduces every figure with zero discrepancies and explains the small
counting differences transparently:

| Metric | `SQR-01` figure | Checker figure | Explanation |
|---|---:|---:|---|
| Lines containing `#[cfg...]` + `storage-sqlite` | 981 | 978 real attributes (+3 non-code) | 978 real `#[cfg]`/`#[cfg_attr]` attributes (977 `cfg` + 1 `cfg_attr`); plus 2 `#[cfg]` strings inside an `r#"..."#` AST fixture and 1 doc-comment backtick line in `tests/storage_concurrency_stress_test.rs` (lines 2833, 2839, 1180) = 981 text lines |
| Unique files with `#[cfg]`/`#[cfg_attr]` gates | 97 | **97** | Identical set |
| File-level `#![cfg(...)]` files | 19 | **19** | Identical set; all 19 compile to 0 tests under pure `storage-redb,storage-queue` |
| Module-level gates | 4 | **4** | Identical 4 gates in **2** files: `tests/command/mod.rs` (1) and `tests/storage_concurrency_stress_test.rs` (3) |
| Additional item/import-level files | 76 | **76** | 78 distinct files contain item-level gates; subtracting the **2** module-gate files (which also contain item gates) gives `78 - 2 = 76` additional files |
| SQR-01 sum `19 + 4 + 76` | 99 | **99** (+2 Wave 1 runtime-cfg = **101** total file rows) | 19 (file-only) + 2 (module-gate files) + 76 (item-only) = 97 unique `cfg` files; SQR-01's additive 99 matched the 97 cfg files + the initial **2** runtime `cfg!`-only files; Wave 1 adds 2 `runtime-cfg` truth-table/channel files (`tests/sqr29_channel_truth_table_test.rs`, `tests/command/sqr29_channel_test.rs`) = **101** total file rows |

All **101** `storage-sqlite`-referencing files and **45** Cargo targets have ledger rows (**146** total data rows), and all **13,687** discovered tests across the 45 targets (including **516** concrete macro-expanded tests and `0` `$` macro template placeholders) are frozen in `tests/storage_coverage_baseline.json` (`schema = libra.storage-coverage-baseline.v2`; `12,718` ungated, `902` `sqlite-only`, `57` `redb-only`, `10` `dual-only`, `0` `unreachable`; runnable `sqlite=13,330`, `redb=12,494`, `dual=13,393`); **0** undocumented gates, **0** stale/dangling rows, **0** missing target rows, and **0** adapter errors (`2,105` predicates across `773` pure storage tests checked; live `nextest` manifests reconciled cleanly across SQLite `15,525`, Redb+queue `14,698`, and dual+queue `15,610`).

---

## 4. Categories, Dispositions, and Ownership

Allowed `category` values (enforced by the checker):
- `needs-redb-port` — business or command coverage that currently disappears (fully or
  partially) under pure `storage-redb,storage-queue` and must be ported or un-gated.
- `sqlite-only-legacy` — tests of SQLite-specific physical schema/bootstrap/SQL contracts
  (currently 5 files: `db_migration_test.rs`, `schema_upgrade_test.rs`,
  `util_regression_test.rs`, `worktree_doctor_test.rs`, `global_config_schema_future_test.rs`).
  Disposition: `retire-with-sqlite-after-equivalence` in Wave 6 once equivalent Redb
  schema/boot guards exist.
- `redb-covered` — default-feature targets running on Redb CI today (30 targets),
  files with explicit `#[cfg(not(feature = "storage-sqlite"))]` Redb fallback branches
  (9 files), or runtime-`cfg!`-only references (4 files).
- `redb-only` — default-feature targets whose root file carries crate-level
  `#![cfg(feature = "storage-redb")]` (`2` targets: `sqr67_repo_v2_barrier_test`,
  `sqr443_reflog_barrier_test`); they compile `0` tests under pure `storage-sqlite`
  and run in the `storage-redb,storage-queue` partition lane.
- `cross-backend-equivalence` — tests requiring both `storage-sqlite` and `storage-redb`
  (`tests/storage_concurrency_stress_test.rs`, `all(sqlite, redb)` modules). These only
  run in the dual-feature CI steps in `.github/workflows/base.yml` (lines 1135–1138),
  not in single-backend shards.
- `feature-gated-ci` — `[[test]]` targets with non-empty `required-features` (13 targets:
  4 `test-live-agent` targets, 3 `test-network` targets, 3 `test-upgrade` targets,
  1 `fastcdc` (`media_fastcdc_test`), 1 `otlp` (`otlp_telemetry`), and 1 `keyring`
  (`auth_keyring_backend`)). They are excluded from *both*
  default-feature `compat-offline-core` (`storage-sqlite`) and `compat-redb-queue`
  (`storage-redb,storage-queue`) lanes unless their feature is enabled.
- `excluded-external-sqlite` — reserved for out-of-scope external SQLite consumers
  (`libvault` `vault.db`, Hermes observer `state.db`, Codex provider index, Cloudflare D1)
  if a future test gate references them without testing Libra's repository/capture DB.

### Current Wave 1 category distribution (101 file rows + 45 target rows)

| Category | File rows | Target rows | Notes |
|---|---:|---:|---|
| `needs-redb-port` | **82** | 0 | 14 `file`-scope, 1 `module`-scope (`command/mod.rs`), 67 `item`-scope |
| `sqlite-only-legacy` | **5** | 0 | Retire/re-scope by Wave 6 after Redb schema equivalence |
| `redb-covered` | **13** | **30** | 30 default targets + 9 cfg-branch files + 4 runtime-`cfg!` files |
| `redb-only` | 0 | **2** | Crate-level `#![cfg(feature = "storage-redb")]` targets (`sqr67_repo_v2_barrier_test`, `sqr443_reflog_barrier_test`) |
| `cross-backend-equivalence` | **1** | 0 | Dual-feature stress suite |
| `feature-gated-ci` | 0 | **13** | Non-default `required-features` |
| **Total** | **101** | **45** | **146** data rows |

---

## 5. Silent-Skip Summary Under Pure Redb (`--no-default-features --features storage-redb,storage-queue`)

In `.github/workflows/base.yml`:
- `test-p1` … `test-p5` + `test` (`compat-offline-core-1/6`..`6/6`) run
  `cargo nextest run --no-default-features --features storage-sqlite --all`.
- `compat-redb-queue-p1` … `p5` + `compat-redb-queue` run
  `cargo nextest run --no-default-features --features storage-redb,storage-queue --all`
  (partition `count:6/6` on `compat-redb-queue`). They use `--no-tests=fail` on
  `cargo nextest` invocations (`--no-tests=fail` appears on the targeted steps at
  lines 1133–1158; the main partitioned steps run without `--no-tests=fail` but only
  fail when a *partition* has zero tests, not when individual suites lose tests).

Under pure `storage-redb,storage-queue`:
- **0** default-feature targets compile to zero tests (all 32 still compile non-zero tests).
- Conversely, under pure `storage-sqlite`, **3** default-feature targets compile `0` tests
  (`sqr443_reflog_barrier_test`, `sqr67_repo_v2_barrier_test`, `storage_concurrency_stress_test`;
  `estimated_test_fns_skipped_across_targets_sqlite_lane: 71`), because the first two are
  `redb-only` crate gates and the third is dual-feature only.
- **13** targets are excluded before compilation by `required-features` (listed above);
  of these, `otlp_telemetry` and `auth_keyring_backend` have explicit SQLite feature-on
  CI steps (`base.yml:665,675`), `keyring` also runs in the Redb matrix (`base.yml:1148`),
  and the other feature-gated targets (`test-live-agent`, `test-upgrade`, `test-network`,
  `fastcdc`) have no dedicated run step in either partition lane (the 3 `test-upgrade`
  targets only run on the SQLite `test-p5` upgrade step, `base.yml:687`).
- **19** file-level gated modules silently contribute **0 tests** (6 in `agent_ai_suite`,
  11 in `command_test`, 1 in `storage_core_suite`, 1 in `compat_suite`).
- **4** module-level gates silently remove their submodules (1 `snapshot_selftest` in
  `command_test`, 3 dual-feature modules in `storage_concurrency_stress_test` — the latter
  intentionally run only in the dual-feature steps).
- **9** default targets suffer partial silent skips (static `#[test]`/`#[tokio::test]`
  attribute counts inside cfg-disabled spans, summed per target module tree):

| Target | Est. skipped `#[test]` fns / total in module tree | Skip % | File-level gated modules excluded |
|---|---:|---:|---:|
| `agent_ai_suite` | 367 / 1010 | 36.34% | 6 |
| `agent_mcp_suite` | 2 / 413 | 0.48% | 0 |
| `command_test` | 241 / 9979 | 2.42% | 11 |
| `compat_suite` | 67 / 883 | 7.59% | 1 |
| `managed_cloud_restore` | 19 / 33 | 57.58% | 0 |
| `managed_cloud_snapshot` | 15 / 26 | 57.69% | 0 |
| `managed_cloud_sync` | 14 / 20 | 70.00% | 0 |
| `storage_concurrency_stress_test` | 10 / 14 | 71.43% | 0 |
| `storage_core_suite` | 179 / 244 | 73.36% | 1 |

(`estimated_test_fns_skipped_across_targets: 914` is the static sum across target module
trees using raw AST module-tree `#[test]` function counts — e.g. `command_test`: `9,979`,
`compat_suite`: `883`, `agent_mcp_suite`: `413` — including `macro_rules!` templates and
`#[ignore]` cases; by contrast, `tests/storage_coverage_baseline.json` [`libra.storage-coverage-baseline.v2`]
expands `macro_rules!` definitions into concrete module-qualified `test_path` identities across
**45** targets / **13,687** tests / `293` ignored / runnable `sqlite=13,330`, `redb=12,494`,
`dual=13,393` [`command_test`: `10,463`, `compat_suite`: `882`]. Per-test discovery + deletion
detection is enforced by `tests/check_storage_coverage.py --strict`, and runtime observation
receipts come from `cargo nextest` runs.)

---

## 6. Wave 2..6 Burn-Down Plan to `needs-redb-port = 0`

Each card/wave that removes or ports a `needs-redb-port` gate updates the source and
re-runs `--write-ledger` + `--strict --summary` in the same change. **The checker
forbids silent backsliding:** any *new* undocumented `storage-sqlite` gate fails CI
immediately, so `needs-redb-port` can only shrink monotonically once Wave 1 starts.

| Wave | Domain scope for `needs-redb-port` | Starting files | Target end state |
|---|---|---:|---|
| **Wave 2** | Agent / AI capture, checkpoints, lifecycle, redaction, sessions, memory tests (`tests/agent_*`, `tests/memory_*`, `tests/command/agent_*` not in Wave 4 schema guards) | **33** | 0 in scope; remove positive `storage-sqlite` cfg gates where backend-neutral, or add `storage-redb` branches and cross-backend assertions |
| **Wave 3** | Cloud sync/snapshot/restore, managed cloud, push/cloud command tests | **3** | 0 in scope; run managed-cloud and cloud tests against Redb repos |
| **Wave 4** | Core CLI command regression (`tests/command/*_test.rs` for log, tag, branch, push, restore, commit, worktree, status, show, etc., `tests/command/mod.rs`) | **44** | 0 in scope; un-gate shared command tests and port snapshot fixtures |
| **Wave 5** | Cross-command `tests/compat/*` and operation / remaining suites | **2** | 0 `needs-redb-port` remaining in the ledger |
| **Wave 6** | Final retirement & closeout: review `sqlite-only-legacy` (5 files) against `libra-migrate` / Redb schema guards, mark retire-with-sqlite only after Redb equivalents exist; keep `cross-backend-equivalence` in dual-feature CI | 0 remaining `needs-redb-port` | `needs-redb-port == 0` verified by `python3 tests/check_backend_test_accountability.py --strict --summary` |

Rules for future cards:
1. Do **not** delete a failing test's assertions to shrink the ledger. Un-gating must
   keep the original business assertion on `storage-redb` (or split a physical-format
   assertion into a clearly scoped `#[cfg(feature = "storage-sqlite")]` helper plus an
   equivalent Redb assertion).
2. Removing a file's last gate requires removing its file ledger row via
   `--write-ledger` (otherwise the checker reports a `dangling ledger entry`).
3. Adding or changing a gate on a ported file updates its `[gates:N]` tag and
   `gate_expr` via `--write-ledger` in the same commit; `category` and `owner_wave`
   should then be moved to `redb-covered` / `Wave 1` or the owning wave as appropriate.
4. `tests/INDEX.md` and `Cargo.toml` `[[test]]` stanzas stay 1-to-1; new integration
   targets require both an `INDEX.md` row and a `gate_scope=target` ledger row.
