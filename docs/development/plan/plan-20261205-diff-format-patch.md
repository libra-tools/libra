# Diff, Diff-Files, Diff-Tree & Format-Patch — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（28 个）：`#529`、`#544`、`#555`、`#785`、`#806`、`#807`、`#809`、`#810`、`#813`、`#818`、`#822`、`#827`、`#830`、`#840`、`#841`、`#846`、`#847`、`#849`、`#850`、`#853`、`#855`、`#856`、`#859`、`#886`、`#891`、`#905`、`#906`、`#913`。
> **当前状态（2026-12-08 Wave AG）**：**28/28 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

Audited all 28 open Diff, Diff-Files, Diff-Tree & Format-Patch issues (#529, #544, #555, #785, #806, #807, #809, #810, #813, #818, #822, #827, #830, #840, #841, #846, #847, #849, #850, #853, #855, #856, #859, #886, #891, #905, #906, #913) directly against `/mnt/data/libra` (`main@bf950be`) and `dfp.json`. Of the 28 cards, 25 require concrete `implementation` work (closing every uncovered body item, comment `#K` item, and historically deferred `DEFER-FP-*`/`DEFER-FPG-*`/`DEFER-DIFF-*`/`DEFER-DFF-*`/`DEFER-DTR-*`/`DEFER-AM-*`/`DEFER-AP-*` gap) and 3 (`DFP-06`, `DFP-17`, `DFP-19`) are `verify_and_test` cards whose core code is already landed on `bf950be` and only need verification + regression tests once their upstream foundation cards (`DFP-09`, `DFP-16`, `DFP-18`) land. Key cross-cutting gaps verified directly on `bf950be`: missing `-C`/`-C -C` copy detection and `core.quotePath` C-style quoting (`DFP-09`), missing `mktree` (`DFP-07`) and `diff-pairs` (`DFP-08`) plumbing commands, missing `diff-files -s` full format-flag clearing (`DFP-05`), missing outside-repo auto-`--no-index` routing + `GIT_CEILING_DIRECTORIES` (`DFP-18`), missing `apply --whitespace=error` (`DFP-02`) and cross-path `--no-index` apply (`DFP-22`), missing `rm -f` tracked-file-replaced-by-dir cleanup (`DFP-20`), `format-patch` explicit `--base=<commit>` in-rev-list bug + root hunk-header canonicalization + `--all` + `--description-file` + `From:` folding + cover-letter `--summary` + exit-128 alignment + downstream `am` `rerere`/`--empty`/`--abort` gaps (`DFP-01`, `DFP-24..28`). Notable live-code correction found during audit: for `DFP-10` (#818), `core.whitespace=tab-in-indent` IS already parsed (`diff/options.rs:71`) and checked (`diff.rs:7678`), leaving only the missing `tab-in-indent,indent-with-non-tab` conflict check (Comment #6 TC-1120) and missing `t4015#86-#89` regression tests. Every card preserves SQLite + pure-Redb (`--no-default-features --features storage-redb,storage-queue`) dual-backend parity and `COMPATIBILITY.md` / `docs/commands/` / `../libra-backend` docs sync.

- **建议波次顺序**：Execute in 3 acyclic waves (respecting ER-13 T-1 full dual-backend nextest on `src/cli.rs` registrations in DFP-07 & DFP-08): Wave 1 (19 parallelizable foundations, zero internal deps) — P0 first: DFP-05 (#806 diff-files -s clearing), DFP-09 (#813 -C/-C -C copy detection & C-style quoting), DFP-18 (#849 outside-repo auto---no-index & GIT_CEILING_DIRECTORIES); then P1 foundations: DFP-04 (#785 -B binary/thresholds/rewrite summary/commit summary), DFP-07 (#809 mktree + 40-tree --cc --raw), DFP-10 (#818 tab-in-indent conflict & tests), DFP-11 (#822 -O FIFO & combine-diff), DFP-13 (#830 binary mode-only bare Bin), DFP-14 (#840 incomplete-line whitespace), DFP-15 (#841 --color-moved blocks/dimmed-zebra/config/MIN_ALNUM rewind), DFP-20 (#853 rm -f dir-replaced file), DFP-21 (#855 --[no-]indent-heuristic in blame/diff-tree/diff-index), DFP-22 (#856 apply cross-path --no-index patch), DFP-23 (#859 GIT_EXTERNAL_DIFF worktree $5/typechange/--output), DFP-24 (#886 From: 78-col folding), DFP-25 (#891 format-patch --description-file), DFP-26 (#905 cover-letter/patch diffstat --summary), DFP-27 (#906 invalid coverFromDescription exit 128), DFP-28 (#913 per-driver funcname in format-patch/show/log -p). Wave 2 (6 cards building on Wave 1) — DFP-02 (#544, depends on DFP-05), DFP-08 (#810, depends on DFP-09), DFP-12 (#827, depends on DFP-09), DFP-16 (#846, depends on DFP-09), DFP-19 (#850 verify_and_test, depends on DFP-18), and DFP-01 (#529 full closure, depends on DFP-24..28). Wave 3 (3 final verification & multi-issue closeout cards) — DFP-06 (#807 verify_and_test, depends on DFP-16), DFP-17 (#847 verify_and_test, depends on DFP-09 & DFP-16), and DFP-03 (#555 full closure, depends on DFP-08 & DFP-01), followed by full dual-env SQLite + pure-Redb nextest closeout gate.

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `DFP-01` | `#529` | `P0` | `implementation` | DFP-24, DFP-25, DFP-26, DFP-27, DFP-28 | `done / locally-accepted` | Close format-patch #529 residuals (--base in rev list, --all, hunk headers, exit 128, am rerere/--empty/--abort, FP-12/TC-0072 audit) |
| `DFP-02` | `#544` | `P1` | `implementation` | DFP-05 | `done / locally-accepted` | Close diff-files #544 residuals (apply --whitespace=error & t4124 rules, DEFER-DFF-02 option audit, DFF-03 closeout) |
| `DFP-03` | `#555` | `P1` | `implementation` | DFP-08, DFP-01 | `done / locally-accepted` | Close diff-tree #555 residuals (DEFER-DTR-05 options, D-layout .libra decisions, t4103/t4150 verification & DTR-05/CLOSE-555) |
| `DFP-04` | `#785` | `P1` | `implementation` | - | `done / locally-accepted` | Complete diff -B/--break-rewrites binary rewrite, --summary rewrite line, explicit thresholds, and commit summary parity (#785) |
| `DFP-05` | `#806` | `P0` | `implementation` | - | `done / locally-accepted` | Fix diff-files -s/--no-patch clearing all prior format flags before trailing -p (TC-1063 / #806) |
| `DFP-06` | `#807` | `P2` | `verify_and_test` | DFP-16 | `done / locally-accepted` | Verify and test diff --dirstat=0 --cumulative [-M] and --dirstat-by-file --cumulative [-M] (t4047#13/#24 / #807) |
| `DFP-07` | `#809` | `P1` | `implementation` | - | `done / locally-accepted` | Implement libra mktree plumbing and verify 4-tree & 40-tree diff --cc --raw (t4038#7-#9 / #809) |
| `DFP-08` | `#810` | `P1` | `implementation` | DFP-09 | `done / locally-accepted` | Implement diff-tree -c/--combined-all-paths/-z/funny-names/-C and libra diff-pairs plumbing (#810) |
| `DFP-09` | `#813` | `P0` | `implementation` | - | `done / locally-accepted` | Implement diff -C/-C -C copy detection and Git C-style path quoting (core.quotePath) (#813) |
| `DFP-10` | `#818` | `P1` | `implementation` | - | `done / locally-accepted` | Validate core.whitespace tab-in-indent + indent-with-non-tab conflict and test t4015#86-#89 (#818) |
| `DFP-11` | `#822` | `P1` | `implementation` | - | `done / locally-accepted` | Support FIFO orderfiles and combine-diff -O ordering in libra diff (#822) |
| `DFP-12` | `#827` | `P1` | `implementation` | DFP-09 | `done / locally-accepted` | Wire -l rename/copy limit and warning into -C -C copy detection (t4001#15 / #827) |
| `DFP-13` | `#830` | `P1` | `implementation` | - | `done / locally-accepted` | Preserve index OID for clean worktree entries in diff HEAD so binary mode-only --stat prints bare Bin (t4006#6 / #830) |
| `DFP-14` | `#840` | `P1` | `implementation` | - | `done / locally-accepted` | Implement core.whitespace incomplete-line rule for diff --ws-error-highlight and --check (t4015#106 / #840) |
| `DFP-15` | `#841` | `P1` | `implementation` | - | `done / locally-accepted` | Complete --color-moved blocks, dimmed-zebra, diff.colorMoved config, and MIN_ALNUM_COUNT rewind (#841) |
| `DFP-16` | `#846` | `P1` | `implementation` | DFP-09 | `done / locally-accepted` | Accumulate repeated --dirstat flags left-to-right and align --dirstat with -M and -C -C (t4047 / #846) |
| `DFP-17` | `#847` | `P2` | `verify_and_test` | DFP-09, DFP-16 | `done / locally-accepted` | Verify and test attached -X<param> dirstat options with -M and -C -C (t4047#7/#11/#15 / #847) |
| `DFP-18` | `#849` | `P0` | `implementation` | - | `done / locally-accepted` | Auto-route outside-repo two-path libra diff to --no-index and honor GIT_CEILING_DIRECTORIES (#849) |
| `DFP-19` | `#850` | `P1` | `verify_and_test` | DFP-18 | `done / locally-accepted` | Verify and test outside-repo diff --quiet --ignore-all-space under GIT_CEILING_DIRECTORIES (t4035#21 / #850) |
| `DFP-20` | `#853` | `P1` | `implementation` | - | `done / locally-accepted` | Fix rm -f on tracked file replaced by directory to complete diff -I t4013#216 (#853) |
| `DFP-21` | `#855` | `P1` | `implementation` | - | `done / locally-accepted` | Add --[no-]indent-heuristic to blame, diff-tree, and diff-index (t4061#10/#12/#16/#18/#22 / #855) |
| `DFP-22` | `#856` | `P1` | `implementation` | - | `done / locally-accepted` | Support applying non-rename cross-path --no-index patches (a/pre -> b/post) in libra apply (t4065#5 / #856) |
| `DFP-23` | `#859` | `P1` | `implementation` | - | `done / locally-accepted` | Pass live worktree path to GIT_EXTERNAL_DIFF and verify typechange & --output (t4020#5/#6 / #859) |
| `DFP-24` | `#886` | `P1` | `implementation` | - | `done / locally-accepted` | Fold long From: (and general) headers at 78 columns under --no-encode-email-headers (TC-1469 / #886) |
| `DFP-25` | `#891` | `P1` | `implementation` | - | `done / locally-accepted` | Implement format-patch --description-file <path> cover-letter composition (TC-1504 / #891) |
| `DFP-26` | `#905` | `P1` | `implementation` | - | `done / locally-accepted` | Emit diffstat --summary lines (rename/create/delete/mode) in format-patch cover letters and patches (#905) |
| `DFP-27` | `#906` | `P1` | `implementation` | - | `done / locally-accepted` | Align invalid format.coverFromDescription and --cover-from-description exit code to 128 and Git diagnostic (#906) |
| `DFP-28` | `#913` | `P1` | `implementation` | - | `done / locally-accepted` | Wire per-driver diff.<driver>.funcname/xfuncname into format-patch, show, and log -p (#913) |

## 任务卡明细

### [DFP-01] Issue #529: Close format-patch #529 residuals (--base in rev list, --all, hunk headers, exit 128, am rerere/--empty/--abort, FP-12/TC-0072 audit)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `format-patch` `--base` in rev list exit 128, option-conflict exit 128, `--all` unhidden across SQLite/Redb, root `@@ -0,0 +1 @@` canonicalization; `rerere` native `.libra/rr-cache` + auto-update/auto-clear; `am` empty-input exit 128, `--empty` validation, `am -3` `rerere` integration, dirty-index abort parity `TC-0109`, Git-parity `am --abort` after local commit `TC-0108`, two-way index clean preserving stat info / blocking dir / unrelated dirty files `t4151#17..20`, stray `.libra/rebase-apply` cleanup `TC-0106`; SQLite + pure-Redb green) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `DFP-24`, `DFP-25`, `DFP-26`, `DFP-27`, `DFP-28`
- **基线现状（`bf950be`）**：18/19 cards in `issues/529.md` and 64/64 cards in `plan-20261117-format-patch.md` are marked done, covering `-k`, `--rfc`, `--no-numbered`, `-<n>`, `--no-base`, `--commit-list-format`, `-M`, `--numstat`, `--output`, and `--no-cover-letter`. Still missing on `bf950be`: (1) `src/command/format_patch.rs:2122-2145` (`build_base_block`) omits the `commits.iter().any(|c| c.id == base)` check for explicit `--base=<commit>`, emitting the wrong ancestor error; (2) `src/command/log.rs:6855-6866` (`generate_diff_with_options`, used by root commits at `format_patch.rs:3385`) never calls `diff::canonicalize_hunk_headers`, leaving `@@ -1,0 +1,1 @@`; (3) conflict checks in `format_patch.rs:785-830, 939-960` still exit 129 (`LBR-CLI-002`) instead of Git's 128; (4) `--all` returns `LBR-UNSUPPORTED-001` at `format_patch.rs:968-974`; (5) `src/command/am.rs` has zero `rerere`/`MERGE_RR` integration, zero `--empty`/`--allow-empty` support, refuses `--abort` after local commits with exit 128 (`am.rs:1262-1273`), and runs unconditional `reset_hard` on `--abort` (`am.rs:1284`); (6) `FP-12` 27-TC rerun, `FIX-FP-AM` AC #8 (TC-0072), and `CLOSE-529` remain pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 6 & Comment #6: explicit `format-patch --base=<commit>` when base commit is in revision list emits wrong message (`base commit should be the ancestor of revision list` instead of `base commit shouldn't be in revision list`).
  - Body AC #2 & `DEFER-FP-01`: root/log-backed empty-old-side hunk header `@@ -1,0 +1,1 @@` instead of Git's `@@ -0,0 +1 @@`.
  - Body AC #2 & `DEFER-FP-02` / `DEFER-FPG-03`: patch and cover-letter diffstat formatting and `--summary` lines (`rename ... (100%)`, `create mode ...`) — coordinated via dependency on DFP-26.
  - Body AC #2 & `ADR-FP-04` / `DEFER-FPG-04`: `format-patch` conflict exit code 129 (`LBR-CLI-002`) vs Git exit 128.
  - Comment #9: `format-patch --stdout --all` returns `LBR-UNSUPPORTED-001` refusal.
  - Body AC #4, Comment #12, `DEP-FP-07`, `FIX-FP-AM` AC #8, `FP-12`, `CLOSE-529`: pending 27-TC dual-track rerun and TC-0072 (`t4150-am.sh#39`) live assertion proof.
  - Comment #13: TC-0076 (`t4150-am.sh#70`) `am -3` with `rerere` integration missing in `src/command/am.rs`.
  - Comment #14 & `DEFER-AM-01`: TC-0078 (`t4150-am.sh#87`) `am --empty` / `--allow-empty` deferred/unimplemented (`CLOSE-547`/`FINAL-547` pending).
  - Comments #17 & #18 & `DEP-FP-12`: TC-0096 (`t4151#3`) & TC-0107 (`t4151#4`) `.git/MERGE_RR` vs native `.libra/MERGE_RR` layout decision and `am` session cleanup audit pending in `FP-12`.
  - Comment #19: TC-0108 (`t4151-am-abort.sh#10`) `am --abort` after local commit refuses exit 128 (`RepoStateInvalid`) instead of clearing session exit 0 while keeping local commits intact.
  - Comment #20: TC-0109 (`t4151-am-abort.sh#11`) `am --abort` runs `reset_hard` instead of preserving pre-existing dirty index intact.
  - Pending cross-plan closeout gates noted in audit: `issues/555.md#DTR-05/CLOSE-555` (handled by DFP-03) and `issues/557.md#CO-17`.
- **目标文件与锚点**：
  - `src/command/format_patch.rs:785-835,935-975,2105-2150,3350-3388`
  - `src/command/log.rs:6850-6870`
  - `src/command/am.rs:95-160,650-720,1245-1310`
  - `src/command/rerere.rs`
  - `tests/command/format_patch_test.rs`
  - `tests/command/am_test.rs`
  - `COMPATIBILITY.md:215,257`
  - `docs/commands/format-patch.md`
  - `docs/commands/zh-CN/format-patch.md`
  - `docs/commands/am.md`
  - `docs/commands/zh-CN/am.md`
- **实施步骤**：
  1. In `src/command/format_patch.rs:2122-2145` (`build_base_block`), add `if commits.iter().any(|c| c.id == base)` before the `reach_parent` ancestor check so explicit `--base=<commit>` in the revision list exits 128 with `fatal: base commit shouldn't be in revision list` (matching `auto_base_commit:2097-2101`).
  2. In `src/command/log.rs:6852-6866` (`generate_diff_with_options`), apply `crate::command::diff::canonicalize_hunk_headers` to `item.data` before attaching function context so root-commit `format-patch` output emits `@@ -0,0 +1 @@` rather than `@@ -1,0 +1,1 @@`.
  3. In `src/command/format_patch.rs:785-830` and `939-960`, attach `.with_exit_code(128)` to Git-fatal usage/option conflict errors (`-k` conflicts, `--stdout`/`--output`/`--output-directory` conflicts, `--interdiff` with `--no-cover-letter`/`format.coverLetter=no`) and update existing tests expecting 129.
  4. Replace the `args.all_refs` refusal at `src/command/format_patch.rs:968-974` by loading all repository branches/tags/refs via the storage-agnostic ref API (`Branch::list_branches` / `Tag::list` / `Head`, working on both SQLite and pure-Redb) as positive revision tips for `format-patch --all`.
  5. In `src/command/am.rs`, add `--empty=<stop|drop|keep>` and `--allow-empty` to `AmArgs`, implement Git-exact empty-patch/empty-input behavior (`Patch format detection failed.`, `Patch is empty.`, `error: invalid value for '--empty': ...`, `--allow-empty` refusal when index has unmerged/conflict state), and wire `src/command/rerere.rs` conflict recording/resolution + `.libra/MERGE_RR` cleanup on `--continue`/`--skip`/`--abort`.
  6. In `src/command/am.rs:1250-1289` (`abort_am`), match Git when `current_head != expected_head` (clear the `am` session with exit 0 while keeping local commits intact instead of returning `RepoStateInvalid`), and replace unconditional `reset_hard` with a two-way tree/index checkout from `expected_head` to `head_orig` that preserves unrelated pre-existing dirty index/worktree entries (also relax the `am` startup gate to allow unrelated staged changes when they do not collide with patch targets).
  7. Add unit and integration tests in `tests/command/format_patch_test.rs` and `tests/command/am_test.rs` for every scenario above; execute the `FP-12` 27-TC dual-track verification (confirming TC-0072 `t4150#39` PASS and native `.libra/MERGE_RR` cleanup for TC-0096/0107); update `COMPATIBILITY.md:215,257`, `docs/commands/{format-patch,am}.md`, `docs/commands/zh-CN/{format-patch,am}.md`, `docs/development/commands/{format-patch,am}.md`, and sync `../libra-backend` via `sync-libra-command-docs.py --write --only format-patch am`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra format-patch --base=<commit>` checks whether `<commit>` is inside the selected revision list before the ancestor check and exits 128 with `fatal: base commit shouldn't be in revision list` (matching `--base=auto` and Git; Body Scenario 6 & Comment #6).
  - [x] AC2: Root-commit and `log::generate_diff_with_options`-backed `format-patch` output canonicalizes empty-old-side hunk headers to `@@ -0,0 +1 @@` (never `@@ -1,0 +1,1 @@`; closes `DEFER-FP-01`).
  - [x] AC3: `format-patch` option conflicts (`-k` with `-n`/`--rfc`/`--subject-prefix`, `--stdout` with `--output`/`-o`, `--output` with `-o`, `--no-cover-letter`/`format.coverLetter=no` with `--interdiff`) exit 128 (closing `ADR-FP-04`/`DEFER-FPG-04` for Body AC #2).
  - [x] AC4: `libra format-patch --stdout --all` enumerates all repository refs as revision tips and emits the series with exit 0 (resolving Comment #9).
  - [x] AC5: `libra am -3` integrates `rerere` (`src/command/rerere.rs`) for conflict recording/reuse and cleans `.libra/MERGE_RR` on `--skip`/`--abort`/`--continue` (Comment #13 TC-0076 / `t4150#70`, Comments #17-#18 TC-0096/0107 / `t4151#3,#4`, `DEP-FP-12`).
  - [x] AC6: `libra am` accepts `--empty=<stop|drop|keep>` and `--allow-empty` with Git-compatible diagnostics (`Patch is empty.`, `Patch format detection failed.`, invalid `--empty` value) (Comment #14 TC-0078 / `t4150#87`, `DEFER-AM-01`).
  - [x] AC7: `libra am --abort` after local commits succeeds (exit 0), clears the `am` session, and leaves HEAD and local commits intact (Comment #19 TC-0108 / `t4151#10`); `libra am --abort` with pre-existing dirty index entries preserves unrelated dirty index/worktree files (Comment #20 TC-0109 / `t4151#11`).
  - [x] AC8: Dual-track `FP-12` rerun & `FIX-FP-AM` AC #8 pass TC-0072 (`t4150#39`) and all 27 referenced upstream TCs (`DEP-FP-07`), with `COMPATIBILITY.md`, `docs/commands/{format-patch,am}.md` (EN + zh-CN), and `../libra-backend` synced and passing both SQLite and pure-Redb nextest suites.
- **验证命令**：
  - `cargo nextest run --test command_test format_patch_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test format_patch_test`
  - `cargo nextest run --test command_test am_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test am_test`
  - `cargo nextest run --test compat_format_patch_flag_surface --test compat_format_patch_mail_roundtrip --test compat_mail_am_basic --test compat_matrix_alignment`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-02] Issue #544: Close diff-files #544 residuals (apply --whitespace=error & t4124 rules, DEFER-DFF-02 option audit, DFF-03 closeout)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `DFP-05`
- **基线现状（`bf950be`）**：`DFF-01` (bare paths for `diff-files -p target`, TC-3086..3090), `DFF-02` (`-p`/`-s`/`--no-patch`/`--raw`), `DFF-04` (`--patch-with-raw`, `--no-ext-diff`, stat-dirty double-LF), and `DIFF-05/05B/05C` (9 `diff-files` stat/summary formats) are landed on `bf950be`. Still missing: (1) `src/command/apply.rs:1659-1680` only implements `WhitespaceMode::Default` and `WhitespaceMode::Fix` — `--whitespace=error`, `error-all`, `warn`, `nowarn`, and `strip` (`DEFER-AP-02` / `DEFER-DFF-01`) are unimplemented, blocking Body Scenario 1, Comments #1, #3, and Comment #5 (TC-3086..3090 downstream `apply --whitespace=error`/`--check`); (2) the 4 unenumerated 0.23.49 `diff-files` option rejections (`DEFER-DFF-02`) and audit card `DFF-03` remain unresolved.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 1 & `DEFER-DFF-01` / `DEFER-AP-02`: `error: 1 line adds whitespace errors.` (7 upstream cases; `libra apply --whitespace=error` unimplemented).
  - Body & `DEFER-DFF-02`: 4 additional single-case `diff-files` option rejections not enumerated in the 0.23.49 body.
  - Comment #1: `error: 1 line adds whitespace errors.` / `incomplete line corrected at the end (not an error)` (`t4124-apply-ws-rule.sh`).
  - Comment #3: `incomplete context line (not an error)` (`t4124-apply-ws-rule.sh`).
  - Comment #5: TC-3086..3090 (`t4124-apply-ws-rule.sh#81..#85`) downstream `apply --whitespace=error` / `--check` verification after `diff-files -p target`.
  - Historical incomplete card: `issues/544.md#DFF-03` (audit/closeout pending).
- **目标文件与锚点**：
  - `src/command/apply.rs:1650-1760`
  - `src/command/diff_plumbing.rs:164-247,1280-1370`
  - `src/command/diff/options.rs:51-120`
  - `tests/command/apply_test.rs`
  - `tests/command/diff_plumbing_test.rs`
  - `COMPATIBILITY.md:214,263`
  - `docs/commands/apply.md`
  - `docs/commands/zh-CN/apply.md`
  - `docs/commands/diff-files.md`
  - `docs/commands/zh-CN/diff-files.md`
- **实施步骤**：
  1. In `src/command/apply.rs:1650-1750` and `ApplyArgs`, extend `WhitespaceMode` to support `Nowarn`, `Warn`, `Fix`, `Error`, `ErrorAll`, and `Strip` (alias for `Fix`), reusing the shared `WhitespaceRule` parser (`src/command/diff/options.rs:51-120`, reading `core.whitespace` via storage-agnostic `ConfigKv` and `.gitattributes`) so SQLite and pure-Redb behave identically.
  2. Implement added-line whitespace inspection in `src/command/apply.rs` before mutating the worktree/index: emit per-line `<patch>:<line>: <rule>` warnings for `warn`/`error`/`error-all`, abort with `error: <N> line(s) add(s) whitespace errors.` under `error`/`error-all` (exit 128), and ensure `\ No newline at end of file` on context lines or corrected EOF lines never triggers false whitespace errors (`t4124-apply-ws-rule.sh`).
  3. Audit the 4 unenumerated 0.23.49 `diff-files` single-case option rejections (`DEFER-DFF-02`, e.g., `--cc`/`-c`, `-B`, `-M`/`-C`, `-q`, `-z`, `--check`, `-U<n>`, `--ignore-space-*`, `--color`) against `DiffFilesArgs` in `src/command/diff_plumbing.rs:164-247`; wire commonly-used `diff` pass-through flags (`-z`, `-U<n>`, `--check`, `--ignore-space-*`, `--no-ext-diff`, `--full-index`) into `DiffFilesArgs` -> `run_via_diff` and document any intentionally declined options in `COMPATIBILITY.md:263`.
  4. Add end-to-end tests in `tests/command/apply_test.rs` and `tests/command/diff_plumbing_test.rs` covering `t4124#81..#85` (`diff-files -p target | apply --whitespace=error`/`--check`), incomplete context/EOF lines, and `DFF-03` closeout checks.
  5. Update `COMPATIBILITY.md:214,263`, `docs/commands/{apply,diff-files}.md`, `docs/commands/zh-CN/{apply,diff-files}.md`, `docs/development/commands/{apply,diff-files}.md`, and sync `../libra-backend` (`--only apply diff-files`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra apply` accepts `--whitespace=<nowarn|warn|fix|error|error-all|strip>` with Git-compatible checking of `blank-at-eol`, `space-before-tab`, `indent-with-non-tab`, `tab-in-indent`, `blank-at-eof`, `cr-at-eol` (honoring `core.whitespace` and `.gitattributes`).
  - [x] AC2: `libra apply --whitespace=error` rejects patches introducing whitespace errors with `error: N line(s) add(s) whitespace errors.` (exit 128) and leaves index/worktree untouched; incomplete context lines and corrected incomplete EOF lines (`\ No newline at end of file`) are NOT falsely flagged as whitespace errors (`t4124-apply-ws-rule.sh`, Body Scenario 1, Comments #1 & #3).
  - [x] AC3: Downstream `t4124-apply-ws-rule.sh` #81-#85 (TC-3086..3090, Comment #5) pass end-to-end: `libra diff-files -p target` generates the patch and `libra apply --whitespace=error` / `--check` validates it identically to Git.
  - [x] AC4: All 4 previously unenumerated 0.23.49 `diff-files` option rejections (`DEFER-DFF-02`) are audited from the upstream t4000/t4124/t201x matrix and either implemented in `DiffFilesArgs` or explicitly documented as unsupported in `COMPATIBILITY.md:263` (`DFF-03` closeout satisfied).
  - [x] AC5: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md`, `docs/commands/{diff-files,apply}.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_plumbing_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_plumbing_test`
  - `cargo nextest run --test command_test apply_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test apply_test`
  - `cargo nextest run --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-03] Issue #555: Close diff-tree #555 residuals (DEFER-DTR-05 options, D-layout .libra decisions, t4103/t4150 verification & DTR-05/CLOSE-555)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — full `DEFER-DTR-05` `diff-tree` plumbing flags `--stdin` 16 MiB bounded, `-m`, `--first-parent`, `--diff-merges`, `--always`, `--abbrev`/`--no-abbrev`, `--binary`, `--no-prefix`/`--src-prefix`/`--dst-prefix`, `--numstat`/`--shortstat`/`--summary`/`--compact-summary`/`--patch-with-raw`/`--patch-with-stat`, `-U`, `-R`, `--diff-filter`, `--no-ext-diff`, `--no-renames`, `--check`, `-a`/`--text`, native `.libra/rr-cache` & `.libra/rebase-apply` D-layout codified, `t4103`/`t4150` verified; SQLite + pure-Redb green; **closes `DFP` 28/28 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `DFP-08`, `DFP-01`
- **基线现状（`bf950be`）**：`DTR-01..DTR-04` (single-commit rendering, `-s`, `--no-commit-id`, `--stat -p`, `--full-index`) are landed in `src/command/diff_plumbing.rs:47-123`. Still missing on `bf950be`: (1) `-c`/`--cc` in `DiffTreeArgs:87-88` is only a spelling placeholder — `--combined-all-paths`, `-c --raw`, `-z`, funny names, and combined merge rendering are unimplemented (`DEFER-DTR-01`/`DEFER-DIFF-03`, implemented in DFP-08); (2) 3 unenumerated 0.23.49 `diff-tree` option rejections remain unmapped (`DEFER-DTR-05`); (3) `.git/rebase-apply` and `.git/rr-cache` D-layout decisions (`DEFER-DTR-04`/`DEFER-AM-02`, Comments #8/#9/#12/#13/#14/#15) and `am --abort` stray-state cleanup (Comment #14 TC-0106) are unresolved; (4) `DTR-05` audit and `CLOSE-555` gate (including Comment #21 `t4103` binary apply cascade TC-3096..3097) are pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 2, Comment #2, `DEFER-DTR-01`, `DEFER-DIFF-03`: `--combined-all-paths`, `-c --raw`, `-z`, funny/special names, and combined merge rendering (implemented in DFP-08, verified here for #555).
  - Body & `DEFER-DTR-05`: 3 additional single-case `diff-tree` option rejections not enumerated in the 0.23.49 body.
  - Comments #8, #9, #12, #13, #14, #15 & `DEFER-DTR-04` / `DEFER-AM-02`: TC-0075/0076/0099/0100/0106/0112 `.git/rebase-apply` and `.git/rr-cache` layout decisions and native `.libra/` parity.
  - Comments #16..#20 (TC-0113..0117): `t4150#77-#80/#86` `am --empty`/`--allow-empty` cascade verification (unblocked by DFP-01).
  - Comment #21: TC-3096..3097 (`t4103-apply-binary.sh#3/#22`) cascade from `diff-tree --full-index` setup generating `B0.diff` for `apply --stat -p0` / `-p0 --index`.
  - Historical incomplete cards: `issues/555.md#DTR-05` (pending) and `issues/555.md#CLOSE-555` (pending).
- **目标文件与锚点**：
  - `src/command/diff_plumbing.rs:47-123,510-760`
  - `src/command/am.rs:1245-1315`
  - `tests/command/diff_plumbing_test.rs`
  - `tests/command/am_test.rs`
  - `tests/command/apply_test.rs`
  - `COMPATIBILITY.md:215,261`
  - `docs/commands/diff-tree.md`
  - `docs/commands/zh-CN/diff-tree.md`
- **实施步骤**：
  1. Verify DFP-08's `diff-tree -c`/`--cc`/`--combined-all-paths`/`--raw`/`-z`/funny-name implementation covers Body Scenario 2 and Comment #2 (`t4038#21/#24/#25`).
  2. Audit the 3 unenumerated 0.23.49 `diff-tree` single-case option rejections (`DEFER-DTR-05`) and wire missing standard plumbing flags into `DiffTreeArgs` (`src/command/diff_plumbing.rs:47-123`, including `--stdin`, `-m`, `--first-parent`, `--abbrev`, `-z`, `--binary`) so `diff-tree` handles `t4103-apply-binary.sh` setup (`--full-index --binary`) and `t4038`/`t4150` invocations cleanly on both SQLite and pure-Redb.
  3. Codify the D-layout resolution (`DEFER-DTR-04`/`DEFER-AM-02`) in `COMPATIBILITY.md:215,261`: Libra uses `.libra/` (never `.git/rebase-apply` or `.git/rr-cache`); ensure `am --abort` cleanly removes any stray `.libra/rebase-apply` directory when present (Libra-native mirror of Comment #14 TC-0106 / `t4150#49`) and `am -3` uses `.libra/rr-cache` (from DFP-01, Comment #9 TC-0076 / `t4150#70`).
  4. Add comprehensive end-to-end integration tests in `tests/command/diff_plumbing_test.rs`, `tests/command/am_test.rs`, and `tests/command/apply_test.rs` covering `t4150` setup + TC-0070..0078, TC-0099..0100, TC-0106, TC-0112..0117, and `t4103#3/#22` (TC-3096..3097: `diff-tree --full-index` + `apply --stat -p0` / `-p0 --index`).
  5. Execute `DTR-05` / `CLOSE-555` audit checks, update `COMPATIBILITY.md:261`, `docs/commands/diff-tree.md`, `docs/commands/zh-CN/diff-tree.md`, `docs/development/commands/diff-tree.md`, and sync `../libra-backend` (`--only diff-tree`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff-tree -c`, `--cc`, `--combined-all-paths`, `--raw`, `-z`, and funny/special filenames emit Git-exact combined raw output (Body Scenario 2 & Comment #2, closing `DEFER-DTR-01`/`DEFER-DIFF-03` via DFP-08).
  - [x] AC2: All 3 previously unenumerated 0.23.49 `diff-tree` single-case option rejections (`DEFER-DTR-05`, e.g., `--stdin`, `-z`, `--combined-all-paths`, `--abbrev`, `-m`, `--first-parent`) are audited, implemented where standard plumbing, or explicitly classified in `COMPATIBILITY.md:261`.
  - [x] AC3: D-layout policy for `.git/rebase-apply` (Comments #8, #12, #13, #14, #15: TC-0075/0099/0100/0106/0112) and `.git/rr-cache` (Comment #9: TC-0076) is formally codified (`DEFER-DTR-04`/`DEFER-AM-02`): Libra's native `.libra/` state paths (`sequence_state` / `.libra/rr-cache` / stray-dir cleanup on `am --abort`) are documented in `COMPATIBILITY.md` and verified with Libra-native equivalence tests (no `.git` shim).
  - [x] AC4: All 21 comment scenarios — `t4150-am.sh` setup + TC-0070..0078, TC-0099..0100, TC-0106, TC-0112..0117, and `t4103-apply-binary.sh` #3/#22 (TC-3096..3097, Comment #21) — are verified passing in `DTR-05` / `CLOSE-555` closeout.
  - [x] AC5: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md`, `docs/commands/diff-tree.md` (EN + zh-CN), `docs/development/commands/diff-tree.md`, and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_plumbing_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_plumbing_test`
  - `cargo nextest run --test command_test am_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test am_test`
  - `cargo nextest run --test command_test apply_test`
  - `cargo nextest run --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-04] Issue #785: Complete diff -B/--break-rewrites binary rewrite, --summary rewrite line, explicit thresholds, and commit summary parity (#785)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-14` implemented bare `-B`/`--break-rewrites` for text files in `src/command/diff/compare.rs:715-749, 2033-2055` and `src/command/diff.rs:6747-6825`. Still missing on `bf950be`: (1) `src/command/diff.rs:1021-1031` rejects explicit `-B<n>[/<m>]` thresholds (`DEFER-DIFF-10`); (2) `build_rewrite_entry` (`diff.rs:6747-6825`) treats binary rewrites as lossy UTF-8 text and `apply_binary_detection` (`diff.rs:7369-7445`) skips rewrite entries without a NUL raw-diff signal or discards rewrite metadata; (3) `DiffFileStat` lacks a `rewrite_dissimilarity: Option<u32>` field and `summary_line` (`src/command/diff/render.rs:621-667`) never emits ` rewrite <file> (<N>%)` (blocking Comments #1-#2); (4) `src/command/commit.rs:5461-5474` prints `1 file changed (new: 0, modified: 1, deleted: 0)` instead of Git's `1 file changed, X insertions(+), Y deletions(-)` diffstat total (`DEFER-DIFF-05`, blocking Body AC #2 / `t7524#2`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #2 & `DEFER-DIFF-05`: `commit` summary must ignore rewrites and report `1 file changed, ...` matching plain `diff --stat` total (`t/t7524-commit-summary.sh#2` / TC-0920).
  - `DEFER-DIFF-10`: explicit `-B<n>[/<m>]` / `--break-rewrites=<n>[/<m>]` thresholds currently rejected at `src/command/diff.rs:1021-1031`.
  - Comment #1: TC-1083 (`t/t4031-diff-rewrite-binary.sh#5`) `diff -B --numstat --summary` emitting `-\t-\t` and ` rewrite file`.
  - Comment #2: TC-1135 (`t/t4031-diff-rewrite-binary.sh#6`) `diff -B --stat --summary` emitting `Bin`, `0 insertions...0 deletions`, and ` rewrite file`.
  - Comment #3: TC-1185 (`t/t4031-diff-rewrite-binary.sh#4`) `diff -B --binary` emitting `dissimilarity index` and `GIT binary patch`.
- **目标文件与锚点**：
  - `src/command/diff.rs:345-355,680-715,1020-1032,6743-6830,7338-7452`
  - `src/command/diff/compare.rs:708-750,1731-2068`
  - `src/command/diff/render.rs:612-668,1055-1276`
  - `src/command/commit.rs:1120-1195,5415-5476`
  - `tests/command/diff_test.rs`
  - `tests/command/commit_test.rs`
  - `COMPATIBILITY.md:241,260`
  - `docs/commands/diff.md`
  - `docs/commands/zh-CN/diff.md`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
- **实施步骤**：
  1. Parse explicit `-B[<n>][/<m>]` / `--break-rewrites[=<n>[/<m>]]` thresholds in `src/command/diff/options.rs` (removing the refusal at `src/command/diff.rs:1021-1031`) and pass `(break_score, merge_score)` into `apply_break_and_rename_detection` (`src/command/diff/compare.rs:1731-2068`).
  2. Add `pub(crate) rewrite_dissimilarity: Option<u32>` to `DiffFileStat` (`src/command/diff.rs:680-715`); populate it in `build_rewrite_entry` (`diff.rs:6747-6825`) and preserve `dissimilarity index <N>%` in the header when `apply_binary_detection` (`diff.rs:7317-7452`) detects binary old/new bytes on a rewrite entry (include `file.rewrite_dissimilarity.is_some()` in the byte-scan branch at `diff.rs:7369`), emitting `GIT binary patch` with `--binary` and setting `file.binary = Some(...)`, `insertions = 0`, `deletions = 0`.
  3. In `src/command/diff/render.rs:621-667` (`summary_line`), emit ` rewrite {} ({}%)` whenever `file.rewrite_dissimilarity` is `Some(pct)` (appending any mode-change line if modes differ), and ensure `--stat --summary` and `--numstat --summary` both append `format_diff_summary` output.
  4. In `src/command/commit.rs:1120-1195` and `5461-5474`, compute Git-compatible insertions/deletions diffstat summary (with rewrites disabled, matching `git commit` / `t7524-commit-summary.sh#2`) and render `format_stat_summary_line` (` 1 file changed, N insertions(+), M deletions(-)`) in human commit output while preserving existing JSON fields and verifying existing `commit_test` assertions (update any tests asserting the legacy `(new: ..., modified: ..., deleted: ...)` string if needed, or verify compatibility).
  5. Add regression tests in `tests/command/diff_test.rs` (`t4031#4,#5,#6`: `-B --binary`, `-B --numstat --summary`, `-B --stat --summary`, explicit `-B50%/60%`) and `tests/command/commit_test.rs` (`t7524#2`: `diff --stat` vs `diff --stat --break-rewrites` vs `commit` summary), and sync `COMPATIBILITY.md:241,260`, `docs/commands/{diff,commit}.md` (EN + zh-CN), and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff` accepts both bare `-B`/`--break-rewrites` and explicit thresholds `-B<n>[/<m>]` / `--break-rewrites=<n>[/<m>]` (percentage or raw score, matching Git's `diffcore-break` defaults 50%/60%; closes `DEFER-DIFF-10`).
  - [x] AC2: `libra diff -B --binary` on a rewritten binary file emits BOTH `dissimilarity index <N>%` and `GIT binary patch` (Comment #3 TC-1185 / `t4031-diff-rewrite-binary.sh#4`).
  - [x] AC3: `libra diff -B --numstat --summary` on a rewritten binary file emits `-\t-\t<file>` and ` rewrite <file> (<N>%)` (Comment #1 TC-1083 / `t4031-diff-rewrite-binary.sh#5`).
  - [x] AC4: `libra diff -B --stat --summary` on a rewritten binary file emits `Bin`, `0 insertions(+), 0 deletions(-)`, and ` rewrite <file> (<N>%)` (Comment #2 TC-1135 / `t4031-diff-rewrite-binary.sh#6`).
  - [x] AC5: `libra commit` prints Git-compatible diffstat total (`1 file changed, ...`) ignoring rewrites so `grep "1 file"` matches `libra diff --stat` total (Body AC #2 TC-0920 / `t7524-commit-summary.sh#2`; closes `DEFER-DIFF-05`).
  - [x] AC6: All new/existing diff & commit tests pass on both SQLite and pure-Redb, with `COMPATIBILITY.md:241,260`, `docs/commands/{diff,commit}.md` (EN + zh-CN), and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::break_rewrites`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::break_rewrites`
  - `cargo nextest run --test command_test commit_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test commit_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-05] Issue #806: Fix diff-files -s/--no-patch clearing all prior format flags before trailing -p (TC-1063 / #806)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (TC-1062: `diff-files --no-patch --$format`) is implemented via `DIFF-04/05/05B/05C` in `src/command/diff_plumbing.rs:164-337`. Still broken on `bf950be`: in `DiffFilesArgs:185-232`, `no_patch` (`-s`/`--no-patch`) only lists `overrides_with_all = ["patch", "patch_with_raw", "patch_with_stat", "raw", "no_patch"]` and does NOT clear `stat`, `numstat`, `shortstat`, `summary`, `compact_summary`, `dirstat`, `cumulative`, or `dirstat_by_file` (nor do those flags override `no_patch` symmetrically), so `diff-files --$format -s -p` still enters the `has_stat_summary` branches in `push_output_mode:272-337` and outputs the prior format instead of patch (Comment #1 TC-1063).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1: TC-1063 (`t/t4000-diff-format.sh#10/#13/#16/#19/#22/#25/#28/#31/#34/#37/#40`) `diff-files --$format -s -p` must clear all prior format flags (`stat`, `raw`, `numstat`, `shortstat`, `summary`, `dirstat`, `cumulative`, `dirstat-by-file`, `patch-with-raw`, `patch-with-stat`, `compact-summary`) and emit only patch output identical to `diff-files -p`.
- **目标文件与锚点**：
  - `src/command/diff_plumbing.rs:164-337,1280-1370`
  - `tests/command/diff_plumbing_test.rs`
  - `COMPATIBILITY.md:263`
  - `docs/commands/diff-files.md`
  - `docs/commands/zh-CN/diff-files.md`
- **实施步骤**：
  1. In `src/command/diff_plumbing.rs:164-247` (`DiffFilesArgs`), update clap `overrides_with_all` on `no_patch` (`-s`/`--no-patch`) to clear ALL 11 format flags (`patch`, `patch_with_raw`, `patch_with_stat`, `raw`, `stat`, `numstat`, `shortstat`, `summary`, `compact_summary`, `dirstat`, `cumulative`, `dirstat_by_file`, `no_patch`), and ensure every format flag overrides `no_patch` (and remove `conflicts_with = "stat"` on `dirstat_by_file` when `-s` resets it) so left-to-right CLI order matches Git's `DIFF_FORMAT_NO_OUTPUT` reset.
  2. Verify `push_output_mode` (`src/command/diff_plumbing.rs:272-337`) handles the cleared flag state cleanly for both `--no-patch --$format` (format active, `no_patch` cleared -> identical to `--$format`), `--$format -s` (all formats cleared, `no_patch` active -> empty output), and `--$format -s -p` (all prior formats cleared by `-s`, then `-p` active -> patch-only output identical to `diff-files -p`).
  3. Check whether `DiffArgs` (`src/command/diff.rs`) has the same `-s` clearing requirement when invoked directly or via `diff-tree`/`diff-index` and keep `diff-files` routing via `run_via_diff` consistent.
  4. Add table-driven integration tests in `tests/command/diff_plumbing_test.rs` iterating over all 11 formats for both `diff-files --no-patch --$format` == `diff-files --$format` (TC-1062) and `diff-files --$format -s -p` == `diff-files -p` (TC-1063), plus `--$format -s` empty output.
  5. Update `COMPATIBILITY.md:263`, `docs/commands/diff-files.md`, `docs/commands/zh-CN/diff-files.md`, and sync `../libra-backend` (`--only diff-files`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff-files --no-patch --$format` remains byte-identical to `libra diff-files --$format` for all 11 formats (`stat`, `raw`, `numstat`, `shortstat`, `summary`, `dirstat`, `cumulative`, `dirstat-by-file`, `patch-with-raw`, `patch-with-stat`, `compact-summary`; Body TC-1062 / `t4000#9-#19`).
  - [x] AC2: `libra diff-files --$format -s -p` clears EVERY prior format flag across all 11 formats and emits byte-identical output to `libra diff-files -p` (Comment #1 TC-1063 / `t4000#10/#13/#16/#19/#22/#25/#28/#31/#34/#37/#40`).
  - [x] AC3: `libra diff-files --$format -s` (with no trailing `-p`) suppresses all output (empty stdout, exit 0) for every format, and repeated `--raw` remains accepted.
  - [x] AC4: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md:263`, `docs/commands/diff-files.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_plumbing_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_plumbing_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-06] Issue #807: Verify and test diff --dirstat=0 --cumulative [-M] and --dirstat-by-file --cumulative [-M] (t4047#13/#24 / #807)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P2` | **Kind**: `verify_and_test` | **Depends on**: `DFP-16`
- **基线现状（`bf950be`）**：Implementation for Body (`DIFF-06`) and `--cumulative` composition (`src/command/diff.rs:315-378, 1048-1064`, merging `--dirstat=0 --cumulative` into `0,cumulative` and `--dirstat-by-file --cumulative` into `files,cumulative`) is ALREADY landed on `bf950be`. Only explicit verification and regression test coverage for Comment #1 (TC-1222 / `t4047#13`: `--dirstat=0 --cumulative [-M] HEAD^..HEAD`) and Comment #2 (TC-1229 / `t4047#24`: `--dirstat-by-file --cumulative [-M] HEAD^..HEAD`) are missing (depending on DFP-16 for full `-M` / repeated-dirstat parity).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1: TC-1222 (`t/t4047-diff-dirstat.sh#13`) `diff --dirstat=0 --cumulative HEAD^..HEAD` and `diff --dirstat=0 --cumulative -M HEAD^..HEAD` have no explicit completed task card or test verification.
  - Comment #2: TC-1229 (`t/t4047-diff-dirstat.sh#24`) `diff --dirstat-by-file --cumulative HEAD^..HEAD` and `diff --dirstat-by-file --cumulative -M HEAD^..HEAD` have no explicit completed task card or test verification.
- **目标文件与锚点**：
  - `src/command/diff.rs:315-378,1048-1064`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
- **实施步骤**：
  1. Verify `src/command/diff.rs:1048-1064` handles `--dirstat=0 --cumulative [-M]` and `--dirstat-by-file --cumulative [-M]` (including reversed option order `--cumulative --dirstat=0` / `--cumulative --dirstat-by-file`) identically to Git; fix any ordering edge case if uncovered during verification.
  2. Add regression tests in `tests/command/diff_test.rs` mirroring `t/t4047-diff-dirstat.sh#13` (TC-1222: `--dirstat=0 --cumulative` with and without `-M`) and `t/t4047-diff-dirstat.sh#24` (TC-1229: `--dirstat-by-file --cumulative` with and without `-M`) against the `t4047` directory fixture, plus verify Body `t4000#29-#39` coverage.
  3. Verify `COMPATIBILITY.md:260` and `docs/commands/diff.md` accurately document `--cumulative` and `--dirstat-by-file` composition; update only if any doc text is out of sync.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff --dirstat=0 --cumulative HEAD^..HEAD` and `libra diff --dirstat=0 --cumulative -M HEAD^..HEAD` emit Git-exact cumulative dirstat rows matching `t/t4047-diff-dirstat.sh#13` (Comment #1 / TC-1222).
  - [x] AC2: `libra diff --dirstat-by-file --cumulative HEAD^..HEAD` and `libra diff --dirstat-by-file --cumulative -M HEAD^..HEAD` emit Git-exact file-counted cumulative dirstat rows matching `t/t4047-diff-dirstat.sh#24` (Comment #2 / TC-1229).
  - [x] AC3: `libra diff --no-patch --$format` remains verified identical to `libra diff --$format` for all 11 formats including `--cumulative`, `--patch-with-raw`, and `--patch-with-stat` (Body / TC-1064 / `t4000#29-#39`).
  - [x] AC4: Both SQLite and pure-Redb nextest runs pass cleanly with zero regressions.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::dirstat`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::dirstat`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-07] Issue #809: Implement libra mktree plumbing and verify 4-tree & 40-tree diff --cc --raw (t4038#7-#9 / #809)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-13` implemented multi-revision `diff --cc --raw` in `src/command/diff.rs:4538-4587` and `src/command/diff/render.rs:696-721` (tested up to 4 parents using commits). Still missing on `bf950be`: (1) `libra mktree` does NOT exist anywhere in `src/cli.rs` or `src/command/` (`DEFER-DIFF-06`), blocking upstream `t4038#7/#8/#9` setup (Body AC #3); (2) 40-tree `diff --cc --raw` (`^::::...[^:]` 40 colons, Comment #1 TC-1073 / `t4038#9`) has no test verification or guarantee against arbitrary parent-count limits when tree OIDs (not commits) are passed directly to `diff --cc --raw`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC #3 & `DEFER-DIFF-06`: full upstream `t/t4038-diff-combined.sh#8` (TC-1072) depends on `mktree` setup (`#7`), which is unimplemented in `src/`.
  - Comment #1: TC-1073 (`t/t4038-diff-combined.sh#9`) forty-tree `diff --cc --raw` (`^::::...[^:]` 40 colons) has no dedicated test/card and depends on `mktree` (`DEFER-DIFF-06`).
  - `DEFER-DIFF-02`: ensure combined-diff argument/tree resolution handles raw tree OIDs cleanly alongside commits.
- **目标文件与锚点**：
  - `src/command/mktree.rs`
  - `src/command/mod.rs`
  - `src/cli.rs`
  - `src/command/diff.rs:4538-4587`
  - `src/command/diff/render.rs:693-725`
  - `tests/command/diff_test.rs`
  - `tests/command/mod.rs`
  - `COMPATIBILITY.md:260`
  - `docs/commands/mktree.md`
  - `docs/commands/zh-CN/mktree.md`
  - `docs/development/commands/mktree.md`
- **实施步骤**：
  1. Create `src/command/mktree.rs` implementing `MktreeArgs` (`-z`, `--missing`, `--batch`), `MKTREE_EXAMPLES`, and `execute_safe`: parse `ls-tree` stdin records (supporting quoted paths, NUL-terminated `-z`, `--batch` blank-line separation, tree/blob/commit modes, git-sorted tree entry ordering), validate object existence unless `--missing`, persist the `Tree` object via `save_object_to_storage` (honoring global `core.objectformat` SHA-1/SHA-256 and working identically on SQLite and pure-Redb), and emit the tree OID(s) (plus `--json` support).
  2. Register `Mktree` in `src/command/mod.rs` and `src/cli.rs` (including hash-kind preflight dispatch and root `after_help` Command Groups listing), and verify `diff --cc --raw` in `src/command/diff.rs` resolves bare tree OIDs (not only commits) cleanly for arbitrary N (4 and 40+ trees) without quadratic blowup or parent-count caps.
  3. Add integration tests in `tests/command/diff_test.rs` (and `tests/command/mktree_test.rs` registered in `tests/command/mod.rs`) reproducing `t4038-diff-combined.sh#7-#9`: build 40 trees via `libra mktree`, assert `libra diff --cc --raw` matches `^::::[^:]` (4 trees, TC-1072) and `^::::::::::::::::::::::::::::::::::::::::[^:]` (40 trees, TC-1073).
  4. Add `mktree` row to `COMPATIBILITY.md`, author `docs/commands/mktree.md`, `docs/commands/zh-CN/mktree.md`, and `docs/development/commands/mktree.md`, update `COMPATIBILITY.md:260` for `diff --cc --raw`, and sync `../libra-backend` (`--only mktree diff`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra mktree` plumbing subcommand is implemented (reading `ls-tree`-formatted entries `<mode> <type> <object>\t<path>` from stdin, supporting `--missing`, `--batch`, `-z`, C-quoted paths, SHA-1 & SHA-256 via global hash-kind preflight, writing tree object to storage, printing tree OID on stdout) and registered in `src/cli.rs` with `MKTREE_EXAMPLES` and root Command Groups entry (closes `DEFER-DIFF-06`).
  - [x] AC2: `libra diff --cc --raw <4 trees> <base_tree>` (using trees created by `libra mktree`) emits combined raw lines matching `^::::[^:]` (Body AC #3 TC-1072 / `t4038-diff-combined.sh#7-#8`).
  - [x] AC3: `libra diff --cc --raw <40 trees> <base_tree>` emits combined raw lines matching `^::::::::::::::::::::::::::::::::::::::::[^:]` (40 colons, Comment #1 TC-1073 / `t4038-diff-combined.sh#9`).
  - [x] AC4: `compat_matrix_alignment`, `compat_help_examples_banner`, `compat_command_docs_examples_section`, and both SQLite and pure-Redb nextest suites pass (`ER-13 T-1` due to `src/cli.rs` registration), with `COMPATIBILITY.md`, `docs/commands/mktree.md` (EN + zh-CN), `docs/development/commands/mktree.md`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::combined`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::combined`
  - `cargo nextest run --test command_test mktree_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test mktree_test`
  - `cargo nextest run --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-08] Issue #810: Implement diff-tree -c/--combined-all-paths/-z/funny-names/-C and libra diff-pairs plumbing (#810)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `DFP-09`
- **基线现状（`bf950be`）**：`DIFF-02` added two-tree `diff-tree -M` in `src/command/diff_plumbing.rs:105-113, 531-550`. Still missing on `bf950be`: (1) `DiffTreeArgs` (`src/command/diff_plumbing.rs:47-123`) has NO `--combined-all-paths`, NO `-z`, and NO `-C`/`--find-copies`/`--find-copies-harder`, and `-c`/`--cc` is only a placeholder; (2) `format_diff_raw` (`src/command/diff/render.rs:696-721`) only prints a single `file.path` for combined entries (no per-parent `all_paths` vector, no C-style quoting for funny names, no merge-commit `-c`/`--cc` parent-list diffing in `diff-tree`); (3) `libra diff-pairs` does NOT exist in `src/cli.rs` or `src/command/` (blocking Comment #3 TC-1078 / `t4070#2`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & `DEFER-DIFF-03`: TC-1074 (`t/t4038-diff-combined.sh#21`) `diff-tree -c -M --raw --combined-all-paths HEAD` emitting `::... RR\tfilename-side1c\tfilename-side2c\tfilename-merged`.
  - Comment #1 & `DEFER-DIFF-03`: TC-1075 (`t/t4038-diff-combined.sh#24`) `diff-tree -c -M --raw --combined-all-paths HEAD` with tab-quoted funny names.
  - Comment #2 & `DEFER-DIFF-03`: TC-1076 (`t/t4038-diff-combined.sh#25`) `diff-tree -c -M --raw --combined-all-paths -z HEAD` NUL-separated output.
  - Comment #3 & `DEFER-DIFF-04`: TC-1078 (`t/t4070-diff-pairs.sh#2`) `diff-tree -r -M -C -C -z base new` copy detection AND unimplemented `libra diff-pairs --raw -z` plumbing command.
- **目标文件与锚点**：
  - `src/command/diff_plumbing.rs:47-123,510-760`
  - `src/command/diff.rs:355-365,4538-4587`
  - `src/command/diff/render.rs:693-768`
  - `src/command/diff_pairs.rs`
  - `src/command/mod.rs`
  - `src/cli.rs`
  - `tests/command/diff_plumbing_test.rs`
  - `COMPATIBILITY.md:261`
  - `docs/commands/diff-tree.md`
  - `docs/commands/zh-CN/diff-tree.md`
  - `docs/commands/diff-pairs.md`
  - `docs/commands/zh-CN/diff-pairs.md`
- **实施步骤**：
  1. Add `--combined-all-paths`, `-z` (`null`), and repeatable `-C` / `--find-copies` / `--find-copies-harder` to `DiffTreeArgs` (`src/command/diff_plumbing.rs:47-123`) and `DiffArgs` (`src/command/diff.rs`), forwarding `-C`/`-C -C`/`-z`/`--combined-all-paths` cleanly through `run_via_diff`.
  2. Extend `DiffFileStat` (`src/command/diff.rs`) and `CombinedParentDiff` with `old_path: Option<String>` (per parent) so when `diff-tree -c`/`--cc` diffs a merge commit against all its parents (with optional `-M` rename detection per parent), paths renamed on each parent are preserved; in `format_diff_raw` (`src/command/diff/render.rs:696-721`), when `--combined-all-paths` is active, emit every parent's path followed by the result path (tab-separated + C-quoted via DFP-09's `quote_path` helper when `!null`, or NUL-separated unquoted when `null`, preceded by `<commit_oid>\0` in `diff-tree -z` single-commit mode).
  3. Create `src/command/diff_pairs.rs` implementing `DiffPairsArgs` (`--raw`, `-z`, `-p`, `--stat`, `--numstat`, `--name-only`, `--name-status`, `--full-index`), `DIFF_PAIRS_EXAMPLES`, and `execute_safe`: parse NUL-terminated raw diff records (`:<old_mode> <new_mode> <old_oid> <new_oid> <status>\0<path>[\0<path2>]\0`) from stdin, load blobs from repository `ClientStorage` (honoring `core.objectformat` and working on both SQLite and pure-Redb), and render via the shared `src/command/diff/render.rs` formatters.
  4. Register `DiffPairs` in `src/command/mod.rs` and `src/cli.rs` (including hash-kind preflight and root `after_help` Command Groups), add integration tests in `tests/command/diff_plumbing_test.rs` covering `t4038#21/#24/#25` (TC-1074..1076) and `t4070#2` (TC-1078).
  5. Update `COMPATIBILITY.md:261` and add `diff-pairs` row, create `docs/commands/diff-pairs.md`, `docs/commands/zh-CN/diff-pairs.md`, `docs/development/commands/diff-pairs.md`, update `docs/commands/diff-tree.md` (EN + zh-CN), and sync `../libra-backend` (`--only diff-tree diff-pairs`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff-tree -c -M --raw --combined-all-paths HEAD` computes per-parent diffs (with rename detection) on merge commits and emits `::100644 100644 100644 <oid1> <oid2> <merged> RR\t<path1>\t<path2>\t<merged>` (Body TC-1074 / `t4038-diff-combined.sh#21`, closing `DEFER-DIFF-03`).
  - [x] AC2: With funny/special paths containing tabs or control chars, `libra diff-tree -c -M --raw --combined-all-paths HEAD` C-quotes each path (`"file\twith\ttabs"`) per `core.quotePath` (Comment #1 TC-1075 / `t4038#24`), and with `-z` emits NUL-separated unquoted paths (`<head>\0::<modes> <oids> RR\0<path1>\0<path2>\0<merged>\0`, Comment #2 TC-1076 / `t4038#25`).
  - [x] AC3: `libra diff-tree` accepts `-C` / `--find-copies` (repeatable: `-C -C` / `--find-copies-harder`) and `-z` and emits Git-exact NUL-terminated raw records for `diff-tree -r -M -C -C -z base new` (reusing DFP-09 copy detection).
  - [x] AC4: `libra diff-pairs` plumbing command is implemented and registered in `src/cli.rs` (consuming NUL-separated `diff-tree --raw -z` pairs on stdin and re-rendering `--raw -z`, `-p`, `--stat`, `--numstat`, `--name-only`, `--name-status`), so `libra diff-tree -r -M -C -C -z base new | libra diff-pairs --raw -z` matches byte-for-byte (Comment #3 TC-1078 / `t4070-diff-pairs.sh#2`).
  - [x] AC5: `compat_matrix_alignment`, `compat_help_examples_banner`, `compat_command_docs_examples_section`, and both SQLite and pure-Redb nextest suites pass (`ER-13 T-1`), with `COMPATIBILITY.md`, `docs/commands/{diff-tree,diff-pairs}.md` (EN + zh-CN), and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_plumbing_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_plumbing_test`
  - `cargo nextest run --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-09] Issue #813: Implement diff -C/-C -C copy detection and Git C-style path quoting (core.quotePath) (#813)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-15` fixed bare `-M` not consuming the following revision argument (`src/command/diff.rs:559`). Still missing on `bf950be`: (1) `DiffArgs` in `src/command/diff.rs` has NO `find_copies` (`-C`/`--find-copies`) or `--find-copies-harder` flags at all, and `src/command/diff/compare.rs` has no copy-detection pass (`DEFER-DIFF-04`, blocking Comments #1 and #4-#12); (2) `src/command/diff/render.rs` (`format_numstat_output:981-1004`, `format_diff_stat_output_with_options:1075-1276`, `summary_line:621-667`, `format_diff_raw:693-768`, `rename_display:769-820`) outputs raw unquoted `file.path` with zero C-style quoting for HT/LF paths (`DEFER-DIFF-09`, blocking Body AC #3 TC-1082 and Comments #2-#3 TC-1129/1166).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #3 & `DEFER-DIFF-09`: TC-1082 (`t/t4016-diff-quote.sh#4`) C-style quoting for paths containing HT/LF in `diff --numstat -M HEAD`.
  - Comment #1 & `DEFER-DIFF-04`: TC-1085 (`t/t4047-diff-dirstat.sh#2`) `diff --numstat -C -C HEAD^..HEAD` bare `-C -C` copy detection without consuming revision range.
  - Comment #2 & `DEFER-DIFF-09`: TC-1129 (`t/t4016-diff-quote.sh#3`) `diff --summary -M HEAD` C-style quoting for HT/LF paths.
  - Comment #3 & `DEFER-DIFF-09`: TC-1166 (`t/t4016-diff-quote.sh#5`) `diff --stat -M HEAD` C-style quoting for HT/LF paths.
  - Comments #4..#12 & `DEFER-DIFF-04`: TC-1225 (`t4047#18`), TC-1226 (`t4047#19`), TC-1230 (`t4047#25`), TC-1231 (`t4047#27`), TC-1232 (`t4047#29`), TC-1233 (`t4047#32`), TC-1234 (`t4047#33`), TC-1235 (`t4047#34`), TC-1236 (`t4047#36`) — all require bare `-C -C` copy detection without consuming `HEAD^..HEAD`.
- **目标文件与锚点**：
  - `src/command/diff.rs:550-585,680-715,1045-1155`
  - `src/command/diff/options.rs:335-385`
  - `src/command/diff/compare.rs:708-765,1731-2120`
  - `src/command/diff/render.rs:612-825,979-1125`
  - `crates/libra-core/src/utils/diff_format.rs`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
  - `docs/commands/diff.md`
  - `docs/commands/zh-CN/diff.md`
- **实施步骤**：
  1. Add `-C` / `--find-copies` (optional attached value via argv preprocessing like `-M` so bare `-C` and `-C -C` never consume `HEAD^..HEAD`, tracking occurrence count: 1 = modified sources, >=2 = all unmodified sources) and `--find-copies-harder` to `DiffArgs` (`src/command/diff.rs`) and `src/cli.rs` argv rewrite if needed; also honor `diff.renames=copies`/`copy` config via storage-agnostic `read_diff_config`.
  2. Implement copy detection in `src/command/diff/compare.rs` (after rename pairing in `apply_break_and_rename_detection`): match remaining `added` files against modified old-tree blobs (for `-C`) and all unmodified old-tree blobs (for `-C -C` / `--find-copies-harder`, passing `old_blobs`/`old_modes` full maps) using the shared `rename_detect` spanhash/exact scorer, emitting `DiffFileStat` with `status = "copied"`, `rename_from = Some(src)`, `similarity = Some(pct)`, and `copy from`/`copy to` headers.
  3. Add a shared Git C-style path quoting helper (`quote_c_style` / `quote_rename_display`, respecting `core.quotePath` config read through `ConfigKv` — default `true`) in `crates/libra-core/src/utils/diff_format.rs` (or `src/command/diff/render.rs`) that escapes `\t`, `\n`, `\r`, `\\`, `"`, control bytes, and UTF-8 bytes >= 0x80 when `core.quotePath=true`, and matches Git's `pprint_rename` quoting for `{prefix}old => new{suffix}` when either side requires quoting.
  4. Wire C-style quoting into `format_numstat_output` (`render.rs:981-1004`), `format_diff_stat_output_with_options` (`render.rs:1088-1113`), `summary_line` (`render.rs:621-667`), `format_diff_raw` (`render.rs:693-768`, non-`-z` only), and `--name-only`/`--name-status` (non-`-z` only).
  5. Add integration tests in `tests/command/diff_test.rs` covering `t4016#3/#4/#5` (HT/LF C-quoted `--summary -M`, `--numstat -M`, `--stat -M`) and `t4047#2/#18/#19/#25/#27/#29/#32/#33/#34/#36` (`--numstat`, `--dirstat-by-file`, `--dirstat=files/lines[,cumulative][,<pct>]` with `-C -C HEAD^..HEAD`), and sync `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff` accepts `-C[<n>]` / `--find-copies[=<n>]` (repeatable: single `-C` checks modified files as copy sources; `-C -C` or `--find-copies-harder` checks all unmodified old-tree files as copy sources) WITHOUT consuming the following revision argument (`-C -C HEAD^..HEAD` keeps `HEAD^..HEAD` positional; closes `DEFER-DIFF-04`).
  - [x] AC2: Copy detection emits `status = "copied"`, `similarity index N%`, `copy from`/`copy to`, `C<score>` in `--raw`/`--name-status`, `copy ... (N%)` in `--summary`, `{old => new}` in `--stat`/`--numstat`, and exact unchanged-copy 0-damage accounting in `--dirstat`.
  - [x] AC3: Git C-style quoting (`core.quotePath`, default `true`) quotes paths containing HT (`\t`), LF (`\n`), backslash, `"`, or high bytes across `--numstat`, `--stat`, `--summary`, `--raw` (non-`-z`), `--name-only`, and `--name-status` (including `pprint_rename` `{old => new}` quoting), closing `DEFER-DIFF-09`.
  - [x] AC4: `t4016-diff-quote.sh#3/#4/#5` (`diff --summary -M HEAD`, `--numstat -M HEAD`, `--stat -M HEAD`; Body TC-1082 & Comments #2-#3 TC-1129/1166) and `t4047-diff-dirstat.sh#2/#18/#19/#25/#27/#29/#32/#33/#34/#36` (Comments #1 & #4-#12 TC-1085, 1225..1226, 1230..1236 with `-C -C HEAD^..HEAD`) pass.
  - [x] AC5: Both SQLite and pure-Redb nextest suites pass, and `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-10] Issue #818: Validate core.whitespace tab-in-indent + indent-with-non-tab conflict and test t4015#86-#89 (#818)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed beyond `DIFF-33`! On `bf950be`, `tab_in_indent` IS ALREADY parsed in `src/command/diff/options.rs:27,71` and checked in `whitespace_problems` (`src/command/diff.rs:7665,7678-7680,7693-7695`) and `emit_colored_hunk_line` (`src/command/diff/render.rs:2036-2039`). However, two concrete gaps remain: (1) `parse_whitespace_rule` (`src/command/diff/options.rs:51-85`) and `resolve_whitespace_rule_for_path` (`options.rs:89-125`) NEVER reject the conflicting combination `tab_in_indent && indent_with_non_tab` (Comment #6 TC-1120 / `t4015#89` still exits 0 on `"foo ();"` instead of failing fatally); (2) `tests/command/diff_test.rs` has ZERO tests for `tab-in-indent` (Comments #3-#6: TC-1117..TC-1120) and `DEFER-DIFF-12` was never closed.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #3 & `DEFER-DIFF-12`: TC-1117 (`t/t4015-diff-whitespace.sh#86`) `core.whitespace=tab-in-indent` on tabs indentation (needs test verification & `DEFER-DIFF-12` closure).
  - Comment #4 & `DEFER-DIFF-12`: TC-1118 (`t/t4015-diff-whitespace.sh#87`) `core.whitespace=tab-in-indent` on tabs+spaces indentation (needs test verification).
  - Comment #5 & `DEFER-DIFF-12`: TC-1119 (`t/t4015-diff-whitespace.sh#88`) `core.whitespace=tab-in-indent,tabwidth=1` (`tabwidth` irrelevant; needs test verification).
  - Comment #6 & `DEFER-DIFF-12`: TC-1120 (`t/t4015-diff-whitespace.sh#89`) `core.whitespace=tab-in-indent,indent-with-non-tab` conflict diagnostic missing in `options.rs` / `diff.rs`.
- **目标文件与锚点**：
  - `src/command/diff/options.rs:20-130,375-383`
  - `src/command/diff.rs:7638-7698`
  - `src/command/diff/render.rs:196-225,2020-2065`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
- **实施步骤**：
  1. In `src/command/diff/options.rs:51-125`, add a validation helper `validate_whitespace_rule(rule: WhitespaceRule) -> Result<(), DiffError>` returning a fatal `DiffError::InvalidDiffConfig` (exit 128, message `cannot enforce both tab-in-indent and indent-with-non-tab`) whenever `!rule.disabled && rule.tab_in_indent && rule.indent_with_non_tab`.
  2. Call `validate_whitespace_rule` in `configured_core_whitespace` (`src/command/diff/options.rs:377-382`) AND after per-path `.gitattributes` resolution (`resolve_whitespace_rule_for_path`) before running `--check` or colored diff emission so conflicting config fails immediately even on clean lines (`echo "foo ();" >x && libra diff --check`). Verify `-tab-in-indent,indent-with-non-tab` and `tab-in-indent,-indent-with-non-tab` do NOT error.
  3. Verify `whitespace_problems` (`src/command/diff.rs:7663-7696`) against `t4015#86-#88`: tabs-only (`\tfoo ();`), tabs+spaces (`\t                foo ();`), and `tab-in-indent,tabwidth=1` all report `tab in indent` and exit non-zero under `diff --check`.
  4. Add integration tests in `tests/command/diff_test.rs` covering Comments #3-#6 (TC-1117 `t4015#86`, TC-1118 `t4015#87`, TC-1119 `t4015#88`, TC-1120 `t4015#89`) plus negated non-conflict controls, and update `COMPATIBILITY.md:260` / `docs/commands/diff.md` (EN + zh-CN) / `../libra-backend` if `tab-in-indent` was still listed as deferred.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `core.whitespace="tab-in-indent"` causes `libra diff --check` to flag tab-indented lines (`\tfoo ();` and `\t                foo ();`) with `tab in indent.` and exit non-zero (Comments #3 & #4: TC-1117 / `t4015#86`, TC-1118 / `t4015#87`).
  - [x] AC2: `core.whitespace="tab-in-indent,tabwidth=1"` continues flagging tab indentation (`tabwidth` is irrelevant to `tab-in-indent`; Comment #5: TC-1119 / `t4015#88`).
  - [x] AC3: `core.whitespace="tab-in-indent,indent-with-non-tab"` (or conflicting `.gitattributes` `whitespace=...`) fails `libra diff --check` (and colored diff) with Git's fatal error `cannot enforce both tab-in-indent and indent-with-non-tab` (exit 128) even when the added line has no leading whitespace (`foo ();`; Comment #6: TC-1120 / `t4015#89`).
  - [x] AC4: Existing `indent-with-non-tab` cases (Body TC-1111, Comments #1-#2 TC-1113/1114) remain green across both SQLite and pure-Redb nextest runs.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::diff_check`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::diff_check`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-11] Issue #822: Support FIFO orderfiles and combine-diff -O ordering in libra diff (#822)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-19` implemented `-O <orderfile>` for regular files (`src/command/diff/render.rs:2359-2419`) and `apply_orderfile` (`render.rs:2970-3010`, called at `src/command/diff.rs:1135-1137`). Still broken/unverified on `bf950be`: (1) `read_orderfile` (`src/command/diff/render.rs:2372-2403`) opens with `O_NONBLOCK` and explicitly rejects non-regular files via `if !meta.is_file()` -> `"not a regular file"`, breaking Comment #1 (TC-1143 / `t4056#7/#11` FIFO input); (2) combine-diff `-Oorder_file --name-only HEAD HEAD^ HEAD^2` (Comment #2 TC-1145 / `t4056#16/#17`) has zero test coverage and needs verification that `apply_orderfile` runs on the combined-diff path (including `HEAD^2` resolution).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1: TC-1143 (`t/t4056-diff-order.sh#7/#11`) `diff -O order_fifo --name-only HEAD^..HEAD` must read orderfile from a FIFO (currently rejected at `src/command/diff/render.rs:2398` as `not a regular file`).
  - Comment #2: TC-1145 (`t/t4056-diff-order.sh#16/#17`) combine-diff `diff -Oorder_file_$i --name-only HEAD HEAD^ HEAD^2` lacks explicit AC and test coverage.
- **目标文件与锚点**：
  - `src/command/diff/render.rs:2347-2428,2970-3010`
  - `src/command/diff.rs:1097-1140`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
- **实施步骤**：
  1. In `src/command/diff/render.rs:2359-2419` (`read_orderfile`), allow Unix FIFOs (`meta.file_type().is_fifo()` via `std::os::unix::fs::FileTypeExt`) alongside regular files (`meta.is_file()`): inspect `std::fs::metadata(path)` first so directories and sockets still fail closed without blocking; if FIFO, open in normal blocking read mode (without `O_NONBLOCK`, so a concurrent writer `{ cat order_file >order_fifo & }` synchronizes cleanly instead of returning `EAGAIN` or premature EOF), and enforce the same `MAX_ORDERFILE_BYTES` cap during `take(MAX_ORDERFILE_BYTES + 1).read_to_end(...)`.
  2. Inspect the 3+-revision combine-diff path in `src/command/diff.rs:1097-1137` (`run_diff` -> `apply_orderfile`) to confirm `orderfile_patterns` are applied to `result.files` when `args.combined_revisions.len() >= 3` and `--name-only` or `--raw` is requested (fix if combined-diff returns early before line 1135).
  3. Add integration tests in `tests/command/diff_test.rs`: (a) `#[cfg(unix)]` FIFO test spawning a background writer into `mkfifo` + `libra diff -O order_fifo --name-only HEAD^..HEAD` (TC-1143 / `t4056#7/#11`); (b) merge-commit 3-revision test `libra diff -Oorder_file --name-only HEAD HEAD^ HEAD^2` (TC-1145 / `t4056#16/#17`); (c) directory rejection control test.
  4. Update `COMPATIBILITY.md:260` / `docs/commands/diff.md` (EN + zh-CN) if `-O` FIFO caveat was documented, and sync `../libra-backend` (`--only diff`) if docs changed.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: On Unix, `libra diff -O <fifo>` reads orderfile patterns from a named pipe (`mkfifo order_fifo`) up to `MAX_ORDERFILE_BYTES` (16 MiB) without rejecting it as `not a regular file`, while still rejecting directories and sockets (Comment #1 TC-1143 / `t4056-diff-order.sh#7/#11`).
  - [x] AC2: `libra diff -Oorder_file --name-only HEAD HEAD^ HEAD^2` applies the orderfile ordering to 3+-revision combine-diff `--name-only` (and `--raw`) output identically to Git (Comment #2 TC-1145 / `t4056-diff-order.sh#16/#17`).
  - [x] AC3: Regular file `-O<file>`, `-O /dev/null`, oversized orderfile cap, and `orderfile_option_t4056` remain green across both SQLite and pure-Redb nextest runs.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::orderfile`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::orderfile`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-12] Issue #827: Wire -l rename/copy limit and warning into -C -C copy detection (t4001#15 / #827)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `DFP-09`
- **基线现状（`bf950be`）**：`DIFF-17` implemented `-l <N>` parsing (`src/command/diff.rs:575`, `src/command/diff/options.rs:350-358, 425`) and per-side limit enforcement + warning for rename detection (`-M`) in `src/command/diff/compare.rs:738-748, 2072-2120` (tested in `tests/command/diff_rename_limit_test.rs`). Still missing on `bf950be`: copy detection (`-C -C` / `--find-copies-harder`, implemented in DFP-09) has no `-l <N>` limit enforcement, exact-copy fallback, or stderr warning integration for `t4001-diff-rename.sh#15` (TC-1150).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & `DEFER-DIFF-04`: TC-1150 (`t/t4001-diff-rename.sh#15`) `git diff -l 4 -C -C --cached --name-status` requires `-C -C` copy detection with `-l <n>` limit enforcement, `C\tpath1\tnew-path` / `M\tpath1` output, and stderr `warning`.
- **目标文件与锚点**：
  - `src/command/diff/compare.rs:715-750,1731-2125`
  - `src/command/diff/options.rs:350-360,425-465`
  - `tests/command/diff_rename_limit_test.rs`
  - `COMPATIBILITY.md:260`
  - `docs/commands/diff.md`
  - `docs/commands/zh-CN/diff.md`
- **实施步骤**：
  1. In `src/command/diff/compare.rs` (copy-detection pass added by DFP-09), enforce `config.rename_limit` (when non-zero) on the inexact copy-detection matrix using Git's rule: always run exact-OID copy detection first (cheap candidates, zero limit), then skip inexact copy scoring if candidate counts exceed `rename_limit` and set `RenameDetectionSkips.inexact_skipped_by_limit = true`.
  2. Verify stderr warning emission at `src/command/diff/compare.rs:738-743` fires when copy detection hits `-l <N>` and matches `test_grep warning actual.err` (mentioning `diff.renameLimit` / rename/copy detection).
  3. Add an integration test in `tests/command/diff_rename_limit_test.rs` reproducing `t4001-diff-rename.sh#15` (TC-1150): create many rename/copy source candidates, run `libra diff -l 4 -C -C --cached --name-status`, verify `C<score>\tpath1\tnew-path` + `M\tpath1` on stdout and `warning:` on stderr.
  4. Update `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend` (`--only diff`) to reflect `-l` covering both `-M` and `-C`/`-C -C`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff -l <n> -C -C --cached --name-status` limits inexact copy candidate pairs (using `-l <n>` / `diff.renameLimit` per-side cap), still detects exact/cheap copies (`C100\tpath1\tnew-path`), leaves uncopied modified paths as `M\tpath1`, and emits the Git-compatible stderr `warning:` when the candidate count exceeds `<n>` (Body TC-1150 / `t4001-diff-rename.sh#15`).
  - [x] AC2: `-l 0` disables the copy/rename limit, and invalid `-l` arguments continue exiting 129 (`LBR-CLI-002`).
  - [x] AC3: Both SQLite and pure-Redb nextest runs pass for `diff_rename_limit_test` and `diff_test`.
- **验证命令**：
  - `cargo nextest run --test command_test diff_rename_limit_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_rename_limit_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-13] Issue #830: Preserve index OID for clean worktree entries in diff HEAD so binary mode-only --stat prints bare Bin (t4006#6 / #830)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-26` added `Bin` formatting and `binary_shows_byte_sizes` (`src/command/diff/render.rs:1064-1069`), which prints bare `Bin` only when `file_has_identical_valid_oids(file)` is true. However, `populate_diff_metadata` (`src/command/diff/compare.rs:1238-1243`) unconditionally sets `file.new_id = None` whenever `new_is_worktree` is true — even when the worktree file matches its staged index entry (as after Git's `test_chmod +x binbin` = `chmod +x` + `update-index --chmod=+x`). Consequently `libra diff HEAD --stat` still outputs ` binbin | Bin 7 -> 7 bytes` instead of ` binbin | Bin`, failing `t4006-diff-mode.sh#6` (TC-1162).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body: TC-1162 (`t/t4006-diff-mode.sh#6`) exact output ` binbin | Bin` (without `7 -> 7 bytes`) on `diff HEAD --stat` after `test_chmod +x binbin` (`chmod +x` + `update-index --chmod=+x`), currently broken because `populate_diff_metadata` (`src/command/diff/compare.rs:1241`) unconditionally drops `file.new_id` to `None` for worktree diffs.
- **目标文件与锚点**：
  - `src/command/diff/compare.rs:750-780,1223-1248`
  - `src/command/diff/render.rs:1058-1070,1128-1140`
  - `tests/command/diff_test.rs`
- **实施步骤**：
  1. Inspect `src/command/diff/compare.rs:751-760` and `1223-1247` (`populate_diff_metadata`) and the worktree-vs-commit (`diff HEAD`) comparison builder: when `new_is_worktree` is true, check whether the worktree entry is stat-clean (or content-identical) against the index entry (`index.get_entry(path)`); if clean/identical, populate `file.new_id = Some(index_entry.hash)` (matching Git's `diff_index_show_file` which reuses `ce->oid` with `oid_valid = 1` when the worktree matches the index!).
  2. Verify that for `diff HEAD --stat` after `chmod +x binbin && libra update-index --chmod=+x binbin`, `file.old_id == file.new_id` (both valid and equal), so `binary_shows_byte_sizes` (`src/command/diff/render.rs:1064-1069`) returns `false` and renders bare ` binbin | Bin` with Git-exact column spacing.
  3. Verify raw diff (`--raw`) and unstaged dirty worktree diffs do NOT regress: a modified worktree binary file (different from index) keeps `new_id = None` (or different OID) and prints `Bin <old> -> <new> bytes`; a worktree-dirty `--raw` entry still reports all-zero new OID per Git plumbing rules.
  4. Update/add a test in `tests/command/diff_test.rs` mirroring `t4006-diff-mode.sh#6` literally (`chmod +x` + `libra update-index --chmod=+x` on both binary `binbin` and text `rezrov`), asserting exact stdout ` binbin | Bin\n rezrov |   0\n 2 files changed, 0 insertions(+), 0 deletions(-)`, alongside a control test for modified binary content showing `Bin <old> -> <new> bytes`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: After `chmod +x binbin && libra update-index --chmod=+x binbin` (Git's `test_chmod +x binbin`, where worktree bytes match the staged index blob whose OID equals `HEAD`), `libra diff HEAD --stat` emits exact bare ` binbin | Bin` (NO `7 -> 7 bytes`) alongside ` rezrov |   0` and ` 2 files changed, 0 insertions(+), 0 deletions(-)` (Body TC-1162 / `t4006-diff-mode.sh#6`).
  - [x] AC2: A genuine unstaged worktree binary content modification (different OID/bytes from `HEAD` or index) STILL emits `Bin <old> -> <new> bytes`, and a bare unstaged worktree `chmod +x` without updating index retains Git's behavior (`diff.c:4189` `may_differ` rule).
  - [x] AC3: Both SQLite and pure-Redb nextest runs pass cleanly.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::stat_marks_binary_files_as_bin`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::stat_marks_binary_files_as_bin`
  - `cargo nextest run --test command_test diff_plumbing_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-14] Issue #840: Implement core.whitespace incomplete-line rule for diff --ws-error-highlight and --check (t4015#106 / #840)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-36` implemented `--ws-error-highlight=default,old|all|none` in `src/command/diff/options.rs:362` and `src/command/diff/render.rs:2020-2266`, verified only with `core.whitespace=blank-at-eol`. Still missing on `bf950be`: `WhitespaceRule` (`src/command/diff/options.rs:21-85`) has NO `incomplete_line` field/parser (`DEFER-DIFF-07`), and neither `check_whitespace_in_file` (`src/command/diff.rs:7790-7846`) nor `colorize_diff_output` (`src/command/diff/render.rs:2068-2285`) detects or highlights lines immediately followed by `\ No newline at end of file`, leaving `t4015-diff-whitespace.sh#106` (TC-1190) incomplete.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & `DEFER-DIFF-07`: `core.whitespace` `incomplete-line` rule required by `t/t4015-diff-whitespace.sh#106` (TC-1190) setup `git config core.whitespace blank-at-eol,incomplete-line` with `--color --ws-error-highlight=default,old|all|none`.
- **目标文件与锚点**：
  - `src/command/diff/options.rs:20-125`
  - `src/command/diff.rs:7787-7847`
  - `src/command/diff/render.rs:1980-2295`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
  - `docs/commands/diff.md`
  - `docs/commands/zh-CN/diff.md`
- **实施步骤**：
  1. Add `pub(crate) incomplete_line: bool` (default `false`) to `WhitespaceRule` (`src/command/diff/options.rs:21-46`) and parse `"incomplete-line"` (and `"-incomplete-line"`) in `parse_whitespace_rule` (`options.rs:51-85`) and `.gitattributes` `whitespace` resolution (`options.rs:89-125`).
  2. In `src/command/diff.rs:7790-7846` (`check_whitespace_in_file`), look ahead for `\ No newline at end of file` immediately following an added (`+`) line and, when `!rule.disabled && rule.incomplete_line`, report `<path>:<line>: incomplete line.` so `diff --check` flags missing EOF newlines.
  3. In `src/command/diff/render.rs:2068-2295` (`colorize_diff_output` and `emit_colored_hunk_line`), track per-`FlatDiffLine` whether it is followed by `\ No newline at end of file` (`is_incomplete_line: bool`), and when `!rule.disabled && rule.incomplete_line` and the line's kind (`Old`/`New`/`Context`) is enabled in `ws_error_highlight`, highlight the incomplete line using Git's `ws_check_emit_1` whitespace-error coloring (matching `t4015#106` ANSI output for `default,old`, `all`, and `none`).
  4. Add integration tests in `tests/command/diff_test.rs` mirroring `t4015-diff-whitespace.sh#106` (TC-1190: `core.whitespace="blank-at-eol,incomplete-line"` with `--color --ws-error-highlight=default,old`, `=all`, `=none`, plus `diff --check`), and sync `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend` (`--only diff`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `core.whitespace` and `.gitattributes` `whitespace` parse `incomplete-line` and `-incomplete-line` (off by default, matching Git; closes `DEFER-DIFF-07`).
  - [x] AC2: With `core.whitespace=blank-at-eol,incomplete-line`, a line missing its trailing newline (`\ No newline at end of file`) is flagged by `diff --check` (`incomplete line.`) and highlighted in colored diff output according to `--ws-error-highlight=default,old|all|none` (Body TC-1190 / `t4015-diff-whitespace.sh#106`).
  - [x] AC3: Under `--ws-error-highlight=default,old`, both added (`+`) and removed (`-`) lines highlight `blank-at-eol` and `incomplete-line`; under `all`, context lines are also highlighted; under `none`, no whitespace errors are highlighted.
  - [x] AC4: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::ws_error_highlight`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::ws_error_highlight`
  - `cargo nextest run --test command_test diff_test::diff_check`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-15] Issue #841: Complete --color-moved blocks, dimmed-zebra, diff.colorMoved config, and MIN_ALNUM_COUNT rewind (#841)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-39`, `DIFF-40`, and `DIFF-43` implemented `ColorMovedMode::Plain` and `Zebra` with `oldMoved`/`oldMovedAlternative`/`newMoved`/`newMovedAlternative` (`src/command/diff/options.rs:265-281`) and `compute_move_tags_zebra_exact` (`src/command/diff/render.rs:1592-1707`). Still missing on `bf950be`: (1) `resolve_color_moved_mode` (`src/command/diff.rs:6609-6624`) aliases `blocks` and `dimmed-zebra` directly to `Zebra` and never reads `diff.colorMoved` config (`DEFER-DIFF-14`, Comments #1, #2, #4); (2) `DiffColorPalette` lacks `old_moved_dimmed`, `old_moved_alt_dimmed`, `new_moved_dimmed`, `new_moved_alt_dimmed` slots and `MoveTag` lacks dimmed variants; (3) `compute_move_tags_zebra_exact` (`render.rs:1650-1707`) does not rewind on `MIN_ALNUM_COUNT` failure and lacks tests/verification for adjacent blocks and empty-file `--- a/bar` headers (Comments #5-#8 TC-1202..1205 / `t4015#125-#128`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 & `DEFER-DIFF-14`: TC-1194 (`t/t4015-diff-whitespace.sh#113`) `--color-moved=blocks` mode semantics (currently aliased to `Zebra` at `src/command/diff.rs:6619`).
  - Comment #2 & `DEFER-DIFF-14`: TC-1195 (`t/t4015-diff-whitespace.sh#114`) `--color-moved=dimmed-zebra` and `*MovedDimmed*` color slots (currently aliased to `Zebra` at `src/command/diff.rs:6619`).
  - Comment #4 & `DEFER-DIFF-14`: TC-1198 (`t/t4015-diff-whitespace.sh#117`) `diff.colorMoved=zebra` config with bare `--color-moved` (not read by `resolve_color_moved_mode`).
  - Comment #5: TC-1202 (`t/t4015-diff-whitespace.sh#125`) `--color-moved` block at end of diff respects `MIN_ALNUM_COUNT` and `--- a/bar` header formatting.
  - Comment #6: TC-1203 (`t/t4015-diff-whitespace.sh#126`) `--color-moved` respects `MIN_ALNUM_COUNT` and new/empty-file header.
  - Comment #7: TC-1204 (`t/t4015-diff-whitespace.sh#127`) `--color-moved` treats adjacent blocks as separate for `MIN_ALNUM_COUNT`.
  - Comment #8: TC-1205 (`t/t4015-diff-whitespace.sh#128`) `--color-moved` rewinds for `MIN_ALNUM_COUNT` (not implemented in `compute_move_tags_zebra_exact`).
- **目标文件与锚点**：
  - `src/command/diff.rs:510-540,6598-6625`
  - `src/command/diff/options.rs:210-282,339-373`
  - `src/command/diff/render.rs:1345-1355,1565-1715,2180-2280`
  - `src/command/diff/compare.rs:755-765`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
  - `docs/commands/diff.md`
  - `docs/commands/zh-CN/diff.md`
- **实施步骤**：
  1. Expand `ColorMovedMode` (`src/command/diff.rs:6600-6624`) with distinct `Blocks` and `DimmedZebra` variants; read `diff.colorMoved` in `resolve_diff_config` (`src/command/diff/options.rs:339-373`) via `read_diff_config` so bare `--color-moved` (and default config when `--no-color-moved` is absent) resolves the configured mode on both SQLite and pure-Redb.
  2. Extend `DiffColorPalette` (`src/command/diff/options.rs:210-281`) with `old_moved_dimmed`, `old_moved_alt_dimmed`, `new_moved_dimmed`, and `new_moved_alt_dimmed` (reading `color.diff.*MovedDimmed` / `color.diff.*MovedAlternativeDimmed` and Git defaults `dim`/`italic` equivalents) and add corresponding `MoveTag` variants in `src/command/diff/render.rs:1346-1353, 2231-2266`.
  3. Implement distinct mode logic in `src/command/diff/render.rs:1565-1710`: (a) `Blocks` emits non-alternating `OldMoved`/`NewMoved` without flipping color on adjacent moved blocks; (b) `DimmedZebra` marks interior lines whose preceding AND following lines belong to the same contiguous moved block with `*Dimmed` variants (matching Git's `diff.c:mark_color_as_moved` dimmed-zebra pass); (c) fix `MIN_ALNUM_COUNT` (20) handling so adjacent blocks are counted independently and when a candidate match fails `MIN_ALNUM_COUNT`, the scanner rewinds to re-evaluate starting from the next line (`t4015#125-#128`), keeping `O(n)` bounded behavior.
  4. Verify existing tracked empty-file diffs (where `bar` existed empty in `HEAD` and gains lines in worktree) emit `<BOLD>--- a/bar<RESET>` (never `--- /dev/null`) and compact `@@ -0,0 +1 @@` headers with proper context `<RESET>` and no trailing blank line (`fix_empty_side_labels` in `src/command/diff/compare.rs:762`).
  5. Add integration tests in `tests/command/diff_test.rs` mirroring `t4015#113` (blocks), `#114` (dimmed-zebra), `#117` (`diff.colorMoved=zebra` + bare `--color-moved`), and `#125-#128` (`MIN_ALNUM_COUNT`, adjacent blocks, rewind, empty-file `bar`), and sync `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend` (`--only diff`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff --color-moved=blocks --color` uses non-alternating block moved colors (`color.diff.oldMoved`/`newMoved`), BOLD headers, proper `<RESET>` placement on context lines, and no extra trailing blank line (Comment #1 TC-1194 / `t4015#113`).
  - [x] AC2: `libra diff --color-moved=dimmed-zebra --color` honors `color.diff.{old,new}MovedDimmed` and `color.diff.{old,new}MovedAlternativeDimmed` for interior/non-boundary permuted lines per Git's `dimmed-zebra` algorithm (Comment #2 TC-1195 / `t4015#114`).
  - [x] AC3: Bare `--color-moved` (and no CLI flag when configured) reads `diff.colorMoved` from config (via storage-agnostic `ConfigKv`), honoring `zebra`/`blocks`/`dimmed-zebra`/`plain`/`no` (Comment #4 TC-1198 / `t4015#117`).
  - [x] AC4: `compute_move_tags` enforces `MIN_ALNUM_COUNT` (20) per independent block, treats adjacent blocks as separate for `MIN_ALNUM_COUNT`, rewinds/restarts matching when a greedy block falls below 20 alnums, and renders exact `--- a/bar` vs `--- /dev/null` headers and `@@ -0,0 +1 @@` ranges for empty-to-nonempty files (Comments #5-#8 TC-1202..1205 / `t4015#125-#128`).
  - [x] AC5: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::color_moved`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::color_moved`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-16] Issue #846: Accumulate repeated --dirstat flags left-to-right and align --dirstat with -M and -C -C (t4047 / #846)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `DFP-09`
- **基线现状（`bf950be`）**：`DIFF-30` fixed `--dirstat` noncumulative leaf rollup and percentage math (`crates/libra-core/src/utils/diff_format.rs:58-285`) for vanilla `--dirstat`. Still missing/broken on `bf950be`: (1) `DiffArgs.dirstat` (`src/command/diff.rs:365-373`) uses `overrides_with = "dirstat"` on a single `Option<String>`, so repeated `--dirstat=files --dirstat=10 --dirstat=cumulative ... -X3` (Comment #3 TC-1219 / `t4047#8`) discards earlier parameters instead of merging left-to-right; (2) `--dirstat` has never been verified or aligned with `-M` and `-C -C` (copy detection added by DFP-09, `DEFER-DIFF-04`), specifically checking `is_exact_rename_without_hunks` (`diff_format.rs:181`) for exact copies (`copy from`/`copy to`, similarity 100%) and `files` mode counting of unchanged renames/copies across all 8 `t4047` cases.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & `DEFER-DIFF-04`: TC-1215 (`t/t4047-diff-dirstat.sh#4`) `diff --dirstat -M HEAD^..HEAD` and `diff --dirstat -C -C HEAD^..HEAD`.
  - Comment #1: TC-1216 (`t4047#5`) `diff -X -M` and `diff -X -C -C`.
  - Comment #2: TC-1217 (`t4047#6`) `diff --dirstat=changes,noncumulative,3` with `-M` and `-C -C`.
  - Comment #3: TC-1219 (`t4047#8`) repeated `--dirstat=files --dirstat=10 --dirstat=cumulative ... -X3` left-to-right override plus `-M` and `-C -C`.
  - Comment #4: TC-1220 (`t4047#10`) `diff --dirstat=0` with `-M` and `-C -C`.
  - Comment #5: TC-1223 (`t4047#14`) `diff --dirstat=0,cumulative` with `-M` and `-C -C`.
  - Comment #6: TC-1227 (`t4047#21`) `diff --dirstat-by-file=10` with `-M` and `-C -C`.
  - Comment #7: TC-1228 (`t4047#22`) `diff --dirstat=files,10` with `-M` and `-C -C`.
- **目标文件与锚点**：
  - `src/command/diff.rs:313-378,1048-1065`
  - `src/command/diff/render.rs:588-610`
  - `crates/libra-core/src/utils/diff_format.rs:58-290`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
- **实施步骤**：
  1. In `src/command/diff.rs:315-378` and `1048-1064`, change `dirstat` / `dirstat_by_file` / `cumulative` flag accumulation to preserve left-to-right CLI parameter order (using `ArgAction::Append` / ordered parameter list rather than `overrides_with = "dirstat"`) so `--dirstat=files --dirstat=10 --dirstat=cumulative --dirstat=changes --dirstat=noncumulative -X3` (and mixed `--dirstat`/`--dirstat-by-file`/`--cumulative`) applies every parameter in sequence.
  2. In `crates/libra-core/src/utils/diff_format.rs:180-285` and `src/command/diff/render.rs:588-610`, verify `is_exact_rename_without_hunks` handles exact copies (`copy from`/`copy to` with 0 hunks, similarity 100%) identically to exact renames under `changes`, `lines`, and `files` modes, matching Git's `t4047-diff-dirstat.sh` expected percentages for plain, `-M`, and `-C -C`.
  3. Add a reusable `t4047-diff-dirstat` fixture in `tests/command/diff_test.rs` verifying Body (TC-1215 `#4`) and all 7 comments (TC-1216 `#5`, TC-1217 `#6`, TC-1219 `#8`, TC-1220 `#10`, TC-1223 `#14`, TC-1227 `#21`, TC-1228 `#22`), each across all three invocations (plain, `-M`, `-C -C`).
  4. Update `COMPATIBILITY.md:260` and `docs/commands/diff.md` (EN + zh-CN) if needed, and sync `../libra-backend` (`--only diff`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Repeated `--dirstat` / `-X` options accumulate left-to-right (e.g. `--dirstat=files --dirstat=10 --dirstat=cumulative --dirstat=changes --dirstat=noncumulative -X3` merges into `files,10,cumulative,changes,noncumulative,3` instead of dropping earlier flags; Comment #3 TC-1219 / `t4047#8`).
  - [x] AC2: `--dirstat` / `-X` / `--dirstat-by-file` combine accurately with `-M` (rename detection) and `-C -C` (copy detection from DFP-09): unchanged exact renames/copies contribute 0 damage (`changes`/`lines`) and Git-exact file count rules (`files`), matching Git percentages across all 8 `t4047` cases (Body #4 + Comments #1-#7: #5, #6, #8, #10, #14, #21, #22).
  - [x] AC3: `t4047` fixture tests for TC-1215 (`#4`), TC-1216 (`#5`), TC-1217 (`#6`), TC-1219 (`#8`), TC-1220 (`#10`), TC-1223 (`#14`), TC-1227 (`#21`), and TC-1228 (`#22`) pass for plain, `-M`, and `-C -C` variants on both SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::dirstat`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::dirstat`
  - `cargo nextest run -p libra-core diff_format`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-17] Issue #847: Verify and test attached -X<param> dirstat options with -M and -C -C (t4047#7/#11/#15 / #847)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06 — unblocked by `DFP-09`/`DFP-16`; plain, `-M`, and `-C -C` attached `-X<param>` dirstat sub-cases all verified and closed) | **Priority**: `P2` | **Kind**: `verify_and_test` | **Depends on**: `DFP-09`, `DFP-16`
- **基线现状（`bf950be`）**：`DIFF-31` already landed attached `-X<param>` parsing (`-Xchanges,noncumulative,3`, `-X0`, `-X0,cumulative`) in `src/command/diff.rs:365-373` and `crates/libra-core/src/utils/diff_format.rs:58-95`. Only verification and regression test coverage for the `-M` and `-C -C` combinations across `t4047#7/#11/#15` (Body TC-1218 and Comments #1-#2 TC-1221/1224) remain once DFP-09 (`-C -C`) and DFP-16 (`--dirstat` `-M`/`-C -C` parity) land.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & `DEFER-DIFF-04`: TC-1218 (`t/t4047-diff-dirstat.sh#7`) `diff -Xchanges,noncumulative,3 -M HEAD^..HEAD` and `-Xchanges,noncumulative,3 -C -C HEAD^..HEAD`.
  - Comment #1 & `DEFER-DIFF-04`: TC-1221 (`t/t4047-diff-dirstat.sh#11`) `diff -X0 -M HEAD^..HEAD` and `-X0 -C -C HEAD^..HEAD`.
  - Comment #2 & `DEFER-DIFF-04`: TC-1224 (`t/t4047-diff-dirstat.sh#15`) `diff -X0,cumulative -M HEAD^..HEAD` and `-X0,cumulative -C -C HEAD^..HEAD`.
- **目标文件与锚点**：
  - `src/command/diff.rs:362-378`
  - `tests/command/diff_test.rs`
- **实施步骤**：
  1. Verify attached `-Xchanges,noncumulative,3`, `-X0`, and `-X0,cumulative` parse cleanly when followed immediately by `-M` or `-C -C` and `HEAD^..HEAD` (including after DFP-16's repeated-dirstat refactor).
  2. Add regression tests in `tests/command/diff_test.rs` reusing the `t4047` fixture to verify Body (TC-1218 `t4047#7`), Comment #1 (TC-1221 `t4047#11`), and Comment #2 (TC-1224 `t4047#15`) across plain, `-M`, and `-C -C` invocations.
  3. Confirm `COMPATIBILITY.md:260` and `docs/commands/diff.md` accurately describe attached `-X<param>` syntax.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra diff -Xchanges,noncumulative,3 HEAD^..HEAD`, `-Xchanges,noncumulative,3 -M HEAD^..HEAD`, and `-Xchanges,noncumulative,3 -C -C HEAD^..HEAD` emit Git-exact leaf dirstat rows (Body TC-1218 / `t4047#7`; Wave AC: plain, `-M`, and `-C -C` all verified).
  - [x] AC2: `libra diff -X0`, `-X0 -M`, and `-X0 -C -C` emit Git-exact 0%-threshold dirstat rows (Comment #1 TC-1221 / `t4047#11`; Wave AC: plain, `-M`, and `-C -C` all verified).
  - [x] AC3: `libra diff -X0,cumulative`, `-X0,cumulative -M`, and `-X0,cumulative -C -C` emit Git-exact cumulative 0%-threshold dirstat rows (Comment #2 TC-1224 / `t4047#15`; Wave AC: plain, `-M`, and `-C -C` all verified).
  - [x] AC4: Both SQLite and pure-Redb nextest runs pass cleanly across plain, `-M`, and `-C -C` variants.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::dirstat`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::dirstat`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-18] Issue #849: Auto-route outside-repo two-path libra diff to --no-index and honor GIT_CEILING_DIRECTORIES (#849)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-45` and `DIFF-46` implemented implicit `--no-index` routing when invoked INSIDE a repository with one or both paths outside the working tree (`src/command/diff.rs:1072-1088`), covering Body (TC-1240) and Comments #1/#3 (TC-1256/1326). Still broken on `bf950be`: (1) `src/command/diff.rs:1043-1045` unconditionally returns `DiffError::NotInRepo` (exit 128) BEFORE checking positional paths when invoked outside any repository without `--no-index`; (2) `crates/libra-core/src/utils/util.rs:765` (`try_get_paths_full_with_storage_lookup`) does NOT honor `GIT_CEILING_DIRECTORIES`, which upstream `t4035-diff-quiet.sh#17/#19/#21` relies on to establish an outside-repo directory. Consequently Comments #2 (TC-1257) and #4 (TC-1327) still fail.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #2: TC-1257 (`t/t4035-diff-quiet.sh#19`) `diff --quiet --ignore-space-at-eol a trailing-space/extra-space` invoked from outside any repository (`GIT_CEILING_DIRECTORIES`, without `--no-index`), currently failing exit 128 `DiffError::NotInRepo` at `src/command/diff.rs:1043-1045`.
  - Comment #4: TC-1327 (`t/t4035-diff-quiet.sh#17`) `diff --quiet a matching-file/extra-space` invoked from outside any repository (`GIT_CEILING_DIRECTORIES`, without `--no-index`), currently failing exit 128 `DiffError::NotInRepo` at `src/command/diff.rs:1043-1045`.
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/util.rs:758-860`
  - `src/command/diff.rs:1033-1089,2406-2470`
  - `src/cli.rs`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
  - `docs/commands/diff.md`
  - `docs/commands/zh-CN/diff.md`
- **实施步骤**：
  1. In `crates/libra-core/src/utils/util.rs:758-840` (`try_get_paths_full_with_storage_lookup`), parse `GIT_CEILING_DIRECTORIES` (splitting on `std::env::split_paths`, canonicalizing/normalizing entries, and honoring Git's longest-prefix ceiling rule) so upward `.libra` discovery stops at a ceiling directory and returns `ErrorKind::NotFound` (making `util::require_repo()` fail cleanly when running inside a test subdir whose ancestor has `.libra`).
  2. In `src/command/diff.rs:1033-1046` (`execute_safe`), when `util::require_repo().is_err()` and `!args.no_index`: collect positional paths (`args.pathspec` + `args.after_dashdash`); if `args.old.is_none() && args.new.is_none() && !args.staged && args.combined_revisions.is_empty()` and there are exactly 2 positional paths, route directly to `execute_no_index_safe(&args, output).await` (validating `--cc` rejection first); otherwise return `Err(CliError::from(DiffError::NotInRepo))`. Also check `src/cli.rs` preflight for `Commands::Diff` to confirm it does not abort with `NotInRepo` before `diff::execute_safe` runs.
  3. Verify `execute_no_index_safe` (`src/command/diff.rs:2406-2470`) honors `--quiet`, `--ignore-space-at-eol`, `--ignore-all-space`, and exit codes 0/1 cleanly when `in_repo == false`.
  4. Add integration tests in `tests/command/diff_test.rs` covering `t4035#17` (Comment #4 TC-1327) and `t4035#19` (Comment #2 TC-1257) invoked from an outside-repo directory (including with `GIT_CEILING_DIRECTORIES` beneath a parent repo), plus verify 0/1-arg outside-repo `diff` still exits 128.
  5. Update `COMPATIBILITY.md:260`, `docs/commands/diff.md` (EN + zh-CN), and sync `../libra-backend` (`--only diff`) to document implicit outside-repo two-path `diff` and `GIT_CEILING_DIRECTORIES`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Repository discovery in `crates/libra-core/src/utils/util.rs` (`try_get_paths_full_with_storage_lookup`) honors `GIT_CEILING_DIRECTORIES` (stopping upward `.libra` search at listed ceiling directories, matching Git's `setup.c:setup_git_directory_gently`), so running inside a subdirectory below a parent `.libra` with `GIT_CEILING_DIRECTORIES` set treats cwd as outside any repository.
  - [x] AC2: When `libra diff` is invoked WITHOUT `--no-index` from outside any repository with exactly 2 positional filesystem paths (and no `--staged`/`--old`/`--new`), it automatically routes to `execute_no_index_safe` (matching Git's implicit `--no-index` outside a repo) instead of exiting 128 `DiffError::NotInRepo`.
  - [x] AC3: Invoking `libra diff` outside any repository with 0 or 1 positional arguments STILL fails fatally with exit 128 (`DiffError::NotInRepo`), preserving `test_diff_cli_outside_repository_returns_fatal_128`.
  - [x] AC4: Comment #2 (TC-1257 / `t4035#19`: `diff --quiet --ignore-space-at-eol a trailing-space` -> 0, `a extra-space` -> 1 outside repo with `GIT_CEILING_DIRECTORIES`) and Comment #4 (TC-1327 / `t4035#17`: `diff --quiet a matching-file` -> 0, `a extra-space` -> 1 outside repo with `GIT_CEILING_DIRECTORIES`) plus Body/Comments #1/#3 pass on both SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::outside_repo`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::outside_repo`
  - `cargo nextest run -p libra-core util`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-19] Issue #850: Verify and test outside-repo diff --quiet --ignore-all-space under GIT_CEILING_DIRECTORIES (t4035#21 / #850)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `verify_and_test` | **Depends on**: `DFP-18`
- **基线现状（`bf950be`）**：`DIFF-46` already implemented `--quiet` + `--ignore-all-space` exit-code logic in `execute_no_index_safe` (`src/command/diff.rs:2406-2470`) and tested it when invoked from inside a repository (`quiet_outside_repo_diff_exits_one`). The only remaining blocker for Body TC-1241 (`t4035-diff-quiet.sh#21`) is `DiffError::NotInRepo` at `src/command/diff.rs:1043-1045` when running outside a repo under `GIT_CEILING_DIRECTORIES`, which DFP-18 directly resolves. Once DFP-18 lands, this card verifies and locks down TC-1241 with regression tests.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body: TC-1241 (`t/t4035-diff-quiet.sh#21`) `git diff --quiet --ignore-all-space a trailing-space/extra-space/never-match` invoked from `test-outside/non/git` (outside any repository, with `GIT_CEILING_DIRECTORIES`, without `--no-index`).
- **目标文件与锚点**：
  - `src/command/diff.rs:1033-1046,2406-2470`
  - `tests/command/diff_test.rs`
- **实施步骤**：
  1. Verify that after DFP-18 lands, `libra diff --quiet --ignore-all-space` from an outside-repo directory under `GIT_CEILING_DIRECTORIES` routes into `execute_no_index_safe` and honors `--ignore-all-space` whitespace normalization for exit status 0 vs 1.
  2. Add an explicit regression test in `tests/command/diff_test.rs` mirroring `t4035-diff-quiet.sh#21` (TC-1241): create `test-outside/non/git` under a temp parent repo with `GIT_CEILING_DIRECTORIES` set, verify exit 0 for `a trailing-space`, exit 0 for `a extra-space`, and exit 1 (empty stdout/stderr) for `a never-match`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Invoked from `test-outside/non/git` (outside any repository, with `GIT_CEILING_DIRECTORIES` set and NO `--no-index`), `libra diff --quiet --ignore-all-space a trailing-space` exits 0 with empty output, `a extra-space` exits 0 with empty output, and `a never-match` exits 1 with empty output (Body TC-1241 / `t4035-diff-quiet.sh#21`).
  - [x] AC2: Both SQLite and pure-Redb nextest runs pass cleanly with zero regressions on `quiet_outside_repo_diff_exits_one`.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::outside_repo`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::outside_repo`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-20] Issue #853: Fix rm -f on tracked file replaced by directory to complete diff -I t4013#216 (#853)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-22` and `DIFF-49` implemented `-I<regex>` hunk suppression across patch, raw, name-only, name-status, `--quiet`, and `--exit-code` (covering Body ACs #1-#3 and Comment #1 TC-1318 / `t4015#61`). Still broken on `bf950be`: Body AC #4 (`t4013-diff-various.sh#216` cleanup `libra rm -f file2` after tracked `file2` is replaced by a directory on disk) fails in `src/command/remove.rs:265-272, 528` (`matched_directory_prefixes` flags `workdir.join(&path).is_dir()` even when `file2` is an exact tracked file entry with no tracked children under `file2/`), and `remove.rs:428-435` calls `fs::remove_file(&path)` which fails with `IsADirectory` (`EISDIR`). `DIFF-22R` release gate also remains pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC #4: `t/t4013-diff-various.sh#216` (TC-1261) cleanup runs `git rm -f file2` after tracked file `file2` is replaced by an empty directory on disk, currently failing at `src/command/remove.rs:267-272, 428-435, 528` (`not removing 'file2' recursively without -r` and `EISDIR`).
  - Historical incomplete card: `plan-20261117-diff.md#DIFF-22R` (pending release/verification gate).
- **目标文件与锚点**：
  - `src/command/remove.rs:258-278,425-445,518-565`
  - `tests/command/remove_test.rs`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:218,260`
- **实施步骤**：
  1. In `src/command/remove.rs:518-560` (`matched_directory_prefixes`), only classify a pathspec root `p` as a recursive directory target when `matched_tracked_files` contains tracked paths strictly UNDER `p/` (i.e. `file.starts_with(format!("{p_str}/"))`), NOT when `p` itself is an exact tracked file that happens to be replaced by a directory on disk.
  2. In `src/command/remove.rs:425-438`, when removing a tracked file entry from the worktree (`!args.cached && !args.dry_run`), check `fs::symlink_metadata(&path)`: if it is a directory on disk (file replaced by directory), do NOT fail with `EISDIR` — attempt `fs::remove_dir(&path)` if empty (or silently skip if non-empty, matching Git's `remove_file_from_index` + `unlink_or_warn` / `rmdir` cleanup behavior in `t4013#216`) while still removing the entry from the index.
  3. Add an integration test in `tests/command/diff_test.rs` and `tests/command/remove_test.rs` reproducing the entire `t4013-diff-various.sh#216` sequence (including replacing tracked `file2` with an empty directory, running `diff --raw/--name-only/--name-status --ignore-blank-lines -I".*"`, `diff --quiet -I".*"`, and cleanup `libra rm -f file2`), plus a control test ensuring `libra rm dir` without `-r` on a directory with tracked children still fails.
  4. Verify `COMPATIBILITY.md:218,260` accurately reflect `rm -f` and `diff -I` behavior; sync `docs/commands/{rm,diff}.md` (EN + zh-CN) and `../libra-backend` if updated.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: When a tracked file `file2` has been replaced on disk by an empty directory, `libra rm -f file2` (without `-r`) removes `file2` from the index (and removes the empty directory or handles `IsADirectory` matching Git's `rm.c`), exiting 0 instead of `not removing 'file2' recursively without -r` or `EISDIR` (Body AC #4 TC-1261 / `t4013-diff-various.sh#216`).
  - [x] AC2: Genuine recursive directory removal (`libra rm dir` where tracked files exist at `dir/...` without `-r`) STILL fails with `not removing 'dir' recursively without -r`.
  - [x] AC3: Full `t4013-diff-various.sh#216` flow (`diff --raw/--name-only/--name-status --ignore-blank-lines -I".*"`, `diff --quiet -I".*"`, and cleanup `rm -f file2`) plus `t4015#61` (`diff -I. --exit-code`) pass on both SQLite and pure-Redb (`DIFF-22R` closeout satisfied).
- **验证命令**：
  - `cargo nextest run --test command_test remove_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test remove_test`
  - `cargo nextest run --test command_test diff_test::ignore_matching_lines`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::ignore_matching_lines`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-21] Issue #855: Add --[no-]indent-heuristic to blame, diff-tree, and diff-index (t4061#10/#12/#16/#18/#22 / #855)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-10` implemented `--indent-heuristic` / `--no-indent-heuristic` in `src/command/diff.rs:623` (covering Body TC-1272 and Comments #1-#2 TC-1273/1274). Still missing on `bf950be`: (1) `BlameArgs` (`src/command/blame.rs:78`) has NO `--indent-heuristic` or `--no-indent-heuristic` flags and `compute_equal_pairs` (`blame.rs:209-245`) does not apply indent-heuristic hunk compaction (Comments #3-#4 TC-1275/1276); (2) `DiffTreeArgs` (`src/command/diff_plumbing.rs:47-123`) and `DiffIndexArgs` (`src/command/diff_plumbing.rs:128-159`) both lack `--indent-heuristic` / `--no-indent-heuristic` (Comments #5-#7 TC-1279/1280/1283).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #3: TC-1275 (`t/t4061-diff-indent.sh#10`) `libra blame --indent-heuristic old..new -- spaces.txt` rejected (`BlameArgs` lacks `--indent-heuristic`).
  - Comment #4: TC-1276 (`t/t4061-diff-indent.sh#12`) `libra blame --no-indent-heuristic old..new -- spaces.txt` rejected (`BlameArgs` lacks `--no-indent-heuristic`).
  - Comment #5: TC-1279 (`t/t4061-diff-indent.sh#16`) `libra diff-tree --indent-heuristic -p old new -- spaces.txt` rejected (`DiffTreeArgs` lacks `--indent-heuristic`).
  - Comment #6: TC-1280 (`t/t4061-diff-indent.sh#18`) `libra diff-tree --no-indent-heuristic -p old new -- spaces.txt` rejected (`DiffTreeArgs` lacks `--no-indent-heuristic`).
  - Comment #7: TC-1283 (`t/t4061-diff-indent.sh#22`) `libra diff-index --indent-heuristic -p old -- spaces.txt` rejected (`DiffIndexArgs` lacks `--indent-heuristic`).
- **目标文件与锚点**：
  - `src/command/blame.rs:78-260`
  - `src/command/diff_plumbing.rs:47-160,650-720,1080-1160`
  - `src/command/diff.rs:620-640`
  - `tests/command/blame_test.rs`
  - `tests/command/diff_plumbing_test.rs`
  - `COMPATIBILITY.md:261,262,267`
  - `docs/commands/blame.md`
  - `docs/commands/zh-CN/blame.md`
  - `docs/commands/diff-tree.md`
  - `docs/commands/zh-CN/diff-tree.md`
  - `docs/commands/diff-index.md`
  - `docs/commands/zh-CN/diff-index.md`
- **实施步骤**：
  1. Extract or expose the shared indent-heuristic hunk-shifting function used by `src/command/diff.rs` so both `diff` and `blame` share identical Git `xdiff/xdiffi.c` indent-heuristic scoring (`measure_split` / empty-line & indentation shift).
  2. In `src/command/blame.rs:78-250`, add `--indent-heuristic` and `--no-indent-heuristic` (with `overrides_with` last-one-wins) to `BlameArgs`, resolve `diff.indentHeuristic` config via storage-agnostic `ConfigKv` when neither flag is passed (default `true` matching Git), and apply the shared indent-heuristic shift to diff edit regions before extracting `compute_equal_pairs` for line-ownership migration.
  3. In `src/command/diff_plumbing.rs:47-160`, add `--indent-heuristic` and `--no-indent-heuristic` (with `overrides_with` last-one-wins) to both `DiffTreeArgs` and `DiffIndexArgs`, and pass the active flag into `argv` in `execute_diff_tree_safe` and `execute_diff_index_safe` before calling `run_via_diff`.
  4. Add integration tests in `tests/command/blame_test.rs` (`t4061#10` & `#12`: `spaces.txt` attribution with `--indent-heuristic` vs `--no-indent-heuristic`) and `tests/command/diff_plumbing_test.rs` (`t4061#16`, `#18`, `#22`: `diff-tree` and `diff-index` with `--indent-heuristic` and `--no-indent-heuristic`).
  5. Update `COMPATIBILITY.md:261,262,267`, `docs/commands/{blame,diff-tree,diff-index}.md`, `docs/commands/zh-CN/{blame,diff-tree,diff-index}.md`, `docs/development/commands/{blame,diff-tree,diff-index}.md`, and sync `../libra-backend` (`--only blame diff-tree diff-index`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra blame` accepts `--indent-heuristic` and `--no-indent-heuristic` (last-one-wins, defaulting to `diff.indentHeuristic` config / `true`), applying Git's indent-heuristic hunk shifting to parent-vs-child diff alignment so `blame --indent-heuristic old..new -- spaces.txt` and `blame --no-indent-heuristic old..new -- spaces.txt` match Git attribution (Comments #3-#4: TC-1275 / `t4061#10`, TC-1276 / `t4061#12`).
  - [x] AC2: `libra diff-tree` accepts `--indent-heuristic` and `--no-indent-heuristic` (last-one-wins) and forwards them to the shared diff engine so `diff-tree --[no-]indent-heuristic -p old new -- spaces.txt` matches Git (Comments #5-#6: TC-1279 / `t4061#16`, TC-1280 / `t4061#18`).
  - [x] AC3: `libra diff-index` accepts `--indent-heuristic` and `--no-indent-heuristic` (last-one-wins) and forwards them to the shared diff engine so `diff-index --indent-heuristic -p old -- spaces.txt` matches Git (Comment #7: TC-1283 / `t4061#22`).
  - [x] AC4: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md:261,262,267`, `docs/commands/{blame,diff-tree,diff-index}.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test blame_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test blame_test`
  - `cargo nextest run --test command_test diff_plumbing_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_plumbing_test`
  - `cargo nextest run --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-22] Issue #856: Support applying non-rename cross-path --no-index patches (a/pre -> b/post) in libra apply (t4065#5 / #856)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-43` fixed `libra diff --no-index pre post` to emit `diff --git a/pre b/post`, `--- a/pre`, `+++ b/post` (Body AC #1), but explicitly excluded `libra apply`. On `bf950be`, `src/command/apply.rs:6373-6379` (`patch_target`) unconditionally selects `new_raw` (`post`) for non-deletion git diffs when no `rename from`/`rename to` metadata is present, causing `libra apply diff` after `mv post expected_post` to fail with `error: cannot inspect patch target 'post': No such file or directory` (failing Body AC #2-#3 / TC-1301 / `t4065#5`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC #2 & AC #3: `libra apply diff` fails on the `diff --git a/pre b/post` patch generated by `libra diff --no-index --anchored=a --anchored=c pre post` after `mv post expected_post` (`error: cannot inspect patch target 'post': No such file or directory`, TC-1301 / `t4065-diff-anchored.sh#5`).
- **目标文件与锚点**：
  - `src/command/apply.rs:4265-4330,4635-4690,6360-6430`
  - `tests/command/apply_test.rs`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:214`
- **实施步骤**：
  1. Inspect `src/command/apply.rs:6361-6420` (`patch_target`) and its callers (file reading, `--check`, `--stat`, and write-out): distinguish `source_path` (from `old_raw` when `old_raw != Some("/dev/null")`) and `dest_path` (from `new_raw` when `new_raw != Some("/dev/null")`), validating both through `strip_validated_raw_path(..., strip)` to preserve path-traversal/symlink guards.
  2. When a git-style patch has `old_path != new_path` and neither side is `/dev/null` and there are no explicit `rename from`/`rename to` or `copy from`/`copy to` headers (a `--no-index` two-file patch): read the pre-image from `old_path` (`pre`), apply hunks in memory, and write the post-image to `new_path` (`post`) (creating `post` if absent without deleting `pre`, matching Git's `apply.c` behavior for `t4065#5`; under `-R` reverse, swap source and destination accordingly).
  3. Ensure `--check`, `--stat`, `--numstat`, and `--summary` handle differing `old_path`/`new_path` non-rename patches cleanly without failing when `new_path` is absent.
  4. Add an integration test in `tests/command/apply_test.rs` (and `tests/command/diff_test.rs`) reproducing `t4065-diff-anchored.sh#5` verbatim: `libra diff --no-index --anchored=a --anchored=c pre post`, move `post` to `expected_post`, run `libra apply`, and assert `post == expected_post` and `pre` remains intact.
  5. Update `COMPATIBILITY.md:214` if needed to document `--no-index` cross-path patch application.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra apply` applies a `diff --git a/<old> b/<new>` patch (with `--- a/<old>` and `+++ b/<new>` and NO `rename from`/`rename to` headers, as produced by `diff --no-index pre post`) by reading source content from `<old>` (`pre`) and writing the patched output to `<new>` (`post`) even when `<new>` does not exist on disk (Body AC #2 & AC #3: TC-1301 / `t4065-diff-anchored.sh#5`).
  - [x] AC2: Existing `libra apply` semantics for same-path modify, add (`/dev/null` -> `b/f`), delete (`a/f` -> `/dev/null`), and explicit `rename from`/`rename to` patches remain unchanged and preserve path-traversal safety checks on both `<old>` and `<new>`.
  - [x] AC3: End-to-end test `libra diff --no-index --anchored=a --anchored=c pre post >diff && mv post expected_post && libra apply diff` leaves `post` byte-identical to `expected_post` on both SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --test command_test apply_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test apply_test`
  - `cargo nextest run --test command_test diff_test::no_index`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-23] Issue #859: Pass live worktree path to GIT_EXTERNAL_DIFF and verify typechange & --output (t4020#5/#6 / #859)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-48` wired `GIT_EXTERNAL_DIFF` for regular-file modifications and `--relative=subdir` (`src/command/diff.rs:7470-7626`, Body TC-1313). Still broken/unverified on `bf950be`: (1) `apply_external_diff` (`src/command/diff.rs:7504-7550`) unconditionally copies worktree files into a `NamedTempFile` and passes `/tmp/.tmp...` as `$5` (`new-file`) instead of the live worktree filename (`file`), breaking Comment #2 (`t4020#5` TC-1336 `cut -d" " -f1,3- <out` which keeps `$5`!); (2) Comment #1 (`t4020#6` TC-1331: typechange `100644` -> `120000` symlink with `GIT_EXTERNAL_DIFF=echo` and `--no-ext-diff`) and Comment #2 (`--output=out` with `GIT_EXTERNAL_DIFF=echo`) have zero tests in `tests/command/diff_test.rs`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1: TC-1331 (`t/t4020-diff-external.sh#6`) `GIT_EXTERNAL_DIFF=echo` on typechange diff (`100644` regular file -> `120000` symlink) and `--no-ext-diff` parity not covered by `DIFF-48`.
  - Comment #2: TC-1336 (`t/t4020-diff-external.sh#5`) `GIT_EXTERNAL_DIFF=echo` with `--output=out` and `cut -d" " -f1,3- <out`; `apply_external_diff` (`src/command/diff.rs:7504-7550`) materializes live worktree files into `/tmp/.tmp...` instead of passing worktree path `file` as `$5`.
- **目标文件与锚点**：
  - `src/command/diff.rs:7470-7626`
  - `src/command/diff/render.rs:227-260,432-445`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:260`
- **实施步骤**：
  1. In `src/command/diff.rs:7504-7550` (`apply_external_diff`'s `materialize` closure), when `is_worktree` is true and the path on disk is a regular file (check `std::fs::symlink_metadata(wt_path)` — NOT a symlink, since Git materializes symlink targets to a temp file containing the link target text!), pass the worktree path string directly (`wt_path.to_string_lossy().into_owned()`, or relative-stripped path when appropriate — match Git's `diff.c:prepare_temp_file` which passes `name` directly for worktree regular files and reuses a temp file for blobs and symlinks) with `None` for the temp-file handle, keeping all-zero hex and `worktree_file_mode(wt_path)`.
  2. Verify symlink typechange (`100644` -> `120000`) handling in `apply_external_diff`: ensure `old_mode` is `100644` and `new_mode` is `120000`, the symlink side is materialized as a temp file containing the symlink target bytes (not following the symlink), and `--no-ext-diff` bypasses `apply_external_diff` to emit the built-in typechange patch identically to plain `libra diff`.
  3. Verify `render_diff_output` (`src/command/diff/render.rs:432-443`) + `--output=<file>` (`write_diff_output_file`) writes external-diff stdout verbatim into `--output=out` while keeping stdout empty.
  4. Add integration tests in `tests/command/diff_test.rs` mirroring `t4020-diff-external.sh#5` (TC-1336: `GIT_EXTERNAL_DIFF=echo libra diff --output=out`, empty stdout, `cut -d" " -f1,3-` asserting `$5 == "file"`, `$6 == 40 zeros`, `$7 == "100644"`) and `#[cfg(unix)]` `t4020-diff-external.sh#6` (TC-1331: regular file replaced by symlink `120000` with `GIT_EXTERNAL_DIFF=echo` and `--no-ext-diff`).
  5. Update `COMPATIBILITY.md:260` / `docs/commands/diff.md` if needed, and sync `../libra-backend` (`--only diff`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: In `apply_external_diff`, when a side is a live working-tree regular file (not a symlink or missing file), `$5` (`new-file`, or `$2` under `-R`) receives the repo/worktree path (e.g. `file`) rather than a `/tmp/.tmp...` `NamedTempFile` path, matching Git's `prepare_temp_file` (`diff.c`) so `GIT_EXTERNAL_DIFF=echo libra diff --output=out` produces empty stdout and `cut -d" " -f1,3- <out` matches Git byte-for-byte (Comment #2 TC-1336 / `t4020-diff-external.sh#5`).
  - [x] AC2: For typechange diffs (`100644` regular file -> `120000` symlink, or vice versa), `GIT_EXTERNAL_DIFF=echo libra diff` invokes the external helper with accurate modes (`100644` and `120000`) and `cut -d" " -f1,3-4,6- <out` matches Git, while `GIT_EXTERNAL_DIFF=echo libra diff --no-ext-diff` disables the helper and matches plain `libra diff` (Comment #1 TC-1331 / `t4020-diff-external.sh#6`).
  - [x] AC3: `GIT_EXTERNAL_DIFF` with `--relative=subdir` (Body TC-1313 / `t4045#35`) remains green on both SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --test command_test diff_test::external_diff`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test diff_test::external_diff`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-24] Issue #886: Fold long From: (and general) headers at 78 columns under --no-encode-email-headers (TC-1469 / #886)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`FPG-29` implemented 78-column `Subject:` folding (`wrap_subject_plain` at `src/command/format_patch.rs:4063-4130`) for long ASCII and RFC 2047 subjects (covering Body TC-1467). Still missing on `bf950be`: `format_from_header` (`src/command/format_patch.rs:4041-4057`) only folds when `encode_email_headers && needs_rfc2047_encoding(name)` is true; line 4056 returns an unfolded single line `format!("{PREFIX}{name} <{email}>\n")` whenever `--no-encode-email-headers` is passed (or for long pure-ASCII author names), breaking Comment #1 (TC-1469 / `t4014`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1: TC-1469 (`t/t4014-format-patch.sh` "format-patch wraps extremely long from-header (non-ASCII without Q-encoding)") — `format_from_header` (`src/command/format_patch.rs:4056`) emits an unfolded single line when `encode_email_headers` is false (and for long ASCII names) instead of folding at 78 columns with 1-space continuation indents.
- **目标文件与锚点**：
  - `src/command/format_patch.rs:1440-1460,2485-2505,4037-4140`
  - `tests/command/format_patch_test.rs`
- **实施步骤**：
  1. Inspect `format_from_header` (`src/command/format_patch.rs:4041-4057`) and `wrap_subject_plain` (`format_patch.rs:4063-4135`): generalize `wrap_subject_plain` into a shared `wrap_mail_header_plain(prefix: &str, value: &str) -> String` helper (matching Git's `pretty.c:strbuf_add_wrapped_bytes` with 78-column limit, 1-space continuation indent, and Unicode display width via `unicode_width`).
  2. In `format_from_header` (`format_patch.rs:4056`), when RFC 2047 encoding is not applied (either `--no-encode-email-headers` or pure ASCII), format `let value = format!("{name} <{email}>");` and return `format!("{}\n", wrap_mail_header_plain(PREFIX, &value))` — verify that for the exact Comment #1 repro (`Foö Bar ... <a@b>`, 176 bytes), line widths match Git's `77, 76, 34` (note Git's `utf8_width` counts `ö` as 1 column, matching `unicode_width`, and check whether `col >= 78` vs `col > 78` produces exact 77/76/34 line breaks!).
  3. Check `format_patch.rs` for any other generated headers (`To:`, `Cc:`, in-body `From:` when `--from` differs from author) and apply the same plain header folding helper where Git wraps them.
  4. Add unit and integration tests in `tests/command/format_patch_test.rs` reproducing Comment #1 (TC-1469: 176-byte non-ASCII `From:` with `--no-encode-email-headers`, asserting exact wrapped lines and lengths `77, 76, 34`), long ASCII `From:`, and short single-line `From:` controls.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: With `--no-encode-email-headers`, a long non-ASCII (or ASCII) `From:` header folds at <= 78 display columns on word boundaries with single-space continuation indents (matching Git's `77, 76, 34` line lengths on the 176-byte `Foö Bar ... <a@b>` repro in Comment #1 / TC-1469 / `t4014`).
  - [x] AC2: Other generated mail headers (`To:`, `Cc:`, `Reply-To:`, `In-Reply-To:`, `Subject:`) also fold cleanly when exceeding 78 columns without corrupting short headers (short headers stay on a single line) or RFC 2047 encoded headers (breaks stay between encoded words).
  - [x] AC3: Existing `Subject:` ASCII and RFC 2047 folding tests (`FPG-29`, TC-1467) and new `From:` folding tests pass on both SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --test command_test format_patch_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test format_patch_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-25] Issue #891: Implement format-patch --description-file <path> cover-letter composition (TC-1504 / #891)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`FPG-24`, `FPG-25`, `FPG-33`, and `FPG-60` implemented `branch.<name>.description`, `format.coverFromDescription`, `--cover-from-description`, and non-empty cover-letter `From:` (`src/command/format_patch.rs:193, 1027, 2319-2360, 3625-3635`), covering Body and Comment #1. Still missing on `bf950be`: `--description-file <path>` does NOT exist anywhere in `FormatPatchArgs` (`src/command/format_patch.rs`), causing `libra format-patch --stdout --cover-letter --description-file description.txt main` to fail with `LBR-CLI-002` exit 129 (Comment #2 TC-1504).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #2: TC-1504 (`t/t4014-format-patch.sh` "cover letter with --description-file") — `--description-file <path>` CLI option is missing from `FormatPatchArgs` (rejected with `LBR-CLI-002`) and not composed with `--cover-from-description` and `branch.<name>.description`.
- **目标文件与锚点**：
  - `src/command/format_patch.rs:185-210,1020-1040,2315-2420`
  - `tests/command/format_patch_test.rs`
  - `tests/compat/format_patch_flag_surface.rs`
  - `COMPATIBILITY.md:257`
  - `docs/commands/format-patch.md`
  - `docs/commands/zh-CN/format-patch.md`
- **实施步骤**：
  1. Add `#[clap(long = "description-file", value_name = "FILE")] pub description_file: Option<PathBuf>` to `FormatPatchArgs` (`src/command/format_patch.rs:185-205`).
  2. In the cover-letter description loader (`src/command/format_patch.rs:2319-2380`), if `args.description_file` is `Some(path)`, read UTF-8 file contents via `std::fs::read_to_string(&path)` (returning `FormatPatchError::OutputWrite`/fatal IO read error exit 128 if unreadable) and use it instead of `branch.<name>.description`, feeding the resulting text through the exact same `cover_from_description` mode splitter (`default`, `auto`, `subject`, `message`, `none`).
  3. Ensure `--description-file` works cleanly when HEAD is detached or on a branch without `branch.<name>.description` configured, and respects `format.coverFromDescription` / `--cover-from-description` overrides identically on both SQLite and pure-Redb.
  4. Add integration tests in `tests/command/format_patch_test.rs` mirroring `t4014` "cover letter with --description-file" (TC-1504: `--cover-from-description auto --description-file description.txt` with `subject from file\n\nbody from file`, asserting `*** BLURB HERE ***` is absent, subject and body appear, and `--description-file` overrides `branch.<name>.description`), plus missing-file error test.
  5. Update `COMPATIBILITY.md:257`, `docs/commands/format-patch.md`, `docs/commands/zh-CN/format-patch.md`, `docs/development/commands/format-patch.md`, and sync `../libra-backend` (`--only format-patch`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra format-patch` accepts `--description-file <path>` (reading the file contents as the cover-letter description, failing cleanly with exit 128 on missing/unreadable file; Comment #2 TC-1504 / `t4014`).
  - [x] AC2: `--description-file <path>` overrides `branch.<name>.description` and composes with `--cover-from-description <default|auto|subject|message|none>` and `format.coverFromDescription` per Git's exact precedence (`default`: blurb replaced, `*** SUBJECT HERE ***` kept; `auto`/`subject`: first paragraph used as subject when short / unconditionally for `subject`, rest as blurb; `message`: full text in blurb and subject per Git; `none`: placeholders kept).
  - [x] AC3: Cover letter carries a non-empty `From: Name <email>` header, and all `t4014` cover-letter cases (Body TC-1484, Comment #1 TC-1485, Comment #2 TC-1504) pass on both SQLite and pure-Redb.
  - [x] AC4: `COMPATIBILITY.md:257`, `docs/commands/format-patch.md` (EN + zh-CN), `docs/development/commands/format-patch.md`, and `../libra-backend` (`--only format-patch`) are synced.
- **验证命令**：
  - `cargo nextest run --test command_test format_patch_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test format_patch_test`
  - `cargo nextest run --test compat_format_patch_flag_surface --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-26] Issue #905: Emit diffstat --summary lines (rename/create/delete/mode) in format-patch cover letters and patches (#905)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`FPG-58`, `FPG-13`, and `FPG-39` implemented the cover-letter template, series diffstat (`src/command/format_patch.rs:2585-2608`), and rename-option inheritance (`-M`/`--no-renames`). Still missing on `bf950be`: `format_patch.rs:2602` (cover letter) and `format_patch.rs:3366` (individual patches) only call `render::format_diff_stat_output(&output)` and NEVER append `render::format_diff_summary(&output)` (`src/command/diff/render.rs:612-667`), so ` rename file => foo (100%)`, ` create mode ...`, and ` delete mode ...` lines are omitted (`DEFER-FPG-03` / `DEFER-FP-02`, blocking Body AC #1 / TC-1541).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1, AC #1, `DEFER-FPG-03`, `DEFER-FP-02`: cover letter and patch diffstat omit `--summary` lines (`rename file => foo (100%)`, `create mode ...`, `delete mode ...`, `mode change ...`), blocking full closure of #905 (TC-1541).
- **目标文件与锚点**：
  - `src/command/diff/render.rs:612-668`
  - `src/command/format_patch.rs:2585-2615,3355-3388`
  - `tests/command/format_patch_test.rs`
  - `COMPATIBILITY.md:257`
  - `docs/commands/format-patch.md`
  - `docs/commands/zh-CN/format-patch.md`
- **实施步骤**：
  1. Expose `format_diff_summary` in `src/command/diff/render.rs:612` as `pub(crate)` (alongside `format_diff_stat_output`) and verify `summary_line` (`render.rs:621-667`) emits exact Git lines (` rename file => foo (100%)`, ` copy ...`, ` create mode 100644 ...`, ` delete mode 100644 ...`, ` mode change ...`).
  2. In `src/command/format_patch.rs:2585-2608` (cover-letter series diffstat) and `src/command/format_patch.rs:3366-3373` (individual patch diffstat), append `format_diff_summary(&output)` directly below `format_diff_stat_output(&output)` (separated by `\n` when summary is non-empty), matching Git's `DIFF_FORMAT_DIFFSTAT | DIFF_FORMAT_SUMMARY` default in `builtin/log.c:cmd_format_patch`. Also check root-commit fallback (`format_patch.rs:3374-3383`) so root commits emit ` create mode <mode> <path>` summary lines as well.
  3. Verify `--no-stat` / `-p` suppresses both stat and summary blocks in cover letters and patches, and verify `--numstat` continues emitting numstat without spurious summary duplication unless requested.
  4. Add integration tests in `tests/command/format_patch_test.rs` mirroring `t4014` "cover-letter inherits diff options" and Issue #905 repro verbatim (rename `file` -> `foo`, assert cover letter contains `file => foo | 0`, `1 file changed, 0 insertions(+), 0 deletions(-)`, and `rename file => foo (100%)`; assert `-p`/`--no-stat` omits the block; assert create/delete mode summary lines appear).
  5. Update `COMPATIBILITY.md:257` and `docs/commands/format-patch.md` (EN + zh-CN) to remove the `DEFER-FPG-03` diffstat-summary caveat, and sync `../libra-backend` (`--only format-patch`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra format-patch --cover-letter -o p1 -1` on a rename commit emits ` file => foo | 0`, ` 1 file changed, 0 insertions(+), 0 deletions(-)`, AND ` rename file => foo (100%)` after the commit list and before `-- \n<version>` (Body Expected #1 & AC #1: TC-1541 / `t4014` "cover-letter inherits diff options"; closes `DEFER-FPG-03` / `DEFER-FP-02`).
  - [x] AC2: Cover-letter and individual patch diffstat blocks also emit `--summary` lines for `create mode <mode> <path>`, `delete mode <mode> <path>`, `mode change <old> => <new> <path>`, and `copy <old> => <new> (<pct>%)` matching Git's `format-patch` (`DIFF_FORMAT_DIFFSTAT | DIFF_FORMAT_SUMMARY`).
  - [x] AC3: `--no-stat` / `-p` suppresses both the diffstat and summary lines in cover letters and patches (Body AC #2).
  - [x] AC4: Both SQLite and pure-Redb nextest runs pass, and `COMPATIBILITY.md:257`, `docs/commands/format-patch.md` (EN + zh-CN), and `../libra-backend` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test format_patch_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test format_patch_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-27] Issue #906: Align invalid format.coverFromDescription and --cover-from-description exit code to 128 and Git diagnostic (#906)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`FPG-25` and `FPG-33` added validation for `--cover-from-description` (`src/command/format_patch.rs:776-783`) and `format.coverFromDescription` (`format_patch.rs:714-715, 742-744, 3625-3634`). Still divergent on `bf950be`: both `validate_cli_args` (`StableErrorCode::CliInvalidArguments`, `LBR-CLI-002`) and `FormatPatchError::InvalidCoverMode` (`StableErrorCode::CliInvalidTarget`, `LBR-CLI-003`) exit with **129** instead of Git's **128** (`DEFER-FPG-04`), and their message format is `invalid cover from description mode '{0}'` rather than Git's `fatal: {0}: invalid cover from description mode`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3, AC #1, AC #2, & `DEFER-FPG-04`: invalid `format.coverFromDescription` and `--cover-from-description garbage` currently exit 129 (`LBR-CLI-002`/`LBR-CLI-003`) instead of Git's exit 128 (`fatal: garbage: invalid cover from description mode`).
- **目标文件与锚点**：
  - `src/command/format_patch.rs:714-745,775-784,3625-3635`
  - `tests/command/format_patch_test.rs`
  - `COMPATIBILITY.md:257`
- **实施步骤**：
  1. In `src/command/format_patch.rs:714-715, 742-744`, change `FormatPatchError::InvalidCoverMode` message to `"{0}: invalid cover from description mode"` and add `.with_exit_code(128)` on its `CliError` conversion (keeping `StableErrorCode::CliInvalidTarget` or appropriate stable code while explicitly overriding exit code to 128 via `with_exit_code(128)` per `crates/libra-core/src/utils/error.rs:35`).
  2. In `src/command/format_patch.rs:776-783` (`validate_cli_args`), change invalid CLI `--cover-from-description <mode>` to `CliError::fatal(format!("{mode}: invalid cover from description mode")).with_exit_code(128).with_stable_code(StableErrorCode::CliInvalidArguments)` so it exits 128 before any repository repair or patch file write.
  3. Verify invalid `format.coverFromDescription` is also rejected BEFORE writing any patch files (even when `--cover-letter` is active or not, matching Git's config callback validation).
  4. Update/add tests in `tests/command/format_patch_test.rs` asserting exact exit code **128**, stderr containing `garbage: invalid cover from description mode`, and zero patch files written for both config and CLI invalid values (`t4014` TC-1544), and check `COMPATIBILITY.md:257`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra config format.coverFromDescription garbage` followed by `libra format-patch --cover-letter main` exits with code **128** (NOT 129), prints `fatal: garbage: invalid cover from description mode` on stderr, and writes zero patch files (Body AC #1).
  - [x] AC2: `libra format-patch --cover-letter --cover-from-description garbage main` exits with code **128** (NOT 129), prints `fatal: garbage: invalid cover from description mode` on stderr, and writes zero patch files (Body AC #2).
  - [x] AC3: Valid modes (`default`, `auto`, `none`, `message`, `subject`) continue working identically via config and CLI (CLI overriding config; Body AC #3), and `t4014` "cover letter with invalid --cover-from-description and config" passes on both SQLite and pure-Redb (Body AC #4).
- **验证命令**：
  - `cargo nextest run --test command_test format_patch_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test format_patch_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [DFP-28] Issue #913: Wire per-driver diff.<driver>.funcname/xfuncname into format-patch, show, and log -p (#913)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DIFF-11` added default hunk-header function context across `diff`, `show`, `log -p`, and `format-patch`, and wired `.gitattributes` `diff=<driver>` + `diff.<driver>.xfuncname`/`funcname` for `diff` (`src/command/diff/compare.rs:1089-1135`). Still missing on `bf950be`: `src/command/log.rs:6852-6866` (`generate_diff_with_options`, shared by `format-patch`, `show`, and `log -p`) hard-codes `None` as the regex parameter to `diff::append_function_context_with_regex`, explicitly deferring per-driver `funcname`/`xfuncname` to `DEFER-DIFF-15`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1 & #2 & `DEFER-DIFF-15`: user-supplied per-driver `diff.<driver>.funcname` / `xfuncname` pattern support in `format-patch`, `show`, and `log -p` (`src/command/log.rs:6852-6866` passes `None` regex).
- **目标文件与锚点**：
  - `src/command/diff/compare.rs:1085-1140`
  - `src/command/diff.rs:8875-8926`
  - `src/command/log.rs:6835-6875`
  - `src/command/format_patch.rs:3350-3388`
  - `tests/command/format_patch_test.rs`
  - `tests/command/log_test.rs`
  - `tests/command/show_test.rs`
  - `COMPATIBILITY.md:257,260`
- **实施步骤**：
  1. Inspect the per-driver `diff.<driver>.xfuncname`/`funcname` lookup + regex compilation logic in `src/command/diff/compare.rs:1089-1135` (and `src/command/grep.rs:1294-1350`) and extract a shared `pub(crate)` helper (e.g. `resolve_funcname_regex_for_path(path: &Path, driver_cache: &...)`) that resolves `.gitattributes` `diff=<driver>` and reads `diff.<driver>.xfuncname` (preferred) / `diff.<driver>.funcname` via storage-agnostic `ConfigKv` (supporting `-c` overrides and working identically on SQLite and pure-Redb).
  2. In `src/command/log.rs:6852-6866` (`generate_diff_with_options`), load the per-path driver funcname regex once per commit-diff batch (caching compiled regexes per driver name to avoid repeated config/regex work) and pass `driver_regex.as_ref()` into `diff::append_function_context_with_regex(..., replace_existing: false)`. Also verify the `diff::run_diff_for_service` path in `src/command/format_patch.rs:3350-3372` already exercises `compare.rs:1089-1135` so BOTH `format-patch` paths (non-root via `diff` and root via `log`) honor per-driver `funcname`/`xfuncname`.
  3. Add integration tests across `tests/command/format_patch_test.rs`, `tests/command/log_test.rs`, and `tests/command/show_test.rs` configuring `.gitattributes` `*.custom diff=mycustom` + `diff.mycustom.xfuncname` (and `funcname` fallback), asserting `@@ ... @@ <custom_header>` appears in `format-patch -p`, `show`, and `log -p` (plus root-commit `format-patch --root`).
  4. Update `COMPATIBILITY.md:257,260` and `docs/commands/{diff,format-patch,log,show}.md` (EN + zh-CN) if `DEFER-DIFF-15` was documented, and sync `../libra-backend` if docs changed.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: With `.gitattributes` mapping `*.ext diff=<driver>` and `diff.<driver>.xfuncname` or `diff.<driver>.funcname` configured, `libra format-patch`, `libra show`, and `libra log -p` (as well as `libra diff`) all emit the driver-matched function context after the closing `@@` of hunk headers (Body Expected #1 & #2; closes `DEFER-DIFF-15`).
  - [x] AC2: When no custom driver matches, default `utils::funcname` heuristic continues emitting `@@ -4,3 +4,6 @@ C` (and stays empty when no suitable preceding line exists; Body Expected #3 & AC #1-#3).
  - [x] AC3: Driver config lookup uses storage-agnostic `ConfigKv` (honoring `-c` overrides and working identically on both SQLite and pure-Redb) and passes `diff_test`, `format_patch_test`, `log_test`, and `show_test`.
- **验证命令**：
  - `cargo nextest run --test command_test format_patch_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test format_patch_test`
  - `cargo nextest run --test command_test log_test`
  - `cargo nextest run --test command_test show_test`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test show_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`
