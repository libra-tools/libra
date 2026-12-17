# `libra restore` 开发设计

## 命令实现目标

`libra restore` 的目标是从索引、工作区或指定来源恢复文件内容。实现需要支持 staged/worktree、`--source <tree-ish>` 来源解析、pathspec 处理、冲突阶段 `--ours/--theirs/-2/-3` + `--ignore-unmerged`（仅写工作树，索引保持未合并；未合并路径的普通 restore 报错 `LBR-CONFLICT-001`/128）与 overlay 模式 `--overlay`/`--no-overlay`（真实切换，最后给出的生效：overlay 仅创建/更新 source 中的路径、不移除 source 中缺失的已跟踪路径；默认 no-overlay 移除它们），`--merge`/`--conflict=merge|diff3`（从索引 stage 重建冲突标记写回工作树——Libra 的整文件 `ours`/`theirs` 标记，标签为通用 `ours`/`theirs`，非 Git 行级 3-way（注：`libra merge`/`cherry-pick` 已改为行级；restore 索引-stage 重建仍整文件）；diff3 额外含 base 块；zdiff3 不支持）也已支持，同时把 patch、progress 进度条等能力列为差异（`--no-progress` 已作为接受式 no-op 公开）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`--source` / `--staged` / `--worktree`、路径 restore、冲突阶段 `--ours`/`-2` 与 `--theirs`/`-3`（写工作树、索引保持未合并）+ `--ignore-unmerged`（跳过未合并路径）、overlay 模式 `--overlay`/`--no-overlay`（真实切换、最后给出的生效：overlay 不移除 source 中缺失的已跟踪路径；默认 no-overlay 移除）与 `--no-progress`（接受式 no-op：Libra 的 restore 从不渲染进度条）已支持；未合并路径的普通 restore 被拒绝（`LBR-CONFLICT-001`/128）；`--merge`/`--conflict=merge|diff3`（从索引 stage 重建冲突标记，Libra 整文件标记格式；diff3 含 base 块；zdiff3→`LBR-CLI-002`/129）已支持；patch 变体与 `--progress` 进度条尚未公开。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/restore.rs`。参数/子命令类型包括：`RestoreArgs`；输出、错误或状态类型包括：`RestoreError`、`RestoreOutput`；主要执行函数包括：`execute_safe`、`run_restore`、`restore_worktree_tracked`、`restore_index_tracked`、`execute_to_output`（`execute` 仅为 `execute_safe` 的薄包装；`execute_checked`、`execute_checked_typed` 为供 `worktree.rs` 与 `checkout`/`clone` 调用的遗留公开 API，不在常规 CLI 分发路径上）。
- 执行路径：CLI 直接分发到 `execute_safe`（`src/cli.rs` 调用 `command::restore::execute_safe`），由其负责 CLI 安全包装、错误映射和输出配置；核心领域逻辑集中在私有 `run_restore`（再调用 `restore_worktree_tracked` / `restore_index_tracked`）；`execute_checked` / `execute_checked_typed` 是遗留路径，常规 CLI 分发不走它们；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；LFS 路径会按 `.libra_attributes` 生成 pointer、锁或 batch 请求；工作树路径会显式处理目录、注册表和删除/保留语义。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/restore.rs"]
    B --> C["参数模型<br/>RestoreArgs"]
    C --> D["执行路径<br/>execute_safe → run_restore → restore_worktree_tracked / restore_index_tracked"]
    D --> E["底层对象<br/>IndexEntry / Index / .libra/index / Blob"]
    D --> F["输出与错误<br/>RestoreError / RestoreOutput"]
    E --> G["副作用边界<br/>写入索引/工作树需先预检"]
```

- 底层操作对象：`IndexEntry`（索引条目，承载路径、mode、object id 和 stat 元数据）；`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`Tree`（由索引或对象遍历生成的目录树对象）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ClientStorage`（本地/分层对象存储读写入口）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`ObjectType`（blob/tree/commit/tag 类型分派）；LFS pointer / lock / batch 对象（`.libra_attributes` 驱动的大文件路径）；worktree registry / filesystem layout（附加工作区登记、路径和删除边界）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-06 `31378911`（`feat(restore): conflict-stage restore --ours/--theirs/-2/-3, --ignore-unmerged, unmerged guard`）：首次引入 conflict-stage restore；该提交在一次 reconcile 中被回退（参数从 `RestoreArgs` 丢失）。2026-06-25 由原提交内容恢复并适配当时已新增的 `--no-overlay`/`--no-progress`/`--pathspec-from-file` 字段：`--ours`/`-2`（冲突 stage 2）、`--theirs`/`-3`（冲突 stage 3）写工作树、索引保持未合并；`--ignore-unmerged` 跳过未合并路径；普通 restore 命中未合并路径报 `RestoreError::PathUnmerged`（`LBR-CONFLICT-001`/128）；缺失阶段报 `RestoreError::MissingStageVersion`。四个互斥关系经 clap `conflicts_with_all` 表达（→ `LBR-CLI-002`/129）。
- 2026-06-09 `17d26c76`（`fix(pull): avoid fast-forward hang from whole-worktree restore`）：实现修正：avoid fast-forward hang from whole-worktree restore；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-06-25 `feat(restore): real --overlay overlay mode`：将原本作为接受式 no-op 的 `--no-overlay` 升级为真实的 overlay 切换对。新增 `--overlay`，与 `--no-overlay` 经 `overrides_with` 互为切换（最后给出的生效）；`overlay` 透传给 `restore_worktree_tracked`/`restore_index_tracked`。两种模式都仍计算「source 中存在但目标缺失」的发现集（用于重建/新增），overlay 仅通过门控真正的删除分支实现「不移除 source 中缺失的已跟踪路径」，从而只创建/更新 source 中的路径。同时修复一个既有 bug：已删除目录的 pathspec 经 `integrate_pathspec` 会以裸目录形式进入 `file_paths`，重建其子文件后再被当作 blob 哈希会 panic；三处 worktree restore（`restore_worktree_tracked` 与两个遗留 `restore_worktree*`）新增 `file_paths.retain(只保留 source blob 或现存文件)` 守卫。
- 2026-07-02（`lore.md` Phase 1 / 1.2 收尾）：conflict-stage restore 核心（`--ours`/`--theirs` 等）本已落地；本轮补 Git-fidelity——modify/delete 缺失阶段在默认 no-overlay 下删除工作树文件（exit 0）而非报错，`--overlay` 下仍报 `MissingStageVersion`；`restore_conflict_stage` 改返回 `(restored, deleted)` 并填充 `RestoreOutput.deleted_files`。确认 merge/rebase/cherry-pick 均写 stages 1/2/3，rebase 的 --ours/--theirs 语义 swap 为纯文档。纠正 `MissingStageVersion` 注释（原误称对齐 `git restore`，实为 Git overlay 模式行为）。新增 4 个集成测试（modify/delete 删除、delete/modify 删除、`--json` 报 deleted_files、`--overlay` 缺失阶段报错）。
- 2026-07-12（P1-05e R14 补强）：worktree 与 conflict-stage restore 在写入前统一预检目录转换；空的已物化 gitlink 目录可被删除或替换为 blob/symlink，非空目录返回 `NonEmptyWorktreeDirectory`，且在任何已选路径变更前 fail-closed，避免部分写入或递归删除嵌套仓库/用户数据。
- 2026-09-04（plan-20260903 MG-00 / ADR-MG-01）：反向转换补齐——把 `160000` 指针 materialize 成目录占位时，会先删掉恰好落在该路径上的普通文件/符号链接。反向同理：source 不再声明该指针时，plain restore 会删掉那一格路径上的东西。两个方向合为一条规则——仅当索引把该路径记为**普通 tracked 内容**（可恢复）或它是目录（空占位可删、非空由 `NonEmptyWorktreeDirectory` 拦）时才允许改动；否则以 `RestoreError::SubmodulePathNotOwned`（`LBR-CONFLICT-002`）在任何写入前拒绝（`ensure_submodule_path_is_replaceable`，source/index 与 `--ours`/`--theirs` 两条预检共用）。`--merge` 渲染的是冲突标记**文件**、不会建目录占位，故不适用。另新增只读入口 `preflight_worktree_restore_to_commit`，供 `merge` 的 fast-forward 在移动 ref 之前复用同一套预检（restore 本身刻意排在指针更新之后）。
- 2026-07-12（P1-05e R20 补强）：`restore --merge` / `--conflict=diff3` 纳入同一目录转换预检；空目录可替换为普通 marker 文件，任一命中目录非空时在写入所有已选路径前返回 `NonEmptyWorktreeDirectory`。空目录与多路径 fail-before-mutation 回归均先红后绿。
- 2026-07-09（plan-20260708 P0-11）：源码核对确认旧 restore 只按 blob hash 写普通文件，导致 tree 中 mode `120000` 的 symlink 被物化为普通文件。当前 `RestoreTarget` 保留 `TreeItemMode`，工作树恢复用 `restore_target_to_file_typed`：symlink 写为真实 symlink，普通文件会先移除同名 symlink 再写入；`restore --merge` 重建冲突标记前也会移除同名 symlink，避免把 marker 写到链接目标；非支持平台返回 `RestoreError::SymlinkUnsupported`（stable code `Unsupported`）。回归守卫：`compat_symlink_basic`。
- 2026-07-09（plan-20260708 P1-01）：`restore` 的普通 restore、`--staged`、`--worktree`、`--ignore-unmerged`、conflict-stage restore、`--merge` 与内部 `execute_checked*` 调用统一接入 `src/utils/pathspec/`。当前支持 plain prefix、wildcard、`:(top)`/`:/`、`:(glob)`、`:(literal)`、`:(icase)`、`:(exclude)`、`:!`、`:^`，并按 `core.ignorecase` 作为默认大小写策略；wildcard-looking pattern 仍匹配同名字面路径或目录前缀（Git bracket-file / bracket-directory 行为）；`--pathspec-from-file` 为空时显式报错，避免空文件变成全仓恢复。回归守卫：`compat_pathspec_magic::restore_honors_shared_pathspec_magic`。
- 2026-12-02（issues/542 LF-08）：`restore` 路径选择最终仍走共享 pathspec 引擎的 `matches_path`，因此子目录 `:(icase)` 自动继承「保持 cwd 字面前缀、只折叠 pathspec 本体」语义。回归守卫：`restore_test::lf08_icase_restore_regression`。
- 2026-09-20（issues/470 FM-01）：引入共享工作树 blob 原语 `src/utils/worktree_blob.rs`（复用 `StreamingAtomicFile` 的同目录临时文件 + rename）：普通文件按条目 mode 创建（`100755`→`0777`、`100644`→`0666`，内核应用进程 `umask`），替换已有文件时原子发布内容与权限并清除遗留可执行位；symlink 用临时链接 + rename 替换。`restore_target_to_file_typed`（含 LFS 本地缓存与下载路径）、`restore_conflict_merge`、遗留 `restore_to_file` 与 `restore_worktree*` 改为经原语写入；`worktree_mode_matches` 比较属主可执行位，mode-only 差异触发重写；删除固定 `0644/0755` 的 `apply_worktree_target_mode`。回归：`utils::worktree_blob` 单测 4 个 + 集成 8 个（restore/switch/checkout/merge/pull/worktree/clone）。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`CSR2-01`/`CFP-17`）：解除稀疏守卫并接入 `.libra/info/sparse-checkout` 稀疏物化。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/restore.md`。
- Synopsis：`libra restore [--source <tree-ish>] [--staged] [--worktree] [(--ours | --theirs | --merge | --conflict=<style>)] [--ignore-unmerged] [--pathspec-from-file <FILE> [--pathspec-file-nul]] [<pathspec>...]`。
- 公开参数/子命令包括：`<pathspec>...`、`-s, --source <SOURCE>`、`-W, --worktree`、`-S, --staged`、`-2, --ours`（冲突 stage 2 写工作树）、`-3, --theirs`（冲突 stage 3 写工作树）、`--ignore-unmerged`（跳过未合并路径）、`--pathspec-from-file <FILE>`、`--pathspec-file-nul`、`--overlay`/`--no-overlay`（真实切换对，`overrides_with` 最后给出的生效；overlay 仅创建/更新 source 中的路径、不移除 source 中缺失的已跟踪路径，默认 no-overlay 移除）、`--no-progress`（接受式 no-op：Libra 的 restore 从不渲染进度条；字段 `no_progress` 解析后不被读取）、`--merge`（对未合并路径用 `restore_conflict_merge`+`build_conflict_markers` 从索引 stage 1/2/3 重建冲突标记写回工作树，索引保持未合并；整文件 `ours`/`theirs` 标记，独立实现、标签用通用 `ours`/`theirs`（merge.rs `write_conflict_markers` 现已改为行级 hunk + HEAD/commit-abbrev 标签；restore 仍整文件））、`--conflict <style>`（隐含 --merge：`merge` 默认 / `diff3` 含 base 块；其他值如 zdiff3 报 `RestoreError::UnsupportedConflictStyle`→`LBR-CLI-002`/129；与 ours/theirs/source/staged/ignore_unmerged 互斥）。
- plan-20260708 P1-01 后，所有 restore path filter 都先编译为共享 `PathspecSet`，再对 source tree、index stage、worktree deletion/rebuild 候选统一应用 `matches_path`；正向规格无命中时报 `RestoreError::InvalidPathspec`（`LBR-CLI-003`），但 `--ignore-unmerged` 允许被显式跳过的 unmerged 路径不触发未命中误报。
- 冲突阶段 restore（`--ours`/`-2`、`--theirs`/`-3`）：读取索引未合并条目的 stage 2/3 blob 写入工作树，索引刻意保持未合并（`libra status` 仍显示冲突直到 `libra add` 暂存解决）。与 `--theirs`/`--source`/`--staged`/`--ignore-unmerged` 互斥（clap `conflicts_with_all` → `LBR-CLI-002`/129）。**缺失阶段（modify/delete 冲突：被请求的一侧删除了该文件）**：默认 no-overlay 下删除工作树文件并 exit 0（恢复「删除」即删除，对齐 `git restore`；复用 `fs::remove_file`+`util::clear_empty_dir`，幂等——文件已不存在也成功），记入 `deleted_files`；`--overlay` 下（overlay 从不移除路径）仍报 `RestoreError::MissingStageVersion`（`LBR-CONFLICT-001`/128，即 Git overlay 模式的 `does not have our/their version`）。`restore_conflict_stage` 因此返回 `(restored, deleted)` 二元组。**rebase 下 --ours/--theirs 互换**（读 stage 逐字，rebase 写 stage 2=onto/新基、stage 3=被重放提交，故 --ours=onto、--theirs=被重放——与 merge/cherry-pick 的 ours=HEAD/theirs=incoming 相反；纯文档，无需特判）。`--ours`/`--theirs` 仅作用于未合并路径：非冲突 pathspec 被跳过，全部非冲突则报 `LBR-CONFLICT-001`/128；**有意不**复制 Git 对非冲突路径回退到 stage-0（索引）restore 的行为，以免静默回退 dirty 文件。普通 restore 命中未合并路径默认报 `path '<file>' is unmerged`（`LBR-CONFLICT-001`/128），`--ignore-unmerged` 改为跳过这些路径、恢复其余。
- `--staged` 与 intent-to-add（I1041-02 / #1041）：restore --staged clears the intent-to-add bit when the blob comes from HEAD。`restore_index_tracked` 在目标路径存在且现有 stage-0 条目带 `intent_to_add` 时将其视为已变更（含与 HEAD 共享空 blob 的空文件），并用 `index_ext::update_preserving(..., FlagPreservation::ExceptIntentToAdd)` 写回 HEAD 条目与更新计数；worktree-only 恢复不触碰索引中的 `intent_to_add` 位。回归：`restore_test::restore_issue1041_{staged_ita_cached_diff_clean,staged_ita_empty_blob_cleared,staged_ita_nonempty_cleared,staged_ita_reports_two_paths,staged_absent_from_head,worktree_does_not_touch_index}`。
- 冲突标记换行（I1041-03 / #1041）：conflict markers do not add a blank line when the side already ends in a newline，且空正文也不额外输出空行。`build_conflict_markers` 经 `push_marker_payload` 判断 `!text.is_empty() && !text.ends_with('\n')` 才追加 `eol`（兼容 Windows CRLF 与 LF 结尾 blob），`ours`/`theirs`/`diff3` `base` 块统一应用，缺失一侧仍输出 `(deleted)` 且不多空行。回归：`restore_test::restore_issue1041_markers_{no_extra_blank,missing_final_newline,deleted_side,diff3}`。
- resolve-undo 消费与失效（I1041-05 & I1041-10 / #1041）：

restore --merge rebuilds conflict stages from the per-index resolve-undo journal when its epoch still matches

restore --merge does not revive stages after a later index publication

restore --merge checks every matched path before it writes the index or the worktree

  `restore_conflict_merge` 在 `<index>.index-tx.lock` 内读取 `index_tx::load_valid_journal_locked`，仅在无活跃冲突 stage 且 epoch、index `(len, mtime)`、`HEAD` 与 stage 0 `(mode, hash)` 均匹配时，在任何索引或工作树写入之前先完成全量匹配路径预检（`preflight_conflict_merge_worktree` 拒绝非空目录与符号链接/非目录祖先，以及活跃未合并条目和 resolve-undo 记录的 gitlink `0o160000` / OID / blob 校验；任一失败均保持 `.libra/index` 与所有工作树文件字节不变）；预检通过后移除 stage 0、写回 stage 1/2/3，经 `index_tx::publish_with_resolve_undo_locked` 发布索引并从 `.resolve-undo` 清除已消费路径再物化冲突标记；若无剩余记录则尝试删除空 `.resolve-undo` 文件，删除失败仅向 stderr 输出含 `resolve-undo journal was not removed` 的警告并以 0 退出、不回滚已完成的恢复（debug+`LIBRA_TEST=1` 下支持 `LIBRA_TEST_RESTORE_JOURNAL_UNLINK_FAIL=1` 故障注入点）；已有活跃冲突阶段时不改 journal 字节；提交、再次 `add`、`reset --hard` 或 `merge --abort` 之后不复活旧阶段。回归：`restore_test::restore_issue1041_merge_{after_add_exit_0,removes_stage_zero,writes_markers,consumes_record,after_commit_does_not_revive,second_add_does_not_revive,active_stages_keep_journal,reset_hard_does_not_revive,abort_does_not_revive}`、`restore_test::restore_issue1041_preflight_{directory_index_unchanged,directory_worktree_unchanged,gitlink_index_unchanged,gitlink_worktree_unchanged}` 与 `restore_test::restore_issue1041_journal_unlink_failure_{exits_0,warns}`。
- `--pathspec-from-file <FILE>`：从文件读取 pathspec（每行一个，`-` 读 stdin），与位置 `<pathspec>` 二选一（clap `required_unless_present`，省略位置参数时由该选项满足）；`--pathspec-file-nul` 改用 NUL 分隔（要求同时给出 `--pathspec-from-file`）。`pathspec-from-file decodes C-style quotes in newline mode`：换行模式复用 `crate::utils::text::decode_c_quoted` 解码 C 风格引号（如 `"file\101.t"` → `fileA.t`），去除 `\n` 前的单个 `\r`，丢弃空条目与空引号解码结果，坏引号返回 `RestoreError::PathspecFileRead`（`LBR-IO-001`）在任何恢复写入前整批失败；NUL 模式按字节切分且不解码引号。共享流式读取器（亦由 `checkout` 复用）强制施加 `MAX_PATHSPEC_FILE_BYTES`（16 MiB / 16,777,216 字节）与 `MAX_PATHSPEC_ENTRIES`（100,000 条）上限，超限在修改仓库前返回 `RestoreError::PathspecFileRead`（`LBR-IO-001`）。在 `run_restore` 顶部解析后填充 `args.pathspec`，对内部 `execute_checked*` 调用方无影响（它们传显式 pathspec）。回归（I1041-01）：`restore_test::restore_issue1041_{quoted_octal,unquoted_line,nul_does_not_unquote,bad_quote_restores_nothing}`。
- overlay 模式（`--overlay`/`--no-overlay`，`overrides_with` 切换、`args.overlay` 取最后生效值）：`run_restore` 把 `overlay` 透传给 `restore_worktree_tracked` / `restore_index_tracked`。⚠️ 两个发现集（`get_worktree_deleted_files_in_filters` / `get_index_deleted_files_in_filters_typed`）发现的是「source 中存在但目标缺失」需要**重建/新增**的路径（命名虽叫 "deleted"），两种模式都必须计算，否则 overlay 无法重建本地已删除的 source 文件。overlay 语义**仅**通过门控真正的删除分支实现：worktree 的 `else if !overlay && index.tracked(.., 0) { fs::remove_file }` 与 index 的 `else if !overlay { index.remove }`。故 overlay 仍创建/更新 source 提供的所有路径，只是不移除 source 中缺失的已跟踪路径；overlay=false（默认）保持原有「移除 source 中缺失的已跟踪路径」语义。10+ 个 `RestoreArgs` 构造点新增 `overlay: false` 字段。
- Symlink restore：source/index/conflict-stage target 中 mode `120000` 的条目不会被当作普通 blob 文件写入，而是按 blob 字节创建 symlink；匹配判断使用 `symlink_metadata` 与 `calc_file_blob_hash`，dangling symlink 不会被误判为缺失。恢复普通文件以及 `--merge` 冲突标记文件前会移除现有 symlink，避免跟随 symlink 覆盖外部目标。

- checkout/restore smudge 写回（#1151 / WIN-P2-02）：`worktree_conversion::smudge_bytes` 与 clean 转换对称，按 `.gitattributes`（`text`、`text=auto`、`eol=lf|crlf`、`-text`、`binary`）及 `core.autocrlf=true|input|false`、`core.eol=crlf|lf|native` 决定写回行尾；`text=auto` 与 `autocrlf=true` 对含 NUL 的内容保持原样。`restore`（普通、filtered、冲突标记与 legacy 路径）、`checkout`、`checkout-index`、`clone`、`sparse-checkout` 和 `write_worktree_blob` 统一走共享 smudge，`status`/`restore` 比较使用对应 clean 规则；回归见 `tests/windows_p2_polish_test.rs` 与 `worktree_conversion` 单测。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | 冲突解析 | `--ours`/`-2`、`--theirs`/`-3`（写工作树、索引保持未合并）、`--ignore-unmerged`（跳过未合并）、`--merge` 与 `--conflict=merge|diff3`（从索引 stage 重建冲突标记，Libra 整文件标记格式；diff3 含 base 块）均已公开；普通 restore 命中未合并路径报 `LBR-CONFLICT-001`/128。仅 `zdiff3` 风格与 Git 的行级 3-way 标记未支持。带集成测试（`test_restore_ours_writes_stage2_blob`/`..theirs..`/`test_restore_merge_rewrites_conflict_markers`）。 |
| ✅ 已实现 | Symlink restore | Tree/index/conflict-stage mode `120000` 恢复为真实 symlink，链接目标来自 blob 字节且不跟随目标；不支持 symlink 的平台显式 fail-closed。带 compat 测试 `compat_symlink_basic`。 |
| ✅ 已实现 | Shared pathspec magic | 原始对照：git pathspec magic；当前说明：CLI 与内部 restore 调用统一走 `src/utils/pathspec/`，支持 plain prefix、wildcard、`top`/`glob`/`literal`/`icase`/`exclude` 等高价值 magic，并继承 `core.ignorecase`。带 compat 测试 `compat_pathspec_magic::restore_honors_shared_pathspec_magic`。 |
| ✅ 已实现 | patch 模式（`-p` / `--patch`） | CSR-01 + CSR-23：从 `src/cli.rs` D15 表移除 `restore -p/--patch`；通过 `RestoreCliArgs` 公开 `-p`/`--patch`，复用 `crates/libra-core/src/internal/patch_mode/`（`PatchSessionKind::DiscardWorktree`/`ApplyToWorktree`，`edited_hunk_applies_with_mode` 按会话模式校验 `e` 编辑后的 hunk，`apply_selected_hunks_to_blob` 跟踪多 hunk 行数偏移，`patch_mode` 仍不写工作区，写入由 `restore.rs` 完成）；支持工作区按 hunk 丢弃、`--staged` 按 hunk 更新索引、`a`/`d`/`s`/`e` 控制键、`--source=<rev>`（含 `HEAD^` 与 `side...` merge-base）与目录 pathspec 限定，以及与 `--pathspec-from-file` 互斥（`LBR-CLI-002` / 129）。回归：`cli::tests::declined_interactive_table_omits_restore_patch`、`restore_test::restore_patch_mode`、`restore_test::restore_patch_rejects_pathspec_from_file`、`restore_test::restore_patch_controls`、`restore_test::restore_patch_source`。 |
| 部分实现 | 进度 | `--no-progress` 作为接受式 no-op 已公开（Libra 的 restore 从不渲染进度条）；`--progress` 进度条本身仍未实现。 |
| 兼容差异项 | 目标 revision | 原始对照：不支持；相关参数/替代：不适用；当前说明：--to <revision>。 后续实现时需要补对应回归测试并同步兼容矩阵。 |
| 兼容差异项 | 恢复指定 revision 的变更 | 原始对照：不支持；相关参数/替代：不适用；当前说明：--changes-in <revision>。 后续实现时需要补对应回归测试并同步兼容矩阵。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。


**`clone --separate-git-dir` 指针布局（2026-11-20，CL-28）：** `.libra` 为 `gitdir:` 指针文件时，`src/cli.rs::command_preflight` 在分发前以 `LBR-UNSUPPORTED-001` 默认拒绝本命令，因此不会写错目录；放行名单与逐变体判定见 `docs/development/commands/_compatibility.md` 的「指针布局：命令放行清单」。

reset and restore accept the main branch.

- 2026-12-06（Wave AC `CSR2-15`，关闭 `CSR-25`）：`--pathspec-from-file` 与 `--pathspec-file-nul` 完成 Git 错误对齐（缺 `--pathspec-from-file` 拒止、与位置 pathspec 及 `--patch` 互斥、空文件/stdin 与空/纯 NUL 条目拒止）。
## Wave AF（2026-12-07，`CSR2-06` / `CSR2-07` / `CSR2-08`）

- `src/command/restore.rs` 接入长驻 `filter-process` 协议与并行 checkout worker + `GIT_TRACE2_EVENT` `["git", "checkout--worker"]` 追踪。
