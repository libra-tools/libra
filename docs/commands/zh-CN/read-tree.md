# `libra read-tree`

把一个或多个 tree 对象读入 index —— [`write-tree`](write-tree.md) 的底层配套命令，支持单树读取、`--empty` 清空与 `-m` 两路/三路多树合并。

## 用法

```
libra read-tree [--index-file <PATH>] [-n | --dry-run] [--empty]
libra read-tree [--index-file <PATH>] [-n | --dry-run] [-u] [-m | --reset | --prefix=<PREFIX>] <tree-ish>...
```

## 说明

`read-tree` 把 `<tree-ish>` 解析为一个 tree，展平成 stage-0 的 index 条目，并写入 `.libra/index`（或 `--index-file` 指定的索引文件）。`<tree-ish>` 可以是：

- 一个 tree 对象 id，
- 一个 commit 对象 id（剥离到其 tree），
- 一个 ref、tag、分支名或 `HEAD`（剥离到其 tree）。

模式说明（`-m`、`--reset` 与 `--prefix` 两两互斥，同给返回退出码 `128`）：

- **默认（不带模式标志）：** 仅重建索引，替换全部条目并清除索引 v3 扩展位，不触碰工作树（单独传 `-u` 以退出码 `128` 拒绝）。
- **`--reset`：** 将索引重置为 `<tree-ish>`——清除未合并 stage（1–3）、移除目标 tree 中不存在的条目、清除 `intent-to-add` 标志，并在目标 tree 仍包含的 stage-0 条目上保留 `skip-worktree` 位。不带 `-u` 时不触碰工作树。
- **`--empty`：** 不读取任何 `<tree-ish>` 直接清空索引（与 tree 参数、`--reset`、`-m`、`--prefix`、`-u` 互斥；`PLM-07`）。
- **`-m` / `--merge`：** 单树、两路（`-m [-u] <tree1> <tree2>`）或三路（`-m [-u] <base> <head> <remote>`）合并进索引（`PLM-07`）。单树 `-m` 不带 `-u` 时将 `<tree-ish>` 合并进当前索引，保留未提及条目并在被替换条目上保留 v3 扩展位（`skip-worktree` / `intent-to-add`）；带 `-u` 时按 Git 保护规则更新工作树，写入前拒绝未合并索引、已脏跟踪文件及未跟踪目标碰撞。两路 `-m <tree1> <tree2>` 执行 Git 快进索引合并并在安全时保留本地索引改动；三路 `-m <base> <head> <remote>` 对干净解决路径写入 stage 0、对冲突路径写入 stage 1–3（带 `-u` 时物化干净路径并保留冲突路径供后续合并解决）。
- **`--prefix=<PREFIX>`：** 把 `<tree-ish>` 读入 `<PREFIX>` 前缀下（`sub/` 与 `sub` 均规范化为 `sub/`；空 `--prefix=` 在无重叠时插入根目录），完整保留前缀外既有索引条目。拒绝前导 `/`、`..` 逃逸、未合并索引以及与既有索引条目的精确或文件/目录重叠（退出码 `128`，原索引不变）。不带 `-u` 时不触碰工作树；带 `-u` 时先校验无未跟踪碰撞，再仅物化新增前缀条目。

### 工作树更新（`-u`）与安全边界

> **警示：** `libra read-tree -u --reset <tree-ish>` 对目标路径具有破坏性（与 Git 一致）：会覆盖目标路径上的已跟踪本地修改、同名未跟踪文件与冲突目录（含 `file ↔ directory` 与 `symlink ↔ directory` 替换），并删除目标 tree 中移除的已跟踪路径（空父目录会被清理，非空父目录与无关路径保持不变）。

`-u` 执行以下守卫：

- **作用域隔离：** 所有工作树读写均经 `beneath` 无跟随句柄限定在当前工作树根内，不影响其他 linked worktree 及其索引。
- **Gitlink（`160000`）：** 未变更的 `160000` 条目在工作树为 no-op；在 `-u` 下新增、移除或替换 `160000` gitlink 会在首写前原子拒绝（退出码 `128`，索引与工作树均不变）。
- **`--index-file` 安全契约：** 首写工作树前校验目标索引路径与父目录可写性。若 `--index-file` 为符号链接，Libra 保持符号链接本身不变，按 preserve-target 原子更新其解析目标并保留原目标文件权限；悬空符号链接、目录或只读目标在首写前 fail-closed。
- **失败回滚：** 修改工作树前先对受影响路径（含实际磁盘字节、对象类型、符号链接目标与权限）、被替换的整个非空目录子树以及原索引字节与权限做快照。工作树写入或索引保存失败时尽力回滚工作树与索引并返回非零，绝不输出成功 JSON（不承诺断电/强杀绝对原子）；若回滚本身失败，错误会明确报告未恢复路径、残留状态与手工恢复指引。

### Dry-run（`-n` / `--dry-run`）

`-n` / `--dry-run` 在只读、关闭 schema 自动升级的 preflight 下执行完整校验与更新计划计算：

- **零写入：** 不修改索引、工作树、对象库、refs、SQLite/Redb 数据库（跳过 SQLite 自动迁移与待修复 durable object-index 队列）、锁文件或操作日志。
- 与真实命令的成功/拒绝判定保持一致（如 `--reset -u` 允许覆盖的未跟踪碰撞在 `-n` 下返回 `0` 且不改写文件；`-m -u` 或 `--prefix -u` 拒绝的碰撞返回 `128`）。
- 默认文本与纯 `--quiet` 成功路径 stdout/stderr 均为空；`--json` 与 `--machine`（即使隐含 `quiet`）输出标准信封，其中 `data` 为 `{ "tree": "<oid>", "entries": <n>, "dry_run": true }`。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `--index-file <PATH>` | 读写指定索引文件而非 `.libra/index`（相对路径以 CWD 为基准；有效符号链接保持链接本身不变并原地原子更新其解析目标且保留原权限；缺失父目录、目录、只读目标或悬空符号链接在首写前 fail-closed）。 | `libra read-tree --index-file scratch.idx -u --reset HEAD` |
| `--empty` | 清空索引且不读取任何 tree（不可与 `<tree-ish>` 同时传入）。 | `libra read-tree --empty` |
| `-m`, `--merge` | 单树、两路（`<tree1> <tree2>`）或三路（`<base> <head> <remote>`）合并进索引（带 `-u` 执行保护性工作树更新）；与 `--reset`、`--prefix` 互斥。 | `libra read-tree -m -u <base> <head> <remote>` |
| `--reset` | 重置索引为 `<tree-ish>`（清除未合并 stage 与 `intent-to-add`，保留仍在 `<tree-ish>` 中的 `skip-worktree` 位）；与 `-m`、`--prefix` 互斥。 | `libra read-tree -u --reset HEAD` |
| `-u` | 配合 `--reset`、`-m` 或 `--prefix` 物化工作树变更（无模式标志时拒绝）。 | `libra read-tree -u --reset HEAD` |
| `-n`, `--dry-run` | 零写入干跑校验（不修改索引、工作树、数据库迁移、修复队列、锁或操作日志）。 | `libra read-tree -n --reset -u HEAD` |
| `--prefix=<PREFIX>` | 将 `<tree-ish>` 读入指定索引前缀下并保留前缀外既有条目；与 `-m`、`--reset` 互斥。 | `libra read-tree --prefix=sub/ HEAD` |
| `<tree-ish>` | 要读取的 tree（tree id、commit、ref、tag 或 `HEAD`）。 | `libra read-tree HEAD` |
| `--json` / `--machine` | 结构化输出：`{ tree: "<id>", entries: <n> }`（`-n` 时附加 `dry_run: true`）。 | `libra --json read-tree -n --reset -u HEAD` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | tree 已读入（或 `-n` 校验通过）。 |
| `128` | 不在仓库内、互斥或非法选项（`-m`/`--reset`/`--prefix` 或无模式 `-u`）、非法 `--prefix` 或前缀重叠、未合并索引、`-m -u`/`--prefix -u` 下的脏文件或未跟踪碰撞、`-u` 下新增/移除/替换 `160000` gitlink、无效或不可写 `--index-file`、无效 `<tree-ish>`，或写入/保存失败。 |

## 示例

```bash
# 用 HEAD 的 tree 替换 index（工作树不变）
libra read-tree HEAD

# 将 index 与工作树一并重置为 HEAD（覆盖本地修改与目标同名未跟踪文件）
libra read-tree -u --reset HEAD

# 干跑校验 reset+update，不写入索引、工作树或数据库
libra read-tree -n --reset -u HEAD

# 将 tree 读入索引前缀（不触碰工作树）
libra read-tree --prefix=vendor/sub/ HEAD

# 读取由 write-tree 捕获的具体 tree id
TREE=$(libra write-tree)
libra read-tree "$TREE"

# 面向 agent 的结构化输出
libra --json read-tree HEAD
libra --json read-tree -n --reset -u HEAD
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 把 tree 读入 index | `libra read-tree <tree>` | `git read-tree <tree>` |
| 重置 index 与工作树为 tree | `libra read-tree -u --reset <tree>` | `git read-tree -u --reset <tree>` |
| 干跑校验 reset + 工作树更新 | `libra read-tree -n --reset -u <tree>` | `git read-tree -n --reset -u <tree>` |
| 多树合并（`-m` / `-m -u`） | `libra read-tree -m [-u] <t1> [<t2> [<t3>]]` | `git read-tree -m [-u] <t1> [<t2> [<t3>]]` |
| 清空索引 | `libra read-tree --empty` | `git read-tree --empty` |
| 单树前缀读取 | `libra read-tree --prefix=sub/ <tree>` | `git read-tree --prefix=sub/ <tree>` |
| 把 index 写成 tree | `libra write-tree` | `git write-tree` |

延后：`160000` gitlink/submodule 工作树内容物化。
