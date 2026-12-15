# Refs, Branch, Tag, For-Each-Ref, Update-Ref & Symbolic-Ref — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（13 个）：`#533`、`#541`、`#553`、`#556`、`#675`、`#680`、`#684`、`#685`、`#687`、`#699`、`#700`、`#701`、`#1020`。
> **当前状态（2026-12-08 Wave AH）**：**13/13 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

Inspected `/mnt/data/libra` (`main@bf950be`, Libra-hosted repo with SQLite + pure-Redb dual storage in `crates/libra-core/src/storage/{sqlite,redb}`) against all 13 open issues in `rbt.json` (`RBT-01`..`RBT-13`: `#533`, `#541`, `#553`, `#556`, `#675`, `#680`, `#684`, `#685`, `#687`, `#699`, `#700`, `#701`, `#1020`). All 13 cards require concrete code or test-plus-code work (`kind = "implementation"` across all 13). Code-level verification uncovered four important ground-truth updates vs historical plan docs: (1) `#949` nested annotated tag decoration (`DEP-TG-06` in `#533`) already landed via `LS-01` (`src/command/log.rs:6218-6265`, `tests/command/log_test.rs:6824`), so `#533` only needs end-to-end TC-1713 verification on that sub-item; (2) for `#687` (`RBT-09`), 0-arg `branch -c`/`--copy`/`-C` exit 128 + `branch name required` already landed via `BR-13` (`src/command/branch.rs:570-588,4902`), leaving missing 0-arg regression tests plus the `DEFER-BR-05` >2-arg exit-128 fix; (3) for `#1020` (`RBT-13`), every downstream consumer (`local_client`, `push`, `fetch`, `for_each_ref`, `show_ref_deref`, `log`, `internal/tag`) already supports `TagObject::Blob`/`Tree`, so removing `TagError::NonCommitTarget` in `src/command/tag.rs:1545-1556` is cleanly self-contained; and (4) `COMPATIBILITY.md:236` (`symbolic-ref`) is stale and `GitStore` currently lacks `RefKey::Generic`, writable `RefKey::PseudoRef`, and `list_symbolic_refs`, which form the shared SQLite+Redb foundation for `#541`, `#553`, `#556`, and `#700`.

- **建议波次顺序**：Wave 1 (Foundations & independent fixes — run `RBT-02` and `RBT-13` in parallel; serialize or rebase `src/command/branch.rs` cards cleanly): `RBT-02` (#541 generic `refs/*` & writable pseudo-refs in SQLite+Redb), `RBT-13` (#1020 blob/tree tags), `RBT-05` (#675 worktree `+` marker + `(HEAD detached from <tag>)` via `switch`/`checkout` reflog), `RBT-06` (#680 unconfigured-remote listing + `color.branch.*` cascade/slots), `RBT-07` (#684 `branch -d/-D` & `-r -d/-D` shorthand), `RBT-08` (#685 `branch --edit-description @{-1}` & `checkout -b @{-1}`), `RBT-09` (#687 0-arg `-c/--copy` tests + >2-arg exit 128), `RBT-10` (#699 `--sort=[-]type`). Wave 2 (Consumers of Wave 1): `RBT-01` (#533 remaining `tag` gaps, after `RBT-13`), `RBT-03` (#553 `for-each-ref` arbitrary `refs/*` enumeration, after `RBT-02`), `RBT-04` (#556 `list_symbolic_refs`, `--include-root-refs`, direct overwrite, TC-0347, after `RBT-02`). Wave 3: `RBT-11` (#700 `branch` listing of `refs/heads/*` symrefs + `t3203#32/#33`, after `RBT-04` and `RBT-05`). Wave 4: `RBT-12` (#701 `branch --omit-empty` + `t3203#31/#35`, after `RBT-05` and `RBT-11`). Final closeout gate: dual-backend `cargo nextest run --all` (SQLite default + pure-Redb `--no-default-features --features storage-redb,storage-queue`), `cargo +nightly fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, and `../libra-backend` docs sync.

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `RBT-01` | `#533` | `P0` | `implementation` | RBT-13 | `done / locally-accepted` | libra tag: close remaining #533 gaps (%(trailers)/%(tag), cycle detection, tag D/F + TAG_EDITMSG, pack-refs, GPG interop, fetch --prune --tags & nested decorate verification) |
| `RBT-02` | `#541` | `P0` | `implementation` | - | `done / locally-accepted` | libra update-ref: support writable pseudo-refs, arbitrary refs/* namespaces, HEAD edge ops, stdin symref-* & malformed tag refs (#541) |
| `RBT-03` | `#553` | `P1` | `implementation` | RBT-02 | `done / locally-accepted` | libra for-each-ref: enumerate arbitrary refs/* namespaces (refs/odd/*) and close t6302 --start-after TC-3326..3338 (#553) |
| `RBT-04` | `#556` | `P1` | `implementation` | RBT-02 | `done / locally-accepted` | libra symbolic-ref: add for-each-ref --include-root-refs, direct-ref overwrite, non-refs/heads checkout (TC-0347), and close #556 |
| `RBT-05` | `#675` | `P1` | `implementation` | - | `done / locally-accepted` | libra branch: add worktree '+' marker & color.branch.worktree, tag-relative '(HEAD detached from <tag>)' label, and verify #675 cascades |
| `RBT-06` | `#680` | `P1` | `implementation` | - | `done / locally-accepted` | libra branch: list unconfigured-remote refs in branch -a/-r and complete color.branch.* config cascade & slots (#680) |
| `RBT-07` | `#684` | `P1` | `implementation` | - | `done / locally-accepted` | libra branch: resolve @{upstream}/@{push}/@{-N} in branch -d/-D and -r -d/-D (TC-0185..0187, TC-0200) (#684) |
| `RBT-08` | `#685` | `P1` | `implementation` | - | `done / locally-accepted` | libra branch & checkout: expand @{-1} in --edit-description (TC-0284), checkout -b/-B (TC-0391), and branch name args (#685) |
| `RBT-09` | `#687` | `P2` | `implementation` | - | `done / locally-accepted` | libra branch: test 0-arg -c/--copy/-C/-M (TC-0253, TC-0255) and align >2-arg rename/copy exit 128 (DEFER-BR-05) (#687) |
| `RBT-10` | `#699` | `P1` | `implementation` | - | `done / locally-accepted` | libra branch: support --sort=[-]type sort key (TC-0299) and %(type) parity (#699) |
| `RBT-11` | `#700` | `P1` | `implementation` | RBT-04, RBT-05 | `done / locally-accepted` | libra branch: enumerate refs/heads/* symbolic refs in branch listing/--format and close t3203#32/#33 ahead-behind (#700) |
| `RBT-12` | `#701` | `P1` | `implementation` | RBT-05, RBT-11 | `done / locally-accepted` | libra branch: add --omit-empty (TC-0307) and close t3203#31/#35 detached HEAD --format output (#701; note symref rows in full t3203 depend on RBT-11) |
| `RBT-13` | `#1020` | `P0` | `implementation` | - | `done / locally-accepted` | libra tag: allow lightweight, annotated, and signed tags on non-commit objects (blobs and trees) (#1020) |

## 任务卡明细

### [RBT-01] Issue #533: libra tag: close remaining #533 gaps (%(trailers)/%(tag), cycle detection, tag D/F + TAG_EDITMSG, pack-refs, GPG interop, fetch --prune --tags & nested decorate verification)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — atomic `refs/tags/*` D/F conflict guards (SQLite & Redb) + `TAG_EDITMSG` preservation on failure (`TC-2919`), iterative active-path DFS replace/graft ancestry cycle detection (`TC-2863`), external GPG/SSH tag signing & verification (`TC-2945`/`2955`/`2964`), `%(tag)` & `%(trailers[:opts])` atoms (`TC-2853`/`2932`), `fetch --prune-tags` & wildcard `refs/tags/*` pruning (`TC-1370`/`1371`), and nested tag decorate (`TC-1713`); SQLite + pure-Redb green; **closes `RBT` 13/13 = 100%**) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `RBT-13`
- **基线现状（`bf950be`）**：TG-00..TG-16 (17/17), BR-20 (`%(ahead-behind:<committish>)`), and LS-01 (#949 nested annotated tag decoration in `src/command/log.rs:6218-6265`, tested in `tests/command/log_test.rs:6824`) are landed on bf950be, and `src/command/fetch.rs:6675-6719` has single-refspec `cli_refspec` prune filtering. Still missing on bf950be: (1) `%(trailers)` and `%(tag)` atoms in `src/command/for_each_ref.rs:1540-1851` (line 2946 explicitly rejects `%(trailers)`); (2) replace/graft ancestry cycle detection in `src/command/tag.rs:2028-2060` / `src/command/log.rs:1442-1477` (BFS `commit_set.insert` silently skips cycles); (3) `refs/tags/*` D/F ref conflict guards in `crates/libra-core/src/internal/tag.rs:227-350` + preserving `TAG_EDITMSG` on failure (`src/command/tag.rs:1174` passes `remove_after = true` to `edit_message`, unlinking before `run_create_tag`); (4) `pack-refs` subcommand absent from `src/cli.rs` and `src/command/`; (5) `tag -s`/`-u`/`-v` in `crates/libra-core/src/internal/tag.rs:286-312,594-640` remain vault-PGP-only and ignore `GNUPGHOME`/`user.signingkey`/`gpg.program` (unlike `src/command/commit.rs:6235-7260`); (6) `fetch --prune --tags` tag-destination refspec / multi-refspec prune edge cases (#872) and TC-1370/TC-1371/TC-1713/TG-17 verification tests.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 2 & comment #2: `fetch --prune --tags` with branch (TC-1370) and with refspec (TC-1371) blocked by #872 (`DEP-TG-04`).
  - Body Scenario 6 & comment #6: `log --decorate includes all levels of tag annotated tags` (TC-1713 / #949 `DEP-TG-06`) — code landed via LS-01, needs full TC-1713 end-to-end verification.
  - Comment #1: `If tag cannot be created then tag message file is not unlinked` (TC-2919) — `refs/tags/*` D/F conflict (`foo` vs `foo/bar`, `DEFER-TG-07`) and `TAG_EDITMSG` premature unlinking.
  - Comment #8: `TC-2853` (`tag --list --format=%(trailers)`) and `TC-2932` (`tag -v --format='tagname : %(tag)'`) — missing `%(trailers)` and `%(tag)` atoms (`DEFER-TG-01`).
  - Comment #8: `TC-2863` (`tag --contains=$second --list 'cycle-*'`) — missing replace/graft ancestry cycle detection (`DEFER-TG-06`).
  - Comment #8: `TC-2906` (`tag --list --sort=version:tag vsample-*`) — missing `pack-refs` command (`DEFER-TG-12`).
  - Comment #8: `TC-2945` (`rm -rf gpghome; tag -v`), `TC-2964` (`user.signingkey=BobTheMouse`), `TC-2955` (`tag -u <key-id>`) — GPG interop ignored under `ADR-TG-09`.
  - Pending audit card `issues/533.md#TG-17` (upstream/regression closeout verification).
- **目标文件与锚点**：
  - `src/command/tag.rs:1144-1183,1440-1483,2026-2065`
  - `crates/libra-core/src/internal/tag.rs:203-360,594-640`
  - `src/command/for_each_ref.rs:1540-1863,2946`
  - `src/command/log.rs:1442-1477,6218-6265`
  - `src/command/commit.rs:6235-6560,6792-7260`
  - `src/command/fetch.rs:1945-1975,3842-3853,4350-4376,6675-6720`
  - `src/command/pack_refs.rs`
  - `src/cli.rs`
  - `crates/libra-core/src/storage/sqlite/git_store.rs`
  - `crates/libra-core/src/storage/redb/git_store.rs`
  - `tests/command/tag_test.rs`
  - `tests/command/for_each_ref_test.rs`
  - `tests/command/fetch_test.rs`
  - `tests/command/log_test.rs:6821-6900`
  - `COMPATIBILITY.md:233,240,256`
  - `docs/commands/tag.md`
  - `docs/commands/zh-CN/tag.md`
  - `docs/commands/pack-refs.md`
  - `docs/commands/zh-CN/pack-refs.md`
- **实施步骤**：
  1. Add `%(tag)` (annotated tag header `tag` name; empty for lightweight/non-tag refs) and `%(trailers[:opts])` (extracting RFC822 trailers from unsigned commit/tag message, honoring `only`/`unfold`/`valueonly`/`separator=...`/`key=...`) to `src/command/for_each_ref.rs` (`DUMMY_ATOMS`, `COMMIT_FIELD_ATOMS`, `render_format`, `validate_ref_format`) and update the negative assertion at line 2946.
  2. Add cycle-detecting ancestry walk (three-color DFS or active-path stack over `load_object::<Commit>` + `history_parents` respecting `refs/replace/*` and shallow/grafts) in `src/command/log.rs` (shared helper called from `src/command/tag.rs:2028-2060` for `--contains`/`--no-contains`/`--merged`/`--no-merged`) returning exit 128 `fatal: commit ancestry contains a cycle` on any back-edge.
  3. Enforce `refs/tags/*` D/F namespace conflict checks (`foo` vs `foo/bar`) atomically on both SQLite and Redb in `crates/libra-core/src/internal/tag.rs` and `crates/libra-core/src/storage/{sqlite,redb}/git_store.rs` (matching `Branch::find_df_conflict_*`), and change `src/command/tag.rs:1174` to call `edit_message(..., false)`, unlinking `TAG_EDITMSG` ONLY after `run_create_tag` succeeds (leaving `TAG_EDITMSG` intact on error with Git's hint).
  4. Implement `src/command/pack_refs.rs` (`pack-refs [--all] [--no-prune] [--include <pat>] [--exclude <pat>]`) and wire it into `src/cli.rs` (with `PACK_REFS_EXAMPLES`, Command Groups row, `docs/commands/{,zh-CN/}pack-refs.md`, `COMPATIBILITY.md`, and `../libra-backend`), validating flags and executing cleanly as a DB-backed ref-store maintenance/no-op barrier so TC-2906 passes on both SQLite and Redb.
  5. Extract/reuse external GPG signing & verification helpers from `src/command/commit.rs:6235-7260` (honoring `gpg.program`, `gpg.format=ssh`, `GNUPGHOME`, `user.signingkey`, and explicit `-u <key-id>`) in `crates/libra-core/src/internal/tag.rs` and `src/command/tag.rs`; fall back to vault PGP only when no external GPG config/`GNUPGHOME`/`-u` is active, and fail closed on missing `GNUPGHOME` keyring or invalid signing key (`TC-2945`, `TC-2955`, `TC-2964`).
  6. Audit and fix `src/command/fetch.rs:1945-1975,3842-3853,4350-4376,6675-6720` so `fetch --prune --tags <remote> <branch>` never prunes other refs (TC-1370) and `fetch --prune --tags <remote> <refspec>...` prunes strictly according to the CLI refspec destination(s) (including tag destinations and multi-refspec fetches, TC-1371).
  7. Add end-to-end regression tests covering TC-2853, TC-2932, TC-2863, TC-2919, TC-2906, TC-2945, TC-2955, TC-2964, TC-1370, TC-1371, and TC-1713 in `tests/command/{tag_test,for_each_ref_test,fetch_test,log_test}.rs`, and sync `COMPATIBILITY.md:233,240,256`, `docs/commands/{,zh-CN/}{tag,for-each-ref,pack-refs,fetch}.md`, `docs/development/commands/tag.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra tag --list --format='%(trailers)' <tag>` (TC-2853) and `libra tag -v --format='tagname : %(tag)' <tag>` (TC-2932) render Git-equivalent trailer blocks and annotated tag header names on both `tag` and `for-each-ref`.
  - [x] AC2: `libra tag --contains=<rev>` / `--no-contains` / `--merged` / `--no-merged` detect replace/graft ancestry cycles and exit 128 with `fatal: commit ancestry contains a cycle` (TC-2863) instead of succeeding or looping.
  - [x] AC3: Creating a tag that collides hierarchically with an existing tag (`refs/tags/foo` vs `refs/tags/foo/bar`) fails atomically with exit 128 (`cannot lock ref 'refs/tags/...'`) on SQLite and Redb, and preserves `.libra/TAG_EDITMSG` un-unlinked when creation via editor fails (TC-2919).
  - [x] AC4: `libra pack-refs [--all] [--no-prune]` is registered, satisfies `compat_help_examples_banner` and `compat_matrix_alignment`, exits 0 cleanly on SQLite and Redb repos, and unblocks TC-2906 (`git tag --list --sort=version:tag vsample-*` post-`pack-refs`).
  - [x] AC5: With external GPG (`gpg.program` or `GNUPGHOME` / `user.signingkey` / `-u <key-id>`), `libra tag -s` and `tag -u <key-id>` invoke external GPG signing (failing closed on invalid `user.signingkey=BobTheMouse`, TC-2964), `tag -v` verifies via `GNUPGHOME` (failing when `gpghome` is removed, TC-2945), and `tag -u committer@example.com` signs with the requested key (TC-2955); vault PGP remains the fallback only when external GPG is unconfigured.
  - [x] AC6: `libra fetch --prune --tags <remote> <branch>` (TC-1370) prunes no unrelated tracking refs, `libra fetch --prune --tags <remote> <refspec>` (TC-1371) prunes strictly within the refspec destination (including tag-destination and multi-refspec cases), and `libra log --decorate` displays all levels of nested annotated tags including hidden inner tags (TC-1713).
  - [x] AC7: All `tg*` and newly added tests pass on both SQLite and pure-Redb (`--no-default-features --features storage-redb,storage-queue`), with `COMPATIBILITY.md`, `docs/commands/{,zh-CN/}tag.md`, `pack-refs.md`, `for-each-ref.md`, and `../libra-backend` docs synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::tag_test::/) | test(/^command::for_each_ref_test::/) | test(/^command::fetch_test::.*prune/) | test(=command::log_test::decorate_nested_annotated_tags)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::tag_test::/) | test(/^command::for_each_ref_test::/) | test(/^command::fetch_test::.*prune/) | test(=command::log_test::decorate_nested_annotated_tags)'`
  - `cargo nextest run --test compat_matrix_alignment -E 'test(=compatibility_matrix_matches_cli_commands)'`
  - `cargo nextest run --test compat_help_examples_banner --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-02] Issue #541: libra update-ref: support writable pseudo-refs, arbitrary refs/* namespaces, HEAD edge ops, stdin symref-* & malformed tag refs (#541)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：All 16 local cards in `issues/541.md` (URM-01..10, URC-01, URT-01/02, URH-01/02, URD-01) plus UR-01 and SY-03 are landed on bf950be, supporting `HEAD` (attached deref / detached CAS), `refs/heads/*`, `refs/tags/*`, `refs/remotes/*`, `--stdin`, `-z`, `--create-reflog`, and `--no-deref` on non-HEAD. Still missing on bf950be (verified at `src/command/update_ref.rs:145-151,393,679,840,2150-2154,2191-2206` and `crates/libra-core/src/storage/git_store.rs:296-309`): (1) `DEFER-UR-01` writable pseudo-refs (`CHERRY_PICK_HEAD`, `ORIG_HEAD`, etc.); (2) `DEFER-UR-02` arbitrary `refs/*` namespaces (`refs/notes/*`, `refs/prefetch/*`, `refs/rebase-merge/*`, `refs/bundle/*`, `refs/odd/*`); (3) `DEFER-UR-03` `--no-deref HEAD`, `-d HEAD`, `--stdin delete HEAD`, and unborn `HEAD` creation; (4) `DEFER-UR-04` dereferencing symbolic remote HEAD; (5) `DEFER-UR-05` `--stdin` `symref-*` commands and non-`-z` C-style quoting; (6) `DEFER-UR-06` listing direct detached remote HEAD in `branch`/`show-ref`/`for-each-ref`; (7) `DEFER-UR-07` allowing `refs/tags/*` to reference dangling/malformed tag objects for `fsck --tags`; (8) URA-01/URA-02/CLOSE-541 verification.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 1 & comments #1, #16 (TC-0796), #17 (TC-0969), #20 (TC-3295, TC-3297, TC-3545): writable pseudo-refs (`CHERRY_PICK_HEAD`, `ORIG_HEAD`, `MERGE_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `FETCH_HEAD`, `AUTO_MERGE`) remain rejected (`DEFER-UR-01`).
  - Body Scenario 2 & comments #2, #19 (TC-1714), #20 (TC-2064, TC-2065, TC-3339, TC-3340): arbitrary namespaces (`refs/notes/*`, `refs/prefetch/*`, `refs/rebase-merge/*`, `refs/bundle/*`, `refs/odd/*`) remain rejected (`DEFER-UR-02`).
  - `DEFER-UR-03`: `--no-deref HEAD`, `-d HEAD`, `--stdin delete HEAD`, and unborn `HEAD` creation remain rejected.
  - `DEFER-UR-04`: updating target via symbolic remote `HEAD` remains rejected.
  - `DEFER-UR-05`: `--stdin` `symref-*` commands and non-`-z` C-style quoting remain unsupported.
  - `DEFER-UR-06`: listing direct detached remote `HEAD` in `branch -r`/`-a`, `show-ref`, `for-each-ref` remains unimplemented.
  - Comment #20: TC-3062..TC-3066 (`t1450-fsck.sh #28-#32`) — creating `refs/tags/*` pointing to dangling or malformed tag objects remains rejected (`DEFER-UR-07`).
  - Body Acceptance 4 & pending/blocked audit/closeout cards `URA-01`, `URA-02`, `CLOSE-541`.
- **目标文件与锚点**：
  - `src/command/update_ref.rs:143-178,390-420,570-1100,2115-2220`
  - `crates/libra-core/src/storage/git_store.rs:295-370,1542-1569`
  - `crates/libra-core/src/storage/sqlite/git_store.rs`
  - `crates/libra-core/src/storage/redb/git_store.rs`
  - `crates/libra-core/src/internal/pseudo_ref.rs:49-295`
  - `crates/libra-core/src/internal/notes.rs:1-80`
  - `crates/libra-core/src/internal/db/migration.rs`
  - `sql/migrations/`
  - `src/command/show_ref.rs:251-340`
  - `src/command/log.rs:783-845,6200-6265`
  - `src/command/commit.rs`
  - `src/command/branch.rs:5986-6045`
  - `src/command/worktree/operations.rs`
  - `tests/command/update_ref_test.rs`
  - `tests/command/show_ref_test.rs`
  - `tests/db_migration_test.rs`
  - `COMPATIBILITY.md:276`
  - `docs/commands/update-ref.md`
  - `docs/commands/zh-CN/update-ref.md`
- **实施步骤**：
  1. Extend the dual-backend ref storage model (`crates/libra-core/src/storage/git_store.rs::RefKey`, `UpdateRefBatchTarget`, `crates/libra-core/src/storage/sqlite/git_store.rs`, `crates/libra-core/src/storage/redb/git_store.rs`, plus an idempotent SQLite migration under `sql/migrations/` with matching `*_down.sql` and `crates/libra-core/src/internal/db/migration.rs` + `libra-migrate` support) to store: (a) generic direct refs `RefKey::Generic { name: String }` for arbitrary `refs/*` namespaces (`refs/odd/*`, `refs/prefetch/*`, `refs/rebase-merge/*`, `refs/bundle/*`, `refs/notes/*`, etc.) with SY-14/D/F conflict enforcement, and (b) worktree-scoped writable root/pseudo-refs `RefKey::PseudoRef { name: String, worktree_id: Option<String> }` (for `ORIG_HEAD`, `CHERRY_PICK_HEAD`, `MERGE_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `FETCH_HEAD`, `AUTO_MERGE`), integrated with `crates/libra-core/src/internal/pseudo_ref.rs::WorktreePseudoRefs` (fallback/precedence with sidecars) and `src/command/worktree/operations.rs::gc_worktree_scoped_rows_strict`.
  2. Update `src/command/update_ref.rs::parse_target_ref` (line 2150) and `UpdateRefTarget` (line 145) to accept arbitrary valid `refs/*` names and root pseudo-refs (`DEFER-UR-01`, `DEFER-UR-02`); bridge `refs/notes/*` updates with `crates/libra-core/src/internal/notes.rs` (or let `notes` resolve tree/commit refs stored in generic refs) so TC-2064/TC-2065 work seamlessly; verify `src/command/commit.rs` reads `WorktreePseudoRefs::resolve(PseudoRef::CherryPickHead)` and `MERGE_MSG` for TC-0796/TC-0969.
  3. Implement `DEFER-UR-03` and `DEFER-UR-04` in `src/command/update_ref.rs` and `GitStore::apply_update_ref_batch_atomic`: support `--no-deref HEAD` (direct detach/CAS), `-d HEAD` / `--stdin delete HEAD` (with `--no-deref` or detached), unborn `HEAD` creation (`update-ref HEAD <oid>` creating the unborn branch row + HEAD/branch reflogs atomically), and dereferencing symbolic `refs/remotes/<remote>/HEAD` to update its target remote-tracking branch.
  4. Implement `DEFER-UR-05` in `src/command/update_ref.rs:570-1095` and `GitStore`: add `symref-update`, `symref-create`, `symref-delete`, and `symref-verify` batch ops wired to `symbolic_reference` inside the same atomic SQLite/Redb transaction, and implement Git C-style double-quoted unescaping (`unquote_c_style`) for non-`-z` `--stdin` tokens.
  5. Implement `DEFER-UR-07` in `src/command/update_ref.rs:2191-2206`: for `refs/tags/*`, verify only that `<newvalue>` resolves to an existing object in object storage (preserving raw OID verbatim without rejecting malformed/dangling tag payloads that `fsck --tags` tests in TC-3062..3066 deliberately install).
  6. Implement `DEFER-UR-06` and reader integration across `src/command/show_ref.rs:251-340` (`show-ref --verify CHERRY_PICK_HEAD`, arbitrary `refs/*`, direct detached remote HEAD), `src/command/for_each_ref.rs:340-425` (direct detached remote HEAD), `src/command/branch.rs:5986-6045` (direct detached remote HEAD in `branch -r`/`-a`), `src/utils/util.rs` (`rev-parse` lookup of arbitrary `refs/*` and pseudo-refs), and `src/command/log.rs:783-845,6200-6265` (ensuring `refs/prefetch/*`, `refs/rebase-merge/*`, `refs/bundle/*` stay excluded from default `--decorate` per TC-1714).
  7. Add comprehensive SQLite + Redb tests in `tests/command/update_ref_test.rs`, `tests/command/show_ref_test.rs`, `tests/command/log_test.rs`, `tests/command/commit_test.rs`, `tests/command/fsck_test.rs`, and `tests/db_migration_test.rs` covering TC-0796, TC-0969, TC-1714, TC-2064, TC-2065, TC-3062..3066, TC-3295, TC-3297, TC-3339, TC-3340, TC-3545, and URA-01/URA-02; sync `COMPATIBILITY.md:276`, `docs/commands/{,zh-CN/}update-ref.md`, `docs/development/commands/update-ref.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra update-ref` creates, updates (with CAS/oldoid), verifies, and deletes writable worktree-scoped pseudo-refs (`CHERRY_PICK_HEAD`, `ORIG_HEAD`, `MERGE_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `FETCH_HEAD`, `AUTO_MERGE`); `show-ref --verify CHERRY_PICK_HEAD` succeeds (TC-3545), `rev-parse ORIG_HEAD` / `CHERRY_PICK_HEAD` resolves, and `libra commit -a` / `--reset-author` respects written `CHERRY_PICK_HEAD` + `MERGE_MSG` (TC-0796, TC-0969).
  - [x] AC2: `libra update-ref` (argv and `--stdin`) creates, updates, verifies, and deletes arbitrary `refs/*` namespaces (`refs/notes/*`, `refs/prefetch/*`, `refs/rebase-merge/*`, `refs/bundle/*`, `refs/odd/*`, etc.) atomically on SQLite and Redb with D/F conflict checks and cross-table `symbolic_reference` exclusivity.
  - [x] AC3: `libra log --decorate=full --oneline` hides `refs/prefetch/*`, `refs/rebase-merge/*`, and `refs/bundle/*` while keeping `refs/heads/*`, `refs/tags/*`, `refs/remotes/*` visible (TC-1714); `notes` commands observe `refs/notes/*` updated via `update-ref` (TC-2064, TC-2065).
  - [x] AC4: `update-ref --no-deref HEAD <oid>` detaches HEAD directly, `update-ref -d HEAD` / `--stdin delete HEAD` deletes detached/direct HEAD (matching Git), and `update-ref HEAD <oid>` on unborn HEAD creates the initial attached branch tip (TC-0760..0762, `DEFER-UR-03`).
  - [x] AC5: `update-ref refs/remotes/<remote>/HEAD <oid>` dereferences a symbolic remote HEAD to update its target remote-tracking branch (`DEFER-UR-04`), and direct detached remote HEAD rows are listed in `branch -r`/`-a`, `show-ref`, and `for-each-ref` (`DEFER-UR-06`).
  - [x] AC6: `update-ref --stdin` executes `symref-update`, `symref-create`, `symref-delete`, and `symref-verify` atomically alongside direct ref ops (including `start`/`prepare`/`commit`/`abort`) and decodes non-`-z` C-style quoted refnames/values (`DEFER-UR-05`).
  - [x] AC7: `update-ref refs/tags/<name> <tag-oid>` accepts existing tag objects even with broken links or malformed headers/NUL bytes (unblocking `fsck --tags` fixtures TC-3062..3066, `DEFER-UR-07`), while still rejecting missing OIDs.
  - [x] AC8: All `update_ref_test`, `show_ref_test`, `symbolic_ref_test`, `notes_test`, and `fsck_test` cases pass on SQLite and pure-Redb (`--no-default-features --features storage-redb,storage-queue`), including migration forward/down and `libra-migrate` parity tests.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::update_ref_test::/) | test(/^command::show_ref_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::update_ref_test::/) | test(/^command::show_ref_test::/)'`
  - `cargo nextest run --no-default-features --features storage-sqlite,storage-redb,storage-queue --lib -E 'test(/^storage::/)'`
  - `cargo nextest run --test db_migration_test`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-03] Issue #553: libra for-each-ref: enumerate arbitrary refs/* namespaces (refs/odd/*) and close t6302 --start-after TC-3326..3338 (#553)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `RBT-02`
- **基线现状（`bf950be`）**：All 10 cards in `issues/553.md` (`F553-01..F553-10`) are landed on bf950be (`--start-after` cursor pagination + exit 128 conflict diagnostics, `%(contents:lines=N)`, duplicate `%(then)`/`%(else)` rejection). Still missing on bf950be: `src/command/for_each_ref.rs:340-425` (`run_for_each_ref`) ONLY enumerates `Branch::list_branches_result(None)`, remotes from `ConfigKv::all_remote_configs()`, and `tag::list()`, completely omitting arbitrary `refs/*` namespaces (such as `refs/odd/*` required by `t6302 #48..60`, TC-3326..3338) and unconfigured-remote `refs/remotes/*` (`DEFER-553-01` / `DEP-553-03`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & `DEFER-553-01` / `DEP-553-03`: arbitrary ref namespace enumeration (`refs/odd/*`) in `for-each-ref` required to run original upstream `t6302-for-each-ref-filter.sh` `--start-after` fixtures.
  - Comment #3: TC-3326..TC-3338 (`t6302-for-each-ref-filter.sh #48..60`) on original `refs/odd/*` fixtures (`refs/odd/spot`, `refs/odd/sp`, `refs/odd/parrot`, `refs/odd`, `refs/odd/`, `refs/odd/spotnew`, `refs/odd/spot/new`) remain unverified/unsupported until arbitrary namespace enumeration lands.
- **目标文件与锚点**：
  - `src/command/for_each_ref.rs:320-498,565-625`
  - `crates/libra-core/src/storage/git_store.rs`
  - `tests/command/for_each_ref_test.rs`
  - `COMPATIBILITY.md:233`
  - `docs/commands/for-each-ref.md`
  - `docs/commands/zh-CN/for-each-ref.md`
  - `docs/development/commands/for-each-ref.md`
- **实施步骤**：
  1. Update `src/command/for_each_ref.rs::run_for_each_ref` (lines 340-425) to enumerate all generic direct refs (`RefKey::Generic` under `refs/*`, e.g. `refs/odd/*`, `refs/notes/*`, `refs/prefetch/*`, etc.) when `show_all` is true (using SQLite + Redb dual-backend `GitStore::list_refs` / helper, determining each ref's actual `objecttype` via streaming object-type probe rather than hardcoding `"commit"`).
  2. Also replace the `ConfigKv::all_remote_configs()`-only loop in `src/command/for_each_ref.rs:356-414` with enumeration of ALL persisted `refs/remotes/*` branches and remote `HEAD`s across both SQLite and Redb so remote refs created via `update-ref` without `remote add` are visible, and enumerate resolved `refs/*` entries from `symbolic_reference` (with `%(symref)` populated).
  3. Verify `--start-after=<marker>` byte-order filtering (`src/command/for_each_ref.rs:471-473`) with all `t6302 #48..62` edge cases (`""`, `refs/odd/spot`, `refs/odd/sp`, `refs/odd/parrot`, `refs/odd`, `refs/odd/`, `refs/lost`, `refs/odd/spotnew`, `refs/odd/spot/new`, `--exclude`, `--count`, `--patterns` conflict, `--sort` conflict) and ensure `show_all` deduplicates entries cleanly.
  4. Add full `t6302 #48..62` (TC-3326..3340) integration tests on original `refs/odd/*` fixtures in `tests/command/for_each_ref_test.rs` (running on both SQLite and pure-Redb) and update `COMPATIBILITY.md:233`, `docs/commands/{,zh-CN/}for-each-ref.md`, `docs/development/commands/for-each-ref.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/for-each-ref.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra for-each-ref` (default and `--all`) enumerates arbitrary `refs/*` namespaces (including `refs/odd/spot`, `refs/odd/sp`, `refs/odd/parrot`, `refs/odd/spotnew`, `refs/odd/spot/new`, `refs/notes/*`, etc.) plus unconfigured-remote `refs/remotes/*` and non-dangling `refs/*` symbolic refs in lexicographical byte order.
  - [x] AC2: All 13 upstream `t6302-for-each-ref-filter.sh #48..60` (`TC-3326..3338`) `--start-after` cases pass verbatim on `refs/odd/*` fixtures: empty `--start-after=`, exact match (`refs/odd/spot`), partial prefix (`refs/odd/sp`), lexicographical gap (`refs/odd/parrot`, `refs/lost`), directory prefix with and without trailing slash (`refs/odd`, `refs/odd/`), suffix extension (`refs/odd/spotnew`, `refs/odd/spot/new`), `--exclude`, `--start-after=refs/tags/two`, pattern conflict (`fatal: cannot use --start-after with patterns`, exit 128), and sort conflict (`fatal: cannot use --start-after with custom sort options`, exit 128).
  - [x] AC3: `t6302 #61/#62` (`TC-3339`/`TC-3340`) `update-ref --stdin` creating `refs/odd/spot` + `for-each-ref --start-after` (including post-`pack-refs` if present) passes identically on SQLite and pure-Redb.
  - [x] AC4: `--heads` / `--tags` / `--remotes` explicit filters remain strictly scoped to their respective namespaces without leaking `refs/odd/*` or `refs/notes/*`.
  - [x] AC5: `COMPATIBILITY.md:233`, `docs/commands/{,zh-CN/}for-each-ref.md`, `docs/development/commands/for-each-ref.md`, and `../libra-backend` docs are synced and all `for_each_ref_test` cases pass on SQLite and pure-Redb.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::for_each_ref_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::for_each_ref_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-04] Issue #556: libra symbolic-ref: add for-each-ref --include-root-refs, direct-ref overwrite, non-refs/heads checkout (TC-0347), and close #556

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `RBT-02`
- **基线现状（`bf950be`）**：All 13 coding cards in `issues/556.md` (`SY-01..SY-05`, `SY-07..SY-14`), `URM-01`, and `BR-09` are landed on bf950be (generic `symbolic_reference` CRUD, `DANGLING_HEAD`, `refs/remotes/<r>/HEAD`, `--no-recurse`, `--short`, `-d`, JSON, `branch -d/-m` symref handling, worktree GC). Still missing on bf950be: (1) `for-each-ref --include-root-refs` flag does not exist in `src/command/for_each_ref.rs:56-138` and no `list_symbolic_refs` API exists on `GitStore` or `src/internal/symbolic_ref.rs` (`DEFER-SY-01`, blocking TC-3298); (2) `symbolic-ref` still rejects overwriting an existing direct ref (`src/command/symbolic_ref.rs:300-304` `BlockedByDirect`, `src/internal/symbolic_ref.rs` SY-14 conflict, `DEFER-SY-03`); (3) `checkout` of a branch without `refs/heads/*` prefix (`TC-0347`, `DEFER-SY-05`) is unimplemented (`src/command/checkout.rs:1058-1093`); (4) `DEFER-SY-06` (unmapped 10th TC) and `SY-06`/`CLOSE-556` remain pending; (5) `COMPATIBILITY.md:236` is still stale (`Supports local HEAD only`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body & comments #1, #7 (`TC-3298` `t6302#5`): `--include-root-refs omits dangling symrefs` — `for-each-ref --include-root-refs` and root-level symref enumeration remain unimplemented (`DEFER-SY-01`).
  - Body & comment #1: `checkout a branch without refs/heads/* prefix` (`TC-0347` `t2018#2`) remains unimplemented (`DEFER-SY-05`).
  - `DEFER-SY-03`: `symbolic-ref` overwriting an existing direct ref (including direct remote HEAD) remains rejected.
  - Body & `DEFER-SY-06`: unmapped 10th upstream TC from 0.23.49 summary remains unaudited/unverified, and audit/closeout cards `SY-06` and `CLOSE-556` remain pending/blocked.
  - Stale `COMPATIBILITY.md:236` still claims `symbolic-ref` supports local `HEAD` only.
- **目标文件与锚点**：
  - `src/command/symbolic_ref.rs:146-372`
  - `src/internal/symbolic_ref.rs:900-1050`
  - `src/command/for_each_ref.rs:56-138,320-456`
  - `src/command/checkout.rs:1058-1156`
  - `crates/libra-core/src/internal/head.rs`
  - `crates/libra-core/src/storage/git_store.rs`
  - `crates/libra-core/src/storage/sqlite/git_store.rs`
  - `crates/libra-core/src/storage/redb/git_store.rs`
  - `tests/command/symbolic_ref_test.rs`
  - `tests/command/for_each_ref_test.rs`
  - `tests/command/checkout_test.rs`
  - `COMPATIBILITY.md:233,236`
  - `docs/commands/symbolic-ref.md`
  - `docs/commands/zh-CN/symbolic-ref.md`
  - `docs/development/commands/symbolic-ref.md`
- **实施步骤**：
  1. Add `list_symbolic_refs(scope: &WorktreeScope)` to `src/internal/symbolic_ref.rs` and `GitStore::list_symbolic_refs(worktree_id: Option<&str>)` to `crates/libra-core/src/storage/{git_store,sqlite/git_store,redb/git_store}.rs` (returning shared `refs/*` symrefs plus current worktree's scoped root symrefs, deterministically ordered).
  2. Add `--include-root-refs` to `ForEachRefArgs` (`src/command/for_each_ref.rs:56-138`) and enumerate root refs in `run_for_each_ref`: include `HEAD` (attached or detached, skipping unborn), all resolved worktree pseudo-refs (`ORIG_HEAD`, `CHERRY_PICK_HEAD`, `MERGE_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `FETCH_HEAD`, `AUTO_MERGE`), and root entries from `list_symbolic_refs(scope)` ONLY when they resolve to an existing target object (silently omitting dangling/cyclic root symrefs like `DANGLING_HEAD -> refs/heads/missing`, matching Git `t6302#5` TC-3298 and pattern `*HEAD`).
  3. Implement `DEFER-SY-03` atomic direct-to-symbolic replacement in `src/internal/symbolic_ref.rs::upsert_symbolic_ref`, `crates/libra-core/src/internal/head.rs::set_symbolic_remote_head`, `src/command/symbolic_ref.rs:290-360`, and `crates/libra-core/src/storage/{sqlite,redb}/git_store.rs`: inside a single write transaction, if an exact-name direct ref exists (while still rejecting ancestor/descendant D/F collisions), delete the direct row first (satisfying SY-14 triggers) and insert the symbolic row atomically (with reflog update where applicable).
  4. Implement `DEFER-SY-05` (`TC-0347`, `t/t2018-checkout-branch.sh#2` `checkout a branch without refs/heads/* prefix`): inspect `t2018#2` contract (`git symbolic-ref HEAD refs/foo` / checkout switching off/onto a non-`refs/heads/*` HEAD or remote HEAD symref without panicking or assuming `refs/heads/` prefix), update `src/command/symbolic_ref.rs::set_head_target` (or `Head` / `src/command/checkout.rs:1058-1156` + `src/command/switch.rs`) to accept/preserve valid `refs/...` symbolic HEAD targets when switching/checking out, with full SQLite + Redb parity.
  5. Audit all 10 `#556` failure scenarios (including identifying and covering the 10th upstream TC from `DEFER-SY-06`), add targeted regression tests in `tests/command/{symbolic_ref_test,for_each_ref_test,checkout_test}.rs`, and update stale `COMPATIBILITY.md:236`, `COMPATIBILITY.md:233`, `docs/commands/{,zh-CN/}{symbolic-ref,for-each-ref}.md`, `docs/development/commands/symbolic-ref.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra for-each-ref --include-root-refs` enumerates resolved root-level refs and pseudo-refs (`HEAD`, `ORIG_HEAD`, `CHERRY_PICK_HEAD`, resolved root symrefs) while omitting dangling root symrefs such as `DANGLING_HEAD -> refs/heads/missing` (TC-3298 `t6302#5`, TC-3295 `t6302#2`, TC-3297 `t6302#4` with `*HEAD` pattern).
  - [x] AC2: `list_symbolic_refs` is implemented with SQLite + Redb parity (respecting `WorktreeScope`: shared `refs/*` with `worktree_id = None` + current worktree's scoped root symrefs) and covered by unit tests.
  - [x] AC3: `libra symbolic-ref <name> <target>` atomically replaces an existing direct ref (local branch, tag, generic ref, or direct remote HEAD) with the symbolic ref inside one SQLite/Redb transaction, updating/clearing the direct row without leaving dual representation (`DEFER-SY-03`).
  - [x] AC4: `libra checkout` (and `symbolic-ref HEAD`) handles a branch/HEAD target without `refs/heads/*` prefix cleanly matching Git `t/t2018-checkout-branch.sh#2` (`TC-0347`, `DEFER-SY-05`).
  - [x] AC5: All 10 upstream `#556` failure scenarios (including auditing and verifying the unmapped 10th TC from 0.23.49 / `DEFER-SY-06`, plus TC-0228, TC-0229, TC-0239, TC-0240, TC-0251, TC-0347, TC-3298, `SY-06`) have automated passing regression tests on SQLite and pure-Redb.
  - [x] AC6: Stale `COMPATIBILITY.md:236` (`symbolic-ref`) and `COMPATIBILITY.md:233` (`for-each-ref`) plus `docs/commands/{,zh-CN/}{symbolic-ref,for-each-ref,checkout}.md`, `docs/development/commands/symbolic-ref.md`, and `../libra-backend` docs are synced accurately.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::symbolic_ref_test::/) | test(/^command::for_each_ref_test::/) | test(/^command::checkout_test::.*symref|without_heads/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::symbolic_ref_test::/) | test(/^command::for_each_ref_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-05] Issue #675: libra branch: add worktree '+' marker & color.branch.worktree, tag-relative '(HEAD detached from <tag>)' label, and verify #675 cascades

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`I675-01` (Wave G1) landed `branch -M` and `branch -m -f` force rename (covering Body TC-0153 and comment #12 TC-0246). Still missing on bf950be: (1) `src/command/branch.rs:6614-6639,6930-6968` has no `+ ` linked-worktree prefix marker and no `color.branch.worktree` slot in `BranchListColors` (`DEFER-I675-02`, comment #1 TC-0196); (2) `src/command/switch.rs:5787-5791,5813-5817` and `src/command/checkout.rs:7726` discard the user-supplied target name (`_target`) and write `short_object_id(commit_hash)` into HEAD reflog, and `src/command/branch.rs:7068-7100` (`detached_head_label`) only renders `short_display_hash(&entry.new_oid)` instead of tag/ref-relative `(HEAD detached from fromtag)` (`DEFER-I675-20`/`21`, `DEFER-BR-07`, comments #20/#21 TC-0298/TC-0300); (3) cascade regression verification (`DEFER-I675-03..19`, `DEFER-I675-22..42`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (TC-0196 `t3203-branch-output.sh#36`, `DEFER-I675-02`): `branch --color` lacks `+ ` worktree marker and `color.branch.worktree` color slot.
  - Comments #20 & #21 (TC-0298 `t3203#24` & TC-0300 `t3203#26`, `DEFER-I675-20`/`21` & `DEFER-BR-07`): detached HEAD line prints `(HEAD detached at <7-hex>)` instead of tag-relative `(HEAD detached from fromtag)`.
  - `DEFER-I675-03..19` & `DEFER-I675-22..42`: unverified `branch -M` cascade re-runs across `t3201`, `t3203`, `t6302` (comments #2..#19, #22, #23).
- **目标文件与锚点**：
  - `src/command/branch.rs:5828-6091,6565-6641,6930-6969,7065-7100`
  - `src/command/switch.rs:1400-1425,5768-5826`
  - `src/command/checkout.rs:640-660,1220-1240,7575-7590,7725-7770`
  - `crates/libra-core/src/internal/head.rs`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md:238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. In `src/command/branch.rs`, extend `BranchListEntry` with `checked_out_worktree: bool` (populated in `collect_branch_output` by querying all worktree HEADs via `Head::list_all_local_heads` / `worktree_registry` on both SQLite and Redb, marking branches checked out in ANOTHER worktree while keeping the current worktree's branch marked `current = true`), add `worktree: String` to `BranchListColors` (`DEFAULT_BRANCH_COLOR_WORKTREE = "\x1b[36m"`, reading `color.branch.worktree`), and render `+ ` + `colors.worktree` in `render_branch_output` (lines 6614-6639) and `--column` layout.
  2. Preserve the user-supplied target name in detached-HEAD navigation reflog entries: thread `target_label: Option<&str>` into `src/command/switch.rs::move_to_commit_with_options` (line 5768) and `detach_head_in_place` (line 5808) from `src/command/checkout.rs:648,1226,7580,7726` (passing `_target` instead of discarding it) and `src/command/switch.rs:1408` so detaching onto `fromtag` records `moving from <from> to fromtag` (falling back to `short_object_id(commit_hash)` for raw OIDs or bare `--detach`). Verify `previous_checkout_source` (`switch.rs:431`) and `resolve_prior_branch_name` remain unaffected.
  3. Update `src/command/branch.rs::detached_head_label` (lines 7068-7100) to parse the `to` target from the latest navigation reflog entry (`moving from <from> to <to>`): use `<to>` verbatim when non-empty and not an exact full-length OID (abbreviating raw full OIDs to 7 hex), formatting `(HEAD detached at <label>)` when `entry.new_oid == oid` and `(HEAD detached from <label>)` when `entry.new_oid != oid` (e.g. after committing or resetting from `fromtag`!).
  4. Add integration tests in `tests/command/branch_test.rs` covering TC-0196 (`worktree add` + `branch --color` `+ ` marker & `color.branch.worktree`), TC-0298 (`branch --sort=[-]objectsize` with `(HEAD detached from fromtag)`), TC-0300 (`branch --sort=[-]version:refname` with `(HEAD detached from fromtag)`), plus `branch -M` cascade suites from `t3201`/`t3203`/`t6302` (`DEFER-I675-03..42`), and sync `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: In `libra branch` / `libra branch --color` when a branch (e.g. `branch-two`) is checked out in another linked worktree, that line renders with the `+ ` prefix (instead of `  `) and uses `color.branch.worktree` (default cyan `\x1b[36m` when unset, custom ANSI spec when configured; TC-0196 `t3203#36`).
  - [x] AC2: Detaching HEAD via `libra checkout <tag>` or `libra switch --detach <tag>` (e.g. `fromtag`) records the user-supplied target ref/tag name in the worktree-scoped HEAD reflog (`moving from <from> to fromtag`), and `libra branch` / `branch --format='%(refname)'` renders `(HEAD detached at fromtag)` while at that commit and `(HEAD detached from fromtag)` after advancing/committing on detached HEAD (TC-0298 `t3203#24`, TC-0300 `t3203#26`).
  - [x] AC3: Detaching HEAD onto a raw OID still falls back cleanly to `(HEAD detached at <7-hex>)` / `(HEAD detached from <7-hex>)`, and `switch -` / `checkout -` (`previous_checkout_source`) continues to work without regression.
  - [x] AC4: Dedicated end-to-end regression tests verify the `#675` body (`TC-0153` `t3201#24`), comment #1 (`TC-0196`), comments #20/#21 (`TC-0298`/`TC-0300`), and representative `branch -M` cascade scenarios (`TC-0201..0214`, `TC-0246`, `TC-0271..0303`, `TC-3291..3325`) on both SQLite and pure-Redb.
  - [x] AC5: `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/branch.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::/) | test(/^command::switch_test::.*detach/) | test(/^command::checkout_test::.*detach/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-06] Issue #680: libra branch: list unconfigured-remote refs in branch -a/-r and complete color.branch.* config cascade & slots (#680)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：`BR-03` implemented `color.branch.{current,local,remote}` rendering (`src/command/branch.rs:6930-6968`) and Wave T fixed remote entry coloring. Still missing on bf950be: (1) `src/command/branch.rs::load_remote_branches_with_conn` / `load_remote_branches` (lines 2413-2458) and remote HEAD enumeration (lines 5989-6044) ONLY iterate `ConfigKv::all_remote_configs()` (`remote.<name>.url`), so `refs/remotes/origin/main` created by `update-ref` without `remote add origin` (exact `t3205` fixture in TC-0163 body & TC-0197 comment #1) is silently omitted from `branch -a` and `branch -r`; (2) `DEFER-BR-03` (withdrawn `BR-37`/`BR-38`/`BR-39`): `color_enabled` at lines 6521-6525 ignores `color.branch` / `color.ui` config cascade, `BranchListColors` lacks `upstream` and `plain` slots, detached HEAD at line 6612 hardcodes `.green()` instead of `color.branch.current`, unborn HEAD at line 6567 hardcodes `.green()`, and `--column` (lines 6580-6594) drops all colors.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body (TC-0163 `t3205#4`, Acceptance #3 & #5) & Comment #1 (TC-0197 `t3205#3`, Acceptance #3 & #4): `load_remote_branches` / `load_remote_branches_with_conn` only iterate `ConfigKv::all_remote_configs()`, omitting `refs/remotes/origin/main` created by `update-ref` without `remote.origin.url`.
  - Body title & `DEFER-BR-03` (withdrawn `BR-37`/`BR-38`/`BR-39`): `color.branch`/`color.ui` mode cascade, explicit `--color=auto` vs default, `NO_COLOR`/`TERM=dumb`/`--machine` precedence, `color.branch.upstream` and `color.branch.plain` slots, plus detached HEAD / unborn HEAD / `--column` coloring paths remain unimplemented.
- **目标文件与锚点**：
  - `src/command/branch.rs:2413-2458,5986-6045,6228-6265,6520-6640,6930-6969`
  - `crates/libra-core/src/internal/branch.rs:524-605`
  - `crates/libra-core/src/internal/head.rs`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md:238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. Add `Branch::list_all_remote_branches_result[_with_conn|_with_store]` in `crates/libra-core/src/internal/branch.rs` (SQLite: `Kind = Branch AND Remote IS NOT NULL`; Redb: scan `GitStore::list_refs(None)` for `RefKey::RemoteBranch`), and `Head::list_all_remote_heads_result[_with_conn|_with_store]` in `crates/libra-core/src/internal/head.rs` (SQLite: `Kind = Head AND Remote IS NOT NULL`; Redb: `RefKey::RemoteHead`), so `src/command/branch.rs::load_remote_branches` (lines 2413-2458) and `collect_branch_output` (lines 5989-6044) list ALL remote-tracking branches and remote HEADs regardless of whether `remote.<name>.url` is configured (preserving error propagation on config/storage read failures).
  2. Implement the Git `color.branch` -> `color.ui` config cascade (strict local->global->system) in `src/command/branch.rs` (handling `always`/`true`, `auto`, `never`/`false`, explicit CLI `--color` / `--no-color` precedence, and `NO_COLOR`/`TERM=dumb`/`--machine` guards).
  3. Extend `BranchListColors` (`src/command/branch.rs:6935-6968`) with `upstream` (`color.branch.upstream`, default blue `\x1b[34m`) and `plain` (`color.branch.plain`, default `""`); wire `color.branch.current` onto detached HEAD (line 6612) and unborn HEAD (line 6567), `color.branch.upstream` onto the upstream name inside `-vv` brackets (`branch_verbose_suffix`), and colorized entries in `--column` mode (measuring column width on ANSI-stripped strings in `format_branch_columns` lines 6228-6265 so padding stays aligned).
  4. Add regression tests in `tests/command/branch_test.rs` replicating exact `t3205#3` (TC-0197) and `t3205#4` (TC-0163) WITHOUT `remote add origin` (using `update-ref refs/remotes/origin/main HEAD`), plus `color.branch`/`color.ui` cascade, `color.branch.upstream`/`plain`, detached/unborn, and `--column --color` matrix tests on SQLite and pure-Redb; sync `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: After `libra update-ref refs/remotes/origin/main HEAD` WITHOUT configuring `remote.origin.url`, `libra branch --color -a` (TC-0197 `t3205#3`) and `libra branch --color -v -a` (TC-0163 `t3205#4`) list `<YELLOW>remotes/origin/main<RESET>` (and `branch -r` lists `<YELLOW>origin/main<RESET>`) with verbose name padding to the longest displayed name on both SQLite and Redb.
  - [x] AC2: `branch` honors the full color mode cascade: explicit CLI `--color=<always|auto|never>` / `--no-color` > `color.branch` > `color.ui` (default `auto`), while respecting `NO_COLOR`, `TERM=dumb`, and `--machine`/`--json` suppression rules.
  - [x] AC3: `color.branch.upstream` styles the upstream tracking branch inside `-vv` brackets (`[<upstream>...]`), `color.branch.plain` styles non-current/plain text where Git applies it, and detached HEAD / unborn HEAD / `--column` entries render with their configured color slots while keeping `--column` alignment width computed from ANSI-stripped display width.
  - [x] AC4: Remote HEAD symbolic refs for unconfigured remotes (seeded via `symbolic-ref refs/remotes/<unconfigured>/HEAD ...`) are also listed by `branch -r` and `branch -a`.
  - [x] AC5: All `branch_test` color and remote-listing tests pass on SQLite and pure-Redb, with `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::.*(color|remote|t3205|br03)/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::.*(color|remote|t3205|br03)/)'`
  - `cargo nextest run --lib -E 'test(/^command::branch::tests::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-07] Issue #684: libra branch: resolve @{upstream}/@{push}/@{-N} in branch -d/-D and -r -d/-D (TC-0185..0187, TC-0200) (#684)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0183` `branch -f @{upstream} <commit>` and `@{push}` resolution) is landed via `BR-06`/`25..32`/`40` (`src/command/branch.rs:3327-3362`). Still missing on bf950be: Comment #1 (`TC-0185` `t3204#8`): `BranchMode::DeleteForce` and `BranchMode::DeleteSafe` at `src/command/branch.rs:6153-6172` pass `args.delete` / `args.delete_safe` directly into `delete_branch_impl` / `delete_remote_branch_impl` without resolving `@{upstream}` / `@{u}` / `@{push}` / `@{-N}`, failing with `error: branch '@{upstream}' not found` (and likewise unimplemented for `-r -D @{upstream}` TC-0186, remote-vs-local ambiguity refusal TC-0187, and `-r -D @{-1}` refusal TC-0200).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (TC-0185 `t/t3204-branch-name-interpretation.sh#8`): `libra branch -D @{upstream}` (and `-d`, `@{u}`, `@{push}`) fails with `error: branch '@{upstream}' not found` because `BranchMode::DeleteForce`/`DeleteSafe` bypass `interpret_local_branch_name`.
  - Paired `-r` / remote-upstream delete semantics (`t3204#9` TC-0186 `branch -r -D @{upstream}`, `t3204#10` TC-0187 `branch -D @{upstream}` refusing remote upstream without touching local lookalikes, and `t3204#11` TC-0200 `branch -r -D @{-1}` refusal).
- **目标文件与锚点**：
  - `src/command/branch.rs:3327-3356,3413-3625,6153-6172`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md:238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. Add a helper `interpret_delete_branch_name(raw: &str, remote_mode: bool) -> Result<String, BranchError>` in `src/command/branch.rs` (beside `interpret_local_branch_name` at lines 3327-3356): (a) when `remote_mode == false`, resolve `@{push}` (`util::resolve_push_spec`), `@{upstream}`/`@{u}` (`util::resolve_upstream_spec`), and `@{-N}` (`util::resolve_prior_branch_name`) ONLY when the result is a `refs/heads/<local>` branch; if `@{upstream}`/`@{push}` resolves to `refs/remotes/...`, return `BranchError::DeleteNotFound` (exit 1, refusing to match local lookalike branches `origin/...` or `remotes/origin/...` per TC-0187); (b) when `remote_mode == true`, resolve `@{upstream}`/`@{push}` ONLY when it yields `refs/remotes/<remote>/<branch>` -> `<remote>/<branch>`, and reject local upstream or `@{-N}` with `BranchError::RemoteDeleteNotFound` (exit 1, per TC-0200).
  2. Wire `interpret_delete_branch_name(&branch_to_delete, args.remotes).await?` into `BranchMode::DeleteForce` (line 6153) and `BranchMode::DeleteSafe` (line 6163) before calling `delete_remote_branch_impl` / `delete_branch_impl`.
  3. Add integration tests in `tests/command/branch_test.rs` covering TC-0185 (`branch -D @{upstream}` local delete + `-d` + `@{u}` + `@{push}` + `@{-1}`), TC-0186 (`branch -r -D @{upstream}` remote delete), TC-0187 (`branch -D @{upstream}` refusing remote upstream with lookalike local branches intact), and TC-0200 (`branch -r -D @{-1}` refusal) on SQLite and pure-Redb; sync `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra branch -D @{upstream}` and `libra branch -d @{upstream}` (plus `@{u}`, `<branch>@{upstream}`, `@{push}`, `<branch>@{push}`, and `@{-1}` / `@{-1}@{upstream}`) resolve a local upstream/push/prior branch and delete it (`TC-0185` `t3204#8`, printing `Deleted branch <resolved> (was <short-oid>).`).
  - [x] AC2: When `@{upstream}` resolves to a remote-tracking branch (`refs/remotes/origin/remote-del`), `libra branch -D @{upstream}` (without `-r`) fails non-zero WITHOUT deleting the remote-tracking ref OR any same-named local lookalike branches (`refs/heads/origin/remote-del`, `refs/heads/remotes/origin/remote-del`) (`TC-0187` `t3204#10`).
  - [x] AC3: With `-r`, `libra branch -r -D @{upstream}` and `libra branch -r -d @{upstream}` (plus `@{push}`) resolve a remote-tracking upstream/push ref and delete `origin/remote-del` (`TC-0186` `t3204#9`), while `libra branch -r -D @{-1}` or `-r -D` on a local upstream fails non-zero leaving both remote and local refs untouched (`TC-0200` `t3204#11`).
  - [x] AC4: Error/exit behavior when no upstream is configured or HEAD is detached matches Git cleanly with zero ref mutations.
  - [x] AC5: All new and existing `branch_test` shorthand/delete cases pass on SQLite and pure-Redb, with `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::.*(upstream|push|delete)/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::.*(upstream|push|delete)/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-08] Issue #685: libra branch & checkout: expand @{-1} in --edit-description (TC-0284), checkout -b/-B (TC-0391), and branch name args (#685)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0189` `t3204#16`: `branch --set-upstream-to ... @{-1}` and `branch --unset-upstream @{-1}@{upstream}`) is landed via `BR-07` (`src/command/branch.rs:3349-3356,6128,6198`). Still missing on bf950be: (1) Comment #1 (`TC-0284` `t3204#15`): `BranchMode::EditDescription` at `src/command/branch.rs:6209` passes `Some(branch) => branch.to_string()` verbatim without calling `interpret_upstream_target_branch_name`; (2) Comment #2 (`TC-0391` `t2018#11`): `src/command/checkout.rs:613-626,847-970,5578,5943` validates `new_branch` verbatim via `is_valid_git_branch_name` without expanding `@{-N}`, emitting `'@{-1}' is not a valid branch name`; (3) `DEFER-BR-07`: `interpret_local_branch_name` (`src/command/branch.rs:3327-3345`) does not expand `@{-N}` for `branch <new>` / `branch -f` / `branch -m` / `branch -c`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (TC-0284 `t/t3204-branch-name-interpretation.sh#15`): `libra branch --edit-description @{-1}` fails with `fatal: branch '@{-1}' not found`.
  - Comment #2 (TC-0391 `t/t2018-checkout-branch.sh#11`): `libra checkout -b @{-1}` fails with `fatal: '@{-1}' is not a valid branch name` instead of expanding `@{-1}` to `branch1` and failing with `fatal: a branch named 'branch1' already exists`.
  - `DEFER-BR-07`: `@{-N}` branch-name interpretation outside `--set-upstream-to`/`--unset-upstream` (in `branch` create/`-f`/`-m`/`-c`).
- **目标文件与锚点**：
  - `src/command/branch.rs:3327-3356,3981-4020,4900-4920,6203-6213`
  - `src/command/checkout.rs:613-626,847-970,5569-5605,5936-5970`
  - `tests/command/branch_test.rs`
  - `tests/command/checkout_test.rs`
  - `COMPATIBILITY.md:238,310`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
- **实施步骤**：
  1. Update `BranchMode::EditDescription` in `src/command/branch.rs:6203-6213` to resolve `Some(raw) => interpret_upstream_target_branch_name(raw).await?` (matching `BranchMode::SetUpstream` and `BranchMode::UnsetUpstream`).
  2. Expand `@{-N}` (and `@{-N}@{upstream}` / `@{upstream}` / `@{push}`) in `src/command/branch.rs::interpret_local_branch_name` (line 3327) and in `rename_branch_impl` / `copy_branch_impl` source/dest branch names where Git expands `@{-N}` (`DEFER-BR-07`).
  3. Add `resolve_checkout_new_branch_name(raw: &str) -> Result<String, CheckoutError>` in `src/command/checkout.rs` calling `crate::utils::util::resolve_prior_branch_name(raw)` (plus `@{upstream}`/`@{push}` local-branch expansion if applicable) BEFORE `is_ai_managed_branch` and `is_valid_git_branch_name` in `run_checkout` (`-b`/`-B` paths at lines 613-626, 847-970, including unborn HEAD path `switch_unborn_head_for_checkout_create` at line 5940), so `checkout -b @{-1}` expands `@{-1}` -> `branch1` and reports `fatal: a branch named 'branch1' already exists` (`TC-0391`).
  4. Add integration tests in `tests/command/branch_test.rs` (TC-0284 `branch --edit-description @{-1}`, plus `branch -f @{-1}`) and `tests/command/checkout_test.rs` (TC-0391 `checkout -b @{-1}` existing-branch diagnostic + `-B @{-1}` + deleted prior branch creation) on SQLite and pure-Redb; sync `COMPATIBILITY.md:238,310`, `docs/commands/{,zh-CN/}{branch,checkout}.md`, `docs/development/commands/{branch,checkout}.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `EDITOR=<script> libra branch --edit-description @{-1}` (and `@{-1}@{upstream}`) resolves `@{-1}` to the previous local branch (`desc-branch`), writes `branch.desc-branch.description`, and leaves the current branch's description unset (`TC-0284` `t3204#15`).
  - [x] AC2: After switching `branch1 -> branch2`, `libra checkout -b @{-1}` expands `@{-1}` to `branch1` before branch-name validation and fails with `fatal: a branch named 'branch1' already exists` (exit 128, `TC-0391` `t2018#11`), while `libra checkout -B @{-1}` resets and switches to `branch1` and `checkout -b @{-1}` creates `branch1` if it was deleted.
  - [x] AC3: `libra branch -f @{-1} <commit>`, `libra branch <@{-1}>`, `libra branch -m @{-1} <new>`, and `libra branch -c @{-1} <new>` expand `@{-N}` (and `@{-N}@{upstream}`) consistently (`DEFER-BR-07`), rejecting `@{-N}` when HEAD reflog has no N-th prior branch with a clean diagnostic.
  - [x] AC4: All new and existing `branch_test` and `checkout_test` cases pass on SQLite and pure-Redb, with `COMPATIBILITY.md:238,310`, `docs/commands/{,zh-CN/}{branch,checkout}.md`, `docs/development/commands/{branch,checkout}.md`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::.*(edit_description|prior|upstream|br07)/) | test(/^command::checkout_test::.*prior|branch_b/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::.*(edit_description|prior|upstream|br07)/) | test(/^command::checkout_test::.*prior|branch_b/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-09] Issue #687: libra branch: test 0-arg -c/--copy/-C/-M (TC-0253, TC-0255) and align >2-arg rename/copy exit 128 (DEFER-BR-05) (#687)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0238` `branch -m` 0-arg -> exit 128 + `branch name required`) is landed and tested (`BR-08`, `tests/command/branch_test.rs:5977`). Notably, Comment #1 (`TC-0253` `branch --copy` 0-arg) and Comment #2 (`TC-0255` `branch -c` 0-arg) production parsing ALREADY landed via `BR-13` (`src/command/branch.rs:570-588,771-786,4902,1671` return exit 128 + `fatal: branch name required`), but ZERO dedicated regression tests exist for 0-arg `-c`/`--copy`/`-C`/`-M`. Still missing in production code on bf950be: `DEFER-BR-05` — `BranchError::RenameTooManyArgs` (`src/command/branch.rs:1785-1787,3998,4908`) exits 129 (`CliError::command_usage("too many arguments")`) instead of Git's exit 128 + `too many arguments for a rename/copy operation` (and `-c` reuses the `-m` usage hint).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (TC-0253 `t/t3200-branch.sh#62`): `libra branch --copy` without arguments (code landed via BR-13, lacks regression test & formal verification).
  - Comment #2 (TC-0255 `t/t3200-branch.sh#61`): `libra branch -c` without arguments (code landed via BR-13, lacks regression test & formal verification).
  - `DEFER-BR-05`: `branch -m`/`-M`/`-c`/`-C` with >2 arguments still exits 129 with generic `too many arguments` instead of Git's exit 128 + `too many arguments for a rename/copy operation`.
- **目标文件与锚点**：
  - `src/command/branch.rs:545-589,1538-1541,1671-1674,1785-1788,3990-4000,4900-4910,8105-8115`
  - `tests/command/branch_test.rs:5972-6000`
  - `COMPATIBILITY.md:238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. Update `src/command/branch.rs`: split or parameterize `BranchError::RenameTooManyArgs` (lines 1539, 1785-1787, 3998, 4908) into `RenameTooManyArgs` (exit 128, `CliError::fatal("too many arguments for a rename operation").with_exit_code(128)`) and `CopyTooManyArgs` (exit 128, `CliError::fatal("too many arguments for a copy operation").with_exit_code(128)` with `-c` usage hint), updating any unit test asserting the old `RenameTooManyArgs.to_string()` at line 8110.
  2. Verify 0-arg handling of `branch -m`, `branch -M`, `branch -c`, `branch --copy`, `branch -C`, `branch --copy-force` (including `--json` error envelope and detached HEAD cases) and add explicit regression tests in `tests/command/branch_test.rs` covering TC-0253 (`branch --copy`), TC-0255 (`branch -c`), `-M`/`-C` 0-arg, and >2-arg `branch -m a b c` / `branch -c a b c` on SQLite and pure-Redb.
  3. Sync `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/branch.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra branch -m`, `libra branch -M`, `libra branch -c`, `libra branch --copy`, `libra branch -C`, and `libra branch --copy-force` without arguments all exit 128 with `branch name required` on stderr (`TC-0238`, `TC-0253`, `TC-0255`).
  - [x] AC2: Passing >2 arguments to `libra branch -m`/`-M` exits 128 with `too many arguments for a rename operation`, and passing >2 arguments to `libra branch -c`/`-C`/`--copy` exits 128 with `too many arguments for a copy operation` (`DEFER-BR-05`), leaving all refs/reflogs/config untouched.
  - [x] AC3: All existing `branch_test` rename/copy tests and new 0-arg / >2-arg regression tests pass on SQLite and pure-Redb, with `docs/commands/{,zh-CN/}branch.md`, `COMPATIBILITY.md:238`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::.*(rename_missing|copy_missing|too_many|br08)/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::.*(rename_missing|copy_missing|too_many|br08)/)'`
  - `cargo nextest run --lib -E 'test(/^command::branch::tests::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-10] Issue #699: libra branch: support --sort=[-]type sort key (TC-0299) and %(type) parity (#699)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Body (`TC-0295` `--no-sort --sort=objecttype`) and Comment #1 (`TC-0296` `--sort=-refname --no-sort --sort=objecttype`) are landed via `BR-18`/`BR-19`/`GII-01` (`src/command/branch.rs:7108,7145`, tested in `tests/command/branch_test.rs:9890`). Still missing on bf950be: Comment #2 (`TC-0299` `t/t3203-branch-output.sh#25`) — `parse_branch_sort_key` (`src/command/branch.rs:7140-7158`) still rejects `"type"` and `"-type"` with `error: unsupported sort key 'type'` (and `src/command/for_each_ref.rs` also lacks `type` / `%(type)`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #2 (TC-0299 `t/t3203-branch-output.sh#25`): `libra branch --sort=type` and `--sort=-type` are rejected as `unsupported sort key 'type'` (`parse_branch_sort_key` only accepts `objecttype`).
- **目标文件与锚点**：
  - `src/command/branch.rs:1696-1703,7102-7161,7225-7360`
  - `src/command/for_each_ref.rs:1118-1200,1540-1855`
  - `tests/command/branch_test.rs:9890-9960`
  - `tests/command/for_each_ref_test.rs`
  - `COMPATIBILITY.md:233,238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. Add `BranchSortField::TagHeaderType` in `src/command/branch.rs:7103-7159`, mapping `"type"` (and `"-type"`) in `parse_branch_sort_key`, computing each entry's tag-header `type` string (`""` for commit objects; tag target type string if a ref points to a tag object) in `sort_branch_entries_multi`, tie-breaking equal keys by ascending `refname` regardless of `-` reverse flag, and updating the supported-key hint at line 1701.
  2. Add matching `%(type)` atom and `--sort=[-]type` support in `src/command/for_each_ref.rs` (`DUMMY_ATOMS`, `atoms`, `sort_entries`) so `branch --format="%(type)"` and `for-each-ref --sort=type` stay aligned with Git `ref-filter.c`.
  3. Add `sort_type` integration tests in `tests/command/branch_test.rs` (TC-0299 `--sort=type`, `--sort=-type`, `branch.sort=type`, and `--no-sort --sort=type`) and `tests/command/for_each_ref_test.rs` on SQLite and pure-Redb; sync `COMPATIBILITY.md:233,238`, `docs/commands/{,zh-CN/}{branch,for-each-ref}.md`, `docs/development/commands/branch.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra branch --sort=type` and `libra branch --sort=-type` are accepted (exit 0), evaluate Git's tag-header `type` key (`""` for commit objects, target type string for tag objects), and tie-break equal values by ascending `refname` even for `-type` (`TC-0299` `t3203#25`).
  - [x] AC2: `branch.sort=type` and `branch.sort=-type` config values are accepted, and `--no-sort --sort=type` / `--sort=-refname --no-sort --sort=type` work consistently.
  - [x] AC3: `libra for-each-ref --sort=[-]type` and `%(type)` format atom match Git's tag-header `type` semantics (`""` for commits/blobs/trees; `"commit"`/`"tree"`/`"blob"`/`"tag"` for annotated tags), keeping `branch` and `for-each-ref` sort key tables aligned.
  - [x] AC4: `BranchError::InvalidSortKey` hint (`src/command/branch.rs:1701`) includes `type`, and `sort_objecttype` + new `sort_type` tests pass on SQLite and pure-Redb with docs synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::sort_/) | test(/^command::for_each_ref_test::.*type/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::sort_/) | test(/^command::for_each_ref_test::.*type/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-11] Issue #700: libra branch: enumerate refs/heads/* symbolic refs in branch listing/--format and close t3203#32/#33 ahead-behind (#700)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AD, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `RBT-04`, `RBT-05`
- **基线现状（`bf950be`）**：`BR-19`, `BR-20`, `BR-21`, and `BR-23` (Wave Q) landed repeated `--sort`, `%(ahead-behind:<committish>)`, `--sort=[-]ahead-behind:<rev>`, and OID-based detached HEAD pseudo-entry formatting. Still missing on bf950be: (1) `src/command/branch.rs::collect_branch_output` (lines 5867-5982) never queries `symbolic_reference` (`DEFER-PM-02`), so `refs/heads/ref-to-branch` and `refs/heads/ref-to-remote` are completely missing from `branch` and `branch --format` output; (2) detached HEAD renders `(HEAD detached at <7-hex>)` instead of `(HEAD detached from fromtag)` (`DEFER-BR-07`, delivered by RBT-05); (3) full `t3203#32` (TC-0305) and `t3203#33` (TC-0301) exact-output acceptance tests (`DEFER-BR-02`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance 3-4 (`TC-0301` `t/t3203-branch-output.sh#33`) & Comment #1 Acceptance 3-4 (`TC-0305` `t/t3203-branch-output.sh#32`): pinned upstream `expect` requires `(HEAD detached from fromtag) 0 0` (`DEFER-BR-07`) and symbolic branch entries `refs/heads/ref-to-branch 1 0` and `refs/heads/ref-to-remote 1 0` (`DEFER-PM-02`; `src/command/branch.rs` does not enumerate `symbolic_reference` rows when listing).
  - `DEFER-BR-02`: partial-closure deferral of exact `t3203#32`/`#33` TC acceptance.
- **目标文件与锚点**：
  - `src/command/branch.rs:5828-6091,6538-6564,6614-6640,7029-7046`
  - `src/command/for_each_ref.rs:1645-1660`
  - `src/internal/symbolic_ref.rs`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md:238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. In `src/command/branch.rs::collect_branch_output` (lines 5867-5985), when `matches!(list_mode, BranchListMode::Local | BranchListMode::All)`, call `crate::internal::symbolic_ref::list_symbolic_refs(&WorktreeScope::Main)` (from RBT-04, SQLite + Redb parity) and filter to `refs/heads/*` entries.
  2. For each `refs/heads/<short>` symbolic ref, resolve its target chain via `symbolic_ref::resolve_symbolic_ref` -> target direct ref OID (local branch or remote-tracking branch); skip dangling/cyclic targets cleanly (matching Git), apply all active filters (`--points-at`, `--contains`, `--no-contains`, `--merged`, `--no-merged`, `<pattern>`), and push a `BranchListEntry` carrying `symref_target: Option<String>` (rendering `<short> -> <short-target>` in human non-`--format` mode and passing `symref` into `for_each_ref::render_ref_format_lines` so `%(refname)` is `refs/heads/<short>` and `%(symref)` is populated).
  3. Ensure `sort_entries_default_refname` and `sort_branch_entries_multi` (including `ahead-behind:<rev>` and `-ahead-behind:<rev>` tie-breaking) treat symbolic `refs/heads/*` entries identically to local branches (sorted by full refname `refs/heads/...` alongside local branches, keeping detached HEAD first).
  4. Add full `t3203#32` (TC-0305) and `t3203#33` (TC-0301) exact-expectation integration tests in `tests/command/branch_test.rs` on SQLite and pure-Redb (verifying `(HEAD detached from fromtag) 0 0`, `refs/heads/ref-to-branch`, `refs/heads/ref-to-remote`, ascending & `-ahead-behind:HEAD`); sync `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra branch` (default, `-l`, `-a`, `-v`, `--format`, `--sort`) enumerates non-dangling `refs/heads/*` symbolic references stored in `symbolic_reference` (e.g. `refs/heads/ref-to-branch -> refs/heads/branch-one` and `refs/heads/ref-to-remote -> refs/remotes/origin/branch-one`), resolving each to its target commit OID for `--format`, `%(ahead-behind:<rev>)`, `--sort`, and `--contains`/`--merged`/`--points-at` filters (`DEFER-PM-02`).
  - [x] AC2: In default / `-v` listing, a `refs/heads/<sym>` symbolic branch displays `<sym> -> <short-target>` matching Git (and skips dangling or cyclic symrefs without aborting listing).
  - [x] AC3: On the pinned `t/t3203-branch-output.sh` fixture (detached HEAD from `fromtag`, `branch-one`, `branch-two`, `main`, `refs/heads/ref-to-branch`, `refs/heads/ref-to-remote`), `libra branch --format="%(refname) %(ahead-behind:HEAD)"` (TC-0305 `t3203#32`) and `libra branch --format="%(refname) %(ahead-behind:HEAD)" --sort=refname --sort=[-]ahead-behind:HEAD` (TC-0301 `t3203#33`) match Git's exact output line-for-line, including `(HEAD detached from fromtag) 0 0`, `refs/heads/ref-to-branch 1 0`, and `refs/heads/ref-to-remote 1 0`.
  - [x] AC4: `%(symref)` / `%(symref:short)` inside `libra branch --format` reflects each symbolic branch's target refname.
  - [x] AC5: All new and existing `branch_test` ahead-behind / symref-listing / sort tests pass on SQLite and pure-Redb, with `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::.*(ahead_behind|symref|t3203)/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::.*(ahead_behind|symref|t3203)/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-12] Issue #701: libra branch: add --omit-empty (TC-0307) and close t3203#31/#35 detached HEAD --format output (#701)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05 — `--omit-empty` flag implying list mode and empty-line dropping plus tag-relative detached HEAD `--format` output landed & verified; note `refs/heads/ref-to-*` symref rows in full `t3203` depend on `RBT-11`) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `RBT-05`, `RBT-11`
- **基线现状（`bf950be`）**：`BR-21` (Wave Q) landed detached HEAD pseudo-entry support in `branch --format` with 7-hex OID labels (`src/command/branch.rs:6538-6564`). Still missing on bf950be: (1) Comment #1 (`TC-0307` `t3203#35`, Acceptance 4): `--omit-empty` does not exist in `BranchArgs` (`src/command/branch.rs:651-698`) and `render_branch_output` unconditionally prints empty lines; (2) Body (`TC-0304` `t3203#31`, Acceptance 2-4): depends on `(HEAD detached from fromtag)` (`DEFER-BR-07`, delivered by RBT-05) and `refs/heads/ref-to-*` symref enumeration (delivered by RBT-11).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body TC-0304 (`t/t3203-branch-output.sh#31`, Acceptance 2-4): detached HEAD from tag label `Refname is (HEAD detached from fromtag)` deferred under `DEFER-BR-07` (and `refs/heads/ref-to-*` symrefs from `#556`/`RBT-11`).
  - Comment #1 (`TC-0307` `t/t3203-branch-output.sh#35`, Acceptance 4): `libra branch --omit-empty` flag and empty-line omission are completely missing in `src/command/branch.rs`.
- **目标文件与锚点**：
  - `src/command/branch.rs:651-730,6475-6565`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md:238`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
- **实施步骤**：
  1. Add `#[clap(long = "omit-empty", group = "query")] pub omit_empty: bool` to `BranchArgs` (`src/command/branch.rs:655-660`), include `self.omit_empty` in `implies_list_mode()` (line 717), and pass `args.omit_empty` into `render_branch_output` (line 6475).
  2. In `render_branch_output` (`src/command/branch.rs:6538-6564`), when `format` is `Some(fmt)` and `omit_empty` is `true`, skip printing lines where `line.is_empty()` (matching `src/command/tag.rs` `--omit-empty` and `git branch --format --omit-empty`).
  3. Add exact `t3203#31` (TC-0304) and `t3203#35` (TC-0307) integration tests in `tests/command/branch_test.rs` (testing both without and with `--omit-empty`, including `(HEAD detached from fromtag)` and `refs/heads/ref-to-*` entries) on SQLite and pure-Redb; sync `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra branch --omit-empty` is accepted by `BranchArgs` (implies list mode when combined with `--format`, rejected or validated matching Git if combined with non-list actions) and suppresses empty rendered lines in `branch --format=...` output while preserving blank lines when `--omit-empty` is omitted (`TC-0307` `t3203#35`).
  - [x] AC2: On the `t3203` fixture (detached HEAD from `fromtag`, `ambiguous`, `branch-one`, `branch-two`, `main`), `libra branch --format="Refname is %(refname)"` produces exact `t3203#31` (`TC-0304`) output starting with `Refname is (HEAD detached from fromtag)` (note: `refs/heads/ref-to-branch` / `refs/heads/ref-to-remote` symref rows in full `t3203` depend on `RBT-11`).
  - [x] AC3: On the same fixture, `libra branch --format="%(if:notequals=refs/heads/main)%(refname)%(then)Refname is %(refname)%(end)"` prints a blank line for `refs/heads/main`, and adding `--omit-empty` removes that blank line matching exact `t3203#35` (`TC-0307`) output.
  - [x] AC4: Both TC-0304 and TC-0307 tests pass on SQLite and pure-Redb, with `COMPATIBILITY.md:238`, `docs/commands/{,zh-CN/}branch.md`, `docs/development/commands/branch.md`, and `../libra-backend` synced.
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::branch_test::.*(format|omit_empty|detached|t3203)/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::branch_test::.*(format|omit_empty|detached|t3203)/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [RBT-13] Issue #1020: libra tag: allow lightweight, annotated, and signed tags on non-commit objects (blobs and trees) (#1020)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Completely unimplemented on bf950be (previously deferred via `DEFER-PM-04` / `ADR-PM-05` / `ADR-TT-01`): `src/command/tag.rs:1545-1556` still rejects any target whose peeled `end_type != ObjectType::Commit` with `TagError::NonCommitTarget`. However, all downstream consumers (`crates/libra-core/src/internal/tag.rs:65-75,203-335,1406-1411`, `src/command/tag.rs:2373-2485`, `for_each_ref.rs:615-619`, `show_ref_deref.rs:19-64`, `log.rs:1951-1952`, `push.rs:2963-3108`, `fetch.rs:4263`, `local_client.rs:2177-2214`) ALREADY support `TagObject::Tree` and `TagObject::Blob` (landed for `update-ref refs/tags/*` in `URT-01`/`URT-02`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Entire body (TC-1956 `t6422-merge-rename-corner-cases.sh#20-#23`): lightweight and annotated tags on blobs/trees remain refused with `TagError::NonCommitTarget` (`DEFER-PM-04` / `ADR-PM-05` / `ADR-TT-01` / `DEFER-TT-01` / `DEP-TG-07` / `DEP-RL-03`).
  - Comment #1: TC-2857 (`t7004#84` blob tag), TC-2961 (`t7004#124` signed tree tag `HEAD^{tree}`), TC-2962 (`t7004#125` signed blob tag `HEAD:foo`), TC-2999 (`t7004#229` blob tag), and TC-3507 (`t6102#22` annotated tree tag) all remain blocked by `TagError::NonCommitTarget`.
- **目标文件与锚点**：
  - `src/command/tag.rs:780-785,1005-1015,1504-1575,2370-2510`
  - `crates/libra-core/src/internal/tag.rs:203-360,1390-1425`
  - `tests/command/tag_test.rs:3470-3660`
  - `COMPATIBILITY.md:240`
  - `docs/commands/tag.md`
  - `docs/commands/zh-CN/tag.md`
  - `docs/development/commands/tag.md`
- **实施步骤**：
  1. In `src/command/tag.rs::resolve_tag_target` and `resolve_and_peel_tag_target` (lines 1504-1575), remove the `end_type != ObjectType::Commit` refusal (`TagError::NonCommitTarget` at lines 781-782, 1008, 1545-1550) and determine the direct (unpeeled) `ObjectType` of `id` (via streaming type probe `storage.get_object_type_streaming(&id, ...)` or returning `(id, direct_type)` while still verifying any tag chain via `peel_to_non_tag_typed` so corrupt/broken/cyclic tag chains remain fail-closed), returning `Ok(tag::TagTarget { id, kind: direct_type })`.
  2. Verify `src/command/tag.rs::tag_object_to_list_entry` (lines 2470-2510), `tag_points_at_matches` (line 2370), `tag_filter_commit` (line 2420), `tag -n`, `tag --format`, `tag -v`, and `crates/libra-core/src/internal/tag.rs::create_with_target_and_reflog` (lines 203-335, including reflog subject line for blob/tree targets) handle lightweight, annotated, and signed tags targeting blobs, trees, and tags-of-blobs/trees cleanly on both SQLite and Redb.
  3. Verify `libra rev-list --objects` / `cat-file -t` / `show-ref -d --tags` / `for-each-ref --tags` / `fsck` with annotated & lightweight blob/tree tags (including TC-3507 `t6102#22` annotated tag on tree).
  4. Replace the old `NonCommitTarget` rejection assertions in `tests/command/tag_test.rs:3470-3655` and add comprehensive tests covering TC-1956 (blob lightweight & annotated tags + `cat-file -t`), TC-2857, TC-2961 (`tag -s HEAD^{tree}`), TC-2962 (`tag -s HEAD:foo`), TC-2999, and TC-3507 on SQLite and pure-Redb; update `COMPATIBILITY.md:240`, `docs/commands/{,zh-CN/}tag.md`, `docs/development/commands/tag.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/tag.en.md` (marking `ADR-TT-01` / `ADR-PM-05` superseded).
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra tag <name> <blob-oid>` and `libra tag <name> <tree-oid>` (including `HEAD^{tree}`, `HEAD:foo`, and tags pointing to tags of blobs/trees) exit 0, create lightweight tags pointing directly at the blob/tree OID, and `libra cat-file -t <name>` prints `blob` / `tree` (TC-1956, TC-2857, TC-2999).
  - [x] AC2: `libra tag -a -m <msg> <name> <blob|tree>` and `libra tag -s -m <msg> <name> HEAD^{tree}` / `HEAD:foo` exit 0, create annotated/signed tag objects whose header records `type blob` or `type tree` and `object <oid>`, and `libra tag -v` verifies them cleanly (TC-2961, TC-2962, TC-3507).
  - [x] AC3: `libra tag` (list, `-l`, `-n`, `--format`, `--sort`, `--points-at`) lists blob/tree tags cleanly (and `--contains`/`--no-contains`/`--merged`/`--no-merged` exclude non-commit tags without error, matching Git), and `libra tag -d` deletes them cleanly on both SQLite and Redb.
  - [x] AC4: Missing/unresolvable object specs and corrupt/broken tag chains still fail closed with existing diagnostics and exit codes.
  - [x] AC5: Former `NonCommitTarget` refusal tests (`tests/command/tag_test.rs:3470-3655`) are updated to assert Git-parity blob/tree tag support, new tests cover TC-1956, TC-2857, TC-2961, TC-2962, TC-2999, TC-3507 plus `show-ref`/`for-each-ref`/`cat-file`/`rev-list` interoperability on SQLite and pure-Redb, and `COMPATIBILITY.md:240`, `docs/commands/{,zh-CN/}tag.md`, `docs/development/commands/tag.md`, and `../libra-backend` remove the superseded non-commit restriction (`ADR-TT-01`/`ADR-PM-05`).
- **验证命令**：
  - `cargo nextest run --test command_test -E 'test(/^command::tag_test::/) | test(/^command::rev_list.*unexpected|tag/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::tag_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`
