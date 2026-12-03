# `libra memory`

检查并重建 Libra 确定性的 Agent 研发历程记忆投影。

## 概要

```bash
libra memory status
libra memory list
libra memory show <episode-id>
libra memory recall --path <path> [--limit <n>]
libra memory rebuild
libra memory status --allow-stale
```

## 说明

`libra memory` 读取并重建仓库级、零权威的 Agent 研发事实投影。每条
`memory_episode` 都是仓库已提交事实（`commit` / change 修订及终态
`agent_session`）的纯函数，因此投影不持有任何权威状态，并且随时可以通过
`libra memory rebuild` 重新派生（GC-DM-01）。

所有子命令都是**只读**的——它们绝不写 `operation` 行。

**新鲜度（fail-closed，ADR-DM-10）：** 投影只在其最后一次 `rebuild` 时刻是
最新的。新的 commit、终态化/恢复的 agent 会话或迟到 checkpoint 都会把底层事
实推进到已存指纹之外，使投影变陈旧。除非你传入 `--allow-stale`，否则
`status`、`list`、`show` 与 `recall` 会拒绝从陈旧投影作答并退出 `128`、返回
`LBR-MEMORY-001`。传入 `--allow-stale` 时，JSON 信封会标记 `"stale": true`，
人类可读输出会打印横幅；不传时，投影会在下一次 `libra memory rebuild` 时刷新。

**来源与 `recall --path`：**

- `commit` Episode 通过按 subtree OID 剪枝的树 diff 扇出代码路径（保留 Unix
  原始字节与 `blob_oid_at_end`），参与 `list`、`show` 与 `recall --path`。
- `agent_session` Episode 派生自终态捕获会话（`stopped` 且 `stopped_at` 非空
  → `succeeded`；`quarantined` → `aborted`；未识别状态 → `unknown`；
  `pending`/`active`/`condensed` 或 `stopped_at` 为空不产出）。其
  `anchor_commit` 取自最新 checkpoint 的 `parent_commit`（未提交时保持
  `null`，绝不使用 `tree_oid`）。恢复（`resume`）已停止会话后对账删除其投影
  Episode（计入 `revoked_count`）。`agent_session` 会出现在 `list` 与 `show`
  中，但按 ADR-DM-04 不写入任何路径行，因此不参与 `recall --path`。
- `recall --path` 按冻结的 `selector_version=1` 确定性排序（精确原始字节路径
  > 目录前缀 > 最近祖先目录 > `ended_at DESC` > `outcome` 权重 >
  `episode_id ASC`），仅在读时对照当前 `HEAD` 计算 `drift`（`current`、
  `changed`、`path-gone`）并受 `--limit`（默认 `20`）封顶；路径通过
  `code_path_b64` / `code_path_text` 保真输出；`temporal` 证据边绝不进入
  `citations`（ADR-DM-11）。

重建会先派生输入，再替换已存投影。Episode、证据、路径和投影状态在同一事务中提交。来源读取或持久化失败时，保留上一份已提交投影及其状态；原有的新鲜度检查仍然生效。修复报错原因后，可重新运行 `libra memory rebuild`。

## 子命令

| 子命令 | 说明 |
|--------|------|
| `status` | 报告投影新鲜度 / horizon 状态与持久化计数器 |
| `list` | 列出当前窗口内的已派生记忆 Episode（含 `commit` 与 `agent_session`） |
| `show` | 渲染单条已派生记忆 Episode（含 `commit` 与 `agent_session`） |
| `recall` | 按 `--path`（及最近祖先目录）召回路径索引 Episode 并计算读时 `drift` |
| `rebuild` | 从当前事实重新派生零权威投影 |

## 选项

| 标志 | 子命令 | 说明 |
|------|--------|------|
| `--allow-stale` | `status`、`list`、`show`、`recall` | 即使投影陈旧也作答（ADR-DM-10）；在 `--json` 中标记 `"stale": true`，在人类可读输出中打印横幅 |
| `--reveal` | `show` | 显示完整 Episode 正文（默认只显示占位提示） |
| `--path <path>` | `recall` | 仓库相对代码路径（保留 Unix 原始字节，不做有损 UTF-8 转换） |
| `--limit <n>` | `recall` | 最大返回条数与读时 drift 解析上限（默认 `20`） |
| `--json` | 全部 | 结构化 JSON 信封（全局标志） |

## 人类可读输出

`status`（新鲜时）逐个打印各项持久化值。

```text
schema_version:   1
selector_version: 1
rules_version:    1
horizon_truncated: false
revoked_count:     0
aged_out_count:    0
rebuilt_at:        1791541568
```

投影陈旧且传入 `--allow-stale` 时，会先打印横幅：

```text
memory projection is stale
schema_version:   1
...
```

`list` 每条 Episode 打印一行制表符分隔：`episode_id`、`source_kind` 与
`title`。

`show` 打印该 Episode 的身份、`outcome` 与 `title`。`--reveal` 包含完整
正文；不传时正文被省略。

## JSON 输出

`--json` 使用命令特定的信封：

- `memory`（status / list / show / rebuild）

每个信封携带 `data` 对象。`status` 使用冻结的读取契约（DM-11）：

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
    "rebuilt_at": 1791541568
  }
}
```

`list` 返回 `data.episodes` 数组（同时包含 `commit` 与 `agent_session`
Episode）；`show` 返回单个 Episode 对象，区分非 temporal 的 `citations` 与
完整 `evidence`（temporal 边均带 `"confidence": "temporal"`）以及 `paths`
（`code_path_b64` + `code_path_text`）；`recall` 返回 `selector_version`、
`stale`、`query_path_b64`、`query_path_text`、`limit` 及有序 `hits`（含读时
`drift`、`matched_path`、`citations` 与 `evidence`）；`rebuild` 返回重建报告
（`projected`、`horizon_truncated`、`revoked_count`、`aged_out_count`）。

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

- 该命令需要 Libra 仓库，因为投影位于 `.libra/libra.db`，且需要仓库 id 来
  限定 Episode 范围。
- `memory rebuild` 在分支 tip 的首父链中读取最多 `memory.horizon`
  （默认 `5000`）个提交；`revoked_count` 与 `aged_out_count` 是这次对账中
  被删除的行数（GC-DM-01）。
- 投影的 `--json` 绝不泄漏主机绝对路径（ER-11）；代码路径以仓库相对字节串
  形式输出。
