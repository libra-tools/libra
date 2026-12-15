# diff-files 命令开发设计

## 命令实现目标

`libra diff-files` 显示 index 与工作树的差异（未暂存改动），作为 `diff` 引擎的底层入口。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：`diff-files [[--] <path>...]`（= 裸 `diff`，index 对工作树，支持裸位置路径与 `-- <path>...` 两种形式）、`-p`/`--patch`、`-s`/`--no-patch`、`--raw`（默认，可重复）、`--patch-with-raw`、`--patch-with-stat`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--compact-summary`、`-X`/`--dirstat`、`--cumulative`、`--dirstat-by-file`、`--name-only`、`--name-status`、`--exit-code`、`--quiet`，所有 `diff` 全局标志与 `--json`；工作树一侧为 stat-based（issues/479 DF-01：stat 漂移条目按 `M` + 全零 worktree sha 报告，不哈希；`read-tree` 零 stat 的 racy 条目同理）。状态字母按条目存在性判定：空 blob 的 stat-invalid 条目是 `M` 不是 `A`，工作树截断为空是 `M` 不是 `D`（TC-0044）。ADR-PL-09 退出契约：默认有差异也 0，`--exit-code`/`--quiet` 才转 1。
- 未公开（延后）：`-1`/`-2`/`-3` 阶段选择。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::DiffFiles` → `command::diff_plumbing::execute_files_safe`。
- 源码分层：`src/command/diff_plumbing.rs`：`DiffFilesArgs`（`paths`/`patch`/`no_patch`/`raw`/`name_only`/`name_status`/`exit_code`/`quiet`）→ 合成 argv（`--no-renames`、可选 `--exit-code`、worktree 比较时 `--plumbing-stat-only`）→ `DiffArgs::try_parse_from` → `command::diff::execute_safe`。复用唯一 diff 引擎；`--plumbing-stat-only`（隐藏）让 `resolve_worktree_side` 走 `get_files_blobs_stat_only`：stat 匹配复用 index hash，stat 漂移记全零 sha 不读内容（intent-to-add 占位条目仍哈希）。
- 底层操作对象：index + 工作树（经 diff 引擎读）。无写入。

### 显式转换内容（I1062-06）

- 普通工作区 diff 的候选 OID 通过共享 `ConversionScan` 计算；仅属性源/索引指纹有效且 stat 匹配时复用索引 OID。`WorktreeContents` 让渲染、pickaxe、二进制处理和 rename 消费相同 clean 内容，非零候选 OID 不一致时报可重试读取错误。转换读取失败必须传播。
- plumbing 仍由 `get_files_blobs_stat_only` 选择候选，raw/name/退出码保留 stat 语义。`-p` 读取 clean 内容，内容相同则清空补丁但保留候选；真实编辑的 patch index 行使用实际 clean OID。缓存按路径与 OID 联合索引，防止多个全零 OID 候选串用文件内容。intent-to-add 无有效 stat，使用共享 clean 内容计算候选哈希，避免 raw OID 与 clean 正文不一致；TC-0044 条目存在性规则保持。
- 已存储 index/tree blob 不转换；LFS 指针来自原始载荷摘要、symlink 读取目标字节，外部 diff/textconv 与 `--no-index` 输入契约保持。比较不写源文件、索引或对象库。`text=auto` 通过同一 clean 策略执行二进制探测及历史 CRLF 索引保护；normal/renormalize 模式和失败边界见 [add](add.md)。
- 回归位于既有 `command_test`：`diff_test::i1062_explicit_`、`diff_test::i1062_failure_`、`diff_test::i1062_content_view_` 与 `diff_plumbing_test::i1062_plumbing_explicit_conversion_matches_git_modes`。固定 Git 对照保留各模式退出码，raw OID 显示使用 Git `--abbrev=7` 对齐 Libra 既有宽度，不宣称默认宽度相同。

## 实现历史

- 2026-12-05（DFP-05 / #806，Wave AA）：扩展 `DiffFilesArgs.no_patch`（`-s`/`--no-patch`）的 `overrides_with_all` 清除全部 11 项前置格式标志（`--raw`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--compact-summary`、`--dirstat`、`--cumulative`、`--dirstat-by-file`、`--patch-with-raw`、`--patch-with-stat`）并使所有格式标志对称覆盖 `no_patch`，使 `--<format> -s` 抑制输出、`--no-patch --<format>` 保留后置格式、`--<format> -s -p` 仅输出补丁（TC-1062 / TC-1063）。
- 2026-12-01（DFF-04 / #544）：`execute_files_safe` 将 `--patch-with-raw` 与 `-p --raw` 统一走 `run_via_diff`（`--raw` + `--plumbing-raw` + `--plumbing-raw-with-patch` + 显式 `--no-ext-diff`），不再绕过共享渲染器；修复 `src/command/diff/render.rs` 在 `args.plumbing_raw_with_patch` 且 raw 非空、patch 为空（stat-dirty，P-DFF-09）时输出 `format!("{raw}\n")`（经 pager 终止换行后末尾恰为两个 LF），同时保持空结果/过滤为空退出 0 无分隔符（P-DFF-07/08）、`--json`/`--machine` 结构化无文本泄漏、porcelain `diff --raw` 隔离以及绕过已配置/失败的 `diff.external` 驱动。回归：`diff_plumbing_test::dff04_*`（8 门）+ `diff_plumbing_test::dff05_*`（8 门）。
- 2026-12-01（DIFF-05C / #806；DFF-01 / DFF-02 / #544）：`DiffFilesArgs.paths` 移除 `last = true` 接受裸位置 pathspec（合成 argv 仍补 `--`）；`--raw` 改为可重复 `ArgAction::Count` 并与 `-s`/`--no-patch`、`-p`/`--patch`、`--patch-with-raw`、`--patch-with-stat` 统一纳入 `overrides_with_all` 命令行后出现优先状态机（同时保留 `-p --raw`/`--raw -p`/`-s -p --raw` 组合与 `--name-only`/`--name-status`/统计类标志基线）；在共享引擎 `src/command/diff.rs` 新增隐藏 `--plumbing-stat-with-patch` 并在 `src/command/diff/render.rs` 支持 diffstat + 空行 + unified patch 组合渲染（`patch_body_is_shown` 允许 stat/raw+patch 组合计算真实 worktree blob hash，同时 plumbing 显式注入 `--no-ext-diff`）。回归：`diff_plumbing_test::dff01_*`（7 门）、`diff_plumbing_test::dff02_*`（16 门）、`diff_plumbing_test::diff_files_patch_with_stat_repeated_raw_and_no_patch`。
- 2026-12-01（DIFF-05B / #806）：`DiffFilesArgs` 新增 `--shortstat`、`-X`/`--dirstat`、`--cumulative`、`--dirstat-by-file` 四项标志并经 `push_output_mode` 透传至共享 diff 引擎，同时保持与 `--no-patch`（含 `--no-patch --$format` 顺序，`t4000` #9-#19）输出一致。回归：`diff_plumbing_test::diff_files_shortstat_dirstat_and_no_patch`。
- 2026-12-01（DIFF-05 / #806）：`DiffFilesArgs` 新增 `--stat`、`--numstat`、`--summary`、`--compact-summary` 四项统计/摘要标志并透传至共享 diff 引擎；修复 `push_output_mode`，使 `--no-patch` 仅抑制补丁/raw 体而不抑制统计/摘要输出（含 `--no-patch --$format` 顺序，对齐 `t4000` #9-#19）。回归：`diff_plumbing_test::diff_files_stat_summary_and_no_patch`。
- 2026-12-01（DIFF-04 / #805）：`DiffFilesArgs` 新增 `--patch-with-raw`（与 `-s`/`--no-patch` 双向 `overrides_with_all`），同时启用 raw 记录与 unified 补丁输出（`--plumbing-raw` + `--plumbing-raw-with-patch`），支持 pathspec 过滤与命令行 last-wins 覆盖（`--patch-with-raw --no-patch` 抑制输出、`--no-patch --patch-with-raw` 输出 raw + 补丁）。回归：`diff_plumbing_test::diff_files_patch_with_raw`。
- 2026-11-30（DIFF-03 / #804）：`DiffFilesArgs` 为 `-p`/`--patch` 与 `-s`/`--no-patch` 增加双向 `overrides_with_all`，实现命令行 last-wins 覆盖（`--no-patch --patch`、`-s -p` 输出补丁，`--patch --no-patch`、`-p -s` 抑制输出）。回归：`diff_plumbing_test::diff_files_no_patch_then_patch_shows_patch`。
- 2026-10-20（issues/479 DF-01）：默认退出码 1→0，新增 `--exit-code`/`--quiet`；worktree 侧改 stat-based（全零 sha 不哈希）；TC-0021 移植测试 `add_test::test_add_refresh_with_pathspec_tc0021` 与 TC-0044 stat-raciness 测试入 `diff_plumbing_test`。
- 2026-06-30（GGT-11 diff-plumbing 部分）：与 `diff-tree`/`diff-index` 同批新增。

## 当前状态

- 公开状态：已公开（`Commands::DiffFiles`）。
- 测试：`tests/command/diff_plumbing_test.rs`（diff-files 显示未暂存改动）。
- 用户文档：`docs/commands/diff-files.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | `-1`/`-2`/`-3` 阶段选择；未合并路径在 raw 记录渲染为 `D`（git 为 `U`，P2 residual 已登记） | 延后；更多用 `libra diff`。 |

## 共享元数据属性（#1062）

旧版符号链接工作树的内容比较从已解析的元数据目录读取 `info/attributes`。属性文件必须是可读的普通文件；属性文件自身的符号链接会被拒绝。 raw 输出和差异退出码仍保持上述基于 stat 的规则。

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 必须继续复用 `command::diff` 引擎。
- 2026-12-06（Wave AE `DFP-02` / `#544`、`DFP-21` / `#855`）：补齐 `-z`、`-U`/`--unified`、`--check`、空白忽略、`-R`/`--reverse`、`--no-ext-diff`、`--full-index`、`--binary`、`--diff-filter`、`--output`、`--ws-error-highlight` 与 `--[no-]indent-heuristic` 选项对齐。
