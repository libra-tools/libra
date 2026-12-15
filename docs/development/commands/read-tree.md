# read-tree 命令开发设计

## 命令实现目标

`libra read-tree` 把单个 tree-ish 解析后读入 `.libra/index`（或 `--index-file`），支持默认替换、单树 `-m`/`--merge`、`--reset`、`--prefix=<prefix>`、受控工作树物化 `-u` 及零写入干跑 `-n`/`--dry-run`，作为 `write-tree` 的底层逆操作。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：
  - `read-tree <tree-ish>`（tree id / commit / ref / tag / `HEAD` 及 `^{tree}`/`^{commit}` 等共享 revision 语法）、`--index-file <PATH>`、`--json`/`--machine`/`--quiet`。
  - `-m`/`--merge`（issues/490 SW-04，issues/543 RT-02）：不带 `-u` 时经 `index_ext::update_preserving_flags` 合并并保留扩展位与未提及条目；带 `-u` 时拒绝未合并索引、已脏跟踪条目与未跟踪碰撞并物化工作树。
  - `--reset`（issues/543 RT-01）：以目标 tree 重建 stage-0（清除未合并 stage 1–3 与 `intent-to-add`，保留目标 tree 中仍存在的 `skip-worktree` 位）。
  - `-u`（issues/543 RT-02）：配合 `--reset`/`-m`/`--prefix` 执行受控工作树物化；严格经 `beneath` 句柄限定在当前 worktree scope，仅遍历 `old_index ∪ target_index` 变更路径集（不扫描全工作树），首写前校验 `--index-file` 可写性/符号链接 preserve-target 权限及 `160000` gitlink 策略（未变更 no-op，新增/移除/替换原子拒绝），首写前对实际磁盘节点（含被替换目录子树）及旧索引做快照并在写入或保存失败时尽力回滚并报告未恢复路径/残留/修复指引。
  - `-n`/`--dry-run`（issues/543 RT-03）：在 `src/cli.rs` 将 `ReadTreeArgs { dry_run: true, .. }` 路由为 `CommandScope::ReadOnly`、`upgrade_schema = false`（跳过 SQLite 自动迁移与 pending object-index repair queue）及不阻塞 reset-recovery；`read_tree.rs` 跳过 `ScopeLease` 与所有写入，返回一致成功/拒绝状态并在 JSON/machine 中输出 `{tree, entries, dry_run: true}`。
  - `--prefix=<PREFIX>`（issues/543 RT-04）：经 `tree_plumbing::normalize_read_tree_prefix` 与 `read_tree_into_index_with_prefix` 复用单一 `collect_tree_leaves` 展平逻辑，支持 `sub/` 与 `sub`，保留前缀外既有索引条目，拒绝 `/` 开头、`..` 逃逸、未合并索引与任何精确或文件/目录重叠；不带 `-u` 时不动工作树，带 `-u` 时仅物化新增前缀条目并拒绝未跟踪碰撞。
- 延后项：多树 `read-tree -m <tree1> <tree2> [<tree3>]`（DEFER-RT-02）与 `160000` gitlink/submodule 工作树内容物化（DEFER-RT-07）。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::ReadTree` → `command::read_tree::execute_safe`；`dry_run: true` 在 `command_scope` / `command_preflight` / `command_blocked_by_reset_recovery` 均走只读无迁移路径。
- 源码分层：
  - `src/command/read_tree.rs`：`ReadTreeArgs`、`execute`/`execute_safe`、`ReadTreeOutput`、四阶段受控工作树更新（预检与计划 `build_worktree_update_plan` → 实际磁盘/子树快照 `capture_worktree_rollback_state` → `beneath` + `worktree_blob` 物化 `apply_worktree_plan` → 原子索引发布 `save_target_index` 与失败回滚 `rollback_worktree` / `restore_index_snapshot`）。
  - `crates/libra-core/src/internal/tree_plumbing.rs`：`read_tree_into_index`、`merge_tree_into_index`、`normalize_read_tree_prefix`、`read_tree_into_index_with_prefix`（全部共用 `collect_tree_leaves` 单一树展平源）。
- 底层操作对象：对象库（只读 tree/blob）、`.libra/index`（经 `index_tx::publish` 原子发布并递增 epoch）或 `--index-file`（同目录临时文件保留原目标权限原子重命名，保持符号链接本身不变）、当前 worktree（仅 `-u` 且非 `-n` 时经 `beneath` 写入）。
- 输出与错误契约：默认文本与纯 `--quiet` 成功静默；`--json`/`--machine` 输出 `{ok: true, command: "read-tree", data: {tree, entries[, dry_run: true]}}`；无新增稳定错误码。

## 实现历史

- 2026-06-30（GGT-05，`grit-gap.md` 阶段 2）：与 `write-tree`、`tree_plumbing` 一同新增基础单树索引替换。
- 2026-11（SW-04，`issues/490.md`）：新增 `-m`/`--merge` 扩展位保留。
- 2026-12-01（RT-01，`issues/543.md`）：新增单树 `--reset` 与 `--index-file` 前置校验。
- 2026-12-02（RT-02/RT-03/RT-04，`issues/543.md`）：新增受控 `-u` 工作树更新与故障回滚、`-n` 只读零写 dry-run 与单树 `--prefix=<prefix>` 前缀读取。

## 当前状态

- 公开状态：已公开（`Commands::ReadTree`）。
- Synopsis：`libra read-tree [--index-file <PATH>] [-n | --dry-run] [-u] [-m | --reset | --prefix=<PREFIX>] <tree-ish>`。
- 测试：`tests/command/read_tree_test.rs`（基础 6 项 + `rt01_*` 8 项 + `rt02_*` 42 项 + `rt03_*` 15 项 + `rt04_*` 16 项 + `read_tree_routes_index_publish`）、`src/cli.rs` `read_tree_dry_run_routes_to_read_only_without_schema_upgrade`、`tree_plumbing::tests::normalize_read_tree_prefix_valid_and_invalid`。
- 用户文档：`docs/commands/read-tree.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 多树 `read-tree -m` 合并（DEFER-RT-02） | 延后；当前仅接受单个 `<tree-ish>` |
| 兼容差异项 | `160000` gitlink/submodule 工作树物化（DEFER-RT-07） | `-u` 下未变更 `160000` 为 no-op，新增/移除/替换首写前原子拒绝 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- tree→index 展平逻辑只允许存在于 `crates/libra-core/src/internal/tree_plumbing.rs`（共用 `collect_tree_leaves`）。
- `-n` dry-run 必须始终维持 `CommandScope::ReadOnly` + `upgrade_schema = false` + 零写入契约。
- 2026-12-06（Wave AE `PLM-07` / `#543`，关闭 `DEFER-RT-01..03/06`）：新增 `--empty` 清空索引与 `-m [-u]` 两路/三路多树合并（含 stage 1–3 冲突写入）。
