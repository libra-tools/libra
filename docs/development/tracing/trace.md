# Process-Level Tracing (`LIBRA_TRACE` and `GIT_TRACE`)

> **Status:** Active implementation (`src/utils/trace.rs`, wired in `src/main.rs`), delivered by [`docs/development/plan/issues/663.md`](../plan/issues/663.md).

## Purpose

Libra provides a Git-compatible process-level command invocation trace facility controlled by `LIBRA_TRACE` and the fallback alias `GIT_TRACE`. It is independent of structured `tracing-subscriber` logging (`LIBRA_LOG` / `RUST_LOG` / `LIBRA_LOG_FILE`) and exists so operators and upstream Git compatibility harnesses (such as `t3701-add-interactive.sh#73`) can observe built-in command invocations without leaking secrets or polluting `--json` stdout.

## Entry Point and Lifecycle

1. Internal helper processes in `src/main.rs` (`run_*_helper_if_requested`, `run_status_io_worker_if_requested`) return before startup tracing runs, so helper subprocesses do not emit duplicate trace lines.
2. Immediately after `init_tracing()` and collecting `argv`, `main()` calls `libra::utils::trace::emit_startup_trace(&argv)` before both the desktop UI branch and `cli::parse`.
3. **Zero-overhead fast path (ADR-TR-03):** When neither `LIBRA_TRACE` nor `GIT_TRACE` is set in the environment, `emit_startup_trace` returns immediately with zero heap allocation and zero filesystem I/O.
4. **Best-effort error handling (ADR-TR-03):** Any sink open/write error emits a single fixed warning line to stderr and disables tracing for the invocation without changing the command exit code.

## Value Semantics and Precedence

| Behavior Axis | Contract | Marker |
|---|---|---|
| Stderr levels (`1`, `true`, `2`) | `1` and `true` (case-insensitive) emit `trace: built-in: <command>[ <sub>] invoke` to stderr (bare `libra --version` logs `version`). `2` inserts an ISO-8601 UTC timestamp immediately after `trace: built-in: `. Trace output never writes to `--json` stdout. | `TRACE-MARK-STDERR` |
| Explicit off (`0`, `false`) | `0`, `false` (case-insensitive), or empty string silently disable tracing: no `trace:` line, no `warning: LIBRA_TRACE`, no file created, exit code unchanged. | `TRACE-MARK-OFF` |
| Absolute file sink | An absolute path opens with `OpenOptions::new().create(true).append(true)` (file mode governed by umask). Subsequent invocations append lines. Open failure (for example, a directory path or unaccepted relative path) emits `warning: LIBRA_TRACE disabled: cannot open trace target` once to stderr and emits no `trace: built-in:` line. | `TRACE-MARK-FILE` |
| Unix file descriptor sink | Pure classifier `classify_fd(raw, unix: bool)` accepts ASCII digits `0..=1023` when `unix == true` (`Fd(n)`), returns `OutOfRange` for `> 1023`, and returns `Unsupported` when `unix == false`. At runtime on `#[cfg(unix)]`, fds `3..=1023` are written directly via `libc::write` (retrying `EINTR`, never calling `dup` or `close`, never writing to stdin `0` or stdout `1`). Out-of-range fds emit `warning: LIBRA_TRACE disabled: fd out of range`; non-Unix targets emit `warning: LIBRA_TRACE disabled: fd unsupported on this platform`. | `TRACE-MARK-FD` |
| `GIT_TRACE` fallback | When `LIBRA_TRACE` is unset, `GIT_TRACE` resolves through the exact same parser and sinks (`1`/`true`/`2`, `0`/`false`, absolute path append, Unix fd). | `TRACE-MARK-GIT` |
| `LIBRA_TRACE` precedence | When both variables are set, `LIBRA_TRACE` always wins (ADR-TR-01). If active, Libra emits `trace: built-in: precedence: LIBRA_TRACE overrides GIT_TRACE` alongside the command invoke line to the `LIBRA_TRACE` sink and never creates any `GIT_TRACE` file. If `LIBRA_TRACE` is `0`/`false`, tracing stays off and no `GIT_TRACE` file is created. | `TRACE-MARK-PRECEDENCE` |

## Security and Redaction (ADR-TR-02)

- `extract_command_tokens` matches argv tokens strictly against a static allowlist of Libra command and subcommand names (skipping leading global flags and their value arguments), falling back to `"version"` (`--version`/`-V`), `"help"` (`--help`/`-h`), or `"cli"`. Arbitrary argument values (such as `--token SECRET`) are never emitted.
- `redact_trace_url` delegates to `crate::utils::redact::redact_url_credentials` so any URL rendered into future trace extensions strips embedded credentials.
- Trace lines never contain `not-changed`.

## Verification Surface

- Unit tests (`src/utils/trace.rs`):
  - `utils::trace::stderr_card` (`I663-01`)
  - `utils::trace::off_card` (`I663-06`)
  - `utils::trace::file_card` (`I663-03`)
  - `utils::trace::fd_card` (`I663-04`)
  - `utils::trace::git_trace_card` (`I663-02`)
  - `utils::trace::precedence_card` (`I663-05`)
- Integration tests (`tests/command/logfile_test.rs`):
  - `command::logfile_test::trace_stderr_card` (`I663-01`)
  - `command::logfile_test::trace_off_card` (`I663-06`)
  - `command::logfile_test::trace_file_card` (`I663-03`)
  - `command::logfile_test::trace_fd_card` (`I663-04`)
  - `command::logfile_test::git_trace_card` (`I663-02`)
  - `command::logfile_test::trace_precedence_card` (`I663-05`)

## Deferred Extensions

- `GIT_TRACE_PERFORMANCE` / `_CURL` / `_PACKET` / `_SHALLOW` family (`DEFER-I663-01`)
- `exec` / `run_command` child-spawn trace lines (`DEFER-I663-02`)
- Redacted argument value logging (`DEFER-I663-03`)
- Windows handle/fd sink semantics (`DEFER-I663-04`)
- Cross-process trace inheritance (`DEFER-I663-05`)
