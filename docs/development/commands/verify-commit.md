# `libra verify-commit` 开发设计

## 命令实现目标

`libra verify-commit`（`CSN-10` / `#783`）的目标是提供与 Git `git verify-commit` 对齐的只读提交验签 plumbing 命令，支持 OpenPGP（外部 `gpg.program` 与仓库 Vault 回退）和 SSH 签名校验、`--raw` / `--no-raw` 原始状态输出、`-v` / `--verbose` / `--no-verbose` 未签名提交载荷打印、多提交顺序校验以及 `--json` / `--machine` 结构化输出。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已对齐面：`<COMMIT>...` 单/多提交顺序校验、`--raw` / `--no-raw`（末次生效）、`-v` / `--verbose` / `--no-verbose`（末次生效，打印去除 `gpgsig`/`gpgsig-sha256` 后的原始提交载荷）、OpenPGP（`gpg.program` 与仓库 Vault 回退）与 SSH（`gpg.ssh.program` / `gpg.ssh.allowedSignersFile` / `gpg.ssh.revocationFile` / `-Overify-time`）验签、全部通过退出 `0` / 任一未签名或验签失败或未找到退出 `1` / 缺参退出 `129`（`LBR-CLI-001`），以及 Libra 扩展的 `--json` / `--machine` 结构化输出。
- 未覆盖的 Git surface（如 `--format`）明确登记在“还未实现的功能”。

## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands::VerifyCommit`（列入 `ROOT_AFTER_HELP` 的 `Maintenance And Plumbing` 分组），并由 `src/command/mod.rs` 导出 `pub mod verify_commit;`。
- 源码分层：
  - 主入口：`src/command/verify_commit.rs`（`VERIFY_COMMIT_EXAMPLES`、`VerifyCommitArgs`、`VerifyCommitEntry`、`VerifyCommitOutput`、`execute_safe`）。
  - 共享验签核心：复用 `src/command/commit.rs` 中的 `CommitSignatureStatus`、`extract_unsigned_commit_payload` 与 `verify_commit_signature_detailed`（同时服务 `log --show-signature`、`show --show-signature`、`merge --verify-signatures` 与 `verify-commit`）。
- 执行路径：`execute_safe` 先检查 `args.commits` 非空（为空返回 `CliError::command_usage` + `LBR-CLI-001`）；随后按顺序遍历每个修订，使用 `util::get_commit_base_typed` 解析提交 OID（失败时输出 `error: commit '<rev>' not found.` 并记录 `status: "not_found"`、置 `any_failed = true` 后继续）；加载 `Commit` 对象后，在 `-v` 且非 JSON/quiet 模式下把 `extract_unsigned_commit_payload` 输出至 stdout；调用 `verify_commit_signature_detailed` 获取详细状态、`gpg_output`、`raw_status`、`signer` 与 `warnings`；按 `--raw` 切换 stderr 渲染（`--raw` 抑制人工 warnings）；在 `--json` 模式下通过 `emit_json_data("verify-commit", ...)` 输出 `VerifyCommitOutput`；最后若 `any_failed` 返回 `CliError::silent_exit(1)`。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands::VerifyCommit"] --> B["源码分层<br/>src/command/verify_commit.rs"]
    B --> C["参数模型<br/>VerifyCommitArgs"]
    C --> D["执行路径<br/>execute_safe"]
    D --> E["共享验签核心<br/>commit::verify_commit_signature_detailed"]
    D --> F["输出与错误<br/>stdout(-v)/stderr/emit_json_data + exit 0/1/128/129"]
    E --> G["副作用边界<br/>只读：仅解析修订与验签，零仓库写入"]
```

- 底层操作对象：`Commit` 对象（含 `gpgsig` / `gpgsig-sha256` 头）、`CommitSignatureStatus`（`Good` / `Bad` / `Unsigned`）、外部 `gpg.program` / `gpg.ssh.program` 子进程（带 0700/0600 临时目录与有界读取）及仓库 Vault OpenPGP 公钥。
- 输出与错误契约：人类输出走 stdout（仅 `-v` 载荷）与 stderr（诊断/原始状态/警告）；`--json` / `--machine` 走 `emit_json_data("verify-commit", &VerifyCommitOutput { verified, results }, output)`；零参数报 `LBR-CLI-001`（exit 129），坏对象报 `LBR-REPO-002`（exit 128），验签失败/未签名/未找到以 `silent_exit(1)` 退出 1。
- 副作用边界：严格只读命令，不写入对象库、索引、refs、reflog 或配置数据库；指针布局（`clone --separate-git-dir`）当前按默认策略拒绝。

## 实现历史

- 2026-12-06 Wave AC（`CSN-10` / `#783`）：新增顶层 `libra verify-commit` 子命令（`--raw`/`--no-raw`、`-v`/`--verbose`/`--no-verbose`、`<COMMIT>...`、`--json`），并与 `log`/`show` 的 `--show-signature` / `log.showSignature` 共享 `verify_commit_signature_detailed` 与 `extract_unsigned_commit_payload`；集成测试落位 `tests/command/verify_commit_test.rs`。
- 2026-12-08 Wave AH（`CSN-04` / `#762`）：原始载荷验签支持带 `encoding <charset>` 头与非 UTF-8 提交消息（`TC-0792`）。

## 当前状态

- 公开状态：已公开（`Maintenance And Plumbing`）；模块状态：已导出。
- 用户文档：`docs/commands/verify-commit.md`、`docs/commands/zh-CN/verify-commit.md`。
- Synopsis：`libra verify-commit [OPTIONS] <COMMIT>...`。
- 公开参数：`--raw`、`--no-raw`、`-v`/`--verbose`、`--no-verbose`、`<COMMIT>...`（以及全局 `--json` / `--machine` / `--quiet`）。

## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容差异项 | `git verify-commit --format=<format>` 自定义格式化输出 | 当前保持 `partial` tier；机器消费优先使用 `--json` / `--machine`（返回 `commit`/`verified`/`status`/`signer`/`output`/`raw_status`/`warnings`），后续如需对齐 `--format` 须同步文档与回归测试。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对 `src/command/verify_commit.rs` 与 `src/command/commit.rs`，再同步 `COMPATIBILITY.md`、`docs/commands/{,zh-CN/}verify-commit.md`、`docs/development/plan/plan-20260923-coverage.tsv` 和 `tests/command/verify_commit_test.rs`。
