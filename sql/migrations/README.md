# Schema migrations directory

This directory holds **versioned SQL migrations** (idempotent by default,
with a narrow claim-first RENAME-rebuild exception — see below) managed by
`crate::internal::db::migration::MigrationRunner` (CEX-12.5).

## Filename convention

```
YYYYMMDDNN_<snake_case_name>.sql         # forward (up) migration
YYYYMMDDNN_<snake_case_name>_down.sql    # optional matching rollback
```

- `YYYYMMDDNN` is a 10-digit monotonic version derived from the calendar date
  the migration was authored, suffixed with a 2-digit ordinal so multiple
  migrations on the same day stay ordered (e.g., `2026050301`, `2026050302`,
  `2026050303`). The runner enforces strictly increasing versions at
  registration time.
- `<snake_case_name>` mirrors the migration's `name` field passed to
  `Migration { name: "...", .. }`.
- Forward migrations are required; `_down.sql` files are optional. A
  migration without a matching `_down.sql` cannot be rolled back through.

> Older docs referenced a 4-digit `NNNN` scheme; the codebase has standardised
> on `YYYYMMDDNN` since the very first registered migration (`2026050301`).

## Idempotency requirement

Forward DDL **should be idempotent** at the SQL level:

- `CREATE TABLE IF NOT EXISTS ...` (never bare `CREATE TABLE`)
- `CREATE INDEX IF NOT EXISTS ...`
- `ALTER TABLE ... ADD COLUMN` is OK only when guarded by a column-exists
  check (sqlite-specific) or scoped behind a feature flag.

Exception: RENAME-based table rebuilds (e.g. `2026072101`, `2026072301`)
are inherently non-idempotent. They are safe only because the runner claims
the `schema_versions` row *before* executing the up DDL inside the same
transaction (claim-first), so the DDL can never run twice — including under
concurrent upgraders. Plain additive migrations must still be written
idempotently (see the rationale below).

Rationale: legacy databases initialized via `sqlite_20260309_init.sql` may
already contain tables that an early migration tries to create. Idempotent
DDL means the schema-upgrade path can safely apply every pending
migration over such pre-existing shapes. For plain additive migrations the
`schema_versions` table is bookkeeping; for the RENAME-rebuild exception it
is also the safety layer — the claim-first transaction is what prevents a
second execution. Normal schema-managed connections check compatibility and
apply pending migrations automatically on open; there is no separate `libra db
upgrade` command. Read-only inspection connections do not migrate the database.

## Transaction-unsafe DDL is forbidden

The runner wraps every `up` and `down` DDL body in a SQLite transaction so
the schema change and the `schema_versions` insert/delete are atomic. SQLite
does not allow these statement types inside a transaction:

- `VACUUM` and `VACUUM INTO ...`
- Explicit `BEGIN` / `COMMIT` / `ROLLBACK` (the runner already manages this
  layer)
- `PRAGMA journal_mode = ...`, `PRAGMA wal_checkpoint`, and any other
  PRAGMA documented as transaction-sensitive

If a future CEX needs one of these, it must run the statement **outside**
the migration runner (e.g., in a dedicated maintenance command) and have
the migration only flip schema state.

## Don't reuse legacy `ensure_*_schema` table names without verification

The four legacy helpers in `src/internal/db.rs`
(`ensure_config_kv_schema`, `ensure_ai_projection_schema`,
`ensure_ai_runtime_contract_schema`), plus the two bootstrap files
(`sqlite_20260309_init.sql` for core git + AI baseline, and
`sqlite_20260415_ai_runtime_contract.sql` for the AI runtime-contract
extension), own their tables. A new migration whose `up` DDL targets one
of those tables but ships a different shape will silently no-op against
legacy DBs (because of `IF NOT EXISTS`) and create a hidden schema drift
between fresh and legacy installs.

If a CEX must touch a legacy-owned table, it should:

1. First run a `PRAGMA table_info(<name>)` (or sea-orm equivalent) inside
   the migration to detect the shape; bail out with a clear error if it
   differs from what the migration assumes.
2. Or, preferred: leave the table alone and create a *new* table that
   joins back to the legacy one by id. Future CEX-15 / CEX-16 should
   default to this pattern.

## Registering migrations in code

The runner does **not** auto-load files from this directory at runtime
(SQLite migrations are compile-time critical and we want them embedded in
the binary). Instead, every migration is registered in
`crate::internal::db::migration::builtin_migrations` via
`include_str!("../../sql/migrations/<file>.sql")`.

When adding a new migration:

1. Drop the SQL into `sql/migrations/YYYYMMDDNN_<name>.sql` (and optionally
   `YYYYMMDDNN_<name>_down.sql`).
2. Add a corresponding entry to `builtin_migrations()` in
   `src/internal/db/migration.rs`, with the SQL embedded via
   `include_str!`. **Path**: from `src/internal/db/migration.rs` the
   correct relative path is `../../../sql/migrations/<file>.sql` (three
   `..` segments to escape `src/internal/db/`, then descend into
   `sql/migrations/`). Compare against the existing
   `src/internal/db.rs:include_str!("../../sql/sqlite_20260309_init.sql")`
   which sits one directory shallower and uses two `..` segments. The
   version number must be strictly greater than the previous one (the
   runner enforces this at registration time).
3. Add a unit / integration test under `tests/db_migration_test.rs`
   verifying the new table / column appears after `run_pending` and that a
   second `run_pending` is a no-op.

## CEX-12.5 initial state

CEX-12.5 shipped the framework with **zero registered migrations**. The
`builtin_migrations()` registry was empty; the existing legacy schema
remained owned by `sqlite_20260309_init.sql` and the `ensure_*_schema`
helpers in `db.rs`. Subsequent CEXes have populated this directory.

## Current registry

| Version       | Name                | Source                                          |
|---------------|---------------------|-------------------------------------------------|
| `2026050301`  | `automation_log`    | `2026050301_automation_log{,_down}.sql`         |
| `2026050302`  | `agent_usage_stats` | `2026050302_agent_usage_stats{,_down}.sql`      |
| `2026050303`  | `agent_capture`     | `2026050303_agent_capture{,_down}.sql`          |
| `2026050501`  | `agent_checkpoint_parent_nullable` | `2026050501_agent_checkpoint_parent_nullable{,_down}.sql` |
| `2026050601`  | `approved_permission` | `2026050601_approved_permission{,_down}.sql`  |
| `2026050801`  | `agent_usage_stats_agent_name` | `2026050801_agent_usage_stats_agent_name{,_down}.sql` |
| `2026052301`  | `source_call_log` | `2026052301_source_call_log{,_down}.sql` |
| `2026053101`  | `ai_final_decision` | `2026053101_ai_final_decision{,_down}.sql` |
| `2026060201`  | `source_call_log_agent_run_id` | `2026060201_source_call_log_agent_run_id{,_down}.sql` |
| `2026060401`  | `cherry_pick_state` | `2026060401_cherry_pick_state{,_down}.sql` |
| `2026060801`  | `revert_sequence` | `2026060801_revert_sequence{,_down}.sql` |
| `2026061401`  | `notes` | `2026061401_notes{,_down}.sql` |
| `2026062301`  | `rename_agent_traces_branch` | `2026062301_rename_agent_traces_branch{,_down}.sql` |
| `2026070201`  | `metadata_kv` | `2026070201_metadata_kv{,_down}.sql` |
| `2026070202`  | `working_dirty` | `2026070202_working_dirty{,_down}.sql` |
| `2026070301`  | `revision_ordinal` | `2026070301_revision_ordinal{,_down}.sql` |
| `2026070401`  | `sequence_state` | `2026070401_sequence_state{,_down}.sql` (lore.md 2.6: unified sequencer store; folds cherry-pick forward, drops the `cherry_pick_state`/`revert_sequence` legacy tables) |
| `2026070501`  | `layer` | `2026070501_layer{,_down}.sql` (lore.md 2.4: `layer`+`layer_path` local-overlay side-tables; owner `internal::layer`) |
| `2026070601`  | `object_obliteration` | `2026070601_object_obliteration{,_down}.sql` (lore.md 2.5: intentional-absence tombstone registry; owner `internal::obliteration`) |
| `2026070701`  | `sparse_view` | `2026070701_sparse_view{,_down}.sql` (lore.md 2.2: read-only sparse view include patterns; owner `internal::sparse`) |
| `2026070801`  | `worktree_isolation` | `2026070801_worktree_isolation{,_down}.sql` (lore.md 2.1: per-worktree HEAD/index/HEAD-reflog isolation — adds `worktree_id` to `reference` + `reflog`) |
| `2026070802`  | `agent_checkpoint_paging` | `2026070802_agent_checkpoint_paging{,_down}.sql` (AG-20: `agent_checkpoint(traces_commit)` probe index — deliberately NON-unique so legacy DBs with duplicate rows cannot brick the auto-upgrade; writer idempotency lives in code (probe-first + `ON CONFLICT(checkpoint_id) DO NOTHING`) — plus keyset pagination indexes `agent_session(started_at DESC, session_id)` and `agent_checkpoint(created_at DESC, checkpoint_id)`) |
| `2026070803`  | `agent_audit_log` | `2026070803_agent_audit_log{,_down}.sql` (AG-24a: append-only raw checkpoint access/export audit log; rollback freezes writes without dropping retained audit evidence) |
| `2026071301`  | `agent_coverage_gate` | `2026071301_agent_coverage_gate{,_down}.sql` (M1: per-turn coverage claim and append-only revision gate) |
| `2026071401`  | `agent_export_job` | `2026071401_agent_export_job{,_down}.sql` (M3: fenced OpenCode export-bridge job state) |
| `2026071402`  | `agent_import_identity` | `2026071402_agent_import_identity{,_down}.sql` (M4: crash-recoverable import identity and progress) |
| `2026071403`  | `agent_import_tombstone` | `2026071403_agent_import_tombstone{,_down}.sql` (M4: local anti-resurrection tombstone) |
| `2026071404`  | `agent_tombstone_compat_barrier` | `2026071404_agent_tombstone_compat_barrier{,_down}.sql` (M4: old-writer compatibility triggers for already-released tombstones) |
| `2026071405`  | `agent_coverage_conflict` | `2026071405_agent_coverage_conflict{,_down}.sql` (M4: bounded complete-coverage conflict evidence) |
| `2026071406`  | `agent_subagent_content` | `2026071406_agent_subagent_content{,_down}.sql` (M5 immutable base: opaque child-source claims, append-only revisions, and boundary/content links; down refuses durable attribution or active reservations) |
| `2026071407`  | `agent_subagent_replication` | `2026071407_agent_subagent_replication{,_down}.sql` (M5 compatibility: adds monotonic source/cloud generations, incarnation/cloud-base state, checkpoint-prune fences, and boundary-delete unlinking to repositories that already applied the immutable 1406 base schema) |
| `2026071901`  | `sequencer_worktree_scope` | `2026071901_sequencer_worktree_scope{,_down}.sql` (plan-20260714 §C.4.2: `sequence_state` re-keyed to one row per worktree; down fails closed on linked rows) |
| `2026072101`  | `rebase_state_worktree_scope` | `2026072101_rebase_state_worktree_scope{,_down}.sql` (§C.4.2: `rebase_state` re-keyed per worktree, lazy DDL retired; down fails closed on linked rows) |
| `2026072201`  | `operation_worktree_scope` | `2026072201_operation_worktree_scope{,_down}.sql` (§C.9: per-worktree operation dedup scope column) |
| `2026072301`  | `bisect_state_worktree_scope` | `2026072301_bisect_state_worktree_scope{,_down}.sql` (§C.4.2: `bisect_state` re-keyed per worktree — newest row per scope wins — lazy DDL retired; down fails closed on linked rows) |
| `2026072302`  | `working_dirty_worktree_scope` | `2026072302_working_dirty_worktree_scope{,_down}.sql` (§C.4.1.1: `working_dirty` re-keyed to (worktree_id, path, kind), `working_dirty_meta` from the `id = 1` singleton to one freshness row per worktree; legacy rows cleared — rebuildable advisory state, each scope rescans; down fails closed on linked rows) |
| `2026072303`  | `layer_worktree_scope` | `2026072303_layer_worktree_scope{,_down}.sql` (§C.4.1.1: `layer` re-keyed to (worktree_id, name), `layer_path` to (worktree_id, path); ownership is NOT rebuildable — legacy global rows adopt to main only when no linked HEAD row exists, else the up migration fails closed (CHECK guard) pending explicit `layer unapply`/`remove`; down fails closed on linked rows) |
| `2026072304`  | `sparse_view_worktree_scope` | `2026072304_sparse_view_worktree_scope{,_down}.sql` (§C.4.1.1: `sparse_view` re-keyed to (worktree_id, ordinal) and the `sparse.enabled` config_kv key re-projected into the per-worktree `sparse_view_meta` table; legacy state adopts to main only when no linked HEAD row exists, else the up migration fails closed (CHECK guard) pending explicit `sparse-view clear`; down fails closed on linked rows and re-projects the main toggle back into config_kv) |
| `2026072401`  | `worktree_registry_v2` | `2026072401_worktree_registry_v2{,_down}.sql` (§C.7: capability marker table `worktree_registry_capability` — its presence makes pre-v2 binaries refuse the repository at connect time (future-schema fail-closed) before they can parse or recreate `worktrees.json`; the registry file itself moves to `{schema_version: 2, entries: [...]}` with per-entry persisted stable `worktree_id`, and the renamed top-level key makes a v1 parser fail closed as a second belt; down drops only the marker — W3-s1b lifecycle tables will add CHECK-guarded down refusal while v2-only state exists) |
| `2026072402`  | `worktree_lifecycle_journal` | `2026072402_worktree_lifecycle_journal{,_down}.sql` (§C.7 W3-s1b: `worktree_lifecycle` mirrors the registry's detached_from_registry/tombstone states into SQL for the down guard and doctor; `worktree_intent_journal` records add/move/remove/prune intents before any filesystem/registry mutation so `worktree repair` can roll a crash forward/back; down REFUSES (CHECK guard) while any lifecycle row, journal row, or linked-scope sequencer/rebase/bisect state exists — v2 lifecycle must never fold into a v1 active entry; live workspace leases block via 2026072501's own down, which deeper rollbacks pass through first) |
| `2026072403`  | `worktree_migrate_intent` | `2026072403_worktree_migrate_intent{,_down}.sql` (§C.6 W3-s3: RENAME-rebuild of `worktree_intent_journal` admitting the 'migrate' op plus a `stage` column for its state machine; down refuses while any migrate intent exists, then restores the narrower shape) |
| `2026072501`  | `workspace_record` | `2026072501_workspace_record{,_down}.sql` (§C.8 W4-s1: the unified Agent workspace association + lease record covering linked worktrees, task copy/FUSE worktrees, and future remote workspaces. Two PARTIAL unique indexes are the arbiters the service relies on — `idx_workspace_linked_live` gives a linked worktree at most one live record per `(repo_id, worktree_id)`, `idx_workspace_active_path` gives a canonical directory at most one live claim per repository — both scoped to the live states `provisioning`/`active`/`releasing`, so `released`/`orphaned` rows free the identity while staying diagnosable. Leases are owner + monotonic `lease_fence` conditional writes; down REFUSES (CHECK guard) while any NON-terminal row (`provisioning`/`active`/`releasing`/`orphaned`) exists — dropping the table would orphan live leases and lose the scavenger's recovery state — and every deeper rollback passes through this guard first) |
| `2026072502` | `workspace_paging_index` | `2026072502_workspace_paging_index{,_down}.sql` |
| `2026072901` | `head_scope_unique` | `2026072901_head_scope_unique{,_down}.sql` |
| `2026072902` | `operation_scope_provenance` | `2026072902_operation_scope_provenance{,_down}.sql` |
| `2026073001` | `operation_args_digest_canonical` | `2026073001_operation_args_digest_canonical{,_down}.sql` |
| `2026073002` | `operation_dedup_index` | `2026073002_operation_dedup_index{,_down}.sql` |
| `2026073003` | `operation_boundary_claim` | `2026073003_operation_boundary_claim{,_down}.sql` |
| `2026073004` | `operation_scope_kind` | `2026073004_operation_scope_kind{,_down}.sql` |
| `2026073005` | `worktree_registry_v3_capability` | `2026073005_worktree_registry_v3_capability{,_down}.sql` |
| `2026073101` | `stash_generation_fence` | `2026073101_stash_generation_fence{,_down}.sql` |
| `2026080401`  | `agent_capture_workspace_scope` | `2026080401_agent_capture_workspace_scope{,_down}.sql` (plan-20260714 W4: marks existing capture/export/import rows `legacy_unknown`; new scoped rows bind repository, worktree, optional live workspace fence, and provider-id collision checks. Explicit doctor adoption is append-only audited; down refuses scoped rows or audit history.) |
| `2026080402`  | `agent_usage_runtime_attribution` | `2026080402_agent_usage_runtime_attribution{,_down}.sql` (plan-20260715 W2-12: durable repository, turn, and replay-event attribution for runtime usage.) |
| `2026080403`  | `agent_usage_event_session_scope` | `2026080403_agent_usage_event_session_scope{,_down}.sql` (W2-12 follow-up: replay event IDs are unique within the durable session, permitting the same browser command ID in independent sessions.) |
| `2026081301`  | `approved_permission_provenance` | `2026081301_approved_permission_provenance{,_down}.sql` (plan-20260715 W4-07: Always-approval provenance columns; empty backfill; `project_id` not rewritten; down fail-closed with provenance or linked HEAD evidence.) |
| `2026081801`  | `agent_bridge_capture` | `2026081801_agent_bridge_capture{,_down}.sql` (plan-20260818 LB-02: DeepSeek Harness bridge durable projection — `agent_bridge_session/event/operation/checkpoint/link`; source fixed to `deepseek-harness`, 256 KiB event payload CHECK, `(bridge_session_id,event_seq)` and `operation_id` idempotency; forward-only down that freezes while any bridge row exists and never deletes acked events/evidence.) |
| `2026082401`  | `agent_bridge_link_relations` | `2026082401_agent_bridge_link_relations{,_down}.sql` (plan-20260818 LB-04/LB-05 VCS wiring: `agent_bridge_link` becomes a real relation graph — uniqueness moves to the full edge `(source_type,source_id,target_type,target_id)` so one result can carry its operation, workspace, parent-session and evidence associations, and `source_type` gains the mutation result kinds `commit`/`restore`/`review`; every existing edge is copied verbatim; forward-only down that freezes while any link row exists.) |
| `2026090101` | `operation_v2` | `2026090101_operation_v2.sql` (OL-02..04: the Rust runner validates and copies v1 operation history into five `legacy_*` tables before creating the v2 operation schema; forward-only, registered with `down: None`.) |
| `2026090601` | `legacy_config_table` | `2026090601_legacy_config_table{,_down}.sql` (#472: idempotently restores the bootstrap-owned `config` table when missing; down is a no-op that preserves the table and all existing rows while the runner removes only this migration's receipt.) |
| `2026090801` | `operation_v2_branch_convergence` | `2026090801_operation_v2_branch_convergence.sql` (forward-only compatibility barrier for the independently shipped 0101/0601 branches; targeted missing-0101 catch-up and receipt/schema verification run in Rust under the existing writer transaction; `down: None`.) |
| `2026090802` | `change_ai_link` | `2026090802_change_ai_link.sql` (CH-04: adds the AI-operation Change ID projection and its repository-scoped lookup indexes after operation-v2 branch convergence; forward-only.) |
| `2026090803` | `change_identity_prefix_index_repair` | `2026090803_change_identity_prefix_index_repair.sql` (CH-02 compatibility repair: adds the repository-scoped Change ID prefix index for databases that already recorded 0802 before that index was shipped; forward-only.) |
| `2026091801` | `operation_v1_retirement` | `2026091801_operation_v1_retirement.sql` (OL-15 forward-only retirement of the isolated legacy operation namespace after the v2 runtime cutover.) |
| `2026091802` | `operation_v2_dedup_index` | `2026091802_operation_v2_dedup_index.sql` (OL-15 follow-up repair for the v2 five-second duplicate-operation lookup.) |
| `2026092701` | `ai_task_run_base_commit_ref` | `2026090701_ai_task_run_base_commit_ref{,_down}.sql` (B3-16: additive nullable `base_commit_ref` on `ai_index_task_run`; the SQL filename keeps the #456-era `2026090701` while the registered version is `2026092701`, which must sit above the then-current tip `2026091901` so `run_pending` replays it.) |
| `2026092901` | `memory_core` | `2026092901_memory_core{,_down}.sql` (plan-20260926 DM-01 / migration A: zero-authority, rebuildable Episode projection schema — `memory_episode`, `memory_episode_evidence`, `memory_projection_state`; forward-only per ADR-DM-13; the `_down.sql` is a controlled test/ops tool, not the published rollback path.) |
| `2026092902` | `memory_path_search` | `2026092902_memory_path_search{,_down}.sql` (plan-20260926 DM-10 / migration B: zero-authority, rebuildable path + search-document projection schema — `memory_episode_path` and `memory_episode_search_doc`; forward-only per ADR-DM-13; the `_down.sql` is a controlled test/ops tool, not the published rollback path.) |
| `2026101901` | `agent_kind_grok` | `2026101901_agent_kind_grok{,_down}.sql` (GK-01: Repository `agent_session.agent_kind` CHECK gains `grok`. The runner rebuilds the table on a dedicated connection; down refuses while any `grok` row exists and keeps those rows.) |
| `2026101902` | `worktree_layout_capability` | `2026101902_worktree_layout_capability.sql` (WD-02G: Repository-only capability marker `worktree_registry_capability.version = 4` for named registry v4 and task manifest/state v2. Older binaries reject the future Repository receipt before cleanup or mutation. No directory migration, registry backfill, task transformation, or configuration database change. Forward-only: `down: None` prevents reopening the old-writer cleanup hole.) |
| `2026102201` | `agent_session_commit` | `2026102201_agent_session_commit.sql` (CX-11: Repository-only session–commit link keyed by session, explicit SHA-1/SHA-256/BLAKE3 algorithm and canonical OID. FK cascades local session erase; no automatic writer is enabled by this migration. Forward-only: `down: None` preserves associations and the old-reader receipt barrier.) |
| `2026103001` | `agent_kind_hermes` | `2026103001_agent_kind_hermes{,_down}.sql` (HM-01: Repository `agent_session.agent_kind` CHECK gains `hermes` and keeps the previous eight kinds, including `grok` and `opencode`. `pi` stays out. The runner rebuilds the table on a dedicated connection; down refuses while any `hermes` row exists and keeps those rows. Capture, hook install, and launch stay disabled.) |
| `2026103101` | `agent_kind_pi` | `2026103101_agent_kind_pi{,_down}.sql` (PI-01: Repository `agent_session.agent_kind` CHECK gains `pi` and keeps the previous nine kinds, including `grok`, `opencode`, and `hermes`. The runner rebuilds the table on a dedicated connection; down refuses while any `pi` row exists and keeps those rows. Discovery, capture, hook install, and launch stay disabled; `cloud sync` keeps refusing `pi`.) |
| `2026111702` | `symbolic_ref` | `2026111702_symbolic_ref{,_down}.sql` (PM-01 / GC-13: creates the Repository-only `symbolic_ref(name TEXT PRIMARY KEY, target TEXT NOT NULL)` table for `refs/heads/<branch>` symbolic references (`HEAD` and `refs/remotes/<remote>/HEAD` stay in the `reference` table as `Head` rows) and installs four `RAISE(ABORT)` triggers that make a local entity branch row and its symbolic row mutually exclusive — on `reference` INSERT and any-column UPDATE, and on `symbolic_ref` INSERT and UPDATE. Down drops the four triggers and the table.) |
| `2026120101` | `symbolic_reference` | `2026120101_symbolic_reference{,_down}.sql` (SY-01 / GC-13: Repository-only `symbolic_reference` table.) |
| `2026120102` | `namespace_reference` | `2026120102_namespace_reference.sql` (I1048-05 / GC-13: Repository-only forward-only `namespace_reference` table keyed uniquely by `(namespace, refname)`.) |
| `2026120201` | `agent_mcp_store` | `2026120201_agent_mcp_store{,_down}.sql` (plan-20261019 MC-03 / GC-13: Repository-only MCP durable store — creates `agent_mcp_session` (`source CHECK = 'mcp'`), `agent_mcp_operation`, `agent_mcp_checkpoint`, `agent_mcp_link` (2026082401 relation-graph shape), `agent_mcp_intent` (256 KiB UTF-8 byte CHECKs on `request_json`/`result_json`), `agent_mcp_lease`, and single-row `agent_mcp_usage`, with no event table and zero changes to `agent_bridge_*`. Forward-only guarded down refuses while any `agent_mcp_*` row exists and drops all seven tables only when empty.) |
| `2026120301` | `symbolic_reference_canonical` | `2026120301_symbolic_reference_canonical{,_down}.sql` (issues/556 SY-09 / GC-13 / ADR-SY-01: Repository-only fail-closed preflight and normalization of unambiguous legacy full-name `Branch` rows, partial unique index `idx_reference_remote_head_unique` for remote `Head` rows, and `canonical_reference` view unifying `reference` and `symbolic_reference`. Guarded down refuses while any `symbolic_reference` row exists.) |
| `2026120302` | `symbolic_reference_triggers` | `2026120302_symbolic_reference_triggers{,_down}.sql` (issues/556 SY-14 / GC-13 / ADR-SY-01: Repository-only `AFTER INSERT`/`AFTER UPDATE` cross-table occupancy, `/` parent/child hierarchy, and non-canonical `Branch` write triggers on `reference` and `symbolic_reference`, plus supporting partial B-tree indexes so conflict probes execute via index seeks with literal `_`/`%` matching. Guarded down refuses while any `symbolic_reference` row exists.) |

All registered migrations are loaded via `include_str!`. New migrations must
follow the same pattern — inline SQL strings in `builtin_migrations()` are no
longer accepted.

## September branch convergence and downgrade boundary

A database from the #472 branch can have `MAX(schema_versions.version) =
2026090601` without an `operation_v2` receipt for `2026090101`. Merely registering
0101 below that maximum does not make it pending. The higher 0801 barrier closes
this known branch-history hole without changing either original migration:

- If 0101 is absent, the barrier requires the complete v1 operation-table
  shapes and rejects pre-existing v2, legacy-copy, or staging mixtures. It
  invokes the original operation-v2 copy path, verifies the resulting schema,
  and inserts the original `2026090101` / `operation_v2` receipt.
- If 0101 is present, its name must be exactly `operation_v2`. The barrier
  verifies all eight v2 and five legacy tables, including required column,
  primary-key, index, and trigger identities. It does not recopy existing rows.

The 0801 claim, any copy/drop work, validation, and new 0101 receipt share one
claim-first writer transaction. Failure rolls them back together; existing
receipt names/timestamps and configuration rows are not rewritten. This is not
a general missing-migration replay or an adoption path for unreceipted v2
schemas. Run it through the migration runner: the 0801 SQL file alone is only
the marker payload, not the catch-up implementation.

Before the first schema-managed open with the newer binary, stop all repository
writers and take a consistent, restorable pre-upgrade backup of the repository,
including its database and object storage. Both 0101 and 0801 are forward-only;
rollback through either is refused. In particular, 0801 keeps the schema maximum
above 0601 so older binaries reject the upgraded database as a future schema.
Do not delete receipts to bypass that fence. To return to an older binary,
restore the consistent pre-upgrade backup instead; retained `legacy_*` rows are
not a down migration.

## `include_str!` example

```rust
Migration {
    version: 2026050303,
    name: "agent_capture",
    up: include_str!("../../../sql/migrations/2026050303_agent_capture.sql"),
    down: Some(include_str!(
        "../../../sql/migrations/2026050303_agent_capture_down.sql"
    )),
}
```

The relative path is resolved by `rustc` from the source file containing
`include_str!`. From `src/internal/db/migration.rs`, three `..` segments
escape `src/internal/db/`, then `sql/migrations/<file>.sql` descends into
this directory.
