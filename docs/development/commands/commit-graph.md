# `libra commit-graph` 开发设计

## 命令实现目标

`libra commit-graph`（Wave AH `CSR2-02` / `#671`，关闭 `DEFER-I1052-10` 与 `DEFER-I671-03`）暴露与 Git `git commit-graph` 对齐的顶层命令，复用 `maintenance` 内部的 `CGPH` v1 构建器与双后端引用遍历能力，支持单文件与 split 链写出及严格 fail-closed 完整性校验。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`write`（`--reachable`、`--stdin-packs`、`--stdin-commits`、`--append`、`--split[=merge|no-merge|replace]`、`--object-dir`、`--[no-]progress`、`--[no-]changed-paths`、`--max-commits`、`--size-multiple`、`--expire-time`、`--input`）与 `verify`（`--shallow`、`--object-dir`、`--[no-]progress`）；SHA-1 与 SHA-256 `CGPH` v1 读写及校验；`O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK` 常规文件读取防符号链接；`MaintenanceLock::shared` 维护锁协同；原子临时文件落盘；以及 `--json`/`--machine` 结构化输出。
- 差异与限制：BLAKE3 仓库因 `CGPH` v1 标准不含 BLAKE3 哈希版本标识而干净跳过（退出 `0`、`skipped: true`）；changed-path Bloom 过滤器与过期层清理参数为 Git 兼容接受项，当前主要校验并写出标准 `OIDF`/`OIDL`/`CDAT`/`EDGE`/`BASE` chunk。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::CommitGraph(command::commit_graph::CommitGraphArgs)`，列入根帮助 `Maintenance And Plumbing` 分组，由 `src/command/mod.rs` 导出 `pub mod commit_graph;`。
- 源码分层：
  - 主入口：`src/command/commit_graph.rs`（`COMMIT_GRAPH_EXAMPLES`、`CommitGraphArgs`、`CommitGraphSubcommand`、`CommitGraphWriteArgs`、`CommitGraphVerifyArgs`、`execute`、`execute_safe`）。
  - 共享编码与引用列举：复用 `src/command/maintenance.rs` 中的 `pub(crate)` 辅助函数 `build_commit_graph`、`compute_generations`、`list_repo_refs_dual_backend`。
- 执行路径：
  - `write` 解析 `--object-dir`（默认 `.libra/objects`，校验非符号链接真实目录），按输入源（`--reachable`/`--stdin-packs`/`--stdin-commits`/`--append`/`--input`）在有界内存预算下收集提交闭包，计算代际号并原子写出 `<object-dir>/info/commit-graph` 或 `<object-dir>/info/commit-graphs/commit-graph-chain` + 对应 `.graph` 层。
  - `verify` 使用 `open_regular_nofollow` 读取文件/链，校验头魔数、版本、哈希种类、chunk 表边界、尾部摘要、OID 有序性、父索引与代际号，非 `--shallow` 时进一步比对对象库中的实际提交树与父列表。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::CommitGraph"] --> B["CLI 层<br/>src/command/commit_graph.rs"]
    B --> C["write: 收集提交闭包 + MaintenanceLock::shared"]
    B --> D["verify: nofollow 读取 + CGPH v1 校验"]
    C --> E["maintenance::build_commit_graph + write_atomic"]
    D --> F["结构/校验和检查 + 可选对象库比对"]
```

- 副作用边界：`write` 仅更新 `<object-dir>/info/commit-graph` 或 `<object-dir>/info/commit-graphs/`，不修改引用或对象库本身；`verify` 严格只读。

## 实现历史

- 2026-12-08 Wave AH（`CSR2-02` / `#671`）：新增顶层 `libra commit-graph` 命令（关闭 `DEFER-I1052-10`），同步关闭 `t4151`/`t3200` 6 条 orphan-checkout 序列回归（`DEFER-I671-03`），并在 SQLite 与 pure-Redb 双后端新增 `tests/command/commit_graph_test.rs`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/commit-graph.md`、`docs/commands/zh-CN/commit-graph.md`。
- Synopsis：`libra commit-graph <write|verify> [OPTIONS]`。
- 公开参数：`write`（`--reachable`、`--stdin-packs`、`--stdin-commits`、`--append`、`--split[=<STRATEGY>]`、`--object-dir <DIR>`、`--progress[=<MODE>]`、`--no-progress`、`--changed-paths`、`--no-changed-paths`、`--max-commits <N>`、`--size-multiple <N>`、`--expire-time <TIME>`、`--input <MODE>`）、`verify`（`--shallow`、`--object-dir <DIR>`、`--progress[=<MODE>]`、`--no-progress`）及全局 `--json` / `--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | `BIDX`/`BDAT` changed-path Bloom 过滤器块生成与历史过期 split 层自动 GC 回收 | 保持 `partial` tier；`--[no-]changed-paths`、`--max-commits`、`--size-multiple`、`--expire-time` 已作为 Git 兼容选项接受。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)。
- 任何行为变更都要先核对 `src/command/commit_graph.rs` 与 `src/command/maintenance.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}commit-graph.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/commit_graph_test.rs`。
