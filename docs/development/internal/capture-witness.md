# SQLite capture witness (SQR-104 and SQR-105)

This Unix example runs synthetic, isolated qualification copies. Use an
offline repository with rollback journaling and a single business writer.
Only builds with `test-bridge-hooks`, `LIBRA_TEST=1` and a launcher handle
contact the witness. Ordinary operations have no registrar dependency.

## Custodian procedure

Build with `cargo build --locked -p libra-core --no-default-features --features storage-sqlite --example capture_witness --message-format=json`.
Keep DIR outside the target and private to the effective user. Existing
directories must have no group or other access. The launcher creates a
private temporary home for the child and clears inherited environment
variables. The optional child file accepts KEY=VALUE lines. Only LANG,
LC_ALL, LIBRA_CONFIG_GLOBAL_DB, LIBRA_CONFIG_SYSTEM_DB,
LIBRA_STORAGE_BACKEND and LIBRA_NO_AUTO_MAINTENANCE pass through.

```text
capture_witness begin --request FILE --custodian DIR
capture_witness run --custodian DIR --id ID --operation OP --cwd BUSINESS_DIR [--child-env FILE] -- COMMAND...
capture_witness freeze --custodian DIR --id ID
capture_witness end --custodian DIR --id ID
capture_witness revoke --custodian DIR --id ID
```

Use the registration_id from begin. The required `--cwd DIR` must resolve
outside the ledger. Use an absolute executable and the exact argument
array bound to OP in the protected request. Example request for init

```json
{
  "contract": "capture-witness/request/v1",
  "synthetic": true,
  "approval_id": "synthetic-example",
  "owner": "fixture-owner",
  "operator": "fixture-writer",
  "custodian_name": "fixture-custodian",
  "purpose": "controlled-sqlite-capture",
  "copy_id": "copy-1",
  "repo_id": "repo-1",
  "target_parent": "/tmp/business",
  "target_name": "repo",
  "storage_root": "/tmp/business/repo/.libra",
  "kind": "new-target",
  "valid_for_secs": 3600,
  "receiver_id": "sqr55-library-precheck",
  "operations": ["init"],
  "commands": {"init": ["/opt/fixture/libra", "init", "--vault", "false", "/tmp/business/repo"]}
}
```

Use distinct identity labels. Live DEP-SQR approval identifiers are
refused. The optional absolute expiry is `valid_until_epoch_secs`.
The storage root defaults to and must equal the target's .libra directory.
A new target must be absent or empty. A continuous-history request needs
the current prior_head digest, the same repository and copy, an eligible
holder without a pending operation and an unchanged tree. Transfer
preserves the existing generations and disables the previous holder.

## Evidence and failure handling

Only options before the first `--` belong to the launcher. An invalid
command, missing working directory, expired or zero-duration request,
or changed predecessor can fail before grant without creating an epoch.
Publication of a pending grant reserves the operation. A subsequent
interruption leaves it pending. Preserve the files and use end to record
the interruption while eligible. The custodian serializes ledger updates
under an OS lock, syncs the replacement and syncs the directory after
rename. Freeze seals the verification result and closes write authority. Use end after verification to record final closure. Revocation also closes authority.

Init requires repository-initialized. Local clone also requires
clone-finalized. Both need a populated schema ledger, a Head reference
and readable config_kv columns. The custodian reobserves the sealed
predecessor before launch. No event-only write qualifies. A write-r or
write-a must change that role's schema, rows or sequence contents while
leaving the opposite role unchanged. A sequence-only advance counts.
Each registered sequence preserves absence, NULL, integer, real bits,
text or blob. Present values must be usable nonnegative integers covering
allocated IDs. Rollback blocks settlement.

The split has three ordered handovers.

1. At `capture-open` the custodian saves the original inventory and storage
   directory identity, distinguishing an existing private directory from a
   missing one. It confirms directory installation, records the staging path,
   exclusively creates a mode 0600 file and syncs it and the directory.
   Pending installation records the inode, empty length and SHA-256,
   destination and parent. A hard link publishes the file without replacement.
   The custodian syncs the parent before and after removing the staging link. The custodian syncs the file and parent again and confirms the
   installed identity before releasing the copy plan. Interruption before
   staging identity publication leaves an unconfirmed piece. Preserve it.
2. One BEGIN IMMEDIATE transaction copies the rows, restores the two Bridge
   counters by update or insertion and writes the receipt. The writer closes
   before approval. At `capture-copied` the inline repository must match the sealed original.
   The custodian checks the receipt, schema, signed rowids, values, tombstones,
   Bridge sequences and independent consumption evidence. Only durable approval
   allows a separate writable repository connection for detach. A rejected
   copy leaves inline data intact. During detach only a read-only capture
   handle and a writable repository handle are admitted. The child requests
   a second comparison under the repository write lock before dropping tables.
   The controlled writer reopens after settlement of the split phase.
3. At `capture-settled` the custodian compares the approved capture image
   and the repository projection computed by dropping only catalog tables
   on an isolated snapshot. Settlement reobserves both files before advancing
   history. Later failure can follow physical mutation. Preserve both files.

This example handles one logical batch. It provides evidence for recovery.
Only registered AUTOINCREMENT tables with a schema ledger qualify. Retired
layouts and orphan sequence names fail closed. Only the literal `sqlite_`
prefix is reserved.

The tree manifest includes directories, files and symlinks, with hex
OS-encoded relative paths and link targets (raw bytes on Unix). Links
are never traversed. Unsupported entries and read errors block evidence.
The canonical path, capture.db and private/legacy-capture.db are checked for WAL, SHM and rollback journals,
including orphan sidecars. Only the canonical database may have a
rollback journal. Split requires a journal-free repository preimage.
Freeze compares the manifest and independent SQLite observations,
including session order and same-second checkpoint groups.

SQLite allocation counters cannot establish consumption. For synthetic
qualification the custodian supplies independent private files in DIR
named `<scope>.repository.watermark` and `<scope>.capture.watermark`
for the roles present. Scope is lowercase SHA-256 hex of the normalized
repo_id, one LF and normalized copy_id. Each file holds a JSON unsigned
integer from the approved consumer. Tests use zero for an inactive
consumer. Missing evidence is recorded as unavailable and prevents
SQR-55 qualification, including for historical generations. Never fill
a gap from business data. Live consumer integration remains external.

The Unix supervisor creates a process group and kills remaining members
before settlement. Its 60-second budget includes observation checks,
with a bounded group shutdown wait and a joined listener. Child stdin uses the null device. A private pipe drains stdout and stderr without forwarding or retaining the bytes. A stuck kernel
call can outlive cancellation. Cleanup errors can occur after settlement,
so inspect the ledger before retrying. Only approved executables that
stay in their process group are supported.

Managed tickets accept literal existing-file settings, reject path or mode
disagreement, disable creation and check SQLite's reported filename and mode.
The establishment task owns the reservation across caller cancellation and
closes undeliverable results. Controlled and nonzero-generation pools suppress
driver reconnects after establishment. Ordinary generation-zero pools,
including checked ones, can reconnect. Tickets require a regular file and
stable identity up front, even for files just created exclusively by an
adapter. Capture opens validate signed 32-bit millisecond busy timeouts before
creating directories or files, confirming pins or requesting authorization.
Guard installation checks initial opens, reconnects, in-flight VFS calls and
the sole pool slot before inventory and publication. After checking the path, peer, guard state and leases,
installation fences matching generation-zero pools and checks their opening,
reconnect and slot state again. Failure restores their original SQLx options.
Publication retires the old pools.

Managed pools use the non-default SQLite VFS “libra-guarded”. Its pathname
and main-file open callbacks transfer the pending worker reservation to
thread-local storage. Pending registrations hold weak references. A worker
that claims one retains its borrower independently of the pool. Initial
opens and reconnects block installation until the commit hook is installed
or the worker exits, including after cancellation and final pool-owner drop.
The borrower has only a weak reference back to its pool.

The admission mutex protects in-memory transitions. Canonicalization, file
identity and sidecar observations, witness checks and native VFS calls run
outside it. Header reads inherit the caller's observation deadline. Opening
reserves the borrower before validation and rechecks installation, fencing
and generation state before proceeding. Each native callback holds an
in-flight reservation. Rejected main opens clear pMethods.

SQLite marks VACUUM INTO outputs as secondary main databases. After the
primary opens, GlobalConfig repair and migration must authorize the exact
canonical output and physical identity for that borrower. Writable repair and
read-only migration both supply an exclusively created empty file's opened
identity. Migration creates its staging file with create-new semantics, mode
0600 and no-follow/close-on-exec flags on Unix. Before closing the creation
handle, it opens and verifies a read-only no-follow/close-on-exec identity
anchor. The anchor holds no flock or POSIX advisory lock, so VACUUM INTO,
validation, rename and removal remain unrestricted, but the original inode
cannot be recycled for a sequential unlink-and-recreate substitution. It is
dropped only after identity-checked cleanup or publication finishes. If anchor
opening or verification fails during construction, the creation handle remains
alive through the attempt and the implementation does not blindly unlink the
pathname. A detected identity mismatch is reported as a foreign object and
preserved; an unknown or unestablished identity fails closed with the pathname
preserved and cleanup explicitly not attempted. Non-Unix builds deliberately
keep no long-lived anchor; Windows instead relies on its handle sharing/delete
isolation. An absent conventional staging name grants no permission.
The VFS consumes permission once. The destination stays reserved through SQL
completion and repair sync, and the physical reservation also excludes a
same-inode hard-link alias. The migration task owns staging and the migration
lock through VACUUM INTO, validation and publication handoff. It closes the
source connection and drops the snapshot guard before validation, then
explicitly closes the read-only validation connection before any staging
removal. `Staging::publish` then repeats `symlink_metadata` regular-file and
symlink checks and compares `read_opened_identity` with the validated identity
immediately before `fs::rename`, while the original anchor remains alive. A
regular-file or symlink substituted after validation closes fails closed,
leaves the target absent and preserves the foreign entry without a Drop
unlink. The anchor also remains alive through the rename, Unix mode tightening
and parent-directory sync. A genuinely simultaneous kernel race after the
final identity check remains outside this pathname-based guarantee.
Cancellation is tested before the destination open, during SQLite's
secondary open, while establishing validation and during an active integrity
query. The active-query control is a real SQLite VFS `xRead` hook on SQLx's
worker thread, armed only after validation connection acquisition; it does
not poll or block Tokio's current-thread runtime. The independently observed
trace requires integrity `xRead`, completed validation `xClose`, staging
cleanup start while the lock probe fails, and migration-lock release in that
exact order. Cancellation before validation cleans up while the snapshot guard
and lock remain held; cancellation during or after validation cleans up with
the migration lock still held after validation-handle closure. Staging cleanup
is idempotent and identity-verified, preserves substituted or non-regular
entries, and disarms Drop even when removal fails. Cleanup errors are logged
and test-recorded while the lock is held for cancelled SQL and validation
failures, cancelled successful snapshots, failed delivery, and unconsumed
`ActiveMigration` destruction. Surviving callers still receive the combined
operation and cleanup error. No failure is retried as a blind post-release
pathname removal.
Configuration repair intentionally retains its backup, which need not have
completed migration-style validation; that retained repair backup is distinct
from migration staging intended for removal on cancellation. Filenames alone
grant no permission.

Managed SQLx and SeaORM calls cover schema inspection, borrower lookup,
migration, repair, every Libra SeaORM transaction entry point (bootstrap,
configuration upgrade, forward migration and down migration) and capture
backend operations. `ManagedDbConn` wraps every owned production init and
clone SQLite SeaORM path: reinitialization inspection and converted HEAD,
mirror and bare setup (including no-branch and tag cases), detached setup,
configuration callbacks, ref/tag cleanup and direct ORM mutations, before
helpers can stringify a `DbErr`. Dissociation uses clone-owned backend-aware
raw-tag decoding; its SQLite enumeration calls `db::list_clone_tag_refs`, which
queries through `ManagedDbConn` rather than the former show-ref pool route.
SQLite HEAD updates and detached branch deletion each execute their eligibility
checks and mutations in one `db::begin_write_transaction` and commit explicitly.
Detached tag enumeration, each exactly-one reference deletion and every reflog
deletion share one such transaction, with rollback on any error. Unnamed,
empty-named, remote-scoped, worktree-scoped, foreign-namespace and
invalid-component tag rows are corruption errors inside that transaction.
Valid names are normalized to `refs/tags/<short>` and rejected unless
`util::is_valid_refname` accepts that canonical name, so a legacy short name
clears its canonical reflog and a malformed `HEAD`, leading-dot component,
trailing dot, reserved-punctuation or `refs/heads/...` row cannot delete an
unrelated reflog. All valid tags and reflogs survive the failed cleanup.
Production clone SQLite acquisitions that use fallible `clone_sqlite_conn`
path resolution and `get_db_conn_instance_for_path` are: `clone_config_set`,
`clone_config_add`, `clone_config_unset`, `clone_list_branches`,
`clone_list_all_remote_branches`, `clone_list_generic_refs`,
`clone_delete_branch`, `clone_list_all_remote_heads`,
`clone_current_commit_result` (including sparse `apply_sparse_cone_clone`),
`clone_update_head`, `clone_find_tag_ref`, `clone_list_raw_tag_refs`,
`clone_clear_tags`, `clone_set_partial_clone_config`, the initial acquisitions
in `setup_bare_repository` and `setup_repository` (branch and tag inspection
before the setup transaction), and `clone_with_reflog_sqlite` for the bare
setup transaction and both ordinary tag and branch setup transactions. Those
paths do not call the panicking `get_db_conn_instance` convenience entry. Legacy test-only
`normalize_mirror_refs` stays behind `#[cfg(all(test, feature = "storage-sqlite"))]`
and is not a production acquisition. Redb dispatch remains unchanged.
Required mirror, tracking and no-tags writes propagate setup failures.
Explicit `--no-tags` records `remote.<name>.tagOpt=--no-tags` even with
`--revision`, including under a named remote, and failed required writes
remove the destination. Clone failure injection compiles only with
`test-bridge-hooks`; its environment branch additionally requires exact
`LIBRA_TEST=1`, so production builds and `LIBRA_TEST=0` cannot activate it.
The three partial-clone settings are one atomic config-store batch inside
`clone_set_partial_clone_config`. The SQLite arm acquires its connection with
`clone_sqlite_conn`, wraps `SqliteConfigStore::from_connection`, and calls
`ConfigStore::apply_batch`. The Redb arm opens the current repository config
store read-write and applies the same batch. The helper does not call
`ConfigKv::apply_batch`. Bare and ordinary SQLite setup reflog transactions
use `clone_with_reflog_sqlite`: fallible acquisition, an immediate writer
transaction, the existing mutation, `clone_insert_reflog_sqlite`, then commit
or explicit rollback. `clone_insert_reflog_sqlite` calls
`clone_ensure_reflog_schema` before inserting `HEAD` and the optional branch
entry through `Reflog::insert_single_entry`. A missing `reflog` table is
created in canonical column order (`id`, `ref_name`, `old_oid`, `new_oid`,
`committer_name`, `committer_email`, `timestamp`, `action`, `message`,
nullable `worktree_id`). An existing table is not treated as complete:
`PRAGMA table_info('reflog')` must contain every required column, including
`worktree_id`, or the helper returns contextual `CloneError::SetupFailed` and
the caller rolls the business mutation back. Both
`idx_ref_name_timestamp` and `idx_reflog_worktree` (`ref_name`, `worktree_id`,
`timestamp`) are then ensured even when the table already existed. Each DDL
statement goes through `clone_exec_ddl_with_busy_retry`, which retries
`database is locked` and `database schema is locked` up to 15 times with
`100ms * (attempt + 1)` backoff and returns any other error on the first
attempt. A test-only DDL script seam makes those retries deterministic.
`Head::current_result_with_conn` runs only when `insert_ref` is true. The
helper does not call `Reflog::insert` or `Head::current_with_conn`, including
for bare and detached-tag setup where `insert_ref` is false. Production
`CloneError::SetupFailed` and `sea_orm::DbErr::Custom` conversions in
`src/command/clone.rs` keep nested `anyhow` causes with `{error:#}`,
`clone_context_setup_error`, or `clone_chain_setup_error`. That includes bare
and ordinary setup on SQLite and Redb, tag and fetch configuration, the SQLite
tracking-config failpoint (same `failed to write tracking configuration`
context as the Redb helper), mirror, dissociate, checkout, and submodule setup
failures, and the empty-repository `remote.<name>.url` write. Detached-tag
cleanup uses the same helper. `peel_tag_to_commit_oid` preserves the initial
`parse_repo_oid` failure through `clone_context_setup_error`, so a malformed
stored tag target keeps the tag context (`invalid object id '<target>' for tag
'<name>'`), the repository hash-kind diagnostic from `parse_hex_for_kind`
(`invalid object id for <kind>`), and the underlying parser failure.
`r22_clone_malformed_tag_target_preserves_oid_parse_cause` enters ordinary
SQLite `setup_repository` with `CloneStartPoint::Tag` and checks that final
`SetupFailed` text. These conversions are not all exercised by one
test: the invalidated-cache control still reaches only
`clone_config_set_required` and detached-tag cleanup.
`r21_clone_setup_mutation_preserves_nested_config_cause` enters the ordinary
SQLite tracking mutation closure, converts a nested `ConfigKv` insert failure
through `DbErr::Custom` and `clone_with_reflog_sqlite`, and checks that the
final `SetupFailed` still contains `branch.main.merge`,
`configure the ordinary clone repository`, and the underlying insert cause.
`r21_clone_empty_repository_remote_url_preserves_nested_cause` fails the direct
empty-repository `remote.origin.url` write and checks the key, the
`failed to write remote config` context, and that same nested cause. Redb setup
uses the same alternate-display conversions, but those two tests do not execute
the Redb branches. The R22 tag-peel test above does execute ordinary SQLite
`setup_repository` tag setup and is the control for parser-cause preservation;
it does not execute the Redb tag-peel branch. Sparse checkout uses
`clone_current_commit_result`; `Ok(None)` is the only path that reports that
the sparse clone has no HEAD, and `Err` is propagated as `failed to resolve
HEAD for --sparse`. Required partial state cannot commit half-way. Other Redb
store-dispatch behavior and existing transaction-handle acquisition wrappers
remain intact.
Completed driver I/O, database and worker failures retire
only that acquisition's unclaimed registrations. Timeouts and dropped futures
do not prove exit. Raw SQLx calls outside these helpers remain outside the
complete qualification and can strand pre-VFS registrations on spawn failure
until the borrower disappears. Legacy options-only adapters, including
`sqlite/config_store.rs`, likewise remain outside this managed-ticket boundary.
The atomic `ConfigKv::apply_batch` store path is not an options-only exclusion.

Controlled opens start a monotonic budget before capability, peer and ticket
validation. Async callers offload blocking exchanges, including the second
split comparison (admit-verify) under the repository write reservation. Checked checkout covers
acquisition and final delivery with a fresh budget capped by any enclosing
open deadline. The default is 30 seconds. The capture adapter uses the
greater of that default and the SQLite busy timeout. The one-hour guarded
SQLx ceiling is internal. Every explicitly supplied SQLx acquisition timeout
is validated before pool configuration, even when the caller supplies an
independent outer deadline; oversized durations are rejected as invalid input
before SQLx deadline arithmetic. Registration limits remaining authorization
to 31 days. Admission and watcher setup check monotonic clock range.

The 20-mode `missing-sqr105-vfs` regression remains principally an adapter and
transaction-acquisition control. Each mode checks that managed execution
returns an error whose string contains the `missing-sqr105-vfs` diagnostic,
plus zero pending registrations, zero reconnecting borrowers and successful
subsequent admission. Those checks stringify errors; they do not downcast
`sea_orm::DbErr` and are not a typed-variant contract. Mode 16 follows that
same diagnostic/error-return pattern while invoking `db::list_clone_tag_refs`.
The other modes do not claim end-to-end CLI coverage. The separate root-side
retained-pool control invokes only `clone_list_raw_tag_refs_sqlite_for_test`,
the production SQLite query body, and is the control that explicitly downcasts
`sea_orm::DbErr`. It runs in an exact-test child with a Drop guard that clears
admission state, and its parent verifies that no guard leaked into the parent
process. Distinct production-dispatch controls invoke
`clone_list_raw_tag_refs_for_test`, `clone_set_partial_clone_config`, and sparse
`clone_current_commit_result` through backend selection and fallible
`clone_sqlite_conn` acquisition after cache invalidation. Their formatted
clone errors keep both the operation context and the underlying replacement
reason. The cache-invalidation checks associated with `setup_bare_repository`
and `setup_repository` are direct shared-acquisition-helper controls: they call
`clone_acquire_sqlite` with the bare operation label
`set up the bare clone database` and the ordinary operation label
`set up the clone database`. They do not call `setup_bare_repository`,
`setup_repository`, or `detect_current_repo_backend`, so full setup
backend-dispatch coverage stays separate unless a test invokes those functions
directly. The reflog invalidated-cache tests are direct transaction-helper
controls: they call `clone_with_reflog_sqlite` with no-op mutation closures and
do not run `setup_bare_repository`, `setup_repository`, backend selection, or
the real branch and configuration mutation closures. Separate real-mutation
rollback closures drive that same helper after a business-row write, including
a missing or corrupt `HEAD` when `insert_ref` is true and a `reflog-insert`
failure after the `HEAD` reflog row is written. `insert_ref = false` succeeds
or fails without reading `HEAD`, even when that row is absent or corrupt.
Schema-recovery controls inspect `sqlite_master`, `PRAGMA table_info('reflog')`,
and `PRAGMA index_info` ordered by `seqno` before and after the helper runs.
Index names alone are not treated as column proof. They cover a missing
`reflog` table (recreating the canonical columns, `idx_ref_name_timestamp` as
`ref_name`, `timestamp`, and `idx_reflog_worktree` as `ref_name`,
`worktree_id`, `timestamp`, then committing nullable `worktree_id` HEAD and
branch rows), both indexes dropped together, each index dropped alone while the
other keeps that exact ordered column vector, an incompatible table missing
`worktree_id` (contextual `SetupFailed` and business rollback), and
`reflog-insert` failure after the missing table was created (rollback of both
the new schema and the business row). DDL script controls cover busy-retry
recovery, busy-retry exhaustion with rollback, and non-busy failure on the
first attempt with rollback. Nested `context(...)` unit tests and an
invalidated-cache control reach a required configuration write and detached-tag
cleanup; the final `SetupFailed` keeps both the operation context and the
underlying `replaced` diagnostic. Those cache controls do not enter the setup
mutation closures. The separate R21 setup tests above do. The R22 malformed
tag-target test also enters `setup_repository` itself and checks the preserved
`parse_repo_oid` cause chain. Complete
setup-dispatch coverage stays in the setup functions and is not implied by the
direct `clone_acquire_sqlite` controls or the transaction-helper controls. Unix keeps the admitted handle
open across rename; other platforms close that handle before replacement. Each
control verifies an ordinary contextual error rather than a panic, zero
old-pool lends, and subsequent successful admission. The sparse control
additionally keeps a genuinely missing HEAD (`no HEAD`) distinct from an
invalidated-cache acquisition error. Neither control is misrepresented as
end-to-end CLI destination-cleanup coverage. Further root-side clone controls
exercise transactional HEAD and branch rollback, multi-tag, malformed-tag,
foreign-namespace and short-name reflog rollback, atomic partial-configuration
failure at every key, persistent revision/no-tags configuration, disabled
failpoints, and required-error propagation through normal clone cleanup.

Cache entries record Unix device and inode or Windows volume and file index
so drain also evicts hard-link aliases cached before guard installation.
The established borrower supplies the canonical path and physical identity.
Publication and every hit recheck both, including generation zero. Only
typed I/O `WouldBlock` and `TimedOut` errors, pool-acquisition timeouts and
SQLite primary or extended BUSY/LOCKED error codes tolerate reuse of a live
nonempty pool; diagnostic
substrings do not classify contention. Other inspection failures, including a
nonbusy SQLITE_ERROR whose text names a lock, retire the entry. A lookup retires an empty pool and
opens a fresh ticket, including after a short-lived lazy-fetch runtime exits.
Legacy configuration reopening checks the original file identity on both
sides of the strict reopen using Unix device and inode or Windows volume and file index. Concurrent hostile filesystem changes, runtime
shutdown during connection establishment, snapshot execution or validation
tasks, and unmanaged SQLx activity remain unqualified.

Controlled capture open, read-only, existing-writer and paired repository
adapters return a ControlledPool. Raw adapters reject controlled requests.
Custodian exchanges run outside the admission lock. Both deadline and private
handle are checked before and after exchange and again at delivery. Its checked checkout
methods revalidate the epoch, handle, deadline and generation before returning
a connection. Synchronous checked checkout can block on transport until its deadline. Local revocation closes matching pools. The 20 ms watcher can
lag external changes. Checked-out transactions retain their commit veto.
Counters observe checked delivery and managed asynchronous acquisition after
setup. Ordinary SeaORM handles still expose SQLx. Raw synchronous
checkout on those handles bypasses callbacks. A checked checkout authorizes
delivery, with no per-statement recheck on an already borrowed connection.
Legacy options-only adapters including sqlite/config_store.rs do not provide
ticket enforcement. Cache publication rechecks the affected identity on epoch
changes. Drain timeout does not establish quiescence.

Registration accepts ASCII target components, folds ASCII case conservatively,
rejects symlink targets and reserves parent, existing directory and storage
identities. Installation reserves path and existing inode. Ordinary admission refuses unsafe sidecars
under both the registered and requested names when requested and inventories clean SQLite copies outside the global lock.
Unix header and WAL probes, recursive tree manifests and inventory streams use a /bin/cat
child so closing a source descriptor cannot release the parent's POSIX
locks, including through a hard link. Reads and foreground reaping share
a 30-second limit and check the observation budget. Failed or overdue cleanup
transfers ownership to a reaper that polls all outstanding children every
25 ms without waiting on a stalled child. A shared limit of 64 readers
includes pending cleanup. Capacity is reserved before spawn. A disconnected
generation-tagged sender is evicted immediately. Fallback cleanup kills and
polls a live child briefly, releasing its slot only after confirmed collection;
otherwise the child and slot remain in a bounded retained-unreaped vector that
is reclaimed before subsequent capacity reservation and reaper access.
Exhaustion, thread startup failure and disconnected cleanup channels report
errors. Kernel I/O can outlive the caller. Regular-file identity, length and
modification time are checked around reads. Inventory compares source and
copy digests. Windows uses local file handles, volume and file index and
the system temporary directory. Witness supervision still requires Unix.
An ordinary writer can commit with its active rollback journal. WAL and SHM
remain blocked under sidecar protection. A newly created capture file is
pinned through its exclusive creation descriptor in both capture adapters.
Until the SQLite backend completes its final open, cancellation or failure
restores an absent pin only after verified absence and Unix parent directory
sync. Windows metadata checks cannot establish durable unlink, so even
successful removal retains the pin and revokes the matching generation. Staging cleanup starts at exclusive creation. A replacement,
sharing violation or uncertain cleanup retains the pin and revokes that
generation. Resolve the file state before requesting fresh admission. This check
cannot make a hostile simultaneous rename and unlink atomic.
The ordinary SQLite backend refuses controlled requests even before guard installation. Role evidence includes
table names and typed migration receipts. Publication rechecks
generation and both file identities. Peer appearance, disappearance or replacement
requires fresh admission. Identity checks cannot detect every in-place schema
change. Controlled split permits a temporary mixed layout.

Allocator checks cover ordered column names, integer primary key autoincrement,
introducing receipts and applicable rebuild receipts. Bridge link also checks
the complete non-primary unique index set, including explicit indexes.
Exactly one non-partial key with the expected ordered columns is required. Bootstrap tables use the first migration floor.
These checks do not compare every SQL constraint. First freeze compares
watermarks before aggregate snapshot equality. Populated tables require a
sequence. The child and custodian still share an OS user.

The init, clone and storage integration drivers require SQR104_WITNESS_BIN
from the example compiler-artifact record and SQR104_WITNESS_SHA256 from a
separate hash of that file. They check both before each registrar invocation.
The executable and its directory must remain protected throughout the run.

## Synthetic CLI walkthrough

Run from the checkout with the example built as above and CARGO_TARGET_DIR
exported. This Python fixture supplies a minimal repository ledger and an
inactive consumer. The storage integration suite separately exercises real init.

```python
import hashlib, json, os, pathlib, subprocess, tempfile
from pathlib import Path
binary = Path(os.environ["CARGO_TARGET_DIR"])/"debug/examples/capture_witness"
def invoke(*args):
    return json.loads(subprocess.check_output([binary, *args], text=True, timeout=75))
with tempfile.TemporaryDirectory() as temp:
    cwd = Path(temp).resolve()
    root, ledger = cwd/"repo", cwd/"ledger"
    sql = Path("sql/migrations/2026111601_capture_database.sql").read_text()
    sql += """
CREATE TABLE config (id INTEGER PRIMARY KEY AUTOINCREMENT,`configuration` TEXT,`name` TEXT,`key` TEXT,`value` TEXT);
CREATE TABLE config_kv (id INTEGER PRIMARY KEY AUTOINCREMENT,`key` TEXT,`value` TEXT,`encrypted` TEXT);
CREATE TABLE reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`name` TEXT,`kind` TEXT,`commit` TEXT,`remote` TEXT,`worktree_id` TEXT);
CREATE TABLE reflog (id INTEGER PRIMARY KEY AUTOINCREMENT,`ref_name` TEXT,`old_oid` TEXT,`new_oid` TEXT,`committer_name` TEXT,`committer_email` TEXT,`timestamp` TEXT,`action` TEXT,`message` TEXT,`worktree_id` TEXT);
CREATE TABLE worktree_intent_journal (id INTEGER PRIMARY KEY AUTOINCREMENT,`op` TEXT,`worktree_id` TEXT,`payload` TEXT,`stage` TEXT,`created_at` TEXT);
CREATE TABLE namespace_reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`namespace` TEXT,`refname` TEXT,`target_oid` TEXT);
CREATE TABLE agent_mcp_link (link_id INTEGER PRIMARY KEY AUTOINCREMENT,`bridge_session_id` TEXT,`source_type` TEXT,`source_id` TEXT,`target_type` TEXT,`target_id` TEXT,`created_at` TEXT);
CREATE TABLE object_index (id INTEGER PRIMARY KEY AUTOINCREMENT,`o_id` TEXT,`o_type` TEXT,`o_size` TEXT,`repo_id` TEXT,`created_at` TEXT,`is_synced` TEXT);
CREATE TABLE symbolic_reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`name` TEXT,`target` TEXT,`worktree_id` TEXT);
CREATE TABLE pseudo_reference (id INTEGER PRIMARY KEY AUTOINCREMENT,`name` TEXT,`target_oid` TEXT,`worktree_id` TEXT);
CREATE TABLE metadata_kv (id INTEGER PRIMARY KEY AUTOINCREMENT,`scope` TEXT,`target` TEXT,`key` TEXT,`value` TEXT,`value_type` TEXT,`created_at` TEXT,`updated_at` TEXT);
CREATE TABLE notes (id INTEGER PRIMARY KEY AUTOINCREMENT,`notes_ref` TEXT,`object` TEXT,`blob` TEXT);
CREATE TABLE object_obliteration (id INTEGER PRIMARY KEY AUTOINCREMENT,`oid` TEXT,`hash_kind` TEXT,`state` TEXT,`reason` TEXT,`actor` TEXT,`approval_source` TEXT,`requested_at` TEXT,`tombstone_written_at` TEXT,`payload_deleted_at` TEXT,`updated_at` TEXT);
CREATE TABLE revision_ordinal (id INTEGER PRIMARY KEY AUTOINCREMENT,`ref_name` TEXT,`ordinal` TEXT,`oid` TEXT);
CREATE TABLE working_dirty (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`path` TEXT,`kind` TEXT,`source` TEXT,`marked_at` TEXT,`verified_at` TEXT);
CREATE TABLE layer (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`name` TEXT,`source` TEXT,`priority` TEXT,`enabled` TEXT,`created_at` TEXT,`updated_at` TEXT);
CREATE TABLE layer_path (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`layer_name` TEXT,`path` TEXT,`content_hash` TEXT,`materialized_at` TEXT);
CREATE TABLE sparse_view (id INTEGER PRIMARY KEY AUTOINCREMENT,`worktree_id` TEXT,`pattern` TEXT,`ordinal` TEXT);
INSERT INTO reference(kind) VALUES('Head');INSERT INTO schema_versions VALUES(2026070801,'worktree_isolation','fixture'),
(2026072302,'working_dirty_worktree_scope','fixture'),
(2026072303,'layer_worktree_scope','fixture'),
(2026072304,'sparse_view_worktree_scope','fixture'),
(2026072403,'worktree_migrate_intent','fixture'),
(2026082401,'agent_bridge_link_relations','fixture'),
(2026050301,'automation_log','fixture'),
(2026061401,'notes','fixture'),
(2026070201,'metadata_kv','fixture'),
(2026070202,'working_dirty','fixture'),
(2026070301,'revision_ordinal','fixture'),
(2026070501,'layer','fixture'),
(2026070601,'object_obliteration','fixture'),
(2026070701,'sparse_view','fixture'),
(2026072402,'worktree_lifecycle_journal','fixture'),
(2026081801,'agent_bridge_capture','fixture'),
(2026090601,'legacy_config_table','fixture'),
(2026120101,'symbolic_reference','fixture'),
(2026120102,'namespace_reference','fixture'),
(2026120201,'agent_mcp_store','fixture'),
(2026120601,'pseudo_reference','fixture');
    """
    child = r"""
import json, os, pathlib, socket, sqlite3, sys
_,i,t,s,op,stamp,d = pathlib.Path(os.environ["LIBRA_CAPTURE_WITNESS_HANDLE"]).read_text().splitlines()
root = pathlib.Path(sys.argv[1])
(root/".libra").mkdir(parents=True)
db = sqlite3.connect(root/".libra/libra.db")
db.executescript(sys.argv[2])
db.close()
with socket.socket(socket.AF_UNIX) as sock:
    sock.connect(s)
    frame = dict(id=i, token=t, operation=op, deadline=d, event="repository-initialized", root=str(root))
    sock.sendall((json.dumps(frame)+"\n").encode())
    assert json.loads(sock.makefile().readline())["ok"]
"""
    argv = ["/usr/bin/python3", "-c", child, str(root), sql]
    request = dict(contract="capture-witness/request/v1", synthetic=True,
        approval_id="synthetic-example", owner="fixture-owner", operator="fixture-writer",
        custodian_name="fixture-custodian", purpose="controlled-sqlite-capture",
        repo_id="repo-1", copy_id="copy-1", target_parent=str(cwd), target_name="repo",
        kind="new-target", valid_for_secs=3600, receiver_id="sqr55-library-precheck",
        operations=["init"], commands={"init":argv})
    path = cwd/"request.json"
    path.write_text(json.dumps(request))
    path.chmod(0o600)
    ident = invoke("begin","--request",path,"--custodian",ledger)["registration_id"]
    scope = hashlib.sha256(b"repo-1\ncopy-1").hexdigest()
    mark = ledger/(scope+".repository.watermark")
    mark.write_text("0")
    mark.chmod(0o600)
    flags = ["--custodian",ledger,"--id",ident]
    result = invoke("run",*flags,"--operation","init","--cwd",cwd,"--",*argv)
    frozen = invoke("freeze",*flags)
    assert frozen["key_diff_empty"] and frozen["head_digest"] == result["digest"]
    assert invoke("end",*flags)["state"] == "ended"
    print("begin run freeze end", result["sequence"], frozen["head_digest"])
```

## Outstanding qualification

DEP-SQR-05 owner approval and genuine inventory, a second OS account, a deployed custodian,
SQR-55 human precheck and ordinary replay without test features or a
registrar remain pending. SQR-96 covers production enforcement, SQR-107
upper-layer callers, SQR-112 and SQR-119 split recovery, and SQR-314
the twelve session cache call sites. Memory FTS was removed in
chore/remove-memory (#1479) and is outside this contract.
Linux and Windows execution, performance qualification, the full release
suite, independent live consumption watermark integration, remote CI and deployment remain outstanding.
