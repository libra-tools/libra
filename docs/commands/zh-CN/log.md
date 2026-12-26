# `libra log`

显示提交历史。

**别名：** `hist`, `history`

## 概要

```
libra log [OPTIONS] [<revision-range>] [[--] <path>...]
```

## 说明

`libra log` 从当前 HEAD 开始显示提交历史。它支持多种输出格式，包括 oneline、自定义 pretty-print、图形可视化和结构化 JSON。提交可按作者、日期范围和文件路径过滤。Diff 输出（`--patch`、`--stat`、`--shortstat`、`--name-only`、`--name-status`）可以限制到特定路径。

人类模式保留当前 `--oneline`、`--graph`、`--pretty`、`--stat`、`--patch` 和相关输出样式。`-p`/`--patch` 输出的 unified diff hunk 头使用默认函数头规则附带函数上下文（`@@ ... @@ <func>`；`log -p` 不读取按路径 diff driver 的 `diff.<driver>.xfuncname`，`DEFER-DIFF-15`）。`--quiet` 抑制人类输出，但仍验证请求的历史范围。

当 stdout 被管道连接且下游命令提前退出时，`libra log` 会静默正常结束，不打印 panic/backtrace 或 `Broken pipe` 诊断。

浅克隆中，`.libra/shallow` 列出的提交会被当作根：`log` 不再跟随它们的父提交。损坏的 `.libra/shallow` 会 fail-closed（`LBR-REPO-002`）。若父提交从未获取却删除了该文件，同样 fail-closed，并提示运行 `libra fsck`。`%P` / `--parents` 仍打印对象里记录的父提交 ID。

## 选项

### `-g, --walk-reflogs`

log -g lists reflog entries newest first

log -g rejects graph, reverse, and history ranges

log -g rejects json and machine output

`-g` / `--walk-reflogs` 不再沿提交父指针遍历，而是按从新到旧的顺序（先按 `timestamp` 降序、同秒按 `id` 降序）读取所选引用（默认 `HEAD`，裸分支名如 `B` 解析为 `refs/heads/B`）的 reflog 记录，并支持 `-n` / `-<N>` 截断。在自定义 `--format` / `--pretty` 模板中，`%gs` 展开为 `<action>: <message>`；在默认格式中，`commit <hash>` 行之后紧跟 `Reflog: <selector>@{<n>} (<committer name> <<committer email>>)` 与 `Reflog message: <action>: <message>` 两行。与 `--graph` 或 `--reverse` 同用时以退出码 128 拒绝（`options '--graph' and '--walk-reflogs' cannot be used together` / `options '--reverse' and '--walk-reflogs' cannot be used together`）；与带负端的修订范围（`A..B`、`A...B`、`^X`）同用时以退出码 128 拒绝（`cannot combine --walk-reflogs with history-limiting options`）；与 `--json`、`--machine` 或 `--oneline` 同用时以退出码 129 拒绝（`--walk-reflogs is not supported with --json` / `--machine` / `--oneline`）且 stdout 为空（同时提供 `--json` 与 `--graph` 时按 128 互斥优先）。

```bash
libra log -g -2
libra log -g --format=%gs -2
libra log -g --format=%gs -1 B
```

### `-n, --number <N>`

限制显示的提交数量。

```bash
libra log -n 5
libra log --number 10
```

### `--oneline`

`--pretty=oneline --abbrev-commit` 的简写。以缩写哈希和主题在单行显示每个提交。

```bash
libra log --oneline
```

### `--abbrev-commit`

显示缩写提交哈希，而不是完整 40 字符哈希。

```bash
libra log --abbrev-commit
```

### `--abbrev <LENGTH>`

设置缩写提交哈希长度。

```bash
libra log --abbrev 8
```

### 空 `--format=` / `--pretty=`

空格式按 Git 语义逐提交不输出任何字节：`--format=`、`--pretty=` 与 `--format=tformat:` 均输出 0 字节，`--format=format:` 只输出提交之间的换行分隔符；`--stat`/`-p` 仍输出 diff，但不含提交头。

```bash
libra log --format=
libra log --format=format:
libra log --format= --stat
```

### `--cc`

`--cc` 对合并提交输出稠密组合差异：只列出与**每个**父提交都不同的路径，每项包含 `diff --cc <path>`、`index <p1>,<p2>..<merge>` 与一条 `@@@ -… -… +… @@@` 组合 hunk（每行按父提交分列）。非合并提交保持普通 patch，因此 `log --cc -1 <commit>` 与 `log -p -1 <commit>` 等价。该选项隐含 `-p`。

```bash
libra log --cc -1 <merge>
```

### `--find-object=<object>`

只保留「相对第一个父提交的 diff 触及 `<object>`」的提交：变更文件对的任一侧（因此同一 blob 的重命名也算命中）或仅出现在一侧的树。选项可重复，多值取并集；无法解析的对象 ID 以 `LBR-CLI-003` 失败。

```bash
libra log --find-object=<blob> --oneline
libra log --find-object=<blob> --find-object=<tree> --format=%H
```

### `-R`

`-R`（长写法 `--reverse-diff`）交换每个提交 diff 的新旧两侧：标签变为 `diff --git b/<path> a/<path>`，index 哈希互换，hunk 显示反向编辑，与 `git log -R` 一致；它**不**改变提交顺序（需要反转顺序请用 `--reverse`）。

```bash
libra log -R -p -1
```

### `--after` / `--before`

`--after=<date>` 是 `--since` 的可见别名，`--before=<date>` 是 `--until` 的可见别名；两种拼写的解析与报错完全一致（无法解析的日期仍为 `LBR-CLI-002`、退出码 129）。重复给出的 `--since`/`--after` 与 `--until`/`--before` 均按后出现优先（last-one-wins）求值，并除 ISO/RFC 3339 与相对时间外还支持 RFC 2822、原始 `<ts> <tz>` 与 `@<ts>` 时间戳。

```bash
libra log --after=2026-01-15 --oneline
libra log --before=2026-02-15 --oneline
```

### `--no-walk[=<mode>]` / `--do-walk`

`--no-walk` 只显示命令行给出的提交，不沿父链遍历。裸标志（等同 `--no-walk=sorted`）按提交时间从新到旧排序；`--no-walk=unsorted` 保持命令行顺序；其他取值以 `LBR-CLI-002` 拒绝。`--do-walk` 重新启用常规祖先遍历，覆盖先前的 `--no-walk`（人类与 `--json` 输出均为 last-one-wins）。

```bash
libra log --no-walk --format=%H <commit-a> <commit-b>
libra log --no-walk=unsorted --oneline <commit-a> <commit-b>
libra log --no-walk --do-walk --oneline
```

### `--tags[=<pattern>]` / `--no-tags`

`--tags` 相当于把 `refs/tags/` 下的所有引用都列在命令行：没有显式修订时它取代隐式的 `HEAD` 起点，pattern（Git wildmatch）用于筛选标签；与 `--no-walk` 组合可精确列出被标记的提交。`--no-tags` 取消先前的 `--tags`（人类与 `--json` 输出均为 last-one-wins）。

```bash
libra log --tags --oneline
libra log --tags='v*' --no-walk --format=%H
libra log --tags --no-tags --oneline
```

### `--no-abbrev`

`--no-abbrev` 在人类可读输出中显示完整对象名，包括 `--oneline`、`%h`、
`%p`、`--parents` 和范围内的 `--children` 对象名。它独立于
`--abbrev-commit` 和 `--oneline`。与 `--abbrev=<N>` 同时使用时，后出现的
选项生效；`--no-abbrev` 可以重复使用。JSON 的 `short_hash` 仍保持 7 个字符。

```bash
libra log --no-abbrev --oneline
libra log --no-abbrev --abbrev=10 --oneline
```

直接给 `--no-abbrev` 传值会以 `LBR-CLI-002` 拒绝（退出码 129）。

### `--no-abbrev-commit`

显示完整提交哈希。覆盖 `--abbrev-commit`。

```bash
libra log --no-abbrev-commit
```

### `--pretty=<format>` / `--format=<format>`

选择提交显示格式。接受命名预设与 `format:`/`tformat:` 自定义模板前缀（及裸 `%` 占位符模板）。`--format` 是 `--pretty` 的 Git 别名。

| 预设 | 输出 |
|---|---|
| `oneline` | 单行 `<hash> <subject>` |
| `medium`（默认） | `commit` + `Author` + `Date` + 缩进消息 |
| `short` | `commit` + `Author` + 缩进 subject（无 date/body） |
| `full` | `commit` + `Author` + `Commit` + 缩进消息（无 date） |
| `fuller` | `commit` + `Author`/`AuthorDate` + `Commit`/`CommitDate` + 消息 |
| `reference` | 单行 `<abbrev> (<subject>, <short-date>)` |
| `raw` | 提交对象的 `tree`/`parent`/`author`/`committer` 头 + 缩进消息 |

预设继承 `libra log` 既有惯例（时间戳渲染为 UTC `+0000`；除默认 `medium` 外，显式 `--pretty` 使用缩写哈希；存储消息中 subject/body 间空行已折叠），故与 Git 预设**结构**一致而非逐字节相同。`libra show --pretty=<preset>` 使用相同格式。

自定义模板支持 `%H` / `%h`（完整 / 缩写提交哈希）、`%P` / `%p`（完整 / 缩写父提交哈希列表）、`%s` / `%f`（主题 / 清理后的主题）、`%b` / `%B`（正文 / 原始 subject+body）、`%n`、ASCII/control `%xNN`、`%%`、`%an` / `%ae` / `%ad` / `%as` / `%ai` / `%ah` / `%aI` / `%at`（作者）、`%cn` / `%ce` / `%cd` / `%cs` / `%ci` / `%ch` / `%cI` / `%ct`（提交者）、`%d` / `%D`（装饰）、`%m`，以及 `%Cred`、`%C(red)`、`%C(always,red)`、`%Creset` 等常见颜色占位符。未知占位符会按 Git pretty-format 规则原样保留。颜色复位遵循 Git 策略：`%C(always,...)` 即使普通颜色关闭也会强制输出 ANSI，而 `%Creset` 只在颜色输出启用时复位；强制颜色模板若也要强制复位，请使用 `%C(always,reset)`。

`%w(width,indent1,indent2)` 在其它占位符展开后折叠渲染文本。空组件默认为 0；宽度 0 不折行，但仍应用缩进。格式错误或负值组件会让整个 `%w(...)` 保持字面量。例如 `--format='%w(11,1,2)This is the sixth commit.'` 依次输出 ` This is`、`  the sixth`、`  commit.`，随后输出通常的记录终止符。当前逐字节控制覆盖 Issue #1261 的 ASCII 形式并对照 Git 2.52.0.windows.1；其它 pretty 占位符的支持范围不变。

```bash
libra log --pretty=short
libra log --pretty=fuller
libra log --pretty=reference
```

未显式提供 `--oneline`、`--pretty` 或 `--format` 时，`format.pretty` 为
`libra log` 与 `libra show` 提供默认格式。配置值须为上表预设，或使用
`format:`、`tformat:`、`%` 占位符的非空自定义模板。空值与未知的裸预设名
会在输出前以 `LBR-CLI-002` 失败；显式 CLI 格式会绕过对应配置键。

### 默认布局

默认 `medium` 与 `short`/`full`/`fuller`/`raw` 预设在每个提交记录之间输出一个空行，
最后一个记录后不输出空行。`Date:` 行使用 Git 默认形式，日期不补零
（`Fri Jan 2 00:00:00 2026 +0000`）。`oneline`、`reference` 与自定义
`--format`/`--pretty` 记录之间仅一个换行、不插入空行；其中 `format:<模板>` 采用分隔符语义（不在最后一条之后追加终止换行，单条无正文 `%b` 为 0 字节，`--null` 下不额外补换行），而 `tformat:<模板>` 与裸模板采用终止符语义（每条之后都以换行结束，`%b` 有正文时与 `%B` 仍以单换行结束）。`--oneline`、`--pretty`、
`--format` 按命令行顺序后者生效，而非互斥；`show` 保留头部与缩进消息之间的空行。

### `--date=<format>`

选择人类输出中的作者/提交者日期格式。支持 `default`、`short`、
`iso`/`iso8601`、`iso-strict`/`iso8601-strict`、`human`（对 `%ah`/`%ch` 与 `--date=human` 实现完整 Git human/relative 分支）、`rfc`/`rfc2822`、`unix`
固定签名日期占位符 `%as`/`%ai`/`%ah`/`%cs`/`%ci`/`%ch` 按作者/提交者自带时区输出，且不受 `--date` 影响；`%ad`/`%cd` 继续遵循 `--date`（现已时区感知并支持 `--date=human`）。

与 `raw`，以及 `format:<strftime>`（按 `strftime` 格式渲染日期）。
`log.date` 为人类 `log`/`show` 输出提供默认值，显式 `--date`
优先。当前 renderer 尚未实现的合法 Git 模式（`relative`、
`local`、`auto:*`）在配置中会明确报错，而不是静默忽略。
结构化 JSON 日期继续使用 schema 规定的 RFC3339 表示。

```bash
libra log --date=iso-strict
libra log --pretty='format:%ad %s' --date=unix
libra log --date='format:%Y-%m-%d'
```

### `-p, --patch`

显示每个提交的 diff（patch）。可与路径参数组合，将 diff 限制到特定文件。

```bash
libra log -p
libra log -p -- src/main.rs
```

### `-s, --no-patch`

抑制 diff 输出。此选项可重复；每次出现都会清除它之前给出的 diff 输出
格式：`-p`/`--patch`、`--stat`、`--shortstat`、`--patch-with-stat`、
`--name-only` 和 `--name-status`。最后一次 `-s`/`--no-patch` 之后给出的
格式仍生效。处于生效状态的 `--name-only` 或 `--name-status` 与生效中的
`-s`/`--no-patch` 冲突；两个 name 选项按顺序处理后若仍同时生效，也会报错。
之后的 `--stat` 等 diff 格式会清除 `-s`，此时可以输出 name 结果。冲突返回
`LBR-CLI-002`（退出码 129）。之后出现的 `-s` 会清除之前的 name 选项。

```bash
libra log -s -1
libra log -p -s --stat
libra log -s --stat --name-only                # 接受；显示变更路径
libra log --name-only --name-status            # 报错
libra log -s --name-only --no-patch            # 接受；--name-only 已清除
libra log -s --name-only                       # 报错
```

### `--name-only`

只显示每个提交中已更改文件的名称。此选项不能在 `-s`/`--no-patch` 仍生效时
保持生效，也不能与仍生效的 `--name-status` 同时使用。

```bash
libra log --name-only
```

### `--name-status`

显示每个提交中已更改文件的名称和状态（added/modified/deleted）。此选项不能在
`-s`/`--no-patch` 仍生效时保持生效，也不能与仍生效的 `--name-only` 同时使用。

```bash
libra log --name-status
libra log --name-status -- src/
```

### `-z, --null`

使用 NUL 分隔 log 记录和变更路径输出。与 `--name-only` 或
`--name-status` 组合时，格式化后的提交文本以 `NUL` 结束，路径区块按
Git 规则分隔，每个路径/状态字段均以 NUL 终止。

```bash
libra log -z --name-status --format=%s
```

### `--word-diff[=<mode>]` / `--word-diff-regex` / `--color-words`

`--word-diff` 把 `-p` 正文渲染为词级 diff（默认 `plain`，另有 `porcelain`/`color`/`none`）；`--word-diff-regex=<re>` 指定分词正则，`--color-words[=<re>]` 是彩色简写（优先于 `--word-diff=plain`）。三者复用共享 `libra diff` 的词级渲染器，正文与同选项的 `libra diff` 逐字节一致；非法模式或正则以 `LBR-CLI-002` 拒绝。

```bash
libra log -p -1 --word-diff
libra log -p -1 --color=always --color-words
libra log -p -1 --word-diff-regex='[A-Za-z]+'
```

### `--color-moved[=<mode>]` / `--color-moved-ws=<modes>`

`--color-moved` 在 `-p` 输出中给移动行着色（删除侧粗体洋红、新增侧粗体青）；`--no-color-moved` 关闭，后写者胜出。`--color-moved-ws` 选择匹配移动行时的空白规则（`no`、`ignore-space-at-eol`、`ignore-space-change`、`ignore-all-space`、`allow-indentation-change`，逗号分隔）。两者复用共享 `libra diff` 渲染器，移动行着色与同一变更的 `libra diff` 一致；未知取值以 `LBR-CLI-002` 拒绝。

```bash
libra log -p -1 --color=always --color-moved
libra log -p -1 --color=always --color-moved --color-moved-ws=ignore-all-space
```

### `-U<n>` / `--unified=<n>`

`-U<n>` 设置 `-p` 的 hunk 上下文行数（`-U0` 只显示变更行，`-U1` 每侧一行）。数值转发到共享 diff 引擎；非数值以 `LBR-CLI-002`/129 拒绝。

```bash
libra log -p -1 -U1
libra log -p -1 --unified=0
```

### `--full-index`

`--full-index` 在每条 `index` 头行输出完整对象 ID（`index <old>..<new> 100644`）：SHA-1 仓库为 40 位十六进制，SHA-256 仓库为 64 位。该标志转发到共享 diff 引擎。

```bash
libra log -p -1 --full-index
```

### `--no-prefix` / `--src-prefix` / `--dst-prefix`

`--no-prefix` 去掉 `a/`/`b/` 前缀（`diff --git a.txt a.txt`、`--- a.txt`、`+++ a.txt`）；`--src-prefix=<p>`/`--dst-prefix=<p>` 分侧替换前缀。参数转发到共享 `libra diff` 引擎，字节与同一提交的 `libra diff` 对应选项一致。

```bash
libra log -p -1 --no-prefix
libra log -p -1 --src-prefix=x/ --dst-prefix=y/
```

### `-w` / `-b`

`-w`（`--ignore-all-space`）完全忽略空白差异：仅缩进变化的提交不输出补丁；`-b`（`--ignore-space-change`）忽略空白数量变化，但仍输出 Git 的缩进 hunk。两者都经共享 `libra diff` 引擎重新对比，字节与同一提交的 `libra diff -w`/`-b` 一致。

```bash
libra log -p -w -1
libra log -p -b -1
```

### `--diff-filter=[ACDMRTUXB*]`

只显示至少有一个变更文件匹配过滤字母的提交；小写字母表示排除该状态（`--diff-filter=a` 保留变更中不含新增的提交），`*` 表示只要有一个文件匹配就保留整条记录。过滤经共享 diff 引擎执行，与 `libra diff --diff-filter` 一致；未知字母以 `LBR-CLI-002` 拒绝。

```bash
libra log --diff-filter=A --name-status --format=%H
libra log --diff-filter=a --oneline
```

### `--raw` / `--numstat`

`--raw` 输出 Git 的原始 diff 行（`:<oldmode> <newmode> <oldsha> <newsha> <status>\t<路径>`），`--numstat` 输出 `<插入>\t<删除>\t<路径>`（重命名显示为 `{old => new}`，二进制为 `-\t-`）。两者与 `libra diff --raw`/`--numstat` 同引擎、字节一致；后出现的 `-s`/`--no-patch` 会清除它们（与 Git 的后者胜出一致）。

```bash
libra log --raw -1
libra log --numstat -1
```

### `--stat`

显示每个提交的 diffstat（文件变更统计），展示每个文件的插入和删除。变更列宽按本块最宽计数对齐，汇总行省略为零的插入/删除子句，因此字节与 `git log --stat` 一致。

### `--shortstat`

只显示 `--stat` 输出的最后一行：每个提交的 ` N files changed, M insertions(+), K deletions(-)`（插入/删除为零时省略对应子句），不含逐文件明细。

### `--patch-with-stat`

Git 中 `-p --stat` 的同义词：先显示 diffstat 块，再显示每个提交的完整 patch。显式的 `-p --stat` 组合等价，同样会同时显示两者。（diffstat 与 patch 块沿用 Libra 既有的 `--stat`/`-p` 渲染，故格式与 Git 略有差异。）

```bash
libra log --stat
libra log --shortstat
libra log --patch-with-stat -1
libra log --range main..feature
libra log --all --oneline
libra log --reverse --oneline
libra log --follow src/main.rs
```

### `--author <PATTERN>` / `--committer <PATTERN>`

只显示作者（`--author`）或提交者（`--committer`）姓名或 email 匹配给定模式的提交。
`--author` 和 `--committer` 可重复。同一字段内的多个模式是「或」；字段之间、
以及字段与消息过滤之间是「且」。重复 `--author` 不改变 `--all-match` 对
`--grep` 模式的作用。匹配仍为对 `Name <email>` 的大小写不敏感子串。

```bash
libra log --author alice
libra log --author "alice@example.com"
libra log --author alice --author bob       # 任一作者模式命中即可
libra log --committer alice --committer bob
```

### Notes 显示

内置格式（以及默认 full 格式）默认显示提交 notes：消息后空一行、`Notes:`，正文每行缩进 4 个空格；非默认 ref 显示 `Notes (<short-ref>):`。`--notes[=<ref>]` / `--show-notes[=<ref>]` 显式选择 ref（给出 ref 时不再隐式包含默认 ref），`--no-notes` 关闭，`notes.displayRef` 追加 ref，`core.notesRef` 改变默认 ref。自定义 `--format` 仅通过 `%N` 显示 note 原文（无 note 时为空）；`--json` 增加可选 `notes` 数组且不改变既有字段。

### `--grep <PATTERN>` / `--all-match` / `-i` / `--invert-grep`

按提交消息过滤。可重复指定 `--grep`，默认任一模式匹配即可；`--all-match`
要求每个模式都匹配且不接受值；无模式时不筛选。传入
`--all-match=<value>` 会被拒绝。默认方言为 POSIX BRE（与 Git 相同）；
`--fixed-strings` 按字面匹配，`--extended-regexp` 使用 POSIX ERE，
`--basic-regexp` 显式选择默认方言（最后出现的方言选项生效）。
`-i` / `--regexp-ignore-case` 让所有模式大小写不敏感；
`--invert-grep` 保留一个模式都未匹配的提交，并优先于 `--all-match`。

方言：默认 POSIX BRE（`+`、`(`/`)`、`.` 按 Git BRE 语义）；`-F`/`--fixed-strings`
为字面串，`-E`/`--extended-regexp` 为 ERE，`--basic-regexp` 显式选择 BRE，
`-P`/`--perl-regexp` 使用 `fancy-regex` Perl 引擎（支持环视与反向引用；`\K`、递归与 `(*VERB)` 为用法错误）。后出现的标志生效。
未给方言标志时按级联读取 `grep.patternType`（basic/extended/fixed）与
`grep.extendedRegexp`。

搜索范围包括提交标题、正文和 trailer；嵌入的 PGP/SSH 签名头不参与匹配，
`-i` 和 `--invert-grep` 也遵循同一范围。实际消息中的文本仍可搜索。
人类输出、`--json` 和 `--machine` 使用相同筛选范围。空模式匹配所有消息，因此与
`--invert-grep` 组合时没有提交通过。所有模式会在筛选开始前编译；多个模式
都无效时，报告命令行中第一个无效模式。
实际消息开头的空格、tab 和空行仍可搜索。
此处识别紧跟 committer 的 gpgsig/gpgsig-sha256 签名头；其他导入头顺序（例如 encoding 在 gpgsig 前）沿用既有解析行为。

```bash
libra log --grep "fix(" -n 20
libra log --grep fix --grep docs      # 任一模式匹配
libra log --all-match --grep fix --grep docs
libra log --grep fix -i              # 大小写不敏感
libra log --grep WIP --invert-grep   # 隐藏 WIP 提交
```

### `--trailer <KEY[=VALUE]>` / `--only-trailers`（Libra 扩展）

Git 无此二 flag（最近等价：过滤用脆弱的 `--grep='^Key: '`，展示用 `--pretty='%(trailers)'`）。`--trailer KEY` 只保留其**合格 trailer 块**（按 Git 规则解析：末段、绝非标题段；key 仅 ASCII 字母数字/连字符；混合块需含 `Signed-off-by` 等可识别 trailer 且 trailer 行 ≥25%）携带该 key 的提交（ASCII 大小写不敏感）；`KEY=VALUE` 另要求展开后的值精确相等；可重复（全部须命中，AND）。`--only-trailers` 把每个提交的消息替换为其 trailer 块（展开的 `Key: value` 行；`(cherry picked from commit …)` 原样），本身不过滤；与 `--trailer` 组合时仅展示所选 key；与 `--oneline`/`--pretty`/`--format` 互斥，并优先于 `format.pretty`/`log.date` 默认。`--json` 下每个提交带增量 `trailers` 数组（`[{key,value}]`，无合格块时为空数组）；`body` 不变。

### `--since <DATE>`

显示晚于指定日期的提交。支持 `YYYY-MM-DD`、`YYYY-MM-DD HH:MM:SS ±HHMM`、RFC 3339、RFC 2822、ISO 8601 basic 数字偏移（`YYYY-MM-DDTHH:MM:SS±HHMM`）、原始 `<ts> <tz>`、`@<ts>`、Unix 时间戳与相对时间；重复 `--since`/`--after` 按后出现优先。

```bash
libra log --since 2026-01-01
libra log --since 2026-01-01T12:00:00+0530
libra log --since "2 weeks ago"
```

### `--until <DATE>`

显示早于指定日期的提交。接受与 `--since` 相同的日期格式（含 RFC 2822、原始 `<ts> <tz>`、`@<ts>` 与 `YYYY-MM-DDTHH:MM:SS±HHMM`）；重复 `--until`/`--before` 按后出现优先。

```bash
libra log --until 2026-03-01
```

### `--pretty <FORMAT>`

自定义 pretty-print 格式字符串。支持上文列出的同一组占位符，包括 `%b`、`%B`、`%n`、ASCII/control `%xNN`、`%%`、严格 ISO 日期 `%aI` / `%cI`、原始时间戳 `%at` / `%ct`、原始装饰 `%D`、`%m`、`%w(width,indent1,indent2)` 和颜色占位符。

```bash
libra log --pretty="%h - %s (%an)"
libra log --pretty="format:%H %s"
libra log --pretty=%P -1
```

### `--format <FORMAT>`

`--pretty=<FORMAT>` 的别名（Git 的 `--format`）。接受与 `--pretty` 相同的预设名和 `%` 占位符模板。`--oneline`、`--pretty`、`--format` 按命令行顺序后者生效。

```bash
libra log --format="%h %s"
libra log --format=oneline
```

### `--decorate[=<style>]`

在提交旁打印 ref 名称（分支、标签）。样式：`short`（默认）、`full`、`no`。
人类可读输出中的装饰按完整引用名的逆序列出，`HEAD` 位于最前。`HEAD` 只标在它指向的提交上，即使范围、`--reverse` 或 `--skip` 从别处开始。`--json` 的 `refs` 数组保持原有顺序。附注 tag 会沿整条 tag 链剥皮，因此 tag 的 tag 会与内层 tag 一起装饰目标提交；显式 `--format`/`--pretty` 含 `%D`/`%d` 时即使 stdout 不是终端也会请求装饰，且不受 `--decorate=no`/`--no-decorate` 影响（与 Git 一致）。

```bash
libra log --decorate
libra log --decorate=full
```

`log.decorate` 既接受 Git 的装饰样式（`no`、`short`、`full`、`auto`），也接受布尔值：真值（`true`/`yes`/`on`/`1`）等同 `short`，假值（`false`/`no`/`off`/`0`）关闭装饰，无法识别的取值同样关闭装饰且不报错（Git 将样式解析为 0）。命令行 `--pretty=raw` 或 `--format=raw` 会抑制配置装饰；显式 `--decorate=<样式>` 仍然优先，而 `format.pretty=raw` 默认值不会抑制。

`log.excludeDecoration`（可重复）把匹配的引用排除在装饰之外；显式 `--decorate-refs` 会替换该配置过滤。空串值即 Git 的空排除模式：隐藏全部引用但保留 `HEAD` 标记。无值键 `log.excludeDecoration`（经 `-c log.excludeDecoration`、`--file` 或持久配置）会向 stderr 输出与 Git 完全一致的 `error: missing value for 'log.excludeDecoration'`，同时退出码为 `0` 且保留装饰（`LSD-08` / `#951`）；无值键 `log.decorate` 按 `short` 生效（`LSD-07` / `#950`）。

装饰包含远程跟踪引用（`origin/main`），按 Git 顺序排在 tag 之后、本地分支之前。

### `--simplify-by-decoration`

只保留被（过滤后的）装饰引用的提交与仓库根提交，丢弃中间提交；`--decorate-refs`/`--decorate-refs-exclude` 会收窄参与简化的引用集合。

### 装饰颜色

`color.decorate.HEAD`、`color.decorate.branch`、`color.decorate.remoteBranch`、`color.decorate.tag` 分别控制各装饰槽的着色，`color.diff.commit`（旧名 `diff.color.commit`）控制 `commit <id>` 行以及装饰括号与分隔符的颜色。取值遵循 Git 颜色语法：基本色名（`black`…`white`）、`bold`/`dim`/`underline` 等属性、`#rrggbb`、`normal`，或用空格组合；未知取值不着色。默认调色板与 Git 一致（`commit` 黄、`HEAD` 粗体青、分支粗体绿、远程跟踪引用粗体红、标签粗体黄）。

### `--clear-decorations`

清除此前全部 `--decorate-refs`/`--decorate-refs-exclude` 并放开默认装饰命名空间（因此 `refs/notes/*` 装饰会出现）。`log.initialDecorationSet=all` 作为默认值具有相同的放开效果；其它取值被忽略。默认隐藏 `refs/notes/*`，因为 Git 的默认装饰命名空间只有 `HEAD`、`refs/heads/`、`refs/tags/`、`refs/remotes/` 与 `refs/stash`。

### `--no-decorate`

不打印 ref 名称。覆盖 `--decorate`。

```bash
libra log --no-decorate
```

### `--decorate-refs <PATTERN>` / `--decorate-refs-exclude <PATTERN>`

只装饰匹配任一给定模式的 ref，或隐藏匹配任一排除模式的 ref。两个选项都可重复；每个值是一个完整模式（逗号是字面字符），带隐式的 refs/ 前缀，且只匹配完整引用名。含 `*`、`?` 或 `[` 的模式是通配匹配；否则匹配完整引用名或恰好止于 `/` 组件边界的模式前缀。排除优先于包含。`HEAD` 以字面名 `HEAD` 参与同一过滤：只有 `HEAD` 与其指向的分支都通过过滤时才显示 `HEAD -> <branch>`；否则 `HEAD` 单独显示，分支若通过过滤则按自己的排序位置显示。

```bash
libra log --decorate --decorate-refs='tags/*'
libra log --decorate --decorate-refs='heads/aa' --decorate-refs='tags/t1'
libra log --decorate --decorate-refs-exclude='heads/*'
```

迁移说明：依赖旧短名或逗号拆分匹配的模式需要改写，例如 `origin/*` 改为 `remotes/origin/*`，`refs/tags/v1,refs/tags/v2` 改为重复给出两个 `--decorate-refs`。

### `--graph`

log --graph draws Git-style connector rows for merges and forks

log --graph keeps topological order across interleaved dates

按 Git 的列分配规则绘制基于文本的提交历史图形：分叉以 `|/` 汇合，双亲合并输出
`|\`，octopus 合并输出 `*-.` 及其展开行，多行格式（例如 `--format=%s%n%b`）的续行与正文行均补齐当前列前缀（`| `）。`--graph` 在 `--skip` 与 `-n` 截断之前先应用 Git 的拓扑（图）顺序（因此 `--skip` 与 `-n` 对拓扑序列切片而非原始提交者日期序列）：
提交只在其全部子提交之后输出（即使父提交时间戳晚于子提交，或合并分支具有交错的提交者日期）；显式传入多个起点时按输入顺序在图栈上 LIFO 弹出。`--date-order`
与 `--author-date-order` 可接受，但当前复用同一图顺序。

`--all` 从 `refs/` 下的全部引用（本地与远程跟踪分支、tag、`refs/notes/*`）以及
`HEAD` 按引用名顺序播种。Libra 自身的 notes 后端把 notes 存在 SQLite 而非 notes 提交，
因此只有导入的 notes 引用会贡献提交。

```bash
libra log --graph
libra log --oneline --graph
libra log --graph --all
```

### 修订范围（位置参数或 `--range <SPEC>`）

限定提交历史到某个修订范围。范围可**位置式**给出（Git 风格）或用显式 `--range` 标志。支持形式：
- `A..B` — 从 `B` 可达但不可从 `A` 到达的提交。
- `A...B` — 对称差（在 `A` 或 `B` 中但不在其合并基的提交）。
- `^A`（排除）配合一个 include，例如 `^A B`。
- 单个引用，例如 `main` 或 `HEAD~3`。

位置式下，前导参数按解析结果作为 revision，直到第一个非 revision，其后均作 pathspec，故 `log A..B path/` 把范围限定到改动 `path/` 的提交。既是有效 revision 又是现有 path 的裸名会被判为歧义并报错——用 `--range <rev>` 选定 revision。解析不出任何对象、不是现有 path、且不带 pathspec 语法（`:`/`:(...)` magic 或 glob 通配符）的裸 token 视为拼错的 revision：以 `ambiguous argument '<x>': unknown revision or path not in the working tree`（`LBR-CLI-002`，退出码 129）失败，而不是静默退出 0。真实歧义的短对象名以 `short object ID <p> is ambiguous` 加 `The candidates are:` 候选提示失败（`LBR-CLI-003`，退出码 129）。`--` 之后的 token 一律是 pathspec，绝不报错（`log -- <不存在>` 无输出退出 0；`log -- HEAD` 把 `HEAD` 当作路径）。

```bash
libra log main..feature            # 位置式范围
libra log HEAD~3..HEAD src/        # 位置式范围 + pathspec
libra log ^v1.0 HEAD               # 排除 + include
libra log --range main..feature    # 显式标志形式
```

### `--all`

显示从所有本地分支和标签可达的提交，而不是仅从 HEAD。

```bash
libra log --all
libra log --all --oneline
```

### `--reverse`

按反时间顺序输出提交（最旧在前）。

```bash
libra log --reverse
libra log --reverse --oneline
```

### `--author-date-order`

按作者日期而非提交者日期排序（最新在前）。该标志保留全量收集后的作者日期全局排序，不走默认的日期优先遍历，因此限额不会提前停止遍历。Libra 仅按时间戳排序，不附加 Git 的拓扑（“父不先于子”）约束。相对 Libra 的提交者日期遍历，仅当作者日期与提交者日期不一致时才会不同；相对 Git，还会在拓扑约束本应重排提交的地方额外不同。

```bash
libra log --author-date-order
libra log --author-date-order --oneline
```

### `--date-order`

按提交者日期排序（最新在前）。这是 Libra 的默认日期优先遍历，故该标志是 Git 对齐 no-op，选择同一遍历；与 `--author-date-order` 互斥。

```bash
libra log --date-order
libra log --date-order --oneline
```

### `--no-expand-tabs`

不在日志消息中展开 tab。为对齐 Git 而接受的 no-op：Libra 从不展开提交消息中的 tab（逐字打印），故该标志已是默认行为。（Git 的反向标志 `--expand-tabs[=<n>]` 未实现。）

```bash
libra log --no-expand-tabs
```

### `--no-notes`

不显示提交 notes。为对齐 Git 而接受的 no-op：Libra 的 log 从不内联显示 notes，故该标志已是默认行为。（Git 的反向标志 `--notes[=<ref>]` 未实现；读 note 用 `libra notes show <commit>`。）

```bash
libra log --no-notes
```

### `--no-mailmap`

不使用 `.mailmap` 重写 author/committer 身份。为对齐 Git 而接受的 no-op：Libra 的 log 从不应用 mailmap，直接显示记录的原始身份。（Git 的反向标志 `--mailmap` 未实现。）

```bash
libra log --no-mailmap
```

### `--show-signature` / `--no-show-signature`

校验并展示已签名提交的 OpenPGP 或 SSH 签名（末次生效，覆盖级联配置 `log.showSignature`；`CSN-10`）。在 `--json` 下启用时，每条提交记录附带结构化 `signature` 对象。另见 [`libra verify-commit`](verify-commit.md)。

```bash
libra log --show-signature -n 5
libra log --no-show-signature
```

### `--follow <FILE>` / `--no-follow`

Best-effort 跨重命名追踪单个文件历史。路径会从当前目录规范化到仓库根。
`log.follow=true` 时，恰好一个位置路径且它指向现存文件时会自动启用同一遍历；
单一目录仍保持普通目录过滤。`--follow` 与 `--no-follow` 构成后出现优先（last-one-wins，无参数冲突）并优先于配置；`--follow` 生效但路径数不为 1 时以退出码 `128` 失败（`--follow requires exactly one pathspec`）。
该配置同时影响人类输出与 JSON 的提交选择。重命名匹配采用 exact-blob best
effort，修改内容的重命名、复杂/非线性重命名仍不在兼容承诺内。

```bash
libra log --follow src/main.rs
libra log --no-follow src/main.rs
```

### `--parents` / `--children`

在每个提交哈希后追加提交 id。`--parents` 显示每个提交的父 id；`--children` 显示*本次 log 输出中*以它为父的其他提交 id（子映射在已渲染的提交集合上构建，因此不会列出展示范围之外的子提交）。这些 id 使用与提交哈希相同的缩写，出现在 full 和 oneline 格式中。两者互斥。

```bash
libra log --oneline --parents
libra log --children
```

### `-L <RANGE:FILE>`

`-L <start>,<end>:<file>` 追踪行范围的历史：只输出在该范围内发生改动的提交，且每个提交只打印与范围相交的 hunk（头部按 Git 收窄，含尾随定义上下文与创建 hunk 的 `-0,0` 编号）；范围会随历史回推到父提交编号，因此在范围上方插入过行的历史中，更早的提交仍能正确命中。

`-L :<funcname>:<file>` 由文件定义推导范围：从定义行开始，到下一个定义之前结束（支持 Rust `fn`、`def`、`function` 与列首 C 风格签名）。函数名不存在时以 `LBR-CLI-003` 失败，诊断与 Git 同文：`-L parameter '<name>' starting at line 1: no match`；被跟踪文件不存在时同样以 `LBR-CLI-003` 失败，诊断为 `There is no path <file> in the commit`。`-L` 与位置 pathspec 同用会以 `-L<range>:<file> cannot be used with pathspec` 拒绝，与 `--follow` 同用会以 `--follow requires exactly one pathspec` 拒绝（均为 `LBR-CLI-002`）。

```bash
libra log -L 1,10:src/main.rs
libra log -L :parse_line_range:src/command/log.rs
```

### `[PATHS...]`

将 diff 输出限制到指定路径。与 `-p`、`--name-only`、`--name-status`、`--stat` 或 `--shortstat` 一起使用。路径经共享 pathspec 引擎匹配：普通前缀、通配符以及 `:(top)`/`:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)` magic 均可用；`--literal-pathspecs` / `GIT_LITERAL_PATHSPECS` 会将其转为字面匹配。

```bash
libra log -- src/
libra log -p -- src/main.rs tests/
```

## 常用命令

```bash
libra log
libra log -n 5
libra log --oneline --graph
libra log --author alice --since 2026-01-01
libra log --name-status src/
libra --json log -n 1
```

## 人类可读输出

默认人类模式以详细多行格式显示提交：

```text
commit abc1234def5678901234567890abcdef12345678 (HEAD -> main, origin/main)
Author: Test User <test@example.com>
Date:   Sat Mar 30 10:00:00 2026 +0800

    Add new feature
```

Oneline 格式：

```text
abc1234 (HEAD -> main) Add new feature
def5678 Fix bug in parser
```

Graph 格式：

```text
* abc1234 (HEAD -> main) Add new feature
* def5678 Fix bug in parser
|\ 
| * 1234567 Feature branch commit
|/
* 7890abc Initial commit
```

`--quiet` 会抑制所有人类输出。

## 结构化输出

`--json` / `--machine` 返回经过过滤的结构化提交列表：

```json
{
  "ok": true,
  "command": "log",
  "data": {
    "commits": [
      {
        "hash": "abc123...",
        "short_hash": "abc1234",
        "author_name": "Test User",
        "author_email": "test@example.com",
        "author_date": "2026-03-30T10:00:00+08:00",
        "committer_name": "Test User",
        "committer_email": "test@example.com",
        "committer_date": "2026-03-30T10:00:00+08:00",
        "subject": "base",
        "body": "",
        "parents": [],
        "refs": ["HEAD -> main"],
        "files": [
          { "path": "tracked.txt", "status": "added" }
        ]
      }
    ],
    "total": 1
  }
}
```

### Schema 说明

- `-n` 也适用于 JSON 模式
- 仅在未提供 `-n` 时，`total` 反映过滤后的提交数量；使用 `-n` 时始终为 `null`
- `--graph`、`--pretty` 和 `--oneline` 不改变 JSON schema
- `format.pretty` 与 `log.date` 不改变 JSON schema；单个位置路径下的
  `log.follow` 可改变被选中的提交集合
- `--decorate` 只影响人类渲染；JSON 始终返回 `refs` 数组，辅助 ref 元数据以 best-effort 收集
- `files` 始终是结构化变更摘要，永远不包含 patch 文本

## 设计理由

### 位置式修订范围与 `--range` 备选

Git 接受 `git log A..B` 这种位置修订表达式（其后可跟 pathspec）。Libra 已支持该位置形式：`--` 之后的 token 一律是 pathspec——即使命名不了任何文件也绝不报错（`log -- <不存在>` 无输出退出 0），且原本会被当作 revision 的名字在这里只是普通路径（`log -- HEAD`）。`--` 之前，前导参数按解析结果分流为 revision，直到第一个非 revision，其后为 pathspec。分流按解析进行：range 语法 token（`A..B`/`A...B`/`^A`）能解析时为 revision，不能解析但命中现有 path（如 `../file`）或携带 pathspec magic/glob 语法时为 pathspec，否则报错（把拼错的 revision 报为未知 revision/path 并非零退出，而非按不存在的 path 静默过滤）。裸 token 仅在能解析为提交时才是 revision；真实歧义的短对象名直接报出共享歧义诊断而不是被重分类为 path；既是 revision 又是现有 path 的裸名会报歧义。显式 `--range A..B` 标志作为无歧义备选保留，也是强制把与 path 同名的名字当作 revision 的方式。

### `--all` 实现

`--all` 枚举 SQLite `reference` 表中的本地分支和轻量标签，收集其 tip 提交，并遍历这些历史的并集。

### `--reverse`

`--reverse` 收集过滤后的提交并按最旧优先打印。它应用在所有其他过滤之后，因此 `-n` 仍限制结果集大小。

### `--author-date-order`

`--author-date-order` 保留原先的全量收集，并按作者时间戳（最新在前）全局排序。它不走日期优先遍历，`-n` 也不会提前停止。排序仅按时间戳——Libra 不施加 Git 的拓扑约束——故仅当某提交的作者日期与提交者日期不同（如 rebase 或 cherry-pick 后）时才与默认不同。`--reverse` 仍会翻转最终顺序。

### `--date-order`

`--date-order` 选择默认的提交者日期优先遍历。它是 parity no-op（与不带该标志的 `libra log` 同一排序键、同一遍历），与 `--author-date-order` 互斥。

### 日期优先遍历

默认 `libra log` 与 `--date-order` 用优先队列遍历历史，键为提交者时间戳、新的在前。时间戳相同的提交，先被发现的排在前面。没有时钟偏斜、也没有同秒并列时，顺序与全局按时间倒序一致。有偏斜或同秒并列时，顺序与 Git 的日期优先遍历一致，可能不同于全局排序（例如 `M` 时间为 10，父提交 `P1` 为 5、`P2` 为 9，且 `P1` 的父 `A` 与 `P2` 的父 `B` 也是 5，输出为 `M, P2, P1, B, A`）。

`log -n N` 是同一次序下无限额 `log` 的前缀。合格的限额（含 `--skip`）在产出 `skip + N` 笔后停止。下列调用不合格，仍遍历全部可达提交：`--graph`、`--children`、`--reverse`、`--author-date-order`、`--follow`（以及 `log.follow=true` 且恰好解析到一个已存在文件）、`-L`、pathspec、`--author` / `--committer` / `--grep` / `--since` / `--until`、pickaxe（`-S` / `-G`）、`--merges` / `--no-merges` / `--min-parents` / `--max-parents`、`--trailer`、带排除端的修订范围、`--all`，以及多个修订起点。没有 pathspec 时 `log.follow=true` 仍然合格。

合格的 `log -n N` 在父提交入队时加载它们。若缺失的祖先比这个前沿更深，命令会打出已可达的前缀并成功。全量遍历在走到缺失对象时仍然失败。

合格的有限额 log 用本次打印出的提交计算缩写长度，下限为 7。无限额与不合格调用仍用全部可达提交。若 7 位前缀在打印出的提交里唯一、但在全部历史里不唯一，`log --oneline -n N` 的缩写可能短于 `log --oneline`。

`A..B` 这类范围会先遍历排除闭包，再遍历展示的提交。debug 构建把 `LIBRA_TEST_LOG_COMMITS_LOADED_PATH` 指到一个文件时，会记下这次遍历解析过的提交对象数；该数包含排除闭包，因此比 `rev-list A..B --count` 多出闭包的大小。`LIBRA_TEST_LOG_ABBREV_BASIS_COUNT_PATH` 记下参与缩写长度计算的提交数。

### `--follow`

`--follow` 为无值布尔标志（与 `--no-follow` 构成 last-one-wins）：由唯一位置 pathspec 指定被跟踪的文件，跨重命名回溯历史。无路径或多于一个路径以退出码 `128`（`LBR-CLI-002`）拒绝，诊断与 Git 同文：`--follow requires exactly one pathspec`。旧写法 `--follow=<FILE>` 继续可用（等价于 `--follow -- <FILE>`，已在兼容表中登记为有意差异）。

```bash
libra log --follow --oneline -- b.txt
libra log --follow=b.txt --oneline
```

### `--follow`

`--follow` 反向遍历历史，并在重命名处切换到 exact-blob 匹配的父路径。它不能处理复杂目录重命名、内容发生变化/仅相似的重命名或所有非线性历史场景。

### `-L`

`-L` 已被解析和接受；完整的 blame 级行归属尚未实现。当前版本中该标志作为路径过滤。

### 文本渲染的 `--graph`

Libra 将 `--graph` 实现为基于文本的 ASCII/Unicode 图渲染器，类似 Git 内置 graph 输出。与 GUI 工具（GitKraken、SourceTree）或带外部 graph renderer 的 Git `--format` 不同，Libra 的图直接在终端内渲染。这让 CLI 自包含，并确保跨平台输出一致。Graph renderer 处理分支、合并和 octopus merges，绘制父子提交之间的连接线。

### 终端输出

非 TTY（管道/文件）输出不含回车符 `\r`，也不含擦除行序列 `ESC[K`。在真实终端下唯一的差异是终端驱动的 `\n → \r\n` 转换，因此去掉 CR 后可与管道输出逐字节比较。`--color=always` 保留 SGR 着色且不新增擦除序列。

### `--output=<file>`

`--output=<file>` 把人类可读输出写入 `<file>`，stdout 为空。与 `-q`/`--quiet` 同用时（如 `libra log -p -q --output=log.txt`），`-q`/`--quiet` 抑制此前的 diff 标志、将提交头写入 `<file>` 并保持 stdout 为空。已存在的普通文件会被原地覆盖（inode 与权限不变，经已核验的描述符截断，与 Git 的 `xfopen(path, "w")` 一致）；目录目标以 `LBR-IO-002` 失败；最终目标位于仓库元数据目录 `.libra/` 内同样拒绝（含经符号链接或硬链接触及仓库文件的情形；Libra 专有防护，Git 无此限制）。配合全局 `--json` 时，JSON 信封本身写入该文件，stdout 为空。

```bash
libra log --oneline --output=log.txt
```

### 空 `--format=` / `--pretty=`

空格式按 Git 语义逐提交不输出任何字节：`--format=`、`--pretty=` 与 `--format=tformat:` 均输出 0 字节，`--format=format:` 只输出提交之间的换行分隔符；`--stat`/`-p` 仍输出 diff，但不含提交头。

```bash
libra log --format=
libra log --format=format:
```

### `-R`

`-R`（长写法 `--reverse-diff`）交换每个提交 diff 的新旧两侧：标签变为 `diff --git b/<path> a/<path>`，index 哈希互换，hunk 显示反向编辑，与 `git log -R` 一致；它**不**改变提交顺序。

### 装饰颜色

`color.decorate.HEAD`、`color.decorate.branch`、`color.decorate.remoteBranch`、`color.decorate.tag` 分别控制各装饰槽着色，`color.diff.commit`（旧名 `diff.color.commit`）控制 `commit <id>` 行与装饰括号/分隔符；默认调色板与 Git 一致。

### JSON 始终返回 `refs` 数组，不受 `--decorate` 影响

在人类输出中，`--decorate` 控制是否在提交哈希旁显示 ref 名称（分支、标签）。在 JSON 模式中，无论 `--decorate` 标志如何，`refs` 数组总是填充。这一设计选择体现了 JSON 输出应为程序消费者提供最大信息量的原则。解析 JSON 输出的 AI 代理或 CI 工具不应需要记得传 `--decorate` 才能获得 ref 信息。`--decorate` 标志只影响人类渲染层。

## 参数对比：Libra vs Git vs jj

| 参数 / 标志 | Git | jj | Libra |
|---|---|---|---|
| 显示 log | `git log` | `jj log` | `libra log` |
| 限制数量 | `git log -n <N>` | `jj log -n <N>` | `libra log -n <N>` |
| Oneline 格式 | `git log --oneline` | 默认格式为 oneline | `libra log --oneline` |
| 缩写哈希 | `git log --abbrev-commit` | 默认 | `libra log --abbrev-commit` |
| 缩写长度 | `git log --abbrev=<N>` | N/A | `libra log --abbrev <N>` |
| 完整哈希 | `git log --no-abbrev` | `jj log --no-short-hash` | `libra log --no-abbrev` / `--no-abbrev-commit` |
| 显示 patch | `git log -p` | `jj diff -r <rev>`（单独命令） | `libra log -p` / `--patch` |
| 仅名称 | `git log --name-only` | N/A | `libra log --name-only` |
| 名称和状态 | `git log --name-status` | N/A | `libra log --name-status` |
| NUL 路径输出 | `git log -z --name-status` | N/A | `libra log -z --name-status` |
| Diffstat | `git log --stat` | `jj diff --stat -r <rev>` | `libra log --stat` |
| 简短 diffstat | `git log --shortstat` | 无 | `libra log --shortstat` |
| 按作者过滤 | `git log --author=<pat>` | `jj log --author <pat>`（revset） | `libra log --author <pat>` |
| Since 日期 | `git log --since=<date>` | Revset 表达式 | `libra log --since <date>` |
| Until 日期 | `git log --until=<date>` | Revset 表达式 | `libra log --until <date>` |
| 自定义格式 | `git log --pretty=<fmt>` / `--format=<fmt>` | `jj log -T <template>` | `libra log --pretty <fmt>` / `--format <fmt>` |
| Decorate refs | `git log --decorate` | 始终显示 | `libra log --decorate` |
| 不 decorate | `git log --no-decorate` | N/A | `libra log --no-decorate` |
| Graph 视图 | `git log --graph` | `jj log`（默认有 graph） | `libra log --graph` |
| 所有 refs | `git log --all` | `jj log -r 'all()'` | `libra log --all` |
| 仅分支 | `git log --branches` | `jj log -r 'branches()'` | N/A |
| 仅远程 | `git log --remotes` | `jj log -r 'remote_branches()'` | N/A |
| 修订范围 | `git log A..B` | `jj log -r 'A..B'` | `libra log A..B`（位置式）或 `libra log --range A..B` |
| Grep 消息 | `git log --grep=<pat>` | Revset `description()` | `libra log --grep <pat>` |
| 大小写不敏感 grep | `git log -i --grep=<pat>` | N/A | `libra log -i --grep <pat>` |
| 反向 grep | `git log --invert-grep --grep=<pat>` | N/A | `libra log --invert-grep --grep <pat>` |
| 路径过滤 | `git log -- <paths>` | N/A（使用 revset） | `libra log -- <paths>` |
| 反向顺序 | `git log --reverse` | `jj log --reversed` | `libra log --reverse` |
| 作者日期顺序 | `git log --author-date-order` | N/A | `libra log --author-date-order`（全量作者日期排序） |
| 日期顺序 | `git log --date-order` | N/A | `libra log --date-order`（parity no-op；提交者日期优先遍历） |
| 追踪重命名 | `git log --follow <file>` | N/A | `libra log --follow <file>` |
| 仅 merge commits | `git log --merges` | N/A | N/A |
| 仅 first parent | `git log --first-parent` | N/A | `libra log --first-parent` |
| 结构化 JSON 输出 | N/A | N/A | `--json` / `--machine` |
| 错误提示 | 最少 | 最少 | 每种错误类型都有可操作提示 |

## 错误处理

| 场景 | 错误码 | 退出码 | 提示 |
|----------|-----------|------|------|
| 仓库外部 | `LBR-REPO-001` | 128 | -- |
| 空分支或空 HEAD | `LBR-REPO-003` | 128 | "create a commit first before running 'libra log'" |
| 无效日期参数 | `LBR-CLI-002` | 129 | -- |
| 无效 `--decorate` 选项 | `LBR-CLI-002` | 129 | -- |
| `--all-match` 传入值 | `LBR-CLI-002` | 129（Git：128） | Libra：`error: unexpected value '1' for '--all-match' found; no more were expected`；Git：`fatal: unrecognized argument: --all-match=1` |
| 无效 `--grep` 模式（多个无效模式时报告第一个） | `LBR-CLI-002` | 129（Git：128） | Libra：`fatal: invalid --grep pattern '<pattern>': …`；Git：`fatal: command line, '<pattern>': …` |
| `--no-abbrev` 传入值 | `LBR-CLI-002` | 129 | -- |
| name 输出选项与生效中的 `-s`/`--no-patch` 冲突，或两个 name 选项仍同时生效 | `LBR-CLI-002` | 129 | -- |
| 无效对象名 | `LBR-CLI-003` | 129 | "check the revision name and try again" |
| 无法解析的位置 revision（拼写护栏） | `LBR-CLI-002` | 129 | "unknown revision or path not in the working tree" |
| 歧义短对象名 | `LBR-CLI-003` | 129 | "The candidates are: ..."（每个候选一行 `<abbrev> <type>`） |
| 损坏的 commit/tree/blob | `LBR-REPO-002` | 128 | -- |
| 无法读取历史对象 | `LBR-REPO-002` | 128 | -- |

## 兼容性说明

- `--branches` 和 `--remotes` 尚未实现
- `--all` 遍历本地分支和轻量标签；远程跟踪引用和 stash 不包含在内
- 修订范围语法支持位置式 `git log A..B`/`A...B`/`^A`（以及显式 `--range A..B`/`A...B`）。`--` 之后的 token 一律是 pathspec、绝不报错；`--` 之前按解析结果分流：解析不出任何对象、不是现有 path、且不带 pathspec 语法的 token 视为拼错的 revision，以退出码 129（`LBR-CLI-002`）失败，绝不再静默退出 0；真实歧义的短对象名报共享候选诊断（`LBR-CLI-003`，129）
- `--follow` 使用 best-effort 重命名检测，可能遗漏复杂重命名
- `-L` 已被接受，但尚未提供 blame 级行精度
- `--reverse` 已支持
- `--author-date-order` 保留全量作者日期排序（仅时间戳；无拓扑约束；限额不提前停止）
- `--date-order` 是默认提交者日期优先遍历的 parity no-op
- 合格的 `log -n N` 是无限额 `log` 的前缀，缩写取自本次打印的提交（下限 7）。偏斜或同秒历史按发现顺序输出；比限额前沿更深的缺失祖先不再使该命令失败
- jj 的 log 使用模板语言（`-T`）进行格式化；Libra 使用 Git 兼容的 `--pretty` 格式字符串
- 在 JSON 模式中，`files` 包含结构化变更摘要；JSON 输出永远不包含 patch 文本


> 支持 `--separate-git-dir` 指针布局：当 `<worktree>/.libra` 是指向 `<dir>` 的 `gitdir:` 指针文件（由 `libra clone --separate-git-dir` 创建）时，本命令会解析真实元数据目录并读取 `<dir>/libra.db` 与 `<dir>/objects`，而不是 `<worktree>/.libra`。


## 分页器优先级（Wave AC `LSD-11`）

- 交互分页遵循 Git 优先级 `GIT_PAGER` > `core.pager` > `PAGER` > 默认 `less`，未设置时默认注入 `LESS=FRX` 与 `LV=-c`，解析为 `""` 或 `"cat"` 时绕过分页器。
- 在 Windows 上，解析后的分页器命令按 Windows 命令行规则拆分，并通过 `PATH`/`PATHEXT` 解析可执行文件，不经过 `sh` 或 `cmd.exe`。默认 `less` 无法解析或启动时会尝试 `more`；auto 模式在无法启动分页器或 stdout 非 TTY 时回退为直接写入 stdout，而 `LIBRA_PAGER=always` 会传播显式分页器启动失败，不会静默吞掉。

## Wave AD 补充说明（`DFP-15`、`LSD-09`、`LSD-10`、`LSD-14`、`LSD-16`）

- 与 `diff`/`show` 统一支持 `--color-moved`（`blocks`/`dimmed-zebra`/`zebra`/`plain`、`diff.colorMoved`、`MIN_ALNUM_COUNT=20` 回退；`DFP-15`）。
- `--simplify-by-decoration` 改为迭代 Kahn 拓扑排序与父提交重写、先筛选后截断（pre-limit）并支持隐藏引用过滤（`LSD-09`）。
- 装饰解析新增 `ReferenceKind::Other` 与 `Stash`，按从左到右命令行顺序处理 `--clear-decorations`（清除之前、保留之后的装饰选项），并对非法 `log.initialDecorationSet` fail-closed（`LSD-10`）。
- 支持 `color.decorate.stash`、`color.decorate.grafted`、规范 SGR 顺序以及 `refs/stash` 与 grafted 装饰（`LSD-14`）。
- `-L` 支持 `+count`/`-count` 行数范围、基于树的 EOF 与无法追踪校验，并新增 `--full-diff`（与 `-L` 组合时在路径解析前以退出码 128 拒绝；`LSD-16`）。
## Wave AE 补充说明（`DFP-28`）

- `libra log -p` 接入按驱动配置的 `diff.<driver>.xfuncname` 与 `diff.<driver>.funcname` 块头函数名规则。
## Wave AF 补充说明（`CSR2-03`、`LSD-03`、`LSD-19`、`LSD-21`..`LSD-26`）

- **合并差异着色与移动行（`LSD-03`、`LSD-25`）**：支持着色 `log --cc -p --stat --color-moved`（排序列对齐 `--stat` 与 `blocks`/`zebra`/`dimmed-zebra`），新增 `--no-color-moved-ws`（`DEFER-DIFF-14`）。
- **差异格式与行前缀选项（`LSD-19`、`LSD-21`、`LSD-22`）**：新增 `--summary`、`--line-prefix`、`--binary`、`--inter-hunk-context`、`--output-indicator-{new,old,context}` 与 `--full-diff`；对齐 `--word-diff*` + `-L` / `--no-prefix` / 根提交；`-L` 前置拒绝不兼容差异格式（exit `128`）。
- **对象过滤、反转与 `-L`（`CSR2-03`、`LSD-23`、`LSD-24`、`LSD-26`）**：`--find-object` 支持缩略 OID/spec 并对非 blob/tree 退出 `128`；`-R` 支持真实输入反转（含 `-L -R`）；`-L` 修复未出生 orphan 仓（`TC-1787`）、精确改名与清洁合并跳过；`--diff-filter` 贯通全模式与根提交并对未知类别退出 `129`。

## Wave AG 补充说明（`GAW-05`、`LSD-07`、`LSD-08`、`LSD-27`）

- **无值装饰配置（`LSD-07`、`LSD-08`）**：无值 `log.decorate` 解析为 `short`（`#950`）；无值 `log.excludeDecoration` 向 stderr 输出 Git 同文 `error: missing value for 'log.excludeDecoration'`，退出 `0` 且保留装饰（`#951`）。
- **Reflog 遍历与 `GIT_REFLOG_ACTION`（`LSD-27` / `#1040`）**：SQLite 与 Redb 双后端 reflog 写入全面遵守 `GIT_REFLOG_ACTION` 并对齐 Git 的 rebase `%gs` 文本（`TC-3456` 按 Option B / `ADR-I1040-03` 验收通过）。
- **非提交父对象诊断（`GAW-05` / `#670`）**：遇到非提交父对象时输出与 Git 对齐的 `"not a commit"` 诊断（`TC-3498` / `t6102#8`）。

## Wave AH 补充说明（`LSD-15`、`CSN-04`）

- **替换装饰与 `GIT_REPLACE_REF_BASE`（`LSD-15` / `#960`）**：全局遵循 `GIT_REPLACE_REF_BASE`，并使用 `color.decorate.grafted` 为 `(replaced)` 标记着色（`TC-1735`/`TC-1736`）。
- **提交编码转码输出（`CSN-04` / `#762`）**：经由 `RawCommit` 安全解析带 `encoding <charset>` 头的提交并按 `i18n.logOutputEncoding`（默认 UTF-8）转码显示。
