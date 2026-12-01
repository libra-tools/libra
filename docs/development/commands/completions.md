# completions 命令开发设计

## 命令实现目标

`libra completions <shell>` 为 `libra` CLI 生成 shell 补全脚本，对齐 Lore
`completions` 命令与 `git completion` contrib 脚本的人体工学（`lore.md` §3.1
Phase 0 编号 0.1）。脚本由 clap 命令树实时生成，始终跟随真实子命令/参数面，无需
手工维护补全表。纯 CLI 元命令，不读写仓库状态、不需要仓库。

## 对比 Git 与兼容性

- 兼容级别：`intentionally-different`。Git 无 `git completions` 子命令（补全脚本
  在 `contrib/completion` 手动 source）；Libra 直接把生成器暴露为一级命令。
- 已支持：`completions [--bin-name <NAME>] <shell>`，`<shell>` ∈ `bash|zsh|fish|powershell|elvish`
  （`clap_complete::Shell`）；`--bin-name` 默认 `libra`，仅接受 1..=64 位 shell 安全 ASCII 字符（`A-Z`/`a-z`/`0-9`/`_`/`-` 且不以 `-` 开头，支持 `lba` 等二进制别名）；`--json`/`--machine` 仍保持 `{ shell, script }` 输出契约。
- 未知/缺省 shell 或非法 `--bin-name` → clap usage error（Git 风格退出码 129）。

## 设计方案

- 入口与分发：`src/cli.rs::Commands::Completions` → `command::completions::execute_safe`。
  分发处传入 `Cli::command()`（clap 根命令），使 completions 模块与私有 `Cli`
  结构体解耦。
- preflight：列入 `command_preflight` 的 `CommandPreflight::none()` 组——不做
  hash-kind preflight、不需要仓库。
- 源码分层：`src/internal/completion/mod.rs`（静态生成消费者 `validate_bin_name` / `build_static_completion_command` / `generate_static_script` / `generate_static_script_for_bin`）、`src/internal/completion/static_metadata.rs`（静态元数据边界、`StaticMetadataHint::{Grammar, FixedValues, FilePath, DirPath}`、`SECRET_EXCLUDED_ARG_KEYS` / `CREATION_NAME_ARG_KEYS` / `NON_PATH_EXCLUDED_ARG_KEYS` 排除守卫、`validate_registrations` 未知键/布尔标志/禁止附加 fail-closed 覆盖守卫、`apply_static_metadata` 仅面向补全命令树附加 `PossibleValuesParser` 与 `clap::ValueHint::{FilePath, DirPath}`、`collect_public_command_nodes` 命令树收集器）、`src/command/completions.rs`（`CompletionsArgs`、`CompletionsOutput`、`execute_safe`）、`src/cli.rs::build_cli_command`。
- 生成：`internal::completion::generate_static_script_for_bin(args.shell, cmd, &args.bin_name)` 先通过 `validate_bin_name` 校验二进制名称（1..=64 位 ASCII 字母/数字/`_`/`-`、不以 `-` 开头），再校验静态元数据注册键与实时 clap 命令树一致并在补全命令树副本上附加经消费端 handler 核实的编译期固定候选值与静态文件/目录路径提示（`FilePath` / `DirPath`），最后调用 `clap_complete::generate(shell, &mut cmd, bin_name, &mut buf)`；默认 `bin_name` 恒为 `libra`（与 crate 名无关），指定 `--bin-name lba` 时注册 `lba`；不改变任何运行时 CLI 参数解析行为，拒绝为密钥或新建名称参数附加固定枚举，拒绝为 revision/自由文本或布尔标志附加路径提示。
- 输出契约：默认把脚本原样写 stdout（不加/删尾换行，便于重定向或 `eval`）；
  `--json`/`--machine` 走 `emit_json_data("completions", { shell, script })`。
- 底层操作对象：无。不触碰对象库/index/refs/SQLite/网络。

## 实现历史

- 2026-07-02（`lore.md` Phase 0 / 0.1）：Lore→Libra 能力差距补齐计划首个落地项；
  新增 `clap_complete` 依赖；独立 PR。
- 2026-12-01（`plan-20260923.md` CP-05）：在 `install.sh`（`print_completion_guidance`）与 `install.ps1`（`Write-CompletionGuidance`）安装成功/已安装分支打印各 shell 静态 AOT 补全安装指引及 `--bin-name lba` 别名指引，保持 Windows PowerShell 与 POSIX 语法分离，绝不自动写入任何补全或 shell 启动文件。回归：`tests/command/completions_test.rs::completions_install_guidance_*` 与 `compat_install_alias`。

## 当前状态

- 公开状态：已公开（`Commands::Completions`）。
- 依赖：新增 `clap_complete = "4.6.6"`（与 `clap 4.6` 对齐）。
- 测试：`tests/command/completions_test.rs`（各 shell 生成非空脚本、bash 脚本
  含 `libra`、`--json` 信封、未知 shell 退出码 129、仓库外可运行）+
  `completions.rs` 单测（bash 脚本含 binary、五种 shell 均非空）。
- 用户文档：`docs/commands/completions.md`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| shell 覆盖 | nushell 等 clap_complete 生态外 shell | 仅覆盖 clap_complete 内置五种；有需求再评估 `clap_complete_nushell`。 |
| 动态补全 | 运行时值补全（分支名/远端名等） | 延后；当前为静态语法补全，与 Git contrib 脚本一致。 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 新增/改名任何子命令或参数会自动反映到补全脚本；无需手工同步补全表。
- 分发处必须传入 `Cli::command()`，不得在模块内重建命令树。
