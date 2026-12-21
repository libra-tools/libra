# `libra clean` 开发设计

## 命令实现目标

`libra clean` 的目标是删除未跟踪文件，并在执行前按 Git 兼容规则做 force、dry-run、目录、忽略模式和排除规则判断。实现需要保护嵌套仓库、容忍部分文件删除失败，并把交互模式作为后续差异记录。pathspec 过滤自 PD-07（plan-20260714）起接入共享 `PathspecSet` 引擎。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`-n` / `-f` / `-d` / `-x` / `-X` / `-e`/`--exclude` / `<pathspec>...` 已支持；`-i` 尚未公开。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/clean.rs`。参数/子命令类型包括：`CleanArgs`；输出、错误或状态类型包括：`CleanOutput`（输出结构体）、`CleanError`（错误枚举），错误最终经 `CliResult` 向上层统一传播；主要执行函数包括：`execute`、`execute_safe`、`run_clean`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；索引路径会加载、比较、刷新或保存 `.libra/index`；工作树路径会显式处理目录、注册表和删除/保留语义。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/clean.rs"]
    B --> C["参数模型<br/>CleanArgs"]
    C --> D["执行路径<br/>execute / execute_safe / run_clean"]
    D --> E["底层对象<br/>Index / .libra/index"]
    D --> F["输出与错误<br/>CleanOutput / CleanError / CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；worktree registry / filesystem layout（附加工作区登记、路径和删除边界）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-02-16 `649dd307`（`此 PR 完成了 r2cn 测试任务 #195：新增 libra clean 命令（仅 -n/--dry-run 与 -f/--force） (#198)`）：基础实现节点：此 PR 完成了 r2cn 测试任务 #195：新增 libra clean 命令（仅 -n/--dry-run 与 -f/--force） (#198)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-04 `afa5c40e`（`feat(clean): implement unit-testable interactive command loop state machine`）：历史背景：该提交的交互式命令循环状态机未在当前 HEAD 落地——`CleanArgs`（`src/command/clean.rs:31-50`）不含 `-i`/`--interactive` 字段，模块内也没有交互状态机代码；交互模式仍按下方缺口表记为兼容差异项。
- 2026-06-04 `f14df4ed`（`feat(clean): add nested repository protection and tolerant file removal (v0.17.1318)`）：功能演进：add nested repository protection and tolerant file removal (v0.17.1318)；该节点扩展了当前命令可用的参数或行为。
- 2026-06-12 `47c841bd`（`tests: Add clean -i intentional-difference test for Phase 0 exit validation`）：测试契约：Add clean -i intentional-difference test for Phase 0 exit validation；相关行为已有回归守卫，后续变更需要继续满足。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/clean.md`。
- Synopsis：`libra clean (-n | -f) [-d] [-x | -X] [-e <pattern> | --exclude <pattern>]... [<pathspec>...] [--json] [--quiet]`。
- 公开参数/子命令包括：`-n, --dry-run`、`-f, --force`、`-d, --dir`、`-x`、`-X`、`-e, --exclude <pattern>`、`<pathspec>...`。（`-e` 是 `--exclude` 的短别名，复用同一 `exclude` 字段。）


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 功能缺口 | 原始 clean 设计曾有意拒绝目录相关行为；当前以兼容矩阵为准。 | 后续实现时需要同步源码、测试和兼容矩阵。 |
| 兼容差异项 | 交互模式 | 原始对照：不支持；相关参数/替代：-i；当前说明：不适用。 后续实现时需要补对应回归测试并同步兼容矩阵。 |
| 兼容差异项 | 路径规格过滤 | 原始对照：不支持；相关参数/替代：<pathspec>...；当前说明：已接入共享 pathspec 引擎（PD-07）——glob、`:(exclude)`、`:(top)`、`:(icase)`、`:(literal)`、`:(glob)`、子目录相对语义；候选恒为 untracked-only，exclusion 只收窄，`-n` 预览集 == `-f` 实删集，空字符串 pathspec 拒绝。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-23（WC-04 / #735）：`nested_repository_roots` 在主仓库内递归识别直接含 `.git`/`.libra` 的子目录（遇到即停止下探），`run_clean` 在 pathspec 过滤后、预览/删除前剔除嵌套仓库根及其内容，并剔除包含嵌套仓库的祖先目录（`REMOVE_DIR_KEEP_NESTED_GIT`，单 force 生效，`-x`/`-X` 同样保护）。回归：`clean_single_force_keeps_nested_repos`（AC1–AC7）；`clean_test` 34/34。

- 2026-11-23（WC-04b / #735）：显式 pathspec 路径复用 WC-04 的嵌套仓库剔除谓词（`candidate == root || candidate.starts_with(root) || root.starts_with(candidate)`），因此指向嵌套仓库目录、其内文件或包含它的父目录的单 force 都不会删除嵌套文件。回归：`clean_single_force_pathspec_keeps_nested_repos`（AC1–AC5）；`clean_test` 35/35。

- 2026-12-19（I1259-01 / #1259，仅 TC-0542）：`clean` 通过 opt-in 的 index-aware ignore 查询，在 worktree `.gitignore` 读取返回 `NotFound` 时，仅对精确路径的 stage-0 `skip-worktree` 条目加载索引 blob，并将 matcher 放回原 `.gitignore` 的优先级位置；存在的 worktree 文件仍 disk-first，普通删除的 `.gitignore` 不做索引回退。索引 matcher 不写入共享 disk walk-cache，避免同 walk 的非 index 调用继承；编译后的 bytes 仍复用现有内容缓存。新增 `clean_skip_worktree_gitignore_uses_index_blob`（普通、`-X`、`.libraignore` whitelist 与 disk-first）及 `clean_deleted_gitignore_without_skip_worktree_ignores_index_blob` 负面对照。此卡不修改 WC-04/WC-04b 的嵌套仓库实现或 TC-0543 范围；Cargo 验证由主 Agent 待跑。

clean prints cwd-relative paths while JSON stays repo-root-relative.

clean honors core.excludesfile case-insensitively.

clean skips untracked directories without -d.

clean -ff removes nested repositories with -d.

clean honors clean.requireForce.

clean -e matches directory and basename prefixes.

- 2026-12-05（GAW-07 / #736，Wave AA）：`-e`/`--exclude` 改为 Git `EXC_CMDL` 额外忽略规则语义——在 `-X`（`IgnorePolicy::OnlyIgnored`）下将命中的未跟踪文件/目录加入待清理集合而非事后扣除，在默认与 `-x` 下继续排除匹配项，遵守 `!` 否定模式的最后匹配优先级，并保持 `libra layer` overlay 与单 `-f` 嵌套仓库保护（覆盖 `t7300#22` / `TC-0557`）。
## Wave AF（2026-12-07，`GAW-06` / `#735`）

- 实现 `clean -ffdxn -e <dir>` `read_dir` 前目录剪枝与 `GIT_TRACE2_PERF` `directories-visited` 计数（`TC-0558`），并修复 `clean -f -f -d` 嵌套仓移除（`TC-0552`）。
