# Cherry-Pick, Revert, Rebase, Am & Apply — Open Issues 全量收口修复计划（2026-12-05）

> 计划日期：2026-12-05；基线：`main@bf950be`（`v0.30.806`）。
> 覆盖 Open Issues（10 个）：`#547`、`#672`、`#725`、`#726`、`#728`、`#730`、`#731`、`#780`、`#831`、`#907`。
> 收口标准：仅当某 Issue 正文与**全部评论**对应的任务卡全部完成、通过双后端（SQLite + pure-Redb）与 `compat_*` 全门禁、Codex `VERDICT: PASS` 并推送合入后，方可调用 `gh issue close` 关闭对应 Issue。

## 领域摘要与波次建议

Audit of all 10 open issues in `plan-20261205-sequencer-am-apply.md` (#547, #672, #725, #726, #728, #730, #731, #780, #831, #907) verified directly against `/mnt/data/libra` (`main@bf950be`) across SQLite and pure-Redb backends. While Waves W/X/Y/Z delivered core happy paths (AM-01..AM-11, I672-01, SA-01..SA-09, WC-08), 9 of the 10 issues retain concrete production code gaps (SAA-01..SAA-06, SAA-08..SAA-10) — notably `encoding_rs` general ICONV charsets & pre-mailinfo session claiming in `am.rs` (#672/#547), `am --empty`/`--allow-empty` & full `--whitespace`/`--quoted-cr` modes + `.git/rebase-apply` disposition (#547), `cherry-pick --empty` control-flag conflicts (#725), non-linear `rev-list --reverse` range order / `-m` in ranges / `--[no-]rerere-autoupdate` control conflicts (#726), `revert --reference` & conflict `commit -a` default message seeding (#728), general unborn-HEAD `cherry-pick` & `--ff` staged-entry protection (#730), `rebase -r`/`-s` (fixing `-s` collision with `--signoff` at `rebase.rs:389`)/`-X`/`--show-current-patch` & full `Sign`-stop recovery (#780), `apply` corrupt-patch `<file>:<line>` diagnostics & rename/copy `--summary` (#831), and unborn `am --skip`/`--continue` + `pseudo_ref` `ORIG_HEAD` + `maintenance.rs` GC safety (#907). Only SAA-07 (#731) has all production fixes already landed on `bf950be` (`SA-06`/`I979-01`) and is classified `verify_and_test` to close TC-0524 (`--empty=keep`) and `DEFER-SA-15` format parity.

- **建议波次顺序**：Execute in 4 strictly write-set-disjoint waves (with dual-backend SQLite + pure-Redb nextest verification per card and scoped `../libra-backend/scripts/sync-libra-command-docs.py --only <cmd>` sync):
- Wave 1 (parallel, 4 cards, disjoint production files): `SAA-02` (#672: `mailinfo.rs`, `am.rs`, `Cargo.toml`), `SAA-03` (#725: `cherry_pick.rs`), `SAA-08` (#780: `rebase.rs`, `rebase/state.rs`, `rebase_todo.rs`), `SAA-09` (#831: `apply.rs`).
- Wave 2 (parallel, 2 cards): `SAA-01` (#547, after `SAA-02` + `SAA-09`: `am.rs`, `mailinfo.rs`, `apply.rs`) and `SAA-04` (#726, after `SAA-03`: `cherry_pick.rs`, `rerere.rs`).
- Wave 3 (1 card): `SAA-06` (#730, after `SAA-04`: `cherry_pick.rs`, `crates/libra-core/src/internal/pseudo_ref.rs`, `src/command/maintenance.rs`).
- Wave 4 (parallel, 3 cards, disjoint production files): `SAA-05` (#728, after `SAA-06`: `revert.rs`, `commit.rs`), `SAA-07` (#731, `verify_and_test`, after `SAA-06`: `tests/command/cherry_pick_test.rs`, `tests/command/show_test.rs`), and `SAA-10` (#907, after `SAA-01` + `SAA-06`: `am.rs`, `crates/libra-core/src/internal/pseudo_ref.rs`, `src/command/maintenance.rs`).
Serialize `COMPATIBILITY.md` / `../libra-backend` website pushes at wave boundaries, then run the full dual-backend nextest closeout gate (`--features storage-sqlite` and `--features storage-redb,storage-queue`).

## 任务卡总表

| 卡片 | Issue | 优先级 | 类型 | 依赖 | 状态 | 标题 |
| --- | ---: | --- | --- | --- | --- | --- |
| `SAA-01` | `#547` | `P1` | `implementation` | SAA-02, SAA-09 | `pending` | libra am: --empty/--allow-empty, full --whitespace/--quoted-cr modes, NUL-in-message session lifecycle, and .git/rebase-apply layout disposition |
| `SAA-02` | `#672` | `P0` | `implementation` | - | `done / locally-accepted` | mailinfo & am: general ICONV/WHATWG charset decoding and session-backed NUL diagnostics with am --abort cleanup |
| `SAA-03` | `#725` | `P1` | `implementation` | - | `done / locally-accepted` | cherry-pick: --empty mutual exclusion with sequencer controls, explicit --empty=stop, and multi-commit empty-stop recovery |
| `SAA-04` | `#726` | `P1` | `implementation` | SAA-03 | `done / locally-accepted` | cherry-pick: non-linear A..B range order, merge/mainline & syntax handling, full rerere-autoupdate controls, and range combinations |
| `SAA-05` | `#728` | `P1` | `implementation` | SAA-06 | `pending` | revert & commit: --reference format, default revert message on conflict commit -a, revert -, and full t3501/t7512 parity |
| `SAA-06` | `#730` | `P1` | `implementation` | SAA-04 | `done / locally-accepted` | cherry-pick: general unborn HEAD support (non-root --ff, non---ff pick, conflict/--abort, ORIG_HEAD/GC) and --ff staged-entry protection |
| `SAA-07` | `#731` | `P2` | `verify_and_test` | SAA-06 | `done / locally-accepted` | cherry-pick --empty=drop/keep & show --pretty=format:%B trailing newline parity verification and regression tests |
| `SAA-08` | `#780` | `P1` | `implementation` | - | `pending` | rebase: -r/--rebase-merges, -s/--strategy & -X/--strategy-option, --show-current-patch, full signing-stop recovery, and SSH/GPG -f combinations |
| `SAA-09` | `#831` | `P0` | `implementation` | - | `done / locally-accepted` | apply: corrupt patch diagnostics with <file>:<line>, binary/rename --stat --summary parity, and t4012#2/#7/#10 verification |
| `SAA-10` | `#907` | `P1` | `implementation` | SAA-01, SAA-06 | `pending` | am: unborn-branch --continue/--skip recovery, ORIG_HEAD/GC integration, per-commit metadata parity, and t4150 verification |

## 任务卡明细

### [SAA-01] Issue #547: libra am: --empty/--allow-empty, full --whitespace/--quoted-cr modes, NUL-in-message session lifecycle, and .git/rebase-apply layout disposition

- **Lifecycle**: `pending` | **Acceptance**: `pending` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `SAA-02`, `SAA-09`
- **基线现状（`bf950be`）**：Wave W/Y/L completed AM-01..AM-11 (`--3way`/`--no-3way`/`am.threeWay`, `--retry` with one-shot `-3`/`--no-3way`, implicit/explicit stdin `-`, detached HEAD + unmerged stages, `-p<n>`, `-C<n>`, `--directory`, `--quiet`/`--no-quiet`, `-s`/`--signoff`/`--no-signoff` + one-shot `--continue`, `--whitespace=fix`, `--quoted-cr=strip` + `mailinfo.quotedCr`), `DTR-02` (`diff-tree --no-commit-id`), and `GII-01`/`GII-04` (global `-C`). Still missing on `bf950be`: (1) `AmArgs` (`src/command/am.rs:95-219`) lacks `--empty=(stop|drop|keep)` and `--allow-empty`, while `mailinfo.rs:377-384` and `am.rs:2220-2224` hard-reject mails without `diff --git` or empty targets (`DEFER-AM-01`); (2) `parse_whitespace_option` (`src/command/am.rs:499-507`) rejects all `--whitespace` values except `fix`, and `parse_quoted_cr_cli`/`parse_quoted_cr_config` (`src/command/mailinfo.rs:60-77`) reject `--quoted-cr`/`mailinfo.quotedCr` values except `strip` (`DEFER-AM-01`); (3) `start_am` (`src/command/am.rs:555-590`) calls `read_mail_patches` before `state.claim_start()`, leaving no `am` session on NUL-in-message failures (`DEFER-AM-04`, shared with `SAA-02`); (4) `.git/rebase-apply` vs `.libra` D-layout disposition (`DEFER-AM-02`/`DEP-AM-05`, comments #4/#5/#9/#10) and `CLOSE-547`/`FINAL-547` 21-case closure audit (`DEFER-AM-04`) remain unresolved.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Failure scenario 1: 'NUL in commit message' — mailinfo failure must preserve an active am session so follow-up `am --abort` succeeds instead of `fatal: no am operation is in progress` (`DEFER-AM-04`).
  - Body: '4 additional single-case option rejections not enumerated' / remaining unmapped 0.23.49 failures out of 21 — `--empty=(stop|drop|keep)` and `--allow-empty` (TC-0113/0114/0116/0117) (`DEFER-AM-01`) plus full 21-case audit & disposition (`DEFER-AM-04`).
  - Historical card `DEFER-AM-01`: non-`fix` `--whitespace` actions (`nowarn`/`warn`/`error`/`error-all`/`strip`) and non-`strip` `--quoted-cr`/`mailinfo.quotedCr` actions (`nowarn`/`warn`).
  - Comment #4 (2026-10-31, TC-0066 `t4150#37`), Comment #5 (2026-10-31, TC-0067 `t4153#3`), Comment #9 (2026-10-31, TC-0092 `t4153#4`), Comment #10 (2026-10-31, TC-0094 `t4153#5`): unresolved `.git/rebase-apply` vs `.libra` D-layout decision (`DEFER-AM-02` / `DEP-AM-05`).
  - Historical cards `CLOSE-547` (AC152 blocker) and `FINAL-547`: closeout audit blocked until `DEFER-AM-01`, `DEFER-AM-02`, and `DEFER-AM-04` are resolved.
- **目标文件与锚点**：
  - `src/command/am.rs:95-285,499-605,1335-1476,2151-2236`
  - `src/command/mailinfo.rs:50-103,327-437,755-792`
  - `src/command/apply.rs:195-210,1660-1685,4040-4060`
  - `crates/libra-core/src/internal/sequencer/mod.rs:475-660`
  - `tests/compat/mail_am_basic_test.rs`
  - `tests/compat/mailinfo_basic_test.rs`
  - `docs/commands/am.md`
  - `docs/commands/zh-CN/am.md`
  - `docs/commands/mailinfo.md`
  - `docs/commands/zh-CN/mailinfo.md`
  - `docs/development/commands/am.md`
  - `docs/development/commands/mailinfo.md`
  - `COMPATIBILITY.md:215`
  - `docs/development/plan/issues/547.md`
- **实施步骤**：
  1. 1. Extend `AmArgs` (`src/command/am.rs:95-219`) and `AmPayload` (`src/command/am.rs:250-282`) with `--empty=<stop|drop|keep>` and `--allow-empty` (last-wins / alias to `keep`, mutually exclusive with `--continue`/`--skip`/`--abort`/`--retry`). Update `src/command/mailinfo.rs:377-436` with an opt-in empty-patch parse mode (`allow_missing_diff`) and allow empty `targets` in `AmState::from_sequence` (`src/command/am.rs:389-399`) and `read_mail_patches` (`src/command/am.rs:2217-2232`) so patchless / empty-diff mails (TC-0113/0114/0116/0117) execute Git's `stop` / `drop` / `keep` semantics cleanly across both SQLite and Redb `sequence_state`.
  2. 2. Expand `WhitespaceMode` in `src/command/apply.rs:195` (`Default`, `Nowarn`, `Warn`, `Fix`, `Strip`, `Error`, `ErrorAll`) and `parse_whitespace_option` in `src/command/am.rs:499-507` (and `ApplyArgs` if shared) so `nowarn`/`warn`/`fix`/`strip`/`error`/`error-all` check or strip trailing/indent whitespace errors on added lines per Git's `apply --whitespace` contract.
  3. 3. Expand `QuotedCrMode` in `src/command/mailinfo.rs:50-77` to support `Nowarn`, `Warn`, and `Strip` for both `--quoted-cr` CLI flags and `mailinfo.quotedCr` config across `mailinfo` and `am`; emit Git's stderr warning on transfer-decoded CRLF under `Warn` without mutating message/patch bytes.
  4. 4. Build on `SAA-02`'s pre-mailinfo session-claim refactor in `src/command/am.rs:539-604` so NUL-in-message / mailinfo failures (Failure scenario 1) leave a resumable/abortable `am` session in both SQLite and Redb, and audit/map all 21 0.23.49 `#547` failure cases against `libra am` behavior.
  5. 5. Record the formal `intentionally-different` D-layout disposition for `.git/rebase-apply` vs `.libra` `sequence_state` (`DEFER-AM-02` / `DEP-AM-05`, comments #4 TC-0066, #5 TC-0067, #9 TC-0092, #10 TC-0094) and the 21-case audit table in `COMPATIBILITY.md`, `docs/commands/am.md`, `docs/commands/zh-CN/am.md`, `docs/commands/mailinfo.md`, `docs/commands/zh-CN/mailinfo.md`, `docs/development/commands/am.md`, `docs/development/commands/mailinfo.md`, and `docs/development/plan/issues/547.md` (closing `DEFER-AM-01`, `DEFER-AM-02`, `DEFER-AM-04`, and `CLOSE-547`). Sync command docs to `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only am mailinfo`.
  6. 6. Add targeted integration tests in `tests/compat/mail_am_basic_test.rs` and `tests/compat/mailinfo_basic_test.rs` covering `--empty=stop|drop|keep`, `--allow-empty` (TC-0113/0114/0116/0117), all `--whitespace` and `--quoted-cr` modes, NUL-in-message followed by `am --abort`, and TC-0066/0067/0092/0094 Libra-layout session invariants.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [ ] AC1: `libra am --empty=stop|drop|keep` and `libra am --allow-empty` are parsed, persisted across pause/resume, and handle patchless / empty-diff mails (TC-0113/0114/0116/0117) identically to Git (`stop` pauses with active am session and exit 128; `drop` skips with Git-style notice; `keep` creates an empty commit preserving subject/body/author/date; `--allow-empty` aliases `--empty=keep`).
  - [ ] AC2: `libra am --whitespace=<action>` accepts all Git actions (`nowarn`, `warn`, `fix`, `error`, `error-all`, `strip`), applying `strip`/`fix` edits, emitting warnings on `warn`, rejecting added whitespace errors on `error`/`error-all`, and remaining quiet on `nowarn`, while rejecting unknown action names with `LBR-CLI-002` (exit 129).
  - [ ] AC3: `libra am --quoted-cr=<action>` and `libra mailinfo --quoted-cr=<action>` / `mailinfo.quotedCr` accept `nowarn`, `warn`, and `strip`, warning to stderr on transfer-decoded CRLF under `warn`, preserving CRLF silently under `nowarn`, stripping trailing CR under `strip`, and rejecting unknown values before any write.
  - [ ] AC4: Starting `libra am` on a mail containing a NUL byte in commit message body or header fails with the Git NUL diagnostic AND leaves an active `am` session in `sequence_state` (SQLite and pure-Redb) so follow-up `libra am --abort` exits 0 instead of `fatal: no am operation is in progress`.
  - [ ] AC5: The `.git/rebase-apply` vs `.libra` `sequence_state` layout decision (`DEFER-AM-02` / `DEP-AM-05`, covering comments #4 TC-0066, #5 TC-0067, #9 TC-0092, #10 TC-0094) and the full 21-case 0.23.49 `#547` failure reconciliation (`DEFER-AM-04`) are explicitly documented in `COMPATIBILITY.md`, `docs/commands/am.md`, `docs/commands/zh-CN/am.md`, `docs/development/commands/am.md`, `docs/development/plan/issues/547.md`, and synced to `../libra-backend` (`am.en.md`, `mailinfo.en.md`), clearing the `CLOSE-547` AC152 blocker.
  - [ ] AC6: All new and existing `am`/`mailinfo` tests pass identically on both SQLite (`--features storage-sqlite`) and pure-Redb (`--features storage-redb,storage-queue`), with zero rustfmt/clippy warnings and zero `compat_matrix_alignment` / `compat_command_docs_examples_section` drift.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test compat_mail_am_basic --test compat_mailinfo_basic`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test compat_mail_am_basic --test compat_mailinfo_basic`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::am_test::/) | test(/^command::apply_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::am_test::/) | test(/^command::apply_test::/)'`
  - `cargo test --no-default-features --features storage-sqlite --test compat_matrix_alignment --test compat_command_docs_examples_section`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-02] Issue #672: mailinfo & am: general ICONV/WHATWG charset decoding and session-backed NUL diagnostics with am --abort cleanup

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Wave W (`I672-01`) implemented `ISO-8859-1`/`latin1`/`latin-1` decoding and Git NUL messages in `src/command/mailinfo.rs:345-363,684-694,748-753,811-826`. Still missing on `bf950be`: (1) `is_supported_charset` and `charset_bytes_to_utf8` (`src/command/mailinfo.rs:748-753,811-826`) hard-code only `utf-8`/`us-ascii`/`iso-8859-1` and reject other Git/ICONV charsets (`Shift_JIS`, `GB18030`, `windows-1252`, etc.) with `unsupported text charset` (`DEFER-I672-01`; `encoding_rs = "0.8.35"` is already in `Cargo.lock` transitively); (2) `read_mail_from_stdin` (`src/command/mailinfo.rs:236`) and `read_mail_patches` (`src/command/am.rs:2197`) reject raw non-UTF-8 bytes via `String::from_utf8` before inspecting `Content-Type` charset; (3) `start_am` (`src/command/am.rs:555-590`) calls `read_mail_patches` before `state.claim_start()`, so follow-up `libra am --abort` after NUL-in-body (TC-0119) or NUL-in-Subject (TC-0120) still fails with exit 128 (`fatal: no am operation is in progress`); (4) `issues/672.md` `V4` (`t4254#3/#4`) is unchecked, and `mailinfo.rs:1005`, `tests/compat/mailinfo_basic_test.rs:386`, `tests/compat/mail_am_basic_test.rs:2159` still assert `Shift_JIS` is rejected.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Expected behavior: 'Other charsets supported by Git/ICONV should behave similarly' (`DEFER-I672-01` — `Shift_JIS`, `GB18030`, `windows-1252`, etc. still rejected with `unsupported text charset`).
  - Body & AC5 (`t/t4254-am-corrupt.sh#3`, TC-0119): `start_am` calls `read_mail_patches` before `state.claim_start()`, so follow-up `libra am --abort` after NUL-in-body failure still exits 128 (`no am operation is in progress`).
  - Comment #1 (2026-10-31, TC-0120, `t/t4254-am-corrupt.sh#4`): NUL-in-Subject failure in `am` leaves no session, so cleanup `libra am --abort` fails with exit 128 (`no am operation is in progress`).
  - Historical card deviation: `issues/672.md` `V4` (`TC-0119`/`TC-0120` `t4254#3/#4` end-to-end verification) remains unchecked.
- **目标文件与锚点**：
  - `Cargo.toml:140-155`
  - `src/command/mailinfo.rs:220-241,327-370,669-703,747-892,1000-1013`
  - `src/command/am.rs:221-407,539-605,1335-1476,2151-2236`
  - `tests/compat/mailinfo_basic_test.rs:289-402`
  - `tests/compat/mail_am_basic_test.rs:2120-2190`
  - `docs/commands/am.md`
  - `docs/commands/zh-CN/am.md`
  - `docs/commands/mailinfo.md`
  - `docs/commands/zh-CN/mailinfo.md`
  - `docs/development/commands/am.md`
  - `docs/development/commands/mailinfo.md`
  - `COMPATIBILITY.md:215`
  - `docs/development/plan/issues/672.md`
- **实施步骤**：
  1. 1. Add direct dependency `encoding_rs = "0.8.35"` (already pinned in `Cargo.lock`) to `Cargo.toml` `[dependencies]`. Refactor `is_supported_charset` and `charset_bytes_to_utf8` in `src/command/mailinfo.rs:748-753,811-826` to keep strict `utf-8`/`us-ascii` validation and resolve all other WHATWG/ICONV charset labels via `encoding_rs::Encoding::for_label(charset.trim().as_bytes())` (handling `ISO-8859-1`, `windows-1252`, `Shift_JIS`, `GB18030`, `EUC-JP`, `EUC-KR`, `KOI8-R`, `ISO-8859-2..16`, `UTF-16*`, etc.; keep `iso-8859-1`/`latin1` strict byte-to-Unicode `U+0000..U+00FF` mapping so NUL/Latin-1 bytes match ICONV exactly rather than WHATWG windows-1252 remapping). Reject only unrecognized labels with `unsupported text charset '<charset>'`.
  2. 2. Allow raw 8-bit non-UTF-8 mail bodies in `read_mail_from_stdin` (`src/command/mailinfo.rs:220-240`) and `read_mail_patches` (`src/command/am.rs:2197-2200`) by splitting headers (ASCII) from raw body bytes before applying transfer decoding and charset conversion to UTF-8, while preserving UTF-8 validation when no non-UTF-8 charset is declared.
  3. 3. Refactor `start_am` (`src/command/am.rs:539-604`) and `AmPayload` (`src/command/am.rs:250-290`) to mirror Git's `am_setup` -> `am_run` lifecycle: validate CLI flags/inputs and split raw mbox messages first, verify clean start (on non-failing inputs) and claim the `am` session in `sequence_state` (`state.claim_start()`) BEFORE invoking `parse_mail_with_options` on each mail inside `apply_remaining` (storing raw split mail messages or an explicit `PendingMail` / `FailedMailinfo` state in `AmPayload` so `AmState::from_sequence` remains strictly validated and `am --abort` / `am --skip` work cleanly on both SQLite and pure-Redb when mail #0 fails with a NUL byte in body or Subject). Ensure non-existent file / CLI option parse errors still fail before claiming state.
  4. 4. Update `src/command/mailinfo.rs:1005`, `tests/compat/mailinfo_basic_test.rs:386`, and `tests/compat/mail_am_basic_test.rs:2159` so `Shift_JIS` and `GB18030` are positively tested and `x-unknown-charset` tests fail-closed rejection. Add full end-to-end `t4254#3` (TC-0119 body NUL + `am --abort`) and `t4254#4` (TC-0120 Subject NUL in `mailinfo` + `am` + `am --abort`) regression tests in `tests/compat/mail_am_basic_test.rs` and `tests/compat/mailinfo_basic_test.rs`.
  5. 5. Update `docs/commands/am.md`, `docs/commands/zh-CN/am.md`, `docs/commands/mailinfo.md`, `docs/commands/zh-CN/mailinfo.md`, `docs/development/commands/am.md`, `docs/development/commands/mailinfo.md`, `COMPATIBILITY.md`, and `docs/development/plan/issues/672.md` (marking `DEFER-I672-01` and `V4` resolved), and sync website docs via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only am mailinfo`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra mailinfo` and `libra am` decode `ISO-8859-1` and general Git/ICONV-supported charsets (`Shift_JIS`, `GB18030`, `windows-1252`, `ISO-8859-2`, `EUC-JP`, `KOI8-R`, etc. via `encoding_rs`) in both quoted-printable/base64/8bit bodies and RFC 2047 B/Q headers, converting to UTF-8 without `unsupported text charset`.
  - [x] AC2: Truly unknown/unrecognized charset labels (e.g. `charset=x-unknown-charset`) remain fail-closed with `unsupported text charset '<charset>'` (exit 129, `LBR-CLI-002`).
  - [x] AC3: `libra mailinfo` and `libra am` on a quoted-printable `charset=ISO-8859-1` (and non-Latin-1 charset) patch with embedded NUL in body fail non-zero with `a NUL byte in commit log message not allowed` (TC-0119 / `t4254#3`).
  - [x] AC4: `libra mailinfo` and `libra am` on a patch with embedded NUL in the `Subject` header fail non-zero with `a NUL byte in 'Subject' is not allowed` (TC-0120 / `t4254#4`).
  - [x] AC5: When `libra am` fails during `mailinfo` parsing of a corrupt/NUL patch (TC-0119 body NUL or TC-0120 Subject NUL), an `am` session is persisted in `sequence_state` before per-mail `mailinfo` parsing so the follow-up `libra am --abort` exits 0 (and cleans up the session) on both SQLite and pure-Redb instead of failing with `fatal: no am operation is in progress` (128).
  - [x] AC6: Full `t/t4254-am-corrupt.sh#3` (TC-0119) and `#4` (TC-0120) end-to-end sequences pass in integration tests (resolving `issues/672.md` `V4`), and `COMPATIBILITY.md`, `docs/commands/{am,mailinfo}.md`, `zh-CN`, `docs/development/commands/{am,mailinfo}.md`, and `../libra-backend` command docs are synced.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --lib -E 'test(/^command::mailinfo::tests::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test compat_mailinfo_basic --test compat_mail_am_basic`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test compat_mailinfo_basic --test compat_mail_am_basic`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-03] Issue #725: cherry-pick: --empty mutual exclusion with sequencer controls, explicit --empty=stop, and multi-commit empty-stop recovery

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Wave W/Y (`SA-01`, `SA-01b`) completed body TC-0426 (`cherry-pick HEAD` emitting `The previous cherry-pick is now empty`, keeping sequencer state for `--abort`, and `--keep-redundant-commits` mutual exclusion with `--continue`/`--skip`/`--abort`/`--quit`). Still missing on `bf950be`: (1) `CherryPickArgs` (`src/command/cherry_pick.rs:748-773`) omits `"empty"` from `conflicts_with_all` on `continue_pick`, `skip`, `abort`, and `quit`, leaving Comment #1 (TC-0427 / `t3505#14`, withdrawn `SA-01c` -> `DEFER-SA-15`) unimplemented; (2) Comment #2 (TC-0522 / `t3505#15`, explicit `--empty=stop` on no-op commit on detached HEAD + follow-up `--skip`/`--abort`) routes through `EmptyMode::Stop` at `src/command/cherry_pick.rs:2603-2608` but lacks dedicated `t3505#15` regression verification (`DEFER-SA-15`); (3) multi-commit empty stop recovery (`--skip`/`--continue`/`--quit` preserving `todo`, `DEFER-SA-11`) and full `t3505#13/#14/#15` parity (`DEFER-SA-13`) remain unverified.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-10-31, TC-0427, `t3505#14`): `--empty=stop` mutual exclusion with `--continue`/`--skip`/`--abort`/`--quit` (`--empty cannot be used with ...`; withdrawn `SA-01c` -> `DEFER-SA-15`; `cherry_pick.rs:747-773` still omits `empty`).
  - Comment #2 (2026-11-01, TC-0522, `t3505#15`): explicit `cherry-pick --empty=stop <commit>` on a no-op commit on detached `fork^0` and follow-up `--skip`/`--abort` (`DEFER-SA-15`).
  - Historical deferred card `DEFER-SA-11`: multi-commit empty stop (`cherry-pick <R> <V>`) recovery via `--skip`, `--continue`, and `--quit` preserving `todo`.
  - Historical deferred card `DEFER-SA-13`: full upstream-equivalent `t3505#13`/`#14`/`#15` (`TC-0426`/`TC-0427`/`TC-0522`) verification.
- **目标文件与锚点**：
  - `src/command/cherry_pick.rs:747-774,1334-1357,1744-1928,1989-2086,2599-2620`
  - `tests/command/cherry_pick_test.rs`
  - `docs/commands/cherry-pick.md`
  - `docs/commands/zh-CN/cherry-pick.md`
  - `docs/development/commands/cherry-pick.md`
  - `COMPATIBILITY.md:266-267`
- **实施步骤**：
  1. 1. Add `"empty"` to `conflicts_with_all` on `continue_pick`, `skip`, `abort`, and `quit` in `CherryPickArgs` (`src/command/cherry_pick.rs:748-773`) so `--empty=<mode>` with any of `--continue`/`--skip`/`--abort`/`--quit` fails at parse time (`LBR-CLI-002`, exit 129) with clap's `cannot be used with` diagnostic naming `--empty` and the conflicting verb.
  2. 2. Audit and verify `run_cherry_pick` (`src/command/cherry_pick.rs:1334-1357`), `resume_picks` (`src/command/cherry_pick.rs:1744-1809`), `run_cherry_pick_continue` (`1830-1927`), `run_cherry_pick_skip` (`1989-2036`), and `run_cherry_pick_quit` (`2065-2086`) for multi-commit empty stops (`cherry-pick <R> <V>` and `cherry-pick <A> <R> <V>`): confirm `resume_picks` persists `RedundantCommit` cleanly (both SQLite and Redb) without clearing `todo`, `--skip` advances to `<V>`, `commit --allow-empty` concludes the empty stop so `--continue` resumes `<V>`, and `--quit` clears state without altering HEAD/index. Fix any discrepancy found in `resume_picks` or `run_cherry_pick_continue`.
  3. 3. Add comprehensive integration tests in `tests/command/cherry_pick_test.rs` mirroring `t3505#13` (TC-0426), `t3505#14` (TC-0427: `--empty=stop` vs `--continue`/`--skip`/`--abort`/`--quit`), `t3505#15` (TC-0522: detached `fork^0` `cherry-pick --empty=stop main` + `--skip`/`--abort`), and multi-commit empty-stop `--skip`/`commit --allow-empty && --continue`/`--quit` (`DEFER-SA-11`).
  4. 4. Update `docs/commands/cherry-pick.md`, `docs/commands/zh-CN/cherry-pick.md`, `docs/development/commands/cherry-pick.md`, and `COMPATIBILITY.md`, then sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only cherry-pick`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra cherry-pick --empty=stop` (and `--empty=drop`/`--empty=keep`) combined with `--continue`, `--skip`, `--abort`, or `--quit` fails at parse time with exit 129 (`LBR-CLI-002`) and stderr matching `cannot be used with` naming `--empty` and the conflicting operation (TC-0427 / `t3505#14`).
  - [x] AC2: `libra cherry-pick --empty=stop <commit>` on a detached HEAD (`fork^0`) picking a redundant/no-op commit fails with exit 1 (`LBR-CONFLICT-001`), prints `The previous cherry-pick is now empty`, leaves sequencer state active, and permits follow-up `--skip` and `--abort` cleanly (TC-0522 / `t3505#15`).
  - [x] AC3: In a multi-commit pick `libra cherry-pick <R> <V>` where `<R>` is redundant under `--empty=stop`, the sequencer pauses at `<R>` preserving `<V>` in `todo`; `libra cherry-pick --skip` drops `<R>` and lands `<V>`, `libra commit --allow-empty` followed by `libra cherry-pick --continue` keeps `<R>` and lands `<V>`, and `libra cherry-pick --quit` clears sequencer state leaving HEAD/index unchanged (`DEFER-SA-11`).
  - [x] AC4: Full upstream-equivalent sequences for `t/t3505-cherry-pick-empty.sh#13` (TC-0426), `#14` (TC-0427), and `#15` (TC-0522) pass on both SQLite and pure-Redb backends (`DEFER-SA-13`).
  - [x] AC5: `docs/commands/cherry-pick.md`, `docs/commands/zh-CN/cherry-pick.md`, `docs/development/commands/cherry-pick.md`, `COMPATIBILITY.md`, and `../libra-backend` (`cherry-pick.en.md`) document `--empty` mutual exclusion with all four sequencer controls and multi-commit empty-stop recovery.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::cherry_pick_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::cherry_pick_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-04] Issue #726: cherry-pick: non-linear A..B range order, merge/mainline & syntax handling, full rerere-autoupdate controls, and range combinations

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `SAA-03`
- **基线现状（`bf950be`）**：Wave W/Y (`SA-02`, `SA-03`, `SA-03b`) landed linear `A..B` expansion (`src/command/cherry_pick.rs:1205-1215,3385-3429`), repeatable last-wins `--[no-]rerere-autoupdate`, `--continue` conflict checks, and `t3504#7/#8` core assertions. Still missing on `bf950be`: (1) `expand_revision_range` (`src/command/cherry_pick.rs:3385-3429`) uses naive DFS + reverse instead of Git's commit-date/topological `rev-list --reverse A..B` order on non-linear histories, and line 1205 rejects `..B`/`A..`, `A...B`, and `^A B` (`DEFER-SA-14`, `DEFER-SA-04`); (2) `cherry_pick_single_commit` (`src/command/cherry_pick.rs:2230-2252`) rejects `-m` on single-parent commits (blocking `-m` on ranges with mixed commits) and merge-in-range handling is deferred (`DEFER-SA-04`); (3) `CherryPickArgs` (`src/command/cherry_pick.rs:755-773`) omits `"rerere_autoupdate"` / `"no_rerere_autoupdate"` from `conflicts_with_all` on `skip`, `abort`, and `quit` (`DEFER-SA-06`); (4) all four follow-up comments — TC-0442..TC-0444 (`t3504#4-#6`, `DEFER-SA-16`), TC-0482 (`t3508#9`, withdrawn `SA-02b`), TC-0514 (`t3508#8`, withdrawn `SA-02b`), and TC-2332 (`t3430#28`) (`DEFER-SA-14`) — remain unverified.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body / `DEFER-SA-14` & `DEFER-SA-04`: non-linear history traversal order (merges, equal/interleaved timestamps) matching `git rev-list --reverse`, merge commits in `A..B` range & `-m` on non-merge commits, and `..B`/`A..`/`A...B`/`^A B` syntax.
  - Body / `DEFER-SA-06`: `--rerere-autoupdate`/`--no-rerere-autoupdate` mutual exclusion with `--skip`/`--abort`/`--quit`.
  - Comment #1 (2026-10-31, `DEFER-SA-16`): TC-0442..TC-0444 (`t3504#4-#6`: full range `foo..bar-main` with `--rerere-autoupdate`, `rerere.autoUpdate=true`, and `--no-rerere-autoupdate` across `--continue` second conflict `bar`).
  - Comment #2 (2026-10-31, `DEFER-SA-14`, withdrawn `SA-02b`): TC-0482 (`t3508#9`: `cherry-pick -n first..fourth`).
  - Comment #3 (2026-11-01, `DEFER-SA-14`, withdrawn `SA-02b`): TC-0514 (`t3508#8`: `cherry-pick --ff first..fourth`).
  - Comment #4 (2026-11-03, `DEFER-SA-14`): TC-2332 (`t3430#28`: `cherry-pick E..G` in `rebase --continue` conflict flow).
  - Historical deferred card `DEFER-SA-13`: full upstream-equivalent `t3504#7` (`TC-0429`) verification.
- **目标文件与锚点**：
  - `src/command/cherry_pick.rs:540-635,748-774,1202-1226,1669-1675,1931-1936,2230-2253,2564-2569,3382-3433`
  - `src/command/rerere.rs`
  - `tests/command/cherry_pick_test.rs`
  - `tests/command/rebase_test.rs`
  - `docs/commands/cherry-pick.md`
  - `docs/commands/zh-CN/cherry-pick.md`
  - `docs/development/commands/cherry-pick.md`
  - `COMPATIBILITY.md:266-267`
- **实施步骤**：
  1. 1. Replace naive DFS in `expand_revision_range` (`src/command/cherry_pick.rs:3385-3429`) with a Git-compatible `rev-list --reverse` commit-date priority queue (max-heap by `(committer.timestamp, deterministic tie-breaker)` walking reachable commits from positive tips excluding ancestors of negative tips, then reversing) so non-linear DAGs, merges, and equal/interleaved timestamps match `git rev-list --reverse`. Extend revision argument expansion (`src/command/cherry_pick.rs:1202-1225`) to handle empty endpoints in `..B`/`A..` (defaulting to `HEAD`), `A...B` symmetric difference, and `^A B` negative refs.
  2. 2. Align `-m`/`--mainline` handling in `cherry_pick_single_commit` (`src/command/cherry_pick.rs:2230-2252`) and `preflight_pick_gitlinks` (`1669-1674`) with Git >= 2.21: accept `-m` on single-parent commits (ignoring mainline for non-merges, keeping root-commit error only if applicable or matching Git), and ensure encountering a merge commit without `-m` mid-range stops cleanly with consistent sequencer state and Git-aligned diagnostics.
  3. 3. Add `"rerere_autoupdate"` and `"no_rerere_autoupdate"` to `conflicts_with_all` on `skip`, `abort`, and `quit` in `CherryPickArgs` (`src/command/cherry_pick.rs:755-773`) (`DEFER-SA-06`).
  4. 4. Verify `rerere` auto-update persistence across `--continue` in `CherryPickOpts` (`src/command/cherry_pick.rs:540-635,1931-1935,2564-2568`) for multi-conflict ranges (`foo..bar-main`, second conflict `bar`) under `--rerere-autoupdate`, `rerere.autoUpdate=true`, and `--no-rerere-autoupdate`, fixing any gap in `src/command/rerere.rs` or `src/command/cherry_pick.rs` where `rerere` fails to stage or intentionally leaves `bar` unstaged.
  5. 5. Verify and add full integration tests in `tests/command/cherry_pick_test.rs` (and `tests/command/rebase_test.rs` for TC-2332) covering: non-linear DAG order vs Git, merge-in-range & `-m` over mixed ranges, `--[no-]rerere-autoupdate` mutual exclusion with `--skip`/`--abort`/`--quit`, TC-0442/0443/0444 (`t3504#4-#6`), TC-0429 (`t3504#7`), TC-0482 (`t3508#9`: `-n first..fourth`), TC-0514 (`t3508#8`: `--ff first..fourth`), and TC-2332 (`t3430#28`: `cherry-pick E..G` in rebase `--continue` flow).
  6. 6. Update `docs/commands/cherry-pick.md`, `docs/commands/zh-CN/cherry-pick.md`, `docs/development/commands/cherry-pick.md`, and `COMPATIBILITY.md`, and sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only cherry-pick`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `expand_revision_range` matches `git rev-list --reverse A..B` commit order on non-linear histories (merges, diamond DAGs, equal and interleaved commit timestamps) and supports open-ended `..B` / `A..` (defaulting the omitted endpoint to `HEAD`), `A...B` symmetric difference, and `^A B` exclusion syntax (`DEFER-SA-14`, `DEFER-SA-04`).
  - [x] AC2: Merge commits inside a cherry-pick range without `-m` fail with Git-aligned diagnostics and clean sequencer state; passing `-m <n>` on a range containing both merge and single-parent commits applies `-m <n>` to merge commits and ignores `-m` on single-parent commits per Git >= 2.21 (`DEFER-SA-04`).
  - [x] AC3: `--rerere-autoupdate` and `--no-rerere-autoupdate` are mutually exclusive with ALL four sequencer controls (`--continue`, `--skip`, `--abort`, `--quit`) at parse time (`LBR-CLI-002`, exit 129, `DEFER-SA-06`).
  - [x] AC4: Full `t3504#4-#6` (`TC-0442..TC-0444`, comment #1, `DEFER-SA-16`) pass end-to-end over `foo..bar-main`, verifying conflict resolution and staging for `--rerere-autoupdate`, `rerere.autoUpdate=true`, and `--no-rerere-autoupdate` across `--continue` and the second conflict `bar`, alongside `t3504#7` (`TC-0429`, `DEFER-SA-13`).
  - [x] AC5: `cherry-pick -n first..fourth` (TC-0482 / `t3508#9`, comment #2), `cherry-pick --ff first..fourth` (TC-0514 / `t3508#8`, comment #3), and `cherry-pick E..G` inside a `rebase --continue` conflict flow (TC-2332 / `t3430#28`, comment #4) match Git's HEAD, index, and worktree state (`DEFER-SA-14`).
  - [x] AC6: All tests pass on both SQLite and pure-Redb backends, and `docs/commands/cherry-pick.md`, `zh-CN`, `docs/development/commands/cherry-pick.md`, `COMPATIBILITY.md`, and `../libra-backend` (`cherry-pick.en.md`) are updated in sync.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::cherry_pick_test::/) | test(/^command::rerere_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::cherry_pick_test::/) | test(/^command::rerere_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::rebase_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-05] Issue #728: revert & commit: --reference format, default revert message on conflict commit -a, revert -, and full t3501/t7512 parity

- **Lifecycle**: `pending` | **Acceptance**: `pending` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `SAA-06`
- **基线现状（`bf950be`）**：Wave W/Y (`SA-07a`, `SA-07`, `SA-07c`) fixed detached-HEAD revert (TC-2634..2636), staged-changes preflight refusal without leaving stale `revert-state.json`, and `cherry-pick -s -` (`t3501#12` core assertions). Still missing on `bf950be`: (1) Comment #1 TC-2637 (`t3501#18`, withdrawn `SA-07b` -> `DEFER-SA-21`): `RevertArgs` (`src/command/revert.rs:327-395`) lacks `--reference`, `RevertState`/`RevertParams` lack `reference: bool`, and `build_revert_message` (`src/command/revert.rs:1898-1912`) cannot emit `git show -s --pretty=reference` formatting; (2) Comment #1 TC-2807 (`t7512#42`, withdrawn `SA-07d` -> `DEFER-SA-21`): `src/command/commit.rs:2919-2940` only seeds messages from `merge_state`/`MERGE_MSG` and `SQUASH_MSG`, never from a stopped `RevertState`, so `libra revert old new` (conflict) -> `libra commit -a` fails with `error: aborting commit due to empty commit message`; (3) `resolve_commit` (`src/command/revert.rs:2006`) does not resolve `revert -` (`DEFER-SA-10`); (4) `t3501#8-#9` orphan unborn non-ff cherry-pick + `checkout --detach` (`DEFER-SA-17`), detached-HEAD revert conflict `--continue`/`--abort` (`DEFER-SA-12`), staged-deletion refusal + full stopped-state snapshot (`DEFER-SA-18`), `cherry-pick -` error passthrough (`DEFER-SA-23`), and full `t3501#12`/`TC-0484` parity (`DEFER-SA-13`) remain unverified.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Acceptance 3 / `DEFER-SA-17`: `t3501#8-#9` orphan unborn non-fast-forward cherry-pick and subsequent `checkout --detach` transition.
  - Body / `DEFER-SA-12`: detached-HEAD revert conflict `--continue`/`--abort` verification.
  - Body / `DEFER-SA-18`: revert staged-deletion refusal and full stopped-state snapshot (`--continue`/`--abort`).
  - Historical deferred cards `DEFER-SA-10` (`libra revert -`) and `DEFER-SA-23` (`cherry-pick -` previous-checkout read/corrupt error passthrough).
  - Comment #1 (2026-11-03, TC-2637, `t3501#18`, withdrawn `SA-07b` -> `DEFER-SA-21`): `libra revert --reference --no-edit HEAD` fails with `unexpected argument '--reference'`.
  - Comment #1 (2026-11-03, TC-2807, `t7512#42`, withdrawn `SA-07d` -> `DEFER-SA-21`): `libra revert old new` conflict followed by `libra commit -a` fails with `error: aborting commit due to empty commit message` because default revert message is not populated.
  - Historical deferred card `DEFER-SA-13`: full upstream-equivalent `t3501#12` (`TC-0484`) and comment #1 TC-2634..2637/TC-2807 verification.
- **目标文件与锚点**：
  - `src/command/revert.rs:327-396,630-805,940-1010,1896-2010`
  - `src/command/commit.rs:2918-2965,5340-5405`
  - `crates/libra-core/src/internal/log/formatter.rs:265-279`
  - `tests/command/revert_test.rs`
  - `tests/command/commit_test.rs`
  - `docs/commands/revert.md`
  - `docs/commands/zh-CN/revert.md`
  - `docs/development/commands/revert.md`
  - `docs/commands/commit.md`
  - `COMPATIBILITY.md:268`
- **实施步骤**：
  1. 1. Add `#[clap(long = "reference")] pub reference: bool` (mutually exclusive with `--continue`/`--abort`/`--skip`) to `RevertArgs` (`src/command/revert.rs:327-395`), thread `#[serde(default)] reference: bool` through `RevertState` (`src/command/revert.rs:945-985`) and `RevertParams`, and update `build_revert_message` (`src/command/revert.rs:1898-1912`) so `--reference` formats `This reverts commit <abbrev> (<subject>, <author-date-short>).` matching `crates/libra-core/src/internal/log/formatter.rs:266-278` (respecting `core.abbrev` / 7-char default, short author date `YYYY-MM-DD`, no ANSI color).
  2. 2. Add a helper `pub(crate) async fn active_revert_default_message() -> Result<Option<String>, String>` in `src/command/revert.rs` (returning the default revert message for a non-concluded `RevertState`, including `signoff` and `reference`, and also writing/cleaning `MERGE_MSG` in the worktree gitdir on conflict stop/abort/skip/continue if consistent with merge). Wire `src/command/commit.rs:2919-2960` so when `merge_message_seed.is_none()` and a stopped revert exists, `commit` seeds the message from `active_revert_default_message()` (allowing `GIT_EDITOR=true libra commit -a` and `libra commit --no-edit` to succeed with the default revert message, matching `t7512#42` / TC-2807), and clean up `MERGE_MSG` after commit completes.
  3. 3. Support `libra revert -` (`DEFER-SA-10`) in `src/command/revert.rs:429-500` by rewriting a leading `"-"` commit argument through `crate::command::switch::resolve_previous_checkout_target()` (mirroring `src/command/cherry_pick.rs:922`).
  4. 4. Add integration tests in `tests/command/revert_test.rs` and `tests/command/commit_test.rs` covering: `revert --reference --no-edit HEAD` + multi-commit `--continue` (TC-2637 / `t3501#18`), `revert old new` conflict + `GIT_EDITOR=true libra commit -a` (TC-2807 / `t7512#42`), `revert -`, detached-HEAD revert conflict `--continue`/`--abort` (`DEFER-SA-12`), staged-deletion refusal + full stopped-state snapshot (`DEFER-SA-18`), `cherry-pick -` previous-checkout read/corrupt error passthrough (`DEFER-SA-23`), and the full `t3501#8-#9` -> `#12` (`TC-0484`) sequence relying on `SAA-06`'s unborn non-ff cherry-pick.
  5. 5. Update `docs/commands/revert.md`, `docs/commands/zh-CN/revert.md`, `docs/development/commands/revert.md`, `docs/commands/commit.md`, `COMPATIBILITY.md`, and sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only revert commit`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [ ] AC1: `libra revert --reference --no-edit <commit>` formats the commit message body using Git's `reference` pretty format (`This reverts commit <abbrev> (<subject>, <YYYY-MM-DD>).`), persists `reference: bool` in `RevertState` across conflict `--continue`/`--skip` and conflict `commit -a`, and passes the `t3501#18` (TC-2637) scenario (`DEFER-SA-21`).
  - [ ] AC2: When `libra revert` stops on a conflict (e.g. `libra revert old new`), a subsequent `GIT_EDITOR=true libra commit -a` (or `libra commit --no-edit`) automatically receives the default revert commit message (respecting `--signoff` and `--reference`), succeeds with exit 0, concludes/advances the stopped revert state, and clears any transient `MERGE_MSG` — passing `t7512#42` (TC-2807, `DEFER-SA-21`).
  - [ ] AC3: `libra revert -` resolves `-` as the first revision argument to `@{-1}` via `switch::resolve_previous_checkout_target` (`DEFER-SA-10`), and `cherry-pick -` preserves `LBR-IO-001` / `LBR-REPO-002` error passthrough on unreadable or corrupt previous-checkout navigation records (`DEFER-SA-23`).
  - [ ] AC4: Detached-HEAD revert conflict `--continue` and `--abort` (`DEFER-SA-12`), staged-deletion preflight refusal without stale `revert-state.json` and full revert conflict stopped-state snapshot (`--continue`/`--abort`, `DEFER-SA-18`), plus the `t3501#8-#9` orphan unborn non-fast-forward cherry-pick -> `checkout --detach` -> `t3501#12` `checkout -b side-branch` + `cherry-pick -s -` sequence (`DEFER-SA-17`, `DEFER-SA-13`) all pass on both SQLite and pure-Redb.
  - [ ] AC5: `docs/commands/revert.md`, `docs/commands/zh-CN/revert.md`, `docs/development/commands/revert.md`, `docs/commands/commit.md`, `COMPATIBILITY.md`, and `../libra-backend` (`revert.en.md`, `commit.en.md`) are updated in sync.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::revert_test::/) | test(/^command::commit_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::revert_test::/) | test(/^command::commit_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(=command::cherry_pick_test::cherry_pick_t3501_12_signoff_dash_tc0484)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-06] Issue #730: cherry-pick: general unborn HEAD support (non-root --ff, non---ff pick, conflict/--abort, ORIG_HEAD/GC) and --ff staged-entry protection

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `SAA-04`
- **基线现状（`bf950be`）**：Wave W/Y (`SA-05`, `SA-05c`) handled ONLY the narrow case `cherry-pick --ff <root-commit>` on an unborn branch with an empty index (`src/command/cherry_pick.rs:1193-1200,2157-2226`). Still missing on `bf950be`: (1) `cherry_pick_single_commit` (`src/command/cherry_pick.rs:2590-2592`) still fails with `failed to resolve current HEAD` for `cherry-pick --ff <non-root-commit>` and all non-`--ff` `cherry-pick <commit>` on an unborn HEAD (`DEFER-SA-17`, withdrawn `SA-05a`/`SA-05b`); (2) `CherryPickState` (`head_orig: ObjectHash`), `create_cherry_pick_commit` (`parent_id: &ObjectHash`, lines 2774-2875), and `run_cherry_pick_abort` (`2038-2063`) cannot represent or recover an unborn start (`head_orig = None` encoded as zero-OID); `crates/libra-core/src/internal/pseudo_ref.rs:211-217` does not suppress all-zero `head_orig` from `ORIG_HEAD`; (3) born-branch `--ff` (`src/command/cherry_pick.rs:2162-2226`) still runs `reset_hard` without protecting staged entries while unborn `--ff` (`1193-1200`) uses a stricter-than-Git empty-index refusal (`DEFER-SA-22`); (4) full `t3506#11` / TC-0513 closure gate (`DEFER-SA-13`) remains open.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body Summary & Acceptance 1 / `DEFER-SA-17` (withdrawn `SA-05a`/`SA-05b`): general unborn HEAD cherry-pick — `cherry-pick --ff <non-root-commit>` and non-`--ff` `cherry-pick <commit>` still fail with `failed to resolve current HEAD` (`src/command/cherry_pick.rs:2590`), plus unborn conflict pause/`--abort`, zero-OID `head_orig` encoding, `ORIG_HEAD` projection, and GC black-box safety.
  - Historical deferred card `DEFER-SA-22`: born-branch `--ff` staged-entry protection (currently `reset_hard` drops staged entries) and unborn `--ff`'s stricter-than-Git empty-index refusal.
  - Body Acceptance 4 / `DEFER-SA-13`: full upstream-equivalent `t3506-cherry-pick-ff.sh#11` (`TC-0513`) verification and clearing `plan-20261117-sequencer-am.md` partial-closure gate.
- **目标文件与锚点**：
  - `src/command/cherry_pick.rs:1191-1201,1256-1395,1940-2065,2156-2228,2589-2638,2774-2985,3520-3655`
  - `crates/libra-core/src/internal/sequencer/mod.rs:150-350`
  - `crates/libra-core/src/internal/pseudo_ref.rs:202-250`
  - `src/command/maintenance.rs:3080-3100,5339-5385`
  - `tests/command/cherry_pick_test.rs`
  - `tests/sequencer_snapshot_roundtrip.rs`
  - `docs/commands/cherry-pick.md`
  - `docs/commands/zh-CN/cherry-pick.md`
  - `docs/development/commands/cherry-pick.md`
  - `COMPATIBILITY.md:266-267`
- **实施步骤**：
  1. 1. Update `CherryPickState` (`src/command/cherry_pick.rs:3550-3650`) and `SequenceAdvance` to store `head_orig: Option<ObjectHash>`, serializing via `crates/libra-core/src/internal/sequencer/mod.rs::encode_optional_oid` / `decode_optional_oid` (all-zero OID for unborn) identically across SQLite and Redb. Allow `sequence_anchor` in `run_cherry_pick` (`src/command/cherry_pick.rs:1256-1276`) and conflict/empty-stop saves (`1311-1394`) to operate when `head_orig` is `None`.
  2. 2. Update `cherry_pick_single_commit` (`src/command/cherry_pick.rs:2589-2638`) and `create_cherry_pick_commit` (`src/command/cherry_pick.rs:2774-2875`) to accept `parent_id: Option<&ObjectHash>`: when `HEAD` is unborn (`None`), compare candidate `tree_id` against the canonical empty tree for redundancy checks, create a parentless root commit (`parents = Vec::new()`), and create the unborn branch ref (`Branch::create_branch_exclusive` / CAS on Redb, `Branch::update_branch_with_conn` on SQLite) atomically with reflog (`zero_oid -> new_oid`) and sequence advancement. Also handle `run_cherry_pick_continue` (`1941-1963`), `run_cherry_pick_skip` (`2009`), and `run_cherry_pick_abort` (`2038-2063`) when `head_orig` is `None` (deciding and documenting Git's `cannot abort from a branch yet to be born` vs clean unborn restore — match Git's unborn behavior cleanly and keep `--quit` working).
  3. 3. Update `crates/libra-core/src/internal/pseudo_ref.rs:211-217` so an all-zero `state.head_orig` does NOT emit a fake zero-OID `ORIG_HEAD` (projects `None`), and verify `src/command/maintenance.rs:3080-3099,5339-5381` skips all-zero `head_orig` in `sequence_state` GC root walks on both SQLite and Redb.
  4. 4. Replace the unconditional `reset_hard` in born-branch `--ff` (`src/command/cherry_pick.rs:2162-2226`) and the blanket empty-index check in unborn `--ff` (`1193-1200`) with a unified staged-entry protection preflight (`DEFER-SA-22`): refuse when the index contains staged changes that differ from HEAD (or target on unborn) before mutating the worktree or branch ref.
  5. 5. Add integration tests in `tests/command/cherry_pick_test.rs` and `tests/sequencer_snapshot_roundtrip.rs` covering `t3506#11` (TC-0513), unborn `cherry-pick --ff <non-root>`, unborn non-`--ff` single and multi-commit `cherry-pick`, unborn conflict pause + `--continue`/`--skip`/`--abort`/`--quit`, `ORIG_HEAD` non-leakage, `libra gc` safety on unborn paused state, and born/unborn `--ff` staged-entry protection.
  6. 6. Update `docs/commands/cherry-pick.md`, `docs/commands/zh-CN/cherry-pick.md`, `docs/development/commands/cherry-pick.md`, and `COMPATIBILITY.md`, and sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only cherry-pick`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: On an unborn branch (`checkout --orphan unborn`), `libra cherry-pick --ff <root-commit>` fast-forwards HEAD to `<root-commit>` (`test_cmp_rev first HEAD` passes, TC-0513 / `t3506#11`), AND `libra cherry-pick --ff <non-root-commit>` and non-`--ff` `libra cherry-pick <commit>` (plus `-n`) succeed by replaying against the empty base tree and creating a root commit on the unborn branch instead of failing with `failed to resolve current HEAD` (`DEFER-SA-17`).
  - [x] AC2: Multi-commit cherry-pick starting on an unborn branch (`cherry-pick <A> <B>` or conflict pause on commit #1 or #2) persists `CherryPickState` with optional/zero-OID `head_orig` via `sequencer::encode_optional_oid`/`decode_optional_oid`, supports `--continue`, `--skip`, `--quit`, and `--abort` (matching Git's unborn abort contract / restoring unborn state cleanly without corrupting SQLite or Redb), suppresses `ORIG_HEAD` when `head_orig` is all-zero in `pseudo_ref.rs`, and passes `libra gc` safely (`DEFER-SA-17`).
  - [x] AC3: Both born-branch and unborn-branch `cherry-pick --ff` protect local staged entries that differ from HEAD/target rather than silently discarding them via `reset --hard`, while allowing non-conflicting fast-forward semantics matching Git's `checkout_fast_forward` (`DEFER-SA-22`).
  - [x] AC4: Full upstream-equivalent `t/t3506-cherry-pick-ff.sh#11` (`TC-0513`, `DEFER-SA-13`) and orphan unborn non-ff cherry-pick (`t3501#8-#9` building block) pass on both SQLite and pure-Redb backends.
  - [x] AC5: `docs/commands/cherry-pick.md`, `docs/commands/zh-CN/cherry-pick.md`, `docs/development/commands/cherry-pick.md`, `COMPATIBILITY.md`, and `../libra-backend` (`cherry-pick.en.md`) are updated in sync, removing the `#730` partial-closure caveat.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::cherry_pick_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::cherry_pick_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test sequencer_snapshot_roundtrip --lib -E 'test(/^internal::pseudo_ref::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test sequencer_snapshot_roundtrip --lib -E 'test(/^internal::pseudo_ref::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-07] Issue #731: cherry-pick --empty=drop/keep & show --pretty=format:%B trailing newline parity verification and regression tests

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AB, 2026-12-05 — verified `cherry-pick --empty=drop/keep` & fixed `show --pretty=format:%B` extra trailing newline vs Git 2.56.0 across the `DEFER-SA-15` matrix) | **Priority**: `P2` | **Kind**: `verify_and_test` | **Depends on**: `SAA-06`
- **基线现状（`bf950be`）**：Production code is ALREADY LANDED on `bf950be`: `SA-06` and `I979-01` fixed `src/command/show.rs:1346-1363` (`Terminator::None` / `format:` with `--no-patch` or `suppress_patch` omits trailing extra newline), `crates/libra-core/src/internal/log/formatter.rs:639-652` ensures single trailing `\n` for `%B`, and `src/command/cherry_pick.rs:2783-2789` (`create_cherry_pick_commit`) normalizes `--empty=keep` commit messages to a single trailing `\n`. Only verification + regression tests + closure remain: Comment #1 (`TC-0524` / `t3505#17` `cherry-pick --empty=keep main` + `show --no-patch --pretty=format:%B HEAD` parity) and the `DEFER-SA-15` `show` format variants (`tformat:`, implicit `--format=%B`, `medium`, `oneline`, `format:` + `--stat`/patch) were explicitly narrowed out of `SA-06` without tests.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-01, TC-0524, `t3505#17`): `cherry-pick --empty=keep main` followed by `test_commit_message` (`show --no-patch --pretty=format:%B HEAD`) narrowed out of `SA-06` and deferred to `DEFER-SA-15` without verification.
  - Historical deferred card `DEFER-SA-15`: `show` format variants beyond `--pretty=format:%B` (`tformat:`, implicit `--format=%B`, default `medium`, `oneline`, and `format:` + `--stat`/patch separator) byte-for-byte parity vs Git.
  - Historical deferred card `DEFER-SA-13`: full upstream-equivalent `t3505#16` (`TC-0523`) and `t3505#17` (`TC-0524`) verification.
- **目标文件与锚点**：
  - `src/command/show.rs:1323-1365`
  - `src/command/cherry_pick.rs:2774-2795`
  - `tests/command/cherry_pick_test.rs:5738-5825`
  - `tests/command/show_test.rs:2443-2555`
  - `COMPATIBILITY.md`
  - `docs/commands/show.md`
- **实施步骤**：
  1. 1. Add a Git-side-by-side regression test `cherry_pick_empty_keep_show_message_matches_git` in `tests/command/cherry_pick_test.rs` (mirroring `cherry_pick_empty_drop_show_message_matches_git` at line 5741) reproducing `t/t3505-cherry-pick-empty.sh#17` (`TC-0524`: detached `fork^0`, `cherry-pick --empty=keep main`, asserting HEAD advances and `show --no-patch --pretty=format:%B HEAD` matches Git byte-for-byte with no extra trailing blank line).
  2. 2. Add byte-for-byte Git parity tests in `tests/command/show_test.rs` for the `DEFER-SA-15` format matrix (`--pretty=tformat:%B`, `--format=%B`, `--pretty=medium`, `--oneline`, `--pretty=format:%B --stat`, and `--pretty=format:%B` without `-s` on both non-empty and `--empty=keep` empty commits). If `show.rs:1358` emits a spurious separator newline when `!args.no_patch` on an empty commit with zero diff/stat output, apply the minimal guard in `src/command/show.rs` so output matches Git byte-for-byte.
  3. 3. Run the verification suite on both SQLite and pure-Redb backends, confirm `COMPATIBILITY.md` and `docs/commands/show.md` / `../libra-backend` (`show.en.md`) have no drift (`sync-libra-command-docs.py --only show`), and record full `#731` closure evidence.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `t/t3505-cherry-pick-empty.sh#17` (TC-0524, comment #1): on detached `fork^0`, `libra cherry-pick --empty=keep main` exits 0, creates a new commit, and `libra show --no-patch --pretty=format:%B HEAD` matches Git byte-for-byte (`"add file2 on main\n"`, no extra trailing blank line).
  - [x] AC2: `t/t3505-cherry-pick-empty.sh#16` (TC-0523, body): `libra cherry-pick --empty=drop main` drops the redundant pick, keeps HEAD unchanged, and `libra show --no-patch --pretty=format:%B HEAD` matches Git byte-for-byte (`"add file2 on the side\n"`).
  - [x] AC3: Remaining `DEFER-SA-15` `show` format variants (`--pretty=tformat:%B`, implicit `--format=%B`, `--pretty=medium`, `--oneline`, and `--pretty=format:%B` with `--stat` and patch output on both normal and empty commits) match Git stdout byte-for-byte (fixed extra trailing newline in `src/command/show.rs` vs Git 2.56.0).
  - [x] AC4: All regression tests pass on both SQLite and pure-Redb backends, and `COMPATIBILITY.md` / `docs/commands/show.md` / `../libra-backend` (`show.en.md`) accurately reflect verified `--empty=drop` and `--empty=keep` parity for `#731` closure.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(=command::cherry_pick_test::cherry_pick_empty_drop_show_message_matches_git) | test(/cherry_pick_empty_keep/) | test(/^command::show_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(=command::cherry_pick_test::cherry_pick_empty_drop_show_message_matches_git) | test(/cherry_pick_empty_keep/) | test(/^command::show_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-08] Issue #780: rebase: -r/--rebase-merges, -s/--strategy & -X/--strategy-option, --show-current-patch, full signing-stop recovery, and SSH/GPG -f combinations

- **Lifecycle**: `pending` | **Acceptance**: `pending` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Wave W/Y (`SA-08a`, `SA-08b`, `SA-08m`, `SA-08g`, `SA-08h`, `SA-08j`, `SA-08`) landed `-f`/`--force-rebase` (`src/command/rebase.rs:325-330,3952-3960`), replay signing and `ReplayErrorKind::Sign` stop/`--continue`/`--abort` for `pick`/`squash`/`fixup`, `--autosquash`/`--no-autosquash`, `-m`/`--merge`, and explicit `LBR-UNSUPPORTED` diagnosis for `--apply` (`907-915`). Still missing on `bf950be`: (1) `RebaseArgs` (`src/command/rebase.rs:267-459`) lacks `-r`/`--rebase-merges`, `-s`/`--strategy` (and line 389 currently binds `-s` to `--signoff`, colliding with Git's `-s recursive`!), and `-X`/`--strategy-option`, while `src/command/rebase_todo.rs` lacks `label`/`reset`/`merge` instructions (`DEFER-SA-02`, TC-2371 `t3418#7`); (2) `RebaseArgs` lacks `--show-current-patch`, and `TC-2289` (`t3400#31`: `--apply -f --onto init HEAD^` + `--show-current-patch`) is unaddressed (`DEFER-SA-03`, `DEFER-SA-19`); (3) `TC-2488` (`t3415#23`: `-i --force-rebase --autosquash HEAD~4` & `backup-git-rebase-todo`), `TC-0931` (`t7528#1` SSH `rebase -f`), `TC-2972` (`t7030#2`), and `TC-2974` (`t7031#1`) lack end-to-end verification (`DEFER-SA-19`, `DEFER-SA-13`); (4) `rebase --skip` from `ReplayErrorKind::Sign` stop state and signing-failure recovery on `reword`/`edit`/`amend!`/`fixup -C`/`fixup -c` + post-replay rewrite paths are unimplemented (`DEFER-SA-08`).
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #1 (2026-11-01, TC-0931, `t/t7528-signed-commit-ssh.sh#1`, `DEFER-SA-19`): `rebase -f HEAD^^` preserving SSH signing (`gpg.format=ssh`) and `sixth-signed`/`seventh-signed` tags.
  - Comment #2 (2026-11-03, TC-2289, `t3400#31`, `DEFER-SA-03` + `DEFER-SA-19`): `rebase --apply -f --onto init HEAD^` and `--show-current-patch`.
  - Comment #2 (2026-11-03, TC-2371, `t3418#7`, `DEFER-SA-02`): `rebase -i -f -r -m -s recursive --strategy-option=theirs HEAD~2` (`-r`/`--rebase-merges`, `-s recursive` colliding with `-s` on `--signoff`, and `--strategy-option=theirs`).
  - Comment #2 (2026-11-03, TC-2488, `t3415#23`, `DEFER-SA-03` + `DEFER-SA-19`): `rebase -i --force-rebase --autosquash HEAD~4` (`empty2` in `backup-git-rebase-todo`).
  - Comment #2 (2026-11-03, TC-2972 `t7030#2` & TC-2974 `t7031#1`, `DEFER-SA-19`): `rebase -f HEAD^^` with signed/SSH-signed tags.
  - Historical deferred card `DEFER-SA-08`: `rebase --skip` from signing-failure stop state + signing-failure stop/continue/abort recovery for `reword`/`edit`/`amend!`/`fixup -C`/`fixup -c` and post-replay message-rewrite paths.
  - Historical deferred card `DEFER-SA-13` & `REL-SA-01`: full upstream-equivalent `t7510#2` (`TC-0911`) verification, `rebase --help` `-f`/`--force-rebase` verification, and release closeout.
- **目标文件与锚点**：
  - `src/command/rebase.rs:267-460,800-820,905-920,1545-1625,2040-2085,3950-4130,4400-4450,4900-4930,6320-6355`
  - `src/command/rebase/state.rs:60-120,330-400,670-830`
  - `src/command/rebase_todo.rs:15-120`
  - `tests/command/rebase_test.rs`
  - `tests/command/rebase_interactive_test.rs`
  - `docs/commands/rebase.md`
  - `docs/commands/zh-CN/rebase.md`
  - `docs/development/commands/rebase.md`
  - `COMPATIBILITY.md:266-270`
- **实施步骤**：
  1. 1. Fix the `-s` flag conflict in `RebaseArgs` (`src/command/rebase.rs:389`): keep `--signoff` long-only (matching Git; zero existing tests pass `-s` for signoff, update `docs/commands/rebase.md:11,37`), and add `-s`/`--strategy=<strategy>` (accepting `ort` and `recursive` mapped to Libra's unified 3-way merge engine; rejecting unknown strategies with `LBR-CLI-002`), repeatable `-X`/`--strategy-option=<ours|theirs>` (threaded through `RebaseState`/`RebaseAuxState` into `replay_commit_with_unified_merge` on both start and `--continue`/`--skip`), and `-r`/`--rebase-merges[=<mode>]`.
  2. 2. Extend `TodoInstruction` in `src/command/rebase_todo.rs:26-67` with `Label { name }`, `Reset { label }`, and `Merge { commit, label, oneline }` instructions, generate merge-preserving todo graphs when `-r`/`--rebase-merges` is active in `src/command/rebase.rs`, and execute `label`/`reset`/`merge` (including `-X ours`/`theirs` conflict handling and `--continue`/`--abort`) in `drive_interactive`, persisting label maps in `RebaseAuxState` across SQLite and Redb.
  3. 3. Add `--show-current-patch` to `RebaseArgs` (`src/command/rebase.rs:267-315`, mutually exclusive with `--continue`/`--abort`/`--skip`/`upstream`), rendering `show` output for `state.stopped_sha` (or failing with `no rebase in progress` when inactive). Verify `-f --onto <newbase> <upstream>` conflict stop + `--show-current-patch` (`TC-2289`), and document/reconcile `--apply`'s explicit `LBR-UNSUPPORTED-001` classification (or delegate apply-only patch replay if desired; keep `COMPATIBILITY.md` truthful).
  4. 4. Verify `rebase -i --force-rebase --autosquash` (`src/command/rebase.rs:1579-1620`) ensures empty commits (`empty2`) remain present in the `git-rebase-todo` passed to `GIT_SEQUENCE_EDITOR` (`TC-2488` / `t3415#23`), fixing any filtering bug if empty commits are dropped when `--force-rebase` is set.
  5. 5. Extend `ReplayErrorKind::Sign` stop/recovery (`DEFER-SA-08`) in `src/command/rebase.rs`: allow `libra rebase --skip` from a signing-failure stop state (resetting index/worktree to `current_head` and advancing the todo), and route `reword`, `edit`, `amend!`, `fixup -C`, `fixup -c`, and post-replay message-rewrite commits through the same `Sign`-stop persistence contract so `--continue`/`--skip`/`--abort` recover cleanly without losing state.
  6. 6. Add end-to-end integration tests in `tests/command/rebase_test.rs` and `tests/command/rebase_interactive_test.rs` covering: TC-0911 (`t7510#2`), TC-0931 (`t7528#1` SSH `rebase -f`), TC-2972 (`t7030#2`), TC-2974 (`t7031#1`) with `verify-tag` checks, TC-2289 (`-f --onto` + `--show-current-patch`), TC-2371 (`-i -f -r -m -s recursive --strategy-option=theirs HEAD~2` + `--continue`), TC-2488 (`-i --force-rebase --autosquash` + `backup-git-rebase-todo` `empty2`), `rebase --help` `-f`/`--force-rebase` presence, and `DEFER-SA-08` signing-failure `--skip`/`reword`/`edit`/`fixup -C`/`fixup -c` recovery.
  7. 7. Update `docs/commands/rebase.md`, `docs/commands/zh-CN/rebase.md`, `docs/development/commands/rebase.md`, and `COMPATIBILITY.md`, and sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only rebase`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [ ] AC1: `libra rebase` accepts `-r`/`--rebase-merges[=<mode>]`, `-s`/`--strategy=<strategy>` (resolving the CLI flag collision where `src/command/rebase.rs:389` currently stole `-s` for `--signoff`; keep `--signoff` long-only matching Git), and repeatable `-X`/`--strategy-option=<opt>` (`ours`/`theirs`), persisting them in `RebaseState`/`RebaseAuxState` across `--continue`/`--skip`/`--abort` so `libra rebase -i -f -r -m -s recursive --strategy-option=theirs HEAD~2` (TC-2371 / `t3418#7`, comment #2, `DEFER-SA-02`) executes and completes cleanly.
  - [ ] AC2: `libra rebase --show-current-patch` displays the commit/patch for the stopped commit (`stopped_sha` / `REBASE_HEAD`) during a paused rebase, `-f --onto init HEAD^` works with conflict pause and `--show-current-patch` (`TC-2289` / `t3400#31`, `DEFER-SA-03` + `DEFER-SA-19`), and `--apply` is either routed cleanly or explicitly classified in `COMPATIBILITY.md` + `docs/commands/rebase.md` as `intentionally-different`/`unsupported` with deterministic `LBR-UNSUPPORTED-001` diagnostics.
  - [ ] AC3: `libra rebase -i --force-rebase --autosquash HEAD~4` generates a `git-rebase-todo` preserving empty commits (`empty2`) visible to `GIT_SEQUENCE_EDITOR` (`backup-git-rebase-todo` check in `t3415#23` / TC-2488, comment #2, `DEFER-SA-03` + `DEFER-SA-19`) and folds autosquash targets accurately.
  - [ ] AC4: `libra rebase -f HEAD^^` under both OpenPGP (`t7510#2` TC-0911, `t7030#2` TC-2972) and SSH signing (`gpg.format=ssh`, `t7528#1` TC-0931 comment #1, `t7031#1` TC-2974 comment #2) re-signs commits, produces valid `sixth-signed`/`seventh-signed` tags verifiable via `libra verify-tag` / `libra log --show-signature`, and `libra rebase --help` advertises `-f`/`--force-rebase` (`DEFER-SA-19`, `DEFER-SA-13`).
  - [ ] AC5: `libra rebase --skip` cleanly skips a commit stopped on `ReplayErrorKind::Sign` and advances the remaining todo, and signing failures during `reword`, `edit`, `amend!`, `fixup -C`, `fixup -c`, and post-replay message-rewrite paths pause cleanly with `--continue`/`--skip`/`--abort` recovery (`DEFER-SA-08`).
  - [ ] AC6: All tests pass on both SQLite and pure-Redb backends; `docs/commands/rebase.md`, `docs/commands/zh-CN/rebase.md`, `docs/development/commands/rebase.md`, `COMPATIBILITY.md`, and `../libra-backend` (`rebase.en.md`) are updated in sync (including removing the non-Git `-s` alias from `--signoff` in docs).
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::rebase_test::/) | test(/^command::rebase_interactive_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::rebase_test::/) | test(/^command::rebase_interactive_test::/)'`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-09] Issue #831: apply: corrupt patch diagnostics with <file>:<line>, binary/rename --stat --summary parity, and t4012#2/#7/#10 verification

- **Lifecycle**: `done` | **Acceptance**: `locally-accepted` (Wave AC, 2026-12-06) | **Priority**: `P0` | **Kind**: `implementation` | **Depends on**: 无
- **基线现状（`bf950be`）**：Wave W/Y (`WC-08`) implemented `ApplyArgs::summary` (`src/command/apply.rs:903-905`), `format_apply_stat` (`1923-2007`), `format_apply_summary` (`2033-2054`), and `apply_stat_summary_binary_stdin` (`t4012#2` / TC-1163). Still missing on `bf950be`: (1) Comment #2 (TC-1183 / `t4012#7`): `read_patch` (`src/command/apply.rs:1008`) merges patch inputs into one `String` without retaining filenames (`broken` vs `<stdin>`) or 1-based line numbers; `preprocess_patch_pipeline` (`src/command/apply.rs:1476-1535,1735-1775`) returns generic `"corrupt patch: ..."` strings wrapped in `CliError::fatal` (`fatal:` prefix instead of `error:`), emitting NO `<file>:<line>`; and `format_apply_stat`/`format_apply_numstat`/`format_apply_summary` (`src/command/apply.rs:1933,2015,2037`) silently `continue` on `parse_section_headers_metadata` errors; (2) Comment #1 (TC-1182 / `t4012#10`): `format_apply_summary` (`src/command/apply.rs:2033-2054`) omits `rename` / `copy` summary lines and lacks a `diff --cached --binary` -> `apply --stat --summary` integration test.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Comment #2 (2026-11-01, TC-1183, `t/t4012-diff-binary.sh#7`): `apply --stat --summary broken` must detect corrupt patch and report offending line matching `error.*broken:<line>` (`apply.rs` currently emits `fatal: corrupt patch: ...` with no `<file>:<line>` and swallows metadata parse errors in report functions).
  - Comment #1 (2026-11-01, TC-1182, `t/t4012-diff-binary.sh#10`): `diff --cached --binary >current && apply --stat --summary current` with binary/rename summary reporting (`format_apply_summary` currently omits rename/copy lines and lacks `t4012#10` test).
- **目标文件与锚点**：
  - `src/command/apply.rs:987-1160,1450-1620,1725-1785,1920-2060`
  - `tests/command/apply_test.rs`
  - `docs/commands/apply.md`
  - `docs/commands/zh-CN/apply.md`
  - `docs/development/commands/apply.md`
  - `COMPATIBILITY.md:214`
- **实施步骤**：
  1. 1. Refactor `read_patch` (`src/command/apply.rs:1008`) into a per-source patch reader returning `Vec<NamedPatchInput { source: String, text: String }>` (using `<stdin>` when reading stdin or `-`, and preserving the CLI path verbatim such as `broken` for named files). Track the exact 1-based source line number for every line as sections are split and validated in `preprocess_patch_pipeline` (`src/command/apply.rs:1476-1620,1735-1780`) and binary payload parsing (`parse_section_headers_metadata`).
  2. 2. Report corrupt patch errors via Git's exact diagnostic template: `error: corrupt patch at {source}:{line}` (and `error: corrupt binary patch at {source}:{line}: {detail}` / `error: unrecognized binary patch at {source}:{line}` for binary sections), using `CliError::failure(...)` (so line 1 renders `error: ...`, not `fatal: ...`) with exit code 128 and `StableErrorCode::CliInvalidArguments`, and confirm how non-TTY human vs structured stderr interacts with `t4012#7`'s `expr "$detected" : "error.*broken:\([0-9]*\)$"` check (keep `--json` emitting the JSON error envelope on stderr; document/honor `LIBRA_ERROR_JSON=0` or match `apply.rs:1131-1143`'s `eprintln!("error: ...")` + `CliError::silent_exit(128)` when `!output.is_json()` if required so `2>detected` contains solely `error: corrupt patch at broken:<line>` matching Git's exact stderr contract!).
  3. 3. Change `format_apply_stat`, `format_apply_numstat`, and `format_apply_summary` (`src/command/apply.rs:1923-2054`) to return `Result<String, String>` instead of swallowing `parse_section_headers_metadata` errors with `else { continue; }`, propagating corrupt binary/header errors with `{source}:{line}` even in report-only mode (`--stat --summary`).
  4. 4. Extend `format_apply_summary` (`src/command/apply.rs:2033-2054`) to render Git-format `rename` and `copy` summary lines (` rename <from> => <to> (<pct>%)` / ` copy <from> => <to> (<pct>%)`, matching Git's compact `{old => new}` prefix/suffix folding when applicable) in addition to `create mode`, `delete mode`, and `mode change`.
  5. 5. Add integration tests in `tests/command/apply_test.rs` mirroring `t4012#7` (TC-1183: `sed s/-CIT/xCIT/` into `broken`, run `libra apply --stat --summary broken`, extract line number via `error.*broken:([0-9]+)$`, verify line N of `broken` is `xCIT`; also test corrupt stdin `<stdin>:<line>` and corrupt binary patch line reporting) and `t4012#10` (TC-1182: `libra diff --cached --binary >current && libra apply --stat --summary current` including binary and rename changes), plus keep `apply_stat_summary_binary_stdin` (`t4012#2` / TC-1163) green.
  6. 6. Update `docs/commands/apply.md`, `docs/commands/zh-CN/apply.md`, `docs/development/commands/apply.md`, and `COMPATIBILITY.md`, and sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only apply`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [x] AC1: `libra apply --stat --summary broken` (where `broken` has a corrupted hunk line such as `xCIT` replacing `-CIT`, TC-1183 / `t/t4012-diff-binary.sh#7`, comment #2) exits non-zero (128), writes nothing to worktree/index, and prints `error: corrupt patch at broken:<line>` on stderr where `<line>` is the exact 1-based line number of `xCIT` in `broken` (matching `expr "$detected" : "error.*broken:\([0-9]*\)$"` in human mode / `LIBRA_ERROR_JSON=0` and reporting the exact line in structured/JSON mode).
  - [x] AC2: Corrupt binary patch payloads or malformed headers under `--stat`, `--numstat`, `--summary`, `--check`, or normal apply fail closed with `error: corrupt binary patch at <file>:<line>` / `error: corrupt patch at <file>:<line>` (using `<stdin>` when reading from stdin) instead of silently skipping the section in `format_apply_stat`/`format_apply_numstat`/`format_apply_summary`.
  - [x] AC3: `libra diff --cached --binary >current && libra apply --stat --summary current` (TC-1182 / `t/t4012-diff-binary.sh#10`, comment #1) exits 0 and renders both the `--stat` binary lines and `--summary` create/delete/mode-change/rename/copy lines matching Git.
  - [x] AC4: `libra apply --stat --summary < diff` for binary file changes (TC-1163 / `t/t4012-diff-binary.sh#2`, body) continues to pass identically on both SQLite and pure-Redb backends.
  - [x] AC5: `docs/commands/apply.md`, `docs/commands/zh-CN/apply.md`, `docs/development/commands/apply.md`, `COMPATIBILITY.md`, and `../libra-backend` (`apply.en.md`) document corrupt-patch `<file>:<line>` diagnostics and rename/copy `--summary` output.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::apply_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::apply_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test compat_mail_am_basic`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`

### [SAA-10] Issue #907: am: unborn-branch --continue/--skip recovery, ORIG_HEAD/GC integration, per-commit metadata parity, and t4150 verification

- **Lifecycle**: `pending` | **Acceptance**: `pending` | **Priority**: `P1` | **Kind**: `implementation` | **Depends on**: `SAA-01`, `SAA-06`
- **基线现状（`bf950be`）**：Wave W/Y (`SA-09f`, `SA-09b`, `SA-09`, `SA-09a`, `SA-09e`, `SA-09g`, `SA-09h`, `SA-09i`; `REL-SA-02` pending closeout) landed unborn-branch `libra am` root & multi-patch creation plus unborn `--abort` recovery, concurrent-branch-move refusal, rollback snapshot, and retry (`src/command/am.rs:709-1333`). Still missing on `bf950be`: (1) `skip_am` (`src/command/am.rs:680-707`) calls `reset_hard("HEAD", output)` unconditionally at line 685, which fails when `am` paused on mail #0 of an unborn branch (`expected_head == None`), and unborn first-mail `--continue` lacks end-to-end verification (`DEFER-SA-20`); (2) `crates/libra-core/src/internal/pseudo_ref.rs:211-217` still calls `sequencer::load_for_scope` which errors with `unknown sequence kind 'am'` during paused `am` sessions (`DEFER-SA-05`, `DEFER-SA-20`), and `src/command/maintenance.rs:3080-3099,5339-5381` walks `sequence_state.todo` as strict OIDs even for `kind == 'am'` where `todo` holds mail source labels (`DEFER-SA-09`, `DEFER-SA-20`); (3) `tests/command/am_test.rs:90` (`am_unborn_series_matches_git_history`) checks tree/parent chains but does not assert per-commit author, author-date, and commit-message byte parity against Git (`AC3`, `DEFER-SA-20`), nor the full `t4150` "am into an unborn branch" (`TC-1551`, `DEFER-SA-13`) sequence; (4) `DEFER-SA-24` (concurrent workspace write scope during unborn `am --abort`) and `REL-SA-02` remain open.
- **未覆盖问题范围（正文 + 全部评论 + 历史偏差）**：
  - Body AC3 / `DEFER-SA-20`: per-commit author, author-date, and commit-message parity against Git for unborn root and multi-patch `am` series.
  - Historical deferred card `DEFER-SA-20`: unborn-start `am` pause recovery via `--continue` and `--skip` (`skip_am` at `am.rs:685` currently calls `reset_hard("HEAD")` on unborn HEAD), second-patch user-commit `--abort` refusal, `ORIG_HEAD` projection for `am` (`DEFER-SA-05` / `pseudo_ref.rs`), and unborn paused `am` GC black-box safety (`DEFER-SA-09` / `maintenance.rs`).
  - Historical deferred card `DEFER-SA-24`: cross-process workspace write exclusion scope during unborn `am --abort`.
  - Body AC4 / `DEFER-SA-13` & `REL-SA-02`: full upstream `t4150` 'am into an unborn branch' (`TC-1551`) verification and `REL-SA-02` closeout.
- **目标文件与锚点**：
  - `src/command/am.rs:646-708,1230-1334,1752-1896`
  - `crates/libra-core/src/internal/sequencer/mod.rs:270-340,480-520`
  - `crates/libra-core/src/internal/pseudo_ref.rs:202-255,320-380`
  - `src/command/maintenance.rs:3080-3105,5339-5385`
  - `tests/command/am_test.rs:40-250`
  - `docs/commands/am.md`
  - `docs/commands/zh-CN/am.md`
  - `docs/development/commands/am.md`
  - `COMPATIBILITY.md:215`
- **实施步骤**：
  1. 1. Fix `skip_am` (`src/command/am.rs:680-707`): when `state.expected_head.is_none()` (paused on mail #0 of an unborn branch), replace `reset_hard("HEAD", output)` with `restore_empty_worktree(output).await?` + `cleanup_untracked_patch_targets(&current_targets)?`, advance `state.payload.current += 1`, clear `am` state if no mails remain (leaving the branch unborn), or persist state and run `apply_remaining` so mail #1 creates the root commit. Verify `continue_am` (`src/command/am.rs:646-678`), `ensure_resolution_staged` (`1752-1820`), and `recovery_state_is_pristine` (`1822-1895`) work when `HEAD` is unborn (`expected_head == None`), fixing any unborn-HEAD assumption in staged-change inspection.
  2. 2. Update `crates/libra-core/src/internal/sequencer/mod.rs` and `crates/libra-core/src/internal/pseudo_ref.rs:202-250` (`orig_head`, plus `CHERRY_PICK_HEAD`/`REVERT_HEAD` readers) so an active `kind == 'am'` row does NOT fail with `unknown sequence kind 'am'`: `CHERRY_PICK_HEAD`/`REVERT_HEAD` return `None`, and `ORIG_HEAD` returns `None` when `head_orig` is all-zero (unborn `am`) or `Some(head_orig)` when non-zero (born `am`) on both SQLite and Redb.
  3. 3. Update `src/command/maintenance.rs:3080-3099` (Redb) and `5339-5381` (SQLite) to read `kind` from `sequence_state` and skip `todo` OID parsing when `kind == "am"` (since `am` stores mail source labels, not commit OIDs), while continuing to walk non-zero `head_orig`/`current_oid` and skipping all-zero unborn sentinels safely.
  4. 4. Strengthen `tests/command/am_test.rs`: extend `am_unborn_series_matches_git_history` (line 90) to compare per-commit author name/email, author date, and commit message byte-for-byte against Git (AC3); add `t4150` "am into an unborn branch" (`TC-1551` using `format-patch --numbered-files -o subdir -1 first`, `init`, `am 1`, `rev-parse HEAD^{tree}`); add tests for unborn first-mail pause `--skip` (both single-mail returning to unborn and multi-mail promoting mail #1 to root), unborn first-mail pause `--continue` creating the root commit, second-mail pause user-commit `--abort` refusal, `rev-parse ORIG_HEAD` on born vs unborn paused `am`, and `libra gc` during paused unborn `am`.
  5. 5. Document the cross-process workspace write scope (`DEFER-SA-24`) and newly supported unborn `--continue`/`--skip` + `ORIG_HEAD` semantics in `docs/commands/am.md`, `docs/commands/zh-CN/am.md`, `docs/development/commands/am.md`, and `COMPATIBILITY.md`, and sync `../libra-backend` via `python3 ../libra-backend/scripts/sync-libra-command-docs.py --libra-root . --write --only am`.
- **验收标准（SQLite + pure-Redb 双后端）**：
  - [ ] AC1: On an unborn branch, single-patch and multi-patch `libra am` series match Git per-commit on tree OID, parent chain, author name/email, author date, and commit message body (`AC3` of #907, `DEFER-SA-20`), and the full `t/t4150-am.sh` "am into an unborn branch" (`TC-1551`, `DEFER-SA-13`) sequence passes.
  - [ ] AC2: When `am` started on an unborn branch pauses on mail #0 (`expected_head == None`), `libra am --skip` restores the empty index/worktree via `restore_empty_worktree` + `cleanup_untracked_patch_targets` (instead of failing in `reset_hard("HEAD")`), advances to mail #1 so mail #1 creates the root commit (or clears the session returning cleanly to unborn if no mails remain), and `libra am --continue` after staging a resolution creates the root commit and applies remaining mails (`DEFER-SA-20`).
  - [ ] AC3: When `am` started on an unborn branch pauses on mail #1 (after mail #0 created the root commit) and the user makes an additional manual commit, `libra am --abort` refuses with `LBR-REPO-003` preserving the user's commit; otherwise `--continue` and `--skip` work normally (`DEFER-SA-20`).
  - [ ] AC4: `crates/libra-core/src/internal/pseudo_ref.rs::orig_head` handles `kind == 'am'` rows in `sequence_state` cleanly (no `unknown sequence kind 'am'`), returning `None` when `head_orig` is all-zero (unborn `am`) and `Some(head_orig)` when non-zero (born `am`) (`DEFER-SA-05`, `DEFER-SA-20`).
  - [ ] AC5: `libra gc` (`src/command/maintenance.rs`) succeeds while an `am` session (born or unborn) is paused with pending mails (skipping non-OID `todo` labels for `kind == 'am'` and skipping all-zero OIDs for unborn `am`, `DEFER-SA-09`, `DEFER-SA-20`) on both SQLite and pure-Redb.
  - [ ] AC6: Cross-process workspace lock scope during unborn `am --abort` (`DEFER-SA-24`) is explicitly documented in `docs/development/commands/am.md` and `COMPATIBILITY.md`, `REL-SA-02` closeout items are verified, and `docs/commands/am.md`, `zh-CN`, `COMPATIBILITY.md`, and `../libra-backend` (`am.en.md`) are updated in sync.
- **验证命令**：
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --test command_test -E 'test(/^command::am_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --test command_test -E 'test(/^command::am_test::/)'`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-sqlite --lib -E 'test(/^internal::pseudo_ref::/)' --test compat_mail_am_basic`
  - `cargo nextest run --no-tests=fail --no-default-features --features storage-redb,storage-queue --lib -E 'test(/^internal::pseudo_ref::/)' --test compat_mail_am_basic`
  - `cargo +nightly fmt --all --check && cargo clippy --all-targets --all-features -- -D warnings`
