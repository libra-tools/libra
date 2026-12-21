# `libra range-diff` 开发设计

## 命令实现目标

`libra range-diff`（`R261209-05` / `#1052`，关闭 `DEFER-I1052-13`）提供与 `git range-diff` 对齐的只读提交序列对比命令，支持三种修订范围语法、规范化补丁匹配、双层着色 diff-of-diffs、commit notes 及 merge 提交策略，并在普通仓库与 `--separate-git-dir` 指针布局下统一只读运行。`I1276-01`（Issue `#1276`）的当前本地实现补充对象 ID 缩写控制与裸 `--stat`，但尚未经过编译、测试、评审或发布验收。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`<rev1>...<rev2>` / `<range1> <range2>` / `<base> <rev1> <rev2>` 三种形式、`--creation-factor <PERCENT>`（默认 60）、`--abbrev[=<n>]` / `--no-abbrev`（裸形式保留默认值，正数最小为 4，0/no-abbrev 显示完整 ID，超宽值钳制到哈希长度，唯一性扩展，末选项生效）、裸 `--stat`（规范化补丁合成 `a => b` diffstat）、`--[no-]dual-color`、`--left-only`、`--right-only`、`--notes[=<REF>]` / `--no-notes`、`--diff-merges <off|none|first-parent|1|m|remerge|r>`、`--remerge-diff`、`-s`/`--no-patch`、`-q`/`--quiet`、`color.diff`/`color.ui`/`color.diff.commit`、`.libra/shallow`、`DiffArgs` 重命名检测、以及 `--json`/`--machine`。
- 差异与限制：单侧范围上限 `MAX_COMMITS_PER_SIDE = 256`、单提交变更 blob 预检上限 `MAX_COMMIT_DIFF_BLOB_BYTES = 32 MiB`、`--remerge-diff` 父提交上限 `MAX_REMERGE_PARENTS = 64`、单元数据对象上限 `16 MiB` 与累计父提交读取上限 `32 MiB`、单提交规范化补丁上限 `MAX_PATCH_BYTES_PER_COMMIT = 8 MiB`、双侧总补丁上限 `MAX_TOTAL_PATCH_BYTES = 64 MiB`，超限均 fail-closed，避免 $O(N^3)$ 二分匹配或大补丁/超大 merge 元数据内存失控。当前仅承诺裸 `--stat`；`--stat=<...>`、`--shortstat`、`--numstat`、`--patch-with-stat` 与 `core.abbrev` 不在 `I1276-01` 范围内。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::RangeDiff(command::range_diff::RangeDiffArgs)`，由 `src/command/mod.rs` 导出 `pub mod range_diff;`。
- 源码分层：主模块 `src/command/range_diff.rs`（`RangeDiffArgs`、`RangeDiffAbbrev`、`RANGE_DIFF_EXAMPLES`、`PatchByteBudget`、`RangeDiffEntry`、`RangeDiffJsonOutput`、`RangeDiffJsonEntry`、`execute`、`execute_safe`）；`src/command/diff/render.rs::format_range_diff_stat_output` 是复用普通 diffstat 渲染器的窄适配器。
- 执行路径：在仓库处理前解析 `--abbrev[=<n>]` / `--no-abbrev`，空值与非数字值经既有 CLI usage 错误路径退出 `129`。随后解析 1/2/3 参数为左右提交列表（≤256/侧），在调用 `diff` 前仅遍历变更子树预检 blob 总大小（≤32 MiB/提交），按 `--diff-merges`（含 remerge 虚拟合并树）与可选 `--notes` 为每条提交流式生成单一 `normalized_text` 缓冲（≤8 MiB/提交、≤64 MiB 总预算），利用行编辑距离与 Jonker-Volgenant $O(N^3)$ 最优二分匹配配对相同/修改提交。普通输出按所选显示宽度及唯一性扩展渲染标题与等宽连字符；裸 `--stat` 统计既有 `DiffOfDiffLine::Insert/Delete`，通过合成 rename `a => b` 复用 diffstat 图形与汇总格式，不重新遍历原始提交文件。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::RangeDiff"] --> B["解析 --abbrev / --no-abbrev<br/>再解析 1/2/3 参数与范围上限 <= 256"]
    B --> C["收集规范化补丁<br/>(DiffArgs + --diff-merges + --notes)"]
    C --> D["Jonker-Volgenant 最优二分匹配<br/>(--creation-factor)"]
    D --> E["similar 逐行 diff-of-diffs<br/>+ 缩写宽度 / --stat 计数"]
    E --> F["人类着色输出 / 合成 a => b diffstat<br/>RangeDiffJsonOutput"]
```

- 底层操作对象：`ClientStorage`、`DiffArgs`、Libra notes 存储（SQLite/Redb）、`ShallowSet`、`ConfigKv`（`color.diff*`）、`similar` diff 引擎、`DiffFileStat` / `DiffOutput` / `format_diff_stat_output`。
- 输出与错误契约：通过 `OutputConfig` / `emit_json_data` 输出 `RangeDiffJsonOutput { creation_factor, entries }`；缩写选项不改变 JSON 中的完整对象 ID，`--stat` 不扩展 JSON schema。CLI 语法、缩写数值与风格错误退出 `129`，仓库/对象/IO 错误退出 `128`。
- 副作用边界：严格只读（对 `--remerge-diff` 亦仅在内存计算虚拟合并树），不向工作树、索引、引用或对象库持久化任何写入。

## 实现历史

- 2026-12-09 `R261209-05`（`#1052`）：新增顶层 `libra range-diff` 命令、用户中英文档与 `tests/command/range_diff_test.rs`，关闭 `DEFER-I1052-13`。
- 2026-12-19 `I1276-01`（`#1276`）：本地源码/测试/文档编辑补充 `--abbrev[=<n>]`、`--no-abbrev` 与裸 `--stat`；未运行 Cargo/测试，卡片保持 `in-progress`、验收为空，网站、外部测试与发布门禁未关闭。

## 当前状态

- 公开状态：已公开；模块状态：已导出。`I1276-01` 新增行为仅有未验证的本地实现，不代表已发布。
- 用户文档：`docs/commands/range-diff.md`、`docs/commands/zh-CN/range-diff.md`。
- Synopsis：`libra range-diff [OPTIONS] <REV>...`。
- 公开参数：`--creation-factor <PERCENT>`、`--abbrev[=<n>]`、`--no-abbrev`、`--dual-color`、`--no-dual-color`、`--left-only`、`--right-only`、`--notes[=<REF>]`、`--no-notes`、`--diff-merges <STYLE>`、`--remerge-diff`、`-s, --no-patch`、`--stat`、`-q, --quiet`、`<REV>...` 及全局 `--json`/`--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 超过 256 提交/侧或 64 MiB 聚合补丁上限超长分支的渐进流式配对与 `--submodule-diff` 外部子模块递归对比 | 保持 `partial` tier；当前有界二分匹配与双层内存上限已完整覆盖常规及中型变基序列对比需求。 |
| 未排期输出选项 | `--stat=<...>`、`--shortstat`、`--numstat`、`--patch-with-stat`、`core.abbrev` | 不属于 `I1276-01`；只有新的兼容性证据与独立任务卡才能重启。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md) 与 [docs/development/commands/_compatibility.md](_compatibility.md)。
- 任何行为或标志变化都要同步 `src/command/range_diff.rs`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}range-diff.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/range_diff_test.rs`。
