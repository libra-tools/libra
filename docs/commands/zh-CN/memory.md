# `libra memory`

检查、搜索并重建 Libra 确定性的 Agent 研发历程记忆投影。

## 概要

```bash
libra memory status
libra memory list
libra memory show <episode-id>
libra memory recall --path <path> [--limit <n>]
libra memory search <query> [--limit <n>]
libra memory rebuild
libra memory status --allow-stale
```

## 说明

`libra memory` 读取、检索并重建仓库级、零权威的 Agent 研发事实投影。每条
`memory_episode` 都是仓库持久化事实（`commit` / change 修订、终态
`agent_session` 与终态 `agent_run` `review`/`investigate` manifest）的纯函数，
因此投影不持有任何权威状态，并且随时可以通过 `libra memory rebuild` 重新派生
（GC-DM-01）。记忆投影不随 `clone` / `push` / `cloud` 同步（ADR-DM-02）。

所有子命令都是**只读**的——它们绝不写 `operation` 行。

**新鲜度（fail-closed，ADR-DM-10）：** 投影只在其最后一次 `rebuild` 时刻是
最新的。新的 commit、终态化/恢复的 agent 会话、迟到 checkpoint、新增/删除/暂
停的 review/investigate run，或 `findings_oid` 对象缺失/恢复，都会把底层事实推
进到已存指纹之外，使投影变陈旧。除非你传入 `--allow-stale`，否则 `status`、
`list`、`show`、`recall` 与 `search` 会拒绝从陈旧投影作答并退出 `128`、返回
`LBR-MEMORY-001`。传入 `--allow-stale` 时，JSON 信封会标记 `"stale": true`，
人类可读输出会打印横幅；不传时，投影会在下一次 `libra memory rebuild` 时刷新。

**来源、`recall --path` 与 `search`：**

- `commit` Episode 通过按 subtree OID 剪枝的树 diff 扇出代码路径（保留 Unix
  原始字节与 `blob_oid_at_end`），参与 `list`、`show`、`recall --path` 与
  `search`。
- `agent_session` Episode 派生自终态捕获会话（`stopped` 且 `stopped_at` 非空
  → `succeeded`；`quarantined` → `aborted`；未识别状态 → `unknown`；
  `pending`/`active`/`condensed` 或 `stopped_at` 为空不产出）。其
  `anchor_commit` 取自最新 checkpoint 的 `parent_commit`（未提交时保持
  `null`，绝不使用 `tree_oid`）。恢复（`resume`）已停止会话后对账删除其投影
  Episode（计入 `revoked_count`）。`agent_session` 会出现在 `list`、`show` 与
  `search` 中，但按 ADR-DM-04 不写入任何路径行，因此不参与 `recall --path`。
- `agent_run` Episode 派生自 `.libra/sessions/agent-runs/` 下已终态的
  `libra review` 与 `libra investigate` run 目录（`paused` 的 investigate run
  与进行中 run 的 `terminal_state` 为空，不产出 Episode）。枚举在 `100,000`
  条目录项硬上限内扫描 dirent 名（超限时 fail-closed 且不裁剪既有投影），仅在
  内存中保留按 `run_id` 升序最小的 `memory.horizon_runs`（默认 `2000`）个前缀，
  并最多解析 `memory.horizon_runs` 份 `state.json`——**选取集合是 `run_id` 前
  缀，不是最近 N 个**（GC-DM-06）。findings 正文按 `findings_oid` 懒读，并在写入 `body` 与
  `memory_episode_search_doc` 前经 `render_untrusted_findings` 归一化（剥离
  ANSI/OSC/控制字符，ADR-DM-05）。当 `findings_oid` 对象不可解析时，保留
  Episode（正文为空）并将对应证据边标为 `unresolved`；对象恢复后指纹中的
  `findings_resolvable` 翻转，下一次 `rebuild` 自动恢复正文与 `resolved` 状态。
  仅当 `target_scope` 能解析为受支持的 `<from>..<to>` revision 范围且两端提交均
  可在对象库解析时才派生路径行；自然语言 topic 不产出路径行。
- `recall --path` 按冻结的 `selector_version=1` 确定性排序（精确原始字节路径
  > 目录前缀 > 最近祖先目录 > `ended_at DESC` > `outcome` 权重 >
  `episode_id ASC`），仅在读时对照当前 `HEAD` 计算 `drift`（`current`、
  `changed`、`path-gone`）并受 `--limit`（默认 `20`）封顶；路径通过
  `code_path_b64` / `code_path_text` 保真输出；`temporal` 证据边绝不进入
  `citations`（ADR-DM-11）。
- `search <query>` 在按需创建的 SQLite FTS5 外部内容虚表 `memory_episode_fts`
  （仅在 Repository 角色库首次搜索时同事务创建并 `'rebuild'` 回填，ADR-DM-06）
  上执行冻结权重 `bm25(memory_episode_fts, 8.0, 4.0, 2.0)`（依次对应
  `title`、`body`、`paths_text`）排序，tie-break 为 `ended_at DESC,
  episode_id ASC`。查询受 4 KiB 总长、每词 256 B、最多 32 词封顶，每词按双引
  号短语转义（内部 `"` 双写），非法或超限返回 `LBR-MEMORY-003`。FTS5 不可用时
  （含 Redb 仓库），`search` 返回 `LBR-MEMORY-004`，`status`、`list`、`show` 和 `recall` 仍可用。
  普通投影写入不会创建 FTS 索引。若索引原本不存在，`libra memory rebuild` 后也可能仍不存在。

重建会先派生输入，再替换已存投影。Episode、证据、路径、搜索文档、FTS5 posting
和投影状态在同一事务中提交。来源读取或持久化失败时，保留上一份已提交投影及其状
态；原有的新鲜度检查仍然生效。

投影写入或 `libra memory rebuild` 期间，若维护已有的 SQLite FTS5 索引失败，
写入事务会回滚并返回 `LBR-REPO-002`。请暂停投影写入和迁移，保留原始数据库和日志，
使用支持 FTS5 的 SQLite 构建验证数据库副本后再重试。切勿删除索引。

## 子命令

| 子命令 | 说明 |
|--------|------|
| `status` | 报告投影新鲜度、horizon 状态、持久化计数器与 FTS5 integrity-check 结果 |
| `list` | 列出当前窗口内的已派生记忆 Episode（含 `commit`、`agent_session` 与 `agent_run`） |
| `show` | 渲染单条已派生记忆 Episode（含 `commit`、`agent_session` 与 `agent_run`） |
| `recall` | 按 `--path`（及最近祖先目录）召回路径索引 Episode 并计算读时 `drift` |
| `search` | 基于冻结 BM25 权重的全文检索（`title`、`body`、`paths_text`） |
| `rebuild` | 从当前事实重新派生零权威投影 |

## 选项

| 标志 | 子命令 | 说明 |
|------|--------|------|
| `--allow-stale` | `status`、`list`、`show`、`recall`、`search` | 即使投影陈旧也作答（ADR-DM-10）；在 `--json` 中标记 `"stale": true`，在人类可读输出中打印横幅 |
| `--reveal` | `show` | 显示完整 Episode 正文（默认在正文为空时显示占位提示） |
| `--path <path>` | `recall` | 仓库相对代码路径（保留 Unix 原始字节，不做有损 UTF-8 转换） |
| `--limit <n>` | `recall`、`search` | 最大返回条数（以及 `recall` 读时 drift 解析上限，默认 `20`） |
| `<query>` | `search` | 纯文本检索词（最多 4 KiB、每词 256 B、最多 32 词；双引号短语转义） |
| `--json` | 全部 | 结构化 JSON 信封（全局标志） |

## 人类可读输出

`status`（新鲜时）逐行打印各项持久化值及 FTS5 完整性与诊断计数。

```text
schema_version:      1
selector_version:    1
rules_version:       1
horizon_truncated:   false
revoked_count:       0
aged_out_count:      0
rebuilt_at:          1791541568
fts_integrity:       ok
unresolved_evidence: 0
unknown_outcomes:    0
```

投影陈旧且传入 `--allow-stale` 时，会先打印横幅：

```text
memory projection is stale
schema_version:      1
...
```

`list` 每条 Episode 打印一行制表符分隔：`episode_id`、`source_kind` 与
`title`。

`show` 打印该 Episode 的身份、`outcome`、`title`、正文、非 temporal `citations`、
`temporal` 链接与路径。

`search` 打印按 BM25 排序的命中行（`episode_id`、BM25 分数、`source_kind`、
`outcome`、`title`）以及非 temporal `citations:` 与单独的 `temporal-links:`。

## JSON 输出

`--json` 使用命令特定的信封：

- `memory`（`status` / `list` / `show` / `recall` / `search` / `rebuild`）

每个信封携带 `data` 对象。`status` 保留 DM-11 冻结字段并增补 `fts_integrity`、
`fts_integrity_ok`、`unresolved_evidence_count` 与 `unknown_outcome_count`：

```json
{
  "ok": true,
  "command": "memory",
  "data": {
    "schema_version": 1,
    "stale": false,
    "selector_version": 1,
    "rules_version": 1,
    "horizon_truncated": false,
    "revoked_count": 0,
    "aged_out_count": 0,
    "rebuilt_at": 1791541568,
    "fts_integrity": "ok",
    "fts_integrity_ok": true,
    "unresolved_evidence_count": 0,
    "unknown_outcome_count": 0
  }
}
```

`list` 返回 `data.episodes` 数组（包含 `commit`、`agent_session` 与
`agent_run`）；`show` 返回单个 Episode 对象，区分非 temporal 的 `citations` 与
完整 `evidence`（temporal 边均带 `"confidence": "temporal"`）以及 `paths`
（`code_path_b64` + `code_path_text`）；`recall` 返回 `selector_version`、
`stale`、`query_path_b64`、`query_path_text`、`limit` 及有序 `hits`（含读时
`drift`、`matched_path`、`citations` 与 `evidence`）；`search` 返回
`selector_version`、`stale`、`query`、`limit` 与按 BM25 排序的 `hits`；
`rebuild` 返回重建报告（`projected`、`horizon_truncated`、`revoked_count`、
`aged_out_count`）。

## 示例

```bash
# 显示投影新鲜度 / horizon 状态
libra memory status

# 列出窗口内的已派生记忆 Episode
libra memory list

# 显示单条已派生记忆 Episode
libra memory show <episode-id>

# 按路径召回 Episode 并计算读时 drift
libra memory recall --path src/main.rs

# 基于冻结 BM25 权重全文搜索 Episode
libra memory search "retry loop"

# 重建零权威投影（GC-DM-01）
libra memory rebuild

# 从陈旧投影作答（默认 fail-closed）
libra memory status --allow-stale

# 面向 agent 的结构化 JSON 信封
libra --json memory status
```

`libra memory --help` 会渲染同样的横幅，使文档与 CLI 表面保持一致（跨切面
`--help` EXAMPLES 推出，见 `docs/development/commands/_general.md` 条目 B）。

## 备注

- 该命令需要 Libra 仓库，因为投影位于仓库存储中，且需要仓库 id 来限定 Episode 范围。
- `memory rebuild` 在分支 tip 的首父链中读取最多 `memory.horizon`（默认
  `5000`）个提交/会话，并最多解析 `memory.horizon_runs`（默认 `2000`）份 run
  的 `state.json`（选取集合是 `run_id` 前缀，不是最近 N 个）；`revoked_count`
  与 `aged_out_count` 是这次对账中被删除的行数（GC-DM-01）。
- 投影的 `--json` 绝不泄漏主机绝对路径（ER-11）；代码路径以仓库相对字节串形式输出。
- 稳定错误码：`LBR-MEMORY-001`（投影陈旧 fail-closed）、`LBR-MEMORY-002`（Episode
  不存在）、`LBR-MEMORY-003`（检索查询非法或超限）、`LBR-MEMORY-004`（FTS5 不可
  用，仅影响 `search`）、`LBR-REPO-002`（已有 FTS5 索引维护失败，写入回滚）。
