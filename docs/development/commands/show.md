# `libra show` 开发设计

## 命令实现目标

`libra show` 的目标是展示提交、tag、tree 或 blob 对象内容，并按对象类型选择合适的人类可读输出。实现需要处理 annotated tag、pager、diff 文件名展示（`--name-only`）、大文件/二进制摘要和结构化错误。

## 对比 Git 与兼容性

- 兼容级别：`partial`。object/commit display、`--name-only`、`--name-status`、`--raw`、`--stat`、`--patch-with-stat`（先 diffstat 块再完整 patch，Git 对 `-p --stat` 的旧式同义词；复用 `--stat` 的 `show_diffstat` 与默认 patch 渲染）、`--summary`（仅创建/删除文件的 mode 摘要，复用 `generate_diff` 输出并解析 `new file mode`/`deleted file mode`，与 `diff --summary` 同一子集，不做 rename/copy/mode-change 检测）、`--oneline`、`--pretty=<fmt>`、`--format=<fmt>`（`--pretty` 的别名）、`--abbrev-commit`/`--no-abbrev-commit`（切换 header 哈希缩写）和 path filters 已支持；`--pretty` 复用 log 的 `CommitFormatter`（`oneline`/`format:<tmpl>`/`tformat:<tmpl>`/自定义模板 + 命名预设 `short`/`full`/`fuller`/`reference`/`raw`，经 log 的 `FormatType::Preset`，见 log.md）；`medium` 映射默认 Full。`--raw` 选择原始 diff 格式（`:<old-mode> <new-mode> <old-sha> <new-sha> <status>\t<path>`，id 缩写 7 位，与 `--pretty=raw` 预设不同），经 `raw_diff_lines_for_commit` + 纯函数 `build_raw_lines`：从 commit 与首父 tree 的 `get_plain_items_with_mode` 独立构建 mode-aware 变更集（path 排序；两侧 `(mode,id)` 不同即 `M`，故同 blob 的 mode-only 变化也报告，见下方专门行）。

- 路径匹配（**FIX-AD-01**）：人读与 JSON 两条路径均经共享 `PathspecSet` 匹配——`show_effective_paths`/`show_pathspec_set` 把 spec 展开为具体的 changed paths；匹配为空时不再回退为「无过滤」（人读不渲染 diffstat）。`-- <PATHS>...` 无 revision 时由 `cli.rs` 的 `rewrite_show_pathspec_separator_args` 注入隐藏哨兵（`SHOW_PATHSPEC_SEPARATOR_FLAG`），`execute_safe` 将首 positional 归为 pathspec 并补 `HEAD`；无 `--` 的不可解析 token 仍报 `bad revision`。`--literal-pathspecs` 下按字面。回归 `test_show_pathspec_glob_filters_stat` / `test_show_separator_pathspec_implies_head`。
- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。

In show, colons inside a ^{/pattern} search are not path separators, and a :/pattern search names a commit, so format.pretty applies as in Git.


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/show.rs`。参数/子命令类型包括：`ShowArgs`；输出、错误或状态类型包括：`ShowOutput`、`ShowCommitData`、`ShowFileChange`、`ShowTagData`、`ShowTreeData`、`ShowTreeEntry`、`ShowBlobData`；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/show.rs"]
    B --> C["参数模型<br/>ShowArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Blob / Commit / TreeItem / TreeItemMode"]
    D --> F["输出与错误<br/>ShowOutput / ShowCommitData / ShowFileChange / ShowTagData / ShowTreeData / ShowTreeEntry / ShowBlobData"]
    E --> G["副作用边界<br/>只读命令，无持久化写入"]
```

- 底层操作对象：`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`Tree`（由索引或对象遍历生成的目录树对象）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ClientStorage`（本地/分层对象存储读写入口）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`ObjectType`（blob/tree/commit/tag 类型分派）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 2026-12-01（issues/979 I979-01，ADR-I979-01/02/03）：`FormatType::Custom` 携带 `Terminator::{None, Newline}`（`format:` → `None`，`tformat:`/裸模板 → `Newline`）；`display_commit_info` 直接读取 `format_type` 的 `Terminator`，在 `--no-patch`/header-only 路径下对 `format:` 不追加终止换行（`show -s --pretty=format:%b` 在无正文提交上为 0 字节，有正文 `%b` 与 `%B` 语义保持不变）。回归：`command::show_test::{format_body_without_body_is_zero_bytes, format_subject_has_no_trailing_newline, tformat_subject_has_one_trailing_newline, format_alias_matches_pretty_format, default_output_unchanged_by_terminator_work, oneline_output_unchanged_by_terminator_work, format_raw_body_single_commit_keeps_newline, bare_template_subject_has_one_trailing_newline, format_alias_has_no_trailing_newline, pretty_format_has_no_trailing_newline}`。
- 2026-12-01（DIFF-11 / #913）：经共享 `log::generate_diff` 为 `show` 的补丁 hunk 头（`@@ ... @@ <func>`）附加默认函数上下文（不读取按路径 diff driver 的 `diff.<driver>.xfuncname`，`DEFER-DIFF-15`）。回归：`log_test::log_p_and_show_emit_hunk_function_context`（AC3）。
- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-06 `1593a844`（`feat(show): add --name-status diff display mode`）：新增 `--name-status`（字段 `name_status`），按 `A`/`M`/`D` 状态字母 + tab + 文件名输出。该提交曾在一次 reconcile 中从工作树丢失，已于 2026-06-18 依据原提交 diff 恢复（含两条端到端测试与文档）。
- 2026-05-15 `aaf16f28`（`feat(show): route human output through pager`）：功能演进：route human output through pager；该节点扩展了当前命令可用的参数或行为。
- 2026-06-07 `5a5e5fcb`（`fix(show): summarize large and binary blobs`）：实现修正：summarize large and binary blobs；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-07-09（plan-20260708 P0-06）：stdout 下游提前关闭时经全局入口与 `Pager` 输出层静默正常终止，不打印 panic/backtrace/`Broken pipe` 诊断。回归覆盖：`compat_broken_pipe_output`。
- 2026-07-09（plan-20260708 P1-04）：`show --pretty/--format` 复用扩展后的 `CommitFormatter`，获得 `%b`/`%B`/`%n`/ASCII/control `%xNN`/`%%`/`%aI`/`%cI`/`%at`/`%ct`/`%D`/`%m`/color placeholders；`show -s --format=<tmpl>` 与 Git 逐字节对齐的用例纳入 `compat_pretty_format_placeholders`，`%C...` 颜色占位符按全局 `--color` 策略输出。
- 2026-07-11（plan-20260708 P1-05d）：`show` 与 Git 一样继承 `format.pretty` 和 `log.date`；新增显式 `--date` 覆盖配置。两键复用 `src/command/log/config.rs` 的严格 local→global→system 读取器，配置错误在 pager/对象输出前 fail-closed，JSON schema 与值保持配置免疫。默认 commit/tag 日期改走共享 `format_timestamp_with`，不再由 show 私有 RFC2822 分支绕开日期模式。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`CSN-04`/`GIC-02`）：接入 `i18n.logOutputEncoding` 与 `core.quotePath`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/show.md`。
- Synopsis：`libra show [OPTIONS] [OBJECT] [PATHS]...`。
- 公开参数/子命令包括：`[OBJECT]`、`-s, --no-patch`、`--oneline`、`--pretty <FORMAT>`、`--format <FORMAT>`、`--abbrev-commit`、`--no-abbrev-commit`、`--name-only`、`--name-status`、`--stat`、`--patch-with-stat`（先发 `show_diffstat` 的 diffstat 块、空行、再发默认 patch；置于输出分支链首位，受 `-s`/`--no-patch` 抑制；复用既有 `--stat` 与默认 patch 渲染，与 `show --stat` 的 diffstat 逐字一致）、`--summary`（创建/删除文件的 mode 摘要，复用 `generate_diff` 输出解析，等同 `diff --summary` 子集）、`--no-expand-tabs`/`--no-notes`/`--no-mailmap`/`--no-show-signature`（接受式 no-op：Libra 的 show 从不展开 tab、从不内联显示 notes、从不应用 mailmap、从不内联显示提交签名；四个字段解析后不被读取。Git 的反向 `--expand-tabs`/`--notes`/`--mailmap`/`--show-signature` 未实现）、`[PATHS]...`。`--pretty=<fmt>`/`--format=<fmt>` 经 `parse_pretty_format` + `CommitFormatter` 渲染 commit header（abbrev=7），支持与 `libra log --format` 同源的自定义占位符（含 `%b`/`%B`/`%n`/ASCII/control `%xNN`/`%%`/`%aI`/`%cI`/`%at`/`%ct`/`%D`/`%m`/color）；随后照常输出 diff（`-s` 时仅输出 header）。`--abbrev-commit` 把默认 header 的 `commit <hash>` 缩写为 7 位，`--no-abbrev-commit`（经 clap `overrides_with` 与 `--abbrev-commit` 互为最后一个生效；读 `abbrev_commit` 字段，`no_abbrev_commit` 不直接读取）显示完整（未缩写）哈希，完整哈希为默认故单独为 no-op。

- 树对象输出（ADR-LG-05 第 3 条，LG-06）：`show` 接受裸树 id、`<rev>^{tree}` 与 `<rev>:<dir>`，人类输出为 `tree <用户名字>`、空行、按树顺序的条目名（子树带 `/`、不递归），不再打印 `mode type oid<TAB>name`；`--json` 的 `ShowTreeData` 条目结构不变。`<rev>:<file>` 仍输出 blob 内容，`<rev>^{commit}`/tag 剥离路径回归不变。
- 默认布局（ADR-LG-05，LG-05）：默认 header 在 `Date:` 行与缩进消息之间保留空行（`Date:   ...\n\n    <msg>`）；`--oneline`/`--pretty`/`--format` 由 clap `overrides_with_all` 按 argv 顺序后者生效（不再互斥）。
- P1-05 展示默认：commit/tag 人类输出未显式指定格式时读取 `format.pretty`，未显式指定日期时读取 `log.date`；CLI `--oneline`/`--pretty`/`--format` 与新增的 `--date` 始终优先。`medium` 保持默认完整 commit id；tree/blob/`REV:path`、quiet 验证与 JSON 不读取这两项 commit 展示配置。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | `--pretty`/`--format`（别名）、`--abbrev-commit` 已公开（复用 log 的 `CommitFormatter`/`parse_pretty_format`；`--abbrev-commit` 缩写默认 header 的 commit 哈希，`--no-abbrev-commit` 经 `overrides_with` 撤销得完整哈希）。带集成测试（`show_format_aliases_pretty_and_abbrev_commit_shortens_hash`）。 |
| ✅ 已实现 | `--summary`（创建/删除文件的 mode 摘要）。`format_show_summary` 解析 `generate_diff` 输出里的 `new file mode`/`deleted file mode` 行，渲染 ` create mode <mode> <path>` / ` delete mode <mode> <path>`，与 `diff --summary` 同一子集（不含 rename/copy/mode-change）。带单元测试 `format_show_summary_reports_only_created_and_deleted_files` + 集成测试 `test_show_summary_reports_created_files`。 |
| ✅ 已实现 | `--patch-with-stat`（先 diffstat 块、空行、再完整 patch，Git 对 `-p --stat` 的旧式同义词）已实现，带集成测试 `test_show_patch_with_stat_emits_stat_then_patch`（断言 stat 在 patch 之前、含 `diff --git`、diffstat 块与 `show --stat` 逐字一致）。 | 复用既有 `show_diffstat` + 默认 patch，故 diffstat 的格式/计数与 `show --stat` 一致（其与 git 的既有差异不在本项范围内）。 |
| ✅ 已实现 | `--raw` diff 格式 | `raw_diff_lines_for_commit` 渲染 `:<old-mode> <new-mode> <old-sha> <new-sha> <status>\t<path>`：从 commit 与首父 tree 的 `get_plain_items_with_mode` 各建 `BTreeMap<path,(mode,id)>`，纯函数 `build_raw_lines` 取两侧路径并集（path 排序）分类——仅在 new=Added、仅在 old=Deleted、两侧 `(mode,id)` 不同=Modified（**mode-aware**：同 blob 但 mode 变化也算 M，与 git 一致，可达于从 Git 导入的历史；libra 自身 `add` 暂不追踪已跟踪文件的 mode-only 变化）。mode 用 `TreeItemMode::to_bytes`，id 缩写 7，缺失侧填 `000000`/`0000000`，pathspec 经 `is_sub_path` 过滤。与 git 差分验证 modify(100644)/add(100755 可执行)/delete 一致；`build_raw_lines` 含 mode-only 单元测试，集成测试 `test_show_raw_diff_format`。（命名 pretty 预设见 log.md。） |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-23（LS-23 / #857）：新增 `show --patience`/`--anchored=<text>`，`show_patch` 在置位且无路径过滤时经 clap 构造 `DiffArgs` 调 `run_diff_for_service`，与 `libra diff` 同选项逐字一致。回归：`show_patience_and_anchored_reuse_diff_engine`（AC1/AC2）。

- 2026-11-23（LS-33 / #966）：新增 `show --word-diff[=<mode>]`/`--word-diff-regex`/`--color-words[=<re>]`，`show_patch` 在无路径过滤时经 `run_diff_for_service_word_diff(args, color)` 渲染，与 `libra log -p`/`libra diff` 同选项逐字一致。回归：`show_word_diff_and_color_words`（AC1–AC7）。

- 2026-11-23（LS-24 / #858）：新增 `--color-moved[=<mode>]`/`--no-color-moved`/`--color-moved-ws`。
- 2026-12-05（LSD-04 / #857 & LSD-05 / #858，Wave AA）：修复 `show_patch` 提前返回遮蔽 `--patience`/`--anchored` 的死代码回归，`ShowArgs::anchored` 改为可重复 `Vec<String>` 并在普通提交、根提交与 pathspec 过滤上统一转发到共享 diff 引擎；新增前置 `validate_color_moved_args` 校验 `--color-moved`/`--color-moved-ws`（非法值报 `LBR-CLI-002`，不再 `unwrap_or_default()`），并在 `--word-diff`/`--color-words`/`--word-diff-regex` 启用时对普通/根/pathspec 提交一律使 `--color-moved` 不生效（补全 `command::show_test::color_moved_with_word_diff` 与 `show_patience_anchored_matches_git_tc1302`）。

- 2026-11-23（LS-25 / #862）：新增 `show --textconv`/`--no-textconv`（默认启用 textconv）；无路径过滤时经 `run_diff_for_service`（argv 带 `--textconv`/`--no-textconv`）渲染，正文与 `libra diff` 同选项一致。回归：`show_textconv_and_no_textconv`（AC1–AC5）。

- 2026-11-23（LS-34 / #973）：新增 `show --diff-filter`，复用 `DiffFilter::allows`；patch 经 `run_diff_for_service` 的 `--diff-filter` argv 过滤，全部文件被过滤时整条输出为空；name-status 逐条按状态过滤。回归：`show_diff_filter_selects_files`（AC1–AC4）。

- 2026-11-23（SA-06 / #731）：`--pretty=format:`/`--format=format:` 采用 Git 的分隔语义——`--no-patch` 时不再无条件追加结尾换行（`format:` 模板结果即全部输出），有补丁/统计块时保留分隔换行；`tformat:`、隐式模板与命名预设保持终止换行（#731 之外的字节对照登记 `DEFER-SA-15`）。回归：`cherry_pick_empty_drop_show_message_matches_git`（AC1–AC3，`cherry-pick --empty=drop` 后 `show --no-patch --pretty=format:%B` 与 Git 字节一致）；`show_test` + `cherry_pick_test` 132/132。
- 2026-12-05（Wave AB：`SAA-07` #731）：补齐并验证 `DEFER-SA-15` 矩阵（`cherry-pick --empty=drop/keep`、`tformat:`、隐式 `--format=%B`、`medium`、`oneline`、`--stat`/patch 分隔符），修复 `show --pretty=format:%B` 相对 Git 2.56.0 多出一个尾随换行的偏差，关闭 `DEFER-SA-15`。

## Issue #1043 修订路径、Quiet 与索引契约

show normalizes ./ in revision paths before the tree lookup

只有 `./` 与 `../` 前缀由 `resolve_show_path_prefix` 在查树前按 `cur_dir`/`worktree` 解析；越出工作树在加载 revision/tree 前以 `LBR-CLI-003` 非零失败且 stdout 为空，未带前缀的中间 `..` 保持字面。人读（`show_commit_file`）、quiet（`validate_commit_file`）与 JSON（`collect_commit_file_output`）共用同一入口。

show --quiet with --format still prints the format and suppresses the diff

`--quiet` 先完成 `validate_show_quiet`（含补丁/对象校验），再仅对 commit 对象配合显式 CLI `--format`/`--pretty`/`--oneline`（含 `--pretty=medium`）渲染提交头并抑制 diff（即便叠加 `--stat`/`--name-only`/`--name-status`/`--raw`/`--patch-with-stat` 也只输出提交头，登记为与 Git 的有意差异）。裸 `--quiet`、仅配置 `format.pretty` 以及附注标签、树、blob 均输出空 stdout。

show :path reads the index blob

人读、quiet 与 JSON 三条路径共用 `map_index_spec_error`：`InvalidReference` 保持原文映射 `LBR-CLI-003`（不再改写为 `bad revision`）；`ReadFailure`（含截断或损坏的 `.libra/index` 加载失败）映射 `LBR-IO-001`（不宣称该路径返回 `LBR-REPO-002`）；`CorruptReference` 映射 `LBR-REPO-002`。

- 2026-12-06（Wave AC `CSN-10` / `LSD-11`）：① `CSN-10` 新增 `--show-signature`（与 `--no-show-signature` 末次生效，覆盖 `log.showSignature`），人类模式展示验签诊断并在 `--json` 输出结构化 `signature` 对象；② `LSD-11` 分页器对齐 Git 优先级 `GIT_PAGER` > `core.pager` > `PAGER` > `less`、默认注入 `LESS=FRX`/`LV=-c` 及 `""`/`"cat"` 绕过。

- 2026-12-06（Wave AD `DFP-15` / `LSD-06`）：① `DFP-15`（`#841`）接入统一 `--color-moved` `blocks`/`dimmed-zebra`/`zebra`/`plain`、`diff.colorMoved` 与 `MIN_ALNUM_COUNT=20` 回退；② `LSD-06`（`#862`）支持原始二进制 `<rev>:<path>` 的 `--textconv`/`--no-textconv`（`TC-1332`/`TC-1333`）。
- 2026-12-06（Wave AE `DFP-28` / `#913`）：提交补丁渲染接入按驱动 `diff.<driver>.xfuncname`/`funcname` 块头函数名规则。
## Wave AF（2026-12-07，`LSD-22` / `LSD-25` / `LSD-26`）

- 新增 `--full-diff`、`--no-color-moved-ws` 与全模式 `--diff-filter`（含根提交与 exit-129 诊断）。
