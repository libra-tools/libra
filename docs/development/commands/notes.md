# `libra notes` 开发设计

## 命令实现目标

`libra notes` 的目标是管理提交 notes，包括 add、append、copy、edit、show、list、remove、merge 等操作。当前已实现并公开接入顶层 CLI；`notes merge` 是对扁平 note 行的 2-way 合并（Libra notes 是 SQLite 行、非 commit-backed tree，故无 3-way base），支持 `--strategy=manual|ours|theirs|union|cat_sort_uniq`；`prune`（删除 annotated 对象已不存在的 note）与 `get-ref`（打印生效 notes ref）已实现；`add`/`edit`/`append` 在无 `-m`/`-F` 时的交互式编辑器回退已实现（`edit` 与 `add -f` 预填现有 note）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。基础 add/append/copy/edit/show/list/remove 与 `merge`（2-way 扁平行合并，`--strategy=manual|ours|theirs|union|cat_sort_uniq`，manual 在冲突时中止、无 NOTES_MERGE worktree）已公开；`prune`（按对象存在性删除孤立 note，支持 `-n`/`--dry-run`、`-v`）与 `get-ref`（打印生效 `--ref`，默认 refs/notes/commits）已实现；`add`/`edit`/`append` 在无 `-m`/`-F` 时的交互式编辑器回退已实现（`edit` 预填现有 note，note 保留 `#` 行）。


## 设计方案

- 入口与分发：`src/cli.rs::Commands::Notes` 公开顶层 CLI，`src/command/mod.rs` 与 `src/internal/mod.rs` 均导出 `notes` 模块；CLI 层在 `src/cli.rs` 把解析后的参数交给 `command::notes::execute_safe`，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/notes.rs`。参数/子命令类型包括：`NotesArgs`、`NotesSubcommand`；输出、错误或状态类型包括：`NotesOutput`、`NotesListEntry`、`NotesRemovedEntry`；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置。

### 只读查询与 operation 分类（ADR-BRL-01 / #574 BRL-02）

- `notes_is_read_only_query` 与 `execute_safe` 共用 `default_notes_subcommand`：缺省子命令是 `list`。
- `List`、`Show`、`GetRef`，以及 `Prune { dry_run: true }` 为 `ReadOnly`。`Add` / `Append` / `Edit` / `Copy` / `Remove` / `Merge` 与非 dry-run `Prune` 保持 `RepoMutation`。
- `cli.rs` 只调用该谓词；`command_scope` 仍为 `Repository`。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>Commands::Notes / public CLI"] --> B["源码分层<br/>src/command/notes.rs"]
    B --> C["参数模型<br/>NotesArgs / NotesSubcommand"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>blob 写入对象库 + SQLite notes 表"]
    D --> F["输出与错误<br/>NotesOutput / NotesListEntry / NotesRemovedEntry"]
    E --> G["副作用边界<br/>写 blob 对象 + SQLite notes 行"]
```

- 底层操作对象：`src/internal/notes.rs` 的 `add()` 把消息内容写成 blob 并经对象库 `put` 持久化，同时向 SQLite `notes` 表写入 (`notes_ref`、`object`、`blob`) 映射行；因此实现直接触达 Git 对象库与 SQLite 存储（但不写 refs/索引）。
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：当前实现的 `add()` 写入 blob 对象与 SQLite `notes` 行（show/list/remove 含读取与删除行）；后续扩展持久化能力时，需要补齐回滚语义和测试证据。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-10 `5076e26c`（`feat(notes):implement notes command (#380)`）：基础实现节点：implement notes command (#380)；当前实现的主要轮廓可追溯到该提交。
- 历史结论：`src/command/notes.rs` 与 `src/internal/notes.rs` 已实现，当前 `src/cli.rs::Commands` 已公开 `notes` 入口。

## 当前状态

- 公开状态：已公开；模块状态：`src/command/mod.rs` 导出 `notes`，`src/internal/mod.rs` 导出 `notes`，`src/cli.rs::Commands::Notes` 负责 CLI 接入。
- 用户文档：`docs/commands/notes.md`。
- Synopsis：`libra notes [--ref <ref>] add [-m <message>]... [-F <file>]... [-f] [<object>]`（`-m`/`-F` 可重复并按命令行顺序任意混用）；`libra notes [--ref <ref>] merge [-s|--strategy <manual|ours|theirs|union|cat_sort_uniq>] <other-ref>`。
- 公开参数/子命令包括：`Subcommands`（含 `merge`）、`Flag examples`。`merge` 把 `<other-ref>` 的 note 行合并进当前 `--ref`（默认 refs/notes/commits）：仅在 `<other>` 的对象→复制、相同→跳过、不同→按 `--strategy` 解决（`manual` 默认，冲突即中止且不改任何行；`ours`/`theirs`/`union`/`cat_sort_uniq` 自动解决；未知 strategy→`LBR-CLI-002`/129）。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵 | `COMPATIBILITY.md` 已登记该命令。 | 已纳入用户可见兼容矩阵和矩阵守卫。 |
| ✅ 已实现 | Append | `notes append` 在现有 note 后追加（空行分隔；无 note 时新建，复用 `notes::show` 读取 + `notes::add(force)` 写入）。带集成测试（`notes_append_concatenates_to_existing_note`、`notes_append_creates_note_when_absent`）。 |
| ✅ 已实现 | Copy | `notes copy [-f] <from> <to>` 复用 `notes::show(from)`（源无 note 报错）+ `notes::add(to, text, force)`（目标已有 note 且无 `-f` 报错）。带集成测试（`notes_copy_duplicates_note_to_another_object`、`notes_copy_fails_when_source_has_no_note`）。 |
| ✅ 已实现 | Edit | `notes edit` 无条件设置（替换）note，不存在则新建（区别于 `add` 已存在即失败）；复用 `notes::add(force=true)`。无 `-m`/`-F` 时打开编辑器并以现有 note 预填（见下方 Editor support 行）。带集成测试（`notes_edit_sets_and_replaces_note`、`edit_without_message_prefills_existing_note_in_editor`）。 |
| ✅ 已实现 | Merge | `notes merge <other-ref>`：2-way 扁平行合并（无 3-way base，Libra notes 是 SQLite 行）。`--strategy=manual`（默认，冲突中止、all-or-nothing、无 NOTES_MERGE worktree）/`ours`/`theirs`/`union`/`cat_sort_uniq`。带集成测试（`test_notes_merge_strategies_copy_and_manual_conflict`：manual-abort/theirs/copy/union/未知 strategy）。 |
| ✅ 已实现 | `notes prune` + `notes get-ref` | `internal::notes::prune(notes_ref, dry_run)`：`list(notes_ref, None)` 取该 ref 全部扁平行，对每行的 `annotated_object` 判存在性：`objects_storage().get(&hash)` 为 `Ok` 则保留，`Err(GitError::ObjectNotFound)` 或 id 无法解析则判 stale，其它读取错误（瞬时/损坏/分级存储）带 context 中止整个 prune（绝不据此删除）；收集 stale（sort+dedup）；对象存在性检查只把 `GitError::ObjectNotFound`（或无法解析的 id）判为 stale；其它读取错误（瞬时/损坏/分级存储）则带 context 中止，绝不删除。非 dry-run 时在单事务内按 `(notes_ref, object, blob)` 做 compare-and-swap `DELETE`（**不**走 `resolve_object`——目标对象已不存在故必失败；blob 来自 `list` 行），仅当某行 `rows_affected>0`（即并发未改写该 note）才计入 pruned 并返回。CLI `Prune { dry_run(-n/--dry-run), verbose(-v) }`：缺省静默，`-v`/`-n` 打印每个 pruned 对象**全** id（与 git 一致）。`GetRef` 打印 `notes_ref`。带集成测试（`prune_removes_notes_for_missing_objects_only`：删除 c2 loose object 后 prune 移除其 note、保留 HEAD note；dry-run 仅报告；`get_ref_prints_active_notes_ref`）。早先"非收敛"顾虑（存储层严格性）由直接的对象存在性检查 + dry-run 化解。 |
| ✅ 已实现 | Editor support | 原始对照：Interactive editor (default)；当前说明：`add`/`edit`/`append` 在无 `-m`/`-F` 时打开编辑器（`compose_note_via_editor`：`editor::resolve_editor`→`GIT_EDITOR`/`core.editor`/`VISUAL`/`EDITOR`，仅终端回退 `vi`，否则 `LBR-REPO-003`「no editor configured」exit 128；落 `NOTES_EDITMSG`）。`edit`（与 `add -f` 在 note 已存在时）经 `notes::show` 预填现有 note；普通 `add` 在 note 已存在时于打开编辑器前即以 `AlreadyExists` 中止，新建 note 的 `add` 与 `append` 为空缓冲。保存后 `clean_note_message`（`git stripspace` 仅空白清理，**保留** `#` 行——note 可含 `#`），空结果 `LBR-CLI-002` 中止。`-m`/`-F` 仍是 headless/agent 推荐路径（不触发编辑器）。带集成测试 `add_without_message_composes_via_editor`、`edit_without_message_prefills_existing_note_in_editor`、`add_with_empty_editor_buffer_aborts`、`error_add_without_message_falls_back_to_editor_then_no_editor`。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。
- `libra notes` 已公开接入顶层 CLI；新增子命令/参数的最小闭环是：CLI 变体、`src/command/mod.rs` 导出、dispatch、用户文档、兼容矩阵和测试一起更新。

- 2026-11-13（#478 LG-21，ADR-LG-12 第 2 条）：`notes add`/`append` 新增 `-C/--reuse-message`（读取对象 blob 字节作为 note）与 `-c/--reedit-message`（blob 预填编辑器，经 `compose_note_via_editor`）；`ordered_content_parts` 识别 `-C`/`-c` 并按 argv 顺序与 `-m`/`-F` 拼接；`notes list`（含 `notes list <object>`）改为完整对象 id。测试：`test_notes_blob_reuse_and_list_output`（C1–C4）、`notes_test` 79/79。

- 2026-11-23（PM-08 / #988）：`NotesArgs.ref_` 改为 `Option<String>`；新增 `resolve_notes_ref`——`--ref` 优先（沿用 `normalize_notes_ref` 短名展开），否则 `read_cascaded_config_value_strict("core.notesRef")`（本地 → 全局 → 系统，大小写不敏感，配置值原样使用），未配置回落 `DEFAULT_NOTES_REF`；除 `get-ref` 外以 `notes::validate_notes_ref` 在任何读写前拒绝非 `refs/notes/` 值（`LBR-CLI-002`）。回归：`notes_default_ref_follows_config_scopes`（AC1–AC8）；`notes_test` 80/80。

- 2026-11-23（PM-09 / #989）：`notes merge` manual 冲突改为物化状态——`NotesMergeLock`（排他 `create_new`，`Drop` 删除）先取锁，`ensure_no_merge_in_progress` 检查 `NOTES_MERGE_STATE`/`NOTES_MERGE_WORKTREE`/`NOTES_MERGE_COMMITTING`，再以 `write_manual_conflict_state` 排他 `create_dir` 工作区、写 `<oid>` 冲突文件（两侧缺换行时补 `\n`）、最后 `write_atomic` 写版本化 JSON `NOTES_MERGE_STATE`（目标/来源 ref、to_copy、conflicts 前值/来源 blob）；`notes` 表零改动，稳定码仍 `LBR-CONFLICT-002`。新增错误：`MergeInProgress`→`LBR-REPO-003`、`MergeLocked`→`LBR-CONFLICT-002`、`MergeStateIo`→`LBR-IO-001`。回归：`notes_merge_manual_conflict_materializes_state`（AC1–AC8）；两个既有 merge 用例在 manual 冲突后清理残留状态；`notes_test` 81/81。

- 2026-11-23（PM-29 / #989）：`notes merge --commit` 接入——`commit_merge()` 取锁、读 `NOTES_MERGE_STATE`（缺失 `MergeInProgress`→`LBR-REPO-003`、不可解析 `MergeStateCorrupt`→`LBR-REPO-002`），按工作区文件算出目标 blob（缺失则保留前值），排他创建 `NOTES_MERGE_COMMITTING`，在单写事务中**先核对全部行**（冲突行 current ∈ {前值, 目标值}；待复制行 current 为空或已等于来源）再写入（已是目标值的行与已存在的复制行跳过），失败回滚并保留状态、删除标记；成功后依次删除 STATE、WORKTREE、标记。`NotesSubcommand::Merge` 的 `other_ref` 改为 `Option<String>` 并新增 `--commit`（无合并时给出用法错误）。回归：`notes_merge_commit_applies_resolutions`（AC1–AC8，含用 `RAISE(ABORT)` 探针证明核对先于写入）；`notes_test` 82/82。

- 2026-11-23（PM-38 / #989）：`commit_merge` 在 `NOTES_MERGE_COMMITTING` 已存在时改为**只确认不重放**——冲突条目当前值须等于算出的目标值（文件缺失时目标=前值），待复制条目须已等于来源值；全部通过则按 STATE→WORKTREE→标记 顺序清理并返回 `applied=0`，任一不符以 `MergeRaced`（`LBR-CONFLICT-002`）失败并保留状态。`STATE` 读取/解析仍在标记检查之前。回归：`notes_merge_commit_retry_after_crash`（AC1–AC8，含「提交后崩溃」恢复、改回原值/删除复制条目的 fail-closed、F38b 的只清理成功与写入探针）；`notes_test` 83/83。

- 2026-11-23（PM-23 / #989）：新增 `notes merge --abort`/`--quit`（互斥、与 `--commit` 互斥），`notes::abort_merge` 取锁后逐路径删除 `NOTES_MERGE_STATE`/`NOTES_MERGE_WORKTREE`/`NOTES_MERGE_COMMITTING`，不改 `notes` 表；无任何残留 → `MergeInProgress`（`LBR-REPO-003`），锁已存在 → `MergeLocked`（`LBR-CONFLICT-002`）。回归：`notes_merge_abort_and_quit_discard_state`（AC1–AC8）；`notes_test` 84/84。

- 2026-11-23（PM-39 / #989）：新增 `validate_merge_modes`，在 `Merge` 分派与取锁之前拒绝：多个控制形式、控制形式配 `-s/--strategy`（`cannot mix --commit, --abort, --quit or -s/--strategy`）、控制形式带位置 ref（`too many arguments...`），均 `LBR-CLI-002`；移除 clap 层 `conflicts_with`（其错误不含稳定码）。回归：`notes_merge_mode_validation`（AC1–AC8，含既有锁存在时仍报 CLI-002）；`notes_test` 85/85。

- 2026-11-23（PM-34 / #988）：`resolve_notes_ref` 增加 `GIT_NOTES_REF` 层（`--ref` > `GIT_NOTES_REF` > `core.notesRef` > 默认），取值 trim 后非空即原样使用；`get-ref` 原样回显，其余子命令仍以 `validate_notes_ref` 在任何读写前拒绝非 `refs/notes/` 值（`LBR-CLI-002`）。回归：`notes_default_ref_follows_env`（AC1–AC6）；`notes_test` 86/86。

- 2026-12-06（Wave AC `CSN-14` / #988，关闭 `DEFER-PM-08`）：`refs/notes/*` 纳入 `for-each-ref` 枚举并与 `update-ref refs/notes/*` 双向同步；`--ref` 统一经 `expand_notes_ref` 展开短名；只读 `show`/`list` 支持 tree-ish/reflog 目标；`-C`/`-F`/`copy`/`show` 全链路二进制安全。
