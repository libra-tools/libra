# `libra blame`

追踪文件每一行最后由哪个提交引入。

## 概要

```
libra blame [<rev>] [--] <file> [-L <range>]...
libra blame <file> <commit> [-L <range>]...
```

## 说明

`libra blame` 为文件每一行标注最后修改该行的提交哈希、作者名、日期和行号。它从指定修订（默认 HEAD）开始，沿父提交向后遍历提交历史，并使用 diff 操作将行归因到最早引入它们的提交。

浅克隆中，`.libra/shallow` 列出的提交视为根：不跟随其父提交。损坏的 `.libra/shallow` fail-closed（`LBR-REPO-002`）。

输出格式匹配 Git 的 blame 格式以保持熟悉度：每行包含短哈希、作者名（截断为 15 个字符）、日期、行号和行内容。

对于大文件，`-L` 选项可将输出限制到特定行范围，减少计算时间和输出量。

## 选项

| 选项 | 短选项 | 长选项 | 说明 |
|--------|-------|------|-------------|
| 修订 | | 位置参数（可选） | blame 的起始修订，默认为 `HEAD`。支持 Git 顺序（`<rev> [--] <file>`）与旧顺序（`<file> <commit>`）。给出两个裸参数且首项可解析为合法修订（即使同时也存在同名文件）时，按 Git `<rev> <file>` 顺序优先；使用 `-- <file>` 强制按路径解析。排除修订（`^rev`）尚未支持，会以 `LBR-CLI-002` fail-closed 拒绝。 |
| 文件 | | 位置参数（必需） | 要 blame 的文件。必须存在于指定修订中。可置于 `--` 之后以消除与修订名或 `-` 前缀的歧义。 |
| Line range | `-L` | `-L <RANGE>` | 将 blame 限制到一个行范围。可重复传入并自动合并范围。格式见下方。 |
| 显示 email | `-e` | `--show-email` | 默认输出中以 `<email>` 显示作者邮箱代替作者名。 |
| 完整 hash | `-l` | | 显示完整提交 hash 取代缩写。 |
| 禁用缩写 | | `--no-abbrev` | 显示完整提交 hash（覆盖更早的 `--abbrev`，等价于 `-l`）。 |
| 隐藏作者/日期 | `-s` | | 隐藏作者名与时间戳列（仅保留 hash + 行号）。 |
| 显示文件名 | `-f` | `--show-name` | 在每行 hash 列后显示文件名。Libra 不跟踪 rename/copy，故每行都是被 blame 的文件。仅人类格式（porcelain 已打印 `filename`）。 |
| 原始时间戳 | `-t` | | 在日期列显示原始 author 时间戳（epoch 秒）取代格式化日期。 |
| 缩写位数 | | `--abbrev <N>` | 缩写 hash 使用 N 位 hex（最小 4 位；`0` 表示完整 hash；含 `^` 边界且 `N < full_len` 时额外加 1 列宽并夹取到完整 hash 长度，与 Git 一致；与 `-l`/`--no-abbrev` 同时给出时忽略）。 |
| Root | | `--root` | 不把 root 提交当作边界（抑制 `^` 前缀；对应 `blame.showRoot` 配置）。 |
| 空白边界 | `-b` | `--blank-boundary` | 对边界提交显示空白 hash 列（对应 `blame.blankBoundary` 配置）。 |
| 忽略空白 | `-w` | `--ignore-whitespace` | 比较父子两版行时忽略全部空白，使仅空白变更的行归属到更早的提交。与 Git `-w`（ignore-all-whitespace）语义一致。 |
| 移动检测 | `-M[<score>]` | | 重新归因同文件内从父提交移动的行（默认阈值 20 个字母数字字符）。 |
| 复制检测 | `-C[<score>]` | | 检测从父提交其它文件复制的行（可重复；当前共享单父树扫描）。porcelain 的 `filename` 指向来源文件。 |
| 日期格式 | | `--date=<MODE>` | 作者日期列渲染模式（`default` / `short` / `iso` / `iso-strict` / `rfc` / `relative` / `local` / `unix` / `raw` / `format:<strftime>`）。 |
| 增量输出 | | `--incremental` | 输出 Git 增量格式（`<oid> <orig-line> <final-line> <count>` 头部、提交元数据、`boundary` 与末尾 `filename`，不含内容行）。 |
| Porcelain | `-p` | `--porcelain` | 机器可读 porcelain 输出（每个提交一次元数据）。 |
| JSON | | `--json` | 输出结构化 JSON。 |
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

# 使用显式 `--` 分隔符
libra blame -- src/main.rs
libra blame HEAD -- src/main.rs

# 在特定提交上 blame（支持 Git 顺序与旧顺序）
libra blame abc1234 src/main.rs
libra blame src/main.rs abc1234

# Blame 第 10-20 行
libra blame -L 10,20 src/main.rs

# 从第 10 行向前或向后 blame 5 行
libra blame -L 10,+5 src/main.rs
libra blame -L 10,-5 src/main.rs

# 面向代理的 JSON 输出
libra --json blame src/main.rs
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

`revision` 字段包含作为 blame 起点的完整提交哈希。每个行条目同时包含 `short_hash`（8 个字符）和完整 `hash`，便于程序使用。

当文件为空时，`lines` 数组为空，人类输出显示 "File is empty"。

## 设计理由

### 为什么没有 `--reverse`？

Git 的 `blame --reverse` 会显示一行最后存在于哪个修订中，即向前遍历历史而不是向后。这对寻找一行何时被*删除*很有用，但它需要向前历史遍历，计算代价高，并且在架构上不同于普通 blame。Libra 省略此功能，以保持 blame 实现简单快速。要查找一行何时被删除，请使用 `libra log -p -- <file>` 并搜索删除。

### 行范围格式

Libra 的 `-L` 支持数字范围（`N`、`N,M`、`N,+C`、`N,-M` 相对 `N` 向前倒数并夹取到第 1 行）、可重复 `-L`（自动合并范围）以及 `/regex/` 端点（`/regex/`、`/start/,/end/`，以及正则与行号或偏移量混用），与 git 一致；单端点会跨到文件末尾。Git 的 `-L :<funcname>` 函数名选择尚未支持，因为它依赖语言特定配置（`.gitattributes` 的 `diff` driver）。

### 为什么默认 HEAD 而不是工作树？

Git 的 blame 默认使用 HEAD，并要求 `git blame --contents <file>` 才能 blame 工作树版本。Libra 遵循相同约定：blame 始终作用于已提交内容。这保证结果可复现，同一提交上的同一命令总是产生相同输出，而不受工作树状态影响。

### 位置修订与文件路径参数

`libra blame` 支持 Git 的 `[<rev>] [--] <file>` 语法（包括 `-- <file>`、`<rev> -- <file>` 以及裸 `<rev> <file>`），同时向后兼容 Libra 原有的 `<file> <commit>` 顺序：

- `--` 之后必须恰有 1 个 `<file>` 路径，`--` 之前最多 1 个 `<rev>`。
- 传入两个裸参数（`<arg1> <arg2>`）时，若 `<arg1>` 可解析为合法修订（即使同时也是存在的文件路径），优先按 Git 的 `<rev> <file>` 顺序解释；若 `<arg1>` 不是修订且 `<arg2>` 是修订，则沿用旧的 `<file> <commit>` 顺序。文件名与修订同名时，请使用 `-- <file>` 消除歧义。
- 缺少路径（0 个参数）、`--` 后多路径（`-- a b`）、多余裸参数（`a b c`）或尚未支持的排除修订（`^rev`）一律以 `LBR-CLI-002` fail-closed 退出 129，不产生任何 stdout，并在 `--json` 模式下输出结构化错误。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|-----------|-------|-----|----|
| 文件 | `[<rev>] [--] <file>` 或旧顺序 `<file> <commit>` | `[<rev>] [--] <file>` | N/A（jj 没有 blame；使用 `jj annotate`） |
| 修订 | `[<rev>]`（位置参数，默认 HEAD；`^rev` 尚未支持） | `<rev>`（位置参数，默认 HEAD） | `-r <revision>`（在 `jj annotate` 中） |
| 行范围（数字） | `-L N,M` / `-L N,+C` / `-L N,-M` / `-L N`（可重复） | `-L <start>,<end>` | N/A |
| 行范围（正则） | `-L /regex/` / `-L /start/,/end/` | `-L /regex/` | N/A |
| 行范围（函数名） | 不支持 | `-L :<funcname>` | N/A |
| Reverse blame | 不支持 | `--reverse` | N/A |
| 显示 email | `-e` / `--show-email` | `-e` / `--show-email` | N/A |
| 完整 hash | `-l` | `-l` | N/A |
| 禁用缩写 | `--no-abbrev` | `--no-abbrev` | N/A |
| 隐藏作者/日期 | `-s` | `-s` | N/A |
| 显示文件名 | `-f` / `--show-name` | `-f` / `--show-name` | N/A |
| 显示时间戳 | `-t`（原始 epoch；默认格式化） | `-t`（原始时间戳） | N/A |
| 缩写位数 | `--abbrev <N>`（与 Git 一致的列宽与边界对齐） | `--abbrev=<N>` | N/A |
| 不把 root 当边界 | `--root` / `blame.showRoot` | `--root` | N/A |
| 空白边界 | `-b` / `--blank-boundary` / `blame.blankBoundary` | `-b` | N/A |
| 忽略空白 | `-w` / `--ignore-whitespace`（ignore-all-whitespace） | `-w` | N/A |
| 最小行映射 | `--minimal` / `--no-minimal`（后者覆盖前者；经 `similar` 的 RawMyers 求最小编辑脚本） | `--minimal` / `--no-minimal` | N/A |
| Porcelain 格式 | `-p` / `--porcelain` / `--line-porcelain`（含 `boundary` 与首父同路径 `previous`；原始行号仍以最终行号近似） | `-p` / `--porcelain` / `--line-porcelain` | N/A |
| 增量输出 | `--incremental`（头部/元数据/`boundary`/`filename`，无内容行） | `--incremental` | N/A |
| 移动/复制检测 | `-M[<score>]` / `-C[<score>]`（单父树扫描） | `-M` / `-C`（移动/复制检测） | N/A |
| 忽略修订 | 不支持 | `--ignore-rev` / `--ignore-revs-file` | N/A |
| 工作树内容 | 不支持 | `--contents <file>` | N/A |
| 日期格式 | `--date=<mode>` | `--date <format>` | N/A |
| 编码 | 不支持 | `--encoding <encoding>` | N/A |
| JSON 输出 | `--json` | 不支持 | 不支持 |
| Quiet 模式 | `--quiet` | 不支持 | N/A |
| 分页器 | 自动 | 可配置 | 可配置 |

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 仓库外部 | `LBR-REPO-001` | 128 |
| 缺少路径、多余位置参数（`-- a b`、`a b c`）或尚未支持的 `^rev` | `LBR-CLI-002` | 129 |
| 无效修订或缺失文件 | `LBR-CLI-003` | 129 |
| 无效 `-L` 语法或非数字计数 | `LBR-CLI-002` | 129 |
| 空 `-L` 范围（`+0`/`-0`）或非法行号（`0` / 负起始行） | `LBR-CLI-002` | 128 |
| `-L` 起始行超出文件末尾 | `LBR-CLI-003` | 128 |
| 无法读取提交或对象 | `LBR-REPO-002` | 128 |
