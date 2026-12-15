# `libra rebase` 开发设计

## Change genealogy (CH-04)

Each replayed revision is recorded through the ChangeRevisionBuilder. Rebase
edges use the typed `rebase` relation and preserve the logical Change ID across
rewrites. Multi-parent `squash` and multi-result `split` edges are represented
as ordered sidecar predecessor rows; no Change ID is inserted into a Git
header. AI links use redacted stable operation/Change IDs, never replayed
commit OIDs.

## 命令实现目标

`libra rebase` 的目标是把提交重放到新的 base 上，并支持 continue/abort/skip 等冲突恢复流程。实现需要保持作者/提交者语义、文件模式、错误分类和 pull --rebase 交互。每一步树级 replay 统一委托 `merge` 的三路引擎，避免 rebase 维护第二套 rename、driver、recursive、冲突精化或 D/F 决策。除 `--onto`、`--autosquash`、`--no-autosquash`、`--reapply-cherry-picks` 与 empty 控制外，P1-07a 已补齐四个脚本化控制：tracked dirty state 的 `--autostash`、逐提交且强制 sandbox 的可重复 `--exec`、原子 `--update-refs`（排除所有 worktree 已检出分支）和 reflog 驱动的 `--fork-point`。`--rerere-autoupdate`/`--no-rerere-autoupdate` 也已实现。已公开 `-i/--interactive` 与 `--edit-todo`：生成 Git 形 `git-rebase-todo`（`pick <abbrev> # <subject>`，解析全称/缩写，序列编辑器 `GIT_SEQUENCE_EDITOR` → `sequence.editor` → 普通编辑器链），并重放 `pick`/`reword`/`edit`/`squash`/`fixup [-C|-c]`/`exec`/`break`/`drop`。空 todo 报 `nothing to do`；无效行停在 onto 且可 `--edit-todo` / `--abort`；冲突后 `--continue`/`--skip`/`--abort` 复用非交互路径；`todo_actions` 以 `interactive` 标记让旧版本 fail-closed。`-i` 可与 `--autosquash`（以及 `rebase.autosquash`）、`--root`、`--exec`（每个生成的 pick 后插入 `exec <cmd>`）和 `--autostash` 组合；`-i --update-refs` 为用法错误（129，DEFER-02）。`--rebase-merges` 与 `--empty=stop|ask` 仍未实现。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`--autostash`/`--no-autostash`、可重复 `--exec`、`--update-refs`/`--no-update-refs`、`--fork-point`/`--no-fork-point` 与 `--rerere-autoupdate`/`--no-rerere-autoupdate` 均为 last-wins 或 Git 同形语义；`--exec` 在所需 sandbox 不可强制时 fail-closed。`--update-refs` 记录 captured-tip CAS，支持 autosquash、become-empty、`--no-keep-empty` 与 `--skip` 的 rewrite 映射，并在一个 SQLite 事务内移动全部目标 refs。`--fork-point` 从 upstream reflog 候选中选择仍为 HEAD 祖先的最具体提交，找不到才回退普通 merge base。rerere 选择写入 `RebaseAuxState`，故 `--continue` 使用起始操作决定。已公开 `-i/--interactive` 与 `--edit-todo`（`todo_instructions` / `done_instructions` 为 additive 字段，GC 根覆盖其中的提交 id）；空 todo 与无效行按 ADR-HF-19 第 6 条处理，旧版本读取进行中状态 fail-closed。`-i --update-refs` 为用法错误。`--rebase-merges`/`--empty=stop|ask` 未支持。

- 当前矩阵明确仍是部分兼容；未覆盖的 Git surface 必须显式列在“还未实现的功能”。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/rebase.rs`。参数/子命令类型包括 `RebaseArgs`；输出、错误或状态类型包括 `RebaseState`、`RebaseAuxState`、`ReplayResult`、`ReplayErrorKind`；主要执行函数包括 `execute_safe`、`run_rebase_start`、`continue_replay`、`finalize_rebase`。`replay_commit_with_unified_merge` 将原始 parent 集合、新 tip 与待 replay commit 交给 `src/command/merge.rs::merge_rebase_trees`；adapter 负责树决策和冲突 index/worktree materialization，rebase 自己保留 sequencer 与 rewritten-commit 状态。Autostash 复用 `src/command/stash.rs` 的 held-stash helper，exec 复用 `internal::ai::sandbox::run_shell_command`。
- 执行路径：新序列先校验 exec，再按“stash object（含已落盘的 index-parent tree）→ fsynced sidecar → destructive reset”的顺序准备 autostash。主 todo/current-head 保存在 SQLite；`.libra/rebase-aux.json` 原子保存 exec pending index、captured refs/rewrite map 与 held stash OID，并由 `maintenance gc` 当作 fail-closed reachability root。每次 replay 成功后先保存状态和 rewrite，再执行 sandbox command；命令产生的新提交立即与 `state.current_head` 对齐，即使后续命令失败也可安全 continue/skip。结束时先物化 worktree/index，再以 captured-tip CAS 在单事务内更新当前分支、其他 refs 与 reflog，最后清 sequencer、以两个独立 three-way merge 恢复 staged index/unstaged worktree 层并删除 sidecar。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/rebase.rs"]
    B --> C["参数模型<br/>RebaseArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>IndexEntry / Index / .libra/index / Blob"]
    D --> F["输出与错误<br/>ReplayResult / ReplayErrorKind"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`IndexEntry`（索引条目，承载路径、mode、object id 和 stat 元数据）；`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`Tree`（由索引或对象遍历生成的目录树对象）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ReflogContext` / `with_reflog`（SQLite reflog 写入和动作记录）；`DatabaseTransaction`（需要原子性的数据库写入事务）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet 分支继续走 `OutputConfig` / `emit_json_data` / `CliError`。无效 exec 为 `LBR-CLI-002`；exec/sandbox stop 为 `LBR-CONFLICT-002`；sidecar/ref 写失败为 `LBR-IO-002`；所有错误保留可操作的 continue/skip/abort 提示。
- 副作用边界：recovery-critical sidecar 无条件 fsync，不依赖 `--sync-data`。`--exec` 信任边界是用户 shell 命令，但只允许 required workspace-write、network-denied sandbox；缺 backend 不降级裸执行。Update-refs 捕获时排除所有 worktree 的 HEAD，并在最终事务中重新比较 old OID；任一分支并发移动会回滚整个 ref 事务。Autostash re-apply 冲突先把 held object 提升到普通 stash，再清 sidecar，避免数据丢失。
- Hook 边界：新序列在任何 rebase mutation 前 blocking 运行 `pre-rebase <upstream> [branch]`；rewrite map 始终持久化到 `RebaseAuxState`，终态 ref/state/autostash 完成后 advisory 运行 `post-rewrite rebase`，stdin 为稳定排序的 old/new OID 对。无专用 `--no-verify`；中央 `LIBRA_NO_HOOKS=1` 为显式逃逸阀。

## 实现历史

- 2026-09-18（HF-24）：公开 `-i/--interactive` 与 `--edit-todo`。`-i --autosquash` 与 `rebase.autosquash=true` 重排生成 todo；`--no-autosquash` last-wins；无 `-i` 时配置仍不折叠。`-i --root` 从根提交生成 todo；`-i --exec` 在每个生成的 commit 命令后插入 `exec`；`-i --autostash` 在解析成功后、claim 前准备 held stash。`-i --update-refs` 用法错误 129（DEFER-02）。`commit --squash` 后 `rebase -i --autosquash` 端到端折叠。D16 修订为「`rebase -i`/`--edit-todo` 已实现」。回归：`rebase_interactive_test::test_rebase_i_combinations_matrix`、`commit_autosquash_test::test_commit_squash_then_rebase_i_autosquash`。
- 2026-09-18（HF-21）：隐藏 `-i/--interactive` 生成 Git 形 `git-rebase-todo`、按 `GIT_SEQUENCE_EDITOR` → `sequence.editor` → 普通编辑器链打开序列编辑器，并解析全称/缩写指令。`rebase-aux.json` 增加 additive `todo_instructions` / `done_instructions`，GC 根覆盖其中的提交 id。本阶段解析成功后以 `LBR-UNSUPPORTED-001` 零写入退出（M-TODO T15）；重放见 HF-28。回归：`command::rebase_todo` 单测与 `rebase_interactive_test::test_rebase_i_todo_generation_matrix`。
- 2026-09-18（HF-28）：删除 T15，落地交互式 todo 的基础重放生命周期。未改动 todo 成功且 hash 不变；`pick`/`drop`/删除行/重排进入既有 `continue_replay`；空 todo 为 `error: nothing to do`（128/`LBR-REPO-003`）且不留状态；执行期无效行在 onto 创建进行中状态并提示 `--edit-todo`/`--abort`；冲突后 `--continue`/`--abort` 复用非交互路径。`todo_actions` 前置 `interactive` 标记，旧版本长度校验 fail-closed（GATE-HF-OLD-READER 脚本未部署，跳过）。回归：`rebase_interactive_test::test_rebase_i_replay_lifecycle_matrix`、`test_t3404_exchange_nop_drop`。
- 2026-09-18（HF-23）：隐藏 `-i` 增加 edit / break / exec 停止与 --edit-todo。`edit` 重放后停止并提示 `libra commit --amend` / `--continue`；`break` 输出 `Stopped at <abbrev> (<subject>)`；`exec` 打印 `Executing:` 并复用既有禁网沙箱，失败后 `--continue` 继续剩余项。`--edit-todo` 只重写剩余指令并附进行中提示；无 rebase 或非交互 rebase 时失败零写入。冲突 `--skip`/`--abort` 复用非交互路径。回归：`rebase_interactive_test::test_rebase_i_stop_commands_matrix`。
- 2026-09-18（HF-22）：隐藏 `-i` 增加 squash / fixup -C / fixup -c / reword 的消息组装。复用既有折叠重放；`fixup -C` 采用该提交消息，`-c` 与 `reword` 打开普通编辑器；含 `squash` 的折叠组在结束后编辑拼接消息；首行 `squash`/`fixup` 报 `cannot '…' without a previous commit` 且零写入。回归：`rebase_interactive_test::test_rebase_i_message_commands_matrix`。
- 2026-09-12（MG-19 统一树引擎）：删除 rebase 私有的逐路径三路分类、冲突 marker 写入与 tree 构造逻辑。`replay_commit_with_unified_merge` 通过 `merge_rebase_trees` 复用 merge 的 rename、attribute/default driver、recursive virtual ancestor、冲突精化、D/F placement 和 stage/worktree materialization；冲突返回后仅由 rebase 继续持久化自己的 `RebaseState` 并执行 rerere autoupdate。普通 first-parent 序列遇到已有 merge commit 时，adapter 接收所有原始 parent 并折叠 recursive virtual base；输出仍扁平为单 parent，未扩展为 `--rebase-merges`。回归：`test_rebase_rename_uses_shared_tree_engine`、`test_rebase_driver_uses_shared_tree_engine`、`test_rebase_recursive_uses_all_merge_parents`、`test_rebase_refine_uses_shared_tree_engine`。
- 2026-07-31：修复重放提交的身份。`create_replayed_commit` 的四个分支（pick / fixup / squash / amend）此前都走 `Commit::from_tree_id`，该构造函数把 author 与 committer 双双硬编码为 `mega <admin@mega.org>`，因此本文开头声称的「保持作者/提交者语义」并未真正成立：原作者被丢弃，rebase 执行者也未被记录。现改为 `Commit::new` 显式给出两个 signature，按 Git 语义分别取值——**author 保留不重打**：`pick` 取被重放提交自身的 author，`fixup`/`squash`/`amend` 折叠进更早的提交，故取 `target` 的 author（Git 口径：折叠组中第一个提交的作者）；**committer 取当前执行者**，经 `commit::create_committer_signature` 解析，与 `libra commit` 同源，时间戳为当次。新增内部错误类型 `ReplayCommitError{Identity,ObjectLoad}`，使「身份缺失」（配置问题）不再被并入 `CommitLoad`（对象损坏）：前者映射到新增的 `ReplayErrorKind::IdentityMissing` / `RebaseError::IdentityMissing` 与 `LBR-AUTH-001` + 配置提示。回归 target：`command_test` 的 `test_rebase_preserves_original_author_and_stamps_current_committer` 与 `test_rebase_autosquash_keeps_target_author_and_current_committer`。
- 2026-07-25（exec 沙箱元数据可写修复）：`SandboxPolicy::WorkspaceWrite` 新增 `allow_metadata_writes`（serde 默认 `false`，保持既有载荷语义）。此前所有 WorkspaceWrite 根都把 `.git`/`.libra`/`.codex`/`.agents` 强制只读，导致 `--exec` 内嵌套的 `libra add`/`libra commit` 在 macOS seatbelt（EPERM）与 bwrap（只读 bind）下都无法写对象库，P1-07a 验收的「exec 内创建提交」在真实机器上回归。`--exec` 的命令来自用户显式 CLI 输入（非仓库内容），信任边界与 hooks 不同，故 `run_sandboxed_rebase_exec` 现在设置 `allow_metadata_writes: true`，metadata 可写、网络仍拒绝；hooks 等仓库内容驱动的执行面保持 `false`。回归：`compat_noninteractive_history_controls::rebase_exec_failure_stops_and_continue_retries_the_command` 在 macOS 恢复通过。
- 2026-07-15（plan-20260708 P1-07a 测试确定性修复）：`compat_noninteractive_history_controls::rebase_exec_cannot_write_outside_the_repository_workspace` 原断言 exec 越界写必须使 rebase 失败，但该拒绝语义只在系统沙箱（bwrap）无法启动、Required enforcement fail-closed 的机器上成立；bwrap 可用时（`--unshare-all` + `--tmpfs /tmp` + 挂载脚手架），越界写会被**包含在 sandbox 私有命名空间内并在退出时丢弃**（touch 退出 0、宿主无文件）。测试改为钉住真正的安全不变量——逃逸文件绝不出现在宿主文件系统——并对两种合法结局分支断言（包含丢弃 → rebase 完成且无 sequencer 残留；拒绝/fail-closed → `LBR-CONFLICT-002` 且可 `--abort`）；任何真实 fail-open 逃逸仍会失败。用户文档 EN/zh 已同步包含语义说明。
- 2026-07-14（plan-20260708 P1-10）：新增 required-sandbox `pre-rebase` 与 advisory `post-rewrite rebase`；public rebase 与 `pull --rebase` 都在本地历史修改前运行同一 blocking pre hook，quiet/JSON parent 不重放 child hook 输出，post hook failure 不回滚已完成重写。回归：`compat_libra_hooks_lifecycle` 与 `command_test::test_pull_rebase_runs_pre_rebase_before_moving_local_history`。
- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-01-04 `1089fd43`（`feat(rebase): add --continue/--abort/--skip for conflict handling (#100)`）：基础实现节点：add --continue/--abort/--skip for conflict handling (#100)；当前实现的主要轮廓可追溯到该提交。
- 2026-05-16 `e21096fc`（`feat(cloud,rebase): align typed outputs and error classification with improvements`）：功能演进：align typed outputs and error classification with improvements；该节点扩展了当前命令可用的参数或行为。
- 2026-05-15 `802c4b4f`（`feat(rebase): route human start through runner`）：功能演进：route human start through runner；该节点扩展了当前命令可用的参数或行为。
- 2026-06-07 `f5824987`（`fix(rebase): preserve ambiguous merge-base errors`）：实现修正：preserve ambiguous merge-base errors；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-05-21 `af91d0c6`（`test(rebase): pin From<RebaseError> for CliError stable_code mapping (v0.17.709)`）：测试契约：pin From<RebaseError> for CliError stable_code mapping (v0.17.709)；相关行为已有回归守卫，后续变更需要继续满足。
- 2026-06-19（PR-14）：新增 `--onto <newbase> [<upstream>] [<branch>]`。抽出 `newbase_id`（onto 缺省退化为 upstream），`run_rebase_start(upstream, onto)` 把 replay 落点（detach 目标、`state.onto`/`current_head`、start reflog、worktree guard 用 newbase 树）与 replay 区间（仍由 `find_merge_base(HEAD, upstream)` 决定）解耦；`--onto` 给定时跳过 fast-forward / already-up-to-date 短路（显式落点恒重放，空区间不移动分支）。第三 positional `<branch>` 经 `switch::execute_safe` 先切换。新增 `RebaseError::OntoResolve`（映射既有 `CliInvalidTarget`/128）。JSON `onto` 填 newbase id、`upstream` 填 upstream 串；人类 "Rebasing from X onto upstream" 文案沿用既有（区间来源），不破坏既有断言。
- 2026-07-13（P1-07a，v0.18.62）：新增 `--autostash`、可重复 sandbox `--exec`、`--update-refs` 和 `--fork-point` 及各自负向 toggle。引入 fsynced `RebaseAuxState` sidecar，保证 autostash、exec stop/retry、update-refs rewrite map 可跨冲突与进程重启；最终 refs captured-tip CAS 原子提交，checked-out refs 排除。Codex 高召回审查补强 exec-created commit 后续失败的 HEAD 对齐、skip/start-empty update-ref 映射、finalize 可重试顺序、fork-point 最具体候选、负向 toggle last-wins，以及 staged-only autostash 的 index-parent tree 持久化与双层恢复，避免成功后丢失暂存内容。指定回归为 `compat_noninteractive_history_controls`。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`CSN-04` / `#762`）：在 `rebase`/`--continue` 流程中完整支持 `i18n.commitEncoding` 与 `i18n.logOutputEncoding`（`t3434`）。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/rebase.md`。
- Synopsis：`libra rebase [-i] [--onto <newbase>] [--autosquash] [--no-autosquash] [--reapply-cherry-picks] [--autostash] [--exec <cmd>] [--update-refs] [--fork-point] [--rerere-autoupdate | --no-rerere-autoupdate] [--keep-empty | --no-keep-empty] [--empty=<mode>] <upstream> [<branch>] | --root [--onto <newbase>] [<branch>] | --continue | --abort | --skip | --edit-todo`。
- 公开参数/子命令包括：`<upstream>`、`[<branch>]`、`--onto`、`--root`、`-i/--interactive`、`--edit-todo`、`--autosquash`/`--no-autosquash`、`--reapply-cherry-picks`、`--autostash`/`--no-autostash`、可重复 `--exec`、`--update-refs`/`--no-update-refs`、`--fork-point`/`--no-fork-point`、`--rerere-autoupdate`/`--no-rerere-autoupdate`、empty 控制与 `--continue`/`--abort`/`--skip`。Rerere flag last-wins，省略时继承配置，并随 `RebaseAuxState` 持久化到 `--continue`；Exec stop 后 continue 重试当前 command；skip 保留已 replay commit 并跳过该 commit 剩余 exec commands。显式 --autosquash 跳过「无需变基」捷径；`--no-autosquash` 后者生效；`rebase.autosquash` 不影响非交互 rebase，但 `-i` 会读取该配置。未改变的 pick 保持原 hash。`--root` 从根提交起重放全部提交：可选位置参数是 `<branch>`；与 `<upstream>` 同用为用法错误；无 `--onto` 时根提交保持无父。`-i --update-refs` 为用法错误。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | `--onto`/autosquash/cherry-pick/empty controls、P1-07a 的 autostash/exec/update-refs/fork-point、rerere autoupdate toggles，以及 `-i/--interactive` 与 `--edit-todo` 已支持；`--rebase-merges`/`--empty=stop\|ask` 未支持 | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 |
| 永久非目标 | submodule / gitlink 内容合并（`_compatibility.md` D24、ADR-MG-01） | 三路重放输入的 gitlink 由 merge/rebase/cherry-pick 共用的 `command::merge::ensure_gitlinks_not_arbitrated` 校验：任一侧与 base 不同即在任何写入前以 `ReplayErrorKind::GitlinkUnsupported` → `LBR-UNSUPPORTED-001` 拒绝（消息含路径）；三侧一致原样带入重放树（此前 `collect_tree_items_and_paths` 会静默丢弃）。`rebuild_index_from_tree` 相应改为登记 gitlink 条目而非报错。证据：`command::merge_test::merge_gitlink_rebase_consumer_*`、`--lib rebase::rebuild_index_from_tree_registers_gitlink_entries_verbatim`。 |
| ✅ 已实现 | Interactive | 已公开 `-i/--interactive` 与 `--edit-todo`；todo 模型、基础重放、squash/fixup/reword、edit/break/exec，以及 `--autosquash`/`--root`/`--exec`/`--autostash` 组合。`-i --update-refs` 拒绝（DEFER-02）。 |
| ✅ 已实现 | Exec | 可重复 `--exec <cmd>` 在每个 replay commit 后按序执行；required sandbox、禁网、workspace-write；失败 round-trip 到 `--continue`/`--skip`。 |
| ✅ 已实现 | Autosquash | `--autosquash` 已支持（fixup!/squash!/amend! 移动并折叠到目标提交）。显式 --autosquash 跳过「无需变基」捷径；`--no-autosquash` last-wins；`rebase.autosquash` 不影响非交互 rebase。 |
| ✅ 已实现 | Root | --root 从根提交起重放全部提交；`--root [--onto <newbase>] [<branch>]`；与 `<upstream>` 同用为用法错误。 |
| ✅ 已实现 | Autostash | `--autostash`/`--no-autostash` last-wins；tracked changes 以 held stash 跨 conflict/continue/abort，staged index 与 unstaged worktree 分层 three-way 恢复，apply 冲突提升到普通 stash。 |
| ✅ 已实现 | Update refs | `--update-refs`/`--no-update-refs` last-wins；captured-tip CAS、单事务 refs+reflog、checked-out branch 排除，覆盖 empty/skip/autosquash 映射。 |
| ✅ 已实现 | Fork point | `--fork-point`/`--no-fork-point` last-wins；upstream reflog 最具体 ancestor，缺失时 merge-base fallback。 |
| ✅ 已实现 | Rerere autoupdate | `--rerere-autoupdate`/`--no-rerere-autoupdate` last-wins，省略时继承 `rerere.autoUpdate`；显式选择随 `RebaseAuxState` 到 `--continue`，rerere 禁用时 no-op。rerere 按规范化 hunk sides 匹配，并仅在 preimage/current/postimage 三方回放干净时写回。证据：`rebase_rerere_autoupdate_flags_override_configured_staging`。 |
| 兼容差异项 | Rebase merges | 原始对照：不支持；相关参数/替代：--rebase-merges；当前说明：默认行为。 后续实现时需要补对应回归测试并同步兼容矩阵。 |
| ✅ 已实现 | Keep empty | `--keep-empty`（no-op，默认保留）与 `--no-keep-empty`（丢弃 start-empty 提交：`commit_starts_empty` 在 `run_rebase_start` 收集后过滤 `commits_to_replay`；过滤后的 todo 持久化故 `--continue` 遵循）组成 toggle，均已公开。带集成测试（`test_rebase_keep_empty_is_accepted_noop_and_preserves_empty_commit`、`test_rebase_no_keep_empty_drops_start_empty_commits`）。 |
| ✅ 已实现 | Empty mode `--empty=<mode>` | `--empty=drop`/`keep` 控制 replay 后*变空*的提交（与 `--no-keep-empty` 的 start-empty 区分）：`replay_commit_with_conflict_detection` 在 merged tree == 新父 tree 且原提交非 start-empty（`their_tree != base_tree`）时，drop 模式返回 `ReplayResult::BecameEmptyDropped`（循环跳过、不前进 HEAD、记入 `dropped_commits`、打印 `dropping <sha> <subject> -- patch contents already upstream`），keep 模式照常提交。`empty_mode` 经 `RebaseState` 新增列 round-trip 到 `--continue`/`--skip`（ADD COLUMN 迁移，默认 `keep`）。缺省 keep 是有意与 Git（默认 drop）的分歧，避免改变既有默认行为。`stop`/`ask`（Git 的 halt-on-empty）因 Libra 非交互 rebase 无 halt-续作流而拒绝（`LBR-CLI-002`/129）。带集成测试 `test_rebase_empty_drop_skips_become_empty_commit`、`test_rebase_empty_default_keeps_become_empty_commit`、`test_rebase_empty_invalid_mode_rejected`。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

## Issue #477 notes

交互式 todo 模型与 rebase-aux.json 持久化
-i 与 --autosquash / --root / --exec 的组合

## 显式换行比较（#1062）

干净度预检遵循显式 `text`/`eol` clean 比较，等价 CRLF/LF 内容不会阻止启动 rebase。真实修改和已有序列或冲突状态仍遵循原有拒绝及恢复规则。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

调用现有共享状态入口并消费 `worktree_conversion` 的显式策略；保留原始快照/物化 API，未将其它命令的 raw blob 读取批量改成 clean。属性版本变化及读取失败不得复用旧的 clean 结论。回归位于既有 `command_test` 对应模块的 `i1062_` 用例（am 为 `worktree_isolation_test`）。

- 2026-11-23（SA-08a / #780 前置）：新增唯一签名出口 `finalize_replayed_commit(UnsignedReplayContent)`——输入经 `parse_commit_msg` 剥离旧 `gpgsig`，签名策略复用 `commit_signing_policy`（`commit.gpgSign` 优先，未设时 `vault_sign_commit` 检查 `vault.signing`，都未设则不签名）；普通 `pick`（不含 `--signoff`）迁入该出口，签名失败返回错误且调用方在 `Ok` 之前不写对象；其余动作保持原样。偏差（记录）：①用户已取消独立 Claude/Codex 审计；②`DEP-SA-01`（`REL-CS-00`）未合入，当前 `libra init` 仍写 `vault.signing=true`，AC5 用例在建仓后显式清除两键以验证「都未配置→不签名」；③网站仅生成本地草稿，由 `REL-SA-01` 提交推送。回归：`rebase_pick_{signing_disabled_drops_gpgsig,vault_signing_verifies,default_no_signing,inherit_vault_signing_verifies,commit_config_wins_over_vault}`（AC1/AC2/AC5/AC6/AC7）、`command::rebase::signing_exit_tests::finalize_replayed_commit_without_unseal_key_writes_nothing`（AC3/AC4，已登记 `tests/SRC_SERIAL_REGISTRY.tsv`）；`rebase_test` 91/91、`--lib command::rebase` 20/20、`compat_serial_registry` 26/26。

- 2026-11-23（SA-08b / #780 前置）：`reword`、`edit`、`fixup`、`squash` 四个分支迁入 `finalize_replayed_commit`（先构造不含签名的内容，再由出口按 `commit.gpgSign`/`vault.signing` 决定签名），使关闭签名时不再残留来源/目标提交的旧 `gpgsig`，开启时带新有效签名；折叠语义（提交数、父提交、树、消息、作者）不变。回归：`rebase_replay_{reword_edit,fixup_squash}_{unsigned_strip_stale_gpgsig,signs_openpgp}`（AC1–AC8）；`rebase_test`+`rebase_interactive_test` 101/101、`compat_noninteractive_history_controls`+`compat_sequencer_message_author` 35/35。偏差（记录）：用户已取消独立 Claude/Codex 审计；按用户 2026-11-23 指令逐卡提交并推送（卡内「不推送」按本次指令执行提交+推送，发布仍由 `REL-SA-01` 统一）；网站仅生成本地草稿。

- 2026-11-23（SA-08m / #780 前置）：`amend!`、`fixup -C`、`fixup -c` 三个折叠分支迁入 `finalize_replayed_commit`；`amend_replacement_message` 改为只返回不含旧 `gpgsig` 的替换消息（不再重附签名），至此 `create_replayed_commit` 的 8 个 action 都只经签名出口产生提交。回归：`rebase_replay_amend_fixup_keep_{unsigned_strip_stale_gpgsig,signs_openpgp}`（AC1–AC6）；`rebase_test`+`rebase_interactive_test` 103/103、`compat_noninteractive_history_controls`+`compat_sequencer_message_author` 35/35、`--lib command::rebase` 20/20。偏差（记录）：用户已取消独立 Claude/Codex 审计；按用户 2026-11-23 指令提交并推送（发布仍由 `REL-SA-01` 统一）；本卡 `Version increment: N/A`，未 bump；网站仅生成本地草稿。

- 2026-11-29（issues/480 HP-12）：无可达共同祖先时，`rebase <upstream>`/`pull --rebase` 从根重放当前分支提交；冲突继续使用既有 rebase state 的 continue/abort。
- 2026-11-30（SA-08 / #780）：在 `RebaseArgs` 新增 `-f`/`--force-rebase`（与 `--continue`/`--abort`/`--skip`/`--edit-todo` 互斥），跳过 `run_rebase_start` 的「已是最新」短路（`base_id == upstream_id`）使当前分支已是上游后代时仍逐个经签名出口重放，支持 `t7510#2`（`TC-0911`）在 `commit.gpgSign=true` 下重签提交及长形式 `--force-rebase` 强制重放。回归：`rebase_force_rebase_signed_openpgp_tc0911`、`rebase_force_rebase_long_form_replays_up_to_date_branch`。
- 2026-12-01（SA-08g / #780 前置，#787）：`finalize_replayed_commit` 经 `vault_sign_commit` 接入 `gpg.format=ssh` 签名路径（`user.signingkey` + 可选 `gpg.ssh.program` 默认 `ssh-keygen`，临时目录内 `-Y sign -n git` 并在成功/失败路径自动清理），`pick` 与 `squash!` 折叠重放均生成可通过 `ssh-keygen -Y verify`（并拒绝篡改载荷）的有效 SSH 签名。回归：`rebase_replay_pick_signs_ssh`、`rebase_replay_squash_signs_ssh`。
- 2026-12-01（SA-08h / #780 前置）：重放后改写全部迁入 `finalize_replayed_commit` 且先于签名执行——①`create_replayed_commit` 中 `--signoff` 在 `UnsignedReplayContent` 构造后、签名出口前追加 `Signed-off-by:` 尾注，删除 `rejoin_commit_message` 对旧签名的重附；②`edit_interactive_commit_message`（`reword`/`fixup -c`/`squash` 消息编辑）在消息改写后经 `finalize_replayed_commit` 生成并签名新提交；③`amend_head_from_index_if_staged`（`edit` 停止后 `--continue` 吸收暂存改动）经 `finalize_replayed_commit` 生成并签名新提交。至此 `rebase.rs` 全文件仅 `finalize_replayed_commit` 一处构造 `Commit::new`。回归：`rebase_replay_signoff_unsigned_strips_stale_gpgsig`、`rebase_replay_signoff_then_sign_pick`、`rebase_replay_reword_editor_rewrite_signs`、`rebase_replay_edit_amend_continue_signs`。
- 2026-12-01（SA-08j / #780 前置，门族 `EX-SA-01`）：新增 `ReplayErrorKind::Sign`（`as_str()="sign"`，`stable_code()=AuthMissingCredentials` / `LBR-AUTH-001` / 128）与测试专用 failpoint `LIBRA_TEST_REBASE_SIGN_FAIL`（仅在设置 `LIBRA_TEST` 时于 `finalize_replayed_commit` 匹配原提交 OID 生效）；`replay_commit_with_unified_merge` 在 `ReplayCommitError::Signing` 时先经 `restore_replay_index_and_workdir` 物化该步合并树再返回 `ReplayResult::internal(ReplayErrorKind::Sign, ..)`，由重放循环持久化 `stopped_sha` 形成冲突同构停止态；`run_rebase_continue` 将签名失败映射为同类 `RebaseError::ReplayInternal { kind: ReplayErrorKind::Sign, .. }` 且不消费 todo、不改状态（支持重试与修正配置后 `--continue` / `--abort` 恢复）。回归：`rebase_sign_failure_mid_replay_multi_pick_continue`、`rebase_sign_failure_mid_replay_multi_pick_abort`、`rebase_sign_failure_mid_replay_fold_continue`、`rebase_sign_failure_mid_replay_fold_abort`、`rebase_sign_unavailable_stops_then_continue_after_config_fix`、`rebase_sign_failpoint_inert_without_libra_test`（6 门覆盖 AC1–AC112）。
- 2026-12-05（issues/532 PL-13）：从 `run_rebase_interactive_hidden` 提取不渲染输出的 `run_rebase_interactive_core` 并新增 `pub(crate) async fn run_interactive_rebase_for_pull(upstream, output) -> Result<PullRebaseSummary, RebaseError>`；`pull --rebase=interactive|i` 在 `--json`/`--machine` 模式下经 `EditorLaunchOptions { suppress_output: true, .. }` 抑制序列编辑器 stdout/stderr 保持结构化输出纯净，`libra rebase -i` 自身行为不变。回归：`command::pull_test::pl13_*` 与 `command::rebase_interactive_test::*`。
- 2026-12-06（Wave AC `CSR2-10`）：`rebase [-i] --onto <rev>...` 在提供 `<branch>` 时按 `<branch>` 上下文解析对称 merge base，零个或多个 merge base 时报 `"need exactly one merge base"` 并 fail-closed。

- 2026-12-06（Wave AD `SAA-08` / `#780`）：实现 `-r`/`--rebase-merges[=rebase-cousins|no-rebase-cousins]`（含 `label`/`reset`/`merge` todo 指令）、`-s`/`--strategy`、`-X`/`--strategy-option`、`--show-current-patch`、`TC-2488` 以及完整 `DEFER-SA-08` 签名暂停恢复。
- 2026-12-08（Wave AG `GIC-07` / `#686`、`LSD-27` / `#1040`）：rebase 检出切换接入 `post-checkout` 钩子（`TC-0421`/`0422`）；SQLite/Redb reflog 写入遵守 `GIT_REFLOG_ACTION` 与 Git 精确 rebase `%gs`，并支持 `rebase --apply` 兼容模式。
