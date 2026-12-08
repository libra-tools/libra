# apply 命令开发设计

## 命令实现目标

`libra apply` 将 unified-diff 或 Git 扩展/二进制补丁应用到工作树和/或索引，或进行校验（`--check`）与统计报告（`--stat`/`--numstat`/`--summary`），支持 `--apply`、`-R`/`--reverse`、`--3way`、`--index`/`--cached`、`--include`/`--exclude`、`--directory`（strip 后投影）、`-p<n>`、`--recount` 及 `--binary`/`--allow-binary-replacement`。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：默认原子写入、`--check`、`--stat`/`--numstat`/`--summary`、`--apply`（覆盖 `--check` 与报告模式）、`--recount`（含匹配 context 的 no-op；无 `--recount` 拒绝纯 context no-op）、`--binary`/`--allow-binary-replacement`（兼容无动作开关）、`-R`/`--reverse`、`--3way`（含无载荷 full-index 二进制三方回退）、`--index`/`--cached`、按命令行顺序首个匹配的 `--include`/`--exclude`、`--directory`（规范化且在 `-p<n>` 剥离后统一投影）、traditional 语法优先路径选择、quoted-prefix 解引、SVN `@@ +1 0,0 @@` 空删除投影、`-p<n>`、`--json`/`--machine`。
- 退出码：0 应用或校验通过 / 1 不可应用（上下文冲突、目标缺失、preimage 不匹配或三方冲突）/ 128 错误（非仓库、参数互斥、格式错误、无 `--recount` 纯 context no-op、超大(>64 MiB)/非 UTF-8，或目录/目标路径不安全）。
- 延后：`--unidiff-zero`、`--allow-empty`、完整 C-style 八进制转义引号路径（`DEFER-AP-01`）及部分 `--whitespace`/`--reject` 细节。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::Apply` → `command::apply::execute_safe`。
- 源码分层：`src/command/apply.rs`：`ApplyArgs`、`execute`/`execute_safe`、`ApplyOutput`（`--json`：`applies`/`files`/`applied`）、`read_patch`、`normalize_patch_quoted_prefixes`、`preprocess_patch_hunks`（纯 context no-op 拒绝与 `--recount`）、`filter_patch_sections`、`format_apply_{stat,numstat,summary}`、`prepare_patch_for_apply`/`prepare_patch_opts`、`PreparedPatch::write`、`patch_targets`/`patch_targets_with_directory`、`normalize_directory`/`project_target`/`patch_target`/`strip_path`/`resolve_safe`/`validate_patch_target`。
- 共享预处理流水线（ADR-AP-03）：quoted-prefix 规范化 → SVN 空删除元数据投影 → hunk 校验与 `--recount` 重计数 → `--include`/`--exclude` 过滤 → `-p<n>` strip + `--directory` 统一投影 + `resolve_safe`/`reject_symlink_components` 校验 → 先全量内存 prepare 后原子写入。
- 合并/补丁核心：`diffy::Patch::from_str` + `diffy::apply`（三方回退使用 `diffy::merge_bytes`）；二进制补丁使用 literal/delta 解码与 preimage OID 校验。
- 多文件拆分（`split_file_patches`）：含 `diff --git ` 则按其行拆；否则按「`--- ` 行且下一行 `+++ `」拆（避免把内容里的 `--- ...` 删除行误判为文件头）。
- 路径解析与安全（ADR-AP-01/02）：先解析 header 并按 `-p<n>` 剥离，再拼接经 `normalize_directory` 规范化的 `--directory`（拒绝绝对路径、NUL 及前导 `../`，报错含 `unable to normalize directory`），且不对 target 内的 `..` 二次归一，统一经 `resolve_safe` 与 `reject_symlink_components` 拦截越界、非规范 alias、`.libra/` 与 symlink 组件 → 128。
- 内部复用 seam：`prepare_patch_opts` 与 `patch_targets` 保持原签名供 `am` 复用；`prepare_patch_for_apply` 与 `patch_targets_with_directory` 供 `apply` 接入 post-strip `--directory` 与二进制三方回退。
- 资源边界：补丁输入与 `--recount` 重写输出均严格受 `MAX_PATCH_BYTES`（64 MiB）约束（stdin 用 `take(cap+1)`）。
- 退出语义：任一文件不可应用 → `silent_exit(1)`（工作树与索引未触碰）；解析/路径/大小错误 → 128。
- 底层操作对象：补丁输入 + 工作树与/或索引（`--check` 与纯报告模式只读零写入）。

## 实现历史

- 2026-06-30（GGT-10，`grit-gap.md` 阶段 3）：新增 `apply --check` MVP。

## 当前状态

- 公开状态：已公开（`Commands::Apply`）。
- 测试：`tests/command/apply_test.rs`（含 `ap01_*..ap08_*`, `ap11_*`, `ap12_*`、`test_apply_*` 等）、`lib::command::apply::tests` 与 `tests/compat/mail_am_basic_test.rs`。
- 用户文档：`docs/commands/apply.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | `--unidiff-zero`、`--allow-empty`、完整 C-style 引号路径转义、部分 `--whitespace`/`--reject` 细节 | 延后（见 `DEFER-AP-01`/`DEFER-AP-02`）。 |
| hunk 上限 | 1 MiB hunk 行数上限 | 暂仅补丁总大小上限（64 MiB）；hunk 级上限后续补。 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 补丁解析/应用必须继续走 `diffy`（与 `merge`/`merge-file` 一致）；写入模式落地时必须实现临时文件 + 原子 rename + 失败清理，绝不留部分写入。

- 2026-11-13（#478 LG-11，ADR-LG-07 第 1–3 条）：默认应用在全部准备/检查通过后原子写出工作树（多文件补丁任一失败零写入）；新增 `--numstat`（`ins\tdel\tpath`，二进制 `-\t-`）、`--summary`（create/delete/mode change）与 `--apply`（与报告同用时先报告后应用）；`--stat` 对齐 Git 的名称/计数列宽并省略零插入/删除子句；`-R/--reverse` 回归。测试：`test_apply_worktree_and_reports_matrix`（t4106:15、t4102:38 移植）、`apply_test` 18/18、`compat_mail_am_basic` 41/41。

- 2026-11-13（#478 LG-12，ADR-LG-07 第 3、4 条）：`--index` 在准备前校验每条受影响路径的工作树字节与索引 blob 一致（不一致报 `<path>: does not match index`、exit 128、零写入），成功后写工作树并暂存；`--cached` 只把补丁结果写入索引（`Blob` + `IndexEntry`，不触碰工作树），与 `--index` 互斥；`--include`/`--exclude` 改为按 argv 顺序首个匹配决定（Git wildmatch，`--exclude=* --include=a.txt` 跳过、反之应用）；过滤后空补丁 exit 0 且零输出。测试：`test_apply_index_cached_and_filters_matrix`（B1–B5）。

- 2026-11-13（#478 LG-13，ADR-LG-07 第 5 条）：`--3way` 隐含 `--index`（`--cached` 除外）；前像 blob 可解析时用 `diffy::merge_bytes` 合并 recorded-base/ours/theirs——干净合并记录并在应用后向 stderr 输出 `Applied patch to '<path>' cleanly.` 且暂存结果；冲突写出 markers 并写 stage 1/2/3 未合并索引，退出 1；前像缺失仍失败零写入。`--3way --cached` 只写索引。测试：`test_apply_three_way_matrix`（C1–C4），`apply_test` 20/20、`merge_test` 314/314、`compat_mail_am_basic` 41/41。

apply --numstat matches t4012 binary and text output.

apply --stat --summary aligns binary entries with git.

apply --binary is a compatibility no-op for binary patches.

apply rebuilds full-index binary patches without payload.

- 2026-11-30（WC-09b / #838 后续）：新增 `apply` 专用入口 `prepare_patch_for_apply`（`prepare_patch_opts` 默认入口保持关闭二进制三方回退，确保 `am -3` 行为不变，见 `DEFER-WC-04`），为无载荷 full-index 二进制补丁在 `--3way` 下接入三方回退：对象库同时具备 pre/post blob 且内容冲突时退出 1、工作区保留 ours、`stage_conflict_sides` 清除 stage 0 并写入 stage 1/2/3；缺 pre 或 post blob 时零写入拒绝；`resolve_local_base_blob` 补充 `load_object` 回退支持 packed blob。回归：`apply_test::apply_threeway_binary_fallback`、`command::apply::tests::default_entry_keeps_binary_threeway_disabled`、`compat_mail_am_basic`。
- 2026-12-01（AP-01 / #546）：新增 `normalize_directory`（ADR-AP-01），在 `rewrite_patch_directory` 中统一规范化 `--directory`（末尾 `/`、前导 `./`、重复 `//`、内部 `/./` 与可消解的 `some/../some/sub` 均归一为 `some/sub`），并在任何工作树写入前以 `unable to normalize directory`（exit 128、`LBR-CLI-002`）拒绝 NUL、绝对路径及前导 `../` 逃逸。回归：`apply_test::ap01_*`（7 门，覆盖 AC1–AC7）。
- 2026-12-01（AP-02 / #546）：在 `SectionHeaders` 记录 `is_git_diff`，并在 `patch_target` 中按 Git `apply.c`（ADR-AP-02）实现 traditional unified diff（无 `diff --git` 头）的纯语法 `---`/`+++` 目标选择：`--- /dev/null` 创建、`+++ /dev/null` 删除、剥离后较短 `old` 为 `new` 前缀时选 `old`、其余选解析后的 `new`（`new` 侧 strip 不足且 `old` 可解析时回退 `old`），不探测工作树，且所选路径继续经 `resolve_safe` / `validate_patch_target` 校验。回归：`apply_test::ap02_*`（6 门，覆盖 AC1–AC6）。
- 2026-12-01（AP-03 / #546）：按 ADR-AP-02/03 新增 `normalize_section_quoted_prefixes` / `unquote_header_path` / `unquote_diff_git_header_sides`，在 `execute_safe`、`prepare_patch_with_options`、`patch_targets` 与 `apply_section_content` 的 header 预处理阶段支持传统与 `diff --git` 补丁中的 `"a/"sub/file1`、`"b/"sub/file1` quoted-prefix 形式（含创建/删除），以 exit 128 拒绝未闭合/空/畸形引号与 `../`/`.libra/` 逃逸，且零分配快路径不触碰 hunk 正文；完整 C 风格反斜杠转义路径仍归 `DEFER-AP-01`。回归：`apply_test::ap03_*`（5 门，覆盖 AC1–AC5）。
- 2026-12-02（AP-04 / #546）：按 ADR-AP-03 在 `parse_section_headers` 新增 `detect_svn_empty_delete` 与 `SectionHeaders::svn_empty_delete_target`，将已验证的 SVN 空删除元数据 `@@ +1 0,0 @@`（要求 `deleted file mode`、`+++ /dev/null` 或 `+++ <path>\t(nonexistent)` 删除头且其后无非空正文行）直接投影为无 hunk 的安全空文件删除（不向 `diffy` 伪造标准 hunk），统一支持默认应用、`--check`、`--stat` 与 `--numstat`；夹带非空正文、缺失删除头或目标文件非空均 fail-closed 退出非零且零写入。回归：`apply_test::{ap04_svn_empty_delete_apply,ap04_svn_empty_delete_check,ap04_svn_empty_delete_stat,ap04_svn_malformed_body_rejected}`。
- 2026-12-02（AP-08 / #546）：按 ADR-AP-01 移除 strip 前文本重写，改为在 `-p<n>` 剥离之后经 `project_target` 统一投影已规范化的 `--directory`（覆盖工作树写入、`--index`、`--check`、`--stat`/`--numstat`/`--summary`、`--include`/`--exclude` 与 `patch_targets_with_directory`），且不对 target 内 `..` 二次归一以保持 `resolve_safe` 拒绝逃逸；同步清零 `src/command/apply.rs` 模块注释、`src/cli.rs` `Apply` `about`、`docs/commands/zh-CN/apply.md` 与本开发文档中的 check-only 失真。回归：`command::apply::tests::ap08_directory_p3_targets`、`apply_test::{ap08_directory_p3_worktree,ap08_directory_p3_index,ap08_directory_p3_check,ap08_directory_escape_rejected}`。
- 2026-12-02（AP-12 / #546）：按 ADR-AP-04 在 `preprocess_patch_hunks` 中于未开启 `--recount` 时拒绝纯 context、无 `+`/`-` 变更的 hunk fragment（退出 128、零写入，且 `--stat`/`--numstat`/`--summary` 不打印成功统计）；有实际增删行的正常 hunk 保持通过。回归：`apply_test::{ap12_noop_check_rejected,ap12_noop_stat_rejected,ap12_noop_apply_rejected,ap12_non_empty_hunk_still_succeeds}`。
- 2026-12-02（AP-11 / #546）：按 ADR-AP-04 修复 `execute_safe` 标志优先级，使 `--apply` 覆盖 `--check` 与报告标志（`--stat --check --apply`、`--check --apply`、`--numstat --check --apply` 均在校验通过后输出报告并写入工作树；`--stat --check` 无 `--apply` 时只校验并输出统计、不写入；`--stat --apply` 遇不适用 hunk 时退出 1 且零写入），并消除冗余的二次 `prepare_patch_for_apply`。回归：`apply_test::{ap11_stat_check_apply_writes,ap11_check_apply_writes,ap11_numstat_check_apply_writes,ap11_stat_apply_failure_no_write,ap11_stat_check_without_apply_no_write}`。
- 2026-12-02（AP-06 / #546）：按 ADR-AP-03/04 新增 `--recount` 开关，在 `preprocess_patch_hunks` 中依据 hunk 实际 body 行重算 `@@` 计数（支持不准确行计数补丁与匹配 context 的纯 context no-op fragment，拒绝不匹配 context、截断/畸形 hunk、异常行与逃逸路径，且强制 64 MiB `MAX_PATCH_BYTES` 上限），并将 `--recount` 移出文档 Deferred 列表。回归：`apply_test::{ap06_recount_inaccurate_counts_apply,ap06_recount_check_matching_noop,ap06_recount_check_mismatch_rejected,ap06_recount_stat_and_apply,ap06_recount_escape_rejected,ap06_recount_malformed_rejected}`。
- 2026-12-02（AP-07 / #546）：按 ADR-AP-05 在 `ApplyArgs` 新增 `--allow-binary-replacement` Git 兼容无动作开关（与 `--binary` 并存），保持既有 literal/delta 解码、preimage OID 校验、长度/畸形拒绝（exit 128）与 `../`/`.libra/` 路径安全边界不变。回归：`apply_test::{ap07_binary_replacement_literal_apply,ap07_binary_replacement_delta_apply,ap07_binary_replacement_preimage_mismatch,ap07_binary_replacement_malformed_rejected,ap07_binary_replacement_escape_rejected}`。
- 2026-12-06（Wave AC `SAA-09`）：畸形文本与二进制补丁统一输出 Git 精确的 `error: corrupt patch at <file>:<line>`（含 `<stdin>:<line>` 与 `--stat`/`--numstat`/`--summary`），并为 `--summary` 补齐带 Git 前缀折叠的 `rename`/`copy` 摘要行。

- 2026-12-06（Wave AD `SAA-01` / `#547`）：共享补丁预处理管线扩展至完整 `WhitespaceMode`（`nowarn`/`warn`/`fix`/`strip`/`error`/`error-all`），同时支撑 `am --whitespace`。
- 2026-12-06（Wave AE `DFP-22` / `#856`）：暴露 `--whitespace=<mode>`（遵守 `apply.whitespace` / `core.whitespace`），支持跨路径非重命名 `--no-index` 补丁（`a/pre -> b/post`，`t4065#5`）。
- 2026-12-08（Wave AG `GAW-08` / `#755`）：完整实现 Git C 风格八进制/反斜杠引号路径解转义（关闭 `DEFER-AP-01` / `TC-3106` / `t4120#9`），继续零写入拒绝 `\000`、无效转义/UTF-8 与路径逃逸。
