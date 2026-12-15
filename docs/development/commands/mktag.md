# `libra mktag` 开发设计

## 命令实现目标

`libra mktag`（`R261209-04` / `#1052` `TC-2931` 与评论 #1 `TC-3025`，关闭 `DEFER-I1052-08`）提供与 `git mktag` 对齐的标签对象构建与验证 plumbing 命令，从标准输入有界读取原始标签文本，在默认严格模式下执行框架、标签名、`tagger` 身份与目标对象存在性/类型校验，原样保留输入字节写入对象库（支持全量工作树与 `--separate-git-dir` 指针布局）。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`--strict`（默认）与 `--no-strict`（末次生效）、16 MiB stdin 读取上限、原样字节 `ObjectType::Tag` 哈希、Git `check-ref-format` 标签名校验、`fsck_ident` 日期/时区/邮箱校验、目标对象存在性与 declared `type` 校验、`--quiet`、`--json`/`--machine`。
- 差异与限制：全部校验/写入错误统一映射为稳定错误码与退出码 `128`（CLI 未知标志仍按 clap 用法报错）；严格按字节保留原始 payload 以保证与 Git `hash-object` / `mktag` OID 100% 一致。

## 设计方案

- 入口与分发：公开注册于 `src/cli.rs::Commands::Mktag(command::mktag::MktagArgs)`，由 `src/command/mod.rs` 导出 `pub mod mktag;`。
- 源码分层：主模块 `src/command/mktag.rs`（`MktagArgs`、`MKTAG_EXAMPLES`、`MktagOutput`、`execute`、`execute_safe`）。
- 执行路径：`execute_safe` 检查仓库并有界读取 stdin（≤ `16 MiB`），解析并校验基本头框架（`object`/`type`/`tag`/空行分隔）；在 `strict` 模式下调用标签名与 `fsck_ident` 校验器并读取对象库确认目标存在且类型匹配；随后通过 `ClientStorage::put` 原样写入 `ObjectType::Tag` 并按 `OutputConfig` 输出 OID 或 `MktagOutput`。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::Mktag"] --> B["有界读取 stdin <= 16 MiB<br/>src/command/mktag.rs"]
    B --> C["基本头框架解析<br/>object / type / tag"]
    C -->|"--strict (默认)"| D["fsck_ident + check-ref-format + 目标类型校验"]
    C -->|"--no-strict"| E["警告并跳过严格校验"]
    D --> F["原样写入 ClientStorage::put(Tag)"]
    E --> F
    F --> G["stdout OID / MktagOutput"]
```

- 底层操作对象：`ClientStorage`（目标对象读取与原始 tag 对象写入，覆盖 SHA-1/SHA-256/BLAKE3 与 SQLite/Redb）、`internal::branch` / Git `check-ref-format` 规则与 `fsck` 身份检查函数。
- 输出与错误契约：通过 `OutputConfig` / `emit_json_data` 输出 `MktagOutput { tag }`；失败通过 `mktag_fatal` 返回 `128` 并绑定 `LBR-REPO-001/002`、`LBR-CLI-002/003`、`LBR-IO-001/002`、`LBR-INTERNAL-001`。
- 副作用边界：仅向对象库写入单个新建 `tag` 对象，不创建或更新任何 `refs/tags/*` 引用，也不触碰索引或工作树。

## 实现历史

- 2026-12-09 `R261209-04`（`#1052` `TC-2931`、`TC-3025`）：新增顶层 `libra mktag` 命令、用户中英文档与 `tests/command/mktag_test.rs`，关闭 `DEFER-I1052-08`。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/mktag.md`、`docs/commands/zh-CN/mktag.md`。
- Synopsis：`libra mktag [OPTIONS]`。
- 公开参数：`--strict`、`--no-strict`、`-q, --quiet` 及全局 `--json`/`--machine`。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | 隐含签名块验证与外部 GPG 策略联动校验 | 保持 `partial` tier；`verify-tag` 类签名验签由既有签名验证管线负责，`mktag` 对齐 Git 原始 tag 文本/header 校验面。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md) 与 [docs/development/commands/_compatibility.md](_compatibility.md)。
- 任何行为或标志变化都要同步 `src/command/mktag.rs`、`COMPATIBILITY.md`、`docs/commands/{,zh-CN/}mktag.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/mktag_test.rs`。
