# `libra checkout` 开发设计

## 命令实现目标

`libra checkout` 的目标是保留 Git 兼容入口，同时把分支切换和文件恢复分别引导到 `switch` 与 `restore` 的清晰模型。当前实现覆盖分支切换、previous-checkout `-`、`-b <name> [<start-point>]` 创建并切换、`-B <name> [<start-point>]` 强制创建/重置并切换、`--orphan <name>` unborn root 分支创建、`checkout <commit>` detached HEAD，以及 `checkout -- <path>` 恢复别名。

## 对比 Git 与兼容性

- 兼容级别：`partial`。visible branch compatibility surface plus `checkout <commit>` / `-d`/`--detach` detached HEAD, `-b`/`-B <branch> [<start-point>]` branch creation/reset that leaves `HEAD` symbolic on the target branch, `--orphan <branch>` unborn root branch creation（保留 index/worktree，首个用户提交无 parent；额外 start-point 当前 fail-closed 拒绝）, `-t`/`--track` (accepted no-op; Libra always DWIM-tracks remote-tracking checkouts), and explicit `checkout -- <path>` restoration alias; prefer `switch` / `restore` for new code; patch modes still partial

- 当前矩阵明确仍是部分兼容；未覆盖的 Git surface 必须显式列在“还未实现的功能”。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/checkout.rs`。参数/子命令类型包括：`CheckoutArgs`；输出、错误或状态类型包括：`CheckoutOutput`、`CheckoutTrackingOutput`、`CheckoutError`（经 `From<CheckoutError> for CliError` 映射到稳定错误码）；主要执行函数包括：`execute`、`execute_safe`、`run_checkout`、`render_checkout_output`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/checkout.rs"]
    B --> C["参数模型<br/>CheckoutArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Branch / Head / ObjectHash"]
    D --> F["输出与错误<br/>CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 2026-07-14（plan-20260708 P1-12）：branch/detached checkout 改用 switch 模块的共享导航 helper，以单一 DB transaction 更新 HEAD 并写 `checkout` action 的 worktree-scoped reflog；`checkout -` 复用 `resolve_previous_checkout_target`，分支来源跟随当前 tip、detached 来源用完整 `old_oid`，且能与 `switch -` 跨命令切换。无可解析目标或损坏/读取失败均不修改 HEAD/index/worktree。回归 target：`compat_previous_branch_shortcut`。
- 2026-07-14（plan-20260708 P1-10）：branch/detached checkout 与显式路径恢复成功后 advisory 运行 `.libra/hooks/post-checkout <old> <new> <flag>`（branch=`1`、path=`0`）；show-current 与 already-on no-op 不运行，`LIBRA_NO_HOOKS=1` 显式绕过。回归 target：`compat_libra_hooks_lifecycle`。
- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-05-17 `d11ed7ca`（`feat(checkout): complete CheckoutError typed enum + remote proxy error layering`）：基础实现节点：complete CheckoutError typed enum + remote proxy error layering；当前实现的主要轮廓可追溯到该提交。
- 2026-06-04 `b00c9532`（`feat(checkout): implement --ours, --theirs conflict path checkout and --force switch (v0.17.1304)`）：功能演进：implement --ours, --theirs conflict path checkout and --force switch (v0.17.1304)；该节点扩展了当前命令可用的参数或行为。
- 2026-06-04 `c7e090d7`（`feat(checkout): support -B, --detach, and --orphan branch checkout modes (v0.17.1303)`）：功能演进：support -B, --detach, and --orphan branch checkout modes (v0.17.1303)；该节点扩展了当前命令可用的参数或行为。
- 2026-06-04 `092371f0`（`fix(checkout): use exists_result for --orphan name collision (catch unborn refs) (v0.17.1308)`）：实现修正：use exists_result for --orphan name collision (catch unborn refs) (v0.17.1308)；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-06-04 `5bac3d88`（`docs(checkout): document -B/--detach/--orphan/--ours/--theirs and pass compat guards (v0.17.1306)`）：文档与兼容口径：document -B/--detach/--orphan/--ours/--theirs and pass compat guards (v0.17.1306)；当前文档按该节点之后的实现状态校准。
- 2026-07-09（plan-20260708 P0-04）：源码核对确认 `checkout -b/-B <branch> <start-point>` 曾把 start-point 当作普通 checkout target 走 detached 路径；当前实现先解析 start-point、预检工作树，再创建/重置分支并切换到该 symbolic branch。回归守卫：`compat_checkout_branch_startpoint`。
- 2026-07-09（plan-20260708 P0-05）：源码核对确认 `CheckoutArgs` 当前缺少 `--orphan`，而 `switch --orphan` 旧实现会立即生成 `.librakeep` root commit。当前实现补回 `checkout --orphan <branch>` 入口并复用 switch 的 unborn branch helper：`HEAD` 指向尚未生成 ref 的 `refs/heads/<branch>`，index/worktree 保留，首个用户提交无 parent；同名分支和不支持的 start-point 均 fail-closed。回归守卫：`compat_switch_orphan_root`。
- 2026-07-09（plan-20260708 P0-11）：路径恢复委托的 restore 现在保留 tree item mode，`checkout HEAD -- <symlink>` 会在支持平台恢复真实 symlink；链接目标来自 blob 字节，不跟随或打开目标路径。回归守卫：`compat_symlink_basic`。
- 2026-07-09（plan-20260708 P1-01）：显式路径恢复 `checkout [<tree-ish>] -- <pathspec>...` 继续委托 restore，但 restore 侧已统一接入共享 pathspec engine；因此 checkout path mode 支持 plain prefix、wildcard、`:(top)`/`:/`、`:(glob)`、`:(literal)`、`:(icase)`、`:(exclude)`、`:!`、`:^`，并按 `core.ignorecase` 作为默认大小写策略；wildcard-looking pattern 仍匹配同名字面路径或目录前缀（Git bracket-file / bracket-directory 行为）。回归守卫：`compat_pathspec_magic::checkout_path_mode_honors_shared_pathspec_magic`。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。当前源码已公开 `[<branch>]`、`-b <new_branch> [<start-point>]`、`-B <new_branch> [<start-point>]`、`--orphan <new_branch>`、`checkout <commit>` / `-d`/`--detach` detached HEAD 与 `-- <pathspec>`。
- 2026-12-08 Wave AH（`CSR2-01`/`CSR2-09`/`CFP-17`）：新增 `--[no-]recurse-submodules` 与 `submodule.recurse` 配置、向 `post-checkout` 导出 `GIT_DIR`/`GIT_WORK_TREE`，并解除稀疏守卫接入 `.libra/info/sparse-checkout` 物化。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/checkout.md`。
- `#477` HF-10：裸 `checkout --detach` 不再走显示当前分支的空操作，而是在当前 HEAD 处分离且不恢复工作树；未诞生 HEAD 为 `You are on a branch yet to be born`（128 / `LBR-REPO-003`）。
- Synopsis：`libra checkout [-b <new_branch> [<start-point>]] [-B <new_branch> [<start-point>]] [--orphan <new_branch>] [-t] [--ignore-other-worktrees] [--no-progress] [--no-overlay] [<branch>] [-- <pathspec>...]`。
- 公开参数/子命令包括：`[<branch>]`（字面量 `-` 表示上一 checkout 目标）、`-b <new_branch> [<start-point>]`、`-B <new_branch> [<start-point>]`、`--orphan <new_branch>`、`-f, --force`、`-d, --detach`、`-t, --track`、`--ignore-other-worktrees`（**不再 bypass**，有意与 Git 不同：`switch_branch_with_output` / `move_to_resolved_branch` 拒绝切到另一个 worktree 已 checkout 的共享分支，且该标志**不**跳过保护——Libra 绝不允许同一分支双 checkout。标志仍被接受：单 worktree 仓库无冲突时为 no-op；对真实冲突显式请求该标志时错误 hint 说明其不被 honored）、`--no-progress`（接受式 no-op：Libra 的 checkout 从不渲染进度条；字段 `no_progress` 解析后不被读取）、`--no-overlay`（接受式 no-op：Libra 的 checkout 从不处于 overlay 模式，已是 Git 默认；字段 `no_overlay` 解析后不被读取。Git 的反向 `--overlay` 未实现）、`-- <pathspec>...`。branch/detached navigation 使用共享 `checkout_to_branch` / `checkout_to_commit` 路径写正确 `checkout` reflog；`checkout -` 因而可重复或与 `switch -` 交替切换。`-b` / `-B` 先解析可选 start-point（提交、标签或分支），在写 ref 前完成 remote HEAD/tracking 查询（损坏/重复行 fail-closed），再完成工作树预检，成功后 `HEAD` 必须是 `refs/heads/<new_branch>`；无效 start-point、查询失败或预检失败不会移动 `HEAD`/写新分支，后续失败会清理非当前的新分支。`--orphan` 通过 `switch::switch_to_orphan_branch` 设置 unborn symbolic HEAD，不生成占位 commit，不恢复空树；首个用户提交从保留的 index 生成无 parent root commit。当前 checkout orphan 不支持额外 start-point，传入时按 usage error fail-closed 且不移动 HEAD。`-d`/`--detach` 让分支名也走 detached 路径：`checkout --detach <branch>` 在该分支的提交处 detach HEAD（而非切换到分支），复用现有 `checkout_detached`；同时跳过 "already-on" 短路（`--detach <当前分支>` 仍会 detach）。`-t`/`--track` 为接受式 no-op：Libra 在 checkout 远程跟踪分支时本就通过 DWIM 配置 upstream（`set_upstream_safe_with_output`，action `track`），故 `--track` 请求的正是已有行为；对非远程目标无效果（与 Git 严格语义略有差异）；独立显式跟踪请用 `switch --track`。
- `-f`/`--force`：在工作树/索引与 HEAD 有差异时仍切换，丢弃对**已跟踪**文件的本地修改（由 `restore_to_commit` 覆盖写回目标内容）。**有意安全差异**：即使带 `-f` 也仍拒绝覆盖会被目标分支写入的**未跟踪**文件（独立调用 `switch::ensure_no_untracked_overwrite`，避免静默丢失未跟踪数据），返回 128。
- Unborn-orphan checkout calls ensure_no_untracked_overwrite before any skip, and only in checkout.rs for an existing attached branch. A colliding untracked path returns LBR-CONFLICT-002, leaves HEAD on the orphan, and keeps the file. The shared helper is skipped only when that check passes and the inherited index and tracked worktree match that branch commit. switch.rs:1215-1219 stays unchanged, so libra switch still rejects the same fixture before HEAD changes. checkout --detach, a raw commit, a tag, and any other staged or tracked change still exit 128 with LBR-REPO-003 and leave HEAD on the orphan.
- 显式路径恢复（`checkout [<tree-ish>] -- <pathspec>...`）复用 restore 的 typed target 路径与共享 pathspec matcher：source tree 中 mode `120000` 的条目恢复为 symlink；非 Unix / 不支持平台返回明确 unsupported 诊断，不写普通文件替代；pathspec magic 支持 plain prefix、wildcard、`top`/`glob`/`literal`/`icase`/`exclude` 等高价值 magic。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | visible branch compatibility surface plus `checkout <commit>` / `-d`/`--detach` detached HEAD, `-b`/`-B` branch creation, `-t`/`--track` (accepted no-op; Libra always DWIM-tracks remote-tracking checkouts), and explicit `checkout -- <path>` restoration alias with shared pathspec magic; prefer `switch` / `restore` for new code; patch modes still partial | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 |
| ✅ 已实现 | Path restore shared pathspec magic | 原始对照：git checkout pathspec magic；当前说明：显式 `checkout [<tree-ish>] -- <pathspec>...` 由 restore 编译共享 matcher，支持 plain prefix、wildcard、`top`/`glob`/`literal`/`icase`/`exclude` 等高价值 magic，并继承 `core.ignorecase`。带 compat 测试 `compat_pathspec_magic::checkout_path_mode_honors_shared_pathspec_magic`。 |
| Orphan start-point | Git `checkout --orphan <branch> [<start-point>]` 可指定 start-point；Libra 当前只支持 `checkout --orphan <branch>`，额外 start-point 会 usage error fail-closed。 | 为避免误用 start-point 破坏“保留 index/worktree 且首个提交无 parent”的 P0-05 语义，先拒绝；后续若实现，需要重新定义 index/worktree 初始化并补 compat 测试。 |
| ✅ 已实现 | Patch mode（CSR-02 / CSR-27 / CSR-27a） | `checkout -p`/`--patch` 与 `--auto-advance`/`--no-auto-advance` 均已从 `src/cli.rs` D15 拒绝表解禁并接入 `internal::patch_mode`：无 `<tree-ish>` 时从索引按 hunk 恢复工作树，带 `<tree-ish>`（`HEAD` 或其他提交）时按 hunk 同时更新索引与工作树；与 `-b`/`-B`/`--orphan` 互斥（`LBR-CLI-002`）；`--[no-]auto-advance` 后出现者生效并透传至 `SessionOptions.auto_advance`，未带 `-p` 时 `--no-auto-advance` 以 `LBR-CLI-002`（exit 128）拒绝、`--auto-advance` 按 Git 接受。`CSR-27a` 新增 `-U<n>`/`--unified=<n>` 与 `--inter-hunk-context=<n>`（复用 `diff::compute_unified_hunks_with_inter_hunk_context`，支持 `-U0` 与选择性应用，未带 `-p` 时均以 `LBR-CLI-002`/128 拒绝）。回归：`cli::tests::declined_interactive_table_omits_checkout_patch`、`cli::tests::declined_interactive_table_omits_checkout_auto_advance`、`checkout_test::checkout_patch_mode`、`checkout_test::checkout_patch_rejects_branch_creation`、`checkout_test::checkout_patch_auto_advance_behavior`、`checkout_test::checkout_auto_advance_requires_patch`、`checkout_test::checkout_patch_hunk_context`、`checkout_test::checkout_patch_selected_hunk_preserves_other`、`checkout_test::checkout_patch_context_requires_patch`、`compat_declined_interactive_flags`。`--overlay` 由后续 CSR-03 承接。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

## Issue #477 notes

裸 --detach 在当前 HEAD 处分离

## 显式换行比较（#1062）

分支检出的干净度预检使用显式 `text`/`eol` clean 比较，等价 CRLF/LF 内容不会造成假脏拒绝。工作区写回同时应用共享 smudge 转换（`text`/`eol` 属性及 `core.autocrlf`/`core.eol`，二进制内容保持原样），也不削弱真实编辑的保护。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

调用现有共享状态入口并消费 `worktree_conversion` 的显式策略；保留原始快照/物化 API，未将其它命令的 raw blob 读取批量改成 clean。属性版本变化及读取失败不得复用旧的 clean 结论。回归位于既有 `command_test` 对应模块的 `i1062_` 用例（am 为 `worktree_isolation_test`）。


**`clone --separate-git-dir` 指针布局（2026-11-20，CL-28）：** `.libra` 为 `gitdir:` 指针文件时，`src/cli.rs::command_preflight` 在分发前以 `LBR-UNSUPPORTED-001` 默认拒绝本命令，因此不会写错目录；放行名单与逐变体判定见 `docs/development/commands/_compatibility.md` 的「指针布局：命令放行清单」。

`checkout -b` 的单一起点解析支持 `A...B`/`A...`：取唯一最佳 merge-base，0 或多个则 fail-closed。

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes.

## Issue #671（I671-01 / I671-02）：同名 unborn orphan 重建

same-name unborn orphan with -f clears the index.
same-name unborn orphan without -f clears the index.

在 `src/command/switch.rs::switch_to_orphan_branch` 中，当调用方为 `NavigationCommand::Checkout` 且 `previous_branch == Some(new_branch_name)`、`previous_commit.is_none()` 时，允许同名 unborn orphan 重建（无论是否传 `-f`）：先通过 `symlink_metadata` 拒绝符号链接 index（不跟随、不替换），再将空 `Index::new()` 经同目录唯一临时文件读入字节并调用 `crate::utils::atomic_write::write_atomic(&index_path, &bytes, true)` 原子替换索引，成功后调用 `switch_head_to_unborn_branch`。`src/utils/atomic_write.rs` 在 debug 构建且 `LIBRA_TEST=1` 时提供 `LIBRA_TEST_ATOMIC_WRITE_FAIL=pre-replace|post-replace` 故障注入缝；`switch --orphan <same>` 与已提交同名分支继续返回 `LBR-CONFLICT-002`（exit 128）；普通新名称 `checkout --orphan <new-name>` 继续保留原索引。

## 默认 `overlay` 语义与冲突诊断（CSR-03 / #702）

`CheckoutArgs` 注册 `--overlay` 与 `--no-overlay`（clap `overrides_with` 双向最后者生效）：路径检出（`restore_checkout_paths`）默认传 `overlay = !args.no_overlay`（对齐 Git 默认 overlay，保留源树缺失的已跟踪路径；`--no-overlay` 从工作树与索引删除）。`-p --overlay` 在 `run_checkout` 中以 `LBR-CLI-002` 及 Git 诊断 `options '-p' and '--overlay' cannot be used together` 拒绝；分支切换路径携带 `--overlay` 或 `--no-overlay` 均以 `LBR-CLI-002`（`'--[no]-overlay' cannot be used with switching branches`）拒绝且不修改仓库状态。回归：`checkout_test::checkout_overlay_default_and_toggle` 与 `checkout_test::checkout_overlay_rejections`（AC1–AC8）。

## 冲突选边 `--ours` / `--theirs`（CSR-04 / #703）

`CheckoutArgs` 注册 `--ours`（`-2`）与 `--theirs`（`-3`）（clap 互斥），并在 `index_matches_path` 中纳入冲突阶段 `1..=3`；`restore_checkout_paths` 将 `ours`/`theirs` 与 `overlay = !args.no_overlay` 转发给 `restore::execute_to_output` 复用 `restore_conflict_stage`，支持 `--theirs --no-overlay` 删除无 stage 3 的修改/删除冲突工作区文件且保持索引未合并。与 `<tree-ish>`、`-b`、`-B`、`--orphan`、`--detach`、`-p` 或分支切换联用时均以 `LBR-CLI-002` 拒绝且不修改仓库状态。回归：`checkout_test::checkout_ours_theirs_write_stage`、`checkout_test::checkout_ours_theirs_rejections`（AC1–AC7）。

## `--no-overlay <tag>` 源树解析（CSR-05 / #704）

`restore::resolve_source_commit` 与 `resolve_target_blobs` 在分支名与对象前缀搜索未命中时回退至 `util::get_commit_base_typed`（并在需要时经 `peel_object_to_type_typed` / `util::resolve_tree_ish_typed` 剥离附注 tag），使 `checkout --no-overlay <tag> [--] <pathspec>`（轻量 tag 与附注 tag、带或不带 `--`）都能把 tag 剥离到目标提交/源树并按 no-overlay 语义恢复匹配路径、同时从工作树与索引移除源树缺失的已跟踪路径；未知 tag 仍以 `LBR-CLI-003` 拒绝且不修改仓库状态。回归：`checkout_test::no_overlay_tag_source`、`checkout_test::no_overlay_invalid_tag_rejected`（AC1–AC5）。

## `.` 路径消歧与 `--[no-]progress`（CSR-06 / #705）

`CheckoutArgs` 新增局部 `--progress`（`num_args = 0..=1, require_equals = true, default_missing_value = "text"`，与 `--no-progress` 互为 `overrides_with`，同时避免吞掉位置参数 `.` 且与根全局 `--progress` 兼容）；`index_matches_path` 改用共享 `PathspecSet::from_workdir_with_default_icase`（包含 `is_full_tree_match()` 与冲突阶段 `0..=3`），使仓库根目录与子目录中的 `.` 都按路径模式恢复并保留未跟踪文件，不误入分支切换。回归：`checkout_test::restore_deleted_with_untracked_present`（AC1–AC5）。

## `--detach` 与 `-b`/`-B`/`--orphan` 互斥（CSR-07 / #706）

`run_checkout` 在任何状态改动前拒绝 `--detach` 与 `-b`/`-B`/`--orphan` 联用（`LBR-CLI-002`，`'--detach' cannot be used with '-b/-B/--orphan'`），单独 `checkout --detach [<target>]` 保持不变。回归：`checkout_test::detach_incompatible_with_branch_create`（AC1–AC4）。

## 分支切换追踪状态输出、状态文案对齐与抑制（CSR-08 / CSR-28 / #707）

`status::output::render_upstream_human` 改为 `pub(crate)` 并将落后行对齐 Git（补 `, and can be fast-forwarded.`）、分叉提示改为 `if you want to integrate the remote branch with yours`，同时在 `status::output::render_human_status` 的追踪段后补空行以与 `git status` 分段对齐；`status::format_branch_tracking_status` 复用 `resolve_upstream_info` 与 `render_upstream_human` 并在失败时优雅降级为 `None`。`checkout` 切换已有分支（`action == "switch"`）时将 `Switched to branch '<name>'` 输出到 `stderr`、将追踪段输出到 `stdout`（含 `remote = .` 本地上游）；`--detach`、`--quiet` 不输出追踪段，`--json` 通过 `#[serde(skip)]` 保持单对象 JSON，上游引用缺失（`refs/heads/gone`）不阻塞切换。回归：`checkout_test::checkout_prints_tracking_status`、`checkout_test::checkout_tracking_status_suppression_and_json`、`status_test::test_status_branch_counts_behind_and_diverged`。

## `--pathspec-from-file`、标准输入 `-` 与 `--pathspec-file-nul`（CSR-09 / CSR-33 / CSR-24 / #708）

`CheckoutArgs` 注册 `--pathspec-from-file=<file>` 与 `--pathspec-file-nul`；`restore::read_restore_pathspec_file` 提升为 `pub(crate)` 由 `checkout` 直接复用（不新增第二套文件或标准输入读取器），流式读取统一受 `MAX_PATHSPEC_FILE_BYTES`（16 MiB / 16,777,216 字节）与 `MAX_PATHSPEC_ENTRIES`（100,000 条）上限约束，超限在修改仓库前以 `RestoreError::PathspecFileRead`（`LBR-IO-001`）fail-closed。空输入（如 `--pathspec-from-file=-` 空 stdin）按 Git 退出 0 且不改动仓库；单独 `--pathspec-file-nul` 与 `--pathspec-from-file` 联用 `--detach`/`-p`/位置 pathspec/`-b`/`-B`/`--orphan` 均以 `LBR-CLI-002` 与 Git 诊断拒绝且不改动状态。回归：`checkout_test::pathspec_from_file_reads_lines`、`checkout_test::pathspec_from_file_incompatible_options_rejected`、`checkout_test::pathspec_from_stdin`、`checkout_test::pathspec_file_nul`。

## `--track=direct|inherit`、`--no-track`、`branch.autoSetupMerge` 与裸 `--track`（CSR-10 / CSR-10a / #709）

`CheckoutArgs.track` 升级为 `Option<branch::BranchTrackMode>`（复用 `branch::parse_track_mode`，`num_args = 0..=1, require_equals = true, default_missing_value = "direct"`，与新增 `--no-track` 互覆盖）；`branch.rs` 新增共享 `pub(crate)` 规划与持久化入口 `plan_checkout_branch_tracking`、`apply_planned_branch_upstream`、`resolve_remote_tracking_for_checkout`，统一处理 `--track=direct`、`--track=inherit`、`--no-track`、裸 `--track` 与 `branch.autoSetupMerge`（`true`/`always`/`inherit`/`false`/`simple`），非法 `--track=<bad>` 以 `LBR-CLI-002` 拒绝；无 `-b`/`-B` 的 `checkout --track <remote>/<branch>` 自动推导本地分支名并创建追踪分支。回归：`checkout_test::track_inherit_and_auto_setup_merge`、`checkout_test::bare_track_matches_direct`。

## 非法组合与 path 冲突的 fail-closed 诊断（I1268-01 / #1268）

`run_checkout` 在 orphan HEAD 切换前拒绝显式 `--orphan` + `-t`/`--track`，统一使用 Git 文案 `'--orphan' cannot be used with '-t'`；普通位置 path 完成消歧与合并后、进入 path restore 前，依次检查 `--detach`、显式 `--track`、`-b`/`-B`/`--orphan` 冲突，分别输出 `git checkout: --detach does not take a path argument '<path>'`、`'--track' cannot be used with updating paths`、`Cannot update paths and switch to branch '<name>' at the same time.`。这些检查使用 `LBR-CLI-002`、退出 128，并在任何 HEAD/ref/index/worktree 写入前返回；patch、`--pathspec-from-file` 与 `--ours`/`--theirs` 既有诊断路径不变。`-b`/`-B` 在共享 start-point resolver 边界增加仅适用于分支创建/重置的包装，将非 commit 起点映射为 `LBR-CLI-003` 的 `'<start>' is not a commit and a branch '<name>' cannot be created from it`，不改变 CSR-15 orphan start-point 语义。回归：`i1268_detach_rejects_paths_without_mutation`、`i1268_orphan_rejects_tracking_without_mutation`、`i1268_branch_path_conflicts_match_git_without_mutation`、`i1268_branch_create_rejects_non_commit_start_without_mutation`；每例断言退出码、空 stdout、精确 human/JSON 诊断、请求分支不存在，以及 worktree/index/refs/HEAD/reflog/config 全状态不变。

## CSR-11..CSR-22 / CSR-29 / CSR-15a / CSR-30（2026-12-04）

- **逐组件符号链接不跟随与 `--force` D/F 恢复（CSR-11 / CSR-13 / CSR-29 / CSR-14 / CSR-20 / CSR-30）**：`restore::remove_worktree_path_nofollow` 使用 pinned `beneath::open_root`/`open_beneath`/`lstat_beneath`/`unlinkat` 对删除路径做逐组件无跟随检查（绝不经前导符号链接删除外部文件）；`restore::prepare_worktree_ancestors_for_write` 在 `--force` 下仅 unlink 挡路普通文件或前导目录符号链接（不触碰链接目标）并重建真实目录，非 `--force` 绝不穿过前导符号链接写入；`preflight_worktree_directory_transitions` 与 `restore_worktree_tracked` 保持非空 submodule gitlink 保护，允许普通模式在目录内全部条目皆为计划删除时用目标文件替换非空目录（如 `destdir/`），目录内含未跟踪文件时以 `LBR-CONFLICT-002` 拒绝、`--force` 下清理后替换；普通 `checkout HEAD` 为保留工作区与当前分支的 no-op、`checkout --force HEAD` 恢复被替换的目录与本地改动并保持分支附着。
- **`checkout -m`/`--merge` 合并切换（CSR-12）**：`CheckoutArgs` 新增 `-m`/`--merge`（与 `-f`/`--force` 互斥 `LBR-CLI-002`），复用 `merge::merge_checkout_bytes` 对当前 `HEAD`/本地修改/目标树执行三方合并；无冲突直接保留合并结果，冲突时切换 `HEAD`、写冲突标记并在索引记录 stage 1/2/3（随后 `checkout -f <branch>` 清回 stage 0）；经 `WorktreeRestoreSnapshot` 在写入失败（含 debug 注入点 `LIBRA_TEST_CHECKOUT_MERGE_FAIL_AFTER_INDEX=1` → `LBR-IO-002`）时完整回滚。
- **`checkout --orphan <new-branch> [<start-point>]` 与 dirty 保护/回滚（CSR-15 / CSR-15a）**：移除对 `--orphan <start-point>` 的拒绝；未知 `<start-point>` 返回 `LBR-CLI-003`；与当前 `HEAD` 做 2-way 覆盖检查（已暂存/未暂存/未跟踪冲突以 `LBR-CONFLICT-002` 拒绝并列出冲突路径）；经 `WorktreeRestoreSnapshot` 回滚写入中途失败（含 `LIBRA_TEST_CHECKOUT_ORPHAN_FAIL_AFTER_INDEX=1` → `LBR-IO-002`），成功后设置 unborn `HEAD`（首次 `commit` 生成无父提交的 root commit）。
- **unborn orphan 分支上的 `checkout -b`（CSR-16）**：在无提交的 unborn `HEAD` 上不带 `<start-point>` 执行 `checkout -b <new>` 时直接把 unborn `HEAD` 改指向 `<new>`，保留索引与工作区且不留原分支引用。
- **全远端 DWIM 与多远端歧义不回退 pathspec（CSR-17 / CSR-19）**：`disambiguate_path_argument` 先于 `index_matches_path` 调用 `switch::resolve_checkout_dwim_remote`，多远端匹配直接以 `LBR-CONFLICT-002` 报告 `'<name>' matched multiple (<N>) remote tracking branches`（不再回退为 pathspec，`checkout -- <name>` 仍可显式恢复文件）；唯一远端匹配或经 `checkout.defaultRemote` 消歧选中时，直接按本地远程跟踪引用建分支并设置上游，不再执行 `pull`（`--json` 恒 `pulled: false` 并填充 `tracking.remote`）。
- **2-way 预检保留可合并改动（CSR-18）**：`switch::ensure_switch_clean_or_force_with_plan` 对跨提交切换执行 Git 2-way merge 预检，在 `checkout -B <branch> <start-point>` 等场景保留目标树未触及的已暂存/未暂存改动（冲突时 `LBR-CONFLICT-002` 拒绝并保持仓库状态不变）。


## Wave AC（2026-12-06，`CSR2-04` / `CSR2-11` / `CSR2-12` / `CFP-05`）

- `CSR2-04`：`checkout -p`/`--patch` 旁路远端跟踪 DWIM。
- `CFP-05`：多远端 DWIM 歧义遵循 `advice.checkoutAmbiguousRemoteBranchName` 并输出 `hint:` 提示。
- `CSR2-11`：同提交 `checkout -B`/`--detach`/`-b` 保留暂存与工作区改动。
- `CSR2-12`：unborn `HEAD` 下索引匹配 `<start-point>` 时允许 `checkout -b/-B <new> <start-point>`。

## Wave AD（2026-12-06，`RBT-04` / `RBT-08` / `CSR2-13`）

- `RBT-04`（`#556`）：支持非 `refs/heads/*` 符号 `HEAD` 与检出（`TC-0347`）。
- `RBT-08`（`#685`）：`-b`/`-B`/`--orphan` 即使上一个分支已删除仍展开 `@{-1}`。
- `CSR2-13`（`#724`）：支持自定义 `remote.<name>.fetch` DWIM refspec 与 `checkout <branch> --` 显式分隔（新增隐藏标记 `has_double_dash`）。
## Wave AF（2026-12-07，`CSR2-03` / `CSR2-06` / `CSR2-07` / `CSR2-08`）

- 修复未出生 `checkout --detach` D/F 冲突（`TC-0322`）与 `checkout --orphan` 分支列表（`TC-1787`）。
- 接入 `crates/libra-core/src/internal/filter_process.rs` 长驻 `filter-process` 协议，并落地并行 checkout worker 与 `GIT_TRACE2_EVENT` `["git", "checkout--worker"]` 事件追踪。
