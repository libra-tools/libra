# `libra pull`

Fetch objects from a remote and integrate the fetched branch into the current branch.

## Synopsis

```text
libra pull [-v | --verbose] [-q | --quiet] [--ff-only] [--ff] [--no-ff] [--squash] [--no-commit] [--commit] [--log[=<n>] | --no-log] [--verify-signatures | --no-verify-signatures] [--autostash] [--no-progress] [-r | --rebase[=<mode>]] [--no-rebase] [--depth <n>] [<repository> [<refspec>...]]
```

## Description

An unreadable attribute source or unsafe worktree path stops the preflight with `LBR-IO-001` and retains the underlying cause so it can be corrected before retrying.

The merge preflight used by `pull` honors explicit `text`/`eol` clean comparison. A CRLF working file equal to its indexed LF content after conversion does not block `pull --ff-only`; real local changes still reject unsafe integration. Fetch and merge strategies are unchanged. `text=auto` uses the same comparison with binary detection and protection for historical CRLF index content. See [add](add.md) for `--renormalize`, bounded index evidence reads and remaining configuration limits.

`libra pull` combines `fetch` and the same merge engine used by `libra merge`. It downloads new objects, updates remote-tracking refs (for configured remotes or explicit `<src>:<dst>` refspecs), and then integrates the selected upstream into the current branch. A remote URL that points at a Git v2 bundle is re-read on every pull, so replacing the bundle file can fast-forward the current branch. The `<repository>` may be an anonymous local-path / `file://` URL spec, which is resolved as an unnamed remote and merges the brought-down ref (issues/480 HP-06). **Behavior note (PL-10):** an anonymous local-path, `.`, or `file://` repository without an explicit `<src>:<dst>` refspec keeps `FETCH_HEAD`-only semantics and writes no `refs/remotes/*` tracking refs (when `<refspec>` is omitted, it pulls remote `HEAD`, including detached `HEAD`); pass an explicit branch/tag `<src>:<dst>` refspec if you also want to write `<dst>`.

With `-r` / `--rebase[=<mode>]`, the integration step replays local-only commits on top of the fetched upstream tip. `--rebase` accepts Git booleans (`true`/`false`/`yes`/`no`/`on`/`off`/`1`/`0`, case-insensitive; `--rebase=` means `false`), `interactive`/`i` (runs an interactive rebase using the same sequence-editor order as `libra rebase -i`, skipping the editor when fast-forwardable), and short `-r<value>` (taking the remainder of the token as the mode). `merges`/`m` is explicitly refused before fetch with `LBR-UNSUPPORTED-001` (exit 128), and invalid values (including `preserve`/`p`; unlike Git, Libra does not print an extra superseded line) are refused before fetch with `LBR-CLI-002` (exit 129). When used with an explicit `<repository> <refspec>`, `pull --rebase` rebases onto the fetched target (for an anonymous repository such as `.`, a local path, or `file://` without an explicit `:dst`, it stays `FETCH_HEAD`-only without creating `refs/remotes/*` and passes the fetched commit OID to the `pre-rebase` hook, matching Git; explicit `<src>:<dst>` writes and targets `<dst>`, while configured remotes keep `<remote>/<branch>`). If replay hits conflicts, resolve them and run `libra rebase --continue` or abort with `libra rebase --abort`.

On an **unborn branch** (current branch has no commits yet), a requested rebase (`--rebase`/`-r` or `branch.<name>.rebase`/`pull.rebase`, even when `--ff-only` folds dispatch to merge) checks the index before fetch: if any entries are staged, `pull` refuses with `fatal: Updating an unborn branch with changes added to the index.` (`LBR-REPO-003`, exit 128) without fetching or modifying repository state. When the index is empty, rebase mode performs an initial pull via the fast-forward merge path (JSON output contains `merge` with `old_commit: null`, omitting `rebase`).

On a **detached HEAD**, merge-mode `pull` with an explicit target (`<repository> <refspec>`, or an anonymous `<repository>` pulling remote `HEAD`, including `--ff-only --rebase`) succeeds while keeping `HEAD` detached (`branch: null` in JSON). Bare `libra pull` or `libra pull <configured-remote>` without a refspec prints Git's advisory block starting with `You are not currently on a branch.` (`LBR-REPO-003`, exit 128; Git exits 1). Rebase mode with a target on a detached HEAD is refused before fetch with `LBR-UNSUPPORTED-001` (exit 128).

When rebase is requested (from `--rebase`/`-r` or `branch.<name>.rebase`/`pull.rebase`, even if `--ff-only` folds dispatch to merge) on a branch that already has commits and `--autostash` is not passed, tracked local changes are refused before fetch with `cannot pull with rebase: You have unstaged changes.` or `cannot pull with rebase: Your index contains uncommitted changes.` (`LBR-REPO-003`, exit 128, `Hint: Please commit or stash them.`). Untracked files do not block this preflight, and `--autostash` allows pulling on a dirty working tree. After fetch, when the effective mode is rebase and `HEAD` is an ancestor of the fetched tip (fast-forwardable or already up to date), `pull` runs the fast-forward merge path instead of invoking rebase and forwards `--squash`, `--no-commit`, `--commit`, `--log`, `--verify-signatures`, and `--autostash` to merge; diverged and local-ahead histories continue to run rebase (ignoring `--squash`/`--no-commit`/`--commit`/`--log`, and emitting `warning: ignoring --verify-signatures for rebase` when CLI `--verify-signatures` was passed).

With `--ff-only`, pull fetches the upstream but refuses to create a merge commit when local and remote histories have diverged. Fast-forward and already-up-to-date pulls can succeed when the integration preflight allows them; an unresolved index still blocks the merge phase. Like Git, `--ff`, `--no-ff`, and `--ff-only` are last-one-wins on the command line (none of them conflict at parse time); `--ff-only` overrides `--rebase` in either order, while `--rebase` overrides `--ff` and `--no-ff`. `--ff-only` may also be combined with `--squash`, `--no-commit`, or `--commit`.

With `--no-ff`, pull always records a real merge commit even when the upstream could be fast-forwarded, mirroring `git pull --no-ff`. `--ff` explicitly allows a fast-forward and overrides `pull.ff` for the invocation. `--ff`, `--no-ff`, and `--ff-only` resolve by last-one-wins and may be combined with `--commit` or `--rebase` (with precedence resolved per Git: `--ff-only` wins over `--rebase`, and `--rebase` wins over `--ff`/`--no-ff`).

When no CLI `--rebase`/`--no-rebase` flag is passed, `branch.<name>.rebase` / `pull.rebase` decides whether rebase is requested and is not overridden by `--ff`, `--no-ff`, `--squash`, `--no-commit`, or `--commit`. A command-line `--rebase` or `--no-rebase` relaxes `pull.ff=only` to `--ff` for the invocation (whereas `pull.ff=only` with configured `pull.rebase=true` and no CLI rebase flag still enforces fast-forward-only). `--squash`, `--no-commit`, and `--commit` are accepted alongside `--rebase` (ignored when rebasing diverged history, and forwarded when fast-forwardable). Contradictory merge-commit options (`--squash` with `--no-commit`/`--commit`) are still rejected before fetch.

With `--depth <n>`, the fetch phase is limited to a shallow history of `n` commits per tip before integration, mirroring `git pull --depth`. `--depth` is fetch-only and conflicts with `--rebase`. The selected upstream must support shallow-boundary negotiation; a local Libra upstream fails closed with `LBR-REPO-002` before integration.

When command-line integration flags are omitted, Libra honors Git-style pull defaults
from local, global, then system config (variable names are case-insensitive):
`branch.<name>.rebase` overrides `pull.rebase`, and `pull.ff` accepts `true`, `false`,
or `only`. `merge.log` and `merge.verifySignatures` are read on merge-dispatched paths
(including fast-forwardable rebase), validated even when overridden by `--no-log` or
`--no-verify-signatures` (matching Git), and skipped when running a real rebase. CLI flags
still take precedence. Local and global encrypted values are decrypted before validation.
`pull.rebase=interactive`/`i` runs an interactive rebase, while `pull.rebase=merges`/`m`
(case-sensitive; e.g. `Merges` is a bad boolean config value) is explicitly unsupported
and fails with `LBR-CLI-002`. Empty or otherwise invalid local/global configured values
fail before fetch or integration with `LBR-CLI-002`; local/global config read failures
use `LBR-IO-001`. An unreadable or unsupported system config scope is skipped, so a
lower-precedence default or the built-in merge behavior can still be used.

When invoked with no arguments, the command reads the current branch tracking configuration (`branch.<name>.remote` and `branch.<name>.merge`). A configured local upstream (`branch.<name>.remote=.`, written by `libra branch -u <local-branch>`) is supported and integrates the local branch named by `branch.<name>.merge` directly using `FETCH_HEAD`-only semantics without creating `refs/remotes/*` tracking refs ([issues/480 HP-16](https://github.com/libra-tools/libra/issues/480)). When a configured `<repository>` is given alone, the current branch name is used as the remote branch. When an anonymous local-path, `.`, or `file://` `<repository>` is given—either alone (pulling remote `HEAD`) or with a destination-less `<refspec>`—`pull` keeps `FETCH_HEAD`-only semantics without updating `refs/remotes/*` tracking refs, while an explicit `<src>:<dst>` refspec updates `<dst>` and integrates it; if `<dst>` names the currently checked-out branch (`refs/heads/<current>`), `pull` enforces the fast-forward/`+` rule and defers updating that branch, index, and working tree to the integration phase (while still refusing destinations checked out in another linked worktree). For a configured remote, giving `<repository>` alone uses the current branch name and giving both `<repository>` and `<refspec>` fetches and integrates the specified remote ref.

### Source-side negative refspecs

Explicit pull accepts zero or one positive refspec plus any number of
`^<pattern>` negative filters (exact or one `*`). Positive selection is expanded
before all explicit negatives filter advertised source names, regardless of
argument order. More than one positive is still unsupported and fails with
`LBR-CLI-002` before remote resolution, discovery, object transfer,
`FETCH_HEAD`, or ref writes. Configured pulls consume negatives from
`remote.<name>.fetch` and the Issue-specific `fetch.negativeRefSpec` extension;
an explicit source overrides configured negatives, while explicit negatives
filter the explicit positive.

With default tag handling, a negative-only explicit pull, or one whose positive
is also excluded, completes the empty fetch, writes an empty `FETCH_HEAD`, then
exits 1 with `There are no candidates for merging among the refs that you just fetched.`
It does not run merge/rebase or change HEAD, refs, the index, or the working tree.
An independent `remote.<name>.tagOpt=--tags` selection can still fetch tags.
If a configured negative excludes the ref named by `branch.<name>.merge`, other
selected refs may still be fetched and recorded as `not-for-merge`, but pull
exits 1 with `no such ref was fetched` and does not integrate the previous
tracking value. Neither empty-selection path falls back to a stale tracking ref
or the advertised remote HEAD.

Before its merge phase starts, pull inherits `libra merge`'s index check. If there is no merge state but unresolved entries remain (for example after a conflicted squash), the merge phase fails with `LBR-CONFLICT-002` (exit 128, `phase: "merge"`) even when the fetched target is already up to date. That phase preserves HEAD, the index and working tree, and directs you to resolve the conflicts, stage them with `libra add`, then make a plain `libra commit`. Existing merge state retains the usual `merge --continue` / `--abort` guidance. Fetch may already have downloaded objects and updated remote-tracking refs before this merge-phase refusal.

Pull supports already-up-to-date, fast-forward, and single-head three-way merge results — including criss-cross histories with several merge bases, which the shared merge engine resolves through a recursive virtual ancestor exactly as `libra merge` does (see its "Criss-cross histories" section; a history nesting deeper than 20 levels, or with more than 32 merge bases at one level, is refused with `LBR-UNSUPPORTED-001`). If the local and remote branches conflict, pull returns the merge-owned `LBR-CONFLICT-002` error with `phase: "merge"` and, unless `--squash` was requested, leaves the same merge state that `libra merge` uses. For a non-squash conflict, resolve and stage the files with `libra add <path>` and run `libra merge --continue`, or run `libra merge --abort`. A squash conflict instead leaves unresolved index entries and no merge state: resolve and stage the files, then run a plain `libra commit`. Renames are detected per side exactly as `libra merge` detects them (see its "Renames" section), so a file the remote renamed while you changed it merges at the new path; `merge.renames` and `merge.renameLimit` apply here too. The path-level rename conflicts are inherited unchanged as well — `CONFLICT (rename/rename)`, `CONFLICT (rename/delete)` and `CONFLICT (rename involved in collision)` are printed before the conflict error in human output (under `--json`/`--machine` stdout stays machine-clean), and both sides renaming a file to the same path merges cleanly rather than conflicting. Directory/file collisions are settled the way `libra merge` settles them (see its "Directory/file collisions" section): the directory keeps the path, the file is moved to `<path>~HEAD` / `<path>~<branch>` and Git's `CONFLICT (file/directory)` line is printed before the conflict error in human output (under `--json`/`--machine` stdout stays machine-clean and only the error envelope reports the conflict).

Pull's merge phase also inherits directory-rename inference and
`merge.directoryRenames=true|false|conflict` from `libra merge`. The default
`conflict` mode suggests and stages the relocated path as an unresolved merge;
`true` relocates it automatically, and `false` leaves additions below the old
directory name. Split destinations stop the merge while leaving affected
additions at stage 0. Unknown values fail closed in the merge phase with
`LBR-REPO-003`; fetch may already have updated remote-tracking refs before
that phase-local refusal.

The merge path also inherits `merge.renormalize=true|false`. When enabled, the
shared three-way engine canonicalizes `text` / `eol`-attributed base, local, and
remote inputs before content merge, then preserves the local (ours-side) line
endings in the result. Pull exposes no `-X renormalize|no-renormalize` override;
use repository configuration. An invalid value fails with `LBR-REPO-003` only
if pull reaches a real three-way merge. Fetch may already have updated its
objects and remote-tracking refs; fast-forward and already-up-to-date
integration do not consume the setting. Arbitrary clean/smudge filters remain
unsupported.

With `--squash`, pull fetches and computes the merge but stages the merged tree without creating a commit or moving `HEAD`, leaving the result ready for a single-parent plain `libra commit` (mirroring `git pull --squash`). Even on conflict, no merge state is recorded and HEAD stays unchanged; resolve and stage the files before that ordinary commit. `merge --continue`, `--abort` and `--restart` report `no merge in progress`. With `--no-commit`, pull performs the merge and stages the result but stops before committing, recording merge state so the two-parent commit can be finalized with `libra merge --continue`. `--squash` and `--no-commit` conflict with each other. `--commit` requests that the merge be committed and is last-one-wins with `--no-commit` (the final flag decides); it does not itself force a merge commit or override the selected fast-forward policy, and conflicts only with `--squash`. All three flags are accepted alongside `--rebase` (ignored when rebasing diverged history, and forwarded when a fast-forwardable rebase dispatches through merge).

With `--autostash`, pull stashes your tracked working-tree changes before integrating (so a dirty tree does not block the merge/rebase) and re-applies them when the integration concludes. What "concludes" means depends on the path: the **rebase** path restores them even when the rebase fails; the **merge** path uses `libra merge`'s own autostash, which re-applies on a clean result or an up-front failure but **holds** the stash (JSON `autostash: "kept"`) while a conflicted non-squash merge is in progress — it is re-applied by `libra merge --continue` or `libra merge --abort`, never lost. A conflicted squash instead saves its autostash directly in `stash list` without applying it, preserving the unresolved index and working tree; resolve and commit the squash, then run `libra stash pop`. Saving failure warns and preserves the held sidecar reference. Untracked and ignored files are left in place. If re-applying the stash conflicts, the stash is promoted to the stash list and the failure is reported; recover it with `libra stash pop`.

## Global Config Schema Guard

Configuration schema compatibility is role-scoped. Before `libra pull` trusts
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

## Options

When `core.sparseCheckout=true` this command fails closed with `LBR-UNSUPPORTED-001`: sparse-aware rewriting is not implemented for `pull` yet (use `fetch` + sparse-aware `merge` / `checkout` / `switch` / `reset` / `restore`).

| Flag / Argument | Description | Example |
|-----------------|-------------|---------|
| `<repository>` | Remote name or anonymous local-path / `.` / `file://` repository to pull from. When omitted, uses the current branch's configured upstream. An anonymous repository keeps `FETCH_HEAD`-only semantics without writing `refs/remotes/*` tracking refs (unless an explicit `<src>:<dst>` refspec is supplied), and omitting `<refspec>` pulls remote `HEAD` (including detached `HEAD`). | `libra pull origin` / `libra pull ../upstream` |
| `<refspec>` | Branch name or explicit refspec on the remote (including `<src>:<dst>` branch/tag forms such as `refs/heads/main:refs/heads/topic` or `v1:refs/heads/from-tag`). Requires `<repository>`. When omitted for a configured remote, uses the current branch name; when omitted for an anonymous repository, pulls remote `HEAD`. | `libra pull origin main` / `libra pull origin v1:refs/heads/from-tag` |
| `--ff-only` | Refuse to create a merge commit; permits only fast-forward or already-up-to-date integration; unresolved index entries still refuse the merge phase. Last-one-wins with `--ff` and `--no-ff`; overrides `--rebase` in either order. | `libra pull --ff-only` |
| `--ff` | Explicitly allow a fast-forward merge, overriding `pull.ff=false|only`. Last-one-wins with `--no-ff` and `--ff-only`; overridden by `--rebase` and configured `pull.rebase=true`. | `libra pull --ff` |
| `--no-ff` | Always create a merge commit even when a fast-forward is possible. Last-one-wins with `--ff` and `--ff-only`; overridden by `--rebase` and configured `pull.rebase=true`. | `libra pull --no-ff` |
| `--squash` | Stage the merged tree without committing, moving `HEAD`, or recording merge state, including on conflict. Resolve and stage conflicts, then make a plain single-parent `libra commit`; merge control actions are unavailable. Conflicts with `--no-commit` and `--commit`; accepted with `--rebase` (ignored when rebasing diverged history, forwarded when fast-forwardable). | `libra pull --squash` |
| `--no-commit` | Merge and stage but stop before committing, recording merge state to finalize with `libra merge --continue`. Conflicts with `--squash`; last-one-wins with `--commit`; accepted with `--rebase` (ignored when rebasing diverged history, forwarded when fast-forwardable). | `libra pull --no-commit` |
| `--commit` | Commit the merge result; last-one-wins with `--no-commit` and does not override fast-forward policy. Conflicts with `--squash`; accepted with `--rebase` (ignored when rebasing diverged history, forwarded when fast-forwardable). | `libra pull --commit` |
| `--log[=<n>]` | Populate the merge commit message with at most `<n>` (default 20; signed integer with optional `k`/`m`/`g` suffix; `<= 0` disables) one-line commit summaries from the merged side. Last-one-wins with `--no-log`; falls back to `merge.log`; ignored in rebase mode without warning. | `libra pull --log=5 origin main` |
| `--no-log` | Disable shortlog descriptions in the merge commit message, overriding `--log` and `merge.log`. | `libra pull --no-log origin main` |
| `--verify-signatures` | Verify that the tip commit being merged has a valid signature against the repository vault key (GPG trust levels are not modelled). Last-one-wins with `--no-verify-signatures`; falls back to `merge.verifySignatures`; forwarded on merge-dispatched paths including fast-forwardable rebase; emits `warning: ignoring --verify-signatures for rebase` when running a real rebase. | `libra pull --verify-signatures origin main` |
| `--no-verify-signatures` | Skip signature verification on merged commits, overriding `--verify-signatures` and `merge.verifySignatures`. | `libra pull --no-verify-signatures origin main` |
| `--autostash` | Stash tracked changes before integrating and re-apply them when the integration concludes (rebase: even on failure; merge: held across a non-squash conflict until `merge --continue`/`--abort`; conflicted squash: saved directly in `stash list` for `stash pop` after resolution and commit), so `pull` works on a dirty tree. Untracked/ignored files are left in place. | `libra pull --autostash` |
| `--no-progress` | Suppress the fetch progress meter (the "Receiving objects" spinner), matching `git pull --no-progress`. | `libra pull --no-progress` |
| `--notes` | Forward to the fetch: also import the file-dependency graph (`refs/notes/deps`, lore.md 3.2) from a **local Libra** upstream. Default OFF (Git parity); a network/plain-Git upstream warns and imports nothing (deferred, D17). See `libra fetch --notes`. | `libra pull --notes` |
| `--depth <n>` | Limit the fetch phase to a shallow history of `n` commits per tip. Conflicts with `--rebase`. Local Libra upstreams fail closed with `LBR-REPO-002` because they cannot advertise shallow boundaries (accepted end state, decision D20). | `libra pull --depth 1` |
| `-r`, `--rebase[=<mode>]` | After fetching, rebase the current branch onto the upstream tip instead of merging. Accepts Git booleans (`--rebase=` means `false`), `interactive`/`i` (runs an interactive rebase using `GIT_SEQUENCE_EDITOR`/`sequence.editor`/`GIT_EDITOR`/`core.editor`/`VISUAL`/`EDITOR`, skipping the editor when fast-forwardable), and short `-r<value>`. `merges`/`m` is refused (`LBR-UNSUPPORTED-001`); invalid values (including `preserve`/`p`) are refused (`LBR-CLI-002`). | `libra pull --rebase=interactive origin main` / `libra pull -rtrue . side` |
| `--no-rebase` | Merge instead of rebasing, countermanding an earlier `--rebase`/`-r` and overriding `pull.rebase` for this invocation. | `libra pull --no-rebase` |
| `--allow-unrelated-histories` | Allow merging histories that have no common ancestor (Git parity), forwarded to the merge phase. Without it, pulling unrelated histories is refused with a hint pointing at this flag. | `libra pull --allow-unrelated-histories origin main` |
| `-v, --verbose` | Be more verbose; combines with `-q`/`--quiet` in command-line order like Git (including bundles like `-qv`/`-vq` and root `-q`). Verbose output currently matches default output (unlike Git, `= [up to date]` lines are not printed). | `libra pull -v origin main` |
| `-q, --quiet` | Suppress all progress, fetch report, and merge/rebase summary output; combines with `-v`/`--verbose` in command-line order. | `libra pull --quiet` |
| `--json` | Emit structured JSON envelope to stdout (global flag); suppresses interactive editor stdout/stderr so JSON streams remain clean. | `libra pull --json` |
| `--machine` | Compact single-line JSON; suppresses progress and interactive editor stdio (global flag). | `libra pull --machine` |

## Repository hooks

The integration phase uses the same `.libra/hooks` lifecycle as its selected
operation. Merge mode runs the merge hooks, including message hooks for an
automatic merge commit. Rebase mode runs blocking `pre-rebase <upstream>`
after fetch but before local history moves, then advisory `post-rewrite rebase`
after a successful rewrite. Pull has no dedicated `--no-verify`; set
`LIBRA_NO_HOOKS=1` only after reviewing the policy impact. Quiet, JSON, and
machine output suppress nested hook stdout/stderr. See
[Repository hooks](repository-hooks.md).

## Examples

```bash
libra pull
libra pull origin main
libra pull --ff-only
libra pull --no-ff
libra pull --depth 1
libra pull --rebase origin main
```

## Human Output

Default human mode splits output channels like Git: fetch progress, the fetch report and the rebase completion line go to stderr, while the merge summary (and rebase already-up-to-date / fast-forward summary) goes to stdout. An initial pull into an unborn branch prints no merge summary and writes nothing to stdout.

Fast-forward:

```text
# stderr:
From git@github.com:user/repo.git
   abc1234..def5678  origin/main

# stdout:
Updating abc1234..def5678
Fast-forward
 3 files changed
```

Clean three-way merge:

```text
# stderr:
From git@github.com:user/repo.git
   abc1234..def5678  origin/main

# stdout:
Updating abc1234..def5678
Merge made by the 'three-way' strategy.
 2 files changed
```

Already up to date:

```text
# stderr:
From git@github.com:user/repo.git

# stdout:
Already up to date.
```

Initial pull into an unborn branch:

```text
# stderr:
From ../parent

# stdout:
(empty — writes nothing to stdout)
```

No tracking information (stderr):

```text
There is no tracking information for the current branch.
Please specify which branch you want to merge with.
See git-pull(1) for details.

    libra pull <remote> <branch>

If you wish to set tracking information for this branch you can do so with:

    libra branch --set-upstream-to=origin/<branch> main
```

Rebase:

```text
# stderr:
From git@github.com:user/repo.git
   abc1234..def5678  origin/main
Successfully rebased 2 commits onto 'origin/main' (1111111..2222222).

# stdout:
(empty)
```

`--quiet` suppresses all progress, fetch report, and merge/rebase summary output (it does not silence a user-configured interactive sequence editor).

## Structured Output

`--json` writes one success envelope to stdout. `--machine` writes the same schema as one compact JSON line. Success leaves stderr clean.

```json
{
  "ok": true,
  "command": "pull",
  "data": {
    "branch": "main",
    "upstream": "origin/main",
    "fetch": {
      "remote": "origin",
      "url": "git@github.com:user/repo.git",
      "refs_updated": [
        {
          "remote_ref": "refs/remotes/origin/main",
          "old_oid": "abc1234...",
          "new_oid": "def5678..."
        }
      ],
      "objects_fetched": 12,
      "bytes_received": 2048
    },
    "merge": {
      "strategy": "three-way",
      "old_commit": "abc1234...",
      "commit": "def5678...",
      "files_changed": 2,
      "up_to_date": false,
      "parents": ["abc1234...", "fedcba9..."]
    }
  }
}
```

Rebase output omits `merge` and includes `rebase`:

```json
{
  "ok": true,
  "command": "pull",
  "data": {
    "branch": "main",
    "upstream": "origin/main",
    "fetch": {
      "remote": "origin",
      "url": "git@github.com:user/repo.git",
      "refs_updated": [],
      "objects_fetched": 0,
      "bytes_received": 0
    },
    "rebase": {
      "status": "completed",
      "old_commit": "1111111...",
      "commit": "2222222...",
      "replay_count": 2,
      "up_to_date": false
    }
  }
}
```

### Schema Notes

- `branch` is the current local branch being updated, or `null` when pulling on a detached `HEAD`.
- `upstream` is the remote tracking branch name, such as `"origin/main"`, or `"<repository>/HEAD"` when pulling an anonymous repository without a refspec.
- `fetch.refs_updated` lists remote refs that changed during fetch.
- Exactly one of `merge` or `rebase` is present, depending on the effective integration mode selected by CLI flags and `pull.rebase`/`branch.<name>.rebase` defaults. Therefore a configured `pull.rebase=true` can produce the `rebase` object even when the command did not include `--rebase`, while a fast-forwardable, already-up-to-date, or unborn-branch `--rebase` pull dispatches through fast-forward merge and emits the `merge` object (omitting `rebase`, with `old_commit: null` on an unborn branch).
- `merge.old_commit` is the pre-merge `HEAD`; it is `null` on the first pull into an empty local branch.
- `merge.strategy` is `"fast-forward"`, `"three-way"`, or `"already-up-to-date"`.
- `merge.commit` is the new HEAD commit after merge; it is `null` when up to date.
- `merge.parents` appears for successful three-way merge commits.
- `merge.files_changed` is the number of paths changed by the merge result.
- `rebase.status` is `"completed"`, `"fast-forwarded"`, `"already-up-to-date"`, or `"no-commits"`.
- `rebase.replay_count` is the number of local commits replayed onto the upstream tip.
- `rebase.up_to_date` is `true` when the rebase did not move `HEAD`.

## Parameter Comparison: Libra vs Git vs jj

| Parameter | Libra | Git | jj |
|-----------|-------|-----|----|
| Basic pull | `libra pull` | `git pull` | N/A (jj uses `jj git fetch` + working copy) |
| Pull from specific remote | `libra pull origin main` | `git pull origin main` | N/A |
| Fast-forward integration | Supported | Supported | N/A |
| Fast-forward-only pull | `libra pull --ff-only` | `git pull --ff-only` | N/A |
| Three-way integration | Supported through merge engine | Supported | N/A |
| Rebase on pull | `libra pull --rebase[=<mode>]` (`true`/`false`/Git booleans, `interactive`/`i`, short `-r<value>`; explicit `<repo> <refspec>` rebases onto the fetched ref; fast-forwardable/up-to-date/unborn dispatches to fast-forward merge; `merges`/`m` refused) | `git pull --rebase[=<mode>]` | N/A |
| Rebase vs ff flag precedence | `--ff`/`--no-ff`/`--ff-only` last-one-wins; `--ff-only` overrides `--rebase` in either order; `--rebase` overrides `--ff`/`--no-ff` | Same | N/A |
| Rebase config defaults | `branch.<name>.rebase` overrides `pull.rebase` when no CLI `--rebase`/`--no-rebase` flag is present (`interactive`/`i` supported, `merges`/`m` refused; case-sensitive); CLI `--rebase`/`--no-rebase` relaxes `pull.ff=only` | Same | N/A |
| Force merge commit | `libra pull --no-ff` | `git pull --no-ff` | N/A |
| Fast-forward config defaults | `pull.ff=true|false|only` when no CLI fast-forward flag is present | Same | N/A |
| Merge shortlog | `libra pull --log[=<n>]` / `--no-log`, `merge.log` (ignored in rebase mode) | Same | N/A |
| Signature verification | `libra pull --verify-signatures` / `--no-verify-signatures`, `merge.verifySignatures` (vault key only; warns on rebase) | `git pull --verify-signatures` (GPG keyring & trust levels) | N/A |
| Verbosity | `-v`/`--verbose` and `-q`/`--quiet` combine in command-line order | Same | N/A |
| Detached HEAD pull | Merge mode with explicit target works (HEAD stays detached, JSON `branch: null`); bare/configured-remote prints Git advisory; `--rebase` refused | Same (Git also supports `--rebase` on detached HEAD) | N/A |
| Shallow pull | `libra pull --depth 1` | `git pull --depth 1` | N/A; requires a Git shallow-capable upstream, local Libra upstreams fail closed |
| Squash | `libra pull --squash` | `git pull --squash` | N/A |
| No-commit | `libra pull --no-commit` (finalize with `libra merge --continue`) | `git pull --no-commit` | N/A |
| Force-commit override | `libra pull --commit` (last-one-wins with `--no-commit`) | `git pull --commit` | N/A |
| Autostash | `libra pull --autostash` | `git pull --autostash` | N/A |
| Suppress progress | `libra pull --no-progress` | `git pull --no-progress` | N/A |
| Structured output | `--json` / `--machine` | No | No |
| Phase diagnostics | `phase` detail in error JSON | No | No |

## Error Handling

When `protocol.version=0` explicitly selects legacy discovery but the server replies with a protocol v2 advertisement, `pull` reports `LBR-NET-002` with the protocol compatibility hint, consistent with `fetch`, `clone`, and `ls-remote`. It does not send a subsequent upload-pack request.

Every `PullError` variant maps to an explicit `StableErrorCode`. Fetch, merge, and rebase sub-errors are forwarded with a `phase` detail for diagnostics.

| Scenario | Error Code | Exit | Hint |
|----------|-----------|------|------|
| Detached HEAD without explicit target (`libra pull` / `libra pull <configured-remote>`) | `LBR-REPO-003` | 128 | Unprefixed Git-style advisory block starting with `You are not currently on a branch.` (Git exits 1) |
| Detached HEAD with `--rebase` and explicit target | `LBR-UNSUPPORTED-001` | 128 | "check out a branch first, or pull without --rebase" |
| Unborn branch with requested rebase and staged index entries (pre-fetch) | `LBR-REPO-003` | 128 | `fatal: Updating an unborn branch with changes added to the index.` |
| Invalid `--rebase=<value>` / `-r<value>` (including `preserve`/`p`; pre-fetch; no extra superseded line) | `LBR-CLI-002` | 129 | — |
| Unsupported `--rebase=merges` / `--rebase=m` (pre-fetch) | `LBR-UNSUPPORTED-001` | 128 | "use --rebase for a linear replay, or --no-rebase to merge" |
| Invalid `--log=<value>` (pre-fetch; Git rejects post-fetch) | `LBR-CLI-002` | 129 | — |
| No tracking info for branch | `LBR-REPO-003` | 128 | Git-style advisory block with `libra pull <remote> <branch>` and `libra branch --set-upstream-to=...` |
| Remote not found | `LBR-CLI-003` | 129 | "use 'libra remote -v' to see configured remotes" |
| Invalid `pull.rebase`, `branch.<name>.rebase`, or `pull.ff` config value | `LBR-CLI-002` | 129 | "libra config <key> <value>" |
| Unsupported `pull.rebase=merges\|m` mode (case-sensitive) | `LBR-CLI-002` | 129 | Use boolean rebase, `interactive`/`i`, or an explicit supported pull flag |
| Invalid `merge.log` or `merge.verifySignatures` config value (validated pre-merge even when overridden by `--no-log`/`--no-verify-signatures`, matching Git) | `LBR-CLI-002` | 129 | — |
| Merge: unsigned tip commit or bad signature under `--verify-signatures` / `merge.verifySignatures=true` (`phase: "merge"`; vault key only) | `LBR-REPO-003` | 128 | — |
| Invalid `merge.renames` / `merge.renameLimit` / `merge.directoryRenames` / `merge.renormalize` (inherited from `libra merge`) | `LBR-REPO-003` | 128 | Set the named merge key to a supported value or remove it |
| Fetch: network unreachable / timeout | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| Fetch: packet-read connection reset / non-protocol IO failure | `LBR-NET-001` | 128 | "check network connectivity and retry" |
| Fetch: authentication failed | `LBR-AUTH-001` | 128 | "check SSH key or HTTP credentials" |
| Fetch: SSH public-key rejection during discovery | `LBR-AUTH-002` | 128 | Check the selected key, SSH agent and repository access; see the [SSH setup guide](https://libra.tools/en/docs/getting-started/ssh) |
| Fetch: pkt-line discovery / transfer setup error | `LBR-NET-002` | 128 | "check that the remote serves Git data and that a proxy has not altered the response" |
| Fetch: pkt-line truncation / sideband / checksum / pack protocol error | `LBR-NET-002` | 128 | No additional hint, except for an incomplete pack: "the connection dropped mid-transfer — retry the pull" |
| Merge: non-squash conflicts, dirty worktree, or untracked overwrite | `LBR-CONFLICT-002` | 128 | "resolve conflicts, then run 'libra merge --continue'" |
| Merge: unresolved index without merge state, or a new squash conflict | `LBR-CONFLICT-002` | 128 | "resolve conflicts, stage the resolved paths with 'libra add', then run 'libra commit'" |
| Merge: non-fast-forward rejected by `--ff-only` | `LBR-CONFLICT-002` | 128 | "run 'libra pull' without --ff-only to allow a merge commit" |
| Merge or rebase would have to arbitrate a `160000` gitlink (submodule) | `LBR-UNSUPPORTED-001` | 128 | Resolve the submodule pointer outside Libra, or drop the gitlink entry — refused before the autostash and before any index/worktree write (see `docs/commands/merge.md`) |
| Merge: recursive virtual ancestor would nest deeper than 20 levels or fold more than 32 bases at one level | `LBR-UNSUPPORTED-001` | 128 | Merge the branches' common ancestors together first, or pull with `--rebase` (see `docs/commands/merge.md`) |
| Rebase: conflict during replay | `LBR-CONFLICT-001` | 128 | "resolve conflicts, stage them, then run 'libra rebase --continue'" |
| Rebase requested with tracked local changes (pre-fetch) | `LBR-REPO-003` | 128 | "Please commit or stash them." (Git prints this as a second `error:` line; Libra emits it as `Hint:`) |
| Rebase: dirty worktree | `LBR-REPO-003` | 128 | "commit or stash your changes before rebasing" |
| Merge: invalid target | `LBR-CLI-003` | 129 | "verify the upstream ref and try again" |
| Merge: unrelated histories or invalid merge state | `LBR-REPO-003` | 128 | "inspect branch history and merge state" |
| Merge: repository corruption | `LBR-REPO-002` | 128 | "inspect repository state and object integrity" |
| Merge: read failure | `LBR-IO-001` | 128 | "check repository metadata and permissions" |
| Merge: write failure | `LBR-IO-002` | 128 | "check filesystem permissions and retry" |

### Phase Detail

When a sub-operation fails, the error JSON includes a `phase` key in the details object (`"fetch"`, `"merge"`, or `"rebase"`) so agents can distinguish which stage failed.

## Malformed HTTP(S) discovery responses

During HTTP(S) reference discovery, Libra rejects a zero-byte advertisement and
malformed pkt-line frames, including short or non-hexadecimal headers, frame
lengths below four, and truncated payloads. A valid `0000` flush remains distinct
from an absent response; a valid empty-repository advertisement is supported.
An unsupported object-format capability reports the fixed message
`Unsupported object format capability` without echoing its remote value.

**Local Git sha256 reject (B3-12):** a local-path Git upstream with `objectformat=sha256` is refused in the fetch phase (`LBR-CLI-002`, exit 129) before merge/rebase. Unknown/corrupt → `LBR-REPO-002`; unreadable → `LBR-IO-001`. Network Git sha256 deferred (DEFER-B3-10). Covered by `pull_rejects_sha256_git_source`.
Check that the URL points to a Git smart HTTP service and that a proxy has not
truncated or replaced the response; then retry.

## pkt-line error classification

Detected pkt-line framing errors return `LBR-NET-002` (exit 128), including an
empty HTTP(S) discovery advertisement. Ordinary connection failures, resets and
timeouts return `LBR-NET-001` (exit 128). Verify the Git service and any proxy
response when a protocol error occurs. Discovery framing errors use the hint
`check that the remote serves Git data and that a proxy has not altered the response`.

The fetch phase uses this classification for discovery and object-transfer
setup. A truncated header or payload while reading the fetch stream returns
`LBR-NET-002` with no extra CLI hint; an incomplete pack at a clean frame boundary
retains its byte count and `the connection dropped mid-transfer — retry the pull`
hint. A packet-read connection reset is `LBR-NET-001`. These errors keep
`details.phase = "fetch"` in JSON output.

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

Libra invokes SSH with `BatchMode=yes` for non-interactive, non-TTY, JSON and
machine callers. In a human terminal with an effective `ask` policy
(`ssh.strictHostKeyChecking` unset or `ask`), a first connection to an unknown
SSH host shows a Git-compatible fingerprint confirmation prompt; accepting it
writes the host key to your OpenSSH known-hosts destination and the original
command continues, while rejecting, EOF or a changed host key fails closed.
Libra never prompts for a private-key passphrase - load or unlock an encrypted
key in `ssh-agent` before retrying. For host trust, verify the fingerprint
through a trusted provider console or another trusted channel before manually
updating `~/.ssh/known_hosts`, or make a separate interactive SSH connection and
compare the displayed fingerprint. For example, `ssh -T git@github.com` uses
GitHub; use the actual repository SSH user, host and port. Do not accept a
fingerprint that has not been verified.

For the strict discovery-only public-key rejection above, the fixed hint asks you
to check `libra config list --ssh-keys`, your SSH agent and repository access, and
links the [SSH setup guide](https://libra.tools/en/docs/getting-started/ssh).
The config command must be run inside an existing Libra repository.

For at least 30 days after v0.24.1 is released and through at least the next
patch release, whichever is later, automation should accept both `LBR-AUTH-002`
and the legacy `LBR-NET-002` for this SSH discovery failure.

`ssh.strictHostKeyChecking` retains its existing `ask`, `yes`, `accept-new` and
`no` values. `ask` leaves that SSH option to the user's SSH configuration;
`BatchMode=yes` still prevents interactive decisions. Explicit values are
forwarded to SSH. Choose a host-trust policy appropriate to your repository.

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

Historical note (#477): a configured local upstream (`branch.<name>.remote=.`) was originally refused fail-closed and is now supported directly (`issues/480 HP-16`).


> `clone --separate-git-dir` pointer layout: when `<worktree>/.libra` is a `gitdir:`
> pointer file, this command is refused with `LBR-UNSUPPORTED-001` before any index,
> `HEAD` or ref write. Only `status`, `log`, `cat-file`, the no-argument `branch`
> listing, `alternates list`, `clone`, `upgrade`, `login`, `whoami`, `logout` and
> `completions` run in that layout.

initial pull into an unborn branch records initial pull.

merge and pull ff-only print git's diverging advice unless `advice.diverging=false` is configured (via config or `-c advice.diverging=false`), which suppresses the diverging advice block while preserving `fatal: Not possible to fast-forward, aborting.` (exit 128). The merge phase also inherits overlap-only dirty-worktree checks and Git-exact staged/overlap refusal messages (`Merge with strategy <strategy> failed.`, empty stdout, no `--continue`/`--abort` hints).

Integration precedence: `--ff-only` wins over `--rebase`; `--rebase` wins over `--ff`/`--no-ff`; configured `pull.ff=only` wins over configured `pull.rebase`; configured `pull.rebase=true` wins over CLI `--ff`/`--no-ff`; configured `pull.rebase=false` lets the ff flags decide.

With an explicit repository and refspec, `pull --rebase . <branch>` rebases onto that local branch without requiring `branch.<name>.remote`/`merge`; `--ff`/`--no-ff` do not disable the rebase, while `--ff-only` still rejects divergent history.

A pull conflict exits **1**. A fast-forward dirty/untracked refusal exits **1**; the three-way equivalent exits **2**. The stable code remains `LBR-CONFLICT-002`.

## Wave AD Notes (`MP2-12`)

- `libra pull --verify-signatures` distinguishes `UntrustedMergeSignature` from `BadMergeSignature` consistently with `libra merge --verify-signatures` (`MP2-12` / `#1004`).
## Wave AE Notes (`CFP-24`, `MP2-08`)

- Supports destination-less tag refspec DWIM (`libra pull origin v1.0`) and inherits `merge.ff` when `pull.ff` is unset (`DEFER-I997-01`).
## Wave AF Notes (`MP2-01` — closes `#532` & `MP2` 21/21)

- **Signature verification (`pull.verifySignatures`)**: reads `pull.verifySignatures` before falling back to `merge.verifySignatures`, with last-wins `--verify-signatures` / `--no-verify-signatures` overrides.
- **Rebase & autostash parity (`DEFER-PL-04/05/06/12`)**: allows `--depth` with `--rebase`, supports `--rebase=merges` / `m` and `pull.rebase=merges`, supports detached-HEAD `pull --rebase` (including `--abort`), adds `--no-autostash`, and honors `pull.autostash` / `rebase.autostash` via held `rebase-aux.json` autostash.
- **Target resolution, unborn/unmerged & reporting (`DEFER-PL-02/03/07/08/09/10`)**: `pull <configured-remote>` without a refspec honors `remote.<name>.fetch` and emits Git tracking guidance when untracked; unborn non-rebase merges preserve non-overlapping staged entries; unmerged index refuses with exit `1`; records pull reflog entries; emits `-v` `= [up to date]` lines and aligned `FETCH_HEAD` / rebase summaries; and refuses unconfigured divergent branches with exit `128` guidance.
