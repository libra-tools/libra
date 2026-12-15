# merge-file 命令开发设计

## 命令实现目标

`libra merge-file` 对三个磁盘文件做文件级三路合并（以 `<base>` 为祖先合并 `<current>` 与 `<other>`），不触碰 branch merge sequencer。复用 `merge.rs` 的共享内建 driver 内容层，保证 text 冲突标记一致，并在仓库内继承按路径的 binary/union 分派。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：`merge-file [--object-id] [-p|--stdout] [--diff3] [-q|--quiet] [--ours|--theirs|--union] [-L <label>]... [--marker-size=<n>] [--diff-algorithm=<myers|histogram>] <current> <base> <other>`、`merge.conflictStyle` 配置层叠（`merge`/`diff3`；拒绝非法值与 `zdiff3`）、`XDL_MERGE_ZEALOUS_ALNUM` 冲突块化简、`--json`/`--machine`（含 `--object-id` 全部 `-p`/非 `-p` 与干净/冲突路径）、仓库内 `merge` gitattribute / `merge.default` 的 text/binary/union 分派、二进制输入检测、空文件、就地写入 + worktree-local gitdir 的 `merge-file-backup/` 备份（W2 §C.4.3）。仓库外文件模式恒按 text，忽略同目录 attributes 与 repo config（但仍应用 global/system `merge.conflictStyle`）。
- 退出码：0 干净 / 1 冲突（无论冲突数固定 1，stderr 静默）/ 128 错误 / 129 用法错误。
- **差异**：冲突退出码固定 1（Git 报告冲突数量——本实现按 grit-gap 计划固定 1）；默认标签为文件名或 `--object-id` 原始参数（与 Git 一致，可用 `-L` 覆盖）。
- 延后项：`--diff-algorithm=minimal|patience`、`merge.conflictStyle=zdiff3`、`--object-id` 的 stage `:0:`–`:3:` 与相对 cwd `:./`/`:../` 语法、外部 merge driver。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::MergeFile` → `command::merge_file::execute_safe`（文件模式 `CommandPreflight::none()`；`--object-id` 模式 `CommandPreflight::repo_hash_kind_without_schema_guard` + `MutationClass::ReadOnly`）。
- 源码分层：`src/command/merge_file.rs`：`MergeFileArgs`、`execute`/`execute_safe`/`execute_object_id`、`MergeFileOutput`（`--json`/`--machine`：`conflict`/`written`/`merged?`/`oid?`）、`parse_object_id_spec`/`read_blob_object`/`resolve_index_blob_oid`/`resolve_merge_file_conflict_style`/`resolve_merge_diff_algorithm`、`read_input`/`write_with_backup`/`backup_path`。
- 合并核心：仓库内文件模式先用 `merge::read_merge_default_driver` + `builtin_merge_driver_for_path(<current>)` 选择内建 driver，再调共享 `merge_bytes_with_driver_and_algorithm(base,current,other, ...)`；仓库外文件模式固定 `BuiltinMergeDriver::Text`。`--diff3` / `merge.conflictStyle=diff3` 控制 text 冲突样式。**注意底层参数序为 (ancestor, ours, theirs)**。
- 二进制检测：三方任一含 NUL 字节 → 128（`StableErrorCode::Unsupported`）。
- 输出：
  - 文件模式：`-p` 非 json → 原始字节写 stdout；`-p` + json/machine → `{ conflict, written: false, merged }`；无 `-p` → `write_with_backup` 覆盖 `<current>`，json/machine 输出 `{ conflict, written: true }`。
  - `--object-id` 模式：`-p` 非 json → 原始字节写 stdout（只读）；`-p` + json/machine → `{ conflict, written: false, merged }`（只读，不混入原始正文）；无 `-p` → 先按激活 `hash_kind` 将结果（干净或默认/`-L` 冲突）经 `ClientStorage::put` 持久化为不可变 blob，人读输出 `<oid>\n`，json/machine 输出 `{ conflict, written: true, oid }`（省略 `merged`，不混入裸 oid）；写入成功后的 stdout 故障不删除已持久化 blob（forward-only）。
- 备份：仅在仓库内文件写入模式（`util::request_worktree_gitdir().ok()`）时，把原 `<current>` 备份到**当前 worktree local gitdir** 的 `merge-file-backup/<sanitized-path>`（W2 §C.4.3）；干净合并删备份，冲突保留。仓库外不备份。
- 退出码：冲突 → `CliError::silent_exit(1)`（标记/oid/envelope 已写出，冲突非错误，stderr 静默）；错误 → 128；用法错误 → 129。
- 底层操作对象：文件模式操作三个磁盘文件 + （写模式）worktree-local `merge-file-backup/`；`--object-id` 模式只读当前 worktree `path::index()` 与共享 `path::objects()`，仅无 `-p` 时向 `path::objects()` 追加结果 blob，绝不改写 index、refs 或工作树。

## 实现历史

- 2026-06-30（GGT-07，`grit-gap.md` 阶段 2）：新增；复用 `diffy`（与 `merge.rs::try_merge_blob_contents` 同源）。

## 当前状态

- 公开状态：已公开（`Commands::MergeFile`）。
- 测试：`tests/command/merge_file_test.rs`（干净合并 / 冲突标记 + exit 1 / diff3 / `-p` 不改文件 / 写模式覆盖 / 干净无备份 / 冲突留备份 / 二进制 128 / 空文件 / 缺文件 128 / `--json` / 仓库内 union+binary driver / 仓库外恒 text）。
- 用户文档：`docs/commands/merge-file.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 算法与冲突样式 | `--diff-algorithm=minimal|patience`、`merge.conflictStyle=zdiff3` | 延后（DEFER-554-01）；显式返回 128/`LBR-UNSUPPORTED-001`。 |
| 对象扩展语法 | `--object-id` stage `:0:`–`:3:`、相对 cwd `:./`/`:../`、revision/tree/search | 延后（DEFER-554-02）；解析前白名单明确拒绝。 |
| 退出码精度与外部 driver | 冲突退出码固定 1（非冲突计数）、外部 merge driver | 按 grit-gap 与 DEFER-554-03 延后。 |
| EOL | 完整 CRLF/`text=auto` 归一化 | 暂按字节处理（D5 textconv 有意差异）。 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 合并核心必须继续走 `merge_bytes_with_driver`；其中 text/union 的行级合并继续由共享 `diffy` 路径承载，不得自建第二套行级合并/标记逻辑。

## 2026-11-25（MX-13 / M-MF MF5）

- 移除 `merge-file` 冲突时的 `warning: conflicts during merge...`（`--stdout` 与原地写入两条路径），stderr 保持与 Git 一致的静默；退出码 1 与冲突标记仍表达结果。补 `merge_file_conflict_is_silent_on_stderr` 覆盖两种路径。`-q/--quiet` 保留为 no-op。

## 2026-12-01（M554-01 & M554-02 / #554）

- M554-01：在 `src/command/merge_file.rs` 新增 `resolve_merge_file_conflict_style`，在解析并读取文件之前按 `ScopedConfig` 作用域层叠读取 `merge.conflictStyle`（仓内 `System -> Global -> Local -> Worktree`，仓外 `System -> Global`，SQLite 与 Redb 双后端均兼容）。非法值即使携带 `--diff3` 也先以 128 (`LBR-CLI-002`) 失败；`zdiff3` 明确以 128 (`LBR-UNSUPPORTED-001`) 拒绝而非回退 `merge`；有效配置由显式 `--diff3` 覆盖。回归：`merge_file_test::issue_554_config_style`。
- M554-02：修复 `src/command/merge/conflict.rs::resolve_conflicted_content` 的 `ConflictResolution::Union` 分支：当 `ours` 片段非空且不以 `\n` 结尾时，根据前文是否以 `\r\n` 结尾插入 `\r\n` 或 `\n` 分隔符后再拼接 `theirs`，不引入多余尾随 LF，保持 `--ours`/`--theirs` 原合同。回归：`merge_file_test::issue_554_union_eof`、`merge::tests::union_retains_only_both_conflicting_sides_in_order`。
- M554-16 & M554-12：在 `MergeFileArgs` 新增 `--object-id`，并在 `src/command/merge_file.rs` 新增解析前白名单 `parse_object_id_spec`（明确拒绝绝对路径、`..` 越界、stage `:0:`–`:3:`、revision/tree 与搜索表达式，且绝不回退到文件系统读取）与 `execute_object_id`；在 `src/cli.rs` 为 `--object-id` 启用只读仓库/hash-kind 预检（普通文件模式仍可在仓库外运行），并将 `MergeFile(args) if args.stdout || args.object_id` 归类为 `MutationClass::ReadOnly` 以保证 `-p` 对象合并不会向 `.libra/objects` 写入 Operation Log v2 快照。当前开放普通 worktree 下三个完整 40 位 SHA-1 blob OID 的 `-p` 只读干净合并（缺失或非 blob OID 合并前报 128/`LBR-CLI-003`；对象库、index、refs 与工作树四类快照不变）；index `:path`、SHA-256、linked worktree、冲突、非 `-p` 写入及 `--json`/`--machine` 组合均明确以 128/`LBR-UNSUPPORTED-001` 拒绝。回归：`merge_file_test::issue_554_object_spec_rejections`、`merge_file_test::issue_554_sha1_oid_clean`。
- M554-03：扩展 `execute_object_id` 与新增 `resolve_index_blob_oid`，支持普通 SHA-1 worktree 下通过 `Index::load_with_hash_kind` 读取所选仓库自身 index 的规范 `:path`（stage 0）条目进行 `-p` 只读干净合并；缺失 index 路径在合并前以 128/`LBR-CLI-003` 失败，不改写对象库/index/refs/工作树；SHA-256、linked worktree、冲突、非 `-p` 写入及 `--json`/`--machine` 组合继续明确以 128/`LBR-UNSUPPORTED-001` 拒绝。回归：`merge_file_test::issue_554_index_objects`。
- M554-06：解除 `execute_object_id` 的仅 SHA-1 守卫，沿用 `src/cli.rs` 已有的 `CommandPreflight::repo_hash_kind_without_schema_guard` 按仓库激活 `hash_kind`（SHA-1/SHA-256）解析 64 位 SHA-256 blob OID 及 `:path` index 条目进行 `-p` 只读干净合并，保持四类快照不变。回归：`merge_file_test::issue_554_sha256_objects`。
- M554-05：在 `src/command/merge/content.rs` 为默认 `ConflictStyle::Merge` 补齐 Git `XDL_MERGE_ZEALOUS_ALNUM` 冲突块化简（`lines_contain_alnum`、`simplify_refined_merge_segments`）：块内与相邻冲突块之间不超过 3 行或不含 ASCII 字母数字字节的非冲突间隙折叠进单个冲突块，保护 `Diff3`/`ZDiff3`、`--ours`/`--theirs` 及共享 merge 调用者。回归：`merge_file_test::issue_554_conflict_refinement`、`command::merge::refine::*`。
- M554-04：在 `MergeFileArgs` 新增 `--diff-algorithm <ALGORITHM>`，在 `src/command/merge/content.rs` 新增 `MergeDiffAlgorithm`（`Myers`/`Histogram`）与基于 `similar::capture_diff_slices` + `xdiff/xmerge.c` 算法的 `merge_bytes_with_driver_and_algorithm`，真实改变三路合并结果；未知算法在读写前以 129/`LBR-CLI-002` 拒绝，`minimal`/`patience` 以 128/`LBR-UNSUPPORTED-001` 拒绝，未传选项时保持原有默认路径。回归：`merge_file_test::issue_554_merge_algorithms`。
- M554-18 & M554-08：在 `execute_object_id` 提前执行 hash-kind 长度/格式校验并在 `:path` 解析后复核 OID 长度（SHA-1 仓拒 64 位 SHA-256 OID 及错配 SHA-256 index，SHA-256 仓拒 40 位 SHA-1 OID 及错配 SHA-1 index，均在合并前以 128 退出且四类快照不变）；同时解除 `--object-id -p` 冲突守卫，向 stdout 输出默认原始参数标签或 `-L` 自定义标签的冲突正文并静默退出 1（四类快照不变）。回归：`merge_file_test::issue_554_hash_kind_mismatch`、`merge_file_test::issue_554_object_conflicts_stdout`。

## 2026-12-02（M554-17, M554-19 & M554-09 / #554）

- M554-17 & M554-19：解除 `execute_object_id` 的 linked worktree 守卫，使 SHA-1 与 SHA-256 linked worktree 均通过 `path::index()` 读取本工作树专属 index（`main/.libra/worktrees/<name>/index`，不借用主工作树 index）并通过 `path::objects()` 读取共享对象库，保持四类只读快照不变。回归：`merge_file_test::issue_554_linked_objects`、`merge_file_test::issue_554_linked_objects_sha256`。
- M554-09：在 `execute_object_id` 开放无 `-p`/`--stdout` 的干净合并结果持久化：完成全部输入校验、对象读取与合并后，仅对无冲突结果按激活 `hash_kind` 计算 `ObjectHash::from_type_and_data(ObjectType::Blob, &merged)`、经 `ClientStorage::put` 写入当前所选仓库对象库并在 stdout 打印 `<oid>\n`（退出 0，不改 index/refs/工作树；对象不可变/forward-only，不在输出失败时删除已写 blob）。回归：`merge_file_test::issue_554_object_write_clean`。

## 2026-12-02（M554-14/20/15/21/10/22/24/11/23/25 / #554 23/23 闭环）

- M554-14 & M554-15：移除 `execute_object_id` 的 `--json`/`--machine` 守卫，`-p` 结构化模式复用 `emit_json_data("merge-file", ...)` 输出 `{ conflict, written: false, merged }`（省略 `oid`），clean 退出 0、conflict 静默退出 1，`--machine` 输出单行可解析 NDJSON 且不混入原始正文，保持四类只读快照不变。回归：`merge_file_test::issue_554_object_json`、`merge_file_test::issue_554_object_machine`。
- M554-20 & M554-21：扩展 `MergeFileOutput` 增加可选字段 `oid`（`#[serde(skip_serializing_if = "Option::is_none")]`），clean 非 `-p` 对象持久化在 `--json`/`--machine` 模式下输出 `{ conflict: false, written: true, oid }`（省略 `merged`，不混入裸 OID），退出 0，支持 SHA-1/SHA-256 与 linked worktree，按返回 OID 读回预期 blob 且 index/refs/工作树不变。回归：`merge_file_test::issue_554_object_json_write`、`merge_file_test::issue_554_object_machine_write`。
- M554-10 / M554-22 / M554-24：移除 `execute_object_id` 非 `-p` 冲突守卫，开放默认标签（TC-3141）冲突结果 blob 持久化（SHA-1/SHA-256 及 linked worktree，逐字节与真实 `git merge-file --object-id` 产物和 OID 一致），人读输出 `<oid>\n`、`--json`/`--machine` 输出 `{ conflict: true, written: true, oid }`（省略 `merged`，单行 NDJSON 无裸 OID 混写），均静默退出 1 且 index/refs/工作树不变；遵循 forward-only 恢复，stdout 写入失败时不删除已持久化 blob。回归：`merge_file_test::issue_554_object_write_conflict`、`merge_file_test::issue_554_object_write_conflict_structured`、`merge_file_test::issue_554_object_write_conflict_machine`。
- M554-11 / M554-23 / M554-25：覆盖自定义 `-L` 标签（TC-3142，含三标签 `--diff3`）的非 `-p` 冲突结果 blob 持久化及人读 / `--json` / `--machine` 输出合同（SHA-1/SHA-256 及 linked worktree，逐字节与真实 Git 产物与 OID 一致），静默退出 1 且 index/refs/工作树不变、stdout 故障后 blob 留存不删除。回归：`merge_file_test::issue_554_object_write_labels`、`merge_file_test::issue_554_object_write_labels_structured`、`merge_file_test::issue_554_object_write_labels_machine`。
