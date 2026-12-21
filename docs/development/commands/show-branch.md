# `libra show-branch` 开发设计

## 命令实现目标

`libra show-branch`（`R261209-05` / `#1052`，关闭 `DEFER-I1052-11`）提供与 `git show-branch` 对齐的只读多分支历史对比与共同基点计算能力，支持分支祖先矩阵、拓扑/时间戳排序、`--merge-base`/`--independent`、以及跨 SQLite/Redb 的 `-g`/`--reflog` 历史回溯（在普通仓库与 `--separate-git-dir` 指针布局下同样可用）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`-a`/`--all`、`-r`/`--remotes`、`--list`、`--topo-order`、`--date-order`、`--sparse`、`--more[=<N>]` / `--no-more`、`--no-name` / `--name`、`--sha1-name`、`--current`、`-q`/`--quiet`、`--merge-base`（无公共祖先退出 `1`）、`--independent`、`-g`/`--reflog [<N[,BASE]>]`、`--topics`、`[REV]...`、`showbranch.default`、`color.showbranch`/`color.ui`、`.libra/shallow`、以及 `--json`/`--machine`。
- 差异与限制：每轮最多对比 `MAX_SHOW_BRANCH_REVS = 29` 个分支修订，拓扑遍历上限 `MAX_EXPLORED_COMMITS = 50_000` 个提交以防止无界遍历。
- Issue #1275 输出契约：普通矩阵沿用声明顺序的分支列颜色与 `ESC[m` reset；`--list` 独立使用 `* `（当前分支）或两个空格（其它分支）前缀，保留分支名且不输出 ANSI、分隔线或提交行。空人读修订集合退出 `0`、stdout 为空，非 quiet 模式的 stderr 为 `No revs to be shown.\n`；空 JSON 不混入该诊断。I1275-01/02 已写入实现和字节级测试，但本 worktree 禁止 Cargo/build，focused、t3202/TC、全量和 C/D 均未执行，Acceptance 保持为空。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::ShowBranch(command::show_branch::ShowBranchArgs)`，由 `src/command/mod.rs` 导出 `pub mod show_branch;`。
- 源码分层：主模块 `src/command/show_branch.rs`（`ShowBranchArgs`、`SHOW_BRANCH_EXAMPLES`、`MatrixCommitRow`、`ShowBranchJsonOutput`、`ShowBranchJsonRef`、`ShowBranchJsonCommit`、`execute`、`execute_safe`）。
- 执行路径：解析 `[REV]...` / `-a` / `-r` / `showbranch.default` / `--current` 或 `-g` reflog 目标（最多 29 项）；若开启 `--merge-base` 或 `--independent` 则经共同祖先/可达性筛选直接输出 OID；否则执行有界提交图探索（≤50,000）计算每个提交的分支掩码与缩写相对名，按 `--more`/`--topics`/`--sparse` 剪枝并渲染带色矩阵或 `ShowBranchJsonOutput`。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::ShowBranch"] --> B["解析目标集合 <= 29<br/>src/command/show_branch.rs"]
    B -->|"--merge-base / --independent"| C["计算共同祖先 / 独立 tip"]
    B -->|"矩阵 / -g reflog"| D["有界拓扑遍历 <= 50,000 提交"]
    D --> E["计算列掩码 !/*/+/- 与相对名"]
    C --> F["人类矩阵 / OID 输出 / ShowBranchJsonOutput"]
    E --> F
```

- 底层操作对象：`Branch` / `Head` / `Tag`（SQLite/Redb 引用与 reflog 查询）、`ClientStorage`、`ShallowSet`、`ConfigKv`（`showbranch.default`、`color.showbranch`、`color.ui`）。
- 输出与错误契约：通过 `OutputConfig` / `emit_json_data` 输出 `ShowBranchJsonOutput { oids, branches, commits }`；`--merge-base` 无结果退出 `1`，CLI 语法冲突退出 `129`，目标/存储/上限错误退出 `128`。
- 副作用边界：严格只读，不修改任何引用、reflog、索引或工作树文件。

## 实现历史

- 2026-12-09 `R261209-05`（`#1052`）：新增顶层 `libra show-branch` 命令、用户中英文档与 `tests/command/show_branch_test.rs`，关闭 `DEFER-I1052-11`。
- 2026-12-19 `I1275-01/02`（`#1275`）：按 Git 2.52.0.windows.1 实测拆分 list 与矩阵图例渲染、补空人读结果诊断，并新增十分支及空 remotes 的字节级集成 golden；历史 R261209-05 的宽泛覆盖不作为本 Issue 验收。当前生命周期为 `in-progress` / Acceptance 空，测试与外部兼容门未运行。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/show-branch.md`、`docs/commands/zh-CN/show-branch.md`。
- Synopsis：`libra show-branch [OPTIONS] [REV]...`。
- 公开参数：`-a, --all`、`-r, --remotes`、`--list`、`--topo-order`、`--date-order`、`--sparse`、`--more[=<N>]`、`--no-more`、`--no-name`、`--name`、`--sha1-name`、`--current`、`-q, --quiet`、`--merge-base`、`--independent`、`-g, --reflog [<N[,BASE]>]`、`--topics`、`[REV]...` 及全局 `--json`/`--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 超过 29 个分支头的矩阵宽表渲染 | 保持 `partial` tier 与有界 `29` 分支契约；其余核心矩阵、merge-base 与 reflog 模式均已完整对齐。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md) 与 [docs/development/commands/_compatibility.md](_compatibility.md)。
- 任何行为或标志变化都要同步 `src/command/show_branch.rs`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}show-branch.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/show_branch_test.rs`。
