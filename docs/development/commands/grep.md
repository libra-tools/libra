# `libra grep` 开发设计

## 命令实现目标

`libra grep` 的目标是在已跟踪文件或指定范围内搜索文本模式。实现需要覆盖仓库内搜索、未跟踪/无仓库模式、忽略规则、输出格式、byte offset、上下文行、扩展正则、深度限制（`--max-depth`）与 Git grep 退出码（命中 0、无命中 1、命令错误 2）；函数行显示（`-p`/`--show-function`）已按 Git 对齐。

## 对比 Git 与兼容性

- 兼容级别：`partial`。tracked/index/tree/positional-rev search 与常用匹配/count/list/line flags 已支持；仓库搜索与 `--no-index` pathspec 均经共享 `utils::pathspec::PathspecSet` 支持普通路径/目录前缀、默认通配符、`:(top)`、`:(exclude)`、`:(icase)`、`:(literal)`、`:(glob)`（`--no-index` 重叠根只搜索一次，`--` 后缺失的字面路径按无匹配处理）；位置 `<rev>` 支持 commit/tag/tree/`<rev>:<path>`/blob 并输出 `<rev>:` 前缀（给出任何有效模式记号后所有位置参数均按修订或路径分类，附 Git 歧义/`--` 诊断）；`-A`/`-B`/`-C` 上下文行、`-E`/`-G` 正则别名（`-P` 经 `fancy-regex` 支持）、`-a`/`-I` 二进制控制、`--heading`/`--break`、`-z`/`--null`、`-m`/`--max-count`、`-o`/`--only-matching`、`--untracked`（worktree 搜索额外纳入未跟踪、非忽略文件；`--no-exclude-standard` 时也纳入被忽略文件）、`--no-index`（无仓库、递归遍历文件系统、默认不套用 ignore；`--exclude-standard` 时套用标准忽略规则——仓库内以工作树根为判定根、仓库外以每个遍历根为判定根）、`--[no-]exclude-standard`（只对 `--no-index`/`--untracked` 有意义；对已跟踪内容使用是用法错误，退出 2）、`--max-depth <DEPTH>`（每个 pathspec 下最多下降 DEPTH 层目录；无 pathspec 时相对搜索根；负值=无限制）已支持。退出码遵循 Git grep 合同：命中 0、无命中 1 且不打印错误诊断、grep 命令层错误 2；仓库预检错误仍走 Libra 标准 fatal 退出码。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/grep.rs`、`src/command/grep/argv.rs`（基于根命令元数据的原始 argv 预扫描、`-e`/`-f` 值附着重写、`(`/`)` 隐藏旗标改写与位置参数后运算符拦截）与 `src/command/grep/expr.rs`（Git 兼容模式表达式解析树、右结合 OR 右脊 `--all-match` 收集与短路求值）。参数/子命令类型包括：`GrepArgs`、`argv::GrepArgvResolution`、`expr::Expr`；输出、错误或状态类型包括：`GrepOutput`；主要执行函数包括：`execute`、`execute_safe`、`execute_safe_with_resolution`（含位置 `<rev>` 分类与修订树/blob 搜索）。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/grep.rs"]
    B --> C["参数模型<br/>GrepArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Index / .libra/index / Blob / Commit"]
    D --> F["输出与错误<br/>GrepOutput"]
    E --> G["副作用边界<br/>只读命令：仅读取索引/对象，不写入"]
```

- 底层操作对象：`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`Tree`（由索引或对象遍历生成的目录树对象）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-04-05 `45291721`（`feat(grep): add git-like grep support (#336)`）：基础实现节点：add git-like grep support (#336)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-05 `01997f50`（`feat(grep): add --untracked to also search untracked, non-ignored files`）：曾添加 `--untracked`，但被 `900c062`（`Update integration`）回退（[[goal_loop_work_vanished]] 模式）。
- 2026-06-26 (#160)：重新落地 `--untracked`。`get_search_files` 新增分支 → `get_working_tree_files_with_untracked`（tracked ∪ `list_workdir_files()` 的未跟踪-非忽略，按路径排序，`blob_hash: None` 从磁盘读取）；`conflicts_with = "cached"`；`--tree` 同用时运行期报错。
- 2026-06-05 `0e22f00d`（`feat(grep): add --no-index to search the filesystem without a repository`）：曾添加 `--no-index`，但被 `900c062`（`Update integration`）回退（[[goal_loop_work_vanished]] 模式）。
- 2026-06-26 (#161)：重新落地 `--no-index`。新增 `get_no_index_files`（`walkdir` 递归 + `pathdiff` 显示路径 + `SearchFile.read_override` 绝对路径读取）；`SearchFile` 新增 `read_override: Option<PathBuf>`；`execute_safe` 在 `no_index` 时跳过 `require_repo`；`cli.rs` 对 `Grep{no_index}` 用 `CommandPreflight::none()`（绕过 hash-kind preflight，仓库外可用）；`no_index` 字段设为 `pub` 以便 preflight 读取。`conflicts_with_all=[cached,untracked,tree]`。
- 2026-06-05 `e3bfe11`（`feat(grep): add -A/-B/-C context lines with group separators`）：曾添加 `-A`/`-B`/`-C` 上下文行与分组分隔符；该批改动一度被 `900c062`（`Update integration`）回退，现已重新实现并补齐测试（见「上下文行」已实现项）。
- 2026-06-05 `2d471be`（`feat(grep): add --heading/--no-heading, --break, and -z/--null output formats`）：曾添加 `--heading`/`--no-heading`、`--break` 与 `-z`/`--null` 输出格式；该批改动一度被 `900c062`（`Update integration`）回退，现已重新实现并补齐集成测试（见「当前状态」与缺口表中标记为「✅ 已实现」的三行）。
- 2026-06-05 `e8151a5`（`feat(grep): add -a/--text and -I binary-file handling`）：曾添加 `-a`/`--text` 与 `-I` 二进制文件处理；该批改动一度被 `900c062`（`Update integration`）回退，现已重新实现（见「强制文本搜索」「忽略二进制文件」已实现项）。
- 2026-06-05 `3e17784`（`feat(grep): accept -E/-G as regex aliases and decline -P/--perl-regexp (129)`）：曾添加 `-E`/`-G` 正则别名并按当时 Libra CLI usage 码拒绝 `-P`/`--perl-regexp`；该批改动一度被 `900c062`（`Update integration`）回退。当前 `-E`/`-G` 已重新实现，`-P` 继续显式拒绝，但 P1-03 后按 Git grep 命令错误退出 2。
- 2026-06-07 `6d60ee03`（`fix(grep): close compatibility plan gaps`）：实现修正：close compatibility plan gaps；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-07-09（plan-20260708 P0-06）：stdout 下游提前关闭时经全局入口与 `Pager` 输出层静默正常终止，不打印 panic/backtrace/`Broken pipe` 诊断。回归覆盖：`compat_broken_pipe_output`。
- 2026-07-09（plan-20260708 P1-01）：仓库模式（working tree / `--cached` / `--tree` / `--untracked`）文件枚举切到共享 pathspec matcher，支持 `top`/`exclude`/`icase`/`literal`/`glob` magic；`--no-index` 保持纯文件系统路径根语义。回归覆盖：`compat_pathspec_magic`。
- 2026-07-09（plan-20260708 P1-03）：`grep` 退出码对齐 Git grep：命中 0、无命中 1 且静默、命令层错误 2；`-P`、非法正则、缺失 pattern 文件、无效 `--tree` 修订等 `run_grep` 错误统一覆写为 2。回归覆盖：`compat_machine_porcelain_contract`。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/grep.md`。
- Synopsis：`libra grep [<options>] [<pattern>] [<pathspec>...]`。
- 公开参数/子命令包括：位置参数 `<PATTERN>`（可选，`pattern`）、位置参数 `<PATHS>...`（`pathspec`）、`-e, --regexp <PATTERN>`、`-f, --file <FILE>`、`--all-match`、`-F, --fixed-string`、`-E, --extended-regexp`、`-G, --basic-regexp`、`-P, --perl-regexp`（拒绝，退出 2）、`-i, --ignore-case`、`-c, --count`、`-l, --files-with-matches`、`-L, --files-without-matches`、`-n, --line-number` / `--no-line-number`、`-w, --word-regexp`、`-v, --invert-match`、`-b, --byte-offset`、`-A, --after-context <NUM>`、`-B, --before-context <NUM>`、`-C, --context <NUM>`、`-a, --text`、`-I`、`--tree <REVISION>`、`--cached`、`--heading`/`--no-heading`、`--break`/`--no-break`、`-z, --null`、`-m, --max-count <NUM>`、`-o, --only-matching`、`--exclude-standard`/`--no-exclude-standard`、`--full-name`、`--max-depth <DEPTH>` 等。`-m`/`--max-count` 接受有符号整数 `Option<i64>`（负值表示不限，`0` 不匹配退出 1），在 `search_in_content` 展开上下文之前按文件截断选中命中列表，因此达到上限后最后一个命中的 `-A`/`-C` 后文上下文照常输出，上限之后的命中行若落入后文上下文窗口则按上下文行（`-`）输出（对齐 Git）；`-o`/`--only-matching` 用 `matcher.find_iter` 把每个匹配行展开为逐个匹配子串（每个匹配一行，上下文行被丢弃；`-b` 时输出每个匹配的行内字节偏移 `m.start()`，与 Libra 既有的行内 `-b`（首个匹配的行内偏移）一致）。
- P1-01 后，仓库内 pathspec 通过 `compile_repo_pathspecs` 统一解析，`get_working_tree_files` / `get_index_files` / `get_tree_files` / `get_working_tree_files_with_untracked` 共享同一 matcher；exclude-only pathspec 表示“全部路径再排除”。
- P1-03 后，`grep` 命中退出 0、无命中退出 1 且 stderr 静默、命令层错误退出 2；该契约同时适用于 human 与 JSON/machine 错误 envelope 的进程退出码。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | 上下文行 `-A`/`-B`/`-C` | 已重新实现：`-C` 为两侧默认，`-A`/`-B` 分别覆盖；上下文行在 JSON 中带 `is_context=true`，人类输出用 `-` 分隔符并在不相邻分组间打印 `--`；`total_matches`/`--count` 只计真实匹配。带单元测试（`search_in_content` 上下文）与集成测试。 |
| ✅ 已实现 | 扩展/基本正则 `-E`/`-G` | 已重新实现：作为别名接受（Libra 的 `regex` 引擎默认即 ERE 近似；`-G` 不做严格 BRE 翻译，属有意近似）。 |
| ✅ 已实现（拒绝） | Perl 正则 `-P` | 已重新实现：显式拒绝并以退出码 2 返回 `grep -P/--perl-regexp is not supported`（Git grep 命令错误）。带集成测试与 `compat_machine_porcelain_contract` 退出码守卫。 |
| ✅ 已实现 | 显示函数 `-p`/`--show-function` | 按 ADR-GP-06 对齐 Git 函数行：`GrepAttributeReader::diff_state` 按来源规则解析 `diff=<driver>`，搜索前预编译全部 `diff.<driver>.xfuncname`/`funcname`（支持多行 `!` 排除，末行否定或无效正则在输出前以 `LBR-CLI-002`/退出 2 拒绝）；`-B`/`-C` 上下文内函数行就地转为 `=`，命中行本身为函数头时不重复输出，`-o -p` 输出函数头匹配片段（`--column` 输出实际 1-based 列号），JSON `matches[]` 含 `is_function: true` 且不计入 `total_matches`。 |
| ✅ 已实现 | 最大深度 `--max-depth <DEPTH>` | 在 `get_search_files` 收集后由 `apply_max_depth` 统一过滤：把 pathspec 归一化到与文件路径同一形态（tracked/index/tree 用 `to_workdir_path` 的 workdir-relative；`--no-index` 用相对 cwd 的 display 形态），`within_max_depth` 按 `components(file) - components(spec) - 1`（clamp 0；无 pathspec 且无合成作用域时 `components(file) - 1`）算深度，文件命中**任一** pathspec 的深度 ≤ DEPTH 即保留。pathspec 恰好命名某文件→深度 0 必留；负 DEPTH 或未给=不过滤。GR-02（ADR-GR-02）后：无 pathspec 时仓库模式搜索限定到当前目录（合成 `:/<cwd-rel>` 前缀 pathspec），故深度从**当前目录**度量（与 git 一致）；仓库根执行无 pathspec 时合成前缀为空=匹配全部，深度仍从根度量，行为不变。带集成测试 `test_grep_max_depth_limits_directory_descent`（根目录）与 `test_grep_max_depth_from_subdirectory`（S8）。 |
| ✅ 已实现 | 子目录作用域、相对显示与 `--full-name`（GR-02，ADR-GR-02/03） | 仓库模式（默认/`--cached`/`--untracked`/`--tree`）在无正向 pathspec 时通过 `scoped_repo_pathspecs` 合成当前目录前缀（`:/<cwd-rel>`，仓库根时为空=匹配全部，行为逐字节不变；exclude-only pathspec 会保留并叠加作用域）；人读输出（普通、`-l`、`-L`、`-c`、`--heading`、`-z`）统一经 `display_path` 转当前目录相对（`workdir_to_current`，当前目录之上显示 `../`），`--full-name` 恢复工作树根相对；JSON `path` 保持工作树根相对（ADR-GR-03）；`--no-index` 显示不变。公开行为变化（子目录默认作用域变窄）已在 EN/zh 文档、`COMPATIBILITY.md` 与 dev 文档登记。带集成测试 `test_grep_subdirectory_scope_matrix`（S1-S4/S6/S9）、`test_grep_subdirectory_output_modes_relative_paths`（S7）、`test_grep_full_name`（S5）、`test_grep_json_paths_stay_worktree_relative`（S10）、`test_grep_t7810_inside_repo_with_no_index_tc1596`（S11）。 |
| ✅ 已实现 | 搜索未跟踪文件 | `--untracked` 已重新落地（#160，原 `01997f50` 被 `900c062` 回退）：worktree 搜索时除 tracked 外，还纳入 `util::list_workdir_files()` 返回的未跟踪、非忽略文件（`get_working_tree_files_with_untracked`：tracked ∪ 未跟踪-非忽略，按路径排序，均从磁盘读取）；`--no-exclude-standard` 时改用 `util::list_workdir_files_unfiltered()`（含被忽略文件）。与 `--cached` 冲突（clap 129），与 `--tree` 同用为运行期命令错误（LBR-CLI-002，退出 2）。与 git 差分验证（tracked+untracked，排除/包含 ignored）。带集成测试 `test_grep_untracked_searches_untracked_non_ignored_files` 与 `test_grep_exclude_standard_matrix`（E3/E5）。 |
| ✅ 已实现 | 无仓库文件系统搜索 | `--no-index` 已重新落地（#161，原 `0e22f00d` 被 `900c062` 回退）：`get_no_index_files` 用 `walkdir` 从给定路径（或 cwd）递归遍历，纳入每个常规文件（默认**不**套用 ignore，与 git 一致；跳过 `.git`/`.libra` 目录与符号链接），显示路径相对 cwd（`pathdiff`），内容经 `SearchFile.read_override`（绝对路径）读取。`cli.rs` preflight 对 `Grep{no_index}` 返回 `CommandPreflight::none()`、`execute_safe` 跳过 `require_repo`，故仓库外可用。`conflicts_with_all = [cached, untracked, tree]`。与 git 差分验证（仓库外递归、路径参数、仓库内含 ignored）。带集成测试 `test_grep_no_index_searches_filesystem_without_repository`、`test_grep_no_index_searches_ignored_files_inside_repo`。 |
| ✅ 已实现 | 忽略规则选择 `--exclude-standard`/`--no-exclude-standard` | 一对 last-one-wins flag（clap `overrides_with`，语义同 `--heading`/`--no-heading` 对）。只对 `--no-index`（默认包含忽略，`--exclude-standard` 时排除）与 `--untracked`（默认排除忽略，`--no-exclude-standard` 时包含）生效；已跟踪内容（默认/`--cached`/`--tree`）使用任一是用法错误 `--[no-]exclude-standard cannot be used for tracked contents`（`command_usage` + `CliInvalidArguments`，退出 2；Git 为 die 128，登记为有意差异）。`--no-index --exclude-standard` 在 `get_no_index_files` 内对每个遍历条目做忽略判定（判定根 ADR-GR-01：仓库内=工作树根，仓库外=每个遍历根，只读遍历根及其子目录的 `.gitignore`/`.libraignore` + `core.excludesFile`，不读 `info/exclude` 与遍历根之上的文件）；被忽略目录整体剪枝。带集成测试 `test_grep_exclude_standard_matrix`（E1-E9）、`test_grep_exclude_standard_rejected_for_tracked_contents`（E6）、`test_grep_no_index_exclude_standard_outside_repo`（E7）。 |
| ✅ 已实现 | 文件名分组标题 `--heading`/`--no-heading` | 已重新实现：`--heading` 把文件名作为独立标题行打印，匹配行去掉每行文件名前缀；`--no-heading` 为默认。带集成测试（`test_grep_heading_groups_matches_under_file_name`）。 |
| ✅ 已实现 | 文件分组空行 `--break`/`--no-break` | 已实现：`--break` 在不同文件的匹配之间插入空行（保留每行前缀，与 Git 一致）；`--no-break` 为默认。带集成测试（`test_grep_break_inserts_blank_line_between_files`）。 |
| ✅ 已实现 | NUL 分隔输出 `-z`/`--null` | 已重新实现：所有字段分隔符（文件名、行号）改为 NUL，行仍以换行结束；`-lz`/`-Lz` 用 NUL 终止文件名且不输出换行，`-cz` 输出 `path\0count`。带集成测试（`test_grep_null_separates_fields_with_nul_byte`）。 |
| ✅ 已实现 | 强制文本搜索 `-a`/`--text` | 按 Git 语义强制按文本搜索二进制文件，与 `-I` 互覆盖（后出现者生效）。 |
| ✅ 已实现 | 忽略二进制文件 `-I` | 静默忽略二进制文件（无 stderr 告警），与 `-a`/`--text` 互覆盖（后出现者生效）；默认行为已对齐 Git（输出 `Binary file <path> matches`，不再产生 `skipped binary file` 告警）。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-13（#478 LG-14，ADR-LG-09）：`--fixed-strings` 为 `-F` 正式长名，单数 `--fixed-string` 保留为隐藏别名；`-P/--perl-regexp` 接入 `fancy-regex 0.16.2`（MIT，syntect 已用同版本），支持环视/反向引用，回溯上限 250k、模式长度上限 32 KiB；`\K`、递归 `(?R)`/`(?n)`、`(*VERB)` 为用法错误；grep 默认方言保持既有 ERE，`--basic-regexp` 显式 BRE。`log/rev-list --grep` 共用同一编译/匹配器。测试：`test_grep_pattern_types_matrix`、`test_log_perl_regexp_grep`、`utils::grep_pattern` 7/7。

- 2026-11-13（#478 LG-15，ADR-LG-08 第 1 条）：`-e`/位置模式 + `--and`/`--or`/`--not`/`(` `)` 组成表达式（`ExprToken` 扫描 argv 保序，递归下降解析；优先级 `--not` > `--and` > `--or`，相邻操作数隐式 `--or`；`(`/`)` 从 pathspec 中剔除；`-f` 文件模式退化为隐式 OR）；每个输出行按表达式求值，`-v` 仍否定整体；语法错误为 `LBR-CLI-002` 且零输出。测试：`test_grep_boolean_expressions_matrix`（O1–O4/O6、t7810:715/:736）、`command::grep` 25/25。

- 2026-11-13（#478 LG-16，ADR-LG-08 第 2–4 条）：新增 `src/utils/funcname.rs`（默认规则「以字母/`_`/`$` 开头」+ `.gitattributes` `diff=<driver>` 的 `diff.<driver>.xfuncname`/`funcname`）；`-p` 在匹配前输出最近函数头（`path=header`），`-W` 输出完整函数范围（`=`/`-`/`:` 前缀），`-<n>` 等价 `-C <n>`（按 argv 后者生效）；`diff` 的 hunk 头复用同一规则追加函数后缀。测试：`test_grep_function_and_numeric_context_matrix`（X1–X4）、`test_diff_hunk_header_function_context`（X5）、`utils::funcname` 单测。
- 2026-11-30（#535 GP-03，ADR-GP-05）：`expr::eval_expression_with_columns` 在 `--column` 时关闭 AND/OR 短路并维护偶数层正列 `col` 与奇数层反列 `icol`（选中行按是否 `-v` 取 `col`/`icol` 默认 1，后文上下文行在有匹配列时输出列号，前文上下文与函数头不带列号，`GrepMatch.column` 在 JSON 输出同步）；新增共享命中片段选择器 `find_line_match_fragments`（最左、同起点最长、非重叠、遇零宽命中即止），统一驱动 `-o`（含 `--column` 实际 1-based 起点）与着色高亮；`-b` 保持现有 0-based 最小起点规则不变。测试：`gp03_*` 23 个集成门与 `gp03_gate_set`。
- 2026-11-30（#535 GP-05，ADR-GP-07）：新增调用级属性读取器 `GrepAttributeReader`（复用候选枚举的单次 `Index::load` 快照、按目录正负缓存、按出现顺序展开内置 `binary` 宏为 `-diff -merge -text`，不展开其它属性宏；支持 `WorktreeOrIndex` / `WorktreeOnly` / `None` 三态，区分 commit/`<rev>:<path>` blob 与裸树 `HEAD^{tree}`）；二进制文件默认按 Git 报告 `Binary file <display> matches`（无 stderr 告警），`-l`/`-c`/`-q`/`-L`/`-v` 同步生效，`-a`/`-I` 互覆盖且后出现者生效；JSON 新增 `binary_matches` 字段（计入 `total_matches`/`total_files`，不进入 `matches`）；debug 构建下提供 `LIBRA_TEST_GREP_ATTR_STATS=1` 索引加载统计钩子。测试：`gp05_*` 29 个集成门与 `gp05_gate_set`。
- 2026-12-01（#535 GP-04，ADR-GP-06）：完善 `-p`/`--show-function` 函数行：经 `GrepAttributeReader::diff_state` 按工作树/索引/修订/裸树来源解析 `diff=<driver>`；搜索前预编译全部 `diff.<driver>.xfuncname`/`funcname`（支持多行 `!` 排除规则，末行否定报 `Last expression must not be negated: <line>`、编译失败报 `Invalid regexp to look for hunk header: <pattern>`，均 `LBR-CLI-002`/退出 2 且零输出）；`apply_function_context` 就地将上下文中的函数头转为 `=`、避免函数头本身命中时重复输出、在 `-o -p` 下输出函数头匹配片段（含 `-n` 与 `--column` 实际 1-based 列号）；JSON `GrepMatch` 新增 `is_function: true` 且不计入 `total_matches`。测试：`gp04_*` 40 个集成门、`gp04_gate_set` 与 `test_funcname_rule_default_and_custom_exclusion`。
- 2026-12-01（#535 GP-06，ADR-GP-08）：新增共享模块 `src/utils/git_color.rs`（`parse_git_color`、`parse_git_color_when`、`GIT_COLOR_RESET` = `\e[m`）；`grep` 启用顺序为 `--color`/`--no-color` > `color.grep` > `color.ui` > 终端（JSON 永不着色），搜索前严格校验 `color.grep`/`color.ui` 与全部 `color.grep.<slot>`（非法配置以 `LBR-CLI-002` 退出 2 且零输出）；逐字节着色 `color.grep.filename`（含修订前缀）、`color.grep.lineNumber`、`color.grep.column`、`color.grep.separator`（含 `--`，`-z` 的 NUL 不着色）、`color.grep.selected`、`color.grep.context`、`color.grep.function`、`color.grep.match`、`color.grep.matchSelected` 与 `color.grep.matchContext`（覆盖 `-v`、`--not`、`--and`、上下文与函数行）。测试：`gp06_*` 44 个集成门与 `utils::git_color` 单元测试。
- 2026-12-01（#535 GP-07）：`--max-count`/`-m` 改为 `Option<i64>`（`allow_negative_numbers = true`），负值视为不限、`0` 不匹配退出 1；在 `search_in_content` 展开上下文之前按文件截断选中命中列表，使上限之后落入后文上下文窗口的命中行按上下文行（`-`）输出，跨文件保留 `--` 分隔符。测试：`gp07_*` 8 个集成门。
- 2026-12-01（#535 GP-08）：新增 `--recursive`（等价 `--max-depth -1`）与 `--no-recursive`（等价 `--max-depth 0`），三者通过 `overrides_with_all` 实现按出现顺序最后者生效；`apply_max_depth` 通过单条 `PathspecSet` 区分含活动通配符的正向 pathspec（对其自身匹配的文件忽略 `--max-depth`）与字面/前缀/` :(literal)`/`--literal-pathspecs`/排除 pathspec（仍受深度限制）。测试：`gp08_*` 12 个集成门与 `gp08_gate_set`。
- 2026-12-01（#535 GP-09，ADR-GP-10）：新增 `-O[<cmd>]`/`--open-files-in-pager[=<cmd>]`（`require_equals = true`、`argv.rs` 将 `-O<cmd>` 改写为 `--open-files-in-pager=<cmd>`、裸 `-O` 改写为 `--open-files-in-pager` 而不吞后续参数）；初版在工作树返回 `LBR-UNSUPPORTED-001`（已于 2026-12-03 由 `plan-20261117-grep.md` `REL-GR-02` 升级为真实 pager 调度）。
- 2026-12-01（#535 GP-10，ADR-GP-11）：`--recurse-submodules` 与 `--no-recurse-submodules` 通过 `overrides_with_all` 改为后出现者生效；所有仓库模式（工作树、`--cached`、位置修订、`--tree`）静默跳过 gitlink（`0o160000` / `TreeItemMode::Commit`）条目（修掉工作树 `skipped non-regular file`、`--tree` 子模块告警与 `--cached` blob 读取失败）；与 `--untracked` 互斥（U 型，`--untracked not supported with --recurse-submodules`），`--no-index` 忽略；初版对已检出子模块返回 `LBR-UNSUPPORTED-001`（已于下方 Wave AG `GAW-01` 升级为真实递归子模块搜索）。测试：`gp10_*` 与 Wave AG `gaw01_*`。
- 2026-12-02（issues/542 LF-08C）：`src/command/grep.rs` 的 `MaxDepthPolicy` 与 `apply_max_depth`（含 `--no-index` 与 gitlink 匹配）迁移到共享 pathspec 引擎的 `PathspecDepthRoot` literal cwd 边界 API，使子目录 `:(icase)` 先按字面匹配 cwd 前缀再折叠 pathspec 本体并计算 `--max-depth` 深度。回归：`grep_test::lf08c_icase_max_depth`。
- 2026-12-03（`plan-20261117-grep.md` Phase 1：`GR-00`/`GR-01`/`GR-02`/`GR-29`/`GR-26`/`GR-03`/`GR-21`/`GR-27`）：① `GR-01` 在 `tracked_files_from_index` 的 `--cached` 路径排除 `entry.flags.intent_to_add`（保留工作树与 `--untracked` 对 intent-to-add 磁盘文件的搜索，且 `GrepAttributeReader` 索引回退同样跳过 intent-to-add）；② `REL-GR-02`（`GR-02`/`GR-29`/`GR-26`）将 `-O`/`--open-files-in-pager` 从 `GP-09` 占位拒绝升级为真实 Git pager 调度：5 级优先级（`-O<cmd>` / `--open-files-in-pager=<cmd>` > `GIT_PAGER` > `core.pager` > `PAGER` > `less`，不读取 `LIBRA_PAGER`），Unix 经 `/bin/sh -c '<pager> "$@"'` 透传独立位置参数防路径拆分/命令注入，grep 自身 stdout 为空、无匹配退出 `1` 不启动 pager；`--cached`/位置 `<rev>`/`--tree` 通过 `GrepRunError::Exact` 保留 `LBR-CLI-002` + 退出码 `128` 与 `--open-files-in-pager only works on the worktree` 诊断且零子进程启动；③ `GR-00` 保持 `GP-01`（ADR-GP-02）位置 `<rev>:` 前缀与 `--tree` 无前缀并存契约，并补齐 `GR-00`/`01`/`02`/`29`/`26`/`03`/`21`/`27` 全部精确 VER 回归用例与 `open_files_in_pager_option_parsing` 单元测试。
- 2026-12-04（`plan-20261117-grep.md` 全量收口 27/27 编码卡：`GR-04`..`GR-24`）：① `GR-04` 新增 `GrepReadError::SilentSkip` 使工作树缺失已跟踪文件（`NotFound`）静默跳过（无 `failed to stat` 告警、JSON `warnings: []`），非 `NotFound` 错误仍告警；② `GR-05` / `GR-06` 将 `--no-index`/`--untracked` 的修订冲突（`cannot be used with revs`）、未分隔缺失路径（`no such path in the working tree`）与 `--no-index` 目录树越界（`'<path>' is outside the directory tree`）统一提升为 `GrepRunError::Exact`（`LBR-CLI-002`，退出码 `128`）；③ `GR-24` 将 `--no-index` 遍历与 `read_file_content` 全面迁移至 `beneath` 固定目录描述符（`open_root`/`lstat_beneath`/`open_beneath`/`read_dir_fd`/`open_beneath_regular_file` + `read_bounded_content`），不跟随符号链接（symbolic link）、跳过 FIFO/设备不阻塞，并加固 `-f` 模式文件、属性文件、松散对象头与表达式深度/token/输出行预算（零 `fs::read`/`File::open`/`read_to_end`）；④ `GR-07`/`GR-08`/`GR-10`/`GR-11`/`GR-12`/`GR-13`/`GR-19`/`GR-20` 收口 `-p`/`--show-function`/`-W` 函数上下文（保留匹配行 `:`、去掉函数末尾空行、`-p -n -A1` 组间 `--`）、`argv::numeric_context` 过滤值参数（`-m -1`/`--max-depth -1` 不误作 `-C 1`）、重复 `--not`/`--and`/`--or`、`--column`、`--recursive`/`--no-recursive` 与 pathspec；⑤ `GR-14`/`GR-15` 在 `crates/libra-core/src/utils/grep_pattern.rs` 修复 POSIX BRE/ERE 括号表达式内 `[\d]`/`[\w]` 反斜杠字面语义并保持 `-P` PCRE 语义；⑥ `GR-16` 为人读路径输出按 `core.quotePath` 启用 Git C-quoting（`<rev>:` 在引号外）而 `-z` 保持原始未转义路径；⑦ `GR-17` 禁用默认 `-h` 帮助短标志并绑定 `-h`/`--no-filename` 与 `-H`/`--with-filename`（保留显式 `--help`、`--heading` 仍输出标题）；⑧ `GR-18`/`GR-22`/`GR-23` 校验全部 `color.grep`/`color.ui` 与 `color.grep.<slot>`（含 `color.grep.separator`、`color.grep.matchContext` 等，非法槽位值即使 `--color=never` 亦以 `LBR-CLI-002`、退出码 `128` 拒绝）并补齐 `portable_pty` 伪终端自动着色与全部 19 张卡专属 VER 用例。
- 2026-12-05（Wave AB `GAW-10` #922、`GAW-11` #924、`GAW-12` #934）：① `GAW-10` 对照实机 `/usr/bin/git`（`git version 2.56.0`）核验确认 `--untracked o main` 不带 `--` 时将 `main` 视为 pathspec（匹配文件 `main` 或退出 128 报 `no such path in the working tree.`），而 `--untracked o main --` 与 `--untracked o zzz --` 退出 128 报 `cannot be used with revs`，扩展 `no_index_untracked_reject_revs` 覆盖全部 4 组与 `--no-index` 用例；② `GAW-11` 将 `src/command/grep/expr.rs` 布尔表达式语法错误（`--and`/`--or`/`--not`/未配对括号）统一经 `GrepRunError::Exact` 对齐 Git 2.56.0 退出码 `128`（`LBR-CLI-002`）；③ `GAW-12` 在 `OutputConfig` 引入 `color_explicit`，使显式 `--color=auto`/`--no-color` 覆盖 `color.grep=always`/`color.ui=always`，并将 `color.grep.match`/`matchSelected`/`matchContext` 切换为跨作用域按声明与级联顺序求值。


- 2026-12-06（Wave AD `GAW-09` #918、`PLM-05` #540）：`grep -L` 排除 `intent-to-add` 与 `assume-unchanged`（`CE_VALID`）条目，且工作树 `grep` 遵循 `CE_VALID`。

## Wave AG（2026-12-08，`GAW-01` / `#535`）

- 实现 `--recurse-submodules` 递归子模块搜索（工作树、`--cached`、`<rev>`、`--tree <rev>`），同时支持 `.libra`（SQLite/Redb）与 `.git` 子模块（有界静默 Git 索引 v2/v3/v4 解析器），带符号链接/环路拒绝、递归深度上限、模式类型参数透传（`TC-1640`）与 `SKIP_WORKTREE` 索引 blob 回退（`TC-1589`），正式收口 `DEFER-GP-04` 与 `#535`。

## Issue #1260（2026-12-19）

- `GrepArgs` 新增 `--no-line-number`，与 `-n`/`--line-number` 通过 clap `overrides_with` 互覆盖；搜索完成并确定 `GrepOutput.context` 后，`resolve_grep_line_number` 只在没有显式开关的位置修订/`--tree` 人读路径读取严格级联 `grep.linenumber`。结果接回既有 `args.line_number` 渲染分支，absent/false 默认与 `-b` 的 line/offset 字段不变，JSON 数据路径不改。回归：`gp01_rev_linenumber_*`（已编写，当前委派未运行 Cargo）。
