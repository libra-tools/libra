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
- `0000…0000`（全零 id）—— ref 必须**尚不存在**（仅创建）。

省略 `<oldvalue>` 时，ref 会被无条件创建或覆盖。

### 支持的引用命名空间

- **`HEAD`**：
  - attached `HEAD` 默认解引用到当前分支（`refs/heads/<branch>`），仅移动分支 tip 而保持 `HEAD` 为符号引用，在事务内原子执行 `protect`/`archive` 与跨 worktree 检出守卫，并以同一 `-m` 原因同时写入当前分支与当前 worktree 作用域的 `HEAD` 两条 reflog。
  - detached `HEAD` 仅移动当前 worktree 的 `HEAD` 提交并写入作用域化的 `HEAD` reflog，不影响其它 worktree。
  - `--no-deref HEAD`、stdin `option no-deref` 作用于 `HEAD`、`-d HEAD` / stdin `delete HEAD` 以及 `unborn` HEAD 创建均明确拒绝且零写（`no-deref` / `delete HEAD` / `unborn` rejected，`DEFER-UR-03`）；请改用 [`symbolic-ref`](symbolic-ref.md) 或 [`switch`](switch.md)。
- **`refs/heads/<branch>`**：本地分支提交 CRUD/CAS，受 `protect`/`archive` 与跨 worktree 检出守卫约束。
- **`refs/remotes/<remote>/<branch>`**：远端跟踪分支提交 CRUD/CAS（支持位置参数与 `--stdin`），保留含斜杠分支名（如 `refs/remotes/slip-remote/slip/feature`），允许未配置 remote，不施加本地分支策略守卫。
- **`refs/remotes/<remote>/HEAD`**：direct remote HEAD 的 Detached 提交对象 id CRUD/CAS（支持位置参数与 `--stdin`）。若已存在符号 `Head::Branch` 行，则默认、`--no-deref` 与 `option no-deref` 下的 `update`/`create`/`delete`/`verify` 均被拒绝且零写——符号 remote HEAD 请用 [`symbolic-ref`](symbolic-ref.md) 管理（`DEFER-UR-04`）。数据库读写错误 fail-closed 且零写。
  - **列表读者边界（`DEFER-UR-06`）**：`rev-parse` 可读取 direct Detached remote HEAD，但 `branch -r`/`-a`、`show-ref` 与 `for-each-ref` 列表当前仅渲染符号 `Head::Branch` arrow（`->`）条目，不列出 Detached remote HEAD（Detached remote HEAD list limitation）。
- **`refs/tags/<tag>`**（含 `refs/tags/HEAD`）：支持位置参数与 `--stdin` 的 CRUD/CAS，可指向已存在且有效的 commit、annotated tag、tree 或 blob，并原样保留顶层对象 id（`cat-file -t` 保持原类型）。annotated tag 会按严格 header 顺序/语法与有界上限（单 tag `<= 1 MiB`、链累计 `<= 4 MiB`、深度 `<= 64`）校验至非 tag 终叶，拒绝悬空或畸形 tag 对象且零写（`DEFER-UR-07`）。

### 未承接表面（明确延后）

- **伪引用（`DEFER-UR-01`）**：`CHERRY_PICK_HEAD`、`ORIG_HEAD`、`MERGE_HEAD`、`REVERT_HEAD`、`FETCH_HEAD`、`AUTO_MERGE` 等仍为 `WorktreePseudoRefs` 的 scoped projection（而非第二套可写存储），被 `update-ref` 拒绝。
- **任意命名空间（`DEFER-UR-02`）**：`refs/notes/*`（仍有通用读写/readable 缺口，不由 `update-ref` 写）、`refs/prefetch/*`、`refs/rebase-merge/*`、`refs/bundle/*`、`refs/odd/*` 等均拒绝且零写（位置参数退出 `128`，`--stdin` 退出 `129` / `LBR-CLI-003`）。
- **stdin `symref-*` 命令（`DEFER-UR-05`）**：`symref-update`、`symref-create`、`symref-delete`、`symref-verify` 仍不受支持并退出 `129`（`symref-update` not supported / `129`），整批零写。

每次成功更新都会为对应 ref 写入 `update-ref` reflog 记录。用于比较并交换的 `<oldvalue>` **绝不会**写入 reflog 消息；只记录真实的前后对象 id。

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
- `delete <ref> [<oldvalue>]` —— 带可选 CAS 删除（`delete HEAD` 被拒绝且零写）；
- `verify <ref> [<oldvalue>]` —— 只读校验当前值；
- `option no-deref` —— 对非符号 ref 接受；对 `HEAD` 与符号 remote HEAD 拒绝（`option deref` 仍作为未知选项退出 `128`）；
- `start` / `prepare` / `commit` / `abort` —— Git 的事务协议。

批内所有更新保持整体原子性：CAS 不匹配、非法命令、同一 ref 重复更新（含 attached `HEAD` 与当前分支 `refs/heads/<current>` 的别名重复，报错含 `including one via symref 'HEAD'`）、畸形/悬空 tag 目标或范围外 ref 都会让所有 ref 与 reflog 保持不变。`prepare` 预检失败不输出 `prepare: ok`，`commit` 在任何写操作前再次于写事务内执行规范别名去重与校验。

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `-d`, `--delete` | 删除 ref 而非更新（对 `HEAD` 拒绝）。 | `libra update-ref -d refs/heads/old` |
| `-m <reason>` | 随更新记录的 reflog 原因。 | `libra update-ref -m "重置 tip" refs/heads/main <oid>` |
| `--create-reflog` | Git 兼容 no-op：Libra 在成功更新 ref 时始终写入 reflog，不实现独立的 reflog 开关引擎。 | `libra update-ref --create-reflog -m "原因" HEAD <oid>` |
| `<newvalue>` | 新对象，可写对象 id 或 revision 表达式（`-d` 时省略）。 | `libra update-ref refs/heads/main HEAD~1` |
| `<oldvalue>` | 比较并交换的期望当前值，可写 id 或 revision（`0{40}`/`0{64}` = 必须不存在）。 | `libra update-ref -d refs/heads/topic HEAD` |
| `--stdin` | 从 stdin 读取 `update`/`create`/`delete`/`verify`/`option`/`start`/`prepare`/`commit`/`abort` 批量命令并原子提交。 | `printf 'create refs/heads/x <oid>\n' \| libra update-ref --stdin` |
| `-z`, `--null` | 配合 `--stdin`，用 NUL 分隔参数（值可含空格，如 `:/fix bug`）。 | `libra update-ref -z --stdin` |
| `--no-deref` | 对非符号 ref 接受；对 `HEAD` 与符号 remote HEAD 拒绝。 | `libra update-ref --no-deref refs/heads/x <oid>` |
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
| `128` | 不在仓库内、不支持/非法的位置参数 ref、被拒绝的 `HEAD` 形式（`--no-deref`/`-d`/`unborn`）、符号 remote HEAD、`<newvalue>` 无效或类型不符、CAS 不匹配、别名重复、策略/跨 worktree 拒绝或存储故障。 |
| `129` | `--stdin` 中的范围外命名空间（如 `refs/notes/v1`）或 `symref-*` 命令（`LBR-CLI-003`），整批零写。 |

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

#479 `DEFER-04` 已交付项（delivered）：`HEAD`（attached 解引用与 detached CAS）、`refs/tags/*`、`refs/remotes/*`（普通远端分支与 direct Detached remote HEAD）及 `--create-reflog`。仍延后项：伪引用（`CHERRY_PICK_HEAD`、`ORIG_HEAD` scoped projection —— `DEFER-UR-01`）、任意命名空间（`refs/notes/*` —— `DEFER-UR-02`）、`no-deref`/`delete HEAD`/`unborn` HEAD（`DEFER-UR-03`）、经符号 remote HEAD 更新（`DEFER-UR-04`）、`--stdin` `symref-*`（`129` —— `DEFER-UR-05`）、direct remote HEAD 列表渲染（`DEFER-UR-06`）与悬空/畸形 tag 写入（`DEFER-UR-07`）。
