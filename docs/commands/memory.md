# `libra memory`

Inspect, search, and rebuild Libra's deterministic Agent development-history
memory projection.

## Synopsis

```bash
libra memory status
libra memory list
libra memory show <episode-id>
libra memory recall --path <path> [--limit <n>]
libra memory search <query> [--limit <n>]
libra memory rebuild
libra memory status --allow-stale
```

## Description

`libra memory` reads, searches, and rebuilds the repository-scoped,
zero-authority projection of durable agent-development facts. Every
`memory_episode` row is a pure function of the repository's durable facts
(`commit` / change revisions, terminal `agent_session` rows, and terminal
`agent_run` `review` / `investigate` manifests), so the projection holds no
authoritative state and can always be re-derived with `libra memory rebuild`
(GC-DM-01). Memory does not replicate across `clone` / `push` / `cloud`
(ADR-DM-02).

All subcommands are **read-only** — they never write an `operation` row.

**Freshness (fail-closed, ADR-DM-10):** the projection is only as current as
its last `rebuild`. A new commit, newly terminalized or resumed agent session,
late checkpoint, newly finalized or removed review/investigate run, or missing/
restored `findings_oid` blob advances the underlying facts past the stored
fingerprint, making the projection stale. `status`, `list`, `show`, `recall`,
and `search` refuse to answer from a stale projection and exit `128` with
`LBR-MEMORY-001` unless you pass `--allow-stale`. With `--allow-stale` the JSON
envelope marks `"stale": true` and human output prints a banner; with it unset,
the projection is refreshed on the next `libra memory rebuild`.

**Sources, `recall --path`, and `search`:**

- `commit` episodes fan out changed code paths via a subtree-OID pruned tree
  diff (storing raw Unix path bytes and `blob_oid_at_end`) and participate in
  `list`, `show`, `recall --path`, and `search`.
- `agent_session` episodes derive from terminal captured sessions (`stopped`
  with non-null `stopped_at` → `succeeded`; `quarantined` → `aborted`;
  unrecognized values → `unknown`; `pending`/`active`/`condensed` or `stopped`
  with null `stopped_at` do not emit). Their `anchor_commit` comes from the
  latest checkpoint's `parent_commit` (preserving `null` when unborn; never
  using `tree_oid`). Resuming a stopped session reconciles and removes its
  projected episode (`revoked_count`). `agent_session` episodes appear in
  `list`, `show`, and `search`, and deliberately emit **no** path rows
  (ADR-DM-04), so they do not participate in `recall --path`.
- `agent_run` episodes derive from terminal `libra review` and
  `libra investigate` run directories under `.libra/sessions/agent-runs/`
  (`paused` investigate runs and in-flight runs with null `terminal_state` do
  not emit). Directory entries are scanned under a hard `100,000`-entry safety
  ceiling (failing closed without pruning existing episodes if exceeded),
  retaining only the bounded `memory.horizon_runs` (default `2000`) ascending
  `run_id` prefix in memory and parsing at most `memory.horizon_runs`
  `state.json` files; **the selected set is the ascending `run_id` prefix, not
  the newest N runs** (GC-DM-06). Findings text is read lazily from `findings_oid` and sanitized
  through `render_untrusted_findings` (stripping ANSI/OSC/control sequences)
  before entering `body` and `memory_episode_search_doc` (ADR-DM-05). If a
  `findings_oid` blob is missing, the episode is retained with an empty body
  and an `unresolved` evidence edge; restoring the blob flips
  `findings_resolvable` in the set fingerprint and recovers the text on the
  next `rebuild`. Path rows are emitted for `agent_run` only when
  `target_scope` parses as a supported `<from>..<to>` revision range whose
  commits resolve in object storage; natural-language topics emit zero paths.
- `recall --path` orders hits deterministically by frozen `selector_version=1`
  (exact raw-byte path > directory prefix > nearest ancestor directory >
  `ended_at DESC` > `outcome` weight > `episode_id ASC`), computes read-time
  `drift` (`current`, `changed`, `path-gone`) against `HEAD` bounded by
  `--limit` (default `20`), preserves raw Unix path bytes via `code_path_b64` /
  `code_path_text`, and never places `temporal` evidence edges inside
  `citations` (ADR-DM-11).
- `search <query>` queries the on-demand SQLite FTS5 external-content virtual
  table `memory_episode_fts` (created and backfilled transactionally on first
  search on the Repository database role only, ADR-DM-06) using frozen BM25
  weights `(8.0, 4.0, 2.0)` over `(title, body, paths_text)` with deterministic
  tie-break `ended_at DESC, episode_id ASC`. Queries are capped at 4 KiB total,
  256 B per term, and 32 terms, with every term escaped as a double-quoted
  literal phrase (`LBR-MEMORY-003` on invalid/oversized queries). When FTS5 is
  unavailable (including on Redb repositories), `search` returns `LBR-MEMORY-004`.
  `status`, `list`, `show`, and `recall` remain available. Ordinary projection
  writes never create the FTS index. An absent index may remain absent during
  `libra memory rebuild`.

A rebuild derives its input before replacing the stored projection. Episode,
evidence, path, search-doc, FTS5 posting, and projection-state writes commit in
one transaction. If source loading or persistence fails, the last committed
projection and its state remain available; the usual freshness checks still
apply.

If a projection write or `libra memory rebuild` fails to maintain an existing
SQLite FTS5 index, the write rolls back with `LBR-REPO-002`. Pause projection
writes and migration. Preserve the original database and logs. Verify a copy
on a supported SQLite FTS5 build before retrying. Do not delete the index.

## Subcommands

| Subcommand | Description |
|------------|-------------|
| `status` | Report projection freshness, horizon state, persisted counters, and FTS5 integrity-check status |
| `list` | List the derived memory episodes (`commit`, `agent_session`, and `agent_run`) currently in the window |
| `show` | Render a single derived memory episode (`commit`, `agent_session`, or `agent_run`) |
| `recall` | Recall path-indexed episodes touching `--path` (or its nearest ancestor directory) with read-time `drift` |
| `search` | Full-text BM25 search across projected episodes (`title`, `body`, `paths_text`) |
| `rebuild` | Re-derive the zero-authority projection from the current facts |

## Options

| Flag | Subcommand | Description |
|------|------------|-------------|
| `--allow-stale` | `status`, `list`, `show`, `recall`, `search` | Answer from the projection even when it is stale (ADR-DM-10); marks `"stale": true` in `--json` and prints a banner in human output |
| `--reveal` | `show` | Reveal the full episode body (by default a short placeholder is shown when empty) |
| `--path <path>` | `recall` | Repository-relative code path (raw Unix bytes preserved without lossy UTF-8 conversion) |
| `--limit <n>` | `recall`, `search` | Maximum number of hits (and read-time drift checks for `recall`) to return (default: `20`) |
| `<query>` | `search` | Plain-text query string (max 4 KiB total, 256 B per term, 32 terms; literal phrase escaped) |
| `--json` | all | Structured JSON envelope (global flag) |

## Human Output

`status` (fresh): each persisted value is printed on its own line, followed by
FTS5 integrity and evidence/outcome diagnostics.

```text
schema_version:      1
selector_version:    1
rules_version:       1
horizon_truncated:   false
revoked_count:       0
aged_out_count:      0
rebuilt_at:          1791541568
fts_integrity:       ok
unresolved_evidence: 0
unknown_outcomes:    0
```

When the projection is stale and `--allow-stale` is passed, a banner is printed
first:

```text
memory projection is stale
schema_version:      1
...
```

`list` prints one tab-separated row per episode: `episode_id`, `source_kind`,
and `title`.

`show` prints the episode's identity, outcome, title, body, non-temporal
citations, temporal links, and paths.

`search` prints each ranked hit (`episode_id`, BM25 score, `source_kind`,
`outcome`, `title`) along with non-temporal `citations:` and separated
`temporal-links:`.

## JSON Output

`--json` uses command-specific envelopes:

- `memory` (`status` / `list` / `show` / `recall` / `search` / `rebuild`)

Each envelope carries a `data` object. `status` preserves the frozen DM-11 keys
and adds `fts_integrity`, `fts_integrity_ok`, `unresolved_evidence_count`, and
`unknown_outcome_count`:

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
    "rebuilt_at": 1791541568,
    "fts_integrity": "ok",
    "fts_integrity_ok": true,
    "unresolved_evidence_count": 0,
    "unknown_outcome_count": 0
  }
}
```

`list` returns a `data.episodes` array (including `commit`, `agent_session`, and
`agent_run` episodes); `show` returns a single episode object with non-temporal
`citations`, full `evidence` (temporal edges carry `"confidence": "temporal"`),
and `paths` (`code_path_b64` + `code_path_text`); `recall` returns
`selector_version`, `stale`, `query_path_b64`, `query_path_text`, `limit`, and
ordered `hits` (each with read-time `drift`, `matched_path`, `citations`, and
`evidence`); `search` returns `selector_version`, `stale`, `query`, `limit`,
and BM25-ordered `hits`; `rebuild` returns the rebuild report (`projected`,
`horizon_truncated`, `revoked_count`, `aged_out_count`).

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

# Search projected episodes with frozen BM25 ranking
libra memory search "retry loop"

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

- The command requires a Libra repository because the projection lives in the
  repository store and the repository id is needed to scope episodes.
- `memory rebuild` reads up to `memory.horizon` (default `5000`) commits /
  sessions and parses up to `memory.horizon_runs` (default `2000`) run
  `state.json` files (ascending `run_id` prefix, not newest N); `revoked_count`
  and `aged_out_count` are the rows removed during reconciliation (GC-DM-01).
- The projection never leaks host-absolute paths into `--json` (ER-11); code
  paths are emitted as repository-relative byte strings.
- Stable error codes: `LBR-MEMORY-001` (stale projection fail-closed),
  `LBR-MEMORY-002` (episode not found), `LBR-MEMORY-003` (invalid or oversized
  search query), `LBR-MEMORY-004` (FTS5 search unavailable),
  `LBR-REPO-002` (existing FTS5 index maintenance failed and the write rolled back).
