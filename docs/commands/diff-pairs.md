# `libra diff-pairs`

Compute diff output from pre-computed NUL-terminated raw diff file pairs supplied on standard input — the plumbing companion to [`diff-tree`](diff-tree.md) `--raw -z`, equivalent to `git diff-pairs`.

## Synopsis

```bash
libra diff-pairs -z [--raw] [-p | --patch | -s | --no-patch] [--stat] [--numstat]
                 [--shortstat] [--summary] [--name-only] [--name-status]
                 [--full-index] [--binary] [-U <N> | --unified=<N>]
                 [--exit-code] [--quiet] [--output=<FILENAME>]
```

## Description

`libra diff-pairs` is a read-only diff plumbing command that consumes NUL-terminated raw diff records on standard input — typically produced by `libra diff-tree -r -z` (with optional `-M` / `-C` rename and copy detection) — and formats them into patches, diffstats, summaries, or machine-readable lists without re-walking trees.

- **`-z` / `--null` is required**, matching Git (`working without -z is not supported`, exit `129`).
- Input records follow Git's NUL-terminated raw diff grammar: `:<old-mode> <new-mode> <old-oid> <new-oid> <status>\0<path>[\0<dest-path>]\0`. Status letters `A`, `D`, `T`, `U` carry no score; `M` accepts an optional rewrite dissimilarity score; `R` and `C` accept an optional similarity score and two paths (source and destination).
- Empty NUL records (`\0`) separate multiple batches within a single stdin stream; `diff-pairs` flushes each batch and echoes a `\0` separator on stdout between batches.
- Default output is a unified patch (`-p`) when no other output format flag is specified. Referenced blob objects are loaded from repository storage only when content formatting (`-p`, `--stat`, `--numstat`, `--shortstat`, `--binary`, or `--json`) is needed.
- Enforces bounded memory caps: 64 MiB stdin input, 500,000 pair records, 64 MiB per loaded blob, and 256 MiB aggregate blob reads.

Related commands: [`libra diff-tree`](diff-tree.md), [`libra diff`](diff.md), [`libra diff-index`](diff-index.md), and [`libra diff-files`](diff-files.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `--null` | `-z` | Read NUL-terminated raw diff pairs from stdin (required) and use NUL terminators for machine-readable output formats (`--raw`, `--numstat`, `--name-only`, `--name-status`) | Required |
| `--raw` | | Generate diff output in raw format | Off |
| `--patch` | `-p` | Generate unified patch output (default when no other format flag is given) | On (implicit) |
| `--no-patch` | `-s` | Suppress diff output completely (overrides preceding format flags) | Off |
| `--stat` | | Generate a diffstat summary | Off |
| `--numstat` | | Generate machine-readable insertion and deletion counts per file | Off |
| `--shortstat` | | Output only the final summary line of `--stat` | Off |
| `--summary` | | Output a condensed summary of extended header information (create/delete/mode/rename/copy/rewrite) | Off |
| `--name-only` | | Show only names of changed files | Off |
| `--name-status` | | Show only names and status letters (with scores for `R`/`C`) of changed files | Off |
| `--full-index` | | Show full pre- and post-image object IDs on patch `index` lines | Off |
| `--binary` | | Output `GIT binary patch` literal blocks for binary files instead of a summary marker (implies `--full-index`) | Off |
| `--unified <N>` | `-U <N>` | Generate unified patch hunks with `<N>` lines of context | `3` |
| `--exit-code` | | Exit with status `1` when there are differences, `0` otherwise | Off |
| `--quiet` | | Suppress all diff output and exit with status `1` when there are differences | Off |
| `--output <FILENAME>` | | Write diff output to `<FILENAME>` instead of stdout | Off |
| `--json` | `-J` | Emit structured JSON envelope (`{ batches: [...] }`) | Off |
| `--machine` | | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
# Re-emit raw diff pairs from diff-tree
libra diff-tree -r -M -C -C -z HEAD~1 HEAD | libra diff-pairs --raw -z

# Render unified patches from pre-computed raw pairs
libra diff-tree -r -M -z HEAD~1 HEAD | libra diff-pairs -z -p

# Render diffstat summary
libra diff-tree -r -z HEAD~1 HEAD | libra diff-pairs -z --stat

# Render changed file names and status letters
libra diff-tree -r -z HEAD~1 HEAD | libra diff-pairs -z --name-status

# Emit structured JSON batches
libra diff-tree -r -z HEAD~1 HEAD | libra --json diff-pairs -z
```

## Structured Output

With `--json` or `--machine`, `diff-pairs` emits the standard envelope containing an array of per-batch `DiffOutput` records:

```json
{
  "ok": true,
  "command": "diff-pairs",
  "data": {
    "batches": [
      {
        "old_ref": "",
        "new_ref": "",
        "files": [
          {
            "path": "a.txt",
            "status": "modified",
            "insertions": 1,
            "deletions": 1
          }
        ],
        "total_insertions": 1,
        "total_deletions": 1,
        "files_changed": 1
      }
    ]
  }
}
```

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Require `-z` NUL-delimited raw input | `libra diff-pairs -z` | `git diff-pairs -z` | N/A |
| Batch flushing via empty `\0` records | Supported | Supported | N/A |
| Output formats (`--raw`, `-p`, `-s`, `--stat`, `--numstat`, `--shortstat`, `--summary`, `--name-only`, `--name-status`) | Supported | Supported | N/A |
| Patch controls (`-U`, `--full-index`, `--binary`, `--output`) | Supported | Supported | N/A |
| Exit status (`--exit-code`, `--quiet`) | Supported | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Output rendered successfully (or no differences under `--exit-code`/`--quiet`) | — | `0` |
| Differences present with `--exit-code` or `--quiet` | — (silent exit) | `1` |
| Invoked without `-z` / `--null` | `LBR-CLI-002` | `129` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Malformed, truncated, or non-UTF-8 raw record on stdin | `LBR-CLI-002` | `128` |
| Missing or corrupt referenced blob object | `LBR-REPO-002` | `128` |
| Input/blob cap exceeded or I/O read/write failure | `LBR-IO-001` / `LBR-IO-002` | `128` |
