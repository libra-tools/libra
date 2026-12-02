# `libra branch` 开发设计

## 命令实现目标

`libra branch` 的目标是列出、创建、删除、复制、重命名和管理本地分支及其上游信息。实现需要适配 Libra 的 SQLite refs 存储，保护锁定分支，支持过滤和描述信息，并对 Git 中尚未实现或被接受但忽略的排序/格式参数明确标注。

## 对比 Git 与兼容性

- 兼容级别：`partial`。创建、列出、删除、重命名、复制（`-c`/`-C`/`--copy`，连同上游配置，保留源分支）、上游设置/清除、contains/no-contains、points-at（共用严格 revision resolver；附注 tag/完整 tag ref 递归 peel 到 commit）、merged/no-merged、`--sort`（`refname`/`version:refname`/`committerdate`/`creatordate`/`authordate`/`objectsize`——日期键按 tip 提交的 committer 时间（`authordate` 为 author 时间）升序、`objectsize` 按 tip 对象字节大小升序、`objectname` 按 tip 提交对象 id 字典序，可加 `-` 反转，相等按 refname tiebreak；commit/对象加载失败退化为 0）、ignore-case、`--column[=<always|auto|never>]`/`--no-column`（列式列表布局；`--no-column` 撤销先前的 `--column`，last-wins，默认每行一个故单独为 no-op）、`-v`/`--verbose`（每个分支附带 tip sha 与提交 subject；`-vv` 额外显示上游 tracking 段 `[<upstream>: ahead N, behind M]`）和 `--edit-description [<branch>]`（在配置的编辑器中编辑 `branch.<name>.description`，空/仅注释的缓冲会清除该描述；默认当前分支，detached HEAD 无分支参数则报错）和自定义 `--format=<fmt>`（经 for-each-ref atom 引擎渲染每个分支，复用 `for_each_ref::render_ref_format_lines`，取代默认 `* name` 列表及 `-v`/`--column`）已支持；for-each-ref sort key 已覆盖 `authordate`/`objectsize`/`objectname`。
- `--track=inherit` 的 branch config 读取错误与 direct/inherit 起点 DB 查询错误会透传并在 `create_branch_impl` 前失败，不留下新分支、ref 或 reflog（URM-08）。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/branch.rs`。参数/子命令类型包括：`BranchArgs`；输出、错误或状态类型包括：`BranchOutput`、`BranchListEntry`；主要执行函数包括：`execute`、`execute_safe`、`set_upstream`、`set_upstream_safe`、`set_upstream_safe_with_output`、`create_branch`、`create_branch_safe`、`list_branches`、`filter_branches`、`is_valid_git_branch_name`（其中 `set_upstream_safe_with_output` 被 `switch`/`push`/`checkout` 等其他命令复用；命令级 `list_branches` 仅为向后兼容的便捷封装，生产代码中除 `branch.rs` 自身外没有调用方，只被测试代码 `tests/command/checkout_test.rs` 调用——switch/push/checkout 等命令使用的是 store 层的 `Branch::list_branches_result`，而非该命令级函数）。
- 源码意图：源码模块注释说明该命令由 `run_branch` 分发到创建、删除、列表、重命名和上游跟踪 helper，并把 branch store 错误映射为命令级错误。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；核心领域逻辑集中在 `set_upstream_safe`、`create_branch_safe`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。

### BranchMode 与 operation 只读分类（ADR-BRL-01 / #574）

- `BranchMode`（`src/command/branch.rs`）是 `execute_safe` / `run_branch` 与
  `operation_class_for_command` 共用的模式判定：`Diff` / `Reset` / `SetUpstream`
  / `Create` / `DeleteForce` / `DeleteSafe` / `ShowCurrent` / `UnsetUpstream` /
  `EditDescription` / `Rename` / `Copy` / `CopyForce` / `List`。
- `BranchMode::is_read_only()` 为真当且仅当 `ShowCurrent`、`List`，或
  `SetUpstream { idempotent: true }`。
- `resolve_branch_mode` / `branch_is_read_only_query` 对 `-u` 的目标分支与
  `run_branch` 同源：`new_branch` 存在时用它，否则用当前 HEAD 分支；detached
  且无 `new_branch` 时不视为幂等。这修正了旧 `set_upstream_is_idempotent`
  只读 `Head::current()`、在「当前分支已跟踪同一 upstream」时误把
  `-u <upstream> <他分支>` 判为只读的漂移。
- `cli.rs` 仅调用 `branch_is_read_only_query`；`command_scope` 仍为
  `Repository`（ADR-BRL-01：不调整 lease）。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/branch.rs"]
    B --> C["参数模型<br/>BranchArgs"]
    C --> D["执行路径<br/>execute / execute_safe / set_upstream_safe"]
    D --> E["底层对象<br/>Commit / Branch / Head / .libra/libra.db"]
    D --> F["输出与错误<br/>BranchOutput / BranchListEntry"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Commit`（提交对象、父提交关系和提交消息载荷）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`ConfigKv`（配置键值持久化行）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

### branch diff（lore.md 1.12）

- 纯糖层：`execute_diff_safe` 解析默认值（subject=当前分支，base=`branch.<n>.remote/.merge` 上游）→ 未知侧转 `branch_not_found_error`（建议）→ 组装 argv（两点走 `--old/--new` 免歧义步行；`--merge-base` 三点粘连复用引擎 merge-base）→ `diff_plumbing::delegate_to_diff`（共享抽取；plumbing 保留其 128 解析覆盖，branch 走默认 129）。与 `diff A..B` 字节一致由测试钉住。保留字防护：clap `args_conflicts_with_subcommands` 在有 flags 时**不报错而是回落位置参数**（审阅 spike 实证），故 execute 处 `new_branch=="diff"` 一律拒绝（129 + 逃生口提示），绝不静默创建。

### branch reset（lore.md 1.13）

- 首个策略层消费者：`with_operation_log` 单事务内 fail-closed 重查 `is_protected_with_conn`/`is_archived_with_conn`（1.5 合同；垃圾值即受保护；元数据读错误即拒绝回滚）+ 重查 `Head::current_with_conn`（并发 switch 竞态，审阅 must-fix）→ `update_branch_with_conn` + `Reflog::insert_single_entry`（update-ref 先例——不经 `insert` 以免伪造 HEAD 条目；未调 ensure_reflog_table_exists：bootstrap SQL 建表，遗留缺表则整体事务 fail-closed——刻意决定）。哨兵字符串（LIBRA_POLICY_*）穿透 DbErr::Custom 在事务外还原类型化错误，保住 LBR-POLICY-001。无 `--force`（风险矩阵 `gap/lore.md` §4.1「branch protect 被绕过」行，2026-08-27 复核现 `:328`：阻断+明确错误；旁路走显式 metadata unset，可审计）。**update-ref 同步纳管**（否则策略旁路）；其保持 plumbing 语义（可动 checked-out 分支，git 对齐，已在 COMPATIBILITY 注明）。main 允许 reset（默认分支锁保护删除/改名身份而非尖端移动；`libra reset` 本就可动 checked-out main）——可翻转的刻意决定。同参 5s 去重窗（operation-log 全局语义）拒绝重复 reset，测试钉住。未竟：拒绝事件接入 §7.8 审计 sink（现为 tracing::warn）；`--expect` CAS 延后（`update-ref <ref> <new> <old>` 已覆盖脚本化 CAS）。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2025-11-19 `256bfe62`（`feat: add -all  subcommands for branch command (#58)`）：基础实现节点：add -all  subcommands for branch command (#58)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-06 `7e94b815`（`feat(switch): add -C/--force-create (create or reset branch then switch)`）：功能演进：add -C/--force-create (create or reset branch then switch)；该节点扩展了当前命令可用的参数或行为。
- 2026-06-04 `f54123ea`（`feat(branch): decline --track/--no-track, stub --sort/--format, mark compatibility partial [decision-reversal supported->partial] (v0.17.1296)`）：功能演进：decline --track/--no-track, stub --sort/--format, mark compatibility partial [decision-reversal supported->partial] (v0.17.1296)；该节点明确拒绝了 `--track/--no-track` 并仅对 `--sort/--format` 作 stub 标注，当时未新增可用参数。**后续演进**：`--sort` 已实现 `refname`/`version:refname` 及 `committerdate`/`creatordate`/`authordate`/`objectsize`/`objectname` 键（见顶部兼容级别与公开参数）；自定义 `--format=<fmt>` 也已实现（复用 for-each-ref atom 引擎，见缺口表“✅ 已实现”）。本文顶部兼容级别以 `COMPATIBILITY.md` 现行矩阵为准，当前仍为 `partial`。
- 2026-06-04 `07fbf023`（`fix(branch): launch editor via shlex (no shell), reject self-copy/self-rename, harden reflog timestamp (codex review r2) (v0.17.1298)`）：实现修正：launch editor via shlex (no shell), reject self-copy/self-rename, harden reflog timestamp (codex review r2) (v0.17.1298)；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-07-11（plan-20260708 P1-05d，sort 片）：`branch.sort` 配置默认接入严格 local→global→system 级联（`configured_branch_sort`，`--sort` 优先）。刻意与 flag 的副作用区分：配置默认在 `has_commit_filters`/`show_unborn_head` 判定之后解析，因而不隐含 `--list`、不抑制 unborn-HEAD 行（Git 行为）。无效配置值 → `BranchError::InvalidSortConfig`（`LBR-CLI-002`，报错点名 `branch.sort`），读取失败 → `SortConfigRead`（`LBR-IO-001`），均在任何列表输出前。已记录收窄：重复配置值只应用胜出 scope 的最后一个（Git 叠成多键排序）。回归：`compat_config_defaults_semantics` 的 `branch_sort_config_orders_list_and_cli_wins`（含配置下创建分支、多值 last-wins）、`branch_sort_config_keeps_unborn_head_line`（unborn 仓库仍显示当前分支行）、`sort_config_read_failure_is_io_error_before_listing`（不可读 global 库 → LBR-IO-001 点名键）。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/branch.md`。
- Synopsis：`libra branch [-l] [-r] [-a] [--contains [<commit>]] [--no-contains [<commit>]] [--points-at <object>] [--merged [<commit>]] [--no-merged [<commit>]] [--sort <key>] [--ignore-case]` / `libra branch [<new_branch>] [<commit_hash>]` / `libra branch (-d | -D) <branch>` / `libra branch -m [<old_branch>] <new_branch>` / `libra branch (-c | -C) [<old_branch>] <new_branch>` / `libra branch -u <upstream> [<branch>]` / `libra branch --unset-upstream [<branch>]` / `libra branch --show-current`。列表形式额外接受 `[--column[=<MODE>]]`、`[--no-column]` 与 `[-v | --verbose]`（可重复 `-vv`）。
- `#477` HF-07：`-u/--set-upstream-to <upstream> [<branch>]` 按 ADR-HF-08 解析。`<branch>` 缺省当前分支；超过一个额外位置参数为 `too many arguments to set new upstream`（129 / `LBR-CLI-002`）。解析顺序：已配置的 `<remote>/<branch>`（优先已有 `refs/remotes/…`）→ 本地 `refs/heads/<upstream>`（写入 `remote=.`）→ `the requested upstream branch '…' does not exist`（129 / `LBR-CLI-003`）。自身 upstream 只警告、不写配置。`branch -vv` 与 `status` 对 `remote=.` 显示短名（`[main]` / `...main`），不显示 `./main`。Git 对 P6 形态用 128，Libra 保持 129（ADR-HF-02）。
- `#477` HF-08：创建时 `-t/--track[=direct|inherit]` 与 `--no-track` 复用 HF-07 解析。`--track` / `-t` 为 `direct`；`--track=inherit` 复制起点本地分支的 upstream，起点不是分支则 `cannot set up tracking information; starting point '…' is not a branch`（129 / `LBR-CLI-003`，Git 128）且不创建。与 `-d`/`-m`/`--list` 或单独 `--track` 时忽略该标志。`--no-track` 创建但不写 tracking。`require_equals` 避免 `-t t1` 把分支名当成 mode。
- `#477` HF-09：默认列表按 refname（本地在前、远程在后），当前分支不再置顶；`--format` / `--json` 共用该顺序。`-v`/`-vv` 按最长显示名（含分离 HEAD 行）对齐名称列。分离 HEAD 首行为 `* (HEAD detached at <abbrev7>)`。`-a` 远程名为 `remotes/<remote>/<branch>`，`-r` 省略前缀。`--sort` / `branch.sort` / `--ignore-case` 行为不变。
- `#477` HF-25：`branch -d` 三类拒绝（未完全合并、不存在、当前工作树检出）用 `with_exit_code(1)`，稳定码仍为 `LBR-REPO-003` / `LBR-CLI-003`；`LIBRA_FINE_EXIT_CODES=1` 不能覆盖。未完全合并文案为 `the branch '…' is not fully merged`。
- 公开参数/子命令包括：`[<new_branch>] [<commit_hash>]`、`-t, --track[=direct|inherit]`、`--no-track`、`-l, --list`、`-d, --delete <DELETE_SAFE>`、`-D, --delete-force <DELETE>`、`-u, --set-upstream-to <UPSTREAM>`、`--unset-upstream [<BRANCH>]`、`--show-current`、`-m, --move <OLD_BRANCH> <NEW_BRANCH>`、`-r, --remotes`、`-a, --all`、`--contains [<commit>]`、`--no-contains [<commit>]`、`--points-at <object>`、`--merged [<commit>]`、`--no-merged [<commit>]`、`--sort <key>`、`-c, --copy <OLD> <NEW>`、`-C, --copy-force <OLD> <NEW>`、`--ignore-case`、`--format <format>`、`--column[=<MODE>]`、`--no-column`、`-v, --verbose`（`ArgAction::Count`）。`--format=<fmt>`（query 组）在 List 人类输出下经 `for_each_ref::render_ref_format_lines` 渲染（取代 `* name`/`-v`/`--column`，JSON/quiet 不受影响）。`-v`/`--verbose`（verbose>=1）在 List 人类输出每行追加 ` <短sha> <subject>`（`branch_verbose_suffix` 经 `parse_commit_msg` 取首行 subject）；`-vv`（verbose>=2）在 sha 与 subject 之间额外插入上游段 ` [<upstream>: ahead N, behind M]`（`branch_upstream_segment` 读 `branch.<n>.remote`/`.merge` → `refs/remotes/<remote>/<merge-short>` 经 `get_target_commit` 解析 + `status::upstream_ahead_behind`（共用 `internal::merge_base::ahead_behind`）；remote-tracking ref 未 fetch 或计数不可得（后者发 warning）时省略计数仅显示 `[<upstream>]`，无上游时不插入）；render_branch_output/branch_verbose_suffix 为此改为 async；非列表动作与 JSON/quiet 不受影响；`-v` 与真正启用的 `--column` 同时使用在 `execute_safe` 前置拒绝：exit 128、stderr 含 `options '--column' and '--verbose' cannot be used together`；`--no-column`、`--column=never` 与非 TTY 的 `--column=auto` 不触发。`--column`（`always`/`auto`/`never`，bare 即 `always`；模式经 `tag::resolve_column_enabled` 校验、宽度经 `column_layout_width`）在 List 人类输出里用 `format_branch_columns` 把条目（current 分支带 `*` 前缀、纯名无颜色以保证列宽计算）按 column-major 排布；JSON/quiet 与非列表动作不受影响。`--no-column`（= `--column=never`）经 clap `overrides_with` 撤销先前的 `--column`（last-wins，读 `column` 字段，`no_column` 不直接读取），分支默认每行一个故单独为 no-op。`-c`/`-C`（`copy_branch_impl`）在 `<old>` 的提交处创建 `<new>` 并复制上游配置（`branch.<old>.remote`/`.merge`→`<new>`），保留源分支、不移动 HEAD；`-c` 在目标已存在时报 `AlreadyExists`，`-C` 覆盖。一参数形式复制当前分支。`--merged`/`--no-merged`（缺省 HEAD）复用 `log::get_reachable_commits` 计算目标可达集合，保留（或排除）tip 在该集合内（即已合并入目标）的分支，是 `--contains` 的反方向。`--sort <key>`（`refname`/`version:refname`/`v:refname`，加 `committerdate`/`creatordate`/`authordate` 日期键、`objectsize` 与 `objectname`，前导 `-` 反转）在 `collect_branch_output` 内由 `sort_branch_entries` 排序条目（人类与 JSON 输出一致，且不再按 current-first 排），未知 key 报 `LBR-CLI-002`；dash-leading 值需用 `--sort=-refname`。日期键：`sort_branch_entries` 先用 `ObjectHash::from_str`+`load_object::<Commit>` 把各 tip-commit hash 预载成 `HashMap<hash,i64>`（→`committer.timestamp`；加载失败→0），再按时间戳升序排序、refname tiebreak。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | 复制分支 `-c` / `-C` / `--copy` | `copy_branch_impl` 在源分支提交处创建目标并复制上游配置；保留源、不移动 HEAD；`-c` 目标存在则报错，`-C` 覆盖；一参数形式复制当前分支。带集成测试（`branch_copy_duplicates_branch_with_config`）。 |
| ✅ 已实现 | `--edit-description [<branch>]`（描述编辑）。`BranchArgs.edit_description: Option<String>`（`num_args=0..=1`，空=当前分支）；`edit_description_impl` 用 `editor::resolve_editor`+`edit_message` 打开 seeded（当前描述+注释块）缓冲，经 `clean_branch_description`（剥离 `#` 行并 trim）后写入/清除 `branch.<name>.description`。detached HEAD 无参数 → `detached_head_branch_error`；无编辑器且非 TTY → `BranchError::NoEditor`。带单元测试（`clean_branch_description_*`/`edit_description_flag_*`）+ 端到端 fake-editor 测试（`branch_edit_description_sets_then_unsets_via_editor`）。 |
| ✅ 已实现（部分） | 自定义格式与其余 sort key | 自定义 `--format=<fmt>` 已实现：`render_branch_output` 在 `--format` 下把（已排序的）分支映射为 `(refname, objectname)` 对——本地 `refs/heads/<name>`，远程（`plain_name != name`）`refs/remotes/<plain_name>`——交给 `for_each_ref::render_ref_format_lines`（复用全部 atom 含 `%(contents:lines=N)`、`%(align)`/`%(if)`、`%(color)` 与尾部 reset；在 `branches` 为空时也先调用 `validate_ref_format`，确保有分支、零分支空列表与未选分支均在零 stdout 下拒绝非法 `lines=N`（退出码 128）与重复 `%(then)`/`%(else)`（退出码 129、`LBR-CLI-002`）），取代默认 `* name` 列表及 `-v`/`--column`，无 `--shell` 引用。带集成测试 `branch_format_renders_for_each_ref_atoms`、`issue_553_contents_lines_shared`（F553-07）、`issue_553_contents_lines_empty_branch_invalid`（F553-08）、`issue_553_contents_lines_whitespace_shared`（F553-10）、`issue_553_contents_edges_shared`（F553-04）、`issue_553_if_validation_shared`（F553-09）。`--sort` 现支持 `refname`/`version:refname`/`committerdate`/`creatordate`/`authordate`/`objectsize`/`objectname`（`authordate` 用 `commit.author.timestamp`，`objectsize` 经 `objects_storage().get` 取 tip 对象字节大小预载，`objectname` 直接按 tip 提交 hex hash 字典序比较——等长 hex 与 git 二进制 oid 顺序一致；均与日期键一样升序+refname tiebreak，加载失败退化 0）。带集成测试 `test_branch_sort_by_committer_date`（含 authordate/objectsize/objectname 正反向断言，aaa 用长消息使其对象更大；objectname 用 `--format=%(objectname) %(refname:short)` 读 hash 后与 hash 排序期望对比，确定性）。 |
| ✅ 已实现 | 创建、重命名与复制 D/F ref 命名空间冲突检查（`BR-10` / `BR-34` / `BR-36` / #689） | `crates/libra-core/src/internal/branch.rs::find_df_conflict_branch` 与 `Branch::find_df_conflict_{result,with_conn,with_store}` 检测层级前缀碰撞（返回字典序最小冲突分支名并支持 `exclude: Option<&str>`）；`branch <name>`、`branch -m <old> <new>`（排除 `old_name`，允许 `branch -m m m/m`）以及 `branch -c`/`-C`（保留源分支，`exclude = None`）冲突时均返回 `BranchError::RefNamespaceConflict`（退出 128、`LBR-CONFLICT-002`，stderr 点名 `'refs/heads/<conflicting>' exists`）。回归：`ref_namespace_df_conflict_create`、`ref_namespace_df_conflict_rename`、`ref_namespace_df_conflict_copy`、`internal::branch::tests::find_df_conflict_branch_detects_parent_and_child_collisions`。 |
| ✅ 已实现 | `branch --git-compat -m` 显式重命名当前 `main`（`I1040-03` & `I1040-09` / #1040） | branch --git-compat renames only the current main branch。branch --git-compat refuses reserved names, other worktrees, and forced renames。保留默认 `main` 重命名保护；支持单参数与双参数重命名当前 `main`，拒绝已存在目标、其他 worktree 检出、非 `main`/分离 HEAD、保留目标名（如 `traces`）、`-M`/`-f` 与 `-d`；在单一写事务内重查前置条件、迁移 ref/HEAD/metadata/config/reflog、校验提交前不变量并在 `LIBRA_TEST=1` + `LIBRA_TEST_BRANCH_RENAME_FAIL=before-commit` 与 `LIBRA_TEST_BRANCH_RENAME_RACE=create-dest-before-txn` 下原子回滚（SQLite 与 Redb 双后端覆盖）；`crates/libra-core/src/internal/reflog.rs` 同步暴露 `Reflog::rename_ref_with_conn`。回归：`branch_issue1040_*`（I1040-03 8 门 + I1040-09 8 门）。 |
| ✅ 已实现 | 详细列表 `-v` / `-vv` / `--verbose` | `branch_verbose_suffix` 在 List 输出追加 ` <短sha> <subject>`；`-vv` 经 `branch_upstream_segment` 额外插入上游 tracking `[<upstream>: ahead N, behind M]`（经 `status::upstream_ahead_behind` 调用与 merge-base 共用的 `internal::merge_base::ahead_behind`；计数不可得时只显示 `[<upstream>]` 并发 warning，#486）。带集成测试（`branch_verbose_shows_sha_and_subject` + `branch_vv_shows_upstream_segment` + `branch_vv_counts_upstream_shapes`）。 |
| ✅ 已实现 | 本地 upstream 与 `-u <upstream> [<branch>]` | `resolve_upstream_spec`：远程名+tracking 优先，否则本地分支写 `remote=.`；自身 upstream 警告零写入；`branch -vv` / `status` 显示短名。带单测（`resolve_upstream_spec_*` / `set_upstream_impl_warns_on_self_upstream`）与子进程矩阵 `test_branch_set_upstream_to_with_branch_arg_and_local_upstream_matrix`。 |
| ✅ 已实现 | 创建时 `--track[=direct|inherit]` / `--no-track` | `create_branch_with_optional_track`：先规划 tracking 再创建，哈希起点 T6a 零写入拒绝；inherit 复制起点 `branch.*`；与 list/delete/rename 组合忽略。矩阵 `test_branch_create_track_modes_matrix`。 |
| ✅ 已实现 | 默认列表 refname 排序与 `-v` 对齐 | `collect_branch_output` 在无 `--sort`/`branch.sort` 时按 `plain_name` 排并 `sorted=true`；`-a` 远程 `remotes/` 前缀；renderer 不再 current-first，`-v` 用 `list_name_column_width` 对齐，分离 HEAD 为 `* (HEAD detached at <7>)`。矩阵 `test_branch_list_refname_order_and_verbose_alignment_matrix`。 |
| ✅ 已实现 | `branch -d` 拒绝 exit 1 | `DeleteNotFound` / `DeleteCurrent` / `NotFullyMerged` 经 `with_exit_code(1)`；稳定码不变。矩阵 `test_branch_delete_refusal_exit_codes_matrix`。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

## Issue #477 notes

本地 upstream（remote=.）的解析与显示
创建时的 --track / --no-track 复用 upstream 解析
分支列表按 refname 排序并按最长名对齐
branch -d 三类拒绝以 exit 1 结束（稳定错误码不变）


**`--separate-git-dir` 指针布局（2026-11-20，CL-23）：** `<worktree>/.libra` 为 `gitdir: <dir>` 指针文件时，`util::resolve_dot_libra_pointer` 解析真实元数据目录，仓库发现（`try_get_paths_full_with_storage_lookup`）、`info/*` 候选与 `alternates` 的 objects 解析都改读 `<dir>`。会写 ref 的子命令仍由 `CL-28` 默认拒绝。

- 2026-11-25（I698-01 / #698）：`format_branch_columns` 改为 Git 语义——槽宽 = 最宽渲染条目显示宽度 + 1（`unicode-width`，CJK/组合字符按终端宽度对齐），列数 = `COLUMNS / 槽宽`（默认 80，且不超过条目数），单条目宽于 `COLUMNS` 时单列完整输出；`--no-column`/`--column=never`/默认单列保持不变。回归：`branch_test::column_golden_16_branch_columns_81`（t3200#52 金样逐字）、`column_git_parity_16_branches_columns_81`、`column_slot_width_is_max_render_plus_one`、`column_overflow_degrades_to_single_full_column`、`column_cjk_display_width_alignment`、`column_disabled_modes_keep_single_column`；`branch_test` 58/58。TC-0294 复跑为 FAIL，但差异来自上游 t3200 前序子用例在 Libra 中遗留的分支集合不同（actual 含 `baz/topic/o/q/r/q`、缺 `foo/l/m/m/mb/o/o`），与列布局无关：以金样同名 16 分支复测输出与 `git branch --column=column` 逐字一致。
- 2026-11-30（BR-02 / #679）：解除 `BranchArgs.new_branch` 与 `query` 组的 clap 冲突并新增额外位置模式 `list_patterns`，使 `libra branch --list`/`-l` 及隐含列表标志接收一个或多个位置通配符模式（复用 `log::decorate_filter::wildmatch`，多模式取并集，配合 `--ignore-case` 折叠大小写）；本地分支按短名匹配，远程分支按 `<remote>/<branch>`（不含 `remotes/` 前缀）匹配，远程 HEAD 符号引用按 `<remote>/HEAD` 匹配，同时保留未带 `--list` 的 `branch <new> <start-point>` 创建语义并拒绝不带 `--list` 的 `-a`/`-r <name>`（exit 128）。回归：`branch_test::list_pattern`。
- 2026-11-30（BR-03 / #680）：将 `for_each_ref::color_spec_to_ansi` 提升为 `pub(crate)` 供复用；在 `render_branch_output` 的普通与 `-v`/`-vv` 列表中，颜色启用时通过 `read_cascaded_config_value_strict` 读取 `color.branch.current`（默认 `\x1b[32m`）、`color.branch.local`（默认空串）、`color.branch.remote`（默认 `\x1b[31m`），以 Git 复位序列 `\x1b[m` 包裹（`-v` 名称填充在复位之前），与 pinned Git 输出逐字节一致；`color.branch`/`color.ui` 级联、`upstream`/`plain` 槽与 unborn/detached/`--column` 着色登记为 `DEFER-BR-03`。回归：`branch_test::color_branch_default_slots_match_git`、`branch_test::color_branch_custom_slots`、`branch_test::color_branch_verbose_all_layout`、`branch_test::color_branch_never_and_pipe_no_ansi`。
- 2026-11-30（BR-05 / #682）：`unset_upstream_impl` 在移除前先检查 `branch.<name>.remote` 与 `branch.<name>.merge` 是否至少存在其一；均不存在时返回 `BranchError::NoUpstream`（`LBR-REPO-003`，exit 128，stderr 含 `branch '<name>' has no upstream information`）且零写入；存在时仅移除这两项，保留 `branch.<name>.description` 等其余配置。回归：`branch_test::unset_upstream_without_config`、`branch_test::unset_upstream_with_config_succeeds`。
- 2026-11-30（BR-04 / #681）：`resolve_upstream_spec` 支持剥离 `refs/heads/` 前缀解析本地分支（存在返回 `ResolvedUpstream::Local`，缺失返回 `UpstreamMissing`），使 `--set-upstream-to=refs/heads/<branch>` 写入 `branch.<cur>.remote=.` 与 `branch.<cur>.merge=refs/heads/<branch>`；`set_upstream_impl` 在短名与 `refs/heads/<self>` 两个入口均检测到自追踪并输出 `warning: not setting branch '<branch>' as its own upstream`（退出 0，不写入任何配置）。回归：`branch_test::set_upstream_refs_heads`、`command::branch::tests::resolve_upstream_spec_prefers_remote_then_local`。
- 2026-12-01（BR-06 / #684）：在 `crates/libra-core/src/utils/util.rs` 新增 `UpstreamRef` 与 `resolve_upstream_spec` 并在 `resolve_revision_expression_typed` 支持 `@{upstream}` 与 `<branch>@{upstream}` 修订解析；`src/command/branch.rs` 的 `create_branch_with_optional_track` 通过 `interpret_local_branch_name` 将本地上游解释为分支名（如 `branch -f @{upstream} two`），远程跟踪上游以 `BranchError::InvalidName` fail-closed 且零写入。回归：`rev_parse_test::upstream_revision`、`branch_test::branch_upstream_name_interpretation`。
- 2026-12-01（I675-01 / #675）：新增 `-M`/`--move-force` 与 `-m -f` 统一进入 `rename_branch_impl(args, force)`（共用 `BranchOutput::Rename`，JSON `action = "rename"`）：支持覆盖非锁定既有目标与把非锁定源分支重命名为缺失 `main`（ADR-BM-02），继续拒绝覆盖既有 `main`、AI 管理分支及被其它 worktree 检出的源或目标分支；`-v` 同步对齐 Git 显示非零 `[ahead N]`/`[behind M]`。回归：`command::branch::tests::force_rename_flag_matrix_675`、`branch_test::*_675`。
- 2026-12-01（I677-01 / #677）：branch -v --list uses one branch-local resolver for an exact selector. --abbrev, --abbrev=<n>, --no-abbrev, and core.abbrev change only the human -v/-vv object ID width, and the CLI value wins over core.abbrev. JSON and machine output keep the full object ID. An invalid or unreadable value fails closed before stdout. 回归：`command::branch::tests::branch_abbrev_cli_flag_matrix_677`、`branch_test::i677_ac01_*`..`i677_ac24_*`。
- 2026-12-01（BR-32 & BR-31 / #684）：`crates/libra-core/src/utils/util.rs` 扩展 `resolve_upstream_spec` 与 `resolve_revision_expression_typed` 支持大小写不敏感的 `@{u}` / `@{UPSTREAM}` / `@{U}` 及 `<branch>@{u}`；明确区分分离 HEAD 下隐式 `@{upstream}`/`@{u}` fail-closed（`HEAD does not point to a branch`）与显式 `<branch>@{upstream}`/`<branch>@{u}` 按指定分支解析（`branch.rs` 的 `interpret_local_branch_name` 同步透传分离 HEAD 诊断）。回归：`rev_parse_test::upstream_short_and_case_variants`、`branch_test::branch_upstream_short_and_case_name`、`rev_parse_test::upstream_detached_head`、`branch_test::branch_upstream_detached_explicit`。
- 2026-12-01（BR-07 / #685）：`crates/libra-core/src/utils/util.rs` 新增 `@{-N}`（`N >= 1`）与链式 `@{-N}@{upstream}` / `@{-N}~<k>` 的 HEAD reflog 检出历史解析（`resolve_prior_branch_name`、`resolve_prior_checkout_atom_typed` 与 `resolve_upstream_spec` 扩展），`@{-0}` 与历史不足 fail-closed（`rev-parse` 退出 128）；`src/command/branch.rs` 在 `--set-upstream-to` 与 `--unset-upstream` 分支名参数路径接入 `interpret_upstream_target_branch_name`。回归：`rev_parse_test::previous_branch_nth_revision`、`branch_test::branch_previous_branch_upstream`。
- 2026-12-01（BR-08 / #687）：`libra branch -m` 零参数时由 `BranchError::RenameMissingName` 映射为 `fatal: branch name required` 并退出 128（`LBR-CLI-002` + `with_exit_code(128)`）；1/2 参数重命名保持正常。回归：`branch_test::rename_missing_arg_exit_128`、`branch_test::rename_one_and_two_arg_behaviour`。
- 2026-12-01（BR-09 / #688）：`crates/libra-core/src/internal/reflog.rs` 新增 `Reflog::rename_reflog_with_conn`，`src/command/branch.rs::rename_branch_impl` 在单一 SQLite 写事务（及 Redb 对应路径）内同步迁移分支 ref、HEAD、元数据、非加密 `branch.<old>.*` 配置（保持 `id` 序与同键多值重复）以及源分支 reflog（追加 `Branch: renamed refs/heads/<old> to refs/heads/<new>` 并清理旧 reflog），任一写入失败整批回滚。回归：`branch_test::rename_moves_reflog`、`branch_test::rename_partial_failure_rollback`。
- 2026-12-01（BR-10 / #689）：`crates/libra-core/src/internal/branch.rs` 新增 `find_df_conflict_branch` 及 `Branch::find_df_conflict_{with_conn,with_store,result}`；`src/command/branch.rs::create_branch_impl` 拒绝与已有分支构成 D/F 命名空间冲突的创建（如 `o` 与 `o/p`），以 `BranchError::RefNamespaceConflict` 退出 128 并点名 `'refs/heads/<conflicting>' exists`。回归：`branch_test::ref_namespace_df_conflict_create`、`internal::branch::tests::find_df_conflict_branch_detects_parent_and_child_collisions`。
- 2026-12-01（BR-36 / #689）：`src/command/branch.rs::copy_branch_impl` 在 `-c` 与 `-C` 写入前均以 `exclude = None` 调用 `Branch::find_df_conflict_result`，冲突时退出 128 并点名 `'refs/heads/<conflicting>' exists`。回归：`branch_test::ref_namespace_df_conflict_copy`。
- 2026-12-01（BR-11 / #690）：`crates/libra-core/src/internal/reflog.rs` 新增 `Reflog::copy_reflog_with_conn`，`src/command/branch.rs::copy_branch_impl` 在单一 SQLite 写事务（及 Redb 对应路径）内原子复制分支 ref、元数据、全部非加密 `branch.<old>.*` 配置（按 `id` 序保留同键多值与重复）以及源分支 reflog（并追加 `Branch: copied refs/heads/<old> to refs/heads/<new>`），保持源分支及其配置/reflog 不变，任一写入失败整批回滚。回归：`branch_test::copy_preserves_reflog_and_all_config`、`branch_test::copy_partial_failure_rollback`。
- 2026-12-01（BR-12 / #691）：`src/command/branch.rs::copy_branch_impl` 对同名分支复制（`old_name == new_name`，含 `branch -c m2 m2` 与在 `m2` 上执行 `branch -c m2`）放行退出 0，保持 `reference`/`config_kv`/`config`/`metadata_kv` 不变并仅追加一条 `Branch: copied refs/heads/<name> to refs/heads/<name>` reflog 记录。回归：`branch_test::copy_same_name_succeeds`。
- 2026-12-01（I1040-03 / #1040）：branch --git-compat renames only the current main branch；`BranchArgs.git_compat` 仅配合非强制 `-m` 允许重命名当前检出的 `main` 分支至合法非保留不存在目标，在 SQLite 写事务内完成前置复核、OID/HEAD/metadata/config/reflog 迁移与提交前不变量校验，支持 `LIBRA_TEST_BRANCH_RENAME_FAIL=before-commit` 故障注入回滚（Redb 同语义）。回归：`branch_test::branch_issue1040_*`（8 门）。
- 2026-12-01（F553-10 & F553-04 / #553）：`branch --format` 共享 `for_each_ref` 的 `%(contents:lines=N)` 空白边界（接受前导空白 `lines= 1`，有/零分支空列表均以退出 128、零 stdout 拒绝尾随空白 `lines=1 `）与复杂消息输入（同格式多 `N` 独立截取、空行与无末尾 LF 逐字节对齐 Git）。回归：`branch_test::issue_553_contents_lines_whitespace_shared`、`branch_test::issue_553_contents_edges_shared`。
- 2026-12-02（BR-13 / #692）：解除 `BranchArgs.new_branch` 与 `copy`/`copy_force` 的 clap 冲突，为 `-c`/`--copy` 与 `-C`/`--copy-force` 接入 `is_copy_mode()` / `is_force_copy()` / `collected_copy_args()`，使 `branch -c -f` / `--copy --force` / `-f -c`（含 `-c <old> -f <new>` 等任意顺序）与 `branch -C` 在 CLI 输出、退出码、ref、reflog、config 与 metadata 语义上完全等价；同步移除裸 `branch -f` 的前置拒绝，使 `branch -f` 与 `branch --list -f` 按 Git 列出分支。回归：`branch_test::copy_with_force_flag`。
- 2026-12-02（BR-29 / #686）：在 `crates/libra-core/src/utils/util.rs` 新增共享 `resolve_push_spec` 与大小写不敏感的 `strip_push_suffix`（`@{push}` / `@{PUSH}` / `@{pUSh}` / `@{PuSH}` 及 `<branch>@{push}`）；`src/command/branch.rs` 的 `interpret_local_branch_name` 与 `resolve_upstream_spec` 接入 `resolve_push_spec`，支持 `branch -f @{push}` / `<branch>@{push}`（仅当解析为本地 `refs/heads/*` 时接受，远程跟踪引用以 `BranchError::InvalidName` fail-closed 且零写入）及 `branch --set-upstream-to=topic@{push}`。回归：`branch_test::branch_push_name_interpretation`、`rev_parse_test::push_explicit_branch_and_case`。
