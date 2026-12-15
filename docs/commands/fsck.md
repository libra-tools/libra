# `libra fsck`

Verify repository integrity by checking objects, refs, and index.

## Synopsis

```
libra fsck [OPTIONS] [OBJECT]
```

## Description

`libra fsck` verifies the integrity of objects, references, and index files in a Libra repository.
It is analogous to `git fsck` and serves as the primary diagnostic tool for detecting repository
corruption, broken references, or data inconsistencies.

Global structured-error flags such as `--json` and `--machine` are honored on
failure paths. For example, invalid object IDs return the standard Libra CLI
error envelope on stderr instead of bypassing the dispatcher.

The command performs the following checks:

- **Object hash integrity**: Recomputes SHA1/SHA256 hash and verifies it matches the stored hash
- **Object format validity**: Validates object structure (blob, tree, commit, tag)
- **Ref consistency**: Verifies all references point to existing, valid objects
- **Index integrity**: Validates index file structure and cross-references entries with object storage
- **Reachability analysis**: Detects dangling and unreachable objects via BFS from refs, reflogs, and index
- **Broken-link connectivity**: Confirms that each commit's tree and parents, and each tree entry, exist. Missing targets print Git-style `broken link from <type> <oid>` / `to <type> <oid>` plus `missing <type> <oid>` and fail the run. Commits listed in `.libra/shallow` are treated as roots: their parents are not demanded. A corrupt `.libra/shallow` file fails closed (`LBR-REPO-002`). Objects marked intentionally absent (obliteration tombstones) are reported as `intentionally absent` and do not fail the run or appear in `broken_links`. `--heal` runs before this walk. `--json` adds `broken_links` and `missing_objects` arrays.
- **Multi-pack-index integrity**: Under `--full` (the default), fsck verifies an existing multi-pack-index (`objects/pack/multi-pack-index`), checking structural length/truncation, trailing checksum, strictly ascending OID order and fanout alignment, and every object's pack reference and offset against the paired pack `.idx` and `.pack` files.

## Options

### `[OBJECT]`

Check a single object by ID. When not provided, checks all objects in the repository.

```bash
libra fsck 2f24194cb3d41c1ac5b1f40c4c9331a2a40a76a7
```

### `-v, --verbose`

Print detailed progress information during verification.

```bash
libra fsck --verbose
```

### `--progress` / `--no-progress`

fsck --progress and --no-progress are booleans. Passing multiple boolean flags resolves last-one-wins, and any subcommand-level boolean overrides a root-level `--progress=<MODE>` flag (while root-level `libra --progress=none fsck` suppresses progress when no subcommand boolean is given). Separated values such as `libra fsck --progress=text` exit 129 (`LBR-CLI-002`), and `libra fsck --progress <object-id>` preserves `<object-id>` as a positional argument. Object directory and pack progress lines stay on stdout in Libra (Git writes progress to stderr). When a valid `objects/pack/multi-pack-index` is present, fsck --progress prints MIDX verification progress on stderr (`Verifying OID order in multi-pack-index` and `Verifying object offsets`), while `--no-progress` suppresses both lines and missing or corrupt MIDX files omit them.

```bash
libra fsck --progress                # Show object directory / pack progress lines
libra fsck --no-progress             # Suppress progress lines
libra fsck --progress <object-id>    # Verify a single object without consuming its OID as a mode
libra --progress=none fsck           # Suppress progress via root-level global mode
```

### `--no-reflogs`

Skip reflog validation. By default, reflogs are used as starting points for reachability analysis.
Excluding reflogs may cause more objects to be reported as dangling.

```bash
libra fsck --no-reflogs
```

### `--unreachable`

Report all unreachable objects, not just dangling commits.

```bash
libra fsck --unreachable
```

### `--dangling`, `--no-dangling`

Control reporting of dangling objects. Default is to report dangling commits only (matching git fsck behavior).

- `--dangling` or `--dangling=true`: Report dangling commits
- `--no-dangling`: Hide dangling object reports

```bash
libra fsck --dangling          # Report dangling commits (default)
libra fsck --no-dangling       # Hide dangling reports
```

### `--name-objects`

Show human-readable names for objects in verbose output. Names are collected from:
- Refs: `refs/heads/master`, `refs/tags/v1.0`
- Reflogs: `HEAD@{1778158193}`, `refs/heads/main@{1778158193}`
- Index: `:path/to/file.txt`

```bash
libra fsck --verbose --name-objects
```

### `--lost-found`

Write dangling/unreachable objects to `.libra/lost-found/` directory:
- `lost-found/commit/<hash>`: For commit and tree objects (stores hash)
- `lost-found/other/<hash>`: For blob objects (stores actual content)

This option implies `--no-reflogs` for dangling detection, matching `git fsck --lost-found` behavior.

```bash
libra fsck --lost-found
```

### `--root`

Report root commits (commits with no parents).

Output format: `root <commit-hash>`

```bash
libra fsck --root
```

### `--tags`

Report tagged commits.

Output format: `tagged commit <commit-hash> (<tag-name>)`

```bash
libra fsck --tags
```

### `--connectivity-only`

Only check object existence, skip content validation. Significantly faster but does NOT detect:
- Hash mismatches (content corrupted but object exists)
- Format errors (object cannot be parsed)

Still detects missing objects referenced by commits, trees, or refs, including
Git-style broken-link reports. Shallow-boundary commits do not demand their
parents. A corrupt `.libra/shallow` file still fails closed.

```bash
libra fsck --connectivity-only
```

### `--strict`

Apply additional format and graph checks (these are reported as errors, so they
cause a non-zero exit):

- commit author/committer emails must contain `@`, and their timezones must be a
  well-formed `±HHMM` offset (format only — the numeric range is not checked,
  matching Git, which accepts e.g. `+9999`);
- a commit's tree and parents must exist with the expected object types
  (existence is also checked without `--strict`; `--strict` adds type checks);
- a tree's entries must exist with object types matching their mode, and be in
  Git's canonical sort order.

Shallow-boundary commits listed in `.libra/shallow` skip the parent-existence
check in every mode, including `--strict`.

```bash
libra fsck --strict
```

Note: this is an intentionally narrowed subset of `git fsck --strict`. The
`.gitmodules`/HFS+/NTFS pathname checks and per-message `fsck.<msg-id>` severity
configuration are not implemented.

### Severity: warnings vs errors

Every finding carries a severity from Git's message-id table. Errors (reported
as `error in ...`) cause a non-zero exit; warnings (reported as `warning in
...`) do not — unless `--strict` escalates them to errors:

- trees with zero-padded file modes (e.g. `040000` instead of `40000`) are a
  warning by default: `warning in tree <oid>: zeroPaddedFilemode: contains
  zero-padded file modes`, exit 0; `fsck --strict` reports the same finding as
  `error in ...` with a non-zero exit.

`--json` reports each finding with a `severity` field (`warning` / `error`);
the exit decision follows the same rule (only errors count).

### `--full` / `--no-full`

Verify packfile integrity. This is **on by default** (like Git); pass
`--no-full` to skip it. Each `.pack` is checked against its trailing checksum
and each `.idx` against its index checksum, so corruption (including a truncated
or body-corrupt pack) is reported as an error with a non-zero exit. The check
reads raw bytes and does **not** decode pack objects, so a corrupt pack is
reported rather than crashing.

```bash
libra fsck --full      # default behaviour, stated explicitly
libra fsck --no-full   # skip packfile verification
```

### `--heal`

Repair missing or corrupted objects (a Libra extension; Git's `fsck` has no
equivalent). For every object that is referenced but absent, or present but
whose bytes no longer hash to its object ID, `--heal` re-fetches a fresh copy
from the configured **durable tier** (the `LIBRA_STORAGE_*` remote, e.g. S3/R2),
verifies that the fetched bytes hash to the requested OID, and writes the object
into the local store (overwriting a corrupt copy in place).

Safety guarantees:

- **Never fabricates.** Only a payload that verifies against its OID is written;
  an object absent from the durable tier is reported as *unrecoverable*, not
  invented.
- **Respects obliteration.** Objects marked intentionally absent (obliterated)
  are skipped, never resurrected.
- **Bounded and redacted.** The durable-tier fetch uses the same bounded
  429/`Retry-After` backoff as other remote operations, and failure messages are
  credential-redacted.
- **Fails closed with linked worktrees (W0 hard gate).** `--heal` discovery
  walks only the shared refs/reflogs/index roots — it does not cover every
  worktree's private index, sequencer rows or sidecars, so on a repository that
  has (or had) linked worktrees it refuses up front with `LBR-REPO-003`. Run
  `libra maintenance run` for the inventory-complete reachability walk. The
  refusal is NOT lifted by removing the linked worktrees — the repository's
  worktree history is retained on purpose — so `--heal` stays unsupported on
  such repositories until its discovery is worktree-complete.

Heal runs *before* the integrity checks, so the exit code reflects the
post-repair state: if every problem object was healed, `fsck` exits `0`; objects
that could not be recovered keep the exit non-zero. With no durable tier
configured, every candidate is reported unrecoverable. The repair summary is
printed to stdout (and included as a `heal` object under `--json`/`--machine`).

```bash
LIBRA_STORAGE_TYPE=r2 …  libra fsck --heal        # repair from the durable tier
libra --json fsck --heal                           # structured { …, heal: { healed, unrecoverable, … } }
```

## Examples

```bash
# Full integrity check
libra fsck

# Verbose output with object names
libra fsck --verbose --name-objects

# Find dangling commits
libra fsck --dangling

# Write dangling objects to lost-found
libra fsck --lost-found

# Report root commits
libra fsck --root

# Report tagged commits
libra fsck --tags

# Fast connectivity check
libra fsck --connectivity-only

# Stricter commit/tree format and graph checks
libra fsck --strict

# Check single object
libra fsck abc123def456...
```

## Output Format

### Diagnostic Messages (stdout)

Diagnostic messages are printed to stdout and do NOT cause non-zero exit codes:

```text
missing <type> <object-id>
hash mismatch <type> <object-id>
dangling <type> <object-id>
unreachable <type> <object-id>
```

### Error Messages (stderr)

Error messages are printed to stderr and cause non-zero exit codes:

```text
bad object sha1: <type> <object-id>
bad tree: <object-id>
unknown type: <type> <object-id>
missing author: <object-id>
missing committer: <object-id>
bad ref content: <ref-name>: invalid hash format
index corruption: <details>
```

### Clean Repository

No output (silent success).

### With Dangling Objects

```text
dangling commit 8ae045f3b2c1d9e7f6a5b4c3d2e1f0a9b8c7d6e5
```

### With Missing Object

```text
missing commit 6678874f0d5b658ae5c88b04020c64219f51f743
```

### With a Broken Link

A commit or tree that names an object that is not in storage (and is not a
shallow-boundary parent) prints both the Git-style link and the missing object:

```text
broken link from commit 9f8e7d6c5b4a3210fedcba9876543210abcdef12
              to commit 6678874f0d5b658ae5c88b04020c64219f51f743
missing commit 6678874f0d5b658ae5c88b04020c64219f51f743
```

`--json` includes the same facts in `broken_links` and `missing_objects`.

## Exit Codes

| Exit Code | Meaning |
| --------- | ------- |
| 0 | All checks passed, or only dangling/unreachable objects found (informational) |
| 1 | Errors found: hash mismatch, invalid format, missing objects, broken refs, index corruption |
| 1 | Fatal error: not a repository, invalid object ID, database error |

**Note**: 
- `dangling` and `unreachable` are informational only and do NOT cause non-zero exit codes.
- `missing`, `hash_mismatch`, and format errors cause exit code 1.

## Implementation Details

### Check Stages

The fsck command performs checks in the following order:

1. **Directory scan**: Enumerate all loose objects and pack files
2. **Object verification**: Verify hash integrity and format for each object
3. **HEAD validation**: Check HEAD points to a valid ref
4. **Reflog check**: Validate objects referenced in reflog entries
5. **Ref validation**: Verify all refs point to valid objects
6. **Index validation**: Check index file structure and entry integrity
7. **Connectivity check**: Re-verify all objects with optional name resolution
7b. **Broken-link walk**: Report missing commit parents, trees, and tree entries (`broken link` + `missing`); shallow-boundary commits skip parents
8. **Reachability analysis**: Identify dangling and unreachable objects via BFS
9. **Root commit report**: (with `--root`) List commits with no parents
10. **Tag report**: (with `--tags`) List tagged commits

### Object Types

Libra supports the same object types as Git:

- **blob**: File content
- **tree**: Directory listing with mode, name, and object references
- **commit**: Snapshot metadata with tree, parents, author, committer
- **tag**: Annotated tag with required `object`, `type`, `tag`, and `tagger`
  headers plus an optional message. Missing or malformed tag headers fail fsck
  with tag-specific diagnostics such as `missing tagger`.

### Hash Algorithms

Libra supports both SHA1 and SHA256 hash algorithms, determined by repository configuration.

### Reflog Behavior

By default, objects mentioned in reflogs are considered reachable and not reported as dangling.
Use `--no-reflogs` to exclude reflog entries from reachability analysis.

## Blake3 repositories

`fsck` verifies loose-object and pack trailers with the repository object hash algorithm, including BLAKE3 when `core.objectformat=blake3`.
