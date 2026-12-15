# `libra reset`

移动 `HEAD`，并根据所选模式重置索引或工作树。

## 概要

```
libra reset [--end-of-options] [<target>] [--soft | --mixed | --hard | --merge | --keep]
libra reset -p/--patch [<tree-ish>] [--] [<pathspec>...]
libra reset <pathspec>...
libra reset [--end-of-options] [<tree-ish>] [--] <pathspec>...
libra reset [<tree-ish>] --pathspec-from-file=<file> [--pathspec-file-nul]
libra reset --recover --list
libra reset --recover <uuid> [--confirm <path>]
```

## 说明

`libra reset` 将 HEAD 引用移动到目标提交，并可选地重置索引和工作树以匹配目标。五种模式控制影响多少状态：

- **`--soft`**：只移动 HEAD。索引和工作树保持不变，因此旧 HEAD 和目标之间的所有差异都会表现为已暂存更改。适合 squash commits。
- **`--mixed`**（默认）：移动 HEAD 并重置索引。工作树保持不变，因此更改表现为未暂存修改。对于未改动条目，reset --mixed 会把 ctime、mtime、dev、ino 与 size 刷新为 Git index 编码；reset --merge 与 reset --mixed 会使未变路径的 diff-files 为空；真实内容变更仍可见；stat 失败会回滚（非 `NotFound` 错误映射为 `LBR-IO-001` 并以非零码退出，恢复执行前索引与脏工作树）。在 pathspec 形式下，选中 pathspec 在内容、类型与模式一致时刷新；未选中 OID 保持不变；reset pathspec 会刷新未变的未选中条目、保留 assume_valid，并且不跟随被符号链接替换的父目录（非 Unix 遇到符号链接分量则以 `LBR-IO-001` fail-closed）；pathspec 的 stat 或 content 刷新失败返回 LBR-IO-001、退出码非零，并且索引字节保持不变；pathspec 的 racy 刷新失败返回 LBR-IO-001、退出码非零、索引字节保持不变，并且未选中 mode 保持不变。对于模式级门控，--no-refresh 只门控 mixed；hard --no-refresh 与 merge --no-refresh 仍会刷新 stat（`reset --mixed --no-refresh` 整树与 pathspec 下，未被目标树替换的条目保留既有脏 stat，被目标树替换重建的条目写入零 stat）。适合取消暂存文件。
- **`--hard`**：移动 HEAD、重置索引并恢复工作树。所有未提交更改都会被丢弃；工作树恢复后，对于未改动条目，reset --hard 会把 ctime、mtime、dev、ino 与 size 刷新为 Git index 编码，使 `libra diff-files --name-only` 为空；当前索引中存在未合并条目（stage 1–3，例如 modify/delete 冲突）且目标树不含该路径时，工作区中对应文件也会一并删除，不再残留为 untracked（gitlink `160000` 条目仍保持排除）。为防并发写入与崩溃损坏，`--hard` 采用备份优先的平台原子 no-replace 隔离（备份存于 `<gitdir>/info/reset-recovery/<uuid>/backups/`）、逐阶段 fsync 持久化清单（`INTENT`/`BACKED_UP`/`INSTALLED`/`COMMITTED`/`ROLLED_BACK`）、`ScopeLease` 锁内二次核验，以及 Redb 与 SQLite 双后端单事务原子提交 ref CAS + reflog + `operation_journal` 权威回执；检测到并发原地编辑或删后重建时以 `LBR-CONFLICT-002` fail-closed 并保留双方内容，提交后 ref 被外部移动时不回滚也不覆盖后续 ref，隔离备份在显式确认前绝不自动删除。适合完全回到已知状态。
- **`--merge`**：重置 HEAD/index，只更新可安全替换的路径并保留 unstaged 变更；若 target/index 变化会覆盖 unstaged 路径，则在写入前拒绝。未合并路径（合并、cherry-pick、rebase 冲突）会被重置为目标：工作树冲突文件被目标内容替换，目标没有的路径被删除；这是 Git 中止合并的标准用法。对于未改动条目，reset --merge 会把 ctime、mtime、dev、ino 与 size 刷新为 Git index 编码。迁移提示：此前依赖旧行为在工作树保留冲突文件的用户，请在运行 `--merge` 前自行保存。
- **`--keep`**：重置 HEAD/index，但 target 与旧 HEAD 不同的路径只要存在 staged 或 unstaged 本地变更就拒绝；不受影响路径的本地变更会保留。

两个保留模式都会先完整预检，并按不跟随符号链接的方式快照原始 index 字节及受影响工作树条目（含冲突文件的普通文件/可执行位/符号链接/缺失状态）；工作树写入或最终 ref 更新失败时精确恢复，避免部分 reset。工作树遍历绝不跟随 symlink ancestor（包括被 ignore 的 symlink）；不安全写入会失败并 rollback，不会触碰链接目标。逃出工作树或指向 `.libra` 元数据的损坏 index/tree 路径也会被拒绝。

提供 pathspec 时，命令执行有针对性的 mixed reset：只将命名文件在索引中重置为匹配目标 tree-ish（提交、注释标签或树对象如 `HEAD^{tree}`），不移动 HEAD；整树 reset 仍只接受提交目标。这是取消暂存特定文件的主要方式。与 Git 一样，如果第一个裸位置参数是已知路径且不是 revision，`libra reset src/lib.rs` 会按 `HEAD` 目标的 pathspec reset 处理，等价于 `libra reset HEAD -- src/lib.rs`。如果同一个 token 既是 revision 又是文件名（包括未写 `--` 且其后还有 pathspec 时，tree-ish 与工作树文件同名），reset 会拒绝猜测并报歧义（`LBR-CLI-002`，退出码 129）；要把它作为目标 revision，请使用 `libra reset <revision> -- <file>`，要把它作为路径，请使用 `libra reset -- <file>`。Pathspec 与 `--soft`、`--hard`、`--merge`、`--keep` 不兼容。当 pathspec reset 从目标提交或树恢复符号链接时，索引条目会保留 mode `120000`，blob 仍是链接目标字节。普通名称匹配同名条目及其下所有路径（`.` 为当前目录，子目录内相对路径按当前目录解析）；通配符或 `:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)` 规格经共享 pathspec 引擎展开（`--literal-pathspecs` 会将其转为字面），子目录中使用 `:(icase)` 时保持当前目录（cwd）字面前缀、仅对 pathspec 本体折叠大小写。对目标与当前索引（含全部 stage 0–3）中选中的每个路径，其全部冲突阶段都会被目标条目替换，目标没有的路径从索引删除，与 Git 相同；文件与目录互换时会清理冲突的 stage-0 祖先或后代条目，同时保留未选中路径的 stage 1–3 冲突阶段。

### 未出生 HEAD（Unborn HEAD）

当 `HEAD` 未出生（例如新初始化仓库或 `libra switch --orphan <name>` / `libra checkout -f --orphan <name>` 后）且未显式提供目标时：

- `libra reset`（默认 `--mixed`）与 `libra reset --hard` 原子清空索引、保留工作树原文件（变为未跟踪），当前分支名与未出生 `HEAD` 保持不变。人类输出保持 Git 静默；`--json`/`--machine` 沿用现有 schema，`commit`、`short_commit`、`subject` 固定为 `""`，`previous_commit` 为 `null`，`files_unstaged` 为实际清空条目数，`files_restored` 为 `0`。
- 若 `.libra/index` 是符号链接，则 fail-closed 返回 `LBR-CLI-003`（`refusing to reset index: index is a symbolic link`），不跟随也不修改链接目标。
- `libra reset --soft` 以及显式目标（包括显式 `libra reset HEAD` 与 `libra reset --hard HEAD`）在未出生 `HEAD` 上仍以 `LBR-REPO-003`（退出码 128）拒绝。

### 崩溃恢复与 `--recover`

当被中断的 `libra reset --hard` 在 `<gitdir>/info/reset-recovery/<uuid>.json` 留下未完成恢复清单时，Libra 在前置守卫中以 `LBR-CONFLICT-002`（退出码 128，携带 `operation_id` 与 `manifest_path`）拒绝 `status` 及所有写命令（含 `read-tree`、跨工作树 `worktree remove`/`move` 与 `cloud restore`）：

- `libra reset --recover --list`：只读列出每个恢复清单的 UUID、状态、清单路径与尚未确认的备份路径（恢复未完成时放行）。
- `libra reset --recover <uuid>`：在工作树 `ScopeLease` 下仅幂等恢复或回滚指定 `<uuid>`，收敛外层操作状态并保留隔离备份。
- `libra reset --recover <uuid> --confirm <path>`：仅删除该 `<uuid>` 清单中显式指定的单个隔离备份文件。不存在的 UUID 或不属于该清单的路径返回 `LBR-CLI-003`（退出码 129）；缺少路径、目录前缀或通配符返回 `LBR-CLI-002`（退出码 129），且均不改动任何备份与清单。恢复完成后，`--list` 仍列出未确认备份直至逐个确认删除。

无 pathspec 的整树 reset 仅在结果索引已无未合并冲突阶段时结束已停止的序列项：清除已停止的单提交 cherry-pick 或 revert 状态，使下一次 pick 或 revert 可以正常开始。多提交序列保留剩余提交，并记录被停提交已在此结束；用 `libra cherry-pick --skip`（或 `--quit`）或 `libra revert --skip` 在 reset 目标上应用其余提交；`libra revert --abort` 则恢复 revert 前的 HEAD、索引和已跟踪文件，丢弃之后的已跟踪改动。带 pathspec 的 reset 不改动任何序列状态，进行中的 rebase 与 merge 元数据也不受影响。合并进行中或索引含未合并条目时，整树 `--soft` 与 `--keep` 在任何写入前以 `Cannot do a soft reset in the middle of a merge.` 或 `Cannot do a keep reset in the middle of a merge.`（`LBR-REPO-003`，退出码 128，与 Git 一致）拒绝。`--merge` 会将未合并路径重置为目标并清除冲突阶段，因此也会随之结束已停止的 cherry-pick 或 revert 序列（与 `--mixed`/`--hard` 一致）。若 reset 后读不出索引，也警告并保留状态，不回滚已完成的 reset。其他收尾写入失败时，reset 仍然成功，并在 warning 中指明残留状态。 有过关联工作树的仓库（包括已删除的工作树）中，若公共存储里的 revert 侧车无法证明属于主工作树，reset 会原样保留其字节并成功返回，warning 指向 `libra worktree doctor`；不会删除该证据或替它重新标注属主。

`libra reset -p` 可交互式逐个选择 hunk 撤销暂存：对 `HEAD` 提示 Unstage，对其它提交/tree 提示 Apply，只改索引。`reset -p` 的无效目标以 129 + `LBR-CLI-003` 结束（Git 为 128）。

默认目标是 `HEAD`，因此不带参数的 `libra reset` 等价于取消暂存所有内容。只有 Libra 托管的 AI 分支（`intent`、`traces` 与旧名 `agent-traces`）不能作为目标；`main` 与其它用户分支照常 reset（包括 `main~1`、`main^`、`main@{0}` 等修订后缀与 pathspec 形式）。

`reset --hard` 恢复工作树时会保留 tree 中的文件类型：符号链接会恢复为真正的 symlink，链接 blob 字节作为目标路径写入；若工作树当前位置已有普通文件或已有 symlink，必要时会被替换为目标 symlink。不支持 symlink 的平台会返回明确诊断，而不是把链接目标写入普通文件。

工作树物化按条目 mode 语义执行（plan issues/470 FM-02）：文件按条目权限位创建（`100755`→`0777`、`100644`→`0666`）并受进程 `umask` 约束，经同目录临时文件原子替换；索引/树条目保留 mode（`100755`/`100644`/`120000`）。

带 pathspec 的 reset 会把 intent-to-add 条目（`libra add -N`）从索引中移除，
工作树文件回到未跟踪状态，与 Git 的 `reset <path>` 一致；`libra restore --staged` 同理。

### 裸仓库

在裸仓库（`core.bare=true`）中仅允许 `--soft`：

- `--hard`、`--merge`、`--keep` 在任何写入之前以 `fatal: this operation must be run in a work tree`（`LBR-REPO-003`，退出码 128，与 Git 一致）拒绝。
- `--mixed`、无模式以及 pathspec 形式以 `fatal: mixed reset is not allowed in a bare repository`（`LBR-REPO-003`，退出码 128，与 Git 一致）拒绝。
- `core.bare` 无法解析为布尔值时 fail-closed 报 `LBR-CLI-002`（退出码 129；Git 为 128）；读取失败时报 `LBR-IO-001`（退出码 128）。目标解析错误与 pathspec 模式冲突先于裸仓库检查报告，与 Git 一致。

## 选项

当 `core.sparseCheckout=true` 时，`libra reset` 遵循 `.libra/info/sparse-checkout` 规则，仅物化范围内路径并保留范围外条目的 `skip-worktree` 位（Wave AH `CSR2-01` / `CFP-17`）。

| 标志 | 长选项 | 值 | 说明 |
|------|------|-------|-------------|
| | `<target>` | 位置参数（默认：`HEAD`） | 要重置到的提交、分支或修订表达式 |
| | `--soft` | | 只移动 HEAD；保留索引和工作树 |
| | `--mixed` | | 移动 HEAD 并重置索引；保留工作树（默认） |
| | `--hard` | | 移动 HEAD、重置索引并恢复工作树 |
| | `--merge` | | 重置 HEAD/index，更新安全路径并保留 unstaged 变更 |
| | `--keep` | | 受影响路径有本地变更时拒绝 reset |
| | `<pathspec>...` | 位置参数，可放在 `--` 之后 | 要在索引中重置的特定文件 |
| | `--pathspec-from-file` | `<file>` | 从文件（`-` 为 stdin）读取 pathspec；行模式解码 C 风格引号（与 `libra add` 相同，含 1–3 位八进制与拒绝闭引号后多余字节两处已知差异；格式错误 → `LBR-IO-001`/128，解码为空串 `""` → `LBR-CLI-003`/129、Git 128）；NUL 模式不解码；与 `--patch` 或 CLI pathspec 互斥（`LBR-CLI-002`/128） |
| | `--pathspec-file-nul` | | 使用 NUL 分隔 pathspec（必须与 `--pathspec-from-file` 同用，否则报 `fatal: the option '--pathspec-file-nul' requires '--pathspec-from-file'`、`LBR-CLI-002`/128） |
| | `--refresh` | | 重置后刷新索引 stat（默认；与 `--no-refresh` 互斥，最后出现者生效；#660） |
| | `--no-refresh` | | 跳过 mixed reset 后的索引 stat 刷新（与 `--refresh` 互斥，最后出现者生效；--no-refresh 只门控 mixed；hard --no-refresh 与 merge --no-refresh 仍会刷新 stat） |
| | `--end-of-options` | | 结束选项解析：其后（直到可选的 `--` 之前）的参数一律按位置参数处理，即使以 `-` 开头（适用于 `-` 开头的分支名；错误输出扫描同样在此停止；位于 `--` 之后的 `--end-of-options` 视为普通路径） |
| `-p` | `--patch` | 可选 `[<tree-ish>]` | 交互式逐个选择 hunk 撤销暂存或写回索引；`--[no-]auto-advance` 后者优先 |
| | `--recover` | 可选 `<uuid>` | 检查或恢复被中断的 `reset --hard` 操作（配合 `--list` 或 `<uuid> [--confirm <path>]`） |
| | `--list` | | 配合 `--recover` 列出恢复清单、状态与剩余备份路径 |
| | `--confirm` | `<path>` | 配合 `--recover <uuid>` 删除单个显式指定的隔离备份文件 |
| `-N` | `--intent-to-add` | | 在 mixed reset 中把被移除的路径记录为 intent-to-add 索引条目（`GAW-02`） |
| `-U` | `--unified` | `<N>` | 为 `-p`/`--patch` 生成含 `<N>` 行上下文的 hunk（要求 `-p`；`GAW-02`） |
| | `--inter-hunk-context` | `<N>` | 显示 `-p`/`--patch` 相邻 hunk 之间最多 `<N>` 行上下文（要求 `-p`；`GAW-02`） |
| | `--recurse-submodules` | | reset 时递归更新活动子模块（与 `--no-recurse-submodules` 末次生效；`GAW-02`） |
| | `--no-recurse-submodules` | | reset 时不递归更新子模块（与 `--recurse-submodules` 末次生效；`GAW-02`） |

### 标志示例

```bash
# 取消暂存所有内容（mixed reset 到 HEAD）
libra reset

# 将 HEAD 后退一个提交，保留更改为已暂存
libra reset --soft HEAD~1

# 将 HEAD 后退两个提交，取消暂存更改
libra reset HEAD~2

# 完全回到某个分支 tip，丢弃所有更改
libra reset --hard main

# 保留可安全保留的 unstaged 变更
libra reset --merge HEAD~1

# 受影响路径有本地变更时拒绝
libra reset --keep HEAD~1

# 取消暂存特定文件
libra reset src/lib.rs

# 取消暂存一个看起来像 revision 的文件名
libra reset -- HEAD

# 从显式目标取消暂存特定文件
libra reset HEAD -- src/lib.rs

# 取消暂存多个文件
libra reset src/main.rs src/cli.rs

# 将特定文件重置到先前提交
libra reset abc1234 -- path/to/file.rs

# 从文件批量读取 pathspec
libra reset --pathspec-from-file=paths.txt

# 面向代理的 JSON 输出
libra reset --json --hard HEAD~1

# 交互式逐个选择 hunk 撤销暂存
libra reset -p
```

## 常用命令

```bash
libra reset HEAD~1                    # 移动 HEAD 并将索引重置到上一个提交
libra reset --soft HEAD~2             # 只移动 HEAD，保留索引和工作树
libra reset --hard main               # 将 HEAD、索引和工作树重置到分支 'main'
libra reset --merge HEAD~1            # 保留安全的 unstaged 变更
libra reset --keep HEAD~1             # 受影响路径有本地变更时拒绝
libra reset --hard HEAD               # 同时把已跟踪符号链接恢复为 symlink
libra reset src/lib.rs                 # 将路径取消暂存回 HEAD
libra reset HEAD -- src/lib.rs        # 将路径取消暂存回 HEAD
libra reset --pathspec-from-file=paths.txt   # 从文件读取待取消暂存路径
libra reset --json --hard HEAD~1      # 面向代理的结构化 JSON 输出
libra reset -p                        # 交互式逐个选择 hunk 撤销暂存
```

## 人类可读输出

`--mixed` 或 `--soft` 成功时不输出任何内容（与 Git 一致；无差异的 `--mixed` 静默，有差异的路径清单另行追踪）。仅 `--hard`（以及保持现状的 `--merge`/`--keep`）打印 `HEAD is now at <short> [<subject>]`：

```text
HEAD is now at abc1234 Initial commit
```

Pathspec reset（取消暂存特定文件且至少有一个路径变化时）：

```text
Unstaged changes after reset:
M	path/to/file
```

## 结构化输出（JSON 示例）

完整 reset：

```json
{
  "ok": true,
  "command": "reset",
  "data": {
    "mode": "hard",
    "target_kind": "commit",
    "commit": "abc123def456789012345678901234567890abcd",
    "short_commit": "abc123d",
    "subject": "Initial commit",
    "previous_commit": "def456abc789012345678901234567890abcd1234",
    "files_unstaged": 0,
    "files_restored": 1,
    "pathspecs": []
  }
}
```

Pathspec reset：

```json
{
  "ok": true,
  "command": "reset",
  "data": {
    "mode": "mixed",
    "target_kind": "commit",
    "commit": "abc123def456789012345678901234567890abcd",
    "short_commit": "abc123d",
    "subject": "Initial commit",
    "previous_commit": null,
    "files_unstaged": 2,
    "files_restored": 0,
    "pathspecs": ["src/lib.rs", "src/cli.rs"]
  }
}
```

### Schema 说明

- `target_kind` 取值 `"commit"` 或 `"tree"`。当 pathspec reset 解析到非提交的 tree-ish 目标（例如 `HEAD^{tree}`）时，`target_kind` 为 `"tree"`，`commit` 与 `short_commit` 为 tree OID 及其缩写，`subject` 为空串，`previous_commit` 为 `null`。
- 当 `pathspecs` 非空时，命令只对指定路径执行 mixed reset，不移动 HEAD。
- `previous_commit` 对 pathspec-only reset 为 `null`（HEAD 不移动）。
- `files_restored` 统计由 `--hard`、`--merge` 或 `--keep` 重写/移除的已跟踪文件；same-target clean reset 可报告 `0`。
- `files_unstaged` 统计 mixed/pathspec reset 期间索引条目被重置的文件数。
- `subject` 是目标提交消息的第一行（tree 目标为空串）。

## 设计理由

### 为什么拒绝 pathspec 与 whole-tree 模式组合？

- **`--soft` + pathspecs**：`--soft` 按定义只移动 HEAD，不触碰其他内容。重置单个文件索引条目违背“仅 HEAD”的契约。如果要取消暂存特定文件，请使用默认 mixed 模式：`libra reset file` 或 `libra reset HEAD -- file`。
- **`--hard` + pathspecs**：`--hard` 将整个工作树恢复为匹配目标提交。只选择性恢复一些文件，同时让其他文件处于不同状态，会产生令人困惑的混合状态，既不是“完全 reset”，也不是“仅索引 reset”。对于选择性文件恢复，请使用 `libra restore --source <commit> -- file`。
- **`--merge`/`--keep` + pathspecs**：安全判断把 target、HEAD、index、worktree 视为一个完整 transition；部分路径会改变保护契约，请改用 mixed pathspec reset 或 `libra restore`。

该限制让 pathspec reset 始终是 index-only mixed 操作，而所有工作树模式都是 whole-tree transition。

### 为什么默认 mixed？

Mixed 模式是最安全的通用 reset：它取消暂存更改但不丢弃工作。开发者不考虑模式直接运行 `libra reset HEAD~1` 时，会将更改保留在工作树中作为未暂存修改。这匹配 Git 默认值，并且对最常见用例（取消暂存文件或 amend 提交）来说最不意外。

### `--merge` 与 `--keep`

`--merge` 保护 index→worktree 的 unstaged 变更，在安全时可以丢弃 staged 变更；`--keep` 对旧 HEAD 与 target 不同的路径更严格，staged 或 unstaged 本地变更都会使其拒绝。两者都不会写冲突标记；不安全 transition 在任何 mutation 前以 `LBR-CONFLICT-002` 失败。

## 参数对比：Libra vs Git vs jj

| 功能 | Git | Libra | jj |
|---------|-----|-------|----|
| Mixed reset（默认） | `git reset <target>` | `libra reset <target>` | N/A（jj 没有暂存区） |
| Soft reset | `git reset --soft <target>` | `libra reset --soft <target>` | N/A |
| Hard reset | `git reset --hard <target>` | `libra reset --hard <target>` | `jj restore --from <rev>` |
| 取消暂存文件 | `git reset <file>` / `git reset HEAD -- <file>` | `libra reset <file>` / `libra reset HEAD -- <file>` | N/A（无暂存区） |
| Merge reset | `git reset --merge <target>` | `libra reset --merge <target>` | N/A |
| Keep reset | `git reset --keep <target>` | `libra reset --keep <target>` | N/A |
| 默认目标 | HEAD | HEAD | N/A |
| 结构化输出 | 无 | `--json` / `--machine` | `--template` |
| Pathspec + soft | 拒绝 | 拒绝（`LBR-CLI-002`） | N/A |
| Pathspec + hard | 拒绝 | 拒绝（`LBR-CLI-002`） | N/A |
| Pathspec + merge/keep | 拒绝 | 拒绝（`LBR-CLI-002`） | N/A |
| 失败回滚 | 无 | classic mode 尝试 tree rollback；merge/keep 精确恢复 index/worktree snapshot | N/A（operation log undo） |

`reset -p` 已实现。其余仍不支持的交互选项以 `LBR-UNSUPPORTED-001` 拒绝（D15）。

## 错误处理

| 场景 | 错误码 | 提示 |
|----------|-----------|------|
| 不是 libra 仓库 | `LBR-REPO-001` | "run 'libra init' to create a repository in the current directory." |
| 无效修订 | `LBR-CLI-003` | "check the revision name and try again." |
| AI 托管分支作为目标（`intent`、`traces`、`agent-traces`） | `LBR-CLI-003` | "Libra-managed branches like 'intent' and 'traces' cannot be used as reset targets." |
| `reset -p` 的无效目标以 129 + `LBR-CLI-003` 结束 | `LBR-CLI-003` | Git 为 128 |
| revision/path token 歧义 | `LBR-CLI-002` | "use '--' to separate paths from revisions, like 'libra reset <revision> -- <file>' or 'libra reset -- <file>'." |
| HEAD unborn | `LBR-REPO-003` | "create a commit first before resetting HEAD." |
| 无法解析 HEAD | `LBR-IO-001` | "check whether the repository database is readable." |
| HEAD 引用损坏 | `LBR-REPO-002` | "the HEAD reference or branch metadata may be corrupted." |
| 对象加载失败 | `LBR-REPO-002` | "the object store may be corrupted." |
| 索引加载失败 | `LBR-REPO-002` | "the index file may be corrupted." |
| 索引保存失败 | `LBR-IO-002` | -- |
| HEAD 更新失败 | `LBR-IO-002` | -- |
| 工作树读取失败 | `LBR-IO-001` | -- |
| 工作树恢复失败 | `LBR-IO-002` | -- |
| 无效路径编码 | `LBR-CLI-002` | "rename the path or invoke libra from a path representable as UTF-8." |
| `--soft` 与 pathspec 组合（`fatal: Cannot do soft reset with paths.`） | `LBR-CLI-002` | "--soft only moves HEAD; use --mixed to reset index for specific paths."（退出码 128） |
| `--hard` 与 pathspec 组合（`fatal: Cannot do hard reset with paths.`） | `LBR-CLI-002` | "--hard updates the working tree; omit pathspecs or use --mixed for specific paths."（退出码 128） |
| `--merge`/`--keep` 与 pathspec 组合（`fatal: Cannot do <merge\|keep> reset with paths.`） | `LBR-CLI-002` | "--merge/--keep operate on the whole tree; omit pathspecs or use --mixed for specific paths."（退出码 128） |
| `--merge`/`--keep` 会覆盖本地变更 | `LBR-CONFLICT-002` | "commit or stash the local changes, then retry the reset." |
| Pathspec 不匹配（对齐 Git 退出 0；Wave AD `GAW-02` 已废止 `ADR-RS-12`） | — | 退出码 `0`（无操作） |
| `--pathspec-from-file` 与 `--patch` 组合（`fatal: options '--pathspec-from-file' and '--patch' cannot be used together`） | `LBR-CLI-002` | --（退出码 128） |
| `--pathspec-file-nul` 缺少 `--pathspec-from-file`（`fatal: the option '--pathspec-file-nul' requires '--pathspec-from-file'`） | `LBR-CLI-002` | --（退出码 128） |
| `--pathspec-from-file` 与命令行 pathspec 组合（`fatal: '--pathspec-from-file' and pathspec arguments cannot be used together`） | `LBR-CLI-002` | "provide pathspecs either on the command line or via --pathspec-from-file, not both."（退出码 128） |
| `--pathspec-from-file` 引号格式错误 | `LBR-IO-001` | --（退出码 128） |
| `--pathspec-from-file` 解码为空串 `""` | `LBR-CLI-003` | --（退出码 129；Git 为 128） |
| 裸仓库中运行 `--hard`/`--merge`/`--keep`（`this operation must be run in a work tree`） | `LBR-REPO-003` | --（退出码 128，与 Git 一致） |
| 裸仓库中运行 `--mixed`、无模式或 pathspec 形式（`mixed reset is not allowed in a bare repository`） | `LBR-REPO-003` | --（退出码 128，与 Git 一致） |
| 合并进行中或索引含未合并条目时运行 `--soft`/`--keep`（`Cannot do a <soft\|keep> reset in the middle of a merge.`） | `LBR-REPO-003` | --（退出码 128，与 Git 一致） |
| `core.bare` 无法解析为布尔值 | `LBR-CLI-002` | --（退出码 129；Git 为 128） |
| 读取 `core.bare` 配置失败 | `LBR-IO-001` | --（退出码 128） |
| 回滚失败 | （主错误码） | （主提示） |

Reset 在输出结果后将恢复及清理 warning 写入 stderr，`--json` 和 `--machine` 也如此。成功 JSON schema 不变；指定 `--exit-code-on-warning` 时，有此类 warning 会返回 9，即使 reset 本身已经完成。仅有未合并索引、没有停止的 pick/revert 时，不产生序列恢复 warning。

同一警告输出也适用于 cherry-pick 与 am 内部调用的 reset：既有文件系统清理 warning 在结构化模式下也会显示在 stderr。内部序列状态处理与 warning-exit 计数保持原有行为。

### 暂存文本冲突与 reset 收尾

revert 当前把文本冲突保存为 stage-0 blob。整树 reset 收尾前也检查该次 revert 冲突路径的暂存内容：仍有 `<<<<<<<` 标记或 blob 无法读取时，保留 revert 状态并发出恢复警告。因此即使 `ls-files --unmerged` 为空，`--soft` 也不会丢掉恢复状态。解决并重新暂存内容（或从索引移除路径），或通过 `--mixed`/`--hard` 将索引替换为干净内容后，可以正常收尾。仅工作树中残留的标记不阻止 mixed reset 收尾。本次不改变 revert 的冲突表示及 `--continue` 行为。

## Issue #477 notes

清除进行中的 merge，并把其 autostash 移入 stash 列表
仍不支持的交互入口返回 `LBR-UNSUPPORTED-001`


> `clone --separate-git-dir` 指针布局：当 `<worktree>/.libra` 是 `gitdir:` 指针文件时，本命令在任何索引、`HEAD` 或 ref 写入之前以 `LBR-UNSUPPORTED-001` 拒绝。该布局下只放行 `status`、`log`、`cat-file`、无参数 `branch` 列表、`alternates list`、`clone`、`upgrade`、`ui`、`login`、`whoami`、`logout` 与 `completions`。

reset and restore accept the main branch.

operation snapshot 对任一前导分量为符号链接的已跟踪路径按缺失处理，不沿链接遍历；末级符号链接按链接目标字节计算 blob。`reset --hard` 在工作树存在互指符号链接环时安全处理前导符号链接、不触发 `ELOOP`，且 `reset --hard main` 可干净清理冲突的合并/变基状态（已验证 `t6415#15` 与 `t7512`）。
## Wave AE 补充说明（`MP2-06`）

- 对齐 reset/quit 流程中 autostash 保留的 stderr 提示输出（`TC-1824`、`TC-1825`）。

## Wave AH 补充说明（`CSR2-01`、`CFP-17`、`CSN-04`、`GIC-14`、`GIC-17`）

- **稀疏检出感知重置（`CSR2-01`、`CFP-17`）**：解除旧 CLI 稀疏守卫，遵循 `.libra/info/sparse-checkout` 并保留 cone 外 `skip-worktree` 位。
- **显式 `--work-tree` / `GIT_WORK_TREE` 覆盖 `core.bare=true` 与 `--bare`（`GIC-14`、`GIC-17`）**：`GIT_WORK_TREE=<dir> GIT_DIR=<bare> libra reset --hard` 按 Git `setup.c` 优先级填充 `<dir>`（`TC-2569` / `t7103#7`）；`reset --soft` 在裸仓保持可用，其余模式在无工作树时 fail-closed。
- **提交编码（`CSN-04` / `#762`）**：`HEAD is now at ...` 摘要按 `i18n.logOutputEncoding` 解码输出。
