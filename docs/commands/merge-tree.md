# `libra merge-tree`

Perform a three-way merge in memory without touching the index or working tree (`git merge-tree`).

## Synopsis

```bash
libra merge-tree [--write-tree] [OPTIONS] <branch1> <branch2>
libra merge-tree --trivial-merge <base-tree> <branch1> <branch2>
libra merge-tree --stdin [OPTIONS]
```

## Description

`libra merge-tree` merges two trees or commits completely in memory (ORT-style three-way merge with rename detection, directory-rename detection, and `-X` strategy options) without reading or modifying the working tree, `.libra/index`, `HEAD`, or references.

- **`--write-tree`** (default): computes merge base(s) (or uses `--merge-base <TREE_ISH>`), merges `<branch1>` and `<branch2>`, writes any resulting blobs and tree objects to the repository object store unless quiet mode is active, prints the resulting top-level tree OID on clean merge (or OID + conflicted stage/path list + conflict messages on conflicts), and exits `0` (clean) or `1` (unresolved conflicts).
- **`--quiet`**: performs the same merge without persisting new blobs or trees. Ordinary clean and conflicted human-mode invocations emit zero stdout/stderr bytes and retain exit `0`/`1`; fatal usage or repository errors still use their normal diagnostics. A structured-output result, if explicitly requested, contains the deterministic computed tree OID even though quiet mode does not persist that tree.
- **`--trivial-merge`**: performs the legacy read-only three-way diff/merge inspection over three explicit trees (`<base-tree> <branch1> <branch2>`) without writing any tree object, exiting `0`.
- **`--stdin`**: implies `-z`, reads line-separated merge requests of the form `[<base> -- ]<branch1> <branch2>` (capped at `16 MiB` input / `1,024` records, plus a `32 MiB` retained batch outcome cap under `--json`), prints `<clean-bit 0|1><tree-oid>...` NUL-delimited records per merge, and exits `0`.
- Honors `merge.renames` / `diff.renames`, `merge.renameLimit` / `diff.renameLimit`, `merge.directoryRenames`, `merge.conflictStyle`, `merge.default`, `merge.renormalize`, and `core.quotePath` (with bounded rename/blob caps: `7000` default rename limit, `64 MiB` blob rename cap).
- Requires `--allow-unrelated-histories` when `--write-tree` discovers no common ancestor between `<branch1>` and `<branch2>` and `--merge-base` is not provided (otherwise fails with exit `128`).

Related commands: [`libra merge`](merge.md), [`libra merge-base`](merge-base.md), and [`libra read-tree`](read-tree.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `--write-tree` | | Perform a real merge and write the resulting tree object | On (default) |
| `--trivial-merge` | | Perform the legacy three-way trivial merge without writing a tree object | Off |
| `--merge-base <TREE_ISH>` | | Specify an explicit merge-base tree-ish instead of computing common ancestors | None |
| `--no-merge-base` | | Clear an earlier `--merge-base` and compute merge bases from history | Off |
| `--messages` | | Include informational and conflict messages after the conflicted file list | On |
| `--no-messages` | | Suppress informational and conflict messages | Off |
| `--name-only` | | List only conflicted filenames without modes, object IDs, or stage numbers | Off |
| `--allow-unrelated-histories` | | Allow merging two branches that share no common history | Off |
| `-z` | `-z` | Separate conflicted paths and message fields with NUL bytes instead of newlines | Off |
| `--stdin` | | Read merges from standard input (`[<base> -- ]<branch1> <branch2>`), implying `-z` | Off |
| `-q, --quiet` | `-q` | Suppress ordinary clean/conflict output, write no new objects, and return only the merge exit status | Off |
| `-X, --strategy-option <OPTION>` | `-X` | Pass an option through to the three-way merge engine (`ours`, `theirs`, `ignore-space-change`, `ignore-all-space`, `ignore-space-at-eol`, `ignore-cr-at-eol`, `renormalize`, `no-renormalize`) | None |
| `--no-strategy-option` | | Clear previously specified `-X` / `--strategy-option` values | Off |
| `--json` | `-J` | Emit structured JSON envelope to stdout (`pretty`, `compact`, `ndjson`) | Off |
| `--machine` | | Strict machine NDJSON mode (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
# Merge two branches without touching index or worktree
libra merge-tree main feature

# Explicitly select real merge mode (default)
libra merge-tree --write-tree main feature

# List only conflicted filenames after the tree OID
libra merge-tree --name-only main feature

# Omit informational and conflict messages
libra merge-tree --no-messages main side

# Merge two tree-ishes using explicit base B
libra merge-tree --merge-base=B t1 t2

# Prefer branch1 hunks on content conflicts
libra merge-tree -X ours main feature

# Perform multiple merges from stdin (line input, NUL-delimited output)
printf 'main feature\n' | libra merge-tree --stdin

# Legacy three-way diff/status without writing a tree
libra merge-tree --trivial-merge B t1 t2

# Emit structured JSON result
libra --json merge-tree main feature
```

## Structured Output

With `--json` or `--machine`:

```json
{
  "ok": true,
  "command": "merge-tree",
  "data": {
    "mode": "write-tree",
    "clean": true,
    "tree_oid": "4b825dc642cb6eb9a060e54bf8d69288fbee4904"
  }
}
```

Depending on mode and outcome, `data` may include:
- `mode`: `"write-tree"`, `"write-tree-stdin"`, or `"trivial-merge"`
- `clean`: boolean merge status
- `tree_oid`: merged tree OID (`write-tree`)
- `conflicts`: conflicted paths when `--name-only` is set (`skip_serializing_if` empty)
- `stages`: array of `{ mode, oid, stage, path }` conflict stage records (`skip_serializing_if` empty)
- `messages`: array of `{ paths, conflict_type, message }` conflict diagnostics (`skip_serializing_if` empty)
- `batch`: array of `{ clean, tree_oid, stages, name_only_paths, messages }` outcomes in `--stdin` mode (`skip_serializing_if` empty)

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| `--write-tree` pure in-memory merge | Supported (default; non-quiet persists merged objects) | Supported (default) | N/A |
| `--quiet` zero-output/zero-write merge | Supported; clean/conflict exit 0/1 preserved | Supported | N/A |
| `--trivial-merge` legacy 3-arg mode | Supported | Supported | N/A |
| `--merge-base`, `--no-messages`, `--name-only`, `--allow-unrelated-histories` | Supported | Supported | N/A |
| `-X` / `--strategy-option` (`ours`/`theirs`/whitespace/`[no-]renormalize`) | Supported | Supported | N/A |
| `-z` and `--stdin` batch protocol (`[<base> -- ]<b1> <b2>`) | Supported (16 MiB / 1,024 records / 32 MiB `--json` batch caps) | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Clean merge (or `--trivial-merge` / `--stdin` completion) | — | `0` |
| Single `--write-tree` merge produced unresolved conflicts | — | `1` |
| Unrelated histories without `--allow-unrelated-histories`, missing/corrupt object, or invalid target | `LBR-REPO-003` / `LBR-REPO-002` / `LBR-CLI-003` | `128` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Conflicting CLI options or malformed argument arity | `LBR-CLI-002` | `129` |
