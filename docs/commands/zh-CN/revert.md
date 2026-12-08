# `libra revert`

回滚一些已有提交。

## 概要

```
libra revert [-n | --no-commit] [-m | --mainline <parent-number>] [-s | --signoff] [--reference | --no-reference]
             [-e | --edit] [--no-edit] [-X <ours|theirs>] [--cleanup=<mode>]
             [--no-rerere-autoupdate] [--json] [--quiet] <commit>...
libra revert --continue
libra revert --skip
libra revert --abort
```

## 说明

`libra revert` 会创建一个新提交，用于撤销指定提交引入的更改。与会重写历史的 `reset` 不同，`revert` 对共享分支是安全的，因为它保留原始提交，并在其上方添加一个新提交。

该命令通过计算目标提交与其父提交之间的 diff，然后将该 diff 的逆应用到当前工作树和索引来工作。如果结果状态干净，会记录一个新提交，消息格式为 `Revert "<original subject>"`。

当逆向更改与后续历史都修改了同一路径时，内容合并与 `libra merge`
共用该路径的 `merge` gitattribute 与 `merge.default` 回退。内建支持
`text`、`binary`、`union`；未知名称回退 `text`。union 在每个重叠区域
依次保留 current 与要恢复的 parent 内容；binary driver 冲突保留完整
current 文件，不插入文本标记。

revert 提交使用当前 author 与 committer 身份/日期，并在创建提交时遵循与 `libra commit` 相同的 `GIT_AUTHOR_*` 与 `GIT_COMMITTER_*` 环境变量规则。生成的 subject 来自目标提交剥离签名后的消息正文，因此嵌入的 `gpgsig` 块不会被当作原始 subject。

回滚 root 提交（没有父提交的提交）会产生空树，实际效果是撤销初始提交的更改。

该命令可在分支或 detached HEAD 上运行（revert 提交写到 detached HEAD 本身）。它接受一个或多个提交引用，按给定顺序依次回滚（每个各自生成一个 revert commit）；冲突会停止该序列，用 `libra revert --continue` 收尾、`libra revert --skip` 跳过当前提交，或 `libra revert --abort` 撤销。当冲突中断多提交回滚时，其后仍待处理的提交会被记住，并在 `--continue`/`--skip` 续作序列时自动回滚。`-n/--no-commit` 与 `-m/--mainline` 仅适用于单个提交。

新的 revert 在索引存在未合并条目时拒绝开始：在解析任何目标、写入索引、工作树、引用或 `revert-state.json` 之前，以 exit 128 与 `LBR-CONFLICT-001` 退出，并列出最多 10 条未合并路径（Git 以 `your index file is unmerged` 拒绝）。逐条解决后 `libra add`，或用 `libra reset --hard` 放弃冲突，然后重新执行 revert；该拒绝不写 revert state，`--continue`、`--skip`、`--abort` 对它不适用。

已停止的 revert 不会比它所在的工作树活得更久：之后的 reset 会结束已停止的单提交 revert（在清除索引冲突阶段后），下一次 revert 可以正常开始。解决冲突后再执行一次之后的 commit 会结束已停止的单提交 revert。多提交序列保留剩余提交并记录被停提交已结束：`--continue` 不会重新提交已在序列外结束的停止项，而是继续 revert 剩余提交。`libra revert --abort` 仍会将 HEAD、索引和已跟踪文件恢复到 revert 前的状态，丢弃之后的已跟踪改动（包括 reset 选择的目标）。

工作树物化按条目 mode 语义执行（plan issues/470 FM-02）：文件按条目权限位创建（`100755`→`0777`、`100644`→`0666`）并受进程 `umask` 约束，经同目录临时文件原子替换；索引/树条目保留 mode（`100755`/`100644`/`120000`）。

不带 `-n`/`--no-commit` 时，若索引与 `HEAD` 的树不同（已暂存的新增、修改或删除），`revert` 会在任何写入前拒绝：退出码 128、`LBR-CONFLICT-001`，人读信息为 `your local changes would be overwritten by revert`，且不写入 revert 状态。`-n`/`--no-commit` 不受此限制，可从这样的索引开始。

## 选项

### `-n`, `--no-commit`

将逆向更改应用到索引和工作树，但**不**创建新提交。当你想检查结果，或在提交前调整更改时，这很有用。`--no-commit` 仅适用于单个提交，给定多个提交时会被拒绝。

```bash
# 暂存 revert 但不提交
libra revert -n abc1234

# 查看发生了什么变化
libra diff --cached

# 使用自定义消息提交
libra commit -m "revert abc1234 with adjustments"
```

### `<commit>...`（位置参数，必需）

要回滚的一个或多个提交引用，按给定顺序应用。每个可以是完整 SHA-1 哈希、缩写哈希、分支名、`HEAD`，或任何解析为提交的引用。（仅在 `--continue`/`--skip`/`--abort` 时位置参数可省略。）

```bash
# 回滚最近一次提交
libra revert HEAD

# 按哈希回滚
libra revert abc1234

# 回滚某个分支指向的提交
libra revert feature-branch
```

### `--json`

输出机器可读 JSON，而不是人类可读文本。见下方[结构化输出](#结构化输出-json-示例)。

### `--quiet`

抑制所有人类可读输出。退出码仍然表示成功或失败。

### `-e`, `--edit`

在提交前于编辑器中打开自动生成的 revert 消息（`Revert "<subject>"`），编辑器级联与 `commit` 相同（`$GIT_EDITOR`、`core.editor`、`$VISUAL`、`$EDITOR`）。编辑后的消息会剥离 `#` 注释行并去除首尾空行；结果为空则中止 revert。与 Git 不同，Libra 的 revert 默认**不**打开编辑器——`--edit` 为显式选用。冲突时 `--edit` 会被记住，故 `--continue` 也会打开编辑器。与 `--no-edit` 互斥。

```bash
libra revert HEAD --edit
```

### `--no-edit`

接受自动生成的 revert 消息（`Revert "<subject>"`）而不启动编辑器——这是 Libra 的默认行为，故为对齐 Git 接受的 no-op。要在提交前编辑消息，请用 `-e`/`--edit`（与本标志互斥）。

### `-X <ours|theirs>`、`--strategy-option=<ours|theirs>`

仅对反向三方合并中重叠的冲突 hunk 选择一侧：`ours` 为当前 HEAD，`theirs` 为被 revert 提交选定的父提交（期望的 inverse 侧）；clean inverse hunk 仍会应用。该参数可重复，最后一个值生效；add/add 与 modify/delete 冲突选择对应整侧。有效值会随冲突 sequencer 状态保存。

### `--cleanup=<mode>`

用 `strip`、`whitespace`、`verbatim`、`scissors` 或 `default` 清理生成的（或经 `--edit` 修改的）revert 消息。无编辑器时 `default`/`scissors` 按 `whitespace` 处理；有编辑器时按所选模式执行注释清理或 scissors 截断。非法 mode 会在任何 sequencer action 前以 `LBR-CLI-002`（退出 129）拒绝。mode 会写入 `revert-state.json`，因此 conflict → `--continue` 保持相同策略。

### `--no-rerere-autoupdate`

不更新 rerere（reuse recorded resolution）索引。为对齐 Git 而接受的 no-op：Libra 无 rerere，无可更新。（Git 的 `--rerere-autoupdate` 未公开。）

## 常用命令

```bash
# 回滚最近一次提交
libra revert HEAD

# 按哈希回滚特定提交
libra revert abc1234

# 回滚但不自动提交（用于编辑或组合）
libra revert -n HEAD

# 保留当前冲突 hunk，同时应用其余 clean inverse hunk
libra revert -X ours abc1234

# 为 AI 代理或脚本输出 JSON
libra revert --json HEAD
```

## 人类可读输出

使用自动提交（默认）进行 revert 时：

```
[def5678] Revert commit abc1234
```

不使用自动提交（`-n`）进行 revert 时：

```
Changes staged for revert. Use 'libra commit' to finalize.
```

## 结构化输出（JSON 示例）

```json
{
  "command": "revert",
  "data": {
    "reverted_commit": "abc1234abcdef1234567890abcdef1234567890ab",
    "short_reverted": "abc1234",
    "new_commit": "def5678abcdef1234567890abcdef1234567890ab",
    "short_new": "def5678",
    "no_commit": false,
    "files_changed": 3
  }
}
```

使用 `--no-commit` 时，`new_commit` 和 `short_new` 为 `null`：

```json
{
  "command": "revert",
  "data": {
    "reverted_commit": "abc1234abcdef1234567890abcdef1234567890ab",
    "short_reverted": "abc1234",
    "new_commit": null,
    "short_new": null,
    "no_commit": true,
    "files_changed": 3
  }
}
```

## 设计理由（为什么不同于 Git/jj）

### 多个提交（`<commit>...`）

`libra revert <commit1> <commit2> ...` 按给定顺序依次回滚一系列提交，每个相对前一次结果各自生成一个 revert commit。若序列中某次 revert 冲突，操作就此停止；已完成的保留，其后仍待处理的提交会被记住。随后用 `libra revert --continue` 收尾冲突项（解决后）、`libra revert --skip` 丢弃当前提交，或 `--abort` 撤销；`--continue` 与 `--skip` 会在收尾前自动回滚被记住的待处理提交。注意 `-n/--no-commit` 与 `-m/--mainline` 仅适用于单个提交，给定多个提交时会被拒绝。

### 合并提交支持（`--mainline`）

Git 的 `--mainline <parent-number>` 会选择合并提交的某个父提交，用于计算逆向 diff。Libra 已支持：回滚合并提交时**必须**用 `-m/--mainline <parent-number>` 指定主线父提交（相对该父提交的树计算合并引入的变更），生成的 revert commit 仍只记录单个父提交（当前 HEAD）。对非合并提交传 `-m`、或对合并提交省略 `-m`，均以 exit 128 失败。

### 冲突处理（`--continue`、`--skip`、`--abort`）

冲突的 revert 会向工作树写入三方冲突标记（`<<<<<<< HEAD` / `>>>>>>> parent of <abbrev7> (<subject>)`；`merge.conflictStyle=diff3` 时祖先标签为 `<abbrev7> (<subject>)`），把 revert 状态记录到 `revert-state.json`，并返回 `LBR-CONFLICT-001`。随后解决冲突并运行 `libra revert --continue` 收尾、`libra revert --skip` 丢弃当前提交继续，或 `libra revert --abort` 恢复 revert 前状态。

1. **显式、对代理友好的错误。** 报告具体路径与错误码，便于代理以编程方式解决冲突并续作。
2. **可预测的状态。** revert 状态集中在单个 `revert-state.json` 文件，而非散落的隐式标记。
3. **序列感知。** 当冲突中断多提交回滚时，其后仍待处理的提交会存入状态文件（`remaining`），故 `--continue`（解决后）与 `--skip`（丢弃当前提交）都会自动完成序列其余部分。`--skip` 在无剩余提交时仅清理状态、不创建提交。

### 冲突模型（三方合并）

Libra 的 revert 以路径级三方合并应用逆向更改。结果无歧义时干净更新文件；与后续更改重叠时，向工作树写入标准冲突标记，把未合并状态与 revert 进度记录到 `revert-state.json`，并返回 `LBR-CONFLICT-001`。随后解决标记并运行 `libra revert --continue`、用 `libra revert --skip` 跳过当前提交，或 `libra revert --abort` 撤销。
文本冲突与 merge/cherry-pick 共用 `merge.conflictStyle`：默认 `merge` 风格重新 diff 双方 postimage；`diff3` 加入完整 `||||||| <abbrev7> (<subject>)` ancestor 块；`zdiff3` 保留该块并把共同前后缀移到 marker 外。未知风格只会在内容合并仍有冲突、确需渲染时于索引或工作树写入前失败；干净合并不会被无关的呈现配置阻断。所有可识别输入行尾均为 CRLF 时 marker 行也使用 CRLF，否则使用 LF。binary driver 仍保留完整当前文件且不写 marker。

## 参数对比：Libra vs Git vs jj

| 参数 | Git | jj | Libra |
|-----------|-----|-----|-------|
| 位置提交 | `git revert <commit>...` | N/A（使用 `jj backout`） | `libra revert <commit>...`（多个，按序回滚） |
| No-commit 模式 | `--no-commit` / `-n` | N/A | `--no-commit` / `-n` |
| 接受默认消息 | `--no-edit` | N/A | `--no-edit`（接受式 no-op；Libra 默认不打开编辑器——用 `-e`/`--edit` 选用） |
| 不更新 rerere | `--no-rerere-autoupdate` | N/A | `--no-rerere-autoupdate`（接受式 no-op；无 rerere） |
| 编辑消息 | `-e`/`--edit` | N/A | `-e`/`--edit`（在生成消息上打开编辑器；与 Git 不同，Libra 默认不打开，需显式选用） |
| Mainline 父提交 | `--mainline <n>` / `-m <n>` | N/A | `--mainline <n>` / `-m <n>`（合并提交必需） |
| 冲突后继续 | `--continue` | N/A | `--continue`（解决冲突后；自动续作剩余提交） |
| 中止进行中操作 | `--abort` | N/A | `--abort`（恢复 revert 前状态） |
| 跳过当前提交 | `--skip` | N/A | `--skip`（丢弃冲突提交，继续序列） |
| 策略 | `--strategy <s>` | N/A | 不支持 |
| 策略选项 | `-X <option>` | N/A | `-X ours/theirs`（可重复，last-wins，仅偏向冲突 hunk） |
| 消息清理 | `--cleanup=<mode>` | N/A | `strip`/`whitespace`/`verbatim`/`scissors`/`default`；跨冲突续作保存 |
| GPG 签名 | `--gpg-sign` / `-S` | N/A | 不支持（计划中） |
| JSON 输出 | N/A | N/A | `--json` |
| Quiet 模式 | `--quiet` | N/A | `--quiet` |
| 变更文件数量 | N/A | N/A | 包含在 JSON 输出中 |

**注意：** jj 使用 `jj backout -r <rev>` 作为 `git revert` 的等价操作。它会创建一个新提交，该提交是目标修订的逆。

## 错误处理

| 代码 | 条件 | 提示 |
|------|-----------|------|
| `LBR-REPO-001` | 不在 libra 仓库内 | 使用 `libra init` 初始化或进入仓库 |
| `LBR-REPO-003` | `--continue` 时之后的 reset 已结束该停止的 revert | 用 `libra revert --skip` 消化剩余提交，或用 `libra revert --abort` 恢复 revert 前状态（丢弃之后的已跟踪改动） |
| `LBR-CLI-003` | 无法解析提交引用 | 使用 `libra log` 查找有效提交引用 |
| `LBR-CLI-002` | 合并提交缺 `-m`、对非合并提交传 `-m`、父编号越界、非法 `--cleanup`，或 `-e`/`--edit` 下未配置编辑器、编辑器中止或消息为空 | 合并提交传有效 `-m <父编号>`；cleanup 使用 `strip`/`whitespace`/`verbatim`/`scissors`/`default`；`--edit` 需配置编辑器并保存非空消息 |
| `LBR-CONFLICT-001` | 文件已被后续提交修改，产生冲突 | 解决冲突后 `libra revert --continue`、用 `libra revert --skip` 跳过当前提交，或 `libra revert --abort` 取消 |
| `LBR-CONFLICT-001` | 索引已有未合并条目时新的 revert 被拒绝（不写 revert state） | 逐条解决并 `libra add`（或用 `libra reset --hard` 放弃）后重新执行 revert；`--continue`/`--skip`/`--abort` 不适用 |
| `LBR-REPO-002` | apply/continue/skip/abort 期间索引损坏或不可读 | 修复或恢复 `.libra/index`；revert state 会保留以便重试恢复 |
| `LBR-IO-001` | 无法加载对象（提交、树、blob） | 检查仓库完整性 |
| `LBR-IO-002` | 无法保存对象、索引或更新 HEAD | 检查文件系统权限和仓库可写性 |

### 暂存文本冲突与 reset 收尾

revert 当前把文本冲突保存为 stage-0 blob。整树 reset 收尾前也检查该次 revert 冲突路径的暂存内容：仍有 `<<<<<<<` 标记或 blob 无法读取时，保留 revert 状态并发出恢复警告。因此即使 `ls-files --unmerged` 为空，`--soft` 也不会丢掉恢复状态。解决并重新暂存内容（或从索引移除路径），或通过 `--mixed`/`--hard` 将索引替换为干净内容后，可以正常收尾。仅工作树中残留的标记不阻止 mixed reset 收尾。本次不改变 revert 的冲突表示及 `--continue` 行为。

## Issue #477 notes

--continue 不会重新提交已在序列外结束的停止项
冲突标记以「parent of」加缩写提交标注被 revert 的一侧

## Wave AD 补充说明（`SAA-05`）

- 支持 `--reference` / `--no-reference`（末次生效）与 `revert.reference` 配置，使用 Git `reference` 风格（`<abbrev> (<subject>, <date>)`）生成 revert 提交消息而非完整哈希。
- 发生冲突时写入 `MERGE_MSG` 默认 revert 消息，使冲突后直接执行 `libra commit -a` 可自动沿用默认消息。
- 支持 `libra revert -` 作为 `@{-1}` 的快捷写法。
## Wave AE 补充说明（`PLM-07`）

- 冲突时输出与 Git 对齐的 `error: could not revert <short>... <subject>` 并返回退出码 `1`。
- `--no-commit`（`-n`）冲突不写入持久化 sequencer 状态（`REVERT_HEAD`）。

## Wave AG 补充说明（`GIC-04`）

- 文本 revert 冲突时写入未合并索引阶段 1/2/3，使 `libra status` 正确列出未合并路径（不再误入 `staged.deleted`）并输出 `You are currently reverting commit <short-oid>.` 状态提示（`TC-2804`；`GIC-04` / `#638`）。
