# `libra read-tree`

Read a tree object into the index — the plumbing companion to
[`write-tree`](write-tree.md), a focused subset of `git read-tree`.

## Synopsis

```
libra read-tree [--index-file <PATH>] [-m | --reset] <tree-ish>
```

## Description

`read-tree` resolves `<tree-ish>` to a tree, flattens it into stage-0 index
entries, and writes the resulting index (`.libra/index` or `--index-file`).
`<tree-ish>` may be:

- a tree object id,
- a commit object id (peeled to its tree),
- a ref, tag, branch name, or `HEAD` (peeled to its tree).

`read-tree` is currently **index-only**: it never touches the working tree, so
it cannot silently overwrite working-tree files. Working-tree update (`-u`),
dry-run (`-n`), `--prefix`, and multi-tree merges are deferred — use
`libra restore` / `libra checkout` to update the working tree.

- Default (neither `-m` nor `--reset`): rebuilds the index from `<tree-ish>`,
  replacing all entries and clearing index v3 extended flags.
- `--reset`: resets the index to `<tree-ish>` without modifying the working
  tree — discards unmerged stages (1–3), removes entries absent from
  `<tree-ish>`, clears `intent-to-add` flags, and preserves `skip-worktree` on
  stage-0 entries that remain present in `<tree-ish>`. Mutually exclusive with
  `-m`/`--merge` (combining both exits `128`).
- `-m`/`--merge`: merges `<tree-ish>` into the current index — entries from the
  tree are added or updated, entries the tree does not mention are kept, and
  replaced entries keep their index v3 extended flags (`skip-worktree` /
  `intent-to-add`).

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--index-file <PATH>` | Read/write this index file instead of `.libra/index` (relative paths resolve against the current working directory; valid symlink targets are updated in place while missing parents, directories, and dangling symlinks fail closed before touching `.libra/index`). | `libra read-tree --index-file scratch.idx --reset HEAD` |
| `-m`, `--merge` | Merge `<tree-ish>` into the current index, keeping unmentioned entries and preserving extended flags on replaced entries. Mutually exclusive with `--reset`. | `libra read-tree -m HEAD` |
| `--reset` | Reset the index to `<tree-ish>` (index-only): clears unmerged stages and `intent-to-add`, preserves `skip-worktree` for paths present in `<tree-ish>`. Mutually exclusive with `-m`/`--merge`. | `libra read-tree --reset HEAD` |
| `<tree-ish>` | The tree to read (tree id, commit, ref, tag, or `HEAD`). | `libra read-tree HEAD` |
| `--json` / `--machine` | Structured output: `{ tree: "<id>", entries: <n> }`. | `libra --json read-tree HEAD` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The tree was read into the index. |
| `128` | Not inside a repository, mutually exclusive options (`--reset -m`), invalid `--index-file` target, or `<tree-ish>` is not a valid tree-ish. |

## Examples

```bash
# Replace the index with HEAD's tree (working tree untouched)
libra read-tree HEAD

# Reset the index to HEAD's tree, clearing unmerged stages while keeping skip-worktree
libra read-tree --reset HEAD

# Read a specific tree id captured from write-tree
TREE=$(libra write-tree)
libra read-tree "$TREE"

# Structured output for agents
libra --json read-tree HEAD
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Read a tree into the index | `libra read-tree <tree>` | `git read-tree <tree>` |
| Reset the index to a tree (index-only) | `libra read-tree --reset <tree>` | `git read-tree --reset <tree>` |
| Single-tree merge into index | `libra read-tree -m <tree>` | `git read-tree -m <tree>` |
| Write the index as a tree | `libra write-tree` | `git write-tree` |

Deferred (not exposed): `-u` (update working tree), `-n` (dry-run),
`--prefix`, multi-tree merges.
