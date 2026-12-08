# Checkout, Switch, Restore & Sparse-Checkout — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（15 个）：`#551`、`#671`、`#676`、`#702`、`#704`、`#705`、`#714`、`#715`、`#718`、`#720`、`#721`、`#723`、`#724`、`#1008`、`#1037`。
> **当前状态（2026-12-08 Wave AH）**：**15/15 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

Checkout, Switch, Restore & Sparse-Checkout (`plan-20261205-checkout-switch-restore.md`) covers all 15 remaining open issues (`#551`, `#671`, `#676`, `#702`, `#704`, `#705`, `#714`, `#715`, `#718`, `#720`, `#721`, `#723`, `#724`, `#1008`, `#1037`) audited against `main@bf950be`. One card (`CSR2-05` / `#704`) already has its production implementation landed and requires verification + regression testing (`kind = "verify_and_test"`). The remaining 14 cards (`kind = "implementation"`) close every uncovered issue body item, comment `#K` requirement, and historical deferral across: (1) quick high-leverage CLI/plumbing fixes (`CSR2-15` restore `--pathspec-from-file` error conditions, `CSR2-04` `checkout -p` DWIM bypass, `CSR2-11` `advice.checkoutAmbiguousRemoteBranchName` + `^hint: `, `CSR2-10` `merge-base` 3+-commit & `--is-ancestor` arity + `rebase --onto <rev>...` multi-base diagnostic); (2) core 2-way switch & unborn-HEAD semantics (`CSR2-12` same-commit preservation, `CSR2-03` unborn/d-f `--detach` & `-b new origin` + `pack-refs` + unborn `cherry-pick --allow-empty`, `CSR2-02` `commit-graph` + all 6 `t4151`/`t3200` orphan sequences, `CSR2-09` `checkout --recurse-submodules` + `post-checkout` hook); (3) DWIM custom fetch refspecs, `checkout <branch> --`, and `switch --track=inherit|direct` (`CSR2-13`); (4) directory/symlink typechange materialization across `merge`/`rebase`/`reset --hard` (`CSR2-14`) followed by parallel-checkout workers + `GIT_TRACE2_EVENT` telemetry (`CSR2-07`, `CSR2-08`) and `filter.<driver>.process` delayed-checkout progress (`CSR2-06`); and (5) full `libra sparse-checkout` subcommands, cone/non-cone materialization, and sparse-aware `mv`/`rm`/`add`/`merge` (`CSR2-01`). Every card enforces SQLite + pure-Redb dual-backend parity and `COMPATIBILITY.md` + repo/website (`../libra-backend`) documentation sync.

- **建议波次顺序**：4-wave acyclic execution schedule minimizing file-level merge conflicts while front-loading P0s and independent quick wins:
- **Wave 1 (Parallel, 6 cards, no dependencies):** `CSR2-15` (P0, `#1037` `restore.rs`), `CSR2-12` (P0, `#723` `switch.rs` same-commit 2-way + `rebase.rs`), `CSR2-10` (P0, `#720` `merge_base.rs`/`util.rs`/`rebase.rs`), `CSR2-11` (P1, `#721` `switch.rs` DWIM advice), `CSR2-04` (P1, `#702` `checkout.rs` `-p` DWIM skip), `CSR2-05` (P2, `#704` `verify_and_test` annotated tag checkout).
- **Wave 2 (Parallel after Wave 1 deps, 3 P0 cards):** `CSR2-03` (P0, `#676` <- `CSR2-12`: unborn-HEAD unified 2-way checkout/detach/`-b`, `pack-refs`, unborn `cherry-pick`), `CSR2-13` (P0, `#724` <- `CSR2-11`: custom fetch-refspec DWIM, `checkout <branch> --`, `switch --track=inherit|direct`), `CSR2-14` (P0, `#1008` <- `CSR2-15`: dir<->symlink & non-empty dir replacement across `merge`/`rebase`/`reset --hard`).
- **Wave 3 (Parallel after Wave 2 deps, 4 cards):** `CSR2-02` (P1, `#671` <- `CSR2-03`: `commit-graph` + 6 `t4151`/`t3200` orphan sequences), `CSR2-09` (P1, `#718` <- `CSR2-03`: `checkout --recurse-submodules` + `post-checkout` hook), `CSR2-07` (P1, `#714` <- `CSR2-14`: parallel checkout workers + `GIT_TRACE2_EVENT` + file->dir typechange), `CSR2-06` (P2, `#705` <- `CSR2-14`: `filter.<driver>.process` delayed checkout & `Filtering content` progress).
- **Wave 4 (Final convergence, 2 cards):** `CSR2-08` (P1, `#715` <- `CSR2-07`: parallel checkout workers with leading-dir symlink replacement), `CSR2-01` (P1, `#551` <- `CSR2-02`, `CSR2-03`, `CSR2-13`, `CSR2-14`: full `sparse-checkout` subcommands, cone/non-cone materialization, and sparse-aware `mv`/`rm`/`checkout`/`merge`).

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `CSR2-01` | `#551` | `P1` | `implementation` | CSR2-02, CSR2-03, CSR2-13, CSR2-14 | `done / locally-accepted` | Implement `libra sparse-checkout` subcommands, cone/non-cone materialization, and sparse-aware `mv`/`rm`/`add`/`merge` |
| `CSR2-02` | `#671` | `P1` | `implementation` | CSR2-03 | `done / locally-accepted` | Expose top-level `libra commit-graph` and close all 6 `t4151`/`t3200` orphan-checkout sequences (`#671`) |
| `CSR2-03` | `#676` | `P0` | `implementation` | CSR2-12 | `done / locally-accepted` | Unify unborn-HEAD 2-way checkout/detach/`-b`, expose `pack-refs`, support unborn `cherry-pick --allow-empty`, and close #676 comment TCs |
| `CSR2-04` | `#702` | `P1` | `implementation` | - | `done / locally-accepted` | Skip remote-tracking DWIM in `checkout -p` to close `TC-0408` (`t2024#6`) for `#702` |
| `CSR2-05` | `#704` | `P2` | `verify_and_test` | - | `done / locally-accepted` | Verify and add regression test for `checkout <annotated-tag>` from detached HEAD (`TC-2130` / `#704`) |
| `CSR2-06` | `#705` | `P2` | `implementation` | CSR2-14 | `done / locally-accepted` | Implement `filter.<driver>.process` delayed checkout and `Filtering content` progress reporting (`TC-0314` / `#705`) |
| `CSR2-07` | `#714` | `P1` | `implementation` | CSR2-14 | `done / locally-accepted` | Add parallel checkout workers + `GIT_TRACE2_EVENT` telemetry (`TC-0352`) and verify/test file->directory typechange (`TC-1901` / `#714`) |
| `CSR2-08` | `#715` | `P1` | `implementation` | CSR2-07 | `done / locally-accepted` | Enable parallel checkout worker dispatch + `GIT_TRACE2_EVENT` count for leading-directory symlink replacement (`TC-0353` / `#715`) |
| `CSR2-09` | `#718` | `P1` | `implementation` | CSR2-03 | `done / locally-accepted` | Implement `checkout --recurse-submodules` (`TC-0398`) and verify/align `checkout -b` `post-checkout` hook (`TC-0399`) + Comment #3 cascades (`#718`) |
| `CSR2-10` | `#720` | `P0` | `implementation` | - | `done / locally-accepted` | Fix `<rev>...` multi-base diagnostic in `rebase --onto`, 3+-commit `merge-base --all`, `--is-ancestor` arity/exit codes, and checkout start-point tests (`#720`) |
| `CSR2-11` | `#721` | `P1` | `implementation` | - | `done / locally-accepted` | Implement `advice.checkoutAmbiguousRemoteBranchName` and `^hint: ` advice output for multi-remote DWIM (`TC-0407` / `#721`) |
| `CSR2-12` | `#723` | `P0` | `implementation` | - | `done / locally-accepted` | Preserve staged/unstaged changes on same-commit `checkout -B`/`--detach` and close `t6433`/`t3437`/`t3424`/`t3420` comment TCs (`#723`) |
| `CSR2-13` | `#724` | `P0` | `implementation` | CSR2-11 | `done / locally-accepted` | Support custom `remote.<name>.fetch` DWIM refspecs, `checkout <branch> --`, and `switch --track=inherit\|direct` / `autoSetupMerge=inherit` (`#724`) |
| `CSR2-14` | `#1008` | `P0` | `implementation` | CSR2-15 | `done / locally-accepted` | Fix dir<->symlink & non-empty dir replacement across `merge`, `rebase`, and `reset --hard` (`t6415`/`t3433`/`t7104` / `#1008`) |
| `CSR2-15` | `#1037` | `P0` | `implementation` | - | `done / locally-accepted` | Fix remaining `t2072#11` `--pathspec-from-file` error conditions in `libra restore` (`TC-2624` / `#1037`) |

## 任务卡明细

### [CSR2-01] Issue #551: Implement `libra sparse-checkout` subcommands, cone/non-cone materialization, and sparse-aware `mv`/`rm`/`add`/`merge`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — top-level `libra sparse-checkout` (`init`/`set`/`add`/`list`/`reapply`/`disable`/`check-rules`) replacing legacy D10 refusal, shared cone/non-cone `.libra/info/sparse-checkout` engine, `add`/`mv`/`rm --sparse` enforcement (`t3705#16`/`t7002`/`t3602`), sparse-aware `checkout`/`switch`/`reset`/`restore`/`merge` with conflict materialization outside cone; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSR2-02`, `CSR2-03`, `CSR2-13`, `CSR2-14`
- **基线现状（`bf950be`）**：Partially stubbed as an intentional refusal: `SC-01` and `SC-05` registered `"sparse-checkout"` in `DECLINED_TOP_LEVEL_COMMANDS` (`src/cli.rs:5542-5551`, returning `LBR-UNSUPPORTED-001` D10 with 2 hints); `SW-01..SW-07` landed the index `skip-worktree` bit and `add --sparse` (`src/command/add.rs:161,3096,3995`); `clone --sparse` landed cone-mode initial sparse checkout (`src/command/clone.rs:246,3062-3063`), and `enforce_sparse_checkout_guard` (`src/cli.rs:3821-3864`) currently refuses `checkout`/`switch`/`reset`/`restore`/`pull`/`rebase`/`cherry-pick`/`stash` whenever `core.sparseCheckout=true`. Still missing: `Commands::SparseCheckout` (`init`/`set`/`add`/`list`/`reapply`/`disable`/`check-rules`), `.libra/info/sparse-checkout` cone/non-cone rule evaluation, working-tree sparse materialization, real `mv --sparse` / `rm --sparse` enforcement (currently no-ops in `src/command/mv.rs:37,136` and `src/command/remove.rs:39,69-70`), and sparse-aware checkout/merge conflict materialization. Historical `issues/551.md` cards `SC-06`, `SC-07`, `SC-02`, `SC-10`, `SC-08` and deferrals `DEFER-SC-01..04`, `issues/490.md#DEFER-03/04`, `issues/1052.md#DEFER-I1052-01` remain open.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Issue body: 28 upstream `git sparse-checkout` tests fail; top-level `sparse-checkout` subcommands (`init`/`set`/`add`/`list`/`reapply`/`disable`), `.libra/info/sparse-checkout` pattern evaluation, working-tree sparse materialization, and real `mv --sparse` / `rm --sparse` semantics remain unimplemented (explicitly refused via `LBR-UNSUPPORTED-001` D10).
  - Comment #1 (2026-09-23): 28 sparse-checkout tests fail including moving out-of-cone directory/file with `mv --sparse` and writing conflicting entries to worktree even if sparse.
  - Comment #3 (2026-10-30): `TC-0034` (`t/t3705-add-sparse-checkout.sh#16`) requires `libra sparse-checkout init --no-cone`, `libra sparse-checkout set a`, and `libra sparse-checkout disable` to succeed so `add`, `add --chmod=+x`, `add --renormalize` (failing outside sparse definition) and `--sparse` variants pass.
  - Comment #4 (2026-11-03): 22 T-class TCs (`TC-2040..TC-2057` `t7002-mv-sparse-checkout.sh` and `TC-2671..TC-2674` `t3602-rm-sparse-checkout.sh`) blocked on missing `sparse-checkout` command and no-op `mv --sparse` / `rm --sparse`.
  - Historical deferred/pending cards: `issues/551.md` (`SC-06`, `SC-07`, `SC-02`, `SC-10`, `SC-08`, `DEFER-SC-01..04`), `issues/490.md` (`DEFER-03`, `DEFER-04`), and `issues/1052.md` (`DEFER-I1052-01`).
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/sparse_checkout.rs (new)`
  - `src/command/sparse_checkout.rs (new)`
  - `src/cli.rs:3821-3864,5542-5551`
  - `src/command/mv.rs:23-160`
  - `src/command/remove.rs:35-120`
  - `src/command/add.rs:530-690,3095-3120,3990-4020`
  - `src/command/clone.rs:245-275,3055-3070`
  - `src/command/restore.rs:1432-1565,3739-3886`
  - `src/command/merge.rs:4910-4960,5933-6063`
  - `tests/command/sparse_checkout_test.rs (new)`
  - `tests/command/mod.rs`
  - `tests/command/add_test.rs`
  - `tests/command/mv_test.rs`
  - `tests/command/remove_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/sparse-checkout.md`
  - `docs/commands/zh-CN/sparse-checkout.md`
  - `docs/development/commands/sparse-checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/sparse-checkout.en.md`
- **实施步骤**：
  1. Add a shared sparse-checkout rules engine (`crates/libra-core/src/internal/sparse_checkout.rs`) supporting `.libra/info/sparse-checkout` persistence, Git cone-mode prefix matching (`core.sparseCheckoutCone=true`) and non-cone gitignore-style pattern matching (`core.sparseCheckoutCone=false`), and config reads/writes via `ConfigKv` (ensuring identical behavior on SQLite and Redb backends).
  2. Implement `src/command/sparse_checkout.rs` (`SparseCheckoutArgs`, `SPARSE_CHECKOUT_EXAMPLES`, `execute_safe`) covering `init [--cone|--no-cone]`, `set [--cone|--no-cone] [--no-skip-checks] [--stdin]`, `add [--stdin]`, `list`, `reapply`, `disable`, and `check-rules [--cone|--no-cone] [--rules-file]`, updating index `skip-worktree` bits via `index_tx::publish` and materializing/pruning working-tree entries without overwriting dirty or untracked files.
  3. Remove `"sparse-checkout"` from `DECLINED_TOP_LEVEL_COMMANDS` (`src/cli.rs:5542-5551`), register visible `Commands::SparseCheckout(command::sparse_checkout::SparseCheckoutArgs)` with root Command Groups + `SPARSE_CHECKOUT_EXAMPLES`, and replace `enforce_sparse_checkout_guard` (`src/cli.rs:3821-3864`) with sparse-aware materialization in `src/command/restore.rs`, `src/command/switch.rs`, `src/command/checkout.rs`, `src/command/reset.rs`, and `src/command/merge.rs` (including always materializing unmerged/conflicting entries even outside the sparse cone).
  4. Upgrade `src/command/mv.rs` and `src/command/remove.rs` from no-op `--sparse` flags to full Git sparse-checkout semantics: refuse moving/removing out-of-cone `skip-worktree` paths without `--sparse` (printing the sparse advice/error) and allow out-of-cone file/directory moves and removals when `--sparse` is passed (covering `t7002-mv-sparse-checkout.sh` and `t3602-rm-sparse-checkout.sh`).
  5. Verify `src/command/add.rs` (`--sparse`, `--chmod=+x`, `--renormalize`) and `src/command/clone.rs` (`--sparse`) interoperate cleanly with `.libra/info/sparse-checkout` and `sparse-checkout init/set/disable` (`TC-0034` / `t3705#16`).
  6. Add comprehensive dual-backend integration tests in `tests/command/sparse_checkout_test.rs` (registered in `tests/command/mod.rs`) plus `tests/command/{add_test,mv_test,remove_test}.rs` covering `t3705#16` (`TC-0034`), `t7002` (`TC-2040..2057`), `t3602` (`TC-2671..2674`), and conflict materialization in sparse worktrees.
  7. Update `COMPATIBILITY.md` (promoting `sparse-checkout`, `mv --sparse`, `rm --sparse`, and `clone --sparse` out of D10 refusal), `docs/commands/{,zh-CN/}{sparse-checkout,mv,rm,checkout,clone}.md`, `docs/development/commands/sparse-checkout.md`, `docs/commands/{,zh-CN/}README.md`, and sync `../libra-backend/apps/tanstack-app/content/docs/commands/sparse-checkout.en.md` and `../libra-backend/scripts/sync-libra-command-docs.py`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra sparse-checkout init [--cone|--no-cone]`, `set [--cone|--no-cone] [--stdin]`, `add [--stdin]`, `list`, `reapply`, `disable`, and `check-rules` are registered as a visible `Commands::SparseCheckout` command with `SPARSE_CHECKOUT_EXAMPLES`, passing `compat_help_examples_banner`, `cli::tests::root_after_help_lists_every_visible_command`, and `compat_command_docs_examples_section`.
  - [x] AC2: Cone and non-cone `.libra/info/sparse-checkout` rules persist across commands, toggle `core.sparseCheckout` / `core.sparseCheckoutCone`, update index `skip-worktree` bits, and materialize/prune working-tree files cleanly on both SQLite and pure-Redb backends without silently discarding dirty or untracked files.
  - [x] AC3: `TC-0034` (`t/t3705-add-sparse-checkout.sh#16`) passes end-to-end: `sparse-checkout init --no-cone` and `sparse-checkout set a` succeed; `add`, `add --chmod=+x`, and `add --renormalize` fail outside the sparse definition with no staged change; `add --sparse`, `add --sparse --chmod=+x`, and `add --sparse --renormalize` succeed matching Git.
  - [x] AC4: `mv` and `rm` enforce out-of-cone skip-worktree protection by default and honor `--sparse` matching Git across `TC-2040..TC-2057` (`t/t7002-mv-sparse-checkout.sh`) and `TC-2671..TC-2674` (`t/t3602-rm-sparse-checkout.sh`), including moving out-of-cone directories/files with `--sparse`.
  - [x] AC5: `checkout`, `switch`, `reset`, `restore`, and `merge` operate safely in a sparse-checkout repo without `enforce_sparse_checkout_guard` refusal, preserving skip-worktree materialization while writing conflicting entries to the worktree even if outside the sparse cone (matching Git and all 28 issue #551 upstream scenarios).
  - [x] AC6: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{sparse-checkout,mv,rm,checkout,clone}.md`, `docs/development/commands/sparse-checkout.md`, `docs/commands/README.md`, `docs/commands/zh-CN/README.md`, and `../libra-backend` command docs + sync tests are updated and pass; `issues/551.md` pending/deferred items (`SC-06/07/02/10/08`, `DEFER-SC-01..04`) are closed/superseded.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::sparse_checkout_test::/) | test(/^command::add_test::test_t3705_/) | test(/^command::mv_test::/) | test(/^command::remove_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::sparse_checkout_test::/) | test(/^command::add_test::test_t3705_/) | test(/^command::mv_test::/) | test(/^command::remove_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-02] Issue #671: Expose top-level `libra commit-graph` and close all 6 `t4151`/`t3200` orphan-checkout sequences (`#671`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — top-level `libra commit-graph` (`write` & `verify`, SHA-1/SHA-256 `CGPH` v1 & split chains, closing `DEFER-I1052-10`), unborn HEAD `branch -d` upstream/merged check (`t3200`) and unborn `am -3` conflict `--abort` (`t4151#14..#16`, closing `DEFER-I671-03`); SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSR2-03`
- **基线现状（`bf950be`）**：Core orphan recreation (`checkout -f --orphan <same>` and `checkout --orphan <same>`) landed in `I671-01`/`I671-02` (`src/command/switch.rs:5471-5514`, tested in `tests/command/checkout_test.rs:3129-3160+`); unborn `reset` landed in `I670-01`; `checkout main` from equivalent orphan landed in `I676-01`; and internal commit-graph building (`run_commit_graph` / `build_commit_graph`, SHA-1 & SHA-256) already exists in `src/command/maintenance.rs:2332-2460`. Still missing: (1) top-level `libra commit-graph` CLI command in `src/cli.rs` (`DEFER-I1052-10`), blocking comment #5 (`TC-0222` `t/t3200-branch.sh#43`: `git commit-graph write --reachable`), and (2) E2E regression tests / recorded verification for all 6 upstream sequences deferred in `DEFER-I671-03` (`TC-0082`/`0083`/`0110` `t4151#14-#16` and `TC-0220`/`0221`/`0222` `t3200#41-#43`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Issue body AC3: full upstream `t/t4151-am-abort.sh#14` (`TC-0082`) sequence verification was deferred as `DEFER-I671-03` without a recorded passing test/rerun.
  - Comments #1-#4 (`TC-0083` `t4151#15`, `TC-0110` `t4151#16`, `TC-0220` `t3200#41`, `TC-0221` `t3200#42`): full upstream E2E sequences remain deferred in `DEFER-I671-03` without recorded verification.
  - Comment #5 (2026-10-31): `TC-0222` (`t/t3200-branch.sh#43`) invokes `git commit-graph write --reachable`, blocked on missing top-level `commit-graph` command (`DEFER-I1052-10`, absent from `src/cli.rs`), plus unverified `branch -d to-delete` (`not fully merged`) after `commit-graph write`.
  - Historical deferred cards: `issues/671.md#DEFER-I671-03` and `issues/1052.md#DEFER-I1052-10`.
- **目标文件与锚点**：
  - `src/command/commit_graph.rs (new)`
  - `src/command/maintenance.rs:2332-2460`
  - `src/cli.rs`
  - `src/command/am.rs`
  - `src/command/branch.rs`
  - `tests/command/commit_graph_test.rs (new)`
  - `tests/command/mod.rs`
  - `tests/command/am_test.rs`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/commit-graph.md (new)`
  - `docs/commands/zh-CN/commit-graph.md (new)`
  - `docs/development/commands/commit-graph.md (new)`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit-graph.en.md (new)`
- **实施步骤**：
  1. Create `src/command/commit_graph.rs` implementing `CommitGraphArgs` (`write` with `--reachable`, `--stdin-packs`, `--stdin-commits`, `--append`, `--split`, `--object-dir`, `--progress`/`--no-progress`; and `verify`) and `COMMIT_GRAPH_EXAMPLES`, reusing `crate::command::maintenance::{run_commit_graph, build_commit_graph}` (making shared commit-graph helpers `pub(crate)` in `src/command/maintenance.rs:2332-2460`) and collecting reachable commits from refs/HEAD across both SQLite and Redb backends.
  2. Register `Commands::CommitGraph(command::commit_graph::CommitGraphArgs)` in `src/cli.rs` (including root Command Groups, hash-kind preflight, and `--json` output support).
  3. Verify `src/command/am.rs`, `src/command/format_patch.rs`, `src/command/branch.rs`, and `src/command/checkout.rs` end-to-end against Git 2.56.0 for all 6 upstream sequences (`t4151-am-abort.sh#14/#15/#16` and `t3200-branch.sh#41/#42/#43`), fixing any edge case discovered (e.g., `am --abort` removing `otherfile-4`/`file-1`/`file-2` on unborn HEAD or keeping local commit `unrelated2`, and `branch -d` on orphan HEAD with/without commit-graph file).
  4. Add dual-backend E2E integration tests in `tests/command/commit_graph_test.rs` (registered in `tests/command/mod.rs`), `tests/command/am_test.rs` (`TC-0082`/`0083`/`0110`), and `tests/command/branch_test.rs` (`TC-0220`/`0221`/`0222`) mirroring the exact upstream sequences and comparing state against Git 2.56.0.
  5. Update `COMPATIBILITY.md`, add `docs/commands/commit-graph.md`, `docs/commands/zh-CN/commit-graph.md`, `docs/development/commands/commit-graph.md`, update `docs/commands/{,zh-CN/}README.md`, and sync `../libra-backend/apps/tanstack-app/content/docs/commands/commit-graph.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra commit-graph write [--reachable|--stdin-packs|--stdin-commits|--append|--split]` and `libra commit-graph verify` exist as a visible `Commands::CommitGraph` subcommand with `COMMIT_GRAPH_EXAMPLES`, writing a valid Git CGPH v1 file at `.libra/objects/info/commit-graph` (honoring SHA-1/SHA-256 and skipping cleanly on BLAKE3) and passing all 3 EXAMPLES compat guards.
  - [x] AC2: `TC-0082` (`t/t4151-am-abort.sh#14`), `TC-0083` (`t/t4151-am-abort.sh#15`), and `TC-0110` (`t/t4151-am-abort.sh#16`) E2E sequences pass on both SQLite and pure-Redb: same-name `checkout -f --orphan orphan` clears index and leaves HEAD unborn, `reset` succeeds on unborn HEAD, `am -3`/`am` conflict and `am --abort` match Git's worktree/index/HEAD/reflog state.
  - [x] AC3: `TC-0220` (`t/t3200-branch.sh#41`), `TC-0221` (`t/t3200-branch.sh#42`), and `TC-0222` (`t/t3200-branch.sh#43`) E2E sequences pass on both SQLite and pure-Redb: same-name `checkout --orphan orphan` without `-f` succeeds, `commit-graph write --reachable` succeeds, `branch -d to-delete` succeeds when merged and fails nonzero with `not fully merged` when unmerged (with or without commit-graph), and cleanup `checkout main` succeeds.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}commit-graph.md`, `docs/development/commands/commit-graph.md`, `docs/commands/{,zh-CN/}README.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit-graph.en.md` are updated and synced; `DEFER-I671-03` and `DEFER-I1052-10` are closed.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::commit_graph_test::/) | test(/^command::checkout_test::same_name_unborn_/) | test(/^command::am_test::.*orphan/) | test(/^command::branch_test::.*orphan/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::commit_graph_test::/) | test(/^command::checkout_test::same_name_unborn_/) | test(/^command::am_test::.*orphan/) | test(/^command::branch_test::.*orphan/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-03] Issue #676: Unify unborn-HEAD 2-way checkout/detach/`-b`, expose `pack-refs`, support unborn `cherry-pick --allow-empty`, and close #676 comment TCs

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CSR2-12`
- **基线现状（`bf950be`）**：Body (`TC-0154` `t3200#44`) landed via `I676-01` (`src/command/checkout.rs:1188-1207,1263-1292`), and cross-referenced comment dependencies (`#556` symref delete, `#690` branch --copy, `#718` start-point-less `checkout -b`, `#670` unborn reset, `#961` `log -L`, `#972` `log --format=`) landed in prior waves. Five concrete gaps remain on `bf950be`: (1) `src/command/checkout.rs:1188` and `src/command/switch.rs:1084-1098` still refuse `checkout --detach main` from an unborn/d-f HEAD (locked by `i676_ac12..14` in `tests/command/checkout_test.rs:2962-2985`) — blocking `TC-0321`/`TC-0322`; (2) no top-level `libra pack-refs` command in `src/cli.rs` (only internal `maintenance::run_pack_refs` at `src/command/maintenance.rs:1892`) — blocking `TC-0322`; (3) `checkout -b new origin` (`src/command/checkout.rs:847-883` -> `switch.rs:1091-1097`) still rejects unborn HEAD even when index matches `origin` — blocking `TC-0389` (`DEFER-CSR-03`); (4) `src/command/cherry_pick.rs:2590` fails non-`--ff` `cherry-pick initial --allow-empty` on an unborn branch (`Head::current_commit()` is `None`) — blocking `TC-0515` (`DEFER-SA-17`); (5) `TC-1787` (`t4211#88`) and downstream assertions across the 32 comments lack E2E verification (`DEFER-I676-04`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #24 (2026-10-31): `TC-0321` (`t/t2011-checkout-invalid-head.sh#7`) — `libra checkout --detach main` from an unborn/d-f HEAD (`refs/heads/outer`) with staged `world` still exits 128 (`LBR-REPO-003`) instead of detaching at `main` (`I676-01` AC12-14, `DEFER-I676-02`).
  - Comment #25 (2026-10-31): `TC-0322` (`t/t2011-checkout-invalid-head.sh#10`) — packed-refs variant hits the same unborn/d-f `--detach` refusal (`DEFER-I676-02`) AND Libra lacks top-level `pack-refs --all --prune`.
  - Comment #30 (2026-10-31): `TC-0389` (`t/t2015-checkout-unborn.sh#4`) — `libra checkout -b new origin` from an unborn branch when index matches `origin` still exits 128 (`local changes would be overwritten by checkout`, `DEFER-CSR-03` / `DEFER-I676-04`).
  - Comment #31 (2026-11-01): `TC-0515` (`t/t3501-revert-cherry-pick.sh#9`) — `switch --orphan unborn`, `branch -D unborn`, and non-`--ff` `cherry-pick initial --allow-empty` on an unborn branch remain uncovered (`DEFER-SA-17` / `DEFER-I676-04`).
  - Comment #32 (2026-11-03): `TC-1787` (`t/t4211-line-log.sh#88`) — unborn checkout and `libra branch` listing of unborn branches + end-to-end `-L -S --format=` rerun after `#670`/`#961`/`#972` (`ADR-I676-01` / `DEFER-I676-04`).
  - Historical deferred cards: `issues/676.md#I676-01` AC8, `DEFER-I676-01` (covered with CSR2-02 `commit-graph`), `DEFER-I676-02`, `DEFER-I676-04`, `plan-20261117-checkout-switch-restore.md#DEFER-CSR-03`, and `plan-20261117-sequencer-am.md#DEFER-SA-17`.
- **目标文件与锚点**：
  - `src/command/switch.rs:1004-1109,5462-5601`
  - `src/command/checkout.rs:847-980,1178-1292`
  - `src/command/pack_refs.rs (new)`
  - `src/command/maintenance.rs:1892-1990`
  - `src/cli.rs`
  - `src/command/cherry_pick.rs:2156-2228,2580-2665`
  - `src/command/branch.rs:6045-6091`
  - `tests/command/checkout_test.rs:2744-3125`
  - `tests/command/pack_refs_test.rs (new)`
  - `tests/command/mod.rs`
  - `tests/command/cherry_pick_test.rs`
  - `tests/command/log_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/pack-refs.md (new)`
  - `docs/commands/zh-CN/pack-refs.md (new)`
  - `docs/development/commands/pack-refs.md (new)`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/pack-refs.en.md (new)`
- **实施步骤**：
  1. Generalize `plan_two_way_switch` (`src/command/switch.rs:1004-1099`) to accept `head_commit: Option<ObjectHash>`: when `head_commit` is `None` (unborn/d-f HEAD), treat `head_tree` as empty and apply Git's `unpack_trees` 2-way merge rule — allow index entries matching `target_tree` (cleanly absorbed) AND staged-only entries absent from `target_tree` without D/F collisions (added to `preserve_paths` so `world` stays staged), while rejecting conflicting paths and untracked overwrites (`LBR-CONFLICT-002`). Route `checkout <branch>`, `checkout --detach <target>`, and `checkout -b/-B <new> <start-point>` from unborn/d-f HEAD through this unified planner (replacing the narrow `unborn_index_and_worktree_match_commit` carve-out at `src/command/checkout.rs:1188-1207,1263-1292`), and update superseded `i676_ac12..14` (and `i676_ac09..11` where non-conflicting staged-only paths now follow Git) in `tests/command/checkout_test.rs`.
  2. Add top-level `src/command/pack_refs.rs` (`PackRefsArgs` with `--all`, `--no-prune`/`--prune`, `PACK_REFS_EXAMPLES`, delegating to `crate::command::maintenance::run_pack_refs`) and register `Commands::PackRefs` in `src/cli.rs` (satisfying all 3 EXAMPLES guards and working identically on SQLite and Redb).
  3. Update `src/command/cherry_pick.rs:2590-2665` so non-`--ff` cherry-pick (including `cherry-pick initial --allow-empty` on an unborn branch) handles `Head::current_commit() == None` by creating a 0-parent root commit (skipping the redundant-against-HEAD tree check when unborn unless empty and `!args.allow_empty`), creating the unborn branch ref in SQLite/Redb, and updating HEAD/reflog/worktree/index (`DEFER-SA-17` / `TC-0515`). Verify `switch --orphan unborn` from detached/dirty `t3501` state also succeeds.
  4. Verify `TC-1787` (`t/t4211-line-log.sh#88`) end-to-end now that `#670` (unborn `reset --hard`), `#961` (`log -L`), and `#972` (`log --format=`) are landed; verify exact Git 2.56.0 behavior for unborn orphan `checkout` and `libra branch` listing (`src/command/branch.rs:6047-6052`: confirm `git branch` only lists committed `refs/heads/*` while `branch --show-current` shows the unborn branch, and ensure `t4211#88` creates committed `parent-oids` / `range-boundary` and passes its `-L -S --format=` assertions).
  5. Add dual-backend E2E tests in `tests/command/checkout_test.rs` (`TC-0154`, `TC-0321`, `TC-0322`, `TC-0389`, `TC-0165`, `TC-0192`, `TC-0282`, `TC-0315`, `TC-0358..0363`), `tests/command/pack_refs_test.rs`, `tests/command/cherry_pick_test.rs` (`TC-0515`), and `tests/command/log_test.rs` (`TC-1787`).
  6. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch,cherry-pick}.md`, add `docs/commands/{,zh-CN/}pack-refs.md` and `docs/development/commands/pack-refs.md`, update `docs/commands/{,zh-CN/}README.md`, and sync `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,switch,cherry-pick,pack-refs}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Switching from an unborn or d/f HEAD (e.g. `symbolic-ref HEAD refs/heads/outer` or `checkout --orphan`) succeeds via `checkout <branch>`, `checkout --detach <target>`, and `checkout -b/-B <new> <start-point>` whenever every staged/worktree entry either matches the target tree or is a non-conflicting staged-only path absent from the target tree (preserving staged `world`), while still rejecting genuine target-tree conflicts and untracked overwrites (`LBR-CONFLICT-002`).
  - [x] AC2: `TC-0321` (`t/t2011-checkout-invalid-head.sh#7`) and `TC-0322` (`t/t2011-checkout-invalid-head.sh#10`) pass on both SQLite and pure-Redb: `libra pack-refs --all --prune` succeeds as a visible `Commands::PackRefs` command, and `libra checkout --detach main` from an unborn/d-f HEAD with staged `world` exits 0, detaches at `main`, and keeps `world` staged.
  - [x] AC3: `TC-0389` (`t/t2015-checkout-unborn.sh#4`) passes on both SQLite and pure-Redb: `libra checkout -b new origin` from an unborn branch when index matches `origin` exits 0, creates/checks out `new` at `origin`, and preserves non-conflicting entries.
  - [x] AC4: `TC-0515` (`t/t3501-revert-cherry-pick.sh#9`) passes on both SQLite and pure-Redb: `switch --orphan unborn`, `branch -D unborn`, `switch --orphan unborn`, and `cherry-pick initial --allow-empty` create a new root commit on `unborn` (`diff --exit-code initial` passes and `rev-parse HEAD != rev-parse initial`).
  - [x] AC5: `TC-1787` (`t/t4211-line-log.sh#88`) and representative #676 cascade TCs (`TC-0154`, `TC-0165`, `TC-0192`, `TC-0265`, `TC-0266`, `TC-0282`, `TC-0315`, `TC-0358..0363`) pass end-to-end on both SQLite and pure-Redb, with Git-parity verification for unborn orphan checkout and `libra branch` listing semantics.
  - [x] AC6: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch,cherry-pick,pack-refs}.md`, `docs/development/commands/{checkout,pack-refs}.md`, and `../libra-backend` command docs are updated and pass all compat guards.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::checkout_test::i676_/) | test(/^command::checkout_test::.*unborn/) | test(/^command::pack_refs_test::/) | test(/^command::cherry_pick_test::.*unborn/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::checkout_test::i676_/) | test(/^command::checkout_test::.*unborn/) | test(/^command::pack_refs_test::/) | test(/^command::cherry_pick_test::.*unborn/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-04] Issue #702: Skip remote-tracking DWIM in `checkout -p` to close `TC-0408` (`t2024#6`) for `#702`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0310` `t/t2025-checkout-no-overlay.sh#4`: `checkout -p`, `--overlay` default, and `-p --overlay` conflict diagnostic at `src/command/checkout.rs:469-474`) is fully implemented and tested (`CSR-02`/`27`/`27a`/`03`, `tests/command/checkout_test.rs:2051-2710`). However, comment #1 (`TC-0408` `t/t2024-checkout-dwim.sh#6`: `checkout -p foo` with multiple remotes matching `foo`) STILL FAILS on `bf950be` because `disambiguate_path_argument` (`src/command/checkout.rs:554, 1299-1338`) invokes `switch::resolve_checkout_dwim_remote(&token)` at line 1325 even when `args.patch` is `true`, failing with multi-remote ambiguity + hints. Historical release card `CSR-32` (`REL-CSR-04`) remains pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-10-31): `TC-0408` (`t/t2024-checkout-dwim.sh#6`) — `libra checkout -p foo` with multiple remotes matching `foo` must succeed without printing `^hint: ` advice or failing with multi-remote DWIM ambiguity (`src/command/checkout.rs:554,1325`).
  - Historical incomplete release card: `plan-20261117-checkout-switch-restore.md#CSR-32` (`REL-CSR-04` release-publish tracking card).
- **目标文件与锚点**：
  - `src/command/checkout.rs:550-575,1299-1338,1727-1860`
  - `tests/command/checkout_test.rs:2051-2710`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/development/commands/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. In `src/command/checkout.rs::disambiguate_path_argument` (lines 1299-1338), guard the `switch::resolve_checkout_dwim_remote(&token)` call at line 1325 with `if !args.patch` so patch mode never attempts remote-tracking branch DWIM.
  2. Verify `run_checkout_patch` (`src/command/checkout.rs:1727-1860`) handles both cases of `checkout -p foo` with multiple remotes: (a) when `foo` matches an index/worktree path, it moves `foo` into `args.pathspec` with `args.branch = None` and exits 0 with no hunks/no hints; (b) verify against Git 2.56.0 what `t2024-checkout-dwim.sh#6` sets up for `foo` (whether `foo` is absent from index or present as a file) and match Git's exact exit code, empty `^hint: ` stderr, and clean `status -uno` behavior.
  3. Add a dual-backend E2E regression test `checkout_patch_multiple_remotes_no_dwim_advice_tc0408` in `tests/command/checkout_test.rs` mirroring `t/t2024-checkout-dwim.sh#6` against Git 2.56.0.
  4. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}checkout.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` if behavior wording needs clarification for `checkout -p` skipping DWIM.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: When `-p`/`--patch` is active, `disambiguate_path_argument` never triggers remote-tracking DWIM (`resolve_checkout_dwim_remote`), so multi-remote branch ambiguity cannot fail or emit advice on `libra checkout -p <name>`.
  - [x] AC2: `TC-0408` (`t/t2024-checkout-dwim.sh#6`) passes on both SQLite and pure-Redb: in a repo with `main` checked out, no local branch `foo`, two remotes `repo_a/foo` and `repo_b/foo`, and clean worktree, `libra checkout -p foo` exits 0, emits zero `^hint: ` lines on stderr, and leaves `status -uno` clean (matching Git 2.56.0).
  - [x] AC3: Existing `TC-0310` (`checkout -p --overlay HEAD` conflict diagnostic), `checkout -p` hunk/context/auto-advance tests (`CSR-02`/`27`/`27a`/`03`), and non-patch multi-remote DWIM ambiguity refusal (`CSR-17`) remain green with zero regressions.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}checkout.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` reflect the `-p` DWIM-bypass contract.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::checkout_test::checkout_patch_/) | test(/^command::checkout_test::dwim_ambiguous_remote/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::checkout_test::checkout_patch_/) | test(/^command::checkout_test::dwim_ambiguous_remote/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-05] Issue #704: Verify and add regression test for `checkout <annotated-tag>` from detached HEAD (`TC-2130` / `#704`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P2` | **Kind**: `verify_and_test` | **Depends on**: 无
- **基线现状（`bf950be`）**：Implementation already landed on `bf950be`: Body (`TC-0312` `checkout --no-overlay <tag> -- <path>`) landed in `CSR-05` (`tests/command/checkout_test.rs:4194-4355`), and short-name annotated tag resolution + peeling in branch/detached checkout (`TC-2130` `t/t5150-request-pull.sh#4`) already routes through `resolve_tag_atom_typed` (`crates/libra-core/src/utils/util.rs:3248-3282,3592-3595`), `get_commit_base_typed` (`crates/libra-core/src/utils/util.rs:5880-5960`), and `src/command/checkout.rs:1068-1080,1225-1236,1316-1321`. Only dedicated verification + regression testing for `TC-2130` (checking out an annotated tag from detached HEAD without `--no-overlay`) and issue closure remain.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-03): `TC-2130` (`t/t5150-request-pull.sh#4`) — `git checkout initial` against an annotated tag from detached HEAD (without `--no-overlay`) previously exited 129 (`fatal: pathspec 'initial' did not match any files known to libra`); no completed task card or dedicated regression test verifies `TC-2130` / `t5150#4`.
- **目标文件与锚点**：
  - `src/command/checkout.rs:1058-1084,1225-1236,1316-1321`
  - `crates/libra-core/src/utils/util.rs:3248-3282,3592-3595,5880-5960`
  - `tests/command/checkout_test.rs:4194-4355`
  - `COMPATIBILITY.md`
- **实施步骤**：
  1. Add a dual-backend E2E regression test `checkout_annotated_tag_from_detached_head_tc2130` in `tests/command/checkout_test.rs` mirroring `t/t5150-request-pull.sh#3-#4`: create commits, create an annotated tag `initial` (`tag -a -m ...`), detach HEAD to another commit (as #3 does), then run `libra checkout initial` (without `--no-overlay`) and compare exit code, detached HEAD OID, worktree, and index snapshots against Git 2.56.0.
  2. Verify both lightweight and nested annotated tags (and tags sharing a prefix with existing files) resolve cleanly from detached HEAD; if any edge case surfaces in `src/command/checkout.rs:1058-1084` or `crates/libra-core/src/utils/util.rs:3248-3282`, fix it within the same card.
  3. Re-verify `no_overlay_tag_source` and `no_overlay_invalid_tag_rejected` (`TC-0312`) on both SQLite and pure-Redb and record #704 body + comment #1 closure in `COMPATIBILITY.md` if needed.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra checkout <annotated-tag>` from a detached HEAD (without `--no-overlay`, e.g. `libra checkout initial` per `t/t5150-request-pull.sh#4` / `TC-2130`) peels the annotated tag to its target commit, exits 0, detaches HEAD at the peeled commit, and restores worktree/index matching Git 2.56.0.
  - [x] AC2: Lightweight tags, nested annotated tags, and `--no-overlay <tag> -- <wildcard-pathspec>` (`TC-0312` `t/t2025-checkout-no-overlay.sh#6`) all pass identically on SQLite and pure-Redb.
  - [x] AC3: New dual-backend regression test `checkout_annotated_tag_from_detached_head_tc2130` in `tests/command/checkout_test.rs` passes on both SQLite and pure-Redb and closes Issue #704 (body + comment #1).
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::checkout_test::no_overlay_tag_source) | test(=command::checkout_test::no_overlay_invalid_tag_rejected) | test(=command::checkout_test::checkout_annotated_tag_from_detached_head_tc2130)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::checkout_test::no_overlay_tag_source) | test(=command::checkout_test::no_overlay_invalid_tag_rejected) | test(=command::checkout_test::checkout_annotated_tag_from_detached_head_tc2130)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-06] Issue #705: Implement `filter.<driver>.process` delayed checkout and `Filtering content` progress reporting (`TC-0314` / `#705`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: `CSR2-14`
- **基线现状（`bf950be`）**：Body Acceptance 1-2 (`checkout --no-progress .` restoring deleted tracked files when untracked files exist) landed in `CSR-06` (`src/command/checkout.rs:118-136,1343-1395`, `restore_deleted_with_untracked_present` at `tests/command/checkout_test.rs:4605`). Still missing: Body Acceptance 3-4 (`Filtering content` / delayed-filter progress log assertions for `--no-progress` and `--quiet --progress` in `t/t0021-conversion.sh#38` / `TC-0314`, deferred in `DEFER-CSR-02`) — `src/command/checkout.rs:462` drops `args.progress` (`let _ = &args.progress;`), and there is zero `filter.<driver>.process` long-running filter protocol or `Filtering content` progress output anywhere in `src/` or `crates/libra-core/`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Issue body Acceptance 3-4: `Filtering content` progress log assertions for `--no-progress` and `--quiet --progress` in `t/t0021-conversion.sh#38` (`TC-0314`) remain unimplemented (`filter.<driver>.process` delayed checkout was out of scope in `CSR-06` and deferred in `DEFER-CSR-02`).
  - Historical deferred item: `plan-20261117-checkout-switch-restore.md#DEFER-CSR-02` (delayed-filter progress portion).
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/filter_process.rs (new)`
  - `crates/libra-core/src/internal/mod.rs`
  - `src/command/checkout.rs:118-136,462,1502-1517`
  - `src/command/restore.rs:352-356,1432-1565,3498-3565`
  - `tests/command/checkout_test.rs:4605-4720`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/development/commands/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. Create `crates/libra-core/src/internal/filter_process.rs` implementing Git's long-running `filter.<driver>.process` v2 pkt-line client: spawn configured filter command, complete `git-filter-client`/`version=2` + `capability=clean/smudge/delay` handshake, support immediate `smudge`/`clean` plus `can-delay=1` / `status=delayed` queuing and `command=list_available_blobs` drain loop, honoring `filter.<driver>.required` fail-closed semantics.
  2. Wire `.gitattributes` `filter=<driver>` lookup and `filter_process` smudge/delayed-checkout execution into `src/command/restore.rs::restore_worktree_tracked` (`src/command/restore.rs:1512-1565`) and propagate effective progress mode (`explicit_progress` vs `no_progress` vs `quiet`) from `src/command/checkout.rs:118-136,462,1502-1517` into `RestoreArgs` so `--quiet --progress` forces progress rendering while `--no-progress` suppresses it.
  3. Emit Git-compatible `Filtering content: <pct>% (<done>/<total>)` progress updates to stderr during delayed filter drain when progress is enabled (and suppress completely under `--no-progress` or `--json`).
  4. Add dual-backend E2E regression tests in `tests/command/checkout_test.rs` (`checkout_delayed_filter_progress_tc0314`) with a deterministic test filter script implementing the pkt-line v2 `delay` protocol, asserting `checkout --no-progress .` omits `Filtering content`, `checkout --quiet --progress .` emits `Filtering content`, and untracked files remain untouched (matching `t/t0021-conversion.sh#38` against Git 2.56.0).
  5. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,restore}.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,restore}.en.md` to document `filter.<driver>.process` delayed checkout and `--progress`/`--no-progress` behavior.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Libra implements Git's `filter.<driver>.process` long-running pkt-line v2 filter protocol (`git-filter-client` / `git-filter-server`, `clean`, `smudge`, `delay`, `list_available_blobs`) driven by `.gitattributes` `filter=<driver>` and `ConfigKv` (`filter.<driver>.process`, `filter.<driver>.required`) identically across SQLite and pure-Redb.
  - [x] AC2: Delayed checkout emits Git-compatible `Filtering content:` progress lines on stderr when `--progress` is explicitly enabled (including `--quiet --progress`), suppresses them when `--no-progress` is given, and respects TTY auto-detection when neither flag is set.
  - [x] AC3: `TC-0314` (`t/t0021-conversion.sh#38`) passes end-to-end on both SQLite and pure-Redb: deleting a tracked filtered file with an untracked file present, `checkout --no-progress .` restores it with no `Filtering content` output, while `checkout --quiet --progress .` restores it and emits `Filtering content`.
  - [x] AC4: Malformed/crashing/non-zero filter processes fail closed when `filter.<driver>.required=true`, and child filter processes are bounded and reaped cleanly without leaking zombies or corrupting the worktree.
  - [x] AC5: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,restore}.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,restore}.en.md` are updated and synced; `DEFER-CSR-02` filter-process scope is closed.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::checkout_test::restore_deleted_with_untracked_present) | test(=command::checkout_test::checkout_delayed_filter_progress_tc0314)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::checkout_test::restore_deleted_with_untracked_present) | test(=command::checkout_test::checkout_delayed_filter_progress_tc0314)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-07] Issue #714: Add parallel checkout workers + `GIT_TRACE2_EVENT` telemetry (`TC-0352`) and verify/test file->directory typechange (`TC-1901` / `#714`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSR2-14`
- **基线现状（`bf950be`）**：Body Acceptance 1-3 (`checkout HEAD` no-op when tracked dir `D` is replaced by file `D`, and `checkout --force HEAD` restoring `D` and `F.t`) landed in `CSR-13`/`CSR-29` (`src/command/checkout.rs:678-770`, `tests/command/checkout_test.rs:8457-8540`). For Comment #1 (reverse file->directory typechange `dir` -> `dir/f`), `src/command/restore.rs:3813-3823` (`AncestorCheck::NonDir` allowing `planned_deletions.contains(&blocking)`) and `src/command/status.rs:2406-2412` (`metadata.is_dir()` as `type_change`) exist, but no regression test verifies `checkout [-q] <c1>` file->directory replacement or `t6402#16` (`TC-1901`) end-to-end. Body Acceptance 4-5 (parallel-checkout worker-count assertions 0 and 2 in `t/t2080-parallel-checkout-basics.sh#9` / `TC-0352`) are completely unimplemented (`DEFER-CSR-02`): no `checkout.workers` / `checkout.thresholdForParallelism` config support, no parallel checkout worker pool, and no parallel-checkout `GIT_TRACE2_EVENT` emission (though `src/utils/trace2.rs` already exists from Wave X `CS-24`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Issue body Acceptance 4-5: parallel-checkout worker-count assertions (0 workers for `checkout HEAD` no-op and 2 workers for `checkout --force HEAD` in `t/t2080-parallel-checkout-basics.sh#9` / `TC-0352`) were out of scope in `CSR-13`/`CSR-29` and deferred in `DEFER-CSR-02`.
  - Comment #1 (2026-11-03): reverse typechange direction — tracked file `dir` replaced by directory `dir/f` during `checkout [-q] <c1>` (blocking `t/t6402-merge-rename.sh#16` / `TC-1901` with `LBR-IO-001` in 0.30.91) has no completed task card or regression test.
  - Historical deferred item: `plan-20261117-checkout-switch-restore.md#DEFER-CSR-02` (parallel-checkout worker-count portion for `#714`).
- **目标文件与锚点**：
  - `src/command/restore.rs:1432-1565,3777-3886,3966-4065`
  - `src/command/checkout.rs:678-770`
  - `src/command/switch.rs:1004-1067`
  - `src/utils/trace2.rs`
  - `tests/command/checkout_test.rs:8409-8541`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/development/commands/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. Add `checkout.workers` (integer; `0` = auto CPU count, `< 0` clamped, `1` = sequential) and `checkout.thresholdForParallelism` (default `100`, `0` = always parallelize >= 2 entries) config parsing via `ConfigKv` in `src/command/restore.rs` / `crates/libra-core/src/internal/config/`.
  2. Implement a safe parallel checkout worker dispatcher for `restore_worktree_tracked` Phase 2 (`src/command/restore.rs:1512-1565`) after preflight, Phase-1 deletions, and serialized D/F & parent-directory preparation complete: partition eligible non-colliding leaf blobs across `min(workers, eligible.len())` workers, preserve no-follow pinned-descriptor publication safety and rollback snapshots, and emit Git-compatible `GIT_TRACE2_EVENT` parallel-checkout worker events via `src/utils/trace2.rs` (0 workers for no-op `checkout HEAD`, configured worker count `2` for `checkout --force HEAD` with `checkout.workers=2` and `checkout.thresholdForParallelism=0`).
  3. Verify and fix any edge case in reverse typechange (`checkout [-q] <c1>` where HEAD has tracked file `dir` and `<c1>` has tracked directory `dir/f`, including clean & non-conflicting unrelated-file states in `plan_two_way_switch` at `src/command/switch.rs:1035-1046` and `restore_worktree_tracked` at `src/command/restore.rs:1476-1565`) so `dir` is deleted in Phase 1 and `dir/f` materialized in Phase 2 without `LBR-IO-001`.
  4. Add dual-backend E2E regression tests in `tests/command/checkout_test.rs` covering (a) `t/t2080-parallel-checkout-basics.sh#9` (`TC-0352`) with `GIT_TRACE2_EVENT` asserting 0 workers on `checkout HEAD` and 2 workers on `checkout --force HEAD`, and (b) `t/t6402-merge-rename.sh#16` (`TC-1901`) reverse file->directory `checkout [-q] <c1>` + `reset --hard <c1>` + subsequent D/F merge step.
  5. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,config}.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Libra reads `checkout.workers` and `checkout.thresholdForParallelism` from `ConfigKv` (honoring `-c` overrides and local->global->system cascade on SQLite and Redb) and executes independent Phase-2 leaf blob materialization via a bounded parallel checkout worker pool when the eligible item count meets the threshold and `workers > 1`.
  - [x] AC2: `src/utils/trace2.rs` emits Git-compatible `GIT_TRACE2_EVENT` parallel-checkout telemetry (`child_start`/`child_exit` or `region_enter`/`data` events matching `t/t2080-parallel-checkout-basics.sh`'s worker-count check) so `libra checkout HEAD` (no-op with blocked dir `D` and modified `F.t`) reports `0` workers and `libra checkout --force HEAD` reports `2` workers when `checkout.workers=2` and `checkout.thresholdForParallelism=0` (`TC-0352` / `t2080#9`).
  - [x] AC3: Reverse typechange (`checkout [-q] <c1>` where HEAD tracks regular file `dir` and `<c1>` tracks directory `dir/f`) succeeds with exit 0, removes file `dir`, creates `dir/f`, keeps unrelated files intact, never emits `LBR-IO-001`, and enables `t/t6402-merge-rename.sh#16` (`TC-1901`) to reach and pass its merge step; `reset --hard <c1>` keeps working.
  - [x] AC4: All existing `CSR-13`/`CSR-29` tests plus new dual-backend tests for `TC-0352` (`t2080#9` with worker counts 0 and 2) and `TC-1901` (`t6402#16` reverse file->directory typechange) pass on both SQLite and pure-Redb.
  - [x] AC5: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,config}.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::checkout_test::tracked_dir_replaced_by_file_status_and_noop) | test(=command::checkout_test::force_head_recovers_dir_and_ft) | test(/^command::checkout_test::checkout_parallel_workers_/) | test(/^command::checkout_test::checkout_file_to_dir_typechange_/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::checkout_test::tracked_dir_replaced_by_file_status_and_noop) | test(=command::checkout_test::force_head_recovers_dir_and_ft) | test(/^command::checkout_test::checkout_parallel_workers_/) | test(/^command::checkout_test::checkout_file_to_dir_typechange_/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-08] Issue #715: Enable parallel checkout worker dispatch + `GIT_TRACE2_EVENT` count for leading-directory symlink replacement (`TC-0353` / `#715`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSR2-07`
- **基线现状（`bf950be`）**：Body Acceptance 1-3 (`checkout --force HEAD` replacing leading-directory symlink `D` with real directory `D/` and restoring `D/A`/`D/B` without touching the symlink target) landed in `CSR-14` (`src/command/restore.rs:3824-3832,3966-4065`, `tests/command/checkout_test.rs:8628`, `tests/command/switch_test.rs:2416`). Still missing: Body Acceptance 4-5 — parallel-checkout worker-count assertion (`2 workers`) for `t/t2080-parallel-checkout-basics.sh#10` (`TC-0353`), explicitly deferred in `DEFER-CSR-02` alongside `#714`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Issue body Acceptance 4-5: parallel-checkout worker-count assertion (`2 workers` in `t/t2080-parallel-checkout-basics.sh#10` / `TC-0353`) was out of scope in `CSR-14` and deferred in `DEFER-CSR-02`.
  - Historical deferred item: `plan-20261117-checkout-switch-restore.md#DEFER-CSR-02` (parallel-checkout worker-count portion for `#715`).
- **目标文件与锚点**：
  - `src/command/restore.rs:1432-1565,3824-3832,3966-4065`
  - `src/utils/trace2.rs`
  - `tests/command/checkout_test.rs:8542-8690`
  - `tests/command/switch_test.rs:2416-2515`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. Ensure the parallel-checkout Phase-2 dispatcher introduced in `CSR2-07` (`src/command/restore.rs:1512-1565,3966-4065`) detects leading-directory symlinks (`AncestorCheck::Symlink`) before dispatching leaf writes: under `--force`, unlink the leading symlink once and create the real directory in a serialized pre-pass without touching the symlink target, then dispatch the eligible leaf blobs (`D/A.t`, `D/B.t`) across the parallel worker pool and record the worker count (`2`) in `GIT_TRACE2_EVENT`.
  2. Verify non-force `checkout` / `switch` with a leading-directory symlink still fails closed without touching the symlink target and reports `0` workers.
  3. Add a dual-backend E2E regression test `checkout_force_leading_dir_symlink_parallel_workers_tc0353` in `tests/command/checkout_test.rs` mirroring `t/t2080-parallel-checkout-basics.sh#10` (`TC-0353`) with `GIT_TRACE2_EVENT`, asserting `! -h D`, restored `D/A.t`/`D/B.t`, untouched `untracked/` target, and `2` checkout workers.
  4. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` (closing the remaining `DEFER-CSR-02` parallel-checkout note).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Under `checkout.workers=2` and `checkout.thresholdForParallelism=0`, `libra checkout --force HEAD` replaces a leading-directory symlink `D -> untracked` with a real directory `D/` (`! -h D`), restores `D/A.t` and `D/B.t` via parallel workers without ever traversing or modifying the symlink target `untracked/`, and records `2` parallel checkout workers in `GIT_TRACE2_EVENT`.
  - [x] AC2: Race safety is preserved under parallel workers: symlinked leading directories are unlinked and real directories created in a serialized ancestor-preparation pre-pass (or per-ancestor barrier) before parallel leaf writes execute, maintaining pinned-descriptor no-follow guarantees (`CSR-11`/`CSR-14`).
  - [x] AC3: `TC-0353` (`t/t2080-parallel-checkout-basics.sh#10`) passes end-to-end on both SQLite and pure-Redb, and existing `force_replaces_leading_dir_symlink` tests in `checkout_test` and `switch_test` remain green.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` reflect closing `DEFER-CSR-02` for parallel checkout with leading-directory symlinks.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::checkout_test::force_replaces_leading_dir_symlink) | test(=command::checkout_test::checkout_force_leading_dir_symlink_parallel_workers_tc0353) | test(=command::switch_test::force_replaces_leading_dir_symlink)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::checkout_test::force_replaces_leading_dir_symlink) | test(=command::checkout_test::checkout_force_leading_dir_symlink_parallel_workers_tc0353) | test(=command::switch_test::force_replaces_leading_dir_symlink)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-09] Issue #718: Implement `checkout --recurse-submodules` (`TC-0398`) and verify/align `checkout -b` `post-checkout` hook (`TC-0399`) + Comment #3 cascades (`#718`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — `checkout --[no-]recurse-submodules` & `submodule.recurse` config (`TC-0398`), `GIT_DIR` & `GIT_WORK_TREE` exported alongside `LIBRA_DIR`/`LIBRA_WORK_TREE` in repository hooks (`post-checkout` / `checkout -b`, `TC-0399`), plus Comment #3 unborn cascade tests; SQLite + pure-Redb green; **closes `CSR2` 15/15 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSR2-03`
- **基线现状（`bf950be`）**：Body (`TC-0366` `t/t2015-checkout-unborn.sh#5`: `checkout -b anothername` from unborn orphan) landed in `CSR-16` (`src/command/checkout.rs:849-870,5939-5991`, `checkout_b_from_unborn_orphan` at `tests/command/checkout_test.rs:8991`), and Comment #3's setup blockers (`checkout -b topic` / `checkout --orphan main` on unborn HEAD) were addressed by `CSR-16` and `I671-01/02` (though lacking E2E tests for `t3436#3/#10` and `t1400#12/#13`). Two comment requirements remain unimplemented/uncovered on `bf950be`: (1) Comment #1 (`TC-0398` `t/t2080-parallel-checkout-basics.sh#1`): `CheckoutArgs` (`src/command/checkout.rs:55-211`) has NO `--recurse-submodules` / `--no-recurse-submodules` flag and no recursive submodule checkout; (2) Comment #2 (`TC-0399` `t/t5403-post-checkout-hook.sh#3`): `execute_safe` (`src/command/checkout.rs:435-454`) invokes `RepoHook::PostCheckout` with `[old, new, "1"]`, but `src/internal/repo_hooks.rs:212,300-310` only checks `.libra/hooks/` (not `core.hooksPath`), restricts sandbox writable roots to `repo_root`, and has zero test coverage for unborn/committed `checkout -b` `post-checkout` hook args or `.git/post-checkout.args` D-layout behavior.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-10-31): `TC-0398` (`t/t2080-parallel-checkout-basics.sh#1`) Acceptance 2-3 requires `checkout --recurse-submodules B1`, which is unimplemented in `src/command/checkout.rs`.
  - Comment #2 (2026-10-31): `TC-0399` (`t/t5403-post-checkout-hook.sh#3`) Acceptance 2-4 requires `post-checkout` hook args (`old=new=HEAD` / zero on unborn, flag `1`) and `.git/post-checkout.args` (D-layout / `GIT_DIR` hook-file path handling) with no completed card or test covering `TC-0399`.
  - Comment #3 (2026-11-03): `TC-2384`/`TC-2453` (`t3436-rebase-more-options.sh#10/#3`) and `TC-3171`/`TC-3172` (`t1400-update-ref.sh#12/#13`) setup cascades lack E2E regression tests verifying the downstream commands pass after the unborn checkout fixes.
- **目标文件与锚点**：
  - `src/command/checkout.rs:55-211,433-456,1220-1254`
  - `src/internal/repo_hooks.rs:200-340`
  - `tests/command/checkout_test.rs:8991-9098`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/commands/hooks.md`
  - `docs/development/commands/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. Add `--recurse-submodules` / `--no-recurse-submodules` (toggle pair, `overrides_with`) to `CheckoutArgs` (`src/command/checkout.rs:55-211`) and read `submodule.recurse` via `ConfigKv` when neither flag is passed. After top-level checkout/restore completes with recursion enabled, inspect `160000` gitlink entries in the target tree and for each initialized nested submodule (`.libra` or `.git` present inside the submodule dir) recursively detach-checkout the recorded gitlink commit (respecting `--force` and failing closed on dirty submodule working trees without `--force`).
  2. Inspect and update `src/internal/repo_hooks.rs:206-315` and `src/command/checkout.rs:433-456` so `post-checkout` runs with Git-exact `[old_oid, new_oid, flag]` args for both unborn `checkout -b new1` (`0000...`, `0000...`, `1`) and committed `checkout -b new1` (`HEAD`, `HEAD`, `1`), honors `core.hooksPath` when configured, sets `GIT_DIR` (pointing to worktree metadata dir) in the hook environment, and allows explicit test/hook capture of args (documenting the `.libra` vs `.git` D-layout boundary in `COMPATIBILITY.md` while ensuring `t5403#3` works when the hook writes under `GIT_DIR` or repo root).
  3. Add dual-backend E2E tests in `tests/command/checkout_test.rs` covering: (a) `TC-0398` (`t2080#1` fresh-repo `checkout -b B2` + `checkout --recurse-submodules B1`), (b) `TC-0399` (`t5403#3` `post-checkout` hook args on unborn and committed `checkout -b new1`), and (c) Comment #3 sequences (`TC-2384`/`TC-2453` `t3436#10/#3` and `TC-3171`/`TC-3172` `t1400#12/#13`).
  4. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,hooks}.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra checkout` accepts `--recurse-submodules` / `--no-recurse-submodules` (toggle pair, last wins, honoring `submodule.recurse` config) and recursively updates initialized submodule working trees to the target commit's `160000` gitlink OIDs while preserving fail-closed safety (`ADR-MG-01`) for uninitialized/unowned directories.
  - [x] AC2: `TC-0398` (`t/t2080-parallel-checkout-basics.sh#1`) passes end-to-end on both SQLite and pure-Redb: `libra init sub && libra checkout -b B2` in a fresh unborn repo, `B2`/`B1` commits with symlinks/submodules, and `libra checkout --recurse-submodules B1` all succeed.
  - [x] AC3: `TC-0399` (`t/t5403-post-checkout-hook.sh#3`) `post-checkout` hook behavior is verified and passes on both SQLite and pure-Redb: `libra checkout -b new1` invokes `post-checkout` with `[old_oid, new_oid, "1"]` (`0000...` on unborn HEAD; `HEAD` OID on committed HEAD), honors `core.hooksPath` when set, and permits hook-side argument capture without failing or silently skipping the hook (with explicit handling/documentation for `.libra/` vs `.git/post-checkout.args` layout).
  - [x] AC4: Comment #3 setup cascades (`TC-2384`/`TC-2453` `t3436#10/#3` unborn `checkout -b topic` + `TC-3171`/`TC-3172` `t1400#12/#13` unborn `checkout --orphan main` -> `update-ref`) are verified by dual-backend E2E tests alongside `TC-0366` (`checkout_b_from_unborn_orphan`).
  - [x] AC5: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,hooks}.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::checkout_test::checkout_b_from_unborn_orphan) | test(/^command::checkout_test::checkout_recurse_submodules_/) | test(/^command::checkout_test::checkout_b_post_checkout_hook_/) | test(/^command::checkout_test::checkout_unborn_cascade_/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::checkout_test::checkout_b_from_unborn_orphan) | test(/^command::checkout_test::checkout_recurse_submodules_/) | test(/^command::checkout_test::checkout_b_post_checkout_hook_/) | test(/^command::checkout_test::checkout_unborn_cascade_/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-10] Issue #720: Fix `<rev>...` multi-base diagnostic in `rebase --onto`, 3+-commit `merge-base --all`, `--is-ancestor` arity/exit codes, and checkout start-point tests (`#720`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0390`: `rev-parse <rev>...` and `checkout -b <branch> <rev>...`) landed via `GII-12`/`GII-23` (`crates/libra-core/src/utils/util.rs:5909-5923`, `src/command/checkout.rs:5739-5769`), and `TC-3437` (`merge-base --all --octopus`) landed via `MX-12` (`src/command/merge_base.rs:234-250`). `checkout -B <rev>...` (`TC-0403`), `checkout -b <rev>^` (`TC-2284`/`2416`), `checkout -b/-B <tag>` (`TC-2318..2320`), and 2-arg `merge-base --is-ancestor` (`TC-3444..3446`) already route through updated resolvers, but have ZERO regression tests. Still broken on `bf950be`: (1) `crates/libra-core/src/utils/util.rs:5918-5921` emits `"symmetric difference '{name}' has {} best merge bases, expected exactly one"` instead of `"need exactly one merge base"` (`TC-2279` / `t3416#7`), and `preflight_rebase_gitlinks` (`src/command/rebase.rs:1016-1025`) must not resolve `--onto main...` against pre-switch HEAD before switching to `F` (`TC-2275`/`2278`); (2) `src/command/merge_base.rs:196-205` still hard-rejects 3+ commits without `--octopus` (`"merge-base requires exactly two commits, got 3"`, `TC-3443`), even though `crates/libra-core/src/internal/merge_base.rs:534` already implements `merge_bases_many`; (3) `src/command/merge_base.rs:164-205` exits `128` (not `129`) on 0/1 args for `--is-ancestor` and omits `"--is-ancestor takes exactly two commits"` on 3+ args (`TC-3448`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-10-31): `TC-0403` (`t/t2018-checkout-branch.sh#13`) — `checkout -B <branch> <rev>...` merge-base start-point had no explicit task card/AC/test (`GII-23` only covered `checkout -b`).
  - Comment #2 (2026-11-03): `TC-2274`/`TC-2275`/`TC-2277`/`TC-2278`/`TC-2279` (`t3416-rebase-onto-threedots.sh#2/#3/#5/#6/#7`) — `rebase [-i] --onto <rev>...<rev>` / `<rev>...` with `<branch>` and multiple-base error `"need exactly one merge base"` have no task card and wrong diagnostic (`util.rs:5919`).
  - Comment #2 (2026-11-03): `TC-2284`/`TC-2416` (`t3400-rebase.sh#6/#14`) — `checkout -b <branch> <rev>^` start-point resolution has no task card/regression test.
  - Comment #2 (2026-11-03): `TC-2318`/`TC-2319`/`TC-2320` (`t3400-rebase.sh#22/#23/#24`) — `checkout -b/-B <branch> <tag>` when branch deleted and tag remains has no task card/regression test.
  - Comment #2 (2026-11-03): `TC-3443` (`t6010-merge-base.sh#8`) — `merge-base --all MMA MMB MMC` (3+ commits without `--octopus`) still fails at `src/command/merge_base.rs:199` with `merge-base requires exactly two commits, got 3`.
  - Comment #2 (2026-11-03): `TC-3444`/`TC-3445`/`TC-3446`/`TC-3448` (`t6010-merge-base.sh#13/#14/#15/#17`) — `merge-base --is-ancestor` behavior lacks tests and 0/1/3-arg validation at `src/command/merge_base.rs:164-205` still exits 128 instead of 129 (0/1 args) and lacks `--is-ancestor takes exactly two commits` (3 args).
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/util.rs:5905-5925`
  - `src/command/merge_base.rs:161-318`
  - `src/command/rebase.rs:1008-1060,2385-2435,6203-6206`
  - `src/command/checkout.rs:5739-5769`
  - `tests/command/merge_base_test.rs`
  - `tests/command/rebase_test.rs`
  - `tests/command/checkout_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/merge-base.md`
  - `docs/commands/zh-CN/merge-base.md`
  - `docs/development/commands/merge-base.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/merge-base.en.md`
- **实施步骤**：
  1. Update `crates/libra-core/src/utils/util.rs:5916-5922` so 0 or >1 merge bases in `<left>...<right>` return an error message containing `"need exactly one merge base"` (matching Git `t3416-rebase-onto-threedots.sh#7`), and verify `src/command/rebase.rs` (`preflight_rebase_gitlinks`, `run_rebase_start`, `build_interactive_todo_plan` at lines 1016-1048, 2386-2420) evaluates `--onto <rev>...` relative to `<branch>` when `<branch>` is specified (`rebase [-i] --onto main... F`) rather than the pre-switch HEAD.
  2. Update `src/command/merge_base.rs:164-205,272-309`: (a) for `--is-ancestor`, reject `< 2` commits with exit code `129` (`CliError::command_usage`) and `> 2` commits with exit code `128` and message `"--is-ancestor takes exactly two commits"` (matching `t6010#17`); (b) for default / `--all` mode without `--octopus`/`--independent`/`--fork-point`/`--is-ancestor`, accept 2+ commits: call `merge_base::merge_bases(&resolved[0], &resolved[1])` for 2 commits and `merge_base::merge_bases_many(&resolved[0], &resolved[1..])` for 3+ commits (`TC-3443` / `t6010#8`); (c) keep `--fork-point` accepting 1 or 2 commits (note line 178 currently rejects 1-arg `--fork-point`, fix that too if needed).
  3. Add dual-backend E2E regression tests in `tests/command/checkout_test.rs` (`TC-0403` `checkout -B <branch> <rev>...`, `TC-2284`/`2416` `checkout -b <rev>^`, `TC-2318..2320` `checkout -b/-B <tag>`), `tests/command/rebase_test.rs` (`TC-2274`/`2275`/`2277`/`2278`/`2279` `t3416#2/#3/#5/#6/#7` including interactive `-i` and `"need exactly one merge base"`), and `tests/command/merge_base_test.rs` (`TC-3443` `merge-base --all A B C`, `TC-3444..3446` `--is-ancestor`, `TC-3448` 0/1/3-arg exit codes & diagnostic).
  4. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{merge-base,checkout,rebase}.md`, `docs/development/commands/merge-base.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{merge-base,checkout,rebase}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `<rev>...<rev>` / `<rev>...` resolution emits `"need exactly one merge base"` when 0 or 2+ merge bases exist (`TC-2279` / `t3416-rebase-onto-threedots.sh#7`), and `rebase [-i] --onto <rev>...<rev> [<branch>]` and `rebase [-i] --onto <rev>... <branch>` evaluate omitted right-hand `HEAD` against `<branch>` (not pre-switch HEAD), passing `TC-2274`/`2275`/`2277`/`2278`/`2279`.
  - [x] AC2: `checkout -B <branch> <rev>...` (`TC-0403` `t2018#13`), `checkout -b <branch> <rev>^` (`TC-2284`/`2416` `t3400#6/#14`), and `checkout -b/-B <branch> <tag>` when a same-named branch was deleted (`TC-2318`/`2319`/`2320` `t3400#22/#23/#24`) all succeed matching Git 2.56.0.
  - [x] AC3: `libra merge-base [--all] <c1> <c2> <c3>...` (3+ commits without `--octopus`, `TC-3443` / `t6010-merge-base.sh#8`) computes Git's hypothetical-merge LCA via `merge_base::merge_bases_many(&resolved[0], &resolved[1..])` and prints all bases under `--all` (or the first without `--all`).
  - [x] AC4: `libra merge-base --is-ancestor` passes `TC-3444`/`3445`/`3446`/`3448` (`t6010#13/#14/#15/#17`): 2-arg ancestor/self/diverged checks exit 0/0/1; 0-arg or 1-arg invocations exit `129` (usage error); 3+-arg invocations exit `128` with stderr containing `--is-ancestor takes exactly two commits`.
  - [x] AC5: All new and existing tests pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{merge-base,checkout,rebase}.md`, `docs/development/commands/merge-base.md`, and `../libra-backend` docs are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::merge_base_test::/) | test(/^command::checkout_test::.*threedot|checkout_b_.*caret|checkout_b_.*tag/) | test(/^command::rebase_test::.*threedot/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::merge_base_test::/) | test(/^command::checkout_test::.*threedot|checkout_b_.*caret|checkout_b_.*tag/) | test(/^command::rebase_test::.*threedot/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-11] Issue #721: Implement `advice.checkoutAmbiguousRemoteBranchName` and `^hint: ` advice output for multi-remote DWIM (`TC-0407` / `#721`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0396` `t/t2024-checkout-dwim.sh#4`: multi-remote DWIM refuses without pathspec fallback) landed in `CSR-17` (`src/command/switch.rs:784-802`, `src/command/checkout.rs:1325`, `tests/command/checkout_test.rs:9099`). However, Comment #1 (`TC-0407` `t/t2024-checkout-dwim.sh#5`) STILL FAILS on `bf950be`: `advice.checkoutAmbiguousRemoteBranchName` has 0 matches across `src/` and `crates/libra-core/`, and `find_guess_target` (`src/command/switch.rs:791-802`) unconditionally attaches `.with_hint(...)` which `CliError` renders as `Hint:` (`crates/libra-core/src/utils/error.rs:1369`) rather than Git's `^hint: `.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-10-31): `TC-0407` (`t/t2024-checkout-dwim.sh#5`) — `checkout foo` matching multiple remote-tracking branches must emit a `^hint: ` line by default and suppress it when `advice.checkoutAmbiguousRemoteBranchName=false`, keeping `main` checked out and clean; `CSR-17` neither implemented `advice.checkoutAmbiguousRemoteBranchName` nor emitted lowercase `^hint: `.
- **目标文件与锚点**：
  - `src/command/switch.rs:741-815,1479-1481`
  - `src/command/checkout.rs:1097-1104,1322-1331`
  - `tests/command/checkout_test.rs:9099-9210`
  - `tests/command/switch_test.rs:2516-2679`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/commands/switch.md`
  - `docs/commands/zh-CN/switch.md`
  - `docs/commands/config.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. Add a helper `read_advice_checkout_ambiguous_remote() -> Result<bool, SwitchError>` in `src/command/switch.rs` reading `advice.checkoutAmbiguousRemoteBranchName` via `ConfigKv` (case-insensitive key lookup with `-c` override and local->global->system cascade, defaulting to `true` when unset, matching Git boolean parsing on both SQLite and Redb).
  2. Update `find_guess_target` (`src/command/switch.rs:784-803`, passing `&OutputConfig` or a `show_human_advice: bool` flag from `resolve_switch_branch_target` and `resolve_checkout_dwim_remote`): when `advice.checkoutAmbiguousRemoteBranchName` is `true` and human output is active (`!output.quiet && !output.is_json()`), emit Git-format lowercase `hint: ` lines on stderr (analogous to `src/command/add.rs:679`: e.g. `hint: If you meant to check out a remote tracking branch on, e.g. '<first>',` / `hint: you can do so by fully qualifying the name with the --track option:` / `hint:     libra checkout --track <remote>/<branch>` / `hint: Disable this message with "libra config set advice.checkoutAmbiguousRemoteBranchName false"`), and omit `with_hint(...)` / `hint: ` lines completely when `advice.checkoutAmbiguousRemoteBranchName=false`. Keep JSON error hints gated by the same config boolean.
  3. Add dual-backend E2E tests in `tests/command/checkout_test.rs` (`dwim_ambiguous_remote_advice_config_tc0407`) and `tests/command/switch_test.rs` verifying default `^hint: ` presence, `-c advice.checkoutAmbiguousRemoteBranchName=false` suppression (`! "^hint: "` and `! "^Hint: "`), persistent config suppression, and unchanged clean `main` branch against Git 2.56.0.
  4. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch,config}.md`, `docs/development/commands/{checkout,switch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,switch,config}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: When `checkout <name>` or `switch <name>` hits multi-remote DWIM ambiguity with `advice.checkoutAmbiguousRemoteBranchName` unset or `true`, stderr contains `matched multiple (<N>) remote tracking branches` AND at least one line matching `^hint: ` (lowercase, matching Git `t/t2024-checkout-dwim.sh#5`), exiting nonzero while leaving `main` checked out and clean.
  - [x] AC2: When `advice.checkoutAmbiguousRemoteBranchName=false` (via `-c` override or local/global/system config on SQLite or Redb), stderr STILL reports the ambiguity error and exits nonzero, contains ZERO lines matching `^hint: ` (and no `Hint:` line), and leaves `main` checked out and clean.
  - [x] AC3: Structured `--json` / `--machine` output remains valid and clean (no stray `eprintln!("hint: ...")` leaking into JSON stdout or corrupting stderr JSON contracts).
  - [x] AC4: `TC-0396` (`t2024#4`) and `TC-0407` (`t2024#5`) pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch,config}.md`, and `../libra-backend` docs document `advice.checkoutAmbiguousRemoteBranchName`.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::checkout_test::dwim_ambiguous_remote/) | test(/^command::switch_test::dwim_ambiguous_remote/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::checkout_test::dwim_ambiguous_remote/) | test(/^command::switch_test::dwim_ambiguous_remote/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-12] Issue #723: Preserve staged/unstaged changes on same-commit `checkout -B`/`--detach` and close `t6433`/`t3437`/`t3424`/`t3420` comment TCs (`#723`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0404` `t/t2018-checkout-branch.sh#21`: `checkout -B` preserving mergeable staged changes) landed in `CSR-18` (`src/command/switch.rs:1004-1067`, `tests/command/checkout_test.rs:9300`), and `plan_two_way_switch` already preserves unrelated unstaged edits when `head_oid != target_commit` (Comment #1 `TC-2023`/`2024`/`2026` & `TC-2506`, lacking dedicated tests). Still broken on `bf950be`: `src/command/switch.rs:1087-1098` only calls `plan_two_way_switch` when `head_oid != target_commit`; when `head_oid == target_commit` (same-commit `checkout --detach A3` in `t3437` or `checkout -B testing localmods` in `t3424`), it falls into `_` -> `ensure_clean_status_for_commit` and refuses dirty staged/unstaged state with exit 128 (`LBR-REPO-003`). Comment #2's `t3437` (`TC-2388`/`2389`/`2457..2459`/`2477`), `t3424` (`TC-2463`/`2402..2406`/`2464..2473`), and `t3420#51` (`TC-2506`) have no task cards or regression tests.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-03): `TC-2023`/`TC-2024`/`TC-2026` (`t/t6433-merge-toplevel.sh#13-#15`) — preserving unrelated unstaged edits on `checkout -B main two` (and keeping refusal on genuinely conflicting paths) has no AC/regression test in `CSR-18`.
  - Comment #2 (2026-11-03): `TC-2389`/`TC-2457`/`TC-2458`/`TC-2459`/`TC-2477` (`t3437-rebase-fixup-options.sh#7/#9/#10/#13/#14`) — same-commit `checkout --detach` with staged changes still fails at `src/command/switch.rs:1091-1097` (`head_oid == target_commit`), plus verify `TC-2388` (`checkout --detach` index sync).
  - Comment #2 (2026-11-03): `TC-2402..TC-2406`/`TC-2464..TC-2473` (`t3424-rebase-empty.sh#5..#20`) — same-commit `checkout -B testing localmods` still fails at `src/command/switch.rs:1091-1097`, plus verify `TC-2463` (`t3424#4` rebase staged `numbers` cleanup).
  - Comment #2 (2026-11-03): `TC-2506` (`t3420-rebase-autostash.sh#51`) — `checkout -b not-the-feature-branch unrelated-onto-branch` with non-conflicting modified `file0` has no regression test.
- **目标文件与锚点**：
  - `src/command/switch.rs:1004-1109,5768-5803,6076-6095`
  - `src/command/checkout.rs:913-980,5522-5549,7726-7763`
  - `src/command/rebase.rs:6295-6360`
  - `tests/command/checkout_test.rs:9211-9361`
  - `tests/command/rebase_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. Update `src/command/switch.rs::ensure_switch_clean_or_force_with_plan` (lines 1084-1099): change `Some(head_oid) if head_oid != target_commit => plan_two_way_switch(head_oid, target_commit).await?` to `Some(head_oid) => plan_two_way_switch(head_oid, target_commit).await?` so same-commit transitions (`head_oid == target_commit`) automatically place every non-D/F-colliding staged and unstaged dirty path into `preserve_paths` (while still rejecting unmerged index stages 1..=3 and untracked overwrites).
  2. Verify `restore_to_commit_rollback_safe_with_options` (`src/command/checkout.rs:5522`) and `restore_to_commit_with_options` (`src/command/switch.rs:6084`) preserve EVERY entry in `preserve_paths` in BOTH the index and the working tree when `head_oid == target_commit` (including staged deletions, staged additions, staged modifications, and unstaged edits), and confirm `checkout --detach <other-commit>` (`TC-2388`) syncs the index cleanly so no stale staged diff remains.
  3. Inspect `src/command/rebase.rs` empty-commit handling (`RebaseEmptyMode::Drop`/`Keep` around line 6311 and abort/stop paths) to verify whether `t3424-rebase-empty.sh#4` (`TC-2463`) still leaves a stale staged `numbers` entry on `bf950be`, and fix any index-cleanup leak found.
  4. Add dual-backend E2E regression tests in `tests/command/checkout_test.rs` and `tests/command/rebase_test.rs` covering: (a) Comment #1 `t6433#13-#15` (`TC-2023`/`2024`/`2026`: unstaged edit on identical file preserved on `checkout -B main two`, conflicting edit still refused), (b) `t3420#51` (`TC-2506`: `checkout -b not-the-feature-branch unrelated-onto-branch` with non-conflicting modified `file0`), (c) `t3437#6-#14` (`TC-2388`/`2389`/`2457..2459`/`2477`: `checkout --detach A3` syncing index and same-commit detach preserving staged state), and (d) `t3424#4-#20` (`TC-2463`/`2402..2406`/`2464..2473`: rebase empty + same-commit `checkout -B testing localmods`).
  5. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,switch}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `ensure_switch_clean_or_force_with_plan` (`src/command/switch.rs:1084-1099`) runs 2-way merge preservation for `Some(head_oid)` regardless of whether `head_oid == target_commit` or `head_oid != target_commit`, so same-commit `checkout -B <branch> <same-commit>`, `checkout --detach <same-commit>`, `checkout -b <new> <same-commit>`, and `switch` preserve all staged and unstaged changes (while still rejecting unmerged index stages 1..=3).
  - [x] AC2: Switching/resetting with unrelated unstaged edits (`TC-2023`/`TC-2024`/`TC-2026` `t/t6433-merge-toplevel.sh#13-#15` and `TC-2506` `t/t3420-rebase-autostash.sh#51`) succeeds with exit 0, moves HEAD/branch to target, preserves the unstaged modification untouched (`status --short` shows ` M <file>`), and still refuses genuinely conflicting edits where HEAD != target.
  - [x] AC3: `checkout --detach <commit>` (`TC-2388`, `TC-2389`/`2457`/`2458`/`2459`/`2477` `t3437#7/#9/#10/#13/#14`) syncs the index cleanly when switching to a different commit and preserves non-conflicting staged changes when detaching to the same commit (or a commit with identical entry).
  - [x] AC4: `t3424-rebase-empty.sh` (`TC-2463` root cause + `TC-2402..2406`/`TC-2464..2473` `#5..#20`) does not leak stale staged `numbers` on empty-commit rebase abort/drop and `checkout -B testing localmods` succeeds on both SQLite and pure-Redb.
  - [x] AC5: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch}.md`, and `../libra-backend` docs are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::checkout_test::force_branch_b_preserves_staged_mergeable_changes) | test(/^command::checkout_test::checkout_same_commit_preserves_/) | test(/^command::checkout_test::checkout_b_preserves_unrelated_unstaged_/) | test(/^command::rebase_test::.*t3424|.*t3437/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::checkout_test::force_branch_b_preserves_staged_mergeable_changes) | test(/^command::checkout_test::checkout_same_commit_preserves_/) | test(/^command::checkout_test::checkout_b_preserves_unrelated_unstaged_/) | test(/^command::rebase_test::.*t3424|.*t3437/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-13] Issue #724: Support custom `remote.<name>.fetch` DWIM refspecs, `checkout <branch> --`, and `switch --track=inherit|direct` / `autoSetupMerge=inherit` (`#724`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CSR2-11`
- **基线现状（`bf950be`）**：Body (`TC-0410` `t/t2024-checkout-dwim.sh#8` standard `refs/remotes/repo_a/bar` DWIM) and Comment #2 `TC-2820` (`t2060-switch.sh#13` `switch foo` DWIM) landed via `CSR-19` (`tests/command/checkout_test.rs:9362`) and `CO-30`. Three concrete gaps remain on `bf950be`: (1) `find_guess_target` / `find_remote_tracking_commit` (`src/command/switch.rs:741-889`) ONLY scan `refs/remotes/<remote.name>/<branch>` and never read `remote.<name>.fetch` refspecs (`+refs/heads/*:refs/remotes/other_b/*`, `+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*`, `+refs/heads/*:refs/repo_d/*`) — breaking `TC-0411`/`0416`/`0417`/`0420` (`t2024#9/#15/#16/#19`); (2) `CheckoutArgs` (`src/command/checkout.rs:204-211`) does not record an explicit trailing `--` when no paths follow it (`checkout spam --`, `TC-0420` Acceptance 3); (3) `SwitchArgs` (`src/command/switch.rs:82-88`) still has `pub track: bool` with `conflicts_with_all = ["create", "detach"]`, no `--no-track`, no `--track=direct|inherit`, and `switch -c`/`-C` (`src/command/switch.rs:1227-1372`) never invokes `branch::plan_checkout_branch_tracking` / `branch.autoSetupMerge=inherit` — breaking `TC-2819` (`t2060#15`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-10-31): `TC-0411` (`t2024#9` `baz`), `TC-0416` (`t2024#15` `spam`), `TC-0417` (`t2024#16` `eggs`), and `TC-0420` (`t2024#19` `checkout spam --`) rely on custom `remote.<name>.fetch` refspecs (`refs/remotes/other_b/*`, `refs/remotes/extra_dir/repo_c/extra_dir/*`, `refs/repo_d/*`), whereas `find_guess_target` (`src/command/switch.rs:741-768`) only checks `refs/remotes/<remote.name>/<branch>`.
  - Comment #1 (2026-10-31): `TC-0420` (`t2024#19` Acceptance 3) `checkout <branch> --` disambiguation when a same-named file exists is not distinguished in `CheckoutArgs` (`src/command/checkout.rs:204-211`).
  - Comment #2 (2026-11-03): `TC-2819` (`t2060-switch.sh#15`) — `switch --track=inherit|direct` and `branch.autoSetupMerge=inherit` for `switch -c` are uncovered (`src/command/switch.rs:82-88` still uses `pub track: bool` and `switch -c` omits `branch.autoSetupMerge`).
- **目标文件与锚点**：
  - `src/command/switch.rs:62-128,741-889,1202-1372`
  - `src/command/checkout.rs:55-211,1094-1156,1299-1338`
  - `src/command/branch.rs:3096-3252`
  - `src/cli.rs:2780-2845`
  - `tests/command/checkout_test.rs:9362-9630`
  - `tests/command/switch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/commands/switch.md`
  - `docs/commands/zh-CN/switch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/switch.en.md`
- **实施步骤**：
  1. Extend `src/command/switch.rs::find_guess_target` and `find_remote_tracking_commit` (lines 741-889) to read each remote's `remote.<name>.fetch` refspecs via `ConfigKv::get_var_all_case_insensitive` (reusing `fetch.rs`'s refspec parser): map `refs/heads/<branch_name>` through each positive (non-negative, respecting negative refspecs) fetch refspec to compute the local destination ref (e.g. `refs/remotes/other_b/baz`, `refs/remotes/extra_dir/repo_c/extra_dir/spam`, `refs/repo_d/eggs`), look up that ref in the ref store (checking both scoped and unscoped storage entries for SQLite & Redb parity), and return the matching `(remote, remote_branch, tracking_ref, commit)`. Also teach `branch::plan_checkout_branch_tracking` (`src/command/branch.rs:3096-3252`) to record `branch.<name>.remote = <remote>` and `branch.<name>.merge = refs/heads/<remote_branch>` for custom-refspec DWIM targets.
  2. Add a `rewrite_checkout_pathspec_separator_args` helper in `src/cli.rs` (mirroring `rewrite_reset_pathspec_separator_args` at `src/cli.rs:2780`) and a hidden `#[clap(long = "__has_double_dash", hide = true)] has_double_dash: bool` field on `CheckoutArgs` (`src/command/checkout.rs:55-211`). In `disambiguate_path_argument` (`src/command/checkout.rs:1299-1338`), when `args.has_double_dash && args.pathspec.is_empty()` (`checkout <branch> --`), return `Ok(())` immediately without falling back to `index_matches_path`, so `checkout spam --` resolves `spam` as a branch/DWIM target even when a tracked file `spam` exists.
  3. Upgrade `SwitchArgs` (`src/command/switch.rs:82-89`) to match `CheckoutArgs` (`src/command/checkout.rs:92-107`): change `track` to `Option<branch::BranchTrackMode>` (`--track[=direct|inherit]` / `-t`, `conflicts_with = "detach"`, NOT conflicting with `create`/`force_create`) and add `--no-track` (`overrides_with = "track"`). Wire `branch::plan_checkout_branch_tracking` and `branch::apply_planned_branch_upstream` into `switch -c`, `switch -C`, and `switch --track <remote>/<branch>` (`src/command/switch.rs:1202-1372`) with rollback safety, honoring `branch.autoSetupMerge=inherit|always|true|false` (`TC-2819`).
  4. Add dual-backend E2E tests in `tests/command/checkout_test.rs` (`TC-0411` `baz`, `TC-0416` `spam`, `TC-0417` `eggs`, `TC-0420` `checkout spam --` with same-named file) and `tests/command/switch_test.rs` (`TC-2819` `switch -c` with `branch.autoSetupMerge=inherit` and `--track=direct|inherit` / `--no-track`, plus `TC-2820`), comparing against Git 2.56.0.
  5. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch}.md`, `docs/development/commands/{checkout,switch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,switch}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `find_guess_target` (`src/command/switch.rs`) evaluates each configured remote's `remote.<name>.fetch` refspecs (including custom destinations like `+refs/heads/*:refs/remotes/other_b/*`, `+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*`, and `+refs/heads/*:refs/repo_d/*`, plus default fallback), resolving unique matches and setting `branch.<branch>.remote=<remote>` and `branch.<branch>.merge=refs/heads/<branch>` across SQLite and Redb (`TC-0411`/`0416`/`0417` `t2024#9/#15/#16`).
  - [x] AC2: `libra checkout <branch> --` preserves the explicit `--` separator (via `src/cli.rs` rewrite + hidden flag on `CheckoutArgs`), unconditionally treating `<branch>` as a branch/revision (including DWIM) even when a same-named file exists in the index/worktree (`TC-0420` / `t2024#19` `checkout spam --`).
  - [x] AC3: `libra switch` supports `--track[=direct|inherit]` / `-t` and `--no-track` (including combined with `-c`/`-C`), honors `branch.autoSetupMerge=inherit|always|true|false` in `switch -c`/`-C`, and passes `TC-2819` (`t2060-switch.sh#15`) and `TC-2820` (`t2060-switch.sh#13`) on both SQLite and pure-Redb.
  - [x] AC4: Existing `CSR-19` (`TC-0410`), `CSR-10` (`checkout --track=inherit`), and `CO-30` (`switch foo`) tests remain green; `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,switch}.md`, `docs/development/commands/{checkout,switch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,switch}.en.md` are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::checkout_test::dwim_single_/) | test(/^command::checkout_test::checkout_dwim_custom_refspec_/) | test(/^command::checkout_test::checkout_branch_double_dash_/) | test(/^command::switch_test::switch_track_inherit_/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::checkout_test::dwim_single_/) | test(/^command::checkout_test::checkout_dwim_custom_refspec_/) | test(/^command::checkout_test::checkout_branch_double_dash_/) | test(/^command::switch_test::switch_track_inherit_/)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-14] Issue #1008: Fix dir<->symlink & non-empty dir replacement across `merge`, `rebase`, and `reset --hard` (`t6415`/`t3433`/`t7104` / `#1008`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CSR2-15`
- **基线现状（`bf950be`）**：Body items (a) `checkout` replacing non-empty tracked dir with file (`CSR-20`/`CSR-30`, `tests/command/checkout_test.rs:9782,9838`) and (b) D/F merge recording `destdir~HEAD` stages 1+2 with no extra `modify/delete` line (`CSR-21`) landed in Wave V. Comment #1 and Comment #2 remain broken/uncovered on `bf950be`: (1) Comment #1 (`t6415#19-#24` / `TC-1929..1931`): `src/command/restore.rs:90,3880` reports `"refusing to replace non-empty worktree directory"` instead of Git's `"Updating the following directories would lose untracked files in them"`, and merge/checkout dir->symlink and symlink->dir lack E2E coverage across FF and `-s resolve`; (2) Comment #2 `TC-2449..2451` (`t3433#2-#4`): `src/command/rebase.rs:6746-6750` deletes dropped files without pruning empty parent dirs (`DS/`), and `write_workdir_symlink` (`src/command/rebase.rs:5443-5446`) calls `fs::remove_file(&file_path)` on directory `DS/` -> `Is a directory (os error 21)`; (3) Comment #2 `TC-2555..2556` (`t7104#2-#3`): `src/command/reset.rs:5275-5278`, `4357-4367`, `2215-2222`, and `6496-6502` only call `fs::remove_dir` (or error on `is_dir()`) when replacing non-empty directory `hello/` with file/symlink `hello`, failing `reset --hard` + rollback and cascading into `TC-2556`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-03): Replacing a non-empty tracked directory with a tracked symlink (and symlink -> directory transition) in `checkout` and `merge`/fast-forward materialization (e.g. `merge -s resolve test2` on `a/b-2 -> b`), reporting untracked files inside directories with `error: Updating the following directories would lose untracked files in them`, and `t/t6415-merge-dir-to-symlink.sh#19-#24` (`TC-1929..TC-1931`).
  - Comment #2 (2026-11-03): `TC-2449`/`TC-2450`/`TC-2451` (`t3433-rebase-across-mode-change.sh#2/#3/#4`) — `rebase side1`, `rebase -m side1`, and `rebase -m --exec "sleep 1" side1` fail replacing directory `DS` with symlink (`Is a directory (os error 21)` at `src/command/rebase.rs:5443-5446,6746-6750`).
  - Comment #2 (2026-11-03): `TC-2555` (`t7104-reset-hard.sh#2`) — `reset --hard` fails with `Is a directory` / `Directory not empty` and rollback failure when restoring unmerged stage-2 file `hello` over non-empty directory `hello/` (`src/command/reset.rs:5275-5278,4357-4367,2215-2222`).
  - Comment #2 (2026-11-03): `TC-2556` (`t7104-reset-hard.sh#3`) — cascade leaving directory `hello/` and unexecuted `add before hello later` + `write-tree` index/cache-tree consistency check.
- **目标文件与锚点**：
  - `src/command/rebase.rs:5406-5452,6721-6773`
  - `src/command/reset.rs:2206-2235,4340-4415,5273-5345,6489-6528`
  - `src/command/restore.rs:88-96,3859-3886,4154-4240`
  - `src/command/merge.rs:4518-4540,5933-6063`
  - `tests/command/merge_test.rs`
  - `tests/command/rebase_test.rs`
  - `tests/command/reset_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/merge.md`
  - `docs/commands/rebase.md`
  - `docs/commands/reset.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/reset.en.md`
- **实施步骤**：
  1. Fix `src/command/rebase.rs::reset_workdir_tracked_only` (lines 6721-6773) to sort deletions deepest-first, remove dropped tracked files/symlinks via `fs::symlink_metadata` (not `full_path.exists()`, which misses broken symlinks), and prune now-empty parent directories (`util::clear_empty_dir`); update `write_workdir_symlink` and `write_workdir_blob` (`src/command/rebase.rs:5406-5452`) to remove an empty blocking directory (or blocking file/symlink ancestor for symlink->dir transitions) via `fs::symlink_metadata` without following symlinks, resolving `TC-2449..2451` (`t3433#2-#4`).
  2. Fix `src/command/reset.rs` (`perform_hard_reset_durable` lines 5275-5291, `install_target_entry_noreplace` lines 4357-4367, `write_guarded_worktree_value` lines 2215-2222, and `write_worktree_symlink` lines 6496-6502): when a hard reset must install a regular file or symlink over a non-empty non-submodule directory (e.g. `hello/` when restoring unmerged stage-2 file `hello`), safely remove the directory tree using no-follow descriptor-pinned removal (reusing the `restore.rs:4158` pattern while refusing submodule `.git`/`.libra` takeovers) and record directory backup/restore metadata cleanly so rollback never fails (`TC-2555`/`TC-2556`).
  3. Update `src/command/restore.rs:90,3862-3885` and `src/command/merge.rs` (both fast-forward at lines 5937,6050-6062 and non-FF `-s resolve`/recursive at lines 4518-4660): verify non-empty tracked dir -> symlink and symlink -> dir transitions succeed seamlessly in both `checkout` and `merge`, and when untracked files exist inside a directory being replaced by a file/symlink without `--force`, emit Git's `"error: Updating the following directories would lose untracked files in them"` diagnostic (preserving `LBR-CONFLICT-002` and keeping all untracked files intact).
  4. Add dual-backend E2E tests in `tests/command/merge_test.rs` (`t6415#19-#24` `TC-1929..1931`: dir->symlink, symlink->dir, untracked-in-dir diagnostic), `tests/command/rebase_test.rs` (`t3433#2-#4` `TC-2449..2451`: `rebase side1`, `rebase -m side1`, `rebase -m --exec "sleep 1" side1`), and `tests/command/reset_test.rs` (`t7104#2-#3` `TC-2555..2556`: `reset --hard` over non-empty `hello/` + `add before hello later` + `write-tree`).
  5. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,merge,rebase,reset}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{checkout,merge,rebase,reset}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Replacing a non-empty tracked directory with a tracked symlink — and replacing a tracked symlink with a tracked directory — succeeds with exit 0 in `checkout`, `merge` (both fast-forward and `-s resolve`/`recursive`), and `switch`, preserving unrelated paths; untracked files inside a replaced directory are never silently discarded and report Git's `Updating the following directories would lose untracked files in them` diagnostic (`TC-1929..TC-1931` / `t/t6415-merge-dir-to-symlink.sh#19-#24`).
  - [x] AC2: `libra rebase side1`, `libra rebase -m side1`, and `libra rebase -m --exec "sleep 1" side1` across a directory->symlink (and symlink->directory / dir->file) mode change (`DS` in `t/t3433-rebase-across-mode-change.sh#2-#4`, `TC-2449..TC-2451`) succeed with exit 0 without `Is a directory (os error 21)`, cleanly removing old directory entries + empty directories before creating symlink `DS`.
  - [x] AC3: `libra reset --hard` restoring an unmerged stage-2 (or target-tree) file or symlink `hello` over a non-empty non-submodule directory `hello/` (`TC-2555` / `t/t7104-reset-hard.sh#2`) succeeds with exit 0 without `Is a directory` or rollback failure, removes `hello/` safely without following symlinks, materializes file `hello`, and enables `TC-2556` (`t/t7104-reset-hard.sh#3`: `libra add before hello later` + `libra write-tree` index/cache-tree consistency check) to pass.
  - [x] AC4: All existing `CSR-20`/`CSR-30`/`CSR-21` tests (`t6402#21` `TC-1904`) plus new dual-backend E2E tests for `t6415#19-#24`, `t3433#2-#4`, and `t7104#2-#3` pass on both SQLite and pure-Redb.
  - [x] AC5: `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{checkout,merge,rebase,reset}.md`, and `../libra-backend` command docs are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::merge_test::.*dir_to_symlink|.*t6415/) | test(/^command::rebase_test::.*dir_to_symlink|.*t3433/) | test(/^command::reset_test::.*t7104|.*non_empty_dir/) | test(=command::checkout_test::replace_non_empty_tracked_dir_with_file)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::merge_test::.*dir_to_symlink|.*t6415/) | test(/^command::rebase_test::.*dir_to_symlink|.*t3433/) | test(/^command::reset_test::.*t7104|.*non_empty_dir/) | test(=command::checkout_test::replace_non_empty_tracked_dir_with_file)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`

### [CSR2-15] Issue #1037: Fix remaining `t2072#11` `--pathspec-from-file` error conditions in `libra restore` (`TC-2624` / `#1037`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`CSR-01` and `CSR-23` implemented `restore -p/--patch` (`TC-2607`/`2608`/`2609`/`2614`, `tests/command/restore_test.rs:2249,2440,2703`) and `--pathspec-from-file` + `--patch` mutual exclusion (`src/command/restore.rs:389-393`, `tests/command/restore_test.rs:2320`; family release card `CSR-25` remains pending). Still broken on `bf950be` in `src/command/restore.rs:347-351,389-400,1055-1059,1100-1103`: (1) `--pathspec-from-file` combined with positional pathspec args is never rejected and silently overwrites `args.pathspec` at line 1101 (exiting 0 instead of 129); (2) `--pathspec-file-nul` uses clap `requires = "pathspec_from_file"` at line 350, producing clap's generic error instead of `the option '--pathspec-file-nul' requires '--pathspec-from-file'`; (3) empty `--pathspec-from-file` returns `Ok(vec![])` -> `InvalidPathspec("no pathspec was given")` at line 1055 instead of verified Git `t2072#11` behavior (compare `src/command/checkout.rs:1472-1496`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Issue body `TC-2624` (`t/t2072-restore-pathspec-file.sh#11`): `--pathspec-from-file` combined with positional pathspec args silently overwrites `args.pathspec` at `src/command/restore.rs:1100-1102` and exits 0 instead of failing with `'--pathspec-from-file' and pathspec arguments cannot be used together`.
  - Issue body `TC-2624` (`t/t2072-restore-pathspec-file.sh#11`): `--pathspec-file-nul` without `--pathspec-from-file` uses clap `requires` (`src/command/restore.rs:350`) instead of emitting `the option '--pathspec-file-nul' requires '--pathspec-from-file'`.
  - Issue body `TC-2624` (`t/t2072-restore-pathspec-file.sh#11`): empty `--pathspec-from-file` list behavior (`src/command/restore.rs:1055-1058`) is unverified against `t2072#11`.
  - Historical incomplete release card: `plan-20261117-checkout-switch-restore.md#CSR-25`.
- **目标文件与锚点**：
  - `src/command/restore.rs:346-405,961-1060,1097-1110`
  - `tests/command/restore_test.rs:68-102,2249-2373`
  - `COMPATIBILITY.md`
  - `docs/commands/restore.md`
  - `docs/commands/zh-CN/restore.md`
  - `docs/development/commands/restore.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/restore.en.md`
- **实施步骤**：
  1. In `src/command/restore.rs:350`, remove `requires = "pathspec_from_file"` from `RestoreArgs.pathspec_file_nul` and add explicit validation in `execute_cli_safe` (and `execute_safe` / `run_restore`) matching `src/command/checkout.rs:506-548`: (a) if `pathspec_file_nul && pathspec_from_file.is_none()`, return `CliError::command_usage("the option '--pathspec-file-nul' requires '--pathspec-from-file'")`; (b) if `pathspec_from_file.is_some() && !pathspec.is_empty()`, return `CliError::command_usage("'--pathspec-from-file' and pathspec arguments cannot be used together")`.
  2. Inspect Git 2.56.0's exact behavior for every error condition in `t/t2072-restore-pathspec-file.sh#11` (including empty pathspec file, empty line / NUL-only input, `--pathspec-from-file` + `--patch`, `--pathspec-from-file` + positional pathspecs, and `--pathspec-file-nul` alone) and align `run_restore` (`src/command/restore.rs:1097-1105`) and `read_restore_pathspec_from_reader` (`src/command/restore.rs:961-1044`) accordingly (returning a clean no-op `RestoreOutput` when Git exits 0 on an empty list, or matching Git's exact error when Git errors on empty pathspec element).
  3. Add a dual-backend E2E regression test `restore_pathspec_from_file_error_conditions_tc2624` in `tests/command/restore_test.rs` checking every `t/t2072-restore-pathspec-file.sh#11` sub-case directly against Git 2.56.0 alongside existing `TC-2607`/`2608`/`2609`/`2614` tests.
  4. Update `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}restore.md`, `docs/development/commands/restore.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/restore.en.md` (and note `CSR-25` superseded/closed).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra restore --pathspec-from-file=<file> <pathspec>` (with or without `--`) exits `129` (`CliInvalidArguments`) with stderr containing `'--pathspec-from-file' and pathspec arguments cannot be used together`, without touching the worktree or index.
  - [x] AC2: `libra restore --pathspec-file-nul` without `--pathspec-from-file` exits `129` (`CliInvalidArguments`) with stderr containing `the option '--pathspec-file-nul' requires '--pathspec-from-file'` (matching Git and `src/command/checkout.rs:506-513`, rather than clap's generic required-argument message).
  - [x] AC3: Empty `--pathspec-from-file` (empty file, empty stdin, or empty/NUL-only entries) matches Git 2.56.0's exact exit code, diagnostic, and worktree/index preservation across every sub-case in `t/t2072-restore-pathspec-file.sh#11`.
  - [x] AC4: All 5 body TCs (`TC-2607`/`2608`/`2609`/`2614` `t2071-restore-patch.sh#6/#8/#9/#13` and `TC-2624` `t2072-restore-pathspec-file.sh#11`) pass on both SQLite and pure-Redb, and `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}restore.md`, `docs/development/commands/restore.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/restore.en.md` are updated and synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::restore_test::restore_patch_/) | test(/^command::restore_test::test_restore_pathspec_from_file/) | test(=command::restore_test::restore_pathspec_from_file_error_conditions_tc2624)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::restore_test::restore_patch_/) | test(/^command::restore_test::test_restore_pathspec_from_file/) | test(=command::restore_test::restore_pathspec_from_file_error_conditions_tc2624)'`
  - `cargo check --all-targets --no-default-features --features storage-redb,storage-queue && cargo clippy --all-targets --all-features -- -D warnings && cargo +nightly fmt --all --check`
