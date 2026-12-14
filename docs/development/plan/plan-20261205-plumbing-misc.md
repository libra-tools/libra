# Plumbing (cat-file, rev-list, rev-parse, update-index, ls-files, read-tree, repack, check-ignore, fsck, var) — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（13 个）：`#479`、`#537`、`#538`、`#539`、`#540`、`#542`、`#543`、`#674`、`#839`、`#947`、`#995`、`#1035`、`#1046`。
> **当前状态（2026-12-08 Wave AG）**：**13/13 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

All 13 open plumbing-misc issues (#479, #537, #538, #539, #540, #542, #543, #674, #839, #947, #995, #1035, #1046) were audited directly against `/mnt/data/libra` (`main@bf950be`) and `plm.json`. Exactly 1 card (`PLM-13` / #1046) has 100% of its production code already landed (`I1046-01/02/03/05/06`) and is classified as `verify_and_test` (`I1046-04` dual-track adapter + `midx_layout_tc_test.rs`). The remaining 12 cards require concrete `implementation` work across four clusters: (1) immediate surgical fixes & small plumbing surfaces (`PLM-12` check-ignore `quote_c_style` space-quoting bug + `--quiet` fatal wording; `PLM-10` rev-parse `--show-ref-format` dual-backend + `--all`/`--exclude`/`--exclude-hidden`; `PLM-11` `var` `GIT_PAGER`/`core.pager`/`PAGER` precedence + missing vars + usage diagnostic); (2) index/plumbing foundations (`PLM-05` update-index `--assume-unchanged`/`CE_VALID` end-to-end + `--unresolve` + distinct `--really-refresh`; `PLM-01` `mktree`, `index-pack --fix-thin` real delta-base completion, bare `archive :(attr:...)`, `update-ref --stdin` LF C-quoting; `PLM-06` `ls-files --recurse-submodules` diagnostics + TC-3345/TC-3405 + LF-02 clean/grep tests; `PLM-04` rev-parse `--short`/`core.abbrev`/`--abbrev-ref <oid>`/`--sq`/`search_checked`/TC-3170); (3) object/pack/repack/cat-file/rev-list parity (`PLM-02` cat-file deferred atoms/options + `remote-object-info` + bogus-type/CF-11; `PLM-08` repack `--cruft` `.mtimes` + `-b`/`--write-bitmap-index` `.bitmap`; `PLM-03` rev-list `--missing=print-info`, `--unpacked`, `--filter=sparse:oid=`, `t6102` type diagnostics, `--disk-usage`/bitmap & deferred options); and (4) multi-tree/sequencer & downstream diff closeout (`PLM-07` multi-tree `read-tree -m -u` + cherry-pick/revert advice & sequencer persistence; `PLM-09` diff `--word-diff=plain --color`, `diff.<driver>.wordRegex`, `t4074` `--histogram` shifted-group re-diff, and 36-TC #839 closeout). Every card enforces SQLite + pure-Redb (`--no-default-features --features storage-redb,storage-queue`) dual-backend verification and full `COMPATIBILITY.md` / `docs/commands/` / `libra-backend` website docs sync.

- **建议波次顺序**：Wave 1 (Parallel quick wins & foundational plumbing — zero cross-card blockers): PLM-12 (#1035 check-ignore 2-line bugfix), PLM-13 (#1046 fsck MIDX verify_and_test closeout), PLM-10 (#947 rev-parse --show-ref-format/--all/--exclude/--exclude-hidden), PLM-11 (#995 var pager/vars/usage), PLM-05 (#540 update-index --assume-unchanged/--unresolve). Wave 2 (Core plumbing feature extensions & pack/index parity): PLM-01 (#479 mktree/fix-thin/bare archive attr/update-ref LF C-quoting; depends on PLM-05), PLM-04 (#539 rev-parse edge cases & search_checked; depends on PLM-10), PLM-06 (#542 ls-files --recurse-submodules & TC-3345/3405/LF-02; depends on PLM-05), PLM-02 (#537 cat-file deferred atoms/options & remote-object-info), PLM-08 (#674 repack --cruft & -b bitmap index). Wave 3 (Multi-tree/sequencer, advanced rev-list, and downstream diff/t1017 tail closeout): PLM-07 (#543 multi-tree read-tree -m -u & cherry-pick/revert sequencer), PLM-03 (#538 rev-list print-info/unpacked/sparse:oid/t6102/disk-usage/bitmap; depends on PLM-01, PLM-08), PLM-09 (#839 diff word-diff/wordRegex/t4074 histogram & 36-TC verification; depends on PLM-02, PLM-04).

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `PLM-01` | `#479` | `P0` | `implementation` | PLM-05 | `done / locally-accepted` | Complete remaining #479 plumbing parity: mktree, index-pack --fix-thin delta completion, bare-repo archive :(attr:...), and update-ref --stdin LF C-quoting |
| `PLM-02` | `#537` | `P1` | `implementation` | - | `done / locally-accepted` | Implement deferred cat-file atoms/options (%(deltabase), %(objectsize:disk), --textconv/--filters/--path, mailmap, --filter, --unordered, --allow-unknown-type, remote-object-info, bogus-type & CF-11 closeout) |
| `PLM-03` | `#538` | `P1` | `implementation` | PLM-01, PLM-08 | `done / locally-accepted` | Implement remaining rev-list parity: --missing=print-info, --unpacked, --filter=sparse:oid=, t6102 type diagnostics, --disk-usage/bitmap parity, and deferred options (RL-18 closeout) |
| `PLM-04` | `#539` | `P1` | `implementation` | PLM-10 | `done / locally-accepted` | Close rev-parse parity gaps (--short/core.abbrev, --abbrev-ref <oid>, --sq, search_checked error propagation, TC-3170 gitlink contract, and RP-02 audit) |
| `PLM-05` | `#540` | `P0` | `implementation` | - | `done / locally-accepted` | Implement update-index --assume-unchanged/--no-assume-unchanged (CE_VALID end-to-end), distinct --really-refresh, --unresolve, and DEFER-UX-03..09 residuals |
| `PLM-06` | `#542` | `P1` | `implementation` | PLM-05 | `done / locally-accepted` | Close ls-files gaps: --recurse-submodules incompatibility diagnostics, TC-3345/TC-3405 regression fixes, LF-02 clean/grep tests, and LF-09/CLOSE-542 audit |
| `PLM-07` | `#543` | `P1` | `implementation` | - | `done / locally-accepted` | Implement multi-tree read-tree -m -u (2-way/3-way merge) and cherry-pick/revert sequencer diagnostics & persistence (DEFER-RT-01..03/06, RT-05 closeout) |
| `PLM-08` | `#674` | `P1` | `implementation` | - | `done / locally-accepted` | Implement repack --cruft (.mtimes) and -b/--write-bitmap-index (.bitmap) and close #674 (TC-0129, TC-3010, TC-3471) |
| `PLM-09` | `#839` | `P2` | `implementation` | PLM-02, PLM-04 | `done / locally-accepted` | Close remaining #839 downstream parity: diff --word-diff=plain --color, diff.<driver>.wordRegex, t4074 --histogram shifted-group re-diff, and 36-TC verification |
| `PLM-10` | `#947` | `P0` | `implementation` | - | `done / locally-accepted` | Implement rev-parse --show-ref-format (dual-backend) and --all/--exclude/--exclude-hidden (TC-3457/TC-3458) |
| `PLM-11` | `#995` | `P1` | `implementation` | - | `done / locally-accepted` | Complete libra var parity: GIT_PAGER/core.pager/PAGER precedence (DEFER-PM-05), GIT_SHELL_PATH/GIT_CONFIG_*/config -l, and Git usage diagnostic |
| `PLM-12` | `#1035` | `P0` | `implementation` | - | `done / locally-accepted` | Fix check-ignore quote_c_style space-quoting bug (TC-3598 / PM-31) and --quiet fatal wording (TC-3595 / PM-20) |
| `PLM-13` | `#1046` | `P0` | `verify_and_test` | - | `done / locally-accepted` | Deliver I1046-04 dual-track MIDX layout adapter and midx_layout_tc_test.rs to close #1046 (TC-3074/TC-3075) |

## 任务卡明细

### [PLM-01] Issue #479: Complete remaining #479 plumbing parity: mktree, index-pack --fix-thin delta completion, bare-repo archive :(attr:...), and update-ref --stdin LF C-quoting

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `PLM-05`
- **基线现状（`bf950be`）**：Core #479 plumbing fixes landed in Waves F–W (`cat-file -e` exit contract, `ls-tree` flags/format, `update-index` `--refresh`/`--index-info`/`--stdin`/`--chmod`/`--again`/`--skip-worktree`, `symbolic-ref -d`, `update-ref --stdin -z`, `rev-parse :/<text>`/`:<path>`/`--git-path`/no-arg, `write-tree --prefix`, `read-tree` stat raciness + `diff-index` raw `M`, global `--git-dir`). Still missing on `bf950be`: (1) `mktree` command does not exist anywhere in `src/`; (2) `src/command/index_pack.rs:82-121` accepts `--fix-thin` strictly as a no-op (`let _ = fix_thin;`); (3) `crates/libra-core/src/utils/pathspec/mod.rs:163-170` has no `:(attr:...)` magic and `src/command/archive.rs:624-662,1098-1186` does not load bare-repo `info/attributes` or evaluate attr pathspecs; (4) `src/command/update_ref.rs:574-649` (`parse_stdin_command`) splits LF stdin strictly with `split_whitespace()` with no C-style quoting; (5) `update-index --unresolve` and `--assume-unchanged`/`--no-assume-unchanged` remain absent (delivered in PLM-05).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body item 6 / DEFER-01 / DEFER-UX-02: `update-index --unresolve` missing and explicitly deferred (implemented in dependency PLM-05).
  - Body item 6 / DEFER-02 / DEFER-UX-01: `update-index --assume-unchanged` / `--no-assume-unchanged` and distinct `--really-refresh` semantics missing and explicitly deferred (implemented in dependency PLM-05).
  - Body item 14 / COMPATIBILITY.md:304 & docs/development/commands/_compatibility.md:101: `index-pack --stdin --fix-thin` external delta-base completion unsupported (currently accepted only as a no-op).
  - Comment #9 (2026-10-31) / DEFER-I1052-05 / DEFER-AR-13: TC-0142 (`t5004-archive-corner-cases.sh#11`) requires `libra mktree <tree`.
  - Comment #10 (2026-10-31) / DEFER-AR-15: TC-0146 (`t5000-tar-tree.sh#81`) requires bare-repo `--git-dir=bare.git archive -v HEAD ":(attr:files_named_a)"` and bare-repo `info/attributes` resolution.
  - Comment #11 (2026-11-01): LF-mode `update-ref --stdin` C-style quoting for spaced values remains unimplemented (documented residual in `issues/479.md`).
- **目标文件与锚点**：
  - `src/command/mktree.rs`
  - `src/command/mod.rs`
  - `src/cli.rs`
  - `src/command/index_pack.rs:80-160`
  - `crates/libra-core/src/internal/index_pack/mod.rs`
  - `crates/libra-core/src/utils/thin_pack.rs`
  - `crates/libra-core/src/utils/pathspec/mod.rs:137-260`
  - `crates/libra-core/src/utils/attributes.rs:470-530`
  - `src/command/archive.rs:624-665,1098-1190,2930-2975`
  - `src/command/update_ref.rs:570-660`
  - `tests/command/mod.rs`
  - `tests/command/mktree_test.rs`
  - `tests/command/index_pack_stdin_test.rs`
  - `tests/command/archive_test.rs`
  - `tests/command/update_ref_test.rs`
  - `COMPATIBILITY.md:275-305`
  - `docs/commands/mktree.md`
  - `docs/development/commands/_compatibility.md:95-115`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/mktree.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/meta.en.json`
- **实施步骤**：
  1. Create `src/command/mktree.rs` implementing `MktreeArgs` (`-z`, `--missing`, `--batch`, `MKTREE_EXAMPLES`), parsing Git `<mode> SP <type> SP <oid> TAB <name>` records (including C-unquoted names in LF mode via `crate::utils::text::decode_c_quoted`), validating object existence/type unless `--missing`, sorting entries with Git tree-entry ordering (`/` suffix semantics for trees), writing tree objects through `ClientStorage` respecting active `HashKind` (SHA-1/SHA-256), and emitting tree OIDs (looping per empty line under `--batch`).
  2. Register `Commands::Mktree(command::mktree::MktreeArgs)` in `src/cli.rs` (including global hash-kind preflight, write/read-only classification, root `after_help` Command Groups entry) and export `pub mod mktree;` in `src/command/mod.rs`.
  3. Implement real `--fix-thin` thin-pack completion in `src/command/index_pack.rs` (lines 82-121+) and `crates/libra-core/src/internal/index_pack/` (reusing `crates/libra-core/src/utils/thin_pack.rs` and `ClientStorage`): when `--fix-thin` is passed (requiring `--stdin`), detect unresolved external `REF_DELTA` bases during streaming decode, load transitive base objects from local loose/pack storage (fail-closed exit 128 on missing base), append base entries to the pack stream, update the 4-byte pack object count header, recompute the pack checksum trailer, and build the matching `.idx`.
  4. Add `:(attr:...)` pathspec magic parsing (`AttrConstraint::{Set, Unset, Value(String), Unspecified}`) to `crates/libra-core/src/utils/pathspec/mod.rs` and add an attribute-aware matching method; wire `src/command/archive.rs` (`validate_pathspec`, `filter_entries_by_pathspecs_with_dirs`, and attribute source collection) to load bare-repo `<git-dir>/info/attributes` via `util::worktree_info_file_paths` / bare git-dir resolution (alongside tree `.gitattributes`/`.libra_attributes` and global/XDG attributes via `crates/libra-core/src/utils/attributes.rs`), and ensure `clone --bare` preserves/creates `info/` cleanly so bare `--git-dir=bare.git archive -v HEAD ":(attr:...)"` matches TC-0146.
  5. Extend `parse_stdin_command` in `src/command/update_ref.rs:574-649` with a Git-compatible LF tokenizer that unquotes double-quoted C-style arguments (`"..."` via `decode_c_quoted`) for `ref_name`, `new_value`, and `old_value` while rejecting unclosed/invalid escapes with exit 128 before starting the SQLite/Redb batch transaction.
  6. Add unit and integration tests covering `mktree` (including TC-0142 zip pipeline), `index-pack --stdin --fix-thin` (external REF_DELTA completion + missing-base failure), bare-repo `--git-dir` `archive :(attr:...)` (TC-0146), and `update-ref --stdin` LF C-quoting on both SQLite and pure-Redb backends; update `COMPATIBILITY.md` (rows 275, 276, 295, 304 + new `mktree` row), `docs/commands/{mktree,index-pack,archive,update-ref}.md`, `docs/development/commands/{_compatibility,mktree,index-pack,archive,update-ref}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{mktree,index-pack,archive,update-ref}.en.md` + `meta.en.json`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra mktree` (and `--missing`, `--batch`, `-z`) parses Git ls-tree input lines (`<mode> SP <type> SP <object> TAB <file>`), sorts entries in Git tree order, validates OIDs/modes for both SHA-1 and SHA-256 (`core.objectformat`), writes tree objects into `.libra/objects`, and passes the TC-0142 (`t5004-archive-corner-cases.sh#11`) 65536+256 zip archive pipeline with `write-tree --prefix=00/` and `archive -o many.zip <tree>`.
  - [x] AC2: `libra index-pack --stdin --fix-thin` resolves external REF_DELTA/OFS_DELTA bases from the repository object store (loose objects and existing packs), appends the missing base objects into the finalized pack, recalculates the pack trailer checksum, writes a valid matching `.idx` passing `verify-pack`, and rejects unresolvable external bases fail-closed (exit 128).
  - [x] AC3: `libra --git-dir=bare.git archive -v HEAD ":(attr:files_named_a)"` resolves `:(attr:...)` pathspec magic against both tree attributes and bare-repo `info/attributes` (and `core.attributesFile`/XDG attributes), emitting `a/` and `a/a` on stderr and matching TC-0146 (`t5000-tar-tree.sh#81`).
  - [x] AC4: LF-mode `libra update-ref --stdin` parses Git C-style double-quoted tokens (e.g. `create refs/heads/a ":/fix bug"` and escaped `\n`/`\t`/`\\`/`\"`/`\ooo`), applies the batch in a single SQLite/Redb transaction on both backends, and rejects malformed quotes with exit 128 leaving refs untouched.
  - [x] AC5: With PLM-05 landed, `update-index --unresolve` and `update-index --assume-unchanged`/`--no-assume-unchanged` (with distinct `--really-refresh`) satisfy #479 body items 6/DEFER-01/DEFER-02 end-to-end.
  - [x] AC6: New command `mktree` satisfies all CLI/doc compat guards (`compat_matrix_alignment`, `compat_help_examples_banner`, `compat_command_docs_examples_section`), and `COMPATIBILITY.md`, `docs/commands/`, `docs/development/commands/`, and `../libra-backend/apps/tanstack-app/content/docs/commands/` are synced with zero stale no-op/deferral notes.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::(mktree_test|index_pack_stdin_test|archive_test|update_ref_test|plumbing_exit_contract_test)::/) '`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::(mktree_test|index_pack_stdin_test|archive_test|update_ref_test|plumbing_exit_contract_test)::/)'`
  - `cargo nextest run --no-tests=fail --test compat_matrix_alignment --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo nextest run --no-tests=fail --lib -E 'test(=cli::tests::root_after_help_lists_every_visible_command)'`

### [PLM-02] Issue #537: Implement deferred cat-file atoms/options (%(deltabase), %(objectsize:disk), --textconv/--filters/--path, mailmap, --filter, --unordered, --allow-unknown-type, remote-object-info, bogus-type & CF-11 closeout)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Cards CF-01..CF-10, CS-21a, EC-01, and RV-01 landed on `bf950be` (`<type> <object>`, relative tree paths in cat-file, `-z`/`-Z`, `--no-buffer`, `--follow-symlinks`, `%(objectmode)`/`%(rest)`/`%%`, `--batch-command` validation). However, direct inspection of `src/command/cat_file.rs` confirms: (1) lines 197-285 & 336-355 explicitly reject `--textconv`, `--filters`, `--path`, `--use-mailmap`, `--mailmap`, `--filter`, `--allow-unknown-type`, `--unordered` with `LBR-UNSUPPORTED-001`; (2) line 1863 explicitly rejects `%(deltabase)` and `%(objectsize:disk)` with `LBR-UNSUPPORTED-001`; (3) line 1816 collapses explicit empty `--batch-check=` into the default format (DEFER-CF-04); (4) `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT` is not checked (TC-3237); (5) `parse_batch_command_line` (lines 1126-1175) has no `remote-object-info` or `mailmap` support; (6) line 1525 returns `could not resolve object type` instead of Git's `fatal: invalid object type` for bogus loose headers (TC-3185) and `--batch` skips replace-object lookup (DEFER-CF-07); (7) audit card `CF-11` (post-CF-10 142-TC rerun + TC-3281 disposition) remains pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body / CF-10 / DEFER-CF-02 & DEFER-CF-03: 38 unenumerated single-case option rejections, specifically 8 Git options currently refused with `LBR-UNSUPPORTED-001`: `--textconv`, `--filters`, `--path`, `--use-mailmap`, `--mailmap`, `--filter`, `--allow-unknown-type`, `--unordered`, plus `--batch-all-objects --batch-command` and `batch-command` `mailmap`/`remote-object-info`.
  - Body Summary / CF-11: pending post-CF-10 upstream verification rerun of 142 TCs (111 FAILs in 0.23.49).
  - Comment #55 (2026-11-03) / DEFER-CF-02: TC-3192 (`t8010-cat-file-filters.sh#9`) `git cat-file --textconv --batch`.
  - Comment #55 (2026-11-03) / DEFER-CF-01: TC-3229 & TC-3230 (`t1006-cat-file.sh#204,#205`) `git cat-file --batch-check=%(deltabase)`.
  - Comment #55 (2026-11-03) / DEFER-CF-01: TC-3279 (`t1006-cat-file.sh#252`) `git cat-file --batch-all-objects --batch-check='%(objectname) %(objectsize:disk)'`.
  - Comment #55 (2026-11-03) / DEFER-CF-09: TC-3185 (`t1006-cat-file.sh#221`) `git cat-file --batch <bogus-oid` exiting 0 with `missing` instead of non-zero `fatal: invalid object type`.
  - Comment #55 (2026-11-03) / DEFER-CF-05 & DEFER-CF-06: TC-3236 (`compatObjectFormat` dual-hash round & `version --build-options`) and TC-3237 (`t1006-cat-file.sh#75` `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT=1`).
  - Comment #56 (2026-11-04) / CF-11 / DEFER-CF-09: TC-3281 (`t1006-cat-file.sh#219`) `cat-file -e` on a broken-type loose object in `.git/objects` awaiting recorded maintainer disposition and post-CF-10 rerun.
  - Historical deferrals DEFER-CF-04 (`--batch-check=` explicit empty format vs default), DEFER-CF-07 (`--batch` replace objects / #758), DEFER-CF-08 (clap conflict/usage wording), DEFER-CF-10 (relative tree paths for other shared-resolver callers such as `show`/`ls-tree`).
- **目标文件与锚点**：
  - `src/command/cat_file.rs:195-360,1125-1180,1520-1565,1685-1895`
  - `src/command/verify_pack_decode.rs`
  - `src/command/check_mailmap.rs:120-230`
  - `src/command/diff/compare.rs:793-847`
  - `src/command/rev_list_filter_spec.rs`
  - `src/command/replace.rs`
  - `crates/libra-core/src/utils/storage/local.rs`
  - `crates/libra-core/src/utils/attributes.rs`
  - `tests/command/cat_file_test.rs`
  - `docs/development/plan/issues/537.md`
  - `COMPATIBILITY.md:299`
  - `docs/commands/cat-file.md`
  - `docs/development/commands/cat-file.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/cat-file.en.md`
- **实施步骤**：
  1. Implement on-disk pack metadata helpers in `crates/libra-core/src/utils/storage/local.rs` / `src/command/verify_pack_decode.rs` to return `(disk_size, Option<ObjectHash /* delta_base */>)` for packed objects (resolving both OFS_DELTA offset→OID via pack idx and REF_DELTA base OID) and compressed file length for loose objects; replace the `LBR-UNSUPPORTED-001` rejection at `src/command/cat_file.rs:1863` with real `%(deltabase)` (all-zero OID of active `HashKind` when non-delta) and `%(objectsize:disk)` formatting.
  2. Replace the `LBR-UNSUPPORTED-001` refusals at `src/command/cat_file.rs:197-285,336-355` with real Git behavior: (a) wire `--textconv` (single-object and `--batch`) to reuse `diff.<driver>.textconv` resolution/execution from `src/command/diff/compare.rs` + `crates/libra-core/src/utils/attributes.rs` (honouring `--path=<path>` override or `<rev>:<path>` source path); (b) wire `--filters` to apply configured `filter.<driver>.smudge` and attribute EOL conversion using `--path` or `<rev>:<path>`; (c) wire `--use-mailmap`/`--mailmap` to rewrite commit/tag headers via `src/command/check_mailmap.rs::{load_mailmap_from, map_identity}`; (d) wire `--filter=<spec>` to reuse `src/command/rev_list_filter_spec.rs`; (e) wire `--unordered` to stream `--batch-all-objects` in pack-index + loose fanout order without sorting; (f) wire `--allow-unknown-type` so `-t`/`-s` read raw loose headers even when type is unknown (e.g. `bogus`).
  3. Fix batch edge cases in `src/command/cat_file.rs`: distinguish explicit empty `--batch-check=` (`Some("")`) from omitted default format (DEFER-CF-04); honour `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT=1` by skipping final buffer flush on EOF when `--buffer` is active (DEFER-CF-06 / TC-3237); consult `src/command/replace.rs` in batch/single-object paths unless `--no-replace-objects` (DEFER-CF-07); map invalid loose object header types in `--batch` to stderr `fatal: invalid object type` with non-zero exit (TC-3185 / DEFER-CF-09).
  4. Extend `--batch-command` (`src/command/cat_file.rs:1126-1175,1685-1770`) to support `remote-object-info` (querying local/remote object metadata via configured remote/promisor protocol) and `--batch-all-objects --batch-command` validation; align relative tree-path resolution in shared resolver callers (`show`/`ls-tree`, DEFER-CF-10) and clap conflict/usage wording (DEFER-CF-08).
  5. Record explicit maintainer disposition and dual-track verification for `CF-11` (142 TCs), `TC-3281` (`.git/objects` vs `.libra/objects` layout, comment #56), and `TC-3236` (`compatObjectFormat` dual-hash non-goal, DEFER-CF-05) in `docs/development/plan/issues/537.md`, `COMPATIBILITY.md:299`, `docs/commands/cat-file.md`, `docs/development/commands/cat-file.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/cat-file.en.md`.
  6. Add comprehensive integration tests in `tests/command/cat_file_test.rs` covering `%(deltabase)`, `%(objectsize:disk)`, `--textconv`/`--filters`/`--path`, `--use-mailmap`, `--filter`, `--unordered`, `--allow-unknown-type`, `--batch-check=`, `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT=1`, replace objects, bogus loose type `-e`/`--batch`, and `remote-object-info` across SQLite and pure-Redb.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `cat-file --batch-check='%(deltabase)'` prints the all-zero OID for non-delta loose/packed objects and the actual base OID for packed OFS_DELTA/REF_DELTA objects (TC-3229/TC-3230); `--batch-all-objects --batch-check='%(objectname) %(objectsize:disk)'` prints the true on-disk loose or packed entry byte size (TC-3279).
  - [x] AC2: `cat-file --textconv` (single-object and `--batch`), `--filters`, and `--path=<path>` apply Git `diff.<driver>.textconv` / `filter.<driver>.smudge` / EOL conversions using resolved attributes and config, passing TC-3192 (`t8010-cat-file-filters.sh#9`).
  - [x] AC3: `cat-file --use-mailmap`/`--mailmap` rewrites commit/tag author/committer/tagger identities via `check_mailmap`; `--filter=<spec>` filters batch output via `rev_list_filter_spec`; `--unordered` emits `--batch-all-objects` in pack/loose discovery order; `--allow-unknown-type` allows `-t`/`-s` on bogus-type loose objects; `--batch-check=` (explicit empty string) emits empty lines rather than the default format; `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT=1` suppresses exit flush (TC-3237).
  - [x] AC4: `cat-file --batch-command` supports `remote-object-info` (for configured promisor/local remotes or structured fetch object-info, unblocking `t1017`) and `mailmap` options, and `--batch-all-objects --batch-command` validates/executes per Git rules; `--batch` honours replace objects (`replace` store) unless `--no-replace-objects`.
  - [x] AC5: `cat-file --batch` on a bogus-type loose object in `.libra/objects` fails with exit 128/non-zero and stderr `fatal: invalid object type` (TC-3185), while `cat-file -e` returns exit 0 on existing bogus-type loose objects in `.libra/objects`; TC-3281 (`t1006#219` `.git/objects` layout) and TC-3236 (`compatObjectFormat` non-goal) have explicit, verified dispositions recorded in `issues/537.md` `CF-11` and `COMPATIBILITY.md:299`.
  - [x] AC6: Shared resolver relative tree paths (`./`/`../`) work consistently across `show`/`ls-tree`/`cat-file` (DEFER-CF-10), and all `cat_file` unit + integration tests pass on both SQLite and pure-Redb backends with docs synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::cat_file_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::cat_file_test::/)'`
  - `cargo nextest run --no-tests=fail --lib -E 'test(/^command::cat_file::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --lib -E 'test(/^command::cat_file::/)'`

### [PLM-03] Issue #538: Implement remaining rev-list parity: --missing=print-info, --unpacked, --filter=sparse:oid=, t6102 type diagnostics, --disk-usage/bitmap parity, and deferred options (RL-18 closeout)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `PLM-01`, `PLM-08`
- **基线现状（`bf950be`）**：Cards RL-01..RL-17, RL-19, RL-20, PM-03, PM-33, and LG-23 landed on `bf950be` (`--filter=blob:none|blob:limit|tree:<d>|object:type|combine`, `--filter-provided-objects`, `--no-object-names`/`--object-names`, `--exclude`, `--exclude-hidden`, `--full-history`, `--ancestry-path`, `--indexed-objects`, `--in-commit-order`, `--header`, `-z`, `--cherry*`, `--missing=error|allow-any|print|allow-promisor`). Still missing on `bf950be`: (1) `MissingAction` (`src/command/rev_list.rs:98-108`) lacks `PrintInfo` (`--missing=print-info`); (2) `src/command/rev_list.rs:743-746` refuses `--unpacked` with `LBR-UNSUPPORTED-001`; (3) `src/command/rev_list_filter_spec.rs:282-288` refuses `--filter=sparse:oid=` with `LBR-UNSUPPORTED-001`; (4) `src/command/rev_list_objects.rs` lacks `t6102` `'is not a blob/tree/commit/tag'` type-mismatch diagnostics; (5) `src/command/rev_list.rs:517,533-606,820-835` defaults `--disk-usage` (no `=`) to `"human"` instead of raw bytes, has `human_bytes` formatting mismatch vs Git (`t6115#15`), and `--use-bitmap-index` is a no-op with no `.bitmap` reader; (6) `--filter-print-omitted`, `--stdin`, `--topo-order`, `--graph`, `--pretty`/`--format`, `--end-of-options`, default TREESAME simplification (DEFER-RL-03), `refs/hidden/*`/`refs/namespaces/*` (DEFER-RL-08), and `RL-18` remain open.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 4 & Comment #4 / Comment #10 TC-3490, TC-3491 (`t6022#35,#47`): `--missing=print-info` (LF and `-z`) explicitly out of scope in PM-03.
  - Body ('Plus 9 additional single-case option rejections') / DEFER-RL-06: `--filter-print-omitted`, `--pretty`/`--format`, `--stdin`, `--bisect*`, `--graph`, `--topo-order`, `--end-of-options`, etc. remain unimplemented or refused.
  - Comment #10 TC-3465 (`t6000-rev-list-misc.sh#18`) / RL-20 / DEFER-RL-04: `--unpacked` currently refused with `LBR-UNSUPPORTED-001` instead of implemented.
  - Comment #10 TC-3508 (`t6113-rev-list-bitmap-filters.sh#2`) / RL-12 / DEFER-RL-05: `--filter=sparse:oid=<blob>` currently refused with `LBR-UNSUPPORTED-001` instead of implemented.
  - Comment #10 TC-3494/3495/3497/3499/3501/3503/3505 (`t6102-rev-list-unexpected-objects.sh`) / DEFER-RL-02: `'is not a blob/tree'` type-mismatch diagnostics in `--objects` traversal deferred.
  - Comment #10 TC-3520 & TC-3521 (`t6115-rev-list-du.sh#15,#16`) / DEFER-RL-01: `--disk-usage=human` size/format divergence and `--use-bitmap-index` bitmap acceleration deferred.
  - Historical deferrals & pending audit: `RL-18` (72-TC external rerun audit), `DEFER-RL-03` (default history simplification without `--full-history`), `DEFER-RL-08` (`refs/hidden/*` and `refs/namespaces/*` ref setup in `t6021`).
- **目标文件与锚点**：
  - `src/command/rev_list.rs:96-115,260-290,515-610,740-845,1240-1335`
  - `src/command/rev_list_filter_spec.rs:275-295`
  - `src/command/rev_list_objects.rs`
  - `src/command/rev_list_output.rs:590-805`
  - `src/command/rev_list_filter.rs:540-620`
  - `src/command/rev_list_input.rs`
  - `src/command/rev_list_spec.rs`
  - `src/command/rev_list_tests.rs`
  - `tests/command/rev_list_rl538_test.rs`
  - `docs/development/plan/issues/538.md`
  - `COMPATIBILITY.md:251`
  - `docs/commands/rev-list.md`
  - `docs/development/commands/rev-list.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/rev-list.en.md`
- **实施步骤**：
  1. Add `MissingAction::PrintInfo` (`--missing=print-info`) to `src/command/rev_list.rs:96-110,1242-1335` and `src/command/rev_list_output.rs:600-798`: record `(oid, Option<path>, Option<expected_type>)` during object walk and render `?<oid> [path=<quoted-or-raw>] [type=<type>]` in both LF and `-z` modes (TC-3490/3491).
  2. Implement `--unpacked` in `src/command/rev_list.rs:285,743` and `src/command/rev_list_objects.rs`: remove the `LBR-UNSUPPORTED-001` refusal, collect the set of packed OIDs from local `.idx` files (`pack_dir`), and suppress packed objects from `--objects`/commit emission when `--unpacked` is active (TC-3465).
  3. Implement `--filter=sparse:oid=<blob>` in `src/command/rev_list_filter_spec.rs:282` and `src/command/rev_list_objects.rs`: load the referenced blob (validating it is a blob and respecting walk byte limits), compile its gitignore/sparse-checkout pattern lines, and prune trees/blobs that fail the sparse predicate (TC-3508).
  4. Add `t6102` expected-type verification to `src/command/rev_list_objects.rs`: when a tree entry declares mode `040000` (tree) or `100644`/`100755`/`120000` (blob), or a commit references a tree/parent or tag declares target type, check the actual loaded object type and emit Git's `<oid> is not a <expected-type>` error (failing with non-zero exit) instead of silently skipping or generic parse failure (TC-3494..3505).
  5. Fix `--disk-usage` in `src/command/rev_list.rs:517,533-606,820-836`: make bare `--disk-usage` default to raw byte count (keeping `--disk-usage=human`), align `human_bytes` with Git's `strbuf_humanise_bytes` (`<N> bytes` / `KiB` / `MiB` / `GiB`), ensure `--objects` + `--filter` + `--unpacked` apply consistently to the counted object set, and wire `--use-bitmap-index` to read `.bitmap` reachability/size bitmaps generated by PLM-08 when valid (falling back cleanly to standard walk when absent) (TC-3520/3521).
  6. Implement the remaining `DEFER-RL-03`/`DEFER-RL-06`/`DEFER-RL-08` gaps in `src/command/rev_list.rs`, `src/command/rev_list_filter.rs`, `src/command/rev_list_spec.rs`, and `src/command/rev_list_input.rs`: `--filter-print-omitted` (`~<oid>` lines), `--stdin` (reading rev specs + `--` paths from stdin), `--topo-order`, `--graph`, `--pretty`/`--format` (reusing `crates/libra-core/src/internal/log/formatter.rs`), `--end-of-options`, default TREESAME history simplification when pathspecs are present without `--full-history`, and `refs/hidden/*` / `refs/namespaces/*` handling across SQLite & Redb ref stores.
  7. Add targeted unit/integration tests in `src/command/rev_list_tests.rs` and `tests/command/rev_list_rl538_test.rs`, complete `RL-18` 72-TC rerun audit in `docs/development/plan/issues/538.md`, and sync `COMPATIBILITY.md:251`, `docs/commands/rev-list.md`, `docs/development/commands/rev-list.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/rev-list.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `rev-list --objects --missing=print-info` emits Git's `?<oid> [path=<path>] [type=<type>]` records (both LF and `-z` NUL-delimited modes) for missing reachable objects, passing TC-3490 and TC-3491 (`t6022-rev-list-missing.sh#35,#47`).
  - [x] AC2: `rev-list --unpacked` filters output to objects NOT present in any packfile (removing the `LBR-UNSUPPORTED-001` refusal at `src/command/rev_list.rs:743`), passing TC-3465 (`t6000-rev-list-misc.sh#18`).
  - [x] AC3: `rev-list --objects --filter=sparse:oid=<blob>` parses the sparse-checkout pattern blob from the object store and filters tree/blob traversal accordingly (removing the `LBR-UNSUPPORTED-001` refusal at `src/command/rev_list_filter_spec.rs:282`), passing TC-3508 (`t6113-rev-list-bitmap-filters.sh#2`).
  - [x] AC4: `rev-list --objects` validates expected vs actual object types during tree/commit/tag traversal and emits Git's `error: <oid> is not a blob` / `is not a tree` / `is not a commit` / `is not a tag` diagnostics (with non-zero exit), passing TC-3494/3495/3497/3499/3501/3503/3505 (`t6102-rev-list-unexpected-objects.sh`, exercised with `mktree` from PLM-01).
  - [x] AC5: `rev-list --disk-usage` (default raw bytes) and `--disk-usage=human` (`<N> bytes` for `<1024`, `KiB`/`MiB`/`GiB` formatting matching Git `strbuf_humanise_bytes` and exact object size accounting) plus `--use-bitmap-index` (consuming `.bitmap` written by PLM-08 when present, falling back cleanly when absent) pass TC-3520 and TC-3521 (`t6115-rev-list-du.sh#15,#16`).
  - [x] AC6: Remaining deferred `rev-list` options (`--filter-print-omitted`, `--stdin`, `--topo-order`, `--graph`, `--pretty`/`--format`, `--end-of-options`, default TREESAME history simplification without `--full-history`, and `refs/hidden/*` / `refs/namespaces/*` handling in `--exclude-hidden`) are implemented or explicitly verified/classified, `RL-18` 72-TC rerun evidence is recorded, and SQLite + pure-Redb tests and docs are green.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --lib -E 'test(/^command::rev_list/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --lib -E 'test(/^command::rev_list/)'`
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::rev_list_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::rev_list_test::/)'`

### [PLM-04] Issue #539: Close rev-parse parity gaps (--short/core.abbrev, --abbrev-ref <oid>, --sq, search_checked error propagation, TC-3170 gitlink contract, and RP-02 audit)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `PLM-10`
- **基线现状（`bf950be`）**：RP-00, RP-01, PM-05, PM-06, DESC-06, UX-01/02/06/07, I1053-01, I1054-01, RV-01, and RV-02 landed on `bf950be` (unwritten full-length OID abbreviation via `search_checked`, `--show-object-format`, `--git-path`, bare no-arg rev-parse, `:/<text>`, `:<path>`). Direct inspection on `bf950be` confirms remaining gaps: (1) `src/command/rev_parse.rs:68-69,773-779` uses single `Option<String>` (rejects repeatable `--short`) and ignores `core.abbrev` (always defaults to 7); (2) `resolve_abbrev_ref` (`src/command/rev_parse.rs:794-844`) fails on raw OIDs with `not a symbolic ref`; (3) `sq_quote` (`src/command/rev_parse.rs:571`) omits Git's trailing space contract (DEFER-RP-04); (4) `crates/libra-core/src/utils/client_storage.rs:3428,3456` still calls error-swallowing `self.ready_storage()?.search(...)` inside `search_result` instead of `search_checked` (DEFER-RP-06/07); (5) `--all`/`--exclude`/`--exclude-hidden` are missing (delivered in PLM-10); (6) TC-3170 gitlink null sha1 / `rev-parse :submodule` contract and `RP-02` 88-TC rerun audit remain open.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Summary (41 FAIL cases) / DEFER-RP-05 (#947): `--all`, `--exclude`, `--exclude-hidden` unimplemented (implemented in dependency PLM-10).
  - Comment #2 (2026-09-23): TC-3170 `--cacheinfo does not accept gitlink null sha1` (`rev-parse :submodule`), previously treated as unsupported D-class submodule in ADR-RP-01 without explicit closure proof.
  - DEFER-RP-01: `--short=<n>` length clamping `<4` / non-numeric handling / repeatable `--short`, and single-revision error rewriting.
  - DEFER-RP-02: `--abbrev-ref <oid>` handling.
  - DEFER-RP-03: `core.abbrev` config support in `rev-parse --short`.
  - DEFER-RP-04: `--sq` trailing-space parity.
  - DEFER-RP-06 & DEFER-RP-07: `util::resolve_hash_atom_typed` -> `ClientStorage::search_result` error swallowing via `search` instead of `search_checked`.
  - Pending audit card `RP-02` in `issues/539.md`: external libra-testcases 88-TC rerun audit.
- **目标文件与锚点**：
  - `src/command/rev_parse.rs:66-120,425-445,567-585,730-850,1000-1040`
  - `crates/libra-core/src/utils/client_storage.rs:3366-3464`
  - `crates/libra-core/src/utils/util.rs:3399-3462`
  - `src/command/update_index.rs`
  - `tests/command/rev_parse_test.rs`
  - `docs/development/plan/issues/539.md`
  - `COMPATIBILITY.md:250,314`
  - `docs/commands/rev-parse.md`
  - `docs/development/commands/rev-parse.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/rev-parse.en.md`
- **实施步骤**：
  1. Update `RevParseArgs.short` in `src/command/rev_parse.rs:68-69,773-779,1003-1035` to accept repeatable `--short[=<n>]` (last value wins), consult cascaded `core.abbrev` (`auto` / integer / `no` via `ConfigKv` on both SQLite and Redb) when `--short` has no explicit length, clamp explicit values `<4` to 4, reject non-numeric/negative values with Git's exit 128 error, and align single-revision failure diagnostics (DEFER-RP-01, DEFER-RP-03).
  2. Update `resolve_abbrev_ref` in `src/command/rev_parse.rs:794-844` so `--abbrev-ref` on a valid non-symbolic OID/revision matches Git's `t1500`/`t1506` contract (DEFER-RP-02), and fix `sq_quote` / `--sq` output formatting (`src/command/rev_parse.rs:429-434,567-580`) to match Git's trailing space per quoted arg (DEFER-RP-04).
  3. Fix `ClientStorage::search_result` in `crates/libra-core/src/utils/client_storage.rs:3428,3456` to call `self.ready_storage()?.search_checked(...)` so directory or pack-index I/O corruption propagates as `Err(GitError)` instead of being silently swallowed into empty matches in `util::resolve_hash_atom_typed` (DEFER-RP-06 / DEFER-RP-07).
  4. Verify and fix Comment #2 TC-3170 (`--cacheinfo does not accept gitlink null sha1` / `rev-parse :submodule`): ensure `update-index --cacheinfo 160000,<zero-oid>,sub` fails cleanly (exit 128) while valid non-null `160000` index entries resolve through `rev-parse :submodule` via the shared `:<path>` index lookup without requiring submodule worktree materialization, and document the boundary in `COMPATIBILITY.md:250,314`.
  5. Add regression tests in `tests/command/rev_parse_test.rs` and `crates/libra-core/src/utils/util.rs` (including corrupt pack-index `search_result` propagation, `core.abbrev`, repeatable `--short`, `--abbrev-ref <oid>`, `--sq`, and TC-3170 gitlink index cases); record `RP-02` 88-TC rerun audit results in `docs/development/plan/issues/539.md` and sync `COMPATIBILITY.md:250`, `docs/commands/rev-parse.md`, `docs/development/commands/rev-parse.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/rev-parse.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `rev-parse --short=<n>` supports repeatable `--short` (last wins), clamps `<4` to 4 per Git `MINIMUM_ABBREV`, handles non-numeric/invalid values with Git's exit 128 usage diagnostic, reads `core.abbrev` when bare `--short` is passed (honouring `auto`, integer N, `no`), and aligns single-revision error messages (DEFER-RP-01, DEFER-RP-03).
  - [x] AC2: `rev-parse --abbrev-ref <oid>` returns `<oid>` / empty-or-Git-matched behavior when given a raw OID or commit expression (instead of `not a symbolic ref` failure where Git echoes the input or handles non-symbolic refs per `t1500`/`t1506`, DEFER-RP-02).
  - [x] AC3: `rev-parse --sq` matches Git's exact shell-quoting and trailing-space contract (DEFER-RP-04).
  - [x] AC4: `ClientStorage::search_result` (`crates/libra-core/src/utils/client_storage.rs:3428,3456`) calls `search_checked` instead of error-swallowing `search`, surfacing I/O or corrupt pack-index errors deterministically during `resolve_hash_atom_typed` (DEFER-RP-06, DEFER-RP-07).
  - [x] AC5: Comment #2 TC-3170 (`--cacheinfo does not accept gitlink null sha1` / `rev-parse :submodule`) is explicitly aligned: `update-index --cacheinfo 160000,<zero-oid>,<path>` rejects null OIDs with exit 128 (consistent with blob null OID rejection) while `rev-parse :<gitlink-path>` resolves staged 160000 index entries to their recorded OID without requiring submodule checkout, and any intentionally unsupported submodule worktree semantics stay explicitly documented in `COMPATIBILITY.md`.
  - [x] AC6: Combined with PLM-10 (`--all`/`--exclude`/`--exclude-hidden`), `RP-02` 88-TC verification evidence is recorded in `docs/development/plan/issues/539.md`, and all `rev_parse_test` + `util` tests pass on SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::rev_parse_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::rev_parse_test::/)'`
  - `cargo nextest run --no-tests=fail -p libra-core --lib -E 'test(/resolve_hash_atom|search_result|search_checked/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue -p libra-core --lib -E 'test(/resolve_hash_atom|search_result|search_checked/)'`

### [PLM-05] Issue #540: Implement update-index --assume-unchanged/--no-assume-unchanged (CE_VALID end-to-end), distinct --really-refresh, --unresolve, and DEFER-UX-03..09 residuals

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：UX-01..UX-04, UX-06, UX-07, UI-01..UI-03, SW-02, and SW-07 landed on `bf950be` (`--index-info`, `--refresh`, `--skip-worktree`/`--no-skip-worktree`, `--chmod`, 3-arg `--cacheinfo`, mode normalization, `--verbose` on `--cacheinfo`, null-OID refusal, `--again`). Direct inspection on `bf950be` confirms: (1) `src/command/update_index.rs` does NOT expose `--assume-unchanged`, `--no-assume-unchanged`, `--unresolve`, or `-g` (`--again` short flag), and line 134 explicitly documents `--really-refresh` as identical to `--refresh` (`DEFER-02`); (2) `crates/libra-core/src/utils/index_ext.rs:122-141` only has `clear_assume_valid` (no `set_assume_valid`), and `tests/command/update_index_test.rs:1035` asserts `--refresh` clears `assume_valid`; (3) `src/command/ls_files.rs:143` explicitly notes lowercase `CE_VALID` tags are unsupported; (4) `src/command/status.rs`, `src/command/diff_plumbing.rs`, and `src/command/grep.rs` do not honour `CE_VALID` (`assume_valid`); (5) `DEFER-UX-03..09` and `UX-05` remain open.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 6 & Comment #6 (2026-09-23) & Comment #9 (2026-11-01) / DEFER-UX-01 / DEFER-02: `--assume-unchanged` / `--no-assume-unchanged` (TC-1590/TC-1593: `grep --cached` with CE_VALID+SKIP_WORKTREE, `grep` skips worktree with assume-unchanged) and distinct `--really-refresh` semantics.
  - Comment #9 (2026-11-01) / DEFER-UX-02 / DEFER-01: `--unresolve` explicitly deferred / not exposed.
  - Historical deferrals DEFER-UX-03..09: `--again` short `-g`, `--cacheinfo` extended-flag inheritance & higher-stage retention, CWD-relative positional paths, `verify_path` differences, `--index-info` mode whitelist, `--verbose` on `--skip-worktree`, `GIT_ALLOW_NULL_SHA1`.
  - Pending audit card `UX-05` in `issues/540.md`: external libra-testcases 22-TC rerun audit.
- **目标文件与锚点**：
  - `src/command/update_index.rs:75-255`
  - `crates/libra-core/src/utils/index_ext.rs:27-142`
  - `src/command/refresh.rs:460-530`
  - `src/command/ls_files.rs:135-160,710-790`
  - `src/command/grep.rs`
  - `src/command/status.rs`
  - `src/command/diff_plumbing.rs`
  - `tests/command/update_index_test.rs:998-1075`
  - `tests/command/grep_test.rs`
  - `tests/command/ls_files_test.rs`
  - `docs/development/plan/issues/540.md`
  - `COMPATIBILITY.md:275`
  - `docs/commands/update-index.md`
  - `docs/development/commands/update-index.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/update-index.en.md`
- **实施步骤**：
  1. Add `set_assume_valid(index: &mut Index, path: &str, marked: bool) -> bool` alongside `set_skip_worktree` in `crates/libra-core/src/utils/index_ext.rs:91-141` and preserve `assume_valid` in `update_preserving` (`index_ext.rs:29-39`).
  2. Expose `--assume-unchanged`, `--no-assume-unchanged`, `--unresolve`, and `-g` (short alias for `--again`) in `UpdateIndexArgs` and `ordered_operations` (`src/command/update_index.rs:75-245`): implement in-place `CE_VALID` marking/clearing with `Unable to mark file <path>` (exit 128) on missing entries and `--verbose` reporting; wire `--refresh` to pass `preserve_assume_valid = true` to `src/command/refresh.rs:464` while `--really-refresh` passes `preserve_assume_valid = false` (re-checking worktree stat on `CE_VALID` entries).
  3. Wire `entry.flags.assume_valid` (`CE_VALID`) consumers: (a) `src/command/ls_files.rs:143,712-760` emits lowercase status tags under `-v` (`h`/`s`/`m`/`r`/`c`/`k`) when `assume_valid` is set and skips `-d`/`-m` lstat when `assume_valid` is set; (b) `src/command/status.rs` and `src/command/diff_plumbing.rs` treat `assume_valid` stage-0 entries as worktree-clean without hashing; (c) `src/command/grep.rs` skips worktree reads for `assume_valid` entries (matching Git's `grep does not search work tree with assume unchanged`, TC-1593) while `grep --cached` searches entries with both `CE_VALID` and `SKIP_WORKTREE` (TC-1590).
  4. Implement `update-index --unresolve <path>...` in `src/command/update_index.rs`: reconstruct stage-1 (base), stage-2 (ours/HEAD), and stage-3 (theirs from `MERGE_HEAD` / active sequencer head or resolve-undo state) entries for each requested path, replacing stage-0 with unmerged stages and failing cleanly when unresolve metadata is unavailable.
  5. Close `DEFER-UX-03..09` in `src/command/update_index.rs`: resolve CWD-relative positional paths against repo workdir; inherit extended flags and preserve higher-stage behavior on `--cacheinfo` per Git; align `verify_path` and `--index-info` mode whitelist; emit `--verbose` lines for `--skip-worktree`/`--assume-unchanged`; honour `GIT_ALLOW_NULL_SHA1=1` where Git allows null OIDs.
  6. Update `tests/command/update_index_test.rs` (including splitting legacy `assume_valid` expectations into `--refresh` preserves vs `--really-refresh` re-checks), add TC-1590/TC-1593 tests in `tests/command/grep_test.rs` and `tests/command/ls_files_test.rs`, record `UX-05` 22-TC verification in `docs/development/plan/issues/540.md`, and sync `COMPATIBILITY.md:275`, `docs/commands/update-index.md`, `docs/development/commands/update-index.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/update-index.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra update-index --assume-unchanged <path>` sets the `CE_VALID` (`assume_valid`) bit in the index without touching the working tree, and `--no-assume-unchanged <path>` clears it; missing/untracked paths fail with `fatal: Unable to mark file <path>` (exit 128).
  - [x] AC2: `CE_VALID` (`assume_valid`) semantics work consistently across all consumers: `update-index --refresh` skips `assume_valid` entries (preserving the bit) while `update-index --really-refresh` re-checks worktree stat against them; `status` and `diff-files` treat `assume_valid` entries as unchanged; `ls-files -v` prefixes `assume_valid` entries with lowercase tags (`h` / `s` when both `CE_VALID` and `SKIP_WORKTREE`); `grep` skips worktree search for `assume_valid` entries while `grep --cached` searches entries carrying both `CE_VALID` and `SKIP_WORKTREE` (TC-1590/TC-1593).
  - [x] AC3: `libra update-index --unresolve <path>...` restores unmerged conflict stages (1/2/3) from `HEAD` and the active merge/sequencer state (or index conflict undo info), matching Git `update-index --unresolve` (DEFER-01 / DEFER-UX-02).
  - [x] AC4: `update-index` supports `-g` as short alias for `--again`, preserves extended flags / higher stages on `--cacheinfo` per Git, resolves CWD-relative positional paths, enforces Git `verify_path` & `--index-info` mode whitelist, prints `--verbose` output on `--skip-worktree`/`--assume-unchanged`, and honours `GIT_ALLOW_NULL_SHA1` (DEFER-UX-03..09).
  - [x] AC5: Existing legacy `assume_valid` tests (`tests/command/update_index_test.rs:1035` etc.) are updated to reflect real `CE_VALID` semantics (distinguishing `--refresh` vs `--really-refresh`), `UX-05` 22-TC verification is recorded in `docs/development/plan/issues/540.md`, and SQLite + pure-Redb suites and docs are green.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::(update_index_test|grep_test|ls_files_test|diff_plumbing_test)::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::(update_index_test|grep_test|ls_files_test|diff_plumbing_test)::/)'`
  - `cargo nextest run --no-tests=fail -p libra-core --lib -E 'test(/^utils::index_ext::/)'`

### [PLM-06] Issue #542: Close ls-files gaps: --recurse-submodules incompatibility diagnostics, TC-3345/TC-3405 regression fixes, LF-02 clean/grep tests, and LF-09/CLOSE-542 audit

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `PLM-05`
- **基线现状（`bf950be`）**：All 18 active implementation cards in `issues/542.md` (LF-01..LF-08C, LF-10) landed on `bf950be` (`--error-unmatch` emit-before-error, `--others` nested repo boundaries, `--directory`/`--no-empty-directory`, `--exclude-per-directory`, `--deduplicate`, `--format` core/EOL atoms, `--with-tree`, `--eol` `attr/` column, `:(icase)` literal cwd prefix). Direct inspection on `bf950be` confirms remaining gaps: (1) `src/command/ls_files.rs` does not define `--recurse-submodules` at all (so `--recurse-submodules --error-unmatch` and `--recurse-submodules --with-tree=HEAD` fail with clap `unexpected argument`, exit 129 instead of Git's exit 128 incompatibility diagnostics); (2) `tests/command/ls_files_test.rs` has no targeted regression tests for TC-3345 (`--deleted -- "path?/file?"`) or TC-3405 (`--error-unmatch foo bar` multi-pathspec); (3) `tests/command/clean_test.rs` and `tests/command/grep_test.rs` still lack the `LF-02` nested-repo shared-walker regression tests; (4) `DEFER-LF-05`, `DEFER-LF-09`, and pending cards `LF-04R`/`LF-06R`/`LF-08R`/`LF-09`/`LF-09A`/`LF-09B`/`CLOSE-542` remain unclosed.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Failure Scenario 3 & Comment #3 (2026-09-23) & Comment #6 TC-3394 (`t3060-ls-files-with-tree.sh#2`) / DEFER-LF-01 / DEP-LF-06: `--recurse-submodules` is unimplemented (`--recurse-submodules does not support --error-unmatch` and `--recurse-submodules --with-tree=HEAD`).
  - Body unenumerated cases ('28 upstream tests FAIL' and 'Plus 2 additional single-case option rejections not enumerated') / DEFER-LF-09: early 0.23.49 mapping reconciliation pending maintainer confirmation.
  - Comment #6 (2026-11-03) TC-3345 (`t3010-ls-files-killed-modified.sh#7`): `git ls-files --deleted -- "path?/file?"` had no fix card or targeted test (deferred as CHECK-only to pending `LF-09`).
  - Comment #6 (2026-11-03) TC-3405 (`t3020-ls-files-error-unmatch.sh#3`): `git ls-files --error-unmatch foo bar` false-negative had no fix card or targeted test (deferred as CHECK-only to pending `LF-09B`).
  - Historical deferrals & pending cards: `DEFER-LF-03` (`:/<text>`/`:<path>` cross-link), `DEFER-LF-05` (unenumerated `--format` atoms), `LF-02` missing shared-walker regression tests in `tests/command/clean_test.rs` & `tests/command/grep_test.rs`, and pending `LF-04R`/`LF-06R`/`LF-08R`/`LF-09`/`LF-09A`/`LF-09B`/`CLOSE-542`.
- **目标文件与锚点**：
  - `src/command/ls_files.rs:60-210,500-520,660-795,920-1025`
  - `tests/command/ls_files_test.rs`
  - `tests/command/clean_test.rs`
  - `tests/command/grep_test.rs`
  - `docs/development/plan/issues/542.md`
  - `COMPATIBILITY.md:227`
  - `docs/commands/ls-files.md`
  - `docs/development/commands/ls-files.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/ls-files.en.md`
- **实施步骤**：
  1. Add `--recurse-submodules` to `LsFilesArgs` in `src/command/ls_files.rs`: check incompatibilities in Git's exact order (`--error-unmatch` -> exit 128 `fatal: --recurse-submodules does not support --error-unmatch`; `--with-tree` / `--others` / `--deleted` / `--modified` / `--unmerged` / `--killed` -> exit 128 `fatal: --recurse-submodules does not support <flag>`); when combined only with supported flags (e.g. `-c`/`-s`), classify standalone submodule traversal cleanly (`LBR-UNSUPPORTED-001` with clear hint, or recurse into checked-out gitlinks if present) matching `COMPATIBILITY.md:227`.
  2. Audit and fix (if any edge case remains) TC-3345 (`t3010-ls-files-killed-modified.sh#7`: `ls-files --deleted -- "path?/file?"` including when parent directories `path2/` / `path3/` were also removed from the worktree) and TC-3405 (`t3020-ls-files-error-unmatch.sh#3`: `ls-files --error-unmatch foo bar` with multiple tracked pathspecs, CWD offsets, and `--` separator) in `src/command/ls_files.rs:660-795,964-1021`, and pin both with exact Git-parity integration tests in `tests/command/ls_files_test.rs`.
  3. Add any remaining standard Git `ls-files --format` atoms from `DEFER-LF-05` (`%(objectsize)`, `%(objectsize:padded)`, `%(objecttype)`) to `src/command/ls_files.rs` format compiler/evaluator.
  4. Add the missing `LF-02` shared-walker nested-repository boundary regression tests (valid nested `.git` dir, empty nested repo, nested `.git` gitfile, nested `.libra` repo) to `tests/command/clean_test.rs` and `tests/command/grep_test.rs`.
  5. Reconcile `DEFER-LF-03` (`:/<text>`/`:<path>`), `DEFER-LF-09` (28 early 0.23.49 failures + 2 unenumerated single-case rejections), and close out `LF-09`/`LF-09A`/`LF-09B`/`CLOSE-542` in `docs/development/plan/issues/542.md`; sync `COMPATIBILITY.md:227`, `docs/commands/ls-files.md`, `docs/development/commands/ls-files.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/ls-files.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra ls-files` parses `--recurse-submodules` and enforces Git's exact option-incompatibility diagnostics before submodule traversal: `--recurse-submodules --error-unmatch` exits 128 with `fatal: --recurse-submodules does not support --error-unmatch` (Body Scenario 3 / Comment #3), and `--recurse-submodules --with-tree=HEAD` exits 128 with Git's incompatibility diagnostic (TC-3394 / DEP-LF-06); valid standalone `--recurse-submodules` either recurses nested gitlink worktrees or fails closed with explicit `LBR-UNSUPPORTED-001` documented in `COMPATIBILITY.md:227`.
  - [x] AC2: `libra ls-files --deleted -- "path?/file?"` returns `path2/file2` and `path3/file3` (TC-3345, `t3010-ls-files-killed-modified.sh#7`), pinned by a dedicated regression test in `tests/command/ls_files_test.rs`.
  - [x] AC3: `libra ls-files --error-unmatch foo bar` after `update-index --add foo bar` & commit exits 0 and prints `foo` and `bar` with zero false-negative `did not match any files` errors (TC-3405, `t3020-ls-files-error-unmatch.sh#3`), pinned by a dedicated regression test in `tests/command/ls_files_test.rs`.
  - [x] AC4: Shared nested-repository boundary walker regression tests required by `LF-02` are added and green in `tests/command/clean_test.rs` and `tests/command/grep_test.rs`.
  - [x] AC5: Remaining `--format` atoms (`DEFER-LF-05`, e.g. `%(objectsize)`, `%(objectsize:padded)`, `%(objecttype)`) and `:/<text>`/`:<path>` cross-link checks (`DEFER-LF-03`) are verified, the 2 unenumerated option rejections / 28 early 0.23.49 cases (`DEFER-LF-09`) are reconciled, and `LF-09`/`LF-09A`/`LF-09B`/`CLOSE-542` closeout evidence is recorded in `docs/development/plan/issues/542.md` with SQLite + pure-Redb tests and docs synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::(ls_files_test|clean_test|grep_test)::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::(ls_files_test|clean_test|grep_test)::/)'`

### [PLM-07] Issue #543: Implement multi-tree read-tree -m -u (2-way/3-way merge) and cherry-pick/revert sequencer diagnostics & persistence (DEFER-RT-01..03/06, RT-05 closeout)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：RT-01 (`--reset`), RT-02 (`-u`), RT-03 (`-n`), and RT-04 (`--prefix`) single-tree `read-tree` cards landed on `bf950be`. Direct inspection confirms remaining gaps: (1) `src/command/read_tree.rs:146` still defines `pub tree_ish: String` (single-valued) and rejects 2-tree / 3-tree `read-tree -m -u <tree1> <tree2>` (TC-3157 / DEFER-RT-02, documented as unsupported at `COMPATIBILITY.md:274`); (2) `src/command/cherry_pick.rs:135-155` still emits `failed to cherry-pick {commit}: {reason}` instead of Git's `error: could not apply <oid>... <subject>` + advice lines (Body Scenario 2, Comment #2, DEFER-RT-01); (3) downstream cherry-pick/revert sequencer assertions from Comments #1/#5-#28 (`t3507`/`t3510`/`t3511`: `--no-commit` `CHERRY_PICK_HEAD`, selective `--skip` advice, unborn abort, `-s`/`-x` footer/no-NL/cleanup formatting, `--continue` option persistence edge cases) and Comment #29 (`TC-2311`/`TC-2638`/`TC-3610` rebase/auto-maintenance) plus `DEFER-RT-06`, `RT-05`, and `CLOSE-543` remain deferred/pending.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 2 & Comment #2 (2026-09-23) / DEFER-RT-01: `error: could not apply $picked... picked` (`advice from failed cherry-pick`, `advice from failed cherry-pick --no-commit`); `src/command/cherry_pick.rs:135` still emits `failed to cherry-pick {commit}: {reason}`.
  - Body Scenario 1 downstream & Comment #1 (2026-09-23) & Comments #5..#28 (2026-10-31..2026-11-01) / DEFER-RT-01: `TC-0423..TC-0530` (`t3507`/`t3510`/`t3511`) cherry-pick/revert sequencer assertions (selective `--skip` advice, `CHERRY_PICK_HEAD`/`REVERT_HEAD` on `--no-commit`, `--continue` option persistence for `--allow-empty`/`--allow-empty-message`/`--keep-redundant-commits`, unborn `cannot abort from a branch yet to be born`, `-s`/`-x` footer/blank-line/no-NL/cleanup formatting, malformed instruction sheets, `--empty`/`--skip`/`--quit`).
  - Body Scenario 3 / DEFER-RT-06: `--prefix` upstream test mapping & verification (`initial merge; setup topic branch`).
  - Comment #29 (2026-11-03) TC-3157 (`t7201-co.sh#13`) / DEFER-RT-02: multi-tree `read-tree --quiet -m -u HEAD simple` (2-way/3-way merge) explicitly deferred (`ReadTreeArgs.tree_ish` is single-valued).
  - Comment #29 (2026-11-03) TC-2311 (`t3418#3`), TC-2638 (`t3510#8`), TC-3610 (`t3418#31` + `t3510#56/#57`) / DEFER-RT-03: downstream rebase detached-HEAD/continue, revert sequencer opts, and auto-maintenance checks deferred.
  - Pending audit/closeout cards `RT-05` (80-TC external rerun attribution) and `CLOSE-543` in `issues/543.md`.
- **目标文件与锚点**：
  - `src/command/read_tree.rs:106-160,455-525`
  - `crates/libra-core/src/internal/tree_plumbing.rs`
  - `src/command/cherry_pick.rs:130-165,520-605,1695-1810,2785-2810`
  - `src/command/revert.rs`
  - `crates/libra-core/src/storage/git_state_store.rs`
  - `crates/libra-core/src/storage/redb/git_state_store.rs`
  - `tests/command/read_tree_test.rs`
  - `tests/command/cherry_pick_test.rs`
  - `tests/command/revert_test.rs`
  - `tests/command/rebase_test.rs`
  - `docs/development/plan/issues/543.md`
  - `COMPATIBILITY.md:254,274`
  - `docs/commands/read-tree.md`
  - `docs/development/commands/read-tree.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/read-tree.en.md`
- **实施步骤**：
  1. Extend `ReadTreeArgs` in `src/command/read_tree.rs:109-147` from single `tree_ish: String` to `tree_ish: Vec<String>` (supporting 1..=3 trees, plus `--empty` / `--quiet` / `-q` parity), enforcing Git's argument-count rules (e.g. `--prefix` requires 1 tree; 2-3 trees require `-m`).
  2. Implement Git's 2-way merge (`twoway_merge`) and 3-way merge (`threeway_merge`) index/worktree planners in `src/command/read_tree.rs` and `crates/libra-core/src/internal/tree_plumbing.rs`: preserve clean local changes when `old == new`, refuse clobbering dirty/untracked files without `--reset`, write stage 1/2/3 conflict entries on 3-way divergence, and update the working tree atomically under `-u` (respecting `-n`/`--dry-run` and `skip-worktree`) to pass TC-3157 (`read-tree --quiet -m -u HEAD simple`).
  3. Update `src/command/cherry_pick.rs:135-160` and `src/command/revert.rs` failure formatting and advice output to emit Git's exact `error: could not apply <abbrev-oid>... <subject>` plus `hint:` conflict advice (differentiating multi-pick `--skip` advice from single-pick / `--no-commit` advice per `t3507`/`t3510` TC-0428), enforce `--no-commit` leaving no `CHERRY_PICK_HEAD`/`REVERT_HEAD` or continuable sequence, and emit `cannot abort from a branch yet to be born` on unborn `--abort`.
  4. Audit and complete sequencer option persistence (`--allow-empty`, `--allow-empty-message`, `--keep-redundant-commits`, `-s`, `-x`, `--empty=...`) in `src/command/cherry_pick.rs`, `src/command/revert.rs`, `crates/libra-core/src/storage/git_state_store.rs`, SQLite `sequence_state`, and Redb `crates/libra-core/src/storage/redb/git_state_store.rs` (maintaining strict SQLite/Redb parity), and align `-s`/`-x` trailer/blank-line/no-trailing-NL/cleanup formatting with `t3511-cherry-pick-x.sh` (`TC-0525..TC-0530`).
  5. Verify downstream `TC-2311` (`t3418#3` detached-HEAD rebase + `read-tree --reset -u HEAD`), `TC-2638` (`t3510#8` revert sequencer opts), `TC-3610` (`t3418#31` + `t3510#56/#57` auto-maintenance), and `DEFER-RT-06` (`--prefix` upstream mapping), adding targeted integration tests in `tests/command/read_tree_test.rs`, `tests/command/cherry_pick_test.rs`, `tests/command/revert_test.rs`, and `tests/command/rebase_test.rs`.
  6. Complete `RT-05` (80-TC rerun attribution) and `CLOSE-543` in `docs/development/plan/issues/543.md`, and sync `COMPATIBILITY.md:254,274`, `docs/commands/{read-tree,cherry-pick,revert}.md`, `docs/development/commands/{read-tree,cherry-pick,revert}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{read-tree,cherry-pick}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra read-tree` accepts 1, 2, or 3 `<TREE-ISH>` positional arguments: 2-tree `read-tree [-q|--quiet] -m [-u] <tree1> <tree2>` performs Git's fast-forward/twoway merge (preserving clean local modifications when `<tree1> == <tree2>`, refusing overwrite of dirty worktree files, updating worktree under `-u`, passing TC-3157 `t7201-co.sh#13`), and 3-tree `read-tree -m [-u] <base> <ours> <theirs>` produces Git's stage 0/1/2/3 three-way index merge (DEFER-RT-02).
  - [x] AC2: Failed `cherry-pick` and `revert` emit Git's exact stderr contract (`error: could not apply <short-oid>... <subject>` + `hint: After resolving the conflicts, mark them with ...` and selective `--skip` vs non-`--skip` advice lines matching `t3507`/`t3510`), and `--no-commit` does not set `CHERRY_PICK_HEAD`/`REVERT_HEAD` or leave a continuable sequence (Body Scenario 2, Comments #1/#2/#5-#28, DEFER-RT-01).
  - [x] AC3: `cherry-pick --continue` / `revert --continue` persist and restore sequencer options (`--allow-empty`, `--allow-empty-message`, `--keep-redundant-commits`, `-s`, `-x`, `--empty=...`) identically across BOTH SQLite (`sequence_state`) and Redb (`crates/libra-core/src/storage/redb/git_state_store.rs`), and unborn `--abort` emits Git's `cannot abort from a branch yet to be born` error; `-s`/`-x` message formatting matches `t3511` (`TC-0525..TC-0530`: blank line after one-line subject, no-NL trailing messages, existing `(cherry picked from...)` treated as footer, message cleanup).
  - [x] AC4: Downstream `read-tree -u --reset HEAD` + `rebase --continue` / `revert` / auto-maintenance paths (`TC-2311`, `TC-2638`, `TC-3610`, `DEFER-RT-03`) and `--prefix` multi-tree/single-tree upstream cases (`DEFER-RT-06`) are verified with Git-parity integration tests.
  - [x] AC5: `RT-05` (80-TC external rerun attribution) and `CLOSE-543` are completed in `docs/development/plan/issues/543.md`, and `COMPATIBILITY.md:254,274`, `docs/commands/{read-tree,cherry-pick,revert}.md`, `docs/development/commands/{read-tree,cherry-pick,revert}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{read-tree,cherry-pick}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::(read_tree_test|cherry_pick_test|revert_test|rebase_test)::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::(read_tree_test|cherry_pick_test|revert_test|rebase_test)::/)'`

### [PLM-08] Issue #674: Implement repack --cruft (.mtimes) and -b/--write-bitmap-index (.bitmap) and close #674 (TC-0129, TC-3010, TC-3471)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：I674-01 landed on `bf950be` (`repack -A`/`-Ad` unreachable-object loosening in `src/command/repack.rs:53-75,258,409` and unit tests at `:883-895`), and `#557` global `-c` landed in Wave U. Direct inspection of `src/command/repack.rs` confirms zero support for `--cruft` / `--cruft-expiration` (TC-3010) or `-b` / `--write-bitmap-index` (TC-3471), and no `.mtimes` or `.bitmap` writer exists in `crates/libra-core/src/internal/pack_writer.rs` or `src/command/repack.rs`. Pending closeout cards `A674-02`, `A674-03`, and `C674-04` also remain unclosed.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-03) TC-3010 (`t7704-repack-cruft.sh#21`): `libra repack --cruft --quiet` rejected with exit 129; cruft pack + `.mtimes` generation was Out of scope in `I674-01`.
  - Comment #1 (2026-11-03) TC-3471 (`t6113-rev-list-bitmap-filters.sh#14`): `libra repack -adb` (`-b` / `--write-bitmap-index`) rejected with exit 129 (`LBR-CLI-002`); bitmap index writing was Out of scope / deferred (`I674-01`, `DEFER-01`, `DEFER-RL-01`).
  - Incomplete/pending historical cards in `issues/674.md`: `A674-03`, `A674-02`, and `C674-04` (TC-0129 external/post-release verification & closeout).
- **目标文件与锚点**：
  - `src/command/repack.rs:50-140,250-460`
  - `crates/libra-core/src/internal/pack_writer.rs`
  - `crates/libra-core/src/internal/pack_bitmap.rs`
  - `crates/libra-core/src/internal/mod.rs`
  - `tests/command/repack_test.rs`
  - `docs/development/plan/issues/674.md`
  - `COMPATIBILITY.md:305`
  - `docs/commands/repack.md`
  - `docs/development/commands/repack.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/repack.en.md`
- **实施步骤**：
  1. Add `--cruft`, `--cruft-expiration=<approxidate>`, and `-b`/`--write-bitmap-index` to `RepackArgs` in `src/command/repack.rs` (including Git validation rules such as `--cruft` mutual exclusion with `-a`/`-A` and `-b` requiring full-repack semantics unless `--write-midx`).
  2. Implement cruft pack generation in `src/command/repack.rs` and `crates/libra-core/src/internal/pack_writer.rs`: partition local objects into reachable vs unreachable (respecting existing `.mtimes` timestamps and loose file mtimes, pruning objects older than `--cruft-expiration` via `crates/libra-core/src/utils/approxidate.rs`), write the reachable pack normally, write unreachable objects into a separate cruft `.pack`/`.idx` plus a Git v1 `.mtimes` file (`MTME` magic, version 1, hash_id 1/2, big-endian 32-bit mtime array in idx OID order, trailing hash checksum), and respect `-q`/`--quiet` (zero stderr/stdout noise for TC-3010).
  3. Implement Git pack bitmap v1 writer (`crates/libra-core/src/internal/pack_bitmap.rs`, exposed to `repack.rs` and reusable by `PLM-03` `rev-list --use-bitmap-index`): encode the `BITM` header, version 1, flags (`BITMAP_OPT_FULL_DAG`), entry count, pack checksum, four EWAH type bitmaps (commits/trees/blobs/tags), selected commit reachability EWAH bitmaps (all ref tips + sampled history commits), and trailing hash checksum; emit `pack-<hash>.bitmap` atomically alongside `.pack`/`.idx` under `repack -b` / `-adb` (TC-3471).
  4. Ensure `repack -d` cleans up obsolete `.mtimes` and `.bitmap` sidecars when removing superseded old packs, and verify `fsck` does not falsely reject valid `.mtimes`/`.bitmap` sidecars.
  5. Add integration tests in `tests/command/repack_test.rs` covering `repack --cruft --quiet` (`.mtimes` binary verification, unreachable retention, expiration, TC-3010), `repack -adb` (`.bitmap` header/EWAH/checksum + cross-check with `git` where available, TC-3471), and TC-0129 (`repack -Ad` + `verify-pack -v` delta chains + `-c core.bigFileThreshold=1k archive --format=zip HEAD`) on both SQLite and pure-Redb.
  6. Close `A674-02`, `A674-03`, and `C674-04` in `docs/development/plan/issues/674.md` and sync `COMPATIBILITY.md:305`, `docs/commands/repack.md`, `docs/development/commands/repack.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/repack.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra repack --cruft` (including `--cruft-expiration=<approxidate>` and `-q`/`--quiet`) packs reachable objects normally and writes unreachable objects into a valid Git cruft pack (`pack-<hash>.pack`, `.idx`, and `.mtimes` v1 file recording per-object mtimes in pack-index order), deletes redundant old packs under `-d`, and produces zero stderr output under `--quiet`, passing TC-3010 (`t7704-repack-cruft.sh#21`).
  - [x] AC2: `libra repack -b` / `--write-bitmap-index` (e.g. `libra repack -adb`) generates a valid Git v1 pack bitmap file (`pack-<hash>.bitmap`) with `BITM` header, type bitmaps (commit/tree/blob/tag), and selected commit reachability EWAH bitmaps + trailing checksum, passing `git verify-pack`/Git bitmap validation and TC-3471 (`t6113-rev-list-bitmap-filters.sh#14`).
  - [x] AC3: `repack -A` / `-Ad` delta-chain behavior for TC-0129 (`t5003-archive-zip.sh#78`) plus `-c core.bigFileThreshold=1k archive --format=zip HEAD` is verified end-to-end, closing pending audit/closeout cards `A674-02`, `A674-03`, and `C674-04` in `docs/development/plan/issues/674.md`.
  - [x] AC4: Both `--cruft` and `-b`/`--write-bitmap-index` respect active `HashKind` (SHA-1 and SHA-256), fail closed on incompatible flag combinations (e.g. `-b` without `-a`/`-A` or with `--cruft` when required by Git), pass on both SQLite and pure-Redb backends, and update `COMPATIBILITY.md:305` and command docs.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::repack_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::repack_test::/)'`
  - `cargo nextest run --no-tests=fail --lib -E 'test(/^command::repack::/)'`

### [PLM-09] Issue #839: Close remaining #839 downstream parity: diff --word-diff=plain --color, diff.<driver>.wordRegex, t4074 --histogram shifted-group re-diff, and 36-TC verification

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — decoupled `--word-diff=plain --color=always` delimiters from ANSI colors, per-file `.gitattributes` `diff.<driver>.wordRegex` > `diff.wordRegex` > default `TC-1309/1310`, xdiff shifted/merged group compaction & re-diff for `--histogram` `t4074`, `ColorMovedMode::Plain` `TC-1193`; SQLite + pure-Redb green; **closes `PLM` 13/13 = 100%**) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: `PLM-02`, `PLM-04`
- **基线现状（`bf950be`）**：`rev-parse --short` on unwritten full-length OIDs landed in PM-05/RP-01, and `--color-moved=zebra` + BOLD headers landed in DIFF-39 (`t4015:1276` / TC-1192). Direct inspection on `bf950be` proves multiple downstream #839 body and comment requirements remain unimplemented or contradicted: (1) `src/command/diff.rs:4031-4036` (`let color = mode == WordDiffMode::Color && ...`), `src/command/diff/render.rs:543` (`skip_color = ... || word_diff_active(args)`), and `tests/command/diff_test.rs:2161-2172` explicitly suppress ALL ANSI color under `--word-diff=plain --color` (breaking TC-1187); (2) `diff.wordRegex` and `.gitattributes` `diff.<driver>.wordRegex` have zero implementation in `src/` or `crates/` (breaking TC-1309/TC-1310); (3) `src/command/diff.rs:8396` delegates `--histogram` to `similar::Algorithm::Histogram` without Git xdiff's shifted/merged diff group re-diff pass (breaking `t4074` TC-1253/1294..1296); (4) `ColorMovedMode::Plain` exists at `src/command/diff/render.rs:1880` but `t4015#112` (TC-1193) and `t4015#42/#43/#103/#104` + `t7102#24` (TC-2533) remain unverified pending `RP-02`; (5) `t1017` (19 cases TC-3247..3265) depends on `cat-file --batch-command` `remote-object-info` from PLM-02.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #3 (TC-1187, `t/t4034-diff-words.sh` `--word-diff=plain --color` and full file pass): Libra intentionally suppresses ANSI color (`src/command/diff.rs:4031-4036`, `src/command/diff/render.rs:543`, `tests/command/diff_test.rs:2161-2172`), keeps `@@` count=1 divergence, lacks `wordRegex`, and leaves Acceptance #2-#3 unverified pending `RP-02` (`DEP-RP-08`).
  - Comments #1-#2, #5-#6 (`TC-1188`/`1189`/`1247`/`1248`, `t4015-diff-whitespace.sh` #103/#104/#42/#43): post-setup pass unverified (`RP-02` pending).
  - Comment #4 (`TC-1193`, `t4015-diff-whitespace.sh#112` `--color-moved=plain`): non-zebra modes narrowed out in `DEFER-DIFF-14`; end-to-end pass unverified (`RP-02` pending).
  - Comments #7-#10 (`TC-1253`, `TC-1294..1296`, `t4074-diff-shifted-matched-group.sh` #1–#4): Git xdiff shifted/merged diff group re-diff under `--histogram` (+ ignore-all-space) has no implementation or test coverage.
  - Comments #11-#13 (`TC-1305..1307`, `t4034-diff-words.sh` `--word-diff=porcelain|plain|none`): `t4034` output parity unverified and `@@` count=1 diverges from Git.
  - Comments #14-#15 (`TC-1309`/`TC-1310`, `t4034-diff-words.sh` `wordRegex` per-file `.gitattributes` driver & `--word-diff-regex` overriding `diff.wordRegex` config): completely unimplemented in `src/`/`crates/`.
  - Comment #16 (`TC-2533` `t7102-reset.sh#24` and `TC-3247..3265` 19 cases in `t1017-cat-file-remote-object-info.sh#2..#21`): `t1017` blocked by `cat-file --batch-command` `remote-object-info` (PLM-02 / `DEFER-CF-03`), `TC-2533` post-fix verification pending `RP-02`.
- **目标文件与锚点**：
  - `src/command/diff.rs:3940-4165,8310-8450`
  - `src/command/diff/render.rs:530-575,1875-1925`
  - `src/command/diff/compare.rs`
  - `crates/libra-core/src/utils/attributes.rs`
  - `tests/command/diff_test.rs:2145-2190`
  - `tests/command/reset_test.rs`
  - `docs/development/plan/issues/539.md`
  - `COMPATIBILITY.md:260`
  - `docs/commands/diff.md`
  - `docs/development/commands/diff.md:120-140`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/diff.en.md`
- **实施步骤**：
  1. Fix `--word-diff=plain --color` and `t4034` output parity in `src/command/diff.rs:3940-4165` and `src/command/diff/render.rs:530-565`: decouple delimiter style (`plain` keeps `[-...-]`/`{+...+}` brackets, `color` drops brackets) from ANSI coloring so `--word-diff=plain --color=always` colors diff headers, `@@` hunk lines, deleted `[-...-]` spans (red), and inserted `{+...+}` spans (green) just like Git; fix `@@` hunk header single-line count omission (`@@ -1 +1 @@` when count==1 in word-diff/unified output matching `t4034`), verify `--word-diff=porcelain`/`plain`/`none`, and update `tests/command/diff_test.rs:2161-2172`.
  2. Implement `diff.wordRegex` and `.gitattributes` `diff.<driver>.wordRegex` per-file resolution in `src/command/diff.rs:3953-4041`: for each `DiffFile`, consult `crates/libra-core/src/utils/attributes.rs` for the `diff` attribute driver name, resolve `diff.<driver>.wordRegex` then `diff.wordRegex` via cascaded `ConfigKv` (both SQLite and Redb), apply `--word-diff-regex` CLI override above both, compile per-file regex cleanly without leaking across files (TC-1309/TC-1310).
  3. Implement Git xdiff's shifted/merged diff group post-pass for `--histogram` (and unified diff hunk minimization) in `src/command/diff.rs` (around `compute_unified_hunks` / `diff/compare.rs`): detect shifted/merged change groups on either side and re-diff the bounded merged span while preserving active whitespace flags (`-w`/`--ignore-all-space`, `-b`, etc.) to match `t4074-diff-shifted-matched-group.sh` #1–#4 (TC-1253, TC-1294..1296).
  4. Audit and verify `ColorMovedMode::Plain` (`src/command/diff/render.rs:1880-1920`, `DEFER-DIFF-14`) against `t4015#112` (TC-1193) and add end-to-end Git-golden regression tests in `tests/command/diff_test.rs` & `tests/command/reset_test.rs` covering `t4034` (`TC-1187`, `TC-1305..1307`, `TC-1309`, `TC-1310`), `t4074` (`TC-1253`, `TC-1294..1296`), `t4015` (`TC-1188`, `TC-1189`, `TC-1193`, `TC-1247`, `TC-1248`), `t7102#24` (`TC-2533`), and `t1017` (`TC-3247..3265` once PLM-02 lands).
  5. Sync `COMPATIBILITY.md:260`, `docs/commands/diff.md`, `docs/development/commands/diff.md:125`, and `../libra-backend/apps/tanstack-app/content/docs/commands/diff.en.md` to document `--word-diff=plain --color`, `diff.wordRegex` / `diff.<driver>.wordRegex`, and `--histogram` shifted-group re-diff, and close `DEP-RP-08` in `docs/development/plan/issues/539.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `diff --word-diff=plain --color` preserves BOTH `[-...-]` / `{+...+}` plain delimiters AND Git's ANSI colorization (bold headers, cyan `@@`, red `[-...-]`, green `{+...+}`), and `t4034-diff-words.sh` hunk headers (`@@ -1 +1 @@` when count==1), `--word-diff=porcelain`, `--word-diff=plain`, and `--word-diff=none` match Git byte-for-byte (Body Acceptance #3 TC-1187, Comments #11-#13 TC-1305..1307).
  - [x] AC2: `diff` resolves per-file `.gitattributes` `diff=<driver>` -> `diff.<driver>.wordRegex`, repo/global config `diff.wordRegex`, and CLI `--word-diff-regex` with Git's exact precedence (`--word-diff-regex` > `diff.<driver>.wordRegex` > `diff.wordRegex` > default whitespace), scoped per file so file 1's driver `wordRegex` does not leak to file 2 (Comments #14-#15 TC-1309, TC-1310).
  - [x] AC3: `--histogram` diff implements Git xdiff's shifted/merged diff group re-diff minimization (preserving active diff flags such as `-w`/`--ignore-all-space` during re-diff, handling shifts on either side and non-shifted merged groups), passing `t4074-diff-shifted-matched-group.sh` #1–#4 (Comments #7-#10 TC-1253, TC-1294..1296).
  - [x] AC4: `--color-moved=plain` (Comment #4 TC-1193 `t4015#112`, extending `DEFER-DIFF-14`) and `t4015` whitespace cases (`TC-1188`, `TC-1189`, `TC-1247`, `TC-1248`) plus `t7102-reset.sh#24` (`TC-2533`, Comment #16) are verified end-to-end against Git 2.56 output.
  - [x] AC5: Combined with PLM-02 (`cat-file --batch-command` `remote-object-info` unblocking `t1017` TC-3247..3265, Comment #16) and PLM-04 (`RP-02`), all 36 mapped #839 TCs pass verification and docs (`COMPATIBILITY.md:260`, `docs/commands/diff.md`, `docs/development/commands/diff.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/diff.en.md`) remove the stale `--word-diff=plain --color` and `@@` count=1 divergence notes.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::diff_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::diff_test::/)'`
  - `cargo nextest run --no-tests=fail --lib -E 'test(/^command::diff/)'`
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::reset_test::/)'`

### [PLM-10] Issue #947: Implement rev-parse --show-ref-format (dual-backend) and --all/--exclude/--exclude-hidden (TC-3457/TC-3458)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：PM-06 (`--show-object-format`), CL-14 (`--show-ref-storage-format`), and GII-01 (global `-C`) landed on `bf950be`. Direct inspection of `src/command/rev_parse.rs` confirms: (1) `--show-ref-format` does NOT exist in `RevParseArgs` (`lines 57-194`); (2) `--show-ref-storage-format` (`lines 261-274`) hardcodes `"sqlite"` even on pure-Redb repositories; (3) `--all`, `--exclude=<glob>`, and `--exclude-hidden=<section>` (and `--branches`/`--tags`/`--remotes`/`--glob`) do NOT exist in `RevParseArgs`, so `rev-parse --exclude=refs/remotes/* --all` falls into `spec` (`allow_hyphen_values = true`) and fails with exit 129 (`LBR-CLI-003`, TC-3457/TC-3458).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body: `rev-parse --show-ref-format` is not implemented in `src/command/rev_parse.rs` (excluded as Out of scope in PM-06; CL-14 only added `--show-ref-storage-format` which hardcodes `"sqlite"`).
  - Comment #1 (2026-11-03) TC-3457 (`t6018-rev-list-glob.sh#18`) & TC-3458 (`t6018-rev-list-glob.sh#22`): `rev-parse --exclude=refs/remotes/* --all` fails with exit 129 (`LBR-CLI-003`); `--exclude`, `--exclude-hidden`, and `--all` are unimplemented and deferred (`DEFER-RL-07`, `DEFER-RP-05`).
- **目标文件与锚点**：
  - `src/command/rev_parse.rs:57-295,585-625`
  - `src/cli.rs`
  - `src/command/rev_list_spec.rs`
  - `crates/libra-core/src/internal/config.rs:2820-2860`
  - `crates/libra-core/src/storage/backend.rs`
  - `tests/command/rev_parse_test.rs`
  - `COMPATIBILITY.md:250,314`
  - `docs/commands/rev-parse.md`
  - `docs/development/commands/rev-parse.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/rev-parse.en.md`
- **实施步骤**：
  1. Add `--show-ref-format` to `RevParseArgs` in `src/command/rev_parse.rs:60-65` (sharing handler with `--show-ref-storage-format` at `lines 261-274`), and replace the hardcoded `"sqlite"` string with dynamic detection of the active repository backend (`sqlite` vs `redb` via `crate::storage::backend` / repo storage inspection) so SQLite and pure-Redb builds both report truthfully.
  2. Add `--all`, `--exclude=<pattern>` (repeatable), `--exclude-hidden=<section>` (repeatable), plus `--branches[=<pat>]`, `--tags[=<pat>]`, `--remotes[=<pat>]`, `--glob=<pat>` to `RevParseArgs` and preserve CLI token order (matching `src/cli.rs` `scan_rev_list_inputs` pattern so `--exclude` applies only to the immediately following `--all`/`--branches`/`--tags`/`--remotes`/`--glob` and clears afterwards, matching Git `t6018`).
  3. Reuse the dual-backend ref enumeration and `hideRefs` filtering logic shared with `src/command/rev_list_spec.rs` / `crates/libra-core/src/internal/config.rs:2828` so `rev-parse --exclude=refs/remotes/* --all` and `--exclude-hidden=fetch|receive|uploadpack --all` emit matching OIDs (respecting `--symbolic-full-name`, `--abbrev-ref`, `--short`, `--sq`, and `--not`) identically on SQLite and pure-Redb.
  4. Add targeted integration tests in `tests/command/rev_parse_test.rs` covering `--show-ref-format` (SQLite & Redb), `--show-object-format` (`sha1`/`sha256` from subdirectory and with `-C`), `--exclude=refs/remotes/* --all` (TC-3457/TC-3458), `--exclude` positional scoping/reset, and `--exclude-hidden=fetch|receive|uploadpack`.
  5. Clear `DEFER-RP-05` / `DEFER-RL-07` notes and sync `COMPATIBILITY.md:250,314`, `docs/commands/rev-parse.md`, `docs/development/commands/rev-parse.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/rev-parse.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra rev-parse --show-ref-format` is accepted (alongside `--show-ref-storage-format`), dynamically reports the active repository metadata storage backend (`sqlite` vs `redb`) rather than hardcoding `"sqlite"`, and exits 0 in both human and `--json` modes without treating the flag as a revision.
  - [x] AC2: `libra rev-parse --all` prints OIDs for all repository refs (branches, tags, remotes, notes, custom `refs/*`) enumerated via the dual-backend ref store (working identically on SQLite and pure-Redb).
  - [x] AC3: `libra rev-parse --exclude=<glob>` (repeatable, positional-scoped before `--all`/`--branches`/`--tags`/`--remotes` just like Git `rev-parse`/`rev-list`, and reset after each ref-group flag) excludes matching refs, passing TC-3457 (`t6018-rev-list-glob.sh#18`) and TC-3458 (`t6018-rev-list-glob.sh#22`) (`rev-parse --exclude=refs/remotes/* --all`).
  - [x] AC4: `libra rev-parse --exclude-hidden=<fetch|receive|uploadpack>` honours cascaded `transfer.hideRefs` + `<section>.hideRefs` config rules (reusing `crates/libra-core/src/internal/config.rs:2828` and `rev-list` hidden-ref matching) and fails closed on invalid sections (exit 128).
  - [x] AC5: `rev-parse --branches[=<pat>]`, `--tags[=<pat>]`, `--remotes[=<pat>]`, `--glob=<pat>` interoperate cleanly with `--exclude`/`--exclude-hidden`, existing `--show-object-format` tests stay green on SQLite + pure-Redb, and `COMPATIBILITY.md:250,314`, `docs/commands/rev-parse.md`, `docs/development/commands/rev-parse.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/rev-parse.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::rev_parse_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::rev_parse_test::/)'`

### [PLM-11] Issue #995: Complete libra var parity: GIT_PAGER/core.pager/PAGER precedence (DEFER-PM-05), GIT_SHELL_PATH/GIT_CONFIG_*/config -l, and Git usage diagnostic

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：PM-10/10a/22/25/36/37 landed `libra var` (`GIT_COMMITTER_IDENT`, `GIT_AUTHOR_IDENT`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`, `GIT_PAGER`, `GIT_DEFAULT_BRANCH`, `GIT_ATTR_SYSTEM`, `GIT_ATTR_GLOBAL`) on `bf950be`. Direct inspection of `src/command/var.rs` and `crates/libra-core/src/utils/pager.rs` confirms all 4 remaining gaps: (1) `src/command/var.rs:142-151` (`pager_value`) ignores `GIT_PAGER`, `core.pager`, and `PAGER` (always returning `"less -R -F"` or `"cat"` via `LIBRA_PAGER=never`, DEFER-PM-05 / TC-3592..3594), and `crates/libra-core/src/utils/pager.rs:95-107` hardcodes `Command::new("less").arg("-R").arg("-F")`; (2) `SUPPORTED` (`src/command/var.rs:55-64`) omits `GIT_SHELL_PATH`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL`, and `-l` (`lines 75-95`) omits config entries; (3) `src/command/var.rs:112-115` prints `unknown variable '{name}'; supported variables are GIT_COMMITTER_IDENT and GIT_AUTHOR_IDENT` instead of Git's `usage: git var (-l | <variable>)`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected 2 & AC2 & Comment #1 (2026-11-03) TC-3592, TC-3593, TC-3594 (`t7006-pager.sh`) / DEFER-PM-05: `libra var GIT_PAGER` ignores `GIT_PAGER`, `core.pager`, and `PAGER` (`src/command/var.rs:142-151`) and pager spawn lacks `LESS` defaults.
  - Body Expected 3 & AC3 / PM-25 Out of scope & PM-10 Out of scope: `libra var -l` omits `GIT_SHELL_PATH`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL`, and config-derived entries.
  - Body Expected 4 & AC4: `libra var BOGUS` prints `unknown variable 'BOGUS'; supported variables are GIT_COMMITTER_IDENT and GIT_AUTHOR_IDENT` (`src/command/var.rs:112-115`) rather than Git's `usage: git var (-l | <variable>)`.
- **目标文件与锚点**：
  - `src/command/var.rs:42-175`
  - `crates/libra-core/src/utils/pager.rs:19-115`
  - `tests/command/var_test.rs`
  - `docs/development/plan/plan-20261117-plumbing-misc.md:3050-3070`
  - `COMPATIBILITY.md:283`
  - `docs/commands/var.md`
  - `docs/development/commands/var.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/var.en.md`
- **实施步骤**：
  1. Implement a shared Git-precedence pager resolver in `crates/libra-core/src/utils/pager.rs` (consulting `LIBRA_PAGER=never` override, then `GIT_PAGER` env -> cascaded `core.pager` via `ConfigKv` on SQLite & Redb -> `PAGER` env -> default pager, returning `"cat"` when explicitly empty/disabled, and injecting default `LESS=FRX` / `LV=-c` when unset on spawn per `t7006-pager.sh` TC-3592..3594).
  2. Update `pager_value()` in `src/command/var.rs:142-151` to delegate to the shared resolver (async so `core.pager` is read from cascaded repo/global/system config on both SQLite and Redb).
  3. Add `GIT_SHELL_PATH` (default `/bin/sh` or platform shell), `GIT_CONFIG_SYSTEM`, and `GIT_CONFIG_GLOBAL` to `VarKind` and `SUPPORTED` in `src/command/var.rs:42-64` (resolving via existing global/system config path helpers, exiting 1 silently when unset/unconfigured just like `GIT_ATTR_GLOBAL`), and append cascaded config `key=value` entries to `libra var -l` output (`src/command/var.rs:75-95`) matching Git's `var -l` contract.
  4. Update the unknown-variable error path at `src/command/var.rs:112-116` (and missing-argument error at `lines 99-105`) to emit Git's `usage: git var (-l | <variable>)` wording (preserving `StableErrorCode::CliInvalidArguments` in JSON/structured mode).
  5. Add integration tests in `tests/command/var_test.rs` covering `GIT_PAGER` > `core.pager` > `PAGER` precedence + `LESS` defaults (TC-3592..3594), `GIT_SHELL_PATH`/`GIT_CONFIG_SYSTEM`/`GIT_CONFIG_GLOBAL`, `var -l` config entries, `var BOGUS` usage diagnostic, and `t7614` `GIT_COMMITTER_IDENT` on both SQLite and pure-Redb; clear `DEFER-PM-05` in `docs/development/plan/plan-20261117-plumbing-misc.md` and sync `COMPATIBILITY.md:283`, `docs/commands/var.md`, `docs/development/commands/var.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/var.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra var GIT_PAGER` and `crates/libra-core/src/utils/pager.rs` follow Git's exact pager precedence: `GIT_PAGER` env > `core.pager` cascaded config (SQLite & Redb) > `PAGER` env > default (`less` / `less -R -F`, or `cat` when disabled via `LIBRA_PAGER=never` / empty / `cat`), and default `LESS=FRX` / `LV=-c` environment handling matches `t7006-pager.sh` (TC-3592, TC-3593, TC-3594, DEFER-PM-05).
  - [x] AC2: `libra var` supports `GIT_SHELL_PATH`, `GIT_CONFIG_SYSTEM`, and `GIT_CONFIG_GLOBAL` (matching Git's lookup/exit-1-when-unset semantics and including them in `libra var -l`), and `libra var -l` also appends repo/cascaded config entries (`<key>=<value>`) in Git's `var -l` format (Body Expected 3 & AC3, PM-25/PM-10 Out of scope).
  - [x] AC3: `libra var BOGUS` (and any unknown variable name) exits non-zero (exit 129/128 matching Git) and prints Git's `usage: git var (-l | <variable>)` diagnostic on stderr instead of the stale `unknown variable 'BOGUS'; supported variables are GIT_COMMITTER_IDENT and GIT_AUTHOR_IDENT` message (`src/command/var.rs:112-115`, Body Expected 4 & AC4).
  - [x] AC4: `libra var GIT_COMMITTER_IDENT`, `GIT_AUTHOR_IDENT`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`, `GIT_DEFAULT_BRANCH`, `GIT_ATTR_SYSTEM`, and `GIT_ATTR_GLOBAL` preserve existing parity (including `t7614-merge-signoff.sh` `expected-signed`), JSON output stays backward-compatible, and all `var_test` + pager tests pass on SQLite and pure-Redb with docs synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::var_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::var_test::/)'`
  - `cargo nextest run --no-tests=fail -p libra-core --lib -E 'test(/^utils::pager::/)'`

### [PLM-12] Issue #1035: Fix check-ignore quote_c_style space-quoting bug (TC-3598 / PM-31) and --quiet fatal wording (TC-3595 / PM-20)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：PM-17 and PM-18 landed line-by-line `--stdin` streaming (`TC-3584`) and subdirectory relative path normalization (`TC-3599..3601`, `TC-3603`). Direct inspection on `bf950be` proves two bugs remain live: (1) `src/command/check_ignore.rs:423` has `ch <= ' '` in `quote_c_style`, wrongly wrapping paths containing ordinary spaces (`"a/b/one two"`, `"a/space dir/x"`) in double quotes and masked by altered test assertions in `tests/command/check_ignore_test.rs:519,531` (breaks TC-3598 / PM-31 AC3 & AC4); (2) `src/command/check_ignore.rs:142` uses `CliError::command_usage("--quiet accepts at most one pathname")` (`error:` prefix + wrong text) instead of `CliError::fatal("--quiet is only valid with a single pathname")` (`fatal:` prefix + Git text, breaking TC-3595 / PM-20).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body TC-3598 (`t0008-ignores.sh#369`) / incomplete PM-31: `src/command/check_ignore.rs:423` has `ch <= ' '` instead of `ch < ' '`, wrongly double-quoting ordinary spaces (`"a/b/one two"`, `"a/space dir/x"`) contrary to Git and PM-31 AC3/AC4, with `tests/command/check_ignore_test.rs:519,531` masking the bug.
  - Body TC-3595 (`t0008-ignores.sh#30`) / PM-20 Out of scope: `check-ignore --quiet one two` requires stderr `fatal: --quiet is only valid with a single pathname` (exit 128), whereas `src/command/check_ignore.rs:142` emits `error: --quiet accepts at most one pathname`.
- **目标文件与锚点**：
  - `src/command/check_ignore.rs:140-147,419-446`
  - `tests/command/check_ignore_test.rs:375-425,506-560`
  - `docs/development/plan/plan-20261117-plumbing-misc.md:2595-2670`
  - `COMPATIBILITY.md:298`
  - `docs/commands/check-ignore.md`
  - `docs/development/commands/check-ignore.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/check-ignore.en.md`
- **实施步骤**：
  1. Fix `quote_c_style` at `src/command/check_ignore.rs:420-445`: change `ch <= ' '` to `ch < ' '` (so ordinary ASCII space `' '` `0x20` never triggers quoting, while control chars `< 0x20`, `0x7f`, `"`, `\\`, and non-ASCII bytes under default `core.quotePath=true` are C-quoted/octal-escaped matching Git's `quote_c_style`).
  2. Fix the `--quiet` multiple-pathname validation at `src/command/check_ignore.rs:140-146`: change `CliError::command_usage("--quiet accepts at most one pathname")` to `CliError::fatal("--quiet is only valid with a single pathname").with_stable_code(StableErrorCode::CliInvalidArguments).with_exit_code(128)` so stderr renders `fatal: --quiet is only valid with a single pathname` (exit 128, TC-3595).
  3. Also audit `src/command/check_ignore.rs` global excludes (`core.excludesFile` / XDG excludes) with `--stdin` and subdirectory invocations to ensure `t0008#369` `globaltwo` entries match Git byte-for-byte under both SQLite and Redb config stores.
  4. Fix the masked expectations in `tests/command/check_ignore_test.rs:516-532` (assert unquoted `a/b/one two`, quoted `\"a/b/one\\\"three\"`, and exact unquoted `::\ta/space dir/x` in AC3/AC4, plus global-excludes `globaltwo` coverage) and assert exact stderr `fatal: --quiet is only valid with a single pathname` (exit 128) in `tests/command/check_ignore_test.rs:377-415`.
  5. Check off `PM-31` and `PM-20` in `docs/development/plan/plan-20261117-plumbing-misc.md` and sync `COMPATIBILITY.md:298`, `docs/commands/check-ignore.md`, `docs/development/commands/check-ignore.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/check-ignore.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `quote_c_style` in `src/command/check_ignore.rs:423` checks `ch < ' '` (NOT `ch <= ' '`), so paths containing ordinary spaces (`a/b/one two`, `a/space dir/x`) are emitted unquoted in `-v --stdin` / `-v -n --stdin`, while control chars (`< 0x20`, `0x7f`), `"`, and `\` (and high bytes `>= 0x80` when `core.quotePath` is true) are C-quoted, matching Git and TC-3598 (`t0008-ignores.sh#369`).
  - [x] AC2: `tests/command/check_ignore_test.rs:518-532` (`check_ignore_stdin_c_quoting`) asserts the unquoted `a/b/.gitignore:1:!on*\ta/b/one two` for AC3 and exact full-line non-matching `::\tnot-ignored\n` + `::\ta/space dir/x\n` for AC4 (removing the bug-masking quoted expectation and weak count-only assertion).
  - [x] AC3: `libra check-ignore --quiet one two` exits 128 and prints `fatal: --quiet is only valid with a single pathname` on stderr (matching Git and TC-3595 `t0008-ignores.sh#30`), verified by `check_ignore_quiet_and_argument_rules` in `tests/command/check_ignore_test.rs:377-415`.
  - [x] AC4: All 7 TCs in #1035 (`TC-3584`, `TC-3595`, `TC-3598`, `TC-3599`, `TC-3600`, `TC-3601`, `TC-3603`) pass regression tests on both SQLite and pure-Redb, `PM-31` and `PM-20` checkboxes in `docs/development/plan/plan-20261117-plumbing-misc.md` are closed, and docs (`COMPATIBILITY.md:298`, `docs/commands/check-ignore.md`, `docs/development/commands/check-ignore.md`, `../libra-backend/apps/tanstack-app/content/docs/commands/check-ignore.en.md`) are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::check_ignore_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::check_ignore_test::/)'`

### [PLM-13] Issue #1046: Deliver I1046-04 dual-track MIDX layout adapter and midx_layout_tc_test.rs to close #1046 (TC-3074/TC-3075)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P0` | **Kind**: `verify_and_test` | **Depends on**: 无
- **基线现状（`bf950be`）**：ALL production code for #1046 (`I1046-01` fsck `--progress`/`--no-progress` booleans, `I1046-02` `pack-objects --index-version`, `I1046-03` `multi-pack-index write`, `I1046-05` MIDX stderr progress lines, `I1046-06` MIDX verification) is ALREADY landed and tested on `bf950be` (`tests/command/fsck_test.rs:1748-2290`, `tests/command/index_pack_test.rs:755-1260`). Only test/adapter card `I1046-04` (`docs/development/plan/issues/1046.md:3060-3139`) remains pending: `tests/command/midx_layout_tc_test.rs` does not exist yet and is not registered in `tests/command/mod.rs`, and the external `../libra-testcases` `cases/lib/tc-midx-layout-adapter.sh` + `tc3074`/`tc3075` routing has not been landed/pinned.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body TC-3074 (`t5319-multi-pack-index.sh#46`) & TC-3075 (`t5319-multi-pack-index.sh#47`) libra-track pass & dual-track gate: pending implementation card `I1046-04` (`docs/development/plan/issues/1046.md:3060-3139`) — `tests/command/midx_layout_tc_test.rs` does not exist and ADR-I1046-02 Option B adapter (`tc-midx-layout-adapter.sh` + `tc3074`/`tc3075` routing) has not been implemented.
- **目标文件与锚点**：
  - `tests/command/midx_layout_tc_test.rs`
  - `tests/command/mod.rs:1155-1170`
  - `tests/command/fsck_test.rs:1748-2290`
  - `tests/command/index_pack_test.rs:755-1260`
  - `docs/development/plan/issues/1046.md:3060-3140`
  - `../libra-testcases/cases/lib/tc-midx-layout-adapter.sh`
  - `../libra-testcases/cases/lib/test-harness-midx-layout.sh`
  - `../libra-testcases/cases/tc3074-fsck-progress/tc3074-fsck-progress.sh`
  - `../libra-testcases/cases/tc3075-fsck-progress/tc3075-fsck-progress.sh`
- **实施步骤**：
  1. In the sibling `../libra-testcases` repository (per ADR-I1046-02 Option B in `docs/development/plan/issues/1046.md:3068-3073`), add `cases/lib/tc-midx-layout-adapter.sh`, `cases/lib/test-harness-midx-layout.sh`, update `cases/tc3074-fsck-progress/tc3074-fsck-progress.sh` & `cases/tc3075-fsck-progress/tc3075-fsck-progress.sh` to route Libra-track invocations to the adapter (keeping Git track on untouched `t5319`), update `cases/lib/README.md` & `libra-git-testcases-spec.md`, commit/push, and record pin `C_TC`.
  2. Create `tests/command/midx_layout_tc_test.rs` and register `mod midx_layout_tc_test;` in `tests/command/mod.rs`, implementing the 5 verification tests (`i1046_git_track_tc3074`, `i1046_git_track_tc3075`, `i1046_libra_track_tc3074`, `i1046_libra_track_tc3075`, `i1046_adapter_rejects_forged_result`): compute SHA-256 of `env!("CARGO_BIN_EXE_libra")`, enforce `LIBRA_BIN=` and `LIBRA_SHA256=` receipts (plus test-repo pin cleanliness check when external harness env is present, or fail-closed guard), and verify both SQLite and pure-Redb builds.
  3. Run all 5 `midx_layout_tc_test` cases plus existing `fsck_issue1046_*` and `pack_objects_issue1046_*`/`midx_write_*` regressions under both default SQLite and `--no-default-features --features storage-redb,storage-queue`.
  4. Update `docs/development/plan/issues/1046.md` (pin literal `C_TC` and `I1046-04` status -> done/complete) and check `tests/SERIAL_REGISTRY.tsv` / `COMPATIBILITY.md:300` (no production CLI change, verify S1/S2/S3 sentences remain intact in `docs/commands/fsck.md`, `docs/development/commands/fsck.md`, `COMPATIBILITY.md:300`, and `../libra-backend/apps/tanstack-app/content/docs/commands/fsck.en.md`).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Git control track passes untouched upstream `t5319-multi-pack-index.sh` #46 (`TC-3074 PASS`) and #47 (`TC-3075 PASS`) using pinned Git `2.56.0.116.g6de20f6092` via `command::midx_layout_tc_test::i1046_git_track_tc3074` and `i1046_git_track_tc3075`.
  - [x] AC2: Libra track passes `TC-3074 PASS` (`--progress` exits 0 with both `Verifying OID order in multi-pack-index` and `Verifying object offsets` on stderr) and `TC-3075 PASS` (`--no-progress` exits 0 with neither progress line) via `cases/lib/tc-midx-layout-adapter.sh`, emitting `LIBRA_BIN=<abs target/debug/libra>` and `LIBRA_SHA256=<computed sha256>` verified against `env!("CARGO_BIN_EXE_libra")` (tested on both SQLite and pure-Redb builds).
  - [x] AC3: Negative control (`command::midx_layout_tc_test::i1046_adapter_rejects_forged_result`) proves the adapter exits non-zero BEFORE printing any `TC-3074 PASS`/`TC-3075 PASS` line when handed a stub binary whose path/SHA-256 or `--version` does not match the freshly built `LIBRA_BIN` receipt.
  - [x] AC4: Existing `I1046-01/02/03/05/06` suites (`fsck_issue1046_*`, `pack_objects_issue1046_*`, `midx_write_*`) remain 100% green under both SQLite and pure-Redb, `I1046-04` is marked done in `docs/development/plan/issues/1046.md`, and `tests/INDEX.md` / `tests/SERIAL_REGISTRY.tsv` (if any serial lane is added) stay synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --test command_test -E 'test(/^command::midx_layout_tc_test::i1046_/) | test(/^command::fsck_test::fsck_issue1046_/) | test(/^command::index_pack_test::(pack_objects_issue1046_|midx_write_)/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::midx_layout_tc_test::i1046_/) | test(/^command::fsck_test::fsck_issue1046_/) | test(/^command::index_pack_test::(pack_objects_issue1046_|midx_write_)/)'`
