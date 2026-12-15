# `libra diff-tree`

显示两个 tree 之间的差异 —— 复用 [`diff`](diff.md) 引擎、采用 plumbing 退出码与 rename 默认值的底层入口。

## 用法

```
libra diff-tree [-r] [-t] [-p] [--stat] [--full-index] [-M[<n>] | --find-renames[=<n>]]
                [-C[<n>] | --find-copies[=<n>]] [--find-copies-harder] [-s] [--raw]
                [--name-only] [--name-status] [--exit-code] [--quiet] [-c | --cc]
                [--combined-all-paths] [-z | --null] [--output=<file>]
                [--root] [--no-commit-id] [--format=<fmt> | --pretty=<fmt>] <tree-a> [<tree-b>] [-- <path>...]
```

## 说明

`diff-tree` 等价于 `libra diff --old <tree-a> --new <tree-b> --no-renames`：对两个 tree-ish（commit 或 tree id）做 diff。路径限定写在 `--` 之后。作为 Git plumbing，它忽略 porcelain `diff.renames`，默认关闭重命名检测，除非显式传入 `-M` / `--find-renames`；`libra --json diff-tree ...` 等全局输出标志仍可用。默认输出是 raw 且**非递归**：双 tree 形式只比较根 tree，变更目录以单条 `040000`
记录出现，需 `-r` 才展开。只给 `<tree-a>` 是 Git 的单提交形式：先输出提交 id 行，
再与其第一父提交做非递归 diff；`--no-commit-id` 抑制该行；未给 `--format` 时头部是提交 id 行，给了 `--format` 时是渲染后的头部。`--format=<fmt>`（别名
`--pretty=<fmt>`）用渲染后的提交头替换提交 id 行：`oneline` 输出
`<完整提交id> <subject>`；包含 `%` 的裸模板（如 `%s` 或 `prefix %s`）展开后与
raw/补丁体之间留一空行；`format:<字面量>` 原样输出且不加空行。命名预设仅接受
`oneline`；未知裸预设（如 `unknown`）以 `LBR-CLI-002`、退出 129 拒绝（Git 对同样输入退出 128）。`--root` 把初始提交显示为
对空 tree 的全量创建 diff（raw 与 `-p`/名称路径均支持）；未给 `--root` 时根提交输出为空并退出 0（与 Git 一致）。merge 提交在未选择父提交时同样输出为空并退出 0（与 Git 一致）。`-t` 在递归时同时列出 tree 条目。
raw 记录使用完整对象 id（SHA-1 40 位 / SHA-256 64 位），缺失侧为 `000000` 模式与全零 id。
`-p` 输出补丁（隐含递归）。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `<tree-a> [<tree-b>]` | 要比较的两个 tree-ish，或单个提交（与其第一父提交比较）。 | `libra diff-tree HEAD~1 HEAD` |
| `-r` | 递归子树；默认非递归。 | `libra diff-tree -r a b` |
| `-t` | 递归时同时输出 tree 条目（隐含 `-r`）。 | `libra diff-tree -r -t a b` |
| `--root` | 把初始提交显示为对空 tree 的全量创建 diff。 | `libra diff-tree -r --root <root>` |
| `--no-commit-id` | 单提交形式下抑制提交 id 头部（raw、`-p`、`--output` 均适用）；配合 `-s` 输出为空并退出 0，配合 `--quiet` 输出为空且有差异退出 1；双树形式接受且输出不变；`--json`/`--machine` 保持共享 `"diff"` 信封。 | `libra diff-tree <commit> --no-commit-id` |
| `--format=<fmt>`, `--pretty=<fmt>` | 单提交形式下渲染提交头；支持 `oneline`、含 `%` 的裸模板与 `format:` 字面量；未知裸预设以 `LBR-CLI-002` 拒绝。 | `libra diff-tree --format=%s HEAD` |
| `-p`, `--patch` | 输出补丁而非 raw 记录。 | `libra diff-tree -p a b` |
| `--stat` | 输出 diffstat（隐含递归）；与 `-p` 组合时在单次 diff 后依次输出 diffstat、一个空行与补丁。 | `libra diff-tree --no-commit-id --stat -p HEAD` |
| `--full-index` | 仅作用于补丁输出：在 patch 的 `index` 行输出完整前后 blob 对象 ID（raw、`--json`、`--machine` 不变；上游 `t4103` setup 结论以 DTR-05 钉版复跑为准）。 | `libra diff-tree --full-index -p HEAD` |
| `-M[<n>]`, `--find-renames[=<n>]` | 按给定相似度阈值检测重命名（默认 `50%`）；未传入时即使 `diff.renames=true` 也不检测重命名。 | `libra diff-tree -M -r a b` |
| `-C[<n>]`, `--find-copies[=<n>]` | 检测拷贝与重命名（默认 `50%`）；可重复传入，`-C -C` 同时将未修改文件纳入拷贝源候选。 | `libra diff-tree -C -C -r a b` |
| `--find-copies-harder` | 将未修改文件也作为拷贝源候选（等价于 `-C -C`）。 | `libra diff-tree --find-copies-harder -r a b` |
| `--raw` | 强制 raw 记录（默认）。 | `libra diff-tree --raw a b` |
| `--name-only` | 只打印变更路径名。 | `libra diff-tree --name-only a b` |
| `--name-status` | 打印路径与状态字母。 | `libra diff-tree --name-status a b` |
| `--exit-code` | 有差异时退出 1（默认 0）。 | `libra diff-tree --exit-code a b` |
| `--quiet` | 不打印 diff 输出，有差异时退出 1；显式 `--format` 头部仍会打印。 | `libra diff-tree --quiet a b` |
| `-s`, `--no-patch` | 完全抑制 diff 输出体（单提交有差异时保留提交 id 头部）。 | `libra diff-tree -s HEAD` |
| `-c`, `--cc` | 对合并提交输出 combined（`-c`）或 dense combined（`--cc`）多父差异（含 `--raw` 与 `-z`）。 | `libra diff-tree -c --raw HEAD` |
| `--combined-all-paths` | 在 combined raw 输出中列出所有父提交的原始路径名（需配合 `-c` 或 `--cc`）。 | `libra diff-tree -c --combined-all-paths --raw HEAD` |
| `-z`, `--null` | 不对路径加引号并以 NUL 字节终止记录和字段（可直接通过管道传给 [`libra diff-pairs -z`](diff-pairs.md)）。 | `libra diff-tree -r -z HEAD~1 HEAD` |
| `--output=<file>` | 将人读 diff 输出写入 `<file>` 而不输出到 stdout（`--json`/`--machine` 下忽略；写入失败以 `LBR-IO-002` / 退出 128 fail-closed）。 | `libra diff-tree --output out.diff HEAD` |
| `--indent-heuristic`, `--no-indent-heuristic` | 启用或关闭 diff hunk 缩进启发式（后出现优先，覆写 `diff.indentHeuristic`；`DFP-21`）。 | `libra diff-tree -p --no-indent-heuristic HEAD` |
| `-- <path>...` | 将 diff 限定到路径。 | `libra diff-tree a b -- src/` |
| `--json` / `--machine` | 结构化 diff 输出（统一采用既有 `"diff"` 命令信封：Pretty JSON / 单行 NDJSON，不混入文本提交 id 头部）。 | `libra --json diff-tree a b` |

剩余延后 plumbing 标志：`--stdin` 与 `-m`（`-c`/`--cc`、`--combined-all-paths`、`-z` 与 `-C`/`-C -C`/`--find-copies-harder` 已于 Wave AD `DFP-08` 随 [`libra diff-pairs`](diff-pairs.md) 落地）。

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 无差异；或有差异但未给 `--exit-code`/`--quiet`。 |
| `1` | 有差异且给了 `--exit-code`/`--quiet`。 |
| `128` | 不在仓库内（`LBR-REPO-001`）、修订无法解析（`LBR-CLI-003`）、对象缺失/损坏（`LBR-REPO-002`）或输出写入失败（`LBR-IO-002`）。 |
| `129` | 参数无效或不支持的格式预设（`LBR-CLI-002`）。 |

## 示例

```bash
# 比较某提交与其父提交
libra diff-tree HEAD~1 HEAD

# 单提交 diff 且不输出提交 id 头部
libra diff-tree HEAD --no-commit-id

# 限定到目录
libra diff-tree main feature -- src/
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 比较两个 tree | `libra diff-tree a b` | `git diff-tree a b` |
| 从标准输入读取修订 | `libra diff-tree --stdin`（16 MiB 上界） | `git diff-tree --stdin` |

明确不支持 / 延后：`oneline` 之外的命名预设与 `tformat:` 终止符语义。NUL 原始文件对管线可使用 [`libra diff-pairs`](diff-pairs.md)，更多选项用 [`libra diff`](diff.md)。

## Wave AG 补充说明（`DFP-03`）

- **完整 `DEFER-DTR-05` plumbing 选项面（`DFP-03` / `#555`）**：支持 `--stdin`（16 MiB 有界读取）、`-m`、`--first-parent`、`--diff-merges=<how>`、`--always`、`--abbrev[=<n>]`/`--no-abbrev`、`--binary`、`--no-prefix`/`--src-prefix`/`--dst-prefix`、`--numstat`/`--shortstat`/`--summary`/`--compact-summary`/`--patch-with-raw`/`--patch-with-stat`、`-U`/`--unified`、`-R`/`--reverse`、`--diff-filter`、`--no-ext-diff`、`--no-renames`、`--check` 与 `-a`/`--text`。
