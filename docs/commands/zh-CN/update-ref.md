# `libra update-ref`

安全地更新、创建或删除 `HEAD`、`refs/heads/*`、`refs/tags/*` 或 `refs/remotes/*`，支持可选的比较并交换（compare-and-swap）—— `git update-ref` 的聚焦子集。ref 读取、CAS 校验、写入/删除与 reflog 写入全部在单个权威事务（或 Redb 原子 CAS）内完成，失败时原子回滚。

## 用法

```
libra update-ref [-m <reason>] [--create-reflog] [--no-deref] <ref> <newvalue> [<oldvalue>]
libra update-ref -d [-m <reason>] [--no-deref] <ref> [<oldvalue>]
libra update-ref --stdin [-z] [--no-deref] [--create-reflog] [-m <reason>]
```

## 说明

`update-ref` 将 `<ref>` 指向 `<newvalue>`（不存在则创建），或用 `-d` 删除它。可选的 `<oldvalue>` 是**比较并交换**守卫：

- 对象 id 或 revision —— ref 当前必须指向该对象，否则命令失败；
- 用于创建/更新的 `0000…0000`（全零 id）—— ref 必须**尚不存在**（仅创建）。

省略 `<oldvalue>` 时，ref 会被无条件创建或覆盖。全零 old 在删除时有命令路径差异：argv `-d <ref> 0000…0000` 不执行 CAS，对存在与缺失的 ref 都成功；stdin `delete <ref> 0000…0000` 无论 ref 是否存在都以退出码 `128` 拒绝，并报告 `delete <ref>: zero <old-oid>`。stdin delete 的空 old 或省略 old 与显式全零不同，不执行 CAS。

### 支持的引用命名空间

- **`HEAD`**：
  - attached `HEAD` 默认解引用到当前分支（`refs/heads/<branch>`），仅移动分支 tip 而保持 `HEAD` 为符号引用，在事务内原子执行 `protect`/`archive` 与跨 worktree 检出守卫，并以同一 `-m` 原因同时写入当前分支与当前 worktree 作用域的 `HEAD` 两条 reflog。
  - detached `HEAD` 仅移动当前 worktree 的 `HEAD` 提交并写入作用域化的 `HEAD` reflog，不影响其它 worktree。
  - `--no-deref HEAD`、stdin `option no-deref` 作用于 `HEAD`、`-d HEAD` / stdin `delete HEAD` 以及 `unborn` HEAD 创建均已支持（`RBT-02`，关闭 `DEFER-UR-03`）：`--no-deref HEAD <oid>` 直接分离 `HEAD` 而不移动原附着分支，`-d HEAD` / `delete HEAD` 解引用删除当前分支（或在 `--no-deref` 下删除分离 `HEAD`），更新未出生 `HEAD` 会创建其目标分支。
- **`refs/heads/<branch>`**：本地分支提交 CRUD/CAS，受 `protect`/`archive` 与跨 worktree 检出守卫约束。
- **`refs/remotes/<remote>/<branch>`**：远端跟踪分支提交 CRUD/CAS（支持位置参数与 `--stdin`），保留含斜杠分支名（如 `refs/remotes/slip-remote/slip/feature`），允许未配置 remote，不施加本地分支策略守卫。
- **`refs/remotes/<remote>/HEAD`**：同时支持 direct detached remote `HEAD` CRUD/CAS 以及符号 remote `HEAD` 的解引用与 `--no-deref` 读写删（`RBT-02`，关闭 `DEFER-UR-04` 与 `DEFER-UR-06`）；direct detached remote `HEAD` 同步在 `branch -r`/`-a`、`show-ref` 与 `for-each-ref` 中可见。
- **`refs/tags/<tag>`**（含 `refs/tags/HEAD`）：支持位置参数与 `--stdin` 的 CRUD/CAS，可指向对象库中任意已存在的 commit、annotated tag、tree 或 blob，并原样保留顶层对象 id（`cat-file -t` 保持原类型），涵盖已落盘的悬空或畸形 tag 对象（`RBT-02`，关闭 `DEFER-UR-07`）。
- **任意 `refs/*` 命名空间（`RBT-02`，关闭 `DEFER-UR-02`）**：支持 `refs/notes/*`（与 notes 存储双向同步）、`refs/prefetch/*`、`refs/bundle/*`、`refs/odd/*` 等自定义命名空间的 argv 与 `--stdin` CRUD/CAS，并由 `for-each-ref` 完整枚举。
- **可写 worktree 作用域伪引用（`RBT-02`，关闭 `DEFER-UR-01`）**：支持 `ORIG_HEAD`、`CHERRY_PICK_HEAD`、`MERGE_HEAD`、`REVERT_HEAD`、`REBASE_HEAD` 与 `FETCH_HEAD` 的原子 worktree 作用域读写删与 CAS。
- **stdin `symref-*` 命令与 C 风格引号（`RBT-02`，关闭 `DEFER-UR-05`）**：`--stdin` 支持 `symref-update`、`symref-create`、`symref-delete`、`symref-verify` 以及非 `-z` 模式下的 Git C 风格引号记号解码。

每次成功更新都会为对应 ref 写入 `update-ref` reflog 记录。当实际目标为 attached `HEAD` 所指向的当前分支时，也会以相同原因写入该 worktree 作用域的 `HEAD` reflog；这包括直接或带 `--no-deref` 更新当前分支，以及经其他符号引用解引用到当前分支的更新。相反，对符号引用本身使用 `--no-deref` 时只替换该符号引用，不新增分支或 `HEAD` 记录；detached `HEAD` 也不会因直接更新分支而新增记录。用于比较并交换的 `<oldvalue>` **绝不会**写入 reflog 消息；只记录真实的前后对象 id。

### 批量事务（`--stdin`）

`--stdin` 读取 Git 的批量协议，每行一条命令。使用 `-z` 时，命令的**参数**以 NUL 分隔而非空白——命令词与 ref 仍在同一个空格分隔的字段中，因此值可以包含空格而无需引号：

```text
create <ref> NUL <newvalue> NUL
update <ref> NUL <newvalue> NUL <oldvalue> NUL
delete <ref> NUL [<oldvalue>] NUL
verify <ref> NUL [<oldvalue>] NUL
```

（`-z` 与 `ls-files -z` / `status --porcelain -z` 不同：后者用 NUL 终止整条记录。）

- `update <ref> <newvalue> [<oldvalue>]` —— 带可选 CAS 更新；`-z` 下 `<oldvalue>` 字段必填；
- `create <ref> <newvalue>` —— 仅创建（ref 必须不存在）；
- `delete <ref> [<oldvalue>]` —— 带可选 CAS 删除；`delete HEAD` 解引用删除 attached `HEAD` 的当前分支，或在 `option no-deref` 下删除 detached `HEAD`；
- `verify <ref> [<oldvalue>]` —— 只读校验当前值；
- `option no-deref` —— 对非符号 ref 接受；对 `HEAD` 与符号 remote HEAD 直接操作符号引用本身而不解引用（`option deref` 仍作为未知选项退出 `128`）；
- `start` / `prepare` / `commit` / `abort` —— Git 的事务协议。

批内所有更新保持整体原子性：CAS 不匹配、非法命令、同一 ref 重复更新（含 attached `HEAD` 与当前分支 `refs/heads/<current>` 的别名重复，报错含 `including one via symref 'HEAD'`）、畸形/悬空 tag 目标或范围外 ref 都会让所有 ref 与 reflog 保持不变。`prepare` 预检失败不输出 `prepare: ok`，`commit` 在任何写操作前再次于写事务内执行规范别名去重与校验。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `-d`, `--delete` | 删除 ref 而非更新。`-d HEAD` 解引用删除 attached `HEAD` 的当前分支，或在 `--no-deref` 下删除 detached `HEAD`。 | `libra update-ref -d refs/heads/old` |
| `-m <reason>` | 随更新记录的 reflog 原因。 | `libra update-ref -m "重置 tip" refs/heads/main <oid>` |
| `--create-reflog` | Git 兼容 no-op：Libra 在成功更新 ref 时始终写入 reflog，不实现独立的 reflog 开关引擎。 | `libra update-ref --create-reflog -m "原因" HEAD <oid>` |
| `<newvalue>` | 新对象，可写对象 id 或 revision 表达式（`-d` 时省略）。 | `libra update-ref refs/heads/main HEAD~1` |
| `<oldvalue>` | 比较并交换的期望当前值，可写 id 或 revision。全零在创建/更新时表示必须不存在，在 argv delete 时表示不执行 CAS，在 stdin delete 中会被拒绝。 | `libra update-ref -d refs/heads/topic HEAD` |
| `--stdin` | 从 stdin 读取 `update`/`create`/`delete`/`verify`/`option`/`start`/`prepare`/`commit`/`abort` 批量命令并原子提交。 | `printf 'create refs/heads/x <oid>\n' \| libra update-ref --stdin` |
| `-z`, `--null` | 配合 `--stdin`，用 NUL 分隔参数（值可含空格，如 `:/fix bug`）。 | `libra update-ref -z --stdin` |
| `--no-deref` | 对非符号 ref 接受；对 `HEAD` 与符号 remote HEAD 直接操作符号引用本身而不解引用。 | `libra update-ref --no-deref refs/heads/x <oid>` |
| `--json` / `--machine` | 结构化输出：`{ ref, old, new, deleted }`（stdin 为 `{ refs, committed }`）。 | `libra --json update-ref refs/heads/main <oid>` |

符号值（`ref:refs/heads/…`）以及把全零对象 id 作为 `<newvalue>` 均被拒绝 —— 请用 `symbolic-ref` 或 `-d`。

### `<newvalue>` 与 `<oldvalue>` 的 revision 解析

`<newvalue>` 走统一有界 revision 解析器：

- 对 `HEAD`、`refs/heads/*`、`refs/remotes/*` **不做隐式 peel**，解析结果本身必须是 commit（bare annotated tag 需显式写 `v1.0^{commit}`）。
- 对 `refs/tags/*` 接受已存在且有效的 commit、annotated tag、tree 或 blob 并原样保存对象 id；大远端只读 blob/tree（`> 4 MiB`）经流式探针校验，超限或畸形/悬空 tag 立即拒绝。
- `<oldvalue>` 走同一有界解析器但**不做类型校验**，按原样与当前值逐字比较。

## 退出码

| 退出码 | 含义 |
|--------|------|
| `0` | ref 已成功更新、创建、校验或删除。 |
| `128` | 不在仓库内、不支持/非法的位置参数 ref、`<newvalue>` 无效或类型不符、CAS 不匹配、别名重复、策略/跨 worktree 拒绝或存储故障。 |
| `129` | `--stdin` 中的非法 ref 或命名空间（`LBR-CLI-003`），整批零写。 |

## 示例

```bash
# 移动 HEAD（attached 时移动当前分支并同时写 HEAD 与分支 reflog）
libra update-ref HEAD <oid>

# 比较并交换更新本地分支
libra update-ref refs/heads/main <newoid> <oldoid>

# 仅当分支不存在时创建
libra update-ref refs/heads/topic <oid> 0000000000000000000000000000000000000000

# 指向任意有效对象的 tag（原样保留 commit/tag/tree/blob id）
libra update-ref refs/tags/v1.0 <oid>

# 更新远端跟踪分支（含斜杠分支名）与 direct Detached remote HEAD
libra update-ref refs/remotes/origin/main <oid>
libra update-ref refs/remotes/slip-remote/slip/feature <oid>
libra update-ref refs/remotes/origin/HEAD <oid>

# 删除分支 ref（可选带 CAS 守卫）
libra update-ref -d refs/heads/old
libra update-ref -d refs/heads/old <oldoid>

# 兼容 no-op 标志 --create-reflog
libra update-ref --create-reflog -m "automated update" HEAD <oid>
```

## 与 Git 对比

| 任务 | Libra | Git |
|------|-------|-----|
| 更新 `HEAD`（attached/detached） | `libra update-ref HEAD <oid>` | `git update-ref HEAD <oid>` |
| 更新分支 / tag / remote ref | `libra update-ref <ref> <oid>` | `git update-ref <ref> <oid>` |
| 比较并交换 | `libra update-ref <ref> <new> <old>` | `git update-ref <ref> <new> <old>` |
| 删除非 `HEAD` ref | `libra update-ref -d <ref>` | `git update-ref -d <ref>` |
| 原子 `--stdin` 批处理 | `libra update-ref --stdin` | `git update-ref --stdin` |
| `--create-reflog` | 兼容 no-op（始终写 reflog） | 强制创建 reflog |

Wave AC（`RBT-02`）已全量关闭 #479 `DEFER-04` 与 `DEFER-UR-01..07`：全面支持可写 worktree 作用域伪引用、任意 `refs/*` 命名空间（含 `refs/notes/*` 同步）、`HEAD` 边界操作（`--no-deref HEAD`、`-d HEAD`、unborn `HEAD`）、符号 remote `HEAD` 解引用与 `--no-deref`、`--stdin` `symref-*` 命令与 C 风格引号、direct detached remote `HEAD` 在 `branch`/`show-ref`/`for-each-ref` 中的可见性，以及对象存在时的畸形/悬空 tag ref 写入。
## Wave AE 补充说明（`CSN-03`、`PLM-01`）

- 支持 `refs/replace/*` 与动态 `GIT_REPLACE_REF_BASE` 引用更新并与 `libra replace` 同步（`CSN-03`）。
- `--stdin` 事务支持 C 风格引号路径/引用解码（含转义 LF，`PLM-01`）。

## Wave AG 补充说明（`CFP-19`）

- 跨 SQLite 与 pure-Redb 在 `generic_reference` 中持久化任意 `refs/*` 自定义命名空间（如 `refs/pull/42/head`、`refs/bundles/*`），支持本地 fetch 广告与 `--prune` 清理（`TC-1382`、`TC-1384`）。

## Wave AH 补充说明（`LSD-15`）

- **自定义 replace 引用命名空间（`#960`）**：支持创建、更新和删除 `refs/replace/*` 及自定义 `GIT_REPLACE_REF_BASE` / `refs/replace*/*` 下的松散替换引用（含与 `for-each-ref 'refs/replace*/**'` 配合的 `--stdin` 批量删除）。
