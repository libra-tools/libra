# `libra update-ref`

Safely update, create, or delete `HEAD`, `refs/heads/*`, `refs/tags/*`, or
`refs/remotes/*` with an optional compare-and-swap — a focused subset of
`git update-ref`. The ref read, compare-and-swap check, write/delete, and
reflog entry all execute inside a single authoritative transaction (or atomic
Redb CAS write), so a failed compare-and-swap rolls everything back atomically.

## Synopsis

```
libra update-ref [-m <reason>] [--no-deref] <ref> <newvalue> [<oldvalue>]
libra update-ref -d [-m <reason>] [--no-deref] <ref> [<oldvalue>]
libra update-ref --stdin [-z] [--no-deref] [-m <reason>]
```

## Description

`update-ref` points `<ref>` at `<newvalue>` (creating the ref if it does not
exist), or deletes it with `-d`. The optional `<oldvalue>` is a
**compare-and-swap** guard:

- an object id or revision — the ref must currently point there, or the command
  fails;
- `0000…0000` (the all-zero id) for create/update — the ref must **not** already
  exist (create-only).

When `<oldvalue>` is omitted, the ref is created or overwritten unconditionally.
Zero old values have command-specific delete semantics: argv `-d <ref> 0000…0000`
performs no CAS and succeeds for both existing and missing refs, while stdin
`delete <ref> 0000…0000` is rejected with exit `128` and `delete <ref>: zero
<old-oid>` whether the ref exists or not. An empty or omitted stdin delete old
value is different from an explicit zero and performs no CAS.

### Supported reference namespaces

- **`HEAD`**:
  - Attached `HEAD` dereferences to the current branch (`refs/heads/<branch>`),
    moves that branch tip while keeping `HEAD` symbolic, enforces branch
    `protect`/`archive` and cross-worktree checkout guards atomically, and
    writes both the current branch reflog and the worktree-scoped `HEAD`
    reflog with the same `-m` reason.
  - Detached `HEAD` updates only the current worktree's `HEAD` commit and
    writes its worktree-scoped `HEAD` reflog without affecting other worktrees.
  - `--no-deref HEAD`, stdin `option no-deref` on `HEAD`, `-d HEAD` / stdin
    `delete HEAD`, and creating an unborn `HEAD` target are supported (`RBT-02`,
    closing `DEFER-UR-03`): `--no-deref HEAD <oid>` detaches `HEAD` directly
    without moving the previously attached branch, `-d HEAD` / `delete HEAD`
    dereferences attached `HEAD` (or deletes detached `HEAD` under `--no-deref`),
    and updating an unborn `HEAD` creates its target branch.
- **`refs/heads/<branch>`**: local branch commit CRUD/CAS with `protect`/
  `archive` and cross-worktree checkout guards.
- **`refs/remotes/<remote>/<branch>`**: remote-tracking branch commit CRUD/CAS
  (argv and `--stdin`). Slash-containing branch names (for example
  `refs/remotes/slip-remote/slip/feature`) and unconfigured remotes are
  accepted; local branch `protect`/`archive`/checked-out guards do not apply.
- **`refs/remotes/<remote>/HEAD`**: supports both direct detached remote `HEAD`
  CRUD/CAS and dereferencing / `--no-deref` operations on symbolic remote
  `HEAD` rows (`RBT-02`, closing `DEFER-UR-04` and `DEFER-UR-06`). Direct
  detached remote `HEAD` entries are also visible in `branch -r`/`-a`,
  `show-ref`, and `for-each-ref`.
- **`refs/tags/<tag>`** (including `refs/tags/HEAD`): CRUD/CAS (argv and
  `--stdin`) pointing at any existing object (commit, annotated tag, tree, or
  blob) while preserving the original object id verbatim (`cat-file -t`
  retains the object's type), including malformed or dangling tag objects when
  the object itself exists in the object store (`RBT-02`, closing `DEFER-UR-07`).
- **Arbitrary `refs/*` namespaces (`RBT-02`, closing `DEFER-UR-02`)**: custom
  namespaces such as `refs/notes/*` (synchronized with notes storage),
  `refs/prefetch/*`, `refs/bundle/*`, and `refs/odd/*` are supported for
  argv and `--stdin` CRUD/CAS and enumerated by `for-each-ref`.
- **Writable worktree-scoped pseudo-refs (`RBT-02`, closing `DEFER-UR-01`)**:
  `ORIG_HEAD`, `CHERRY_PICK_HEAD`, `MERGE_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`,
  and `FETCH_HEAD` support atomic worktree-scoped create/update/delete/CAS.
- **Stdin `symref-*` commands & C-style quoting (`RBT-02`, closing `DEFER-UR-05`)**:
  `--stdin` supports `symref-update`, `symref-create`, `symref-delete`, and
  `symref-verify` as well as Git C-style quoted tokens on non-`-z` input.

Every successful update writes an `update-ref` reflog entry for the ref. When
its effective target is the branch named by an attached `HEAD`, the same reason
is also written to that worktree's `HEAD` reflog. This includes direct updates
of the current branch (with or without `--no-deref`) and updates dereferenced
through another symref. In contrast, `--no-deref` on a symref replaces that
symref itself and does not add branch or `HEAD` entries. Detached `HEAD` never
gains an entry for a direct branch update.
The `<oldvalue>` you pass for the compare-and-swap is **never** recorded in the
reflog message; only the actual before/after object ids are.

### Batch transactions (`--stdin`)

`--stdin` reads Git's batch protocol, one command per line. With `-z` the
command's **arguments** are separated by NUL instead of whitespace — the
command word and the ref stay in one space-separated field, so a value may
contain spaces without quoting:

```text
create <ref> NUL <newvalue> NUL
update <ref> NUL <newvalue> NUL <oldvalue> NUL
delete <ref> NUL [<oldvalue>] NUL
verify <ref> NUL [<oldvalue>] NUL
```

(`-z` differs from `ls-files -z` / `status --porcelain -z`, where NUL
terminates whole records.)

- `update <ref> <newvalue> [<oldvalue>]` — update with optional CAS;
  under `-z` the `<oldvalue>` field is required;
- `create <ref> <newvalue>` — create-only (the ref must not exist);
- `delete <ref> [<oldvalue>]` — delete with optional CAS; `delete HEAD`
  dereferences an attached `HEAD`, or deletes detached `HEAD` under
  `option no-deref`;
- `verify <ref> [<oldvalue>]` — assert the current value without writing;
- `option no-deref` — accepted on non-symbolic refs; on `HEAD` and symbolic
  remote HEADs, operates on the symref itself instead of dereferencing it
  (`option deref` remains an unknown option, exit `128`);
- `start` / `prepare` / `commit` / `abort` — Git's transaction protocol.

Every update in the batch applies atomically: a CAS mismatch, an invalid
command, two updates of the same ref (including `HEAD` aliasing the current
branch `refs/heads/<current>`, reported as
`multiple updates for 'refs/heads/<branch>' (including one via symref 'HEAD') are not allowed`),
a malformed/dangling tag target, or an out-of-scope ref leaves every ref and
reflog byte-identical. Both `prepare` (read-only preflight, never printing
`prepare: ok` on failure) and `commit` (inside the authoritative write
transaction before any write) enforce canonical alias deduplication and
preconditions. The `start`/`prepare`/`commit`/`abort` commands print
`<cmd>: ok` on stdout as they are processed (like Git); `abort` applies
nothing. On Unix, a `commit` whose stdout is a pipe with no reader left fails
with exit code `128` before the transaction commits. An `-m <reason>` applies
to every ref the batch updates.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `-d`, `--delete` | Delete the ref instead of updating it. `-d HEAD` dereferences an attached `HEAD`, or deletes detached `HEAD` under `--no-deref`. | `libra update-ref -d refs/heads/old` |
| `-m <reason>` | Reflog reason recorded with the update. | `libra update-ref -m "reset tip" refs/heads/main <oid>` |
| `--create-reflog` | Accepted as a Git compatibility no-op: Libra always writes reflog entries on successful ref updates and does not expose a separate reflog toggle engine. | `libra update-ref --create-reflog -m "reason" HEAD <oid>` |
| `<newvalue>` | The new object, as an object id or revision expression (omit with `-d`). | `libra update-ref refs/heads/main HEAD~1` |
| `<oldvalue>` | Expected current value for a compare-and-swap, as an id or revision. Zero means must-not-exist for create/update, no CAS for argv delete, and is rejected for stdin delete. | `libra update-ref -d refs/heads/topic HEAD` |
| `--stdin` | Read a batch of `update`/`create`/`delete`/`verify`/`option`/`start`/`prepare`/`commit`/`abort` commands from stdin; all updates commit atomically. | `printf 'create refs/heads/x <oid>\n' \| libra update-ref --stdin` |
| `-z`, `--null` | With `--stdin`, separate the command's arguments with NUL (so values may contain spaces, e.g. `:/fix bug`). | `libra update-ref -z --stdin` |
| `--no-deref` | Accepted on non-symbolic refs; on `HEAD` and symbolic remote HEADs, operates on the symref itself instead of dereferencing it. | `libra update-ref --no-deref refs/heads/x <oid>` |
| `--json` / `--machine` | Structured output: `{ ref, old, new, deleted }` (stdin: `{ refs, committed }`). | `libra --json update-ref refs/heads/main <oid>` |

A symbolic value (`ref:refs/heads/…`) and the null object id as `<newvalue>` are
rejected — use `symbolic-ref`, or `-d` to delete.

### Revision expressions in `<newvalue>` and `<oldvalue>`

`<newvalue>` goes through Libra's unified bounded revision resolver, so branch
names, tags, `HEAD`, parent/ancestor navigation (`HEAD^`, `HEAD~2`), and
abbreviated object ids all work.

- For `HEAD`, `refs/heads/*`, and `refs/remotes/*`, there is **no implicit
  peel**: the resolved object must itself be a commit. A lightweight tag points
  to a commit and is accepted; a bare annotated tag is refused with
  `LBR-CLI-003` — peel it explicitly (`v1.0^{commit}`).
- For `refs/tags/*`, any existing valid commit, annotated tag, tree, or blob
  object is accepted and stored verbatim without peeling. Large valid
  remote-only blobs/trees (`> 4 MiB`) are verified via streaming hash probing
  without buffering, while oversized (`> 1 MiB` single tag / `> 4 MiB` chain),
  cyclic, over-deep, malformed, or dangling tag objects are rejected.
- `<oldvalue>` uses the same bounded resolver with **no object-type check**: it
  states what the ref currently points at and is compared verbatim. For
  create/update, the all-zero id means "must not exist"; the delete-specific
  exceptions are described above.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The ref(s) were updated, created, verified, or deleted. |
| `128` | Not inside a repository, invalid/unsupported argv ref, unresolvable/invalid `<newvalue>`, compare-and-swap mismatch, duplicate ref / `HEAD` alias, policy or cross-worktree refusal, or storage error. |
| `129` | Invalid `--stdin` ref or namespace (`LBR-CLI-003`); entire batch left untouched. |

## Examples

```bash
# Move HEAD (updates attached branch and writes both HEAD and branch reflogs)
libra update-ref HEAD <oid>

# Point a branch at a specific commit with compare-and-swap
libra update-ref refs/heads/main <newoid> <oldoid>

# Create a branch only if it does not already exist
libra update-ref refs/heads/topic <oid> 0000000000000000000000000000000000000000

# Create or update a tag preserving its original object id (commit, tag, tree, or blob)
libra update-ref refs/tags/v1.0 <oid>

# Update a remote-tracking branch (including slash-containing branch names)
libra update-ref refs/remotes/origin/main <oid>
libra update-ref refs/remotes/slip-remote/slip/feature <oid>

# Create or update a direct Detached remote HEAD
libra update-ref refs/remotes/origin/HEAD <oid>

# Delete a branch ref, optionally guarded by its current value
libra update-ref -d refs/heads/old
libra update-ref -d refs/heads/old <oldoid>

# Compatibility no-op --create-reflog with reflog reason
libra update-ref --create-reflog -m "automated update" HEAD <oid>
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Update `HEAD` (attached/detached) | `libra update-ref HEAD <oid>` | `git update-ref HEAD <oid>` |
| Update branch / tag / remote ref | `libra update-ref <ref> <oid>` | `git update-ref <ref> <oid>` |
| Compare-and-swap | `libra update-ref <ref> <new> <old>` | `git update-ref <ref> <new> <old>` |
| Delete a ref (non-`HEAD`) | `libra update-ref -d <ref>` | `git update-ref -d <ref>` |
| Atomic batch transactions | `start`/`prepare`/`commit`/`abort` protocol | `start`/`prepare`/`commit`/`abort` protocol |
| `--create-reflog` | Accepted compatibility no-op (always writes reflogs) | Forces reflog creation |

Wave AC (`RBT-02`) closed all #479 `DEFER-04` and `DEFER-UR-01..07` items:
writable worktree-scoped pseudo-refs, arbitrary `refs/*` namespaces (including
`refs/notes/*` sync), `HEAD` edge operations (`--no-deref HEAD`, `-d HEAD`,
unborn `HEAD`), symbolic remote `HEAD` deref/`--no-deref`, `--stdin`
`symref-*` commands and C-style quoting, direct detached remote `HEAD`
visibility across `branch`/`show-ref`/`for-each-ref`, and malformed/dangling
tag refs whose object exists in the store.
## Wave AE Notes (`CSN-03`, `PLM-01`)

- Supports `refs/replace/*` and dynamic `GIT_REPLACE_REF_BASE` ref updates synchronized with `libra replace` (`CSN-03`).
- Handles C-style quoted path/ref tokens (including escaped LF) in `--stdin` transactions (`PLM-01`).

## Wave AG Notes (`CFP-19`)

- Persists arbitrary `refs/*` custom namespaces (for example `refs/pull/42/head` and `refs/bundles/*`) in `generic_reference` across both SQLite and pure-Redb backends, advertised in local fetch and pruned cleanly (`TC-1382`, `TC-1384`).

## Wave AH Notes (`LSD-15`)

- **Custom replace ref namespaces (`#960`)**: supports creating, updating, and deleting loose replace refs across `refs/replace/*` and custom `GIT_REPLACE_REF_BASE` / `refs/replace*/*` namespaces (including `--stdin` cleanup pipelines from `for-each-ref 'refs/replace*/**'`).
