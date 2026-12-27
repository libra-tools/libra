# `libra show`

显示提交、标签、树、blob，或 `REV:path` 引用的 blob。

### `--diff-filter=[ACDMRTUXB*]`

只显示状态匹配过滤字母的文件；小写字母表示排除该状态，若某提交的所有文件都被过滤掉则完全不输出（无提交头、无补丁）。过滤经共享 diff 引擎执行，与 `libra diff --diff-filter` 一致；未知字母以 `LBR-CLI-002` 拒绝。

```bash
libra show --diff-filter=M --name-status HEAD
libra show --diff-filter=A HEAD
```

### `--textconv` / `--no-textconv`

提交 diff 默认执行 `diff.<driver>.textconv` 过滤器（驱动来自 `.gitattributes`），因此 `show` 与 Git 一样显示转换后的内容。`--textconv` 显式声明该默认，`--no-textconv` 关闭（后写者胜出）；两者都委派给共享 diff 引擎，正文与同选项的 `libra diff` 一致。过滤器失败或缺失时以 `LBR-IO-001` fail-closed。

在 Windows 上，`show` 和 `diff` 优先使用 Git for Windows 的 `sh.exe` 执行 textconv 命令。找不到 `sh.exe` 时回退到 `cmd.exe`。过滤器以单个参数接收临时文件路径。

```bash
libra show --textconv HEAD
libra show --no-textconv HEAD
```

### `--color-moved[=<mode>]` / `--color-moved-ws=<modes>`

`show` 与 `libra diff --color-moved` 一致地为移动行着色（删除侧粗体洋红、新增侧粗体青）；`--no-color-moved` 取消先前标志（后写者胜出），`--color-moved-ws` 选择匹配移动行的空白规则。`--color-moved` 与 `--color-moved-ws` 均在渲染前前置校验，非法取值以 `LBR-CLI-002` 拒绝。当同时启用 `--word-diff`、`--color-words` 或 `--word-diff-regex` 时，`--color-moved` 在普通提交、根提交和带 pathspec 过滤的调用上均不生效（`show --color-moved --word-diff` 与 `show --word-diff` 逐字节一致，对齐 Git）。

```bash
libra show --color=always --color-moved HEAD
libra show --color=always --color-moved --word-diff HEAD
```

### `--word-diff[=<mode>]` / `--word-diff-regex` / `--color-words`

`show` 的补丁正文可用与 `libra log -p` 相同的词级 diff 选项：默认 `plain`，另有 `porcelain`/`color`/`none`；`--word-diff-regex=<re>` 指定分词正则，`--color-words[=<re>]` 是彩色简写（优先于 `--word-diff=plain`）。均在普通提交、根提交和带 pathspec 过滤的调用上复用共享 diff 渲染器，字节与 `libra diff` 一致；非法模式以 `LBR-CLI-002` 拒绝。

```bash
libra show --word-diff HEAD
libra show --color=always --color-words HEAD
```

### `--patience` / `--anchored=<text>`

`--patience` 用 patience 算法渲染补丁；可重复的 `--anchored=<text>` 以包含 TEXT 的行为锚点。两者在普通提交、根提交和带 pathspec 过滤的调用（`libra show --patience --anchored=<text> <rev> -- <path>`）上统一转发到共享 `libra diff` 引擎，补丁主体与同一提交的 `libra diff --patience`/`--anchored=<text>` 一致。

```bash
libra show --patience HEAD
libra show --patience --anchored=keep HEAD -- src/
```

## 概要

```
libra show [OPTIONS] [OBJECT] [-- <PATHS>...]
```

## 说明

`libra show` 解析单个对象引用并渲染其内容。默认目标是 `HEAD`。它理解 commit-ish 引用（`HEAD~2`、分支名、标签名）、原始 SHA-1 哈希，以及用于从给定修订的树中提取特定 blob 的 `REV:path` 语法。

In show, colons inside a ^{/pattern} search are not path separators, and a :/pattern search names a commit, so format.pretty applies as in Git.

对于提交，输出包含头部（作者、提交者、日期、消息），随后是 unified diff（“patch”），其 hunk 头（`@@ ... @@ <func>`）使用默认函数头规则附带函数上下文（`show` 不读取按路径 diff driver 的 `diff.<driver>.xfuncname`，`DEFER-DIFF-15`）。`--no-patch`、`--stat` 和 `--name-only` 等标志控制显示多少 diff 上下文。对于附注标签，会先打印 tagger 元数据和消息，然后打印目标对象。树会列出其条目，blob 会打印文本内容（或二进制摘要）。

当 stdout 被管道连接且下游命令提前退出时，`libra show` 会静默正常结束，不打印 panic/backtrace 或 `Broken pipe` 诊断。

### 修订路径与索引 Blob

show normalizes ./ in revision paths before the tree lookup

只有以 `./` 或 `../` 开头的 `<rev>:<path>` 才会按当前工作目录解析并折叠内部 `.`/`..`；不带前缀的中间 `..` 保持字面查树。任何越出工作树的 `./` 或 `../` 路径会在解析修订与查树之前以非零退出失败（`LBR-CLI-003`）且 stdout 为空。

show :path reads the index blob

`:<path>`、`:0:<path>` 与 `:./<path>` 直接读取索引中的暂存 blob。路径缺失、stage 不匹配或越界路径均以 `LBR-CLI-003` 返回真实索引诊断（不再改写为 `bad revision`）；索引加载失败（包括被截断或损坏的 `.libra/index`）统一报告 `LBR-IO-001`（不宣称该路径返回 `LBR-REPO-002`）。

### `--quiet` 与显式格式

show --quiet with --format still prints the format and suppresses the diff

在 `--quiet` 模式下，`libra show` 先完整执行校验（包括补丁/对象检查），校验失败时以非零退出且 stdout 为空；校验通过后，仅当目标为提交且命令行显式给出 `--format`、`--pretty`（含 `--pretty=medium`）或 `--oneline` 时打印格式化提交头并抑制 diff——即便同时指定 `--stat`、`--name-only`、`--name-status`、`--raw` 或 `--patch-with-stat` 也只打印提交头（与 Git 的有意差异：Git 下显式 diff 选项可重新启用 diff 或报错）。无显式格式（含仅配置 `format.pretty`）以及附注标签、树和 blob 在 `--quiet` 下 stdout 均为空。

### 默认布局

默认头部在 `Date:` 行与缩进的提交消息之间保留一个空行。`--oneline`、`--pretty`、
`--format` 按命令行顺序后者生效。

### 树对象

`libra show <tree-ish>` 接受树 id、`<rev>^{tree}` 或 `<rev>:<dir>`，输出 Git 的简洁
树形式：`tree <用户给出的名字>`、空行，然后按树顺序每行一个条目名；子树带尾部
`/`（如 `dir1/`），列表不递归。`--json` 仍保留 `{mode, object_type, hash, name}`
的完整条目结构。

```bash
libra show 'HEAD^{tree}'
libra show HEAD:dir1
libra show <tree-oid>
```

使用 `--pretty=format:<模板>` / `--format=format:<模板>` 时，若其后没有补丁或 `--stat` 输出（`--no-patch`），模板渲染结果即全部输出，不再追加多余终止换行（例如无正文提交上的 `libra show -s --pretty=format:%b HEAD` 恰为 0 字节，`libra show --no-patch --pretty=format:%B` 与 Git 2.56.0 逐字节一致、不附带额外尾换行）；其后有补丁或统计块时保留分隔换行。`tformat:` 与裸模板/命名预设保持结尾换行。

## 选项

| 标志 | 短选项 | 说明 |
|------|-------|-------------|
| `<OBJECT>` | | 对象名（提交、标签、树、blob）或 `<object>:<path>`。默认为 `HEAD`。 |
| `--no-patch` | `-s` | 跳过 patch 输出，只显示对象元数据。 |
| `--oneline` | | `--pretty=oneline` 的简写，在一行中打印哈希和主题。 |
| `--pretty <FORMAT>` | | 以预设（`oneline`、`short`、`full`、`fuller`、`reference`、`raw`）或 `%` 占位符模板（`format:`/`tformat:`/裸模板）格式化 commit header。复用 `libra log --format` 的同一组自定义占位符，包括 `%b`、`%B`、`%n`、ASCII/control `%xNN`、`%%`、`%aI`、`%cI`、`%at`、`%ct`、`%D`、`%m` 和颜色占位符。 |
| `--format <FORMAT>` | | `--pretty=<FORMAT>` 的别名（Git 的 `--format`）。`--oneline`、`--pretty`、`--format` 按命令行顺序后者生效。 |
| `--date <FORMAT>` | | 选择人类日期格式（`default`、`short`、`iso`、`iso-strict`、`rfc`、`unix` 或 `raw`），覆盖 `log.date`。 |
| `--abbrev-commit` | | 把默认 header 的 commit 对象名缩写为 7 位前缀。 |
| `--no-abbrev-commit` | | 显示完整（未缩写）commit 对象名，撤销先前的 `--abbrev-commit`（最后出现者生效）。完整哈希是默认，故单独使用时为 no-op。 |
| `--name-only` | | 只显示已更改文件名（没有 diff hunk）。 |
| `--name-status` | | 显示已更改文件名，并以 `A`/`M`/`D` 状态字母为前缀。 |
| `--raw` | | 以原始 diff 格式 `:<old-mode> <new-mode> <old-sha> <new-sha> <status>\t<path>`（对象 id 缩写 7 位）显示而非 patch，类似 `git show --raw`。 |
| `--stat` | | 显示与 `log --stat` / `diff --stat` 相同的 Git 风格 diffstat（每文件条形行加 `N files changed, X insertions(+), Y deletions(-)`）。 |
| `--patch-with-stat` | | 先显示 diffstat 块，再显示完整 patch（Git 对 `-p --stat` 的旧式同义词）。 |
| `--summary` | | 显示创建/删除文件的精简摘要（mode 与路径），类似 `git show --summary`。仅含创建/删除文件，不做 rename/copy 检测。 |
| `--no-expand-tabs` | | 不在提交消息中展开 tab。接受式 no-op：Libra 的 show 逐字打印 tab。 |
| `--no-notes` | | 不显示提交 notes。接受式 no-op：Libra 的 show 从不内联显示 notes。 |
| `--no-mailmap` | | 不应用 `.mailmap`。接受式 no-op：Libra 的 show 显示记录的原始身份。 |
| `--show-signature` | | 校验并展示已签名提交的 OpenPGP 或 SSH 签名（覆盖 `--no-show-signature` 与 `log.showSignature`；`--json` 输出同步附带 `signature` 对象；`CSN-10`）。 |
| `--no-show-signature` | | 不展示已签名提交的签名校验输出，覆盖 `--show-signature` 与 `log.showSignature`（末次生效；`CSN-10`）。 |
| `<PATHS>...` | | 将输出限制为匹配路径（提交 diff 的 pathspec 过滤器）。经共享 pathspec 引擎匹配（普通前缀、通配符与 `:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)`）；使用 `--` 且无 revision 时隐含 `HEAD`。 |

### 示例

```bash
# 显示最新提交及完整 patch
libra show HEAD

# 只显示标签元数据（无 diff）
libra show --no-patch v1.0.0

# 显示某个修订中的特定文件
libra show HEAD:src/main.rs

# 提交的一行摘要
libra show --oneline abc1234

# 仅 diff 统计
libra show --stat HEAD~1

# 将 diff 限制到子目录
libra show HEAD -- src/command/
```

## 常用命令

```bash
libra show                          # 显示 HEAD 提交和 patch
libra show HEAD~3                   # 显示祖先提交
libra show -s v2.0.0                # 只显示标签元数据
libra show HEAD:Cargo.toml          # 打印 HEAD 中的文件
libra show --name-only HEAD         # 列出已更改文件
libra show --name-status HEAD       # 列出已更改文件及 A/M/D 状态
libra show --stat HEAD              # diff 统计
libra show --patch-with-stat HEAD   # 先 diffstat 再完整 patch
libra show --summary HEAD           # 创建/删除文件 mode 摘要
libra --json show HEAD              # 结构化 JSON 输出
```

## 人类可读输出

人类模式保留现有呈现：

- 提交：头部加可选 patch / stat / name-only 输出
- 附注标签：标签元数据，随后是目标对象
- 树：树条目列表
- Blob：文本内容或二进制摘要
- `--quiet`：先验证目标对象；若目标为提交且显式指定 `--format`、`--pretty` 或 `--oneline`，仅打印格式化提交头并抑制 diff；其余情形 stdout 为空
- 人类输出使用共享分页器策略；传递全局 `--no-pager` 强制直接 stdout

## 结构化输出（JSON 示例）

`data.type` 决定 schema。可能值：`commit`、`tag`、`tree`、`blob`。

### Commit

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "commit",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "short_hash": "abc1234",
    "author_name": "Alice",
    "author_email": "alice@example.com",
    "author_date": "2026-04-01T10:00:00+00:00",
    "committer_name": "Alice",
    "committer_email": "alice@example.com",
    "committer_date": "2026-04-01T10:00:00+00:00",
    "subject": "feat: add new feature",
    "body": "",
    "parents": ["def456..."],
    "refs": ["HEAD -> main"],
    "files": [
      { "path": "tracked.txt", "status": "added" }
    ]
  }
}
```

### Tag

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "tag",
    "tag_name": "v1.0.0",
    "tagger_name": "Alice",
    "tagger_email": "alice@example.com",
    "tagger_date": "2026-04-01T10:00:00+00:00",
    "message": "Release v1.0.0",
    "target_hash": "abc1234def5678901234567890abcdef12345678",
    "target_type": "commit"
  }
}
```

### Tree

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "tree",
    "entries": [
      { "mode": "100644", "object_type": "blob", "hash": "abc123...", "name": "README.md" },
      { "mode": "040000", "object_type": "tree", "hash": "def456...", "name": "src" }
    ]
  }
}
```

### Blob

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "blob",
    "hash": "abc123...",
    "size": 1024,
    "is_binary": false,
    "content": "fn main() { ... }"
  }
}
```

说明：

- Commit JSON `refs` 是 best-effort 装饰元数据；无关分支/标签行不再阻塞 `show`
- 人类 `--quiet` 会先验证目标对象；仅提交配合显式 CLI 格式（`--format`/`--pretty`/`--oneline`）输出提交头并抑制 diff，其余情形（裸 `--quiet`、仅配置 `format.pretty`、附注标签、树、blob）输出为空且不初始化分页器
- Commit patch / stat 路径保持严格：损坏的历史 blob 会以 `LBR-REPO-002` 失败，而不是回退到工作树内容

## 设计理由

### 为什么支持 `REV:path` 语法？

`REV:path` 记法（例如 `HEAD:src/main.rs`）是 Git 中最有用的惯用法之一，因为它允许用户和工具在历史中的任意时间点检索任意文件，而无需 checkout 整个提交。对 AI 代理来说这尤其有价值：代理可以读取特定修订上的特定文件，以跨分支或时间比较实现，而不修改工作树。Libra 保留此语法以实现完整 Git 兼容性，也因为它自然映射到 Libra 已执行的内部 tree-walk 操作。

### `--pretty` / `--format` 与结构化 JSON

`--pretty=<fmt>` 及其别名 `--format=<fmt>` 以 `oneline` 预设或 `%` 占位符模板（`format:`/`tformat:`/裸模板）渲染 commit header，复用 `libra log` 的 formatter。命名预设 `short` / `full` / `fuller` / `reference` / `raw` 已单独渲染（结构对齐 Git 预设），`medium` 映射默认格式并保留完整 commit id（这与 `--raw` diff 格式不同——见 `--raw` 选项，它选择原始 `:<old-mode> <new-mode> …` diff 格式而非预设）。未显式提供 `--oneline`、`--pretty` 或 `--format` 时，`format.pretty` 为人类 commit header 提供默认值；`log.date` 同样提供日期默认值，显式 `--date` 优先。两键使用严格 local→global→system 级联；无效值/读取失败会在 commit/tag 输出前以 `LBR-CLI-002`/`LBR-IO-001` 失败。tree、blob、`REV:path`、quiet 验证与结构化 JSON 不读取这两项 commit 展示默认。对程序消费者，仍推荐 `--json`：它在类型良好、按类型判别的 schema 中提供每个字段（类型化字段而非字符串解析），避免格式字符串的脆弱性。

### 为什么使用类型感知 JSON schema？

`data.type` 判别器（`commit`、`tag`、`tree`、`blob`）意味着 JSON 消费者可以按类型 switch，并只访问该对象类型存在的字段。这比包含许多 nullable 字段的扁平 schema 更符合人体工程学，也镜像 Git 自身的对象模型。每个变体只携带有意义的字段（例如 `tagger_name` 只出现在标签中，`parents` 只出现在提交中），从而消除代理工具中“字段为 null 但我预期它存在”这一类 bug。

## 参数对比：Libra vs Git vs jj

| 功能 | Libra | Git | jj |
|---------|-------|-----|----|
| 默认目标 | `HEAD` | `HEAD` | N/A（`jj show` 已移除；使用 `jj log -r @`） |
| `REV:path` 语法 | 是 | 是 | 否（使用 `jj file show -r REV path`） |
| `--no-patch` / `-s` | 是 | 是 | N/A |
| `--oneline` | 是 | 是 | N/A（使用 `jj log --template`） |
| `--name-only` | 是 | 是 | N/A |
| `--name-status` | 是 | 是 | N/A |
| `--stat` | 是 | 是 | N/A（`jj diff --stat -r REV`） |
| `--patch-with-stat` | 是 | 是 | N/A |
| `--pretty` / `--format` | 是（命名预设 + `%` 模板） | 是 | 否（使用模板） |
| `--abbrev-commit` | 是 | 是 | N/A |
| `--quiet` | 是（先验证；提交配合显式格式仅输出提交头、抑制 diff） | 是（抑制 diff；显式 diff 选项可重新启用或报错） | N/A |
| JSON 输出 | `--json`，带类型 schema | 无 | 无 |
| Pathspec 过滤 | 是（尾随 `<PATHS>...`） | 是 | 否（使用 `jj diff --from/--to`） |
| 感知标签的显示 | 自动检测附注标签 | 自动检测附注标签 | 无标签对象 |

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 仓库外部 | `LBR-REPO-001` | 128 |
| 无效修订或缺失路径 | `LBR-CLI-003` | 129 |
| 无法读取对象 | `LBR-REPO-002` | 128 |


## 签名校验与分页器（Wave AC `CSN-10`、`LSD-11`）

- `--show-signature` / `--no-show-signature`（末次生效）与级联配置 `log.showSignature` 校验 OpenPGP/SSH 提交签名（与 [`libra verify-commit`](verify-commit.md) 共享引擎）；开启签名展示时 `--json` 附带结构化 `signature` 对象（`CSN-10`）。
- 交互分页遵循 Git 优先级 `GIT_PAGER` > `core.pager` > `PAGER` > 默认 `less`，未设置时注入 `LESS=FRX` 与 `LV=-c`，解析为 `""` 或 `"cat"` 时绕过分页器（`LSD-11`）。

## Wave AD 补充说明（`DFP-15`、`LSD-06`）

- 统一支持与 `diff`/`log` 共享的 `--color-moved`（`blocks`/`dimmed-zebra`/`zebra`/`plain`、`diff.colorMoved` 与 `MIN_ALNUM_COUNT=20` 回退语义；`DFP-15`）。
- 支持对原始二进制 `<rev>:<path>` blob 使用 `--textconv` / `--no-textconv`（`TC-1332` / `TC-1333`；`LSD-06`）。
## Wave AE 补充说明（`DFP-28`）

- 渲染提交补丁时接入按驱动配置的 `diff.<driver>.xfuncname` 与 `diff.<driver>.funcname` 块头函数名规则。
## Wave AF 补充说明（`LSD-22`、`LSD-25`、`LSD-26`）

- 新增 `--full-diff` 与 `--no-color-moved-ws`（支持 `blocks`/`zebra`/`dimmed-zebra` 移动行着色，`DEFER-DIFF-14`）。
- 全模式按文件应用 `--diff-filter`（覆盖根提交、含连字符过滤器值与未知类别 exit-`129` 诊断）。

## Wave AH 补充说明（`CSN-04`、`GIC-02`）

- **提交编码与路径引号**：经由 `RawCommit` 按 `i18n.logOutputEncoding` 转码带 `encoding <charset>` 头的提交（`CSN-04` / `#762`），并遵循级联 `core.quotePath` 配置（`GIC-02` / `#557`）。
