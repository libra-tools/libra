# `libra diff-pairs`

从标准输入读取预先计算的 NUL 分隔原始 diff 文件对并生成 diff 输出 — [`diff-tree`](diff-tree.md) `--raw -z` 的 plumbing 配对命令，对应 `git diff-pairs`。

## 概要

```bash
libra diff-pairs -z [--raw] [-p | --patch | -s | --no-patch] [--stat] [--numstat]
                 [--shortstat] [--summary] [--name-only] [--name-status]
                 [--full-index] [--binary] [-U <N> | --unified=<N>]
                 [--exit-code] [--quiet] [--output=<FILENAME>]
```

## 说明

`libra diff-pairs` 是一个只读 diff plumbing 命令，从标准输入读取 NUL 终止的原始 diff 记录（通常由 `libra diff-tree -r -z` 配合可选的 `-M` / `-C` 生成），无需重新遍历树即可直接渲染补丁、统计摘要或机器可读列表。

- **必须提供 `-z` / `--null`**，与 Git 对齐（未提供时以 `working without -z is not supported` 退出 `129`）。
- 输入记录遵循 Git NUL 终止原始 diff 语法：`:<old-mode> <new-mode> <old-oid> <new-oid> <status>\0<path>[\0<dest-path>]\0`。状态字母 `A`/`D`/`T`/`U` 不带分值；`M` 可选带重写不相似度分值；`R`/`C` 可选带相似度分值并跟两个路径（源路径与目标路径）。
- 空 NUL 记录（`\0`）在单次输入流中分隔多个批次；`diff-pairs` 逐批输出并在批次间向 stdout 回显 `\0` 分隔符。
- 未指定其它格式标志时默认输出统一补丁（`-p`）。仅在需要内容格式化（`-p`、`--stat`、`--numstat`、`--shortstat`、`--binary` 或 `--json`）时从仓库对象库加载被引用的 blob。
- 施加有界内存上限：标准输入 64 MiB、最多 500,000 条记录、单个 blob 64 MiB、总 blob 读取 256 MiB。

相关命令：[`libra diff-tree`](diff-tree.md)、[`libra diff`](diff.md)、[`libra diff-index`](diff-index.md) 与 [`libra diff-files`](diff-files.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `--null` | `-z` | 从 stdin 读取 NUL 终止的原始 diff 对（必需），并对机器可读输出格式（`--raw`、`--numstat`、`--name-only`、`--name-status`）使用 NUL 终止符 | 必需 |
| `--raw` | | 以原始格式输出 diff | 关闭 |
| `--patch` | `-p` | 生成统一补丁输出（未指定其它格式标志时默认启用） | 开启（隐式） |
| `--no-patch` | `-s` | 完全抑制 diff 输出（覆盖先前格式标志） | 关闭 |
| `--stat` | | 生成 diffstat 统计摘要 | 关闭 |
| `--numstat` | | 生成机器可读的每文件增删行数统计 | 关闭 |
| `--shortstat` | | 仅输出 `--stat` 的最后一行汇总 | 关闭 |
| `--summary` | | 输出扩展头信息精简摘要（新建/删除/模式/重命名/拷贝/重写） | 关闭 |
| `--name-only` | | 仅显示变更文件名 | 关闭 |
| `--name-status` | | 仅显示变更文件名及状态字母（`R`/`C` 含相似度分值） | 关闭 |
| `--full-index` | | 在补丁 `index` 行显示完整的前后对象 ID | 关闭 |
| `--binary` | | 为二进制文件输出 `GIT binary patch` 字面块而非差异提示（隐含 `--full-index`） | 关闭 |
| `--unified <N>` | `-U <N>` | 生成含 `<N>` 行上下文的统一补丁 hunk | `3` |
| `--exit-code` | | 存在差异时退出 `1`，否则退出 `0` | 关闭 |
| `--quiet` | | 抑制全部 diff 输出，存在差异时退出 `1` | 关闭 |
| `--output <FILENAME>` | | 将 diff 输出写入指定文件而非 stdout | 关闭 |
| `--json` | `-J` | 输出结构化 JSON 信封（`{ batches: [...] }`） | 关闭 |
| `--machine` | | 以单行紧凑 NDJSON 输出结果（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
# 重新输出 diff-tree 生成的原始 diff 对
libra diff-tree -r -M -C -C -z HEAD~1 HEAD | libra diff-pairs --raw -z

# 从预先计算的原始 diff 对渲染统一补丁
libra diff-tree -r -M -z HEAD~1 HEAD | libra diff-pairs -z -p

# 渲染 diffstat 统计摘要
libra diff-tree -r -z HEAD~1 HEAD | libra diff-pairs -z --stat

# 渲染变更文件名与状态字母
libra diff-tree -r -z HEAD~1 HEAD | libra diff-pairs -z --name-status

# 输出结构化 JSON 批次
libra diff-tree -r -z HEAD~1 HEAD | libra --json diff-pairs -z
```

## 结构化输出

指定 `--json` 或 `--machine` 时输出统一信封，按批次返回 `DiffOutput` 数组：

```json
{
  "ok": true,
  "command": "diff-pairs",
  "data": {
    "batches": [
      {
        "old_ref": "",
        "new_ref": "",
        "files": [
          {
            "path": "a.txt",
            "status": "modified",
            "insertions": 1,
            "deletions": 1
          }
        ],
        "total_insertions": 1,
        "total_deletions": 1,
        "files_changed": 1
      }
    ]
  }
}
```

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 强制 `-z` NUL 分隔原始输入 | `libra diff-pairs -z` | `git diff-pairs -z` | N/A |
| 空 `\0` 记录批次刷新与分隔 | 支持 | 支持 | N/A |
| 输出格式（`--raw`、`-p`、`-s`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--name-only`、`--name-status`） | 支持 | 支持 | N/A |
| 补丁控制（`-U`、`--full-index`、`--binary`、`--output`） | 支持 | 支持 | N/A |
| 退出状态（`--exit-code`、`--quiet`） | 支持 | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 渲染成功（或启用 `--exit-code`/`--quiet` 时无差异） | — | `0` |
| 启用 `--exit-code` 或 `--quiet` 且存在差异 | —（静默退出） | `1` |
| 未提供 `-z` / `--null` | `LBR-CLI-002` | `129` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 标准输入原始记录格式非法、截断或含非 UTF-8 路径 | `LBR-CLI-002` | `128` |
| 引用的 blob 对象缺失或损坏 | `LBR-REPO-002` | `128` |
| 超出输入/blob 上限或 I/O 读写失败 | `LBR-IO-001` / `LBR-IO-002` | `128` |
