# `libra merge-tree`

在不触碰暂存区（index）、工作树、HEAD 或引用的前提下于内存中执行三方合并（对应 `git merge-tree`）。

## 概要

```bash
libra merge-tree [--write-tree] [OPTIONS] <branch1> <branch2>
libra merge-tree --trivial-merge <base-tree> <branch1> <branch2>
libra merge-tree --stdin [OPTIONS]
```

## 说明

`libra merge-tree` 完全在内存中执行三方合并（支持重命名检测、目录重命名推断与 `-X` 策略选项），不会读取或改写工作树、`.libra/index`、`HEAD` 或任何引用。

- **`--write-tree`**（默认模式）：计算共同祖先（或使用 `--merge-base <TREE_ISH>` 指定的基树），在内存中合并 `<branch1>` 与 `<branch2>`；非 quiet 模式把结果 blob/tree 写入仓库对象库。无冲突时打印结果顶层 tree OID 并退出 `0`，存在冲突时打印结果 tree OID、冲突阶段条目与冲突消息并退出 `1`。
- **`--quiet`**：执行同一合并，但不持久化新 blob 或 tree。普通人类输出模式下，clean/conflict 结果的 stdout 与 stderr 都为零字节，退出码仍分别为 `0`/`1`；致命参数或仓库错误仍按原有方式诊断。若显式请求结构化输出，结果仍包含确定性计算出的 tree OID，但 quiet 模式不会持久化该树。
- **`--trivial-merge`**：传统 3 参数（`<base-tree> <branch1> <branch2>`）只读三方合并检查模式，不向对象库写入任何新 tree，退出 `0`。
- **`--stdin`**：隐含 `-z`，从标准输入读取 `[<base> -- ]<branch1> <branch2>` 合并请求（输入上限 `16 MiB` / `1,024` 条记录，`--json` 模式另限 `32 MiB` 批处理结果留存内存），按 `1\0`/`0\0` NUL 分隔协议流式输出每条合并结果并退出 `0`。
- 遵循 `merge.renames` / `diff.renames`、`merge.renameLimit` / `diff.renameLimit`、`merge.directoryRenames`、`merge.conflictStyle`、`merge.default`、`merge.renormalize` 与 `core.quotePath` 配置（默认重命名上限 `7000`、单个 blob 上限 `64 MiB`）。
- 当 `--write-tree` 未找到 `<branch1>` 与 `<branch2>` 的共同祖先且未指定 `--merge-base` 时，必须传入 `--allow-unrelated-histories`，否则 fail-closed 退出 `128`。

相关命令：[`libra merge`](merge.md)、[`libra merge-base`](merge-base.md) 与 [`libra read-tree`](read-tree.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `--write-tree` | | 执行真实合并并写入结果树对象 | 开启（默认） |
| `--trivial-merge` | | 执行传统三方浅合并检查，不写入树对象 | 关闭 |
| `--merge-base <TREE_ISH>` | | 显式指定 merge-base 树而非从提交历史计算共同祖先 | 无 |
| `--no-merge-base` | | 清除先前的 `--merge-base`，恢复从历史计算共同祖先 | 关闭 |
| `--messages` | | 在冲突文件列表之后附带信息/冲突说明文本 | 开启 |
| `--no-messages` | | 抑制信息与冲突说明文本输出 | 关闭 |
| `--name-only` | | 仅列出冲突文件路径，省略模式、对象 ID 与 stage 编号 | 关闭 |
| `--allow-unrelated-histories` | | 允许合并没有共同历史的两个分支 | 关闭 |
| `-z` | `-z` | 使用 NUL 字节分隔冲突路径与消息字段替代换行 | 关闭 |
| `--stdin` | | 从标准输入读取合并请求（`[<base> -- ]<branch1> <branch2>`），隐含 `-z` | 关闭 |
| `-q, --quiet` | `-q` | 抑制普通 clean/conflict 输出、不写入新对象，仅返回合并退出码 | 关闭 |
| `-X, --strategy-option <OPTION>` | `-X` | 向三方合并引擎传递策略选项（`ours`、`theirs`、`ignore-space-change`、`ignore-all-space`、`ignore-space-at-eol`、`ignore-cr-at-eol`、`renormalize`、`no-renormalize`） | 无 |
| `--no-strategy-option` | | 清除先前指定的 `-X` / `--strategy-option` 选项 | 关闭 |
| `--json` | `-J` | 向 stdout 输出结构化 JSON 信封（`pretty`、`compact`、`ndjson`） | 关闭 |
| `--machine` | | 严格机器模式 NDJSON 输出（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
# 不触碰索引或工作树，合并两个分支
libra merge-tree main feature

# 显式指定真实写树模式（默认）
libra merge-tree --write-tree main feature

# 冲突时在 tree OID 之后仅输出冲突文件名
libra merge-tree --name-only main feature

# 省略冲突说明文本
libra merge-tree --no-messages main side

# 指定显式基树 B 执行合并
libra merge-tree --merge-base=B t1 t2

# 内容冲突时优先保留 branch1 变更块
libra merge-tree -X ours main feature

# 从 stdin 批量执行合并（NUL 分隔输出）
printf 'main feature\n' | libra merge-tree --stdin

# 传统三方只读检查模式（不写树）
libra merge-tree --trivial-merge B t1 t2

# 输出结构化 JSON 结果
libra --json merge-tree main feature
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出统一信封：

```json
{
  "ok": true,
  "command": "merge-tree",
  "data": {
    "mode": "write-tree",
    "clean": true,
    "tree_oid": "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
  }
}
```

按运行模式与合并结果，`data` 还可能包含：
- `mode`：`"write-tree"`、`"write-tree-stdin"` 或 `"trivial-merge"`
- `clean`：布尔合并状态
- `tree_oid`：写出的顶层树对象 OID
- `conflicts`：开启 `--name-only` 时的冲突路径列表
- `stages`：冲突阶段条目列表 `{ mode, oid, stage, path }`
- `messages`：结构化冲突消息列表 `{ paths, conflict_type, message }`
- `batch`：`--stdin` 模式下每条请求的结果数组 `{ clean, tree_oid, stages, name_only_paths, messages }`

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| `--write-tree` 纯内存写树合并 | 支持（默认；非 quiet 模式持久化合并对象） | 支持（默认） | N/A |
| `--quiet` 零输出/零写入合并 | 支持；保留 clean/conflict 退出码 0/1 | 支持 | N/A |
| `--trivial-merge` 传统 3 参数模式 | 支持 | 支持 | N/A |
| `--merge-base`、`--no-messages`、`--name-only`、`--allow-unrelated-histories` | 支持 | 支持 | N/A |
| `-X` / `--strategy-option`（`ours`/`theirs`/空白/`[no-]renormalize`） | 支持 | 支持 | N/A |
| `-z` 与 `--stdin` 批处理协议 | 支持（16 MiB / 1,024 条记录 / 32 MiB `--json` 批结果上限） | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 无冲突合并完成（或 `--trivial-merge` / `--stdin` 完成） | — | `0` |
| 单次 `--write-tree` 存在未解决冲突 | — | `1` |
| 未传 `--allow-unrelated-histories` 的无共同历史分支、对象缺失/损坏或无效目标 | `LBR-REPO-003` / `LBR-REPO-002` / `LBR-CLI-003` | `128` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 互斥参数或无效 CLI 用法 | `LBR-CLI-002` | `129` |
