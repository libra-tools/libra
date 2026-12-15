# `libra receive-pack` 开发设计（Hidden Plumbing，Issue #1048 / `I1048-06`）

## 命令实现目标

`libra receive-pack` 是隐藏的 Git wire protocol v0/v1 服务端 plumbing 命令，经 stdio 与推送客户端（例如 `libra push`、`ext::git --namespace=<ns> %s <repo>` 或系统 Git `send-pack`）通信，支持全局隐藏 `--namespace` 参数与 `GIT_NAMESPACE` 环境变量，并在 SQLite 仓库中将命名空间引用通过单引用 CAS 写入 `namespace_reference`。

## 对比 Git 与兼容性

- **可见性**：在 `src/cli.rs::Commands::ReceivePack` 上标记 `hide = true`，不出现在面向用户的 `libra --help` 列表（`HIDDEN_COMMANDS` 含 `"receive-pack"`）。
- **命名空间**：复用 `src/internal/protocol/namespace.rs`（`I1048-14` / `I1048-11`）的解析与持久化 API；`--namespace` 覆盖 `GIT_NAMESPACE`（含 `--namespace=""` 清空命名空间）。广告与 `report-status` 均使用客户端未加前缀的 refname（如 `refs/heads/main`、`refs/tags/v1`），实际存储落在 `namespace_reference(namespace, refname, target_oid)`，互不污染默认 `reference` 表。
- **能力通告**：仅通告 `report-status delete-refs object-format=<kind>`，**不**通告 `atomic`；客户端请求未通告能力会在任何引用变更前被拒绝。
- **单引用 CAS 与 pack 发布顺序**：详见内部协议说明 [`docs/development/internal/receive-pack.md`](../internal/receive-pack.md)。

## 设计方案

- 入口：`src/cli.rs` 全局隐藏 `--namespace` 与隐藏子命令 `Commands::ReceivePack(ReceivePackArgs)` → `src/command/receive_pack.rs::execute_safe`。
- 存储双轨派发：通过 `storage::runtime::detect_repo_backend` 区分 `StorageBackendKind::Sqlite` 与 `StorageBackendKind::Redb`（满足 RB-29b AST 守卫）；默认命名空间支持 SQLite 与 Redb，命名空间引用在 SQLite 上写入 `namespace_reference`（Redb 返回显式 `LBR-UNSUPPORTED-001`）。
- 安全与有界读取：限制单条 pkt-line 长度（65,520 字节）、命令段总字节（16 MiB）、命令条数（10,000）与 pack 流上限（1 GiB）；先解析校验全部命令行、能力、OID 与 refname，再接收并解码索引 pack，最后逐引用重读并执行 CAS。
- 检出分支保护：按完整 refname（`refs/heads/<current>`）判定，且仅作用于默认命名空间，不会跨命名空间误拒同名分支。

## 验收与回归

- 集成测试：`tests/command/receive_pack_test.rs`（`receive_pack_hidden_command_registered`、`receive_pack_namespace_advertisement`、`receive_pack_branch_update_report_status`、`receive_pack_malformed_command_writes_no_refs`、`receive_pack_stale_ref_cas`、`receive_pack_rejects_bad_packet_without_ref_write`、`receive_pack_command_doc_guard`、`receive_pack_invalid_refname_writes_no_refs` 等）与 `tests/command/push_test.rs`（`I1048-16`：`receive_pack_advertisement_omits_atomic`、`receive_pack_rejects_unadvertised_capability`；`I1048-18`：`receive_pack_independent_ref_updates`；`I1048-19`：`receive_pack_advertisement_eof_is_read_only`）。
