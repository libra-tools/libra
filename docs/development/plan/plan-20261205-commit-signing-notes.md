# Commit, Hooks, GPG/SSH Signing, Notes & Replace — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（14 个）：`#673`、`#757`、`#758`、`#762`、`#765`、`#767`、`#769`、`#773`、`#778`、`#783`、`#789`、`#793`、`#982`、`#988`。
> **当前状态（2026-12-08 Wave AH）**：**14/14 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

All 14 open issues in the Commit, Hooks, GPG/SSH Signing, Notes & Replace domain (`CSN-01`..`CSN-14`) were audited against `/mnt/data/libra` (`main@bf950be`). Every one of the 14 issues has real, concrete code gaps remaining (zero pure `verify_and_test` cards): prior Wave W/X/Y/Z work landed core commit partial-commit, signing, basic scissors, hooks under `.libra/hooks`, naive date parsing, basic `replace`, and `core.notesRef`, leaving well-defined residual gaps across four clusters: (1) Signing & Verification (`CSN-10` #783 `show/log --show-signature` + `verify-commit`; `CSN-03` #758 `cat-file`/`--no-replace-objects`/`update-ref refs/replace/*`; `CSN-04` #762 `i18n.commitEncoding`/`i18n.logOutputEncoding` + `rebase` i18n); (2) Hooks & Merge/Commit Message Semantics (`CSN-06` #767 `.git/hooks`/`core.hooksPath` + `prepare-commit-msg` before merge editor + `--no-verify`; `CSN-09` #778 `.git/hooks/commit-msg`; `CSN-05` #765 `template_untouched` + `Signed-off-by`; `CSN-12` #793 `commit -t` + `prepare-commit-msg`; `CSN-13` #982 column-0 scissors + explicit `-F` truncation + `MERGE_MSG`/`SQUASH_MSG` cut-line block); (3) Commit UX & Date/Fixup Parity (`CSN-07` #769 `@<unix> <+HHMM>` + `DEFER-CS-06` approxidate; `CSN-08` #773 `commit --dry-run -p`; `CSN-11` #789 empty-body `amend!` rejection + `--allow-empty-message`); and (4) Cross-command & Notes Parity (`CSN-01` #673 `blame --no-show-email`/`blame.showEmail` + `t5003` V3; `CSN-02` #757 `bisect visualize -p -- <path>`; `CSN-14` #988 `for-each-ref` notes visibility, `--ref` expansion/tree-ish/reflog resolution, and binary `-C` notes). All 14 cards enforce SQLite + pure-Redb dual-backend parity, `COMPATIBILITY.md` + `libra-backend` docs sync, and `plan-20260923-coverage.tsv` reconciliation where CLI flags/commands change.

- **建议波次顺序**：Execute in 4 waves to maximize parallelism while avoiding write-set collisions on `src/command/commit.rs`, `src/command/merge.rs`, `src/cli.rs`, and `COMPATIBILITY.md`: Wave 1 (parallel, disjoint write sets): `CSN-01` (#673, `blame.rs`), `CSN-02` (#757, `bisect.rs`), `CSN-14` (#988, `notes.rs` + `for_each_ref.rs`), and `CSN-10` (#783, `show.rs`/`log.rs`/`verify_commit.rs` + signing output in `commit.rs`). Wave 2 (foundations & first serialized `commit.rs`/`merge.rs` slot): `CSN-06` (#767, `repo_hooks.rs` + `commit.rs` `--no-verify` + `merge.rs` hook order) in parallel with `CSN-03` (#758, depends on `CSN-10`, `replace.rs`/`cat_file.rs`/`update_ref.rs`), then serialize `CSN-05` (#765, `commit.rs` `template_untouched`) and `CSN-07` (#769, `approxidate.rs` + `commit.rs` `parse_signature_date`). Wave 3 (parallel consumers of `CSN-06`/`CSN-05`/`CSN-10`, serializing `commit.rs` edits): `CSN-09` (#778, depends on `CSN-06`), `CSN-12` (#793, depends on `CSN-05` & `CSN-06`), `CSN-13` (#982, depends on `CSN-06`, `merge.rs`/`merge/output.rs` + `commit.rs` scissors), followed by `CSN-04` (#762, depends on `CSN-10`, `i18n.commitEncoding`/`rebase.rs`), `CSN-08` (#773, `commit.rs` `--dry-run -p`), and `CSN-11` (#789, `commit.rs` `amend!` empty-body). Wave 4 (Coordinator Closeout): single-pass reconciliation of shared `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv`, `../libra-backend` docs, `cargo +nightly fmt --all --check`, `cargo clippy --workspace --all-targets --all-features -- -D warnings`, and dual-backend full `cargo nextest run` (SQLite + pure-Redb `--no-default-features --features storage-redb`).

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `CSN-01` | `#673` | `P1` | `implementation` | - | `done / locally-accepted` | Complete #673: add `blame --no-show-email` / `blame.showEmail` and verify `t5003` archive sequence |
| `CSN-02` | `#757` | `P1` | `implementation` | - | `done / locally-accepted` | Complete #757 (`DEFER-CS-02`): support `libra bisect visualize -p -- <path>` with dash/space pathspecs |
| `CSN-03` | `#758` | `P0` | `implementation` | CSN-10 | `done / locally-accepted` | Complete #758 (`DEFER-PM-07`): `cat-file` replace resolution, `--no-replace-objects`/`GIT_NO_REPLACE_OBJECTS`, and `update-ref refs/replace/*` |
| `CSN-04` | `#762` | `P1` | `implementation` | CSN-10 | `done / locally-accepted` | Complete #762: implement `i18n.commitEncoding` / `i18n.logOutputEncoding` (`rebase` i18n) and verify signed non-UTF-8 `verify-commit` |
| `CSN-05` | `#765` | `P1` | `implementation` | - | `done / locally-accepted` | Complete #765: align `template_untouched` with Git's `rest_is_empty` to reject template + `Signed-off-by` only (`TC-0993`) |
| `CSN-06` | `#767` | `P0` | `implementation` | - | `done / locally-accepted` | Complete #767 (`DEFER-CS-01` & `DEFER-CS-09`): `.git/hooks` / `core.hooksPath`, `prepare-commit-msg` before merge editor, and `--no-verify` alignment |
| `CSN-07` | `#769` | `P1` | `implementation` | - | `done / locally-accepted` | Complete #769 (`DEFER-CS-06`): accept `@<unix> <+HHMM>` raw dates (`TC-2288`) and remaining Git approxidate forms in `commit --date` |
| `CSN-08` | `#773` | `P1` | `implementation` | - | `done / locally-accepted` | Complete #773 (`REL-CS-02`): support `libra commit --dry-run -p` / interactive preview modes (`TC-0917`) |
| `CSN-09` | `#778` | `P1` | `implementation` | CSN-06 | `done / locally-accepted` | Complete #778 (`DEFER-CS-01`): `.git/hooks/commit-msg` & `core.hooksPath` execution, rewrite honoring, and `--no-verify` bypass |
| `CSN-10` | `#783` | `P0` | `implementation` | - | `done / locally-accepted` | Complete #783 (`DEFER-CS-03` / `DEFER-LS-01`): implement `show`/`log --show-signature` and `libra verify-commit` invoking `gpg.program` |
| `CSN-11` | `#789` | `P1` | `implementation` | - | `done / locally-accepted` | Complete #789: reject empty-body `amend!` fixup commits unless `--allow-empty-message` (`TC-0966` & `TC-0967`) |
| `CSN-12` | `#793` | `P1` | `implementation` | CSN-05, CSN-06 | `done / locally-accepted` | Complete #793: `commit -t` with `prepare-commit-msg` hook & unchanged editor under default cleanup (`TC-1001`) |
| `CSN-13` | `#982` | `P1` | `implementation` | CSN-06 | `done / locally-accepted` | Complete #982: column-0 scissors, explicit `-F` truncation, `MERGE_MSG`/`SQUASH_MSG` cut-line block, and `core.commentChar` in `merge.rs` |
| `CSN-14` | `#988` | `P0` | `implementation` | - | `done / locally-accepted` | Complete #988 (`DEFER-PM-08`): `for-each-ref` notes visibility, `--ref` expansion & tree-ish/reflog resolution, and binary `-C` notes |

## 任务卡明细

### [CSN-01] Issue #673: Complete #673: add `blame --no-show-email` / `blame.showEmail` and verify `t5003` archive sequence

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `issues/673.md#I673-01` (Wave G4) landed timezone-less `YYYY-MM-DD HH:MM[:SS]` parsing in `src/command/commit.rs:1464-1535` (`parse_signature_date` / `resolve_local_datetime`), and `AR-01..AR-19` (Wave W4) completed the `archive` gaps. Still missing on `bf950be`: (1) `src/command/blame.rs:102-104` has `-e`/`--show-email` (`pub show_email: bool`) but no `--no-show-email` toggle and `execute_safe` (`:736-746`) never reads `blame.showEmail` config; (2) `issues/673.md` V3 (`tc0123-0143-archive.sh 0123 0125 0126 0140`) remains unchecked and has no in-repo end-to-end regression test covering the full `GIT_COMMITTER_DATE` + `archive` sequence alongside `t8002` #122-#124.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC4 & Comments #1-#3 (`TC-0123/0125/0126/0140`, `t/t5003-archive-zip.sh` #21/#44/#54/#22): `issues/673.md` V3 (`tc0123-0143-archive.sh 0123 0125 0126 0140`) rerun remains unchecked and needs automated dual-backend regression verification.
  - Comment #4 (`TC-3038/3039/3040`, `t8002-blame.sh` #122/#123/#124, deferred in `issues/673.md` as `DEFER-I673-02..04` to `issues/548.md`): `src/command/blame.rs` still lacks `--no-show-email` and `blame.showEmail` config support required after the `--date="2010-01-01 01:00:00"` setup commit.
- **目标文件与锚点**：
  - `src/command/blame.rs:102-123,550-557,735-752,8055-8096`
  - `tests/command/blame_test.rs`
  - `tests/command/archive_test.rs`
  - `docs/development/plan/issues/673.md:247-252,560-568`
  - `docs/development/plan/plan-20260923-coverage.tsv`
  - `docs/commands/blame.md`
  - `docs/commands/zh-CN/blame.md`
  - `docs/development/commands/blame.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/blame.en.md`
- **实施步骤**：
  1. In `src/command/blame.rs:102-105`, add `#[clap(long = "no-show-email", overrides_with = "show_email")] pub no_show_email: bool` and add `overrides_with = "no_show_email"` to `show_email` (mirroring `--minimal`/`--no-minimal` at `:117-122`), updating `base_reverse_args` and any struct literals in `src/command/blame.rs:8061`.
  2. In `src/command/blame.rs:550-557,670-746`, resolve effective `show_email` using cascaded config (`read_cascaded_config_value_strict` or `ConfigKv::get` with `-c` override support for `blame.showEmail` — failing closed on invalid bool values) with precedence: explicit `--show-email`/`-e` -> `true`, explicit `--no-show-email` -> `false`, else `blame.showEmail` config -> default `false`. Ensure both SQLite and Redb config stores are covered.
  3. Add focused integration tests in `tests/command/blame_test.rs` covering `t8002-blame.sh` #120/#122/#123/#124 (`commit --date="2010-01-01 01:00:00"`, `-e`/`--show-email`/`--no-show-email`, `blame.showEmail=true/false`, `-c blame.showEmail=...`, last-flag-wins) and in `tests/command/archive_test.rs` covering the full `#673` `GIT_COMMITTER_DATE="2005-05-27 22:00"` -> `archive --format=zip --output=d2.zip HEAD` / `core.bigfilethreshold=1` / `--add-file` / `--output=d3.zip` format-inference sequence (`TC-0123/0125/0126/0140`).
  4. Run `issues/673.md` V3 (`tc0123-0143-archive.sh 0123 0125 0126 0140` if `../libra-testcases` is present) and update `docs/development/plan/issues/673.md` V3 + `DEFER-I673-02..04` closure status.
  5. Sync `docs/commands/blame.md`, `docs/commands/zh-CN/blame.md`, `docs/development/commands/blame.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv` (for `--no-show-email`), and `../libra-backend/apps/tanstack-app/content/docs/commands/blame.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra blame --show-email <file>` and `libra blame -e <file>` render `<author_email>` instead of author name; `--no-show-email` overrides an earlier `-e`/`--show-email` and overrides `blame.showEmail=true` (last flag wins).
  - [x] AC2: `blame.showEmail=true` (local, global, system, or `-c blame.showEmail=true`) enables email rendering by default; `blame.showEmail=false` or `blame --no-show-email` restores author-name rendering; invalid boolean values fail closed with `LBR-CLI-002`.
  - [x] AC3: `t8002-blame.sh` #120/#122/#123/#124 sequence (`commit -m First --date="2010-01-01 01:00:00"`, followed by `blame --show-email`, `blame -e`, `blame --no-show-email`, and `blame.showEmail=true/false` combinations) passes identically on SQLite and pure-Redb.
  - [x] AC4: Full `#673` `t5003-archive-zip.sh` setup & archive sequence (`GIT_COMMITTER_DATE="2005-05-27 22:00" libra commit -m initial`, `archive --format=zip --output=d2.zip HEAD`, `core.bigfilethreshold=1` large-file zip, `--add-file=untracked`, and `--output=d3.zip` format inference matching `d.zip` byte-for-byte) passes on SQLite and pure-Redb, and `issues/673.md` V3 is checked off.
  - [x] AC5: `docs/commands/blame.md`, `docs/commands/zh-CN/blame.md`, `docs/development/commands/blame.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv`, and `../libra-backend/apps/tanstack-app/content/docs/commands/blame.en.md` are synced with zero clippy/fmt/compat-guard regressions.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::blame_test::/) or test(/^command::archive_test::/) or test(/^command::commit_test::date/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::blame_test::/) or test(/^command::archive_test::/) or test(/^command::commit_test::date/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(=command::completions_test::completions_coverage_ledger_reconciled)' --no-tests=fail`

### [CSN-02] Issue #757: Complete #757 (`DEFER-CS-02`): support `libra bisect visualize -p -- <path>` with dash/space pathspecs

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Mostly landed: all commit-side partial-commit requirements from Body AC#1-#2 and Comments #1-#31 landed across `CS-15/15h/15d/15f/15a/15b/15c/15g/15e`, `CS-07/07a/07b`, `CS-08`, `CS-11`, `CS-12` (all `done / locally-accepted` through Wave Z). Still missing on `bf950be`: `src/cli.rs:1739-1743` defines `Bisect::View` (alias `visualize`) as a unit variant with zero arguments and `src/command/bisect.rs:913,2128-2152` (`run_bisect_view`) cannot accept `-p` or `-- <path>` (`DEFER-CS-02`). Historical release points `REL-CS-03/04/09` are tracking-only rollups whose child coding cards are all done.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #3 & #4 (`TC-0737`, `t/t6030-bisect-porcelain.sh#102`, deferred as `DEFER-CS-02` in `plan-20261117-commit-signing.md:4767`): `libra bisect visualize -p -- <path>` (including dash+space filename `"-hello 2"`) is unimplemented because `Bisect::View` takes no arguments.
  - Historical release-rollup tracking points `REL-CS-03`, `REL-CS-04`, `REL-CS-09` (all child commit coding cards `CS-15*`, `CS-07*`, `CS-08`, `CS-11`, `CS-12` are already `done / locally-accepted`; verify commit partial-commit regression suite stays green on both backends).
- **目标文件与锚点**：
  - `src/cli.rs:1739-1743`
  - `src/command/bisect.rs:704-726,913,2128-2152`
  - `tests/command/bisect_test.rs`
  - `docs/development/plan/plan-20260923-coverage.tsv`
  - `docs/commands/bisect.md`
  - `docs/commands/zh-CN/bisect.md`
  - `docs/development/commands/bisect.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/bisect.en.md`
- **实施步骤**：
  1. In `src/cli.rs:1739-1743`, extend `Bisect::View` (alias `visualize`) to accept trailing `git log`-compatible arguments (`#[arg(trailing_var_arg = true, allow_hyphen_values = true, value_name = "ARG")] args: Vec<String>`), preserving bare `libra bisect view`/`visualize` as empty `args`. Ensure `src/cli.rs` read-only / dispatch classification remains read-only for `Bisect::View`.
  2. In `src/command/bisect.rs:913,2128-2152`, when `args` is empty keep the existing `BisectOutput::View` behavior unchanged. When `args` is non-empty (e.g., `-p -- "-hello 2"`, `--stat`, `--oneline`, `-- <pathspec>...`), validate an active bisect session (`BisectState::load` on both SQLite and Redb), construct the bisect revision range (`<bad>` and `^<good>` exclusions, plus `--first-parent` if active in `BisectState`), split options vs post-`--` pathspecs safely so hyphenated filenames like `"-hello 2"` are never reparsed as flags, and invoke `crate::command::log` (or in-process `log::execute_safe` / parsed `LogArgs`) honoring `OutputConfig`.
  3. Handle `bisect visualize` with `--json` deterministically (either structured commits output or explicit documented behavior without corrupting JSON envelopes) and ensure missing bad/good bounds fail cleanly without panic.
  4. Add end-to-end integration tests in `tests/command/bisect_test.rs` replicating `t/t6030-bisect-porcelain.sh#102` (`TC-0737`: `commit --quiet -m "Add test line" -- "./-hello 2"`, `bisect start`, `bisect visualize -p -- "-hello 2"`, plus `bisect visualize --oneline` and error when not bisecting), and re-verify existing `commit` partial-commit tests covering `#757` Comments #1-#31.
  5. Update `src/command/bisect.rs` `BISECT_EXAMPLES`, `docs/commands/bisect.md`, `docs/commands/zh-CN/bisect.md`, `docs/development/commands/bisect.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv`, and `../libra-backend/apps/tanstack-app/content/docs/commands/bisect.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra bisect visualize` (and `libra bisect view`) with no extra args preserves existing state/remaining-candidates output and JSON envelope (`BisectOutput::View`).
  - [x] AC2: `libra bisect visualize -p -- "-hello 2"` (and arbitrary `git log` display flags plus `-- <path>...` pathspecs, including filenames starting with `-` and containing spaces) delegates to `libra log` over the active bisect commit range (`<bad> --not <good>...`) restricted to `<path>...`, printing the matching commits and patches.
  - [x] AC3: Calling `libra bisect visualize` outside an active bisect session returns `LBR-BISECT-001` (exit 128) with zero mutations.
  - [x] AC4: Full upstream `t/t6030-bisect-porcelain.sh#102` (`TC-0737`) sequence — `libra commit --quiet -m "Add test line" -- "./-hello 2"` followed by `bisect start` and `libra bisect visualize -p -- "-hello 2"` — passes identically on SQLite and pure-Redb.
  - [x] AC5: `docs/commands/bisect.md`, `docs/commands/zh-CN/bisect.md`, `docs/development/commands/bisect.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv`, and `../libra-backend/apps/tanstack-app/content/docs/commands/bisect.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::bisect_test::/) or test(/^command::commit_test::.*partial/) or test(/^command::commit_test::.*pathspec/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::bisect_test::/) or test(/^command::commit_test::.*partial/) or test(/^command::commit_test::.*pathspec/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(=command::completions_test::completions_coverage_ledger_reconciled)' --no-tests=fail`

### [CSN-03] Issue #758: Complete #758 (`DEFER-PM-07`): `cat-file` replace resolution, `--no-replace-objects`/`GIT_NO_REPLACE_OBJECTS`, and `update-ref refs/replace/*`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CSN-10`
- **基线现状（`bf950be`）**：Partially landed: `PM-04` and `PM-26` fixed `src/command/replace.rs` wildmatch `-l`, mode validation, short-OID `-d`, `--graft`, `--edit`, `--convert-graft-file`; `crates/libra-core/src/internal/object_io.rs:51` calls `replace::resolve(*hash)` so `load_object` (`show`/`log`) already peels `refs/replace/*`; and `CS-03a`/`CS-03d` landed `commit -S`. Still missing on `bf950be` (`DEFER-PM-07`): (1) `src/command/cat_file.rs:526,663,960,1525,1962` reads `ClientStorage` directly without calling `replace::resolve`, breaking `t6050#21`; (2) `src/cli.rs:972-992` lacks `--no-replace-objects`, and `crates/libra-core/src/internal/replace.rs:59-63,165-172` ignores `GIT_NO_REPLACE_OBJECTS` and hardcodes `REPLACE_REF_DIR = "refs/replace"` instead of honoring `GIT_REPLACE_REF_BASE`; (3) `src/command/update_ref.rs:62-65,145-151` rejects `refs/replace/*`; (4) `verify-commit` CLI needed by Body AC#3 (`t6050#33`) is delivered by `CSN-10`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC#2 & `DEFER-PM-07` (`t/t6050-replace.sh` #21): `cat-file --batch` (and single-object `cat-file`) does not resolve `refs/replace/*` objects.
  - Body AC#4 & `DEFER-PM-07`: global `--no-replace-objects`, `GIT_NO_REPLACE_OBJECTS`, `GIT_REPLACE_REF_BASE`, and `update-ref refs/replace/*` are unimplemented.
  - Body AC#3 (`t/t6050-replace.sh` #33): end-to-end `commit -S` + `verify-commit` verification on replaced/signed commits (blocked on `CSN-10` providing `libra verify-commit`).
  - Comment #1 (`TC-3012..3024`, `t6050` #9-#12, #24, #27-#32, #34, #36) and `DEFER-CF-07` (`issues/537.md` `t1006` replace setup): downstream `t6050` tests aborted at #21 need full end-to-end verification once `cat-file`, `--no-replace-objects`, and `update-ref refs/replace/*` land.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/replace.rs:13-172`
  - `src/cli.rs:972-1010`
  - `src/command/replace.rs:104-495`
  - `src/command/cat_file.rs:520-565,655-680,955-975,1515-1565,1955-1975`
  - `src/command/update_ref.rs:60-175`
  - `crates/libra-core/src/storage/git_store.rs:525-580`
  - `crates/libra-core/src/storage/sqlite/git_store.rs`
  - `crates/libra-core/src/storage/redb/git_store.rs`
  - `tests/command/replace_test.rs`
  - `tests/command/cat_file_test.rs`
  - `tests/command/update_ref_test.rs`
  - `docs/development/plan/plan-20260923-coverage.tsv`
  - `docs/commands/replace.md`
  - `docs/commands/zh-CN/replace.md`
  - `docs/development/commands/replace.md`
  - `docs/commands/cat-file.md`
  - `docs/commands/zh-CN/cat-file.md`
  - `docs/development/commands/cat-file.md`
  - `docs/commands/update-ref.md`
  - `docs/commands/zh-CN/update-ref.md`
  - `docs/development/commands/update-ref.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/replace.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/cat-file.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/update-ref.en.md`
- **实施步骤**：
  1. In `crates/libra-core/src/internal/replace.rs:47-172`, update `peel_suppressed()` to also return `true` when `GIT_NO_REPLACE_OBJECTS` is set (matching Git's `read_replace_refs` env semantics) and update `replace_dir()` to honor `GIT_REPLACE_REF_BASE` (sanitizing relative ref prefix under storage root, rejecting `..`/absolute escapes, defaulting to `refs/replace`). Ensure `src/command/replace.rs` uses this dynamic base everywhere (`list`, `create`, `delete`, `create_graft`, `edit_replace`, `convert_graft_file`).
  2. In `src/cli.rs:972-995` and dispatch entry, add global `--no-replace-objects` flag and wrap command execution inside `libra_core::internal::replace::with_peel_suppressed(...)` when `--no-replace-objects` is passed.
  3. In `src/command/cat_file.rs` (`:526,531,663,668,960,966,1525,1962` and single-object/batch helpers), resolve the target object OID via `libra_core::internal::replace::resolve(hash)` before reading type/size/content from `ClientStorage` while reporting the requested object ID in batch headers (matching Git `cat-file --batch` / `--batch-check` / `-t` / `-s` / `-p` / `-e` semantics; verify `--batch-all-objects` behavior matches Git).
  4. In `src/command/update_ref.rs:62-66,145-172` and `crates/libra-core/src/storage/{git_store.rs,sqlite/git_store.rs,redb/git_store.rs}`, add `UpdateRefTarget::Replace { oid }` / `UpdateRefBatchTarget::Replace` supporting `refs/replace/<full-oid>` (and `GIT_REPLACE_REF_BASE` when configured) for argv and `--stdin` (`create`/`update`/`delete`/`verify` with CAS on loose `.libra/refs/replace/<oid>` files, atomic temp-file publish, rollback on batch failure, identical behavior on SQLite and Redb).
  5. Add comprehensive tests in `tests/command/replace_test.rs`, `tests/command/cat_file_test.rs`, and `tests/command/update_ref_test.rs` covering `t6050` #9-#12, #21 (`cat-file --batch` on replaced objects), #24, #27-#32, #33 (`commit -S` + `libra verify-commit`), #34, #36, `--no-replace-objects`, `GIT_NO_REPLACE_OBJECTS`, `GIT_REPLACE_REF_BASE`, and `update-ref refs/replace/*` on SQLite and pure-Redb.
  6. Sync `docs/commands/{replace,cat-file,update-ref}.md`, `docs/commands/zh-CN/{replace,cat-file,update-ref}.md`, `docs/development/commands/{replace,cat-file,update-ref}.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv` (global `--no-replace-objects`), and `../libra-backend/apps/tanstack-app/content/docs/commands/{replace,cat-file,update-ref}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra cat-file --batch`, `--batch-check`, `-t`, `-s`, `-e`, `-p`, and `<type> <object>` resolve `refs/replace/*` substitutions by default (matching Git `t/t6050-replace.sh#21` where `cat-file --batch` outputs the replacement commit content while keeping the queried OID header where Git does).
  - [x] AC2: Global `libra --no-replace-objects <cmd>` and `GIT_NO_REPLACE_OBJECTS=1` (any non-empty value except `0`/`false` per Git's `git_env_bool` or non-empty — match pinned Git `6de20f6092`) suppress `refs/replace/*` peeling across `cat-file`, `show`, `log`, `rev-list`, and `load_object`, and `GIT_REPLACE_REF_BASE` redirects the replace ref namespace consistently in `crates/libra-core/src/internal/replace.rs` and `src/command/replace.rs`.
  - [x] AC3: `libra update-ref refs/replace/<oid> <new> [<old>]`, `libra update-ref -d refs/replace/<oid> [<old>]`, and `update-ref --stdin` `create`/`update`/`delete`/`verify` on `refs/replace/*` succeed atomically with CAS validation on both SQLite and pure-Redb repositories, rejecting invalid OIDs/missing objects with zero writes.
  - [x] AC4: `t/t6050-replace.sh` flows for #9, #10, #11, #12, #21, #24, #27-#32, #33 (`commit -S` + `libra verify-commit`), #34, and #36 (`TC-0738` and Comment #1 `TC-3012..3024`) pass end-to-end on SQLite and pure-Redb.
  - [x] AC5: `docs/commands/{replace,cat-file,update-ref}.md`, `docs/commands/zh-CN/{replace,cat-file,update-ref}.md`, `docs/development/commands/{replace,cat-file,update-ref}.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{replace,cat-file,update-ref}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::replace_test::/) or test(/^command::cat_file_test::/) or test(/^command::update_ref_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::replace_test::/) or test(/^command::cat_file_test::/) or test(/^command::update_ref_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(=command::completions_test::completions_coverage_ledger_reconciled)' --no-tests=fail`

### [CSN-04] Issue #762: Complete #762: implement `i18n.commitEncoding` / `i18n.logOutputEncoding` (`rebase` i18n) and verify signed non-UTF-8 `verify-commit`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — `i18n.commitEncoding` & `i18n.logOutputEncoding` across `commit`/`rebase`/`log`/`show`/`reset`/`verify-commit`/`blame`/`tag` (`RawCommit` safe encoding/decoding without `from_utf8_unchecked`, UTF-8 warning preserved when unset/UTF-8, raw-payload signature verification for `TC-0792`, `t3434` `TC-2333`); SQLite + pure-Redb green; **closes `CSN` 14/14 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSN-10`
- **基线现状（`bf950be`）**：Partially landed: `CS-11` (`src/command/commit.rs:4659-4703`, `ensure_commit_message_utf8`) landed invalid-UTF-8 warning + Latin-1 fallback for `-F`, covering Body (`TC-0757`) and Comment #1 (`TC-0758`). Still missing on `bf950be`: (1) `i18n.commitEncoding` and `i18n.logOutputEncoding` are completely unimplemented (explicitly marked `Out of scope` in `CS-11`, breaking Comment #3 `TC-2333` / `t3434-rebase-i18n.sh` #4/#5/#6); (2) `src/common_utils.rs:23-32` (`format_commit_msg`) and `crates/libra-core/src/utils/commit_msg.rs:23-50` (`parse_commit_msg`) only understand `gpgsig`/`gpgsig-sha256` headers and have no `encoding <charset>` header support; (3) `libra verify-commit HEAD` required by Comment #2 (`TC-0792`) depends on `CSN-10`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #3 (`TC-2333`, `t/t3434-rebase-i18n.sh` #4 plus #5/#6 cascade) & `CS-11` explicit `Out of scope` (`plan-20261117-commit-signing.md:1696`): missing `i18n.commitEncoding` support (accepting ISO-8859-1 messages in `commit -F`, recording `encoding <charset>` header, transcoding on output via `i18n.logOutputEncoding`, and preserving non-UTF-8 commits across `rebase` / `rebase --continue`).
  - Comment #2 (`TC-0792`, `t/t7510-signed-commit.sh` #29): end-to-end `libra commit -S -F <non-utf8>` + `libra verify-commit HEAD` verification (requires `libra verify-commit` from `CSN-10`).
- **目标文件与锚点**：
  - `Cargo.toml`
  - `crates/libra-core/Cargo.toml`
  - `crates/libra-core/src/utils/commit_msg.rs:1-50`
  - `src/common_utils.rs:10-35`
  - `src/command/commit.rs:3620-3645,4653-4750,6603-6703`
  - `src/command/rebase.rs:1469-1525`
  - `src/command/log.rs`
  - `src/command/show.rs`
  - `tests/command/commit_test.rs`
  - `tests/command/rebase_test.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `docs/commands/rebase.md`
  - `docs/commands/zh-CN/rebase.md`
  - `docs/development/commands/rebase.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/rebase.en.md`
- **实施步骤**：
  1. Promote `encoding_rs` (already present in `Cargo.lock:3856`) as a direct dependency in `crates/libra-core/Cargo.toml` and `Cargo.toml`, and add a small `crates/libra-core/src/utils/i18n.rs` helper resolving Git encoding names (UTF-8, ISO-8859-1/latin1, ISO-8859-*, Shift_JIS, EUC-JP, etc.) via `encoding_rs::Encoding::for_label` with UTF-8 default.
  2. Extend `src/common_utils.rs::format_commit_msg` (or add `format_commit_msg_with_headers`) and `crates/libra-core/src/utils/commit_msg.rs` (`parse_commit_msg` + `parse_commit_headers`) so `encoding <charset>` headers are written in Git's canonical header order (after `committer`, before `gpgsig`), stripped cleanly by `parse_commit_msg` so callers never see `encoding ...` as subject text, and preserved intact inside `extract_commit_signature_and_payload` (`src/command/commit.rs:6606-6703`) so signed commits with `encoding` headers verify cleanly.
  3. In `src/command/commit.rs` (`read_message_file`, `resolve_final_message`, commit object creation), read cascaded `i18n.commitEncoding` (SQLite + Redb + `-c` override). When unset or UTF-8, keep `ensure_commit_message_utf8` + single `Warning: commit message did not conform to UTF-8.` warning. When configured to a non-UTF-8 encoding (e.g. `ISO-8859-1`), validate/decode input bytes with that encoding without emitting the UTF-8 warning, store raw encoded commit bytes with `encoding <name>` header (preserving exact raw bytes in `ClientStorage` when committing non-UTF-8 payloads where `git_internal::Commit` requires UTF-8 strings — serialize raw commit bytes directly when non-UTF-8 encoding is active and ensure `load_object` / raw commit loader decodes `encoding` header safely).
  4. In `src/command/log.rs`, `src/command/show.rs`, and `src/command/rebase.rs` (`rebase --continue`, `reword`, `COMMIT_EDITMSG` / sequencer message load & replay), read cascaded `i18n.logOutputEncoding` (default UTF-8), transcode commit messages from their `encoding` header into output encoding on display, and handle non-UTF-8 `COMMIT_EDITMSG` / commit payloads cleanly during `rebase` and `rebase --continue`.
  5. Add integration tests in `tests/command/commit_test.rs` (`TC-0757`, `TC-0758`, `TC-0792` including `libra verify-commit HEAD` and exact warning count = 1, and `i18n.commitEncoding=ISO-8859-1`) and `tests/command/rebase_test.rs` (`TC-2333` / `t3434-rebase-i18n.sh` #4/#5/#6 flow) running on SQLite and pure-Redb.
  6. Sync `docs/commands/{commit,log,show,rebase}.md`, `docs/commands/zh-CN/{commit,log,show,rebase}.md`, `docs/development/commands/{commit,log,show,rebase}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{commit,log,show,rebase}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: With `i18n.commitEncoding=ISO-8859-1` (via repo/global/system config or `-c`), `libra commit -F <iso8859-1-file>` succeeds with exit 0, emits NO spurious `did not conform to UTF-8` warning, stores the raw ISO-8859-1 message bytes (or lossless raw commit bytes) with an `encoding ISO-8859-1` commit header before `gpgsig`/blank line, and `cat-file -p HEAD` shows `encoding ISO-8859-1`.
  - [x] AC2: When `i18n.commitEncoding` is unset or UTF-8, invalid UTF-8 bytes in `-F` (Body `TC-0757` surrogates, Comment #1 `TC-0758` overlong sequences, Comment #2 `TC-0792` `commit -S -F` with `\376\377`) emit `Warning: commit message did not conform to UTF-8.` exactly once on stderr, commit with exit 0, and `libra verify-commit HEAD` succeeds for `TC-0792`.
  - [x] AC3: `libra log` and `libra show` decode commits carrying an `encoding <charset>` header into `i18n.logOutputEncoding` (defaulting to UTF-8), and `parse_commit_msg` strips `encoding <charset>` cleanly without leaking the header into the commit subject/body or breaking `gpgsig` signature verification.
  - [x] AC4: `t/t3434-rebase-i18n.sh` #4/#5/#6 flow (`TC-2333`: `commit -F ISO8859-1.txt` under `i18n.commitEncoding`, followed by `rebase` / conflict / `rebase --continue` preserving encoding and transcoding output) passes identically on SQLite and pure-Redb.
  - [x] AC5: `docs/commands/{commit,log,show,rebase}.md`, `docs/commands/zh-CN/{commit,log,show,rebase}.md`, `docs/development/commands/{commit,log,show,rebase}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{commit,log,show,rebase}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_test::/) or test(/^command::rebase_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_test::/) or test(/^command::rebase_test::/)' --no-tests=fail`

### [CSN-05] Issue #765: Complete #765: align `template_untouched` with Git's `rest_is_empty` to reject template + `Signed-off-by` only (`TC-0993`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `CS-12a` implemented `message_is_effectively_empty` (`src/command/commit.rs:3909-3917`), covering Body `TC-0774` (`commit -F msg -a`). Still missing on `bf950be`: `src/command/commit.rs:3881-3896` checks untouched template via strict equality (`resolved == cleanup_commit_message_with_comment_char(template, mode, comment_char)`), so when an editor (`t7500/add-signed-off`) appends `Signed-off-by:` to `"template line"`, both `message_is_effectively_empty` and strict equality return `false`, letting Comment #1 (`TC-0993`, `t7500#8`) commit instead of aborting.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-0993`, `t/t7500-commit-template-squash-signoff.sh#8`, "a Signed-off-by line by itself should not commit"): `commit --allow-empty --template "$TEMPLATE"` with `t7500/add-signed-off` appending `Signed-off-by:` to `"template line"` still succeeds on `bf950be` because `src/command/commit.rs:3886` compares `resolved == cleaned_template` strictly instead of ignoring appended whitespace/`Signed-off-by:` trailers like Git's `template_untouched`/`rest_is_empty`.
- **目标文件与锚点**：
  - `src/command/commit.rs:3871-3918`
  - `tests/command/commit_editor_test.rs`
  - `tests/command/commit_test.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
- **实施步骤**：
  1. In `src/command/commit.rs:3881-3917`, replace the strict equality check at `:3886` with a `template_is_untouched(resolved: &str, cleaned_template: &str, mode: CleanupMode) -> bool` helper mirroring Git's `template_untouched()` + `rest_is_empty()` (`builtin/commit.c`): return `false` for `CleanupMode::Verbatim`; otherwise if `resolved` starts with `cleaned_template` (handling optional newline separator between template and appended lines), check whether the remaining suffix satisfies `message_is_effectively_empty(rest, mode)` (i.e., only whitespace/blank lines and `Signed-off-by:` lines); also treat leading whitespace/Signed-off-by-only edits before/around an untouched template consistently with Git.
  2. Ensure `--no-edit` (`needs_editor == false`), `--allow-empty-message`, and `--cleanup=verbatim` exemptions remain intact and do not regress `CS-13` (`TC-1000`) or `CS-12a` (`TC-0774`).
  3. Add unit tests in `src/command/commit.rs` (`template_is_untouched_*`) and an end-to-end integration test in `tests/command/commit_editor_test.rs` replicating `t/t7500-commit-template-squash-signoff.sh#8` (`TC-0993`: `--allow-empty --template <file>` with editor appending `Signed-off-by:` to `template line`, plus editor replacing content with only `Signed-off-by:`, plus positive control where real text is added).
  4. Sync `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra commit --allow-empty --template <file>` where the editor appends only blank lines and/or `Signed-off-by: ...` trailers to the untouched template aborts with non-zero exit (`LBR-REPO-003`) and creates no commit, matching Git `t/t7500-commit-template-squash-signoff.sh#8` (`TC-0993`).
  - [x] AC2: `libra commit --allow-empty --template <file>` where the editor replaces the template with only whitespace + `Signed-off-by: ...` also aborts as empty message (`LBR-REPO-003`).
  - [x] AC3: `libra commit -F <msg> -a` where `<msg>` contains only whitespace/tabs and `Signed-off-by:` continues to abort (Body `TC-0774`, `t7501#27`).
  - [x] AC4: Adding real non-trailer, non-whitespace text to the template (or passing `--allow-empty-message` or `--cleanup=verbatim` with a non-empty template) continues to succeed.
  - [x] AC5: `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --lib -E 'test(/command::commit::.*template/) or test(/command::commit::.*empty/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_editor_test::/) or test(=command::commit_test::commit_trailer_only_message_is_empty)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_editor_test::/) or test(=command::commit_test::commit_trailer_only_message_is_empty)' --no-tests=fail`

### [CSN-06] Issue #767: Complete #767 (`DEFER-CS-01` & `DEFER-CS-09`): `.git/hooks` / `core.hooksPath`, `prepare-commit-msg` before merge editor, and `--no-verify` alignment

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `CS-22a` aligned `.libra/hooks/prepare-commit-msg` argument precedence (`src/command/commit.rs:3762-3784,4977-5040`). Still missing on `bf950be`: (1) `src/internal/repo_hooks.rs:212` hardcodes `.libra/hooks`, ignoring `core.hooksPath` and `.git/hooks` (`DEFER-CS-01`); (2) `src/internal/repo_hooks.rs:418-440` strips `GIT_EDITOR` and `:301-326` only allows writing to `COMMIT_EDITMSG` (not `MERGE_MSG`) and breaks rename-in-place (`mv "$1.tmp" "$1"`); (3) `src/command/merge.rs:2714-2719,3910-3915,2590,4072,11058` runs `edit_merge_message` (`MERGE_MSG`) BEFORE `run_merge_message_hooks` (`prepare-commit-msg` on `COMMIT_EDITMSG`, Comment #5 `TC-0904`); (4) `src/command/commit.rs:2698` sets `skip_all_hooks = args.no_verify`, skipping `prepare-commit-msg` under `--no-verify` (`DEFER-CS-09`, Comment #8 `TC-0947`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body (`TC-0788`, `t7505#8`) and Comments #1-#4, #6-#7, #9-#10 (`TC-0789/0901/0902/0903/0945/0946/0955/1027`): `.git/hooks/prepare-commit-msg` and `core.hooksPath` are not executed (`DEFER-CS-01`), `GIT_EDITOR` is stripped by the hook sandbox, and atomic rename-in-place (`mv "$1.tmp" "$1"`) fails on `.libra/COMMIT_EDITMSG`.
  - Comment #5 (`TC-0904`, `t7505#15`): `merge --no-ff -e` calls `edit_merge_message` before `prepare-commit-msg` instead of running `prepare-commit-msg` before the editor.
  - Comment #8 (`TC-0947`, `t7505#21`, withdrawn from `CS-22` into `DEFER-CS-09`): `commit --no-verify -c <head>` must still invoke `prepare-commit-msg` and abort if the hook exits non-zero.
- **目标文件与锚点**：
  - `src/internal/repo_hooks.rs:206-445`
  - `src/command/commit.rs:236-239,2696-2700,3761-3785,4977-5040`
  - `src/command/merge.rs:2157-2195,2583-2600,2714-2719,3615-3626,3910-3915,4068-4080,5315-5320,11046-11070`
  - `src/command/merge/output.rs:90-98`
  - `tests/compat/libra_hooks_lifecycle_test.rs:110-200,545-640`
  - `tests/command/commit_test.rs`
  - `tests/command/merge_test.rs`
  - `docs/commands/hooks.md`
  - `docs/commands/zh-CN/hooks.md`
  - `docs/development/commands/hooks.md`
  - `docs/commands/repository-hooks.md`
  - `docs/commands/zh-CN/repository-hooks.md`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `docs/commands/merge.md`
  - `docs/commands/zh-CN/merge.md`
  - `docs/development/commands/merge.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/hooks.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/repository-hooks.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/merge.en.md`
- **实施步骤**：
  1. In `src/internal/repo_hooks.rs:206-241`, add async/config-aware hook-directory resolution honoring cascaded `core.hooksPath` (SQLite + Redb + `-c` override, expanding `~` and resolving relative paths against repo root) -> `.libra/hooks` -> `.git/hooks` fallback when `.libra/hooks` does not contain the requested hook, keeping symlink/regular-file/executable/size validation and required workspace-write + network-denied sandbox enforcement intact.
  2. In `src/internal/repo_hooks.rs:260-440`: (a) allow passing an explicit message-file staging temp path (outside `.libra/` metadata, e.g. inside a private per-invocation tempdir added to `writable_roots`) and copy back to `COMMIT_EDITMSG` / `MERGE_MSG` after hook exit so hooks doing `mv "$1.tmp" "$1"` succeed safely without opening `.libra/` for writes; (b) accept both `COMMIT_EDITMSG` and `MERGE_MSG` targets; (c) pass caller-selected `GIT_EDITOR` (explicit `:` when no editor will open, or resolved editor string when editor will open) into hook env without exposing arbitrary secrets.
  3. In `src/command/commit.rs:2697-2700,3761-3785`, change `--no-verify` semantics per Git (`DEFER-CS-09`): `--no-verify` skips `pre-commit` and `commit-msg` (and conventional-commit validation) while STILL running `prepare-commit-msg` (and advisory `post-commit`/`post-rewrite`); keep `LIBRA_NO_HOOKS=1` as the full zero-hook escape valve. Pass `GIT_EDITOR=:` to `prepare-commit-msg` when `!editor_opened` and the resolved editor command when `editor_opened`.
  4. In `src/command/merge.rs:2157-2195,2583-2600,2714-2719,3615-3626,3910-3915,4068-4080,5315-5320,11046-11070` and `src/command/merge/output.rs:90-97`, refactor merge message lifecycle to Git order: (1) construct initial merge message in `MERGE_MSG`; (2) unless `LIBRA_NO_HOOKS=1`, run `prepare-commit-msg <msg_file> merge` (even with `--no-verify`, with `GIT_EDITOR=:` when `!settings.edit`); (3) if `settings.edit`, open `edit_merge_message` on the hook-prepared message; (4) finalize cleanup; (5) unless `options.skip_hooks` (`--no-verify`), run `commit-msg` on the edited/finalized message. Applies across three-way, octopus, `ours`, and `merge --continue` paths.
  5. Update `tests/compat/libra_hooks_lifecycle_test.rs:163-172,625-640` to verify Git-aligned `--no-verify` (skips `pre-commit`/`commit-msg`, still runs `prepare-commit-msg`; `LIBRA_NO_HOOKS=1` skips all) and add comprehensive `t7505` tests (`TC-0788/0789/0901/0902/0903/0904/0945/0946/0947/0955/1027`) covering `.git/hooks`, `core.hooksPath`, `.libra/hooks`, `GIT_EDITOR`, rename-in-place, and `merge --no-ff -e` on SQLite and pure-Redb.
  6. Sync `docs/commands/{hooks,repository-hooks,commit,merge}.md`, `docs/commands/zh-CN/{hooks,repository-hooks,commit,merge}.md`, `docs/development/commands/{hooks,commit,merge}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{hooks,repository-hooks,commit,merge}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Hook directory resolution honors `core.hooksPath` (repo/global/system/`-c`, supporting relative-to-repo-root and absolute/`~` paths, validated against symlink-escape/regular-file safety) -> `.libra/hooks` -> `.git/hooks` compatibility fallback (all still executed inside Libra's required workspace-write sandbox with network denied), with dual SQLite and pure-Redb config parity.
  - [x] AC2: `prepare-commit-msg` receives Git-compatible `GIT_EDITOR` (`:` when no editor will open, or resolved editor value when editing) and can rewrite `$1` either in-place or via atomic temp-file + `mv "$1.tmp" "$1"` inside the sandbox without allowing arbitrary `.libra` metadata writes.
  - [x] AC3: `libra merge --no-ff` (`TC-0903`, `t7505#14`) and `libra merge --no-ff -e` (`TC-0904`, `t7505#15`) run `prepare-commit-msg <MERGE_MSG> merge` BEFORE `edit_merge_message` (setting `GIT_EDITOR=:` when `!edit`), then run `commit-msg <MERGE_MSG>` AFTER editing, honoring hook rewrites and aborting on hook failure before modifying HEAD/refs.
  - [x] AC4: `libra commit --no-verify` skips `pre-commit` and `commit-msg` (matching Git) while STILL invoking `prepare-commit-msg` and aborting on non-zero exit (`TC-0947`, `t7505#21`), while `LIBRA_NO_HOOKS=1` remains the full zero-hook escape valve; `tests/compat/libra_hooks_lifecycle_test.rs` is updated cleanly to codify this contract.
  - [x] AC5: All `#767` body & comments #1-#10 scenarios (`TC-0788`, `TC-0789`, `TC-0901`, `TC-0902`, `TC-0903`, `TC-0904`, `TC-0945`, `TC-0946`, `TC-0947`, `TC-0955`, `TC-1027` — `-F`, `-e -F`, `-m`, `-e -m`, `merge --no-ff`, `merge --no-ff -e`, `-c`, failing hook, failing hook with `--no-verify`, `-C`, `--amend`) pass on SQLite and pure-Redb.
  - [x] AC6: `docs/commands/{hooks,repository-hooks,commit,merge}.md`, `docs/commands/zh-CN/{hooks,repository-hooks,commit,merge}.md`, `docs/development/commands/{hooks,commit,merge}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{hooks,repository-hooks,commit,merge}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test compat_libra_hooks_lifecycle --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test compat_libra_hooks_lifecycle --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_test::/) or test(/^command::merge_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_test::/) or test(/^command::merge_test::/)' --no-tests=fail`

### [CSN-07] Issue #769: Complete #769 (`DEFER-CS-06`): accept `@<unix> <+HHMM>` raw dates (`TC-2288`) and remaining Git approxidate forms in `commit --date`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `CS-17`/`CS-17a` implemented `crates/libra-core/src/utils/approxidate.rs:58-81,156-159` (`parse_t7501_approxidate_naive` + `parse_commit_date`), covering Body `TC-0797` (`t7501#58`). Still missing on `bf950be`: (1) `src/command/commit.rs:1496-1504` (`parse_signature_date`) only parses `<unix> <+HHMM>` without the Git `@` prefix, so Comment #1 (`TC-2288`, `t3400-rebase.sh#29`, `commit --date="@12345 +0400"`) still fails with `LBR-CLI-002`; (2) `DEFER-CS-06` deferred all other Git approxidate forms (`2.weeks.ago`, `2 weeks ago`, `yesterday`, `last friday`, abbreviated months) from `parse_commit_date`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-2288`, `t/t3400-rebase.sh#29`): `libra commit --date="@12345 +0400" -m "Old one"` fails with `LBR-CLI-002` because `src/command/commit.rs:1496-1504` (`parse_signature_date`) rejects the `@` prefix on Git raw timestamps.
  - Historical deferred item `DEFER-CS-06` (`plan-20261117-commit-signing.md:4770`): remaining Git approxidate expressions (`<n>.<unit>.ago`, `<n> <unit> ago`, `yesterday`, `last friday`, abbreviated month forms) are unimplemented in `crates/libra-core/src/utils/approxidate.rs::parse_commit_date`.
- **目标文件与锚点**：
  - `src/command/commit.rs:1484-1545`
  - `crates/libra-core/src/utils/approxidate.rs:20-160`
  - `tests/command/commit_test.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
- **实施步骤**：
  1. In `src/command/commit.rs:1484-1505` (`parse_signature_date`), accept optional leading `@` on the Git raw `<unix> <+HHMM>` branch (`let ts_str = timestamp.strip_prefix('@').unwrap_or(timestamp)`) and also handle bare `@<unix>` (resolving timezone to local offset at that epoch, matching Git `date.c`) across `--date`, `GIT_AUTHOR_DATE`, and `GIT_COMMITTER_DATE`. Reject malformed forms like `@abc +0400` or `@12345 +9999` with `LBR-CLI-002`.
  2. In `crates/libra-core/src/utils/approxidate.rs:20-160`, extend `parse_commit_date` (keeping `parse_expiry_date` strictly scoped) to support the `DEFER-CS-06` approxidate forms: relative `<n>.<unit>.ago` and `<n> <unit> ago`, keywords `now`/`today`/`yesterday`/`tomorrow`/`noon`/`midnight`, weekday forms (`last friday`, `monday`, etc. anchored to current local time), and abbreviated/full English month + day + year forms, resolving local wall times via `resolve_commit_local_naive`.
  3. Update the `CommitError::InvalidDate` help hint in `src/command/commit.rs` to mention `@<timestamp> <tz>` and approxidate support cleanly while preserving existing `date_invalid_value_hint_includes_naive_datetime` assertions (`'YYYY-MM-DD HH:MM[:SS]'`).
  4. Add unit tests in `crates/libra-core/src/utils/approxidate.rs` and `src/command/commit.rs` plus integration tests in `tests/command/commit_test.rs` covering `TC-2288` (`commit --date="@12345 +0400"` + `cat-file -p HEAD` author timestamp/offset + `rebase` preservation), `TC-0797`, bare `@<unix>`, `2.weeks.ago`, `last friday`, and invalid `@` rejection on SQLite and pure-Redb.
  5. Sync `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra commit --date="@12345 +0400" -m "Old one"` (as well as `GIT_AUTHOR_DATE="@12345 +0400"`, `GIT_COMMITTER_DATE="@12345 +0400"`, and bare `@12345`) succeeds with exit 0 and records exact epoch `12345` and offset `+0400` (or local offset for bare `@<unix>`), closing Comment #1 (`TC-2288`, `t/t3400-rebase.sh#29`).
  - [x] AC2: `libra commit --amend --date="midnight the 12th of october, anno domini 1979"` continues to yield `Fri Oct 12 00:00:00 1979 +0000` (under `TZ=UTC`, Body `TC-0797`, `t/t7501-commit-basic-functionality.sh#58`).
  - [x] AC3: `commit --date` accepts the remaining `DEFER-CS-06` Git approxidate forms (`<n>.<unit>.ago`, `<n> <unit> ago`, `yesterday`, `today`, `now`, `noon`, `midnight`, `last <weekday>` / `<weekday>`, and natural/abbreviated month expressions like `Oct 12 1979 00:00:00`) without widening `config --type=expiry-date` or breaking invalid-date rejection (`LBR-CLI-002`, exit 129).
  - [x] AC4: Both SQLite and pure-Redb test runs pass with deterministic `TZ` isolation and zero panics/unwraps.
  - [x] AC5: `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra-core --lib utils::approxidate:: --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_test::.*date/) or test(/^command::commit_test::.*approxidate/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_test::.*date/) or test(/^command::commit_test::.*approxidate/)' --no-tests=fail`

### [CSN-08] Issue #773: Complete #773 (`REL-CS-02`): support `libra commit --dry-run -p` / interactive preview modes (`TC-0917`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `CS-09/09a/09b/09c` landed `commit --interactive` (Body `TC-0814`, `t7501#7`) and `CS-15b` landed `commit -p` hunk editing (Comment #1 `TC-0916`, `t7514#2`). Still missing on `bf950be`: `src/command/commit.rs:5664-5668` explicitly rejects `interactive_mode && args.is_preview()`, blocking Comment #2 (`TC-0917`, `t/t7514-commit-patch.sh#3`: `commit --dry-run -p -m message`) even though `run_commit_interactive` (`src/command/commit.rs:2322-2420`) already takes `dry_run: bool` and stages into an isolated temporary index.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #2 (`TC-0917`, `t/t7514-commit-patch.sh#3`, `edit hunk "commit --dry-run -p -m message"`): explicitly rejected at `src/command/commit.rs:5664-5668`.
  - Historical release-publish point `REL-CS-02` verification across Body (`TC-0814`), Comment #1 (`TC-0916`), and Comment #2 (`TC-0917`).
- **目标文件与锚点**：
  - `src/command/commit.rs:2322-2460,5658-5672`
  - `tests/command/commit_test.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
- **实施步骤**：
  1. In `src/command/commit.rs:5664-5668`, remove the blanket rejection of `interactive_mode && args.is_preview()` (keeping the `interactive_mode && output.is_json()` guard at `:5659-5663`).
  2. Audit `run_commit_interactive` (`src/command/commit.rs:2322-2460`) for `dry_run == true`: confirm that (a) interactive patch (`-p`) / menu (`--interactive`) stages selections into the isolated `working_index` / `isolated_path` (including hunk edit `e` launching `$GIT_EDITOR`), (b) when `dry_run` is true it passes `dry_run = true` and `index_has_ephemeral_preview_blobs = true` into the commit preview pipeline so preview status (`--dry-run`/`--short`/`--porcelain`/`--long`) reflects the interactively selected hunks, (c) it NEVER writes back to the live index, NEVER creates a commit or moves `HEAD`, NEVER triggers hooks, and cleans up `isolated_index` + ephemeral preview blobs on both success and error/quit paths.
  3. Add focused integration tests in `tests/command/commit_test.rs` replicating `t/t7514-commit-patch.sh#3` (`TC-0917`: `echo e | GIT_EDITOR=": >editor_was_started" libra commit --dry-run -p -m commit3 file`), verifying `editor_was_started` exists, live index and HEAD are untouched, preview output reflects selected hunks, and `--dry-run --interactive` + `--short -p` behave identically on SQLite and pure-Redb. Also re-verify `TC-0814` and `TC-0916` tests.
  4. Sync `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md` (removing the stale note that `--dry-run` cannot be combined with `-p`/`--interactive`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `echo e | env GIT_EDITOR=": >editor_was_started" libra commit --dry-run -p -m commit3 file` invokes the interactive patch staging loop and launches `$GIT_EDITOR` for hunk editing (`editor_was_started` is created), renders dry-run status preview, and exits with Git-compatible status (0 when changes are selected, 1 when nothing would be committed), closing Comment #2 (`TC-0917`, `t/t7514-commit-patch.sh#3`).
  - [x] AC2: After `libra commit --dry-run -p ...` (or `--short`/`--porcelain`/`--long` with `-p`/`--interactive`), the live `.libra/index`, working tree, and `HEAD` (both SQLite and Redb) are byte-for-byte unchanged, and no leftover temporary index file remains in `.libra/`.
  - [x] AC3: Body (`TC-0814`, `t7501#7` `commit -m foo --interactive file` with scripted input `2 1 "" 7` + `reset --hard HEAD^`) and Comment #1 (`TC-0916`, `t7514#2` `commit -p -m commit2 file` edit hunk) continue to pass on SQLite and pure-Redb.
  - [x] AC4: `--json`/`--machine` with `--interactive`/`--patch` remains cleanly rejected (`LBR-CLI-002`) so interactive prompts never corrupt structured output envelopes.
  - [x] AC5: `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_test::.*interactive/) or test(/^command::commit_test::.*patch/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_test::.*interactive/) or test(/^command::commit_test::.*patch/)' --no-tests=fail`

### [CSN-09] Issue #778: Complete #778 (`DEFER-CS-01`): `.git/hooks/commit-msg` & `core.hooksPath` execution, rewrite honoring, and `--no-verify` bypass

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSN-06`
- **基线现状（`bf950be`）**：Partially landed: `.libra/hooks/commit-msg` failure abort and message rewrite already work (`CS-22a`, verified in `tests/compat/libra_hooks_lifecycle_test.rs:118-160,556-635`). Still missing on `bf950be`: Body (`TC-0888`, `t7504#11`) and Comment #1 (`TC-0896`, `t7504#24`) install hooks under `.git/hooks/commit-msg` (and upstream scripts also use `core.hooksPath` and temp-file rename rewrites), which were kept out of scope under `DEFER-CS-01` (PD-08 `.libra/hooks` only). Depends on `CSN-06` for the shared `.git/hooks` / `core.hooksPath` + sandbox rewrite layer in `src/internal/repo_hooks.rs`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body (`TC-0888`, `t/t7504-commit-msg-hook.sh#11`, `with failing hook`): `.git/hooks/commit-msg` is not executed because `.git/hooks` and `core.hooksPath` were deferred under `DEFER-CS-01`.
  - Comment #1 (`TC-0896`, `t/t7504-commit-msg-hook.sh#24`, `hook edits commit message`): `.git/hooks/commit-msg` message edits (including temp-file rename) are not applied because `.git/hooks` was deferred under `DEFER-CS-01`.
- **目标文件与锚点**：
  - `src/internal/repo_hooks.rs:206-445`
  - `src/command/commit.rs:2696-2705,3898-3905`
  - `src/command/merge.rs:2157-2195`
  - `tests/compat/libra_hooks_lifecycle_test.rs`
  - `tests/command/commit_test.rs`
  - `tests/command/merge_test.rs`
  - `docs/commands/hooks.md`
  - `docs/commands/zh-CN/hooks.md`
  - `docs/commands/repository-hooks.md`
  - `docs/commands/zh-CN/repository-hooks.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/hooks.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/repository-hooks.en.md`
- **实施步骤**：
  1. Verify and complete `RepoHook::CommitMsg` wiring on top of `CSN-06`'s `.git/hooks` + `core.hooksPath` + safe staging-file copy-back in `src/internal/repo_hooks.rs` and `src/command/commit.rs` (`run_commit_msg_hook`) / `src/command/merge.rs` (`run_merge_message_hooks`), ensuring `commit-msg` receives the exact finalized message file path as `$1` and re-reads modified bytes cleanly.
  2. Verify edge cases in `src/command/commit.rs` and `src/command/merge.rs`: (a) `commit -m`/`-F`/`-t`/`--amend`/editor all invoke `commit-msg` unless `--no-verify`; (b) non-zero `commit-msg` exit aborts with zero ref/HEAD/reflog writes on both SQLite and Redb; (c) message edits from `commit-msg` are preserved into the final commit object (and signed if `-S` is active, signing the post-`commit-msg` message!); (d) `merge --no-ff` / `merge --allow-unrelated-histories` invoke `commit-msg` unless `--no-verify`.
  3. Add end-to-end integration tests in `tests/compat/libra_hooks_lifecycle_test.rs` and `tests/command/commit_test.rs` / `tests/command/merge_test.rs` replicating `t/t7504-commit-msg-hook.sh` #11 (`TC-0888`), #24 (`TC-0896`), #16 (`TC-0891`), #17 (`TC-0892`), and #28 (`TC-0898`) using `.git/hooks/commit-msg`, `core.hooksPath`, and `.libra/hooks/commit-msg` on both SQLite and pure-Redb.
  4. Sync `COMPATIBILITY.md` hooks/commit/merge rows and `docs/commands/{hooks,repository-hooks,commit,merge}.md`, `docs/commands/zh-CN/{hooks,repository-hooks,commit,merge}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{hooks,repository-hooks,commit,merge}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Installing a failing `commit-msg` hook under `.git/hooks/commit-msg` (or via `core.hooksPath`, as well as `.libra/hooks/commit-msg`) causes `libra commit -m "another"` to abort with non-zero exit and zero HEAD/ref/index mutations (`TC-0888`, `t/t7504-commit-msg-hook.sh#11`).
  - [x] AC2: Installing an editing `commit-msg` hook under `.git/hooks/commit-msg` (or `core.hooksPath` / `.libra/hooks/commit-msg`) that rewrites `$1` (in-place or via `mv "$1.tmp" "$1"`) causes `libra commit -m "additional"` to persist the rewritten message (`"new message"`) (`TC-0896`, `t/t7504-commit-msg-hook.sh#24`).
  - [x] AC3: `libra commit --no-verify` and `libra merge --no-verify` skip `commit-msg` (allowing commit/merge to succeed despite a failing `commit-msg` hook, matching `t7504#16/#17/#28`), whereas `libra merge --allow-unrelated-histories` without `--no-verify` invokes `commit-msg` and honors both failure abort and message rewrite.
  - [x] AC4: If `commit-msg` empties the message or fails after an editor session, commit aborts cleanly without leaving corrupted state, identically on SQLite and pure-Redb.
  - [x] AC5: `docs/commands/{hooks,repository-hooks,commit,merge}.md`, `docs/commands/zh-CN/{hooks,repository-hooks,commit,merge}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{hooks,repository-hooks,commit,merge}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test compat_libra_hooks_lifecycle --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test compat_libra_hooks_lifecycle --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_test::.*hook/) or test(/^command::merge_test::.*hook/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_test::.*hook/) or test(/^command::merge_test::.*hook/)' --no-tests=fail`

### [CSN-10] Issue #783: Complete #783 (`DEFER-CS-03` / `DEFER-LS-01`): implement `show`/`log --show-signature` and `libra verify-commit` invoking `gpg.program`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `CS-03f/03a/03j/03d/03g/03l` landed `gpg.program` resolution (absolute, `~/...`, `$PATH`), `commit -S` external OpenPGP/SSH signing, failing `gpg.program` propagation, and `verify_commit_signature_detailed` (`src/command/commit.rs:6792-6837,7207-7299`) for `merge --verify-signatures`. Still missing on `bf950be`: (1) `src/command/show.rs:227-231` and `src/command/log.rs:586-591` only define a no-op `--no-show-signature` and do NOT implement `--show-signature` (`DEFER-CS-03` / `DEFER-LS-01`), so `show --show-signature` never invokes `gpg.program` and never creates `verify.file` (Body AC#2); (2) `verify_external_gpg_signature` (`commit.rs:6792-6837`) discards GPG stderr text and raw `[GNUPG:]` status lines needed for display; (3) `libra verify-commit` subcommand does not exist in `src/cli.rs` (also needed by `#758` AC#3 and `#762` Comment #2).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC#2 & AC#5 (`TC-0914`, `t/t7510-signed-commit.sh#28`, deferred in `DEFER-CS-03` / `DEFER-LS-01`): `libra show --show-signature` (and `log --show-signature`) is unimplemented, so `show --show-signature` never invokes `gpg.program` and never creates `verify.file`.
  - Shared verification output & CLI gap: `verify_external_gpg_signature` drops GPG stderr needed for signature display, and `libra verify-commit` is absent from `src/cli.rs` (also required to unblock `#758` Body AC#3 and `#762` Comment #2).
- **目标文件与锚点**：
  - `src/command/commit.rs:6588-6595,6792-6837,7207-7299`
  - `src/command/show.rs:227-235,728-785`
  - `src/command/log.rs:586-595`
  - `src/command/verify_commit.rs`
  - `src/command/mod.rs`
  - `src/cli.rs:54-75,972-1010`
  - `tests/command/show_test.rs`
  - `tests/command/log_test.rs`
  - `tests/command/commit_test.rs`
  - `docs/development/plan/plan-20260923-coverage.tsv`
  - `docs/commands/show.md`
  - `docs/commands/zh-CN/show.md`
  - `docs/development/commands/show.md`
  - `docs/commands/log.md`
  - `docs/commands/zh-CN/log.md`
  - `docs/development/commands/log.md`
  - `docs/commands/verify-commit.md`
  - `docs/commands/zh-CN/verify-commit.md`
  - `docs/development/commands/verify-commit.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/show.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/log.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/verify-commit.en.md`
- **实施步骤**：
  1. In `src/command/commit.rs:6588-6595,6792-6837,7207-7299`, extend `CommitSignatureVerification` with `gpg_output: String` (captured stderr from `gpg.program` / SSH verifier, or synthesized verification summary for vault PGP) and `raw_status: String` (captured `[GNUPG:]` stdout status lines) without breaking `merge.rs`'s existing callers. Ensure `verify_external_gpg_signature` always invokes the configured `gpg.program` even on custom fake scripts (creating `verify.file` in `t7510#28`).
  2. In `src/command/show.rs:227-231,728-780` and `src/command/log.rs:586-592` (+ commit display loop), add `#[clap(long = "show-signature", overrides_with = "no_show_signature")] pub show_signature: bool` paired with `#[clap(long = "no-show-signature", overrides_with = "show_signature")] pub no_show_signature: bool`, and read cascaded `log.showSignature` boolean config when neither flag is given. When enabled and the commit carries a signature, call `verify_commit_signature_detailed(&commit).await` and render the verification lines in the commit header block (matching Git's `gpg:` lines before Author/Date or right after commit line) and include optional `signature` metadata in JSON output.
  3. Add `src/command/verify_commit.rs` (wired in `src/command/mod.rs` and `src/cli.rs` `Commands::VerifyCommit` + `ROOT_AFTER_HELP`, with `VERIFY_COMMIT_EXAMPLES` and read-only classification) supporting `libra verify-commit [--raw] [-v|--verbose] <commit>...` backed by `verify_commit_signature_detailed` (SQLite + Redb compatible, supporting global `--json` and `core.objectformat` preflight).
  4. Add integration tests in `tests/command/show_test.rs`, `tests/command/log_test.rs`, and `tests/command/commit_test.rs` replicating the entire `t/t7510-signed-commit.sh#28` (`TC-0914`: absolute `gpg.program`, `~/fake-gpg`, `$PATH` `fake-gpg`, `sign.file` + `verify.file`, failing `gpg.program` `zOMG signing failed!`) plus `log --show-signature` / `--no-show-signature` / `log.showSignature` and `verify-commit` (good, bad, unsigned, `--raw`, `--verbose`) on SQLite and pure-Redb.
  5. Sync `docs/commands/{show,log,verify-commit}.md`, `docs/commands/zh-CN/{show,log,verify-commit}.md`, `docs/development/commands/{show,log,verify-commit}.md`, `COMPATIBILITY.md`, `docs/development/plan/plan-20260923-coverage.tsv` (for `--show-signature` and `verify-commit`), and `../libra-backend/apps/tanstack-app/content/docs/commands/{show,log,verify-commit}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra show --show-signature [rev]` and `libra log --show-signature` invoke `gpg.program` (or SSH verifier for SSH signatures / vault verifier fallback), capture and display verification lines before the commit message (`gpg: ...` / `Good "git" signature ...`), and honor `--no-show-signature` as a last-flag-wins toggle pair (plus `log.showSignature` config).
  - [x] AC2: Reproducing `t/t7510-signed-commit.sh#28` (`TC-0914`): configuring `gpg.program` to an absolute path, `~/fake-gpg`, or `$PATH`-resolved `fake-gpg` creates `sign.file` on `libra commit -S --allow-empty -m signed-commit`, creates `verify.file` on `libra show --show-signature`, and propagates failing `gpg.program` stderr (`zOMG signing failed!`) with non-zero exit and zero commit creation.
  - [x] AC3: New `libra verify-commit [--raw] [--verbose] <commit>...` subcommand verifies each commit's OpenPGP/SSH signature via `verify_commit_signature_detailed` (invoking `gpg.program` when configured), writes GPG/SSH status/diagnostics to stderr (and `--raw` status lines when requested), exits 0 iff all commits have good signatures, and exits non-zero on unsigned/bad signatures (unblocking `#758` Body AC#3 and `#762` Comment #2 `TC-0792`).
  - [x] AC4: `libra verify-commit` satisfies all CLI contracts (`ROOT_AFTER_HELP`, `VERIFY_COMMIT_EXAMPLES`, `docs/commands/verify-commit.md`, `COMPATIBILITY.md`, `compat_matrix_alignment`, `compat_help_examples_banner`, `compat_command_docs_examples_section`, and `plan-20260923-coverage.tsv`), and `--json` output on `show`/`log`/`verify-commit` stays well-formed.
  - [x] AC5: All tests pass identically on SQLite and pure-Redb, and `docs/commands/{show,log,verify-commit}.md`, `docs/commands/zh-CN/{show,log,verify-commit}.md`, `docs/development/commands/{show,log,verify-commit}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{show,log,verify-commit}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::show_test::/) or test(/^command::log_test::/) or test(/^command::commit_test::.*gpg/) or test(/^command::commit_test::.*sign/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::show_test::/) or test(/^command::log_test::/) or test(/^command::commit_test::.*gpg/) or test(/^command::commit_test::.*sign/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(=command::completions_test::completions_coverage_ledger_reconciled)' --no-tests=fail`

### [CSN-11] Issue #789: Complete #789: reject empty-body `amend!` fixup commits unless `--allow-empty-message` (`TC-0966` & `TC-0967`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `CS-07/07a/07b` implemented `--fixup=amend:<commit>` and `--fixup=reword:<commit>` parsing, `reword:` staged-change exclusion, and stripping inner `amend! ` lines (`src/command/commit.rs:1778-1789,3642-3664`), covering Body (`TC-0960`) and Comments #1-#2 (`TC-0962`, `TC-0965`). Still missing on `bf950be`: `resolve_final_message` (`src/command/commit.rs:3868-3897`) only checks `message_is_effectively_empty(&resolved, mode)` (which is `false` for `"amend! <subject>"`) and never checks for an empty body on `FixupKind::Amend | FixupKind::Reword` commits (Comment #3 `TC-0966` & Comment #4 `TC-0967`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #3 (`TC-0966`, `t/t7500-commit-template-squash-signoff.sh#37`): deny creating an `amend!` commit when its commit message body is empty, aborting with `Aborting commit due to empty commit message body.`.
  - Comment #4 (`TC-0967`, `t/t7500-commit-template-squash-signoff.sh#38`): allow an empty-body `amend!` commit when `--allow-empty-message` is provided.
- **目标文件与锚点**：
  - `src/command/commit.rs:3642-3665,3868-3905`
  - `tests/command/commit_autosquash_test.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
- **实施步骤**：
  1. In `src/command/commit.rs`, add a `CommitError::EmptyAmendMessageBody` variant (mapped to `LBR-REPO-003` / non-zero exit with exact Display/stderr text `Aborting commit due to empty commit message body.`).
  2. In `src/command/commit.rs:3871-3897` (`resolve_final_message`), right after the `message_is_effectively_empty` check, when `!dry_run && !args.allow_empty_message` and `matches!(fixup_kind_from_args(args), Some(FixupKind::Amend | FixupKind::Reword))`: inspect `resolved` (mirroring Git `builtin/commit.c` `check_commit_message` / `amend!` check) — if the first line starts with `"amend! "` (or is the sole line) and the remainder after the first line has no non-whitespace content (or `message_is_effectively_empty(commit_body(&resolved), mode)`), return `Err(CommitError::EmptyAmendMessageBody)`. When `args.allow_empty_message` is true, allow the one-line `amend! <subject>` message to commit.
  3. Add focused tests in `tests/command/commit_autosquash_test.rs` replicating `t/t7500-commit-template-squash-signoff.sh#37` (`TC-0966`: editor writing only `amend! target message subject line` -> fails with `Aborting commit due to empty commit message body.` and unchanged HEAD) and `#38` (`TC-0967`: same with `--allow-empty-message` -> succeeds with one-line `amend! target message subject line`), plus `--fixup=reword:` empty-body variant and plain `--fixup=` control on SQLite and pure-Redb.
  4. Sync `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Running `libra commit --fixup=amend:<commit>` (or `--fixup=reword:<commit>`) when the final cleaned message consists only of the `amend! <subject>` line with an empty or whitespace-only body aborts with non-zero exit, exact stderr message `Aborting commit due to empty commit message body.`, and zero HEAD/ref/index mutations (`TC-0966`, `t/t7500-commit-template-squash-signoff.sh#37`).
  - [x] AC2: Running `libra commit --fixup=amend:<commit> --allow-empty-message` (or `--fixup=reword:<commit> --allow-empty-message`) with only `amend! <subject>` succeeds and creates a commit with that exact one-line message (`TC-0967`, `t/t7500-commit-template-squash-signoff.sh#38`).
  - [x] AC3: Body (`TC-0960`, `t7500#31`), Comment #1 (`TC-0962`, `t7500#33`), and Comment #2 (`TC-0965`, `t7500#36` consecutive `amend!` stripping inner `amend!` line) continue to pass unchanged on SQLite and pure-Redb.
  - [x] AC4: Plain `--fixup=<commit>` (not `amend:`/`reword:`) continues to allow one-line `fixup! <subject>` commits without requiring a body.
  - [x] AC5: `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_autosquash_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_autosquash_test::/)' --no-tests=fail`

### [CSN-12] Issue #793: Complete #793: `commit -t` with `prepare-commit-msg` hook & unchanged editor under default cleanup (`TC-1001`)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSN-05`, `CSN-06`
- **基线现状（`bf950be`）**：Partially landed: `CS-13` fixed Body (`TC-1000`, `t7502#31`: `--cleanup=verbatim --no-status -t expect -a`) at `src/command/commit.rs:3890-3895`, and `CS-22a` passes `"template"` as `$2` to `.libra/hooks/prepare-commit-msg`. Still missing on `bf950be`: Comment #1 (`TC-1001`, `t7505#7` `commit -t "$(git rev-parse --git-dir)/template"` under default cleanup with `prepare-commit-msg` rewriting the subject while the editor leaves it unchanged) fails because `.git/hooks` execution, `GIT_EDITOR`, and safe rename-in-place were deferred (`DEFER-CS-01`, handled by `CSN-06`), and no integration test verifies the combined `-t` + `prepare-commit-msg` + unchanged-editor + `template_is_untouched` (`CSN-05`) behavior.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-1001`, `t/t7505-prepare-commit-msg-hook.sh#7`, `with hook (-t)`): `commit -t "$(git rev-parse --git-dir)/template"` without `--cleanup=verbatim` requires `prepare-commit-msg` (under `.git/hooks` / `core.hooksPath`, `DEFER-CS-01`, with `GIT_EDITOR` and safe `$1` rewrite from `CSN-06`) to rewrite the template subject to `"template"` so the commit succeeds when the editor makes no further edits, while keeping untouched-template abort (`CSN-05`) and `--cleanup=verbatim` (`TC-1000`) intact.
- **目标文件与锚点**：
  - `src/command/commit.rs:3761-3905,4977-5040`
  - `tests/command/commit_editor_test.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
- **实施步骤**：
  1. Verify `src/command/commit.rs:3761-3897` with `CSN-05` and `CSN-06` in place: ensure `prepare-commit-msg <msg_file> template` runs BEFORE opening the editor, passes `GIT_EDITOR`, preserves `prepare_modified` when the hook changes `$1`, and when `template_is_untouched` runs after the editor it compares against the ORIGINAL pre-hook template (so if the hook rewrote `"template line"` -> `"template"` and the editor left `"template"` unchanged, it commits `"template"`, whereas if neither hook nor editor changed it beyond whitespace/`Signed-off-by:`, it aborts with `TemplateUnedited`). Also verify `commit -t` without an editor (e.g. `GIT_EDITOR=:`) behaves identically to Git `t7505#7`.
  2. Verify `rev-parse --git-dir` + template path resolution in `commit -t <path>` (including paths inside `.libra/` or `.git/`) works cleanly without false path-guard rejections.
  3. Add end-to-end integration tests in `tests/command/commit_editor_test.rs` replicating both `t/t7502-commit-porcelain.sh#31` (`TC-1000`) and `t/t7505-prepare-commit-msg-hook.sh#7` (`TC-1001`: `.git/hooks/prepare-commit-msg` and `.libra/hooks/prepare-commit-msg` rewriting template subject to `template` under default cleanup with no-op editor, plus negative control without hook aborting with `LBR-REPO-003`) on SQLite and pure-Redb.
  4. Sync `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra commit -t <template>` (default cleanup, without `--cleanup=verbatim`) with a `prepare-commit-msg` hook installed in `.git/hooks/prepare-commit-msg` (or `core.hooksPath` / `.libra/hooks/prepare-commit-msg`) that rewrites the subject to `"template"` while the editor makes no further edits succeeds and records subject `"template"`, closing Comment #1 (`TC-1001`, `t/t7505-prepare-commit-msg-hook.sh#7`).
  - [x] AC2: `libra commit --cleanup=verbatim --no-status -t expect -a` with an unchanged editor commits `expect` byte-for-byte (Body `TC-1000`, `t/t7502-commit-porcelain.sh#31`).
  - [x] AC3: Without a rewriting `prepare-commit-msg` hook and without `--cleanup=verbatim`/`--no-edit`/`--allow-empty-message`, `libra commit -t <template>` where the editor leaves the template unchanged (or only appends whitespace/`Signed-off-by:`, per `CSN-05`) still aborts with `LBR-REPO-003` (`aborting commit; you did not edit the message`).
  - [x] AC4: When `prepare-commit-msg` receives `$2 == "template"` and rewrites `$1` (including via `mv "$1.tmp" "$1"` and checking `GIT_EDITOR`), `template_is_untouched` compares the post-editor cleaned message against the original pre-hook cleaned template (matching Git's `template_untouched()`), so hook-rewritten templates never falsely trigger `TemplateUnedited`.
  - [x] AC5: All tests pass on SQLite and pure-Redb, and `docs/commands/commit.md`, `docs/commands/zh-CN/commit.md`, `docs/development/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_editor_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_editor_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --test compat_libra_hooks_lifecycle --no-tests=fail`

### [CSN-13] Issue #982: Complete #982: column-0 scissors, explicit `-F` truncation, `MERGE_MSG`/`SQUASH_MSG` cut-line block, and `core.commentChar` in `merge.rs`

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CSN-06`
- **基线现状（`bf950be`）**：Partially landed: `CS-14a` landed editor-mode scissors insertion/truncation in `src/command/commit.rs`, explicitly scoping out `src/command/merge.rs`. Still broken/missing on `bf950be`: (1) `src/command/commit.rs:4240-4246` (`truncate_at_scissors_with_comment_char`) calls `line.trim_start()`, falsely truncating indented `  # ------------------------ >8 ------------------------` lines (Comment #1 `TC-1843`); (2) `src/command/commit.rs:3861-3865` and `src/command/merge.rs:3858-3864` downgrade explicit `--cleanup=scissors` to `Whitespace` whenever no editor opens, breaking Body AC#1 (`commit -F --cleanup=scissors`) and Comment #1 `TC-1843` (`merge --cleanup=scissors -F`); (3) `src/command/merge/output.rs:252-333` and `src/command/merge.rs:5035,10979` never insert the scissors cut-line block above `# Conflicts:` in `MERGE_MSG`/`SQUASH_MSG` when `commit.cleanup=scissors` and `:10979` hardcodes `'#'`; (4) `src/command/merge.rs:3865-3874` (`finalize_merge_message`) hardcodes `line.starts_with('#')` ignoring `core.commentChar` and `.trim()` strips the trailing newline.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC#2 & AC#3 (`TC-1808`, `t/t7600-merge.sh#17`): conflicted `merge` and `merge --squash` with `commit.cleanup=scissors` do not insert the scissors cut-line block above `# Conflicts:` in `MERGE_MSG`/`SQUASH_MSG` (explicitly scoped out of `CS-14a`).
  - Body AC#1 (`commit -F <msg> --cleanup=scissors`): explicit `--cleanup=scissors` without `-e` fails to truncate at the cut line.
  - Comment #1 (`TC-1843`, `t/t7604-merge-custom-message.sh#7`): (1) `--cleanup=scissors` without `-e` on `merge -F` / `commit -F` does not truncate; (2) `truncate_at_scissors_with_comment_char` (`src/command/commit.rs:4241`) uses `line.trim_start()` and falsely truncates indented cut lines; (3) `src/command/merge.rs:3865` hardcodes `'#'` ignoring `core.commentChar` and strips the trailing newline.
- **目标文件与锚点**：
  - `src/command/commit.rs:3856-3867,4235-4280`
  - `src/command/merge.rs:3850-3920,5030-5045,10975-10985`
  - `src/command/merge/output.rs:252-333`
  - `tests/command/commit_editor_test.rs:1419-1560`
  - `tests/command/merge_test/squash.rs`
  - `tests/command/merge_test/message_options.rs`
  - `docs/commands/commit.md`
  - `docs/commands/zh-CN/commit.md`
  - `docs/development/commands/commit.md`
  - `docs/commands/merge.md`
  - `docs/commands/zh-CN/merge.md`
  - `docs/development/commands/merge.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/commit.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/merge.en.md`
- **实施步骤**：
  1. In `src/command/commit.rs:4235-4253` (`truncate_at_scissors_with_comment_char`), remove `line.trim_start()` before `.strip_prefix(comment_char)` so ONLY column-0 scissors markers (`<comment_char> ------------------------ >8 ------------------------`) trigger truncation (matching Git `wt_status_locate_end`).
  2. In `src/command/commit.rs:3856-3866` (`resolve_final_message` and `CommitMessageSettings`), distinguish explicit CLI `--cleanup=scissors` from config `commit.cleanup=scissors`: explicit `--cleanup=scissors` ALWAYS applies `CleanupMode::Scissors` (truncating on `commit -F msg --cleanup=scissors` per Body AC#1 and Comment #1 `TC-1843`), whereas config-only `commit.cleanup=scissors` with no editor (`commit --no-edit` on `MERGE_MSG`/`SQUASH_MSG`) resolves to `CleanupMode::Whitespace` so `t/t7600-merge.sh#17` (`TC-1808`) retains the prepared cut-line + `# Conflicts:` block per pinned Git `6de20f6092`. Reconcile `tests/command/commit_editor_test.rs:1424` AC4 with the explicit-flag vs config-no-edit contract.
  3. In `src/command/merge/output.rs:252-333` and `src/command/merge.rs:5035,10979`, read cascaded `core.commentChar` (replacing hardcoded `'#'` at `merge.rs:10979`) and `commit.cleanup` (SQLite + Redb + `-c` override). When conflicted `merge` or `merge --squash` prepares `MERGE_MSG` / `SQUASH_MSG` under `scissors` cleanup, insert the exact 4-line Git scissors header (`<cc> ------------------------ >8 ------------------------\n<cc> Do not modify or remove the line above.\n<cc> Everything below it will be ignored.\n<cc>\n`) directly above `<cc> Conflicts:\n<cc>\t<path>`.
  4. In `src/command/merge.rs:3853-3880` (`finalize_merge_message`), make it accept `comment_char: char` and `cleanup_is_explicit: bool` (reading `core.commentChar` and `commit.cleanup` fallback), route all cleanup modes through `cleanup_commit_message_with_comment_char` (applying `CleanupMode::Scissors` on explicit `--cleanup=scissors` even without `-e`, and honoring `core.commentChar` instead of hardcoded `'#'`), and preserve a single trailing `\n` on non-empty messages matching Git `test_cmp`.
  5. Add unit & integration tests in `tests/command/commit_editor_test.rs`, `tests/command/merge_test/squash.rs`, and `tests/command/merge_test/message_options.rs` covering Body AC#1 (`commit -F --cleanup=scissors`), Body AC#2-#4 (`TC-1808` / `t7600#17` conflicted `merge --squash` + `commit.cleanup=scissors` + `commit --no-edit -a` and custom `core.commentChar`), and Comment #1 (`TC-1843` / `t7604#7`: indented cut-line preserved, column-0 cut-line truncated in `commit -F`, `merge -F`, `merge -e -F`, trailing newline preserved) on SQLite and pure-Redb.
  6. Sync `docs/commands/{commit,merge}.md`, `docs/commands/zh-CN/{commit,merge}.md`, `docs/development/commands/{commit,merge}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{commit,merge}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `truncate_at_scissors_with_comment_char` (`src/command/commit.rs:4235-4253`) matches the scissors cut line ONLY at column 0 (`<comment_char> ------------------------ >8 ------------------------`, matching Git `wt_status_locate_end`), preserving indented lines like `  # ------------------------ >8 ------------------------` as ordinary commit content (`TC-1843`, `t/t7604-merge-custom-message.sh#7`).
  - [x] AC2: Explicit `--cleanup=scissors` truncates at the column-0 cut line (honoring `core.commentChar`) across `libra commit -F <msg> --cleanup=scissors` (Body AC#1), `libra merge --cleanup=scissors -F <msg> <branch>` (Comment #1 `TC-1843`), and `libra merge --cleanup=scissors -e -F <msg> <branch>` (Comment #1 `TC-1843`), and preserves a trailing newline on the cleaned message.
  - [x] AC3: Conflicted `libra merge` and `libra merge --squash` with `commit.cleanup=scissors` insert the Git scissors cut-line block (`<cc> ------------------------ >8 ------------------------\n<cc> Do not modify or remove the line above.\n<cc> Everything below it will be ignored.\n<cc>\n`) immediately above `<cc> Conflicts:\n<cc>\t<path>` in `MERGE_MSG` / `SQUASH_MSG`, honoring `core.commentChar` (Body AC#2 & AC#4).
  - [x] AC4: Following a conflicted `merge --squash` with `commit.cleanup=scissors`, `libra commit --no-edit -a` (no explicit `--cleanup` flag and no editor) preserves the prepared `SQUASH_MSG` cut-line + `# Conflicts:` block byte-for-byte, matching pinned Git `6de20f6092` `t/t7600-merge.sh#17` (`TC-1808`, Body AC#3).
  - [x] AC5: `finalize_merge_message` (`src/command/merge.rs:3853-3880`) honors `core.commentChar` (never hardcoding `'#'`), respects `commit.cleanup` config when CLI `--cleanup` is omitted, and preserves the final trailing `\n`; all tests pass on SQLite and pure-Redb.
  - [x] AC6: `docs/commands/{commit,merge}.md`, `docs/commands/zh-CN/{commit,merge}.md`, `docs/development/commands/{commit,merge}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{commit,merge}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::commit_editor_test::/) or test(/^command::merge_test::squash::/) or test(/^command::merge_test::message_options::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::commit_editor_test::/) or test(/^command::merge_test::squash::/) or test(/^command::merge_test::message_options::/)' --no-tests=fail`

### [CSN-14] Issue #988: Complete #988 (`DEFER-PM-08`): `for-each-ref` notes visibility, `--ref` expansion & tree-ish/reflog resolution, and binary `-C` notes

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partially landed: `PM-08`/`PM-34` landed `core.notesRef` cascade and `GIT_NOTES_REF`, `CO-02` (`issues/557.md`) landed global `-c` overrides consumed by `read_cascaded_config_value_strict`, and `LG-21` (`issues/478.md`) added `notes add/append -C/-c`. Still missing on `bf950be`: (1) `src/command/for_each_ref.rs:343-425` never lists `refs/notes/*` (Body Expected #4, `DEFER-PM-08`); (2) `crates/libra-core/src/internal/notes.rs:592-601` (`normalize_notes_ref`) rejects `--ref=refs/heads/main` instead of expanding to `refs/notes/refs/heads/main` (Comment #1 `TC-2062`, `DEFER-PM-08`); (3) `src/command/notes.rs:270-300` and `crates/libra-core/src/internal/notes.rs` have no tree-ish/reflog resolution (`commits^{tree}`, `commits@{1}`) or notes commit/tree materialization (Comment #1 `TC-2059`); (4) `src/command/notes.rs:708-721` (`reused_blob_text`) and `crates/libra-core/src/internal/notes.rs:1047` (`show`) call `String::from_utf8_lossy`, corrupting binary blobs in `notes add -C` / `notes show` (Comment #1 `TC-2063`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected #4 (`DEFER-PM-08`): notes created under `refs/notes/x` do not appear in `libra for-each-ref` because Libra stores notes only in the SQLite/Redb `notes` table without exposing `refs/notes/*` refs.
  - Comment #1 `TC-2059` (`t/t3301-notes.sh#12`): `notes --ref commits^{tree} show` and `commits@{1}` treat tree-ish/reflog specs as literal ref names instead of resolving them to a notes tree-ish/history snapshot.
  - Comment #1 `TC-2062` (`t/t3301-notes.sh#120`, `DEFER-PM-08`): `notes --ref=refs/heads/main get-ref` is rejected instead of expanding non-`refs/notes/` prefixes to `refs/notes/refs/heads/main`.
  - Comment #1 `TC-2063` (`t/t3307-notes-man.sh#3`): `src/command/notes.rs:720` (`reused_blob_text`) and `crates/libra-core/src/internal/notes.rs:1047` (`show`) call `String::from_utf8_lossy`, corrupting raw binary bytes in `notes add -C <blob>` / `notes show`.
- **目标文件与锚点**：
  - `crates/libra-core/src/internal/notes.rs:588-615,870-1055`
  - `src/command/notes.rs:266-315,380-470,708-760`
  - `src/command/for_each_ref.rs:340-430`
  - `crates/libra-core/src/storage/git_store.rs:1758-1805`
  - `crates/libra-core/src/storage/sqlite/git_store.rs`
  - `crates/libra-core/src/storage/redb/git_store.rs`
  - `tests/command/notes_test.rs`
  - `tests/command/for_each_ref_test.rs`
  - `docs/commands/notes.md`
  - `docs/commands/zh-CN/notes.md`
  - `docs/development/commands/notes.md`
  - `docs/commands/for-each-ref.md`
  - `docs/commands/zh-CN/for-each-ref.md`
  - `docs/development/commands/for-each-ref.md`
  - `COMPATIBILITY.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/notes.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/for-each-ref.en.md`
- **实施步骤**：
  1. In `crates/libra-core/src/internal/notes.rs:588-610` (`normalize_notes_ref`), align with Git's `expand_notes_ref` (`notes.c`): if `raw` already starts with `refs/notes/`, keep it; if `raw` starts with `notes/`, prepend `refs/`; otherwise prepend `refs/notes/` (so `--ref=refs/heads/main` expands to `refs/notes/refs/heads/main` and `--ref=review` expands to `refs/notes/review`; reject empty/invalid ref syntax cleanly). Keep `GIT_NOTES_REF` and `core.notesRef` exact-value rules consistent with Git.
  2. Materialize Git-compatible notes tree + commit snapshots on every `notes` write (`add`, `append`, `edit`, `copy`, `remove`, `prune`, `merge`) in `crates/libra-core/src/internal/notes.rs` (building a sorted tree of `<target_oid> -> <note_blob_oid>` and a parent-chained commit object + reflog entry per `refs/notes/<ns>`, persisted identically for SQLite and Redb via `GitStore` / `reference` or `notes_refs` metadata without breaking existing SQLite/Redb `notes` table rows). Update `src/command/for_each_ref.rs:340-425` (and `show-ref` if needed) to enumerate distinct `refs/notes/*` namespaces (both SQLite and Redb `list_all_notes()` / notes tip commits) when `show_all` or patterns match `refs/notes/`, ensuring `for-each-ref --format='%(refname)'` emits `refs/notes/x` with its real commit OID.
  3. In `src/command/notes.rs:270-310` and `crates/libra-core/src/internal/notes.rs:942-1050`, support read-only tree-ish and reflog expressions on `--ref` for `show` and `list`: when `--ref` contains revision/peel syntax (`^{tree}`, `@{<n>}`, `~`, `^`) or resolves to an existing tree-ish/commit object (after trying `refs/notes/<spec>` and `<spec>`), resolve it to a `Tree` object and look up `<target_oid>` (supporting flat and Git fanout `xx/yy...` tree paths) to return the note blob OID and raw bytes. Reject write subcommands (`add`/`remove`/etc.) cleanly when `--ref` is a non-ref tree-ish.
  4. Fix binary note preservation end-to-end (`TC-2063`): add byte-preserving `notes::add_bytes` / `notes::show_bytes` in `crates/libra-core/src/internal/notes.rs` (avoiding `String::from_utf8_lossy` at `:1047` and `Blob::from_content(&str)` at `:876`), update `src/command/notes.rs:708-755` (`reused_blob_bytes` + `build_note_content_bytes` reading raw bytes for `-C <blob>` and `-F <file>`), and write raw bytes directly to stdout in `NotesSubcommand::Show` when not in JSON mode (keeping lossy/UTF-8 representation only for JSON envelope serialization).
  5. Add integration tests in `tests/command/notes_test.rs` and `tests/command/for_each_ref_test.rs` covering: Body Expected #4 (`for-each-ref` listing `refs/notes/x`, `verify_notes x|y|z`), `TC-2062` (`notes --ref=refs/heads/main get-ref` -> `refs/notes/refs/heads/main`), `TC-2059` (`notes --ref commits^{tree} show` and `notes --ref commits@{1} show`), and `TC-2063` (binary PNG/non-UTF-8 blob via `notes --ref=logo add -C <blob>` -> `copy` -> `show` byte-for-byte identical) on SQLite and pure-Redb.
  6. Sync `docs/commands/{notes,for-each-ref}.md`, `docs/commands/zh-CN/{notes,for-each-ref}.md`, `docs/development/commands/{notes,for-each-ref}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{notes,for-each-ref}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra notes --ref=refs/heads/main get-ref` outputs `refs/notes/refs/heads/main` (expanding any `--ref` value not starting with `refs/notes/` to `refs/notes/<raw>`, matching Git's `expand_notes_ref` for `TC-2062` / `t/t3301-notes.sh#120`), while `core.notesRef` / `GIT_NOTES_REF` / `-c core.notesRef=...` precedence continues to work on SQLite and pure-Redb.
  - [x] AC2: Notes written under any `refs/notes/<ns>` materialize a Git-compatible notes tree/commit ref (with reflog history on updates) and appear in `libra for-each-ref` (including `for-each-ref --format='%(refname)'` and `for-each-ref refs/notes/`) on both SQLite and pure-Redb (Body Expected #4, `DEFER-PM-08`).
  - [x] AC3: Read-only `libra notes --ref <tree-ish> show` and `list` resolve tree-ish and reflog expressions such as `commits^{tree}` and `commits@{1}` (reading notes entries from the resolved notes tree / historical reflog commit, including fanout trees), closing Comment #1 `TC-2059` (`t/t3301-notes.sh#12`).
  - [x] AC4: `libra notes --ref=logo add -C <binary-blob>` stores the exact raw binary bytes without UTF-8 lossy replacement, `libra notes --ref=logo copy` preserves exact blob bytes, and `libra notes --ref=logo show` emits byte-exact raw bytes to stdout (matching `test_cmp` for `TC-2063` / `t/t3307-notes-man.sh#3`).
  - [x] AC5: `t/t3310-notes-merge-manual-resolve.sh` per-namespace `verify_notes x|y|z` (`libra -c core.notesRef=refs/notes/x notes list`, `for-each-ref`, `log --notes`) passes identically on SQLite and pure-Redb.
  - [x] AC6: `docs/commands/{notes,for-each-ref}.md`, `docs/commands/zh-CN/{notes,for-each-ref}.md`, `docs/development/commands/{notes,for-each-ref}.md`, `COMPATIBILITY.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{notes,for-each-ref}.en.md` are synced.
- **验证命令**：
  - `source .env.test && cargo nextest run -p libra --test command_test -E 'test(/^command::notes_test::/) or test(/^command::for_each_ref_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra --no-default-features --features storage-redb --test command_test -E 'test(/^command::notes_test::/) or test(/^command::for_each_ref_test::/)' --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra-core --lib internal::notes:: --no-tests=fail`
  - `source .env.test && cargo nextest run -p libra-core --no-default-features --features storage-redb --lib internal::notes:: --no-tests=fail`
