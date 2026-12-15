# `libra rev-list` 开发设计

## 命令实现目标

`libra rev-list` 的目标是列出从一个或多个 revision 可达的提交对象。当前实现接受零个或多个 `[SPEC]`（缺省 `HEAD`），支持多 revision union、`^` 排除、`A..B` / `A...B` 范围，并按提交时间倒序打印可达提交哈希；`--count`、`-n`/`--max-count`、`--skip`、`--since`/`--after`、`--until`/`--before`、`--merges`、`--no-merges`、`--min-parents`、`--max-parents`、`--no-min-parents`、`--no-max-parents`、`--first-parent`、`--author`、`--committer`、`--grep`、`-- <PATH>...` path limitation、`--left-right`、`--left-only`、`--right-only`、`--cherry-pick`、`--cherry-mark`、`--cherry`、`--parents`、`--children`、`--timestamp`、`--reverse`、`--all`、`--date-order`、`--boundary`、`--objects`、`--objects-edge`、`--objects-edge-aggressive`（对象枚举输出）已支持。

## 对比 Git 与兼容性

- 兼容级别：`partial`。多 revision 可达提交列表、`^` 排除、`A..B` / `A...B` 范围、`--count`、`-n`/`--max-count`、`--skip`、committer 时间过滤（`--since`/`--after`、`--until`/`--before`）、父提交数量过滤（`--merges`、`--no-merges`、`--min-parents`、`--max-parents`、`--no-min-parents`、`--no-max-parents`）、`--first-parent`、`--author`、`--committer`、`--grep`、`-- <PATH>...` path limitation、`--left-right`、`--left-only`、`--right-only`、`--cherry-pick`、`--cherry-mark`、`--cherry`、`--parents`、`--children`、`--timestamp`、`--reverse`（先做提交限制再反转输出）、`--all`（以所有 ref 和 HEAD 为起点遍历）、`--date-order`（作为默认 committer-date 顺序的 no-op 接受；与 Git 不同，不在日期偏斜时施加 topo 约束）、`--boundary`（在列出提交之后附加范围排除的边界提交，每个 `-` 前缀）和对象枚举输出 `--objects`/`--objects-edge`/`--objects-edge-aggressive`（在提交/边界流之后列出去重的可达 tree+blob 对象，pre-order，根 tree 空路径；`--objects-edge[-aggressive]` 复用 `--boundary` 前沿作为 `-` 前缀 edge 提交，aggressive 与 edge 同义——有意收窄）已支持。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：入口与参数仍在 `src/command/rev_list.rs`；输出与帮助文本在 `src/command/rev_list_output.rs`；父提交数量、作者、提交者、message grep、path limitation 和时间过滤在 `src/command/rev_list_filter.rs`；multi-spec/range/exclusion 解析、symmetric-difference side 标记和 first-parent 可达集合在 `src/command/rev_list_spec.rs`；patch-equivalence 标记、`--left-only`/`--right-only` 和 `--cherry-pick`/`--cherry-mark`/`--cherry` 过滤在 `src/command/rev_list_cherry.rs`；`--children` 的 child map 在 `src/command/rev_list_children.rs` 中根据过滤前 traversal 构建。参数/子命令类型包括：`RevListArgs`；输出、错误或状态类型包括：crate 私有的命名输出结构体 `RevListOutput`（包含输入、提交列表、输出格式、作者/提交者/message/path 过滤、side/cherry 过滤、时间过滤、父提交过滤、child 输出、first-parent、limit/skip 等字段，由 `resolve_rev_list` 返回并供 `emit_json_data` 序列化），错误通过 `CliResult` 或上层命令错误统一传播；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象。合格的单一正向 tip（选项 ⊆ `max_count`/`-n`、`skip`、`first_parent`、`date_order`）走 `log::walk_date_priority`；有 `--max-count` 时在产出 `skip + max_count` 笔后停止。其余调用维持 `resolve_revision_selection` + `sort_rev_list_commits` 全量路径（先过滤再 `skip`/`take`）。

## 日期优先 walker 合格条件（ADR-BRL-02 / BRL-04）

白名单（fail-closed）：仅当修订输入恰好是一个正向 tip（缺省 `HEAD`），且未设置下表「全量路径」任一字段时，走 walker。`--date-order` 是 parity no-op（同一 committer 键）。无限额与有限额合格调用都走 walker，保证 `rev-list -n N HEAD` 是 `rev-list HEAD` 的前缀。

| 归属 | `RevListArgs` 字段 |
|---|---|
| 走 walker（有 `max_count` 时可提前终止） | 无选項（裸 `rev-list <rev>`）、`max_count`／`-n`、`skip`、`first_parent`、`date_order` |
| 维持全量路径（`sort_rev_list_commits`） | `count`、`objects`、`objects_edge`、`objects_edge_aggressive`、`parents`、`children`、`timestamp`、`boundary`、`reverse`、`all`、`left_right`、`left_only`、`right_only`、`cherry_pick`／`cherry_mark`／`cherry`、`author`、`committer`、`grep`、`since`／`until`、`merges`／`no_merges`、`min_parents`／`max_parents`／`no_min_parents`／`no_max_parents`、`full_history`、`ancestry_path`、`unpacked`、多个或带 `^`／范围的修订（`specs`）、pathspec（`pathspecs`）（注：`--use-bitmap-index` 为无操作，不进 `disallowed`） |

与 `log` 不对称：`log` 的不合格默认排序仍走 walker（只关提前终止）；`rev-list` 的过滤／全量选项路径保留全局排序。debug 钩子 `LIBRA_TEST_LOG_COMMITS_LOADED_PATH` 与 `log` 共用，统计 walker 解析过的提交对象数。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/rev_list.rs"]
    B --> C["参数模型<br/>RevListArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Commit / ObjectHash / Signature"]
    D --> F["输出与错误<br/>CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Commit`（提交对象、父提交关系和提交消息载荷）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`Signature`（作者/提交者/签名时间等提交身份字段）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-05-23 `b3782775`（`feat(rev-list): wire REV_LIST_EXAMPLES into clap after_help (v0.17.828)`）：基础实现节点：wire REV_LIST_EXAMPLES into clap after_help (v0.17.828)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-06 `d288b5f7`（`feat(rev-list): multi-spec, ^/A..B/A...B ranges, -n/--skip/--count, parent filters, --parents/--timestamp`）：该提交曾描述 multi-spec、`^`/`A..B`/`A...B` 范围、父提交过滤、`--parents`/`--timestamp` 等参数；以当前源码为准，这些常用路径已重新落地并由 `tests/command/rev_list_range_test.rs` 与 `tools/integration-runner` 的 `cli.object-readback` 断言覆盖。
- 2026-04-26 `1e60c68c`（`feat(rev): rev-list and rev-parse (#349)`）：功能演进：rev-list and rev-parse (#349)；该节点扩展了当前命令可用的参数或行为。
- 2026-06-16：补齐 Git 兼容输出参数 `--parents` 与 `--timestamp`，人类输出采用 Git 字段顺序，JSON 保持 `commits[]` 为纯提交 ID 并在需要时增加 `entries[]` 元数据。
- 2026-06-16：补齐 Git 兼容父提交数量过滤 `--merges`、`--no-merges`、`--min-parents`、`--max-parents`；过滤在 `--skip`、`--max-count` 和 `--count` 前应用，`--merges --no-merges` 按交集语义返回空结果。
- 2026-06-17：补齐多 revision、`^` exclusion、`A..B`、`A...B` 和 `--no-min-parents` / `--no-max-parents`；`RevListArgs` 改为接收 `specs: Vec<String>`，JSON 新增 `inputs[]` 与 reset alias 布尔字段。
- 2026-06-17：补齐 committer 时间过滤 `--since`/`--after` 与 `--until`/`--before`；沿用 `internal::log::date_parser::parse_date`，支持 `YYYY-MM-DD`、RFC3339、Unix timestamp 和相对时间表达式。
- 2026-06-17：补齐 first-parent traversal `--first-parent`；merge 提交只沿第一个父提交继续遍历，JSON 新增 `first_parent` 布尔字段。
- 2026-06-17：补齐作者过滤 `--author <PATTERN>`；按 author `name <email>` 做大小写不敏感包含匹配，JSON 新增 `author` 回显字段。
- 2026-06-17：补齐提交者过滤 `--committer <PATTERN>`；按 committer `name <email>` 做大小写不敏感包含匹配，JSON 新增 `committer` 回显字段。
- 2026-06-17：补齐 message grep 过滤 `--grep <PATTERN>`；支持重复参数 OR 语义和大小写敏感正则匹配，无效正则返回 `LBR-CLI-002`，JSON 新增 `grep[]` 回显字段。
- 2026-06-17：补齐 path limitation `rev-list <rev> -- <PATH>...`；按提交相对父提交的路径变化过滤提交，支持文件和目录 pathspec，JSON 新增 `pathspecs[]` 回显字段。
- 2026-06-17：补齐 symmetric-difference side/cherry 过滤 `--left-right`、`--left-only`、`--right-only`、`--cherry-pick`、`--cherry-mark`；`A...B` 记录左右侧元数据，patch-equivalence 以提交相对第一父提交的归一化 diff 签名计算，JSON 新增 `left_right`、`left_only`、`right_only`、`cherry_pick`、`cherry_mark`、`entries[].side`、`entries[].cherry_equivalent` 和 count-only 场景的 `count_fields[]`。
- 2026-06-17：补齐 Git 兼容 `--cherry` 简写；按 `--right-only --cherry-mark --no-merges` 组合语义保留右侧提交，等价提交用 `=`，唯一右侧提交在普通 `--cherry` 下用 `+`、在 `--left-right --cherry` 下用 `>`，JSON 新增 `cherry` 回显字段。
- 2026-06-17：补齐 Git 兼容 `--children` 输出；child map 在 path/message/parent-count/time/side/cherry 过滤以及 `--skip` / `--max-count` 前根据 traversal 构建，`--parents` 与 `--children` 在 clap 层互斥，JSON 新增 `children` 回显字段和 `entries[].children[]` 元数据。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/rev-list.md`。
- Synopsis：`libra rev-list [OPTIONS] [SPEC]... [-- <PATH>...]`。
- 公开参数/子命令包括：`-n, --max-count <N>`、`--skip <N>`、`--reverse`、`--all`、`--date-order`、`--count`、`--since <DATE>` / `--after <DATE>`、`--until <DATE>` / `--before <DATE>`、`--merges`、`--no-merges`、`--min-parents <N>`、`--max-parents <N>`、`--no-min-parents`、`--no-max-parents`、`--first-parent`、`--author <PATTERN>`、`--committer <PATTERN>`、`--grep <PATTERN>`、`--left-right`、`--left-only`、`--right-only`、`--cherry-pick`、`--cherry-mark`、`--cherry`、`-- <PATH>...`、`--parents`、`--children`、`--timestamp`、`--boundary`（边界提交，`-` 前缀，置于列出提交之后；`compute_boundary_entries` 从最终输出集取「父提交不在输出集」者，按 `--parents`/`--timestamp` 元数据经同一 formatter 渲染）、`--objects`、`--objects-edge`、`--objects-edge-aggressive`（对象枚举输出：在提交/边界流后列出去重的可达 tree+blob，pre-order，根 tree 空路径；edge 变体复用边界前沿为 `-` 前缀 edge 提交）、`[SPEC]...`（可选定位参数，缺省为 `HEAD`；支持多 revision、`^` 排除、`A..B` 和 `A...B`）；`--json` / `--quiet` 为全局参数，不在 `RevListArgs` 内本地声明。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 边界输出 | `--boundary`（在列出提交之后附加边界提交——被列出提交的、未被列出的父提交，每个以 `-` 前缀）已实现，带集成测试 `test_rev_list_boundary`。`compute_boundary_entries` 从**最终输出集**（经 `--skip`/`--max-count`/过滤之后）计算：取每个列出提交的全部父提交中不在输出集者，load 后按 committer 日期降序、id tiebreak，并按 `--parents`/`--children`/`--timestamp` 填充元数据，经同一 formatter 渲染（`-` 前缀）。这与 git「返回提交的父提交但自身未被返回」规则一致：`--max-count` 给出切割点父提交而非范围起点；`--first-parent` 的效果来自更小的输出集（合并的第二父仍按 git 行为标为边界）；`--reverse` 反转**整个**输出流（列出+边界），故边界提交置于最前；`--children` 下边界提交的子提交从最终输出集派生（遍历 children map 不含被排除父，故单独计算，按输出逆序匹配 git 顺序）；`--first-parent --parents` 下未被遍历的第二父边界做 parent-rewriting（裸 `-id`，仅 first-parent 链边界保留父）；`--count` **计入**边界（落入第一/total 字段）。 | 与 git 一致（经差分验证 range/`--max-count`/`--first-parent`/`--reverse`/`--timestamp`/`--parents`/`--children`/`--count`；多子边界的排序受 libra date-order 与 git topo-order 既有差异影响）。 |
| ✅ 对象遍历输出 | `--objects`、`--objects-edge`、`--objects-edge-aggressive` 已实现，git-faithful。`collect_rev_list_objects`/`collect_tree_objects` 对每个打印提交的根 tree 做 pre-order 递归（先 emit tree 本身再按 tree 顺序遍历条目，遇子 tree 立即递归），全局 `HashSet<ObjectHash>` 去重；输出 `RevListObject{oid,path}`，根 tree 空路径渲染为 `<oid> `（尾随空格），命名对象 `<oid> <path>`，对象行跟在提交/边界流之后且不受 `--reverse` 重排。**排除闭包**：从 `RevListSelection.excluded`（`^spec`/range start/`...` merge base 的**完整可达闭包**，仅显式排除——`--max-count`/`--skip`/filter 省略的提交不在其中，故不会误抑制其对象）逐个 `seed_uninteresting_objects` 把 tree 闭包灌入 `seen`（不 emit），故范围只列出包含侧新增对象。`seed_uninteresting_tree` **先 load 再 insert**：无法 load 的 tree 不标 seen（否则会掩盖包含侧的同一损坏 tree，使其静默截断而非报错）；对缺失对象容忍（浅克隆边界）。**pathspec**：`pathspec_matches`/`pathspec_descend_tree` 把遍历裁剪到通往 pathspec 的 tree + 其下全部内容（根 tree 始终保留）；pathspecs 经 `util::to_workdir_path` 归一化（与 commit 过滤一致，`./src`→`src`）。`ObjectWalk` 分离 `emitted`（每 oid 只输出一次）与 `fully_walked`（整棵子树已覆盖才剪枝遍历）——避免共享子树在窄 pathspec 下被部分遍历后、在更宽 pathspec 路径处被错误剪枝（见 `_shared_subtree_mixed_pathspecs`）。**gitlink**：`TreeItemMode::Commit` 跳过。**损坏**：包含侧 tree load 失败→硬错误 `LBR-REPO-002`（不静默截断）。`--objects-edge[-aggressive]` 复用 `compute_boundary_entries` 前沿作为 `-` 前缀 edge 提交；aggressive 与 edge 同义（git 的 aggressive thin-pack edge 扩展无 pack-objects 消费者，有意收窄）。`--count --objects` 把对象计入总数（与 `--left-right`/`--cherry-mark`/`--cherry` 同用时拒绝——对象无 side bucket，`execute_safe` 早期 `LBR-CLI-002`，带测试 `test_rev_list_count_objects_rejects_marked_modes`）。`--count` 仅在用户显式 `--boundary` 时计入边界提交；`--objects-edge` 的 `-` edge 标记不计入（git 对 `--objects-edge` 只计 commits+objects），带测试 `test_rev_list_count_objects_edge_excludes_edge_commits`。带集成测试 `test_rev_list_objects_lists_tree_and_blobs`（校验输出形态：commit 行无空格、根 tree `<oid> ` 尾随空格、blob `<oid> <path>`、去重；与 git 的 OID 逐字节一致性为开发期手工核对，测试不调用系统 git）、`_json_contract`、`_edge_marks_boundary`、`_excludes_unchanged_from_range`、`_pathspec_prunes_walk`、`_skips_gitlinks`（crafted Commit-mode 条目）、`_errors_on_corrupt_subtree`（crafted 缺失子 tree）、`_n1_does_not_suppress_parent_objects`（`-n1` 父提交是 filter-omitted 而非 excluded，不抑制其对象）、`test_rev_list_count_objects_includes_objects`。`RevListSelection` 新增 `excluded: HashSet<String>` 字段暴露显式排除闭包。 | 与 git `rev-list --objects` 格式一致（同 fixture 下 tree/blob OID 完全相同，含 range/pathspec 闭包）。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-30（PM-33 / #747）：在部分克隆上实现 `--missing=allow-promisor` 的 promisor 归因与无按需拉取语义：`unattributed_promisor_missing` 读取所有 `remote.<name>.promisor=true` 远端的 `refs/remotes/<name>/*` 提交并仅经 `load_local_object` 本地遍历可达对象，可到达的缺失对象按预期缺失跳过，不可到达的（本地新建缺失对象或已被 `remote prune` 移除的远端跟踪引用）以 `LBR-REPO-002` 失败；`collect_rev_list_objects` 同步改为严格本地 `load_local_object` 读取树对象，保证 `--missing=print` / `--missing=allow-promisor` 即使在 promisor 源可达时也不触发按需拉取。回归：`rev_list_missing_on_partial_clone_fixture`（AC1–AC8，`t5616#33`）。
- 2026-11-23（PM-03 / #747）：新增 `--missing=<error|allow-any|print|allow-promisor>`（`require_equals`，默认 `error`）；`--objects` 行以 `ClientStorage::exist_checked_many` 一次有界批量探测，存储错误按错误上报；`error`/`allow-promisor` 对任何缺失对象 `LBR-REPO-002`，`allow-any` 丢弃，`print` 丢弃并在全部普通行之后追加 `?<oid>`；树加载失败改为停止下探（缺失子树由探测标记），修掉缺失 blob 被当普通行静默输出的问题。回归：`rev_list_missing_actions_on_local_missing_objects`（AC1–AC4/AC6/AC7）、`rev_list_missing_print_reports_a_missing_subtree`（AC5）；`rev_list_test` 82/82。

## 2026-11-25（LG-23 / issues/478）

- `--no-walk` 升级为 `--no-walk[=sorted|unsorted]`（默认 sorted，unsorted 保留输入顺序）并新增 `--do-walk`；非法取值 `LBR-CLI-002`。`--objects-edge` 的 `-<oid>` 边界行改为位于提交行之前（对齐 Git t6000）。
- `--disk-usage` 改为统计所选对象的存储大小：松散对象取压缩文件 `metadata.len()`，包内对象取 pack 条目大小（通过 idx 偏移表，不解压），`--objects` 时把 tree/blob 纳入；`human`（默认）/`raw` 输出，非法格式 `LBR-CLI-002`。对象存储压缩策略与 Git 不同的仓库可能得到不同字节数（记录为存储格式差异，不改变遍历/统计口径）。
- 回归：`test_rev_list_no_walk_matrix`、`test_rev_list_disk_usage_matrix`、`test_rev_list_objects_edge_order`；`command_test` rev-list 87/87、`--lib command::rev_list` 19/19、`compat_ledger_schema`/`compat_version_surface_sync` 45/45。

## 2026-12-01（RL-01 / issues/538）

- 计数类选项取值文法与诊断（ADR-RL-03）：`max_count`（`-n`/`--max-count`/`-<n>`）、`skip`、`min_parents`、`max_parents` 改为 `allow_hyphen_values` + `ArgAction::Append` 的原始字符串向量，在 `execute_safe` 遍历前经 `rev_list_filter::parse_rev_list_count`（`strtol_i` 规则：前导 C 空白、可选 `+`/`-`、全十进制数字、无尾随字符、`i32` 范围）逐次校验并取末者归一化（负上限不限、负 `--skip`/`--min-parents` 为 `0`，JSON 仍输出归一化数值），非法值报 U 型 `'<v>': not an integer`（`LBR-CLI-002`，退出 129）。
- 新增 `src/command/rev_list_input.rs::option_value_span`（按 clap 子命令元数据识别分离取值与短选项簇如 `-in -1`）与 `src/cli.rs::rewrite_rev_list_count_args`（仅在 `rev-list` 的 `--` 之前把 `-<digit>...` 改写为 `--max-count=<tail>`，跳过分离选项值与短选项簇值）。
- 回归：`command_test::command::rev_list_test::rl538::rl01_*`（111 门，含 14 组 U 型 98 拒绝门 + 13 成功门）、`--lib command::rev_list::tests::rl01_*`（4 单元门）、`--lib cli::tests::rl01_*`（3 单元门）。

## 2026-12-01（RL-19 & RL-02 / issues/538）

- RL-19（`--disk-usage=<非法值>` 诊断与前置校验，ADR-RL-03）：在 `src/command/rev_list.rs` 新增 `validate_disk_usage_format`，于 `execute_safe` 进入 `resolve_rev_list` 前校验 `--disk-usage=<format>`；保持 `human`/`raw` 现有行为（计量口径归 LG-23），非法值以 U 型 `invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'`（`LBR-CLI-002`，退出 129）失败。回归：`rl538::rl19_*`（9 门）、`--lib command::rev_list::tests::rl19_validate_disk_usage_value`（1 单元门）、`test_rev_list_disk_usage_matrix`。
- RL-02（`--object-names`/`--no-object-names`，ADR-RL-04）：在 `RevListArgs` 新增双向 `overrides_with_all` 开关，末者生效；在 `src/command/rev_list_output.rs` 新增 `format_rev_list_object` 控制人读 `--objects` 行的 `<path>` 与分隔空格，`RevListOutput.no_object_names` 标 `#[serde(skip)]` 保持 JSON `objects[].path` 不变；作为纯输出开关不加入日期优先 walker 的 `disallowed` 列表。回归：`rl538::rl02_*`（7 门）、`--lib command::rev_list::tests::rl02_render_object_without_name`（1 单元门）。
- RL-03（`--header` 原始提交块，ADR-RL-04）：在 `RevListArgs` 新增 `--header`（纯输出旗标，不入日期优先 walker 的 `disallowed`），`RevListOutput.header` 标 `#[serde(skip)]` 保持 `--json` 不变；`src/command/rev_list_output.rs` 通过 `write_rev_list_header_output` / `write_commit_header_block` / `indent_commit_message_bytes` 逐提交流式读取原始提交字节并写出 `<commit-line>\n<raw-header>\n[\n<4-space-indented-msg>]\0`（不在内存中缓存全部原始提交体），对象行紧接 NUL 之后。回归：`rl538::rl03_*`（8 门）、`--lib command::rev_list::tests::rl03_indent_message`（1 单元门）。
- RL-04（`-z` NUL 成帧与不兼容组合，ADR-RL-04）：在 `RevListArgs` 新增 `-z`（纯输出旗标，不入 `disallowed`），`RevListOutput.nul_terminated` 标 `#[serde(skip)]` 保持 `--json` 不变；在 `execute_safe` 遍历前经 `validate_nul_terminated_combinations` 以 U 型 `-z option used with unsupported option`（`LBR-CLI-002`，退出 129）拒绝与 `--timestamp`/`--header`/`--disk-usage`/`--objects-edge`/`--objects-edge-aggressive`/`--left-right`/`--cherry-mark`/`--cherry` 的组合；`src/command/rev_list_output.rs` 通过 `write_rev_list_nul_output` 与 `format_rev_list_object_nul` 流式写出 NUL 成帧记录（对象 `<oid>\0path=<path>\0`、根 tree/无对象名 `<oid>\0`、边界 `<oid>[ <parents|children>]\0boundary=yes\0`，`--count` 仍 `\n` 结束）。回归：`rl538::rl04_*`（64 门）、`--lib command::rev_list::tests::rl04_*`（2 单元门）。
- RL-05（位置参数的修订/路径消歧，ADR-RL-05）：在 `src/command/rev_list_spec.rs` 新增唯一分类函数 `classify_rev_list_items` 与 `check_worktree_path_exists`（相对 cwd 的 `symlink_metadata`，`NotFound`/`NotADirectory` 判不存在，其它错误 fail-closed 为 I 型 `LBR-IO-001`/128，debug 构建支持 `LIBRA_TEST=1` + `LIBRA_TEST_REV_LIST_FAIL_STAT` 故障注入）。无 `--` 时字面量 `..` 优先判为父目录路径；`^<x>` 与 `--` 前坏修订报 T 型 `bad revision`；未知/歧义/路径缺失报三类 Th 型诊断与提示；隐式路径后的非全局选项报 U 型 `option '<raw>' must come before non-option arguments`（`--json`/`--machine` 等全局参数放行）；合并后的 `effective_pathspecs` 统一传入 commit 过滤、`--objects` 剪枝与 JSON `pathspecs[]`，非空时关闭日期优先 walker。回归：`rl538::rl05_*`（97 门）、`test_rev_list_invalid_target_returns_cli_error_code`、`--lib command::rev_list::tests::rl05_classify_rest_are_paths`（1 单元门）。

## 2026-12-02（RL-06 & RL-07 / issues/538）

- RL-06（有序修订输入与 `--not`，ADR-RL-06）：在 `src/command/rev_list_input.rs` 建立唯一扫描函数 `scan_rev_list_inputs(args: &[OsString], cmd: &clap::Command) -> Vec<RevListInputItem>`（复用 `option_value_span`，逐字符解析短选项簇并在首个 `--` 处输出 `DashDash` 截止）；`src/cli.rs` 在 `Cli::try_parse_from` 成功后把 `rev-list` 之后的 argv 词扫描写入 `RevListArgs.scanned_inputs`（`#[clap(skip)]`），`--all` 升级为 `ArgAction::Count` 以允许 `--all --not --all`，若扫描出的位置参数个数与 clap `args.specs.len()` 不一致则以 `LBR-INTERNAL-001` fail-closed；`classify_rev_list_items` 统一消费 `RevListInputItem`；`evaluate_ordered_rev_list_inputs` 与 `resolve_revision_selection` 按 argv 顺序维护 `--not` 翻转状态，对 `x`、`^x`、`a..b`、`a...b` 端点及合并基施加极性翻转并记录 `bottoms`（供 RL-15/RL-16 使用），`--not` 保持在日期优先 walker 的 `disallowed` 列表中。回归：`rl538::rl06_*`（10 门）、`--lib command::rev_list::tests::rl06_*`（6 单元门）。
- RL-07（ref 集合伪选项与 `--exclude`，ADR-RL-06）：在 `RevListArgs` 新增 `--branches[=<PATTERN>]`、`--tags[=<PATTERN>]`、`--remotes[=<PATTERN>]`（均 `num_args = 0..=1, require_equals = true, default_missing_value = "", ArgAction::Append`）、`--glob=<GLOB_PATTERN>` 与 `--exclude=<GLOB_PATTERN>`（`ArgAction::Append`，全部加入日期优先 walker `disallowed`）；在 `src/command/rev_list_input.rs` 新增私有迭代式 `wildmatch`（flags=0，`*` 可跨 `/`）与 `normalize_short_ref_glob` / `normalize_full_ref_glob`（无通配符时补 `/*`，`--glob` 不以 `refs/` 开头时补 `refs/`）；在 `src/command/rev_list.rs` 通过 `RevListRefInventory` 懒加载并按两种名字口径（`--all`/`--glob` 用完整名含 `HEAD`；`--branches`/`--tags`/`--remotes` 用去掉前缀的短名）执行累积 `--exclude` 并在每个 ref 伪选项消费后清空。回归：`rl538::rl07_*`（16 门）、`--lib command::rev_list::tests::rl07_*`（3 单元门）。

## 2026-12-03（RL-08..RL-14 / issues/538）

- RL-08（`--exclude-hidden=<fetch|receive|uploadpack>`，ADR-RL-06）：在 `crates/libra-core/src/internal/config.rs` 新增严格 fail-closed 多值级联读取 `read_cascaded_config_values_fail_closed`（`system -> global -> local`，SQLite/Redb 成对分发，Git 大小写无关 section/key 匹配，库存在但不可读或 schema 较新时均返回带作用域错误、绝不静默跳过）；在 `src/command/rev_list_input.rs` 新增 `ExcludeHidden` 与 `ref_is_hidden`（`!` 取消、`^` 前缀、去尾 `/`、`/` 分量边界、逆序末条生效）；在 `src/command/rev_list.rs` 于任何 ref 枚举与对象读取前经 `validate_and_load_exclude_hidden` 校验 section、重复与 `--branches`/`--tags`/`--remotes` 互斥并加载 `transfer.hideRefs` + `<section>.hideRefs` 规则。
- RL-09（非提交起点与 Git pending 对象顺序，ADR-RL-07）：将对象遍历收敛到新模块 `src/command/rev_list_objects.rs`（迭代式有界遍历，深度/条目上限与活动祖先环检测），`rev_list_spec.rs` 支持 tree/blob/tag 正向与负向（`^<tree>`/`^<blob>`/`^<tag>`）端点及 tag 链逐层入队（以存储 `tag_name` 输出）；`--objects` 按「全部提交 -> 命令行非提交对象 -> 提交树」输出，无 `--objects` 时非提交起点输出为空。
- RL-10（`--indexed-objects`，ADR-RL-07）：在 `crates/libra-core/src/internal/tree_plumbing.rs` 新增只读 `compute_tree_ids_from_index`（共用 `build_tree_object`，不写对象库，标记含冲突 stage 1..=3 或 `intent_to_add` 后代的目录为不洁）；`rev_list_spec.rs::queue_indexed_objects` 按 `(path, stage)` 顺序加入全部 index blob（跳过 gitlink），并以迭代式有界 `head_tree_closure` 结合批量 `exist_checked_many` 仅纳入属于 `HEAD` 树闭包且存在于对象库的洁净子树（避免 Operation Log v2 在 `libra add` 时写入的未提交 index 快照树泄漏），支持 `--not` 翻转。
- RL-11（`--in-commit-order`，ADR-RL-07）：`rev_list_objects::collect_rev_list_events` 支持按提交交织输出事件流（首个提交后排空 pending 对象，每个提交后立即遍历其树），`rev_list.rs` 在 `--reverse` 下先反转提交再遍历对象，`rev_list_output.rs` 在 plain/`--header`/`-z` 下统一按事件流成帧渲染。
- RL-12（`--filter=<spec>`、`--no-filter`、`--filter-provided-objects`，ADR-RL-08）：新增 `src/command/rev_list_filter_spec.rs` 承载唯一文法解析与谓词判定（`blob:none`、`blob:limit=<n>[kmg]` 防溢出 `u64`、`tree:<depth>`、`object:type=<commit|tag|tree|blob>`、`combine:<a>+<b>` URL 解码与递归深度上限，可重复取交，`--no-filter` 清空，`sparse:oid=` 显式 X 型 `LBR-UNSUPPORTED-001` 拒绝）；`rev_list_objects.rs` 实现可撤销 `not_user_given` 对象级标记、用户给出树不计深度、`tree:<depth>` 更浅深度重展开与按需缓存 blob 解码大小查询。
- RL-13（cherry 等价判定按 pathspec 限定，ADR-RL-09）：`rev_list_cherry.rs` 新增 `patch_signature_from_blobs` 与 `filter_blobs_by_pathspecs`，在存在有效 pathspec 时将 `--cherry-pick`/`--cherry-mark`/`--cherry` 的 patch-id 签名限定于 pathspec 下的变更。
- RL-14（`--cherry-mark --left-right` 标记渲染，ADR-RL-09）：`rev_list_output.rs` 抽出 `commit_prefix_marker`，在 `--cherry-mark`/`--cherry` 与 `--left-right` 同用时对等价提交输出 `=`、对非等价提交按侧输出 `<`/`>`（无 `--left-right` 时维持 `+`/`=`）。
- RL-15（`--full-history` 选择与父提交改写，ADR-RL-10）：`rev_list_filter.rs` 新增共享 `&mut ObjectWalkBudget` + `ObjectWalkSource` + `collect_tree_entries_bounded(..., true, ...)`（保留 `TreeItemMode` 与 `ObjectHash`）+ `ShallowSet::parents_for_walk` 的 `relevant_commit`/`one_relevant_parent`/`rewrite_parent_one`/`rewrite_commit_parents`/`filter_commits_full_history`；仅 `--parents` 开启改写（`--boundary` 不单独开启改写），`--children`/`--first-parent` 组合加 pathspec 以 X 型 `LBR-UNSUPPORTED-001` 拒绝；`compute_boundary_entries_with_parents_and_budget` 与 `RevListEntry.parents` 使用改写父列表。
- RL-16（`--ancestry-path[=<commit>]`，ADR-RL-11）：`rev_list_spec.rs` 新增有界 `resolve_ancestry_path_anchor`（经 `resolve_object_spec_bounded_with_limits_typed` + `peel_object_endpoint_with_budget` + `ObjectWalkBudget`）与 `filter_commits_by_ancestry_path`（仅用 `ShallowSet::parents_for_walk` 对遍历结果做双向前向传播：锚点后代、锚点本身与锚点遍历内祖先，取并集）；裸 `--ancestry-path` 使用内部哨兵 `"\0"` 区分 `--ancestry-path=` 空串；被剪除提交计入 `selection.excluded` 并在存在 pathspec 时自动复用 RL-15 `filter_commits_full_history`。
- RL-17（`--use-bitmap-index`，ADR-RL-11）：`RevListArgs::use_bitmap_index` 作为无操作接受（不入日期优先 walker `disallowed`），并加入 `validate_nul_terminated_combinations` 在 `-z` 下以 U 型 `-z option used with unsupported option` 拒绝。
- RL-20（`--unpacked` 显式不支持，ADR-RL-11）：`RevListArgs::unpacked` 在 `execute_safe` 入口经 `classify_unsupported_options` 以 X 型 `option '--unpacked' is not supported by libra rev-list`（`LBR-UNSUPPORTED-001`）拒绝，并在命令页新增「Unsupported Git Options」/「不支持的 Git 选项」汇总节。
## Wave AF（2026-12-07，`PLM-03` / `#538` 收口）

- 关闭 `DEFER-RL-01..06/08` 与 `RL-18`：交付 `--missing=print-info`、`--unpacked`、`--filter=sparse:oid=<blob>`、`--filter-print-omitted`、`t6102` 类型诊断、`--disk-usage[=human]`、`--use-bitmap-index`、`--stdin`、`--topo-order`、`--graph`、`--pretty`/`--format`/`--oneline`、`--no-commit-header`、`--end-of-options`、默认 TREESAME pathspec 简化及双后端 `--exclude-hidden`/`refs/hidden/*`/`refs/namespaces/*`。

## Wave AG（2026-12-08，`GAW-05` / `#670`）

- 对非提交父对象输出 Git 对齐的 `"not a commit"` 诊断（`TC-3498` / `t6102#8`）。
