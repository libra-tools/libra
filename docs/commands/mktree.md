# `libra mktree`

Build one or more tree objects from `ls-tree`-formatted entries read on standard input and print the resulting tree object ID(s) — the plumbing counterpart to [`ls-tree`](ls-tree.md), equivalent to `git mktree`.

## Synopsis

```bash
libra mktree [-z] [--missing] [--batch]
```

## Description

`libra mktree` reads `ls-tree`-formatted records (`<mode> <type> <oid>\t<path>`, optionally including the fourth object-size column emitted by `ls-tree -l`) from standard input, sorts entries using Git's canonical tree ordering (subtrees sorted with a virtual trailing `/`), stores the constructed tree object in the repository's object database, and prints the resulting tree object ID to stdout.

- Supports modes `040000` (`tree`), `100644` (`blob`), `100755` (`blob`), `120000` (`blob`), and `160000` (`commit`). Mode/type mismatches, duplicate entry names, or multi-component paths (containing `/`, `.`, `..`, empty names, or NUL) fail closed with exit `128`.
- Preserves the repository's active object hash format (SHA-1, SHA-256, or BLAKE3). An empty input stream produces the canonical empty tree (`4b825dc642cb6eb9a060e54bf8d69288fbee4904` for SHA-1).
- Decodes Git C-style quoted pathnames (`"..."`) in newline-delimited mode; use `-z` for raw NUL-delimited records without unquoting.
- Validates that every referenced `blob` and `tree` object exists in the local object store with a matching object type before writing the tree (gitlink `160000` `commit` entries are exempt). Pass `--missing` to tolerate missing referenced objects while still rejecting mistyped or corrupt objects.
- Enforces bounded memory caps: 1 MiB per input record, 128 MiB total stdin, and 500,000 entries per tree.

Related commands: [`libra ls-tree`](ls-tree.md), [`libra write-tree`](write-tree.md), and [`libra read-tree`](read-tree.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `-z` | `-z` | Read NUL-terminated input records instead of newline-terminated lines, and treat pathnames literally without C-style unquoting | Off |
| `--missing` | | Allow missing objects referenced by tree entries instead of failing (mistyped or corrupt objects still fail closed) | Off |
| `--batch` | | Build multiple tree objects from one stdin stream, separated by blank lines (or empty NUL records under `-z`) | Off |
| `--json` | `-J` | Emit structured JSON output (`{ tree?, trees }`) | Off |
| `--machine` | | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |
| `--quiet` | `-q` | Suppress stdout output while still writing the tree object(s) | Off |

## Examples

```bash
# Build a tree object from ls-tree output
libra ls-tree HEAD | libra mktree

# Read NUL-terminated entries from stdin
libra ls-tree -z HEAD | libra mktree -z

# Allow missing objects referenced by entries
libra mktree --missing < tree.txt

# Build multiple trees separated by blank lines
libra mktree --batch < trees.txt

# Emit structured JSON output
libra ls-tree HEAD | libra --json mktree
```

## Structured Output

With `--json` or `--machine`, `mktree` emits the standard envelope containing the created tree ID(s):

```json
{
  "ok": true,
  "command": "mktree",
  "data": {
    "tree": "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
    "trees": [
      "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
    ]
  }
}
```

In `--batch` mode, `data.tree` is omitted and `data.trees` holds every constructed tree OID in input order.

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Build tree from `ls-tree` stdin | `libra mktree` | `git mktree` | N/A |
| NUL-terminated stdin records | `-z` | `-z` | N/A |
| Allow missing referenced objects | `--missing` | `--missing` | N/A |
| Multi-tree batch mode | `--batch` | `--batch` | N/A |
| Canonical Git tree sort order | Supported | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Tree object(s) built and stored | — | `0` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Malformed record, invalid mode/type, duplicate name, or nested path | `LBR-CLI-002` | `128` |
| Referenced object missing without `--missing` | `LBR-CLI-003` | `128` |
| Referenced object has wrong type or corrupt storage | `LBR-REPO-002` | `128` |
| Stdin read error or record/total/entry cap exceeded | `LBR-IO-001` | `128` |
| Failed to store tree object | `LBR-IO-002` | `128` |
