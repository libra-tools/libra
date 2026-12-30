# memory 命令开发设计

## 命令实现目标

`libra memory` 是「可重建侧表 + 读时新鲜度校验」范式的查询面（ADR-DM-02，
对齐既有 `revision_ordinal` 模式）：读取、搜索并重建 plan-20260926 MEM-01/02
的零权威 Agent 研发历程记忆投影。它不持有任何权威状态，所有 `memory_episode`
都是仓库 durable 事实的纯函数，可随时以 `libra memory rebuild` 重新派生
（GC-DM-01）。

本命令按 `plan-20260926` 完整交付（`DM-06` 实测 `Pc=4 >= 3` 判 `GO`，执行
`DM-07` / `DM-08` / `DM-09` A 组收口）：

- `DM-03`（done）：注册 `libra memory` 公开命令表面（clap 变体、dispatch、
  `command_scope=ReadOnly`、`classify_command=ReadOnly`）。
- `DM-11` / `DM-12`（done）：交付 `status` / `list` / `show` / `rebuild` 行
  为、稳定错误码 `LBR-MEMORY-001/002` 与文档页。
- `DM-04`（done）：交付按 subtree OID 剪枝的树 diff 路径扇出（`paths.rs`）、
  `libra memory recall --path <path> [--limit <n>]`、读时 `drift`
  （`current`/`changed`/`path-gone`）、冻结 `selector_version=1` 排序、raw Unix
  字节契约（`code_path_b64`/`code_path_text`/`quote_pathname_bytes`）与
  `ADR-DM-11` temporal 边不入 `citations` 渲染规则（SQLite + Redb）。
- `DM-05`（done）：交付终态 `agent_session` 适配器
  （`derive_agent_session.rs`）、集合摘要指纹（含 checkpoint 与 `sync_revision`）、
  `stop -> resume` 撤销对账（`revoked_count`）与出窗淘汰（`aged_out_count`），
  不写 `memory_episode_path` 行（`ADR-DM-04`）（SQLite + Redb）。
- `DM-06`（done）：在 live repo `HEAD`（`1775de8179342bbc166892a7981f43481052c187`）
  按规程完成轴 C 分层抽样（`Pc = 4`）与轴 S 检查（`Ps = no-sample`），按合
  并顺序规则 1 判 **`GO`**。
- `DM-07`（done）：交付终态 `agent_run`（`review` / `investigate`）适配器
  （`derive_agent_run.rs`），自建 dirent 名升序 + `memory.horizon_runs` 有界解
  析（选取集合是 `run_id` 前缀，不是最近 N 个；不调用 `list_runs` /
  `list_runs_page`），排除 `paused`、findings 经 `render_untrusted_findings`
  归一化、指纹含 `findings_resolvable`、缺失 `findings_oid` 降级 `unresolved`
  并在对象恢复后自动转回 `resolved`（SQLite + Redb）。
- `DM-08`（done）：交付 Repository 角色按需 SQLite FTS5 外部内容虚表
  （`fts.rs`，首建同事务 `'rebuild'` 回填、事务内旧值回填删除、冻结
  `bm25(memory_episode_fts, 8.0, 4.0, 2.0)` + `ended_at DESC, episode_id ASC`、
  4 KiB / 256 B / 32 词双引号短语转义、`LBR-MEMORY-003/004`、`memory status`
  `'integrity-check'`，Redb 上优雅降级至 `LBR-MEMORY-004`）。
- `DM-09`（done / A 组）：完成 `agent_run` 复核、`tracing/memory.md` 状态切换与
  文档收口。

## 对比 Git 与兼容性

- 兼容级别：`intentionally-different`。Libra-only 确定性 Agent
  development-history 投影，无 Git 类比（`COMPATIBILITY.md` 仅登记这一张表）。
  所有子命令归类 `ReadOnly`，绝不写 `operation` 行。
- 退出码：0 成功；128 `LBR-MEMORY-001`（陈旧 fail-closed）、`LBR-MEMORY-002`
  （Episode 不存在）、`LBR-MEMORY-004`（FTS5 搜索不可用）、
  `LBR-REPO-002`（已有 FTS5 索引维护失败）；129 usage
  （`LBR-CLI-002`、`LBR-MEMORY-003` 查询非法或超限）。非仓库报 `LBR-REPO-001`。
- 稳定错误码契约（ADR-DM-10 / ADR-DM-06）：陈旧投影永不作答，除非显式
  `--allow-stale`；FTS5 不可用时，`search` 返回 `LBR-MEMORY-004`，`status`、`list`、`show` 和 `recall` 仍可用。
  普通投影写入不会创建 FTS 索引。若索引原本不存在，`libra memory rebuild` 后也可能仍不存在。
- 投影写入或 `libra memory rebuild` 期间，若维护已有的 SQLite FTS5 索引失败，
  写入事务会回滚并返回 `LBR-REPO-002`。请暂停投影写入和迁移，保留原始数据库和日志，
  使用支持 FTS5 的 SQLite 构建验证数据库副本后再重试。切勿删除索引。

## 设计方案

### 读取与新鲜度语义（fail-closed）

- `status` 合并读取 `memory_projection_state` 中 `commit`、`agent_session`、
  `agent_run` 三类来源的持久化列（`schema_version`、`rules_version`、
  `horizon_truncated`、`revoked_count`、`aged_out_count`、`rebuilt_at`），并
  在 SQLite 上执行 FTS5 `'integrity-check'` 及 `unresolved_evidence_count` /
  `unknown_outcome_count` 统计。`selector_version` 冻结为 `1`（GC-DM-05）。
- 新鲜度判定按源分类（ADR-DM-03）：`commit` 比较 horizon 窗口 operation 集合
  摘要；`agent_session` 比较 session + checkpoint 集合摘要；`agent_run` 比较
  有界前缀内 `(run_id, terminal_state, findings_oid, findings_resolvable)` 集
  合摘要（正文懒读）。任一来源漂移即判陈旧。
- `list` 按 `(source_kind ASC, source_key ASC)` 返回窗口内 Episode；`show` 按
  `episode_id` 查单条（未命中返回 `LBR-MEMORY-002`）；`recall --path` 按冻结
  `selector_version=1` 与读时 drift 返回路径命中；`search <query>` 按冻结
  `bm25(8.0, 4.0, 2.0)` 返回全文命中。
- `--json`（ER-11）：绝不泄漏主机绝对路径。

### 稳定错误码

| 代码 | 分类 | 触发 | 语义 |
|---|---|---|---|
| `LBR-MEMORY-001` | `repo` | `status`/`list`/`show`/`recall`/`search` 遇到陈旧投影且未传 `--allow-stale` | ADR-DM-10 fail-closed（exit 128） |
| `LBR-MEMORY-002` | `repo` | `show` 传入不存在的 `episode_id` | GC-DM-01 / ADR-DM-01（exit 128） |
| `LBR-MEMORY-003` | `cli` | `search` 查询为空、含 NUL、或超出 4 KiB / 每词 256 B / 32 词上限 | DM-08 查询边界（exit 129） |
| `LBR-MEMORY-004` | `repo` | SQLite FTS5 虚表能力不可用（含注入失败或 Redb 后端） | ADR-DM-06 优雅降级（exit 128，仅影响 `search`） |
| `LBR-REPO-002` | `repo` | 已有 SQLite FTS5 索引维护失败 | 写入事务回滚（exit 128），保留索引 |

### 核心模块（`crates/libra-ai/src/memory/`）

- `episode.rs`：Episode 领域类型、`UUIDv5` 确定性身份与 `content_digest`。
- `derive_commit.rs`：commit/change 适配器与签名头剥离。
- `derive_agent_session.rs`：终态会话适配器、checkpoint 集合摘要与撤销/出窗对账。
- `derive_agent_run.rs`：review/investigate 适配器、`O(horizon_runs)` 有界 top-K
  dirent 选择 + `100,000` 目录项硬上限（超限 fail-closed 不裁剪既有投影）、
  `render_untrusted_findings` 归一化、`findings_resolvable` 指纹、`target_scope`
  严格 revision 范围解析。
- `paths.rs` / `query.rs`：按 subtree OID 剪枝的树 diff、raw Unix 路径字节契约、
  冻结 `selector_version=1` 路径召回与读时 drift。
- `fts.rs`：Repository 角色按需 FTS5 外部内容虚表 top-up、首次创建同事务
  `'rebuild'` 回填、按 `rowid` keyset 分页与字节预算封顶的事务性 `'delete'` 旧值
  回填删除、重建阶段真实 DB/I/O 错误事务回滚传播、冻结 `bm25(8.0, 4.0, 2.0)` 检
  索、字面量短语转义、`LIBRA_TEST_MEMORY_FTS_UNAVAILABLE=1` 测试桩与
  `'integrity-check'`。
- `projection.rs` / `reader.rs`：SQLite + `GitStateStore`（Redb）双后端原子重建、
  对账与只读查询。

## 实现历史

- 2026-10-08（DM-03）：注册公开表面（PR #623，merge `e237365`）。
- 2026-10-09（DM-11）：交付 `status`/`list`/`show`/`rebuild`、`LBR-MEMORY-001/002`
  与文档页。
- 2026-12-03（DM-04 / DM-05）：交付 `recall --path` 与 `agent_session` 适配器
  （SQLite + Redb）。
- 2026-12-03（DM-06 / DM-07 / DM-08 / DM-09）：完成价值门实测（`Pc=4` → `GO`），
  交付 `agent_run` 适配器、FTS5 按需虚表 + `memory search`（`LBR-MEMORY-003/004`）
  及计划收口。

## 当前状态

- 公开状态：`Commands::Memory`（`status` / `list` / `show` / `recall` /
  `search` / `rebuild`）。
- 测试：`tests/command/memory_test.rs`、`tests/memory_projection_test.rs`、
  `tests/memory_recall_test.rs`、`tests/memory_agent_session_test.rs`、
  `tests/memory_agent_run_test.rs`、`tests/memory_search_test.rs`、
  `tests/db_migration_test.rs`。
- 用户文档：`docs/commands/memory.md`、`docs/commands/zh-CN/memory.md`。

## 还未实现的功能

以下能力已按 `plan-20260926` 显式登记至 `DEFER-DM-01..12`（非本切片目标）：

| 类别 | 延后项 | 登记编号 |
|---|---|---|
| 叙述层 | 人工 / host 撰写的 `memory note` 追加修订 | `DEFER-DM-01` |
| 可移植性 | 跨 `clone`/`push`/`cloud` 的 ref 承载 Memory | `DEFER-DM-02` |
| 上下文注入 | prompt 渲染、token 预算与 `ContextSelectionReceiptV1` | `DEFER-DM-03` |
| 其它来源 | `agent_bridge_operation`、未提交 Agent 路径归因、会话全文索引 | `DEFER-DM-04`/`07`/`11` |
| 持久索引 | run 目录持久 keyset 索引（替代 O(run 数) dirent 枚举） | `DEFER-DM-09` |

## 维护要求

- 改进本命令前先阅读 [docs/development/commands/_general.md](_general.md)。
- 任何新增/变更的稳定错误码必须同步 `crates/libra-core/src/utils/error.rs`、
  `docs/error-codes.md` 与 `compat_error_codes_doc_sync`，并补充 Display/category
  pin 测试。
- 冻结读取契约（`selector_version=1`、`bm25(8.0, 4.0, 2.0)`）不可在无
  `selector_version` bump 的前提下改排序或权重。
