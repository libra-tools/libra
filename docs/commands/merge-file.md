# `libra merge-file`

Run a file-level three-way merge — a focused subset of `git merge-file`. Merges
`<current>` and `<other>` relative to their common ancestor `<base>`, using the
same `diffy` three-way merge that `libra merge` uses for blob contents, so the
conflict markers are identical.

## Synopsis

```
libra merge-file [--object-id] [-p|--stdout] [--diff3] [-q|--quiet] [--ours|--theirs|--union] [-L <label>]... [--marker-size=<n>] <current> <base> <other>
```

## Description

`merge-file` incorporates the changes that lead from `<base>` to `<other>` into
`<current>`. Where both sides changed the same lines, a conflict is recorded
with markers labelled by the file names by default (overridable with up to three
`-L <label>` options):

```
<<<<<<< <current>
...lines from <current>...
=======
...lines from <other>...
>>>>>>> <other>
```

With `--diff3`, or when `merge.conflictStyle=diff3` is configured (cascading
worktree → local → global → system inside a repository, or global → system
outside a repository), the base section is included between `|||||||` and
`=======`. Explicit `--diff3` overrides a valid `merge` config value. Invalid
`merge.conflictStyle` values fail before CLI overrides take effect (exit `128`),
and `merge.conflictStyle=zdiff3` is explicitly rejected as unsupported rather
than falling back to `merge`. Note: config-driven `diff3` selects the same
renderer as explicit `--diff3`; full Git conflict-hunk simplification remains
tracked separately.

With `--union` (or the `union` merge driver), conflicting hunks concatenate
`<current>` then `<other>`; when `<current>` does not end with a newline, a
separator newline (`\r\n` when the preceding context uses CRLF, otherwise `\n`)
is inserted before `<other>` without adding a trailing newline after `<other>`
when `<other>` lacked one.

By default the result is written back into `<current>`; with `-p` it is printed
to stdout and no file is touched. When writing in place inside a repository, the
original `<current>` is first copied to this worktree's `merge-file-backup/` (in its local gitdir — each worktree keeps its own backups); the backup
is removed on a clean merge and kept silently when conflicts remain.

The three arguments are read as raw bytes; `merge-file` does not require them to
be tracked or to correspond to stored blobs.

Inside a Libra repository, the `<current>` path uses the same `merge`
gitattribute and `merge.default` dispatch as `libra merge`: `text` is the
normal marker-producing merge, `binary` keeps the complete current file on a
conflict without markers, and `union` retains current then other for each
overlap. Unknown names fall back to `text`. Outside a repository there is no
attributes/config source, so `merge-file` always uses `text`. Input containing
a NUL byte is still rejected before driver dispatch.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--object-id` | Treat `<current>`, `<base>`, and `<other>` as object identifiers rather than working-tree files. Current stage supports read-only clean `-p` merges inside a normal SHA-1 worktree using full 40-hex SHA-1 blob OIDs and/or canonical repo-root `:path` index specs (reading stage 0 from the selected repository's own index; missing/non-blob OIDs or missing index paths fail with exit `128` before merging, and object store/index/refs/worktree remain unchanged). Pre-parse validation explicitly rejects absolute paths, `..` traversal, stage specs `:0:`–`:3:`, revision/tree expressions, and search expressions without falling back to filesystem paths. SHA-256 repositories, linked worktrees, conflicts, non-`-p` blob writes, and `--json`/`--machine` with `--object-id` are explicitly rejected as not yet implemented. | `libra merge-file --object-id -p :ours.txt :orig.txt :theirs.txt` |
| `-p`, `--stdout` | Print the merged result to stdout; do not modify `<current>`. | `libra merge-file -p a b c` |
| `--diff3` | Include the `<base>` section in conflict markers. | `libra merge-file --diff3 -p a b c` |
| `-q`, `--quiet` | Suppress conflict warnings; `merge-file` already stays silent like Git, so this is a no-op. | `libra merge-file -q a b c` |
| `--json` / `--machine` | Structured output: `{ conflict, written, merged? }` (`merged` only with `-p`). Rejected with `--object-id` in the current stage. | `libra --json merge-file -p a b c` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Clean merge (no conflicts). |
| `1` | The merge produced conflicts (markers are still emitted). Fixed at `1` regardless of the number of conflicts. |
| `128` | Error: a missing/unreadable input, or a binary file (a NUL byte was found). |

## Examples

```bash
# Print a merged result without touching any file
libra merge-file -p ours.txt base.txt theirs.txt

# Merge in place into ours.txt (backed up under this worktree's merge-file-backup/)
libra merge-file ours.txt base.txt theirs.txt

# diff3-style markers that also show the common ancestor
libra merge-file --diff3 -p ours.txt base.txt theirs.txt
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Three-way merge to stdout | `libra merge-file -p a b c` | `git merge-file -p a b c` |
| Merge in place | `libra merge-file a b c` | `git merge-file a b c` |
| diff3 markers | `libra merge-file --diff3 …` | `git merge-file --diff3 …` |

Differences and deferred options: conflict markers are labelled `ours` / `theirs`
(consistent with `libra merge`), not the file names; the conflict exit code is
fixed at `1` (Git reports the conflict count); and `-L <label>`, `--ours` /
`--theirs` / `--union`, and `--marker-size` are supported:
`--ours`/`--theirs` resolve every conflict toward one side (clean result),
`--union` concatenates both sides of a conflicting hunk (never reports a
conflict), `-L <label>` (up to three times) renames the ours/base/theirs
marker labels — the default labels are the FILE NAMES, matching Git — and
`--marker-size <n>` widens the marker lines (default 7).
