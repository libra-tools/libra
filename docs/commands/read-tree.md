# `libra read-tree`

Read one or more tree objects into the index — the plumbing companion to
[`write-tree`](write-tree.md), supporting single-tree, `--empty`, and 2-way/3-way
`-m` multi-tree merges.

## Synopsis

```
libra read-tree [--index-file <PATH>] [-n | --dry-run] [--empty]
libra read-tree [--index-file <PATH>] [-n | --dry-run] [-u] [-m | --reset | --prefix=<PREFIX>] <tree-ish>...
```

## Description

`read-tree` resolves `<tree-ish>` to a tree, flattens it into stage-0 index
entries, and writes the resulting index (`.libra/index` or `--index-file`).
`<tree-ish>` may be:

- a tree object id,
- a commit object id (peeled to its tree),
- a ref, tag, branch name, or `HEAD` (peeled to its tree).

Modes (`-m`, `--reset`, and `--prefix` are mutually exclusive; combining any
two exits `128`):

- **Default (no mode flag):** index-only rebuild from `<tree-ish>`, replacing
  all entries and clearing index v3 extended flags. The working tree is
  untouched (`-u` is rejected with exit `128`).
- **`--reset`:** resets the index to `<tree-ish>` — discards unmerged stages
  (1–3), removes entries absent from `<tree-ish>`, clears `intent-to-add`
  flags, and preserves `skip-worktree` on stage-0 entries that remain present
  in `<tree-ish>`. Without `-u`, the working tree is untouched.
- **`--empty`:** empties the index without reading any `<tree-ish>` (mutually exclusive with tree arguments, `--reset`, `-m`, `--prefix`, and `-u`; `PLM-07`).
- **`-m` / `--merge`:** single-tree, 2-way (`-m [-u] <tree1> <tree2>`), or 3-way (`-m [-u] <base> <head> <remote>`) merge into the index (`PLM-07`). Single-tree `-m` without `-u` merges `<tree-ish>` into the current index while keeping unmentioned entries and preserving v3 extended flags (`skip-worktree` / `intent-to-add`); with `-u`, performs a guarded worktree update rejecting unmerged indices, dirty tracked files, and untracked collisions before writing. Two-way `-m <tree1> <tree2>` performs Git's fast-forward index merge preserving local index modifications where safe; three-way `-m <base> <head> <remote>` populates stage 0 for cleanly resolved paths and stages 1–3 for unmerged paths (and with `-u`, materializes cleanly resolved paths while leaving conflicted paths untouched for follow-up merge resolution).
- **`--prefix=<PREFIX>`:** reads `<tree-ish>` under `<PREFIX>` (both `sub/`
  and `sub` insert under `sub/`; empty `--prefix=` inserts at root if
  disjoint), preserving all existing index entries outside `<PREFIX>`. Rejects
  leading `/`, `..` escapes, unmerged indices, and any exact or file/directory
  overlap with existing index entries (exit `128`, index unchanged). Without
  `-u`, the working tree is untouched; with `-u`, materializes only the newly
  inserted prefixed paths after verifying there are no untracked collisions.

### Working-tree updates (`-u`) and safety

> **Warning:** `libra read-tree -u --reset <tree-ish>` is destructive for
> target paths, matching Git: local modifications to tracked files, colliding
> untracked files, and colliding directories at target paths (including
> `file ↔ directory` and `symlink ↔ directory` transitions) are overwritten or
> removed, and tracked paths absent from `<tree-ish>` are deleted (empty parent
> directories are pruned while non-empty parents and unrelated paths are kept).

Guardrails enforced by `-u`:

- **Scope:** writes stay strictly inside the current worktree root via
  no-follow `beneath` operations; other linked worktrees and their indices are
  never touched.
- **Gitlinks (`160000`):** unchanged `160000` gitlinks are working-tree no-ops;
  adding, removing, or replacing a `160000` gitlink under `-u` is rejected
  atomically before the first write (exit `128`, index and working tree
  unchanged).
- **`--index-file` safety:** target index path, parent writability, and symlink
  targets are validated before the first working-tree write. When `--index-file`
  is a symlink, Libra preserves the symlink itself and atomically updates its
  resolved target while keeping the target's existing file permissions; dangling
  symlinks, directories, and read-only targets fail closed before any write.
- **Failure rollback:** before modifying the working tree, Libra snapshots
  affected files (actual on-disk bytes, type, symlink target, permissions),
  replaced directory subtrees recursively, and old index bytes/permissions. If a
  working-tree write or index save fails, Libra rolls back the working tree and
  index and returns non-zero without emitting success JSON. Power-loss / hard
  crash atomicity is not guaranteed; if rollback itself fails, the error reports
  each unrestored path, remaining residue, and manual recovery guidance.

### Dry-run (`-n` / `--dry-run`)

`-n` / `--dry-run` runs the full tree-ish resolution, mode/prefix validation,
index construction, gitlink check, and `-u` worktree preflight under a
read-only, no-schema-upgrade preflight:

- **Zero writes:** never modifies the index, working tree, object store, refs,
  SQLite/Redb database (skipping automatic SQLite migrations and pending
  object-index repair queues), locks, or operation log.
- Matches real-command success and rejection status (for example, untracked
  collisions allowed by `--reset -u` exit `0` without overwriting; collisions
  rejected by `-m -u` or `--prefix -u` exit `128`).
- Default text and pure `--quiet` runs produce empty stdout and stderr on
  success. `--json` and `--machine` emit the structured envelope with
  `data: { "tree": "<oid>", "entries": <n>, "dry_run": true }` (even though
  `--machine` implies quiet).

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--index-file <PATH>` | Read/write this index file instead of `.libra/index` (relative paths resolve against CWD; valid symlink targets are updated in place while preserving the symlink and its target permissions; missing parents, directories, read-only targets, and dangling symlinks fail closed before any write). | `libra read-tree --index-file scratch.idx -u --reset HEAD` |
| `--empty` | Empty the index without reading any tree (cannot be combined with `<tree-ish>`). | `libra read-tree --empty` |
| `-m`, `--merge` | Single-tree, 2-way (`<tree1> <tree2>`), or 3-way (`<base> <head> <remote>`) merge into the index (protective worktree update with `-u`). Mutually exclusive with `--reset` and `--prefix`. | `libra read-tree -m -u <base> <head> <remote>` |
| `--reset` | Reset the index to `<tree-ish>` (clears unmerged stages and `intent-to-add`, preserves `skip-worktree` on remaining paths). Mutually exclusive with `-m` and `--prefix`. | `libra read-tree -u --reset HEAD` |
| `-u` | Materialize working-tree changes for `--reset`, `-m`, or `--prefix` (rejected without a mode flag). | `libra read-tree -u --reset HEAD` |
| `-n`, `--dry-run` | Validate the full index and worktree plan with zero writes (no index, worktree, DB migration, repair queue, lock, or op-log mutation). | `libra read-tree -n --reset -u HEAD` |
| `--prefix=<PREFIX>` | Read `<tree-ish>` under `<PREFIX>` in the index while keeping entries outside `<PREFIX>` untouched. Mutually exclusive with `-m` and `--reset`. | `libra read-tree --prefix=sub/ HEAD` |
| `<tree-ish>` | The tree to read (tree id, commit, ref, tag, or `HEAD`). | `libra read-tree HEAD` |
| `--json` / `--machine` | Structured output: `{ tree: "<id>", entries: <n> }` (adds `dry_run: true` when `-n` is set). | `libra --json read-tree -n --reset -u HEAD` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The tree was read (or validated under `-n`). |
| `128` | Not inside a repository, invalid/mutually exclusive options (`-m`/`--reset`/`--prefix` or bare `-u`), invalid `--prefix` or prefix overlap, unmerged index where disallowed, dirty/untracked conflict under `-m -u` or `--prefix -u`, `160000` gitlink add/remove/replace under `-u`, invalid/unwritable `--index-file`, invalid `<tree-ish>`, or write/save failure. |

## Examples

```bash
# Replace the index with HEAD's tree (working tree untouched)
libra read-tree HEAD

# Reset both index and working tree to HEAD (overwrites local changes and colliding untracked paths)
libra read-tree -u --reset HEAD

# Validate reset+update without touching index, working tree, or database
libra read-tree -n --reset -u HEAD

# Read a tree under an index prefix without touching the working tree
libra read-tree --prefix=vendor/sub/ HEAD

# Read a specific tree id captured from write-tree
TREE=$(libra write-tree)
libra read-tree "$TREE"

# Structured JSON output for agents
libra --json read-tree HEAD
libra --json read-tree -n --reset -u HEAD
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Read a tree into the index | `libra read-tree <tree>` | `git read-tree <tree>` |
| Reset the index and working tree to a tree | `libra read-tree -u --reset <tree>` | `git read-tree -u --reset <tree>` |
| Dry-run reset + working-tree update | `libra read-tree -n --reset -u <tree>` | `git read-tree -n --reset -u <tree>` |
| Multi-tree merge (`-m` / `-m -u`) | `libra read-tree -m [-u] <t1> [<t2> [<t3>]]` | `git read-tree -m [-u] <t1> [<t2> [<t3>]]` |
| Empty the index | `libra read-tree --empty` | `git read-tree --empty` |
| Single-tree prefix read | `libra read-tree --prefix=sub/ <tree>` | `git read-tree --prefix=sub/ <tree>` |
| Write the index as a tree | `libra write-tree` | `git write-tree` |

Deferred: `160000` gitlink/submodule working-tree materialization.
