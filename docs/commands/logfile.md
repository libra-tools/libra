# `libra logfile`

Inspect Libra's tracing log-file configuration. Mirrors Lore's `logfile`
command. This is a diagnostic helper for the file-logging sink controlled by the
`LIBRA_LOG_FILE`, `LIBRA_LOG_ROTATION`, and `LIBRA_LOG` / `RUST_LOG` environment
variables.

## Synopsis

```
libra logfile info
```

## Description

`logfile info` reports how the current process would configure file logging,
resolved from the environment:

- **enabled** — whether tracing is on (a filter directive was resolved).
- **file** — the `LIBRA_LOG_FILE` path, or stderr when unset.
- **rotation** — the rolling strategy (`never` / `minutely` / `hourly` / `daily`).
- **filter** — the resolved `LIBRA_LOG` / `RUST_LOG` directive (or the
  `libra=debug` fallback used when only `LIBRA_LOG_FILE` is set).
- **size** — the total size and count of the log file(s) on disk (the single
  file under `never`, or every rolled file otherwise).

It needs no repository.

In human output mode, logging enabled without `LIBRA_LOG_FILE` writes tracing
diagnostics to stderr. Under `--json` / `--machine`, console tracing is disabled:
stdout carries command results and stderr carries structured errors. Set
`LIBRA_LOG_FILE` to retain tracing diagnostics in these modes; filtering and
rotation still apply to that file. The `enabled` field reports the environment's
filter configuration, independently of this console restriction.

### Log-file environment variables

| Variable | Meaning |
|----------|---------|
| `LIBRA_LOG_FILE` | Path of the append/rolled tracing sink. When unset, logs go to stderr in human output mode (only if a filter is set); JSON/machine mode disables console tracing. |
| `LIBRA_LOG_ROTATION` | `never` (default), `minutely`, `hourly`, or `daily`. When rolling, each active file is written as `<file>.<date-suffix>` so no single file grows without limit. Rotation only *splits* logs by time — it does **not** delete old files, so total disk usage still needs external retention (e.g. `logrotate`, or point `LIBRA_LOG_FILE` at a dedicated directory). |
| `LIBRA_LOG` / `RUST_LOG` | `tracing-subscriber` env filter. Falls back to `libra=debug` when only `LIBRA_LOG_FILE` is set. |

### Command trace environment variables (`LIBRA_TRACE` / `GIT_TRACE`)

Libra also provides lightweight process-level command invocation tracing via
`LIBRA_TRACE` and its Git-compatible fallback `GIT_TRACE`. When neither
variable is set, startup tracing performs no allocations and no I/O. Trace
lines emit only static command/subcommand names (`trace: built-in: ...`), never
arbitrary argument values, and never write to `--json` stdout.

| Value | Behavior | Reference |
|-------|----------|-----------|
| `1`, `true` | Emit a built-in command trace line (`trace: built-in: <command>[ <sub>] invoke`) to stderr. Bare `libra --version` logs `version`. | `TRACE-MARK-STDERR` |
| `2` | Emit a UTC ISO-8601 timestamp immediately after `trace: built-in: ` on stderr (`trace: built-in: <ISO8601> <command>[ <sub>] invoke`). | `TRACE-MARK-STDERR` |
| `0`, `false` | Silently disable tracing: emit no `trace:` line, emit no `warning: LIBRA_TRACE`, and create no trace file. | `TRACE-MARK-OFF` |
| Absolute path (e.g. `/tmp/trace.out`) | Create or append to the target file with mode governed by umask. If the path cannot be opened (for example, a directory), print `warning: LIBRA_TRACE disabled: cannot open trace target` once to stderr and continue without altering the exit code. | `TRACE-MARK-FILE` |
| Integer fd `0..=1023` (Unix only) | On Unix, write directly to the inherited descriptor without closing or duplicating it. Values above `1023` warn `warning: LIBRA_TRACE disabled: fd out of range`; non-Unix targets warn `warning: LIBRA_TRACE disabled: fd unsupported on this platform`. | `TRACE-MARK-FD` |
| `GIT_TRACE` (when `LIBRA_TRACE` is unset) | Fallback alias using the exact same sink parsing rules (stderr levels, `0`/`false`, absolute path append, Unix fd). | `TRACE-MARK-GIT` |
| Both `LIBRA_TRACE` and `GIT_TRACE` set | `LIBRA_TRACE` wins unconditionally. When active, Libra emits `trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE` to the `LIBRA_TRACE` sink and ignores `GIT_TRACE`. When `LIBRA_TRACE` is `0`/`false`, tracing stays off and no `GIT_TRACE` file is created. | `TRACE-MARK-PRECEDENCE` |

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `info` | Show the resolved log configuration. | `libra logfile info` |
| `--json` / `--machine` | Structured `{ enabled, file, rotation, filter, size_bytes, file_count }`. | `libra --json logfile info` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Configuration was reported. |

## Examples

```bash
# Show where logs would go with the current environment.
libra logfile info

# Roll the log daily and inspect the resolved config.
LIBRA_LOG_FILE=/var/log/libra/libra.log LIBRA_LOG_ROTATION=daily libra logfile info

# Structured output for tooling.
libra --json logfile info
```

## Comparison with Git

Git has no equivalent; this is a Libra diagnostic extension (like Lore's
`logfile`), classified `intentionally-different` in
[`COMPATIBILITY.md`](../../COMPATIBILITY.md).

## Wave AH Notes (`GIC-06`)

- **Full `LIBRA_TRACE` / `GIT_TRACE` compatibility (`#663`)**: `LIBRA_TRACE` (taking precedence over `GIT_TRACE`) now emits Git shell-quoted `trace: built-in:` arguments (with secret, credential-in-URL, and query-parameter redaction), `trace: run_command:` / `trace: exec:` child traces, cross-process env inheritance, `O_NOFOLLOW|O_NONBLOCK|O_CLOEXEC` `0o600` file sinks, and parallel `fetch` task tracing (`t3701#73`, `TC-0038..TC-0042`).
