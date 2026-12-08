# Grep, Archive, Worktree, Reset, Clean, Rm, Mv & Submodule — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（15 个）：`#535`、`#536`、`#545`、`#552`、`#670`、`#735`、`#736`、`#755`、`#918`、`#922`、`#924`、`#934`、`#1013`、`#1038`、`#1049`。
> **当前状态（2026-12-08 Wave AG）**：**15/15 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

The GAW domain (`plan-20261205-grep-archive-worktree-reset-clean.md`) closes all 15 remaining open Git-compatibility issues across grep (#535, #918, #922, #924, #934), archive (#545), submodule (#552), reset (#536, #670, #1013), clean (#735, #736), mv (#755), rm (#1038), and worktree (#1049) against `main@bf950be`. Codebase inspection shows 14 cards require real implementation work (spanning quick surgical P0 fixes in `rm`, `worktree`, `clean -X -e`, `reset`, and `grep` up to major deferred capabilities: `submodule` command family, `archive` non-`.` `--remote`/`upload-archive`/`mktree`/`(attr:...)`/custom `tar.*` filters, `GIT_TRACE2_PERF` + `clean` directory pruning, `assume-unchanged` (`CE_VALID`), C-style octal unquoting in `apply`, and `grep --recurse-submodules`), while 1 card (`GAW-13` / `#1013`) is `verify_and_test` because `reset --hard main` is already fixed on `bf950be` and only needs the skipped `WC-10` AC5 (`t6415#15` / `TC-1926`) and `t7512` regression tests. Every card preserves SQLite + pure-Redb (`--no-default-features --features storage-redb,storage-queue`) dual-backend parity, keeps `COMPATIBILITY.md` line counts invariant for `compat_ledger_schema`, and synchronizes EN/zh-CN/dev docs plus `../libra-backend` via `sync-libra-command-docs.py`.

- **建议波次顺序**：Execute in 5 clean, write-set-disjoint waves (serializing `COMPATIBILITY.md` and `src/cli.rs` merges across waves):
- **Wave 1 (Fast P0/P1 surgical fixes — parallelizable across disjoint command files):** `GAW-14` (#1038 `rm.rs`), `GAW-15` (#1049 `worktree.rs`), `GAW-07` (#736 `clean.rs` `-X -e`), `GAW-02` (#536 `reset.rs`), and `GAW-10` (#922 `grep.rs` `--untracked` rev check).
- **Wave 2 (Chain follow-ons + foundational infrastructure — parallelizable across subsystems):** `GAW-06` (#735 `clean.rs` pruning + `trace2.rs` `GIT_TRACE2_PERF`, after `GAW-07`), `GAW-11` (#924 `grep/expr.rs` exit-128, after `GAW-10`), `GAW-13` (#1013 `reset_test.rs` `TC-1926` `verify_and_test`, after `GAW-02`), plus the two large feature pillars `GAW-03` (#545 `archive` + `mktree` + `:(attr:...)` + `upload-archive`) and `GAW-04` (#552 `submodule` command family + `.gitmodules`).
- **Wave 3 (Dependent consumer fixes):** `GAW-08` (#755 `mv` `TC-0733` via `GIT_TRACE2_PERF` + `apply.rs` C-style octal unquoting `TC-3106`, after `GAW-06`), `GAW-12` (#934 `cli.rs`/`output.rs`/`grep.rs` explicit `--color=auto` + `color.grep.match*` order, after `GAW-11`), and `GAW-05` (#670 `t4151` E2E + `rev-list` non-commit parent `TC-3498` using `mktree`, after `GAW-03` & `GAW-13`).
- **Wave 4 (Index flag & grep-submodule integration):** `GAW-09` (#918 `assume-unchanged` `CE_VALID` across `index_ext`/`update-index`/`ls-files`/`status`/`diff`/`grep`, after `GAW-12`).
- **Wave 5 (Final cross-pillar integration + full dual-backend closeout gate):** `GAW-01` (#535 `grep --recurse-submodules` content search + `SKIP_WORKTREE`, after `GAW-04` & `GAW-09`), followed by repo-wide `cargo +nightly fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, dual-backend full `cargo nextest run`, and `../libra-backend` docs sync (`--only grep reset archive mktree submodule clean mv rm worktree update-index ls-files apply clone index`).

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `GAW-01` | `#535` | `P1` | `implementation` | GAW-04, GAW-09 | `done / locally-accepted` | Implement real `grep --recurse-submodules` content search, pattern-type propagation, and `SKIP_WORKTREE` index-blob coverage (#535) |
| `GAW-02` | `#536` | `P0` | `implementation` | - | `done / locally-accepted` | Close remaining `reset` parity gaps: unmatched pathspec exit-0 (`TC-2605`), exit-128 alignment, `-N`/`-U`/`--recurse-submodules`, and `TC-0077` verification (#536) |
| `GAW-03` | `#545` | `P0` | `implementation` | - | `done / locally-accepted` | Complete `archive` parity: non-`.` `--remote`/`upload-archive`/`--exec`, `:(attr:...)` bare-repo pathspec, global/custom `tar.*` filters, `mktree` (`TC-0142`), and `export-subst` (#545) |
| `GAW-04` | `#552` | `P0` | `implementation` | - | `done / locally-accepted` | Implement Git-compatible `libra submodule` command family, `.gitmodules`, shallow submodules, and `clone --recurse-submodules` (#552) |
| `GAW-05` | `#670` | `P1` | `implementation` | GAW-03, GAW-13 | `done / locally-accepted` | Verify full `t4151` unborn-reset/am sequences (`TC-0081/0084/0085/0098/0111`) and fix `rev-list --objects` non-commit parent diagnostic (`TC-3498`) (#670) |
| `GAW-06` | `#735` | `P1` | `implementation` | GAW-07 | `done / locally-accepted` | Implement `GIT_TRACE2_PERF` and prune `-e`-excluded directories in `libra clean` (`TC-0558` / `t7300#54`) (#735) |
| `GAW-07` | `#736` | `P0` | `implementation` | - | `done / locally-accepted` | Fix `libra clean -X -e <pattern>` to add `-e` to ignore rules instead of subtracting matches (`TC-0557` / `t7300#22`) (#736) |
| `GAW-08` | `#755` | `P1` | `implementation` | GAW-06 | `done / locally-accepted` | Verify `TC-0733` (`t6421#1`) via `GIT_TRACE2_PERF` and implement C-style octal-escaped quoted paths in `apply` for `TC-3106` (`t4120#9`) (#755) |
| `GAW-09` | `#918` | `P1` | `implementation` | GAW-12 | `done / locally-accepted` | Implement `assume-unchanged` (`CE_VALID`) support and exclude i-t-a + assume-unchanged entries in `grep -L` (#918) |
| `GAW-10` | `#922` | `P1` | `implementation` | - | `done / locally-accepted` | Verify Git 2.56.0 live oracle parity for `grep --untracked` / `--no-index` with/without `--` and expand `no_index_untracked_reject_revs` (#922) |
| `GAW-11` | `#924` | `P2` | `implementation` | GAW-10 | `done / locally-accepted` | Align `grep` boolean expression syntax errors (leading `--and`) to Git 2.56.0 exit code 128 and close `#924` AC2 discrepancy (#924) |
| `GAW-12` | `#934` | `P1` | `implementation` | GAW-11 | `done / locally-accepted` | Distinguish explicit `--color=auto` over `color.grep`/`color.ui` and honor `color.grep.match*` declaration order (#934) |
| `GAW-13` | `#1013` | `P1` | `verify_and_test` | GAW-02 | `done / locally-accepted` | Write and verify skipped `WC-10` AC5 (`t6415#15` / `TC-1926`) and `t7512` cascade regression tests for `reset --hard main` (#1013) |
| `GAW-14` | `#1038` | `P0` | `implementation` | - | `done / locally-accepted` | Fix `libra rm` `--pathspec-from-file` / `--pathspec-file-nul` Git diagnostic parity and empty-stdin tests (`WC-12` / `TC-2678`) (#1038) |
| `GAW-15` | `#1049` | `P0` | `implementation` | - | `done / locally-accepted` | Accept unflagged path-shaped `libra worktree add ../other-wt other` by default (`TC-2291` / `t3400#39`) (#1049) |

## 任务卡明细

### [GAW-01] Issue #535: Implement real `grep --recurse-submodules` content search, pattern-type propagation, and `SKIP_WORKTREE` index-blob coverage (#535)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — recursive `grep --recurse-submodules` across worktree, `--cached`, `<rev>`, and `--tree <rev>` for `.libra` SQLite/Redb + `.git` submodules with bounded silent Git index v2/v3/v4 parser, symlink/cycle rejection, depth caps, pattern-type propagation `TC-1640`, `SKIP_WORKTREE` index-blob fallback `TC-1589`; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GAW-04`, `GAW-09`
- **基线现状（`bf950be`）**：All 10 issues/535.md coding cards (GP-01..GP-10) and all 27 plan-20261117-grep.md coding cards (GR-00..GR-29) landed on main@bf950be, delivering 5-level `-O` pager dispatch, binary detection, `--column`, `-p`/`--show-function`/`-W`, `--and`/`--or`/`--not`, `--color`, `--max-count -1`, and `--[no-]recursive`. However, `src/command/grep.rs:3631-3662` (`check_populated_gitlinks`) explicitly refuses populated submodules under `--recurse-submodules` with `LBR-UNSUPPORTED-001` (GP-10 / DEFER-GP-04), `tracked_files_from_index` (`src/command/grep.rs:3664-3697`) collects `0o160000` gitlinks only for refusal/skip rather than recursing into submodule repos, worktree grep does not fall back to index blobs for `SKIP_WORKTREE` entries, and closeout audit/release cards GP-11, GR-25, GR-28 remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 3: `rejects the --recurse-submodules option/argument` (`grep --recurse-submodules --cached searches entries with the SKIP_WORKTREE bit`; `grep --recurse-submodules --no-index ignores --recurse-submodules`) — GP-10 refused populated submodules with `LBR-UNSUPPORTED-001` (`DEFER-GP-04` / `#552` `DEFER-SM-03`) instead of searching them, and `SKIP_WORKTREE` sparse-checkout (`#551` SC-01) was refused.
  - Comment #3 (2026-09-23): TC-1589 (`grep --recurse-submodules --cached searches entries with the SKIP_WORKTREE bit`) and TC-1640 (`grep --recurse-submodules should pass the pattern type along`) remain refused/unimplemented under GP-10 / `DEFER-GP-04` / `#552` `DEFER-SM-03`.
  - Historical incomplete/deferred cards: `issues/535.md#GP-10` (LBR-UNSUPPORTED-001 refusal), `issues/535.md#DEFER-GP-04`, `issues/551.md#SC-01` (SKIP_WORKTREE interaction), `issues/535.md#GP-11` (audit closeout), `plan-20261117-grep.md#GR-25,GR-28` (release-point closeout).
- **目标文件与锚点**：
  - `src/command/grep.rs:253-270,3203-3697`
  - `tests/command/grep_test.rs`
  - `COMPATIBILITY.md:266`
  - `docs/commands/grep.md`
  - `docs/commands/zh-CN/grep.md`
  - `docs/development/commands/grep.md`
- **实施步骤**：
  1. Replace the `LBR-UNSUPPORTED-001` refusal in `src/command/grep.rs:3631-3662` (`check_populated_gitlinks`) with recursive submodule discovery (`collect_submodule_search_files`) for every in-scope `0o160000` gitlink whose working tree contains a populated `.libra` or `.git` repository (supporting nested submodules with cycle/depth guard matching Git, and silently skipping unpopulated gitlinks).
  2. In worktree and `--cached` modes (`src/command/grep.rs:3453-3495`, `3664-3697`), load each populated submodule's index and object store (SQLite or Redb for `.libra`; Git loose/pack objects + index for `.git`) via read-only storage opening, transform parent pathspecs to submodule-relative pathspecs, and emit `SearchFile` items carrying `<gitlink>/<entry>` display paths while reusing the parent's resolved `GrepPatternType` (`-E`/`-F`/`-G`/`-P`), compiled `GrepMatcher`s, boolean `Expr`, and formatting/color options (fixing TC-1640).
  3. In revision/tree modes (`src/command/grep.rs:3203-3450`), resolve each `0o160000` gitlink's target commit OID in the corresponding submodule object store (failing cleanly if the referenced commit is absent in an unpopulated submodule unless `--cached`/worktree) and prefix matches with `<rev>:<gitlink>/<entry>`.
  4. Ensure `SKIP_WORKTREE` entries (`entry.flags.skip_worktree`) in both superproject and submodule indexes are searched via their index blob hash under `--cached` (TC-1589) and fall back to index blobs when absent from the working tree during default worktree grep, matching Git's `grep_cache`.
  5. Update `tests/command/grep_test.rs`: replace existing GP-10 `LBR-UNSUPPORTED-001` populated-submodule refusal assertions with positive submodule recursion tests covering `--cached` (ignoring worktree edits, TC-1585), worktree edits without `--cached` (TC-1584), nested submodules, pattern-type propagation (`-E`/`-F`/`-G`/`-P`, TC-1640), `SKIP_WORKTREE` entries under `--recurse-submodules --cached` (TC-1589), and `--recurse-submodules --no-index` no-op behavior.
  6. Update `COMPATIBILITY.md` line 266 (`grep` row, in-place without adding/removing lines), `docs/commands/grep.md`, `docs/commands/zh-CN/grep.md`, `docs/development/commands/grep.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only grep`, then close GP-11 / GR-25 / GR-28 bookkeeping.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra grep --recurse-submodules <pattern>` searches populated submodule repositories (both `.libra` and `.git` gitlinks) in scope, prefixing matches with `<submodule-path>/<file>` (and `<rev>:<submodule-path>/<file>` for tree/rev searches) and no longer returning `LBR-UNSUPPORTED-001`.
  - [x] AC2: `libra grep --recurse-submodules --cached <pattern>` searches submodule index entries including entries with `SKIP_WORKTREE` set (reading blobs from the submodule object store) and ignores uncommitted worktree modifications inside the submodule (upstream `t7814` TC-1585 / TC-1589).
  - [x] AC3: `libra grep --recurse-submodules <pattern>` without `--cached` searches submodule working-tree modifications while respecting `--exclude-standard`/`.gitignore` inside the submodule (upstream `t7814` TC-1584).
  - [x] AC4: `libra grep --recurse-submodules` propagates pattern-type options (`-E`, `-F`, `-G`, `-P`), `-i`, `-w`, `-v`, `-c`, `-l`, `-L`, `-n`, `--column`, `-p`, `-W`, `--and`/`--or`/`--not`, `--color`, and pathspecs into nested submodules (upstream TC-1640 `grep --recurse-submodules should pass the pattern type along`).
  - [x] AC5: `libra grep --recurse-submodules --no-index` continues to ignore `--recurse-submodules` and exits 0/1 identically to Git; unpopulated gitlinks are silently skipped without error.
  - [x] AC6: Both SQLite and pure-Redb (`--no-default-features --features storage-redb,storage-queue`) pass all new and existing `grep_test` cases; `COMPATIBILITY.md` line 266 (`grep`), `docs/commands/{,zh-CN/}grep.md`, `docs/development/commands/grep.md`, and `../libra-backend` `grep.en.md` are synchronized without shifting `COMPATIBILITY.md` line numbers.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::grep_test::.*submodule|command::grep_test::.*skip_worktree/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::grep_test::.*submodule|command::grep_test::.*skip_worktree/)'`
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::grep_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_ledger_schema --test compat_help_flag_descriptions`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only grep`

### [GAW-02] Issue #536: Close remaining `reset` parity gaps: unmatched pathspec exit-0 (`TC-2605`), exit-128 alignment, `-N`/`-U`/`--recurse-submodules`, and `TC-0077` verification (#536)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：All 10 implementation cards in `issues/536.md` (`RS-01..RS-07`, `RS-09..RS-11`) and local dependency coding cards (`#660`, `#757`, `#555`, `#713`, `#557`, `#1015`) landed on `main@bf950be`, including `validate_core_bare_preflight` at `src/cli.rs:7288`. Still missing on `bf950be`: (1) `src/command/reset.rs:1544-1548` refuses unmatched pathspecs with `ResetError::PathspecNotMatched` (`LBR-CLI-003`, exit 129) per `ADR-RS-12`, breaking Comment #5 `TC-2605` (`t7107#9`); (2) `ResetError::explicit_exit_code` (`src/command/reset.rs:960-970`) omits `InvalidRevision`, `EmptyPathspec`, and `InvalidCoreBare`, returning exit 129 instead of Git's 128 (`DEFER-RS-06`); (3) `ResetArgs` (`src/command/reset.rs:69-155`) lacks `-N`/`--intent-to-add`, `--recurse-submodules`, and `-U`/`--inter-hunk-context` (`DEFER-RS-05`); (4) `RS-08` verification (including Comment #4 `TC-0077`) is still pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #5 (2026-11-03): `TC-2605` (`t7107-reset-pathspec-file.sh#9`) fails because `ADR-RS-12` intentionally refuses unmatched pathspecs with `LBR-CLI-003` (exit 129) instead of exiting 0 like Git.
  - `DEFER-RS-06`: Exit `129` vs Git `128` on invalid targets (`InvalidRevision`), empty pathspec `""` (`EmptyPathspec`), `--end-of-options --hard`, and invalid `core.bare` (`InvalidCoreBare`).
  - Body "4 additional single-case option rejections not enumerated" (`GAP-11` / `DEP-RS-06`) and `DEFER-RS-05`: unenumerated Git `reset` options (`-N`/`--intent-to-add`, `--recurse-submodules`, `-U`/`--inter-hunk-context`) and verification of `TC-2539`.
  - Comment #4 (2026-10-31) `TC-0077` (`t/t4150-am.sh#75` `am and .gitattributes` with `reset --hard main`) and `issues/536.md#RS-08` verification of the full Comment #5 18-TC roster (`TC-2535`, `TC-2543`, `TC-2544`, `TC-2548`, `TC-2549`, `TC-2553`, `TC-2566`, `TC-2567`, `TC-2570`, `TC-2598..TC-2606`).
- **目标文件与锚点**：
  - `src/command/reset.rs:69-163,750-798,952-1075,1512-1630`
  - `src/command/am.rs`
  - `src/command/cherry_pick.rs`
  - `src/cli.rs:2780-2850,7288`
  - `tests/command/reset_test.rs`
  - `COMPATIBILITY.md:249`
  - `docs/commands/reset.md`
  - `docs/commands/zh-CN/reset.md`
  - `docs/development/commands/reset.md`
- **实施步骤**：
  1. Repeal `ADR-RS-12` in `src/command/reset.rs:1540-1554`: remove the `unmatched_positive_specs` error return so pathspec resets with no matching index/target entries exit 0 as a no-op (matching Git `builtin/reset.c` and fixing `TC-2605` / `t7107#9`), while preserving `PathspecSet::from_workdir` containment (`PathspecOutsideWorkdir`) and syntax validation (`EmptyPathspec`, badly quoted lines).
  2. Update `ResetError::explicit_exit_code` (`src/command/reset.rs:960-970`) and `validate_core_bare_preflight` (`src/command/reset.rs:1045-1075`) to return `Some(128)` for `InvalidRevision`, `EmptyPathspec`, `InvalidCoreBare`, and `--end-of-options --hard` (emitting Git-aligned message/exit 128) while preserving existing `StableErrorCode` values (`DEFER-RS-06`).
  3. Extend `ResetArgs` (`src/command/reset.rs:69-155`) and `ResetArgs` literals in `src/command/am.rs`, `src/command/cherry_pick.rs`, and `src/utils/test.rs`: add `-N`/`--intent-to-add` (preserving newly removed index entries as stage-0 empty-blob `intent_to_add = true` entries during mixed reset, rejecting with `--soft`/`--hard`/`--merge`/`--keep` exit 128), `-U`/`--unified` & `--inter-hunk-context` (forwarded into `run_reset_patch`), and `--[no-]recurse-submodules` (`DEFER-RS-05`).
  4. Update existing `reset_test.rs` tests that asserted `PathspecNotMatched` exit 129 or `129` on invalid targets/bare config, and add focused E2E tests for `TC-2605` (`t7107#9` unmatched NUL pathspec), `TC-0077` (`t4150#75` `am` + `.gitattributes` + `reset --hard main`), `-N`/`--intent-to-add`, `-U`/`--inter-hunk-context`, `TC-2539` (`-o` rejection), and exit-128 checks across SQLite and pure-Redb.
  5. Update `COMPATIBILITY.md` line 249 (`reset` row in-place), `docs/commands/reset.md`, `docs/commands/zh-CN/reset.md`, `docs/development/commands/reset.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only reset`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra reset -- nosuch` and `libra reset --pathspec-from-file=list --pathspec-file-nul` (where list contains an unmatched path, upstream TC-2605 / `t7107-reset-pathspec-file.sh#9`) succeed with exit 0 and leave index/HEAD/worktree unchanged, while escaping pathspecs (`..`) and syntax errors remain refused.
  - [x] AC2: Invalid reset targets (`InvalidRevision`), empty pathspec `""` (`EmptyPathspec`), invalid `core.bare` (`InvalidCoreBare`), and `libra reset --end-of-options --hard` return exit code `128` matching Git (resolving `DEFER-RS-06`) while retaining structured `StableErrorCode` diagnostics.
  - [x] AC3: `libra reset -N` / `--intent-to-add` marks paths newly absent from the reset target as `intent_to_add` entries in the index (matching Git mixed reset `-N`), `-U<n>` / `--inter-hunk-context=<n>` is accepted and forwarded to interactive `-p` hunk display, and `--[no-]recurse-submodules` is accepted and honored or cleanly scoped per `GAW-04` (resolving `DEFER-RS-05` and Body GAP-11's 4 unenumerated single-case options, plus `TC-2539` `-o` rejection check).
  - [x] AC4: End-to-end integration tests verify Comment #4 `TC-0077` (`t/t4150-am.sh#75` `am and .gitattributes` with `reset --hard main`) and Comment #5's full 18-TC roster (`TC-2535`, `TC-2543`, `TC-2544`, `TC-2548`, `TC-2549`, `TC-2553`, `TC-2566`, `TC-2567`, `TC-2570`, `TC-2598..TC-2606`) on both SQLite and pure-Redb backends.
  - [x] AC5: `COMPATIBILITY.md` line 249 (`reset`, in-place), `docs/commands/{,zh-CN/}reset.md`, `docs/development/commands/reset.md`, `docs/error-codes.md` (if exit mapping documented), and `../libra-backend` `reset.en.md` are updated and pass compat guards.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::reset_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::reset_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_mail_am_basic --test compat_noninteractive_history_controls --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only reset`

### [GAW-03] Issue #545: Complete `archive` parity: non-`.` `--remote`/`upload-archive`/`--exec`, `:(attr:...)` bare-repo pathspec, global/custom `tar.*` filters, `mktree` (`TC-0142`), and `export-subst` (#545)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：All 13 coding cards in `issues/545.md` (`AR-01..AR-10`, `AR-18`, `AR-19`, `AR-21`) plus dependency cards `I673-01`, `I1056-01`, `I674-01`, `I1059-01` landed on `main@bf950be`, covering empty archives, tree-ish targets, `-0..-9`, `--add-virtual-file`, repeated `--prefix`, `-v` directories, ISO 8601 basic `--mtime`, `--list` extra-param rejection, `--end-of-options`, and `--remote=.`. Still missing on `bf950be`: (1) `src/command/archive.rs:2739-2764` refuses `--exec` and every non-`.` `--remote=<repo>` with `LBR-UNSUPPORTED-001` (`DEFER-AR-01`), and `upload-archive` service does not exist; (2) `crates/libra-core/src/utils/pathspec/mod.rs:661-674` rejects `:(attr:...)` magic with `UnsupportedMagic`, blocking bare-repo `TC-0146` (`DEFER-AR-15`); (3) `src/command/archive/config.rs:48-69, 202-221` reads only repo-local config (`DEFER-AR-14`) and never executes custom `tar.<name>.command` filters (`DEFER-AR-11`); (4) `mktree` (`src/command/mktree.rs`) does not exist, blocking Comment #18 `TC-0142` and `TC-0143` (`DEFER-AR-13`/`DEP-AR-03`); (5) `export-subst`/full pax (`DEFER-AR-02`) and `TC-0129` verification (`DEFER-AR-16`) remain open; `CLOSE-545-PRE` is blocked.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 2 & Comment #2 (`DEFER-AR-01`): `libra archive --remote=<repo>` only supports literal `--remote=.` and refuses all non-`.` targets (`origin`, `../other`, URLs), `upload-archive`, and `--exec` with `LBR-UNSUPPORTED-001` (`src/command/archive.rs:2739-2764`).
  - Body Summary 25-TC archive roster (`DEFER-AR-15`): `TC-0146` (bare repo `--git-dir` + `:(attr:...)` pathspec) is unimplemented in `crates/libra-core/src/utils/pathspec/mod.rs` and blocks `CLOSE-545-PRE`.
  - Comments #16–#17 (`TC-0151` / `TC-0152`, `DEFER-AR-14` & `DEFER-AR-11`): `archive --list` only reads repo-local `tar.<name>` filters (omitting global/system config) and custom `tar.<name>.command` filter execution is unimplemented.
  - Comment #18 (`TC-0142` `t/t5004-archive-corner-cases.sh#11`, plus `TC-0143`, `DEFER-AR-13`/`DEP-AR-03`/`DEFER-I1052-05`): `mktree` (`#1052`) is unimplemented, blocking end-to-end `write-tree --prefix` + `mktree` + `archive -o many.zip $tree`.
  - `DEFER-AR-02` (`export-subst`, full pax headers), `DEFER-AR-16` (`TC-0129` `repack -Ad` archive verification), and pending closeout cards `CLOSE-545-PRE`, `REL-545`, `CLOSE-545-POST`.
- **目标文件与锚点**：
  - `src/command/archive.rs:1178-1187,2732-3015`
  - `src/command/archive/config.rs:48-221`
  - `src/command/mktree.rs`
  - `src/command/upload_archive.rs`
  - `src/git_protocol.rs:25-65`
  - `src/cli.rs`
  - `crates/libra-core/src/utils/pathspec/mod.rs:163-190,624-680`
  - `crates/libra-core/src/utils/tree_attributes.rs`
  - `tests/command/archive_test.rs`
  - `tests/command/mktree_test.rs`
  - `COMPATIBILITY.md:295`
  - `docs/commands/archive.md`
  - `docs/commands/zh-CN/archive.md`
  - `docs/development/commands/archive.md`
  - `docs/commands/mktree.md`
- **实施步骤**：
  1. Implement `libra upload-archive` (`src/command/upload_archive.rs` + `ServiceType::UploadArchive` in `src/git_protocol.rs`) and replace the non-`.`/`--exec` refusal in `src/command/archive.rs:2732-2779` (`validate_remote_options`): resolve named remotes from config, serve local path remotes (`.libra` or `.git`) directly or via pkt-line `upload-archive` protocol, support SSH/`--exec` remote `git-upload-archive` invocation using `src/internal/protocol/ssh_client.rs`, and preserve `--remote` `--list` and `--add-file`/`--add-virtual-file` conflict guards (`DEFER-AR-01`).
  2. Extend `crates/libra-core/src/utils/pathspec/mod.rs:163, 655-679` with `:(attr:SPEC...)` magic parsing (matching Git's `attr_match` rules: set, `-unset`, `=value`, `!unspecified`, comma/space separation, escaping) and add an attribute-aware `matches_path_with_attrs` method; wire `src/command/archive.rs:1178-1186, 2962-2973` so bare repos (`--git-dir`) evaluate `:(attr:...)` against tree `.gitattributes`/`.libra_attributes` without requiring a worktree (`TC-0146`, `DEFER-AR-15`).
  3. Upgrade `src/command/archive/config.rs:48-221` to read cascaded system → global → repository-local → `-c` `tar.<name>.{command,remote}` entries read-only across SQLite and Redb (`DEFER-AR-14`), and add custom `tar.<name>.command` execution in `src/command/archive.rs` (piping generated tar bytes into `/bin/sh -c <cmd>` with compression-level env/arg substitution per Git `archive-tar.c`, refusing non-remote-enabled filters under `--remote`, closing `DEFER-AR-11`).
  4. Implement `libra mktree` in `src/command/mktree.rs` and register `Commands::Mktree` in `src/cli.rs` (with `MKTREE_EXAMPLES`, root Command Groups row, `docs/commands/{,zh-CN/}mktree.md`, and `COMPATIBILITY.md` update): parse `ls-tree` lines (`<mode> <type> <oid>\t<path>`, `-z` NUL mode, C-unquoting, `--missing`, `--batch`), validate modes/object existence against SQLite/Redb object store (SHA-1 & SHA-256), sort entries using Git's tree-entry comparator (directories sorted as `<name>/`), write the tree object, and print its OID.
  5. Implement `export-subst` `$Format:...$` expansion (reusing `src/command/log.rs` pretty-format placeholders on commit-origin archives when `export-subst` attribute is set on a blob) and pax extended headers (`typeflag='x'`/`'g'`) for long paths/linkpaths and commit-ID `pax_global_header` (`DEFER-AR-02`).
  6. Add deterministic E2E tests in `tests/command/archive_test.rs` and `tests/command/mktree_test.rs` covering non-`.` `--remote=<local-path|named-remote>` & `--exec`, `TC-0146` (`--git-dir` bare repo + `:(attr:...)`), global/system `tar.<name>` filter listing + custom filter execution (`TC-0151`/`TC-0152`), `TC-0142` (`write-tree --prefix` + `mktree` + `archive -o many.zip $tree`) & `TC-0143`, `TC-0129` (`repack -Ad` + `archive`), and `export-subst`; update `COMPATIBILITY.md` line 295 (in-place) + `docs/commands/archive.md` + `zh-CN` + dev docs + `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra archive --remote=<repo>` supports local filesystem paths, named remotes (`origin`), and SSH/Git/local `upload-archive` endpoints plus `--exec=<cmd>` (removing the non-`.` `LBR-UNSUPPORTED-001` refusal in `src/command/archive.rs:2739-2764` and closing `DEFER-AR-01`), including `--remote=<repo> --list` remote-filter projection.
  - [x] AC2: `crates/libra-core/src/utils/pathspec/mod.rs` parses and evaluates `:(attr:...)` magic (set, unset `-attr`, value `attr=val`, unspecified `!attr`) against tree/worktree attribute sources, and `libra --git-dir=<bare> archive ... -- ':(attr:...)'` succeeds without a worktree (closing `TC-0146` / `DEFER-AR-15`).
  - [x] AC3: `libra archive --list` and `--remote=. --list` cascade system → global → repository-local → `-c` `tar.<name>.command`/`tar.<name>.remote` config entries read-only across SQLite and Redb (`DEFER-AR-14`), and `libra archive --format=<custom>` executes configured `tar.<name>.command` filters piping the tar stream safely (`DEFER-AR-11`, Comments #16–#17 `TC-0151`/`TC-0152`).
  - [x] AC4: `libra mktree` (`src/command/mktree.rs`, registered in `src/cli.rs`) reads `ls-tree` format from stdin (supporting `-z`, `--missing`, `--batch`), writes valid sorted tree objects in SHA-1/SHA-256 on SQLite & Redb, and unblocks end-to-end `TC-0142` (Comment #18, `write-tree --prefix` + `mktree` + `archive -o many.zip $tree`) and `TC-0143` (`DEFER-AR-13`/`DEP-AR-03`/`DEFER-I1052-05`).
  - [x] AC5: `export-subst` attribute substitution (`$Format:...$`) and standard pax extended headers (`path`/`linkpath`/`mtime`) work in `archive` (`DEFER-AR-02`), and `TC-0129` (`repack -Ad` followed by `archive`) is verified end-to-end (`DEFER-AR-16`), closing the full 25-TC `CLOSE-545-PRE` roster.
  - [x] AC6: Both SQLite and pure-Redb pass `archive_test`, `mktree_test`, `compat_pathspec_magic`, `compat_help_examples_banner`, `compat_matrix_alignment`, `compat_command_docs_examples_section`, and `compat_ledger_schema`; `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}{archive,mktree}.md`, and `../libra-backend` docs are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::archive_test::|command::mktree_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::archive_test::|command::mktree_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_pathspec_magic --test compat_help_examples_banner --test compat_matrix_alignment --test compat_command_docs_examples_section --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only archive mktree index`

### [GAW-04] Issue #552: Implement Git-compatible `libra submodule` command family, `.gitmodules`, shallow submodules, and `clone --recurse-submodules` (#552)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Only `issues/552.md` cards `SM-01` and `SM-05` landed on `main@bf950be`, adding a D1 `LBR-UNSUPPORTED-001` top-level refusal in `src/cli.rs:5552-5560` (`DECLINED_TOP_LEVEL_COMMANDS`). There is NO `src/command/submodule.rs`, NO `.gitmodules` parser/writer, NO `Commands::Submodule` variant, NO `clone --recurse-submodules` / `--shallow-submodules`, and NO `tests/command/submodule_test.rs`; `DEFER-SM-01..04` deferred all submodule behavior and `SM-06`, `SM-07`, `SM-02`, `SM-08`, `SM-10`, `CLOSE-552` remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 1 & Comment #1 (2026-09-23): 14 upstream `git submodule` tests fail including `get unshallow recommended shallow submodule` (`TC-0660`), `grep --recurse-submodules with --cached ignores worktree modifications` (`TC-1585`), and `grep --recurse-submodules without --cached considers worktree modifications` (`TC-1584`) — `SM-01`/`SM-05` only added `LBR-UNSUPPORTED-001` refusal.
  - `DEFER-SM-01` (`submodule add/status/init/update/deinit/absorbgitdirs/foreach/sync/set-url/set-branch/summary`, `.gitmodules` parsing, gitlink checkout, shallow submodules, `--recommend-shallow`), `DEFER-SM-02` (`clone --recurse-submodules`), `DEFER-SM-03` (handed off to `GAW-01` for grep content search), `DEFER-SM-04` (visible `Commands` variant & EXAMPLES guards).
  - Pending historical cards in `issues/552.md`: `SM-06`, `SM-07`, `SM-02`, `SM-08`, `SM-10`, `CLOSE-552`.
- **目标文件与锚点**：
  - `src/command/submodule.rs`
  - `src/internal/gitmodules.rs`
  - `src/command/clone.rs`
  - `src/command/mod.rs`
  - `src/cli.rs:5552-5560`
  - `tests/command/submodule_test.rs`
  - `tests/command/mod.rs`
  - `COMPATIBILITY.md:415`
  - `docs/commands/submodule.md`
  - `docs/commands/zh-CN/submodule.md`
  - `docs/development/commands/submodule.md`
- **实施步骤**：
  1. Create `crates/libra-core/src/internal/gitmodules.rs` (or `src/internal/gitmodules.rs`) implementing Git-compatible `.gitmodules` INI parsing/serialization (`submodule.<name>.{path,url,branch,shallow,update,ignore}`), safe path validation (rejecting `..`, absolute paths, `.git`/`.libra`, symlink traversal), and config synchronization into repo-local SQLite/Redb config.
  2. Implement `src/command/submodule.rs` with `SUBMODULE_EXAMPLES` and clap `SubmoduleArgs`/`SubmoduleSubcommand`: `status` (default when no subcommand given, showing `-`/`+`/`U`/` ` prefix + commit SHA + path + describe), `add` (clone + `.gitmodules` update + stage `0o160000` gitlink), `init` (copy `.gitmodules` URL/active state into repo config), `update` (`--init`, `--recursive`, `--depth`, `--[no-]recommend-shallow`, `--checkout`/`--merge`/`--rebase`, `--force`, unshallowing when `--no-recommend-shallow` is specified on a shallow-recommended submodule), `deinit`, `foreach` (`--recursive`, exporting `$name`, `$sm_path`, `$displaypath`, `$sha1`, `$toplevel`), `sync`, `set-url`, `set-branch`, `summary`, and `absorbgitdirs`.
  3. Remove `"submodule"` from `DECLINED_TOP_LEVEL_COMMANDS` (`src/cli.rs:5552-5560`), register `Commands::Submodule(command::submodule::SubmoduleArgs)` in `src/cli.rs` (adding `submodule` to root `after_help` Command Groups and operation-class dispatch), and wire `--recurse-submodules` / `--shallow-submodules` in `src/command/clone.rs` (`DEFER-SM-02`).
  4. Preserve existing `0o160000` gitlink safety in `status`, `diff`, `checkout`, `reset`, and `write-tree`, and ensure `gitlink` commit checks work seamlessly on both SQLite and pure-Redb storage backends.
  5. Create `tests/command/submodule_test.rs` (registered in `tests/command/mod.rs`) covering all subcommands, `.gitmodules` roundtrip, `clone --recurse-submodules` + `--shallow-submodules`, `t5614#8` (`TC-0660` unshallow recommended shallow submodule), `submodule foreach`, and security/traversal rejection; update existing D1 refusal tests in `src/cli.rs` / `tests/compat/` that asserted `LBR-UNSUPPORTED-001` for `submodule`.
  6. Update `COMPATIBILITY.md` line 415 (`submodule` row in-place), `docs/commands/submodule.md`, `docs/commands/zh-CN/submodule.md`, `docs/development/commands/submodule.md`, `docs/development/commands/_compatibility.md`, and sync `../libra-backend` (`sync-libra-command-docs.py --only submodule clone index`) to satisfy `SM-06` and close `#552`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra submodule` is a registered `Commands::Submodule` subcommand (removing the D1 `LBR-UNSUPPORTED-001` refusal in `src/cli.rs:5552-5560`) supporting `.gitmodules` parsing/writing and core Git subcommands: `add`, `status`, `init`, `update` (`--init`, `--recursive`, `--remote`, `--depth`, `--[no-]recommend-shallow`, `--force`, `--checkout`/`--merge`/`--rebase`), `deinit`, `foreach` (`--recursive`), `sync`, `set-url`, `set-branch`, `summary`, and `absorbgitdirs`.
  - [x] AC2: `libra submodule add <url> [<path>]` clones the submodule, writes `.gitmodules`, stages both `.gitmodules` and the `0o160000` gitlink entry in the parent index, and supports both SQLite and pure-Redb parent/submodule stores.
  - [x] AC3: Shallow submodule recommendation and unshallowing work end-to-end: `submodule.<name>.shallow` / `--[no-]recommend-shallow` and `libra clone --recurse-submodules` / `--shallow-submodules` pass upstream `t5614-clone-submodules-shallow.sh#8` (`TC-0660`, Comment #1 `get unshallow recommended shallow submodule`).
  - [x] AC4: `libra submodule foreach` and populated gitlink checkouts work end-to-end so upstream `t7814-grep-recurse-submodules.sh#24/#25` (`TC-1584`/`TC-1585`) setup steps succeed (paired with `GAW-01` for the `grep --recurse-submodules` assertions).
  - [x] AC5: All three `--help` / EXAMPLES compat guards (`compat_help_examples_banner`, `cli::tests::root_after_help_lists_every_visible_command`, `compat_command_docs_examples_section`) plus `compat_matrix_alignment` and `compat_ledger_schema` pass; `COMPATIBILITY.md` line 415 (`submodule` row updated in-place from `unsupported` to `partial`), `docs/commands/{,zh-CN/}submodule.md`, `docs/development/commands/submodule.md`, and `../libra-backend` (`SM-06` sync) are updated, closing `SM-02`/`SM-06`/`SM-07`/`SM-08`/`SM-10`/`CLOSE-552`.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::submodule_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::submodule_test::/)'`
  - `cargo nextest run --no-tests=fail --lib -E 'test(=cli::tests::root_after_help_lists_every_visible_command)'`
  - `cargo nextest run --no-tests=fail --test compat_help_examples_banner --test compat_command_docs_examples_section --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only submodule clone index`

### [GAW-05] Issue #670: Verify full `t4151` unborn-reset/am sequences (`TC-0081/0084/0085/0098/0111`) and fix `rev-list --objects` non-commit parent diagnostic (`TC-3498`) (#670)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `rev-list`/`log` non-commit parent `"not a commit"` diagnostic `TC-3498` / `t6102#8` + full `t4151#12/#17/#18/#19/#20` E2E verification on SQLite + pure-Redb) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GAW-03`, `GAW-13`
- **基线现状（`bf950be`）**：`issues/670.md#I670-01` (Wave G3) already implemented `reset` and `reset --hard` on unborn HEAD (`src/command/reset.rs:1059, 1190-1215, 1465`, verified by `tests/command/reset_test.rs:6311-6800`), and later waves landed `#671` (orphan checkout), `#529` (format-patch filenames), `#555` (`diff-tree`), and `#547` (`am` sequencer). Still missing on `bf950be`: (1) Body AC4 (`TC-0081` / `t4151#12`) and Comments #1–#4 (`TC-0084`, `TC-0085`, `TC-0098`, `TC-0111` / `t4151#17..20`) have no end-to-end verification tests (`DEFER-I670-03/04/06`); (2) Comment #5 `TC-3498` (`t6102-rev-list-unexpected-objects.sh#9`) remains blocked (`DEFER-I670-05` / `DEFER-RL-02`) on `mktree` (delivered by `GAW-03`) and explicit `"not a commit"` diagnostics when walking a non-commit parent in `src/command/rev_list.rs` / `src/command/log.rs`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC4 (`DEFER-I670-06`): Full upstream `t/t4151-am-abort.sh#12` (`TC-0081`) sequence was deferred without a recorded passing run.
  - Comments #1–#4 (2026-10-31, `DEFER-I670-03`/`DEFER-I670-04`): `TC-0084` (`t4151#19`), `TC-0085` (`t4151#20`), `TC-0098` (`t4151#17`), and `TC-0111` (`t4151#18`) remain unverified end-to-end.
  - Comment #5 (2026-11-03, `DEFER-I670-05` -> `issues/538.md#DEFER-RL-02` & `issues/1052.md#DEFER-I1052-05`): `TC-3498` (`t6102-rev-list-unexpected-objects.sh#9`) fails on `rev-list --objects` because `#8` setup requires `mktree` and `rev-list`/`log` must report `"not a commit"` on unexpected non-commit parent objects.
- **目标文件与锚点**：
  - `src/command/rev_list.rs:1645-1675,1840-1865`
  - `src/command/log.rs:1470-1490,2065-2085,2570-2585`
  - `src/command/am.rs`
  - `src/command/reset.rs:1190-1215,1465-1505`
  - `tests/command/reset_test.rs:6311-6800`
  - `tests/command/rev_list_test.rs`
- **实施步骤**：
  1. Inspect and fix parent-object type checking in `src/command/rev_list.rs` (around lines 1645-1670, 1841-1856, and object-walk commit loader) and `src/command/log.rs` (lines 1471-1485, 2066-2085, 2573-2580): when a commit's parent OID resolves to a non-commit object (blob, tree, or tag-not-commit), return a fatal error with exit code 128 whose message includes `object <oid> is a <type>, not a commit` (matching Git's `parse_commit_buffer` / `t6102#9` `"not a commit"` expectation) rather than a generic load error or unborn-HEAD cascade.
  2. Check `src/command/commit_tree.rs` to verify it accepts a non-commit parent OID when constructing the synthetic broken commit in `t6102#8` (or inspect how `t6102#8` constructs `$broken_commit` via `hash-object -t commit --literally` / `commit-tree`), ensuring `$broken_commit` can be created identically to upstream `t6102#8`.
  3. Add deterministic E2E integration tests in `tests/command/reset_test.rs` (and `tests/command/rev_list_test.rs`) faithfully executing: (a) `t4151#12` (`TC-0081`: orphan checkout + `reset` + `am -3` conflict on unborn branch); (b) `t4151#17` (`TC-0098`: `am --skip` preserves index stat info) and `t4151#18` (`TC-0111`: `am --abort` preserves index stat info); (c) `t4151#19` (`TC-0084`: `am --abort` returns non-zero when `file-2/` blocks restore) and `t4151#20` (`TC-0085`: `am --abort` cleans `new-file` while leaving `file-2` modified); and (d) `t6102#8-#9` (`TC-3498`: `rev-list --objects $broken_commit` emits `"not a commit"`).
  4. If executing the full `t4151#12/#17/#18/#19/#20` sequences exposes any residual bug in `src/command/am.rs` (such as stat-info mtime clobbering during `am --skip`/`am --abort` or dirty-state cleanup), fix it in `src/command/am.rs` while maintaining SQLite + Redb parity.
  5. Update `COMPATIBILITY.md` (`rev-list`/`reset` rows if behavior changed, in-place) and `docs/commands/rev-list.md` / `docs/commands/zh-CN/rev-list.md` if needed, then verify both backends pass.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Upstream `t/t4151-am-abort.sh#12` (`TC-0081`: `checkout -f --orphan`, `reset`, `am -3` stops on conflict on unborn branch) passes end-to-end as a deterministic integration test (closing Body AC4 / `DEFER-I670-06`).
  - [x] AC2: Upstream `t/t4151-am-abort.sh#17/#18/#19/#20` (`TC-0098`, `TC-0111`, `TC-0084`, `TC-0085` — Comments #1–#4, `DEFER-I670-03`/`DEFER-I670-04`) pass end-to-end, verifying clean orphan reset, `am --skip`/`am --abort` preserving index stat info (`chmtime =0` + `update-index --refresh` + `diff-files --exit-code --quiet`), `am --abort` failing cleanly while keeping `file-2/`, and `am --abort` reverting `new-file` while leaving `file-2` modified.
  - [x] AC3: Upstream `t6102-rev-list-unexpected-objects.sh#8` & `#9` (`TC-3498` — Comment #5, `DEFER-I670-05`/`DEFER-RL-02`): creating a commit with a non-commit parent (via `mktree`/`hash-object`/`commit-tree`) succeeds, and `libra rev-list --objects $broken_commit` (and `libra log`) fails with exit 128 and stderr containing `"not a commit"` instead of misreporting unborn `HEAD`.
  - [x] AC4: All new and existing tests in `reset_test`, `am_test`, `rev_list_test`, and `log_test` pass on both SQLite and pure-Redb backends without regressions to `I670-01`'s unborn-HEAD reset contract.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::reset_test::.*unborn|command::reset_test::.*t4151|command::rev_list_test::.*t6102|command::rev_list_test::.*non_commit/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::reset_test::.*unborn|command::reset_test::.*t4151|command::rev_list_test::.*t6102|command::rev_list_test::.*non_commit/)'`
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::am_test::/)'`

### [GAW-06] Issue #735: Implement `GIT_TRACE2_PERF` and prune `-e`-excluded directories in `libra clean` (`TC-0558` / `t7300#54`) (#735)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GAW-07`
- **基线现状（`bf950be`）**：`WC-04`, `WC-04b`, and `WC-04a` landed on `main@bf950be`, fixing repeated `-f` (`-f -f -d`) and double-force nested repo removal for Body `TC-0552`. Still missing on `bf950be`: (1) `src/command/clean.rs:245-315` walks the entire working tree unfiltered (`util::list_workdir_files_unfiltered()`, `find_untracked_dirs()`, and `nested_repository_roots()` even when `args.force >= 2`) BEFORE filtering `-e` patterns at lines 298-306, so `clean -ffdxn -e untracked` still descends into `untracked/`; (2) `src/utils/trace2.rs` only implements `GIT_TRACE2_EVENT`, with `GIT_TRACE2_PERF` completely absent (`DEFER-WC-02`), blocking Comment #1 `TC-0558` (`t7300#54` `directories-visited:1`); (3) `WC-04R` release-publish card remains pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-01): `TC-0558` (`t/t7300-clean.sh#54`: `GIT_TRACE2_PERF=... git clean -ffdxn -e untracked`) must avoid traversing into the excluded `untracked/` directory and emit `directories-visited:1` in the trace output; `src/command/clean.rs` currently walks all subdirectories unfiltered before applying `-e`.
  - `DEFER-WC-02`: `GIT_TRACE2_PERF` tracing subsystem is absent from `src/utils/trace2.rs`.
  - `WC-04R`: release-publish closeout card remains pending.
- **目标文件与锚点**：
  - `src/utils/trace2.rs:1-180`
  - `src/cli.rs`
  - `src/command/clean.rs:234-325,404-540`
  - `tests/command/clean_test.rs`
  - `CLAUDE.md:277`
  - `COMPATIBILITY.md:224`
  - `docs/commands/clean.md`
  - `docs/commands/zh-CN/clean.md`
  - `docs/development/commands/clean.md`
- **实施步骤**：
  1. Extend `src/utils/trace2.rs` (and `src/cli.rs` lifecycle session bootstrap) to support `GIT_TRACE2_PERF` alongside `GIT_TRACE2_EVENT`: add `GIT_TRACE2_PERF_ENV = "GIT_TRACE2_PERF"`, safe non-blocking regular-file opening (`open_trace2_file`), pipe-delimited Git perf formatter (`<time> | <file>:<line> | <event> | ...`), lifecycle events (`version`, `start`, `cmd_name`, `exit`), and a `record_perf_data(category, key, value)` / `data_intmax` helper that emits `data` records formatted as `.. <key>:<value>` (including `read_directory` / `directories-visited:<N>`).
  2. Refactor directory scanning in `src/command/clean.rs:243-321, 404-540` into a single pruning tree walk (`scan_clean_candidates`) that counts visited directories (`directories_visited: u64`, starting at 1 for the root), skips `.git`/`.libra`, prunes any directory excluded by `-e <pattern>` (when `!args.only_ignored` and the directory contains no tracked files) or ignored under `IgnorePolicy::Respect` BEFORE calling `fs::read_dir` on it, integrates nested-repo detection into the walk (skipping nested-repo protection altogether when `args.force >= 2`), and emits `trace2::record_perf_data("read_directory", "directories-visited", directories_visited)`.
  3. Preserve `GAW-07`'s `-X -e <pattern>` behavior inside the unified pruning walk (under `-X`, `-e` adds to ignore rules rather than pruning away candidates, whereas `-x -e` / default `-e` prunes excluded untracked directories without descending into them) and preserve `libra layer` overlay protection under every mode.
  4. Add unit tests in `src/utils/trace2.rs` for `GIT_TRACE2_PERF` formatting/zero-IO/unwritable-target safety and integration tests in `tests/command/clean_test.rs` replicating upstream `t7300#54` (`TC-0558`: `GIT_TRACE2_PERF=<file> libra clean -ffdxn -e untracked` verifies `untracked/` is not traversed and `trace.output` contains `directories-visited:1`, plus a control case with an un-excluded dir verifying `directories-visited:2`) and `TC-0552` (`clean -f -f -d`) on SQLite & pure-Redb.
  5. Update `CLAUDE.md` (document `GIT_TRACE2_PERF`), `COMPATIBILITY.md` line 224 (`clean` row in-place), `docs/commands/{,zh-CN/}clean.md`, `docs/development/commands/clean.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only clean`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `src/utils/trace2.rs` supports `GIT_TRACE2_PERF` (in addition to `GIT_TRACE2_EVENT`): when set to an absolute regular-file path (or valid target), emits Git-compatible pipe-delimited `perf` lines including `version`, `start`, `cmd_name`, `data` (`read_directory` / `directories-visited`), and `exit`, with zero I/O when unset/`0`/`false` and silent disable on unwritable/FIFO targets.
  - [x] AC2: `libra clean` prunes directories excluded by `-e <pattern>` (and `.gitignore` under `IgnorePolicy::Respect`) BEFORE descending into them — skipping both `list_workdir_files_unfiltered()`, `find_untracked_dirs()`, and `nested_repository_roots()` (also skipping `nested_repository_roots` completely when `args.force >= 2`).
  - [x] AC3: Running `GIT_TRACE2_PERF=<file> libra clean -ffdxn -e untracked` in a repo containing an excluded `untracked/` directory with subdirectories succeeds (exit 0), does not descend into `untracked/`, and writes a `GIT_TRACE2_PERF` record containing `directories-visited:1` (matching upstream `t/t7300-clean.sh#54` / `TC-0558`, Comment #1).
  - [x] AC4: `libra clean -f -f -d` (Body `TC-0552` / `t7300#41`) continues removing nested worktrees `foo`/`baz` and `bar`, and `-X -e` semantics from `GAW-07` remain intact across SQLite and pure-Redb.
  - [x] AC5: `CLAUDE.md` (env-var table for `GIT_TRACE2_PERF`), `COMPATIBILITY.md` line 224 (`clean` row in-place), `docs/commands/{,zh-CN/}clean.md`, `docs/development/commands/clean.md`, and `../libra-backend` `clean.en.md` are updated; `WC-04R` closeout is complete.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --lib -E 'test(/utils::trace2::/)'`
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::clean_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::clean_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only clean`

### [GAW-07] Issue #736: Fix `libra clean -X -e <pattern>` to add `-e` to ignore rules instead of subtracting matches (`TC-0557` / `t7300#22`) (#736)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`WC-05` (`clean.requireForce` config at `src/command/clean.rs:195-213`) and `WC-05a` (`-e` directory-prefix matching for `-x`/default) landed on `main@bf950be`, covering Body `TC-0556` and Comments #2–#5 (`TC-0559..TC-0562`). Still broken on `bf950be`: in `src/command/clean.rs:235-306, 510-520`, `IgnorePolicy::OnlyIgnored` (`-X`) only consults `.gitignore` (ignoring `-e` patterns), and lines 298-306 unconditionally subtract `-e` matches (`untracked.retain(|path| !matches_exclude_pattern(...))`), leaving `src/part3.c` untouched under `libra clean -d -X -e src` — the exact opposite of Git's `-X -e` contract required by Comment #1 (`TC-0557` / `t7300#22`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-01, `TC-0557` / `t/t7300-clean.sh#22` Acceptance 2–4): `libra clean -d -X -e src` fails to remove `src/part3.c` (`test_path_is_missing src/part3.c`) because `src/command/clean.rs:235-306` ignores `-e` under `IgnorePolicy::OnlyIgnored` and unconditionally subtracts `-e` matches from `untracked`. Neither `WC-05` nor `WC-05a` covered `-X -e` semantics.
- **目标文件与锚点**：
  - `src/command/clean.rs:234-307,435-573`
  - `tests/command/clean_test.rs`
  - `COMPATIBILITY.md:224`
  - `docs/commands/clean.md`
  - `docs/commands/zh-CN/clean.md`
  - `docs/development/commands/clean.md`
- **实施步骤**：
  1. Update `src/command/clean.rs:235-307` and `find_untracked_dirs` (`src/command/clean.rs:435-540`): treat `args.exclude` (`-e <pattern>`) as Git's `EXC_CMDL` additional ignore patterns rather than a post-hoc subtraction list. Specifically: under `IgnorePolicy::OnlyIgnored` (`-X`), include an untracked file or directory if it is ignored by standard ignore rules OR matched by `args.exclude` (respecting `!` negation order so a later `-e '!foo'` un-ignores); under `IgnorePolicy::Respect` (default) or `IgnorePolicy::IncludeIgnored` (`-x`), exclude paths matching `args.exclude` (matching Git's `builtin/clean.c`).
  2. Verify directory-level `-d -X -e <dir>` behavior when `<dir>` is a tracked directory (like `src/` containing tracked `src/part1.c` and untracked `src/part3.c`): `src/` itself has tracked content so `src/` is not queued as an untracked directory, while untracked `src/part3.c` matches `-e src` and IS removed; when `<dir>` is completely untracked and matches `-e <dir>`, `-d -X -e <dir>` removes `<dir>/` (unless protected by a `libra layer` overlay or single-force nested repo).
  3. Add deterministic integration tests in `tests/command/clean_test.rs` faithfully covering `TC-0557` (`t/t7300-clean.sh#22`: `clean.requireForce=no`, tracked `src/part1.c`, untracked `src/part3.c`, `libra clean -d -X -e src` removes `src/part3.c` while keeping `src/part1.c` and non-ignored untracked files outside `src/`), plus regression checks for `TC-0556` (`-d -x -e src`), `TC-0559..0562`, and layer-overlay protection under `-X -e`.
  4. Update `COMPATIBILITY.md` line 224 (`clean` row in-place), `docs/commands/clean.md`, `docs/commands/zh-CN/clean.md`, `docs/development/commands/clean.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only clean`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: With `clean.requireForce=no`, `libra clean -d -X -e src` succeeds without `-f`/`-n` and REMOVES untracked files inside the tracked `src/` directory (e.g., `src/part3.c`) because `-e src` adds `src` to the ignore rules (`EXC_CMDL`) under `-X` (`IgnorePolicy::OnlyIgnored`), while preserving tracked files (`src/part1.c`) and non-ignored untracked files outside `src/` (upstream `t/t7300-clean.sh#22` / `TC-0557`, Comment #1).
  - [x] AC2: `libra clean -d -x -e src` (`TC-0556` / `t7300#19`) and default `libra clean -d -e src` continue to KEEP `src/` and `src/part3.c` (preserving `WC-05`/`WC-05a` semantics).
  - [x] AC3: Negated `-e` patterns (e.g. `-e '!keep.o'`) and multiple `-e` flags follow Git's last-matching ignore-rule precedence under both `-X` and `-x`/default, and `libra layer` materialized overlay files remain protected under `-X -e`.
  - [x] AC4: All 6 tracked `t7300` scenarios (Body `TC-0556` `#19` and Comments #1–#5 `TC-0557` `#22`, `TC-0559` `#17`, `TC-0560` `#18`, `TC-0561` `#20`, `TC-0562` `#21`) pass as deterministic tests on both SQLite and pure-Redb backends.
  - [x] AC5: `COMPATIBILITY.md` line 224 (`clean` row in-place), `docs/commands/{,zh-CN/}clean.md`, `docs/development/commands/clean.md`, and `../libra-backend` `clean.en.md` document `-X -e` semantics and pass compat/sync guards.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::clean_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::clean_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only clean`

### [GAW-08] Issue #755: Verify `TC-0733` (`t6421#1`) via `GIT_TRACE2_PERF` and implement C-style octal-escaped quoted paths in `apply` for `TC-3106` (`t4120#9`) (#755)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `trace2::start_promisor_fetch` (`GIT_TRACE2_PERF` + `GIT_TRACE2_EVENT`), minimal partial-clone merge prefetch `TC-0733` / `t6421#1` closing `DEFER-WC-02`, and full Git C-style octal/backslash quoted-path unescaping in `apply` closing `DEFER-AP-01` / `TC-3106` / `t4120#9`; SQLite + pure-Redb green; **closes `GAW` 15/15 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GAW-06`
- **基线现状（`bf950be`）**：`WC-06` landed on `main@bf950be`, fixing `libra mv dir folder` directory renaming and index updates (Body AC1–AC2). Still missing on `bf950be`: (1) `WC-06a` declared Capability No-Go on Body AC3 (`TC-0733` / `t6421-merge-partial-clone.sh#1`) because `GIT_TRACE2_PERF` was absent (`DEFER-WC-02`), so `tc0733_merge_partial_clone_full` was never written and `COMPATIBILITY.md:221` explicitly marks `#755` AC3 blocked; (2) Comment #1 (`TC-3106` / `t4120-apply-popt.sh#9`: `mv sub süb` -> `diff >patch.escaped` -> `apply --stat -p3 patch.escaped`) is unverified and fails at `apply` because `src/command/apply.rs:6097-6101, 6133-6137` explicitly rejects C-style backslash/octal-escaped quoted paths (`DEFER-AP-01`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #3 (`DEFER-WC-02` / `WC-06a` Capability No-Go): Full upstream `t/t6421-merge-partial-clone.sh#1` (`TC-0733`) setup and merge assertions were blocked on `GIT_TRACE2_PERF` and `tc0733_merge_partial_clone_full` was never written or run.
  - Comment #1 (2026-11-03, `TC-3106` / `t4120-apply-popt.sh#9`): End-to-end `git mv sub süb` -> `git diff >patch.escaped` -> `git apply --stat -p3 patch.escaped` fails on C-style octal-escaped quoted paths (`DEFER-AP-01` in `issues/546.md` / `src/command/apply.rs:6097-6101, 6133-6137`).
- **目标文件与锚点**：
  - `src/command/mv.rs`
  - `src/command/apply.rs:6070-6280`
  - `src/command/merge.rs`
  - `src/utils/trace2.rs`
  - `tests/command/mv_test.rs`
  - `tests/command/apply_test.rs`
  - `COMPATIBILITY.md:221`
  - `docs/commands/mv.md`
  - `docs/commands/zh-CN/mv.md`
  - `docs/commands/apply.md`
  - `docs/commands/zh-CN/apply.md`
- **实施步骤**：
  1. Using `GIT_TRACE2_PERF` delivered by `GAW-06`, wire `trace2` perf events (`fetch`/`promisor` lazy object download counts) into `src/command/merge.rs` / promisor lazy-fetch path so `t/t6421-merge-partial-clone.sh#1` (`TC-0733`) can assert exact minimal blob fetches during rename-merge.
  2. Write `command::mv_test::tc0733_merge_partial_clone_full` in `tests/command/mv_test.rs` reproducing the full `t6421#1` workflow (`libra mv dir folder`, partial clone with `--filter=blob:none`, merge with `GIT_TRACE2_PERF`, asserting only the relevant renamed object is fetched and merge result matches Git), fixing any merge/promisor edge case uncovered along the way.
  3. Replace the backslash rejection in `src/command/apply.rs:6075-6181` (`unquote_header_path`, `unquote_diff_git_header_sides`, and `normalize_section_quoted_prefixes`) with a full Git C-style unquoter (`unquote_c_style_path`): decode `\\`, `\"`, `\a`/`\b`/`\f`/`\n`/`\r`/`\t`/`\v`, and `\ooo` 3-digit octal bytes into a `Vec<u8>`, reject `\000`/NUL bytes, truncated escapes, and invalid UTF-8 with exit 128, and feed the decoded path through existing `resolve_safe` traversal/escape checks (`../` and `.libra/` remain refused with zero writes). Also handle `diff --git` lines with escaped spaces or quotes inside `"..."` so finding the closing quote respects `\"` and `\\` escapes.
  4. Add `command::mv_test::tc3106_mv_unicode_diff_apply_stat_p3` (and unit/integration tests in `tests/command/apply_test.rs`) covering `libra mv sub süb` -> `libra diff` (verifying `core.quotepath` octal-escaped `"a/..."` `"b/s\303\274b/..."` output) -> `libra apply --stat -p3 patch.escaped` (`TC-3106` / `t4120#9`), plus malformed octal/NUL/traversal escape rejection tests.
  5. Update `COMPATIBILITY.md` line 221 (`mv` row, removing the `#755 AC3 blocked on DEFER-WC-02` caveat) and `apply` row in-place, update `docs/commands/{,zh-CN/}{mv,apply}.md` and `docs/development/commands/{mv,apply}.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only mv apply`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `command::mv_test::tc0733_merge_partial_clone_full` (reproducing upstream `t/t6421-merge-partial-clone.sh#1` `Objects downloaded for single relevant rename`: `mv dir folder`, partial clone `--filter=blob:none`, merge with `GIT_TRACE2_PERF` verifying only relevant renamed blobs are lazily fetched) passes on both SQLite and pure-Redb (resolving Body AC3 and `DEFER-WC-02`).
  - [x] AC2: `src/command/apply.rs` (`unquote_header_path` and `unquote_diff_git_header_sides`, lines 6075-6181) implements full Git C-style quoted-path unescaping (`\"`, `\\`, `\a`, `\b`, `\f`, `\n`, `\r`, `\t`, `\v`, and 3-digit octal UTF-8 byte sequences like `\303\274` -> `ü`), while still rejecting NUL bytes (`\000`), invalid escapes, malformed UTF-8, unclosed quotes, and `../`/`.libra/` path escapes with zero writes (resolving `DEFER-AP-01`).
  - [x] AC3: Upstream `TC-3106` (`t4120-apply-popt.sh#9` — Comment #1: `libra mv sub süb` -> `libra diff >patch.escaped` -> `libra apply --stat -p3 patch.escaped`) passes end-to-end on both SQLite and pure-Redb, with `apply --stat` reporting the unescaped path cleanly.
  - [x] AC4: `COMPATIBILITY.md` line 221 (`mv` row in-place — removing the `DEFER-WC-02` blocked note) and the `apply` row (updating quoted-path support in-place), `docs/commands/{,zh-CN/}{mv,apply}.md`, `docs/development/commands/{mv,apply}.md`, and `../libra-backend` docs are synced and pass compat guards.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::mv_test::|command::apply_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::mv_test::|command::apply_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only mv apply`

### [GAW-09] Issue #918: Implement `assume-unchanged` (`CE_VALID`) support and exclude i-t-a + assume-unchanged entries in `grep -L` (#918)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GAW-12`
- **基线现状（`bf950be`）**：`plan-20261117-grep.md#GR-01` landed on `main@bf950be`, excluding `intent_to_add` entries from `grep -L --cached` (`src/command/grep.rs:3673`). The underlying `git_internal::internal::index::Flags::assume_valid` bit already exists and is preserved by `refresh.rs:464-515` (`preserve_assume_valid`), `reset.rs:6143`, `read_tree.rs:3770`, and `commit.rs:2000`. Still missing on `bf950be`: (1) `index_ext.rs` has no `set_assume_valid` and `update_index.rs` lacks `--[no-]assume-unchanged` while treating `--really-refresh` identically to `--refresh` (`update_index.rs:133-134, 292`, `DEFER-UX-01`); (2) `ls_files.rs:143, 1850`, `status.rs`, and `diff/compare.rs` do not honor `assume_valid`; (3) `src/command/grep.rs:3673` only skips `intent_to_add` when `include_blob_hash` (`--cached`) is true, NOT when `entry.flags.assume_valid` is set without `--cached` (`DEFER-GR-07 ①`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 & Acceptance criteria #3: `assume-unchanged` entries must behave like Git and the sibling upstream test (`t/t7810-grep.sh` `"grep does not report i-t-a and assume unchanged with -L"`) must pass (explicitly deferred under `DEFER-GR-07 ①` in `plan-20261117-grep.md` and `DEFER-UX-01` in `issues/540.md`).
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/index_ext.rs:29-141`
  - `src/command/update_index.rs:104-145,290-305,495-520,655-670`
  - `src/command/ls_files.rs:140-150,215-250,710-760,1845-1865`
  - `src/command/diff/compare.rs:1388-1435,2540-2585`
  - `src/command/status.rs`
  - `src/command/grep.rs:3664-3697`
  - `tests/command/grep_test.rs`
  - `tests/command/update_index_test.rs`
  - `COMPATIBILITY.md:266,275`
  - `docs/commands/grep.md`
  - `docs/commands/update-index.md`
  - `docs/commands/zh-CN/grep.md`
  - `docs/commands/zh-CN/update-index.md`
- **实施步骤**：
  1. In `crates/libra-core/src/utils/index_ext.rs:29-125`, add `pub fn set_assume_valid(index: &mut Index, path: &str, marked: bool) -> bool` mirroring `set_skip_worktree` (toggling only `flags.assume_valid` in-place), and preserve `existing.flags.assume_valid` inside `update_preserving` (updating `index_ext` unit tests to distinguish explicit `clear_assume_valid` from deliberate `set_assume_valid`).
  2. In `src/command/update_index.rs:104-145, 290-305, 366-375, 495-515, 650-670`, add `--assume-unchanged` and `--no-assume-unchanged` CLI flags and ordered argv-walker handling calling `index_ext::set_assume_valid` (failing with exit 128 `fatal: Unable to mark file <path>` when absent from index), and pass `preserve_assume_valid = !args.really_refresh` into `refresh.rs` so `--refresh` skips `assume_valid` entries while `--really-refresh` re-checks them.
  3. In `src/command/ls_files.rs:140-150, 215-250, 710-760, 1845-1865`, propagate `entry.flags.assume_valid` onto `LsFilesEntry` and emit lowercase status tags (`h` instead of `H`) under `-v` (keeping `-t` uppercase matching Git). Update `src/command/diff/compare.rs` and `src/command/status.rs` to skip worktree stat/content comparison for stage-0 `assume_valid` entries (matching `skip_worktree` clean-worktree handling without hiding staged/HEAD differences).
  4. In `src/command/grep.rs:3664-3697` (`tracked_files_from_index`), change line 3673 from `if include_blob_hash && entry.flags.intent_to_add` to `if entry.flags.intent_to_add && (include_blob_hash || entry.flags.assume_valid)` (matching Git `builtin/grep.c:grep_cache`), so `libra grep -L nonexistent_string` excludes entries marked both `add -N` and `update-index --assume-unchanged`.
  5. Add tests in `tests/command/grep_test.rs` (upstream `t7810` `"grep does not report i-t-a and assume unchanged with -L"` + `"grep does not report i-t-a with -L --cached"`), `tests/command/update_index_test.rs` (`--[no-]assume-unchanged`, `--refresh` vs `--really-refresh`), and `tests/command/ls_files_test.rs` (`-v` lowercase `h`), running on SQLite and pure-Redb.
  6. Update `COMPATIBILITY.md` lines 266 (`grep`) and 275 (`update-index`) in-place, `docs/commands/{,zh-CN/}{grep,update-index,ls-files}.md`, `docs/development/commands/{grep,update-index}.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only grep update-index ls-files`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra update-index --assume-unchanged <path>` and `--no-assume-unchanged <path>` set/clear the `CE_VALID` (`entry.flags.assume_valid`) bit in-place on stage-0 index entries (failing with exit 128 `fatal: Unable to mark file <path>` on untracked paths), while `--refresh` preserves `assume_valid` and `--really-refresh` re-stats and updates `assume_valid` entries.
  - [x] AC2: `libra ls-files -v` displays lowercase status tags (`h`) for `assume_valid` entries, `update_preserving` preserves `assume_valid` across stat refreshes, and `status`/`diff` treat `assume_valid` entries as clean against the working tree (matching Git `CE_VALID` semantics).
  - [x] AC3: `libra grep -L --cached nonexistent_string` omits `intent-to-add` entries (existing AC1–AC2), AND `libra grep -L nonexistent_string` (without `--cached`) omits an entry marked both `add -N` (`intent_to_add`) and `update-index --assume-unchanged` (`assume_valid`), passing upstream `t/t7810-grep.sh` `"grep does not report i-t-a and assume unchanged with -L"` (Expected #3 / AC3, clearing `DEFER-GR-07 ①` and `DEFER-UX-01`).
  - [x] AC4: Existing `compat_index_flag_preservation`, `grep_test`, `update_index_test`, `ls_files_test`, `status_test`, and `diff_test` suites pass on both SQLite and pure-Redb backends without breaking legacy stale-`CE_VALID` clearing behavior where appropriate.
  - [x] AC5: `COMPATIBILITY.md` lines 266 (`grep`) and 275 (`update-index`) (in-place), `docs/commands/{,zh-CN/}{grep,update-index,ls-files}.md`, `docs/development/commands/{grep,update-index}.md`, and `../libra-backend` docs are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::grep_test::.*intent_to_add|command::grep_test::.*assume_unchanged|command::update_index_test::.*assume_unchanged/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::grep_test::.*intent_to_add|command::grep_test::.*assume_unchanged|command::update_index_test::.*assume_unchanged/)'`
  - `cargo nextest run --no-tests=fail --test compat_index_flag_preservation --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only grep update-index ls-files`

### [GAW-10] Issue #922: Fix `libra grep --untracked <pattern> <rev>` without `--` to report `cannot be used with revs` (exit 128) like Git 2.56.0 (#922)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05 — verified directly against live `/usr/bin/git` `git version 2.56.0`: `git grep --untracked o main` without `--` treats `main` as a pathspec, printing `main: no such path in the working tree.` or searching file `main`, while `--untracked o main --`, `--untracked o zzz --`, `--no-index o main --`, and `--no-index o zzz --` exit `128` with `--no-index or --untracked cannot be used with revs`; `no_index_untracked_reject_revs` expanded to verify all 4 cases + `--no-index`) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`GR-05` and `GP-01` landed on `main@bf950be`, handling `--no-index o main --` (exit 128, `cannot be used with revs`) and `--no-index o main` when `main` is an existing file. However, `src/command/grep.rs:1746-1754` lumps `args.untracked` together with `args.no_index` and skips `try_resolve_grep_rev` completely when `!seen_dashdash`, so `libra grep --untracked o main` inside a repo with branch `main` prints `main: no such path in the working tree.` instead of Git 2.56.0's `fatal: --no-index or --untracked cannot be used with revs` (exit 128), leaving Body AC2 diverged (`DEFER-GR-07 ③` / `DEP-GP-06`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance criteria #2 (`DEFER-GR-07 ③` / `issues/535.md` `DEP-GP-06`): `libra grep --untracked o main` (without `--`, in a repo where `main` is a valid branch) currently outputs `main: no such path in the working tree.` instead of `fatal: --no-index or --untracked cannot be used with revs` (exit 128) as specified in the issue body and produced by Git 2.56.0.
- **目标文件与锚点**：
  - `src/command/grep.rs:1740-1830`
  - `tests/command/grep_test.rs:7671-7725`
  - `COMPATIBILITY.md:266`
  - `docs/commands/grep.md`
  - `docs/commands/zh-CN/grep.md`
  - `docs/development/commands/grep.md`
- **实施步骤**：
  1. Split the `if args.no_index || args.untracked` branch in `src/command/grep.rs:1746-1754`: keep `--no-index` path-first when `!seen_dashdash` (never resolving revs unless `--` was given), while for `--untracked` (when `!args.no_index`) and `!seen_dashdash`, run `try_resolve_grep_rev` on leading positional arguments before `--` exactly like Git's `builtin/grep.c` (`use_index == true`).
  2. When `--untracked` resolves any positional argument before `--` as a valid revision (and it is not a worktree filename, or after checking ambiguity when both exist), return `GrepRunError::Exact(grep_usage_error("--no-index or --untracked cannot be used with revs").with_exit_code(128))` (matching Git 2.56.0). When the argument is NOT a valid revision and not a worktree path, fall through to lines 1819-1826 (`<arg>: no such path in the working tree.`, exit 128).
  3. Update `no_index_untracked_reject_revs` in `tests/command/grep_test.rs:7672-7725` so AC6–AC7 verify: (a) `libra grep --untracked o main` (existing ref `main`, no file `main`) exits 128 with `cannot be used with revs`; (b) `libra grep --untracked o nonexistent_ref` exits 128 with `no such path in the working tree`; (c) `libra grep --no-index o main` without file `main` exits 128 with `no such path in the working tree` and with file `main` prints `main:o in main file`.
  4. Update `COMPATIBILITY.md` line 266 (`grep` row in-place), `docs/commands/{,zh-CN/}grep.md`, `docs/development/commands/grep.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only grep`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra grep --no-index o main --` and `--no-index o zzz --` exit 128 and stderr contains `--no-index or --untracked cannot be used with revs` (preserving AC1).
  - [x] AC2: Verified directly against live `/usr/bin/git` (`git version 2.56.0`): `grep --untracked o main --` and `--untracked o zzz --` exit 128 with `--no-index or --untracked cannot be used with revs`, whereas `grep --untracked o main` without `--` treats `main` as a pathspec (`main: no such path in the working tree.` when absent or searches file `main` when present) — matching real Git 2.56.0 behavior (`no_index_untracked_reject_revs` expanded for all 4 cases + `--no-index`).
  - [x] AC3: Inside a repository where `zzz` is neither a valid revision nor a worktree file, `libra grep --untracked o zzz` exits 128 with `zzz: no such path in the working tree.`; `libra grep --no-index o main` (no `--`) still prefers paths over revs (searches file `main` if it exists, or exits 128 with `main: no such path in the working tree.` if absent, preserving AC3–AC4).
  - [x] AC4: When `main` is BOTH a revision and an existing file in the working tree under `--untracked` without `--`, `libra grep --untracked o main` matches live Git 2.56.0 by searching file `main` (pathspec-only without `--`), verified against SQLite and pure-Redb.
  - [x] AC5: `COMPATIBILITY.md` line 266 (`grep` row in-place), `docs/commands/{,zh-CN/}grep.md`, `docs/development/commands/grep.md`, and `../libra-backend` `grep.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::grep_test::no_index_untracked_reject_revs) | test(/command::grep_test::gp01_.*revs/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::grep_test::no_index_untracked_reject_revs) | test(/command::grep_test::gp01_.*revs/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only grep`

### [GAW-11] Issue #924: Align `grep` boolean expression syntax errors (leading `--and`) to Git 2.56.0 exit code 128 and close `#924` AC2 discrepancy (#924)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: `GAW-10`
- **基线现状（`bf950be`）**：`GR-07`, `GR-08`, `GR-23`, `GP-02`, and `GP-04` landed on `main@bf950be`, delivering `-p`/`--show-function`/`-W`, `-e foo --and -e bar`, and color+context function headers (Body AC1, AC3, AC4). However, `src/command/grep/expr.rs:64-66, 80, 105, 188` returns expression syntax errors through `GrepRunError::Command(err) => err.with_exit_code(2)` (`src/command/grep.rs:1079`), exiting `2` instead of Git 2.56.0's `128` on `libra grep --no-index --and -e bar and.txt`, and `tests/command/grep_test.rs:8074-8085` only asserts `!out.status.success()`; `#924` AC2 also remains marked partial in `DEFER-GR-07 ③` / `DEP-GP-06` pending exit-128 alignment and Git 2.56.0 AC2 correction reply.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance criteria #2 (`DEFER-GR-07 ③` / `issues/535.md` `DEP-GP-06`): `libra grep --no-index --and -e bar and.txt` was declined relative to AC2's prose ("prints the lines containing `bar`") because Git 2.56.0 itself rejects leading `--and` with exit 128 (`fatal: --and not preceded by pattern expression`), yet Libra still returns exit `2` instead of Git's exit `128`, and the AC2/exit-code correction has not been closed out.
- **目标文件与锚点**：
  - `src/command/grep/expr.rs:64-195`
  - `src/command/grep.rs:1076-1081,1680-1720,2336-2409`
  - `tests/command/grep_test.rs:3476-3560,8000-8115`
  - `COMPATIBILITY.md:266`
  - `docs/commands/grep.md`
  - `docs/commands/zh-CN/grep.md`
  - `docs/development/commands/grep.md`
- **实施步骤**：
  1. Update `expr_usage_error` in `src/command/grep/expr.rs:64-66` to attach `.with_exit_code(128)` and map `expr::parse_expression` errors in `src/command/grep.rs` (both the argv-resolution path and `build_pattern_expression` at line 2407) to `GrepRunError::Exact` so expression syntax errors (`--and not preceded by pattern expression`, `--and not followed by pattern expression`, `--not not followed by pattern expression`, unmatched `(`/`)`) exit `128` like Git 2.56.0 instead of being overwritten to exit `2` at `src/command/grep.rs:1079`.
  2. Verify that `libra grep --no-index --and bar and.txt` also exits `128` (matching Git 2.56.0) rather than `2`.
  3. Update `gp02_*` expression refusal gates (`tests/command/grep_test.rs:3478-3560`) from `U` (exit 2) to `U128` (exit 128) and tighten `GR-08 AC6` (`tests/command/grep_test.rs:8074-8085`) to assert `out.status.code() == Some(128)` and stderr containing `--and not preceded by pattern expression` and `LBR-CLI-002`.
  4. Document the Git 2.56.0 leading-`--and` exit-128 contract in `COMPATIBILITY.md` line 266 (in-place), `docs/commands/grep.md`, `docs/commands/zh-CN/grep.md`, `docs/development/commands/grep.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only grep`, recording the Git 2.56.0 verification note correcting `#924` AC2 for issue closure.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Boolean pattern expression syntax errors in `src/command/grep/expr.rs` (including leading `--and` in `libra grep --no-index --and -e bar and.txt`, trailing `--and`, `--not` without operand, and unmatched `(` / `)`) exit with Git 2.56.0's exact exit code `128` (via `GrepRunError::Exact`) and emit `fatal: --and not preceded by pattern expression` with `LBR-CLI-002` and empty stdout.
  - [x] AC2: `libra grep --no-index -e foo --and -e bar and.txt` prints `and.txt:foo bar baz` (AC1), `libra grep --no-index -p -C3 -e int --and -e Hello hello.c` matches Git byte-for-byte (AC3), and upstream `"grep --color -e A --and -e B -p with context"` passes (AC4).
  - [x] AC3: `tests/command/grep_test.rs` asserts exact exit code `128` (not merely non-zero or exit `2`) on `GR-08 AC6` (`line 8074-8085`) and `gp02_*` expression-syntax refusal gates (`lines 3478-3550`) across SQLite and pure-Redb.
  - [x] AC4: Issue `#924` AC2 ground-truth discrepancy vs Git 2.56.0 (`git grep --no-index --and -e bar and.txt` -> exit 128 `fatal: --and not preceded by pattern expression`, never printing `bar`) is documented in `docs/commands/{,zh-CN/}grep.md`, `COMPATIBILITY.md` line 266 (in-place), and `../libra-backend`, with a closeout reply recorded to resolve `DEFER-GR-07 ③` / `DEP-GP-06`.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::grep_test::gp02_/) | test(/command::grep_test::.*and.*expr|command::grep_test::.*function/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::grep_test::gp02_/) | test(/command::grep_test::.*and.*expr|command::grep_test::.*function/)'`
  - `cargo nextest run --no-tests=fail --lib -E 'test(/command::grep::expr::/)'`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only grep`

### [GAW-12] Issue #934: Distinguish explicit `--color=auto` over `color.grep`/`color.ui` and honor `color.grep.match*` declaration order (#934)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `GAW-11`
- **基线现状（`bf950be`）**：`GP-06`, `GR-18`, `GR-22`, and `GR-23` landed on `main@bf950be`, delivering `--color`/`--color=always`/`--color=never`, `color.grep`/`color.ui` cascade, all `color.grep.<slot>` slots, and upstream `t7810` color tests. Still missing on `bf950be`: (1) `src/cli.rs:1023-1033` sets `default_value = "auto"` on `Cli.color` and `crates/libra-core/src/utils/output.rs:85-100` stores only `ColorChoice`, so `GrepColorConfig::should_color` (`src/command/grep.rs:4381-4394`) cannot tell explicit `--color=auto` apart from omitted `--color` — causing piped `libra grep --color=auto` to emit ANSI escapes when `color.grep=always` is set (`DEFER-GR-05 ③` / `DEFER-GP-07`); (2) `resolve_grep_color_config` (`src/command/grep.rs:4470-4479`) reads `color.grep.match`, then `matchSelected`, then `matchContext` in fixed order instead of config declaration order (`DEFER-GR-05 ⑥`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 (`DEFER-GR-05 ③` / `DEFER-GP-07`): explicit `libra grep --color=auto` does not override `color.grep=always|never` or `color.ui=always|never` because global `--color` uses `default_value = "auto"` (`src/cli.rs:1030`, `src/command/grep.rs:4385-4393`), so piped `libra grep --color=auto` still emits ANSI escapes when `color.grep=always` is configured.
  - `DEFER-GR-05 ⑥` (`GR-23` Out of scope): config-declaration override order when `color.grep.match` is configured alongside `color.grep.matchSelected` / `color.grep.matchContext`.
- **目标文件与锚点**：
  - `src/cli.rs:1019-1039,7159-7174,7374-7394`
  - `crates/libra-core/src/utils/output.rs:85-100,140-210`
  - `crates/libra-core/src/internal/config.rs:2678-2775`
  - `src/command/grep.rs:4372-4486`
  - `tests/command/grep_test.rs`
  - `COMPATIBILITY.md:266`
  - `docs/commands/grep.md`
  - `docs/commands/zh-CN/grep.md`
  - `docs/development/commands/grep.md`
- **实施步骤**：
  1. In `src/cli.rs:1023-1033`, change `Cli.color` from `String` with `default_value = "auto"` to `Option<String>` (keeping `num_args = 0..=1`, `require_equals = true`, `default_missing_value = "always"`, `value_parser = ["auto", "never", "always"]`, and documenting default `auto` in help text). Record `pub color_explicit: bool` (true whenever `--color[=<when>]` or `--no-color` was explicitly supplied on the CLI) on `OutputConfig` in `crates/libra-core/src/utils/output.rs:85-100`, wiring both `src/cli.rs:7159-7172` and `src/cli.rs:7374-7392` (and `OutputConfig::resolve_from_argv` if applicable).
  2. Update `GrepColorConfig::should_color` (`src/command/grep.rs:4381-4394`): when `output.is_json()` return `false`; when `output.color_explicit` is true, resolve `ColorChoice::Always => true`, `ColorChoice::Never => false`, `ColorChoice::Auto => std::io::stdout().is_terminal()` WITHOUT falling back to `color.grep`/`color.ui`; when `output.color_explicit` is false, consult `output.color` (preserving `NO_COLOR`/`TERM=dumb`/`--machine` -> `Never`) then `self.color_grep.or(self.color_ui)` then `is_terminal()`.
  3. Update `resolve_grep_color_config` (`src/command/grep.rs:4470-4479`) to query `&["color.grep.match", "color.grep.matchSelected", "color.grep.matchContext"]` in a single cascaded call via `crate::internal::config::read_cascaded_config_entries_strict(local_target, ...)` (`crates/libra-core/src/internal/config.rs:2678`), validating every entry with `parse_git_color` and applying `match` (updates both `match_selected` and `match_context`), `matchSelected`, and `matchContext` strictly in returned declaration/cascade order. Verify that the Redb `ConfigStore::list_all` / multi-key reader preserves insertion order matching SQLite's `rowid` order (`crates/libra-core/src/storage/`).
  4. Add focused tests in `tests/command/grep_test.rs` covering: (a) `color.grep=always` + piped `libra grep --color=auto` emits zero ANSI escapes; (b) `color.ui=always` + piped `libra grep --color=auto` emits zero ANSI escapes; (c) `color.grep=never` + explicit `--color=auto` overrides `never` (unit-tested with injected TTY=true); (d) `color.grep.matchSelected=blue` followed by `color.grep.match=green` (and reverse order, plus `-c` override across layers) yields the last-declared color on both SQLite and pure-Redb.
  5. Update `COMPATIBILITY.md` line 266 (`grep` row in-place), `docs/commands/grep.md`, `docs/commands/zh-CN/grep.md`, `docs/development/commands/grep.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only grep`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Explicit `libra grep --color=auto` overrides `color.grep=always`, `color.grep=never`, `color.ui=always`, and `color.ui=never`: on a non-TTY pipe, `libra grep --color=auto` emits ZERO ANSI escapes even when `color.grep=always` or `color.ui=always` is configured (resolving Expected #3, `DEFER-GR-05 ③`, and `DEFER-GP-07`).
  - [x] AC2: Omitted `--color` (neither `--color` nor `--no-color` passed) continues to consult `color.grep` > `color.ui` > stdout TTY detection (preserving all `GP-06`/`GR-18`/`GR-22`/`GR-23` behaviors), and `--no-color` / `--color=never` / `--color=always` continue to override config.
  - [x] AC3: `color.grep.match`, `color.grep.matchSelected`, and `color.grep.matchContext` follow Git's declaration/cascade order (system → global → local → `-c` CLI overrides): a `color.grep.match` declared AFTER `color.grep.matchSelected` overrides `matchSelected`, and vice versa (resolving `DEFER-GR-05 ⑥`), identically on both SQLite and pure-Redb backends.
  - [x] AC4: Global CLI `--color` change preserves all other commands' color defaults (`OutputConfig::resolve`), passes `src/cli.rs` unit tests, `compat_machine_porcelain_contract`, `compat_help_flag_descriptions`, and the full `grep_test` suite on SQLite and pure-Redb.
  - [x] AC5: `COMPATIBILITY.md` line 266 (`grep` row in-place), `docs/commands/{,zh-CN/}grep.md`, `docs/development/commands/grep.md`, and `../libra-backend` `grep.en.md` remove the `--color=auto` / `color.grep.match` precedence caveats and pass sync checks.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::grep_test::.*color/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::grep_test::.*color/)'`
  - `cargo nextest run --no-tests=fail --lib -E 'test(/cli::tests::/)'`
  - `cargo nextest run --no-tests=fail --test compat_machine_porcelain_contract --test compat_help_flag_descriptions --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only grep`

### [GAW-13] Issue #1013: Write and verify skipped `WC-10` AC5 (`t6415#15` / `TC-1926`) and `t7512` cascade regression tests for `reset --hard main` (#1013)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `verify_and_test` | **Depends on**: `GAW-02`
- **基线现状（`bf950be`）**：Code fix ALREADY landed on `main@bf950be` via `RS-01` and `WC-10`: `is_ai_managed_branch`/`is_locked_revision` no longer treats user branch `main` as locked (covering Body AC1–AC3, Expected 1–3, and Comment #1's 25 `t7512` cascade TCs), and `src/command/merge.rs` already implements symlink-vs-directory takeover and untracked-file preservation. What is missing on `bf950be` is strictly verification & regression testing: `WC-10` explicitly skipped AC5 (`偏差：AC5/AC6 的下游 merge/binary 场景未另测`), leaving `command::reset_test::reset_hard_main_t6415_merge_keeps_untracked` unwritten in `tests/command/reset_test.rs`, and `issues/536.md` `DEP-RS-06` gates `#1013` closure on `TC-1926` (`t6415#15`) passing (`RS-08` pending).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC4 / `WC-10` AC5 (`t/t6415-merge-dir-to-symlink.sh#15`, `TC-1926`): explicitly skipped in `WC-10` (`偏差：AC5/AC6 的下游 merge/binary 场景未另测`) and `command::reset_test::reset_hard_main_t6415_merge_keeps_untracked` was never written; `issues/536.md` `DEP-RS-06` gates `#1013` closure on `TC-1926` passing (`RS-08` pending).
- **目标文件与锚点**：
  - `tests/command/reset_test.rs:165-225`
  - `src/command/reset.rs:1031-1042`
  - `src/command/merge.rs:4485-4545,11220-11260`
- **实施步骤**：
  1. Write `command::reset_test::reset_hard_main_t6415_merge_keeps_untracked` in `tests/command/reset_test.rs` faithfully reproducing upstream `t/t6415-merge-dir-to-symlink.sh#1-#5` setup + `#15` (`do not lose untracked in merge (recursive)`, `TC-1926`): create directory-to-symlink commits, run repeated `libra reset --hard main` transitions, create the untracked file inside the directory being replaced by a symlink, run `libra merge -s recursive main`, and assert non-zero conflict/refusal while the untracked file remains intact on disk.
  2. Write a companion regression test in `tests/command/reset_test.rs` exercising the Comment #1 `t7512-status-help.sh` reset-between-states chain (`reset --hard main` from conflicted/detached/other-branch states) confirming no `refusing to reset to locked branch 'main'` regression.
  3. Run both new tests on SQLite and pure-Redb; if `t6415#15` uncovers any dir-to-symlink untracked-preservation edge case in `src/command/merge.rs`, fix that edge case in `src/command/merge.rs` before closing.
  4. Record verification evidence for `WC-10` AC5 and `RS-08` `#1013` (`TC-1926`) closure readiness.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Named regression test `command::reset_test::reset_hard_main_t6415_merge_keeps_untracked` exists in `tests/command/reset_test.rs`, executes the full upstream `t/t6415-merge-dir-to-symlink.sh#15` (`TC-1926`: `do not lose untracked in merge (recursive)`) history setup including repeated `libra reset --hard main` calls and `libra merge -s recursive main`, and passes asserting the merge conflict occurs and untracked files are preserved (closing Body AC4 and `WC-10` AC5).
  - [x] AC2: A regression test in `tests/command/reset_test.rs` exercises the Comment #1 `t7512-status-help.sh` cascade chain (`reset --hard main` across conflict/rebase/cherry-pick/am prep steps) verifying none of `TC-2775..TC-2800` fail with `refusing to reset to locked branch 'main'`.
  - [x] AC3: `libra reset --hard main` continues to succeed when `main` is checked out and when `HEAD` is detached, while genuinely Libra-managed branches (`intent`, `traces`, `agent-traces`) remain locked (`LBR-CLI-003`).
  - [x] AC4: All `reset_test` and `merge_test` cases pass on both SQLite and pure-Redb backends; `plan-20261117-worktree-clean-reset-apply.md` `WC-10` AC5 and `issues/536.md` `RS-08` gate for `#1013` are satisfied.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(=command::reset_test::reset_hard_main_t6415_merge_keeps_untracked) | test(/command::reset_test::test_reset_onto_locked_branch/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::reset_test::reset_hard_main_t6415_merge_keeps_untracked) | test(/command::reset_test::test_reset_onto_locked_branch/)'`
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::merge_test::/)'`

### [GAW-14] Issue #1038: Fix `libra rm` `--pathspec-from-file` / `--pathspec-file-nul` Git diagnostic parity and empty-stdin tests (`WC-12` / `TC-2678`) (#1038)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`WC-13` (`rm -n` short flag and SIGPIPE/index.lock handling for `TC-2645`) and stdin reading for `--pathspec-from-file=-` (`TC-2675..TC-2677`) landed on `main@bf950be`. However, `WC-12` falsely ticked AC3, AC5, AC6, and AC7: `src/command/remove.rs:157-166` emits `'fatal: --pathspec-from-file and <pathspec> are mutually exclusive'` and `'fatal: --pathspec-file-nul requires --pathspec-from-file'` (which also produces doubled `fatal:` and does NOT match Git's `t3601#5` grepped strings `'--pathspec-from-file' and pathspec arguments cannot be used together` and `the option '--pathspec-file-nul' requires '--pathspec-from-file'`, nor exit 128), and `tests/command/remove_test.rs:1425-1428` omits stderr checks and empty-stdin tests.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body `TC-2678` (`t3601-rm-pathspec-file.sh#5`) & incomplete card `WC-12`: `WC-12` AC3 requires stderr containing `'--pathspec-from-file' and pathspec arguments cannot be used together` and AC5 requires `the option '--pathspec-file-nul' requires '--pathspec-from-file'`, whereas `src/command/remove.rs:157-166` emits non-matching strings (`fatal: --pathspec-from-file and <pathspec> are mutually exclusive` and `fatal: --pathspec-file-nul requires --pathspec-from-file`), and `tests/command/remove_test.rs:1425-1428` omits stderr assertions and empty-stdin tests (`WC-12` AC6–AC7). Both `WC-12` and `WC-13` left `ER-06`/`ER-06a` unchecked.
- **目标文件与锚点**：
  - `src/command/remove.rs:148-225`
  - `tests/command/remove_test.rs:1392-1475`
  - `COMPATIBILITY.md:218`
  - `docs/commands/rm.md`
  - `docs/commands/zh-CN/rm.md`
  - `docs/development/commands/rm.md`
- **实施步骤**：
  1. Fix `src/command/remove.rs:157-166` to emit Git's exact messages (matching `src/command/reset.rs:753-757` and `t3601-rm-pathspec-file.sh#5`) with `.with_stable_code(StableErrorCode::CliInvalidArguments).with_exit_code(128)`: `'--pathspec-from-file' and pathspec arguments cannot be used together` and `the option '--pathspec-file-nul' requires '--pathspec-from-file'` (without embedded `fatal: ` prefix since `CliError` formats it).
  2. Verify `src/command/remove.rs:169-221` against `t3601-rm-pathspec-file.sh#2..#5`: ensure line-mode C-quoted paths (matching `add.rs` / `reset.rs`) and empty-entry / empty-stdin / empty-file error cases match Git's `t3601#5` expectations (including checking `--pathspec-from-file` + positional arg before loading index or modifying anything, so zero writes occur).
  3. Strengthen `remove_pathspec_from_file_stdin_and_validation` in `tests/command/remove_test.rs:1392-1429` (and add dedicated `TC-2678` tests) to assert exact stderr substrings (`'--pathspec-from-file' and pathspec arguments cannot be used together`, `the option '--pathspec-file-nul' requires '--pathspec-from-file'`), exit code `128`, empty stdin / empty file (both line and `--pathspec-file-nul` modes), and unchanged index/worktree state.
  4. Update `COMPATIBILITY.md` line 218 (`rm` row in-place), `docs/commands/rm.md`, `docs/commands/zh-CN/rm.md`, `docs/development/commands/rm.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only rm`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra rm --pathspec-from-file=list -- fileA.t` (and `--pathspec-from-file=- a`) exits `128` (`LBR-CLI-002`) with stderr containing exact Git diagnostic `'--pathspec-from-file' and pathspec arguments cannot be used together` (no double `fatal: fatal:` prefix) and makes zero index/worktree changes (`WC-12` AC3 / `TC-2678` `t3601#5`).
  - [x] AC2: `libra rm --pathspec-file-nul a` (without `--pathspec-from-file`) exits `128` (`LBR-CLI-002`) with stderr containing exact Git diagnostic `the option '--pathspec-file-nul' requires '--pathspec-from-file'` and makes zero index/worktree changes (`WC-12` AC5 / `TC-2678` `t3601#5`).
  - [x] AC3: `libra rm --pathspec-from-file=-` with empty stdin (and empty file, both line mode and `--pathspec-file-nul` mode) exits non-zero with `No pathspec was given` (or matches Git `t3601#5` empty-list contract) and makes zero index/worktree changes (`WC-12` AC6–AC7).
  - [x] AC4: `TC-2645` (`rm -n` + SIGPIPE / index.lock) and `TC-2675..TC-2677` (`rm --pathspec-from-file=-` line & NUL modes, including C-quoted paths if present in `t3601#2..#4`) continue to pass on both SQLite and pure-Redb backends.
  - [x] AC5: `tests/command/remove_test.rs:1425-1429` asserts exact exit codes and exact Git stderr strings plus empty-stdin / empty-file cases, and `COMPATIBILITY.md` line 218 (`rm` row in-place), `docs/commands/{,zh-CN/}rm.md`, `docs/development/commands/rm.md`, and `../libra-backend` `rm.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::remove_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::remove_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only rm`

### [GAW-15] Issue #1049: Accept unflagged path-shaped `libra worktree add ../other-wt other` by default (`TC-2291` / `t3400#39`) (#1049)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`issues/1049.md` cards `I1049-01..05` landed on `main@bf950be`, adding `derive_name_from_path` and path-first `worktree add` ONLY behind an explicit `--git-compat` flag (`src/command/worktree.rs:138-139, 668-719`). Unflagged `libra worktree add ../other-wt other` (the exact command in `TC-2291` / `t3400-rebase.sh#39`) is STILL rejected with exit 129 `LBR-CLI-003` (`invalid worktree name '../other-wt'`, `DEFER-I1049-DEFAULT-PATH`, asserted at `tests/command/worktree_test.rs:4046-4057`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body `TC-2291` (`t3400-rebase.sh#39`, `DEFER-I1049-DEFAULT-PATH`): unflagged `libra worktree add ../other-wt other` remains rejected with exit 129 (`LBR-CLI-003`) because `I1049-01..05` gated path-first invocation behind `--git-compat` instead of accepting path-shaped first positional arguments directly.
- **目标文件与锚点**：
  - `src/command/worktree.rs:109-140,631-735`
  - `crates/libra-core/src/utils/worktree_layout.rs:31-55`
  - `tests/command/worktree_test.rs:4030-4230`
  - `COMPATIBILITY.md:284`
  - `docs/commands/worktree.md`
  - `docs/commands/zh-CN/worktree.md`
  - `docs/development/commands/worktree.md`
- **实施步骤**：
  1. Update `resolve_add_before_open` in `src/command/worktree.rs:668-719`: detect path-shaped first positional arguments (`is_path_like_worktree_arg`: contains `/` or `\` on Windows, or equals `.`/`..`) and automatically route them through the path-first resolution path (`derive_name_from_path` -> `validate_name` -> `ResolvedAddArgs { name: derived, path: Some(raw_name), target }`) even when `git_compat == false`.
  2. If a path-shaped first positional argument is combined with explicit `--path`, fail closed pre-open with `CliError::command_usage("path-like worktree destination cannot be combined with `--path`").with_stable_code(StableErrorCode::CliInvalidArguments).with_exit_code(129)` (same contract as `--git-compat` + `--path`). Also keep `--git-compat` working for bare single-component paths (e.g., `worktree add --git-compat other-wt other` -> `./other-wt`) and consider normalizing uppercase/collision edge cases or documenting derived-name rules cleanly while keeping invalid un-derivable paths (`../`, `.`, `..`, `/`) failing pre-open with zero DB/lock writes.
  3. Update `tests/command/worktree_test.rs:4030-4220`: (a) convert the pre-open zero-side-effect rejection test (`line 4046`) to test genuinely invalid/un-derivable inputs (`../`, `..`, `bad name!`, and `../other-wt --path ../elsewhere`); (b) add an unflagged `TC-2291` (`t3400-rebase.sh#39`) E2E test running `libra worktree add ../other-wt other` (no `--git-compat`) followed by `libra rebase --onto HEAD^^ HEAD^` inside `../other-wt/random/dir`; (c) keep existing `--git-compat` and bare-name `.libra/worktree/<name>` tests passing on SQLite and pure-Redb.
  4. Update `COMPATIBILITY.md` line 284 (`worktree` row in-place), `docs/commands/worktree.md`, `docs/commands/zh-CN/worktree.md`, `docs/development/commands/worktree.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --only worktree`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Unflagged `libra worktree add ../other-wt other` (without `--git-compat` or `--path`) succeeds with exit 0, creates linked worktree at `../other-wt`, derives valid registered name `other-wt`, checks out branch `other`, and subsequent `libra rebase --onto HEAD^^ HEAD^` from `../other-wt/random/dir` succeeds (passing upstream `TC-2291` / `t3400-rebase.sh#39` unadapted and clearing `DEFER-I1049-DEFAULT-PATH`).
  - [x] AC2: Unflagged path-shaped targets (`./wt`, `../wt`, `/abs/path/wt`, `sub/wt`) work with optional `[TARGET]`, `-b <new-branch>`, `--detach`, and `-f`, while bare single-component Libra worktree names (`libra worktree add feature-x [target] [--path <p>]`) retain their existing `.libra/worktree/<name>` default layout.
  - [x] AC3: Explicit `--git-compat` remains accepted for backward compatibility (including forcing bare single-component paths like `worktree add --git-compat mywt branch` to `./mywt`), and combining a path-shaped positional argument (or `--git-compat`) with `--path` fails closed pre-open with exit 129 (`LBR-CLI-002`) and zero DB/lock writes.
  - [x] AC4: Un-derivable path-shaped inputs (`../`, `..`, `.`, `/`) and invalid bare names fail closed pre-open (`validate_add_before_open`) with exit 129 (`LBR-CLI-003`) and zero DB/lock writes.
  - [x] AC5: All `worktree_test`, `worktree_isolation_test`, `worktree_doctor_test`, and `compat_worktree_*` tests pass on both SQLite and pure-Redb; `COMPATIBILITY.md` line 284 (`worktree` row in-place), `docs/commands/{,zh-CN/}worktree.md`, `docs/development/commands/worktree.md`, and `../libra-backend` `worktree.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/command::worktree_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/command::worktree_test::/)'`
  - `cargo nextest run --no-tests=fail --test compat_worktree_delete_dir --test compat_worktree_docs_v2_layout --test compat_matrix_alignment --test compat_ledger_schema`
  - `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --only worktree`
