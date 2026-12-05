# completions 命令开发设计

## 命令实现目标

`libra completions [--bin-name <NAME>] [--dynamic] <shell>` 为 `libra` CLI 生成 shell 补全脚本，对齐 Lore `completions` 命令与 `git completion` contrib 脚本的人体工学（`lore.md` §3.1 Phase 0 编号 0.1），并按照 `docs/development/plan/plan-20260923.md` 提供「默认静态 AOT + 按需 `--dynamic` 动态只读值补全」双模式架构。脚本与动态回调均直接驱动同一份实时编译的 clap 命令树，无需手工维护第二套 CLI 解析器。

## 对比 Git 与兼容性

- 兼容级别：`intentionally-different`。Git 无 `git completions` 子命令（补全脚本在 `contrib/completion` 手动 source）；Libra 直接把生成器暴露为一级命令。
- 已支持：`completions [--bin-name <NAME>] [--dynamic] <shell>`，`<shell>` ∈ `bash|zsh|fish|powershell|elvish`（`clap_complete::Shell`）；`--bin-name` 默认 `libra`，仅接受 1..=64 位 shell 安全 ASCII 字符（`A-Z`/`a-z`/`0-9`/`_`/`-` 且不以 `-` 开头，支持 `lba` 等二进制别名）；默认保持静态 AOT 行为，`--dynamic` 输出按需动态注册脚本；`--json`/`--machine` 在两种模式下均保持 `{ shell, script }` 输出契约。
- 未知/缺省 shell 或非法 `--bin-name` → clap usage error（Git 风格退出码 129）。

## 设计方案

- 入口与分发：
  - 脚本生成：`src/cli.rs::Commands::Completions` → `command::completions::execute_safe`，传入 `Cli::command()`，使 completions 模块与私有 `Cli` 结构体解耦。`command_preflight` 列入 `CommandPreflight::none()` 组——不做 hash-kind preflight、不需要仓库。
  - 动态回调拦截：`src/main.rs` 在安装 broken-pipe hook、初始化 tracing/trace2、自动升级恢复、数据库迁移、hooks 或 command preflight **之前**调用 `libra::internal::completion::maybe_run_dynamic_completion()`。仅当环境变量 `COMPLETE` 为受支持的 5 种 shell 之一时进入动态协议；未设置 `COMPLETE` 时 100% 保持正常 CLI 路径不变。
- 源码分层：
  - `src/internal/completion/mod.rs`：静态生成（`validate_bin_name`、`build_static_completion_command`、`generate_static_script_for_bin`）、动态注册脚本生成（`generate_dynamic_registration_script_for_bin`，基于 `clap_complete::CompleteEnv::with_factory`）、动态命令树构建（`build_dynamic_completion_command`，在静态元数据之上挂载 `ArgValueCompleter` 与补全专用隐藏 `--git-dir`/`--work-tree` 根参数）以及 250 ms 进程级有界工作线程拦截器（`maybe_run_dynamic_completion`）。
  - `src/internal/completion/static_metadata.rs`：静态元数据边界（`StaticMetadataHint::{Grammar, FixedValues, FilePath, DirPath}`）、排除守卫（`SECRET_EXCLUDED_ARG_KEYS`、`CREATION_NAME_ARG_KEYS`、`NON_PATH_EXCLUDED_ARG_KEYS`）、fail-closed 覆盖校验（`validate_registrations`）与命令树收集器。
  - `src/internal/completion/context.rs`：严格只读上下文（`CompletionContext`），负责：
    - 按 `-C`、`--git-dir`、`--work-tree`、`--bare`、`GIT_DIR`、`GIT_WORK_TREE` 与 linked-worktree 规则只读发现仓库；
    - 复用实时 clap 命令树解析光标前同级选项与位置参数；
    - 严格只读打开 SQLite（`read_only(true)`、`create_if_missing(false)`、25 ms `busy_timeout` 与 `schema_versions` 检查，遇到未知/未来 schema 版本 fail closed）与 Redb（`redb::ReadOnlyDatabase` 与 `storage-format.json` schema 版本检查）；
    - 全局配置只读路径解析（直接复用 `config::global_config_resolution()`，绝不触发 `global_migration`）；
    - 100 ms provider 超时、250 ms 进程超时、SQL `LIKE` 元字符转义与字面前缀过滤后 500 条确定性上限。
  - `src/internal/completion/registry.rs`：所有动态提供者注册表（`registered_dynamic_entries()`）、创建目标排除守卫（`DYNAMIC_EXCLUDED_ARG_KEYS`）、fail-closed 校验（`validate_dynamic_registrations`）及 `ArgValueCompleter` 挂载（`apply_dynamic_completers`）。
  - `src/internal/completion/providers/`（11 个只读领域提供者）：
    - `refs.rs`（CP-07/08）：全 CLI tree 引用/版本消费者（按命令区分分支/标签/远端跟踪/特殊引用/notes/reflog/范围表达式，歧义短引用规范展开，排除创建目标）。
    - `remotes.rs`（CP-09）：已配置远端与本地 refspec 组件（无网络、无凭据 URL、legacy 全局配置字节不变）。
    - `worktrees.rs`（CP-10）：已注册工作树名称与路径（按 lock/unlock/remove/move/repair/doctor/umount 过滤，支持含空格路径与 linked-worktree 作用域）。
    - `stash.rs`（CP-11）：直接有界只读解析 `<common_storage>/logs/refs/stash`（不获取 `stash-stack.lock`，不泄露文件内容或自定义消息）。
    - `agents.rs`（CP-12）：区分受支持/已启用/已观测/可导入/可启动/skill/RPC agent 选择器（零外部二进制执行）。
    - `sessions.rs`（CP-13）：按工作树作用域与生命周期过滤捕获会话及 JSONL 会话目录（输出完整 ID，不泄露对话或提示词）。
    - `checkpoints.rs`（CP-14）：按可见性与 rewind 资格列出检查点 ID（零物化/导出，不泄露描述或转录载荷）。
    - `workspaces.rs`（CP-15）：区分 `agent workspace show`（当前 `repo_id` 作用域）与 `worktree doctor`（跨 `repo_id` 诊断作用域），零修复/收养写入。
    - `automation.rs`（CP-16）：从作用域 `automations.toml`（linked-worktree 整文件覆盖优先）读取规则名（配置畸形时返回空，零执行）。
    - `operations.rs`（CP-17）：按最新优先顺序输出 `@{N}` 与完整 `op_id`（不反序列化快照载荷，不触发恢复）。
    - `layers.rs`（CP-18）：按工作树作用域列出已注册 layer 名称，保持 `layer add <name>` 为新建参数与 `--source` 文件路径提示。
- 输出契约：默认把脚本原样写 stdout；`--json`/`--machine` 走 `emit_json_data("completions", { shell, script })`；动态回调异常/超时/无数据时均以退出码 `0` 与空 stderr 返回空候选。

## 实现历史

- 2026-07-02（`lore.md` Phase 0 / 0.1）：Lore→Libra 能力差距补齐计划首个落地项；新增 `clap_complete` 依赖。
- 2026-11-30 ~ 2026-12-01（`plan-20260923.md` CP-00..05）：落地静态元数据边界（`static_metadata.rs`）、编译期固定值与文件/目录路径提示、`--bin-name` 别名支持，以及 `install.sh` / `install.ps1` 静态补全指引。
- 2026-12-05（`plan-20260923.md` CP-07..19）：启用 `clap_complete` `unstable-dynamic` 特性，新增 `--dynamic` 开关与 `src/main.rs` 早期 `COMPLETE=<shell>` 拦截器，建成支持 SQLite 与纯 Redb 双后端的严格只读 `context.rs`、`registry.rs` 与 11 个领域提供者（`providers/{refs,remotes,worktrees,stash,agents,sessions,checkpoints,workspaces,automation,operations,layers}.rs`），并对账覆盖台账 `plan-20260923-coverage.tsv`。

## 当前状态

- 公开状态：已公开（`Commands::Completions`），静态 AOT 默认不变，动态补全通过 `--dynamic` 按需启用。
- 依赖：`clap_complete = { version = "4.6.6", features = ["unstable-dynamic"] }`（与 `clap 4.6` 对齐）。
- 测试：`src/internal/completion/` 单元测试 + `tests/command/completions_test.rs`（静态语法/固定值/路径/别名/安装指引 + 全部 12 组动态提供者与零写入/超时/大仓性能测试 + 覆盖台账对账守卫），覆盖 SQLite 与纯 Redb 双后端以及 GNU bash 5.3.20 / PowerShell 7.7.0 真 shell 行为回归与 5-shell `COMPLETE=<shell>` 协议验证。
- 用户文档：`docs/commands/completions.md`、`docs/commands/zh-CN/completions.md`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| shell 覆盖 | nushell 等 clap_complete 生态外 shell | 仅覆盖 clap_complete 内置五种（`DEFER-CP-01`）；有需求再评估 `clap_complete_nushell`。 |
| 远端网络补全 | 实时查询远端分支/云端对象 | 明确列为非目标（`DEFER-CP-02`）；补全保持纯本地只读与有界延迟。 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 新增/改名/移除子命令或参数时，必须同步检查 `static_metadata.rs`、`registry.rs` 与 `docs/development/plan/plan-20260923-coverage.tsv`（回归守卫会在编译命令树与台账不一致时失败）。
- 分发处必须传入 `Cli::command()`，不得在模块内重建命令树。
- 任何动态提供者绝不允许产生持久化写入、触发数据库迁移、执行外部二进制或突破 100 ms / 250 ms 有界超时。
