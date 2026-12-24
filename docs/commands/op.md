# `libra op`

Inspect and restore command-level operation history.

## Synopsis

```bash
libra op log [OPTIONS]
libra op show [OPTIONS] <OP_REF>
libra op restore [OPTIONS] <OP_REF>
libra op reconcile [OPTIONS]
```

## Description

`libra op` provides a command-line surface over the Operation v2 graph.

It currently supports these subcommands:

- `op log`: list recorded operations with pagination and optional command filter.
- `op show`: inspect one operation and, optionally, the captured restore view.
- `op restore`: move HEAD and branch refs back to a previously captured view.
- `op reconcile`: converge concurrent operation heads when their states are
  provably unambiguous.

## Operation References

`<OP_REF>` may be either:

- A concrete operation id, for example `019e3f00-8ee5-7e62-a54c-0ab1f1bba0f9`
- A reflog-style index, for example `@{0}` for the newest operation or `@{1}`
  for the previous one

Indices use one newest-first history across Operation v2 records. Entries such
as `external.snapshot`, undo, redo, and reconcile appear in that same history.
The `index` in `op log --json` is the zero-based index for the complete history;
command filters and pagination do not renumber it. Thus `op show @{n}` and
`op restore @{n}` target the operation displayed at index `n`.

## `libra op log`

List operation history.

```bash
libra op log [--page <N>] [-n <PER_PAGE>] [--command <NAME>] [--verbose]
```

### Options

### `-n, --number <PER_PAGE>`

Number of operations to show per page. Defaults to `50`.

```bash
libra op log -n 20
```

### `--page <N>`

Page number to display. Defaults to `1`.

```bash
libra op log --page 2 -n 20
```

### `--command <NAME>`

Filter operations by exact command name, such as `branch` or `op restore`.

```bash
libra op log --command branch
libra op log --command "op restore"
```

### Read-only query forms do not record operations

Some repository commands have query forms that inspect state without mutating
refs or config. Those forms are classified `ReadOnly` and do **not** append an
Operation v2 entry (so `op log --command <name>` totals stay unchanged).

Branch query forms that do not record:

- bare `libra branch` (list)
- `libra branch -l` / `-r` / `-a`
- `libra branch --show-current`
- `libra branch -v` / `-vv`
- list filters: `--contains`, `--no-contains`, `--merged`, `--no-merged`,
  `--points-at`, `--sort`, `--format`, `--column`, `--no-column`, `--ignore-case`
- idempotent `libra branch -u <upstream>` when the **target** branch already
  tracks that upstream (the target is `<branch>` when given, otherwise HEAD)

Mutating branch forms (create, delete, rename, copy, non-idempotent `-u`,
`--unset-upstream`, `--edit-description`, `branch reset`, …) still record one
operation each.

Tag query forms that do not record:

- bare `libra tag` and `libra tag -l`
- `-n`, `--contains`, `--no-contains`, `--points-at`, `--merged`, `--no-merged`,
  `--sort`, `--column`, `--no-column` (including `--no-column <pattern>`)
- `libra tag --verify` / `-v`

Creating or deleting a tag still records one operation.

Remote query forms that do not record:

- `libra remote -v` and `libra remote show` (with or without a name)
- `libra remote show --no-query` and a live `libra remote show <name>` (the live
  form contacts the remote and does not write local refs or config)
- `libra remote get-url`
- `libra remote prune --dry-run`

`add`, `remove`, `rename`, `set-url`, non-dry-run `prune`, `set-head`,
`set-branches`, and `update` still record one operation each.

Reflog query forms that do not record:

- bare `libra reflog` and `libra reflog show` (including `show HEAD`)
- `libra reflog exists`
- `libra reflog expire --dry-run`

`reflog delete` and `reflog expire` without `--dry-run` still record one
operation each.

Notes query forms that do not record:

- bare `libra notes` and `libra notes list`
- `libra notes show` and `libra notes get-ref`
- `libra notes prune --dry-run`

`add`, `append`, `edit`, `copy`, `remove`, `merge`, and `prune` without
`--dry-run` still record one operation each.

### `--verbose`

Show one operation as a multi-line block with actor, status, and timestamp.

```bash
libra op log -n 5 --verbose
```

## `libra op show`

Inspect a single operation.

```bash
libra op show [--view] <OP_REF>
```

### Options

### `--view`

Print the captured restore view, including HEAD target and refs.

```bash
libra op show @{0} --view
```

## `libra op restore`

Restore the supported HEAD/ref state from a previously captured operation view,
not arbitrary working-tree or nested-repository contents. HEAD and the
captured branch refs are reset to the target view, and local branches that are
absent from that view are pruned, so the restore reproduces the operation's
exact local-branch set. The restored HEAD branch is always kept; remote-tracking
refs are never pruned. The Libra-owned capture and history branches — `traces`
(`refs/libra/traces`, legacy name `agent-traces`), `intent`, and the AI history
branch `libra/intent` — keep their current values: agent hook callbacks advance
them without recording an operation, so a restore never rewinds, prunes, or
recreates them from the view (the `--dry-run` preview lists them as kept).

```bash
libra op restore [--force] [--dry-run] <OP_REF>
```

### Options

### `--force`

Allow restore to proceed even if the working tree is dirty. This does not add
restore capabilities or turn a `Partial` capture into a complete snapshot.

```bash
libra op restore @{0} --force
```

### `--dry-run`

Show the target HEAD and refs without writing a new restore operation.

```bash
libra op restore @{0} --dry-run
```

## Examples

```bash
# List the newest ten operations
libra op log -n 10

# Show only branch operations on page 2
libra op log --command branch --page 2 -n 5

# Inspect the latest operation and its view snapshot
libra op show @{0} --view

# Restore to the previous operation view
libra op restore @{1}

# Preview a restore without changing repository state
libra op restore @{1} --dry-run
```

## `libra op doctor`

Diagnose operation object closure, heads, unfinished journals, and the
workspace pointer. Read-only by default; `--fix` performs journal recovery and
pointer rebuild, `--dry-run` only reports the planned repairs.

```bash
libra op doctor [--fix] [--dry-run]
```

`--fix` recovers interrupted operations that never reached a terminal state.
A command that already published its head (the operation completed its mutation
before the process died) is advanced to `success` and, when it is the current
head, the workspace pointer is rebuilt to its captured view. A globally
orphaned running operation (crash before head publication) is failed closed;
the next mutation boundary records any on-disk drift as an external snapshot.


## Notes

- `op restore` records a new `op restore` operation on success.
- `op restore --dry-run` does not write a new operation.
- Agent hook callbacks (`libra hooks <provider> <event>` and the hidden
  `libra agent hooks` alias) are never recorded as operations: they do not
  appear in `op log` and are never an `op undo` / `op restore` target. Their
  capture state lives in the capture catalog and on `refs/libra/traces` (see
  `docs/commands/hooks.md`). Operation views still snapshot that ref, but
  `op undo` / `op redo` / `op revert` / `op restore` keep it at its current
  value, so checkpoints captured after the target view stay reachable.
- Restore resets HEAD and the branch refs captured in the target view, and
  prunes local branches that are absent from that view (the restored HEAD branch
  is always kept; the Libra-owned capture and history branches `traces`,
  `agent-traces`, `intent`, and `libra/intent` keep their current values;
  remote-tracking refs are left untouched).
- A repository-wide restore (`--what all --confirm-repo-wide`) refuses to run
  when it would delete the HEAD of a linked worktree that is absent from the
  target snapshot; such a worktree was created after the snapshot, and its HEAD
  must be recreated or checked out after the restore.

### Operation-scoped execution

For mutations routed through the v2 operation middleware, each operation keeps
its own pinned repository/worktree request context, including across asynchronous
work. Independent linked worktrees use their own private gitdirs and scope
leases even when they share repository storage; this lease does not serialize
them with each other. Other repository locks and command restrictions still apply.

The scope lease at `<private-gitdir>/info/operation-v2.lock` makes one
non-waiting acquisition attempt: the default contention wait is zero, with no
retry loop. A competing operation in the same scope is refused before its
business callback or operation journal starts. A busy error identifies the
scope and lock path; wait for the other operation to finish, then retry.

The lock is owned by an open file and released when that file closes. The lock
file itself may remain after the operation. **Do not delete it to resolve
contention**, or replace the private metadata directory while operations are
active. These rules do not promise a hard deadline for arbitrary filesystem
I/O or safety under arbitrary concurrent ancestor replacement. They add no
CLI flags or environment/configuration settings.

The persistent lock follows the repository's existing
`core.sharedRepository` file permissions. In a group/all/numeric shared
repository, a lock first created by one user remains openable by the users that
the shared mode permits; the default/false/umask modes continue to follow the
process umask.

### Historical Code UI isolated-task sync-back operations

This section records behavior of the removed `libra code` DAG tasks. Current
`libra agent` does not run these tasks or publish `agent.task.sync-back` through
this flow. Those tasks ran tools in a temporary copy or FUSE workspace, not a
true linked worktree with its own operation scope. Mutating tool calls there
still passed permission, hardening, audit, redaction, and sandbox checks, but
did not each publish an `agent.tool.*` operation against the main workspace.

After a task finished, Libra serialized replay into the main workspace. A
successful replay that changed the captured view published one
`agent.task.sync-back` `WorkspaceMutation`; its `causal_context_id` stored the
task UUID so the operation could be attributed to the task. A replay that left
the view unchanged did not create an operation.

If the main scope lease was busy, the scheduler first retried only sync-back
with a short bounded backoff, preserving the completed task workspace without
consuming the task's fresh-baseline retry budget. Persistent contention could
then use the normal task retry policy. An operation pointer/CAS change before
replay instead required a fresh baseline. If replay completed but post-snapshot
or operation publication failed, Libra did **not** retry automatically: the
main workspace might already have contained the task changes. Historical
recovery guidance was to inspect `libra status` and `libra op log` before
deciding whether to recover or rerun.

### HEAD capture authority

New v2 captures read the pinned worktree scope's SQLite HEAD row, not a HEAD
sidecar file or a fabricated `main` fallback. Missing, duplicate or corrupt
HEAD rows, and query failures, reject capture rather than report a successful
snapshot with an assumed HEAD. A valid detached HEAD commit remains a referenced
snapshot root, and HEAD-only changes affect the new snapshot's content identity.
This behavior is part of the Operation v2 capture contract and is covered by
the operation restore and multi-worktree verification gates.

This correction does not rewrite existing immutable manifests or establish
that actual garbage-collection data loss has occurred. It adds neither full
restore support nor concurrent mixed-hash snapshot support.

### Current-branch capture contract

The operation-v2 behavior below is the sole runtime capture contract. A v2
`Full` capture is not a promise of full restore support.

- For a stable worktree, a tracked gitlink (index mode `160000`) and its
  descendants are opaque to the parent snapshot: nested content must not be
  enumerated, read, or persisted as parent-repository snapshot blobs. This is
  not a submodule backup feature.
- The boundary must hold for lexical paths and physical directory aliases,
  including case/Unicode spelling aliases on filesystems that identify them as
  the same directory. A different spelling must not bypass the boundary.
- A nonliteral file or symlink path with the same filesystem identity can also
  represent a hardlink alias. When the scanner cannot safely establish the
  boundary, it must omit unsafe capture and mark the snapshot `Partial`, rather
  than assume the path is safe. This is not a claim that every hardlink causes
  `Partial`.
- A corrupt/unreadable index or unknown filesystem identity must likewise lead
  to conservative `Partial` capture, never an unrestricted scan based on an
  assumed empty index. Missing content must not be reported as fully captured.
- Ignore checks use the scan's original deadline, not a fresh budget for each
  path. An unknown ignore decision, a failed ignore-file read (including invalid
  UTF-8), or expiry of that deadline makes capture `Partial` and discards the
  visible-file listing; files from that rejected listing are not hashed or
  persisted. An unreadable rule set is not treated as an empty, permissive one.
- If the scan deadline expires while hashing a file, capture stops with
  completeness `Partial`. The unfinished file is omitted. A worker that stops
  without a hash before the deadline still reports an error.
- When identity drift is detected, the listing is likewise discarded and capture
  marked `Partial`. Snapshotting does not freeze the external filesystem or
  guarantee an atomic view under arbitrary continuous concurrent changes,
  including ABA changes away and back between checks. Listing may read ignore
  rules; it is not metadata-only. The scan deadline is not a 30-second hard
  deadline for all capture phases or arbitrary filesystem I/O.
- Command outcome, snapshot completeness, and restorability are separate. A
  failed command can still leave operation/pre-snapshot records; this does not
  permit capturing opaque nested content. Neither `Full` nor `--force` grants
  restore support for uncaptured contents or unsupported state.

## `libra op reconcile`

Converge concurrent operation heads when their states are provably
unambiguous (plan-20260822 OL-13).

```bash
libra op reconcile [--dry-run]
```

Concurrent publications (for example, two CLI processes or two worktrees
publishing against the same operation head set) are retained as sibling
heads: the second publisher is fenced by the head compare-and-swap and then
recorded as an additional head instead of overwriting the first. While more
than one head exists, undo/redo/revert/restore refuse to run (`refusing to
guess`) because there is no single current head.

`op reconcile` inspects every sibling head's captured view and:

- converges the head set when every shared reference agrees across the
  concurrent views: it records one append-only `reconcile` operation with all
  siblings as explicit parents and advances the head set to that single node;
- reports every reference whose target differs between heads (including both
  observed targets) and leaves the head set untouched when at least one
  conflict exists — reconciliation never guesses a winner.

The reconcile operation itself changes no repository content; it only records
the convergence point so subsequent undo/restore operations have a single
unambiguous head to anchor on.

Exit status is `0` for convergence or `nothing to reconcile`, and non-zero
when conflicts are reported (the JSON output carries `outcome: "conflicted"`
with the full conflict list).

The forward-only database transition is documented under
[operation-v2 convergence](init.md#operation-v2-convergence).

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes.
