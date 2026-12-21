# version 命令开发设计

## 命令实现目标

`libra version [--build-options]` 提供仓库无关的只读版本查询。普通形式保持 Libra 的 `libra <CARGO_PKG_VERSION>` 身份行；build-options 形式追加上游 Git `test-lib.sh` 所需的稳定默认哈希与逻辑引用存储格式。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已支持：仓库内外 `version`、`version --build-options`，以及稳定的 `default-hash: sha1` 和 `default-ref-storage-format: files` 行。
- 保留根 `-V` / `--version`：前者输出相同身份行，后者继续输出身份和 channel/storage 信息。
- 未实现 Git 完整 build metadata（CPU、依赖版本、shell 路径、构建提交等），也没有新增 version 专属 JSON schema。
- `files` 是上游接受的 Git 逻辑 ref-storage 值，不是 SQLite/Redb 后端名；`sha1` 默认声明不代表双哈希 `compatObjectFormat` 互操作。双哈希工作仍由 #537 `DEFER-CF-05` 延后。

## 设计方案

- `src/cli.rs::Commands::Version` 分发到 `src/command/version.rs::execute_safe`。
- handler 只格式化编译期包版本和固定默认值，通过锁定的 stdout 写出并传播 write/flush 错误。
- `command_preflight` 返回 `CommandPreflight::none()`，因此不做仓库发现、存储后端或 hash-kind preflight。
- `command_uses_ambient_repository` 排除该命令，不固定 ambient repository/worktree scope；`command_requires_work_tree` 为 false。
- `command_scope` 归类 `ReadOnly`，reset-recovery guard 明确允许；通用 read-only operation 分类无需版本专用 mutation 分支。
- clap 负责 `--build-options` 解析；未知选项和额外位置参数沿用 `LBR-CLI-002` / 129。

## 实现历史

- 2026-12-19（Issue #1258 / I1258-01）：新增真实 `version` 子命令、两个稳定 build-options 键、仓库内外与错误路径回归，以及用户/开发/兼容/集成计划文档。#537 仅移交 informational build-options 探测，双哈希范围不变。

## 当前状态

- 公开状态：已接入 `Commands::Version` 与根帮助；本地实现已编辑，验收仍为未完成，不能以源码变更替代测试、review 或交付证据。
- 测试归属：`tests/command/cli_error_test.rs`（既有 `command_test` target），覆盖 plain、build-options、仓库内外、根版本 flag 与无效参数。
- 用户文档：`docs/commands/version.md`、`docs/commands/zh-CN/version.md`。
- 集成登记：Cargo-only，不新增 `cli.*` runner 场景；未运行上游 Git 测试脚本。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 构建元数据 | Git 完整平台/依赖/CPU/shell/build-commit 字段 | 有稳定且可验证的 Libra build metadata 合同后再评估；不得伪造。 |
| 双哈希 | `compatObjectFormat` 与双哈希互操作 | 继续由 #537 `DEFER-CF-05` 延后，需独立 RFC。 |
| 结构化输出 | version 专属 JSON 数据模型 | 本 Issue 只承诺稳定文本；未来若定义需独立兼容审查与测试。 |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 修改键名或值前必须核对当前固定上游 `test-lib.sh` 的 parser 与允许值，并同步 focused tests、EN/zh-CN 文档和 `COMPATIBILITY.md`。
- 新命令 variant 的任何分类调整必须同时检查 preflight、ambient repository、work tree、ReadOnly、reset recovery 和 dispatch，不能只修改 handler。
