# `libra remote`

管理已配置远程：列出、添加、移除、重命名、检查和修改 URL，并修剪陈旧的远程跟踪引用。

## 概要

```
libra remote <subcommand> [OPTIONS] [ARGS]
libra remote show
libra remote -v
libra remote add [-f | --fetch] [-t | --track <branch>]... [-m | --master <branch>] [--tags | --no-tags] [--mirror[=fetch|push]] <name> <url>
libra remote remove <name>
libra remote rename <old> <new>
libra remote get-url [--push] [--all] <name>
libra remote set-url [--add | --delete] [--push] [--all] <name> <value>
libra remote prune [--dry-run] <name>
libra remote update [-p | --prune] [<group> | <remote>...]
```

## 说明

`libra remote` 管理存储在 SQLite 配置数据库中的具名远程集合。每个远程有一个或多个 fetch URL，并可选拥有独立 push URL。子命令允许对远程及其 URL 进行完整 CRUD 操作，也可以修剪远程上已不存在的陈旧远程跟踪分支。

远程配置存储为 SQLite `config` 表中的 `remote.<name>.url` 和 `remote.<name>.pushurl` 键，而不是扁平 `.git/config` 文件。这提供事务安全性（崩溃时不会部分写入），并让代理和工具可以查询远程元数据。

`remote -v`、`remote show`（有无名称均可，含在线查询与 `--no-query`）、`remote get-url` 以及 `remote prune --dry-run` 不会写入 Operation v2 记录。在线的 `remote show <name>` 会联系远端，但不写入本地 refs 或配置。`add`、`remove`、`rename`、`set-url`、非 dry-run 的 `prune`、`set-head`、`set-branches` 与 `update` 仍各记录一笔（`libra op log --command remote`）。

## 选项

### 子命令：`show`

列出已配置远程名称，每行一个。

| 参数 | 说明 |
|----------|-------------|
| (none) | 打印所有远程名称 |

### 子命令：`-v`（verbose 列表）

列出每个远程及其 fetch 和 push URL。

| 参数 | 说明 |
|----------|-------------|
| (none) | 为每个 URL 打印 `<name>\t<url> (fetch\|push)` |

### 子命令：`add`

注册新远程。

| 参数 | 说明 | 示例 |
|----------|-------------|---------|
| `<name>` | 远程的逻辑名称 | `origin` |
| `<url>` | 远程的 fetch URL | `https://example.com/repo.git` |
| `-f`, `--fetch` | 添加后立即从新远程 fetch | |
| `-t`, `--track <branch>` | 只跟踪指定分支——写入特定的 `remote.<name>.fetch` refspec 取代默认通配。可重复。 | `-t main -t dev` |
| `-m`, `--master <branch>` | 将远程 HEAD（`refs/remotes/<name>/HEAD`）指向 `<branch>`（即使跟踪 ref 尚不存在也会写入，与 Git 一致）；与任何 `--mirror` 形式互斥（exit 128） | `-m main` |
| `--tags` / `--no-tags` | 设置 `remote.<name>.tagOpt` 为 fetch 全部/不 fetch 标签（互斥） | |
| `--mirror[=fetch\|push]` | 注册镜像。裸 `--mirror` 写 `+refs/*:refs/*` 与 `remote.<name>.mirror=true` 并输出弃用警告；`--mirror=fetch` 只写 `+refs/*:refs/*`；`--mirror=push` 只写 `remote.<name>.mirror=true` 标记。fetch 镜像允许 `-t`，push 镜像拒绝 `-t`（exit 128）。 | `--mirror=push` |

不带 `-t` 时，`remote add` 写入默认 fetch refspec `+refs/heads/*:refs/remotes/<name>/*`（与 Git 一致）。fetch 镜像改写为 `+refs/*:refs/*`；push 镜像不写 fetch refspec，只写 `mirror=true` 标记。裸形式会附带 Git 的弃用警告，与 Git 2.55 一致。

### 子命令：`remove`

删除远程及其所有配置键。

| 参数 | 说明 | 示例 |
|----------|-------------|---------|
| `<name>` | 要移除的远程名称 | `origin` |

### 子命令：`rename`

重命名已有远程。该操作在一个事务中迁移 `remote.<old>.*` 配置（包括 fetch refspec 的目标）、`branch.*.remote` 值、SSH 密钥命名空间、所有 `refs/remotes/<old>/*` tracking ref、remote HEAD 以及对应 reflog。它还会把指向旧远程名的仓库级 `remote.pushDefault` 与每个 `branch.<branch>.pushRemote` 改写为新远程名。全局/系统级 `remote.pushDefault` 指向旧名时保持不变并输出警告（与 Git 一致）。目标命名空间冲突时失败且不留下部分迁移。remote 与 SSH subsection 按完整远程名精确匹配，因此重命名 `corp` 不会捕获独立的 `corp.prod` 远程。

| 参数 | 说明 | 示例 |
|----------|-------------|---------|
| `<old>` | 当前名称 | `origin` |
| `<new>` | 新名称 | `upstream` |

### 子命令：`get-url`

打印为远程配置的 URL。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `<name>` | 远程名称 | `origin` |
| `--push` | 打印 push URL 而不是 fetch URL | `libra remote get-url --push origin` |
| `--all` | 打印所有已配置 URL（不只是第一个） | `libra remote get-url --all origin` |

### 子命令：`set-url`

添加、替换或删除远程 URL。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `<name>` | 远程名称 | `origin` |
| `<value>` | URL 值（或 `--delete` 的子字符串模式） | `https://mirror.example.com/repo.git` |
| `--add` | 追加新 URL，而不是替换 | `libra remote set-url --add origin https://mirror.example.com/repo.git` |
| `--delete` | 移除匹配给定子字符串的 URL | `libra remote set-url --delete origin mirror` |
| `--push` | 操作 push URL（`pushurl`）而不是 fetch URL（`url`） | `libra remote set-url --push origin ssh://git@example.com/repo.git` |
| `--all` | 将替换应用到所有匹配条目 | `libra remote set-url --all origin https://new.example.com/repo.git` |

### 子命令：`prune`

删除不再是该远程有效 `remote.<name>.fetch` 映射目标的本地远程跟踪分支；只要映射 source 仍存在，自定义 destination namespace 就会保留。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `<name>` | 远程名称 | `origin` |
| `--dry-run` | 显示会修剪什么，但不删除 | `libra remote prune --dry-run origin` |

### 子命令：`update`

从一个或多个远程 fetch。无参数且 `remotes.default` 非空时只 fetch 其中列出的成员，否则 fetch 所有配置远程；显式参数是远程名，或一个 `remotes.<group>` 配置项（展开为该组成员）。每个解析出的远程都会遵守自己的 `remote.<name>.fetch` 映射。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `-p`, `--prune` | fetch 之后，修剪远端已不存在的远程跟踪分支（对应 Git 的 `remote update -p`） | `libra remote update -p` |
| `[<group> \| <remote>...]` | 要 fetch 的远程或远程组（默认：先 `remotes.default`，再全部） | `libra remote update origin upstream` |

> `-p` / `--prune` 运行与 `libra remote prune <name>` 相同的修剪逻辑，但仅在所有 resolved 远端都 fetch 成功后才执行（两段式：先 fetch 全部，再统一 prune，因此后面的远端 fetch 失败不会遗留前面已删除的 ref），并以 `* [pruned] <name>/<branch>` 形式报告被删除的 ref。

### 子命令：`set-branches`

重写远程的 `remote.<name>.fetch` refspec。每个分支会变成 `+refs/heads/<branch>:refs/remotes/<name>/<branch>`；后续 `fetch` 与 `remote update` 只更新这些映射分支。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `<name>` | 远程名称 | `origin` |
| `<branch>...` | 要跟踪的一个或多个分支（必需） | `libra remote set-branches origin main dev` |
| `--add` | 追加分支，不替换既有映射 | `libra remote set-branches --add origin dev` |

### 子命令：`set-head`

设置或删除远程默认分支指针 `refs/remotes/<name>/HEAD`。

| 标志 / 参数 | 说明 | 示例 |
|-----------------|-------------|---------|
| `<name>` | 远程名称 | `origin` |
| `<branch>` | 要设置的分支（对应 tracking ref 必须已存在） | `libra remote set-head origin main` |
| `-a`, `--auto` | 查询远程 HEAD 并自动选择分支 | `libra remote set-head --auto origin` |
| `-d`, `--delete` | 删除 remote HEAD（幂等） | `libra remote set-head --delete origin` |

## 常用命令

```bash
libra remote show
libra remote -v
libra remote add origin https://example.com/repo.git
libra remote get-url origin
libra remote get-url --all origin
libra remote set-url --add origin https://mirror.example.com/repo.git
libra remote set-url --add --push origin ssh://git@example.com/repo.git
libra remote prune --dry-run origin
```

## 人类可读输出

- `remote show` 打印已配置远程名称，每行一个。
- `remote -v` 打印每个 fetch URL 和生效 push URL：

```text
origin  https://example.com/repo.git (fetch)
origin  ssh://git@example.com/repo.git (push)
```

- `remote add` 打印 `Added remote 'origin' -> https://example.com/repo.git`
- `remote remove` 打印 `Removed remote 'origin'`
- `remote rename` 打印 `Renamed remote 'origin' to 'upstream'`
- `remote get-url` 每行打印一个选中的 URL 集合
- `remote set-url` 打印确认信息，说明 URL 是被添加、替换还是删除
- `remote prune` 打印每个被修剪分支和最终摘要；`--dry-run` 使用 `[would prune]`

```text
 * [would prune] origin/stale-feature
 * [would prune] origin/old-experiment

Would prune 2 stale remote-tracking branch(es).
```

## 结构化输出（JSON 示例）

- `--json` 向 `stdout` 写入一个成功信封
- `--machine` 以紧凑单行 JSON 写入相同 schema
- 动作特定 payload 使用 `data.action` 标记

### Action Schemas

- `add`: `name`, `url`
- `remove`: `name`
- `rename`: `old_name`, `new_name`
- `list`: `verbose`, `remotes[]`
- `urls`: `name`, `push`, `all`, `urls[]`
- `set-url`: `name`, `role`, `mode`, `urls[]`, `removed`
- `prune`: `name`, `dry_run`, `stale_branches[]`
- `update`: `remotes[]`（已 fetch 的远程名）、`pruned[]`（每项 `{remote_ref, branch}`；仅在带 `-p`/`--prune` 时出现，无任何修剪时整体省略）

示例（verbose list）：

```json
{
  "ok": true,
  "command": "remote",
  "data": {
    "action": "list",
    "verbose": true,
    "remotes": [
      {
        "name": "origin",
        "fetch_urls": ["https://example.com/repo.git"],
        "push_urls": ["ssh://git@example.com/repo.git"]
      }
    ]
  }
}
```

示例（prune dry-run）：

```json
{
  "ok": true,
  "command": "remote",
  "data": {
    "action": "prune",
    "name": "origin",
    "dry_run": true,
    "stale_branches": [
      {
        "remote_ref": "refs/remotes/origin/stale-feature",
        "branch": "origin/stale-feature"
      }
    ]
  }
}
```

### Schema 说明

- `list.remotes[].fetch_urls` 包含所有已配置 fetch URL
- `list.remotes[].push_urls` 包含生效 push URL；未配置显式 `pushurl` 时回退到 fetch URL
- `prune.stale_branches[].branch` 是面向用户的短名称，例如 `origin/feature`
- `remote show` 当前映射为 `action = "list"` 且 `verbose = false`

## 设计理由

### 为什么使用 SQLite-backed 远程存储？

Git 使用 INI 风格语法将远程配置存储在扁平文件 `.git/config` 中。该格式便于手工编辑，但没有事务保证：写入中途崩溃可能留下截断或损坏文件。Libra 将远程存储在 SQLite（`config` 表）中，提供 ACID 事务、并发读取安全和结构化查询。代理可以用单个 SQL 查询枚举所有远程，而不必解析 INI 语法。代价是远程不能直接用文本编辑器编辑，但 `libra remote` 子命令和 `libra config` 提供完整编程访问。

### 为什么有 `show` 子命令？

Git 重载 `git remote`（无子命令）列出远程名称，`git remote -v` 输出 verbose 信息。Libra 通过 `remote show`（仅名称）和 `remote -v`（带 URL 的 verbose）让列出操作显式。`show` 子命令为需要枚举远程且不解析 verbose URL 输出的代理提供清晰、可发现的入口。它也避免了裸命令含义随标志变化的歧义。

### 为什么支持多 URL？

单个远程可以有多个 fetch URL 和独立 push URL。这支持 mirror-push 工作流（同时推送到 GitHub 和自托管 GitLab）以及 read-from-cache 模式（从本地镜像 fetch，推送到规范远程）。`set-url --add` 和 `set-url --delete` 标志可在不手工编辑配置的情况下管理 URL 列表。`get-url --all` 标志暴露完整 URL 集合以供检查。配置 push URL（`pushurl`）时会优先使用；否则 fetch URL 同时用于 fetch 和 push，匹配 Git 行为。

## 参数对比：Libra vs Git vs jj

| 操作 | Libra | Git | jj |
|-----------|-------|-----|----|
| 列出名称 | `libra remote show` | `git remote` | `jj git remote list` |
| 列出 URL | `libra remote -v` | `git remote -v` | `jj git remote list`（始终 verbose） |
| 添加远程 | `libra remote add <n> <u>` | `git remote add <n> <u>` | `jj git remote add <n> <u>` |
| 添加远程并 fetch | `libra remote add -f <n> <u>` | `git remote add -f <n> <u>` | N/A |
| 添加镜像远程 | `libra remote add --mirror <n> <u>`（写 `+refs/*:refs/*` 与标记，并告警） | `git remote add --mirror=fetch <n> <u>` | N/A |
| 移除远程 | `libra remote remove <n>` | `git remote remove <n>` | `jj git remote remove <n>` |
| 重命名远程 | `libra remote rename <o> <n>` | `git remote rename <o> <n>` | `jj git remote rename <o> <n>` |
| 获取 URL | `libra remote get-url <n>` | `git remote get-url <n>` | N/A |
| 设置 URL | `libra remote set-url <n> <u>` | `git remote set-url <n> <u>` | N/A |
| 添加额外 URL | `libra remote set-url --add <n> <u>` | `git remote set-url --add <n> <u>` | N/A |
| 删除 URL | `libra remote set-url --delete <n> <p>` | `git remote set-url --delete <n> <p>` | N/A |
| Push 专用 URL | get-url/set-url 上的 `--push` 标志 | get-url/set-url 上的 `--push` 标志 | N/A |
| 修剪陈旧 refs | `libra remote prune <n>` | `git remote prune <n>` | 自动 |
| Prune dry-run | `libra remote prune --dry-run <n>` | `git remote prune --dry-run <n>` | N/A |
| 存储后端 | SQLite（事务性） | 扁平文件（.git/config） | TOML + oplog |
| 结构化输出 | `--json` / `--machine` | 无 | 无 |

## 错误处理

| 场景 | StableErrorCode | 退出码 | 提示 |
|----------|-----------------|------|------|
| 重复远程名称 | `LBR-CONFLICT-002` | 128 | "use 'libra remote -v' to inspect configured remotes" |
| 找不到远程 | `LBR-CLI-003` | 129 | "use 'libra remote -v' to inspect configured remotes" |
| 远程没有配置 URL | `LBR-CLI-003` | 129 | "use 'libra remote get-url --all \<name>' to inspect configured URLs" |
| URL 模式未匹配（`set-url --delete`） | `LBR-CLI-003` | 129 | "use 'libra remote get-url --all \<name>' to inspect configured URLs" |
| 无法读取远程配置 | `LBR-IO-001` | 128 | -- |
| 无法更新远程配置 | `LBR-IO-002` | 128 | -- |
| 无法列出远程跟踪分支 | `LBR-IO-001` | 128 | -- |
| 远程跟踪分支损坏 | `LBR-REPO-002` | 128 | -- |
| 无法修剪远程跟踪分支 | `LBR-IO-002` | 128 | -- |
| Prune 期间远程对象格式不匹配 | `LBR-REPO-003` | 128 | "remote uses a different hash algorithm" |
| Prune 期间远程发现 / auth / 网络失败 | 与 fetch 对齐的网络/auth 代码 | 128 | 见 `libra fetch` 错误表 |
| 在线 `show`、`update`、`prune`、`set-head --auto` 或 `add -f` discovery 遭 SSH 公钥拒绝 | `LBR-AUTH-002` | 128 | 检查 `libra config list --ssh-keys`、SSH agent 与仓库权限；参阅 [SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh) |

prune 会联系远端，对象格式不匹配时 fail-closed，返回 `LBR-REPO-003` / 退出码 128。线格式来自 `object-format` capability（不用 OID 长度推断）。覆盖测试：`protocol_object_format_mismatch_error_contract`。

该 SSH 分类只在首个标头零字节 EOF、直接退出码255、无 stdout，以及完整
`Permission denied (<method-list>)` 含精确 `publickey` 方法时触发；host-key
失败仍有更高优先级。固定消息和 hint 不显示原始 stderr。stderr 可被伪造，
因此错误码不证明拒绝访问的具体原因。其它畸形或缺失广告保留原网络/协议错误码。
`remote add -f` 的 fetch 失败时，仍保留 fetch 开始前已经添加的远程配置。
固定 hint 中的 config 命令必须在已有 Libra 仓库内运行。

从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚），自动化应接受
`LBR-AUTH-002`，并兼容各入口的旧代码：在线 `show` 与 `set-head --auto` 为
`LBR-NET-001`，`update`、`prune` 与 `add -f` 为 `LBR-NET-002`。

## Wave AG 补充说明（`CFP-19`）

- `remote rename` 在 SQLite 与 pure-Redb 双后端上校验任意 `refs/*` `generic_reference` 命名空间冲突。
