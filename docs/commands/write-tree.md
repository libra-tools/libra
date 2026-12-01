# `libra write-tree`

Write the current index out as a tree object and print its object id — the
plumbing companion to [`read-tree`](read-tree.md), equivalent to
`git write-tree`.

## Synopsis

```
libra write-tree [--index-file <path>] [--missing-ok] [--prefix=<prefix>]
```

## Description

`write-tree` reads `.libra/index` and constructs a **nested** Git tree object
(one tree per directory), writing every tree object to the object store and
printing the root tree's object id. File modes (regular, executable, symlink,
gitlink) are preserved, and the object format (SHA-1 / SHA-256) follows the
repository's hash kind.

An empty index produces the canonical empty tree
(`4b825dc642cb6eb9a060e54bf8d69288fbee4904` for SHA-1).

Intent-to-add entries (`libra add -N`) are skipped: their empty blob is only a
placeholder and never becomes tree content, so `write-tree` matches Git's
cache-tree behavior (`t2203:94`, `:114`).

This is a read-only plumbing command: it writes tree objects but does not move
any ref or change the index or working tree.

Before writing any tree object, `write-tree` validates each stage-0 index entry
whose mode points at an object in this repository. Regular files, executable
files, and symlinks must point at loadable blob objects; any tree-mode entry
must point at a loadable tree object. Missing or mistyped objects fail closed
with `LBR-REPO-002`. Gitlinks (`160000`) are not validated because they refer to
submodule commits that may live outside this object database.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--index-file <path>` | Read a scratch index instead of `.libra/index`; a missing scratch index is treated as empty. | `libra write-tree --index-file scratch.idx` |
| `--missing-ok` | Tolerate index entries whose blob objects are absent (Git parity): the tree is written with the recorded ids. Mistyped objects, unreadable objects, and missing subtree objects still fail closed with `LBR-REPO-002`. | `libra write-tree --missing-ok` |
| `--prefix=<prefix>` | Write a tree object representing the subdirectory `<prefix>` (trailing `/` optional; leading `/`, `.`, and `..` components are rejected as not found). Rejects unmerged entries (stages 1–3) with `LBR-CONFLICT-001` before writing any tree; a missing prefix fails with `LBR-REPO-003`. | `libra write-tree --prefix=src/` |
| `--json` / `--machine` | Structured output: `{ tree: "<id>" }`. | `libra --json write-tree` |

With a prefix, write-tree validates the whole index and writes all of its trees, then prints the object ID of the subtree at that directory; a missing prefix fails with exit code 128.
A missing prefix still leaves the trees written for the whole index in the object store.
The `--missing-ok` escape valve exists only on this plumbing command — `commit`, `merge`, and `cherry-pick` always run the strict object preflight.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The tree was written; its id is printed. |
| `128` | Not inside a repository, index contains unmerged entries under `--prefix` (`LBR-CONFLICT-001`), the requested prefix was not found (`LBR-REPO-003`), the index/tree could not be processed, or an index object is missing/wrong-type (`LBR-REPO-002`). |

## Examples

```bash
# Write the index and capture the tree id
TREE=$(libra write-tree)

# Structured output for agents
libra --json write-tree

# Build from a scratch index
libra update-index --index-file scratch.idx --cacheinfo 100644,$OID,path/file
libra write-tree --index-file scratch.idx
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Write the index as a tree | `libra write-tree` | `git write-tree` |
| Read a tree into the index | `libra read-tree <tree>` | `git read-tree <tree>` |
