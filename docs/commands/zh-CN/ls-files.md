# `libra ls-files`

列出索引中的已跟踪条目以及工作区中的未跟踪路径。

## 用法

```bash
libra ls-files [OPTIONS] [pathspec]...
```

## 说明

`libra ls-files` 会读取 Libra 的索引和工作区，并输出仓库路径；它不会修改
refs、索引、工作区或对象存储。未提供状态筛选时，默认使用 cached 视图，
因此即使工作区副本已经修改或删除，已跟踪路径仍会被列出。

当前公开兼容面支持 cached 列表、modified / deleted 过滤、stage 样式输出、
未跟踪文件列表、通过 `--others --exclude-standard` 基于 Git/Libra ignore 来源
的过滤、通过 `-i` / `--ignored` 只列出被忽略的集合（`-i -o` 列出被忽略的未跟踪文件、
`-i -c` 列出匹配 exclude 模式的已跟踪文件）、仓库内 pathspec 过滤、`--error-unmatch`、通过 `-z`
输出 NUL 分隔文本记录、通过 `-t` 输出状态标签，以及通过 `-u` / `--unmerged`
只列出冲突条目。无显式 pathspec 时只列出当前目录子树，并按 cwd 相对路径输出；`--full-name` 改为输出仓库根相对路径，但不扩大该隐式作用域。显式选中的 cwd 外条目输出为 `../…`。

intent-to-add 条目（`libra add -N`）在列表层面就是普通 stage-0 索引条目：
`ls-files -s` 输出 mode `100644`、规范空 blob
`e69de29bb2d1d6434b8b29ae775ad8c2e48c5391` 与 stage `0`，与 Git 一致。

已跟踪符号链接在 `--deleted` 和 `--modified` 下按链接本身检查：dangling symlink 仍被视为存在，不会列为删除；链接目标变化会列为 modified。

Pathspec 会相对于调用命令时的当前工作目录解析，而不是强制相对于仓库根目录。
它既支持精确文件匹配、目录前缀过滤和默认通配符，也支持共享 pathspec 引擎的
`:(top)`、`:(exclude)`、`:(icase)`、`:(literal)`、`:(glob)` magic；子目录中使用
`:(icase)` 时保持当前目录（cwd）字面前缀，仅对 pathspec 本体折叠大小写；若 pathspec
解析到仓库外，则会报错。索引 v4 sparse-directory 折叠条目（`--sparse`）与 resolve-undo 仍未公开；由 [`libra sparse-checkout`](sparse-checkout.md) 或 `update-index --skip-worktree` 写入的 `skip-worktree` 条目按下方规则展示。

skip-worktree 条目（见 [`update-index`](update-index.md)）会出现在普通、`-t` 与
`-v` 列表中并标为 `S`，但会被 `-d` 与 `-m` 排除（Git 不会为它们读取工作树）。

当 stdout 被管道连接且下游命令提前退出时，`libra ls-files` 会静默正常结束，不打印 panic/backtrace 或 `Broken pipe` 诊断。

## 选项

| 选项 | 说明 |
|------|------|
| `--cached` | 显示 cached 索引条目；在没有状态筛选时这是默认行为。 |
| `--deleted`、`-d` | 显示工作区文件已缺失的已跟踪路径。 |
| `--modified`、`-m` | 显示工作区内容哈希与索引不同的已跟踪路径。 |
| `--stage` | 以 stage 样式输出记录；若存在冲突阶段也会显示。 |
| `-s` | stage 样式输出的短别名：`<mode> <object> <stage>\t<path>`。 |
| `--abbrev[=<n>]` | 在 `-s`/`--stage` 输出里把对象名截断为 `<n>` 位 hex。bare `--abbrev` 即 7；`--abbrev=<n>` 指定长度（取值必须用 `=` 形式，故 bare `--abbrev` 不会吞掉后续 pathspec）。Libra 定长截断而非计算最短唯一前缀。 |
| `-t` | 在每行路径前加状态标签：`H`（cached）、`R`（removed/deleted）、`C`（modified/changed）、`?`（other/untracked）、`M`（unmerged）、`S`（skip-worktree）。未合并路径不会被隐藏；stage 1/2/3 每个条目都会按 `M <path>` 输出，与 Git 的冲突可见性一致。skip-worktree 条目始终标 `S`，且永远不会被报为 deleted/modified。 |
| `-v` | 与 `-t` 相同：在每行路径前加状态标签。Git 的 `-v` 会用小写字母标记 assume-unchanged 文件，Libra 不支持该语义，因此 `-v` 输出与 `-t` 相同。  无标志 `ls-files`、`-c`、`-z` 与 `--json` 都遍历全部索引 stage，未合并路径按每个冲突 stage（1/2/3）各输出一行（与 Git `show_files` 一致）；`-v` 对这些行标 `M`。 |
| `-u`, `--unmerged` | 只列出未合并（冲突）条目——索引 stage 1/2/3——以 stage 样式输出。 |
| `--full-name` | 改为输出仓库根相对路径（隐式 cwd 作用域不变）。 |
| `--others`、`-o` | 显示未跟踪的工作区文件。索引中**任一 stage**（含未合并冲突 stage）存在的路径都视为已跟踪、绝不是 "other"（Git 的 `index_name_is_other`），因此冲突路径在合并未解决时也不会列出。未跟踪的嵌套 Git/Libra 仓库（有效 `.git`/`.libra` 目录或 `gitdir:` 指针文件，含空仓库）按单个 `<dir>/` 边界记录输出（`--json`/`--machine` 为 `status="other"`、`-t` 为 `?`、`-z` 为 NUL 分隔），不会递归进入其内部；目录符号链接不会被跟随到仓库外。 |
| `--directory` | 配合 `--others` 使用时，将完全未跟踪的目录折叠为单条 `<dir>/` 记录（部分已跟踪目录保持展开）。通配 pathspec 按带尾斜杠的目录记录匹配（与 Git 一致），嵌套仓库内部路径不泄漏；折叠目录条目在 `--json`/`--machine` 下为 `status="other"`、`-t` 为 `?`、`-z` 以 NUL 分隔。 |
| `--no-empty-directory` | 配合 `--others --directory` 使用时，省略空未跟踪目录（含仅包含空子目录或在 `--exclude-standard` 下仅包含被忽略文件的目录）；未启用 `--directory` 时无效果。 |
| `--cached`、`-c` | 显示索引中已暂存的文件。 |
| `-i`、`--ignored` | 只显示被忽略的集合：`-i -o` 列出被忽略的未跟踪文件（`-o` 的反集），`-i -c` 列出匹配 exclude 模式的已跟踪文件。须配合 `-o`/`-c` 且需要 exclude 源——`--exclude-standard`、`--exclude-per-directory` 或显式 `-x`/`-X` pattern（否则退出码 128），与 git 一致。 |
| `--exclude-standard` | 与 `--others` 一起使用时，遵循标准 Git/Libra ignore 来源（`.gitignore`、worktree 本地 `info/exclude`——`.libra/info/exclude`，Git 或双布局树还包括 `.git/info/exclude`——`core.excludesFile` 和 `.libraignore`）。 |
| `-x`、`--exclude <pattern>` | 从 `--others` 列表中跳过匹配 `<pattern>`（gitignore 语法）的未跟踪文件。可重复；叠加 `--exclude-standard`。配合 `-i` 时该 pattern 改为定义 ignored 集。 |
| `-X`、`--exclude-from <file>` | 从 `<file>` 读取额外 exclude 模式（每行一个；忽略 `#` 注释和空行）并按 `-x` 应用。可重复。 |
| `--exclude-per-directory <file>` | 在 `--others` 遍历的每个目录中读取名为 `<file>` 的额外 exclude 规则文件（沿祖先目录链叠加生效、遵循父目录支配，支持 CRLF 换行与 `!` 取反）。来源优先级为 `-x`/`-X` > `--exclude-per-directory` > `--exclude-standard`；可与 `-i -o`、`-i -c` 及 `--directory`/`--no-empty-directory` 组合（保持目录折叠边界）。`<file>` 必须是单个正规路径组件（`Component::Normal`，否则以 `LBR-CLI-002` 拒绝）；规则文件经描述符锚定无跟随句柄（`O_NOFOLLOW`/`O_NONBLOCK`、16 MiB 上限）读取：缺失文件（`NotFound`）、真实目录及含未闭合 `[` 的规则行按 Git 语义跳过，而不可读（`EACCES`）、符号链接、非正规文件（如 FIFO）、超限或其它非白名单 IO 错误均 fail-closed 返回 `LBR-IO-001`。 |
| `--deduplicate` | 仅输出文件名时抑制重复路径记录（如合并冲突的多 stage 或组合 `-c`/`-d`/`-m` 等多状态筛选产生的重复项），并保证 `--json`/`--machine` 的 `data` 与文本去重集合一致；启用 `-t`、`-s`/`--stage` 或 `-u`/`--unmerged` 时无效果（与 Git 一致）。 |
| `--format <format>` | 使用自定义格式字符串渲染每条记录。支持的占位符包括 `%(path)`（遵循 cwd 相对路径与 `--full-name`）、`%(objectmode)`、`%(objectname)`（支持 `--abbrev`）、`%(stage)`、`%(eolinfo:index)`、`%(eolinfo:worktree)`、`%(eolattr)`（原样保留如 `text eol=lf` 的内部单空格）、`%xNN` 十六进制字节转义（如 `%x09`）与 `%%`。可与 `-d`/`--deleted`、`-m`/`--modified`、`-c`/`--cached`、`-u`/`--unmerged`、`--with-tree`、`--debug`、`--error-unmatch` 及 `-z`（NUL 结尾每条记录）组合；与 `-s`、`--stage`、`-o`/`--others`、`-t`、`--deduplicate`、`--eol`、`--json` 或 `--machine` 组合会在收集/渲染前以退出码 129（`LBR-CLI-002`）拒绝且 stdout 为空。未知 atom（如 `%(unknown)`、`%(eolinfo:bad)`）、未闭合 atom（如 `%(path`）或非法 `%` 转义会在渲染前以退出码 128 拒绝且 stdout 为空。 |
| `--with-tree <tree-ish>` | 以只读内存叠加视图假定自 `<tree-ish>` 以来从索引中删除的路径仍存在（对齐 Git 的 `overlay_tree_on_index`，绝不修改索引、refs、对象库或工作树）。叠加路径参与普通列表、pathspec、`--error-unmatch`、`-d`/`-m` 与 `--format`（stage 为 `1`）；仍在索引中的同名路径保留当前索引条目与对象 ID。支持 SHA-1 与 SHA-256 仓库。与 `-s`/`--stage` 或 `-u`/`--unmerged` 组合以退出码 128 拒绝且 stdout 为空；无效/缺失 tree-ish 或缺失/损坏子树对象以退出码 128 拒绝且不输出部分列表。 |
| `--error-unmatch` | 先将已匹配的记录输出到 stdout（覆盖 cached 与 `--others`，且在 `--json`/`--machine` 下保留既有 `data` 信封），若任一显式正向 pathspec 无匹配，再以退出码 1 和 `LBR-CLI-003` 报错。 |
| `--eol` | 为每个条目加前缀行尾信息 `i/<eol> w/<eol> attr/<attr>`：`<eol>` 为正规 index blob（`i/`）与正规工作树文件（`w/`，经描述符锚定无跟随句柄安全读取，不跟随符号链接也不在 FIFO 上阻塞；缺失、不可读、符号链接、目录或非正规文件留空）的 `lf`/`crlf`/`mixed`/`none`/`-text`（二进制）；`attr/` 报告仓库属性来源解析出的有效 `text`/`crlf`/`eol` 属性摘要（`text`、`-text`、`text=auto`、`text eol=lf`、`text eol=crlf`、`text=auto eol=lf`、`text=auto eol=crlf`，未指定则为空）。与 `git ls-files --eol` 字节一致，可与 `-s`/`--stage`/`-t` 组合。 |
| `-z` | 输出 NUL 分隔的文本记录而不是换行分隔；仅限文本模式，不能与 `--json` / `--machine` 组合。 |
| `<pathspec>...` | 将输出限制为匹配路径；支持精确文件、目录前缀、默认通配符，以及 `:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)` magic。除 `:(top)` 外，相对于当前工作目录解析。 |
| `--json` | 输出标准 Libra JSON 信封。 |
| `--machine` | 以一行紧凑 JSON 输出同一信封。 |

## 示例

```bash
libra ls-files
libra ls-files --modified
libra ls-files --deleted
libra ls-files --others
libra ls-files --others --directory
libra ls-files --others --directory --no-empty-directory --exclude-standard
libra ls-files --others --exclude-standard
libra ls-files -o -x '*.log'              # 未跟踪文件，排除 *.log
libra ls-files -o -X .extra-excludes      # 从文件读取额外 exclude 模式
libra ls-files -o --exclude-per-directory=.gitignore  # 按目录读取额外 exclude 规则文件
libra ls-files -i -o --exclude-per-directory=.gitignore  # 经按目录规则列出被忽略的未跟踪文件
libra ls-files -d -m --deduplicate          # 跨筛选/冲突 stage 抑制重复路径
libra ls-files -i -o --exclude-standard   # 仅被忽略的未跟踪文件
libra ls-files tracked-dir
libra ls-files --others --exclude-standard others-dir
libra ls-files --error-unmatch src/lib.rs
libra ls-files -z tracked-dir
libra ls-files --stage
libra ls-files -t
libra ls-files -t --others --exclude-standard
libra ls-files -u
libra ls-files --format='%(objectmode) %(objectname) %(stage)%x09%(path)'
libra ls-files -d --format='%(path)'
libra ls-files -m --format='%(path)'
libra ls-files --format='i/%(eolinfo:index) w/%(eolinfo:worktree) attr/%(eolattr) %(path)'
libra ls-files --with-tree=HEAD
libra ls-files --with-tree=HEAD --error-unmatch removed.txt
libra --json ls-files --modified
```

## 人类可读输出

默认输出每行一个仓库路径：

```text
.libraignore
tracked.txt
```

`--stage` 和 `-s` 会输出 Git 风格的 stage 记录：

```text
100644 4f3c2d1a7b8c9d0e1234567890abcdef12345678 0	tracked.txt
```

未合并条目既可作为 stage 行显示，也可作为 tagged 行显示：

```text
100644 1111111111111111111111111111111111111111 1	conflict.txt
100644 2222222222222222222222222222222222222222 2	conflict.txt
100644 3333333333333333333333333333333333333333 3	conflict.txt
M conflict.txt
M conflict.txt
M conflict.txt
```

`-z` 保持相同的记录内容，但用 NUL 而不是换行结尾，适合脚本安全消费：

```text
tracked-dir/alpha.txt\0tracked-dir/bravo.txt\0
```

## 结构化输出

`--json` 和 `--machine` 使用标准 Libra 命令信封。`data` 中的每个条目都包含
`path`、`hash`、`mode`、`stage` 与 `status`。未跟踪条目在不适用的字段上使用
`null`：

```json
{
  "ok": true,
  "command": "ls-files",
  "data": [
    {
      "path": "tracked.txt",
      "hash": "4f3c2d1a7b8c9d0e1234567890abcdef12345678",
      "mode": "100644",
      "stage": 0,
      "status": "modified"
    },
    {
      "path": "untracked.txt",
      "hash": null,
      "mode": null,
      "stage": null,
      "status": "other"
    }
  ]
}
```

## 参数对比：Libra vs Git vs Jujutsu

| 功能 | Libra | Git | Jujutsu |
|------|-------|-----|---------|
| Cached 索引列表 | 默认 / `--cached` | 默认 / `--cached` | 使用 status / file 命令 |
| 已跟踪且已修改文件 | `-m` / `--modified` | `-m` / `--modified` | 使用 status / diff 命令 |
| 已跟踪且已删除文件 | `-d` / `--deleted` | `-d` / `--deleted` | 使用 status 命令 |
| Stage 样式输出 | `--stage` / `-s` | `--stage` / `-s` | 模型不同 |
| 缩写对象名 | `--abbrev[=<n>]`（定长） | `--abbrev[=<n>]`（最短唯一） | N/A |
| 未跟踪文件 | `--others`（嵌套仓库输出 `<dir>/`） | `--others` | 使用 status / file 命令 |
| 目录折叠 | `--directory`、`--no-empty-directory` | 相同 | 模型不同 |
| 带忽略规则的未跟踪列表 | `--others --exclude-standard` | 相同 | 模型不同 |
| 显式 exclude pattern | `-x` / `--exclude <pattern>` | `-x` / `--exclude` | 模型不同 |
| 显式 exclude 文件 | `-X` / `--exclude-from <file>` | `-X` / `--exclude-from` | 模型不同 |
| 按目录 exclude 文件 | `--exclude-per-directory <file>`（支持 `-i -o`/`--directory` 与 fail-closed IO/包含边界） | `--exclude-per-directory=<file>` | 模型不同 |
| 路径去重 | `--deduplicate`（`-t`/`-s`/`--stage`/`-u` 下无效果） | `--deduplicate` | 模型不同 |
| 自定义格式 | `--format <format>`（`%(path)`、`%(objectmode)`、`%(objectname)`、`%(stage)`、`%(eolinfo:index)`、`%(eolinfo:worktree)`、`%(eolattr)`、`%xNN`、`%%`；拒绝 `-s`/`--stage`/`-o`/`-t`/`--deduplicate`/`--eol`/`--json`/`--machine`） | `--format=<format>`（全量 atom） | 模板（`-T`） |
| Tree 只读叠加 | `--with-tree <tree-ish>`（只读叠加；拒绝 `-s`/`--stage`/`-u`/`--unmerged`；SHA-1 & SHA-256） | `--with-tree=<tree-ish>` | 模型不同 |
| Pathspec 过滤 | `<pathspec>...` | 支持 | 模型不同 |
| 未命中 pathspec 报错 | `--error-unmatch` | `--error-unmatch` | 模型不同 |
| 行尾信息 | `--eol`（含 `i/`、`w/` 与 `text`/`crlf`/`eol` 的 `attr/` 列） | `--eol` | N/A |
| NUL 输出 | `-z`（仅文本模式） | `-z` | 模型不同 |
| 状态标签 | `-t` / `-v`（H/R/C/?/M/S） | `-t` / `-v`（H/S/M/R/C/K/?） | 模型不同（`-v` 的小写 assume-unchanged 不支持；`K`/`U` 不支持） |
| 未合并条目 | `-u` / `--unmerged` | `-u` / `--unmerged` | 模型不同 |
| 路径基 | 默认 cwd 相对；`--full-name` 按需 | `--full-name` | 一致 |

## Wave AD 补充说明（`PLM-05`）

- 端到端支持经 [`libra update-index --assume-unchanged`](update-index.md) 标记的 `CE_VALID` 索引条目，并在 `-v` 模式下对齐 Git 以小写状态字母展示（`PLM-05` / `#540`）。
## Wave AE 补充说明（`PLM-06`）

- 新增 `--recurse-submodules` 并提供与 Git 对齐的互斥选项诊断（如与 `--others`/`--ignored`/`--unmerged` 组合）。
- 支持 `%(objecttype)`、`%(objectsize)` 与 `%(objectsize:padded)` 格式化原子（`TC-3345`、`TC-3405`）。
