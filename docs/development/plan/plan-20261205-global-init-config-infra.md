# Global CLI, Init, Config, Status, Tracing, Aliases, Extensions & Cloud Infra — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（18 个）：`#550`、`#557`、`#611`、`#638`、`#647`、`#663`、`#686`、`#717`、`#801`、`#817`、`#834`、`#875`、`#942`、`#944`、`#945`、`#948`、`#987`、`#1014`。
> **当前状态（2026-12-08 Wave AH）**：**18/18 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

Global CLI, Init, Config, Status, Tracing, Aliases, Extensions & Cloud Infra (`plan-20261205-global-init-config-infra.md`) spans 18 open GitHub issues (#550, #557, #611, #638, #647, #663, #686, #717, #801, #817, #834, #875, #942, #944, #945, #948, #987, #1014) inspected directly against `/mnt/data/libra` (`main@bf950be`). Although Waves H–Z landed major infrastructure (global `-C`/`-c`/`--git-dir`/`--work-tree`/`--bare` parsing, `LIBRA_TRACE`/`GIT_TRACE` sinks, plain aliases, static symlink `symlink_metadata`, `status -v`, `config --default` & dash-values, `init --template` missing warning, and short SQLite busy retries), direct source inspection confirms: (a) 3 cards (`GIC-08` #717, `GIC-10` #817, `GIC-18` #1014) have their core code already landed and are `verify_and_test` cards needing missing end-to-end regression tests and historical deferral closures (`DEFER-PM-03`, `DEFER-I817-06`/`DEFER-DIFF-12`, `GII-21` AC5-AC8/`DEFER-IN-02`); (b) 1 card (`GIC-05` #647) is a `benchmark_or_analysis` closeout for `SP-09` unchecked AC2/AC3/AC5/VER2; (c) 14 cards have concrete remaining `implementation` gaps on `bf950be` — notably P0 config cascade gaps (`GIC-02` #557 `includeIf.onbranch`, `trailer.*`, `diff.indentHeuristic`, `core.quotePath` in diff, `DEFER-CFG-01/02`), P0 repository format/extensions gaps (`GIC-16` #948 `init` writing v0 without `extensions.objectformat` on sha256 + `config` missing write validation), and P0 cloud/storage busy diagnostics (`GIC-12` #875 `LIBRA_STORAGE_TYPE` misdiagnostic past 5s budget, `fetch` DB-error swallowing, non-cloud stderr drain warnings, and skipped `GII-15` + `TC-2987` tests). In addition, code inspection caught two positive already-landed facts beyond historical audit notes: the renamed-binary helper bug in `#611` (`GIC-03`) is already fixed via `CLI_ENTRYPOINT_REGISTERED` + `tests/release_binary_name_test.rs`, and `merge.rs:5006-5014` already records unmerged index stages 1/2/3 (`TC-2773` in `GIC-04`), while `revert.rs:1120` still uses stage-0 marker blobs (`TC-2804`). Every card enforces SQLite + pure-Redb (`--no-default-features --features storage-redb,storage-queue`) dual-backend parity and `COMPATIBILITY.md` + `../libra-backend` docs synchronization.

- **建议波次顺序**：Execute in 4 cleanly serialized waves (acyclic DAG, max depth 2) to avoid write-set collisions on `src/cli.rs`, `src/command/init.rs`, `src/command/config.rs`, `src/command/status/*`, and `crates/libra-core/src/utils/util.rs`:

- **Wave 1 (P0 Core Infrastructure & Quick Verify-and-Test Wins — run independent lanes in parallel):**
  - `GIC-12` (#875, P0 — `client_storage.rs`, `fetch.rs`, `cli.rs` repair preflight) — eliminates intermittent flakiness before running broader suites.
  - `GIC-16` (#948, P0 — `init.rs` v1 + `extensions.objectformat`, `config.rs` write validation).
  - `GIC-02` (#557, P0 — `config.rs` `includeIf.onbranch`, `trailer.*`, `diff.indentHeuristic`, `core.quotePath`, `DEFER-CFG-01..04`).
  - `GIC-08` (#717, P1 `verify_and_test`), `GIC-10` (#817, P1 `verify_and_test`), `GIC-18` (#1014, P1 `verify_and_test`) — zero-dependency fast closures that also unblock `GIC-01`.

- **Wave 2 (P1 Discovery, Global Options, Aliases, Trace, Templates & Diff/Status Plumbing):**
  - `GIC-17` (#987, P1 — shared effective-bare/worktree helper for `GIT_WORK_TREE` over `core.bare=true` in `util.rs`, `reset.rs`, `status.rs`, `rev_parse.rs`).
  - `GIC-06` (#663, P1 — `LIBRA_TRACE`/`GIT_TRACE` args + `exec`/`run_command` + `t3701` tests).
  - `GIC-11` (#834, P1 — `diff --stat` skipping textconv + `GII-10` closeout).
  - `GIC-13` (#942, P1 — `clone --template=`).
  - `GIC-15` (#945, P1 — `!<shell>` aliases + Git-layout `[alias]` fallback).
  - `GIC-05` (#647, P2 `benchmark_or_analysis` — `SP-09` AC2/AC3/AC5/VER2 closeout; running in Wave 2 unblocks `GIC-04`).

- **Wave 3 (Dependent P1 Cards — serialized on Wave 1/2 shared helpers):**
  - `GIC-14` (#944, P1, depends on `GIC-17` — enforce global `--bare` across all worktree-requiring commands using `GIC-17`'s shared helper).
  - `GIC-09` (#801, P1, depends on `GIC-17` — bare-repo `info/attributes` in `archive` + `--attr-source`).
  - `GIC-07` (#686, P1, depends on `GIC-02` — `branch -d` bisect-in-use guard across SQLite/Redb + `DEFER-BR-02` + comment boundary reconciliation).
  - `GIC-01` (#550, P1, depends on `GIC-16`, `GIC-18` — `init --ref-format=` / `GIT_DEFAULT_REF_FORMAT`, `snapshot.rs` `DEFER-IN-01` no-follow hardening, `IN-02..IN-07` + `CLOSE-550`).
  - `GIC-04` (#638, P1, depends on `GIC-02`, `GIC-05` — `status` `-M=`, glued `-u`, `--ignore-submodules`, porcelain v2 header order, `revert` unmerged stages + meta closure).

- **Wave 4 (P2 Performance & Final Full-Suite Gate):**
  - `GIC-03` (#611, P2 — `verify_fetched_object` in-place hashing, `add` per-command ignore/path/pool opts, `benchmark/run.sh` `inherit_errexit` + `--object-format` + `add_all` + paired release measurements).
  - Final dual-backend closeout gate (`cargo +nightly fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, dual-env SQLite + pure-Redb `cargo nextest run --all`, and `../libra-backend` `sync-libra-command-docs.py` + `pnpm typecheck`/`build`).

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `GIC-01` | `#550` | `P1` | `implementation` | GIC-16, GIC-18 | `done / locally-accepted` | init: finalize --ref-format / GIT_DEFAULT_REF_FORMAT contract, snapshot DEFER-IN-01 no-follow hardening, and #550 IN-02..IN-07 closeout |
| `GIC-02` | `#557` | `P0` | `implementation` | - | `done / locally-accepted` | global -c: wire includeIf.onbranch, trailer.*, diff.indentHeuristic, core.quotePath, remaining DEFER-CFG-01..04 readers, and close #557 |
| `GIC-03` | `#611` | `P2` | `implementation` | - | `done / locally-accepted` | perf(add/fsck/bench): in-place verify_fetched_object hashing, add batch ignore/path/pool opts, and benchmark/run.sh inherit_errexit + add_all + --object-format |
| `GIC-04` | `#638` | `P1` | `implementation` | GIC-02, GIC-05 | `done / locally-accepted` | status: fix -M=<score>, glued-only -u, --ignore-submodules, porcelain=v2 header order, revert unmerged stages, and close #638 meta issue |
| `GIC-05` | `#647` | `P2` | `benchmark_or_analysis` | - | `done / locally-accepted` | SP-09 closeout: finish AC2 semantic matrix, AC3 hotspot review, AC5 dual-backend full-suite gate, and VER2 audit for #647 |
| `GIC-06` | `#663` | `P1` | `implementation` | - | `done / locally-accepted` | trace: emit command args and exec/run_command lines in LIBRA_TRACE/GIT_TRACE, inherit across children, and verify t3701 TC-0038..0042 |
| `GIC-07` | `#686` | `P1` | `implementation` | GIC-02 | `done / locally-accepted` | global -C & branch -d: guard bisect-in-use branches across SQLite/Redb (TC-0233), verify t3200 DEFER-BR-02, and reconcile #686 comment boundaries |
| `GIC-08` | `#717` | `P1` | `verify_and_test` | - | `done / locally-accepted` | config --default & checkout --orphan: verify full t2017#6 (TC-0357) flow on SQLite/Redb and close DEFER-PM-03 + #717 |
| `GIC-09` | `#801` | `P1` | `implementation` | GIC-17 | `done / locally-accepted` | global --git-dir/--work-tree: support bare-repo info/attributes in archive (DEFER-AR-15 / TC-0146) and --attr-source (TC-1065) |
| `GIC-10` | `#817` | `P1` | `verify_and_test` | - | `done / locally-accepted` | config dash-values & diff --check: verify negated core.whitespace rules (TC-1106/1108/1110/1116) and close DEFER-I817-06/DEFER-DIFF-12 |
| `GIC-11` | `#834` | `P1` | `implementation` | - | `done / locally-accepted` | diff & status -v: skip textconv on --stat-only diffs (t4030#18 / TC-1173) and finish GII-10 verification for #834 |
| `GIC-12` | `#875` | `P0` | `implementation` | - | `done / locally-accepted` | storage/cloud-index: fix LIBRA_STORAGE_TYPE misdiagnostic past busy budget, stop fetch DB-error swallowing, silence non-cloud stderr drain warnings, and land GII-15 + TC-2987 tests |
| `GIC-13` | `#942` | `P1` | `implementation` | - | `done / locally-accepted` | clone --template: add --template=<dir> forwarding to internal init (Comment #1 / TC-3565) and close #942 |
| `GIC-14` | `#944` | `P1` | `implementation` | GIC-17 | `done / locally-accepted` | global --bare: enforce worktree-required refusal across all commands (AC3), verify config immutability (AC6), and close #944 |
| `GIC-15` | `#945` | `P1` | `implementation` | - | `done / locally-accepted` | aliases: implement !<shell> alias execution (DEFER-GII-01) and Git-layout [alias] config fallback (TC-1697 / TC-2378) for #945 |
| `GIC-16` | `#948` | `P0` | `implementation` | - | `done / locally-accepted` | init/config: write repositoryformatversion=1 + extensions.objectformat for non-sha1 repos and validate extensions.* on config write (#948 / TC-1706) |
| `GIC-17` | `#987` | `P1` | `implementation` | - | `done / locally-accepted` | GIT_DIR/GIT_WORK_TREE: honor explicit worktree override over core.bare=true in reset/status/rev-parse (TC-2569) and close #987 |
| `GIC-18` | `#1014` | `P1` | `verify_and_test` | - | `done / locally-accepted` | symlinks: fix leading-symlink ELOOP in status/add/reset, verify t6415#23 dir-to-symlink merge (TC-1931), full ScanResult unit tests, and 5-cmd loop matrix (GII-21 AC5-AC8 / #1014) |

## 任务卡明细

### [GIC-01] Issue #550: init: finalize --ref-format / GIT_DEFAULT_REF_FORMAT contract, snapshot DEFER-IN-01 no-follow hardening, and #550 IN-02..IN-07 closeout

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GIC-16`, `GIC-18`
- **基线现状（`bf950be`）**：Partial. Wave Q2 `IN-01` landed static symlink-loop/dangling-symlink `symlink_metadata` fixes in `crates/libra-core/src/internal/operation/snapshot.rs:753-795` (with `in01_*` tests in `snapshot.rs:1619-1717`, `tests/command/add_test.rs:6876-7008`, `tests/command/init_test.rs:3905`), Wave P4 `issues/473.md` landed empty `--template=`/`--shared`/template+object-format cascades/`gitdir:` conversion, and Wave H4 `issues/487.md` landed conversion rollback. Still missing on `bf950be`: (1) `src/command/init.rs:2070-2087` (`resolve_ref_format`) ignores `GIT_DEFAULT_REF_FORMAT`, rejects empty `--ref-format=` as `unknown ref format ''`, hardcodes stale `'Libra refs live in SQLite'` wording on Redb, and refuses `--ref-format=files|reftable` (exit 129, `DEFER-02`/`IN-19`); (2) `crates/libra-core/src/internal/operation/snapshot.rs:666-795,1071-1100` still leaves `DEFER-IN-01` open (`read_stable_file` does `symlink_metadata` then pathname `fs::read` without pinned parent-dir fd / `O_NOFOLLOW`, and `tree_from_working_copy` re-stats untracked mode separately); (3) `issues/550.md` `IN-02..IN-07`, `CLOSE-550`, `DEFER-IN-02` (`TC-1931`/`TC-2769`), and `DEFER-IN-03` (Windows reparse points) remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & comment #1: `--ref-format= overrides GIT_DEFAULT_REF_FORMAT` (TC-1709) and `--ref-format=files overrides GIT_DEFAULT_REF_FORMAT` (TC-1708) remain refused (exit 129) under `issues/473.md` IN-19/DEFER-02 without honoring `GIT_DEFAULT_REF_FORMAT` or empty `--ref-format=` override semantics.
  - Body: 36 upstream `git init` FAILs from 0.23.49 were never authoritatively enumerated/reconciled (`issues/550.md` `IN-03` pending/blocked).
  - Comment #1: `allow deleting a ref using --delete` (`TC-2187`, noted in `issues/550.md:38` as blocked by `.git/hooks` D-layout) with audit cards `IN-06`/`IN-07` still pending.
  - Historical card deferrals (`issues/550.md`): `IN-02`, `IN-03`, `IN-04`, `IN-05`, `IN-06`, `IN-07`, `CLOSE-550` pending; `DEFER-IN-01` (parent-dir fd/no-follow, race/ABA), `DEFER-IN-02` (dir-vs-symlink & TC-1931/TC-2769), `DEFER-IN-03` (Windows reparse points); `issues/473.md` `DEFER-02`/`IN-19`.
- **目标文件与锚点**：
  - `src/command/init.rs:2068-2088`
  - `crates/libra-core/src/internal/operation/snapshot.rs:640-800`
  - `crates/libra-core/src/internal/operation/snapshot.rs:1070-1120`
  - `crates/libra-core/src/utils/beneath.rs`
  - `tests/command/init_test.rs`
  - `tests/command/add_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/init.md`
  - `docs/development/plan/issues/550.md`
  - `docs/development/plan/plan-status.md`
- **实施步骤**：
  1. Update `src/command/init.rs:2070-2087` (`resolve_ref_format`) to consult `GIT_DEFAULT_REF_FORMAT` when `--ref-format` is absent, treat empty `--ref-format=` as overriding `GIT_DEFAULT_REF_FORMAT` back to Libra's default (`RefFormat::Strict`), remove stale `'SQLite'`-only wording from the D25 refusal message for `files`/`reftable` (reflecting SQLite/Redb database-backed refs), and confirm exact exit-code/diagnostic classification in `COMPATIBILITY.md` and `docs/commands/init.md`.
  2. Harden `crates/libra-core/src/internal/operation/snapshot.rs:666-795,1071-1100` (`DEFER-IN-01`) by reusing `crates/libra-core/src/utils/beneath.rs` pinned parent-directory descriptor + `O_NOFOLLOW` reads in `read_stable_file` and carrying the observed file mode alongside the persisted OID into `tree_from_working_copy` so type, content, OID, and tree mode cannot diverge across a symlink replacement race.
  3. Add deterministic Unix unit tests in `crates/libra-core/src/internal/operation/snapshot.rs` for parent-component symlink replacement rejection (`DEFER-IN-01`), plus CLI tests in `tests/command/init_test.rs` covering `GIT_DEFAULT_REF_FORMAT` + `--ref-format=` override precedence, D25 `files`/`reftable` refusal wording, and `update-ref --delete` / `init --template=` parity (`TC-2187` functional behavior vs `.git/hooks` D-layout boundary).
  4. Complete `issues/550.md` audit cards `IN-02`..`IN-07` and `CLOSE-550` (linking `GIC-18` for `DEFER-IN-02`, explicitly documenting `DEFER-IN-03` Windows reparse-point scope and the 0.23.49 36-TC historical manifest reconciliation), update `docs/development/plan/plan-status.md`, and sync `docs/commands/init.md` + `../libra-backend` via `python3 scripts/sync-libra-command-docs.py --libra-root ../libra --write --only init`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra init --ref-format=` honors empty override semantics (or falls back to `GIT_DEFAULT_REF_FORMAT` / built-in default without bogus `unknown ref format ''` error), while `--ref-format=files` and `--ref-format=reftable` either document the intentional D25 refusal accurately for both SQLite and Redb (removing stale 'Libra refs live in SQLite' prose) or honor `GIT_DEFAULT_REF_FORMAT` override precedence consistently; TC-1708 and TC-1709 behaviors are explicitly verified and documented in `COMPATIBILITY.md` and `docs/commands/init.md`.
  - [x] AC2: `crates/libra-core/src/internal/operation/snapshot.rs` (`read_stable_file`, `persist_files`, `tree_from_working_copy`) closes `DEFER-IN-01` by pinning parent directories via no-follow `beneath` helpers on Unix so symlink-to-file/file-to-symlink replacement races cannot follow outside the worktree, and binds observed entry kind/mode/OID from a single observation.
  - [x] AC3: `issues/550.md` pending audit cards `IN-02`..`IN-07` and `CLOSE-550` are reconciled in-repo: `TC-2187` (`allow deleting a ref using --delete`, `.git/hooks` D-layout boundary), `TC-3626`, `DEFER-IN-02` (cross-verified with `GIC-18`), `DEFER-IN-03` (Windows reparse-point explicit platform boundary), and the 0.23.49 36-TC reconciliation note are recorded with verifiable evidence.
  - [x] AC4: Regression tests pass on both SQLite default and pure-Redb (`--no-default-features --features storage-redb,storage-queue`) backends, and `COMPATIBILITY.md`, `docs/commands/init.md`, `docs/development/plan/issues/550.md`, `docs/development/plan/plan-status.md`, and `../libra-backend` (`sync-libra-command-docs.py --only init`) stay in sync.
- **验证命令**：
  - `cargo nextest run -p libra-core --lib -E 'test(/internal::operation::snapshot::tests::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/internal::operation::snapshot::tests::/)'`
  - `cargo nextest run --test command_test -E 'test(/command::init_test::/) | test(/command::add_test::in01_/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::init_test::/) | test(/command::add_test::in01_/)'`
  - `cargo nextest run --test compat_matrix_alignment --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-02] Issue #557: global -c: wire includeIf.onbranch, trailer.*, diff.indentHeuristic, core.quotePath, remaining DEFER-CFG-01..04 readers, and close #557

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — bounded `-c include.path` & `includeIf.{onbranch,gitdir,gitdir/i}` (depth 10, cycle guard, 1 MiB cap, `TC-1703`), `DEFER-CFG-02` (`-c` cascade in `config --get-all/--get-regexp/--list`), `trailer.*` config (`TC-0971..0984`), `diff.indentHeuristic` default `true`, `core.quotePath`, `repack.writeBitmaps`, `status.displayCommentPrefix`, `core.logAllRefUpdates` + `branch --create-reflog`, `advice.amWorkDir`/`advice.mergeConflict`, and `transfer.hideRefs`; SQLite + pure-Redb green) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. All 32 local implementation cards in `issues/557.md` (`CO-01..CO-35`) plus `PL-02/03`, `CSR-19`, `DIFF-37/48`, and `FPG-31` landed root `-c <key>=<value>`, task-local isolation, shared cascade readers, `core.fileMode`, `checkout.defaultRemote`, `pull --ff-only`/`pull.rebase`, `commit.verbose`, `diff.srcPrefix`/`dstPrefix`/`external`, `format.from`, and `merge.log`. Still missing on `bf950be`: (1) `crates/libra-core/src/internal/config.rs:4751,4774,4811` explicitly rejects `-c include.*`/`includeIf.*` (`CO-14`/`DEFER-CFG-03`); (2) `crates/libra-core/src/internal/log/trailer.rs:32-35` omits all `trailer.*` config; (3) `src/command/diff.rs:6015,6024` hardcodes `quote_pathname(..., true)`; (4) `src/command/diff.rs:5065` ignores `diff.indentHeuristic` config and `src/command/blame.rs` + `src/command/diff_plumbing.rs` have zero `indentHeuristic` support; (5) `src/command/branch.rs` ignores runtime `-c core.logallrefupdates=false`; (6) `src/command/am.rs` lacks `advice.amWorkDir`/`advice.mergeConflict`; (7) `src/command/status/output.rs` lacks `status.displayCommentPrefix`; (8) `src/command/rev_parse.rs` lacks `transfer.hideRefs`; (9) `i18n.commitEncoding`/`logOutputEncoding`, `repack.writebitmaps` in `repack.rs`, `core.untrackedCache`, and `DEFER-CFG-02` (`-c` with `config --get-all/--get-regexp/--list/value-pattern/--file`) remain unimplemented; (10) `CO-04`/`CO-17`/`CLOSE-557` remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comments #2 & #36 (`TC-1703`, `t/t0001-init.sh#101,#102`): `-c includeIf.onbranch:<branch>.path=<path>` evaluation on re-init and `fatal: bad config line 1 in file <path>` on malformed included file (currently rejected by `CO-14` / `DEFER-CFG-03`).
  - Comment #4 (`TC-0118`, `t/t4254-am-corrupt.sh#2`): `advice.amWorkDir=false`/`advice.mergeConflict=false` not wired in `am.rs` and corrupt-patch `.git/rebase-apply` diagnostic layout gap.
  - Comment #5 (`TC-0216`, `t/t3200-branch.sh#12`): runtime `-c core.logallrefupdates=false` not wired in `branch.rs` with `branch --create-reflog`.
  - Comments #12-#25 (`TC-0971..TC-0984`, `t/t7502-commit-porcelain.sh#11..#24`): `commit --trailer` with `-c trailer.ifexists=*`, `trailer.where=*`, `trailer.ifmissing=*`, `trailer.separators`, `trailer.<token>.{key,ifexists,command}` unimplemented (`DEFER-CFG-01/04`).
  - Comment #26 (`TC-1164`, `t/t4012-diff-binary.sh#13`): `-c core.quotepath=false diff --cached --stat` — `src/command/diff.rs:6015,6024` still hardcodes `quote_pathname(..., true)`.
  - Comments #29-#34 (`TC-1270,1271,1277,1278,1281,1282`, `t/t4061-diff-indent.sh#3,#4,#14,#15,#20,#21`): `-c diff.indentHeuristic=true|false` on `diff`, `blame`, and `diff-tree` (`DEFER-CFG-01`).
  - Comment #38 (`TC-2531..2565` `i18n.commitEncoding`/`logOutputEncoding`, `TC-2739..2757` `core.untrackedCache`, `TC-2812..2813` `status.displayCommentPrefix`, `TC-3424` `repack.writebitmaps`, `TC-3459` `rev-parse` `transfer.hideRefs`) deferred under `DEFER-CFG-01/04` and `DEFER-RL-07`.
  - Historical card deferrals (`issues/557.md`): `DEFER-CFG-02` (`-c` with `config --get-all/--get-regexp/--list/value-pattern/--file`), plus pending `CO-17`, `CO-04`, and `CLOSE-557`.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/config.rs:4745-4835`
  - `src/command/config.rs:570-720`
  - `src/command/init.rs:905-925`
  - `crates/libra-core/src/internal/log/trailer.rs:1-120`
  - `src/command/commit.rs`
  - `src/command/diff.rs:5055-5075`
  - `src/command/diff.rs:6010-6030`
  - `src/command/diff_plumbing.rs`
  - `src/command/blame.rs`
  - `src/command/branch.rs:460-480`
  - `src/command/am.rs`
  - `src/command/status/output.rs`
  - `src/command/rev_parse.rs`
  - `src/command/repack.rs`
  - `src/command/reset.rs`
  - `tests/command/config_test.rs`
  - `tests/command/commit_test.rs`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/issues/557.md`
- **实施步骤**：
  1. Remove the `-c include.*`/`includeIf.*` hard refusal in `crates/libra-core/src/internal/config.rs:4751-4820` (`CO-14`/`DEFER-CFG-03`) and implement bounded conditional include evaluation (`include.path`, `includeIf.onbranch:<pattern>.path`, max include depth 10, cycle guard) in the shared cascaded config reader and `src/command/init.rs` re-init preflight, returning `fatal: bad config line <N> in file <path>` on malformed included files before any repo write.
  2. Extend `crates/libra-core/src/internal/log/trailer.rs` and `src/command/commit.rs` to read `trailer.ifexists`, `trailer.where`, `trailer.ifmissing`, `trailer.separators`, and per-token `trailer.<token>.{key,ifexists,ifmissing,where,command}` through the cascaded config reader (including `-c`), matching Git's `trailer.c` insertion, dedup, separator, and `$ARG` command expansion semantics (`TC-0971..0984`).
  3. Wire remaining `DEFER-CFG-01` config keys via the shared cascaded reader (SQLite + Redb): (a) `core.quotePath` in `src/command/diff.rs:6015-6024` and diff stat/patch formatters (`TC-1164`); (b) `diff.indentHeuristic` (default `true`, overridden by `--[no-]indent-heuristic`) in `src/command/diff.rs:5065`, `src/command/diff_plumbing.rs`, and `src/command/blame.rs` (`TC-1270..1282`); (c) `core.logallrefupdates` in `src/command/branch.rs` (`--create-reflog` & reflog creation/deletion, `TC-0216`); (d) `advice.amWorkDir`/`advice.mergeConflict` and `git diff header lacks filename information` corrupt-patch diagnostic in `src/command/am.rs` (`TC-0118`, noting `.git/rebase-apply` vs Libra layout in `COMPATIBILITY.md`); (e) `status.displayCommentPrefix` in `src/command/status/output.rs` (`TC-2812..2813`); (f) `transfer.hideRefs` / `--exclude-hidden=<section>` in `src/command/rev_parse.rs` reusing `src/command/rev_list_input.rs:448` (`TC-3459`); (g) `i18n.commitEncoding` / `i18n.logOutputEncoding` encoding header & transcoding in `commit.rs`/`log.rs`/`reset.rs` (`TC-2531..2565`); (h) `repack.writebitmaps` in `src/command/repack.rs` (`TC-3424`) and no-op acceptance + D-layout documentation of `core.untrackedCache` (`TC-2739..2757`).
  4. Close `DEFER-CFG-02` in `src/command/config.rs` so `-c` overrides surface consistently in `config --get-all`, `--get-regexp`, `--list`, `value-pattern`, and `--file` (respecting Git's `--file` scope rules) across both SQLite and Redb.
  5. Add focused regression tests for every scenario above in `tests/command/{config_test,init_test,commit_test,diff_test,diff_plumbing_test,blame_test,branch_test,am_test,status_test,rev_parse_test,reset_test,repack_test}.rs`, close `issues/557.md` (`CO-04`, `CO-17`, `CLOSE-557`), and sync `COMPATIBILITY.md` + `../libra-backend` command docs.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra -c includeIf.onbranch:<branch>.path=<path> init <repo>` evaluates the conditional include against the repository's branch on re-init: matching branch loads `<path>` and fails with `fatal: bad config line <N> in file <path>` (non-zero exit, zero repo mutation) on malformed syntax (`TC-1703` / `t0001#102`), while a non-matching branch skips `<path>` and succeeds (`t0001#101`); `include.path` from `-c` is honored safely with loop/depth guards.
  - [x] AC2: `commit --trailer` honors `-c` and persisted `trailer.ifexists` (`replace|add|donothing|addIfDifferent|addIfDifferentNeighbor`), `trailer.where` (`end|start|after|before`), `trailer.ifmissing` (`add|donothing`), `trailer.separators`, `trailer.<token>.key`, `trailer.<token>.ifexists`, and `trailer.<token>.command`, passing full equivalents of `t/t7502-commit-porcelain.sh#11..#24` (`TC-0971..TC-0984`).
  - [x] AC3: All remaining `DEFER-CFG-01` unwired `-c` readers work end-to-end: `core.quotePath=false` in `diff --cached --stat` (`TC-1164`), `diff.indentHeuristic=true|false` (with CLI `--[no-]indent-heuristic` override) across `diff`, `blame`, and `diff-tree` (`TC-1270,1271,1277,1278,1281,1282`), `core.logallrefupdates=false` with `branch --create-reflog` & `branch -d` (`TC-0216`), `advice.amWorkDir=false`/`advice.mergeConflict=false` + corrupt-patch diagnostic in `am` (`TC-0118`), `status.displayCommentPrefix=true|false` (`TC-2812..2813`), `transfer.hideRefs` / `--exclude-hidden` in `rev-parse` (`TC-3459`), `i18n.commitEncoding`/`i18n.logOutputEncoding` (`TC-2531..2565`), `repack.writebitmaps` (`TC-3424`), and `core.untrackedCache` accepted cleanly in `status` (`TC-2739..2757`, with `.git/tmp_index` D-layout documented).
  - [x] AC4: `DEFER-CFG-02` is closed: `-c <key>=<value>` composes properly with `config --get-all`, `--get-regexp`, `--list`, `value-pattern`, and `--file` (respecting `--file` isolation where Git excludes `-c` unless `--includes` / standard scope rules apply), on both SQLite and pure-Redb.
  - [x] AC5: `issues/557.md` `CO-04`, `CO-17`, and `CLOSE-557` are reconciled, `COMPATIBILITY.md` + command docs + `../libra-backend` docs are synchronized, and all targeted SQLite + pure-Redb nextest suites pass.
- **验证命令**：
  - `cargo nextest run -p libra-core --lib -E 'test(/internal::config::/) | test(/internal::log::trailer::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/internal::config::/) | test(/internal::log::trailer::/)'`
  - `cargo nextest run --test command_test -E 'test(/command::config_test::/) | test(/command::commit_test::/) | test(/command::diff_test::/) | test(/command::diff_plumbing_test::/) | test(/command::blame_test::/) | test(/command::branch_test::/) | test(/command::am_test::/) | test(/command::status_test::/) | test(/command::rev_parse_test::/) | test(/command::repack_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::config_test::/) | test(/command::commit_test::/) | test(/command::diff_test::/) | test(/command::diff_plumbing_test::/) | test(/command::blame_test::/) | test(/command::branch_test::/) | test(/command::am_test::/) | test(/command::status_test::/) | test(/command::rev_parse_test::/) | test(/command::repack_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-03] Issue #611: perf(add/fsck/bench): in-place verify_fetched_object hashing, add batch ignore/path/pool opts, and benchmark/run.sh inherit_errexit + add_all + --object-format

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial (some items already landed beyond the audit snapshot). Already landed on `bf950be`: `GII-16` (batched object-index replay in `add`), `GII-18` (`src/command/fsck.rs:3238` + `crates/libra-core/src/utils/object.rs:1066-1072` incremental in-place `git_object_hash_for_kind`), `crates/libra-core/src/utils/object.rs:852-876` (`validate_git_object_streaming_file` already streams header+chunks into `HashAlgorithm::new_for_kind`), AND the renamed-binary helper bug IS ALREADY FIXED via `CLI_ENTRYPOINT_REGISTERED` (`src/main.rs:596`, `crates/libra-core/src/internal/worktree_io/executor.rs:27-33,615-617`) and tested in `tests/release_binary_name_test.rs:29`. Still missing on `bf950be`: (1) `crates/libra-core/src/utils/storage/tiered.rs:40-79` (`verify_fetched_object`) still allocates a full `framed = Vec::with_capacity(...)` copy before hashing; (2) `crates/libra-core/src/utils/object.rs:630` still copies `buffer[header_end + 1..].to_vec()`; (3) `benchmark/run.sh:6-46` lacks `shopt -s inherit_errexit`, `--object-format`, and the `add_all` scenario; (4) `src/command/add.rs` still lacks per-command ignore-rule caching, single-pass path resolution, and blocking-pool reuse ('Where add spends the rest'), plus `GII-16` AC3 stats hook and release benchmarks were skipped.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Change 1 partial exclusion: `verify_fetched_object` (`crates/libra-core/src/utils/storage/tiered.rs:40-79`) still allocates/copies header+data into a framed `Vec`, and `decode_and_validate_object_buffer` still clones payload (streaming validator `validate_git_object_streaming_file` already hashes incrementally and just needs verification).
  - Body Change 3: `benchmark/run.sh` lacks `--object-format` flag and `add_all` scenario (explicitly Out of scope in `GII-16`).
  - Body 'Where add spends the rest': caching ignore rules per command, resolving paths once, and reusing blocking pool threads across files in `src/command/add.rs` (explicitly Out of scope in `GII-16`).
  - Body 'Two small things we met on the way': `benchmark/run.sh` missing `shopt -s inherit_errexit` (still unfixed); renamed-binary helper re-execution bug (`executor.rs:751`) is already fixed on `bf950be` via `CLI_ENTRYPOINT_REGISTERED` and needs explicit verification/attribution in closeout.
  - Historical card deviation: `GII-16` AC3 stats hook and paired release benchmarks were skipped.
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/storage/tiered.rs:40-80`
  - `crates/libra-core/src/utils/object.rs:607-644`
  - `crates/libra-core/src/utils/object.rs:809-884`
  - `src/command/add.rs`
  - `crates/libra-core/src/utils/util.rs`
  - `benchmark/run.sh:1-100`
  - `tests/command/add_test.rs`
  - `tests/release_binary_name_test.rs`
  - `docs/development/plan/plan-20261117-global-init-infra.md`
- **实施步骤**：
  1. Refactor `crates/libra-core/src/utils/storage/tiered.rs:40-79` (`verify_fetched_object`) to hash the `<type> <len>\0` header slice and `&data` slice incrementally in place (via `git_object_hash_for_kind` or direct `Sha1`/`Sha256`/`HashAlgorithm::new_for_kind(HashKind::Blake3)` updates) with zero `framed` buffer allocation; eliminate the extra payload `to_vec()` copy in `crates/libra-core/src/utils/object.rs:607-643` (`decode_and_validate_object_buffer`) using `buffer.drain(..=header_end)`.
  2. Update `benchmark/run.sh` to add `shopt -s inherit_errexit` at line 7 right after `set -euo pipefail`, add `--object-format <sha1|sha256|blake3>` (passed to `libra init --object-format=...` during fixture generation and recorded in result JSON), and add the `add_all` scenario (5,000 untracked ~10 KB files, timing `libra add .`).
  3. Optimize `src/command/add.rs` for batch `libra add .` ('Where add spends the rest'): open a single per-command ignore walk scope (`SecureIgnoreWalkRegistry` in `crates/libra-core/src/utils/util.rs`), hoist worktree root and path canonicalization out of the per-file loop so repeated `readlinkat`/`stat` probes are eliminated, and reuse the shared blocking/worktree-IO worker pool across files while preserving all ignore/symlink/repair-marker invariants (`#469` OI-04 alignment).
  4. Add unit/integration assertions for `verify_fetched_object` (SHA-1/SHA-256/BLAKE3), `GII-16` AC3 batch-replay counter verification, and re-verify `release_binary_name_test` (confirming the renamed-binary fix from #611); run paired `benchmark/run.sh --scenario add_all --scenario fsck_history --scenario status_dirty` for `--object-format sha1` and `--object-format blake3` and record measurements in `docs/development/plan/plan-20261117-global-init-infra.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `crates/libra-core/src/utils/storage/tiered.rs::verify_fetched_object` hashes header + payload in place without allocating a framed `Vec<u8>`, matching SHA-1, SHA-256, and BLAKE3 OIDs bit-for-bit; `decode_and_validate_object_buffer` avoids redundant payload copying and streaming validation (`validate_git_object_streaming_file`) is verified allocation-free for payload hashing.
  - [x] AC2: `benchmark/run.sh` enables `shopt -s inherit_errexit`, supports `--object-format <sha1|sha256|blake3>` (propagated to fixture `init`), and adds the `add_all` scenario (`libra add .` on `--file-count` untracked ~10 KB files) with clean `bash -n` and smoke execution.
  - [x] AC3: `libra add .` caches ignore rules per command invocation (reusing the walk-level ignore registry), resolves worktree/target paths once per batch, and reuses blocking/worker pool threads across files; paired release benchmarks (`add_all`, `fsck_history`, `status_dirty`) show measurable wall-time/syscall reduction on SHA-1 and BLAKE3 with zero correctness/fsck regressions and GII-16 AC3 batch-replay counter assertions green.
  - [x] AC4: Renamed-binary helper re-execution regression (`tests/release_binary_name_test.rs::renamed_release_binary_can_start_status_io_worker`) and all `add`/`fsck`/`tiered` tests pass on both SQLite and pure-Redb.
- **验证命令**：
  - `bash -n benchmark/run.sh`
  - `cargo nextest run -p libra-core --lib -E 'test(/utils::storage::tiered::/) | test(/utils::object::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/utils::storage::tiered::/) | test(/utils::object::/)'`
  - `cargo nextest run --test release_binary_name_test --test command_test -E 'test(/command::add_test::/) | test(/command::fsck_test::/) | test(/renamed_release_binary/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test release_binary_name_test --test command_test -E 'test(/command::add_test::/) | test(/command::fsck_test::/) | test(/renamed_release_binary/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-04] Issue #638: status: fix -M=<score>, glued-only -u, --ignore-submodules, porcelain=v2 header order, revert unmerged stages, and close #638 meta issue

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `status` `-M=<score>` incl. non-UTF-8 `OsStr`, glued-only `-u` `TC-3614`, `--ignore-submodules[=<when>]`, porcelain v2 `# branch.oid` first then `# branch.head` second + `# branch.ab +0 -0`/`+? -?`/`[different]` `TC-2734`, unmerged paths excluded from `staged.deleted` `TC-2773`, `revert` unmerged index stages 1/2/3 + `You are currently reverting commit <short-oid>.` status advisory `TC-2804`; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GIC-02`, `GIC-05`
- **基线现状（`bf950be`）**：Partial. Meta issue for `plan-20261028-status-performance.md`: `SP-00..SP-08` (incl. `SP-04` #643) are complete, and `src/command/merge.rs:5006-5014` + `src/command/status/output.rs:445,523` now record and render unmerged stages 1/2/3 on merge conflicts (`TC-2773` needs verification). Still missing on `bf950be`: (1) `src/command/status/input.rs:522-526` does not strip leading `=` from `-M=100%`/`-M=01%` (`TC-2815`/`2816`); (2) `src/command/status/input.rs:89-96` uses `num_args = 0..=1` on `-u`, swallowing space-separated pathspec `tracke` (`TC-3614`); (3) `src/command/status/output.rs:2499-2530` prints `# branch.head` before `# branch.oid`, and `src/command/clone.rs:2138` auto-creates untracked `.libraignore` (`TC-2734`); (4) `src/command/revert.rs:1120` still stores textual revert conflicts as stage-0 marker blobs and `src/command/status/scan.rs:25-27` emits `'revert in progress'` instead of `'You are currently reverting commit ...'` (`TC-2804`); (5) `--ignore-submodules` is absent from `src/command/status/input.rs` (`t7508` 11 cascade TCs); (6) child `#647` (`SP-09`) remains open (`GIC-05`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-2734`, `t7064-wtstatus-pv2.sh#20`): `# branch.oid` emitted after `# branch.head`, `# branch.ab` mismatch, and `clone` auto-creating untracked `.libraignore`.
  - Comment #1 (`TC-2773`, `t7512-status-help.sh#2`): verify `status --untracked-files=no` after merge conflict emits `Unmerged paths: both modified: main.txt` (not `deleted: main.txt`).
  - Comment #1 (`TC-2804`, `t7512-status-help.sh#39`): `revert` conflict stores stage-0 marker blobs instead of unmerged stages 1/2/3 and `status` prints `'revert in progress'` instead of `'You are currently reverting commit ...'` + `'Unmerged paths: both modified'`.
  - Comment #1 (`TC-2815`, `TC-2816`, `t7525-status-rename.sh#13,#14`): `status -M=100%` / `-M=01%` exits 129 (`invalid --find-renames value '=100%'`) because `input.rs:522` does not strip leading `'='`.
  - Comment #1 (`TC-3614`, `t7061-wtstatus-ignore.sh#26`): `status --porcelain --ignored -u tracke` exits 129 because `StatusArgs::untracked_files` (`num_args = 0..=1`) consumes space-separated pathspec `tracke` as `<MODE>`.
  - Comment #2 (`TC-2695,2696,2722,2723,2727,2728,2730..2733,2738`, `t7508-status.sh`): unsupported `status --ignore-submodules` causing 11 cascade failures (plus `config -f` verification).
  - Comment #2 (`TC-2704,2705,2729`, `t7508-status.sh#18,#19,#51`): verify `status -s -b` / `-s -z -b` / `--porcelain -b` after `checkout --orphan main` + `branch --set-upstream-to=upstream` emits `## main...upstream [ahead 1, behind 2]`.
  - Meta tracking: child `#647` (`SP-09`) open under `EX-SP-09-CLOSE-01` (`GIC-05`), and `DEFER-SP-01..03` adopt/defer closeout record.
- **目标文件与锚点**：
  - `src/command/status/input.rs:80-130`
  - `src/command/status/input.rs:515-560`
  - `src/command/status/output.rs:2490-2535`
  - `src/command/status/scan.rs:15-50`
  - `src/command/revert.rs:1115-1155`
  - `src/command/clone.rs:2135-2155`
  - `tests/command/status_test.rs`
  - `tests/command/revert_test.rs`
  - `tests/compat/conflict_status_diff_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/status.md`
- **实施步骤**：
  1. In `src/command/status/input.rs:522-526`, strip an optional leading `'='` from `tok.strip_prefix("-M")` (preserving raw `OsStr` handling for non-UTF-8 scores) so `-M=100%` and `-M=01%` parse identically to `--find-renames=100%` (`TC-2815`/`TC-2816`).
  2. In `src/command/status/input.rs:89-96` and its pre-clap argv normalizer, make `-u` glued-only (`-u` alone -> `-uall`, `-u<mode>` -> `--untracked-files=<mode>`, while `-u <next>` leaves `<next>` as a pathspec unless `--untracked-files=<mode>` is used), matching Git's `PARSE_OPT_OPTARG` rule (`TC-3614`), and add `--ignore-submodules[=<when>]` (`none|untracked|dirty|all`, default `all`, glued/equals optional arg) validated cleanly as a no-op filter since submodules are not tracked (`t7508` cascade TCs).
  3. In `src/command/status/output.rs:2499-2530`, reorder porcelain v2 branch headers to emit `# branch.oid` FIRST and `# branch.head` SECOND (Git's documented `git-status(1)` v2 contract), verify `# branch.ab` emission under `--branch` / `--no-ahead-behind` against pinned Git 2.56 for `t7064#20`, and audit `src/command/clone.rs:2138` `.gitignore` -> `.libraignore` auto-creation so `clone` does not inject untracked `.libraignore` files when `.gitignore` is already honored natively by Libra's ignore engine (`TC-2734`).
  4. Upgrade `src/command/revert.rs:1120` to record unmerged index stages 1/2/3 (base/ours/theirs) on textual revert conflicts (matching `merge.rs:5006-5014` and `am.rs:1439`, preserving `revert --continue`/`--abort` conflict-marker safety) and update `src/command/status/scan.rs:25-27` (plus `output.rs`) to format `You are currently reverting commit <short-oid>.` when `revert` is active (`TC-2804`), updating SQLite and Redb sequencer state reads identically.
  5. Add targeted regression tests in `tests/command/status_test.rs`, `tests/command/revert_test.rs`, and `tests/compat/conflict_status_diff_test.rs` covering `TC-2734`, `TC-2773`, `TC-2804`, `TC-2815`, `TC-2816`, `TC-3614`, `status --ignore-submodules`, and `TC-2704/2705/2729`; sync `COMPATIBILITY.md`, `docs/commands/status.md`, `../libra-backend` (`sync-libra-command-docs.py --only status`), and close meta issue `#638` once `GIC-05` (`#647`) completes.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra status -M=100%` and `libra status -M=01%` strip the leading `=` after `-M` and execute rename detection matching Git (`TC-2815`, `TC-2816` / `t7525#13,#14`).
  - [x] AC2: `libra status --porcelain --ignored -u tracke` treats `-u` as glued-only optional value (like Git `-uno`/`-uall`), leaving space-separated `tracke` as a pathspec (`TC-3614` / `t7061#26`).
  - [x] AC3: `libra status --porcelain=v2 --branch [--no-ahead-behind] --untracked-files=all` emits `# branch.oid` before `# branch.head` (matching Git's documented v2 header order), matches Git's `# branch.ab` rules, and `clone` does not leave unexpected untracked `.libraignore` pollution breaking `TC-2734` (`t7064#20`) (or explicitly gates/documents `.gitignore` -> `.libraignore` conversion so Git-compat clones stay clean).
  - [x] AC4: After a merge conflict (`TC-2773`, `t7512#2`) and after a revert conflict (`TC-2804`, `t7512#39`), the index records unmerged stages 1/2/3 and `libra status --untracked-files=no` prints `Unmerged paths:` / `both modified:` plus Git's `You are currently reverting commit <short-oid>.` advisory for revert conflicts.
  - [x] AC5: `libra status --ignore-submodules[=<when>]` (`none|untracked|dirty|all`, default `all`) is accepted without exit-129 rejection (`TC-2695,2696,2722,2723,2727,2728,2730..2733,2738`), and `TC-2704/2705/2729` (`status -s -b`, `-s -z -b`, `--porcelain -b` printing `## main...upstream [ahead 1, behind 2]`) are verified end-to-end; child `#647` (`GIC-05`) is closed and `COMPATIBILITY.md` + `docs/commands/status.md` + `../libra-backend` docs are synced.
- **验证命令**：
  - `cargo nextest run --test compat_conflict_status_diff --test command_test -E 'test(/command::status_test::/) | test(/command::revert_test::/) | test(/conflict_status_diff/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test compat_conflict_status_diff --test command_test -E 'test(/command::status_test::/) | test(/command::revert_test::/) | test(/conflict_status_diff/)'`
  - `cargo nextest run --test compat_status_args_parser_compile --test compat_matrix_alignment --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-05] Issue #647: SP-09 closeout: finish AC2 semantic matrix, AC3 hotspot review, AC5 dual-backend full-suite gate, and VER2 audit for #647

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P2` | **Kind**: `benchmark_or_analysis` | **Depends on**: 无
- **基线现状（`bf950be`）**：Audit-only gap (all code from `SP-00..SP-08` and `SP-04` is merged on `bf950be`). In `docs/development/plan/plan-20261028-status-performance.md:1325-1390`, `SP-09` was closed solely under audit-record exception `EX-SP-09-CLOSE-01` (explicitly forbidding closing `#647`): AC1, AC4, and VER1 are checked, while AC2 (`:1348`), AC3 (`:1350`, marked pending final review after `file-profile-v2.json` count correction), AC5 (`:1354`, final full-suite gate), and VER2 (`:1361`, per-card `SP-01..08` evidence audit) remain unchecked.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC2 (`plan-20261028-status-performance.md:1342,1348`): semantic verification covering clean/dirty, rename, ignore, error propagation (`status_error_test`), and index invariants unchecked.
  - Body AC3 (`:1350`): final review of corrected `file-profile-v2.json` residual hotspots & risks unchecked.
  - Body AC5 (`:65,91,1354`): final full-suite gate (dual-env SQLite + pure-Redb) unchecked.
  - Body VER2 (`:1361`): manual verification that `SP-01/02/03/05/06/07/08` focused, fmt/clippy, applicable full-suite, and C/D evidence entries exist unchecked (`EX-SP-09-CLOSE-01` explicitly forbade closing `#647`).
- **目标文件与锚点**：
  - `docs/development/plan/plan-20261028-status-performance.md:1320-1395`
  - `docs/development/plan/plan-status.md`
- **实施步骤**：
  1. Verify host total memory >= 32 GiB (`free -g` / `/proc/meminfo`) before invoking `cargo nextest` per `#647` hard resource gate (abort and record `not-run` if < 32 GiB).
  2. Execute all `SP-09` AC2 focused semantic verification targets on both SQLite and pure-Redb (including `status_error_test`, `status_test`, `status_wave0`, `check_ignore_test`, and `libra-core` `utils::util::`), confirming non-zero hit counts and zero skips/failures.
  3. Audit `file-profile-v2.json` counts and residual hotspot prose in `docs/development/plan/plan-20261028-status-performance.md:1325-1356` to confirm syscall counts are never conflated with wall-clock time, confirm `SP-04` and `DEFER-SP-01..03` adopt/defer decisions, and verify the per-card `SP-01..08` focused/fmt/clippy/full/C/D evidence rows (`VER2`).
  4. Run the final dual-env full nextest gate (SQLite default and pure-Redb) plus `cargo +nightly fmt --all --check` and `cargo clippy --all-targets --all-features -- -D warnings`, check off `AC2`, `AC3`, `AC5`, and `VER2` in `docs/development/plan/plan-20261028-status-performance.md`, and update `docs/development/plan/plan-status.md` to clear `EX-SP-09-CLOSE-01` and close `#647`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (`SP-09` AC2): Semantic verification runs (`command::status_test::`, `command::status_wave0::`, `command::status_error_test::`, `command::check_ignore_test::`, and `libra-core` `utils::util::`) pass with non-zero test hits and zero failures on both SQLite and pure-Redb, covering clean/dirty, rename, ignore, error propagation, and index invariants.
  - [x] AC2 (`SP-09` AC3): Final technical review of `file-profile-v2.json` and residual hotspots is completed and recorded in `plan-20261028-status-performance.md`, explicitly distinguishing syscall/open counts from wall-clock percentages and documenting remaining risks (`DEFER-SP-01..03`).
  - [x] AC3 (`SP-09` AC5): After verifying host total RAM >= 32 GiB (hard gate from `#647`), full dual-env nextest gates (SQLite default + pure-Redb `--no-default-features --features storage-redb,storage-queue`) plus `cargo +nightly fmt --all --check` and `cargo clippy --all-targets --all-features -- -D warnings` pass green with every failure resolved and re-run.
  - [x] AC4 (`SP-09` VER2): Per-card evidence checklist for `SP-01`, `SP-02`, `SP-03`, `SP-05`, `SP-06`, `SP-07`, and `SP-08` (focused tests, fmt/clippy, applicable full-suite, C/D evidence) is audited and checked off in `docs/development/plan/plan-20261028-status-performance.md` and synchronized to `docs/development/plan/plan-status.md`, superseding `EX-SP-09-CLOSE-01` so `#647` can close.
- **验证命令**：
  - `awk '/MemTotal:/ { exit ($2 >= 33554432 ? 0 : 1) }' /proc/meminfo`
  - `cargo nextest run -p libra-core --lib -E 'test(/utils::util::/)' && cargo nextest run --test command_test -E 'test(/command::status_test::/) | test(/command::status_wave0::/) | test(/command::status_error_test::/) | test(/command::check_ignore_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/utils::util::/)' && cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::status_test::/) | test(/command::status_wave0::/) | test(/command::status_error_test::/) | test(/command::check_ignore_test::/)'`
  - `bash -c 'set -a; source .env.test; source .env.live-test; set +a; cargo nextest run --all --no-fail-fast --retries 2'`
  - `bash -c 'set -a; source .env.test; source .env.live-test; set +a; cargo nextest run --no-default-features --features storage-redb,storage-queue --all --no-fail-fast --retries 2'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-06] Issue #663: trace: emit command args and exec/run_command lines in LIBRA_TRACE/GIT_TRACE, inherit across children, and verify t3701 TC-0038..0042

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — full `LIBRA_TRACE` > `GIT_TRACE` compatibility (`trace: built-in:` with Git shell-quoted args & secret/URL/query-param redaction, `trace: run_command:`/`trace: exec:`, child env inheritance, `O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC` `0o600` file sink, parallel `fetch` tracing, `t3701` `TC-0038..0042`); SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. Wave U5 `I663-01..I663-06` in `src/utils/trace.rs` implemented `LIBRA_TRACE`/`GIT_TRACE` env parsing (`0`/`false`, `1`/`true`, `2`, absolute path, Unix fd) and `LIBRA_TRACE` > `GIT_TRACE` precedence. Still missing on `bf950be`: (1) `src/utils/trace.rs:426-455` emits only `trace: built-in: [<ts> ]<command>[ <sub>] invoke` and strips all command arguments/flags (`DEFER-I663-03`); (2) zero `trace: exec:` or `trace: run_command:` lines are emitted for child processes (`DEFER-I663-02`); (3) `src/command/fetch.rs:1832` reads only `GIT_TRACE` instead of `LIBRA_TRACE` > `GIT_TRACE` and cross-process trace inheritance is deferred (`DEFER-I663-05`); (4) `A663-01`, `A663-02`, and `I663-02 V3` remain blocked, leaving `t/t3701-add-interactive.sh#73` and `#124..#130` (`TC-0038..TC-0042`) unverified.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Requirement 2 / AC3: `DEFER-I663-03` (trace lines omit command arguments/flags) and `DEFER-I663-02` (missing `trace: exec:` and `trace: run_command:` lines).
  - Body AC4 / AC5 & Comments #1-#4 (`TC-0038`, `TC-0039`, `TC-0040`, `TC-0041`, `TC-0042` -> `t/t3701-add-interactive.sh#73,#124,#125,#126,#127,#130`, plus comment #1 earlier `t3701` blockers `#65/#66/#68`, `#70`, `#72`): `A663-01`, `A663-02`, and `I663-02 V3` remain blocked/unverified.
  - Historical card deferral: `DEFER-I663-05` (cross-process trace inheritance).
- **目标文件与锚点**：
  - `src/utils/trace.rs:420-570`
  - `src/utils/trace2.rs`
  - `src/cli.rs`
  - `src/command/fetch.rs:1825-1850`
  - `tests/command/add_patch_test.rs`
  - `tests/command/output_flags_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/issues/663.md`
- **实施步骤**：
  1. Extend `src/utils/trace.rs:420-560` to format built-in invocations with Git-compatible shell-quoted command and arguments (`trace: built-in: [<ISO8601> ]libra <subcommand> <quoted-args...>`) while redacting sensitive values (credentials in URLs, `--password`, `vault.*` secrets, env tokens) so upstream greps like `^trace: (built-in|exec|run_command): .*not-changed` work accurately without leaking secrets (`DEFER-I663-03`).
  2. Add `emit_run_command_trace(program, args)` and `emit_exec_trace(program, args)` in `src/utils/trace.rs` (writing `trace: run_command: [<ts> ]<cmd> <quoted-args...>` / `trace: exec: ...` to the resolved sink) and wire them into shared child-process launch paths (`src/utils/trace2.rs::run_traced_git_child`, hooks runner, diff textconv/ext-diff drivers, pager/editor/ssh/transport helpers, and shell aliases from `GIC-15`) (`DEFER-I663-02`).
  3. Ensure `LIBRA_TRACE` and `GIT_TRACE` inherit cleanly across spawned Libra subprocesses (`DEFER-I663-05`) and update `src/command/fetch.rs:1832` to route its trace line through `src/utils/trace.rs` (honoring `LIBRA_TRACE` > `GIT_TRACE` and `LIBRA_TRACE=0` suppression).
  4. Add end-to-end tests in `tests/command/add_patch_test.rs` and `tests/command/output_flags_test.rs` covering `LIBRA_TRACE`/`GIT_TRACE` with arguments, `trace: run_command:` on child execution, `t3701#73` negative argument-expansion grep, `t3701#72` (`-C subdir add -p ..`), and `t3701#124/#125/#126/#127/#130` (`TC-0038..TC-0042` `add -p --no-auto-advance` interactive navigation); close `A663-01`/`A663-02`/`I663-02 V3` in `docs/development/plan/issues/663.md` and sync `COMPATIBILITY.md` + `../libra-backend` docs.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Built-in trace lines in `src/utils/trace.rs` emit the executed subcommand and shell-quoted arguments (matching `^trace: built-in: (<ts> )?libra <cmd> [args...]` while redacting sensitive tokens/credentials per security policy), closing `DEFER-I663-03`.
  - [x] AC2: External subprocess and sub-invocation spawns emit `trace: run_command: ...` / `trace: exec: ...` lines to the active `LIBRA_TRACE`/`GIT_TRACE` sink (`DEFER-I663-02`), and child Libra processes inherit `LIBRA_TRACE`/`GIT_TRACE` cleanly (`DEFER-I663-05`, including `src/command/fetch.rs:1832` honoring `LIBRA_TRACE` ahead of `GIT_TRACE`).
  - [x] AC3: Self-contained integration tests reproduce `t/t3701-add-interactive.sh#73` (`GIT_TRACE=$PWD/trace.out libra add -p .` creates `trace.out` with `trace: built-in:` containing the passed args and NOT matching `^trace: (built-in|exec|run_command): .*not-changed`) AND `#124/#125/#126/#127/#130` (`TC-0038..TC-0042` `add -p --no-auto-advance` navigation/staging flows + `#72` `libra -C subdir add -p ..`), verifying reachability and pass status without requiring external `/tmp/git-6de20f6` (`A663-01`/`A663-02`/`I663-02 V3`).
  - [x] AC4: `COMPATIBILITY.md`, environment-variable docs, `docs/development/plan/issues/663.md`, and `../libra-backend` docs reflect full `LIBRA_TRACE`/`GIT_TRACE` semantics (and explicitly classify unrelated `t3701` `#65/#66/#68` diffFilter / `#70` `add -i` boundaries), and all tests pass on SQLite + pure-Redb.
- **验证命令**：
  - `cargo nextest run --lib -E 'test(/utils::trace::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --lib -E 'test(/utils::trace::/)'`
  - `cargo nextest run --test command_test -E 'test(/command::add_patch_test::/) | test(/command::output_flags_test::/) | test(/command::fetch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::add_patch_test::/) | test(/command::output_flags_test::/) | test(/command::fetch_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-07] Issue #686: global -C & branch -d: guard bisect-in-use branches across SQLite/Redb (TC-0233), verify t3200 DEFER-BR-02, and reconcile #686 comment boundaries

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — fail-closed SQLite + Redb bisect-in-use `branch -d`/`-D` guard `TC-0233` / `t3200#95`, `t3200` `DEFER-BR-02` parity, `post-checkout` hook on rebase `TC-0421/0422`, global `--no-lazy-fetch` & `GIT_NO_LAZY_FETCH`; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GIC-02`
- **基线现状（`bf950be`）**：Partial. Global `-C <path>` (incl. `-C ""` and repeatable `-C`) landed in `src/cli.rs:7070-7081` (`GII-01`/`GII-19`), and global `-c` landed in `CO-01..CO-35`. Still missing on `bf950be`: (1) Body AC4/AC5 (`t3200#95` / `TC-0233`): `src/command/branch.rs:3485` -> `Head::branch_checked_out_elsewhere_for_scope_result_with_conn` (`crates/libra-core/src/internal/head.rs:1186-1205`) and `..._with_store` (`:564-592`) ONLY query `reference::ConfigKind::Head` and ignore `bisect_state.orig_head_name` (even though `GitStateStore::list_bisect_states()` already exists on both SQLite `:1036` and Redb `:2307`!); (2) `DEFER-BR-02` (`t3200` TC-0233/0236/0248/0295/0297/0302) has no verification tests; (3) comments cite non-`-C` items: `rebase --apply` rejected (`src/command/rebase.rs:909-914`) & `post-checkout` hook unwired (`t5403#6,#7`), partial-clone flags (`--no-lazy-fetch`, `uploadpackfilter.*`, `promisor.quiet`, `fetch --unshallow --filter`, `.git/shallow`/`.promisor`), `sparse-checkout` (`SC-01` refused), `submodule` (`SM-01/05` refused), and absent `commit-graph`/`name-rev` commands.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC4 & AC5 (`TC-0233` / `t/t3200-branch.sh#95`): `branch -d my7` does not check `bisect_state.orig_head_name` after `bisect start` detaches HEAD (`head.rs:1195-1205`), and upstream `t3200` verification is deferred under `DEFER-BR-02`.
  - Comments #1-#5 (`TC-0236, 0248, 0295, 0297, 0302` / `t3200` `DEFER-BR-02`): `-C` + worktree/orphan/branch.sort verification tests missing.
  - Comments #6-#9, #82 (`t/t1092-sparse-checkout-compatibility.sh`, `TC-0345, 0364..0365, 0369..0382, 0401..0402, 3580..3581`): `sparse-checkout`/`sparse-index` intentionally refused (`SC-01`/D10, `LBR-UNSUPPORTED-001`).
  - Comments #10-#11 (`TC-0421, TC-0422`, `t/t5403-post-checkout-hook.sh#6,#7`): `rebase --apply` rejected (`src/command/rebase.rs:909-914`), `post-checkout` hook not wired on rebase, and `.git/post-checkout.args` D-layout.
  - Comments #12-#20, #23-#32, #35-#38, #40-#42, #44-#57, #82 (`t0410`, `t0411`, `t5616`, `t1022`, `t4067`, `t5601#106-108`): partial-clone server `uploadpack.allowfilter`/`uploadpackfilter.*`, `--no-lazy-fetch`/`GIT_NO_LAZY_FETCH=1`, `promisor.quiet`, `fetch --unshallow --filter=blob:none`, and `.git/shallow`/`.promisor` D-layout.
  - Comment #25 (`TC-0594`, `t0410#35`): `submodule add`/`update --init --filter` intentionally refused (`SM-01`/`SM-05`/D1, `LBR-UNSUPPORTED-001`).
  - Comments #33, #72, #73 (`TC-0614`, `TC-1038`, `TC-1039`): top-level `commit-graph write --reachable` and `name-rev --tags --all` commands absent from `src/cli.rs`.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/head.rs:540-600`
  - `crates/libra-core/src/internal/head.rs:1170-1210`
  - `src/command/branch.rs:3470-3525`
  - `src/command/bisect.rs`
  - `src/cli.rs`
  - `tests/command/branch_test.rs`
  - `tests/command/worktree_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/plan-20261117-branch.md`
  - `docs/development/plan/plan-20261117-global-init-infra.md`
- **实施步骤**：
  1. Update `crates/libra-core/src/internal/head.rs` (`branch_checked_out_elsewhere_for_scope_result_with_conn` at `:1186` and `branch_checked_out_elsewhere_for_scope_result_with_store` at `:564`, plus a helper for current-worktree bisect occupancy) to inspect `bisect_state.orig_head_name` across all worktrees (SQLite `SELECT worktree_id FROM bisect_state WHERE orig_head_name = ?` and Redb `GitStateStore::list_bisect_states()`), and wire `src/command/branch.rs:3476-3492` (`delete_branch_impl`) so deleting a branch currently under active bisect in THIS or ANY OTHER worktree fails with Git's in-use diagnostic (`TC-0233` / `t3200#95`).
  2. Add `-C` integration tests in `tests/command/branch_test.rs` and `tests/command/worktree_test.rs` faithfully covering `t3200#95` (`TC-0233` worktree + `-C my7` + `bisect start` + `branch -d my7` failure), `t3200#39` (`TC-0248`), and `t3200#163/#164/#166/#167` (`TC-0236`, `TC-0295`, `TC-0297`, `TC-0302`), closing `DEFER-BR-02`.
  3. Add global `--no-lazy-fetch` flag in `src/cli.rs` and `GIT_NO_LAZY_FETCH` env check in `crates/libra-core/src/utils/util.rs` (checked by promisor/lazy-fetch paths), and verify `post-checkout` hook execution / `rebase --apply` boundary (`TC-0421/#0422`).
  4. Reconcile and document all non-`-C` comment requirements in `COMPATIBILITY.md` and `docs/development/plan/plan-20261117-global-init-infra.md` (explicitly referencing `SC-01`/D10 `sparse-checkout`, `SM-01/05`/D1 `submodule`, partial-clone server `uploadpackfilter.*`/`promisor.quiet`/`fetch --unshallow --filter` linked to `#754`, `rebase --apply`/D-layout hooks, and `commit-graph`/`name-rev` unsupported classifications) and sync `../libra-backend` docs.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC4/AC5, `TC-0233` / `t/t3200-branch.sh#95`): `libra worktree add my7`, `libra -C my7 add/commit`, `libra -C my7 bisect start HEAD HEAD~2`, followed by `libra branch -d my7` (both from main worktree and from `my7`) fails with an in-use/bisect diagnostic (`cannot delete branch 'my7' used by worktree ...`), on both SQLite and pure-Redb (`GitStateStore::list_bisect_states()`).
  - [x] AC2 (`DEFER-BR-02` / Comments #1-#5): `-C` regression tests verify `TC-0236` (`t3200#167` invalid `branch.sort`), `TC-0248` (`t3200#39` `worktree add --detach` + `-C wt checkout --orphan` + `branch -m`), `TC-0295`/`TC-0297`/`TC-0302` (`t3200#163,#164,#166` `--no-sort` / configured sort override).
  - [x] AC3 (Comments #10-#11, #12-#38, #40-#57, #72-#73, #82): Global `--no-lazy-fetch` / `GIT_NO_LAZY_FETCH=1` is accepted and honored (`TC-0593`); `post-checkout` hook invocation on checkout/rebase is verified or explicitly classified alongside `rebase --apply` / `.git/post-checkout.args` D-layout (`TC-0421/#0422`); and every declined/cross-tracked non-`-C` feature cited in comments (`sparse-checkout` D10 `SC-01`, `submodule` D1 `SM-01/05`, partial-clone server `uploadpackfilter.*`/`promisor.quiet`/`fetch --unshallow --filter` tracked in `#754`, and declined/missing top-level `commit-graph`/`name-rev`) is explicitly classified in `COMPATIBILITY.md` and `plan-20261117-global-init-infra.md` so `#686` can close without hidden drops.
  - [x] AC4: All branch/worktree/bisect/cli tests pass on both SQLite default and pure-Redb (`--no-default-features --features storage-redb,storage-queue`).
- **验证命令**：
  - `cargo nextest run -p libra-core --lib -E 'test(/internal::head::/) | test(/bisect_state/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/internal::head::/) | test(/bisect_state/)'`
  - `cargo nextest run --test command_test -E 'test(/command::branch_test::/) | test(/command::worktree_test::/) | test(/command::bisect_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::branch_test::/) | test(/command::worktree_test::/) | test(/command::bisect_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-08] Issue #717: config --default & checkout --orphan: verify full t2017#6 (TC-0357) flow on SQLite/Redb and close DEFER-PM-03 + #717

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `verify_and_test` | **Depends on**: 无
- **基线现状（`bf950be`）**：Code landed, verification/regression test & deferral closure missing. `config --default <val> <key>` implicit get is implemented and tested (`PM-02`, `CG-02`, `CO-01`; `tests/command/config_test.rs:8203`), and `src/command/checkout.rs:803-845,5998-6125` (`checkout --orphan <branch> [<start-point>]`) already sets unborn HEAD without writing `branch.*.merge`/`remote` tracking config regardless of `branch.autosetupmerge`. However, `plan-20261117-plumbing-misc.md` left `#717` as partial closure with unscheduled `DEFER-PM-03`, no test exercises the full `t/t2017-checkout-orphan.sh#6` (`TC-0357`) sequence (orphan `gamma`/`eta` + `branch.autosetupmerge` + `config --default ""` + `symbolic-ref HEAD` + unborn `HEAD^` failure), and `issues/549.md` `CG-04`/`CG-45`/`CG-46` remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC3: verify orphan branches `gamma`/`eta` created via `checkout --orphan` and `checkout --orphan <branch> <start-point>` do not receive `branch.*.merge`/`remote` from `branch.autosetupmerge` (`DEFER-PM-03`).
  - Body AC4: verify HEAD symrefs `refs/heads/gamma`/`refs/heads/eta` and unborn `HEAD^` failure (`DEFER-PM-03`).
  - Body AC5 & historical cards: full `t/t2017-checkout-orphan.sh#6` / `TC-0357` verification and closure of `DEFER-PM-03` plus `issues/549.md` `CG-04`/`CG-45`/`CG-46`.
- **目标文件与锚点**：
  - `src/command/checkout.rs:803-846`
  - `src/command/checkout.rs:5998-6125`
  - `src/command/config.rs:1895-1960`
  - `tests/command/checkout_test.rs`
  - `tests/command/config_test.rs:8200-8225`
  - `docs/development/plan/plan-20261117-plumbing-misc.md`
  - `docs/development/plan/issues/549.md`
  - `docs/development/plan/plan-status.md`
- **实施步骤**：
  1. Add an end-to-end regression test `issue_717_checkout_orphan_ignores_autosetupmerge_and_config_default` in `tests/command/checkout_test.rs` faithfully executing `t/t2017-checkout-orphan.sh#6` (`TC-0357`): set `branch.autosetupmerge=always`, run `libra checkout --orphan gamma` and `libra checkout --orphan eta <start-point>`, assert `libra config --default "" branch.gamma.merge`, `branch.gamma.remote`, `branch.eta.merge`, and `branch.eta.remote` all return `""` (exit 0), assert `libra symbolic-ref HEAD` equals `refs/heads/gamma` / `refs/heads/eta`, and assert `libra rev-parse --verify HEAD^` fails non-zero.
  2. Run the new test on both SQLite default and pure-Redb (`--no-default-features --features storage-redb,storage-queue`); if any sub-step diverges from Git 2.56, fix it directly in `src/command/checkout.rs` or `src/command/config.rs`.
  3. Close `DEFER-PM-03` in `docs/development/plan/plan-20261117-plumbing-misc.md`, mark `CG-04`/`CG-45`/`CG-46` reconciled in `docs/development/plan/issues/549.md`, and update `docs/development/plan/plan-status.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra config --default "" branch.gamma.merge` performs an implicit get and prints an empty line with exit 0 when absent (`PM-02`/`CG-02`/`CO-01`), verified on both SQLite and pure-Redb.
  - [x] AC2: With `branch.autosetupmerge=always` configured, both `libra checkout --orphan gamma` and `libra checkout --orphan eta <start-point>` create unborn orphan branches WITHOUT writing `branch.gamma.merge`/`branch.gamma.remote` or `branch.eta.merge`/`branch.eta.remote` (`TC-0357` AC3).
  - [x] AC3: After each `--orphan` switch, `libra symbolic-ref HEAD` outputs `refs/heads/gamma` and `refs/heads/eta`, and `libra rev-parse --verify HEAD^` fails non-zero on the unborn HEAD (`TC-0357` AC4).
  - [x] AC4: New end-to-end regression test covering the full `t/t2017-checkout-orphan.sh#6` (`TC-0357`) flow passes on SQLite and pure-Redb, and `DEFER-PM-03` (`plan-20261117-plumbing-misc.md`) plus `issues/549.md` `CG-04`/`CG-45`/`CG-46` are updated to closed/done.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::checkout_test::issue_717_/) | test(/command::config_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::checkout_test::issue_717_/) | test(/command::config_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-09] Issue #801: global --git-dir/--work-tree: support bare-repo info/attributes in archive (DEFER-AR-15 / TC-0146) and --attr-source (TC-1065)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — global `--attr-source` / `GIT_ATTR_SOURCE` + bounded tag peeling + bare-repo `<storage>/info/attributes` pinned no-follow loading in `attributes`/`archive`/`diff` closing `DEFER-AR-15` / `TC-0146` & `TC-1065`, bare rev-vs-rev `diff`, `checkout -B` verification; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GIC-17`
- **基线现状（`bf950be`）**：Partial. Global `--git-dir` and `--work-tree` landed in `GII-02`/`GII-24` (`src/cli.rs:772,789`, `crates/libra-core/src/utils/util.rs:769-776`), covering body `TC-1049` and comments #1/#2 (`TC-1050`/`TC-1051`). Still missing on `bf950be`: (1) Comment #6 (`TC-0146`, `t5000#81`, `DEFER-AR-15`): `src/command/archive.rs:2962-2967` only loads tree `.gitattributes`/`.libra_attributes` (or worktree attributes) and ignores `<git-dir>/info/attributes` for `:(attr:...)` pathspec evaluation in bare repos; (2) Comment #3 (`TC-1065`, `t4018#80`): `--attr-source` does not exist anywhere in `src/cli.rs` or `crates/libra-core/src/utils/attributes.rs`, and `checkout -B master` / `t4018#88` (`--git-dir=... add .`) + comments #4/#5 (`TC-1308`, `TC-2239`, `TC-2537`, `TC-3398`) lack end-to-end regression tests.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #3 (`TC-1065`, `t/t4018-diff-funcname.sh#80,#88`): `--attr-source` is unimplemented in `src/` and `checkout -B master` pathspec error (`LBR-CLI-003`) + `t4018#88` `--git-dir` `add .` flow lack dedicated verification.
  - Comment #6 (`TC-0146`, `t/t5000-tar-tree.sh#81`): bare-repo `info/attributes` lookup via `libra --git-dir=bare.git archive -v HEAD ":(attr:files_named_a)"` is explicitly deferred as `DEFER-AR-15` in `issues/545.md:1012,1164,1238`.
  - Comments #4-#5 (`TC-1308`, `TC-2239`, `TC-2537`, `TC-3398`): verify `--git-dir`/`--work-tree` flows (`config`, `reset`, `core.worktree`, `add .`) end-to-end.
- **目标文件与锚点**：
  - `src/command/archive.rs:624-665`
  - `src/command/archive.rs:2958-2975`
  - `crates/libra-core/src/utils/attributes.rs:455-510`
  - `crates/libra-core/src/utils/attributes.rs:810-855`
  - `src/cli.rs`
  - `src/command/checkout.rs:565-635`
  - `tests/command/archive_test.rs`
  - `tests/command/diff_test.rs`
  - `tests/command/describe_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/issues/545.md`
- **实施步骤**：
  1. In `src/command/archive.rs:624-665,938-950,2960-2970` and `crates/libra-core/src/utils/attributes.rs:455-510,810-850`, load `<storage_dir>/info/attributes` (resolved via `util::try_get_storage_path`, respecting `--git-dir`/`GIT_DIR` in bare repos) into archive's `:(attr:...)` pathspec evaluation stack with Git precedence (after tree `.gitattributes`/`.libra_attributes`, before global `core.attributesFile`), closing `DEFER-AR-15` (`TC-0146`).
  2. Add global `--attr-source=<tree-ish>` (and `GIT_ATTR_SOURCE` env fallback) in `src/cli.rs` and `crates/libra-core/src/utils/attributes.rs`, loading `.gitattributes`/`.libra_attributes` blobs from the specified tree-ish (using `ClientStorage` so it works cleanly in bare repos without a worktree) for `diff` funcname/wordRegex and `check-attr` (`t4018#80`, `TC-1065`).
  3. Verify `checkout -B <branch>` argument parsing in `src/command/checkout.rs` against bare/unborn/existing-branch cases so `-B master` never triggers `pathspec 'master' did not match any files` (`LBR-CLI-003`), and verify `libra --git-dir=<repo>/.libra add .` from outside the worktree (`t4018#88`, `TC-1065`/`TC-1308`).
  4. Add regression tests in `tests/command/archive_test.rs`, `tests/command/diff_test.rs`, `tests/command/describe_test.rs`, and `tests/command/checkout_test.rs` covering `TC-0146`, `TC-1049..1051`, `TC-1065`, `TC-1308`, `TC-2239`, `TC-2537`, and `TC-3398` on SQLite + pure-Redb; close `DEFER-AR-15` in `docs/development/plan/issues/545.md` and sync `COMPATIBILITY.md` + `../libra-backend` docs.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Comment #6, `TC-0146` / `t5000-tar-tree.sh#81`, `DEFER-AR-15`): `libra --git-dir=bare.git archive -v HEAD ":(attr:files_named_a)"` reads `<git-dir>/info/attributes` in bare repositories (in addition to tree `.gitattributes`/`.libra_attributes`), matching the expected archived entries without requiring a worktree.
  - [x] AC2 (Comment #3, `TC-1065` / `t4018-diff-funcname.sh#80,#88`): Global `--attr-source=<tree-ish>` (and `GIT_ATTR_SOURCE`) is supported for diff/check-attr attribute lookup (including bare repositories), `checkout -B <branch>` never misparses `<branch>` as a pathspec (`LBR-CLI-003`), and `libra --git-dir=<dir> add .` from an external fixture directory succeeds (`t4018#88`, `TC-1065`, `TC-1308`).
  - [x] AC3 (Body & Comments #1, #2, #4, #5): Regression tests verify `TC-1049/1050/1051` (`--git-dir` + `--work-tree` `describe --dirty[.mod]`), `TC-2239` (`--git-dir=no-thin/.libra config receive.unpacklimit 0`), `TC-2537` (`--git-dir` + `--work-tree` `reset`), and `TC-3398` (`--git-dir=repo.git config core.worktree ...`) on both SQLite and pure-Redb.
  - [x] AC4: `DEFER-AR-15` in `docs/development/plan/issues/545.md`, `COMPATIBILITY.md`, `docs/commands/archive.md`, and `../libra-backend` docs are updated and synced.
- **验证命令**：
  - `cargo nextest run --test compat_ignore_attributes_sources --test command_test -E 'test(/command::archive_test::/) | test(/command::describe_test::/) | test(/command::checkout_test::/) | test(/command::diff_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test compat_ignore_attributes_sources --test command_test -E 'test(/command::archive_test::/) | test(/command::describe_test::/) | test(/command::checkout_test::/) | test(/command::diff_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-10] Issue #817: config dash-values & diff --check: verify negated core.whitespace rules (TC-1106/1108/1110/1116) and close DEFER-I817-06/DEFER-DIFF-12

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `verify_and_test` | **Depends on**: 无
- **基线现状（`bf950be`）**：Code landed, end-to-end verification tests & deferral closure missing. `I817-01` and `CG-01` landed dash-prefixed value parsing in `config <key> <value>` (`tests/command/config_test.rs:9178-9205,9731-9811`), AND `src/command/diff/options.rs:51-85,375-382` (`parse_whitespace_rule` + `resolve_core_whitespace`), `src/command/diff/render.rs:196-222` (`render_diff_check`), and `src/command/diff.rs:7638-7697` (`whitespace_problems`) ALREADY parse and enforce negated `core.whitespace` tokens (`-trailing-space`, `-space-before-tab`, `-indent-with-non-tab`, `-tab-in-indent`). Only the dedicated end-to-end regression tests for `TC-1106`, `TC-1108`, `TC-1110`, and `TC-1116` and closure of `DEFER-I817-06` / `DEFER-DIFF-12` are missing.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC2 & AC3 (`TC-1106` / `t/t4015-diff-whitespace.sh#75`): `diff --check` honoring `core.whitespace "-trailing-space"` deferred under `DEFER-I817-06` and `DEFER-DIFF-12` without verifying tests.
  - Comment #1 (`TC-1108` / `t4015#77`): `diff --check` honoring `core.whitespace "-space-before-tab"` deferred under `DEFER-I817-06`/`DEFER-DIFF-12`.
  - Comment #2 (`TC-1110` / `t4015#79`): `diff --check` honoring `core.whitespace "-indent-with-non-tab"` deferred under `DEFER-I817-06`/`DEFER-DIFF-12`.
  - Comment #3 (`TC-1116` / `t4015#85`): `diff --check` honoring `core.whitespace "-tab-in-indent"` deferred under `DEFER-I817-06`/`DEFER-DIFF-12`.
- **目标文件与锚点**：
  - `src/command/diff/options.rs:48-86`
  - `src/command/diff/render.rs:196-223`
  - `src/command/diff.rs:7635-7698`
  - `tests/command/diff_test.rs`
  - `tests/command/config_test.rs:9175-9210`
  - `docs/development/plan/issues/817.md`
  - `docs/development/plan/plan-20261117-diff.md`
  - `docs/development/plan/plan-status.md`
- **实施步骤**：
  1. Add end-to-end integration test `issue_817_config_negated_core_whitespace_diff_check` in `tests/command/diff_test.rs` executing the exact `t/t4015-diff-whitespace.sh` `#75` (`-trailing-space`), `#77` (`-space-before-tab`), `#79` (`-indent-with-non-tab`), and `#85` (`-tab-in-indent`) sequences using `libra config core.whitespace "<negated-rule>"` (no `--` escape) followed by `libra diff --check`, verifying exit 0 and empty output (and positive controls with default `core.whitespace` failing exit 2).
  2. Verify comment #4-#7 dash-value round-trips (`-blank-at-eol`, `--no-tags`, `-n`, `-refname`, `-rc`) in `tests/command/config_test.rs` on both SQLite and pure-Redb; fix any edge case discovered in `src/command/diff/options.rs` or `src/command/diff.rs:7638-7697`.
  3. Close `DEFER-I817-06` in `docs/development/plan/issues/817.md` and `DEFER-DIFF-12` in `docs/development/plan/plan-20261117-diff.md`, and sync `docs/development/plan/plan-status.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC1-AC3, `TC-1106` / `t/t4015-diff-whitespace.sh#75`): `libra config core.whitespace "-trailing-space"` (without `--`) succeeds and `libra diff --check` exits 0 with no warning on `"foo ();   \n"`.
  - [x] AC2 (Comments #1-#3, `TC-1108`, `TC-1110`, `TC-1116` / `t4015#77,#79,#85`): `libra config core.whitespace` with `"-space-before-tab"`, `"-indent-with-non-tab"`, and `"-tab-in-indent"` (without `--`) each exit 0 and `libra diff --check` suppresses the corresponding whitespace error (`" \tfoo();"`, `"        foo ();"`, `"\tfoo ();"`), matching Git exit code and output.
  - [x] AC3 (Comments #4-#7): Regression checks confirm `config core.whitespace -blank-at-eol` (`TC-1201`), `config remote.remote_one.tagopt --no-tags` (`TC-1375`/`TC-1377`), `config branch.main.mergeoptions -n` (`TC-1795`), and `config tag.sort -refname` / `versionsort.prereleaseSuffix -rc` (`TC-2885`, `TC-2891..2899`) round-trip without `--` on both SQLite and pure-Redb.
  - [x] AC4: `DEFER-I817-06` in `docs/development/plan/issues/817.md` and `DEFER-DIFF-12` in `docs/development/plan/plan-20261117-diff.md` are marked resolved/closed so `#817` can close cleanly.
- **验证命令**：
  - `cargo nextest run --test compat_diff_check_safety --test command_test -E 'test(/command::diff_test::issue_817_/) | test(/command::config_test::/) | test(/diff_check/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test compat_diff_check_safety --test command_test -E 'test(/command::diff_test::issue_817_/) | test(/command::config_test::/) | test(/diff_check/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-11] Issue #834: diff & status -v: skip textconv on --stat-only diffs (t4030#18 / TC-1173) and finish GII-10 verification for #834

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. `GII-10` added `status -v`/`--verbose`, unblocking `t4030#17` so `HEAD@{1}` restores `HEAD`. However, on `bf950be`: (1) `src/command/diff/compare.rs:798` unconditionally runs `apply_textconv` whenever `!args.no_textconv && !args.check && external_command.is_none()` — it does NOT check whether patch generation is actually requested, so `libra diff --stat HEAD^ HEAD` with `diff=fail` aborts with `DiffError::TextconvFailed` instead of skipping textconv and printing ` file | Bin 2 -> 4 bytes` (`t4030#18` / `TC-1173`); (2) `GII-10` AC1-AC7/Verification checkboxes remain unchecked in `plan-20261117-global-init-infra.md:1091-1114`, `t4030#17` byte-for-byte parity was never checked, and `plan-status.md:1520` still lists `GII` as pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC3 (`TC-1173` / `t/t4030-diff-textconv.sh#18` `diffstat does not run textconv`): `src/command/diff/compare.rs:798` runs `apply_textconv` unconditionally on `diff --stat`, failing with `TextconvFailed` on `diff=fail` instead of printing ` file | Bin 2 -> 4 bytes`.
  - Historical card deviation (`GII-10`): AC1-AC7/Verification checkboxes remain unchecked in `plan-20261117-global-init-infra.md:1091-1114`, `t4030#17` (`status -v produces text`) byte-for-byte parity was never verified, and `plan-status.md:1520` was not updated from pending.
- **目标文件与锚点**：
  - `src/command/diff/compare.rs:790-845`
  - `src/command/diff.rs`
  - `src/command/diff/render.rs`
  - `src/command/status/output.rs`
  - `tests/command/diff_test.rs`
  - `tests/command/status_test.rs`
  - `docs/development/plan/plan-20261117-global-init-infra.md:1075-1120`
  - `docs/development/plan/plan-status.md:1515-1530`
- **实施步骤**：
  1. Inspect `src/command/diff/compare.rs:793-835` and `src/command/diff.rs` to determine `patch_requested` (true when `-p`/`--patch`/default patch mode is active, false when only `--stat`/`--numstat`/`--shortstat`/`--raw`/`--name-only`/`--name-status`/`--summary` are selected without `-p`/`--patch`). Guard `apply_textconv` at `src/command/diff/compare.rs:798` with `(patch_requested || args.textconv) && !args.no_textconv && !args.check && external_command.is_none()`, matching Git's `diff.c` rule (`DIFF_FORMAT_PATCH` or explicit `--textconv`).
  2. Verify binary stat formatting (` file | Bin <old> -> <new> bytes`) when textconv is skipped on binary files in `src/command/diff/render.rs` so `libra diff --stat HEAD^ HEAD` matches Git byte-for-byte.
  3. Add integration test `issue_834_t4030_status_verbose_and_diffstat_skips_textconv` in `tests/command/diff_test.rs` (and `tests/command/status_test.rs`) reproducing `t/t4030-diff-textconv.sh#17` (`reset --soft HEAD^` + `status -v` textconv output + `reset --soft HEAD@{1}`) and `#18` (`file diff=fail` + `diff --stat HEAD^ HEAD` -> `Bin 2 -> 4 bytes`, exit 0, plus `--stat -p` still invoking textconv), comparing against Git when available and running on both SQLite and pure-Redb.
  4. Check off `GII-10` AC1-AC7/Verification in `docs/development/plan/plan-20261117-global-init-infra.md:1076-1114` and update `docs/development/plan/plan-status.md:1520`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff --stat HEAD^ HEAD` (and other non-patch output modes `--numstat`, `--shortstat`, `--raw`, `--name-only`, `--name-status`, `--summary` without `-p`/`--patch` or explicit `--textconv`) does NOT invoke `diff.<driver>.textconv`, so a `.gitattributes` entry `file diff=fail` (with `diff.fail.textconv=false`) succeeds with exit 0 and prints ` file | Bin 2 -> 4 bytes` (`t/t4030-diff-textconv.sh#18` / `TC-1173`).
  - [x] AC2: Explicit `libra diff --stat -p` (patch + stat) and `libra diff --stat --textconv` continue to run textconv matching Git 2.56.
  - [x] AC3: Full `t/t4030-diff-textconv.sh#17` (`reset --soft HEAD^` -> `status -v` producing textconv diff -> `reset --soft HEAD@{1}`) AND `#18` (`diffstat does not run textconv`) pass byte-for-byte against Git in automated regression tests on SQLite and pure-Redb.
  - [x] AC4: `GII-10` AC1-AC7/Verification checkboxes in `docs/development/plan/plan-20261117-global-init-infra.md:1076-1114` and `docs/development/plan/plan-status.md:1520` are updated to done, and `COMPATIBILITY.md` stays accurate.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::diff_test::issue_834_/) | test(/command::status_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::diff_test::issue_834_/) | test(/command::status_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-12] Issue #875: storage/cloud-index: fix LIBRA_STORAGE_TYPE misdiagnostic past busy budget, stop fetch DB-error swallowing, silence non-cloud stderr drain warnings, and land GII-15 + TC-2987 tests

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05 — past-budget contention returns `RepositoryBusy { pending_repair_markers }` naming busy DB & pending object-index repair queue; `fetch` propagates DB errors (`LBR-IO-001`); non-cloud repair drain warnings quieted to `tracing::debug!` while cloud commands remain fail-closed (`LBR-IO-002`); all 5 skipped `GII-15` tests + `TC-2987` landed & passing) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. `FIX-LTR-08`, `I1063-01/05/06/07`, `GII-16`, and `FP-07` added a 5s busy retry budget and suppressed unconfigured-cloud background drain stderr warnings. Still missing on `bf950be`: (1) `crates/libra-core/src/utils/client_storage.rs:2217-2222` (`open_after_type_read`) still collapses DB busy / pending-repair errors past the 5s budget into `StorageOpenError::Config(StorageConfigFailure { variable: "LIBRA_STORAGE_TYPE" })`, causing both `LBR-IO-001` (`fetch`) and `LBR-IO-002` (`crates/libra-core/src/internal/tag.rs:326`, Comment #1 `TC-2987`); (2) `src/command/fetch.rs:2280,6603-6604` still swallows DB errors via `Err(_)` and `.ok()?` into `fatal: no configured remote for the current branch`; (3) `src/cli.rs:5133-5159` (`I1063-06`) still prints `replayed N ... but more remain` / failed repair warnings on stderr of exit-0 commands; (4) `GII-15` wrote zero new code/tests, left AC1-AC6 unchecked, and skipped AC3's 20-dir `tc1375` loop and AC4's cloud marker preflight.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected Behavior #2 & AC2: `crates/libra-core/src/utils/client_storage.rs:2217-2222` still fails with `failed to read object storage configuration for LIBRA_STORAGE_TYPE` (`LBR-IO-001`) past the 5s busy budget instead of naming the pending object-index repair queue / busy DB deterministically.
  - Body Minimal Reproduction & AC1/AC4: `src/command/fetch.rs:2280,6603-6604` (`default_fetch_remote`) still swallows DB errors with `.ok()?` into `fatal: no configured remote for the current branch`; `GII-15` wrote zero new tests, skipped AC3 20-dir `tc1375` loop & AC4 cloud marker preflight, left AC1-AC6 unchecked, and never verified the 10x bare-clone `fetch --tags` repro or `t5525#2`.
  - Body AC3: `src/cli.rs:5133-5159` (`I1063-06`) still prints `replayed N ... but more remain` / failed preflight warnings on stderr of exit-0 commands.
  - Comment #1 (`TC-2987`, `t7004-tag.sh#94`): `git tag -s -F sigmsgfile file-signed-tag` failing with `LBR-IO-002: failed to store annotated tag object: failed to read storage configuration for LIBRA_STORAGE_TYPE` via `crates/libra-core/src/internal/tag.rs:326` is unreferenced and unverified.
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/client_storage.rs:2185-2240`
  - `crates/libra-core/src/internal/tag.rs:320-335`
  - `src/command/fetch.rs:2270-2295`
  - `src/command/fetch.rs:6600-6615`
  - `src/cli.rs:5101-5162`
  - `tests/command/fetch_test.rs`
  - `tests/command/tag_test.rs`
  - `tests/command/cloud_test.rs`
  - `docs/development/plan/plan-20261117-global-init-infra.md`
  - `docs/development/plan/issues/1063.md`
- **实施步骤**：
  1. In `crates/libra-core/src/utils/client_storage.rs:2195-2230`, split `StorageConfigResolutionError` busy/lock/pending-repair failures from genuine missing/invalid `LIBRA_STORAGE_TYPE` config: inspect pending object-index repair markers when a DB busy/timeout occurs and return a dedicated `StorageOpenError` variant whose diagnostic explicitly names the busy repository store / pending object-index repair queue (updating `crates/libra-core/src/internal/tag.rs:326` and CLI error mapping so `TC-2987` / `tag -s` never misreports `LIBRA_STORAGE_TYPE`).
  2. In `src/command/fetch.rs:2275-2291,6603-6613`, change `default_fetch_remote()` to return `CliResult<Option<String>>` (removing `.ok()?` and `Err(_)` swallowing on `ConfigKv::get_current_remote()` / `ConfigKv::all_remote_configs()`), retrying transient busy storage errors via the shared config retry policy and surfacing real storage errors cleanly instead of `fatal: no configured remote for the current branch`.
  3. In `src/cli.rs:5133-5159` (`repair_pending_object_index_updates_before_command`), stop emitting `RepairPendingWarning::Partial` and non-fatal `RepairPendingWarning::Failed` to stderr on exit-0 non-cloud commands (log via `tracing::debug!` instead) while preserving fail-closed `CliError::fatal` with the pending-repair-queue message whenever `require_complete == true` (`cloud` / `agent clean`), satisfying Body AC3 without breaking `I1063` safety.
  4. Implement all 5 previously skipped `GII-15` tests (`local_mirror_fetch_survives_storage_type_read_lock`, `local_mirror_fetch_never_reports_storage_config_error`, 10x bare-clone `fetch --tags` loop, 20-dir `tc1375` mirror+fetch loop, cloud marker preflight fail-closed & silent non-cloud exit-0 stderr check) plus a `TC-2987` (`tag -s`) busy-contention diagnostic regression test across SQLite and pure-Redb; update `docs/development/plan/plan-20261117-global-init-infra.md#GII-15`, `docs/development/plan/issues/1063.md`, `docs/error-codes.md` (if any stable code description changes), and `plan-status.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC1 & AC4): Repeating the bare-clone `fetch --tags` reproduction 10 times in fresh directories AND running the 20-directory `tc1375` mirror-clone + `fetch remote_one` loop yield 100% exit-0 success with zero `LBR-IO-001`, `LBR-IO-002`, `LBR-REPO-002`, or bogus `no configured remote for the current branch` failures on both SQLite and pure-Redb.
  - [x] AC2 (Body AC2 & Comment #1 `TC-2987`): When repository storage contention exceeds the busy retry budget or a pending object-index repair queue blocks an operation, `ClientStorage::open_after_type_read` (and callers such as `crates/libra-core/src/internal/tag.rs:326` for `tag -s`) NEVER misreport `failed to read object storage configuration for LIBRA_STORAGE_TYPE`; instead it emits a deterministic error naming the busy repository database / pending object-index repair queue.
  - [x] AC3 (Body AC3): `src/cli.rs:5133-5159` does NOT print object-index repair drain warnings (`replayed N ... but more remain` / non-fatal replay failure) on stderr of exit-0 non-cloud repository commands (routing non-fatal replay notices to `tracing::debug!`), while keeping fail-closed enforcement + clear pending-queue error for `require_complete` (`cloud`/`agent clean`).
  - [x] AC4: `src/command/fetch.rs:2275-2291,6603-6613` propagates storage/DB read errors from `ConfigKv::get_current_remote()` and `ConfigKv::all_remote_configs()` (instead of swallowing them via `Err(_)` / `.ok()?` into `fatal: no configured remote for the current branch`), and all 5 previously skipped `GII-15` tests + `TC-2987` `tag -s` busy-lock test pass on SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run -p libra-core --lib -E 'test(/utils::client_storage::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/utils::client_storage::/)'`
  - `cargo nextest run --test command_test -E 'test(/command::fetch_test::/) | test(/command::tag_test::/) | test(/command::cloud_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::fetch_test::/) | test(/command::tag_test::/) | test(/command::cloud_test::/)'`
  - `cargo nextest run --test compat_error_codes_doc_sync`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-13] Issue #942: clone --template: add --template=<dir> forwarding to internal init (Comment #1 / TC-3565) and close #942

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. Issue body (`init --template` missing or `ENAMETOOLONG` warns and initializes) is implemented by `GII-06` (`src/command/init.rs:813-828`). Still missing on `bf950be`: Comment #1 (`TC-3565`, `t0003-attributes.sh#32/#33`) — `src/command/clone.rs` (`CloneArgs`, lines 66-220) has NO `--template` CLI option and hardcodes `template: None` at `src/command/clone.rs:2579`, causing `libra clone --template= --bare . bare.git` to fail with exit 129 (`LBR-CLI-002`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-3565`, `t0003-attributes.sh#33`): `libra clone --template= --bare . bare.git` fails with exit 129 because `CloneArgs` lacks `--template` (`src/command/clone.rs:2579` hardcodes `template: None`), plus documenting the `GIT_INDEX_FILE=../.git/index` D-layout dependency.
- **目标文件与锚点**：
  - `src/command/clone.rs:65-175`
  - `src/command/clone.rs:2570-2595`
  - `src/command/init.rs:811-830`
  - `tests/command/clone_cli_test.rs`
  - `tests/command/clone_test.rs`
  - `tests/command/init_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
- **实施步骤**：
  1. Add `#[clap(long = "template", value_name = "TEMPLATE-DIRECTORY")] pub template: Option<String>` to `CloneArgs` in `src/command/clone.rs` (preserving clap help/EXAMPLES cleanliness), resolve any relative `--template` path against the caller's original cwd before `clone` changes directory, and pass `template: args.template.clone()` into `InitArgs` at `src/command/clone.rs:2579`.
  2. Verify that `clone --template=` skips default hooks/exclude templates, `clone --template=/nonexistent` (and 10,001-char `ENAMETOOLONG`) prints `warning: templates not found in <path>` and still completes the clone, and `clone --template=<dir>` copies template contents (respecting `init.rs` self-reference guards) on both SQLite and pure-Redb.
  3. Add regression tests in `tests/command/clone_cli_test.rs` and `tests/command/clone_test.rs` covering `clone --template= --bare . bare.git` (`TC-3565` setup #32 + `check-attr --cached` with Libra index path), missing template warning, and existing template copy; confirm `GII-06` `init --template` tests pass on both backends.
  4. Update `COMPATIBILITY.md` (recording `clone --template` support and `TC-3565` `GIT_INDEX_FILE=../.git/index` D-layout note), `docs/commands/clone.md`, and sync `../libra-backend` via `python3 scripts/sync-libra-command-docs.py --libra-root ../libra --write --only clone`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --template=<template-directory>` (including empty `--template=`, missing/ENAMETOOLONG path warning + continue, and existing template directory copying) is accepted on `CloneArgs` and forwarded to internal `init` (`src/command/clone.rs:2579`).
  - [x] AC2 (Comment #1, `TC-3565` / `t0003-attributes.sh#32,#33`): `libra clone --template= --bare . bare.git` exits 0 and creates a bare clone with no template hooks/exclude copied, unblocking `cd bare.git` and `check-attr --cached` (with `GIT_INDEX_FILE=../.git/index` D-layout boundary explicitly documented in `COMPATIBILITY.md`).
  - [x] AC3 (Body AC1-AC5): Regression tests verify `init --template=/nonexistent`, `init --template=missing-relative`, `init --template=<10001-char ENAMETOOLONG>`, `init --template=<existing>`, AND `clone --template=` / `--template=/nonexistent` / `--template=<existing>` on both SQLite and pure-Redb.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/clone.md`, `docs/commands/init.md`, and `../libra-backend` (`sync-libra-command-docs.py --only clone`) are synchronized and `compat_help_examples_banner` / `compat_command_docs_examples_section` pass.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::clone_cli_test::/) | test(/command::clone_test::/) | test(/command::init_test::.*template/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::clone_cli_test::/) | test(/command::clone_test::/) | test(/command::init_test::.*template/)'`
  - `cargo nextest run --test compat_help_examples_banner --test compat_command_docs_examples_section --test compat_matrix_alignment`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-14] Issue #944: global --bare: enforce worktree-required refusal across all commands (AC3), verify config immutability (AC6), and close #944

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — global `--bare` worktree-required refusal guard across all commands pre-mutation (with `diff`/`grep`/`reset --soft`/`apply`/`diff-index` bare-capable exceptions), `init` bare inheritance, and `core.bare` config immutability (`GII-04` AC6); SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GIC-17`
- **基线现状（`bf950be`）**：Partial. `GII-04` added `--bare` on the root CLI (`src/cli.rs:7065-7069`) and wired `global_bare_context_active()` ONLY in `init`, `rev-parse` (`src/command/rev_parse.rs:1039`), `status` (`src/command/status.rs:930`), and `maintenance` (`src/command/maintenance.rs:636`). Still missing on `bf950be`: `crates/libra-core/src/utils/util.rs:67-69,765-820` (`try_get_paths_full_with_storage_lookup` / `require_repo`) and ALL other worktree-requiring commands (`add`, `commit`, `checkout`, `switch`, `diff`, `reset`, `restore`, `rm`, `mv`, `merge`, `rebase`, `stash`, `clean`, `cherry-pick`, `revert`, `am`, `apply`, `bisect`, `grep`) ignore `global_bare_context_active()` and silently operate on a normal worktree, violating AC3; `GII-04` also skipped AC6 config-immutability verification and left `plan-status.md:1520` pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC3: `global_bare_context_active()` is not wired into `util.rs` discovery or worktree-requiring commands (`add`, `commit`, `checkout`, `diff`, `reset`, `restore`, etc.), which silently ignore global `--bare` and mutate/read the normal worktree.
  - Historical card deviations (`GII-04`): skipped AC6 (`core.bare` config-table immutability verification) and failed to update `plan-status.md:1520` from pending.
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/util.rs:58-95`
  - `crates/libra-core/src/utils/util.rs:765-830`
  - `src/cli.rs:7060-7100`
  - `src/command/status.rs:925-940`
  - `src/command/rev_parse.rs:1035-1058`
  - `src/command/reset.rs:1077-1108`
  - `tests/command/init_test.rs`
  - `tests/command/cli_error_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/plan-20261117-global-init-infra.md:535-590`
  - `docs/development/plan/plan-status.md:1515-1530`
- **实施步骤**：
  1. Extend the shared bare/worktree classifier introduced in `GIC-17` (`crates/libra-core/src/utils/util.rs::is_effective_bare_repository` / `has_effective_work_tree`) so `global_bare_context_active()` marks the invocation as bare unless overridden by an explicit `--work-tree` / `GIT_WORK_TREE` (matching Git's `setup.c` precedence: `--work-tree`/`GIT_WORK_TREE` > `--bare` > `core.bare`).
  2. Enforce the bare/worktree-required guard centrally in `src/cli.rs` dispatch preflight (using a declarative `requires_work_tree(&Commands)` classification table matching Git's `NEED_WORK_TREE`, with fine-grained checks for dual-mode commands like `reset --soft`, `diff <commit> <commit>`, `grep <rev>`, and `log`) AND in `crates/libra-core/src/utils/util.rs` worktree helpers so no worktree-requiring command can silently bypass `--bare` and touch the working tree.
  3. Ensure `libra --bare <cmd>` when invoked inside a non-bare repo's root resolves `.libra` (or bare storage if present) read-only/bare without writing `core.bare=true` to `config_kv` (`GII-04` AC6), on both SQLite and pure-Redb.
  4. Add comprehensive integration tests in `tests/command/init_test.rs` and `tests/command/cli_error_test.rs` exercising `libra --bare` against `init`, `status`, `add`, `commit`, `checkout`, `switch`, `diff`, `reset`, `restore`, `merge`, `stash`, `rev-parse --is-bare-repository`, and asserting `core.bare` remains unchanged (`false`) in `config_kv`; update `docs/development/plan/plan-20261117-global-init-infra.md#GII-04`, `docs/development/plan/plan-status.md:1520`, `COMPATIBILITY.md`, and `../libra-backend` docs.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC1/AC2): `libra --bare init newdir` and `libra init --bare newdir` both exit 0 and create identical bare repositories (on SQLite and pure-Redb).
  - [x] AC2 (Body AC3): Running ANY worktree-requiring command with global `--bare` (without an explicit `--work-tree`/`GIT_WORK_TREE` override) — including `add`, `commit`, `checkout`, `switch`, `diff` (working-tree), `reset` (`--hard`/`--mixed`/`--merge`/`--keep`), `restore`, `rm`, `mv`, `merge`, `rebase`, `stash`, `clean`, `cherry-pick`, `revert`, `am`, `apply`, `bisect`, `grep` (working-tree), and `status` — fails closed with a clear `'this operation must be run in a work tree'` error (non-zero exit) and NEVER mutates or reads the worktree.
  - [x] AC3 (`GII-04` AC6 deviation): Running `libra --bare <cmd>` on an existing non-bare repository NEVER writes or mutates `core.bare` in `config_kv` (verified before/after across SQLite and pure-Redb).
  - [x] AC4 (Body AC4 & closeout): `t/t0001-init.sh#32` (`TC-1695`) bare-init assertions pass (with the `newdir/refs` D-layout note documented in `COMPATIBILITY.md`), `GII-04` AC6 is verified, `plan-status.md:1520` is updated, and `../libra-backend` docs are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::init_test::/) | test(/command::cli_error_test::/) | test(/command::rev_parse_test::/) | test(/command::reset_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::init_test::/) | test(/command::cli_error_test::/) | test(/command::rev_parse_test::/) | test(/command::reset_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-15] Issue #945: aliases: implement !<shell> alias execution (DEFER-GII-01) and Git-layout [alias] config fallback (TC-1697 / TC-2378) for #945

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — `!<shell>` alias execution (repo root cwd, `GIT_PREFIX`, arg forwarding, exit code & trace propagation, closing `DEFER-GII-01`) + read-only Git-layout `[alias]` fallback (`.git/config`, bare `config`, `GIT_DIR/config`, `GIT_CONFIG_GLOBAL`, `~/.gitconfig`, XDG git config; `TC-1697`/`TC-2378`); SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. `GII-05` implemented plain command alias expansion and 16-level recursion detection in `src/cli.rs:554-618`. Still missing on `bf950be`: (1) `src/cli.rs:587-592` explicitly refuses `!`-prefixed shell aliases with `LBR-CLI-002` (`shell alias '<name>' is not supported`) under `DEFER-GII-01` (violating Expected Behavior 2 & AC2); (2) reading `[alias]` from a Git-layout repository `config` file (Expected Behavior 3, AC3, AC4 `t0001#5` / `TC-1697`) is unimplemented; (3) `issues/1052.md` still tracks `DEFER-I1052-06` (`TC-2378` `rbs` alias) and `DEFER-I1052-15` (`TC-1697` `aliasedinit`) as deferred/unimplemented.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected Behavior 2 & AC2 (`DEFER-GII-01`): `!<shell>` external command aliases (`libra config alias.say '!echo hi'` -> `libra say` prints `hi`) are explicitly refused with `LBR-CLI-002` at `src/cli.rs:587-592`.
  - Body Expected Behavior 3, AC3 & AC4 (`TC-1697`, `t0001-init.sh#3/#4/#5`): honouring `[alias]` entries written to a Git-layout repository `config` file is not implemented.
  - Comment #1 (`TC-2378`, `t3428-rebase-signoff.sh#2` `rbs` alias) & historical deferrals `DEFER-I1052-06` / `DEFER-I1052-15` in `issues/1052.md`.
- **目标文件与锚点**：
  - `src/cli.rs:554-635`
  - `crates/libra-core/src/internal/config.rs`
  - `tests/command/cli_error_test.rs`
  - `tests/command/init_test.rs`
  - `tests/command/rebase_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/plan-20261117-global-init-infra.md`
  - `docs/development/plan/issues/1052.md`
- **实施步骤**：
  1. Replace the `value.starts_with('!')` hard refusal in `src/cli.rs:587-592` with Git-compatible shell alias execution: strip the leading `'!'`, locate the repo top-level (if inside a non-bare worktree) and compute `GIT_PREFIX` (relative path from toplevel to original cwd, with trailing `/` if non-empty), execute via `/bin/sh -c '<body_without_bang> "$@"' _ <extra_args...>` on Unix (or `cmd /C` on Windows) without mutating the repository database, and propagate the child process exit status cleanly (honoring `GIC-06` trace hooks if active).
  2. Add a read-only Git-layout `[alias]` fallback reader in `src/cli.rs::expand_git_aliases` (reusing the safe bounded INI parser from `src/internal/protocol/local_client.rs` or `crates/libra-core/src/internal/config.rs`) that checks `<storage_root>/config` (for bare repos and `.libra/config` / enclosing bare `config` when invoked from a nested subdirectory like `t0001#5`) whenever `alias.<name>` is not found in Libra's DB config, never mutating the DB and honoring `-c` > Libra DB > Git-layout `config` > global > system precedence.
  3. Add integration tests in `tests/command/cli_error_test.rs` and `tests/command/init_test.rs` covering: (a) `alias.say = '!echo hi'` and argument forwarding `alias.args = '!printf "%s:%s\n"'`, exit-code propagation (`!exit 42`), and `GIT_PREFIX` in subdirectories; (b) `t0001#3/#4/#5` (`TC-1697` bare repo `[alias] aliasedinit = init` written to `config` then `mkdir p && cd p && libra aliasedinit`); (c) `TC-2378` (`alias.rbs = rebase --signoff` invoked via `libra rbs`); (d) recursive alias refusal.
  4. Close `DEFER-GII-01` in `docs/development/plan/plan-20261117-global-init-infra.md`, reconcile `DEFER-I1052-06`/`DEFER-I1052-15` in `docs/development/plan/issues/1052.md`, and update `COMPATIBILITY.md` + `../libra-backend` docs (including shell-alias security note matching Git's `alias.*` contract).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC1 & Comment #1 `TC-2378`): Plain command aliases (`alias.aliasedinit = init`, `alias.rbs = rebase --signoff`, etc.) expand in Git scope precedence (CLI `-c` > local > global > system), reject recursive aliases (`alias.foo = foo`), and work in nested/bare repos (`t0001#3/#4/#5`, `t3428#2`).
  - [x] AC2 (Body Expected Behavior 2 & AC2, `DEFER-GII-01`): `!`-prefixed shell aliases (`libra config alias.say '!echo hi'`, `libra say`, plus positional argument forwarding `libra say a b` and `GIT_PREFIX` / repo-toplevel cwd semantics) execute through the platform shell (`/bin/sh -c` on Unix, `cmd /C` on Windows) and propagate the exact child exit code (and emit `trace: run_command:` when tracing is enabled).
  - [x] AC3 (Body Expected Behavior 3 & AC3/AC4, `TC-1697` / `t0001#5`): When a repository (bare or worktree) contains a Git-layout `config` file with an `[alias]` section (e.g. `echo "[alias] aliasedinit = init" >> config`), `expand_git_aliases` reads `[alias]` entries from that Git-layout `config` file as a read-only compatibility fallback (lower precedence than explicit Libra DB local config or `-c`), so `mkdir p && cd p && libra aliasedinit` succeeds in a bare repo.
  - [x] AC4: Regression tests pass on both SQLite and pure-Redb, and `DEFER-GII-01` (`plan-20261117-global-init-infra.md`), `DEFER-I1052-06`/`DEFER-I1052-15` (`issues/1052.md`), `COMPATIBILITY.md`, and `../libra-backend` docs are updated.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::cli_error_test::/) | test(/command::init_test::/) | test(/command::rebase_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::cli_error_test::/) | test(/command::init_test::/) | test(/command::rebase_test::/)'`
  - `cargo nextest run --test compat_matrix_alignment`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-16] Issue #948: init/config: write repositoryformatversion=1 + extensions.objectformat for non-sha1 repos and validate extensions.* on config write (#948 / TC-1706)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. `GII-09`/`GII-20`/`GII-22` implemented `validate_repository_format_for_storage` in `src/cli.rs:233-373` (which already checks v0+`extensions.objectformat`/`extensions.refstorage` and invalid extension values on read). Still missing on `bf950be`: (1) `src/command/init.rs:2805,2814` (Redb `init_config_with_store`) and `src/command/init.rs:2868,2877` (SQLite `init_config`) STILL hardcode `core.repositoryformatversion = 0` and NEVER write `extensions.objectformat` for sha256/blake3 (explicitly Out of scope in `GII-09`), so `TC-1706` (`init --object-format=sha256` -> `config core.repositoryformatversion 0` -> `rev-parse --show-object-format`) silently prints `sha256` instead of failing; (2) `src/cli.rs:7082-7085` exempts `Commands::Config` from preflight validation AND `src/command/config.rs:2199` has zero write-time validation for `extensions.objectformat`/`extensions.refstorage`, so `libra config extensions.objectformat garbage` exits 0.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC1, AC2 & AC4 (`t/t0001-init.sh#60` / `TC-1706` & sibling `extensions.refStorage` test): `libra init --object-format=sha256` still writes `core.repositoryformatversion=0` without `extensions.objectformat=sha256` (explicitly Out of scope in `GII-09`), so downgrading to v0 and running `rev-parse --show-object-format` succeeds instead of failing.
  - Body AC3: `libra config extensions.objectformat garbage` exits 0 because `Commands::Config` skips format validation (`src/cli.rs:7082-7085`) and `src/command/config.rs` lacks write-time validation of `extensions.objectformat` / `extensions.refstorage`.
- **目标文件与锚点**：
  - `src/command/init.rs:2795-2917`
  - `src/command/config.rs:766-810`
  - `src/command/config.rs:2192-2225`
  - `src/cli.rs:233-374`
  - `src/cli.rs:7080-7088`
  - `tests/command/init_test.rs`
  - `tests/command/config_test.rs`
  - `tests/command/rev_parse_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/plan-20261117-global-init-infra.md`
- **实施步骤**：
  1. In `src/command/init.rs:2803-2916`, update BOTH `init_config_with_store` (Redb) and `init_config` (SQLite) so that when `object_format != "sha1"` (i.e. `sha256` or `blake3`), fresh `init` writes `core.repositoryformatversion = "1"` and `extensions.objectformat = object_format` in addition to `core.objectformat = object_format` (preserving `core.repositoryformatversion = "0"` and no `extensions.objectformat` for `sha1`). Audit `init` tests and `init --from-git-repository` / `clone` so existing sha1 tests remain unchanged and sha256 tests expect v1 + `extensions.objectformat`.
  2. In `src/command/config.rs` (`set`, `--add`, `--replace-all`, `config import` around lines 766-805, 2199, 4849, 6472), add write-time validation for `extensions.objectformat` (accepting only valid `object_format::parse_config_value` values matching the repo's immutable `core.objectformat` on local scope, rejecting garbage with `fatal: invalid value for 'extensions.objectformat': '<value>'`, exit 128) and `extensions.refstorage` (accepting only valid ref-storage values or rejecting invalid ones with `fatal: invalid value for 'extensions.refstorage': '<value>'`, exit 128), while keeping `Commands::Config` exempted from whole-repo v0+v1-extension preflight in `src/cli.rs:7082` so `config core.repositoryformatversion 0` still succeeds.
  3. Verify `src/cli.rs:321-372` (`validate_repository_format_for_storage`) emits Git's exact message shape (`repo version is 0, but v1-only extension found: ...`) for both `extensions.objectformat` and `extensions.refstorage` (and check that `extensions.noop` from `t0410#3` is recognized as valid in v1 while unrecognized extensions still fail closed) across both SQLite and Redb.
  4. Add end-to-end tests in `tests/command/init_test.rs`, `tests/command/config_test.rs`, and `tests/command/rev_parse_test.rs` covering `TC-1706` (`t0001#60`), the sibling `extensions.refstorage` v0 failure, `libra config extensions.objectformat garbage` write rejection, and backward compatibility with legacy v0 sha256 repos; update `COMPATIBILITY.md`, `docs/development/plan/plan-20261117-global-init-infra.md#GII-09`, and `../libra-backend` docs.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC1): `libra init --object-format=sha256` (and `blake3`, or `GIT_DEFAULT_HASH=sha256` / `init.defaultObjectFormat=sha256`) writes `core.repositoryformatversion = 1` AND `extensions.objectformat = sha256` (alongside `core.objectformat = sha256`) in both SQLite (`init_config`) and Redb (`init_config_with_store`); `sha1` repos continue to write `core.repositoryformatversion = 0` without `extensions.objectformat`. Legacy existing v0 sha256 repos without `extensions.objectformat` keep opening cleanly without breaking migration.
  - [x] AC2 (Body AC2 & AC4, `t/t0001-init.sh#60` / `TC-1706` & sibling `extensions.refStorage`): After `libra init --object-format=sha256 r && cd r && libra config core.repositoryformatversion 0`, running `libra rev-parse --show-object-format` (and any other repo command) fails with exit 128 (`LBR-REPO-002`) and Git's diagnostic shape `fatal: repo version is 0, but v1-only extension found: ...objectformat...`; the sibling `extensions.refstorage` with `core.repositoryformatversion 0` fails identically.
  - [x] AC3 (Body AC3): `libra config extensions.objectformat garbage` (and `--add`, `--replace-all`, `config import`, plus invalid `extensions.refstorage`) fails closed on write with exit 128 and `fatal: invalid value for 'extensions.objectformat': 'garbage'` without modifying the repository config store, while `libra config core.repositoryformatversion 0` remains allowed so format-version downgrade tests work.
  - [x] AC4: Dual-backend parity verified on SQLite and pure-Redb, `GII-09` Out-of-scope note in `plan-20261117-global-init-infra.md` is closed, and `COMPATIBILITY.md` + `docs/commands/init.md` + `docs/commands/config.md` + `../libra-backend` docs are synchronized.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::init_test::/) | test(/command::config_test::/) | test(/command::rev_parse_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::init_test::/) | test(/command::config_test::/) | test(/command::rev_parse_test::/)'`
  - `cargo nextest run --test compat_matrix_alignment --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-17] Issue #987: GIT_DIR/GIT_WORK_TREE: honor explicit worktree override over core.bare=true in reset/status/rev-parse (TC-2569) and close #987

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — explicit `--work-tree` / non-empty `GIT_WORK_TREE` overriding `core.bare=true` and global `--bare` per Git `setup.c` precedence across `status`/`rev-parse`/`reset` (`TC-2569` / `t7103#7`, closing `issues/536.md` `RS-02` delegation); SQLite + pure-Redb green; **closes `GIC` 18/18 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial. `GII-03` implemented `GIT_DIR` and `GIT_WORK_TREE` discovery and fail-closed `LBR-REPO-001`/128 on nonexistent `GIT_DIR` (`src/cli.rs:772,789`, `crates/libra-core/src/utils/util.rs:769-776`). Still missing on `bf950be`: Comment #1 (`TC-2569`, `t7103-reset-bare.sh#7`, explicitly delegated here by `issues/536.md` `RS-02`) — `src/command/reset.rs:1077-1107` (`is_bare_repository()`), `src/command/status.rs:1427-1442`, and `src/command/rev_parse.rs:1036-1057` ONLY check `core.bare` (ignoring `util::global_work_tree_override()` / `GIT_WORK_TREE` / `core.worktree`), so `GIT_WORK_TREE=$PWD/worktree GIT_DIR=$PWD/.libra libra reset --hard` on a bare repo fails with `ResetError::WorkTreeRequired`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-2569`, `t7103-reset-bare.sh#7`): `GIT_WORK_TREE=$PWD/worktree GIT_DIR=$PWD/.git reset --hard` on a bare repository (`core.bare=true`) was excluded from `issues/536.md` `RS-02` (delegated to `#987`/`#801`) and unfixed by `GII-03`; `src/command/reset.rs:1077`, `src/command/status.rs:1427`, and `src/command/rev_parse.rs:1036` still ignore `util::global_work_tree_override()` and fail with `ResetError::WorkTreeRequired`.
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/util.rs:71-95`
  - `crates/libra-core/src/utils/util.rs:765-777`
  - `src/command/reset.rs:1077-1108`
  - `src/command/status.rs:1424-1443`
  - `src/command/rev_parse.rs:1036-1058`
  - `tests/command/reset_test.rs`
  - `tests/command/status_test.rs`
  - `tests/command/rev_parse_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/plan/issues/536.md`
- **实施步骤**：
  1. Add a shared helper in `crates/libra-core/src/utils/util.rs` (e.g. `has_explicit_work_tree_override() -> bool` checking `global_work_tree_override().is_some()` or non-empty `GIT_WORK_TREE`, plus checking `core.worktree` in `ConfigKv` when appropriate) and expose a unified effective-bare check matching Git's `is_bare_repository()` semantics: an explicit `--work-tree` / `GIT_WORK_TREE` supplies a worktree and overrides `core.bare=true`.
  2. Update `src/command/reset.rs:1077-1107` (`is_bare_repository`), `src/command/status.rs:1427-1442` (`is_bare_repository`), and `src/command/rev_parse.rs:1036-1057` (`is_bare_repository`) to consult the shared effective-bare helper so `GIT_WORK_TREE=<dir> GIT_DIR=<bare> libra reset --hard` populates `<dir>` cleanly, `status` inspects `<dir>`, and `rev-parse --is-bare-repository` returns `false` when `--work-tree`/`GIT_WORK_TREE` is set. Also audit `reset --hard` worktree checkout paths to verify they write into `util::try_get_workdir()` (the overridden `GIT_WORK_TREE`) rather than `cur_dir()` or `git_dir.parent()`.
  3. Add integration tests in `tests/command/reset_test.rs`, `tests/command/status_test.rs`, and `tests/command/rev_parse_test.rs` covering `TC-2569` (`t7103-reset-bare.sh#7` with both `GIT_DIR`/`GIT_WORK_TREE` env vars and `--git-dir`/`--work-tree` flags, verifying `worktree/file` contents and `reset --hard` failure when `GIT_WORK_TREE` is absent) and `TC-1812` (`GIT_DIR=<clone1>/.libra libra merge` from another repo cwd without touching cwd), on SQLite and pure-Redb.
  4. Update `COMPATIBILITY.md`, `docs/development/plan/issues/536.md` (`RS-02` note), and `docs/development/plan/plan-20261117-global-init-infra.md#GII-03`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Comment #1, `TC-2569` / `t7103-reset-bare.sh#7`): On a bare repository (`core.bare=true`), `GIT_WORK_TREE=$PWD/worktree GIT_DIR=$PWD/<bare-repo> libra reset --hard` (and `--git-dir` / `--work-tree` CLI equivalents) succeeds with exit 0, updates `worktree/file` to match `HEAD`, and prints `HEAD is now at <short-oid> <subject>` instead of failing with `ResetError::WorkTreeRequired`.
  - [x] AC2: Shared bare/worktree classification (`util::has_explicit_work_tree()` / `is_effective_bare_repository()`) is used consistently across `reset.rs`, `status.rs`, and `rev_parse.rs` (`--is-bare-repository` returns `false` and `--is-inside-work-tree` returns `true` when `GIT_WORK_TREE` / `--work-tree` is explicitly set against a `core.bare=true` repo, matching Git 2.56; without an explicit worktree, `core.bare=true` still rejects `reset --hard`/`--mixed` and `status`).
  - [x] AC3 (Body AC1-AC4): Regression tests verify `GIT_DIR` targeting another repo (never mutating cwd repo), nonexistent `GIT_DIR` failing with exit 128 `not a git repository`, `GIT_DIR` + `GIT_WORK_TREE` bare-repo `reset --hard` / `status` / `rev-parse` (`TC-2569`), and `TC-1812` (`t5402`) cross-repo merge via `GIT_DIR` on both SQLite and pure-Redb.
  - [x] AC4: `COMPATIBILITY.md`, `docs/development/plan/issues/536.md` (`RS-02` delegation), and `docs/development/plan/plan-20261117-global-init-infra.md#GII-03` are updated and synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/command::reset_test::/) | test(/command::status_test::/) | test(/command::rev_parse_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::reset_test::/) | test(/command::status_test::/) | test(/command::rev_parse_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [GIC-18] Issue #1014: symlinks: verify t6415#23 dir-to-symlink merge (TC-1931), full ScanResult unit tests, and 5-cmd loop matrix (GII-21 AC5-AC8 / #1014)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05 — fixed real leading-symlink `ELOOP` bugs in `status.rs`, `add.rs`, and `reset.rs` (`reset --hard` over mutual symlink loop); verified 5-cmd mutual symlink loop matrix, `t6415#23` / `TC-1931` dir-to-symlink merge, and `GII-21` AC5–AC8 `ScanResult` completeness) | **Priority**: `P1` | **Kind**: `verify_and_test` | **Depends on**: 无
- **基线现状（`bf950be`）**：Core scanning fixes landed (`GII-11` leading-symlink checks tested at `tests/command/status_test.rs:4999`, `op_test.rs:2461`, `checkout_test.rs:8118`, `switch_test.rs:2241`, covering Comment #1 `TC-2769`; `IN-01` `snapshot.rs::hash_file` `symlink_metadata` fixes tested at `snapshot.rs:1619-1717`, `add_test.rs:6876-7008`, `init_test.rs:3905`, covering Comment #1 `TC-3277`). Still missing on `bf950be`: `GII-21` explicitly skipped AC5/AC6 (`dir_to_symlink_merge_keeps_nested_file` for `t/t6415-merge-dir-to-symlink.sh#23` / `TC-1931`, Body AC3) and AC7/AC8 (`scan_completes_full_on_dangling_symlink`, `scan_completes_full_on_leading_symlink_loop` in `snapshot.rs`); no single test verifies the full 5-command mutually-referential symlink matrix (`status`/`add -A`/`commit`/`reset --hard`/`checkout`) from Body AC1/AC2; and `DEFER-IN-02` / `IN-02/05` in `issues/550.md` remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC3 / Impact (`t/t6415-merge-dir-to-symlink.sh#23`, `TC-1931`): `GII-21` AC5/AC6 merge verification test (`dir_to_symlink_merge_keeps_nested_file`) was explicitly skipped in `GII-21` deviation notes and does not exist in `tests/`.
  - Historical card deviation (`GII-21` AC7/AC8): `scan_completes_full_on_dangling_symlink` and `scan_completes_full_on_leading_symlink_loop` unit tests are unchecked and omitted.
  - Body AC1/AC2: unified end-to-end verification of all five commands (`status --short`, `add -A`, `commit`, `reset --hard`, `checkout`) on the mutually-referential symlink repro (`a/b -> b-2`, `a/b-2 -> b`).
  - Historical audit cards (`issues/550.md`): `IN-02`, `IN-04`, `IN-05`, `IN-06`, `IN-07`, and `DEFER-IN-02` remain pending/unaccepted.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/operation/snapshot.rs:1588-1718`
  - `src/command/merge.rs`
  - `tests/command/merge_test.rs`
  - `tests/command/status_test.rs:4995-5040`
  - `tests/command/op_test.rs:2460-2500`
  - `docs/development/plan/plan-20261117-global-init-infra.md`
  - `docs/development/plan/issues/550.md`
  - `docs/development/plan/plan-status.md`
- **实施步骤**：
  1. Add the two missing `GII-21` AC7/AC8 unit tests (`scan_completes_full_on_dangling_symlink` and `scan_completes_full_on_leading_symlink_loop`) in `crates/libra-core/src/internal/operation/snapshot.rs` asserting `ScanResult` completeness, mode `120000` blob hashes, and zero ELOOP errors.
  2. Add `dir_to_symlink_merge_keeps_nested_file` (`GII-21` AC5/AC6, reproducing `t/t6415-merge-dir-to-symlink.sh#23` / `TC-1931`) in `tests/command/merge_test.rs` (or `tests/command/merge_test/`), verifying merge succeeds, `a/b-2` is a symlink, and `a/b/c/d` is a regular file; if running the test exposes any bug in `src/command/merge.rs` worktree materialization when creating `a/b -> b-2` / `a/b-2 -> b`, fix it directly in `src/command/merge.rs`.
  3. Add an end-to-end 5-command mutually-referential symlink regression test (`issue_1014_mutual_symlink_loop_five_commands`) in `tests/command/status_test.rs` executing the exact Body Minimal Reproduction (`status --short`, `add -A`, `commit -m loop`, `reset --hard`, `checkout main`) and asserting exit 0 and mode `120000` staged index entries on both SQLite and pure-Redb.
  4. Check off `GII-21` AC5-AC8 in `docs/development/plan/plan-20261117-global-init-infra.md`, close `DEFER-IN-02` in `docs/development/plan/issues/550.md`, and update `docs/development/plan/plan-status.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1 (Body AC1/AC2): In a repository with mutually-referential symlinks (`a/b -> b-2`, `a/b-2 -> b` replacing tracked directories `a/b/c/d` and `a/b-2/c/d`), ALL five commands — `status --short`, `add -A`, `commit -m loop`, `reset --hard`, and `checkout main` — exit 0 without fatal `LBR-INTERNAL-001` / ELOOP, and `add -A` stages the symlinks as mode `120000` entries.
  - [x] AC2 (Body AC3 & `GII-21` AC5/AC6, `TC-1931` / `t/t6415-merge-dir-to-symlink.sh#23`): New integration test `dir_to_symlink_merge_keeps_nested_file` executes the `t6415#23` recursive merge scenario and verifies merge succeeds with `a/b-2` materialized as a symlink (`symlink_metadata().is_symlink()`) and `a/b/c/d` present as a regular file (and `test -h a/b-2` for `#24`), fixing any merge worktree-materialization bug if exposed.
  - [x] AC3 (`GII-21` AC7/AC8): Unit tests `scan_completes_full_on_dangling_symlink` and `scan_completes_full_on_leading_symlink_loop` in `crates/libra-core/src/internal/operation/snapshot.rs` verify `WorkspaceSnapshotter::scan_working_copy()` completes with `ScanResult` complete/non-partial and zero ELOOP errors.
  - [x] AC4 (Body AC4 & Comment #1 `TC-2769`/`TC-3277`): Symlink-to-missing-target, dir-to-symlink (`status_does_not_traverse_leading_symlinks`, `TC-2769`), and re-init in symlink-loop worktree (`in01_reinit_loop`, `TC-3277`) all pass on both SQLite and pure-Redb; `GII-21` deviation notes in `plan-20261117-global-init-infra.md` and `DEFER-IN-02` in `issues/550.md` are marked closed.
- **验证命令**：
  - `cargo nextest run -p libra-core --lib -E 'test(/internal::operation::snapshot::tests::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/internal::operation::snapshot::tests::/)'`
  - `cargo nextest run --test compat_symlink_basic --test command_test -E 'test(/dir_to_symlink_merge_keeps_nested_file/) | test(/issue_1014_/) | test(/status_does_not_traverse_leading_symlinks/) | test(/snapshot_scan_does_not_traverse_leading_symlinks/) | test(/command::add_test::in01_/) | test(/command::init_test::in01_/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test compat_symlink_basic --test command_test -E 'test(/dir_to_symlink_merge_keeps_nested_file/) | test(/issue_1014_/) | test(/status_does_not_traverse_leading_symlinks/) | test(/snapshot_scan_does_not_traverse_leading_symlinks/) | test(/command::add_test::in01_/) | test(/command::init_test::in01_/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`
