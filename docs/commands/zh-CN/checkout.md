# `libra checkout`

显示当前分支、切换到已有分支、创建并切换到新分支，或通过显式 `--` 兼容形式恢复路径。
与 `git checkout` 的常见分支操作和显式路径恢复兼容。

## 概要

```
libra checkout [-f | --force | -m | --merge] [<branch>]
libra checkout -
libra checkout -b <name> [--track[=direct|inherit] | --no-track] [<start-point>]
libra checkout -B <name> [--track[=direct|inherit] | --no-track] [<start-point>]
libra checkout --track <remote>/<branch>
libra checkout --orphan <new-branch> [<start-point>]
libra checkout [<tree-ish>] [--] <pathspec>...
libra checkout [<tree-ish>] --pathspec-from-file=<file> [--pathspec-file-nul]
libra checkout (--ours | -2 | --theirs | -3) [--no-overlay] [--] <pathspec>...
libra checkout -p [<tree-ish>] [--] [<pathspec>...]
```

## 说明

分支检出的干净度预检使用显式 `text`/`eol` clean 比较，等价 CRLF/LF 内容不会造成假脏拒绝。工作区写回同时应用共享 smudge 转换，遵循 `text`/`eol` 属性及 `core.autocrlf`/`core.eol`（`text=auto`/`autocrlf=true` 保留二进制内容），真实编辑仍受保护。`text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

`libra checkout` 是一个 Git 兼容表面，内部委托给 `switch` 和 `restore`。它支持最常见的 `git checkout` 模式：显示当前分支、切换到已有分支、用 `-` 返回上一个 checkout 目标、用 `-b` 从 HEAD 或显式 start-point 创建新分支、用 `-B` 从 HEAD 或显式 start-point 强制创建/重置分支、用 `--orphan` 创建 unborn orphan 分支、自动跟踪远程分支，以及在存在显式 `--` 分隔符时恢复路径。

在本地分支或 detached checkout 中，包括显式创建/重置分支（`-b` / `-B`），Libra 不管理子模块内容。如果目标需要移除或替换已跟踪的 gitlink（模式 `160000`），且对应目录非空，命令会在更改 HEAD、分支引用、reflog、索引或工作树前以 `LBR-CONFLICT-002` 拒绝。`--force` 也不能绕过此检查。请先将目录内的文件安全移到其他位置，再重试。Libra 创建的空目录占位符可以正常移除。这是 Libra 的保护边界；Git 的默认 checkout 则可能保留非空子模块目录。对于普通已跟踪目录（例如 `destdir/`），当目录内所有条目都将被切换移除时，普通 `checkout` 允许用目标跟踪文件替换非空目录，若目录内存在未跟踪文件则以 `LBR-CONFLICT-002` 拒绝并保留内容；`checkout --force` 会清理 `destdir/` 中的残留条目并替换为目标文件。

`libra checkout -` 与 `switch -` 共享当前 worktree 的 HEAD 导航历史。本地分支来源跟随该分支当前 tip；detached 来源返回 reflog 中保存的完整 commit ID。重复执行会在两个目标间切换；缺少记录、最新来源分支已删除或记录损坏时，会在移动 HEAD 或更改索引/工作树前 fail-closed。

该命令存在的目的是让从 Git 迁移的开发者可以使用熟悉的肌肉记忆。对于新工作流，优先使用 `libra switch`（分支操作）和 `libra restore`（文件操作），它们提供更丰富的错误消息、结构化 JSON 输出和更清晰的语义。

当 checkout 一个本地不存在的裸分支名时，Libra 会与 `switch` 和 Git 一致地执行全远端 DWIM 匹配：当恰好唯一匹配某个远程跟踪分支（或由 `checkout.defaultRemote` 消歧选中）时，直接以本地已有远程跟踪引用创建并追踪本地分支，不再执行 `pull`（`--json` 中 `pulled: false`）。若多个远端均有同名远程跟踪分支且未被 `checkout.defaultRemote` 消歧，`checkout <name>` 会以 `LBR-CONFLICT-002`（`'<name>' matched multiple (<N>) remote tracking branches`）失败，不再回退为 pathspec 覆盖同名文件；如需显式恢复文件，请使用 `checkout -- <name>`。

普通 `checkout HEAD` 为无副作用操作，保留被普通文件替换的目录与本地编辑并保持 `HEAD` 附着在当前分支。传入 `--force`（`-f`）会丢弃已跟踪修改、删除挡路的普通文件或前导目录符号链接（不触碰符号链接目标），并在删除目标树中缺失的路径时逐组件检查、绝不经前导符号链接删除外部内容。

路径恢复**有、无** `--` 分隔符都可以，与 Git 一致：

- `libra checkout <path>`：当 `<path>` 不是分支/tag/提交、但命中已跟踪的索引条目时，按 Git 的消歧规则从索引恢复该路径；包含仓库根目录与子目录中的 `.`（只恢复当前目录下的已跟踪文件、保留未跟踪文件且不触碰引用与 reflog）及目录前缀；能解析为分支的 token 仍然按分支处理。
- `libra checkout <tree-ish> <path>`：从该版本同时恢复索引与工作树。默认 overlay 模式下，每个正向 pathspec 必须命中来源 tree；仅存在于索引的暂存新增路径不能使来源中缺失的路径生效，拒绝时索引与工作树均保持不变。使用 `--no-overlay` 时，命中且缺失于来源的已跟踪路径会从索引与工作树中删除，与 Git 一致。
- `libra checkout -- <path>`：**始终**按路径处理，即使存在同名分支（这正是分隔符的作用）。`--` 后的 pathspec 使用与 `libra restore` 相同的共享 Git 风格匹配器：普通前缀、通配符 pathspec，以及 `:(top)`/`:/`/`:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)`/`:!`/`:^` magic 都会生效；看起来像通配符的 pathspec 也会匹配同名的字面路径或目录前缀。

如果恢复的路径在来源 tree 中是符号链接，Libra 会在支持 symlink 的平台上恢复为真正的 symlink，而不是写入一个普通文件。链接内容按 blob 字节作为目标路径保存；不会跟随或打开该目标。

真正改变状态的 checkout 完成后，advisory `.libra/hooks/post-checkout` 会收到
`<old-oid> <new-oid> <flag>`；分支/detached checkout 的 flag 为 `1`，路径恢复为
`0`。只显示当前分支或 checkout 已在当前的分支时不运行。只有显式绕过策略时才设置
`LIBRA_NO_HOOKS=1`。
详见[仓库 hooks](repository-hooks.md)。

检出分支或路径时会按条目 mode 的权限位物化（`100755` 可执行、`100644` 普通），并受进程 `umask` 约束；替换已存在文件时会清除遗留的可执行位（plan issues/470 FM-01）。

## 选项

当 `core.sparseCheckout=true` 时，`libra checkout` 按 `.libra/info/sparse-checkout` 规则（cone 与 non-cone）仅物化范围内路径并保留范围外条目的 `skip-worktree` 位（Wave AH `CSR2-01` / `CFP-17`）。

| 标志 | 长选项 | 值 | 说明 |
|------|------|-------|-------------|
| | `<branch>` | 位置参数（可选） | 要切换到的目标分支，或表示上一 checkout 目标的 `-`。省略时显示当前分支。 |
| `-b` | | `<name>` | 从 `[<start-point>]` 或当前 HEAD 创建新分支并切换到它。在尚无提交的 unborn orphan 分支上且未给 `<start-point>` 时，只将 unborn `HEAD` 改指向 `<name>` 并保留索引与工作树，原 unborn 分支不留引用。 |
| `-B` | | `<name>` | 从 `[<start-point>]` 或当前 HEAD 强制创建/重置分支并切换到它；已有分支会被重置到该提交，并保留可与目标树安全合并的已暂存/未暂存改动（冲突时以 `LBR-CONFLICT-002` 拒绝）。 |
| | `[<start-point>]` | 位置参数 | 与 `-b`、`-B` 或 `--orphan` 搭配使用的可选提交、标签或分支 |
| | `--orphan` | `<new-branch> [<start-point>]` | 创建 unborn orphan 分支并把 `HEAD` 切到该分支（首个提交无 parent）。不带 `<start-point>` 时保留当前索引与工作树；带 `<start-point>` 时按起点树填充索引与工作树（无效起点返回 `LBR-CLI-003`），覆盖保护会在已暂存/未暂存/未跟踪冲突时以 `LBR-CONFLICT-002` 拒绝并列出冲突路径，写入中途失败时原子回滚（`LBR-IO-002`）。显式 `-t`/`--track` 在任何状态改变前以 `fatal: '--orphan' cannot be used with '-t'`（`LBR-CLI-002`）拒绝。 |
| `-f` | `--force` | | 即使索引或工作树与 `HEAD` 有差异仍强制切换：丢弃已跟踪修改、删除挡路普通文件或前导目录符号链接（不触碰符号链接目标）、替换含未跟踪文件的非空普通目录（如 `destdir/`），并将未合并冲突阶段消解为 stage 0。删除路径时绝不跟随前导符号链接。与 `-m`/`--merge` 互斥（`LBR-CLI-002`）。 |
| `-m` | `--merge` | | 切换分支时对当前分支、工作树/索引与目标分支执行三方合并。无冲突时直接切换并保留合并结果；有冲突时切换到目标分支、写入冲突标记并在索引记录 stage 1/2/3（可用 `checkout -f <branch>` 消解为 stage 0）。写入失败时原子回滚（`LBR-IO-002`）。与 `-f`/`--force` 互斥（`LBR-CLI-002`）。 |
| `-d` | `--detach` | | 即使目标是分支也在其提交处 detach HEAD。不给目标时在当前 HEAD 处分离，而不是显示当前分支（未诞生 HEAD 拒绝：`You are on a branch yet to be born`，`LBR-REPO-003`，退出码 128）。与 `-b/-B/--orphan` 及 `--pathspec-from-file` 互斥（`LBR-CLI-002`）。普通位置 pathspec（无论是否带 `--`）均在修改状态前以 `fatal: git checkout: --detach does not take a path argument '<path>'`（`LBR-CLI-002`）拒绝。不输出上游追踪状态。 |
| `-t` | `--track` | `[=direct\|inherit]` | 通过 `-b` / `-B` 创建或重置分支时设置上游追踪，或在不带 `-b` / `-B` 时从 `<remote>/<branch>` 自动推导本地分支名并创建切换（如 `libra checkout --track origin/main`）。不带值的 `-t` / `--track` 等同 `--track=direct`（直接追踪起点，本地分支使用 `remote = .`）；`--track=inherit` 复制本地起点分支的上游配置；非法值以 `LBR-CLI-002` 拒绝。显式 tracking 与更新位置 path 联用时，在修改状态前以 `fatal: '--track' cannot be used with updating paths`（`LBR-CLI-002`）拒绝。未显式指定 `--track` 或 `--no-track` 时按 `branch.autoSetupMerge`（默认 `true`，支持 `always`/`inherit`/`false`/`simple`）决定是否自动配置上游。与 `--no-track` 互覆盖（后出现者生效）。 |
| | `--no-track` | | 创建或重置分支时不设置上游追踪配置，覆盖 `branch.autoSetupMerge` 及更早出现的 `--track`。 |
| | `--ignore-other-worktrees` | | 为 CLI 兼容而接受，但**不会**绕过 Libra 的 other-worktree 安全保护（有意与 Git 不同）：Libra 绝不允许同一共享分支在两个 worktree 同时 checkout。单 worktree 仓库中为静默 no-op；存在真实冲突时 checkout 仍被拒绝。 |
| | `--progress` | | 显示进度状态。为 Git 兼容而接受（包括 `--quiet --progress` 组合）；no-op，Libra 的 checkout 从不渲染进度条。与 `--no-progress` 互为最后出现者生效。 |
| | `--no-progress` | | 不显示进度条。接受式 no-op：Libra 的 checkout 从不渲染进度条。与 `--progress` 互为最后出现者生效。 |
| | `--pathspec-from-file` | `<file>` | 从 `<file>` 读取 pathspec 列表替代命令行位置参数（`--pathspec-from-file=-` 从标准输入读取；空标准输入退出 0 且不改动仓库）。默认按行分隔，配合 `--pathspec-file-nul` 时按 NUL 分隔；复用 `restore` 的共享有界读取器（单次输入上限 16 MiB / 16,777,216 字节、最多 100,000 条目，超限在修改仓库前以 `LBR-IO-001` fail-closed）。与 `--detach`、`-p`/`--patch`、位置 pathspec 及 `-b`/`-B`/`--orphan` 互斥（`LBR-CLI-002`）。 |
| | `--pathspec-file-nul` | | 将 `--pathspec-from-file`（文件或 `-` 标准输入）中的条目按 NUL 字节而非换行符分隔。必须与 `--pathspec-from-file` 联用（单独使用返回 `the option '--pathspec-file-nul' requires '--pathspec-from-file'`，`LBR-CLI-002`）。 |
| | `--overlay` | | 以 overlay 模式检出路径（默认行为，对齐 Git）：仅创建或更新源树中存在的路径，保留源树中缺失的已跟踪路径。与 `--no-overlay` 互为最后出现者生效。与 `-p`/`--patch` 同用（`options '-p' and '--overlay' cannot be used together`）或用于切换分支时以 `LBR-CLI-002` 拒绝。 |
| | `--no-overlay` | | 关闭 overlay 模式：从工作树与索引中移除源树中缺失的已跟踪路径。`checkout --no-overlay <tag>` 会将轻量 tag 与附注 tag（无论是否带 `--`）剥离解析为目标提交/源树，以支持通配符 pathspec 恢复并删除源树缺失的已跟踪路径；未知 tag 以 `LBR-CLI-003` 拒绝。与 `--ours`/`--theirs` 联用时，从工作树删除缺失所选冲突阶段的路径。与 `--overlay` 互为最后出现者生效。用于切换分支时以 `LBR-CLI-002` 拒绝。 |
| `-2` | `--ours` | | 对匹配的未合并路径从未合并索引写出 stage #2（ours）到工作树，保持索引未合并状态。与 `--theirs`、`<tree-ish>`、`-b`、`-B`、`--orphan`、`--detach` 及 `-p`/`--patch` 互斥（`LBR-CLI-002`）。 |
| `-3` | `--theirs` | | 对匹配的未合并路径从未合并索引写出 stage #3（theirs）到工作树，保持索引未合并状态；配合 `--no-overlay` 时删除无 stage #3 版本的路径。与 `--ours`、`<tree-ish>`、`-b`、`-B`、`--orphan`、`--detach` 及 `-p`/`--patch` 互斥（`LBR-CLI-002`）。 |
| `-p` | `--patch` | | 交互式按 hunk 检出（`checkout -p`）。不给 `<tree-ish>` 时仅从索引恢复所选 hunk 到工作树；给出 `<tree-ish>`（含 `HEAD` 或任意提交）时同步更新索引与工作树。与 `-b`、`-B`、`--orphan` 互斥（`LBR-CLI-002`）。 |
| | `--auto-advance` | | patch 模式下每次决策后自动前进到下一 hunk/文件（默认行为）。与 `--no-auto-advance` 互覆盖（后出现者生效）；未带 `-p` 时按 Git 语义接受。 |
| | `--no-auto-advance` | | patch 模式下在 `y`/`n` 后停留在当前 hunk 并启用 `>`/`<` 文件导航。与 `--auto-advance` 互覆盖（后出现者生效）；未带 `-p` 时以 `LBR-CLI-002` 拒绝。 |
| `-U` | `--unified` | `<n>` | 在 patch 模式下使用 `<n>` 行上下文生成 hunk（默认 3，支持 `-U0`）。未带 `-p`/`--patch` 时以 `LBR-CLI-002` 拒绝。 |
| | `--inter-hunk-context` | `<n>` | 在 patch 模式下当相邻 hunk 扩展上下文后的间隔不超过 `<n>` 行时将其合并为一个 hunk（复用 `libra diff` 的同一 hunk 合并实现）。未带 `-p`/`--patch` 时以 `LBR-CLI-002` 拒绝。 |
| | `[<tree-ish>] [--] <pathspec>...` | 位置参数 | 用共享 pathspec magic 恢复路径。没有 `<tree-ish>` 时，从索引恢复工作树。带 `<tree-ish>` 时，从该来源同时恢复索引和工作树。`--` 分隔符可省略；给出 `--` 时强制按路径解释。 |

### 标志示例

```bash
# 显示当前分支
libra checkout

# 切换到已有本地分支
libra checkout main

# 返回上一个 checkout 目标
libra checkout -

# 创建并切换到新分支
libra checkout -b feature-x
libra checkout -b fix-123 abc1234

# 强制创建（或重置）并切换到当前 HEAD 或 start-point
libra checkout -B feature-x
libra checkout -B feature-x main

# 创建 unborn orphan 分支；首个提交无 parent
libra checkout --orphan fresh-start

# 自动跟踪远程分支（创建本地分支、设置 upstream、pull）
libra checkout feature

# 从索引恢复路径到工作树
libra checkout -- src/main.rs

# 从 HEAD 恢复路径到索引和工作树
libra checkout HEAD -- src/main.rs

# 恢复 Rust 文件，但排除生成文件
libra checkout -- ':(glob)src/*.rs' ':(exclude)src/generated.rs'

# 从 HEAD 恢复已跟踪符号链接
libra checkout HEAD -- link-to-target
```

## 常用命令

```bash
libra checkout                         # 显示当前分支
libra checkout main                    # 切换到已有本地分支
libra checkout -                       # 返回上一个 checkout 目标
libra checkout feature-x               # 切换到其他分支
libra checkout -b feature-x            # 创建并切换到新分支
libra checkout -b fix-123 abc1234      # 从 start-point 创建并切换
libra checkout -B feature-x            # 强制创建或重置分支并切换
libra checkout -B feature-x main       # 将分支重置到 start-point 并切换
libra checkout --orphan fresh-start    # 创建 unborn 分支；首个提交无 parent
libra checkout -- file.txt             # 从索引恢复文件到工作树
libra checkout HEAD -- file.txt        # 从 HEAD 恢复文件到索引 + 工作树
libra checkout HEAD -- link-to-target  # 恢复已跟踪符号链接本身
libra --json checkout main             # 结构化兼容输出
libra checkout --quiet main            # 切换时不输出信息性 stdout
```

## 人类可读输出

默认人类模式将结果写到 `stdout`。

显示当前分支：

```text
Current branch is main.
```

显示 detached HEAD：

```text
HEAD detached at abc1234d
```

切换到已有分支时，`Switched to branch '<name>'` 输出到 `stderr`；若目标分支已配置上游（含 `remote = .` 本地上游），会在 `stdout` 输出与 `libra status` 同口径的追踪状态段：

```text
# stderr:
Switched to branch 'main'

# stdout（示例）:
Your branch is up to date with 'origin/main'.
Your branch is behind 'origin/main' by 1 commit, and can be fast-forwarded.
  (use "libra pull" to update your local branch)
Your branch and 'origin/main' have diverged,
and have 1 and 1 different commits each, respectively.
  (use "libra pull" if you want to integrate the remote branch with yours)
```

`--detach` 与 `--quiet` 不输出追踪状态段；`--json` 保持单个合法 JSON 对象；上游引用缺失（gone）时仍正常完成分支切换。

创建并切换到新分支：

```text
Switched to a new branch 'feature-x'
```

当 `-b` 或 `-B` 搭配 start-point 使用时，创建/重置后的分支会成为当前 symbolic `HEAD`（`refs/heads/<branch>`）；Libra 不会在操作成功后把仓库留在 detached HEAD。

创建并切换到 unborn orphan 分支：

```text
Switched to a new branch 'fresh-start'
```

执行 `checkout --orphan` 后，`HEAD` 是指向 `refs/heads/<branch>` 的 symbolic ref，但首个用户提交前该分支 ref 还不能解析。索引和工作树会保留上一分支的状态；首个提交没有 parent。如果同名分支已存在，Libra 会拒绝命令，不会删除或移动它。

自动跟踪远程分支：

```text
branch 'feature' set up to track 'origin/feature'.
Switched to a new branch 'feature'
```

Libra 直接基于本地已有远程跟踪引用创建分支并设置上游（支持非 `origin` 远端及 `checkout.defaultRemote` 消歧），不执行 `pull`。

已经在目标分支上（no-op）：

```text
Already on main
```

路径恢复：

```text
Updated 1 path(s) from HEAD
```

`--quiet` 会抑制所有 `stdout` 输出。

## 结构化输出（JSON）

`checkout` 为兼容表面支持 `--json` 和 `--machine`。`--json` 输出普通命令信封；`--machine` 以一行 NDJSON 输出同一信封。嵌套的 `restore`、branch-upstream 和 pull 输出会被抑制，因此 stdout 只包含 checkout 结果。

切换到已有本地分支的示例：

```json
{
  "ok": true,
  "command": "checkout",
  "data": {
    "action": "switch",
    "previous_branch": "main",
    "previous_commit": "abc1234...",
    "branch": "feature-x",
    "commit": "def5678...",
    "short_commit": "def5678a",
    "switched": true,
    "created": false,
    "pulled": false,
    "already_on": false,
    "detached": false,
    "tracking": null
  }
}
```

| Action | 何时输出 |
|--------|--------------|
| `show-current` | 不带分支的 `libra checkout` |
| `already-on` | 目标分支已经 checkout |
| `switch` | Checkout 已有本地分支 |
| `create` | `checkout -b <branch> [<start-point>]`、`checkout -B <branch> [<start-point>]` 或 `checkout --orphan <new-branch> [<start-point>]` |
| `track` | 从唯一匹配的本地远程跟踪引用（或 `checkout.defaultRemote`）创建本地分支，不执行 pull |
| `restore-paths` | 显式 `checkout [<tree-ish>] -- <pathspec>...` 路径恢复 |

远程 auto-track 输出会设置 `created: true`、`pulled: false`，并包含 `tracking.remote` 和 `tracking.remote_branch`。

对于 `checkout --orphan`，`action` 为 `create`，`created` 为 `true`，`branch` 是 unborn 分支名，首个用户提交创建分支 ref 前 `commit` / `short_commit` 为 `null`。

对于更丰富的分支工作流，`libra switch --json ...` 仍是首选结构化命令。对于文件工作流，`libra restore --json ...` 仍是首选；checkout path 模式只是 Git 兼容别名。

路径恢复示例：

```json
{
  "ok": true,
  "command": "checkout",
  "data": {
    "action": "restore-paths",
    "previous_branch": "main",
    "branch": "main",
    "switched": false,
    "restore": {
      "source": "HEAD",
      "worktree": true,
      "staged": true,
      "restored_files": ["src/main.rs"],
      "deleted_files": []
    }
  }
}
```

## 设计理由

### 为什么将 checkout 保留为兼容命令？

Git 肌肉记忆根深蒂固。使用 `git checkout` 多年的开发者会本能地输入 `libra checkout main`。Libra 不强制立即改变心智模型，而是提供 `checkout` 作为薄包装，处理最常见模式。这降低了采用门槛，同时文档会推荐并鼓励 `switch`/`restore` 拆分。

该命令有意将文件恢复放在 Git 的显式 `--` 分隔符之后。普通 `libra checkout <name>` 仍是分支模式；`libra checkout -- <path>` 和 `libra checkout <tree-ish> -- <path>` 是对应 `restore` 操作的兼容别名。

### 可见兼容表面（C5 之后）

`checkout` 作为兼容表面暴露在顶层帮助（`libra --help`）中；它**不再隐藏**。从 Git 迁移的新用户可以毫不意外地找到它，但帮助横幅和命令索引都会将日常用法引导到 `switch`（分支导航）和 `restore`（文件恢复）。`switch` 和 `restore` 提供：

- 类型化的命令特定错误枚举和稳定错误码
- 结构化 JSON 输出（`--json` / `--machine`）
- 拼写错误时的模糊分支建议
- 显式语义（不会在“切换分支”和“恢复文件”之间产生歧义）

### 为什么远程分支 DWIM 直接使用本地引用而不自动 pull？

当 `libra checkout feature` 在所有已配置远端中唯一命中某个远程跟踪分支（或经 `checkout.defaultRemote` 消歧选中）且本地尚无 `feature` 分支时，会直接以本地已有远程跟踪提交创建跟踪分支而不执行 `pull`（`--json` 中 `pulled: false`），与 Git DWIM 行为一致：

- **离线可复现**：checkout 不会隐式联网或推进远程跟踪引用。
- **多远端支持**：支持非 `origin` 远端（如 `upstream/feature`），多远端歧义时以 `LBR-CONFLICT-002`（`'<name>' matched multiple (<N>) remote tracking branches`）fail-closed，不回退为 pathspec。
- **显式同步**：需要更新远程跟踪引用时显式运行 `libra fetch` / `libra pull`。

## 参数对比：Libra vs Git vs jj

| 功能 | Git | Libra | jj |
|---------|-----|-------|----|
| 显示当前分支 | `git branch --show-current` | `libra checkout`（无参数） | `jj log -r @` |
| 切换分支 | `git checkout main` | `libra checkout main` | `jj edit <rev>` |
| 上一个 checkout 目标 | `git checkout -` | `libra checkout -` | N/A |
| 创建并切换 | `git checkout -b feature` | `libra checkout -b feature` | `jj new` + `jj branch create` |
| 从提交创建 | `git checkout -b fix abc1234` | `libra checkout -b fix abc1234` | `jj new abc1234` + `jj branch create fix` |
| 强制创建 / 重置分支 | `git checkout -B feature main` | `libra checkout -B feature main` | N/A |
| 自动跟踪远程 | `git checkout feature`（创建 tracking） | `libra checkout feature`（按本地远程跟踪引用创建 tracking；支持 `checkout.defaultRemote`） | N/A |
| 恢复文件 | `git checkout -- file` | `libra checkout -- file`（优先 `libra restore file`） | `jj restore` |
| 从修订恢复文件 | `git checkout HEAD -- file` | `libra checkout HEAD -- file`（优先 `libra restore --source HEAD -S -W file`） | `jj restore --from <revision>` |
| Detach HEAD | `git checkout <commit>` / `git checkout --detach <branch>` | `libra checkout <commit>` / `libra checkout -d`/`--detach <branch>` | `jj edit <rev>` |
| 跟踪远程分支 | `git checkout -t`/`--track <remote>/<branch>` | `libra checkout -b <new> --track <start-point>`（远程 start-point 默认跟踪；显式 `--track` 也可跟踪本地分支） | N/A |
| 结构化输出 | 无 | 分支兼容动作支持 `--json` / `--machine` | `--template` |

交互式 patch 模式（`-p`/`--patch`）及其导航选项（`--auto-advance` / `--no-auto-advance`）均已支持；未带 `-p` 时 `--no-auto-advance` 以 `LBR-CLI-002` 拒绝，`--auto-advance` 按 Git 语义接受。

## 错误处理

`checkout` 对 checkout 自身失败使用类型化 `CheckoutError`，并委托 path restore 失败给 `restore`，同时保留稳定错误码。

| 场景 | 稳定代码 | 消息 | 退出码 |
|----------|-------------|---------|------|
| 脏工作树（未暂存或已暂存更改） | `LBR-REPO-003` | "local changes would be overwritten by checkout" | 128 |
| 未跟踪文件会被覆盖 | `LBR-CONFLICT-002` | "local changes would be overwritten by checkout" | 128 |
| 本地分支/detached 切换（包括显式 `-b` / `-B` 创建/重置分支）需要移除或替换已跟踪 gitlink 的非空目录 | `LBR-CONFLICT-002` | "refusing to replace non-empty worktree directory '{path}'"；请先将目录内文件安全移到其他位置再重试。 | 128 |
| 内部分支被阻止 | `LBR-CLI-003` | "checking out '{name}' branch is not allowed" | 128 |
| 创建内部分支被阻止 | `LBR-CLI-003` | "creating/switching to '{name}' branch is not allowed" | 128 |
| 找不到分支（无远程匹配） | `LBR-CLI-003` | "path specification '{name}' did not match any files known to libra" | 129 |
| 没有可解析的上一 checkout 目标 | `LBR-CLI-003` | "no previous checkout target is available" | 129 |
| 读取上一 checkout reflog 失败 | `LBR-IO-001` | "failed to read the current worktree HEAD reflog: ..." | 128 |
| 上一 checkout 记录损坏或目标 commit 不可读 | `LBR-REPO-002` | "the current worktree HEAD navigation record is invalid: ..." | 128 |
| Path 模式中 pathspec 不匹配 | `LBR-CLI-003` | "pathspec '{path}' did not match any files" | 128 |
| patch 或 `--pathspec-from-file` 与 `-b`/`-B`/`--orphan` 组合 | `LBR-CLI-002` | "checkout path mode cannot be combined with {flag}" | 128 |
| `--detach` 与位置 path 组合 | `LBR-CLI-002` | "git checkout: --detach does not take a path argument '{path}'" | 128 |
| `--orphan` 与显式 tracking 组合 | `LBR-CLI-002` | "'--orphan' cannot be used with '-t'" | 128 |
| 显式 tracking 与更新 paths 组合 | `LBR-CLI-002` | "'--track' cannot be used with updating paths" | 128 |
| `-b`/`-B`/`--orphan` 同时给出 start point 与额外 path | `LBR-CLI-002` | "Cannot update paths and switch to branch '{name}' at the same time." | 128 |
| `-b`/`-B` 的 start point 不是 commit | `LBR-CLI-003` | "'{start-point}' is not a commit and a branch '{name}' cannot be created from it" | 128 |
| 当前分支（no-op） | N/A | 打印 "Already on {branch}" 并成功 | 0 |
| 分支存储查询失败 | `LBR-IO-001` | "failed to resolve checkout target: {detail}" | 128 |
| 分支引用损坏 | `LBR-REPO-002` | "failed to resolve checkout target: {detail}" | 128 |

unborn orphan 上的 checkout 只有在 index 与已跟踪工作树已经等于既有附着分支的提交、且没有会被目标覆盖的未跟踪路径时，才能回到该分支。index 不一致、已跟踪工作树被改过、checkout --detach、裸提交和 tag 仍以退出码 128 和 LBR-REPO-003 拒绝，并且不移动 HEAD。会被目标覆盖的未跟踪文件仍以退出码 128 和 LBR-CONFLICT-002 拒绝，HEAD 留在 orphan，文件内容保持不变。

## Issue #477 notes

仍不支持的交互入口返回 `LBR-UNSUPPORTED-001`
不带目标的 `--detach` 在当前提交处分离


> `clone --separate-git-dir` 指针布局：当 `<worktree>/.libra` 是 `gitdir:` 指针文件时，本命令在任何索引、`HEAD` 或 ref 写入之前以 `LBR-UNSUPPORTED-001` 拒绝。该布局下只放行 `status`、`log`、`cat-file`、无参数 `branch` 列表、`alternates list`、`clone`、`upgrade`、`ui`、`login`、`whoami`、`logout` 与 `completions`。

`checkout -b <branch> A...B`（或右侧省略的 `A...`，以 `HEAD` 补全）以唯一最佳 merge-base 为起点；零个或多个最佳 merge-base 时以 `LBR-CLI-003` 失败，且不创建分支、不改变 HEAD。

operation snapshot 对任一前导分量为符号链接的已跟踪路径按缺失处理，不沿链接遍历；末级符号链接按链接目标字节计算 blob。

## 同名 unborn orphan 重建

同名 unborn orphan 使用 -f 时清空索引。当前位于 unborn 分支 `<same>` 时，`checkout -f --orphan <same>` 退出 0，通过 `write_atomic` 原子清空索引（index 为符号链接时 fail-closed 拒绝），保持 `HEAD` unborn 且分支名不变，工作树文件字节完整保留并变为未跟踪。

同名 unborn orphan 不使用 -f 时清空索引。当前位于 unborn 分支 `<same>` 时，`checkout --orphan <same>` 复用同一重建路径：退出 0、原子清空索引、保持 `HEAD` unborn 与原分支名、保留工作树文件。已提交同名分支仍以 `LBR-CONFLICT-002`（退出 128）拒绝，普通新名称 `checkout --orphan <new-name>` 继续保留原索引。


## Wave AC 补充说明（`CSR2-04`、`CSR2-11`、`CSR2-12`、`CFP-05`）

- `checkout -p` / `--patch` 跳过远端跟踪分支 DWIM 猜测，始终按 tree-ish 或 pathspec 解析参数（`CSR2-04`）。
- 远端跟踪分支 DWIM 歧义遵循 `advice.checkoutAmbiguousRemoteBranchName`（默认输出 Git 风格 `hint:` 提示；`CFP-05`）。
- 目标与当前提交相同时，`checkout -B`、`--detach` 与 `-b` 保留已暂存与未暂存的本地改动（`CSR2-11`）。
- 在 unborn `HEAD` 上，当索引与 `<start-point>` 一致时允许执行 `checkout -b/-B <new> <start-point>`（`CSR2-12`）。

## Wave AD 补充说明（`RBT-04`、`RBT-08`、`CSR2-13`）

- 支持指向非 `refs/heads/*` 的符号 `HEAD` 及对应检出（`RBT-04` / `TC-0347`）。
- `-b`、`-B` 与 `--orphan` 中即使上一个分支已被删除仍展开 `@{-1}`（`RBT-08`）。
- 支持自定义 `remote.<name>.fetch` 的 DWIM refspec，以及 `checkout <branch> --` 显式分隔不回退为 pathspec（`CSR2-13`）。
## Wave AF 补充说明（`CSR2-03`、`CSR2-06`、`CSR2-07`、`CSR2-08`）

- **未出生 `--detach` 与 `--orphan` 修复（`CSR2-03` / `#676`）**：修复未出生 `checkout --detach` 的目录/文件冲突（`TC-0322`）并对齐未出生 `checkout --orphan` 分支列表（`TC-1787`）。
- **长驻 `filter-process` 协议（`CSR2-06` / `#705`）**：支持 Git `filter.<driver>.process` 长驻 smudge/clean 过滤器协议。
- **并行 checkout worker（`CSR2-07` / `CSR2-08`）**：支持 `checkout.workers` / `checkout.thresholdForParallelism` 并输出 `GIT_TRACE2_EVENT` `["git", "checkout--worker"]` 追踪事件。

## Wave AH 补充说明（`CSR2-01`、`CSR2-09`、`CFP-17`）

- **递归子模块检出（`CSR2-09` / `#718`）**：新增 `--recurse-submodules` / `--no-recurse-submodules`（末次生效；回退读取 `submodule.recurse`），递归分离检出已初始化的 `160000` 子模块并在子模块脏工作树上默认 fail-closed（`--force` 可覆盖，`TC-0398`）。
- **`post-checkout` hook 对齐（`CSR2-09` / `#718`）**：向仓库 hook 进程同时导出 `GIT_DIR` 与 `GIT_WORK_TREE`（连同 `LIBRA_DIR`/`LIBRA_WORK_TREE`），覆盖未出生与已提交 `checkout -b`（`TC-0399`）。
- **稀疏检出感知物化（`CSR2-01`、`CFP-17`）**：解除旧 CLI 稀疏守卫，遵循 `.libra/info/sparse-checkout` 规则并保留 cone 外路径的 `skip-worktree` 位，避免触发不必要的 promisor 拉取。
