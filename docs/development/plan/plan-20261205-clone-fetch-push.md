# Clone, Partial-Clone, Fetch, Push & Remote — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（26 个）：`#530`、`#531`、`#683`、`#710`、`#719`、`#722`、`#740`、`#741`、`#744`、`#746`、`#748`、`#749`、`#750`、`#751`、`#752`、`#753`、`#756`、`#865`、`#876`、`#877`、`#878`、`#879`、`#976`、`#997`、`#1000`、`#1036`。
> **当前状态（2026-12-08 Wave AH）**：**26/26 `done / locally-accepted`（100% 闭环）**。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

Audit of all 26 open Clone, Partial-Clone, Fetch, Push & Remote issues (CFP-01..CFP-26) against `/mnt/data/libra` (`main@bf950be`) confirms that ALL 26 cards still require real implementation work (zero cards are pure `verify_and_test`), because even after Waves R–Z landed adjacent areas (`update-ref` atomic Redb, `checkout/switch/restore`, `trace`, `trace2`, `pull`), specific gaps in both Issue bodies and follow-up comments remain open in `src/command/{clone,fetch,push,pull,init,rev_parse,update_ref,merge,checkout,switch,branch,bundle}.rs`, `src/cli.rs`, `src/utils/{trace,trace2}.rs`, `src/internal/protocol/`, and `crates/libra-core/src/{internal/pseudo_ref,utils/util}.rs`. Highlights verified directly in code on `bf950be`: (1) `fetch.rs:3944,3993` hardcode `fetch_head_records: Vec::new()` on dry-run and up-to-date paths (breaking #878), `fetch.rs:2258` returns early before writing `FETCH_HEAD` on `fetch --all` partial failure (#865), `fetch.rs:4316` leaks auto-followed tags into `FETCH_HEAD` (#976), `fetch.rs:2710,2831` still rejects tag sources without explicit destinations (#997), `fetch.rs:6681` misses custom-namespace pruning (#722), and `fetch.rs:1953` lacks multi-refspec runtime rollback while `merge.rs:5719` / `pseudo_ref.rs:374` only expand one `FETCH_HEAD` candidate (#1000); (2) `push.rs:1548,2705` skips lease evaluation under `--force` so fast-forward stale-lease overrides never emit `(forced update)` (#1036), `push.rs:1115` still lacks `push.default` fallback (#683/#531), `push.rs:863,163` lack `+<refspec>`, `--signed=<val>`, `--receive-pack`, and `remotes.<group>` (#710/#877), and `switch.rs:798` still emits `Hint: use 'libra switch -t'` for both `checkout` and `switch` (#710); (3) `clone.rs` still has `mirror`+`branch` bogus `refs/remotes/origin/*` (#749), `_detached/*` refspec deviation (#753), `sparse:oid=` error wording + non-Libra bypass (#748), `--reference` disabled under `--no-local` / single-ref / no gitfile (#751), `-c remote.<name>.fetch` ordering (#752), `UnsupportedShallowLocalLibra` blocking `--depth --revision` (#741), missing `--upload-pack` (#744), missing `GIT_TRACE` pack-objects filter line & network `--filter` (#746), `enforce_sparse_checkout_guard` & `ensure_sparse_merge_supported` blocking `t6421#2/#3` (#756), `pointer_layout_permits` blocking separate-git-dir writes & `init --bare --separate-git-dir` wording (#740), `--ref-storage-format=files|reftable` refusal (#750), and umbrella `#530`/`#531` deferrals (`refs/bundles/*`, `GIT_TRACE_PACKET`/`GIT_TRACE_PACKFILE`, bare `refs/heads/*`, `--recurse-submodules`, partial push exit 1, TTY progress). All 26 cards enforce SQLite + pure-Redb dual-backend parity and `COMPATIBILITY.md` / `docs/commands/` / `libra-backend` docs sync.

- **建议波次顺序**：Execute in 3 clean dependency-ordered waves to maximize parallel throughput and minimize merge conflicts on `clone.rs`, `fetch.rs`, and `push.rs`:
- Wave 1 (Foundational P0/P1 surgical fixes & unblocking primitives — 16 cards with zero intra-plan blockers; serialize edits per shared command file):
  - `fetch.rs` lane: CFP-21 (#878) -> CFP-23 (#976) -> CFP-06 (#722) -> CFP-12 (#749) -> CFP-16 (#753)
  - `push.rs` lane: CFP-26 (#1036) -> CFP-03 (#683) -> CFP-04 (#710) -> CFP-20 (#877)
  - `clone.rs` / `init.rs` / `protocol` lane: CFP-07 (#740) -> CFP-15 (#752) -> CFP-08 (#741) -> CFP-09 (#744) -> CFP-10 (#746) -> CFP-13 (#750)
  - `checkout.rs` lane (fully parallel): CFP-05 (#719)
- Wave 2 (Dependent feature completions — 8 cards):
  - `fetch.rs` / `pull.rs` / `merge.rs` / `update_ref.rs`: CFP-18 (#865, after CFP-21), CFP-22 (#879, after CFP-21), CFP-24 (#997, after CFP-23), CFP-25 (#1000, after CFP-23), CFP-19 (#876, after CFP-06)
  - `clone.rs` / `sparse`: CFP-14 (#751, after CFP-07), CFP-11 (#748, after CFP-10), CFP-17 (#756, after CFP-10)
- Wave 3 (Umbrella integration, remaining deferrals & rerun closeout — 2 cards):
  - CFP-01 (#530, after CFP-07, CFP-08, CFP-13, CFP-15, CFP-17)
  - CFP-02 (#531, after CFP-03, CFP-04, CFP-20, CFP-26)
- Final Closeout Gate: `cargo +nightly fmt --all --check`, `cargo clippy --all-targets --all-features -- -D warnings`, dual-backend `cargo nextest run --no-default-features --features storage-sqlite` AND `--features storage-redb,storage-queue`, plus `compat_matrix_alignment` and `libra-backend` docs drift check.

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `CFP-01` | `#530` | `P2` | `implementation` | CFP-07, CFP-08, CFP-13, CFP-15, CFP-17 | `done / locally-accepted` | Close clone umbrella #530: bundle-uri refs/trace/http/thin, GIT_TRACE_PACKFILE, bare refs/heads/* mapping, recursive submodule clone, and CLN-09 verification |
| `CFP-02` | `#531` | `P2` | `implementation` | CFP-03, CFP-04, CFP-20, CFP-26 | `done / locally-accepted` | Close push umbrella #531: partial push exit 1, --all on detached/empty repo, push -u fallback & anonymous targets, TTY progress lines, and PS-05 verification |
| `CFP-03` | `#683` | `P0` | `implementation` | - | `done / locally-accepted` | Support push.default fallback, push -u :delete / HEAD, push tag shorthand, and branch --delete-merged (#683) |
| `CFP-04` | `#710` | `P1` | `implementation` | - | `done / locally-accepted` | Align DWIM multi-remote track hints and add push +<refspec>, --signed=<val>, --receive-pack/push-cert hooks (#710) |
| `CFP-05` | `#719` | `P0` | `implementation` | - | `done / locally-accepted` | Allow checkout -b/-B <new> <start-point> from unborn HEAD when index matches start-point (#719) |
| `CFP-06` | `#722` | `P0` | `implementation` | - | `done / locally-accepted` | Prune stale refs in custom fetch destination namespaces under --prune and --refmap="" (#722) |
| `CFP-07` | `#740` | `P1` | `implementation` | - | `done / locally-accepted` | Support pointer-layout write commands, gitfile --reference resolution, and init --bare --separate-git-dir diagnostics (#740) |
| `CFP-08` | `#741` | `P1` | `implementation` | - | `done / locally-accepted` | Enable local-Libra shallow clone/fetch for --depth --revision and full-OID --revision (#741) |
| `CFP-09` | `#744` | `P1` | `implementation` | - | `done / locally-accepted` | Support clone -u/--upload-pack custom upload-pack execution and remote.<name>.uploadpack persistence (#744) |
| `CFP-10` | `#746` | `P1` | `implementation` | - | `done / locally-accepted` | Emit GIT_TRACE pack-objects --filter=combine line, support general repeated --filter combinations, and add network --filter negotiation (#746) |
| `CFP-11` | `#748` | `P0` | `implementation` | CFP-10 | `done / locally-accepted` | Fix sparse:oid error wording ('main:no-such-name') and validate sparse filters on non-Libra Git and network remotes (#748) |
| `CFP-12` | `#749` | `P0` | `implementation` | - | `done / locally-accepted` | Fix clone --single-branch --branch <branch> --mirror bogus refs/remotes/origin/* and HEAD selection (#749) |
| `CFP-13` | `#750` | `P1` | `implementation` | - | `done / locally-accepted` | Support --ref-storage-format=files\|reftable\|garbage in clone & init, env precedence/reinit guard, and rev-parse --show-ref-storage-format (#750) |
| `CFP-14` | `#751` | `P1` | `implementation` | CFP-07 | `done / locally-accepted` | Honor clone --reference with --no-local, multiple deduplicated references, and gitfile paths (#751) |
| `CFP-15` | `#752` | `P1` | `implementation` | - | `done / locally-accepted` | Apply clone -c remote.<name>.fetch=<refspec> overrides during initial clone fetch (#752) |
| `CFP-16` | `#753` | `P0` | `implementation` | - | `done / locally-accepted` | Stop writing _detached/* refspec on clone --single-branch from detached HEAD and honor empty remote.<name>.fetch in fetch (#753) |
| `CFP-17` | `#756` | `P1` | `implementation` | CFP-10 | `done / locally-accepted` | Support sparse checkout/switch/reset/restore, general sparse partial-clone merge with renames/modifications, and GIT_TRACE2_PERF fetch_count (#756) |
| `CFP-18` | `#865` | `P0` | `implementation` | CFP-21 | `done / locally-accepted` | Preserve FETCH_HEAD, pack pin release, and output for succeeding remotes on fetch --all partial failure and complete FP-11 AC5-AC8 (#865) |
| `CFP-19` | `#876` | `P0` | `implementation` | CFP-06 | `done / locally-accepted` | Support arbitrary refs/* in update-ref (refs/pull/42/head) and verify end-to-end clone/remote-add/fetch-prune (#876) |
| `CFP-20` | `#877` | `P1` | `implementation` | - | `done / locally-accepted` | Support remotes.<group> expansion and --atomic group rejection in push plus TC-2158/TC-2266 tests (#877) |
| `CFP-21` | `#878` | `P0` | `implementation` | - | `done / locally-accepted` | Fix fetch stderr reporting, FETCH_HEAD plan lines (incl. --dry-run and --no-write-fetch-head), and complete FP-13 AC1-AC8 (#878) |
| `CFP-22` | `#879` | `P1` | `implementation` | CFP-21 | `done / locally-accepted` | Emit '! <old> <new> <ref>' rejection lines in fetch --porcelain (#879) |
| `CFP-23` | `#976` | `P0` | `implementation` | - | `done / locally-accepted` | Exclude auto-followed tags from FETCH_HEAD and preserve CLI remote spelling ('.') in FETCH_HEAD descriptions (#976) |
| `CFP-24` | `#997` | `P0` | `implementation` | CFP-23 | `done / locally-accepted` | Allow fetch/pull to use tags (and non-heads refs) as refspec sources without an explicit destination (#997) |
| `CFP-25` | `#1000` | `P0` | `implementation` | CFP-23 | `done / locally-accepted` | Make multi-refspec fetch atomic on runtime failures, test --dry-run, and expand FETCH_HEAD into octopus merge (#1000) |
| `CFP-26` | `#1036` | `P0` | `implementation` | - | `done / locally-accepted` | Mark fast-forward stale-lease overrides as '(forced update)' under --force and complete FP-06/FP-21 regression coverage (#1036) |

## 任务卡明细

### [CFP-01] Issue #530: Close clone umbrella #530: bundle-uri refs/trace/http/thin, GIT_TRACE_PACKFILE, bare refs/heads/* mapping, recursive submodule clone, and CLN-09 verification

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `refs/bundles/*` persistence across SQLite/Redb, `fetch.bundleURI`/`fetch.bundleCreationToken`, bounded streaming HTTP/HTTPS bundle URIs + nested lists + SSRF guard + server protocol v2 `bundle-uri` (`transfer.bundleURI=true`), incremental `bundle create A..B`/`^A B`, thin bundle completion, `GIT_TRACE_PACKET`/`GIT_TRACE_PACKFILE`, bare clone direct `refs/heads/*` mapping `DEFER-CLN-08`, submodule clone filter propagation `--[no-]also-filter-submodules`/`clone.filterSubmodules`/`--reference-if-able` alternate lookup; SQLite + pure-Redb green) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: `CFP-07`, `CFP-08`, `CFP-13`, `CFP-15`, `CFP-17`
- **基线现状（`bf950be`）**：Partial on bf950be. Historical cards CLN-01..08/10 and CL-01..28 landed tag start-point (`-b <tag>`), local/file:// `--bundle-uri` object installation (`src/command/bundle.rs:3592`), bare `<name>.git` inference (`src/command/clone.rs:415-422`), `--revision` bare, `--separate-git-dir` basic relocation, `-c clone.defaultRemoteName`, and `--sparse` initial cone checkout. Still missing on bf950be: (1) `--recurse-submodules`/`--recursive` explicitly fail with `CloneError::RecurseSubmodulesUnsupported` (`src/command/clone.rs:1154,1292`) and `--[no-]also-filter-submodules`/`--shallow-submodules`/`--remote-submodules`/`-j` are absent from `CloneArgs`; (2) `bundle_uri` never writes `refs/bundles/*` refs (`DEFER-CLN-01`), never persists `fetch.bundleURI`/`fetch.bundleCreationToken` (`DEFER-CLN-04`), rejects `http`/`https` (`src/command/bundle.rs:3599`, `DEFER-CLN-03`), lacks nested bundle lists (`DEFER-CLN-05`), server `bundle-uri` capability (`DEFER-CLN-06`), thin bundle install (`DEFER-CLN-07`), and incremental bundle rev-ranges (`DEP-CLN-05`); (3) `GIT_TRACE_PACKET` (`DEFER-CLN-02`) and `GIT_TRACE_PACKFILE` are completely unimplemented; (4) `clone --bare` still runs `setup_repository` (`src/command/clone.rs:3045`) leaving `refs/remotes/origin/*` instead of direct `refs/heads/*` mapping (`DEFER-CLN-08`); (5) `CLN-09` rerun audit is still pending; (6) child gaps in `-c remote.<name>.fetch`, `--sparse` checkout/merge, `--separate-git-dir`, `--revision --depth`, and `--ref-storage-format` are tracked by `CFP-15`, `CFP-17`, `CFP-07`, `CFP-08`, and `CFP-13`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 1 & Comment #1 (25 cases): 22 non-tag-start cases (DEP-CLN-06), `GIT_TRACE_PACKFILE` producing a usable pack, and bare-clone direct `refs/heads/*` mapping without `refs/remotes/origin/*` (DEFER-CLN-08).
  - Body Scenario 2 & Comment #2 (11 cases): `--recurse-submodules` and `--[no-]also-filter-submodules` (plus `clone.filterSubmodules`, `--shallow-submodules`, `--remote-submodules`, `-j`) currently refused via `LBR-UNSUPPORTED-001` instead of cloning submodules.
  - Body Scenario 6 & Comment #6 (2 cases): `--recursive` and missing nested submodule alternates in `--reference-if-able` mode currently refused via `LBR-UNSUPPORTED-001`.
  - Body Scenario 7 & Comment #7 (2 cases): `clone -c remote.<remote>.fetch=<refspec>` taking effect on initial fetch (DEFER-CL-07; delivered via dependency CFP-15).
  - Body Scenario 8 & Comment #8 (2 cases): `clone --sparse` checkout/switch/reset/merge support for `t6421#2` (DEFER-CL-04; delivered via dependency CFP-17).
  - Comments #11-#15 (TC-0641..0645 / `t5558-clone-bundle-uri.sh` #17-#21): `refs/bundles/heads/*` creation (DEFER-CLN-01), `GIT_TRACE_PACKET` `clone> have` / no-`want` traces (DEFER-CLN-02), `fetch.bundleURI`/`fetch.bundleCreationToken` persistence (DEFER-CLN-04), incremental bundle rev-range creation (DEP-CLN-05), plus DEFER-CLN-03 (http/https bundle URI), DEFER-CLN-05 (nested bundle lists), DEFER-CLN-06 (server `bundle-uri` capability), DEFER-CLN-07 (thin bundle install).
  - Body Acceptance 4 & Historical Cards: `CLN-09` external rerun audit for the 9 mapped TCs and `DEFER-CL-02` (`init --separate-git-dir` & pointer-layout commands, via CFP-07).
- **目标文件与锚点**：
  - `src/command/clone.rs:66-330,2601-2626,3042-3064,3424-4010`
  - `src/command/bundle.rs:1098-1170,1905-2750,3592-3665`
  - `src/command/fetch.rs:3429-3500,4005-4240`
  - `src/internal/protocol/mod.rs:487-560`
  - `src/internal/protocol/local_client.rs:810-1000,2025-2075`
  - `src/internal/protocol/v2/mod.rs`
  - `tests/command/clone_test.rs`
  - `tests/command/bundle_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/commands/_compatibility.md:110-160`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/development/commands/clone.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
- **实施步骤**：
  1. 1. Bundle URI refs & config (`DEFER-CLN-01`, `DEFER-CLN-04`): in `src/command/bundle.rs::bundle_uri::apply_bundle_uri` and `src/command/clone.rs:2606-2625`, persist verified bundle heads under `refs/bundles/<ref>` via `RefKey::LocalBranch { name: "refs/bundles/..." }` (SQLite `kind='Branch', remote=None` + Redb `RefKey::LocalBranch`) and write `fetch.bundleURI` and `fetch.bundleCreationToken` (highest applied creationToken) via `ConfigKv::set` on both backends.
  2. 2. Bundle URI transport & format completeness (`DEFER-CLN-03`, `DEFER-CLN-05`, `DEFER-CLN-06`, `DEFER-CLN-07`, `DEP-CLN-05`): extend `src/command/bundle.rs` to fetch `http://`/`https://` bundle URIs via `reqwest` (respecting credential redaction and size budgets), recursively resolve nested bundle lists, support prerequisite/thin bundle creation (`bundle create <file> A..B`) and incremental thin bundle verification/install, and negotiate server `bundle-uri` v2 command in `src/internal/protocol/v2/` + `src/command/fetch.rs`.
  3. 3. Wire & packfile trace instrumentation (`DEFER-CLN-02`, Scenario 1 `GIT_TRACE_PACKFILE`): add `GIT_TRACE_PACKET` emission in `src/internal/protocol/{mod.rs,local_client.rs,https_client.rs,ssh_client.rs,git_client.rs}` formatting `clone> want <oid>` / `clone> have <oid>` pkt-line trace lines when invoked from clone/fetch, and add `GIT_TRACE_PACKFILE` pack tee-writer in `src/command/fetch.rs` pack receiver so received raw pack bytes are persisted to the requested path.
  4. 4. Bare clone ref mapping (`DEFER-CLN-08`) & remaining Scenario 1 cases (`DEP-CLN-06`): add `setup_bare_repository` in `src/command/clone.rs` (when `args.bare && !args.mirror`) that maps all remote `refs/heads/*` directly to local `refs/heads/*` (both SQLite and Redb), sets bare `HEAD` to the remote default/selected branch, writes `remote.<name>.url` without `remote.<name>.fetch` or `refs/remotes/*` tracking rows, and verifies all 22 non-tag-start Scenario 1 cases.
  5. 5. Submodule clone support (Scenarios 2 & 6, Comments #2 & #6): add `--also-filter-submodules` / `--no-also-filter-submodules`, `--shallow-submodules`, `--remote-submodules`, `-j`/`--jobs` to `CloneArgs` (`src/command/clone.rs:305-330`); replace `RecurseSubmodulesUnsupported` with `.gitmodules` parser + recursive submodule clone runner that honors `clone.filterSubmodules`, `--no-also-filter-submodules`, `--filter`, `--single-branch`, `--reference`, and `--reference-if-able` (ignoring missing submodule alternates gracefully).
  6. 6. Update `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (revisit D1/D4), `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, `docs/development/commands/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`; execute `CLN-09` regression tests covering TC-0641..0645, TC-0678/0679/0690, bare clone, `GIT_TRACE_PACKFILE`, and recursive submodule clones on both SQLite and pure-Redb.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --bundle-uri=<bundle-or-list>` persists applied bundle heads under `refs/bundles/*` (e.g. `refs/bundles/heads/topic`, `refs/bundles/heads/{base,left}`) on both SQLite and Redb backends and persists `fetch.bundleURI` / `fetch.bundleCreationToken` when applicable (TC-0641..0645).
  - [x] AC2: With `GIT_TRACE_PACKET=<path>`, `libra clone --no-local --bundle-uri=...` emits `clone> have <tip>` lines for bundle tips during negotiation and emits no `clone> want ` lines when the bundle already satisfies all wanted commits (TC-0641..0645).
  - [x] AC3: `bundle_uri` supports HTTP/HTTPS bundle fetches, nested bundle lists, server-advertised `bundle-uri` capability negotiation, and thin/incremental bundles (including `bundle create` rev-range prerequisites).
  - [x] AC4: `libra clone --bare` maps all remote `refs/heads/*` directly into local `refs/heads/*` with no `refs/remotes/origin/*`, no `remote.origin.fetch`, and no `branch.<name>.remote` on both SQLite and Redb; `GIT_TRACE_PACKFILE=<path>` writes a usable received packfile (Scenario 1 / Comment #1).
  - [x] AC5: `libra clone --recurse-submodules`, `--recursive`, `--[no-]also-filter-submodules`, `--shallow-submodules`, `--remote-submodules`, and `-j`/`--jobs` are accepted and clone `.gitmodules` submodules with filter propagation (`clone.filterSubmodules` overridden by `--no-also-filter-submodules`) and `--reference-if-able` alternate fallback (Scenarios 2 & 6, Comments #2 & #6).
  - [x] AC6: Remaining Scenario 1 non-tag-start cases (`DEP-CLN-06`), combined with dependencies `CFP-07`, `CFP-08`, `CFP-13`, `CFP-15`, and `CFP-17`, pass all 9 CLN-09 mapped TCs and upstream clone scenarios; `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (D1/D4), `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::clone_test::/) | test(/^command::bundle_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::clone_test::/) | test(/^command::bundle_test::/)'`
  - `cargo test --no-default-features --features storage-sqlite --test compat_matrix_alignment compatibility_matrix_matches_cli_commands -- --exact`

### [CFP-02] Issue #531: Close push umbrella #531: partial push exit 1, --all on detached/empty repo, push -u fallback & anonymous targets, TTY progress lines, and PS-05 verification

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P2` | **Kind**: `implementation` | **Depends on**: `CFP-03`, `CFP-04`, `CFP-20`, `CFP-26`
- **基线现状（`bf950be`）**：Partial on bf950be. Historical cards PS-01..04, FP-02..06, FP-21, FP-25, GII-01/19 landed bare local path targets, `--all`/`--branches` mutual exclusions, `-u --all` for configured remotes, `--progress` hidden rewrite, and `remote.<name>.push`. Still missing on bf950be: (1) `run_push` (`src/command/push.rs:1203-1206`) unconditionally errors with `PushError::DetachedHead` before checking `args.all`/`args.mirror`/`args.tags` or explicit refspecs (`DEFER-PS-04`); (2) `add_update_ref_plan` (`src/command/push.rs:2699-2704`) aborts the entire push on the first non-fast-forward ref instead of partial push + exit 1 (`DEFER-PS-03`); (3) `validate_push_args` (`src/command/push.rs:1103-1107`) rejects `push -u` without repository/all (`DEFER-PS-06`), and `run_push` (`src/command/push.rs:1260-1264`) rejects `push -u --all` to anonymous local/URL targets (`DEFER-PS-09`/`DEFER-PS-10`); (4) TTY auto-progress and full `Enumerating`/`Counting`/`Total` lines are not emitted (`DEFER-PS-07`); (5) `PS-05` audit is pending; (6) `push.default` fallback (`CFP-03`), `+<refspec>`/`--signed=<val>`/`--receive-pack` (`CFP-04`), `remotes.<group>` (`CFP-20`), and `--force --force-with-lease` (`CFP-26`) are split into dedicated cards that `CFP-02` depends on.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Scenario 1 & Comment #1 (57 cases): `push.default` fallback (via CFP-03), `+<refspec>` force prefix & `--signed=<value>` (DEFER-PS-05, via CFP-04), `--receive-pack`/`--exec` (DEFER-PS-11, via CFP-04).
  - Body Scenario 3: per-ref partial push behavior exiting 1 when some refs succeed and others fail non-ff (DEFER-PS-03), and `--all` on detached HEAD / empty repo / `pushDefault` (DEFER-PS-04).
  - Historical deferrals: `push -u` without repo or `--all` using `push.default` (DEFER-PS-06), TTY auto progress text & full Enumerating/Counting/Total lines (DEFER-PS-07), `push -u` to anonymous targets and tracking rows (DEFER-PS-09, DEFER-PS-10).
  - Body Acceptance 4 & Comment #6: `PS-05` audit verification across all 19 mapped TCs (including TC-2159, TC-2193, TC-2197, TC-2245, TC-2249, TC-2255).
- **目标文件与锚点**：
  - `src/command/push.rs:1097-1131,1199-1268,1895-2195,2672-2730,3275-3470`
  - `tests/command/push_test.rs`
  - `tests/command/push_error_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/push.md`
  - `docs/commands/zh-CN/push.md`
  - `docs/development/commands/push.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md`
- **实施步骤**：
  1. 1. Detached HEAD & empty repo for `--all`/`--mirror`/`--tags`/explicit refspecs (`DEFER-PS-04`): refactor `run_push` (`src/command/push.rs:1203-1219`) so `Head::current()` returns `Option<String>` (current branch if attached) and only fails with `DetachedHead` when the push genuinely depends on the current branch; resolve default remote using `remote.pushDefault`, `branch.<name>.pushRemote`, `branch.<name>.remote`, or sole remote / `origin`.
  2. 2. Per-ref partial push exit 1 (`DEFER-PS-03`): in `src/command/push.rs` (`add_update_ref_plan` and remote status handling), when `!args.atomic`, record rejected non-ff refs in a `rejected: Vec<PushRefRejection>` list instead of short-circuiting, send all valid ref updates, render `[rejected]` status lines alongside successful ref updates, and return exit code 1 (while keeping `--atomic` all-or-nothing).
  3. 3. `push -u` without repo and anonymous `-u --all` / tracking rows (`DEFER-PS-06`, `DEFER-PS-09`, `DEFER-PS-10`): lift the `args.repository.is_none() && args.set_upstream && !args.all` rejection in `validate_push_args` (`src/command/push.rs:1103`) so `push -u` derives target remote + refspec from `push.default`, lift `!is_configured_remote` refusal at `src/command/push.rs:1260` so `push -u --all <path-or-url>` writes `branch.<b_i>.remote`/`branch.<b_i>.merge` atomically on both SQLite and Redb, and update local `refs/remotes/<remote>/<branch>` tracking rows on successful push for configured remotes (and config-only for anonymous targets, matching Git).
  4. 4. Push progress parity (`DEFER-PS-07`): update pack encoding & transfer progress reporting in `src/command/push.rs` so TTY auto-progress and explicit `--progress` emit `Enumerating objects`, `Counting objects`, `Compressing objects`, `Writing objects`, and `Total <n> (delta ...)` lines to stderr, suppressed cleanly by `--no-progress` and `--quiet`.
  5. 5. Add comprehensive SQLite + pure-Redb regression tests in `tests/command/push_test.rs` covering all `DEFER-PS-*` items and `PS-05` TC matrix (TC-2159, TC-2193, TC-2197, TC-2236..2238, TC-2245, TC-2249, TC-2255..2262, TC-2267); sync `COMPATIBILITY.md`, `docs/commands/push.md`, `docs/commands/zh-CN/push.md`, `docs/development/commands/push.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Non-atomic `libra push` with multiple refspecs (or `--all`) updates fast-forwardable refs, reports per-ref `[rejected]` lines for non-fast-forward refs, and exits with status 1 (`DEFER-PS-03`) on both SQLite and Redb.
  - [x] AC2: `libra push --all` / `--branches` succeeds from a detached HEAD (pushing all `refs/heads/*`) and in an empty repo (`Everything up-to-date` / no-op without `DetachedHead` error), and resolves target remote via `remote.pushDefault` / `origin` (`DEFER-PS-04`).
  - [x] AC3: `libra push -u` without repository or `--all` uses `push.default` + default remote (`DEFER-PS-06`), and `libra push -u [--all] <local-path-or-url>` records `branch.<name>.remote` / `branch.<name>.merge` and tracking rows consistently across SQLite and Redb (`DEFER-PS-09`, `DEFER-PS-10`).
  - [x] AC4: `libra push` automatically emits progress text on TTY (and when `--progress` is passed on non-TTY) including `Enumerating objects`, `Counting objects`, `Compressing objects`, `Writing objects`, and `Total` lines, while `--no-progress` / `--quiet` suppress them (`DEFER-PS-07`).
  - [x] AC5: Combined with dependencies `CFP-03` (`push.default`, `HEAD`, `:delete`, `tag <name>`), `CFP-04` (`+<refspec>`, `--signed=<val>`, `--receive-pack`), `CFP-20` (`remotes.<group>`), and `CFP-26` (`--force --force-with-lease`), all 19 `PS-05` mapped TCs and `#531` Scenarios 1-3 + Comments #1-#6 pass; `COMPATIBILITY.md`, `docs/commands/push.md`, `docs/commands/zh-CN/push.md`, `docs/development/commands/push.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::push_test::/) | test(/^command::push_error_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::push_test::/) | test(/^command::push_error_test::/)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(/^command::push::test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --lib -E 'test(/^command::push::test::/)'`

### [CFP-03] Issue #683: Support push.default fallback, push -u :delete / HEAD, push tag shorthand, and branch --delete-merged (#683)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. FP-03 implemented `remote.<name>.push` lookup (`src/command/push.rs:973-980,1043-1055`). Still missing on bf950be: (1) `validate_push_args` (`src/command/push.rs:1108-1117`) unconditionally rejects repository-only push when `remote.<name>.push` is empty (`repository-only push requires a refspec, --tags, or --mirror`) with zero `push.default` resolution; (2) `validate_set_upstream_plan` (`src/command/push.rs:1918-1924`) and `set_upstream_from_push_plan` (`src/command/push.rs:2141-2147`) reject deletion refspecs like `:topic_2` under `-u`; (3) `resolve_local_ref` (`src/command/push.rs:2322-2366`) does not resolve `HEAD` to the current branch; (4) `push` argument preprocessing has no `tag <name>` shorthand expansion; (5) `src/command/branch.rs` has no `--delete-merged` option (`DEFER-FP-02` / `DEFER-BR-02`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance 4 (`TC-0180` / `t/t3200-branch.sh#188`): `branch --delete-merged` mapping `remote.<name>.push` refspecs to upstreams (`DEFER-FP-02`).
  - Comment #1 (`TC-2220`, `TC-2233..2238`, `TC-3608` / `t5533-push-cas.sh`): `push <remote>` and `push --force-with-lease <remote>` without refspec or `remote.<name>.push` failing `LBR-CLI-002` because `push.default` derivation is unimplemented.
  - Comment #1 (`TC-2244` / `t5523-push-upstream.sh#8`): `push -u upstream :topic_2` failing `LBR-CLI-002: --set-upstream only supports branch update refspecs`.
  - Comment #1 (`TC-2246` / `t5523-push-upstream.sh#10`): `push -u upstream HEAD` failing `LBR-CLI-003: source ref 'HEAD' not found`.
  - Comment #1 (`TC-3618` / `t5516-fetch-push.sh`): `push origin tag v1.0` failing `LBR-CLI-003: source ref 'tag' not found` (`tag <name>` shorthand not expanded).
- **目标文件与锚点**：
  - `src/command/push.rs:863-911,957-1166,1333-1350,1908-1927,2136-2185,2322-2366`
  - `src/command/branch.rs`
  - `tests/command/push_test.rs`
  - `tests/command/branch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/push.md`
  - `docs/commands/zh-CN/push.md`
  - `docs/development/commands/push.md`
  - `docs/commands/branch.md`
  - `docs/commands/zh-CN/branch.md`
  - `docs/development/commands/branch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/branch.en.md`
- **实施步骤**：
  1. 1. Expand `tag <name>` shorthand in `src/command/push.rs::execute_safe` before `apply_delete_flag`: when sequential positional refspec tokens are `"tag"` followed by `<name>`, collapse them to `refs/tags/<name>` (matching Git `builtin/push.c::set_refspecs`; a trailing lone `"tag"` without a following name resolves as an ordinary ref or returns an error).
  2. 2. Resolve `HEAD` in `src/command/push.rs::resolve_local_ref` (`src/command/push.rs:2322`) and destination normalization: when `src == "HEAD"`, inspect `Head::current().await` — if `Head::Branch(name)`, resolve as `LocalRefKind::Branch` with `full_ref = format!("refs/heads/{name}")` and default destination `refs/heads/{name}`; if detached HEAD, require an explicit destination ref (matching Git).
  3. 3. Allow deletion refspecs under `--set-upstream` (`TC-2244`): update `validate_set_upstream_plan` (`src/command/push.rs:1908-1927`) and `set_upstream_from_push_plan` (`src/command/push.rs:2136-2185`) so `PushRefUpdateKind::Delete` plans under `-u` execute the remote deletion and simply skip writing `branch.<name>.{remote,merge}` (matching Git `transport.c` / `t5523#8`).
  4. 4. Implement `push.default` fallback (`TC-2220`, `TC-2233..2238`, `TC-3608`): read `push.default` via `ConfigKv` (defaulting to `"simple"`, supporting `"simple"`, `"current"`, `"upstream"`/`"tracking"`, `"matching"`, `"nothing"`) when `args.refspecs.is_empty() && !args.all && !args.tags && !args.mirror` and `remote.<name>.push` is empty; derive the refspec(s) from the current branch / upstream tracking config (or all matching local/remote branches for `matching`) and keep a clear error for `nothing` or unconfigured upstream under `simple` when branch name differs.
  5. 5. Implement `branch --delete-merged` (`DEFER-FP-02` / `TC-0180` / `t3200#188`) in `src/command/branch.rs`: add `--delete-merged` (or check upstream Git exact flag semantics in `t3200#188`) mapping `remote.<name>.push` refspecs to upstream tracking refs so merged branches whose pushed counterpart contains their tip are deleted cleanly on both SQLite and Redb.
  6. 6. Add targeted regression tests in `tests/command/push_test.rs` and `tests/command/branch_test.rs` covering all 5 ACs on SQLite and pure-Redb; update `COMPATIBILITY.md`, `docs/commands/{push,branch}.md`, `docs/commands/zh-CN/{push,branch}.md`, `docs/development/commands/{push,branch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{push,branch}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra push <remote>` (and `libra push --force-with-lease <remote>`) with no explicit refspec and no `remote.<remote>.push` applies Git's `push.default` policy (`simple` default, plus `current`, `upstream`, `matching`, `nothing`) instead of rejecting with `LBR-CLI-002` (unblocking TC-2220, TC-2233..2238, TC-3608); `push.default=nothing` still fails with a clear refspec-required error.
  - [x] AC2: `libra push -u <remote> :<branch>` succeeds (deletes the remote branch and leaves upstream unset without rejecting with `'--set-upstream only supports branch update refspecs'`, TC-2244).
  - [x] AC3: `libra push -u <remote> HEAD` (and `push <remote> HEAD` / `HEAD:<dst>`) resolves `HEAD` to the currently checked-out branch name (`refs/heads/<current>`) and pushes + sets upstream properly (TC-2246).
  - [x] AC4: `libra push <remote> tag <name>` (and `--delete tag <name>`) expands the two-token `tag <name>` shorthand to `refs/tags/<name>:refs/tags/<name>` (or `:refs/tags/<name>` under `--delete`) instead of failing with `source ref 'tag' not found` (TC-3618).
  - [x] AC5: `libra branch --delete-merged` (mapping configured `remote.<name>.push` refspecs to upstream comparisons per `t/t3200-branch.sh#188` / TC-0180 / `DEFER-FP-02`) is implemented on both SQLite and Redb and passes the full `t3200#188` sequence; `COMPATIBILITY.md`, `docs/commands/{push,branch}.md`, `docs/commands/zh-CN/{push,branch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{push,branch}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::push_test::/) | test(/^command::branch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::push_test::/) | test(/^command::branch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(/^command::push::test::/)'`

### [CFP-04] Issue #710: Align DWIM multi-remote track hints and add push +<refspec>, --signed=<val>, --receive-pack/push-cert hooks (#710)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. FP-02 and PS-01 already resolve bare local repo paths in `push` (`src/command/push.rs:1239-1248`, covering Body AC1-2). Still missing on bf950be: (1) `src/command/switch.rs:791-802` (`find_guess_target`, shared by `resolve_checkout_dwim_remote` at line 808) emits `Hint: use 'libra switch -t <remote>/<branch>'` for BOTH `checkout` and `switch`, failing TC-0334's `hint: *git checkout --track` / `hint: *git switch --track` assertions; (2) `parse_refspec` (`src/command/push.rs:863-911`) never strips or tracks a leading `+` force prefix (`DEFER-PS-05`); (3) `PushArgs::signed` (`src/command/push.rs:163`) is a plain `bool` rejecting `--signed=if-asked`/`--signed=true`/`--signed=false` (`DEFER-PS-05`); (4) `PushArgs` lacks `--receive-pack`/`--exec` (`DEFER-PS-11`) and local push (`src/internal/protocol/local_push.rs`, `src/command/receive_pack.rs`) does not invoke custom receive-pack executables or verify push-certs/dispatch target-side `pre-receive`/`post-receive` hooks with `GIT_PUSH_CERT*` env vars (TC-2256..2262, TC-2267).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance 3-4 (`TC-0334` / `t/t2027-checkout-track.sh#5`): ambiguous multi-remote DWIM hints must match `hint: *git checkout --track` and `hint: *git switch --track` instead of `Hint: use 'libra switch -t <remote>/<branch>'`.
  - Comment #1 (`TC-2256..2262`, `TC-2267` / `t5534-push-signed.sh` #4, #5, #7-#12): `+noff` per-refspec force prefix (`DEFER-PS-05`), `--signed=<true|false|if-asked>` (`DEFER-PS-05`), `--receive-pack`/`--exec` and push-cert verification (`DEFER-PS-11`), target-side receive hooks (`D3`), and `PS-05` audit verification.
- **目标文件与锚点**：
  - `src/command/switch.rs:780-815`
  - `src/command/checkout.rs:980-1080`
  - `src/command/push.rs:160-165,648-715,788-911,1315-1435,1595-1620`
  - `src/internal/protocol/local_push.rs`
  - `src/command/receive_pack.rs`
  - `tests/command/push_test.rs`
  - `tests/command/checkout_test.rs`
  - `tests/command/switch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/commands/_compatibility.md:120-145`
  - `docs/commands/push.md`
  - `docs/commands/zh-CN/push.md`
  - `docs/development/commands/push.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md`
- **实施步骤**：
  1. 1. Fix ambiguous DWIM hint wording (`TC-0334` / `t2027#5`): thread `NavigationCommand` (`Checkout` vs `Switch`) into `find_guess_target` in `src/command/switch.rs:780-815` (and caller in `src/command/checkout.rs`) so `checkout` prints lowercase `hint:` mentioning `checkout --track` (and `--track` instead of `-t`) and `switch` prints lowercase `hint:` mentioning `switch --track`, preserving existing structured error codes while matching upstream `test_grep` patterns.
  2. 2. Per-refspec `+` force prefix (`DEFER-PS-05`, `TC-2256`): extend `ParsedRefspec::Update` and `ParsedRefspec::Wildcard` in `src/command/push.rs:788-911` with `force: bool` parsed from a leading `+`, and compute per-ref `effective_force = args.force || args.force_with_lease.is_some() || spec_force` in `run_push` (`src/command/push.rs:1363-1430`).
  3. 3. `--signed[=<true|false|if-asked>]` and `--no-signed` (`DEFER-PS-05`, `TC-2257`): change `PushArgs::signed` (`src/command/push.rs:163`) to `Option<Option<String>>` (with `num_args = 0..=1, require_equals = true`) plus `--no-signed` override, parse into `SignedPushMode::{Disabled, True, IfAsked}`, and update `resolve_push_cert_nonce` (`src/command/push.rs:648`) so `IfAsked` signs when `push-cert=<nonce>` is advertised and stays silent otherwise.
  4. 4. `--receive-pack` / `--exec` and signed push-cert verification (`DEFER-PS-11`, `TC-2256..2262`, `TC-2267`): add `--receive-pack` (alias `--exec`) to `PushArgs`; when specified for a local repository target, spawn the configured receive-pack binary over stdin/stdout pkt-line framing (instead of in-process `local_push`) so external/wrapper receive-pack scripts and `git-receive-pack` work verbatim; in `src/command/receive_pack.rs` and `src/internal/protocol/local_push.rs`, advertise `push-cert=<nonce>` when `receive.certNonceSeed` is configured, verify signed push certificates via `gpg.program`, and pass `GIT_PUSH_CERT*` env vars to target receive hooks (`pre-receive`/`update`/`post-receive`) when present.
  5. 5. Add regression tests in `tests/command/push_test.rs`, `tests/command/checkout_test.rs`, and `tests/command/switch_test.rs` on SQLite and pure-Redb; update `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md`, `docs/commands/{push,checkout,switch}.md`, `docs/commands/zh-CN/{push,checkout,switch}.md`, `docs/development/commands/{push,checkout,switch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{push,checkout,switch}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: Ambiguous multi-remote DWIM checkout/switch emits Git-compatible lowercase `hint:` lines referencing the invoked command (`hint: ... git checkout --track <remote>/<branch>` or `libra checkout --track` matching `test_grep "hint: .*checkout --track"` for `checkout`, and `hint: ... switch --track` for `switch`) so `t/t2027-checkout-track.sh#5` (TC-0334) passes.
  - [x] AC2: `parse_refspec` in `src/command/push.rs` accepts leading `+` per-refspec force prefix (`+noff`, `+src:dst`, `+refs/heads/*:refs/heads/*`) and applies force strictly to that refspec (not others), unblocking TC-2256 (`DEFER-PS-05`).
  - [x] AC3: `libra push` accepts `--signed[=<true|false|if-asked>]` (and `--no-signed`) with Git semantics (`true`/`--signed` requires `push-cert`, `if-asked` signs only when server advertises `push-cert`, `false`/`--no-signed` disables signing), unblocking TC-2257 (`DEFER-PS-05`).
  - [x] AC4: `libra push` accepts `--receive-pack=<git-receive-pack>` / `--exec=<git-receive-pack>` (`DEFER-PS-11`), invoking the custom receive-pack command for local/SSH targets and supporting signed push-certificate generation & verification (`receive.certNonceSeed`, `GIT_PUSH_CERT*` env propagation into target receive-pack hooks for `t5534-push-signed.sh` #4/#5/#7-#12, TC-2256..2262, TC-2267).
  - [x] AC5: Regression tests cover TC-0334 and `t5534-push-signed.sh` scenarios on SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (D3), `docs/commands/{push,checkout,switch}.md`, `docs/commands/zh-CN/{push,checkout,switch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{push,checkout,switch}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::push_test::/) | test(/^command::checkout_test::/) | test(/^command::switch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::push_test::/) | test(/^command::checkout_test::/) | test(/^command::switch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(/^command::push::test::/)'`

### [CFP-05] Issue #719: Allow checkout -b/-B <new> <start-point> from unborn HEAD when index matches start-point (#719)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. FP-01 and FP-23 already implement `libra fetch <local-path> main:origin` creating `refs/heads/origin` (Body AC1-2). Still broken on bf950be for Body AC3-4 (`TC-0389` / `t2015#4`, deferred as `DEP-FP-03` / `DEP-CSR-11` / `DEFER-CSR-03`): in `src/command/checkout.rs:847-911` (`checkout -b <new> <start-point>`) and `913-960` (`-B`), when `previous_commit.is_none()` and `start_point.is_some()`, line 881 delegates straight to `switch::ensure_switch_clean_or_force_with_plan(args.force, target_commit, output)`, which hits `switch.rs:1095` -> `ensure_clean_status_internal` (`switch.rs:1586-1597`) and rejects the staged index with `SwitchError::DirtyUncommitted` even though `checkout.rs:1188-1208` already implements `unborn_index_and_worktree_match_commit(target_commit)` for plain `checkout <existing-branch>`.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance 3-4 (`TC-0389` / `t/t2015-checkout-unborn.sh#4`): `checkout -b new origin` from an unborn branch when index contents match `origin` (`DEP-FP-03`, `DEP-CSR-11`, `DEFER-CSR-03`).
- **目标文件与锚点**：
  - `src/command/checkout.rs:847-965,1188-1275`
  - `src/command/switch.rs:1075-1109,1569-1604`
  - `tests/command/checkout_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/development/commands/checkout.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
- **实施步骤**：
  1. 1. In `src/command/checkout.rs:871-893` (`-b`) and `934-960` (`-B`), when `previous_commit.is_none() && !args.force`, reuse the unborn-HEAD preflight guard from lines 1188-1207: first call `switch::ensure_no_untracked_overwrite(target_commit)` (so untracked overwrite still fails closed), then check `unborn_index_and_worktree_match_commit(target_commit)` — when `Ok(true)`, bypass `ensure_clean_status_for_commit` and proceed with `restore::preflight_worktree_restore_to_commit_with_options` + `create_and_switch_new_branch_with_options`; when `Ok(false)`, fall back to `switch::ensure_switch_clean_or_force_with_plan`.
  2. 2. Also verify `unborn_index_and_worktree_match_commit` (`src/command/checkout.rs:1261`) handles the exact `t2015#4` case (staged index entries matching `target_commit` with clean matching worktree files, plus any extra files or modified contents returning `Ok(false)`).
  3. 3. Add end-to-end tests in `tests/command/checkout_test.rs` (and cross-link in `tests/command/fetch_test.rs`) reproducing `t/t2015-checkout-unborn.sh#4` (`fetch parent main:origin` + `checkout -b new origin` with identical staged contents, conflicting staged contents, and untracked overwrite) on SQLite and pure-Redb.
  4. 4. Sync `COMPATIBILITY.md`, `docs/commands/checkout.md`, `docs/commands/zh-CN/checkout.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` to record unborn `checkout -b`/`-B` identical-index parity.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: From an unborn HEAD with staged entries whose index and working tree contents match `<start-point>` identically, `libra checkout -b <new> <start-point>` (and `-B`) succeeds, creates `<new>` at `<start-point>`, attaches `HEAD` to `<new>`, and preserves the matching index/worktree (`t/t2015-checkout-unborn.sh#4` / TC-0389).
  - [x] AC2: From an unborn HEAD where staged entries differ from `<start-point>` OR an untracked file would be overwritten by `<start-point>`, `libra checkout -b <new> <start-point>` still fails closed (`LBR-CONFLICT-002`) without creating `<new>` or mutating `HEAD`/worktree.
  - [x] AC3: Full end-to-end `TC-0389` sequence (`libra fetch parent main:origin` followed by `libra checkout -b new origin` with identical staged contents) passes on both SQLite and pure-Redb backends.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/checkout.md`, `docs/commands/zh-CN/checkout.md`, `docs/development/commands/checkout.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md` are synced if needed.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::checkout_test::/) | test(test_fetch_short_destination_completion_and_anonymous_targets)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::checkout_test::/) | test(test_fetch_short_destination_completion_and_anonymous_targets)'`

### [CFP-06] Issue #722: Prune stale refs in custom fetch destination namespaces under --prune and --refmap="" (#722)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. FP-09 implemented accepting and storing custom destination namespaces (e.g. `refs/repo_d/*`, `refs/hidden/*`, `refs/remotes/extra_dir/...`) in `validate_fetch_destination` (`src/command/fetch.rs:2721-2772`) and `fetch_destination_storage` (`src/command/fetch.rs:6437-6470`, storing custom `refs/*` under `RefKey::LocalBranch { name: "refs/..." }` / SQLite `remote=None`), covering Body TC-0397. Still broken on bf950be for Comment #1 (`TC-1384` / `t5510#46`): `prune_stale_remote_refs` (`src/command/fetch.rs:6675-6740`) only lists `Branch::list_branches_result(Some(remote_name))`, so custom-namespace refs stored under `remote=None` (`refs/hidden/*`, `refs/repo_d/*`, `refs/remotes/extra_dir/...`) are NEVER seen or pruned, and `prune_after_fetch` does not respect `--refmap=""` scoping when a CLI refspec targets a custom namespace.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-1384` / `t/t5510-fetch.sh#46`): `libra fetch --prune --refmap="" origin "+refs/heads/*:refs/hidden/*"` must prune stale `refs/hidden/*` refs while leaving `refs/remotes/origin/*` untouched.
- **目标文件与锚点**：
  - `src/command/fetch.rs:4350-4360,6437-6470,6664-6925`
  - `tests/command/fetch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `docs/development/commands/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Generalize `prune_after_fetch` and `prune_stale_remote_refs` (`src/command/fetch.rs:6675-6920`) to compute the effective active prune refspecs: when a CLI refspec with a destination is given (and especially with `--refmap=""`), prune strictly against the CLI refspec destination(s) (plus configured refspecs only when `--refmap` is not `""`); when no CLI refspec is given, prune against all configured `remote.<name>.fetch` refspecs (falling back to default `refs/remotes/<remote>/*`).
  2. 2. For each active wildcard destination pattern (`dst_prefix*dst_suffix`), inspect the matching local refs from the appropriate store scope: `Branch::list_branches_result(Some(remote))` for configured-remote `refs/remotes/<remote>/*` destinations, AND `Branch::list_branches_result(None)` filtered by `name.starts_with("refs/")` for custom namespaces (`refs/hidden/*`, `refs/repo_d/*`, unconfigured `refs/remotes/extra_dir/...`). A local ref matching the destination pattern is stale iff its inverse-mapped source ref is NOT present in `discovery.refs` and NOT covered by another active refspec.
  3. 3. Delete stale custom-namespace refs transactionally (with non-lossy delete reflog entries) across BOTH backends: Redb (`RefKey::LocalBranch { name: full_ref }` CAS delete in `src/command/fetch.rs:6733-6810`) and SQLite (`Branch::delete_branch_result_with_conn` with `remote = None`). Keep `refs/remotes/<remote>/*` untouched when `--refmap=""` + `+refs/heads/*:refs/hidden/*`.
  4. 4. Add regression tests in `tests/command/fetch_test.rs` covering `TC-1384` (`--prune --refmap="" origin "+refs/heads/*:refs/hidden/*"`, dry-run and real run, verifying `refs/remotes/origin/foo/otherbranch` survives and `refs/hidden/foo/otherbranch` is pruned) plus multi-refspec custom-namespace pruning on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra fetch --prune --refmap="" origin "+refs/heads/*:refs/hidden/*"` prunes stale `refs/hidden/*` refs no longer advertised by `origin` while leaving `refs/remotes/origin/*` completely untouched (`t/t5510-fetch.sh#46` / TC-1384).
  - [x] AC2: `libra fetch --prune <remote>` with configured unconventional `remote.<name>.fetch` refspecs (e.g., `+refs/heads/*:refs/repo_d/*`, `+refs/heads/*:refs/remotes/extra_dir/repo_c/extra_dir/*`) prunes stale refs strictly within the active refspec destination namespace(s) without over-pruning other namespaces.
  - [x] AC3: `--dry-run --prune --refmap="" origin "+refs/heads/*:refs/hidden/*"` reports the pruned `refs/hidden/*` entries without deleting them; non-dry-run removes them transactionally with reflog entries on both SQLite and pure-Redb.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/fetch.md`, `docs/commands/zh-CN/fetch.md`, `docs/development/commands/fetch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(custom_namespace) | test(prune)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(custom_namespace) | test(prune)'`

### [CFP-07] Issue #740: Support pointer-layout write commands, gitfile --reference resolution, and init --bare --separate-git-dir diagnostics (#740)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. CL-04/CL-23/CL-25/CL-28 implemented `clone --separate-git-dir` relocation and `--bare` mutual-exclusion on `clone` (Body TC-0589). Still broken on bf950be across all 3 comments: (1) `src/command/clone.rs:2648-2652` checks `reference.join(".libra").is_dir()`, failing to follow `.libra`/`.git` `gitdir:` pointer files for `clone --reference=M` (Comment #1 TC-0668); (2) `src/command/init.rs:790-801` refuses `--separate-git-dir` with generic `'--separate-git-dir/--separate-libra-dir is not implemented'` BEFORE checking `--bare` or implicit bare (`GIT_DIR=.` / bare target), omitting `'cannot be used together'` / `'incompatible'` (Comment #2 TC-1701, `D25`); (3) `src/cli.rs:3781-3816,3867-3878` (`pointer_layout_permits`) blocks every write command (`push`, `fetch`, `commit`, `config`, `checkout`, etc.) on pointer layouts, breaking `t5516#118` (Comment #3 TC-2194, `DEFER-CL-02`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-0668` / `t/t5604-clone-reference.sh#25`): `clone --reference=M A N` when `M` uses a `.libra` / `.git` gitdir pointer file fails to resolve `L/objects`.
  - Comment #2 (`TC-1701` / `t/t0001-init.sh` #35/#37/#39): `init --bare --separate-git-dir` (explicit and implicit bare) emits generic `'not implemented'` instead of Git's `'cannot be used together'` / `'incompatible'` diagnostic (`D25` / `DEFER-CL-02`).
  - Comment #3 (`TC-2194` / `t5516-fetch-push.sh#118`): write commands (`config`, `push`, `core.worktree` checks) inside a `--separate-git-dir` clone are blocked by `pointer_layout_permits` in `src/cli.rs:3781-3878` (`DEFER-CL-02`).
- **目标文件与锚点**：
  - `crates/libra-core/src/utils/util.rs:320-410`
  - `src/command/clone.rs:1823-1880,2645-2668,3181-3189`
  - `src/command/init.rs:780-810`
  - `src/cli.rs:3761-3879,9582-9730`
  - `tests/command/clone_test.rs`
  - `tests/command/init_separate_libra_dir_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/commands/_compatibility.md:293-315`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/commands/init.md`
  - `docs/commands/zh-CN/init.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`
- **实施步骤**：
  1. 1. Shared gitdir-pointer resolver: extend `crates/libra-core/src/utils/util.rs::resolve_dot_libra_pointer` (line 320) with a general `resolve_repo_gitdir(path: &Path) -> Option<PathBuf>` helper that resolves `<path>` (if it is itself a `gitdir:` pointer file), `<path>/.libra` (pointer file or dir), `<path>/.git` (pointer file or dir), or bare repo dir `<path>`, returning the canonical storage directory; use it in `src/command/clone.rs:2647-2653` so `clone --reference=M` resolves `L/objects` (TC-0668).
  2. 2. Fix `init --bare --separate-git-dir` diagnostics and implement `init --separate-git-dir` (`TC-1701` / `DEFER-CL-02`): in `src/command/init.rs:785-801`, BEFORE anything else check explicit `args.bare && args.separate_git_dir.is_some()` -> fail with `options '--separate-git-dir' and '--bare' cannot be used together`, and detect implicit bare (`GIT_DIR` set or existing bare repo / bare inside worktree) -> fail with `options '--separate-git-dir' and '--bare' are incompatible`; for valid non-bare `init --separate-git-dir <dir> [target]`, initialize metadata in `<dir>`, write `<target>/.libra` `gitdir: <dir>` pointer file, and set `core.worktree = <target>`.
  3. 3. Adapt storage/worktree path resolution for pointer layouts and lift the `pointer_layout_permits` block (`TC-2194` / `DEFER-CL-02`): audit `crates/libra-core/src/utils/util.rs::try_get_storage_path` and `working_dir` (and `core.worktree` lookup) plus `src/command/clone.rs::relocate_libra_dir` (writing `core.worktree` in the relocated config on both SQLite and Redb) so every read/write command (`config`, `add`, `commit`, `push`, `fetch`, `checkout`, `switch`, `branch`, `remote`, etc.) resolves `.libra` pointer -> storage dir and `core.worktree` -> worktree cleanly; remove the blanket write-command refusal in `src/cli.rs:3781-3878` and update `pointer_layout_allowlist_matches_commands` unit tests (`src/cli.rs:9582-9730`).
  4. 4. Add regression tests in `tests/command/clone_test.rs`, `tests/command/init_separate_libra_dir_test.rs`, and `tests/command/push_test.rs` covering TC-0668, TC-1701 (`t0001` #35/#37/#39), and TC-2194 (`t5516#118` `clone --separate-git-dir` + `core.worktree` + `push` with `denyCurrentBranch`) on SQLite and pure-Redb; sync `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (D25), `docs/commands/{clone,init}.md`, `docs/commands/zh-CN/{clone,init}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,init}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --reference=M A N` resolves a gitdir pointer file in `M` (`M/.libra` or `M/.git`) to `L/objects` and records `L/objects` in `N`'s alternates (`t/t5604-clone-reference.sh#25` / TC-0668).
  - [x] AC2: `libra init --bare --separate-git-dir <dir> <path>` fails with `options '--separate-git-dir' and '--bare' cannot be used together` (without creating `<path>` or `<dir>`), and implicitly bare targets (e.g. `GIT_DIR=. libra -C bare.git init --separate-git-dir ...` and bare-inside-worktree) fail with `incompatible` wording (`t/t0001-init.sh` #35/#37/#39 / TC-1701).
  - [x] AC3: Repositories created via `libra clone --separate-git-dir=<dir>` (and `libra init --separate-git-dir=<dir>`) persist `core.worktree` and permit full read/write commands (`config`, `commit`, `push`, `fetch`, `branch`, `checkout`, `status`, `log`, etc.) through `util::storage_path()` / `util::working_dir()` pointer resolution without hitting `pointer_layout_permits` refusals (`t/t5516-fetch-push.sh#118` / TC-2194 / `DEFER-CL-02`).
  - [x] AC4: All pointer-layout flows work identically on SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (D25), `docs/commands/{clone,init}.md`, `docs/commands/zh-CN/{clone,init}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,init}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(separate_git_dir) | test(separate_libra_dir) | test(pointer_layout)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(separate_git_dir) | test(separate_libra_dir) | test(pointer_layout)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(pointer_layout)'`

### [CFP-08] Issue #741: Enable local-Libra shallow clone/fetch for --depth --revision and full-OID --revision (#741)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. CL-05 landed `clone --revision=refs/heads/main --bare` (Body TC-0591). Still broken on bf950be for Comment #1 (`TC-0662` / `t5621#3`) and `DEFER-CL-06`: (1) `src/command/fetch.rs:3749-3753` still rejects `depth.is_some() || unshallow` against local Libra sources with `FetchError::UnsupportedShallowLocalLibra` (`LBR-REPO-002`, per historical D20/PD-06); (2) `src/internal/protocol/local_client.rs:823,992` ignores `shallow`/`depth` for `LocalRepoKind::LibraRepo` even though `walk_git_commits_for_depth` & `shallow_boundaries_for_depth` (lines 1497-1845) are already implemented for `GitRepo`; (3) `src/command/clone.rs:2915-2926` only matches exact `reference._ref == *revision`, rejecting full-OID `--revision` (`DEFER-CL-06`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-0662` / `t/t5621-clone-revision.sh#3`): `clone --no-local --depth=1 --revision=refs/heads/feature . dst` fails closed on local Libra sources with `FetchError::UnsupportedShallowLocalLibra` (`LBR-REPO-002`).
  - Historical `DEFER-CL-06`: full-OID `--revision=<oid>` support and Git-aligned missing-revision diagnostic.
- **目标文件与锚点**：
  - `src/internal/protocol/local_client.rs:810-1010,1495-1525,1745-1845`
  - `src/command/fetch.rs:3748-3755`
  - `src/command/clone.rs:937-949,2914-3006`
  - `tests/command/clone_test.rs`
  - `tests/command/fetch_test.rs:3796-3835`
  - `docs/development/commands/_compatibility.md:231-235`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Implement shallow negotiation for `LocalRepoKind::LibraRepo` in `src/internal/protocol/local_client.rs:810-1005`: load source `.libra/shallow` (if any), reuse `walk_git_commits_for_depth` and `shallow_boundaries_for_depth` against the local Libra source's `ClientStorage`, pass the computed `shallow` boundary OIDs into `frame_pack_stream_to_fetch_response(pack_rx, shallow)`, and handle `--unshallow` (depth = None with full history walk).
  2. 2. Remove the local-Libra shallow refusal in `src/command/fetch.rs:3749-3753` (keep `UnsupportedShallowLocalLibra` error enum unused or deprecate cleanly if any compat test checks it, updating `test_fetch_unshallow_local_libra_fail_closed` in `tests/command/fetch_test.rs:3796` to verify real local-Libra `--depth` + `--unshallow` behavior).
  3. 3. Support full-OID `--revision` and align missing-revision diagnostic (`DEFER-CL-06`) in `src/command/clone.rs:937-949,2915-2926`: accept a full-length OID matching an advertised ref or reachable commit when server/local source allows it, ensure `--revision` + `--depth` sets detached HEAD with empty `refs` and no `remote.origin.fetch`, and verify `rev-list HEAD` respects `.libra/shallow` (1 line for `--depth=1`).
  4. 4. Add regression tests in `tests/command/clone_test.rs` and `tests/command/fetch_test.rs` reproducing `TC-0662` (`t/t5621-clone-revision.sh#3`) and full-OID `--revision` on SQLite and pure-Redb; update `docs/development/commands/_compatibility.md` (D20/PD-06), `COMPATIBILITY.md`, `docs/commands/{clone,fetch}.md`, `docs/commands/zh-CN/{clone,fetch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,fetch}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --no-local --depth=1 --revision=refs/heads/feature . dst` against a local Libra source succeeds: `dst` has detached `HEAD` equal to `refs/heads/feature`, `for-each-ref refs` is empty, `remote.origin.fetch` is absent, `.libra/shallow` records the boundary, and `rev-list HEAD` outputs exactly 1 commit (`t/t5621-clone-revision.sh#3` / TC-0662).
  - [x] AC2: Local Libra shallow fetch/clone (`--depth=<n>` and `--unshallow`) properly computes shallow boundaries (reusing `walk_git_commits_for_depth` / `shallow_boundaries_for_depth`), sends `shallow <oid>` pkt-lines, and produces valid non-corrupt shallow repositories (`fsck` passes) on both SQLite and pure-Redb.
  - [x] AC3: `clone --revision=<full-oid>` is accepted when the source advertises or serves the commit, and missing `--revision=<nonexistent>` fails cleanly with Git-compatible diagnostic (`fatal: remote revision '<rev>' not found` / `DEFER-CL-06`) leaving no destination directory behind.
  - [x] AC4: `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (update D20/PD-06 from fail-closed to supported), `docs/commands/{clone,fetch}.md`, `docs/commands/zh-CN/{clone,fetch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,fetch}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(clone_revision) | test(shallow)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(clone_revision) | test(shallow)'`

### [CFP-09] Issue #744: Support clone -u/--upload-pack custom upload-pack execution and remote.<name>.uploadpack persistence (#744)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `clone -u`/`--upload-pack` + `remote.<name>.uploadpack` persistence & fetch consultation in `local_client.rs` + `ssh_client.rs`; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. CL-08/CL-09/CL-17 already implemented `<path>.git` suffix fallback for plain local paths, `file://`, and `--no-local` (covering Body TC-0618 and Comments #1/#3 TC-0619/TC-0653). Still missing on bf950be for Comment #2 (`TC-0640` / `t5605#21`): `CloneArgs` (`src/command/clone.rs:66-330`) has no `-u`/`--upload-pack` option at all (rejected with exit 129), and neither `LocalClient` (`src/internal/protocol/local_client.rs`) nor `SshClient` (`src/internal/protocol/ssh_client.rs`) supports spawning a custom upload-pack command.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #2 (`TC-0640` / `t/t5605-clone-local.sh#21`): `libra clone --upload-pack="GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack" --no-local a nonlocal-otheruser` is rejected with exit 129 because `--upload-pack` is unsupported in `CloneArgs`, `LocalClient`, and `SshClient`.
- **目标文件与锚点**：
  - `src/command/clone.rs:66-330,2269-2276,2824-2898,3424-4010`
  - `src/command/fetch.rs:2564-2605,3715-3746`
  - `src/internal/protocol/local_client.rs`
  - `src/internal/protocol/ssh_client.rs`
  - `tests/command/clone_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/development/commands/clone.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
- **实施步骤**：
  1. 1. Add `#[clap(short = 'u', long = "upload-pack", value_name = "upload-pack")] pub upload_pack: Option<String>` to `CloneArgs` (`src/command/clone.rs:66-330`), and thread `upload_pack: Option<&str>` through `discover_remote_with_name_and_confirmation` and `fetch_repository_with_result` (`src/command/fetch.rs`).
  2. 2. Implement custom upload-pack transport execution in `src/internal/protocol/local_client.rs` (when `upload_pack.is_some()` on a local/file:// source) and `src/internal/protocol/ssh_client.rs`: spawn the command via `sh -c "<upload_pack> '<repo_path>'"` (or direct exec with parsed leading `KEY=VAL` env assignments so `GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack` works identically to Git's `run-command.c` without shell-injection hazards on repo path), perform v0/v2 pkt-line ref discovery and upload-pack negotiation over stdin/stdout, and never hardlink objects when a custom upload-pack is used.
  3. 3. Persist `remote.<name>.uploadpack` in the cloned repository's config (`setup_repository` / `setup_mirror_repository` in `src/command/clone.rs`, SQLite + Redb) when `--upload-pack` is supplied (matching Git `builtin/clone.c`), and make `fetch` consult `remote.<name>.uploadpack` on subsequent fetches.
  4. 4. Add regression tests in `tests/command/clone_test.rs` covering `TC-0640` (`t5605#21`, custom upload-pack wrapper script + `a.git` fallback + `--no-local` + no hardlink + `rev-parse --show-toplevel` + `remote.origin.uploadpack`) on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone` accepts `-u <upload-pack>` / `--upload-pack <upload-pack>` (including shell-style env prefixes like `GIT_TEST_ASSUME_DIFFERENT_OWNER=true git-upload-pack`) and persists `remote.<name>.uploadpack` in the cloned repository config on both SQLite and Redb.
  - [x] AC2: `libra clone --upload-pack="<cmd>" --no-local a nonlocal-otheruser` resolves `a.git` via the `<path>.git` suffix fallback, runs the custom upload-pack executable over pkt-line stdin/stdout, does not hardlink objects, emits no dubious-ownership error, and `rev-parse --show-toplevel` succeeds (`t/t5605-clone-local.sh#21` / TC-0640).
  - [x] AC3: `--upload-pack` is also honored for SSH remotes (forwarding the custom remote command) and fails cleanly with an actionable error if the custom upload-pack command fails or is missing.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, `docs/development/commands/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(clone_local) | test(upload_pack) | test(suffix)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(clone_local) | test(upload_pack) | test(suffix)'`

### [CFP-10] Issue #746: Emit GIT_TRACE pack-objects --filter=combine line, support general repeated --filter combinations, and add network --filter negotiation (#746)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. CL-13 and CL-24 accept `--filter=blob:none --filter=tree:1`, persist `combine:blob:none+tree:1`, and locally filter to root trees + commits (`src/command/clone.rs:696-726`, `src/internal/protocol/mod.rs:216-248`). Still missing on bf950be: (1) `src/utils/trace.rs:428-455` only emits `trace: built-in: clone invoke` and never emits `trace:.* git pack-objects .*--filter=combine:blob:none+tree:1` (breaking Acceptance #3 & #5 / `t5616#24`, deferred in `DEFER-I663-02`/`DEFER-I663-03`); (2) `normalize_clone_filter` (`src/command/clone.rs:711-725`) refuses duplicate same-value `--filter` flags (because it calls `specs.sort()` without `dedup()`) and rejects all filter specs/combinations other than `blob:none`, `blob:none`+`tree:1`, and single `sparse:oid=` (`DEFER-CL-10`); (3) network transports (`https_client.rs`, `ssh_client.rs`, `git_client.rs`, `src/internal/protocol/v2/fetch.rs`) never send `filter <spec>` over the wire (`DEFER-CL-08`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #3 & #5 (`TC-0623` / `t/t5616-partial-clone.sh#24`): `GIT_TRACE=<file>` does not emit `trace:.* git pack-objects .*--filter=combine:blob:none+tree:1` (`DEFER-I663-02`, `DEFER-I663-03`).
  - General repeated `--filter` combinations beyond `blob:none`+`tree:1` (currently refused with `LBR-UNSUPPORTED-001`, `DEFER-CL-10`) and duplicate same-value repeated `--filter` flags.
  - Network transport `--filter` wire negotiation (`DEFER-CL-08`).
- **目标文件与锚点**：
  - `src/command/clone.rs:692-727,2226-2229,2760-2777`
  - `src/internal/protocol/mod.rs:213-255,487-565`
  - `src/internal/protocol/local_client.rs:810-1010,1490-1620`
  - `src/internal/protocol/v2/fetch.rs`
  - `src/internal/protocol/https_client.rs:514-580`
  - `src/internal/protocol/ssh_client.rs:1890-1960`
  - `src/internal/protocol/git_client.rs:210-255`
  - `src/utils/trace.rs:424-530`
  - `tests/command/clone_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/development/commands/clone.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
- **实施步骤**：
  1. 1. Generalize `ObjectFilter` (`src/internal/protocol/mod.rs:216-255`) and `normalize_clone_filter` (`src/command/clone.rs:696-726`): support `BlobNone`, `BlobLimit(u64)`, `TreeDepth(u32)`, `ObjectType(ObjectType)`, `SparseOid`, and recursive `Combine(Vec<ObjectFilter>)`; preserve order / deduplicate repeated identical filters cleanly (`--filter=blob:none --filter=blob:none` -> `blob:none`), format `combine:<f1>+<f2>+...` (URL-encoding `%`/`+` per Git's `list-objects-filter-options.c`), and evaluate combined filters during pack object collection in `src/internal/protocol/local_client.rs`.
  2. 2. Implement network `--filter` capability negotiation (`DEFER-CL-08`): add `filter: Option<&str>` to `generate_upload_pack_content_with_capabilities` (`src/internal/protocol/mod.rs:497`) and `v2::fetch::FetchRequest` (`src/internal/protocol/v2/fetch.rs`), check server `filter` / `fetch=filter` capability advertisement in `https_client.rs`, `ssh_client.rs`, and `git_client.rs`, transmit `filter <spec>\n` when supported, and warn + fall back to full clone when unsupported.
  3. 3. Emit `GIT_TRACE` pack-objects filter line (Acceptance #3 & #5 / `TC-0623` / `DEFER-I663-02` / `DEFER-I663-03`): add a scoped trace helper in `src/utils/trace.rs` (respecting `GIT_TRACE` / `LIBRA_TRACE` target file or stderr, redacting URLs/credentials) invoked during pack generation in `src/internal/protocol/local_client.rs` (and `upload_pack.rs`) when a filter is active, writing `trace: run_command: git pack-objects --revs --thin --stdout --filter=<spec>` so `test_grep "trace:.* git pack-objects .*--filter=combine:blob:none+tree:1" trace` passes.
  4. 4. Add regression tests in `tests/command/clone_test.rs` and `src/utils/trace.rs` verifying `TC-0623` (`GIT_TRACE` file content + root-trees/commits-only object set), duplicate `--filter`, `blob:limit=<n>`/`tree:<n>` general `combine:` filters, and protocol v0/v2 wire `filter` framing on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: With `GIT_TRACE=<file>`, `libra clone --bare --filter=blob:none --filter=tree:1 file://<srv> pc2` writes a trace line matching `trace:.* git pack-objects .*--filter=combine:blob:none+tree:1` to `<file>`, and `pc2` contains only root trees and commits (`t/t5616-partial-clone.sh#24` / TC-0623).
  - [x] AC2: `normalize_clone_filter` accepts duplicate identical `--filter` values (deduplicating cleanly), `blob:limit=<n>`, `tree:<depth>`, `object:type=<type>`, and arbitrary multi-filter `combine:<f1>+<f2>+...` combinations instead of refusing them with `LBR-UNSUPPORTED-001` (`DEFER-CL-10`), applying all constituent filters accurately during local and remote pack construction.
  - [x] AC3: Network transports (`https_client.rs`, `ssh_client.rs`, `git_client.rs`, protocol v0 & v2) negotiate the `filter` capability and transmit `filter <spec>` lines when `--filter` is given (`DEFER-CL-08`), falling back with Git's warning when the server does not advertise `filter`.
  - [x] AC4: Partial-clone config (`remote.<name>.promisor=true`, `remote.<name>.partialclonefilter=<spec>`, `extensions.partialClone=<name>`) is written identically on SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, `docs/development/commands/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(clone_filter) | test(combine)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(clone_filter) | test(combine)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(/^utils::trace::/) | test(normalize_clone_filter)'`

### [CFP-11] Issue #748: Fix sparse:oid error wording ('main:no-such-name') and validate sparse filters on non-Libra Git and network remotes (#748)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CFP-10`
- **基线现状（`bf950be`）**：Partial on bf950be. CL-12/CL-29 added `validate_sparse_oid_filter` (`src/command/clone.rs:729-796`), but TWO bugs remain: (1) `src/command/clone.rs:2281` passes `filter.trim()` (`"sparse:oid=main:no-such-name"`) as the error field instead of `spec` (`"main:no-such-name"`), causing `CloneError::SparseBlobUnreadable` (`src/command/clone.rs:1142,1250`) to print `unable to access sparse blob in 'sparse:oid=main:no-such-name'`, which FAILS upstream `test_grep "unable to access sparse blob in .main:no-such-name" err`; (2) `src/command/clone.rs:735-740` immediately returns `Ok(Vec::new())` for non-Libra local Git sources and network remotes (`DEFER-CL-08`), silently bypassing invalid sparse filter checks!
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #1 & #3 (`TC-0626` / `t/t5616-partial-clone.sh#34`): `src/command/clone.rs:1142,1250,2281` emits `'sparse:oid=main:no-such-name'` instead of `'main:no-such-name'`, failing `test_grep "unable to access sparse blob in .main:no-such-name" err`.
  - Silent validation bypass (`src/command/clone.rs:735-740`) for local non-Libra Git sources and network remotes (`DEFER-CL-08`).
- **目标文件与锚点**：
  - `src/command/clone.rs:728-820,1142-1145,1249-1256,2277-2292`
  - `tests/command/clone_test.rs:3980-4060`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/development/commands/clone.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
- **实施步骤**：
  1. 1. Fix diagnostic payload in `src/command/clone.rs:729-796,1142-1145,1249-1256,2279-2291`: populate `CloneError::SparseBlobUnreadable { spec }` and `CloneError::SparseFilterInvalid { spec }` with the OID expression `spec` (e.g. `main:no-such-name` / `main`) rather than `filter.trim()` (`sparse:oid=...`), emitting `unable to access sparse blob in 'main:no-such-name'` and `unable to parse sparse filter data in 'main'`.
  2. 2. Remove the silent `!client.is_libra_source()` early `Ok(Vec::new())` bypass at `src/command/clone.rs:738-740`: `ClientStorage::try_init_local(client.repo_path().join("objects"))` works on BOTH local Libra and local Git repositories (including packfiles), so validate `sparse:oid=<rev>:<path>` uniformly for all `RemoteClient::Local` sources (also checking commit-vs-blob type so `--filter=sparse:oid=main` pointing to a commit object returns `SparseFilterInvalid`).
  3. 3. For non-local (`RemoteClient::Http`/`Ssh`/`Git`) sources, stop returning silent `Ok(Vec::new())` when forwarding `sparse:oid=<spec>` through `CFP-10`'s network `filter` wire negotiation: pass the `sparse:oid=<spec>` filter on the wire so the remote upload-pack validates it and map remote ERR/sideband failures cleanly to non-zero exit without creating `dst.git`.
  4. 4. Tighten `tests/command/clone_test.rs` (around line 4013) to assert the EXACT upstream regex `unable to access sparse blob in 'main:no-such-name'` and `unable to parse sparse filter data in` on both local Libra and local Git sources, plus SQLite and pure-Redb parity; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --no-local --bare --filter=sparse:oid=main:no-such-name sparse-src dst.git` fails cleanly without creating `dst.git` and stderr matches `unable to access sparse blob in 'main:no-such-name'` (passing `test_grep "unable to access sparse blob in .main:no-such-name" err`, `t/t5616-partial-clone.sh#34` / TC-0626).
  - [x] AC2: `libra clone --no-local --bare --filter=sparse:oid=main sparse-src dst.git` fails cleanly without creating `dst.git` and stderr matches `unable to parse sparse filter data in 'main'` (passing `test_grep "unable to parse sparse filter data in" err`).
  - [x] AC3: Validation applies consistently across local Libra sources, local non-Libra Git sources (reading commit/tree/blob objects from `<git-dir>/objects`), and network remotes (forwarding `filter sparse:oid=<spec>` over wire negotiation from `CFP-10` and surfacing remote upload-pack errors cleanly without silent bypass).
  - [x] AC4: Regression tests cover both local Libra and local Git sources plus network wire error propagation on SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(sparse_oid) | test(sparse_filter)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(sparse_oid) | test(sparse_filter)'`

### [CFP-12] Issue #749: Fix clone --single-branch --branch <branch> --mirror bogus refs/remotes/origin/* and HEAD selection (#749)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. FP-07 fixed argumentless `fetch` falling back to `origin` in mirror clones (Body TC-0632). Still broken on bf950be for Comment #1 (`TC-0633` / `t5612#12`): `clone_fetch_branch` (`src/command/clone.rs:950-964`) returns `Some(branch)` even when `args.mirror` is true (with `single_branch = false` from `effective_single_branch` at line 869); then `build_fetch_ref_plans` (`src/command/fetch.rs:3068-3087`) sees `branch.is_some()` and SKIPS `configured_fetch_refspecs` (`+refs/*:refs/*`), falling into `default_fetch_destination` and writing bogus `refs/remotes/origin/*` tracking refs that `setup_mirror_repository` (`src/command/clone.rs:3229-3298`) never removes — AND `setup_mirror_repository` ignores `args.branch` for `HEAD`!
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-0633` / `t/t5612-clone-refspec.sh#12`): `clone --single-branch --branch side --mirror . dir_mirror_side` followed by `fetch && for-each-ref refs` creates stale `refs/remotes/origin/*` refs and breaks unfiltered `for-each-ref refs` parity with the source repo.
- **目标文件与锚点**：
  - `src/command/clone.rs:932-980,3042-3044,3229-3298`
  - `src/command/fetch.rs:3058-3097`
  - `tests/command/clone_test.rs`
  - `tests/command/fetch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Fix `clone_fetch_branch` (`src/command/clone.rs:950-964`): when `args.mirror` is true, always return `None` so the initial mirror fetch ALWAYS uses the configured `remote.<name>.fetch=+refs/*:refs/*` mirror refspec (since `--mirror` mirrors every ref regardless of `--single-branch` or `--branch`).
  2. 2. Update `setup_mirror_repository` (`src/command/clone.rs:3229-3298`) to accept `requested_branch: Option<&str>` (`args.branch.as_deref()`) and point the mirror's `HEAD` at `Head::Branch(branch)` when `--branch <branch>` was explicitly supplied (matching Git `builtin/clone.c` for `--mirror --branch side`).
  3. 3. Double-check `build_fetch_ref_plans` (`src/command/fetch.rs:3068-3072`) and `prune_after_fetch` so mirror `fetch` without arguments updates all `refs/*` verbatim, prunes removed source refs, and never leaves or invents `refs/remotes/origin/*`.
  4. 4. Add full end-to-end tests in `tests/command/clone_test.rs` and `tests/command/fetch_test.rs` running real `libra clone --single-branch --mirror` (TC-0632) and `libra clone --single-branch --branch side --mirror` (TC-0633) followed by `libra fetch` and unfiltered `libra for-each-ref refs` equality against the source repo on SQLite and pure-Redb; verify docs/COMPATIBILITY.md.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --single-branch --branch side --mirror . dir_mirror_side` creates NO `refs/remotes/origin/*` tracking refs, mirrors all source `refs/*` verbatim, and sets `HEAD` to `refs/heads/side` (`t/t5612-clone-refspec.sh#12` / TC-0633).
  - [x] AC2: Subsequent argumentless `libra fetch` inside `dir_mirror_side` succeeds (using `origin` and `remote.origin.fetch=+refs/*:refs/*`), and `libra for-each-ref refs` in `dir_mirror_side` equals `libra for-each-ref refs` in the source repo byte-for-byte without filtering out `refs/remotes/*`.
  - [x] AC3: Both TC-0632 (`--single-branch --mirror`) and TC-0633 (`--single-branch --branch side --mirror`) pass end-to-end on both SQLite and pure-Redb backends (including mirror updates & deletions when source branches change).
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/{clone,fetch}.md`, `docs/commands/zh-CN/{clone,fetch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,fetch}.en.md` are verified/synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(mirror) & (test(/^command::clone_test::/) | test(/^command::fetch_test::/))'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(mirror) & (test(/^command::clone_test::/) | test(/^command::fetch_test::/))'`

### [CFP-13] Issue #750: Support --ref-storage-format=files|reftable|garbage in clone & init, env precedence/reinit guard, and rev-parse --show-ref-storage-format (#750)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AF, 2026-12-07) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. CL-14 added `--ref-storage-format` to `CloneArgs` (`src/command/clone.rs:242`) and `--show-ref-storage-format` to `RevParseArgs` (`src/command/rev_parse.rs:64`). Still missing/broken on bf950be: (1) `src/command/clone.rs:2203-2224` refuses `files` and `reftable` with `LBR-UNSUPPORTED-001` (`DEFER-CL-01`); (2) `src/command/rev_parse.rs:261-274` hardcodes `"sqlite"` (ignoring both declared `extensions.refStorage` AND even pure-Redb backend!); (3) `src/command/init.rs` lacks `--ref-storage-format`, `GIT_DEFAULT_REF_STORAGE_FORMAT`, and `GIT_REF_STORAGE_FORMAT` reinit-mismatch checks entirely (Comments #2 & #3: TC-1707, TC-1708, TC-1709, TC-3612, `D25`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body (`TC-0638` / `t/t5601-clone.sh#17`): `clone --ref-storage-format=files` is refused with `LBR-UNSUPPORTED-001` and `rev-parse --show-ref-storage-format` prints `'sqlite'` instead of `'files'` (`DEFER-CL-01`).
  - Comment #2 (`TC-1707`/`TC-1708`/`TC-1709` / `t/t0001-init.sh` #70/#75/#72/#79): `init --ref-storage-format=files|reftable|garbage` and `GIT_DEFAULT_REF_STORAGE_FORMAT` precedence (`D25`).
  - Comment #3 (`TC-3612` / `t/t0001-init.sh#66`): `init --ref-storage-format=files` followed by `GIT_REF_STORAGE_FORMAT=reftable init` mismatched-reinit rejection.
- **目标文件与锚点**：
  - `src/command/clone.rs:240-243,2201-2225,2577-2594`
  - `src/command/init.rs:420-435,785-815,1620-1840,2798-2910`
  - `src/command/rev_parse.rs:64,261-274`
  - `tests/command/clone_test.rs`
  - `tests/command/init_test.rs`
  - `tests/command/rev_parse_test.rs`
  - `COMPATIBILITY.md`
  - `docs/development/commands/_compatibility.md:293-315`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/commands/init.md`
  - `docs/commands/zh-CN/init.md`
  - `docs/commands/rev-parse.md`
  - `docs/commands/zh-CN/rev-parse.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/init.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/rev-parse.en.md`
- **实施步骤**：
  1. 1. Define a shared `RefStorageFormat` parser/validator (e.g. in `crates/libra-core/src/internal/config.rs` or `src/internal/ref_storage_format.rs`) accepting `"files"`, `"reftable"`, `"sqlite"`, `"redb"` and classifying unknown values with exact Git error messages (`unknown ref storage format '<val>'` for clone; `unknown ref storage format specified via command line: '<val>'` for init CLI; env-source message for `GIT_DEFAULT_REF_STORAGE_FORMAT`).
  2. 2. Update `src/command/init.rs` (`InitArgs` around line 425, `run_init`, and reinit path): add `#[clap(long = "ref-storage-format", value_name = "format")] pub ref_storage_format: Option<String>` (keeping existing `--ref-format` strictly for `strict`/`filesystem` branch-name validation); resolve precedence CLI `--ref-storage-format` > `GIT_DEFAULT_REF_STORAGE_FORMAT` > backend default (`sqlite` or `redb`); persist `extensions.refStorage` in repo config (SQLite + Redb) when explicitly selected (`files`/`reftable`); on reinit, reject mismatch against `GIT_REF_STORAGE_FORMAT` or `--ref-storage-format` (`TC-3612`).
  3. 3. Update `src/command/clone.rs:2203-2224,2577-2594`: accept `files`, `reftable`, `sqlite`, `redb`, pass `ref_storage_format` into `run_init`, and keep `UnknownRefStorageFormat` failing with `fatal: unknown ref storage format '<other>'` (exit 128/129) before creating the destination directory (`TC-0639`).
  4. 4. Update `src/command/rev_parse.rs:261-274`: read `extensions.refStorage` from repo config first (printing `files`/`reftable` when recorded), and fall back to the actual detected repo backend (`sqlite` or `redb` via `detect_current_repo_backend()`), in both human and `--json` output (`TC-0638`, `TC-1707`).
  5. 5. Add regression tests in `tests/command/clone_test.rs`, `tests/command/init_test.rs`, and `tests/command/rev_parse_test.rs` covering TC-0638, TC-0639, TC-1707, TC-1708, TC-1709, and TC-3612 on SQLite and pure-Redb; sync `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (D25), `docs/commands/{clone,init,rev-parse}.md`, `docs/commands/zh-CN/{clone,init,rev-parse}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,init,rev-parse}.en.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --ref-storage-format=files|reftable|sqlite|redb` and `libra init --ref-storage-format=files|reftable|sqlite|redb` accept `files` and `reftable` (recording `extensions.refStorage` / `core.repositoryFormatVersion=1` compat metadata while preserving Libra's underlying SQLite/Redb ref store, without colliding with Libra's existing `--ref-format=strict|filesystem` branch-name validation flag), and `libra rev-parse --show-ref-storage-format` prints the recorded format (`files` / `reftable` / actual backend `sqlite` or `redb`) (`t/t5601-clone.sh#17` TC-0638, `t/t0001-init.sh` #70/#75 TC-1707).
  - [x] AC2: `libra clone --ref-storage-format=garbage` fails with `fatal: unknown ref storage format 'garbage'` leaving no destination directory (`t/t5601#18` TC-0639), and `libra init --ref-storage-format=garbage` fails with `fatal: unknown ref storage format specified via command line: 'garbage'` leaving no target directory (`t/t0001-init.sh`).
  - [x] AC3: `init` honors `GIT_DEFAULT_REF_STORAGE_FORMAT` with CLI `--ref-storage-format` taking precedence (`t/t0001` #72/#79 TC-1708/TC-1709), and re-initializing an existing repo with a mismatched `GIT_REF_STORAGE_FORMAT` or `--ref-storage-format` fails closed (`t/t0001#66` TC-3612).
  - [x] AC4: Works identically on both SQLite and pure-Redb builds; `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` (D25), `docs/commands/{clone,init,rev-parse}.md`, `docs/commands/zh-CN/{clone,init,rev-parse}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,init,rev-parse}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(ref_storage_format)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(ref_storage_format)'`

### [CFP-14] Issue #751: Honor clone --reference with --no-local, multiple deduplicated references, and gitfile paths (#751)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — `clone --reference`/`--reference-if-able` with `--no-local`, bare & non-bare, repeatable deduplicated references incl. `-s`, gitfile resolution, real fetch alternate negotiation `apply_alternates_to_negotiation`, `--local --dissociate` fix; SQLite + pure-Redb green) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CFP-07`
- **基线现状（`bf950be`）**：Partial on bf950be. CL-10 and CL-18 added single `--reference` without `--no-local` and `--dissociate` (`src/command/clone.rs:2631-2668,2778-2823`). Three explicit bugs remain on bf950be: (1) line 2634 guards `--reference` on `if !args.no_local && !args.dissociate`, completely disabling `--reference` under `--no-local` (breaking Body TC-0650); (2) line 2647 only reads `references.first()` instead of all `--reference` / `--reference-if-able` values + deduplicating against `--shared` (breaking Comment #2 TC-0663); (3) lines 2648-2652 check `reference.join(".libra").is_dir()`, failing when passed a gitfile pointer like `M/.git` or `M/.libra` (breaking Comment #3 TC-0669), and line 2654 hardcodes `local_path.join(".libra").join("objects")` (wrong for `--bare`), while line 352 (`object_alternates_warning`) still prints `'--reference has no effect'`!
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body (`TC-0650` / `t/t5604-clone-reference.sh#27`): `clone --no-local --reference=P Q R` skips alternates registration because `src/command/clone.rs:2634` guards on `!args.no_local`, and objects unique to `Q` vs `P` must properly borrow from `P` while `--dissociate` copies and removes alternates.
  - Comment #2 (`TC-0663` / `t/t5604-clone-reference.sh#21`): multiple/duplicate `--reference` flags (combined with `-s`) are ignored beyond `references.first()` (`src/command/clone.rs:2647`).
  - Comment #3 (`TC-0669` / `t/t5604-clone-reference.sh#26`): `clone --reference=M/.git A O` does not resolve gitfile-pointed repository paths (`src/command/clone.rs:2648`).
- **目标文件与锚点**：
  - `src/command/clone.rs:344-361,2627-2669,2778-2824,3071-3109`
  - `src/command/fetch.rs:4005-4014`
  - `tests/command/clone_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/development/commands/clone.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
- **实施步骤**：
  1. 1. Remove the `!args.no_local` guard at `src/command/clone.rs:2634` so `--reference` / `--reference-if-able` registers alternates even when `--no-local` is set (matching Git: `--no-local` prevents hardlinking from the source repo, NOT borrowing from `--reference`). Also resolve bare destination object path (`if args.bare { local_path.join("objects") } else { local_path.join(util::ROOT_DIR).join("objects") }`).
  2. 2. Resolve ALL `--reference` (erroring cleanly if a required `--reference` path is missing/not a repo) and `--reference-if-able` (silently skipping missing ones) paths in order using `CFP-07`'s `resolve_repo_gitdir` helper so `M`, `M/.libra`, `M/.git`, and bare repos all resolve to `<canonical-gitdir>/objects`; deduplicate canonical paths in insertion order (and deduplicate with `--shared` source objects when `-s` is also given so `-s --reference B --reference A --reference B A` writes exactly 2 lines: B then A).
  3. 3. Fix object transfer semantics with `--reference` + `--no-local` + `--dissociate`: when alternates are registered (`!args.dissociate`), advertise alternate objects as `have` during fetch (or skip copying objects already present in any registered alternate so removing `P` truly makes `fsck` fail on `R`, while still fetching any commits/objects unique to `Q` that `P` does not have!); when `--dissociate` is given, borrow during fetch and then copy all borrowed objects into `dest_objects` and remove `objects/info/alternates` (including inherited alternates from `--local --dissociate`).
  4. 4. Suppress the stale `'--reference has no effect'` warning in `object_alternates_warning` (`src/command/clone.rs:348-360`) whenever alternates were actually honored; add regression tests in `tests/command/clone_test.rs` covering TC-0650, TC-0651, TC-0663, and TC-0669 on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --no-local --reference=P Q R` registers `P`'s objects directory in `R`'s alternates and borrows objects from `P` (so removing `P` causes `libra -C R fsck` to fail), while `libra clone --no-local --reference=P --dissociate Q S` copies objects locally with no alternates file so `libra -C S fsck` passes after removing `P` (`t/t5604-clone-reference.sh#27` / TC-0650).
  - [x] AC2: `libra clone -s --reference B --reference A --reference B A dups` registers all unique alternates in order, deduplicating duplicate `B` and shared `A` so `objects/info/alternates` contains exactly 2 lines (`B/objects` and `A/objects`) (`t/t5604-clone-reference.sh#21` / TC-0663).
  - [x] AC3: `libra clone --reference=M/.git A O` (and `--reference=M/.libra`) resolves the gitfile pointer target `L` and writes `L/objects` into `O`'s `objects/info/alternates` (`t/t5604-clone-reference.sh#26` / TC-0669); TC-0651 (`--local --dissociate` dropping inherited alternates) continues to pass.
  - [x] AC4: Works cleanly for both bare and non-bare clones on SQLite and pure-Redb (without spurious `'--reference has no effect'` warning when alternates are registered); `COMPATIBILITY.md`, `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, `docs/development/commands/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(reference) & test(/^command::clone_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(reference) & test(/^command::clone_test::/)'`

### [CFP-15] Issue #752: Apply clone -c remote.<name>.fetch=<refspec> overrides during initial clone fetch (#752)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. CL-06 added `-c`/`--config` parsing (`src/command/clone.rs:147,2597-2599`) and `clone.defaultRemoteName` precedence (Body TC-0673). Still broken on bf950be for Comment #1 (`TC-0674` / `t5611#8`, deferred in `DEFER-CL-07`): `src/command/clone.rs:2597-2599` writes `-c remote.upstream.fetch=+refs/grab/*:refs/grab/*` to config BEFORE the initial fetch, while the default `+refs/heads/*:refs/remotes/upstream/*` refspec is NOT written until `setup_repository` (`clone.rs:3712,3958`) AFTER the fetch! Consequently, during the initial fetch `build_fetch_ref_plans` (`fetch.rs:3071`) sees ONLY `+refs/grab/*:refs/grab/*`, skips `refs/heads/* -> refs/remotes/upstream/*`, and `setup_repository` then fails with `RemoteBranchNotFound` (or misses `refs/remotes/upstream/main`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-0674` / `t/t5611-clone-config.sh#8`): `clone --origin=upstream -c "remote.upstream.fetch=+refs/grab/*:refs/grab/*" -c "remote.origin.fetch=+refs/leave/*:refs/leave/*" . child` taking effect on the initial clone fetch (`DEFER-CL-07`).
- **目标文件与锚点**：
  - `src/command/clone.rs:2595-2605,2704-2760,3522-3547,3699-3721,3800-3820,3945-3967`
  - `src/command/fetch.rs:3058-3097`
  - `tests/command/clone_test.rs:3235-3360`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/development/commands/clone.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
- **实施步骤**：
  1. 1. In `src/command/clone.rs::clone_into_destination` (between lines 2595 and 2824): write the clone's default `remote.<remote_name>.fetch` refspec (e.g. `+refs/heads/*:refs/remotes/<remote_name>/*` for standard clone, or single-branch spec when `single_branch`, excluding `--mirror`/`--revision`/detached-single-branch) BEFORE writing `-c <key>=<value>` overrides — matching Git's exact config ordering (`builtin/clone.c`: write default remote.<name>.fetch first, then append `-c` config entries) — so `configured_fetch_refspecs(&remote_name)` returns BOTH the default refspec AND any `-c remote.<remote_name>.fetch=<spec>` entries during the initial clone fetch!
  2. 2. Deduplicate `remote.<name>.fetch` persistence in `setup_repository` (`src/command/clone.rs:3532-3546,3712-3720,3810-3819,3958-3966`) on both SQLite and Redb so the default refspec is not added a second time if already persisted before fetch.
  3. 3. Ensure `fetch` / `clone` correctly persists custom-namespace refs from `-c remote.<remote_name>.fetch=+refs/grab/*:refs/grab/*` (and does NOT expand `remote.origin.fetch` when `--origin=upstream`), and preserves `refs/remotes/upstream/HEAD` + `refs/remotes/upstream/main` + `refs/heads/main`.
  4. 4. Add regression test for `TC-0674` (`t/t5611-clone-config.sh#8`) in `tests/command/clone_test.rs` asserting exact `for-each-ref --format="%(refname)"` output on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --origin=upstream -c "remote.upstream.fetch=+refs/grab/*:refs/grab/*" -c "remote.origin.fetch=+refs/leave/*:refs/leave/*" . child` fetches BOTH the default remote mapping (`+refs/heads/*:refs/remotes/upstream/*`) AND the matching `-c remote.upstream.fetch=+refs/grab/*:refs/grab/*` override during the initial clone, ignoring the non-matching `remote.origin.fetch` (`t/t5611-clone-config.sh#8` / TC-0674).
  - [x] AC2: `libra -C child for-each-ref --format="%(refname)"` matches exactly `refs/grab/it`, `refs/heads/main`, `refs/remotes/upstream/HEAD`, `refs/remotes/upstream/main` (no `refs/leave/*` refs created), and `remote.upstream.fetch` in config retains both the default refspec and `+refs/grab/*:refs/grab/*` without duplicating entries.
  - [x] AC3: Body TC-0673 (`--origin` winning over `-c clone.defaultRemoteName=inline`) continues to pass; both TC-0673 and TC-0674 pass on SQLite and pure-Redb.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/clone.md`, `docs/commands/zh-CN/clone.md`, `docs/development/commands/clone.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(clone_config_overrides) | test(clone_c_remote_fetch)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(clone_config_overrides) | test(clone_c_remote_fetch)'`

### [CFP-16] Issue #753: Stop writing _detached/* refspec on clone --single-branch from detached HEAD and honor empty remote.<name>.fetch in fetch (#753)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Broken/deviated on bf950be. CL-15 explicitly recorded a deviation in `src/command/clone.rs:2946-2954`: when cloning `--single-branch` from a detached HEAD, it writes `remote.<name>.fetch = +refs/heads/*:refs/remotes/<name>/_detached/*`. A subsequent `libra fetch` therefore populates `refs/remotes/origin/_detached/main` (matching `for-each-ref refs/remotes/origin`), causing `t/t5612-clone-refspec.sh#13` (`TC-0706`) to fail `test_must_be_empty actual`. Also in `src/command/fetch.rs:3074-3087`, when `configured_fetch_refspecs` is empty for a configured remote, `build_fetch_ref_plans` falls back to fetching ALL `refs/heads/* -> refs/remotes/<remote>/*` instead of fetching only remote `HEAD` into `FETCH_HEAD` (Git's behavior when `remote.<name>.fetch` is absent!).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body (`TC-0706` / `t/t5612-clone-refspec.sh#13`): `src/command/clone.rs:2946-2954` writes `+refs/heads/*:refs/remotes/<n>/_detached/*` so subsequent `fetch` populates `refs/remotes/origin/_detached/main` instead of leaving `refs/remotes/origin` empty (recorded CL-15 deviation).
- **目标文件与锚点**：
  - `src/command/clone.rs:2933-2985`
  - `src/command/fetch.rs:3058-3097,3825-3855`
  - `tests/command/clone_test.rs`
  - `tests/command/fetch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Remove the `_detached/*` refspec write at `src/command/clone.rs:2946-2954` so `clone --single-branch` from a detached HEAD writes `remote.<name>.url` ONLY and writes NO `remote.<name>.fetch` key (matching Git `builtin/clone.c` and matching `--revision` clones).
  2. 2. Align `src/command/fetch.rs::build_fetch_ref_plans` (`src/command/fetch.rs:3068-3095`) with Git when a configured remote has NO `remote.<name>.fetch` entries and no CLI refspec: instead of fabricating `refs/heads/* -> refs/remotes/<remote>/*` tracking branches, fetch remote `HEAD` into `FETCH_HEAD` only (`update_tracking = false`, `refs/remotes/<remote>/*` untouched). Audit existing tests (especially older `init` + `config set remote.origin.url` without `remote add`) to ensure any legitimate legacy fixtures either set `remote.<name>.fetch` or test `remote add`/`clone`, which already write `remote.<name>.fetch`.
  3. 3. Update CL-15's unit/integration test in `tests/command/clone_test.rs` (removing the `_detached/*` expectation) and add the exact `t/t5612-clone-refspec.sh#13` (`TC-0706`) test asserting `for-each-ref refs/remotes/origin` (excluding `HEAD`) is completely empty both right after clone AND after `libra fetch` on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra clone --single-branch . dir_detached` from a repository on a detached HEAD creates NO `refs/remotes/origin/*` branches, writes NO `remote.origin.fetch` refspec (no `_detached/*` workaround), and checks out the source detached HEAD commit (`t/t5612-clone-refspec.sh#13` / TC-0706).
  - [x] AC2: Running `libra fetch` inside `dir_detached` succeeds, updates `FETCH_HEAD` (from remote `HEAD`), and creates NO `refs/remotes/origin/*` refs (neither `refs/remotes/origin/main` nor `refs/remotes/origin/_detached/*`), so `for-each-ref refs/remotes/origin` filtered by `sed -e "/HEAD$/d"` is strictly empty.
  - [x] AC3: Both SQLite and pure-Redb backends pass `TC-0706` and preserve normal `clone --single-branch` (attached HEAD) and `fetch` behavior (configured `remote.origin.fetch` still fetches branches normally).
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/{clone,fetch}.md`, `docs/commands/zh-CN/{clone,fetch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,fetch}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(detached) & (test(/^command::clone_test::/) | test(/^command::fetch_test::/))'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(detached) & (test(/^command::clone_test::/) | test(/^command::fetch_test::/))'`

### [CFP-17] Issue #756: Support sparse checkout/switch/reset/restore, general sparse partial-clone merge with renames/modifications, and GIT_TRACE2_PERF fetch_count (#756)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AH, 2026-12-08 — generalized sparse-checkout + partial-clone support across `checkout`/`switch`/`reset`/`restore`/`merge` (`t6421#2` & `t6421#3`, lifting CLI sparse guard and `ensure_sparse_merge_supported` restriction), plus `GIT_TRACE2_PERF` `promisor`/`fetch_count` emission in `lazy_fetch_objects`; SQLite + pure-Redb green; **closes `CFP` 26/26 = 100%**) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CFP-10`
- **基线现状（`bf950be`）**：Partial on bf950be. CL-16 implemented `clone --sparse` top-level cone materialization (`src/command/clone.rs:555-670,3059-3064`) and CL-20 implemented single-directory-rename lazy merge fetch (Body AC1-3). Still blocked on bf950be for Body AC4 (`TC-0734` / `t6421#2`) and Comment #1 (`TC-0735` / `t6421#3`): (1) `src/cli.rs:3821-3864` (`enforce_sparse_checkout_guard`) unconditionally refuses `checkout`, `switch`, `reset`, `restore`, `pull`, `rebase`, `cherry-pick`, `stash` with `LBR-UNSUPPORTED-001` whenever `core.sparseCheckout=true` (`DEFER-CL-04`); (2) `src/command/merge.rs:6352-6446` (`ensure_sparse_merge_supported`) refuses any sparse merge containing modifications or multiple renamed directories (`PullMergeError::SparseMergeUnsupported`); (3) `src/utils/trace2.rs` only implements `GIT_TRACE2_EVENT` (not `GIT_TRACE2_PERF` `fetch_count` events, `DEFER-WC-02`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance #4 (`TC-0734` / `t/t6421-merge-partial-clone.sh#2`): `checkout -q origin/A` in a sparse partial clone is refused with `LBR-UNSUPPORTED-001` by `enforce_sparse_checkout_guard` (`DEFER-CL-04`).
  - Comment #1 (`TC-0735` / `t/t6421-merge-partial-clone.sh#3`): `checkout -q origin/A` + `merge -c merge.directoryRenames=true origin/B-many` with modifications and many renames is refused by `enforce_sparse_checkout_guard` and `ensure_sparse_merge_supported`, and `GIT_TRACE2_PERF` `fetch_count` telemetry (`12/5/3/2`, 4 fetches / 22 objects) is unimplemented (`DEFER-WC-02`).
- **目标文件与锚点**：
  - `src/cli.rs:3818-3865`
  - `src/command/checkout.rs`
  - `src/command/switch.rs`
  - `src/command/restore.rs`
  - `src/command/reset.rs`
  - `src/command/merge.rs:3260-3275,6345-6450`
  - `src/command/fetch.rs:3320-3425`
  - `src/utils/trace2.rs`
  - `tests/command/clone_test.rs`
  - `tests/command/merge_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/clone.md`
  - `docs/commands/zh-CN/clone.md`
  - `docs/commands/checkout.md`
  - `docs/commands/zh-CN/checkout.md`
  - `docs/commands/merge.md`
  - `docs/commands/zh-CN/merge.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/clone.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/checkout.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/merge.en.md`
- **实施步骤**：
  1. 1. Implement cone-aware materialization in `src/command/restore.rs`, `src/command/checkout.rs`, `src/command/switch.rs`, and `src/command/reset.rs` (`DEFER-CL-04`): when `core.sparseCheckout=true`, evaluate each tree path against the active sparse-checkout cone rules (reading `.libra/info/sparse-checkout` / `SparseViewStore`), set `skip-worktree` on out-of-cone index entries without writing or reading their blobs (avoiding unnecessary promisor fetches), and remove newly out-of-cone files while materializing in-cone files; then lift `Checkout`, `Switch`, `Reset`, and `Restore` from `enforce_sparse_checkout_guard` (`src/cli.rs:3821-3864`).
  2. 2. Generalize sparse partial-clone merge in `src/command/merge.rs:6352-6446` (`TC-0735`): replace `ensure_sparse_merge_supported`'s single-directory-rename restriction with real tree-level diff & directory-rename detection (honoring `merge.directoryRenames=true`), lazily prefetching ONLY the blobs actually required for rename similarity scoring, 3-way content merges of modified/conflicting files, and in-cone working-tree updates (never prefetching unchanged out-of-cone blobs), and preserving `skip-worktree` on out-of-cone merged index entries.
  3. 3. Add `GIT_TRACE2_PERF` support in `src/utils/trace2.rs` and emit `data` region/counter events with `fetch_count:<N>` inside `src/command/fetch.rs::lazy_fetch_objects` (`src/command/fetch.rs:3330`) so `t6421#2` (1 fetch, 6 objects) and `t6421#3` (batched fetches, 22 objects) trace assertions pass cleanly.
  4. 4. Add end-to-end tests in `tests/command/clone_test.rs` and `tests/command/merge_test.rs` reproducing `t/t6421-merge-partial-clone.sh` #2 (TC-0734) and #3 (TC-0735) (including `checkout -q origin/A`, `merge --no-stat --no-progress`, `GIT_TRACE2_PERF` `fetch_count`, and zero unexpected missing objects) on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra checkout` / `switch` / `reset` / `restore` work inside a sparse checkout (`core.sparseCheckout=true`, cone mode) by honoring `.libra/info/sparse-checkout` / `skip-worktree` bits and materializing ONLY in-cone files (never materializing out-of-cone files or refusing with `LBR-UNSUPPORTED-001`), unblocking `checkout -q origin/A` inside `objects-dir` and `objects-many` (`DEFER-CL-04`, TC-0734 & TC-0735).
  - [x] AC2: Sparse partial-clone merge (`libra -c merge.directoryRenames=true merge --no-stat --no-progress origin/B` / `origin/B-many`) handles general 3-way merges with directory renames, file modifications, deletions, and multiple renamed subtrees (lifting `ensure_sparse_merge_supported`'s single-rename refusal), lazily fetching only required missing blobs and leaving zero new missing objects for in-cone/merged paths (`t/t6421-merge-partial-clone.sh` #2 & #3 / TC-0734 & TC-0735).
  - [x] AC3: `GIT_TRACE2_PERF=<path>` emits `data` / `fetch_count` performance events for lazy promisor fetches (matching `t6421#2`: 1 fetch / 6 objects, and `t6421#3`: batched fetches totaling 22 objects with `fetch_count` telemetry, `DEFER-WC-02`).
  - [x] AC4: Full upstream `t/t6421-merge-partial-clone.sh` #2 (TC-0734) and #3 (TC-0735) sequences pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/{clone,checkout,switch,merge,sparse-checkout}.md`, `docs/commands/zh-CN/{clone,checkout,switch,merge,sparse-checkout}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{clone,checkout,switch,merge,sparse-checkout}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(sparse) & (test(/^command::clone_test::/) | test(/^command::merge_test::/) | test(/^command::checkout_test::/))'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(sparse) & (test(/^command::clone_test::/) | test(/^command::merge_test::/) | test(/^command::checkout_test::/))'`

### [CFP-18] Issue #865: Preserve FETCH_HEAD, pack pin release, and output for succeeding remotes on fetch --all partial failure and complete FP-11 AC5-AC8 (#865)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CFP-21`
- **基线现状（`bf950be`）**：Incomplete/buggy on bf950be. Although `FP-11` was marked done in `plan-20261117-fetch-push.md`, `src/command/fetch.rs:2258-2260` returns `Err(first_failure)` directly inside `run_fetch` BEFORE `execute_safe` (`src/command/fetch.rs:1787-1805`) can call `write_fetch_head(&result, append)`, release pack `.keep` pins, or call `render_fetch_output` / `render_fetch_porcelain`! Therefore `FETCH_HEAD` is NEVER written and valid remotes' human output is skipped on `fetch --all` whenever any remote fails (directly breaking FP-11 AC6, unlike `run_multiple_remote_fetch` at lines 1923-1936 which DOES write `FETCH_HEAD` before returning `first_failure`). Additionally `test_fetch_multiple_continues_after_remote_failure` (`tests/command/fetch_test.rs:6009`) only covers AC1-AC4 and omits AC5-AC8.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - FP-11 AC6 (`src/command/fetch.rs:2258-2260`): `fetch --all` returns `Err(first_failure)` before `execute_safe` writes `FETCH_HEAD`, releases pack pins, or renders output for succeeding remotes (`one`/`two`/`three`).
  - FP-11 AC5, AC6, AC7, AC8 missing from `test_fetch_multiple_continues_after_remote_failure` (and unchecked AC/VER / pending `plan-status.md` closure).
- **目标文件与锚点**：
  - `src/command/fetch.rs:1774-1806,2211-2268`
  - `tests/command/fetch_test.rs:6009-6120`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Refactor `run_fetch` (`src/command/fetch.rs:2116-2268`) and `execute_safe` (`src/command/fetch.rs:1785-1806`) so the `--all` loop returns `(FetchOutput, Option<CliError>)` (or embeds `first_failure` in a wrapper struct) instead of returning `Err(first_failure)` early at lines 2258-2260 — matching `run_multiple_remote_fetch` (`src/command/fetch.rs:1913-1937`).
  2. 2. In `execute_safe`, whenever `result.remotes` is non-empty, execute `write_fetch_head(&result, append)` (unless `dry_run || no_write_fetch_head`), release every remote's pack `.keep` pin, and render porcelain/human output for all succeeding remotes BEFORE returning `Err(first_failure)`. When ALL remotes failed (`result.remotes.is_empty()`), return `Err(first_failure)` immediately without clobbering `FETCH_HEAD`.
  3. 3. Expand `tests/command/fetch_test.rs::test_fetch_multiple_continues_after_remote_failure` (or add `fetch_all_and_multiple_continue_after_remote_error`) to assert ALL 8 FP-11 ACs: AC1-AC4, AC5 (`--jobs=2 --multiple one two` two diagnostic lines), AC6 (`FETCH_HEAD` contains exact tips O1/T1/H1 after `fetch --all` with `bad`), and AC7-AC8 (`remote.two.prune=maybe` fails closed `LBR-CLI-002` with zero state change), on SQLite and pure-Redb.
  4. 4. Verify `COMPATIBILITY.md`, `docs/commands/fetch.md`, `docs/commands/zh-CN/fetch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md` accurately document partial-failure `FETCH_HEAD` preservation.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra fetch --all` with `bad` (invalid path) plus valid `one`, `two`, `three` fetches all valid remotes (`refs/remotes/{one,two,three}/main`), exits nonzero with `LBR-REPO-001`, and prints `error: could not fetch 'bad' (exit code: 128)` to stderr (FP-11 AC1-AC3, `t/t5514-fetch-multiple.sh#4` / TC-1349).
  - [x] AC2: After AC1's `libra fetch --all` partial failure, `.libra/FETCH_HEAD` IS written and its first column contains the tips of `one`, `two`, `three` (and no entry for `bad`), pack `.keep` pins are released for succeeding remotes, and human/porcelain output is rendered for succeeding remotes before returning the first failure (FP-11 AC6).
  - [x] AC3: `libra fetch --multiple bad one` fetches `one/main` (FP-11 AC4), `libra fetch --jobs=2 --multiple one two` (both unreachable) prints exactly two `error: could not fetch '<remote>' (exit code: 128)` lines (FP-11 AC5), and invalid `remote.two.prune=maybe` fails closed with `LBR-CLI-002` leaving repo state unchanged before any remote transfer (FP-11 AC7-AC8).
  - [x] AC4: All FP-11 AC1-AC8 pass on both SQLite and pure-Redb; `plan-20261117-fetch-push.md#FP-11` / `plan-status.md` closeout and `COMPATIBILITY.md` / `docs/commands/fetch.md` sync are verified.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(test_fetch_multiple_continues_after_remote_failure) | test(fetch_all_and_multiple_continue_after_remote_error)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(test_fetch_multiple_continues_after_remote_failure) | test(fetch_all_and_multiple_continue_after_remote_error)'`

### [CFP-19] Issue #876: Support arbitrary refs/* in update-ref (refs/pull/42/head) and verify end-to-end clone/remote-add/fetch-prune (#876)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AG, 2026-12-08 — arbitrary `refs/*` custom namespaces stored in `generic_reference` across SQLite & Redb, advertised in local fetch, pruned cleanly `TC-1382`/`TC-1384`, plus `remote rename` namespace conflict check & `rev-parse` resolution fallback for unconfigured `refs/remotes/*` generic refs; SQLite + pure-Redb green) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CFP-06`
- **基线现状（`bf950be`）**：Partial on bf950be. `clone` (`src/command/clone.rs:3705,3951`) and `remote add` (`src/command/remote.rs:794-836`) ALREADY persist `remote.<name>.fetch = +refs/heads/*:refs/remotes/<name>/*` on both SQLite and Redb (covering #876 AC1-AC2). Still missing on bf950be: (1) `src/command/update_ref.rs:2150-2153` still rejects custom namespaces like `refs/pull/42/head` (`unsupported ref '...': update-ref supports HEAD, refs/heads/*, refs/tags/*, and refs/remotes/*`, `DEFER-UR-02`), directly blocking #876 AC5 (`t/t5510-fetch.sh#30`); (2) end-to-end `clone` + `config --add remote.origin.fetch` + `fetch --prune` verification (`DEFER-CL-03` / #876 AC3) has no dedicated regression test.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC3 & `DEFER-CL-03`: end-to-end `clone` + `config --add remote.origin.fetch` + `fetch --prune` verification never scheduled/tested.
  - Body AC5 (`TC-1382` / `t/t5510-fetch.sh#30`): `update-ref` still rejects `refs/pull/42/head` (`issues/541.md#DEFER-UR-02`).
- **目标文件与锚点**：
  - `src/command/update_ref.rs:2100-2185,2550-2650`
  - `src/internal/protocol/local_client.rs:655-700,1140-1240`
  - `tests/command/update_ref_test.rs`
  - `tests/command/fetch_test.rs`
  - `tests/command/clone_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/update-ref.md`
  - `docs/commands/zh-CN/update-ref.md`
  - `docs/development/commands/update-ref.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/update-ref.en.md`
- **实施步骤**：
  1. 1. Add `UpdateRefTarget::Custom { full_ref: String }` to `src/command/update_ref.rs:2100-2154` for any valid `refs/<ns>/...` refname outside `refs/heads/*`, `refs/tags/*`, and `refs/remotes/*` (rejecting invalid refnames via `util::is_valid_refname` and reserved `HEAD` tails).
  2. 2. Wire `UpdateRefTarget::Custom` read/update/delete/CAS/reflog persistence across BOTH backends in `src/command/update_ref.rs`: store under `RefKey::LocalBranch { name: full_ref }` (Redb) and `reference` row with `kind = Branch, remote = NULL, name = full_ref` (SQLite) — matching the exact storage convention already read by `for-each-ref`, `show-ref`, `branch`, `rev-parse`, and `fetch` (`src/command/fetch.rs:6463-6465`). Require a valid object (commit/tag/tree/blob or commit per Git `update-ref`) and support `-d` and `--stdin` batch transactions.
  3. 3. Verify `rev-parse` and `local_client.rs` advertisement (`refs/pull/42/head`) expose custom refs stored with `name.starts_with("refs/")` so a clone/fetch from a repo updated via `libra update-ref refs/pull/42/head <oid>` advertises and fetches `refs/pull/42/head` cleanly!
  4. 4. Add end-to-end tests in `tests/command/fetch_test.rs` and `tests/command/update_ref_test.rs` covering `DEFER-CL-03` (`clone` + `config --add remote.origin.fetch` + `fetch --prune`), `remote add` default refspec, and the exact `t/t5510-fetch.sh#30` (`TC-1382`) overlapping-refspec prune scenario with `update-ref refs/pull/42/head` on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra update-ref` accepts arbitrary valid `refs/*` custom namespaces (such as `refs/pull/42/head` and `refs/hidden/foo/otherbranch`) for update, delete (`-d`), verify, and `--stdin` batch transactions on BOTH SQLite and pure-Redb (`DEFER-UR-02`, unblocking #876 AC5 and #722 preconditions).
  - [x] AC2: After `libra clone ./src c`, `libra config --get-all remote.origin.fetch` prints `+refs/heads/*:refs/remotes/origin/*`; after `libra remote add remote_one ./one`, `remote.remote_one.fetch` prints `+refs/heads/*:refs/remotes/remote_one/*` (#876 AC1-AC2).
  - [x] AC3: End-to-end `clone` + `config --add remote.origin.fetch 'refs/heads/main:refs/remotes/origin/pr/42'` + `fetch --prune origin` creates `refs/remotes/origin/pr/42` while keeping `refs/remotes/origin/main` (`DEFER-CL-03`, #876 AC3-AC4).
  - [x] AC4: Full upstream `t/t5510-fetch.sh#30` (`update-ref refs/pull/42/head` + overlapping `remote.origin.fetch` refspecs + `fetch --prune`) passes on SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/{update-ref,clone,remote,fetch}.md`, `docs/commands/zh-CN/{update-ref,clone,remote,fetch}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/update-ref.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::update_ref_test::/) | test(overlapping_refspec) | test(remote_origin_fetch)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::update_ref_test::/) | test(overlapping_refspec) | test(remote_origin_fetch)'`

### [CFP-20] Issue #877: Support remotes.<group> expansion and --atomic group rejection in push plus TC-2158/TC-2266 tests (#877)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. FP-04 completed Body items (`--prune`, wildcard source refspecs, negative refspecs) and `HP-09` (`src/command/push.rs:1591-1596`) enabled local `--atomic --mirror` (covering Comment #1 TC-2158). Still missing on bf950be for Comment #1 (`TC-2266` / `t5566-push-group.sh#7`): `src/command/push.rs:1226-1258` never checks `remotes.<name>` remote group config entries, so `libra push --atomic all-remotes HEAD:refs/heads/main` fails with `fatal: remote 'all-remotes' not found` (`LBR-CLI-003`) instead of expanding the group / rejecting `--atomic` with an `atomic` diagnostic.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-2266` / `t/t5566-push-group.sh#7`): `libra push --atomic all-remotes HEAD:refs/heads/main` fails with `fatal: remote 'all-remotes' not found` because `remotes.<group>` remote group expansion is unimplemented.
  - Comment #1 (`TC-2158` / `t/t5543-atomic-push.sh#3`): add explicit regression verification for local `push --atomic --mirror`.
- **目标文件与锚点**：
  - `src/command/push.rs:957-1003,1221-1265`
  - `tests/command/push_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/push.md`
  - `docs/commands/zh-CN/push.md`
  - `docs/development/commands/push.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md`
- **实施步骤**：
  1. 1. Add a remote-group lookup helper in `src/command/push.rs` (checking `ConfigKv::get(&format!("remotes.{repository}"))` after `ConfigKv::remote_config(&repository)` returns `None`, before local-path fallback): parse whitespace-separated remote names from `remotes.<group>` (supporting multi-valued `ConfigKv::get_all`).
  2. 2. When `<repository>` resolves to a remote group: if `args.atomic` is true, immediately fail with `PushError::IncompatibleOptions("cannot use --atomic when pushing to a remote group".to_string())` (matching `grep atomic err` in `t5566#7` / TC-2266, zero side effects); otherwise iterate through each remote in the group, executing `run_push` per remote (aggregating output and continuing or returning error per Git semantics).
  3. 3. Add regression tests in `tests/command/push_test.rs` covering `remotes.<group>` multi-remote push, `TC-2266` (`push --atomic all-remotes HEAD:refs/heads/main` stderr contains `atomic` and remotes unchanged), and `TC-2158` (`push --atomic --mirror up` on local target) on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra push` resolves `remotes.<group>` config entries (space-separated list of configured remote names) when `<repository>` is not a configured remote or local repo path, pushing to each remote in the group in order (`t/t5566-push-group.sh`).
  - [x] AC2: `libra push --atomic <group> <refspec>` rejects the combination of `--atomic` with a remote group using a diagnostic containing `atomic` (e.g. `fatal: --atomic cannot be used with remote group '<group>'` / Git wording matching `grep atomic err`, `t/t5566-push-group.sh#7` / TC-2266), leaving all remotes untouched.
  - [x] AC3: Regression coverage verifies Body AC1-AC4 (`push --prune`, wildcard source refspecs, negative refspecs `^refs/...` on source & destination) AND Comment #1 `TC-2158` (`t5543-atomic-push.sh#3`, local `push --atomic --mirror up`) AND `TC-2266` (`t5566#7`) on both SQLite and pure-Redb.
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/push.md`, `docs/commands/zh-CN/push.md`, `docs/development/commands/push.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(prune) & test(/^command::push_test::/) | test(push_group) | test(atomic_mirror)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(prune) & test(/^command::push_test::/) | test(push_group) | test(atomic_mirror)'`

### [CFP-21] Issue #878: Fix fetch stderr reporting, FETCH_HEAD plan lines (incl. --dry-run and --no-write-fetch-head), and complete FP-13 AC1-AC8 (#878)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Broken/incomplete on bf950be despite FP-13 being marked done. Direct inspection of `src/command/fetch.rs` reveals 5 concrete bugs: (1) lines 3944 (`if dry_run`) and 3993 (`if refs.is_empty()`) hardcode `fetch_head_records: Vec::new()`, so dry-run and already-up-to-date fetches have ZERO `fetch_head_records` to render; (2) line 2474 checks `refs_updated.is_empty() && pruned.is_empty()` without checking displayable `fetch_head_records`; (3) line 2495 prints legacy `Already up to date with '...'` and `continue`s BEFORE the `fetch_head_records` loop (line 2503), skipping `FETCH_HEAD` whenever `refs_updated` is empty (breaks `fetch --dry-run .` and `fetch origin main`); (4) line 2504 checks `if !write_fetch_head || !cli_refspec_present`, breaking `--dry-run --no-write-fetch-head` (must be `!(write_fetch_head || dry_run)`) AND breaking `fetch --dry-run <remote>` / `fetch --dry-run .` when no CLI refspec is given; (5) line 2555 still prints legacy `N objects fetched`. Also `tests/command/fetch_test.rs:4678-4759` only asserts AC1-AC2 (omitting AC3-AC8 and expecting `3 objects fetched`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - `libra fetch --dry-run .` (`t/t5510-fetch.sh#78` / TC-1391) never prints `FETCH_HEAD` on stderr (`fetch.rs:3944` sets `fetch_head_records: Vec::new()`, line 2495 skips loop on empty `refs_updated`, line 2504 requires `cli_refspec_present`).
  - `libra fetch --dry-run <remote>` (Issue #878 AC2, no CLI refspec) never prints a `FETCH_HEAD` line on stderr (`fetch.rs:2504`).
  - FP-13 AC5 (`--dry-run --no-write-fetch-head origin main`) fails because line 2504 checks `!write_fetch_head` instead of `!(write_fetch_head || dry_run)`; FP-13 AC4/AC6 fail when `refs_updated` is empty (lines 2474, 2495, 3993); legacy `'Already up to date'` and `'N objects fetched'` lines remain (lines 2496, 2555).
  - FP-13 AC3/AC4/AC5/AC6/AC8 are completely untested in `tests/command/fetch_test.rs:4678-4759` and `plan-20261117-fetch-push.md:1423` retains the unresolved blocker note.
- **目标文件与锚点**：
  - `src/command/fetch.rs:1774-1806,2424-2560,3920-3997`
  - `tests/command/fetch_test.rs:4678-4760`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `docs/development/commands/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Populate `fetch_head_records` in BOTH early-return paths of `fetch_repository_with_result_reusing`: in `if dry_run` (`src/command/fetch.rs:3920-3948`) and `if refs.is_empty()` (`src/command/fetch.rs:3955-3997`), compute `fetch_head_records` via `build_fetch_head_records` (handling anonymous/HEAD-only fetch like `fetch --dry-run .` where `remote_head` is the planned `HEAD -> FETCH_HEAD` record!). Also track whether each `FetchHeadRecord` has a local tracking update (`wrote_local_ref: bool`) so `render_fetch_output` knows which records are FETCH_HEAD-only vs already represented by a `refs_updated` line (or needed for `--dry-run` FETCH_HEAD reporting).
  2. 2. Rewrite `render_fetch_output` (`src/command/fetch.rs:2424-2560`): (a) compute `show_fetch_head = write_fetch_head || dry_run`; (b) determine displayable `FETCH_HEAD` plan lines (all records with no local tracking update when `show_fetch_head`, plus under `dry_run` when `show_fetch_head` emit `-> FETCH_HEAD` for the planned `FETCH_HEAD` entry when no other `FETCH_HEAD` line would appear so `fetch --dry-run <remote>` satisfies Issue #878 AC2); (c) return silently when neither `refs_updated`, `pruned`, nor displayable `fetch_head` lines exist (FP-13 AC3); (d) remove the `Already up to date with ...` `continue` block (lines 2495-2499) and remove the `N objects fetched` footer (line 2555); (e) render ` * branch            {short_src:<10} -> FETCH_HEAD` (or ` * tag               {tag:<10} -> FETCH_HEAD` for tags) aligned with `display_ref_update`.
  3. 3. Preserve exact `From <url>` spelling for anonymous `.` fetches (`From .` when `requested_remote == Some(".")`, matching Git's `fetch --dry-run .`).
  4. 4. Update `tests/command/fetch_test.rs::fetch_human_report_on_stderr_with_fetch_head_plan` (lines 4678-4759) to cover ALL FP-13 AC1-AC8 AND Issue #878 AC1-AC4 (`fetch --dry-run .`, `fetch --dry-run <remote>`, `fetch --dry-run --no-write-fetch-head origin main`, `fetch --no-write-fetch-head origin main`, up-to-date silence, exact stderr without `N objects fetched` / `Already up to date`, empty stdout) on SQLite and pure-Redb; audit any older tests asserting `objects fetched` on stderr and update them cleanly; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra fetch --dry-run . 2>err` writes `From .` and ` * branch            HEAD       -> FETCH_HEAD` to stderr, leaves stdout empty, and neither creates nor modifies `.libra/FETCH_HEAD` (`t/t5510-fetch.sh#78` / TC-1391).
  - [x] AC2: `libra fetch --dry-run <remote> 2>err` (with or without CLI refspec) prints the planned tracking updates AND the `-> FETCH_HEAD` line(s) on stderr while leaving `.libra/FETCH_HEAD` and all repo state unchanged (Issue #878 AC2, FP-13 AC6-AC7).
  - [x] AC3: `libra fetch origin main` (even when already up-to-date or unmapped to a tracking ref) prints ` * branch            main       -> FETCH_HEAD` on stderr; `libra fetch --dry-run --no-write-fetch-head origin main` STILL prints `FETCH_HEAD` (because `write_fetch_head || dry_run`, FP-13 AC5); `libra fetch --no-write-fetch-head origin main` (non-dry-run) does NOT print `FETCH_HEAD` (FP-13 AC8).
  - [x] AC4: `render_fetch_output` removes legacy `Already up to date with '...'` and `N objects fetched` lines, prints nothing on stderr for a quiet/no-op configured fetch (FP-13 AC3), and prints exact Git-aligned `From <url>` + `<flag> <summary:<17> <src:<10> -> <dst>` lines on stderr with empty stdout (FP-13 AC1-AC2).
  - [x] AC5: All FP-13 AC1-AC8 and Issue #878 AC1-AC4 pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/fetch.md`, `docs/commands/zh-CN/fetch.md`, `docs/development/commands/fetch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(fetch_human_report_on_stderr_with_fetch_head_plan) | test(fetch_dry_run)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(fetch_human_report_on_stderr_with_fetch_head_plan) | test(fetch_dry_run)'`

### [CFP-22] Issue #879: Emit '! <old> <new> <ref>' rejection lines in fetch --porcelain (#879)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `CFP-21`
- **基线现状（`bf950be`）**：Partial on bf950be. FP-14 implemented `--no-porcelain` last-flag-wins toggling (AC2-AC3 / TC-1399). Still missing on bf950be for Expected #1 / AC1: `format_fetch_porcelain` (`src/command/fetch.rs:2011-2042`) only formats `refs_updated` (`*`, `+`, ` `) and `pruned` (`-`); rejected refs (`FetchError::RefUpdateRejected`, checked-out branch rejection, or tag conflict at `fetch.rs:7220-7252` and SQLite counterpart) return `Err(...)` BEFORE `render_fetch_porcelain` runs, so stdout emits ZERO `! <old> <new> <ref>` lines on rejections!
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected #1 & Acceptance #1: `libra fetch --porcelain <remote>` must print one machine-readable `! <old> <new> <ref>` line per rejected ref (non-fast-forward, checked-out branch, conflicting tag) instead of aborting before `render_fetch_porcelain` runs.
- **目标文件与锚点**：
  - `src/command/fetch.rs:1785-1806,1994-2042,7114-7350`
  - `tests/command/fetch_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `docs/development/commands/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Add a `FetchRefRejection { remote_ref: String, old_oid: Option<String>, new_oid: String, reason: String }` struct and `rejected: Vec<FetchRefRejection>` field to `FetchRepositoryResult` (`src/command/fetch.rs`).
  2. 2. In both SQLite and Redb ref-update paths (`update_references` around `src/command/fetch.rs:7114-7350` and `persist_fetched_tags`), record structured `FetchRefRejection` entries for non-fast-forward updates, checked-out branch destinations (`!update_head_ok`), and conflicting tags instead of losing the `(old_oid, new_oid, refname)` tuple; when `!atomic`, apply valid updates and retain rejections; when `atomic`, roll back all updates while preserving all `FetchRefRejection` records for porcelain rendering before returning the `CliError`.
  3. 3. Update `format_fetch_porcelain` (`src/command/fetch.rs:2011-2042`) to emit `! {old_oid} {new_oid} {remote_ref}` (using hash-kind-sized all-zero `old_oid` if absent) for every entry in `remote.rejected`, and update `execute_safe` (`src/command/fetch.rs:1785-1805`) so porcelain output renders both updates and `!` rejections on stdout BEFORE returning the non-zero rejection error.
  4. 4. Add unit and integration tests in `src/command/fetch.rs` and `tests/command/fetch_test.rs` covering non-ff rejection, checked-out branch rejection, and conflicting tag rejection under `fetch --porcelain` (plus `--porcelain --no-porcelain` regression) on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: When `libra fetch --porcelain <remote>` encounters rejected ref updates (non-fast-forward branch update without `+`/`--force`, fetch into a currently checked-out local branch without `--update-head-ok`, or clobbered conflicting tag without `--force`), stdout prints one `! <old-oid> <new-oid> <local-ref>` line per rejected ref (alongside any accepted update/prune lines when non-atomic) and exits nonzero (`#879` Expected #1 / AC1).
  - [x] AC2: When all refs succeed, `libra fetch --porcelain` emits exact `<flag> <old-oid> <new-oid> <local-ref>` lines (`*`, `+`, ` `, `-`) on stdout with empty stderr; `libra fetch --no-porcelain` and `--porcelain --no-porcelain` restore the human-readable stderr format with empty stdout (last flag wins, `t/t5574-fetch-output.sh#10` / TC-1399).
  - [x] AC3: Works identically on both SQLite and pure-Redb (including hash-kind-correct zero OID width for SHA-1 and SHA-256).
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/fetch.md`, `docs/commands/zh-CN/fetch.md`, `docs/development/commands/fetch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md` document the `! <old> <new> <ref>` rejection porcelain line.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(porcelain) & test(/^command::fetch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(porcelain) & test(/^command::fetch_test::/)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(format_fetch_porcelain)'`

### [CFP-23] Issue #976: Exclude auto-followed tags from FETCH_HEAD and preserve CLI remote spelling ('.') in FETCH_HEAD descriptions (#976)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Partial on bf950be. I976-01 fixed command-line refspecs to emit empty second field (`merge_candidate = true`) in `FETCH_HEAD` and fixed single-entry `merge FETCH_HEAD` (covering Body AC1-2 and Comment #2 TC-2025). Still broken on bf950be for Comment #1 (`TC-1865` / `t6433#9`): (1) `src/command/fetch.rs:4316-4320` passes `tags_to_persist` into `build_fetch_head_records` even when `tag_mode == TagFetchMode::AutoFollow`, appending `not-for-merge\ttag '...' of ...` lines into `FETCH_HEAD` for every auto-followed tag; (2) `src/command/fetch.rs:3243-3251,3748` sets `normalized_url = client.repo_path()` (`/path/repo/./.libra`) for anonymous local specs like `.`, so `format_fetch_head` (`src/command/fetch.rs:6534,6545`) writes `branch 'left' of /path/repo/./.libra` instead of `branch 'left' of .`!
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (`TC-1865` / `t/t6433-merge-toplevel.sh#9`): automatic tag following still appends `tag '...' of ...` `not-for-merge` lines to `FETCH_HEAD` (`src/command/fetch.rs:4316-4320,6507-6511`), whereas Git updates `refs/tags/*` without writing `FETCH_HEAD` lines for followed tags.
  - Body AC3 & Comment #1 AC4: `FETCH_HEAD` description for anonymous local fetch (`libra fetch . left`) still prints resolved store path (`..././.libra`) instead of `.` (`src/command/fetch.rs:3248,3748,6545`).
- **目标文件与锚点**：
  - `src/command/fetch.rs:3243-3251,3745-3750,4311-4328,6494-6551,9407-9435,11735-11790`
  - `tests/command/fetch_test.rs`
  - `tests/command/merge_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `docs/development/commands/fetch.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
- **实施步骤**：
  1. 1. Stop leaking auto-followed tags into `FETCH_HEAD` (`src/command/fetch.rs:4311-4320,6494-6513`): only pass `tags_to_persist` to `build_fetch_head_records` when `tag_mode == TagFetchMode::All` (explicit `--tags`); when `tag_mode == TagFetchMode::AutoFollow`, pass `&[]` to `build_fetch_head_records` while still calling `persist_fetched_tags(&tags_to_persist, ...)` to update `refs/tags/*`. Update the unit tests at `src/command/fetch.rs:9407-9435,11739-11785` that asserted the old auto-follow-in-FETCH_HEAD behavior.
  2. 2. Preserve Git's remote spelling in `FETCH_HEAD` descriptions (`Body AC3`, `Comment #1 AC4`): carry `display_remote: String` (the raw CLI repository spec for anonymous fetches like `.` or `../repo2`, or sanitized URL for configured remotes, with credentials redacted and trailing `/.libra` stripped) onto `FetchRepositoryResult` and use it in `format_fetch_head` (`src/command/fetch.rs:6522-6550`) so `libra fetch . left` writes `<oid>\t\tbranch 'left' of .`.
  3. 3. Add integration tests in `tests/command/fetch_test.rs` and `tests/command/merge_test.rs` reproducing Comment #1 (`TC-1865`: repo with tags `one`, `two`, run `libra fetch . left`, assert `.libra/FETCH_HEAD` has EXACTLY one line `<oid>\t\tbranch 'left' of .` with zero tag lines while `refs/tags/{one,two}` exist) and Comment #2 (`TC-2025`: `libra fetch ../repo2 main && libra merge --allow-unrelated-histories FETCH_HEAD`) on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: During `libra fetch . left` (command-line refspec with default automatic tag following), auto-followed tags update `refs/tags/*` in the repository WITHOUT appending any `tag '...' of ...` lines to `.libra/FETCH_HEAD`; `.libra/FETCH_HEAD` contains ONLY the single mergeable line `<oid>\t\tbranch 'left' of .` (Comment #1 `TC-1865` / `t6433#9`).
  - [x] AC2: Explicit `--tags` (`TagFetchMode::All`) or explicit tag command-line refspecs continue to record their tag entries in `FETCH_HEAD` (for-merge when explicit CLI tag refspec, `not-for-merge` for configured/implicit `--tags`), while configured remote fetches keep `not-for-merge`.
  - [x] AC3: For anonymous CLI fetches (`libra fetch . left`, `libra fetch ../repo2 main`), the `FETCH_HEAD` description preserves Git's spelling of the remote as given (e.g. `.` or `../repo2`) rather than the resolved `.libra` store directory path (`/path/repo/./.libra`) (Body AC3 & Comment #1 AC4).
  - [x] AC4: `libra merge --no-ff FETCH_HEAD` and `libra merge --allow-unrelated-histories FETCH_HEAD` (Body AC1, Comment #1 TC-1865, Comment #2 TC-2025) pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/fetch.md`, `docs/commands/zh-CN/fetch.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(fetch_head) & (test(/^command::fetch_test::/) | test(/^command::merge_test::/))'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(fetch_head) & (test(/^command::fetch_test::/) | test(/^command::merge_test::/))'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(fetch_head)'`

### [CFP-24] Issue #997: Allow fetch/pull to use tags (and non-heads refs) as refspec sources without an explicit destination (#997)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CFP-23`
- **基线现状（`bf950be`）**：Partial on bf950be. I997-01 only implemented explicit-destination tag refspecs (`refs/tags/<name>:<dest>`). Wave X/Y pull work did NOT resolve the no-destination tag gap: (1) `src/command/fetch.rs:2703-2715` (`default_fetch_destination`) still errors with `a source without an explicit destination must name refs/heads/* or refs/mr/*`; (2) `src/command/fetch.rs:2826-2835` still forces short no-destination sources through `normalize_branch_ref` (`refs/heads/c1`), so `libra fetch . c1` fails with `couldn't find remote ref c1`; (3) `src/command/pull.rs:1164-1219` only recognizes tag sources when a `:` is present, otherwise sending `pull --ff . c1` through `refs/remotes/<anon>/c1` instead of fetching into `FETCH_HEAD` and merging `FETCH_HEAD` (`DEFER-I997-01`, `DEFER-I997-04`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected 1-2 & AC1: `libra fetch . c1` and `libra fetch . refs/tags/c1` (tag as refspec source without explicit destination, writing to `FETCH_HEAD`) deferred in `DEFER-I997-01` (`src/command/fetch.rs:2710,2831`).
  - Body Expected 4 & AC3-AC5: `libra pull --ff . c1`, `libra pull . c1`, `t/t7601-merge-pull-config.sh#8` (TC-1849), and remaining `t7601` cases `#1`–`#7`, `#9`–`#17` deferred in `DEFER-I997-01` and `DEFER-I997-04`.
- **目标文件与锚点**：
  - `src/command/fetch.rs:2703-2716,2793-3172,6494-6550`
  - `src/command/pull.rs:620-690,1158-1248`
  - `tests/command/fetch_test.rs`
  - `tests/command/pull_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `docs/development/commands/fetch.md`
  - `docs/commands/pull.md`
  - `docs/commands/zh-CN/pull.md`
  - `docs/development/commands/pull.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/pull.en.md`
- **实施步骤**：
  1. 1. Update `parse_fetch_refspec` (`src/command/fetch.rs:2793-2902`) to represent an omitted destination explicitly (`destination: Option<String>` on `FetchRefspec`) instead of forcing `default_fetch_destination` to fail for `refs/tags/*`, `refs/<other>/*`, or short names! Keep short source names un-prefixed (`source_was_short = true`) regardless of whether a destination was provided, so `resolve_refspec_source` (`src/command/fetch.rs:2926-2953`) always executes Git's DWIM order: `refs/heads/<name>` -> `refs/tags/<name>` -> `refs/<name>` -> full OID.
  2. 2. Update `expand_refspec` and `single_branch_fetch_plans` (`src/command/fetch.rs:2955-3172`): when a CLI refspec has `destination: None`, if a configured refmap/fetch refspec maps the resolved source (e.g. a branch), update that tracking ref; otherwise (including `refs/tags/c1`, anonymous `.`, or `--refmap=""`), produce a `FetchRefPlan` with `update_tracking = false` (FETCH_HEAD-only), peeling annotated tags to their target commit OID for `FETCH_HEAD` while including the tag object in `extra_wants` so both tag object and peeled commit are fetched.
  3. 3. Update `src/command/pull.rs:1158-1220` (`resolve_pull_target` and fetch-then-merge/rebase execution): for `pull <repo> <refspec>` without a colon (especially anonymous repos like `pull --ff . c1` or named remotes with a tag `pull origin v1.0`), let fetch resolve `<refspec>` via DWIM (branch or tag), write/return the resolved fetched commit (`FETCH_HEAD` / `fetch_head_records`), and pass that resolved commit (or `FETCH_HEAD`) to `merge` / `rebase` instead of assuming `refs/remotes/<name>/<refspec>` exists! Keep `pull.ff` / `pull.rebase` / `--ff` / `--no-ff` / `--ff-only` interactions aligned with `t7601` #1–#17 (`DEFER-I997-04`).
  4. 4. Add regression tests in `tests/command/fetch_test.rs` and `tests/command/pull_test.rs` covering `libra fetch . c1`, `libra fetch . refs/tags/c1`, annotated tags, `libra fetch . refs/tags/c1:c1x`, `libra pull --ff . c1`, `libra pull . c1`, and the `t/t7601-merge-pull-config.sh` matrix (#1–#17 including TC-1849 #8) on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra fetch . c1` (short tag name) and `libra fetch . refs/tags/c1` (full tag ref, plus arbitrary `refs/<other>` / OID source) without an explicit destination succeed (exit 0), resolve DWIM in Git's order (`refs/heads/<name>` -> `refs/tags/<name>` -> `refs/<name>` -> full ref/OID), fetch annotated tag objects + peeled commits, write a mergeable `FETCH_HEAD` line (`<peeled-commit-oid>\t\ttag 'c1' of .`), and print ` * tag               c1         -> FETCH_HEAD` on stderr without creating an unwanted local branch (`#997` Expected 1-3, AC1, `DEFER-I997-01`).
  - [x] AC2: `libra fetch . refs/tags/c1:c1x` continues to create `refs/tags/c1x` (`#997` AC2), and genuinely missing remote refs keep Git's `couldn't find remote ref <name>` wording.
  - [x] AC3: `libra pull --ff . c1` and `libra pull . c1` (as well as `pull --ff-only`, `--no-ff`, `--rebase` with a tag or `refs/tags/c1` source) fetch the tag into `FETCH_HEAD` and fast-forward/merge/rebase to the fetched commit identically to Git (`#997` Expected 4, AC3-AC4).
  - [x] AC4: Full upstream `t/t7601-merge-pull-config.sh#8` (`TC-1849`) and siblings `#1`–`#7`, `#9`–`#17` (`DEFER-I997-04`) pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/{fetch,pull}.md`, `docs/commands/zh-CN/{fetch,pull}.md`, `docs/development/commands/{fetch,pull}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{fetch,pull}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(tag_refspec) | test(t7601) | test(pull_tag)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(tag_refspec) | test(t7601) | test(pull_tag)'`

### [CFP-25] Issue #1000: Make multi-refspec fetch atomic on runtime failures, test --dry-run, and expand FETCH_HEAD into octopus merge (#1000)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AE, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: `CFP-23`
- **基线现状（`bf950be`）**：Partial on bf950be. FP-08 implemented multi-refspec CLI acceptance (`src/command/fetch.rs:1945-1992`) and I976-01 fixed single-entry `FETCH_HEAD` mergeability. Three concrete gaps remain on bf950be: (1) `run_multi_refspec_fetch` (`src/command/fetch.rs:1953-1976`) only runs `parse_fetch_refspec` up front and then invokes `run_fetch(single, output)` in a loop, so if refspec #2 fails at runtime (e.g. missing remote ref or non-ff), refspec #1's local branch/tracking updates have ALREADY been committed with zero rollback; (2) multi-refspec `--dry-run` and duplicate refspecs are untested (`FP-08`); (3) `WorktreePseudoRefs::fetch_head` (`crates/libra-core/src/internal/pseudo_ref.rs:374-406`) and `src/command/merge.rs:5719-5738` (`resolve_merge_target`) return only the FIRST mergeable `FETCH_HEAD` entry instead of expanding all mergeable entries into multiple merge heads for octopus merge (`DEFER-I976-01`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected 3 / AC3 / AC5 (`TC-1865`, `TC-1866` / `t/t6433-merge-toplevel.sh#9-#11`): `libra merge --no-ff FETCH_HEAD` resolves only the first mergeable line instead of expanding multiple for-merge `FETCH_HEAD` entries into a 3-parent octopus merge (`DEFER-I976-01`).
  - Body Expected 2 / AC4 (`FP-08` gap): `run_multi_refspec_fetch` (`src/command/fetch.rs:1953-1976`) only pre-parses syntax up front and does NOT roll back earlier ref updates when a later refspec fails at runtime (e.g. missing remote ref).
  - Body Expected 4 (`FP-08` gap): multi-refspec `--dry-run` and duplicate refspecs lack verification coverage.
- **目标文件与锚点**：
  - `src/command/fetch.rs:1945-1993,3058-3173,3715-4365`
  - `crates/libra-core/src/internal/pseudo_ref.rs:361-407`
  - `src/command/merge.rs:5719-5739`
  - `tests/command/fetch_test.rs:5489-5616`
  - `tests/command/merge_test.rs`
  - `COMPATIBILITY.md`
  - `docs/commands/fetch.md`
  - `docs/commands/zh-CN/fetch.md`
  - `docs/commands/merge.md`
  - `docs/commands/zh-CN/merge.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/fetch.en.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/merge.en.md`
- **实施步骤**：
  1. 1. Make multi-refspec fetch atomic in `src/command/fetch.rs:1945-1992` (and `fetch_repository_with_result_reusing`): instead of looping independent `run_fetch` calls that commit refs one by one, perform ONE remote discovery, validate and expand ALL CLI refspecs into one combined `Vec<FetchRefPlan>` (aborting with zero writes if ANY refspec is syntactically invalid, missing on remote, or rejected), fetch the union of `want` OIDs in one transfer, and apply ALL planned ref updates inside a single SQLite/Redb transaction (plus one combined `FETCH_HEAD` write in command-line order, honoring duplicate refspecs and `--dry-run`).
  2. 2. Add `WorktreePseudoRefs::resolve_fetch_head_all_mergeable(&self) -> Result<Vec<ResolvedPseudoRef>, String>` in `crates/libra-core/src/internal/pseudo_ref.rs:374-406` returning ALL lines whose second tab-separated field is empty (preserving single-entry `resolve(PseudoRef::FetchHead)` for `rev-parse FETCH_HEAD` compatibility).
  3. 3. Expand `FETCH_HEAD` in `src/command/merge.rs` (caller of `resolve_merge_target` around lines 3200-3350 and 5719-5738): when a merge argument is `"FETCH_HEAD"`, call `resolve_fetch_head_all_mergeable()` — if empty, return `PullMergeError::InvalidTarget("FETCH_HEAD")` (`not something we can merge`); if 1 entry, run standard 2-parent/ff merge; if >=2 entries, expand into multiple `MergeTarget` heads and dispatch to Libra's octopus merge path (supporting `--no-ff` creating a 3-parent commit with `HEAD` + each mergeable `FETCH_HEAD` commit, `t6433#9-#11`).
  4. 4. Add regression tests in `tests/command/fetch_test.rs` and `tests/command/merge_test.rs` covering `t/t6433-merge-toplevel.sh` #9–#11 (`TC-1865`, `TC-1866`), atomic rollback when a 2nd refspec is missing on the remote or non-fast-forward, duplicate refspecs, and multi-refspec `--dry-run` on SQLite and pure-Redb; sync docs and `COMPATIBILITY.md`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra fetch . left right` writes two mergeable lines in `.libra/FETCH_HEAD` in command-line order (`branch 'left' of .` then `branch 'right' of .`), and `libra merge --no-ff FETCH_HEAD` expands ALL mergeable entries in `FETCH_HEAD` into an octopus merge producing a 3-parent commit (`HEAD`, `left`, `right`) with no `HEAD^4` (`t/t6433-merge-toplevel.sh#9`–`#11`, TC-1865, TC-1866, `DEFER-I976-01`).
  - [x] AC2: Multi-refspec fetch is truly atomic across runtime errors (not just syntax errors): if the second refspec names a missing remote ref (`libra fetch . left:left nonexistent:nonexistent`) or fails a non-fast-forward check, NO local ref or `FETCH_HEAD` is mutated (earlier refspec updates are never committed or are rolled back) on both SQLite and pure-Redb (`#1000` Expected #2 / AC4).
  - [x] AC3: Multi-refspec fetch with duplicate refspecs and `--dry-run` (`libra fetch --dry-run . left right`) reports both planned `FETCH_HEAD` lines on stderr without creating or modifying `.libra/FETCH_HEAD` or any local ref (`#1000` Expected #4).
  - [x] AC4: `COMPATIBILITY.md`, `docs/commands/{fetch,merge}.md`, `docs/commands/zh-CN/{fetch,merge}.md`, `docs/development/commands/{fetch,merge}.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/{fetch,merge}.en.md` are synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(test_fetch_multiple_refspecs) | test(octopus) | test(fetch_head)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(test_fetch_multiple_refspecs) | test(octopus) | test(fetch_head)'`

### [CFP-26] Issue #1036: Mark fast-forward stale-lease overrides as '(forced update)' under --force and complete FP-06/FP-21 regression coverage (#1036)

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AA, 2026-12-05) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Incomplete/buggy on bf950be despite FP-06/FP-21/FP-25 being marked done in `plan-20261117-fetch-push.md`. Direct verification of `src/command/push.rs` confirms: (1) line 1548 (`if !args.force { validate_force_with_lease(...)?; }`) completely skips lease evaluation under `--force`, and line 2705 sets `forced = !can_update && force` — so for a FAST-FORWARD push with a stale lease (`t5533#3` / TC-2215 / FP-06 AC1-AC2), `can_update` is `true`, `forced` is `false`, and `(forced update)` is NEVER emitted! (2) FP-06 masked this by testing a non-fast-forward fixture and omitted tests for AC3 (TC-2216) and AC4 (TC-2217); (3) FP-21 (`tests/command/push_test.rs:4511`) omitted tests for AC7 (TC-2225) and AC8; (4) FP-25 (TC-2231 `branch:` empty expect) is cleanly implemented and only needs regression inclusion alongside FP-06/FP-21.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - `TC-2215` (`t5533-push-cas.sh#3`, FP-06 AC1-AC2): `src/command/push.rs:1548,2705` skips lease check under `--force` and computes `forced = !can_update && force`, failing to emit `(forced update)` on a fast-forward stale-lease override.
  - `TC-2216` (`t5533#5`, FP-06 AC3) and `TC-2217` (`t5533#10`, FP-06 AC4) untested in `tests/command/push_test.rs`.
  - `TC-2225` (`t5533#8`, FP-21 AC7: non-ff push allowed when tracking lease matches) and FP-21 AC8 (delete with matching rev-expr lease) untested in `test_push_force_with_lease_resolves_rev_expressions`; FP-06/FP-21/FP-25 checkboxes & `plan-status.md` pending closeout.
- **目标文件与锚点**：
  - `src/command/push.rs:1540-1561,2591-2728,3326-3353`
  - `tests/command/push_test.rs:4511-4620`
  - `COMPATIBILITY.md`
  - `docs/commands/push.md`
  - `docs/commands/zh-CN/push.md`
  - `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md`
- **实施步骤**：
  1. 1. Evaluate lease status even when `args.force` is true in `src/command/push.rs:1543-1560`: add a helper `stale_lease_refs(&lease, &plans, &tracking) -> HashSet<String>` (reusing `validate_force_with_lease`'s per-plan check). When `!args.force` and any ref is stale, return `Err(PushError::StaleLease { ... })` as today; when `args.force` is true, do NOT fail — instead mark `plan.update.forced = true` for every update plan whose remote ref failed the lease check (matching Git `remote.c::set_ref_status_for_push`, where a stale-lease rejection overridden by `--force` sets `forced_update = 1` and prints ` + <old>...<new> ... (forced update)` even on a fast-forward!).
  2. 2. Add `tests/command/push_test.rs::push_force_overrides_force_with_lease_rejection` covering FP-06 AC1-AC6 on the exact `t5533` fast-forward stale-lease fixture (`TC-2215` verifying `(forced update)` on a fast-forward stale lease!), stale tracking ref (`TC-2216` / AC3), stale lease force-delete (`TC-2217` / AC4), and non-`--force` `LBR-CONFLICT-002` + `stale info` rejection with unchanged remote refs (AC5-AC6).
  3. 3. Expand `tests/command/push_test.rs::test_push_force_with_lease_resolves_rev_expressions` (line 4511) to also assert FP-21 AC7 (`TC-2225`: `reset --hard HEAD^` + commit D non-ff allowed when tracking lease matches) and AC8 (`--force-with-lease=main:main^ origin :main` succeeds when `main^` matches remote), plus verify FP-25 (`TC-2231` empty expect `branch:`) on SQLite and pure-Redb.
  4. 4. Sync `COMPATIBILITY.md`, `docs/commands/push.md`, `docs/commands/zh-CN/push.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md` if any wording needs tightening.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: When `libra push --force --force-with-lease=<ref>:<stale-oid> <remote> <ref>` pushes a FAST-FORWARD update whose lease expectation is stale (`t5533-push-cas.sh#3` / TC-2215 / FP-06 AC1-AC2), `--force` overrides the stale lease, marks `plan.update.forced = true`, and emits ` + <old>...<new> <src> -> <dst> (forced update)` in human output.
  - [x] AC2: `libra push --force --force-with-lease=main origin main` with stale tracking ref (`t5533#5` / TC-2216 / FP-06 AC3) and `libra push --force --force-with-lease=main:<stale-oid> origin :main` (`t5533#10` / TC-2217 / FP-06 AC4) both succeed, updating/deleting remote `main` as expected, while omitting `--force` fails with `LBR-CONFLICT-002` + `stale info` leaving remote refs unchanged (FP-06 AC5-AC6).
  - [x] AC3: Without `--force`, `libra push --force-with-lease=main origin main` after `reset --hard HEAD^` + new commit D (non-fast-forward, tracking lease matching remote) succeeds (`t5533#8` / TC-2225 / FP-21 AC7), and `libra push --force-with-lease=main:main^ origin :main` when `main^` equals remote succeeds deleting remote `main` (FP-21 AC8), alongside TC-2223 (FP-21 AC6) and TC-2231 (`branch:` empty expect, FP-25).
  - [x] AC4: All 6 Issue #1036 TCs (TC-2215, TC-2216, TC-2217, TC-2223, TC-2225, TC-2231) and FP-06/FP-21/FP-25 ACs pass on both SQLite and pure-Redb; `COMPATIBILITY.md`, `docs/commands/push.md`, `docs/commands/zh-CN/push.md`, and `../libra-backend/apps/tanstack-app/content/docs/commands/push.en.md` are verified/synced.
- **验证命令**：
  - `cargo nextest run --no-default-features --features storage-sqlite --test command_test -E 'test(force_with_lease) & test(/^command::push_test::/)'`
  - `cargo nextest run --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(force_with_lease) & test(/^command::push_test::/)'`
  - `cargo nextest run --no-default-features --features storage-sqlite --lib -E 'test(force_with_lease)'`
