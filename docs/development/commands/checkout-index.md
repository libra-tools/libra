# `libra checkout-index` 开发设计

## 命令实现目标

`libra checkout-index`（`R261209-04` / `#1052` `TC-2586`，关闭 `DEFER-I1052-07`）提供与 `git checkout-index` 对齐的底层索引物化 plumbing 入口，支持按路径、`--all`、`--stdin`（含 `-z`）将 `.libra/index` 条目写出到工作树或 `.merge_file_*` / `.merge_link_*` 临时文件，并在全量常规路径、`--separate-git-dir` 指针布局与 SHA-1/SHA-256/BLAKE3 及 SQLite/Redb 双后端下安全运行（自 Wave AF `CFP-07` 移除指针布局写限制后，常规读写命令均在指针布局下可用）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`-a`/`--all`、`--ignore-skip-worktree-bits`、`-f`/`--force`、`-q`/`--quiet`、`-n`/`--no-create`、`--create`、`-u`/`--index`、`-z`、`--stdin`、`--temp`、`--prefix <string>`、`--stage <1|2|3|all>`（`--stage=all` 隐含 `--temp`）、隐藏 `--no-*` 末次生效开关、`[file]...`、以及 `--json`/`--machine`。
- 安全与有界差异：使用 `crates/libra-core/src/utils/beneath.rs` 阻断工作树外符号链接父目录穿透及 `.libra`/`.git` 组件覆写，并对 `--stdin`（16 MiB）、单条记录（64 KiB）、目标路径总数（1,000,000）、符号链接目标（1 MiB）与单个 blob（256 MiB）设置严格上限；部分软错误（文件已存在、不在索引、未合并未传 `--stage`、`skip-worktree` 跳过）在汇总输出后返回退出码 `1`（`LBR-CLI-003`）。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::CheckoutIndex(command::checkout_index::CheckoutIndexArgs)`，由 `src/command/mod.rs` 导出 `pub mod checkout_index;`。
- 源码分层：主模块 `src/command/checkout_index.rs`（`CheckoutIndexArgs`、`CHECKOUT_INDEX_EXAMPLES`、`TempCheckoutRecord`、`CheckoutIndexOutput`、`CheckoutPlanOutcome`、`execute`、`execute_safe`）。
- 执行路径：`execute_safe` 在非裸仓库校验后加载 `.libra/index`，归一化并校验 `[file]...`/`--all`/`--stdin` 与 `--stage`/`--prefix` 参数；逐条目从对象库读取 blob 内容与模式（`100644`/`100755`/`120000`），通过 `beneath` 安全定位工作树目标目录并执行普通文件或符号链接物化（或 `--temp` 临时文件创建）；当 `-u` 启用且非 `--temp`/非 `--prefix` 时刷新索引条目 stat 并原子写回 `.libra/index`。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::CheckoutIndex"] --> B["CLI 解析与预检<br/>src/command/checkout_index.rs"]
    B --> C["读取索引与候选集合<br/>Index / --all / --stdin"]
    C --> D["beneath 防穿透物化 / --temp"]
    D --> E["可选 -u stat 刷新写回 .libra/index"]
    D --> F["CheckoutIndexOutput / CliResult"]
```

- 底层操作对象：`Index` / `.libra/index`、`ClientStorage`（blob 读取，支持 SHA-1/SHA-256/BLAKE3 与 SQLite/Redb）、`utils::beneath`（父目录 `O_NOFOLLOW` 定位与防逃逸校验）、`utils::worktree`（受保护元数据路径守卫）。
- 输出与错误契约：通过 `OutputConfig` / `emit_json_data` 输出 `CheckoutIndexOutput { checked_out, temp_entries, errors }`；错误按场景映射 `LBR-CLI-002`（`128`）、`LBR-CLI-003`（软失败汇总退出 `1`）、`LBR-REPO-001/002/003`（`128`）、`LBR-IO-001/002`（`128`）。
- 副作用边界：只操作工作树物化与 `.libra/index` stat 更新，不修改 `HEAD`、分支、reflog 或工作树外的符号链接目标。

## 实现历史

- 2026-12-09 `R261209-04`（`#1052` `TC-2586`）：新增顶层 `libra checkout-index` 命令、用户中英文档与 `tests/command/checkout_index_test.rs`，关闭 `DEFER-I1052-07`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/checkout-index.md`、`docs/commands/zh-CN/checkout-index.md`。
- Synopsis：`libra checkout-index [OPTIONS] [file]...`。
- 公开参数：`-a, --all`、`--ignore-skip-worktree-bits`、`-f, --force`、`-q, --quiet`、`-n, --no-create`、`--create`、`-u, --index`、`-z`、`--stdin`、`--temp`、`--prefix <string>`、`--stage <stage>`、`[file]...` 及全局 `--json`/`--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | submodule gitlink (`160000`) 目录初始化与 smudge/clean 外部过滤驱动细粒度策略 | 保持 `partial` tier；后续如补全 gitlink 创建或外部过滤管线，同步更新源码、文档与兼容矩阵。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md) 与 [docs/development/commands/_compatibility.md](_compatibility.md)。
- 任何行为或标志变化都要同步 `src/command/checkout_index.rs`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}checkout-index.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/checkout_index_test.rs`。
