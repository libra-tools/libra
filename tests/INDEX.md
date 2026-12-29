# tests/ INDEX

> One-line index of every integration test target in `tests/`.
> Format: `target | wave | one-line purpose | relevant src paths`
>
> - `target` is the `[[test]]` name in `Cargo.toml`, which also declares the entry path.
> - `wave` references `docs/development/integration/integration-test-plan.md §4`.
> - Use `<target>::<libtest test path>` for specific cases. Include any module
>   prefixes in the test path (see §9.1 of the plan).
>
> Rows marked `TODO` need an owner pass; do not delete them — the file is the
> contract that AI reviewers reason against.

---

OG-08 final-C audit (2026-10-18): existing Cargo targets remain unchanged.
OpenCode installed-exporter, hook-to-Session and account/model acceptance,
including controlled fake-exporter Session cases, stays explicitly ignored or
feature/operator gated and is run manually on macOS; it is not CI integration.
Pure parser, codec, cryptographic, sandbox-unit and static contract checks remain
eligible for CI. Historical native registration targets describe compatibility
checks only; their existence grants neither native provenance nor a new model run.


## Wave 1 — command layer & compat

| target | wave | one-line purpose | relevant src |
|---|---|---|---|
| `operation_suite` | 1 | WSM-05 aggregated operation-log integration suite (`tests/operation_suite/{schema_v2,dag,command_coverage,restore_faults,op_undo_redo,restore_multi_worktree}.rs`): OL-02 fresh/legacy schema convergence, OL-04 v2 op/journal/CAS persistence, OL-08 mutation census and fail-closed command classification, OL-10 restore receipt/facet/fault contracts, OL-11 append-only undo/redo/revert and recovery contracts, and OL-13 multi-worktree sibling head retention and reconcile | `crates/libra-core/src/internal/db/migration.rs`, `sql/migrations/2026090101_operation_v2.sql`, `crates/libra-core/src/internal/operation/{store,middleware,restore,doctor,undo,reconcile}.rs`, `crates/libra-core/src/internal/head.rs`, `src/command/op.rs`, `src/cli.rs` |
| `command_test` | 1 | `agent_push_test::snapshot_roundtrip` checks snapshot reuse locally or against an isolated loopback Mega2 remote, and `agent_checkpoint_export_test::snapshot_compat_export_shared_parts` checks archived transcript export and pruning. plan-20261015 Mega2 traces: `agent_push_test::mega2_scoped_push_contract` / `mega2_receipt_recovery_matrix` (local stops, loopback receive-pack receipt recovery), `mega2_traces_cli_test::explicit_fetch_scope_and_local_invariants` (loopback smart-HTTP Git fetch), and ignored real-fixture selectors in `mega2_traces_live_test` that seed checkpoints, push over HTTP/SSH and fetch into a fresh ODB, failing closed without `LIBRA_TRACES_LIVE_*`; OG-13 actual `agent_checkpoint_export_test` legacy default/raw, refusal and provider-binding E2E; CX-23/27 `commit_test::agent_trailer_` opt-in/session-link and durable journal fault/ref/DAO local-only case (`test-live-agent` + `--ignored`); Top-level dispatcher covering most `libra <subcmd>` integration paths, including W4 `worktree doctor` read-only/schema, confirmed legacy-capture adoption, W5-08 `graph_machine_survives_tui_removal` breaking guard (interactive graph entry refused with a migration hint; `--json`/`--machine` wire intact), and plan-20260926 DM-03/DM-11 `libra memory` read-only surface (registration placeholder subcommands run read-only with no operation row; DM-11 `status`/`list`/`show`/`rebuild` behavior, frozen `--json` status envelope, ADR-DM-10 stale fail-closed `LBR-MEMORY-001` and missing-episode `LBR-MEMORY-002`) | `src/command/`, `src/cli.rs`, `src/internal/head.rs`, `src/internal/operation/{restore,doctor}.rs`, `src/command/op.rs`, `src/command/memory.rs`, `crates/libra-ai/src/commit_journal.rs`, `crates/libra-ai/src/memory/{reader,derive_commit,projection}.rs`, `tests/command/{commit_test,worktree_doctor_test,memory_test,gc_test}.rs` |
| `storage_core_suite` | 1 | Cloud, Storage, DB, Snapshot, Worktree, and Vault integration coverage consolidated from 10 targets | `crates/libra-cloud/`, `crates/libra-core/`, `src/internal/{db,workspace,operation}.rs`, `src/utils/client_storage.rs`, `tests/db_migration/` |
| `agent_ai_suite` | 1 | `agent_doctor_repair_test::snapshot_doctor_repairs_shared_transcript_parts_once` verifies index repair for repeated transcript objects. Agent, AI, Capture, Review, and Sandbox integration coverage consolidated from 46 targets | `crates/libra-ai/`, `src/internal/ai/`, `src/command/agent/`, `tests/agent_bridge_suite/`, `tests/harness/agent_local_capture.rs`, `tests/helpers/reasoning_artifact.rs` |
| `misc_core_suite` | 1 | Core CLI compatibility, change genealogy, local transport, redaction, pack verification, and Windows regression coverage consolidated from 16 targets | `src/command/`, `crates/libra-core/`, `crates/libra-protocol/`, `crates/libra-ai/` |
| `compat_suite` | 1 | Consolidated suite for 78 cross-command compatibility regressions from `tests/compat/` (surface contracts, production guards, and Git parity gates) | `tests/compat/`, `tests/compat-ledger/`, `src/`, `crates/` |
| `agent_checkpoint_span_test` | 1 | Isolated `agent.checkpoint.write` span field and transcript-redaction assertions | `crates/libra-ai/src/capture/live_checkpoint.rs` |
| `agent_clean_span_test` | 1 | Isolated `agent.clean.prune` span field and path-redaction assertions | `crates/libra-ai/src/history.rs`, `src/command/agent/clean.rs` |
| `agent_hook_span_test` | 1 | Isolated `agent.hook.ingest` and `agent.redaction.apply` span assertions | `crates/libra-ai/src/capture/`, `crates/libra-ai/src/hooks/` |
| `agent_investigate_span_test` | 1 | Isolated `agent.investigate.run` span and investigator-output redaction assertions | `crates/libra-ai/src/investigate/runner.rs` |
| `agent_review_span_test` | 1 | Isolated `agent.review.run` span and reviewer-output redaction assertions | `crates/libra-ai/src/review/runner.rs` |
| `agent_rpc_span_test` | 1 | Isolated `agent.rpc.invoke` and `agent.rpc.discover` tracing assertions | `crates/libra-ai/src/observed_agents/rpc.rs` |
| `managed_cloud_delete` | 1 | Isolated Managed Cloud delete, confirmation, retry and refusal flows | `crates/libra-cloud/src/managed_delete.rs`, `tests/helpers/managed_storage_https_server.rs` |
| `managed_cloud_restore` | 1 | Isolated Managed Cloud restore, resume, integrity and activation flows | `crates/libra-cloud/src/managed_restore.rs`, `tests/helpers/managed_storage_https_server.rs` |
| `managed_cloud_snapshot` | 1 | Isolated Managed Cloud snapshot capture, manifest and staging cleanup | `crates/libra-cloud/src/managed_snapshot.rs`, `src/cli.rs` |
| `managed_cloud_sync` | 1 | Isolated Managed Cloud HTTPS sync, chunk reuse, polling, recovery and refusal flows | `crates/libra-cloud/src/managed_sync.rs`, `tests/helpers/managed_storage_https_server.rs` |
| `compat_matrix_alignment` | 1 | Guards public docs/release matrices vs. real CLI/API surfaces, including `w203_revision_receipt_and_network_boundary_stay_aligned` for W2-03 digest-only receipts, the shared linear receipt index, permanent retry closure, typed revision errors, Phase 1 scanner/session-writer leases, and the Network-Allow 409 boundary | `COMPATIBILITY.md`, `CHANGELOG.md`, `docs/commands/code.md`, `docs/commands/zh-CN/code.md`, `docs/error-codes.md`, `docs/development/{commands/_compatibility,tracing/code,plan/plan-20260715}.md`, `crates/libra-ai/src/session/jsonl.rs` |
| `media_fastcdc_test` | 1 / manual interop | Feature-gated chunk/cache/verify/probe + FL-05 C-06 local effect matrix (`effect-budgets.json`); ignored `monoengine_fastcdc_http_interop` (MF-05 ready-file) and `p05_real_2gib_local_chunk_and_range_bound` | `src/utils/media/`, `crates/libra-protocol/src/lfs_client.rs` |
| `agent_bridge_span_test` | 1 | plan-20260818 LB-03 per-request tracing span (GC-LB-10): `agent.bridge.request` carries method/id/repository scope, never the raw payload (GC-LB-08); span is emitted and closed on both success and error paths (standalone binary for global tracing subscriber isolation) | `src/command/agent/bridge.rs` |
| `agent_mcp_suite` | 1 | WSM-05 aggregated `agent_mcp` integration suite (`tests/agent_mcp_suite/{stdio,conformance,envelope,limits,exec,rate,status,diff,write_session,write_quota,checkpoint_read,commit,workspace_read,workspace_lease,trace,trace_checkpoint,http,http_admission,modern}_test.rs` + `tests/fixtures/mcp/schema-2026-07-28.json` + `tests/tools/doc_section_check.py`): plan-20261019 MC-01..MC-43 complete (40/40 coding cards closed) covering legacy stdio handshake/framing & `outputSchema` conformance, MC-16 redaction/control-scrubbing envelope (`LBR-AGENT-034`), MC-19 256 KiB / 30 s read-deadline limits (`LBR-AGENT-028`/`036`), MC-29 bounded 4-worker execution, MC-21 rate limiting (`LBR-AGENT-029`), MC-02/25/26 `libra_status`, MC-05/27/30/34 `libra_diff` & post-`finalize` re-measurement, MC-06 `--allow-write` recoverable write sessions/locks/reconciliation/`write_quota` (`LBR-AGENT-035`), MC-07 `libra_checkpoint_{list,show,diff}`, MC-08 fenced `libra_commit`, MC-10/40/11/38/41 `libra_workspace_{list,show,claim,renew,release}`, MC-12/20 `libra_trace_{session,checkpoint}_{list,show}`, MC-13/17 Unix loopback Streamable HTTP (`0600` two-phase token publish/rotate, DNS-rebinding Host/Origin, 16-read + 64-queue `503 Retry-After: 1` admission, write serialization), and MC-14 modern `2026-07-28` MCP era (`server/discover`, `ConnectionEpoch`, stateless HTTP routing) | `src/command/agent/{mcp,workspace,session,checkpoint,bridge_adapter}.rs`, `crates/libra-ai/src/mcp_server/{mod,protocol,stdio,http,modern,rate,lock,session,output,exec}.rs`, `crates/libra-ai/src/mcp_server/tools/{mod,repo,checkpoint,commit,workspace,trace}.rs`, `tests/fixtures/mcp/`, `tests/tools/doc_section_check.py` |
| `agent_mcp_span_test` | 1 | plan-20261019 MC-22 `agent.mcp.request` span records only sanitized method, id hash, repository id, and registered tool name (standalone binary for global tracing subscriber isolation) | `crates/libra-ai/src/mcp_server/protocol.rs`, `crates/libra-ai/src/mcp_server/stdio.rs` |
| `agent_native_origin_test` | 7 | NPR-09/10 real macOS arm64 private-artifact registration and issuer lifecycle (feature `test-live-agent`); sixteen exact CLI gates require explicit LIBRA_NATIVE_TEST_PRODUCER/BUN/SOURCE/RECIPE paths, fail on missing inputs, verify actual challenge without model access; synthetic runner/storage mechanics live in library unit tests and confer no native-field authority | `src/command/agent/rpc.rs`, `crates/libra-ai/src/observed_agents/native_origin/{attest,registry}.rs`, `crates/libra-ai/src/observed_agents/trust.rs` |
| `agent_live_gate_test` | 3 | plan-20260713 live agent gate (feature `test-live-agent` + env `LIBRA_RUN_LIVE_AGENT_GATE=1`): real by-id lookups against ~/.claude and ~/.codex, real Required-bwrap OpenCode export, fail-closed M4 three-provider historical import, M5 real Claude subagent-file content/replay/unresolved attribution plus real Codex native boundary evidence, and M6 real capture graph JSON/privacy/non-TTY/zero-write validation; ordinary non-gated runs may skip, but gated provider absence fails | `crates/libra-ai/src/{agent_import,subagent_content}.rs`, `crates/libra-ai/src/observed_agents/{builtin,opencode_export.rs}`, `src/command/agent/{import,graph}.rs` |
| `compat_ledger_schema` | 24 | plan-20260729 CT2-01: the compatibility evidence ledger's structural contract — ADR-CT-03's closed field set, tier recomputed from `COMPATIBILITY.md` rather than self-reported, resolvable `surface_evidence` that must mention both command and surface, the `direct` threshold, `declined`/`blocked` obligations, and 17 named rejection fixtures; an empty tree passes | `tests/compat-ledger/**`, `COMPATIBILITY.md`, `docs/development/commands/_compatibility.md` |
| `compat_version_surface_sync` | 1 | plan-20260714 PD-00/PD-10 + plan-20260920 RC-36 (and the post-plan `web/` removal) release-surface guard: `Cargo.toml`, `install.sh` `DEFAULT_VERSION`, and `install.ps1` `$DefaultVersion` all carry the same version; both installer values keep their `v` prefix | `Cargo.toml`, `install.sh`, `install.ps1` |
| `diff_bounded_alloc_test` | 1 | Bounded MCP diff peak heap allocation tests (`MC-37` AC-7/AC-8) with dedicated counting `#[global_allocator]` | `src/command/diff.rs`, `src/command/diff/compare.rs` |
| `zeroize_buffers_test` | 1 | plan-20260921 GC-VG-01 / VG-03 G8: a scanning global allocator proves the imported GPG passphrase never survives in a freed heap block while the real CLI runs in-process; a calibration test fails if the detector is blind | `src/command/config.rs`, `src/internal/vault.rs` |

| `windows_file_primitives_test` | 1 | Windows file-primitive regressions: read-only replace/unlink and loose-object immutability, locked-switch HEAD/index/worktree rollback, `reset --hard` atomic no-replace rename, durable pack/bitmap publication and Windows dir fsync, `--sync-data switch --orphan`, SQLite-handle teardown during `clone --separate-git-dir`, and `maintenance start` without HOME polluting the worktree | `crates/libra-core/src/utils/{atomic_stream,atomic_write,beneath,windows_fs,storage/local}.rs`, `crates/libra-core/src/internal/{worktree_io/recovery,pack_writer,pack_bitmap,db,config/global_migration}.rs`, `src/command/{switch,clone,init,gc,repack,clean,restore,merge,maintenance}.rs` |

## Wave 2 — Code UI & local automation

RC-23/RC-30 removed the `libra code` Web harness, its deterministic
hidden-provider test feature and the Code UI scenario targets (plan-20260920). The remaining Wave 2
targets guard the removed public surface, the local agent capture, and the KEEP
automation / session / safety contract suites:

| target | wave | one-line purpose | relevant src |
|---|---|---|---|

The W2-03 session-journal anchors remain in
`crates/libra-ai/src/session/jsonl.rs`; the Code-UI-only anchors were removed
with the retired Web implementation (RC-23).

## Wave 3 — network (test-network)

| target | wave | one-line purpose | relevant src |
|---|---|---|---|
| `network_remotes_test` | 3 | Real-network smoke tests against GitHub | `crates/libra-protocol/src/`, `crates/libra-protocol/src/git_protocol.rs` |
| `protocol_timeout_recovery` | 3 | git:// connect/idle timeout recovery via a local hung/refused listener (self-contained) | `crates/libra-protocol/src/git_client.rs` |
| `protocol_capability_negotiation` | 3 | Fetch capability and shallow advertisement parsing, plus Git-daemon shallow-source clone and fetch regressions  (feature `test-network`; CI network job currently runs only `network_remotes_test`, so this target is not executed in CI)| `crates/libra-protocol/src/lib.rs`, `src/command/fetch.rs` |

## Wave 1F — Feature-gated deterministic (compile-time feature, no secrets)

The ignored Linux old-reader oracle additionally requires the attested v0.22.16
binary path in `LIBRA_TEST_OLD_BINARY`, its pinned digest in
`LIBRA_TEST_OLD_BINARY_SHA256`, and `LIBRA_ENABLE_OLD_READER_ORACLE=1`.

Deterministic L1 targets excluded from a bare `cargo test --all` only because
they require a compile-time feature (not a runtime secret). CI runs them in
dedicated feature-on steps.

| target | wave | one-line purpose | relevant src |
|---|---|---|---|
| `upgrade_auto_test` | 1 | plan-20260714 §A.11 auto-upgrade end-to-end: signature+decision chain, anti-rollback/revocation replay, real-binary `__upgrade-probe` self-check, install/rollback transaction, detached `__upgrade-background` worker silence (`--features test-upgrade`) | `src/internal/upgrade/`, `src/command/upgrade.rs` |
| `old_reader_oracle_test` | 1 | Opt-in hash-pinned Linux v0.22.16 refuses Global/System barriers and the repaired actual v0.22.19 producer fixture before writes; new-reader succeeds (`--features test-upgrade`, ignored; repair requires `LIBRA_TEST_PRODUCER_BINARY`); `SY-01`/`SY-09`/`SY-14` `symbolic_reference_old_binary_refuses_{empty,nonempty}_migration_without_writes` & `sy09_*`/`sy14_*` old-reader refusal without writes | `src/internal/db.rs`, `src/internal/db/schema.rs`, `src/command/config.rs`, `src/command/config/repair.rs` |
| `upgrade_publish_contract_test` | 1 | plan-20260714 §A.9/§A.11 manifest/publish contract: matrix coverage, URL binding, size bounds, renew preserves pause/revocations; plan-20260821 A1-06 Backend B1-02 transition contract vectors (cross-implementation verify, anti-vv placeholder) (`--features test-upgrade`) | `src/internal/upgrade/manifest.rs`, `tests/data/up01-transition-vectors-v1.json` |

| `auth_keyring_backend` | 1F | keyring-backend lifecycle over the in-process mock store (`keyring`) | `src/utils/client_storage.rs` |
| `otlp_telemetry` | 1F | OTLP wire test with a mock exporter (`otlp`) | `src/utils/telemetry.rs` |
| `storage_concurrency_stress_test` | 1F | plan-20261121 RB-12 multi-process 32-producer dual-lane queue + concurrent RedbGitStore/RedbCaptureStore MVCC stress, dual-feature migration roundtrip, and pre-unlock `libra-migrate` binary gate (`storage-redb`, `storage-sqlite`) | `src/storage/`, `src/bin/libra_migrate.rs` |
## Wave 4 — Live AI (test-live-ai / DEEPSEEK_API_KEY)

| target | wave | one-line purpose | relevant src |
|---|---|---|---|

## Wave 5 — Live Cloud (test-live-cloud / D1+R2)

| target | wave | one-line purpose | relevant src |
|---|---|---|---|
| `cloud_storage_backup_test` | 5 | D1/R2 backup + restore round-trip, no-skip live gate and local preflight | `crates/libra-cloud/src/lib.rs`, `src/utils/d1_client.rs`, `src/utils/client_storage.rs` |

## Wave 6 — Performance smoke (LIBRA_RUN_PERF=1)

| target | wave | one-line purpose | relevant src |
|---|---|---|---|

---

## Wave 7 — Local agent capture smoke (LIBRA_RUN_LOCAL_AGENTS=1)

| target | wave | one-line purpose | relevant src |
|---|---|---|---|
| `agent_opencode_bridge_test` | 7 | Operator-local OpenCode Session/Checkpoint gates with a controlled exporter; `test-live-agent` and explicit `--ignored` are required. macOS Required Seatbelt gates cover live v2, import/live canonical parity, zero-content-write export failure and candidate live/import partial/no-plaintext isolation; a missing prerequisite fails the manual gate. Linux trusted-bwrap content cases remain user-later acceptance and any skipped case is UNRUN. No Session integration runs in CI; pure exporter sandbox units remain. | `crates/libra-ai/src/observed_agents/opencode_export.rs`, `crates/libra-ai/src/export_job.rs`, `crates/libra-ai/src/capture/live_checkpoint.rs`, `crates/libra-ai/src/sandbox/` |
| `codex_capture_local_test` | 7 | CX-26 paired local codex_child_usage_currency_ checks same-read-snapshot claim/revision/digest/link/incarnation revalidation, current-thread nested import, stale/forged/missing companions, unknown optionals and checked overflow; live/import attribution checks exhaustive same-root descendants, namespace role-chain proofs, immutable replay and independent writer-failure progress; capped or unprovable sources remain partial. Actual compiled helper split-URI retention or explicit incomplete usage, with the same physical JSONL boundaries; CX-26 operator-local usage attribution controls for full parent/child snapshots, unknown child usage with readable thinking and first-import durability; paired feature+ignored --lib codex_child_usage_ checks bounded whole-thread exact response snapshots, cumulative coverage, conflicting/foreign identities and deadline/input/line limits (capture integration remains in progress); CX-09 actual CLI busy-owner terminal retry/expired takeover with old and new body export, effective Unix permission denial/restoration import, 17-child source budget capped at 16 with partial parent settlement, legacy-label live metadata neutrality, unchanged public UUID-filename validation and supported historical child data retention, late exact-turn boundary replay, nested root/parent identity and archive-move dedup, invalid root/cwd/outside candidates with valid sibling retention, live/import/default-export/partial import, legacy-root compatibility and complete-zero-child controls, unavailable-to-empty-root settlement, live-to-doctor same-byte dedup and 16-header worker with 14 reserved-floor waits; paired feature+ignored `--lib codex_child_recover_` covers the shared stored recovery driver with original catalog action/revision floors, actual thinking blobs, bounded partial/zero-claim completion versus typed root unavailability, no re-arming a prepared gate on no-port/missing-root/busy paths, unavailable partial bodies retain Preparing and floors, live discovery error/exhausted-budget fallbacks stay unavailable without dispatch or private diagnostic leakage, independent Manual repair authority retained across child settlement, exact Claude wire compatibility, no provider selection for legacy/settled receipts, stale lifecycle refusal, active-owner floor retention/expired takeover, same-txn quarantine interleaving, bounded scoped queue admission through the 16th key with header preservation, and actual doctor pending/no-manual/no-attempt-charge mapping (registered Codex discovery with a shared UUID live-compatibility predicate; stored port has no added live-ID predicate; original public selector validation retained; full-card acceptance pending); CX-09 paired feature+ignored `--lib codex_stored_` covers zero-IO stored default, exact Import-current/Recovery-root request/cap forwarding through the killable executor, unchanged Claude wire, absent live hints retaining Parent selection, validation before spawn, partial import identity with no children, verified child thinking/opaque/unknown blob materialization, non-duplicating replay and actual busy-child partial identity without takeover (build the current CLI first); CX-09 paired feature+ignored `--lib codex_child_discovery_local_tests` covers the Root-owned legacy-live/stored/native dispatch contract (also matched by codex_child_hint_; count once), scoped pinned rollout discovery, metadata/duplicate/recheck IO charging, no-body foreign/root rejection, no-follow links, newest/spawn/direct priority under entry/byte caps, large native header, archive prefix/sticky conflict, malformed-tail preservation, absent explicit child, expired absolute work windows, producer reply reserve and legacy-helper echo refusal (registered Codex discovery); CX-09 paired feature+ignored `--lib codex_child_writer_` checks bound projection, actual stored child body/metadata, cross-capture rejection and CID-only non-association/replay; paired feature+ignored `--lib codex_child_association_` checks fresh live-only sealed proof, exact revision/epoch/claim binding, unresolved-only atomic link updates, synthetic boundary transaction rollback and new-start stale-turn refusal while preserving actual thinking blobs; paired feature+ignored `--lib codex_child_gate_` checks V1 bytes/V2 old-reader rejection, private bounds, four SQLite completion barriers, expiry, relational revision/digest/type/scope, atomic reserve/adoption/ParentOnly/rollback and fake non-settlement; paired feature+ignored `--lib codex_child_wait_error_` verifies typed pending/capacity through standard and non-source coordinator chains without matching display strings; paired feature+ignored `--lib codex_child_prepare_` checks the original action/revision preparation fence, monotonic/sorted floors, capacity before claim, pending/unchanged/expired-owner evidence, actual readable child blobs and stale final/cleanup refusal (current Root preparation/recovery integration; full-card acceptance pending); paired feature+ignored `--lib codex_child_maintenance_` drives actual ingress/pipeline under raw maintenance contention with an independent-thread watchdog (initial/replayed/terminal pending outcomes, release-before-deadline publication, original commit budget, partial boundary within a longer host window and bounded positive late replay), using the built CLI helper; paired feature+ignored `--lib codex_child_replay_` drives real ingress/pipeline/object/ref/catalog with scripted authorized discovery and the freshly built CLI helper (run `cargo build --features test-live-agent --bin libra` first), covering completed/pending boundary late content, growth/idempotence, superseded revisions and damaged-boundary retention; paired feature+ignored `--lib codex_child_parent_extraction_` excludes Codex child bytes/usage/status from the legacy parent aggregate and deadline omission counts while preserving Claude behavior; paired feature+ignored `--lib codex_child_content_local_tests` preserves child thinking/opaque/unknown bytes through bounded projection, accepts source-pinned response usage before Stop without rebinding child turns, checks root/thread/turn contradictions, task_started/turn_started invalidation until fresh context, and metadata-only/context-bearing partial cases (registered Codex discovery; full-card acceptance pending); CX-32 paired feature+ignored `--lib capture_maintenance_` exercises opt-in bounded shared lock acquisition against owned OS file locks (deadline/ticker, cancellation, release/reentrant depth, Unix replacement and two-thread count); never CI; CX-31 bounded transient original hook hints: feature+ignored `--lib codex_child_hint_` tests cover real lowering/Parts, recording discovery/default delegation, role/type/bounds and identity parity; operator-local CLI trace/storage canary keeps hints out of catalog, lifecycle/traces objects and diagnostics with registered Codex discovery; untrusted hints grant no source authority; CX-19 explicit full-history archived-source import, scoped paging/existing replay, linked worktrees, catalog pending/erased/legacy priority, consent/whole-backup refusal, SID/cwd/path rejection and no index-granted parent links; paired feature+ignored `--lib codex_index_full_scope_` checks real per-slot zero-read/positive-control, full-table numeric/text preflight, duplicate IDs, response/state/edge bounds, sidecars, pinned-root/source replacement and deadline/reaping; CX-22 opt-in closed-index doctor reconciliation, manifest size/empty/part-role checks, pending/quarantined/orphan ledger states, real SHA-256/BLAKE3 hook/import/export/replay and legacy short-OID residue through status/fsck/maintenance GC with private-helper explicit-format/legacy-wire/TLS-restore checks: same-snapshot erased/pending/scoped catalog, local ordinary source integrity, partial/unknown, stale/empty, scope-first pagination, no source fallback or mutations; paired feature+ignored `--lib codex_reconcile_` metadata/stream/type/budget, safe edge text, Display pins and low-fd scope checks; CX-08 managed rollout source to stored readable thinking/default export and pinned header scope; paired feature+ignored `--lib codex_index_` explicit closed DELETE/WAL backup, fixed migration/schema/row bounds, no-follow/sidecar/changed-source refusal, deadline/reaping and no-budget zero-read checks; Operator-local CX-07 stored-checkpoint summary: same-snapshot import facts after provider deletion, metadata-only live refusal, pending/unknown usage, immutable pre-summary upgrade replay/append, nullable legacy metadata and role corruption; paired feature+ignored `--lib codex_session_summary_` decoder/optional-helper/display-control boundaries, actual live extraction builder and metadata-only read-set/deadline; CX-03 fixed post-ingress observation journal, raw failure/host policy separation, read-only doctor/status window counts, owner-only no-follow files, lock contention and 10 MiB rotation; CX-17 read-only terminal/owner diagnostics, live-owner protection, revoked workspace refusal and idempotent repair; CX-02 terminal deadline, busy first write, stdin advisory boundary, host kill and native replay; paired feature+ignored `--lib codex_terminal_` slow-source, handoff and post-marker cancellation; CX-16 legacy/current checkpoint JSON show and default export, decoded credential scans, bounded partial views, raw audit and immutable traces/claims; CX-05 first-header-pinned turn grouping, scoped raw/completed input and unscoped-mirror exclusion, optional-context/terminal qualification, immutable V1 and explicit V2 replay; paired feature+ignored `--lib codex_turn_` bounds/empty-group/chronology checks; CX-14 wired analyzer/capability matrix, prefix-aware byte offsets and unknown-usage errors; CX-04 source-pinned rollout metadata (identity/occurrence mirrors, exact/cumulative usage, source-only prompt classification, completed patches, bounded partial results), CX-01 twelve-event installation/trust, bounded no-follow settings/journal, read-only five-state doctor diagnosis, interruption/nonterminal ingress and CX-15 Codex ordinary retention: synthetic parser/numeric/credential/partial cases and actual CLI import/store/default export, opaque-only supplement replay, immutable claims/ref rollback and recovery; feature `test-live-agent` plus explicit `--ignored` required for every case, never executed in CI; paired `--lib codex_summary_ -- --ignored` checks use the same feature for actual descriptor-helper/parent/store unavailable-carrier recovery, immutable prior checkpoints, exact-ID-budget replay and measured 16 MiB scans | `src/internal/maintenance_lock.rs`, `crates/libra-ai/src/{agent_import,coverage_gate,history,authorized_read,provider_index_io,checkpoint_reader,subagent_content}.rs`, `crates/libra-ai/src/observed_agents/{codex_index,transcript_source,live_capture,builtin/stable_promoted,codex_reasoning,codex_rollout,extract,coverage}.rs`, `src/command/agent/{import,doctor,checkpoint,session}.rs`, `crates/libra-ai/src/hooks/{lifecycle,intent,provider,runtime}.rs`, `crates/libra-ai/src/hooks/providers/codex/`, `crates/libra-ai/src/capture/{ingress,live_pipeline,live_checkpoint,state,catalog,summary,snapshot}.rs` |

---

## TODO — uncategorised (one-liner pass needed)

None. All currently known integration targets have a wave, purpose, and
relevant source entry above.

---

## Cross-repo static guards (unit tests in `src/`)

These unit tests live inside the root `libra` crate (`--lib`) rather than `tests/`,
so they are not integration `--test` targets, but they scan production source files
across the workspace and must run before pushing PRs that touch storage paths or CLI wiring:

- `libra --lib command::maintenance::tests::every_storage_rooted_file_is_a_classified_gc_source`:
  scans `src/` and `crates/` for `<storage>.join(...)` literals and fails if any new
  storage-rooted path is missing from `GC_OBJECT_FILE_SOURCE_INVENTORY` or `NOT_AN_OBJECT_SOURCE`.

---

## Maintenance

- Add a row for each standalone `[[test]]` target. Register suite members in
  their suite and update the suite row when coverage or path mappings change.
  Include nested test directories used by the affected-test runner in the
  relevant paths column.
- Renames must update both this index and the plan; `compat_matrix_alignment`
  will fail CI on dangling references.
- TODO rows are tracked as `BASELINE_GAP-INTEG-007` — the index pass.

RG-02 artifact format and budget gates run in the existing lib `history`/`traces` modules; release CPU gates remain ignored unless explicitly selected. No additional integration target is introduced.
