# `libra memory`

Inspect and rebuild Libra's deterministic Agent development-history memory
projection.

## Synopsis

```bash
libra memory status
libra memory list
libra memory show <episode-id>
libra memory recall --path <path> [--limit <n>]
libra memory rebuild
libra memory status --allow-stale
```

## Description

`libra memory` reads and rebuilds the repository-scoped, zero-authority
projection of durable agent-development facts. Every `memory_episode` row is a
pure function of the repository's committed facts (`commit` / change revisions
and terminal `agent_session` rows), so the projection holds no authoritative
state and can always be re-derived with `libra memory rebuild` (GC-DM-01).

All subcommands are **read-only** — they never write an `operation` row.

**Freshness (fail-closed, ADR-DM-10):** the projection is only as current as
its last `rebuild`. A new commit, newly terminalized or resumed agent session,
or late checkpoint advances the underlying facts past the stored fingerprint,
making the projection stale. `status`, `list`, `show`, and `recall` refuse to
answer from a stale projection and exit `128` with `LBR-MEMORY-001` unless you
pass `--allow-stale`. With `--allow-stale` the JSON envelope marks
`"stale": true` and human output prints a banner; with it unset, the projection
is refreshed on the next `libra memory rebuild`.

**Sources & `recall --path`:**

- `commit` episodes fan out changed code paths via a subtree-OID pruned tree
  diff (storing raw Unix path bytes and `blob_oid_at_end`) and participate in
  `list`, `show`, and `recall --path`.
- `agent_session` episodes derive from terminal captured sessions (`stopped`
  with non-null `stopped_at` → `succeeded`; `quarantined` → `aborted`;
  unrecognized values → `unknown`; `pending`/`active`/`condensed` or `stopped`
  with null `stopped_at` do not emit). Their `anchor_commit` comes from the
  latest checkpoint's `parent_commit` (preserving `null` when unborn; never
  using `tree_oid`). Resuming a stopped session reconciles and removes its
  projected episode (`revoked_count`). `agent_session` episodes appear in
  `list` and `show` and deliberately emit **no** path rows (ADR-DM-04), so they
  do not participate in `recall --path`.
- `recall --path` orders hits deterministically by frozen `selector_version=1`
  (exact raw-byte path > directory prefix > nearest ancestor directory >
  `ended_at DESC` > `outcome` weight > `episode_id ASC`), computes read-time
  `drift` (`current`, `changed`, `path-gone`) against `HEAD` bounded by
  `--limit` (default `20`), preserves raw Unix path bytes via `code_path_b64` /
  `code_path_text`, and never places `temporal` evidence edges inside
  `citations` (ADR-DM-11).

A rebuild derives its input before replacing the stored projection. Episode, evidence, path, and projection-state writes commit in one transaction. If source loading or persistence fails, the last committed projection and its state remain available; the usual freshness checks still apply. Fix the reported error and retry `libra memory rebuild`.

## Subcommands

| Subcommand | Description |
|------------|-------------|
| `status` | Report projection freshness / horizon state and persisted counters |
| `list` | List the derived memory episodes (`commit` and `agent_session`) currently in the window |
| `show` | Render a single derived memory episode (`commit` or `agent_session`) |
| `recall` | Recall path-indexed episodes touching `--path` (or its nearest ancestor directory) with read-time `drift` |
| `rebuild` | Re-derive the zero-authority projection from the current facts |

## Options

| Flag | Subcommand | Description |
|------|------------|-------------|
| `--allow-stale` | `status`, `list`, `show`, `recall` | Answer from the projection even when it is stale (ADR-DM-10); marks `"stale": true` in `--json` and prints a banner in human output |
| `--reveal` | `show` | Reveal the full episode body (by default a short placeholder is shown) |
| `--path <path>` | `recall` | Repository-relative code path (raw Unix bytes preserved without lossy UTF-8 conversion) |
| `--limit <n>` | `recall` | Maximum number of hits and read-time drift checks to perform (default: `20`) |
| `--json` | all | Structured JSON envelope (global flag) |

## Human Output

`status` (fresh): each persisted value is printed on its own line.

```text
schema_version:   1
selector_version: 1
rules_version:    1
horizon_truncated: false
revoked_count:     0
aged_out_count:    0
rebuilt_at:        1791541568
```

When the projection is stale and `--allow-stale` is passed, a banner is printed
first:

```text
memory projection is stale
schema_version:   1
...
```

`list` prints one tab-separated row per episode: `episode_id`, `source_kind`,
and `title`.

`show` prints the episode's identity, outcome, and title. `--reveal` includes
the full body; without it, the body is elided.

## JSON Output

`--json` uses command-specific envelopes:

- `memory` (status / list / show / rebuild)

Each envelope carries a `data` object. `status` uses the frozen read contract
(DM-11):

```json
{
  "ok": true,
  "command": "memory",
  "data": {
    "schema_version": 1,
    "stale": false,
    "selector_version": 1,
    "rules_version": 1,
    "horizon_truncated": false,
    "revoked_count": 0,
    "aged_out_count": 0,
    "rebuilt_at": 1791541568
  }
}
```

`list` returns a `data.episodes` array (including both `commit` and
`agent_session` episodes); `show` returns a single episode object with
non-temporal `citations`, full `evidence` (temporal edges carry
`"confidence": "temporal"`), and `paths` (`code_path_b64` + `code_path_text`);
`recall` returns `selector_version`, `stale`, `query_path_b64`,
`query_path_text`, `limit`, and ordered `hits` (each with read-time `drift`,
`matched_path`, `citations`, and `evidence`); `rebuild` returns the rebuild
report (`projected`, `horizon_truncated`, `revoked_count`, `aged_out_count`).

## Examples

```bash
# Show projection freshness / horizon state
libra memory status

# List the derived memory episodes in the window
libra memory list

# Show a single derived memory episode
libra memory show <episode-id>

# Recall episodes touching a path with read-time drift
libra memory recall --path src/main.rs

# Rebuild the zero-authority projection (GC-DM-01)
libra memory rebuild

# Answer from a stale projection (fail-closed is the default)
libra memory status --allow-stale

# Structured JSON envelope for agents
libra --json memory status
```

The same banner is rendered by `libra memory --help` so the doc and the
CLI surface stay in sync (cross-cutting `--help` EXAMPLES rollout, see
`docs/development/commands/_general.md` item B).

## Notes

- The command requires a Libra repository because the projection lives in
  `.libra/libra.db` and the repository id is needed to scope episodes.
- `memory rebuild` reads up to `memory.horizon` (default `5000`) commits in the
  branch tip's first-parent chain; `revoked_count` and `aged_out_count` are the
  rows removed during that reconciliation (GC-DM-01).
- The projection never leaks host-absolute paths into `--json` (ER-11); code
  paths are emitted as repository-relative byte strings.
