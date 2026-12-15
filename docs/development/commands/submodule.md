# `libra submodule` 开发设计

## 命令实现目标

`libra submodule`（Wave AF `GAW-04` / `#552`，重开并取代历史 D1/D4 拒绝边界）在 SQLite 与 Redb 双后端上提供 Git 兼容的子模块生命周期管理命令，覆盖 `.gitmodules` 读写、`0o160000` gitlink 索引与检出、浅子模块推荐（`TC-0660`）以及与 `libra clone --recurse-submodules` 的完整协同。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：11 个核心子命令（`status`、`add`、`init`、`update`、`deinit`、`foreach`、`sync`、`set-url`、`set-branch`、`summary`、`absorbgitdirs`）、无子命令默认 `status`、`.gitmodules` 与本地配置同步、`0o160000` gitlink 条目、`<gitdir>/modules/<name>/` 吸收与 `gitdir:` 指针布局、`--[no-]recommend-shallow`、`foreach` 环境变量（`$name`/`$sm_path`/`$displaypath`/`$sha1`/`$toplevel`）、`clone --recurse-submodules` / `--shallow-submodules` / `--remote-submodules` / `--also-filter-submodules` / `-j`、`grep --recurse-submodules` 子模块内容检索（Wave AG `GAW-01` / `#535` 已交付），以及 `--json` / `--machine` 结构化输出。

## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands::Submodule`，并由 `src/command/mod.rs` 导出 `pub mod submodule;`。
- 源码分层：
  - 主命令与 11 子命令实现：`src/command/submodule.rs`（`SubmoduleArgs`、`SubmoduleSubcommand`、`SubmoduleStatusRecord`、`CloneSubmoduleOptions`、`execute_safe` 及各子命令处理函数）。
  - `.gitmodules` 解析与写入：`crates/libra-core/src/internal/gitmodules.rs` 与 `src/internal/gitmodules.rs`。
  - `clone` 集成：`src/command/clone.rs` 在克隆完成后按 `CloneSubmoduleOptions` 递归初始化和更新子模块。
  - 指针布局支撑：`CFP-07` 移除 `pointer_layout_permits` 后，被吸收至 `modules/<name>/` 的子模块可通过 `gitdir:` 指针运行全量读写命令。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::Submodule"] --> B["src/command/submodule.rs<br/>11 个子命令 + CloneSubmoduleOptions"]
    B --> C["internal/gitmodules.rs<br/>.gitmodules 读写与解析"]
    B --> D["0o160000 gitlink 索引 + modules/ gitdir 指针"]
    B --> E["SQLite / Redb 双后端配置与对象操作"]
```

- 副作用边界：`status` 与 `summary` 严格只读；写子命令按需更新 `.gitmodules`、本地配置、主仓索引 gitlink 条目与子模块工作树/元目录，并通过 `CwdAndHashGuard` 恢复当前工作目录与全局 `HashKind`。

## 实现历史

- 2026-11（`issues/552.md` `SM-01`/`SM-05`）：曾按 D1 政策在 `Commands` 枚举之外显式拒绝顶层 `submodule`。
- 2026-12-07 Wave AF（`GAW-04` / `#552`）：重开并取代 D1/D4，完整交付 `libra submodule` 11 个子命令、`.gitmodules`、`0o160000` gitlink、浅子模块推荐（`TC-0660`）以及 `clone --recurse-submodules` 全家桶；双后端集成测试落位 `tests/command/submodule_test.rs`。
- 2026-12-08 Wave AG（`GAW-01` / `#535`）：完成跨命令联动 `grep --recurse-submodules`（关闭历史延后项 `DEFER-SM-03` / `DEFER-GP-04`），支持 `.libra`（SQLite/Redb）与 `.git` 子模块的工作树/`--cached`/`<rev>`/`--tree <rev>` 递归内容检索。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/submodule.md`、`docs/commands/zh-CN/submodule.md`。
- Synopsis：`libra submodule [--quiet] [--cached] [SUBCOMMAND]`。
- 公开子命令：`status`、`add`、`init`、`update`、`deinit`、`foreach`、`sync`、`set-url`、`set-branch`、`summary`、`absorbgitdirs`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 跨命令联动 | `checkout --recurse-submodules` 递归检出子模块（`CSR2-09` / `#718`） | 由 Wave AH `CSR2-09` 承接。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)。
- 任何行为变更都要先核对 `src/command/submodule.rs` 与 `crates/libra-core/src/internal/gitmodules.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}submodule.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/submodule_test.rs`。
