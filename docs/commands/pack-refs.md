# `libra pack-refs`

Pack loose heads, tags, and other references into `.libra/packed-refs` for faster reference lookup and cleaner repository storage.

## Synopsis

```bash
libra pack-refs [OPTIONS]
```

## Description

`libra pack-refs` consolidates loose reference files under `.libra/refs/` into `.libra/packed-refs` atomically via `.libra/packed-refs.lock` while holding `MaintenanceLock::shared`.

- By default, tags under `refs/tags/` are packed (and loose refs are pruned unless `--no-prune` is given). Pass `--all` to pack all non-symbolic loose references across `refs/*`.
- Use repeatable `--include <pattern>` and `--exclude <pattern>` glob filters to narrow the packed reference set.
- Database-backed references (SQLite / Redb) and symbolic references are preserved untouched.
- In human output mode, `pack-refs` succeeds silently with exit code `0`.

Related commands: [`libra maintenance`](maintenance.md) (`maintenance run --task pack-refs`), [`libra gc`](gc.md), and [`libra show-ref`](show-ref.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `--all` | | Pack all non-symbolic refs instead of only tags (overrides `--no-all`, last wins) | Off |
| `--prune` | | Remove loose ref files after packing them into `packed-refs` (overrides `--no-prune`, last wins) | On |
| `--no-prune` | | Keep loose ref files after writing `packed-refs` (overrides `--prune`, last wins) | Off |
| `--auto` | | Pack refs only when maintenance heuristics consider it worthwhile | Off |
| `--include <PATTERN>` | | Include refs matching `<PATTERN>` (repeatable) | None |
| `--exclude <PATTERN>` | | Exclude refs matching `<PATTERN>` (repeatable) | None |
| `--json` | `-J` | Emit structured JSON output | Off |
| `--machine` | | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |

Hidden compatibility toggles `--no-all` and `--no-auto` are also accepted for Git parity (last wins).

## Examples

```bash
libra pack-refs                                   # Pack tags and prune loose tag files
libra pack-refs --all                             # Pack all loose refs and prune them
libra pack-refs --all --no-prune                  # Write packed-refs while keeping loose files
libra pack-refs --include 'refs/heads/*' --exclude 'refs/heads/tmp/*'
libra --json pack-refs --all                      # Emit structured JSON summary
```

## Structured Output

With `--json` or `--machine`, `pack-refs` emits:

```json
{
  "ok": true,
  "command": "pack-refs",
  "data": {
    "packed_refs_path": "/path/to/repo/.libra/packed-refs",
    "refs_packed": 12,
    "loose_pruned": 12,
    "all": true,
    "prune": true
  }
}
```

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Pack tags by default | `libra pack-refs` | `git pack-refs` | N/A |
| Pack all refs | `--all` / `--no-all` | `--all` / `--no-all` | N/A |
| Prune loose refs | `--prune` (default) / `--no-prune` | `--prune` / `--no-prune` | N/A |
| Heuristic auto mode | `--auto` / `--no-auto` | `--auto` / `--no-auto` | N/A |
| Include / exclude globs | `--include <pattern>` / `--exclude <pattern>` | `--include` / `--exclude` | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Refs packed successfully | — | `0` |
| Outside a Libra repository | `LBR-REPO-001` | `128` |
| Invalid arguments | `LBR-CLI-002` | `129` |
| Lock or filesystem I/O failure | `LBR-IO-001` / `LBR-IO-002` | `128` |
