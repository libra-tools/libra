# `libra maintenance` 开发设计

## 命令实现目标

`libra maintenance` 的目标是提供高级仓库维护任务入口，暴露 `run`、`register`、`unregister`、`status` 等子命令。实现需要在底层任务尚未完整支持时安全跳过，并把 commit-graph、prefetch 等具体任务状态明确列出。

## 对比 Git 与兼容性

- 兼容级别：`partial`。`run` / `register` / `unregister` / `status` / `start` / `stop` exposed；`start`/`stop` 安装/移除 OS 调度入口（macOS 写 launchd LaunchAgents plist，登录时自动加载；其他 Unix 写 cron 片段），调度目录可由 `LIBRA_MAINTENANCE_AGENT_DIR` 覆盖（测试用）。`commit-graph` task 现写出 Git 兼容 v1 commit-graph 文件（`build_commit_graph`：CGPH 头 + OIDF/OIDL/CDAT chunk + 拓扑 generation + 按仓库 hash kind 的 trailer（SHA-1 或 SHA-256）→ `.libra/objects/info/commit-graph`；octopus(>2 父)经 EDGE chunk（`GRAPH_EXTRA_EDGES_NEEDED`/`GRAPH_LAST_EDGE`）写出已支持；SHA-256 仓库写 32 字节 OID（OIDL/CDAT 按 `hash_len` 自适应）+ header hash version 2 + SHA-256 trailer 已支持；**blake3 仓库跳过该任务**——Git CGPH 无 blake3 `hash_version`，`run_commit_graph` 发 warning、不改 `objects/info/commit-graph*`，历史回退对象遍历）；`prefetch` task 现遍历 `ConfigKv::all_remote_configs()` 并复用 `fetch_repository_safe` 预取所有已配置远端（无远端时跳过；`--dry-run` 仅列出）——与 Git 不同：Libra 复用普通 fetch 路径、刷新标准 remote-tracking refs 而非 `refs/prefetch/` 命名空间（intentionally-different，因 `maintenance` 是显式 opt-in 运行）

- 当前矩阵明确仍是部分兼容；未覆盖的 Git surface 必须显式列在“还未实现的功能”。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/maintenance.rs`。参数/子命令类型包括：`MaintenanceSubcommand`、`MaintenanceArgs`；输出、错误或状态类型包括：`TaskResult`、`MaintenanceRunOutput`、`MaintenanceStatusOutput`；主要执行函数包括：`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；GC 的 `collect_reachable_objects` 在任何删除前追踪 SQLite refs/reflogs、index stage 0..3、文件型 `refs/stash` tip + `logs/refs/stash` 全部历史条目、`merge-autostash.json` 与 `rebase-aux.json` held OID，任一 root 不可读、OID 非法或对象缺失均 fail-closed；索引路径会加载、比较、刷新或保存 `.libra/index`；对象路径会解析 revision 并读写 blob/tree/commit/tag 等对象；网络路径会解析 remote 配置、协商协议并处理 pack/idx 数据；数据库路径会通过 SeaORM/SQLite 或 D1 客户端持久化元数据。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/maintenance.rs"]
    B --> C["参数模型<br/>MaintenanceSubcommand / MaintenanceArgs"]
    C --> D["执行路径<br/>execute_safe"]
    D --> E["底层对象<br/>Index / .libra/index / Blob / Commit"]
    D --> F["输出与错误<br/>TaskResult / MaintenanceRunOutput / MaintenanceStatusOutput"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Index` / `.libra/index`（暂存区状态、路径条目和刷新/保存边界）；`Blob`（文件内容或 LFS pointer 写入对象库后的 blob 对象）；`Commit`（提交对象、父提交关系和提交消息载荷）；`Tree`（由索引或对象遍历生成的目录树对象）；pack / idx 对象（传输包、索引、delta 和完整性校验）；`ClientStorage`（本地/分层对象存储读写入口）；SeaORM / `.libra/libra.db`（配置、refs、reflog、AI/发布元数据等 SQLite 表）；`ObjectHash`（SHA-1/SHA-256 对象 ID 和 revision 解析结果）；`ObjectType`（blob/tree/commit/tag 类型分派）；`ConfigKv`（配置键值持久化行）
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## GC 类型化根清单（W2 §C.4.3）

- `GC_OBJECT_SOURCE_INVENTORY`（`src/command/maintenance.rs`,版本 1）登记**每一个**可含对象库 OID 的持久存储:traced root(refs、双侧 reflog、全 scope sequencer/rebase/bisect 行、全 worktree index 各 stage、全 gitdir held-autostash + merge/revert/rebase-aux sidecar + FETCH_HEAD、stash reflog、`notes.blob`、`operation_view_ref.target_oid`、`agent_checkpoint.*`)或 documented non-root(advisory 校验键、可重建缓存、obliteration 墓碑、layer 磁盘身份)。
- 守卫测试 `gc_object_source_inventory_covers_every_oid_column`(db_migration_test)扫描 live schema 的 OID 形态列,未登记即失败——新表新列不可能静默漏根。
- 由此 W0 的多 worktree gc/repack skip 已解除;任何根读取失败仍 fail-closed(绝不在部分根集上 prune)。本切片同时修复了单 worktree 下 note blob / undo 快照 / AI checkpoint 对象会被 prune 的既有数据丢失洞。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-06-10 `a4bbe28b`（`feat(gc): add safe repository maintenance command (#386)`）：基础实现节点：add safe repository maintenance command (#386)；当前实现的主要轮廓可追溯到该提交。
- 2026-07-13（P1-07a autostash review）：GC reachability 增加文件型 stash tip + reflog 全历史、merge held sidecar、rebase held sidecar、reflog old/new 两端与 annotated-tag target；unreadable index、非法 ref/reflog OID 及缺失/损坏可达对象不再静默跳过，统一在删除前 fail-closed。回归覆盖 `stash@{1}` 经 GC 后仍可 pop、annotated-tag-only commit 保留、损坏 index 不删 staged-only blob，以及 merge/rebase conflict-held autostash 经 GC 后仍可 abort 恢复。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/maintenance.md`。
- Synopsis：`libra maintenance <subcommand> [options]`。
- 公开参数/子命令包括：`run`、`--task <task>`、`--auto`、`--dry-run`、`-q, --quiet`、`--no-quiet`、`--detach`、`--no-detach`、`register`、`--schedule <schedule>`、`unregister`、`status`、`start --schedule <schedule>`、`stop`。
- `--auto` 与 `--[no-]quiet` / `--[no-]detach`（`CS-25`、`CS-25g`、`CS-25d`、`CS-25c`、`CS-25h`、`CS-25f`）：
  - `--quiet`/`--no-quiet` 与 `--detach`/`--no-detach` 均遵循最后一个生效（Git `OPT_BOOL` 语义）；默认非 quiet、前台执行（`--no-detach`）。
  - `--auto` 仅筛选定义了自动条件且条件成立的任务（未满足或未定义条件的任务不执行也不出现在 `--json` `tasks[]` 中）：`loose-objects`（loose 对象总数 ≥ 100，固定阈值、不读 `maintenance.loose-objects.auto`，仍只打包超过两周的对象）、`incremental-repack`（pack 文件数 ≥ 5，不依赖 multi-pack-index）、`gc`（沿用 `gc::gc_auto_threshold()` 读取 `gc.auto` 默认 6700，正阈值下 loose 总数 ≥ `gc.auto` 时执行，`<= 0` 仅关闭 `gc`）；`pack-refs`、`commit-graph`、`prefetch`、`cache-evict` 在 `--auto` 下不执行。无任务满足条件时立即以退出码 0 返回（不分离、不取锁、不写 `maintenance.last-run`）。
  - `--detach`（带或不带 `--auto` 均生效；带 `--auto` 时在条件判定通过后触发）通过 `current_exe()` 派生 `--no-detach` 后台子进程（stdio 全部 `Stdio::null()`，Unix `setsid()`，Windows `CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS`，转发 `-c` 配置覆盖并移除 `GIT_TRACE2*`），父进程立即返回退出码 0。
  - `--auto` 在执行任何写任务前以带界退避（默认总时长 ≤ 30 秒）尝试获取 `MaintenanceLock::exclusive`（`MaintenanceLock` 对同进程排他锁可重入，内层任务的 `shared`/`try_exclusive` 均平滑加入）；上界内取得则执行维护，超时则以退出码 0 返回且零写入。
  - 仅在 `LIBRA_TEST=1` 时生效的测试钩子：`LIBRA_TEST_MAINTENANCE_PAUSE_FILE=<p>`（写 `<p>.pid` 并等待 `<p>` 删除）、`LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MS`（缩短锁等待上界）、`LIBRA_TEST_MAINTENANCE_LOCK_WAIT_MARK=<f>`（首次取锁失败时原子创建空文件 `<f>`）、`LIBRA_TEST_MAINTENANCE_FORCE_FAIL=1`（令 `--auto` 非零退出以供 commit 自动维护隔离测试）。
- `start`：设置 enabled/schedule 配置并经 `write_scheduler_entry` 写入 OS 调度入口（`scheduler_agent_dir()`：`LIBRA_MAINTENANCE_AGENT_DIR` 覆盖 → macOS `~/Library/LaunchAgents`/其他 `~/.config/libra/scheduler`；label = `tools.libra.maintenance.<sha1(repo)[..12]>`；schedule `hourly`/`daily`/`weekly` → launchd `StartInterval` 秒或 cron 表达式，运行 `libra maintenance run`）。`stop`：置 enabled=false 并 `remove_scheduler_entry`。artifact 生成是纯函数，按目录参数化以便单测（不触碰真实 launchd/cron）。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | `run` / `register` / `unregister` / `status` / `start` / `stop` exposed; `commit-graph` 与 `prefetch` 已有实际任务实现，但仍保留 Git 语义差异 | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 |
| ✅ 已实现 | commit-graph octopus merge | `build_commit_graph` 对 >2 父提交写出 EDGE chunk：CDAT 第二父槽置 `GRAPH_EXTRA_EDGES_NEEDED`(0x80000000) 按位或 EDGE 索引，EDGE chunk 列出第 2..N 个父的位置、末项按位或 `GRAPH_LAST_EDGE`(0x80000000)；有 octopus 时 chunk 数 3→4、TOC 增 `EDGE` 项、偏移顺延。非 octopus 输出逐字节不变。带单元测试 `commit_graph_build_writes_octopus_edge_chunk`（构造 3 父 merge，解析 EDGE/EXTRA 位/LAST 位）。`libra merge <branch>...` 现可从两个及以上目标生成这种多父提交，导入历史与 CLI 生成历史均受该编码覆盖。 |
| ✅ 已实现 | commit-graph SHA-256 | `build_commit_graph` 按 `oids[0].kind()` 选择 header hash version（1=SHA-1/2=SHA-256）与 trailer 摘要（`sha1::Sha1` / `sha2::Sha256`，新增 `sha2` 直接依赖，复用既有 transitive 0.10）；OIDL/CDAT 的 OID 宽度本就由 `hash_len = oids[0].size()` 自适应（20/32）。trailer 由 OID kind 决定（不依赖全局 hash kind），故对导入的 SHA-256 历史也自洽。带单元测试 `commit_graph_build_handles_sha256_repository`（直接构造 32 字节 OID，断言 header version 2 + 32 字节 OIDL 条目 + SHA-256 trailer）。 |
| ✅ 已实现 | blake3 跳过 CGPH（B3-13） | `run_commit_graph` 在 `HashKind::Blake3` 下直接 skip+`warning:`（JSON `message` 同步），不创建/改写 `objects/info/commit-graph*`；`build_commit_graph` 对 Blake3 返回 `None`。具名回归 `maintenance_blake3_skips_commit_graph`。 |
| 兼容差异项 | prefetch | 当前复用普通 fetch 路径刷新标准 remote-tracking refs；不同于 Git 的 `refs/prefetch/` namespace。无 remote 时跳过；后续若改为 Git namespace 语义，需要同步兼容矩阵和测试。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。
## Wave AF（2026-12-07，`CSR2-03` / `#676`）

- `pack-refs` 维护任务与顶层 `libra pack-refs` 共享打包实现与 `MaintenanceLock::shared`。
