# `libra name-rev`

为给定修订查找可读的符号引用相对名称（对应 `git name-rev`）。

## 概要

```bash
libra name-rev [OPTIONS] <commit-ish>...
libra name-rev [OPTIONS] --all
libra name-rev [OPTIONS] --stdin
```

## 说明

`libra name-rev` 将传入的 commit-ish（或 `--all` 下的全部可达提交，或 `--stdin` 标准输入文本中的提交 OID）解析为最接近、最简洁的引用相对名称（例如 `main`、`tags/v1.0~2`、`remotes/origin/main^2`）。

- 按规范前缀优先级（`refs/tags/*`、`refs/heads/*`、其它 `refs/*` 如 `remotes/...`）与拓扑代价 BFS 评分（合并边权重 `65_535`）计算最优路径；即使历史提交存在非单调时间戳也不会因时间戳剪枝漏标（`TC-1038`）。
- 遵循 `core.commitGraph`（默认 `true`），通过 `O_NOFOLLOW` 有界读取（单图 `256 MiB`、链文件 `1 MiB`、最多 `255` 层）消费 Git `CGPH` v1 单文件与 split commit-graph 代际号（`TC-1039`；BLAKE3 仓库或启用 `refs/replace/*` 时自动回退常规遍历），并兼容 `core.abbrev` 与 `.libra/shallow`。
- 支持可重复的 `--refs=<PATTERN>` 与 `--exclude=<PATTERN>` wildmatch 过滤（每条上限 `4096` 字节；`--exclude` 优先于 `--refs`；`--no-refs` / `--no-exclude` 清除先前规则）。
- `--all`、`--stdin`（别名 `--annotate-stdin`）与位置参数 `[COMMIT_ISH]...` 三者互斥（冲突退出 `129`）；`--stdin` 总输入上限为 `16 MiB`。

相关命令：[`libra describe`](describe.md)、[`libra rev-parse`](rev-parse.md)、[`libra commit-graph`](commit-graph.md) 与 [`libra log`](log.md)。

## 选项

| 标志 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `[COMMIT_ISH]...` | | 要命名的 commit-ish 修订（分支、标签、`HEAD` 或对象 ID） | 无 |
| `--name-only` | | 仅输出基于引用的符号名，省略输入修订或对象 ID | 关闭 |
| `--no-name-only` | | 同时输出输入修订/对象 ID 与符号名 | 开启（默认） |
| `--tags` | | 仅使用标签（`refs/tags/*`）为提交命名 | 关闭 |
| `--no-tags` | | 使用全部候选引用而非仅限标签 | 开启（默认） |
| `--refs <PATTERN>` | | 仅使用匹配 `PATTERN` 的引用（可重复，逻辑或） | 无 |
| `--no-refs` | | 清除先前指定的 `--refs` 模式 | 关闭 |
| `--exclude <PATTERN>` | | 忽略匹配 `PATTERN` 的引用（可重复，优先于 `--refs`） | 无 |
| `--no-exclude` | | 清除先前指定的 `--exclude` 模式 | 关闭 |
| `--all` | | 列出从全部候选引用可达的所有提交 | 关闭 |
| `--no-all` | | 关闭 `--all` 模式（末次生效） | 关闭 |
| `--stdin` | | 对标准输入文本中出现的提交对象 ID 进行注解（别名：`--annotate-stdin`） | 关闭 |
| `--no-stdin` | | 关闭 `--stdin` / `--annotate-stdin` 模式（别名：`--no-annotate-stdin`） | 关闭 |
| `-q, --quiet` | `-q` | 抑制标准 stdout 输出，保留 stderr 上的警告与错误 | 关闭 |
| `--undefined` | | 提交无法命名时允许打印 `undefined` | 开启（默认） |
| `--no-undefined` | | 提交无法命名时失败报错（除非同时指定 `--always`） | 关闭 |
| `--always` | | 配合 `--no-undefined` 时在无法命名时回退输出唯一缩写提交 ID | 关闭 |
| `--no-always` | | 关闭 `--always` 缩写 OID 回退 | 开启（默认） |
| `--peel-tag` | | 命名时将附注标签剥离至指向提交（`^0`） | 开启（默认） |
| `--no-peel-tag` | | 为与 Git `--no-peel-tag` 对称而接受（末次生效） | 关闭 |
| `--json` | `-J` | 向 stdout 输出结构化 JSON 信封（`pretty`、`compact`、`ndjson`） | 关闭 |
| `--machine` | | 严格机器模式 NDJSON 输出（隐含 `--json=ndjson --no-pager --color=never --quiet`） | 关闭 |

## 示例

```bash
# 相对可用引用为 HEAD 命名
libra name-rev HEAD

# 仅使用标签引用为 HEAD~2 命名
libra name-rev --tags HEAD~2

# 只输出符号名称
libra name-rev --name-only main~1

# 仅考虑匹配模式且排除候选发布标签的引用
libra name-rev --refs='v1.*' --exclude='*rc*' HEAD

# 列出从候选引用可达的所有提交及其符号名
libra name-rev --all

# 对标准输入文本中的完整提交 OID 附加符号名注解
libra log --oneline --no-abbrev-commit | libra name-rev --stdin

# 无法命名且开启 --no-undefined 时回退到缩写 OID
libra name-rev --no-undefined --always HEAD

# 输出结构化 JSON 结果
libra --json name-rev HEAD main~1
```

## 结构化输出

启用 `--json` 或 `--machine` 时输出统一信封：

```json
{
  "ok": true,
  "command": "name-rev",
  "data": {
    "mode": "revs",
    "name_only": false,
    "tags_only": false,
    "entries": [
      {
        "input": "HEAD",
        "resolved_commit": "0123456789abcdef0123456789abcdef01234567",
        "name": "main",
        "display": "HEAD main"
      }
    ]
  }
}
```

- `mode` 取值为 `"revs"`、`"all"` 或 `"stdin"`。
- `--stdin` 模式下会在 `annotated_text` 返回带注解的完整文本（其余模式省略）。
- 无法解析时省略 `resolved_commit`。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 基于引用的相对符号命名（`<ref>~N^M`） | `libra name-rev` | `git name-rev` | N/A |
| `--name-only`、`--tags`、`--refs`、`--exclude`、`--no-*` 切换 | 支持 | 支持 | N/A |
| `--all` 与 `--stdin` / `--annotate-stdin` | 支持（stdin 上限 16 MiB） | 支持 | N/A |
| `--undefined` / `--no-undefined` / `--always` / `--peel-tag` | 支持 | 支持 | N/A |
| 非单调时间戳（`TC-1038`）与 `CGPH` v1 commit-graph（`TC-1039`） | 支持 | 支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 命名成功（或无参且未使用 `--all`/`--stdin`） | — | `0` |
| 不在 Libra 仓库中 | `LBR-REPO-001` | `128` |
| 开启 `--no-undefined` 且未开 `--always` 时存在无法命名的提交 | `LBR-CLI-002` | `128` |
| stdin 超出 16 MiB、对象库/commit-graph 不可读或 I/O 错误 | `LBR-IO-001` | `128` |
| 空仓库状态或对象/commit-graph 损坏 | `LBR-REPO-003` / `LBR-REPO-002` | `128` |
| `--all`/`--stdin`/位置参数互斥、模式超 4096 字节或无效/歧义目标引用 | `LBR-CLI-002` / `LBR-CLI-003` | `129` |
