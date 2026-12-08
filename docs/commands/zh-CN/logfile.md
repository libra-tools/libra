# `libra logfile`

检查 Libra 的 tracing 日志文件配置。镜像 Lore 的 `logfile` 命令。这是用于文件日志 sink 的诊断辅助命令，该 sink 由 `LIBRA_LOG_FILE`、`LIBRA_LOG_ROTATION` 和 `LIBRA_LOG` / `RUST_LOG` 环境变量控制。

## 概要

```
libra logfile info
```

## 说明

`logfile info` 会报告当前进程如何从环境中解析并配置文件日志：

- **enabled** — tracing 是否开启（是否解析到了 filter directive）。
- **file** — `LIBRA_LOG_FILE` 路径；未设置时为 stderr。
- **rotation** — rolling 策略（`never` / `minutely` / `hourly` / `daily`）。
- **filter** — 已解析的 `LIBRA_LOG` / `RUST_LOG` directive（或仅设置 `LIBRA_LOG_FILE` 时使用的 `libra=debug` fallback）。
- **size** — 磁盘上日志文件的总大小和数量（`never` 下是单个文件；否则是所有 rolled file）。

它不需要仓库。

普通输出模式下，启用日志但未设置 `LIBRA_LOG_FILE` 时，tracing 诊断写入 stderr。
`--json` / `--machine` 模式禁用 console tracing，stdout 保留命令结果，stderr
保留结构化错误。需要保留诊断时设置 `LIBRA_LOG_FILE`；文件日志仍使用原过滤器和
轮转配置。`enabled` 字段报告环境中的 filter 配置，与这项 console 限制相互独立。

### 日志文件环境变量

| 变量 | 含义 |
|------|------|
| `LIBRA_LOG_FILE` | append/rolled tracing sink 的路径。未设置时，普通模式的日志写到 stderr（仅当设置 filter 时）；JSON/machine 模式禁用 console tracing。 |
| `LIBRA_LOG_ROTATION` | `never`（默认）、`minutely`、`hourly` 或 `daily`。rolling 时，每个活动文件写作 `<file>.<date-suffix>`，避免单个文件无限增长。Rotation 只按时间 *拆分* 日志 — 它 **不会** 删除旧文件，因此总磁盘占用仍需外部保留策略（例如 `logrotate`，或把 `LIBRA_LOG_FILE` 指向专用目录）。 |
| `LIBRA_LOG` / `RUST_LOG` | `tracing-subscriber` env filter。仅设置 `LIBRA_LOG_FILE` 时回退为 `libra=debug`。 |

### 命令追踪环境变量（`LIBRA_TRACE` / `GIT_TRACE`）

Libra 同时提供轻量级的进程级命令追踪设施，由 `LIBRA_TRACE` 与 Git 兼容回退变量 `GIT_TRACE` 控制。两者均未设置时不进行内存分配与 I/O。追踪行只输出静态命令/子命令名（`trace: built-in: ...`），绝不输出任意参数值，也绝不写入 `--json` stdout。

| 取值 | 行为 | 标记 |
|------|------|------|
| `1`、`true` | 向 stderr 输出一条内建追踪行（`trace: built-in: <command>[ <sub>] invoke`）。裸 `libra --version` 记为 `version`。 | `TRACE-MARK-STDERR` |
| `2` | 向 stderr 输出带 UTC ISO-8601 时间戳的追踪行（`trace: built-in: <ISO8601> <command>[ <sub>] invoke`）。 | `TRACE-MARK-STDERR` |
| `0`、`false` | 静默关闭追踪：不输出 `trace:` 行，不输出 `warning: LIBRA_TRACE`，也不创建追踪文件。 | `TRACE-MARK-OFF` |
| 绝对路径（例如 `/tmp/trace.out`） | 创建或以追加模式写入目标文件（权限遵循 umask）。无法打开目标（例如目录）时向 stderr 打印一次 `warning: LIBRA_TRACE disabled: cannot open trace target` 并禁用追踪，退出码不变。 | `TRACE-MARK-FILE` |
| 整数 fd `0..=1023`（仅 Unix） | 在 Unix 上直接写入继承的文件描述符，不关闭也不复制调用方句柄。超出 `1023` 时警告 `warning: LIBRA_TRACE disabled: fd out of range`；非 Unix 平台警告 `warning: LIBRA_TRACE disabled: fd unsupported on this platform`。 | `TRACE-MARK-FD` |
| `GIT_TRACE`（`LIBRA_TRACE` 未设置时） | 兼容回退别名，使用与 `LIBRA_TRACE` 相同的 sink 解析规则（stderr 级别、`0`/`false`、绝对路径追加、Unix fd）。 | `TRACE-MARK-GIT` |
| 同时设置 `LIBRA_TRACE` 与 `GIT_TRACE` | `LIBRA_TRACE` 无条件优先。启用时向 `LIBRA_TRACE` 目标额外输出一行 `trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE` 并忽略 `GIT_TRACE`；`LIBRA_TRACE` 为 `0`/`false` 时保持关闭且不创建 `GIT_TRACE` 指向的文件。 | `TRACE-MARK-PRECEDENCE` |

## 选项

| 选项 | 说明 | 示例 |
|------|------|------|
| `info` | 显示已解析的日志配置。 | `libra logfile info` |
| `--json` / `--machine` | 结构化 `{ enabled, file, rotation, filter, size_bytes, file_count }`。 | `libra --json logfile info` |

## 退出码

| 代码 | 含义 |
|------|------|
| `0` | 配置已报告。 |

## 示例

```bash
# 显示当前环境下日志会写到哪里。
libra logfile info

# 按天滚动日志并检查解析后的配置。
LIBRA_LOG_FILE=/var/log/libra/libra.log LIBRA_LOG_ROTATION=daily libra logfile info

# 面向工具的结构化输出。
libra --json logfile info
```

## 与 Git 对比

Git 没有等价命令；这是 Libra 的诊断扩展（类似 Lore 的 `logfile`），在 [`COMPATIBILITY.md`](../../../COMPATIBILITY.md) 中分类为 `intentionally-different`。

## Wave AH 补充说明（`GIC-06`）

- **完整 `LIBRA_TRACE` / `GIT_TRACE` 兼容（`#663`）**：`LIBRA_TRACE`（优先于 `GIT_TRACE`）支持 Git shell 引号 `trace: built-in:` 参数输出（含密钥/URL/查询参数脱敏）、`trace: run_command:`/`trace: exec:` 子进程追踪、跨进程环境继承、`O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC` `0o600` 文件落盘及并行 `fetch` 任务追踪（`t3701#73`、`TC-0038..TC-0042`）。
