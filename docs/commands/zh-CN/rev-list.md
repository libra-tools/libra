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
| `--exclude-hidden=<SECTION>` | 按 `git-<SECTION>`（`fetch`、`receive`、`uploadpack`）规则排除隐藏引用，从 `system -> global -> local` 配置库以 fail-closed 严格多值方式读取 `transfer.hideRefs` 与 `<SECTION>.hideRefs`。作用于其后的 `--all` 或 `--glob`（消费前不可重复，也不可置于 `--branches`/`--tags`/`--remotes` 之前）。匹配遵循 Git 末条生效与 `/` 路径边界规则（`!` 取消隐藏、去掉末尾 `/`；因 Libra 无 ref 命名空间，`^` 前缀与无前缀匹配同一名字）。有意差异：同一作用域内全部 `transfer.hideRefs` 排在 `<SECTION>.hideRefs` 之前，不保留两键交错顺序。 |
| `--indexed-objects` | 按 argv 顺序在当前位置纳入 index 中的全部对象（可重复，受前置 `--not` 翻转）。先按 `(路径, stage)` 顺序加入全部 stage（含冲突 stage 1/2/3 与 `add -N` intent-to-add，仅跳过 gitlink）的 blob，再按前序加入由 stage-0 条目只读计算、子树不含未合并或 intent-to-add 条目且存在于当前 `HEAD` 树闭包及本地对象库的树。有意差异：Libra 无 cache-tree 扩展，并以 `HEAD` 树闭包过滤掉 `libra add` 写入的 Operation Log 快照树；暂存后恢复至 `HEAD` 对应内容时仍会列出该树。 |
| `--date-order` | 按提交者日期优先顺序（最新优先）显示提交。作为默认单一 tip walker 的 parity no-op。与 Git 不同，Libra 不额外施加 topo「父提交不先于其子提交」约束（仅在提交者日期发生偏斜时可观察到差异）。 |
| `--count` | 只打印过滤后的提交数量。 |
| `--merges` | 只打印至少有两个父提交的 merge commit。 |
| `--no-merges` | 排除至少有两个父提交的 merge commit。 |
| `--min-parents <N>` | 只打印至少有 `N` 个父提交的提交。接受有符号 32 位整数，负值视为 `0`；可重复指定并逐次校验，末者生效。 |
| `--max-parents <N>` | 只打印最多有 `N` 个父提交的提交。接受有符号 32 位整数，负值表示不限；可重复指定并逐次校验，末者生效。 |
| `--parents` | 在每个提交后打印父提交 ID。 |
| `--timestamp` | 在每个提交前打印提交者时间戳，字段顺序与 Git 的 `timestamp commit [parents...]` 一致。 |
| `--header` | 按 Git 原始提交块格式输出：提交行后紧跟原始提交头（逐字节）、空行与四空格缩进的提交消息（跳过首尾空白行、中间空白行输出四个空格），以 NUL（`\0`）结束；`--objects` 行紧接在 NUL 之后。仅影响人读输出（`--count` 与 `--json` 不变）。 |
| `-z` | 以 NUL（`\0`）代替换行符结束人读记录：提交行 `<commit>[ <parents\|children>]\0`，边界行 `<commit>[ <parents\|children>]\0boundary=yes\0`（无 `-` 前缀），`--objects` 行 `<oid>\0path=<path>\0`（根 tree 与 `--no-object-names` 仅输出 `<oid>\0`）。`--count`（仍以 `\n` 结束）与 `--json` 不受影响。与 `--timestamp`、`--header`、`--disk-usage`、`--objects-edge`、`--objects-edge-aggressive`、`--left-right`、`--cherry-mark`、`--cherry`、`--use-bitmap-index` 组合时在遍历前以 `-z option used with unsupported option` 失败（`LBR-CLI-002`，退出 129；Git 为 128）。 |
| `--full-history` | 带 pathspec 时关闭默认历史简化，沿全部父提交遍历并保留所有与相关父不 TREESAME（同时比较对象 ID 与模式）的提交：单父提交与其父 TREESAME 时省略；合并提交存在相关父时仅与相关父比较（否则与全部父比较），启用父提交改写（`--parents`）时额外保留具有两个及以上相关父的 TREESAME 合并。配合 `--parents` 时，每个父提交沿 TREESAME 链经唯一相关父向下改写至首个不感兴趣或不 TREESAME 的祖先并去重（`--boundary` 单独使用时不开启改写，边界行仍取记录的父提交）。无 pathspec 时为无操作。不带 `--full-history` 的默认模式仍与 Git 存在差异。`--children` 或 `--first-parent` 与 `--full-history` 加 pathspec 同用时以 `LBR-UNSUPPORTED-001`（退出 128）拒绝。 |
| `--ancestry-path[=<COMMIT>]` | 仅保留位于祖先路径上的提交：裸用 `--ancestry-path` 时以底部提交为锚点，传 `--ancestry-path=<COMMIT>`（可重复，取并集）时以显式提交为锚点，按 Git 遍历内标记保留锚点在遍历结果中的后代、锚点本身及其遍历内祖先。裸用且没有底部提交时以 `--ancestry-path given but there are no bottom commits`（`LBR-CLI-002`，退出 129）失败；锚点无法解析为提交时以 `could not get commit for --ancestry-path argument <spec>`（`LBR-CLI-003`，退出 129）失败。带 pathspec 时隐含 `--full-history` 选择与 `--parents` 改写（与 `--children`/`--first-parent` 加 pathspec 组合时以 `LBR-UNSUPPORTED-001` 拒绝）。 |
| `--use-bitmap-index` | 为兼容 Git 作为无操作接受（Libra 不维护可达性位图索引，与 Git 在无位图仓库中的行为一致）。与 `-z` 组合时以 `-z option used with unsupported option`（`LBR-CLI-002`，退出 129）拒绝。 |
| `--boundary` | 额外打印处于前沿的边界提交——被列出提交的、自身未被列出的父提交（被 `^spec`/范围起点排除，或在 `--max-count`/`--skip` 切割之外），每个以 `-` 前缀。通常置于列出提交之后；在 `--reverse` 下整个输出流被反转，因此边界提交会置于最前。边界提交经同一渲染路径输出，因此 `--parents`/`--children`/`--timestamp` 元数据会保留（两个与 Git 一致的合并细节：`--first-parent --parents` 下未被遍历的第二父边界以裸 `-id` 输出；`--children` 下边界提交的子提交从输出集派生）。`--count` 会把边界提交计入总数。 |
| `--cherry-pick` | 省略对称差两侧 patch 等价的提交（有 pathspec 时 patch-id 只看 pathspec 下的变更）。与 `--cherry-mark` 互斥。 |
| `--cherry-mark` | 将 patch 等价提交标为 `=`，非等价提交标为 `+`；与 `--left-right` 同用时 `=` 替代侧标记，非等价提交保留 `<`/`>`。有 pathspec 时 patch-id 只看 pathspec 下的变更。与 `--cherry-pick` 互斥。 |
| `--cherry` | 仅保留右侧对称差提交并标记 patch 等价提交（等价标 `=`，唯一右侧标 `+`，与 `--left-right` 同用时唯一右侧标 `>`，有 pathspec 时 patch-id 只看 pathspec 下的变更）。 |
| `--objects` | 在提交行之后，按 Git 的 pending 顺序额外列出可达的去重 tag、tree 与 blob 对象：先全部提交，再按命令行顺序输出显式给出的非提交起点（CLI tag/tree/blob 及 `--indexed-objects`），再按 pre-order 遍历每个提交的树（先 tree 本身，再按 tree 顺序遍历每个条目，遇子 tree 立即递归）。注释 tag 对象以存储的 tag 名输出为 `<oid> <tag-name>`（tag 链由外向内逐层入队）；`<rev>:<path>` 以 `<path>` 输出；`<rev>^{tree}` 与提交根 tree 输出为 `<oid> `（尾随空格、空路径）。从**被排除**提交或负向非提交端点（`^<tree>`、`^<blob>`、`^<tag>`、`--not --indexed-objects`）可达的对象视为 uninteresting 并省略。`-- <pathspec>` 限定会把遍历裁剪到通往 pathspec 路径上的 tree 以及其下全部内容（根 tree 始终保留）。gitlink/子模块（`160000`）条目被跳过。对象存在性以一次有界批量探测完成；`--missing=<action>` 决定对象缺失时的行为：`error`（默认）以 `LBR-REPO-002` 失败，`allow-any` 丢弃这些行，`print` 丢弃后再在所有普通对象行之后追加 `?<oid>` 行，`allow-promisor` 跳过可从任意已配置 promisor 远端（`remote.<name>.promisor=true`）的远端跟踪引用（`refs/remotes/<name>/*`）到达的预期缺失对象，对无法归因于 promisor 的缺失对象以 `LBR-REPO-002` 失败。存在性探测只检查对象是否存在，不读取对象内容，也不会在部分克隆上触发按需拉取（即使 promisor 远端可达）。与 Git 的有意差异：Libra 按 promisor 远端跟踪引用可达性而非 packfile `.promisor` 标记归因，因此 `remote prune` 删除远端跟踪引用后，仅由该引用可达的缺失对象将不再归因于 promisor。缺失的子树同样以 `?<oid>` 标记（遍历在该处停止）。存储层错误按错误上报，不当作缺失。`--count --objects` 把对象计入总数，但不能与 `--left-right`/`--cherry-mark`/`--cherry` 同用（对象无 side）。 |
| `--in-commit-order` | 与 `--objects` 同用时，在第一个提交后输出 pending 非提交对象，并在每个提交之后立即遍历其树，而不是先输出全部提交；与 `--reverse` 同用时按反转后的提交顺序交织遍历。 |
| `--filter=<FILTER_SPEC>` | 在 `--objects` 输出中按 `<FILTER_SPEC>` 过滤对象（必须配合 `--objects`；只影响输出，不触发部分克隆拉取）。支持 `blob:none`、`blob:limit=<n>[kmg]`（保留严格小于 `<n>` 字节的 blob，溢出拒绝）、`tree:<depth>`（省略深度 `>= depth` 的树与 blob，同一树在更浅深度再现时重新展开）、`object:type=<commit\|tag\|tree\|blob>`、`combine:<a>+<b>`（`+` 两侧支持 URL 百分号编码），可重复指定取交集。命令行显式给出的对象默认豁免过滤（除非被提交根树或父树条目先行访问而撤销，或指定 `--filter-provided-objects`）；显式给出的树不计 `tree:<depth>` 深度。`sparse:oid=` 显式不支持（`LBR-UNSUPPORTED-001`，退出 128），`sparse:path=` 报已移除（`LBR-CLI-002`，退出 129）。 |
| `--no-filter` | 清空此前出现的全部 `--filter=<FILTER_SPEC>`（按 argv 顺序生效）。 |
| `--filter-provided-objects` | 对命令行显式给出的对象同样应用 `--filter=<FILTER_SPEC>`。 |
| `--objects-edge` | 隐含 `--objects`，并额外以 `-` 前缀打印被排除的边界提交（前沿），供 pack 构建器作为 edge 处理。 |
| `--object-names` / `--no-object-names` | 控制人读 `--objects` 行是否附带路径名（默认 `--object-names`）。`--no-object-names` 仅输出裸 `<oid>`（无尾随空格）。末者生效；仅影响人读输出，不影响提交行、`--count` 及 JSON `objects[].path`。 |
| `--objects-edge-aggressive` | 作为 `--objects-edge` 的别名接受。Git 的 aggressive 变体会标记更多 edge 提交以构建更薄的 pack；Libra 输出相同的边界前沿（有意收窄）。 |
| `--disk-usage[=<human|raw>]` | 输出所选对象的磁盘占用大小而非提交列表；默认 `human`，`raw` 输出字节数，值必须使用 `=`。非 `human`/`raw` 值在任何修订解析与遍历之前即报错：`invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'`（`LBR-CLI-002`，退出 129；Git 为 128）。 |
| `<SPEC>` | 要从中枚举的修订或非提交起点（提交、注释 tag、tree、blob，含 `^<tree>`/`^<blob>`/`^<tag>` 排除点）。指向非提交对象的 tag 不再被拒，不带 `--objects` 时输出为空。默认为 `HEAD`。 |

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

`rev-list -n N HEAD` 是无限额 `rev-list HEAD` 的前缀。存在 `--max-count` 时在产出 `skip + N` 笔后停止载入；无限额合格调用同走 walker、不提前终止。过滤、`--count`、`--objects*`、`--boundary`、`--reverse`、`--all`、`--full-history`、`--ancestry-path`、范围/多 tip、pathspec 等维持全量收集 + 全局排序（先过滤再限额），与 `log` 过滤路径不对称。

## 不支持的 Git 选项

以下 Git `rev-list` 选项或选项组合会被显式识别并以 `LBR-UNSUPPORTED-001`（退出码 128）拒绝，而不是作为未知参数报错：

| 选项 / 组合 | 报错与补救方式 |
|---|---|
| `--unpacked` | 报 `option '--unpacked' is not supported by libra rev-list`。补救方式：移除 `--unpacked`，或查阅 `COMPATIBILITY.md` 的 `rev-list` 行了解受支持的选项集合。 |
| `--filter=sparse:oid=<blob>` | 报 `--filter=sparse:oid=<blob> is not supported by libra rev-list`。补救方式：改用受支持的 `--filter` 规格（`blob:none`、`blob:limit=<n>[kmg]`、`tree:<depth>`、`object:type=<type>` 或 `combine:`）。 |
| `--children` 或 `--first-parent` 与 `--full-history` 加 pathspec | 报 `--<children\|first-parent> with --full-history and a pathspec is not supported by libra rev-list`。补救方式：去掉该选项，或不带 pathspec 运行。 |
| `--children` 或 `--first-parent` 与 `--ancestry-path` 加 pathspec | 报 `--<children\|first-parent> with --ancestry-path and a pathspec is not supported by libra rev-list`。补救方式：去掉该选项，或不带 pathspec 运行。 |

## 错误处理

| 场景 | StableErrorCode | 退出码 |
|----------|-----------------|------|
| 修订/路径消歧失败或坏修订（`ambiguous argument '<arg>': unknown revision or path not in the working tree.`、`ambiguous argument '<arg>': both revision and filename`、`<arg>: no such path in the working tree.`、`--` 前或 `^<rev>` 的 `bad revision '<arg>'`；Git 为 128） | `LBR-CLI-003` | 129 |
| 隐式路径之后出现非全局选项（`option '<opt>' must come before non-option arguments`；Git 为 128） | `LBR-CLI-002` | 129 |
| 非整数计数选项（`'<v>': not an integer`；Git 为 128） | `LBR-CLI-002` | 129 |
| 非法 `--disk-usage=<format>`（`invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'`，遍历前校验；Git 为 128） | `LBR-CLI-002` | 129 |
| `-z` 不兼容组合（`-z option used with unsupported option`，遍历前校验；Git 为 128） | `LBR-CLI-002` | 129 |
| `--exclude-hidden=<section>` 参数错误或互斥组合（`unsupported section for hidden refs: <sec>`、`--exclude-hidden= passed more than once`、`options '--exclude-hidden' and '--<branches\|tags\|remotes>' cannot be used together`；Git 为 128/129） | `LBR-CLI-002` | 129 |
| 非法 `--filter=<spec>` 或缺少 `--objects`（`invalid filter-spec '<spec>'`、`expected 'tree:<depth>'`、`'<t>' for 'object:type=<type>' is not a valid object type`、`expected something after combine:`、`sparse:path filters support has been dropped`、`object filtering requires --objects`；Git 为 128） | `LBR-CLI-002` | 129 |
| 裸 `--ancestry-path` 缺少底部提交（`--ancestry-path given but there are no bottom commits`；Git 为 128） | `LBR-CLI-002` | 129 |
| `--ancestry-path=<commit>` 锚点无法解析为提交（`could not get commit for --ancestry-path argument <spec>`；Git 为 128） | `LBR-CLI-003` | 129 |
| 不支持的 `--filter=sparse:oid=<blob>`（`--filter=sparse:oid=<blob> is not supported by libra rev-list`） | `LBR-UNSUPPORTED-001` | 128 |
| 不支持的 `--children`/`--first-parent` 与 `--full-history` 或 `--ancestry-path` 加 pathspec 组合（`--<children\|first-parent> with --<full-history\|ancestry-path> and a pathspec is not supported by libra rev-list`） | `LBR-UNSUPPORTED-001` | 128 |
| 不支持的 `--unpacked`（`option '--unpacked' is not supported by libra rev-list`） | `LBR-UNSUPPORTED-001` | 128 |
| `--exclude-hidden` 读取损坏或较新 schema 的配置库失败（`failed to read hideRefs configuration from <local\|global\|system> config`） | `LBR-IO-001` | 128 |
| 无法读取仓库元数据 | `LBR-IO-001` | 128 |
| 存储的引用/对象损坏 | `LBR-REPO-002` | 128 |
## Wave AF 补充说明（`PLM-03` — 收口 `#538`）

- **对象过滤、位图与磁盘占用（`DEFER-RL-01/02/04/05/06`）**：支持 `--missing=print-info`、`--unpacked`、`--filter=sparse:oid=<blob>`、`--filter-print-omitted`、`t6102` 对象类型诊断、`--disk-usage[=human]` 与 `--use-bitmap-index`。
- **遍历、输入与格式化（`DEFER-RL-03/06`）**：新增 `--stdin`、`--topo-order`、`--graph`、`--pretty`/`--format`/`--oneline`、`--commit-header`/`--no-commit-header`、`--end-of-options` 与默认 TREESAME pathspec 历史简化。
- **隐藏与命名空间引用（`DEFER-RL-08`）**：SQLite 与 Redb 双后端均支持 `--exclude-hidden`、`refs/hidden/*` 与 `refs/namespaces/*`。

## Wave AG 补充说明（`GAW-05`）

- 当遍历遇到包含非提交父对象的提交时，输出与 Git 对齐的 `"not a commit"` 诊断信息（`TC-3498` / `t6102#8`；`GAW-05` / `#670`）。
