# `libra reset` 开发设计

## 命令实现目标

`libra reset` 的目标是移动 HEAD、索引和工作区到指定状态，覆盖 hard/mixed/soft/merge/keep 与 pathspec reset（含 `--pathspec-from-file` / `--pathspec-file-nul` / `--refresh` / `--no-refresh`），并提供结构化输出。`--merge`/`--keep` 以完整预检与精确 snapshot rollback 保护本地变更。`reset -p` 的 Unstage 与 Apply 两种模式复用 `src/internal/patch_mode/`：对 HEAD/`@` 反向撤销暂存，对其它 tree-ish 把反向 diff 应用到索引；HEAD 与工作树不写。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`--soft` / `--mixed` / `--hard` / `--merge` / `--keep` 和路径 reset 已支持；`--pathspec-from-file`（行模式解码 C 风格引号，NUL 模式不解码）/ `--pathspec-file-nul`（须配合 `--pathspec-from-file`）、`--end-of-options` 与 `--refresh` / `--no-refresh`（最后者生效）也已支持。`--merge` 保护 unstaged 变化并将未合并路径重置为目标（对齐 Git）；`--keep` 对 target-vs-HEAD 变化路径上的任何 local change fail-closed。对于未改动条目，reset --hard 会把 ctime、mtime、dev、ino 与 size 刷新为 Git index 编码（I660-04），reset --merge 会把 ctime、mtime、dev、ino 与 size 刷新为 Git index 编码（I660-24），reset --mixed 会把 ctime、mtime、dev、ino 与 size 刷新为 Git index 编码（I660-25），且 reset --merge 与 reset --mixed 会使未变路径的 diff-files 为空；真实内容变更仍可见；stat 失败会回滚（I660-21）。在 pathspec 形式下，选中 pathspec 在内容、类型与模式一致时刷新；未选中 OID 保持不变（I660-05）；pathspec 的 stat 或 content 刷新失败返回 LBR-IO-001、退出码非零，并且索引字节保持不变（I660-22）；pathspec 的 racy 刷新失败返回 LBR-IO-001、退出码非零、索引字节保持不变，并且未选中 mode 保持不变（I660-23）；reset pathspec 会刷新未变的未选中条目、保留 assume_valid，并且不跟随被符号链接替换的父目录（I660-10）；--no-refresh 只门控 mixed；hard --no-refresh 与 merge --no-refresh 仍会刷新 stat（I660-06）。pathspec 选项冲突统一使用 Git `fatal:` 原文、`LBR-CLI-002` 与退出码 128（RS-10）；未匹配 pathspec 仍报 `LBR-CLI-003`/129（有意差异，ADR-RS-12）。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/reset.rs`。参数/子命令类型包括：`ResetArgs`；输出、错误或状态类型包括：`ResetOutput`；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/reset.rs"]
    B --> C["参数模型<br/>ResetArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>IndexEntry / Index / .libra/index / Blob"]
    D --> F["输出与错误<br/>ResetOutput"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`IndexEntry`（索引条目，承载路径、mode、object id 和 stat 元数据）；`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`Tree`（由索引或对象遍历生成的目录树对象）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`ReflogContext` / `with_reflog`（SQLite reflog 写入和动作记录）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-06 `0e7b5a8f`（`feat(reset): support --pathspec-from-file, --pathspec-file-nul, --no-refresh`）：引入 `--pathspec-from-file`（`-` 读 stdin）/ `--pathspec-file-nul` / `--no-refresh` 三个标志。注：该提交的代码内容曾被一次纠缠的 reconcile 从工作树中丢弃（提交信息保留、实现消失），已于 2026-06-18 按原 diff 重新落地到当前 `ResetArgs`，故这些标志现已公开并有回归测试覆盖。
- 2026-05-24 `2827b6e3`（`fix(reset): skip traversing ignored directories in reset --hard and bump version to 0.17.946`）：实现修正：skip traversing ignored directories in reset --hard and bump version to 0.17.946；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-05-21 `1fa9973e`（`test(reset): pin ResetError stable_code 19-variant mapping (v0.17.706)`）：测试契约：pin ResetError stable_code 19-variant mapping (v0.17.706)；相关行为已有回归守卫，后续变更需要继续满足。
- 2026-07-09（plan-20260708 P0-11）：源码核对确认 `reset --hard` 旧工作树恢复只写普通文件，tree 中 mode `120000` 的 symlink 会变成普通文件；pathspec reset 也曾用默认 blob mode 写回 index，可能丢失 `120000`。当前 hard reset 按 `TreeItemMode` 写工作树：symlink 用 blob 字节创建真实 symlink，普通文件写入前移除同名 symlink；pathspec reset 写 index 时保留 tree item mode；不支持平台明确报错。回归守卫：`compat_symlink_basic`。
- 2026-07-13（plan-20260708 P1-07c）：公开 `--merge`/`--keep`。两者先加载 HEAD/target/current index，逐路径比较 tree/index/worktree 并在覆盖风险时以 `LBR-CONFLICT-002` 拒绝；写入前保存原 index 原始字节、目录/缺失状态与 clean tracked entry 的对象/mode 引用（避免把大文件无界缓冲到内存），任何 worktree/ref 失败均精确 rollback。路径验证拒绝 `..`/absolute/`.libra` 元数据目标；ancestor 检查全程 `symlink_metadata` no-follow，ignored symlink 也不能把 write/rollback 导向仓库外。`--merge` carry stage 1/2/3 unmerged entries。E2E 固定 preservation、tracked/untracked refusal、file/directory 双向 transition 与外部 sentinel no-follow；unit rollback 回归固定两类 transition 的精确恢复。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`CSR2-01`/`CFP-17`/`CSN-04`/`GIC-14`/`GIC-17`）：接入稀疏物化、`i18n.logOutputEncoding`、裸仓 `--soft` 豁免及显式 `--work-tree`/`GIT_WORK_TREE` 覆盖 `core.bare=true`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 路径匹配（`RS-11` / ADR-RS-13，取代旧 FIX-AD-01 精确分支）：所有 pathspec（含普通名称、`.`、`./`、目录前缀、子目录内相对路径、通配符与 `:(magic)`）统一经 `PathspecSet::from_workdir`（按当前目录与 workdir 解析，`..` 逃逸映射为 `ResetError::PathspecOutsideWorkdir` / `LBR-CLI-002`）作用于目标与当前索引全部 stage（0–3）候选集；选中路径先删 stage 0–3 再写入目标 stage-0（目标缺失则删除），写入时清理冲突的 stage-0 祖先或后代条目并保留未选中路径的 stage 1–3 冲突阶段。回归：`rs11_*`（18 门）。LF-08 后 `reset` 最终仍走共享 pathspec 引擎的 `matches_path`，子目录 `:(icase)` 保持 cwd 字面前缀、只折叠 pathspec 本体（回归：`reset_test::lf08_icase_reset_regression`）。
- pathspec 形式接受 tree-ish 目标（`RS-05` / #536 / ADR-RS-06）：`resolve_pathspec_target` 先按 commit-ish 解析，失败且原因为无效引用时回退 `util::resolve_tree_ish_typed` 并经 `index_for_tree` 构造目标索引（整树形式仍只接受 commit-ish）；`normalize_reset_request` 在未写 `--` 且目标后还有 pathspec 时以 `allow_tree_ish = true` 判断「像修订」，与工作树文件重名时报 `AmbiguousRevisionPath`（`LBR-CLI-002`/129）；`ResetOutput` 新增 `target_kind`（`"commit"` 或 `"tree"`，tree 目标 `subject=""`、`previous_commit=null`）。回归：`rs05_*`（21 门 + `rs05_gate_set`）。
- `--end-of-options` 预处理与错误输出解析（`RS-07` / #536 / ADR-RS-08）：`src/cli.rs::rewrite_reset_pathspec_separator_args` 识别 `reset` 子命令后、首个用户 `--` 之前的首个 `--end-of-options`（跳过独立值选项参数）并将其后的字面区参数移至 clap `--` 之后（字面区任一 token 均计为 `--` 前的目标，故 `reset --end-of-options --foo -- file1` 将 `--foo` 视为目标、`file1` 视为 pathspec；位于 `--` 之后的 `--end-of-options` 保留为普通路径）；`crates/libra-core/src/utils/output.rs::OutputConfig::resolve_from_argv` 遇到 `--end-of-options` 即停止扫描，避免错误路径将字面 `--json`/`--machine` 误判为输出模式。回归：`rs07_*`（41 集成门 + 2 单元门）。
- `merge`/`mixed` stat 刷新、真实差异可见与失败回滚（`I660-21` / `I660-24` / `I660-25` / #660 / ADR-RS-01..02）：`src/command/reset.rs::refresh_reset_index_stat` 委托 `crate::command::refresh::try_refresh_unchanged_tracked(..., preserve_assume_valid = true)` 在 `--merge`、`--mixed`、`--hard`、`--keep` 与 pathspec 最终保存索引前执行 stat 刷新（保留 `assume_valid` 位），对非 `NotFound` stat/open 错误、非 Unix 符号链接分量及测试注入 `LIBRA_TEST_RESET_FAIL_STAT_REFRESH` 返回 `ResetError::WorktreeRead`（`LBR-IO-001`，退出码 128），并在失败时由既有快照/恢复清单完整回滚 `--mixed` 的执行前索引字节、`HEAD` 与 `--hard` 的脏工作树字节；`reset --merge` 与 `reset --mixed` 未变条目的 `ctime`/`mtime`/`dev`/`ino`/`size` 分别由 `reset_stat_merge_{ctime,mtime,dev,ino,size}_exact` 与 `reset_stat_mixed_{ctime,mtime,dev,ino,size}_exact` 精确锁定为 Git index 编码。回归：`reset_stat_merge_mv_diff_files_empty`、`reset_stat_mixed_head_diff_files_empty`、`reset_stat_mixed_preserves_dirty_and_racy_clean`、`reset_stat_error_worktree_read_maps_error`、`reset_stat_error_worktree_read_nonzero_exit`、`reset_stat_error_mixed_cli_restores_index`、`reset_stat_error_hard_cli_restores_dirty_worktree`、`reset_stat_merge_{ctime,mtime,dev,ino,size}_exact`、`reset_stat_mixed_{ctime,mtime,dev,ino,size}_exact`。
- pathspec stat 刷新、故障回滚、`HEAD` 不变量与 `--no-refresh` 模式级门控（`I660-05` / `I660-22` / `I660-23` / `I660-19` / `I660-10` / `I660-06` / #660 / ADR-RS-01..03）：`reset_pathspecs` 在 `args.refresh()` 为真时于 `index_tx::publish` 之前调用 `refresh_reset_index_stat` 刷新全索引未变条目（保留未选中 OID/mode/`assume_valid`，Unix `DirFd` + `O_NOFOLLOW` 跳过被符号链接替换的父目录，非 Unix 遇符号链接分量 fail-closed，刷新失败返回 `LBR-IO-001`、非零退出并保持原 `.libra/index` 与 `HEAD` 不变）；`reset_index_to_commit_and_refresh_typed` 通过 `preserve_unreplaced_entries_from` 对未被目标树替换的 stage-0 条目保留既有 stat 与标志，并仅以 `args.refresh()` 门控 `--mixed`（含 pathspec）刷新，`--hard --no-refresh` 与 `--merge --no-refresh` 仍刷新 stat。回归：`reset_stat_pathspec_*`、`reset_stat_mixed_pathspec_*`、`reset_stat_error_pathspec_*`、`reset_stat_error_mixed_*_keeps_head`、`reset_stat_mixed_symlinked_parent_*`、`reset_no_refresh_*`。
- 流式 `0o700` 工作树快照、`mixed`/`hard` 回滚单测与 `hard`/`merge` 刷新失败 `HEAD` 不变量（`I660-16` / `I660-08` / `I660-18` / #660 / ADR-RS-02）：`HardWorktreeSnapshot` 使用 `0o700` 临时目录、`0o600` + `O_NOFOLLOW` 备份文件、`beneath::open_file_beneath` 无跟随打开与 O(1) 64 KiB 缓冲流式捕获（生产无人工字节截断上限），仅当工作树字节与对象库 blob 严格一致且无 LFS/`filter` 属性时复用 `StreamingWorktreeEntryKind::ObjectBlob` OID（仍保留原 Unix 权限）；`LIBRA_TEST_RESET_SNAPSHOT_MAX_BYTES` 仅用于测试配额注入并在任何破坏性修改前中止，`Drop` 自动清理临时目录；`reset --hard`/`--merge` 在 ref 更新前执行 `refresh_reset_index_stat`，对 `stat`/`content`/`racy` 三类刷新故障保持执行前 `HEAD` 不变。回归：`command::reset::tests::{snapshot_streams_large_file_without_cap,snapshot_streams_aggregate_without_cap,snapshot_buffer_stays_bounded,snapshot_reuses_oid_only_when_bytes_match,snapshot_ignores_artificial_byte_cap,snapshot_io_failure_aborts_before_mutation,snapshot_drop_guard_cleans_temp_dir,mixed_snapshot_restores_pre_mutation_index_bytes,hard_snapshot_restores_pre_mutation_index_bytes,hard_snapshot_restores_dirty_file_bytes,hard_snapshot_restores_unix_permissions,hard_snapshot_restores_symlink_target}` 与 `reset_test::reset_stat_error_{hard,merge}_{stat,content,racy}_keeps_head`。
- `--pathspec-from-file` 行模式引号解码与 pathspec 用法冲突对齐（`RS-09` / `RS-10` / #536 / ADR-RS-10..12）：`read_pathspec_from_file` 在非 NUL 模式下对每项调用共享 `utils::text::decode_c_quoted`（NUL 模式不解码；格式错误报 `BadlyQuotedPathspec` / `LBR-IO-001` / 128；解码为空串 `""` 报 `EmptyPathspec` / `LBR-CLI-003` / 129 防止落入整树分支）；六类 pathspec 选项冲突（`--pathspec-from-file` 与 `--patch`、与命令行 pathspec、`--pathspec-file-nul` 缺少 `--pathspec-from-file`、`--soft`/`--hard`/`--merge`/`--keep` 带路径）均按 Git 检查顺序输出 `fatal:` 原文、`LBR-CLI-002` 与 `with_exit_code(128)`；未匹配 pathspec 保留 `LBR-CLI-003`/129（ADR-RS-12）。回归：`rs09_*`（47 门）、`rs10_*`（142 门）。
- 成功路径 stdout 按模式分流（`I659-01` / #659 / ADR-I659-01）：`render_reset_output` 在 `pathspecs` 为空时对 `mixed`/`soft` 保持静默（与 Git 一致；有差异的 mixed 路径清单见 `DEFER-I659-07`），仅 `hard`（及保持现状的 `merge`/`keep`）打印 `HEAD is now at <short> [<subject>]`；`--quiet`/`--json` 与 pathspec 输出不变。回归：`mixed_head_without_changes_*`、`soft_head_*`、`hard_head_*`、`{mixed,soft,hard}_success_stderr_empty`、`quiet_mixed_head_stdout_empty`、`json_mixed_head_unchanged`、`merge_output_unchanged`、`keep_output_unchanged`、`json_pathspecs_semantics_unchanged`。
- 未出生 HEAD 隐式 reset（`I670-01` / #670 / ADR-I670-01..03）：`run_reset` 在 `resolve_commit` 之前检查「隐式目标（`args.target.is_none()`）+ unborn HEAD」：`--mixed`（默认）与 `--hard` 经 `clear_index_for_unborn_head` 校验 `.libra/index` 非符号链接（符号链接 fail-closed `ResetError::SymlinkIndexUnsupported` / `LBR-CLI-003`；preflight 亦先校验以避免 Operation v2 快照读取目标）后原子写空索引并 fsync（含 debug 注入 `LIBRA_TEST_RESET_UNBORN_POST_REPLACE_FAIL=1`），保留工作树文件与 unborn HEAD，人读静默、`--json`/`--machine` 填 `commit=""`/`short_commit=""`/`subject=""`/`previous_commit=null`/`files_unstaged=<n>`/`files_restored=0`；`--soft` 与显式目标（含显式 `HEAD`）继续返回 `HeadUnborn`（`LBR-REPO-003`/128）。
- `reset --recover` 入口与命令守卫（`WC-11b` / `ADR-WC-02`）：`reset --recover --list`（只读，列 UUID/状态/清单路径与剩余备份路径）、`reset --recover <uuid>`、`reset --recover <uuid> --confirm <path>`（未知 UUID 与跨清单路径报 `LBR-CLI-003`，空路径/目录前缀/通配符报 `LBR-CLI-002`）；`src/cli.rs` 实现无 `_ =>` 通配符的编译期穷举守卫 `command_blocked_by_reset_recovery` / `enforce_reset_recovery_guard` 阻断 `status` 与全部写命令（移除 `ReadTree` 边界排除、纳入 `WorktreeSubcommand::Move` 排除、`operation_error_to_cli` 映射 `LeaseBusy`/`ResetRecoveryPending`/`WorktreeDetached` 至 `LBR-CONFLICT-002`）；`worktree.rs`/`worktree-fuse.rs`/`worktree/operations.rs` 统一先取 `acquire_worktree_ref_lease()`（经 `with_repository_ref_lease` 防重入自死锁）再取 `worktrees.lock` 与目标 `ScopeLease::acquire_for_worktree_lifecycle`（含 FUSE `<upper>/.libra` 与活跃 `<target>/.libra` 防护）；`cloud/restore.rs` 获取仓库级 + 全仓工作树 `ScopeLease`。
- 用户文档：`docs/commands/reset.md`。
- Synopsis：`libra reset [--soft | --mixed | --hard | --merge | --keep] [<target>]`；其余 pathspec forms 不变。
- 公开参数在既有 surface 上新增 `--merge` 与 `--keep`，均属于 Clap `mode` 互斥组且拒绝 pathspec。
- `--hard` 工作树恢复保留 tree item mode：普通文件、可执行文件和 symlink 分别按 mode 写入；mode `120000` 的 symlink 不跟随目标、不解析目标路径，只把 blob 字节作为链接目标。Pathspec reset 只改 index，但同样保留目标 tree 的 mode，因此 symlink reset 回 index 后仍是 `120000`。
- 目标分支守卫（`RS-01` / #536 / #838 / #1013）：`run_reset` 改为调用 `branch::is_ai_managed_revision`（剥离 `~`/`^`/`@` 后缀后仅检查 AI 托管分支 `intent`、`traces`、`agent-traces`）；`main` 与其它普通分支（含修订后缀与 pathspec 形式）照常作为 reset 目标，AI 托管分支仍以 `LBR-CLI-003` 拒绝。回归：`rs01_hard_main_on_branch`、`rs01_hard_main_detached`、`rs01_soft_main_suffix`、`rs01_hard_main_reflog`、`rs01_pathspec_from_main`、`rs01_keep_main_parent`、`internal::branch::tests::is_ai_managed_revision_strips_suffixes`。
- 裸仓库模式拒绝（`RS-02` / #536 / ADR-RS-03）：`run_reset` 在两处插入 `reject_bare_repository_for_mode`——pathspec 分支位于模式冲突检查与 `resolve_commit` 之后、`reset_pathspecs` 之前；整树分支位于 `resolve_commit` 之后、停止状态快照与 `perform_reset` 之前（判定顺序与 Git 一致：目标解析与模式冲突先于裸仓库检查）。`--soft` 直接放行；其余模式经 `is_bare_repository` 读 `core.bare`（fail-closed：非法值 `InvalidCoreBare` → `LBR-CLI-002`/129，读失败 `CoreBareRead` → `LBR-IO-001`/128，含 debug 注入 `LIBRA_TEST_RESET_FAIL_CORE_BARE_READ=1`），裸仓库下 `--hard`/`--merge`/`--keep` 返回 `WorkTreeRequired`、`--mixed`/默认/pathspec 返回 `MixedInBare`（均 `LBR-REPO-003`/128）。回归：`rs02_*`（121 门 + `rs02_gate_set`）。
- 合并中/未合并索引拒绝 `--soft`/`--keep`（`RS-03` / #536 / ADR-RS-04 / #477 DEFER-05）：在整树 `run_reset` 的裸仓库检查之后、停止状态快照之前，对 `ResetMode::Soft | ResetMode::Keep` 调用 `reject_middle_of_merge_for_mode`——探测 `command::merge::merge_in_progress()`（debug 注入 `LIBRA_TEST_RESET_FAIL_MERGE_STATE_PROBE=1` → `ResetError::WorktreeRead` / `LBR-IO-001` / 128）并加载 `Index::load(path::index())`（失败 → `ResetError::IndexLoad` / `LBR-REPO-002` / 128）；合并进行中或 `unmerged_paths(&index)` 非空时返回 `ResetError::MiddleOfMerge(mode.as_str())`（`Cannot do a <soft|keep> reset in the middle of a merge.`，`LBR-REPO-003` / 128，无提示），零写入。回归：`rs03_*`（190 门 + `rs03_gate_set`）。
- `reset --hard` 未合并工作区文件清理（`WC-11` / #1012）：`tracked_paths_from_index` 由仅读 stage 0 改为遍历 stage `0..=3`（保留 `entry.mode & 0o170000 != 0o160000` gitlink 排除逻辑 `ADR-MG-01`），使 modify/delete 等冲突产生的 unmerged 路径在目标树缺失时从工作区删除而非残留为 untracked。回归：`reset_hard_removes_unmerged_worktree_file`、`merge_gitlink_hard_reset_keeps_a_file_left_where_the_index_records_a_pointer`。
- `reset --hard` 并发保护与崩溃恢复（`WC-11a` / `ADR-WC-02`）：新增 `crates/libra-core/src/internal/worktree_io/recovery.rs` 实现平台原子 no-replace（`renameat2(RENAME_NOREPLACE)` / `renamex_np(RENAME_EXCL)`，不支持平台 fail-closed `LBR-UNSUPPORTED-001`）、逐阶段 fsync 持久化清单（`<gitdir>/info/reset-recovery/<uuid>.json`）、物理身份校验（`dev`/`ino`/`nlink`/`mode`/类型/SHA-256）、隔离备份持久保留（直至显式按 UUID + 路径确认）及幂等恢复函数 `reset::recover_reset_hard_operation` / `confirm_reset_hard_backup`；在 `ScopeLease` 提升 `pub acquire`/`acquire_repository` 并新增 `acquire_for_reset_recovery`/`acquire_for_worktree_lifecycle`（含 `CURRENT_WORKTREE_SCOPE_LEASE_GITDIR` 身份感知交接与锁内 `DETACHED_MARKER` + 未完成恢复复核），同时将 `middleware.rs` 的 `worktree_lifecycle` 改为 trylock-and-backoff 消除 AB-BA 环；在 Redb（`RedbGitStateStore::commit_reset_hard_ref_cas_and_journal`）与 SQLite（`OperationStoreV2::append_journal_with_txn` + 单一 `DatabaseTransaction`）实现 ref CAS + reflog + `operation_journal` 权威提交回执单事务原子提交，并在恢复收口时将仍为 `Running` 的 `outer_op_id` 收敛为终态。回归：`reset_hard_io_failure_rolls_back_index_ref_and_worktree`、`reset_hard_concurrent_edit_and_kill_recovery`、`reset_hard_installed_edit_and_commit_marker_recovery`。


## P1-07c 保留模式

| 模式 | 预检 | 成功行为 |
|---|---|---|
| `--merge` | `target != index && worktree != index` 时拒绝（未合并路径不校验工作树一致性） | index→target（不搬入冲突阶段）；未合并路径按目标覆盖或删除（`symlink_metadata` 不跟随符号链接）；非冲突路径保留安全 unstaged 变更 |
| `--keep` | target-vs-HEAD 路径存在 staged/unstaged local change 时拒绝 | index→target；更新 target-vs-HEAD 路径；保留不受影响路径 local change |

`perform_guarded_reset` 对 index/worktree 做精确 snapshot；side effect 或 `with_reflog` ref transaction 失败时恢复 snapshot。路径级拒绝在任何 index/worktree/ref mutation 前完成。

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- external conclusion of a stopped sequence item by reset（#477 HF-01，ADR-HF-03 第 1、4、5 条）：无 pathspec 的整树 `reset` 成功且结果索引不再有未合并冲突阶段时调用 `command::cherry_pick::conclude_stopped_cherry_pick`（内部走通用的 `sequencer::conclude_stopped_sequence`）与 `command::revert::conclude_stopped_revert`：待办为空（单提交或停在最后一项）时清除状态，否则保留剩余待办并标记被停项已被外部结束——两边都用 `#[serde(default)]` 的附加字段 `stop_concluded` 表达（cherry-pick 写在 `sequence_state.payload` 的选项 JSON 里，revert 写在 `revert-state.json` 里），`current_oid` 与行结构保持有效，旧版本仍能读该行（ER-HF-02 降级可读性）；任何位置写入都会清除该标记。标记与空待办同时出现属损坏行，`--continue`/`--skip` 以 `CherryPickError::CorruptState`（`LBR-REPO-002`）fail-closed 且不改状态，`--abort`/`--quit` 仍可清理。rebase、am、bisect 状态不动；带 pathspec 的 reset 不触发。收尾失败不回滚 reset，只追加 warning（exit 0）指明残留状态与收尾命令。HF-01 窗口内 `--continue` 对被标记的状态拒绝（cherry-pick `CherryPickError::StopConcluded`、revert `RevertError::StopConcluded`，均为 `LBR-REPO-003`），由 HF-02 改为直接处理剩余待办。收尾按 ADR-HF-03 第 5 条有序执行：cherry-pick 一步失败即停止，不再触碰 revert 状态（`LIBRA_TEST_RESET_FAIL_CONCLUDE_CHERRY_PICK` 注入该失败）。收尾对状态行/侧车做围栏写入（Codex R5）：cherry-pick 侧以读到的快照全列作为 `DELETE`/`UPDATE` 的 `WHERE` 条件，revert 侧比对侧车原始字节，任一不匹配即判 `ExternalConclusion::Superseded`，放弃收尾并原样保留新属主的状态——并发 `--quit` 后新开的 pick/revert 不会被过期快照删除或覆盖；`LIBRA_TEST_SEQUENCER_RECLAIM_BEFORE_CONCLUDE` 与 `LIBRA_TEST_REVERT_RECLAIM_BEFORE_CONCLUDE` 两个 `LIBRA_TEST` 门控缝在读写之间重写状态，使该竞态可确定性回归。收尾只结束 reset 真正观察到的那个停止项（Codex R6）：状态在 `perform_reset` **之前**快照（`snapshot_stopped_cherry_pick` 与 `snapshot_stopped_revert`），reset 成功后只对该快照做围栏写入，因此 reset 完成后才新开的 pick/revert 绝不会被它收尾（`LIBRA_TEST_RESET_START_SEQUENCE_AFTER_RESET` 缝在该窗口内新起序列以做确定性回归）。revert 侧车另加排他 advisory 锁 `.libra/revert-state.lock`（std `File::lock`：Unix 为 flock、Windows 为 LockFileEx，与 `internal::layer` 同一原语，发布的各平台均生效；`LIBRA_TEST_REVERT_CONCLUDE_READY_FILE` 缝在快照后、取锁前落就绪标记，供跨进程回归）：`RevertState::save`/`cleanup` 与收尾的「读—校验—写」全程持锁，使其成为真正的 CAS 而非 check-then-act。快照读取失败本身也是残留状态（Codex R7）：两半各自保留 `Result`，读不出来时按 ADR-HF-03 第 5 条追加具名 warning（cherry-pick 指向 `libra cherry-pick --quit`、revert 指向 `libra revert --abort`）并就地停止后续收尾，绝不静默当成「无可收尾」；`LIBRA_TEST_RESET_FAIL_SNAPSHOT_CHERRY_PICK`/`..._REVERT` 两个缝注入该失败。围栏内再读侧车时只把「内容已变」与 `NotFound` 判为 `Superseded`，其余读取错误原样上抛，经 reset 的 warning 指明 `libra revert --abort`（Codex R8）；`LIBRA_TEST_REVERT_UNREADABLE_BEFORE_CONCLUDE` 缝把侧车换成目录，让真实 `fs::read` 失败以做回归。reset 的 revert 快照沿用控制动词的公共侧车属主检查，并在围栏字节匹配后持锁重查；无法确认属主时不读取为当前操作、不删除或重新盖章，warning 要求 `libra worktree doctor`。revert `--abort` 仍恢复原 HEAD/索引/已跟踪文件并丢弃后续改动，提示与文档明确此后果，不将它描述成保留 reset 目标的纯状态清理。读不懂的选项 JSON 不再静默当作「已标记」：`mark_payload` 可失败，错误经 reset 的 warning 路径指明 `libra cherry-pick --quit`，行保持字节一致。

外部收尾前重新读取结果索引；`--merge` 已由 `RS-04`（ADR-RS-05）改为将未合并路径重置为目标、不再携带冲突阶段，从而正常收尾停止的 pick/revert 与合并状态（整树 `--soft`/`--keep` 在合并中或存在未合并条目时已由 `RS-03` 拒绝，对齐 Git）。结果索引读取失败也只警告并保留状态，不把已完成的 reset 变成失败。该条件不改变内部 reset/pathspec 路径。

结果输出后用 `emit_post_envelope_warning` 保留 human/JSON/machine 三种模式下的 stderr 恢复提示与 warning exit 9；不改 JSON schema。无停止状态且两种快照均为 `Ok(None)` 时不读索引做序列收尾检查，不凭未合并索引产生恢复 warning；快照读错误仍必须发警告。

- external conclusion of an in-progress merge by reset（#477 HF-26，ADR-HF-03 第 1 条第一项与第 5 条）：无 pathspec 的整树 `reset`（任意模式）成功后，先于 cherry-pick/revert 收尾处理进行中的 merge。状态在 `perform_reset` **之前**快照（`merge::snapshot_stopped_merge`：`merge-state.json` 原始字节 + 持锁读到的 `merge-autostash.json`）。reset 成功后按顺序 (a) 把 merge 持有的 autostash 经 `stash::store_stash_commit` 提升进 stash 列表并身份校验删除 sidecar，(b) 仅当 (a) 成功或本无 autostash 时清除 `merge-state.json` 与 `SequenceKind::Merge` 行。提升失败则两边 sidecar 原样保留，reset 仍 exit 0，warning 点名 sidecar 与 `libra merge --abort`，且不再触碰 cherry-pick/revert 状态。`LIBRA_TEST_MERGE_AUTOSTASH_PROMOTE=fail`（`LIBRA_TEST` 门控）注入该失败。带 pathspec 的 reset 不触发。rebase/am/bisect 状态仍不动。

### 暂存文本冲突与 reset 收尾

revert 当前把文本冲突保存为 stage-0 blob。整树 reset 收尾前也检查该次 revert 冲突路径的暂存内容：仍有 `<<<<<<<` 标记或 blob 无法读取时，保留 revert 状态并发出恢复警告。因此即使 `ls-files --unmerged` 为空，`--soft` 也不会丢掉恢复状态。解决并重新暂存内容（或从索引移除路径），或通过 `--mixed`/`--hard` 将索引替换为干净内容后，可以正常收尾。仅工作树中残留的标记不阻止 mixed reset 收尾。本次不改变 revert 的冲突表示及 `--continue` 行为。

## Issue #477 notes

reset concludes merge state through the merge module
reset -p 的 Unstage 与 Apply 两种模式


**`clone --separate-git-dir` 指针布局（2026-11-20，CL-28）：** `.libra` 为 `gitdir:` 指针文件时，`src/cli.rs::command_preflight` 在分发前以 `LBR-UNSUPPORTED-001` 默认拒绝本命令，因此不会写错目录；放行名单与逐变体判定见 `docs/development/commands/_compatibility.md` 的「指针布局：命令放行清单」。

reset and restore accept the main branch.

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes.

- 2026-12-05（Wave AB：`GIC-18` #1014、`GAW-13` #1013）：
  - `GIC-18`（#1014）：修复 `reset.rs`（以及 `status.rs`、`add.rs`）中前导符号链接导致 `ELOOP` 的真实缺陷，确保 `reset --hard` 面对互指符号链接环安全完成（5 命令互指符号链接环矩阵、目录转符号链接合并 `t6415#23`/`TC-1931` 及 `GII-21` AC5–AC8 `ScanResult` 完备性全部通过）。
  - `GAW-13`（#1013）：通过 `reset --hard main` 端到端验证 `WC-10` AC5（`t6415#15` / `TC-1926`）与 `t7512` 级联恢复。

- 2026-12-06（Wave AD `GAW-02` / `#536`）：废止 `ADR-RS-12`，未匹配 pathspec 对齐 Git 退出 `0`（`TC-2605`），错误退出码统一对齐 `128`；新增 `-N`/`--intent-to-add`、`-p` 配套 `-U`/`--unified` 与 `--inter-hunk-context`，以及 `--[no-]recurse-submodules` 并验证 `TC-0077`。
- 2026-12-06（Wave AE `MP2-06` / `#991`）：对齐 autostash 保留 stderr 诊断输出（`TC-1824`/`1825`）。
