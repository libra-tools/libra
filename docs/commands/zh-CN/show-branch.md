# `libra show-branch`

展示多个分支与提交的祖先可达关系矩阵（对应 `git show-branch`）。

## 概要

```bash
libra show-branch [OPTIONS] [REV]...
```

## 说明

`libra show-branch` 对比最多 `29` 个分支/修订头（`MAX_SHOW_BRANCH_REVS = 29`）、最多遍历 `50,000` 个提交（`MAX_EXPLORED_COMMITS = 50_000`），在 `---` 上方输出分支图例，在下方用 `!`、`*`、`+`、`-` 列标记每个提交的可达分支归属。

- 未传 `[REV]...`（且未给 `-a`/`-r`/`--reflog`）时，默认展示 `refs/heads/*` 本地分支（若配置了 `showbranch.default` 则遵循其列表）；`-a`/`--all` 同时展示本地与远端跟踪分支，`-r`/`--remotes` 仅展示远端跟踪分支。
- 支持 `--topo-order`、`--date-order`、`--sparse`、`--more[=<N>]` / `--no-more`（裸 `--more` 等价在共同祖先之后多显示 `1` 个提交）、`--list`（仅打印图例，等价 `--more=-1`）、`--topics`、`--no-name` / `--name`、`--sha1-name` 与 `--current`。
- `--merge-base` 输出给定修订的共同 merge-base 提交 ID（找到退出 `0`，无共同祖先退出 `1`）；`--independent` 输出不被其它给定修订可达的独立分支 tip。
- `-g`/`--reflog [<N[,BASE]>]` 从 SQLite 或 Redb reflog 中展示单个引用的最近 reflog 记录（与 `-a`/`-r`/`--merge-base`/`--independent`/`--topics` 互斥）。
- 遵循 `.libra/shallow` 浅边界及 `color.showbranch` / `color.ui` 配置。
- 人读 `--list` 输出对当前分支使用 `* [branch] subject`，其它分支使用两个前导空格；即使指定 `--color=always` 也不使用矩阵缩进或 ANSI 颜色。`--no-name` 不会删除 list 头中的分支名。
- 若人读输出选中的修订集合为空（例如没有远端跟踪分支时使用 `--remotes`），命令退出 `0`，stdout 为空；非 quiet 模式下 stderr 输出 `No revs to be shown.` 及一个换行。空 JSON 结果仍使用结构化信封，不混入该人读诊断。

相关命令：[`libra branch`](branch.md)、[`libra log`](log.md)、[`libra merge-base`](merge-base.md) 与 [`libra rev-list`](rev-list.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `[REV]...` | | 要展示的分支名、修订或通配模式 | 本地分支 / `showbranch.default` |
| `-a, --all` | `-a` | 同时显示远端跟踪分支与本地分支 | 关闭 |
| `-r, --remotes` | `-r` | 仅显示远端跟踪分支 | 关闭 |
| `--list` | | 仅显示分支图例摘要而不列出提交（等价 `--more=-1`） | 关闭 |
| `--topo-order` | | 按拓扑顺序显示提交（父提交不早于子提交显示） | 开启（默认） |
| `--date-order` | | 在满足拓扑约束的前提下按提交者时间戳排序 | 关闭 |
| `--sparse` | | 即使仅从单一分支可达也显示合并提交 | 关闭 |
| `--more[=<N>]` | | 在共同祖先之后再额外显示 `N` 个提交（传值须用 `=`；裸 `--more` 表示 `1`） | `0` |
| `--no-more` | | 将 `--more` 重置回 `0` | 关闭 |
| `--no-name` | | 省略提交行上的命名后缀（如 `[main^]`） | 关闭 |
| `--name` | | 在提交行上显示相对引用命名 | 开启（默认） |
| `--sha1-name` | | 使用缩写对象 ID 替代相对引用语法命名提交 | 关闭 |
| `--current` | | 若当前分支或游离 `HEAD` 尚未列入则将其纳入展示 | 关闭 |
| `-q, --quiet` | `-q` | 抑制标准 stdout 输出，保留 stderr 上的警告与错误 | 关闭 |
| `--merge-base` | | 打印指定修订的共同 merge-base 提交 ID 并退出 | 关闭 |
| `--independent` | | 打印不被任何其它给定修订可达的 tip 并退出 | 关闭 |
| `-g, --reflog [<N[,BASE]>]` | `-g` | 显示引用最近的 `N` 条 reflog 记录（可选从 `BASE` 起算） | 关闭 |
| `--topics` | | 仅显示非首个分支独占的提交 | 关闭 |
| `--json` | `-J` | 向 stdout 输出结构化 JSON 信封（`pretty`、`compact`、`ndjson`） | 关闭 |
| `--machine` | | 严格机器模式 NDJSON 输出（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
# 显示所有本地分支及其提交矩阵
libra show-branch

# 同时包含本地与远端跟踪分支
libra show-branch -a

# 仅显示分支图例摘要，不显示提交行
libra show-branch --list

# 在共同祖先之后额外多显示 3 个提交
libra show-branch --more=3 main topic

# 隐藏仅从 main 可达的提交
libra show-branch --topics main t1 t2

# 打印共同 merge-base 提交 ID
libra show-branch --merge-base main topic

# 显示 main 最近 5 条 reflog 记录
libra show-branch -g5 main

# 输出结构化 JSON 矩阵
libra --json show-branch main topic
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出统一信封：

```json
{
  "ok": true,
  "command": "show-branch",
  "data": {
    "branches": [
      {
        "name": "main",
        "commit": "1111111111111111111111111111111111111111",
        "current": true,
        "legend": "* [main] init"
      }
    ],
    "commits": [
      {
        "commit": "1111111111111111111111111111111111111111",
        "name": "main",
        "subject": "init",
        "columns": "*"
      }
    ]
  }
}
```

- `oids`：在 `--merge-base` 与 `--independent` 模式下返回 OID 数组（其余模式省略）。
- `branches` 与 `commits` 为空时省略（`--list` 省略 `commits`；`--merge-base`/`--independent` 省略 `branches` 与 `commits`）；启用 `--no-name` 时省略 `commits[].name`。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 分支祖先矩阵（`!` / `*` / `+` / `-`） | `libra show-branch`（≤29 个修订） | `git show-branch` | N/A |
| `-a`/`--all`、`-r`/`--remotes`、`--list`、`--current`、`--topics`、`--sparse` | 支持 | 支持 | N/A |
| `--more[=<N>]`、`--no-more`、`--topo-order`、`--date-order` | 支持 | 支持 | N/A |
| `--[no-]name`、`--sha1-name`、`--merge-base`、`--independent` | 支持 | 支持 | N/A |
| `-g`/`--reflog [<N[,BASE]>]` | 支持（SQLite 与 Redb reflog） | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 矩阵/独立 tip 输出成功，或 `--merge-base` 找到共同祖先 | — | `0` |
| 人读修订集合为空（包括空 `--remotes`） | — | `0`（stdout 为空；非 quiet 模式的 stderr 输出 `No revs to be shown.`） |
| `--merge-base` 未找到共同祖先 | — | `1` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 无效/缺失修订、超过 29 个修订、遍历超过 50,000 提交或对象损坏 | `LBR-CLI-003` / `LBR-CLI-002` / `LBR-REPO-002` | `128` |
| reflog 或仓库读取失败 | `LBR-IO-001` | `128` |
| 非法 `--more` / `--reflog` 参数或 `-g` 与 `-a`/`-r` 冲突 | `LBR-CLI-002` | `129` |
