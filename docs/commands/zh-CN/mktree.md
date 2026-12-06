# `libra mktree`

从标准输入读取 `ls-tree` 格式条目，构建一个或多个树对象并打印结果树对象 ID — [`ls-tree`](ls-tree.md) 的 plumbing 配对命令，对应 `git mktree`。

## 概要

```bash
libra mktree [-z] [--missing] [--batch]
```

## 说明

`libra mktree` 从标准输入读取 `ls-tree` 格式记录（`<mode> <type> <oid>\t<path>`，同时兼容 `ls-tree -l` 输出的 4 列带大小格式），按 Git 规范树排序（子树 `040000` 按带虚拟尾随 `/` 排序）构建树对象并写入仓库对象库，随后向 stdout 打印生成的树对象 ID。

- 支持模式 `040000`（`tree`）、`100644`（`blob`）、`100755`（`blob`）、`120000`（`blob`）和 `160000`（`commit`）。模式与类型不匹配、重复条目名或包含 `/`、`.`、`..`、空名、NUL 的多级路径均 fail-closed 退出 `128`。
- 遵循仓库当前对象哈希格式（SHA-1、SHA-256 或 BLAKE3）。空输入产出规范空树（SHA-1 下为 `4b825dc642cb6eb9a060e54bf8d69288fbee4904`）。
- 换行模式下解码 Git C 风格引号路径（`"..."`）；`-z` 模式下按 NUL 分隔且按字面路径解析。
- 写入前校验每个 `blob` 与 `tree` 引用对象存在于本地对象库且类型匹配（`160000` gitlink `commit` 例外）。传入 `--missing` 允许缺失引用对象，但错类型或损坏对象仍会 fail-closed 拒绝。
- 施加有界内存上限：单条记录 1 MiB、总输入 128 MiB、单树最多 500,000 个条目。

相关命令：[`libra ls-tree`](ls-tree.md)、[`libra write-tree`](write-tree.md) 与 [`libra read-tree`](read-tree.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `-z` | `-z` | 读取 NUL 终止的输入记录而非换行分隔行，路径按字面解析不进行 C 风格反引号解码 | 关闭 |
| `--missing` | | 允许树条目引用缺失对象而不报错（错类型或损坏对象仍 fail-closed） | 关闭 |
| `--batch` | | 在单次标准输入流中按空行（`-z` 下为空 NUL 记录）分隔并连续构建多个树对象 | 关闭 |
| `--json` | `-J` | 输出结构化 JSON 结果（`{ tree?, trees }`） | 关闭 |
| `--machine` | | 以单行紧凑 NDJSON 输出结果（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |
| `--quiet` | `-q` | 抑制 stdout 文本输出（仍写入树对象） | 关闭 |

## 示例

```bash
# 从 ls-tree 输出构建树对象
libra ls-tree HEAD | libra mktree

# 读取 NUL 终止的输入条目
libra ls-tree -z HEAD | libra mktree -z

# 允许条目引用缺失对象
libra mktree --missing < tree.txt

# 批量构建多个以空行分隔的树对象
libra mktree --batch < trees.txt

# 输出结构化 JSON 结果
libra ls-tree HEAD | libra --json mktree
```

## 结构化输出

指定 `--json` 或 `--machine` 时输出统一信封，包含已构建的树对象 ID：

```json
{
  "ok": true,
  "command": "mktree",
  "data": {
    "tree": "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "trees": [
      "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    ]
  }
}
```

在 `--batch` 模式下省略 `data.tree`，`data.trees` 按输入顺序返回全部已构建的树 OID。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 从 `ls-tree` stdin 构建树对象 | `libra mktree` | `git mktree` | N/A |
| NUL 分隔输入记录 | `-z` | `-z` | N/A |
| 允许缺失引用对象 | `--missing` | `--missing` | N/A |
| 多树批处理模式 | `--batch` | `--batch` | N/A |
| Git 规范树排序 | 支持 | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 树对象构建并存储成功 | — | `0` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 输入格式错误、非法模式/类型、重复条目名或嵌套路径 | `LBR-CLI-002` | `128` |
| 未使用 `--missing` 时引用对象不存在 | `LBR-CLI-003` | `128` |
| 引用对象类型不匹配或对象库损坏 | `LBR-REPO-002` | `128` |
| 标准输入读取失败或超出记录/总量/条目上限 | `LBR-IO-001` | `128` |
| 写入树对象失败 | `LBR-IO-002` | `128` |
