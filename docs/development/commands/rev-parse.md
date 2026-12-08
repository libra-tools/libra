# `libra rev-parse` 开发设计

## 命令实现目标

`libra rev-parse` 的目标是解析和规范化 revision 名称、对象 ID 与仓库路径。实现需要支持 `--short`、`--abbrev-ref`、`--show-toplevel`、`--git-path`、无参数空输出语义和错误码，使脚本可以可靠地区分解析失败与使用错误。

## 对比 Git 与兼容性

- 兼容级别：`partial`。共享严格对象解析器支持 branch/tag/remote/full ref、`@`、`^N`/`~N`、`^{commit|tree|blob|tag|object}`、递归 `^{}`、数字 reflog selector（`HEAD@{N}`/`@{N}`/`branch@{N}`）、先前检出选择器（`@{-N}`，`N >= 1`，含链式 `@{-N}@{upstream}` 与 `@{-N}~<k>`）、上游选择器（`@{upstream}`/`@{u}`/`<branch>@{upstream}`）、推送选择器（`@{push}`/`<branch>@{push}`，含全部 `push.default` 模式、`remote.<r>.push` refspec、`mirror`、`tracking_for_push_dest` 与分离 HEAD 规则）、`REV:path`、index path（`:<path>`/`:<n>:<path>`，`./`/`../` 相对 cwd，越出工作树拒绝）与提交消息搜索（`:/<regex>`/`<rev>^{/<regex>}`，按提交时间最新优先，`!-` 取反/`!!` 字面 `!`），并在 SHA-1/SHA-256 仓库按当前 hash kind 校验对象 ID；plain、`--verify`/`--short`、symbolic 模式与输出过滤共用该语义。`--abbrev-ref`、`--symbolic-full-name`、`--symbolic`、`--show-toplevel`、`--default`、`--sq`、仓库状态查询及 `--flags`/`--no-flags`/`--revs-only`/`--no-revs` 已支持；日期 reflog selector、`--abbrev=<n>` 与 parseopt 子模式尚未公开。
- MG-21 仅为本命令接入 `resolve_object_spec_with_auto_merge_typed`：`AUTO_MERGE` 在非 squash 冲突 merge state 存在时解析为 automatic-result tree（含 markers），state cleanup 后立即拒绝。其余六个历史伪引用仍拒绝；默认 resolver 不变，因此不把该例外扩散给写引用或其它消费者。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/rev_parse.rs`。参数/子命令类型包括：`RevParseArgs`；输出、错误或状态类型包括：模块私有的输出结构体 `RevParseOutput`（`mode` / `input` / `value`），错误通过 `CliError` / `CliResult` 统一传播；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；对象路径委托 `utils::util::resolve_object_spec_with_auto_merge_typed`，严格消费整个 spec、读取 refs/HEAD/数字 reflog/`@{upstream}`、递归 peel tag/commit/tree 并遍历 `REV:path`；该 wrapper 仅为精确的 `AUTO_MERGE` 加入状态受限投影，其余输入仍走默认严格 resolver；单修订模式（`--verify`/`--short`）按 Git 对象名语义接受当前哈希长度的完整对象 ID 而不另行证明对象存在（需存在性时用 `<id>^{object}`），`--short` 通过 `ClientStorage::search_checked` 计算不短于请求长度且无其它现存对象共享的最短前缀，前缀查询遇到读取失败时直接失败而不输出缩写。命令只读对象库、SQLite/Redb refs/HEAD/reflog 与配置，不写对象或引用。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/rev_parse.rs"]
    B --> C["参数模型<br/>RevParseArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Branch / Head / Reflog / ObjectHash / GitTag / Tree"]
    D --> F["输出与错误<br/>RevParseOutput / CliResult"]
    E --> G["副作用边界<br/>只读解析，无持久化写入"]
```

- 底层操作对象：`Branch` / branch store（SQLite refs 查询）；`Head`（HEAD 指向、当前分支和 detached 状态）；`Reflog`（数字 selector，按 timestamp/id 倒序）；`ObjectHash`（SHA-1/SHA-256 对象 ID）；`Commit`/`GitTag`/`Tree`（parent、typed peel 与 path 遍历）；`ConfigKv`（只读配置查询）。
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-05-23 `d291ad12`（`feat(rev-parse): wire REV_PARSE_EXAMPLES into clap after_help (v0.17.827)`）：基础实现节点：wire REV_PARSE_EXAMPLES into clap after_help (v0.17.827)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-06 `5245812d`（`feat(rev-parse): add --verify (exit 128, -q→1) and --default revision fallback`）：当前 `RevParseArgs` 已公开 `--verify`（单对象断言，失败 128，全局 `-q`→静默退 1）与 `--default <ARG>`（无 SPEC 时的回落 revision）；以现行源码为准。
- 2026-04-26 `1e60c68c`（`feat(rev): rev-list and rev-parse (#349)`）：功能演进：rev-list and rev-parse (#349)；该节点扩展了当前命令可用的参数或行为。
- 2026-07-09 P0-03：新增 `--is-shallow-repository`，只读 `.libra/shallow` 并在存在非空 shallow boundary 时打印 `true`，否则 `false`；测试 `compat_clone_shallow_integrity::rev_parse_reports_shallow_repository_boolean`。
- 2026-07-14 P1-09：新增共享严格 revision/object resolver，覆盖 `@`、数字 reflog selector、typed/recursive peel、完整 tag ref、`REV:path` 与 SHA-256；`cat-file`/`read-tree`/`commit-tree` 和 commit-ish 消费者共用同一错误分类，回归目标为 `compat_rev_parse_peel_selectors`。
- 2026-10-20 RV-01/RV-02（issue #479）：共享解析器新增 index path spec（`:<path>`/`:<n>:<path>`，stage 0–3，`./`/`../` 相对 cwd，越出工作树拒绝；缺失路径或 stage-0 缺失 → `LBR-CLI-003`/129）与提交消息搜索（`:/<regex>`/`<rev>^{/<regex>}`，全部本地 ref + HEAD 为起点、按提交时间最新优先、`!-`/`!!`/裸 `!` 前缀语义、`regex` crate 线性时间 + 10 MiB 编译上限，只读提交对象）；矩阵回归为 `rev_parse_test::test_rev_parse_index_path_matrix`（M-IDX I1–I8）、`test_rev_parse_message_search_matrix`（M-MSG M1–M9）、`test_cat_file_and_show_accept_index_path`，退出码契约行追加进 `plumbing_exit_contract_test`（I7、I8、M5–M7）。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`GIC-02`/`GIC-14`/`GIC-17`）：接入 `transfer.hideRefs` 及统一有效裸仓分类优先级。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/rev-parse.md`。
- Synopsis：`libra rev-parse [OPTIONS] [SPEC]...`。
- 公开参数/子命令包括：`--short[=<n>]`、`--abbrev-ref`、`--symbolic-full-name`、`--symbolic`、`--flags`/`--no-flags`/`--revs-only`/`--no-revs`（输出过滤模式）、`--show-toplevel`、`--show-prefix`、`--show-cdup`、`--verify`、`--default <ARG>`、`--sq`、`--is-inside-work-tree`、`--is-inside-git-dir`、`--is-bare-repository`、`--is-shallow-repository`、`--git-dir`、`--absolute-git-dir`、`--git-path <PATH>`、`[SPEC]...`（位置参数，可多个；省略且无查询模式或 `--default` 时不打印任何内容并退出 0；可用 `@`、数字 reflog、parent/ancestor、typed/recursive peel 和 `REV:path`）。`--symbolic` 与 `--symbolic-full-name`/`--short`/`--abbrev-ref`/仓库查询模式互斥（clap `conflicts_with_all`，冲突映射为退出 129）。`--sq` 仅对 `resolve`/`short` 模式的对象名做整值单引号 shell 引用（嵌入单引号转义为 `'\''`），仓库查询模式不受影响。
- `--verify`：断言 SPEC 指向唯一对象（完整长度对象 ID 不检查对象是否存在，与 Git 一致；需要存在性时用 `<id>^{object}`），失败（含未给修订参数）退出 128；配合全局 `--quiet`/`-q` 时静默退出 1。`--short[=<n>]` 经 `ClientStorage::search_checked` 缩写（含未写入对象），读取失败时以 128（`LBR-CLI-003`，`--quiet`/`--machine` 静默退出 1）失败。`--default <ARG>`：未提供位置 SPEC 时回退到该修订。`--is-inside-work-tree` / `--is-bare-repository` / `--is-shallow-repository` 打印 `true`/`false`；`--is-shallow-repository` 只读 `.libra/shallow`，文件缺失或仅空白行时为 `false`。`--git-dir` 打印 `.libra` 目录路径（Git `$GIT_DIR` 等价；Libra 始终为绝对路径）。`--absolute-git-dir` 复用 `--git-dir` 路径并经 `std::fs::canonicalize` 规范化，保证 Git「canonicalized absolute path」契约（Libra 中两者结果一致）。`--is-inside-git-dir` 在当前目录位于 `.libra` 目录内时打印 `true`，否则 `false`（复用 `util::is_sub_path` 判定 cwd 是否为 `.libra` 的子路径，含相等）。`--git-path <PATH>` 仅接受白名单 `objects`、`hooks`（共享存储）与精确 `index`（当前工作树 gitdir），拒绝前导 `/`、反斜杠、`..` 与其它名称（`LBR-CLI-002`，退出 129）。

rev-parse git-path queries resolve objects, hooks and index paths to the files Libra actually uses.

git-path queries reject absolute paths, backslashes, paths with .. components, and names other than objects, hooks and index.

In a linked worktree, git-path queries print a path relative to the current directory, while Git prints an absolute path.

Colons inside a ^{/pattern} search are not path separators.

Inside a repository, rev-parse with no arguments prints nothing and exits 0; without a revision, --verify and --short fail with exit code 128, and --abbrev-ref, --symbolic, --symbolic-full-name and --sq print nothing.


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| ✅ 已实现（仓库状态查询） | `--show-toplevel`、`--show-prefix`、`--show-cdup`、`--is-inside-work-tree`、`--is-inside-git-dir`、`--is-bare-repository`、`--is-shallow-repository`、`--git-dir`、`--absolute-git-dir`、`--git-path` 均已支持。 | `--is-inside-git-dir` 带单元测试与集成测试（worktree→`false`，`.libra` 内→`true`）；`--absolute-git-dir` 带集成测试（绝对路径、以 `.libra` 结尾、与 `--git-dir` 一致、与 `--git-dir` 互斥）；`--is-shallow-repository` 由 `compat_clone_shallow_integrity` 覆盖 false/true；`--git-path` 由 `rev_parse_issue1053_*` 覆盖。 |
| ✅ 已实现（symbolic 模式） | `--symbolic-full-name` 展开 ref 名；`--symbolic` 对可解析 spec 原样回显。两者的有效性门控共用严格 resolver，接受 `@`、typed peel、完整 ref 导航、tree/blob/tag 对象和 `REV:path`。 | 不可解析 spec 仍在 stderr 报错并退出 128，而 Git 部分模式会把原始 spec 回显到 stdout；这是既有有意差异。 |
| ✅ 已实现（输出过滤） | `--flags`/`--no-flags`/`--revs-only`/`--no-revs` 用 `resolve_object_spec_typed` 分类任意类型对象 revision；`--` 后一律为 path，读失败/引用损坏会上抛。 | 已知选项必须位于位置 SPEC 之前；`--verify`/`--short` 与过滤标志组合以 LBR-CLI-002 拒绝；无参数 `--verify`/`--short` 以 128（`LBR-CLI-003`）失败。 |
| revision selector（仍缺口） | 日期 reflog selector 尚未实现；`@{push}` 已在 BR-25/BR-26/BR-27/BR-28/BR-29/BR-30 完整交付（#684 闭环）：大小写不敏感的 `@{push}`/`@{PUSH}`/`<branch>@{push}`、分离 HEAD 规则（隐式 `@{push}` 报 `HEAD does not point to a branch`，显式 `<branch>@{push}` 正常解析）、推送远端选择（`branch.<name>.pushRemote` → `remote.pushDefault` → `branch.<name>.remote` → 唯一远端 → `origin`）、`push.default={simple(默认/未配置),upstream,tracking,nothing,matching,current}`、`remote.<r>.push` 自定义 refspec（含 `+`/单 `*`/`^`）与 `remote.<r>.mirror=true`（经 `remote.<r>.fetch` 的 `tracking_for_push_dest` 映射，含未配置远端命名空间 `refs/remotes/<alias>/*` 回退），并与 `for-each-ref %(push)` 与 `branch` 分支名解释共享单一解析器 `util::resolve_push_ref_for_branch`（BR-40 过渡守卫已全部解除）。 | 数字 reflog selector、先前检出选择器 `@{-N}`（`N >= 1`）与链式 `@{-N}@{upstream}`/`@{-N}~<k>`、大小写不敏感的 `@{upstream}`/`@{u}`/`<branch>@{upstream}`/`<branch>@{u}`（含分离 HEAD 下隐式拒绝、显式按指定分支解析）、`@{push}`/`<branch>@{push}`（`push_remote_and_upstream`、`push_modes_and_refspec`、`push_explicit_branch_and_case`、`push_simple_and_tracking`、`push_detached_head` 与 `push_transition_fail_closed_guards`）、`@`、parent/ancestor、typed/recursive peel、`REV:path`（含前导 `./`/`../` 相对当前目录的相对 tree path，经 `ObjectSpecOptions { relative_tree_path: true }` 启用，CF-03 / ADR-CF-04；其它命令暂未启用）、index path（`:<path>`/`:<n>:<path>`）与提交消息搜索（`:/<regex>`/`<rev>^{/<regex>}`）已由 `compat_rev_parse_peel_selectors` 与 `rev_parse_test`（含 `cf03_rev_parse_relative_tree_path`）覆盖。 |
| 输出过滤（仍缺口） | Git `--abbrev=<n>` 输出选项与 parseopt 子模式。（`--short[=<n>]`、`--sq`、`--abbrev-ref`、`--symbolic-full-name`、`--symbolic`、`--flags`/`--no-flags`/`--revs-only`/`--no-revs` 已实现，不再列为缺口。）`--all`/`--exclude`/`--exclude-hidden` 尚未支持（#947）。（`--show-object-format`、`--show-ref-storage-format`、`--git-path`、无参数空输出与对称差 `A...B` 已实现。） | 后续以新增测试、兼容矩阵或用户命令文档变更为准。 |
| 参数解析模式 | Git `--parseopt`、`--keep-dashdash`、`--stuck-long`、`--sq-quote` 等 `--parseopt` 子模式；当前未实现。 | 后续以新增测试、兼容矩阵或用户命令文档变更为准。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-23（PM-05 / #839）：`--short` 对当前哈希长度的全长十六进制不再要求对象存在（`--verify` 不带 `--short` 的存在性证明不变）；缩写改为 Git `repo_find_unique_abbrev` 语义——从请求长度（默认 7、下限 4、上限哈希长度）起逐位加长直到没有**其它**对象共享前缀，对象在库与否都适用。回归：`rev_parse_short_abbreviates_absent_full_oid`（AC1–AC3/AC8）、`rev_parse_short_rejects_invalid_specs`（AC4–AC7）；`rev_parse_test` 66/66。

- 2026-11-23（PM-06 / #947）：新增查询模式 `--show-object-format[=storage|input|output|compat]`（`require_equals`、默认 `storage`、与 SPEC/`--show-toplevel` 互斥），前三种模式输出 `object_format::as_str(get_hash_kind())`，`compat` 输出空行，其它取值 `LBR-CLI-002`；`--json` 沿用 `{mode,input,value}` 信封（`mode=show_object_format`）。回归：`rev_parse_show_object_format_modes`（AC1–AC8）。

rev-parse resolves MERGE_AUTOSTASH while held.

Triple-dot specs resolve to the symmetric-difference tuple: right tip, left tip, then every best merge base prefixed with `^`.

- 2026-12-06（Wave AD `PLM-10` / `#947`）：`--show-ref-format` 别名支持 SQLite/Redb 双后端报告（`sqlite`/`redb`），并新增 `--all`、`--branches`、`--tags`、`--remotes`、`--glob`、`--exclude`、`--exclude-hidden`、`--not` 引用选择伪选项。
- 2026-12-06（Wave AE `PLM-04` / `#539`）：可重复 `--short[=<n>]` 与 `core.abbrev`、`--abbrev-ref` 原始 OID 处理、`--sq` 输出及 `search_checked` 错误传播。
## Wave AF（2026-12-07，`CFP-13` / `#750`）

- `--show-ref-storage-format` 优先读取 `extensions.refstorage`（`files`/`reftable`），否则回落至当前后端（`sqlite`/`redb`）。

## Wave AG（2026-12-08，`CFP-19` / `#876`）

- 解析未配置远端的 `refs/remotes/*` 与任意 `refs/*` 自定义命名空间时，在 SQLite 与 Redb 双后端回退查询 `generic_reference`。
