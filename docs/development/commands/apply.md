# apply 命令开发设计

## 命令实现目标

`libra apply --check` 校验一个 unified-diff 补丁能否干净应用到当前工作树，**不写入**。MVP：解析 + 路径安全 + 试应用 + 退出码；真正写入（临时文件 + 原子 rename）为后续扩展。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：`apply --check [-p<n>] [<patch>...]`（无文件时读 stdin）、单/多文件 unified diff、新增（`--- /dev/null`）/修改/删除（`+++ /dev/null`）、`--json`/`--machine`。
- 退出码：0 可应用 / 1 不可应用（上下文冲突或目标缺失）/ 128 错误（非仓库、未带 `--check`、格式错误/超大(>64 MiB)/非 UTF-8、目标路径不安全）。
- 未公开（延后）：真正写入（无 `--check`）、`--index`/`--cached`、`--3way`、`--reverse`、`--unidiff-zero`、二进制补丁、rename/mode hunk。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::Apply` → `command::apply::execute_safe`。
- 源码分层：`src/command/apply.rs`：`ApplyArgs`（`check`/`strip`(`-p<n>` 默认 1)/`patches`）、`execute`/`execute_safe`、`ApplyOutput`（`--json`：`applies`/`files`）、`read_patch`/`split_file_patches`/`patch_target`/`strip_path`/`resolve_safe`。
- 合并/补丁核心：`diffy::Patch::from_str`（跳过 `diff --git`/`index` 前导）+ `diffy::apply(base, &patch)`（Ok=可应用 / Err=不可应用）。与 `merge`/`merge-file` 同一 `diffy` 引擎。
- 多文件拆分（`split_file_patches`）：含 `diff --git ` 则按其行拆；否则按「`--- ` 行且下一行 `+++ `」拆（避免把内容里的 `--- ...` 删除行误判为文件头）。
- 路径解析与安全（`patch_target` + `strip_path` + `resolve_safe`）：目标取 modified 侧（删除取 original 侧），`-p<n>` 剥离前导组件；`resolve_safe` 拒绝绝对路径、空/`.`/`..` component、NUL、`.libra/` 内部，防止 path alias 绕过 collision check，并用 `util::is_sub_path` 守卫越出工作树；`reject_symlink_components` 拒绝通过已有 symlink 逃逸 → 128。
- 内部复用 seam：`prepare_patch` 先在 memory 中算出所有 target 结果，`PreparedPatch::write` 才以 atomic rename 写入并恢复已有 permissions；仅供 `am` 使用，公开 `apply` 仍严格 check-only。
- 资源边界：补丁 > 64 MiB → 128（`MAX_PATCH_BYTES`，stdin 用 `take(cap+1)`）。
- 输入：positional 补丁文件（拼接）或 stdin（无文件时）。
- 退出语义：任一文件不可应用 → `silent_exit(1)`（工作树未触碰）；解析/路径/大小错误 → 128。
- 底层操作对象：补丁输入 + 只读工作树文件。**无写入**（--check）。

## 实现历史

- 2026-06-30（GGT-10，`grit-gap.md` 阶段 3）：新增 `apply --check` MVP。

## 当前状态

- 公开状态：已公开（`Commands::Apply`）。
- 测试：`tests/command/apply_test.rs`（干净修改 exit 0、上下文不符 exit 1、新文件、多文件、`-p0`、stdin、路径越界/非规范 alias/symlink component/`.libra/` 128、缺 `--check` 128、格式错误 128、`--json`、非仓库 128）。
- 用户文档：`docs/commands/apply.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 写入模式 | 真正应用（无 `--check`）+ 临时文件 + 原子 rename + 回滚 | **有意延后**（计划「写入模式（未来扩展）」）；当前必须带 `--check`，否则 128。 |
| 兼容差异项 | `--index`/`--cached`/`--3way`/`--reverse`/`--unidiff-zero`/二进制/rename/mode | 延后。 |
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
