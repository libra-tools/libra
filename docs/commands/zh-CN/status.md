# `libra status`

显示工作树状态。

**别名：** `st`

## 概要

```
libra status [OPTIONS] [pathspec]...
```

## 说明

已跟踪普通文件使用与 `add` 相同的显式 `text`/`eol` clean 转换：比较时 CRLF 对按 LF 处理，孤立 CR 保留。默认状态、`--scan`、`--check-dirty` 以及 porcelain/JSON 输出采用相同语义。即使目标文件 stat 未变，属性变化也会使旧的 clean 结论失效。模式、类型、删除和真实内容变化仍会显示；属性不可读时返回错误或 `io_blocked`，不会当作干净。 局部目录不可读不会遮蔽其它可读文件的真实修改；JSON 仍返回部分结果并在 `io_blocked` 中列出受影响路径，`--scan` 与 `--check-dirty` 在检查不完整时保留原脏状态缓存。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

旧版符号链接工作树仍支持只读 `status`，并使用该工作树已解析的元数据目录中的 `info/attributes`。这不会解除旧版布局的写入限制；修改仓库前仍需迁移布局。属性文件自身的符号链接或不可读属性会报错，不会被当作未设置属性。

`libra status` 显示工作树和暂存区状态：哪些文件已暂存到下一次提交，哪些有尚未暂存的修改，哪些未跟踪。它还报告当前分支、detached HEAD 状态和 upstream tracking 信息。

该命令计算 HEAD、索引和工作树之间的 diff，将文件分类到 staged、unstaged 和 untracked 类别。它支持多种输出格式：人类可读长格式（默认，也可用 `--long` 显式选择）、短格式（`--short`）、机器可读 porcelain 格式、供代理消费的结构化 JSON，以及 `-z` NUL 终止的机器输出。它还能检测 renames（`--find-renames`）、将输出按列对齐（`--column`），并控制是否显示 upstream ahead/behind 计数（`--ahead-behind` / `--no-ahead-behind`）。浅克隆中 ahead/behind 将 `.libra/shallow` 中的提交视为根；损坏的 shallow 列表会隐藏计数并告警，而不是猜测。可选 pathspec 会限制报告的 staged、unstaged、unmerged、ignored 和 untracked 路径；它们使用共享 pathspec 引擎，支持 `:(top)`、`:(exclude)`、`:(icase)`、`:(literal)`、`:(glob)` magic；子目录中使用 `:(icase)` 时保持当前目录（cwd）字面前缀，仅对 pathspec 本体折叠大小写。进行中的 merge 仍作为全局仓库状态报告，即使所选 pathspec 隐藏了所有冲突路径，`--exit-code` 也会保持 dirty，直到继续或中止该 merge。

在 merge、rebase、cherry-pick 冲突期间，未合并的 index stage 条目会按冲突输出，而不会被误报为未跟踪文件。porcelain v1/短格式使用 Git 风格 XY 码（例如 `UU conflict.txt`）；porcelain v2 输出带 stage mode 与 object id 的 `u <XY> ...` 记录。默认长格式在 `Unmerged paths:` 标题下列出冲突路径，并带人类可读标签（`both modified:`、`deleted by them:`、`both added:` 等）与继续/中止提示。

已跟踪符号链接与普通文件参与相同的 HEAD/索引/工作树比较。`status` 将符号链接本身视为工作树对象，比较存储的链接目标字节，并将目标变化报告为修改，而不是跟随链接或将 dangling symlink 视为已删除。当已跟踪目录在工作树中被普通文件替换时（例如 `dir` 变成普通文件而 `dir/file` 仍被跟踪），`libra status` 正常退出 0 并将被遮蔽的已跟踪路径（如 `dir/file`）报告为已删除（`--porcelain` 输出 ` D dir/file` 与 `?? dir`），不再以 `LBR-IO-001` 失败。

当 `core.filemode=true`（Unix 默认）时，已跟踪普通文件的 owner-execute 位与索引不同而内容未变，属于仅 mode 变化，会在所有输出格式（short、long、porcelain v2、JSON）中被报告为修改；当 `core.filemode=false` 时忽略仅 mode 的差异，但条目类型变化（如普通文件被替换为符号链接）始终会被报告。非法的 `core.filemode` 值会在任何输出前使 `status` fail-closed。

### 旧工作树可执行位修复提示

由 mode-aware 物化之前的 Libra（< v0.23.17）创建的工作树，会丢掉已跟踪 `100755` 文件的可执行位。在上述 mode 检测之后，这类工作树会把这些文件显示为 ` M`；因此人类 long 格式会追加一次提示，给出候选数量与修复命令（`libra restore -- <file>...`，超过五个文件时用 `libra restore -- .`）。`--short`、`--porcelain`、`--json` 与 `core.filemode=false` 不输出该提示。执行提示的 `libra restore` 会重新应用可执行位，工作树随之干净。

skip-worktree 条目（用 [`update-index --skip-worktree`](update-index.md) 标记）永远不会被报告为删除或修改：其工作树副本被视为完好，与 Git 对稀疏检出索引的行为一致。`core.sparseCheckout=true` 时 Libra 不评估稀疏模式（稀疏规则与物化延后——见兼容表），行为与 `false` 相同，外加每进程一次的提示警告。

### 显示相关的 config 默认值（`status.*`）

未传对应 CLI 标志时，Libra 会尊重以下 Git 兼容默认值，每个键都按 local → global → system 级联读取（键不区分大小写；local/global 的加密值先解密；legacy 行同样生效；不可读或不支持的 system scope 会被跳过）：

- `status.showUntrackedFiles=no|normal|all` 为所有输出格式选择未跟踪文件模式（`-u`/`--untracked-files` 覆盖它）。
- `status.short=true|false` 默认选择短格式；显式 `--long` 或 `--porcelain` 仍然优先。
- `status.branch=true|false` **仅为短格式**添加分支 header（与 Git 一致）；porcelain header 仍需要显式 `-b`/`--branch`，从而保持 porcelain 输出对配置免疫。`--no-branch` 覆盖配置的 `true`。
- `status.showStash=true|false` 在长格式中显示 stash 数量提示；`--no-show-stash` 覆盖配置的 `true`。
- `status.relativePaths=true|false`（仅配置项，与 Git 一致）：`true`——默认值——将人类可读长/短格式的路径渲染为相对当前目录；`false` 保持相对仓库根的路径。
- `core.quotePath=true|false`（严格布尔，默认 `true`，对齐 Git）：human 短格式与非 `-z` 的 porcelain v1/v2 路径恒以 C 风格转义控制字符、`"` 与 `\`（整体加双引号）；默认值下 `0x7F` 以上字节另转义为 `\ooo` 八进制。为 `false` 时，非 `-z` 字节输出面（short、human、porcelain v1/v2）的 `0x7F` 以上字节**原样写出**——包括非法 UTF-8 的名字（与 Git 一致）——控制字符、`"`、`\` 仍保持转义。`-z` 记录始终输出原始未引用路径字节。

六个键都会在前置阶段统一校验：无效值以 `LBR-CLI-002` fail-closed，local/global scope 不可读以 `LBR-IO-001` 失败，二者都发生在产生任何 status 输出之前。例外：全局配置库 schema 比当前 Libra 二进制更新时不会因此失败，而是打印一次去重警告后跳过 global scope（真正需要全局存储配置的 `pull`/`push`/`fetch`/`clone`/`cloud` 仍以 `LBR-CONFIG-001` fail-closed）。布尔值使用完整的 Git 语法（`true`/`yes`/`on`、`false`/`no`/`off`，以及整数——非零为 true——可带可选 `k`/`m`/`g` 后缀）；空值会被拒绝。

## 选项

### `<pathspec>...`

将 status 输出限制为匹配路径。除 `:(top)` 外，pathspec 相对于当前工作目录解析；支持精确文件、目录前缀、默认通配符，以及 `:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)` magic。

### `-s, --short`

以短格式输出。每个文件以带两个字符状态码的单行显示（例如 `M ` 表示已暂存修改，` M` 表示未暂存修改，`??` 表示未跟踪）。与 `--porcelain` 冲突。`status.short=true` 默认选择此格式。

```bash
libra status -s
libra status --short
```

### `--long`

以长格式输出——这是 Libra 的默认格式——并覆盖 `status.short=true`。与 `--short`/`--porcelain` 冲突。

```bash
libra status --long
```

### `--porcelain [VERSION]`

以机器可读格式输出。接受可选版本参数：`v1`（默认）或 `v2`（扩展格式）。与 `--short` 冲突。

```bash
libra status --porcelain
libra status --porcelain v1
libra status --porcelain v2
```

### `--branch`（`-b`）/ `--no-branch`

在 short 或 porcelain 输出中包含分支信息。第一行显示当前分支及其 tracking 关系。`-b` 是短别名，故 `libra status -sb` 与 `git status -sb` 一致。`status.branch=true` 仅为短格式启用该 header（porcelain 需要显式标志，与 Git 一致）；`--no-branch` 覆盖该配置（以及先前的 `--branch`；last-wins，最后出现者生效）。

```bash
libra status --short --branch
libra status -sb
libra status --porcelain --branch
libra status --no-branch          # 抑制配置的 status.branch=true
```

### `--ahead-behind` / `--no-ahead-behind`

控制分支 tracking 行中是否显示 ahead/behind 计数。`--no-ahead-behind` 抑制计数，但仍显示 upstream 分支名。默认是在配置了 upstream 时显示计数。

计数是只能从一侧到达的提交数，与 `libra rev-list --left-right --count <upstream>...HEAD` 输出的两个数字相同（先 behind 后 ahead）。计数由与 `merge-base` 共用的标记遍历算出，因此 merge、criss-cross 与日期偏斜的历史都与 Git 的计数一致；shallow 仓库中的边界提交视为根。在人类可读长格式（与 `libra checkout` 切分支共用）中，落后于上游时输出 `Your branch is behind '<upstream>' by N commit(s), and can be fast-forwarded.`，分叉时提示 `use "libra pull" if you want to integrate the remote branch with yours`，并与后续区块以空行分隔。计数无法计算时（任一侧历史中有提交读不到），status 仍然成功：短格式不带括号，porcelain v2 省略 `# branch.ab`，长格式不输出 tracking 句子，JSON 的 `ahead`/`behind` 为 `null`，并发出 `cannot count commits ahead/behind '<upstream>'` warning（code `upstream_counts_unavailable`，source `metadata`；shallow 边界列表格式错误或读不到时同样如此，而 Git 会直接退出）。unborn 分支同样省略计数，但不发 warning。

```bash
libra status --short --branch --no-ahead-behind
libra status --porcelain --branch --no-ahead-behind
```

### `-z`

以 NUL（`\0`）字节而不是换行符终止每条机器可读的 status 记录（`--null` 为 Git 对齐长别名）。与 `--porcelain`/`--short` 组合时 NUL 化该格式；裸 `-z`/`--null` 无显式格式时强制 porcelain v1（config 选中的 `status.short=true` 视为已有格式，保持 short + NUL）。与 `--long` 或缓存模式（`--scan`/`--cached`/`--check-dirty`）组合 fail-closed。

```bash
libra status --porcelain -z
libra status -s -z
```

### `--column`

将人类可读的 status 条目按列对齐。在 staged/unstaged 区块中，状态标签（`modified:`、`deleted:`、`new file:`、`renamed:`）填充到相同宽度。在 untracked 和 ignored 区块中，文件名按多列排布。

```bash
libra status --column
```

### `--no-column`

不将 status 条目按列对齐（等价于 `--column=never`），撤销先前的 `--column`（命令行上最后出现者生效）。status 默认非列式，故单独使用为 no-op。

```bash
libra status --no-column
```

### `-M [PERCENT]` / `--find-renames [PERCENT]`

`-M[<n>]` 是 `--find-renames[=<n>]` 的短写法（Git 拼写）。设置 rename 检测的相似度阈值。rename 检测**默认开启**（50%，与 Git 一致），因此仅在需要改变阈值或在 `status.renames=false` 后重新启用时才需要 `-M` / `--find-renames`。当被删除文件与新文件足够相似时，它们会作为一个 rename 对（`renamed: old -> new`）报告，而不是分开的 delete/add 条目。CLI 接受 Git 完整 raw 语法——裸整数按 `0.<digits>` 读取（`505` 即 50.5%）、`N%` 为字面百分比（`100%` 仅 exact）、支持小数（`0.8`）;`0`/裸形式回到 50% 默认。四种拼写 `--no-renames` / `--renames` / `--find-renames[=N]` / `-M[<n>]` 按 argv 顺序真正 last-one-wins（`--no-renames -M80` 会以 80% 重新启用），`-M` 可与其他短选项组成集群（`-sM90`）；非数值（如 `-Mabc`）以 `LBR-CLI-002` fail-closed。`-z` 另有 Git 对齐的 `--null` 长别名；裸 `-z`/`--null` 无显式格式时强制 porcelain v1,与 `--long`/缓存模式组合 fail-closed。嵌入 API 的 `find_renames: Option<u8>` 保持较窄的 0–100 百分比（已记录收窄——CLI 语法为完整表面）。

renames 由共享 diffcore 引擎匹配：先按 blob id 找 exact，再按唯一 basename，最后是带 per-side 上限与相似度比较预算的有界 inexact spanhash 扫描。上限由 `status.renameLimit`（回退到 `diff.renameLimit`）经严格 local → global → system 级联决定：非负整数，`0` 关闭上限，默认 1000（对齐 Git）；非法值在任何输出前 fail-closed，超限只跳过 exhaustive 阶段并给出结构化 `rename_limit_product_skipped` 警告。staged rename 配对 HEAD tree 与 index；unstaged rename 配对 index 与工作树——但仅在 `status.renameUntracked` 配置（Libra 扩展，严格布尔，默认 `false`）启用时才会检测，因为 unstaged 的"新"路径都是未跟踪文件。默认关闭时，已跟踪→未跟踪的移动按 Git 语义呈现为 `D` + `??`，不产生 unstaged rename 记录。启用扩展后，destination 候选来自独立的有界 worktree probe（R0-3）：`-uno` 与折叠的 untracked 目录只隐藏**显示**标记、绝不隐藏 probe；候选按与显示扫描同一 tracked/ignore 分层做资格（tracked 路径、case-fold 别名、unmerged stage 与 ignored 路径一律不入围）；调用级双预算（枚举 50k / 合格目的地 10k）为遍历定界——触顶保留部分配对并给出结构化 `probe_truncated` 警告。目录下候选全部被 rename 消费时其 `? dir/` 标记被折叠移除；truncated 或阻塞的 probe 保守保留标记。不可读路径绝不静默降级为「无 rename」：文本格式以 `LBR-IO-001` fail-closed，`--json` 则通过 `data.io_blocked[]` 报告部分结果（见下文 *io_blocked 部分结果契约*）。名字不是合法 UTF-8 的 destination 保留其基础 `??` 行，但在本版本中完全不参与 rename 评分，并给出一条 `rename_path_encoding_unsupported` 警告（非 UTF-8 候选评分为延后扩展）。检测在仓库根相对路径上运行，因此即使从子目录调用 `status` 也能正确检测 rename。

renames 在每种格式中都以 Git 兼容记录呈现：human 长格式为 `renamed: <old> -> <new>`；`--short` 为 `R  <old> -> <new>`（`-z` 下为 `XY SP <new> NUL <old> NUL`）；`--porcelain=v2` 为单条 `2 XY <sub> <mH> <mI> <mW> <hH> <hI> R<score> <new>\t<old>` 记录（XY 是第二字段：staged-only 为 `R.`、unstaged-only 为 `.R`；`R<score>` 是第九字段，与 XY 无关），带真实的 HEAD/index/工作树 mode 与 hash；`--json` 为顶层 `renames[]` 数组（`{from, to, score, exact, staged, unstaged}`）——绝不将端点渲染为两条独立的 `R`/`1 R` 行。当 rename 目标随后在工作树被修改或删除时，该状态并入记录的第二个 XY 列（`RM` / `RD`，与 Git 一致）；被删除目标在 porcelain v2 中的 `mW` 为 `000000`。如果 staged rename 的来源路径被重新创建，它仍会作为独立的未跟踪条目报告（porcelain v1 为 `??`，porcelain v2 为 `?`）；只有不存在的来源端点会被抑制，以避免与 rename 记录重复。同理，在暂存删除后重新创建同一路径时，staged deletion（short/porcelain v1 为 `D `，porcelain v2 为 `1 D.`）与独立的未跟踪记录都会保留；禁用 rename 检测后的来源路径也遵循这一规则。

```bash
libra status --find-renames
libra status --find-renames=75
```

### 警告与退出码仲裁

每条结构化警告都是从同一冻结 schema 取出的 `{code, message, source}` 三元组——不存在绕过 schema 的 stderr-only 通道；其它子系统的仓库级 preflight 提示也并入同一列表（见下文）：

| Code | Source | 含义 |
|------|--------|------|
| `rename_limit_product_skipped` | `rename_detect` | 单侧超过 per-side rename 上限；跳过 exhaustive inexact 阶段 |
| `similarity_budget_exceeded` | `rename_detect` | 相似度比较预算耗尽；仅丢弃穷举 inexact 阶段——exact 与已评分的 unique-basename 配对保留 |
| `probe_truncated` | `probe` | rename destination probe 触顶（枚举/目的地预算）；配对为部分结果 |
| `rename_path_encoding_unsupported` | `rename_detect` | 非 UTF-8 名字的候选不参与 rename 评分（基础 `??`/`D` 行不受影响） |
| `metadata_unavailable` | `metadata` | 仓库对象缺失、损坏、不可用，或对象读取在 ObjectReadBudget 墙钟期限内被取消（WIO-03：回收 out-of-process 对象读取 helper）；依赖它的 inexact 候选被跳过 |
| `metadata_budget_exceeded` | `metadata` | 内容读取预算或单对象大小上限触顶（2 MiB / 64 MiB / 64 objects / 5s 批次）；剩余候选被跳过 |
| `worktree_budget_exceeded` | `worktree` | 工作树读取预算或单文件大小上限已达；其余候选被跳过 |
| `worktree_read_failed` | `worktree` | 工作树读取失败（I/O 错误）；受影响路径在 `data.io_blocked[]` 中或其 rename 候选被跳过 |
| `worktree_permission_denied` | `worktree` | 路径无法检查（EACCES）；该路径在 `data.io_blocked[]` 中 |
| `worktree_io_timeout` | `worktree` | 工作树读取超时；回收 out-of-process I/O worker（而非挂起 status 调用方）。ignore 查找仍在进程内（SQLite `core.excludesFile`），使用线程池 deadline |
| `dirty_cache_lock_stolen` | `cache` | 抢占了先前扫描者的陈旧锁——该扫描者可能未完成持久化；**本次**扫描会重建缓存并持久化其结果 |
| `dirty_cache_stale_fallback` | `cache` | dirty 缓存缺失/陈旧；降级为完整 status |
| `dirty_cache_concurrent_invalidate` | `cache` | 并发写者在读取途中使缓存失效 |
| `dirty_cache_path_unencodable` | `cache` | 非 UTF-8 路径无法存入 dirty 缓存，其行被省略（完整 status 仍会报告该路径） |
| `repository_preflight` | `config` | 命令运行前，或在 `--json`/`--machine` 下 status 扫描前发出的仓库级提示（例如 durable object-index 修复待完成，或 `LIBRA_STORAGE_TYPE=local` 时对象存储降级为本地） |
| `upstream_counts_unavailable` | `metadata` | 无法计算 upstream ahead/behind 计数（任一侧历史中的提交或 shallow 边界列表读不到）；计数被省略而非猜测 |

`source` 列是冻结枚举：`config`、`probe`、`rename_detect`、`worktree`、`metadata`、`cache`。`probe` 与 `rename_detect` 刻意区分——`probe` 警告表示候选可能根本没被**看到**，而 `rename_detect` 表示看到了但无法评分。`config` 用于与扫描无关的仓库级提示——目前即上表的 `repository_preflight`。配置**解析**本身从不告警：非法值一律 fail-closed 而非降级。唯一例外是对象存储降级：结构化输出的 status 在扫描前解析对象存储，并以 `repository_preflight` 报告。

其它子系统的仓库级 preflight 提示（例如命令运行前发出的「durable object-index 修复待完成」）遵循与 status 警告**相同**的投递矩阵：文本模式打印到 stderr，`--json` 下以 `repository_preflight` / `config` 并入 `data.warnings[]` 且 stderr 保持干净。规则因此保持精确：退出码 9 必定对应结构化列表中的至少一条记录，`--json` 消费者无需读取 stderr 就能知道退出码为何改变。对象存储降级在文本模式下是例外：只有 status 懒打开对象存储时（例如有提交的完整扫描或 upstream ahead/behind 计数）才打印自己的 `Warning:` 行，且不触发 `--exit-code-on-warning`。

human/short/porcelain 模式在 stderr 打印 status 警告 `warning: …`（`--quiet` 也不抑制诊断）；`--json` 把它们放入 `data.warnings[]`，成功运行时 stderr 保持干净；唯一例外是 JSON envelope 自身遭遇非 EPIPE 的 stdout 写失败——此时待投递警告会刷到 stderr 而非静默丢失。开启全局 `--exit-code-on-warning` 时，警告以退出码 9 优先于 `--exit-code` 的 dirty 退出码 1，覆盖所有输出模式（对象存储降级警告只在结构化输出下计入）；fatal 错误（128/129）永远优先于两者。完整优先级为 **fatal ≻ 9（on-warning）≻ 1（dirty，含非空 `io_blocked`）≻ 0**，所有输出模式经由同一仲裁路径解析。

### io_blocked 部分结果契约

扫描**无法检查**的路径（权限拒绝、I/O 失败）既不是删除也不是干净——伪造任一都会破坏下游自动化（`commit -a` 记录伪删除、脏检查误报干净）。因此：

- **文本格式**（human/short/porcelain）以 `LBR-IO-001` fail-closed，指出第一个受阻路径与总数，并提示用 `--json` 查看部分结果。
- **`--json`** 正常成功并报告部分结果：每个受阻路径都出现在 `data.io_blocked[]` 中，形态为 `{path: {display, raw_base64}, staged, reason, rename}`——`display` 是转义后的仓库相对形式（与非 `-z` porcelain 同一 quoting）；名字不是合法 UTF-8 时 `raw_base64` 承载精确 OS 字节（否则为 `null`）——Unix 为原始 `OsStr` 字节，Windows 为按小端序列化的 UTF-16 码元，因此未配对代理项同样可逆还原；`staged` 为已知的 staged 分量（`"M"`/`"A"`/`"D"`/`"R"` 或 `null`）；`reason` 为 `"permission_denied"`、`"io_error"` 或 `"io_timeout"`（单次文件系统操作超过 probe 截止时间——Libra 回收 out-of-process I/O worker 并保留最后 checkpoint 前的 partial，而不是挂起 `status` 调用方；`.gitignore` / `.libraignore` 查找不走 helper，仍用进程内线程池 deadline）。目录遍历以仓库根目录 fd/handle 为边界：Linux 使用 `openat2(RESOLVE_BENEATH | RESOLVE_NO_SYMLINKS)`；其它 Unix 用 `openat(O_NOFOLLOW | O_DIRECTORY)` 逐级下降；Windows 以 `FILE_FLAG_OPEN_REPARSE_POINT` 打开并在 reparse point 上 fail-closed。check→open 之间把目录替换为外部 symlink 的竞态记入 `io_blocked[]`（`io_error`），绝不跟随。已知受影响的 staged rename 对时 `rename` 为 `{from, to, score}`。条目按 raw 路径字节升序排序并去重；每条同时产生一条 `worktree_*` 警告。
- 基础扫描受阻时 `data.base_scan_complete` 为 `false`；任何 rename 配对降级（probe 截断/受阻、引擎跳过、预算、编码跳过）都使 `data.rename_detection_complete` 为 `false`；`data.complete` 是两者的 AND。`io_blocked` 非空期间 `is_clean` 恒为 `false`，`--exit-code` 按 dirty 报告（退出码 1）。
- dirty-cache 扩展从不持久化疑点：受阻的 `--scan` 拒绝替换缓存，`--check-dirty` 复验时保留无法重新验证的行。


### `--renames` / `--no-renames`

切换 rename 检测。三种拼写 `--renames` / `--no-renames` / `--find-renames[=N]` 按 argv 顺序真正 last-one-wins——最后出现者决定（`--no-renames --find-renames=80` 以 80% 重新启用；反序则禁用）。仅当三者都未给出时配置才生效。`status.renames` 配置（回退到 `diff.renames`）经严格 local → global → system 级联设置默认：`false` 禁用检测，truthy 值或未设置则以 50% 启用。`copy`/`copies` 被拒绝（尚不支持 copy 检测），不会降级为普通 rename。非法值在任何输出前以 `LBR-CLI-002` fail-closed。优先级作用于**取值**而非校验：与 Git 一致，配置先解析再应用标志，因此 `status.renames=copy`（或任何非布尔值）即使配合 `--no-renames`（该值本已无关）仍会 fail-closed——请修正配置，而不是用标志掩盖它。Libra dirty-cache 扩展（`--cached`/`--check-dirty`）完全不运行 rename 检测，且与任何 rename 标志组合都是用法错误（`LBR-CLI-002`）而非静默禁用——缓存不保存 rename 信息，因此该请求无法被满足。

```bash
libra status --renames
libra status --no-renames
libra config status.renames false   # 禁用 rename 检测（对该配置作用域生效）
```

### `--scan` / `--cached` / `--check-dirty`（Libra 扩展，lore.md 1.1）

`--scan` 运行正常的完整 status，并同时用其结果原子化地重建 dirty-set 缓存（以索引指纹 + HEAD 做 TOCTOU 防护；scan 锁阻止并发扫描者，陈旧锁会被抢占）。`--cached` 消费缓存而不遍历工作树——O(dirty paths)；任何对新鲜度的疑问都会降级为完整 status 并给出提示。快照语义：扫描之后发生的仅工作树编辑在重新扫描或 `libra dirty` 标记之前不可见（这正是标记的用途）。注意：与 Git 的 `--cached`（= 索引）无关。`--check-dirty` 仅重新验证已缓存的集合，剪除已被证明干净的行。三者互斥，且与 `--porcelain`/`--short`/`--ignored` 冲突；默认 `status` 从不触碰缓存，其 JSON 不新增任何键。参见 [dirty.md](dirty.md)。

### `--ignored`

在输出中包含被忽略文件。忽略/未跟踪分类遵循共享 ignore 来源——`.gitignore`、worktree 本地 `info/exclude`（`.libra/info/exclude`，Git 或双布局树还包括 `.git/info/exclude`）、`core.excludesFile` 与 `.libraignore`（就近目录优先；同目录 `.libraignore` 高于 `.gitignore`）——完整优先级见 [check-ignore.md](check-ignore.md)。

```bash
libra status --ignored
```

### `-u, --untracked-files [<MODE>]`

控制如何显示未跟踪文件。可接受值：`normal`（默认，显示未跟踪目录但不显示其内容）、`all`（递归列出未跟踪目录内的文件）、`no`（完全隐藏未跟踪文件）。与 Git 一致：不带值即 `all`，短形式接受附加值（`-uno`、`-uall`、`-unormal`）。未传该标志时，应用 `status.showUntrackedFiles` 配置默认值（任意输出格式）；标志始终优先。

```bash
libra status -uno                  # 隐藏未跟踪文件
libra status -u                    # 等同 -uall（递归未跟踪目录）
libra status --untracked-files=all
```

intent-to-add 条目（`libra add -N`）是*已跟踪*的索引条目，因此 `-uno` 不会隐藏它：
它保持 Git 的未暂存新文件行（` A <path>`），因为索引里只有空 blob 占位。

### `--show-stash` / `--no-show-stash`

在长格式 status 之后显示 stash 条目数量（"Your stash currently has N entries"）。只有长格式渲染该提示（short 和 porcelain 不受影响）。`status.showStash=true` 默认启用它；`--no-show-stash` 覆盖该配置（以及先前的 `--show-stash`；最后出现者生效）。

```bash
libra status --show-stash
libra status --no-show-stash
```

### `--exit-code`

如果工作树有更改，以代码 1 退出；干净时以 0 退出。适合脚本和 CI 流水线无需解析输出即可检测脏状态。

```bash
libra status --exit-code
libra status --quiet --exit-code   # 静默脏状态检查
```

## 常用命令

```bash
libra status
libra status --short
libra status --porcelain -z
libra status --column
libra status --find-renames
libra status --json
libra status --exit-code
```

## 人类可读输出

默认人类模式将状态摘要写到 `stdout`。

干净工作树：

```text
On branch main
nothing to commit, working tree clean
```

有更改：

```text
On branch main
Your branch is ahead of 'origin/main' by 2 commits.
  (use "libra push" to publish your local commits)

Changes to be committed:
        new file:   src/feature.rs
        modified:   src/lib.rs

Changes not staged for commit:
        new file:   src/generated.rs
        modified:   README.md

Untracked files:
        notes.txt
```

Detached HEAD：

```text
HEAD detached at abc1234
nothing to commit, working tree clean
```

短格式（`--short`）：

```text
A  src/feature.rs
M  src/lib.rs
 M README.md
?? notes.txt
```

未合并冲突：

```text
UU conflict.txt
```

`--quiet` 会抑制所有 `stdout` 输出。与 `--exit-code` 组合时，它作为静默脏状态检查（脏时 exit 1，干净时 exit 0）。

## 结构化输出

`libra status` 支持全局 `--json` 和 `--machine` 标志。

- `--json` 向 `stdout` 写入一个成功信封
- `--machine` 以紧凑单行 JSON 写入相同 schema
- 成功时 `stderr` 保持干净：所有警告（含其它子系统的仓库级 preflight 提示）均经 `data.warnings[]` 投递

示例：

```json
{
  "ok": true,
  "command": "status",
  "data": {
    "head": {
      "type": "branch",
      "name": "main"
    },
    "has_commits": true,
    "upstream": {
      "remote_ref": "origin/main",
      "ahead": 2,
      "behind": 0,
      "gone": false
    },
    "staged": {
      "new": ["src/feature.rs"],
      "modified": ["src/lib.rs"],
      "deleted": []
    },
    "unstaged": {
      "new": [],
      "intent_to_add": [],
      "modified": ["README.md"],
      "deleted": []
    },
    "untracked": ["notes.txt"],
    "ignored": [],
    "is_clean": false
  }
}
```

干净工作树：

```json
{
  "ok": true,
  "command": "status",
  "data": {
    "head": {
      "type": "branch",
      "name": "main"
    },
    "has_commits": true,
    "upstream": null,
    "staged": {
      "new": [],
      "modified": [],
      "deleted": []
    },
    "unstaged": {
      "new": [],
      "intent_to_add": [],
      "modified": [],
      "deleted": []
    },
    "untracked": [],
    "ignored": [],
    "is_clean": true
  }
}
```

Detached HEAD：

```json
{
  "ok": true,
  "command": "status",
  "data": {
    "head": {
      "type": "detached",
      "oid": "abc1234def5678..."
    },
    "has_commits": true,
    "upstream": null,
    "staged": { "new": [], "modified": [], "deleted": [] },
    "unstaged": { "modified": [], "deleted": [] },
    "untracked": [],
    "ignored": [],
    "is_clean": true
  }
}
```

### Schema 说明

- `head.type` 是 `"branch"` 或 `"detached"`
- 在分支上时，`head.name` 是分支名；detached 时，`head.oid` 是提交哈希
- 未配置 tracking 分支或 HEAD detached 时，`upstream` 为 `null`
- 远程 tracking 分支不再存在时，`upstream.gone` 为 `true`
- `gone` 为 `true`、处于 unborn 分支，或计数无法计算（任一侧历史中有提交读不到，此时 `data.warnings[]` 含 `upstream_counts_unavailable` warning）时，`upstream.ahead` / `upstream.behind` 为 `null`；其余情况下两者等于 `libra rev-list --left-right --count <upstream>...HEAD` 的输出（先右后左）
- 只有 staged、unstaged、untracked、unmerged 列表都为空、没有全局 merge
  状态、**且** `io_blocked` 为空时，`is_clean` 才为 `true`（「无法检查」永远不是干净）；
  intent-to-add 条目计为未暂存改动
- `unstaged.new` 列出 intent-to-add 路径（Git 的 `.A` 工作树侧）；
  `unstaged.intent_to_add` 再次显式列出它们，消费者无需根据「没有 staged 条目」推断标志
- 新初始化且无提交的仓库中，`has_commits` 为 `false`
- `staged.renamed` / `unstaged.renamed` 以 `{from, to}` 对象列出 rename 对（路径字符串，
  仓库根相对）；顶层 `renames[]` 数组承载结构化记录（`{from, to, score, exact, staged,
  unstaged}`），按目标排序
- `warnings[]` 承载结构化 `{code, message, source}` 警告（见*警告与退出码仲裁*）
- `io_blocked[]` 列出扫描无法检查的路径（见 *io_blocked 部分结果契约*）；
  `base_scan_complete`、`rename_detection_complete` 及两者 AND 的 `complete`
  报告是否发生任何降级
- `stash_entries`（可选，整数）：仅在传递 `--show-stash` 时存在。统计 stash 栈上的条目（匹配 `libra stash list`），可为 `0`。没有 `--show-stash` 时完全省略，因此 JSON 消费者可以区分“未查询 stash 子系统”和“已查询 stash 子系统，返回零”；也就是说，该字段的*存在*表示显式 opt-in，而不是表示存在 stashed work。

## 设计理由

### Porcelain v1 和 v2

`libra status --porcelain`（无版本）输出 Git 的经典 v1 短格式布局（每个文件 `XY <path>`）。`libra status --porcelain v2` 输出扩展 v2 行布局；对每个已跟踪文件：

```text
1 XY <sub> <mode_HEAD> <mode_index> <mode_worktree> <hash_HEAD> <hash_index> <path>
```

检测到的 rename 是**一条** `2` 记录，而不是两条 `1` 行：

```text
2 XY <sub> <mode_HEAD> <mode_index> <mode_worktree> <hash_HEAD> <hash_index> R<score> <new>\t<old>
```

`R<score>` 是相似度百分比（exact 对为 `R100`）。`mode_HEAD`/`hash_HEAD` 列描述
rename 的**来源**（旧路径的 HEAD 条目），`mode_index`/`hash_index` 描述新路径的
已暂存条目——因此**纯** unstaged rename（`.R`）会把 index 条目同时复制到 HEAD 与
index 两列，因为 HEAD 并不知道该目标路径。当来源同时带有已暂存改动时，第一列会
反映它（`MR`，staged-new 来源为 `AR`），且 HEAD 两列取自真实 HEAD tree 条目而非
复制——此时 `hash_HEAD` 与 `hash_index` 不同。目标随后在工作树被修改或删除时并入第二个 XY
列（`RM`/`RD`）；被删除目标的 `mode_worktree` 为 `000000`。`-z` 下该记录尾部字段
对为 `…R<score> <new> NUL <old> NUL`——**先 new 后 old**，原始未引用路径字节，没有
tab 分隔符。

未跟踪条目折叠为 `? <path>`，被忽略条目折叠为 `! <path>`，匹配 Git 自身 v2 编码。实现位于 `src/command/status.rs::output_porcelain_v2`，并由 `build_porcelain_v2_data` 提供数据；后者在渲染前从索引和 HEAD tree 中取出 mode + hash 元数据。

使用 `-z` 时，porcelain v1 和 v2 记录以 NUL 终止且不带尾随换行。启用 rename 检测的 porcelain 输出在 `-z` 下不使用人类可读的 `old -> new` 箭头形式；脚本应按 NUL 切分字段。

多数消费者仍应优先使用 `--json`（或紧凑单行 JSON 的 `--machine`）：JSON 信封携带相同 staged/unstaged/untracked 分区，以及 upstream tracking 和 `stash_entries`，并且比 v2 的位置文本列更容易解析。只有在明确需要与已理解 v2 语法的工具兼容时，才使用 `--porcelain v2`。

### 显式 `--exit-code` 而不是隐式行为

Git 的 `git status` 不管仓库状态如何都退出 0；检查脏状态需要 `git diff --exit-code` 或解析 `git status --porcelain` 输出。Libra 添加显式 `--exit-code` 标志，工作树为脏时返回 exit 1。这是有意 opt-in（而非默认），以避免破坏在 `libra status` 后检查 `$?` 的脚本。与 `--quiet` 组合时，它提供无 stdout、由退出码驱动的脏状态检查，比解析文本输出更干净。注意 `--quiet` 只抑制 `stdout`，不抑制诊断：警告仍写入 `stderr`（这正是 `--quiet --exit-code-on-warning` 可用的前提），受阻路径仍以 `LBR-IO-001` fail-closed。

### `--show-stash` 仅在标准模式中生效

`--show-stash` 标志只影响长（标准）人类可读输出，不影响 short 或 porcelain 格式。这匹配 Git 行为，Git 中 `--show-stash` 会向长格式追加 stash 摘要行。在 JSON 输出中，stash 信息可在未来迭代中加入信封，无需单独标志，因为 JSON 消费者可以简单忽略不需要的字段。

### JSON 中增强的 upstream tracking 信息

Git 的 porcelain v1 不包含 upstream tracking 信息；porcelain v2 会添加带 ahead/behind 计数的 header 行。Libra 的 JSON 输出在配置了 tracking 分支时始终包含完整 `upstream` 对象，带有 `remote_ref`、`ahead`、`behind` 和 `gone` 字段。丰富的 upstream 数据对 AI 代理和 CI 工具至关重要，它们需要判断分支是否需要 push 或 pull，而不必额外运行 `libra log` 或 `libra branch -vv`。

## 参数对比：Libra vs Git vs jj

| 参数 / 标志 | Git | jj | Libra |
|---|---|---|---|
| 显示 status | `git status` | `jj status` / `jj st` | `libra status` |
| 长格式 | `git status --long`（默认） | N/A | `libra status --long`（默认） |
| 短格式 | `git status -s` / `--short` | N/A（始终短） | `libra status -s` / `--short` |
| Porcelain v1 | `git status --porcelain` | N/A | `libra status --porcelain` |
| Porcelain v2 | `git status --porcelain=v2` | N/A | `libra status --porcelain v2` |
| 短格式中的分支信息 | `git status -sb` | 始终显示 | `libra status -sb`（`--short --branch`） |
| 显示 stash 数量 | `git status --show-stash` | N/A | `libra status --show-stash`（标准模式） |
| 显示被忽略文件 | `git status --ignored` | N/A | `libra status --ignored` |
| 未跟踪文件控制 | `git status -u<mode>` | N/A（始终显示） | `libra status -u<mode>` / `--untracked-files=<mode>` |
| 脏状态退出码 | `git diff --exit-code` | N/A | `libra status --exit-code` |
| Quiet 模式 | `git status -q` | N/A | `libra status --quiet`（全局标志） |
| 列显示 | `git status --column` | N/A | `libra status --column`（`--no-column` 撤销） |
| Ahead/behind 显示 | `git status -sb`（仅文本） | N/A | 人类 + JSON 中结构化 `upstream` 对象 |
| 查找 renames | `git status -M` | 自动 | `-M[<n>]` / `--find-renames` / `--renames` |
| 忽略 submodules | `git status --ignore-submodules` | N/A | `--ignore-submodules[=<when>]`（`none`、`untracked`、`dirty`、`all`） |
| 结构化 JSON 输出 | N/A | N/A | `--json` / `--machine` |
| 错误提示 | 最少 | 最少 | 每种错误类型都有可操作提示 |

## 退出码行为

| 标志 | 干净 | 脏 |
|------|-------|-------|
| （默认） | exit 0 | exit 0 |
| `--exit-code` | exit 0 | exit 1 |

`--exit-code` 启用适合脚本的静默脏状态检查。与 `--quiet` 组合时不会产生输出，只通过退出码表示仓库状态。

非空 `io_blocked` 集合对 `--exit-code` 计为脏。开启全局 `--exit-code-on-warning` 时，任何结构化警告改以退出码 9 结束；所有输出模式的完整仲裁优先级为 **fatal（128/129）≻ 9（on-warning）≻ 1（dirty）≻ 0**。

## 错误处理

每个 `StatusError` 变体都会映射到显式 `StableErrorCode`。HEAD 的嵌套子树缺失或损坏时，整次 status 请求失败，不输出部分状态，也不会误报 clean。人类可读、JSON/machine 与 porcelain v1/v2 模式均按既有错误契约向 stderr 报错并退出 128。gitlink 仍作为叶节点处理，不要求它引用的提交存在于本地对象库。

| 场景 | 错误码 | 退出码 | 提示 |
|----------|-----------|------|------|
| 索引文件损坏 | `LBR-REPO-002` | 128 | "the index file may be corrupted" |
| HEAD 的嵌套子树缺失或损坏 | `LBR-REPO-002` | 128 | 包含受影响的 tree OID；运行 `libra fsck` 或恢复对象后重试 |
| 无效路径编码 | `LBR-CLI-003` | 129 | "path contains invalid characters" |
| 无法哈希文件 | `LBR-IO-001` | 128 | -- |
| 无法列出工作目录 | `LBR-IO-001` | 128 | -- |
| 找不到工作目录 | `LBR-REPO-001` | 128 | -- |
| Bare 仓库 | `LBR-REPO-003` | 128 | "this operation must be run in a work tree" |

## 兼容性说明

- `--porcelain v2` 输出真实的 v2 行语法（带 mode/hash 列的 `1`/`2`/`u`/`?`/`!` 记录）；`--json` 仍是更丰富的结构化表面
- intent-to-add 条目（`add -N`）与 Git 完全一致：v1/短格式为 ` A`；v2 为
  `1 .A N... 000000 000000 <mode> <zero-hash> <zero-hash>`；长格式位于
  “Changes not staged” 下的 `new file:`；JSON 在 `unstaged.new`/`unstaged.intent_to_add` 中；
  绝不进入 `staged.new`
- `-z` 下 Unix porcelain v1/v2 写出 RAW OS 路径字节（不 quote，非 UTF-8 名字无损）；非 `-z` 格式按 `core.quotePath` 处理 `0x7F` 以上字节——默认 `true` 时八进制转义，`false` 时原样写出。非 UTF-8 名字绝不使 status 失败——它保留基础 `??` 行，仅不参与 rename 评分（附 `rename_path_encoding_unsupported` 警告）
- jj 的 `jj status` 始终使用短格式，并且不区分已暂存与未暂存更改（jj 没有暂存区）
- 通过 Git 的 `-M[<n>]` / `--find-renames[=<n>]` 及 `--renames`/`--no-renames` 开关支持重命名检测；四种拼写共享同一 argv last-one-wins 顺序
- 支持 `--column` 列对齐显示；`--no-column`（等价于 `--column=never`）经 clap `overrides_with` 撤销先前的 `--column`（最后出现者生效），status 默认非列式故单独使用为 no-op


> 支持 `--separate-git-dir` 指针布局：当 `<worktree>/.libra` 是指向 `<dir>` 的 `gitdir:` 指针文件（由 `libra clone --separate-git-dir` 创建）时，本命令会解析真实元数据目录并读取 `<dir>/libra.db` 与 `<dir>/objects`，而不是 `<worktree>/.libra`。

已跟踪路径的任一前导分量为符号链接时，该路径按工作区已删除处理，绝不沿链接遍历；因此循环链接或指向仓库外的链接不会令 `status` 失败或被误判为未变更。

`-v`/`--verbose` 在长格式后追加已暂存（HEAD↔index）unified diff；`-vv` 再追加未暂存（index↔worktree）diff，使用 Git 的 `c/`、`i/`、`w/` 前缀。
## Wave AE 补充说明（`GIC-11`）

- 对齐 `-v`（已暂存 `c/`/`i/` 差异）与 `-vv`（已暂存 `c/`/`i/` + 未暂存 `i/`/`w/` 差异）前缀与格式，完成 `GII-10` 验收闭环（`#834`）。

## Wave AG 补充说明（`GIC-04`）

- **参数与解析对齐（`GIC-04` / `#638`）**：支持 `-M=<score>`（含非 UTF-8 `OsStr` argv）、对齐 Git 的仅紧贴 `-u[<mode>]` 语义（`TC-3614`），并新增 `--ignore-submodules[=<when>]`。
- **Porcelain v2 头部与冲突状态（`TC-2734`、`TC-2773`、`TC-2804`）**：按 `# branch.oid` 在前、`# branch.head` 在后的顺序输出，准确格式化 `# branch.ab +0 -0` / `+? -?` 与 `[different]`，将未合并冲突路径排除出 `staged.deleted`，并在 revert 冲突期间输出 `You are currently reverting commit <short-oid>.` 提示。

## Wave AH 补充说明（`GIC-02`、`GIC-14`、`GIC-17`）

- **`status.displayCommentPrefix`（`GIC-02` / `#557`）**：支持级联 `status.displayCommentPrefix`（`TC-2812`/`TC-2813`）。
- **全局 `--bare` 与 `--work-tree`/`GIT_WORK_TREE` 优先级（`GIC-14`、`GIC-17`）**：无显式工作树时拒绝全局 `--bare`，显式 `--work-tree` 或非空 `GIT_WORK_TREE` 按 Git `setup.c` 优先级覆盖 `core.bare=true` 与全局 `--bare`。
