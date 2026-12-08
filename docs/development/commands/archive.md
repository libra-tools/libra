# `libra archive` 开发设计

## 命令实现目标

`libra archive` 解析 commit、branch、tag（含剥皮至 commit 或 tree 的附注标签）、裸 tree OID 或 `REV:path`（含 `HEAD:`/`HEAD:<subdir>`）并生成归档流，不修改工作区和索引。支持 `tar`、`tar.gz`/`tgz`、`tar.bz2`/`tbz2`/`tbz`、`zip` 四种写出格式（省略 `--format` 时按 `-o` 原始字节后缀推断，回落 `tar`），支持 `-0`..`-9` 与 `--compression-level <0-9>`、有序 `--prefix`/`--add-file`/`--add-virtual-file`、archive 局部 `--end-of-options`、`--mtime`、`--worktree-attributes`、`--verbose`、`--remote=.` 及 `--list`。

## 对比 Git 与兼容性

- 兼容级别：`partial`（Issue #545 全部 13 张实施卡已收口）。
- 已对齐 Git 行为：tree-ish 全来源解析与单次取样默认时间（commit 取 committer time、tree/`REV:path` 取单次采样 now）；空归档（commit tar 10240B `pax_global_header` `comment=<oid>`、tree tar 10240B 零块、prefix 目录空归档、空 ZIP、export-ignore 全排除空归档、空子树丢弃空目录队列）；唯一 `OsString` 原始 argv 投影（重复 `--prefix` 对后续 `--add-file`/`--add-virtual-file` 顺序生效、`--add-file` 保留嵌套相对路径、C 风格引号虚拟文件、`-0`..`-9` 与 `--compression-level` 最后值生效且 ZIP level 0 走 Stored、`-f`/`-o` 附值、`-l`/`-v` 布尔不吞分离值、`--end-of-options` 局部终止）；按需显式目录条目（`ArchiveSource::Directory`、`0o755`、末尾 `/`）与 `--verbose` 目录行；`--remote=.` 本地同管线归档、与 extra-file 互斥、`uploadarchive.allowUnreachable`（大小写不敏感）不可达对象门控；`--list` 仓库外内建四项（`tar`、`tgz`、`tar.gz`、`zip`）与仓库内只读本地 `tar.<name>.{command,remote}` 过滤名投影（不建库、不触碰 global/system DB、不执行命令）。
- 显式延后/不支持：原 `DEFER-AR-01/02/11/14` 已在 Wave AE 收口，原 `DEFER-AR-15`（`--git-dir` bare `:(attr:...)` 与 `--attr-source` / `GIT_ATTR_SOURCE`）已在 Wave AG（`GIC-09` / `#801`）收口。

## 设计方案

- 入口与分发：`src/cli.rs::parse_async_scoped` 在 clap 解析前调用单一 `OsString` 投影器 `command::archive::argv::project_archive_argv`（复用 `find_subcommand_index`，不复制根选项扫描器），并在 `Commands::Archive(cmd_args)` 分发给 `command::archive::execute_safe_with_projection`；`--list` 跳过 `CommandPreflight` 与 `enforce_global_config_schema_policy`，避免仓库外建库或触碰 global/system 配置库。
- 源码分层：
  - `src/command/archive/argv.rs`：`ArchiveArgvProjection` / `ArchiveOrderedEvent` / `project_archive_argv`，单次扫描原始 `OsString` token，记录有序 `--prefix`/`--add-file`/`--add-virtual-file`、压缩级别、局部 `--end-of-options` 与 `--`，并将分离选项值规范化为 `--opt=<val>` 避免 `-0`/`--` 误判。
  - `src/command/archive/config.rs`：`list_archive_formats`、`uploadarchive_allow_unreachable`、`ensure_remote_target_reachable`。配置一律经 `open_repo_config_store_read_only` 只读访问当前仓库 SQLite/Redb `config_kv`（附内存 CLI `-c` 覆盖），绝不触发 global migration 或执行命令；`ensure_remote_target_reachable` 经 `open_git_store_read_only` 枚举全部 refs 做有界 BFS（上限 `MAX_REACHABILITY_OBJECTS`）。
  - `src/command/archive.rs`：`ArchiveArgs`（保留 `output`/`add_file`/`paths` clap ID，字段升级为 `OsString` 支持 Unix 非 UTF-8）、`resolve_archive_target`（`resolve_object_spec_typed` + `peel_to_non_tag_typed` + 单次 `sample_archive_now`）、`collect_tree_items`（深度/条目有界）、`decode_c_style_quoted_path`、`read_regular_file_bounded`（`O_NONBLOCK | O_NOFOLLOW` + `fstat` `S_ISREG` + 大小上限）、`AtomicOutputFile`（同目录独占临时文件 + 原子 `rename` + Drop 清理 + 拒绝覆盖符号链接/非常规文件）、按需目录队列（`emit_ancestor_directories` / `emit_directory_chain`）、TAR（`pax_global_header` + 10,240B 块对齐 + GNU LongName/LongLink + 目录尾 `/`）与 ZIP（level 0 Stored / 1–9 Deflated、目录 `0o755`、1980 纪元下限、stdout 有界内存缓冲）。
- 流程图：

```mermaid
flowchart TD
    A["CLI Raw OsString<br/>src/cli.rs"] --> B["Single Argv Projection<br/>archive/argv.rs"]
    B --> C["ArchiveArgs & Dispatch<br/>archive.rs::execute_safe_with_projection"]
    C --> D["--list / --remote=. Config & Reachability<br/>archive/config.rs (RO Repo Store)"]
    C --> E["Target Resolution & Single-Sampled Now<br/>resolve_archive_target"]
    E --> F["Bounded Tree Walk + Pathspec + Export-Ignore<br/>On-Demand Directory Queue"]
    F --> G["TAR (pax_global_header, 10KiB pad) / ZIP (Stored/Deflated)<br/>AtomicOutputFile or stdout"]
```

- 安全与 DoS 边界：
  - `--add-file` 与 `--worktree-attributes` 使用 `O_NONBLOCK | O_NOFOLLOW` 打开并在同一 fd 上 `fstat` 校验 `S_ISREG` 与 `take(limit + 1)` 有界读取，杜绝 FIFO 阻塞、TOCTOU 竞态、符号链接穿越与 OOM。
  - `--output` 使用 `AtomicOutputFile`（`create_new` + `O_NOFOLLOW` 同目录临时文件 + rename 前后重检非符号链接/常规文件），任何阶段失败均自动清理临时文件、不破坏已有文件。
  - 树深度上限 `4096`、总条目上限 `1,000,000`、stdout ZIP 内存上限 `256 MiB`、remote 可达性遍历上限 `2,000,000`。
  - 非 UTF-8 契约（ADR-AR-03）：Unix 下 TAR 系列完整保留 `--output`/`--prefix`/`--add-file`/`--add-virtual-file` 原始字节；ZIP 支持非 UTF-8 `-o` 路径但对非 UTF-8 条目路径以 `LBR-IO-002` fail-closed；非 UTF-8 pathspec 显式以 `LBR-CLI-002` 拒绝。

## 实现历史

- 2026-06-09 `3793dfa5`（`Archive assignment (#402)`）：初始 `archive` 命令接入。
- 2026-11-29（MX-10）：新增 `--add-virtual-file`、`--worktree-attributes` 与扩展名格式推断。
- 2026-12-04（Issue #545，AR-01..AR-21 全部 13 张实施卡）：完整交付 tree-ish 全来源解析与单次取样默认时间、空归档（`pax_global_header` / 10 KiB 零块 / prefix 目录 / 空 ZIP / export-ignore / 写错误）、单一 `OsString` 投影与有序 prefix/add-file/virtual-file、C 风格引号虚拟文件、archive 局部 `--end-of-options`、`-0`..`-9` 数字压缩与 ZIP Stored、`date_parser` ISO 8601 basic offset、按需显式目录条目与 verbose 目录行、`--remote=.` 与 `uploadarchive.allowUnreachable`、内建四项 `--list` 及只读仓库本地/remote filter 投影，以及 TOCTOU/FIFO/symlink/原子写安全加固。

## 当前状态

- 公开状态：已公开，全部 13 张 #545 实现卡完成并覆盖 SQLite 与 Redb 双后端回归。
- 用户文档：[docs/commands/archive.md](../../commands/archive.md) 与 [docs/commands/zh-CN/archive.md](../../commands/zh-CN/archive.md)。

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)。
- 禁止重命名 `ArchiveArgs` 的 `output`、`add_file`、`paths` clap arg ID（`static_metadata.rs:367-369`），且每个可见选项必须带非空 `///` 文档注释（`compat_help_flag_descriptions`）。
- 任何行为变更必须同步用户中英文文档、`COMPATIBILITY.md` 与 SQLite/Redb 回归测试。
- 2026-12-06（Wave AE `GAW-03` / `#545`、`PLM-01` / `#479`）：支持自定义 `tar.<name>.command` 只读配置级联与执行、非 `.` `--remote=<repo>`/`--exec=<cmd>` 与 `upload-archive`、裸仓 `:(attr:...)` pathspec、`export-subst` 占位符展开、POSIX PAX 扩展头及 `mktree` `TC-0142`。
- 2026-12-08（Wave AG `GIC-09` / `#801`）：接入全局 `--attr-source` / `GIT_ATTR_SOURCE`（有界 tag 解包）与裸仓 `<storage>/info/attributes` pinned no-follow 加载，收口 `DEFER-AR-15`（`TC-0146`、`TC-1065`）。
