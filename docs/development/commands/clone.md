# `libra clone` 开发设计

## 命令实现目标

`libra clone` 的目标是从本地、SSH、HTTPS 或 Libra cloud 来源创建新仓库，并初始化对象、refs、配置和工作区。Mega2 代码视图由 `is_mega2_code_view_url` 识别：只对 `http`/`https`/`ssh` 且路径含 `/project/` 与 `.git`、不含 `/.traces/` 的地址生效。这类 `--mirror` 在 fetch 前写入 `+refs/heads/*:refs/heads/*`，因此不会把 `refs/libra/traces` 放进 want。普通 Git 与本地路径镜像仍写 `+refs/*:refs/*`。`is_traces_locator_url` 在远程发现之前拒绝 `/.traces/`，错误是 `CloneError::TracesLocatorRefused`。默认非镜像 fetch 本来就只映射 `refs/heads/*` 与 `refs/mr/*`，裸克隆同样不选取 traces ref。当前实现覆盖 Git 远程浅克隆（`--depth`；本地 Libra 源 fail-closed，见 P0-03）、单分支克隆（`--single-branch`）、裸仓库（`--bare`）、分支检出（`-b/--branch`）、URL 脱敏和安全边界检查，并已于 Wave AF/AG/AH 重开并交付递归子模块克隆（`--recurse-submodules`）与 cone 稀疏克隆（`--sparse`）；origin 命名 `-o`、引用仓库 `--reference`/`--shared`/`--dissociate`、镜像 `--mirror`、以及局部克隆过滤 `--filter` 与浅历史 `--shallow-since`/`--shallow-exclude`（见下）均已处理。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`--ref-storage-format=sqlite` 接受（no-op，Libra 引用存于 SQLite）；`files`/`reftable` 以 `LBR-UNSUPPORTED-001` 拒绝、未知格式 `LBR-CLI-002`；`rev-parse --show-ref-storage-format` 输出 `sqlite`（intentionally-different）。`--depth` 对能协商 shallow boundary 的 Git 远程 supported；本地 Libra 源不能声明 shallow boundary，`clone --depth` 经 fetch 层在对象传输前返回 `LBR-REPO-002`、不创建 broken target（PD-06 决策维持 fail-closed 为终态，见 _compatibility.md D20）。`--single-branch`/`--no-single-branch`（toggle，`--no-single-branch` 撤销 `--single-branch`，last-wins，默认克隆所有分支故单独为 no-op）、`-n`/`--no-checkout`（克隆后不检出 HEAD 到工作区，仍设置 objects/refs/HEAD）、`-c`/`--config <key=value>`（可重复写入新仓库配置；`clone.defaultRemoteName` 在初始 fetch 前生效，`--origin` 优先；空键 `LBR-CLI-002`）、`--revision <REV>`（只克隆指定修订并检出游离 HEAD，不建本地分支/标签/tracking 引用、不写 `remote.<n>.fetch`；与 `--branch`/`--mirror` 互斥）、`--separate-git-dir <DIR>`（克隆完成后把 `.libra` 元数据迁移到 `<DIR>` 并在工作区留下 `gitdir:` 指针文件；与 `--bare`/`--mirror` 互斥，ADR-CL-05）、`-o`/`--origin <NAME>`（标准克隆用 NAME 命名远端及 `refs/remotes/<NAME>/*`，取代默认 `origin`；libra+cloud 克隆仍用 `origin`）、`--sparse`（Wave AH `CSR2-01`/`CFP-17` 重开 D10，初始化 cone 稀疏规则并持久化 `.libra/info/sparse-checkout`）、`--recurse-submodules`（Wave AF `GAW-04` / Wave AG `CFP-01` 重开 D4）supported。

- 当前矩阵明确仍是部分兼容；未覆盖的 Git surface 必须显式列在“还未实现的功能”。


## 设计方案

- HTTP(S) discovery 在无本地仓库时仍有效；协议版本读取使用 `ConfigKv::get_best_effort`，缺仓库按既定默认 v2 协商，不经要求本地 DB 的 panic 路径。HTTP v2/legacy fallback 测试在隔离空目录与配置夹具下运行。

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/clone.rs`。参数/子命令类型包括：`CloneArgs`；输出、错误或状态类型包括：`CloneOutput`、`CloudCloneSiteOutput`、`CloneError`；主要执行函数包括：`execute`、`execute_safe`。
- 源码意图：源码模块注释说明该命令会解析 URL、通过协议客户端获取对象、检出工作树，并写入初始 refs/config；执行层生成 `CloneOutput`，渲染层按 `OutputConfig` 输出。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；引用路径会读取或更新 SQLite refs、HEAD 与 reflog；网络路径会解析 remote 配置、协商协议并处理 pack/idx 数据；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。
- 本地路径（`/path` 或 `file://`，包括本地 Git 与本地 Libra 源）的 pack 编码复用 `crate::internal::pack_writer::encode_pack_bytes`（ADR-CLH-01，issues/496）：本地传输与 `repack`/`pack-objects`/`maintenance` 共用同一编码器，避免修复前 `local_client.rs` 内嵌副本在对象数超过有界通道容量时于 “Fetching objects” 死锁（0% CPU）。
- Issue #1264 源形式复核：工作树根目录、路径本身的 `.git` 目录与 separate-gitdir `.git` gitfile 都经既有 `resolve_repo_gitdir` / `read_gitdir_file` 只读打开；相对 `gitdir:` 目标相对于 gitfile，不能为普通路径去掉真实 Git 目录的 `.git` 后缀。克隆只向新目标导入 objects/refs、构建 index 并物化工作树，不在源创建 `.libra` 或修改源 index/worktree；`clone --no-local --depth=2 <src>/.git` 走 Git shallow 协商，本地 Libra 源独立的 depth 行为不变。回归 `issue1264_clone_git_directory_and_gitfile_sources` 比较完整/浅历史、objects、refs、index、工作树与源快照，并覆盖失效 gitfile。没有加入向上搜索父目录或任意仓库发现。
- 本地 Libra 混合布局（Issue #1280）：`LocalClient::from_path` 只有在不存在有效 `.libra` storage 时才把带 root `objects/` 的目录识别为 root bare 源。因此同一目录兼有 `.libra` 与 root bare store 时，`repo_path`、discovery、reachable walk 及默认 local-object adoption 统一使用 `.libra` 的 refs/HEAD/objects，root store 保持只读且被遮蔽。普通 worktree 与纯 bare 分支不变；此 guard 不重排 `.git`/gitfile 优先级，也不改远端传输。命令回归为 `clone_mixed_libra_worktree_shadows_root_bare_store`，覆盖默认、bare、no-local、fetch、对象闭包、HEAD/refs 与源不变性；当前切片的 Rust 验证状态见 `docs/development/plan/issues/1280.md`。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/clone.rs"]
    B --> C["参数模型<br/>CloneArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>RemoteConfig / D1Client / Storage / StorageExt"]
    D --> F["输出与错误<br/>CloneOutput / CloudCloneSiteOutput / CloneError"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`RemoteConfig`（remote URL、refspec 和凭据配置）；pack / idx 对象（传输包、索引、delta 和完整性校验）；`D1Client`（Cloudflare D1 元数据读写）；`Storage` / `StorageExt`（对象存储抽象，覆盖本地、remote 和 publish 存储）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`Branch` / branch store（SQLite refs 上的分支读写、过滤和上游关系）；`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`Tree`（由索引或对象遍历生成的目录树对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`TreeItem` / `TreeItemMode`（tree 中的路径项和 mode）；`ReflogContext` / `with_reflog`（SQLite reflog 写入和动作记录）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 配置 schema 保护（MIG-04，更新 P0-12 的 CLI preflight 描述）：dispatch 前通过 `utils::client_storage::inspect_configuration_schema_issues` 只读检查 GlobalConfig 与 SystemConfig 的角色化元数据。当前 manifest 已知的 Repository-only receipt 不造成配置 future；真正配置 future 或未注册／名称不匹配的 receipt 在命令需要该作用域时以 `LBR-CONFIG-001`（category `config`，exit 128）fail-closed。完整 process/repo-local storage 配置可使 GlobalConfig 不再必需（`cloud` 还需满足 D1 配置），但不能豁免 SystemConfig 问题。`--offline` 或 `LIBRA_READ_POLICY=offline` / `LIBRA_READ_POLICY=local` 仅用于明确的本地对象访问，warning 一次，不授权远端同步。诊断保留二进制路径／版本、配置 DB 路径、当前／支持版本，并标明 scope/ledger/reason，不输出配置值、未信任 receipt 名称或 `vault.env.*` secret。`install_command` 字段仅含只读指引。请原样保留当前二进制文件、安装目录、所有配置库、状态文件和仓库。核实最初的安装来源后，联系可信的 Libra 支持渠道，单独申请批准版本变更或恢复操作。此状态下不提供安装命令。回归测试：`compat_global_config_schema_future`。完整契约见 [config 设计](config.md)、[role map](../internal/database-migration-scope.md) 与[用户 clone 文档](../../commands/clone.md)；旧 Global helper 仍用于既有 cascade 路径，不代表 CLI preflight 仍是 Global-only。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-01-25 `3703bfab`（`feat(clone): add --depth parameter for shallow clone (#165)`）：基础实现节点：add --depth parameter for shallow clone (#165)；当前实现的主要轮廓可追溯到该提交。
- 2026-06-04 `98e5f47b`（`feat(clone): atomic remote/branch config write and credential redaction`）：功能演进：atomic remote/branch config write and credential redaction；该节点扩展了当前命令可用的参数或行为。
- 2026-06-04 `d03e2902`（`feat(clone): add --filter partial clone with promisor config`）：该提交曾引入**真正的** `--filter` partial clone 与 promisor 配置，但随后被回退。**当前 `CloneArgs` 重新加入了 `filter` 字段，但作为接受式 no-op**（libra 无 partial-clone/promisor 支持 → 忽略 + 告警、不应用该优化、仅按 `--depth` 限定；云端拒绝），而非真正的 partial clone；clone.rs 仍无 promisor 逻辑。详见下方“还未实现的功能”缺口表中 `--filter`/`--shallow-since`/`--shallow-exclude` 的 ✅ no-op 行。
- 2026-06-07 `38e31be2`（`fix(clone): close compatibility plan gaps`）：实现修正：close compatibility plan gaps；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 2026-07-09 P0-03：`clone --depth` 指向本地 Libra 源时 fail-closed（`fetch::FetchError::UnsupportedShallowLocalLibra` → `LBR-REPO-002`），避免本地源按 depth 截断 commit 但不写 `.libra/shallow` 造成缺父提交仓库；测试 `compat_clone_shallow_integrity::clone_depth_from_local_libra_source_fails_without_broken_target`。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。
- 2026-12-08 Wave AH（`CSR2-01`/`CFP-17`）：`clone --sparse` 接入 `.libra/info/sparse-checkout`、`sparse-checkout` 子命令、广义部分克隆合并与 `GIT_TRACE2_PERF` `promisor`/`fetch_count`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/clone.md`。
- Synopsis：`libra clone [OPTIONS] <REMOTE_REPO> [LOCAL_PATH]`。
- 公开参数/子命令包括：`<REMOTE_REPO>` (required)、`[LOCAL_PATH]`、`-b, --branch <BRANCH>`、`--single-branch`、`--no-single-branch`、`--bare`、`-l, --local`、`--no-local`、`--depth <N>`、`--reject-shallow`/`--no-reject-shallow`、`--reference <repo>`、`--reference-if-able <repo>`、`--shared`/`-s`、`--dissociate`、`--mirror`、`--sparse`、`--filter <spec>`、`--shallow-since <date>`、`--shallow-exclude <rev>`、`--tags`/`--no-tags`、`--no-progress`、`-n`/`--no-checkout`、`--separate-git-dir <DIR>`、`-o, --origin <NAME>`、`--recurse-submodules`（其中 `--reference`/`--reference-if-able`/`--shared`/`--dissociate` 已于 Wave AG `CFP-14` 实现真实 alternates 登记与 fetch 协商，`--mirror` 写入 `remote.<name>.mirror=true` 与 `remote.<name>.fetch`，详见下方说明）。`-o`/`--origin` 在标准路径用 `remote_name` 命名远端（`RemoteConfig.name`），经 `setup_repository` 传导到 `refs/remotes/<name>/*`、`branch.<b>.remote`、`remote.<name>.url` 与 `tagOpt`；cloud 路径固定 `origin`。`--no-checkout` 把普通路径 `setup_repository` 的 `checkout_worktree` 设为 `!args.bare && !args.no_checkout`（并同步抑制 “Checking out working copy” 消息），cloud-publish 路径把工作区 `restore` 块包进 `if !args.no_checkout`；objects/refs/HEAD 仍设置，仅跳过工作区检出。`--no-progress` 经 `fetch::apply_no_progress` 把传给 clone fetch（`fetch::fetch_repository_with_result`）的 child output 的 `progress` 强制为 `ProgressMode::None`，抑制 “Receiving objects” 进度条，对齐 `git clone --no-progress`。`--progress` 是布尔开关：`rewrite_clone_progress_args` 在 clap 前把 `clone --progress` 改写为 `--progress=text`，避免全局 `--progress <MODE>` 吞掉 URL；若 `--progress` 后紧跟显式模式（`json`/`text`/`none`/`auto`），则保留旧的 `--progress=<MODE>` 语义；源目录若正好叫这些名字，须用 `--` 分隔。显式 `--progress=none` 与 `--no-progress` 均抑制进度。text 模式下若 stderr 被重定向（非 TTY），clone 在 fetch 成功后输出 `Receiving objects: 100%` 完成行；TTY 下由交互式 spinner 显示进度。CloneArgs 无 `Default` 派生，故 `no_progress: false`/`no_single_branch: false` 被加入全部 full-literal 构造点（src + test）。`--no-single-branch`（经 clap `overrides_with` 与 `--single-branch` 互为最后一个生效；读 `single_branch` 字段，`no_single_branch` 不直接读取）选择克隆所有分支，撤销先前的 `--single-branch`；默认即所有分支故单独为 no-op。单分支克隆经传输层（`single_branch && !local_clone` 且未给 `--no-tags`/`--revision`）以 `TagFetchMode::AutoFollow` 只跟随指向已取回历史的标签，普通本地路径克隆与非单分支克隆保持 `TagFetchMode::All`（CLN-03，ADR-CLN-03）。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | `--depth` 仅对 Git shallow 协商路径支持，本地 Libra 源 fail-closed (`LBR-REPO-002`)；`--single-branch`/`--no-single-branch`(toggle) 支持；`--sparse` 已于 Wave AH (`CSR2-01`/`CFP-17`) 重开并支持 (see [docs/development/commands/_compatibility.md#d10-clone---sparse-与顶层-sparse-checkout-命令](docs/development/commands/_compatibility.md#d10-clone---sparse-与顶层-sparse-checkout-命令))；`--recurse-submodules` 已于 Wave AF (`GAW-04`) / Wave AG (`CFP-01`) 重开并支持 (see [docs/development/commands/_compatibility.md#d4-clone---recurse-submodules](docs/development/commands/_compatibility.md#d4-clone---recurse-submodules)) | P0-03 测试 `compat_clone_shallow_integrity` 固定本地 Libra 浅克隆不得留下 broken target；实现状态变化时同步 `_compatibility.md` 和测试证据。 |
| ✅ 已实现 | `objects_fetched` / `bytes_received` JSON 字段 | clone 改为调用 `fetch::fetch_repository_with_result` 捕获 `FetchRepositoryResult`（新增 `bytes_received` = fetch pack 字节数，`objects_fetched` = `pack_object_count`），写入 `CloneOutput.objects_fetched`/`bytes_received`（`Option<usize>`，`skip_serializing_if=Option::is_none`）。Git 源为 `Some(...)`；`libra+cloud://`（从 R2 下载索引对象而非 pack 流）为 `None`（省略）。带回归测试 `test_clone_json_reports_fetch_transfer_counts`。 |
| ✅ 已实现（Wave AH `CSR2-01` / `CFP-17`） | `--sparse`（cone 模式稀疏克隆与 `.libra/info/sparse-checkout` 持久化） | 重开并取代历史 D10 延后决策；`CloneArgs.sparse` 持久化 `core.sparseCheckout=true`、`core.sparseCheckoutCone=true` 与 `.libra/info/sparse-checkout`，仅物化顶层文件并对其余条目设置 `skip-worktree`，与顶层 `libra sparse-checkout`、`checkout`/`switch`/`reset`/`restore`/`merge`/`add`/`mv --sparse`/`rm --sparse` 协同工作。 |
| ✅ 已实现（Wave AF `GAW-04` / Wave AG `CFP-01`） | `--recurse-submodules` / `--recursive`（含 `=<pathspec>`） | 已从早期 `CLN-08` 显式拒绝重开并交付真实递归子模块克隆（含 `--no-recurse-submodules` 末次生效、`--shallow-submodules`、`--remote-submodules`、`--[no-]also-filter-submodules`、`clone.filterSubmodules`、`--reference-if-able` 子模块借用查找与 `-j`，见 [docs/development/commands/_compatibility.md#d4-clone---recurse-submodules](docs/development/commands/_compatibility.md#d4-clone---recurse-submodules)）。 |
| ✅ 已实现 | `-n`/`--no-checkout`（克隆后不检出工作区） | `CloneArgs.no_checkout`；普通路径把 `setup_repository` 的 `checkout_worktree` 从 `!args.bare` 改为 `!args.bare && !args.no_checkout`，cloud-publish 路径把 `restore` 检出块包进 `if !args.no_checkout`。objects/refs/HEAD 仍设置，仅跳过工作区 restore。带集成测试（`no_checkout_skips_working_tree`，本地克隆 + 正常克隆对照）。 |
| ✅ 已实现 | `--deps-of <path>` / `--deps-depth-limit <N>`（依赖过滤克隆，lore.md 3.2，intentionally-different） | `CloneArgs.deps_of: Vec<String>` / `deps_depth_limit: Option<usize>`（`--deps-of` `conflicts_with_all=[no_checkout,bare,mirror]`，`--deps-depth-limit requires=deps_of`；cloud 路径在 `validate_cloud_clone_option_compatibility` 硬拒）。全量 commit-safe checkout **之后**由 `apply_deps_of_view` 处理：fetch 隐含 `--notes`（`!args.deps_of.is_empty()` 传入 `fetch_repository_with_result`）导入 `refs/notes/deps`，`DependencyStore::transitive_closure(HEAD, roots, Forward, depth)` 算前向闭包，经 `sparse_include_pattern`（锚定 `/` + 转义 `\*?[]`）转成 include pattern 后 `SparseViewStore::replace` 设 sparse VIEW，并记 `remote.<name>.fetchNotesDeps=true`。**对象绝不 wire 过滤、全树在盘**（磁盘收窄延后 D18）；仅本地 Libra 源能旅行图（否则不设窄 VIEW、发响亮 warning，D17）；空图 absence-tolerant（VIEW=roots-only + warning，exit 0）。带集成测试（`clone_deps_of_scopes_view_but_keeps_commit_safe_full_checkout` 含改-add-commit 断言 out-of-closure 文件存活 + 元字符名 `a[1].txt` 证锚定转义、`clone_deps_of_depth_limit_*`、`clone_deps_of_empty_graph_*`、`clone_deps_of_is_rejected_for_cloud_sources`、`clone_deps_of_conflicts_with_no_checkout_and_bare`）。 |
| ✅ 已实现 | `-o`/`--origin <NAME>`（命名远端而非 `origin`） | `CloneArgs.origin: Option<String>`；标准路径用 `remote_name = args.origin.unwrap_or("origin")` 构造 `RemoteConfig.name`，`setup_repository` 据此写 `refs/remotes/<name>/*`、`branch.<b>.remote`、`remote.<name>.url`；`--no-tags` 的 `remote.<name>.tagOpt` 也用该名。libra+cloud 路径的 `cloud.origin.*` 为固定 schema，仍用 `origin`（已在 help 与文档说明）。带集成测试（`origin_flag_names_the_remote`）。 |
| ✅ 已实现（CL-08：本地 Libra 源 `adopt_local_objects` 硬链接对象存储，失败回退复制；`--local` 失败即 `LBR-IO-002`；`--no-local` 走复制） | `-l`/`--local` 与 `--no-local` | 接受式 no-op（`CloneArgs.local`/`no_local`，`overrides_with` 互斥、last-wins，无 execute 逻辑）：git `--local` 请求本地优化（复制/硬链接代替传输）、`--no-local` 强制走传输避免硬链接。libra **从不硬链接**（始终复制），且读取本地源的方式由源类型决定（本地 Libra 源直接读对象，本地 Git 源经 `LocalClient` **进程内**读取其 refs 与对象，不依赖系统 `git-upload-pack`）而非这两个 flag，故均按 no-op 接受、不影响结果。本地源 clone 用任一形式均成功（带集成测试 `test_clone_local_flag_accepted_for_local_source`）。 |
| ✅ 已实现 | `--reject-shallow` / `--no-reject-shallow`（互为开关，后出现者生效；单独 `--no-reject-shallow` 为默认 no-op） | 拒绝未经请求即变浅的克隆（即源仓库为浅克隆），对齐 `git clone --reject-shallow`。fetch 后在新仓库 cwd 下读 `.libra/shallow`，纯判定 `clone_should_reject_shallow(reject, is_shallow, depth) = reject && is_shallow && depth.is_none()`；命中则恢复 cwd 后返回 `CloneError::RejectShallow`（exit 128），由既有 `cleanup_failed_clone` 删除半成品。**相对 Git 收窄**：Git 拒绝浅 SOURCE 与 `--depth` 无关，但 libra 无协议信号区分源浅与 `--depth` 浅（都只留 `.libra/shallow`），故对支持 shallow 协商的远程，带 `--depth` 时不触发 post-fetch reject。P0-03 另行收紧本地 Libra 源：该源根本不能声明 shallow boundary，`--depth` 在对象传输前返回 `LBR-REPO-002`，不进入上述 post-fetch 判断。带纯单元测试（判定四组合）+ 集成测试（正常源放行、本地 Libra `--depth` fail-closed）。 |
| ✅ 已实现（Wave AG `CFP-14`） | `--reference <repo>`/`--reference-if-able <repo>`/`--shared`/`-s`/`--dissociate` | `resolve_clone_reference_objects` 解析并去重全部裸仓/非裸仓/gitfile 引用对象库（可多次指定并与 `-s` 去重）；未指定 `--dissociate` 时写入 `objects/info/alternates`（`--no-local` 下亦保留借用）并经 `fetch` 侧 `apply_alternates_to_negotiation` 参与对象协商；`--reference-if-able` 对不可用引用静默跳过；`--dissociate` 保持目标仓自包含且不留下 `objects/info/alternates`（含 `--local --dissociate` 场景不复制本地源继承的 alternates）。 |
| ✅ 已实现 | `--mirror` | 隐含 `--bare`（`execute_safe` 入口设 `args.bare=true`）。生产路径通过 `persist_clone_config_entries` 写入 `remote.<name>.url`、`remote.<name>.mirror=true` 与 `remote.<name>.fetch`（普通远端为 `+refs/*:refs/*`，Mega2 代码视图远端经 `mirror_fetch_refspec` 写 `+refs/heads/*:refs/heads/*` 并排除 `refs/libra/traces`），随后按镜像 refspec 原样抓取全部广告命名空间并由 `setup_mirror_repository` 设置 `HEAD`（不含 `refs/remotes/*` tracking ref；仅 `#[cfg(test)]` 遗留单测辅助函数 `normalize_mirror_refs` 保留旧式 tracking 提升语义用于单元测试）。`--single-branch [--branch <name>] --mirror`（`CFP-12`）将镜像范围收窄至指定分支。 |
| ✅ 部分实现 + 接受式 no-op | `--filter <spec>`、`--shallow-since <date>`、`--shallow-exclude <rev>` | `--filter=blob:none` 已实现（本地传输只传提交/tree，写 `remote.<n>.promisor`/`partialclonefilter`/`extensions.partialClone`，缺对象按需拉取）；`combine:blob:none+tree:1` 与 `--filter=tree:1 --filter=blob:none` 只传提交与根 tree；其余 filter 规格 fail-closed（`LBR-UNSUPPORTED-001`），`sparse:oid=` 实现稀疏过滤（全提交/tree + 命中规则的 blob，缺对象按需拉取）；远端不广告 `filter` 时回退完整克隆。对 Git 远程：按 no-op 接受、忽略该优化（克隆仍取回这些 flag 本会裁剪的内容，仅在同时给出 `--depth` 时按 `--depth` 限定；不带 `--depth` 即完整克隆——被过滤/浅克隆结果的正确超集），每个给出的 flag 经 `unsupported_fetch_optimization_warnings` 追加一条 warning（进 `CloneOutput.warnings`，human+JSON）——与 Git 在服务器不支持 `--filter` 时告警回退到完整克隆一致。`--filter`/`--shallow-since` 为 `Option<String>`，`--shallow-exclude` 为 `Vec<String>`（可多次）。对 `libra+cloud://`：与 `--depth` 一样**拒绝**（`validate_cloud_clone_option_compatibility`，云恢复必须下载完整对象集）。带集成测试 `test_clone_unsupported_fetch_optimizations_warn_and_full_clone` + 3 个 cloud 拒绝单测。 |
| 兼容差异项 | Malformed URL or 不支持 scheme | 原始对照：LBR-CLI-003；相关参数/替代：129；当前说明："check the clone URL or scheme"。 后续实现时需要补对应回归测试并同步兼容矩阵。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。
- 2026-12-01（#530 CLN-02，ADR-CLN-02）：`-b`/`--branch <NAME>` 新增 `CloneStartPoint`（`Default`/`Branch`/`Tag`），经 `resolve_clone_branch_arg` 先查 `refs/heads/<NAME>` 再查 `refs/tags/<NAME>`（不接受完整 `refs/...` 名称；`--mirror` 维持现状）。tag 起点经 `peel_tag_to_commit_oid` 剥离附注 tag 到目标提交，在 SQLite 与 Redb 双后端的 `setup_repository` 中均将 `HEAD` 写为分离状态（仅写 `HEAD` reflog、不建本地分支、不写 `branch.*` 配置），`--bare`/`--no-checkout` 同理；`SetupResult` 新增 `detached_head: bool` 以在 `branch: null` 时抑制空仓库警告；同步更新 `src/utils/convert.rs` 调用点。测试：`cln02_*` 15 个集成门与 `cln02_gate_set`。
- 2026-12-01（#530 CLN-04，ADR-CLN-03/04）：`--single-branch -b <tag>` 通过 `clone_fetch_branch` 与 SQLite/Redb 双后端 `setup_repository` 写入 `+refs/tags/<tag>:refs/tags/<tag>`、不建 `refs/remotes/*` 跟踪引用，`--no-tags` 下仍写入起点 tag（附注 tag 同样记录 `+refs/tags/<tag>:refs/tags/<tag>`），并配合 CLN-01 使后续 `libra fetch` 能更新起点 tag（且 `--no-tags` 仅更新起点 tag）。测试：`cln04_*` 8 个集成门与 `gate_set`。
- 2026-12-01（#530 CLN-05，ADR-CLN-05）：新增 `--bundle-uri=<uri>` / `--no-bundle-uri`（可重复，后者胜出）与 `CloneOutput.bundle_uri`（`CloneBundleUriOutput`），与 `--depth`/`--shallow-since`/`--shallow-exclude` 在发现与建目录前按 U 型互斥拒绝（`LBR-CLI-002` / 129）；`src/command/bundle.rs::bundle_uri` 与 `install_bundle_pack_verified` 以 `O_NONBLOCK` + `fstat` 普通文件校验（无 pre-open `fs::metadata` TOCTOU）和 `MAX_BUNDLE_BYTES` 有界读取本地与 `file://` 单个 bundle，在 `PackInstallLock` 内逐对象校验直接引用与对象类型并即时移除不完整 pack，凭据经 `redact_url_credentials` 脱敏。测试：`command::clone_test::cln05_*`（106 门）与 `command::bundle::bundle_uri::tests::cln05_*`（6 门）。
- 2026-12-02（#530 CLN-06，ADR-CLN-06）：`src/command/bundle.rs::bundle_uri::apply_bundle_uri` 扩展支持 bundle list：先窥视文件前缀区分 bundle 与列表（列表 ≤ 1 MiB），严格解析 `[bundle]`（默认 `version = 1`、`mode = all`）与 `[bundle "<id>"]`，按列表目录解析相对 URI 并按规范化绝对路径去重（≤ 1024 条），采用头部先行（每条 ≤ 1 MiB）、单 bundle 缓冲与共享 4 GiB 累计读预算（`ReadBudget`）；支持 `all` 多轮实时对象库前置条件检查、`any` 顺序跳过不可应用条目，以及 `heuristic = creationToken` 的 Git 式降序回溯调度（不写 `fetch.bundle*`，嵌套列表按非 bundle 告警，thin bundle 按解包失败告警并跳过）。测试：`command::clone_test::cln06_*`（21 门）与 `command::bundle::bundle_uri::tests::cln06_*`（8 门）。
- 2026-12-02（#530 CLN-07，ADR-CLN-07）：`fetch::fetch_repository_with_result` 新增 `bundle_verification: Option<&BundleVerification>` 参数（`fetch`/`pull` 传 `None`，`clone` 传入 CLN-05/06 校验产出的 `BundleVerification`）；`apply_bundle_verification_to_negotiation` 将已校验 head 追加至 `have` 并以 O(1) 集合查询剪枝位于已保留对象集合中的 want（不重走对象库），`AutoFollow` 经 `append_bundle_autofollow_tag_wants` 保留不在 bundle 中的附注 tag 对象；want 为空时跳过 `fetch_objects` 传输（`objects_fetched = 0`）并复用同一收尾路径更新 ref、持久化 tag 与生成 `fetch_head_records`；debug + `LIBRA_TEST=1` 下支持 `LIBRA_TEST_FETCH_NEGOTIATION_LOG` 观测点。测试：`command::clone_test::cln07_*`（11 门）与 `command::fetch::tests::cln07_*`（4 门）。
- 2026-12-02（#530 CLN-08，ADR-CLN-01/09）：`CloneArgs` 隐藏注册 `--recurse-submodules[=<pathspec>]`（别名 `--recursive`）与 `--no-recurse-submodules`（别名 `--no-recursive`），正反向互斥以后者胜出；正向选项在发现远端与建目录前以 X 型 `CliError::failure` + `LBR-UNSUPPORTED-001`（退出 128）拒绝，负向选项按默认接受。测试：`command::clone_test::cln08_*`（83 门）。
- 2026-12-02（#541 URM-05，ADR-UR-02）：`setup_repository` 的 SQLite（`Head::remote_current_result_with_conn`）与 Redb（`Head::remote_current_result_with_store`）双分支均将远端 HEAD 错误显式传播为脱敏的 `CloneError::RemoteHeadState`（`LBR-REPO-002` / `LBR-IO-001`，不 panic、不写 HEAD/分支/reflog、不泄露数据库路径或行内容），正常符号与缺失远端 HEAD 保持原行为。测试：`command::clone_test::urm05_corrupt_remote_head_error`。

## pkt-line boundary classification

The `clone` boundary maps detected pkt-line errors to `LBR-NET-002`, including
empty HTTP(S) discovery advertisements. Match `GitError::NetworkError(detail)`
using the shared `PKT_LINE_PROTOCOL_ERROR_PREFIX` on the raw detail, before
timeout or host-key heuristics. Object-transfer IO carriers, plus the
clone/ls-remote/pull discovery IO carriers, use `fetch::is_pkt_line_io_error`,
which compares a bounded Display prefix without allocating a second complete
message. Marker matching itself is O(prefix length); normal user-message
formatting still costs O(message length). Never classify using a formatted outer
error, a remote URL, case folding, trimming, or a substring search.

The same protocol classification and hint apply during object transfer, including
a truncated pkt-line header or payload. An ordinary IO failure without a pkt-line marker during discovery
remains `LBR-IO-001`; host-key diagnostic handling is described in the SSH section below.

Marker discovery/transfer-setup errors use the exact `check that the remote serves Git data and that a proxy has not altered the response`
hint. Non-marker network failures retain `LBR-NET-001`; clone discovery's ordinary
IO errors retain `LBR-IO-001`. Authentication, local metadata errors and existing
non-marker host-key handling follows the SSH section below. Other untyped discovery parsing
errors retain existing classification (DEFER-04). Shared strict ASCII-hex
validation and Git/SSH reader propagation are described below.

The default tests exercise all command conversions with raw carriers and parser
errors, preserve the fetch PacketRead no-hint contract, and prove empty
advertisements reach all four actual command handlers. The clone transfer case
checks both discovery requests and a POST containing the advertised wanted OID.
Its local HTTP fixture runs the production HttpsClient path; it does not exercise
TLS negotiation or certificate validation.

Pack completeness is separate from pkt-line framing: an incomplete pack ending
at a clean frame boundary keeps clone's existing `LBR-NET-001` transfer error and
network retry hint. Fetch and pull report that completeness failure as `LBR-NET-002`.

The prefix sink avoids allocating a full Display output itself; the Display
implementation (including OS-error formatting) or earlier diagnostic redaction
may still allocate. The two HTTP fixtures use a two-worker Tokio runtime so
synchronous configuration lookup does not stop the cached pool and server.

## Git and SSH advertisement frame boundaries

The Git/SSH pkt-line advertisement readers reject declared lengths `0001` through
`0003`, incomplete four-byte headers, and EOF inside a declared payload. Flush
`0000`, empty-payload `0004` and maximum-size `ffff` frames retain their behavior.
Their typed pkt-line errors classify as `LBR-NET-002` at the reader boundary;
ordinary transport IO and idle timeouts remain `LBR-NET-001` when classified.

During the `git://` object-fetch advertisement, fetch, clone and pull already
report these failures as `LBR-NET-002`, including a zero-byte advertisement. The
hint is `check that the remote serves Git data and that a proxy has not altered the response`.
Lengths 1–3 previously could panic; truncated advertisements previously returned
`LBR-NET-001` with a network/transfer hint. Git discovery now preserves these protocol errors through the command boundary.
SSH propagation and bounded cleanup are described below. All readers require
four ASCII hexadecimal header digits.

This advertisement is distinct from an upload-pack response after negotiation:
HTTP(S) discovery framing and empty upload-pack response classifications are unchanged.
Reader tests exercise local TCP object-fetch advertisements and public error
conversions. Separate command tests exercise malformed Git discovery and SSH
cleanup with local fixtures, not live OpenSSH authentication. Check the remote
Git service or proxy for malformed frames.

The shared `pkt_frame_payload_len` is called before allocating a non-flush payload.
`pkt_line_read_error` maps `UnexpectedEof` at the exact header/payload read into
`InvalidData` with a downcastable `PktLineError`; ordinary IO keeps its cause.
SSH retains its existing ordinary-read context. No duplicate frame-reason enum is
introduced. The private loops accept `AsyncRead + Unpin`; concrete TCP/child-stdout
callers remain unchanged. Only cfg(test) module helpers expose the reader to the
cross-client tests. No production visibility is broadened for tests.

The ten named PKT-08 gates cover both clients' invalid lower bounds, flush, empty
payload and upper bound plus paired payload/header EOF cases. The latter also pin
ordinary reset/idle-timeout classification. They execute the actual reader loop
with deterministic AsyncRead inputs, including a pending duplex stream for idle
timeout, and inspect the typed source before the public CliError conversion.
The invalid-length and two EOF gates also run actual local TCP GitClient::fetch_objects
advertisement reads, verify the service request and typed source, and convert each
result through public fetch/clone/pull errors. These are transport-plus-conversion
tests, not complete command or SSH-process tests. The additional PKT-13 gates cover shared ASCII-hex validation and actual
Git discovery command execution. The new per-frame
checks are O(1); existing advertisement collection still scales with input size.

## SSH advertisement error handling

SSH advertisement lengths `0001` through `0003`, incomplete headers (including
zero-byte EOF), and truncated payloads return `LBR-NET-002`. The fixed protocol
reason and marker are retained without captured SSH stdout/stderr.

An incomplete required discovery header has two prioritized exceptions. A recognized host-key
diagnostic with local SSH exit status 255 returns fixed verification guidance and
`LBR-NET-001`; this does not verify the remote fingerprint. A complete
`Permission denied (<method-list>)` diagnostic containing the exact `publickey`
method, direct exit status 255 and no stdout bytes returns the fixed public-key
message with `LBR-AUTH-002`. Because stderr can be forged, this code does not prove
why access was denied. All other missing advertisements remain `LBR-NET-002`, and
original SSH diagnostic text is hidden.

After an incomplete required header, Libra allows up to 100 milliseconds to
observe the SSH exit status, then requests termination if needed. Other read
errors request termination immediately. The status window, direct-child reap and
output collection share a two-second cleanup deadline. Protocol, typed host-trust,
and public-key authentication errors take precedence over secondary cleanup warnings. Ordinary IO
and timeout errors keep their transport classification and may include a fixed
local cleanup warning. Termination can change the observed exit status. This
does not promise cleanup of arbitrary descendant processes.

Clone places targeted host-verification guidance in its structured hints. The
other command boundaries retain fixed host guidance in the message and their
existing `LBR-NET-001` network hint. Human, JSON and machine diagnostics omit raw
captured remote stderr in either case.

The `git://` discovery and object-fetch paths preserve the listed frame errors as
`LBR-NET-002`. All asynchronous readers reject non-ASCII/non-hexadecimal headers
with fixed protocol reasons. HTTP(S) discovery/advertisement framing is unchanged.

## SSH authentication and captured diagnostics

Libra **always** invokes SSH transport with `BatchMode=yes`. Interactive
host-key confirmation is a separate Libra prompt enabled **only** in human
output mode (never `--json` or `--machine`) when `stdin`, `stdout`, and
`stderr` are all real TTYs (no environment override), when both Libra's policy
and OpenSSH's effective `ssh -G` policy for the same transport options resolve
to `ask`, when `UserKnownHostsFile` is not disabled (`none` or `/dev/null`),
and when neither `ProxyCommand` nor `ProxyJump` is active. On a first
connection to an unknown host, Libra runs bounded (`64 KiB` per stream)
`ssh -G` and `ssh-keyscan`, wire-validates each scanned key (`ssh-ed25519`,
`ssh-rsa`, `ecdsa-sha2-nistp256/384/521`), and binds each displayed algorithm
and SHA-256 fingerprint to its validated record: entering `yes` appends all
displayed validated keys, entering a single SHA-256 fingerprint (optional
case-insensitive `SHA256:` prefix, **case-sensitive** Base64 body, unique match
only) appends only that matching key, existing `known_hosts` bytes are
preserved, and rejecting, EOF, ambiguous/unmatched input, or a changed host key
fails closed (write I/O errors warn about possible partial writes and never
retry).
Libra never prompts for a private-key passphrase - load or unlock an encrypted
key in `ssh-agent` before retrying. For host trust, verify the fingerprint
through a trusted provider console or another trusted channel before accepting
or manually updating `~/.ssh/known_hosts`, or make a separate interactive SSH
connection and compare the displayed fingerprint. For example,
`ssh -T git@github.com` uses GitHub; use the actual repository SSH user, host
and port. Do not accept a fingerprint that has not been verified.

`ssh.strictHostKeyChecking` retains its existing `ask`, `yes`, `accept-new` and
`no` values. The effective policy is resolved in precedence order (ADR-HKT-02):
a non-empty `LIBRA_SSH_STRICT_HOST_KEY_CHECKING` environment variable, then
local `ssh.strictHostKeyChecking`, then global, then system, then the default
`ask`. Because clone starts outside any repository, an explicit global or system
policy is honored before the default `ask` takes over.
`ask` leaves that SSH option to the user's SSH configuration (OpenSSH's
effective `ssh -G` policy still governs whether Libra's prompt is eligible);
`BatchMode=yes` still prevents OpenSSH interactive decisions. Explicit values
are forwarded to SSH. Unreadable or corrupt config stores and invalid
`ssh.strictHostKeyChecking` values in any scope fail closed before spawning SSH
or `ssh-keyscan`, preserving config-error classification (`LBR-IO-001` for read
failures, `LBR-CLI-002` for invalid values) with the key name, scope, and
repair hint. Choose a host-trust policy appropriate to your repository.

SSH stderr is always captured, including in terminal sessions. It is drained
from process startup, retaining at most 64 KiB while counting and hashing the
remaining bytes. User-facing errors contain fixed text and a local exit status
when available. Raw remote stderr is neither printed nor logged. Debug diagnostics
contain only the status, total and retained byte counts, and a SHA-256 digest of
the collected stream. Failed or cancelled collection may prevent these metadata
from being reported; no completed digest is claimed in that case. Hashing work
is proportional to the number of bytes drained.

SSH reference advertisements and receive-pack responses each have a 16 MiB
aggregate limit. An oversized advertisement fails with `LBR-NET-001` and guidance
to use the repository’s HTTPS URL if available, or ask its maintainer to reduce refs. An oversized push response fails with `LBR-NET-001`
and guidance to push fewer refs; it is not accepted as a truncated success.
These limits can affect repositories with very large ref sets or updates. The
streamed fetch pack is not subject to this cap. A failed push response does not
prove that the server rolled back its refs: inspect the remote state before
retrying. Existing IO timeouts still apply.

After a complete discovery advertisement, Libra allows up to 100 milliseconds
for SSH to exit before requesting termination, within a two-second total
cleanup deadline. Captured-output tasks are cancelled when their owner exits or
their deadline expires, including when a descendant keeps a pipe open.

## SSH capture validation scope

The twelve named PKT-11 library gates retain the original plan names. They cover
fixed diagnostics and metadata-only tracing, both service argument lists, three
non-zero-exit paths, malformed-advertisement cleanup and all six capture paths
under stderr floods. The flood gate also covers retained-prefix/full-stream
digest accounting, collector cancellation, and oversized advertisement and push
response rejection. The host-trust gate covers native exit 255, typed primary
error preservation through a secondary cleanup warning, the internal discovery
carrier and an actual local fake-SSH clone command. Existing fetch/push CLI cases
retain their names and test human, JSON and machine output plus remote-ref safety.
The terminal gate uses a real local PTY. The passphrase gate creates an encrypted
local key without an agent and exercises a simulated SSH failure; it does not
claim live OpenSSH network authentication. Actual run IDs and results belong in
plan-20260901.md after execution; the existence of these tests is not acceptance.

### SSH host identity and diagnostic collection

SSH host identity changes retain a distinct fixed warning: the change may
indicate interception or legitimate key rotation. Verify the new fingerprint
through a trusted channel before replacing an existing known_hosts entry; do not
bypass host-key checking. Unknown and changed host keys both use LBR-NET-001,
but their fixed messages and guidance differ.

A stderr collection timeout does not by itself discard complete protocol output
and an observed local exit status. Non-zero exit status and primary read errors
still fail the operation. Unavailable diagnostics produce only a fixed debug
notice, without fabricated empty-stream counts or digests. Stdout collection or
process-wait failures retain their normal error handling.

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.

## Strict pkt-line headers

A pkt-line header must contain exactly four ASCII hexadecimal digits (`0`–`9`,
`a`–`f` or `A`–`F`). Fetch streaming, `git://` advertisements and SSH advertisements
reject leading signs such as `+004`, whitespace, non-hexadecimal text and invalid
UTF-8. These failures return `LBR-NET-002` (exit 128), with fixed reasons that do
not echo the header or payload. A peer that previously sent a signed or otherwise
nonconforming header must send four hexadecimal digits before retrying.

Git discovery also preserves protocol classification for lengths `0001`–`0003`,
missing or partial required headers and truncated payloads. The same discovery
classification reaches clone, fetch, pull, ls-remote and push. Check the remote
Git service or proxy response. Their existing structured error fields remain;
push retains its own protocol hint and the other commands retain theirs.

Flush `0000`, empty-data `0004` and maximum-length `ffff` frames keep their existing
meaning. Ordinary network errors and timeouts retain their existing categories.
An empty fetch data stream before any complete pack remains a network failure;
EOF after a completed pack keeps the existing success behavior. The SSH host-trust
exception, captured-diagnostic limits and cleanup deadlines described above remain.

## Header validation scope

The ten named PKT-13 gates retain the plan's original names. The shared header
decoder is used by the synchronous parser and all three asynchronous readers;
the bounded IO marker classifier has one implementation in `git_protocol`, with
a crate-visible fetch re-export for existing callers. Synchronous failure still
leaves the input untouched. Four-byte validation does constant work without
allocating or rendering peer bytes. Existing allocation and buffering behavior
is unchanged: SSH advertisements retain their 16 MiB cap; Git TCP advertisements
have no total-size cap.

Direct reader fixtures cover strict UTF-8/ASCII-hex errors, valid case variants,
flush/empty/maximum frames and typed CLI conversion. The Git discovery gate uses
14 malformed byte sequences across five real `execute_safe` command paths (70
cases), checking the service request, protocol reason, exact command hint, all
three renderings and tracking-ref safety. The server tasks and listeners are
bounded and cancelled on drop. Another gate exercises a real idle TCP peer to
preserve the ordinary network wrapper. Fetch no-echo and empty-stream cases use
`read_fetch_stream`; they are not fabricated marker-only errors. No new Cargo
target or shared test helper is introduced. These are local fixtures, not live
OpenSSH authentication;
actual execution and release acceptance are recorded in plan-20260901.md.

## Empty-repository discovery framing

An HTTP(S) advertisement that declares an empty repository still has all remaining
pkt-line frames checked. A malformed header, an unsupported length 1..3, or a truncated
payload after the zero object ID returns `LBR-NET-002` (exit 128), with a fixed
reason that does not echo the remote bytes. It is no longer reported as a
successful empty response. Check the remote Git service or proxy response before
retrying. Valid empty repositories, supported SHA-1/SHA-256 advertisements,
existing command hints and structured error fields retain their behavior.

This check reuses the shared pkt-line reader only before the zero-object-ID
early return. It preserves capability validation and earlier error precedence.
Each successful iteration consumes at least four bytes of the already buffered
response; work is linear in the remaining frames, using byte slices without
copying their payloads. Existing HTTP body buffering and transport limits are
unchanged. This is framing validation, not a new advertisement content grammar:
a missing final flush at a frame boundary and well-framed semantically unused
tail data retain their existing treatment. Git/SSH readers already validate the
framing of the advertisement buffer before calling the shared parser.

## Issue #577 SSH 公钥拒绝诊断

SSH discovery 在首个 pkt-line 标头零字节 EOF、直接 SSH 退出码255、无 stdout，
且完整 `Permission denied (<method-list>)` 含精确 `publickey` 方法时，保留带类型
错误并映射为 `LBR-AUTH-002`（exit 128）。host-key 分类优先；第二次
fetch-objects/send-pack 进程与其它坏帧继续走原协议分类。命令只输出固定消息及
固定 hint，指向 `https://libra.tools/en/docs/getting-started/ssh`，不输出原 stderr。
该启发式可被 stderr 伪造，因此只表示远端拒绝认证或授权，不断言具体原因。
迁移窗口从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚）；窗口内
自动化应同时接受该失败的 `LBR-AUTH-002` 与旧 `LBR-NET-002`。


## B3-07 capability-first wire kind

See the user-facing command page for capability-first discovery, `object-format=blake3` negotiation, and mismatch stable codes. Named tests: `parse_discovery_does_not_infer_sha256_from_64_hex`, `blake3_*_round_trip`, `protocol_object_format_mismatch_error_contract`.

## B3-12 local Git sha256 reject

See the user-facing `clone` page for the local-path Git `objectformat=sha256` reject (`LBR-CLI-002`), unknown/corrupt (`LBR-REPO-002`), and unreadable (`LBR-IO-001`) mappings. Network Git sha256 remains DEFER-B3-10. Named tests: `clone_rejects_sha256_git_source`, `clone_rejects_unknown_git_source_format`.


## Wave AC（2026-12-06，`CFP-08` / `CFP-12` / `CFP-15` / `CFP-16`）

- `CFP-08`（关闭 `DEFER-CL-06`、重开并闭环 D20/PD-06）：本地 Libra 源支持 `--depth`/`--unshallow`/`--revision`（含完整 OID `--revision` 与 `fatal: remote revision '<rev>' not found`），写入准确 `.libra/shallow` 边界。
- `CFP-12`：支持 `clone --single-branch [--branch] --mirror`。
- `CFP-15`：支持 `clone -c remote.<name>.fetch=<refspec>` 生效并持久化。
- `CFP-16`：分离 HEAD 源 `clone --single-branch` 不再生成 `_detached/*` 引用；空 `remote.<name>.fetch` 仅拉取 `HEAD`。
- 2026-12-06（Wave AE `CFP-10` / `#746`、`CFP-11` / `#748`）：支持通用重复 `--filter` 组合、`GIT_TRACE` `pack-objects --filter=combine` 日志行、网络传输 `--filter` 协商，以及 `sparse:oid=` 精确错误文案（`'main:no-such-name'`）与 Git/Libra/网络远端稀疏过滤器校验。
## Wave AF（2026-12-07，`GIC-13` / `CFP-07` / `CFP-13` / `GAW-04`）

- `GIC-13`（`#942`）：`CloneArgs.template` 透传至目标 `init`（`TC-3565`）。
- `CFP-07`（`#740`）：移除 `pointer_layout_permits`，持久化 `core.worktree`，并支持 `--reference` 与 `LocalClient::from_path` 的 gitfile 解析。
- `CFP-13`（`#750`）：支持 `--ref-storage-format=files|reftable|sqlite|redb`。
- `GAW-04`（`#552`）：交付 `--recurse-submodules`、`--shallow-submodules`、`--remote-submodules`、`--also-filter-submodules` 与 `-j` 递归子模块初始化更新。

## Wave AG & R261209-02（`CFP-01` / `CFP-09` / `CFP-14` / `#686`）

- `CFP-01`（`#530`）：`refs/bundles/*` SQLite/Redb 持久化、`fetch.bundleURI`/`fetch.bundleCreationToken`、有界流式 HTTP/HTTPS bundle URI + 嵌套列表 + SSRF 防护 + 服务端 v2 `bundle-uri`（`transfer.bundleURI=true`）、增量/thin bundle、`GIT_TRACE_PACKET`/`GIT_TRACE_PACKFILE`、bare clone 直接 `refs/heads/*` 映射（`DEFER-CLN-08`）、子模块过滤透传（`--[no-]also-filter-submodules`/`clone.filterSubmodules`/`--reference-if-able`）。
- `CFP-09`（`#744`）：`CloneArgs.upload_pack`（`-u`/`--upload-pack`）与 `remote.<name>.uploadpack` 持久化，覆盖 `local_client.rs` 与 `ssh_client.rs`。
- `CFP-14`（`#751`）：`--reference`/`--reference-if-able` 解除 `--no-local` 限制，支持 bare/non-bare、可重复去重（含 `-s`）、gitfile 解析、`apply_alternates_to_negotiation` 与 `--local --dissociate` 修复。
- `R261209-02`（`#686`）：`LocalClient` 在本地克隆/拉取路径读取并强制执行源仓库的 `uploadpack.allowfilter`、`uploadpackfilter.allow`、`uploadpackfilter.{blob:none,blob:limit,tree,object:type,sparse:oid,combine}.allow` 与 `uploadpackfilter.tree.maxDepth` 策略（仅在未配置任何策略键时保持兼容放行）；按需 promisor 懒拉取遵循严格级联 `promisor.quiet=true|false` 配置默认。
