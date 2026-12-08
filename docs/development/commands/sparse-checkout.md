# `libra sparse-checkout` 开发设计

## 命令实现目标

`libra sparse-checkout`（Wave AH `CSR2-01` / `#551` 与 `CFP-17` / `#756`，正式重开并取代历史 D10 拒绝项）提供与 Git `git sparse-checkout` 对齐的工作树稀疏检出管理命令，并在 `checkout`、`switch`、`reset`、`restore`、`merge`、`add`、`mv`、`rm` 与 `clone --sparse` 全链路中保持一致的 `skip-worktree` 与规则物化语义。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`init`、`set`、`add`、`list`、`reapply`、`disable`、`check-rules` 全部 7 个子命令；cone（`core.sparseCheckoutCone=true`）与 non-cone gitignore 风格规则引擎（持久化于 `<worktree-gitdir>/info/sparse-checkout`）；`--[no-]cone`、`--[no-]sparse-index`、`--[no-]skip-checks`、`--stdin`、`--rules-file`、`-z`；`index_tx` 原子发布 `skip-worktree` 位；脏文件/未跟踪文件保护；`merge` 冲突条目无视 cone 强制物化；`mv --sparse` / `rm --sparse` / `add --sparse` 越界拒绝与放行；`checkout`/`switch`/`reset`/`restore`/`merge` 稀疏检出与部分克隆惰性预取（含 `GIT_TRACE2_PERF` `promisor`/`fetch_count`）；以及 `--json`/`--machine` 结构化输出。
- 差异与限制：工作树元数据路径位于 `.libra/info/sparse-checkout`（而非 `.git/info/sparse-checkout`）；`index.sparse=true` 持久化配置但不改变磁盘索引 v3 扁平条目编码（完整 sparse directory tree entries 索引格式压缩暂延后）。

## 设计方案

- 入口与分发：移除 `src/cli.rs::DECLINED_TOP_LEVEL_COMMANDS` 中的 `"sparse-checkout"` 拒绝项，注册可见 `Commands::SparseCheckout(command::sparse_checkout::SparseCheckoutArgs)`，并在 `src/command/mod.rs` 导出 `pub mod sparse_checkout;`。
- 源码分层：
  - 核心规则引擎：`crates/libra-core/src/internal/sparse_checkout.rs`（`SparseCheckoutMode`、`SparseCheckoutRules`、`read_config`、`read_rules_file`、`write_rules_file`、`sparse_checkout_file_path`），供 SQLite 与 pure-Redb 双后端所有命令共享。
  - CLI 入口：`src/command/sparse_checkout.rs`（`SPARSE_CHECKOUT_EXAMPLES`、`SparseCheckoutArgs`、`SparseCheckoutSubcommand`、`execute`、`execute_safe`）。
  - 跨命令协同：`src/command/{restore,checkout,switch,reset,merge,add,mv,remove,clone}.rs` 与 `src/cli.rs`（解除 `checkout`/`switch`/`reset`/`restore` 稀疏守卫，改为按活跃规则物化并保留 `skip-worktree`）。
- 执行路径：`execute_safe` 校验仓库上下文并按子命令更新 `ConfigKv`（`core.sparseCheckout` / `core.sparseCheckoutCone` / `index.sparse`）与 `.libra/info/sparse-checkout`，遍历索引条目计算 cone/non-cone 归属，物化进入范围且缺失的 clean 文件、裁剪移出范围的 clean 文件（跳过脏文件并记入 `skipped_dirty`），经 `index_tx::publish` 原子落盘更新后的 `skip-worktree` 索引位。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::SparseCheckout"] --> B["CLI 层<br/>src/command/sparse_checkout.rs"]
    B --> C["共享规则引擎<br/>crates/libra-core/src/internal/sparse_checkout.rs"]
    C --> D["ConfigKv + .libra/info/sparse-checkout"]
    D --> E["工作树安全物化/裁剪（跳过脏文件）"]
    E --> F["index_tx::publish 更新 skip-worktree"]
```

- 副作用边界：仅修改当前工作树的稀疏配置、`.libra/info/sparse-checkout`、索引 `skip-worktree` 位和未修改的已跟踪工作树文件；绝不覆盖脏文件或未跟踪文件；`check-rules` 与 `list` 保持严格只读。

## 实现历史

- 2026-09-20（`issues/490` `SW-01..07`）：落地索引 v3 `CE_SKIP_WORKTREE` 位、`update-index --skip-worktree` 与 `add --sparse`。
- 2026-11-21（`CL-16`）：交付 `clone --sparse` cone 初始物化。
- 2026-12-01（`issues/551` `SC-01`/`SC-05`）：曾以 D10 在 `DECLINED_TOP_LEVEL_COMMANDS` 显式拒绝 `sparse-checkout`。
- 2026-12-08 Wave AH（`CSR2-01` / `#551` + `CFP-17` / `#756`）：重开并交付完整 `libra sparse-checkout` 命令、共享 cone/non-cone 规则引擎、`mv --sparse`/`rm --sparse`/`add` 规则强制执行、`checkout`/`switch`/`reset`/`restore`/`merge` 稀疏感知物化及部分克隆合并支持（`tests/command/sparse_checkout_test.rs` + `add_test`/`mv_test`/`remove_test`/`clone_test`/`merge_test` 双后端覆盖）。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/sparse-checkout.md`、`docs/commands/zh-CN/sparse-checkout.md`。
- Synopsis：`libra sparse-checkout <init|set|add|list|reapply|disable|check-rules> [OPTIONS]`。
- 公开参数：`--cone`、`--no-cone`、`--sparse-index`、`--no-sparse-index`、`--skip-checks`、`--no-skip-checks`、`--stdin`、`--rules-file <FILE>`、`-z`，以及全局 `--json` / `--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 索引 v4/sparse-directory 折叠树条目（`index.sparse=true` 仅写入配置并维持完整 v3 `skip-worktree` 索引条目）与 `clone --deps-of` 磁盘收窄（D18） | 保持 `partial` tier；所有语义、状态检测与工作树裁剪均与 Git 对齐。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)。
- 任何行为变更都要先核对 `crates/libra-core/src/internal/sparse_checkout.rs` 与 `src/command/sparse_checkout.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}sparse-checkout.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/sparse_checkout_test.rs`。
