# `libra reset`

Move `HEAD` and reset the index or working tree depending on the selected mode.

## Synopsis

```
libra reset [--end-of-options] [<target>] [--soft | --mixed | --hard | --merge | --keep]
libra reset -p/--patch [<tree-ish>] [--] [<pathspec>...]
libra reset <pathspec>...
libra reset [--end-of-options] [<tree-ish>] [--] <pathspec>...
libra reset [<tree-ish>] --pathspec-from-file=<file> [--pathspec-file-nul]
libra reset --recover --list
libra reset --recover <uuid> [--confirm <path>]
```

## Description

`libra reset` moves the HEAD reference to a target commit and optionally resets the index and working tree to match. Five modes control how much state is affected:

- **`--soft`**: moves HEAD only. The index and working tree are untouched, so all differences between the old HEAD and the target appear as staged changes. Useful for squashing commits.
- **`--mixed`** (default): moves HEAD and resets the index. The working tree is untouched, so changes appear as unstaged modifications. Useful for un-staging files.
- **`--hard`**: moves HEAD, resets the index, and restores the working tree. All uncommitted changes are discarded. After restoring the working tree, `reset --hard refreshes ctime, mtime, dev, ino, and size to the Git index encoding` for unchanged entries so `libra diff-files --name-only` is empty. Any unmerged index paths (stages 1–3, such as modify/delete conflicts) that do not exist in the target tree are removed from the working tree rather than left behind as untracked files; gitlink (`160000`) entries remain excluded. To guard against concurrent writes and crashes, `--hard` uses backup-first atomic no-replace isolation under `<gitdir>/info/reset-recovery/<uuid>/backups/`, fsynced per-phase recovery manifests (`INTENT`/`BACKED_UP`/`INSTALLED`/`COMMITTED`/`ROLLED_BACK`), worktree `ScopeLease` lock-held verification, and a single-transaction atomic ref CAS + reflog + `operation_journal` commit receipt on both Redb and SQLite; concurrent in-place edits or path recreations fail closed (`LBR-CONFLICT-002`, preserving both contents), external ref moves after commit are never overwritten or rolled back, and quarantined backups remain on disk until explicitly confirmed. Useful for fully reverting to a known state.
- **`--merge`**: resets HEAD/index and updates paths changed between the old HEAD and target, while preserving unstaged changes whose index entry already matches the target. It refuses before mutation when a target/index change would overwrite an unstaged path. Like Git, `--merge` resets unmerged paths to the target (from merge, cherry-pick, or rebase conflicts): conflicted worktree files are replaced with the target content and paths absent from the target are deleted, making `libra reset --merge HEAD` the standard way to abort a merge. Migration note: callers that relied on earlier versions preserving conflict markers in the worktree should save those files before running `--merge`.
- **`--keep`**: resets HEAD/index and updates paths changed between the old HEAD and target, but refuses when any such path has staged or unstaged local changes. Local changes on unaffected paths are preserved.

Both preserving modes perform a complete preflight before writing. Their exact original index bytes and affected worktree entries (including conflicted regular files, executable bits, symlinks, and missing paths) are snapshotted without following symlinks; a worktree or final ref-update failure restores both snapshots, so a failed reset does not partially move or rewrite the repository. Worktree traversal never follows a symlink ancestor (including an ignored symlink): unsafe writes fail and rollback without touching the link target. Corrupt index/tree paths that escape the worktree or target `.libra` metadata are rejected.

When `--hard` restores a tree entry whose mode is `120000`, Libra creates a
real symlink on Unix from the stored link target bytes. When
`core.symlinks=false` (the default on Windows), the link target bytes are
written as a regular worktree file instead, matching Git. If a regular file
currently occupies that path, it is replaced; if a symlink or Windows directory
reparse point currently occupies a path that should become a regular file, the
link itself is removed before writing without touching its target. Explicit
`core.symlinks=true` on platforms that cannot create symlinks reports an
unsupported diagnostic.

A path-scoped reset removes an intent-to-add entry (`libra add -N`) from the
index, leaving the worktree file untracked — Git's `reset <path>` behavior. The
same applies to `libra restore --staged`.

When pathspecs are provided, the command performs a targeted mixed reset: only the named files are reset in the index to match the target tree-ish (commit, annotated tag, or tree such as `HEAD^{tree}`), without moving HEAD; whole-tree resets continue to require a commit-ish target. This is the primary way to un-stage specific files. Like Git, a bare first positional that is a known path and not a revision is treated as a pathspec with target `HEAD`, so `libra reset src/lib.rs` is equivalent to `libra reset HEAD -- src/lib.rs`. If a token is both a revision and a filename (including a tree-ish token followed by additional pathspecs without `--`), reset refuses it as ambiguous (`LBR-CLI-002`, exit 129); use `libra reset <revision> -- <file>` for a target revision or `libra reset -- <file>` for a path. Pathspecs are incompatible with `--soft`, `--hard`, `--merge`, and `--keep`. When a pathspec reset restores a symlink from the target commit or tree, the index entry keeps mode `120000` and the blob remains the link target bytes. Following Git, plain names match files exactly or directories by prefix (`.` matches the current directory, and relative paths resolve from the current subdirectory); wildcard or `:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)` specs are expanded through the shared pathspec engine (`--literal-pathspecs` turns them literal), and when `:(icase)` is used from a subdirectory without `:(top)`, the current working directory prefix remains literal while case-folding applies only to the pathspec body. For every selected path across both the target tree and all current index stages (0–3), all conflict stages are cleared and replaced by the target entry (or removed when absent from the target); file/directory transitions also clear conflicting stage-0 ancestors or descendants while preserving unselected stage 1–3 entries.

### Unborn HEAD

When `HEAD` is unborn (for example, on a freshly initialized repository or after `libra switch --orphan <name>` / `libra checkout -f --orphan <name>`) and no explicit target is provided:

- `libra reset` (default `--mixed`) and `libra reset --hard` clear the index atomically while leaving working-tree files untouched (they become untracked) and keeping the current branch name and unborn `HEAD` unchanged. Human output is silent (matching Git), and `--json` / `--machine` keep the existing schema with empty strings for `commit`, `short_commit`, and `subject`, `null` for `previous_commit`, the cleared entry count in `files_unstaged`, and `0` in `files_restored`.
- If `.libra/index` is a symbolic link, reset fails closed with `LBR-CLI-003` (`refusing to reset index: index is a symbolic link`) without following or modifying the link target.
- `libra reset --soft` and any explicit target (including explicit `libra reset HEAD` and `libra reset --hard HEAD`) still fail closed on an unborn `HEAD` with `LBR-REPO-003` (exit 128).

### Crash recovery and `--recover`

When an interrupted `libra reset --hard` leaves an unfinished manifest under `<gitdir>/info/reset-recovery/<uuid>.json`, Libra blocks `status` and all mutating commands (including `read-tree`, cross-worktree `worktree remove` / `worktree move`, and `cloud restore`) with `LBR-CONFLICT-002` (exit 128), naming the `operation_id` and `manifest_path`:

- `libra reset --recover --list`: lists every recovery manifest with its UUID, status, manifest path, and remaining unconfirmed backup paths (read-only; allowed while recovery is pending).
- `libra reset --recover <uuid>`: idempotently completes or rolls back only `<uuid>` under the worktree `ScopeLease`, converging the outer operation status while preserving quarantined backups.
- `libra reset --recover <uuid> --confirm <path>`: deletes only the explicitly named quarantined backup file belonging to `<uuid>`. Unknown UUIDs and paths outside that manifest fail with `LBR-CLI-003` (exit 129); missing paths, directory prefixes, and globs fail with `LBR-CLI-002` (exit 129) without altering any backup or manifest. After recovery completes, `--list` continues showing unconfirmed backups until each is confirmed.

A whole-tree reset (no pathspecs) ends a stopped sequence item only when its resulting index has no unresolved conflict stages: it clears a stopped single-commit cherry-pick or revert, so the next pick or revert starts cleanly. A multi-commit sequence keeps its remaining commits and records that the stopped commit was concluded here; finish it with `libra cherry-pick --skip` (or `--quit`) or `libra revert --skip` to apply remaining commits on the reset target. `libra revert --abort` instead restores the pre-revert HEAD/index/tracked files and discards later tracked changes. A reset with pathspecs changes no sequence state, and in-progress rebase metadata is left alone. A whole-tree reset also clears an in-progress merge (`merge-state.json`); if that merge held an autostash, the held commit is promoted into the stash list first. Promotion failure leaves both merge sidecars in place and still exits 0 with a warning naming `libra merge --abort`. When a merge is in progress or the index contains unmerged entries, whole-tree `--soft` and `--keep` resets refuse before writing with `Cannot do a soft reset in the middle of a merge.` or `Cannot do a keep reset in the middle of a merge.` (`LBR-REPO-003`, exit 128, matching Git). Because `--merge` clears unmerged conflict stages by resetting those paths to the target, it also concludes any stopped cherry-pick or revert sequence (just like `--mixed` and `--hard`). If the post-reset index cannot be read, state is also preserved with a warning; the already-completed reset is not rolled back. If other bookkeeping fails, the reset still succeeds and the leftover state is named in a warning. In a repository with linked-worktree history (including removed worktrees), a common-storage revert sidecar without proven main-worktree ownership is left byte-for-byte unchanged. Reset still succeeds and warns to inspect it with `libra worktree doctor`; it neither deletes that evidence nor assigns it a new owner.

`libra reset -p` / `--patch` interactively selects hunks. Against `HEAD` (also `@` or a bare `-p`) the session asks `Unstage this hunk` and reverses the cached diff onto the index. Against any other commit or tree it asks `Apply this hunk to index` and shows a reverse header (`diff --git b/<path> a/<path>`). HEAD and the worktree are never written. A blob or unknown `reset -p` target exits 129 with `LBR-CLI-003` for a blob or unknown `reset -p` target (Git exits 128). `--[no-]auto-advance` is last-wins; `--no-auto-advance` without `-p` is refused. `-p` cannot be combined with `--soft`/`--mixed`/`--hard`/`--merge`/`--keep` or `--json`.

The default target is `HEAD`, making `libra reset` (with no arguments) equivalent to un-staging everything. Only Libra-managed AI branches (`intent`, `traces`, and the legacy `agent-traces`) are refused as reset targets; `main` and other ordinary branches reset normally (including revision suffixes such as `main~1`, `main^`, `main@{0}`, and pathspec resets).

Worktree materialization is mode-aware (plan issues/470 FM-02): files are created with the entry mode's permission bits (`100755` -> `0777`, `100644` -> `0666`) under the process `umask`, replaced atomically through a same-directory temp file, and the index/tree entries keep the mode (`100755`/`100644`/`120000`).

## Options

When `core.sparseCheckout=true`, `libra reset` honors `.libra/info/sparse-checkout` rules, preserving `skip-worktree` bits on out-of-cone paths and materializing only in-cone entries (Wave AH `CSR2-01` / `CFP-17`).

Revert currently stores textual conflicts as stage-0 blobs. A whole-tree reset also checks those staged blobs at the stopped revert's conflict paths: remaining `<<<<<<<` markers or an unreadable blob preserve the revert state and emit a recovery warning. This includes `--soft` even when `ls-files --unmerged` is empty. Resolving and staging the content (or removing the path from the index), or replacing the index with a clean `--mixed`/`--hard` reset, allows conclusion. Markers left only in the working tree do not prevent a mixed reset from concluding the stop. The existing revert conflict representation and `--continue` behavior are unchanged.

| Flag | Long | Value | Description |
|------|------|-------|-------------|
| | `<target>` | positional (default: `HEAD`) | Commit, branch, or revision expression to reset to |
| | `--soft` | | Move HEAD only; keep index and working tree |
| | `--mixed` | | Move HEAD and reset index; keep working tree (default) |
| | `--hard` | | Move HEAD, reset index, and restore working tree |
| | `--merge` | | Reset HEAD/index, update safe paths, and preserve unstaged changes |
| | `--keep` | | Reset HEAD/index while refusing to overwrite local changes on affected paths |
| | `<pathspec>...` | positional, optionally after `--` | Specific files to reset in the index |
| | `--pathspec-from-file` | `<file>` | Read pathspecs from a file (`-` for stdin) instead of the command line. Mutually exclusive with command-line pathspecs |
| | `--pathspec-file-nul` | | Treat `--pathspec-from-file` input as NUL-separated rather than line-separated. Must be paired with `--pathspec-from-file` (otherwise refused with `the option '--pathspec-file-nul' requires '--pathspec-from-file'`, exit 128) |
| | `--refresh` | | Refresh the index after reset (default; last one wins with `--no-refresh`) |
| | `--no-refresh` | | Skip refreshing the index after a mixed reset (last one wins with `--refresh`) |
| | `--end-of-options` | | Stop parsing options; subsequent arguments (until `--`, if any) are treated as positional operands even if they start with `-` (useful for branch names starting with `-`) |
| `-p` | `--patch` | optional `[<tree-ish>]` | Interactively unstage or apply hunks to the index. `--[no-]auto-advance` last-wins |
| | `--recover` | optional `<uuid>` | Inspect or recover an interrupted `reset --hard` operation (pair with `--list` or `<uuid> [--confirm <path>]`) |
| | `--list` | | With `--recover`, list recovery manifests, statuses, and remaining backup paths |
| | `--confirm` | `<path>` | With `--recover <uuid>`, delete a single explicitly named quarantined backup file |
| `-N` | `--intent-to-add` | | Record removed paths in a mixed reset as intent-to-add index entries (`GAW-02`) |
| `-U` | `--unified` | `<N>` | Generate `-p`/`--patch` hunks with `<N>` lines of context (requires `-p`; `GAW-02`) |
| | `--inter-hunk-context` | `<N>` | Show context between `-p`/`--patch` hunks up to `<N>` lines (requires `-p`; `GAW-02`) |
| | `--recurse-submodules` | | Recursively update active submodules on reset (last one wins with `--no-recurse-submodules`; `GAW-02`) |
| | `--no-recurse-submodules` | | Do not recursively update submodules on reset (last one wins with `--recurse-submodules`; `GAW-02`) |

### Reading pathspecs from a file

`--pathspec-from-file=<file>` reads the pathspec list from a file (or from stdin when `<file>` is `-`), which is convenient for un-staging a large or scripted set of paths. Items are newline-separated by default (a trailing `\r` is stripped so CRLF files work, and blank lines are ignored); with `--pathspec-file-nul` they are NUL-separated instead. `--pathspec-file-nul` requires `--pathspec-from-file`.

In default line mode, newline mode decodes C-style quoted items (entries beginning with `"`) via the same `unquote_c_style` decoder used by `libra add` (retaining its two documented divergences: accepting 1–3 octal digits and rejecting trailing bytes after the closing quote). Malformed quoting fails before any write with `LBR-IO-001` (exit 128), and a quoted item that decodes to the empty string (`""`) fails with `LBR-CLI-003` (exit 129; Git exits 128) so an empty-quoted list cannot fall through to a whole-tree reset. With `--pathspec-file-nul`, items are never quote-decoded.

Combining `--pathspec-from-file` with `--patch` or with command-line pathspecs, passing `--pathspec-file-nul` without `--pathspec-from-file`, or combining `--soft`/`--hard`/`--merge`/`--keep` with pathspecs (from either source) fails closed with Git's `fatal:` wording, `LBR-CLI-002`, and exit 128. Every pathspec — from either source — is normalised relative to the working directory and rejected if it escapes the repository (`../` traversal → `LBR-CLI-002`). Unmatched pathspecs exit `0` matching Git (`TC-2605`; `GAW-02` repealed historical `ADR-RS-12`), and invalid-revision / empty-pathspec / invalid-`core.bare` errors align to exit `128`.

### Bare repositories

In a bare repository (`core.bare=true`), only `--soft` is permitted:

- `--hard`, `--merge`, and `--keep` refuse before any write with `fatal: this operation must be run in a work tree` (`LBR-REPO-003`, exit 128, matching Git).
- `--mixed`, default mode, and pathspec resets refuse before any write with `fatal: mixed reset is not allowed in a bare repository` (`LBR-REPO-003`, exit 128, matching Git).
- An invalid `core.bare` value fails closed with `LBR-CLI-002` (exit 129; Git exits 128), and an unreadable `core.bare` config fails closed with `LBR-IO-001` (exit 128). Target resolution and pathspec mode conflicts are reported before the bare-repository check, matching Git.

### `--refresh` and `--no-refresh`

Both `--refresh` and `--no-refresh` are accepted and follow last-one-wins resolution (defaulting to `--refresh`, which refreshes the index stat cache; issue #660). `reset --hard` refreshes index stat metadata (`ctime`, `mtime`, `dev`, `ino`, and `size`) to the Git index encoding for unchanged entries; reset --merge refreshes ctime, mtime, dev, ino, and size to the Git index encoding; reset --mixed refreshes ctime, mtime, dev, ino, and size to the Git index encoding; furthermore, reset --merge and reset --mixed clear diff-files for unchanged paths; a real content change stays visible; a stat failure rolls back (mapping non-`NotFound` worktree stat/read errors to `LBR-IO-001` with non-zero exit while restoring the pre-mutation index and dirty worktree).

For pathspec resets (`libra reset [--mixed] [<tree-ish>] -- <pathspec>...`), a selected pathspec refreshes when content, type, and mode match; an unselected OID stays unchanged. Matching Git's full-index refresh boundary, reset pathspec refreshes unchanged unselected entries, keeps assume_valid, and does not follow a symlinked parent (on non-Unix platforms lacking descriptor-relative `O_NOFOLLOW`, a symlink path component fails closed with `LBR-IO-001`). On refresh errors, a pathspec stat or content refresh failure returns LBR-IO-001, exits nonzero, and leaves the index bytes unchanged; a pathspec racy refresh failure returns LBR-IO-001, exits nonzero, leaves the index bytes unchanged, and keeps an unselected mode (and `HEAD` always remains at its pre-command commit).

For mode-level refresh gating (aligned with Git's `builtin/reset.c`), --no-refresh gates only mixed reset; hard --no-refresh and merge --no-refresh still refresh stat. Under `reset --mixed --no-refresh` (both whole-tree and pathspec forms), entries not replaced by the target tree keep their existing dirty stat, while entries replaced or rebuilt from the target tree write zero stat.

### `--end-of-options`

Passing `--end-of-options` ends option parsing for `libra reset`: all following tokens before an optional `--` pathspec separator are passed as literal positional operands even if they begin with `-` (for example, `libra reset --hard --end-of-options --foo` resets to the branch `refs/heads/--foo`, and `libra reset --end-of-options --foo -- file1` resets `file1` from `--foo`). Output-mode error scanning also stops at `--end-of-options`, so `libra reset --end-of-options --json` renders a human invalid-reference diagnostic rather than JSON. A `--end-of-options` token appearing after `--` is treated as a literal pathspec.

### Flag examples

```bash
# Un-stage everything (mixed reset to HEAD)
libra reset

# Move HEAD back one commit, keep changes staged
libra reset --soft HEAD~1

# Move HEAD back two commits, un-stage changes
libra reset HEAD~2

# Fully revert to a branch tip, discard all changes
libra reset --hard main

# Move to a target while preserving safe unstaged changes
libra reset --merge HEAD~1

# Move only if target-changed paths have no local changes
libra reset --keep HEAD~1

# Un-stage a specific file
libra reset src/lib.rs

# Un-stage a revision-like filename
libra reset -- HEAD

# Un-stage a specific file from an explicit target
libra reset HEAD -- src/lib.rs

# Un-stage multiple files
libra reset src/main.rs src/cli.rs

# Reset specific files to a prior commit
libra reset abc1234 -- path/to/file.rs

# Un-stage a batch of paths listed in a file
libra reset --pathspec-from-file=paths.txt

# Un-stage NUL-separated paths piped on stdin
printf 'a.txt\0b.txt' | libra reset --pathspec-from-file=- --pathspec-file-nul

# JSON output for agents
libra reset --json --hard HEAD~1

# Interactively unstage hunks (Unstage this hunk)
libra reset -p
```

## Common Commands

```bash
libra reset HEAD~1                    # Move HEAD and reset index to the previous commit
libra reset --soft HEAD~2             # Move HEAD only, keep index and worktree
libra reset --hard main               # Reset HEAD, index, and worktree to branch 'main'
libra reset --merge HEAD~1            # Preserve safe unstaged worktree changes
libra reset --keep HEAD~1             # Refuse if affected paths have local changes
libra reset src/lib.rs                 # Unstage a path back to HEAD
libra reset HEAD -- src/lib.rs        # Unstage a path back to HEAD
libra reset --pathspec-from-file=paths.txt   # Unstage paths read from a file ('-' for stdin)
libra reset --json --hard HEAD~1      # Structured JSON output for agents
libra reset -p                        # Interactively unstage hunks
```

## Human Output

A successful `--mixed` or `--soft` reset prints nothing (matching Git; a `--mixed` reset with nothing to unstage prints nothing, and the unstaged-path listing is tracked separately). Only `--hard` (as well as `--merge` and `--keep`, kept unchanged) prints `HEAD is now at <short> [<subject>]`:

```text
HEAD is now at abc1234 Initial commit
```

Pathspec reset (when at least one path is unstaged):

```text
Unstaged changes after reset:
M	path/to/file
```

## Structured Output (JSON examples)

Full reset:

```json
{
  "ok": true,
  "command": "reset",
  "data": {
    "mode": "hard",
    "target_kind": "commit",
    "commit": "abc123def456789012345678901234567890abcd",
    "short_commit": "abc123d",
    "subject": "Initial commit",
    "previous_commit": "def456abc789012345678901234567890abcd1234",
    "files_unstaged": 0,
    "files_restored": 1,
    "pathspecs": []
  }
}
```

Pathspec reset:

```json
{
  "ok": true,
  "command": "reset",
  "data": {
    "mode": "mixed",
    "target_kind": "commit",
    "commit": "abc123def456789012345678901234567890abcd",
    "short_commit": "abc123d",
    "subject": "Initial commit",
    "previous_commit": null,
    "files_unstaged": 2,
    "files_restored": 0,
    "pathspecs": ["src/lib.rs", "src/cli.rs"]
  }
}
```

### Schema Notes

- `target_kind` is `"commit"` or `"tree"`. When a pathspec reset resolves a tree-ish target that is not a commit (for example `HEAD^{tree}`), `target_kind` is `"tree"`, `commit` and `short_commit` hold the tree OID and its short prefix, `subject` is `""`, and `previous_commit` is `null`.
- When `pathspecs` is non-empty, the command performs a mixed reset on the specified paths only, without moving HEAD.
- `previous_commit` is `null` for pathspec-only resets (HEAD does not move).
- `files_restored` counts tracked files rewritten or removed by `--hard`, `--merge`, or `--keep`; a same-target clean reset can report `0`.
- `files_unstaged` counts files whose index entries were reset during mixed/pathspec resets.
- `subject` is the first line of the target commit message (empty string for tree targets).

## Design Rationale

### Why reject pathspecs with whole-tree modes?

- **`--soft` + pathspecs**: `--soft` by definition only moves HEAD and touches nothing else. Resetting individual file index entries contradicts the "HEAD only" contract. If you want to un-stage specific files, use the default mixed mode: `libra reset file` or `libra reset HEAD -- file`.
- **`--hard` + pathspecs**: `--hard` restores the entire working tree to match the target commit. Selectively restoring only some files while leaving others in a different state would create a confusing hybrid that is neither "fully reset" nor "index-only reset." For selective file restoration, use `libra restore --source <commit> -- file`.
- **`--merge`/`--keep` + pathspecs**: their safety checks compare target, HEAD, index, and worktree as one transition. A partial path set would change that preservation contract; use mixed pathspec reset or `libra restore` instead.

This keeps pathspec reset an index-only mixed operation, while every working-tree mode remains a whole-tree transition.

### Why default to mixed?

Mixed mode is the safest general-purpose reset: it un-stages changes without discarding work. A developer who runs `libra reset HEAD~1` without thinking about modes gets their changes preserved in the working tree as unstaged modifications. This matches Git's default and is the least surprising behavior for the most common use case (un-staging files or amending a commit).

### `--merge` versus `--keep`

`--merge` protects unstaged index-to-worktree changes and may discard staged changes when doing so is safe. `--keep` is stricter on paths changed between the old HEAD and target: either staged or unstaged local changes make it refuse. Neither mode creates conflict markers; unsafe transitions fail before mutation with `LBR-CONFLICT-002`.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Git | Libra | jj |
|---------|-----|-------|----|
| Mixed reset (default) | `git reset <target>` | `libra reset <target>` | N/A (jj has no staging area) |
| Soft reset | `git reset --soft <target>` | `libra reset --soft <target>` | N/A |
| Hard reset | `git reset --hard <target>` | `libra reset --hard <target>` | `jj restore --from <rev>` |
| Un-stage files | `git reset <file>` / `git reset HEAD -- <file>` | `libra reset <file>` / `libra reset HEAD -- <file>` | N/A (no staging area) |
| Merge reset | `git reset --merge <target>` | `libra reset --merge <target>` | N/A |
| Keep reset | `git reset --keep <target>` | `libra reset --keep <target>` | N/A |
| Pathspec from file | `git reset --pathspec-from-file=<f>` | `libra reset --pathspec-from-file=<f>` (newline mode decodes C-style quoted items; NUL mode literal) | N/A |
| Pathspec file NUL | `git reset --pathspec-file-nul` | `libra reset --pathspec-file-nul` (requires `--pathspec-from-file`) | N/A |
| Index refresh control | `git reset --[no-]refresh` | `--refresh` and `--no-refresh` accepted, last wins (`--no-refresh` gates only `--mixed` whole-tree/pathspec; `--hard`/`--merge` still refresh exact Git index stat) | N/A |
| Default target | HEAD | HEAD | N/A |
| Structured output | No | `--json` / `--machine` | `--template` |
| Pathspec + soft | Rejected | Rejected (`LBR-CLI-002`) | N/A |
| Pathspec + hard | Rejected | Rejected (`LBR-CLI-002`) | N/A |
| Pathspec + merge/keep | Rejected | Rejected (`LBR-CLI-002`) | N/A |
| Pathspec from file + CLI pathspec | Rejected | Rejected (`LBR-CLI-002`) | N/A |
| Rollback on failure | No | Classic modes attempt commit-tree rollback; `--merge`/`--keep` restore exact index/worktree snapshots | N/A (operation log undo) |

`reset -p` / `--patch [<tree-ish>]` is supported. Other remaining interactive options fail with `LBR-UNSUPPORTED-001` (D15).

## Error Handling

| Scenario | Error Code | Hint |
|----------|-----------|------|
| Not a libra repository | `LBR-REPO-001` | "run 'libra init' to create a repository in the current directory." |
| Invalid revision | `LBR-CLI-003` | "check the revision name and try again." |
| AI-managed branch target (`intent`, `traces`, `agent-traces`) | `LBR-CLI-003` | "Libra-managed branches like 'intent' and 'traces' cannot be used as reset targets." |
| Blob or unknown `reset -p` target | `LBR-CLI-003` | exits 129 with `LBR-CLI-003` for a blob or unknown `reset -p` target (Git: 128) |
| Ambiguous revision/path token | `LBR-CLI-002` | "use '--' to separate paths from revisions, like 'libra reset <revision> -- <file>' or 'libra reset -- <file>'." |
| HEAD is unborn (`--soft` or explicit target, including `HEAD`) | `LBR-REPO-003` | "create a commit first before resetting HEAD." |
| Index is a symbolic link during unborn reset | `LBR-CLI-003` | "remove or dereference the index symbolic link before running reset." |
| Unfinished `reset --hard` recovery blocks command | `LBR-CONFLICT-002` | Lists `operation_id` and `manifest_path`; resolve with `libra reset --recover <uuid>` |
| Unknown recovery UUID or backup path outside UUID manifest | `LBR-CLI-003` | Check `libra reset --recover --list` (exit 129; no files modified) |
| Invalid `--confirm` path (empty, directory prefix, or glob) | `LBR-CLI-002` | Specify an explicit file path from the manifest (exit 129; no files modified) |
| Failed to resolve HEAD | `LBR-IO-001` | "check whether the repository database is readable." |
| HEAD reference corrupt | `LBR-REPO-002` | "the HEAD reference or branch metadata may be corrupted." |
| Object load failure | `LBR-REPO-002` | "the object store may be corrupted." |
| Index load failure | `LBR-REPO-002` | "the index file may be corrupted." |
| Index save failure | `LBR-IO-002` | -- |
| HEAD update failure | `LBR-IO-002` | -- |
| Working tree read failure | `LBR-IO-001` | -- |
| Working tree restore failure | `LBR-IO-002` | -- |
| Invalid path encoding | `LBR-CLI-002` | "rename the path or invoke libra from a path representable as UTF-8." |
| `--soft` with pathspecs (`fatal: Cannot do soft reset with paths.`) | `LBR-CLI-002` | "--soft only moves HEAD; use --mixed to reset index for specific paths." (exit 128) |
| `--hard` with pathspecs (`fatal: Cannot do hard reset with paths.`) | `LBR-CLI-002` | "--hard updates the working tree; omit pathspecs or use --mixed for specific paths." (exit 128) |
| `--merge`/`--keep` with pathspecs (`fatal: Cannot do <merge\|keep> reset with paths.`) | `LBR-CLI-002` | "--merge/--keep operate on the whole tree; omit pathspecs or use --mixed for specific paths." (exit 128) |
| Local changes would be overwritten by `--merge`/`--keep` | `LBR-CONFLICT-002` | "commit or stash the local changes, then retry the reset." |
| Pathspec not matched (matches Git; repealed `ADR-RS-12` in Wave AD `GAW-02`) | — | Exits `0` (no-op) |
| `--pathspec-from-file` with `--patch` (`fatal: options '--pathspec-from-file' and '--patch' cannot be used together`) | `LBR-CLI-002` | -- (exit 128) |
| `--pathspec-file-nul` without `--pathspec-from-file` (`fatal: the option '--pathspec-file-nul' requires '--pathspec-from-file'`) | `LBR-CLI-002` | -- (exit 128) |
| `--pathspec-from-file` with command-line pathspecs (`fatal: '--pathspec-from-file' and pathspec arguments cannot be used together`) | `LBR-CLI-002` | "provide pathspecs either on the command line or via --pathspec-from-file, not both." (exit 128) |
| Badly quoted line in `--pathspec-from-file` | `LBR-IO-001` | -- (exit 128) |
| Decoded empty string (`""`) in `--pathspec-from-file` | `LBR-CLI-003` | -- (exit 129; Git exits 128) |
| Pathspec escapes the working directory | `LBR-CLI-002` | "pathspecs must stay within the repository working directory." |
| Pathspec file/stdin read failure | `LBR-IO-001` | "check that the pathspec file exists and is readable." |
| `--hard`/`--merge`/`--keep` in a bare repository (`this operation must be run in a work tree`) | `LBR-REPO-003` | -- (exit 128, matches Git) |
| `--mixed`, default, or pathspec reset in a bare repository (`mixed reset is not allowed in a bare repository`) | `LBR-REPO-003` | -- (exit 128, matches Git) |
| `--soft` or `--keep` while a merge is in progress or the index has unmerged entries (`Cannot do a <soft\|keep> reset in the middle of a merge.`) | `LBR-REPO-003` | -- (exit 128, matches Git) |
| Invalid `core.bare` boolean value | `LBR-CLI-002` | -- (exit 129; Git exits 128) |
| Failed to read `core.bare` config | `LBR-IO-001` | -- (exit 128) |
| Rollback failure | (primary code) | (primary hint) |

Reset emits recovery and cleanup warnings to stderr after rendering its result, including with `--json` and `--machine`. The success JSON schema stays unchanged; `--exit-code-on-warning` returns 9 when such a warning occurs, even though the reset itself completed. An unmerged index without a stopped pick/revert does not produce a sequence-recovery warning.

This warning delivery also applies to internal resets used by cherry-pick and am: existing filesystem-cleanup warnings are now visible on stderr in structured modes. Their sequence-state handling and warning-exit tracking stay unchanged.

## Issue #477 notes

clears an in-progress merge and moves its autostash into the stash list
remaining unsupported interactive options fail with `LBR-UNSUPPORTED-001`


> `clone --separate-git-dir` pointer layout: when `<worktree>/.libra` is a `gitdir:`
> pointer file, this command is refused with `LBR-UNSUPPORTED-001` before any index,
> `HEAD` or ref write. Only `status`, `log`, `cat-file`, the no-argument `branch`
> listing, `alternates list`, `clone`, `upgrade`, `ui`, `login`, `whoami`, `logout` and
> `completions` run in that layout.

reset and restore accept the main branch.

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes. `reset --hard` over mutually-referential symlink loops handles leading symlinks without triggering `ELOOP`, and `reset --hard main` cleanly unwinds conflicting merge/rebase states (verified across `t6415#15` and `t7512`).
## Wave AE Notes (`MP2-06`)

- Aligns autostash preservation stderr output on reset/quit flows (`TC-1824`, `TC-1825`).

## Wave AH Notes (`CSR2-01`, `CFP-17`, `CSN-04`, `GIC-14`, `GIC-17`)

- **Sparse-checkout aware reset (`CSR2-01`, `CFP-17`)**: lifts the legacy CLI sparse guard so `reset` honors `.libra/info/sparse-checkout` and preserves `skip-worktree` on out-of-cone paths.
- **Explicit `--work-tree` / `GIT_WORK_TREE` over `core.bare=true` & `--bare` (`GIC-14`, `GIC-17`)**: `GIT_WORK_TREE=<dir> GIT_DIR=<bare> libra reset --hard` populates `<dir>` per Git `setup.c` precedence (`TC-2569` / `t7103#7`), while `reset --soft` remains bare-capable and `--hard`/`--mixed`/`--merge`/`--keep` fail closed without a worktree.
- **Commit encoding (`CSN-04` / `#762`)**: decodes `HEAD is now at ...` summaries via `i18n.logOutputEncoding`.
