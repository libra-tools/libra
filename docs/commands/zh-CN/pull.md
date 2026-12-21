# `libra pull`

从远程获取对象，并将获取到的分支集成到当前分支。

## 概要

```text
libra pull [-v | --verbose] [-q | --quiet] [--ff-only] [--ff] [--no-ff] [--squash] [--no-commit] [--commit] [--log[=<n>] | --no-log] [--verify-signatures | --no-verify-signatures] [--autostash] [--no-progress] [-r | --rebase[=<mode>]] [--no-rebase] [--depth <n>] [<repository> [<refspec>...]]
```

## 说明

属性来源不可读或工作区路径不安全时，预检以 `LBR-IO-001` 停止，并保留具体原因，便于修复后重试。

`pull` 使用的 merge 预检遵循显式 `text`/`eol` clean 比较。工作区 CRLF 转换后等于索引 LF 内容时，不会阻止 `pull --ff-only`；真实本地修改仍会拒绝不安全的整合。fetch 与 merge 策略不变。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

`libra pull` 组合了 `fetch` 和 `libra merge` 使用的同一合并引擎。它下载新对象，更新远程跟踪引用（用于已配置远端或显式 `<src>:<dst>` refspec），然后将选中的 upstream 集成到当前分支。远程 URL 指向 Git v2 bundle 时，每次 pull 都会重新读取该文件，替换 bundle 后可以快进当前分支。**对外行为变更（PL-10）：** `.`、本地路径或 `file://` 匿名仓库在未给出显式 `<src>:<dst>` refspec 时统一保持 `FETCH_HEAD`-only 语义，不写任何 `refs/remotes/*` 跟踪引用（省略 `<refspec>` 时拉取远端 `HEAD`，含分离的 `HEAD`）；如需同时写入本地分支或标签请显式传入 `<src>:<dst>`。

使用 `-r` / `--rebase[=<mode>]` 时，集成步骤会在获取到的 upstream tip 之上重放仅本地提交。`--rebase` 接受 Git 布尔值（`true`/`false`/`yes`/`no`/`on`/`off`/`1`/`0`，不区分大小写；`--rebase=` 等同 `false`）、`interactive`/`i`（按 `libra rebase -i` 的编辑器选择顺序运行交互式 rebase，可快进时不打开编辑器）以及短选项 `-r<值>`（取同一记号剩余部分作为模式）。`merges`/`m` 在 fetch 前以 `LBR-UNSUPPORTED-001`（退出码 128）拒绝；非法值（含 `preserve`/`p`，与 Git 不同，Libra 不额外打印已废弃说明行）在 fetch 前以 `LBR-CLI-002`（退出码 129）拒绝。与显式 `<repository> <refspec>` 一起使用时，`pull --rebase` 会 rebase 到本次取回的目标（匿名仓库如 `.`、本地路径或 `file://` 在未带 `:dst` 时保持 `FETCH_HEAD`-only、不创建 `refs/remotes/*`，并向 `pre-rebase` hook 传入本次抓回的提交 OID，对齐 Git；显式 `<src>:<dst>` 写入并基于 `<dst>` 集成，而配置远端仍保持 `<remote>/<branch>`）。重放遇到冲突时，解决后运行 `libra rebase --continue`，或运行 `libra rebase --abort` 恢复。

在**未出生分支**（当前分支尚无提交）上请求 rebase（无论来自 `--rebase`/`-r` 或 `branch.<name>.rebase`/`pull.rebase`，即使 `--ff-only` 随后折叠分派为 merge）时，会在 fetch 前检查索引：若索引有任何暂存条目，以 `fatal: Updating an unborn branch with changes added to the index.`（`LBR-REPO-003`，退出码 128）拒绝且不执行 fetch；若索引为空，则等同首次拉取走 merge 快进路径（JSON 输出 `merge` 对象且 `old_commit` 为 `null`，不含 `rebase`）。

在**分离 HEAD**上，merge 模式（含 `--ff-only --rebase`）带显式目标（`<repository> <refspec>` 或匿名 `<repository>` 拉取远端 `HEAD`）可正常执行，HEAD 保持分离（JSON 中 `branch` 为 `null`）；不带目标的 `libra pull` 或 `libra pull <已配置远端>` 输出以 `You are not currently on a branch.` 开头的 Git 风格无前缀提示块（`LBR-REPO-003`，退出码 128；Git 为 1）；分离 HEAD 上带目标的 `--rebase` 在 fetch 前以 `LBR-UNSUPPORTED-001`（退出码 128）拒绝。

当请求 rebase（来自 `--rebase`/`-r` 或 `branch.<name>.rebase`/`pull.rebase`，即使 `--ff-only` 随后把实际分派折叠为 merge）且当前分支已有提交、未传 `--autostash` 时，工作树的未暂存已跟踪改动或索引中的未提交改动会在 fetch 之前被拒绝，分别报告 `cannot pull with rebase: You have unstaged changes.` 与 `cannot pull with rebase: Your index contains uncommitted changes.`（`LBR-REPO-003`，退出码 128，`Hint: Please commit or stash them.`）；未跟踪文件不阻塞该预检，传 `--autostash` 可在脏工作树上拉取。fetch 之后，若有效模式为 rebase 且 `HEAD` 是目标提交的祖先（可快进或已最新），`pull` 会改走 merge 的仅快进路径并把 `--squash`/`--no-commit`/`--commit`/`--log`/`--verify-signatures`/`--autostash` 转发给 merge；历史分叉或本地领先时继续执行 rebase（忽略 `--squash`/`--no-commit`/`--commit`/`--log`，若命令行传了 `--verify-signatures` 则向 stderr 输出 `warning: ignoring --verify-signatures for rebase`）。

使用 `--ff-only` 时，pull 会获取 upstream，但在本地和远程历史已经分叉时拒绝创建合并提交。快进和已经最新的 pull 在集成预检允许时仍可成功；未解决的索引仍会阻塞 merge 阶段。与 Git 一样，`--ff`、`--no-ff`、`--ff-only` 三者按命令行最后出现者生效，解析期互不冲突；`--ff-only` 不论顺序优先于 `--rebase`，而 `--rebase` 优先于 `--ff` 和 `--no-ff`；`--ff-only` 也可以和 `--squash`、`--no-commit` 或 `--commit` 组合。

使用 `--no-ff` 时，即使 upstream 可以快进，pull 也会记录一个真实的 merge commit，对齐 `git pull --no-ff`。`--ff` 显式允许快进，并覆盖本次调用中的 `pull.ff`。`--ff`、`--no-ff` 和 `--ff-only` 按最后出现者生效，且都可以和 `--commit` 或 `--rebase` 组合（优先级按 Git 规则：`--ff-only` 压过 `--rebase`，`--rebase` 压过 `--ff`/`--no-ff`）。

命令行未给 `--rebase`/`--no-rebase` 时，`branch.<name>.rebase`/`pull.rebase` 决定是否请求 rebase，不会被 `--ff`、`--no-ff`、`--squash`、`--no-commit` 或 `--commit` 推翻。命令行给出 `--rebase` 或 `--no-rebase` 时，会将 `pull.ff=only` 放宽为 `--ff`（若未给命令行 rebase 旗标且同时配置 `pull.rebase=true` 与 `pull.ff=only`，仍强制仅快进）。`--squash`、`--no-commit` 和 `--commit` 可与 `--rebase` 同用（分叉 rebase 时忽略，可快进改走 merge 时生效）。互相矛盾的提交选项（`--squash` 与 `--no-commit`/`--commit`）仍会在 fetch 前被拒绝。

未传命令行集成标志时，Libra 会按本地、全局、系统配置的顺序读取 Git 风格的 pull 默认值（变量名不区分大小写）：`branch.<name>.rebase` 覆盖 `pull.rebase`，`pull.ff` 接受 `true`、`false` 或 `only`。`merge.log` 与 `merge.verifySignatures` 在所有经 merge 分派的路径（含可快进的 rebase）上读取并校验——与 Git 一致，即使命令行给了 `--no-log`/`--no-verify-signatures` 也不豁免非法配置值；真正执行 rebase 时不读取。本地和全局的加密值会先解密再校验。`pull.rebase=interactive`/`i` 执行交互式 rebase，而 `pull.rebase=merges`/`m`（区分大小写，例如 `Merges` 会被判为非法布尔值）会被识别为不支持的模式，并以 `LBR-CLI-002` 拒绝。命令行标志仍优先于配置。空值或其他无效的本地/全局配置会在 fetch 或集成前以 `LBR-CLI-002` 失败；本地/全局配置读取失败以 `LBR-IO-001` 失败。不可读或不支持的 system 配置 scope 会跳过，继续尝试低优先级默认值或内置 merge 行为。

不带参数调用时，命令读取当前分支 tracking 配置（`branch.<name>.remote` 和 `branch.<name>.merge`）。已配置的本地 upstream（`branch.<name>.remote=.`，由 `libra branch -u <本地分支>` 写入）现已直接支持，以 `FETCH_HEAD`-only 语义直接整合 `branch.<name>.merge` 指向的本地分支，不创建 `refs/remotes/*` 跟踪引用（[issues/480 HP-16](https://github.com/libra-tools/libra/issues/480)）。只给出已配置的 `<repository>` 时，当前分支名会被用作远程分支；同时给出已配置远端 `<repository>` 和 `<refspec>` 时，会获取并集成指定远程引用。只给出 `.`、本地路径或 `file://` 匿名 `<repository>` 时拉取远端 `HEAD`，给出无目标 `<refspec>` 时也保持 `FETCH_HEAD`-only（不写 `refs/remotes/*`）；只有传入显式 `<src>:<dst>` refspec 时才写入并集成 `<dst>`，且若 `<dst>` 正是当前检出分支（`refs/heads/<当前分支>`），则先在 fetch 阶段强制校验快进/`+` 规则并把该分支、索引和工作树更新安全延迟到集成阶段（而其他已关联工作树检出的目标分支仍会被拒绝）。

### Source-side 负向 refspec

显式 pull 接受零个或一个正向 refspec，以及任意数量的 `^<pattern>` 负向过滤器
（精确模式或一个 `*`）。先展开正向选择，再由所有显式负向项过滤远端通告的 source
全名，与参数顺序无关。多于一个正向项仍不受支持，会在 remote 解析、discovery、
对象传输、`FETCH_HEAD` 或 ref 写入之前以 `LBR-CLI-002` 拒绝。配置式 pull 使用
`remote.<name>.fetch` 与 Issue 专用的 `fetch.negativeRefSpec` 扩展中的负向项；显式
source 覆盖配置负向项，而显式负向项过滤显式正向项。

在默认 tag 处理下，只有负向项的显式 pull，或正向项也被排除的 pull，会先完成空
fetch、写入空 `FETCH_HEAD`，再以退出码 1 报告
`There are no candidates for merging among the refs that you just fetched.`；不会执行
merge/rebase，也不会改变 HEAD、refs、索引或工作树；独立的
`remote.<name>.tagOpt=--tags` 选择仍可获取 tag。如果配置负向项排除了
`branch.<name>.merge` 指定的引用，其它所选引用仍可能被获取并记录为
`not-for-merge`，但 pull 会以退出码 1 报告 `no such ref was fetched`，不会整合旧的
tracking 值。这两种空选择路径都不会回退到陈旧 tracking ref 或远端通告的 HEAD。

pull 的 merge 阶段开始前继承 `libra merge` 的索引检查。没有 merge 状态但索引仍有未解决条目时（例如冲突 squash 后），即使获取到的目标已最新，也会以 `LBR-CONFLICT-002` 拒绝（退出 128，`phase: "merge"`）。该阶段保持 HEAD、索引和工作树原样，提示先解决冲突、用 `libra add` 暂存，再运行普通 `libra commit`。已有 merge 状态仍使用 `merge --continue` / `--abort` 提示。拒绝发生前 fetch 可能已经下载对象并更新远程跟踪引用，因此这不是整个 pull 的零写入保证。

Pull 支持 already-up-to-date、fast-forward 和 single-head three-way merge 结果——包括拥有多个 merge base 的交叉合并历史：共享的 merge 引擎会像 `libra merge` 一样通过递归虚拟祖先解决（见其「交叉合并历史」一节；嵌套超过 20 层、或同一层超过 32 个 merge base 的历史以 `LBR-UNSUPPORTED-001` 拒绝）。如果本地和远程分支冲突，pull 会返回由 merge 拥有的 `LBR-CONFLICT-002` 错误，带有 `phase: "merge"`，除 `--squash` 外留下与 `libra merge` 相同的 merge 状态。非 squash 冲突在解决文件、用 `libra add <path>` 暂存后运行 `libra merge --continue`，或运行 `libra merge --abort`。squash 冲突则只留下未解决的索引条目而不记录 merge 状态，解决、暂存后用普通 `libra commit` 创建单亲提交；`merge --continue`、`--abort`、`--restart` 均报 `no merge in progress`。 重命名同样按 `libra merge` 的方式逐侧检测（见其「重命名」一节）：远端改名而本地修改过的文件会在新路径上合并，`merge.renames` 与 `merge.renameLimit` 在此同样生效。路径级改名冲突也原样继承——`CONFLICT (rename/rename)`、`CONFLICT (rename/delete)` 与 `CONFLICT (rename involved in collision)` 会在冲突错误之前打印于人读输出（`--json`/`--machine` 下 stdout 保持机器可读），而两侧把同一文件改名到同一路径则是干净合并而非冲突。目录/文件冲突按 `libra merge` 的方式处理（见其「目录/文件冲突」一节）：目录保留路径，文件移到 `<path>~HEAD` / `<path>~<branch>`，人读输出会在冲突错误之前打印 Git 的 `CONFLICT (file/directory)` 提示行（`--json`/`--machine` 下 stdout 保持机器可读，冲突只由错误信封承载）。

pull 的 merge 阶段也继承 `libra merge` 的目录改名推断和 `merge.directoryRenames=true|false|conflict`。默认 `conflict` 会建议并暂存迁移后的未解决路径；`true` 自动迁移；`false` 把新增路径留在旧目录名下。目标分裂会让合并停下，但受影响新增路径仍是 stage 0。未知值在 merge 阶段以 `LBR-REPO-003` fail-closed；在这次阶段性拒绝前，fetch 可能已经更新远程跟踪引用。

merge 路径也继承 `merge.renormalize=true|false`。启用时，共享三路引擎先根据
`text` / `eol` 属性 canonicalize base、本地和远端输入，再执行内容合并，
结果保留本地（ours 侧）行尾。pull 不公开 `-X renormalize|no-renormalize`
覆盖；请使用仓库配置。无效值只在 pull 真正进入三路合并时以
`LBR-REPO-003` 失败；此前 fetch 可能已更新对象与远程跟踪引用。
fast-forward 与 already-up-to-date 不读取该配置。任意 clean/smudge filter
仍不支持。

`pull` 已支持 `--ff-only`、`--ff`、`--no-ff`、`--squash`、`--no-commit`、`--commit`、`--autostash`、`--no-progress`、`--rebase`、`--no-rebase` 与 fetch `--depth`；尚不支持 octopus merge 与自定义合并策略（`--strategy`/`-X`）。`--commit` 仅与 `--squash` 冲突，并与 `--no-commit` 按命令行最后出现者生效；它不会自行强制 merge commit 或覆盖快进策略；`--squash`/`--no-commit`/`--commit` 均可与 `--rebase` 同用（分叉 rebase 时忽略，可快进改走 merge 时生效）。`--depth` 要求 upstream 能协商 shallow boundary；本地 Libra upstream 以 `LBR-REPO-002` fail-closed（已决终态，见开发兼容登记 D20）。`--no-progress` 把进度抑制转发给 fetch，抑制其 “Receiving objects” 进度条。`--autostash` 在集成前 stash 已跟踪改动、集成结束时再应用回来，让 `pull` 能在脏工作树上运行——「结束」因路径而异：**rebase** 路径即使失败也会恢复；**merge** 路径沿用 `libra merge` 自己的 autostash，干净结果或前置失败时立即应用，非 squash 冲突合并进行中则**持有**（JSON `autostash: "kept"`），由 `libra merge --continue` / `--abort` 应用回来，绝不丢失；冲突 squash 则直接把 autostash 保存进 stash list，不执行回贴，保留未解决的索引和工作树，解决、提交后再用 `libra stash pop` 恢复；保存失败时警告并保留 held sidecar 引用。未跟踪/忽略文件保持原样，应用冲突时提升入 stash list 并报错（用 `libra stash pop` 恢复）。

## 全局配置 Schema 保护

配置 schema 兼容性按角色判定。`libra pull` 在信任配置前，以只读方式检查 GlobalConfig 与 SystemConfig 元数据。真正的配置 future schema，或未注册／名称不匹配的迁移 receipt，在命令需要该作用域时以 `LBR-CONFIG-001` fail-closed。当前 manifest 已知的 Repository-only receipt（包括 `2026090801`）不会使配置库被误判为 future，受支持的配置值仍可读取。本 build 能识别 configuration-owned legacy-reader barrier；详见[配置兼容性](config.md#配置-schema-兼容性)。

全局路径为 `LIBRA_CONFIG_GLOBAL_DB` 或 XDG 配置目录（`$XDG_CONFIG_HOME/libra/config.db`，默认 `<home>/.config/libra/config.db`），在自动迁移前回退到 legacy `<home>/.libra/config.db`；系统路径为 `LIBRA_CONFIG_SYSTEM_DB` 或 `/etc/libra/config.db`。完整的进程环境／repo-local 存储设置可以证明无需 GlobalConfig（`cloud` 还须满足 D1 设置），但不能证明无需 SystemConfig 默认值。诊断只说明受影响的 scope、ledger 与版本，不输出配置值或未信任 receipt 名称。

本阶段对未知／不支持的状态只有升级路径，不执行自动修复。安装兼容的较新 Libra：
`curl --proto '=https' --tlsv1.2 -sSf https://download.libra.tools/install.sh | sh`。
禁止手工删除或修改 SQLite receipt。仅在明确需要本地对象访问时使用 `--offline` 或 `LIBRA_READ_POLICY=offline|local`；这些模式会告警，并不授权远端同步。

## 选项

当 `core.sparseCheckout=true` 时本命令以 `LBR-UNSUPPORTED-001` fail-closed：`pull` 的稀疏重写尚未实现（请改用 `fetch` 配合支持稀疏视图的 `merge`/`checkout`/`switch`/`reset`/`restore`）。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `<repository>` | 要从中 pull 的远程名称或 `.` / 匿名本地路径 / `file://` 仓库。省略时使用当前分支已配置的 upstream；匿名仓库在未传显式 `<src>:<dst>` 时保持 `FETCH_HEAD`-only 且不写 `refs/remotes/*` 跟踪引用，不带 `<refspec>` 时拉取远端 `HEAD`。 | `libra pull origin` / `libra pull ../upstream` |
| `<refspec>` | 远程上的分支名或显式 refspec（含 `refs/heads/main:refs/heads/topic`、`refs/tags/<tag>:<branch>` / `<tag>:<branch>` 等 `<src>:<dst>` 形式）。需要 `<repository>`。配置远端省略时使用当前分支名，匿名仓库省略时取远端 `HEAD`。 | `libra pull origin main` / `libra pull origin v1:refs/heads/from-tag` |
| `--ff-only` | 拒绝创建合并提交；仅允许 fast-forward 或 already-up-to-date 集成；未解决的索引仍会拒绝 merge 阶段。与 `--ff`、`--no-ff` 最后出现者生效；不论顺序优先于 `--rebase`。 | `libra pull --ff-only` |
| `--ff` | 显式允许快进合并，覆盖 `pull.ff=false|only`。与 `--no-ff`、`--ff-only` 最后出现者生效；被 `--rebase` 及配置的 `pull.rebase=true` 覆盖。 | `libra pull --ff` |
| `--no-ff` | 即使可以快进也总是创建 merge commit。与 `--ff`、`--ff-only` 最后出现者生效；被 `--rebase` 及配置的 `pull.rebase=true` 覆盖。 | `libra pull --no-ff` |
| `--squash` | 暂存合并后的树，但不提交、不移动 `HEAD`、不记录 merge 状态，即使冲突也如此。解决并暂存冲突后用普通 `libra commit` 创建单亲提交，merge 控制动作不可用。与 `--no-commit`、`--commit` 冲突；可与 `--rebase` 同用（分叉 rebase 时忽略，可快进改走 merge 时生效）。 | `libra pull --squash` |
| `--no-commit` | 合并并暂存，但提交前停止，记录 merge state 以便用 `libra merge --continue` 完成。与 `--squash` 冲突，与 `--commit` 最后出现者生效；可与 `--rebase` 同用（分叉 rebase 时忽略，可快进改走 merge 时生效）。 | `libra pull --no-commit` |
| `--commit` | 提交 merge 结果；与 `--no-commit` 最后出现者生效，且不覆盖快进策略。与 `--squash` 冲突；可与 `--rebase` 同用（分叉 rebase 时忽略，可快进改走 merge 时生效）。 | `libra pull --commit` |
| `--log[=<n>]` | 在 merge 提交说明中附加最多 `<n>` 条（默认 20；支持正负号与 `k`/`m`/`g` 后缀；`<= 0` 关闭）来自被合并分支的单行摘要。与 `--no-log` 最后者生效，未给时取 `merge.log`；rebase 模式下静默忽略。 | `libra pull --log=5 origin main` |
| `--no-log` | 关闭 merge 提交说明中的 shortlog，覆盖 `--log` 与 `merge.log`。 | `libra pull --no-log origin main` |
| `--verify-signatures` | 校验被合并分支尖端提交的仓库 vault 签名（不支持 GPG 信任级别）。与 `--no-verify-signatures` 最后者生效，未给时取 `merge.verifySignatures`；传给所有 merge 分派路径（含可快进的 rebase）；真正 rebase 时输出 `warning: ignoring --verify-signatures for rebase`。 | `libra pull --verify-signatures origin main` |
| `--no-verify-signatures` | 跳过签名校验，覆盖 `--verify-signatures` 与 `merge.verifySignatures`。 | `libra pull --no-verify-signatures origin main` |
| `--autostash` | 集成前 stash 已跟踪工作树改动，集成结束时再应用回来（rebase：即使失败也恢复；merge：非 squash 冲突时持有，直到 `merge --continue`/`--abort`；冲突 squash：直接保存进 stash list，解决并提交后 `stash pop`），让脏工作树也能 pull。未跟踪/忽略文件保持原样。 | `libra pull --autostash` |
| `--no-progress` | 抑制 fetch 进度条（“Receiving objects” spinner），对齐 `git pull --no-progress`。 | `libra pull --no-progress` |
| `--notes` | 转发给 fetch：从本地 Libra upstream 额外导入文件依赖图（`refs/notes/deps`，lore.md 3.2）。默认关闭；网络或普通 Git upstream 会告警且不导入。见 `libra fetch --notes`。 | `libra pull --notes` |
| `--depth <n>` | 将 fetch 阶段限制为每个 tip 的 `n` 个提交。与 `--rebase` 冲突；本地 Libra upstream 因不能声明 shallow boundary 以 `LBR-REPO-002` fail-closed（已决终态，D20）。 | `libra pull --depth 1` |
| `-r`, `--rebase[=<mode>]` | 获取后将当前分支 rebase 到 upstream tip。接受 Git 布尔值（`--rebase=` 为 `false`）、`interactive`/`i`（按 `rebase -i` 顺序选编辑器，可快进时不打开编辑器）与短选项 `-r<值>`。`merges`/`m` 以 `LBR-UNSUPPORTED-001` 拒绝；非法值（含 `preserve`/`p`）以 `LBR-CLI-002` 拒绝。 | `libra pull --rebase=interactive origin main` |
| `--no-rebase` | 合并而非 rebase，撤销先前的 `--rebase`/`-r`，并覆盖本次调用中的 `pull.rebase`（最后出现者生效）。 | `libra pull --no-rebase` |
| `--allow-unrelated-histories` | 允许合并没有共同祖先的历史（Git parity），转发给合并阶段。不带它时，拉取无关历史会被拒绝并附指向该标志的 hint。 | `libra pull --allow-unrelated-histories origin main` |
| `-v`, `--verbose` | 输出更详细信息；与 `-q`/`--quiet` 按命令行出现顺序组合（对齐 Git 规则）。当前详细级别与默认输出相同（不打印 `= [up to date]` 行）。 | `libra pull -v origin main` |
| `-q`, `--quiet` | 抑制进度、fetch 报告和合并/rebase 摘要输出；与 `-v`/`--verbose` 按出现顺序组合。 | `libra pull --quiet` |
| `--json` | 向 stdout 输出结构化 JSON 信封（全局标志）；静默交互式编辑器 stdout/stderr。 | `libra pull --json` |
| `--machine` | 紧凑单行 JSON；抑制进度与交互式编辑器 stdio（全局标志）。 | `libra pull --machine` |

## 仓库 hooks

集成阶段使用所选操作的同一套 `.libra/hooks` 生命周期。merge 模式运行 merge
hooks；自动 merge commit 也运行消息 hooks。rebase 模式在 fetch 后、本地历史移动
前运行 blocking `pre-rebase <upstream>`，成功重写后运行 advisory
`post-rewrite rebase`。pull 没有专用 `--no-verify`；只有评估策略影响后才设置
`LIBRA_NO_HOOKS=1`。quiet、JSON 与 machine 输出会抑制嵌套 hook 的 stdout/stderr。
详见[仓库 hooks](repository-hooks.md)。

## 示例

```bash
libra pull
libra pull origin main
libra pull --ff-only
libra pull --depth 1
libra pull --rebase origin main
```

## 人类可读输出

默认人类模式与 Git 一致区分通道：fetch 进度、fetch 报告（`From <url>` 与引用更新行）以及 rebase 完成摘要写到 `stderr`，merge 摘要（以及 rebase 的快进/已最新摘要）写到 `stdout`。首次拉取到未出生分支时不输出 merge 摘要，stdout 为空。

快进：

```text
# stderr:
From git@github.com:user/repo.git
   abc1234..def5678  origin/main

# stdout:
Updating abc1234..def5678
Fast-forward
 3 files changed
```

干净三方合并：

```text
# stderr:
From git@github.com:user/repo.git
   abc1234..def5678  origin/main

# stdout:
Updating abc1234..def5678
Merge made by the 'three-way' strategy.
 2 files changed
```

已经最新：

```text
# stderr:
From git@github.com:user/repo.git

# stdout:
Already up to date.
```

首次拉取到未出生分支：

```text
# stderr:
From ../parent

# stdout:
（空）
```

没有 tracking 信息（stderr）：

```text
There is no tracking information for the current branch.
Please specify which branch you want to merge with.
See git-pull(1) for details.

    libra pull <remote> <branch>

If you wish to set tracking information for this branch you can do so with:

    libra branch --set-upstream-to=origin/<branch> main
```

Rebase：

```text
# stderr:
From git@github.com:user/repo.git
   abc1234..def5678  origin/main
Successfully rebased 2 commits onto 'origin/main' (1111111..2222222).

# stdout:
（空）
```

`--quiet` 会抑制所有进度、fetch 报告与合并/rebase 摘要输出（不静默用户配置的交互式编辑器）。

## 结构化输出

`--json` 向 stdout 写入一个成功信封。`--machine` 以一行紧凑 JSON 写入相同 schema。成功时 stderr 保持干净。

```json
{
  "ok": true,
  "command": "pull",
  "data": {
    "branch": "main",
    "upstream": "origin/main",
    "fetch": {
      "remote": "origin",
      "url": "git@github.com:user/repo.git",
      "refs_updated": [
        {
          "remote_ref": "refs/remotes/origin/main",
          "old_oid": "abc1234...",
          "new_oid": "def5678..."
        }
      ],
      "objects_fetched": 12,
      "bytes_received": 2048
    },
    "merge": {
      "strategy": "three-way",
      "old_commit": "abc1234...",
      "commit": "def5678...",
      "files_changed": 2,
      "up_to_date": false,
      "parents": ["abc1234...", "fedcba9..."]
    }
  }
}
```

Rebase 输出省略 `merge` 并包含 `rebase`：

```json
{
  "ok": true,
  "command": "pull",
  "data": {
    "branch": "main",
    "upstream": "origin/main",
    "fetch": {
      "remote": "origin",
      "url": "git@github.com:user/repo.git",
      "refs_updated": [],
      "objects_fetched": 0,
      "bytes_received": 0
    },
    "rebase": {
      "status": "completed",
      "old_commit": "1111111...",
      "commit": "2222222...",
      "replay_count": 2,
      "up_to_date": false
    }
  }
}
```

### Schema 说明

- `branch` 是正在更新的当前本地分支；在分离 `HEAD` 上拉取时为 `null`。
- `upstream` 是远程 tracking 分支名（例如 `"origin/main"`），或匿名仓库不带 refspec 时的 `"<repository>/HEAD"`。
- `fetch.refs_updated` 列出 fetch 期间发生变化的远程引用。
- 根据 CLI 标志和 `pull.rebase`/`branch.<name>.rebase` 默认值合成出的有效集成模式，`merge` 或 `rebase` 中恰好出现一个。因此即使命令行没有 `--rebase`，配置 `pull.rebase=true` 也可能让 JSON 出现 `rebase` 对象；反之，可快进、已最新或未出生分支上的 `--rebase` pull 会走 merge 快进路径并在 JSON 中输出 `merge` 对象（不含 `rebase`，未出生分支时 `old_commit` 为 `null`）。
- `merge.old_commit` 是合并前的 `HEAD`；首次 pull 到空本地分支时为 `null`。
- `merge.strategy` 是 `"fast-forward"`、`"three-way"` 或 `"already-up-to-date"`。
- `merge.commit` 是合并后的新 HEAD 提交；已经最新时为 `null`。
- `merge.parents` 出现在成功的三方合并提交中。
- `merge.files_changed` 是合并结果更改的路径数量。
- `rebase.status` 是 `"completed"`、`"fast-forwarded"`、`"already-up-to-date"` 或 `"no-commits"`。
- `rebase.replay_count` 是重放到 upstream tip 之上的本地提交数量。
- `rebase.up_to_date` 在 rebase 没有移动 `HEAD` 时为 `true`。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|-----------|-------|-----|----|
| 基本 pull | `libra pull` | `git pull` | N/A（jj 使用 `jj git fetch` + working copy） |
| 从指定远程 pull | `libra pull origin main` | `git pull origin main` | N/A |
| 快进集成 | 支持 | 支持 | N/A |
| 仅快进 pull | `libra pull --ff-only` | `git pull --ff-only` | N/A |
| 三方集成 | 通过 merge 引擎支持 | 支持 | N/A |
| Pull 时 rebase | `libra pull --rebase[=<mode>]`（Git 布尔、`interactive`/`i`、短选项 `-r<值>`；显式 `<repo> <refspec>` rebase 到取回引用；可快进/已最新/未出生分支改走 merge 快进；`merges`/`m` 拒绝） | `git pull --rebase[=<mode>]` | N/A |
| Rebase 与 ff 旗标优先级 | `--ff`/`--no-ff`/`--ff-only` 最后者生效；`--ff-only` 不论顺序压过 `--rebase`；`--rebase` 压过 `--ff`/`--no-ff` | 相同 | N/A |
| Rebase 配置默认值 | 未传 CLI `--rebase`/`--no-rebase` 时，`branch.<name>.rebase` 覆盖 `pull.rebase`（支持 `interactive`/`i`，拒绝 `merges`/`m`，区分大小写）；CLI `--rebase`/`--no-rebase` 放宽 `pull.ff=only` | 相同 | N/A |
| 强制合并提交 | `libra pull --no-ff` | `git pull --no-ff` | N/A |
| 快进配置默认值 | 未传 CLI 快进标志时，`pull.ff=true|false|only` 生效 | 相同 | N/A |
| 合并 shortlog | `libra pull --log[=<n>]` / `--no-log`、`merge.log`（rebase 模式忽略） | 相同 | N/A |
| 签名校验 | `libra pull --verify-signatures` / `--no-verify-signatures`、`merge.verifySignatures`（仅仓库 vault 密钥；rebase 警告忽略） | `git pull --verify-signatures`（GPG 钥匙链与信任级别） | N/A |
| 详细度 | `-v`/`--verbose` 与 `-q`/`--quiet` 按出现顺序组合 | 相同 | N/A |
| 分离 HEAD 拉取 | 带显式目标的 merge 模式正常执行（保持分离，`branch: null`）；无目标输出 Git 提示块；`--rebase` 拒绝 | 相同（Git 也支持分离 HEAD `--rebase`） | N/A |
| Squash | `libra pull --squash` | `git pull --squash` | N/A |
| 不提交 | `libra pull --no-commit` | `git pull --no-commit` | N/A |
| 强制提交 | `libra pull --commit` | `git pull --commit` | N/A |
| Autostash | `libra pull --autostash` | `git pull --autostash` | N/A |
| 抑制进度条 | `libra pull --no-progress` | `git pull --no-progress` | N/A |
| 结构化输出 | `--json` / `--machine` | 无 | 无 |
| 阶段诊断 | 错误 JSON 中的 `phase` 详情 | 无 | 无 |

## 错误处理

显式配置 `protocol.version=0` 请求旧版协议、但服务端返回 v2 广告时，`pull` 与 `fetch`、`clone`、`ls-remote` 一样返回 `LBR-NET-002` 和协议兼容提示，不发送后续 upload-pack 请求。

每个 `PullError` 变体都会映射到显式 `StableErrorCode`。Fetch、merge 和 rebase 子错误会带着 `phase` 详情转发，便于诊断。

| 场景 | 错误码 | 退出码 | 提示 |
|----------|-----------|------|------|
| 分离 HEAD 无显式目标（`libra pull` / `libra pull <已配置远端>`） | `LBR-REPO-003` | 128 | 以 `You are not currently on a branch.` 开头的无前缀 Git 提示块（Git 退出码为 1） |
| 分离 HEAD 带目标的 `--rebase` | `LBR-UNSUPPORTED-001` | 128 | "check out a branch first, or pull without --rebase" |
| 未出生分支请求 rebase 且索引有暂存内容（fetch 前） | `LBR-REPO-003` | 128 | `fatal: Updating an unborn branch with changes added to the index.` |
| 非法 `--rebase=<值>` / `-r<值>`（含 `preserve`/`p`；fetch 前；不额外打印已废弃行） | `LBR-CLI-002` | 129 | — |
| 不支持的 `--rebase=merges` / `--rebase=m`（fetch 前） | `LBR-UNSUPPORTED-001` | 128 | "use --rebase for a linear replay, or --no-rebase to merge" |
| 非法 `--log=<值>`（fetch 前；Git 在 fetch 后拒绝） | `LBR-CLI-002` | 129 | — |
| 分支没有 tracking 信息 | `LBR-REPO-003` | 128 | Git 风格 advisory block，包含 `libra pull <remote> <branch>` 和 `libra branch --set-upstream-to=...` |
| 找不到远程 | `LBR-CLI-003` | 129 | "use 'libra remote -v' to see configured remotes" |
| `pull.rebase`、`branch.<name>.rebase` 或 `pull.ff` 配置值无效 | `LBR-CLI-002` | 129 | "libra config <key> <value>" |
| 不支持的 `pull.rebase=merges\|m` 模式（区分大小写） | `LBR-CLI-002` | 129 | 使用布尔 rebase、`interactive`/`i` 或显式的受支持 pull 标志 |
| 无效的 `merge.log` 或 `merge.verifySignatures`（merge 前判定，覆盖旗标不豁免，与 Git 同） | `LBR-CLI-002` | 129 | — |
| Merge：无签名或坏签名（`--verify-signatures` / `merge.verifySignatures=true`，`phase: "merge"`，仅仓库 vault 密钥） | `LBR-REPO-003` | 128 | — |
| `merge.renames` / `merge.renameLimit` / `merge.directoryRenames` / `merge.renormalize` 配置值无效（继承自 `libra merge`） | `LBR-REPO-003` | 128 | 把对应 merge 配置设为支持值或删除 |
| Fetch：网络不可达 / 超时 | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| Fetch：封包读取连接重置 / 非协议 IO 故障 | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| Fetch：认证失败 | `LBR-AUTH-001` | 128 | "check SSH key or HTTP credentials" |
| Fetch：discovery 期间 SSH 公钥拒绝 | `LBR-AUTH-002` | 128 | 检查实际选择的密钥、SSH agent 与仓库权限；参阅 [SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh) |
| Fetch：pkt-line discovery / 传输建立错误 | `LBR-NET-002` | 128 | "check that the remote serves Git data and that a proxy has not altered the response" |
| Fetch：pkt-line 截断 / sideband / checksum / pack 协议错误 | `LBR-NET-002` | 128 | 无额外提示；不完整 pack 除外："the connection dropped mid-transfer — retry the pull" |
| Merge：非 squash 冲突、脏工作树或未跟踪覆盖 | `LBR-CONFLICT-002` | 128 | "resolve conflicts, then run 'libra merge --continue'" |
| Merge：无 merge 状态的未解决索引，或新发生的 squash 冲突 | `LBR-CONFLICT-002` | 128 | "resolve conflicts, stage the resolved paths with 'libra add', then run 'libra commit'" |
| Merge：`--ff-only` 拒绝非快进 | `LBR-CONFLICT-002` | 128 | "run 'libra pull' without --ff-only to allow a merge commit" |
| Merge 或 rebase 需要裁决 `160000` gitlink（submodule） | `LBR-UNSUPPORTED-001` | 128 | 在 Libra 之外解决 submodule 指针，或移除该 gitlink 条目——拒绝发生在 autostash 与任何索引/工作树写入之前（见 `docs/commands/zh-CN/merge.md`） |
| Merge：递归虚拟祖先嵌套超过 20 层或同层超过 32 个 base | `LBR-UNSUPPORTED-001` | 128 | 先把两条分支的共同祖先合并到一起，或改用 `--rebase` pull（见 `docs/commands/zh-CN/merge.md`） |
| Rebase：重放期间冲突 | `LBR-CONFLICT-001` | 128 | "resolve conflicts, stage them, then run 'libra rebase --continue'" |
| 请求 rebase 且有已跟踪本地改动（fetch 前） | `LBR-REPO-003` | 128 | "Please commit or stash them."（Git 第二行为 `error: Please commit or stash them.`，Libra 输出为 `Hint:` 行） |
| Rebase：脏工作树 | `LBR-REPO-003` | 128 | "commit or stash your changes before rebasing" |
| Merge：无效目标 | `LBR-CLI-003` | 129 | "verify the upstream ref and try again" |
| Merge：无关历史或无效 merge 状态 | `LBR-REPO-003` | 128 | "inspect branch history and merge state" |
| Merge：仓库损坏 | `LBR-REPO-002` | 128 | "inspect repository state and object integrity" |
| Merge：读取失败 | `LBR-IO-001` | 128 | "check repository metadata and permissions" |
| Merge：写入失败 | `LBR-IO-002` | 128 | "check filesystem permissions and retry" |

### Phase 详情

当子操作失败时，错误 JSON 会在 details 对象中包含 `phase` 键（`"fetch"`、`"merge"` 或 `"rebase"`），以便代理区分失败阶段。

## 畸形 HTTP(S) discovery 响应

在 HTTP(S) 引用发现（discovery）期间，Libra 会拒绝零字节广告和畸形
pkt-line 帧，包括不完整或非十六进制标头、小于四的帧长度以及截断的 payload。
合法的 `0000` flush 与未收到响应有明确区别；合法的空仓库广告仍受支持。
不支持的 object-format capability 使用固定错误消息
`Unsupported object format capability`，不回显远端提供的值。

**本地 Git sha256 拒绝门（B3-12）：** 本地路径 Git 上游若 `objectformat=sha256`，在 fetch 阶段拒绝（`LBR-CLI-002`，退出码 129），不进入 merge/rebase。未知/损坏 → `LBR-REPO-002`；不可读 → `LBR-IO-001`。网络 Git sha256 暂缓（DEFER-B3-10）。覆盖：`pull_rejects_sha256_git_source`。
请确认 URL 指向 Git smart HTTP 服务，并检查代理是否截断或替换了响应，然后重试。

## pkt-line 错误归类

检测到的 pkt-line 帧格式错误返回 `LBR-NET-002`（退出码128），包括空的 HTTP(S)
discovery 广告。普通连接失败、连接重置和超时返回 `LBR-NET-001`（退出码128）。
协议错误发生时请核对 Git 服务及代理响应。discovery 帧错误的提示为
`check that the remote serves Git data and that a proxy has not altered the response`。

fetch 阶段的 discovery 与对象传输建立使用此归类。读取流时的标头或 payload 截断返回
`LBR-NET-002`，无额外 CLI 提示；在完整帧边界结束但 pack 尚未完整时，保留字节数及
`the connection dropped mid-transfer — retry the pull` 提示。封包读取中的普通连接重置
返回 `LBR-NET-001`。这些错误的 JSON 仍保留 `details.phase = "fetch"`。

在 pack 数据开始前，upload-pack 流于帧边界遇到 EOF（包括零字节 POST 响应）
返回 `LBR-NET-001`，提示为 `check network connectivity and retry`。
空的 discovery 广告仍返回 `LBR-NET-002`。

## Git 与 SSH 广告帧边界

Git/SSH pkt-line 广告读取器拒绝声明长度 `0001` 至 `0003`、不完整的四字节标头，
以及声明 payload 内的截断 EOF。flush `0000`、空 payload `0004` 和最大 `ffff`
帧保持既有行为。读取边界的 typed pkt-line 错误经分类得到 `LBR-NET-002`；
普通传输 IO 和 idle 超时经分类仍为 `LBR-NET-001`。

在 `git://` 取对象前的 advertisement 阶段，fetch、clone 和 pull 已将这些错误
报告为 `LBR-NET-002`，包括零字节广告；提示为
`check that the remote serves Git data and that a proxy has not altered the response`。
长度 1–3 之前可能触发 panic；截断广告之前返回 `LBR-NET-001` 与网络/传输提示。
Git discovery 现在保留协议错误分类；SSH 广告透传与有界清理见下节。
所有读取点均要求四位 ASCII 十六进制标头。

该广告阶段不同于协商后的 upload-pack 响应：HTTP(S) discovery 广告帧分类和空 upload-pack 响应
分类不变。测试已覆盖真实本机 TCP 取对象广告读取及公开 fetch/clone/pull 错误转换，
不代表完整命令执行或有界 SSH 清理。畸形帧应检查远端 Git 服务或代理。

## SSH 广告错误处理

SSH advertisement 长度 `0001` 至 `0003`、不完整标头（包括零字节 EOF）及截断
payload 返回 `LBR-NET-002`。固定协议原因与 marker 保留，不插入捕获的 SSH
stdout/stderr。

discovery 的必需标头不完整时有两项按优先级处理的例外。受识别的 host-key 诊断与本地 SSH
退出码255会返回固定主机核验指引及 `LBR-NET-001`，但不会验证远端指纹。完整的
`Permission denied (<method-list>)` 若含精确的 `publickey` 方法、直接退出码255且
stdout 为零字节，则返回固定公钥认证消息及 `LBR-AUTH-002`。stderr 可被伪造，
所以该错误码不证明拒绝访问的具体原因。其它缺失广告仍用 `LBR-NET-002`，且不
显示原始 SSH 诊断。

必需标头不完整时最多用100毫秒观察 SSH 退出状态，再按需请求终止；其它读取
错误立即请求终止。状态观察、直接子程序回收及输出收集共用两秒清理截止时间。
协议错误、带类型的主机信任错误和公钥认证错误优先于次要清理警告。普通 IO/超时保留传输错误
分类，可追加固定本地清理警告。终止程序可能改变观察到的退出状态；这不承诺
回收任意后代程序。

Clone 将主机核验指引放在结构化 hints 中；其它命令边界在 message 中保留固定
主机指引，并沿用 `LBR-NET-001` 的网络 hint。human、JSON 与 machine 诊断均
不包含捕获的远端 stderr 原文。

`git://` discovery 与取对象阶段均将上述帧错误归为 `LBR-NET-002`；所有异步
读取点拒绝非 ASCII/非十六进制标头并给出固定协议原因，HTTP(S) discovery 广告帧校验不变。

## SSH 认证与捕获诊断

Libra 以 `BatchMode=yes` 启动 SSH（用于非交互、非 TTY、JSON 与 machine 调用方）。
在人类终端且有效政策为 `ask`（`ssh.strictHostKeyChecking` 未设或为 `ask`）时，
首次连接未知 SSH 主机会显示与 Git 相容的指纹确认提示；接受后把主机密钥写入你
OpenSSH 配置的目的 known-hosts，并继续原命令；拒绝、EOF 或主机密钥变更则失败
关闭。Libra 不询问私钥口令——重试前请先在 `ssh-agent` 中加载或解锁加密私钥。
主机信任应先通过可信服务商控制台或其它可信渠道核对指纹，再手动更新
`~/.ssh/known_hosts`；也可以单独建立交互 SSH 连接，核对显示的指纹后才接受。
`ssh -T git@github.com` 是 GitHub 示例，请使用实际仓库 SSH 用户、主机和端口，
不要接受未经核验的指纹。

上述严格的 discovery 公钥拒绝使用固定 hint：检查
`libra config list --ssh-keys`、SSH agent 与仓库权限，并链接
[SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh)。
该 config 命令必须在已有 Libra 仓库内运行。

从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚），自动化应同时
接受该 SSH discovery 失败的 `LBR-AUTH-002` 与旧 `LBR-NET-002`。

`ssh.strictHostKeyChecking` 保留既有 `ask`、`yes`、`accept-new`、`no` 设置。
`ask` 不向 SSH 传递该选项，由用户 SSH 配置决定；`BatchMode=yes` 仍禁止
交互决定。显式设置会转交 SSH，请按仓库需求选择主机信任策略。

SSH stderr 在终端会话中也始终捕获，从子程序启动时便持续读取，最多保留64 KiB，
其余字节继续计数并计算摘要。用户错误只含固定文字与可用的本地退出状态，不
打印或记录远端 stderr 原文。debug 诊断只含退出状态、总字节数、保留字节数及
已收集字节流的 SHA-256；收集失败或取消时可能没有这些元数据，不声称已有完整
摘要。摘要计算的工作量与实际读取字节数成正比。

SSH 引用广告与 receive-pack 响应各有16 MiB累计上限。广告超限以 `LBR-NET-001`
失败并提示在服务可用时使用仓库的 HTTPS URL，否则请维护者减少引用；push 响应超限以 `LBR-NET-001` 失败并提示减少推送
引用，绝不把截断响应视为成功。极大的引用集或更新可能受到影响；流式 fetch
pack 不受该上限约束。push 响应失败不代表服务端回滚了引用，重试前应检查远端
实际状态。既有 IO 超时仍然生效。

完整 discovery 广告之后，Libra 最多给 SSH 100毫秒退出，再请求终止；共用两秒
清理截止时间。捕获任务在所属操作退出或截止时间到期时取消，也覆盖后代程序
继续持有管道的情况。

### SSH 主机身份变更与诊断收集

SSH 报告主机身份已经变更时，Libra 保留独立的固定警告：可能发生拦截，也可能是合法密钥轮换。必须先通过可信渠道核对新指纹，才可替换 `~/.ssh/known_hosts` 中的旧条目；不要绕过主机密钥检查。此情况与首次未信任主机均使用 `LBR-NET-001`，但消息与操作提示不同。

如果 stderr 管道在有界收集期限后仍未关闭，已取得的完整协议输出及本地退出状态仍可使用；不会仅因诊断收集失败而拒绝完整传输。已观察到的非零退出状态及主要读取错误仍会导致失败。缺失的诊断仅记录固定的 debug 提示，不伪造空流字节数或摘要；stdout 收集或进程等待失败仍按原错误处理。

### SSH 上限与主机分类边界

上述16 MiB广告与receive-pack响应累计上限仅适用于Libra的SSH传输。
HTTPS和Git传输没有这一特定上限。若服务器提供HTTPS端点，SSH广告超限时可改用
该仓库的HTTPS远端URL；只读用户无需修改服务器引用。否则请仓库维护者减少广告中的
引用集合。流式fetch pack仍不受此累计上限约束。

主机信任分类必须同时满足：首个必需标头未完成、未观察到任何stdout字节、本地退出码255，
以及保留stderr前缀中的已知模式。一旦读到任何stdout字节（包括部分标头），
类似主机密钥错误的stderr不能触发特定信任指引；完整广告之后的失败保留固定通用诊断。
广告之前的模式仍只是诊断启发式，不等于指纹核验。

成功discovery的子程序若等待请求，通常会耗尽100 ms原生退出观察窗口，每次discovery
分别承担该成本。这与两秒直接子程序清理预算分开，不构成性能基准或任意后代清理保证。

## 严格 pkt-line 标头

pkt-line 标头必须恰好包含四位 ASCII 十六进制数字（`0`–`9`、`a`–`f` 或 `A`–`F`）。
fetch 流、`git://` 广告与 SSH 广告均拒绝 `+004` 等带符号标头、空白、非十六进制文字
及无效 UTF-8，并返回 `LBR-NET-002`（退出128）。原因固定，不回显标头或 payload。
此前发送带符号或其它不合规标头的对端，需要改为四位十六进制数字后重试。

Git discovery 对长度 `0001`–`0003`、缺失/不完整的必需标头及截断 payload 也保留
协议分类，并传递至 clone、fetch、pull、ls-remote 与 push。请检查远端 Git 服务或
代理响应。结构化错误字段保持原有格式；push 保留自己的协议 hint，其它命令亦然。

flush `0000`、空数据 `0004` 与最大长度 `ffff` 的语义不变；普通网络错误及超时保留
原有分类。尚无完整 pack 时的空 fetch 数据流仍属于网络失败，完整 pack 之后的 EOF
保留成功语义。上文 SSH 主机信任例外、捕获上限及清理截止时间保持不变。

## 空仓库 discovery 的帧校验

HTTP(S) 广告声明仓库为空后，仍会校验剩余的全部 pkt-line 帧。零 object ID 之后
出现畸形标头、小于四的帧长度或截断 payload 时，返回 `LBR-NET-002`（退出128），
原因固定且不回显远端字节，不再误报为空仓库成功。重试前请核对远端 Git 服务或代理
响应。合法空仓库、支持的 SHA-1/SHA-256 广告、既有命令 hint 和结构化错误字段保持
原有行为。

## Issue #477 notes

历史注记（#477）：本地 upstream（`branch.<name>.remote=.`）早期为 fail-closed 拒绝，现已由 issues/480 HP-16 直接支持。


> `clone --separate-git-dir` 指针布局：当 `<worktree>/.libra` 是 `gitdir:` 指针文件时，本命令在任何索引、`HEAD` 或 ref 写入之前以 `LBR-UNSUPPORTED-001` 拒绝。该布局下只放行 `status`、`log`、`cat-file`、无参数 `branch` 列表、`alternates list`、`clone`、`upgrade`、`ui`、`login`、`whoami`、`logout` 与 `completions`。

initial pull into an unborn branch records initial pull.

merge and pull ff-only print git's diverging advice，配置 `advice.diverging=false`（仓库/全局/系统配置或 `-c advice.diverging=false`）时抑制分叉提示块并保留 `fatal: Not possible to fast-forward, aborting.`（退出码 128）；合并阶段同样继承仅重叠脏工作树检查与 Git 精确暂存/重叠拒绝诊断（`Merge with strategy <strategy> failed.`，stdout 为空，无 `--continue`/`--abort` 提示）。

优先级：`--ff-only` 胜过 `--rebase`；`--rebase` 胜过 `--ff`/`--no-ff`；配置 `pull.ff=only` 胜过 `pull.rebase`；配置 `pull.rebase=true` 胜过命令行 `--ff`/`--no-ff`；`pull.rebase=false` 时由 ff 标志决定。

显式仓库与 refspec 时，`pull --rebase . <branch>` 直接变基到该本地分支，不要求跟踪配置；`--ff`/`--no-ff` 不会关闭变基，`--ff-only` 仍拒绝分叉历史。

pull 冲突退出码为 **1**；可快进脏工作区/未跟踪冲突拒绝为 **1**，三方等价场景为 **2**；稳定码仍为 `LBR-CONFLICT-002`。

## Wave AD 补充说明（`MP2-12`）

- `libra pull --verify-signatures` 与 `libra merge --verify-signatures` 保持一致，明确区分 `UntrustedMergeSignature` 与 `BadMergeSignature`（`MP2-12` / `#1004`）。
## Wave AE 补充说明（`CFP-24`、`MP2-08`）

- 支持无目标标签 refspec DWIM（`libra pull origin v1.0`），并在未设置 `pull.ff` 时继承 `merge.ff`（关闭 `DEFER-I997-01`）。
## Wave AF 补充说明（`MP2-01` — 收口 `#532` 并 100% 闭环 `MP2` 21/21）

- **签名校验（`pull.verifySignatures`）**：按 `pull.verifySignatures` > `merge.verifySignatures` 级联，并支持 `--verify-signatures` / `--no-verify-signatures` 末次生效覆盖。
- **Rebase 与 Autostash 全量对齐（`DEFER-PL-04/05/06/12`）**：支持 `--depth --rebase`、`--rebase=merges`/`m` 与 `pull.rebase=merges`、分离 HEAD `pull --rebase`（含 `--abort`）、`--no-autostash` 与 `pull.autostash`/`rebase.autostash`（`rebase-aux.json` 持有 autostash）。
- **目标解析、未出生/未合并与报告对齐（`DEFER-PL-02/03/07/08/09/10`）**：`pull <configured-remote>` 遵循 `remote.<name>.fetch` 与跟踪引导；未出生分支非 rebase 合并保留非重叠暂存条目；未合并索引退出 `1` 拒绝；记录 pull reflog；`-v` 输出 `= [up to date]` 与对齐的 `FETCH_HEAD`/rebase 摘要；未配置分叉分支退出 `128` 并给出调和引导。
