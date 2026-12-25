# `libra prune`

## 命令实现目标

`libra prune` 清理不可达的 loose objects，并提供只读 dry-run、verbose、过期时间和附加 root 参数。它只处理 loose objects，不删除 pack 中的对象。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 独立 `prune` 默认选择所有不可达 loose objects；`gc` 仍使用 `gc.pruneExpire` 的两周默认值。
- `-n` / `--dry-run` 只报告候选对象，不删除对象，也不通过 schema migration 改变存储。
- 实际删除在 exclusive maintenance lock 内重新计算可达性、过期条件和 live traces；仍在使用的对象会保留并报告。

## 设计方案

入口为 `src/command/prune.rs::execute_safe`。dry-run 通过只读对象存储解析附加 heads 并生成计划；实际删除由 `gc::apply_prune_plan` 在维护锁内重新验证后执行。

可达性 roots 包括 refs、reflogs、所有 worktree 的 index、进行中的 operation state、有效 resolve-undo 记录和命令行附加 heads。对象选择同时遵守 alternates 借入对象保护与 shallow boundary。

输出和错误继续使用 `OutputConfig`、`emit_json_data`、`CliError` 与稳定错误码；结构化输出包含对象 ID、类型、dry-run、verbose、expire 和 heads。

## 实现历史

- Issue #1278 将独立 `prune` 接入公开 CLI，并复用 GC 的可达性与安全删除实现。
- 旧 `docs/development/internal/prune.md` 仅保留未公开实现的历史设计，不再描述当前公开状态。

## 当前状态

公开参数为 `-n` / `--dry-run`、`-v` / `--verbose`、`--expire <TIME>` 和 `[HEAD]...`；支持全局 quiet、progress 和 JSON/machine 输出。用户行为契约见 `docs/commands/prune.md`。

## 还未实现的功能

- 不替代 `prune-packed`，也不删除 packed objects。
- 上游 Git 场景和完整发布验收仍以仓库验收记录为准；本地 focused 覆盖不等同于完整 Issue 关闭。
