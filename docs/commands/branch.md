# `libra branch`

Create, delete, rename, inspect, or list branches.

**Alias:** `br`

## Synopsis

```
libra branch [<new_branch>] [<commit_hash>]
libra branch [--create-reflog] -f <name> [<start-point>]
libra branch [-t | --track[=direct|inherit] | --no-track] <new_branch> [<start-point>]
libra branch -l [-r | -a] [--contains <commit>] [--no-contains <commit>] [--points-at <object>] [--merged [<commit>]]... [--no-merged [<commit>]]... [--forked <pattern>]... [--sort <key>]... [--no-sort] [-i | --ignore-case] [--format <format>] [--omit-empty] [--column[=<mode>]] [-v | --verbose] [--abbrev[=<n>] | --no-abbrev] [<pattern>...]
libra branch -d <name>
libra branch -D <name>
libra branch -r (-d | -D) <remote>/<branch>
libra branch (-m | -M) [<old>] <new>
libra branch --git-compat -m [<old>] <new>
libra branch -m -f [<old>] <new>
libra branch (-c | -C) [<old>] <new>
libra branch -c -f [<old>] <new>
libra branch -u <upstream> [<branch>]
libra branch --unset-upstream [<branch>]
libra branch --edit-description [<branch>]
libra branch --show-current
```

## Description

`libra branch` manages local and remote-tracking branch references stored in the SQLite database. Without arguments it lists local branches in refname order (the current branch is marked with `*` and branches checked out in another linked worktree are marked with `+ `, without moving them to the top). `-v` / `-vv` pad the name column to the longest displayed name, including a detached first line `* (HEAD detached at <target>)` (or `* (HEAD detached from <target>)` after moving HEAD while detached, preserving the user-supplied tag/ref target recorded by `checkout`/`switch` or falling back to `<abbrev7>` for raw OIDs). `-a` prefixes remote-tracking names as `remotes/<remote>/<branch>`; `-r` omits that `remotes/` prefix. A cached remote HEAD prints as `remotes/<remote>/HEAD -> <remote>/<branch>` on `-a` and `<remote>/HEAD -> <remote>/<branch>` on `-r` (JSON keeps the full `refs/remotes/<remote>/HEAD` name). When given a positional `<new_branch>` argument it creates a new branch pointing at HEAD (or at `<commit_hash>` when provided); creating a branch whose name collides with an existing parent or child ref in Git's hierarchical namespace (D/F conflict, such as `o` vs `o/p`) fails with exit 128 naming the conflicting `'refs/heads/<conflicting>' exists`.

Deletion comes in two flavours: `-d` performs a safe delete that checks whether the branch has been fully merged into the current branch before removing it, while `-D` force-deletes regardless of merge status. Both refuse to delete the branch you are currently on, and both resolve `@{upstream}`/`@{u}`/`@{push}`/`@{-N}` shorthands when they point to a local branch (refusing remote-tracking targets without touching same-named local lookalike branches). Combine `-r` with `-d` or `-D` (`libra branch -r -d <remote>/<branch>` / `-r -D <remote>/<branch>`) to delete a remote-tracking branch and its reflog atomically (resolving `@{upstream}`/`@{u}`/`@{push}` only when they point to a `refs/remotes/...` ref, and rejecting local upstreams and `@{-N}` without modifying any ref; no merged check is performed, matching Git; any same-named local branch, `branch.<name>.*` config, and branch metadata are left untouched). Full `refs/remotes/...` names and missing remote-tracking branches fail with exit 1 and `remote-tracking branch '<name>' not found` with zero side effects.

`branch -f <name> [<start-point>]` creates a new branch or resets an existing one (and interprets case-insensitive `@{upstream}` / `@{u}` / `<branch>@{upstream}` / `<branch>@{u}` and `@{push}` / `<branch>@{push}` when the configured upstream or push destination resolves to a local branch — including explicit `<branch>@{upstream}` / `<branch>@{push}` on detached HEAD, while implicit `@{upstream}` / `@{u}` / `@{push}` on detached HEAD fails closed with `HEAD does not point to a branch` and remote-tracking refs fail closed without modifying any ref). Bare `branch -f` or `branch --list -f` lists branches (matching Git). An existing branch cannot be reset while it is checked out in this or another worktree. Protect and archive metadata also block `-f` with `LBR-POLICY-001`; `--force` does not override those policies. Switch the worktree to another branch or explicitly lift the policy before retrying. A reset reports `Reset branch` (or `data.action = "reset"` with `--json`) and records the old and new tips in the branch reflog.

Force rename (`libra branch -M [<old>] <new>` or `libra branch -m -f [<old>] <new>`) atomically overwrites an existing non-locked destination branch (or renames a non-locked branch onto a missing `main`), moving `HEAD` when renaming the current branch and refusing before any write if either the source or an overwritten destination is checked out in another worktree. Force rename keeps existing main and AI-managed branches protected. For forced deletion, use `-D`.

Default `main` rename protection remains unchanged; for explicit Git compatibility, branch --git-compat renames only the current main branch to a valid, non-reserved, non-existent target inside a single write transaction (migrating HEAD, branch metadata, config, and reflog atomically, and rolling back on pre-commit failure).
branch --git-compat refuses reserved names, other worktrees, and forced renames (as well as non-`main`/detached sources, existing destinations, concurrent pre-transaction destination creation, `-d`/`-D`, and `-c`/`-C`).

With an explicit --list, one positional value is an exact branch selector. --abbrev, --abbrev=<n>, --no-abbrev, and core.abbrev change only the human -v/-vv object ID width, and the CLI value wins over core.abbrev. JSON and machine output keep the full object ID. An invalid or unreadable value fails closed before stdout.

The `--contains` and `--no-contains` filters (aliased as `--with` and `--without`) let you narrow the branch list to those whose history does or does not include a particular commit, defaulting to HEAD when the commit argument is omitted. `--points-at <object>` lists branches whose tip is exactly the resolved commit; annotated tag names and full `refs/tags/...` names are peeled recursively to their target commit. `--merged [<commit>]` / `--no-merged [<commit>]` list branches already merged (or not yet merged) into the commit — i.e. whose tip is (or is not) reachable from it, defaulting to HEAD; both flags are repeatable (repeated `--merged` takes the union of branches merged into any target, while repeated `--no-merged` excludes branches merged into any target); this is the inverse of `--contains`. `--forked <pattern>` (repeatable, union semantics, implies `--list`) lists local branches whose configured upstream matches a literal branch name or wildcard pattern (combinable with positional `<pattern>`, `--no-merged`, and `--format`; unknown literal branch names fail with exit 128 and `not a valid branch or pattern`). `--sort <key>` (repeatable) orders the list by `refname`, `version:refname` (`v:refname`), `committerdate` / `creatordate` / `authordate`, `objecttype`, `objectsize`, `objectname`, or `ahead-behind:<committish>`, with a leading `-` reversing that key. Later `--sort` keys have higher priority, earlier keys break ties, and the final fallback is always ascending `refname` (even when a primary key is reversed with `-`). Unless `--no-sort` is passed, the Git-compatible `branch.sort` config default acts as the lowest-priority tie-break key (strict local → global → system cascade; an invalid value fails closed with `LBR-CLI-002` and an unreadable local/global scope with `LBR-IO-001`, before any listing output — except a future-schema global store, newer than this binary, which is skipped with a one-time warning; see `LBR-CONFIG-001`). Passing `--no-sort` clears both prior CLI `--sort` keys and configured `branch.sort`; subsequent `--sort` keys apply fresh without re-enabling `branch.sort`. Unlike the flag, the config default neither implies `--list` nor suppresses the unborn-HEAD line, matching Git. Documented narrowing: Git stacks repeated `branch.sort` values into a multi-key sort; Libra applies only the last value of the winning scope. `-i` / `--ignore-case` makes list sorting and pattern matching case-insensitive.

Branch **query** forms (bare list, `-l`/`-r`/`-a`, `--show-current`, `-v`, list filters such as `--contains`/`--merged`/`--sort`/`--format`/`--column`, and an already-configured idempotent `-u`) do **not** write an Operation v2 entry — they no longer appear in `libra op log`. Mutating forms (create, delete, rename, copy, non-idempotent `-u`, `--unset-upstream`, `--edit-description`, `branch reset`, …) still record one operation each.

## Options

| Flag | Long | Value | Description |
|------|------|-------|-------------|
| | `<new_branch>` | positional | Create a new branch pointing at HEAD or `<commit_hash>`, or act as the first wildcard pattern when listing (`-l` / `--list`) |
| | `<commit_hash>` | positional (requires `new_branch`) | Base commit for the new branch, or second wildcard pattern when listing |
| | `<pattern>...` | positional (with `-l`/`--list`) | Additional Git-style wildcard patterns (union semantics) to filter listed branches; matches local names (`feat/*`), remote-tracking short names (`origin/*`), and remote HEAD symrefs (`origin/HEAD`) |
| `-l` | `--list` | `[<pattern>...]` | List branches (default when no action is specified), optionally filtered by one or more positional wildcard patterns |
| `-D` | `--delete-force` | `<name>` | Force-delete a branch, even if not fully merged |
| `-d` | `--delete` | `<name>` | Safe-delete a branch (must be fully merged) |
| `-u` | `--set-upstream-to` | `<upstream> [<branch>]` | Set upstream tracking for the current branch, or for `<branch>` when given (`<branch>` also accepts `@{-N}` and `@{-N}@{upstream}` / `@{upstream}` when they resolve to a local branch). Accepts a remote-tracking ref (`<remote>/<branch>` or `refs/remotes/<remote>/<branch>`), a bare remote name with a cached HEAD, a local branch (`<branch>` or `refs/heads/<branch>`), or `@{push}` / `<branch>@{push}` (case-insensitive, including default `push.default=simple` via `remote.<r>.fetch` tracking mapping and explicit `<branch>@{push}` on detached HEAD; implicit `@{push}` on detached HEAD fails with `HEAD does not point to a branch`) resolving to a tracking or local branch, writing `branch.<name>.remote=.` and `branch.<name>.merge=refs/heads/<upstream>` for local branches. Setting a branch as its own upstream (by short name or `refs/heads/<branch>`) prints `warning: not setting branch '<name>' as its own upstream` and exits 0 without writing any config. |
| `-t` | `--track[=direct\|inherit]` | | When creating a branch, set up tracking from the start-point (`direct`, default) or copy the start-point branch's upstream (`inherit`). Config/DB errors while resolving the start-point or inherited upstream fail closed before creating anything. A commit hash start-point is refused (`LBR-CLI-003`, exit 129; Git uses 128 — intentional, ADR-HF-02) and creates nothing. Combined with `-d` / `-m` / `--list`, or used alone, `--track` is ignored. |
| | `--no-track` | | When creating a branch, do not write tracking configuration. |
| | `--unset-upstream` | `[branch]` | Remove upstream tracking (`branch.<name>.remote` and `branch.<name>.merge`) for the current branch or the named branch (accepts `@{-N}` and `@{-N}@{upstream}` / `@{upstream}` when they resolve to a local branch); fails with exit 128 and `fatal: branch '<name>' has no upstream information` (`LBR-REPO-003`) if neither key is configured |
| | `--edit-description` | `[branch]` | Edit the branch's description (`branch.<name>.description`) in the configured editor; an empty/comment-only buffer unsets it. Defaults to the current branch. |
| | `--show-current` | | Print the current branch name (including an unborn branch); prints nothing and exits 0 when `HEAD` is detached (JSON still includes `detached: true`) |
| `-m` | `--move` | `[<old>] <new>` | Rename a branch; with one argument renames the current branch, with zero arguments exits 128 with `fatal: branch name required`, and with more than two arguments exits 128 with `too many arguments for a rename operation`. Checks for hierarchical ref namespace (D/F) collisions against other branches — exiting 128 and naming the colliding ref (e.g. `'refs/heads/o/p' exists`) while excluding the source branch itself so renames like `branch -m m m/m` succeed. Migrates the source branch's reflog (appending `Branch: renamed refs/heads/<old> to refs/heads/<new>`), branch metadata, and non-encrypted `branch.<old>.*` configuration atomically (rolling back all state if reflog migration fails). Combine with `-f`/`--force` for force rename. |
| `-M` | `--move-force` | `[<old>] <new>` | Force-rename a branch (equivalent to `-m -f`), overwriting an existing non-locked destination or renaming onto missing `main`; refuses existing `main`, AI-managed branches, and worktree-occupied source or destination branches. Zero or >2 arguments exit 128 (`branch name required` / `too many arguments for a rename operation`). |
| | `--git-compat` | | Explicit opt-in for `branch -m`: branch --git-compat renames only the current main branch to a new valid non-reserved destination atomically (preserving OID, updating HEAD, migrating metadata/config/reflog); default `main` protection is unchanged, and combining with `-M`/`-f`/`-d`/`-c` or AI branches is refused. |
| `-c` | `--copy` | `<old> <new>` or `<new>` | Copy a branch atomically — including its reflog (appending `Branch: copied refs/heads/<old> to refs/heads/<new>`), branch metadata, and all non-encrypted `branch.<old>.*` config entries (preserving order and multi-value duplicates) — while keeping the source intact. Zero arguments exit 128 with `fatal: branch name required`, and more than two arguments exit 128 with `too many arguments for a copy operation`. Copying a branch onto itself (`libra branch -c <name> <name>` or `libra branch -c <name>` while checked out on `<name>`) succeeds without modifying the ref, config, or metadata and appends `Branch: copied refs/heads/<name> to refs/heads/<name>` to its reflog. Combine with `-f`/`--force` (`branch -c -f` / `--copy --force`, equivalent to `-C`) to overwrite an existing destination. Fails if a distinct destination already exists (without `-f`) or collides with an existing parent/child ref in Git's hierarchical namespace (D/F conflict, exit 128 naming `'refs/heads/<conflicting>' exists`), rolling back all changes on failure. |
| `-f` | `--force` | `[<name> [<start-point>]]` | Create or reset an existing branch (interpreting `@{upstream}` / `@{push}` when configured to a local branch), combine with `-m`/`--move` to force-rename or `-c`/`--copy` to force-copy (`-c -f` is equivalent to `-C`), or list branches when given alone or with `--list`; without it an existing name is refused with `fatal: a branch named '<name>' already exists` |
| | `--create-reflog` | | Accepted for parity: `branch <name>` and `branch -f` already record branch reflog entries by default, so this selects the existing default |
| | `--no-sort` | | Clear all prior command-line `--sort` keys **and** the configured `branch.sort`, falling back to refname order; subsequent `--sort` keys apply cleanly without re-enabling `branch.sort` |
| `-C` | `--copy-force` | `<old> <new>` or `<new>` | Like `-c`, but overwrite the destination if it exists; still rejects D/F ref-namespace collisions with exit 128 naming `'refs/heads/<conflicting>' exists` |
| `-r` | `--remotes` | | Show remote-tracking branches only, or combine with `-d` / `-D` to delete a remote-tracking branch (`<remote>/<branch>`) and its reflog atomically (full `refs/remotes/...` names are rejected with exit 1) |
| `-a` | `--all` | | Show local and remote-tracking branches |
| | `--contains` | `[commit]` (default HEAD) | Only list branches containing the commit. Alias: `--with` |
| | `--no-contains` | `[commit]` (default HEAD) | Only list branches not containing the commit. Alias: `--without` |
| | `--points-at` | `<object>` | Only list branches whose tip points at the resolved commit; annotated tags are peeled |
| | `--merged` | `[commit]` (default HEAD) | Only list branches already merged into at least one of the specified commits (repeatable; union semantics; tip reachable from any target) |
| | `--no-merged` | `[commit]` (default HEAD) | Only list branches not yet merged into any of the specified commits (repeatable; excludes branches reachable from any target) |
| | `--forked` | `<pattern>` | Only list local branches whose configured upstream matches `<pattern>` (literal branch name or wildcard pattern). Repeatable (union semantics); implies `--list`; combines with positional `<pattern>`, `--no-merged`, and `--format`. Unknown literal branch names fail with exit 128 (`not a valid branch or pattern`) |
| | `--sort` | `<key>` | Repeatable sort key: `refname`, `version:refname` (`v:refname`), `committerdate`/`creatordate`/`authordate`, `objecttype`, `type` (tag-header target type), `objectsize`, `objectname`, or `ahead-behind:<committish>` (orders by `(ahead, behind)` relative to `<committish>`); a leading `-` reverses that key (use `--sort=-committerdate`). Later `--sort` keys have higher priority, earlier keys break ties, and ties finally fall back to ascending `refname`. Missing or empty `<committish>` fails with exit 128 (`failed to find '<rev>'` / `expected format: %(ahead-behind:<committish>)`) |
| `-i` | `--ignore-case` | | Sort branch names and match listing patterns case-insensitively where applicable |
| | `--format` | `<format>` | Render each branch with a for-each-ref format string (e.g. `%(refname:short)`, `%(objectname)`, `%(type)`, `%(HEAD)`, `%(upstream)`, `%(ahead-behind:<committish>)`, `%(contents:lines=N)`, `%(if)`…`%(end)`). Replaces the default `* name` listing (and `-v`/`--column`). When `HEAD` is detached (and not filtered out by `-r`, patterns, or `--forked`), a detached HEAD pseudo-entry is prepended first with `%(HEAD)`=`*` and `%(refname)`/`%(refname:short)`=`(HEAD detached at <target>)` (or `(HEAD detached from <target>)` after moving HEAD while detached, preserving tag/ref targets from `checkout`/`switch` or `<7-hex>` for raw OIDs); it always stays on line 1 even under custom `--sort`. Shares the for-each-ref atom engine, including `%(type)`, `%(ahead-behind:<committish>)`, Git `strtoul_ui` `u32` parsing for `%(contents:lines=N)` (`0..=4294967295`, accepting `+1` and leading whitespace such as `lines= 1`; `0` and values `>= 2^31` emit empty output), independent slicing for multiple distinct `N` values in one format, exact blank-line and no-trailing-LF preservation, nested `%(if)`/`%(align)` blocks, pre-output rejection of invalid `lines=<raw>` (`lines=`, `lines=-1`, `lines=abc`, `lines=4294967296`, trailing whitespace `lines=1 `) with exit 128 and zero stdout even when zero branches match, and pre-output conditional block syntax validation rejecting duplicate `%(then)` / `%(else)` with exit 129 (`LBR-CLI-002`) and zero stdout across matching branches, empty branch lists, and unselected branches |
| | `--omit-empty` | | Implies list mode; suppress lines that evaluate to an empty string when formatting output with `--format` (for example conditional `%(if)` expressions that produce no text for a branch) |
| | `--column[=<mode>]` | `always` / `auto` / `never` | Lay the branch list out in columns instead of one per line (bare `--column` means `always`; `auto` only when stdout is a terminal). Column mode shows plain, uncolored names. Columns follow Git's layout: the slot width is the widest rendered entry plus one padding space (measured in terminal display width, so CJK/combining names align), column count is bounded by `COLUMNS` (default 80) and the list length, and an entry wider than `COLUMNS` degrades to one full name per line without truncation. When column mode is actually enabled, combining it with `-v`/`--verbose` is refused with exit 128 and `options '--column' and '--verbose' cannot be used together`; `--no-column`, `--column=never`, and non-TTY `--column=auto` do not trigger it. |
| | `--no-column` | | Do not lay the branch list out in columns (equivalent to `--column=never`), countermanding an earlier `--column` (last one wins). Branches list one-per-line by default, so on its own this is a no-op. |
| `-v` | `--verbose` | | List each branch with its tip's abbreviated OID, optional `[ahead N]`/`[behind M]` counts when non-zero, and commit subject. Repeat (`-vv`) to also show the upstream-tracking segment `[<upstream>: ahead N, behind M]` (the same counts `status` reports; they are omitted when the remote-tracking ref has not been fetched, or when the counts cannot be computed — the latter with a warning; nothing shown for a branch with no configured upstream). Combining `-v` with an actually enabled `--column` is refused with exit 128; `--no-column`, `--column=never`, and non-TTY `--column=auto` remain valid. |
| | `--abbrev[=<n>]` | `[<n>]` | Set the human `-v`/`-vv` OID display width (bare `--abbrev` = 7; `--abbrev=0` = full OID; `<n>` clamped to full OID width). Overrides `core.abbrev` and an earlier `--no-abbrev`. |
| | `--no-abbrev` | | Display full object IDs in human `-v`/`-vv` output (equivalent to `--abbrev=0`). Overrides `core.abbrev` and an earlier `--abbrev`. |

### Flag examples

```bash
# Create a branch from HEAD
libra branch feature-x

# Create a branch from another branch or commit
libra branch feature-x main
libra branch hotfix abc1234

# Create a branch that tracks its start-point (or copies that branch's upstream)
libra branch --track t1 main
libra branch --track=inherit t3 t1
libra branch --no-track t4 main

# List local branches
libra branch -l

# List all branches (local + remote)
libra branch -l -a

# Remote-tracking list includes the cached remote HEAD symlink
# (e.g. remotes/origin/HEAD -> origin/main on -a; origin/HEAD -> origin/main on -r)
libra branch -a
libra branch -r

# List branches with their tip sha and commit subject
libra branch -v

# List branches containing the latest release tag
libra branch --contains v2.0

# List branches already merged into main (or not yet merged)
libra branch --merged main
libra branch --no-merged main

# Sort branches by name (version-aware), or reversed
libra branch --sort version:refname
libra branch --sort=-refname

# Sort branches by tip commit date (most recent first), breaking ties by -refname
libra branch --sort=-refname --sort=-committerdate

# Sort branches by divergence relative to HEAD
libra branch --format='%(refname:short) %(ahead-behind:HEAD)' --sort=refname --sort=ahead-behind:HEAD

# Render each branch with a for-each-ref format string
libra branch --format='%(refname:short) %(objectname:short)'

# Delete a remote-tracking branch
libra branch -r -d origin/feat

# List branches that do NOT contain HEAD
libra branch --no-contains

# Safe-delete a merged branch
libra branch -d topic

# Force-delete regardless of merge status
libra branch -D experiment

# Rename current branch
libra branch -m new-name

# Rename any branch
libra branch -m old-name new-name

# Copy a branch (keeping the original)
libra branch -c old-name new-name

# Set upstream tracking
libra branch -u origin/main
libra branch -u main alpha              # Point alpha at the local branch main

# Clear upstream tracking for the current branch
libra branch --unset-upstream

# List branches whose tip is exactly HEAD
libra branch --points-at HEAD

# Show current branch name
libra branch --show-current

# JSON output for agents
libra branch --json --show-current
```

## `branch diff` (Libra extension)

`libra branch diff [<BASE>] [<BRANCH>]` shows what `<BRANCH>` changes
relative to `<BASE>` — tip-to-tip (the working tree is never involved),
byte-identical to `libra diff <BASE>..<BRANCH>`. Defaults: `<BRANCH>` = the
current branch; `<BASE>` = its configured upstream (no upstream → an error
with setup hints). `--merge-base` switches to three-dot semantics. Curated
passthrough: `--stat`, `--name-only`, `--name-status`, `--exit-code` and
`-- <path>...`; the full diff surface lives on `libra diff`. `--json` emits
the diff schema. Exit 0 even with differences (use `--exit-code` for 1),
129 usage/unknown side, 128 fatal. Note: `diff` is a reserved verb —
`libra branch -v diff` is refused rather than creating a branch named
`diff` (use `libra switch -c diff` if you really want one).

## `branch reset` (Libra extension)

`libra branch reset <BRANCH> <TARGET>` moves a **local** branch tip to any
commit-ish through the authoritative SQLite transaction (reference update +
a reflog entry for the branch) — the index and working tree are **never
touched**. The currently checked-out branch is refused (use `libra reset`,
which moves HEAD/index/worktree consistently). Protected or archived
branches (`libra metadata set --branch <b> protect|archive true`) refuse
with `LBR-POLICY-001`; this `branch reset` form has no `--force`, and `branch -f` cannot bypass the policy — lift the flag explicitly
(`metadata unset`), reset, then re-protect (auditable). The same policy is
enforced inside `libra update-ref`'s transaction for `refs/heads/*` updates
and deletes, so plumbing is not a bypass. Identical re-runs within the
operation log's 5-second dedup window are refused. `reset` joins `diff` as
a reserved verb (`libra switch -c reset` still creates such a branch).

## Common Commands

```bash
libra branch feature-x                  # Create a branch from HEAD
libra branch feature-x main             # Create a branch from another branch
libra branch -d topic                   # Delete a fully merged branch
libra branch -D topic                   # Force-delete a branch
libra branch --set-upstream-to origin/main
                                        # Set upstream for the current branch
libra branch --json --show-current      # Structured JSON output for agents
```

## Human Output

- List: prints the branch list in refname order with `*` marking the current branch and `+ ` marking branches checked out in another linked worktree; `-v`/`-vv` align the name column to the longest name. When color output is active (`--color` / `--color=always`, or default `auto` on a terminal), standard and `-v`/`-vv` listings honor `color.branch.current` (default `green`), `color.branch.worktree` (default `cyan` `\x1b[36m`), `color.branch.local` (default plain with reset `\x1b[m`), and `color.branch.remote` (default `red`), using Git ANSI color names and `\x1b[m` reset with `-v` padding inside the colored span. (`color.branch`/`color.ui` cascade, `color.branch.upstream`/`plain`, and unborn/detached/`--column` color slots are not yet implemented.)
- Safe delete: `Deleted branch feature (was abc123...)`
- Symbolic branch delete (`-d` / `-D` on a `refs/heads/<name>` symbolic ref): deletes only the symbolic reference and its reflog atomically without touching the target branch, printing `Deleted branch <name> (was <target>).` verbatim (e.g., `Deleted branch dangling-symref (was nowhere).` or `Deleted branch self-reference (was refs/heads/self-reference).`)
- Remote-tracking delete (`-r -d` / `-r -D`): `Deleted remote-tracking branch origin/feat (was abc1234).`
- Rename: `Renamed branch 'old' to 'new'` (renaming a symbolic ref source is refused with exit `128`, `error: refname refs/heads/<old> is a symbolic ref, renaming it is not supported` / `fatal: branch rename failed`, and zero writes; renaming a direct branch onto a broken/dangling symbolic ref destination atomically replaces the destination symref with the direct branch and migrates its reflog without touching the dangling target)
- Copy: `Copied branch 'old' to 'new'`
- Unset upstream: `Branch 'main' no longer tracks an upstream branch`
- Local upstream: `branch 'alpha' set up to track 'main'.`
- Self-upstream: `warning: not setting branch 'main' as its own upstream` (exit 0, no write)
- `--show-current`: prints `<name>\n` for the current (or unborn) branch; prints nothing (empty stdout and stderr, exit 0) when `HEAD` is detached (`--json` preserves `detached: true`)

## Structured Output (JSON examples)

`--json` / `--machine` uses `action` to distinguish operations:

```json
{
  "ok": true,
  "command": "branch",
  "data": {
    "action": "create",
    "name": "feature",
    "commit": "abc123..."
  }
}
```

List action:

```json
{
  "ok": true,
  "command": "branch",
  "data": {
    "action": "list",
    "branches": [
      { "name": "main", "current": true, "commit": "abc1234..." },
      { "name": "feature", "current": false, "commit": "def5678..." }
    ]
  }
}
```

Show-current action:

```json
{
  "ok": true,
  "command": "branch",
  "data": {
    "action": "show-current",
    "name": "main",
    "detached": false,
    "commit": "abc1234..."
  }
}
```

Supported actions:

- `list`: `branches`
- `create`: `name`, `commit`
- `delete`: `name`, `commit`, `force`
- `rename`: `old_name`, `new_name`
- `set-upstream`: `branch`, `upstream`
- `unset-upstream`: `branch`
- `show-current`: `name`, `detached`, `commit`

## Design Rationale

### Why --contains/--no-contains with aliases --with/--without?

The `--contains` and `--no-contains` flags mirror Git for compatibility, but Libra adds shorter `--with` and `--without` aliases. These read more naturally in scripts (`libra branch --with v2.0`) and reduce typing. The flags accept an optional commit argument that defaults to HEAD, which covers the most common case of "which branches include my current work?"

### Why SQLite-backed refs?

Git stores branch references as individual files under `.git/refs/heads/`. This causes problems at scale: monorepos with thousands of branches suffer from filesystem overhead, packed-refs contention, and race conditions during concurrent updates. Libra stores all references in a SQLite database (`libra.db`), which provides:

- **Atomic transactions**: branch create/delete/rename are single-transaction operations with no risk of partial writes or corrupted ref files.
- **Efficient queries**: listing branches, filtering with `--contains`, and upstream lookups are SQL queries rather than directory scans.
- **Concurrency safety**: SQLite's WAL mode handles concurrent reads and serialized writes without external locking.
- **Consistent snapshots**: operations that read multiple refs (like `--contains` filtering) see a consistent view of the ref store.

The trade-off is that refs are not directly inspectable as plain files. Libra compensates with structured JSON output for tooling integration.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Git | Libra | jj |
|---------|-----|-------|----|
| Create branch | `git branch <name>` | `libra branch <name>` | `jj branch create <name>` |
| Create from commit | `git branch <name> <commit>` | `libra branch <name> <commit>` | `jj branch create <name> -r <rev>` |
| List branches | `git branch [-l]` | `libra branch [-l]` | `jj branch list` |
| Delete (safe) | `git branch -d <name>` | `libra branch -d <name>` | `jj branch delete <name>` |
| Delete (force) | `git branch -D <name>` | `libra branch -D <name>` | `jj branch delete <name>` (always force) |
| Rename | `git branch -m <old> <new>` | `libra branch -m <old> <new>` | Not supported |
| Copy | `git branch -c <old> <new>` | `libra branch -c <old> <new>` (`-C` to force) | Not supported |
| Set upstream | `git branch -u <upstream> [<branch>]` | `libra branch -u <upstream> [<branch>]` (local branches write `remote=.`) | N/A (no upstream concept) |
| Unset upstream | `git branch --unset-upstream [branch]` | `libra branch --unset-upstream [branch]` | N/A |
| Show current | `git branch --show-current` | `libra branch --show-current` | `jj log -r @` |
| Remote branches | `git branch -r` | `libra branch -r` | `jj branch list --all` |
| All branches | `git branch -a` | `libra branch -a` | `jj branch list --all` |
| Contains filter | `git branch --contains <commit>` | `libra branch --contains <commit>` | `jj log -r 'branches() & ancestors(<rev>)'` |
| Merged filter | `git branch --merged [<commit>]` / `--no-merged` | `libra branch --merged [<commit>]` / `--no-merged` | `jj log -r 'branches() & ::<rev>'` |
| Points-at filter | `git branch --points-at <object>` | `libra branch --points-at <object>` | N/A |
| Sort list | `git branch --sort <key>` | `libra branch --sort <key>` (repeatable; refname / version:refname / committerdate / creatordate / authordate / objecttype / objectsize / objectname / ahead-behind:\<committish\>) | `jj branch list` (revset order) |
| Custom format | `git branch --format <format>` | `libra branch --format <format>` (for-each-ref atoms incl. `%(ahead-behind:<rev>)` & detached HEAD pseudo-entry; replaces `* name`/`-v`/`--column`) | N/A |
| Column layout | `git branch --column[=<mode>]` | `libra branch --column[=<mode>]` (`--no-column` countermands) | N/A |
| Verbose listing | `git branch -v` / `-vv` | `libra branch -v` (sha + subject) / `-vv` (+ upstream tracking) | N/A |
| Auto-track | `git branch --track[=direct\|inherit]` / `--no-track` | `libra branch --track[=direct\|inherit]` / `--no-track` (hash start-point is 129 / `LBR-CLI-003`; Git 128) | N/A |
| Structured output | No | `--json` / `--machine` | `--template` |
| Fuzzy suggestions | No | Levenshtein-based "did you mean" | No |

## Error Handling

| Scenario | Error Code | Hint |
|----------|-----------|------|
| Invalid start point or missing branch | `LBR-CLI-003` | "use 'libra branch -l' to list branches" + fuzzy suggestions |
| Missing `-u` upstream or target branch | `LBR-CLI-003` | Git wording (`the requested upstream branch '…' does not exist` / `branch '…' does not exist`); exit **129** (Git uses 128 — intentional, ADR-HF-02) |
| Too many arguments to `-u` | `LBR-CLI-002` | `too many arguments to set new upstream` (exit 129; Git 128) |
| `--track` start-point is not a branch | `LBR-CLI-003` | `cannot set up tracking information; starting point '…' is not a branch` (exit 129; Git 128 — intentional, ADR-HF-02) |
| Invalid branch name | `LBR-CLI-002` | "branch names cannot contain spaces, '..', '@{', or control characters." |
| Branch already exists | `LBR-CONFLICT-002` | "delete it first or choose a different name." |
| Current branch cannot be deleted | `LBR-REPO-003` | "switch to a different branch first." Safe `-d` refusals (not fully merged, missing branch, currently checked out) exit **1**; `LIBRA_FINE_EXIT_CODES=1` does not change that. |
| Branch not fully merged (safe delete) | `LBR-REPO-003` | `the branch '…' is not fully merged` plus `libra branch -D …` (exit **1**) |
| Missing remote-tracking branch (`-r -d` / `-r -D`) | `LBR-CLI-003` | `remote-tracking branch '<name>' not found` (exit **1**; full `refs/remotes/...` names are also rejected with zero writes) |
| Missing or empty `ahead-behind:<committish>` | `LBR-CLI-003` / `LBR-CLI-002` | `failed to find '<rev>'` / `expected format: %(ahead-behind:<committish>)` (exit **128**) |
| Locked/internal branch | `LBR-CLI-003` | -- |
| HEAD is detached (rename/upstream) | `LBR-REPO-003` | -- |
| Failed to write refs | `LBR-IO-002` | -- |
| Storage query failed | `LBR-IO-001` | -- |
| Stored reference corrupt | `LBR-REPO-002` | -- |

## Issue #477 notes

a local branch as upstream (`branch.<name>.remote=.`)
invalid `-u` targets exit 129 (Git: 128)
`--track=inherit` copies the upstream of the start branch
`--track <commit>` is refused with exit 129 (Git: 128)
listed in refname order; the current branch is marked but not moved
`branch -d` refusals exit with status 1

## Color & Remote Listing Notes (Wave AC `RBT-06`)

- `-a` / `-r` list unconfigured-remote tracking refs as well as both symbolic and direct detached remote `HEAD`s.
- Color policy resolves `color.branch` > `color.ui` with CLI `--color`/`--no-color`, `NO_COLOR`/`CLICOLOR`/`CLICOLOR_FORCE`, and `--machine` precedence; supports `color.branch.{current,local,remote,worktree,upstream,plain}` as well as unborn/detached HEAD and `--column` color with ANSI-stripped display-width alignment.


> `--separate-git-dir` pointer layouts are supported: when `<worktree>/.libra` is a
> `gitdir: <dir>` pointer file (created by `libra clone --separate-git-dir`), this
> command resolves the real metadata directory and reads `<dir>/libra.db` and
> `<dir>/objects` instead of `<worktree>/.libra`.

## Wave AD Notes (`RBT-08`, `RBT-11`)

- `@{-1}` (previous branch shorthand) expands to the recorded previous branch name even after that branch has been deleted across `--edit-description`, branch creation, `-f`, `-m`, and `-c` (`RBT-08`).
- `refs/heads/*` symbolic references are enumerated in branch listings, `--format`, `--sort`, `-v`, and `-vv` (`t3203#32/#33`; `RBT-11`).
## Wave AE Notes (`CFP-03`)

- Adds `--delete-merged <pattern>` to remove local branches already merged into the target ref, paired with `--dry-run` / `--no-dry-run` preview controls (last-wins).

## Wave AG Notes (`GIC-07`, `LSD-27`)

- **Bisect-in-use deletion guard (`GIC-07` / `#686`)**: `libra branch -d` / `-D` fails closed across both SQLite and Redb when the target branch is currently checked out by an active bisect session (`TC-0233` / `t3200#95`), closing `DEFER-BR-02`.
- **Reflog action parity (`LSD-27` / `#1040`)**: branch reflog entries honor `GIT_REFLOG_ACTION`, and `TC-3456` is verified under Option B (`ADR-I1040-03`).

## Wave AH Notes (`CSR2-02`, `GIC-02`)

- **Unborn HEAD `branch -d` upstream & merged checks (`CSR2-02` / `#671`)**: aligns `branch -d` merged/upstream diagnostics on unborn/orphan `HEAD` (including after `libra commit-graph write --reachable`, `t3200#41..#43`).
- **`core.logAllRefUpdates` & `--create-reflog` (`GIC-02` / `#557`)**: honors cascaded `-c core.logAllRefUpdates=false` alongside `--create-reflog` on branch creation and deletion (`TC-0216`).
