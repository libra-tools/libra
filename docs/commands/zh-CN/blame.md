# `libra blame`

追踪文件每一行最后由哪个提交引入。

## 概要

```
libra blame [<options>] [<rev>] [^<rev>] [--] <file> [-L <range>]...
libra blame [<options>] <file> <commit> [-L <range>]...
libra blame --reverse [--first-parent] [<options>] <start>[..<end>] [--] <file>
```

## 说明

`libra blame` 为文件每一行标注最后修改该行的提交哈希、作者名、日期和行号。它从指定修订（默认 HEAD）开始，沿父提交向后遍历提交历史，并使用 diff 操作将行归因到最早引入它们的提交。

浅克隆中，`.libra/shallow` 列出的提交视为根：不跟随其父提交。损坏的 `.libra/shallow` fail-closed（`LBR-REPO-002`）。

输出格式匹配 Git 的 blame 格式以保持熟悉度：每行包含短哈希、作者名（截断为 15 个字符）、日期、行号和行内容。

对于大文件，`-L` 选项可将输出限制到特定行范围，减少计算时间和输出量。

## 选项

| 选项 | 短选项 | 长选项 | 说明 |
|--------|-------|------|-------------|
| 修订 | | 位置参数（可选） | 可选的正起始修订（默认为 `HEAD`）以及/或最多一个排除边界修订（`^<rev>`）。支持 Git 顺序（`[<rev>] [^<rev>] [--] <file>`）与旧顺序（无 `^<rev>` 时的 `<file> <commit>`）。排除修订 `^<rev>` 会使遍历停在该提交及其祖先并保留边界标记（即使设置了 `--root`/`blame.showRoot`）。不含 `^<rev>` 且给出两个裸参数时，若首项可解析为合法修订（即使同时存在同名文件），按 Git `<rev> <file>` 顺序优先；使用 `-- <file>` 强制按路径解析。不支持的修订形式（多个 `^<rev>`、空 `^`、`<file> ^<rev>` 或 `A..B` 范围）以 `LBR-CLI-002` fail-closed 拒绝。 |
| 文件 | | 位置参数（必需） | 要 blame 的文件。必须存在于指定修订中（或当未指定正修订且文件不在 `HEAD` 树中时，在 Unix 上存在于 index stage 0 且工作树普通文件字节完全一致）。可置于 `--` 之后以消除与修订名或 `-` 前缀的歧义。 |
| Line range | `-L` | `-L <RANGE>` | 将 blame 限制到一个行范围。可重复传入并自动合并范围。格式见下方。 |
| 显示 email | `-e` | `--show-email` / `--no-show-email` | 在默认输出中以 `<email>` 显示（或抑制）作者邮箱代替作者名（末次生效，覆盖级联配置 `blame.showEmail`；`CSN-01`）。 |
| 完整 hash | `-l` | | 显示完整提交 hash 取代缩写。 |
| 禁用缩写 | | `--no-abbrev` | 显示完整提交 hash（覆盖更早的 `--abbrev`，等价于 `-l`）。 |
| 隐藏作者/日期 | `-s` | | 隐藏作者名与时间戳列（仅保留 hash + 行号）。 |
| 显示文件名 | `-f` | `--show-name` | 在每行 hash 列后显示归属提交中的来源文件名，并按最长文件名对齐；当 `-C` 将任意行归因到其它文件时也会自动显示。仅人类格式（porcelain 已打印 `filename`）。 |
| 原始时间戳 | `-t` | | 在日期列显示原始 author 时间戳（epoch 秒）取代格式化日期。 |
| 缩写位数 | | `--abbrev <N>` | 缩写 hash 使用 N 位 hex（最小 4 位；`0` 表示完整 hash；含 `^` 边界且 `N < full_len` 时额外加 1 列宽并夹取到完整 hash 长度，与 Git 一致；与 `-l`/`--no-abbrev` 同时给出时忽略）。 |
| Root | | `--root` | 不把 root 提交当作边界（抑制 root 提交的 `^` 前缀；对应 `blame.showRoot` 配置）。显式排除的 `^<rev>` 提交仍按边界显示。 |
| 空白边界 | `-b` | `--blank-boundary` | 对边界提交（含 `^<rev>` 排除边界）显示空白 hash 列（对应 `blame.blankBoundary` 配置）。即使配合超大 `--abbrev`（如 `--abbrev=9000`），空白列宽也夹取到仓库实际 OID 长度（SHA-1 为 40、SHA-256 为 64）。 |
| 忽略空白 | `-w` | `--ignore-whitespace` | 比较父子两版行时忽略全部空白，使仅空白变更的行归属到更早的提交。与 Git `-w`（ignore-all-whitespace）语义一致。 |
| 移动检测 | `-M[<score>]` | | 在历史遍历中重新归因同文件内从父提交移动过来的连续行块（默认阈值 20 个字母数字字符；`0` 取默认值）。 |
| 复制检测 | `-C[<score>]` | | 检测从其它文件复制的连续行块并沿来源文件历史继续追溯。可重复叠加：单次 `-C` 搜索同提交修改/删除的其它文件；两次 `-C -C` 在文件创建提交（含暂存新文件相对 `HEAD`）扩展到父提交全部文件；三次 `-C -C -C` 在每次提交均搜索父提交全部文件。末次显式数字分数生效（裸 `-C` 保留先前的显式分数；默认 20）。 |
| Annotate 布局 | `-c` | | 使用与 `git annotate` 一致的制表符分隔布局（`<hash>\t(<右对齐10列的作者/邮箱>\t<日期>\t<行号>)<内容>`）；按 Git 规则省略 `^` 边界前缀和文件名列，可与 `-e` / `--show-email`、`-l`、`-b`、`--root` 组合。在 `--porcelain`/`--line-porcelain`/`--incremental`/`--json` 下忽略。 |
| 忽略单个修订 | | `--ignore-rev <REV>` | 线性历史下忽略单个非合并提交的改动（修改行块通过模糊 bigram 相似度映射到父提交行；无法映射的纯新增行保留被忽略提交的 OID）。模糊行块匹配在分配指纹前强制执行安全预算（单行上限 64 KiB、单行块上限 4 MiB / 16,384 行、单次调用累计上限 16 MiB、单行块相似度归并操作上限 64M，超限以 `LBR-REPO-003` 退出 128 fail-closed）。非提交对象（如 `X^{tree}`）、缺失修订、合并提交、重复 `--ignore-rev`、直接传入带注释 tag（`DEFER-548-04`）以及与 `--ignore-revs-file` 混用均 fail-closed 且零 stdout。 |
| 忽略修订列表文件 | | `--ignore-revs-file <FILE>` | 忽略 `<FILE>` 中列出的提交（必须解析为普通文件——允许指向普通文件的符号链接，目录、FIFO 及其他非普通文件在 Unix 上通过 `O_NONBLOCK` + `fstat` 立即无阻塞 fail-closed 为 `LBR-IO-001`；每行一个完整仓库 OID；跳过 `#` 注释与空行；按 Git 规则静默跳过 tree/blob OID；带注释 tag OID 解包到目标提交；有界读取上限 16 MiB / 100,000 条）。嵌入 NUL 字节（`invalid object name:`、`LBR-CLI-002`）、无效修订、缺失对象、合并提交、不可读或非普通文件、超预算忽略行块（`LBR-REPO-003`）、重复 `--ignore-revs-file` 及与 `--ignore-rev` 混用均 fail-closed 且零 stdout（`--json` 下输出结构化错误）。 |
| 首父遍历 | | `--first-parent` | 遇到合并提交时仅沿首父继续追溯（合入侧分支的改动归属合并提交本身；遵守 `.libra/shallow` 边界）。同时用于开启合并历史上的 `--reverse --first-parent <start>..<end>`。 |
| 反向追踪 | | `--reverse` | 在 `<start>..<end>`（或 `<start>` 简写为 `<start>..HEAD`）上向前遍历历史，报告 `<start>` 版本每一行最后存在的提交（幸存至范围终点的行归属 `<end>`，最后存在于 `<start>` 的行按 Git 规则标记为边界 `^` / `boundary`）。输出行数与行内容严格来自 `<start>`。支持默认人类输出、`--porcelain` 与 `--json`（SHA-1 与 SHA-256）。非线性合并图必须配合 `--first-parent`（若 `<start>` 不在 `<end>` 的首父链上则 fail-closed）。非法/缺失/逆序范围、缺失或损坏对象以及不支持的修饰符（`-L`、`-M`、`-C`、`--incremental`、`--line-porcelain`、`--ignore-rev`、`--ignore-revs-file`、`-c`、`--root`、`-b`）一律以零 stdout（`--json` 下输出结构化错误）fail-closed。遵守 `.libra/shallow` 并强制执行环路、步数、单 blob 大小（16 MiB）、行数（200,000）与累计扫描（256 MiB）安全预算。 |
| 日期格式 | | `--date=<MODE>` | 作者日期列渲染模式（`default` / `short` / `iso` / `iso-strict` / `rfc` / `relative` / `local` / `unix` / `raw` / `format:<strftime>`）。 |
| 增量输出 | | `--incremental` | 输出 Git 增量格式（使用真实原始行号与连续合组的 `<oid> <orig-line> <final-line> <count>` 头部、提交元数据、`boundary`、`previous` 与末尾 `filename`，不含内容行）。支持 SHA-1（40 位全零 OID）与 SHA-256（64 位全零 OID）暂存新文件未提交行与合成 `Not Committed Yet` 元数据，对未提交组省略 `boundary` 和 `previous` 且不加载提交对象。 |
| Porcelain | `-p` | `--porcelain` | 机器可读 porcelain 输出，包含真实 `<orig-line> <final-line> [<group-size>]` 头部；仅当提交 OID、来源文件名、原始行号与最终行号全部连续时合组（每个提交输出一次元数据，来源文件变化时重新输出 `filename`）。支持暂存新文件未提交行的全零 OID（SHA-1 为 40 位、SHA-256 为 64 位）与合成 `Not Committed Yet` 元数据（`--line-porcelain` 亦已支持）。 |
| JSON | | `--json` | 对已提交与暂存新文件目标均输出稳定 8 字段 `BlameLine` schema 的结构化 JSON（未提交行输出 40/64 位全零 `hash`、`"00000000"` `short_hash`、`"Not Committed Yet"`、`"not.committed.yet"`、合成 `timestamp`/`date`、1-based `line_number` 与精确 `content`）。 |
| Quiet | | `--quiet` | 验证输入但抑制所有 blame 输出。 |

### 行范围格式（`-L`）

`-L` 的每个端点可以是行号或 `/regex/`；单端点会跨到文件末尾（与 git 一致）：

| 格式 | 含义 | 示例 |
|--------|---------|---------|
| `N` | 从第 N 行到文件末尾 | `-L 10` |
| `N,M` | 第 N 到第 M 行（包含两端；结束行超过文件末尾时夹取到末行） | `-L 10,20` |
| `N,+C` | 从第 N 行开始的 C 行 | `-L 10,+5`（第 10-14 行） |
| `N,-M` | 以第 N 行结束向前倒数 M 行（跨过第 1 行时夹取到第 1 行） | `-L 3,-4`（第 1-3 行） |
| `/regex/` | 从首个匹配该正则的行到文件末尾 | `-L '/fn main/'` |
| `/start/,/end/` | 从首个 `/start/` 匹配到其后首个 `/end/` 匹配 | `-L '/fn main/,/^}/'` |
| `/start/,M` 或 `N,/end/` | 正则端点与行号或偏移量混用 | `-L 10,/^}/` |

行号从 1 开始。可重复使用 `-L` 合并多个范围。结束行越界夹取到末行，负向计数跨过文件开头夹取到第 1 行（与 Git 一致）。起始行越界退出 128（`LBR-CLI-003`），空相对计数（`+0`/`-0`）或行号 `0` 退出 128（`LBR-CLI-002`），非数字计数或无匹配的 `/regex/` 退出 129（`LBR-CLI-002`）。

```bash
# 从第 42 行 blame 到文件末尾
libra blame -L 42 src/main.rs

# Blame 一个范围
libra blame -L 10,20 src/main.rs

# 从第 3 行向前倒数 4 行（夹取到第 1-3 行）
libra blame -L 3,-4 src/main.rs

# 从正则匹配 blame 到正则匹配
libra blame -L '/fn main/,/^}/' src/main.rs

# 从第 100 行开始 blame 5 行
libra blame -L 100,+5 src/main.rs
```

## 常用命令

```bash
# Blame HEAD 中的文件
libra blame src/main.rs

# 使用显式 `--` 分隔符或排除边界修订
libra blame -- src/main.rs
libra blame HEAD -- src/main.rs
libra blame ^HEAD~3 -- src/main.rs
libra blame -b --abbrev=10 ^HEAD -- src/main.rs

# 在特定提交上 blame（支持 Git 顺序与旧顺序）
libra blame abc1234 src/main.rs
libra blame src/main.rs abc1234

# 非连续行范围的 porcelain 输出
libra blame --porcelain -L1,1 -L3,3 src/main.rs

# Blame 第 10-20 行
libra blame -L 10,20 src/main.rs

# 从第 10 行向前或向后 blame 5 行
libra blame -L 10,+5 src/main.rs
libra blame -L 10,-5 src/main.rs

# 跨文件与跨提交复制归因（`-C` / `-C -C` / `-C -C -C`）
libra blame -f -C -C1 HEAD -- cow
libra blame -f -C -C1 -- horse
libra blame -L2 -C -C -C1 tres

# Annotate 制表符布局（含或不含邮箱）
libra blame -c src/main.rs
libra blame -c -e src/main.rs

# 忽略单个格式化提交或修订列表文件
libra blame --ignore-rev abc1234 src/main.rs
libra blame --ignore-revs-file .git-blame-ignore-revs src/main.rs

# 跨合并提交仅沿首父追溯
libra blame --first-parent src/main.rs

# 反向 blame：查找每一行最后存在的提交（线性历史或首父合并链）
libra blame --reverse A0..A3 -- src/main.rs
libra blame --reverse A0 src/main.rs
libra blame --porcelain --reverse --first-parent A0..A3 -- src/main.rs

# 面向代理的 JSON 输出
libra --json blame src/main.rs
libra --json blame --reverse A0..A3 -- src/main.rs
```

## 人类可读输出

```text
abc12345 (Author Name     2026-03-30 10:00:00 +0800 1) line content
def67890 (Other Author    2026-03-28 14:30:00 +0800 2) another line
abc12345 (Author Name     2026-03-30 10:00:00 +0800 3) third line
```

每一行显示：
- **短哈希**（8 个字符）：最后更改此行的提交。
- **作者名**（填充到 15 个字符，过长时用 `...` 截断）。
- **日期**：以本地时区格式化为 `YYYY-MM-DD HH:MM:SS +ZZZZ`。
- **行号**：文件中的 1-based 行号。
- **内容**：实际行内容。

`--quiet` 会验证修订、文件和行范围，但抑制所有输出。这适合脚本检查（“此文件在此修订中是否存在？”）。

连接到终端时，输出会自动分页。

## 结构化输出（JSON）

```json
{
  "ok": true,
  "command": "blame",
  "data": {
    "file": "tracked.txt",
    "revision": "abc123...",
    "lines": [
      {
        "line_number": 1,
        "short_hash": "abc12345",
        "hash": "abc123...",
        "author": "Test User",
        "date": "2026-03-30T10:00:00+00:00",
        "content": "tracked"
      }
    ]
  }
}
```

`revision` 字段包含作为 blame 起点的完整提交哈希。每个行条目保持既有 8 字段 `BlameLine` schema（`line_number`、`short_hash`、`hash`、`author`、`author_email`、`date`、`timestamp`、`content`），内部追踪的原始行号和边界标志不暴露到 JSON。

当文件为空时，`lines` 数组为空，人类输出显示 "File is empty"。

## 设计理由

### 反向 blame（`--reverse`）

`libra blame --reverse` 在有界修订链 `<start>..<end>`（或 `<start>` 简写为 `<start>..HEAD`）上*向前*遍历历史，将 `<start>` 文件版本的每一行归因到它**最后**仍然存在的提交（便于定位一行何时被修改或删除）。一直幸存到 `<end>` 的行归属 `<end>`（无 `boundary`/`previous`），最后存在于 `<start>` 的行按 Git 规则标记为边界提交（人类输出带 `^` 前缀、`--porcelain` 输出 `boundary`），且 `<end>` 之前的提交在后继提交仍包含该文件时于 `--porcelain` 输出 `previous <next-commit> <file>`，与 Git 逐字节一致。

为确保前向遍历确定且有界：
- 线性历史可直接使用 `--reverse <start>..<end>`；合并图必须联用 `--reverse --first-parent <start>..<end>`，仅沿 `<end>` 的首父链回溯到 `<start>`（未传 `--first-parent` 遇到合并提交、或 `<start>` 不在 `<end>` 首父链上时均 fail-closed 且零 stdout）。
- 不支持的修饰符组合（`-L`、`-M`、`-C`、`--incremental`、`--line-porcelain`、`--ignore-rev`、`--ignore-revs-file`、`-c`、`--root`、`-b`）一律以 `cannot use <flag> with --reverse`（`LBR-CLI-002`、退出 129、零 stdout）fail-closed。
- 遍历遵守 `.libra/shallow`，检测提交环路，并强制执行步数、单 blob（16 MiB）、行数（200,000）与累计扫描（256 MiB）预算（超限报 `LBR-REPO-003`、退出 128）。

### 行范围格式

Libra 的 `-L` 支持数字范围（`N`、`N,M`、`N,+C`、`N,-M` 相对 `N` 向前倒数并夹取到第 1 行）、可重复 `-L`（自动合并范围）以及 `/regex/` 端点（`/regex/`、`/start/,/end/`，以及正则与行号或偏移量混用），与 git 一致；单端点会跨到文件末尾。Git 的 `-L :<funcname>` 函数名选择尚未支持，因为它依赖语言特定配置（`.gitattributes` 的 `diff` driver）。

### 为什么默认 HEAD 而不是工作树？

当文件已在 `HEAD` 树中存在或用户显式指定了正修订（含 `HEAD -- <file>`）时，`libra blame` 始终从提交树读取而非 index 或工作树，保证已提交归因可复现；全过程只读，绝不修改 `.libra/index` 或工作树。

当**未**指定显式正修订且目标文件不在 `HEAD` 树中、但以普通文件暂存于 index stage 0 时（如复制并暂存的新文件 `horse`），Libra 在 Unix 上通过逐组件 `openat(..., O_DIRECTORY | O_NOFOLLOW)` 与读后 `".."` 父链/`fstat`/`fstatat`/index 复核获取并发安全只读快照，在 `-C` 下沿 `HEAD` 历史追溯复制来源，并将无法归因的新行标记为未提交身份（`Not Committed Yet`、`<not.committed.yet>`、与仓库 hash 格式匹配的全零 OID，不加载提交对象）。冲突 stage（1/2/3）、工作树文件缺失或字节不一致、非普通文件模式（符号链接 `0120000` / gitlink `0160000`）、父目录符号链接逃逸、并发路径/文件/index 竞态以及 Windows 仅工作树暂存读取（`DEFER-548-05`）均以 `LBR-CLI-003` fail-closed；index 指向缺失 blob 以 `LBR-REPO-002` fail-closed。默认人类输出、`--porcelain`、`--line-porcelain`、`--incremental`（未提交组省略 `previous` 和 `boundary`）以及 `--json`（完整 8 字段 `BlameLine`）均已同时支持 SHA-1 与 SHA-256 仓库的未提交行。

### 位置修订与文件路径参数

`libra blame` 支持 Git 的 `[<rev>] [^<rev>] [--] <file>` 语法（包括 `-- <file>`、`<rev> -- <file>`、`^<rev> <file>`、`^<rev> -- <file>`、`<rev> ^<rev> -- <file>` 以及裸 `<rev> <file>`），同时向后兼容 Libra 原有的 `<file> <commit>` 顺序：

- `--` 之后必须恰有 1 个 `<file>` 路径，`--` 之前最多 1 个正修订 `<rev>` 和最多 1 个排除边界修订 `^<rev>`。
- 未带 `--` 但含 `^<rev>` 时，`<file>` 必须位于最后（`^<rev> <file>`、`<rev> ^<rev> <file>` 或 `^<rev> <rev> <file>`）；省略正修订时默认从 `HEAD` 开始并在排除提交及其祖先处停止遍历。
- 不含 `^<rev>` 且传入两个裸参数（`<arg1> <arg2>`）时，若 `<arg1>` 可解析为合法修订（即使同时也是存在的文件路径），优先按 Git 的 `<rev> <file>` 顺序解释；若 `<arg1>` 不是修订且 `<arg2>` 是修订，则沿用旧的 `<file> <commit>` 顺序。文件名与修订同名时，请使用 `-- <file>` 消除歧义。
- 缺少路径（0 个参数）、`--` 后多路径（`-- a b`）、多余裸参数（`a b c`）、多个排除修订（`^A ^B`）、空 `^`、`<file> ^<rev>` 或尚未支持的范围语法（`A..B`）一律以 `LBR-CLI-002` fail-closed 退出 129，不产生任何 stdout，并在 `--json` 模式下输出结构化错误。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|-----------|-------|-----|----|
| 文件 | `[<rev>] [^<rev>] [--] <file>` 或旧顺序 `<file> <commit>` | `[<rev>] [--] <file>` | N/A（jj 没有 blame；使用 `jj annotate`） |
| 修订 | `[<rev>]`（默认 HEAD）+ 单个排除边界 `^<rev>` | `<rev>` / `^<rev>` / 修订范围 | `-r <revision>`（在 `jj annotate` 中） |
| 行范围（数字） | `-L N,M` / `-L N,+C` / `-L N,-M` / `-L N`（可重复） | `-L <start>,<end>` | N/A |
| 行范围（正则） | `-L /regex/` / `-L /start/,/end/` | `-L /regex/` | N/A |
| 行范围（函数名） | 不支持 | `-L :<funcname>` | N/A |
| Reverse blame | `--reverse <start>[..<end>]`（线性历史与 `--first-parent` 合并链；支持默认人类、`--porcelain` 与 `--json` 双哈希；非首父合并图及 `-L`/`-M`/`-C`/`--incremental`/`--line-porcelain`/`--ignore-rev`/`--ignore-revs-file`/`-c`/`--root`/`-b` 一律 fail-closed） | `--reverse` | N/A |
| 显示 email | `-e` / `--show-email` / `--no-show-email` 与 `blame.showEmail`（默认人类格式与 `-c -e`） | `-e` / `--show-email` / `--no-show-email` 与 `blame.showEmail` | N/A |
| Annotate 布局 | `-c`（制表符分隔布局，支持 `-c -e`） | `-c` | N/A |
| 完整 hash | `-l` | `-l` | N/A |
| 禁用缩写 | `--no-abbrev` | `--no-abbrev` | N/A |
| 隐藏作者/日期 | `-s` | `-s` | N/A |
| 显示文件名 | `-f` / `--show-name`（来源文件名对齐；跨文件 `-C` 自动显示） | `-f` / `--show-name` | N/A |
| 显示时间戳 | `-t`（原始 epoch；默认格式化） | `-t`（原始时间戳） | N/A |
| 缩写位数 | `--abbrev <N>`（与 Git 一致的列宽与边界对齐；`-b` 夹取到 OID 长度） | `--abbrev=<N>` | N/A |
| 不把 root 当边界 | `--root` / `blame.showRoot`（排除边界 `^<rev>` 仍保留边界） | `--root` | N/A |
| 空白边界 | `-b` / `--blank-boundary` / `blame.blankBoundary` | `-b` | N/A |
| 忽略空白 | `-w` / `--ignore-whitespace`（ignore-all-whitespace） | `-w` | N/A |
| 最小行映射 | `--minimal` / `--no-minimal`（后者覆盖前者；经 `similar` 的 RawMyers 求最小编辑脚本） | `--minimal` / `--no-minimal` | N/A |
| Porcelain 格式 | `-p` / `--porcelain` / `--line-porcelain`（真实 `<orig-line> <final-line>` 头部、非连续合组拆分、`boundary`、首父同路径 `previous` 及 SHA-1/SHA-256 暂存未提交行） | `-p` / `--porcelain` / `--line-porcelain` | N/A |
| 增量输出 | `--incremental`（真实 `<orig-line> <final-line> <count>` 分组、元数据/`boundary`/`previous`/`filename`，无内容行；支持 SHA-1/SHA-256 暂存未提交行并省略 `previous`） | `--incremental` | N/A |
| 移动/复制检测 | `-M[<score>]` / `-C[<score>]`（三级 `-C`/`-C -C`/`-C -C -C`、跨提交来源历史追溯与 Unix 暂存新文件归因；Windows 暂存读取延后 `DEFER-548-05`） | `-M` / `-C`（移动/复制检测） | N/A |
| 忽略修订 | `--ignore-rev <rev>`（单个非合并提交）/ `--ignore-revs-file <file>`（多提交、`#` 注释、空行、tree/blob 静默跳过、带注释 tag OID 解包；合并/重复/混用/直接注释 tag 延后 `DEFER-548-04`） | `--ignore-rev` / `--ignore-revs-file` | N/A |
| 首父遍历 | `--first-parent`（遇到合并提交仅沿首父遍历；尊重浅克隆边界） | `--first-parent` | N/A |
| 工作树内容 | 不支持 | `--contents <file>` | N/A |
| 日期格式 | `--date=<mode>` | `--date <format>` | N/A |
| 编码 | 不支持 | `--encoding <encoding>` | N/A |
| JSON 输出 | `--json`（已提交及 SHA-1/SHA-256 暂存新文件目标） | 不支持 | 不支持 |
| Quiet 模式 | `--quiet` | 不支持 | N/A |
| 分页器 | 自动 | 可配置 | 可配置 |

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 仓库外部 | `LBR-REPO-001` | 128 |
| 缺少路径、多余位置参数（`-- a b`、`a b c`）或不支持的修订语法（`^A ^B`、`^`、`<file> ^<rev>`、非 `--reverse` 下的 `A..B`） | `LBR-CLI-002` | 129 |
| `--reverse` 不支持的修饰符（`-L`、`-M`、`-C`、`--incremental`、`--line-porcelain`、`--ignore-rev`、`--ignore-revs-file`、`-c`、`--root`、`-b`）、未传 `--first-parent` 的非线性合并图、非法/缺失/逆序反向范围或 `<start>` 不在 `<end>` 首父链上 | `LBR-CLI-002` | 129 |
| 无效修订或缺失文件 | `LBR-CLI-003` | 129 |
| 无效 `-L` 语法或非数字计数 | `LBR-CLI-002` | 129 |
| 空 `-L` 范围（`+0`/`-0`）或非法行号（`0` / 负起始行） | `LBR-CLI-002` | 128 |
| `-L` 起始行超出文件末尾 | `LBR-CLI-003` | 128 |
| 暂存冲突 stage（1/2/3）、工作树缺失/字节不一致、非普通模式（`0120000`/`0160000`）、符号链接逃逸、并发竞态或 Windows 暂存读取（`DEFER-548-05`） | `LBR-CLI-003` | 129 |
| 混用 `--ignore-rev` + `--ignore-revs-file`、重复 `--ignore-rev`/`--ignore-revs-file`、忽略合并提交或直接带注释 tag（`DEFER-548-04`）、嵌入 NUL 字节（`invalid object name:`）、非法 OID 语法或超大 `--ignore-revs-file` | `LBR-CLI-002` | 129 |
| 不可读或非普通文件的 `--ignore-revs-file`（文件缺失、目录、FIFO 或设备文件） | `LBR-IO-001` | 128 |
| 不存在或非提交的 `--ignore-rev`（如 `X^{tree}`），或 `--ignore-revs-file` 中的缺失对象 OID | `LBR-CLI-003` | 129 |
| 历史遍历、复制扫描、目录树枚举、反向遍历（单 blob 16 MiB、200,000 行、累计扫描 256 MiB）或忽略行块模糊匹配超出安全预算（单行 64 KiB、单行块 4 MiB / 16,384 行、累计 16 MiB、64M 相似度归并操作） | `LBR-REPO-003` | 128 |
| 无法读取提交、树、index、tag 或暂存 blob 对象 | `LBR-REPO-002` | 128 |
## Wave AE 补充说明（`DFP-21`）

- 新增 `--indent-heuristic` 与 `--no-indent-heuristic`（后出现优先，覆写 `diff.indentHeuristic`）以对齐 hunk/行归属启发式（`t4061`）。
- 支持 `old..new` 提交范围语法（`libra blame old..new <file>`）。
## Wave AF 补充说明（`LSD-01` — 收口 `#548`）

- **完整 ignore-rev 与 reverse 对齐（`DEFER-548-02/04`）**：`--ignore-rev` / `--ignore-revs-file` 支持附注标签剥离、重复/混合级联与合并提交忽略；`--reverse` 支持非 `--first-parent` 合并 DAG 并解除先前修饰符限制。
- **完整选项与归因增强（`DEFER-548-01/03/05`）**：支持 `-L :<funcname>`、`-n`/`--show-number`、`--contents <FILE>`、`--color-lines`、`--color-by-age`、`--score-debug`、`--progress`/`--no-progress`、`--show-stats`、完整 porcelain `previous` 头以及 Windows 仅工作树 staged blame。

## Wave AH 补充说明（`CSN-04`、`GIC-02`）

- **配置与编码对齐**：遵循级联 `diff.indentHeuristic`、`core.quotePath`（`GIC-02` / `#557`）以及 `i18n.logOutputEncoding`（`CSN-04` / `#762`）。
