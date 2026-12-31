# `libra fetch`

Download objects and update remote-tracking refs from another repository.

## Synopsis

```
libra fetch [OPTIONS] [<repository> [<refspec>...]]
```

## Description

`libra fetch` contacts a remote repository, negotiates which objects the local store is
missing, downloads them as a pack file, indexes the pack, and updates the corresponding
remote-tracking refs (e.g. `refs/remotes/origin/main`). It never modifies the working
tree or the current branch -- use `libra pull` or `libra merge` for that.

When invoked with no arguments, it fetches from the current branch's configured upstream. A configured local upstream (`branch.<name>.remote=.`) is refused before any network or `FETCH_HEAD` write (`LBR-CLI-003`, exit 129); Git 2.54 `fetch` can operate on a local upstream — that support is deferred to [issues/480 HP-16](https://github.com/libra-tools/libra/issues/480). An explicit repository argument `.` keeps the existing `remote '.' not found` path.
When `--all` is given, every configured remote is fetched in sequence, except remotes with `remote.<name>.skipFetchAll = true` (which are skipped by `--all` / `fetch.all=true` while remaining fetchable when explicitly named via `libra fetch <remote>`). When a specific
`<repository>` is named, only that remote is contacted. An optional `<refspec>` selects
one source ref and may map it to an exact local destination (`<src>:<dst>`). When no
explicit refspec is given, `remote.<name>.fetch` entries are honored; if none exist,
all advertised branches use the default `refs/remotes/<name>/*` mapping.

A `<repository>` may also be an anonymous local repository spec — a `file://` URL,
absolute path, or a relative path such as `.` — which fetches into `FETCH_HEAD`
only (no tracking ref, no `remote.*` config), matching Git's unnamed-remote
transport. A local Git source may be the worktree root, its `.git` directory, or
the `.git` gitfile of a separate-gitdir worktree. The same forms work in
`remote.<name>.url`. Libra opens that source read-only, including relative `gitdir:`
pointers resolved from the gitfile, and imports only the required objects into
the destination. An anonymous fetch writes `FETCH_HEAD` (and any explicit
refspec destination), not remote-tracking refs; it leaves the destination index
and worktree unchanged and never converts the source to `.libra`.

A command-line refspec's destination is completed the way Git's `get_local_ref`
does: `refs/…` is kept, `heads/`, `tags/` and `remotes/` gain a `refs/` prefix, and
anything else becomes `refs/heads/<name>` (so `main:origin` writes `refs/heads/origin`).
An anonymous fetch (a path, `./dir`, or a bare repository directory name) writes that
explicit destination; without a destination it still writes only `FETCH_HEAD`.
`refs/tags/…` destinations are supported: a tag source writes the tag object there, while a branch destination receives the peeled commit. A short source resolves a branch first, then a tag, then an advertised full object id.

A bare directory name is resolved as an anonymous local repository when it is not a
configured remote and it names a Libra repository: the current directory is checked
first, then its parent (a sibling repository). The fetch then behaves exactly like
`libra fetch ./<dir>` — it writes only `FETCH_HEAD`, creates no remote-tracking refs
and no `remote.<name>` configuration. In `--json`, an anonymous fetch reports the
path/URL in `remotes[].remote` and omits `remotes[].name`. A name that is neither configured nor a Libra
repository still fails with `remote '<name>' not found` (`LBR-CLI-003`).

A configured remote name always wins over a same-named directory. A requested
remote ref that does not exist reports
`couldn't find remote ref
<name>`, matching Git.

Fetch supports SSH, HTTPS, local file, Git v2 bundle files, and `git://`
transports. A remote URL that points at a bundle is re-read on every fetch
(including `--prune` and `--dry-run`). When `remote.<name>.fetch` is
`+refs/*:refs/*` (a `--mirror` clone), fetch updates those refs in place and
`--prune` deletes mirrored refs the source no longer advertises. Vault-backed
SSH keys are loaded automatically when configured via `vault.ssh.<remote>.privkey`.

## Global Config Schema Guard

Configuration schema compatibility is role-scoped. Before `libra fetch` trusts
configuration, it inspects GlobalConfig and SystemConfig metadata read-only. A
future configuration schema or an unregistered/mismatched migration receipt
fails closed with `LBR-CONFIG-001` when that scope is required. Known
Repository-only receipts, including `2026090801` in the current manifest, do
not make a configuration store future; its supported values remain readable.
The configuration-owned legacy-reader barrier is recognized by this build;
see [configuration compatibility](config.md#configuration-schema-compatibility).

Global configuration uses `LIBRA_CONFIG_GLOBAL_DB` or the XDG configuration
directory (`$XDG_CONFIG_HOME/libra/config.db`, defaulting to
`<home>/.config/libra/config.db`), falling back to the legacy
`<home>/.libra/config.db` until it is migrated;
system configuration uses `LIBRA_CONFIG_SYSTEM_DB` or `/etc/libra/config.db`.
Complete process/repo-local storage settings can make GlobalConfig unnecessary
(`cloud` must also satisfy its D1 settings). They do not prove that SystemConfig
defaults are unnecessary. Diagnostics identify the affected scope, ledger and
version without printing configuration values or untrusted receipt names.

Keep the current binary, its installation directory, all configuration stores,
state files and repositories unchanged. Confirm the original installation source,
then ask a trusted Libra support channel for a separately approved version change
or recovery. No install command is published for this state.
Do not delete or edit SQLite receipts manually. Use `--offline` or
`LIBRA_READ_POLICY=offline` / `LIBRA_READ_POLICY=local` only for intentional local-only object access;
these modes warn and are not authorization for remote synchronization.

On a normal fetch, when `LIBRA_STORAGE_TYPE` is `s3` or `r2`, Libra checks the
remaining object-storage settings before it updates refs or installs a pack.
An unreadable setting, an empty bucket, an empty access key or secret, or an
endpoint that is not a URL fails with `LBR-IO-001` and reports only the
setting name. An unset bucket, endpoint, region, key, secret, allow-http flag,
threshold, or cache size keeps its existing default. The same check applies to
`pull` and `clone`. `fetch --dry-run` returns before resolving object storage,
so it skips these storage-setting checks; the separate global-config schema
guard still runs before command dispatch.

A readable unset type, including a missing global configuration file, stays
on the historical local path. If the repository database cannot be read, or
its resolver worker exits before returning the `LIBRA_STORAGE_TYPE` result,
`fetch`, `pull`, and `clone` fail with `LBR-IO-001` before installing a pack
and report only `LIBRA_STORAGE_TYPE`. A repository database held by another
writer is retried for about 5 seconds in total per process; when lock contention
exceeds that budget, Libra returns a busy-repository `LBR-IO-001` error naming
the busy repository database and any pending object-index repair queue (never
misreporting `LIBRA_STORAGE_TYPE`). Similarly, database errors during remote
resolution in `fetch` propagate as `LBR-IO-001` instead of being swallowed into
`no configured remote`. Non-cloud commands log transient object-index repair
drain warnings at debug level, while `cloud` commands stay fail-closed
(`LBR-IO-002`). If the repository
has no type but the global config store is unreadable, object commands that
initialize storage stay on the historical local path so existing objects can
still be read.

An unsupported future global schema is subject to the command-level schema
guard: `fetch`, `pull`, and `clone` fail closed before local storage fallback
when they may need global storage configuration. They can continue with a
warning when local-only read policy is active or process/repository settings
prove global storage configuration is unnecessary. A type other than `s3` or
`r2`, including `gcs`, fails with `LBR-IO-001`. `ClientStorage::init` rejects
unsupported storage types without building writable local storage. The exact
value `LIBRA_STORAGE_TYPE=local` remains a warning-only case for
`ClientStorage::init`; normal `fetch`, `pull`, and `clone` reject that exact
value.

In text output, object commands using the local fallback print a `Warning:`
line on stderr for an unreadable-global-store degrade, the
`LIBRA_STORAGE_TYPE=local` warning, or its empty-bucket warning, without
triggering `--exit-code-on-warning`. Under `--json`/`--machine`, those messages
go into the invocation's warning buffer instead; the flag exits 9
(`LBR-WARN-001`). Structured `status` preflight lists the `local` and
empty-bucket warnings. It fails closed if its own required config lookup
cannot read the global store, so that lookup failure is not a preflight
warning.

### Prune config defaults (`fetch.prune`, `remote.<name>.prune`)

When neither `--prune`/`-p` nor `--no-prune` is given, Libra resolves the prune
behavior from Git-compatible config defaults, per remote: `remote.<name>.prune`
first, then `fetch.prune`, each read through the local → global → system cascade
(case-insensitive keys; encrypted local/global values are decrypted; legacy rows
are honored; an unreadable system scope is skipped). When neither
key is set the built-in default is `false` — the same shipped default as Git.
CLI flags always win over config.

An invalid value fails closed with `LBR-CLI-002` and an unreadable local/global
scope with `LBR-IO-001`, in both cases **before the fetch touches the network**
(with `--all`, every remote's prune mode is validated before the first fetch),
so a bad config can never produce a fetch whose prune semantics silently
diverge from what was configured. An unsupported global schema is skipped for
these defaults with one deduplicated warning only when dispatch proves Global
storage config unnecessary. The dispatch guard fails `fetch` closed with
`LBR-CONFIG-001` when it requires unsupported Global config, or when System
has a future/unregistered receipt; Global credential overrides do not bypass
System defaults. Known Repository receipts and valid barriers remain readable.

### Fetch refspecs

Short source names such as `main` mean `refs/heads/main` and default to
`refs/remotes/<remote>/main`. Full mappings and the common wildcard form are supported:

Explicit tag sources are supported (`refs/tags/v1` or the short name `v1`): a tag
destination stores the tag object, a branch destination stores its peeled commit;
`pull` integrates the peeled commit. Short sources prefer a branch over an equally
named tag, and fall back to an advertised full object id when neither exists.

```bash
libra fetch origin refs/tags/v1:refs/tags/v1
libra fetch origin refs/tags/v1:refs/heads/from-tag
libra fetch origin refs/heads/main:refs/remotes/origin/release
libra config set --add remote.origin.fetch \
  +refs/heads/*:refs/remotes/origin/*
```

A source-side negative refspec has the form `^<pattern>`, where the pattern is
exact or contains one `*`. Any number of negatives may be mixed with positive
refspecs. Libra expands every positive first, then applies every negative to the
advertised **source** names, so argument order does not change the selection:

```bash
libra fetch origin \
  '+refs/heads/*:refs/remotes/origin/*' \
  '^refs/heads/alternate' '^refs/heads/topic-*'
```

Negatives have no destination and cannot be forced with `+`. They match full
advertised source names rather than local destinations, and short negatives are
not DWIM-expanded: `^alternate` is accepted but does not match
`refs/heads/alternate` (Git 2.52.0 behaves the same). Use
`^refs/heads/alternate` or a full single-`*` source pattern to exclude a branch.
A full 40-hex SHA-1 object ID is valid as a positive source but is rejected as an
invalid negative refspec before discovery or any object/ref write. Negative
filtering precedes duplicate-destination validation, so an excluded wildcard
source cannot conflict with another positive source for the same destination.

`remote.<name>.fetch` may contain positive and negative values. Repeatable
`fetch.negativeRefSpec=^<pattern>` values add negatives to configured/default
fetches and must themselves be negative; this key is an Issue #1265 Libra
extension, not a key honored by Git 2.52.0. An explicitly requested command-line
source overrides configured negatives, while explicit command-line negatives
filter explicit positives.

Excluded sources are removed before object wants, tracking-ref updates, and
`FETCH_HEAD` records. With default tag handling, a negative-only fetch succeeds
without downloading selected objects, writing remote-tracking refs, or
auto-following tags, and writes an empty `FETCH_HEAD` unless `--dry-run` or
`--no-write-fetch-head` applies. An independent all-tags selection through
`--tags` or `remote.<name>.tagOpt=--tags` still applies. With `--set-upstream`,
a negative-only fetch warns that exactly one branch is required and writes no
branch upstream configuration. Fetch pruning and `remote prune` preserve
destinations whose reverse-mapped sources are excluded, even after those
sources disappear; a configured negative-only mapping preserves that remote's
existing tracking set.

Explicit refspecs override configured mappings. A bare source such as `fetch origin dev`
still downloads that ref and records it in `FETCH_HEAD`, but when `remote.<name>.fetch`
is already set and does not map `dev`, no new remote-tracking branch is created
(matching a single-branch clone; issues/474 CL-05). `remote add -t` and `remote
set-branches` write concrete `remote.<name>.fetch` values that later fetches now enforce.
Config variable names are case-insensitive, so spellings such as
`remote.origin.Fetch` are honored. Destinations may be `refs/heads/*`, `refs/remotes/<remote>/*`, or another legal `refs/*` name such as `refs/tags/*` (reserved `HEAD` is refused);
`+refs/*:refs/*` mirror refspecs also map other legal `refs/*` names.
Multiple destination updates, their reflogs, and `refs/remotes/<name>/HEAD` are committed
in one SQLite transaction; any rejected destination rolls back the complete ref update.
Non-fast-forward updates require `+` on that mapping or `--force`. Fetching into the
local branch checked out by any linked worktree is rejected (bare repositories with
`core.bare=true` skip that check). On a full fetch, a cached
remote HEAD is removed when the effective mapping no longer includes the remote's default
source branch. An explicit `refs/tags/…:<dst>` refspec fetches the tag object (and peeled commit); global tag auto-following remains controlled by `--tags` / `--no-tags`.

A `refs/tags/*` destination refspec (exact `refs/tags/<name>:refs/tags/<name>` or wildcard `refs/tags/*:refs/tags/*`) requires a `refs/tags/*` source; mapping a non-tag source such as `+refs/heads/main:refs/tags/x` is rejected with `LBR-CLI-002` (`a refs/tags/* destination requires a refs/tags/* source`). Creating a new tag is always allowed, while an existing tag is updated only by a forced refspec or with the force option (`+` or `--force`). Without `+` or `--force`, moving an existing tag is rejected atomically inside the ref transaction with `LBR-CONFLICT-002` and exit code `128` (`would clobber existing tag '<dst>' (requires '+' in the refspec or --force)`): no ref, `FETCH_HEAD`, or reflog is modified, though already-installed pack objects are retained (intentional difference from Git, which rejects per ref and exits `1`). If downgrading to a pre-CLN-01 binary on a repository whose `remote.origin.fetch` contains a `refs/tags/*` destination, clear it first with `libra config unset --all remote.origin.fetch`.

```bash
libra config fetch.prune true           # prune on every fetch
libra config remote.origin.prune false  # but never for origin
```

## Options

`--prefetch` preserves negative refspecs while filtering positive refspecs that
have no destination or whose source starts with `refs/tags/`. Each surviving
mapping keeps its source, becomes forced (`+`), and has its destination
rewritten by removing one leading `refs/` (if present) and then prefixing
`refs/prefetch/`; for example, `refs/remotes/origin/main` becomes
`refs/prefetch/remotes/origin/main`.

If no positive refspec remains, including a configured or explicit tag-only
selection, prefetch succeeds as an empty no-op and does not fall back to
fetching the remote's ordinary `HEAD`. The existing `--no-tags` behavior still
applies. This fetch flag does not make the separate `maintenance` `prefetch`
task equivalent.

`--no-write-fetch-head` updates objects and refs but leaves `FETCH_HEAD`
untouched (not created, not rewritten) for every form — single remote, `--all` and
`--multiple` — and omits `-> FETCH_HEAD` plan lines in non-dry-run human output.
`--write-fetch-head` undoes it (the last flag wins), and `--dry-run` always
suppresses writing the file while still reporting planned `-> FETCH_HEAD` lines
on stderr (even when combined with `--no-write-fetch-head`).

With several remotes (`--all`, `--multiple` or `fetch.all`), one failing remote no
longer aborts the run: the others are still fetched (their refs, objects,
`FETCH_HEAD` records, pack `.keep` pin release, and human/porcelain output are
preserved) and each failure prints
`error: could not fetch '<remote>' (exit code: <n>)`; the command then fails as a
whole with the first failure's stable code. Configuration errors still fail closed
before any transfer.

`fetch.all=true` makes a bare `libra fetch` behave like `--all`; an explicit
`<repository>` always overrides it. `--no-all` undoes `--all` (last flag wins) and
returns to the default remote for the current branch.

`--multiple`/`-m` treats every positional argument as a remote name: each listed
remote is fetched in order (an unknown name refuses the whole command with
`LBR-CLI-003` before any transfer). `FETCH_HEAD` is truncated first unless
`--append` is given, then appended in remote order. `--jobs`/`-j <n>` is accepted
for Git parity — Libra fetches the remotes serially, so the value only shapes the
`preparing to run up to <n> tasks` line written to an absolute `GIT_TRACE` path
(`0` resolves to the CPU count, absent/negative to 1).

A refspec destination may live in any `refs/<namespace>/...` (for example
`+refs/heads/*:refs/rd/*`), not just `refs/heads/` and `refs/remotes/<remote>/`.
Such refs are listed by `show-ref` and resolve through `rev-parse`. A
`refs/remotes/<name>/...` destination whose `<name>` is not a configured remote is
stored under its full name (so it stays visible) rather than as a
remote-tracking row. `refs/tags/*` destinations remain refused, and the reserved
`refs/heads/HEAD` / `refs/remotes/<remote>/HEAD` names stay rejected.

Several refspecs may be given in one invocation (`libra fetch origin left right`).
Every refspec is parsed before anything is fetched. Positive refspecs are expanded
in command-line order, all negatives then filter the combined set regardless of
position, and `FETCH_HEAD` records the surviving positives in their original order.
Refs selected by a command-line
refspec are merge candidates and carry no `not-for-merge` marker; refs brought in
by the configured refspec or explicit `--tags` keep `not-for-merge`, while
auto-followed tags update `refs/tags/*` without writing `FETCH_HEAD` entries. `--json` reports the
refspec field as the space-joined list, and `--set-upstream` with more than one
refspec warns `multiple branches detected, incompatible with --set-upstream` and
writes no upstream.

A successful, non-`--dry-run` fetch runs the same auto-maintenance decision as
`libra gc --auto` once the command's maintenance lock is released: when it fires
(stderr line `Auto packing the repository for optimum performance.`) the fetched
packs are repacked; when it does not, fetch prints nothing extra. `--no-auto-gc`
disables that pass; `--dry-run` never triggers it. `pull` and `clone` do not run
auto-maintenance (intentional difference).

`remote.<name>.tagOpt` is read case-insensitively (`tagopt`, `tagOpt`, `TAGOPT`
all work): `--tags` fetches every tag, `--no-tags` fetches none, and any other
value (or no value) auto-follows only tags whose objects the fetch already
brought. An explicit `--tags`/`--no-tags` on the command line always wins.

With `--tags`, a fetched tag that collides with a local tag pointing at a
different object is reported as ` ! [rejected] <tag> -> <tag>  (would clobber
 existing tag)`: the local tag is kept, the other tags of the batch are still
written, and the fetch then fails as a whole with `LBR-CONFLICT-002`.
`--tags --force` moves such a tag instead (` t [tag update]`) . Without `--tags`
auto-follow never overwrites an existing local tag and never fails for it.

| Flag / Argument | Description | Example |
|-----------------|-------------|---------|
| `<repository>` | Remote name or URL to fetch from. When omitted, uses the current branch's upstream remote. | `libra fetch origin` |
| `<refspec>` | Source ref or exact `<src>:<dst>` mapping. Requires `<repository>`. When omitted, `remote.<name>.fetch` mappings are used, falling back to all remote branches. | `libra fetch origin refs/heads/main:refs/remotes/origin/release` |
| `-a`, `--all` | Fetch from every configured remote (skipping remotes with `remote.<name>.skipFetchAll = true`; explicit `libra fetch <remote>` still fetches them). Conflicts with `<repository>`. | `libra fetch --all` |
| `--depth <N>` | Limit fetching to the specified number of commits from the tip of each remote branch (shallow fetch). Network Git (`git://`), HTTP(S), and SSH servers must advertise the `shallow` capability; in-process local Git paths and local Libra remotes support `--depth` directly by computing true shallow boundaries and persisting `.libra/shallow` (`CFP-08`). | `libra fetch origin --depth 1` |
| `--unshallow` | Convert a shallow repository to a complete one: fetch the full history and drop the shallow boundary records. Supported for both Git remotes and local Libra sources (`CFP-08`), and combinable with `--filter <spec>` to convert a shallow clone into a partial clone (`R261209-02`); a repository without shallow history errors. | `libra fetch --unshallow origin main` |
| `--filter <spec>` | Omit objects from the fetched pack according to a partial-clone filter specification (`blob:none`, `blob:limit=<n>`, `tree:<depth>`, `object:type=<type>`, `sparse:oid=<spec>`, `combine:<f1>+<f2>`); repeatable and subject to source `uploadpack.allowfilter` / `uploadpackfilter.*` policy when configured (`R261209-02`). | `libra fetch --unshallow --filter=blob:none origin` |
| `--negotiation-tip <commit>` | Restrict the negotiation `have` set to commits reachable from the given commit or ref (repeatable). Accepted by the local transport, which computes the object difference from the narrowed set. A missing/unresolvable tip errors. | `libra fetch --negotiation-tip <oid> origin main` |
| `--tags` | Fetch every tag from the remote into the local `refs/tags/*` (overrides the default auto-follow and `remote.<name>.tagOpt`). | `libra fetch origin --tags` |
| `--no-tags` | Fetch no tags at all, not even tags reachable from fetched commits (overrides the default auto-follow). | `libra fetch origin --no-tags` |
| `--prefetch` | Preserve negatives; omit destination-less positives and positives with `refs/tags/*` sources, and force surviving destinations under `refs/prefetch/*` after stripping one leading `refs/`. Empty tag-only selections succeed without remote-HEAD fallback. Separate from maintenance prefetch. | `libra fetch --prefetch --no-tags origin` |
| `--no-auto-gc` | Do not run a repacking/gc pass after fetching. Accepted no-op for Git parity: Libra's fetch never triggers an automatic gc, so there is nothing to disable. | `libra fetch origin --no-auto-gc` |
| `--no-progress` | Do not show the progress meter (the "Receiving objects" spinner / remote progress) on stderr, matching `git fetch --no-progress`. | `libra fetch origin --no-progress` |
| `-p`, `--prune` | After the fetch, delete remote-tracking refs under `refs/remotes/<remote>/*` that are not live destinations of the effective configured refspec mapping. On a `--mirror` remote (`+refs/*:refs/*`), delete mirrored refs the source no longer advertises (locked short names such as `main` are skipped). A one-off explicit refspec retains the configured mapped destinations, ordinary advertised scope, and its selected destination. Deletions plus an audit reflog entry run in one transaction. Local branches, tags, `refs/remotes/<remote>/HEAD`, and other remotes are never touched on a non-mirror fetch. With `--dry-run`, stale refs are reported but not deleted. Overrides the `remote.<name>.prune` / `fetch.prune` config defaults. | `libra fetch origin -p` |
| `-P`, `--prune-tags` | Prune local tags the remote no longer advertises. Only effective together with `--prune` (or `--mirror`) and ignored when an explicit refspec is given; `--prune-tags` alone does nothing (Git parity). Honors `remote.<name>.pruneTags` / `fetch.pruneTags` config defaults when `--prune-tags` is not given. | `libra fetch origin --prune --prune-tags` |
| `--atomic` | Update all fetched refs atomically: any rejected (non-fast-forward) update rolls back every ref, reflog, and `FETCH_HEAD` write. Libra's fetch already updates refs in a single transaction, so this is accepted for Git parity and asserts the all-or-nothing behaviour. | `libra fetch --atomic origin` |
| `--no-prune` | Do not prune remote-tracking refs, overriding the `remote.<name>.prune` / `fetch.prune` config defaults (the built-in default is no pruning). `--prune`/`--no-prune` form a last-one-wins toggle: when both are given, the last on the command line wins (Git semantics). | `libra fetch origin --no-prune` |
| `--notes` | Also import the file-dependency graph (`refs/notes/deps`, lore.md 3.2) from the remote over a dedicated side-channel. Default OFF (Git never auto-fetches notes). v1 travels notes only from a **local Libra source**; a network or plain-Git remote emits an honest "not supported yet" warning and imports no graph (deferred, D17). Import union-merges into any local edges and re-validates every endpoint, and is per-note fault-tolerant (a malformed note, or one whose commit is absent locally, is skipped with a warning, never aborting the fetch). Persist the opt-in per remote with `remote.<name>.fetchNotesDeps=true`. | `libra fetch origin --notes` |
| `-f`, `--force` | Allow non-fast-forward updates and overwrite (clobber) a local tag that points elsewhere. Forced updates are marked `+` in `--porcelain` / `(forced update)` in human output. | `libra fetch origin --tags --force` |
| `--dry-run` | Preview the remote-tracking ref updates the fetch would produce without downloading any objects or writing refs, reflog, or `FETCH_HEAD`. | `libra fetch origin --dry-run` |
| `--append` | Append fetched ref records to `.libra/FETCH_HEAD` instead of overwriting it. (`-a` is reserved for `--all`.) | `libra fetch origin --append` |
| `--set-upstream` | After a successful single-branch fetch from a named remote, record the current branch's upstream (`branch.<name>.remote` / `branch.<name>.merge`). A colon refspec (`src:dst`) or no branch argument writes nothing (Git warns for the colon form). | `libra fetch --set-upstream origin main` |
| `--update-head-ok` | Allow an explicit refspec to update the currently checked-out branch (with `+` as needed for non-fast-forward). Without it, fetching into the checked-out branch is refused. | `libra fetch --update-head-ok origin master:master` |
| `--refmap=<spec>` | Replace the configured `remote.<name>.fetch` mapping used to derive the tracking destination for a command-line refspec. An empty value (`--refmap=`) updates no tracking ref (FETCH_HEAD only). Requires a command-line refspec. | `libra fetch --refmap= origin main` |
| `-v`, `--verbose` | Announce the remote being contacted on stderr; the stdout result contract is unchanged. | `libra fetch origin -v` |
| `--porcelain` | Print a machine-readable `<flag> <old-oid> <new-oid> <local-ref>` line on stdout per ref update (`*`, `+`, ` `, `-`) and `! <old-oid> <new-oid> <local-ref>` per rejected ref (non-fast-forward, checked-out branch, or conflicting tag). `--no-porcelain` restores human stderr output (last flag wins). Mutually exclusive with `--json`. | `libra fetch origin --porcelain` |
| `--json` | Emit structured JSON envelope to stdout (global flag). | `libra --json fetch origin` |
| `--machine` | Compact single-line JSON; suppresses progress (global flag). | `libra --machine fetch origin` |
| `--progress none` | Suppress NDJSON progress events on stderr in JSON mode. | `libra --json fetch origin --progress none` |
| `--quiet` | Suppress human-readable output. | `libra fetch --quiet` |

## Common Commands

```bash
libra fetch
libra fetch origin
libra fetch origin main
libra fetch origin refs/heads/main:refs/remotes/origin/release
libra fetch --all
libra fetch origin --depth 1               # shallow fetch
libra fetch origin --tags                  # also fetch all tags into refs/tags/*
libra fetch --all --depth 3                # shallow across all remotes
libra fetch origin --dry-run               # preview ref updates, write nothing
libra fetch origin --porcelain             # machine-readable per-ref lines
libra fetch origin -v                      # announce the remote on stderr
libra fetch origin --append                # accumulate into FETCH_HEAD
libra --json fetch origin
libra --json fetch origin --progress none
```

## Network timeouts

A network fetch (`http(s)://`, `git://`, `ssh://`) is bounded by these timeouts
so a dead or black-holed remote cannot hang the command forever:

| Timeout | Default | What it bounds |
|---------|---------|----------------|
| connect | 30s | the TCP (+ TLS) handshake when opening the connection |
| idle    | 60s | the longest gap with no bytes arriving during ref advertisement or pack streaming (it resets whenever data arrives, so a slow-but-steady transfer is not cut off) |
| first-byte | 30s | the wait from sending the `want` list to the first response byte (`NAK` / pack header) — catches a server that accepts the negotiation but never starts streaming, sooner than the idle timeout would. Applied to `git://`; `http(s)`/`ssh` bound the first response through their own read timeouts |

Each is resolved in this precedence order:

1. an environment variable in milliseconds — `LIBRA_FETCH_CONNECT_TIMEOUT_MS`,
   `LIBRA_FETCH_IDLE_TIMEOUT_MS`, `LIBRA_FETCH_FIRST_BYTE_TIMEOUT_MS`;
2. a config value in whole seconds — `fetch.<remote>.connectTimeout` /
   `fetch.<remote>.idleTimeout` / `fetch.<remote>.firstByteTimeout`, then the
   un-scoped `fetch.connectTimeout` / `fetch.idleTimeout` / `fetch.firstByteTimeout`;
3. the built-in default above.

```
# Give a flaky remote longer to connect, for this remote only.
libra config fetch.origin.connectTimeout 90

# One-off override (milliseconds) without touching config.
LIBRA_FETCH_IDLE_TIMEOUT_MS=120000 libra fetch origin
```

Local (`file://` / path) remotes read from disk and are not subject to network
timeouts. `git://` connections are now bounded by all three timeouts (previously
they had none). An unparseable env/config value is ignored rather than applied,
so a typo never leaves a fetch with a zero or nonsensical timeout.

## HTTP proxy and TLS configuration

HTTPS transport (`fetch`, `pull`, `clone`, `ls-remote`, `push`, and LFS uploads)
honors three Git/Libra configuration keys from the cascaded config store
(`-c` override > worktree > local > global > system):

| Config key | Effect |
|------------|--------|
| `http.proxy` | HTTP proxy URL used for non-loopback HTTPS requests, for example `http://proxy.corp.example:8080` (a bare `host:port` is treated as `http://`). An explicitly empty value disables proxy use. Loopback URLs (`localhost`, `127.0.0.0/8`, `::1`) always bypass the proxy. |
| `http.sslVerify` | Set to `false` to disable TLS certificate verification. Leave enabled (the default) unless a trusted corporate interception setup requires it. |
| `http.sslCAInfo` | Path to a PEM certificate bundle that may contain one or more certificates, trusted in addition to the platform root store. A leading `~`, `~/`, or `~\` expands to the user home directory (`HOME`, then `USERPROFILE`, then the platform home on Windows). |

The settings apply to both read and write connections (including LFS batch
requests) and are best-effort outside a repository, where only the global and
system scopes are available. Invalid or unreadable values (a malformed proxy
URL, a non-boolean `http.sslVerify`, or a missing/unparseable PEM bundle) emit
a warning and fall back to the default transport behavior instead of failing
the command.

## Shallow Fetch Integrity

`--depth <N>` is accepted only when the selected transport can return shallow
boundary metadata. Local Git repositories and network Git remotes can do this.
A local Git remote uses the same shortest-distance union as clone: a commit is
a shallow boundary when a parent was not sent, or when a root sits exactly on
the depth cutoff (issues/474 CL-04).
Git servers reached through `git://`, HTTP(S), or SSH can also advertise existing
`shallow <oid>` boundaries without `--depth`. Fetch records an advertised
boundary in `.libra/shallow` only when that commit exists locally and a parent
is missing. Git-protocol clients request `shallow` only if the server advertises
the capability; one advertisement may contain at most 4,096 distinct boundaries.
An upload-pack response separately accepts at most 4,096 distinct OIDs across
its `shallow` and `unshallow` boundary lines.
Those response lines are capped at 8,192 in total, including duplicates; OIDs
are checked against the server's object format, with violations returning
`LBR-NET-002`.
Inspecting advertised boundary commits is limited to 4 MiB of decoded payload
per commit, 64 MiB of decoded commit payload per fetch, and 262,144 parent IDs
in total. Exceeding a limit aborts the fetch; aggregate-limit errors suggest
fetching fewer refs or asking the remote owner to reduce its shallow boundaries.
Network Git (`git://`), HTTP(S), and SSH fetches verify wanted objects and
fetched commit-parent links against final shallow boundaries before updating
refs; an unmarked missing parent fails the fetch. These checks cap the temporary
parent-edge spool at 1 GiB and the pack's temporary commit-ID buffer at 64 MiB
(currently up to 2,097,152 commits) per fetch. Either resource limit can reject
an otherwise valid large pack before refs are updated; it does not imply pack
corruption.
When depth-response shallow markers need further validation, at most 16,384
requested objects or tag targets are inspected. The shallow-marker ancestry
walk separately caps visited commits and parent edges at 262,144 each. Remote
type probes and inspected tags share a 256 MiB decoded object-payload budget
across each shallow response validation. If a limit is exceeded, split the
fetch or reduce the selected refs.
Smart HTTP additionally checks the advertisement again after the upload-pack
POST; if the boundaries changed, it reports a `NetworkProtocol` error asking you
to retry before writing the pack or refs.

Local Libra repositories also support `--depth <N>` and `--unshallow` (Wave AC
`CFP-08`, lifting the earlier D20/PD-06 fail-closed restriction): `fetch`
computes true shortest-distance shallow boundaries and persists `.libra/shallow`
before updating refs, and `--unshallow` restores complete history and clears
the shallow boundaries.

## FETCH_HEAD

Every successful fetch (unless `--dry-run` or `--no-write-fetch-head`) records
the fetched refs in `.libra/FETCH_HEAD`. Refs selected by an explicit
command-line refspec are written as merge candidates (`<oid>\t\t<desc>`), while
`--all`, configured `remote.<name>.fetch` expansions, and explicit `--tags` are
marked `not-for-merge` (`<oid>\tnot-for-merge\t<desc>`). Auto-followed tags
update `refs/tags/*` without writing `FETCH_HEAD` entries. For anonymous local
fetches (`libra fetch . left`, `libra fetch ../repo2 main`), the description
preserves the CLI remote spelling (e.g. `branch 'left' of .` or `of ../repo2`)
rather than expanding to the internal `.libra` directory path. `--append`
accumulates into the file instead of overwriting it; `--dry-run` writes
nothing. Selected refs are recorded even when their local destination was
already up to date. Plain fetch does not create or modify `ORIG_HEAD`.

## Human Output

Human fetch reports write to `stderr` (leaving `stdout` empty), matching Git's
`From <display-remote>` header and aligned ref update / `FETCH_HEAD` plan lines:

```text
From /path/to/remote.git
 * [new branch]      main       -> origin/main
```

For explicit refspecs or `--dry-run` (including `libra fetch --dry-run .` and
`libra fetch --dry-run --no-write-fetch-head origin main`), `FETCH_HEAD` plan
lines are also printed on `stderr` (while non-dry-run `--no-write-fetch-head`
omits both the file write and the `-> FETCH_HEAD` plan lines):

```text
From .
 * branch            HEAD       -> FETCH_HEAD
```

When a configured fetch has no ref updates, prunes, or displayable `FETCH_HEAD`
plan lines, `stderr` stays silent (no legacy `Already up to date` or
`N objects fetched` lines).

## Structured Output (JSON examples)

- `--json` writes one success envelope to `stdout`
- `--machine` writes the same schema as compact single-line JSON
- `stdout` is reserved for the final envelope only

### Top-Level Schema

- `all`: whether `--all` was used
- `requested_remote`: explicit remote name, or `null` for `--all`
- `refspec`: requested branch/refspec when provided
- `remotes[]`: per-remote fetch results

### Per-Remote Result Schema

- `remote`: logical remote name
- `url`: normalized remote URL/path
- `refs_updated[]`: local destination refs that changed
- `objects_fetched`: object count parsed from the received pack
- `bytes_received`: byte size of the received pack stream (0 when nothing was transferred)
- `pruned[]`: stale remote-tracking refs removed by pruning (`{remote_ref, branch, old_oid}`); present only when pruning removed at least one ref

### Refs Updated Schema

- `remote_ref`: fully qualified local destination ref, e.g. `refs/remotes/origin/main`
- `old_oid`: previous object id, or `null` when the ref is new
- `new_oid`: fetched object id
- `forced`: `true` when the update was not a fast-forward and was allowed by a leading `+` mapping or `--force`, or when a tag was clobbered under `--force`

Example (single remote):

```json
{
  "ok": true,
  "command": "fetch",
  "data": {
    "all": false,
    "requested_remote": "origin",
    "refspec": null,
    "remotes": [
      {
        "remote": "origin",
        "url": "git@github.com:user/repo.git",
        "refs_updated": [
          {
            "remote_ref": "refs/remotes/origin/main",
            "old_oid": "abc1234...",
            "new_oid": "def5678...",
            "forced": false
          }
        ],
        "objects_fetched": 32,
        "bytes_received": 4096
      }
    ]
  }
}
```

Example (already up to date):

```json
{
  "ok": true,
  "command": "fetch",
  "data": {
    "all": false,
    "requested_remote": "origin",
    "refspec": null,
    "remotes": [
      {
        "remote": "origin",
        "url": "git@github.com:user/repo.git",
        "refs_updated": [],
        "objects_fetched": 0,
        "bytes_received": 0
      }
    ]
  }
}
```

## Progress

- In `--json` mode, progress defaults to NDJSON events on `stderr`
- Use `--progress none` to keep `stderr` quiet in JSON mode
- `--machine` disables progress automatically and keeps `stderr` clean on success

## Design Rationale

### Pruning is opt-in, not the default

Git's shipped default is also `fetch.prune = false`, though enabling it is a commonly
recommended setting because stale remote-tracking refs accumulate silently. Libra keeps
the same shipped default — no pruning — for two additional reasons: (1) in
agent-driven workflows, stale tracking refs can serve as useful historical anchors for
diffing against a previous remote state, and (2) destructive ref cleanup should be a
deliberate choice. Pruning is opt-in via `--prune`/`-p`, the `fetch.prune` /
`remote.<name>.prune` config defaults above, or the standalone
`libra remote prune <name>`. `--no-prune` is the built-in default; `--prune`/`--no-prune`
form a last-one-wins toggle and always override the config, matching Git.

When pruning is enabled (flag or config), after the fetch completes Libra removes every
`refs/remotes/<remote>/*` ref that is not a live destination of the effective configured
refspec mapping, using the same destination-aware rule as `remote prune`. A one-off
explicit refspec preserves configured mapped destinations, the ordinary full-remote
advertised scope, and its selected destination. The deletions and a non-lossy audit reflog entry (`<old> -> 0…0`) run in a
single transaction, so a mid-prune failure rolls back every deletion. `--dry-run` reports
the stale refs without writing. Pruning is skipped entirely when the remote advertises no
refs at all (so a transient empty advertisement cannot wipe every tracking ref), and
pruned refs never appear in `FETCH_HEAD` (which records only fetched refs).

### Shallow fetch (`--depth`) is exposed as a stable flag

`libra fetch --depth N` is a public stable flag (audited C3 in
[`docs/development/commands/clone.md`](../development/commands/clone.md)).
The internal `fetch_repository(..., depth)` plumbing has supported shallow fetch
for some time; C3 surfaces it on the CLI and binds the contract:

- `--depth N` limits fetching to the latest `N` commits per remote branch.
- It composes with `--all`: a shallow fetch across all configured remotes is
  `libra fetch --all --depth N`.
- `fetch --depth N` can add shallow boundaries to a complete repository.
  Repeating it at the same depth against unchanged remote refs is idempotent:
  Libra persists server-advertised boundaries in `.libra/shallow` and sends
  them during later upload-pack negotiation.
- Sparse checkout (`clone --sparse` and [`libra sparse-checkout`](sparse-checkout.md)) is managed separately from shallow `--depth` boundaries — see [`docs/development/commands/_compatibility.md`](../development/commands/_compatibility.md) entry **D10** for the sparse-checkout implementation record.

Shallow fetch does introduce the usual Git "shallow boundary" caveats (blame,
log, merge-base computation may not see commits beyond the boundary). That
trade-off can be requested with `--depth`; without it, fetch requests all history
available from the source, which may itself be shallow. Full history remains
the recommended posture for monorepo and AI-agent workflows.
Tiered cloud storage (S3/R2 + LRU caching) remains the bandwidth solution for
the cases where full history is wanted.

### Why JSON progress on stderr?

Structured progress events (object counts, bytes received) are emitted as NDJSON lines
on stderr so that agent frameworks can parse real-time progress without interfering with
the final result envelope on stdout. This follows the Unix convention of separating status
information (stderr) from data output (stdout). The `--progress none` flag allows callers
that do not need progress to suppress it entirely, and `--machine` mode disables progress
by default for maximum script friendliness.

## Parameter Comparison: Libra vs Git vs jj

| Parameter | Libra | Git | jj |
|-----------|-------|-----|----|
| Fetch upstream | `libra fetch` | `git fetch` | `jj git fetch` |
| Named remote | `libra fetch origin` | `git fetch origin` | `jj git fetch --remote origin` |
| Single branch | `libra fetch origin main` | `git fetch origin main` | `jj git fetch --remote origin --branch main` |
| Exact ref mapping | `libra fetch origin <src>:<dst>` | `git fetch origin <src>:<dst>` | Not supported |
| Configured mappings | `remote.<name>.fetch` (including one `*` wildcard per side) | Same | Not supported |
| All remotes | `libra fetch --all` | `git fetch --all` | `jj git fetch --all-remotes` |
| Prune stale refs | `libra fetch -p` / `fetch.prune`, `remote.<name>.prune` config / `libra remote prune <name>` | `git fetch --prune` / same config keys | Automatic |
| Shallow fetch | `libra fetch --depth N` | `git fetch --depth N` | Not supported |
| Dry-run preview | `libra fetch --dry-run` | `git fetch --dry-run` | Not supported |
| Porcelain output | `libra fetch --porcelain` | `git fetch --porcelain` | No |
| Append FETCH_HEAD | `libra fetch --append` | `git fetch --append` | No |
| Verbose diagnostics | `libra fetch -v` | `git fetch -v` | No |
| Tag auto-follow (default) | Tags reachable from fetched commits are followed automatically (via `include-tag`) | Same (default) | Automatic |
| Tag fetch control | `libra fetch --tags` / `--no-tags`; `remote.<name>.tagOpt` | `git fetch --tags` / `--no-tags`; `remote.<name>.tagOpt` | Automatic |
| Force fetch | `libra fetch -f` / `--force` (non-FF + tag clobber) | `git fetch --force` | Automatic |
| Atomic / refmap | Not supported (deferred) | `git fetch --atomic` / `--refmap` | No |
| Structured output | `--json` / `--machine` | No | No |
| Progress events | NDJSON on stderr | Text on stderr | Text on stderr |

## Error Handling

| Scenario | StableErrorCode | Exit | Hint |
|----------|-----------------|------|------|
| No configured upstream / detached HEAD | `LBR-REPO-003` | 128 | "checkout a branch or specify a remote" |
| Remote not found | `LBR-CLI-003` | 129 | "use 'libra remote -v' to see configured remotes" |
| Configured local upstream (`branch.<name>.remote=.`) | `LBR-CLI-003` | 129 | "use 'libra branch --unset-upstream' to clear the local upstream"; network support is issues/480 HP-16 |
| Remote branch not found | `LBR-CLI-003` | 129 | "verify the remote branch name and try again" |
| Invalid/mismatched fetch refspec | `LBR-CLI-002` | 129 | Use a valid `<src>:<dst>` mapping with matching optional wildcards |
| Repository DB lock contention past retry budget / DB read error during remote resolution | `LBR-IO-001` | 128 | Reports busy repository DB + pending object-index repair queue (never `LIBRA_STORAGE_TYPE`); propagates DB errors instead of `no configured remote` |
| Configured refspec read failure | `LBR-IO-001` | 128 | Inspect `remote.<name>.fetch` configuration |
| Checked-out destination / non-fast-forward without force | `LBR-CONFLICT-002` | 128 | Change the destination, add `+`, or use `--force` intentionally |
| Invalid remote spec (missing repo, malformed URL, unsupported scheme) | `LBR-CLI-003` or `LBR-REPO-001` | 129 / 128 | Varies by cause |
| Authentication failure during discovery | `LBR-AUTH-002` | 128 | "check SSH key / HTTP credentials and repository access rights" |
| SSH public-key rejection during discovery | `LBR-AUTH-002` | 128 | Check the selected key, SSH agent and repository access; see the [SSH setup guide](https://libra.tools/en/docs/getting-started/ssh) |
| Network timeout / transport failure | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| pkt-line discovery / transfer setup error / empty advertisement | `LBR-NET-002` | 128 | "check that the remote serves Git data and that a proxy has not altered the response" |
| Remote only advertises Git wire protocol v2 | `LBR-NET-002` | 128 | "use a remote whose server also serves protocol v0/v1 advertisements, or use Git for this remote" |
| Packet-read connection reset / non-protocol IO failure | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| pkt-line truncation / sideband / checksum / pack protocol failure | `LBR-NET-002` | 128 | No additional hint, except for an incomplete pack: "the connection dropped mid-transfer — retry the fetch" |
| Object format mismatch | `LBR-REPO-003` | 128 | "remote uses a different hash algorithm" |
| Failed to create pack directory | `LBR-IO-002` | 128 | "check filesystem permissions" |
| Failed to write pack/index/refs | `LBR-IO-002` | 128 | "check filesystem permissions and disk space" |
| Local state corruption | `LBR-REPO-002` | 128 | "inspect repository state and object integrity" |

## Truncated packets during fetch

Fetch reports `LBR-NET-002` for truncation of a received pkt-line header or payload
midway through the frame. These errors contain a fixed reason without the
remote bytes. Lengths from one to three are rejected before allocating a payload;
flush (`0000`), empty data (`0004`) and maximum-length (`ffff`) frames remain valid.
Header decoding errors also use fixed reasons without echoing the received bytes.

If a transfer stops inside a packet before the pack is complete, the error
reports packet truncation without a received-byte count or an extra CLI hint.
Ending between packets with an incomplete pack still reports the byte count and
adds the hint "the connection dropped mid-transfer — retry the fetch".

A complete, checksum-verified pack can still finish without a flush or connection
close. Fetch also checks trailing packet bytes already available at completion;
a partial frame in those bytes is an error. Check whether the connection or a
proxy truncated the response, then retry the fetch.
For network remotes, if a trailing frame starts but then stalls, the existing
transport idle timeout applies; timing out fails the fetch with `LBR-NET-001`.

## Malformed HTTP(S) discovery responses

During HTTP(S) reference discovery, Libra rejects a zero-byte advertisement and
malformed pkt-line frames, including short or non-hexadecimal headers, frame
lengths below four, and truncated payloads. A valid `0000` flush remains distinct
from an absent response; a valid empty-repository advertisement is supported.
An unsupported object-format capability reports the fixed message
`Unsupported object format capability` without echoing its remote value.
Check that the URL points to a Git smart HTTP service and that a proxy has not
truncated or replaced the response; then retry.

Wire kind is capability-first (`object-format`, default sha1); OID length is never used to choose the algorithm. Blake3 remotes advertise `object-format=blake3` (Libra extension). Duplicate or conflicting `object-format` capabilities fail closed. Local blake3 vs remote sha1/sha256 fetch returns `LBR-REPO-003` / exit 128. Covered by `parse_discovery_does_not_infer_sha256_from_64_hex`, `blake3_fetch_round_trip`, and `protocol_object_format_mismatch_error_contract`.

**Local Git sha256 reject (B3-12):** a local-path Git remote with `objectformat=sha256` is refused before any fetch write (`LBR-CLI-002`, exit 129). Unknown/corrupt → `LBR-REPO-002`; unreadable → `LBR-IO-001`. Network Git sha256 deferred (DEFER-B3-10). Covered by `fetch_rejects_sha256_git_source`.

Fetch discovery reports `LBR-NET-002` for an empty advertisement or malformed
pkt-line response, without echoing its header or payload bytes. Ordinary network
failures retain `LBR-NET-001`; verify the Git service and any proxy response
before retrying a protocol failure.

## pkt-line error classification

Detected pkt-line framing errors return `LBR-NET-002` (exit 128), including an
empty HTTP(S) discovery advertisement. Ordinary connection failures, resets and
timeouts return `LBR-NET-001` (exit 128). Verify the Git service and any proxy
response when a protocol error occurs. Discovery framing errors use the hint
`check that the remote serves Git data and that a proxy has not altered the response`.

Object-transfer setup reports detected pkt-line errors with the same protocol
hint. A truncated header or payload while reading the fetch stream retains
`LBR-NET-002` with no extra CLI hint. An incomplete pack ending at a clean frame
boundary retains its byte count and `the connection dropped mid-transfer — retry
the fetch` hint. A transport reset while reading a packet is `LBR-NET-001`.

An upload-pack EOF at a frame boundary before pack data begins, including a
zero-byte POST response, returns `LBR-NET-001` with
`check network connectivity and retry`. An empty discovery advertisement remains
`LBR-NET-002`.

## Git and SSH advertisement frame boundaries

The Git/SSH pkt-line advertisement readers reject declared lengths `0001` through
`0003`, incomplete four-byte headers, and EOF inside a declared payload. Flush
`0000`, empty-payload `0004` and maximum-size `ffff` frames retain their behavior.
Their typed pkt-line errors classify as `LBR-NET-002` at the reader boundary;
ordinary transport IO and idle timeouts remain `LBR-NET-001` when classified.

During the `git://` object-fetch advertisement, fetch, clone and pull already
report these failures as `LBR-NET-002`, including a zero-byte advertisement. The
hint is `check that the remote serves Git data and that a proxy has not altered the response`.
Lengths 1–3 previously could panic; truncated advertisements previously returned
`LBR-NET-001` with a network/transfer hint. Git discovery now preserves these protocol errors through the command boundary.
SSH propagation and bounded cleanup are described below. All readers require
four ASCII hexadecimal header digits.

This advertisement is distinct from an upload-pack response after negotiation:
HTTP(S) discovery framing and empty upload-pack response classifications are unchanged.
Reader tests exercise local TCP object-fetch advertisements and public error
conversions. Separate command tests exercise malformed Git discovery and SSH
cleanup. Check the remote Git service or proxy for malformed frames.

## SSH advertisement error handling

SSH advertisement lengths `0001` through `0003`, incomplete headers (including
zero-byte EOF), and truncated payloads return `LBR-NET-002`. The fixed protocol
reason and marker are retained without captured SSH stdout/stderr.

An incomplete required discovery header has two prioritized exceptions. A recognized host-key
diagnostic with local SSH exit status 255 returns fixed verification guidance and
`LBR-NET-001`; this does not verify the remote fingerprint. A complete
`Permission denied (<method-list>)` diagnostic containing the exact `publickey`
method, direct exit status 255 and no stdout bytes returns the fixed public-key
message with `LBR-AUTH-002`. Because stderr can be forged, this code does not prove
why access was denied. All other missing advertisements remain `LBR-NET-002`, and
original SSH diagnostic text is hidden.

After an incomplete required header, Libra allows up to 100 milliseconds to
observe the SSH exit status, then requests termination if needed. Other read
errors request termination immediately. The status window, direct-child reap and
output collection share a two-second cleanup deadline. Protocol, typed host-trust,
and public-key authentication errors take precedence over secondary cleanup warnings. Ordinary IO
and timeout errors keep their transport classification and may include a fixed
local cleanup warning. Termination can change the observed exit status. This
does not promise cleanup of arbitrary descendant processes.

Clone places targeted host-verification guidance in its structured hints. The
other command boundaries retain fixed host guidance in the message and their
existing `LBR-NET-001` network hint. Human, JSON and machine diagnostics omit raw
captured remote stderr in either case.

The `git://` discovery and object-fetch paths preserve the listed frame errors as
`LBR-NET-002`. All asynchronous readers reject non-ASCII/non-hexadecimal headers
with fixed protocol reasons. HTTP(S) discovery/advertisement framing is unchanged.

## SSH authentication and captured diagnostics

SSH transport selects the client the way Git does: `LIBRA_SSH_COMMAND`
(Libra-specific override) wins, then `GIT_SSH_COMMAND` (command and arguments),
then `GIT_SSH` (executable path without arguments), and finally `ssh` from
`PATH`. On Windows `GIT_SSH_COMMAND` is split with the MSVCRT/`CommandLineToArgvW`
rules (so `"C:\Program Files\OpenSSH\ssh.exe" -v` works and unquoted
backslashes in paths are preserved); elsewhere POSIX shell quoting rules apply.
The parsed program is executed directly without an intermediate shell, and
unterminated quotes or control characters fail closed before spawning. Tilde
paths in SSH configuration values (`~`, `~/`, `~\`) expand against `HOME`,
then `USERPROFILE`, then the platform home directory on Windows.

Libra **always** invokes SSH transport with `BatchMode=yes`. Interactive
host-key confirmation is a separate Libra prompt enabled **only** in human
output mode (never `--json` or `--machine`) when `stdin`, `stdout`, and
`stderr` are all real TTYs (no environment override), when both Libra's policy
and OpenSSH's effective `ssh -G` policy for the same transport options resolve
to `ask`, when `UserKnownHostsFile` is not disabled (`none` or `/dev/null`),
and when neither `ProxyCommand` nor `ProxyJump` is active. On a first
connection to an unknown host, Libra runs bounded (`64 KiB` per stream)
`ssh -G` and `ssh-keyscan`, wire-validates each scanned key (`ssh-ed25519`,
`ssh-rsa`, `ecdsa-sha2-nistp256/384/521`), and binds each displayed algorithm
and SHA-256 fingerprint to its validated record: entering `yes` appends all
displayed validated keys, entering a single SHA-256 fingerprint (optional
case-insensitive `SHA256:` prefix, **case-sensitive** Base64 body, unique match
only) appends only that matching key, existing `known_hosts` bytes are
preserved, and rejecting, EOF, ambiguous/unmatched input, or a changed host key
fails closed (write I/O errors warn about possible partial writes and never
retry).
Libra never prompts for a private-key passphrase - load or unlock an encrypted
key in `ssh-agent` before retrying. For host trust, verify the fingerprint
through a trusted provider console or another trusted channel before accepting
or manually updating `~/.ssh/known_hosts`, or make a separate interactive SSH
connection and compare the displayed fingerprint. For example,
`ssh -T git@github.com` uses GitHub; use the actual repository SSH user, host
and port. Do not accept a fingerprint that has not been verified.

For the strict discovery-only public-key rejection above, the fixed hint asks you
to check `libra config list --ssh-keys`, your SSH agent and repository access, and
links the [SSH setup guide](https://libra.tools/en/docs/getting-started/ssh).
The config command must be run inside an existing Libra repository.

For at least 30 days after v0.24.1 is released and through at least the next
patch release, whichever is later, automation should accept both `LBR-AUTH-002`
and the legacy `LBR-NET-002` for this SSH discovery failure.

`ssh.strictHostKeyChecking` retains its existing `ask`, `yes`, `accept-new` and
`no` values. `ask` leaves that SSH option to the user's SSH configuration (OpenSSH's
effective `ssh -G` policy still governs whether Libra's prompt is eligible);
`BatchMode=yes` still prevents OpenSSH interactive decisions. Explicit values
are forwarded to SSH. Unreadable or corrupt config stores and invalid
`ssh.strictHostKeyChecking` values in any scope fail closed before spawning SSH
or `ssh-keyscan`, preserving config-error classification (`LBR-IO-001` for read
failures, `LBR-CLI-002` for invalid values) with the key name, scope, and
repair hint. Choose a host-trust policy appropriate to your repository.

SSH stderr is always captured, including in terminal sessions. It is drained
from process startup, retaining at most 64 KiB while counting and hashing the
remaining bytes. User-facing errors contain fixed text and a local exit status
when available. Raw remote stderr is neither printed nor logged. Debug diagnostics
contain only the status, total and retained byte counts, and a SHA-256 digest of
the collected stream. Failed or cancelled collection may prevent these metadata
from being reported; no completed digest is claimed in that case. Hashing work
is proportional to the number of bytes drained.

SSH reference advertisements and receive-pack responses each have a 16 MiB
aggregate limit. An oversized advertisement fails with `LBR-NET-001` and guidance
to use the repository’s HTTPS URL if available, or ask its maintainer to reduce refs. An oversized push response fails with `LBR-NET-001`
and guidance to push fewer refs; it is not accepted as a truncated success.
These limits can affect repositories with very large ref sets or updates. The
streamed fetch pack is not subject to this cap. A failed push response does not
prove that the server rolled back its refs: inspect the remote state before
retrying. Existing IO timeouts still apply.

After a complete discovery advertisement, Libra allows up to 100 milliseconds
for SSH to exit before requesting termination, within a two-second total
cleanup deadline. Captured-output tasks are cancelled when their owner exits or
their deadline expires, including when a descendant keeps a pipe open.

### SSH host identity and diagnostic collection

SSH host identity changes retain a distinct fixed warning: the change may
indicate interception or legitimate key rotation. Verify the new fingerprint
through a trusted channel before replacing an existing known_hosts entry; do not
bypass host-key checking. Unknown and changed host keys both use LBR-NET-001,
but their fixed messages and guidance differ.

A stderr collection timeout does not by itself discard complete protocol output
and an observed local exit status. Non-zero exit status and primary read errors
still fail the operation. Unavailable diagnostics produce only a fixed debug
notice, without fabricated empty-stream counts or digests. Stdout collection or
process-wait failures retain their normal error handling.

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.

## Strict pkt-line headers

A pkt-line header must contain exactly four ASCII hexadecimal digits (`0`–`9`,
`a`–`f` or `A`–`F`). Fetch streaming, `git://` advertisements and SSH advertisements
reject leading signs such as `+004`, whitespace, non-hexadecimal text and invalid
UTF-8. These failures return `LBR-NET-002` (exit 128), with fixed reasons that do
not echo the header or payload. A peer that previously sent a signed or otherwise
nonconforming header must send four hexadecimal digits before retrying.

Git discovery also preserves protocol classification for lengths `0001`–`0003`,
missing or partial required headers and truncated payloads. The same discovery
classification reaches clone, fetch, pull, ls-remote and push. Check the remote
Git service or proxy response. Their existing structured error fields remain;
push retains its own protocol hint and the other commands retain theirs.

Flush `0000`, empty-data `0004` and maximum-length `ffff` frames keep their existing
meaning. Ordinary network errors and timeouts retain their existing categories.
An empty fetch data stream before any complete pack remains a network failure;
EOF after a completed pack keeps the existing success behavior. The SSH host-trust
exception, captured-diagnostic limits and cleanup deadlines described above remain.

## Empty-repository discovery framing

An HTTP(S) advertisement that declares an empty repository still has all remaining
pkt-line frames checked. A malformed header, an unsupported length 1..3, or a truncated
payload after the zero object ID returns `LBR-NET-002` (exit 128), with a fixed
reason that does not echo the remote bytes. It is no longer reported as a
successful empty response. Check the remote Git service or proxy response before
retrying. Valid empty repositories, supported SHA-1/SHA-256 advertisements,
existing command hints and structured error fields retain their behavior.

## Issue #477 notes

refuses a local upstream (`branch.<name>.remote=.`)


> **Default remote (no `<repository>` argument):** a configured `branch.<name>.remote` wins; otherwise the only configured remote is used, and if several remotes exist `origin` is chosen. Two or more remotes without `origin` have no default and `fetch` fails with `LBR-REPO-003` (matching `git fetch`).

## `FETCH_HEAD` merge candidates

A command-line refspec becomes a mergeable FETCH_HEAD line, while --all and configured refspecs stay not-for-merge.

Specifically, each ref selected by an explicit command-line refspec (`libra fetch . left`, `libra fetch origin main`) is written to `.libra/FETCH_HEAD` with an empty second tab-separated field (`<oid>\t\tbranch '<name>' of <display-remote>`, preserving anonymous CLI remote spelling such as `.` or `../repo2`), enabling `libra merge FETCH_HEAD` and `fmt-merge-msg`. Records produced by `--all`, configured `remote.<name>.fetch` expansions, or explicit `--tags` retain `not-for-merge` in the second field (`<oid>\tnot-for-merge\t<desc>`), while auto-followed tags update `refs/tags/*` without writing `FETCH_HEAD` entries. `--append` preserves prior lines and appends newly fetched records with their own candidate flag; `--dry-run` writes nothing. When no mergeable line exists in `FETCH_HEAD`, the `FETCH_HEAD` pseudo-ref falls back to the first advertised head.

## `ext::` Transport Policy

ext:: transport follows the configured policy

ext:: denial does not spawn a child

ext:: transports pass GIT_NAMESPACE and the working directory to the spawned command

ext:: runs the command as an argument vector and does not use a shell

By default, `ext::` remote specs are denied before SSH spec parsing and before any child process is spawned. `fetch` rejects denied `ext::` remotes with `LBR-CLI-003` and exit code `129` (message includes `transport 'ext' not allowed`), which is an intentional compatibility difference from Git's `fatal` exit code `128`. When allowed by policy (`protocol.ext.allow`, `protocol.allow`, or `GIT_ALLOW_PROTOCOL`), `ext::` runs the command as an argument vector and does not use a shell: the template splits on unescaped spaces, expands `% ` (literal space), `%%` (literal `%`), `%s` (`upload-pack`/`receive-pack`), and `%S` (`git-upload-pack`/`git-receive-pack`), rejects unsupported `%G`/`%V` and unknown/truncated escapes before spawning, sets `GIT_EXT_SERVICE` and `GIT_EXT_SERVICE_NOPREFIX`, and runs pkt-line discovery/fetch/push over stdio (non-zero child exit maps to exit code `128`). Full Libra-server TC-2198 parity also depends on I1048-05, I1048-06, and I1048-08.


## Wave AC Notes (`CFP-06`, `CFP-08`, `CFP-16`)

- **Custom-namespace `--prune` & `--refmap=""` (`CFP-06`)**: `--prune` prunes stale refs under custom mapped namespaces, and `--refmap=""` suppresses configured refmaps so explicit `<src>:<dst>` refspecs apply verbatim.
- **Local Libra shallow & `--unshallow` (`CFP-08`)**: local Libra remotes support `--depth` and `--unshallow` with accurate `.libra/shallow` boundary tracking.
- **Empty `remote.<name>.fetch` (`CFP-16`)**: when `remote.<name>.fetch` is explicitly configured empty, `fetch` fetches `HEAD` only (into `FETCH_HEAD`) without falling back to the default `refs/heads/*:refs/remotes/<name>/*` mapping.
## Wave AE Notes (`CFP-24`, `CFP-25`, `MP2-08`)

- Supports destination-less tag and non-branch refspec sources (for example `libra fetch origin v1.0` or `refs/tags/v1.0`) via Git DWIM resolution (`CFP-24`, `MP2-08`).
- Makes multi-refspec `fetch` atomic on runtime failures so partial ref updates are not committed, and verifies `--dry-run` behavior without mutating refs (`CFP-25`).

## Wave AG Notes (`CFP-01`, `CFP-09`, `CFP-14`, `CFP-19`)

- **Bundle URI & wire tracing (`CFP-01`)**: honors `fetch.bundleURI` / `fetch.bundleCreationToken`, protocol v2 server `bundle-uri` (`transfer.bundleURI=true`), `refs/bundles/*` persistence across SQLite/Redb, and `GIT_TRACE_PACKET` / `GIT_TRACE_PACKFILE`.
- **Custom upload-pack (`CFP-09`)**: consults `remote.<name>.uploadpack` for local and SSH transports.
- **Alternate negotiation (`CFP-14`)**: advertises registered alternates as negotiation `have` tips via `apply_alternates_to_negotiation` so `--reference` clones avoid re-fetching shared objects.
- **Arbitrary `refs/*` namespaces (`CFP-19`)**: advertises, fetches, and prunes custom `refs/*` namespaces (such as `refs/pull/42/head`) stored in `generic_reference` across SQLite and Redb (`TC-1382`, `TC-1384`).

## Wave AH & `R261209-02` Notes (`RBT-01`, `CFP-17`, `GIC-06`, `#686`)

- **`--prune-tags` & wildcard `refs/tags/*` pruning (`RBT-01` / `#533`)**: supports `fetch --prune-tags` and refspec-scoped tag pruning (`fetch --prune --tags <remote> <refspec>`, `TC-1370`/`TC-1371`).
- **Promisor `GIT_TRACE2_PERF` counters (`CFP-17` / `#756`)**: emits `promisor`/`fetch_count` telemetry inside `lazy_fetch_objects`.
- **`LIBRA_TRACE` / `GIT_TRACE` parallel task tracing (`GIC-06` / `#663`)**: routes fetch tracing through `LIBRA_TRACE` > `GIT_TRACE` with `LIBRA_TRACE=0` suppression.
- **Partial-clone server policy, `promisor.quiet`, and `--unshallow --filter` (`R261209-02` / `#686`)**:
  - `lazy_fetch_objects` reads strict cascaded `promisor.quiet=true|false` (including `-c promisor.quiet=...`), suppressing lazy-fetch `Receiving objects` progress on stderr when `true` and preserving terminal/explicit progress when `false`/unset (invalid boolean or read errors fail closed).
  - `fetch --unshallow --filter=<spec>` safely converts a shallow repository into a partial clone by downloading filtered history, dropping client shallow boundaries (preserving any inherent shallow source boundaries), and persisting `remote.<name>.promisor=true`, `remote.<name>.partialclonefilter=<spec>`, `core.repositoryformatversion=1`, and `extensions.partialClone=<name>`.
  - Both `upload-pack` and local `LocalClient` fetches enforce `uploadpack.allowfilter`, `uploadpackfilter.allow`, `uploadpackfilter.<type>.allow`, and `uploadpackfilter.tree.maxDepth`.
