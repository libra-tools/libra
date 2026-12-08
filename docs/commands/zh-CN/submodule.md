# `libra submodule`

初始化、更新并管理以 `0o160000` gitlink 与 `.gitmodules` 登记的嵌套子模块仓库。

## 用法

```bash
libra submodule [--quiet] [--cached]
libra submodule status [--cached] [--recursive] [<PATH>...]
libra submodule add [-b <BRANCH>] [-f] [--name <NAME>] [--reference <REPO>] [--depth <DEPTH>] [--dissociate] [-q] <REPOSITORY> [<PATH>]
libra submodule init [-q] [<PATH>...]
libra submodule update [--init] [--recursive] [--remote] [-N|--no-fetch] [--[no-]recommend-shallow] [-f] [--checkout|--rebase|--merge] [--reference <REPO>] [--dissociate] [--depth <DEPTH>] [-j <N>] [-q] [<PATH>...]
libra submodule deinit [-f] [--all] [-q] [<PATH>...]
libra submodule foreach [--recursive] [-q] <COMMAND>...
libra submodule sync [--recursive] [-q] [<PATH>...]
libra submodule set-url [-q] <PATH> <NEWURL>
libra submodule set-branch [-b <BRANCH> | -d] [-q] <PATH>
libra submodule summary [--cached] [--files] [-n <N>] [<COMMIT_OR_PATH>...]
libra submodule absorbgitdirs [<PATH>...]
```

## 说明

`libra submodule` 在 SQLite 与 Redb 双后端上均支持与 Git 对齐的子模块管理工作流：

- 读写 `.gitmodules`（`submodule.<name>.path`、`url`、`branch`、`shallow`、`update`）并将活动子模块登记同步到本地仓库配置。
- 在主仓索引中以 `0o160000` gitlink 条目记录子模块提交，并将吸收后的子模块元数据存于 `<superproject-gitdir>/modules/<name>/` 并通过 `gitdir:` 指针链接。
- 支持浅子模块推荐（`submodule.<name>.shallow = true` 及 `--recommend-shallow` / `--no-recommend-shallow`），并与 [`libra clone`](clone.md) 的 `--recurse-submodules`、`--shallow-submodules`、`--remote-submodules`、`--also-filter-submodules`、`-j` 协同工作。
- 省略子命令时默认执行 `libra submodule status`。

相关命令：[`libra clone`](clone.md)、[`libra status`](status.md) 与 [`libra update-index`](update-index.md)。

## 子命令与选项

### 顶层选项

| 选项 | 短选项 | 说明 | 默认值 |
|------|--------|------|--------|
| `--quiet` | `-q` | 抑制信息性进度输出 | 关闭 |
| `--cached` | | 默认 `status` 时显示主仓索引中的 gitlink 提交而非子模块 `HEAD` | 关闭 |
| `--json` | `-J` | 输出结构化 JSON 结果 | 关闭 |
| `--machine` | | 输出单行紧凑 NDJSON | 关闭 |

### 11 个子命令概览

- `status [--cached] [--recursive] [<PATH>...]`：显示已登记子模块状态（`-` 未初始化、`+` 检出提交与索引不同、` ` 一致、`U` 合并冲突）。
- `add [-b <BRANCH>] [-f] [--name <NAME>] [--reference <REPO>] [--depth <DEPTH>] [--dissociate] [-q] <REPOSITORY> [<PATH>]`：克隆仓库并登记到 `.gitmodules` 与本地配置，暂存 `.gitmodules` 和 `0o160000` gitlink。
- `init [-q] [<PATH>...]`：将 `.gitmodules` 中的子模块 URL 与配置登记到本地仓库配置。
- `update [--init] [--recursive] [--remote] [-N|--no-fetch] [--[no-]recommend-shallow] [-f] [--checkout|--rebase|--merge] [--reference <REPO>] [--dissociate] [--depth <DEPTH>] [-j <N>] [-q] [<PATH>...]`：按主仓 gitlink 或远端跟踪分支更新子模块。
- `deinit [-f] [--all] [-q] [<PATH>...]`：从本地配置注销子模块并清理其工作树。
- `foreach [--recursive] [-q] <COMMAND>...`：在每个已检出子模块中执行 shell 命令，注入 `$name`、`$sm_path`、`$displaypath`、`$sha1` 与 `$toplevel`。
- `sync [--recursive] [-q] [<PATH>...]`：根据 `.gitmodules` 同步子模块远端 URL 与本地配置。
- `set-url [-q] <PATH> <NEWURL>`：更新 `.gitmodules` 与本地配置中的子模块 URL。
- `set-branch [-b <BRANCH> | -d] [-q] <PATH>`：设置（`-b`）或清除（`-d`）子模块跟踪分支。
- `summary [--cached] [--files] [-n <N>] [<COMMIT_OR_PATH>...]`：汇总指定提交与索引/工作树之间的子模块提交差异。
- `absorbgitdirs [<PATH>...]`：将子模块内嵌 `.libra` 目录吸收至主仓 `modules/` 并写 `gitdir:` 指针文件。

## 示例

```bash
libra submodule add https://example.com/lib.git libs/lib     # 添加并暂存子模块
libra submodule status --recursive                           # 递归查看子模块状态
libra submodule update --init --recursive                    # 初始化并更新子模块
libra submodule update --remote --merge                      # 按远端跟踪分支更新子模块
libra submodule foreach --recursive 'echo $name $sm_path'    # 在各子模块中执行命令
libra submodule set-url libs/lib https://example.com/new.git # 修改并同步子模块 URL
libra submodule absorbgitdirs                                # 吸收内嵌 .libra 目录至 modules/
libra submodule deinit -f libs/lib                           # 注销并清理子模块工作树
libra --json submodule status                                # 输出结构化 JSON 状态
```

## 结构化输出

启用 `--json` 或 `--machine` 时，`submodule status` 输出：

```json
{
  "ok": true,
  "command": "submodule",
  "data": {
    "subcommand": "status",
    "submodules": [
      {
        "state": " ",
        "oid": "0123456789abcdef0123456789abcdef01234567",
        "path": "libs/lib",
        "describe": "heads/main"
      }
    ]
  }
}
```

其它子命令返回 `{ "ok": true, "command": "submodule", "data": { "subcommand": "<name>", ... } }`。

## 兼容性

| 功能 | Libra | Git | jj |
|------|-------|-----|----|
| 11 个核心子命令（`status`/`add`/`init`/`update`/`deinit`/`foreach`/`sync`/`set-url`/`set-branch`/`summary`/`absorbgitdirs`） | 已支持 | 已支持 | N/A |
| `.gitmodules` 与 `0o160000` gitlink | 已支持 | 已支持 | N/A |
| 浅子模块推荐（`--[no-]recommend-shallow`） | 已支持 | 已支持 | N/A |
| `clone --recurse-submodules` / `--shallow-submodules` / `--remote-submodules` / `--also-filter-submodules` / `-j` | 已支持 | 已支持 | N/A |
| `grep --recurse-submodules` 子模块内容检索 | 延后（`DEFER-SM-03`） | 已支持 | N/A |
| 结构化 JSON 输出 | `--json` / `--machine` | N/A | N/A |

## 退出码与错误处理

| 场景 | StableErrorCode | 退出码 |
|------|-----------------|--------|
| 操作成功 | — | `0` |
| 不在 Libra 仓库内 | `LBR-REPO-001` | `128` |
| 参数非法或未知子模块路径 | `LBR-CLI-002` / `LBR-CLI-003` | `129` / `128` |
| 存在脏工作树且未传 `--force` 或合并冲突 | `LBR-CONFLICT-001` / `LBR-CONFLICT-002` | `128` |
| 网络、传输或文件系统 I/O 失败 | `LBR-NET-001` / `LBR-IO-001` / `LBR-IO-002` | `128` |
