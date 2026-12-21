# `libra symbolic-ref`

读取、更新或删除符号引用（`HEAD`、`refs/remotes/<remote>/HEAD` 与通用符号引用）。

## 概要

```bash
libra symbolic-ref [--short] [--quiet] [--no-recurse] [<name>]
libra symbolic-ref <name> <ref>
libra symbolic-ref (-d | --delete) <name>
```

## 说明

`libra symbolic-ref` 是与 Git 兼容的 plumbing 命令，用于在 SQLite 和 Redb 两种存储后端上检查、修改与删除符号引用。

- **本地 `HEAD`**：存储在按 worktree 隔离的 `reference` `Head` 行中。读取默认打印 `refs/heads/<branch>`（若指向符号链则会递归解析，除非指定 `--no-recurse`）；写入接受 `refs/heads/<branch>`（含未出生分支），并拒绝指向已在其它 worktree 检出的分支；删除 `HEAD` 永久以退出码 `128` 拒绝（`deleting 'HEAD' is not allowed`）。
- **远端 `HEAD`（`refs/remotes/<remote>/HEAD`）**：存储在共享远端 `Head` 行中。写入仅接受**同一远端**下的目标 `refs/remotes/<remote>/<branch>`（允许悬空目标），拒绝空分支、非 `refs/remotes/` 目标及跨远端目标（`LBR-CLI-003`，退出码 `128`，零写入）。直接（detached OID）与符号远端 `HEAD` 互不覆盖：已存在直接行时，`symbolic-ref` 的 set/read/delete 均 fail-closed 并保留原 OID；反之存在符号行时，`update-ref` 的 `update`/`create`/`delete`/`verify`（含 `--no-deref` 与 stdin `option no-deref`）均被拒绝。
- **通用符号引用（`refs/*` 与大写根级名如 `DANGLING_HEAD`）**：存储在仅限 Repository 角色的 `symbolic_reference` 表（SQLite / Redb）。`refs/*` 在主工作区与所有 linked worktree 间共享可见；根级名按 worktree 作用域严格隔离，并在 `worktree remove` / `prune` 时自动清理。目标原样存储（支持 `nowhere` 等悬空目标与自引用）；若与现有直接引用或 `/` 父子路径冲突，则在事务内原子拒绝且零写入。

默认读取在单一致读快照内跨 `symbolic_reference`、本地 `HEAD` 与 `refs/remotes/<remote>/HEAD` 递归解析（最多 32 跳，内置环路检测，且链终点为 detached `HEAD` 时报非符号错误而不泄露 OID）。传入 `--no-recurse` 仅输出直接目标（对自引用同样成功）。

当目标不存在或不是符号引用时：
- 非 `HEAD` 普通与 `--short` 读取以退出码 `128`（`LBR-CLI-003`）失败，诊断包含 `ref <name> is not a symbolic ref`。
- `-q` / `--quiet` 在人类模式下静默退出 `1`（stdout 与 stderr 均为空）；在 `--json` 模式下退出 `1`，stdout 为空，stderr 仅输出 `LBR-CLI-003` 结构化错误 envelope。成功的 quiet 读取仍打印目标；该子命令选项在人类模式下只抑制不成功读取的诊断。全局形式 `libra --quiet symbolic-ref HEAD` 则抑制成功时的 stdout。
- `-d` / `--delete` 成功删除非 `HEAD` 符号引用时静默退出 `0`；对直接引用或不存在的名称以退出码 `128` 拒绝（`Cannot delete <name>, not a symbolic ref`）且零写入。

## 选项

| 选项 | 说明 |
|------|------|
| `--short` | 按 Git 规则缩短输出目标（`refs/heads/main` -> `main`、`refs/remotes/origin/main` -> `origin/main`、`refs/remotes/origin/HEAD` -> `origin`、`refs/headsXfoo` -> `headsXfoo`、`refs/heads/%foo` -> `%foo`，原样保留 UTF-8） |
| `--no-recurse` | 不递归追踪符号链，仅打印直接目标 |
| `-q`, `--quiet` | 目标非符号引用时在人类模式下静默退出 `1`（`--json` 模式输出结构化错误到 stderr） |
| `-d`, `--delete` | 删除非 `HEAD` 符号引用；`-d HEAD` 恒以 `128` 拒绝（`deleting 'HEAD' is not allowed`），直接/缺失引用以 `128` 拒绝（`Cannot delete <name>, not a symbolic ref`） |
| `<name>` | 要读取、更新或删除的符号引用名，省略时默认为 `HEAD` |
| `<ref>` | 新的符号目标（`HEAD` 要求 `refs/heads/<branch>`，远端 `HEAD` 要求同远端 `refs/remotes/<remote>/<branch>`，通用符号引用接受任意合法目标） |

## 示例

```bash
libra symbolic-ref HEAD
libra symbolic-ref --short HEAD
libra symbolic-ref HEAD refs/heads/main
libra symbolic-ref refs/heads/alias refs/heads/main
libra symbolic-ref --no-recurse refs/heads/alias
libra symbolic-ref refs/remotes/origin/HEAD refs/remotes/origin/main
libra symbolic-ref --short refs/remotes/origin/HEAD
libra symbolic-ref -d refs/heads/alias
libra --json symbolic-ref refs/heads/alias
```

## 结构化输出

```json
{
  "ok": true,
  "command": "symbolic-ref",
  "data": {
    "name": "refs/heads/alias",
    "target": "refs/heads/main",
    "short": "main",
    "action": "read"
  }
}
```

更新时 `action` 为 `"set"`，删除时 `action` 为 `"delete"`。

## 兼容性说明

- 支持 `HEAD`、`refs/remotes/<remote>/HEAD`、共享 `refs/*` 符号引用与 worktree 隔离的大写根级符号引用（如 `DANGLING_HEAD`）。
- 六个历史 sequencer/merge 伪引用（`ORIG_HEAD`、`MERGE_HEAD`、`CHERRY_PICK_HEAD`、`REVERT_HEAD`、`REBASE_HEAD`、`FETCH_HEAD`）仍由 sequencer 状态投影，不能作为通用符号引用写入。
- `HEAD` 目标支持 `refs/heads/` 下的本地分支（含未出生分支）以及非 `refs/heads/*` 引用（`RBT-04` / `TC-0347`）；远端 `HEAD` 目标须位于同一远端 `refs/remotes/<remote>/`。
- 以符号引用覆盖现有直接引用在 SQLite 与 Redb 双后端均原子完成（`RBT-04` / `#556`）；跨远端 `refs/remotes/<remote>/HEAD` 目标保持有意拒绝。
- 双后端 `list_symbolic_refs` 为 [`libra for-each-ref --include-root-refs`](for-each-ref.md) 与 [`libra branch`](branch.md) 提供一致的符号引用枚举。
