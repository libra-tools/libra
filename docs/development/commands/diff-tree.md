# diff-tree 命令开发设计

## 命令实现目标

`libra diff-tree <a> <b>` 显示两个 tree 之间的差异，作为 `diff` 引擎的底层入口，不分叉第二套 diff 实现。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：`diff-tree <tree-a> <tree-b> [-- <path>...]`、默认非递归 raw、`-r`（递归子树）、`-t`（递归并列出 tree 条目）、`-p`/`--patch`、`--stat`（含 `--stat -p` 单次 diff 输出 diffstat + 空行 + patch）、`--full-index`（仅 patch `index` 行显示完整前后对象 ID，raw/JSON/machine 不变）、`-M[<n>]`/`--find-renames[=<n>]`（默认关闭且忽略 `diff.renames`）、`-s`/`--no-patch`、`--raw`、`--name-only`、`--name-status`、`--exit-code`、`--quiet`（默认全静默有差异退出 1；显式 `--format` 时输出格式头）、`-c`/`--cc`（仅接受拼写，combined 渲染按 `DEFER-DTR-01` 明确不支持）、`--output <FILENAME>`（raw 与委托均原子写文件、`--json`/`--machine` 忽略、失败返 `LBR-IO-002`/128）、单提交 `<commit>`（恰一父时对比父提交；无 `--root` 的 root 或无父选择的 merge 均空输出退出 0）、`--root`（raw 与委托 `--plumbing-empty-old` 均对空树全量创建）、`--no-commit-id`、`--format=<fmt>`/`--pretty=<fmt>`。ADR-PL-09：默认有差异也 0，`--exit-code`/`--quiet` 才转 1。
- 共享渲染与结构化隔离（`DTR-01` / ADR-DTR-02）：委托路径通过隐藏 `--plumbing-commit-id` / `--plumbing-header-blank-line` / `--plumbing-header-on-quiet` / `--plumbing-empty-old` 统一走 `render_diff_output` 与 `OutputConfig`；raw 路径的 `--json` / `--machine` 统一输出既有 `"diff"` 命令信封（Pretty JSON / 单行 NDJSON，不含文本 commit id 头部），人读路径走 `Pager::with_config` 或 `--output`。未知 revision 统一映射 `LBR-CLI-003`（128），缺失/损坏对象统一映射 `LBR-REPO-002`（128），不得退化为空成功。
- `--format` 适配层：仅接受预设 `oneline`；`%s`-only 模板（`%s`、`prefix %s`）与 `format:` 字面量直接渲染，含其它占位符的模板才走共享日志格式化器（`%b`/`%B` 保留真实正文）；未知裸预设以 `LBR-CLI-002`、退出 129 拒绝（Git 128，已在用户文档记录）。
- 明确不支持 / 延后：`--combined-all-paths`、`-c --raw`（含 `-z` 与特殊文件名）、完整 combined（`-c`/`--cc`）合并渲染、`--stdin`、`-m`（`DEFER-DTR-01`，责任人：协调者；重启条件：多父 combined diff 与 plumbing stdin 排期时）；其它命名预设与 `tformat:` 终止符语义（`DEFER-DIFF-17`）。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::DiffTree` → `command::diff_plumbing::execute_tree_safe`。
- 源码分层：`src/command/diff_plumbing.rs`（三命令共享）：`DiffTreeArgs`（`tree_a`/`tree_b`/`paths`(last=true)）→ 合成 argv `["diff","--old",a,"--new",b,"--",paths...]` → `DiffArgs::try_parse_from` → `command::diff::execute_safe`。**复用唯一 diff 引擎**（输出/退出码/rename/空白全一致）。
- 底层操作对象：对象库（读 tree，经 diff 引擎）。无 refs/网络/index/工作树写入。

## 实现历史

- 2026-06-30（GGT-11 diff-plumbing 部分，`grit-gap.md` 阶段 4-5）：与 `diff-index`/`diff-files` 同批新增；`repack`/`pack-objects` 为后续 Phase B。

## 当前状态

- 公开状态：已公开（`Commands::DiffTree`）。
- 测试：`tests/command/diff_plumbing_test.rs`（名称输出、退出码、两 tree 与 pathspec）。
- 用户文档：`docs/commands/diff-tree.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 明确不支持（`DEFER-DTR-01` 剩余） | `--stdin`、`-m` | `-c`/`--cc`、`--combined-all-paths`、`-z` 与 `-C`/`-C -C`/`--find-copies-harder` 已于 Wave AD `DFP-08` 随新命令 [`diff-pairs`](diff-pairs.md) 落地。 |

## Wave AD（2026-12-06，`DFP-08` / `#810`）

- 在 `DiffTreeArgs` 新增并实现 `-c` / `--cc` 合并提交多父 combined diff、`--combined-all-paths`（列出全部父提交原路径）、`-z` / `--null` NUL 终止输出（与新命令 `libra diff-pairs -z` 组成完整 plumbing 管线）以及 `-C[<n>]` / `-C -C` / `--find-copies` / `--find-copies-harder` 拷贝检测。

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 必须继续复用 `command::diff` 引擎，不得新建第二套 diff 实现。

- 2026-11-20（DIFF-01 / #775）：新增 `--format`/`--pretty` 单提交头渲染（`oneline`、裸 `%` 模板、`format:` 字面量；未知裸预设 `LBR-CLI-002`/129），头部与 raw/补丁体之间的空行按模板类型区分；回归：`diff_tree_format_subject`、`diff_tree_format_presets_and_no_commit_id`、`diff_tree_unknown_preset_and_custom_format`、`diff_tree_format_multiline_subject`、`diff_tree_format_delegated_and_quiet_interactions`、单测 `commit_subject_strips_gpgsig_and_joins_the_paragraph`。
- 2026-11-13（#478 LG-09，ADR-LG-06 第 2、4 条）：默认输出改为 Git 的非递归 raw（根 tree 的 blob/tree 条目，完整 40/64 位 OID，缺失侧 `000000`+全零 id），`-r` 递归 blob、`-t` 递归时附 tree 条目；新增单提交形式（`<commit>` 先输出提交 id，再与第一父提交非递归 diff）、`--no-commit-id`、`--root`（根提交对空 tree 全量创建）；`-p` 继续委托共享 diff 引擎并保留 id 行，raw 走 `diff_plumbing` 原生渲染。回归：`test_diff_tree_raw_and_patch_matrix`。
- 2026-11-30（FIX-FP-DTR / #529 & DIFF-02 / #810）：新增 `--stat`（单提交与双树 stat-only 及 `--stat -p` / `--no-commit-id --stat -p` 单次 `run_diff_for_service` 后依次输出 diffstat、空行与 patch，JSON/machine 保持既有 `"diff"` 信封，porcelain `diff --stat` 不变）与 `-M[<n>]`/`--find-renames[=<n>]`（raw 路径复用共享 `rename_detect::match_pairs`，委托路径传 `--find-renames=<score>`，未传 `-M` 时即使配置 `diff.renames=true` 仍保持 plumbing 默认不检测重命名；裸 `-M <c1> <c2>` 不吞第一个 tree-ish）。回归：`dtr03_*`（7 门）、`diff_tree_find_renames`（AC1–AC6 对照 Git）。
- 2026-12-01（DTR-02 / #555）：补齐 `DIFF_TREE_EXAMPLES` 的 `libra diff-tree <commit> --no-commit-id` 示例，并补齐迁入共享渲染器后的 `--no-commit-id` 全量回归（单提交 raw/patch 精确字节、`-s` 空输出退出 0、`--quiet` 空输出退出 1、双树输出不变、`--json` Pretty JSON 与 `--machine` NDJSON 快照、以及 raw/`-p` 两条 `--output <file>` 精确写入）。回归：`dtr02_*`（8 门，覆盖 A01–A12）。
- 2026-12-01（DTR-03 / #555）：转发 `--stat` 并复用 #544 共享渲染器隐藏标记 `--plumbing-stat-with-patch`（单次 `run_diff`，依次输出可选 commit id 头、diffstat、单个空行、patch；`--json`/`--machine` 不拼接文本；porcelain `diff --stat` 保持不变）；同步 `DIFF_TREE_EXAMPLES` 的 `--no-commit-id --stat -p HEAD` 示例并补齐 `--output <file>` 精确字节门 `dtr03_stat_patch_output_file_exact_bytes`。回归：`dtr03_*`（8 门，覆盖 A01–A11）。
- 2026-12-01（DTR-04 / #555）：在 `DiffTreeArgs` 新增 `--full-index` 并在 `execute_tree_delegated` 定向转发给共享 diff 引擎（`compare.rs` full-index 重写）；raw、`--json`、`--machine` 保持不变；同步 `DIFF_TREE_EXAMPLES`；t4103 setup 与 TC-3096/3097 真实结论待 DTR-05 钉版复跑判定。回归：`dtr04_*`（6 门，覆盖 A01–A12）。
- 2026-12-06（Wave AE `DFP-21` / `#855`）：新增 `--[no-]indent-heuristic`（后出现优先，覆写 `diff.indentHeuristic`；`t4061`）。
- 2026-12-08（Wave AG `DFP-03` / `#555` 收口）：交付完整 `DEFER-DTR-05` 选项面（`--stdin` 16 MiB 有界、`-m`、`--first-parent`、`--diff-merges`、`--always`、`--abbrev`/`--no-abbrev`、`--binary`、`--no-prefix`/`--src-prefix`/`--dst-prefix`、`--numstat`/`--shortstat`/`--summary`/`--compact-summary`/`--patch-with-raw`/`--patch-with-stat`、`-U`、`-R`、`--diff-filter`、`--no-ext-diff`、`--no-renames`、`--check`、`-a`/`--text`）并完成 `t4103`/`t4150` 端到端双后端验证。
