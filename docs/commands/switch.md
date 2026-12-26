# `libra switch`

Switch branches, create and switch to a new branch, or detach HEAD at a specific commit.

**Alias:** `sw`

## Synopsis

```
libra switch <branch>
libra switch -
libra switch -c <name> [<start-point>]
libra switch -C <name> [<start-point>]
libra switch --orphan <name>
libra switch -d <commit|tag|branch>
libra switch --track <remote/branch>
libra switch [--guess | --no-guess] <branch>
```

## Description

The clean-worktree preflight uses explicit `text`/`eol` clean comparison. Equivalent CRLF/LF content does not cause a false dirty rejection when switching branches. Worktree materialization also applies the shared smudge conversion for `text`/`eol` attributes and `core.autocrlf`/`core.eol` (preserving binary payloads for `text=auto`/`autocrlf=true`); real local changes retain their normal protection. `text=auto` uses the same comparison with binary detection and protection for historical CRLF index content. See [add](add.md) for `--renormalize`, bounded index evidence reads and remaining configuration limits.

`libra switch` is the primary command for changing branches. It validates that the working tree is clean before switching, updates HEAD and the index, and restores the working tree to match the target commit. Unlike `libra checkout`, which exists as a Git-compatibility surface, `switch` is the recommended command for branch operations.

The command supports multiple modes: switching to an existing local branch (default), returning to the previous checkout target with `-`, creating a new branch with `-c`, force-creating or resetting a branch with `-C`, creating an unborn orphan branch with `--orphan`, detaching HEAD with `-d`, and tracking a remote branch with `--track`. When the target branch is already the current branch, the command is a no-op and skips the cleanliness check entirely.

Libra does not manage submodule contents. If switching to a branch or detached target would remove or replace a tracked gitlink (mode `160000`) whose directory is nonempty, it refuses with `LBR-CONFLICT-002` before changing HEAD, branch refs, reflogs, the index, or the working tree. This check also applies to branch creation/reset (`-c` / `-C`) and cannot be bypassed with `--force`. Move the nested files safely aside before retrying. An empty Libra-owned directory placeholder can be removed successfully. This is Libra's protection boundary; Git's default checkout can instead leave a nonempty submodule directory in place. For regular tracked directories (for example `destdir/`), ordinary `switch` replaces a non-empty tracked directory with a tracked file when every entry inside it is removed by the switch, while refusing with `LBR-CONFLICT-002` if untracked files remain inside `destdir/`; `switch -f` / `--force` removes leftover entries inside `destdir/` and replaces it with the target file.

When switching with `-f` / `--force` / `--discard-changes`, Libra checks every path component before deleting or replacing worktree entries: it never follows a leading symbolic link when removing paths absent from the target tree, and it unlinks a blocking regular file or leading directory symbolic link (without modifying the symbolic link target) before creating real directories and writing target files.

`libra switch -` selects the source of the most recent `switch` or `checkout` movement in this worktree's HEAD reflog. A branch source follows that local branch's current tip; a detached source uses the full stored object ID. Every successful movement is recorded, so repeating `switch -` toggles between the two targets. If there is no navigation record, the recorded branch was deleted, or the newest record is malformed, Libra fails before changing HEAD, the index, or the working tree.

Fuzzy branch name suggestions are provided via Levenshtein distance when a branch is not found, helping catch typos without requiring exact matches.

After a state-changing switch, advisory `.libra/hooks/post-checkout` receives the old
OID, new OID, and branch flag `1`. Already-on no-ops do not invoke it. Set
`LIBRA_NO_HOOKS=1` only for an explicit policy bypass. See
[Repository hooks](repository-hooks.md) for sandbox and output behavior.

Switching materializes the target entry's permission bits under the process `umask`, setting or clearing the execute bit as the entry mode requires (plan issues/470 FM-01).

## Options

When `core.sparseCheckout=true`, `libra switch` honors `.libra/info/sparse-checkout` rules, preserving `skip-worktree` bits on out-of-cone paths and materializing only in-cone entries (Wave AH `CSR2-01` / `CFP-17`).

| Flag | Long | Value | Description |
|------|------|-------|-------------|
| | `<branch>` | positional (optional) | Target local branch, `-` for the previous checkout target, or a commit/tag/branch with `--detach` |
| `-c` | `--create` | `<name>` | Create a new branch and switch to it |
| `-C` | `--force-create` | `<name>` | Create a new branch or reset an existing one and switch to it; on an unborn `HEAD` with no `<start-point>`, re-points unborn `HEAD` to `refs/heads/<name>` while preserving index and worktree |
| `-f` | `--force` / `--discard-changes` | | Proceed even if the index or worktree differs from `HEAD`, discarding local tracked changes, unlinking blocking regular files or leading directory symbolic links (without modifying symlink targets), and replacing non-empty non-submodule directories (such as `destdir/`). Never follows a leading symbolic link when removing paths. |
| | `--orphan` | `<name>` | Create a new unborn orphan branch with no parents and switch to it |
| `-d` | `--detach` | | Detach HEAD at the given commit, tag, or branch. With no target, detach at the current HEAD (unborn HEAD is refused: `You are on a branch yet to be born`, `LBR-REPO-003`, exit 128) |
| | `--track[=direct\|inherit]` | | Set up upstream tracking configuration (`direct` or `inherit`, default `direct`) when creating a local branch; honors `branch.autoSetupMerge=inherit` and custom `remote.<name>.fetch` DWIM refspecs (`CSR2-13`) |
| | `--no-track` | | Do not set up upstream tracking configuration even when creating from a remote-tracking branch or with `branch.autoSetupMerge` configured (overrides `--track`; `CSR2-13`) |
| | `--guess` | | Auto-create a tracking branch when `<branch>` uniquely matches one remote (default; DWIM) |
| | `--no-guess` | | Disable the remote-tracking guess; require a local branch or explicit `--track` |
| | `--ignore-other-worktrees` | | Accepted for CLI compatibility, but **does NOT** bypass Libra's other-worktree safety guard (intentionally-different from Git): Libra never allows the same shared branch checked out in two worktrees. It is a silent no-op in a single-worktree repo; against a real collision the switch is still refused, and the refusal points at `libra worktree doctor` / `libra worktree repair --confirm` for settling a stale recorded owner. |
| | `--no-progress` | | Do not show a progress meter. Accepted no-op for Git parity: Libra's switch never renders a progress meter. |

### Flag details

**`-c / --create <name> [start-point]`**: Creates a new branch named `<name>` from `<start-point>` (or HEAD if omitted), then switches to it. Validates the name, checks that no branch with that name already exists, and rejects reserved internal branch names.

```bash
libra switch -c feature-x              # New branch from HEAD
libra switch -c fix-123 abc1234        # New branch from specific commit
libra switch -c release-2.0 main       # New branch from another branch
```

**`-C / --force-create <name> [start-point]`**: Like `--create`, but if a branch named `<name>` already exists its ref is reset in place to `<start-point>` (or HEAD), preserving branch configuration rather than deleting and recreating the branch. Refuses to reset the currently checked-out branch or a branch checked out in another worktree. On an unborn `HEAD` (a freshly initialized repository with no commits yet) without `<start-point>`, `libra switch -C <name>` re-points unborn `HEAD` to `refs/heads/<name>` while preserving the current index and worktree so the first commit lands on `<name>`.

```bash
libra switch -C feature-x              # Reset feature-x to HEAD and switch (or rename unborn HEAD)
libra switch -C fix-123 abc1234        # Reset fix-123 to specific commit
```

After `-c` or `-C` succeeds, `HEAD` remains a symbolic reference to the created/reset branch (`refs/heads/<name>`), including when a start-point was provided.

**`--orphan <name>`**: Creates an unborn branch with no parent history, then switches `HEAD` to `refs/heads/<name>` without creating a branch ref yet.
switch --orphan clears the index and removes tracked worktree files (while `checkout --orphan` still preserves the index and worktree), so the first user commit starts from an empty index after you stage new files.
With `-f` / `--discard-changes`, switch --discard-changes --orphan clears tracked changes and keeps untracked files (capturing a bounded recovery snapshot under `.libra/switch-orphan-recovery/` before deletion so mid-flight failures restore dirty bytes and the original index).
Without `--discard-changes`, the working tree must be clean before the switch; unsafe paths (such as `.libra/*`), symlink ancestors, non-empty gitlink directories, and existing branch names are rejected fail-closed.

```bash
libra switch --orphan fresh-start      # Unborn branch; first commit has no parents
```

**`-d / --detach`**: Moves HEAD to point directly at a commit rather than a branch. Useful for inspecting historical states or building from tags.

```bash
libra switch --detach v1.0             # Detach at a tag
libra switch --detach abc1234          # Detach at a commit
```

**`-`**: Returns to the previous branch or detached commit recorded by the latest HEAD navigation entry. The shortcut is shared with `checkout -`, so either command can toggle a movement made by the other.

```bash
libra switch topic
libra switch -                         # Return to the prior branch
libra switch -                         # Return to topic
```

**`--track`**: Looks up the remote-tracking reference, creates a local branch with the same name, sets upstream tracking, and switches to it. Conflicts with `--create` and `--detach`.

```bash
libra switch --track origin/main       # Track and switch to remote branch
libra switch --track feature            # Assumes origin/feature
```

**`--guess` / `--no-guess`**: When `<branch>` is not an existing local branch but exactly one remote has a tracking branch of that name, `--guess` (the default) creates a local branch of the same name, sets it to track that remote branch, and switches to it -- the same single-step behavior as `--track <remote>/<branch>`. Guessing is on by default; the effective setting follows `--no-guess` > `--guess` > `-c checkout.guess=<bool>` > persistent `checkout.guess` (default `true`), so an explicit flag always overrides config and malformed values fail closed. When several remotes carry the name, the switch fails with `LBR-CONFLICT-002` (`'<branch>' matched multiple (<N>) remote tracking branches`, exit 128) unless `-c checkout.defaultRemote=<remote>` (last wins; a present-empty `-c checkout.defaultRemote=` shadows any persistent default and stays ambiguous without falling back; overrides are never persisted) or persistent `checkout.defaultRemote` selects one. `libra checkout <branch>` shares the same full-remote DWIM matching and ambiguity reporting. The explicit `remote/branch` form (e.g. `libra switch origin/main`) is unaffected and still errors with a hint to use `--track`.

```bash
libra switch feature                                       # Auto-track origin/feature if only origin has it
libra -c checkout.defaultRemote=upstream switch feature    # Disambiguate multiple remotes for one invocation
libra -c checkout.guess=false switch feature               # Disable DWIM guessing for one invocation
libra switch --no-guess feature                            # Fail instead of guessing a remote branch
```

## Common Commands

```bash
libra switch main                      # Switch to an existing branch
libra switch -                         # Return to the previous checkout target
libra switch -c feature-x              # Create and switch to a new branch
libra switch -c fix-123 abc1234        # Create branch from specific commit
libra switch -C feature-x              # Reset branch to HEAD and switch
libra switch --orphan fresh-start      # Create unborn branch; first commit has no parents
libra switch --detach v1.0             # Detach HEAD at a tag
libra switch --track origin/main       # Track and switch to remote branch
libra switch feature                   # Auto-create a tracking branch from a unique remote (guess)
libra switch --no-guess feature        # Disable remote-tracking guessing
libra switch --json main               # Structured JSON output for agents
```

## Human Output

Default human mode writes the result to `stdout`.

Switch to an existing branch:

```text
Switched to branch 'main'
```

Create and switch to a new branch:

```text
Switched to a new branch 'feature'
```

Detach HEAD at a commit:

```text
HEAD is now at abc1234
```

Already on the target branch (no-op):

```text
Already on 'main'
```

`--quiet` suppresses all `stdout` output.

## Structured Output (JSON examples)

`libra switch` supports the global `--json` and `--machine` flags.

- `--json` writes one success envelope to `stdout`
- `--machine` writes the same schema as compact single-line JSON
- `stderr` stays clean on success

Switch to an existing branch:

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "feature",
    "commit": "def5678abc1234901234567890abcdef12345678",
    "created": false,
    "detached": false,
    "unborn": false,
    "already_on": false,
    "tracking": null
  }
}
```

Create and switch to a new branch:

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "feature-x",
    "commit": "abc1234def5678901234567890abcdef12345678",
    "created": true,
    "detached": false,
    "unborn": false,
    "already_on": false,
    "tracking": null
  }
}
```

Create an unborn orphan branch:

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "fresh-start",
    "commit": "0000000000000000000000000000000000000000",
    "created": true,
    "detached": false,
    "unborn": true,
    "already_on": false,
    "tracking": null
  }
}
```

Detach HEAD at a tag or commit:

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": null,
    "commit": "def5678abc1234901234567890abcdef12345678",
    "created": false,
    "detached": true,
    "unborn": false,
    "already_on": false,
    "tracking": null
  }
}
```

Track and switch to a remote branch:

```json
{
  "ok": true,
  "command": "switch",
  "data": {
    "previous_branch": "main",
    "previous_commit": "abc1234def5678901234567890abcdef12345678",
    "branch": "feature",
    "commit": "def5678abc1234901234567890abcdef12345678",
    "created": true,
    "detached": false,
    "unborn": false,
    "already_on": false,
    "tracking": {
      "remote": "origin",
      "remote_branch": "feature"
    }
  }
}
```

### Schema Notes

- `previous_branch` is `null` when HEAD was detached before the switch
- `branch` is `null` when HEAD is now detached (`--detach`)
- `unborn` is `true` only after `--orphan`; `commit` is the all-zero OID until the first user commit creates the branch ref
- `already_on` is `true` when the target branch equals the current branch (no-op)
- `tracking` is present with `--track` or a successful guess, containing `remote` and `remote_branch`
- `created` is `true` when `--create`, `--force-create`, `--track`, or a guess created or reset a local branch

## Design Rationale

### Why separate from checkout?

Git's `checkout` is overloaded: it switches branches, restores files, detaches HEAD, and creates branches -- all through the same command with different flag combinations. This makes it difficult for both humans and AI agents to predict behavior. Libra follows Git's own modernization path (introduced in Git 2.23) by splitting `checkout` into `switch` (branch operations) and `restore` (file operations). `libra switch` handles only branch-related state changes, making its behavior predictable and its error messages precise.

Keeping `switch` focused also simplifies structured output: every `SwitchOutput` contains the same fields regardless of the operation mode, so agents can parse results without guessing which schema variant applies.

### Why auto-track remote branches?

When `--track origin/feature` is used, Libra automatically creates a local branch, sets upstream tracking, and switches to it in a single atomic operation. This eliminates the multi-step ceremony of `git fetch && git branch feature origin/feature && git branch -u origin/feature feature && git switch feature`. For AI agents operating in trunk-based workflows, reducing a four-command sequence to one command means fewer failure points and simpler tool orchestration.

The `--track` flag defaults to the `origin` remote when only a branch name is provided (e.g., `libra switch --track feature` assumes `origin/feature`), which matches the most common remote setup.

### Why fuzzy suggestions?

When a branch name is not found, Libra computes Levenshtein distance against all known branches and suggests matches within edit distance 2. This catches common typos (`faeture` instead of `feature`) without requiring glob patterns or regex. The suggestions appear as actionable hints in the error output, reducing round-trips for both human users and AI agents that can parse hint text.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Git | Libra | jj |
|---------|-----|-------|----|
| Switch branch | `git switch main` | `libra switch main` | `jj edit <rev>` |
| Previous checkout target | `git switch -` | `libra switch -` | N/A |
| Create and switch | `git switch -c feature` | `libra switch -c feature` | `jj new -m "feature"` + `jj branch create feature` |
| Create from commit | `git switch -c fix abc1234` | `libra switch -c fix abc1234` | `jj new abc1234` + `jj branch create fix` |
| Detach HEAD | `git switch --detach v1.0` | `libra switch --detach v1.0` | `jj edit <rev>` (always detached-like) |
| Track remote | `git switch --track origin/main` | `libra switch --track origin/main` | N/A (jj tracks all remotes) |
| Force create | `git switch -C feature` | `libra switch -C feature` | N/A |
| Orphan branch | `git switch --orphan <name>` | `libra switch --orphan <name>` | `jj new root()` |
| Structured output | No | `--json` / `--machine` | `--template` |
| Fuzzy suggestions | No | Levenshtein-based "did you mean" hints | No |
| Clean-state validation | Warns but proceeds (sometimes) | Blocks switch with actionable error | No dirty state concept |

## Error Handling

Every `SwitchError` variant maps to an explicit `StableErrorCode`.

| Scenario | Error Code | Exit | Hint |
|----------|-----------|------|------|
| Missing track target | `LBR-CLI-002` | 129 | "provide a remote branch name, for example 'origin/main'." |
| Missing detach target | `LBR-CLI-002` | 129 | "provide a commit, tag, or branch to detach at." |
| Missing branch name | `LBR-CLI-002` | 129 | "provide a branch name." |
| Branch not found | `LBR-CLI-003` | 129 | "create it with 'libra switch -c {name}'." + fuzzy suggestions |
| No resolvable previous checkout target | `LBR-CLI-003` | 129 | "switch to another branch or commit first." |
| Previous checkout reflog read failed | `LBR-IO-001` | 128 | Check `.libra/libra.db` permissions and retry. |
| Previous checkout record is malformed or unreadable | `LBR-REPO-002` | 128 | Inspect `libra reflog show HEAD` and remove or repair the newest corrupt navigation entry. |
| Got remote branch | `LBR-CLI-003` | 129 | "use 'libra switch --track ...' to create a local tracking branch." |
| Remote branch not found | `LBR-CLI-003` | 129 | "Run 'libra fetch {remote}' to update remote-tracking branches." |
| Invalid remote branch | `LBR-CLI-003` | 129 | "expected format: 'remote/branch'." |
| Ambiguous guess remote | `LBR-CONFLICT-002` | 128 | "it exists on remotes: ..." + "use 'libra switch --track <remote>/<branch>' to pick one, or set checkout.defaultRemote." |
| Branch already exists | `LBR-CONFLICT-002` | 128 | "use 'libra switch {name}' if you meant the existing local branch." |
| Internal branch blocked | `LBR-CLI-003` | 129 | -- |
| Unstaged changes | `LBR-REPO-003` | 128 | "commit or stash your changes before switching." |
| Uncommitted changes | `LBR-REPO-003` | 128 | "commit or stash your changes before switching." |
| Untracked file would be overwritten | `LBR-CONFLICT-002` | 128 | "move or remove it before switching." |
| Nonempty tracked gitlink directory would be removed or replaced | `LBR-CONFLICT-002` | 128 | Move nested files safely aside before retrying; an empty Libra-owned directory placeholder can be removed. |
| Status check failed | `LBR-IO-001` | 128 | -- |
| Commit resolve failed | `LBR-CLI-003` | 129 | "check the revision name and try again." |
| Branch creation failed | `LBR-IO-002` | 128 | -- |
| HEAD update failed | `LBR-IO-002` | 128 | -- |
| Delegated (branch/restore) | Original code | Original | Original hints |

`switch -c <existing-branch>` currently preserves the original `branch`
command conflict contract through `DelegatedCli`, so that path keeps the branch
command's existing error shape instead of adding the `SwitchError::BranchAlreadyExists`
hint.

## Issue #477 notes

`--detach` with no target detaches at the current commit


> `clone --separate-git-dir` pointer layout: when `<worktree>/.libra` is a `gitdir:`
> pointer file, this command is refused with `LBR-UNSUPPORTED-001` before any index,
> `HEAD` or ref write. Only `status`, `log`, `cat-file`, the no-argument `branch`
> listing, `alternates list`, `clone`, `upgrade`, `ui`, `login`, `whoami`, `logout` and
> `completions` run in that layout.

## Same-Name Unborn Orphan Boundary

switch --orphan refuses the currently checked-out unborn branch with `LBR-CONFLICT-002` (exit 128) and leaves `refs/heads` unchanged. Use `libra checkout [--force] --orphan <same>` to rebuild the currently checked-out unborn branch.


## Wave AC Notes (`CFP-05`, `CSR2-11`)

- Ambiguous remote-tracking branch DWIM honors `advice.checkoutAmbiguousRemoteBranchName` (emitting `hint:` guidance unless set to `false`; `CFP-05`).
- Same-commit `switch`, `switch -c`/`-C`, and `switch --detach` preserve staged and unstaged local changes (`CSR2-11`).
## Wave AF Notes (`CSR2-06`, `CSR2-07`, `CSR2-08`)

- **Long-running `filter-process` (`CSR2-06` / `#705`)**: honors `filter.<driver>.process` long-running smudge/clean filters when materializing target worktree files.
- **Parallel checkout workers (`CSR2-07` / `CSR2-08`)**: uses parallel checkout workers (`checkout.workers` / `checkout.thresholdForParallelism`) and emits `GIT_TRACE2_EVENT` `["git", "checkout--worker"]` trace events.

## Wave AH Notes (`CSR2-01`, `CFP-17`)

- **Sparse-checkout aware switching**: lifts the legacy CLI sparse guard so `libra switch` evaluates `.libra/info/sparse-checkout`, preserves `skip-worktree` bits on out-of-cone paths, and materializes only in-cone entries.
