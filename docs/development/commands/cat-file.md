# `libra cat-file` 开发设计

## 命令实现目标

`libra cat-file` 的目标是读取对象仓库中的对象类型、大小和内容，并提供批处理查询能力。实现需要兼顾 Git plumbing 的退出码语义、批量 stdin 解析、对象遍历和符号链接解析；`-e --json`/`--machine` 在保留退出码契约的前提下输出 `{ exists: bool }` 信封。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`-t` / `-s` / `-p` / `-e` / `--batch-check` / `--batch`（带内容输出）/ `--batch-command`（info/contents）/ `--batch-all-objects`（配合 --batch/--batch-check，遍历 loose+packed，按 id 排序）/ batch 格式串（`=<format>`）/ `--buffer` / `--no-buffer` / `-z` / `-Z` / `--follow-symlinks` / `--no-follow-symlinks` 已支持。对象参数共用严格 resolver，支持 `@`、数字 reflog、parent/ancestor、typed/recursive peel、完整 tag ref 和 `REV:path`；`-e --json`/`--machine` 输出 `{ exists: bool }` 信封（保留退出码：存在 0 / 缺失 1 / 非法名 129）已支持。
- MG-21 仅在对象读取路径调用 `resolve_object_spec_with_auto_merge_typed`，因此非 squash 冲突 merge state 存在时 `AUTO_MERGE` 可被单对象和 batch 表面读取为 tree；sidecar 清理后恢复明确拒绝。其余六个历史伪引用与所有非 opt-in consumer 均保持默认拒绝。

- 当前矩阵承诺常用 Git 行为已支持；新增语义必须同步矩阵、用户文档和测试。

Colons inside a ^{/pattern} search are not path separators.


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/cat_file.rs`。参数/子命令类型包括：`CatFileArgs`；输出、错误或状态类型包括：源码未暴露独立输出/错误类型，错误通过 `CliResult` 或上层命令错误统一传播；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；Git 对象路径委托 `utils::util::resolve_object_spec_with_auto_merge_typed`，严格解析 revision、peel 与 tree path 后只读 blob/tree/commit/tag；该 wrapper 仅显式投影冲突 state 内的 `AUTO_MERGE`，其它输入保持默认 resolver 语义。Batch 仅把不可解析或不存在对象输出为 `<spec> missing`；ref/对象库读取失败或损坏必须作为结构化错误返回，不能静默降级为 missing。AI 路径另行读取 session、checkpoint、thread graph 或 agent profile 状态。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/cat_file.rs"]
    B --> C["参数模型<br/>CatFileArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Blob / Commit / TreeItem / TreeItemMode"]
    D --> F["输出与错误<br/>CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`Tree`（由索引或对象遍历生成的目录树对象）；`ClientStorage`（本地/分层对象存储读写入口）；`LocalStorage`（本地对象或发布存储根目录）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`ObjectType`（blob/tree/commit/tag 类型分派）；session/thread store（AI 会话、线程、事件和恢复状态）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-04 `e832538e`（`feat(cat-file): implement basic batch-check engine and stdin stream parser (v0.17.1299)`）：当前 `CatFileArgs` 已公开 `--batch-check`（含可选 `=<format>` 原子展开）与 `--batch` stdin 模式；当前事实以源码为准。
- 2026-06-04 `2946746e`（`feat(cat-file): support batch-all-objects scanning and follow-symlinks resolution (v0.17.1301)`）：当前 `CatFileArgs` 已公开 `--batch-all-objects`（配合 --batch/--batch-check 遍历 loose+packed，`collect_all_object_ids` 走 objects/AB/CDEF + 解析 objects/pack/*.idx，去重并按 id 排序）；`--follow-symlinks` 仍未公开；当前事实以源码为准。
- 2026-06-04 `dac8f161`（`feat(cat-file): support full batch content output and buffering control (v0.17.1300)`）：当前 `CatFileArgs` 已公开 `--batch` 完整内容输出与 `--batch-command`（info/contents）；该提交未公开 `--buffer`（故当时 `flush` 报错）；`--buffer` 于后续提交公开（使 `flush` 生效），当前事实以源码为准。
- 2026-05-24 `8a1c5784`（`fix(cat-file): tighten error code mapping for remaining legacy paths`）：实现修正：tighten error code mapping for remaining legacy paths；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-06-07 `a3d7a262`（`test(cat-file): isolate batch helper processes`）：测试契约：isolate batch helper processes；相关行为已有回归守卫，后续变更需要继续满足。
- 2026-07-14 P1-09：Git 对象模式切到共享严格 revision resolver，增加 typed/recursive peel、完整 tag ref、数字 reflog 与 `REV:path`；batch 对损坏对象 fail closed，不再误报 `<spec> missing`。
- 2026-10-14 `-p` 输出修正（与 Git 2.54 逐字节对照）：tree 条目此前用 `TreeItemMode` 枚举序号格式化 mode（`000000`/`000001`/`000002`/`000004`），gitlink 被标为 `blob`；现复用 `ls_tree::{mode_string, object_type_for_mode}`，人类与 JSON 输出均为 `100644`/`100755`/`120000`/`040000`/`160000` 与 `blob`/`tree`/`commit`。commit 此前由解析字段重新拼装，丢弃 `gpgsig`、把 `encoding`/`change-id` 等额外头挪到空行之后并裁剪消息；现直接输出对象原始字节。JSON `message` 改由 `commit_message_body` 在首个空行处切分，不再混入额外头（仍保持 trim）。回归：`test_cat_file_pretty_tree_prints_git_modes_and_types`、`test_cat_file_pretty_commit_prints_raw_object`。
- 2026-10-14 batch 流式化：`--batch-check`/`--batch`/`--batch-command` 此前用 `read_to_string` 一次读完 stdin 才开始输出（无法通过管道交互式查询），且任意非 UTF-8 字节都会让整个 batch 以读取错误失败；`--batch-command --buffer` 把全部输出累积在内存中。现改为 `read_until` 逐行读取原始字节、逐行响应（无 `--buffer` 时逐对象 flush），非 UTF-8 行输出 `<input> missing`；`--buffer` 对 `--batch`/`--batch-check`/`--batch-all-objects` 为块缓冲，对 `--batch-command` 为命令排队至 `flush`。回归：`test_cat_file_batch_accepts_non_utf8_input`、`test_cat_file_batch_modes_answer_each_line_before_eof`。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/cat-file.md`。
- Synopsis：`libra cat-file [OPTIONS] [OBJECT]`。
- 公开参数/子命令包括：`-t`、`-s`、`-p`、`-e`、`--batch-check`、`--batch`、`--batch-command`、`--batch-all-objects`、`--buffer`、`--no-buffer`、`-z`、`-Z`、`--follow-symlinks`、`--no-follow-symlinks`、`--ai <ID>`、`--ai-type <ID>`、`--ai-list <TYPE>`、`--ai-list-types`、`[<TYPE>] <OBJECT>`。`[<TYPE>] <OBJECT>` 与 batch 输入共用严格对象 resolver。`--batch-check` 与 `--batch` 共享 `build_batch_object`：前者仅 header，后者 header + raw 内容 + 换行；不存在/不可解析对象输出 missing，读取失败或损坏返回 `CliError`；每个对象单次构建后经 `BatchOutput` 写出以统一处理 BrokenPipe。所有 stdin batch 模式经 `read_batch_record`（`BufRead::read_until`）逐条读取原始字节，处理完一条再读下一条；无 `--buffer` 时 `BatchOutput` 每个响应后 flush（可通过管道交互式查询），有 `--buffer` 时走 `BufWriter` 块缓冲。换行模式下仅剥离行尾 `\n` 与紧邻其前的 `\r`，不修剪其它空白、不跳过空行（`--batch`/`--batch-check` 遇空行输出 ` missing\n`，`--batch-command` 遇空行以 `fatal: empty command in input` 失败，退出码 128）；非 UTF-8 输入行不会中止 batch，`build_batch_object` 对其直接输出原样字节 + ` missing`（ref、对象 id 与 tree 条目名均为 UTF-8，无法命中对象）。`--batch-command` 从 stdin 逐行解析命令 `info <object>`（同 --batch-check）/ `contents <object>`（同 --batch），复用 `build_batch_object`；`flush` 在无 `--buffer` 时报 `LBR-CLI-002`，加 `--buffer` 则有效（与 Git 一致：命令先排队，遇 `flush` 依序执行并 flush 输出，EOF 时执行剩余；内存随排队命令行增长而非对象内容）；未知命令（含非 UTF-8 命令字）报错。`--buffer` 不配合任何 batch 模式时报 `LBR-CLI-002`。`--batch-all-objects`（配合 `--batch`/`--batch-check`）以 `collect_all_object_ids`（loose objects/AB/CDEF + 解析 objects/pack/*.idx，去重并按 id 排序）替代 stdin 列表；缺 mode 时报 `LBR-CLI-002`。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | `-e` 已支持，且 `-e --json`/`--machine` 输出 `{ exists: bool }`（见下方已实现行） | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 |
| ✅ 已实现 | `cat-file -e --json`/`--machine` 输出 `{ exists: bool }` 信封（`mode: "exists"`），同时保留 `-e` 的退出码语义：对象存在 exit 0、格式正确但缺失 exit 1（JSON 仍写到 stdout）、非法对象名 exit 129（`LBR-CLI-003`，`resolve_object_safe`，与非 JSON `-e` 路径一致，是 Libra 标准 invalid-target 码，与 Git 的 128 有意不同）。带集成测试 `test_cat_file_exist_check_json`。 | — |
| ✅ 已实现（部分） | Batch mode `--batch-check` | 从 stdin 逐行读对象名，输出 `<sha> <type> <size>`，无法解析/不存在时输出 `<input> missing`；ref 或对象库读取失败、损坏会 fail closed 并保留稳定错误码。支持可选 `=<format>` 原子展开（`%(objectname)`/`%(objecttype)`/`%(objectsize)`）。带 stdin 集成测试。 |
| ✅ 已实现（部分） | Batch mode `--batch` | 从 stdin 逐行读对象名，输出 `<sha> <type> <size>` + raw 对象内容 + 换行（二进制安全，单次缓冲写出），无法解析时输出 `<input> missing`；与 `--batch-check` 共享 `build_batch_object` 及同一 `=<format>` 原子展开。带 stdin 集成测试。 |
| ✅ 已实现（部分） | Batch mode `--batch-command` + `--buffer` | 从 stdin 逐行读命令：`info <object>`（header，同 --batch-check）/ `contents <object>`（header + 内容，同 --batch），复用 `build_batch_object`（含同一 `=<format>`）。无 `--buffer` 时 `flush` 报错且每命令即时写出并 flush；加 `--buffer` 时命令排队、`flush` 有效（依序执行排队命令并 flush 输出）、EOF 执行剩余（输出字节与非缓冲一致）。输入逐行流式读取，非 UTF-8 参数输出 `<input> missing`。`--buffer` 需 batch 模式否则报错。未知命令报错。带 stdin 集成测试（含 `--buffer`/`flush` 与无 batch 模式两例）。 |
| ✅ 已实现（部分） | Batch mode `--batch-all-objects` | 配合 `--batch`/`--batch-check`，用 `collect_all_object_ids`（loose objects/AB/CDEF + 解析 objects/pack/*.idx 的 `parse_index`，去重并按 id 排序）替代 stdin 对象列表；缺 `--batch`/`--batch-check` 时报 `LBR-CLI-002`。带集成测试。 |
| ✅ 已实现 | Batch mode `--follow-symlinks` / `--no-follow-symlinks` | CF-09 已实现：只读对象树跟随 `<tree-ish>:<path>` 内的符号链接（上限 40 跳），输出 `dangling`/`loop`/`notdir`/`symlink` 四种特殊形式（`-Z` 下以 NUL 分隔），index 形式 `:<path>` 不跟随，无 batch 模式时 `--follow-symlinks` 按 U 型拒绝。 |
| 兼容差异项 | 不支持 argument combination | 当前状态：LBR-CLI-002；Git/相关参数：129。 后续实现时需要补对应回归测试并同步兼容矩阵。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。


**`--separate-git-dir` 指针布局（2026-11-20，CL-23）：** `<worktree>/.libra` 为 `gitdir: <dir>` 指针文件时，`util::resolve_dot_libra_pointer` 解析真实元数据目录，仓库发现（`try_get_paths_full_with_storage_lookup`）、`info/*` 候选与 `alternates` 的 objects 解析都改读 `<dir>`。会写 ref 的子命令仍由 `CL-28` 默认拒绝。

- 2026-11-23（PM-14 / #1029）：`CatFileArgs` 新增第二位置参数；无模式且两个位置参数时走 `print_typed_object`——校验类型（`blob|tree|commit|tag`，否则 `LBR-CLI-002`），按 Git `odb_read_object_peeled` 语义剥附注标签、`tree` 请求把提交剥到其 tree，类型不符 `LBR-CLI-003`，最终写出原始字节（tree 为二进制）；模式标志与双位置同用的互斥校验先于全部模式分派（含 `--ai*`）。回归：`cat_file_type_object_form`（AC1–AC8）；`cat_file_test` 35/35。
- 2026-12-01（#537 CF-01 & CF-02，ADR-CF-02/03）：`CatFileArgs` 位置参数统一为 `objects: Vec<String>`（`[<TYPE>] <OBJECT>`），全部位置参数个数校验与 raw `<type> <object>` 模式收口到 `execute_safe` 返回 `CliResult<()>`：
  - CF-01：`<type> <object>` 先解析 `<object>`（失败 T 型 `Not a valid object name <object>` / `LBR-CLI-003` / 129），再严格校验区分大小写的 `<type>`（失败 D 型 `invalid object type "<type>"` / `LBR-CLI-002` / 128），再按 Git 规则剥离 tag 与 commit→tree（不可剥离 T 型 `libra cat-file <object>: bad file` / `LBR-CLI-003` / 129），`--json`/`--machine` 输出 `{"mode":"raw","object","object_type","hash","size","content_base64"}`；无模式 0 参保持 C 型 `<object> is required for Git object modes`，1 或 3+ 参报 U 型 `only two arguments allowed in <type> <object> mode, not <n>`，`-t`/`-s`/`-p`/`-e` 多于 1 参报 U 型 `too many arguments`。回归：`command::cat_file_test::cf01_*`（78 门）与 `command::cat_file::tests::cf01_args_accept_type_and_object`。
  - CF-02：`-e`/`-p`/`-t`/`-s` 缺对象报 U 型 `<object> required with '-<c>'`；`--batch`/`--batch-check`/`--batch-command`（含 `--batch-all-objects`）在读取 stdin 前拒绝任意位置参数，报 U 型 `batch modes take no arguments`（`LBR-CLI-002` / 129）；`--ai*` 忽略单位置参数（2+ 位置参数仍以 `LBR-CLI-002` 拒绝）。回归：`command::cat_file_test::cf02_*`（65 门）。
  - CF-06：新增 `--no-buffer`（与 `--buffer` 经 `overrides_with` 后者生效，`CatFileArgs::is_buffered`）；`--buffer`/`--no-buffer` 与 `--batch-all-objects` 无 batch 模式时按 Git 文案 U 型拒绝（`'--buffer' requires a batch mode` / `'--batch-all-objects' requires a batch mode`，`LBR-CLI-002` / 129）；`--batch-all-objects --batch-command` 改为 Xb 型显式拒绝（`LBR-UNSUPPORTED-001` / 128，提示指向 `COMPATIBILITY.md`）；`--batch-command` 非缓冲模式下的 `flush` 对齐 D 型（`fatal: flush is only for --buffer mode`，退出 128）。回归：`command::cat_file_test::cf06_*`（36 门）与 `command::cat_file::tests::cf06_*`（2 门）。
  - CF-07：新增 `-z`（仅输入 NUL 分隔）与 `-Z`（输入输出均 NUL 分隔，含 `--batch`/`contents` 内容之后，且 `-Z` 覆盖 `-z`），统一经 `read_batch_record` 与 `out_delim` 参数流式读写（NUL 模式下不修剪记录，保留嵌入换行）；无 batch 模式时 U 型拒绝（`'-z' requires a batch mode` / `'-Z' requires a batch mode`，`LBR-CLI-002` / 129）。回归：`command::cat_file_test::cf07_*`（22 门）与 `command::cat_file::tests::cf07_*`（3 门）。
  - CF-03（ADR-CF-04）：`crates/libra-core/src/utils/util.rs` 新增 `ObjectSpecOptions { auto_merge, relative_tree_path }`、`resolve_object_spec_with_options_typed` 与共享 `repo_relative_spec_path`；`cat-file`（`resolve_object_safe`）与 `rev-parse`（三处调用点）显式启用 `relative_tree_path: true`，解析前导 `./`/`../` 相对当前目录（越界拒绝，非前导 `.`/`..` 继续拒绝，其它未启用消费者行为不变）。回归：`command::cat_file_test::cf03_*`（22 门）、`command::rev_parse_test::cf03_rev_parse_relative_tree_path` 与 `utils::util::test::cf03_*`（4 门）。
  - CF-04（ADR-CF-05）：`run_batch` 换行模式仅剥离紧邻 `\n` 的 `\r`，不再修剪空白、不再跳过空行（空行输出 ` missing\n`，首尾空白保留在对象名中）。回归：`command::cat_file_test::cf04_*`（5 门）。
  - CF-05（ADR-CF-06）：新增 `parse_batch_command_line` 取代原 `trim_batch_line`/`split_batch_command`，按 Git `batch_objects_command` 命令表（`contents`/`info`/`flush`）逐行校验：六类输入错误（`empty command in input`、`whitespace before command: '<line>'`、`unknown command: '<line>'`、`info requires arguments`/`contents requires arguments`、`flush takes no arguments`、`flush is only for --buffer mode`）均以 D 型（`fatal:`、`LBR-CLI-002`、退出码 128）终止，之前有效行的响应按缓冲规则刷出；`contents`/`info` 参数为单个空格之后的原样字节（不修剪）；`mailmap`/`remote-object-info` 按未知命令拒绝（DEFER-CF-03）。回归：`command::cat_file_test::cf05_*`（52 门）与 `gate_set`。
  - CF-09（ADR-CF-08）：新增 `--follow-symlinks` / `--no-follow-symlinks`（`overrides_with` 后者生效，单独 `--no-follow-symlinks` 不触发 batch 前置条件；无 batch 模式给 `--follow-symlinks` 按 U 型拒绝 `'--follow-symlinks' requires a batch mode`）。在 `cat_file.rs` 内实现只读对象树跟随算法 `resolve_tree_entry_follow_symlinks` 与 `split_next_path_component`（复用 `util::split_tree_path_spec`、`util::repo_relative_spec_path`、`util::resolve_tree_ish_with_auto_merge_typed`），上限 40 跳，不跟随 `:<path>` index 形式、不访问工作区文件系统，支持 `dangling`/`loop`/`notdir`/`symlink` 四种特殊输出及 `-Z` NUL 分隔。回归：`command::cat_file_test::cf09_*`（37 门）与 `command::cat_file::tests::cf09_*`（5 门）。
  - CF-10（ADR-CF-09）：在 `CatFileArgs` 中以 `hide = true` 显式分类 8 个未实现的 Git 选项（`--textconv`、`--filters`、`--path`、`--use-mailmap`、`--mailmap`、`--filter`、`--allow-unknown-type`、`--unordered`），在 `execute_safe` 入口处先于其它校验和 stdin 读取以 X 型拒绝（`LBR-UNSUPPORTED-001`、退出 128、`option '<flag>' is not supported by libra cat-file`，提示指向 `COMPATIBILITY.md`）；六个选择 Git 默认行为的否定形式（`--no-use-mailmap`、`--no-mailmap`、`--no-unordered`、`--no-filter`、`--no-path`、`--no-allow-unknown-type`）作为无操作接受。回归：`command::cat_file_test::cf10_*`（76 门）与 `command::cat_file::tests::cf10_args_hidden_unsupported_parse`（1 门）。
  - CF-08（ADR-CF-07）：在 `crates/libra-core/src/utils/util.rs` 新增 `ObjectSpecResolution { id, mode }` 及 `resolve_object_spec_with_options_context_typed` 保留 tree/index 路径条目的 6 位八进制 mode；`src/command/cat_file.rs` 新增 `ParsedBatchFormat` / `parse_batch_format`（在读取 stdin 前预检：`%(objectname)`、`%(objecttype)`、`%(objectsize)`、`%(objectmode)`、`%(rest)`、`%%`；`%(deltabase)`/`%(objectsize:disk)` 按 Xb 型以 `LBR-UNSUPPORTED-001`/128 拒绝；未知或未闭合原子按 Db 型以 `bad cat-file format: …`/`LBR-CLI-002`/128 拒绝）、`split_batch_rest`（仅在格式含真实 `%(rest)` 时，于 UTF-8 校验前按首个 `0x20`/`0x09` 字节切分并跳过连续空格/制表符，保留原始字节 `rest`；`--batch-command` 与 `--batch-all-objects` 传空）与 `format_batch_line_bytes`。回归：`command::cat_file_test::cf08_*`（56 门）与 `command::cat_file::tests::cf08_*`（8 门）。
  - 2026-12-04（`CS-21a` / #1032）：核验并固化空输入行语义（`--batch`/`--batch-check` 输出 ` missing\n`，`--batch-command` 以 `empty command in input` 失败且严格 SNAP-EQ，`--batch-command --buffer` `info <oid>`/`flush` size 与 `cat-file -s` 一致），补齐 `--help` 与开发文档空行陈述。回归：`command::cat_file_test::cat_file_batch_empty_line_missing`（AC1–AC5）与 `command::cat_file::tests::*`。
- 2026-12-06（Wave AE `CSN-03` / `#758`，关闭 `DEFER-PM-07`）：接入 `refs/replace/*` 与 `GIT_REPLACE_REF_BASE` 对象替换解析，并受全局 `--no-replace-objects` 与 `GIT_NO_REPLACE_OBJECTS` 控制。
## Wave AF（2026-12-07，`PLM-02` / `#537` 收口）

- 关闭 `DEFER-CF-01..04/06` 与 `CF-11`：实现 `%(deltabase)`、`%(objectsize:disk)`、`--textconv`/`--filters`/`--path`、`--use-mailmap`/`--mailmap`/`--no-use-mailmap`、`--filter`、`--unordered`、`--allow-unknown-type`、空 `--batch`/`--batch-check`、`--batch-all-objects --batch-command`、`mailmap`/`remote-object-info` 动词与 `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT`。
