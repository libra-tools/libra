# `libra apply`

检查一个补丁是否能干净应用 —— `git apply --check` 的 MVP。本版本**仅校验**：解析补丁、对每个目标路径做安全检查、把每个文件的 hunk 试应用到当前工作树，**不写入任何内容**。

## 用法

```
libra apply --check [-p<n>] [<patch>...]
```

## 说明

`apply --check` 读取一个或多个补丁（来自命名文件，或在未给文件时来自 stdin），拆分为按文件的片段，对每个文件：

1. 解析 hunk（格式错误即致命错误）；
2. 解析目标路径，剥离 `<n>` 个前导组件（`-p<n>`，默认 1），并拒绝绝对路径、含空/`.`/`..` 组件、含 NUL、指向 `.libra/` 内部、或穿过已有 symlink 组件的路径。对不含 `diff --git` 头的 traditional unified diff（传统 `---`/`+++` 补丁），目标路径完全按语法优先确定（不探测工作树）：`--- /dev/null` 选择剥离后的 `+++` 路径（创建），`+++ /dev/null` 选择剥离后的 `---` 路径（删除），剥离后较短的 `old` 为 `new` 前缀时选择 `old`，其余场景选择剥离后的 `new`（`new` 侧 strip 不足且 `old` 可解析时回退 `old`）；传统与 `diff --git` 头中的前导引号前缀（如 `"a/"sub/file1`、`"b/"sub/file1`）会在 `-p<n>` 剥离前解引并严格经安全路径校验，未闭合/畸形引号与越界路径在任何写入前以退出码 128 拒绝（完整 C 风格反斜杠转义引号路径仍延后）；
3. 把 hunk 试应用到当前文件内容（源为 `/dev/null` 的新文件补丁以空内容为基底）。

所有文件都能应用则退出码 0；任一文件不能应用则为 1。工作树绝不被修改。真正应用补丁（临时文件 + 原子 rename）是计划中的后续扩展；当前必须带 `--check`。

补丁大于 64 MiB 会被拒绝。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `--check` | 仅校验、不写入（本版本必需）。 | `libra apply --check fix.patch` |
| `-p<n>` | 从每个路径剥离 `<n>` 个前导组件（默认 1）。 | `libra apply --check -p0 fix.patch` |
| `--directory=<dir>` | 在每个补丁路径前追加规范化后的相对目录前缀；自动规范化末尾 `/`、前导 `./`、重复 `//`、内部 `/./` 与可消解的 `a/../b`，并以 `unable to normalize directory` 在任何写入前拒绝绝对路径、NUL 及前导 `../` 逃逸。 | `libra apply --directory=some/sub fix.patch` |
| `--json` / `--machine` | 结构化输出：`{ applies, files }`。 | `libra --json apply --check fix.patch` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 补丁可干净应用。 |
| `1` | 补丁不能应用（上下文冲突或目标缺失）。 |
| `128` | 不在仓库内、未带 `--check`、补丁格式错误/超大/非 UTF-8，或目标路径不安全。 |

## 示例

```bash
# 这个补丁能应用到当前树吗？
libra apply --check fix.patch && echo "clean"

# 无 a/ b/ 前缀的补丁
libra apply --check -p0 fix.patch

# 来自管道
git format-patch -1 --stdout | libra apply --check
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 检查补丁 | `libra apply --check p` | `git apply --check p` |
| 路径剥离 | `libra apply --check -p0 p` | `git apply --check -p0 p` |

默认会先完整准备补丁再原子写入工作树；`--check` 只校验。`--stat`/`--numstat`/`--summary`
只输出报告，配合 `--apply` 时先报告再应用。`--index` 要求受影响路径的工作树与索引一致
（否则 `<path>: does not match index` 且零写入），成功后同时更新索引与工作树；`--cached`
只更新索引。`--include`/`--exclude` 按命令行顺序首个匹配决定是否使用该路径。`-R` 反向应用。
支持 SVN 风格空文件删除元数据（`@@ +1 0,0 @@` 且无正文行）的安全删除投影（兼容应用、`--check`、`--stat` 与 `--numstat`）；若 `@@ +1 0,0 @@` 后夹带非空正文、缺少删除头或目标文件非空，均退出非零且零写入。
仍未实现：`--unidiff-zero`、部分 `--whitespace`/`--reject` 细节。

apply --numstat matches t4012 binary and text output.

apply --stat --summary aligns binary entries with git.

apply --binary is a compatibility no-op for binary patches.

apply rebuilds full-index binary patches without payload.

配合 `--3way` 应用无载荷 full-index 二进制补丁且当前目标不匹配 preimage 时，若对象库同时包含 preimage 与 postimage blob，会触发三方回退：二进制内容冲突时退出 1、工作区保留 ours 版本，并在索引中写入 stage 1（pre）、stage 2（ours）、stage 3（post）；缺失 preimage 或 postimage blob 时直接拒绝且不修改工作区与索引。
