# merge-file 命令开发设计

## 命令实现目标

`libra merge-file` 对三个磁盘文件做文件级三路合并（以 `<base>` 为祖先合并 `<current>` 与 `<other>`），不触碰 branch merge sequencer。复用 `merge.rs` 的共享内建 driver 内容层，保证 text 冲突标记一致，并在仓库内继承按路径的 binary/union 分派。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：`merge-file [-p|--stdout] [--diff3] [-q|--quiet] <current> <base> <other>`、`--json`/`--machine`、仓库内 `merge` gitattribute / `merge.default` 的 text/binary/union 分派、二进制输入检测、空文件、就地写入 + worktree-local gitdir 的 `merge-file-backup/` 备份（W2 §C.4.3）。仓库外恒按 text，忽略同目录 attributes 与 repo config。
- 退出码：0 干净 / 1 冲突（无论冲突数固定 1）/ 128 错误。
- **差异**：冲突标记标签为 `ours`/`theirs`（与 `merge.rs` 的 diffy 输出一致），非文件名；冲突退出码固定 1（Git 报告冲突数量——本实现按 grit-gap 计划固定 1）。
- 未公开（延后，`diffy` 0.4 不支持自定义标签/择边）：`-L <label>`、`--ours`/`--theirs`/`--union`、`--marker-size`。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::MergeFile` → `command::merge_file::execute_safe`。
- 源码分层：`src/command/merge_file.rs`：`MergeFileArgs`（`stdout`/`diff3`/`quiet`/`current`/`base`/`other`）、`execute`/`execute_safe`、`MergeFileOutput`（`--json`：`conflict`/`written`/`merged?`）、`read_input`/`write_with_backup`/`backup_path`。
- 合并核心：仓库内先用 `merge::read_merge_default_driver` + `builtin_merge_driver_for_path(<current>)` 选择内建 driver，再调共享 `merge_bytes_with_driver(base,current,other)`；仓库外直接固定 `BuiltinMergeDriver::Text` 且不读取 attributes/config。`--diff3` 只控制 text 冲突样式。**注意底层参数序为 (ancestor, ours, theirs)**。
- 二进制检测：三方任一含 NUL 字节 → 128 `cannot merge binary files: <file>`（`StableErrorCode::Unsupported`）。
- 输出：`-p` 非 json → 原始字节写 stdout；`-p` + json → merged 文本放进 JSON `merged` 字段（避免与 envelope 混在 stdout）；无 `-p` → `write_with_backup` 覆盖 `<current>`。
- 备份：仅在仓库内（`util::try_get_worktree_gitdir(None).ok()`）时，把原 `<current>` 备份到**当前 worktree local gitdir** 的 `merge-file-backup/<sanitized-path>`（W2 §C.4.3：备份对象属于本 worktree，两个 worktree 合并同名文件互不覆盖/清理对方备份；main 的 local gitdir 即 `.libra`，单 worktree 行为不变）；干净合并删备份，冲突保留 + （非 `-q`）提示。仓库外不备份（合并照常）。
- 退出码：冲突 → `CliError::silent_exit(1)`（标记已写出，冲突非错误）；错误 → 128。
- 底层操作对象：三个磁盘文件 + （写模式）worktree-local `merge-file-backup/`。无对象库/refs/网络写入；不校验内容对应 blob。

## 实现历史

- 2026-06-30（GGT-07，`grit-gap.md` 阶段 2）：新增；复用 `diffy`（与 `merge.rs::try_merge_blob_contents` 同源）。

## 当前状态

- 公开状态：已公开（`Commands::MergeFile`）。
- 测试：`tests/command/merge_file_test.rs`（干净合并 / 冲突标记 + exit 1 / diff3 / `-p` 不改文件 / 写模式覆盖 / 干净无备份 / 冲突留备份 / 二进制 128 / 空文件 / 缺文件 128 / `--json` / 仓库内 union+binary driver / 仓库外恒 text）。
- 用户文档：`docs/commands/merge-file.md`（EN + zh-CN）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 标签/择边 | `-L <label>`、`--ours`/`--theirs`/`--union`、`--marker-size` | 延后；`diffy` 0.4 不支持自定义标签/择边。 |
| 退出码精度 | 冲突退出码固定 1（非冲突计数） | 按 grit-gap 计划固定 1（稳定、不随 `-p` 变化）。 |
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
- M554-09：在 `execute_object_id` 开放无 `-p`/`--stdout` 的干净合并结果持久化：完成全部输入校验、对象读取与合并后，仅对无冲突结果按激活 `hash_kind` 计算 `ObjectHash::from_type_and_data(ObjectType::Blob, &merged)`、经 `ClientStorage::put` 写入当前所选仓库对象库并在 stdout 打印 `<oid>\n`（退出 0，不改 index/refs/工作树；对象不可变/forward-only，不在输出失败时删除已写 blob）；无 `-p` 冲突结果在写入前以 128 (`LBR-UNSUPPORTED-001`) 明确拒绝（留待 M554-10/M554-11）；`--json`/`--machine` 与 `--object-id` 组合继续明确拒绝（留待 M554-14/15/20/21）。回归：`merge_file_test::issue_554_object_write_clean`。
