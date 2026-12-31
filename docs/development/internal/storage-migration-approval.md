# Storage migration approval — capture origin and watermark evidence (SQR-169)

This document is the contract for the read-only evidence verifier delivered in
[`crates/libra-core/src/storage/capture_origin.rs`](../../../crates/libra-core/src/storage/capture_origin.rs)
and for the receipt that `SQR-169` hands to `SQR-74`. It implements the
plan rules 「捕获布局的独立来源证明」, 「自增历史的连续见证」 and
「受管旧仓缺少连续见证时的交接」 from
[`plan-20261227-sqlite-retirement.md`](../plan/plan-20261227-sqlite-retirement.md).

The verifier is **internal and read-only**. It is not wired into any command,
it enables no production flow, and it never approves anything.

## 1. Scope and non-goals

| In scope | Out of scope |
|---|---|
| Comparing submitted origin evidence for layouts `A` / `B` / `C` | Opening, copying, repairing, or migrating any database |
| Comparing per-table autoincrement preimages and allocation floors | Producing real new generations (that is `SQR-104`'s independent registration procedure) |
| Reporting independent origin, watermark, and invalidation results | Approving, issuing, preparing, publishing, or disclosing anything |
| Comparing a recipient's actually read handover detail with a frozen returnable list | Executing the rehearsal, the freeze, or the handover itself |
| Deriving a redacted handover verification receipt and re-checking it | Granting historical continuity, disclosure, or migration rights |

The verifier performs **no I/O**. Every input is borrowed, nothing is mutated,
and every submitted ledger record is retained verbatim in the report.

## 2. Evidence that must be submitted

`verify_capture_origin(registry, ledger, observed, claim)` consumes:

1. **Registry view** (`RegistryView`) — an out-of-repo controlled monotonic
   registry, re-read at this verification point: owner / repository / copy
   binding, freeze point, purpose, the **pinned root digest**, the latest valid
   sequence number and head digest, the registration time, the precheck start
   time, the verification time, the per-entry status (active / revoked /
   expired / superseded, validity deadline, successor), and an optional
   explicit historical pointer. Every identifier must be non-blank and every
   digest must use the canonical encoding (exactly 64 lowercase ASCII
   hexadecimal characters, `0-9` and `a-f`). A sequence number must carry
   **exactly one** status record: a repeated sequence number is rejected as
   ambiguous, and every submitted status record is still evaluated so that an
   explicit revocation or expiry can never be hidden by input order. Time
   ordering is strict:
   `latest_registration_epoch_secs < precheck_started_epoch_secs <= verified_at_epoch_secs`.
   The view additionally carries two **independent** bindings that no submitted
   entry can influence:
   * `approved_scope` — the scope this chain is approved for
     (`repository-origin`, or exactly one independent configuration scope).
     Every entry must carry that scope; a configuration-only generation inside
     a repository chain, a repository-to-configuration transition, and a switch
     between two independent configuration scopes are all rejected as
     `ChainScopeChanged`.
   * `pinned_root_baseline` — the absence baseline type and repository
     generation the registry designates for the pinned root. A submitted
     `AbsenceBaseline` label alone can never establish a creation record; the
     first absence record must match the registry binding.
   The status records are indexed **once** per verification
   (`StatusIndex`, one borrowed map keyed by sequence number, preserving every
   record) and reused for chain validation, authority-head activity, and
   historical target resolution, so a chain with `n` registrations and `n`
   status records costs `O(n)` status comparisons instead of `O(n^2)`.
2. **Ledger chain** (`Vec<LedgerEntry>`) — `capture-origin-v1` generation
   entries. Each entry binds the predecessor digest, repository and copy
   identity, split batch, snapshot id, both roles' physical file identity
   (volume and file id), generation, main file and necessary journal
   existence / length / SHA-256, per-table ordered full key-value digests, both
   tombstone kinds, the consumption watermark, and the registered autoincrement
   preimages. Every entry digest is **recomputed** by the verifier, and the
   registration status, validity, revocation, and successor records are re-read
   from the registry view at this verification point. A missing or empty
   binding field is rejected instead of being inferred. The `purpose` of every
   entry must be one of the two canonical labels
   (`current-freeze-point`, `historical-supplement`), and the entry **selected
   for comparison** must record the purpose of this verification and the freeze
   point this verification is bound to. Owner, common storage, repository, and
   copy identity are validated for **every** entry of the chain, and so is the
   role scope: the approved scope comes from the registry, a configuration scope
   may never carry repository or capture roles in any generation, and no scope
   transition is supported. This contract supports no identity transition, so
   an identity change inside the chain invalidates the evidence. The
   **structure** of every entry is validated as well — role, table, and
   sequence uniqueness, manifest version and coverage, sealed-absent state,
   physical identity, tombstone digests, catalog completeness, and the
   canonical sequence state model — not only the structure of the entry
   selected for comparison, so an ambiguous or malformed registration inside
   the history can never stay silent.
3. **Observation** (`ObservedState`) — one consistent read view taken on an
   independently created isolated copy, including explicit records for **both**
   approved capture paths (`private/capture.db` and
   `private/legacy-capture.db`, each exactly once, no other label) and their
   journals, per-role file records, per-table digests, tombstones, consumption
   watermarks, and observed sequence state including the highest actually
   allocated identifier. The observation is assessed **independently of any
   registration**: physical identity, table-record consistency, required
   catalog recording, duplicate records, canonical sequence states, and
   allocation floors stay reportable even when the ledger is missing, revoked,
   or broken.
4. **Claim** (`VerificationClaim`) — the layout the submitter claims to have
   observed, the purpose (current freeze point or historical supplement for a
   named transaction), and the freeze point. Blank claim identifiers are
   rejected.

A copy receipt, a repository id, a path, or fully equal overlapping keys can
never prove that two physical databases belong to the same copy and the same
frozen generation. Layout `A` / `B` / `C` describes the **observed shape only**.

### 2.1 Current authority head versus selected comparison target

The **current authority head** (the last submitted entry) and the **snapshot
selected for comparison** are separate. For a current-freeze-point claim the
selected target is the authority head. For a historical supplement the selected
target is the entry the registry explicitly points to; the historical
observation is compared against that target, while continuity from the target
through the current authority head (chain links, statuses, and the registry's
continuity digest list) is verified independently. The report carries
`authority_head_digest` next to the pairing taken from the selected target, so
a historical result can never be read as current authority.

A historical claim that does **not** resolve — a missing pointer, a pointer for
another transaction, a pointed-to sequence that is not part of the submitted
chain, a target digest that is not canonically encoded, a target digest that
differs from the submitted entry digest, a submitted target **body that does not
reproduce its own declared entry digest**, or a duplicated target sequence whose
candidates disagree on the declared digest *or* on the body that digest was
supposed to cover — selects **no** comparison target at all. The registry must
identify the historical entry by its **complete identity**: the sequence number
*and* the canonical entry digest, unambiguously, with a body that actually
produces that digest. Chain validation recomputes every entry digest exactly
once and records the per-entry integrity result; historical resolution reuses
that result, so an entry whose contents the registry digest does not identify
can never be published as a comparison target. The current authority head is
never substituted for an unresolved point: the report carries `pairing == None`,
no registered layout, and an explicit `HistoricalTargetUnresolved` origin finding
plus a `NotComparedAgainstLatestHead` watermark finding, while the independent
observation assessment and the authority-head continuity verification continue.

## 3. Layout rules

* **`A` (`inline-only`)** — no independent capture database is observed.
  Existing files cannot distinguish "never split" from "split database lost",
  so `A` additionally requires an independent absence record chained from the
  repository creation (or an independently provable no-split-capability
  baseline) up to the frozen generation, binding the repository main file and
  the explicit absence of both approved capture paths and their journals at
  every generation. The baseline is established **independently** by the
  registry's `pinned_root_baseline` binding: a submitted `AbsenceBaseline`
  label alone can never classify a later observation as repository creation,
  and the first absence record must match both the designated baseline type and
  the designated baseline generation. **Every** witnessed generation — not only
  the last record of an entry — must be anchored to an independently
  registered repository snapshot for that generation and must bind that
  snapshot's main-file digest and canonical inline catalog projection; an
  unanchored intermediate generation is rejected. Every generation between the
  registered baseline and the frozen generation must be covered without a gap,
  continuity must hold across ledger entries, and the last record of each entry
  must end at that entry's registered repository generation. Coverage is
  verified over the **set of submitted generations** (first generation, last
  generation, contiguity, and an arithmetically derived expected count), so the
  numeric distance between two submitted values is never materialized and a
  malformed chain spanning an enormous gap or a predecessor at `u64::MAX` can
  neither exhaust memory nor overflow. A latest-empty-directory snapshot, a
  witness gap, a resealed single record, or the current scan alone can never
  establish `A`: the origin verdict stays `Undetermined` and the source must
  stay stopped.
* **`B` (`inline-and-split`)** — inline catalog tables plus an independent
  capture database. In addition to the per-table comparison (including
  split-only rows and both tombstone kinds), the old copy receipt, full inline
  key coverage, and the intersection values are verified. The two bridge
  autoincrement tables are registered **separately** for each end; the maximum
  of the two ends never replaces either original preimage. Exactly one observed
  capture database must be present and must match the registered capture
  main-file record in full (presence, length, and digest).
* **`C` (`detached-complete`)** — independent capture database with the inline
  catalog tables gone. The original completed-detach, independent first
  creation, or approved recovery record, the roles, and the complete table set
  are verified; no fictional inline intersection is required, and the
  repository side must keep the **sealed absent** state of the two bridge
  tables together with the sealed last values in the detach record. The sealed
  set must cover exactly the detached bridge tables, each exactly once, and
  every sealed last value must match the applicable independently registered
  pre-detach state taken from the preceding generations. That state is
  validated **transitively** by a **layout-aware** state machine: the original
  transition from a registered live bridge state into the first completed
  detach is checked against the **immediately preceding** generation (its
  registered preimage must exist, be canonical, and be unique, and the seal
  must equal it), and the verified state is then carried forward through every
  subsequent detached generation, which must repeat exactly that seal and must
  never re-register a live bridge state. Every **detached** generation that the
  proof chain relies upon must carry an admissible, validated detach origin: a
  completed detach whose seals are verified, or an independent first creation /
  approved recovery whose proof digests are canonically encoded. A detached
  generation's own sealed-absent registration is **never** read as a fresh
  pre-detach `Absent` source, because a detached repository snapshot carries
  exactly that representation; a detached generation with no detach record at
  all is rejected outright, so an incomplete history can never erase the
  original live bridge values. Every relied-upon completed-detach record — the
  selected target **and** every intermediate record — is validated by the
  **same shared validator** (`validate_completed_detach_record`), which requires
  the detached layout, a canonical detach record digest, and a sealed set that
  is **exactly** `BRIDGE_SEQUENCE_TABLES` with every bridge table sealed exactly
  once; an unexpected, missing, or duplicated intermediate seal is rejected
  instead of being filtered away per table. A forged intermediate seal, a
  missing immediate preimage, a duplicated preimage, a non-integer preimage, a
  missing intermediate detach record, a non-detached intermediate generation
  that nevertheless carries a completed-detach record, a malformed intermediate
  creation or recovery proof, and a seal that contradicts an absent table or an
  absent sequence row are all rejected. Every proof digest (detach, creation,
  recovery, original proof) must be canonically encoded, for every detach record
  that is relied upon.

Cross-machine and rehearsal copies must carry a same-batch copy handover record
from an **out-of-repo** custodian that maps every original identity and digest
onto the current physical identity. The record must bind the registered split
batch, or — when the generation was not produced by a split batch — the
registered snapshot identifier. A whitespace-only `Some(split_batch)` is never
an effective binding, and the snapshot fallback must itself be non-blank.
Every registered role must be mapped exactly once, and no unregistered role may
be mapped. A self-reported in-repository mapping is rejected. A handover record
that **was** submitted is validated in full even when no physical identity
changed, so a contradictory, duplicated, or unregistered self-reported mapping
can never stay silent; the record is required only when an identity actually
changed.

### 3.1 Required role-specific catalog and physical identity

Required catalog completeness is enforced **independently of any equality
between the submitted collections**:

* repository role — every inline capture catalog table (`agent_*`) must be
  recorded explicitly, present in `A` / `B` and absent in `C`;
* capture role — every table of `CAPTURE_SOURCE_TABLES` must be recorded and
  present;
* configuration scope — `config` and `config_kv`.

A required main file must be present, volume and file identifiers must be
non-blank, and every table record must be internally consistent: an absent
table carries neither a row count nor a row digest, a present table carries a
canonical row digest, and a table that reports allocated identifiers must have a
present table snapshot with rows.

## 4. Versioned autoincrement source manifest

`sequence_source_manifest(role, layout)` is the fixed, versioned source list
(`SEQUENCE_SOURCE_MANIFEST_VERSION = 1`):

* Repository role: `config`, `config_kv`, `reflog`,
  `worktree_intent_journal`, `namespace_reference`, `agent_mcp_link`, plus the
  original-generation tables `object_index`, `reference`,
  `symbolic_reference`, `pseudo_reference`, `metadata_kv`, `notes`,
  `object_obliteration`, `revision_ordinal`, `working_dirty`, `layer`,
  `layer_path`, `sparse_view`, plus `agent_bridge_event` and
  `agent_bridge_link` (registered in `A` and `B`; sealed absent in `C`).
* Capture role (`B` and `C` only): `agent_bridge_event`, `agent_bridge_link`.
* Each independent configuration scope (`GlobalConfig`, `SystemConfig`,
  `WorktreeConfig`): `config`, `config_kv`, evidenced only from its own
  configuration source and approved scope. A configuration entry that also
  carries repository or capture roles is rejected.
* `Derived` is never an origin role.

A registration must cover exactly this manifest for its declared version. A
missing, unknown, conflicting, or downgraded version is rejected; the version
is never guessed from the observed table set. Each registered preimage binds
the table existence bit, the `main.sqlite_sequence` row existence bit, the
original storage class, and the full integer value, so "missing table", "never
allocated", "explicit zero", and "cleared but watermark retained" stay
independent states.

Registration and observation are validated **independently against a canonical
state model**: a table that does not exist carries no sequence row and no
value; a present table without a `main.sqlite_sequence` row carries no value; a
present row must carry an integer value; and the table existence bit must agree
with the role's own table snapshot. A present table that actually carries rows
can **never** be registered without its `main.sqlite_sequence` row, because
allocated rows always leave a sequence row behind: a contradictory registration
is rejected for **every** generation of the chain, not only for the entry
selected for comparison. A genuinely empty never-allocated table with no
sequence row, and a cleared table that keeps a valid historical watermark, stay
acceptable. Two submissions that share the same malformed state are therefore
still rejected. Every submitted record is validated **before** duplicate keys
are excluded from alignment, so a defect carried only by a later duplicate can
never be suppressed by input order. The verifier additionally checks the
**allocation floor**: an observed sequence value may never sit below the highest
identifier actually allocated, and allocated identifiers without a sequence row
are an unregistered allocation. A table that carries rows must expose its
highest allocated identifier; when it does not, the allocation floor is
reported as `AllocationFloorUndetermined` rather than silently accepted, while
genuinely empty never-allocated and cleared-but-watermark-retained tables stay
acceptable with zero rows. Allocation constraints are assessed from the
observation alone, so they survive a missing, revoked, or broken ledger.

The watermark channel compares the **union of the expected, registered, and
observed roles**. A role the layout requires but that was never registered is
reported; an observed role that was never registered keeps its origin finding,
a role-level `UnregisteredRoleWatermarkSource` finding (emitted even when the
role submitted **no** sequence lines at all), *and* its per-line sequence
findings; and a registered role without an observation reports an explicit
missing consumption observation instead of substituting the registered value.

Roles, table snapshots, and sequence records must be unique. Duplicate keys are
reported explicitly (identical and conflicting, in any input order) and are
never silently collapsed into a first-wins map. Duplicate table snapshots are
**not** reduced to the first record before the allocation assessment: every
submitted snapshot of one table is inspected, a later malformed snapshot keeps
its own structural finding, and conflicting snapshots (empty versus nonempty,
absent versus present) deterministically mark the allocation floor
`AllocationFloorUndetermined` in **both** input orders. When the submitted
snapshots **agree** on an empty or absent table, the independent
malformed-allocation finding is emitted **regardless of multiplicity** — one,
two, or three identical copies all report it — so duplicating otherwise
identical evidence can never erase a concrete watermark defect. The duplicate
finding stays separate from the independent watermark findings.

Every submitted snapshot of one table is folded into a precomputed per-table
`TableSummary` (snapshot count, distinct presence states, distinct row-bearing
states, whether any present snapshot carries rows, and whether the agreed state
establishes an empty or absent table) while the role's snapshots are indexed.
The sequence-state and allocation-floor assessments consume that summary in
`O(1)` instead of rescanning the whole snapshot collection for every submitted
preimage or observation of the same table, so duplicate-heavy evidence costs
`O(T + S)` for a table with `T` snapshots and `S` sequence observations rather
than `O(T × S)`.

## 5. Result channels

The report carries three **mutually independent** channels:

| Channel | Type | Content |
|---|---|---|
| Origin | `OriginFinding` | layout, binding, role set, physical identity, file digests, per-table digests, tombstones, copy receipt, inline coverage, absence record, detach record, handover mapping |
| Watermark | `WatermarkFinding` | manifest version and coverage, per-table existence bits, storage class, full value, sealed state, allocation floor, unregistered allocation, consumption watermark, comparison against the latest trusted head |
| Invalidation | `InvalidationFinding` | contract version, read view, freeze point, purpose, registration timing, chain integrity, pinned root, status / revocation / expiry / successor records, ledger fallback, unregistered advance, head digest, historical pointer, configuration-scope isolation |

A problem in one channel never suppresses the findings of another. The verdicts
are `Consistent`, `Mismatched`, or `Undetermined`; a verdict is capped at
`Undetermined` whenever invalidating evidence was found, so a clean comparison
can never be read off evidence that is itself invalid. Invalidation therefore
takes **precedence** over a mismatch in both channels: a revoked ledger
combined with a changed table digest or sequence value yields exactly
`Undetermined`, while every independent origin and watermark finding is still
reported.

`OriginVerificationReport::approves_anything()` is always `false`. `SQR-55`
implements the standalone `CaptureOriginVerificationSource` consumer boundary
(currently backed only by `StaticCaptureOriginSource`) to decide issuance, and
`SQR-74` implements the standalone release-gate verifier. Wiring the
production producer adapter from `SQR-169`'s single-item results plus an
independently obtained authoritative required-table inventory into `SQR-55`
(owned downstream by migration/switch-over integration, `SQR-104/105/03`), as
well as workflow wiring for `SQR-74` (release-controller gate), remains
deferred.

The report also carries the generation pair taken from the trusted snapshot of
the **selected comparison target** (never from the local codes of either end),
the digest of the current authority head, plus the repository and copy identity
it was bound to. `compare_with_frozen_pairing_table` checks that result against
an independently frozen pairing table (`FrozenPairingTable` /
`FrozenPairingRow`) and reports a missing row, an ambiguous duplicate row, a
snapshot mismatch, or a generation mismatch. The table is produced outside this
verifier and is never derived from the submitted evidence.

Every submitted ledger entry is retained **completely and verbatim, in
submission order**, in `retained_records`, including deliberately malformed
nested evidence, so a broken-chain report can reproduce and independently
examine the original evidence after the submitted ledger leaves scope.

## 6. Rejection vectors (reproducible)

Every vector below is reproduced by a `sqr169_capture_origin_*` unit test in
`capture_origin.rs`. Each bullet names only the input shapes that an executable
fixture actually constructs; the implementation contract in sections 2–5 is
broader than the negative controls listed here, and a shape that is not listed
is not claimed to be covered.

* cross-copy substitution and another copy's valid proof;
* old-generation substitution at the same path without a valid proof;
* ledger fallback (rolling the ledger back together with an old snapshot);
* forged new origin (internally consistent chain that does not start at the
  pinned registry root);
* broken chain, with the complete original records retained verbatim;
* an empty binding field in a ledger entry, and a recorded successor that does
  not match the submitted chain;
* revoked and expired entries, including fallback to an older entry;
* duplicate registry statuses for one sequence, in both input orders, for
  active/revoked and active/expired pairs — including both orders and both
  pairs on a 96-entry chain;
* registration equal to or later than the precheck, and a verification point
  that precedes the precheck;
* blank registry or claim identifiers, an unknown ledger purpose, and a
  selected entry bound to another purpose or freeze point;
* a read view that is not an isolated consistent view;
* missing absence proof; scan-only and latest-empty-directory baselines; an
  absence-record contradiction; an absence chain that does not reach the frozen
  generation; a baseline that is not bound to the registered creation entry;
  an internal witness gap; an inline projection that does not match the
  registered generation;
* a pinned root the registry designates **no** baseline for (latest-only root),
  a first absence record whose baseline type or generation disagrees with the
  registry binding, and a registry binding that is itself insufficient;
* an intermediate witnessed generation whose inline digest alone, or whose
  repository main-file digest alone, differs from the independently registered
  snapshot, and an intermediate generation that is anchored to no registration
  at all;
* an absence chain spanning an enormous numeric gap, a predecessor at
  `u64::MAX`, and a final generation below the registered baseline — none of
  which may allocate a range or overflow;
* an unapproved, blank, or missing capture path label, a missing split
  database, a **duplicated present** split database, a journal without a
  database, and a capture file length that differs from the registration;
* missing copy receipt, missing inline keys, diverging intersection values, and
  a change of the **intersection digest alone**;
* missing detach record, an unsealed bridge preimage, a missing, conflicting,
  or duplicated sealed last value, and empty or non-canonical proof digests;
* a forged intermediate completed-detach seal that a later detached generation
  repeats, a completed detach with no immediately preceding registered
  pre-detach preimage, a seal that contradicts an absent table or an absent
  sequence row in the preceding generation, a non-canonical proof digest on a
  relied-upon intermediate detach record, a **missing intermediate detach
  record** (`B(20,12) → C(no detach record) → C(None,None)`, and a missing
  record between two otherwise valid completed-detach records), a **malformed
  intermediate independent-creation or approved-recovery proof**, an
  **intermediate completed detach that additionally seals an unrelated table**
  while both required bridge seals stay valid, an **intermediate non-detached
  `B` generation that nevertheless carries a completed-detach record** whose
  seals contradict its own registered bridge values, and — as the positive
  controls — valid repeated completed-detach records across three and across
  four generations;
* per-table and per-role mismatches, including a change of the **smaller** end
  of a `B` pair;
* allocation-floor violation and unregistered allocation, including when the
  ledger is missing entirely, and a nonempty table submitted without an
  observable highest allocated identifier (`AllocationFloorUndetermined`);
* a present, nonempty registered table without a `main.sqlite_sequence` row in
  a **non-selected** predecessor — alone, and followed by a `C` generation whose
  completed-detach seal is `None` — plus the positive controls of a genuinely
  empty never-allocated table and a cleared table that retains a valid
  historical watermark;
* manifest coverage gaps, unregistered tables, and unknown manifest versions in
  a predecessor entry that is not the comparison target;
* duplicate records, each reported separately from every independent finding,
  with exactly the following executable input shapes:
  * **selected registrations** (the comparison target) — an identical duplicate
    **appended** and a conflicting duplicate **prepended**, for roles, for table
    snapshots, and for sequence records; plus the **same conflicting pair in
    both input orders** for selected table snapshots and for selected sequence
    records;
  * **predecessor registrations** (an entry that is not the comparison target)
    — an identical duplicate **appended** for table snapshots and for sequence
    records;
  * **observed evidence** — an identical duplicate **appended** for roles, for
    table snapshots, and for sequence records; the **same conflicting
    table-snapshot pair in both input orders** (empty versus nonempty, and
    absent versus present); and the **same conflicting sequence-observation pair
    in both input orders**;
* one, two, and three identical copies of an empty cleared table whose observed
  highest allocated identifier contradicts the agreed empty state — all
  reported as an independent `SequenceStateMalformed` finding — plus the
  positive control of identical nonempty snapshots with a valid allocation
  maximum, and a duplicate-heavy submission over predecessor, selected, and
  observed evidence in which every independent finding survives;
* conflicting **observed** table snapshots in both input orders (empty versus
  nonempty, and absent versus present), each reported as
  `AllocationFloorUndetermined` next to a separate duplicate finding, and a
  later malformed table snapshot that keeps its own structural finding in both
  input orders;
* an invalid sealed-absent registration inside a historical authority head that
  is not the comparison target;
* matching malformed sequence states on both sides (a missing row that still
  carries an integer, a present row carrying a non-integer value);
* an unregistered observed role that keeps its allocation and unregistered
  observation findings, an unregistered observed role that submits **no**
  sequence lines at all, a duplicate observation whose second occurrence alone
  violates the allocation floor (in both input orders), and a registered role
  with no consumption observation;
* non-canonical (uppercase) digest encodings;
* historical supplement without a registry pointer, with a pointer for another
  transaction, with a pointed-to sequence that is not in the submitted chain,
  with a matching target sequence but a **different canonical target digest**,
  with a matching target sequence and a **malformed target digest**, with a
  **duplicated target sequence carrying conflicting entry identities**, with a
  **duplicated target sequence whose candidates share one submitted digest but
  carry differing bodies**, and with a **historical entry body altered while its
  original submitted digest and the registry pointer are preserved** (each
  selecting **no** comparison target), with broken continuity, or with
  unregistered subsequent writes; a historical point presented as the current
  authority; and current-head observations offered for a historical target; the
  valid historical supplement remains the positive control;
* self-reported, incomplete, duplicated, or mismatched copy handover records; a
  conflicting mapping in both input orders; a mapping for an unregistered role;
  a contradictory mapping submitted although no physical identity changed; a
  whitespace-only registered split batch; and a blank snapshot-id fallback;
* an origin result that disagrees with the frozen independent pairing table,
  including a duplicated frozen row;
* a configuration scope that borrows repository history in any generation; a
  configuration-only predecessor inside a repository chain; the reverse
  repository-to-configuration transition; a switch between two independent
  configuration scopes; and — as the positive control — a chain whose entries
  all carry the configuration scope the registry approves;
* a chain that changes owner, common storage, repository, or copy identity;
* a standalone handover comparison and a receipt re-check over malformed
  originals whose list digests are nevertheless correctly recomputed (a blank
  frozen-list author, a non-canonical record-content digest), asserting that a
  single malformed field produces exactly **one** evidence-identity finding;
* a complete frozen list belonging to **another** recipient, and a frozen list
  that **mixes** recipient identities — both recorded as a recipient mismatch
  and `not-established`, never as `multiset-differing` — plus the positive
  control of a correctly matched recipient with an actual record difference that
  stays `multiset-differing`;
* a read-back detail that delivers a physical source the frozen list does not
  and that the receipt's source identities therefore fail to cover;
* equal read-back items with a missing recipient signature, and with a missing
  read-back attestation, on both construction and re-check — recorded as
  `not-established`, never as `multiset-differing`;
* a receipt whose validity deadline was extended after issuance, re-checked
  against evidence that was captured and persisted independently at issuance;
* a 96-entry chain verified end to end through the single borrowed status index.

## 7. Managed legacy handover: receipt and re-check method

For a managed legacy repository without continuous witness that holds a
complete, readable `C`, `SQR-169` independently accepts one approved return
group. The rehearsal itself runs on existing, independently approved offline
facilities by an independent custodian and a designated recipient; it does not
open new Libra commands and does not enlarge any maintenance purpose.

### 7.1 Frozen expectation and read-back

Before the rehearsal, the data owner and the independent verifier freeze, from
the original inputs and independent observation, one **non-empty** returnable
list per recipient (`ApprovedReturnList`): deliverable repository records and
capture-only additions, bound to the authorization version and the deletion
decision version. The expectation is never generated from the delivery
program's own output.

At delivery, the recipient re-opens the handed-over artifact in an isolated
location, reads back the per-source detail, and signs for it
(`RecipientReadReceipt`). `compare_handover_readback` compares both lists as a
**multiset** over `(recipient, physical source, original key, record content
digest)` with occurrence counts. A receipt can only be signed when the multiset
difference is empty, the recipient actually signed, the detail was read back
from the handed-over artifact, the frozen list is non-empty, and no line claims
zero occurrences. Occurrence totals are accumulated with **checked** arithmetic:
an overflowing total produces an explicit finding and can never be reported as
an empty difference.

The **mandatory evidence contract is shared by every public boundary** — the
standalone comparator, the receipt builder, and the receipt re-check — so a
consumer of `compare_handover_readback` can never receive weaker guarantees
than a consumer of the builder. At each boundary the submitted originals must
carry non-blank rehearsal ids, a non-blank frozen-list author, non-blank
authorization and deletion decision versions, a non-blank recipient id,
non-blank per-line recipient ids and original keys, canonical list digests, and
canonical per-line record-content digests; the list-level identity fields must
not be path-shaped. A violation is reported as `EvidenceIdentityInvalid` and
blocks the conclusion. The contract is applied **exactly once** per public
operation — the comparator, the receipt builder, and the receipt re-check all
derive it from the single shared comparison — so a single malformed field
produces exactly one `EvidenceIdentityInvalid` finding, a defect can never be
double-counted, and a successful receipt construction never validates the
submitted originals twice.

The frozen expectation must also belong to the **designated read-back
recipient**: every frozen-list line's recipient must equal
`actual.recipient_id`. A complete frozen list for another recipient, and a
frozen list that mixes recipient identities, are reported as
`RecipientMismatch` and therefore block the conclusion; they are never reported
as missing or unexpected delivered records.

The recorded conclusion follows from **established** evidence only:
`multiset-differing` is recorded exclusively when an actual multiset difference
was established (a missing line, an unexpected line, or a differing occurrence
count). A missing recipient signature, a missing read-back attestation, a
rehearsal or recipient mismatch, a zero-occurrence line, an overflowing
occurrence total, malformed evidence, or a list digest that no longer matches
its own content prevents a reliable conclusion and is recorded as
`not-established` instead, so a receipt can never misrepresent *why* a
rehearsal failed.

### 7.2 Receipt fields

`build_redacted_handover_receipt(input, expected, actual)` derives a
**redacted** receipt (`HandoverVerificationReceipt`) that binds:

| Field | Meaning |
|---|---|
| `contract_version` | evidence contract version; must equal `EVIDENCE_CONTRACT_VERSION` |
| `rehearsal_id` | original rehearsal / object number |
| `artifact_version`, `artifact_digest` | version and digest of the handed-over artifact |
| `isolation_session` | isolation session identifier |
| `source_identities` | per-source identity: physical source, role label **derived** from the physical source, artifact digest (never a private path) |
| `authorization_version`, `deletion_decision_version` | decision versions the list was frozen under |
| `recipient_id` | recipient identity |
| `expected_list_digest`, `actual_read_list_digest` | digests of the frozen list and of the read-back detail |
| `conclusion` | `multiset-equal`, `multiset-differing`, or `not-established` |
| `valid_until_epoch_secs` | validity deadline |
| `redacted` | must be `true` |
| `verifier_id` | independent verifier identity |
| `proves_historical_continuity` | always `false` |
| `grants_disclosure_or_migration` | always `false` |

The receipt content is bound by `HandoverVerificationReceipt::recompute_digest()`
(domain `capture-origin/handover-receipt/v1`).

The builder **recomputes the comparison inside itself** from the exact
originals it binds, so a comparison produced for another pair of lists can
never be reused to obtain a `multiset-equal` receipt. It returns
`Result<HandoverVerificationReceipt, HandoverReceiptBuildError>` and refuses to
produce a receipt at all when:

* a required identifier (rehearsal, artifact version, isolation session,
  decision versions, recipient, verifier, frozen-list author) is blank;
* a digest field (artifact digest, list digests, per-source artifact digests,
  per-line record content digests) is not a canonical lowercase 64-character
  SHA-256 hex digest;
* a redacted identity field carries a filesystem path (Unix or Windows);
* the submitted originals violate the shared mandatory evidence contract
  (`HandoverReceiptBuildError::EvidenceInvalid`); the builder derives this typed
  error from the `EvidenceIdentityInvalid` findings of the **single** shared
  comparison it computes, so the mandatory evidence contract is never applied
  twice during a successful construction;
* a shared metadata field (rehearsal, recipient, authorization version,
  deletion decision version) disagrees with the retained originals;
* the delivered physical sources are not covered exactly once by the submitted
  source identities. Coverage is computed over the **union** of the frozen list
  and the read-back detail, so an unexpected delivered source can never be
  omitted from the receipt's source identity list.

### 7.3 What a receipt never proves or grants

A handover receipt proves **only** that the recipient's actually read per-source
detail equals the independently frozen returnable list for one rehearsal. It
does **not** prove historical continuity, it does **not** grant disclosure
rights, and it does **not** grant migration rights. Both flags are part of the
receipt precisely so that a re-check rejects a receipt that claims otherwise.

### 7.4 Re-check method

A retained receipt is re-checked against the **independently retained receipt
evidence** (`RetainedReceiptEvidence`) and the retained originals. The
retention is a **two-phase** operation, and the reference must never be
re-derived from the receipt that is being re-checked.

**Phase 1 — issuance.** Immediately after the receipt is produced, capture the
evidence and persist it in the independent retention store. The receipt itself
is handed to the release gate; the evidence stays outside it.

```rust
use libra_core::storage::capture_origin::{
    RetainedReceiptEvidence, build_redacted_handover_receipt,
};

// At issuance: capture and independently persist the evidence.
let receipt = build_redacted_handover_receipt(&input, &frozen_list, &read_receipt)?;
let retained = RetainedReceiptEvidence::of(&receipt);
retention_store.persist(&receipt.rehearsal_id, &retained)?; // out-of-repo store
```

**Phase 2 — re-check.** Later, retrieve the previously persisted evidence and
compare it with the receipt in hand. The evidence is **retrieved**, never
recomputed from the receipt under review:

```rust
use libra_core::storage::capture_origin::recheck_handover_receipt;

// At re-check: retrieve the evidence captured at issuance.
let retained = retention_store
    .load(&receipt.rehearsal_id)
    .expect("independently retained receipt evidence");
let findings = recheck_handover_receipt(
    &receipt,
    &retained,
    &frozen_list,
    &read_receipt,
    now_epoch_secs,
);
```

> **Never** write `RetainedReceiptEvidence::of(&receipt)` inside the re-check.
> Deriving the reference from the receipt under review makes the integrity
> comparison self-referential: a changed artifact metadata field or an extended
> validity deadline would be accepted, because the reference would change with
> it. The evidence must come from the store that captured it at issuance.

The re-check repeats the **full** mandatory evidence contract on the retained
originals (section 7.1) in addition to comparing the receipt, so a receipt can
never be re-validated against originals that the standalone comparator would
have rejected. The contract runs exactly once per public operation, inside the
shared comparison, so evidence defects are reported once and never duplicated.

The re-check rejects the receipt when any of the following no longer holds:

* the recomputed receipt digest differs from the independently retained receipt
  digest;
* any receipt field — contract version, rehearsal, artifact version, artifact
  digest, isolation session, source identities, decision versions, recipient,
  both list digests, the precise conclusion, the **original** validity deadline,
  or the verifier identity — differs from the retained original;
* a receipt identity field is blank, carries a filesystem path, or is not a
  canonical digest, or the delivered sources are not covered exactly once over
  the union of the frozen list and the read-back detail;
* the retained originals violate the shared mandatory evidence contract
  (`EvidenceIdentityInvalid`);
* the frozen list or the read-back detail no longer matches its own digest;
* the multiset difference is no longer empty (missing, unexpected, differing
  occurrence counts, or an occurrence total that overflows);
* the recipient did not sign, or the detail was not read back from the
  handed-over artifact;
* the rehearsal, recipient, authorization version, or deletion decision version
  no longer matches the retained originals;
* the validity period has elapsed;
* the receipt is not marked as redacted;
* the receipt claims historical continuity or disclosure / migration rights;
* the recorded conclusion is not exactly the conclusion the retained originals
  still support — in **both** directions: an equal multiset recorded although
  the re-check found differences (stale receipt — re-verify, then re-issue), and
  a differing or unestablished conclusion recorded although the re-check
  establishes equality.

Evidence that becomes invalid must be withdrawn and re-verified before it is
signed again. An invalidated receipt stops being usable; it never silently
expires into a permission.

## 8. Verification commands

```sh
cargo nextest run --no-tests=fail -p libra-core --no-default-features \
  --features storage-sqlite --lib sqr169_
cargo nextest run --no-tests=fail -p libra-core --no-default-features \
  --features storage-redb,storage-queue --lib sqr169_
cargo nextest run --no-tests=fail -p libra-core --no-default-features \
  --features storage-sqlite,storage-redb,storage-queue --lib sqr169_
```

The manual check for the approved handover group (real signed legacy version,
isolated facility, recipient read-back) is an external release-day rehearsal and
is tracked as deferred; see section 9.

## 9. Deferred external prerequisites

The following are **not** performed by this card and must never be fabricated:

* `DEP-SQR-04` — real signed legacy packages and their independent signature
  verification basis for the four platforms.
* `DEP-SQR-05` — copy and inventory ledgers, plus the separate approval of the
  managed return rehearsal.
* `DEP-SQR-10` — the isolated host, preservation area, and recipient read-back
  environment.
* `SQR-75` — preparation conditions for the independently verifiable legacy
  SQLite sample; `SQR-454` — the audit snapshot of authorized inventory
  classification and per-item feasibility.
* `SQR-104` — the independent registration procedure that produces real new
  generations of the continuous witness. This verifier only checks submitted
  fixed samples.

## 10. Documentation and compatibility impact (ER-06 / ER-06a)

* `docs/development/internal/storage-migration-approval.md` — this file
  (delivered in this card).
* `docs/commands/*.md`, `docs/commands/zh-CN/*.md`, `COMPATIBILITY.md`,
  `docs/error-codes.md`, and the adjacent website documentation: **N/A**. This
  card adds an internal read-only verifier that is not reachable from any
  command, changes no user-visible behaviour, adds no flag, output, error code,
  configuration key, or storage format, and enables no production flow.
