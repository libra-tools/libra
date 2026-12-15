# `libra sparse-checkout`

Reduce the working tree to a subset of tracked files using cone-mode directory prefix rules or non-cone gitignore-style patterns persisted in `.libra/info/sparse-checkout`.

## Synopsis

```bash
libra sparse-checkout init [--cone | --no-cone] [--sparse-index | --no-sparse-index]
libra sparse-checkout set [--cone | --no-cone] [--skip-checks | --no-skip-checks] [--sparse-index | --no-sparse-index] [--stdin] [<patterns>...]
libra sparse-checkout add [--skip-checks | --no-skip-checks] [--stdin] [<patterns>...]
libra sparse-checkout list
libra sparse-checkout reapply [--cone | --no-cone] [--sparse-index | --no-sparse-index]
libra sparse-checkout disable
libra sparse-checkout check-rules [--cone | --no-cone] [--rules-file <FILE>] [-z]
```

## Description

`libra sparse-checkout` manages `.libra/info/sparse-checkout` (per-worktree metadata directory) along with `core.sparseCheckout`, `core.sparseCheckoutCone`, and optional `index.sparse` configuration across both SQLite and Redb backends, updating index `skip-worktree` bits via `index_tx` and materializing or pruning clean working-tree files.

- **Cone mode (`--cone`, default):** matches top-level root files plus recursive subtrees under the listed directory prefixes (`/*`, `!/`, and `!<dir>/` patterns in `.libra/info/sparse-checkout`). Cone validation rejects wildcard/non-directory patterns unless `--skip-checks` is passed.
- **Non-cone mode (`--no-cone`):** evaluates gitignore-style patterns line by line against tracked paths.
- **Dirty & conflict safety:** `sparse-checkout` never silently discards modified or untracked files; dirty out-of-cone files remain on disk (reported in `skipped_dirty` under `--json`). Unmerged/conflicted entries during `merge` are always materialized in the working tree even when outside the active sparse cone.
- **Cross-command integration:** `checkout`, `switch`, `reset`, `restore`, `merge`, and `clone --sparse` honor active `.libra/info/sparse-checkout` rules and preserve `skip-worktree` bits on out-of-cone paths. `add`, `mv`, and `rm` enforce sparse-checkout boundaries by default and accept `--sparse` to stage, move, or remove out-of-cone `skip-worktree` entries.
- **Difference from `libra sparse-view`:** [`libra sparse-view`](sparse-view.md) is a Libra-only read-only display filter over `ls-files` and worktree `diff` that never modifies disk files or `skip-worktree` bits; `libra sparse-checkout` materializes and prunes the working tree like `git sparse-checkout`.

Related commands: [`libra clone`](clone.md), [`libra checkout`](checkout.md), [`libra switch`](switch.md), [`libra restore`](restore.md), [`libra reset`](reset.md), [`libra merge`](merge.md), [`libra add`](add.md), [`libra mv`](mv.md), [`libra rm`](rm.md), [`libra update-index`](update-index.md), and [`libra sparse-view`](sparse-view.md).

## Subcommands

| Subcommand | Description |
|------------|-------------|
| `init` | Initialize sparse-checkout configuration (`core.sparseCheckout=true`), write default rules (top-level files only in cone mode), and narrow the working tree |
| `set` | Replace active sparse-checkout directories or patterns, update `.libra/info/sparse-checkout`, and materialize/prune the working tree |
| `add` | Append directories or patterns to the existing sparse-checkout rules and materialize newly matched files |
| `list` | Print the active sparse-checkout directories (in cone mode) or raw patterns (in non-cone mode) |
| `reapply` | Re-apply the active `.libra/info/sparse-checkout` rules to the index and working tree (optionally switching cone or sparse-index settings) |
| `disable` | Disable `core.sparseCheckout`, clear `skip-worktree` bits, and restore the full working tree |
| `check-rules` | Read repository-relative paths from stdin and output those matched by the active rules or `--rules-file <FILE>` |

## Options

| Flag | Short | Applies To | Description | Default |
|------|-------|------------|-------------|---------|
| `--cone` | | `init`, `set`, `reapply`, `check-rules` | Enable cone-mode directory prefix matching (overrides `--no-cone`, last wins) | On (`init`) / keep current |
| `--no-cone` | | `init`, `set`, `reapply`, `check-rules` | Disable cone mode and evaluate gitignore-style patterns (overrides `--cone`, last wins) | Off |
| `--sparse-index` | | `init`, `set`, `reapply` | Set `index.sparse=true` (overrides `--no-sparse-index`, last wins) | Unset |
| `--no-sparse-index` | | `init`, `set`, `reapply` | Set `index.sparse=false` (overrides `--sparse-index`, last wins) | Unset |
| `--skip-checks` | | `set`, `add` | Skip cone-mode pattern validation checks (overrides `--no-skip-checks`, last wins) | Off |
| `--no-skip-checks` | | `set`, `add` | Enforce cone-mode pattern validation checks (overrides `--skip-checks`, last wins) | On |
| `--stdin` | | `set`, `add` | Read directories or patterns from standard input (one per line) instead of positional arguments | Off |
| `--rules-file <FILE>` | | `check-rules` | Read sparse-checkout rules from `<FILE>` instead of `.libra/info/sparse-checkout` | `.libra/info/sparse-checkout` |
| `-z` | `-z` | `check-rules` | Read stdin paths and emit matched stdout paths separated by NUL bytes instead of newlines | Off |
| `--json` | `-J` | all | Emit structured JSON output | Off |
| `--machine` | | all | Emit compact single-line NDJSON output (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
libra sparse-checkout init --cone              # Enable cone-mode sparse checkout (top-level files only)
libra sparse-checkout init --no-cone           # Enable non-cone pattern-based sparse checkout
libra sparse-checkout set src docs             # Materialize only root files, src/, and docs/
libra sparse-checkout add tests                # Add tests/ to the active sparse-checkout cone
libra sparse-checkout list                     # List active sparse-checkout directories or patterns
libra sparse-checkout reapply                  # Re-apply sparse-checkout rules to the working tree
libra sparse-checkout disable                  # Restore the full working tree and disable sparse checkout
printf 'src/main.rs\nother/a.txt\n' | libra sparse-checkout check-rules --cone
```

## Structured Output

With `--json` or `--machine`:

- Mutation subcommands (`init`, `set`, `add`, `reapply`, `disable`) emit:

```json
{
  "ok": true,
  "command": "sparse-checkout",
  "data": {
    "action": "set",
    "enabled": true,
    "cone": true,
    "patterns": ["src", "docs"],
    "materialized": 14,
    "pruned": 32,
    "skipped_dirty": []
  }
}
```

- `list` emits `{ "action": "list", "enabled": true, "cone": true, "entries": ["src", "docs"] }`.
- `check-rules` emits `{ "action": "check-rules", "cone": true, "matched": ["src/main.rs"] }`.

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| `init` / `set` / `add` / `list` / `reapply` / `disable` / `check-rules` | Supported | `git sparse-checkout` | `jj sparse` |
| Cone & non-cone `.libra/info/sparse-checkout` rules | Supported (`--cone` / `--no-cone`) | `.git/info/sparse-checkout` | Pattern-based |
| Sparse-aware `checkout` / `switch` / `reset` / `restore` / `merge` | Supported (conflicts materialized outside cone) | Supported | N/A |
| Out-of-cone protection in `add` / `mv` / `rm` | Supported (`--sparse` override) | Supported (`--sparse`) | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

See [`COMPATIBILITY.md`](../../COMPATIBILITY.md) for the full command-level matrix.

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Operation succeeded | — | `0` |
| Outside a Libra repository | `LBR-REPO-001` | `128` |
| Invalid flags, invalid cone pattern, or invalid `--rules-file` target | `LBR-CLI-002` / `LBR-CLI-003` | `129` |
| Invalid repository state (e.g. `add`/`reapply` when not initialized or bare worktree required) | `LBR-REPO-003` | `128` |
| Corrupt metadata or rules file | `LBR-REPO-002` | `128` |
| Filesystem read/write failure | `LBR-IO-001` / `LBR-IO-002` | `128` |
