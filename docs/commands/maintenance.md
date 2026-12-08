# `libra maintenance`

Run tasks to optimize Git repository data.

## Synopsis

```
libra maintenance <subcommand> [options]
```

## Description

The `maintenance` command runs a set of scheduled maintenance tasks that
help keep a Libra repository efficient and healthy. It is modelled after
Git's `git maintenance` command (introduced in Git 2.29).

Tasks can be run individually or all at once. A `--dry-run` mode is
available to preview what would be changed without performing any writes.

## Subcommands

### `run`

Run one or more maintenance tasks.

```
libra maintenance run [--task <task>] [--auto] [--dry-run] [--[no-]quiet] [--[no-]detach]
```

**Options**

- `--task <task>` — Task to run (may be given multiple times). Defaults to all tasks.
- `--auto` — Only run tasks whose automatic trigger condition is met (see [Automatic conditions (`--auto`)](#automatic-conditions---auto)). Tasks whose condition is unmet or undefined are not run and are omitted from `--json` `tasks[]`. When no task qualifies, exits 0 immediately without detaching or taking locks.
- `--dry-run` — Report what would be done without making any changes.
- `--quiet`, `-q` — Suppress progress output (such as `Running maintenance task: <task>` on stdout). When combined with `--no-quiet`, the last flag wins.
- `--no-quiet` — Show progress output on stdout. Overrides an earlier `-q`/`--quiet` (last flag wins).
- `--detach` — Spawn a detached background worker to execute the selected maintenance tasks and return exit 0 before the maintenance work finishes. Works both with and without `--auto` (with `--auto`, detaches only after auto-condition evaluation passes). Overrides an earlier `--no-detach` (last flag wins).
- `--no-detach` — Run maintenance tasks synchronously in the foreground (default). Overrides an earlier `--detach` (last flag wins).

#### Automatic conditions (`--auto`)

Under `--auto`, `libra maintenance run` mirrors Git's `maybe_run_task` gating and evaluates each task's condition before running (and before detaching under `--detach`):

- `loose-objects` — Runs when total loose objects >= `100` (fixed threshold; `maintenance.loose-objects.auto` is intentionally not read). When triggered, only packs loose objects older than 2 weeks.
- `incremental-repack` — Runs when pack file count >= `5` (differs from Git's default of 10 with multi-pack-index).
- `gc` — Reuses `gc.auto` (default `6700`): runs when `gc.auto > 0` and total loose objects >= `gc.auto`. Setting `gc.auto <= 0` disables only the `gc` task and does not disable `loose-objects` or `incremental-repack`.
- `pack-refs`, `commit-graph`, `prefetch`, `cache-evict` — No automatic condition is defined; they do not run under `--auto` and are omitted from `--json` `tasks[]`.

Before executing qualifying tasks under `--auto`, Libra acquires `MaintenanceLock::exclusive` with bounded backoff waiting (default upper bound: 30 seconds). If another process releases the lock within the bound, maintenance proceeds; if the lock remains contended at the deadline, `maintenance run --auto` exits with status `0` without running any tasks or mutating the repository.

**Supported tasks**

| Task | Description |
|---|---|
| `gc` | Remove unreachable loose objects after recursively tracing SQLite refs/reflogs (including annotated-tag targets), every index stage, every file-backed stash reflog entry, and held merge/rebase autostash sidecars; malformed/unreadable roots or reachable objects fail closed before deletion. Pruned objects also drop their `object_index` catalogue rows in the same pass (PD-04 — cloud sync stops advertising deleted blobs; orphaned agent-findings blobs are reclaimed while live-run manifests keep theirs alive); `--dry-run` reports both counts |
| `loose-objects` | Pack old loose objects into a new pack file |
| `pack-refs` | Collapse individual ref files into `packed-refs` |
| `incremental-repack` | Repack existing pack files |

Maintenance repacking uses the shared pack writer with Git's delta defaults (`pack.window=10`, `pack.depth=50`); the chain-cap forwarding limitation is documented under `repack`.
| `commit-graph` | Write a Git-compatible v1 commit-graph file (incl. octopus merges via the EDGE chunk, and SHA-256 repositories with 32-byte OIDs + a SHA-256 trailer). **blake3 repositories skip this task** (Git CGPH has no blake3 `hash_version`): emit a warning, leave any existing `objects/info/commit-graph*` untouched, and rely on object-walk history (`log` / `rev-list`) |
| `prefetch` | Prefetch remote refs (requires remote config; skipped) |

### `register`

Register the current repository for periodic maintenance.

```
libra maintenance register [--schedule <schedule>]
```

- `--schedule <schedule>` — Cron-like schedule expression (default: `hourly`).

### `unregister`

Unregister the current repository from periodic maintenance.

```
libra maintenance unregister
```

### `status`

Show whether this repository is registered for maintenance.

```
libra maintenance status
```

## Examples

Run all maintenance tasks:

```
libra maintenance run
```

Run only tasks whose automatic trigger condition is met:

```
libra maintenance run --auto --quiet --detach
```

Run only garbage collection:

```
libra maintenance run --task gc
```

Preview what would be done:

```
libra maintenance run --dry-run
```

Register the repository with a daily schedule:

```
libra maintenance register --schedule=daily
```

Show registration status as JSON:

```
libra --json maintenance status
```

## See Also

- [`libra gc`](./gc.md)
- [`libra fsck`](./fsck.md)
## Wave AF Notes (`CSR2-03`)

- The `pack-refs` maintenance task shares loose-ref packing and `MaintenanceLock::shared` semantics with the new top-level [`libra pack-refs`](./pack-refs.md) command.
