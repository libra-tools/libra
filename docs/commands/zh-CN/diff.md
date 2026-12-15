# `libra diff`

比较 HEAD、索引、工作树或两个修订之间的差异。

## 概要

```
libra diff [<pathspec>...]
libra diff <commit> [<commit>] [--] [<pathspec>...]
libra diff <commit>..<commit> | <commit>...<commit> [--] [<pathspec>...]
libra diff --staged [<commit>] [<pathspec>...]
libra diff --old <commit> --new <commit> [<pathspec>...]
libra diff [--raw | --name-only | --name-status | --numstat | --stat | --shortstat | --summary]
           [--stat-count=<N>] [--stat-name-width=<N>]
           [-X[<param>,...] | --dirstat[=<param>,...]]
           [-s | --no-patch] [--exit-code] [--check] [-R] [-z]
libra diff [--compact-summary] [--diff-filter=<FILTER>] [--full-index]
           [-S <STRING> [--pickaxe-regex] | -G <REGEX>]
           [-I <REGEX>...]
           [--src-prefix=<PREFIX> --dst-prefix=<PREFIX>]
           [--word-diff[=<MODE>]] [--word-diff-regex=<REGEX>]
           [--color-words[=<REGEX>]]
           [--algorithm <name>] [--minimal | --patience | --histogram]
           [--anchored=<text>...]
           [-M[<n>] | --find-renames[=<n>]] [-l <n>] [-O <orderfile>]
           [--rotate-to=<file> | --skip-to=<file>]
           [--output <file>]
```

## 说明

`libra diff` 显示仓库不同状态之间的更改。默认情况下，它比较索引和已跟踪工作树路径（未暂存更改）。未跟踪文件不属于默认 diff，因此不会影响 `--quiet`、`--exit-code`、`--name-status`、`--numstat` 或 `--shortstat`；请用 `libra status`、`libra ls-files --others` 或 `libra add` 检查或纳入未跟踪文件。

intent-to-add 条目（`libra add -N`）是例外：Git 把它的索引侧视为不存在，因此工作树文件按新文件参与 diff（`new file mode 100644`，`--name-status` 下为 `A`），而 `diff --cached` 完全省略它，因为空 blob 只是占位。使用 `--staged` 时，它比较 HEAD 和索引（已暂存更改）。使用 `--old` 和 `--new` 时，它比较两个任意提交。

非 squash 合并因冲突暂停时，位置参数 `AUTO_MERGE` 可作为包含冲突标记的自动结果 tree-ish。它只在 `merge --continue`、`--abort` 或 `--quit` 前可用；干净合并和 squash 合并不会创建它。六个历史伪引用仍会作为 diff revision 被拒绝。

Diff 引擎默认使用 Myers，与 Git 及底层内建引擎一致。`--minimal`/`--algorithm=myersMinimal` 选择同一无 deadline 的最短编辑 Myers 实现；`--patience` 与 `--histogram`（或对应 `--algorithm` 值）选择真实的可读性后端。可重复的 `--anchored=<text>` 选择 anchored Patience，并尝试让符合条件的唯一行保持为上下文。输出可通过 `--output` 写入文件，并提供代码评审与摘要格式（`--raw`、`--name-only`、`--name-status`、`--numstat`、`--stat`、`--compact-summary`、`--shortstat`、`--summary`）。Pickaxe 过滤 `-S <STRING>` / `-G <REGEX>` 分别按出现次数变化或匹配的增删行筛选 file pair。可用 `-s`/`--no-patch` 配合 `--exit-code` 做仅状态检查；`-z`/`--null` 让 raw/name/numstat 输出以 NUL 终止，便于安全脚本解析。`--word-diff[=<mode>]` 以单词粒度重绘补丁；`--word-diff-regex=<regex>` 定义比较词，`--color-words[=<regex>]` 是颜色模式简写。

当工作树存在未合并冲突条目时，默认工作区 diff 会输出冲突感知的 `diff --cc <path>` 记录，而不是把冲突文件误报为从 `/dev/null` 新增。

工作树中的已跟踪符号链接按链接目标 blob 字节参与 diff。修改 symlink 目标会显示旧目标和新目标的内容差异；dangling symlink 不会因为目标不存在而被当作删除路径。

文件 mode 遵循 `core.filemode`：为 `true`（Unix 默认）时，仅 mode 变化（owner-execute 位不同、内容未变）会渲染 mode 头（`old mode 100644` / `new mode 100755`）并在 `--summary` 下输出 `mode change` 行；为 `false` 时不 diff 仅 mode 的差异。条目类型变化（普通文件 ↔ 符号链接）始终显示。

Pathspec 参数会将 diff 过滤为只显示匹配文件或目录中的更改。

当 stdout 被管道连接且下游命令提前退出时，stdout `BrokenPipe` 会被视为正常管道终止；不会打印 panic/backtrace 或 `Broken pipe` 诊断。

### 显式行尾属性

仓库内的工作区比较按显式 `text`、`eol=lf`、`eol=crlf` 属性使用与 `add` 相同的 clean 内容，将 CRLF 对转换为 LF。因此，LF 索引 blob 与等价的 CRLF 工作区文件不会产生补丁、统计或差异退出码；真实编辑与重命名匹配仍使用转换后内容。属性变更会使 stat 快路失效；文件或属性源无法读取时返回错误，不得当作干净结果。

`-text` 保留原始字节，`text=auto` 同时支持文本转换、二进制探测和历史 CRLF 索引保护，限制见 [add](add.md)。已存储的索引和 tree blob 不做转换，`--cached` 与树对树比较保留历史含义。LFS 使用原始载荷的指针；符号链接目标、外部 diff/textconv 输入和 `--no-index` 保留既有字节契约。比较不会改写文件、索引条目或存储对象。

旧版符号链接工作树的内容比较从已解析的元数据目录读取 `info/attributes`。属性文件必须是可读的普通文件；属性文件自身的符号链接会被拒绝。

## 规范补丁格式

所有补丁输出面（`diff`、`diff --cached`、`show`、`log -p`、`format-patch`、
`diff-files`/`diff-tree -p`、`stash show -p`）的 unified hunk 头采用 Git 规范形式：
单行侧省略 `,1`（`@@ -1 +1 @@`），空侧锚定在前一行、文件开头为 0
（`@@ -0,0 +1,3 @@`、`@@ -1 +0,0 @@`），其余为
`@@ -<start>,<count> +<start>,<count> @@`。旧侧存在前置函数头行时，hunk 头会附加函数上下文（`@@ ... @@ <func>`）：`libra diff` 按路径解析 `.gitattributes` 的 `diff=<driver>` 并读取 `diff.<driver>.xfuncname`（或 `diff.<driver>.funcname`），未配置时回退默认规则（以 ASCII 字母、`_` 或 `$` 开头的行）。只有真正删除的文件输出
`deleted file mode` 与 `+++ /dev/null`；内容被清空但文件仍存在时保持
`+++ b/<path>`。`libra apply` 与 `libra am` 同时接受该规范形式与旧版显式计数头。

## 选项

| 选项 | 短选项 | 长选项 | 说明 |
|--------|-------|------|-------------|
| Old commit | | `--old <COMMIT>` | 指定比较的“旧”侧。使用 `--staged` 时默认为 HEAD，否则默认为索引。 |
| New commit | | `--new <COMMIT>` | 指定“新”侧。需要 `--old`。与 `--staged` 冲突。 |
| Staged | | `--staged` | 比较 HEAD 和索引（已暂存更改）。与 `--new` 冲突。 |
| 修订 | | 位置参数 | 前导修订，Git 风格：`diff A`（A 对工作树）、`diff A B`（≡`A..B`）、`diff A..B`、`diff A...B`（merge-base 对 B）、`diff --staged A`（A 对索引；`--staged` 带 2 个及以上修订报 `LBR-CLI-002`），以及 3 个及以上修订的合并比较，如 `diff --name-only HEAD HEAD^ HEAD^2` 或 `diff --cc --raw M P1 P2`（首个修订为结果树，其余为父树；3+ 修订目前仅支持 `--name-only` 与 `--raw`/`--cc --raw`，其余格式以 `LBR-UNSUPPORTED-001` 拒绝）。给出 `--old`/`--new` 时不做修订解释。 |
| Pathspec | | 位置参数 | 一个或多个文件或目录，用于限制 diff（位于修订之后；用 `--` 强制按路径解读）。支持精确文件、目录前缀、默认通配符，以及 `:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)` magic。`--` 前的路径须存在，或带有通配符语法 / 已支持的 pathspec magic；`--` 后的路径原样接受。 |
| Algorithm | | `--algorithm <name>` | 选择 `myers`（默认）、`myersMinimal`、`patience` 或 `histogram`；全部都是真实后端。Libra 不设置 diff deadline，所以 Myers-minimal 与 Myers 输出等价。 |
| Minimal | | `--minimal` | 请求最短 Myers 编辑脚本，等价于 `--algorithm=myersMinimal`；不会替换显式选择的 Patience/Histogram/Anchored。 |
| Patience | | `--patience` | 选择 Patience 后端，以唯一行锚点处理代码重排。 |
| Histogram | | `--histogram` | 选择 Histogram 后端，在重复输入中偏好低频锚点。Patience/Histogram/`--algorithm` 多次出现时最后一个生效。 |
| Anchored | | `--anchored=<TEXT>` | 选择 anchored Patience。候选行必须在两侧各恰好出现一次，并以 TEXT 开头；可重复给出多个前缀。算法尝试避免把符合条件的行显示为删除/新增对。 |
| Output file | | `--output <FILENAME>` | 将人类可读输出写入文件而不是 stdout。在 `--json` 模式中忽略。 |
| Name only | | `--name-only` | 只显示已更改文件名。 |
| Name status | | `--name-status` | 显示已更改文件名和状态字母（适用时为 A/D/M/R/T/U）。 |
| Raw | | `--raw` | 输出 Git 形状的 `:<oldmode> <newmode> <oldid> <newid> <status>\t<path>` 记录。ID 缩写为 7 字符；工作树或缺失侧为零。重命名带 `R<score>` 与旧/新路径。对于 3 个及以上修订（`diff --raw M P1 P2` 或 `diff --cc --raw M P1 P2`），输出 Git combined raw 记录（每个父一列冒号、所有父与结果的 mode/ID 以及逐父状态字母）。任意路径名请配合 `-z`。 |
| Combined raw | | `--cc` | 配合 `--raw` 用于 3 个及以上修订（含 4 树 / 40 树比较，`t4038#7-#9`）的 combined raw 输出（`libra diff --cc --raw <result> <parent1> <parent2>...`）。不带 `--raw` 的 dense combined patch 以及少于 3 个修订（含单修订、工作区或未合并索引）上的 `--cc` 继续以 `LBR-UNSUPPORTED-001` 拒绝。 |
| Combined 全部路径 | | `--combined-all-paths` | 在 combined raw 输出中列出每个父提交的原始路径名（配合 `--cc` / `-c` 使用）。 |
| Word diff | | `--word-diff[=<mode>]` | 以单词粒度重新渲染补丁。MODE 为 `plain`（默认；删除词 `[-…-]`、新增词 `{+…+}`）、`color`（终端着色、无括号）、`porcelain`（每 token 一行，` `/`-`/`+` 前缀，`~` 标记换行）或 `none`（常规补丁）。词按空白分隔。须写作 `--word-diff` 或 `--word-diff=<mode>`。 |
| 单词正则 | | `--word-diff-regex=<REGEX>` | 把每个非重叠 Rust regex 匹配当作词；匹配间文本不参与比较（旧侧分隔符消失，新侧分隔符保留可见）。跨换行匹配在换行处截断。单独使用时隐含 plain mode；显式 `--word-diff=none` 关闭渲染。无效 regex 在 config、progress、textconv、external driver 之前以 `LBR-CLI-002` 失败。 |
| 单词着色 | | `--color-words[=<REGEX>]` | `--word-diff=color` 的简写，可附同一自定义分词 regex。自动颜色策略下，即使 stdout 被重定向也输出单词颜色；显式全局 `--color=never` 仍禁止 ANSI。只能裸用或使用等号形式；两种 regex 同时给出时，显式 `--word-diff-regex` 优先。 |
| Numstat | | `--numstat` | 以机器友好的制表符分隔格式显示插入/删除数量。 |
| Stat | | `--stat` | 显示带 `+/-` 条形图的 diffstat 摘要。二进制文件（新增、修改、删除、重命名或仅 mode 变更）标记为 `Bin`（显示 `Bin <old> -> <new> bytes`，两侧共享同一有效对象 ID 时——包括精确重命名以及工作树与索引一致的仅 mode 已暂存二进制变更——显示裸 `Bin`；不计入增删行数；`-a`/`--text` 关闭 `Bin`）。未合并索引条目在工作区和 `--staged` diff 中均显示 `<path> \| Unmerged`，且不计入 `files changed` 总数。 |
| Stat 行数上限 | | `--stat-count=<N>` | 将 `--stat` 显示限制为前 `<N>` 个文件行，有文件被省略时追加尾行 ` ...`（`0` 表示不限）；尾部汇总行仍统计全部文件。隐含 `--stat`。 |
| Stat 文件名宽度 | | `--stat-name-width=<N>` | 将 `--stat` 的文件名列宽限制为 `<N>` 个显示列（按 Unicode 显示宽度计算），超长路径以 `...` 从左侧截断并尽量对齐到 `/` 边界。隐含 `--stat`。 |
| Raw 与补丁组合 | | `--patch-with-raw` | `-p --raw` 的同义词：先输出 raw 记录与空行，再输出 unified 补丁。与 `-s`/`--no-patch` 遵循后出现优先语义（`--patch-with-raw --no-patch` 输出为空，`--no-patch --patch-with-raw` 输出 raw + 补丁）。 |
| Stat 与补丁组合 | | `--patch-with-stat` | `-p --stat` 的同义词：先输出 diffstat 汇总与空行，再输出 unified 补丁。与 `-s`/`--no-patch` 遵循后出现优先语义（`--patch-with-stat --no-patch` 输出为空，`--no-patch --patch-with-stat` 输出 stat + 补丁）。 |
| 紧凑摘要 | | `--compact-summary` | 输出 `--stat`，并追加 `(new)`、`(gone)` 及 `(+x)`/`(+l)` 等可执行位/符号链接元数据。隐含 `--stat`。 |
| Diff 过滤 | | `--diff-filter=<FILTER>` | 按 A/C/D/M/R/T/U/X/B 状态筛选。大写为包含、小写为排除；`*` 表示 all-or-none。空值或无效字符在扫描/输出前以 `LBR-CLI-002` 失败。 |
| 字符串 pickaxe | `-S <STRING>` | | 仅保留 STRING 的非重叠出现次数在两侧发生变化的 file pair；次数相同即使位置变化也不匹配。textconv 激活时搜索转换结果，否则搜索原始字节（包括二进制内容）。空 STRING 不匹配。与 `-G` 互斥。可配合 `--pickaxe-regex` 将 STRING 按正则表达式匹配。 |
| Pickaxe 正则模式 | | `--pickaxe-regex` | 将 `-S <STRING>` 模式作为正则表达式（Rust `regex::bytes` 方言，多行 `^`/`$`）而非字面字节串，统计两侧非重叠匹配次数变化。无效或超限表达式在扫描/输出前以 `LBR-CLI-002` 失败。 |
| 正则 pickaxe | `-G <REGEX>` | | REGEX 匹配 hunk 的新增或删除内容时保留 file pair（不匹配上下文或 patch 头）。使用 Rust `regex` 方言（线性时间，不支持 look-around/backreference）。无效表达式在扫描/输出前以 `LBR-CLI-002` 失败。与 `-S` 互斥。 |
| 上下文行数 | `-U<n>` | `--unified=<n>` | patch 中每处变更周围的上下文行数（默认 3；未传该标志时 `diff.context` 配置默认生效——严格 local → global → system 级联、非负 Git 整数、可带 `k`/`m`/`g` 的 1024 倍后缀；无效或溢出值在进度与 diff 输出前以 `LBR-CLI-002` fail-closed）。`-U0` 下 hunk 头仅覆盖变更行（单行跨度省略 `,1`），并在文件末尾无换行时保留 `\ No newline at end of file` 标记，生成的补丁可被 `git apply --unidiff-zero --check` 接受。只改变周围上下文、不改变 `+`/`-` 行，故 `--stat`/`--name-only`/`--numstat` 计数不受影响；`--json` 的 hunk 范围与行数组随 `<n>` 变化。 |
| 函数上下文 | `-W` | `--function-context` | 将 hunk 扩展到所在函数的完整区域，合并同一函数内的多处变更；若文件无默认函数头匹配则扩展到整个文件。同时支持仓库模式与 `--no-index`，并与 `--ignore-blank-lines` 及空白忽略标志复合。 |
| 块间上下文 | | `--inter-hunk-context=<n>` | 在按 `-U<n>` 扩展普通上下文后，当相邻 hunk 之间剩余的未变更行数不超过 `<n>` 时将其合并为一个 hunk 并保留中间上下文行。支持 `-U<n>`（含 `-U0`）、`-W`、`--ignore-blank-lines`、空白忽略标志及 `--no-index`。 |
| 忽略空白 | `-w` | `--ignore-all-space` | 比较行时忽略所有空白。仅空白的变更不再报告（若这是文件唯一的变更则该文件不出现）；上下文行取新一侧。受影响文件会重新 diff，故 `--stat`/`--name-only`/`--numstat`/JSON 都反映忽略空白后的结果。遵循 `-U<n>`。对于仅存在被忽略空白差异的重命名文件（在 `-w`、`-b` 或 `--ignore-space-at-eol` 下），补丁仍保留 `similarity index`、`rename from`/`rename to` 与 `index <old>..<new> <mode>` 行（配合 `--full-index` 使用完整对象 ID），且不输出 hunk 主体。 |
| 忽略空白数量 | `-b` | `--ignore-space-change` | 只忽略空白*数量*的变化：连续空白视为单个空格、忽略行尾空白，但空白的有无仍然重要（`a  b` 等于 `a b`；`a b` 仍不同于 `ab`）。重新 diff/丢弃行为同 `-w`。二者同时给出时 `-w` 优先。 |
| 忽略行尾空白 | | `--ignore-space-at-eol` | 只忽略行尾空白变化；前导与内部空白精确比较。重新 diff/丢弃行为同 `-w`。与 `-w`/`-b` 组合时后者优先。 |
| 忽略行尾回车 | | `--ignore-cr-at-eol` | 忽略行尾回车：CRLF↔LF-only 的变更被丢弃；行尾空格或行中 `\r` 的变更仍显示。最弱空白标志——被 `-w`/`-b`/`--ignore-space-at-eol` 各自涵盖且组合时后者优先。（对 Git 的近似：比较前剥除全部尾部 CR，而非 Git 非传递的「允许各留一个 CR」规则——仅病态多 CR 结尾有别，日常 CRLF 场景与 Git 一致。） |
| 忽略空白行 | | `--ignore-blank-lines` | 忽略全为空白（真正空）行的变更：仅由增删空行构成的变更不报告（若新增/删除的文件内容全为空行，仍以零计数列出该文件），而紧邻真实编辑的空行则完整显示。重新 diff 受影响文件（故 `--stat`/`--name-only`/`--numstat`/JSON 反映结果）；遵循 `-U<n>`。与空白标志（`-w`/`-b`/`--ignore-space-at-eol`/`--ignore-cr-at-eol`）复合：任一空白标志下全空白行即视为空行（匹配 Git `xdl_blankline`）。 |
| 忽略匹配行 | `-I <REGEX>` | `--ignore-matching-lines=<REGEX>` | 忽略所有变更行均匹配至少一条给定 REGEX 的变更块（可重复指定；Rust `regex` 方言，带编译大小上限）。当修改文件的全部 hunk 均被抑制时，该文件不出现在 unified diff、`--stat`、`--raw`、`--name-only`、`--name-status` 与 `--exit-code` 中；新增、删除、仅模式变更与未合并条目即使全部内容行均匹配 `-I` 仍保留在 `--stat`、`--raw`、`--name-only`、`--name-status` 与 `--quiet` 中（`-I` 下新增/删除文件的 unified patch 头呈现延后，见 `DEFER-DIFF-16`）。无效或超限正则在扫描/输出前以 `LBR-CLI-002` 失败。 |
| 目录统计 | `-X[<param>,...]` | `--dirstat[=<param>,...]` | 按目录输出变更分布（可与 `--shortstat`、`--stat`、`--summary` 同时输出）。支持裸 `-X`/`--dirstat`（不吞并后续修订或 pathspec）、粘连短参 `-X<param>,...`（如 `-Xchanges,10`、`-Xcumulative`、`-Xchanges,noncumulative,3`，普通与 `-M` 场景已验证；`-C -C` 拷贝检测子场景待后续支持）与 `--dirstat=<param>,...`。参数：`changes`（默认；采用 Git spanhash 字节 damage，纯重排行钳位为 1，精确重命名与仅 mode 变更计 0）、`lines`、`files`、`noncumulative`（默认；低于阈值的子目录向上归并到父目录）、`cumulative` 与百分比阈值（默认 3%，截断到一位小数；`0` 显示所有非零目录）。与 `--cumulative` 按从左到右叠加生效（如 `--dirstat=0 --cumulative [-M]`、`--dirstat-by-file --cumulative`）。仅列出非顶层目录。 |
| 按文件目录统计 | | `--dirstat-by-file[=<param>]` | 按**文件数**（而非变更行数）统计目录分布，等价于 `--dirstat=files[,<param>]`（`<param>` 接受同样的 `cumulative`/百分比取值，并与后续 `--cumulative` 从左到右叠加）。 |
| 累积目录统计 | | `--cumulative` | 等价于 `--dirstat=cumulative`；单独给出时启用 `--dirstat`，位于 `--dirstat=<param>` 或 `--dirstat-by-file` 之后时从左到右叠加累积模式。`changes`（默认）按字节 damage 统计，`lines` 按增删行数（二进制按每 64 字节折算），`files` 按文件数；只列出非顶层目录，百分比默认阈值 3%（截断到一位小数）。 |
| Shortstat | | `--shortstat` | 只显示 `--stat` 的汇总行（文件数/插入/删除）。与 Git 零项规则一致：有插入无删除时省略 `0 deletions(-)`，有删除无插入时省略 `0 insertions(+)`，插入与删除均为 0 时（如仅 mode 变更或二进制）保留 `0 insertions(+), 0 deletions(-)`，全为未合并条目时输出 `0 files changed`。可与 `--dirstat` 组合（先输出 shortstat，再输出 dirstat）。 |
| Summary | | `--summary` | 显示创建/删除、已检测重命名及 mode 变更的精简摘要（默认开启重命名检测；`diff.renames=false` 或 `--no-renames` 可关闭）。纯内容修改不产生行。 |
| No patch | `-s` | `--no-patch` | 抑制 patch（diff 主体）。与 `--patch-with-raw`、`--patch-with-stat`、`--raw`、`--stat`、`--numstat`、`--shortstat`、`--summary`、`--name-only`、`--name-status`、`--dirstat`、`--cumulative` 等格式标志遵循后出现优先语义（`--cumulative --no-patch` 输出为空，`--no-patch --cumulative` 输出累积 dirstat）。与 `--exit-code` 组合做状态检查。 |
| 空白检查 | | `--check` | 不输出 diff，而是对新增行的安全问题告警：尾随空白（`blank-at-eol`）、indent 中 space-before-tab（`space-before-tab`）、当 `core.whitespace` 或 `.gitattributes` 启用 `indent-with-non-tab` 时的纯空格缩进（支持 `tabwidth=<n>`，默认 8）、遗留冲突标记（遵守 `.gitattributes` 的 `conflict-marker-size=<n>`，未设置或非正值回退为 7），以及 EOF 新增空行（`blank-at-eof`）。否定 `core.whitespace` 规则（`-trailing-space`、`-space-before-tab`、`-indent-with-non-tab`、`-tab-in-indent`、`-blank-at-eol`、`-blank-at-eof`）可关闭对应检查。`.gitattributes` 中的 `-whitespace` 会关闭匹配路径的空白检查与空白高亮（保留冲突标记检测），`whitespace=<rules>` 在工作树与 `--cached` 下均覆盖 `core.whitespace`。与 Git 输出格式对齐：空白问题打印 `<path>:<line>: <message>.` 并在下一行回显 `+<line>`，冲突标记打印 `<path>:<line>: leftover conflict marker`，EOF 空行打印 `<path>:<line>: new blank line at EOF.`。发现问题即退出码 2；优先于其他输出模式。与 `--exit-code` 同时给出时两个状态码**相加**（与 Git 一致）：无可报告为 `0`，有差异但无空白破坏为 `1`，不带 `--exit-code` 的空白破坏为 `2`，既有差异又有空白破坏为 `3`（1 + 2）。 |
| 空白错误高亮 | | `--ws-error-highlight=<KIND>` | 控制彩色 diff 中对哪些行高亮空白错误（逗号分隔、可重复：`new`、`old`、`context`、`default`、`all`、`none`；默认 `new`）。高亮行尾空白（含行尾 `\r`，除非启用 `cr-at-eol`）、`indent-with-non-tab` / `space-before-tab`，以及文件末尾新增空行（除非设置 `-blank-at-eof`），遵守 `diff.color.whitespace` / `color.diff.whitespace` 与 `.gitattributes` `whitespace` / `-whitespace`。 |
| 反向 | `-R` | `--reverse` | 交换两侧，使新增变删除、删除变新增（即可撤销该变更的 patch）。 |
| 文本 | `-a` | `--text` | 把所有文件按文本处理：即便检测为二进制（任一侧含 NUL 字节，或非 UTF-8 内容）也输出内容 diff，抑制 “Binary files … differ” 行。Libra 的 diff 基于文本，故非 UTF-8 改动若经 lossy-UTF-8 转换后相同，仍显示 “Binary files … differ”。 |
| 二进制 patch | | `--binary` | 对二进制文件输出 `GIT binary patch`（两个方向的 base85 `literal` 块），而非 “Binary files … differ”，也覆盖 `--no-index --binary /dev/null <file>`；隐含 `--full-index`。该补丁有效且可 apply，但压缩字节与 Git 不完全一致（Libra 用不同的 zlib，且始终输出 `literal` 而非 Git 的 literal/delta 取小）。 |
| 完整 index | | `--full-index` | 在 patch 的 `index` 行显示完整 pre-image/post-image 对象 ID，也覆盖普通二进制 marker diff。 |
| 无路径前缀 | | `--no-prefix` | 不输出源/目标路径前缀（`a/` / `b/`），仓库模式与 `--no-index` 均生效。 |
| 源前缀 | | `--src-prefix=<PREFIX>` | 替换 patch 源前缀（含 `--no-index`）；CLI 值覆盖 `diff.srcPrefix`，如需尾随斜杠须自行包含。 |
| 目标前缀 | | `--dst-prefix=<PREFIX>` | 替换 patch 目标前缀（含 `--no-index`）；CLI 值覆盖 `diff.dstPrefix`，`-R` 会交换最终前缀对。 |
| 无索引比较 | | `--no-index` | 直接比较两条文件系统路径，不依赖索引或仓库。递归目录，支持顶层文件对目录同名子项配对、文件变目录拆解（先删除文件再新增目录子项）、双目录末尾 pathspec 过滤（`libra diff --no-index <dir-a> <dir-b> [--] <pathspec>...`；任一侧非目录带 pathspec 报 `LBR-CLI-002`）、任一侧 `/dev/null` 视作新建或删除（含 `--binary` 载荷）；在 patch 头、`--name-only`、`--stat`、`--no-prefix`/`--src-prefix`/`--dst-prefix` 与二进制摘要中保留各自真实源/目标路径；内容相同时退出 0，有差异时退出 1。传入两条位置路径时，无论是在仓库内（至少一条位于工作区外）还是在任意仓库外（包括向上仓库发现因 `GIT_CEILING_DIRECTORIES` 停止时），都会隐式进入 `--no-index` 比较（支持 `--quiet`、`--ignore-all-space` 与 `--ignore-space-at-eol`）；仓库外 0/1 参调用与 `--staged` 仍以退出码 `128` 失败，仓库内单条仓外路径仍报 `LBR-CLI-002`。 |
| 禁用外部 diff | | `--no-ext-diff` | 本次运行禁用外部 diff 驱动（`GIT_EXTERNAL_DIFF` 与 `diff.external`），强制使用内建引擎。 |
| 外部 diff | | `--ext-diff` | 允许外部 diff 驱动（环境变量 `GIT_EXTERNAL_DIFF` 优先于 `diff.external` 配置）按 Git 7 参数协议生成每个文件的 patch（配合 `--relative=<dir>` 时 `$1` 传入剥离前缀后的相对路径；配置后默认即启用，此 flag 为 `--no-ext-diff` 的显式反面）。 |
| 对移动行着色 | | `--color-moved[=<mode>]` | 在彩色输出中按 `color.diff.oldMoved`、`color.diff.oldMovedAlternative`、`color.diff.newMoved`、`color.diff.newMovedAlternative`（未配置时用 Git 默认色）高亮移动行。`plain` 对所有移动行着色；`zebra`（及 `default`/`blocks`/`dimmed-zebra`）遵守 Git 20 字母数字字符的块显著性阈值并对相邻移动块交替使用 `*Alternative` 颜色，可与 `--color-moved-ws=allow-indentation-change` 组合识别块级统一缩进变化。`--color-moved=no` / `--no-color-moved` 关闭。仅影响彩色输出（终端或 `--color=always`）。 |
| 移动行空白规则 | | `--color-moved-ws=<modes>` | 匹配移动行时使用的空白规则：`no`（清空此前模式）、`ignore-space-at-eol`、`ignore-space-change`、`ignore-all-space`、`allow-indentation-change`（在 `zebra` 下允许整个移动块统一增减缩进），逗号分隔且可重复；`no` 清空此前模式，且 `allow-indentation-change` 不能与 `ignore-*` 组合（否则 `LBR-CLI-002`）。 |
| 不对移动行着色 | | `--no-color-moved` | 不对移动行单独着色（默认行为；countermand 先前的 `--color-moved`）。 |
| 拆解完全重写 | `-B[<n>][/<m>]` | `--break-rewrites[=<n>][/<m>]` | 使用 Git 默认阈值（50% 拆解、60% 合并、400 字节下限）或显式 `-B<n>[/<m>]` 阈值（含二进制重写评分）将完全重写拆解为删除+新增：未配对的重写输出 `dissimilarity index N%`、`--summary` `rewrite <path> (<pct>%)` 行、`-B --raw` 工作树 OID 与完整增删 hunk；`-B -M` 允许拆解片段参与重命名/拷贝配对。 |
| 检测重命名 | `-M[<n>]` | `--find-renames[=<n>]` | 检测重命名：内容足够相似的 删除+新增 文件对会合并为一条重命名（`similarity index N%` / `rename from`/`rename to`，name-status/numstat/stat/summary 表面显示 `R<score>` / `old => new`，并在 `/` 边界提取公共前后缀，例如 `d/{ => f}/e` 与 `d/f/{ => f}/e`）。与 Git 一致，默认按 50% 阈值开启。裸 `-M` / `--find-renames` 使用 50% 且不会吞并其后的独立修订或数字 pathspec（如 `libra diff --numstat -M HEAD`、`libra diff -M HEAD~1 HEAD`、`libra diff -M 50`）；仅粘连的 `-M<n>` / `-M<n>%` 或 `--find-renames=<n>` 解析为显式阈值（裸整数与 Git 一样读作 `0.<digits>`，故 `-M5` 为 50%、`-M100%` 仅精确匹配）。精确阶段按 blob id 建索引；任一剩余侧超过 1000 个文件时保留精确**与已评分的唯一 basename** 重命名、仅跳过二次方穷举阶段并告警（见*重命名检测预算*）。相似度对真实内容与 Git 一致（分块哈希不同，故专门构造的哈希碰撞输入可能不同）；同时重命名多个文件时，所选的 old/new 配对可能与 Git 不同。`diff.renames=true|false|copies` 通过严格 local → global → system 级联生效；真值或未设置时使用 50%，`copies`/`copy` 退化为普通重命名检测（Libra 无 `-C`），`--no-renames`/`-M` 恒胜。无效值在进度或 diff 输出前以 `LBR-CLI-002` fail-closed；该 porcelain-only 配置被 `diff-tree`、`diff-index`、`diff-files` 忽略。 |
| 不检测重命名 | | `--no-renames` | 关闭重命名检测，覆盖默认行为、`diff.renames` 与先前的 `-M`/`--find-renames`。 |
| 重命名候选上限 | `-l <n>` | | 覆盖本次运行的 `diff.renameLimit` 配置（支持带可选 `k`/`m`/`g` 后缀的 Git 整数；`0` 与负数均表示不设上限；重复 `-l` 后者生效）。非整数值以 `LBR-CLI-002` fail-closed。当上限跳过穷举 inexact 阶段（保留 exact 与唯一 basename 配对）时，Libra 在 stderr 打印包含 `warning:` 与 `diff.renameLimit` 的告警（具体文案与 Git 的两行告警略有不同）。 |
| 输出排序文件 | `-O <orderfile>` | | 按 `<orderfile>` 中的逐行 glob 模式对差异文件列表排序（支持粘连 `-O<orderfile>` 与分写 `-O <orderfile>`；重复 `-O` 后者生效；未命中任何模式的文件按原顺序置于末尾）。空行与 `#` 注释行会被忽略，`\#` 转义字面 `#`，模式同时尝试完整路径与父目录前缀（`-O /dev/null` 清空排序）。支持 FIFO 排序文件与 combined diff 的 `-O` 排序（`DFP-11`）。文件缺失、不可读、超限或目录以 `LBR-IO-001` fail-closed。`diff.orderFile` 配置回退尚未实现。 |
| 旋转输出起点 | | `--rotate-to=<file>` | 将差异文件顺序旋转至仓库根相对路径 `<file>` 起始，此前文件移至末尾（在 `-O` 之后、`--relative` 之前生效）。适用于 `--name-only`、`--stat`、补丁等所有输出格式；与 `--skip-to` 互为最后出现者生效。当差异非空且 `<file>` 不在差异列表时以 `LBR-CLI-002` 拒绝（Git 退出 128 并输出 `fatal: No such path '<file>' in the diff`）。 |
| 跳过前导文件 | | `--skip-to=<file>` | 丢弃仓库根相对路径 `<file>` 之前的差异文件，仅从 `<file>` 起输出后续差异（在 `-O` 之后、`--relative` 之前生效，并同步更新 `--stat`/`--shortstat`/JSON 统计总数）。适用于 `--name-only`、`--stat`、补丁等所有输出格式；与 `--rotate-to` 互为最后出现者生效。当差异非空且 `<file>` 不在差异列表时以 `LBR-CLI-002` 拒绝（Git 退出 128 并输出 `fatal: No such path '<file>' in the diff`）。 |
| 相对路径 | | `--relative[=<path>]` | 将 diff 限定到某个目录并显示相对该目录的路径：带值时 `<path>` 相对当前目录解析，裸 `--relative` 用当前目录。该目录之外的文件被排除，显示路径剥离该前缀（`--stat`、JSON 以及传给 `GIT_EXTERNAL_DIFF` / `diff.external` 驱动的 `$1` 路径参数同样剥离该前缀）。 |
| 不用相对路径 | | `--no-relative` | 显示完整的仓库根相对路径。这是 Libra 的默认行为；为 Git 兼容而接受，并优先于 `--relative`（两者同时给出时关闭相对输出）。 |
| Indent 启发式 | | `--indent-heuristic` | 启用基于缩进评分的 hunk 边界微调（对齐 Git `--indent-heuristic`，可与 `--patience` 等算法组合）。Libra 默认关闭（与 Git 默认开启不同）；与 `--no-indent-heuristic` 互为最后出现者生效。 |
| 不用 indent 启发式 | | `--no-indent-heuristic` | 禁用 hunk 边界的 indent 启发式（Libra 默认行为）；与 `--indent-heuristic` 互为最后出现者生效。 |
| Textconv | | `--textconv` | 运行 textconv 过滤器使内容可读地 diff：文件的 `diff=<driver>` 属性来自 Git/Libra attributes 来源，指向一个配置了 `diff.<driver>.textconv` 命令的 driver 时，diff 前先用该命令转换两侧内容。与 Git 一致，`diff` 默认开启；此 flag 为 `--no-textconv` 的显式反面。生成的补丁用于阅读，不可 apply。textconv 命令失败为致命错误；`--check` 或 `GIT_EXTERNAL_DIFF` / `diff.external` 激活时不应用。 |
| 不用 textconv | | `--no-textconv` | diff 原始内容，跳过 textconv 过滤器（countermand 先前的 `--textconv`）。 |
| Exit code | | `--exit-code` | 仍打印 diff，但存在差异（含工作树或 `--staged`/`--cached` 中的未合并冲突条目）时退出码为 1（否则 0）。区别于 `--quiet`，不抑制 diff。与 `--check` 同时给出时两个状态码**相加**，见 `--check` 行。 |
| NUL 输出 | `-z` | `--null` | 对 `--raw`/`--name-only`/`--name-status`/`--numstat` 用 NUL 终止每条记录。raw 重命名与 name-status 字段拆为独立 NUL 字段；其他模式不受影响。 |
| JSON | | `--json` | 输出结构化 JSON。 |
| Quiet | | `--quiet` | 抑制 stdout；存在差异（含不同的 `--no-index`/仓外文件对，以及 `--staged`/`--cached` 下含未合并冲突条目的索引，即便带 `-w`）时退出码为 1，否则为 0。与 `--output` 组合时，文件仍会被写入。 |

### 工作区扫描进度

`libra diff` 背后的工作区扫描是快速的本地读取（普通树几十毫秒即可完成），因此没有启动进度噪音：`Scanning working tree ...`（扫描工作区）这一 stderr 提示仅在扫描实际运行超过 2 秒时出现（超大工作树），并在扫描完成时被擦除。默认 `--progress=auto` 下该提示还受 TTY 门控——stderr 重定向到文件或管道（CI 日志、`2>&1`）时永远不会收到该行，与 git 的输出约定一致。`--progress=json` 仍会立即发出 `diff_scan.start` NDJSON 事件供机器消费，`--progress=none` 抑制所有进度输出。该提示不会在 `--staged`、revision 对比或 `--quiet`/`--json`/`--machine` 运行中出现——它只描述未暂存的工作区扫描。

### 选项细节

**`--old` / `--new`**

比较两个特定提交。指定 `--new` 时也必须指定 `--old`：

```bash
# 比较两个提交
libra diff --old HEAD~3 --new HEAD

# 比较标签和 HEAD
libra diff --old v1.0 --new HEAD
```

**`--staged`**

显示已为下一次提交暂存的内容：

```bash
libra diff --staged
libra diff --staged src/
```

**`--algorithm`**

选择 Myers（默认）、Myers-minimal、Patience、Histogram 或 anchored Patience。`--anchored=<text>` 可重复：候选行必须同时存在于两侧、在两侧都唯一，并以任一给定文本开头。Anchored Patience 会尝试让每个顺序兼容的候选行保持为上下文，而不是删除/新增对。

其余后端选择器采用最后一个生效。与 Git 一致，命名 `--algorithm` 或 `--histogram` 只让已有 anchors 暂时休眠，之后的 `--anchored` 会重新启用保留列表；`--patience` 简写会显式清除更早的 anchors。`--minimal` 是独立质量请求，只在 Myers 激活时选择 Myers-minimal。

```bash
libra diff --algorithm patience
libra diff --minimal
libra diff --histogram
libra diff --anchored='fn ' --anchored='struct '
```

**`--output`**

将 diff 输出写入文件。适合保存 diff 以供评审：

```bash
libra diff --output changes.patch
libra diff --staged --output staged.diff
```

**摘要格式：**

```bash
# 仅文件名
libra diff --name-only

# 文件名和状态字母
libra diff --name-status
# Output: M	src/main.rs
#         A	src/new_file.rs

# 机器友好的数量
libra diff --numstat
# Output: 5	2	src/main.rs

# 可视条形图
libra diff --stat
# Output:  src/main.rs | 7 +++++--
```

**Pickaxe 过滤：**

```bash
# STRING 出现次数发生变化的文件
libra diff -S'old_api' --name-only

# 增删行匹配正则的文件
libra diff -G'unsafe\(' --name-status
```

`-S` / `-G` 可与 pathspec、`--diff-filter`、评审输出模式、JSON 和退出码检查组合。过滤发生在已配置 external diff 驱动执行之前，因此驱动只处理命中的 file pair。textconv 默认开启；`-S` 复用已转换的两侧内容，不会再次执行命令；传 `--no-textconv` 可搜索原始字节。在 AI 的 `run_libra_vcs` 中，除非同时提供 `--no-textconv --no-ext-diff`，pickaxe 仍需人工批准，因为这些配置过滤器可能执行 shell 命令。

## 常用命令

```bash
# 显示未暂存更改
libra diff

# 显示已暂存更改
libra diff --staged

# 比较两个提交
libra diff --old HEAD~1 --new HEAD

# 显示子目录的 diff 统计
libra diff --stat src/

# 输出 NUL-safe 的对象/mode 元数据，并筛选评审路径
libra diff --raw -z
libra diff --name-only --diff-filter=AM

# 按 literal/正则次数或增删行正则搜索 file pair
libra diff -S'old_api' --name-only
libra diff -S'foo[0-9]+' --pickaxe-regex --name-only
libra diff -G'handler_v[0-9]+' --name-status

# 显示完整 patch 对象 ID，并指定路径前缀
libra diff --full-index --src-prefix=old/ --dst-prefix=new/

# 使用不同的上下文行数（0，或多于默认的 3）
libra diff -U0
libra diff --unified=5 src/main.rs

# 忽略仅空白的变更（重新缩进不会显示）
libra diff -w

# 只忽略空白数量的变化（a  b == a b）
libra diff -b

# 忽略仅由空白行或匹配正则行构成的变更
libra diff --ignore-blank-lines
libra diff -I'^# ' -I'TODO'

# 将 diff 保存到文件
libra diff --output my.patch

# 面向代理的 JSON 输出
libra --json diff --staged
```

## 配置默认值

未提供 CLI 前缀覆盖时，patch 路径前缀按严格 local → global → system
级联读取。`diff.noPrefix=true` 移除两侧前缀；否则
`diff.mnemonicPrefix=true` 会按 index–worktree、commit–worktree、commit–index、
commit–commit 比较分别选择 `i/`/`w/`、`c/`/`w/`、`c/`/`i/`、`c/`/`c/`，`-R`
交换前缀顺序。两个布尔均未启用时，`diff.srcPrefix` 与 `diff.dstPrefix` 分别替换 `a/` 与 `b/`；值按
原样使用，如需斜杠应自行包含。优先级为 `noPrefix` → `mnemonicPrefix` → 自定义
前缀 → `a/`/`b/`。无效布尔或不可读的 local/global 配置在进度/输出前失败；
不可读或不支持的 system scope 按既有配置契约跳过。例外：schema 比当前
Libra 二进制更新的全局配置库会在一次性去重警告后被跳过而不失败（见
`LBR-CONFIG-001`）。前缀改写发生在
`--relative` 之后，作用于内建 rename/binary 与 `commit -v` patch，不改写外部
diff 驱动的 verbatim 输出。与 Git 一样，`commit -v` 始终使用内建 staged diff，
忽略 `diff.external`。`--src-prefix` 与 `--dst-prefix` 分别覆盖对应配置值；两者
同时给出时，不读取无关的前缀默认配置。`-R` 交换最终前缀对。

### 重命名检测预算

`diff.renameLimit`（与 Git 一致）限制二次 inexact 重命名扫描：当 rename 源
**或**目标数量超过该限制时，跳过穷举 inexact 扫描并发出警告，但闸门之前的
廉价阶段仍然生效——exact（blob id）重命名**以及**已评分的唯一 basename 配对
（两侧各只有一个 `foo.rs`，且相似度仍达到阈值时才配对）。取值为非负整数，
经严格 local → global → system 级联；`0` 表示“无 per-side
限制”；默认 1000。命令行 `-l <n>` 可单次覆盖 `diff.renameLimit`（`0` 与负数均表示
无上限，非整数以 `LBR-CLI-002` 拒绝；超限告警在 stderr 含 `warning:` 与
`diff.renameLimit`，具体措辞与 Git 略有不同）。`diff.renameComparisonBudget` 限制相似度比较总数，按次
计费并同时作用于唯一 basename 与穷举两个阶段：非负整数，`0` 表示“无上限”
（默认）。预算耗尽时正在执行的阶段停止，不再进行任何比较——已评分的配对
（exact 及届时已配对的唯一 basename 配对）保留，穷举阶段结果被整体丢弃
（部分结果顺序相关），并发出警告。注意区分：renameLimit 总是保留全部已评分
唯一 basename 配对；comparisonBudget 只保留耗尽前已评分的部分。两者在非法
（非整数/负数）设置时于任何 diff 输出前以 `LBR-CLI-002` fail-closed。

inexact 重命名所需的仓库 blob 内容读取与 `status` 共用 `ObjectReadBudget`
（单对象 2 MiB / 合计 64 MiB / 64 objects / 批次 5s）。卡住的对象存储读取会
通过回收 out-of-process I/O helper 取消；受影响候选被跳过，而不会挂起整个
重命名批次。

## 人类可读输出

支持的输出模式：

- 默认 unified diff（检测到终端时带 ANSI 颜色）
- `--raw`（mode/object/status 记录；任意路径名请配合 `-z`）
- `--name-only`
- `--name-status`
- `--numstat`
- `--stat`（二进制文件标记 `Bin`，未合并条目标记 `Unmerged`；可用 `--stat-count=<N>` 与 `--stat-name-width=<N>` 控制输出）
- `--compact-summary`（`--stat` 加 new/gone/可执行位/符号链接注记）
- `--shortstat`（只有 `--stat` 的汇总行，遵循 Git 零项规则且可与 `--dirstat` 组合）
- `-X[<param>,...]` / `--dirstat[=<param>,...]`（目录级变更分布，支持 `noncumulative` 低阈值子目录向上归并与粘连 `-X<param>`）
- `--summary`（精简的 create/delete/rename/mode-change 摘要；重命名默认检测、可显式关闭）
- `-s` / `--no-patch` 抑制 patch 主体（用于仅状态检查）
- `--diff-filter=<FILTER>` 将全部输出、JSON 与退出码判断限制到所选变更类型
- `-z` / `--null` 对 `--raw`/`--name-only`/`--name-status`/`--numstat` 用 NUL 终止记录（raw 重命名与 name-status 路径字段拆为独立 NUL 字段）
- `--check` 对新增行检测尾随空白、indent 中 space-before-tab、遗留冲突标记和 EOF 新增空行，输出 Git 兼容的 `<path>:<line>: <message>.` 与 `+<line>` 诊断，发现即退出码 2；与 `--exit-code` 同时给出时状态码相加（既有差异又有空白破坏为 `3`）
- `-R` / `--reverse` 交换两侧得到反向 diff（新增↔删除）
- `-a` / `--text` 把所有文件按文本处理：即便检测为二进制也输出内容 diff（抑制 “Binary files … differ”）；`--binary` 则对二进制文件输出 `GIT binary patch`
- `--no-ext-diff` 本次运行禁用外部 diff 驱动，强制内建引擎；`--ext-diff` 允许已配置的 `diff.external` 外部驱动生成 patch（按 Git GIT_EXTERNAL_DIFF 协议，仅 patch 输出模式；`--stat`/name/numstat/`-s`/`--check` 绕过）
- `--exit-code` 仍打印 diff，但存在差异时退出码为 `1`（与 `--check` 同时给出时两者相加）
- `--quiet` 抑制 stdout，并用退出码 `1` 表示存在差异

默认情况下，这些偏机器输出的 diff 模式只报告 tracked/index 与工作树之间的差异。未跟踪文件（包括未跟踪的 `.libraignore`）不会出现，也不会让 `--quiet` 或 `--exit-code` 失败。

未合并冲突路径在默认工作区 diff 中以 `diff --cc <path>` 头显示。

`--output <file>` 将人类可读输出写入文件。在 `--quiet` 模式下仍会写入文件，但存在差异仍返回退出码 `1`。在 `--json` 模式下，该标志会被忽略，输出始终发送到 stdout。

连接到终端时，输出会自动分页。

## 结构化输出（JSON）

```json
{
  "ok": true,
  "command": "diff",
  "data": {
    "old_ref": "index",
    "new_ref": "working tree",
    "files": [
      {
        "path": "tracked.txt",
        "status": "modified",
        "insertions": 1,
        "deletions": 0,
        "hunks": [
          {
            "old_start": 1,
            "old_lines": 1,
            "new_start": 1,
            "new_lines": 2,
            "lines": [" tracked", "+updated"]
          }
        ]
      }
    ],
    "total_insertions": 1,
    "total_deletions": 0,
    "files_changed": 1
  }
}
```

`status` 字段是 `added`、`deleted`、`modified` 或 `renamed` 之一。`renamed` 条目
（默认检测，可显式关闭；`-M`/`--find-renames` 用于设定阈值）额外带 `rename_from`（原路径；`path` 为新名）
与 `similarity`（相似度指数，整数百分比），例如：

```json
{
  "path": "src/new.txt",
  "status": "renamed",
  "rename_from": "src/old.txt",
  "similarity": 90,
  "insertions": 1,
  "deletions": 1,
  "hunks": [ /* ... */ ]
}
```

二进制文件（除非 `--text`）带 `binary` 为 `[old_size, new_size]` 字节数对，其 `insertions`/`deletions` 为 `0`、`hunks` 为空。

`old_ref` 和 `new_ref` 字段表示比较了什么（例如 `"index"`、`"working tree"`、`"HEAD"` 或提交引用）。

## 设计理由

### 位置修订参数与 `--old` / `--new`

Git 风格的位置修订已支持：`libra diff A`（A 对工作树）、`libra diff A B`（等价 `A..B`）、`libra diff A...B`（merge-base(A,B) 对 B）、`libra diff --staged A`（A 对索引）。歧义处理与 Git 一致：`--` 之后一律为路径；`--` 之前既是修订又是现存文件的记号报 `ambiguous argument` 错，两者皆非的记号报 `unknown revision or path not in the working tree`（glob pathspec 如 `*.c` 豁免）。这些错误退出 129（`LBR-CLI-002`/`LBR-CLI-003`，Libra 的 CLI 错误约定；Git 此处为 128）。超过两个修订被拒绝（Git ≥2.38 的 merge combined-diff 形态为 declined）。

Libra 专有的具名标志（`--old`、`--new`）仍是无歧义的编程形式——给出任一时，所有位置参数都保持 pathspec、完全不做修订解释。对以编程方式构造命令的 AI 代理尤其有价值：每种意图只有一种表达方式，无重名风险。

### 为什么 Myers 是默认算法？

Myers 既是 Git 默认算法，也是 Libra 底层内建 diff 在 post-pass 前实际使用的算法。把它作为公开默认值能让文档与真实行为一致，并避免无意义的第二次 diff。Patience 适合代码块重排，Histogram 在重复文件中偏好低频锚点，Anchored 则允许调用方指定应保持为稳定边界的唯一行前缀。Libra 的 Myers 无 deadline 且求最短编辑脚本，因此 `--minimal`/`myersMinimal` 有意与普通 Myers 输出一致，而不是静默近似。

### `--cached` 别名

`--cached` 已作为 Git 兼容的可见别名被接受，等价于规范拼写 `--staged`（与 `libra status`、`libra restore --staged` 的术语一致）。

### 为什么 `--new` 要求 `--old`？

允许只有 `--new` 而没有 `--old` 会产生模糊比较（new 与什么比较？）。当指定 `--new` 时要求 `--old`，让比较显式且可预测。对于与 HEAD 比较的常见场景，请使用 `--staged`。

### `--word-diff` 与 `--color-words`

`--word-diff[=<mode>]` 支持 `plain`（默认）、`color`、`porcelain`、`none`。默认按空白分词；`--word-diff-regex=<regex>` 改为把每个非重叠 Rust regex 匹配当作词，未选 mode 时隐含 plain，匹配间文本不参与比较但新侧分隔符仍显示。`--color-words[=<regex>]` 组合 color mode 与可选 tokenizer，并在自动颜色策略下对重定向 stdout 仍启用单词颜色；显式全局 `--color=never` 优先。两种 regex 同时给出时，显式 `--word-diff-regex` 优先。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|-----------|-------|-----|----|
| 未暂存更改 | `diff`（默认） | `diff`（默认） | `jj diff`（显示所有未提交更改） |
| 已暂存更改 | `--staged` | `--staged` / `--cached` | N/A（无暂存区） |
| 两个提交 | `--old <A> --new <B>` | `<A> <B>` 或 `<A>..<B>` | `--from <A> --to <B>` |
| Pathspec 过滤 | `<pathspec>...` | `-- <pathspec>...` | `<paths>...` |
| 算法 | `--algorithm=<myers|myersMinimal|patience|histogram>` 加 `--minimal`/`--patience`/`--histogram`/可重复 `--anchored=<text>` | `--diff-algorithm`（patience/histogram/myers/minimal）及包括 `--anchored` 的简写 | N/A（使用内部算法） |
| 输出到文件 | `--output <file>` | `--output <file>` | N/A（使用 shell redirect） |
| 仅名称 | `--name-only` | `--name-only` | `--name-only` |
| 名称和状态 | `--name-status` | `--name-status` | N/A |
| 数字统计 | `--numstat` | `--numstat` | `--stat`（组合） |
| Stat 摘要 | `--stat`（`Bin`、`Unmerged`、`--stat-count=<N>`、`--stat-name-width=<N>`） | `--stat`、`--stat-count`、`--stat-name-width` | `--stat` |
| 短统计 | `--shortstat`（Git 零项规则；可与 `--dirstat` 组合） | `--shortstat` | N/A |
| 目录统计 | `-X[<param>,...]` / `--dirstat[=<param>,...]` / `--dirstat-by-file[=<param>,...]` / `--cumulative`（重复选项从左到右累加 `changes`/`lines`/`files`、`noncumulative`/`cumulative`，支持 `-M` 与 `-C -C`） | `-X` / `--dirstat` / `--dirstat-by-file` / `--cumulative` | N/A |
| Summary | `--summary` | `--summary` | `--summary` |
| Raw 元数据 | `--raw`（支持 `-z`） | `--raw`（支持 `-z`） | N/A |
| 变更过滤 | `--diff-filter=<FILTER>` | `--diff-filter=<FILTER>` | N/A |
| 字符串 pickaxe | `-S <STRING>`（可配 `--pickaxe-regex`） | `-S <STRING>`（`--pickaxe-regex`） | N/A |
| 正则 pickaxe | `-G <REGEX>`（Rust regex 方言） | `-G <REGEX>` | N/A |
| 紧凑 stat | `--compact-summary` | `--compact-summary` | N/A |
| 完整 patch ID | `--full-index`（`--binary` 隐含） | `--full-index` | N/A |
| Patch 前缀 | `--src-prefix` / `--dst-prefix` | `--src-prefix` / `--dst-prefix` | N/A |
| 抑制 patch | `-s` / `--no-patch` | `-s` / `--no-patch` | N/A |
| 退出码 | `--exit-code` | `--exit-code` | N/A |
| NUL 终止输出 | `-z` / `--null`（raw/name/numstat） | `-z` | N/A |
| 空白检查 | `--check` 与 `--ws-error-highlight`（`trailing-space`、`space-before-tab`、`indent-with-non-tab`、`tab-in-indent`、`incomplete-line`/`-incomplete-line` 输出 `<path>:<line>: no newline at the end of file.`、`cr-at-eol`、`blank-at-eof`、冲突标记；`tab-in-indent` 与 `indent-with-non-tab` 冲突退出 128） | `--check` / `core.whitespace` | N/A |
| 反向 diff | `-R` / `--reverse` | `-R` | N/A |
| 按文本处理 | `-a` / `--text`（强制二进制文件按内容 diff） | `-a` / `--text` | N/A |
| Word diff | `--word-diff[=<mode>]` / `--word-diff-regex=<regex>` / `--color-words[=<regex>]`（Rust regex） | `--word-diff` / `--word-diff-regex` / `--color-words` | N/A |
| Binary diff（二进制 patch） | `--binary`（有效可 apply；压缩字节与 Git 不同） | `--binary` | N/A |
| 上下文行数 | `-U<n>` / `--unified=<n>`（默认 3） | `-U<n>` / `--unified=<n>` | `--context <n>` |
| 忽略空白 | `-w` / `--ignore-all-space` | `-w` / `--ignore-all-space` | N/A |
| 忽略空白数量 | `-b` / `--ignore-space-change` | `-b` / `--ignore-space-change` | N/A |
| 忽略行尾空白 | `--ignore-space-at-eol` | `--ignore-space-at-eol` | N/A |
| 忽略行尾回车 | `--ignore-cr-at-eol` | `--ignore-cr-at-eol` | N/A |
| 忽略空白行 | `--ignore-blank-lines` | `--ignore-blank-lines` | N/A |
| 忽略匹配行 | `-I <REGEX>` / `--ignore-matching-lines=<REGEX>`（可重复；Rust regex 方言） | `-I <REGEX>` / `--ignore-matching-lines=<REGEX>` | N/A |
| 颜色 | 自动（终端检测） | `--color` / `--no-color` | `--color` / `--no-color` |
| 禁用外部 diff | `--no-ext-diff`（禁用已配置的 `diff.external` 驱动，强制内建引擎） | `--no-ext-diff` | N/A |
| 外部 diff 工具 | `diff.external` + `--ext-diff` / `--no-ext-diff`（GIT_EXTERNAL_DIFF 协议；仅 patch 输出） | `diff.external` + `--ext-diff` / `--no-ext-diff` | `--tool <name>` |
| Quiet（仅退出码） | `--quiet` | `--quiet` | N/A |
| JSON 输出 | `--json` | 不支持 | N/A |
| 拆解完全重写 | `-B[<n>][/<m>]` / `--break-rewrites[=<n>][/<m>]`（二进制重写评分、`--summary` rewrite 行、`-B --raw` 工作树 OID） | `-B[<n>][/<m>]` / `--break-rewrites[=<n>][/<m>]` | N/A |
| Rename 检测 | `-M[<n>]` / `--find-renames[=<n>]` 加 `-l <n>` 与 `diff.renames` / `diff.renameLimit`（默认 true；裸 `-M`/`--find-renames` 不吞后续修订/pathspec；`=>` 花括号压缩在 `/` 处提取公共前后缀；`-w`/`-b`/`--ignore-space-at-eol` 下仅空白差异重命名保留 `index` 行） | `-M` / `--find-renames`、`-l <n>`、`diff.renames` 默认 true | 自动 |
| 输出排序 | `-O <orderfile>`（含 FIFO 与 combined diff `-O`）、`--rotate-to=<file>`、`--skip-to=<file>`（`diff.orderFile` 暂未实现；rotate/skip 目标缺失返回 `LBR-CLI-002`） | `-O <orderfile>`、`diff.orderFile`、`--rotate-to=<file>`、`--skip-to=<file>` | N/A |
| 移动行着色 | `--color-moved[=<mode>]` / `--no-color-moved`（`blocks`/`dimmed-zebra`/`zebra`/`plain`、`diff.colorMoved`、`MIN_ALNUM_COUNT=20` 回退，在 `diff`/`log`/`show` 统一） | `--color-moved[=<mode>]` | N/A |
| Textconv | `--textconv` / `--no-textconv`（默认开启；Git/Libra attributes 的 `diff=<driver>` + `diff.<driver>.textconv`） | `--textconv` / `--no-textconv` | N/A |
| Copy 检测 | `-C[<n>]` / `--find-copies[=<n>]`、`-C -C` / `--find-copies-harder` 与 `diff.renames=copies\|copy`（`-l <n>` / `diff.renameLimit` 对 `-C -C` 降级为仅修改源或跳过穷举并输出 Git 警告）；路径按 `core.quotePath`（默认 `true`）执行 Git C 风格引号转义 | `-C` / `--find-copies` / `--find-copies-harder` | N/A |
| Three-dot diff | `<A>...<B>`（从 merge base 起） | `<A>...<B>`（merge base） | N/A |

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 仓库外部 | `LBR-REPO-001` | 128 |
| 无效修订 | `LBR-CLI-003` | 129 |
| 无效 `-G`、`-S --pickaxe-regex` 或 `-I` 正则表达式 | `LBR-CLI-002` | 129 |
| 无法读取索引或对象存储 | `LBR-REPO-002` | 128 |
| 无法读取文件 | `LBR-IO-001` | 128 |
| 无法写入输出文件 | `LBR-IO-002` | 128 |
| 已识别但未实现的选项（`--cc` 非 3+ 修订 raw 形态） | `LBR-UNSUPPORTED-001` | 128 |

## Wave AD 补充说明（`DFP-04`、`DFP-07`、`DFP-11`、`DFP-15`、`DFP-23`、`PLM-05`）

- `-B<n>[/<m>]` / `--break-rewrites[=<n>][/<m>]` 支持显式重写阈值、二进制重写评分、`--summary` `rewrite` 行与 `-B --raw` 工作树 OID（`DFP-04`）。
- 多树 `--cc --raw` 支持 4 树与 40 树比较（`t4038#7-#9`），并新增 `--combined-all-paths` 与 [`libra mktree`](mktree.md) 命令（`DFP-07`）。
- `-O <orderfile>` 支持 FIFO 排序文件并覆盖 combined diff（`DFP-11`）。
- `--color-moved` 支持 `blocks`/`dimmed-zebra`/`zebra`/`plain`、`diff.colorMoved` 配置与 `MIN_ALNUM_COUNT=20` 回退语义，并在 `diff`/`log`/`show` 三处统一（`DFP-15`）。
- `GIT_EXTERNAL_DIFF` 在工作树比较时直接传递实时工作树路径，完整处理类型变更并遵守 `--output`（`DFP-23`）。
- 工作树 `diff` 遵守 `CE_VALID`（`update-index --assume-unchanged`）索引标记（`PLM-05`）。
## Wave AE 补充说明（`DFP-02`、`DFP-28`、`GIC-11`）

- 显式暴露 `-p` / `--patch` 选项（`DFP-02`）。
- 在仅输出 `--stat` 的模式下跳过 `textconv` 过滤器调用（`t4030#18` / `TC-1173`；`GIC-11`）。
- 支持按驱动读取 `diff.<driver>.xfuncname` 与 `diff.<driver>.funcname` 块头函数名匹配规则（`DFP-28`）。
## Wave AF 补充说明（`LSD-22`、`LSD-25`、`LSD-26`）

- 新增 `--line-prefix`、`--output-indicator-new`/`old`/`context` 与 `--no-color-moved-ws`（`DEFER-DIFF-14`）。
- 全模式按文件对齐 `--diff-filter`（含根提交、连字符值与 exit-`129` 未知类别诊断）。

## Wave AG 补充说明（`PLM-09`、`GIC-09`）

- **词级差异与移动着色对齐（`PLM-09` / `#839`）**：将 `--word-diff=plain --color=always` 的界定符（`[-...-]`、`{+...+}`）与 ANSI 颜色解耦，按文件 `.gitattributes` `diff.<driver>.wordRegex` > `diff.wordRegex` > 默认正则解析词边界（`TC-1309`/`TC-1310`），为 `--histogram` 实现 xdiff 偏移/合并分组压缩与重算（`t4074`），并支持 `ColorMovedMode::Plain`（`TC-1193`）。
- **全局属性源与裸仓双修订差异（`GIC-09` / `#801`）**：遵守全局 `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE`（含有界 tag 解包）与裸仓 `<storage>/info/attributes`，并支持裸仓 `libra diff <rev1> <rev2>`。

## Wave AH 补充说明（`GIC-02`、`GIC-14`）

- **`diff.indentHeuristic` 与 `core.quotePath`（`GIC-02` / `#557`）**：`diff.indentHeuristic` 默认 `true`（支持配置/`-c` 与 `--[no-]indent-heuristic` 覆盖，`TC-1270..1282`），diff 与 stat 格式化全面遵循级联 `core.quotePath`（`TC-1164`）。
- **裸仓库调用边界（`GIC-14` / `#944`）**：全局 `--bare` 下修订对修订 `diff` 保持可用，工作树 `diff` 在无工作树时 fail-closed 拒绝。
