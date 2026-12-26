# `libra commit-graph`

Write and verify Git-compatible `CGPH` v1 commit-graph files (single-file or split chains) for fast ancestry queries and maintenance compatibility.

## Synopsis

```bash
libra commit-graph write [OPTIONS]
libra commit-graph verify [OPTIONS]
```

## Description

`libra commit-graph` builds and validates Git `CGPH` v1 commit-graph files under `<object-dir>/info/commit-graph` (or split chains under `<object-dir>/info/commit-graphs/commit-graph-chain`).

- **`write`** collects commits from refs (`--reachable`), packfile index names on stdin (`--stdin-packs`), commit OIDs/revisions on stdin (`--stdin-commits`), an existing commit-graph (`--append`), or `--input <MODE>`, computes topological generation numbers, and atomically writes the resulting `CGPH` v1 graph while holding `MaintenanceLock::shared` (when targeting the repository's default object directory).
- **`verify`** reads and validates the commit-graph file or split chain fail-closed (magic/version/hash kind, chunk table, sorted OID fanout/lookup, checksum trailer, parent indices, generation invariants, and—unless `--shallow` is set—cross-checks every commit against object storage).
- **Hash format support:** Supports SHA-1 and SHA-256 repositories identically across SQLite and Redb backends. Because the Git `CGPH` v1 binary format defines hash versions only for SHA-1 and SHA-256, `write` cleanly skips BLAKE3 repositories (`skipped: true` in JSON output).

Related commands: [`libra maintenance`](maintenance.md) (`maintenance run --task commit-graph`), [`libra repack`](repack.md), [`libra pack-refs`](pack-refs.md), and [`libra gc`](gc.md).

## Subcommands

| Subcommand | Description |
|------------|-------------|
| `write` | Write a single commit-graph file or split commit-graph chain from reachable refs, packs, or stdin commits |
| `verify` | Verify commit-graph file or split chain integrity and (unless `--shallow`) cross-check commits against object storage |

## Options

### `write` options

| Flag | Description | Default |
|------|-------------|---------|
| `--reachable` | Include all commits reachable from any reference (branches, tags, remotes, `HEAD`) | Off |
| `--stdin-packs` | Read packfile index names from standard input and include their commits | Off |
| `--stdin-commits` | Read commit OIDs or revisions from standard input and include them and their ancestors | Off |
| `--append` | Include all commits already present in the existing commit-graph file | Off |
| `--split[=<STRATEGY>]` | Write a split commit-graph chain (`merge`, `no-merge`, or `replace`; bare `--split` means `merge`) | Off |
| `--object-dir <DIR>` | Use `<DIR>` as the object directory and commit-graph location | Repository `.libra/objects` |
| `--progress[=<MODE>]` | Show progress updates (`json`, `text`, `none`, `auto`; overrides `--no-progress`, last wins) | `auto` |
| `--no-progress` | Suppress progress updates (overrides `--progress`, last wins) | Off |
| `--changed-paths` | Compute/enable changed-path Bloom filter flag (accepted for Git compatibility; overrides `--no-changed-paths`) | Off |
| `--no-changed-paths` | Disable changed-path Bloom filters (overrides `--changed-paths`) | Off |
| `--max-commits <N>` | Maximum new commits in a split layer before merging (accepted for Git compatibility) | None |
| `--size-multiple <N>` | Size multiple threshold for split chain merging (accepted for Git compatibility) | None |
| `--expire-time <TIME>` | Expiration time for superseded split commit-graph layers (accepted for Git compatibility) | None |
| `--input <MODE>` | Specify commit input source (`reachable`, `stdin-packs`, `stdin-commits`, `append`, `none`; repeatable) | Default packed commits |
| `--json` / `-J` | Emit structured JSON output | Off |
| `--machine` | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |

### `verify` options

| Flag | Description | Default |
|------|-------------|---------|
| `--shallow` | Only verify commit-graph structure, ordering, parent references, and checksum without loading commits from object storage | Off |
| `--object-dir <DIR>` | Use `<DIR>` as the object directory and commit-graph location | Repository `.libra/objects` |
| `--progress[=<MODE>]` | Show progress updates (`json`, `text`, `none`, `auto`; overrides `--no-progress`, last wins) | `auto` |
| `--no-progress` | Suppress progress updates (overrides `--progress`, last wins) | Off |
| `--json` / `-J` | Emit structured JSON output | Off |
| `--machine` | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
libra commit-graph write --reachable           # Write a commit-graph covering all reachable commits
libra commit-graph write --stdin-commits       # Write a commit-graph from commit OIDs on stdin
libra commit-graph write --stdin-packs         # Write a commit-graph from pack names on stdin
libra commit-graph write --reachable --split   # Write a split commit-graph chain
libra commit-graph verify                      # Verify the commit-graph file against object storage
libra commit-graph verify --shallow            # Verify structure and checksums without loading commits
libra --json commit-graph verify               # Emit structured JSON verification summary
```

### Moving changed-path filters between platforms

Version 1 Bloom filters encode non-ASCII paths according to the platform's C `char` signedness. Libra can verify both encodings. Native Git on a different platform may miss commits when filtering history by path. Before using native Git after moving a repository between platforms with different `char` signedness, regenerate the graph on the destination. Do the same for older Libra graphs on platforms where `char` is unsigned. Verification alone leaves existing filters unchanged.

For a Libra repository, run `libra commit-graph write --reachable --changed-paths` to rebuild the graph in `.libra/objects`, then run `libra commit-graph verify`.

For a separate Git object directory, `--reachable` still reads the Libra repository's refs. Instead, pass the full commit IDs of the Git tips to include, one per line, to `libra commit-graph write --object-dir .git/objects --stdin-commits --changed-paths`. Verify with `libra commit-graph verify --object-dir .git/objects`. Substitute the actual object directory in both commands.

For a split chain, add `--split=replace` to the write command. Rebuilding leaves commits and refs intact.

When mixing versions or rolling back, older Libra versions that only check signed v1 filters may report `LBR-REPO-002` for a valid graph written on an unsigned-`char` platform. Verify with the current Libra version. Rebuilding with the older writer can cause native Git to miss commits on that platform again.

## Structured Output

With `--json` or `--machine`:

- `write` emits:

```json
{
  "ok": true,
  "command": "commit-graph",
  "data": {
    "action": "write",
    "commits_written": 42,
    "split": false,
    "skipped": false,
    "path": "/path/to/repo/.libra/objects/info/commit-graph"
  }
}
```

- `verify` emits:

```json
{
  "ok": true,
  "command": "commit-graph",
  "data": {
    "action": "verify",
    "valid": true,
    "shallow": false,
    "layers_verified": 1,
    "commits_verified": 42
  }
}
```

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| `commit-graph write` (`--reachable`, `--stdin-packs`, `--stdin-commits`, `--append`, `--input`) | Supported (`CGPH` v1) | `git commit-graph write` | N/A |
| Split commit-graph chains (`--split[=merge\|no-merge\|replace]`) | Supported | Supported | N/A |
| `commit-graph verify` (`--shallow`, `--object-dir`) | Supported | `git commit-graph verify` | N/A |
| SHA-1 & SHA-256 commit-graph files | Supported (BLAKE3 skips cleanly) | SHA-1 & SHA-256 | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

See [`COMPATIBILITY.md`](../../COMPATIBILITY.md) for the full command-level matrix.

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Write or verification succeeded | — | `0` |
| Outside a Libra repository (when `--object-dir` is omitted) | `LBR-REPO-001` | `128` |
| Invalid flags, invalid `--split` strategy, or invalid `--object-dir` target | `LBR-CLI-002` / `LBR-CLI-003` | `129` |
| Corrupt commit-graph, checksum mismatch, or missing referenced object | `LBR-REPO-002` | `128` |
| Lock or filesystem read/write failure | `LBR-IO-001` / `LBR-IO-002` | `128` |
