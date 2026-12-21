# `libra grep`

在已跟踪文件中搜索模式。

## 概要

```
libra grep [OPTIONS] [-e] <PATTERN> [<rev>...] [[--] <path>...]
libra grep -e <pattern> [-e <pattern>...] [<rev>...] [[--] <path>...]
libra grep -f <file> [<rev>...] [[--] <path>...]
```

## 说明

`libra grep` 在已跟踪文件中搜索文本模式。默认搜索工作树，也可以搜索索引（`--cached`），或通过位置 `<rev>`（Git 写法，带 `<rev>:` 前缀）或 `--tree <revision>`（Libra 扩展，无前缀）搜索历史修订。除非指定 `--fixed-strings`，否则模式按正则表达式解释。

### 位置参数

只要给出了任何有效模式记号（`-e` 值、`-f` 文件中的非空行，或除单独 `--or` 外的布尔运算符），所有位置参数都按修订或路径分类——额外模式请改用 `-e` 传入。否则第一个位置参数是模式（前导 `--` 结束选项解析并将下一个参数作为模式）。

`--` 之前的参数按 Git 规则从左到右解析为修订（提交、自动剥离的附注 tag、树对象、`<rev>:<path>` 树与 blob）：
- 给出 `--` 时，`--` 前每个参数都必须解析为修订（否则报 `unable to resolve revision: <arg>`），`--` 后参数为 pathspec 且不校验存在性。
- 未给 `--` 时，同时可解析为修订且在工作树中存在的参数报 `ambiguous argument '<arg>': both revision and filename`（请用 `--` 分隔）；首个非修订参数起进入路径段，未分隔的路径须存在或具有未转义通配符/长魔法，否则首个路径报 `ambiguous argument '<arg>': unknown revision or path not in the working tree.`，后续路径（或 `--no-index`/`--untracked` 下任意路径）报 `<arg>: no such path in the working tree.`（`--no-index`/`--untracked` 下按 Git `verify_filename` 以退出码 `128` 拒绝）。
- 位置修订不能与 `--cached`（`both --cached and trees are given`）、`--tree`（`--tree cannot be used with revision arguments`）或 `--no-index`/`--untracked`（`--no-index or --untracked cannot be used with revs`，退出码 `128`；`--no-index`/`--untracked` 下 `--` 之前出现任何位置参数均直接拒绝）同用。表达式选项（`-e`/`--regexp`/`-f`/`--file`）须出现在位置参数之前。
- 在 `--no-index` 模式下，所有 pathspec 必须位于搜索目录树边界内（仓库内为工作树根，仓库外为当前工作目录）；`..`、`../tig` 等越界路径以 `'<path>' is outside the directory tree`（`LBR-CLI-002`，退出码 `128`，零 stdout）拒绝。目录遍历固定目录描述符（`beneath`），绝不跟随符号链接（symbolic link），打开前跳过 FIFO/套接字/设备不阻塞，并以 512 KiB 上限有界读取常规文件（Windows 运行时并发 junction 替换见 `DEFER-GR-02`，类型预检与打开之间的残余窗口说明见 `DEFER-GR-04`）。
- 在工作树模式下，索引中存在但已从磁盘删除的已跟踪文件（`NotFound`）静默跳过，不再向 stderr 打印 `failed to stat` 告警，JSON `warnings` 保持为空数组；非 `NotFound` 读取错误（如权限拒绝）仍输出含路径的告警。
- 人读输出按 `core.quotePath`（默认 `true`）对含特殊字符（如双引号或控制字符）的文件名执行 Git C-quoting 转义（`<rev>:` 前缀留在引号外）；`-z`/`--null` 输出原始未转义路径并以 NUL 分隔。

可以通过多个 `-e` 标志提供多个模式，或通过 `-f` 从文件读取。存在多个活动模式时，只要某个文件至少有一行匹配任一模式，该文件即匹配（OR 语义）。使用 `--all-match` 时，只有每个模式都至少在该文件中匹配一次，文件才会被包含（模式之间的 AND 语义，不是行之间的 AND）。

输出可通过标志调整为只显示文件名（`-l`、`-L`）、每文件匹配数量（`-c`）、行号（`-n`）、字节偏移（`-b`）或反向匹配（`-v`）。命令支持 pathspec 过滤，以将搜索限制到特定文件或目录。仓库内搜索使用共享 pathspec 引擎，支持 `:(top)`、`:(exclude)`、`:(icase)`、`:(literal)`、`:(glob)` magic；子目录中使用 `:(icase)` 时保持当前目录（cwd）字面前缀，仅对 pathspec 本体折叠大小写（`--max-depth` 深度根计算亦同）。

从子目录执行且未给显式 pathspec 时，仓库模式搜索（默认、`--cached`、`--untracked` 或 `--tree`）限定到当前目录，人读输出路径相对当前目录（当前目录之上的文件带 `../` 前缀）——与 Git 一致。从仓库根执行行为不变。`--full-name` 恢复工作树根相对路径；JSON 输出的 `path` 始终为工作树根相对。显式 pathspec `:/` 可从任意目录恢复整树搜索。

当 stdout 是终端时，输出会通过分页器发送。在 JSON 模式下，会输出适合程序消费的结构化结果。

当 stdout 被管道连接且下游命令提前退出时，`libra grep` 会静默正常结束，不打印 panic/backtrace 或 `Broken pipe` 诊断。

退出码遵循 Git 的 grep 合同：有匹配时退出 0；没有选中匹配时退出 1，且不打印错误诊断；grep 命令错误（例如无效正则、缺失 pattern 文件或无效 `--tree` 修订）退出 2；对齐 Git 的 128 拒绝路径（`-O` 非工作树、`--no-index`/`--untracked` 修订/缺失/越界路径、布尔模式表达式语法错误以及无效 `color.grep.<slot>` 值）退出 128。仓库模式在 Libra 仓库外运行等仓库预检错误仍使用标准 Libra fatal 退出码。

## 模式表达式

`-e`、`-f`（按顺序展开每个非空行）与位置模式（按 `\n` 拆分为有序原子并保留空片段）可与 `--and`、`--or`、`--not` 和括号 `(` `)` 组成 Git 兼容的模式表达式：

- **优先级：** `--not`（可重复，如 `--not --not`）> `--and` > `--or`。相邻模式之间为隐式 `--or`；开头或结尾的 `--or` 被忽略；仅给 `--or` 而无其它有效记号时，第一个位置参数仍作模式。
- **整式取反（`-v`）：** 对整个表达式的求值结果取反。
- **文件级 `--all-match`：** 沿顶层右结合 OR 树的右脊收集要求，每项须在文件中至少有一行命中才输出该文件命中行；位于左侧的括号组算一项，而唯一或最右侧的括号组会展开到右脊（与 Git 一致）。
- **语法错误：** 下列 7 类错误均在搜索前以 `LBR-CLI-002`、退出码 `128`（与 Git 2.56.0 一致）拒绝并零输出：`--and not preceded by pattern expression`、`--and not followed by pattern expression`、`--not not followed by pattern expression`、`--not followed by non pattern expression`、`unmatched ( for expression group`、`incomplete pattern expression group: )`、`option '<op>' must come before non-option arguments`。

## 选项

| 标志 | 短选项 | 长选项 | 说明 |
|------|-------|------|-------------|
| Pattern | | 位置参数 | 要搜索的模式。除非指定 `-e` 或 `-f`，否则必需。 |
| Regexp | `-e` | `--regexp <PATTERN>` | 添加要搜索的模式。可多次指定。 |
| Pattern file | `-f` | `--file <FILE>` | 从文件读取模式，每行一个。可多次指定。 |
| All match | | `--all-match` | 要求顶层右结合 OR 树右脊上的每一项都至少在文件中匹配一次，该文件才会被包含。 |
| And | | `--and` | 以逻辑 AND 连接前后模式表达式（优先级高于 `--or`；可重复）。 |
| Or | | `--or` | 以逻辑 OR 连接模式表达式（相邻模式默认即隐式 `--or`；可重复；开头/结尾被忽略）。 |
| Not | | `--not` | 对紧随其后的模式表达式取反（可重复，如 `--not --not`、`--not ( ... )`）。 |
| 左括号分组 | | `(` | 开启括号分组（须位于位置参数之前）。 |
| 右括号分组 | | `)` | 结束括号分组（须位于位置参数之前）。 |
| 显示函数 | `-p` | `--show-function` | 在每个匹配行前输出最近的函数头，格式 `<path>=<header>`。 |
| 函数上下文 | `-W` | `--function-context` | 输出匹配所在函数的完整范围（函数头 `=`、非匹配行 `-`、匹配行 `:`）。 |
| 数字上下文 | `-<n>` | | 等价于 `-C <n>`（`-1`..`-9`），后出现的上下文标志生效。 |
| Fixed string | `-F` | `--fixed-strings` | 将模式视为字面字符串，而不是正则表达式；与 `-E`/`-G`/`-P` 互覆盖（后出现者生效）。 |
| Basic regexp | `-G` | `--basic-regexp` | 使用 POSIX 基本正则表达式（BRE：`+`、`?`、`|`、`(`、`)` 未转义时为字面字符；方括号表达式如 `[\d]`、`[\w]` 按 POSIX 把 `\` 视为字面反斜杠）；与 `-E`/`-F`/`-P` 互覆盖（后出现者生效），亦可通过 `grep.patternType=basic` 配置。 |
| Extended regexp | `-E` | `--extended-regexp` | 使用 POSIX 扩展正则表达式（ERE；`grep.patternType` 与 `grep.extendedRegexp` 未配置时的 Libra 默认方言；方括号表达式如 `[\d]`、`[\w]` 按 POSIX 把 `\` 视为字面反斜杠）；与 `-F`/`-G`/`-P` 互覆盖（后出现者生效）。 |
| Perl regexp | `-P` | `--perl-regexp` | 经 `fancy-regex` 使用 Perl 兼容正则（支持环视、反向引用及 PCRE 字符类如 `[\d]`）；与 `-E`/`-F`/`-G` 互覆盖（后出现者生效）。 |
| 不显示文件名 | `-h` | `--no-filename` | 隐藏匹配行与 `--count` 输出中的文件名（及 `<rev>:`）前缀；与 `-H`/`--with-filename` 互覆盖（后出现者生效）；不影响 `--heading` 标题行。查看帮助请使用 `--help`（`-h` 已绑定至 `--no-filename`）。 |
| 显示文件名 | `-H` | `--with-filename` | 显示每个匹配的文件名前缀（默认）；与 `-h`/`--no-filename` 互覆盖（后出现者生效）。 |
| 文本模式（二进制） | `-a` | `--text` | 将二进制文件当作文本搜索，而不是输出 `Binary file <path> matches`。与 `-I` 互覆盖（后出现者生效）。 |
| 忽略二进制 | `-I` | | 静默地将二进制文件视为不匹配（不输出 stderr 告警）。与 `-a`/`--text` 互覆盖（后出现者生效）。 |
| Ignore case | `-i` | `--ignore-case` | 执行大小写不敏感匹配。 |
| Count | `-c` | `--count` | 只显示每个文件的匹配行数。 |
| Files with matches | `-l` | `--files-with-matches` | 只显示包含匹配的文件名。 |
| Files without matches | `-L` | `--files-without-matches` | 只显示不包含匹配的文件名。 |
| Line number | `-n` | `--line-number` / `--no-line-number` | 为匹配行加上 1-based 行号前缀，或显式抑制行号。正负开关覆盖 `grep.linenumber`，彼此之间后出现者生效。 |
| Word regexp | `-w` | `--word-regexp` | 仅匹配模式构成完整单词的行（由单词边界包围）。 |
| Invert match | `-v` | `--invert-match` | 选择不匹配的行，而不是匹配行。 |
| Byte offset | `-b` | `--byte-offset` | 显示每行第一个匹配的 0-based 字节偏移（保持各原子命中起点最小值规则，与 `--column` 独立）。 |
| Column | | `--column` | 按 Git 规则输出 1-based 字节列号：偶数层 `--not` 下的原子命中计入正列（普通选中行及命中偶数层原子的后文上下文行使用），奇数层 `--not` 下的原子命中计入反列（`-v` 选中行使用），无命中时输出 `1`；前文上下文、函数头、`-c`/`-l`/`-L` 不输出列号；`-o` 输出每个命中片段的实际 1-based 起点列号（按最左、同起点最长、非重叠且遇零宽命中即止的规则选取；以钉住的上游测试树为准，不同于 Git 2.54 对同行后续 `-o` 命中少算 1 的行为）。 |
| Max count | `-m` | `--max-count <NUM>` | 每个文件最多匹配 NUM 行（`0` 不匹配并退出 1）。负值（如 `--max-count -1`、`--max-count=-1`、`-m -1`）表示不限制。达到上限后，最后一个命中行的 `-A`/`-C` 后文上下文仍会输出，落在该后文上下文窗口内的后续命中行按上下文行（`-`）输出。 |
| Only matching | `-o` | `--only-matching` | 只打印行中匹配的部分，每个匹配一行（上下文行被抑制）。 |
| Pathspec | | 尾随位置参数 | 将搜索限制到匹配给定路径的文件。 |
| Tree | | `--tree <REVISION>` | 在指定提交树中搜索，不加 `<rev>:` 前缀（Libra 扩展；与位置 `<rev>` 互斥）。 |
| Recurse submodules | | `--recurse-submodules` / `--no-recurse-submodules` | 互覆盖开关（后出现者生效）。未启用 `--recurse-submodules` 时，所有仓库模式（工作树、`--cached`、位置 `<rev>`、`--tree`）均静默跳过 gitlink（`160000`）条目。启用 `--recurse-submodules` 时，Libra 在工作树、`--cached`、位置 `<rev>` 与 `--tree <rev>` 模式下递归搜索已检出的 `.libra`（SQLite/Redb）与 `.git` 子模块（对 `.git` 子模块使用有界静默 Git 索引 v2/v3/v4 解析器，强制拒绝符号链接/环路并设递归深度上限，透传模式类型参数，并对 `SKIP_WORKTREE` 条目回退索引 blob）；未检出的 gitlink 照常跳过；与 `--untracked` 互斥（`--untracked not supported with --recurse-submodules`，`LBR-CLI-002`，退出码 2；Git 为 128）；`--no-index` 下忽略该标志。 |
| Cached | | `--cached` | 在索引（暂存区）中搜索，而不是工作树。排除 intent-to-add（`libra add -N`）占位条目（与 Git 一致；普通工作树与 `--untracked` 搜索仍读取其磁盘内容；被 ignore 的 intent-to-add 条目在 `--untracked` 下仍参与搜索）。不能与位置 `<rev>` 同用。 |
| Untracked | | `--untracked` | 除已跟踪文件外，还搜索工作树中未跟踪、非忽略的文件。加 `--no-exclude-standard` 时也包含被忽略的文件。不能与 `--cached`、`--tree` 或位置 `<rev>` 同用。 |
| No index | | `--no-index` | 直接搜索文件系统（给定 pathspec 或当前目录），不使用仓库或索引。路径按 pathspec 解析（支持通配符与 `:(literal)`/`:(top)`/`:(icase)`/`:(exclude)` 等魔法；重叠根只搜索一次；`--` 后缺失的字面路径按无匹配处理）。可在仓库外使用，递归遍历每个文件（包括被忽略的，跳过 `.git`/`.libra`），显示相对当前目录的路径。加 `--exclude-standard` 时套用标准忽略规则（见下）。不能与 `--cached`、`--untracked`、`--tree` 或位置 `<rev>` 同用。 |
| Full name | | `--full-name` | 显示相对仓库根的路径而不是相对当前目录。仓库模式搜索默认显示相对当前目录的路径；此 flag 恢复工作树根相对形式。`--no-index` 不受影响。 |
| Exclude standard | | `--exclude-standard` / `--no-exclude-standard` | 选择文件系统搜索是否套用标准忽略规则（`.gitignore`/`.libraignore`、`info/exclude`、`core.excludesFile`）。仅对 `--no-index`（默认**包含**被忽略文件，`--exclude-standard` 时排除）或 `--untracked`（默认**排除**被忽略文件，`--no-exclude-standard` 时包含）有意义。对已跟踪内容（默认 / `--cached` / `--tree`）使用任一 flag 是用法错误：`--[no-]exclude-standard cannot be used for tracked contents`（退出码 2；Git 为 128，登记为有意差异）。两个 flag 互覆盖，后出现者生效（Git 语义）。 |
| Max depth | | `--max-depth <DEPTH>` / `--recursive` / `--no-recursive` | 每个 pathspec 下最多下降 DEPTH 层目录（`--recursive` 等价 `--max-depth -1`，`--no-recursive` 等价 `--max-depth 0`；三者按出现顺序最后者生效）。直接位于 pathspec 目录内的文件深度为 0；负值表示无限制。含活动通配符的正向 pathspec 对自身匹配的文件不受 `--max-depth` 限制，而字面 pathspec（含 `:(literal)` 与 `--literal-pathspecs`）及排除项仍受深度限制。未给 pathspec 时从当前目录度量深度（无 pathspec 的仓库模式搜索限定到当前目录；传 `:/` 可搜索整个工作树）。 |
| Open files in pager | `-O[<cmd>]` | `--open-files-in-pager[=<cmd>]` | 在分页器中打开命中文件而不在 stdout 打印匹配行（仅支持工作树与 `--no-index`）。短选项 `-O<cmd>` 仅接受紧贴值，长选项 `--open-files-in-pager=<cmd>` 需用 `=`；裸 `-O` 或 `--open-files-in-pager` 不会吞掉后续参数。默认分页器优先级遵循 Git：`-O<cmd>` / `--open-files-in-pager=<cmd>` > `GIT_PAGER` > `core.pager` > `PAGER` > `less`（`LIBRA_PAGER` 仅控制普通输出分页策略，不参与 `-O` 选择）。Unix 下以 `/bin/sh -c '<pager> "$@"'` 执行分页器命令，使命令中的参数与重定向生效，同时每个命中路径作为独立位置参数逐字传入（不拆分、不展开、不执行）。无匹配时退出 `1` 且不启动分页器。与 `--cached`、位置 `<rev>` 或 `--tree` 同用时，在搜索和启动分页器前即以 `--open-files-in-pager only works on the worktree` 拒绝（`LBR-CLI-002`，退出码 `128`）。已知差异（`DEFER-GR-03`）：`less`/`vi` 的 `+/<pattern>` 跳转参数与 `-i` 时的 `-I`、pager 为 `cat`/空串退化为普通输出以及 `-O=<cmd>` 的前导 `=` 尚未复刻。 |

### 选项细节

**位置 `<pattern>`**

主要搜索模式。默认解释为正则表达式：

```bash
$ libra grep "fn\s+execute"
src/command/merge.rs:pub async fn execute(args: MergeArgs) {
src/command/rebase.rs:pub async fn execute(args: RebaseArgs) {
```

**`-e` / `--regexp`**

添加额外模式。与 `--all-match` 组合时，所有模式都必须在文件中匹配：

```bash
# 查找同时包含 "TODO" 和 "FIXME" 的文件
$ libra grep -e "TODO" -e "FIXME" --all-match
```

**`-f` / `--file`**

从文件读取模式，每行一个：

```bash
$ libra grep -f patterns.txt
```

**`-F` / `--fixed-strings`**

将模式视为字面字符串。适合搜索包含正则元字符的字符串：

```bash
$ libra grep -F "Vec<String>"
```

**`-i` / `--ignore-case`**

大小写不敏感匹配：

```bash
$ libra grep -i "error"
```

**`-c` / `--count`**

显示匹配数量而不是匹配行：

```bash
$ libra grep -c "TODO"
src/main.rs:2
src/lib.rs:5
```

**`-l` / `--files-with-matches`**

只显示有匹配的文件名：

```bash
$ libra grep -l "TODO"
src/main.rs
src/lib.rs
```

**`-L` / `--files-without-matches`**

只显示无匹配的文件名：

```bash
$ libra grep -L "TODO"
src/utils.rs
```

**`-n` / `--line-number`**

显示行号：

```bash
$ libra grep -n "TODO"
src/main.rs:42:// TODO: refactor this
```

**`-w` / `--word-regexp`**

只匹配完整单词：

```bash
# 匹配 "error"，但不匹配 "errors" 或 "error_handler"
$ libra grep -w "error"
```

**`-v` / `--invert-match`**

显示不匹配的行：

```bash
$ libra grep -v "^$" src/main.rs
```

**`-b` / `--byte-offset`**

显示匹配的字节偏移：

```bash
$ libra grep -b "TODO"
src/main.rs:1024:// TODO: refactor
```

**`--tree`**

在特定修订中搜索：

```bash
$ libra grep --tree HEAD~3 "deprecated"
$ libra grep --tree v1.0 "config"
```

**`--cached`**

在索引中搜索，而不是工作树：

```bash
$ libra grep --cached "TODO"
```

## 常用命令

```bash
# 在已跟踪文件中搜索模式
libra grep "TODO"

# 大小写不敏感正则搜索
libra grep -i "error|warning"

# 搜索字面字符串
libra grep -F "HashMap<String, Vec<u8>>"

# 只显示有匹配的文件名
libra grep -l "deprecated"

# 显示匹配数量
libra grep -c "unwrap()"

# 带行号搜索
libra grep -n "fn main"

# 在特定修订中搜索
libra grep --tree HEAD~5 "old_function"

# 在索引中搜索
libra grep --cached "staged_change"

# 限制到特定路径
libra grep "TODO" -- src/command/

# 多模式（OR）
libra grep -e "TODO" -e "FIXME" -e "HACK"

# 多模式（文件级 AND）
libra grep -e "use.*serde" -e "Serialize" --all-match
```

## 人类可读输出

默认输出（file:line 格式）：

```text
src/main.rs:// TODO: refactor this function
src/lib.rs:// TODO: add error handling
```

带行号（`-n`）：

```text
src/main.rs:42:// TODO: refactor this function
src/lib.rs:15:// TODO: add error handling
```

带字节偏移（`-b`）：

```text
src/main.rs:1024:// TODO: refactor this function
```

Count 模式（`-c`）：

```text
src/main.rs:1
src/lib.rs:3
```

Files-with-matches 模式（`-l`）：

```text
src/main.rs
src/lib.rs
```

Files-without-matches 模式（`-L`）：

```text
src/utils.rs
src/config.rs
```

位置修订搜索（`<rev>`）：

```text
HEAD~3:src/main.rs:// TODO: old code
```

Tree 搜索（`--tree`，无前缀）：

```text
src/main.rs:// TODO: old code
```

## 结构化输出（JSON）

仓库模式搜索的 `path` 字段为工作树根相对（从子目录执行也不变——此时人读输出为当前目录相对路径）；`--no-index` 为当前目录相对。结果集仍反映当前目录作用域（作用域作用于匹配的文件集，不只是显示）。

```json
{
  "pattern": "TODO",
  "patterns": ["TODO"],
  "context": "working-tree",
  "total_matches": 5,
  "total_files": 2,
  "matches": [
    {
      "path": "src/main.rs",
      "line_number": 42,
      "line": "// TODO: refactor this function",
      "byte_offset": null,
      "column": 4
    }
  ],
  "counts": null,
  "files_with_matches": null,
  "files_without_matches": null,
  "warnings": []
}
```

使用 `--count` 时：

```json
{
  "pattern": "TODO",
  "patterns": ["TODO"],
  "context": "working-tree",
  "total_matches": 5,
  "total_files": 2,
  "matches": null,
  "counts": [
    { "path": "src/main.rs", "count": 2 },
    { "path": "src/lib.rs", "count": 3 }
  ],
  "warnings": []
}
```

使用 `-l` 时：

```json
{
  "pattern": "TODO",
  "patterns": ["TODO"],
  "context": "working-tree",
  "total_matches": 5,
  "total_files": 2,
  "matches": null,
  "files_with_matches": ["src/main.rs", "src/lib.rs"],
  "warnings": []
}
```

### 函数行（`-p` / `--show-function`）

使用 `-p` 或 `--show-function` 时，会在每个匹配块之前输出最近的函数头行，并以 `=` 作为分隔符（含 `-n` 时行号后同样为 `=`）：

```text
hello.c=int main(int argc, const char **argv)
hello.c:	return 0;
```

- **函数头规则与来源：** 当文件在 `.gitattributes`/`.libra_attributes` 中设置了 `diff=<driver>` 属性时（来源规则同二进制判定：工作树与 `--cached` 优先读工作树并按目录回退索引，提交与 `<rev>:<path>` blob 仅读工作树，裸树对象如 `HEAD^{tree}` 不应用路径属性），优先查找 `diff.<driver>.xfuncname`（否则回退 `diff.<driver>.funcname`），多行规则支持 `!` 前缀排除行；未匹配任何驱动配置时使用默认规则（以 ASCII 字母、`_` 或 `$` 开头）。
- **与上下文、命中行和计数的关系：** 函数行落在 `-B`/`-C` 上下文窗口内时就地以 `=` 替代 `-`；函数行本身命中时只按命中行（`:`）输出一次；`-c`、`-l`、`-L`、`-q` 不输出函数行；`--max-count` 与 JSON `total_matches` 均不把函数行计入命中数。
- **与 `-o`/`--only-matching` 组合：** 含有原子命中的函数行会按每个匹配片段各输出一行，并以 `=` 分隔（无原子命中的函数行不输出）。在 `-o -p --column` 下，Libra 对函数行片段输出实际 1-based 字节列号（有意优于 Git 2.54 函数行片段列号不一致的行为）。
- **JSON 输出：** 函数行出现在 `matches[]` 中并带有 `"is_function": true`，不计入 `total_matches`。
- **搜索前校验：** 给出 `-p` 时会在搜索前预编译配置中全部 `diff.<driver>.xfuncname`/`funcname`；末行以 `!` 否定（`Last expression must not be negated: <行>`）或正则编译失败（`Invalid regexp to look for hunk header: <模式>`）均在产生任何输出前以 `LBR-CLI-002`（退出码 `2`）拒绝。

### 二进制文件

Libra 按 Git 契约判定并报告二进制文件：

- **判定优先级：** `.gitattributes`/`.libra_attributes` 属性优先于内容检测。`diff` 强制视为文本，`-diff` 强制视为二进制；内置 `binary` 宏按出现位置展开为 `-diff -merge -text`（因此 `diff binary` 为二进制，而 `binary diff` 与 `binary !diff` 会覆盖之；**只展开内置 `binary` 宏**，不展开其它属性宏）。当 `diff` 未指定或为驱动名（`diff=<driver>`）时，若文件前 8,000 字节包含 NUL 字节则判为二进制。
- **属性来源：** 工作树与 `--cached` 搜索读取工作树属性文件，某目录缺失该文件时回退到索引快照；提交类修订（`HEAD`、附注 tag、`<rev>:<path>` blob）只读工作树属性（不回退索引）；裸树对象（`HEAD^{tree}`、`HEAD:`、`<rev>:<dir>`）忽略路径属性，仅按内容判定。
- **输出模式：** 命中的二进制文件输出 `Binary file <path> matches`（修订搜索带 `<rev>:` 前缀）且不产生 stderr 告警；`-l` 列出文件名，`-c` 输出匹配行数，`-q` 退出码为 `0`，`-L` 不列出命中的二进制文件。`-I` 静默忽略二进制文件，`-a`/`--text` 按文本搜索；`-a` 与 `-I` 互覆盖，后出现者生效。

在 `--json` 模式下，命中的二进制文件显示名记录在 `binary_matches` 数组中（其选中行计入 `total_matches`、文件计入 `total_files`，不进入 `matches`）：

```json
{
  "pattern": "ina",
  "patterns": ["ina"],
  "context": "working-tree",
  "total_matches": 1,
  "total_files": 1,
  "matches": [],
  "binary_matches": ["bin"]
}
```

`warnings` 数组包含无法读取或被跳过文件的条目（例如符号链接或超过 512 KiB 上限的文件）：

```json
{
  "path": "assets/large.dat",
  "message": "file too large (1048576 bytes, max 524288 bytes)"
}
```

## 设计理由

### 为什么内置而不是依赖外部 grep/ripgrep？

`grep`、`rg` 或 `ag` 等外部工具非常适合搜索磁盘上的文件，但它们不知道版本控制状态。它们不能：

- **搜索索引**：`--cached` 搜索暂存内容，这可能与工作树不同。外部工具只能看到工作树。
- **搜索历史修订**：`--tree` 在不 checkout 的情况下搜索特定提交内容。外部工具需要将整棵树提取到临时目录。
- **遵守已跟踪文件语义**：Libra 的 grep 默认只搜索已跟踪文件，自动排除未跟踪和被忽略文件，不需要单独 ignore 配置。
- **产生结构化输出**：JSON 输出在单个可解析结构中包含总计数、文件列表和 warnings 等元数据。

对于纯工作树搜索，外部工具通常更快。Libra 的 grep 用原始速度换取版本控制集成。

### 位置 `<rev>` 与 `--tree` 修订搜索并存

Libra 同时支持 Git 位置修订语法（`libra grep -e <pattern> <rev>... [-- <path>...]`）与 Libra 的 `--tree <rev>` 扩展：
- 位置 `<rev>` 支持提交、附注 tag、树对象（`HEAD^{tree}`）、子树（`HEAD:dir`）与 blob（`HEAD:file`），输出带 `<rev>:` 前缀（blob 为 `<rev>`），JSON 输出 `context: "revisions"` 并在匹配项带 `revision` 字段。
- `--tree <rev>` 接受提交并省略 `<rev>:` 前缀（`context: "tree:<rev>"`），便于期望纯路径的脚本使用；两种写法互斥。

### 为什么用 `--cached` 搜索索引？

当文件已暂存但尚未提交时，索引（暂存区）可能包含与工作树不同的内容。搜索索引有助于验证即将提交的内容，尤其适合脚本和 CI 工作流。

### 为什么默认正则？

正则表达式是代码搜索的标准模式语言。多数开发者期望 `grep` 支持正则，Libra 遵循此约定。当正则元字符会造成问题时，可以使用 `--fixed-strings` 标志进行字面搜索。

### 这与 Git 和 jj 如何比较？

Git 的 `grep` 范围类似：它用正则支持搜索已跟踪文件，提供 `-l`、`-c`、`-n`、`-w`、`-v`、`-i`，并可搜索修订和索引。Libra 的实现覆盖同一核心功能集，并增加结构化 JSON 输出。

jj 没有内置 grep 命令。用户需要使用外部工具进行文本搜索。这对工作树搜索效果很好，但意味着没有集成方式可以在不 checkout 的情况下搜索历史修订。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|-----------|-------|-----|----|
| Pattern | 位置参数 | 位置参数 | N/A（无 grep） |
| 额外模式 | `-e` / `--regexp` | `-e` | N/A |
| 模式文件 | `-f` / `--file` | `-f` | N/A |
| All match | `--all-match` | `--all-match` | N/A |
| 字面字符串 | `-F` / `--fixed-strings` | `-F` / `--fixed-strings` | N/A |
| 忽略大小写 | `-i` / `--ignore-case` | `-i` / `--ignore-case` | N/A |
| Count | `-c` / `--count` | `-c` / `--count` | N/A |
| 有匹配的文件 | `-l` / `--files-with-matches` | `-l` / `--files-with-matches` | N/A |
| 无匹配的文件 | `-L` / `--files-without-matches` | `-L` / `--files-without-match` | N/A |
| 行号 | `-n` / `--line-number`、`--no-line-number` | `-n` / `--line-number`、`--no-line-number` | N/A |
| 单词正则 | `-w` / `--word-regexp` | `-w` / `--word-regexp` | N/A |
| 反向匹配 | `-v` / `--invert-match` | `-v` / `--invert-match` | N/A |
| 字节偏移 | `-b` / `--byte-offset` | 不支持 | N/A |
| Pathspec | 尾随位置参数 | 尾随位置参数 | N/A |
| 修订搜索 | `<revision>...`（位置参数，带 `<rev>:` 前缀）与 `--tree <REVISION>`（无前缀） | `<revision>`（位置参数） | N/A |
| 索引搜索 | `--cached` | `--cached` | N/A |
| 上下文行 | `-A` / `-B` / `-C` | `-C` / `-A` / `-B` | N/A |
| 扩展正则 | `-E` / `--extended-regexp` | `-E` / `--extended-regexp` | N/A |
| 基本正则 | `-G` / `--basic-regexp` | `-G` / `--basic-regexp` | N/A |
| Perl 正则 | `-P` / `--perl-regexp`（`fancy-regex`；支持环视与反向引用） | `-P` / `--perl-regexp` | `\K`、递归与 `(*VERB)` 报用法错误（退出 2） |
| 隐藏/显示文件名 | `-h` / `--no-filename`、`-H` / `--with-filename` | `-h` / `-H` | Libra 额外提供长别名 `--no-filename`/`--with-filename` |
| 零字节分隔 | `-z` / `--null` | `-z` / `--null` | N/A |
| 最大匹配数 | `-m` / `--max-count` | `-m` / `--max-count` | N/A |
| 仅匹配部分 | `-o` / `--only-matching` | `-o` / `--only-matching` | N/A |
| 显示函数 | `-p` / `--show-function` | `-p` / `--show-function` | N/A |
| 最大深度 | `--max-depth <DEPTH>`、`--recursive`、`--no-recursive` | `--max-depth <DEPTH>`、`--recursive`、`--no-recursive` | 等价：`--recursive`（`-1`）、`--no-recursive`（`0`）与 `--max-depth` 按出现顺序最后者生效；含活动通配符的正向 pathspec 不受深度限制。未给 pathspec 时均从当前目录度量深度（无 pathspec 的仓库模式搜索限定到当前目录；传 `:/` 可搜索整个工作树）。 |
| 线程 | 不支持 | `--threads` | N/A |
| 颜色 | `--color` / `--no-color`、`color.grep`、`color.ui`、`color.grep.<slot>` | `--color` | 显式 `--color=auto`/`--no-color` 覆盖 `color.grep`/`color.ui`；`color.grep.match*` 遵循 Git 声明顺序 |
| JSON 输出 | 内置 JSON 结构 | 不支持 | N/A |

注意：jj 没有内置 grep 命令。用户依赖 `grep`、`rg` 或 `ag` 等外部工具进行文本搜索。

## 行号输出

对于位置修订与 `--tree` 的人读输出，`grep.linenumber=true` 默认启用行号前缀；未配置或配置为 false 时，既有无行号输出保持不变。显式 `-n` / `--line-number` 与 `--no-line-number` 优先于配置；正负开关同时出现时，后出现者生效。既有 `-b` / `--byte-offset` 格式（包括行号与 0-based 偏移字段）保持不变。

## 颜色

`libra grep` 按 Git 顺序决定是否着色：显式命令行 `--color[=<when>]` / `--no-color`（含显式 `--color=auto`，覆盖 `color.grep=always` 与 `color.ui=always`）> `color.grep` > `color.ui` > 终端检测；JSON 输出（`--json` / `--machine`）永不着色。

- `color.grep` 与 `color.ui` 接受 `always`、`never`、`auto` 及 Git 布尔/整数值（`true`/`yes`/`on`/非零整数等同 `auto`；`false`/`no`/`off`/`0`/空值等同 `never`）；无效值在搜索前以 `LBR-CLI-002`（退出码 2）拒绝。
- 支持的 `color.grep.<slot>` 槽位与默认值：
  - `color.grep.filename`（默认洋红 `\e[35m`）
  - `color.grep.lineNumber`（默认绿 `\e[32m`）
  - `color.grep.column`（默认绿 `\e[32m`）
  - `color.grep.separator`（默认青 `\e[36m`；`-z` 的 NUL 分隔符不着色）
  - `color.grep.context`（默认无）
  - `color.grep.selected`（默认无）
  - `color.grep.function`（默认无）
  - `color.grep.match`（别名，同时设置 `color.grep.matchSelected` 与 `color.grep.matchContext`，并按 system → global → local → `-c` 级联与声明顺序与 `matchSelected`/`matchContext` 互覆盖）
  - `color.grep.matchSelected`（默认粗体红 `\e[1;31m`）
  - `color.grep.matchContext`（默认粗体红 `\e[1;31m`）
- 颜色值遵循 Git 语法：属性词（`bold`、`dim`、`italic`、`ul`、`blink`、`reverse`、`strike`、`no-*`）加可选前景/背景色（颜色名、0–255、`#rrggbb`/`#rgb`、`normal`），转义序列以 `\e[m` 结束；无效 `color.grep.<slot>` 值即使传入 `--color=never` 也在搜索前以 `LBR-CLI-002`、退出码 `128` 拒绝。
- 已知差异：`NO_COLOR` / `TERM=dumb` 按 Libra 全局输出策略将 `auto` 降为 `never`。

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 不是 libra 仓库 | `LBR-REPO-001` | 128 |
| 未提供模式（且没有 `-e` 或 `-f`） | Clap 参数错误 | 2 |
| 无效正则模式 | `LBR-CLI-002`（CliInvalidArguments） | 2 |
| 找不到修订（`--tree` 或位置 `<rev> --`） | `LBR-CLI-003`（CliInvalidTarget） | 2（Git 为 128） |
| 歧义修订/路径、位置参数后出现表达式选项或修订与 `--cached`/`--tree` 冲突 | `LBR-CLI-002`（CliInvalidArguments） | 2（Git 为 128） |
| `--no-index` / `--untracked` 在 `--` 前出现位置参数（`--no-index or --untracked cannot be used with revs`） | `LBR-CLI-002`（CliInvalidArguments） | 128 |
| `--no-index` / `--untracked` 未分隔缺失路径（`<path>: no such path in the working tree.`） | `LBR-CLI-002`（CliInvalidArguments） | 128 |
| `--no-index` 越界目录树路径（`'<path>' is outside the directory tree`） | `LBR-CLI-002`（CliInvalidArguments） | 128 |
| 模式表达式语法错误（`--and not preceded by pattern expression`、`--and not followed by pattern expression`、`--not not followed by pattern expression`、`--not followed by non pattern expression`、`unmatched ( for expression group`、`incomplete pattern expression group: )`、`option '<op>' must come before non-option arguments`） | `LBR-CLI-002`（CliInvalidArguments） | 128 |
| 修订解析时的仓库读取失败 | `LBR-REPO-002`（RepoCorrupt） | 2（Git 为 128） |
| 未找到匹配 | 仅状态信号 | 1 |
| 在已跟踪内容上使用 `--[no-]exclude-standard`（默认 / `--cached` / `--tree`） | `LBR-CLI-002`（CliInvalidArguments） | 2 |
| 无法读取文件（非致命；工作树缺失的已跟踪文件静默跳过） | 输出中的 warning，跳过文件 | 0 |
| 无法读取模式文件（`-f`） | 带文件路径详情的错误 | 2 |
| `-p` 下 `diff.<driver>.xfuncname`/`funcname` 正则无效（`Invalid regexp to look for hunk header: <pattern>`） | `LBR-CLI-002`（CliInvalidArguments） | 2（Git 为 128） |
| `-p` 下 `diff.<driver>.xfuncname`/`funcname` 最后一行以 `!` 否定（`Last expression must not be negated: <line>`） | `LBR-CLI-002`（CliInvalidArguments） | 2（Git 为 128） |
| `color.grep` 或 `color.ui` 布尔/模式配置无效（`bad boolean config value '<value>' for '<key>'`） | `LBR-CLI-002`（CliInvalidArguments） | 2（Git 为 128） |
| `color.grep.<slot>` 颜色值无效（`invalid color value '<value>' for 'color.grep.<slot>'`） | `LBR-CLI-002`（CliInvalidArguments） | 128 |
| `-O`/`--open-files-in-pager` 与 `--cached`、位置 `<rev>` 或 `--tree` 同用（`--open-files-in-pager only works on the worktree`） | `LBR-CLI-002`（CliInvalidArguments） | 128 |
| 启动 `-O` 分页器失败 | `LBR-IO-002`（IoWriteFailed） | 128 |
| `--recurse-submodules` 与 `--untracked` 同用（`--untracked not supported with --recurse-submodules`） | `LBR-CLI-002`（CliInvalidArguments） | 2（Git 为 128） |

## Wave AD 补充说明（`GAW-09`、`PLM-05`）

- `libra grep -L` / `--files-without-match` 排除 `intent-to-add`（`add -N`）与 `assume-unchanged`（`CE_VALID`）索引条目，与 Git 对齐（`GAW-09` / `#918`）。
- 工作树 `grep` 遵守索引 `CE_VALID`（`update-index --assume-unchanged`）标记（`PLM-05` / `#540`）。

## Wave AG 补充说明（`GAW-01`）

- `--recurse-submodules` 现支持在工作树、`--cached`、`<rev>` 与 `--tree <rev>` 模式下递归搜索已检出的 `.libra`（SQLite/Redb）与 `.git` 子模块（`GAW-01` / `#535`），含 `.git` 有界静默索引 v2/v3/v4 解析、符号链接/环路拒绝、深度上限、模式类型透传（`TC-1640`）以及 `SKIP_WORKTREE` 索引 blob 回退（`TC-1589`）。
