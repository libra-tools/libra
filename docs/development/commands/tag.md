# `libra tag` 开发设计

## 命令实现目标

`libra tag` 的目标是创建、列出、过滤、删除、签名和验证标签。实现需要支持 force、`-n` 展示、annotated tag message（经 `-a`/`-m`/`-F`）、`--points-at` 过滤、轻量标签路径，以及 vault-PGP 的 `-s`/`--sign`（`--no-sign` 撤销）与 `-v`/`--verify`；`-a`/`--annotate` 与 `-e`/`--edit` 编辑器消息录入已支持，尚未公开的是 Git GPG 互操作。

## 对比 Git 与兼容性

- 兼容级别：`partial`。轻量标签、message-based annotated tags（经 `-a`/`-m`/`-F`）、`-a`/`--annotate`（与 `-m`/`-F`/`-e` 组合时创建附注 tag；单独使用时打开编辑器，清理后为空则中止且不写 ref；与 `-d`/`-l`/`-v` 组合为用法错误 129）、`-F`/`--file`（从文件或 stdin 读取 annotated 消息）、force/delete/list/`-n`、`--points-at <object>`、`--contains <commit>`/`--no-contains <commit>`、列表模式下的 `<pattern>` glob 过滤（`tag -l 'v1.*'`）、`-s`/`--sign`（vault-PGP 签名）、`--no-sign`（撤销先前的 `-s`/`--sign`，命令行最后出现者生效；标签默认不签名，故单独使用时为 no-op）、`-v`/`--verify`（vault-PGP 验签）、`--merged <commit>`/`--no-merged <commit>`、`--sort=<key>`、`--column[=<options>]`（逗号/空格分隔，混合 `always`/`auto`/`never` + `column`/`row`（填充顺序）+ `dense`/`nodense`（列宽），默认 column-major+nodense，宽度取 `COLUMNS` 或 80，与 `-n` 互斥；列数与布局与 `git tag --column` 字节一致）、`-e`/`--edit`（打开编辑器撰写/编辑附注消息，注释行剥离，结果为空则中止）已支持；Git GPG 互操作尚未公开。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/tag.rs`。参数/子命令类型包括：`TagArgs`；输出、错误或状态类型包括：`TagOutput`、`TagListEntry`、`TagError`（crate-private 错误枚举）；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；创建路径在给出 `<commit>` 时先经 `resolve_tag_target` 解析目标，再经 `tag::create_with_target` 写入轻量 ref 或附注 / 签名标签对象（见「显式目标」）；未给 `<commit>` 时 `tag::create`（即 `create_with_target(.., None)`）解析 HEAD 提交；引用路径会读取或更新 SQLite refs（创建/删除标签 ref，不写 reflog，不解析 remote/网络）；数据库路径会通过 SeaORM/SQLite 持久化标签引用。

### 只读查询与 operation 分类（ADR-BRL-01 / #574 BRL-02 / #533 TG-05）

- `tag_is_read_only_query` 与 `run_tag` 共用 `tag_is_list_mode`：`verify` 或列表模式为 `MutationClass::ReadOnly`。
- 按 `issues/533` TG-05（ADR-TG-04），`tag_requests_list` 仅包含 `-l`、`-n` 与五个过滤旗标（`--points-at`、`--contains`、`--no-contains`、`--merged`、`--no-merged`）；`--sort`、`--column`、`--no-column` 不再隐含列表模式（因此 `tag --sort=refname v1` / `tag --column v1` / `tag --no-column v1` 为创建模式且非只读，无位置参数时仍进入列表）。
- `tag_is_list_mode` 在 `-d`/`-v` 激活时恒为 `false`；`validate_list_only_options` 在 `validate_cli_args` 与 `run_tag` 共用预检中按 Git 顺序（`-n`、`--contains`、`--no-contains`、`--points-at`、`--merged`、`--no-merged`）拒绝列表专用选项与 `-d`/`-v` 的组合（`TagError::ListOnlyOption`，`LBR-CLI-002`，129）；`--sort` 键亦在预检中对所有模式先于写入校验。
- `cli.rs` 只调用 `tag_is_read_only_query`；`command_scope` 仍为 `Repository`。

### 显式目标（issues/498 TT-02）

- 参数：位置参数已统一为 `TagArgs.args: Vec<String>`（`value_name = "ARGS"`，`issues/533` TG-02 / ADR-TG-04），提供私有访问函数 `create_name()`/`create_target()`/`patterns()`/`names()`；`-l`/`--list` 改为可重复（`ArgAction::Count`）。列表模式下全部位置参数均作为 glob pattern（取并集）；创建模式超过两个位置参数时报 `TagError::TooManyArguments` → `fatal: too many arguments`（`LBR-CLI-002`，129，无提示；Git 为 128）。
- 用法校验：`validate_target_create_only` 在 `validate_cli_args`（仓库预检之前）与 `run_tag`（程序化入口）中各调用一次：`-d` 与 `-v` 接受零个或多个标签名（TG-06 / TG-07）；创建模式超过两个位置参数报 `TagError::TooManyArguments`；列表模式放行任意多个 pattern。`tag_is_read_only_query` 不变：带目标的创建仍是 mutation。
- 解析：`resolve_tag_target` 依次调用 `util::resolve_object_spec_typed`（不 peel，支持全部 resolver 语法）、`util::require_object_exists_typed`（完整长度 id 也必须存在）、`util::peel_to_non_tag_typed`（校验标签链完整无环）并取直接对象的类型返回 `tag::TagTarget { id, kind }`。自 `RBT-13`（#1020，Wave AA，取代 `ADR-TT-01`/`ADR-PM-05`/`DEFER-PM-04`）起，允许对 commit、tree、blob 以及指向 tree/blob 的标签创建轻量、附注与签名标签（附注/签名对象头写入 `type blob`/`type tree`/`type tag`，标签 reflog 记录 Git 风格 `tagging <7-hex> (blob/tree object)`）；损坏或成环标签链继续 fail-closed。
- 错误映射（ADR-TT-02）：`InvalidReference`（名字不存在、短 id 歧义、完整 id 不存在）→ `TagError::InvalidTarget` → `Failed to resolve '<x>' as a valid ref.`（`LBR-CLI-003`，129；Git 为 128）；`HeadUnborn`（`HEAD`、`@`、`HEAD~1` 等经未诞生的 HEAD）→ 复用 `TagError::HeadUnborn`（`LBR-REPO-003`，128）；`ReadFailure` → `TagError::TargetReadFailed` → `failed to resolve '<x>': the object store could not be read`（`LBR-IO-001`，128）；`CorruptReference`（含标签目标缺失；peel 阶段的 `InvalidReference`——对象在存在性检查之后缺失——也按损坏处理）→ `TagError::TargetCorrupt` → `failed to resolve '<x>': its object graph is corrupt or incomplete`（`LBR-REPO-002`，128）。文案为固定文本，不拼接底层存储错误（可能含本地对象路径），细节只经 `tracing` 记录。
- 顺序：`run_tag` 在删除分支之后、`resolve_tag_message`（`-F` 读文件）与编辑器之前解析目标，因此无效目标不读消息文件、不打开编辑器，也不写任何标签 ref 或标签对象（Operation v2 仍按既有契约记录失败的操作与工作区快照对象）。
- 写入：`tag::create_with_target(name, message, force, sign, Some(target))` 不读取 HEAD（未诞生分支上也可打标签）；轻量标签的 ref 值为 `target.id`；附注 / 签名标签对象的 `object` / `type` 为 `target.id` / `target.kind`，签名载荷用同一对值，`tag -v` 按落库字段重建载荷，因而签名覆盖的正是落库的对象头。
- 测试 failpoint：同时设置 `LIBRA_TEST=1` 与 `LIBRA_TEST_TAG_FAIL_TARGET_READ=1` 时，`resolve_tag_target` 在调用 resolver 之前得到 `CommitBaseError::ReadFailure`；`tag_target_read_failpoint` 只编译进 debug 构建（release 构建为恒返回 `false` 的同名实现）。
- 回归：`tests/command/tag_test.rs` 的 `tag_target_*`（F2 夹具：`main` / `side` 分叉、附注 `ann`、前缀同为 `5978` 的两个 blob、原始 tag 对象 `X_tree` / `X_broken`；GC-TT-02 的「tag 写入快照」= `show-ref --tags` 的 ref 名 → 对象 id 全集 + `cat-file --batch-check --batch-all-objects` 中的 tag 对象）。

### 成功 nested tag 的 advice（Issue #1279 / `I1279-01`）

- 状态保留：`resolve_tag_target` 仍负责直接对象类型与标签链校验。创建路径在 `target.kind == ObjectType::Tag` 时从 `create_target()` 保留用户原始 spec，并经 `run_create_tag` 传入 `TagOutput::Create` 的 `#[serde(skip_serializing)] nested_target`；该内部字段不进入 JSON schema。
- 成功渲染门：`execute_safe` 只在创建成功后调用 `render_tag_output`，其 JSON/quiet early return 保持不变。human Create 分支只有在 `tag_type == "annotated"` 且存在 `nested_target` 时发提示，因此 lightweight nested、非 tag、`target^{}` peeled 目标和任何失败创建均静默；既有 stdout 成功确认不变。
- 配置：`nested_tag_advice_config` 复用 `read_cascaded_config_value_strict(CurrentRepo, "advice.nestedTag")` 和 `parse_git_config_bool`。未设置时默认 enabled 且显示 Disable 行；显式 true enabled 但省略 Disable 行；false 静默；`-c` 经既有级联覆盖持久配置。成功后的配置读取/普通解析失败采用默认开启的容错路径，不把已写入的 tag 反转为失败命令。
- 参考字节：安装版 Git 2.52.0.windows.1 的默认提示为四行说明加 Disable 行；命令行是 `hint: ` + ASCII tab + `git tag -f <name> <original-target>^{}`，Disable 行使用 `git config set advice.nestedTag false`，不含 `--global`。所有提示走 stderr。
- 回归：`tests/command/tag_test.rs` 的 `tag_nested_advice_*` 覆盖默认精确字节、persistent/`-c` true/false、双向覆盖、非 tag/peeled/lightweight、JSON/quiet 和 duplicate 失败无成功提示；验证命令与主代理验收边界见 `docs/development/plan/issues/1279.md`。

### 列表过滤器的标签链 peel（issues/498 TT-05）

- `collect_tags` 将 `--points-at` 与四个提交可达性过滤器（`--contains`/`--no-contains`/`--merged`/`--no-merged`）解耦；不带过滤器的列表（含 `-n`、pattern、`--sort`、`--column`）不做深 peel，输出与读取次数不变。
- `--points-at`（`issues/533` TG-01 / ADR-TG-03）：`TagArgs.points_at: Vec<String>`（`ArgAction::Append`、`num_args = 0..=1`、`default_missing_value = "HEAD"`、`allow_hyphen_values = true`），可重复给出（取并集）、省略值即 `HEAD`。`resolve_points_at_set` 经 `util::resolve_object_spec_typed` + `util::require_object_exists_typed` 解析且**不 peel**（接受 commit/tag/tree/blob 对象）；非法对象报 `TagError::MalformedPointsAt`（`error: malformed object name '<x>'`，`LBR-CLI-003`/129，无提示），歧义前缀透传 `util::ambiguous_short_oid_error`，`LIBRA_TEST_TAG_FAIL_TARGET_READ=1` 同样覆盖该解析点。`tag_points_at_matches` 对轻量标签直接比对 ref 值（commit/tree/blob 均可匹配），对附注标签经 `util::peel_chain_typed`（`crates/libra-core/src/utils/util.rs` 新增，复用 `peel_object_to_type_typed` 同一循环与环检测，`peel_to_non_tag_typed` 改为取其末项）返回从外层到首个非 tag 对象的完整对象链，链上任一对象命中目标集合即匹配，不再受「链终点须为提交」的限制。
- `tag_filter_commit`（仅用于 `--contains`/`--no-contains`/`--merged`/`--no-merged`）：ref 直接指向 commit 时取该 commit；直接指向 tree / blob 时返回 `None`（不参与可达性过滤）；指向 tag 对象时调用 `util::peel_to_non_tag_typed`。这四个过滤器继续经 `resolve_points_at_object` 产生既有 `TagError::InvalidPointsAtObject`（`fatal: not a valid object name: '<x>'`，`LBR-CLI-003`/129，带提示）。链断裂时 Libra fail closed（`TagChainBroken` / `TagChainRead`），而 Git 对四个可达性过滤器静默跳过该标签，属有意差异。
- 链断裂（中间对象缺失）或环 fail closed：`TagError::TagChainBroken` → `fatal: tag '<name>' cannot be peeled to a commit: its tag chain is broken`（`LBR-REPO-002`，exit 128，hint `run 'libra fsck' to inspect missing objects.`）；读失败：`TagError::TagChainRead` → `fatal: failed to read the tag chain of '<name>'`（`LBR-IO-001`，exit 128，hint `check that the repository is readable and retry.`）。stdout 不输出部分列表。文案为固定文本，不拼接底层存储错误（可能含本地对象路径）；底层细节只经 `tracing::warn!` 记入日志。
- 测试 failpoint：同时设置 `LIBRA_TEST=1` 与 `LIBRA_TEST_TAG_FAIL_CHAIN_READ=<tag 名>` 时，只有名字等于该值、且 ref 指向 tag 对象的那个标签在调用包装之前得到 `CommitBaseError::ReadFailure`，其余标签照常处理（报错的标签与迭代顺序无关）。`tag_chain_read_failpoint` 只编译进 debug 构建（`#[cfg(debug_assertions)]`；release 构建为恒返回 `false` 的同名实现），release 二进制没有该路径。
- 回归：`tests/command/tag_test.rs` 的 `tag_filter_*` / `tag_list_without_filters_*`（F5 夹具：`old`、`lw`、`ann`、嵌套 `outer`、终点为 tree / blob 的 `atree` / `ablob` / `ttree` / `tblob`，F5′ 为断链变体）与 `src/utils/util.rs` 的 `peel_to_non_tag_typed_*`。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/tag.rs"]
    B --> C["参数模型<br/>TagArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Blob / Commit / Tree / Branch"]
    D --> F["输出与错误<br/>TagOutput / TagListEntry / TagError"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Blob`（标签指向的 blob 对象，列表展示时读取其 ID）；`Commit`（标签指向的提交对象及提交消息载荷）；`Tree`（标签指向的目录树对象）；`Branch` / branch store（`branch::BranchStoreError`：解析 HEAD 提交时的错误来源）；SeaORM / `.libra/libra.db`（`DbErr`：读写 refs 等 SQLite 表的错误来源）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：tag 仅写入对象库（附注标签对象）和 SQLite refs（标签引用），不触及索引、reflog、D1、工作树或远端；写入前必须先完成参数校验（如删除/创建前的 name 校验），再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2025-10-02 `3879a44a`（`feat: add argument -f/--force for tag command`）：基础实现节点：add argument -f/--force for tag command；当前实现的主要轮廓可追溯到该提交。
- 2026-06-07 `8fecc10d`（`feat(tag): add -a/--annotate flag requiring a message (v0.17.1409)`）：历史资料中曾记录 `-a/--annotate`，中间版本撤回；HF-11（issues/477）按 ADR-HF-11 重新公开该 flag（与 `-m`/`-F`/`-e` 组合创建附注 tag，单独使用走编辑器）。
- 2026-06-06 `58b0cc16`（`feat(tag): add --points-at list filter (v0.17.1406)`）：新增 `--points-at <object>`（字段 `points_at`），列表模式下按 peel-to-commit 过滤标签；不可解析对象映射为 `LBR-CLI-003`（exit 129）。该提交曾在一次 reconcile 中从工作树丢失，已于 2026-06-18 依据原提交 diff 恢复（含单元测试、端到端测试与文档）。
- 2026-05-18 `b534c401`（`fix(commit,stash,index-pack,tag): restore Issues URL on internal-invariant paths`）：实现修正：restore Issues URL on internal-invariant paths；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-05-16 `fff9cbb0`（`test(tag): pin Display for 5 static-message TagError variants (v0.17.292)`）：测试契约：pin Display for 5 static-message TagError variants (v0.17.292)；相关行为已有回归守卫，后续变更需要继续满足。
- 2026-07-11（plan-20260708 P1-05d，sort 片）：`tag.sort` 配置默认接入严格 local→global→system 级联（`configured_tag_sort`，`--sort` 优先）。配置在 list 模式判定之后解析，因而配置的排序不会把 `libra tag <name>`（创建）翻成列表。两者皆未设置时列表按 `refname` 升序（Git 默认；此前为 DB 插入序）。无效配置值 → `TagError::InvalidSortConfig`（`LBR-CLI-002`），读取失败 → `SortConfigRead`（`LBR-IO-001`），均在输出前。`creatordate` 仍为对象哈希近似（与 `--sort` 相同，文档已注明）。已记录收窄：重复配置值只应用胜出 scope 的最后一个（Git 叠成多键排序）。回归：`compat_config_defaults_semantics` 的 `tag_sort_config_orders_list_without_forcing_list_mode`（含多值 last-wins）、`sort_config_read_failure_is_io_error_before_listing`（不可读 global 库 → LBR-IO-001 点名键）。
- 2026-10-02（issues/498 TT-05，v0.30.22）：`--points-at` / `--contains` / `--no-contains` / `--merged` / `--no-merged` 沿整条标签链 peel（新增 `util::peel_to_non_tag_typed`，删除只 peel 一层的 `tag_peeled_commit`），终点为 tree / blob 的标签被排除，断链 / 环 / 读失败 fail closed（`LBR-REPO-002` / `LBR-IO-001`）；新增 debug-only 测试 failpoint `LIBRA_TEST_TAG_FAIL_CHAIN_READ`。
- 2026-10-02（issues/498 TT-02，v0.30.23）：`libra tag <name> <commit>` 在显式目标上创建轻量 / 附注 / 签名 / 嵌套标签（`TagArgs.target`、`resolve_tag_target`、`tag::create_with_target`），目标不 peel、tree / blob 目标被拒，失败契约 E1–E5 与零写入顺序见「显式目标」；新增 debug-only 测试 failpoint `LIBRA_TEST_TAG_FAIL_TARGET_READ`。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`RBT-01`/`CSN-04`）：新增 SQLite/Redb 原子 `refs/tags/*` D/F 冲突守卫、失败保留 `TAG_EDITMSG`、迭代 DFS 祖先环检测、外部 GPG/SSH 签验、`%(tag)`/`%(trailers[:opts])` 与 `i18n` 编码支持。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/tag.md`。
- Synopsis：`libra tag [OPTIONS] [-l | -d | -f] [-a] [-m <MESSAGE> | -F <FILE>] [-e] [-n <N_LINES>] [--points-at <object>] [--contains <commit>] [--no-contains <commit>] [--merged <commit>] [--no-merged <commit>] [--sort <key>] [--column[=<mode>]] [--no-column] [NAME] [COMMIT]`。
- 公开参数/子命令包括：`-l, --list`、`-d, --delete`、`-a, --annotate`、`-m, --message <MESSAGE>`、`-F, --file <FILE>`、`-f, --force`、`-n, --n-lines <N_LINES>`、`--points-at <object>`、`--contains <commit>`、`--no-contains <commit>`、`--merged <commit>`、`--no-merged <commit>`、`--sort <key>`、`--column[=<options>]`（逗号/空格分隔：`always`/`auto`/`never` + `column`/`row` + `dense`/`nodense`，缺省 `always`+column-major+nodense，与 `-n` 互斥，未知选项报 `LBR-CLI-002`）、`--no-column`（等价于 `--column=never`，经 clap `overrides_with` 与 `--column` 互为最后一个生效；`column` 字段读出 last-wins 结果，`no_column` 不直接读取；标签默认每行一个，故单独使用为 no-op）、`-s, --sign`、`--no-sign`（经 clap `overrides_with` 与 `--sign` 互为最后一个生效；`sign` 字段读出 last-wins 结果，`no_sign` 不直接读取）、`-v, --verify`、`[NAME]`（创建时为标签名；列表模式下作为 fnmatch glob 过滤模式，如 `tag -l 'v1.*'`，`*`/`?`/`[...]` 经 `compile_tag_glob` 锚定匹配标签名）、`[COMMIT]`（创建时新标签指向的对象，默认 HEAD；只在创建时有效，见「显式目标」）。
- `-F, --file <FILE>`（与 `-m` 互斥）：从文件读取 annotated 标签消息（`-` 表示从 stdin 读取），由 `resolve_tag_message` 解析，提供后即创建 annotated 标签。读文件失败报 `TagError::MessageFileRead`→`LBR-IO-001`（`IoReadFailed`）。签名（`-s`）当前仍要求 `-m`（因此与 `-F` 不组合）。
- `-a/--annotate 创建附注 tag`：与 `-m`/`-F`/`-e` 组合时走既有附注创建路径；单独使用时等价于 `-e`（打开编辑器，清理后为空则 `EmptyEditedMessage`、不写 ref）。与 `-d`/`-l`/`-v` 等非创建模式组合为用法错误 129（`MessageOptionRequiresCreate`）。不进入 clap `action` 组，以免挡住 `-a -f`。
- `-e, --edit`：打开编辑器撰写或编辑附注标签消息。编辑器缓冲以 `-m`/`-F` 的 base 消息（如有）加注释说明块预填，经 `editor::resolve_editor`（`GIT_EDITOR`→`core.editor`→`VISUAL`→`EDITOR`，无配置且有 TTY 时回退 `vi`，否则报 `TagError::NoEditor`→exit 128）→`editor::edit_message`（落 `TAG_EDITMSG`）打开。保存后用 `clean_tag_message`（`git stripspace` 语义：剥离整行注释、去行尾空白、折叠空行）清理；为空则报 `TagError::EmptyEditedMessage`→exit 128（`failure`+`RepoStateInvalid`，对齐 `commit` 空消息）。`-a` 单独使用走同一编辑器路径。
- `-s, --sign` 与 `-u, --local-user <key-id>`（`issues/533` TG-13 / ADR-TG-09）：`-s` 隐含附注标签（支持 `-m`、`-F` 以及无消息时走编辑器）；`-u <key-id>` 隐含 `-s`（`<key-id>` 为兼容接受后忽略，且即使同时出现 `--no-sign` 仍签名）。用 vault PGP 密钥对规范化的未签名标签内容（`object/type/tag/tagger/\n\n/message`）签名，并把 armored 签名块（`vault::signature_to_armored`）追加到标签消息后，对齐 Git 的 signed-tag 布局；tagger 仅构建一次以保证被签名字节与落库对象一致。不读取 `GNUPGHOME`、`user.signingkey`、`gpg.program`，无 unseal key 时报 `CreateTagError::VaultSign`→`TagError::VaultSign`。`-s`/`-u` 并入「仅创建可用」用法错误。
- `-v, --verify [<name>...]`：`run_verify_tags` 按命令行顺序逐个调用 `internal::tag::verify`（零个名字成功且无输出）。`internal::tag::verify` 在签名标记处切分标签消息、重建未签名内容、`vault::armored_to_signature_hex` 还原签名后调用 `vault::pgp_verify`（进程内验证本仓库允许列表公钥：活动 → 生成 → 历史；**吊销与过期按签名自身的创建时刻判定**——`signature_creation_time_secs` 取 hashed `SignatureCreationTime`（缺失回退 now），`key_revoked_at`/`subkey_revoked_at` 取吊销签名时刻，`revocation_applies`/`expiry_applies` 决定是否拒收）。好签名打印 `Good signature for tag '<name>'`；失败由 `classify_verify_failure` 映射（缺失 `tag '<n>' not found.` / `LBR-CLI-003`、未签名/非附注 `LBR-CLI-003`、坏签名 `LBR-CONFLICT-002`）并继续处理后续名字，有任一失败时按 P 型（`TagError::VerifyBatchFailure`，退出 1，`details.{verified,failed}`）收尾；成功 JSON 恒含 `tags` 数组并在单名字时保留 `name`/`good` 兼容窗口。
- `--contains <commit>` / `--no-contains <commit>`：仅保留（或排除）其 peeled commit 以 `<commit>` 为祖先的标签（即 tag “包含”该 commit），隐含 list 模式；peeled commit 沿整条标签链求得，终点为 tree / blob 的标签不参与（见「列表过滤器的标签链 peel」）；复用 `log::get_reachable_commits` 对每个 tag 的 peeled commit 做一次可达性遍历。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现 | 签名标签 | 原始对照：git tag -s / -u <key-id> <name>；当前说明：2026-12-01（issues/533 TG-13 / ADR-TG-09）：去掉 `-s` 的 `requires = "message"`，`-s` 隐含附注（支持 `-m`/`-F`/编辑器）；新增 `-u`/`--local-user <key-id>`（隐含 `-s`、接受并忽略 key id、即使在 `--no-sign` 之后仍签名）；`-s`/`-u` 并入「仅创建可用」错误消息。Libra 的签名为 vault-PKI，不读取 `GNUPGHOME`/`user.signingkey`/`gpg.program`，非 GPG 互通。回归：`tg13_*`（19 门）+ `gate_set`。 |
| ✅ 已实现 | 验证标签 | 原始对照：git tag -v <name>；当前说明：已实现 `-v/--verify`（`vault::pgp_verify` 经 libvault `pki/keys/verify`，重建未签名内容后验签）。Libra 验签为 vault-PKI，非 GPG 互通。 |
| ✅ 已实现 | 按包含提交过滤 | 原始对照：git tag --contains / --no-contains <commit>；当前说明：已实现（`TagArgs.contains`/`no_contains`，复用 `log::get_reachable_commits` 逐 tag 可达性过滤，隐含 list 模式）。 |
| ✅ 已实现 | 从文件读取消息 | 原始对照：git tag -F <file>（`-` 为 stdin）；当前说明：已实现 `-F`/`--file`（`resolve_tag_message` 读取文件或 stdin，与 `-m` 互斥，提供后即 annotated）。签名 `-s` 当前仍要求 `-m`，故不与 `-F` 组合。带集成测试（`test_tag_dash_f_reads_message_from_file_and_stdin`）。 |
| ✅ 已实现 | 按合并状态过滤 | 原始对照：git tag --merged / --no-merged；当前说明：已实现（`TagArgs.merged`/`no_merged`，复用可达性判定，隐含 list 模式）。 |
| ✅ 已实现 | 排序输出 | 原始对照：git tag --sort=<key>；当前说明：已实现 `--sort`（`refname`/`-refname`/`creatordate`/`-creatordate`，经 `sort_tags`）。 |
| ✅ 已实现 | 多列输出 `--column` | `--column[=<options>]`（缺省 `always`）按 `parse_column_spec` 解析逗号/空格分隔的选项：启用（`always`/`auto`/`never`）、填充顺序（`column` 默认 column-major / `row` row-major）、列宽（`nodense` 默认等宽 / `dense` 每列按自身最长项）。`format_tag_columns` 复刻 git `display_table`/`display_dense`：**dense** 取使总填充宽度严格 `< width` 的最少行数（最多列数）；**nodense** 列数 = `(width-1)/列宽`（git 严格 `<` 适配），column-major 再 `cols=ceil(n/rows)` 收缩空列、row-major 保留；**`plain`**（git 布局 token）强制单列（每行一项）。列宽与列数按**终端显示宽度**计算（`unicode_width::UnicodeWidthStr`，宽 CJK=2、组合字符=0；按显示宽度手工填充，非 Rust 的按字符数填充），与 git `utf8_strwidth` 一致；项长 + 2 padding，宽度取 `COLUMNS` 或 80；末列尾随空白裁剪。`auto` 仅 stdout 为终端时生效；与 `-n` 互斥（clap conflicts_with）；未知选项报 `LBR-CLI-002`。`--no-column`（= `--column=never`）经 `overrides_with` 撤销先前的 `--column`（last-wins）。**已与 `git tag --column` 跨多种 spec×`COLUMNS` 宽度（含 row/dense/nodense/plain + CJK 显示宽度）字节级比对一致**。带集成测试 `tag_column_lays_out_in_column_major_order`（column+row）、`tag_column_dense_row_and_boundaries_match_git`（dense/nodense 列数、严格 `<` 边界 78/79、row-major 不收缩、plain、空格分隔、later-wins）、`tag_column_unknown_option_is_usage_error`。注：libra 默认 `tag -l` 未排序（插入序），与 git 默认 refname 排序不同，是独立于 `--column` 的既有差异（用 `--sort=refname` 对齐）。 |
| ✅ 已实现 | `-a/--annotate` 创建附注 tag | 原始对照：git tag -a [--message/--file/--edit] <name>；当前说明：已实现 `-a`/`--annotate`。与 `-m`/`-F`/`-e` 组合创建附注 tag；单独使用打开编辑器（空消息中止、零写入）；与 `-d`/`-l`/`-v` 组合为用法错误 129。带集成测试 `test_tag_annotate_flag_matrix`（M-TAG G1–G7）。 |
| ✅ 已实现 | 编辑器消息录入 `-e`/`--edit` | 原始对照：git tag -e <name>（配合 `-a`/`-m`/`-F`）；当前说明：已实现 `-e`/`--edit`，经 `compose_tag_message` 用 `editor::resolve_editor`/`edit_message`（落 `TAG_EDITMSG`）打开编辑器，缓冲以 `-m`/`-F` 的 base 消息加注释块预填；保存后 `clean_tag_message`（`git stripspace`）清理，空消息报 `TagError::EmptyEditedMessage`→exit 128。`-a` 单独使用走同一编辑器路径；`-s` 仍要求 `-m`（clap `requires = "message"`）。带集成测试 `tag_edit_composes_seeds_and_aborts_via_editor`。 |
| ✅ 已实现 | `-n[<num>]` 与 Git 列表行格式（含 DEFER-TT-06） | 2026-11-30（issues/533 TG-03）：`-n`/`--n-lines` 改为紧贴可选值（`num_args=0..=1`, `require_equals=true`, `default_missing_value="1"`），`-n 100` 将 `100` 视为 pattern；列表行按 15 显示列对齐 + 1 格空格，续行缩进 4 格并保留空行；附注 tag 经 `internal::tag::tag_message_without_signature` 按行首剥离尾部 PGP/SSH/X.509 签名块，轻量 tag 经 `common_utils::parse_commit_msg` 剥离 `gpgsig` 头（DEFER-TT-06 已交付）；`--json` 的 `message` 字段保持不变。回归：`tg03_*`（12 门）、`internal::tag::tests::tag_message_without_signature_is_line_aware`。 |
| ✅ 已实现 | `-i`/`--ignore-case` | 2026-11-30（issues/533 TG-04）：新增 `-i`/`--ignore-case`，列表模式下 glob 匹配与 refname 排序/兜底按 ASCII 大小写不敏感折叠，非列表模式忽略。回归：`tg04_*`（7 门）。 |
| ✅ 已实现 | `-d` 零个或多个名字与事务批量删除 | 2026-12-01（issues/533 TG-06 / ADR-TG-05）：删除模式接受零个或多个名字（零名字退出 0 无输出）；一阶段只读查找全部名字（读错立即 `LoadFailed` 零写入）；已找到名字中存在重复时整批拒绝不删（P 型 `LBR-CLI-002`，退出 1，`details.duplicates`）；否则经 `internal::tag::delete_many` 在单事务（SQLite 事务 / Redb 失败逆序补偿）内原子删除全部已找到名字（失败整批回滚并报 `DeleteFailed` / `LBR-IO-002` / 128，不输出 `Deleted tag` 行；新增 debug 故障注入 `LIBRA_TEST_TAG_FAIL_DELETE=1`）；缺失名字不阻止其余删除，按 P 型（`LBR-CLI-003`，退出 1，`details.{deleted,not_found,duplicates}`）收尾；成功 JSON 恒含 `tags` 数组并在单名字时保留顶层 `name`/`hash` 兼容窗口。回归：`tg06_*`（57 门）。 |
| ✅ 已实现 | `-v` 零个或多个名字验证 | 2026-12-01（issues/533 TG-07 / ADR-TG-05）：验证模式接受零个或多个名字（零名字退出 0 无输出）；按命令行顺序逐个验证，成功输出 `Good signature for tag '<name>'`，失败经 `classify_verify_failure` 分类（缺失 `tag '<n>' not found.` / `LBR-CLI-003`、未签名/非附注 `LBR-CLI-003`、坏签名 `LBR-CONFLICT-002`）并继续处理后续名字，有任一失败时按 P 型（`TagError::VerifyBatchFailure`，退出 1，`details.{verified,failed}`）收尾；成功 JSON 恒含 `tags` 数组并在单名字时保留顶层 `name`/`good` 兼容窗口。回归：`tg07_*`（41 门）、`command::tag::tests::verify_failure_messages_and_codes`。 |
| ✅ 已实现 | 创建时 tag 名校验（Git `check_tag_ref`） | 2026-12-01（issues/533 TG-08 / GC-TG-01）：新增 `is_valid_tag_name`（非空、不以 `-` 开头、不等于 `HEAD` 且 `util::is_valid_refname("refs/tags/<name>")` 为真）与 `validate_create_tag_name`，在解析目标、读消息文件、打开编辑器或写入对象前拒绝非法名（U 型 `fatal: '<name>' is not a valid tag name.`，`LBR-CLI-002`，退出 129）。列表与删除不校验。回归：`tg08_*`（94 门）、`command::tag::tests::tag_name_validation_matches_check_tag_ref`。 |
| ✅ 已实现 | 排序键列表、`--no-sort` 与 `objecttype` | 2026-12-01（issues/533 TG-09 / ADR-TG-06）：`--sort` 改为可重复（`ArgAction::Append`），新增 `--no-sort`（经 `rewrite_tag_n_lines_args` 注入 `NO_SORT_SENTINEL` 保持 `--sort`/`--no-sort` 相对顺序），键列表 = 列表模式读取的 `tag.sort`（在前）+ 命令行 `--sort`（在后），`--no-sort` 清空此前全部键与配置键；最后一个键为主键，键全相等按 refname 升序兜底（不受 `-` 影响）；新增 `objecttype`/`-objecttype` 键（附注 tag 为 `tag`，轻量 tag 为目标对象类型）；`InvalidSortConfig` 文案改为 `bad config value '<v>' for 'tag.sort'`；有意差异：配置 `tag.sort` 只在列表模式读取与校验。回归：`tg09_*`（14 门）、`compat_config_defaults_semantics`。 |
| ✅ 已实现 | 版本排序键（`version:refname`/`v:refname`/`version:tag`/`v:tag`） | 2026-12-01（issues/533 TG-10 / ADR-TG-06）：新增 `src/utils/versioncmp.rs::git_versioncmp`（精确 Git `versioncmp` / glibc `strverscmp` 单次线性无分配状态机，不含 `versionsort.*` 后缀配置，`DEFER-TG-02`），并在 `tag.rs` 支持 `version:refname`/`v:refname`/`version:tag`/`v:tag` 及其 `-` 反序（命令行与 `tag.sort` 配置均接受）；`tag` 值取附注 tag 对象的 `tag_name` 头，轻量 tag 为空串；`-i` 不影响版本键，兜底仍按 `refname` 升序；既有 `util::version_refname_cmp` 保持不变（`DEFER-TG-03`）。回归：`tg10_*`（8 门）、`utils::versioncmp::tests::matches_git_versioncmp_vectors`。 |
| ✅ 已实现 | `--format=<format>` 与 `--omit-empty` | 2026-12-01（issues/533 TG-11 / ADR-TG-07）：在 `src/command/for_each_ref.rs` 新增 `validate_ref_format` 与 `render_tag_format_lines`（经 `tag_ref_entry` 保留轻量/附注对象类型与 `%(*objecttype)`，并与 `render_ref_format_lines` 共用 `render_ref_entries_format_lines` 循环）；`src/command/tag.rs` 新增 `--format` 与 `--omit-empty`，列表模式优先于 `-n` 且支持 `--column` 与全局 `--color`，`-v` 模式替代 `Good signature` 输出格式行，创建/删除/`--json` 忽略 `--format`；枚举与验证前先调用 `validate_ref_format` 校验（无匹配或 `-v` 无名字同样以 `unsupported for-each-ref format atom` / `LBR-CLI-002` / 129 拒绝；未支持 `%(trailers)`/`%(ahead-behind:…)`/`%(tag)` 记 `DEFER-TG-01`）。回归：`tg11_*`（28 门）+ `gate_set` 门集合相等。 |
| ✅ 已实现 | `--trailer` | 2026-12-01（issues/533 TG-12 / ADR-TG-08）：在 `crates/libra-core/src/internal/log/trailer.rs` 新增可失败的 `parse_trailer_arg` 与 `TrailerArgError`（对齐 Git `trailer.c` token 文法与空参数/缺 key 拒绝）；`src/command/tag.rs` 新增可重复的 `--trailer <token>[(=|:)<value>]`，在任何写入与编辑器启动前解析全部参数（U 型 `LBR-CLI-002` / 129），隐含附注并经 `commit::append_trailers` 放置（无 `-m`/`-F` 或带 `-e` 时进入编辑器模板），并入「仅创建可用」错误消息；不支持 `trailer.<token>.*` 配置（`DEFER-TG-13`）。回归：`tg12_*`（47 门）+ `gate_set` 门集合相等 + `internal::log::trailer::tests::parse_trailer_arg_matches_git`。 |
| ✅ 已实现 | `-f` 覆盖语义（含 DEFER-TT-03） | 2026-12-01（issues/533 TG-14）：① 创建路径已存在检查（`-f` 放行）提前到读消息文件与启动编辑器之前，已有标签在未指定 `-f` 时立即报 `AlreadyExists`（`LBR-CONFLICT-002`，不启动编辑器、不写 `TAG_EDITMSG`）；② `-f` 走编辑器且未给 `-m`/`-F` 时，若被覆盖的是附注标签，经 `tag_message_without_signature` 剥离签名块后的正文预填编辑器模板，轻量标签仍为空模板并按 `EmptyEditedMessage` 中止；③ `CreateTagResult` 返回 `previous_target`，`-f` 改变 ref 值时人类输出改为 `Updated tag '<name>' (was <旧值 7 位缩写>)`，值不变时保留 `Created … tag …`，`--json` 结构不变（`DEFER-TT-03` 已交付）。回归：`tg14_*`（16 门）+ `gate_set`。 |
| ✅ 已实现 | 标签 reflog 记录（`--create-reflog`/`--no-create-reflog` 与 `core.logAllRefUpdates=always`） | 2026-12-02（issues/533 TG-15 / ADR-TG-10）：`TagArgs` 新增 `--create-reflog`/`--no-create-reflog`（last-wins），创建模式预检 `core.logAllRefUpdates`（`always` 启用，Git 布尔值忽略，非法值 U 型 `bad boolean config value '<v>' for 'core.logallrefupdates'` / `LBR-CLI-002` / 129）；`internal::reflog` 新增 `ReflogAction::Tag` 与可剥离 commit OID 的 `expire_reflog`；`internal::tag::create_with_target_and_reflog` 与 `delete_many` 在单事务内原子写入/清理 ref 与 `refs/tags/<name>` reflog（同值覆盖不写 ref 也不写 reflog，支持 debug failpoint `LIBRA_TEST_TAG_FAIL_REFLOG_WRITE=1` 原子回滚）；`src/command/reflog.rs` 的 `show`/`expire`（SQLite 与 Redb 双后端）经 `reflog_entry_commit` 安全剥离附注标签 OID，不 panic；有意差异：`reflog expire --expire=all` 清空后 SQLite 不保留空日志标记行，后续无 flag/config 的 `tag -f` 不再写 reflog；降级前需先清空标签 reflog。回归：`tg15_*`（63 门）+ `command::reflog::tests::reflog_entry_commit_handles_tags`。 |
| ✅ 已实现 | `column.ui` / `column.tag` 列表配置合并 | 2026-12-02（issues/533 TG-16 / ADR-TG-11）：列表模式下按 `column.ui` → `column.tag` → CLI `--column`/`--no-column` 逐源调用 `merge_column_source`（遵循 Git `column.c` `parse_config` 语义：布局词 `column`/`row`/`plain` 隐含 `always`，单独 `dense`/`nodense` 保留前值启用状态，后源仅覆盖自身指定的维度）；即使在 `-n` 或 `--json` 下也先校验 `column.ui` 与 `column.tag`（非法值 U 型 `invalid column.<key> mode '<v>'` / `LBR-CLI-002` / 129，无提示），`-n` 在校验后抑制列布局（CLI `--column` 仍与 `-n` 互斥）；非列表模式不读取不校验。回归：`tg16_*`（47 门）。 |
| ✅ 已实现 | 非提交对象标签（blob / tree / 指向 blob·tree 的标签） | 2026-12-05（RBT-13 / #1020，Wave AA）：移除 `TagError::NonCommitTarget` 限制（取代 `ADR-TT-01`/`ADR-PM-05`/`DEFER-PM-04`），支持对 blob、tree 及指向 blob/tree 的标签创建轻量、附注与签名标签（记录 `type blob`/`type tree`/`type tag` 与 Git reflog 文案 `tagging <7-hex> (blob/tree object)`），`tag -l`/`-n`/`--format`/`--sort`/`--points-at`/`-v`/`-d` 与 `cat-file`/`show-ref`/`for-each-ref`/`rev-list` 在 SQLite 与纯 Redb 上互操作；`--contains`/`--merged` 等提交可达性过滤器继续跳过非提交标签。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。
