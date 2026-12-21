# `libra commit`

从已暂存更改创建新提交。

**别名：** `ci`

## 概要

```
libra commit [OPTIONS] -m <MESSAGE>
libra commit [OPTIONS] -F <FILE>
libra commit [OPTIONS] -C <COMMIT>
libra commit [OPTIONS] -c <COMMIT>
libra commit [OPTIONS] --date <DATE> -m <MESSAGE>
libra commit --amend [--no-edit]
libra commit --no-agent-trailer -m <MESSAGE>
```

## 说明

`commit -a` 自动暂存已跟踪文件时使用显式 `text`/`eol` clean 比较。单纯 CRLF/LF 表示差异不会产生内容修改，也不会使本应为空的提交得以创建。真实编辑通过与 `add` 相同的转换暂存。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

`libra commit` 从已暂存更改创建新提交，构建 tree 和 commit 对象，验证消息（包括可选的 conventional commit 格式，以及通过 vault 进行 GPG 签名），并更新 HEAD 和 refs。

该命令读取索引以确定哪些文件已暂存，构造与暂存内容匹配的 tree 对象层级，使用提供的消息和 author/committer 元数据创建 commit 对象，并推进当前分支 ref。启用 vault signing 时，提交会自动进行 GPG 签名。除非用 `--no-verify` 绕过，否则会运行 `.libra/hooks` 的 commit 生命周期。
非 `verbatim` 清理模式得到的非空消息以恰好一个末尾换行符存储；`verbatim` 不额外补换行，仍逐字节保留输入消息。

### Agent 会话关联（CX-23 开发版）

此能力仅适用于含 CX-23 的源码构建，已发布安装包可能尚未包含。配置仅作用于普通
`libra commit`；bridge `commit.create` 仍使用独立的 `agent_bridge_link`。
`agent.commit_trailer` 默认 `false`。显式执行
`libra config agent.commit_trailer true` 后启用此功能。
若无法读取此 opt-in 配置，Libra 会关闭关联并给出警告；只要其它必需配置可用，普通提交仍可继续。
启用配置后，真实提交最多关联 64 个属于当前
仓库/worktree 且已有 committed checkpoint、锚定当前父提交或仍活跃并已关联
该父提交的会话，并在 `commit-msg` hook 结束后、
可选 vault 签名前追加 `Libra-Agent-Session: <session-id>`；已有同值 trailer
不重复。自动 trailer 位于 `--trailer` 与 `Signed-off-by` 之后。首个无父提交可
选择锚定 unborn parent 的会话；若符合条件的会话超过 64 个，则拒绝提交，不会
静默截断。`--no-agent-trailer` 仅省略本次自动 trailer，仍保留显式开启的本地关联。
若 hook 在同值用户 trailer 之后另起 trailer 段落，Libra 会把该会话 trailer
移至最后一个可解析段落，确保只出现一次。
预演既不写关联，也不预览自动 trailer。即使指定 `--no-agent-trailer`，
显式开启的关联仍会在移动 HEAD 前检查仓库 catalog、会话作用域、64 会话
上限及 workspace lease；无 trailer 提交还会在仓库数据库写锁内先写入并同步
`.libra/agent-commit-links.v1` 的 prepared intent，再移动 ref。日志上限 10 MiB，
在 Unix 上仅所有者可读写，拒绝符号链接。写入或同步失败不会移动 ref；ref 失败
可能留下 prepared intent，不能据此判断提交可达。HEAD 更新后在同一数据库事务内
重新核验会话作用域及 workspace lease 才写关联，失败会显示警告。amend 会
保留原提交已关联且仍授权的会话，也纳入新符合条件的会话；`--no-edit` 复用消息与 `-m` 新消息均会补入缺失的自动 trailer，被替换提交原有的本地关联行仍保留。持久 journal 保留无 trailer 关联的本地恢复证据；`libra agent doctor --repair` 按可达提交与当前授权显式回放，`--commit-link-page N` 选择有界检查页。即使没有候选，证据完整性也保持 unknown。现有 cloud sync 上传仓库 refs，不备份本地 SQLite 关联表或 journal。
无 trailer 关联指通过 `--no-agent-trailer` 建立的关联，cloud sync 也不会备份。
若无法恢复的日志达到 10 MiB 上限，先检查，再仅在可丢弃其中残留的无 trailer
恢复证据时显式运行 `doctor --repair --reset-commit-link-journal`；重置不删除提交或 checkpoint。
若 ref 后写关联失败，提交本身已经完成，请保留提交、journal 与原始会话；
在同一 worktree 运行 `libra agent doctor --repair`，不要仅为重试关联而 amend。警告写到 stderr；指定
`--exit-code-on-warning` 时，成功提交以 9 / `LBR-WARN-001` 退出，但 JSON 的
`ok` 仍为 `true`，JSON 没有 linked-session 字段。
读取 opt-in 配置失败产生的警告也遵循同一退出码规则。
`--amend --no-edit` 会保留继承的消息正文：已擦除或移出作用域的会话 trailer
可能仍在新提交中可见，但不会生成新本地关联。`--no-agent-trailer` 也不会删除
继承或用户自行写入的文字；将 trailer 用作恢复证据前必须核验会话作用域。
显式开启的 trailer 对能读取提交的人可见，跨机器重建仍须核验仓库/会话作用域。

在计算暂存变更或写入 tree/commit 对象之前，`commit` 会校验 stage-0 index 条目是否指向缺失或类型不匹配的 blob/tree 对象。损坏的 index 条目会 fail-closed，返回 `LBR-REPO-002`，并保持 `HEAD` 不变。

索引仍有未解决冲突（stage 1/2/3 且没有 stage-0 解决结果）时，真实提交会返回
`LBR-CONFLICT-001`，`--amend`、`--allow-empty` 和 `--no-verify` 均不能绕过。
冲突的 `merge --squash` 虽不保留 merge 生命周期状态，也受此保护。先解决报错中
点名的文件，再用 `libra add <path>` 暂存解决结果。
拒绝发生在 hook 和 tree/commit 写入前，保持 `HEAD`、index 和工作树不变。
与 Git 一致，`-a` 先将冲突普通文件和符号链接的当前内容或删除暂存，再检查最终
索引；它不检查内容是否仍含冲突标记。未解决的 gitlink 必须显式暂存解决结果
（例如 `libra update-index --cacheinfo 160000,<commit>,<path>`）：Libra 不物化
子模块，因此 `-a` 不会把缺失的子模块目录推断为删除。dry-run 和 porcelain
预览始终保持 live index、`HEAD` 与工作树，包括用 `-a` 预览解决结果时。
成功且非 `--dry-run` 的提交在更新 HEAD 后，会清除已停止的单提交 cherry-pick 或 revert 状态（或停在最后一项的序列）。多提交序列会保留剩余待办，并标记停止项已在序列外结束。`--dry-run` 与 `--porcelain` 不改该状态。

merge 进行中时，`commit` 会结束该 merge：新提交的父提交为 HEAD 加上 merge 状态记录的对方提交，消息默认取已保存的合并消息（编辑器模式剥离 `# Conflicts:` 注释，`--no-edit` 保留，`-m`/`-F` 覆盖），然后清除 merge 状态并应用持有的 autostash。merge 进行中拒绝 `--amend`（退出 128）。`--dry-run` 不写入、保留 merge 状态，并输出预演说明而不打印伪提交 hash。`merge --squash` 之后的 `commit` 为单父提交，预填 `SQUASH_MSG`，提交后删除该文件。部分提交（`libra commit [OPTIONS] [-o|--only] -- <pathspec>...` 与 `libra commit [OPTIONS] -i|--include -- <pathspec>...`）会构造隔离临时索引——`<pathspec>...`/`--only` 从 `HEAD` 树初始化，`-i`/`--include` 从主索引副本初始化——并写入所选跟踪路径的工作区内容（含工作区已删除的跟踪文件）。真实提交成功后仅将所选路径同步回主索引，保留未选路径的已暂存条目与元数据；若 hook 或提交步骤失败，主索引与 `HEAD` 保持不变。部分提交预览模式（`--dry-run`/`--porcelain`/`--short`/`--long`）不向 `.libra/objects` 或 `.libra/index` 写入任何数据。未匹配或未跟踪的 pathspec 以 `LBR-CLI-003` 失败；合并进行中的部分提交以 `cannot do a partial commit during a merge.`（`LBR-REPO-003`）拒绝。无路径的裸 `--only` 报 `No paths with --include/--only does not make sense.`，除非同时给出 `--allow-empty` 或 `--amend`（且未带普通 `--fixup`）；无路径的 `-i`/`--include` 始终拒绝。`--pathspec-from-file <FILE>`（可配 `--pathspec-file-nul`）可从文件或 `-`（标准输入，上限 16 MiB）读入 pathspec 并进入相同的部分提交管线（默认按换行分隔、去 `\r\n`、忽略空行并支持 C 引号反转义；`--pathspec-file-nul` 按 NUL 原始分隔；与位置 pathspec、`-a`、`-p`/`--patch`/`--interactive` 互斥，`--pathspec-file-nul` 须与 `--pathspec-from-file` 同用，均报 `LBR-CLI-002`）。交互式暂存支持 `-p`/`--patch`（块级选择）与 `--interactive`（交互菜单：`1: status`、`2: update`、`3: revert`、`4: add untracked`、`5: patch`、`6: diff`、`7: quit`、`8: help`，支持管道 stdin 且 EOF 立即退出；`-i` 保持 `--include`），均在隔离临时索引上暂存并仅在提交成功后通过 `index_tx` 将净变更同步回主索引；与 `-a`/`-i`/`-o`/`--pathspec-from-file`/`--json`/`--machine` 及预览选项互斥（`LBR-CLI-002`），未选任何改动、EOF 或编辑器中止时主索引与 `HEAD` 保持不变。

删除冲突文件后，仅当所有 tracked 变更都应进入本次提交时才用 `commit -a` 暂存。
父目录被普通文件或符号链接替换时，其已跟踪子路径视为删除；`-a` 不会通过该
符号链接读取外部内容。冲突文件被含有 `.git` 或 `.libra` 元数据的目录替换时，
同样需要显式暂存 gitlink 解决结果，不会自动暂存为删除。

作者身份来自 `--author`，其次是 `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`，再回退到配置的 `user.name`/`user.email`；提交者身份来自 `GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL`，再回退到配置。除非设置了 `user.useConfigOnly=true`，Git 环境变量优先于配置。既有 `LIBRA_COMMITTER_NAME`/`LIBRA_COMMITTER_EMAIL` 仍作为更低优先级后备，兼容旧自动化。

## 消息与签名选项

- `-F <file>` / `-F -`：从文件或**标准输入**读取提交消息（文件路径与标准输入均限制上限 16 MiB）；与 `-m`/`-C`/`-c` 互斥（`LBR-CLI-002`）。原始输入不得包含 NUL（`0x00`）：UTF-16LE/UTF-16BE 消息（包括带 BOM 的输入）会以退出码 128、`LBR-CLI-002` 和 `a NUL byte in commit log message not allowed` 拒绝，与 Git 一致。拒绝发生在解码以及任何对象写入之前，HEAD、index 和 refs 保持不变；此守卫仅属于 `commit -F`，不改变 `commit-tree`。对于无 NUL 输入，非法 UTF-8 字节及 Unicode non-characters（`U+xxFFFE`/`U+xxFFFF` 与 `U+FDD0..=U+FDEF`）按 Git `ensure_utf8` 逐字节从 Latin-1 映射为 UTF-8，并在 stderr 输出 `Warning: commit message did not conform to UTF-8.`（`--json` 与 `--quiet` 下同样输出）；合法 UTF-8 原样保留且无告警。
- `-S[<keyid>]` / `--gpg-sign[=<keyid>]`：强制使用已配置的签名后端（`gpg.format=ssh` 走 `gpg.ssh.program`、配置 `gpg.program` 时走外部 OpenPGP、否则走仓库 vault PGP 密钥）签名，即使配置关闭签名；无法解锁、配置或执行时 fail-closed。支持贴合形式 `-S<keyid>` 与 `--gpg-sign=<keyid>`；裸 `-S`/`--gpg-sign` 不吞并后续分离参数（`-S <path>` 将 `<path>` 保留为位置 pathspec）。与 `--no-gpg-sign` 同用时最后一个标志生效。`gpg.format` 仅在触发签名时通过严格 `-c` → local → global → system 级联惰性读取，严格区分大小写：只接受精确小写 `openpgp`、`ssh`、`x509`（`x509` 报 `LBR-UNSUPPORTED-001`；非法大小写如 `OpEnPgP` 或未知值报 `LBR-CLI-002` 及 `invalid value for 'gpg.format': '<value>'`；`ssh` 绝不回退 vault PGP）。未触发签名时不读取 `gpg.format`。
  - **外部 OpenPGP（`gpg.program`）：** `gpg.format` 未设置或为 `openpgp` 且配置了 `gpg.program`（严格级联、`~/` 按 `$HOME` 展开）时，以 `<prog> --status-fd=2 -bsau <key>` 签名，stdin 为去除签名的提交载荷，`<key>` 依次取 `-S<keyid>`、`user.signingkey`、提交者身份（`Name <email>`）。仅在退出码为 0、stderr 含位于行首的独立 `[GNUPG:] SIG_CREATED ` 行且 stdout 为非空有效 UTF-8 `-----BEGIN PGP SIGNATURE-----` 签名块时成功（拒绝空输出与非 PGP 输出为 Libra 相对 Git 的 fail-closed 加固），否则以 `LBR-AUTH-001` 中止并包含外部程序 stderr。验签使用 `<prog> --keyid-format=long --status-fd=1 --verify <sigfile> -`，要求退出码 0 且恰有一条 `GOODSIG` 状态行、解析 `TRUST_*`，并在成功与失败路径均清理临时签名文件。未配置 `gpg.program` 时回退仓库 vault 密钥（`<keyid>` 按完整 fingerprint 或 16 位 long key id 选钥，无匹配报 `LBR-AUTH-001`）。
  - **SSH 签名与验签（`gpg.format=ssh`）：** 调用 `gpg.ssh.program`（默认 `ssh-keygen`，展开 `~/`）执行 `-Y sign -n git` 生成 `-----BEGIN SSH SIGNATURE-----` 写入 `gpgsig`，成功与失败路径均清理 `TMPDIR` 临时文件。支持 `-S"key::<pubkey>"` / `-S"ssh-... <pubkey>"`（经 `ssh-agent` 传 `-U`）或 `user.signingkey` 私钥文件路径（无需 agent）。既无 `-S<key>` 也无 `user.signingkey` 时报 `LBR-AUTH-001`（含 `user.signingkey`）；字面/公钥在未设 `SSH_AUTH_SOCK` 时报 `LBR-AUTH-001`（含 `ssh-agent`）；程序非零退出即使生成了 `.sig` 文件也以 `LBR-AUTH-001` 中止。验签按 `-----BEGIN SSH SIGNATURE-----` 头自动分派，结合 `gpg.ssh.allowedSignersFile`（`-Y find-principals` + `-Y verify -n git` 得 `fully`；未知签名者或已配置但路径不存在时退化为 `-Y check-novalidate` 得 `undefined`；未配置时直接报错且不调用 `ssh-keygen`），并按提交者时间以本地时区 `%Y%m%d%H%M%S` 传递 `-Overify-time`，使 `valid-before`/`valid-after` 按提交时间判定。
- `--long`：打印长格式状态预览（与 `--dry-run` 逐字节一致），隐含 `--dry-run` 并按只读命令（`MutationClass::ReadOnly`，零 operation-log 写入）执行；与 `--short`/`--porcelain` 同用时最后一个生效。
- `--short`：打印短状态预览（`A  path`、`M  path` 等）；与 `--porcelain`/`--long` 一样隐含 `--dry-run` 并按只读执行，不会创建提交或改变 HEAD/index；与 `--long`/`--porcelain` 同用时最后一个生效。
- `-v, --verbose`：在编辑器模板的 `# ------------------------ >8 ------------------------` scissors 线下方附加暂存 diff（`--amend -v` 附加相对 `HEAD^` 或空树的 diff，与 `libra diff --cached HEAD^` 一致），保存后截断 scissors 线及以下内容且不引入多余尾部空行；`--cleanup=verbatim -v` 同样在 scissors 线截断并逐字节保留上方正文。
- `-u[=<mode>]` / `--untracked-files[=<mode>]`：控制预览中的未跟踪路径：`no` 隐藏、`normal` 合并目录（默认）、`all` 列出每个文件；裸 `-u` 表示 `all`，无效模式会被拒绝。
- `--fixup [(amend|reword):]<COMMIT>` / `--squash <COMMIT>`：`--fixup` 与 `--squash` 互斥（`LBR-CLI-002`）。普通 `--fixup <COMMIT>` 支持搭配一个或多个 `-m` 或 `-F` 追加正文；`--fixup=amend:<COMMIT>` 以 `amend! <目标主题>` 及目标正文预填（若目标主题已以 `amend! ` 开头则仅取正文避免重复）、默认打开编辑器（`--no-edit` 跳过）、隐含 `--allow-empty` 并提交已暂存更改，拒绝 `-m`/`-F`；`--fixup=reword:<COMMIT>` 额外隐含无路径 `--only`（不提交主索引中已暂存更改），并按 Git 顺序拒绝 `-m`/`-F`、合并进行中（`You are in the middle of a merge -- cannot reword.`）、位置路径（`reword option of '--fixup' and path '<path>' cannot be used together`）、`--pathspec-from-file` 及 `--patch`/`--interactive`/`--all`/`--include`/`--only`。`--squash` 支持搭配 `-m`（可重复）、`-F`、`-C`、`-c`（当 `-C`/`-c` 与 `--squash` 参数字符串完全相同时仅加 `squash! ` 前缀，否则写 `squash! <subject>\n\n`），无 `-m`/`-F`/`-C`/`--no-edit` 或带 `-c` 时打开编辑器并回写编辑结果。
- `-i, --include <pathspec>...` / `-o, --only <pathspec>...`：`-i` 将所选跟踪路径的工作区内容加入主索引并与既有暂存内容一同提交，必须提供 pathspec 且与 `-o`/`-a` 互斥；`-o` 与位置 pathspec 基于 `HEAD` 树构造隔离索引（含工作区删除文件），支持预览模式与无路径 `--only --allow-empty`/`--amend --only`。

## 选项

### `-m, --message <MESSAGE>`

使用给定消息作为提交消息。可重复指定多个 `-m`，按空行分段拼接；可与 `--fixup` 或 `--squash` 组合提供正文段落。与 `-F`、`-C`、`-c` 互斥（`LBR-CLI-002`）。

```bash
libra commit -m "Add new feature"
libra commit -m "Title" -m "Body paragraph"
```

### `-F, --file <FILE>`

从给定文件或 `-F -` 标准输入读取提交消息（文件路径与标准输入均限制上限 16 MiB）。与 `-m`、`-C`、`-c` 互斥（`LBR-CLI-002`）；可与 `--fixup`/`--squash` 组合。非法 UTF-8 及 Unicode non-characters 按 Latin-1 映射并输出 `Warning: commit message did not conform to UTF-8.` 告警。

```bash
libra commit -F message.txt
```

### `--allow-empty-message`

允许清理后为空的提交消息，同时绕过未编辑模板中止。未给此 flag 时，仅含空行与 `Signed-off-by:` trailer 的消息视为空；`--cleanup=verbatim` 下任意非空字节序列都会保留。不隐含 `--allow-empty`。`commit-msg` hook 仍可拒绝空文件。

### `-t, --template <FILE>`

以 `FILE` 内容作为初始提交消息：打开编辑器时（无其它消息源的默认情形）用作编辑器初始缓冲，`--no-edit` 时直接用作消息。`-t` 未给时回落到 `commit.template` 配置（文件路径，前导 `~/` 展开为 `$HOME`）。`-t`/`--template` 与 `commit.template` 均支持 `:(optional)<路径>` 前缀（剥离前缀后仍展开 `~/`）：文件存在时正常读取，文件不存在（`NotFound`）时静默忽略而不报错。当提供消息源（`-m`/`-F`/`-C`/`-c`/`--fixup`/`--squash`）时模板被忽略——该源胜出，模板文件甚至不会被读取。与 Git 一致：若编辑器未改动模板，则中止提交（"you did not edit the message"），但 `--cleanup=verbatim` 下非空的未改动模板会逐字节提交；清理后为空（`strip`/`default` 下的纯注释模板）则报 `aborting commit due to empty commit message`。`--no-edit` 不触发未编辑检查。

```bash
libra commit -t .libra/commit-template.txt
```

### `--amend`

通过创建新提交替换当前分支 tip。新提交拥有与被替换提交相同的父提交。不能 amend merge commits（有多个父提交的提交）。
与 Git 一致，`--amend` 始终丢弃原提交的 `gpgsig` 头，仅在本次调用启用签名（`-S`、`commit.gpgSign=true` 或显式 `vault.signing=true`）时重新签名。`--amend --no-edit --date=<DATE>` 仅替换 author 时间与时区，保留原提交的 author 姓名与邮箱。
当 index tree 与提交消息都未变化时，`--amend --no-edit` 仍会重写提交并刷新 committer metadata；
不会打印成功但让 `HEAD` 保持不变。`--amend` 完成后（含 `-a --reset-author --amend --no-edit`
以及 `pre-commit` hook 暂存改动场景），索引与新 `HEAD` 保持一致，紧接的 `libra switch` /
`libra checkout` 不会被残留索引状态误阻（冲突文件上的真实未暂存修改仍按既有安全检查拒绝）。
启用 `agent.commit_trailer` 后，amend 继承被替换提交中仍授权的会话关联，
也加入本次新符合条件的会话；`--amend --no-edit` 和 `--amend -m` 都会补入缺少的自动 trailer，旧提交
原有的本地关联行不会删除。

```bash
libra commit --amend
libra commit --amend -m "Updated message"
```

### `--no-edit`

与 `--amend` 一起使用时，复用原提交消息，不提示修改。clean amend 仍会生成替换提交并刷新
committer date。仅与 `--edit` 冲突；若同时提供 `-m` 或 `-F`，amend 仍复用原消息。

```bash
libra commit --amend --no-edit
```

### `--conventional`

根据 Conventional Commits 规范（https://www.conventionalcommits.org）验证提交消息。消息必须匹配模式 `<type>[optional scope]: <description>`。验证失败时会报错。

```bash
libra commit -m "feat: add login" --conventional
libra commit -m "fix(auth): handle expired tokens" --conventional
```

### `-a, --all`

提交前自动暂存已修改或已删除的已跟踪文件。等价于在 `libra commit` 前运行 `libra add -u`。不会添加新的未跟踪文件。文件 mode 遵循 `core.filemode`：为 `true`（Unix 默认）时，仅 mode 变化也会被提交；为 `false` 时忽略该变化（非法值会使提交 fail-closed）。与 Git 一致，`-a` 还会重新记录内容未变的已跟踪文件的索引 stat，因此仅被 touch 过的文件在提交后不会再被 `diff-files`/`diff-index` 报告。与 Git 不同：Git 在提交被拒绝时会回滚这次刷新，而 Libra 在提交执行前就写入索引（与自动暂存的内容一致），所以即使 `commit -a` 随后以 `nothing to commit` 结束，刷新后的 stat 也会保留。若在 `commit -a` 刷新未变已跟踪条目时遇到非 `NotFound` 的 stat/读取 I/O 错误，`commit` 会在写入磁盘前 fail-closed 并以非零状态退出，报告出错的仓库相对路径并明确提示“索引未更新”（CLI 英文文案含 `index is not updated`），同时保持 `.libra/index` 字节不变。

删除**最后一个**被跟踪文件仍是真实变更：即使索引因此变为空，`commit -a`（或 `libra add -A && libra commit`）也会记录该删除，而非报 `nothing to commit, working tree clean`（issue #497）。已暂存的删除永远不会被误判为“真正空的仓库”——后一种情形下 `commit` 仍会报 `nothing to commit (create/copy files and use 'libra add' to track)`。

```bash
libra commit -a -m "Fix typo"
```

intent-to-add 条目（`libra add -N`）只是占位，不是已暂存内容：只有这类条目时
`commit` 以 `no changes added to commit` 拒绝；同时暂存了其它路径的提交也不会记录
该占位（条目保留在索引中）。`commit -a` 会暂存文件的真实工作树内容、清除标志并提交，
与 Git 的 `t2203` 行为一致。

### `-s, --signoff`

使用 committer 身份在提交消息末尾添加 `Signed-off-by` trailer。若消息最后一个 trailer 行已是同一签名，则不重复追加；否则追加到现有 trailer 块末尾且不产生多余空行。

```bash
libra commit -s -m "Add feature"
```

### `--allow-empty`

允许创建没有更改的提交（相对父提交为空 diff）。适合触发 CI 或标记里程碑。

```bash
libra commit --allow-empty -m "Trigger CI"
```

### `--disable-pre`

只跳过 `pre-commit`；消息 hooks 与操作后的 hooks 仍会运行。

```bash
libra commit --disable-pre -m "Quick fix"
```

### `--no-verify`

本次调用跳过全部 `.libra/hooks` 生命周期和提交消息校验。

```bash
libra commit --no-verify -m "WIP: work in progress"
```

### `--no-agent-trailer`

`agent.commit_trailer=true` 时，本次仅省略自动 `Libra-Agent-Session` 消息
trailer。本地关联及 catalog、作用域、会话上限、lease 的失败关闭检查继续运行。
此标志不删除用户消息中原有或从 amend 继承的文字。配置为 false 时此标志没有影响。

```bash
libra commit --no-agent-trailer -m "仅保留本地关联"
```

### 仓库 hooks

顺序为 `pre-commit` → `prepare-commit-msg` → 编辑器/用户 trailers → `commit-msg` →
自动 agent trailer（显式开启）→ 可选 vault 签名 → commit/ref 更新 →
本地 agent 关联（显式开启）→ `post-commit` → amend 时的
`post-rewrite`。两个消息 hook 可修改
`.libra/COMMIT_EDITMSG`；blocking hook 失败时历史保持不变，post hook 则在成功后
以 advisory 方式运行。所有 hook 都经过强制 workspace-only、禁网 sandbox。参数、
解析顺序、输出行为与逃逸阀见[仓库 hooks](repository-hooks.md)。
`commit-msg` hook 看不到随后自动加入的 agent trailer；conventional 校验在注入后
检查提交主题。`prepare-commit-msg` 的参数遵循 Git 消息来源优先级：显式 `-m`/`-F`/
`--fixup`/`--squash` 传 `message`（优先于 `--amend`），`-t`/`commit.template` 传
`template`，`-C`/`-c` 传 `commit <oid>`，无显式消息/模板的 `--amend` 传 `commit HEAD`
（第三参数为字面 `HEAD` 而非父提交 OID），合并提交传 `merge`。

### `--dry-run`

不创建提交。成功预览显示将生成的提交摘要；没有可提交内容而拒绝预览时，人类可读输出会先显示包含分支和 upstream 信息的状态快照。`--no-status` 省略此拒绝预览快照，`commit.status=false` 也会省略，除非由 `--status` 覆盖。预览不会运行仓库 hooks，也不会打开提交消息编辑器，因此无需提供消息；这样子进程不会在 `-a` 预览期间观察或修改 live index。`-v` 仍会直接打印 staged 预览 diff。

```bash
libra commit --dry-run -a
```

### `--author <AUTHOR>`

覆盖提交作者。必须使用标准 `A U Thor <author@example.com>` 格式。

```bash
libra commit --author "Jane Doe <jane@example.com>" -m "Patch"
```

### `--date <DATE>`

设置新提交的 author date。committer date 仍取当前时间，除非设置 `GIT_COMMITTER_DATE`。支持 Git raw 日期（`<unix> <+HHMM|-HHMM>`）、RFC 3339、`YYYY-MM-DD HH:MM:SS +HHMM`、无时区本地 ISO 时间 `YYYY-MM-DD HH:MM:SS` / `YYYY-MM-DDTHH:MM:SS`、`YYYY-MM-DD`、`2 days ago` 这类相对日期、Git approxidate 短语（`<noon|midnight> the <ordinal> of <month>[,] anno domini <YYYY>`），以及 Unix timestamp。对于 `--date`，无时区本地 ISO 时间与 approxidate 短语在本地 `TZ` 下按 Git `date.c` 同构规则处理夏令时（DST 跳变空洞顺延至夏令时，DST 回拨歧义取首次出现时刻）；`GIT_COMMITTER_DATE`/`GIT_AUTHOR_DATE` 保持 DST 空洞以 `LBR-CLI-002`（`local time does not exist`）fail-closed，`config --type=expiry-date` 接受集不变。`--date` 优先于 `GIT_AUTHOR_DATE`。

```bash
libra commit --date "1700000000 +0000" -m "Backdated author timestamp"
libra commit --date "noon the 12th of october, anno domini 1979" -m "Approxidate"
libra commit --date "2024-05-01T12:30:00" -m "Local ISO wall time"
```

### `GIT_TRACE2_EVENT` 环境变量

设置 `GIT_TRACE2_EVENT=<绝对路径>` 时，Libra 对所有 CLI 命令统一追加输出 Git 兼容的 JSONL trace2 事件（生命周期事件 `version`、`start`、`cmd_name`、`exit`，以及受控子进程的 `child_start`/`child_exit`）。未设置、为空、为 `0` 或 `false` 时零 I/O；目标不可写时静默禁用追踪且不影响命令执行结果。

### 身份与日期环境变量

`GIT_AUTHOR_NAME`、`GIT_AUTHOR_EMAIL`、`GIT_AUTHOR_DATE` 设置 author 身份/日期。`GIT_COMMITTER_NAME`、`GIT_COMMITTER_EMAIL`、`GIT_COMMITTER_DATE` 设置 committer 身份/日期。缺少 Git committer 字段时，Libra 会依次回退到对应 author 字段、email 的 `EMAIL`、再到 `LIBRA_COMMITTER_*`，最后使用配置。`user.useConfigOnly=true` 会禁用环境变量身份回退，但显式 `--author` 仍生效。

### `-C <COMMIT>`, `--reuse-message <COMMIT>`

复用指定提交的提交消息和 author metadata（姓名、邮箱、author date 与时区）。新提交仍使用当前 committer 身份/日期，或使用 `GIT_COMMITTER_*` 覆盖。

```bash
libra commit -C HEAD~1
```

### `-c <COMMIT>`, `--reedit-message <COMMIT>`

复用指定提交的提交消息和 author metadata，然后打开编辑器编辑消息。未配置编辑器时，直接使用复用的消息。

```bash
libra commit -c HEAD~1
```

### `--reset-author`

`--amend --author=<ident>` 只替换 author 的姓名/邮箱；未给 `--date` 时保留被 amend 提交的原 author 日期与时区。`--reset-author` 则把 author 重置为当前 author 身份与日期。当前 author 身份/日期按上面的 `GIT_AUTHOR_*` 与 `--date` 规则解析。`--reset-author` 仅可与 `-C`、`-c`、`--amend` 或正在收尾的 cherry-pick 联用，且不能与 `--author` 同用。cherry-pick 冲突状态下普通 `commit`（含 `--no-edit`）会预填被拣选提交的消息。

```bash
libra commit --amend --reset-author --no-edit
```

### `--status` / `--no-status`

提交消息编辑器模板默认把工作树状态以 `#` 注释行注入。`commit.status=false` 可关闭；`--status` / `--no-status` 显式覆盖该配置，最后一个 flag 胜出。由于是注释行，消息 cleanup 会将其剥离——仅供参考，不进入最终提交消息。实际提交未打开编辑器时（例如带 `-m`）无效果；显式 `--dry-run` 也使用该配置和开关决定是否收集预览状态，与编辑器 cleanup 无关。编辑器模板状态在保留注释行的 cleanup 模式下也会省略（`--cleanup=verbatim`、`--cleanup=whitespace` 与 `--cleanup=scissors`——显式 scissors 保留 marker 之上的 `#` 行），从而绝不泄漏进消息；仅当打开编辑器且生效的 cleanup 会剥离注释（`strip`/`default`）时才注入。`-v` 仅截断附加的 diff，不强制 strip，故上述模式下即便加 `-v` 也不注入 status。

`commit.status` 按严格 local -> global -> system 级联读取，接受 Git 布尔值（包括 `0k`、`2` 等数值形式）。能生成编辑器 status 模板或显式指定 `--dry-run` 时，无效值会在 `-a`、hook、对象或历史写入前以 `LBR-CLI-002` 失败；local/global 配置库不可读时以 `LBR-IO-001` 失败——例外：schema 比二进制新的全局配置库会在一次性警告后被跳过（见 `LBR-CONFIG-001`）。未显式指定 `--dry-run` 时，`-m`、porcelain 预览、JSON 与不剥离注释的 cleanup 在不存在模板的路径上绕过该键；显式 `--status` / `--no-status` 在适用路径中短路并覆盖配置。启用模板 status 时，`status.*` 配置、状态采集或渲染错误保留原稳定错误码，并在 pre-commit hook、编辑器、commit/tree 对象或 ref 写入前中止；`status.showStash=true` 下不可读的 stash ref 或不可读/损坏的 stash log 也会以 `LBR-IO-001` 在这些副作用前中止，而不是静默显示为 0，fresh `status --cached` 同样 fail-closed。因此不可读 store 下的显式 `--status` 会点名首个必需的 `status.*` 键而非 `commit.status`，证明后者已被短路；`--no-status` 绕过整条模板或预览状态路径。`--dry-run -a` 的整个预览使用 task-local 隔离临时 index，live index 从不被替换，临时 auto-stage blob、LFS 备份和 tree 对象也不持久化：非 verbose regular blob 用 64 KiB 缓冲流式计算对象 ID，不保留文件载荷；auto-stage 对 tracked symlink（包括 dangling link 和命中 LFS attribute 的路径）始终读取链接目标字节而不跟随链接，并在真实提交与预览中保持 mode `120000`；verbose 在读取前把 staged diff 变化两侧的 HEAD、已暂存和新 auto-stage 唯一 blob 纳入同一预算（未变化的大 blob 不计费），限制为单 blob 32 MiB、总计费 64 MiB、最多 4096 个对象；完整变化对象数会在任何 storage sizing、loose 解码或 pack index 扫描前先拒绝。auto-stage 会在读取工作区载荷前先预留字节与对象槽，再按对象 ID 去重结算，因此预先暂存和哈希去重都不能绕过限制。scratch 位于所有 linked worktree 共用的公共仓库存储 `.libra/tmp/commit-preview`，并发运行总预留上限 256 MiB；每次启动最多扫描 256 个 run、清理 32 个超过 24 小时且未持锁的旧 run；run 的 reservation 元数据缺失或不可读时会 fail-closed，不会按 0 字节计费。超限保持 live index/对象库不变并提示关闭 verbose；若变化对象不能完成有界本地预检（例如仅在 remote，或 pack 缺少现成 index），也会在加载前 fail-closed；预览绝不重建 pack index。实际预览读取显式调用仅本地的有界加载 API，不依赖 storage runtime 内部的 task-local 状态；loose 与非 delta pack 对象会在解码载荷前拒绝超限声明长度，loose 对象随后流式校验到声明边界并拒绝长度不符和 zlib 流后的尾随字节；超限 delta instruction 声明会在访问 base 链前拒绝，预算内 packed delta 才对完整 base/instruction/result 链计费并校验，有界深度且非法指令 fail-closed，一次批量只枚举 pack 一次并各打开现有 index 一次；后续 bounded pack read 使用专用 uncached delta decoder 并 move 最终 payload，不进入 200 MiB 全局 pack cache，也不产生额外完整 payload 返回克隆。关闭 verbose 可避免无上限加载。dry-run/porcelain 同时跳过 hook、编辑器、rerere 更新与 `post_commit` automation，因为没有真实提交。auto-stage 文件/LFS pointer 读取失败返回 `LBR-IO-001`，LFS 备份、预览缓存或对象写入失败返回 `LBR-IO-002`，均不再 panic。真实 `-a` 为保证落盘 index 不引用缺失对象，会把 LFS 源流式复制到临时快照、从该快照的精确字节生成 pointer，并原子替换同 OID 路径上可能截断/损坏的旧备份；启用 `--sync-data` 时会持久创建 shard 祖先目录、fsync 临时载荷，并同步 staging 与目标目录；Windows 因无可靠目录 fsync 等价物而使用 write-through 原子替换。若之后 status 采集中止，这些对象与已暂存 index 按既有 auto-stage-on-abort 语义保留。

```bash
libra commit                   # 编辑器模板默认包含注释化状态
libra config commit.status false
libra commit --status          # 本次覆盖 commit.status=false
libra commit --no-status       # 本次省略状态段
```

补充的 fail-closed 边界：`refs/stash` 已存在但不是普通文件（包括指向普通文件的符号链接）时，普通与 fresh cached status 都返回 `LBR-IO-001`；verbose preview 的 bounded pack 读取只使用既有 index，不会为无关 pack 重建缺失 index，并携带剩余 64 MiB 聚合预算、沿用 cache 的每对象最少 4 KiB 计费，越界后不再探测后续 pack 对象载荷。

### `--no-gpg-sign`

强制生成未签名提交：跳过本次提交的 Libra vault GPG 签名，对齐 `git commit --no-gpg-sign`。`vault.signing` 接受 Git bool-or-int 写法（`true`/`yes`/`on`/`1`/`1k` 及其否定形式 `false`/`no`/`off`/`0`）。Git 兼容的 `commit.gpgSign=true|false` 优先于 `vault.signing`：`true` 使用已配置的签名来源强制签名，`false` 禁用签名；未配置时继承 `vault.signing`。`-S`/`--gpg-sign` 在配置关闭时仍强制签名，`--no-gpg-sign` 在配置开启时抑制签名，显式 CLI 签名标志同时出现时最后一个生效。配置读取失败（`LBR-IO-001`）、非布尔值（`LBR-CLI-002`）或缺少仓库 unseal key（`LBR-AUTH-001`）一律 fail-closed，不写 commit 对象且保持 `HEAD` 不变，绝不静默生成未签名提交。

```bash
libra commit --no-gpg-sign -m "message"
```

## 常用命令

```bash
libra commit -m "Add new feature"
libra commit -m "feat: add login" --conventional
libra commit --amend
libra commit --amend --no-edit
libra commit -a -m "Fix typo"
libra commit -F message.txt
libra commit --date "2026-07-09 10:00:00 +0800" -m "Backdated author date"
libra commit -s -m "Add feature"
libra commit --allow-empty -m "Trigger CI"
libra commit --json -m "Add feature"
```

## 人类可读输出

默认人类模式将提交摘要写到 `stdout`。

普通提交：

```text
[main abc1234] Add new feature
 2 files changed (new: 1, modified: 1, deleted: 0)
```

当 `--author`（或复用的作者元数据）的姓名或邮箱与提交者不同，摘要会在文件统计前增加
` Author: Name <email>`。使用 `--date`，或 `-C`/`-c`/`--amend` 复用作者且未传
`--reset-author` 时，还会增加按作者时区偏移渲染的
` Date: <Git 默认 author date>`。`--json` 与 `--quiet` 不输出这些行。

Root commit：

```text
[main (root-commit) abc1234] Initial commit
 1 file changed (new: 1, modified: 0, deleted: 0)
```

`--quiet` 会抑制所有 `stdout` 输出。

## 结构化输出

`libra commit` 支持全局 `--json` 和 `--machine` 标志。

- `--json` 向 `stdout` 写入一个成功信封
- `--machine` 以紧凑单行 JSON 写入相同 schema
- 两者都会抑制 hook stdout/stderr（通过 pipe 而不是继承）
- 成功时 `stderr` 保持干净

示例：

```json
{
  "ok": true,
  "command": "commit",
  "data": {
    "head": "main",
    "branch": "main",
    "commit": "abc1234def5678901234567890abcdef12345678",
    "short_id": "abc1234",
    "subject": "Add new feature",
    "root_commit": false,
    "amend": false,
    "files_changed": {
      "total": 2,
      "new": 1,
      "modified": 1,
      "deleted": 0
    },
    "signoff": false,
    "conventional": null,
    "signed": true
  }
}
```

Root commit：

```json
{
  "ok": true,
  "command": "commit",
  "data": {
    "head": "main",
    "branch": "main",
    "commit": "abc1234def5678901234567890abcdef12345678",
    "short_id": "abc1234",
    "subject": "Initial commit",
    "root_commit": true,
    "amend": false,
    "files_changed": {
      "total": 1,
      "new": 1,
      "modified": 0,
      "deleted": 0
    },
    "signoff": false,
    "conventional": null,
    "signed": true
  }
}
```

Amend：

```json
{
  "ok": true,
  "command": "commit",
  "data": {
    "head": "main",
    "branch": "main",
    "commit": "def5678abc1234901234567890abcdef12345678",
    "short_id": "def5678",
    "subject": "Amended message",
    "root_commit": false,
    "amend": true,
    "files_changed": {
      "total": 1,
      "new": 0,
      "modified": 1,
      "deleted": 0
    },
    "signoff": false,
    "conventional": null,
    "signed": true
  }
}
```

### Schema 说明

- `head` 是分支名，或为保持向后兼容而使用的 `"detached"`
- HEAD detached 时 `branch` 为 `null`；否则为 `Some(name)`
- 传递 `--conventional` 且验证成功时，`conventional` 为 `true`；未请求时为 `null`
- 启用 vault signing 且提交已 GPG 签名时，`signed` 为 `true`
- `-s` / `--signoff` 追加 `Signed-off-by` trailer 时，`signoff` 为 `true`

## 设计理由

### `--conventional` conventional commits 标志

Git 没有内置提交消息格式验证；团队依赖 commitlint、husky 或 CI 检查等外部工具来强制 Conventional Commits。Libra 在 commit 命令中直接提供一等 `--conventional` 验证。这有两个目的：（1）在提交时立即反馈，而不是在 CI 中延迟反馈；（2）让以编程方式生成提交消息的 AI 代理无需外部工具即可验证输出。该标志是 opt-in 而非强制，以尊重使用不同提交消息约定的团队。

### 默认 vault signing，而不是手动 GPG 设置

在 Git 中，提交签名需要配置 `user.signingkey`、`gpg.program` 和 `commit.gpgSign`，这是多数开发者会跳过的多步流程。Libra 的 vault 在仓库初始化时自动生成并管理 PGP 签名密钥，但新仓库默认不开启自动签名（`vault.signing` 保持未设置，与 Git 默认不签名对齐）。用户可通过 `commit.gpgSign=true`、显式 `vault.signing=true` 或单次 `-S`/`--gpg-sign` 按需开启（优先级：最后出现的 CLI 签名标志 > `commit.gpgSign` > 显式 `vault.signing=true` > 默认不签名）。

### `--disable-pre` 标志

`--disable-pre` 只跳过 pre-commit hook，但仍运行消息与 post-operation hooks。它比 `--no-verify` 更细粒度，后者会跳过全部仓库 hooks。用例是开发者信任提交消息验证，但在快速迭代中想跳过昂贵的 pre-commit 检查。

### 用 `--no-verify` 跳过 hooks

当需要绕过全部仓库策略时（例如紧急修复、WIP commits），`--no-verify` 会跳过每个 `.libra/hooks` 生命周期及提交消息校验。名称遵循 Git 约定；Libra 额外跳过 advisory post hooks 的行为在此明确记录。

## 参数对比：Libra vs Git vs jj

| 参数 / 标志 | Git | jj | Libra |
|---|---|---|---|
| 带消息提交 | `git commit -m "msg"` | `jj commit -m "msg"` | `libra commit -m "msg"` |
| 从文件提交 | `git commit -F file` | N/A | `libra commit -F file` |
| Amend 上次提交 | `git commit --amend` | `jj describe`（编辑工作副本提交） | `libra commit --amend` |
| Amend 且不编辑 | `git commit --amend --no-edit` | `jj describe --no-edit` | `libra commit --amend --no-edit` |
| 自动暂存已跟踪 | `git commit -a` | N/A（自动跟踪） | `libra commit -a` |
| 允许空提交 | `git commit --allow-empty` | `jj commit --allow-empty` | `libra commit --allow-empty` |
| Signoff trailer | `git commit -s` / `--signoff` | N/A | `libra commit -s` / `--signoff` |
| GPG / SSH 签名提交 | `git commit -S`（`gpg.program` / `gpg.format=ssh`） | N/A（无签名） | 显式启用（`-S`、`commit.gpgSign=true` 或 `vault.signing=true`）；支持 vault PGP、外部 `gpg.program` 与 `gpg.format=ssh` |
| 覆盖 author | `git commit --author="..."` | N/A | `libra commit --author="..."` |
| Author date | `git commit --date=<date>` | N/A | `libra commit --date <date>` |
| Conventional 检查 | 外部工具（commitlint） | N/A | `libra commit --conventional` |
| 只跳过 pre-commit | N/A | N/A | `libra commit --disable-pre` |
| 跳过所有 hooks | `git commit --no-verify` | N/A | `libra commit --no-verify` |
| Fixup commit | `git commit --fixup=<commit>` | N/A | `libra commit --fixup=<commit>` |
| Squash commit | `git commit --squash=<commit>` | `jj squash` | `libra commit --squash=<commit>` |
| 复用消息和 author | `git commit -C/-c <commit>` | N/A | `libra commit -C/-c <commit>` |
| 交互式消息 | `git commit`（打开编辑器） | `jj commit`（打开编辑器） | `libra commit`（无 -m/-F 时打开编辑器）/ `-e` |
| 编辑器中 verbose diff | `git commit -v` | N/A | `libra commit -v` |
| 编辑器模板 status | 默认开启；`commit.status` / `--[no-]status` | N/A | 默认开启；`commit.status` / `--[no-]status` |
| verbose 配置默认 | `commit.verbose`（未给 `-v` 时回退；CLI flag 优先） | N/A | `libra config commit.verbose true` |
| 重置作者日期 | `git commit --reset-author` | N/A | `libra commit --reset-author` |
| Cleanup 模式 | `git commit --cleanup=<mode>` | N/A | `libra commit --cleanup=<mode>` |
| Cleanup 配置默认 | `commit.cleanup`（未给 `--cleanup` 时回退；CLI flag 优先） | N/A | `libra config commit.cleanup <mode>` |
| Trailer | `git commit --trailer="..."` | N/A | `libra commit --trailer="..."` |
| 省略自动 agent trailer | N/A | N/A | `libra commit --no-agent-trailer`（CX-23 开发版） |
| 结构化 JSON 输出 | N/A | N/A | `--json` / `--machine` |
| 错误提示 | 最少 | 最少 | 每种错误类型都有可操作提示 |

## 错误处理

每个 `CommitError` 变体都会映射到显式 `StableErrorCode`。

终止性的后台 `object_index` 错误不会回滚已经前移的 commit，也不会把已经输出的
JSON 成功信封变成相互矛盾的 fatal 结果。Libra 会用原子 repair marker 保留缺失
索引行的精确身份，在 stderr 输出警告，并在下一条会执行 schema 检查的仓库命令前
自动重试；如果修复仍不可能，`cloud sync` 会 fail-closed。使用
`--exit-code-on-warning` 时，已完成的 commit 返回退出码 9 / `LBR-WARN-001`；无需、
也不能依靠再次执行 `commit` 来修复。
前台队列 drain 采用异步且最多等待 60 秒。预算用尽时，已创建的 marker 保持可重试，
已经完成的 commit 会带警告返回；marker 删除失败同样触发该警告以及
`--exit-code-on-warning` 行为。每条排队更新都会保留其创建调用的归属，因此迟到失败不会
让后续嵌入式命令误告警或返回退出码 9；task-local pending 记账也避免并发直接存储调用延长
本命令的 drain 等待。命令归属的索引更新与直接库调用使用两个独立的有界 FIFO lane，
因此既有的直接调用 backlog 不会耗尽本命令的 60 秒预算。repair 使用有界分页；超大队列会跨后续命令持续
推进，而不会永久卡死。重放与排队 writer 在索引行更新及 marker 退役期间共享来自固定
65,536 个 OID 分片命名空间的进程崩溃可恢复 ownership lock，因此迟到 writer 不会在 destructive agent cleanup 消费 marker
之后重新插回已删除的索引行。marker 发布还必须取得仓库级 generation fence；destructive
cleanup 在该 fence 下重新核验精确候选 OID，并一直持有到 prune 事务提交。启用
`--sync-data` 时，marker 退役还会 fsync 其父目录。

| 场景 | 错误码 | 退出码 | 提示 |
|----------|-----------|------|------|
| 索引损坏 | `LBR-REPO-002` | 128 | "the index file may be corrupted; try 'libra status' to verify" |
| 索引存在未解决冲突 | `LBR-CONFLICT-001` | 128 | 用 `libra add` 暂存文件；删除冲突仅在所有 tracked 变更都应提交时用 `commit -a` |
| index 对象缺失或类型不匹配 | `LBR-REPO-002` | 128 | "run 'libra fsck' to inspect missing or mistyped objects" |
| 无法保存索引 | `LBR-IO-002` | 128 | -- |
| 无内容可提交（干净） | `LBR-REPO-003` | 1 | "use 'libra add' to stage changes" |
| 未跟踪文件未加入提交 | `LBR-REPO-003` | 1 | "use 'libra add' to track files" |
| 已跟踪改动未暂存 | `LBR-REPO-003` | 1 | "use 'libra add' and/or 'libra commit -a'" |
| 无内容可提交（无已跟踪文件） | `LBR-REPO-003` | 1 | "create/copy files and use 'libra add' to track" |
| 缺少 author 身份 | `LBR-AUTH-001` | 128 | "run 'libra config user.name ...' and 'libra config user.email ...'" |
| 没有可 amend 的提交 | `LBR-REPO-003` | 128 | "create a commit before using --amend" |
| Amend merge commit | `LBR-REPO-003` | 128 | "create a new commit instead of amending a merge commit" |
| 无效 author 格式 | `LBR-CLI-002` | 129 | "expected format: 'Name <email>'" |
| 无效 author/committer 日期 | `LBR-CLI-002` | 129 | 支持的日期格式 |
| 无法读取消息文件 | `LBR-IO-001` | 128 | -- |
| 空提交消息 | `LBR-REPO-003` | 128 | "use -m to provide a commit message" |
| Tree 创建失败 | `LBR-INTERNAL-001` | 128 | Issues URL |
| 对象存储失败 | `LBR-IO-002` | 128 | 若原因为云索引 repair marker 注册失败，采用规范文案：负载已安全写入、未暂存任何路径，直接重试复用负载、无需锁文件清理；锁超时另附持有者说明，锁文件永不删除 |
| 父提交缺失 | `LBR-REPO-002` | 128 | "the parent commit is missing or corrupted" |
| HEAD 更新失败 | `LBR-IO-002` | 128 | -- |
| Blocking 仓库 hook 失败 | `LBR-REPO-003` | 128 | "use --no-verify to bypass repository hooks" |
| Conventional commit 无效 | `LBR-CLI-002` | 129 | "see https://www.conventionalcommits.org for format rules" |
| Vault signing 失败 | `LBR-AUTH-001` | 128 | "check vault configuration with 'libra config --list'" |
| Auto-stage 源文件读取/hash 失败 | `LBR-IO-001` | 128 | 检查报错中点名的工作树文件 |
| Auto-stage 预览/对象/LFS 写入失败 | `LBR-IO-002` | 128 | 检查报错中点名目标的空间与权限 |
| 暂存更改计算 | `LBR-REPO-002` | 128 | "failed to compute staged changes" |
| `commit.status` 无效 | `LBR-CLI-002` | 129 | 修正配置值 |
| `agent.commit_trailer` 配置值无效 | `LBR-CLI-002` | 129 | 设为 `true` 或 `false` |
| Agent 关联 catalog/作用域/上限/lease 在 ref 更新前拒绝 | `LBR-REPO-003` | 128 | 运行 `libra agent doctor`，超过 64 个会话时检查旧会话，或更新 workspace lease |
| `commit.status` 配置不可读 | `LBR-IO-001` | 128 | 修复 local/global 配置库 |
| Commit 已完成但云索引修复仍待处理，且使用 `--exit-code-on-warning` | `LBR-WARN-001` | 9 | 修复警告中的数据库/marker 问题；下一条仓库命令会自动重试精确索引行 |
| Commit 已完成但本地 agent 关联失败，且使用 `--exit-code-on-warning` | `LBR-WARN-001` | 9 | 保留提交、journal 和会话；在同一 worktree 运行 `libra agent doctor --repair`，不要只为重试而 amend |

## 兼容性说明

- Libra 支持交互式编辑器消息编写（`-e/--edit`，以及无 `-m`/`-F` 的裸 `commit` 在有可用编辑器时打开）
- jj 没有带暂存的传统 `commit` 命令；`jj commit` 会完成 working copy commit
- 支持 `--fixup` 和 `--squash`（autosquash 提交重组）
- Vault signing 替代外部 keyring；`commit.gpgSign` 已生效，`user.signingkey` 仍由 vault 管理
- 支持 `--cleanup=<mode>` 消息清理（`default` / `whitespace` / `strip` / `verbatim` / `scissors`），未给时回退到 `commit.cleanup` 配置，再回退到 `default`（打开编辑器时等同 `strip`，不经编辑器时等同 `whitespace`）。`whitespace` 去除行尾空白、首尾空行并合并连续空行为一行，同时保留全部注释行；`strip` 在此基础上按 `core.commentChar`（经 local → global → system 级联读取，默认 `#`）删除注释行（`core.commentChar=auto` 尚未实现）；`scissors` 在打开编辑器时插入以 `core.commentChar` 开头的 cut-line（`<commentChar> ------------------------ >8 ------------------------`），截断 cut-line 及其以下内容并保留其上注释行，不打开编辑器时（`-F`、`--no-edit` 含 `MERGE_MSG`/`SQUASH_MSG`）退化为 `whitespace` 并保留 cut-line 及以下内容。`commit.verbose` 配置可使 `-v` 成为默认
- `libra commit --amend` 成功后，若配置了 `notes.rewriteRef`（无默认值，支持多值与 `refs/notes/*` 等 glob 展开）且 `notes.rewrite.amend` 未设为 `false`（默认 `true`），会在第二阶段将原提交在各匹配 notes ref 上的 note 复制到新提交；目标提交已有 note 时仅支持 Git 默认 `concatenate` 合并，非默认 `notes.rewriteMode`（如 `overwrite`/`ignore`/`cat_sort_uniq`）会输出 `notes.rewriteMode '<mode>' is not supported; notes not rewritten` 警告并放弃整个复制阶段；`refs/notes/` 之外的 ref 会输出警告 `Refusing to rewrite notes in <ref> (outside of refs/notes/)` 并拒绝复制。第二阶段在 amend 的 HEAD 推进、operation-log 落盘及工作区租约释放后执行，按「repository lease 先于 worktree lease」非阻塞取锁并在持锁后重验每个匹配 `notes_ref` 的完整基线，遇锁竞争或并发改动时输出 `warning: notes rewrite skipped` 并放弃复制，不影响已推进的 `HEAD` 与 amend 的 operation-log 条目。
- 打开外部提交编辑器时，外层 `libra commit` 会向编辑器子进程签发绑定外层 `ScopeLease` 与编辑器生命周期的受限单次重入令牌（`LIBRA_INTERNAL_COMMIT_EDITOR_REENTRY_TOKEN`），仅允许嵌套 `libra commit` 原子认领一次（重复认领报 `commit editor reentry token already claimed`，撤销后使用报 `commit editor reentry token is not active`）；编辑器内其它写命令（如 `libra branch`）与外部并发写命令继续以 `operation scope lease is already held` 拒绝。编辑器退出后，外层原子撤销未认领令牌或对已认领嵌套 `commit` 带界等待（默认 30 秒），超时按不可复用进程身份终止受控进程树并确认退出后以 `timed out waiting for nested commit` 失败；外层崩溃、PID 复用或终止失败时保持互斥且不向无关进程发信号。若编辑期间 `HEAD`/refs、索引或已跟踪工作区文件发生变更，外层在持租状态下以 `LBR-CONFLICT-002` 中止，完整保留嵌套提交与其独立 operation-log 条目，且外层 operation-log 的 before/after 不吸收嵌套 ref 变化。
- Change identity 仅写入 sidecar 投影（`change_identity`/`change_revision`）；Libra 不向 Git commit 写入 `change-id` header。已有 header 只用于导入兼容。
- 支持 `-p`/`--patch` 与 `--interactive` 隔离临时索引交互暂存（`-i` 保持 `--include`）；其余仍延后的 D15 交互入口（`add -i`、`stash -p`）继续以 `LBR-UNSUPPORTED-001` 拒绝。
- **提交后自动维护：** 非预览 `libra commit` 成功写入提交并释放命令级共享维护锁与工作区租约后，按 Git 启用规则（`maintenance.auto` 已设置时以其布尔值为准；未设置时在 `gc.auto` 未设置或 `> 0` 时启用）派生 `libra maintenance run --auto (--quiet|--no-quiet) (--detach|--no-detach)`，并写入 `GIT_TRACE2_EVENT` 配对的 `child_start`（首项为 `"git"`）与 `child_exit`。传入 `--quiet`/`-q`（或 `--machine`）时传 `--quiet`，否则传 `--no-quiet`；`maintenance.autoDetach` 优先于 `gc.autoDetach`，前者未设置时回退到 `gc.autoDetach`，两者均未设置时默认传 `--detach`。默认分离模式下，`commit` 只等待启动器子进程返回、不等待分离出的后台维护工作进程；维护子进程返回非零退出码或无法派生（trace 中 `child_exit` 的 `code` 为 `-1`）均不影响已写入的提交与 `commit` 的退出码 0。预览模式（`--dry-run`/`--porcelain`/`--short`/`--long`）不触发自动维护；设置 `LIBRA_NO_AUTO_MAINTENANCE=1` 可显式关闭提交后自动维护，在 `cargo-nextest`（`NEXTEST_RUN_ID` 非空）下也会自动关闭。

## Issue #477 notes

结束进行中的 merge 并生成双亲提交
无可提交内容时按工作树状态分三种提示
仍不支持的交互入口返回 `LBR-UNSUPPORTED-001`
允许提交消息为空


> `clone --separate-git-dir` 指针布局：当 `<worktree>/.libra` 是 `gitdir:` 指针文件时，本命令在任何索引、`HEAD` 或 ref 写入之前以 `LBR-UNSUPPORTED-001` 拒绝。该布局下只放行 `status`、`log`、`cat-file`、无参数 `branch` 列表、`alternates list`、`clone`、`upgrade`、`ui`、`login`、`whoami`、`logout` 与 `completions`。

commit rejects -m with fixup amend or reword and unknown prefixes.

operation snapshot 对任一前导分量为符号链接的已跟踪路径按缺失处理，不沿链接遍历；末级符号链接按链接目标字节计算 blob。


## 仓库 Hooks 与签名校验（Wave AC `CSN-06`、`CSN-10`）

- 仓库钩子按沙箱化 `core.hooksPath` → `.libra/hooks` → `.git/hooks` 优先级解析（空 `core.hooksPath` 禁用钩子不回退），导出 `GIT_EDITOR`，原子暂存 `$1`，并将 `--no-verify` 对齐 Git（跳过 `pre-commit` 与 `commit-msg`，仍运行 `prepare-commit-msg`；跳过全部钩子请使用 `LIBRA_NO_HOOKS=1`）。详见[仓库 hooks](repository-hooks.md)。
- 已签名提交可通过 [`libra verify-commit`](verify-commit.md) 直接验签，或通过 [`libra log --show-signature`](log.md) / [`libra show --show-signature`](show.md) 展示验签结果。

## Wave AD 补充说明（`DFP-04`、`SAA-05`）

- 提交后的摘要输出不再包含 `rewrite` 汇总行，对齐 Git（`t7524`；`DFP-04`）。
- 在冲突 [`libra revert`](revert.md) 后执行 `libra commit -a`（未指定 `-m`/`-F`）时，自动使用 `MERGE_MSG` 中的默认 revert 提交消息（`SAA-05`）。
## Wave AE 补充说明（`CSN-05`、`CSN-07`、`CSN-08`、`CSN-11`、`CSN-12`）

- 将未改模板判定对齐 Git 的 `rest_is_empty` 语义，拒绝仅包含原模板与 `Signed-off-by:` 尾部的提交信息（`TC-0993`；`CSN-05`）。
- `--date` 接受 `@<unix> <+HHMM>` 原始时间戳（`TC-2288`）及剩余 Git approxidate 格式（`CSN-07`）。
- 支持 `--dry-run -p` 与交互预览模式（`TC-0917`；`CSN-08`）。
- 除非显式传入 `--allow-empty-message`，否则拒绝空正文的 `amend!` fixup 提交（`TC-0966`、`TC-0967`；`CSN-11`）。
- `-t`/`--template` 正确执行 `prepare-commit-msg` 钩子并在默认 cleanup 下保持未改编辑器检查（`TC-1001`；`CSN-12`）。
## Wave AF 补充说明（`CSN-09`、`CSN-13`）

- **`commit-msg` 钩子（`CSN-09` / `#778`）**：按 `core.hooksPath` -> `.libra/hooks` -> `.git/hooks` 执行 `commit-msg` 钩子并应用消息改写，遵循 `--no-verify`；不可读全局配置容错跳过，损坏本地配置在 SQLite 与 Redb 上 fail-closed。
- **Scissors 清理对齐（`CSN-13` / `#982`）**：支持 0 列 scissors 标记、不带 `-e` 的显式 `-F <file> --cleanup=scissors`，以及遵循 `core.commentChar` 的 4 行 `MERGE_MSG`/`SQUASH_MSG` 截断块。

## Wave AH 补充说明（`CSN-04`、`GIC-02`）

- **`i18n.commitEncoding` 支持（`CSN-04` / `#762`）**：配置为非 UTF-8 编码（如 `ISO-8859-1`）时以原始字节写入提交并附带 `encoding <charset>` 头，不触发多余 UTF-8 告警；未设置或 UTF-8 时保留单次 UTF-8 告警（`TC-0757`/`0758`/`0792`）。
- **级联 `trailer.*` 配置（`GIC-02` / `#557`）**：完整支持 `trailer.ifexists`/`where`/`ifmissing`/`separators` 及 `trailer.<token>.{key,ifexists,ifmissing,where,command}`（`-c` 与持久化配置一致生效，`TC-0971..TC-0984`）。
