# `libra diff-files`

显示 index 与工作树之间的差异 —— 复用唯一 `diff` 引擎的底层入口（见 [`diff`](diff.md)）。

## 用法

```
libra diff-files [-p] [-s] [--raw] [--patch-with-raw] [--patch-with-stat] [--stat] [--numstat] [--shortstat] [--summary] [--compact-summary] [-X|--dirstat[=<param>,...]] [--cumulative] [--dirstat-by-file[=<param>,...]] [--name-only] [--name-status] [--exit-code] [--quiet] [[--] <path>...]
```

## 说明

`diff-files` 通过共享 diff 引擎比较 index 与工作树，保留 Git plumbing 基于 stat 选择候选条目的语义。路径限定既可直接作为裸位置参数传入（`libra diff-files -p <path>...`），也可写在 `--` 之后（`libra diff-files -p -- <path>...`）。作为 Git plumbing，它忽略 porcelain `diff.renames`；`libra --json diff-files` 等全局输出标志仍可用。

`--name-status` 打印 Git 的 `A`/`M`/`D`/`R` 状态字母（例如 intent-to-add 条目为
`A\tnew.txt`）。工作树一侧是**基于 stat 的**：仅 stat 漂移而内容未变的条目按 `M` 报告、工作树 sha 全零且不哈希——与 `git diff-files` 及 `t3700-add.sh#24` 背后的契约一致。状态字母按**条目是否存在**判定，不按内容是否为空：`read-tree` 使 stat 失效的空 blob 是 `M` 而不是 `A`，工作树被截断为 0 字节是 `M` 而不是 `D`。其余 porcelain 标志面仍有意保持精简；完整补丁与状态选项请使用共享的 `libra diff`。

显式 `text`、`eol=lf`、`eol=crlf` 属性使 `-p` 按 clean 工作区内容比较（CRLF 对转换为 LF）。因此补丁可以为空，而基于 stat 的 raw/名称输出仍报告 `M` 和全零工作区 OID；`--quiet`、`--exit-code` 仍按该 stat 差异返回 1，包括补丁为空的情况。按内容判断干净状态请用 [`diff`](diff.md)。`-text` 保留字节，`text=auto` 同时支持文本转换、二进制探测和历史 CRLF 索引保护，限制见 [add](add.md)。存储对象不转换，命令不刷新索引或改写工作区文件。生成补丁时读取内容或属性失败会返回错误，不得以空补丁成功退出。

旧版符号链接工作树的内容比较从已解析的元数据目录读取 `info/attributes`。属性文件必须是可读的普通文件；属性文件自身的符号链接会被拒绝。 raw 输出和差异退出码仍保持上述基于 stat 的规则。


plumbing raw 记录使用完整对象 id（SHA-1 40 位 / SHA-256 64 位），缺失侧（如 `diff-index`/`diff-files` 的工作树侧）为完整全零 id。`-p --raw` 先输出 raw 记录、空行，再输出补丁，与 Git 一致。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `-p`, `--patch` | 输出补丁而非 raw 记录。与 `-s`/`--no-patch` 遵循命令行后出现优先语义（`--no-patch --patch` 与 `-s -p` 输出补丁，`--patch --no-patch` 抑制输出）；与 `--raw` 组合（`-p --raw`、`--raw -p`、`-s -p --raw`）输出 raw 记录、空行与补丁。 | `libra diff-files -p` |
| `--raw` | 强制 raw 记录（默认，可重复）。与 `-s`/`--no-patch` 遵循命令行后出现优先语义（`--no-patch --raw` 与 `--raw --no-patch --raw` 输出 raw，`--raw --no-patch` 与 `--raw --raw --no-patch` 抑制输出）。 | `libra diff-files --raw` |
| `--patch-with-raw` | 同时输出 raw 记录、空行与 unified 补丁（等价于 `-p --raw`），经共享 diff 渲染器执行并显式注入 `--no-ext-diff`，默认不调用已配置的 `diff.external` 外部驱动。与 `-s`/`--no-patch` 遵循命令行后出现优先语义（`--patch-with-raw --no-patch` 抑制输出，`--no-patch --patch-with-raw` 输出 raw + 补丁）。干净工作树或路径过滤后无差异时输出为空且退出 `0`；stat-dirty 导致 raw 非空而补丁为空时保留尾随空行（末尾两个 LF），与 Git 一致。 | `libra diff-files --patch-with-raw` |
| `--patch-with-stat` | 在单次 diff 中同时输出 diffstat 汇总、空行与 unified 补丁。与 `-s`/`--no-patch` 遵循命令行后出现优先语义（`--patch-with-stat --no-patch` 抑制输出，`--no-patch --patch-with-stat` 输出 stat + 补丁）。 | `libra diff-files --patch-with-stat` |
| `--stat` | 生成 diffstat 统计摘要；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序（`--no-patch --stat` 输出 diffstat，`--stat -s` 抑制输出，`--stat -s -p` 仅输出补丁）。 | `libra diff-files --stat` |
| `--numstat` | 输出机器可读的每文件增删行数统计；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --numstat` |
| `--shortstat` | 仅输出 `--stat` 的末行单行汇总；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --shortstat` |
| `--summary` | 输出创建/删除/模式变更的扩展头摘要；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --summary` |
| `--compact-summary` | 在 diffstat 中输出紧凑的扩展头摘要；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --compact-summary` |
| `-X`, `--dirstat[=<param>,...]` | 输出按目录分布的变更比例统计；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --dirstat` |
| `--cumulative` | `--dirstat=cumulative` 的同义词；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --cumulative` |
| `--dirstat-by-file[=<param>,...]` | `--dirstat=files[,<param>,...]` 的同义词，按文件数而非变更行数统计目录分布；与 `-s`/`--no-patch` 遵循从左到右清除/覆盖顺序。 | `libra diff-files --dirstat-by-file` |
| `--name-only` | 只打印变更路径名。 | `libra diff-files --name-only` |
| `--name-status` | 为每个变更路径打印状态字母。 | `libra diff-files --name-status` |
| `-s`, `--no-patch` | 抑制差异输出，并按命令行从左到右顺序清除之前所有 11 项格式标志（`--raw`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--compact-summary`、`--dirstat`、`--cumulative`、`--dirstat-by-file`、`--patch-with-raw`、`--patch-with-stat` 以及 `-p`/`--patch`）：`--<format> -s` 抑制输出，`--no-patch --<format>` 保留后置格式，`--<format> -s -p` 仅输出补丁（与 `diff-files -p` 一致）。 | `libra diff-files -s` |
| `--exit-code` | 有差异时退出 1（默认 0）。 | `libra diff-files --exit-code` |
| `--quiet` | 不打印任何输出，有差异时退出 1。 | `libra diff-files --quiet` |
| `-z`, `--null` | 不对路径加引号并以 NUL 字节终止记录/字段（`DFP-02`）。 | `libra diff-files -z` |
| `-U<n>`, `--unified=<n>` | 生成带 `<n>` 行上下文的补丁（`DFP-02`）。 | `libra diff-files -p -U5` |
| `--check` | 检查空白错误并在发现问题时非零退出（`DFP-02`）。 | `libra diff-files --check` |
| `-b`/`--ignore-space-change`、`-w`/`--ignore-all-space`、`--ignore-space-at-eol`、`--ignore-cr-at-eol`、`--ignore-blank-lines` | 空白忽略差异控制项（`DFP-02`）。 | `libra diff-files -p -w` |
| `--no-ext-diff`、`--full-index`、`--binary`、`-R`/`--reverse`、`--diff-filter=<spec>`、`--output=<file>`、`--ws-error-highlight=<kind>` | 共享 diff 格式化、过滤、禁用外部驱动与文件输出控制（`DFP-02`）。 | `libra diff-files -p --diff-filter=M --output out.diff` |
| `--indent-heuristic`, `--no-indent-heuristic` | 启用或关闭 diff hunk 缩进启发式（后出现优先，覆写 `diff.indentHeuristic`；`DFP-21`）。 | `libra diff-files -p --no-indent-heuristic` |
| `[--] <path>...` | 将 diff 限定到路径（支持裸位置参数或 `--` 之后）。 | `libra diff-files -p src/` |
| `--json` / `--machine` | 结构化 diff 输出。 | `libra --json diff-files` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 无差异；或有差异但未给 `--exit-code`/`--quiet`（Git 底层约定）。 |
| `1` | 有差异且给了 `--exit-code`/`--quiet`。 |
| `128` | 不在仓库内，或内容/属性读取失败。 |
| `129` | 参数无效（`LBR-CLI-002`）。 |

## 示例

```bash
# 显示未暂存改动
libra diff-files

# 限定到目录
libra diff-files -- src/

# 机器可读的状态字母
libra diff-files --name-status
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 未暂存改动 | `libra diff-files` | `git diff-files` |

延后：`-1`/`-2`/`-3` 阶段选择。更多选项用 `libra diff`。
