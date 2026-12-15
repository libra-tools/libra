# `libra rebase`

在另一个 base tip 之上重新应用提交。

**别名：** `rb`

## 概要

```
libra rebase [-f | --force-rebase] [--merge | -m] [--signoff | -s] [--autosquash | --no-autosquash] [--reapply-cherry-picks] [--autostash] [-x <cmd>] [--update-refs] [--fork-point] [--rerere-autoupdate | --no-rerere-autoupdate] [--keep-empty | --no-keep-empty] [--empty=<mode>] <upstream>
libra rebase --onto <newbase> <upstream> [<branch>]
libra rebase --root [--onto <newbase>] [<branch>]
libra rebase --continue
libra rebase --abort
libra rebase --skip
libra rebase -i <upstream>
libra rebase --edit-todo
```

## 说明

干净度预检遵循显式 `text`/`eol` clean 比较，等价 CRLF/LF 内容不会阻止启动 rebase。真实修改和已有序列或冲突状态仍遵循原有拒绝及恢复规则。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

`libra rebase` 将当前分支上的一系列提交移动到新的 base 提交之上。它会找到当前分支与指定 upstream 之间的共同祖先，收集从该祖先到当前 HEAD 的所有提交，并在 upstream 分支之上重放每个提交。所有提交重放后，当前分支引用会更新为指向最终 rebased 提交。

如果重放期间发生冲突，rebase 会停止并报告冲突文件。用户手动解决冲突、暂存已解决文件，然后运行 `libra rebase --continue` 继续。或者，`--abort` 会恢复原始分支状态，`--skip` 会丢弃当前提交并继续下一个。

每次 replay 都使用与 `libra merge` 相同的三路树引擎。因此，rename 检测（包括 `merge.renames` / `merge.renameLimit`）、`.gitattributes` 与 `merge.default` driver、`merge.conflictStyle` 的冲突精化以及文件/目录冲突处理，都会以相同语义作用于 rebase。普通 first-parent replay 遇到已有 merge commit 时，会先把该提交的所有原始 parent 折叠为引擎的 recursive virtual base，再执行 replay；改写结果仍是扁平的单 parent 提交。这不表示已实现 `--rebase-merges`，也不会保留 merge topology。

显式 `--autosquash` 不再走「无需变基」捷径，会按 autosquash todo 重放线性历史上的 `fixup!`/`squash!`/`amend!`；`--no-autosquash` 撤销先前的 `--autosquash`（后者生效）。`rebase.autosquash` 配置不影响非交互 rebase。

`--root` 从根提交起重放全部提交。可选位置参数是 `<branch>`（先切换），不是 `<upstream>`；与 `<upstream>` 位置参数同用为用法错误。无 `--onto` 时根提交保持无父、未改变的 pick 保持原 hash；有 `--onto <newbase>` 时全部提交重放到该 landing。可与 `--autosquash`、`--exec`、`--autostash`、`-i` 组合。

`libra rebase -i` 生成 Git 形状的 todo，运行 sequence editor，并重放结果。`--edit-todo` 改写进行中交互 rebase 的剩余命令。`-i` 也会读取 `rebase.autosquash`（除非 `--no-autosquash` 生效）。`-i --update-refs` 为用法错误。

`--merge` / `-m` 选择 merge backend；Libra 的 rebase **始终**使用 merge backend 重放，因此两种写法都是被接受的无操作。`--apply`（Git 的 apply backend）会被识别并以 `LBR-UNSUPPORTED-001` 拒绝，明确指出缺失的 backend，而不是报「未知选项」。`-x` 是 `--exec` 的短写法。`--signoff` / `-s` 会为每个重放提交追加一条 `Signed-off-by:`（取自 `user.name` / `user.email`）；该操作幂等，并持久化到 rebase 状态中，因此 `--continue` 会继续为剩余提交签名。

`--autostash` 会在重放前把 tracked index/worktree 变更保存为 held stash，并在成功或中止后分别恢复 staged index 层与 unstaged worktree 层。可重复的 `--exec <cmd>` 会在每个重放提交后通过 Libra 强制 workspace-write、禁网 sandbox 依次执行；失败会停止序列，`--continue` 重试失败命令。exec 失败后的 `--skip` 保留已重放提交并跳过该提交剩余命令。`--update-refs` 原子重定向重写区间中的其他本地分支，但排除任何 worktree 已检出的分支。`--fork-point` 从 upstream reflog 选择仍是 `HEAD` 祖先的最具体旧 tip，找不到时回退普通 merge base。

重放出的提交**保留原作者**——rebase 改写的是历史形状而非署名——而 committer 记为执行本次 rebase 的人，时间戳为当次。折叠类动作（`fixup` / `squash` / `amend`）保留**目标提交**的 author，与 Git 的「折叠组中第一个提交的作者胜出」一致。若未配置 `user.name` / `user.email`，rebase 会以 `LBR-AUTH-001` fail closed，而不是写入占位身份。

子模块永不参与合并（见 `docs/commands/zh-CN/merge.md`）：若某次重放的三路输入中 `160000` gitlink 记录的 object id 不一致，rebase 会在写入任何内容之前被拒绝，错误码 `LBR-UNSUPPORTED-001`，消息包含路径（`rebase would have to merge the submodule (gitlink) entry '<path>': Libra does not support submodules`）。三侧一致的 gitlink 则原样带入改写后的树，而不再被丢弃。

Rebase 状态（剩余和已完成提交列表、原始 HEAD 和目标 base）持久化在 SQLite 数据库中。恢复关键的 autostash、exec 与 update-refs 元数据会原子且强制 fsync 到 `.libra/rebase-aux.json`，直到序列进入终态。旧 Libra 版本的 legacy file-based 状态会在首次访问时自动迁移到数据库。

工作树物化按条目 mode 语义执行（plan issues/470 FM-02）：文件按条目权限位创建（`100755`→`0777`、`100644`→`0666`）并受进程 `umask` 约束，经同目录临时文件原子替换；索引/树条目保留 mode（`100755`/`100644`/`120000`）。

## 提交签名

重放提交（涵盖 `pick`/`reword`/`edit`/`fixup`/`squash`/`amend`/`fixup -C`/`fixup -c` 全部 8 个动作，以及 `--signoff` 尾注、交互式消息编辑与 `edit` 停止后 `--continue` 吸收暂存改动等重放后改写）都会先剥离旧 `gpgsig` 并完成消息/树改写，再经单一签名出口沿用 `libra commit` 的签名策略：显式 `commit.gpgSign` 优先（`true` 强制签名，`false` 保持不签名），未设置时按 `vault.signing=true` 签名，两者都未配置时不签名。签名格式同时支持默认 vault OpenPGP（`gpg.format=openpgp`）与 SSH（`gpg.format=ssh`，配合 `user.signingkey` 及可选 `gpg.ssh.program`，默认 `ssh-keygen`）。重放步发生签名失败时，不写任何提交对象且不移动分支/标签引用：Libra 会先将该步合并树写入索引与工作区，记录 `stopped_sha` 并以 `LBR-AUTH-001`（退出码 128）按冲突同构停止；签名仍不可用时重试 `libra rebase --continue` 保持停止态不变（不消费 todo），修复或关闭签名后执行 `libra rebase --continue` 即可继续完成重放且不丢失补丁，或执行 `libra rebase --abort` 完整复原到 rebase 前状态。`--signoff` 尾注在签名前追加，因此最终签名覆盖包含 `Signed-off-by:` 的完整提交内容。

## 选项

当 `core.sparseCheckout=true` 时本命令以 `LBR-UNSUPPORTED-001` fail-closed：`rebase` 的稀疏重写尚未实现（请先 `sparse-checkout disable` 或在完整检出下运行）。

| 选项 | 长选项 | 说明 |
|--------|------|-------------|
| `<upstream>` | | 要 rebase 到的 upstream 分支或提交。除非指定 `--continue`、`--abort`、`--skip` 或 `--root`，否则必需。可以是分支名、提交哈希或任何 Git 引用。 |
| | `--onto <newbase>` | 把 `<upstream>..HEAD` 区间重放到 `<newbase>`，而不是 `<upstream>`。与 `--root` 组合时把全部历史重放到 `<newbase>`。 |
| | `--root` | `--root` 从根提交起重放全部提交。可选位置参数是 `<branch>`，不是 `<upstream>`。 |
| `-f` | `--force-rebase` | 即使当前分支已是 `<upstream>` 的后代（跳过「已是最新」捷径），仍逐个重放提交，以新 committer 时间戳并按 `commit.gpgSign` / `vault.signing` 策略重签生成新提交。 |
| | `--continue` | 在解决冲突后继续 rebase。与 `--abort`、`--skip` 和 `<upstream>` 互斥。 |
| | `--abort` | 中止当前 rebase，并将原始分支恢复到 rebase 前状态。与 `--continue`、`--skip` 和 `<upstream>` 互斥。 |
| | `--skip` | 跳过当前冲突提交；exec 失败时则保留已重放提交并跳过剩余命令。与 `--continue`、`--abort` 和 `<upstream>` 互斥。 |
| `-i` | `--interactive` | 打开 Git 形状的 todo（`pick`/`reword`/`edit`/`squash`/`fixup [-C\|-c]`/`exec`/`break`/`drop`）。可与 `--autosquash`（以及 `rebase.autosquash`）、`--root`、`--exec`、`--autostash` 组合。`-i --update-refs` 为用法错误（129）。 |
| | `--edit-todo` | 改写进行中交互 rebase 的剩余命令。无 rebase 或非交互 rebase 时拒绝。 |
| | `--autosquash` | 在重放时把 `fixup!`、`squash!`、`amend!` 提交移动并折叠到目标提交。显式 `--autosquash` 不再走「无需变基」捷径。 |
| | `--no-autosquash` | 不折叠 `fixup!`/`squash!`/`amend!`，撤销先前的 `--autosquash`（后者生效）。单独使用为 no-op：非交互 rebase 不读取 `rebase.autosquash`。 |
| | `--reapply-cherry-picks` | 显式重放 clean cherry-pick；这与 Libra 默认线性重放行为一致。 |
| | `--autostash` / `--no-autostash` | 重放前保存 tracked index/worktree 变更，分别保持 staged 与 unstaged 层，并在成功或中止后恢复。恢复冲突时先保存为 `stash@{0}` 并警告。最后一个 toggle 生效。 |
| | `--exec <cmd>` | 在每个重放提交后，通过强制 workspace-write、禁网 sandbox 执行可重复 shell 命令。非零退出或超时停止 rebase，`--continue` 重试。 |
| | `--update-refs` / `--no-update-refs` | 原子移动指向重写区间的其他本地分支；排除任何 worktree 已检出的分支。最后一个 toggle 生效。 |
| | `--fork-point` / `--no-fork-point` | 尽可能从 upstream reflog 选重放边界，否则使用普通 merge base。最后一个 toggle 生效。 |
| | `--rerere-autoupdate` / `--no-rerere-autoupdate` | 覆盖本次 rebase 的 rerere 回放暂存：正向标志会暂存回放解法，负向标志保持未暂存；最后出现的标志生效。两者均省略时继承 `rerere.autoUpdate`。rerere 按规范化 hunk 两侧匹配，且只写入干净的三方回放。选择会写入 rebase auxiliary state，因此 `--continue` 使用原始决定。rerere 禁用时二者均为 no-op。 |
| | `--keep-empty` | 保留 start-empty（重放前就为空）的提交而非丢弃。为 Git 兼容性接受的 no-op：Libra 的 rebase 默认就保留空提交。与 `--no-keep-empty` 组成 toggle，last-wins。 |
| | `--no-keep-empty` | 丢弃 start-empty 提交（其 tree 等于父 tree，未引入变更）而非重放。与 `--keep-empty` 组成 toggle。（此项控制*开始*就为空的提交；`--empty=<mode>` 控制 replay 后*变空*的提交。） |
| | `--empty=<mode>` | 如何处理 replay 后*变空*的提交（其变更已在新 base 上）：`drop` 跳过它（HEAD 不前进，并打印 `dropping <sha> <subject> -- patch contents already upstream`），`keep` 保留这个空提交。省略时 Libra **保留**——有意与 Git 不同（Git 默认 drop）；需要 Git 行为请用 `--empty=drop`。该模式会跨冲突 round-trip 到 `--continue`/`--skip`。Git 的 `stop`/`ask`（停下交由你决定）不支持（Libra 非交互 rebase 无 halt-on-empty 续作流）；它们与任何未知值均为用法错误（`LBR-CLI-002`，退出 129）。 |
| `-r` | `--rebase-merges[=<mode>]` | 重放期间保留合并提交拓扑（默认 `no-rebase-cousins`，可选 `rebase-cousins`），生成 `label`/`reset`/`merge` todo 指令（`SAA-08`）。 |
| `-s` | `--strategy=<strategy>` | 选择 rebase 重放使用的合并策略（`ort` 或 `recursive`；`SAA-08`）。 |
| `-X` | `--strategy-option=<option>` | 向合并引擎透传策略选项（`ours` 或 `theirs`；可重复，末次生效；`SAA-08`）。 |
| | `--show-current-patch` | 显示已暂停 rebase 的当前提交/补丁（`REBASE_HEAD`；`SAA-08`）。 |

### 交互式 todo 指令

序列编辑器解析顺序为 `GIT_SEQUENCE_EDITOR` → `sequence.editor` → 普通编辑器链（`GIT_EDITOR` / `core.editor` / `VISUAL` / `EDITOR`）。`--edit-todo` 只改写剩余命令，并附进行中提示。

| 指令 | 缩写 | 含义 |
|---|---|---|
| `pick` | `p` | 使用该提交 |
| `reword` | `r` | 使用该提交并编辑消息 |
| `edit` | `e` | 使用该提交后停下以便 amend |
| `squash` | `s` | 折叠进上一提交并拼接消息 |
| `fixup [-C\|-c]` | `f` | 折叠进上一提交；`-C` 保留本提交消息，`-c` 保留并打开编辑器 |
| `exec` | `x` | 在沙箱中运行行内命令 |
| `break` | `b` | 在此停止，之后用 `libra rebase --continue` |
| `drop` | `d` | 删除该提交 |

`label` / `reset` / `merge` / `update-ref` 行延后（DEFER-02）。

### 选项细节

**`<upstream>`**

开始新的 rebase，将当前分支提交重放到指定 upstream 之上：

```bash
$ libra rebase main
Found common ancestor: abc1234
Rebasing 3 commits from `feature` onto `main`...
Applied: def5678 feat: add parser
Applied: 987abcd feat: add lexer
Applied: 13579bd test: add parser tests
Successfully rebased branch 'feature' onto '1234567'.
```

**`--continue`**

解决冲突并暂存已解决文件后，继续 rebase：

```bash
$ libra rebase --continue
Applied: 987abcd feat: add lexer
Rebasing 1 commits from `feature` onto `1234567`...
Applied: 13579bd test: add parser tests
Successfully rebased branch 'feature' onto '1234567'.
```

**`--abort`**

中止 rebase 并恢复原始分支状态：

```bash
$ libra rebase --abort
Rebase aborted. Restored branch 'feature'.
```

**`--skip`**

跳过当前冲突提交并移动到下一个：

```bash
$ libra rebase --skip
Skipped: 987abcd feat: add lexer
Rebasing 1 commits from `feature` onto `1234567`...
Applied: 13579bd test: add parser tests
Successfully rebased branch 'feature' onto '1234567'.
```

**`--autostash`、`--exec`、`--update-refs` 与 `--fork-point`**

```bash
# 在历史重写前后保存并恢复 tracked 本地变更
libra rebase --autostash main

# 每个重放提交后按顺序运行两个 sandbox 命令
libra rebase --exec 'cargo test' --exec 'cargo clippy' main

# 重定向重写区间内未检出的其他本地分支
libra rebase --update-refs main

# upstream force-move 后通过 reflog 恢复 fork point
libra rebase --fork-point origin/main
```

Exec 命令是用户可控 shell 输入。只有内部 sandbox 能强制 workspace-only 写入且禁止网络时 Libra 才会执行；若所需 backend 不可用，则以 `LBR-CONFLICT-002` fail-closed，并保留可续作的 rebase 状态。workspace 之外的写入永远不会到达宿主文件系统：取决于 sandbox backend，写入要么被拒绝（exec 命令失败），要么落在命令退出即丢弃的 sandbox 私有挂载脚手架中；`/tmp` 在 sandbox 内始终是私有的临时 tmpfs。

## 仓库 hooks

新 rebase（包括 `pull --rebase`）修改本地历史前，`pre-rebase` 会收到
`<upstream> [branch]` 并可阻止操作。
成功重写后，advisory `post-rewrite rebase` 从 stdin 接收排序后的多行
`<old-oid> <new-oid>`。恢复动作不会重新运行 `pre-rebase`。rebase 没有专用
`--no-verify`；只有需要显式绕过策略时才设置 `LIBRA_NO_HOOKS=1`。详见
[仓库 hooks](repository-hooks.md)。

## 常用命令

```bash
# 将当前分支 rebase 到 main
libra rebase main

# Rebase 到特定提交
libra rebase abc1234

# 保存 tracked 本地变更后 rebase
libra rebase --autostash main

# 每个重放提交后运行 sandbox 检查
libra rebase --exec 'cargo test' main

# 重定向重写区间内其他本地分支
libra rebase --update-refs main

# upstream force-move 后恢复 fork point
libra rebase --fork-point origin/main

# 解决冲突后继续
libra rebase --continue

# 中止 rebase
libra rebase --abort

# 跳过有问题的提交
libra rebase --skip

# 交互式 rebase
libra rebase -i main

# 交互 rebase 停下时改写剩余命令
libra rebase --edit-todo

# 使用别名
libra rb main
```

## 人类可读输出

正常 rebase 进度：

```text
Found common ancestor: abc1234
Rebasing 3 commits from `feature` onto `main`...
Applied: def5678 feat: add parser
Applied: 987abcd feat: add lexer
Applied: 13579bd test: add parser tests
Successfully rebased branch 'feature' onto '1234567'.
```

Rebase 期间冲突：

```text
fatal: rebase stopped while applying 987abcd: feat: add lexer

Hint: conflicted files:
Hint:   src/lexer.rs
Hint: resolve conflicts, stage them, then run 'libra rebase --continue'.
Hint: or run 'libra rebase --skip' / 'libra rebase --abort'.
```

已经最新：

```text
Current branch is ahead of upstream. No rebase needed.
```

仅快进场景：

```text
Fast-forwarded branch 'feature' to 'main'.
```

Abort：

```text
Rebase aborted. Restored branch 'feature'.
```

## JSON / Machine 输出

当前，成功的 `rebase <upstream>`、`--abort`、`--continue` 和 `--skip` 输出支持 `--json` 和 `--machine`。CLI/preflight 失败、未解决冲突的 `--continue` 失败，以及结构化 `rebase <upstream>` 冲突停止，都会通过 Libra 标准结构化错误信封渲染。更深层的 replay/conflict-stop 错误分类仍在命令改进计划中作为后续工作跟踪。

开始并完成重放：

```json
{
  "ok": true,
  "command": "rebase",
  "data": {
    "action": "start",
    "status": "completed",
    "branch": "feature",
    "commit": "abc1234...",
    "upstream": "main",
    "onto": "fedcba9...",
    "common_ancestor": "0123456...",
    "replay_count": 1,
    "previous_commit": "def5678...",
    "applied_commits": [
      {
        "original_commit": "0123456...",
        "commit": "abc1234...",
        "subject": "Feature adds file"
      }
    ],
    "remaining": 0
  }
}
```

Fast-forward start 结果使用相同信封，`status: "fast-forwarded"`，`commit` 等于 `onto`，并且没有 `applied_commits`。已经领先 upstream 的分支返回 `status: "already-up-to-date"`。

```json
{
  "ok": true,
  "command": "rebase",
  "data": {
    "action": "abort",
    "status": "aborted",
    "branch": "feature",
    "commit": "abc1234...",
    "previous_commit": "def5678...",
    "restored": true
  }
}
```

解决冲突后 continue：

```json
{
  "ok": true,
  "command": "rebase",
  "data": {
    "action": "continue",
    "status": "completed",
    "branch": "feature",
    "commit": "abc1234...",
    "onto": "fedcba9...",
    "previous_commit": "def5678...",
    "applied_commits": [
      {
        "original_commit": "0123456...",
        "commit": "abc1234...",
        "subject": "Feature modifies conflict.txt"
      }
    ],
    "remaining": 0
  }
}
```

跳过已停止提交（exec 失败后 `skipped_commit` 缺失，因为已重放提交会保留）：

```json
{
  "ok": true,
  "command": "rebase",
  "data": {
    "action": "skip",
    "status": "completed",
    "branch": "feature",
    "commit": "abc1234...",
    "onto": "fedcba9...",
    "previous_commit": "def5678...",
    "skipped_commit": "0123456...",
    "skipped_subject": "Feature modifies conflict.txt",
    "remaining": 0
  }
}
```

## Rebase 状态持久化

Rebase 状态存储在 `rebase_state` SQLite 表中，包含以下字段：

| 字段 | 类型 | 说明 |
|-------|------|-------------|
| `head_name` | TEXT | 正在 rebase 的原始分支名 |
| `onto` | TEXT | 正在 rebase 到其上的提交哈希 |
| `orig_head` | TEXT | Rebase 开始前的原始 HEAD 提交 |
| `current_head` | TEXT | 当前新 base（目前已 rebased 提交的 HEAD） |
| `todo` | TEXT | 剩余待重放提交（换行分隔哈希） |
| `todo_actions` | TEXT | 剩余重放动作（换行分隔的 `pick` / `fixup` / `squash` / `amend`） |
| `done` | TEXT | 已重放提交（换行分隔哈希） |
| `stopped_sha` | TEXT（nullable） | 导致冲突的当前提交 |
| `autosquash` | INTEGER | 当前 rebase 是否折叠 autosquash 提交（`0` 或 `1`） |

`.libra/rebase-aux.json` 是原子且总是 fsync 的恢复 sidecar，保存可重复 exec 命令与 pending 索引、捕获的 update-refs 分支与 rewrite 映射，以及 held autostash 对象 ID。它会跨冲突、exec 失败、进程重启和 `maintenance gc` 存活（GC 把 held OID 当作 fail-closed reachability root）。最终分支移动在单一 SQLite 事务中完成，并在移动前比较捕获的旧 tip；并发分支移动会 fail-closed。任何 worktree 已检出的分支都不会被捕获。只有 refs、worktree/index、sequencer 状态与 autostash 恢复全部进入终态后才删除 sidecar。若 autostash 重放冲突，会先把对象提升到普通 stash 列表，保证本地变更可恢复。

## 设计理由

### 交互式 rebase（`-i` / `--edit-todo`）

`libra rebase -i` 生成 Git 形状的 `git-rebase-todo`，打开 sequence editor（`GIT_SEQUENCE_EDITOR` → `sequence.editor` → 普通编辑器链），并重放 `pick`/`reword`/`edit`/`squash`/`fixup [-C|-c]`/`exec`/`break`/`drop`。`--edit-todo` 只改写进行中交互 rebase 的剩余命令。

`-i` 可与 `--autosquash`（以及 `rebase.autosquash=true`）、`--root`、`--exec`（每个生成的 pick 后插入 `exec <cmd>`）、`--autostash` 与 `-r`/`--rebase-merges`（`SAA-08`，含 `label`/`reset`/`merge` todo 指令与完整 `DEFER-SA-08` 签名暂停恢复）组合。`-i --update-refs` 仍为用法错误（129，D16 / DEFER-02）。

### `--onto`

Git 的 `--onto` 标志允许将提交子集 rebase 到任意 base 上，独立于 upstream 引用。Libra **已支持** `--onto <newbase> [<upstream>] [<branch>]`：把 `<upstream>..HEAD` 区间重放到 `<newbase>` 上，第三个位置参数 `<branch>` 会在 rebase 前先被检出。不带 `--onto` 时，Libra 将从共同祖先到 HEAD 的所有提交 rebase 到指定 upstream 上，覆盖绝大多数 rebase 用例。

### 为什么在 SQLite 中持久化状态？

Git 将 rebase 状态持久化在 `.git/rebase-merge/` 目录中，每个字段一个文件（head-name、onto、orig-head 等）。这种方式脆弱：部分写入可能损坏状态，并发访问没有保护。

Libra 使用 SQLite 持久化 rebase 状态，提供：
- **原子写入**：状态更新是事务性的，防止部分损坏。
- **一致读取**：不会从部分写入文件中产生 torn reads。
- **Schema 演进**：可以通过迁移添加新字段，而不是添加新文件。
- **单一事实来源**：所有元数据位于一个数据库中，简化备份和恢复。

### 这与 Git 和 jj 如何比较？

Git 的 rebase 功能丰富，包含交互模式、autosquash、`--onto`、`--exec`、`--rebase-merges` 等。它是 Git 中最复杂的命令之一，在冲突解决和状态管理方面有大量边缘场景。

jj 采取根本不同的方法：历史默认不可变，没有传统 rebase 命令。虽然存在 `jj rebase`，但它直接作用于修订 DAG，将修订及其后代移动到新父级。冲突记录在提交自身中，而不是停止流程，因此没有 `--continue`/`--abort` 流程。

Libra 提供折中方案：带 conflict-stop 语义的线性 rebase（Git 用户熟悉），同时使用 SQLite-backed 状态持久化以提高可靠性。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|-----------|-------|-----|----|
| Upstream | `<upstream>`（位置参数） | `<upstream>`（位置参数） | `-d` / `--destination` |
| Continue | `--continue` | `--continue` | N/A（冲突存储在提交中） |
| Abort | `--abort` | `--abort` | `jj op undo` |
| Skip | `--skip` | `--skip` | N/A |
| Interactive | `-i` / `--interactive` 与 `--edit-todo` | `-i` / `--interactive`、`--edit-todo` | N/A |
| Onto | `--onto <newbase>` | `--onto <newbase>` | 带 `-s` / `--source` 的 `-d` |
| Root | `--root [--onto <newbase>] [<branch>]` | `--root [--onto <newbase>] [<branch>]` | N/A |
| Exec | 支持；可重复、强制 workspace-write/禁网 sandbox、失败可续作 | `--exec <cmd>` | N/A |
| Autosquash | 支持（`--autosquash`） | `--autosquash` | N/A |
| Autostash | 支持 `--autostash` / `--no-autostash`；tracked 变更跨 sequencer 停止保持 held | `--autostash` / `--no-autostash` | N/A |
| Update refs | 支持；排除已检出分支，并原子比较捕获 tip 后移动 | `--update-refs` / `--no-update-refs` | N/A |
| Fork point | 支持 upstream reflog 选点与 merge-base 回退 | `--fork-point` / `--no-fork-point` | N/A |
| Rerere 自动暂存 | 两个标志均覆盖回放暂存（last-wins）；省略时继承 `rerere.autoUpdate` | `--rerere-autoupdate` / `--no-rerere-autoupdate` | 选择跨 `--continue` 保持 |
| Rebase merges | `-r` / `--rebase-merges[=rebase-cousins\|no-rebase-cousins]`（`SAA-08`） | `--rebase-merges` | 默认行为 |
| Keep empty | `--keep-empty`（no-op；默认已保留）/ `--no-keep-empty`（丢弃 start-empty 提交） | `--keep-empty` / `--no-keep-empty` | 默认保留空提交 |
| Empty mode | `--empty=<drop\|keep>`（become-empty；默认 **keep**） | `--empty=<drop\|keep\|stop>`（默认 drop） | N/A |
| Force rebase | 不支持 | `--force-rebase` | N/A |
| Branch | `<branch>`（第三个位置参数） | `<branch>`（第三个位置参数） | `-s` / `--source` |
| Revision set | 不支持 | N/A | `-r` / `--revisions` |
| 状态持久化 | SQLite 数据库 | `.git/rebase-merge/` 目录 | 不适用 |

注意：jj 在 rebase 期间不会因冲突停止。相反，冲突会 materialize 到提交内容中，并可稍后解决，因此不需要 `--continue`/`--abort`/`--skip`。

其余仍不支持的交互选项以 `LBR-UNSUPPORTED-001` 拒绝（`-r`/`--rebase-merges`，D16）。线性历史使用 `libra rebase -i`。

## 错误处理

`execute_safe` 与 replay 控制对 CLI、状态、冲突、sandbox 和 durable-sidecar 失败返回标准结构化 `CliError` 信封。

| 场景 | StableErrorCode | 退出码 | 行为 |
|----------|-----------------|------|----------|
| 不是 libra 仓库 | `LBR-REPO-001`（RepoNotFound） | 128 | 以 repo-not-found 消息报错 |
| 缺少 upstream | `LBR-CLI-002`（CliInvalidArgument） | 129 | 来自 clap 的用法错误 |
| Upstream ref 无法解析 | `LBR-CLI-003`（CliInvalidTarget） | 129 | 报告 ref 无效的错误 |
| 没有进行中 rebase 却 `--continue` | `LBR-REPO-003`（RepoStateInvalid） | 128 | 报告没有进行中 rebase |
| `--continue` 仍有未解决冲突 | `LBR-CONFLICT-001`（ConflictUnresolved） | 128 | 报告冲突必须用 `libra add <file>` 暂存 |
| 没有进行中 rebase 却 `--abort` | `LBR-REPO-003`（RepoStateInvalid） | 128 | 报告没有进行中 rebase |
| 没有进行中 rebase 却 `--skip` | `LBR-REPO-003`（RepoStateInvalid） | 128 | 报告没有进行中 rebase |
| `--skip` 但没有已停止或待处理提交 | `LBR-REPO-003`（RepoStateInvalid） | 128 | 报告没有可跳过提交 |
| 空或包含 NUL 的 `--exec` 命令 | `LBR-CLI-002`（CliInvalidArguments） | 129 | 在创建 rebase 状态或修改 worktree 前拒绝 |
| 重放输入中存在需要裁决的 `160000` gitlink（submodule） | `LBR-UNSUPPORTED-001`（Unsupported） | 128 | 在 autostash、aux sidecar、HEAD detach 与任何状态写入之前拒绝 |
| Exec 失败、超时或强制 sandbox 不可用 | `LBR-CONFLICT-002`（ConflictOperationBlocked） | 128 | Rebase 保持可续作；修复后 `--continue`，或 `--skip` 剩余 exec 命令 |
| Autostash 重放冲突 | warning；held 对象提升为 `stash@{0}` | 0 | Rebase 完成且本地变更不丢失；检查 stash |
| Update-refs 分支被并发移动 | `LBR-IO-002`（IoWriteFailed） | 128 | Ref 事务回滚，rebase 保持可续作 |
| 找不到共同祖先 | 待定类型映射 | 128 | Legacy text 错误，拒绝 rebase 无关历史 |
| 提交重放期间冲突 | 待定类型映射 | 128 | Rebase 停止，状态已保存，提示用户解决 |
| 无法创建 rebased 提交 | 待定类型映射 | 128 | 带提交详情的 legacy text 错误 |
| 无法更新分支引用 | 待定类型映射 | 128 | 带 ref 更新详情的 legacy text 错误 |

重写后的提交统一经过 ChangeRevisionBuilder，继承 sidecar 中的稳定
Change ID，并记录类型化的 `rebase` predecessor 边；不会向 Git commit 注入 Change ID header。

## Issue #477 notes

仍不支持的交互入口返回 `LBR-UNSUPPORTED-001`
交互式 rebase 的 todo 指令表


## `--onto <rev>...` 对称基点上下文（Wave AC `CSR2-10`）

- `rebase [-i] --onto <rev>... [<upstream>] [<branch>]` 在指定 `<branch>` 时按 `<branch>` 上下文解析三点对称 merge base；当存在零个或多个 merge base 时 fail-closed 并报 `"need exactly one merge base"`。

## Wave AG 补充说明（`GIC-07`、`LSD-27`）

- 在 rebase 检出切换时执行 `post-checkout` 钩子（`TC-0421`、`TC-0422`；`GIC-07` / `#686`）。
- SQLite 与 Redb 双后端 reflog 写入遵守 `GIT_REFLOG_ACTION`，输出与 Git 完全一致的 rebase `%gs` 消息，并支持 `--apply` 兼容模式（`LSD-27` / `#1040`）。

## Wave AH 补充说明（`CSN-04`）

- **非 UTF-8 `i18n.commitEncoding` / `i18n.logOutputEncoding` 保留（`#762`）**：在 `rebase`、冲突中断、`COMMIT_EDITMSG` 与 `rebase --continue` 全流程中保留 `encoding <charset>` 头及非 UTF-8 提交消息并按输出编码转码（`t3434` / `TC-2333`）。
