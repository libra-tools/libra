# `libra archive`

从已提交的 tree 快照创建归档。

## 概要

```bash
libra archive [OPTIONS] [TREEISH] [PATH]...
libra archive [--remote=<repo>] [--exec=<cmd>] --list
```

## 说明

`libra archive` 类似 `git archive`：它解析提交、分支、标签、裸树或 `REV:path`（含剥皮到提交或树的附注标签、裸 tree OID 与 `HEAD:`/`HEAD:<subdir>`），遍历该 tree，并把已跟踪文件写成归档。该命令不会修改工作树或索引。

省略 `TREEISH` 时，命令归档 `HEAD`。默认格式是写到 stdout 的未压缩 tar 流。从交互式 shell 运行时，请使用 `--output <FILE>` 将二进制归档字节原子写入文件而非终端。提供 `PATH` 参数时，只归档该 tree 内匹配的文件或目录。

默认情况下，提交来源（含指向提交的附注标签）使用提交者的时间戳，树来源（裸 tree OID、指向树的附注标签或 `REV:path`）在单次命令解析阶段采样一次当前时间并贯穿所有 writer 与 `--remote=.` 路径。显式 `--mtime` 始终优先；早于 1980 年的时间在 ZIP 中回落至 MS-DOS ZIP 纪元（`1980-01-01`）。

TAR 与 ZIP 归档均按需发出显式目录条目（`0755`，末尾带 `/`），仅在目录存在至少一个最终保留的后代条目时在首个后代之前发出；`--verbose` 同样按归档顺序列出目录条目。空子树以及后代被全部过滤排除的目录会被丢弃，不发出空目录条目。

已解析的空树与空子树均是合法归档目标：
- 提交来源的纯 tar / 压缩 tar 产出 10,240 字节归档，唯一头为携带 `comment=<commit-oid>` 的 `pax_global_header`，解包后不含任何文件或目录。
- 直接树来源（如 `HEAD:` 或空 tree OID）的纯 tar / 压缩 tar 产出 10,240 个零字节。
- 对空归档指定非空 `--prefix` 时，TAR 与 ZIP 均只发出对应的 prefix 目录条目（例如 `foo/`）。
- 空 ZIP 目标产出可被标准解析器打开、条目集为空的有效 ZIP 归档。
- 被归档 tree 内 `.gitattributes` / `.libra_attributes` 中的 `export-ignore` 命中的条目会被省略；所有匹配文件均被 `export-ignore` 排除时会产出合法空归档（而 pathspec 完全无匹配或 unborn `HEAD` 仍以 `LBR-CLI-003` 失败）。启用 `export-subst` 时会在匹配文件内展开 Git `$Format:...$` 占位符（`GAW-03`）。
- stdout 与 `-o` 写出失败（包括空归档写出失败）均返回 `LBR-IO-002` 错误；`-o` 采用同目录临时文件原子重命名，失败时不会破坏已有目标文件。

## 选项

| 标志 | 短参数 | 说明 | 默认值 |
|------|--------|------|--------|
| `[TREEISH]` | | 要归档的提交、分支、标签、裸树或 `REV:path` | `HEAD` |
| `[PATH]...` | | 将归档限制为 `TREEISH` 内匹配的文件或目录 | 所有文件 |
| `--list` | `-l` | 列出支持的归档格式并退出（内建 `tar`、`tgz`、`tar.gz`、`zip` 及仓库本地 tar filter） | false |
| `--format <FMT>` | `-f` | 归档格式：`tar`、`tar.gz`、`tgz`、`tar.bz2`、`tbz2`、`tbz` 或 `zip`。省略时从 `-o` 后缀推断，默认回落 `tar` | 由 `-o` 推断 |
| `--output <FILE>` | `-o` | 将归档字节原子写入文件，而不是 stdout | stdout |
| `--prefix <PREFIX>` | | 为归档路径添加相对目录前缀。可重复：每个前缀作用于其后的 `--add-file` / `--add-virtual-file`，最后一个前缀作用于树条目（`--prefix=` 清空前缀）。 | 无 |
| `--verbose` | `-v` | 按归档顺序将每个归档路径（含显式目录条目与前缀）报告到 stderr | false |
| `--add-file=<file>` | | 将未跟踪的工作树普通文件按其相对路径加入归档（位于前方最近 `--prefix` 下）。可重复；不受 `[PATH]...` 过滤；拒绝符号链接、非常规文件、绝对路径与 `..`。 | 无 |
| `--add-virtual-file=<path>:<content>` | | 添加内联文件，内容直接来自命令行而不读取工作树。支持 Git C 风格引号路径（如 `"a:b":content`）；可重复；拒绝空名、缺冒号、未闭引号、绝对路径、`..` 与 `.libra`。 | 无 |
| `--worktree-attributes` | | 使用工作树根属性文件而不是归档树计算 `export-ignore`。 | false |
| `--remote=<repo>` | | 从远端仓库归档（支持当前仓库 `.`、其他本地路径/URL 或已配置远端）；与 `--add-file`/`--add-virtual-file` 互斥；默认拒绝不可达对象 OID（除非配置 `uploadarchive.allowUnreachable=true`）（`GAW-03`）。本地 `file://` URL 按平台路径规则解析（Windows 下 `file:///D:/repo` 解析为 `D:\repo`）；本地 Git 仓库优先调用 `PATH` 上的 `git-upload-archive`，否则回退到 `git upload-archive`。 | 无 |
| `--exec=<cmd>` | | 配合 `--remote=<repo>` 指定远端 `upload-archive` 可执行程序路径（`GAW-03`）。 | 默认 upload-archive |
| `-0`..`-9` / `--compression-level <0-9>` | | `tar.gz`/`tar.bz2`/`zip` 的压缩级别（普通 `tar` 忽略）。`-0`..`-9` 与 `--compression-level` 混用时按命令行顺序最后值生效。ZIP 级别 0 使用 Stored、1–9 使用 Deflated；bzip2 将 0 映射为 1。 | 格式默认值 |
| `--mtime <time>` | | 设置所有归档条目的修改时间，支持 `YYYY-MM-DD`、`YYYY-MM-DD HH:MM:SS ±HHMM`、RFC 3339、ISO 8601 basic 数字偏移（`YYYY-MM-DDTHH:MM:SS±HHMM`）、相对时间或 Unix 时间戳。 | 提交 committer time / 树当前时间 |
| `--end-of-options` | | archive 局部选项终止符：停止选项与 `-0`..`-9` 数字识别，后续 token 均作为位置参数处理。 | N/A |

`--prefix <PREFIX>` 必须是相对路径。绝对前缀和包含 `..` 的前缀会被拒绝，以防止路径穿越。

`PATH` 参数必须是相对且合法 UTF-8 路径，不得包含 `..`。普通名称、通配符以及 `:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)`/`:(attr:...)` magic（含在裸仓中基于归档树求值的 `:(attr:...)`，`GAW-03`/`PLM-01`）均经共享 pathspec 引擎匹配（`--literal-pathspecs` 会将其转为字面）。

Unix 下 `tar`/`tar.gz`/`tar.bz2` 保留 `--output`、`--prefix`、`--add-file`、`--add-virtual-file` 中的原始非 UTF-8 字节；`zip` 支持非 UTF-8 `-o` 输出路径，并对非 UTF-8 归档条目路径以 `LBR-IO-002` fail-closed 拒绝。

### 自定义 Tar 过滤器与格式列表（`--list` / `--remote=<repo> --list`）

- 仓库外运行 `libra archive --list` 仅列出 Git 内建四项（`tar`、`tgz`、`tar.gz`、`zip`），不创建仓库；显式 `--format=tar.bz2`/`tbz2`/`tbz` 依然可用。
- 通过 `tar.<name>.command` 配置的自定义 tar 过滤器按只读配置级联（local/global/system 与 `-c` 覆写）读取：在 `--list` 中按原 subsection 大小写列出，并在 `--format=<name>` 或由 `-o` 后缀推断命中时执行（`GAW-03`）。
- `--remote=<repo> --list` 仅追加同时配置了 `tar.<name>.command` 与 `tar.<name>.remote=true` 的过滤名称。
- `--list` 拒绝多余位置参数（含 `--end-of-options` 之后的 token）；非法过滤配置或读取失败时以非零退出且 stdout 无任何部分输出。

## 示例

```bash
# 将 HEAD 写成未压缩 tar 归档。
libra archive -o project.tar

# 写出 gzip 压缩的发布归档。
libra archive --format=tar.gz --prefix=project-v1.0/ -o project-v1.0.tar.gz v1.0

# 使用数字短选项写出未压缩（Stored）ZIP 归档。
libra archive --format=zip -0 -o stored.zip HEAD

# 归档子树并设置 ISO 8601 basic 数字偏移时间。
libra archive --mtime='2026-01-02T03:04:05+0530' -o src.tar HEAD:src

# 对多个附加文件分别应用不同前缀，并在树条目处清空前缀。
libra archive --prefix=one/ --add-file=NOTES.txt --prefix=two/ --add-virtual-file=hello:world --prefix= -o release.tar HEAD

# 列出内建与仓库本地过滤格式（或仅列出允许 remote 的过滤格式）。
libra archive --list
libra archive --remote=. --list
```

## 输出

成功时，`libra archive` 会把归档字节写到 stdout，或原子写到 `--output <FILE>` 指定的路径，不打印额外成功消息。

Tar 归档保留普通文件、可执行文件 mode、符号链接、显式目录、嵌套路径、空文件及 Unicode/原始 Unix 字节文件名，并按 10,240 字节标准块对齐；提交来源的 tar 包含记录 `comment=<commit-oid>` 的 `pax_global_header`。对于超长路径、超长符号链接目标与扩展元数据，writer 自动写入 POSIX PAX 扩展头（以及适用处的 GNU LongName/LongLink 扩展，`GAW-03`）。

Zip 归档在 `-o` 模式下直接写入可 seek 的临时文件后原子重命名，stdout 模式下使用有界内存缓冲再写出。

## 错误处理

| 场景 | StableErrorCode |
|------|-----------------|
| 未知 `TREEISH`、blob 目标或 unborn `HEAD` | `LBR-CLI-003` |
| `PATH` 未匹配任何归档文件或子树 | `LBR-CLI-003` |
| `--remote=.` 请求不可达对象且未启用 `uploadarchive.allowUnreachable=true` | `LBR-CLI-003` |
| 未知 `--format <FMT>` 或 `--list` 多余位置参数 | `LBR-CLI-002` |
| 不安全的 `--prefix`、`--add-file`、`--add-virtual-file` 或 `PATH` | `LBR-CLI-002` |
| 非法 `--mtime`、非法 filter 配置或 `--remote` 与附加文件混用 | `LBR-CLI-002` |
| 不支持的远端传输或远端 `upload-archive` 执行失败 | `LBR-UNSUPPORTED-001` / `LBR-IO-001` |
| `--add-file=<file>` 路径缺失或不可读 | `LBR-IO-001` |
| `--add-file=<file>` 为符号链接、目录、FIFO 或非常规文件 | `LBR-CLI-002` |
| 无法读取引用的仓库对象 | `LBR-REPO-002` |
| 无法读取 blob 内容或仓库配置 | `LBR-IO-001` |
| 无法创建/写入输出文件、输出目标为符号链接或 ZIP 条目路径非 UTF-8 | `LBR-IO-002` |

失败输出使用 Libra 标准结构化 CLI 错误报告。

## Wave AG 补充说明（`GIC-09`）

- 支持全局 `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE`（含有界 tag 解包）以及裸仓 `<storage>/info/attributes` 的 pinned no-follow 属性加载（覆盖 `export-ignore`、`export-subst` 与 `:(attr:...)` pathspec），正式收口 `DEFER-AR-15`（`TC-0146`、`TC-1065`；`GIC-09` / `#801`）。
