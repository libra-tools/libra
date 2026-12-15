# update-ref 命令开发设计

## 命令实现目标

`libra update-ref` 安全地更新、创建或删除 `HEAD`、`refs/heads/*`、`refs/tags/*` 与 `refs/remotes/*`（普通远端分支与 direct Detached remote HEAD），支持可选 compare-and-swap（CAS）及 `--stdin [-z]` 事务协议。ref 读取、策略/作用域检查、写/删与 reflog 写入在同一 SQLite 写事务（或 Redb 原子 CAS）内完成，失败零写。

## 对比 Git 与兼容性

- 兼容级别：`partial`。
- 已交付范围（#479 `DEFER-04` delivered 部分）：
  - `HEAD`：默认解引用 attached HEAD（仅移动当前分支 tip，写当前分支 + pinned scope `HEAD` 两条 reflog）与 detached HEAD CAS 更新（仅移动当前 worktree `HEAD`，写 scoped `HEAD` reflog）；argv 与 `--stdin` 均支持，含 `HEAD` ↔ `refs/heads/<current>` 规范别名去重（`including one via symref 'HEAD'`）。
  - `refs/heads/<branch>`：本地分支 commit CRUD/CAS，原子校验 `protect`/`archive`（`LBR-POLICY-001`）与跨 worktree 检出守卫（`LBR-CONFLICT-001`）。
  - `refs/remotes/<remote>/<branch>`：远端跟踪分支 commit CRUD/CAS（argv 与 `--stdin`），保留斜杠分支名，允许未配置 remote，不施加本地分支策略守卫。
  - `refs/remotes/<remote>/HEAD`：direct remote HEAD 的 Detached commit OID CRUD/CAS（argv 与 `--stdin`）；seeded `Head::Branch` 符号行在默认、`--no-deref` 与 `option no-deref` 下均拒绝且零写（管理符号 remote HEAD 请用 `symbolic-ref`）。
  - `refs/tags/<tag>`（含 `refs/tags/HEAD`）：argv 与 `--stdin` CRUD/CAS，原样保留已存在有效 commit/tag/tree/blob 的对象 id；annotated tag 经严格 header 校验与有界上限（单 tag `<= 1 MiB`、链累计 `<= 4 MiB`、深度 `<= 64`、防环）校验至终叶。
  - `--create-reflog`：公开兼容 no-op（Libra 始终在成功更新 ref 时写 reflog，不引入独立 reflog 开关引擎）。
- Wave AC（2026-12-06，`RBT-02`）全量关闭 `DEFER-UR-01..07`：
  - `DEFER-UR-01`（已闭环）：可写 worktree 作用域伪引用（`ORIG_HEAD`、`CHERRY_PICK_HEAD`、`MERGE_HEAD`、`REVERT_HEAD`、`REBASE_HEAD`、`FETCH_HEAD`）。
  - `DEFER-UR-02`（已闭环）：任意 `refs/*` 命名空间（含 `refs/notes/*` 同步、`refs/prefetch/*`、`refs/bundle/*`、`refs/odd/*` 等）。
  - `DEFER-UR-03`（已闭环）：`--no-deref HEAD` / stdin `option no-deref` 直接分离 `HEAD`、`-d HEAD` / stdin `delete HEAD` 以及 unborn `HEAD` 创建。
  - `DEFER-UR-04`（已闭环）：符号 `refs/remotes/<r>/HEAD` 的默认解引用与 `--no-deref` 读写删。
  - `DEFER-UR-05`（已闭环）：`--stdin [-z]` `symref-update`/`symref-create`/`symref-delete`/`symref-verify` 与非 `-z` C 风格引号解码。
  - `DEFER-UR-06`（已闭环）：direct detached remote `HEAD` 在 `branch -r`/`-a`、`show-ref` 与 `for-each-ref` 中可见。
  - `DEFER-UR-07`（已闭环）：`refs/tags/*` 允许对象库中存在的悬空/畸形 tag 对象（每跳 tag `<= 1 MiB`）。

## 设计方案

- **入口与固定 Scope（GC-UR-03 / URH-01）**：
  - `execute_safe` 入口即通过 `WorktreeScope::for_request()` 固定本次请求的 `scope`，并通过 `request_storage_dir()` / `request_db()` 打开对应仓库存储，不再在事务或 reflog 层从 ambient cwd 推导 `worktree_id`。
  - 所有 HEAD 读写均显式调用 `Head::current_for_scope_result_with_{conn,store}`、`Head::update_for_scope_result_with_{conn,store}` 与 `Head::branch_checked_out_elsewhere_for_scope_result_with_{conn,store}`；reflog 显式调用 `Reflog::insert_single_entry_for_scope` 与 `Reflog::build_reflog_write_for_scope_with_store`。
- **目标路由（`UpdateRefTarget`）**：
  - `parse_update_ref_target` 统一解析 `HEAD`、`refs/heads/<branch>`、`refs/remotes/<remote>/HEAD`、`refs/remotes/<remote>/<branch>`（按首个 `/` 切分以保留分支斜杠）、`refs/tags/<tag>`（含 `refs/tags/HEAD`），并调用 `util::is_valid_refname` 校验格式。
  - 远端跟踪分支读时优先查规范键 `(refs/remotes/<remote>/<branch>, Some(remote))`，回退兼容旧短键 `(<branch>, Some(remote))`（双存在则 fail-closed），新建统一写规范键。
  - Tag 使用 `crates/libra-core/src/internal/tag.rs` 的 `_with_conn` 事务辅助函数（`find_tag_ref_with_conn`、`upsert_tag_ref_with_conn`、`delete_tag_ref_with_conn`，重复行 fail-closed）与 Redb `RefKey::Tag { name: "refs/tags/<tag>" }`。
  - Direct remote HEAD 使用 `crates/libra-core/src/internal/head.rs` 的 fallible `query_remote_head_with_conn`（`Result<Option<_>>`，对重复行/非 busy 错误/busy 重试耗尽均 fail-closed）、`Head::remote_current_result_with_{conn,store}`、`Head::update_for_scope_result_with_{conn,store}` 与同连接 `Head::delete_remote_head_with_conn`。
- **统一有界对象解析与 tag-aware 流式探针（URT-01 / URT-02）**：
  - `<newvalue>` 与 `<oldvalue>` 统一经 `util::resolve_object_spec_bounded_typed(..., MAX_TAG_OBJECT_BYTES)` 解析，消除先行无界 `get_object_type`。
  - `Storage::object_type_streaming_probe` / `ClientStorage::get_object_type_streaming` 在 `RemoteStorage` 流式解压读到 `<type> <size>\0` 头后，若为 `Tag` 且超出 `max_tag_bytes = 1 MiB` 立即中止并丢弃流（不消费后续 body），否则以 `O(chunk)` 增量校验完整 `ObjectHash`；`TieredStorage` 将 remote-only 探针直接路由至流式探针（无 4 MiB 上限且不物化本地缓存）。
  - `tag::validate_target_object_for_tag` 对 annotated tag 施加单 tag `1 MiB`、链累计 `4 MiB`、深度 `64`、`visited` 环检测与严格顺序 `object`/`type`/`tag`/`tagger` header 校验，终叶经同一流式探针验证后返回顶层原对象类型，`refs/tags/*` 保存顶层原 OID。
  - `HEAD`/`refs/heads/*`/`refs/remotes/*` 经同一流式探针要求解析结果本身为 `ObjectType::Commit`（不隐式 peel）。
- **两阶段 `--stdin` 规范别名去重与双后端原子性（URH-02）**：
  - `prepare` 阶段（`validate_prepared_batch`）在输出 `prepare: ok` 之前读取 scoped `HEAD` 并执行 `check_canonical_aliases`（按 `CanonicalRef` 去重，捕获 `HEAD` + `refs/heads/<current>` 的全部四类 `update`/`create`/`delete`/`verify` 组合，诊断含 `including one via symref 'HEAD'`）及所有策略/CAS/符号行预检。
  - `commit`（含 EOF 隐式提交）在 SQLite 权威写事务内（或 Redb Phase 1 任何写操作前）再次读取实时 scoped `HEAD` 并执行 `check_canonical_aliases` 后再应用批内变更；Redb Phase 2 记录 `AppliedMutation` 以便意外冲突时回滚已写 ref 与主/次 reflog。
- **错误码**：沿用既有 `StableErrorCode`（无新增稳定码）。`LBR-CLI-003` 的 commit-only 示例限定到 `HEAD`/local branch/remote branch；tag 接受有效 commit/tag/tree/blob。

## 实现历史

- 2026-06-30（GGT-06 part 2）：初版 `refs/heads/*` 单事务 CAS 与 `ReflogAction::UpdateRef`。
- 2026-11-01（issues/479 UR-01）：`--stdin [-z]` 字段分隔协议、事务状态机与 `--no-deref`。
- 2026-12-03（issues/541 URC-01 / URM-01..10 / URT-01..02 / URH-01..02 / URD-01）：扩展至 `HEAD`、`refs/remotes/*`（普通分支 + direct Detached remote HEAD）、`refs/tags/*`（含 tag-aware 流式有界校验）与 `--create-reflog` 兼容 no-op，双后端（SQLite + Redb）及 pinned `WorktreeScope` 全路径对齐。
- 2026-12-08 Wave AH（`LSD-15` / `#960`）：支持操作 `refs/replace*/*` 自定义替换引用命名空间。

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 保持 SQLite 与 Redb 双后端一一配对（遵守 RB-29b AST 守卫），ref 读/写/删与 reflog 必须在单事务/原子 CAS 内完成，且所有 `HEAD` 操作必须使用入口固定的 `WorktreeScope::for_request()`。
- 2026-12-06（Wave AE `CSN-03` / `#758`、`PLM-01` / `#479`）：支持 `refs/replace/*` 及动态 `GIT_REPLACE_REF_BASE` 更新同步，以及 `--stdin` C 风格引号（含 LF）解码。
- 2026-12-08（Wave AG `CFP-19` / `#876`）：任意 `refs/*` 自定义命名空间持久化于 SQLite/Redb `generic_reference`，支持本地 fetch 广告与 `--prune` 清理（`TC-1382`、`TC-1384`）。
