# `libra symbolic-ref`

Read, update, or delete symbolic references (`HEAD`, `refs/remotes/<remote>/HEAD`, and generic symbolic refs).

## Synopsis

```bash
libra symbolic-ref [--short] [--quiet] [--no-recurse] [<name>]
libra symbolic-ref <name> <ref>
libra symbolic-ref (-d | --delete) <name>
```

## Description

`libra symbolic-ref` is a Git-compatible plumbing command for inspecting,
updating, and deleting symbolic references across both the SQLite and Redb
storage backends.

- **Local `HEAD`**: stored in the worktree-scoped `reference` `Head` row.
  Reading prints `refs/heads/<branch>` (or follows any chained symbolic ref
  unless `--no-recurse` is passed). Writing accepts `refs/heads/<branch>`
  (including unborn branches) and refuses pointing at a branch already checked
  out in another worktree. Deleting `HEAD` is permanently refused with exit
  `128` (`deleting 'HEAD' is not allowed`).
- **Remote `HEAD` (`refs/remotes/<remote>/HEAD`)**: stored in the shared
  remote `Head` row. Writing accepts a branch ref under the *same* remote
  (`refs/remotes/<remote>/<branch>`, including dangling branch names) and
  rejects empty branches, non-`refs/remotes/` targets, or cross-remote targets
  with `LBR-CLI-003` (exit `128`) and zero writes. Direct (detached OID) and
  symbolic remote `HEAD` forms never overwrite each other: if a direct remote
  `HEAD` row exists, `symbolic-ref` set, read, and delete all fail closed while
  preserving the direct OID; conversely, if a symbolic remote `HEAD` exists,
  `update-ref` refuses `update`/`create`/`delete`/`verify` (including
  `--no-deref` and stdin `option no-deref`).
- **Generic symbolic refs (`refs/*` and uppercase root-level refs such as
  `DANGLING_HEAD`)**: stored in the Repository-only `symbolic_reference` table
  (SQLite) / `symbolic_reference` table (Redb). Shared `refs/*` entries are
  visible across the main worktree and all linked worktrees; root-level entries
  are isolated per worktree and cleaned up on worktree removal/prune. Targets
  are stored verbatim (dangling targets such as `nowhere` and self-references
  are permitted). Creating a generic symbolic ref that collides with an existing
  direct ref or `/` parent/child refname is rejected atomically with zero writes.

By default, reading follows symbolic chains across `symbolic_reference`, local
`HEAD`, and `refs/remotes/<remote>/HEAD` inside a single consistent read
snapshot (up to 32 hops, with cycle detection and fail-closed handling if a
chain terminates at a detached `HEAD`). Pass `--no-recurse` to print only the
immediate target without following further hops (this succeeds even on
self-references).

When a target ref is missing or not symbolic:
- Plain and `--short` reads of non-`HEAD` refs exit `128` (`LBR-CLI-003`) with
  `ref <name> is not a symbolic ref`.
- `-q` / `--quiet` exits `1` silently (empty stdout and stderr) in human mode,
  and exits `1` with empty stdout and a structured `LBR-CLI-003` error envelope
  on stderr in `--json` mode. A successful quiet read still prints the target;
  this subcommand flag suppresses only unsuccessful-read diagnostics in human
  mode. The global form `libra --quiet symbolic-ref HEAD` instead suppresses
  successful stdout.
- `-d` / `--delete` removes an existing non-`HEAD` symbolic ref silently (exit
  `0`) and refuses direct or missing refs with exit `128` (`Cannot delete
  <name>, not a symbolic ref`) and zero writes.

The update and delete forms are silent on stdout in human output when they
succeed.

## Options

| Option | Description |
|--------|-------------|
| `--short` | Shorten the printed target following Git rules (`refs/heads/main` -> `main`, `refs/remotes/origin/main` -> `origin/main`, `refs/remotes/origin/HEAD` -> `origin`, `refs/headsXfoo` -> `headsXfoo`, `refs/heads/%foo` -> `%foo`, UTF-8 preserved) |
| `--no-recurse` | Print only the immediate symbolic target without following further hops |
| `-q`, `--quiet` | Exit `1` without human error output when the ref is not symbolic (emits structured JSON error on stderr in `--json` mode) |
| `-d`, `--delete` | Delete a non-`HEAD` symbolic ref. `-d HEAD` always exits `128` (`deleting 'HEAD' is not allowed`); direct or missing refs exit `128` (`Cannot delete <name>, not a symbolic ref`) |
| `<name>` | Symbolic ref to read, update, or delete. Defaults to `HEAD` |
| `<ref>` | New symbolic target (`refs/heads/<branch>` for `HEAD`, `refs/remotes/<remote>/<branch>` for remote `HEAD`, or any valid ref target for generic symbolic refs) |

## Examples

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

## Structured Output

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

For updates, `action` is `"set"`; for deletions, `action` is `"delete"`.

## Compatibility Notes

- Supports `HEAD`, `refs/remotes/<remote>/HEAD`, shared `refs/*` symbolic refs,
  and worktree-scoped uppercase root symbolic refs (such as `DANGLING_HEAD`).
- Historical sequencer/merge pseudo-refs (`ORIG_HEAD`, `MERGE_HEAD`,
  `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, `FETCH_HEAD`) remain
  projected from sequencer state and are rejected as generic symbolic ref names.
- `HEAD` update targets support local branch refs under `refs/heads/` (including unborn branches) as well as non-`refs/heads/*` refs (`RBT-04` / `TC-0347`); `refs/remotes/<remote>/HEAD` targets stay under `refs/remotes/<remote>/`.
- Overwriting an existing direct ref with a symbolic ref is performed atomically across SQLite and Redb (`RBT-04` / `#556`); cross-remote `refs/remotes/<remote>/HEAD` targets remain intentionally refused.
- Dual-backend `list_symbolic_refs` exposes symbolic refs consistently to [`libra for-each-ref --include-root-refs`](for-each-ref.md) and [`libra branch`](branch.md).
