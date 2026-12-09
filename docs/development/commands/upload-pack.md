# `libra upload-pack` 开发设计（Hidden Plumbing，Issue #1048 / `I1048-08`）

## 命令实现目标

`libra upload-pack` 是隐藏的只读 Git wire protocol v0/v1 服务端 plumbing 命令，经 stdio 与拉取/列举客户端（例如 `libra ls-remote`、`libra fetch`、`ext::git --namespace=<ns> %s <repo>` 或系统 Git `fetch-pack` / `ls-remote`）通信，消费 `src/internal/protocol/namespace.rs` 的全局 `--namespace` / `GIT_NAMESPACE` 解析结果，并在 SQLite 仓库上读取 `namespace_reference` 视图。

## 对比 Git 与兼容性

- **可见性**：在 `src/cli.rs::Commands::UploadPack` 上标记 `hide = true`，不出现在面向用户的 `libra --help` 列表（`HIDDEN_COMMANDS` 含 `"upload-pack"`）。
- **命名空间**：复用 `I1048-14` / `I1048-11` 提供的命名空间解析与读取 API；`--namespace` 覆盖 `GIT_NAMESPACE`（`--namespace=""` 等同无命名空间）。启用命名空间时剥离 `refs/namespaces/<ns>/` 前缀并仅暴露该命名空间内引用；无命名空间时同时广告默认引用与完整 `refs/namespaces/<ns>/<ref>` 名称；空命名空间输出与 Git 一致的 `<zero> capabilities^{}\0<caps>\n0000`。
- **能力通告与过滤器策略（`R261209-02` / `#686`）**：基础能力通告 `multi_ack multi_ack_detailed side-band side-band-64k ofs-delta no-progress include-tag [symref=HEAD:<target>] object-format=<kind> agent=libra/<version>`；在 SQLite 与 Redb 双后端经 `load_libra_upload_pack_filter_policy` 读取 `uploadpack.allowfilter`、`uploadpackfilter.allow`、`uploadpackfilter.<type>.allow`（`blob:none`/`blob:limit`/`tree`/`object:type`/`sparse:oid`/`combine`）及 `uploadpackfilter.tree.maxDepth`，仅当 `uploadpack.allowfilter = true` 时通告 `filter`，并通过 `validate_server_filter` 对禁用或超深请求返回 `ERR` pkt-line（未通告 `shallow`/`thin-pack` 仍以退出码 `128` 拒绝）。
- **内部协议与流式边界**：详见内部协议说明 [`docs/development/internal/upload-pack.md`](../internal/upload-pack.md)。

## 设计方案

- 入口：`src/cli.rs` 隐藏子命令 `Commands::UploadPack(UploadPackArgs)`（`CommandPreflight::none()`、`WorktreeRequirement::ReadOnly`）→ `src/command/upload_pack.rs::execute_safe`。
- 存储双轨派发：通过 `storage::runtime::detect_repo_backend` 区分 `StorageBackendKind::Sqlite` 与 `StorageBackendKind::Redb`（满足 RB-29b AST 守卫）；默认命名空间支持 SQLite 与 Redb，命名空间视图在 SQLite 上读取 `namespace_reference`（Redb 返回显式 `LBR-UNSUPPORTED-001`）。
- 安全与流式输出：限制单条 pkt-line（65,520 字节）、want 条数（10,000）、have 条数（100,000）、请求总字节（16 MiB）与协商轮次（256）；仅允许请求当前命名空间已广告的对象 OID；对象遍历只保留 `(ObjectHash, ObjectType)` 元数据并通过 `pack_writer::encode_pack_stream` 与有界通道流式写出 raw 或 sideband-1 pack。

## 验收与回归

- 集成测试：`tests/command/upload_pack_test.rs`（`upload_pack_issue1048_advertisement_namespace`、`upload_pack_issue1048_advertisement_full_namespaced_refs`、`upload_pack_issue1048_advertisement_empty_namespace`、`upload_pack_issue1048_fetch_pack_protocol`、`upload_pack_issue1048_advertisement_disconnect_read_only`、`upload_pack_issue1048_reloads_refs_per_process`、`upload_pack_issue1048_rejects_malformed_request`、`upload_pack_command_doc_guard`）。
