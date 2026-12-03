# `libra blame` 开发设计

## 命令实现目标

`libra blame` 的目标是按行展示文件内容的最近修改提交、作者和时间信息。实现需要支持常用显示字段（`-l`/`-s`/`-t`/`--abbrev`/`-e`/`-f`/`-c`）、porcelain/incremental/JSON 输出、行号范围（`-L`）、空白忽略（`-w`）、移动/复制检测（`-M`/`-C`）、忽略修订（`--ignore-rev`/`--ignore-revs-file`）与首父遍历（`--first-parent`）等兼容面，同时把反向 blame（`--reverse`）与函数名范围（`-L :<funcname>`）列为后续工作。

## 对比 Git 与兼容性

- 兼容级别：`partial`。基础文件 blame、位置参数 `[<rev>] [^<rev>] [--] <file>` 与旧 `<file> <commit>`、`-L` 行范围（数字、`START,END`、`START,+COUNT`、`START,-COUNT`，以及 `/regex/` start/end 端点；单端点跨到文件末尾，与 git 一致）、`--porcelain`/`-p`/`--line-porcelain`/`--incremental`、`-e`/`--show-email`、`-c`（annotate 制表符布局）、显示标志 `-l`/`--no-abbrev`/`-s`/`-t`/`-f`/`--abbrev <n>`/`--root`/`-b`、`-w`/`--ignore-whitespace`、`--minimal`/`--no-minimal`、`-M`/`-C`/`-C -C`/`-C -C -C`（含 Unix 暂存新文件人类/`--porcelain`/`--line-porcelain`/`--incremental`/`--json` 双哈希未提交行归因）、`--ignore-rev`（线性单提交）、`--ignore-revs-file`（多提交、`#` 注释、空行、tree/blob 静默跳过、带注释 tag OID 解包与 NUL/无效/缺失校验）、`--first-parent` 均已支持；`-L :<funcname>`、`--reverse`（`B548-36..B548-27`）、`DEFER-548-04`（直接 `--ignore-rev XT`、重复/混用忽略参数、合并提交忽略）与 `DEFER-548-05`（Windows 暂存新文件只读句柄遍历）尚未公开。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/blame.rs`。参数/子命令类型包括：`BlameArgs`；输出、错误或状态类型包括：`BlameOutput`；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/blame.rs"]
    B --> C["参数模型<br/>BlameArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Blob / Commit / Tree / ObjectHash"]
    D --> F["输出与错误<br/>BlameOutput"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`Tree`（由索引或对象遍历生成的目录树对象）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2025-11-29 `4a66aa45`（`feat(blame, diff): add blame support, bump the git-internal version (#70)`）：基础实现节点：add blame support, bump the git-internal version (#70)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-03 `1d055f9e`（`feat(blame): add ignore-whitespace (-w) attribution and BFS early-exit (v0.17.1290)`）：功能演进：add ignore-whitespace (-w) attribution and BFS early-exit (v0.17.1290)；该提交引入的 `-w` / ignore-whitespace 曾被回退，现已在当前 HEAD 重新实现（`BlameArgs.ignore_whitespace` + `normalize_for_whitespace`），与缺口表“✅ 已实现”一致。
- 2026-06-03 `e377e0a6`（`feat(blame): implement porcelain/-p output and clamp overlong -L end with checked arithmetic (v0.17.1289)`）：功能演进：implement porcelain/-p output and clamp overlong -L end with checked arithmetic (v0.17.1289)；porcelain / `-p` 输出当前 HEAD 已实现（`BlameArgs.porcelain`/`line_porcelain` + `execute_safe` 渲染），与缺口表“✅ 已实现（部分）porcelain 格式”一致。
- 2026-06-04 `a0e349a9`（`fix: align blame and bisect compatibility`）：实现修正：align blame and bisect compatibility；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/blame.md`。
- Synopsis：`libra blame [<rev>] [^<rev>] [--] <file> [-L <range>]...`（同时兼容旧顺序 `libra blame <file> <commit>`）。
- 公开参数/子命令包括：保留 `--` 边界的 `positionals: Vec<String>` 与 `after_dash_dash: Vec<String>`（`resolve_blame_target` 输出 `BlameTargetSpec { positive, excluded, path }`：支持 `-- <file>`、`<rev> -- <file>`、`^<rev> <file>`、`^<rev> -- <file>`、`<rev> ^<rev> -- <file>`、裸 `<rev> <file>` 与旧 `<file> <commit>`；排除边界 `^<rev>` 通过有界迭代 `collect_excluded_ancestors` 经 `ShallowSet::parents_for_walk` 收集祖先并在遍历中停止，即使启用 `--root`/`blame.showRoot` 仍保留边界标识；多个 `^<rev>`/空 `^`/`<file> ^<rev>`/`A..B` 均以 `LBR-CLI-002`/退出 129 fail-closed 且无 stdout）、`-L <RANGE>`（在遍历前过滤跟踪行并合并范围；数字 `N`/`START,END`/`START,+COUNT`/`START,-COUNT` 相对起点向前倒数并夹取到第 1 行，以及 `/regex/` 端点；`+0`/`-0` 返回 `fatal: -L invalid empty range` 退出 128）、`--porcelain`/`-p`/`--line-porcelain`（追踪每提交真实 `orig_line_number`、`is_contiguous_porcelain_group` 按 OID + 未提交状态 + 来源文件 + 原始/最终行号连续性拆分分组、同提交来源文件变化时重发 `filename`、输出 `boundary` 与首父同路径 `previous`，并支持暂存新文件未提交行的全零 OID（SHA-1 40 位 / SHA-256 64 位）与合成 `Not Committed Yet` 元数据且绝不调用 `load_object::<Commit>`）、`--incremental`（支持已提交与双哈希暂存未提交行，对合成未提交组省略 `boundary` 和 `previous` 且绝不调用 `load_object::<Commit>`）、`--json`（保持 8 字段 `BlameLine` schema 不变，同时支持 SHA-1/SHA-256 暂存新文件未提交行）、`-e`/`--show-email`、`-c`（`git annotate` 制表符布局，右对齐 10 列作者/邮箱与日期、省略 `^` 前缀和文件名列，默认 7 位缩写，与 Git 2.56.0 逐字节一致）、`-l`、`--no-abbrev`、`-s`、`-t`、`--abbrev <N>`（对齐 Git `MINIMUM_ABBREV=4`、默认 7 位无 `^` / 8 位含 `^`、`--abbrev=0` 全长、含 `^` 边界时 `< hexsz` 列宽 +1 以及 `-b --abbrev=9000` 夹取至实际 OID 长度 40/64）、`-f`/`--show-name`（输出并对齐归属提交中的 `source_file`，跨文件 `-C` 归因时自动启用）、`--root`/`-b`（`blame.showRoot`/`blame.blankBoundary`）、`-w`/`--ignore-whitespace`、`--minimal`/`--no-minimal`、`--date=<MODE>`、`-M[<score>]`/`-C[<score>]`（遍历内集成连续行块字母数字计分、末次显式分数优先、三级 `-C`/`-C -C`/`-C -C -C` 与跨提交来源文件历史追溯，带 `BlameObjectCache` 有界缓存，并在无显式正修订且 `HEAD` 缺失目标时通过 `read_staged_worktree_snapshot` 与 `LineOrigin::Uncommitted` 支持 Unix 暂存新文件归因）、`--ignore-rev <REV>`（线性历史单非合并提交模糊 bigram 归因，无法映射的新增行保留被忽略提交 OID；模糊匹配分配前强制执行安全预算：单行 64 KiB、单行块 4 MiB / 16,384 行、单次调用累计 16 MiB、64M 相似度归并操作，超限报 `LBR-REPO-003` / 退出 128；非提交、缺失修订、合并提交、重复选项、直接带注释 tag 与混用均 fail-closed 且零 stdout）、`--ignore-revs-file <FILE>`（须解析为普通文件，允许指向普通文件的符号链接；Unix 上以 `O_NONBLOCK` 打开后立即 `fstat` 拒绝目录/FIFO/设备等非普通文件并报 `LBR-IO-001` / 退出 128；有界读取上限 16 MiB / 100,000 条，支持 `#` 注释、空行、tree/blob OID 静默跳过与带注释 tag OID 有界解包；NUL 字节报 `LBR-CLI-002` + `invalid object name:`，无效/缺失/不可读/非普通文件/超预算行块/合并提交/混用/重复均 fail-closed 且零 stdout，`--json` 输出结构化错误）以及 `--first-parent`（经 `ShallowSet::parents_for_walk` 截断至首父，遵守浅克隆与缺对象 fail-closed）。
- `-l`/`-s`/`-t`/`--abbrev <N>`（默认人类格式的显示标志，复用现有 `BlameLine` 字段）：`-l` 在每行行首打印完整提交 hash（取代缩写）；`--abbrev=<n>` 用 n 位 hex 缩写（`-l` 优先于 `--abbrev`）；`-s` 整列隐藏作者与日期，仅保留 `<hash> [<filename>] <line>) <content>`；`-t` 在日期列打印原始 author 时间戳（epoch 秒）取代本地化日期。`BlameLine` 现额外序列化 `timestamp`（JSON 加项）。这些标志只影响默认人类格式，不影响 porcelain。
- `-e`/`--show-email`：默认人类输出中以 `<email>` 形式显示作者邮箱代替作者名；列宽按本次输出最长值动态对齐。仅影响默认格式，不影响 `--porcelain`（其本身已含 `author-mail`）。`BlameLine` 现额外序列化 `author_email`（JSON 加项）。
- `--porcelain`/`--line-porcelain`：机器可读输出，每行先打印 `<sha> <orig> <final> [<group>]` 头部（使用遍历追踪的真实原始行号，且仅在 OID、来源文件名、原始行号、最终行号全部连续时合组），再（`--porcelain` 每个提交一次、来源文件变更时重发 `filename`；`--line-porcelain` 每行）打印 author/author-mail/author-time/author-tz/committer*/summary/boundary|previous/filename 元数据块，最后是 `\t<content>`。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | `-L /regex/` 正则行范围 | start/end 均支持 `/regex/`（start 从文件首行搜索、end 从 start 行起搜索首个匹配），与数字 / `+COUNT` / `-COUNT` 自由组合；单端点 `-L <n>` 或 `-L /regex/` 跨到文件末尾（与 git 一致）；无匹配按 `LBR-CLI-002`/退出 129 报错。带集成测试 `test_blame_regex_line_range`、`issue_548_negative_range`。 |
| 兼容差异项 | `-L :<funcname>` 函数名行范围 | 原始对照：git `-L :<funcname>:<file>`；当前说明：尚未实现（需 funcname 语言识别）。 后续实现时需要补对应回归测试并同步兼容矩阵。 |
| 兼容差异项 | 反向 blame | 原始对照：`--reverse`；当前说明：尚未公开（计划由 B548-36/08/14 系列卡交付）。 |
| 兼容差异项 | Windows 暂存新文件只读读取（`DEFER-548-05`） | Unix 上暂存新文件已完整交付默认人类输出、`--porcelain`、`--line-porcelain`、`--incremental`（SHA-1/SHA-256 省略 `previous`/`boundary`）与 `--json`（SHA-1/SHA-256 全部 8 字段）；Windows 仅工作树暂存读取继续以 `LBR-CLI-003` fail-closed（延后至 `DEFER-548-05`）。 |
| 兼容差异项 | 忽略修订高阶组合（`DEFER-548-04`） | 直接 `--ignore-rev <XT>` 带注释 tag、重复 `--ignore-rev` / `--ignore-revs-file`、`--ignore-rev` 与 `--ignore-revs-file` 混用、配置叠加及合并提交忽略继续以 `LBR-CLI-002` fail-closed（延后至 `DEFER-548-04`）。 |
| ✅ 已实现 | 暂存新文件 `--incremental` 与 `--json`（双哈希） | SHA-1（40 零 OID）与 SHA-256（64 零 OID）暂存新文件在 `--incremental`（合成 `Not Committed Yet` 元数据，省略 `boundary`/`previous`，绝不调用 `load_object::<Commit>`）与 `--json`（8 字段 `BlameLine`、`short_hash="00000000"`）均已交付并与 `git 2.56.0` 对齐。带集成测试 `issue_548_staged_horse_incremental`、`issue_548_staged_horse_incremental_hashes`、`issue_548_staged_horse_json`、`issue_548_staged_horse_json_sha256`。 |
| ✅ 已实现 | `-c` annotate 格式、`--ignore-rev`/`--ignore-revs-file` 与 `--first-parent` | `-c` 制表符布局及 `-c -e`（与 `git 2.56.0` 逐字节对齐）；线性单提交 `--ignore-rev` 与多提交 `--ignore-revs-file`（`#` 注释、空行、tree/blob 静默跳过、带注释 tag OID 解包、有界 16 MiB / 100,000 条读取、NUL `invalid object name:` / 无效 / 缺失 / 不可读 / 混用 / 合并 fail-closed 及 `--json` 结构化错误）；`--first-parent` 首父遍历（遵守浅克隆与缺对象 fail-closed）。带集成测试 `issue_548_annotate_format`、`issue_548_ignore_revisions`、`issue_548_ignore_output_formats`、`issue_548_ignore_file_guards`、`issue_548_ignore_file_object_guards`、`issue_548_ignore_file`、`issue_548_ignore_file_validation`、`issue_548_ignore_file_object_kinds`、`issue_548_ignore_file_outputs`、`issue_548_first_parent`。 |
| ✅ 已实现 | 显示邮箱 `-e`/`--show-email` | 默认输出以 `<email>` 显示作者邮箱代替作者名（仅人类格式；porcelain 不受影响）。带集成测试（`test_blame_show_email_displays_author_email`）。 |
| ✅ 已实现 | 显示标志 `-l`/`-s`/`-t`/`-f`/`--abbrev`/`-p`/`-b`/`--root` | `-l`/`--no-abbrev` 完整 hash；`--abbrev=<n>` 对齐 Git 列宽及 `-b` 边界夹取；`-s` 隐藏作者/日期列；`-t` 原始 epoch 时间戳；`-f`/`--show-name` 对齐显示来源文件名（跨文件 `-C` 自动显示）；`-p` 为 `--porcelain` 短别名；`^<rev>` 排除边界及 `-b`/`--root`。 |
| ✅ 已实现 | porcelain 与 incremental 格式 | `--porcelain`/`--line-porcelain`/`--incremental` 均使用真实 `orig_line_number`、非连续合组拆分、`boundary`/`previous` 与来源 `filename`；`BlameLine` JSON schema 保持 8 字段不变。 |
| ✅ 已实现 | 忽略空白 `-w`/`--ignore-whitespace` | 比较父子两版行时忽略 ASCII 空白（git `-w` ignore-all-whitespace 语义）：仅空白变更的行归属到更早的提交。带集成测试 `test_blame_ignore_whitespace_attributes_to_older_commit`、`test_blame_ignore_whitespace_after_line_shift`。 |
| ✅ 已实现 | 移动与三级复制检测 `-M`/`-C` 及 Unix 暂存新文件归因 | `-M[<score>]` 与三级 `-C`/`-C -C`/`-C -C -C`（末次显式分数优先、连续行块字母数字计分、跨提交沿来源文件继续追溯、尊重 `^<rev>` 边界），以及无显式正修订且 `HEAD` 缺失目标时的 Unix `openat` 只读安全快照与 `LineOrigin::Uncommitted` 未提交归因（含默认人类、`--porcelain`、`--line-porcelain` 与 SHA-1/SHA-256 全零 OID）。带集成测试 `test_blame_move_copy_detection_matrix`、`issue_548_copy_score_combinations`、`issue_548_copy_score_wholesale`、`issue_548_staged_horse_safety`、`issue_548_staged_snapshot_races`、`issue_548_staged_horse_rejections`、`issue_548_staged_blob_mode_rejections`、`issue_548_staged_renderer_guards`、`issue_548_staged_inc_json_guards`、`issue_548_staged_horse`、`issue_548_staged_horse_renderers`、`issue_548_staged_horse_line_porcelain`。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-13（#478 LG-17，ADR-LG-10 第 1–3 条）：`-L` 结束行越界夹取、起始行越界为 `file <path> has only <n> line(s)`（fatal 128，`LBR-CLI-003`）；`-L` 改为可重复并合并范围（BTreeSet）；默认输出对根/浅边界提交加 `^`+缩短一位 hash，新增 `-b/--blank-boundary` 与 `blame.showRoot`/`blame.blankBoundary` 配置（`--root` 已有）；作者/邮箱列按本次输出最长值对齐（不再截断 15 字符）。测试：`test_blame_line_range_and_boundary_matrix`（L1–L8）、`blame_test` 21/21。

- 2026-11-13（#478 LG-18，ADR-LG-10 第 4、5 条）：`--date` 复用 log `format_timestamp_with`，并补齐 `relative`（粗粒度 ago/in）与 `local`（本地时区）；`--incremental` 单独渲染 Git 格式（`<oid> <orig> <final> <count>`、author/committer 元数据、根提交 `boundary`、非根 `previous`、末尾 `filename`，无内容行），`--porcelain` 同时给出时以 porcelain 为准（T4 登记）。测试：`test_blame_date_formats_matrix`、`test_blame_incremental_output`、`blame_test` 23/23、`log_test` 296/296。

- 2026-11-13（#478 LG-19，ADR-LG-11）：`-M[<score>]` 扫描父提交同文件行指纹、`-C[<score>]` 扫描父提交其它文件；默认分数 20 个字母数字字符（短行不重新归因），支持自定义分数与 `-w` 规范化；porcelain/incremental 的 `filename` 指向来源文件。实现仍为父树一次性扫描（多重 `-C` 目前共享同一扫描，登记为收窄）。测试：`test_blame_move_copy_detection_matrix`（M1/M2/M5 + porcelain 来源）、`blame_test` 24/24。

- 2026-11-23（PM-07 / #848）：新增可取反的 `--minimal`/`--no-minimal`（`overrides_with` 末次生效）；启用时父子行映射改用 `similar::Algorithm::RawMyers`（`raw_myers_equal_pairs`），默认仍走 `git_internal::diff::compute_diff`（`compute_equal_pairs`，有界 Myers）。`Cargo.toml` 的 `similar` 要求升到 `3.2.0`（`Cargo.lock` 已解析）。回归：`blame_minimal_matches_t8015_and_minimum_edit_scripts`（AC1–AC8，含 1000/1017 行夹具的 SHA-256 自检与 684 vs 683 行判据）；`blame_test` 25/25。

- 2026-12-02（#548 B548-01/02/39/18/12）：将 `-L n,-m` 修正为相对起点向前倒数并夹取到第 1 行（跨文件开头与无效计数 `+0`/`-0`/`-abc` 退出码及输出与 Git 对齐）；将 `BlameArgs` 重构为保留 `--` 边界的 `positionals: Vec<String>` + `after_dash_dash: Vec<String>` 与 `BlameTargetSpec { positive, excluded, path }`，支持 `-- <file>`、`<rev> -- <file>`、Git 裸 `<rev> <file>` 及旧 `<file> <commit>` 消歧（首项为合法修订时优先 Git 顺序；0 参数/`-- a b`/`a b c`/`^rev` 均以 `LBR-CLI-002`/退出 129 fail-closed 且无 stdout，含 `--json` 结构化错误）；人类输出对齐 Git `--abbrev` 边界列宽、作者时区与行号宽度；porcelain 补齐 `boundary` 与首父同路径 `previous` 并回归前导空行 subject。新增具名测试：`issue_548_negative_range`、`issue_548_basic_positions`、`issue_548_position_errors`、`issue_548_git_bare_positions`、`issue_548_ambiguous_positions`（剩余 `^rev`、非连续 porcelain 合组、`-C1`/暂存、`-c`、`--ignore-rev`、`--first-parent`、`--reverse` 留待后续 B548 卡）。

- 2026-12-03（#548 B548-03/19/09/37/10/20）：完成边界修订解析与排除遍历、非连续 porcelain 合组与真实原行号追踪以及三级 `-C` 复制归因群组：① 扩展 `partition_revision_tokens`/`resolve_blame_target` 支持 `^<rev>` 排除边界（`^HEAD file`、`^HEAD -- file`、`HEAD ^HEAD -- file` 等，多个 `^<rev>`/空 `^`/`<file> ^<rev>`/`A..B` fail-closed）；② 新增有界迭代 `collect_excluded_ancestors`（经 `ShallowSet::parents_for_walk`）停止向排除祖先遍历，保留 `excluded_boundary`（`--root` 不抑制排除边界）并对齐 `-b --abbrev=10` / `-b --abbrev=9000` 空白列宽夹取至实际 OID 长度（SHA-1 40 / SHA-256 64）；③ 新增 `#[serde(skip)] orig_line_number` 与 `is_contiguous_porcelain_group`，在 `--porcelain`/`--line-porcelain`/`--incremental` 输出真实 `<orig-line> <final-line> [<group-size>]` 并在 OID/来源文件/原行号/最终行号不连续时拆组，同时保持 `BlameLine` 8 字段 JSON schema 不变；④ 将 `-L` 过滤提前至遍历前并把 `-M` 与三级 `-C`/`-C -C`/`-C -C -C`（末次显式分数优先、连续行块字母数字计分、有界对象缓存 `BlameObjectCache`、跨提交沿来源文件继续追溯）集成进主遍历，补齐人类输出 `-f`/跨文件来源文件名对齐列及 porcelain 同提交多来源文件 `filename` 重发。新增具名测试：`issue_548_excluded_revision`、`issue_548_excluded_boundary`、`issue_548_disjoint_groups`、`issue_548_disjoint_group_headers`、`issue_548_copy_score_combinations`、`issue_548_copy_score_wholesale`（SQLite 与 `--features storage-redb` 均 10/10 单元 + 36/36 集成通过，与 `git 2.56.0` 逐字节对照）。
- 2026-12-03（#548 B548-21/40/31/44/38/45/11/30/58）：完成暂存新文件安全只读输入、竞态与模式守卫、未提交行遍历归因以及 `--porcelain`/`--line-porcelain` 渲染（同步保留 Wave-S Codex R1–R5 全部 fail-closed 与有界预算硬化）：① 引入 `LineOrigin::{Committed(ObjectHash), Uncommitted}`、`#[serde(skip)] uncommitted`/`is_staged_only` 与 `BlameError::StagedTargetInvalid`（映射到 `LBR-CLI-002` `CliInvalidTarget`），仅在未指定 `<rev>` 且 `HEAD` 缺失目标路径时只读解析暂存快照（`load_index_readonly`，不跟随符号链接索引）；② Unix 实现 `openat` + `O_NOFOLLOW`/`O_DIRECTORY`/`O_NONBLOCK` 逐段目录句柄链、有界读取、index blob 存在/损坏校验（缺失或损坏报 `LBR-REPO-002`）及读后四重校验（index 重读、目录链+文件 `(st_dev, st_ino)`/`st_nlink`/`mtime`/`ctime`、父链 `".."` 检查、从工作区根 `O_NOFOLLOW` 重遍历）；非 Unix 平台按 `DEFER-548-05` fail-closed 拒绝；严格拒绝未暂存、未合并（stage 1/2/3）、intent-to-add、skip-worktree、符号链接（`0120000`）、gitlink（`0160000`）、非普通文件/类型位、工作区与 index 不一致、权限位偏离与未跟踪目录替换；③ `walk_staged_blame_history` 支持第 0 步 `-C`（单 `-C` 扫描 index 修改/删除文件，`-C -C` 及以上扫描全 `HEAD` 文件，与主遍历共享 `CopyScanBudget` 与 `max_walk_steps`），未提交行归属零 OID（SHA-1 40 零 / SHA-256 64 零）与 `Not Committed Yet` / `<not.committed.yet>` / `Version of <file> from <file>` 且绝不调用 `load_commit` 或输出 `boundary`/`previous`；④ 人类输出、`--porcelain`、`--line-porcelain` 均支持双哈希暂存新文件并与 `git 2.56.0` 逐字节对齐；`--incremental` 与 `--json` 继续按 `B548-45` fail-closed（`LBR-CLI-002` / 退出 129 / 零 stdout，绝不报 `RepoCorrupt`）直至 `B548-46`/`B548-59`/`B548-41`/`B548-47` 解锁。新增 9 个无 `#[serial]` 具名测试：`issue_548_staged_horse_safety`、`issue_548_staged_snapshot_races`、`issue_548_staged_horse_rejections`、`issue_548_staged_blob_mode_rejections`、`issue_548_staged_renderer_guards`、`issue_548_staged_inc_json_guards`、`issue_548_staged_horse`、`issue_548_staged_horse_renderers`、`issue_548_staged_horse_line_porcelain`（SQLite 与 `--features storage-redb` 均 22/22 单元 + 48/48 集成通过）。

- 2026-12-03（#548 B548-46/59/41/47/05/06/23/56/62/13/24/42/32/07）：完成全部 14 张非 `--reverse` 卡（累计 34/54 实现卡完成）：① 解锁双哈希暂存未提交行的 `--incremental`（`render_blame_incremental_with_store` 输出全零 OID 与合成 `Not Committed Yet` 元数据，明确省略 `boundary`/`previous` 且不调用 `load_object::<Commit>`）与 `--json`（SHA-1 40 零 / SHA-256 64 零 + 完整 8 字段 `BlameLine` schema）；② 新增 `-c`（`annotate_compat`）制表符对齐布局并同步将默认无 `^` 边界缩写列宽对齐 Git（7 位，含 `^` 时 8 位），`-c`/`-c -e`/`-c -l`/`-c -b`/`-c --root`/`-c -f` 与 `git 2.56.0` 逐字节一致；③ 新增 `--ignore-rev <REV>` 与 `--ignore-revs-file <FILE>`（`validate_ignore_options` 永久 fail-closed 混用与重复选项；有界读取上限 16 MiB / 100,000 条；`parse_ignore_revs_file_entries` 拒绝嵌入 NUL 并报 `LBR-CLI-002` + `invalid object name:`；`inspect_ignore_file_oid` 静默跳过 tree/blob OID 并有界解包带注释 tag OID；`map_ignored_hunk` 按窗口有界 bigram 相似度映射修改行块、无法映射的新增行保留忽略提交 OID，缺失/无效/不可读/合并提交/直接带注释 tag 均 fail-closed 且零 stdout，`--json` 输出结构化错误）；④ 新增 `--first-parent` 经 `ShallowSet::parents_for_walk` 截断至首父，遵守浅克隆与缺对象 fail-closed。新增 14 个无 `#[serial]` 具名集成测试（`issue_548_staged_horse_incremental`、`issue_548_staged_horse_incremental_hashes`、`issue_548_staged_horse_json`、`issue_548_staged_horse_json_sha256`、`issue_548_annotate_format`、`issue_548_ignore_revisions`、`issue_548_ignore_output_formats`、`issue_548_ignore_file_guards`、`issue_548_ignore_file_object_guards`、`issue_548_ignore_file`、`issue_548_ignore_file_validation`、`issue_548_ignore_file_object_kinds`、`issue_548_ignore_file_outputs`、`issue_548_first_parent`）并按迁移表更新 `issue_548_staged_inc_json_guards`；SQLite 与 `--features storage-redb` 均 24/24 单元 + 62/62 集成通过。
- 2026-12-04（Wave-U R1 安全硬化）：① 为 `map_ignored_hunk` 与 `line_bigram_fingerprint` 增加分配前预算校验与相似度工作量上限（单行 64 KiB、单替换行块 4 MiB / 16,384 行、单次调用累计 `IgnoreFingerprintBudget` 16 MiB、单行块 64M bigram 归并操作；超限返回 `BlameError::IgnoreHunkLimitExceeded` -> `LBR-REPO-003` / 退出 128 / 零 stdout，使用 `-L` 避开超大行块时可正常归因）；② `read_ignore_revs_file_bounded` 在 Unix 上改为 `OpenOptions::custom_flags(libc::O_NONBLOCK)` 打开后立即对已打开 fd 执行 `fstat`（零 TOCTOU；允许指向普通文件的符号链接），拒绝目录、FIFO 及其他非普通文件（`LBR-IO-001` / 退出 128 / 零 stdout），防止无写端或常驻写端 FIFO 永久阻塞；非 Unix 先检查 `fs::metadata` 再打开并复核 `file.metadata()`。新增单元与集成回归测试（`ignore_hunk_fingerprint_budget_enforces_limits_and_propagates_fail_closed`、`read_ignore_revs_file_rejects_fifo_and_allows_symlink_to_regular_file`、`issue_548_ignore_file_rejects_fifo_and_follows_regular_symlink`、`issue_548_ignore_hunk_fingerprint_budget_fails_closed`）。
