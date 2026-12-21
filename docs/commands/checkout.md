# `libra checkout`

Show the current branch, switch to an existing branch, create and switch to a new branch, or restore paths through the explicit `--` compatibility form.
Compatible with `git checkout` for common branch operations and explicit path restoration.

## Synopsis

```
libra checkout [-f | --force | -m | --merge] [<branch>]
libra checkout -
libra checkout -b <name> [--track[=direct|inherit] | --no-track] [<start-point>]
libra checkout -B <name> [--track[=direct|inherit] | --no-track] [<start-point>]
libra checkout --track <remote>/<branch>
libra checkout --orphan <new-branch> [<start-point>]
libra checkout [<tree-ish>] [--] <pathspec>...
libra checkout [<tree-ish>] --pathspec-from-file=<file> [--pathspec-file-nul]
libra checkout (--ours | -2 | --theirs | -3) [--no-overlay] [--] <pathspec>...
libra checkout -p [<tree-ish>] [--] [<pathspec>...]
```

## Description

Branch checkout uses explicit `text`/`eol` clean comparison for its clean-worktree preflight. Equivalent CRLF/LF content does not cause a false dirty rejection. Worktree materialization also applies the shared smudge conversion for `text`/`eol` attributes and `core.autocrlf`/`core.eol` (preserving binary payloads for `text=auto`/`autocrlf=true`); real edits remain protected. `text=auto` uses the same comparison with binary detection and protection for historical CRLF index content. See [add](add.md) for `--renormalize`, bounded index evidence reads and remaining configuration limits.

`libra checkout` is a Git-compatibility surface that delegates to `switch` and `restore` internally. It supports the most common `git checkout` patterns: showing the current branch, switching to an existing branch, returning to the previous checkout target with `-`, creating a new branch with `-b` from HEAD or an explicit start-point, force-creating or resetting a branch with `-B` from HEAD or an explicit start-point, creating an unborn orphan branch with `--orphan`, checking out a commit to enter detached HEAD, auto-tracking remote branches, and restoring paths when an explicit `--` separator is present.

For local-branch or detached checkout, including explicit branch creation/reset (`-b` / `-B`), Libra does not manage submodule contents. If the target would remove or replace a tracked gitlink (mode `160000`) whose directory is nonempty, it refuses with `LBR-CONFLICT-002` before changing HEAD, branch refs, reflogs, the index, or the working tree. This check cannot be bypassed with `--force`. Move the nested files safely aside before retrying. An empty Libra-owned directory placeholder can be removed successfully. This is Libra's protection boundary; Git's default checkout can instead leave a nonempty submodule directory in place. For regular tracked directories (for example `destdir/`), ordinary `checkout` replaces a non-empty tracked directory with a tracked file when every entry inside it is removed by the switch, while refusing with `LBR-CONFLICT-002` if untracked files remain inside `destdir/`; `checkout --force` removes leftover entries inside `destdir/` and replaces it with the target file.

`libra checkout -` shares the worktree-scoped HEAD navigation history used by `switch -`. A branch source follows the current tip of that local branch, while a detached source returns to the full stored commit ID. Repeating the shortcut toggles between targets. Missing, deleted, or corrupt latest navigation targets fail closed without moving HEAD or changing the index/worktree.

This command exists so that developers migrating from Git can use familiar muscle memory. For new workflows, prefer `libra switch` (for branch operations) and `libra restore` (for file operations), which provide richer error messages, structured JSON output, and clearer semantics.

When checking out a bare branch name that does not exist locally, Libra performs full-remote DWIM matching across all remotes (matching `switch` and Git): if exactly one remote-tracking branch matches (or `checkout.defaultRemote` selects one), Libra creates the local tracking branch directly from the local remote-tracking ref without running `pull` (`pulled: false` in `--json`). When multiple remotes have a matching tracking branch and `checkout.defaultRemote` does not disambiguate them, `checkout <name>` fails closed with `LBR-CONFLICT-002` (`'<name>' matched multiple (<N>) remote tracking branches`) instead of falling back to pathspec restoration; pass `checkout -- <name>` to restore a file of the same name.

Ordinary `checkout HEAD` is a no-op that preserves local modifications and a regular file replacing a tracked directory while keeping `HEAD` attached to the current branch. Passing `--force` (`-f`) discards local tracked modifications, unlinks blocking regular files or leading directory symbolic links (without modifying the symbolic link target), and never follows a leading symbolic link when deleting paths absent from the target tree.

Path restoration works with **or** without the `--` separator, like Git:

- `libra checkout <path>` restores that path from the index when `<path>` names no branch,
  tag, or commit but does match a tracked index entry (Git's disambiguation). This includes
  `.` (from the repository root or any subdirectory, restoring only tracked files under the
  current directory while preserving untracked files and leaving refs/reflog untouched) and
  directory prefixes. A token that *does* resolve to a branch keeps the branch meaning.
- `libra checkout <tree-ish> <path>` restores the path from that revision (index + worktree).
  In the default overlay mode, each positive pathspec must match the source tree; an index-only
  staged addition does not make a path absent from the source valid, and rejection leaves both
  index and worktree unchanged. With `--no-overlay`, a matching tracked path absent from the
  source is instead removed from both index and worktree, matching Git.
- `libra checkout -- <path>` **always** means a path, even when a branch of the same name
  exists — that is what the separator is for. The pathspecs after `--` use the same shared Git-style matcher as `libra restore`: plain prefixes, wildcard pathspecs, and `:(top)`/`:/`/`:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)`/`:!`/`:^` magic are honored. Wildcard-looking pathspecs also match an exact path or directory prefix with the same literal text.

When path restoration materializes a tracked symlink, Libra writes a real
symlink on Unix using the stored link target bytes. When `core.symlinks=false`
(the default on Windows), a Git `120000` entry is instead materialized as a
regular file containing the raw link target bytes, matching Git's disabled
symlink checkout representation. Replacing or removing a Windows directory
symlink or NTFS junction unlinks the reparse point itself without touching its
target.

After a state-changing checkout, advisory `.libra/hooks/post-checkout` receives
`<old-oid> <new-oid> <flag>`; the flag is `1` for branch/detached checkout and `0`
for path restoration. Showing the current branch or checking out the
already-current branch does not invoke it. Set
`LIBRA_NO_HOOKS=1` only for an explicit policy bypass. See
[Repository hooks](repository-hooks.md).

Checking out branches or paths materializes entries with their mode's permission bits (`100755` executable, `100644` plain) under the process `umask`; replacing an existing file clears a stale execute bit (plan issues/470 FM-01).

## Options

When `core.sparseCheckout=true`, `libra checkout` honors `.libra/info/sparse-checkout` rules (cone and non-cone), preserving `skip-worktree` bits on out-of-cone paths and materializing only in-cone entries (Wave AH `CSR2-01` / `CFP-17`).

| Flag | Long | Value | Description |
|------|------|-------|-------------|
| | `<branch>` | positional (optional) | Target branch, or `-` for the previous checkout target. Omit to show current branch. |
| `-b` | | `<name>` | Create a new branch from `[<start-point>]` or the current HEAD and switch to it. On an unborn orphan branch (no commits yet) with no `<start-point>`, re-points unborn `HEAD` to `<name>` while preserving the index and worktree and leaving no ref for the prior unborn branch. |
| `-B` | | `<name>` | Force-create a branch from `[<start-point>]` or the current HEAD and switch to it; resets an existing branch to that commit. Preserves staged or unstaged local changes that safely merge with the target tree, while refusing conflicting edits with `LBR-CONFLICT-002`. `-B <current-branch>` is accepted like Git: it re-points the branch you are on and prints `Switched to a new branch`. |
| | `[<start-point>]` | positional | Optional commit, tag, or branch used with `-b`, `-B`, or `--orphan` as the starting tree/commit |
| | `--orphan` | `<new-branch> [<start-point>]` | Create an unborn orphan branch and switch `HEAD` to it so the first commit has no parents. Without `<start-point>`, preserves the current index and worktree untouched. With `<start-point>`, populates the index and worktree from `<start-point>` (unknown revisions fail with `LBR-CLI-003`), refuses overwriting conflicting staged/unstaged/untracked changes with `LBR-CONFLICT-002` naming the path, and rolls back atomically on write failure (`LBR-IO-002`). Explicit `-t`/`--track` is rejected before any state change with `fatal: '--orphan' cannot be used with '-t'` (`LBR-CLI-002`). |
| `-f` | `--force` | | Proceed even if the index or worktree differs from `HEAD`, discarding local tracked changes, unlinking blocking regular files or leading directory symbolic links (without touching symbolic link targets), replacing non-empty non-submodule directories (such as `destdir/`), and resolving unmerged conflict stages back to stage 0. Never follows a leading symbolic link when removing paths. Mutually exclusive with `-m`/`--merge` (`LBR-CLI-002`). |
| `-m` | `--merge` | | Perform a three-way merge between the current branch, the working tree/index, and the target branch when switching branches. Clean merges switch and retain the merged result; conflicts switch to the target branch, write conflict markers to the working tree, and record stages 1/2/3 in the index (use `checkout -f <branch>` to reset to stage 0). Rolls back atomically on write failure (`LBR-IO-002`). Mutually exclusive with `-f`/`--force` (`LBR-CLI-002`). |
| `-d` | `--detach` | | Detach HEAD at the named commit even when it is a branch. With no target, detach at the current HEAD instead of showing the current branch (unborn HEAD is refused: `You are on a branch yet to be born`, `LBR-REPO-003`, exit 128). Mutually exclusive with `-b/-B/--orphan` and `--pathspec-from-file` (`LBR-CLI-002`). Ordinary positional pathspecs, with or without `--`, are rejected before mutation with `fatal: git checkout: --detach does not take a path argument '<path>'` (`LBR-CLI-002`). Does not print upstream tracking status. |
| `-t` | `--track` | `[=direct\|inherit]` | Configure upstream tracking when creating or resetting a branch with `-b` / `-B`, or derive and create the local branch from `<remote>/<branch>` when used without `-b` / `-B` (`libra checkout --track origin/main`). Bare `-t` / `--track` is equivalent to `--track=direct` (tracks the start-point directly, using `remote = .` for a local branch). `--track=inherit` copies the upstream configuration of a local start-point branch. Invalid modes fail with `LBR-CLI-002`. Explicit tracking combined with updating positional paths fails before mutation with `fatal: '--track' cannot be used with updating paths` (`LBR-CLI-002`). When neither `--track` nor `--no-track` is given, `branch.autoSetupMerge` (`true` default, `always`, `inherit`, `false`, `simple`) controls automatic tracking. Overrides `--no-track` (last wins). |
| | `--no-track` | | Do not configure upstream tracking when creating or resetting a branch, overriding `branch.autoSetupMerge` and any earlier `--track`. |
| | `--ignore-other-worktrees` | | Accepted for CLI compatibility, but **does NOT** bypass Libra's other-worktree safety guard (intentionally-different from Git): Libra never allows the same shared branch checked out in two worktrees. It is a silent no-op in a single-worktree repo; against a real collision the checkout is still refused. |
| | `--progress` | | Show progress status. Accepted for Git parity (including `--quiet --progress`); no-op because Libra's checkout never renders a progress meter. Last-wins toggle with `--no-progress`. |
| | `--no-progress` | | Do not show a progress meter. Accepted as a no-op: Libra's checkout never renders a progress meter. Last-wins toggle with `--progress`. |
| | `--pathspec-from-file` | `<file>` | Read pathspecs from `<file>` instead of command-line arguments (`--pathspec-from-file=-` reads from standard input; empty stdin exits 0 without modifying the repository). Entries are separated by newlines unless `--pathspec-file-nul` is given; reuses `restore`'s shared bounded reader (capped at 16 MiB / 16,777,216 bytes and 100,000 entries; larger inputs fail closed with `LBR-IO-001` before modifying the repository). Mutually exclusive with `--detach`, `-p`/`--patch`, positional pathspecs, and `-b`/`-B`/`--orphan` (`LBR-CLI-002`). |
| | `--pathspec-file-nul` | | Separate entries read via `--pathspec-from-file` (file or `-` stdin) with NUL bytes instead of newlines. Requires `--pathspec-from-file` (`the option '--pathspec-file-nul' requires '--pathspec-from-file'`, `LBR-CLI-002`). |
| | `--overlay` | | Check out paths in overlay mode (the default, matching Git): only create or update paths present in the source; tracked paths absent from the source are left alone. Last-wins toggle with `--no-overlay`. Rejected with `LBR-CLI-002` when combined with `-p`/`--patch` (`options '-p' and '--overlay' cannot be used together`) or when switching branches. |
| | `--no-overlay` | | Do not check out paths in overlay mode: tracked paths missing from the source are removed from both the working tree and the index. `checkout --no-overlay <tag>` resolves both lightweight and annotated tags (with or without `--`) to their target commit/tree so glob pathspecs restore matching files and remove source-absent tracked paths; unknown tags fail with `LBR-CLI-003`. When combined with `--ours`/`--theirs`, removes unmerged working-tree paths that lack the requested conflict stage. Last-wins toggle with `--overlay`. Rejected with `LBR-CLI-002` when switching branches. |
| `-2` | `--ours` | | Check out stage #2 (ours) from the unmerged index into the working tree for matching paths, leaving the index unmerged. Mutually exclusive with `--theirs`, `<tree-ish>`, `-b`, `-B`, `--orphan`, `--detach`, and `-p`/`--patch` (`LBR-CLI-002`). |
| `-3` | `--theirs` | | Check out stage #3 (theirs) from the unmerged index into the working tree for matching paths, leaving the index unmerged. Combined with `--no-overlay`, removes working-tree files that have no stage #3 version. Mutually exclusive with `--ours`, `<tree-ish>`, `-b`, `-B`, `--orphan`, `--detach`, and `-p`/`--patch` (`LBR-CLI-002`). |
| `-p` | `--patch` | | Interactively select hunks to check out (`checkout -p`). Without `<tree-ish>`, restores selected hunks from the index to the worktree only; with `<tree-ish>` (including `HEAD` or another commit), updates both index and worktree. Mutually exclusive with `-b`, `-B`, and `--orphan` (`LBR-CLI-002`). |
| | `--auto-advance` | | Automatically advance to the next hunk/file after each decision in patch mode (the default). Overrides `--no-auto-advance` (last wins). Accepted without `-p` (Git parity). |
| | `--no-auto-advance` | | Stay on the current hunk after `y`/`n` in patch mode and enable `>`/`<` file navigation. Overrides `--auto-advance` (last wins). Requires `-p`/`--patch` (`LBR-CLI-002` otherwise). |
| `-U` | `--unified` | `<n>` | Generate patch-mode hunks with `<n>` lines of context (default 3; supports `-U0`). Requires `-p`/`--patch` (`LBR-CLI-002` otherwise). |
| | `--inter-hunk-context` | `<n>` | Show context between patch-mode hunks up to `<n>` unchanged lines, fusing close hunks into one (reusing `libra diff`'s hunk assembly). Requires `-p`/`--patch` (`LBR-CLI-002` otherwise). |
| | `--recurse-submodules` | | Recursively update initialized submodules (`160000` gitlinks) to the target commit after checkout (toggle pair with `--no-recurse-submodules`, last wins; falls back to `submodule.recurse` config; Wave AH `CSR2-09` / `#718`). |
| | `--no-recurse-submodules` | | Do not recursively update submodules after checkout (overrides `--recurse-submodules` and `submodule.recurse`). |
| | `[<tree-ish>] [--] <pathspec>...` | positional | Restore paths with shared pathspec magic. Without `<tree-ish>`, restores the worktree from the index. With `<tree-ish>`, restores both index and worktree from that source. The `--` separator is optional; `--` forces path meaning when the token also names a branch. |

### Flag examples

```bash
# Show the current branch
libra checkout

# Switch to an existing local branch
libra checkout main

# Return to the previous checkout target
libra checkout -

# Create and switch to a new branch
libra checkout -b feature-x
libra checkout -b fix-123 abc1234

# Force-create (or reset) and switch to a branch at the current HEAD or start-point
libra checkout -B feature-x
libra checkout -B feature-x main

# Create an unborn orphan branch; first commit has no parents
libra checkout --orphan fresh-start

# Auto-track a remote branch (creates local, sets upstream, pulls)
libra checkout feature

# Restore a path from the index to the worktree
libra checkout -- src/main.rs

# Restore a path from HEAD to both index and worktree
libra checkout HEAD -- src/main.rs

# Restore Rust files except generated output
libra checkout -- ':(glob)src/*.rs' ':(exclude)src/generated.rs'

# Restore a tracked symlink as a symlink
libra checkout HEAD -- link-to-target
```

## Common Commands

```bash
libra checkout                         # Show the current branch
libra checkout main                    # Switch to an existing local branch
libra checkout -                       # Return to the previous checkout target
libra checkout feature-x               # Switch to another branch
libra checkout -b feature-x            # Create and switch to a new branch
libra checkout -b fix-123 abc1234      # Create and switch from a start-point
libra checkout -B feature-x            # Force-create or reset and switch to a branch
libra checkout -B feature-x main       # Reset branch to a start-point and switch
libra checkout --orphan fresh-start    # Create unborn branch; first commit has no parents
libra checkout -- file.txt             # Restore file from index to worktree
libra checkout HEAD -- file.txt        # Restore file from HEAD to index + worktree
libra --json checkout main             # Structured compatibility output
libra checkout --quiet main            # Switch without informational stdout
```

## Human Output

Default human mode writes the result to `stdout`.

Show current branch:

```text
Current branch is main.
```

Show detached HEAD:

```text
HEAD detached at abc1234d
```

Switch to an existing branch writes `Switched to branch '<name>'` to `stderr`. When the branch has an upstream configured (including local `.` upstreams), the tracking status block (matching `libra status`) is written to `stdout`:

```text
# stderr:
Switched to branch 'main'

# stdout (examples):
Your branch is up to date with 'origin/main'.
Your branch is behind 'origin/main' by 1 commit, and can be fast-forwarded.
  (use "libra pull" to update your local branch)
Your branch and 'origin/main' have diverged,
and have 1 and 1 different commits each, respectively.
  (use "libra pull" if you want to integrate the remote branch with yours)
```

`--detach` and `--quiet` suppress the tracking status block; `--json` omits it from human text and emits a single valid JSON object. When a configured upstream reference is missing (gone), checkout still succeeds.

Create and switch to a new branch:

```text
Switched to a new branch 'feature-x'
```

When `-b` or `-B` is used with a start-point, the created/reset branch becomes the active symbolic `HEAD` (`refs/heads/<branch>`); Libra does not leave the repository detached after the operation.

Create and switch to an unborn orphan branch:

```text
Switched to a new branch 'fresh-start'
```

After `checkout --orphan`, `HEAD` is a symbolic reference to `refs/heads/<branch>`, but that branch ref does not resolve until the first user commit. The index and working tree are preserved from the previous branch; the first commit has no parents. If the branch already exists, Libra rejects the command without deleting or moving it.

Auto-track a remote branch:

```text
branch 'feature' set up to track 'origin/feature'.
Switched to a new branch 'feature'
```

Libra creates the local branch directly from the existing local remote-tracking ref (including non-`origin` remotes and `checkout.defaultRemote` disambiguation) without running `pull`.

Already on the target branch (no-op):

```text
Already on main
```

Path restore:

```text
Updated 1 path(s) from HEAD
```

`--quiet` suppresses all `stdout` output.

## Structured Output (JSON)

`checkout` supports `--json` and `--machine` for the compatibility surface. `--json` emits a normal command envelope; `--machine` emits the same envelope as one NDJSON line. Nested `restore`, branch-upstream, and pull output is suppressed so stdout contains only the checkout result.

Example for switching to an existing local branch:

```json
{
  "ok": true,
  "command": "checkout",
  "data": {
    "action": "switch",
    "previous_branch": "main",
    "previous_commit": "abc1234...",
    "branch": "feature-x",
    "commit": "def5678...",
    "short_commit": "def5678a",
    "switched": true,
    "created": false,
    "pulled": false,
    "already_on": false,
    "detached": false,
    "tracking": null
  }
}
```

| Action | When emitted |
|--------|--------------|
| `show-current` | `libra checkout` with no branch |
| `already-on` | Target branch is already checked out |
| `switch` | Existing local branch checkout |
| `create` | `checkout -b <branch> [<start-point>]`, `checkout -B <branch> [<start-point>]`, or `checkout --orphan <new-branch> [<start-point>]` |
| `track` | Local branch is created from a uniquely matched local remote-tracking ref (or `checkout.defaultRemote`) without pulling |
| `restore-paths` | Explicit `checkout [<tree-ish>] -- <pathspec>...` path restoration |

Remote auto-track output sets `created: true`, `pulled: false`, and includes `tracking.remote` plus `tracking.remote_branch`.

For `checkout --orphan`, `action` is `create`, `created` is `true`, `branch` is the unborn branch name, and `commit` / `short_commit` are `null` until the first user commit creates the branch ref.

For richer branch workflows, `libra switch --json ...` remains the preferred structured command. For file workflows, `libra restore --json ...` remains preferred; checkout path mode is only a Git-compatible alias.

Example for path restoration:

```json
{
  "ok": true,
  "command": "checkout",
  "data": {
    "action": "restore-paths",
    "previous_branch": "main",
    "branch": "main",
    "switched": false,
    "restore": {
      "source": "HEAD",
      "worktree": true,
      "staged": true,
      "restored_files": ["src/main.rs"],
      "deleted_files": []
    }
  }
}
```

## Design Rationale

### Why keep checkout as a compatibility command?

Git muscle memory is deeply ingrained. Developers who have used `git checkout` for years will instinctively type `libra checkout main`. Rather than forcing an immediate mental model change, Libra provides `checkout` as a thin wrapper that handles the most common patterns. This lowers the adoption barrier while the recommended `switch`/`restore` split is documented and encouraged.

The command intentionally keeps file restoration behind Git's explicit `--` separator. Plain `libra checkout <name>` remains branch mode; `libra checkout -- <path>` and `libra checkout <tree-ish> -- <path>` are compatibility aliases for the corresponding `restore` operations.

### Visible compatibility surface (post-C5)

`checkout` is exposed in top-level help (`libra --help`) as a compatibility
surface — it is **no longer hidden**. New users coming from Git can find it
without surprise, but the help banner and the command index both steer
day-to-day usage to `switch` (branch navigation) and `restore` (file
restoration). `switch` and `restore` provide:

- Typed command-specific error enums and stable error codes
- Structured JSON output (`--json` / `--machine`)
- Fuzzy branch suggestions on typos
- Explicit semantics (no ambiguity between "switch branch" and "restore file")

### Why DWIM remote-tracking checkout uses local refs without pulling?

When `libra checkout feature` finds a unique remote-tracking branch across any configured remote (or disambiguated by `checkout.defaultRemote`) and no local `feature` branch exists, it creates the local tracking branch directly at that local remote-tracking commit without invoking `pull` (`pulled: false` in `--json`), matching Git's DWIM semantics:

- **Offline & deterministic**: checking out a fetched remote branch never mutates remote-tracking refs or requires network access.
- **Multi-remote support**: works with non-`origin` remotes (such as `upstream/feature`) and fails closed with `'<name>' matched multiple (<N>) remote tracking branches` (`LBR-CONFLICT-002`) on ambiguity instead of falling back to pathspec restoration.
- **Explicit sync**: run `libra fetch` / `libra pull` explicitly when you want to advance remote-tracking refs.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Git | Libra | jj |
|---------|-----|-------|----|
| Show current branch | `git branch --show-current` | `libra checkout` (no args) | `jj log -r @` |
| Switch branch | `git checkout main` | `libra checkout main` | `jj edit <rev>` |
| Previous checkout target | `git checkout -` | `libra checkout -` | N/A |
| Create and switch | `git checkout -b feature` | `libra checkout -b feature` | `jj new` + `jj branch create` |
| Create from commit | `git checkout -b fix abc1234` | `libra checkout -b fix abc1234` | `jj new abc1234` + `jj branch create fix` |
| Force-create / reset branch | `git checkout -B feature main` | `libra checkout -B feature main` | N/A |
| Auto-track remote | `git checkout feature` (creates tracking) | `libra checkout feature` (creates tracking from local remote-tracking ref; honors `checkout.defaultRemote`) | N/A |
| Restore files | `git checkout -- file` | `libra checkout -- file` (prefer `libra restore file`) | `jj restore` |
| Restore files from revision | `git checkout HEAD -- file` | `libra checkout HEAD -- file` (prefer `libra restore --source HEAD -S -W file`) | `jj restore --from <revision>` |
| Detach HEAD | `git checkout <commit>` / `git checkout --detach <branch>` | `libra checkout <commit>` / `libra checkout -d`/`--detach <branch>` | `jj edit <rev>` |
| Track remote branch | `git checkout -t`/`--track <remote>/<branch>` | `libra checkout -b <new> --track <start-point>` (remote start points track by default; explicit `--track` also tracks local branches) | N/A |
| Structured output | No | `--json` / `--machine` for branch compatibility actions | `--template` |

Patch mode (`-p`/`--patch`) and its navigation flags (`--auto-advance` / `--no-auto-advance`) are supported; `--no-auto-advance` requires `-p`/`--patch` (`LBR-CLI-002`), while `--auto-advance` is accepted without `-p` (matching Git).

## Error Handling

`checkout` has a typed `CheckoutError` for checkout-owned failures and delegates path restore failures to `restore` while preserving stable codes.

| Scenario | Stable code | Message | Exit |
|----------|-------------|---------|------|
| Dirty worktree (unstaged or staged changes) | `LBR-REPO-003` | "local changes would be overwritten by checkout" | 128 |
| Untracked file would be overwritten | `LBR-CONFLICT-002` | "local changes would be overwritten by checkout" | 128 |
| Nonempty tracked gitlink directory would be removed or replaced during local-branch/detached navigation, including explicit branch creation/reset with `-b` / `-B` | `LBR-CONFLICT-002` | "refusing to replace non-empty worktree directory '{path}'"; move nested files safely aside before retrying. | 128 |
| Internal branch blocked | `LBR-CLI-003` | "checking out '{name}' branch is not allowed" | 128 |
| Create internal branch blocked | `LBR-CLI-003` | "creating/switching to '{name}' branch is not allowed" | 128 |
| Branch not found (no remote match) | `LBR-CLI-003` | "path specification '{name}' did not match any files known to libra" | 129 |
| No resolvable previous checkout target | `LBR-CLI-003` | "no previous checkout target is available" | 129 |
| Previous checkout reflog read failed | `LBR-IO-001` | "failed to read the current worktree HEAD reflog: ..." | 128 |
| Previous checkout record is malformed or unreadable | `LBR-REPO-002` | "the current worktree HEAD navigation record is invalid: ..." | 128 |
| Pathspec not matched in path mode | `LBR-CLI-003` | "pathspec '{path}' did not match any files" | 128 |
| Patch or `--pathspec-from-file` combined with `-b`/`-B`/`--orphan` | `LBR-CLI-002` | "checkout path mode cannot be combined with {flag}" | 128 |
| `--detach` combined with a positional path | `LBR-CLI-002` | "git checkout: --detach does not take a path argument '{path}'" | 128 |
| `--orphan` combined with explicit tracking | `LBR-CLI-002` | "'--orphan' cannot be used with '-t'" | 128 |
| Explicit tracking combined with updating paths | `LBR-CLI-002` | "'--track' cannot be used with updating paths" | 128 |
| `-b`/`-B`/`--orphan` combined with a start point and an extra path | `LBR-CLI-002` | "Cannot update paths and switch to branch '{name}' at the same time." | 128 |
| `-b`/`-B` start point is not a commit | `LBR-CLI-003` | "'{start-point}' is not a commit and a branch '{name}' cannot be created from it" | 128 |
| Current branch (no-op) | N/A | Prints "Already on {branch}" and succeeds | 0 |
| Branch storage query failure | `LBR-IO-001` | "failed to resolve checkout target: {detail}" | 128 |
| Corrupt branch reference | `LBR-REPO-002` | "failed to resolve checkout target: {detail}" | 128 |

An unborn orphan checkout may return only to an existing attached branch when its index and tracked worktree already match that branch commit and no untracked path would be overwritten. A non-matching index, a tracked worktree change, checkout --detach, a raw commit, and a tag still exit 128 with LBR-REPO-003 and do not move HEAD. An untracked path that the target would overwrite still exits 128 with LBR-CONFLICT-002, leaves HEAD on the orphan, and keeps that file.

## Issue #477 notes

remaining unsupported interactive options fail with `LBR-UNSUPPORTED-001`
`--detach` with no target detaches at the current commit


> `clone --separate-git-dir` pointer layout: when `<worktree>/.libra` is a `gitdir:`
> pointer file, this command is refused with `LBR-UNSUPPORTED-001` before any index,
> `HEAD` or ref write. Only `status`, `log`, `cat-file`, the no-argument `branch`
> listing, `alternates list`, `clone`, `upgrade`, `ui`, `login`, `whoami`, `logout` and
> `completions` run in that layout.

`checkout -b <branch> A...B` (or `A...`, defaulting the right side to `HEAD`) uses the single best merge base as the new branch start; zero or multiple best merge bases fail with `LBR-CLI-003` without creating the branch or changing HEAD.

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes.

## Same-Name Unborn Orphan Rebuild

same-name unborn orphan with -f clears the index. `checkout -f --orphan <same>` on the currently checked-out unborn branch exits 0, clears the index atomically via `write_atomic` (refusing symlink index paths fail-closed), keeps `HEAD` unborn on `<same>`, and preserves worktree files as untracked.

same-name unborn orphan without -f clears the index. `checkout --orphan <same>` on the currently checked-out unborn branch follows the same rebuild path: exits 0, clears the index atomically, leaves `HEAD` unborn on `<same>`, and preserves worktree bytes. Committed same-name branches remain rejected with `LBR-CONFLICT-002` (exit 128), and `checkout --orphan <new-name>` continues to preserve the start-point index.


## Wave AC Notes (`CSR2-04`, `CSR2-11`, `CSR2-12`, `CFP-05`)

- `checkout -p` / `--patch` bypasses remote-tracking DWIM so patch mode always resolves its argument as a tree-ish or pathspec rather than creating a tracking branch (`CSR2-04`).
- Ambiguous remote-tracking branch DWIM honors `advice.checkoutAmbiguousRemoteBranchName` (emitting Git-style `hint:` guidance unless disabled; `CFP-05`).
- Same-commit `checkout -B <branch>`, `checkout --detach`, and `checkout -b <branch>` preserve staged and unstaged local changes (`CSR2-11`).
- On an unborn `HEAD`, `checkout -b/-B <new> <start-point>` succeeds when the index matches `<start-point>` (`CSR2-12`).

## Wave AD Notes (`RBT-04`, `RBT-08`, `CSR2-13`)

- Supports non-`refs/heads/*` symbolic `HEAD` targets and checkout (`RBT-04` / `TC-0347`).
- `@{-1}` expands even when the previously checked-out branch has been deleted in `-b`, `-B`, and `--orphan` (`RBT-08`).
- Supports custom `remote.<name>.fetch` DWIM refspecs and explicit `checkout <branch> --` disambiguation without falling back to pathspec matching (`CSR2-13`).
## Wave AF Notes (`CSR2-03`, `CSR2-06`, `CSR2-07`, `CSR2-08`)

- **Unborn `--detach` & `--orphan` fixes (`CSR2-03` / `#676`)**: fixes D/F conflicts on unborn `checkout --detach` (`TC-0322`) and aligns unborn `checkout --orphan` branch listing (`TC-1787`).
- **Long-running `filter-process` (`CSR2-06` / `#705`)**: supports Git long-running `filter.<driver>.process` smudge/clean protocol during worktree materialization.
- **Parallel checkout workers (`CSR2-07` / `CSR2-08`)**: honors `checkout.workers` / `checkout.thresholdForParallelism` and emits Git-compatible `GIT_TRACE2_EVENT` `["git", "checkout--worker"]` events.

## Wave AH Notes (`CSR2-01`, `CSR2-09`, `CFP-17`)

- **Recursive submodule checkout (`CSR2-09` / `#718`)**: adds `--recurse-submodules` / `--no-recurse-submodules` (last wins; falls back to `submodule.recurse`) to recursively detach-checkout initialized `160000` submodules while failing closed on dirty submodule worktrees unless `--force` is given (`TC-0398`).
- **`post-checkout` hook parity (`CSR2-09` / `#718`)**: exports `GIT_DIR` and `GIT_WORK_TREE` alongside `LIBRA_DIR` and `LIBRA_WORK_TREE` for unborn and committed `checkout -b` (`TC-0399`).
- **Sparse-checkout aware materialization (`CSR2-01`, `CFP-17`)**: lifts the legacy CLI sparse guard so `checkout` honors `.libra/info/sparse-checkout` rules and preserves `skip-worktree` on out-of-cone paths without unnecessary promisor fetches.
