# `libra cherry-pick` 开发设计

## Change genealogy (CH-04)

Successful picks record a typed `cherry_pick` predecessor through the
ChangeRevisionBuilder. The sidecar projection remains the source of Change ID
identity, so imported or rewritten commit OIDs do not become AI causal keys.
AI operation links contain only redacted stable IDs and may be queried by
intent or Change ID.

## 命令实现目标

`libra cherry-pick` 的目标是把一个或多个已有提交引入当前分支。当前实现支持按顺序重放多个提交、`-n, --no-commit`（暂存而不自动提交，已支持多提交）、`-x`、`-s/--signoff`、`-e/--edit`、`-m/--mainline <n>`、`--ff`、`-S/--gpg-sign`、空提交策略、`--cleanup=<mode>`，以及可重复且 last-wins 的 `-X/--strategy-option ours|theirs` 与 `--rerere-autoupdate`/`--no-rerere-autoupdate`。`-X` 复用 merge 的 hunk resolver，只偏向真正冲突 region，保留同文件 clean hunk；add/add 与 modify/delete 选择整侧。有效值经 `CherryPickOpts` 随统一 `sequence_state` 持久化。自动提交保留源 author metadata，committer 取当前身份；消息先去签名。未解决冲突写 index stage 1/2/3 与工作树标记（#477 HF-04：`<<<<<<< HEAD` / `>>>>>>> <abbrev7> (<subject>)`，diff3 祖先为 `parent of <abbrev7> (<subject>)`，经 `GitConflictLabels::for_cherry_pick`），并支持 `--continue`/`--skip`/`--abort`/`--quit` 及跨操作对称 mutex。rerere 以规范化 hunk sides 命中，并仅把干净的 preimage/current/postimage 三方回放写入工作树；rerere disabled 时两个 rerere flag 均为 no-op。自定义 `--strategy` 仍显式拒绝。

## 对比 Git 与兼容性

- 兼容级别：`partial`。提交 replay、消息/空提交控制、`-X ours/theirs` 与 sequencer 已支持；`-X` 可重复且最后一个值生效，modify/modify 只偏向冲突 hunk，add/add 与 modify/delete 选择整侧。自定义 `--strategy <name>` 仍未实现。
- MG-08：真正的三侧内容分歧先经 merge 共享的 `read_merge_default_driver`、`builtin_merge_driver_for_path` 与 `merge_bytes_with_driver`；内建 text/binary/union，未知属性名或 default 值回退 text。union 可直接产生 stage 0 并继续提交；binary 无 favor 时保留该冲突实际存在的 base/ours/theirs stages（add/add 无 stage 1，modify/delete 缺失一侧）、工作树写完整存活侧原文且无 marker。只有确实需要 driver 选择的发散路径才读取 config，普通 fast-forward/no-op pick 的失败面不变。
- MG-10：在 content-driver preflight 读取共享 `merge.conflictStyle`，接受 `merge|diff3|zdiff3`；有效 style 同时传给第一次 built-in content decision 和最后的 Git 形式标签 renderer（HF-04）。未知/不可读值暂用默认 merge 判断是否真的冲突：干净 content merge 维持既有成功语义，真实冲突则在索引/工作树变更前 fail-closed。默认 merge 精化、diff3、zdiff3 与 CRLF marker 规则均继承 `merge_bytes_with_refined_driver`；delete/modify 的整文件 fallback 保留既有 lossy 内容口径，仅共享 marker framing 与行尾。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/cherry_pick.rs`。参数/子命令类型包括：`CherryPickArgs`；输出、错误或状态类型包括：`CherryPickOutput`、`CherryPickEntry`；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/cherry_pick.rs"]
    B --> C["参数模型<br/>CherryPickArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>IndexEntry / Index / .libra/index / Blob"]
    D --> F["输出与错误<br/>CherryPickOutput / CherryPickEntry"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`IndexEntry`（索引条目，承载路径、mode、object id 和 stat 元数据）；`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`Tree`（由索引或对象遍历生成的目录树对象）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ReflogContext` / `with_reflog`（SQLite reflog 写入和动作记录）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`ObjectType`（blob/tree/commit/tag 类型分派）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-04 `c0268ec9`（`feat(cherry-pick): add -x/-s/-e and allow-empty flags, lift multi-commit no-commit restriction (v0.17.1309)`）：引入 `-x`/`-s`/`-e`、空提交策略与多提交 no-commit 放宽。
- 2026-06-04 `9b95d8f4`（`feat(cherry-pick): add cherry_pick_state SQLite sequencer table and CherryPickState facade (v0.17.1310)`）：新增 `cherry_pick_state` 迁移表与 `CherryPickState` 原生 SQL facade（无 sea-orm entity）。
- 2026-06-04 `bd5f8c4d`（`feat(cherry-pick): persist conflict sequencer in SQLite for continue/skip/abort/quit (v0.17.1311)`）：落地 sequencer 运行时（continue/skip/abort/quit、三方冲突持久化、merge/rebase 互斥）。
- 2026-06-04 `f3d4a180`（`feat(cherry-pick): support -m mainline for merge commits, --ff fast-forward, reject unsupported strategies (v0.17.1312)`）：新增 `-m mainline`/`--ff` 并显式拒绝不支持的策略。
- 2026-06-04 `b9c7d575`（`fix(cherry-pick): keep sequencer state accurate when a resumed pick hard-errors mid-sequence (v0.17.1316)`）：修正 resume 期间非冲突硬错误后的 sequencer 状态准确性。
- 2026-06-18 恢复（reconcile 丢失补回）：一次纠缠的 reconcile 在保留提交消息的同时丢弃了上述提交的内容（model/facade、sequencer 运行时与 `-m`/`--ff`/`-s`/`-e`/`--allow-empty` 等参数）。本次针对当前已发散的代码重新恢复：迁移表本就存在，`CherryPickState` facade 为 `cherry_pick.rs` 内的原生 SQL（无 sea-orm entity）；`-s`/`-e` 改用本地内联 helper（`util::create_signatures` + `core.editor`/`$VISUAL`/`$EDITOR`），`-S` 复用 `commit::vault_sign_commit`（新增 `force` 形参）。
- 历史结论：上述 `-s`/`-e`、`-m mainline`、`--ff`、`-S`、空提交策略、多提交 no-commit 放宽与 SQLite sequencer（continue/skip/abort/quit）在当前 HEAD 全部可用。文档以现行代码、测试和兼容矩阵为准。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/cherry-pick.md`。
- Synopsis：`libra cherry-pick ... [-X <ours|theirs>] [--rerere-autoupdate | --no-rerere-autoupdate] [--cleanup=<mode>] <commit>...` 或 `libra cherry-pick (--continue|--skip|--abort|--quit)`。
- 公开参数在既有 surface 上新增 `-X/--strategy-option <ours|theirs>` 与 `--rerere-autoupdate`/`--no-rerere-autoupdate`（均可重复，last-wins）；后者省略时继承 `rerere.autoUpdate`，且作为 `CherryPickOpts` 写入 sequencer state 供 `--continue` 使用；其余包括消息/空提交控制、sequencer 控制、JSON 与 quiet。
- unmerged-index start guard（#477 HF-03，ADR-HF-04）：新的 cherry-pick（含 `-n`、多提交、`--ff`）在 `run_cherry_pick` 解析目标之前经 `unmerged_index_paths()`（复用 `command::unmerged::collect`）检查索引；存在未合并条目即以 `CherryPickError::UnmergedIndex`（`LBR-CONFLICT-001`，128）拒绝，hint 列出最多 10 条路径，零写入；该检查只拦截新开始的 pick，sequencer 控制动词在检查之前分派，而这次拒绝不产生序列，控制动词对它无从作用。`-n` 冲突改为 `NoCommitConflict`，提示解决后 `libra add`/`libra rm` 并 `libra commit`，或 `libra reset --hard`，不再提及 multi-commit 或 `--continue`。未跟踪文件覆盖检查 `ensure_no_untracked_overwrite` 前移到三处保存索引之前（提交、`-n`、冲突路径），会覆盖时以 `UntrackedOverwrite`（`LBR-CONFLICT-001`，128）零写入拒绝，提示移走文件后重试（git `unpack-trees.c:177-179`）。`--ff` 在 `reset --hard` 之前对快进目标树做同一预检；多提交 pick 在后续提交撞上时按冲突停止的方式保存序列状态（冲突标志为 false），续作撞上时保留已保存的位置；`--continue` 遇到非冲突停止（`stopped_on_conflict` 为 false 且状态行带该键）时重新尝试 `current_oid`，不再把未改动的索引定稿为该提交（修复前会生成丢失改动的空提交）；Git 在同一位置停住但随后的 `--continue` 会丢弃该提交，Libra 重新尝试为有意差异。`--no-commit` 多提交运行在后续提交撞上时（`UntrackedStop::NoCommitPartial`）不写序列，已暂存的前序 pick 保留，提示用 `-n` 重新 pick 剩余提交或 `libra reset --hard`。落地的 pick 经 `SequenceAdvance` 在移动 HEAD 与写 reflog 的同一事务里把序列行推进到下一提交（或清除），中断后 `--continue` 不会重放已落地的提交。故障注入：`LIBRA_TEST=1` 且设置 `LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_HEAD` 时，在 HEAD 事务提交后返回错误。序列器中断一致性（#477 HF-31，M-CRASH X1–X8）：逐提交模式的多提交 pick 在第一个 pick 写入任何内容之前以 `claim_sequence_start` 声明序列行（指向第一个提交，冲突标志为 false），并发开始的输家在写入前以 `CherryPickError::InProgress`（`LBR-CONFLICT-002`）拒绝；此后每个落地的提交在移动 HEAD 的 reflog 事务里经 `SequenceAdvance` 推进或清除该行，被 `--empty=drop` 丢弃的提交经 `apply_without_head_move` 同样推进或清除；HEAD 尚未移动时失败则释放该声明，拒绝不留序列。`--ff` 持久化在 `CherryPickOpts.ff`，续作沿用；快进经 `reset --hard` 移动 HEAD，不在行事务内，因此先写入带 `ff_landing` 标记的行再重置、之后推进，`--continue` 只在 `ff_landing` 指向被停提交且 HEAD 等于它时跳过，手动移动 HEAD 等其余情况一律重新尝试。`--skip`、`--abort` 在重置索引、工作树（`--abort` 还有 HEAD）之前把 `control_phase`（`skip`/`abort`）写入 `sequence_state.payload`；中断后重跑同一动词即可收尾，`--continue`（以及 `abort` 标记下的 `--skip`）以 `CherryPickError::ControlPending`（`LBR-REPO-003`）拒绝并提示重跑该动词或 `--quit`；任何位置写入都会清除 `control_phase` 与 `ff_landing`，旧版本写入的行不含这些键、行为不变，payload 损坏时 `--abort`、`--quit` 仍可用。故障注入（均以 `LIBRA_TEST` 门控）：`LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_HEAD`（提交事务与 `--ff` 重置之后）、`LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_CONTROL_RESET`（控制动词重置之后）、`LIBRA_TEST_CHERRY_PICK_RACE_BEFORE_CLAIM`（模拟并发开始先声明）、`LIBRA_TEST_CHERRY_PICK_FAIL_AFTER_DROP`（被丢弃的提交推进序列行之后）、`LIBRA_TEST_CHERRY_PICK_FAIL_RELEASE_CLAIM`（释放声明失败，报 `LBR-IO-002`，不吞掉错误）。释放声明经 `sequencer::clear_if_payload_contains` 以本次运行写入 payload 的 `claim_token` 为条件删除，不会误删并发 `--quit` 之后其他开始声明的行（`LIBRA_TEST_CHERRY_PICK_RECLAIM_BEFORE_RELEASE` 模拟该竞态）。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 永久非目标 | submodule / gitlink 内容合并（`_compatibility.md` D24、ADR-MG-01） | pick 的三路输入（父树 / 索引 / 被 pick 的树）经 merge/rebase/cherry-pick 共用的 `command::merge::ensure_gitlinks_not_arbitrated` 校验：任一侧与 base 不同即在任何索引/工作树写入前以 `CherryPickError::GitlinkUnsupported` → `LBR-UNSUPPORTED-001` 拒绝（消息含路径）；三侧一致时 pick 不触碰该路径，索引条目原样保留。`diff_trees` 改用 gitlink 感知的拍平（不再走 `get_plain_items` 的 stderr 警告 + 静默丢弃）。证据：`command::merge_test::merge_gitlink_cherry_pick_consumer_refuses_divergent_pointer`。 |
| 兼容差异项 | 自定义合并策略 | 原始对照：--strategy <s>；相关参数/替代：单一内置三方合并；当前说明：显式拒绝（LBR-UNSUPPORTED-001 / 128）。后续实现时需要补对应回归测试并同步兼容矩阵。 |
| ✅ 已实现 | 策略选项 | `-X/--strategy-option ours|theirs` 可重复且 last-wins；共享 `merge::merge_bytes_with_favor` 仅选择冲突 hunk，clean hunk 保留；整路径冲突选择对应侧；`CherryPickOpts` round-trip；`compat_noninteractive_history_controls::cherry_pick_strategy_option_is_hunk_level_and_last_wins` 固定 tree 与 parent。 |
| ✅ 已实现 | 空提交模式 | 原始对照：`--empty=<how>`；当前说明：`--empty=stop`（默认，halt）/`drop`（跳过冗余提交，HEAD 不前进，打印 `dropping <sha> <subject> -- patch contents already upstream`）/`keep`（保留空提交，等价 `--keep-redundant-commits`）已支持。`effective_empty_mode`：`--empty` 优先，否则 `--keep-redundant-commits`→keep，缺省→stop。在任何 sequencer 分发之前校验（非法 mode → `invalid value for '--empty'`，`LBR-CLI-002`/退出 129，与 `--cleanup` 同样早校验），随 `CherryPickOpts.empty` round-trip 到 `--continue`/`--skip`。`PickOutcome{Committed,Staged,Dropped}` + `PickAccumulator{picked,dropped}` 驱动主循环与 `resume_picks`；`drop` 的 subject 经 `parse_commit_msg` 去签名取首行。带集成测试 `test_cherry_pick_empty_modes`。 |
| ✅ 已实现 | 消息清理 `--cleanup=<mode>` | 已公开：`strip`/`whitespace`/`verbatim`/`scissors`/`default`，复用 commit 的 `parse_cleanup_mode` + `cleanup_commit_message`（已改为 `pub(crate)`）。`build_cherry_pick_message` 先清理被 pick 的正文（`-e` 时再清理编辑后的缓冲），再追加 `-x`/`Signed-off-by` trailer，从而不会塌陷 trailer 分隔空行；仅在显式给出时生效（默认仍为 trim，行为不变）。无 editor 时 `default`/`scissors` 回退为 `whitespace`（同 commit / git 的“若消息将被编辑”语义）。mode 在 sequencer 控制分发之前即校验，非法值报 `InvalidCleanup` → `LBR-CLI-002`/退出 129（`--continue --cleanup=bogus` 亦快速失败）。通过 `CherryPickOpts.cleanup`（原始字符串）round-trip 到 `--continue`/`--skip`。带集成测试 `cherry_pick_cleanup_strip_then_verbatim`、`cherry_pick_cleanup_survives_conflict_resume`、`cherry_pick_invalid_cleanup_mode_rejected` 与单元 round-trip 守卫。 |
| ✅ 已实现 | rerere 自动更新 | `--rerere-autoupdate` 暂存回放解法，`--no-rerere-autoupdate` 保持未暂存；last-wins，省略时继承 `rerere.autoUpdate`，选择随 `CherryPickOpts` 到 `--continue`。rerere 禁用时 no-op。证据：`cherry_pick_rerere_autoupdate_flags_override_configured_staging`。 |
| ✅ 已实现 | 行级冲突 hunk + merge driver | 原始对照：Git 行级三方合并；modify/modify 先经共享 `merge_bytes_with_refined_driver`（path attribute/default 分派），text 冲突再由 `merge::render_line_level_conflict` 重写为 `HEAD`/被 pick 提交缩写；binary driver 写完整存活侧原文（ours 存在时优先）且无 marker；union clean。被 pick 与当前同时新增同一路径时，binary/union 同样以空 base 进入共享 driver；隐式 text 保留既有 add/add 冲突行为。删除/修改仍保持 path conflict。`merge.conflictStyle=merge|diff3|zdiff3` 对 text 同样生效，未知值在真实冲突的索引/工作树写入前拒绝，统一 CRLF 输入生成 CRLF marker。证据：`cherry_pick_conflict_is_line_level`、`cherry_pick_conflict_honors_diff3_style`、`cherry_pick_conflict_honors_zdiff3_style`、`cherry_pick_driver_union_resolves_overlapping_change`、`cherry_pick_driver_default_union_resolves_add_add`、`cherry_pick_driver_binary_preserves_surviving_modify_delete_side`。 |
| ✅ 已实现 | P0-08 author/message 保真 | `create_cherry_pick_commit` 使用 `original_commit.author.clone()` 作为新提交 author，committer 走 `commit::create_committer_signature`（含 `GIT_COMMITTER_DATE`）；`build_cherry_pick_message` 对源消息调用 `parse_commit_msg` 后再 cleanup/trailer。带 compat 测试 `compat_sequencer_message_author::cherry_pick_preserves_original_author_and_uses_current_committer`。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- continue consumes the external conclusion marker（#477 HF-02，ADR-HF-03 第 3 条）：`--continue` 读到 `stop_concluded` 时不再把当前索引定稿为被停提交，而是直接重放剩余 todo；索引已有暂存改动时以 `LBR-CONFLICT-001` 拒绝且零写入（M-CONT C4）。
- external conclusion of a stopped sequence item by commit（#477 HF-29，ADR-HF-03 第 2、4、5 条）：非 `--dry-run` 的 `commit` 在 HEAD 更新成功后复用同一 helper；单提交（或停在最后一项）被清除，多提交序列写入 `stop_concluded`。
- external conclusion of a stopped sequence item by reset（#477 HF-01，ADR-HF-03 第 1、4、5 条）：无 pathspec 的整树 `reset` 成功且结果索引不再有未合并冲突阶段时调用 `command::cherry_pick::conclude_stopped_cherry_pick`（内部走通用的 `sequencer::conclude_stopped_sequence`）与 `command::revert::conclude_stopped_revert`：待办为空（单提交或停在最后一项）时清除状态，否则保留剩余待办并标记被停项已被外部结束——两边都用 `#[serde(default)]` 的附加字段 `stop_concluded` 表达（cherry-pick 写在 `sequence_state.payload` 的选项 JSON 里，revert 写在 `revert-state.json` 里），`current_oid` 与行结构保持有效，旧版本仍能读该行（ER-HF-02 降级可读性）；任何位置写入都会清除该标记。标记与空待办同时出现属损坏行，`--continue`/`--skip` 以 `CherryPickError::CorruptState`（`LBR-REPO-002`）fail-closed 且不改状态，`--abort`/`--quit` 仍可清理。rebase、am、bisect 状态不动；带 pathspec 的 reset 不触发。收尾失败不回滚 reset，只追加 warning（exit 0）指明残留状态与收尾命令。HF-01 窗口内 `--continue` 对被标记的状态拒绝（cherry-pick `CherryPickError::StopConcluded`、revert `RevertError::StopConcluded`，均为 `LBR-REPO-003`），由 HF-02 改为直接处理剩余待办。收尾按 ADR-HF-03 第 5 条有序执行：cherry-pick 一步失败即停止，不再触碰 revert 状态（`LIBRA_TEST_RESET_FAIL_CONCLUDE_CHERRY_PICK` 注入该失败）。收尾对状态行/侧车做围栏写入（Codex R5）：cherry-pick 侧以读到的快照全列作为 `DELETE`/`UPDATE` 的 `WHERE` 条件，revert 侧比对侧车原始字节，任一不匹配即判 `ExternalConclusion::Superseded`，放弃收尾并原样保留新属主的状态——并发 `--quit` 后新开的 pick/revert 不会被过期快照删除或覆盖；`LIBRA_TEST_SEQUENCER_RECLAIM_BEFORE_CONCLUDE` 与 `LIBRA_TEST_REVERT_RECLAIM_BEFORE_CONCLUDE` 两个 `LIBRA_TEST` 门控缝在读写之间重写状态，使该竞态可确定性回归。收尾只结束 reset 真正观察到的那个停止项（Codex R6）：状态在 `perform_reset` **之前**快照（`snapshot_stopped_cherry_pick` 与 `snapshot_stopped_revert`），reset 成功后只对该快照做围栏写入，因此 reset 完成后才新开的 pick/revert 绝不会被它收尾（`LIBRA_TEST_RESET_START_SEQUENCE_AFTER_RESET` 缝在该窗口内新起序列以做确定性回归）。revert 侧车另加排他 advisory 锁 `.libra/revert-state.lock`（std `File::lock`：Unix 为 flock、Windows 为 LockFileEx，与 `internal::layer` 同一原语，发布的各平台均生效；`LIBRA_TEST_REVERT_CONCLUDE_READY_FILE` 缝在快照后、取锁前落就绪标记，供跨进程回归）：`RevertState::save`/`cleanup` 与收尾的「读—校验—写」全程持锁，使其成为真正的 CAS 而非 check-then-act。快照读取失败本身也是残留状态（Codex R7）：两半各自保留 `Result`，读不出来时按 ADR-HF-03 第 5 条追加具名 warning（cherry-pick 指向 `libra cherry-pick --quit`、revert 指向 `libra revert --abort`）并就地停止后续收尾，绝不静默当成「无可收尾」；`LIBRA_TEST_RESET_FAIL_SNAPSHOT_CHERRY_PICK`/`..._REVERT` 两个缝注入该失败。围栏内再读侧车时只把「内容已变」与 `NotFound` 判为 `Superseded`，其余读取错误原样上抛，经 reset 的 warning 指明 `libra revert --abort`（Codex R8）；`LIBRA_TEST_REVERT_UNREADABLE_BEFORE_CONCLUDE` 缝把侧车换成目录，让真实 `fs::read` 失败以做回归。reset 的 revert 快照沿用控制动词的公共侧车属主检查，并在围栏字节匹配后持锁重查；无法确认属主时不读取为当前操作、不删除或重新盖章，warning 要求 `libra worktree doctor`。revert `--abort` 仍恢复原 HEAD/索引/已跟踪文件并丢弃后续改动，提示与文档明确此后果，不将它描述成保留 reset 目标的纯状态清理。读不懂的选项 JSON 不再静默当作「已标记」：`mark_payload` 可失败，错误经 reset 的 warning 路径指明 `libra cherry-pick --quit`，行保持字节一致。

外部收尾前重新读取结果索引；`--soft` 未清除、`--merge` 携带的冲突阶段会保留完整停止状态，并给 warning，保证原 `--continue`/`--abort` 恢复路径仍在。结果索引读取失败也只警告并保留状态，不把已完成的 reset 变成失败。该条件不改变内部 reset/pathspec 路径，也不把 Libra 既有的 unmerged soft-reset 行为声称为 Git 一致；Git 会拒绝该 soft reset。

## Issue #477 notes

single conflict-label helper

- 2026-11-23（SA-01 / #725）：`--empty=stop`（默认）的空重放由 `LBR-CLI-002`/129 的拒绝改为**可恢复停止**——错误文案改为 Git 的 `The previous cherry-pick is now empty …`，稳定码 `LBR-CONFLICT-001`，命令级退出码 1；`RedundantCommit` 分支在 `save`/`claim_start` 持久化 `CherryPickState`（`current_oid` = 被拣选提交，`todo` 为剩余项），`--abort` 走既有硬重置路径清除状态。既有 `cherry_pick_redundant_blocked_then_kept` 与 `test_cherry_pick_empty_modes` 期望同卡更新（stop 后先 `--abort`）。回归：`cherry_pick_empty_stop_message_exit_and_state`（AC1–AC7，含 `--json`/`--machine` 信封与 `sequence_state` 行）；`cherry_pick_test` 78/78、`--lib cherry_pick` 18/18。

- 2026-11-23（SA-01b / #725）：`--continue`/`--skip`/`--abort`/`--quit` 的 `conflicts_with_all` 增加 `keep_redundant_commits`，clap 冲突经 `classify_parse_error` 映射为 `LBR-CLI-002`，诊断行点名 `'--keep-redundant-commits'` 与对应控制选项（`t3505#13` / `TC-0426`）。回归：`cherry_pick_keep_redundant_rejected_with_controls_tc0426`（AC1–AC8）；`cherry_pick_test` 80/80。

- 2026-11-23（SA-02 / #726）：提交解析支持 `<A>..<B>`——`expand_revision_range` 先收集 `A` 的全部祖先（含 `A`），再从 `B` 沿父链收集不在排除集合中的提交并反转（线性历史等价 `rev-list --reverse`）；展开后的提交各自携带标签（`labels`），三处原 `args.commits[i]` 取标签改为 `labels[i]`，范围中途停止不再越界。回归：`cherry_pick_range_conflict_stop_then_continue`（AC1–AC5）、`cherry_pick_range_later_untracked_overwrite_stops_cleanly`（AC6–AC8）；`cherry_pick_test` 82/82。

- 2026-11-23（SA-03 / #726）：`--continue` 的 `conflicts_with_all` 增加 `rerere_autoupdate`/`no_rerere_autoupdate`（clap 冲突 → `LBR-CLI-002`，诊断点名 `'--continue'` 与对应标志）；范围 pick 复用同一 `cherry_pick_single_commit` 的 rerere 路径，`--rerere-autoupdate` 在首个冲突处按预录结果改写并暂存 `foo`（AC1–AC3 验证）。回归：`cherry_pick_range_rerere_autoupdate_stop_tc0429`（AC1–AC3）、`cherry_pick_continue_rejects_rerere_flags_tc0429`（AC4–AC8）；`cherry_pick_test` 84/84。

- 2026-11-23（SA-03b / #727）：两个 rerere 标志的 clap 定义改为 `overrides_with_all = [rerere_autoupdate, no_rerere_autoupdate]`（含自身），因此可重复且最后一个生效；`t3504#8`/`TC-0468` 三段断言（重复肯定、肯定—否定—肯定、重复否定覆盖 `rerere.autoUpdate`）由 `cherry_pick_rerere_autoupdate_repeated_last_wins` 覆盖；`cherry_pick_test` 85/85。

- 2026-11-23（SA-04 / #729）：`create_cherry_pick_commit` 在 `format_commit_msg` 前补齐消息末尾换行（共享消息构建会裁掉它），使同树/同父/同身份与日期且不签名的拣选提交与 Git **OID 一致**；`--ff` 判定逻辑不变（仅目标为 HEAD 唯一直接父提交时快进，root 目标走普通 pick）。回归：`cherry_pick_ff_root_commit_matches_git_oid_tc0512`（AC1 与 git 创建的同一仓库对照 OID、AC2 直接父快进）；`cherry_pick_test` 86/86。

- 2026-11-23（SA-05c / #730）：新增 `UnbornFfStaged` 错误变体（消息与 `LBR-CONFLICT-001` 同既有「本地改动会被覆盖」，提示改为 `nothing was written; the index must be empty before 'libra cherry-pick --ff' can fast-forward an unborn branch`）；`run_cherry_pick` 在解析提交前检查 `args.ff && HEAD unborn && index.tracked_files()` 非空并提前拒绝，拒绝时不写 sequencer 状态。回归：`cherry_pick_unborn_ff_refuses_staged_entries`（AC1–AC6）；`cherry_pick_test` 87/87。

- 2026-11-23（SA-05 / #730）：`--ff` 快进条件扩展为「目标单父且父为 HEAD」或「目标无父且 HEAD unborn」；unborn 情形先按目标创建/更新当前分支引用（`Branch::create_branch_exclusive`/`update_branch`），再走既有 `reset --hard` 检出索引与工作区；未跟踪覆盖检查（`ensure_no_untracked_overwrite`）仍在任何写入之前。unborn 上的非快进 pick、冲突暂停与 `--abort` 保持现状（`DEFER-SA-17`）。回归：`cherry_pick_unborn_ff_root_commit_tc0513`（AC1–AC5）、`cherry_pick_unborn_ff_refuses_untracked_overwrite`（AC6–AC8）；`cherry_pick_test` 89/89。

- 2026-11-23（SA-07c / #728）：仅当**第一个**修订位置参数恰为 `-` 时改写为上一次检出目标（复用 `switch::resolve_previous_checkout_target`，直接取其 commit），其余位置的 `-` 仍按普通修订解析；`-s -` 组合生效；导航记录错误原样透传（不可用 `LBR-CLI-003`、读取失败 `LBR-IO-001`、损坏 `LBR-REPO-002`，后两者专项验收 `DEFER-SA-23`）。回归：`cherry_pick_previous_branch_shorthand`（AC1–AC3、AC6）、`cherry_pick_t3501_12_signoff_dash_tc0484`（AC4–AC5）；`cherry_pick_test` 92/92、`compat_noninteractive_history_controls` 33/33。
- 2026-12-01（#631 / `I631-02`）：`run_cherry_pick` 在非 `-n` 启动前通过 `resolve_cherry_pick_signing_snapshot` 按「`-S`/`--no-gpg-sign` > `commit.gpgSign` > `vault.signing`（Git bool-or-int）」解析签名决策并快照入 `CherryPickOpts.signing_policy` / `signing_resolved`（冲突后 `--continue` 沿用快照，不受中途配置更改影响，旧状态行无此字段则回退现场解析）；新增领域错误 `CherryPickError::CommitSigning`（`LBR-AUTH-001`，修复此前 `SaveFailed`→`LBR-IO-002` 误映）与 `CherryPickError::HistoryConfig`（读失败 `LBR-IO-001`、非法布尔 `LBR-CLI-002`）；签名失败在 `save_object` 之前返回，HEAD 与提交计数不变。

- 2026-12-06（Wave AC `SAA-03`/`SAA-04`/`SAA-06`）：① `SAA-03` 落地 `--empty` 与 sequencer 控制选项互斥校验、显式 `--empty=stop` 与多提交空停止恢复；② `SAA-04` 接入 `rev-list --reverse` 非线性范围序与 `..B`/`A..`/`A...B`/`^A B` 语法及 Git >= 2.21 `-m`/`--mainline`；③ `SAA-06` 落地 `--[no-]rerere-autoupdate` 互斥与多冲突持久化、通用 unborn `HEAD` 支持、`ORIG_HEAD` 抑制及 `--ff` 暂存条目保护。

- 2026-12-06（Wave AD `MP2-21` / `#1028`）：冲突 `cherry-pick` 与 `cherry-pick -n` 统一对齐 Git 退出码 `1`。
- 2026-12-06（Wave AE `PLM-07` / `#543`）：对齐 `could not apply` 冲突与提示文案、未出生 HEAD `--abort` 清理、`--continue` 空补丁 `--empty` 处理及 `-x`/`-s` 页脚格式。
