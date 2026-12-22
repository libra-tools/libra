# `libra switch`

切换分支、创建并切换到新分支，或在特定提交上 detach HEAD。

**别名：** `sw`

## 概要

```
libra switch <branch>
libra switch -
libra switch -c <name> [<start-point>]
libra switch -C <name> [<start-point>]
libra switch --orphan <name>
libra switch -d <commit|tag|branch>
libra switch --track <remote/branch>
libra switch [--guess | --no-guess] <branch>
```

## 说明

干净度预检使用显式 `text`/`eol` clean 比较，等价 CRLF/LF 内容不会导致切换分支时假脏拒绝。工作区写回同时应用共享 smudge 转换，遵循 `text`/`eol` 属性及 `core.autocrlf`/`core.eol`（`text=auto`/`autocrlf=true` 保留二进制内容）；真实本地修改仍保留原有保护。 `text=auto` 同样使用该比较链路，并保留二进制探测和历史 CRLF 索引保护；`--renormalize`、索引读取额度及剩余配置边界见 [add](add.md)。

`libra switch` 是更改分支的主要命令。它会在切换前验证工作树干净，更新 HEAD 和索引，并恢复工作树以匹配目标提交。与作为 Git 兼容表面存在的 `libra checkout` 不同，`switch` 是分支操作的推荐命令。

该命令支持多种模式：切换到已有本地分支（默认）、用 `-` 返回上一个 checkout 目标、用 `-c` 创建新分支、用 `-C` 强制创建或重置分支、用 `--orphan` 创建 unborn 无父提交分支、用 `-d` detach HEAD，以及用 `--track` 跟踪远程分支。当目标分支已经是当前分支时，该命令是 no-op，并完全跳过干净性检查。

Libra 不管理子模块内容。如果切换到分支或 detached 目标需要移除或替换已跟踪的 gitlink（模式 `160000`），且对应目录非空，命令会在更改 HEAD、分支引用、reflog、索引或工作树前以 `LBR-CONFLICT-002` 拒绝。创建/重置分支（`-c` / `-C`）同样受此检查保护，`--force` 也不能绕过。请先将目录内的文件安全移到其他位置，再重试。Libra 创建的空目录占位符可以正常移除。这是 Libra 的保护边界；Git 的默认 checkout 则可能保留非空子模块目录。对于普通已跟踪目录（例如 `destdir/`），当目录内所有条目都将被切换移除时，普通 `switch` 允许用目标跟踪文件替换非空目录，若目录内含未跟踪文件则以 `LBR-CONFLICT-002` 拒绝并保留内容；`switch -f` / `--force` 会删除残留条目并将 `destdir/` 替换为目标文件。

使用 `-f` / `--force` / `--discard-changes` 切换时，Libra 在删除或替换工作树条目之前逐组件检查符号链接：删除目标树中缺失的路径时绝不经前导符号链接删除外部内容，写入目标路径时仅 unlink 挡路普通文件或前导目录符号链接（不触碰其目标）并创建真实目录。

`libra switch -` 会从当前 worktree 的 HEAD reflog 中选择最近一次 `switch` 或 `checkout` 移动的来源。若来源是本地分支，则跟随该分支当前 tip；若来源是 detached HEAD，则使用 reflog 保存的完整 object ID。每次成功移动都会写入新记录，因此重复执行 `switch -` 会在两个目标间来回切换。如果没有导航记录、记录的分支已删除，或最新记录损坏，Libra 会在修改 HEAD、索引或工作树前 fail-closed。

当找不到分支时，会通过 Levenshtein 距离提供模糊分支名建议，帮助捕获拼写错误，而无需精确匹配。

真正改变状态的 switch 完成后，advisory `.libra/hooks/post-checkout` 会收到旧 OID、
新 OID 和 branch flag `1`；already-on no-op 不运行。只有显式绕过策略时才设置
`LIBRA_NO_HOOKS=1`。sandbox 与输出行为见[仓库 hooks](repository-hooks.md)。

切换时会按目标条目的权限位物化并受进程 `umask` 约束：条目为 `100755` 时设置可执行位，为 `100644` 时清除可执行位（plan issues/470 FM-01）。

## 选项

当 `core.sparseCheckout=true` 时，`libra switch` 遵循 `.libra/info/sparse-checkout` 规则，仅物化范围内路径并保留范围外条目的 `skip-worktree` 位（Wave AH `CSR2-01` / `CFP-17`）。

| 标志 | 长选项 | 值 | 说明 |
|------|------|-------|-------------|
| | `<branch>` | 位置参数（可选） | 要切换到的本地分支、表示上一 checkout 目标的 `-`；与 `--detach` 搭配时也可为提交、标签或分支 |
| `-c` | `--create` | `<name>` | 创建新分支并切换到它 |
| `-C` | `--force-create` | `<name>` | 创建新分支或重置已有分支并切换到它；在 unborn `HEAD` 上未给 `<start-point>` 时，将 unborn `HEAD` 改指向 `refs/heads/<name>` 并保留索引与工作树 |
| `-f` | `--force` / `--discard-changes` | | 即使工作树或索引与 `HEAD` 不同仍强制切换，丢弃已跟踪改动、删除挡路普通文件或前导目录符号链接（不触碰符号链接目标）、替换含未跟踪文件的非空普通目录（如 `destdir/`），且删除路径时不跟随前导符号链接 |
| | `--orphan` | `<name>` | 创建 unborn 无父提交分支并切换到它 |
| `-d` | `--detach` | | 在给定提交、标签或分支上 detach HEAD。不给目标时在当前 HEAD 处分离（未诞生 HEAD 拒绝：`You are on a branch yet to be born`，`LBR-REPO-003`，退出码 128） |
| | `--track[=direct\|inherit]` | | 创建本地分支时配置上游跟踪（`direct` 或 `inherit`，默认 `direct`）；遵循 `branch.autoSetupMerge=inherit` 与自定义 `remote.<name>.fetch` DWIM refspec（`CSR2-13`） |
| | `--no-track` | | 即使从远程跟踪分支创建或配置了 `branch.autoSetupMerge` 也不设置上游跟踪（覆盖 `--track`；`CSR2-13`） |
| | `--guess` | | 当 `<branch>` 唯一匹配某个远程跟踪分支时自动创建 tracking 分支（默认；DWIM） |
| | `--no-guess` | | 禁用远程跟踪猜测；要求本地分支或显式 `--track` |
| | `--ignore-other-worktrees` | | 为 CLI 兼容而接受，但**不会**绕过 Libra 的 other-worktree 安全保护（有意与 Git 不同）：Libra 绝不允许同一共享分支在两个 worktree 同时 checkout。单 worktree 仓库中为静默 no-op；存在真实冲突时 switch 仍被拒绝，且拒绝信息会指向 `libra worktree doctor` / `libra worktree repair --confirm` 以处置疑似过期的登记属主。 |
| | `--no-progress` | | 不显示进度条。为对齐 Git 而接受的 no-op：Libra 的 switch 从不渲染进度条。 |

### 标志细节

**`-c / --create <name> [start-point]`**：从 `<start-point>`（省略时为 HEAD）创建名为 `<name>` 的新分支，然后切换到它。会验证名称，检查不存在同名分支，并拒绝保留的内部分支名。

```bash
libra switch -c feature-x              # 从 HEAD 创建新分支
libra switch -c fix-123 abc1234        # 从特定提交创建新分支
libra switch -c release-2.0 main       # 从另一个分支创建新分支
```

**`-C / --force-create <name> [start-point]`**：类似 `--create`，但如果 `<name>` 已存在，会将其 ref 原地重置到 `<start-point>`（省略时为 HEAD），保留分支配置而不是删除并重建。当前分支或已在其他 worktree 检出的分支不能被重置。在尚无提交的 unborn `HEAD` 仓库中不带 `<start-point>` 执行 `libra switch -C <name>` 时，会将 unborn `HEAD` 改指向 `refs/heads/<name>` 并保留索引与工作树，随后的首次提交落在 `<name>` 上。

```bash
libra switch -C feature-x              # 将 feature-x 重置到 HEAD 并切换（或在 unborn HEAD 上切换分支名）
libra switch -C fix-123 abc1234        # 从特定提交重置分支
```

`-c` 或 `-C` 成功后，`HEAD` 会保持为指向创建/重置分支的 symbolic ref（`refs/heads/<name>`），即使提供了 start-point 也是如此。

**`--orphan <name>`**：创建没有父提交历史的 unborn 分支，并把 `HEAD` 切到 `refs/heads/<name>`，但此时尚不创建分支 ref。
与 Git 一致，switch --orphan clears the index and removes tracked worktree files（而 `checkout --orphan` 仍保留索引和工作树），新分支的首个用户提交只包含新暂存的文件。
配合 `-f` / `--discard-changes` 时，switch --discard-changes --orphan clears tracked changes and keeps untracked files（删除前先在 `.libra/switch-orphan-recovery/` 记录受控上限 512 MiB 的恢复快照，中途失败时自动恢复脏字节与原索引）。
未带 `--discard-changes` 时切换前工作树必须干净；第一段为 `.libra` 的路径、符号链接祖先、非空 gitlink 目录与已有同名分支均会 fail-closed 拒绝。

```bash
libra switch --orphan fresh-start      # 创建 unborn 分支；首个提交无 parent
```

**`-d / --detach`**：让 HEAD 直接指向某个提交，而不是分支。适合检查历史状态或从标签构建。

```bash
libra switch --detach v1.0             # 在标签处 detach
libra switch --detach abc1234          # 在提交处 detach
```

**`-`**：返回最近一条 HEAD 导航记录中的上一分支或 detached commit。该快捷方式与 `checkout -` 共享历史，因此任一命令都能切回另一个命令刚离开的目标。

```bash
libra switch topic
libra switch -                         # 返回之前的分支
libra switch -                         # 再返回 topic
```

**`--track`**：查找远程跟踪引用，创建同名本地分支，设置 upstream tracking，并切换到它。与 `--create` 和 `--detach` 冲突。

```bash
libra switch --track origin/main       # 跟踪并切换到远程分支
libra switch --track feature            # 假设 origin/feature
```

**`--guess` / `--no-guess`**：当 `<branch>` 不是已有本地分支，但恰好只有一个远程有同名 tracking 分支时，`--guess`（默认）会创建同名本地分支、设置 upstream，并切换到它；这与 `--track <remote>/<branch>` 的单步行为一致。猜测默认开启，生效优先级为 `--no-guess` > `--guess` > `-c checkout.guess=<bool>` > 持久 `checkout.guess`（默认 `true`），畸形值仍按既有错误 fail-closed。多个远程同名时会以 `LBR-CONFLICT-002`（`'<branch>' matched multiple (<N>) remote tracking branches`，退出码 128）失败，除非 `-c checkout.defaultRemote=<remote>`（同名多次覆盖最后生效；空值 `-c checkout.defaultRemote=` 会遮蔽持久远端并保持歧义退出 128，不回退且不持久化）或持久 `checkout.defaultRemote` 指定一个远程。`libra checkout <branch>` 共享相同的全远端 DWIM 匹配与多远端歧义报错。显式 `remote/branch` 形式（例如 `libra switch origin/main`）不受 guess 影响，仍会提示使用 `--track`。

```bash
libra switch feature                                       # 如果只有 origin 有 feature，则自动 tracking
libra -c checkout.defaultRemote=upstream switch feature    # 单次调用通过 -c 消歧多远端
libra -c checkout.guess=false switch feature               # 单次调用关闭 DWIM 猜测
libra switch --no-guess feature                            # 禁止远程分支猜测
```

## 常用命令

```bash
libra switch main                      # 切换到已有分支
libra switch -                         # 返回上一个 checkout 目标
libra switch -c feature-x              # 创建并切换到新分支
libra switch -c fix-123 abc1234        # 从特定提交创建分支
libra switch -C feature-x              # 重置分支到 HEAD 并切换
libra switch --orphan fresh-start      # 创建 unborn 分支；首个提交无 parent
libra switch --detach v1.0             # 在标签上 detach HEAD
libra switch --track origin/main       # 跟踪并切换到远程分支
libra switch feature                   # 从唯一远程自动创建 tracking 分支（guess）
libra switch --no-guess feature        # 禁用远程分支猜测
libra switch --json main               # 面向代理的结构化 JSON 输出
```

## 人类可读输出

默认人类模式将结果写到 `stdout`。

切换到已有分支：

```text
Switched to branch 'main'
```

创建并切换到新分支：

```text
Switched to a new branch 'feature'
```

在提交上 detach HEAD：

```text
HEAD is now at abc1234
```

已经在目标分支上（no-op）：

```text
Already on 'main'
```

`--quiet` 会抑制所有 `stdout` 输出。

## 结构化输出（JSON 示例）

`libra switch` 支持全局 `--json` 和 `--machine` 标志。

- `--json` 向 `stdout` 写入一个成功信封
- `--machine` 以紧凑单行 JSON 写入相同 schema
- 成功时 `stderr` 保持干净

切换到已有分支：

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "feature",
    "commit": "def5678abc1234901234567890abcdef12345678",
    "created": false,
    "detached": false,
    "unborn": false,
    "already_on": false,
    "tracking": null
  }
}
```

创建并切换到新分支：

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "feature-x",
    "commit": "abc1234def5678901234567890abcdef12345678",
    "created": true,
    "detached": false,
    "unborn": false,
    "already_on": false,
    "tracking": null
  }
}
```

创建 unborn orphan 分支：

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "fresh-start",
    "commit": "0000000000000000000000000000000000000000",
    "created": true,
    "detached": false,
    "unborn": true,
    "already_on": false,
    "tracking": null
  }
}
```

在标签或提交上 detach HEAD：

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": null,
    "commit": "def5678abc1234901234567890abcdef12345678",
    "created": false,
    "detached": true,
    "unborn": false,
    "already_on": false,
    "tracking": null
  }
}
```

跟踪并切换到远程分支：

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "feature",
    "commit": "def5678abc1234901234567890abcdef12345678",
    "created": true,
    "detached": false,
    "unborn": false,
    "already_on": false,
    "tracking": {
      "remote": "origin",
      "remote_branch": "feature"
    }
  }
}
```

### Schema 说明

- `previous_branch` 在切换前 HEAD detached 时为 `null`
- `branch` 在 HEAD 当前 detached（`--detach`）时为 `null`
- `unborn` 仅在 `--orphan` 后为 `true`；首个用户提交创建分支 ref 前，`commit` 为全零 OID
- `already_on` 在目标分支等于当前分支（no-op）时为 `true`
- `tracking` 在 `--track` 或成功 guess 时存在，包含 `remote` 和 `remote_branch`
- `created` 在 `--create`、`--force-create`、`--track` 或 guess 创建/重置本地分支时为 `true`

## 设计理由

### 为什么与 checkout 分离？

Git 的 `checkout` 被过度重载：它切换分支、恢复文件、detach HEAD、创建分支，这些都通过同一命令的不同标志组合完成。这让人类和 AI 代理都难以预测行为。Libra 遵循 Git 自身的现代化路径（Git 2.23 引入），将 `checkout` 拆分为 `switch`（分支操作）和 `restore`（文件操作）。`libra switch` 只处理分支相关状态变更，使行为可预测，错误消息精确。

保持 `switch` 聚焦也简化了结构化输出：每个 `SwitchOutput` 无论操作模式如何都包含相同字段，因此代理无需猜测适用哪个 schema 变体就能解析结果。

### 为什么自动跟踪远程分支？

使用 `--track origin/feature` 时，Libra 会在单个原子操作中自动创建本地分支、设置 upstream tracking 并切换到它。这消除了 `git fetch && git branch feature origin/feature && git branch -u origin/feature feature && git switch feature` 这种多步仪式。对于在 trunk-based 工作流中运行的 AI 代理，将四个命令减少为一个命令意味着更少失败点和更简单的工具编排。

当只提供分支名时（例如 `libra switch --track feature`），`--track` 标志默认使用 `origin` 远程，这匹配最常见的远程设置。

### 为什么有模糊建议？

当找不到分支名时，Libra 会对所有已知分支计算 Levenshtein 距离，并建议编辑距离 2 以内的匹配。这可以捕获常见拼写错误（`faeture` 而不是 `feature`），无需 glob 模式或正则。建议会作为错误输出中的可操作提示出现，减少人类用户和可解析提示文本的 AI 代理的往返。

## 参数对比：Libra vs Git vs jj

| 功能 | Git | Libra | jj |
|---------|-----|-------|----|
| 切换分支 | `git switch main` | `libra switch main` | `jj edit <rev>` |
| 上一个 checkout 目标 | `git switch -` | `libra switch -` | N/A |
| 创建并切换 | `git switch -c feature` | `libra switch -c feature` | `jj new -m "feature"` + `jj branch create feature` |
| 从提交创建 | `git switch -c fix abc1234` | `libra switch -c fix abc1234` | `jj new abc1234` + `jj branch create fix` |
| Detach HEAD | `git switch --detach v1.0` | `libra switch --detach v1.0` | `jj edit <rev>`（始终类似 detached） |
| 跟踪远程 | `git switch --track origin/main` | `libra switch --track origin/main` | N/A（jj 跟踪所有远程） |
| 强制创建 | `git switch -C feature` | `libra switch -C feature` | N/A |
| Orphan 分支 | `git switch --orphan <name>` | `libra switch --orphan <name>` | `jj new root()` |
| 结构化输出 | 无 | `--json` / `--machine` | `--template` |
| 模糊建议 | 无 | 基于 Levenshtein 的 "did you mean" 提示 | 无 |
| 干净状态验证 | 警告但有时继续 | 以可操作错误阻止切换 | 无 dirty state 概念 |

## 错误处理

每个 `SwitchError` 变体都会映射到显式 `StableErrorCode`。

| 场景 | 错误码 | 退出码 | 提示 |
|----------|-----------|------|------|
| 缺少 track 目标 | `LBR-CLI-002` | 129 | "provide a remote branch name, for example 'origin/main'." |
| 缺少 detach 目标 | `LBR-CLI-002` | 129 | "provide a commit, tag, or branch to detach at." |
| 缺少分支名 | `LBR-CLI-002` | 129 | "provide a branch name." |
| 找不到分支 | `LBR-CLI-003` | 129 | "create it with 'libra switch -c {name}'." + 模糊建议 |
| 没有可解析的上一 checkout 目标 | `LBR-CLI-003` | 129 | "switch to another branch or commit first." |
| 读取上一 checkout reflog 失败 | `LBR-IO-001` | 128 | 检查 `.libra/libra.db` 权限后重试。 |
| 上一 checkout 记录损坏或目标 commit 不可读 | `LBR-REPO-002` | 128 | 用 `libra reflog show HEAD` 检查，并删除或修复最新损坏的导航记录。 |
| 得到远程分支 | `LBR-CLI-003` | 129 | "use 'libra switch --track ...' to create a local tracking branch." |
| 找不到远程分支 | `LBR-CLI-003` | 129 | "Run 'libra fetch {remote}' to update remote-tracking branches." |
| 无效远程分支 | `LBR-CLI-003` | 129 | "expected format: 'remote/branch'." |
| 分支已存在 | `LBR-CONFLICT-002` | 128 | "use 'libra switch {name}' if you meant the existing local branch." |
| 内部分支被阻止 | `LBR-CLI-003` | 129 | -- |
| 未暂存更改 | `LBR-REPO-003` | 128 | "commit or stash your changes before switching." |
| 未提交更改 | `LBR-REPO-003` | 128 | "commit or stash your changes before switching." |
| 未跟踪文件会被覆盖 | `LBR-CONFLICT-002` | 128 | "move or remove it before switching." |
| 需要移除或替换已跟踪 gitlink 的非空目录 | `LBR-CONFLICT-002` | 128 | 请先将目录内文件安全移到其他位置再重试；Libra 创建的空目录占位符可以移除。 |
| 状态检查失败 | `LBR-IO-001` | 128 | -- |
| 提交解析失败 | `LBR-CLI-003` | 129 | "check the revision name and try again." |
| 分支创建失败 | `LBR-IO-002` | 128 | -- |
| HEAD 更新失败 | `LBR-IO-002` | 128 | -- |
| 委托（branch/restore） | 原始代码 | 原始 | 原始提示 |

`switch -c <existing-branch>` 当前通过 `DelegatedCli` 保留原始 `branch` 命令冲突契约，因此该路径保持 branch 命令现有错误形状，而不是添加 `SwitchError::BranchAlreadyExists` 提示。

## Issue #477 notes

不带目标的 `--detach` 在当前提交处分离


> `clone --separate-git-dir` 指针布局：当 `<worktree>/.libra` 是 `gitdir:` 指针文件时，本命令在任何索引、`HEAD` 或 ref 写入之前以 `LBR-UNSUPPORTED-001` 拒绝。该布局下只放行 `status`、`log`、`cat-file`、无参数 `branch` 列表、`alternates list`、`clone`、`upgrade`、`ui`、`login`、`whoami`、`logout` 与 `completions`。

## 同名 unborn orphan 边界

switch --orphan 拒绝当前已检出的 unborn 分支，返回 `LBR-CONFLICT-002`（退出码 128）且不修改 `refs/heads`。如需重建当前已检出的同名 unborn 分支，请使用 `libra checkout [--force] --orphan <same>`。


## Wave AC 补充说明（`CFP-05`、`CSR2-11`）

- 远端跟踪分支 DWIM 歧义遵循 `advice.checkoutAmbiguousRemoteBranchName`（默认输出 `hint:` 提示；`CFP-05`）。
- 同提交 `switch`、`switch -c`/`-C` 与 `switch --detach` 保留暂存与未暂存的本地改动（`CSR2-11`）。
## Wave AF 补充说明（`CSR2-06`、`CSR2-07`、`CSR2-08`）

- **长驻 `filter-process` 协议（`CSR2-06` / `#705`）**：切换工作树时遵循 `filter.<driver>.process` 长驻 smudge/clean 过滤器。
- **并行 checkout worker（`CSR2-07` / `CSR2-08`）**：支持并行检出 worker 并输出 `GIT_TRACE2_EVENT` `["git", "checkout--worker"]` 事件。

## Wave AH 补充说明（`CSR2-01`、`CFP-17`）

- **稀疏检出感知切换**：解除旧 CLI 稀疏守卫，`libra switch` 按 `.libra/info/sparse-checkout` 保留 cone 外路径的 `skip-worktree` 位并仅物化范围内条目。
