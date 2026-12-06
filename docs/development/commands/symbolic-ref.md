# `libra symbolic-ref` 开发设计

## 命令实现目标

`libra symbolic-ref` 的目标是读取或更新本地 `HEAD` symbolic ref。由于 Libra refs 存储在 SQLite 中，当前实现只支持本地 HEAD，不支持任意 symbolic refs，并需要用明确错误解释这一设计差异。

## 对比 Git 与兼容性

- 兼容级别：`partial`。Supports local `HEAD` only; other symbolic refs are rejected because Libra stores refs in SQLite

- 当前矩阵明确仍是部分兼容；未覆盖的 Git surface 必须显式列在“还未实现的功能”。


## 设计方案

- 入口与分发：已公开接入 `src/cli.rs::Commands`；已由 `src/command/mod.rs` 导出。CLI 层在 `src/cli.rs` 把解析后的参数交给命令模块，命令模块负责把领域错误转换为 `CliError` / `CliResult`。
- 源码分层：主要实现文件为 `src/command/symbolic_ref.rs`。参数/子命令类型包括：`SymbolicRefArgs`；输出、错误或状态类型包括：源码未暴露独立输出/错误类型，错误通过 `CliResult` 或上层命令错误统一传播；主要执行函数包括：`execute`、`execute_safe`。
- 执行路径：`execute_safe` 负责 CLI 安全包装、错误映射和输出配置；引用路径通过 `Head::current_result` 读取、`Head::update_result(Head::Branch(...))` 更新 SQLite 中的 HEAD `reference` 记录，不涉及 reflog。

- 流程图：以下流程图按当前源码分层展示主路径和底层对象边界，便于维护者把代码入口、执行函数和副作用范围对应起来。

```mermaid
flowchart TD
    A["入口与分发<br/>src/cli.rs::Commands"] --> B["源码分层<br/>src/command/symbolic_ref.rs"]
    B --> C["参数模型<br/>SymbolicRefArgs"]
    C --> D["执行路径<br/>execute / execute_safe"]
    D --> E["底层对象<br/>Branch / Head"]
    D --> F["输出与错误<br/>CliResult"]
    E --> G["副作用边界<br/>写入分支需先预检"]
```

- 底层操作对象：`Head`（SQLite 中的 HEAD 指向、当前分支和 detached 状态）；`is_valid_git_branch_name`（`command::branch` 中的分支名校验自由函数）与 `BranchStoreError`（`internal::branch` 的错误枚举，用于映射 HEAD 读写失败）。命令不实例化 `Branch` 结构，也不做分支读写、过滤或上游关系处理。
- 输出与错误契约：人类输出、`--json` / `--machine` 输出和 quiet/verbose 分支必须继续走现有 `OutputConfig` / `emit_json_data` / `CliError` 路径；新增失败模式要补稳定错误码、用户提示和回归测试。
- 副作用边界：凡是写入索引、对象库、refs/HEAD、reflog、SQLite/D1、工作树或远端的路径，都必须先完成参数校验和 dry-run/预检分支，再执行持久化，避免部分写入后静默成功。

## 实现历史

- 本节依据本地 main 分支提交历史重写，筛选与该命令实现、测试或文档路径直接相关的提交；以下是归纳后的实现脉络。
- 2026-05-07 `5e35e112`（`feat(commands): support symbolic-ref (#360)`）：基础实现节点：support symbolic-ref (#360)；当前实现的主要轮廓可追溯到该提交。
- 2026-10-20（issues/479 SR-01）：`-d`/`--delete` 落地（ADR-PL-08）：`-d HEAD` → 128 `deleting 'HEAD' is not allowed`；`-d <其它名称>` → 128 `Cannot delete <name>, not a symbolic ref`；`-q -d` 保持 fatal（git 实跑口径）；任何删除请求都不写状态。测试 `symbolic_ref_test::symbolic_ref_delete_matrix` + EC-01 契约行；COMPATIBILITY.md `:203` 原行追加。
- 2026-06-06 `66d34f39`（`feat(symbolic-ref): parse and reject -d/--delete (HEAD-only intentional difference)`）：该提交曾尝试加入 `-d`/`--delete` 解析与拒绝；2026-10-20 SR-01 按 ADR-PL-08 重新落地为可解析的 128 拒绝（git t1401 契约）。
- 2026-05-08 `19b28be6`（`fix(symbolic-ref): handle repository and quiet errors (#362)`）：实现修正：handle repository and quiet errors (#362)；该节点把边界行为、错误处理或兼容差异纳入当前实现约束。
- 历史结论：当前文档应以这些提交之后的代码、测试和兼容矩阵为准；更早的迁移式文档只保留为背景，不再作为事实来源。

## 当前状态

- 公开状态：已公开；模块状态：已导出。
- 用户文档：`docs/commands/symbolic-ref.md`。
- Synopsis：`libra symbolic-ref [-q | --quiet] [--short] [HEAD [<ref>]]`。
- 公开参数/子命令包括：`-q, --quiet`、`--short`、`-d, --delete`（git t1401 契约：永不删除，128 拒绝）、`<NAME>`（读取/更新的 symbolic ref，当前仅支持 HEAD）、`<REF>`（新的 symbolic 目标，必须为 refs/heads/<branch>）。


## 还未实现的功能

| 类别 | 未完成项 | 当前处理 |
|---|---|---|
| 兼容矩阵说明 | Supports local `HEAD` only; other symbolic refs are rejected because Libra stores refs in SQLite | 按当前兼容矩阵保留；实现状态变化时同步 `_compatibility.md` 和测试证据。 |

## 维护要求

- 改进本命令前，必须先阅读并遵循 [docs/development/commands/_general.md](_general.md)；这是命令设计、实现、测试和文档同步的强制要求。
- 任何行为变更都要先核对实现源码，再同步 `COMPATIBILITY.md`、`docs/commands/<cmd>.md` 和相关测试。
- 新增 Git 兼容参数时必须明确 tier、错误码、JSON/机器输出契约和回归测试。

- 2026-11-23（PM-32 / #711）：支持 `refs/remotes/<remote>/HEAD` 的读/写/删除——`remote_head_remote` 解析名称，`run_remote_head` 读（`Head::remote_current_result`）、写（仅同远端 `refs/remotes/<remote>/<branch>`，否则 `LBR-CLI-003`）、删（新增 `Head::delete_remote_head`，事务内 `delete_many`）。回归：`command::symbolic_ref_test::symbolic_ref_remote_head_read_write_delete`（AC1–AC5）。

- 2026-11-23（PM-21a / #711）：`refs/heads/<branch>` 读写删除落在 `symbolic_ref` 表（`run_local_symref`，同一写事务内先查同名实体分支，触发器为第二道防线；目标仅接受 `refs/heads/*` 或 `refs/remotes/<remote>/*`，非法分支名 `LBR-CLI-003`；`-d` 未命中沿用 Git 的 `Cannot delete <name>, not a symbolic ref` + 128）。新增 `Branch::find_branch_or_symref_result[_with_conn]`（只解析一层），`checkout` 的目标解析改用它，`-f <symref-branch>` 连续两次检出一致（分离 HEAD）。回归：`symbolic_ref_heads_symref_read_write_delete`、`checkout_resolves_a_refs_heads_symref_twice`；加强 `symbolic_ref_delete_matrix`（先提交使 `main` 成为实体分支行，`-d refs/heads/main` 前后 `show-ref` 快照相等）。

- 2026-12-01（`SY-01` / #556）：新增仅限 Repository 角色的内部通用符号引用表 `symbolic_reference`（迁移版本 `2026120101`，含 `(name, COALESCE(worktree_id, ''))` 唯一索引与非空受保护 `down` 迁移），遵循 GC-13 角色隔离（永不写入全局配置库），并在 `db_migration_test::sy01_*` 与 `old_reader_oracle_test` 锁定旧二进制无写入拒绝；若需恢复旧环境请升级安装 `>= SY-01` 的 Libra 版本（不可原地降级含数据的仓库）。
- 2026-12-01（`SY-12` / #556，ADR-SY-02）：新增内部 SeaORM model `crates/libra-model/src/symbolic_reference.rs`（导出为 `internal::model::symbolic_reference`）及内部读写/校验/作用域绑定模块 `src/internal/symbolic_ref.rs`（不暴露公开 CLI 写入口）。校验规则：`refs/*` 经完整 refname 校验并强制绑定共享作用域（`worktree_id IS NULL`，拒绝显式非空 `worktree_id`）；根级名称仅接受合法 Git 大写 pseudoref 语法并显式绑定 `WorktreeScope`（拒绝空 linked `worktree_id`）；拒绝 `HEAD`、`refs/remotes/<remote>/HEAD` 与六个历史伪引用（`ORIG_HEAD`/`MERGE_HEAD`/`CHERRY_PICK_HEAD`/`REVERT_HEAD`/`REBASE_HEAD`/`FETCH_HEAD`）；target 原样保存（接受 `nowhere`、完整 ref 与自引用），拒绝空串、NUL、换行、控制字符与非法 ref/路径穿越形态。提供点查/单行 `_with_conn` 接口（`create_with_conn` 对同 scope 重名 fail-closed 返回 `AlreadyExists` 且不覆盖、`find_with_conn`、`update_target_with_conn`、`delete_with_conn`）。测试：`internal::symbolic_ref::tests::sy12_*`（7 个单元测试）。
- 2026-12-01（`SY-13` / #556，GC-SY-05）：将 `symbolic_reference` 纳入 `src/command/worktree/operations.rs::gc_worktree_scoped_rows_strict`（SQLite 单事务内按 `worktree_id = ?` 精确清理，绝不触及 `worktree_id IS NULL` 的共享 `refs/*` 行或其它 worktree 行），确保 `worktree remove --delete-dir`、`worktree prune` 与同路径 `worktree add` 重建彻底清理根级 scoped 符号引用而不复活。保留既有 `worktree_id` 共享冲突拒止守卫；通过 `sqlite_master` 检查容忍 pre-SY-01 缺表测试库，但对真实 DB 错误（含 `sqlite_master` 探测与 `DELETE` 触发器/IO 故障）fail-closed 中止 `add` 或将 `remove`/`prune` 保持 tombstone。测试：`command::worktree_test::sy13_*`（7 个集成测试）。
- 2026-12-03（`SY-09` / `2026120301_symbolic_reference_canonical`）：规范化旧全名 `Branch` 行（本地 `refs/heads/<name>` 与同远端 `refs/remotes/<remote>/<name>`，其中 Guard #3 仅对远端分支 `<short>` 后缀或非 `refs/` 短名拒绝 `//` 以兼容含 `ssh://` 等旧 URL 远端），对冲突/畸形行 fail-closed 中止迁移；安装 `canonical_reference` 视图统一四类引用名称，安装 `idx_reference_remote_head_unique` 唯一偏索引保障每远端至多一行 `Head`（含既有重复行前置校验）；受控 `down` 拒绝非空表降级并维持四角色隔离与旧二进制无写入拒绝（`db_migration_test::sy09_*`、`old_reader_oracle_test::sy09_*`）。
- 2026-12-03（`SY-14` / `2026120302_symbolic_reference_triggers`）：安装三个含前导 `kind` 的部分 B-tree 索引（`idx_reference_local_branch_name`、`idx_reference_remote_branch_name`、`idx_reference_tag_name`）与四条 `AFTER INSERT/UPDATE` 跨表/层级触发器（`trg_reference_after_{insert,update}_canonical_guard`、`trg_symbolic_reference_after_{insert,update}_canonical_guard`），以大小写敏感字面字节比较阻止同名及 `/` 父子冲突与 `refs/` 前缀非规范 `Branch` 写入，且触发器 `RAISE(ABORT)` 回滚外层写事务；Redb 侧在 `RedbGitStore` 懒建表 `SYMBOLIC_REFERENCE_TABLE` 并于同 `WriteTransaction` 内对等校验（保持新建库 61 表清单不变）。测试：`db_migration_test::sy14_*`（含 `EXPLAIN QUERY PLAN` 索引寻址验证）、`old_reader_oracle_test::sy14_*`。
- 2026-12-03（`SY-07` / ADR-SY-03）：在 `src/internal/symbolic_ref.rs` 与 `RedbGitStore::resolve_symbolic_ref_snapshot` 实现统一 `RefHop` 逐跳解析器：固定 `WorktreeScope`，单读取快照（SQLite 读事务 / Redb MVCC `ReadTransaction`）跨 `symbolic_reference`、本地 `HEAD`（`Head::current_for_scope_result_with_conn`）与远端 `HEAD`（URM-01 `Head::remote_current_result_with_conn`）解析；visited 集以 `(effective_scope, name)` 判环、最大深度 `MAX_SYMBOLIC_REF_DEPTH = 32`、detached 本地/远端 HEAD 作为终点返回 `DetachedHeadTarget` 不泄露 OID、DB/损坏错误绝不降级为 `Missing`。测试：`internal::symbolic_ref::tests::sy07_*`（10 项）。
- 2026-12-03（`SY-02`、`SY-08`、`SY-03`、`SY-10`、`SY-11` / #556）：全面接入通用非 `HEAD` 符号引用（`refs/*` 共享与大写根级 worktree 隔离）及远端 `HEAD` 符号 CRUD（SQLite + Redb 双后端对等）：
  - 新增 `--no-recurse` 标志并扩展 `SYMBOLIC_REF_EXAMPLES`；所有非 `HEAD` 读写删统一经 `internal::symbolic_ref` 走 `symbolic_reference`（SQLite）/ `SYMBOLIC_REFERENCE_TABLE`（Redb），`Branch::find_branch_or_symref_result[_with_conn]` 亦同步双后端读取 `symbolic_reference`。
  - 真实删除非 `HEAD` 符号引用（人类成功静默），保留 `-d HEAD` 128 永久拒绝（SR-01）；缺失/非符号普通与 `--short` 读取统一 128/`LBR-CLI-003`（`ref <name> is not a symbolic ref`），`-q` 人类静默 exit 1、`--json -q` exit 1 + 空 stdout + stderr 结构化 envelope（同步更新 `plumbing_exit_contract_test` 中 `symbolic-ref non-HEAD` 为 128）。
  - 远端 `HEAD` 通过 `Head::{set,delete}_symbolic_remote_head` 单事务读写删，禁止 direct/symbolic 互覆并经 `sy03_direct_remote_head_symbolic_ref_rejected` / `sy03_symbolic_remote_head_update_ref_rejected` 双向联合验证 #541 `update-ref` 边界。
  - `shorten_ref_name` 实现完整 Git `--short` 规则（覆盖 TC-3158 UTF-8、TC-3159 `refs/remotes/<r>/HEAD -> <r>`、TC-3160 `refs/headsXfoo -> headsXfoo`、TC-3161 `refs/heads/%foo -> %foo`），并为通用/远端 `HEAD` 开启 `--json` 成功输出（`{name, target, short, action}`）。测试：`command::symbolic_ref_test::{sy02_*,sy08_*,sy03_*,sy10_*,sy11_*}`、`command::symbolic_ref::tests::sy02_*`、`command::plumbing_exit_contract_test`。

- 2026-12-06（Wave AD `RBT-04` / `#556`）：落地双后端 `list_symbolic_refs`（支撑 `for-each-ref --include-root-refs` 与 `branch` 符号引用列表）、原子直接引用覆写，以及非 `refs/heads/*` 的 `HEAD` 指向与 `checkout` 支持（`TC-0347`）。
