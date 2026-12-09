# `libra checkout-index`

Copy files from the index to the working tree (`git checkout-index`).

## Synopsis

```bash
libra checkout-index [OPTIONS] [file]...
```

## Description

`libra checkout-index` copies recorded entries from `.libra/index` into the working tree (or into `.merge_file_*` / `.merge_link_*` temporary files under `--temp` or `--stage=all`).

- Checks out only the named `[file]...` paths, `--stdin` paths, or all index entries with `-a`/`--all`. Mixing `[file]...` with `-a` or `--stdin`, or combining `-a` with `--stdin`, fails with `LBR-CLI-002` (exit `128`).
- Refuses to overwrite existing working-tree files unless `-f`/`--force` is specified, and skips paths that have the `skip-worktree` bit set unless `--ignore-skip-worktree-bits` is given.
- With `-n`/`--no-create`, updates only files that already exist in the working tree (`--create` restores the default create behavior on a last-one-wins basis).
- With `--stage=<1|2|3|all>`, materializes specific conflict stages; `--stage=all` implies `--temp` and writes `.merge_file_*` / `.merge_link_*` temporary files without overwriting the working-tree path.
- With `-u`/`--index`, refreshes stat metadata in `.libra/index` for checked-out working-tree entries (not performed when `--temp` or `--prefix` is active).
- Enforces containment via `beneath` (`O_NOFOLLOW` / no symlink traversal or `.libra`/`.git` path components) and bounded memory limits: 16 MiB `--stdin` payload, 64 KiB per stdin record, 1,000,000 target path cap, 1 MiB symlink target cap, and 256 MiB per blob checkout cap.

Related commands: [`libra checkout`](checkout.md), [`libra restore`](restore.md), and [`libra update-index`](update-index.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `-a, --all` | `-a` | Check out all files in the index | Off |
| `--ignore-skip-worktree-bits` | | Do not skip files with the skip-worktree bit set | Off |
| `-f, --force` | `-f` | Force overwrite of existing files | Off |
| `-q, --quiet` | `-q` | Suppress warnings for existing files and paths missing from the index | Off |
| `-n, --no-create` | `-n` | Do not create new files; only update files that already exist on disk | Off |
| `--create` | | Create missing files (opposite of `-n`/`--no-create`) | On |
| `-u, --index` | `-u` | Update stat information in the index for checked-out files | Off |
| `-z` | `-z` | Terminate stdin and `--temp` output lines with NUL instead of newline | Off |
| `--stdin` | | Read list of paths from standard input | Off |
| `--temp` | | Write checked-out content to temporary files and print their names | Off |
| `--prefix <string>` | | Prepend `<string>` when creating files (trailing `/` targets a directory) | None |
| `--stage <stage>` | | Check out files from the named index stage (`1`, `2`, `3`, or `all`) | Stage `0` |
| `--json` | `-J` | Emit structured JSON envelope to stdout (`pretty`, `compact`, `ndjson`) | Off |
| `--machine` | | Strict machine NDJSON mode (`--json=ndjson --no-pager --color=never --quiet`) | Off |

Hidden boolean negation overrides (`--no-all`, `--no-ignore-skip-worktree-bits`, `--no-force`, `--no-quiet`, `--no-index`, `--no-stdin`, `--no-temp`, `--no-prefix`) are also accepted for last-one-wins CLI compatibility.

## Examples

```bash
# Check out all files in the index, overwriting existing files
libra checkout-index -a -f

# Check out a single tracked file if missing on disk
libra checkout-index -- file.txt

# Materialize index entries under directory out/
libra checkout-index --prefix=out/ -a

# Write conflict stages to temporary files and print paths
libra checkout-index --temp --stage=all conflict.txt

# Read NUL-delimited paths from stdin and update index stat info
printf 'a.txt\0b.txt\0' | libra checkout-index --stdin -z -f -u

# Emit structured JSON output
libra --json checkout-index -a -f
```

## Structured Output

With `--json` or `--machine`:

```json
{
  "ok": true,
  "command": "checkout-index",
  "data": {
    "checked_out": [
      "file.txt"
    ],
    "temp_entries": [
      {
        "path": "conflict.txt",
        "temp_files": [
          ".merge_file_ab12cd",
          ".merge_file_ef34gh",
          ".merge_file_ij56kl"
        ]
      }
    ],
    "errors": []
  }
}
```

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Check out named / `-a` index entries | `libra checkout-index` | `git checkout-index` | N/A |
| `-f`/`--force`, `-n`/`--no-create`, `--create`, `-q`/`--quiet` | Supported | Supported | N/A |
| `-u`/`--index` stat refresh | Supported | Supported | N/A |
| `--prefix <string>` | Supported | Supported | N/A |
| `--stage=1\|2\|3\|all` & `--temp` | Supported | Supported | N/A |
| `--stdin` & `-z` NUL records | Supported (16 MiB / 64 KiB record cap) | Supported | N/A |
| `--ignore-skip-worktree-bits` | Supported | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Requested entries checked out cleanly | — | `0` |
| Missing path from index, existing file without `-f`, unmerged entry without `--stage`, or `skip-worktree` block | `LBR-CLI-003` | `1` |
| Conflicting CLI flags (`-a` with files/`--stdin`, `--stdin` with files) or invalid `--stage` value | `LBR-CLI-002` | `128` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Bare repository (working tree required) | `LBR-REPO-003` | `128` |
| Corrupt index, missing blob, or oversized blob/symlink | `LBR-REPO-002` | `128` |
| Stdin read failure or limit exceeded | `LBR-IO-001` | `128` |
| Symlink parent escape, protected `.libra`/`.git` path, or write failure | `LBR-IO-002` | `128` |
