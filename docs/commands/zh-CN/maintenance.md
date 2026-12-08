# `libra maintenance`

运行任务以优化 Git 仓库数据。

## 概要

```
libra maintenance <subcommand> [options]
```

## 说明

`maintenance` 命令运行一组计划维护任务，帮助 Libra 仓库保持高效和健康。它以 Git 的 `git maintenance` 命令（Git 2.29 引入）为模型。

任务可以单独运行，也可以一次全部运行。`--dry-run` 模式可预览将要更改的内容，而不执行任何写入。

## 子命令

### `run`

运行一个或多个维护任务。

```
libra maintenance run [--task <task>] [--auto] [--dry-run] [--[no-]quiet] [--[no-]detach]
```

**选项**

- `--task <task>` — 要运行的任务（可多次给出）。默认运行所有任务。
- `--auto` — 仅运行自动条件成立的任务（见[自动条件（`--auto`）](#自动条件---auto)）。条件不成立或未定义自动条件的任务不会执行，也不出现在 `--json` 输出的 `tasks[]` 中；没有任何任务满足条件时立即以退出码 0 退出，不分离也不取锁。
- `--dry-run` — 报告将要执行的操作，但不做任何更改。
- `--quiet`, `-q` — 抑制进度输出（如 stdout 上的 `Running maintenance task: <task>` 行）。与 `--no-quiet` 同时出现时最后一个生效。
- `--no-quiet` — 在 stdout 显示进度输出，覆盖先前出现的 `-q`/`--quiet`（最后一个生效）。
- `--detach` — 派生分离的后台进程执行所选维护任务，父命令在维护工作完成前即以退出码 0 返回。无论是否携带 `--auto` 均生效（带 `--auto` 时在条件判定通过后再分离）。覆盖先前出现的 `--no-detach`（最后一个生效）。
- `--no-detach` — 在前台同步执行维护任务（默认行为）。覆盖先前出现的 `--detach`（最后一个生效）。

#### 自动条件（`--auto`）

在 `--auto` 模式下，`libra maintenance run` 按各任务自身条件判定是否执行（与 `--detach` 组合时先判定再分离）：

- `loose-objects` — loose 对象总数 ≥ `100` 时执行（固定阈值，不读取 `maintenance.loose-objects.auto`）；执行时仅打包超过两周的 loose 对象。
- `incremental-repack` — pack 文件数 ≥ `5` 时执行（Git 默认阈值为 10 且要求 multi-pack-index）。
- `gc` — 沿用 `gc.auto`（默认 `6700`）：`gc.auto > 0` 且 loose 对象总数 ≥ `gc.auto` 时执行；`gc.auto <= 0` 仅关闭 `gc` 任务，不影响 `loose-objects` 或 `incremental-repack`。
- `pack-refs`、`commit-graph`、`prefetch`、`cache-evict` — 未定义自动条件，在 `--auto` 下不执行，也不出现在 `--json` 的 `tasks[]` 中。

在 `--auto` 下执行满足条件的任务前，Libra 以带界退避等待（默认上界 30 秒）获取 `MaintenanceLock::exclusive`。上界内锁被释放则继续执行维护；超时仍被占用时以退出码 `0` 退出，不执行任何维护任务，也不改动仓库状态。

**支持的任务**

| 任务 | 说明 |
|---|---|
| `gc` | 递归追踪 SQLite refs/reflogs（含 annotated-tag target）、全部 index stage、文件型 stash reflog 的每个条目与 merge/rebase held-autostash sidecar 后删除不可达 loose objects；root 或可达对象损坏/不可读时在删除前 fail-closed。被 prune 的对象在同一趟里删除其 `object_index` 目录行（PD-04——cloud sync 不再通告已删除 blob；孤儿 agent-findings blob 被回收，live-run manifest 引用的保持存活）；`--dry-run` 同时报告两个计数 |
| `loose-objects` | 将旧 loose objects 打包进新的 pack 文件 |
| `pack-refs` | 将单独 ref 文件折叠进 `packed-refs` |
| `incremental-repack` | 重新打包现有 pack 文件 |

维护任务的 repack 使用共享 pack writer 与 Git 的 delta 默认值（`pack.window=10`、`pack.depth=50`）；链深上限转发限制见 `repack` 文档。
| `commit-graph` | 写出 Git-compatible v1 commit-graph 文件（包括通过 EDGE chunk 支持 octopus merges，以及 32-byte OIDs + SHA-256 trailer 的 SHA-256 仓库）。**blake3 仓库跳过该任务**（Git CGPH 没有 blake3 `hash_version`）：发出 warning、不改动已有 `objects/info/commit-graph*`，历史查询回退对象遍历（`log` / `rev-list`） |
| `prefetch` | 预取 remote refs（需要 remote config；会跳过） |

### `register`

为当前仓库注册周期维护。

```
libra maintenance register [--schedule <schedule>]
```

- `--schedule <schedule>` — 类 cron schedule 表达式（默认：`hourly`）。

### `unregister`

取消当前仓库的周期维护注册。

```
libra maintenance unregister
```

### `status`

显示该仓库是否已注册维护。

```
libra maintenance status
```

## 示例

运行所有维护任务：

```
libra maintenance run
```

仅运行满足自动条件的任务并在后台分离执行：

```
libra maintenance run --auto --quiet --detach
```

只运行垃圾回收：

```
libra maintenance run --task gc
```

预览将要执行的操作：

```
libra maintenance run --dry-run
```

用 daily schedule 注册仓库：

```
libra maintenance register --schedule=daily
```

以 JSON 显示注册状态：

```
libra --json maintenance status
```

## 另见

- [`libra gc`](./gc.md)
- [`libra fsck`](./fsck.md)
## Wave AF 补充说明（`CSR2-03`）

- `pack-refs` 维护任务与新增顶层命令 [`libra pack-refs`](./pack-refs.md) 共享松散引用打包与 `MaintenanceLock::shared` 锁语义。
