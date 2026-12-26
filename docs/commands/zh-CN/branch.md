# `libra branch`

创建、删除、重命名、检查或列出分支。

**别名：** `br`

## 概要

```
libra branch [<new_branch>] [<commit_hash>]
libra branch [--create-reflog] -f <name> [<start-point>]
libra branch [-t | --track[=direct|inherit] | --no-track] <new_branch> [<start-point>]
libra branch -l [-r | -a] [--contains <commit>] [--no-contains <commit>] [--points-at <object>] [--merged [<commit>]]... [--no-merged [<commit>]]... [--forked <pattern>]... [--sort <key>]... [--no-sort] [-i | --ignore-case] [--format <format>] [--omit-empty] [--column[=<mode>]] [-v | --verbose] [--abbrev[=<n>] | --no-abbrev] [<pattern>...]
libra branch -d <name>
libra branch -D <name>
libra branch -r (-d | -D) <remote>/<branch>
libra branch (-m | -M) [<old>] <new>
libra branch --git-compat -m [<old>] <new>
libra branch -m -f [<old>] <new>
libra branch (-c | -C) [<old>] <new>
libra branch -c -f [<old>] <new>
libra branch -u <upstream> [<branch>]
libra branch --edit-description [<branch>]
libra branch --show-current
```

## 说明

`libra branch` 管理存储在 SQLite 数据库中的本地和远程跟踪分支引用。不带参数时，它按 refname 列出本地分支，用 `*` 标记当前分支、用 `+ ` 标记在其它 linked worktree 中检出的分支（不再置顶）。`-v` / `-vv` 按本次最长显示名对齐名称列，分离 HEAD 时首行为 `* (HEAD detached at <target>)`（分离后继续移动 HEAD 时为 `* (HEAD detached from <target>)`，优先保留 `checkout`/`switch` 写入 reflog 的标签或引用目标，原始 OID 回退 `<abbrev7>`）。`-a` 将远程跟踪名显示为 `remotes/<remote>/<branch>`，`-r` 省略 `remotes/` 前缀。已缓存的远程 HEAD 在 `-a` 下显示为 `remotes/<remote>/HEAD -> <remote>/<branch>`，在 `-r` 下为 `<remote>/HEAD -> <remote>/<branch>`（JSON 仍使用完整名 `refs/remotes/<remote>/HEAD`）。给出位置参数 `<new_branch>` 时，它会创建一个指向 HEAD 的新分支；如果同时提供 `<commit_hash>`，则指向该提交。若新分支名与已有分支构成目录/文件命名空间冲突（D/F 冲突，例如 `o` 与 `o/p`），命令以退出码 128 失败并点名冲突引用 `'refs/heads/<conflicting>' exists`。

删除有两种形式：`-d` 执行安全删除，移除前会检查该分支是否已完全合并到当前分支；`-D` 无论合并状态如何都会强制删除。两者都拒绝删除你当前所在的分支，并支持在目标解析为本地分支时展开 `@{upstream}`/`@{u}`/`@{push}`/`@{-N}`（若解析为远程跟踪分支则报错拒绝且不触碰同名本地分支）。将 `-r` 与 `-d`/`-D` 组合（`libra branch -r -d <remote>/<branch>` / `-r -D <remote>/<branch>`）可原子删除对应的远程跟踪分支及其 reflog（仅当 `@{upstream}`/`@{u}`/`@{push}` 解析为 `refs/remotes/...` 时展开，并拒绝本地上游与 `@{-N}` 且零写入；与 Git 一致不做合并检查，且不触碰同名本地分支、`branch.<name>.*` 配置和分支元数据）；传入 `refs/remotes/...` 全名或不存在的名称以退出码 1 报 `remote-tracking branch '<name>' not found` 且无任何写入副作用。

`branch -f <名称> [<起点>]` 可创建新分支或重置已有分支（当上游或推送目标解析为本地分支时，支持将大小写不敏感的 `@{upstream}` / `@{u}` / `<branch>@{upstream}` / `<branch>@{u}` 与 `@{push}` / `<branch>@{push}` 解释为该本地分支名——分离 HEAD 下显式 `<branch>@{upstream}`/`<branch>@{u}`/`<branch>@{push}` 仍可按指定分支解析，而隐式 `@{upstream}`/`@{u}`/`@{push}` 报 `HEAD does not point to a branch` 失败；解析为远程跟踪分支时 fail-closed 拒绝且不改写任何引用）。单独使用 `branch -f` 或 `branch --list -f` 会列出分支（对齐 Git）。已有分支若在当前或其他 worktree 中检出，则拒绝重置；protect/archive 元数据也会以 `LBR-POLICY-001` 拒绝，`--force` 不会绕过策略。请先将相关 worktree 切到其他分支，或显式解除策略后再重试。重置会输出 `Reset branch`（`--json` 为 `data.action = "reset"`），并在分支 reflog 中记录旧、新指针。

强制重命名（`libra branch -M [<old>] <new>` 或 `libra branch -m -f [<old>] <new>`）可原子覆盖已有的非 AI 管理目标分支（包括既有 `main`）；重命名当前分支时 HEAD 随之更新。`main` 对创建、复制、重命名和 orphan 操作都是普通分支名；普通 `-m` 把分支重命名为已存在的 `main` 时按“目标已存在”拒绝，`-M` 或 `-m -f` 则可覆盖。源分支或将被覆盖的目标分支在其它 worktree 中检出时仍在任何写入前拒绝，protect/archive 策略与 AI-managed 防护也不会被 force 绕过。强制删除请用 `-D`。

`main` 名称本身不再触发默认重命名锁定；普通 `-m` 已可重命名当前 `main`，或将其它分支改名为缺失的 `main`，因此 `--git-compat` 不再是重命名 `main` 的唯一路径。旧入口仍保留：branch --git-compat renames only the current main branch（仅当当前 worktree 检出 `main` 时，在单次写事务内将 `main` 原子重命名为合法、非保留、尚不存在的目标并迁移 HEAD、元数据、配置与 reflog）。
branch --git-compat refuses reserved names, other worktrees, and forced renames（同时拒绝非 `main` 分支或分离 HEAD、已存在或事务前竞态创建的目标、`-d`/`-D` 与 `-c`/`-C`）。

显式 --list 时，一个位置值是精确分支选择器。--abbrev、--abbrev=<n>、--no-abbrev 与 core.abbrev 只改变人类 -v/-vv 的对象 ID 宽度，且 CLI 优先于 core.abbrev。JSON 与 machine 保持完整对象 ID。非法或不可读的值在 stdout 之前 fail-closed。

`--contains` 和 `--no-contains` 过滤器（别名为 `--with` 和 `--without`）可将分支列表缩小到历史中包含或不包含某个提交的分支；省略提交参数时默认为 HEAD。`--points-at <object>` 只列出 tip 等于解析后提交的分支；附注标签名和完整 `refs/tags/...` 名会递归剥离到目标提交。`--merged [<commit>]` / `--no-merged [<commit>]` 列出已合并（或尚未合并）入某提交的分支——即 tip 是否可从该提交到达，缺省 HEAD；两者均可重复传入（重复 `--merged` 取已合并入任一目标的并集，重复 `--no-merged` 排除已合并入任一目标的分支），是 `--contains` 的反方向。`--forked <pattern>`（可重复、取并集、隐含 `--list`）按分支已配置的 upstream（字面分支名或通配符模式）过滤本地分支，可与位置 `<pattern>`、`--no-merged` 和 `--format` 组合；未知字面分支名以退出码 128 报错 `not a valid branch or pattern`。`--sort <key>`（可重复）按 `refname`、`version:refname`（`v:refname`）、`committerdate`/`creatordate`/`authordate`、`objecttype`、`objectsize`、`objectname` 或 `ahead-behind:<committish>` 排序，前导 `-` 反转该键；后给出的键优先级更高，先给出的键用于破平，最终兜底始终为升序 `refname`（即使主键带 `-`）。未传 `--no-sort` 时，Git 兼容的 `branch.sort` 配置默认作为最低优先级破平键生效（严格 local → global → system 级联；无效值在任何列表输出前以 `LBR-CLI-002` fail-closed，local/global 读取失败为 `LBR-IO-001`——例外：schema 比二进制新的全局配置库会在一次性警告后被跳过，见 `LBR-CONFIG-001`）；传入 `--no-sort` 会同时清除先前的 CLI `--sort` 键和配置的 `branch.sort`，其后再给 `--sort` 仅应用新键且不重新启用 `branch.sort`。与标志不同，配置默认既不隐含 `--list` 也不抑制 unborn-HEAD 行，与 Git 一致。已记录收窄：Git 会把重复的 `branch.sort` 值叠成多键排序；Libra 只应用胜出 scope 的最后一个值。`-i` / `--ignore-case` 使列表排序与模式匹配忽略大小写。

branch 的**查询**形态（裸列表、`-l`/`-r`/`-a`、`--show-current`、`-v`、`--contains`/`--merged`/`--sort`/`--format`/`--column` 等列表过滤，以及已配置且幂等的 `-u`）**不会**写入 Operation v2 记录，因此不再出现在 `libra op log` 中。写入形态（创建、删除、重命名、复制、非幂等 `-u`、`--unset-upstream`、`--edit-description`、`branch reset` 等）仍各记录一笔 operation。

## 选项

| 标志 | 长选项 | 值 | 说明 |
|------|------|-------|-------------|
| | `<new_branch>` | 位置参数 | 创建指向 HEAD 或 `<commit_hash>` 的新分支，或在列表模式（`-l` / `--list`）下作为首个通配符过滤模式 |
| | `<commit_hash>` | 位置参数（需要 `new_branch`） | 新分支的基础提交，或在列表模式下作为第二个通配符过滤模式 |
| | `<pattern>...` | 位置参数（配合 `-l`/`--list`） | 额外的 Git 风格通配符过滤模式（多模式取并集），按本地分支名（`feat/*`）、远程跟踪短名（`origin/*`）或远程 HEAD 符号名（`origin/HEAD`）匹配 |
| `-l` | `--list` | `[<pattern>...]` | 列出分支（未指定动作时默认），可附加一个或多个位置通配符模式过滤 |
| `-D` | `--delete-force` | `<name>` | 强制删除分支，即使未完全合并 |
| `-d` | `--delete` | `<name>` | 安全删除分支（必须已完全合并） |
| `-u` | `--set-upstream-to` | `<upstream> [<branch>]` | 为当前分支（或给出的 `<branch>`，支持将解析为本地分支的 `@{-N}` 与 `@{-N}@{upstream}` / `@{upstream}` 作为目标分支名）设置 upstream。支持远程跟踪引用（`<remote>/<branch>` 或 `refs/remotes/<remote>/<branch>`）、带缓存 HEAD 的裸远程名、本地分支（`<branch>` 或 `refs/heads/<branch>`）以及大小写不敏感的 `@{push}` / `<branch>@{push}`（包含默认 `push.default=simple` 经 `remote.<r>.fetch` 追踪映射及分离 HEAD 下显式 `<branch>@{push}`；分离 HEAD 下隐式 `@{push}` 报 `HEAD does not point to a branch` 失败）；本地分支会写入 `branch.<name>.remote=.` 与 `branch.<name>.merge=refs/heads/<upstream>`。把分支设成自己的 upstream（短名或 `refs/heads/<branch>`）会打印 `warning: not setting branch '<name>' as its own upstream` 并以 0 退出、不写配置。 |
| `-t` | `--track[=direct\|inherit]` | | 创建分支时按起点配置 tracking（`direct` 为默认），或复制起点分支的 upstream（`inherit`）。解析起点或继承 upstream 时的配置/DB 错误会在创建任何内容前 fail-closed。起点是提交哈希时拒绝（`LBR-CLI-003`，退出 129；Git 为 128，属有意差异 ADR-HF-02）且不创建分支。与 `-d` / `-m` / `--list` 组合或单独使用时忽略 `--track`。 |
| | `--no-track` | | 创建分支时不写 tracking 配置。 |
| | `--unset-upstream` | `[branch]` | 移除当前分支或指定分支（支持解析为本地分支的 `@{-N}` 与 `@{-N}@{upstream}` / `@{upstream}`）的上游追踪配置（`branch.<name>.remote` 与 `branch.<name>.merge`）；若目标分支未配置这两项则以退出码 128 失败并输出 `fatal: branch '<name>' has no upstream information`（`LBR-REPO-003`）。 |
| | `--edit-description` | `[branch]` | 在配置的编辑器中编辑分支描述（`branch.<name>.description`）；空/仅注释的缓冲会清除该描述。默认当前分支。 |
| | `--show-current` | | 打印当前分支名（含未出生分支）；处于 detached HEAD 时不输出任何内容并退出 0（`--json` 仍保留 `detached: true`） |
| `-m` | `--move` | `[<old>] <new>` | 重命名分支；一个参数时重命名当前分支，零个参数时以退出码 128 报 `fatal: branch name required`，超过两个参数时以退出码 128 报 `too many arguments for a rename operation`。检查与其他分支的层级 ref 命名空间（D/F）冲突——冲突时退出 128 并点名被碰撞的引用（如 `'refs/heads/o/p' exists`），同时从冲突集排除源分支自身以允许 `branch -m m m/m` 成功重命名。原子迁移源分支的 reflog（追加 `Branch: renamed refs/heads/<old> to refs/heads/<new>`）、分支元数据与全部非加密 `branch.<old>.*` 配置（reflog 写入失败时整批回滚）；配合 `-f`/`--force` 执行强制重命名 |
| `-M` | `--move-force` | `[<old>] <new>` | 强制重命名分支（等价于 `-m -f`），可覆盖已有目标（包括既有 `main`）；`main` 对创建、复制、重命名和 orphan 操作是普通分支名。普通 `-m` 重命名到已存在 `main` 时按目标已存在拒绝，`-M` / `-m -f` 可覆盖，但 AI-managed、protect/archive 与 worktree 防护仍保留；零参数或超过两个参数均退出 128（`branch name required` / `too many arguments for a rename operation`） |
| | `--git-compat` | | 保留的 `branch -m` 旧式显式入口：branch --git-compat renames only the current main branch（在单次写事务内原子迁移 OID、HEAD、元数据、配置与 reflog）；不再是重命名 `main` 的唯一路径，也不改变普通 `-m` / `-M` 的现行规则，仍拒绝与 `-M`/`-f`/`-d`/`-c` 或 AI 分支组合 |
| `-c` | `--copy` | `<old> <new>` 或 `<new>` | 原子复制分支到新名称并保留源分支，同时复制源分支的 reflog（并追加 `Branch: copied refs/heads/<old> to refs/heads/<new>`）、分支元数据与全部非加密 `branch.<old>.*` 配置项（保留顺序与同键多值重复）。`main` 在复制中同样是普通分支名，目标已存在时仍按下述 force 规则处理。零参数退出 128 报 `fatal: branch name required`，超过两个参数退出 128 报 `too many arguments for a copy operation`。同名复制（`libra branch -c <name> <name>` 或在 `<name>` 上执行 `libra branch -c <name>`）直接成功，保持 ref、配置与元数据不变并追加 `Branch: copied refs/heads/<name> to refs/heads/<name>` reflog 记录。配合 `-f`/`--force`（`branch -c -f` / `--copy --force`，等价于 `-C`）可覆盖已有目标。若不同名的目标已存在（未带 `-f`）或与已有分支构成层级 ref 命名空间（D/F）冲突则失败（D/F 冲突退出 128 并点名 `'refs/heads/<conflicting>' exists`），任一写入失败整批回滚。 |
| `-f` | `--force` | `[<name> [<start-point>]]` | 创建分支或重置未检出且未受 protect/archive 策略保护的已有分支（本地上游/推送目标支持 `@{upstream}` / `@{push}` 解释），配合 `-m`/`--move` 强制重命名或配合 `-c`/`--copy` 强制复制（`-c -f` 等价于 `-C`），或单独 / 配合 `--list` 列出分支；不带 `-f` 时同名分支以 `fatal: a branch named '<name>' already exists` 拒绝 |
| | `--create-reflog` | | 为兼容而接受：`branch <名称>` 和 `branch -f` 默认已记录分支 reflog，因此该标志只是选择既有默认行为 |
| | `--no-sort` | | 清除此前所有命令行 `--sort` 键**与**已配置的 `branch.sort`，回退到 refname 顺序；其后再给 `--sort` 仅应用新键且不重新启用 `branch.sort` |
| `-C` | `--copy-force` | `<old> <new>` 或 `<new>` | 同 `-c`，但目标已存在时覆盖；与已有分支构成 D/F 命名空间冲突时仍以退出码 128 拒绝并点名 `'refs/heads/<conflicting>' exists` |
| `-r` | `--remotes` | | 只显示远程跟踪分支，或配合 `-d` / `-D` 原子删除远程跟踪分支（`<remote>/<branch>`）及其 reflog（传入 `refs/remotes/...` 全名以退出码 1 拒绝） |
| `-a` | `--all` | | 显示本地和远程跟踪分支 |
| | `--contains` | `[commit]`（默认 HEAD） | 只列出包含该提交的分支。别名：`--with` |
| | `--no-contains` | `[commit]`（默认 HEAD） | 只列出不包含该提交的分支。别名：`--without` |
| | `--points-at` | `<object>` | 只列出 tip 指向解析后提交的分支；附注标签会被剥离 |
| | `--merged` | `[commit]`（默认 HEAD） | 只列出已合并入任一指定提交的分支（可重复，取并集；tip 可从任一目标到达） |
| | `--no-merged` | `[commit]`（默认 HEAD） | 只列出尚未合并入任一指定提交的分支（可重复；排除可从任一目标到达的分支） |
| | `--forked` | `<pattern>` | 只列出已配置 upstream 匹配 `<pattern>`（字面分支名或通配符模式）的本地分支；可重复（并集）、隐含 `--list`，可与位置 `<pattern>`、`--no-merged` 和 `--format` 组合；未知字面分支名退出 128 并报 `not a valid branch or pattern` |
| | `--sort` | `<key>` | 可重复排序键：`refname`、`version:refname`（`v:refname`）、`committerdate`/`creatordate`/`authordate`、`objecttype`、`type`（附注标签头目标类型）、`objectsize`、`objectname` 或 `ahead-behind:<committish>`（按相对 `<committish>` 的 `(ahead, behind)` 排序）；前导 `-` 反转该键（dash 形式用 `--sort=-committerdate`）。后给出的键优先级更高、先给出的键破平、最终回退升序 `refname`。缺失或空 `<committish>` 以退出码 128 失败（`failed to find '<rev>'` / `expected format: %(ahead-behind:<committish>)`） |
| `-i` | `--ignore-case` | | 排序与列表模式匹配时忽略大小写 |
| | `--format` | `<format>` | 以 for-each-ref 格式串渲染每个分支（如 `%(refname:short)`、`%(objectname)`、`%(type)`、`%(HEAD)`、`%(upstream)`、`%(ahead-behind:<committish>)`、`%(contents:lines=N)`、`%(if)`…`%(end)`）。取代默认 `* name` 列表（及 `-v`/`--column`）。处于 detached HEAD（且未被 `-r`/通配模式/`--forked` 过滤）时在首行注入分离 HEAD 伪条目：`%(HEAD)`=`*`，`%(refname)`/`%(refname:short)`=`(HEAD detached at <target>)`（分离后移动时为 `(HEAD detached from <target>)`，保留 `checkout`/`switch` 记入 reflog 的标签/引用目标或原始 OID 回退 `<7-hex>`），即使指定 `--sort` 也保持在首行。复用 for-each-ref atom 引擎，支持 `%(type)`、`%(ahead-behind:<committish>)`、`%(contents:lines=N)` 的 Git `strtoul_ui` `u32` 解析（`0..=4294967295`，接受 `+1` 与前导空白如 `lines= 1`，`0` 与 `>= 2^31` 输出空串）、同一格式内多个不同 `N` 独立截取、空行与无末尾 LF 逐字节保留、嵌套 `%(if)`/`%(align)`，以及输出前非法 `lines=<raw>`（`lines=`、`-1`、`abc`、`4294967296`、尾随空白 `lines=1 `）预检（有分支与零分支空列表均以退出码 128、零 stdout 拒绝）和条件块语法预检（在有分支、零分支空列表与未选分支下均以退出码 129、`LBR-CLI-002`、零 stdout 拒绝重复 `%(then)` / `%(else)`） |
| | `--omit-empty` | | 隐含列表模式；配合 `--format` 时跳过渲染结果为空字符串的行（如条件 `%(if)` 未命中的分支） |
| | `--column[=<mode>]` | `always` / `auto` / `never` | 将分支列表按列布局而非每行一个（bare `--column` 即 `always`；`auto` 仅在 stdout 为终端时）。列模式显示纯文本无颜色的名称。列布局按 Git 语义：槽宽为最宽渲染条目 + 1 个填充空格（按终端显示宽度计算，CJK/组合字符对齐），列数受 `COLUMNS`（默认 80）与条目数约束；单条目宽于 `COLUMNS` 时退化为每行一个完整名称，不截断。列模式实际启用时与 `-v`/`--verbose` 同时使用会以 exit 128 拒绝，并输出 `options '--column' and '--verbose' cannot be used together`；`--no-column`、`--column=never` 与非 TTY 的 `--column=auto` 不触发。 |
| | `--no-column` | | 不按列布局列出分支（等价于 `--column=never`），撤销先前的 `--column`（最后出现者生效）。分支默认每行一个，故单独使用时为 no-op。 |
| `-v` | `--verbose` | | 每个分支附带其 tip 的缩写对象 ID、非零时的 `[ahead N]`/`[behind M]` 计数与提交 subject。重复（`-vv`）时额外显示上游 tracking 段 `[<upstream>: ahead N, behind M]`（计数与 `status` 相同；remote-tracking ref 未 fetch 或计数无法计算时省略计数，后者会发出 warning；无配置上游的分支不显示）。与真正启用的 `--column` 同时使用会以 exit 128 拒绝；`--no-column`、`--column=never` 与非 TTY 的 `--column=auto` 仍有效。 |
| | `--abbrev[=<n>]` | `[<n>]` | 设置人类 `-v`/`-vv` 输出中的对象 ID 宽度（裸 `--abbrev` 为 7；`--abbrev=0` 显示完整 OID；`<n>` 截断至完整 OID 长度）；优先于 `core.abbrev` 及先前的 `--no-abbrev` |
| | `--no-abbrev` | | 在人类 `-v`/`-vv` 输出中显示完整对象 ID（等价于 `--abbrev=0`）；优先于 `core.abbrev` 及先前的 `--abbrev` |

### 标志示例

```bash
# 从 HEAD 创建分支
libra branch feature-x

# 从另一个分支或提交创建分支
libra branch feature-x main
libra branch hotfix abc1234

# 创建并跟踪起点（或复制该分支的 upstream）
libra branch --track t1 main
libra branch --track=inherit t3 t1
libra branch --no-track t4 main

# 列出本地分支
libra branch -l

# 列出所有分支（本地 + 远程）
libra branch -l -a

# 列出包含最新发布标签的分支
libra branch --contains v2.0

# 列出已合并入 main 的分支（或尚未合并的）
libra branch --merged main
libra branch --no-merged main

# 按名称（数值感知）排序，或反转
libra branch --sort version:refname
libra branch --sort=-refname

# 按 tip 提交日期排序（最新优先）
libra branch --sort=-committerdate

# 列出不包含 HEAD 的分支
libra branch --no-contains

# 安全删除已合并分支
libra branch -d topic

# 无论合并状态如何强制删除
libra branch -D experiment

# 重命名当前分支
libra branch -m new-name

# 重命名任意分支
libra branch -m old-name new-name

# 复制分支（保留原分支）
libra branch -c old-name new-name

# 设置 upstream tracking
libra branch -u origin/main
libra branch -u main alpha              # 让 alpha 跟踪本地分支 main

# 显示当前分支名
libra branch --show-current

# 面向代理的 JSON 输出
libra branch --json --show-current
```

## 常用命令

```bash
libra branch feature-x                  # 从 HEAD 创建分支
libra branch feature-x main             # 从另一个分支创建分支
libra branch -d topic                   # 删除已完全合并的分支
libra branch -D topic                   # 强制删除分支
libra branch --set-upstream-to origin/main
                                        # 为当前分支设置 upstream
libra branch --json --show-current      # 面向代理的结构化 JSON 输出
```

## 人类可读输出

- List：按 refname 打印分支列表，用 `*` 标记当前分支、用 `+ ` 标记在其它 linked worktree 中检出的分支；`-v`/`-vv` 按最长名对齐名称列。颜色启用时（`--color`/`--color=always`，或缺省 `auto` 且 stdout 为终端），普通与 `-v`/`-vv` 列表读取 `color.branch.current`（默认 `green`）、`color.branch.worktree`（默认青色 `\x1b[36m`）、`color.branch.local`（默认无起始序列，仍带复位 `\x1b[m`）与 `color.branch.remote`（默认 `red`），按 Git 颜色名解析并在复位 `\x1b[m` 之前完成 `-v` 名称列填充（`color.branch`/`color.ui` 级联、`upstream`/`plain` 槽及 unborn/detached/`--column` 着色暂未实现）。
- 安全删除：`Deleted branch feature (was abc123...)`
- 符号分支删除（对 `refs/heads/<name>` 符号引用执行 `-d` / `-D`）：在单写事务内原子删除符号引用及其 reflog 而不触碰目标分支，按原样目标输出 `Deleted branch <name> (was <target>).`（例如 `Deleted branch dangling-symref (was nowhere).` 或 `Deleted branch self-reference (was refs/heads/self-reference).`）
- 远程跟踪分支删除（`-r -d` / `-r -D`）：`Deleted remote-tracking branch origin/feat (was abc1234).`
- 重命名：`Renamed branch 'old' to 'new'`（源分支为符号引用时以退出码 `128` 拒绝，输出 `error: refname refs/heads/<old> is a symbolic ref, renaming it is not supported` 与 `fatal: branch rename failed` 且零写入；将直接分支重命名到悬空/损坏符号引用目标时，在单写事务内原子替换目标符号引用并迁移 reflog，不触碰原悬空目标）
- 复制：`Copied branch 'old' to 'new'`
- `--show-current`：打印当前分支名（含未出生分支）；detached HEAD 时保持静默（空 stdout/stderr、退出 0，`--json` 仍保留 `detached: true`）

## 结构化输出（JSON 示例）

`--json` / `--machine` 使用 `action` 区分操作：

```json
{
  "ok": true,
  "command": "branch",
  "data": {
    "action": "create",
    "name": "feature",
    "commit": "abc123..."
  }
}
```

List 动作：

```json
{
  "ok": true,
  "command": "branch",
  "data": {
    "action": "list",
    "branches": [
      { "name": "main", "current": true, "commit": "abc1234..." },
      { "name": "feature", "current": false, "commit": "def5678..." }
    ]
  }
}
```

Show-current 动作：

```json
{
  "ok": true,
  "command": "branch",
  "data": {
    "action": "show-current",
    "name": "main",
    "detached": false,
    "commit": "abc1234..."
  }
}
```

支持的动作：

- `list`: `branches`
- `create`: `name`, `commit`
- `delete`: `name`, `commit`, `force`
- `rename`: `old_name`, `new_name`
- `set-upstream`: `branch`, `upstream`
- `show-current`: `name`, `detached`, `commit`

## 设计理由

### 为什么 `--contains`/`--no-contains` 有别名 --with/--without？

`--contains` 和 `--no-contains` 标志镜像 Git 以保持兼容，但 Libra 增加了更短的 `--with` 和 `--without` 别名。它们在脚本中读起来更自然（`libra branch --with v2.0`）并减少输入。标志接受可选提交参数，默认为 HEAD，覆盖了“哪些分支包含我当前工作？”这个最常见场景。

### 为什么使用 SQLite-backed refs？

Git 将分支引用存储为 `.git/refs/heads/` 下的单独文件。这在规模扩大时会产生问题：拥有数千分支的 monorepo 会遭遇文件系统开销、packed-refs 争用，以及并发更新时的竞态。Libra 将所有引用存储在 SQLite 数据库（`libra.db`）中，提供：

- **原子事务**：分支 create/delete/rename 是单事务操作，没有部分写入或损坏 ref 文件的风险。
- **高效查询**：列出分支、用 `--contains` 过滤和 upstream 查询都是 SQL 查询，而不是目录扫描。
- **并发安全**：SQLite 的 WAL 模式处理并发读取和串行化写入，无需外部锁。
- **一致快照**：读取多个 ref 的操作（例如 `--contains` 过滤）会看到 ref 存储的一致视图。

代价是 refs 不能作为普通文件直接检查。Libra 通过面向工具集成的结构化 JSON 输出进行弥补。

## 参数对比：Libra vs Git vs jj

| 功能 | Git | Libra | jj |
|---------|-----|-------|----|
| 创建分支 | `git branch <name>` | `libra branch <name>` | `jj branch create <name>` |
| 从提交创建 | `git branch <name> <commit>` | `libra branch <name> <commit>` | `jj branch create <name> -r <rev>` |
| 列出分支 | `git branch [-l]` | `libra branch [-l]` | `jj branch list` |
| 删除（安全） | `git branch -d <name>` | `libra branch -d <name>` | `jj branch delete <name>` |
| 删除（强制） | `git branch -D <name>` | `libra branch -D <name>` | `jj branch delete <name>`（总是强制） |
| 重命名 | `git branch -m <old> <new>` | `libra branch -m <old> <new>` | 不支持 |
| 复制 | `git branch -c <old> <new>` | `libra branch -c <old> <new>`（`-C` 强制） | 不支持 |
| 设置 upstream | `git branch -u <upstream> [<branch>]` | `libra branch -u <upstream> [<branch>]`（本地分支写入 `remote=.`） | N/A（无 upstream 概念） |
| 显示当前 | `git branch --show-current` | `libra branch --show-current` | `jj log -r @` |
| 远程分支 | `git branch -r` | `libra branch -r` | `jj branch list --all` |
| 所有分支 | `git branch -a` | `libra branch -a` | `jj branch list --all` |
| Contains 过滤器 | `git branch --contains <commit>` | `libra branch --contains <commit>` | `jj log -r 'branches() & ancestors(<rev>)'` |
| Merged 过滤器 | `git branch --merged [<commit>]` / `--no-merged` | `libra branch --merged [<commit>]` / `--no-merged` | `jj log -r 'branches() & ::<rev>'` |
| 列表排序 | `git branch --sort <key>` | `libra branch --sort <key>`（可重复；refname / version:refname / committerdate / creatordate / authordate / objecttype / objectsize / objectname / ahead-behind:\<committish\>） | `jj branch list`（revset 顺序） |
| 自定义格式 | `git branch --format <format>` | `libra branch --format <format>`（for-each-ref atom，含 `%(ahead-behind:<rev>)` 与 detached HEAD 伪条目；取代 `* name`/`-v`/`--column`） | N/A |
| 列布局 | `git branch --column[=<mode>]` | `libra branch --column[=<mode>]`（`--no-column` 撤销） | N/A |
| 详细列表 | `git branch -v` / `-vv` | `libra branch -v`（sha + subject）/ `-vv`（+ 上游 tracking） | N/A |
| 自动 tracking | `git branch --track[=direct\|inherit]` / `--no-track` | `libra branch --track[=direct\|inherit]` / `--no-track`（哈希起点为 129 / `LBR-CLI-003`；Git 为 128） | N/A |
| 结构化输出 | 无 | `--json` / `--machine` | `--template` |
| 模糊建议 | 无 | 基于 Levenshtein 的 "did you mean" | 无 |

## 错误处理

| 场景 | 错误码 | 提示 |
|----------|-----------|------|
| 无效起点或缺少分支 | `LBR-CLI-003` | "use 'libra branch -l' to list branches" + 模糊建议 |
| `-u` 的 upstream 或目标分支不存在 | `LBR-CLI-003` | 文案对齐 Git（`the requested upstream branch '…' does not exist` / `branch '…' does not exist`）；退出码 **129**（Git 为 128，有意差异，ADR-HF-02） |
| `-u` 参数过多 | `LBR-CLI-002` | `too many arguments to set new upstream`（退出码 129；Git 为 128） |
| `--track` 起点不是分支 | `LBR-CLI-003` | `cannot set up tracking information; starting point '…' is not a branch`（退出码 129；Git 为 128，有意差异 ADR-HF-02） |
| 无效分支名 | `LBR-CLI-002` | "branch names cannot contain spaces, '..', '@{', or control characters." |
| 分支已存在 | `LBR-CONFLICT-002` | "delete it first or choose a different name." |
| 不能删除当前分支 | `LBR-REPO-003` | "switch to a different branch first." `-d` 三类拒绝（未完全合并、不存在、当前检出）退出码为 **1**；`LIBRA_FINE_EXIT_CODES=1` 不能覆盖。 |
| 分支未完全合并（安全删除） | `LBR-REPO-003` | `the branch '…' is not fully merged` 与 `libra branch -D …`（退出码 **1**） |
| 远程跟踪分支不存在（`-r -d` / `-r -D`） | `LBR-CLI-003` | `remote-tracking branch '<name>' not found`（退出码 **1**；`refs/remotes/...` 全名同样拒绝且零写入） |
| 缺失或空的 `ahead-behind:<committish>` | `LBR-CLI-003` / `LBR-CLI-002` | `failed to find '<rev>'` / `expected format: %(ahead-behind:<committish>)`（退出码 **128**） |
| 锁定/内部分支 | `LBR-CLI-003` | -- |
| HEAD detached（rename/upstream） | `LBR-REPO-003` | -- |
| 无法写入 refs | `LBR-IO-002` | -- |
| 存储查询失败 | `LBR-IO-001` | -- |
| 存储的引用损坏 | `LBR-REPO-002` | -- |

## Issue #477 notes

本地分支作为 upstream（`branch.<name>.remote=.`）
无效的 `-u` 目标以 129 结束（Git 为 128）
创建分支时按 `--track` / `--no-track` 写入跟踪配置
`--track <提交>` 以 129 拒绝（Git 为 128）
按 refname 排序，当前分支只标记不置顶
`branch -d` 的三类拒绝以退出码 1 结束

## 颜色与远端列表说明（Wave AC `RBT-06`）

- `-a` / `-r` 列出未配置远端的跟踪分支，以及符号和 direct detached 两种形态的 remote `HEAD`。
- 着色策略按 `color.branch` > `color.ui` 级联并遵循 `--color`/`--no-color`、环境变量与 `--machine` 优先级；支持 `color.branch.{current,local,remote,worktree,upstream,plain}`，以及 unborn/detached HEAD 与 `--column` 的 ANSI 剥离宽度对齐。


> 支持 `--separate-git-dir` 指针布局：当 `<worktree>/.libra` 是指向 `<dir>` 的 `gitdir:` 指针文件（由 `libra clone --separate-git-dir` 创建）时，本命令会解析真实元数据目录并读取 `<dir>/libra.db` 与 `<dir>/objects`，而不是 `<worktree>/.libra`。

## Wave AD 补充说明（`RBT-08`、`RBT-11`）

- 在 `--edit-description`、创建分支、`-f`、`-m` 与 `-c` 场景下，即使上一个分支已被删除，`@{-1}` 仍展开为原记录分支名（`RBT-08`）。
- `refs/heads/*` 符号引用现纳入分支列表、`--format`、`--sort`、`-v` 与 `-vv` 枚举输出（`t3203#32/#33`；`RBT-11`）。
## Wave AE 补充说明（`CFP-03`）

- 新增 `--delete-merged <pattern>` 删除已合并本地分支，并配套 `--dry-run` / `--no-dry-run` 预览开关（后出现优先）。

## Wave AG 补充说明（`GIC-07`、`LSD-27`）

- **Bisect 使用中删除守卫（`GIC-07` / `#686`）**：当目标分支正处于活动 bisect 会话时，`libra branch -d`/`-D` 在 SQLite 与 Redb 双后端均 fail-closed 拒绝删除（`TC-0233` / `t3200#95`），正式收口 `DEFER-BR-02`。
- **Reflog 动作对齐（`LSD-27` / `#1040`）**：分支 reflog 写入尊重 `GIT_REFLOG_ACTION`，且 `TC-3456` 按 Option B（`ADR-I1040-03`）验收通过。

## Wave AH 补充说明（`CSR2-02`、`GIC-02`）

- **未出生 HEAD 的 `branch -d` 上游与合并检查（`CSR2-02` / `#671`）**：对齐未出生/orphan `HEAD`（含执行 `libra commit-graph write --reachable` 之后）下的 `branch -d` 合并校验与诊断（`t3200#41..#43`）。
- **`core.logAllRefUpdates` 与 `--create-reflog`（`GIC-02` / `#557`）**：支持经由 `-c` 级联传入的 `core.logAllRefUpdates` 与 `--create-reflog` reflog 控制（`TC-0216`）。
