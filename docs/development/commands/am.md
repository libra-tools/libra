# am 命令开发设计

## 命令实现目标

`libra am <patch...>` 提供 plan-20260708 P2-01 的最小邮件补丁流：解析普通 `format-patch` 邮件、把文本 diff 应用并逐封建 commit，以及可恢复的 `--continue` / `--skip` / `--abort` sequencer。重点是 fail-closed 路径安全和中断/abort 回滚，不扩张到完整 Git mail flags。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：多个独立 patch mail 文件、基本/折叠 headers、`[PATCH ...]` subject cleanup、in-body `From:`、RFC 2822 author date、UTF-8/US-ASCII RFC 2047 B/Q、single-part 7bit/8bit/binary/quoted-printable/base64、文本 new/modify/delete diff、author/message/date 保留、`--continue`/`--skip`/`--abort`、JSON/machine。
- 明确延后：stdin/多消息 mbox、MIME multipart、binary、rename-only/mode-only、3-way marker、applypatch hooks、全部 mail flags；P2-02 已公开共用 parser 的独立 `mailinfo`。
- 边界：总输入 64 MiB、最多 10,000 mail；需要 local branch + existing HEAD；新 series 拒绝 staged/tracked dirty state，并直接以 index + filesystem 拒绝所有 existing non-index target（含 ignored），不依赖 status 的 untracked projection。

## 设计方案

- 入口：`src/cli.rs::Commands::Am` → `command::am::execute_safe`。
- parser：`command::mailinfo::parse_mail` 做 CRLF normalize、header unfolding/transfer decode、identity/date/subject/message split 与 diff extraction；public `mailinfo` 和 `am` 共用这一个 seam。`am` 在 repo context 继续执行 `patch_targets` guard，解析出的 `MailPatch` 连同 targets 进入持久状态。状态 load 会重新解析 patch targets 并与保存值比对，外部篡改不能把 cleanup 路径改到工作树之外。
- patch engine：复用 `command::apply::{patch_targets,prepare_patch}`。所有 file section 在 memory 中 test-apply 后才写；path guard 拒绝 absolute/empty/`.`/`..`/NUL/`.libra`/symlink component，避免非规范拼写绕过 untracked collision；写入使用 `write_atomic` 并恢复已有 permissions。公开 `apply` 仍保持 check-only。
- staging：worktree 写入后以 exact targets 调用 `add::run_add(force=true)`，继续保留 layer exclusion、LFS lock policy、case collision 与 index save 约束。
- commit：从 index 走 `tree_plumbing::write_tree_from_index`，author/date 来自 mail，committer 来自当前 config/env；commit object 先落 object store，再由 `with_reflog` transaction 同时更新 branch、reflog 和下一 `sequence_state`（最后一封则 clear）。因此不存在“branch 已移动但 state 仍指旧邮件”的 crash window；失败只可能留下 unreachable object。
- state：`am` 通过 crate-private kind 共用统一 `sequence_state` row，不向 public `SequenceKind` enum 增加会破坏 exhaustive match 的 variant；`head_orig` 是 abort anchor，`current_oid` 存当前步骤预期 HEAD，payload 存 bounded mails/current ordinal。continue/skip 必须同时匹配 branch name 和 expected HEAD；若 state 已推进但 index/tracked worktree 仍 pristine（initial save 后或 commits 间中断），continue 重试 current mail；abort 只要求原 branch，允许从 same-branch tip drift 恢复。
- rollback：skip reset 当前 HEAD；abort reset `head_orig`。
- unborn 起点 abort：无论首封即暂停（`expected_head=None`、当前 `HEAD` 缺失）还是后续邮件暂停（`expected_head=Some(root)`），`head_orig=None` 且当前 `HEAD` 存在但不等于 `expected_head` 时，都在任何写入前以 `LBR-REPO-003` 拒绝，提示改为“分支在 am 暂停时尚未出生，没有更早的 tip；先把新提交保存到另一分支”，保留分支、符号 HEAD、索引、工作树与序列状态（Git 会告警并清除状态、不回退；Libra 有意不同）。未触发保护时先 reset 到空树（经一次性空根提交走共享 restore 路径），随后在 SQLite 下于同一写事务内比较 `expected_head` 与当前分支引用、按需删除首封创建的分支引用并清除 `am` 状态（`LIBRA_TEST_AM_FAIL_IN_ABORT_TXN` 注入验证回滚，`LIBRA_TEST_AM_ABORT_MOVE_BRANCH_TO` 注入验证并发移动拒绝）；符号 HEAD 保留、分支保持或回到 unborn，untracked 文件不动。两者在 reset 后清理“当前 mail target 且 restored index 不跟踪”的文件，并向上删除空目录，覆盖 write 后/stage 前中断的新文件残留；新 series 已预拒绝所有 target untracked collision，因此不会删用户原有 untracked data。存在暂停的 unborn 起点 `am` 会话时禁止直接降级，须先 `libra am --abort` 清除 `sequence_state` 行。
- continue guard：拒绝 unresolved stage、当前 target unstaged、无关 tracked worktree change、空 staged resolution，以及 staged path 超出当前 mail targets；仅完全 pristine 的 clean-window recovery 会自动重试 current mail。
- sequencer mutex：crate-private `ensure_none_for_am` 与统一 table 使 am/merge/rebase/revert/cherry-pick 互斥；status 显示 am recovery hint。
- status detection：读取统一/legacy sequencer 失败或遇到未知 kind 时以 `LBR-REPO-003` fail-closed，不把损坏状态静默吞成“无进行中操作”。

## 测试

- `compat_mail_am_basic`：16 个黑盒场景覆盖 generated `format-patch` replay、message/author/date、series、单封 add+delete、SHA-256、conflict→continue、skip、abort、dirty/untracked/ignored/staged guards、非规范 path alias 防护、same-branch HEAD drift、initial-state/commits 间 pristine resume、injected write→stage interruption cleanup、executable preservation、JSON/help。
- `command_test::command::apply_test`：16 个 shared parser regression，包括非规范 alias 与 symlink-component escape rejection。
- `command::mailinfo::tests`：plain mail 的 mailinfo/am 双视图、quoted-printable/RFC 2047（含 folded adjacent words）、subject cleanup。
- `compat_mailinfo_basic`：Unix 8 个（非 Unix 7 个）repo-independent 黑盒场景固定共享 parser、body/patch outputs、JSON/quiet 与 output safety。
- `internal::sequencer::tests`：crate-private `am` unified row round-trip、双向跨操作 mutex，以及 public `SequenceKind` source-compat guard。

## 还未实现的功能

| 类别 | 未完成项 | 处理 |
|---|---|---|
| interop | Git format-patch→Libra am 与 Libra format-patch→Git am 的完整矩阵 | P2-03；P2-01 只固定 Libra 默认 single-part 输出。 |
| conflict | `--3way`、自动 conflict marker、rerere | 延后；当前 exact apply stop + manual stage。 |
| formats | multipart/attachment、多消息 mbox、binary/rename/mode-only | 延后；明确错误，不 silent fallback。 |
| hooks/options | applypatch hooks 与 Git am 完整 flag/config surface | 延后；用户文档明确不会运行。 |

## 维护要求

- 修改 mail parser 时必须同步 public `mailinfo` 与 `am` 的测试，不能产生两套 cleanup 语义。
- branch/ref/sequencer advance 必须继续保持单 DB transaction；任何拆分都按 P1 correctness regression 处理。
- rollback 新增 path class 时必须加入 interruption-before-stage 测试，证明 abort 不留文件且不删 pre-existing untracked data。

## 显式换行比较（#1062）

干净度预检遵循显式 `text`/`eol` 规则，因此等价的 CRLF 表示不会阻止应用邮件补丁。真实未暂存修改和已有序列或冲突状态仍保留原有保护。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

调用现有共享状态入口并消费 `worktree_conversion` 的显式策略；保留原始快照/物化 API，未将其它命令的 raw blob 读取批量改成 clean。属性版本变化及读取失败不得复用旧的 clean 结论。回归位于既有 `command_test` 对应模块的 `i1062_` 用例（am 为 `worktree_isolation_test`）。

- 2026-11-30（FIX-FP-AM / #529 承接 #547 AM-04 最小切片）：`AmPayload` 新增 `#[serde(default)] head_kind: AmHeadKind`（`branch` / `detached`，缺省为 `branch` 以兼容旧 payload）；`start_am`/`continue_am`/`skip_am`/`abort_am`/`commit_current` 现支持 detached HEAD，推进/回退仅作用于当前 worktree 的 `HEAD`（SQLite `Head::update_result_with_conn`、Redb `RefKey::LocalHead { worktree_id }`），不新建或改写无关 branch refs 或其它 worktree HEAD；保留外部 HEAD 漂移、abort 后续提交保护及 branch/detached 身份混用拒绝。回归：`compat_mail_am_basic::fix_fp_am_detached_*`（6 项）与 `command::am::tests::am_state_unborn_encoding_wiring`。
- 2026-12-04（#547 Phase-1 核心 8 卡：`AM-01`/`AM-03`/`AM-04`/`AM-05`/`AM-06`/`AM-07`/`AM-09`/`AM-10`）：
  - `AM-01`：引入 `--no-3way` 与 `-3`/`--3way` 最后值覆盖，未显式传参时通过 `read_cascaded_config_value_strict(LocalIdentityTarget::CurrentRepo, "am.threeWay")` + `parse_git_config_bool` 严格遵循 local→global→system、大小写不敏感、未来 schema global 跳过、local/global 错误传播、不可读 system 跳过及非法/空值写前拒绝，解析结果持久化在 `AmPayload::three_way`。
  - `AM-03`：移除 `AmArgs::patches` 的必填约束，启动无 `PATCH` 时默认走有界标准输入读取（64 MiB 上限）；`--continue`/`--skip`/`--abort` 优先分派且永不读 stdin；文件输入改为 `apply::read_regular_file_bounded`（`O_NONBLOCK` + `fstat` 拒绝目录/FIFO/设备并预检剩余字节额度）。
  - `AM-04`：完善 detached HEAD 完整生命周期，`-3` 三方冲突同时暂存干净目标并通过 `apply::stage_conflict_sides` 写入未合并 index stages `1`/`2`/`3`（base/ours/theirs），保留旧 branch payload 向后兼容与 linked worktree 隔离。`stage_mode_overrides` 与 `apply::stage_apply_modes` 均改经 `index_ext::update_preserving_flags` 保留 v3 扩展标志。
  - `AM-05`：新增 `-p<n>` / `-p <n>`（默认 `1`，`AmPayload::strip` 持久化），统一贯穿初始目标发现、`from_sequence` 目标重算、`prepare_patch_for_am` 与 `resolve_three_way_bases` 的 `patch_index_old_ids` 四处消费点；`parse_diff_git_sides` 同时支持 `--no-prefix`。
  - `AM-06`：新增 `-C<n>`（非负 `usize`，`AmPayload::context` 持久化），在 `apply::apply_text_patch` 中实现有界对称上下文裁剪，`-C0` 仅允许目标行/BOF/EOF 有界匹配，继续拒绝不匹配删除行、越界插入与纯上下文空变更 hunk。
  - `AM-07`：新增 `--directory=<dir>`（`AmPayload::directory` 持久化），复用 `apply::normalize_optional_directory` 与 `patch_targets_with_directory` 统一 `-p` 后目录投影、安全检查、`from_sequence` 规范性重检、3-way lookup 与 abort/skip 定向清理。
  - `AM-09`：新增 `-s`/`--signoff`/`--no-signoff`（最后值优先，`AmPayload::signoff` 持久化），复用 committer 身份与 `commit::append_trailers` / `ends_with_trailer_block` 尾部去重，在 `applypatch-msg` 前呈现并在 `--continue` 上支持仅作用于当前邮件的一次性覆盖。
  - `AM-10`：新增 `--whitespace=fix`（`AmPayload::whitespace` 持久化，其余值 fail-closed），通过共享 `apply::preprocess_patch_pipeline` 严格按 ADR-AP-03 顺序执行（quoted-prefix → SVN 空删除元数据投影 → hunk 校验/可选 recount → 新增行 whitespace fix → strip/directory/安全校验 → prepare/write，含 EOF 新增空行清理）。
  - 2026-12-05（Wave Y 收口 `AM-02`/`AM-08`/`AM-11`）：
    - `AM-02`：新增 `--retry`（与 `patches`/`--continue`/`--skip`/`--abort` 互斥，允许一次性 `-3`/`--3way`/`--no-3way` 覆盖当前邮件而不改写持久化 `three_way`），接入 `src/cli.rs::sequencer_control_for`（`SequencerControl::AmContinue`）；复用并加固 `recovery_state_is_pristine`（含显式 1..=3 stage 检查与全部目标路径可读/未跟踪碰撞检查）作为 R1–R4 安全前置门，所有拒绝早于任何写入与 hook 调用，绝不执行 `reset --hard` 或删除未跟踪文件。回归 `compat_mail_am_basic::am02_*`（33 项）。
    - `AM-08`：新增 `--no-quiet`，并在 `src/cli.rs::resolve_am_quiet_from_argv` 中基于 `clap::ArgMatches::value_source`/`indices_of` 按真实跨层级 argv 顺序合成根级 `-q`/`--quiet` 与子命令 `--no-quiet`/`-q`，同时保持 `--machine` 强制 quiet/NDJSON 不可被覆盖。回归 `cli::tests::am08_resolve_quiet_cross_layer_and_machine` 与 `compat_mail_am_basic::am08_*`（10 项）。
    - `AM-11`：新增 `--quoted-cr=strip` 与 `mailinfo.quotedCr=strip` 严格级联配置解析（复用 `mailinfo::resolve_quoted_cr`），在 `read_mail_patches` 与 claim state 之前校验并拒绝其他显式值（含 `warn`/`nowarn`）；未设置时保留解码后的 CRLF 且不告警（见 `DEFER-AM-01`）。回归 `compat_mail_am_basic::am11_*`（5 项）。

am applies mail series to an unborn branch.

- 2026-12-06（Wave AC `SAA-02`）：共享解析层接入 `encoding_rs` 通用 ICONV/WHATWG 字符集解码（含原始 8-bit 正文、RFC 2047 头部、精确 Latin-1 `U+0000..=U+00FF` 与未知字符集 fail-closed 拒绝），并在 NUL 诊断时保留会话状态以便 `am --abort`/`--skip` 干净清理（`t4254#3/#4`）。

## Wave AD（2026-12-06，`SAA-01` / `SAA-10`）

- `SAA-01`（`#547`）：补齐 `--quoted-cr={nowarn,warn,strip}`、共享 `apply` 全量 `WhitespaceMode`（`nowarn`/`warn`/`fix`/`strip`/`error`/`error-all`）以及 `--empty={stop,drop,keep}` / `--allow-empty`。
- `SAA-10`（`#907`）：补齐 unborn 分支暂停后的 `--continue` / `--skip` 恢复路径，并接入 `ORIG_HEAD` 与 GC 集成（`t4150`）。

## Wave AG（2026-12-08，`DFP-01` / `DFP-03` / `GAW-05`）

- `DFP-01`（`#529`）：空输入退出 128、`--empty` 校验、`am -3` 接入原生 `.libra/rr-cache` `rerere`、脏索引中止对齐（`TC-0109`）、本地提交后 `am --abort` 退出 0 保留提交（`TC-0108`）、双向索引清理保留 stat info/阻塞目录/无关脏文件（`t4151#17..20`）与残余 `.libra/rebase-apply` 清理（`TC-0106`）。
- `DFP-03` / `GAW-05`：成文 `.libra/` 原生状态目录政策并完成 `t4151#12/#17/#18/#19/#20` 全链路双后端验证。

- 2026-12-08 Wave AH（`CSR2-02`/`GIC-02`）：闭环未出生 `am -3` 冲突 `--abort`（`t4151#14..#16`）及 `advice.amWorkDir`/`advice.mergeConflict`。
