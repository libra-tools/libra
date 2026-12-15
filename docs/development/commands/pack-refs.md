# `libra pack-refs` 开发设计

## 命令实现目标

`libra pack-refs`（Wave AF `CSR2-03` / `#676`）提供与 Git `git pack-refs` 对齐的顶层引用打包命令，将 `.libra/refs/` 下的松散引用原子合并到 `.libra/packed-refs`，并与 `libra maintenance run --task pack-refs` 共享维护锁和打包边界。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`--all` / `--no-all`（隐藏）、`--prune`（默认）/ `--no-prune`、`--auto` / `--no-auto`（隐藏）、可重复 `--include <pattern>` 与 `--exclude <pattern>`、通过 `.libra/packed-refs.lock` 原子写盘、保留符号引用与数据库内引用、人类模式静默 stdout 退出 0，以及 Libra 扩展的 `--json` / `--machine` 摘要输出。
- 差异与限制：Libra 的权威引用存于 SQLite / Redb 数据库，松散引用文件仅在存在兼容/外部写入文件时参与打包和清理；不包含 Git reftable 压缩细节。

## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands::PackRefs`，并由 `src/command/mod.rs` 导出 `pub mod pack_refs;`。
- 源码分层：
  - 主入口：`src/command/pack_refs.rs`（`PACK_REFS_EXAMPLES`、`PackRefsArgs`、`PackRefsOutput`、`execute`、`execute_safe`）。
  - 锁协同：复用 `crate::command::maintenance::MaintenanceLock::shared` 防止与独占维护任务冲突。
- 执行路径：`execute_safe` 解析共享存储目录后获取 `MaintenanceLock::shared`，扫描并过滤 `.libra/refs/` 下的松散非符号引用，经 `.libra/packed-refs.lock` 原子写出 `.libra/packed-refs`（含 `# pack-refs with: peeled fully-peeled sorted` 头），在启用 `prune` 时删除已打包的松散文件并清理空父目录，最后在 `--json` / `--machine` 模式下通过 `emit_json_data("pack-refs", ...)` 输出 `{ packed_refs_path, refs_packed, loose_pruned, all, prune }`。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::PackRefs"] --> B["源码分层<br/>src/command/pack_refs.rs"]
    B --> C["参数模型<br/>PackRefsArgs"]
    C --> D["MaintenanceLock::shared"]
    D --> E["过滤松散引用 + 原子写 packed-refs.lock"]
    E --> F["可选 prune + emit_json_data"]
```

- 副作用边界：仅更新 `.libra/packed-refs` 并按 `--prune` 清理已打包的松散引用文件，不修改 SQLite/Redb 数据库内引用或符号引用。

## 实现历史

- 2026-12-07 Wave AF（`CSR2-03` / `#676`）：新增顶层 `libra pack-refs` 命令及 SQLite + pure-Redb 双后端集成测试 `tests/command/pack_refs_test.rs`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/pack-refs.md`、`docs/commands/zh-CN/pack-refs.md`。
- Synopsis：`libra pack-refs [OPTIONS]`。
- 公开参数：`--all`、`--prune`、`--no-prune`、`--auto`、`--include <pattern>`、`--exclude <pattern>`（以及隐藏的 `--no-all`、`--no-auto` 和全局 `--json` / `--machine`）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | Git reftable 底层压缩与多工作树跨进程细粒度 ref 事务锁 | 保持 `partial` tier；当前依托 `MaintenanceLock::shared` 与 `.libra/packed-refs.lock` 保证原子性。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)。
- 任何行为变更都要先核对 `src/command/pack_refs.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}pack-refs.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/pack_refs_test.rs`。
