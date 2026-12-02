# `libra merge-file`

Run a file-level three-way merge — a focused subset of `git merge-file`. Merges
`<current>` and `<other>` relative to their common ancestor `<base>`, using the
same `diffy` three-way merge that `libra merge` uses for blob contents, so the
conflict markers are identical.

## Synopsis

```
libra merge-file [--object-id] [-p|--stdout] [--diff3] [-q|--quiet] [--ours|--theirs|--union] [-L <label>]... [--marker-size=<n>] [--diff-algorithm=<algorithm>] <current> <base> <other>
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
than falling back to `merge`. In default `merge` conflict style, conflict
refinement applies Git's `XDL_MERGE_ZEALOUS_ALNUM` rules: equal postimage runs
within a conflict are refined, and consecutive conflict hunks separated by at
most three non-conflicting lines or by lines containing no ASCII alphanumeric
characters are collapsed into a single conflict block.

With `--diff-algorithm=<algorithm>`, three-way merging runs on the selected
diff backend (`myers` / `default`, or `histogram`, which can avoid spurious
conflicts on structural C/code changes). Unknown algorithms fail before any
file read or write (`LBR-CLI-002`, exit `129`); `minimal` and `patience` are
explicitly rejected as not yet supported (`LBR-UNSUPPORTED-001`, exit `128`).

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
| `--object-id` | Treat `<current>`, `<base>`, and `<other>` as object identifiers rather than working-tree files. Current stage supports both normal and linked SHA-1/SHA-256 worktrees using full blob OIDs (40-hex SHA-1 or 64-hex SHA-256 matching the selected repository's hash format) and/or canonical repo-root `:path` index specs (reading stage 0 from the current worktree's own index using the repository's active hash format, never borrowing another worktree's or repository's index; hash-kind OID length mismatches, mismatched-format indexes, missing/non-blob OIDs, or missing index paths fail with exit `128` before merging or writing). With `-p`/`--stdout`, both clean merges (exit `0`) and conflicts (emitting markers with default raw-spec or `-L` labels, exit `1`, silent stderr) are strictly read-only (object store, index, refs, and worktree remain unchanged). Without `-p`/`--stdout`, clean merges persist the resulting content-addressed blob into the selected repository's object store, print `<oid>\n` to stdout, and exit `0` without modifying index, refs, or worktree (immutable/forward-only; non-`-p` conflict persistence is not yet implemented and fails with exit `128` before writing). Pre-parse validation explicitly rejects absolute paths, `..` traversal, stage specs `:0:`–`:3:`, revision/tree expressions, and search expressions without falling back to filesystem paths. `--json`/`--machine` with `--object-id` remains explicitly rejected as not yet implemented. | `libra merge-file --object-id -p :ours.txt :orig.txt :theirs.txt` |
| `-p`, `--stdout` | Print the merged result to stdout; do not modify `<current>`. | `libra merge-file -p a b c` |
| `--diff3` | Include the `<base>` section in conflict markers. | `libra merge-file --diff3 -p a b c` |
| `--diff-algorithm <ALGORITHM>` | Select the diff backend for three-way merging: `myers` (or `default`) or `histogram`. Unknown values fail with exit `129` (`LBR-CLI-002`) before writing; `minimal` and `patience` fail with exit `128` (`LBR-UNSUPPORTED-001`). | `libra merge-file --diff-algorithm=histogram -p ours.c base.c theirs.c` |
| `-q`, `--quiet` | Suppress conflict warnings; `merge-file` already stays silent like Git, so this is a no-op. | `libra merge-file -q a b c` |
| `--json` / `--machine` | Structured output: `{ conflict, written, merged? }` (`merged` only with `-p`). Rejected with `--object-id` in the current stage. | `libra --json merge-file -p a b c` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Clean merge (no conflicts). |
| `1` | The merge produced conflicts (markers are still emitted). Fixed at `1` regardless of the number of conflicts. |
| `128` | Error: a missing/unreadable input, binary file (NUL byte), unsupported option/value, or invalid `merge.conflictStyle`. |
| `129` | Usage error: unknown `--diff-algorithm` or invalid CLI flag. |

## Examples

```bash
# Print a merged result without touching any file
libra merge-file -p ours.txt base.txt theirs.txt

# Merge in place into ours.txt (backed up under this worktree's merge-file-backup/)
libra merge-file ours.txt base.txt theirs.txt

# diff3-style markers that also show the common ancestor
libra merge-file --diff3 -p ours.txt base.txt theirs.txt

# Use the histogram diff algorithm to avoid spurious structural conflicts
libra merge-file --diff-algorithm=histogram -p ours.c base.c theirs.c
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Three-way merge to stdout | `libra merge-file -p a b c` | `git merge-file -p a b c` |
| Merge in place | `libra merge-file a b c` | `git merge-file a b c` |
| diff3 markers | `libra merge-file --diff3 …` | `git merge-file --diff3 …` |
| Histogram diff algorithm | `libra merge-file --diff-algorithm=histogram …` | `git merge-file --diff-algorithm=histogram …` |

Differences and deferred options: default conflict marker labels are the input
file names (matching Git), overridable with up to three `-L <label>` options;
`--ours`/`--theirs` resolve every conflict toward one side, `--union`
concatenates both sides of a conflicting hunk (inserting a separator newline
when `<current>` lacks a trailing newline), `--marker-size <n>` widens the
marker lines (default 7), `--diff-algorithm` supports `myers`/`default` and
`histogram` (`minimal`/`patience` deferred), and default `merge` style applies
`XDL_MERGE_ZEALOUS_ALNUM` conflict hunk simplification. `--object-id` currently supports normal and linked SHA-1 and SHA-256 worktrees for
full blob OIDs and canonical `:path` index entries (reading the current worktree's
own index and shared object store, with hash-kind length/format mismatch refusal):
`-p` supports read-only clean and conflict output (default or `-L` labels), and
omitting `-p` supports clean blob persistence into the selected repository's object
store printing `<oid>\n` (non-`-p` conflict persistence and structured `--json`/
`--machine` output with `--object-id` remain deferred).
The conflict exit code is fixed at `1` (Git reports the conflict count), and
`merge.conflictStyle=zdiff3` is not yet supported.
