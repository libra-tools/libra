# `libra diff-pairs` 开发设计

## 命令实现目标

`libra diff-pairs`（Wave AD `DFP-08` / `#810`）提供与 `git diff-pairs` 对齐的只读 diff plumbing 命令：从标准输入读取 `diff-tree --raw -z` 等产生的 NUL 分隔文件对记录，按批次复用共享 `command::diff` 渲染管线生成补丁、统计或机器可读摘要，避免重复遍历树对象。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：强制 `-z` / `--null`（未传报 `working without -z is not supported`、`LBR-CLI-002`/129）、标准 NUL 终止原始记录语法（`A`/`D`/`T`/`U`、`M[<score>]`、`R[<score>]`/`C[<score>]` 双路径）、空 NUL 记录（`\0`）批次刷新与 stdout `\0` 分隔符回显、全部核心渲染格式（`--raw`、`-p`/`--patch`、`-s`/`--no-patch`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--name-only`、`--name-status`）、补丁控制（`--full-index`、`--binary` 含 base85+zlib 字面块、`-U`/`--unified`、`--output`）、退出码语义（`--exit-code`、`--quiet`），以及 Libra 扩展的 `--json`/`--machine`（`{ batches: DiffOutput[] }`）。
- 有界资源约束：stdin 上限 `64 MiB`、记录数上限 `500,000`、单 blob 上限 `64 MiB`、总 blob 读取上限 `256 MiB`，超限 fail-closed 返回 `LBR-IO-001`（退出 128）。

## 设计方案

- 入口与分发：已公开注册在 `src/cli.rs::Commands::DiffPairs`（归入 `ROOT_AFTER_HELP` 的 `Maintenance And Plumbing` 分组），并由 `src/command/mod.rs` 导出 `pub mod diff_pairs;`。
- 源码分层：
  - 主入口：`src/command/diff_pairs.rs`（`DIFF_PAIRS_EXAMPLES`、`DiffPairsArgs`、`ParsedDiffPair`、`ParsedBatch`、`DiffPairsJsonOutput`、`execute`、`execute_safe`）。
  - 输入解析：`parse_diff_pairs_input` 将 NUL 终止流拆为批次与记录，严格校验模式（八进制）、OID（含全零表示缺失侧）与状态字母/分值。
  - 内容加载与复用渲染：`build_batch_diff_output` 仅在需要内容格式化时通过 `load_pair_blob_bounded` 惰性读取 blob 并复用 `command::diff::{compute_unified_hunks, count_body_changes, git_base85, zlib_deflate}` 构造 `DiffOutput`；`render_batch` 复用 `command::diff::render::*`（`format_diff_raw_with_quote`、`format_numstat_output_with_quote`、`format_diff_stat_output`、`format_diff_shortstat_output`、`format_diff_summary_with_quote`、`format_unified_diff`、`write_diff_output_file`）与 `Pager::with_config`。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::DiffPairs"] --> B["-z 校验与有界 stdin 读取<br/>execute_safe (64 MiB)"]
    B --> C["批次解析<br/>parse_diff_pairs_input (500k records)"]
    C --> D["按需 blob 加载与 DiffOutput 构建<br/>build_batch_diff_output (64 MiB / 256 MiB)"]
    D --> E["共享渲染与输出<br/>render_batch / Pager / --output / emit_json_data"]
```

- 底层操作对象：只读访问仓库对象库与配置（`core.quotePath`）；仅在指定 `--output <FILENAME>` 时写出目标文件，不修改仓库任何状态。
- 输出与错误契约：人读输出走 `Pager::with_config` 或 `--output`；`--json` / `--machine` 走 `emit_json_data("diff-pairs", &DiffPairsJsonOutput { batches }, output)`；缺 `-z` 返回 `LBR-CLI-002`（129），差异命中 `--exit-code`/`--quiet` 返回 `silent_exit(1)`，解析/对象/IO 失败退出 128。
- 副作用边界：严格只读仓库；在 `clone --separate-git-dir` 指针布局下按默认策略拒绝（`LBR-UNSUPPORTED-001`）。

## 实现历史

- 2026-12-06 Wave AD（`DFP-08` / `#810`）：新增顶层 `libra diff-pairs` 子命令，完整支持 NUL 批次解析、共享渲染格式、`--binary`/`--full-index`/`-U`/`--output`/`--exit-code`/`--quiet` 及 `--json`/`--machine`；含解析单元测试与与 `diff-tree --raw -z` 联调回归。

## 当前状态

- 公开状态：已公开（`Maintenance And Plumbing`）；模块状态：已导出。
- 用户文档：`docs/commands/diff-pairs.md`、`docs/commands/zh-CN/diff-pairs.md`。
- Synopsis：`libra diff-pairs -z [OPTIONS]`。
- 公开参数：`-z`/`--null`、`--raw`、`-p`/`--patch`、`-s`/`--no-patch`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--name-only`、`--name-status`、`--full-index`、`--binary`、`-U`/`--unified`、`--exit-code`、`--quiet`、`--output`（以及全局 `--json` / `--machine`）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 非 Myers diff 算法切换（`--patience`/`--histogram`）、`--word-diff`、`--color-moved` 等高层 porcelain diff 标志 | 当前聚焦 Git plumbing `diff-pairs` 核验表面（Myers 统一补丁与全套 raw/stat/summary/binary 输出）；高级呈现请使用 `libra diff`。 |
| 指针布局 | `clone --separate-git-dir` 指针布局下运行 `diff-pairs` | 当前按 `CL-28` 指针布局放行名单拒绝（`LBR-UNSUPPORTED-001`），待 `DEFER-CL-02` 统一适配。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对 `src/command/diff_pairs.rs` 与 `src/command/diff/render.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}diff-pairs.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和对应测试。
