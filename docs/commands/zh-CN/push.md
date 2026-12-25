# `libra push`

将本地提交和对象发送到远程仓库，并更新远程 refs。
支持 SSH 和 HTTPS 传输、LFS 文件上传（仅 HTTP）、快进检测、强制推送、dry-run 预览、多 refspec 更新、删除远程 ref、推送标签和镜像预览。

## 概要

```
libra push [OPTIONS] [<repository> [<refspec>...]]
```

## 说明

`libra push` 将提交、树、blob 和标签从本地仓库传输到远程。无参数调用时，它会把当前分支推送到已配置的上游远程，包括本地 upstream（`branch.<name>.remote=.`，由 [issues/480 HP-16](https://github.com/libra-tools/libra/issues/480) 交付）。`<repository>` 参数可以是已配置的远端名称、URL、本地仓库路径（含 `.`），或未配置为远端但在磁盘上存在的裸名（已配置的同名远端始终优先；若读取远端配置失败，命令直接以 `LBR-REPO-002` 失败，不做路径回退）。匿名目标推送后仍会在本地数据库写入 `refs/remotes/<参数原文>/<branch>` 跟踪行（与 Git 不为匿名远端写跟踪分支的行为不同）。给出 `repository` 和一个或多个 `refspec` 值时，所有 refspec 会在任何网络写入前完成校验，然后作为一个 receive-pack 请求发送。`--tags` 推送所有本地标签，`--mirror` 将本地分支/标签 refs 镜像到远程，包括删除远程独有 refs。

该命令会与远程协商以确定缺失对象，把它们打包为单个 pack 文件，并随 ref-update 请求一起发送。如果远程 ref 已分叉（非快进），除非使用 `--force`，否则推送会被拒绝。

对象选择会复用远端所有已通告且本地可用的 ref 对象，而不只使用当前待更新 ref 的旧值。因此，当新分支或标签指向远端已通过其他 ref 通告的提交时，不会重新打包该提交的历史，而是发送零个对象。无法解析或本地不可用的已通告 OID 会被保守忽略。真实的零对象 ref 更新仍须发送协议要求的空 pack：SHA-1 仓库为 32 字节，SHA-256 仓库为 44 字节。

LFS 跟踪文件会在 HTTP 推送期间透明上传，不需要单独执行 `lfs push`。

## 全局配置 Schema 保护

配置 schema 兼容性按角色判定。`libra push` 在信任配置前，以只读方式检查 GlobalConfig 与 SystemConfig 元数据。真正的配置 future schema，或未注册／名称不匹配的迁移 receipt，在命令需要该作用域时以 `LBR-CONFIG-001` fail-closed。当前 manifest 已知的 Repository-only receipt（包括 `2026090801`）不会使配置库被误判为 future，受支持的配置值仍可读取。本 build 能识别 configuration-owned legacy-reader barrier；详见[配置兼容性](config.md#配置-schema-兼容性)。

全局路径为 `LIBRA_CONFIG_GLOBAL_DB` 或 XDG 配置目录（`$XDG_CONFIG_HOME/libra/config.db`，默认 `<home>/.config/libra/config.db`），在自动迁移前回退到 legacy `<home>/.libra/config.db`；系统路径为 `LIBRA_CONFIG_SYSTEM_DB` 或 `/etc/libra/config.db`。完整的进程环境／repo-local 存储设置可以证明无需 GlobalConfig（`cloud` 还须满足 D1 设置），但不能证明无需 SystemConfig 默认值。诊断只说明受影响的 scope、ledger 与版本，不输出配置值或未信任 receipt 名称。

本阶段对未知／不支持的状态只有升级路径，不执行自动修复。安装兼容的较新 Libra：
`curl --proto '=https' --tlsv1.2 -sSf https://download.libra.tools/install.sh | sh`。
禁止手工删除或修改 SQLite receipt。仅在明确需要本地对象访问时使用 `--offline` 或 `LIBRA_READ_POLICY=offline|local`；这些模式会告警，并不授权远端同步。

## 选项

空期望租约（`--force-with-lease=<ref>:`）表示远端该引用必须不存在：不存在时按普通推送创建；远端已存在时以 `LBR-CONFLICT-002`（stale 租约）拒绝，即使该推送本来是快进。

`--force-with-lease=<ref>:<expect>` 的期望值按本地修订表达式解析（因此 `main:main^` 表示「远端仍指向我 `main` 的父提交」）。租约不匹配时以 `LBR-CONFLICT-002` 拒绝，诊断含 `stale info`，远端引用不变；租约匹配时允许非快进更新与删除。

`--force` 与 `--force-with-lease` 可以同时使用：`--force` 会覆盖过期的租约（或非快进拒绝）并执行更新，即使该更新本身是快进也会在人读输出中标记为强制更新（`(forced update)`）；未给 `--force` 时租约不匹配仍以 `LBR-CONFLICT-002`（`stale info`）拒绝。

向本地 Libra 仓库推送、且目标仓库已检出该分支时，会读取目标的 `receive.denyCurrentBranch`：`warn` 更新分支并输出 `warning: updating the current branch`，`ignore` 静默更新，其它取值（或未配置）以 `LBR-REPO-003` 拒绝。允许更新时只改目标引用，目标工作区与索引保持不变（与 Git 一致，因此目标随后会把该检出文件报为已修改）。

只给仓库的推送（`libra push <remote>`）会按配置写入顺序使用全部 `remote.<name>.push` 值，并与命令行 refspec 走同一引擎（支持通配符与负向 refspec）。命令行给出 refspec（或 `--tags`/`--mirror`）时完全忽略该配置；两者都没有时按 `push.default`（默认 `simple`，支持 `nothing`/`current`/`upstream`/`tracking`/`simple`/`matching`）回退，并在启用 `push.autoSetupRemote=true` 时自动建立上游跟踪（`CFP-03`）。

仅在这一配置路径中，若 `:`／`+:` matching refspec 与负向 refspec 组合后，所有同名共有分支候选都被排除，则推送作为已最新 no-op 成功，不写任何 ref。负向过滤前必须至少存在一个共有分支候选；一开始就没有共有分支时仍然失败。显式命令行 refspec 无候选（包括被负向 refspec 全部排除）仍保留 Git 的 `No refs in common` 错误和退出码 1。

### `--prune` / 通配符 / 负向 refspec

refspec 可含单个 `*` 通配符：`refs/heads/feature/*` 把每个匹配的本地分支推到同名远端引用，`refs/heads/ours/*:refs/heads/theirs/*` 把每个匹配映射到目标模式。负向 refspec（`^refs/heads/feature/wip`，精确或通配）在源侧与映射后的目标侧排除匹配项。

`--prune` 会删除落在被推送目标模式内、但本地已无对应源的远端引用；被负向 refspec 匹配的引用与模式之外的一律不动。`--dry-run` 只报告删除而不改动远端。

未配置为 remote、且指向一个 Libra 仓库的**裸目录名**会按匿名本地目标解析：先看当前目录，再看其父目录（同级仓库），裸仓库与带工作树的仓库都支持。同名已配置 remote 仍优先；既非配置 remote 也不是 Libra 仓库的名字以 `remote '<name>' not found`（`LBR-CLI-003`）拒绝。

| 标志 / 参数 | 说明 | 示例 |
|-------------|------|------|
| `<repository>` | 远端名或本地仓库路径/URL（含未配置但在磁盘上存在的裸名）。使用 `--all`/`--branches` 时可省略（回落到 `branch.<当前分支>.remote`）；使用 `<refspec>`、`--tags` 或 `--mirror` 时省略仓库会报 `repository is required when specifying refspecs, --tags, or --mirror`（`LBR-CLI-002`）。 | `libra push origin main` |
| `<refspec>...` | 本地 ref、`<src>:<dst>` 映射、`:`/`+:` 同名分支匹配，或 `:<dst>` 删除；`^<pattern>` 排除匹配的正向 refspec 选中的 ref，与参数顺序无关。多个值作为一个更新集合发送。 | `libra push origin main feature:release` |
| `-u`, `--set-upstream` | 推送成功后设置上游跟踪分支。与 `--all`/`--branches` 同用时为每个分支设置上游（含已最新分支）且可省略 `<repository>`；目标须为已配置远端；全部上游在一个事务内写入，失败则全部不写（Git 逐个写入、失败继续）。全部已最新时在 `Everything up-to-date` 之后仍逐行报告上游，`-q` 时不报告。 | `libra push -u --all` |
| `-f`, `--force` | 允许覆盖远程历史的非快进更新。 | `libra push --force origin main` |
| `-d`, `--delete` | 删除命名的远程 ref（每个 `<refspec>` 改写为 `:<ref>` 删除）。至少需要一个 ref；与 `--set-upstream`/`--tags`/`--mirror` 互斥。 | `libra push -d origin feature-x` |
| `-n`, `--dry-run` | 执行协商和对象收集，但跳过实际上传。报告会推送什么。 | `libra push --dry-run` |
| `--all`, `--branches` | 按 refname 顺序推送全部本地 `refs/heads/*` 分支到同名远端分支（不含标签）；可省略 `<repository>`；与 `--delete`/`--tags`/`--mirror` 及显式 refspec 互斥；支持重复与混用别名。 | `libra push --all origin` |
| `--tags` | 推送所有本地 `refs/tags/*` refs。已存在且相同的远程标签会跳过。 | `libra push --tags origin` |
| `--mirror` | 将本地 `refs/heads/*` 和 `refs/tags/*` 镜像到远程，删除远程独有分支/标签 refs。配合 `--dry-run` 预览。 | `libra push --mirror --dry-run origin` |
| `--signed` | 用**仓库签名 key**（生成或导入）构造 GPG 签名的推送证书；远程未宣告 `push-cert` 能力或缺签名 key 时报错。 | `libra push --signed origin main` |
| `--no-verify` | 绕过 `pre-push` hook。为兼容而接受的 **no-op**：Libra 的 push 不运行客户端 `pre-push` hook，故无可绕过。 | `libra push --no-verify origin main` |
| `-v`, `--verbose` | 为 Git 兼容而接受；当前为 **no-op**，不产生额外输出，不宣称完整对齐 Git 的 verbose 输出。 | `libra push -v origin main` |
| `--progress` | 在 stderr 强制输出 Git 风格进度行（编码对象非空时输出 `Writing objects: 100% (<n>/<n>), done.`），即使 stderr 非终端或给定 `-q` 亦然；可重复且与 `--no-progress` 按最后出现者生效；`--json`/`--machine` 与 `--progress=json` 下不输出文本行。若 `--progress` 后紧跟全局模式词（`json`/`text`/`none`/`auto`），仍按全局 `--progress <MODE>` 解析；要对名为这些词的远端强制进度须写 `libra push --progress -- text main`（`--progress=<MODE>` 只选全局模式，不强制进度行）。 | `libra push --progress origin main` |
| `--no-progress` | 在 stderr 抑制进度条（“Compressing objects” / “Writing objects” reporters）及强制进度行，对齐 `git push --no-progress`；可重复且与 `--progress` 按最后出现者生效。 | `libra push --no-progress origin main` |
| `--json` | 向 stdout 输出结构化 JSON 信封（全局标志）。 | `libra push --json` |
| `--machine` | 紧凑单行 JSON；抑制进度（全局标志）。 | `libra push --machine` |
| `--quiet` | 抑制 stdout 摘要；警告仍写入 stderr。 | `libra push --quiet` |

作为隐藏 stdio 服务端启用 `--namespace` 或 `GIT_NAMESPACE` 时，receive-pack applies namespace ref updates through report-status（单引用 CAS 写入 SQLite `namespace_reference` 并向客户端返回无命名空间前缀的 `report-status` 帧）。

## 常用命令

```bash
libra push
libra push origin main
libra push -u origin feature-x
libra push --force origin main
libra push --dry-run
libra push origin local_branch:release
libra push origin main feature:release
libra push origin :stale-branch
libra push origin refs/tags/v1.0:refs/tags/v1.0
libra push --tags origin
libra push --mirror --dry-run origin
libra push --json
```

## 人工输出

默认人工模式将进度写入 `stderr`，将 push 摘要写入 `stdout`。

普通推送：

```text
To git@github.com:user/repo.git
   abc1234..def5678  main -> main
 256 objects pushed (1.2 MiB)
```

新分支：

```text
To git@github.com:user/repo.git
 * [new branch]      feature-x -> feature-x
 12 objects pushed (48.0 KiB)
```

删除远程 ref：

```text
To git@github.com:user/repo.git
 - [deleted]         stale-branch
```

新标签：

```text
To git@github.com:user/repo.git
 * [new tag]      v1.0 -> v1.0
```

已是最新：

```text
Everything up-to-date
```

强制推送：

```text
To git@github.com:user/repo.git
 + abc1234...def5678 main -> main (forced update)
 128 objects pushed (512.0 KiB)
warning: force push overwrites remote history
```

Dry-run：

```text
To git@github.com:user/repo.git
   abc1234..def5678  main -> main (dry run)
 256 objects would be pushed
```

设置上游：

```text
To git@github.com:user/repo.git
   abc1234..def5678  main -> main
 256 objects pushed (1.2 MiB)
branch 'main' set up to track 'origin/main'
```

`--quiet` 会抑制 `stdout`，但保留 `stderr` 上的警告（例如强制推送）。

## 结构化输出（JSON 示例）

`libra push` 支持全局 `--json` 和 `--machine` 标志。

- `--json` 向 `stdout` 写入一个成功信封
- `--machine` 以紧凑单行 JSON 写入相同 schema
- JSON/machine 模式会抑制进度输出
- 成功时 `stderr` 保持干净

示例：

```json
{
  "ok": true,
  "command": "push",
  "data": {
    "remote": "origin",
    "url": "git@github.com:user/repo.git",
    "updates": [
      {
        "kind": "update",
        "local_ref": "refs/heads/main",
        "remote_ref": "refs/heads/main",
        "old_oid": "abc1234...",
        "new_oid": "def5678...",
        "forced": false
      }
    ],
    "objects_pushed": 256,
    "bytes_pushed": 1258291,
    "lfs_files_uploaded": 0,
    "dry_run": false,
    "up_to_date": false,
    "upstream_set": null,
    "warnings": []
  }
}
```

已是最新：

```json
{
  "ok": true,
  "command": "push",
  "data": {
    "remote": "origin",
    "url": "git@github.com:user/repo.git",
    "updates": [],
    "objects_pushed": 0,
    "bytes_pushed": 0,
    "lfs_files_uploaded": 0,
    "dry_run": false,
    "up_to_date": true,
    "upstream_set": null,
    "warnings": []
  }
}
```

Dry-run：

```json
{
  "ok": true,
  "command": "push",
  "data": {
    "remote": "origin",
    "url": "git@github.com:user/repo.git",
    "updates": [
      {
        "kind": "update",
        "local_ref": "refs/heads/main",
        "remote_ref": "refs/heads/main",
        "old_oid": "abc1234...",
        "new_oid": "def5678...",
        "forced": false
      }
    ],
    "objects_pushed": 256,
    "bytes_pushed": 0,
    "lfs_files_uploaded": 0,
    "dry_run": true,
    "up_to_date": false,
    "upstream_set": null,
    "warnings": []
  }
}
```

强制推送：

```json
{
  "ok": true,
  "command": "push",
  "data": {
    "remote": "origin",
    "url": "git@github.com:user/repo.git",
    "updates": [
      {
        "kind": "update",
        "local_ref": "refs/heads/main",
        "remote_ref": "refs/heads/main",
        "old_oid": "abc1234...",
        "new_oid": "def5678...",
        "forced": true
      }
    ],
    "objects_pushed": 128,
    "bytes_pushed": 524288,
    "lfs_files_uploaded": 0,
    "dry_run": false,
    "up_to_date": false,
    "upstream_set": null,
    "warnings": ["force push overwrites remote history"]
  }
}
```

设置上游：

```json
{
  "ok": true,
  "command": "push",
  "data": {
    "remote": "origin",
    "url": "git@github.com:user/repo.git",
    "updates": [
      {
        "kind": "update",
        "local_ref": "refs/heads/main",
        "remote_ref": "refs/heads/main",
        "old_oid": "abc1234...",
        "new_oid": "def5678...",
        "forced": false
      }
    ],
    "objects_pushed": 256,
    "bytes_pushed": 1258291,
    "lfs_files_uploaded": 0,
    "dry_run": false,
    "up_to_date": false,
    "upstream_set": "origin/main",
    "warnings": []
  }
}
```

### Schema 说明

- `updates` 列出每个 ref 更新；已是最新时为空
- `kind` 对分支/标签更新为 `update`，对远程 ref 删除为 `delete`
- 删除更新使用空 `local_ref`，并以全零对象 ID 作为 `new_oid`
- 新分支没有先前远程 ref，因此 `old_oid` 为 `null`
- 需要 `--force` 的更新（非快进）中 `forced` 为 `true`
- `objects_pushed` 是生成 pack 中的对象数；新 ref 的目标已被远端通告时可为 `0`
- `bytes_pushed` 是 pack 数据大小（字节）；dry-run 时为 `0`，真实零对象更新则报告 SHA-1 的 32 字节或 SHA-256 的 44 字节空 pack
- `lfs_files_uploaded` 统计已传输的 LFS 对象（仅 HTTP 传输）
- 仅当 `-u` / `--set-upstream` 恰好写入一个上游时，`upstream_set` 非 null（写入零个或多个时为 `null`）
- `upstreams_set` 为 `[{"branch": "<本地分支>", "upstream": "<远端>/<远端分支>"}]` 数组，按 refname 顺序列出本次 `-u` / `--set-upstream` 写入的全部上游（未写入或 `--dry-run` 时为空数组，全部已最新时同样列出）
- `warnings` 包含强制推送警告或其他建议性消息

## Refspec 语义

支持以下形式：

| 调用 | 含义 |
|------|------|
| `libra push` | 将当前分支推送到其已配置的跟踪远程 |
| `libra push origin main` | 将本地 `refs/heads/main` 推送到远程 `refs/heads/main` |
| `libra push origin local:release` | 将本地 `refs/heads/local` 推送到远程 `refs/heads/release` |
| `libra push origin main feature:release` | 一起校验并发送多个 ref 更新 |
| `libra push origin :` | 推送本地和远端都存在的同名分支，不创建仅本地存在的分支 |
| `libra push origin +:` | 同名分支匹配，并允许非快进更新 |
| `libra push origin : ^refs/heads/main` | 在规划同名分支更新前排除 `main`；若没有剩余 ref，按 Git 的无候选语义失败 |
| `libra push origin :feature` | 删除远程 `refs/heads/feature` |
| `libra push -d origin feature` | 删除远程 `refs/heads/feature`（短形式） |
| `libra push origin refs/tags/v1.0:refs/tags/v1.0` | 推送标签 ref |
| `libra push --tags origin` | 推送所有本地标签 refs |
| `libra push --mirror --dry-run origin` | 预览镜像分支/标签 refs 并删除远程独有 refs |

空目标语法（`src:`）、格式错误的 ref 名称、重复目标 refs，以及 `--mirror` 与显式 refspec 组合，都会在任何网络写入前被拒绝。无效形式返回 `InvalidRefspec`，退出码 129。

## 设计动机

### 为什么要求显式的 repository+refspec 组合？

Git 允许 `git push origin`（将当前分支推送到同名远程分支），并把 `repository` 与 `refspec` 视为相互独立的可选参数，带有复杂默认规则（`push.default`、`remote.pushDefault`、分支跟踪配置）。这种灵活性是意外推送到错误分支的知名来源。Libra 有意采取更受限的立场：命名远程时也必须命名 ref，除非显式给出集合选择器（`--all`/`--branches`、`--tags` 或 `--mirror`）或配置了 `remote.<name>.push`。裸 `libra push` 形式（无参数）和省略仓库的 `libra push --all` 使用当前分支的跟踪配置，语义明确。这在不降低脚本化或 agent 驱动工作流表达力的前提下，消除了整类“我不小心推到了生产分支”的错误。

关于 `--all`/`--branches` 与 Git 的差异：发送前校验为全有或全无（任一分支非快进即以 `LBR-CONFLICT-002`、退出码 1 整次拒绝，不写入其它分支；Git 逐 ref 推送并退出 1）；发送后若中途失败（如本地 Git 目标逐 ref 写入中途出错），已提交的远端 ref 不会回滚，重跑 `libra push --all` 可使目标收敛，已配置远端可通过 `libra fetch <remote> +refs/heads/<branch>:refs/remotes/<remote>/<branch>` 恢复本地跟踪引用；此外分离 HEAD 下 `libra push --all` 仍报 `LBR-REPO-003`（Git 允许）。

### 为什么继续拒绝本地文件远程？

本地文件远程 push 已支持（issues/480 HP-07/HP-08）：Libra 目标在单事务内写入对象并 CAS 更新 refs，Git 目标编码 self-contained pack + idx 并通过 `<ref>.lock` 原子更新；网络 receive-pack 的 C8 ref update 扩展同样适用。

### 为什么集成 LFS push？

Git LFS 需要单独的二进制（`git-lfs`）和 post-push hook 来上传大文件。这种两阶段设计意味着 LFS 失败可能让远程处于不一致状态：提交引用了尚未到达的 LFS 指针后端对象。Libra 在对象收集阶段检测 LFS 指针 blob，并在 HTTP push 事务中内联上传它们。这保证了原子性：要么所有对象（包括 LFS）都到达，要么 push 干净失败。该集成是透明的，用户不需要安装或配置单独的 LFS 工具。

## 参数对比：Libra vs Git vs jj

| 参数 | Libra | Git | jj |
|------|-------|-----|----|
| 基础 push | `libra push` | `git push` | `jj git push` |
| 命名远程 + ref | `libra push origin main` | `git push origin main` | `jj git push --remote origin --branch main` |
| 设置上游 | `libra push -u origin main` | `git push -u origin main` | N/A（jj 跟踪 bookmarks） |
| 强制推送 | `libra push --force` | `git push --force` | `jj git push --allow-new` |
| Dry-run | `libra push --dry-run` | `git push --dry-run` | `jj git push --dry-run` |
| Refspec 映射 | `libra push origin src:dst` | `git push origin src:dst` | N/A |
| 多 refspec | `libra push origin main feature:release` | `git push origin main feature:release` | N/A |
| 删除远程分支 | `libra push -d origin branch` 或 `libra push origin :branch` | `git push -d origin branch` / `git push origin :branch` | `jj git push --delete branch` |
| 推送标签 | `libra push --tags origin` | `git push --tags origin` | N/A |
| 镜像预览 | `libra push --mirror --dry-run origin` | `git push --mirror --dry-run origin` | N/A |
| 强制进度输出 | `libra push --progress`（在 stderr 输出 `Writing objects: 100% (<n>/<n>), done.`；与 `--no-progress` 后者生效） | `git push --progress` | N/A |
| 抑制进度输出 | `libra push --no-progress` | `git push --no-progress` | N/A |
| 结构化输出 | `--json` / `--machine` | 无 | 无 |
| 远程名称建议 | 模糊匹配 “did you mean?” | 无 | 无 |
| 错误提示 | 每种错误都有可操作提示 | 最少 | 最少 |
| LFS 集成 | HTTP push 期间透明处理 | `git lfs push`（独立） | N/A |

## 错误处理

每个 `PushError` 变体都映射到显式 `StableErrorCode`。远程名称拼写错误会通过编辑距离触发模糊匹配建议。

| 场景 | 错误码 | 退出 | 提示 |
|------|--------|------|------|
| HEAD 已分离 | `LBR-REPO-003` | 128 | "checkout a branch before pushing" |
| 未配置远程 | `LBR-REPO-003` | 128 | "use 'libra remote add' to configure a remote" |
| 找不到远程（含未配置且在磁盘上不存在的裸名；Git 退出 128 并报 `does not appear to be a git repository`） | `LBR-CLI-003` | 129 | "use 'libra remote -v'" + 模糊 "did you mean?" |
| 无效 refspec | `LBR-CLI-002` | 129 | "use '\<name>' or '\<src>:\<dst>'" |
| `--all`/`--branches` 与 `--delete`/`--tags`/`--mirror` 或 refspec 互斥（Git 退出 128） | `LBR-CLI-002` | 129 | -- |
| 不带仓库且不带 `--all`/`--branches` 的 `-u`（`--set-upstream requires a repository unless --all/--branches is given`） | `LBR-CLI-002` | 129 | -- |
| `-u --all`/`--branches` 指向匿名路径/URL/裸名（`--set-upstream with --all/--branches requires a configured remote`） | `LBR-CLI-002` | 129 | -- |
| 找不到源 ref | `LBR-CLI-003` | 129 | "verify the local branch/ref exists" |
| 无效远程 URL 或裸名指向非仓库路径 | `LBR-CLI-002` | 129 | "check the remote URL with 'libra remote get-url \<name>'" |
| 读取远端配置失败 | `LBR-REPO-002` | 128 | "try 'libra status' to verify repository state" |
| 认证失败 | `LBR-AUTH-001` | 128 | "check SSH key or HTTP credentials" |
| discovery 期间 SSH 公钥拒绝 | `LBR-AUTH-002` | 128 | 检查实际选择的密钥、SSH agent 与仓库权限；参阅 [SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh) |
| Discovery 失败 | `LBR-NET-001` | 128 | "check the remote URL and network connectivity" |
| 网络超时 | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| 非快进 | `LBR-CONFLICT-002` | 1 | "pull first, or use --force (data loss risk)" |
| 对象收集失败 | `LBR-INTERNAL-001` | 128 | Issues URL |
| Pack 编码失败 | `LBR-INTERNAL-001` | 128 | Issues URL |
| 远程 unpack 失败 | `LBR-NET-002` | 128 | "retry or check server logs" |
| 远程 ref 更新被拒绝 | `LBR-NET-002` | 128 | "check branch protection rules" |
| 未识别receive-pack状态行 / 状态报告缺少flush | `LBR-NET-002` | 128 | "check the remote Git service or proxy response and retry" |
| 网络错误 | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| LFS 上传失败 | `LBR-NET-001` | 128 | "check LFS endpoint configuration" |
| 跟踪 ref 更新失败 | `LBR-IO-002` | 128 | -- |
| 仓库状态错误 | `LBR-REPO-002` | 128 | "try 'libra status' to verify" |

非 sha1 线格式在首条 receive-pack 行广告 `object-format=sha256` 或 `object-format=blake3`；sha1 不广告。blake3↔blake3 本地 push 成功。HashKindMismatch 映射 `LBR-NET-002` / 退出码 128（任一侧为 blake3 时附带扩展提示）。覆盖测试：`blake3_push_round_trip`、`protocol_object_format_mismatch_error_contract`。

### 超时策略

- Discovery / 连接：60s 连接超时
- 上传 / receive-pack：600s idle 超时（无数据进度会触发超时）
- 超时会映射为带 `phase` 细节的 `NetworkUnavailable`

## pkt-line 协议错误

HTTP(S) 引用发现（discovery）中的畸形 pkt-line 帧，或 HTTP(S)/SSH
receive-pack 状态响应中的畸形帧，均返回 `LBR-NET-002`；未收到 HTTP(S) discovery 广告时也返回 `LBR-NET-002`。
错误使用固定的 `pkt-line protocol error: ` 原因，不包含畸形标头或 payload。
请检查远端 Git 服务及可能截断或替换响应的代理，然后重试。其他 discovery
连接故障及传输配置错误仍返回 `LBR-NET-001`；认证和超时处理保持既有行为。

## Receive-pack 状态报告

未识别的 receive-pack 状态行返回 `LBR-NET-002`（退出码128），消息为
`pkt-line protocol error: unexpected receive-pack status line`，不回显该状态行。
所有状态报告都必须先读到显式 `0000` flush，才解释 unpack/引用状态。空响应或在
flush 前遇到 EOF 时，返回 `LBR-NET-002`，固定原因为
`missing receive-pack status flush`；这也涵盖被截断的 unpack/`ng` 拒绝。两类错误均提示
`check the remote Git service or proxy response and retry`。

普通传输故障仍返回 `LBR-NET-001`。帧结构完整的服务器 unpack 失败和 `ng` 引用拒绝
仍返回 `LBR-NET-002`，并保留检查服务端日志或分支保护规则的提示；合法 `ng`
原因仍可见。只有状态验证成功后才更新本地远程跟踪引用。响应失败不能证明服务器
已回滚引用；重试更新前应先核对远程状态。

## SSH 广告错误处理

SSH advertisement 长度 `0001` 至 `0003`、不完整标头（包括零字节 EOF）及截断
payload 返回 `LBR-NET-002`。固定协议原因与 marker 保留，不插入捕获的 SSH
stdout/stderr。

discovery 的必需标头不完整时有两项按优先级处理的例外。受识别的 host-key 诊断与本地 SSH
退出码255会返回固定主机核验指引及 `LBR-NET-001`，但不会验证远端指纹。完整的
`Permission denied (<method-list>)` 若含精确的 `publickey` 方法、直接退出码255且
stdout 为零字节，则返回固定公钥认证消息及 `LBR-AUTH-002`。stderr 可被伪造，
所以该错误码不证明拒绝访问的具体原因。其它缺失广告仍用 `LBR-NET-002`，且不
显示原始 SSH 诊断。

必需标头不完整时最多用100毫秒观察 SSH 退出状态，再按需请求终止；其它读取
错误立即请求终止。状态观察、直接子程序回收及输出收集共用两秒清理截止时间。
协议错误、带类型的主机信任错误和公钥认证错误优先于次要清理警告。普通 IO/超时保留传输错误
分类，可追加固定本地清理警告。终止程序可能改变观察到的退出状态；这不承诺
回收任意后代程序。

Clone 将主机核验指引放在结构化 hints 中；其它命令边界在 message 中保留固定
主机指引，并沿用 `LBR-NET-001` 的网络 hint。human、JSON 与 machine 诊断均
不包含捕获的远端 stderr 原文。

`git://` discovery 与取对象阶段均将上述帧错误归为 `LBR-NET-002`；所有异步
读取点拒绝非 ASCII/非十六进制标头并给出固定协议原因，HTTP(S) discovery 广告帧校验不变。

## SSH 认证与捕获诊断

Libra 在所有场景下**始终**以 `BatchMode=yes` 启动 SSH 传输。未知主机密钥确认是
独立的 Libra 提示，仅在同时满足以下条件时启用：human 输出模式（排除 `--json` 与
`--machine`）、`stdin`/`stdout`/`stderr` 全部为真实 TTY（无环境变量绕过）、Libra
策略与同一 transport 选项下的 OpenSSH `ssh -G` 有效策略均为 `ask`、
`UserKnownHostsFile` 未被禁用（非 `none` 或 `/dev/null`），且无有效
`ProxyCommand`/`ProxyJump`。首次连接未知主机时，Libra 以单流 `64 KiB` 有界读取
运行 `ssh -G` 与 `ssh-keyscan`，完整校验扫描公钥 wire 格式（仅允许 `ssh-ed25519`、
`ssh-rsa`、`ecdsa-sha2-nistp256/384/521`）并将展示的算法与 SHA-256 指纹同源绑定：
输入 `yes` 会追加全部已展示的有效密钥，输入单个 SHA-256 指纹（可选忽略大小写的
`SHA256:` 前缀，Base64 主体**区分大小写**，仅唯一匹配）则只追加该对应密钥，既有
`known_hosts` 字节保持完整；拒绝、EOF、歧义/未匹配输入或主机密钥变更均
fail-closed（写入 I/O 失败会提示手动检查可能的部分写入且绝不重试）。Libra 不询问
私钥口令——重试前请先在 `ssh-agent` 中加载或解锁加密私钥。主机信任应先通过可信服
务商控制台或其它可信渠道核对指纹，再接受或手动更新 `~/.ssh/known_hosts`；也可以
单独建立交互 SSH 连接，核对显示的指纹后才接受。`ssh -T git@github.com` 是 GitHub
示例，请使用实际仓库 SSH 用户、主机和端口，不要接受未经核验的指纹。

上述严格的 discovery 公钥拒绝使用固定 hint：检查
`libra config list --ssh-keys`、SSH agent 与仓库权限，并链接
[SSH 设置指南](https://libra.tools/en/docs/getting-started/ssh)。
该 config 命令必须在已有 Libra 仓库内运行。

从 v0.24.1 发布起至少30天且至少跨过下一次 patch 发布（两者取较晚），自动化应同时
接受该 SSH discovery 失败的 `LBR-AUTH-002` 与旧 `LBR-NET-002`。

`ssh.strictHostKeyChecking` 保留既有 `ask`、`yes`、`accept-new`、`no` 设置。
`ask` 不向 SSH 传递该选项，由用户 SSH 配置决定（OpenSSH `ssh -G` 有效策略仍决
定 Libra 提示是否具备资格）；`BatchMode=yes` 仍禁止 OpenSSH 交互决定。显式设置会
转交 SSH。任意作用域（环境变量、`-c`、local、global、system）的
`ssh.strictHostKeyChecking` 配置读取失败或非法值均会在启动 SSH / `ssh-keyscan`
之前 fail-closed，保留配置错误分类（读取失败 `LBR-IO-001`、非法值 `LBR-CLI-002`）
并给出键名、作用域与修复提示。请按仓库需求选择主机信任策略。

SSH stderr 在终端会话中也始终捕获，从子程序启动时便持续读取，最多保留64 KiB，
其余字节继续计数并计算摘要。用户错误只含固定文字与可用的本地退出状态，不
打印或记录远端 stderr 原文。debug 诊断只含退出状态、总字节数、保留字节数及
已收集字节流的 SHA-256；收集失败或取消时可能没有这些元数据，不声称已有完整
摘要。摘要计算的工作量与实际读取字节数成正比。

SSH 引用广告与 receive-pack 响应各有16 MiB累计上限。广告超限以 `LBR-NET-001`
失败并提示在服务可用时使用仓库的 HTTPS URL，否则请维护者减少引用；push 响应超限以 `LBR-NET-001` 失败并提示减少推送
引用，绝不把截断响应视为成功。极大的引用集或更新可能受到影响；流式 fetch
pack 不受该上限约束。push 响应失败不代表服务端回滚了引用，重试前应检查远端
实际状态。既有 IO 超时仍然生效。

完整 discovery 广告之后，Libra 最多给 SSH 100毫秒退出，再请求终止；共用两秒
清理截止时间。捕获任务在所属操作退出或截止时间到期时取消，也覆盖后代程序
继续持有管道的情况。

### SSH 主机身份变更与诊断收集

SSH 报告主机身份已经变更时，Libra 保留独立的固定警告：可能发生拦截，也可能是合法密钥轮换。必须先通过可信渠道核对新指纹，才可替换 `~/.ssh/known_hosts` 中的旧条目；不要绕过主机密钥检查。此情况与首次未信任主机均使用 `LBR-NET-001`，但消息与操作提示不同。

如果 stderr 管道在有界收集期限后仍未关闭，已取得的完整协议输出及本地退出状态仍可使用；不会仅因诊断收集失败而拒绝完整传输。已观察到的非零退出状态及主要读取错误仍会导致失败。缺失的诊断仅记录固定的 debug 提示，不伪造空流字节数或摘要；stdout 收集或进程等待失败仍按原错误处理。

### SSH 上限与主机分类边界

上述16 MiB广告与receive-pack响应累计上限仅适用于Libra的SSH传输。
HTTPS和Git传输没有这一特定上限。若服务器提供HTTPS端点，SSH广告超限时可改用
该仓库的HTTPS远端URL；只读用户无需修改服务器引用。否则请仓库维护者减少广告中的
引用集合。流式fetch pack仍不受此累计上限约束。

主机信任分类必须同时满足：首个必需标头未完成、未观察到任何stdout字节、本地退出码255，
以及保留stderr前缀中的已知模式。一旦读到任何stdout字节（包括部分标头），
类似主机密钥错误的stderr不能触发特定信任指引；完整广告之后的失败保留固定通用诊断。
广告之前的模式仍只是诊断启发式，不等于指纹核验。

成功discovery的子程序若等待请求，通常会耗尽100 ms原生退出观察窗口，每次discovery
分别承担该成本。这与两秒直接子程序清理预算分开，不构成性能基准或任意后代清理保证。

## 严格 pkt-line 标头

pkt-line 标头必须恰好包含四位 ASCII 十六进制数字（`0`–`9`、`a`–`f` 或 `A`–`F`）。
fetch 流、`git://` 广告与 SSH 广告均拒绝 `+004` 等带符号标头、空白、非十六进制文字
及无效 UTF-8；这些 pkt-line 标头错误返回 `LBR-NET-002`（退出128）。原因固定，不回显标头或 payload。
此前发送带符号或其它不合规标头的对端，需要改为四位十六进制数字后重试。

Git discovery 对长度 `0001`–`0003`、缺失/不完整的必需标头及截断 payload 也保留
协议分类，并传递至 clone、fetch、pull、ls-remote 与 push。请检查远端 Git 服务或
代理响应。结构化错误字段保持原有格式；push 保留自己的协议 hint，其它命令亦然。

flush `0000`、空数据 `0004` 与最大长度 `ffff` 的语义不变；普通网络错误及超时保留
原有分类。尚无完整 pack 时的空 fetch 数据流仍属于网络失败，完整 pack 之后的 EOF
保留成功语义。上文 SSH 主机信任例外、捕获上限及清理截止时间保持不变。

## 远端 push 拒绝消息

receive-pack 返回 `ng <refname> <reason>` 时，Libra 先确认 refname 属于本次提交给远端的本地更新集合。未知 ref 返回 `LBR-NET-002`（退出128）及固定原因 `receive-pack rejected an unexpected ref`，不回显未知名字或原因，提示检查远端 Git 服务或代理。

已确认 ref 的拒绝消息保留可读性。refname 与 reason 使用相同净化规则：Unicode 控制字符（含 C0、DEL、C1/CSI）显示为字面转义文本；转义后每个字段最多200个 Unicode 字符，截断时另加 `…`。不会切断转义序列或 UTF-8 字符，因此保留部分可能短于200字符。普通短消息不变。规则在 human、JSON、machine 渲染之前应用，解码后的 JSON message 同样安全化。

已知 ref 的拒绝仍使用 `LBR-NET-002` / 退出128与原分支保护提示。JSON message/hints 结构不变，不新增独立 reason 字段。可读远端文字不等于可信本地结论。拒绝响应不更新本地 tracking ref，也不能证明远端已回滚部分更新；结果不明确时应先核对远端状态再重试。

## 空仓库 discovery 的帧校验

HTTP(S) 广告声明仓库为空后，仍会校验剩余的全部 pkt-line 帧。零 object ID 之后
出现畸形标头、小于四的帧长度或截断 payload 时，返回 `LBR-NET-002`（退出128），
原因固定且不回显远端字节，不再误报为空仓库成功。重试前请核对远端 Git 服务或代理
响应。合法空仓库、支持的 SHA-1/SHA-256 广告、既有命令 hint 和结构化错误字段保持
原有行为。

## Issue #477 notes

早期关于本地 upstream（`remote=.`）的拒绝策略已由 issues/480 HP-16 取代；本地 upstream 现已作为匿名本地目标直接推送。

## `ext::` 传输策略

ext:: transport follows the configured policy

ext:: denial does not spawn a child

ext:: transports pass GIT_NAMESPACE and the working directory to the spawned command

ext:: runs the command as an argument vector and does not use a shell

ls-remote lists namespace refs with their full refs/namespaces prefix

ext:: with --namespace pushes and lists refs inside that namespace

默认情况下，`ext::` 远程 spec 会在 SSH spec 解析之前且不启动任何子进程时被拒绝。`push` 对被拒绝的 `ext::` 远程返回 `LBR-CLI-002` 与退出码 `129`（消息含 `transport 'ext' not allowed`），这是相对 Git `fatal` 退出码 `128` 的显式兼容差异。策略允许时，Libra 按 `git-remote-ext` 规则展开命令模板（无 shell），设置 `GIT_EXT_SERVICE`/`GIT_EXT_SERVICE_NOPREFIX` 并向子进程传递 `GIT_NAMESPACE` 与当前工作目录。存于 `namespace_reference` 的命名空间引用已接入单引用原子 CAS、`maintenance` GC 根、`fsck` 缺失目标检测、cloud 元数据备份/恢复以及 `ls-remote` 的完整 `refs/namespaces/...` 列表输出；配合隐藏 stdio 服务端 `receive-pack`（`I1048-06`）与 `upload-pack`（`I1048-08`），`ext::` 与 `--namespace` 已可端到端在命名空间内完成推送与列表（`I1048-07`）。
## Wave AE 补充说明（`CFP-03`、`CFP-04`、`CFP-20`）

- 支持 `push.default` 回退（`nothing`/`current`/`upstream`/`tracking`/`simple`/`matching`）、`push.autoSetupRemote`、`HEAD` refspec、`tag <name>` 简写与 `-u :<branch>` 删除（`CFP-03`）。
- 支持 `+` 强制 refspec、`--signed[=<true|false|if-asked>]` / `--no-signed`、`--receive-pack` / `--exec` push-cert 投递与服务端钩子，以及对齐的多远端 DWIM 跟踪提示（`CFP-04`）。
- 支持展开 `remotes.<group>` 远端组，并在与 `--atomic` 组合时拒绝执行（`TC-2158`、`TC-2266`；`CFP-20`）。
## Wave AF 补充说明（`CFP-02` — 收口 `#531`）

- **非原子部分推送（`DEFER-PS-03`）**：未启用 `--atomic` 时快进引用正常更新，被拒引用输出 `! [rejected]` 并以退出码 `1` 结束。
- **默认推送远端优先级（`DEFER-PS-04/06`）**：按 `branch.<name>.pushRemote` > `remote.pushDefault` > `branch.<name>.remote` 解析，并对齐分离 HEAD / 空仓库 `--all`/`--branches` 行为。
- **匿名 `-u` 与进度输出（`DEFER-PS-07/09/10`）**：裸名/匿名目标 `-u` 仅原子写入配置上游而不污染 `refs/remotes/*`；TTY 环境下自动输出 5 行 Git 风格进度。
