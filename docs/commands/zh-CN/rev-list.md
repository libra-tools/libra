# `libra rev-list`

列出从某个修订可达的提交对象。

## 概要

```bash
libra rev-list [OPTIONS] [<revision>...] [[--] <path>...]
```

## 说明

`libra rev-list` 会将修订输入解析为提交，遍历可达历史，应用可选的父提交数量过滤和计数/限制过滤，并按从新到旧的顺序打印提交 ID。省略 `<revision>` 时，命令默认为 `HEAD`（包括仅给出隐式路径如 `libra rev-list wanted_file` 时）。未提供 `--` 时，按 Git 规则对位置参数做修订/路径消歧：字面量 `..` 优先视为父目录路径；首个不能解析为修订且在工作区存在（相对当前目录 `symlink_metadata`）的参数及其后全部位置参数均按路径处理；进入隐式路径模式后不得再出现非全局选项（报 `option '<opt>' must come before non-option arguments`，`--json`/`--machine` 等全局参数除外），且后续路径必须在工作区存在。若参数既是修订又是工作区文件（如与分支同名的文件 `main`），会报 `ambiguous argument '<arg>': both revision and filename`，需用 `--` 分隔（如 `libra rev-list main --` 或 `libra rev-list -- main`）。输出格式可以通过 `--parents` 增加父提交 ID，也可以通过 `--timestamp` 增加提交者时间戳。`--reverse` 将输出翻转为从旧到新（在提交限制之后应用）。

裸的单一正向修订，且选项仅属于 `-n`/`--max-count`、`--skip`、`--first-parent`、`--date-order` 时，走与默认 `libra log` 相同的日期优先 walker；有限额与无限额同走 walker，因此 `rev-list -n N HEAD` 永远是 `rev-list HEAD` 的前缀。带过滤、范围、多 tip、`--count`、`--objects*`、`--boundary`、`--reverse`、`--all` 等全量选项的调用仍走「全量收集 + `sort_rev_list_commits`」（先过滤再限额），在偏斜历史上可能与带过滤的 `log` 顺序不同。

浅克隆中，`.libra/shallow` 列出的提交会被当作根，因此 `--count HEAD` 只统计已获取的历史。损坏的 `.libra/shallow` 会 fail-closed（`LBR-REPO-002`）。`--parents` 仍打印对象里记录的父提交 ID。

## 选项

| 标志 | 说明 |
|------|-------------|
| `-<N>`, `-n <N>`, `--max-count <N>` | 遍历（或全量路径上过滤）后最多输出 `N` 个提交。接受有符号 32 位整数（允许前导空白与 `+`/`-`），负值表示不限；可重复指定，按 argv 顺序逐次校验并取末者生效；非整数取值报 `'<v>': not an integer`（`LBR-CLI-002`，退出 129，Git 为 128）。合格的单一 tip 调用会在产出 `skip + N` 笔后停止载入。 |
| `--skip <N>` | 输出或计数前跳过前 `N` 个提交。接受有符号 32 位整数，负值视为 `0`；可重复指定并逐次校验，末者生效。 |
| `--reverse` | 反转所选提交的输出顺序。先应用提交限制（`--max-count`/`--skip`），再反转结果。 |
| `--all` | 按 argv 顺序在当前位置纳入所有 ref（分支、远程跟踪分支与标签）及当前 `HEAD`。可重复指定；受前置 `--not` 极性与 `--exclude`（按完整 ref 名匹配，`HEAD` 按 `HEAD` 匹配）影响，并在使用后清空待用排除。 |
| `--not` | 按 argv 顺序翻转其后所有修订参数（含 `^rev`、`A..B` 与 `A...B` 的端点/合并基）及 ref 集合伪选项（`--all`/`--branches`/`--tags`/`--remotes`/`--glob`）的包含/排除极性，直到下一次 `--not`。 |
| `--branches[=<PATTERN>]` | 按 argv 顺序纳入匹配可选 glob `<PATTERN>` 的本地分支（`refs/heads/*`；按去掉 `refs/heads/` 的短名匹配，不含通配符 `*`/`?`/`[`/`\` 时隐含补 `/*`）。受前置 `--not` 与 `--exclude`（按短分支名匹配）影响，用后清空待用排除。 |
| `--tags[=<PATTERN>]` | 按 argv 顺序纳入匹配可选 glob `<PATTERN>` 的标签（`refs/tags/*`；按去掉 `refs/tags/` 的短名匹配，不含通配符时隐含补 `/*`）。受前置 `--not` 与 `--exclude`（按短标签名匹配）影响，用后清空待用排除。 |
| `--remotes[=<PATTERN>]` | 按 argv 顺序纳入匹配可选 glob `<PATTERN>` 的远程跟踪分支（`refs/remotes/*`；按 `origin/main` 等短名匹配，不含通配符时隐含补 `/*`）。受前置 `--not` 与 `--exclude`（按短名匹配）影响，用后清空待用排除。 |
| `--glob=<GLOB_PATTERN>` | 按 argv 顺序纳入 `refs/` 下匹配 `<GLOB_PATTERN>` 的所有引用（不以 `refs/` 开头时自动补 `refs/` 前缀，不含通配符时隐含补 `/*`；不含 `HEAD`）。受前置 `--not` 与 `--exclude`（按完整 `refs/...` 名匹配）影响，用后清空待用排除。 |
| `--exclude=<GLOB_PATTERN>` | 排除匹配 `<GLOB_PATTERN>`（Git `wildmatch`，`*` 可跨 `/`）的引用，仅作用于其后的下一个 `--all`/`--branches`/`--tags`/`--remotes`/`--glob` 伪选项。可多次累积并在下一个伪选项消费后清空；其后无伪选项则忽略。`--all`/`--glob` 按完整 ref 名（含 `HEAD`）匹配，`--branches`/`--tags`/`--remotes` 按去掉前缀的短名匹配。 |
| `--date-order` | 按提交者日期优先顺序（最新优先）显示提交。作为默认单一 tip walker 的 parity no-op。与 Git 不同，Libra 不额外施加 topo「父提交不先于其子提交」约束（仅在提交者日期发生偏斜时可观察到差异）。 |
| `--count` | 只打印过滤后的提交数量。 |
| `--merges` | 只打印至少有两个父提交的 merge commit。 |
| `--no-merges` | 排除至少有两个父提交的 merge commit。 |
| `--min-parents <N>` | 只打印至少有 `N` 个父提交的提交。接受有符号 32 位整数，负值视为 `0`；可重复指定并逐次校验，末者生效。 |
| `--max-parents <N>` | 只打印最多有 `N` 个父提交的提交。接受有符号 32 位整数，负值表示不限；可重复指定并逐次校验，末者生效。 |
| `--parents` | 在每个提交后打印父提交 ID。 |
| `--timestamp` | 在每个提交前打印提交者时间戳，字段顺序与 Git 的 `timestamp commit [parents...]` 一致。 |
| `--header` | 按 Git 原始提交块格式输出：提交行后紧跟原始提交头（逐字节）、空行与四空格缩进的提交消息（跳过首尾空白行、中间空白行输出四个空格），以 NUL（`\0`）结束；`--objects` 行紧接在 NUL 之后。仅影响人读输出（`--count` 与 `--json` 不变）。 |
| `-z` | 以 NUL（`\0`）代替换行符结束人读记录：提交行 `<commit>[ <parents\|children>]\0`，边界行 `<commit>[ <parents\|children>]\0boundary=yes\0`（无 `-` 前缀），`--objects` 行 `<oid>\0path=<path>\0`（根 tree 与 `--no-object-names` 仅输出 `<oid>\0`）。`--count`（仍以 `\n` 结束）与 `--json` 不受影响。与 `--timestamp`、`--header`、`--disk-usage`、`--objects-edge`、`--objects-edge-aggressive`、`--left-right`、`--cherry-mark`、`--cherry` 组合时在遍历前以 `-z option used with unsupported option` 失败（`LBR-CLI-002`，退出 129；Git 为 128）。 |
| `--boundary` | 额外打印处于前沿的边界提交——被列出提交的、自身未被列出的父提交（被 `^spec`/范围起点排除，或在 `--max-count`/`--skip` 切割之外），每个以 `-` 前缀。通常置于列出提交之后；在 `--reverse` 下整个输出流被反转，因此边界提交会置于最前。边界提交经同一渲染路径输出，因此 `--parents`/`--children`/`--timestamp` 元数据会保留（两个与 Git 一致的合并细节：`--first-parent --parents` 下未被遍历的第二父边界以裸 `-id` 输出；`--children` 下边界提交的子提交从输出集派生）。`--count` 会把边界提交计入总数。 |
| `--objects` | 在提交行之后，额外列出从打印的提交可达的、去重后的 tree 与 blob 对象，每个为 `<oid> <path>`。每个提交的根 tree 输出为 `<oid> `（尾随空格、空路径）；子 tree 与 blob 带其工作区相对路径。对象按 pre-order 遍历（先 tree 本身，再按 tree 顺序遍历每个条目，遇到子 tree 立即递归），与 `git rev-list --objects` 一致。对象行始终跟在提交/边界流之后，不受 `--reverse` 重排。从**被排除**提交（如 `A..B` 的 `A` 侧、或 `^rev`）可达的对象被视为 uninteresting 并省略，故范围只列出包含侧新增的对象。`-- <pathspec>` 限定会把遍历裁剪到通往 pathspec 路径上的 tree 以及其下全部内容（根 tree 始终保留）。gitlink/子模块（`160000`）条目被跳过。对象存在性以一次有界批量探测完成；`--missing=<action>` 决定对象缺失时的行为：`error`（默认）以 `LBR-REPO-002` 失败，`allow-any` 丢弃这些行，`print` 丢弃后再在所有普通对象行之后追加 `?<oid>` 行，`allow-promisor` 跳过可从任意已配置 promisor 远端（`remote.<name>.promisor=true`）的远端跟踪引用（`refs/remotes/<name>/*`）到达的预期缺失对象，对无法归因于 promisor 的缺失对象以 `LBR-REPO-002` 失败。存在性探测只检查对象是否存在，不读取对象内容，也不会在部分克隆上触发按需拉取（即使 promisor 远端可达）。与 Git 的有意差异：Libra 按 promisor 远端跟踪引用可达性而非 packfile `.promisor` 标记归因，因此 `remote prune` 删除远端跟踪引用后，仅由该引用可达的缺失对象将不再归因于 promisor。缺失的子树同样以 `?<oid>` 标记（遍历在该处停止）。存储层错误按错误上报，不当作缺失。`--count --objects` 把对象计入总数，但不能与 `--left-right`/`--cherry-mark`/`--cherry` 同用（对象无 side）。 |
| `--objects-edge` | 隐含 `--objects`，并额外以 `-` 前缀打印被排除的边界提交（前沿），供 pack 构建器作为 edge 处理。 |
| `--object-names` / `--no-object-names` | 控制人读 `--objects` 行是否附带路径名（默认 `--object-names`）。`--no-object-names` 仅输出裸 `<oid>`（无尾随空格）。末者生效；仅影响人读输出，不影响提交行、`--count` 及 JSON `objects[].path`。 |
| `--objects-edge-aggressive` | 作为 `--objects-edge` 的别名接受。Git 的 aggressive 变体会标记更多 edge 提交以构建更薄的 pack；Libra 输出相同的边界前沿（有意收窄）。 |
| `--disk-usage[=<human|raw>]` | 输出所选对象的磁盘占用大小而非提交列表；默认 `human`，`raw` 输出字节数，值必须使用 `=`。非 `human`/`raw` 值在任何修订解析与遍历之前即报错：`invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'`（`LBR-CLI-002`，退出 129；Git 为 128）。 |
| `<SPEC>` | 要从中枚举的修订。默认为 `HEAD`。 |

## 常用命令

```bash
libra rev-list
libra rev-list HEAD
libra rev-list --count HEAD
libra rev-list -3 HEAD
libra rev-list -n 5 HEAD
libra rev-list --reverse HEAD
libra rev-list --all
libra rev-list main --not feat
libra rev-list --exclude='refs/remotes/*' --all
libra rev-list --branches=sub/*
libra rev-list --date-order HEAD
libra rev-list --boundary main..feature
libra rev-list --skip 5 --max-count 10 HEAD
libra rev-list --merges HEAD
libra rev-list --no-merges HEAD
libra rev-list --min-parents 1 --max-parents 1 HEAD
libra rev-list --max-parents 0 HEAD
libra rev-list --parents HEAD
libra rev-list --timestamp --parents HEAD
libra rev-list HEAD~1
libra rev-list refs/remotes/origin/main
libra rev-list --objects HEAD
libra rev-list --objects-edge main..feature
libra --json rev-list HEAD
```

## 人类可读输出

默认输出为每行一个提交 ID。父提交数量过滤会在 `--skip`、`--max-count` 和 `--count` 前应用。使用 `--parents` 时，每行格式为 `commit parent...`；使用 `--timestamp` 时，每行格式为 `timestamp commit`；组合使用时为 `timestamp commit parent...`。使用 `--header` 时，每个提交输出提交行、原始提交头与四空格缩进的消息并以 NUL 结束（`--objects` 紧接其后，`--count` 与 JSON 不变）。使用 `-z` 时，记录以 NUL 结束，对象名写为 `\0path=<path>\0`（根 tree 与 `--no-object-names` 省略 `path=`），边界提交写为 `\0boundary=yes\0`（无 `-` 前缀，`--count` 与 JSON 不变）。使用 `--count` 时，输出仍为单行十进制数量，并忽略这些输出格式标志。

```text
abc1234def5678901234567890abcdef12345678
def5678901234567890abcdef12345678abc1234
```

```text
1715788800 abc1234def5678901234567890abcdef12345678 def5678901234567890abcdef12345678abc1234
1715702400 def5678901234567890abcdef12345678abc1234
```

## 结构化输出

使用 `--boundary` 时，前沿提交位于单独的 `boundary[]` 数组（为空时省略）。使用 `--objects`（或 `--objects-edge[-aggressive]`）时，可达的 tree/blob 对象位于单独的 `objects[]` 数组（`{ "oid", "path" }`，为空时省略），去重且顺序与人类输出一致；根 tree 的 `"path"` 为空。`--objects-edge[-aggressive]` 还会以 `-` 前缀填充 `boundary[]` 的 edge 提交。

```json
{
  "ok": true,
  "command": "rev-list",
  "data": {
    "input": "HEAD",
    "commits": [
      "abc1234def5678901234567890abcdef12345678",
      "def5678901234567890abcdef12345678abc1234"
    ],
    "total": 2,
    "count_only": false,
    "parents": false,
    "timestamp": false,
    "merges": false,
    "no_merges": false,
    "min_parents": null,
    "max_parents": null,
    "max_count": null,
    "skip": 0
  }
}
```

当存在 `--parents` 或 `--timestamp` 时，`commits[]` 仍保留纯提交 ID 列表以兼容既有消费者，`entries[]` 提供人类输出所用的可选元数据。

```json
{
  "ok": true,
  "command": "rev-list",
  "data": {
    "input": "HEAD",
    "commits": [
      "abc1234def5678901234567890abcdef12345678"
    ],
    "entries": [
      {
        "commit": "abc1234def5678901234567890abcdef12345678",
        "parents": [
          "def5678901234567890abcdef12345678abc1234"
        ],
        "timestamp": 1715788800
      }
    ],
    "total": 1,
    "count_only": false,
    "parents": true,
    "timestamp": true,
    "merges": false,
    "no_merges": false,
    "min_parents": null,
    "max_parents": null,
    "max_count": 1,
    "skip": 0
  }
}
```

## 参数对比：Libra vs Git vs jj

| 功能 | Libra | Git | jj |
|---------|-------|-----|----|
| 默认目标 | `HEAD` | `HEAD` | 当前修订 |
| 修订导航 | `HEAD~1`、标签、远程引用 | 相同 | revsets |
| 计数与限制 | `--count`、`-n` / `--max-count`、`--skip` | 相同 | revset 函数 |
| 父提交数量过滤 | `--merges`、`--no-merges`、`--min-parents`、`--max-parents` | 相同 | revset 谓词 |
| 父提交输出 | `--parents` | 相同 | revset/template 输出 |
| 时间戳输出 | `--timestamp` | 相同 | template 输出 |
| JSON 输出 | `--json` | 无 | 无 |
| 排序 | 合格单一 tip 走日期优先 walker；其余走全局提交者日期排序 | 可达性 / date-order 遍历 | 取决于 revset |

## 日期优先遍历

合格的裸单一 tip 调用（选项 ⊆ `-n`/`--max-count`、`--skip`、`--first-parent`、`--date-order`）按 committer 时间优先队列遍历；同秒并列按发现序号。无偏斜历史上与全局最新优先一致；偏斜历史上与 Git 的 date-priority 一致，并可能与旧的全局排序不同。

`rev-list -n N HEAD` 是无限额 `rev-list HEAD` 的前缀。存在 `--max-count` 时在产出 `skip + N` 笔后停止载入；无限额合格调用同走 walker、不提前终止。过滤、`--count`、`--objects*`、`--boundary`、`--reverse`、`--all`、范围/多 tip、pathspec 等维持全量收集 + 全局排序（先过滤再限额），与 `log` 过滤路径不对称。

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 修订/路径消歧失败或坏修订（`ambiguous argument '<arg>': unknown revision or path not in the working tree.`、`ambiguous argument '<arg>': both revision and filename`、`<arg>: no such path in the working tree.`、`--` 前或 `^<rev>` 的 `bad revision '<arg>'`；Git 为 128） | `LBR-CLI-003` | 129 |
| 隐式路径之后出现非全局选项（`option '<opt>' must come before non-option arguments`；Git 为 128） | `LBR-CLI-002` | 129 |
| 非整数计数选项（`'<v>': not an integer`；Git 为 128） | `LBR-CLI-002` | 129 |
| 非法 `--disk-usage=<format>`（`invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'`，遍历前校验；Git 为 128） | `LBR-CLI-002` | 129 |
| `-z` 不兼容组合（`-z option used with unsupported option`，遍历前校验；Git 为 128） | `LBR-CLI-002` | 129 |
| 无法读取仓库元数据 | `LBR-IO-001` | 128 |
| 存储的引用/对象损坏 | `LBR-REPO-002` | 128 |
