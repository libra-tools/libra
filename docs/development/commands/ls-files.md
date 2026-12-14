# `libra ls-files`

## 命令实现目标

`libra ls-files` 提供公开的 Git 兼容索引/工作树路径列举入口。当前目标是覆盖常用脚本和 AI 安全只读场景：缓存索引列表、已修改/已删除筛选、stage 样式输出、未跟踪文件列举、Git/Libra ignore 来源感知过滤、pathspec、`--error-unmatch`、`-z` 文本输出、`-t` 状态标签、`-u`/`--unmerged` 冲突条目筛选，以及标准 JSON / machine envelope。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：默认 cached listing、`--cached` / `-c`、`--deleted` / `-d`、`--modified` / `-m`、`--stage` / `-s`、`--abbrev[=<n>]`（在 `-s`/`--stage` 与 `--format` `%(objectname)` 中把对象名截断为 n 位 hex，bare 即 7；取值用 `=` 形式 `require_equals`，故 bare 不会吞掉 pathspec；定长截断而非最短唯一前缀）、`--others` / `-o`（含未跟踪嵌套仓库 `<dir>/` 边界）、`--directory` / `--no-empty-directory`、`--others --exclude-standard`、`-i` / `--ignored`（只列出被忽略的集合：`-i -o` 列出被忽略的未跟踪文件——`-o` 的反集；`-i -c` 列出匹配 exclude 模式的已跟踪文件；要求配 `-o`/`-c` 且需 `--exclude-standard`、`--exclude-per-directory` 或显式 `-x`/`-X` pattern，否则退出码 128，与 git 一致）、`--exclude-per-directory <file>`、`--deduplicate`、`<pathspec>...`（经 `utils::pathspec::PathspecSet` 支持普通路径/目录前缀、默认通配符、`:(top)`、`:(exclude)`、`:(icase)`、`:(literal)`、`:(glob)`）、`--error-unmatch`（先输出已匹配记录，任一正向 pathspec 无匹配时再退出 1 并保留 `LBR-CLI-003` 诊断）、`-z`、`-t`（状态标签 H/R/C/?/M/S）、`-v`（与 `-t` 同口径；git 的小写 assume-unchanged 语义不支持，随 issues/479 DEFER）、`-u` / `--unmerged`（仅冲突条目）、`--full-name`（输出仓库根相对路径；默认与隐式作用域为 cwd 相对，显式 cwd 外条目投影为 `../…`）、`-x`/`--exclude <pattern>` 与 `-X`/`--exclude-from <file>`、`--eol`（每个条目前缀行尾信息 `i/<eol> w/<eol> attr/<attr>`：`<eol>` 为正规 index blob（`i/`）与经 `beneath` 描述符安全读取的正规工作树文件（`w/`）的 `lf`/`crlf`/`mixed`/`none`/`-text`，`attr/` 经 `attributes::WorktreeAttributeResolver` + `format_eol_attr` 报告有效 `text`/`crlf`/`eol` 属性；行格式 `i/%-5s w/%-5s attr/%-17s\t` 与 git 字节一致；尊重 `-z` 与 `-s`/`--stage`/`-t`）、`--format <FORMAT>`（支持 `%(path)`、`%(objectmode)`、`%(objectname)`、`%(stage)`、`%(eolinfo:index)`、`%(eolinfo:worktree)`、`%(eolattr)`、`%xNN`、`%%`；支持 `-d`/`-m`/`-c`/`-u`/`--with-tree`/`-z`；收集/渲染前以退出码 129 / `LBR-CLI-002` 与空 stdout 拒绝 `-s`/`--stage`/`-o`/`-t`/`--deduplicate`/`--eol`/`--json`/`--machine`；语法错误以退出码 128 与空 stdout 拒绝）、`--with-tree <TREE-ISH>`（只读内存叠加视图，保留 index 同名条目与 OID，缺失路径以 stage 1 参与列表/`--error-unmatch`/`--format`，支持 SHA-1 与 SHA-256，以退出码 128 拒绝 `-s`/`--stage`/`-u`/`--unmerged` 及缺失/损坏 tree 对象）、`--json` 和 `--machine`。
- 语义说明：pathspec 从调用者当前工作目录解析；`:(top)` 强制从仓库根解析；子目录 `:(icase)` 匹配与 `--directory` 目录折叠均由共享 pathspec 引擎（`crates/libra-core/src/utils/pathspec/mod.rs`）保持 cwd 字面前缀、仅折叠 pathspec 本体；解析到仓库外的 pathspec 会被拒绝。
- 暂未公开：resolve-undo、killed/debug output、sparse-checkout integration。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::LsFiles` 公开顶层命令，dispatch 到 `src/command/ls_files.rs::execute_safe`。
- 源码分层：参数模型为 `LsFilesArgs`；结果条目由 `FileEntry` 表示；输出统一走 `OutputConfig`、human text、`--json` 和 `--machine` 路径。
- 执行路径：命令只读加载 `.libra/index`，按 state filter 和 pathspec 收集索引/工作树条目。`--modified` 对工作树文件计算 blob hash 并与索引 hash 比较；`--others` 扫描工作树并可通过 `--exclude-standard` 套用 Git/Libra ignore 来源。
- 副作用边界：该命令不得写入索引、对象库、refs、reflog、SQLite/D1、工作树或远端；AI `run_libra_vcs ls-files` 也按只读命令分类。

## 实现历史

- 2026-06-13 `8d4fb969`：引入基础索引列举实现轮廓。
- 2026-06-20 PR #415：公开 `ls-files` 顶层命令，补齐 pathspec、`--error-unmatch`、`-z`、AI 只读安全覆盖、用户文档和兼容矩阵。
- 2026-07-09（plan-20260708 P0-06）：直接 stdout 写入改走全局 `stdout_write_error` 映射，下游提前关闭管道时静默正常终止，不打印 panic/backtrace/`Broken pipe` 诊断。回归覆盖：`compat_broken_pipe_output`。
- 2026-07-09（plan-20260708 P0-11）：`--deleted` / `--modified` 的工作树存在性判断改用 `symlink_metadata`，dangling tracked symlink 不再被误列为 deleted；symlink target 变化继续按 blob hash 差异列为 modified。回归覆盖：`compat_symlink_basic`。
- 2026-07-09（plan-20260708 P1-01）：`ls-files` pathspec 过滤切到共享 `src/utils/pathspec/`，新增 `top`/`exclude`/`icase`/`literal`/`glob` magic 与子目录相对语义守卫。回归覆盖：`compat_pathspec_magic`。
- 2026-07-09（plan-20260708 P1-03）：`--error-unmatch` 的 unmatched positive pathspec 从 Libra CLI usage 退出改为 Git-like 退出 1，同时保留 `LBR-CLI-003` 诊断与提示。回归覆盖：`compat_machine_porcelain_contract`。

## 当前状态

- 公开状态：已公开。
- 用户文档：`docs/commands/ls-files.md` 和 `docs/commands/zh-CN/ls-files.md`。
- 兼容矩阵：`COMPATIBILITY.md` 顶层命令表登记为 `partial`。
- P0-01 后，`ls-files -t` 与 `-u` 都会遍历 unmerged stage 1/2/3：`-u` 输出 stage-style 行，`-t` 对每个冲突 stage 输出 `M <path>`，不再因默认 stage 0 视图隐藏冲突路径。回归测试：`compat_conflict_status_diff`。
- P0-11 后，tracked symlink 由 `symlink_metadata` 判定存在，`ls-files --deleted` 不会把 dangling symlink 当作缺失；`--modified` 通过 symlink target bytes 对比 index blob。
- P1-01 后，普通 pathspec、默认通配符和 `:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)` magic 均由共享 matcher 处理；`--error-unmatch` 只检查正向 pathspec，exclude-only pathspec 不触发未匹配错误。
- P1-03 后，`--error-unmatch <missing>` 对未匹配的正向 pathspec 退出 1；stderr 继续携带 `LBR-CLI-003` 以保持 Libra 稳定错误码契约。
- 回归测试：`tests/command_test.rs` 的 `command::ls_files_test::` 覆盖 CLI 行为；`tests/ai_libra_vcs_safety_test.rs` 覆盖 AI 只读安全；compat 文档测试覆盖 help、用户文档和命令索引同步。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | 状态标签 `-t` / `-v` | 在每行路径前加状态标签（`H`=cached、`R`=removed/deleted、`C`=modified/changed、`?`=other/untracked、`M`=unmerged、`S`=skip-worktree）：stage>0 优先 `M`，skip-worktree 条目优先 `S`（git `show_ce` 的 `ce_stage ? M : ce_skip_worktree ? S : H/C/R`），其余由 `status_tag(&FileEntry.status)` 映射；格式与 `git ls-files -t` 一致。`-v` 与 `-t` 同口径（git 的小写 assume-unchanged 不支持，随 issues/479 DEFER；`K`/`U` 标签同样不产出）。skip-worktree 条目不参与工作树 stat（git 在 `-d`/`-m` lstat 前 `if (ce_skip_worktree(ce)) continue;`），永不标 R/C 且被 `-d`/`-m` 排除。带集成测试（`ls_files_t_prefixes_status_tags`、`test_ls_files_tags_skip_worktree`）。 |
| ✅ 已实现 | `-u` / `--unmerged` | 仅列出冲突（stage 1/2/3）条目，输出 stage 样式（`<mode> <hash> <stage>\t<path>`），与 `git ls-files -u` 一致；冲突条目 `status` 现统一为 `unmerged`（stage>0），`-t` 下标为 `M`。带集成测试（`ls_files_u_shows_unmerged_conflict_entries`，经真实 merge 冲突构造）。 |
| ✅ 已实现 | `--full-name` | 输出仓库根相对路径；无显式 pathspec 时默认按 cwd 子树裁剪并输出 cwd 相对路径（Git 语义），显式 cwd 外条目输出 `../…`。集成测试：`subdir_full_name_uses_repo_relative_paths` / `subdir_full_name_keeps_implicit_scope`。 |
| ✅ Ignored listing | `-i`/`--ignored`（`-i -o` 被忽略未跟踪、`-i -c` 匹配 exclude 的已跟踪；要求 `-o`/`-c` 且需 `--exclude-standard` 或显式 `-x`/`-X` pattern）已实现，带集成测试 `test_ls_files_ignored`。 | 与 git 一致。 |
| ✅ Explicit exclude source | `-x`/`--exclude <pattern>`、`-X`/`--exclude-from <file>` 已实现。`collect_ls_files_exclude_patterns` 收集 inline `-x` + 各 `-X` 文件的非空非注释行，`util::build_exclude_matcher` 编为内存 `Gitignore`；`--others` 列表丢弃匹配项（叠加 `--exclude-standard`），`-i` 模式下 custom pattern 计入 ignored 集（`-i` 可仅用 `-x`，无需 `--exclude-standard`）。`util::exclude_matcher_verdict` 返回三态 `Option<bool>`（`Some(true)`=排除、`Some(false)`=显式 `!` 重纳、`None`=无 custom 匹配），自顶向下走祖先目录实现 git 的 parent-dominance（父目录被排除后子项不能被 `!` 重新纳入）。source 优先级 `-x` > `-X` > standard Git/Libra ignore 来源：`-X` 文件行先、inline `-x` 后（last-match-wins）；`is_excluded` 先看 custom verdict，仅 `None` 才回落到 `--exclude-standard` 的标准来源，故 inline `-x !pat` 可覆盖 `.gitignore`/`.libraignore`。带集成测试 `test_ls_files_exclude_pattern_and_file`、`test_ls_files_ignored_with_custom_exclude`、`test_ls_files_exclude_directory_pattern`、`test_ls_files_exclude_parent_dominance`、`test_ls_files_exclude_inline_overrides_file`。 | 与 git 一致。 |
| ✅ 已实现 | `--eol`（行尾信息列与属性列） | 已公开：`eol_column` 与 `--format` 的 EOL atom 共用 `EolContext` / `EntryEolCache`，为每个条目生成 `i/%-5s w/%-5s attr/%-17s\t`（与 `-t`/`-s`/`--stage` 组合：列位于 tag/stage 前缀之后、path 之前，与 git 一致）。`EolStats` / `classify_eol_reader` 复刻 git `convert.c` text-stat：**二进制（`-text`）** = 含 NUL ∥ lone CR ∥ 非可打印字节过多（`printable>>7 < nonprintable`）；否则 `mixed`/`crlf`/`lf`/`none`。`i/` 仅对正规文件 index blob（`100644`/`100755`）加载对象分类，symlink/gitlink 留空；`w/` 通过 `beneath::open_file_beneath_blocking`（`O_NOFOLLOW | O_NONBLOCK` + `is_file` 检查）及有界流式读取分类，防止 symlink 越界与 FIFO 阻塞，缺失/不可读/目录/符号链接/FIFO 均留空；`attr/` 复用 `attributes::WorktreeAttributeResolver` + `format_eol_attr`（基于仓库既有属性源与 `ATTRIBUTES_CACHE`）报告有效 `text`/`crlf`/`eol` 属性摘要。回归：`test_ls_files_eol_classifies_line_endings`、`lf10_eol_attribute_states`、`lf10_stage_eol_attributes`、`lf06a_eol_contract`、`lf06a_read_only`。 |
| Resolve metadata | resolve-undo、killed/debug output 未公开。 | 继续列为兼容缺口。 |
| Sparse checkout | 未接入 Git sparse-checkout 语义。 | Libra 当前不维护对应状态；需要单独设计后再公开。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)。
- 行为变更必须同步 `COMPATIBILITY.md`、`docs/commands/ls-files.md`、`docs/commands/zh-CN/ls-files.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON / machine 输出契约、AI 安全分类和回归测试。

- 2026-11-23（PM-11 / #1017）：`-o`/`-i -o` 的 tracked 集合改为 stage 0..=3 的并集（`index.tracked_entries(stage)` 逐 stage），使未合并冲突路径不再被当作 untracked/ignored（Git `index_name_is_other`）。回归：`ls_files_others_excludes_unmerged_paths`（AC1–AC4）；`ls_files_test` 42/42。

- 2026-11-23（PM-12 / #1022）：stage 选择改为——`-u` 仍只列 1/2/3；其余缓存列表（无标志、`-c`、`-z`、`--json`）与 `-v` 一律遍历 0/1/2/3，未合并路径逐 stage 输出一行，`-v` 标 `M`（Git `show_files`）。回归：`ls_files_lists_each_unmerged_stage`（AC1–AC6）；`ls_files_test` 43/43。

- 2026-11-25（I668-01 / #668）：`ls-files` 无显式 pathspec 时隐式按当前目录子树过滤，并在文本输出中投影为 cwd 相对路径；`--full-name` 改为仓库根相对表示但不扩大隐式作用域；显式 cwd 外条目（`../root.txt`、`:(top)root.txt`）输出 `../…`；`-s/--stage/-t/--debug/-o/-c/-i` 全部使用同一投影；JSON/machine 保持根相对 `path` 合同且遵守隐式作用域；`--error-unmatch` 按 cwd 相对解析。回归：18 条 `ls_files_test::subdir_*`/`root_default_remains_repo_relative` 用例，`ls_files_test` 61/61；`compat_pathspec_magic`、`compat_machine_porcelain_contract`、`compat_symlink_basic`、`compat_conflict_status_diff` 全绿。

- 2026-12-01（LF-01 / #542）：`run_ls_files` 改为返回 `LsFilesResult { entries, unmatch_error }`，使 `execute`/`execute_safe` 在 `--error-unmatch` 遇到未匹配正向 pathspec 时先调用 `render_output` 输出已匹配记录（覆盖 cached、others、`-z` 以及 `--json`/`--machine` 的既有 `data` 信封）并刷新 stdout，再返回退出码 1 / `LBR-CLI-003`。回归：`ls_files_test::{lf01_partial_cached,lf01_partial_others,lf01_machine_error_unmatch,lf01_read_only}`。
- 2026-12-01（LF-02 & LF-03 / #542）：在 `crates/libra-core/src/utils/util.rs` 以 additive-only 方式新增 `is_nested_repository_dir` 与 `list_workdir_files_for_ls_files_others(root, respect_ignore)`（保留既有 `list_files`/`list_workdir_files*` 不变，不影响 `clean`/`grep`/`mv`/`status`），使 `ls-files --others` 两条分支均按 Git `is_git_directory`/`read_gitfile_gently`（及 `.libra` 布局）识别未跟踪嵌套仓库为单个 `<dir>/` 边界记录、不跟随目录 symlink、遇到不可读目录按 `LBR-IO-001` 失败；在 `src/command/ls_files.rs` 新增 `--directory` 与 `--no-empty-directory` 及单次遍历折叠管线（`collect_others_directory_entries`、`DirCollapseMatcher`、`display_path` 保留尾斜杠与 `./` 投影），支持完全未跟踪目录折叠、部分已跟踪目录保持展开、空/仅忽略目录抑制、通配 pathspec 对齐 Git 2.56.0、`-z` 与 `--json`/`--machine` `FileEntry`（`status="other"`）。回归：`ls_files_test::{lf02_nested_boundaries,lf02_symlink_boundary,lf02_unreadable,lf03_directory_contract,lf03_read_only}`。
- 2026-12-01（LF-04 / #542）：在 `crates/libra-core/src/utils/util.rs` 新增 `PerDirectoryMatcher`、`build_per_directory_matcher(work_dir, rule_filename)` 与 `per_directory_verdict(matcher, work_dir, abs_path, is_dir)`（经 descriptor-pinned `beneath::open_file_beneath_nonblocking` 与 16 MiB 上限读取，按目录缓存编译结果，保留既有 `[String]` API），在 `src/command/ls_files.rs` 新增 `--exclude-per-directory=<file>`，按 `-x`/`-X` > `--exclude-per-directory`（自深至浅 + 父目录支配） > `--exclude-standard` 优先级过滤，支持 CRLF 与 `!` 取反并按 Git 2.56.0 跳过缺失/目录/未闭合 `[`。回归：`ls_files_test::lf04_exclude_contract` 与 `lf03_directory_contract`。
- 2026-12-01（LF-04B & LF-04A / #542）：在 `PerDirectoryMatcher` 与 `build_per_directory_matcher`/`per_directory_verdict` 补齐严格单组件文件名校验（非单个 `Component::Normal` 返回 `LBR-CLI-002`）与 descriptor-pinned no-follow/nonblocking fail-closed IO 边界（仅跳过 `NotFound` 与真实目录，对 `EACCES`、symlink、FIFO/非正规文件、>16 MiB 超限及越界路径 fail-closed 返回 `LBR-IO-001`）；完整验证 `--exclude-per-directory` 与 `-i -o`/`-i -c`/`--directory`/`--no-empty-directory`/pathspec/`-z`/`--json`/`--machine` 组合并保持 LF-03 目录折叠边界。回归：`ls_files_test::{lf04b_error_fail_closed,lf04b_containment_rejection,lf04a_ignored_contract,lf04a_directory_composition}`。
- 2026-12-01（LF-05 / #542）：在 `src/command/ls_files.rs` 新增 `--deduplicate` 并对齐多筛选并集输出（`-d -m`、`-c -m`、`-c -d -m` 等按 Git `show_files` 各自产出记录，单筛选行为保持不变）；排序后线性 `dedup_by` 按路径去重，且按 Git 2.56.0 规则在启用 `-t`、`-s`/`--stage` 或 `-u`/`--unmerged` 时不抑制重复行，确保文本、`-z`、`--json` 与 `--machine` `data` 集合一致。回归：`ls_files_test::{lf05_dedup_contract,lf05_machine_consistency}`。
- 2026-12-02（LF-06 & LF-06D / #542）：在 `src/command/ls_files.rs` 新增 `--format <FORMAT>` 与一次编译管线 `CompiledFormat::parse` / `render_entry`，统一接入 `render_output`，支持有界占位符 `%(path)`（复用 `display_path` 保持 cwd 相对与 `--full-name` 语义）、`%(objectmode)`、`%(objectname)`（支持 `--abbrev`）、`%(stage)`、`%xNN` 十六进制字节转义（含 `%x09`）与 `%%`，并支持 `-z` NUL 记录终止；未知 atom（如 `%(unknown)`）、未闭合 atom（如 `%(path`）与非法 `%` 转义在渲染前以退出码 128 拒绝且 stdout 为空，全路径保持严格只读。回归：`ls_files_test::{lf06_core_contract,lf06_unknown_atom_stdout,lf06_unclosed_atom_stdout,lf06_read_only,lf06d_object_stage_atoms}`。
- 2026-12-02（LF-06B & LF-06C / #542）：在 `src/command/ls_files.rs` 补齐 `--format` 与 `-d`/`-m` 的筛选组合验证，并在 `run_ls_files` 收集前与 `render_output` 渲染前加入互斥校验矩阵：`--format` 与 `-s`、`--stage`、`-o`/`--others`、`-t`、`--deduplicate`、`--eol`、`--json` 或 `--machine` 组合一律以退出码 129（`LBR-CLI-002`）与空 stdout 拒绝。回归：`ls_files_test::{lf06b_deleted_format,lf06b_modified_format,lf06b_incompatible_flags_exit,lf06c_json_machine_rejected,lf06c_incompatible_flags_stdout}`。
- 2026-12-02（LF-07 / #542）：在 `src/command/ls_files.rs` 新增 `--with-tree=<tree-ish>` 只读内存叠加（`resolve_with_tree_ish` + `overlay_tree_on_index`）并在 `crates/libra-core/src/utils/object_ext.rs` 新增带环路保护的 `try_load_tree_plain_items_with_mode`；自 `<tree-ish>` 移除的路径以 stage 1 参与列表、`--error-unmatch`、`-d` 与 `--format`，仍在索引中的同名路径保留当前索引条目与 OID；支持 SHA-1 与 SHA-256，绝不写入索引/对象/工作树；与 `-u`/`--unmerged`/`-s`/`--stage` 组合或遇到缺失/损坏 tree/subtree 对象时以退出码 128 与空 stdout 拒绝。回归：`ls_files_test::{lf07_overlay_contract,lf07_sha1_read_only,lf07_sha256_read_only,lf07_missing_object}` 及 `object_ext::tests::try_get_plain_items_with_storage_allows_dag_and_rejects_cycle`。
- 2026-12-02（LF-10 & LF-06A / #542）：在 `crates/libra-core/src/utils/attributes.rs` 新增 `format_eol_attr` 与复用 `ATTRIBUTES_CACHE` 的 `WorktreeAttributeResolver`，为 `ls-files --eol` 填充与 Git 2.56.0 对齐的 `attr/` 列（`text`、`-text`、`text=auto`、`text eol=lf`、`text eol=crlf`、`text=auto eol=lf`、`text=auto eol=crlf`、`binary`/`crlf=input`/子目录 `.gitattributes`/`info/attributes` 覆盖、未指定为空）；同步在 `src/command/ls_files.rs` 新增 `%(eolinfo:index)`、`%(eolinfo:worktree)`、`%(eolattr)` 三个 format atom（经 `EntryEolCache` 每条目至多读取一次，原样保留 `text eol=lf` 内部单空格，与归一化后的 `--eol` 逐字节相等），并将工作树 EOL 检测切至 `beneath::open_file_beneath_blocking` + 有界流式 `classify_eol_reader`（防 symlink 逃逸与 FIFO 阻塞）。回归：`attributes::tests::format_eol_attr_matches_git_matrix`、`ls_files_test::{lf10_eol_attribute_states,lf10_stage_eol_attributes,test_ls_files_eol_classifies_line_endings,lf06a_eol_contract,lf06a_read_only}`。

- 2026-12-06（Wave AD `PLM-05` / `#540`）：端到端支持 `CE_VALID`（`assume-unchanged`）索引标记与 `-v` 小写状态标签输出。
- 2026-12-06（Wave AE `PLM-06` / `#542`）：新增 `--recurse-submodules` 互斥诊断与 `%(objecttype)`/`%(objectsize)`/`%(objectsize:padded)` 原子（`TC-3345`/`TC-3405`）。
