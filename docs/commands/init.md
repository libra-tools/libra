# `libra init`

Create an empty Libra repository or reinitialize an existing one.

## Synopsis

```
libra init [OPTIONS] [DIRECTORY]
```

## Description

`libra init` creates a new Libra repository, initializes its metadata storage
(SQLite `.libra/libra.db` by default on the `stable` release channel and in
default `storage-sqlite` source builds; or Redb by default on the `beta`
dual-backend release channel via `.libra/redb/git.gen-00000001.redb`,
`.libra/private/capture.gen-00000001.redb`, `.libra/storage-format.json`, and
`0400` `.libra/private/capture-spool/{tmp,ready,quarantine}` tombstones — where
`LIBRA_STORAGE_BACKEND=sqlite` still selects SQLite for new repositories and
existing SQLite repositories remain readable), configures `HEAD`, and optionally
imports an existing local Git repository. Existing repositories migrate
bidirectionally with `libra-migrate --to redb` or `libra-migrate --to sqlite`.

Running `libra init` in an existing directory creates a `.libra` subdirectory with the
object store, metadata database (SQLite by default on `stable`; Redb by default on
`beta`, or SQLite when `LIBRA_STORAGE_BACKEND=sqlite` is set), default configuration, HEAD pointing to the initial branch,
and (by default) a vault-backed PGP signing key. If `DIRECTORY` is given and does not exist,
it is created first.

Like Git, `libra init` leaves the fresh worktree clean: it does **not** create a default
`.libraignore`. Create one yourself (or convert an existing `.gitignore`) when you need
Libra-specific ignore rules; ignore sources are read lazily and need no initialization.

When `--from-git-repository` is supplied, objects and refs are imported from the source Git
repository and `origin` is configured to point at the source branch layout. The converted
repository reports the source repository's actual `HEAD` branch as `initial_branch`; the
configured `init.defaultBranch` is not used to rename or misreport that imported branch. Any
`.gitignore` files found in the source worktree or checked-out import are copied to matching
`.libraignore` files.

Running `libra init` again inside an already-initialized repository is safe: like
`git init`, it re-initializes in place, printing `Reinitialized existing Libra
repository in <path>` and re-creating any missing standard layout (templates,
directories) and re-applying `--shared`, while preserving existing repository data —
configuration, `HEAD`, refs, objects, vault, and repository id are otherwise untouched.
Opening the database can still apply schema migrations; preserving data does not
mean preserving the old database schema.
`--initial-branch` that differs from the existing HEAD is ignored (with a warning).
A different `--object-format` fails closed with `LBR-REPO-003` (exit 128) before any layout or
database side effect (on SQLite, the comparison opens the repository database read-only with
`mode=ro` and no schema migrations). If the existing repository carries an unknown stored
`core.objectformat`, re-initialization also fails closed with `LBR-REPO-002` (exit 128) via the
same read-only, no-migration check—never falling back to `sha1` or performing layout top-up.
`--from-git-repository` is rejected on an already-initialized repository.

On Unix, reinitialization handles a static pair of symbolic links that point to each other. During the working-copy snapshot scan, Libra inspects symbolic links and Windows reparse points without following their targets (`lstat_with_reparse_beneath` using `FILE_FLAG_OPEN_REPARSE_POINT` and `beneath` handle validation, bypassing stat short-circuits on reparse entries and failing closed on unsupported tags such as cloud placeholders) so static mutual loops, self-loops, dangling links, and Windows reparse/junction targets never escape the worktree root or trigger `ELOOP`; existing `init` path/layout guards remain unchanged.

Initializing a repository whose storage root is the Libra home itself (`$LIBRA_HOME`,
default `~/.libra`), or a path inside the global configuration directory
(`<XDG_CONFIG_HOME or ~/.config>/libra`), is refused. These directories store
per-user state — the global config database, vault keys, and binaries — and must never mix
in repository data, which lives in a project's own `.libra/libra.db` (or a dedicated
bare repository directory).
If `LIBRA_HOME` and the global config location differ, both directories are reserved.
This also applies to linked worktree `commondir` targets and to paths whose `.libra`
directory does not exist yet. Repository discovery never treats these directories
as a repository, even if a stray
`libra.db` exists there, so commands run from the home directory resolve configuration
through the global scope instead of reading the home database as repo-local config.

Opening an older repository or global config database automatically recreates a missing
legacy `config` table without changing existing configuration. The ignored home
`libra.db` artifact is left untouched; commands no longer open it as a repository.

### Operation-v2 convergence

The `2026090801` convergence migration is part of released builds. It preserves
the migration receipts and configuration values described below. Migration
`2026091801` subsequently retires the temporary legacy operation namespace.

- The forward-only `2026090801` migration must retain the original
  `2026090101` (`operation_v2`) and `2026090601` (`legacy_config_table`, #472)
  migration receipts, including existing receipt timestamps. A #472 repository
  with v1 operations needs the missing operation-v2 migration, not just a newer
  maximum version number.
- The earlier convergence migration temporarily isolated v1 operation data in
  the `legacy_operation*` namespace. After the v2 runtime cutover, migration
  `2026091801` retires that namespace forward-only; historical migration tests
  retain the old schema only as upgrade fixtures. Existing `config` and
  `config_kv` values and the #472 missing-table repair remain preserved.
- Once `2026090801` commits, a binary supporting schemas only through
  `2026090601` must refuse the newer repository schema before using incompatible
  operation tables. The package version string alone does not identify a
  binary's supported schema.
- Before upgrading a live database, retain a verified, consistent pre-upgrade
  backup, using SQLite's online-backup mechanism rather than copying only a
  live DB file without its WAL. Keep the backup protected and retain the old
  binary. Linked worktrees share the repository database, so another worktree
  is not an isolated upgrade test.
- This migration has no down path. Running an old binary, re-running `init`, or
  deleting migration receipts is not a downgrade procedure. Binary-install
  rollback does not restore the database; recovery needs the matching
  pre-upgrade backup and binary.

See [operation capture limits](op.md#current-branch-capture-contract)
and the [convergence rationale](../development/commands/op.md#current-branch-convergence-contract).

## Options

### `[DIRECTORY]`

Positional argument specifying the directory to initialize. Defaults to `.` (the current
working directory) when omitted.

```bash
libra init my-project          # creates ./my-project/.libra
libra init                     # creates ./.libra
```

### `--bare`

Create a bare repository. Bare repositories have no working tree and are used as central
remote targets. The repository directory itself becomes the object store.

```bash
libra init --bare my-repo.git
```

### `-b, --initial-branch <NAME>`

Override the name of the initial branch. When the flag is omitted for a new repository, Libra
reads `init.defaultBranch` from local, global, then system config (Git-style variable-name
case-insensitive lookup) and falls back to `main` if that key is unset. Local and global
encrypted values are decrypted before validation. An unreadable local or global config fails
with `LBR-IO-001` — except a future-schema global store (newer than this binary), which is
skipped with a one-time warning (see `LBR-CONFIG-001`); an unreadable or unsupported system
config scope is skipped. For
`--from-git-repository`, the source repository's `HEAD` branch wins so the import cannot claim
a configured default that differs from the converted refs.
The branch name is validated against the same rules as `git check-ref-format`: no spaces,
no `..`, no ASCII control characters, maximum 255 characters.

```bash
libra init -b develop
libra init --initial-branch trunk
```

### `--object-format <FORMAT>`

Set the object hash algorithm for a **fresh** repository. Accepted values are
`sha1` (default), `sha256`, and `blake3` (Libra extension; not a Git object format).
When `--object-format` is omitted for a fresh repository, Libra resolves the default
format from the cascade `--object-format` > `GIT_DEFAULT_HASH` >
`init.defaultObjectFormat` (strict `local` -> `global` -> `system` config cascade) >
`sha1`.

- An unrecognized `init.defaultObjectFormat` config value prints a warning
  (`unknown hash algorithm '<value>'; falling back to sha1`) and falls back to `sha1`.
- An unrecognized `GIT_DEFAULT_HASH` environment value fails closed with
  `LBR-CLI-002` (exit 129) before creating the target directory or any `.libra` files.
- Re-initialization and `--from-git-repository` do **not** consult `GIT_DEFAULT_HASH`
  or `init.defaultObjectFormat`; re-initialization preserves the existing format and
  Git conversion preserves the source repository's format.

```bash
libra init --object-format sha256
libra init --object-format blake3
```

Convert (`--from-git-repository`) is SHA-1 Git → SHA-1 Libra only. Passing
`--object-format sha256` or `blake3` with Convert, or converting a SHA-256 Git
source, fails closed with `LBR-CLI-002` before any target write. Re-running
`init` on an existing repository with a different `--object-format` fails closed
with `LBR-REPO-003` (exit 128) before any layout or database side effect (via a
read-only `mode=ro`, no-migration comparison connection on SQLite); create a new
repository instead. If the existing repository stores an unrecognized
`core.objectformat` value, re-initialization fails closed with `LBR-REPO-002`
(exit 128) before any layout top-up or schema migration rather than treating it
as `sha1`.

### `--from-git-repository <PATH>`

Import objects and refs from an existing local Git repository. The source must contain
valid `HEAD`, `config`, and `objects` structures. `<PATH>` may be a normal working tree,
a bare Git directory, a working tree whose `.git` is a `gitdir:` pointer file (for example
created by `git init --separate-git-dir`), or the `gitdir:` pointer file path itself;
relative `gitdir:` targets resolve against the pointer file's parent directory. Malformed
pointer files or pointers to a linked worktree's private gitdir (missing `config` and
`objects`) fail closed with `LBR-CLI-003` (exit 129) before creating the target directory.
An `origin` remote is configured pointing
to the imported branch layout, and the JSON/human result reports the source `HEAD` branch.
`init.defaultBranch`, `GIT_DEFAULT_HASH`, and `init.defaultObjectFormat` are not consulted
for this conversion path. Empty Git repositories (no refs) produce an error.

For non-bare imports, Libra converts every `.gitignore` it can see into a sibling
`.libraignore`. Existing user-owned `.libraignore` files are preserved and reported as
warnings in structured output.

When converting into an existing bare target directory, Libra refuses before writing
if a `libra.db` database or SQLite sidecar already exists, or if `--vault` is enabled
and a `vault.db` database or sidecar already exists. Move the conflicting file aside
or choose another target; unrelated files in the directory are preserved.

```bash
libra init --from-git-repository ../old-project
```

**Interruption and recovery.** The conversion is protected by a marker in the storage
root (`CONVERSION_IN_PROGRESS`), installed right after the minimal storage root is
created — **before** `prepare_repository_layout`, database creation, or any other target
write — with directory `fsync` error propagation (if writing or syncing the marker fails,
any newly created storage root or target directory is removed immediately). The marker is
removed only as the last write after conversion and vault setup succeed:

- on any ordinary conversion error, or on Unix `SIGINT` (exit `130`) / `SIGTERM` (exit `143`),
  Libra rolls back the paths recorded in the marker's `created` list in reverse order —
  including the storage root, a newly created target directory, vault credentials/files, and
  every newly generated root or nested `.libraignore` (each registered before it is written).
  The conversion can then be retried immediately. Pre-existing user files, pre-existing user
  `.libraignore` files, an existing bare target directory's unrelated contents, and the
  source `.git` are never touched (including when the target path contains symlinks or `..`).
  If rollback deletion fails (for example due to read-only subdirectories), the original
  error code is preserved, `CONVERSION_IN_PROGRESS` is kept on disk, and a cleanup-failure
  warning plus manual recovery command (`mv <storage> <storage>.incomplete-<timestamp>`) are
  reported. On Windows, Libra closes the new repository database pool before deleting its
  SQLite files (keeping the marker and reporting manual recovery if closing fails or times
  out after 10 seconds), and has no signal rollback handler;
- a hard kill (`SIGKILL`, OOM, power loss) leaves the marker behind. Until it is cleared,
  other commands refuse instead of presenting the repository as empty: while the
  recorded owner is still running they return `LBR-CONFLICT-002`, and after the
  hard kill they return `LBR-REPO-003` ("incomplete Git conversion");
- retrying `libra init --from-git-repository <same-source>` after a hard kill verifies that
  the marker is valid (`version: 1`), the storage root is not a symlink, the recorded owner
  process is gone, and the canonical source still matches; it then atomically renames the
  incomplete storage root to a sibling `<storage>.incomplete-<timestamp>` (appending `-1`,
  `-2`, … on collision so an existing aside directory is never overwritten, and **never
  deleting it**), converts from scratch, and reports the aside path in output and JSON
  `warnings` (review the aside directory before deleting it; for an existing bare target,
  that aside also contains pre-existing user files);
- on macOS, conversions started by a v0.30.85+ build record enough owner
  identity to recognize an exited process, so the same-source retry can
  recover after a hard kill in the same boot session.
  The earlier published `v0.31.0` binary predates this fix; see the
  [signed stable installer guidance](upgrade.md) if it is installed. The marker keeps the legacy owner
  field empty, so older macOS binaries also refuse a concurrent retry. Markers
  from an older binary, another host, or a prior boot cannot prove the owner
  has exited; confirm no conversion is running on any host, then follow the
  `LBR-REPO-003` manual-recovery guidance instead of deleting the storage root;
- a retry is refused when the conversion owner is still running (`LBR-CONFLICT-002`), and
  when the marker is corrupt/unknown version, the storage root is a symlink, the owner
  cannot be verified, or the recorded source differs from the one being converted
  (`LBR-REPO-003`).
- **Legacy unmarked partial repositories (pre-marker builds):** if an older binary left an
  incomplete `.libra` without `CONVERSION_IN_PROGRESS`, recover manually by moving it aside
  and retrying: `mv .libra .libra.incomplete && libra init --from-git-repository <source>`
  (then inspect `.libra.incomplete` and remove it once confirmed).

### `--vault <BOOL>`

Enable or disable vault-backed PGP signing. Defaults to `true`. When enabled, Libra
generates a PGP signing key during initialization and stores it in the vault. Set to
`false` to skip vault setup entirely.

```bash
libra init --vault false
```

### `--template <PATH>`

Path to a template directory whose contents are copied into the new `.libra` directory.
When `--template` is omitted, Libra resolves the template directory from the cascade
`--template` > `GIT_TEMPLATE_DIR` > `init.templateDir` (strict `local` -> `global` ->
`system` config cascade with leading `~/` expanded to `HOME`) > built-in defaults.
An empty value (`--template=`) means "no template", like Git: nothing is copied, the
environment/config cascade is skipped, and the built-in `info/exclude` + hook templates
are omitted. An explicit `--template <PATH>` pointing to a missing or unreadable path
(including an over-long `ENAMETOOLONG` name) prints `warning: templates not found in <path>`
and initializes the same no-template layout instead of failing; a missing `GIT_TEMPLATE_DIR`
or `init.templateDir` target fails with `LBR-IO-001` (`TemplateNotFound`, exit 128), and
an unreadable local/global config database while reading `init.templateDir` fails with
`LBR-IO-001` (matching `init.defaultBranch`). Git-specific files inside a template such as
`config` are copied as ordinary files and never applied as Libra database configuration
(intentional difference, ADR-IN-03).

The template can never be copied into itself. A template that **is** the target
repository is refused with a CLI error (`LBR-CLI-002`), and a template that **contains**
the target (for example `--template=.` while creating `./repo`) skips the target
worktree, so repeated `libra init --template=. repo` calls never nest
`repo/.libra/repo/.libra/…`. This also holds when the target path uses a symlink
or `..`. A template inside the target's `.libra` storage is refused before copying.
The resolved target is also used for the final repository check: a `missing/..`
alias can initialize its existing parent. On Unix, a path through an existing
non-directory component is rejected with `LBR-REPO-002` (exit 128) before any
repository files are written.

```bash
libra init --template /path/to/template
libra init --template=            # no template at all
```

### `--shared[=<MODE>]`

Specify that the repository is to be shared amongst several users (mirrors the Git
`--shared` flag for group permissions). Passing `--shared` without a value defaults to
`group`. When specifying a mode, use `--shared=<MODE>`. Supported values are `false`,
`umask`, `no`, `off`, `0`, `true`, `group`, `yes`, `on`, `1`, `all`, `world`,
`everybody`, `2`, or an octal file mode such as `0660`, `0640`, `0600`, or `0664`.

`group`/`true`/`1` is recorded in `core.sharedRepository` as `1`; `all`/`world`/`everybody`/`2`
is recorded as `2`; octal modes are masked with `0666` and persisted in `0%o` format (e.g. `0660`, `0666`). For example, `libra init --shared=0666 repo` leaves repository directories traversable (`2777`) and storage files such as `storage-format.json` (and `.libra/libra.db` on SQLite builds) at `0666`.
`umask`/`false`/`0` does not persist `core.sharedRepository` and removes any existing value on
re-initialization. Legacy Libra values (`group`, `all`, `umask`, `false`, `0775`) remain fully
readable and are rewritten to the Git format upon re-initialization. When `--shared` is omitted,
the cascade (`local` -> `global` -> `system`) for `core.sharedRepository` is honored.

Numeric modes are validated before any repository layout is written. The file owner must always
retain read and write permissions (`mode & 0600 == 0600`). Modes missing owner read/write access
such as `0400` or `0200` are rejected with `LBR-CLI-002` before any files are created.

Permissions for files and directories are computed separately aligning with Git's `calc_shared_perm`:
- Regular files receive shared bits overlay (`0660` for `group`, `0664` for `all`/`everybody`; numeric modes replace the lower 9 bits). Executable files copy read bits to execute bits (`mode |= (mode & 0444) >> 2`).
- Directories copy read bits to execute bits for directory traversal and receive the setgid bit (`02000`) whenever group access is present (`group`, `all`, or numeric mode with group read/write).
- The configured shared mode applies to all post-init writes: new loose objects (`0444`/`0440`) and their fanout directories (`2775`/`2750`), repack output (`.pack` and `.idx` files `0444` and `objects/pack` `2775`), the repository database (`libra.db`) and its SQLite sidecars (`0664`/`0640`), the index file (`0664`/`0640`), and post-init metadata write points (`COMMIT_EDITMSG`, `info/operation-pointer.json`, scope lease directories, `maintenance.lock`, `object-index-repair*`, and stash metadata directories). Unshared repositories (`umask`/`false`/`0` or unset) leave post-init objects and fanout directories at the process umask default without setting setgid.
- Post-init shared-permission helpers fail closed with path context instead of silently ignoring errors: failures reading `core.sharedRepository` surface `LBR-IO-001` (exit 128), and `chmod` failures on loose objects, packs/indexes, database creation/write transactions, index writes, `COMMIT_EDITMSG`, lease directories, `maintenance.lock`, or object-index repair paths surface `LBR-IO-002` (exit 128). Operation pointer (`info/operation-pointer.json`) and stash directory shared-mode failures also propagate without being ignored.
- Private signing keys in `vault.db` and its SQLite sidecars are strictly excluded and remain owner-only.
- Symlinks within the repository layout are never followed during permission sweeps.

For a Git conversion into an existing bare target, `--shared` updates the target
directory and newly created repository entries; pre-existing user files retain
their permissions.

```bash
libra init --shared shared-repo
libra init --shared=group shared-repo
libra init --shared=0660 shared-repo
```

### `--ref-format <FORMAT>`

Select the reference storage format or branch-name validation rules. Accepted values: `files`, `reftable`, `strict` (default), and `filesystem` (`--ref-format=` with an empty value clears/resets `GIT_DEFAULT_REF_FORMAT`, matching Git).

- Passing `files` or `reftable` (directly or via `GIT_DEFAULT_REF_FORMAT`) maps directly to the corresponding Git-compatible reference storage format (`extensions.refstorage=files|reftable` and `core.repositoryformatversion=1`), enforcing fail-closed mismatch guards on re-initialization (`TC-1708` / `TC-1709`, `#550`).
- Passing `strict` or `filesystem` preserves backward-compatible Libra branch-name validation rules (`strict` / `filesystem`).
- Combining conflicting `--ref-format` and `--ref-storage-format` values fails with `LBR-CLI-002` (exit `129`).

```bash
libra init --ref-format=files my-repo
libra init --ref-format=reftable my-reftable-repo
libra init --ref-format= my-default-repo
```

### `-q, --quiet`

Suppress progress and success output. Only errors are printed.

```bash
libra init -q my-project
```

## Common Commands

```bash
libra init
libra init my-project
libra init --bare my-repo.git
libra init -b develop
libra init --object-format sha256
libra init --from-git-repository ../old-project
libra init --vault false
libra init --shared group shared-repo
```

## Human Output

Default human mode writes staged progress to `stderr` and the final confirmation to `stdout`.

Phases include:

- `Creating repository layout ...`
- `Initializing database ...`
- `Setting up refs ...`
- `Converting from Git repository at ...` when `--from-git-repository` is used
- `Generating PGP signing key ...` when vault signing is enabled

Success output uses past tense:

```text
Initialized empty Libra repository in /path/to/repo/.libra
  branch: main
  signing: disabled
```

`--quiet` suppresses both progress and the final success summary.

## Structured Output

`libra init` supports the global `--json` and `--machine` flags.

- `--json` writes one success envelope to `stdout`
- `--machine` writes the same schema as compact single-line JSON
- both suppress progress output
- `stderr` stays clean on success, including `--from-git-repository`

Example:

```json
{
  "ok": true,
  "command": "init",
  "data": {
    "path": "/path/to/repo/.libra",
    "bare": false,
    "initial_branch": "main",
    "object_format": "sha1",
    "ref_format": "strict",
    "repo_id": "a1b2c3d4-e5f6-7890-abcd-ef1234567890",
    "vault_signing": false,
    "converted_from": null,
    "ssh_key_detected": "/Users/alice/.ssh/id_ed25519",
    "warnings": [],
    "reinitialized": false
  }
}
```

## Design Rationale

### SQLite instead of flat files for metadata

Git stores configuration in flat `.git/config` (INI format), refs as individual files under
`.git/refs/`, and reflogs as append-only text files. This approach suffers from race conditions
on concurrent writes, requires directory-level locking (`*.lock` files), and makes atomic
multi-ref updates impossible without the `packed-refs` mechanism.

Libra stores all metadata (config, refs, reflogs, rebase state) in a single SQLite database
at `.libra/libra.db`. SQLite provides ACID transactions, concurrent-reader/single-writer
semantics via WAL mode, and efficient queries without scanning the filesystem. This design
eliminates an entire class of corruption bugs that plague Git on networked filesystems (NFS,
CIFS) and makes operations like "find all branches matching a pattern" O(log n) instead of
a directory walk.

### Vault signing enabled by default

Modern development workflows increasingly require commit provenance (signed commits for
supply-chain security, verified merges in CI). Git leaves signing as a manual opt-in
requiring external GPG/SSH key management. Libra takes the opposite stance: vault-backed
PGP signing is enabled at `init` time, generating a key automatically. Developers who do
not need signing can opt out with `--vault false`, but the secure-by-default path means
new repositories are immediately ready for verified workflows without additional setup.

### `--separate-git-dir <PATH>` vs removed `--separate-libra-dir`

As of Wave AF (`CFP-07` / `#740`), non-bare `libra init --separate-git-dir <PATH>` is **supported**: repository metadata is stored at `<PATH>`, `<worktree>/.libra` is written as a `gitdir:` pointer file, `core.worktree` is persisted, and full read/write commands run in that pointer layout (`--bare --separate-git-dir` remains refused). Legacy `--separate-libra-dir` remains parsed and refused with `LBR-CLI-002` (exit `129`) and a migration hint (`D25` intentional difference). **Migrating an existing separate-layout or Git `--separate-git-dir` repository** can also run:

```bash
libra init --from-git-repository <worktree> <new-dir>
# or point directly at the pointer file:
libra init --from-git-repository <worktree>/.git <new-dir>
```

`--from-git-repository` resolves the `gitdir:` pointer (absolute, or relative to the
pointer file) before converting, copying objects and refs into the new Libra repository.

### `--recurse-submodules`

Not implemented (D25): the flag is parsed and refused with `LBR-CLI-002` and a hint to
run `libra submodule init` after creating the repository, instead of a parse error.

### `--from-git-repository` instead of Git's lack of import

Git has no built-in concept of importing from another VCS format into itself at init time;
the closest equivalent is `git clone --local`. jj provides `jj git init --git-repo` for
co-located operation with a Git backend. Libra's `--from-git-repository` provides a one-time,
one-directional import that copies objects and refs from a local Git repository into a new
standalone Libra repository. This is a deliberate design choice: rather than wrapping Git
(as jj does), Libra creates a fully independent `.libra` store, making it a standalone VCS
rather than a Git frontend.

### Default branch follows `init.defaultBranch`

Following the industry-wide convention shift, Libra falls back to `main` as the initial
branch name. `init.defaultBranch` supplies the default when configured, and `-b` /
`--initial-branch` overrides all config scopes for one new-repository invocation. Local/global
encrypted values are decrypted before validation. An empty or invalid configured branch fails
with `LBR-CLI-002` before repository layout is written; unreadable local/global config fails
with `LBR-IO-001`, while an unreadable or unsupported system scope is skipped. Exception: a
global config store whose schema is newer than this Libra binary is skipped with a one-time
deduplicated warning instead of failing (see `LBR-CONFIG-001`). A Git conversion
reports the source `HEAD` branch instead of using this default.

### jj comparison

jj (`jj git init`) wraps a Git backend and does not create its own object store; it stores
jj-specific metadata (operation log, view) alongside the `.git` directory. Libra creates a
fully independent `.libra` store with its own object format, making it a standalone VCS
rather than a Git frontend. The `--from-git-repository` flag provides a one-time import path
rather than ongoing cohabitation.

## Parameter Comparison: Libra vs Git vs jj

| Parameter / Flag | Git | jj | Libra |
|---|---|---|---|
| Initialize in current dir | `git init` | `jj git init` | `libra init` |
| Initialize in named dir | `git init <dir>` | `jj git init <dir>` | `libra init <dir>` |
| Bare repository | `git init --bare` | No direct equivalent | `libra init --bare` |
| Initial branch name | `git init -b <name>` / `--initial-branch` | No direct flag (uses `trunk()` revset config) | `libra init -b <name>` / `--initial-branch` |
| Object hash format | `git init --object-format=sha256` | Inherits from Git backend | `libra init --object-format sha256` |
| Template directory | `git init --template=<dir>` | N/A | `libra init --template <dir>` |
| Shared permissions | `git init --shared[=<mode>]` | N/A | `libra init --shared[=<mode>]` |
| Separate storage dir | `git init --separate-git-dir=<dir>` | `jj git init --colocate` | `libra init --separate-git-dir <dir>` (non-bare; `--separate-libra-dir` removed) |
| Import from Git repo | N/A (use `git clone --local`) | `jj git init --git-repo <path>` | `libra init --from-git-repository <path>` |
| Vault / signing bootstrap | N/A (manual GPG/SSH setup) | N/A | `libra init --vault <bool>` (default: true) |
| Ref storage format | `git init --ref-format=<format>` (Git 2.45+) | N/A | `libra init --ref-format <format>` |
| Quiet mode | `git init -q` / `--quiet` | N/A | `libra init -q` / `--quiet` |
| Structured JSON output | N/A | N/A | `libra init --json` / `--machine` |
| Recurse submodules | `git init` + `git submodule init` | N/A | N/A (submodules not supported) |

## Error Handling

Every `InitError` variant maps to an explicit `StableErrorCode`.

| Scenario | Error Code | Exit | Hint |
|----------|-----------|------|------|
| Invalid argument (bad branch name, bad format) | `LBR-CLI-002` | 129 | varies by argument |
| Empty or invalid `init.defaultBranch` | `LBR-CLI-002` | 129 | fix the local/global value or use `--initial-branch <name>` |
| Unreadable local/global default config (including `init.templateDir`, `init.defaultObjectFormat`, and post-init `core.sharedRepository` reads) | `LBR-IO-001` | 128 | pass the explicit CLI flag to bypass the lookup, or repair the config database named in the error (`libra config --global` cannot repair a repository's local database) |
| Post-init shared-permission `chmod` failure (objects, pack/idx, database/write txn, index, `COMMIT_EDITMSG`, lease dirs, `maintenance.lock`, or object-index repair paths) | `LBR-IO-002` | 128 | inspect permissions or filesystem state on the reported path and retry |
| Storage root is the Libra home (`~/.libra`) | `LBR-CLI-002` | 129 | "choose a project subdirectory, e.g. `libra init <project>`" |
| `--from-git-repository` on an ordinary already-initialized repo | `LBR-CLI-002` | 129 | "convert into a fresh directory instead" |
| Re-initializing with a different `--object-format` | `LBR-REPO-003` | 128 | "create a new repository with `libra init --object-format <format>` instead" |
| Re-initializing a repository whose stored `core.objectformat` is unknown (read-only, no-migration check before any layout top-up; never falls back to `sha1`) | `LBR-REPO-002` | 128 | inspect or repair `core.objectformat` (supported values: `sha1`, `sha256`, `blake3`) |
| Required storage path exists but is not a directory (`.libra` for non-bare; `objects`, `info`, or `hooks` for bare; checked before reinit banner and writes; bare `libra.db` is a file by design) | `LBR-REPO-002` | 128 | "remove or relocate the file, or choose a different target directory" |
| `--from-git-repository` while another Git conversion is in progress | `LBR-CONFLICT-002` | 128 | "let the running conversion finish, or terminate it and retry" |
| `--from-git-repository` retry refused (corrupt/unknown marker, symlink storage root, unverifiable owner, or source mismatch) | `LBR-REPO-003` | 128 | manual recovery command (`mv <storage> <storage>.incomplete-<ts>`) |
| Conversion rollback cleanup failed (warning appended) | (primary code) | 128 | warning with failed paths + manual recovery command; `CONVERSION_IN_PROGRESS` preserved |
| Source Git repository not found | `LBR-IO-001` | 128 | -- |
| Source is not a valid Git repository | `LBR-CLI-003` | 129 | "a valid Git repository must contain HEAD, config, and objects" |
| Template directory not found | `LBR-IO-001` | 128 | -- |
| Path is not valid UTF-8 | `LBR-IO-001` | 128 | -- |
| Conversion from Git failed | `LBR-REPO-003` | 128 | -- |
| Vault initialization failed | `LBR-INTERNAL-001` | 128 | Issues URL |
| I/O error (permissions, disk) | `LBR-IO-001` | 128 | -- |
| Database initialization failed | `LBR-INTERNAL-001` | 128 | Issues URL |

## Vault And Identity

- `libra init` initializes the repository vault and PGP key by default, but does not enable automatic commit signing (`vault.signing` is left unset, JSON reports `"vault_signing": false`, and human output prints `signing: disabled`)
- To enable automatic commit signing, set `libra config commit.gpgSign true` or `libra config vault.signing true`, or sign individual commits with `libra commit -S` / `--gpg-sign` (precedence: last CLI signing flag > `commit.gpgSign` > explicit `vault.signing=true` > unsigned)
- `--vault false` skips vault setup and writes `vault.signing=false`
- Existing repositories that already have `vault.signing=true` keep that setting on re-initialization
- When initializing the vault PGP key, Libra resolves identity from:
  1. target repository local config
  2. global config
  3. `GIT_COMMITTER_*`, `GIT_AUTHOR_*`, `EMAIL`, `LIBRA_COMMITTER_*`
  4. built-in fallback: `Libra User <user@libra.local>`

This is intentionally less strict than `libra commit`: missing identity does not block repository creation.

## Git Import

`--from-git-repository <path>` fetches objects and refs from a local Git repository and configures
`origin` plus the imported branch layout.

- the source path must point to a valid local Git repository
- `converted_from` in JSON output reports the canonical source Git directory
- empty Git repositories fail with a repo-state error because there are no refs to import
- failures and Unix `SIGINT`/`SIGTERM` roll back the newly created storage root, target directory (if created by this run), vault artifacts, and generated root/nested `.libraignore` files while keeping user files and the source `.git` intact; rollback failures preserve the original error code, keep `CONVERSION_IN_PROGRESS`, and print a warning with a manual recovery command
- hard-killed conversions can be safely retried with the same source (moving the incomplete storage root aside to `<storage>.incomplete-<ts>`, or `-1`/`-2`… on collision); for legacy unmarked partial `.libra` directories, run `mv .libra .libra.incomplete && libra init --from-git-repository <source>`

## Compatibility Notes

- `--separate-libra-dir` is removed (`D25` intentional difference; fails with `LBR-CLI-002` and migration hint). Non-bare `--separate-git-dir <PATH>` is supported (`CFP-07`), writing a `gitdir:` pointer file and persisting `core.worktree`.
- Non-bare repositories without `--separate-git-dir` use the standard `.libra/` directory inside the worktree.

Migration for old separate-layout repositories (`--separate-libra-dir`):

```bash
rm .libra
mv /path/to/separate/storage .libra
```

> Pointer layout (`--separate-git-dir`): since Wave AF (`CFP-07`), `pointer_layout_permits` restrictions are removed and full read/write commands operate on `gitdir:` pointer layouts.

reinit warns with git's ignored initial-branch line.

Repository commands validate `core.repositoryformatversion` and `extensions.*` before running: a version above 1, a version-0 repository carrying `extensions.objectformat`, or a version-1 repository carrying an unsupported extension fails with `LBR-REPO-002`. `config` is exempt so the offending keys can be repaired.

Version 1 also validates `extensions.objectformat` against `core.objectformat` (invalid or mismatched values are `LBR-REPO-002`) and `extensions.refstorage` (`files` and `reftable` accepted, other values invalid).

## Wave AE Notes (`GIC-16`)

- Repositories initialized with non-SHA-1 object formats (`sha256` / `blake3`) now record `core.repositoryformatversion=1` together with `extensions.objectformat=<format>` (`TC-1706`).
- Recognizes and accepts Git's `extensions.noop` (and `extensions.noop-no-arg`) no-op repository extensions alongside `extensions.objectformat` and `extensions.refstorage`.

## Wave AF & `R261209-01` Notes (`GIC-01`, `CFP-07`, `CFP-13`, `#550`)

- **`--ref-format=files|reftable` & `GIT_DEFAULT_REF_FORMAT` (`GIC-01` + `R261209-01` / `#550`)**: `--ref-format=files|reftable` and `GIT_DEFAULT_REF_FORMAT=files|reftable` (plus empty `--ref-format=` reset) now map directly to the corresponding reference storage format (`extensions.refstorage=files|reftable` + `core.repositoryformatversion=1`) with fail-closed re-initialization mismatch checks while keeping `--ref-format=strict|filesystem` backward compatibility (`TC-1708`/`TC-1709`); `snapshot.rs` closes `DEFER-IN-01` (`beneath` hardening) and `DEFER-IN-03` (Windows reparse-point `FILE_FLAG_OPEN_REPARSE_POINT`/`beneath` no-follow & stat short-circuit bypass).
- **`--separate-git-dir` pointer layout (`CFP-07` / `#740`)**: non-bare `init --separate-git-dir <PATH>` creates repository metadata at `<PATH>`, writes a `gitdir:` pointer file at `<worktree>/.libra`, and persists `core.worktree` (`--bare --separate-git-dir` remains refused); full read and write commands now operate on pointer layouts (`pointer_layout_permits` removed).
- **`--ref-storage-format` (`CFP-13` / `#750`)**: accepts `files`, `reftable`, `sqlite`, or `redb` (and `GIT_DEFAULT_REF_STORAGE_FORMAT` / `GIT_REF_STORAGE_FORMAT`), persisting `extensions.refstorage` and `core.repositoryformatversion=1` for Git compatibility formats (`files`/`reftable`) with fail-closed re-initialization mismatch checks.

## Wave AH Notes (`GIC-02`, `GIC-14`)

- **Conditional include preflight on re-init (`GIC-02` / `#557`)**: evaluates bounded `-c include.path` and `-c includeIf.{onbranch,gitdir,gitdir/i}` on re-initialization, failing closed with `fatal: bad config line <N> in file <path>` before any repo mutation on malformed included files (`TC-1703`).
- **Global `--bare` inheritance & immutability (`GIC-14` / `#944`)**: `libra --bare init <dir>` creates an identical bare repository to `libra init --bare <dir>`, and running `libra --bare <cmd>` against an existing non-bare repository never mutates `core.bare` in `config_kv`.
