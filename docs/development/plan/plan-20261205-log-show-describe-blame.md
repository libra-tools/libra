# Log, Show, Describe & Blame — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（27 个）：`#548`、`#797`、`#833`、`#857`、`#858`、`#862`、`#950`、`#951`、`#953`、`#954`、`#955`、`#956`、`#957`、`#959`、`#960`、`#961`、`#962`、`#963`、`#964`、`#965`、`#966`、`#967`、`#968`、`#969`、`#970`、`#973`、`#1040`。
> **当前状态（2026-12-08 Wave AH）**：**27/27 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

All 27 open issues in the Log, Show, Describe & Blame domain (`LSD-01`..`LSD-27`) were audited directly against `/mnt/data/libra` (`main@bf950be`) and `lsd.json`. Every single one of the 27 cards still has concrete production code gaps on `bf950be` (so all 27 are `kind = "implementation"`): 1 P0 active regression (`LSD-04` #857 where `LS-25` shadowed `LS-23`'s `--patience`/`--anchored` block in `src/command/show.rs:1493-1537` into unreachable dead code), 24 P1 implementation/parity/deferred-gap cards, and 2 P2 flag-override cards (`LSD-12` #956 `--do-walk`/`--no-tags`, `LSD-20` #965 `--since`/`--after` & `--until`/`--before` `overrides_with`). Cross-cutting structural hubs identified on `bf950be`: (1) `log -L` core (`LSD-16` #961) unlocks 7 downstream `-L` composition cards (`LSD-19`, `LSD-20`, `LSD-21`, `LSD-22`, `LSD-23`, `LSD-24`, `LSD-25`, `LSD-26`); (2) dual-backend SQLite + pure-Redb valueless config keys (`LSD-07` #950) unlock `log.excludeDecoration` missing-value diagnostics (`LSD-08` #951); (3) custom/hidden ref namespaces (`LSD-10` #954) unlock `--simplify-by-decoration` (`LSD-09` #953); (4) `color.decorate.stash`/`grafted` (`LSD-14` #959) unlocks `GIT_REPLACE_REF_BASE` + `for-each-ref` (`LSD-15` #960); and (5) `ColorMovedMode` block/zebra rendering (`LSD-25` #970) unlocks combined `log --cc -p --stat --color-moved` (`LSD-03` #833). Note that `LSD-02` (#797) specifically reconciles Comment #1's prose with Git 2.56.0 `t6120#54-#56` (`--all --match` matches `tags`/`heads`/`remotes` and excludes other ref types, fixing `wax` vs Git `wildmatch`), and `LSD-24` (#969) preserves Git's `-R` = diff-input swap (not commit reversal). All cards enforce SQLite + pure-Redb (`--no-default-features --features storage-redb,storage-queue`) verification, zero production `unwrap()`/`expect()`, and in-place `COMPATIBILITY.md` + EN/zh-CN/dev + `../libra-backend` `cf` docs sync.

- **建议波次顺序**：Execute in 4 dependency-ordered waves with file-level serialization lanes to avoid merge conflicts:
- **Wave 1 (P0 & Disjoint Foundations — parallelize across lanes):**
  - `show.rs` lane (serial): `LSD-04` (P0 dead-code regression) -> `LSD-05` -> `LSD-06`
  - `describe.rs` lane: `LSD-02`
  - `pager.rs` lane: `LSD-11`
  - `formatter.rs` lane: `LSD-13`
  - `config` SQLite+Redb lane: `LSD-07` (unlocks `LSD-08`)
  - `update-ref` + hidden-refs lane: `LSD-10` (unlocks `LSD-09`)
  - `blame.rs` lane: `LSD-01`
  - `rebase`/`branch`/`reflog` lane: `LSD-27`
  - `log.rs` foundation lane (serial): `LSD-16` (`-L` core + pre-path guard; unlocks 8 cards) -> `LSD-14` (`color.decorate.stash/grafted`; unlocks `LSD-15`) -> `LSD-17` -> `LSD-18` -> `LSD-12`
- **Wave 2 (Secondary Foundations & Core Consumers — parallelize disjoint lanes, serialize `log.rs`):**
  - `config`/`log.rs` consumer: `LSD-08` (after `LSD-07`)
  - `replace.rs` + `for-each-ref.rs` lane: `LSD-15` (after `LSD-14`)
  - `log.rs` serial chain (after `LSD-10`, `LSD-16`): `LSD-09` -> `LSD-19` -> `LSD-20` -> `LSD-23` -> `LSD-24`
- **Wave 3 (Diff/Show/Log Engine Integrations — serialize `diff.rs`/`log.rs`/`show.rs`):**
  - `LSD-21` (`--word-diff` + `-L`) -> `LSD-22` (`--line-prefix`/`--binary`/`--inter-hunk-context`/`--output-indicator-*`/`--full-diff` + `-L`) -> `LSD-25` (`--no-color-moved-ws` + `zebra`/`blocks`/`dimmed-zebra`) -> `LSD-26` (`--diff-filter` per-file + `-L` + `show` root + diagnostics)
- **Wave 4 (Final Combined Integration & Domain Closeout):**
  - `LSD-03` (after `LSD-25`: `log --format="commit %s" --cc -p --stat --color-moved`), followed by dual-backend full nextest closeout (`cargo nextest run --all` + `cargo nextest run --no-default-features --features storage-redb,storage-queue --all`) and `../libra-backend` `cf` docs verification.

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `LSD-01` | `#548` | `P1` | `implementation` | - | `done / locally-accepted` | libra blame: close DEFER-548-01..05 (--ignore-rev tags/multiplicity/merges, Windows staged blame, --reverse DAG/modifiers, unenumerated options) and B548-29 |
| `LSD-02` | `#797` | `P1` | `implementation` | - | `done / locally-accepted` | libra describe: align --all --match wildmatch & non-tag/head/remote exclusion for TC-1035 and TC-1040 (t6120#56,#67) |
| `LSD-03` | `#833` | `P1` | `implementation` | LSD-25 | `done / locally-accepted` | libra log: fix --cc -p --stat --color-moved interaction and --format separator (TC-1169 / t4066#2) |
| `LSD-04` | `#857` | `P0` | `implementation` | - | `done / locally-accepted` | libra show: fix unreachable dead-code regression for --patience and --anchored (TC-1302 / t4065#7) |
| `LSD-05` | `#858` | `P1` | `implementation` | LSD-04 | `done / locally-accepted` | libra show: validate --color-moved/--color-moved-ws and make --color-moved inert under --word-diff for all commits/paths (LS-24, TC-1304) |
| `LSD-06` | `#862` | `P1` | `implementation` | LSD-05 | `done / locally-accepted` | libra show: implement --textconv and raw binary --no-textconv for <rev>:<path> blobs (TC-1332, TC-1333) |
| `LSD-07` | `#950` | `P1` | `implementation` | - | `done / locally-accepted` | log.decorate: implement valueless config key support across SQLite, Redb, and root -c (TC-1715 / t4202#62) |
| `LSD-08` | `#951` | `P1` | `implementation` | LSD-07 | `done / locally-accepted` | log.excludeDecoration: emit Git missing-value diagnostic for valueless keys (TC-1716 / t4202#63) |
| `LSD-09` | `#953` | `P1` | `implementation` | LSD-10 | `done / locally-accepted` | libra log: implement --simplify-by-decoration parent rewriting, pre-limit filtering, and hidden-ref integration (TC-1724) |
| `LSD-10` | `#954` | `P1` | `implementation` | - | `done / locally-accepted` | libra log & update-ref: support hidden ref namespaces, --clear-decorations order, and log.initialDecorationSet validation (TC-1727, TC-1728) |
| `LSD-11` | `#955` | `P1` | `implementation` | - | `done / locally-accepted` | libra log/pager: eliminate TTY stray CR/ESC[m/ESC[K via less -R -F -X and GIT_PAGER/core.pager (TC-1730 / t4202#81) |
| `LSD-12` | `#956` | `P2` | `implementation` | - | `done / locally-accepted` | libra log: add --do-walk and --no-tags last-one-wins flags (TC-1731, TC-1732) |
| `LSD-13` | `#957` | `P1` | `implementation` | - | `done / locally-accepted` | libra log: implement full Git human/relative date branches for %ah, %ch, and --date=human (I957-01 / TC-1733) |
| `LSD-14` | `#959` | `P1` | `implementation` | - | `done / locally-accepted` | libra log: implement color.decorate.stash, color.decorate.grafted, and refs/stash & grafted decorations (TC-1734 / t4207) |
| `LSD-15` | `#960` | `P1` | `implementation` | LSD-14 | `done / locally-accepted` | replace, log & for-each-ref: honor GIT_REPLACE_REF_BASE globally, color replaced with color.decorate.grafted, and list refs/replace*/** (TC-1735, TC-1736) |
| `LSD-16` | `#961` | `P1` | `implementation` | - | `done / locally-accepted` | libra log -L: support +count/-count ranges, tree-based EOF/cannot-be-traced checks, and -L --full-diff pre-path guard (TC-1737, TC-1792) |
| `LSD-17` | `#962` | `P1` | `implementation` | - | `done / locally-accepted` | libra log: support --follow/--no-follow last-one-wins cancellation and exit-128 pathspec diagnostic (TC-1737) |
| `LSD-18` | `#963` | `P1` | `implementation` | - | `done / locally-accepted` | libra log: fix --output=<file> interaction with -q/--quiet (Expected #3, TC-1745) |
| `LSD-19` | `#964` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log: add --summary, enforce -L diff-format rejections, and scope -L --raw/--name-only/--name-status/--summary (TC-1749..1755, TC-1794) |
| `LSD-20` | `#965` | `P2` | `implementation` | LSD-16 | `done / locally-accepted` | libra log: enable last-one-wins overrides for --since/--after and --until/--before with -L composition (TC-1760) |
| `LSD-21` | `#966` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log: compose --word-diff/--color-words/--word-diff-regex with -L, --no-prefix, and root commits (TC-1765, TC-1776) |
| `LSD-22` | `#967` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log/show/diff: add --line-prefix, --binary, --inter-hunk-context, --output-indicator-*, --full-diff, and fix -L composition (TC-1766..1768, 1780, 1792, 3475) |
| `LSD-23` | `#968` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log --find-object: support abbreviated OIDs/specs, verify object existence, and reject non-blob/tree types (TC-1772) |
| `LSD-24` | `#969` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log -R: swap actual diff inputs (fixing modified/add/delete hunks) and compose with -L (TC-1781 / t4211#79) |
| `LSD-25` | `#970` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log/diff/show: add --no-color-moved-ws and wire zebra/blocks/dimmed-zebra block rendering (TC-1782 / DEFER-DIFF-14) |
| `LSD-26` | `#973` | `P1` | `implementation` | LSD-16 | `done / locally-accepted` | libra log/show/diff: fix --diff-filter per-file filtering, -L filtering, root commits in show, hyphen values, and Git diagnostics (TC-1789, TC-1790) |
| `LSD-27` | `#1040` | `P1` | `implementation` | - | `done / locally-accepted` | libra log/rebase/branch: align GIT_REFLOG_ACTION, rebase reflog text & --apply, and close TC-3456 / I1040-08 (TC-2368, 2395, 2409, 3456) |

## 任务卡明细

### [LSD-01] Issue #548: libra blame: close DEFER-548-01..05 (--ignore-rev tags/multiplicity/merges, Windows staged blame, --reverse DAG/modifiers, unenumerated options) and B548-29

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：54/54 Wave R5-V5 implementation cards from `issues/548.md` landed (`-L` clamping/negative end/multiple `-L`, `-C<n>` stacking, `--no-abbrev`, `-b`, `-c`, Git `[<rev>] [--] <file>` positional order, single `--ignore-rev`/`--ignore-revs-file`, Unix staged-only blame, and linear/`--first-parent` `--reverse`). Still missing on `bf950be`: (1) `src/command/blame.rs:2288-2305,2505-2523,2572-2580,2636-2658` rejects annotated tags via `--ignore-rev` (blocking TC-3036 `t8013#5`), multiple `--ignore-rev`, `--ignore-rev` + `--ignore-revs-file` mixing, multiple `--ignore-revs-file`, `blame.ignoreRevsFile` config stacking, and merge-commit ignoring (`DEFER-548-04`); (2) `src/command/blame.rs:3465-3467,3750-3755` fails closed on `cfg(not(unix))` for staged-only worktree blame (`DEFER-548-05`, blocks TC-3029 on Windows); (3) `src/command/blame.rs:4114-4169,4350-4355` permanently rejects non-`--first-parent` merge graphs and 10 modifiers with `--reverse` (`DEFER-548-02`); (4) body's 6 unenumerated single-case option rejections (`-L :func`, etc., `DEFER-548-01`) and full porcelain `previous`/rename & diverging worktree-vs-index new-file blame (`DEFER-548-03`) remain unimplemented; `B548-29` release audit remains blocked.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body: 'Plus 6 additional single-case option rejections not enumerated' across 29 failing upstream tests (`DEFER-548-01` including `-L :<funcname>` and unmapped options from historical 29).
  - Comment #6 (2026-11-03): TC-3036 (`t8013-blame-ignore-revs.sh` #4/#5, `tc3036-blame-line-porcelain.sh`) runs annotated tag `--ignore-rev XT` (#5), currently rejected along with repeated `--ignore-rev`, `--ignore-rev` + `--ignore-revs-file` mixing, multiple `--ignore-revs-file`, config+file stacking, and merge-commit ignoring (`DEFER-548-04`).
  - Comment #6 (2026-11-03): TC-3029 (`t8003-blame-corner-cases.sh` #14, `git blame -f -C -C1 -- horse`) staged-only worktree blame fails closed on Windows (`DEFER-548-05`).
  - Comment #6 (2026-11-03): TC-3034 (`t8009-blame-vs-topicbranches.sh` #2, `--reverse`) non-`--first-parent` merge graphs and all 10 modifiers (`-L`, `-M`, `-C`, `--incremental`, `--line-porcelain`, `--ignore-rev`, `--ignore-revs-file`, `-c`, `--root`, `-b`) remain permanently rejected (`DEFER-548-02`).
  - Historical deferred deviations: `DEFER-548-03` (full porcelain `previous`/rename & diverging worktree-vs-index new-file blame) and `B548-29` (blocked 20-TC audit/release card asserting TC-3036 stays `partial-blocked` until `DEFER-548-04` lands).
- **目标文件与锚点**：
  - `src/command/blame.rs:2288-2660,3455-3765,4114-4375`
  - `crates/libra-core/src/utils/windows_fs.rs`
  - `crates/libra-core/src/utils/funcname.rs`
  - `tests/command/blame_test.rs`
  - `docs/development/plan/issues/548.md`
  - `docs/commands/blame.md`
  - `docs/commands/zh-CN/blame.md`
  - `docs/development/commands/blame.md`
  - `COMPATIBILITY.md:267`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/blame.en.md`
- **实施步骤**：
  1. 1. Implement `DEFER-548-04` in `src/command/blame.rs:2288-2660`: remove single-entry and mixing bans in `validate_ignore_options`; update `resolve_single_ignore_rev` to peel annotated tag chains with bounded depth (`MAX_IGNORE_TAG_DEPTH`) and cycle detection (reusing `inspect_ignore_file_oid` peeling logic) so `--ignore-rev XT` works; support `blame.ignoreRevsFile` config cascading (`ConfigKv::get` via SQLite + Redb) with `--ignore-revs-file ""` clearing earlier files/config; support ignoring merge commits in the blame traversal (`blame_lines` / fuzzy remap against parents).
  2. 2. Implement `DEFER-548-05` in `src/command/blame.rs:3455-3765`: replace the `#[cfg(not(unix))]` fail-closed error for staged-only worktree blame with safe Windows path traversal / reparse-point checking (`crates/libra-core/src/utils/windows_fs.rs`), keeping symlink/traversal safety parity with Unix `openat`.
  3. 3. Implement `DEFER-548-02` in `src/command/blame.rs:4114-4375`: lift the 10-modifier blanket rejection in `validate_reverse_options` (keeping only truly incompatible combinations per Git 2.56.0 `builtin/blame.c`), extend `collect_reverse_chain` + `walk_reverse_blame_chain` to traverse general DAG merge graphs between `<start>` and `<end>` when `--first-parent` is omitted, and compose `--reverse` with `-L`, `-M`, `-C`, `--incremental`, `--line-porcelain`, `--ignore-rev`/`--ignore-revs-file`, `-c`, `--root`, and `-b`.
  4. 4. Audit & close `DEFER-548-01` and `DEFER-548-03`: enumerate all 29 historical 0.23.49 failures (including `-L :<funcname>` reusing `crates/libra-core/src/utils/funcname.rs` and any remaining single-case blame options such as `--contents`, `--color-lines`, `--score-debug`, `--show-name`/`--show-number`/`--show-email` parity), implement full porcelain `previous` header emission across renames and diverging worktree-vs-index new-file blame, and explicitly classify any intentionally unsupported flag in `COMPATIBILITY.md:267`.
  5. 5. Add deterministic unit and integration tests in `tests/command/blame_test.rs` covering `t8013#4/#5` (annotated tag `--ignore-rev XT`, stacked/mixed ignore sources, merge commits), `t8009` non-first-parent `--reverse` + modifiers, `-L :<funcname>`, porcelain `previous`/rename, and staged-only worktree blame; update `docs/development/plan/issues/548.md` (`B548-29` 20-TC ledger) so TC-3036 transitions from `partial-blocked` to `PASS`.
  6. 6. Sync `docs/commands/blame.md`, `docs/commands/zh-CN/blame.md`, `docs/development/commands/blame.md`, `COMPATIBILITY.md:267` (in-place line edit), and `../libra-backend/apps/tanstack-app/content/docs/commands/blame.en.md` on `cf`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra blame --line-porcelain --ignore-rev <annotated-tag> <file>` peels annotated tags to their target commit (bounded depth + cycle check) and matches `git blame` byte-for-byte, unblocking TC-3036 (`t8013-blame-ignore-revs.sh` #4 and #5).
  - [x] AC2: Repeated `--ignore-rev`, repeated `--ignore-revs-file`, combined `--ignore-rev` + `--ignore-revs-file`, `blame.ignoreRevsFile` config stacking (SQLite & Redb), and ignoring merge commits all succeed and match Git's `t8013` attribution semantics (empty `--ignore-revs-file ""` clears prior files/config).
  - [x] AC3: On Windows (`cfg(not(unix))`), staged-only worktree blame (`libra blame -f -C -C1 -- horse`, TC-3029 / `t8003#14`) opens paths safely via handle-relative / reparse-point checks and matches Unix/Git output instead of failing closed.
  - [x] AC4: `libra blame --reverse` supports non-`--first-parent` merge graphs (multi-path reachability from `<start>` to `<end>`) and composes with `-L`, `-M`, `-C`, `--incremental`, `--line-porcelain`, `--ignore-rev`, `--ignore-revs-file`, `-c`, `--root`, and `-b` matching Git (TC-3034 / `t8009`).
  - [x] AC5: Every remaining unenumerated flag from the body's 6 single-case rejections (including `-L :<funcname>`) and full porcelain `previous`/rename & diverging worktree-vs-index new-file blame (`DEFER-548-01`, `DEFER-548-03`) are audited against pinned Git 2.56.0, implemented where supported or explicitly classified in `COMPATIBILITY.md:267`, and `B548-29`'s 20-TC audit ledger records all 20 TCs (`TC-3027..TC-3057`) as PASS (zero `partial-blocked` / `DEFER`).
  - [x] AC6: Both SQLite and pure-Redb test suites pass, `blame` EN/zh-CN/dev docs, `COMPATIBILITY.md:267`, and `../libra-backend/apps/tanstack-app/content/docs/commands/blame.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::blame_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::blame_test::/)'`
  - `cargo nextest run --lib -E 'test(/^command::blame::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-02] Issue #797: libra describe: align --all --match wildmatch & non-tag/head/remote exclusion for TC-1035 and TC-1040 (t6120#56,#67)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`DESC-03` landed `--match`/`--exclude` filtering for `refs/tags/`, `refs/heads/`, and `refs/remotes/` in `src/command/describe.rs:283,333-381`, covering TC-1035 (`t6120#67`). However, on `bf950be`: (1) `describe.rs:704-740` uses `wax::Glob` where `*` does not cross `/` (diverging from Git's `wildmatch(..., 0)` used by `--match` / `--exclude`); (2) `describe --all` has no explicit guard/test covering other ref namespaces (`refs/notes/*`, custom `refs/<other>/*`) for TC-1040 (`t/t6120-describe.sh#56`: `--match does not work for other types`, `test_must_fail git describe --all --match="*original_branch_*" test-annotated~1`); (3) note that Comment #1 prose misstated Git's rule as "tags only" whereas Git 2.56.0 `git describe --help` / `builtin/describe.c` confirms `--all --match` matches `refs/tags/`, `refs/heads/`, and `refs/remotes/` and strictly excludes refs of *other types* — this must be verified directly against pinned Git 2.56.0 and documented so `t6120#54/#55` stay green while TC-1040 (`t6120#56`) passes.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-01): TC-1040 (`t/t6120-describe.sh#56`, `--match does not work for other types`: `test_must_fail git describe --all --match="*original_branch_*" test-annotated~1`) has no test or verification in `describe_test.rs`, and `src/command/describe.rs:338-381,704-745` uses `wax::Glob` (non-`/`-crossing `*`) without explicit exclusion/verification of other-type ref namespaces (`refs/notes/*`, custom `refs/*`) or reconciliation of Comment #1's wording against Git 2.56.0 `t6120#54-#56`.
- **目标文件与锚点**：
  - `src/command/describe.rs:265-382,704-745`
  - `src/command/log/decorate_filter.rs:55-143`
  - `tests/command/describe_test.rs:1210-1315`
  - `docs/commands/describe.md`
  - `docs/commands/zh-CN/describe.md`
  - `docs/development/commands/describe.md`
  - `COMPATIBILITY.md:252`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/describe.en.md`
- **实施步骤**：
  1. 1. Probe pinned Git 2.56.0 on the exact `t/t6120-describe.sh#54`, `#55`, `#56` (TC-1040), and `#67` (TC-1035) setups to confirm `builtin/describe.c` behavior for `refs/tags/`, `refs/heads/`, `refs/remotes/`, and other ref namespaces (`refs/other/*`, `refs/notes/*`, `refs/original/*`) with `--all --match` and `--contains --all --match`.
  2. 2. In `src/command/describe.rs:265-382,704-745`: replace `wax::Glob` in `compile_globs`/`tag_passes_filters` with Git's byte-wise `wildmatch` (extracting/sharing `src/command/log/decorate_filter.rs::wildmatch` into `crates/libra-core/src/utils/` or crate-shared module) so `*` matches across `/` like Git `wildmatch(..., 0)`; ensure that when `include_all` is true without `--match`/`--exclude`, any additional `refs/*` entries (if loaded) are eligible, whereas whenever `!args.match_patterns.is_empty() || !args.exclude.is_empty()`, ONLY `refs/tags/`, `refs/heads/`, and `refs/remotes/` are considered and refs of all other types are strictly excluded (never matched).
  3. 3. Confirm `describe --contains --all --match=<pat>` applies `--match`/`--exclude` consistently and fails with `LBR-REPO-003` when nothing matches (TC-1035), and that `describe --all --match="*original_branch_*"` fails with `LBR-REPO-003` when only `heads/branch_C` or `refs/notes/original_branch_1` / other-type refs exist (TC-1040).
  4. 4. Add dedicated regression tests in `tests/command/describe_test.rs` (`test_describe_all_match_excludes_other_ref_types_tc1040` and `test_describe_contains_all_match_no_match_tc1035`, plus slash-crossing glob tests) verified side-by-side against host `git 2.56.0`, preserving `test_describe_all_filters_branch_candidates`.
  5. 5. Sync `docs/commands/describe.md`, `docs/commands/zh-CN/describe.md`, `docs/development/commands/describe.md`, `COMPATIBILITY.md:252` (in-place edit documenting exact `--all --match` ref-namespace scope and clarifying Issue #797 comment #1 vs Git 2.56.0 `t6120#54-#56`), and `../libra-backend/apps/tanstack-app/content/docs/commands/describe.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra describe --contains --all --match='B' <tagged_commit>` fails with non-zero exit (`LBR-REPO-003`) when no candidate ref matches, matching `t/t6120-describe.sh#67` (TC-1035).
  - [x] AC2: `libra describe --all --match='*original_branch_*' <commit>` fails with non-zero exit (`LBR-REPO-003`) when only non-matching branches (e.g., `heads/branch_C`) or other-namespace refs (e.g., `refs/notes/original_branch_1` or `refs/other/original_branch_1`) exist, matching `t/t6120-describe.sh#56` (TC-1040).
  - [x] AC3: Verified side-by-side against host Git 2.56.0: `--all --match` matches `refs/tags/` (bare name), `refs/heads/` (short branch name), and `refs/remotes/` (`<remote>/<branch>`) per Git's `builtin/describe.c` (`t6120#54,#55`), while refs outside those three namespaces ("other types") are never matched when `--match` or `--exclude` is active; `--match` glob matching uses Git `wildmatch` semantics (`*` crosses `/`).
  - [x] AC4: Regression tests cover TC-1035 (`t6120#67`), TC-1040 (`t6120#56`), `#54/#55` branch/remote `--all --match`, slash-spanning wildcards, and SQLite + pure-Redb parity; `describe` docs, `COMPATIBILITY.md:252`, and website `describe.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::describe_test::/) or test(/^command::describe_long_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::describe_test::/) or test(/^command::describe_long_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-03] Issue #833: libra log: fix --cc -p --stat --color-moved interaction and --format separator (TC-1169 / t4066#2)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-25`
- **基线现状（`bf950be`）**：`LS-19` (`--cc`) and `LS-22`/`LS-31`/`LS-35` (`--color-moved`/`--color-moved-ws`) landed flag acceptance on `LogArgs`, but `src/command/log.rs:4111-4118,5255-5296` computes `--stat` via `compute_commit_stat` against `first_history_parent` completely ignoring `--cc` (emitting first-parent diffstat + dangling `"\n\n"` even when `generate_cc_diff` returns empty on clean/dense-filtered merge commits), `src/command/log.rs:4201-4206` omits the blank separator line between a custom `--format="commit %s"` header and the `--stat`/`-p` block, and no test exercises the combined `log --format="commit %s" --cc -p --stat --color-moved` invocation (`t/t4066-diff-emit-delay.sh#2` / TC-1169).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #1-#3: `log --cc -p --stat` on merge commits (`src/command/log.rs:4111-4118,5255-5296`) ignores `--cc`, running `compute_commit_stat` against `first_history_parent` and emitting a first-parent diffstat plus a dangling `"\n\n"` when `generate_cc_diff` is empty.
  - Body Acceptance #2-#3 (`t/t4066-diff-emit-delay.sh#2` / TC-1169): combined output formatting for `log --format="commit %s" --cc -p --stat --color-moved` (including blank-line separation between custom `--format` header and `--stat`/`-p` block at `src/command/log.rs:4201-4206`) is uncovered and untested.
- **目标文件与锚点**：
  - `src/command/log.rs:4106-4215,5255-5296,6370-6606`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs:4106-4206,5255-5296,6370-6606`: add a `--cc`-aware diffstat path (`compute_cc_commit_stat` or compute stat from the combined-diff paths / rendered combined diff) so when `args.cc` is set on a merge commit, `--stat` only reports files surviving dense combined-diff filtering (and emits nothing — with zero trailing `"\n\n"` — when `generate_cc_diff` is empty).
  2. 2. Fix the separator logic in `src/command/log.rs:4201-4206` (and check `4233-4255`) so that when a non-empty `--stat` or `-p` block follows a non-empty custom `--format`/`--pretty` header (like `--format="commit %s"`), Git's exact blank-line separation between header and diffstat/patch block is emitted without breaking empty `--format=` (no leading blank line).
  3. 3. Route `log --cc -p --stat --color-moved` through the shared block-aware color-moved renderer (from `LSD-25`) so moved lines in non-merge commits and combined diffs render with Git's colors and delayed-emit ordering matching `t/t4066-diff-emit-delay.sh#2`.
  4. 4. Add an end-to-end integration test `log_cc_patch_stat_color_moved_matches_git_tc1169` in `tests/command/log_test.rs` mirroring `t/t4066-diff-emit-delay.sh#2` (including clean merges, conflicting/evil merges, and moved-line commits) and asserting byte-for-byte parity with host `git 2.56.0`.
  5. 5. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228` (in-place edit), and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log --format="commit %s" --cc -p --stat --color-moved` runs cleanly (exit 0) and matches Git 2.56.0 byte-for-byte on the `t/t4066-diff-emit-delay.sh#2` (TC-1169) merge + non-merge fixture.
  - [x] AC2: On a clean or dense-filtered merge commit where `generate_cc_diff` produces no hunks, `log --cc -p --stat` emits neither a first-parent diffstat nor a dangling blank line (`"\n\n"`).
  - [x] AC3: On a non-trivial merge commit where `generate_cc_diff` emits combined hunks, `log --cc -p --stat` computes the diffstat strictly for the combined-diff paths (matching Git's `--cc --stat` behavior) and separates custom `--format="commit %s"` from the `--stat`/`-p` block with the exact blank-line separation Git emits.
  - [x] AC4: `--cc -p --stat --color-moved` composes with `--color=always` / `--color=never` and passes on both SQLite and pure-Redb backends; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_cc_patch_stat_color_moved_matches_git_tc1169)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_cc_patch_stat_color_moved_matches_git_tc1169)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-04] Issue #857: libra show: fix unreachable dead-code regression for --patience and --anchored (TC-1302 / t4065#7)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Active P0 regression on `bf950be`: `LS-23` added `--patience`/`--anchored` handling at `src/command/show.rs:1516-1537`, but `LS-25` inserted an unconditional early return for `paths.is_empty()` + `first parent` at `src/command/show.rs:1493-1515` that omits `--patience` and `--anchored`, turning lines `1516-1537` into unreachable dead code. Additionally, `ShowArgs::anchored` (`show.rs:125-127`) is `Option<String>` rather than repeatable `Vec<String>` like `DiffArgs::anchored` (`src/command/diff.rs:154`), and pathspec-filtered `show` bypasses the diff engine entirely.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #1-#3 (TC-1302 / `t/t4065-diff-anchored.sh#7`): `LS-25` inserted an unconditional early return at `src/command/show.rs:1493-1515` omitting `--patience`/`--anchored`, making lines `1516-1537` unreachable dead code and breaking `show --patience --anchored=c`.
  - Repeatable `--anchored=<text>` and pathspec-filtered `show --patience --anchored` parity with `diff`.
- **目标文件与锚点**：
  - `src/command/show.rs:121-128,1409-1539`
  - `tests/command/show_test.rs`
  - `docs/commands/show.md`
  - `docs/commands/zh-CN/show.md`
  - `docs/development/commands/show.md`
  - `COMPATIBILITY.md:231`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
- **实施步骤**：
  1. 1. In `src/command/show.rs:121-128`: change `ShowArgs::anchored` from `Option<String>` to `Vec<String>` (`action = clap::ArgAction::Append`) matching `DiffArgs::anchored` (`src/command/diff.rs:146-154`).
  2. 2. In `src/command/show.rs:1491-1538` (`show_patch`): delete the shadowed dead-code block at `1516-1537` and merge `--patience` and every `--anchored=<text>` directly into the primary `DiffArgs` argv builder (forwarding `--` + `paths` as well so pathspec-filtered `show --patience --anchored` works too, and handling root commits via empty-tree diff when `--patience`/`--anchored` is set). Also update `commit_diff_output_for_show` (`show.rs:1410-1435`) consistently if needed.
  3. 3. Add regression test `show_patience_anchored_matches_git_tc1302` in `tests/command/show_test.rs` reproducing `t/t4065-diff-anchored.sh#7` (`a/b/c` anchored move where plain diff differs from `--patience --anchored=c` containing `^+a`), plus repeated `--anchored` and pathspec-filtered cases, verified against host `git 2.56.0`.
  4. 4. Sync `docs/commands/show.md`, `docs/commands/zh-CN/show.md`, `docs/development/commands/show.md`, `COMPATIBILITY.md:231`, and `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra show --patience --anchored=c` exits 0 and emits the anchored patience diff containing `^+a` matching `t/t4065-diff-anchored.sh#7` (TC-1302) and host `git 2.56.0`.
  - [x] AC2: Repeated `--anchored=<text>` is accepted (matching `DiffArgs::anchored`) and forwarded together with `--patience`, `--[no-]textconv`, and `--diff-filter` in a single unified `show_patch` diff invocation with zero unreachable dead-code branches.
  - [x] AC3: `libra show --patience --anchored=<text> <commit> -- <path>` (with pathspecs) and root commits likewise respect `--patience` and `--anchored`.
  - [x] AC4: Integration test in `tests/command/show_test.rs` passes on SQLite & pure-Redb; `show` docs, `COMPATIBILITY.md:231`, and website `show.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::show_test::show_patience_anchored_matches_git_tc1302)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::show_test::show_patience_anchored_matches_git_tc1302)'`
  - `cargo nextest run --test command_test -E 'test(/^command::show_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-05] Issue #858: libra show: validate --color-moved/--color-moved-ws and make --color-moved inert under --word-diff for all commits/paths (LS-24, TC-1304)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-04`
- **基线现状（`bf950be`）**：Incomplete `LS-24` on `bf950be`: (1) `src/command/show.rs:86-100,1475-1490` performs zero validation on `ShowArgs::color_moved` (silently accepting `--color-moved=bogus` instead of rejecting with `LBR-CLI-002`, violating LS-24 AC6) and swallows invalid `--color-moved-ws` errors via `.unwrap_or_default()`; (2) `src/command/show.rs:1443-1472,1538` only bypasses `--color-moved` under `--word-diff` when `paths.is_empty()` and a first parent exists, so root commits and pathspec-filtered `show --color-moved --word-diff` fall through to `colorize(...)` at line `1538`; (3) planned test `command::show_test::color_moved_with_word_diff` does not exist and `t/t4015-diff-whitespace.sh#119` equality (`show --color-moved --word-diff` == `show --word-diff`) is untested.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & LS-24 AC6: `libra show --color-moved=bogus <rev>` is not rejected with `LBR-CLI-002` and invalid `--color-moved-ws` is silently swallowed via `unwrap_or_default()` (`src/command/show.rs:86-100,1475-1490`).
  - Body (`t/t4015-diff-whitespace.sh#119` / TC-1304): `src/command/show.rs:1443-1472,1538` skips the `--word-diff` early return on root commits and pathspec-filtered calls and falls through to `colorize()`, violating the invariant that `--color-moved` has no effect with `show --word-diff`.
  - Historical card deviation: `LS-24` AC/Verification checkboxes remain unchecked, planned test `command::show_test::color_moved_with_word_diff` does not exist, and plain `show --color-moved --word-diff == show --word-diff` is untested.
- **目标文件与锚点**：
  - `src/command/show.rs:86-120,1437-1539`
  - `tests/command/show_test.rs`
  - `docs/development/plan/plan-20261117-log-show.md`
  - `docs/commands/show.md`
  - `docs/commands/zh-CN/show.md`
  - `docs/development/commands/show.md`
  - `COMPATIBILITY.md:231`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
- **实施步骤**：
  1. 1. In `src/command/show.rs`: add upfront `validate_color_moved_args(args)` called at the start of `execute_safe` (before any commit walk/rendering), rejecting unknown `--color-moved=<mode>` (allowing only `no|default|plain|blocks|zebra|dimmed-zebra|dimmed_zebra`) and invalid `--color-moved-ws=<modes>` with `CliError::command_usage(...).with_stable_code(StableErrorCode::CliInvalidArguments)` (`LBR-CLI-002`).
  2. 2. In `src/command/show.rs:1443-1490,1538` (`show_patch`): compute `let word_diff_active = args.word_diff.is_some() || args.color_words.is_some() || args.word_diff_regex.is_some();`, disable `moved_active` unconditionally whenever `word_diff_active` is true (so root commits and pathspec-filtered calls NEVER apply `colorize`), and extend the word-diff branch to pass pathspecs (`-- <paths>`) and handle root commits against the empty tree.
  3. 3. Add `command::show_test::color_moved_with_word_diff` in `tests/command/show_test.rs` asserting: (a) `show --color-moved --word-diff` == `show --word-diff` byte-for-byte on normal, root, and pathspec-filtered commits (with and without `--color=always`, reproducing `t4015#119` / TC-1304); (b) `show --color-moved=bogus HEAD` and `show --color-moved-ws=bogus HEAD` fail with `LBR-CLI-002`; (c) `--color-moved` + `--no-color-moved` last-one-wins without `--word-diff`.
  4. 4. Update `docs/development/plan/plan-20261117-log-show.md#LS-24` checkboxes/evidence, `docs/commands/show.md`, `docs/commands/zh-CN/show.md`, `docs/development/commands/show.md`, `COMPATIBILITY.md:231`, and `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra show --color-moved --word-diff` produces byte-identical output to `libra show --word-diff` (both with and without `--color=always`, on normal commits, root commits, and pathspec-filtered calls), matching `t/t4015-diff-whitespace.sh#119` (TC-1304).
  - [x] AC2: `libra show --color-moved=bogus <commit>` fails before rendering with `LBR-CLI-002` (LS-24 AC6); invalid `--color-moved-ws=<bogus>` likewise fails with `LBR-CLI-002` instead of being silently swallowed via `unwrap_or_default()`.
  - [x] AC3: `libra show --color-moved=no`, `--no-color-moved` (last-one-wins), and `--color-moved=zebra|plain|blocks|dimmed-zebra|default` work without `--word-diff` and are inert whenever `--word-diff` / `--color-words` / `--word-diff-regex` is active.
  - [x] AC4: Named test `command::show_test::color_moved_with_word_diff` exists and passes on SQLite & pure-Redb; `plan-20261117-log-show.md#LS-24` AC/Verification checkboxes, `show` docs, `COMPATIBILITY.md:231`, and website `show.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::show_test::color_moved_with_word_diff)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::show_test::color_moved_with_word_diff)'`
  - `cargo nextest run --test command_test -E 'test(/^command::show_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-06] Issue #862: libra show: implement --textconv and raw binary --no-textconv for <rev>:<path> blobs (TC-1332, TC-1333)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-05`
- **基线现状（`bf950be`）**：`LS-25` only wired `--[no-]textconv` for commit patches in `src/command/show.rs:1493-1515`. On `bf950be`: (1) `show_commit_file` (`show.rs:1163-1220`) and `show_blob` (`show.rs:1147-1155`) do not take `ShowArgs` and never look up `.gitattributes` `diff=<driver>` or invoke `diff.<driver>.textconv` (`src/command/diff.rs:6842-6915`), leaving TC-1332 (`show --textconv HEAD:file`) broken; (2) `show_blob` (`show.rs:1151-1154`) returns `String` and replaces non-UTF-8 binary blobs with `"Binary file (size: N bytes)\n"`, breaking Comment #1's TC-1333 (`show --no-textconv HEAD:file` expecting raw `\0\n\x01\n`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #1-#3 (TC-1332 / `t/t4030-diff-textconv.sh#12`): `libra show --textconv <rev>:<path>` does not invoke `diff.<driver>.textconv` on blob objects (`show_commit_file` and `show_blob` at `src/command/show.rs:1147-1220` ignore `ShowArgs`).
  - Comment #1 (2026-11-01, TC-1333 / `t/t4030-diff-textconv.sh#13`): `libra show --no-textconv <rev>:<path>` outputs `"Binary file (size: ... bytes)\n"` instead of raw binary blob contents in `show_blob` (`src/command/show.rs:1147-1155`).
- **目标文件与锚点**：
  - `src/command/show.rs:671-692,1146-1220`
  - `src/command/diff.rs:6842-6915`
  - `crates/libra-core/src/utils/pager.rs:114-122,153-179`
  - `tests/command/show_test.rs`
  - `docs/commands/show.md`
  - `docs/commands/zh-CN/show.md`
  - `docs/development/commands/show.md`
  - `COMPATIBILITY.md:231`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
- **实施步骤**：
  1. 1. Make `src/command/diff.rs:6842-6915` helpers (`run_textconv`, `resolve_textconv_command`) `pub(crate)` (without changing `diff` behavior) so `show.rs` shares the exact same `.gitattributes` driver lookup (`crates/libra-core/src/utils/attributes.rs`) and `diff.<driver>.textconv` execution/error handling.
  2. 2. Update `src/command/show.rs` output pipeline (`show_object_by_hash`, `show_commit_file`, `show_blob`, and the pager/stdout writer in `execute_safe`) so blob rendering returns raw `Vec<u8>` (`ShowRendered::Text(String)` / `ShowRendered::RawBytes(Vec<u8>)`) and writes raw bytes via `Pager::write_bytes` (expose `pub fn write_bytes(&mut self, bytes: &[u8])` on `crates/libra-core/src/utils/pager.rs` alongside `write_str`) without UTF-8 coercion or `"Binary file (size: ...)"` replacement when writing to human stdout/pager. (Check if any existing `show_test` expects `"Binary file"` for plain `show <blob_hash>` vs `<rev>:<path>` and align with Git 2.56.0!).
  3. 3. Pass `args: &ShowArgs` into `show_commit_file` (`show.rs:1163`) and `show_blob`: when `args.textconv && !args.no_textconv` (note: in Git, `git show <rev>:<path>` requires explicit `--textconv` for blobs, whereas `--no-textconv` always outputs raw bytes), resolve the diff driver for `target_path` (from `.gitattributes` / tree attributes) and `diff.<driver>.textconv`, execute `run_textconv`, and emit the resulting bytes; when `--no-textconv` or no textconv applies, emit `blob.data` verbatim.
  4. 4. Add integration tests `show_textconv_and_no_textconv_blob_tc1332_tc1333` in `tests/command/show_test.rs` mirroring `t/t4030-diff-textconv.sh#12` and `#13` (binary blob `\0\n\x01\n` + configured textconv filter producing `0\n1\n`, verifying exact stdout bytes for `--textconv`, `--no-textconv`, and `--textconv --no-textconv` / `--no-textconv --textconv` last-one-wins against host `git 2.56.0`).
  5. 5. Sync `docs/commands/show.md`, `docs/commands/zh-CN/show.md`, `docs/development/commands/show.md`, `COMPATIBILITY.md:231`, and `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra show --textconv HEAD:file` (TC-1332 / `t/t4030-diff-textconv.sh#12`) resolves `.gitattributes` `diff=<driver>` and `diff.<driver>.textconv` (cascaded SQLite/Redb + `-c`), runs the textconv filter on the blob bytes, and prints the converted text (`0\n1\n`) exiting 0.
  - [x] AC2: `libra show --no-textconv HEAD:file` (Comment #1 / TC-1333 / `t/t4030-diff-textconv.sh#13`) bypasses textconv and writes the exact raw binary blob bytes (`\0\n\x01\n`) directly to stdout (no `"Binary file (size: ... bytes)"` summary string, no UTF-8 lossy corruption).
  - [x] AC3: Plain `libra show HEAD:file` (neither `--textconv` nor `--no-textconv`) outputs raw blob bytes matching Git (in Git, `git show <rev>:<path>` does NOT enable textconv unless `--textconv` is explicitly passed, whereas `git show <commit>` enables textconv by default unless `--no-textconv` is passed — verify against host `git 2.56.0` and preserve existing `show_test` expectations).
  - [x] AC4: Both `--textconv` and `--no-textconv` last-one-wins precedence work for `<rev>:<path>` blobs and `<commit>` patches on SQLite & pure-Redb; `show` docs, `COMPATIBILITY.md:231`, and website `show.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::show_test::show_textconv_and_no_textconv_blob_tc1332_tc1333)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::show_test::show_textconv_and_no_textconv_blob_tc1332_tc1333)'`
  - `cargo nextest run --test command_test -E 'test(/^command::show_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-07] Issue #950: log.decorate: implement valueless config key support across SQLite, Redb, and root -c (TC-1715 / t4202#62)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — dual-backend valueless config keys across `-c <key>`, `--file`, SQLite & Redb, `log.decorate` valueless -> `DecorateOptions::Short`; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-02` implemented string boolean `log.decorate` values (`true`/`yes`/`on`/`1` -> `short`, `false`/`no`/`off`/`0`/invalid -> `no`) and `--pretty=raw` config suppression in `src/command/log.rs:1387-1405`, but valueless config keys (Summary #1 / Expected #1 / AC #1: bare `[log] decorate` / `-c log.decorate`) remain completely unimplemented: `crates/libra-model/src/config_kv.rs:13` models `value: String` (`NOT NULL`), `crates/libra-core/src/storage/redb/config_store.rs` stores non-optional values, and `crates/libra-core/src/internal/config.rs:4842-4845` (`split_cli_config_override`) rejects valueless `-c <key>` with `MissingEquals` (`LBR-CLI-002`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Summary #1 / Expected behavior #1 / AC #1 (`t/t4202-log.sh#62` / TC-1715): bare/valueless `[log] decorate` key (and `-c log.decorate`) mapping to `short` was omitted from `LS-02`, unsupported in `config_kv` (`NOT NULL`) and root `-c` (`CO-05`), and left unscheduled.
- **目标文件与锚点**：
  - `sql/migrations/`
  - `crates/libra-model/src/config_kv.rs:1-21`
  - `crates/libra-core/src/storage/redb/config_store.rs:48-103`
  - `crates/libra-core/src/internal/config.rs:58-95,4840-5050`
  - `src/cli.rs`
  - `src/command/config.rs:2755-2775`
  - `src/command/log.rs:1384-1406`
  - `tests/command/log_test.rs`
  - `tests/command/config_test.rs`
  - `COMPATIBILITY.md:228,279`
  - `docs/commands/log.md`
  - `docs/commands/config.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/config.en.md`
- **实施步骤**：
  1. 1. Design & implement dual-backend valueless config representation: add an additive idempotent SQLite migration under `sql/migrations/` adding `is_valueless INTEGER NOT NULL DEFAULT 0` (or nullable value semantics without breaking existing queries) to `config_kv`, update `crates/libra-model/src/config_kv.rs`, update `crates/libra-core/src/storage/redb/config_store.rs` (`ConfigKvStoredRow` with `#[serde(default)]` `is_valueless: bool` or versioned codec v2 keeping v1 decode compatibility), and update `libra-migrate` bidirectional SQLite<->Redb config transfer (`crates/libra-core/src/storage/`).
  2. 2. Extend `ConfigKvEntry` and `ConfigOverrideEntry` in `crates/libra-core/src/internal/config.rs` with `pub is_valueless: bool` (keeping `.value` as `""` when valueless for safe compatibility with callers while exposing `effective_value() -> Option<&str>`). Update `split_cli_config_override` (`config.rs:4842-4845`) and `-c` parsing in `src/cli.rs` so a valid dotted key without `=` (e.g., `-c log.decorate`) parses as a valueless override (`is_valueless = true`) instead of `MissingEquals`, while still rejecting malformed keys (no dot, empty section/var) and protected keys! (Also update `config.rs` `--bool` / `--type=bool` read paths so valueless keys read as `true` per Git, and update any existing `CO-05` test that pinned rejecting valueless `-c <key>`).
  3. 3. Update `src/command/config.rs` INI `--file` parser and local/global DB write/import support (e.g., allow reading/importing valueless keys from INI and expose a clean internal/CLI mechanism if needed) so valueless keys round-trip cleanly without turning into empty strings `""`.
  4. 4. Update `determine_decorate_option` in `src/command/log.rs:1395-1405` so a valueless `log.decorate` entry (`entry.is_valueless`) maps directly to `DecorateOptions::Short` (matching Git's `git_config_bool_or_int` / `parse_decorate_color_config` where `value == NULL` -> `DECORATE_SHORT_REFS`).
  5. 5. Add integration tests in `tests/command/log_test.rs` (`log_decorate_valueless_key_and_raw_suppression_tc1715`) and `tests/command/config_test.rs` covering `-c log.decorate`, valueless DB entry (SQLite & Redb), `log.decorate=true|yes|on|1|false|no|0|short|full`, and `--pretty=raw` suppression, plus SQLite<->Redb roundtrip test.
  6. 6. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/commands/config.md`, `docs/commands/zh-CN/config.md`, `docs/development/commands/{log,config}.md`, `COMPATIBILITY.md:228,279`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,config}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Valueless config keys (Git's implicit-null `[section] key` and root `-c <key>` without `=`) are representable across both SQLite (`config_kv` migration) and pure-Redb (`RedbConfigStore`), preserving backward compatibility with existing databases and encrypted entries.
  - [x] AC2: `libra -c log.decorate log --oneline` and a valueless `log.decorate` entry in repository config (SQLite and Redb) enable `short` decorations (`(HEAD -> main, tag: v1)`), matching `log.decorate=true|yes|on|1` and Git 2.56.0 (`t/t4202-log.sh#62` / TC-1715).
  - [x] AC3: Explicit boolean strings (`true`/`yes`/`on`/`1` -> `short`, `false`/`no`/`off`/`0`/invalid -> `no`), `--pretty=raw` config suppression (only explicit `--decorate` decorates raw), and existing `-c` protected-key / invalid-key guards stay intact.
  - [x] AC4: All config & log tests pass on both SQLite and pure-Redb (plus dual-feature storage migration test); `config` and `log` docs, `COMPATIBILITY.md:228,279`, and website `log.en.md` / `config.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_decorate_valueless_key_and_raw_suppression_tc1715)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_decorate_valueless_key_and_raw_suppression_tc1715)'`
  - `cargo nextest run --no-default-features --features storage-sqlite,storage-redb,storage-queue --test storage_concurrency_stress_test -E 'test(=dual_feature_migration_and_stress_roundtrip)'`
  - `cargo nextest run --test command_test -E 'test(/^command::config_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-08] Issue #951: log.excludeDecoration: emit Git missing-value diagnostic for valueless keys (TC-1716 / t4202#63)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — valueless `log.excludeDecoration` emits exact Git `error: missing value for 'log.excludeDecoration'` to stderr with exit 0 & decorations preserved; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-07`
- **基线现状（`bf950be`）**：`LS-03` implemented multi-value `log.excludeDecoration=<glob>` filtering and empty-string exclusion (`src/command/log.rs:816-835,970-976`), but explicitly left valueless `log.excludeDecoration` out of scope (`COMPATIBILITY.md` cites `config_kv.value NOT NULL`). On `bf950be`, `resolve_exclude_decoration_config()` discards nullability and never emits `error: missing value for 'log.excludeDecoration'` on stderr while exiting 0, leaving TC-1716 (`t/t4202-log.sh#63`) uncovered.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Title / Expected behavior #2 & #3 / AC #3 & #4 (`t/t4202-log.sh#63` / TC-1716 `parse log.excludeDecoration with no value`): valueless `log.excludeDecoration` emitting `error: missing value for 'log.excludeDecoration'` on stderr while exiting 0 and leaving decorations unchanged was explicitly put in Out of scope by `LS-03` (`plan-20261117-log-show.md:62,466-472`).
- **目标文件与锚点**：
  - `src/command/log.rs:816-836,969-977,3718,3853`
  - `crates/libra-core/src/internal/config.rs:801-850`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. Building on `LSD-07`'s `is_valueless` field on `ConfigKvEntry` / `ConfigOverrideEntry` (SQLite + Redb + root `-c` + `--file` INI), update `resolve_exclude_decoration_config()` in `src/command/log.rs:970-976` (and ensure it is called once per invocation rather than twice at lines `3718` and `3853` so the stderr error is not duplicated!) to inspect `entry.is_valueless`.
  2. 2. For each `log.excludeDecoration` entry where `entry.is_valueless == true`, emit `error: missing value for 'log.excludeDecoration'` to stderr (matching Git's `config_error_nonbool("log.excludeDecoration")` wording) and skip adding it to the exclusion list, allowing `log` to proceed and exit 0 with decorations preserved. Keep `entry.is_valueless == false && entry.value.is_empty()` as Git's explicit empty-string exclusion rule (`log.rs:817-821`).
  3. 3. Verify `ConfigKv::get_var_all_case_insensitive("log.", "excludeDecoration")` returns both persisted SQLite/Redb rows and `-c log.excludeDecoration` overrides in Git precedence order with `is_valueless` preserved.
  4. 4. Add integration test `log_exclude_decoration_valueless_diagnostic_tc1716` in `tests/command/log_test.rs` testing `-c log.excludeDecoration`, persisted valueless config entry (SQLite & Redb), empty-string `log.excludeDecoration=""` distinction, and repeatable `log.excludeDecoration=refs/tags/*`, comparing stderr/stdout/exit status against host `git 2.56.0`.
  5. 5. Update `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228` (remove the old `LS-03` intentional-difference caveat for valueless `log.excludeDecoration`), and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: When `log.excludeDecoration` is set as a valueless key (via `-c log.excludeDecoration`, SQLite/Redb valueless config row, or Git config file), `libra log --decorate=short` emits `error: missing value for 'log.excludeDecoration'` on stderr, exits 0, and leaves decorations unchanged (matching Git 2.56.0 and `t/t4202-log.sh#63` / TC-1716).
  - [x] AC2: Explicit empty string `log.excludeDecoration=''` remains distinct from a valueless key (empty string excludes all non-HEAD refs without emitting the missing-value error, matching Git).
  - [x] AC3: Repeated `log.excludeDecoration=<glob>` values (e.g. `refs/tags/*`, `tags/*`, `refs/tags/v1`) continue to apply in order, with `--decorate-refs` taking precedence and valid entries unaffected by a sibling valueless entry.
  - [x] AC4: Tests pass on both SQLite and pure-Redb; `log` and `config` docs, `COMPATIBILITY.md:228` (removing the old "valueless key unsupported" caveat), and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_exclude_decoration_valueless_diagnostic_tc1716)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_exclude_decoration_valueless_diagnostic_tc1716)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-09] Issue #953: libra log: implement --simplify-by-decoration parent rewriting, pre-limit filtering, and hidden-ref integration (TC-1724)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-10`
- **基线现状（`bf950be`）**：`LS-05` added `--simplify-by-decoration` at `src/command/log.rs:267,3720-3747`, but on `bf950be`: (1) `selected_commits.retain(...)` executes *after* `select_log_commits` already truncated history to `-n`/`--skip` (`log.rs:3672-3680`), so `-n6 --simplify-by-decoration` drops commits below 6; (2) no parent rewriting is performed — undecorated merge commits connecting distinct decorated branches are wrongly discarded, and `--parents`/`%p`/`%P` display unrewritten parents; (3) hidden-namespace refs (`refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`) are neither writable via `update-ref` (`DEFER-UR-02`) nor classified outside `refs/heads/` in `create_reference_commit_map` (`log.rs:1484-1503,6169-6196`); (4) the JSON path (`log.rs:4596-4670`) does not even apply `--simplify-by-decoration`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #2: Parent rewriting for `--simplify-by-decoration` (rewritten parents on shown commits, retaining undecorated merge commits connecting decorated branches, and applying simplification before `-n`/`--skip`) is not implemented (`src/command/log.rs:3720-3747` only calls `selected_commits.retain(...)` post-limit).
  - Body Expected behavior #4 & AC #2 (`t/t4202-log.sh#72` / TC-1724): Hidden-namespace refs (`refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`) cannot be created via `update-ref` (`DEFER-UR-02` in `issues/541.md`) and are misclassified in `log.rs::create_reference_commit_map`.
- **目标文件与锚点**：
  - `src/command/log.rs:3646-3748,3996-4008,4645-4680`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs`: move `--simplify-by-decoration` simplification ahead of `select_log_commits` (before `-n` and `--skip` slicing) and share it between both human and JSON output paths.
  2. 2. Implement Git-compatible parent rewriting (`simplify_history_by_decoration`): compute the surviving decoration set for each commit (using `LSD-10`'s arbitrary-namespace `create_reference_commit_map` + `decorate_ref_allowed` / `decorate_name_allowed` for `HEAD` and all refs); mark commits that are decorated or root commits as interesting; walk in reverse topological order rewriting each commit's parents through omitted single-parent chains, collapsing duplicate rewritten parents, and retaining any undecorated merge commit with >=2 distinct rewritten parents (matching Git `revision.c:simplify_commit`). Store rewritten parent OIDs on `SelectedLogCommit` so `--parents`, `%p`/`%P`, and `--graph` render the rewritten parents.
  3. 3. Add integration tests in `tests/command/log_test.rs` (`log_simplify_by_decoration_parent_rewriting_and_tc1724`) covering: (a) `t/t4202-log.sh#72` (`-n6 --decorate=short --pretty="tformat:%f%d" --decorate-refs-exclude="*octopus*" --simplify-by-decoration` with `refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*` created via `update-ref` and `-c log.excludeDecoration=...`); (b) undecorated merge commit connecting two decorated branches; (c) `--parents` / `%p` rewritten parent OIDs; (d) `-n` slicing after simplification — verified byte-for-byte against host `git 2.56.0`.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `--simplify-by-decoration` runs BEFORE `-n`/`--max-count` and `--skip` slicing, so `libra log -n6 --decorate=short --pretty="tformat:%f%d" --decorate-refs-exclude="*octopus*" --simplify-by-decoration` yields all 6 simplified commits matching Git 2.56.0 (`t/t4202-log.sh#72` / TC-1724).
  - [x] AC2: Parent rewriting matches Git's `simplify_commit` / `rewrite_parents`: undecorated merge commits whose simplified parents still differ (connecting distinct decorated branches) are retained, and `--parents` / `%p` / `%P` (and `--graph`) reflect the rewritten simplified parents.
  - [x] AC3: Hidden-namespace refs (`refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`, landed in `LSD-10`) participate properly with `--decorate-refs` / `--decorate-refs-exclude` / `log.excludeDecoration` / `--clear-decorations` under `--simplify-by-decoration`.
  - [x] AC4: Both human and `--json` log paths apply the same simplified commit list; tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_simplify_by_decoration_parent_rewriting_and_tc1724)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_simplify_by_decoration_parent_rewriting_and_tc1724)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-10] Issue #954: libra log & update-ref: support hidden ref namespaces, --clear-decorations order, and log.initialDecorationSet validation (TC-1727, TC-1728)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-06` added `--clear-decorations` (`src/command/log.rs:263-264,797-807`) and `initial_decoration_set_is_all` (`src/command/log.rs:842-848`), but on `bf950be`: (1) `src/command/update_ref.rs` still rejects non-heads/tags/remotes namespaces (`DEFER-UR-02` in `issues/541.md`), blocking creation of `refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`; (2) `src/command/log.rs:1484-1503,6169-6196` only detects `refs/notes/*` and misclassifies any other non-remote ref as `ReferenceKind::Local` (`refs/heads/...`); (3) `initial_decoration_set_is_all` (`src/command/log.rs:842-848`) silently ignores invalid values (like `garbage`) instead of rejecting them as required by #954 Expected behavior #2 & AC #3 (also verify `--clear-decorations` clearing earlier `log.excludeDecoration` and `--decorate-refs-exclude` for TC-1728).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1, AC #1 & AC #4 (`t/t4202-log.sh#78` TC-1727, `#79` TC-1728): Hidden-namespace refs (`refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`) cannot be created via `update-ref` (`DEFER-UR-02` in `issues/541.md`) and `log.rs::create_reference_commit_map` only handles `refs/notes/*`, misclassifying other non-remote refs as `ReferenceKind::Local`.
  - Body Expected behavior #2 & AC #3: `log.initialDecorationSet=garbage` is silently ignored in `src/command/log.rs:842-848` instead of being rejected (`invalid value for 'log.initialDecorationSet'`).
  - Body AC #4 (TC-1728 `--clear-decorations clears previous exclusions`): verify `--clear-decorations` clears prior `log.excludeDecoration` and earlier CLI `--decorate-refs-exclude` while keeping later CLI filters.
- **目标文件与锚点**：
  - `src/command/update_ref.rs`
  - `crates/libra-core/src/internal/branch.rs`
  - `crates/libra-core/src/storage/`
  - `src/command/log.rs:261-265,787-849,1484-1505,3904-3962,5020-5035,6169-6267`
  - `tests/command/log_test.rs`
  - `tests/command/update_ref_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/update-ref.md`
  - `COMPATIBILITY.md:228,276`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/update-ref.en.md`
- **实施步骤**：
  1. 1. Implement custom/hidden ref namespace storage & `update-ref` support across BOTH SQLite and pure-Redb (`DEFER-UR-02` for `refs/<ns>/*` such as `refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`, `refs/notes/*`): verify how `reference` rows store full `refs/...` names in `crates/libra-core/src/internal/branch.rs` and `crates/libra-core/src/storage/` (SQLite + Redb), ensure `Branch::list_branches_result(None)` does NOT leak `refs/hidden/*` / `refs/rewritten/*` / `refs/prefetch/*` into `libra branch` listings (add a dedicated `list_custom_refs` / `list_all_refs` helper in `crates/libra-core/src/internal/`), and enable `src/command/update_ref.rs` (positional & stdin update/create/delete/verify with reflog support) for validated `refs/<namespace>/*` names.
  2. 2. In `src/command/log.rs:1484-1503,3919-3960,5023-5035,6169-6267`: add `ReferenceKind::Other` (holding the `refs/`-stripped suffix e.g. `hidden/foo`, or full `refs/hidden/foo`), load all custom `refs/*` namespaces into `create_reference_commit_map` without misclassifying them as `ReferenceKind::Local`, and format them under `DecorateOptions::Full` as `refs/<rest>` and `DecorateOptions::Short` as `<rest>` (matching Git's `format_decoration` for non-head/tag/remote refs). Also ensure `--clear-decorations` clears earlier `log.excludeDecoration` config as well as earlier `--decorate-refs-exclude` (while preserving `--decorate-refs`/`--decorate-refs-exclude` given *after* `--clear-decorations` for TC-1728!).
  3. 3. In `src/command/log.rs:842-848`: change `initial_decoration_set_is_all()` to return `CliResult<bool>` reading `log.initialDecorationSet` via cascaded strict config (honoring `-c log.initialDecorationSet=...`), accepting `default` (`Ok(false)`) and `all` (`Ok(true)`), and returning `CliError::command_usage("invalid value for 'log.initialDecorationSet'").with_stable_code(StableErrorCode::CliInvalidArguments)` for any unrecognized value (e.g., `garbage`), verified against host `git 2.56.0`.
  4. 4. Add integration tests in `tests/command/log_test.rs` (`log_clear_decorations_and_initial_decoration_set_tc1727_tc1728`) and `tests/command/update_ref_test.rs` (`update_ref_custom_hidden_namespaces`) covering `refs/hidden/*`, `refs/rewritten/*`, `refs/prefetch/*`, `--clear-decorations`, `-c log.initialDecorationSet=all|default|garbage`, and TC-1728 post-clear exclusions, verified against host `git 2.56.0`.
  5. 5. Sync `docs/commands/{log,update-ref}.md`, `docs/commands/zh-CN/{log,update-ref}.md`, `docs/development/commands/{log,update-ref}.md`, `COMPATIBILITY.md:228,276`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,update-ref}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra update-ref` (positional and `--stdin`, create/update/delete/verify) supports arbitrary `refs/<namespace>/*` refs including `refs/hidden/*`, `refs/rewritten/*`, and `refs/prefetch/*` with full SQLite + pure-Redb parity (resolving `DEFER-UR-02` for custom ref namespaces), and `rev-parse`/`for-each-ref`/`show-ref` read them cleanly without corrupting `refs/heads/*`.
  - [x] AC2: `log.rs::create_reference_commit_map` classifies arbitrary `refs/<ns>/*` refs into `ReferenceKind::Other` (keeping full `refs/...` namespace, never misclassifying them as `ReferenceKind::Local` / `refs/heads/...`); by default they are hidden from decorations, and `--clear-decorations` or `log.initialDecorationSet=all` exposes them (`refs/hidden/...` under `--decorate=full`, `hidden/...` under `--decorate=short`, matching Git).
  - [x] AC3: `log.initialDecorationSet` accepts `default` and `all` (both config DB and `-c log.initialDecorationSet=all`) and rejects invalid values such as `garbage` with a non-zero exit and diagnostic matching Git (`invalid value for 'log.initialDecorationSet'`, #954 AC3).
  - [x] AC4: Upstream `t/t4202-log.sh#78` (TC-1727, `--clear-decorations overrides defaults`) and `#79` (TC-1728, `--clear-decorations clears previous exclusions`) pass against host `git 2.56.0` on SQLite & pure-Redb; `log` & `update-ref` docs, `COMPATIBILITY.md:228,276`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_clear_decorations_and_initial_decoration_set_tc1727_tc1728) or test(=command::update_ref_test::update_ref_custom_hidden_namespaces)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_clear_decorations_and_initial_decoration_set_tc1727_tc1728) or test(=command::update_ref_test::update_ref_custom_hidden_namespaces)'`
  - `cargo nextest run --test command_test -E 'test(/^command::update_ref_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-11] Issue #955: libra log/pager: eliminate TTY stray CR/ESC[m/ESC[K via less -R -F -X and GIT_PAGER/core.pager (TC-1730 / t4202#81)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-13` made zero production code changes and rewrote its regression test (`tty_output_no_stray_escape_sequences`) to pass `--no-pager`, bypassing `Pager::spawn_pager`. On `bf950be`, `crates/libra-core/src/utils/pager.rs:94-107` unconditionally spawns `less -R -F` (missing `-X` / `LESS=FRX`) and ignores `GIT_PAGER` / `core.pager` / `PAGER` (also deferred in `DEFER-PM-05`). On a real PTY (`TERM=vt100`) without `--no-pager`, `less -R -F` emits stray `\r`, `ESC[m`, and `\r ESC[K` sequences around `libra log --oneline` and even `--no-color`, failing TC-1730 (`t/t4202-log.sh#81`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1-#2 & AC #1-#2 & AC #4 (`t/t4202-log.sh#81` / TC-1730): `LS-13` made no production code fix (`Pager::spawn_pager` at `crates/libra-core/src/utils/pager.rs:94-107` still runs `less -R -F` without `-X`/`LESS=FRX` and ignores `GIT_PAGER`/`core.pager`, deferred in `DEFER-PM-05`), and its test passed `--no-pager`, leaving real-TTY `libra log --oneline` and `libra log --oneline --no-color` emitting stray `\r`, `ESC[m`, and `\r ESC[K` sequences.
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/pager.rs:19-215`
  - `src/command/log.rs:3774-3778,4342-4347`
  - `tests/command/log_test.rs`
  - `CLAUDE.md:266`
  - `COMPATIBILITY.md:228`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `crates/libra-core/src/utils/pager.rs:19-188`: implement Git-compatible pager resolution in `spawn_pager` / `Pager::with_config`: resolve pager command in precedence order `GIT_PAGER` env -> `core.pager` config (reading via synchronous/async config helper honoring `-c core.pager=...` on both SQLite and Redb) -> `PAGER` env -> default `"less"`; if the resolved pager command is empty or `"cat"` (when `GIT_PAGER=cat` or `core.pager=""`), write directly to stdout (avoiding needless subprocess overhead and matching Git `pager.c`); when spawning a pager shell command (`sh -c` on Unix) or default `less`, set default env `LESS=FRX` (if `LESS` is unset) and `LV=-c` (if `LV` is unset), and pass `-X` alongside `-R -F` for the default `less` path so `less` NEVER emits `ti`/`te` / `\r\x1b[K` / `ESC[m` on short output in `vt100` PTYs. Keep `LIBRA_PAGER=always|never` and `LIBRA_TEST` suppression semantics intact.
  2. 2. Verify `src/command/log.rs` emits zero progress spinners or terminal control escapes onto stdout when rendering to a TTY (confirming `color_enabled` auto-detection checks `std::io::stdout().is_terminal()` BEFORE pager redirection so colored output is preserved when piped to the pager on a TTY, matching Git's `stdout_is_tty` capture).
  3. 3. Add unit tests in `crates/libra-core/src/utils/pager.rs` for `GIT_PAGER`, `core.pager`, `LIBRA_PAGER`, and `LESS=FRX` defaults; add a real-PTY Unix integration test in `tests/command/log_test.rs` (`log_tty_pty_matches_piped_without_no_pager_tc1730`, explicitly unsetting `LIBRA_TEST` and NOT passing `--no-pager`, testing both default `TERM=vt100` and `GIT_PAGER=cat`, plus `--no-color` asserting zero `0x1b` bytes).
  4. 4. Update `CLAUDE.md:266`, `COMPATIBILITY.md:228`, `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md` to reflect `less -R -F -X` (`LESS=FRX`) and `GIT_PAGER`/`core.pager` support.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: On a real raw PTY (`TERM=vt100`, without `--no-pager` and without `LIBRA_TEST=1`), `libra log --oneline` emits the exact same bytes as piped `libra log --color --oneline --decorate` (modulo PTY ONLCR), with zero stray leading `\r`, `ESC[m`, or `\r ESC[K` sequences (`t/t4202-log.sh#81` / TC-1730).
  - [x] AC2: On a real PTY, `libra log --oneline --no-color` and `libra log --oneline --color=never` emit zero `ESC` (`0x1b`) bytes.
  - [x] AC3: `crates/libra-core/src/utils/pager.rs` honors `LIBRA_PAGER` (`always`/`never`/`auto`), `GIT_PAGER` (including `GIT_PAGER=cat` or empty string = disable pager), and `core.pager` config (SQLite + Redb + `-c core.pager=...`), and defaults `less` to `LESS=FRX` (`less -R -F -X`, never clearing/initing alternate screen on exit, matching Git's `pager.c`).
  - [x] AC4: PTY integration test (without `--no-pager` and without `LIBRA_TEST=1`) passes on SQLite & pure-Redb; `CLAUDE.md:266`, `COMPATIBILITY.md:228`, `docs/commands/log.md` (EN/zh-CN/dev), and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --lib -p libra-core -E 'test(/^utils::pager::/)'`
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_tty_pty_matches_piped_without_no_pager_tc1730)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_tty_pty_matches_piped_without_no_pager_tc1730)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-12] Issue #956: libra log: add --do-walk and --no-tags last-one-wins flags (TC-1731, TC-1732)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-10` added `--no-walk[=sorted|unsorted]` (`src/command/log.rs:270-277`) and `--tags[=<pattern>]` (`src/command/log.rs:295-302`) to `LogArgs`, but neither `--do-walk` (Expected behavior #1 & AC #3) nor `--no-tags` (Expected behavior #2) exists on `LogArgs`, and repeating `--no-walk` or `--tags` lacks `overrides_with` last-one-wins handling.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1 & AC #3: `--do-walk` (to override an earlier `--no-walk` with last-one-wins precedence) is absent from `LogArgs` (`src/command/log.rs:270-277`).
  - Body Expected behavior #2: `--no-tags` (to cancel an earlier `--tags`) is absent from `LogArgs` (`src/command/log.rs:295-302`).
- **目标文件与锚点**：
  - `src/command/log.rs:268-305,3590-3645,4596-4645`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs:270-303`: add `#[clap(long = "do-walk", overrides_with = "no_walk")] pub do_walk: bool` (and add `overrides_with_all = ["no_walk", "do_walk"]` on `no_walk`) and `#[clap(long = "no-tags", overrides_with = "tags")] pub no_tags: bool` (and add `overrides_with_all = ["tags", "no_tags"]` on `tags`). Verify clap 4 last-one-wins resolution when `--no-walk --do-walk`, `--do-walk --no-walk`, `--tags --no-tags`, `--no-tags --tags=v*`, and repeated `--no-walk=unsorted --no-walk=sorted` are passed.
  2. 2. Ensure both the human walk (`src/command/log.rs:3590-3645`) and JSON walk (`src/command/log.rs:4596-4645`) respect the resolved `args.no_walk` (which becomes `None` when `--do-walk` wins) and `args.tags` (which becomes `None` when `--no-tags` wins).
  3. 3. Add unit parse tests in `src/command/log.rs` and end-to-end tests in `tests/command/log_test.rs` (`log_do_walk_and_no_tags_precedence_tc1731_tc1732`) covering `--no-walk`/`--do-walk`, `--tags`/`--no-tags`, `sorted|unsorted` ordering, and nested annotated-tag chains (`t4205#61,#62`), verified against host `git 2.56.0`.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log --no-walk --do-walk` overrides the earlier `--no-walk` and walks full ancestry; `libra log --do-walk --no-walk` restricts to named commits (last-one-wins for repeated `--no-walk[=sorted|unsorted]` and `--do-walk`).
  - [x] AC2: `libra log --tags --no-tags` cancels `--tags` (falling back to HEAD or explicit revisions); `libra log --no-tags --tags[=<glob>]` re-enables `--tags` (last-one-wins).
  - [x] AC3: Both human and `--json` log outputs honor `--no-walk`/`--do-walk` and `--tags`/`--no-tags` precedence, and `libra log --no-walk --tags --pretty='%H %d' --decorate=full` matches Git 2.56.0 including nested annotated-tag chains (`t/t4205-log-pretty-formats.sh#61,#62` / TC-1731, TC-1732).
  - [x] AC4: Unit and integration tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_do_walk_and_no_tags_precedence_tc1731_tc1732)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_do_walk_and_no_tags_precedence_tc1731_tc1732)'`
  - `cargo nextest run --lib -E 'test(/^command::log::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-13] Issue #957: libra log: implement full Git human/relative date branches for %ah, %ch, and --date=human (I957-01 / TC-1733)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`%as`/`%cs`/`%ai`/`%ci` are implemented in `crates/libra-core/src/internal/log/formatter.rs:680-704`, but `I957-01` recorded a deviation omitting Git's human/relative wording under `DEFER-I957-02`. Verified on `bf950be` at `crates/libra-core/src/internal/log/formatter.rs:705-716,771-780`: same-day timestamps emit `%a %H:%M %z` instead of Git's `N minutes ago`/`N hours ago` (`show_date_human` / `show_date_relative`), `<5-day` and future dates diverge from Git, `issues/957.md` V1-V5 remain unchecked, and `plan-status.md:1691` still lists `issues/957.md` as `未启动`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Summary (`[13 minutes ago] # %ah`, `N minutes ago`) / Expected behavior #3 (`%ah/%ch` print Git's human-readable relative date) / AC #2 & #3 (`%ah`, `%ch` expand like Git; `--date=short/iso/human` equivalence): `I957-01` explicitly omitted the relative wording branch under `DEFER-I957-02` (`issues/957.md:121,488`), violating `ADR-957-02` (`formatter.rs:705-716,771-780` prints `%a %H:%M %z` for same-day commits and diverges on <5-day/future timestamps).
  - Incomplete card closeout: `issues/957.md` V1-V5 and completion criteria remain unchecked `[ ]` and `plan-status.md:1691` still shows `未启动`.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/log/formatter.rs:675-785`
  - `tests/command/log_test.rs`
  - `docs/development/plan/issues/957.md`
  - `docs/development/plan/plan-status.md`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. Probe host `git 2.56.0` (`date.c:show_date_human` & `show_date_relative`) across all time deltas (future, 0s..59s, 1m..59m, 1h..5h/same-day, 1..4 days, same-year >5 days, cross-year, with non-UTC timezone offsets) to pin exact Git 2.56.0 output rules for `%ah`, `%ch`, and `--date=human`.
  2. 2. In `crates/libra-core/src/internal/log/formatter.rs:680-784`: extract a single pure, testable helper `format_human_date(timestamp: i64, offset: FixedOffset, now: DateTime<Utc>) -> String` implementing Git's full `show_date_human` / `show_date_relative` decision tree (relative wording for recent same-day / <6h, `<5 days` weekday + `HH:MM`, `<180 days` / same-year `Mon DD HH:MM`, older `Mon DD YYYY`, and Git's future-date handling), and call it from BOTH `format_fixed_date` (`%ah`/`%ch`, lines `705-716`) and `format_timestamp_with_timezone` (`--date=human`, lines `771-780`) so there is a single source of truth. Verify `%as/%cs/%ai/%ci/%ah/%ch` ignore `--date=<mode>` while `%ad`/`%cd` honor it.
  3. 3. Add exhaustive deterministic unit tests in `crates/libra-core/src/internal/log/formatter.rs` testing `format_human_date` at every boundary with fixed `now`, plus end-to-end integration tests in `tests/command/log_test.rs` (`log_pretty_date_placeholders_and_human_date_tc1733`) comparing `libra log` output against host `git 2.56.0` for recent (same-minute/hour), recent-day, same-year, multi-year, and `--pretty=reference` (`t4205#106`) commits.
  4. 4. Update `docs/development/plan/issues/957.md` (close `DEFER-I957-02` and check V1-V5), `docs/development/plan/plan-status.md`, `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `%ah`, `%ch`, and `--date=human` implement ALL branches of Git's `date.c:show_date_human` / `show_date_normal`: recent commits (< 6h / same-day relative like `13 minutes ago`, `2 hours ago`, `5 seconds ago` or exact Git `show_date_human` thresholds verified against Git 2.56.0), < 5 days (`Tue 10:00`), < 180 days / same year (`Nov 3 10:00`), older (`Nov 3 2025`), and future timestamps (`in the future` / explicit date matching Git 2.56.0).
  - [x] AC2: Fixed-format placeholders `%as`, `%cs`, `%ai`, `%ci`, `%ah`, `%ch` always ignore an explicit `--date=<mode>` while `%ad`/`%cd` honor `--date=short|iso|human|...` identically to Git (`t/t4205-log-pretty-formats.sh#43-#59` and `#106` / TC-1733).
  - [x] AC3: Deterministic unit tests with injected `now` timestamps cover every boundary (seconds/minutes/hours ago, 5-day boundary, 180-day/year boundary, future dates, non-UTC offsets, DST/leap-year edges) AND end-to-end integration tests compare `%as/%cs/%ai/%ci/%ah/%ch` and `--date=short|iso|human` directly against host `git 2.56.0` on SQLite & pure-Redb.
  - [x] AC4: `issues/957.md` V1-V5 checkboxes & `plan-status.md` are completed, `DEFER-I957-02` is closed, and `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --lib -p libra-core -E 'test(/^internal::log::formatter::/)'`
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_pretty_date_placeholders_and_human_date_tc1733)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_pretty_date_placeholders_and_human_date_tc1733)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-14] Issue #959: libra log: implement color.decorate.stash, color.decorate.grafted, and refs/stash & grafted decorations (TC-1734 / t4207)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-07` implemented `color.decorate.{HEAD,branch,remoteBranch,tag}` and `color.diff.commit`/`diff.color.commit` (`src/command/log.rs:852-859,934-967`), but explicitly marked `color.decorate.stash` and `color.decorate.grafted` as Out of scope / unscheduled. On `bf950be`: (1) `DecorateColors` (`log.rs:852-859`) has no `stash` or `grafted` slots (it reads non-Git `color.decorate.replaced` instead of `color.decorate.grafted` at line `963`); (2) `create_reference_commit_map` (`log.rs:6169-6267`) and `collect_all_reference_tips` never read `.libra/refs/stash`, so stash commits are never decorated; (3) shallow/grafted boundary commits never emit the `grafted` decoration.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1 & AC #1 (`t/t4207-log-decoration-colors.sh#2` / TC-1734): `color.decorate.stash` and rendering `refs/stash` decorations in `log --decorate` are unimplemented (explicitly marked Out of scope / unscheduled in `LS-07`).
  - Body Expected behavior #1 & AC #3 (`t4207` grafted-decoration test): `color.decorate.grafted` and rendering `grafted` decorations in `log --decorate` are unimplemented (explicitly marked Out of scope / unscheduled in `LS-07`).
- **目标文件与锚点**：
  - `src/command/log.rs:850-968,1484-1505,1800-1850,3904-3970,5020-5035,6169-6267`
  - `src/command/stash.rs:2510-2535`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs:852-859,934-967`: add `stash: Option<String>` (default `1;35`) and `grafted: Option<String>` (default `1;34`) to `DecorateColors`; resolve `color.decorate.stash` and `color.decorate.grafted` (case-insensitively via `resolve_color_slot`, respecting `-c` and SQLite/Redb); use `decorate_colors.grafted` for both `grafted` and `replaced` markers (matching Git `log-tree.c:DECORATION_GRAFTED`, keeping `color.decorate.replaced` as an optional fallback only if `color.decorate.grafted` is unset or aligning strictly to Git's `color.decorate.grafted` — verify against Git 2.56.0!).
  2. 2. In `src/command/log.rs:1484-1503,3919-3965,5023-5035,6169-6267`: add `ReferenceKind::Stash` (`reference_namespace` returning `""` with name `"refs/stash"`, so `decorate_name_allowed` at line `803` `name.starts_with("refs/stash")` matches directly!); read the reconciled stash tip OID from `.libra/refs/stash` (reusing `src/command/stash.rs` read helper without mutating on read-only log) into `create_reference_commit_map` AND `collect_all_reference_tips` (so `log --all` includes the stash commit like Git `t4207#2`). Format stash decoration as `refs/stash` (matching Git's `t4207#2` in both short and full modes — verify exact Git 2.56.0 output!).
  3. 3. In `src/command/log.rs:3962-3965`: detect grafted/shallow commits (`shallow.is_shallow(&commit.id)` from `load_walk_shallow()`) and emit `"grafted"` colored with `decorate_colors.grafted` (after ordinary ref decorations, matching Git `t4207`).
  4. 4. Add integration tests in `tests/command/log_test.rs` (`log_decorate_colors_stash_and_grafted_tc1734`) reproducing `t/t4207-log-decoration-colors.sh#2` (HEAD, branch, remoteBranch, tag with `reverse bold yellow`, stash with `magenta`, grafted with `black`, `diff.color.commit=yellow`, `--first-parent --no-abbrev --decorate --oneline --color=always --all`) and verifying color codes against host `git 2.56.0`.
  5. 5. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log --decorate --color=always` reads `color.decorate.stash` (default bold magenta `1;35` per Git) and `color.decorate.grafted` (default bold blue `1;34` per Git) using full Git color attribute syntax (e.g., `reverse bold yellow`, `magenta`, `black`), cascaded across SQLite/Redb and `-c`.
  - [x] AC2: When `refs/stash` exists (`.libra/refs/stash`), `create_reference_commit_map` loads it as `ReferenceKind::Stash` (`refs/stash` under `--decorate=full`, `refs/stash` under `--decorate=short` matching Git `t4207#2`), colors it with `color.decorate.stash`, and `--all` includes `refs/stash` when walking tips (`collect_all_reference_tips`).
  - [x] AC3: Grafted / shallow-boundary commits emit the `grafted` decoration colored by `color.decorate.grafted`, and replaced commits also use `color.decorate.grafted` (matching Git's `color.decorate.grafted` slot used in `t4207#2,#3,#4`).
  - [x] AC4: With the full `t/t4207-log-decoration-colors.sh#2` configuration (`diff.color.commit=yellow`, `color.decorate.{branch,remoteBranch,tag,stash,grafted,HEAD}`), `libra log --first-parent --no-abbrev --decorate --oneline --color=always --all` produces the exact decoded colors of host `git 2.56.0` on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_decorate_colors_stash_and_grafted_tc1734)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_decorate_colors_stash_and_grafted_tc1734)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-15] Issue #960: replace, log & for-each-ref: honor GIT_REPLACE_REF_BASE globally, color replaced with color.decorate.grafted, and list refs/replace*/** (TC-1735, TC-1736)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — central `GIT_REPLACE_REF_BASE` custom replace namespace across `replace`/`load_object`/`log`/`show`/`cat-file`/`rev-parse`/`for-each-ref`/`update-ref`, `color.decorate.grafted` for `(replaced)` decoration (`TC-1735`/`1736`), and `for-each-ref` `refs/replace*/**` enumeration & wildmatch globs; SQLite + pure-Redb green; **closes `LSD` 27/27 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-14`
- **基线现状（`bf950be`）**：`LS-08` added `(replaced)` display and a local `replace_ref_base()` ONLY inside `src/command/log.rs:2698-2716,3963-3965`. On `bf950be`: (1) `crates/libra-core/src/internal/replace.rs:13,165-172` hardcodes `REPLACE_REF_DIR = "refs/replace"` and ignores `GIT_REPLACE_REF_BASE`, so `src/command/replace.rs` and every reader (`load_object`, `log`, `rev-parse`, `cat-file`, `show`) ignore `GIT_REPLACE_REF_BASE`; (2) `src/command/log.rs:963-965` reads `color.decorate.replaced` instead of `color.decorate.grafted`; (3) `src/command/for_each_ref.rs:340-467` only enumerates heads, remotes, and tags, never listing `refs/replace/*` or `refs/replace2/*` and failing Comment #1's `'refs/replace*/**'` and `'refs/*'` glob queries.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #2 & AC #3: `color.decorate.grafted` is not used for the `replaced` marker (`LS-08` implemented `color.decorate.replaced` instead).
  - Body Expected behavior #3-#4 & AC #2: `GIT_REPLACE_REF_BASE` is ignored by `libra replace` (create/list/delete/graft) and by all object readers (`load_object`, `log`, `rev-parse`, `cat-file`, `show`), which still hardcode `refs/replace` in `crates/libra-core/src/internal/replace.rs:13,165-172`.
  - Comment #1 (2026-11-02, TC-1736): `libra for-each-ref` does not enumerate `refs/replace/*` or custom `refs/replace*/**` namespaces, and glob patterns like `'refs/replace*/**'` / `'refs/*'` return empty (needed by upstream `remove_replace_refs` helper).
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/replace.rs:13-172`
  - `src/command/replace.rs:183-225`
  - `src/command/log.rs:963-966,2697-2716,3962-3966`
  - `src/command/for_each_ref.rs:340-470`
  - `src/command/update_ref.rs`
  - `tests/command/replace_test.rs`
  - `tests/command/log_test.rs`
  - `tests/command/for_each_ref_test.rs`
  - `COMPATIBILITY.md:228,233,269`
  - `docs/commands/replace.md`
  - `docs/commands/for-each-ref.md`
  - `docs/commands/log.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/replace.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/for-each-ref.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `crates/libra-core/src/internal/replace.rs:13-172`: implement a validated `effective_replace_ref_dir() -> String` helper honoring `GIT_REPLACE_REF_BASE` (default `"refs/replace"`, stripping trailing `/`, normalizing/validating against path traversal `..` and requiring a valid `refs/` prefix or relative ref namespace like Git `check_refname_format`), and use it in `replace_dir()` so `replace::resolve`, `snapshot`, `effective_replace_signature`, `src/command/replace.rs` (create/list/delete/graft), `load_object`, `rev-parse`, `cat-file`, `show`, and `log` ALL share one single source of truth! Remove the duplicated `replace_ref_base()`/`has_replace_ref()` in `src/command/log.rs:2698-2716` in favor of `libra_core::internal::replace`.
  2. 2. In `src/command/log.rs:963-965,3963-3965`: wire the `replaced` decoration color to `decorate_colors.grafted` (`color.decorate.grafted` from `LSD-14`) so `t/t4207-log-decoration-colors.sh#3` (TC-1735) and `#4` (TC-1736) render `<BLACK>replaced<RESET>` when `color.decorate.grafted=black`.
  3. 3. In `src/command/for_each_ref.rs:340-468`: when `show_all` is true, scan loose replace namespaces under `<storage>/refs/` (all `refs/replace*/*` directories plus the active `GIT_REPLACE_REF_BASE` directory, validating OID filenames and target OIDs via `parse_repo_oid`) and emit `RefEntry` records with full refname (`refs/replace/<oid>`, `refs/replace2/<oid>`, etc.) and resolved object type (`commit`/`tree`/`blob`/`tag`); verify `matches_ref_pattern` handles Git wildmatch globs (`refs/replace*/**`, `refs/*`) properly (aligning with `wildmatch` if currently prefix-only). Also ensure `update-ref` (`src/command/update_ref.rs`) can delete `refs/replace*/*` refs when piped from `for-each-ref --format='delete %(refname)' | update-ref --stdin` (Comment #1 cleanup helper)!
  4. 4. Add integration tests in `tests/command/replace_test.rs`, `tests/command/log_test.rs`, and `tests/command/for_each_ref_test.rs` (`replace_env_ref_base_and_log_decoration_tc1735_tc1736`, `for_each_ref_lists_replace_namespaces_and_globs`) covering `GIT_REPLACE_REF_BASE=refs/replace2/`, `replace -l`/`-d`/`--graft`, `log --decorate --color=always`, `cat-file`, `rev-parse`, and `for-each-ref 'refs/replace*/**' --format='delete %(refname)'`, verified against host `git 2.56.0`.
  5. 5. Sync `docs/commands/{log,replace,for-each-ref}.md`, `docs/commands/zh-CN/{log,replace,for-each-ref}.md`, `docs/development/commands/{log,replace,for-each-ref}.md`, `COMPATIBILITY.md:228,233,269`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,replace,for-each-ref}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `GIT_REPLACE_REF_BASE=<ns>` is honored centrally in `crates/libra-core/src/internal/replace.rs` so `libra replace` (create, `--graft`, `--edit`, `-l`, `-d`, `--convert-graft-file`) AND every object reader (`log`, `show`, `rev-parse`, `cat-file`, `load_object`) read/write strictly under the active namespace; without `GIT_REPLACE_REF_BASE`, replacements in `refs/replace2/` neither list nor apply, and with `GIT_REPLACE_REF_BASE=refs/replace2/` only `refs/replace2/` lists and applies.
  - [x] AC2: `libra log --decorate --color=always` colors the `replaced` marker with `color.decorate.grafted` (matching `t/t4207-log-decoration-colors.sh#3` TC-1735 and `#4` TC-1736 with `replace --graft`).
  - [x] AC3: `libra for-each-ref` enumerates loose replace refs under `refs/replace/*` and custom `refs/replace*/*` (and any `refs/*` loose replace namespaces), and pattern matching handles Git globs like `'refs/replace*/**'` and `'refs/*'` so `libra for-each-ref 'refs/replace*/**' --format='delete %(refname)'` lists all replace refs for cleanup (Comment #1).
  - [x] AC4: Tests pass on both SQLite and pure-Redb; `log`, `replace`, and `for-each-ref` docs, `COMPATIBILITY.md:228,233,269`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::replace_test::replace_env_ref_base_and_log_decoration_tc1735_tc1736) or test(=command::for_each_ref_test::for_each_ref_lists_replace_namespaces_and_globs)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::replace_test::replace_env_ref_base_and_log_decoration_tc1735_tc1736) or test(=command::for_each_ref_test::for_each_ref_lists_replace_namespaces_and_globs)'`
  - `cargo nextest run --test command_test -E 'test(/^command::replace_test::/) or test(/^command::for_each_ref_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-16] Issue #961: libra log -L: support +count/-count ranges, tree-based EOF/cannot-be-traced checks, and -L --full-diff pre-path guard (TC-1737, TC-1792)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-17` and `LS-32` implemented basic `-L<start>,<end>:<file>` and `-L:<funcname>:<file>` plus pathspec/`--follow` checks (`src/command/log.rs:2381-2422,2668-2695`), but on `bf950be`: (1) `parse_line_range` (`log.rs:2397-2406`) rejects `+count` and `-count` relative end specs (`-L<start>,+<count>:<file>`); (2) `validate_line_range_args` (`log.rs:2684-2693`) checks `range.file.exists()` on the worktree instead of the commit tree and never checks out-of-range EOF bounds or `"cannot be traced"` diagnostics; (3) Comment #1 (TC-1792 / `t4211#93`): `--full-diff` does not exist on `LogArgs` and `-L` + `--full-diff` does not fail before path resolution with `fatal: -L does not yet support the requested diff format` (exit 128).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1: `-L<start>,+<count>:<file>` (and relative `-<count>`) range syntax is not implemented in `parse_line_range` (`src/command/log.rs:2397-2406`).
  - Body Expected behavior #3: Out-of-range `-L<n>:<file>` beyond EOF and `'cannot be traced'` diagnostics are unimplemented (`validate_line_range_args` at `src/command/log.rs:2684-2693` only checks worktree `range.file.exists()`).
  - Comment #1 (2026-11-03, TC-1792 / `t4211-line-log.sh#93`): `log -L... --full-diff` must fail BEFORE path resolution (even on missing file or unborn HEAD) with `fatal: -L does not yet support the requested diff format` (exit 128), across all `-L` forms (`<start>,<end>`, `<start>,+<count>`, `:<funcname>`).
- **目标文件与锚点**：
  - `src/command/log.rs:2381-2696,4176-4185`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs`: add `#[clap(long = "full-diff")] pub full_diff: bool` to `LogArgs` (note: full `--full-diff` non-`-L` pathspec behavior is completed in `LSD-22`, while `LSD-16` adds the flag and the pre-path `-L` guard immediately so TC-1792 works even on unborn HEAD / nonexistent files).
  2. 2. Add a centralized pre-walk, pre-path-resolution guard `validate_line_range_early(args: &LogArgs, paths: &[String])` called BEFORE resolving HEAD/commits/paths: (a) if `!args.line_range.is_empty()` and `args.full_diff` (and prepare the same guard hook for `LSD-19`'s `--stat`/`--numstat`/`--shortstat`/`--dirstat`), return `CliError::fatal("-L does not yet support the requested diff format").with_exit_code(128).with_stable_code(StableErrorCode::CliInvalidArguments)` before touching any path or commit; (b) reject pathspec (`fatal: -L<range>:<file> cannot be used with pathspec`, exit 128) and `--follow` (`fatal: --follow requires exactly one pathspec`, exit 128).
  3. 3. In `src/command/log.rs:2381-2422` (`parse_line_range`): support Git's relative line-range forms: `<start>,+<count>` (computing `end = start.saturating_add(count.saturating_sub(1))`, with `+0` clamped to `start`), `<start>,-<count>` (computing `actual_start = start.saturating_sub(count.saturating_sub(1)).max(1), actual_end = start`), and empty end `<start>,` (to EOF); reject `start == 0` (or clamp per Git) and non-numeric/empty specs clearly.
  4. 4. Update `resolve_line_ranges` & `validate_line_range_args` (`src/command/log.rs:2668-2695`) to load the blob from the starting commit's tree (instead of `range.file.exists()` on disk!), validate `range.file` exists in that tree (`There is no path <file> in the commit`), check `start <= total_lines` (emitting `file <file> has only <N> lines` with exit 128 when beyond EOF), clamp `end` to `total_lines`, and for `:<funcname>:` emit Git's `cannot be traced` / `no match` diagnostic when the function is absent or cannot be traced. Also ensure `filter_patch_to_ranges` tracks per-commit remapped ranges accurately across multiple commits (including root commits) rather than re-resolving HEAD ranges during rendering at `log.rs:4180`!
  5. 5. Add unit tests for `parse_line_range` (`+count`, `-count`, bounds) and integration tests in `tests/command/log_test.rs` (`log_line_range_plus_count_eof_and_full_diff_guard_tc1737_tc1792`) covering `-L1,+3:file`, EOF out-of-range, missing tree path, untraceable function, and `-L... --full-diff` (on both valid repo and unborn HEAD / missing file), verified against host `git 2.56.0`.
  6. 6. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log -L<start>,+<count>:<file>` (and `-L<start>,-<count>:<file>` plus `-L<start>,<end>:<file>` and `-L:<funcname>:<file>`) parses accurately (`start, +count` -> `start ..= start + count - 1`, `start, -count` -> `start.saturating_sub(count - 1).max(1) ..= start`) and emits the exact traced line-range patch history matching Git (`t/t4211-line-log.sh`).
  - [x] AC2: `-L` validates file existence and line-range bounds against the starting commit's tree (NOT `std::path::Path::exists()` in the working tree), failing with Git-compatible exit 128 diagnostics for missing paths (`There is no path <file> in the commit`), out-of-range start lines beyond EOF (`file <file> has only N lines`), and untraceable range/function targets (`cannot be traced` / `no match`).
  - [x] AC3: `libra log -L... --full-diff` (for all `-L` forms: `<start>,<end>`, `<start>,+<count>`, `:<funcname>`, even when the file does not exist or HEAD is unborn) fails BEFORE path resolution with `fatal: -L does not yet support the requested diff format` and exit 128 (Comment #1 / TC-1792 / `t/t4211-line-log.sh#93`).
  - [x] AC4: Unit and integration tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_line_range_plus_count_eof_and_full_diff_guard_tc1737_tc1792)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_line_range_plus_count_eof_and_full_diff_guard_tc1737_tc1792)'`
  - `cargo nextest run --lib -E 'test(/^command::log::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-17] Issue #962: libra log: support --follow/--no-follow last-one-wins cancellation and exit-128 pathspec diagnostic (TC-1737)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-16` converted `--follow` to an optional-value flag (`src/command/log.rs:600-612`), but left `conflicts_with = "no_follow"` on `LogArgs::follow` (`log.rs:606`), causing `libra log --follow --no-follow [-- <file>]` to fail with a clap conflict error instead of cancelling `--follow` (Expected behavior #2 & AC #3). Additionally, `resolve_follow_path` (`log.rs:1859-1862`) and `validate_line_range_args` (`log.rs:2679-2682`) return `CliError::command_usage(...)` (exit 129) instead of exit 128 (`fatal: --follow requires exactly one pathspec`, AC #2).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #2 & AC #3: `--no-follow` cancelling an earlier `--follow` fails in clap because `src/command/log.rs:606` still has `conflicts_with = "no_follow"`.
  - Body AC #2: `libra log --follow` with no path (and `-L` + `--follow`) exits 129 (`LBR-CLI-002`) instead of exit 128 with `--follow requires exactly one pathspec`.
- **目标文件与锚点**：
  - `src/command/log.rs:600-613,1854-1866,2678-2684`
  - `src/command/log/config.rs:38-43`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs:600-612`: replace `conflicts_with = "no_follow"` on `LogArgs::follow` with `overrides_with_all = ["follow", "no_follow"]`, and add `overrides_with_all = ["follow", "no_follow"]` on `LogArgs::no_follow` so `--follow --no-follow` sets `follow = None, no_follow = true` and `--no-follow --follow` sets `follow = Some(""), no_follow = false` (true last-one-wins). Verify `src/command/log/config.rs:38` (`let follow = if args.follow.is_some() || args.no_follow { false } else { configured_follow().await? };`) handles both directions properly.
  2. 2. In `src/command/log.rs:1859-1862` (`resolve_follow_path`) and `src/command/log.rs:2678-2683` (`validate_line_range_args`): change the `--follow requires exactly one pathspec` error to `CliError::fatal("--follow requires exactly one pathspec").with_exit_code(128).with_stable_code(StableErrorCode::CliInvalidArguments)` (or check whether `LIBRA_FINE_EXIT_CODES` is unset -> exit 128 matching Git and #962 AC #2, updating any existing `LS-16` test expecting 129 if needed).
  3. 3. Add integration tests in `tests/command/log_test.rs` (`log_follow_no_follow_last_wins_and_exit_128_tc1737`) verifying: (a) `--follow --no-follow -- <renamed_file>` stops at the rename commit while `--no-follow --follow -- <renamed_file>` follows across renames; (b) `log --follow` with 0 paths, 2 paths, and `-L1,1:b.c --follow` / `--follow -L1,1:b.c` all exit 128 with `--follow requires exactly one pathspec`; (c) `log.follow=true` + `--no-follow` override.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log --follow --no-follow -- <file>` and `libra log --follow --no-follow` succeed with `--no-follow` cancelling `--follow` (last-one-wins), and `libra log --no-follow --follow -- <file>` re-enables `--follow` (no clap conflict error).
  - [x] AC2: `libra log --follow` with zero or multiple pathspecs (as well as `libra log -L1,1:b.c --follow` and `libra log --follow -L1,1:b.c`) exits with status 128 and emits `fatal: --follow requires exactly one pathspec` (matching #962 AC #2 and `t/t4211-line-log.sh#2` steps 3-5).
  - [x] AC3: `log.follow=true` (SQLite & Redb + `-c log.follow=true`) enables rename following for single-file pathspecs and is overridden by `--no-follow`; `--follow=<FILE>` deprecated form continues to work.
  - [x] AC4: Tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_follow_no_follow_last_wins_and_exit_128_tc1737)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_follow_no_follow_last_wins_and_exit_128_tc1737)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-18] Issue #963: libra log: fix --output=<file> interaction with -q/--quiet (Expected #3, TC-1745)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`LS-15`/`LS-36`/`LS-37` implemented `--output=<file>` creation, in-place overwrite, `.libra/` guard, unwritable error, and `--json` redirection (`src/command/log.rs:4343-4445`), but `src/command/log.rs:3694-3707` returns early when `output.quiet` is true *before* `LogSink::open(&args, output)`. Because `-q`/`--quiet` is parsed as global `output.quiet` (`src/cli.rs:1043`), `libra log -q --output=<file>` neither creates/truncates `<file>` nor writes commit headers, diverging from Git (`git log -q` suppresses patches while writing the commit log to `--output=<file>`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 (`--output` interacts with `--quiet` (`-q`) like Git): uncovered in `LS-15`/`LS-36`/`LS-37`; `src/command/log.rs:3694-3707` returns early before `LogSink::open` when `output.quiet` is true, so `libra log -q --output=<file>` never creates/truncates `<file>` or writes commit headers.
- **目标文件与锚点**：
  - `src/command/log.rs:3280-3295,3690-3712,4337-4450`
  - `src/cli.rs:1040-1046`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. Audit existing `tests/command/log_test.rs` and `tests/compat/` usages of `libra --quiet log` vs `libra log -q` / `libra log --quiet` to distinguish Libra's global `--quiet` / `--machine` suppression contract from Git's `log -q` (`--no-patch`) + `--output=<file>` contract (note how `src/cli.rs:2563-2765` already distinguishes root vs subcommand `-q` for `pull` and `am`, and `src/command/show.rs:644-668` handles `show --quiet`).
  2. 2. In `src/command/log.rs:3694-3707` (and `src/cli.rs` if subcommand `-q` needs explicit separation from root `--quiet`): when `args.output.is_some()` and `-q`/`--quiet` is passed (and not `--machine`), do NOT return early before `LogSink::open`; instead treat `-q` as suppressing diff/patch output (`patch = false`, `stat = false`, `shortstat = false`, `raw = false`, `numstat = false`, `dirstat = None` unless overridden by later diff flags, matching Git's `git log -q` = `--no-patch`), open `LogSink`, and write the commit log into `<file>` leaving stdout empty. Keep root `libra --quiet log` (without `--output`) and `--machine` preserving existing validation-only behavior.
  3. 3. Add integration tests in `tests/command/log_test.rs` (`log_output_with_quiet_matches_git_tc1745`) covering: (a) `libra log -q --output=out.txt` and `libra log -p -q --output=out.txt` creating/truncating `out.txt` with commit headers only (no patch) and empty stdout, matching host `git 2.56.0`; (b) `libra log -q --output=/nonexistent/dir/out.txt` and `.libra/out.txt` failing cleanly; (c) `libra log --output=out.txt -L :func:file.c` writing line-log output with empty stdout.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log -q --output=<file>` and `libra log --quiet --output=<file>` (and `-p -q --output=<file>`) suppress patch output (Git `-q` = `--no-patch`), create/truncate `<file>`, write the commit log into `<file>`, leave stdout empty, and exit 0, matching `git log -q --output=<file>`.
  - [x] AC2: When `--output=<file>` targets an unwritable path, a directory, or a path inside `.libra/`, `libra log -q --output=<file>` still validates and fails with the same diagnostic as without `-q`.
  - [x] AC3: Root global `libra --quiet log` (without `--output`) and `--machine` keep existing Libra global quiet-mode contracts intact (zero regression in existing `log_test` / `compat_*` suites), while `libra log -q` / `libra log --quiet` behaves like Git's `--no-patch` when used with `--output=<file>` (and verify Git's `log -q` behavior without `--output` vs existing Libra tests).
  - [x] AC4: `libra log --output=log -L :main:b.c` (together with `LSD-16`) leaves stdout empty and writes the exact line-log output to `log` (`t/t4211-line-log.sh#37` / TC-1745) on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_output_with_quiet_matches_git_tc1745)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_output_with_quiet_matches_git_tc1745)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-19] Issue #964: libra log: add --summary, enforce -L diff-format rejections, and scope -L --raw/--name-only/--name-status/--summary (TC-1749..1755, TC-1794)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-20` added `--raw`, `--numstat`, and `--dirstat` to `LogArgs`, but on `bf950be`: (1) `--summary` is completely absent from `LogArgs` (Comment #1 / TC-1794 exits 129); (2) `-L` + `--stat`/`--numstat`/`--shortstat`/`--dirstat` succeeds instead of failing with `fatal: -L does not yet support the requested diff format` (TC-1752..TC-1755); (3) `src/command/log.rs:4074-4092` calls `commit_diff_output(&commit, &[])` with no pathspec/`-L` scoping and returns `None` on root commits, hardcodes `no_abbrev = false` at line `4078` (ignoring `args.no_abbrev`), and prepends `\n` even when `message` is empty (`--format=`) at line `4083`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 & AC #3 (TC-1752..TC-1755): `log -L` combined with `--stat`, `--numstat`, `--shortstat`, or `--dirstat` does not fail with `fatal: -L does not yet support the requested diff format`.
  - Body Expected behavior #1/#3/#4 & AC #1-#2 (TC-1749..TC-1751): `log -L` combined with `--raw`, `--name-only`, or `--name-status` does not scope output to the `-L` file/range (`commit_diff_output` diffs the entire commit and skips root commits), `--raw` ignores `--no-abbrev`, and `--format=` gets a spurious leading blank line.
  - Comment #1 (2026-11-03, TC-1794 / `t4211-line-log.sh#95`): `log --summary` is not accepted by `LogArgs` (exit 129) and `log -L:func2:file.c --summary --format=` is uncovered.
- **目标文件与锚点**：
  - `src/command/log.rs:165-173,394-404,3075-3115,4074-4106,6685-6703`
  - `src/command/diff/render.rs:375-410`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs`: add `#[clap(long = "summary", overrides_with = "summary")] pub summary: bool` to `LogArgs` and wire `summary` into `DiffFormatSelection` / `parse_diff_formats` (cleared by later `-s`/`--no-patch` like other diff-format flags).
  2. 2. Extend `LSD-16`'s pre-path `-L` guard (`validate_line_range_early`) so `!args.line_range.is_empty()` combined with any of `diff_formats.stat`, `diff_formats.numstat`, `diff_formats.shortstat`, `args.dirstat.is_some()`, or `args.dirstat_by_file.is_some()` fails with `fatal: -L does not yet support the requested diff format` (exit 128, `LBR-CLI-002`).
  3. 3. Fix `commit_diff_output` (`src/command/log.rs:6686-6702`) to accept `paths: &[PathBuf]` (passing `-- <paths>` to `DiffArgs`) AND handle parentless root commits (diffing against the empty tree so `--raw`, `--numstat`, and `--summary` work on root commits like TC-1794!). When `-L` is active, restrict the diff/changes paths to the `-L`-traced file(s) (`commit_path_filters` populated from `-L` ranges) and suppress default patch output when `--raw`/`--name-only`/`--name-status`/`--summary` was explicitly given without `-p`.
  4. 4. Fix `src/command/log.rs:4074-4092`: pass `args.no_abbrev` into `format_diff_raw(&output, args.no_abbrev, args.null)`, avoid injecting a leading `\n` when `message.is_empty()` (`if !message.is_empty() && !message.ends_with('\n')`), and render `--summary` via `crate::command::diff::render::format_diff_summary(&output)` (producing ` create mode 100644 <path>` with leading space, and empty output on modification-only commits). Also check that `--name-only` / `--name-status` with `-L` only lists the `-L` file(s).
  5. 5. Add integration tests in `tests/command/log_test.rs` (`log_diff_format_options_and_summary_with_line_log_tc1749_tc1794`) covering TC-1749 (`-L --raw --format=`), TC-1750 (`--name-only`), TC-1751 (`--name-status`), TC-1752..1755 (`-L` + `--stat`/`--numstat`/`--shortstat`/`--dirstat` exit 128), `--raw --no-abbrev`, `log -1 --summary` (add + modify-only), and TC-1794 (`-L:func2:file.c --summary --format=`), verified against host `git 2.56.0`.
  6. 6. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log -L...` combined with `--stat`, `--numstat`, `--shortstat`, `--dirstat`, or `--dirstat-by-file` fails BEFORE path resolution with `fatal: -L does not yet support the requested diff format` and exit 128 (TC-1752..TC-1755 / `t4211#44-#45`).
  - [x] AC2: `libra log -L1,24:b.c --raw --format=` (TC-1749), `--name-only --format=` (TC-1750), and `--name-status --format=` (TC-1751) scope diff output strictly to the `-L`-traced file(s) (including root commits, with no spurious leading blank line when `--format=` is empty), and `--raw` honors `--no-abbrev` (full OIDs) and emits no `diff --git`/`@@` lines.
  - [x] AC3: `libra log --summary` is accepted by `LogArgs` and emits Git's summary lines (` create mode <mode> <path>`, ` delete mode <mode> <path>`, rename/mode change) with empty output on modification-only commits; combined with `-L` (`libra log -L:func2:file.c --summary --format=`, Comment #1 / TC-1794 / `t4211#95`), emits ` create mode 100644 file.c` for the root commit that added `file.c`.
  - [x] AC4: `log --numstat` and `log --dirstat` without `-L` continue to match Git (including root commits and pathspecs); all tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_diff_format_options_and_summary_with_line_log_tc1749_tc1794)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_diff_format_options_and_summary_with_line_log_tc1749_tc1794)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-20] Issue #965: libra log: enable last-one-wins overrides for --since/--after and --until/--before with -L composition (TC-1760)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05 — last-one-wins overrides for `--since`/`--after` and `--until`/`--before` plus RFC 2822 / raw `<ts> <tz>` / `@<ts>` date parsing and `-L` composition verified) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-11` added `visible_alias = "after"` to `LogArgs::since` (`src/command/log.rs:234-235`) and `visible_alias = "before"` to `LogArgs::until` (`src/command/log.rs:237-238`), but omitted `overrides_with = "since"` and `overrides_with = "until"`, so passing both `--since` and `--after` (or `--until` and `--before`) fails in clap with `cannot be used multiple times` instead of last-one-wins (AC #2).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 & AC #2: combining `--since` and `--after` (or `--until` and `--before`) fails in clap with `cannot be used multiple times` because `LogArgs::since` and `LogArgs::until` (`src/command/log.rs:234-238`) lack `overrides_with`.
  - Body AC #3 (`t/t4211-line-log.sh#54` / TC-1760): end-to-end `-L:func2:file.c --before=<ts> --no-patch --format=%h` composition verification.
- **目标文件与锚点**：
  - `src/command/log.rs:233-240,1514-1521`
  - `crates/libra-core/src/internal/log/date_parser.rs`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. In `src/command/log.rs:233-239`: add `overrides_with = "since"` on `LogArgs::since` and `overrides_with = "until"` on `LogArgs::until` so `--since X --after Y`, `--after X --since Y`, `--until X --before Y`, `--before X --until Y`, and repeated flags all resolve last-one-wins.
  2. 2. Verify date parsing error wording in `src/command/log.rs:1515-1520` and `crates/libra-core/src/internal/log/date_parser.rs` includes Git's `invalid date format` diagnostic and accepts ISO, RFC 2822, raw `<timestamp> <tz>`, and relative forms.
  3. 3. Add unit parse tests in `src/command/log.rs` and integration test `log_since_after_until_before_last_wins_and_line_log_tc1760` in `tests/command/log_test.rs` covering last-one-wins pairs, invalid dates, and `-L:func2:file.c --before=<ts> --no-patch --format=%h` (TC-1760), verified against host `git 2.56.0`.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Combining `--since` and `--after` (in either order) or `--until` and `--before` (in either order), or repeating any of them, succeeds with last-one-wins semantics instead of failing in clap with `cannot be used multiple times` (#965 Expected behavior #3 & AC #2).
  - [x] AC2: Invalid date strings on `--since`/`--after`/`--until`/`--before` fail with Git-style diagnostic (`invalid date format`), while ISO, RFC 2822, raw `<ts> <tz>`, `@<ts>`, and relative dates parse cleanly.
  - [x] AC3: `libra log --format=%h --no-patch -L:func2:file.c --before=<ts>` composes cleanly with `-L` (`t/t4211-line-log.sh#54` / TC-1760) on both SQLite & pure-Redb.
  - [x] AC4: Unit and integration tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_since_after_until_before_last_wins_and_line_log_tc1760)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_since_after_until_before_last_wins_and_line_log_tc1760)'`
  - `cargo nextest run --lib -E 'test(/^command::log::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-21] Issue #966: libra log: compose --word-diff/--color-words/--word-diff-regex with -L, --no-prefix, and root commits (TC-1765, TC-1776)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-26` and `LS-33` added `--word-diff`, `--word-diff-regex`, and `--color-words` to `log` and `show`, but `word_diff_patch` (`src/command/log.rs:4122-4123,6609-6642`) runs before `-L` filtering without restricting to `-L` paths/ranges, ignores `--no-prefix`/`--src-prefix`/`--dst-prefix`/`-U`/`-w`/`-b` and commit pathspecs, and returns empty string when `first_history_parent(commit)` is `None` (root commits), breaking TC-1765 (`t4211#61`) and Comment #1's TC-1776 (`t4211#74`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 & AC #3 (TC-1765 / `t4211#61`): composing `--word-diff`/`--color-words` with `-L`, `--no-prefix`, and root commits is uncovered (`word_diff_patch` at `src/command/log.rs:4122,6609` bypasses `-L` filtering, ignores `--no-prefix`, and returns empty on root commits).
  - Comment #1 (2026-11-02, TC-1776 / `t4211-line-log.sh#74`): `--word-diff-regex` composing with `-L` (`log -L:func2:file.c --word-diff --word-diff-regex='[a-zA-Z0-9_]+' --format=`) is uncovered because `word_diff_patch` bypasses `-L`.
- **目标文件与锚点**：
  - `src/command/log.rs:4119-4185,6608-6643`
  - `src/command/show.rs:1443-1472`
  - `src/command/diff/render.rs:61-186`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. Refactor `word_diff_patch` in `src/command/log.rs:6609-6642` (and `show_patch`'s word-diff branch in `src/command/show.rs:1443-1472`) so: (a) root commits (`first_history_parent` == `None`) diff against the empty tree OID instead of returning `Ok(String::new())`; (b) pathspecs (`commit_path_filters`, or `-L` range file(s) when `-L` is active) and diff-output flags (`--no-prefix`, `--src-prefix`, `--dst-prefix`, `-U`, `-w`, `-b`, `--full-index`) are forwarded into the diff invocation.
  2. 2. Implement `-L` range filtering for word-diff output (`filter_word_diff_to_ranges` or run word-diff rendering directly on the `-L`-sliced old/new line slices from the commit vs parent blob, which guarantees accurate line-range hunks with `{+...+}`, `[-...-]`, `--word-diff-regex`, `--word-diff=porcelain|color|plain|none`, and no line-level `^+`/`^-` lines!). Verify that `-L` + `--word-diff` preserves Git's hunk headers and matches `t4211#61` and `t4211#74`.
  3. 3. Add integration tests in `tests/command/log_test.rs` (`log_word_diff_with_line_log_no_prefix_and_root_tc1765_tc1776`) covering TC-1765 (`-L:func2:file.c --word-diff --format=`), Comment #1's TC-1776 (`-L:func2:file.c --word-diff --word-diff-regex='[a-zA-Z0-9_]+' --format=`, verifying `{+`/`+}` present and no `^+[^+]`/`^-[^-]` lines), `--no-prefix --word-diff`, `--color-words`, and root-commit word-diff, compared against host `git 2.56.0`.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log -L:func2:file.c --word-diff --format=` (TC-1765 / `t4211#61`) and `libra log -L:func2:file.c --word-diff --word-diff-regex='[a-zA-Z0-9_]+' --format=` (Comment #1 / TC-1776 / `t4211#74`) restrict word-diff output strictly to the `-L`-traced line range (including root commits), emit `{+`/`+}` and `[-`/`-]` markers, and emit zero line-level `^+[^+]` / `^-[^-]` lines.
  - [x] AC2: `log --word-diff`, `--color-words`, and `--word-diff-regex` compose with `--no-prefix`, `--src-prefix`, `--dst-prefix`, `-U`, `-w`, `-b`, pathspecs, `--stat`, and root commits (diffing against the empty tree).
  - [x] AC3: `libra show --word-diff` / `--color-words` / `--word-diff-regex` and `libra diff --word-diff` continue to work identically (including root commits and pathspecs in `show`).
  - [x] AC4: Integration tests pass on SQLite & pure-Redb; `log` & `show` docs, `COMPATIBILITY.md:228,231`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_word_diff_with_line_log_no_prefix_and_root_tc1765_tc1776)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_word_diff_with_line_log_no_prefix_and_root_tc1765_tc1776)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/) or test(/^command::show_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-22] Issue #967: libra log/show/diff: add --line-prefix, --binary, --inter-hunk-context, --output-indicator-*, --full-diff, and fix -L composition (TC-1766..1768, 1780, 1792, 3475)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-21`/`28`/`29`/`30` and `DIFF-09`/`43` covered `-w`/`-b`, `--no-prefix`/`--src-prefix`/`--dst-prefix`, `--full-index`, and `-U` on `log` (and `--inter-hunk-context`/`--no-prefix` on `diff`), but on `bf950be`: (1) `LogArgs` still rejects `--line-prefix=<p>`, `--binary`, and `--inter-hunk-context=<n>`; (2) `src/command/log.rs:4124-4184` routes diff-output options through `commit_diff_output(&commit, &flags)`, bypassing `-L` `filter_patch_to_ranges` and returning empty on root commits (breaking TC-1766 `-L --no-prefix`, TC-1767 `-L --full-index`, TC-1768 `-L -w`); (3) Comment #1 (TC-1780): `--output-indicator-{new,old,context}` are absent from both `LogArgs` and `DiffArgs`; (4) Comments #2 & #3 (TC-1792, TC-3475): `--full-diff` is absent from `ShowArgs` (and its commit-diff expansion behavior is unimplemented in `log` and `show`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1 & AC #1: `log` still rejects `--line-prefix=<p>`, `--binary`, and `--inter-hunk-context=<n>` (absent from `LogArgs`).
  - Body Expected behavior #2 & AC #2-#4 (TC-1766 `-L --no-prefix`, TC-1767 `-L --full-index`, TC-1768 `-L -w`): `src/command/log.rs:4124-4184` bypasses `-L` `filter_patch_to_ranges` and drops root commits when diff-output flags are active.
  - Comment #1 (2026-11-02, TC-1780 / `t4211-line-log.sh#78`): `--output-indicator-new=<char>`, `--output-indicator-old=<char>`, and `--output-indicator-context=<char>` are absent from both `log` and `diff`.
  - Comment #2 (2026-11-03, TC-1792) & Comment #3 (2026-11-03, TC-3475 / `t6012-rev-list-simplify.sh#28`): `--full-diff` is not accepted or implemented in `log` or `show` (`git log -p --pretty=%H --full-diff -- file` exits 129).
- **目标文件与锚点**：
  - `src/command/diff.rs:325-480`
  - `src/command/diff/render.rs:850-915,2068-2346`
  - `src/command/log.rs:360-405,4124-4188,6685-6703`
  - `src/command/show.rs:75-135,795-845`
  - `tests/command/log_test.rs`
  - `tests/command/diff_test.rs`
  - `tests/command/show_test.rs`
  - `COMPATIBILITY.md:228,231,260`
  - `docs/commands/log.md`
  - `docs/commands/show.md`
  - `docs/commands/diff.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/diff.en.md`
- **实施步骤**：
  1. 1. In `src/command/diff.rs` & `src/command/diff/render.rs`: add `--line-prefix=<PREFIX>` (if absent), `--output-indicator-new=<CHAR>`, `--output-indicator-old=<CHAR>`, and `--output-indicator-context=<CHAR>` to `DiffArgs` (validating single-char/byte indicator semantics matching Git `diff.c`), thread them into unified diff formatting (`format_unified_diff` / `colorize_diff_output` — keeping `---`/`+++` headers unchanged and prefixing every output line with `--line-prefix`), and verify `--binary` and `--inter-hunk-context` work cleanly via `run_diff_for_service`.
  2. 2. In `src/command/log.rs`: add `--line-prefix=<PREFIX>`, `--binary`, `--inter-hunk-context=<N>`, `--output-indicator-new=<CHAR>`, `--output-indicator-old=<CHAR>`, and `--output-indicator-context=<CHAR>` to `LogArgs` (note: `--full-diff` was added to `LogArgs` in `LSD-16`), and wire `--full-diff` so when pathspecs filter which commits are selected (`select_log_commits`), `commit_path_filters` for diff/stat/raw/name-only/name-status/summary rendering is cleared to `Vec::new()` (showing the full commit diff, matching `t6012#28` TC-3475!). Also add `--full-diff` to `ShowArgs` in `src/command/show.rs` with identical behavior.
  3. 3. Fix `src/command/log.rs:4124-4184` so the diff-output option path: (a) supports root commits (diffing against the empty tree) and passes `commit_path_filters` (or `-L` file path when `!args.line_range.is_empty()`); (b) ALWAYS applies `filter_patch_to_ranges(&patch, &commit_ranges)` when `!args.line_range.is_empty()` (preserving `--output-indicator-*` and `--line-prefix` by applying them after range slicing or making `filter_patch_to_ranges` operate on canonical `+`/`-`/` ` lines first and applying indicator/line-prefix transformation last!). Verify `-w` suppresses whitespace-only hunks inside `-L` (TC-1768), `--no-prefix` removes `a/`/`b/` (TC-1766), and `--full-index` expands 40/64-hex OIDs (TC-1767).
  4. 4. Add integration tests in `tests/command/log_test.rs`, `tests/command/diff_test.rs`, and `tests/command/show_test.rs` (`log_diff_output_options_indicators_full_diff_and_line_log_tc1766_tc3475`, `diff_output_indicators_and_line_prefix`, `show_full_diff_ignores_pathspec_for_patch`) verified against host `git 2.56.0`.
  5. 5. Sync `docs/commands/{log,show,diff}.md`, `docs/commands/zh-CN/{log,show,diff}.md`, `docs/development/commands/{log,show,diff}.md`, `COMPATIBILITY.md:228,231,260`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,show,diff}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log` accepts `--line-prefix=<p>`, `--binary`, and `--inter-hunk-context=<n>` (and `libra diff` accepts `--line-prefix=<p>` if missing), formatting patches identically to `git log` / `git diff`.
  - [x] AC2: Both `libra log` and `libra diff` accept `--output-indicator-new=<char>`, `--output-indicator-old=<char>`, and `--output-indicator-context=<char>` (Comment #1 / TC-1780 / `t4211#78`), replacing hunk body `+`/`-`/` ` prefixes with the specified single characters while keeping `---`/`+++` file headers intact.
  - [x] AC3: Both `libra log` and `libra show` accept `--full-diff` (Comments #2 & #3 / TC-1792, TC-3475 / `t6012-rev-list-simplify.sh#28`): when a pathspec limits which commits are selected, `--full-diff` renders the full commit diff (all changed files in the commit) instead of restricting the diff to the pathspec, while `log -L... --full-diff` retains `LSD-16`'s pre-path `fatal: -L does not yet support the requested diff format` (exit 128).
  - [x] AC4: `libra log -L` composes with `--no-prefix` (TC-1766), `--full-index` (TC-1767), `-w` (TC-1768), `--output-indicator-*` (TC-1780), `--line-prefix`, `-U`, `--src-prefix`/`--dst-prefix`, and root commits without bypassing `filter_patch_to_ranges` or dropping root commits.
  - [x] AC5: Tests pass on SQLite & pure-Redb; `log`, `show`, and `diff` docs, `COMPATIBILITY.md:228,231,260`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_diff_output_options_indicators_full_diff_and_line_log_tc1766_tc3475) or test(=command::diff_test::diff_output_indicators_and_line_prefix) or test(=command::show_test::show_full_diff_ignores_pathspec_for_patch)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_diff_output_options_indicators_full_diff_and_line_log_tc1766_tc1775) or test(=command::log_test::log_diff_output_options_indicators_full_diff_and_line_log_tc1766_tc3475) or test(=command::diff_test::diff_output_indicators_and_line_prefix) or test(=command::show_test::show_full_diff_ignores_pathspec_for_patch)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/) or test(/^command::diff_test::/) or test(/^command::show_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-23] Issue #968: libra log --find-object: support abbreviated OIDs/specs, verify object existence, and reject non-blob/tree types (TC-1772)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-18` implemented basic `--find-object` commit filtering (`src/command/log.rs:2749-2800`), but `resolve_find_objects` (`src/command/log.rs:2719-2732`) only accepts full 40/64-hex OIDs via `value.parse::<ObjectHash>()` (rejecting abbreviated OIDs and object specs like `HEAD:file`), contains a literal no-op stub (`let exists = util::storage_path(); let _ = exists;`) instead of checking repository object existence, and fails to reject non-blob/tree objects (commits/tags).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1: `resolve_find_objects` (`src/command/log.rs:2719-2732`) only accepts full 40/64-hex OIDs via `value.parse::<ObjectHash>()` and rejects abbreviated object names and object specs.
  - Body Expected behavior #1 & #3: `resolve_find_objects` has a no-op stub (`let exists = util::storage_path(); let _ = exists;`) instead of checking object existence (`fatal: unable to resolve '<arg>'`), and fails to reject non-blob/tree object types (commits/tags).
  - Body AC #2 & #4 (`t/t4211-line-log.sh#70,#73` / TC-1772): `-L --find-object` end-to-end verification with merge and rename history.
- **目标文件与锚点**：
  - `src/command/log.rs:2718-2810`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. Replace `resolve_find_objects` in `src/command/log.rs:2719-2732`: resolve each `--find-object` operand through `util::resolve_object_spec_bounded_typed` / `util::get_object_hash` (handling full OIDs, unique abbreviated OIDs, ambiguity errors, and rev:path / `^{tree}` object specs); verify object existence in `util::try_objects_storage()?.exist_checked(&resolved)` returning `CliError::fatal(format!("unable to resolve '{value}'")).with_exit_code(128).with_stable_code(StableErrorCode::CliInvalidTarget)` if absent; inspect `storage.get_object_type(&resolved)` and allow ONLY `ObjectType::Blob | ObjectType::Tree`, rejecting `ObjectType::Commit` / `ObjectType::Tag` with Git's `fatal: unable to resolve '<value>'` (or exact Git 2.56.0 diagnostic — verify against host `git 2.56.0`).
  2. 2. Verify `commit_touches_objects` (`src/command/log.rs:2750-2810`) works properly for merge commits and renames in combination with `-L` (`t/t4211-line-log.sh#70` and `#73`).
  3. 3. Add integration tests in `tests/command/log_test.rs` (`log_find_object_abbrev_existence_type_and_line_log_tc1772`) testing: (a) abbreviated blob/tree OID and `HEAD:file` spec; (b) nonexistent full OID and nonexistent spec failing with `unable to resolve`; (c) commit OID and tag OID rejected; (d) `-L 1,1:file --find-object=<oid>` on a history with merges and renames (`t4211#70,#73`), verified against host `git 2.56.0`.
  4. 4. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log --find-object=<spec>` resolves full OIDs, abbreviated OID prefixes (failing cleanly on ambiguity), and object specs (e.g. `HEAD:file`, `HEAD^{tree}`) via the repository object resolver.
  - [x] AC2: Nonexistent objects fail with Git's `fatal: unable to resolve '<arg>'` (exit 128, `LBR-CLI-003`), and objects that exist but are neither `blob` nor `tree` (i.e. `commit` or `tag`) fail with a clear diagnostic (non-zero exit), matching Git 2.56.0.
  - [x] AC3: `libra log --format=%s --no-patch -L 1,1:file --find-object=$(libra rev-parse HEAD:file)` composes cleanly with `-L`, merges, renames, and `-G`/`-S` (`t/t4211-line-log.sh#70,#73` / TC-1772).
  - [x] AC4: Tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_find_object_abbrev_existence_type_and_line_log_tc1772)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_find_object_abbrev_existence_type_and_line_log_tc1772)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-24] Issue #969: libra log -R: swap actual diff inputs (fixing modified/add/delete hunks) and compose with -L (TC-1781 / t4211#79)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-12` added `-R`/`--reverse-diff` to `LogArgs` (`src/command/log.rs:291-292`, rightly matching Git where `-R` swaps diff inputs without reversing commit order), but `reverse_patch` (`src/command/log.rs:6273-6329`) naively flips `+`/`-` prefixes line-by-line without reordering deletions before additions (emitting malformed `+old` before `-new` on any modified line, breaking TC-1781), fails to swap `/dev/null` and `new file mode` / `deleted file mode` headers on file add/delete, and has zero coverage for `-L` + `-R` composition (`t/t4211-line-log.sh#79` / TC-1781). Also `--no-reverse` is not present for `--reverse` cancellation (#969 Expected #3).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #1-#2 & AC #2-#3 (`t/t4211-line-log.sh#79` / TC-1781): `reverse_patch` (`src/command/log.rs:6273-6329`) swaps `+`/`-` line-by-line instead of swapping diff inputs, emitting malformed `+old` before `-new` on modified lines, failing to swap `/dev/null` and `new file mode`/`deleted file mode` headers, and lacking `-L` + `-R` composition and tests.
  - Body Expected behavior #3: verify Git 2.56.0 `--no-reverse` acceptance/rejection and document clearly.
- **目标文件与锚点**：
  - `src/command/log.rs:289-293,536-539,4124-4188,6269-6330,6704-6800`
  - `tests/command/log_test.rs`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `COMPATIBILITY.md:228`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
- **实施步骤**：
  1. 1. Replace post-hoc `reverse_patch` text flipping (`src/command/log.rs:4185-4187,6273-6329`) with genuine diff-input swapping: when `args.diff_reverse` is true, pass `-R` to the shared diff engine (`commit_diff_output`) AND swap `(old_blobs, new_blobs)` with reversed `b/` / `a/` prefixes in `generate_diff_with_options` (so modified hunks naturally emit `-<new>` before `+<old>`, additions become `deleted file mode` with `+++ /dev/null`, deletions become `new file mode` with `--- /dev/null`, and index hashes / headers are `diff --git b/<p> a/<p>`, `--- b/<p>`, `+++ a/<p>`).
  2. 2. Wire `-L` + `-R` cleanly: compute the commit's traced line range in normal forward coordinates, slice/filter the commit-vs-parent hunk for `-L`, and render the reversed diff for that traced range so `libra log -L:func2:file.c -R --format= -1` matches `git log -L:func2:file.c -R --format= -1` byte-for-byte (TC-1781).
  3. 3. In `src/command/log.rs:536-539`: add `#[clap(long = "no-reverse", overrides_with = "reverse")] pub no_reverse: bool` (and `overrides_with_all = ["reverse", "no_reverse"]` on `reverse`) if Git accepts `--no-reverse` (verify against host `git 2.56.0` — if Git rejects `--no-reverse`, document explicitly and do not add it).
  4. 4. Add integration tests in `tests/command/log_test.rs` (`log_diff_reverse_modified_add_delete_and_line_log_tc1781`) covering modified-line hunks (asserting `-` precedes `+`), file creation becoming deletion (`new file mode` -> `deleted file mode` + `/dev/null` swap), file deletion becoming creation, and `-L:func2:file.c -R --format= -1` (TC-1781 / `t4211#79`), verified byte-for-byte against host `git 2.56.0`.
  5. 5. Sync `docs/commands/log.md`, `docs/commands/zh-CN/log.md`, `docs/development/commands/log.md`, `COMPATIBILITY.md:228`, and `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra log -R -p` swaps the diff inputs (new -> old, matching `git log -R -p`, preserving commit order rather than aliasing `--reverse` — explicitly documented as reconciling #969's title against Git 2.56.0) so modified hunks ALWAYS emit `-new` before `+old` (never malformed `+old` before `-new`), and file creation/deletion headers properly swap `new file mode` <-> `deleted file mode` and `--- /dev/null` <-> `+++ /dev/null`.
  - [x] AC2: `libra log -L:func2:file.c -R --format= -1` (TC-1781 / `t/t4211-line-log.sh#79`) emits reversed diff headers (`diff --git b/file.c a/file.c`, `--- b/file.c`, `+++ a/file.c`) and properly ordered reversed hunks matching host `git 2.56.0` byte-for-byte.
  - [x] AC3: `libra log --reverse` and `--no-reverse` (if added with last-one-wins on `--reverse`) keep commit-order reversal distinct from `-R` diff-input reversal, matching Git 2.56.0.
  - [x] AC4: Tests pass on SQLite & pure-Redb; `log` docs, `COMPATIBILITY.md:228`, and website `log.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_diff_reverse_modified_add_delete_and_line_log_tc1781)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_diff_reverse_modified_add_delete_and_line_log_tc1781)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-25] Issue #970: libra log/diff/show: add --no-color-moved-ws and wire zebra/blocks/dimmed-zebra block rendering (TC-1782 / DEFER-DIFF-14)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-22`/`LS-31`/`LS-35` and `DIFF-39`/`DIFF-40` added `--color-moved`, `--no-color-moved`, and `--color-moved-ws`, and `src/command/diff/render.rs:1873-1928` implemented `ColorMovedMode::Zebra` for `diff`. Still missing on `bf950be`: (1) `--no-color-moved-ws` is completely absent from `LogArgs`, `DiffArgs`, and `ShowArgs` (no last-one-wins cancellation); (2) `src/command/log.rs:4189-4199` (and `src/command/show.rs:1475-1490`) still call `maybe_colorize_diff` -> `colorize_diff` (plain per-line matching, ignoring `--color-moved=zebra|blocks|dimmed-zebra` block logic); (3) `src/command/diff.rs:6600-6624` aliases `blocks` and `dimmed-zebra` to `Zebra` (`DEFER-DIFF-14`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3: `--no-color-moved-ws` last-one-wins cancellation is absent from `LogArgs`, `DiffArgs`, and `ShowArgs`.
  - Body Expected behavior #1 & AC #3 (TC-1782 / `t4211#81`): `src/command/log.rs:4189-4199` calls plain per-line `maybe_colorize_diff` -> `colorize_diff` instead of mode-aware `zebra`/`blocks`/`dimmed-zebra` block-significance rendering.
  - Historical deferred deviation: `DEFER-DIFF-14` (`blocks`, `dimmed-zebra`, and `default` modes aliased to `Zebra` in `src/command/diff.rs:6619-6621`).
- **目标文件与锚点**：
  - `src/command/diff.rs:525-540,6598-6625`
  - `src/command/diff/render.rs:903-915,1873-1930,2068-2346`
  - `src/command/log.rs:345-362,4188-4200,6644-6662`
  - `src/command/show.rs:85-101,1475-1491`
  - `tests/command/log_test.rs`
  - `tests/command/diff_test.rs`
  - `COMPATIBILITY.md:228,231,260`
  - `docs/commands/log.md`
  - `docs/commands/diff.md`
  - `docs/commands/show.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/diff.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
- **实施步骤**：
  1. 1. Add `#[clap(long = "no-color-moved-ws", overrides_with = "color_moved_ws")] pub no_color_moved_ws: bool` (and `overrides_with = "no_color_moved_ws"` on `color_moved_ws`) to `DiffArgs` (`src/command/diff.rs:531-539`), `LogArgs` (`src/command/log.rs:355-361`), and `ShowArgs` (`src/command/show.rs:95-101`), verifying last-one-wins behavior when `--color-moved-ws=... --no-color-moved-ws` and `--no-color-moved-ws --color-moved-ws=...` are supplied (including `--color-moved-ws=no`).
  2. 2. Close `DEFER-DIFF-14` in `src/command/diff.rs:6600-6624` and `src/command/diff/render.rs:1873-2346`: expand `ColorMovedMode` to `No | Plain | Blocks | Zebra | DimmedZebra` (`default` -> `Zebra`); implement `Blocks` (20-alnum block significance using `oldMoved`/`newMoved` without alternating zebra colors) and `DimmedZebra` (zebra block boundaries + dimmed ANSI styling on interior lines matching Git's `oldMovedDimmed`/`newMovedDimmed`/`oldMovedAlternativeDimmed`/`newMovedAlternativeDimmed`). Expose a mode-aware `pub(crate) fn maybe_colorize_diff_with_mode(diff_text: &str, should_colorize: bool, mode: ColorMovedMode, moved_ws: ColorMovedWs) -> String` backed by `compute_move_tags`.
  3. 3. Update `src/command/log.rs:4188-4199` and `src/command/show.rs:1475-1490` to resolve `ColorMovedMode` (using a shared `parse_color_moved_mode` helper) and call `maybe_colorize_diff_with_mode` instead of plain `maybe_colorize_diff` (so `log -p`, `log -L`, `log --cc`, and `show` all honor `plain`/`blocks`/`zebra`/`dimmed-zebra`/`default` and `--color-moved-ws` / `--no-color-moved-ws`).
  4. 4. Add unit tests in `src/command/diff/render.rs` for `Blocks` and `DimmedZebra`, plus integration tests in `tests/command/log_test.rs` (`log_color_moved_zebra_blocks_dimmed_and_no_ws_tc1782`) and `tests/command/diff_test.rs` (`diff_no_color_moved_ws_and_blocks_dimmed_zebra`) reproducing `t/t4211-line-log.sh#81` (`-L:bigfunc:big.c --color-moved=zebra --color-moved-ws=ignore-all-space --color=always --format= -1` asserting `BOLD;MAGENTA` and `BOLD;CYAN`), verified against host `git 2.56.0`.
  5. 5. Sync `docs/commands/{log,diff,show}.md`, `docs/commands/zh-CN/{log,diff,show}.md`, `docs/development/commands/{log,diff,show}.md`, `COMPATIBILITY.md:228,231,260`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,diff,show}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `--no-color-moved-ws` is accepted by `LogArgs`, `DiffArgs`, and `ShowArgs`, cancelling earlier `--color-moved-ws` flags with last-one-wins semantics (and later `--color-moved-ws` re-enabling them, #970 Expected behavior #3).
  - [x] AC2: `ColorMovedMode` (`src/command/diff.rs:6600-6624` and `src/command/diff/render.rs:1873-1928`) implements distinct `Plain`, `Blocks`, `Zebra` (`default`), and `DimmedZebra` (`dimmed-zebra` / `dimmed_zebra`) semantics per Git `diff.c` (closing `DEFER-DIFF-14`: 20-alnum block significance for `blocks`/`zebra`/`dimmed-zebra`, single moved color for `blocks`, alternating `oldMoved`/`oldMovedAlternative` & `newMoved`/`newMovedAlternative` for `zebra`, and dimmed interior lines for `dimmed-zebra`).
  - [x] AC3: `src/command/log.rs:4189-4199` (and `src/command/show.rs:1475-1490`) route moved-line coloring through the shared mode-aware `compute_move_tags` renderer instead of plain per-line `maybe_colorize_diff` -> `colorize_diff`.
  - [x] AC4: `libra log -L:bigfunc:big.c --color-moved=zebra --color-moved-ws=ignore-all-space --color=always --format= -1` (TC-1782 / `t/t4211-line-log.sh#81`) emits `BOLD;MAGENTA` for old moved lines and `BOLD;CYAN` for new moved lines matching host `git 2.56.0` on SQLite & pure-Redb; `log`, `diff`, `show` docs, `COMPATIBILITY.md:228,231,260`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_color_moved_zebra_blocks_dimmed_and_no_ws_tc1782) or test(=command::diff_test::diff_no_color_moved_ws_and_blocks_dimmed_zebra)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_color_moved_zebra_blocks_dimmed_and_no_ws_tc1782) or test(=command::diff_test::diff_no_color_moved_ws_and_blocks_dimmed_zebra)'`
  - `cargo nextest run --lib -E 'test(/^command::diff::render::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-26] Issue #973: libra log/show/diff: fix --diff-filter per-file filtering, -L filtering, root commits in show, hyphen values, and Git diagnostics (TC-1789, TC-1790)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `LSD-16`
- **基线现状（`bf950be`）**：`LS-27`/`LS-34` added `--diff-filter` to `LogArgs` and `ShowArgs`, but on `bf950be`: (1) `src/command/log.rs:3648-3656` runs `commit_passes_diff_filter` over the full commit diff instead of the `-L` line-log diff (breaking TC-1789/1790 `t4211#90/#91`); (2) `src/command/log.rs` never filters per-file rendered output (`--name-status`, `--name-only`, `-p`, `--stat`, `--raw`, `--numstat`, `--summary`) to files matching `diff_filter`; (3) `src/command/show.rs:742-750` skips `diff_filter` when `commit_diff_output_for_show` returns `Ok(None)` on root commits, so `show --diff-filter=M <root>` still prints the root commit (violating AC #4); (4) `LogArgs::diff_filter` (`log.rs:392`) and `ShowArgs::diff_filter` (`show.rs:77`) lack `allow_hyphen_values = true`, and `DiffError::InvalidDiffFilter` (`src/command/diff.rs:865,5079-5108`) emits a generic message instead of `unknown change class '<c>' in --diff-filter=<value>`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior #3 & AC #5 (`t/t4211-line-log.sh#90,#91`, TC-1789/1790): `-L` + `--diff-filter` filters against the full commit diff at `src/command/log.rs:3651` instead of the `-L` line-log diff.
  - Body Expected behavior #1 & LS-27 AC2: per-file filtering in `log --diff-filter` rendered output (`--name-status`, `--name-only`, `-p`, `--stat`, `--raw`, `--numstat`) is unimplemented (`tests/command/log_test.rs:9958` omitted deleting `b.txt`).
  - Body AC #4: `libra show --diff-filter=M <root-commit>` is bypassed in `src/command/show.rs:742-750` when `commit_diff_output_for_show` returns `Ok(None)` for parentless root commits.
  - Body Expected behavior #1-#2 & AC #3: separate-token `--diff-filter --format=%s` lacks `allow_hyphen_values = true`, and `parse_diff_filter` (`src/command/diff.rs:5079-5108`) omits Git's `unknown change class '<c>' in --diff-filter=<value>` diagnostic.
- **目标文件与锚点**：
  - `src/command/diff.rs:864-867,971-974,5079-5142`
  - `src/command/log.rs:390-394,3648-3657,4074-4226,6664-6684`
  - `src/command/show.rs:76-79,737-752,1410-1436`
  - `tests/command/log_test.rs:9945-9995`
  - `tests/command/show_test.rs`
  - `COMPATIBILITY.md:228,231,260`
  - `docs/commands/log.md`
  - `docs/commands/show.md`
  - `docs/commands/diff.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/diff.en.md`
- **实施步骤**：
  1. 1. In `src/command/diff.rs:864-866,5079-5114`: update `DiffError::InvalidDiffFilter` (or add `UnknownChangeClass { ch: char, raw: String }`) so unknown characters report `unknown change class '{ch}' in --diff-filter={raw}` (updating any existing unit test assertion on the old error string in `src/command/diff.rs` while keeping `LBR-CLI-002` / exit 129); set `allow_hyphen_values = true` on `--diff-filter` in `DiffArgs`, `LogArgs` (`src/command/log.rs:392`), and `ShowArgs` (`src/command/show.rs:77`).
  2. 2. In `src/command/show.rs:742-750,1410-1435`: handle parentless root commits in `show_commit` when `diff_filter` is `Some(filter)` — a root commit's diff has only `A` entries (against the empty tree), so if `!filter.allows('A')` (or if the root tree is empty), return `Ok(String::new())` immediately with exit 0; also ensure `show` passes `--diff-filter` to every diff/stat/name-status/name-only/summary renderer.
  3. 3. In `src/command/log.rs:3648-3656,4074-4226,6670-6683`: (a) when `!args.line_range.is_empty()` and `diff_filter` is set, evaluate `diff_filter` strictly on the `-L`-traced file(s) (e.g., whether the traced file was Added `A`, Modified `M`, Renamed `R`, etc., in that commit — matching Git `t4211#90/#91`); (b) thread `diff_filter` through ALL per-commit file renderers (`--name-only`, `--name-status`, `--raw`, `--numstat`, `--summary`, `--stat`, `--shortstat`, and `-p` via `CommitDiffOptions::diff_filter` / `DiffArgs --diff-filter=...`) so non-matching files inside a matching commit are excluded from output!
  4. 4. Add/strengthen integration tests in `tests/command/log_test.rs` (`log_diff_filter_per_file_line_log_and_diagnostics_tc1789_tc1790`, fixing the missing `b.txt` deletion in `log_test.rs:9958`) and `tests/command/show_test.rs` (`show_diff_filter_root_commit_and_hyphen_value`) covering `t4211#90/#91`, per-file filtering across `--name-status`/`-p`/`--stat`/`--raw`, `show --diff-filter=M <root>`, `--diff-filter=bogus`, and `--diff-filter --format=%s`, verified against host `git 2.56.0`.
  5. 5. Sync `docs/commands/{log,show,diff}.md`, `docs/commands/zh-CN/{log,show,diff}.md`, `docs/development/commands/{log,show,diff}.md`, `COMPATIBILITY.md:228,231,260`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,show,diff}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `parse_diff_filter` (`src/command/diff.rs:5079-5114`) reports Git's exact diagnostic `unknown change class '<c>' in --diff-filter=<value>` (exit 129, `LBR-CLI-002`) for any unknown class letter (e.g., `--diff-filter=bogus` -> `unknown change class 'o' in --diff-filter=bogus`), and `LogArgs::diff_filter` + `ShowArgs::diff_filter` + `DiffArgs::diff_filter` set `allow_hyphen_values = true` so separate-token `--diff-filter --format=%s` consumes `--format=%s` and reports `unknown change class '-' in --diff-filter=--format=%s`.
  - [x] AC2: `libra log --diff-filter=<classes>` filters BOTH which commits are shown AND the per-file rendered output of `--name-status`, `--name-only`, `-p`, `--stat`, `--shortstat`, `--raw`, `--numstat`, and `--summary` (e.g., on a commit that modifies `a.txt` and deletes `b.txt`, `--diff-filter=M --name-status` lists ONLY `M\ta.txt`, omitting `D\tb.txt`).
  - [x] AC3: `libra log -L... --diff-filter=<classes>` applies `--diff-filter` to the `-L`-traced line-log diff (not the full commit diff), so `t/t4211-line-log.sh#90` (`-L with --diff-filter=M excludes root commit`, TC-1789) and `#91` (TC-1790) match Git 2.56.0 byte-for-byte.
  - [x] AC4: `libra show --diff-filter=M <root-commit>` checks root-commit additions (`A`) against the filter (instead of skipping when `commit_diff_output_for_show` returns `Ok(None)`) and exits 0 with empty output when no `M` file exists (#973 AC #4).
  - [x] AC5: `libra diff --diff-filter=M` stays intact; all tests pass on SQLite & pure-Redb; `log`, `show`, and `diff` docs, `COMPATIBILITY.md:228,231,260`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_diff_filter_per_file_line_log_and_diagnostics_tc1789_tc1790) or test(=command::show_test::show_diff_filter_root_commit_and_hyphen_value)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_diff_filter_per_file_line_log_and_diagnostics_tc1789_tc1790) or test(=command::show_test::show_diff_filter_root_commit_and_hyphen_value)'`
  - `cargo nextest run --lib -E 'test(/^command::diff::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [LSD-27] Issue #1040: libra log/rebase/branch: align GIT_REFLOG_ACTION, rebase reflog text & --apply, and close TC-3456 / I1040-08 (TC-2368, 2395, 2409, 3456)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `GIT_REFLOG_ACTION` honored across SQLite & Redb reflog writers, Git-exact rebase `%gs`, `rebase --apply` compatibility mode, `TC-3456` verified under Option B `ADR-I1040-03`; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`I1040-01/02/04/05/07` implemented `log -g/--walk-reflogs` and `log --graph --all` topological ordering, and `I1040-03/09` added `branch --git-compat -m main <new>`. Still missing on `bf950be` preventing closure of Issue #1040: (1) `DEFER-I1040-REFLOG-TEXT`: `crates/libra-core/src/internal/reflog.rs:110,278` formats rebase reflog entries as `action="rebase"`, `message="(start) ..."` -> `%gs` prints `rebase: (start) ...` instead of Git's `rebase (start): ...`; `GIT_REFLOG_ACTION` is never read; and `src/command/rebase.rs:907-915` still rejects `rebase --apply` as unsupported (blocking half of the 12 sub-tests in TC-2368, TC-2395, TC-2409); (2) `DEFER-I1040-TC3456` & `I1040-08`: unflagged `libra branch -m main A` is still rejected as locked (`src/command/branch.rs:4028` / `crates/libra-core/src/internal/branch.rs:60`), and testcase card `I1040-08` remains pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body TC-2368, TC-2395, TC-2409 (`t3406-rebase-message.sh` #12, #14, #15): `DEFER-I1040-REFLOG-TEXT` left unmodified `rebase --apply` rejected as unsupported (`src/command/rebase.rs:907-915`), `GIT_REFLOG_ACTION` unimplemented, and rebase reflog `%gs` formatted as `rebase: (start) ...` instead of Git's `rebase (start): ...`.
  - Body TC-3456 (`t6016-rev-list-graph-simplify-history.sh` #2): `DEFER-I1040-TC3456` left unflagged `branch -m main A` locked/rejected without `--git-compat`, and testcase card `I1040-08` remains pending.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/reflog.rs:85-155,245-305`
  - `crates/libra-core/src/storage/`
  - `src/command/rebase.rs:380-390,905-920`
  - `src/command/branch.rs:3985-4035`
  - `crates/libra-core/src/internal/branch.rs:58-88`
  - `tests/command/log_test.rs`
  - `tests/command/rebase_test.rs`
  - `tests/command/branch_test.rs:6733-7175`
  - `docs/development/plan/issues/1040.md`
  - `COMPATIBILITY.md:228,238,243`
  - `docs/commands/log.md`
  - `docs/commands/rebase.md`
  - `docs/commands/branch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/rebase.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/branch.en.md`
- **实施步骤**：
  1. 1. In `crates/libra-core/src/internal/reflog.rs:85-155,245-305` (and Redb reflog writer in `crates/libra-core/src/storage/`): honor `GIT_REFLOG_ACTION` when non-empty (overriding the default action prefix for rebase and other reflog-writing commands), and format `ReflogAction::Rebase { state, details }` so `action` is `<effective_action> (<state>)` and `message` is `<details>` (so `log -g --format=%gs` renders `<action> (start): checkout <onto>`, `<action> (pick): <subj>`, `<action> (continue): <subj>`, `<action> (skip): <subj>`, `<action> (abort): returning to <branch>`, `<action> (finish): returning to refs/heads/<branch>`, matching Git 2.56.0 `t3406-rebase-message.sh` #12/#14/#15). Update `src/command/rebase.rs` reflog call sites to emit the exact Git state/details strings for start/pick/continue/skip/abort/finish.
  2. 2. In `src/command/rebase.rs:380-390,907-916`: implement `rebase --apply` compatibility path (applying patch-based commit replay via existing `am`/patch application pipeline or equivalent apply replay with Git's `rebase` / `GIT_REFLOG_ACTION` reflog states for `--continue`, `--skip`, and `--abort`, preserving `rebase --merge` behavior) instead of rejecting `--apply` as unsupported, closing `DEFER-I1040-REFLOG-TEXT` so all 12 `t3406` sub-tests in TC-2368/2395/2409 pass unmodified.
  3. 3. Close `DEFER-I1040-TC3456` & `I1040-08`: confirm with maintainer policy (ref `#675`/`#1013` and `issues/1040.md` Option B) whether unflagged `branch -m main <new>` should be unlocked (keeping AI-reserved branches `libra/intent`, `libra/traces`, `libra/agent-traces` locked in `is_locked_branch` while allowing Git-compatible `branch -m main <new>`, OR completing `I1040-08` adapter verification on `branch --git-compat -m main A`), and verify `libra log --graph --format=%s --all` reproduces `t6016:53-72` line-for-line.
  4. 4. Add integration tests in `tests/command/log_test.rs` (`log_walk_reflogs_rebase_messages_and_git_reflog_action_tc2368_tc2409`) and `tests/command/rebase_test.rs` (`rebase_apply_continue_skip_abort_reflog`) covering both `--merge` and `--apply` × default and `GIT_REFLOG_ACTION=my-reflog-action`, verified against host `git 2.56.0`, plus `t6016` `--graph --all` verification.
  5. 5. Update `docs/development/plan/issues/1040.md` (`I1040-08` & closing `DEFER-I1040-REFLOG-TEXT` / `DEFER-I1040-TC3456`), `docs/commands/{log,rebase,branch}.md`, `docs/commands/zh-CN/{log,rebase,branch}.md`, `docs/development/commands/{log,rebase,branch}.md`, `COMPATIBILITY.md:228,238,243`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{log,rebase,branch}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `GIT_REFLOG_ACTION` environment override is honored by reflog writers (`crates/libra-core/src/internal/reflog.rs` across both SQLite & pure-Redb), and rebase reflog entries match Git's exact `%gs` format (`<action> (start): checkout <onto>`, `<action> (pick): <subject>`, `<action> (continue): <subject>`, `<action> (skip): <subject>`, `<action> (abort): returning to <branch>`, `<action> (finish): returning to refs/heads/<branch>`, where `<action>` defaults to `rebase` or `GIT_REFLOG_ACTION`), so `libra log -g --format=%gs -5` matches `t3406-rebase-message.sh#12,#14,#15` (TC-2368, TC-2395, TC-2409).
  - [x] AC2: `libra rebase --apply` is implemented (or replays commits with Git's apply-mode reflog/message semantics rather than failing as unsupported at `src/command/rebase.rs:907-915`), so all 12 sub-tests across TC-2368 (`--merge` & `--apply` × default & `GIT_REFLOG_ACTION`), TC-2395, and TC-2409 pass without SKIP/FAIL.
  - [x] AC3: TC-3456 (`t6016-rev-list-graph-simplify-history.sh#2`) and `I1040-08` are resolved: either resolve unflagged `branch -m main <new>` policy (`DEFER-I1040-TC3456` / `#675`/`#1013` — allow renaming `main` when explicitly requested via `branch -m main <new>` while keeping AI reserved branches `libra/intent`/`libra/traces` locked, OR document/execute `I1040-08` explicit disposition with user sign-off so TC-3456 passes cleanly) and verify `libra log --graph --format=%s --all` matches `t6016:53-72` line-for-line.
  - [x] AC4: Regression tests cover `log -g --format=%gs` across rebase `--continue`/`--skip`/`--abort` (both `--merge` and `--apply`, with & without `GIT_REFLOG_ACTION`) and `t6016` `--graph --all` on SQLite & pure-Redb; `issues/1040.md`, `log`/`rebase`/`branch` docs, `COMPATIBILITY.md:228,238,243`, and website pages are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(=command::log_test::log_walk_reflogs_rebase_messages_and_git_reflog_action_tc2368_tc2409) or test(=command::rebase_test::rebase_apply_continue_skip_abort_reflog)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::log_test::log_walk_reflogs_rebase_messages_and_git_reflog_action_tc2368_tc2409) or test(=command::rebase_test::rebase_apply_continue_skip_abort_reflog)'`
  - `cargo nextest run --test command_test -E 'test(/^command::log_test::log_issue1040_/) or test(/^command::branch_test::branch_issue1040_/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`
