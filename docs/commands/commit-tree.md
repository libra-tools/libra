# `libra commit-tree`

Plumbing: create a commit object from an existing tree — no index, worktree,
HEAD, or ref side effects (lore.md §1.15).

## Synopsis

```
libra commit-tree <tree> [-p <parent>]... [-m <paragraph>]... [-F <file>]...
```

## Description

Wraps a tree + parents + message into a commit object, writes it to the
object store, and prints the OID. Nothing else changes: publish the result
explicitly with `libra update-ref` (whose protect/archive policy guards
`refs/heads/*`). Together with the `--index-file` scratch flag on
`update-index` / `write-tree` / `read-tree`, this closes the Git-idiomatic
off-worktree revision-composition loop:

```bash
BLOB=$(libra hash-object -w --stdin < content)
libra update-index --index-file scratch.idx --add --cacheinfo "100644,$BLOB,path/file"
TREE=$(libra write-tree --index-file scratch.idx)
COMMIT=$(libra commit-tree "$TREE" -p HEAD -m "composed")
libra update-ref refs/heads/topic "$COMMIT"
```

`<tree>` accepts a tree OID; commit-ish/refs/tags peel to their tree (a
documented Libra superset of Git). `-p` is repeatable (order preserved;
duplicates warn and are ignored, like Git); parents must load as commits.
The message comes from repeatable `-m` paragraphs, `-F` files (`-` =
stdin), or bare piped stdin; `-m` and `-F` may be combined (all `-m`
paragraphs first, then `-F` — argv interleaving is not preserved,
documented). Message byte and newline handling matches Git: each `-m`
paragraph is appended verbatim and completed with a single trailing `\n`
when not already newline-terminated, and multiple `-m` paragraphs are
separated by an added `\n` without stripping existing trailing newlines
(for example, `-m $'a\n\n' -m b` produces `a\n\n\nb\n`); `-F <file>`
(`-` = stdin) and bare piped stdin are read verbatim with no trailing
newline appended (with an added `\n` before subsequent non-first
fragments). `-F <file>` opens non-blocking and requires a regular file
(rejecting FIFOs, directories, sockets, and devices without blocking),
and all message inputs share a 16 MiB cumulative size limit. Trailer
blocks from 1.9/1.10 hash verbatim, and `--json` emits
`{"commit": "<oid>"}`.

Empty and whitespace-only messages are accepted with their exact bytes
preserved, matching Git plumbing. A zero-byte message is accepted from bare
empty stdin, `-m ""`, empty `-F -` stdin, or an empty regular `-F <file>`;
its raw commit object ends at the `\n\n` header/body separator with zero
message bytes after it. Bare `"\n"` and `"   \n"` stdin, `-m "\n"`, and a
newline-only `-F <file>` likewise preserve bodies `0a`, `2020200a`, `0a`, and
`0a` respectively.

## Intentional differences from Git

- Commits are always unsigned in v1 (git honors `commit.gpgsign` here);
  vault signing is a recorded follow-up.
- Combining `-m` and `-F` appends all `-m` paragraphs before all `-F`
  inputs rather than preserving argv interleaving.
- A TTY with no `-m`/`-F` is a usage error rather than an interactive wait
  (agent-safe).

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Commit object written; OID printed. |
| `128` | Fatal (unresolvable tree/parent, not a repository, write failure). |
| `129` | Usage (no message source on a TTY or invalid arguments). |

## Examples

```bash
libra commit-tree $TREE -m 'root commit'
libra commit-tree $TREE -p HEAD -m subject -m 'Reviewed-by: Alice <a@e>'
echo msg | libra commit-tree $TREE -p A -p B
libra commit-tree HEAD -m 'same tree, new message'
```
