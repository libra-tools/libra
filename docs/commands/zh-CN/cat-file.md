# `libra cat-file`

检查仓库中存储的 Git 对象和 Libra AI 历史对象。

## 概要

```
libra cat-file [OPTIONS] [OBJECT]
libra cat-file <type> <object>
```

## 说明

`libra cat-file` 是类似 `git cat-file` 的低层调试工具。它可以打印任何 Git 对象（commit、tree、blob、tag）的类型、大小或美化内容，也可以检查对象是否存在。

Libra 用 `--ai*` 标志扩展了经典命令，用于检查存储在 `libra/intent` orphan 分支上的 AI 工作流对象（Intent、Task、Run、Plan、PatchSet、Evidence、Session 等）。这为开发者和代理提供了一个单一入口，用于同时内省版本控制对象和 AI 流程产物。

必须且只能指定一个模式标志。

未给出任何模式标志时，双位置参数 `<type> <object>` 形式（如 `libra cat-file commit HEAD`）输出剥离到 `<type>`（`blob`/`tree`/`commit`/`tag`）的**原始字节**（不追加换行）：附注标签按目标逐层剥离（请求 `blob` 时可剥离指向 blob 的 tag），请求 `tree` 时把提交剥离到其 tree（tree 为二进制对象，不是 `-p` 列表）。先解析 `<object>` 再校验 `<type>`：对象名无法解析时以 `LBR-CLI-003`（退出 129）报 `Not a valid object name <object>`；类型名非法（区分大小写）时按 D 型以 `LBR-CLI-002`、退出 `128` 报 `invalid object type "<type>"`；无法剥离到该类型时按 T 型以 `LBR-CLI-003`（退出 129）报 `libra cat-file <object>: bad file`（与 Git 退出 128 属有意差异）。无模式标志给出 1 个或 3+ 个位置参数时以 `LBR-CLI-002`（退出 129）报 `only two arguments allowed in <type> <object> mode, not <n>`。Git 选项模式（`-t`/`-s`/`-p`/`-e`）缺对象时报 `<object> required with '-<c>'`，多于 1 个位置参数时报 `too many arguments`（均为 `LBR-CLI-002`、退出 129）。Batch 模式（`--batch`/`--batch-check`/`--batch-command`，含 `--batch-all-objects`）不接受位置参数，在读取 stdin 之前以 `LBR-CLI-002`（退出 129）报 `batch modes take no arguments`；`--json`/`--machine` 下 `<type> <object>` 输出 `{"mode":"raw","object":<参数>,"object_type":<type>,"hash":<oid>,"size":<字节数>,"content_base64":<标准 base64>}`。AI 模式（`--ai`/`--ai-type`/`--ai-list`/`--ai-list-types`）忽略单个位置 `OBJECT`（给 2+ 个位置参数仍以 `LBR-CLI-002` 拒绝），并在 AI history 分支上操作。

Git 对象模式与 batch 输入复用 `rev-parse` 的严格 resolver：支持 ref/唯一 OID 前缀、`@`、parent 导航、typed/递归 peel、数字 reflog selector 与 `REV:path`，并启用前导 `./`/`../` 相对 tree path（相对当前目录解析，越出工作树时失败；其它命令暂不支持相对 tree path）。resolver 必须消费完整输入，因此 `HEAD^{tree}junk` 这类非法后缀会被拒绝，不会只解析一部分。

Colons inside a ^{/pattern} search are not path separators.

Batch 模式仅把不可解析或不存在的名称输出为 `<input> missing`。ref 数据库读取失败或对象损坏/不可读会让命令以结构化错误失败，避免把存储损坏静默伪装成缺失对象。

Batch 模式逐行读取 stdin，并在读取下一行之前先输出当前行的结果。`--batch` 与 `--batch-check` 不会修剪输入行中的空白（仅去掉行尾 `\n` 与紧邻的 `\r`，对齐 Git）：首尾空格均保留为对象名的一部分，空行输出 ` missing`（此前依赖自动修剪空白的调用方需自行修剪输入）。不带 `--buffer` 时每条结果立即 flush，因此调用方可以保持一个 `cat-file --batch` 进程常驻，通过管道交互式查询。输入按原始字节处理：非 UTF-8 的行无法命名任何对象（ref、对象 id 与 tree 条目名均为 UTF-8），会原样回显字节并输出 `<input> missing`，而不会中止整个 batch。

非 squash 合并因冲突暂停时，`AUTO_MERGE` 也可作为对象 spec，表示含冲突标记的自动结果 tree。它只在该 merge state 的生命周期内存在；干净合并和 squash 合并不会创建它。历史伪引用（`ORIG_HEAD`、`MERGE_HEAD`、`CHERRY_PICK_HEAD`、`REVERT_HEAD`、`REBASE_HEAD`、`FETCH_HEAD`）仍不参与对象解析。

## 选项

| 标志 | 短选项 | 说明 |
|------|-------|-------------|
| `-t` | | 打印对象类型（`commit`、`tree`、`blob`、`tag`）。 |
| `-s` | | 打印对象大小（字节）。 |
| `-p` | | 美化打印对象内容。 |
| `-e` | | 检查对象是否存在。不带 `--json` 时仅退出状态（0 = 存在，1 = 缺失），无 stdout；带 `--json`/`--machine` 时输出 `{ "exists": bool }`，并保持相同退出码。 |
| `--batch-check[=<fmt>]` | | 从 stdin 逐行读对象名，输出 `<sha> <type> <size>`（无法解析时输出 `<input> missing`；空输入行输出 ` missing`）。可选格式原子：`%(objectname)`、`%(objecttype)`、`%(objectsize)`、`%(objectmode)`（tree/index 路径解析出的 6 位八进制 mode，其余情况为空）、`%(rest)`（stdin batch 模式中首个 ASCII 空格或制表符之后的内容；`--batch-command` 与 `--batch-all-objects` 下为空）及 `%%`（字面 `%`）。格式串在读取 stdin 前预检：`%(deltabase)` 与 `%(objectsize:disk)` 显式报不支持（`LBR-UNSUPPORTED-001`，退出 128），未知或未闭合原子报 `fatal: bad cat-file format: …`（`LBR-CLI-002`，退出 128）。 |
| `--batch[=<fmt>]` | | 同 `--batch-check`，并附加 raw 对象内容与换行（空输入行输出 ` missing`）。 |
| `--batch-command[=<fmt>]` | | 从 stdin 逐行读命令：`info <object>`（仅 header）或 `contents <object>`（header + 内容）。`flush` 命令仅在 `--buffer` 下有效；空输入行以 `fatal: empty command in input` 失败（`LBR-CLI-002`，退出码 128）。 |
| `--buffer` | | 对 batch 输出做块缓冲，而不是每个对象 flush 一次（覆盖先前的 `--no-buffer`）。配合 `--batch-command` 时命令先排队，仅在显式 `flush`（或输入结束）时执行；这使 `flush` 生效。需配合 batch 模式（否则报 `'--buffer' requires a batch mode`，退出 129）。 |
| `--no-buffer` | | 每个对象后立即 flush batch 输出而非块缓冲（覆盖先前的 `--buffer`；在 `--batch-command` 中禁用 `flush`）。需配合 batch 模式（否则报 `'--buffer' requires a batch mode`，退出 129）。 |
| `-z` | | 在 batch 模式（`--batch`、`--batch-check`、`--batch-command`）中按 NUL 分隔读取 stdin 输入；除非同时给出 `-Z`，否则输出仍以换行分隔。需配合 batch 模式（否则报 `'-z' requires a batch mode`，退出 129）。 |
| `-Z` | | 在 batch 模式（`--batch`、`--batch-check`、`--batch-command`）中对输入与输出都使用 NUL 分隔（包括 `--batch` / `contents` 原始对象内容之后）。同时给出时覆盖 `-z`。需配合 batch 模式（否则报 `'-Z' requires a batch mode`，退出 129）。 |
| `--batch-all-objects` | | 配合 `--batch`/`--batch-check`，对存储中每个对象（loose + packed）按 id 排序处理，替代从 stdin 读取。需配合 batch 模式（否则报 `'--batch-all-objects' requires a batch mode`，退出 129）；与 `--batch-command` 同用当前显式不支持（`LBR-UNSUPPORTED-001`，退出 128）。 |
| `--follow-symlinks` | | 在 batch 模式（`--batch`、`--batch-check`、`--batch-command`）中只读对象树跟随 `<tree-ish>:<path>` 内的符号链接（最多 40 次，不访问工作区文件系统）；index 形式（`:<path>`）不跟随。四种特殊输出不受格式串影响：`dangling <len>`、`loop <len>`、`notdir <len>`（附输入名）与 `symlink <len>`（附越界路径），以换行或 `-Z` 下的 NUL 分隔。覆盖先前的 `--no-follow-symlinks`。需配合 batch 模式（否则报 `'--follow-symlinks' requires a batch mode`，退出 129）。 |
| `--no-follow-symlinks` | | 在 batch 模式中不跟随符号链接（覆盖先前的 `--follow-symlinks`）；单独用于非 batch 模式时作为无操作接受。 |
| `--ai <ID>` | | 按 ID 美化打印 AI 对象。接受 `TYPE:ID` 以消除歧义。 |
| `--ai-type <ID>` | | 打印给定 ID 的 AI 对象类型。 |
| `--ai-list <TYPE>` | | 列出给定类型的所有 AI 对象（例如 `intent`、`patchset`、`event`）。 |
| `--ai-list-types` | | 列出 history 分支中存在的所有 AI 对象类型。 |
| `[<TYPE>] <OBJECT>` | | Git 对象 spec：哈希/ref、typed peel、数字 reflog selector 或 `REV:path`。`-t`/`-s`/`-p`/`-e` 必需（缺失报 `<object> required with '-<c>'`，多余报 `too many arguments`）；batch 模式拒绝位置参数（`batch modes take no arguments`）；`--ai*` 模式忽略单个位置参数；无模式标志时传两个参数 `<TYPE> <OBJECT>`（如 `libra cat-file commit HEAD`）。 |

### 示例

```bash
# 打印 HEAD 的类型
libra cat-file -t HEAD

# 打印特定对象的大小
libra cat-file -s 40d352ee7190f92dcf7883b8a81f2c730fd8a860

# 美化打印 HEAD 提交
libra cat-file -p HEAD

# 检查 peeled tree 或按路径选中的 blob
libra cat-file -t 'HEAD^{tree}'
libra cat-file -p 'HEAD:src/main.rs'

# 检查存在性（退出码 0 = 存在）
libra cat-file -e abc1234

# 以 JSON 形式检查存在性（{ "exists": bool }；退出码保持不变）
libra cat-file -e abc1234 --json

# 结构化 JSON 类型查询
libra cat-file -t HEAD --json

# 列出所有 AI intent 对象
libra cat-file --ai-list intent

# 美化打印 AI 对象（用 TYPE:ID 消除歧义）
libra cat-file --ai patchset:call_KjR3NB4cQaT5Rm1c7zXjsskQ

# 打印 AI 对象类型
libra cat-file --ai-type debug-local-1772707227

# 列出仓库中的所有 AI 对象类型
libra cat-file --ai-list-types --json
```

## 常用命令

```bash
libra cat-file -t HEAD
libra cat-file -s HEAD
libra cat-file -p HEAD
libra cat-file -t 'HEAD^{tree}'
libra cat-file -p 'HEAD:src/main.rs'
libra cat-file -t HEAD --json
libra cat-file --ai-list-types --json
libra cat-file --ai-list intent
libra cat-file --ai <session-id>
```

## 人类可读输出

- `-t`：在单行打印对象类型（例如 `commit`）
- `-s`：在单行打印字节大小（例如 `342`）
- `-p`：根据类型美化打印内容（与 `git cat-file -p` 一致）：
  - Commit：按存储原样输出对象——全部头字段按原顺序（`tree`、`parent`、`author`、`committer`，以及存在时的 `gpgsig`、`encoding`、`mergetag` 等）、空行和逐字节的提交消息（不追加换行）
  - Tree：每个条目为 `<mode> <type> <hash>\t<name>`，mode 为 Git 的 6 位八进制（`100644`、`100755`、`120000`、`040000`、`160000`），type 为所指对象类型（`blob`、`tree`，gitlink/子模块为 `commit`）
  - Blob：原始内容
  - Tag：tag 头和消息
- `-e`：无输出；对象存在时退出码为 0，否则非零
- `--ai <ID>`：打印格式化摘要（`ai_session` 对象为 session 摘要，其他对象为完整 JSON）
- `--ai-list <TYPE>`：每行一个对象 ID
- `--ai-list-types`：每行一个类型名

## 结构化输出（JSON 示例）

### Type 模式（`-t`）

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "type",
    "object": "HEAD",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "object_type": "commit"
  }
}
```

### Size 模式（`-s`）

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "size",
    "object": "HEAD",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "size": 342
  }
}
```

### Pretty-print 模式（`-p`）-- commit

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "pretty",
    "object": "HEAD",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "object_type": "commit",
    "tree": "def456...",
    "parents": ["abc123..."],
    "author": {
      "name": "Alice",
      "email": "alice@example.com",
      "timestamp": 1711929600,
      "timezone": "+0000"
    },
    "committer": {
      "name": "Alice",
      "email": "alice@example.com",
      "timestamp": 1711929600,
      "timezone": "+0000"
    },
    "message": "feat: add new feature"
  }
}
```

`message` 仅为提交消息（已去除首尾空白），不会包含 `gpgsig`、`encoding` 等额外头字段。

### Pretty-print 模式（`-p`）-- tree

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "pretty",
    "object": "HEAD^{tree}",
    "hash": "def456...",
    "object_type": "tree",
    "entries": [
      { "mode": "100644", "object_type": "blob", "hash": "ce0136...", "name": "a.txt" },
      { "mode": "040000", "object_type": "tree", "hash": "add479...", "name": "src" },
      { "mode": "160000", "object_type": "commit", "hash": "5474b9...", "name": "vendor" }
    ]
  }
}
```

### AI list types

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "ai-list-types",
    "types": ["intent", "patchset", "plan", "run", "task"]
  }
}
```

说明：

- `cat-file -e --json` / `--machine` 会向 stdout 输出 `{ "exists": bool }`，同时保留退出码契约（存在 → 0，格式正确但缺失 → 1，非法对象名 → 129）
- Blob/tag 美化打印 JSON 要求 UTF-8 内容；非文本 payload 会显式失败，而不是返回有损数据

## 设计理由

### 为什么添加 `--ai*` 标志？

Libra 的 AI 代理基础设施将流程产物（intents、plans、tasks、runs、patch sets、evidence、sessions）作为 Git 对象存储在 orphan 分支上。无需单独检查工具，`cat-file` 是自然归宿，因为它已经处理“按 ID 显示对象原始内容”的需求。`--ai*` 标志将这一能力扩展到 AI 对象命名空间，同时保持熟悉接口。这意味着单个命令既能回答“这个提交是什么类型？”，也能回答“这个 AI 计划包含什么？”，这在调试代理工作流时尤其有用。

### Batch 模式与结构化输出

Git 的 batch 模式从 stdin 读取对象 ID（或命令）以批量检查。Libra 已公开 `--batch-check`、`--batch` 和 `--batch-command`（后者逐行分发 `info <object>`、`contents <object>` 与 `flush`），三者共享同一个逐对象 formatter，并支持可选的 `=<format>` 原子展开。`--batch-all-objects`（配合 `--batch`/`--batch-check`）遍历存储中的每个对象——loose 加 packed——按 id 排序，替代从 stdin 读取。对代理而言，仍推荐 `--json`——它在一次调用中返回类型化字段。Batch 输入是流式处理的：每一行都在读取下一行之前得到响应（无 `--buffer` 时立即 flush），非 UTF-8 行输出 `missing` 而不会让 batch 失败。`--buffer` / `--no-buffer`（后者覆盖前者）控制缓冲（对输出做块缓冲而非逐对象 flush；配合 `--batch-command` 时命令排队直到显式 `flush` 或输入结束——这使 `flush` 生效；无 `--buffer` 时 `flush` 以 `fatal: flush is only for --buffer mode` 退出 128，且 `--buffer`/`--no-buffer` 需配合 batch 模式）。`--follow-symlinks` / `--no-follow-symlinks` 用于在 batch 模式下解析 `<tree-ish>:<path>` 时跟随对象树内符号链接。当 batch 格式串含 `%(rest)`（而非转义后的 `%%(rest)`）时，`--batch` 与 `--batch-check` 在 UTF-8 校验之前按首个 ASCII 空格或制表符切分输入行（仅跳过连续空格/制表符，`\v`/`\f` 等不作为分隔符），仅解析前段对象名并把后段原始字节原样写入 `%(rest)`（即使后段含非 UTF-8 字节；`--batch-command` 中 `%(rest)` 恒为空）。

在 `--batch-command` 模式下，每行按 Git 命令表（`contents`、`info`、`flush`）解析：`contents`/`info` 的参数为单个空格之后的全部内容，原样传递、不做空白修剪（例如 `info  HEAD` 按 ` HEAD` 解析，`info HEAD extra` 按 `HEAD extra` 解析）。六类非法输入在刷出此前有效行的响应后以 `fatal:`（`LBR-CLI-002`、退出码 `128`）终止：`empty command in input`、`whitespace before command: '<行>'`、`unknown command: '<行>'`、`info requires arguments` / `contents requires arguments`、`flush takes no arguments`、`flush is only for --buffer mode`。Git 的 `mailmap` 与 `remote-object-info` 命令暂不支持，按未知命令拒绝。

### `-e` 在 `--json` 下如何表现？

默认情况下 `-e`（存在性检查）是静默探测，仅通过退出码传达结果：0 表示对象存在，非零表示不存在。这是布尔谓词的 Unix 约定，脚本可以写 `if libra cat-file -e $hash; then ...`。

对偏好结构化输出的代理，`-e --json`（或 `--machine`）会在 stdout 输出 `{ "exists": bool }` 信封，但**不改变**退出码契约：对象存在仍 exit 0，格式正确但缺失仍 exit 1（JSON 先写出），非法对象名仍是硬错误（`LBR-CLI-003`，exit 129）且不输出信封。

## 参数对比：Libra vs Git vs jj

| 功能 | Libra | Git | jj |
|---------|-------|-----|----|
| 打印对象类型 | `-t` | `-t` | N/A（无直接等价） |
| 打印对象大小 | `-s` | `-s` | N/A |
| 美化打印内容 | `-p` | `-p` | N/A（blob 使用 `jj file show`） |
| 检查存在性 | `-e` | `-e` | N/A |
| Batch 模式 | `--batch`, `--batch-check`, `--batch-command`, `--batch-all-objects`（支持 `%(objectname)`/`%(objecttype)`/`%(objectsize)`/`%(objectmode)`/`%(rest)`/`%%` 原子；`%(deltabase)`/`%(objectsize:disk)` 显式拒绝），逐行流式处理且输入按字节安全处理，`--buffer`、`-z`/`-Z`、`--follow-symlinks` | `--batch`, `--batch-check`, `--batch-command`, `--batch-all-objects`, `--buffer`, `-z`/`-Z`, `--follow-symlinks` | N/A |
| AI 对象检查 | `--ai`, `--ai-type` | N/A | N/A |
| AI 对象列出 | `--ai-list`, `--ai-list-types` | N/A | N/A |
| JSON 输出 | `--json` | 无 | 无 |
| 对象解析 | SHA-1/SHA-256、refs、`@`、`^N`/`~N`、typed/递归 peel、数字 reflog selector、`REV:path` | 完整 rev-parse 语法 | Change IDs、revsets |
| `--filters` | 显式拒绝（`LBR-UNSUPPORTED-001`） | `--filters`（与外部格式互转） | N/A |
| `--textconv` | 显式拒绝（`LBR-UNSUPPORTED-001`） | `--textconv` | N/A |

### 不支持的 Git 选项

以下 Git `cat-file` 选项在 `--help` 中隐藏，并在其它参数校验与读取 stdin 之前以
`LBR-UNSUPPORTED-001`（退出码 `128`、`error: option '<选项>' is not supported by libra cat-file`，
提示 `see the cat-file row of COMPATIBILITY.md for the supported option set`）显式拒绝：

- `--textconv`
- `--filters`
- `--path=<path>`
- `--use-mailmap`
- `--mailmap`
- `--filter=<filter-spec>`
- `--allow-unknown-type`
- `--unordered`

仅选择 Git 默认行为的六个否定形式作为隐藏无操作接受：`--no-use-mailmap`、
`--no-mailmap`、`--no-unordered`、`--no-filter`、`--no-path` 与
`--no-allow-unknown-type`。（Git 不存在 `--no-textconv` / `--no-filters`，不接受。）

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 无效对象 / 修订或无法剥离（`Not a valid object name …`、`libra cat-file <object>: bad file`，T 型） | `LBR-CLI-003` | 129 |
| `<type> <object>` 非法类型名（`invalid object type "<type>"`，D 型，对齐 Git `die()`） | `LBR-CLI-002` | 128 |
| `--batch-command` 输入错误（`empty command in input`、`whitespace before command: '…'`、`unknown command: '…'`、`info requires arguments`、`contents requires arguments`、`flush takes no arguments`、`flush is only for --buffer mode`，D 型，对齐 Git `die()`） | `LBR-CLI-002` | 128 |
| 非法 batch 格式串（`bad cat-file format: unknown atom '…'` / `unterminated atom`，D 型，读取 stdin 前校验） | `LBR-CLI-002` | 128 |
| 不支持的 batch 格式原子（`%(deltabase)`、`%(objectsize:disk)`，X 型，读取 stdin 前校验） | `LBR-UNSUPPORTED-001` | 128 |
| 位置参数个数 / 模式组合错误（`only two arguments allowed in <type> <object> mode, not <n>`、`too many arguments`、`<object> required with '-<c>'`、`batch modes take no arguments`、`<object> is required for Git object modes`，U/C 型） | `LBR-CLI-002` | 129 |
| 无法读取对象数据 | `LBR-IO-001` / `LBR-REPO-002` | 128 |

> 退出码说明：无法解析的对象名与无法剥离（T 型）退出 `129`（`LBR-CLI-003`），与 Git `128` 属有意差异（ADR-PL-02）；Git 以 `die()` 拒绝的类型/内容错误（D 型，如 `invalid object type "<type>"`）以 `LBR-CLI-002` 退出 `128`；用法与参数个数错误（U/C 型）以 `LBR-CLI-002` 退出 `129`。`-e` 存在性探测保持与 Git 完全一致：存在 `0`，格式正确但缺失 `1`（静默），非法名称 `129`。


> 支持 `--separate-git-dir` 指针布局：当 `<worktree>/.libra` 是指向 `<dir>` 的 `gitdir:` 指针文件（由 `libra clone --separate-git-dir` 创建）时，本命令会解析真实元数据目录并读取 `<dir>/libra.db` 与 `<dir>/objects`，而不是 `<worktree>/.libra`。
## Wave AE 补充说明（`CSN-03`）

- 透明遵守 `refs/replace/*`（或 `GIT_REPLACE_REF_BASE` 指定的命名空间，默认 `refs/replace/`）中的对象替换记录。
- 支持通过全局 `--no-replace-objects` 标志或 `GIT_NO_REPLACE_OBJECTS=1` 禁用替换解析（关闭 `DEFER-PM-07`）。
## Wave AF 补充说明（`PLM-02` — 收口 `#537`）

- **格式原子（`DEFER-CF-01`）**：批处理格式串新增 `%(deltabase)` 与 `%(objectsize:disk)`。
- **过滤器与 Mailmap（`DEFER-CF-02/03`）**：公开支持 `--textconv`、`--filters`、`--path <PATH>`、`--use-mailmap`/`--mailmap`/`--no-use-mailmap`、`--filter=<spec>`、`--unordered` 与 `--allow-unknown-type`。
- **批处理模式与动词（`DEFER-CF-03/04/06`）**：支持空格式 `--batch=`/`--batch-check=`、`--batch-all-objects --batch-command`、`mailmap` 与遵循 `transfer.advertiseObjectInfo` 的 `remote-object-info` 动词，以及 `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT`。
