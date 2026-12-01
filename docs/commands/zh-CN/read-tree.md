# `libra read-tree`

把一个 tree 对象读入 index —— [`write-tree`](write-tree.md) 的底层配套命令，是 `git read-tree` 的一个聚焦子集。

## 用法

```
libra read-tree [--index-file <PATH>] [-m | --reset] <tree-ish>
```

## 说明

`read-tree` 把 `<tree-ish>` 解析为一个 tree，展平成 stage-0 的 index 条目，并写入 `.libra/index`（或 `--index-file` 指定的索引文件）。`<tree-ish>` 可以是：

- 一个 tree 对象 id，
- 一个 commit 对象 id（剥离到其 tree），
- 一个 ref、tag、分支名或 `HEAD`（剥离到其 tree）。

当前实现**仅操作 index**：它从不触碰工作树，因此不会静默覆盖工作树文件。会修改工作树的 `-u`、`-n`、`--prefix` 以及多 tree 合并延后未公开 —— 请用 `libra restore` / `libra checkout` 更新工作树。

- 默认（不带 `-m` 或 `--reset`）：按 `<tree-ish>` 重建索引，替换全部条目并清除索引 v3 扩展位。
- `--reset`：仅重置索引到 `<tree-ish>`（不修改工作树）——清除未合并 stage（1–3）、移除目标 tree 中不存在的条目、清除 `intent-to-add` 标志，并在目标 tree 仍包含的 stage-0 条目上保留 `skip-worktree` 位。与 `-m`/`--merge` 互斥（同给返回退出码 `128`）。
- `-m`/`--merge`：将单棵 `<tree-ish>` 合并进当前索引——新增或更新 tree 中条目，保留 tree 未提及的索引条目，并在被替换条目上保留索引 v3 扩展位（`skip-worktree` / `intent-to-add`）。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `--index-file <PATH>` | 读写指定索引文件而非 `.libra/index`（相对路径以当前工作目录为基准；有效符号链接目标原地更新，缺失父目录、目录路径或悬空符号链接会在触碰 `.libra/index` 前 fail-closed）。 | `libra read-tree --index-file scratch.idx --reset HEAD` |
| `-m`, `--merge` | 将单棵 `<tree-ish>` 合并进当前索引，保留未提及条目及被替换条目的扩展位；与 `--reset` 互斥。 | `libra read-tree -m HEAD` |
| `--reset` | 仅重置索引为 `<tree-ish>`（不写工作树）：清除未合并 stage 与 `intent-to-add`，保留仍在 `<tree-ish>` 中的 `skip-worktree` 位；与 `-m`/`--merge` 互斥。 | `libra read-tree --reset HEAD` |
| `<tree-ish>` | 要读取的 tree（tree id、commit、ref、tag 或 `HEAD`）。 | `libra read-tree HEAD` |
| `--json` / `--machine` | 结构化输出：`{ tree: "<id>", entries: <n> }`。 | `libra --json read-tree HEAD` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | tree 已读入 index。 |
| `128` | 不在仓库内、互斥选项（`--reset -m`）、无效 `--index-file` 目标，或 `<tree-ish>` 不是有效的 tree-ish。 |

## 示例

```bash
# 用 HEAD 的 tree 替换 index（工作树不变）
libra read-tree HEAD

# 将 index 重置为 HEAD 的 tree（清除未合并 stage 并保留 skip-worktree，工作树不变）
libra read-tree --reset HEAD

# 读取由 write-tree 捕获的具体 tree id
TREE=$(libra write-tree)
libra read-tree "$TREE"

# 面向 agent 的结构化输出
libra --json read-tree HEAD
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 把 tree 读入 index | `libra read-tree <tree>` | `git read-tree <tree>` |
| 重置 index 为 tree（仅 index） | `libra read-tree --reset <tree>` | `git read-tree --reset <tree>` |
| 单 tree 合并进 index | `libra read-tree -m <tree>` | `git read-tree -m <tree>` |
| 把 index 写成 tree | `libra write-tree` | `git write-tree` |

延后（未公开）：`-u`（更新工作树）、`-n`（dry-run）、`--prefix`、多 tree 合并。
