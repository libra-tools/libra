# `libra apply`

将 unified-diff 或 Git 扩展/二进制补丁应用到工作树和/或索引，或校验/统计补丁 —— `git apply` 的 Git 兼容实现。

## 用法

```
libra apply [--check] [--stat | --numstat | --summary] [--apply] [--recount]
            [--binary | --allow-binary-replacement] [-R] [--3way]
            [--index | --cached] [--include=<pat>...] [--exclude=<pat>...]
            [--directory=<dir>] [-p<n>] [<patch>...]
```

## 说明

`apply` 读取一个或多个补丁（来自命名文件，或在未给文件时来自 stdin），拆分为按文件的片段，对每个文件：

1. 解析 hunk（格式错误即致命错误；未开启 `--recount` 时，纯 context 无增删的 no-op hunk 会在 `--check`/`--stat`/`--numstat`/`--summary` 与默认应用下均以退出码 128 拒绝且不打印成功统计）；
2. 解析目标路径：先剥离 `<n>` 个前导组件（`-p<n>`，默认 1），再将规范化后的 `--directory` 前缀拼接到剥离后的路径之前（剥离后投影），并拒绝绝对路径、含空/`.`/`..` 组件、含 NUL、指向 `.libra/` 内部、或穿过已有 symlink 组件的路径。对不含 `diff --git` 头的 traditional unified diff（传统 `---`/`+++` 补丁），目标路径完全按语法优先确定（不探测工作树）：`--- /dev/null` 选择剥离后的 `+++` 路径（创建），`+++ /dev/null` 选择剥离后的 `---` 路径（删除），剥离后较短的 `old` 为 `new` 前缀时选择 `old`，其余场景选择剥离后的 `new`（`new` 侧 strip 不足且 `old` 可解析时回退 `old`）；传统与 `diff --git` 头中的前导引号前缀（如 `"a/"sub/file1`、`"b/"sub/file1`）会在 `-p<n>` 剥离前解引并严格经安全路径校验，未闭合/畸形引号与越界路径在任何写入前以退出码 128 拒绝（完整 C 风格反斜杠转义引号路径仍延后）；
3. 先在内存中完整准备所有文件的补丁结果（多文件补丁任一失败则在首次写入前中止），再以原子替换写入目标。

默认情况下将结果写入工作树；`--check` 仅校验不写入。`--stat`/`--numstat`/`--summary` 默认只打印报告而不写入；当同时给出 `--apply` 时，`--apply` 会覆盖 `--check` 与仅报告模式（如 `--check --apply`、`--stat --check --apply`、`--numstat --check --apply`），校验通过后打印所请求的报告并写入工作树。`-R`/`--reverse` 反向应用补丁。任一文件不可应用时报告首个失败目标并以退出码 1 退出，且零写入。

支持 Git 扩展段：`GIT binary patch`（literal 与 delta）、`rename from`/`to`、`copy from`/`to`、纯模式变更以及 `new file mode`/`deleted file mode` 注解。`--binary` 与 `--allow-binary-replacement` 作为 Git 兼容无动作开关接受，同时保持既有 literal/delta 的 preimage、大小、OID 与路径安全边界不变。支持 SVN 风格空文件删除元数据（`@@ +1 0,0 @@` 且无正文行）的安全删除投影（兼容应用、`--check`、`--stat` 与 `--numstat`）；若 `@@ +1 0,0 @@` 后夹带非空正文、缺少删除头或目标文件非空，均退出非零且零写入。

补丁大于 64 MiB 会被拒绝。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `--check` | 仅校验、不写入（除非同时指定 `--apply`）。 | `libra apply --check fix.patch` |
| `--stat` | 打印 Git 风格 diffstat 并退出，不应用补丁。 | `libra apply --stat fix.patch` |
| `--numstat` | 打印 `insertions\tdeletions\tpath`（二进制为 `-\t-`）并退出，不应用补丁。 | `libra apply --numstat fix.patch` |
| `--summary` | 打印 create/delete/mode-change 摘要并退出，不应用补丁。 | `libra apply --summary fix.patch` |
| `--apply` | 即使带有 `--check` 或报告标志也实际应用补丁（`--apply` 覆盖 `--check`）：校验通过后输出报告并写入。 | `libra apply --stat --check --apply fix.patch` |
| `--recount` | 忽略 `@@` 头中的行计数，按 hunk 正文实际行数重新计数；并允许 context 匹配的纯 context no-op hunk。 | `libra apply --recount fix.patch` |
| `--binary`、`--allow-binary-replacement` | Git 兼容无动作开关；二进制 literal/delta 载荷始终按既有 preimage、大小与路径安全规则解析并应用。 | `libra apply --allow-binary-replacement bin.patch` |
| `-R`、`--reverse` | 反向应用补丁（交换新旧两侧）。 | `libra apply -R fix.patch` |
| `--3way` | 文本 hunk 不匹配时使用补丁 `index` 中的基线 blob 回退三方合并；干净合并输出提示并暂存（隐含 `--index`），冲突写入冲突标记与 stage 1/2/3 并退出 1。 | `libra apply --3way fix.patch` |
| `--index` | 要求受影响路径的工作树内容与索引一致（否则报 `<path>: does not match index` 且零写入），成功后同时更新工作树与索引。 | `libra apply --index fix.patch` |
| `--cached` | 仅更新索引，不触碰工作树；与 `--index` 互斥。 | `libra apply --cached fix.patch` |
| `--include=<pat>` | 仅应用匹配模式的路径（与 `--exclude` 按命令行顺序首个匹配决定）。 | `libra apply --include='src/*' fix.patch` |
| `--exclude=<pat>` | 跳过匹配模式的路径（与 `--include` 按命令行顺序首个匹配决定）。 | `libra apply --exclude='docs/*' fix.patch` |
| `--directory=<dir>` | 在 `-p<n>` 剥离之后为每个目标路径追加规范化后的相对目录前缀；自动规范化末尾 `/`、前导 `./`、重复 `//`、内部 `/./` 与可消解的 `a/../b`，并以 `unable to normalize directory` 在任何写入前拒绝绝对路径、NUL 及前导 `../` 逃逸。 | `libra apply --directory=some/sub -p3 fix.patch` |
| `-p<n>` | 从每个路径剥离 `<n>` 个前导组件（默认 1）。 | `libra apply -p0 fix.patch` |
| `--json` / `--machine` | 结构化输出：`{ applies, files, applied }`。 | `libra --json apply --check fix.patch` |

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | 补丁已应用（或校验通过）。 |
| `1` | 补丁不能应用（上下文冲突、目标缺失或三方合并冲突）。 |
| `128` | 不在仓库内、补丁格式错误/无 `--recount` 纯 context no-op/超大/非 UTF-8、参数冲突，或目标路径不安全。 |

## 示例

```bash
# 直接应用补丁到工作树
libra apply fix.patch

# 先校验补丁是否可干净应用
libra apply --check fix.patch && echo "clean"

# 输出统计并强制应用（覆盖 --check）
libra apply --stat --check --apply fix.patch

# 重算不准确的 hunk 行计数后应用
libra apply --recount fix.patch

# 反向撤销补丁
libra apply -R fix.patch

# 剥离 3 层路径后投影到子目录并同步暂存
libra apply --directory=some/sub -p3 --index fix.patch

# 无 a/ b/ 前缀的补丁
libra apply -p0 fix.patch

# 来自管道
git format-patch -1 --stdout | libra apply --check
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 应用补丁 | `libra apply p` | `git apply p` |
| 检查补丁 | `libra apply --check p` | `git apply --check p` |
| 反向应用 | `libra apply -R p` | `git apply -R p` |
| 三方合并回退 | `libra apply --3way p` | `git apply --3way p` |
| 重计数应用 | `libra apply --recount p` | `git apply --recount p` |

仍未实现：`--unidiff-zero`、`--allow-empty` 及部分 `--whitespace`/`--reject` 细节。

apply --numstat matches t4012 binary and text output.

apply --stat --summary aligns binary entries with git.

apply --binary is a compatibility no-op for binary patches.

apply rebuilds full-index binary patches without payload.

配合 `--3way` 应用无载荷 full-index 二进制补丁且当前目标不匹配 preimage 时，若对象库同时包含 preimage 与 postimage blob，会触发三方回退：二进制内容冲突时退出 1、工作区保留 ours 版本，并在索引中写入 stage 1（pre）、stage 2（ours）、stage 3（post）；缺失 preimage 或 postimage blob 时直接拒绝且不修改工作区与索引。


## 损坏补丁诊断与重命名/拷贝摘要（Wave AC `SAA-09`）

- 畸形文本与二进制补丁输出与 Git 一致的 `error: corrupt patch at <file>:<line>`（包含 `<stdin>:<line>`，并覆盖 `--stat`/`--numstat`/`--summary`）。
- `--summary` 按 Git 花括号前缀折叠规则（`{old => new}`）输出 `rename` / `copy` 摘要行。

## Wave AD 补充说明（`SAA-01`）

- 共享补丁预处理管线完整支持 Git 的全套 `WhitespaceMode`（`nowarn`、`warn`、`fix`、`strip`、`error`、`error-all`），同时服务 `apply` 与 `am --whitespace`。
## Wave AE 补充说明（`DFP-22`）

- 新增 `--whitespace=<mode>`（`nowarn`、`warn`、`fix`、`strip`、`error`、`error-all`），并遵守 `apply.whitespace` 与 `core.whitespace` 配置规则。
- 支持应用跨路径非重命名 `--no-index` 补丁（`a/pre` -> `b/post`，`t4065#5`）。

## Wave AG 补充说明（`GAW-08`）

- 完整支持 Git C 风格八进制与反斜杠引号路径解转义（`\"`、`\\`、`\a`/`\b`/`\f`/`\n`/`\r`/`\t`/`\v` 与三位八进制 UTF-8 序列如 `\303\274`），关闭 `DEFER-AP-01`（`TC-3106` / `t4120#9`），同时继续零写入拒绝 `\000`、非法 UTF-8/转义与路径逃逸。
