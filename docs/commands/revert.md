# `libra revert`

Revert some existing commits.

## Synopsis

```
libra revert [-n | --no-commit] [-m | --mainline <parent-number>] [-s | --signoff] [--reference | --no-reference]
             [-e | --edit] [--no-edit] [-X <ours|theirs>] [--cleanup=<mode>]
             [--no-rerere-autoupdate] [--json] [--quiet] <commit>...
libra revert --continue
libra revert --skip
libra revert --abort
```

## Description

`libra revert` creates a new commit that undoes the changes introduced by the specified commit. Unlike `reset`, which rewrites history, `revert` is safe for shared branches because it preserves the original commit and adds a new one on top.

The command works by computing the diff between the target commit and its parent, then applying the inverse of that diff to the current working tree and index. If the resulting state is clean, a new commit is recorded with a message of the form `Revert "<original subject>"`.

When both the inverse change and later history changed the same path, the
content merge honors that path's `merge` gitattribute and the `merge.default`
fallback shared with `libra merge`. Built-in `text`, `binary`, and `union`
drivers are supported; unknown names fall back to `text`. Union retains current
content followed by the reverted-to parent content in each overlap, while a
binary-driver conflict keeps the complete current file without text markers.

The revert commit uses the current author and committer identity/date, honoring
`GIT_AUTHOR_*` and `GIT_COMMITTER_*` through the same environment rules as
`libra commit` when it creates the commit. The generated subject is derived from
the target commit's de-signed message body, so an embedded `gpgsig` block is not
used as the original subject.

Reverting a root commit (one with no parent) produces an empty tree, effectively undoing the initial commit's changes.

To revert a **merge commit** (one with more than one parent), pass `-m <parent-number>` to choose which parent is the mainline; the merge's changes are then computed relative to that parent. See [`-m`, `--mainline`](#-m---mainline-parent-number) below.

The command works on a branch or a detached HEAD (the revert commit is written to
the detached HEAD). It accepts one or more
commit references, reverting them in order (each as its own revert commit); a
conflict stops the sequence, to be finished with `libra revert --continue`,
skipped with `libra revert --skip`, or undone with `libra revert --abort`. When a
conflict interrupts a multi-commit revert, the commits still pending behind it are
remembered and reverted automatically once `--continue`/`--skip` resumes the
sequence. `-n/--no-commit` and `-m/--mainline` apply only to a single commit.

A new revert refuses to start while the index has unmerged entries: before resolving any target or writing to the index, working tree, refs, or `revert-state.json`, it exits 128 with `LBR-CONFLICT-001` and names up to ten unmerged paths (Git refuses with `your index file is unmerged`). Resolve each path and `libra add` it, or discard the conflict with `libra reset --hard`, then rerun the revert; the refusal writes no revert state, so `--continue`, `--skip`, and `--abort` do not apply to it.

A stopped revert does not outlive the working tree it stopped in: a later reset ends the stopped single-commit revert once it clears unresolved index stages, so the next revert starts cleanly. Resolving the conflict and running a later commit ends the stopped single-commit revert the same way. A multi-commit sequence keeps its remaining commits and records that the stopped commit was concluded: `--continue` does not re-commit a stop that was concluded outside the sequence, and instead reverts the remaining commits. `libra revert --abort` still restores HEAD, index, and tracked files to the pre-revert state, discarding later tracked changes (including the reset target).

Worktree materialization is mode-aware (plan issues/470 FM-02): files are created with the entry mode's permission bits (`100755` -> `0777`, `100644` -> `0666`) under the process `umask`, replaced atomically through a same-directory temp file, and the index/tree entries keep the mode (`100755`/`100644`/`120000`).

Without `-n`/`--no-commit`, `revert` refuses before writing anything when the
index differs from `HEAD`'s tree (staged additions, modifications or deletions).
The command then exits 128 with `LBR-CONFLICT-001` and
`your local changes would be overwritten by revert`; no revert state is written.
`-n`/`--no-commit` is exempt and may start from such an index.

## Options

Revert currently stores textual conflicts as stage-0 blobs. A whole-tree reset also checks those staged blobs at the stopped revert's conflict paths: remaining `<<<<<<<` markers or an unreadable blob preserve the revert state and emit a recovery warning. This includes `--soft` even when `ls-files --unmerged` is empty. Resolving and staging the content (or removing the path from the index), or replacing the index with a clean `--mixed`/`--hard` reset, allows conclusion. Markers left only in the working tree do not prevent a mixed reset from concluding the stop. The existing revert conflict representation and `--continue` behavior are unchanged.

### `-n`, `--no-commit`

Apply the inverse changes to the index and working tree but do **not** create a new commit. This is useful when you want to inspect the result or adjust the changes before committing. `--no-commit` applies to a single commit and is rejected when multiple commits are given.

```bash
# Stage the revert without committing
libra revert -n abc1234

# Review what changed
libra diff --cached

# Commit with a custom message
libra commit -m "revert abc1234 with adjustments"
```

### `-m`, `--mainline <parent-number>`

Specify the 1-based parent number to treat as the mainline when reverting a **merge commit**. The merge's changes are computed relative to that parent's tree (so `-m 1` undoes everything the merge brought in relative to the first parent), and the generated revert commit still records a single parent (the current `HEAD`).

```bash
# Revert a merge commit, keeping the first-parent line as the baseline
libra revert -m 1 <merge-commit>
```

- A merge commit **requires** `-m`; omitting it fails with exit 128 (`commit <hash> is a merge but no -m option was given`).
- Passing `-m` for a non-merge commit fails with exit 128 (`mainline was specified but commit <hash> is not a merge`).
- An out-of-range parent number fails with exit 128 (`commit <hash> does not have a parent number <n>`).

### `<commit>...` (positional, required)

One or more commit references to revert, applied in the given order. Each can be a
full SHA-1 hash, an abbreviated hash, a branch name, `HEAD`, or any ref that
resolves to a commit. (The positional is optional only with `--continue`/`--skip`/`--abort`.)

```bash
# Revert the most recent commit
libra revert HEAD

# Revert by hash
libra revert abc1234

# Revert the commit a branch points to
libra revert feature-branch
```

### `--json`

Emit machine-readable JSON output instead of human-readable text. See [Structured Output](#structured-output-json-examples) below.

### `--quiet`

Suppress all human-readable output. Exit code still indicates success or failure.

### `-e`, `--edit`

Open the editor on the auto-generated revert message (`Revert "<subject>"`)
before committing, using the same cascade as `commit` (`$GIT_EDITOR`,
`core.editor`, `$VISUAL`, `$EDITOR`). The edited message has `#` comment lines
stripped and surrounding blank lines trimmed; an empty result aborts the revert.
Unlike Git, Libra's revert does **not** open an editor by default — `--edit` is
opt-in. When a revert conflicts, `--edit` is remembered so `--continue` also
opens the editor. Mutually exclusive with `--no-edit`.

```bash
libra revert HEAD --edit
```

### `--no-edit`

Accept the auto-generated revert message (`Revert "<subject>"`) without launching
an editor. This is Libra's default behavior, so the flag is a no-op accepted for
Git parity; pass `-e`/`--edit` to open the editor instead.

### `-X <ours|theirs>`, `--strategy-option=<ours|theirs>`

Resolve only overlapping inverse-merge hunks in favor of the selected side: `ours` is the current HEAD content and `theirs` is the reverted commit's selected parent (the desired inverse side). Clean inverse hunks are still applied. The option is repeatable and the last value wins; add/add and modify/delete conflicts select the requested whole side. The effective value is persisted across a conflict sequencer resume.

### `--cleanup=<mode>`

Clean the generated or `--edit`-modified revert message using `strip`, `whitespace`, `verbatim`, `scissors`, or `default`. Without an editor, `default`/`scissors` use `whitespace`; with an editor, scissors truncation and comment stripping follow the selected mode. An invalid mode is rejected before any sequencer action (`LBR-CLI-002`, exit 129). The mode is stored in `revert-state.json`, so conflict → `--continue` applies the same cleanup policy.

### `--no-rerere-autoupdate`

Do not update the rerere (reuse recorded resolution) index. Accepted no-op for
Git parity: Libra has no rerere, so there is nothing to update. (Git's
`--rerere-autoupdate` is not exposed.)

## Common Commands

```bash
# Revert the most recent commit
libra revert HEAD

# Revert a specific commit by hash
libra revert abc1234

# Revert without auto-committing (to edit or combine)
libra revert -n HEAD

# Revert a merge commit relative to its first parent
libra revert -m 1 <merge-commit>

# Revert with JSON output for AI agents or scripts
libra revert --json HEAD
```

## Human Output

When reverting **with** auto-commit (default):

```
[def5678] Revert commit abc1234
```

When reverting **without** auto-commit (`-n`):

```
Changes staged for revert. Use 'libra commit' to finalize.
```

## Structured Output (JSON examples)

```json
{
  "command": "revert",
  "data": {
    "reverted_commit": "abc1234abcdef1234567890abcdef1234567890ab",
    "short_reverted": "abc1234",
    "new_commit": "def5678abcdef1234567890abcdef1234567890ab",
    "short_new": "def5678",
    "no_commit": false,
    "files_changed": 3
  }
}
```

When `--no-commit` is used, `new_commit` and `short_new` are `null`:

```json
{
  "command": "revert",
  "data": {
    "reverted_commit": "abc1234abcdef1234567890abcdef1234567890ab",
    "short_reverted": "abc1234",
    "new_commit": null,
    "short_new": null,
    "no_commit": true,
    "files_changed": 3
  }
}
```

## Design Rationale (Why different from Git/jj)

### Multiple commits (`<commit>...`)

`libra revert <commit1> <commit2> ...` reverts a sequence of commits in order,
each as its own revert commit relative to the previous result. If a revert in the
sequence conflicts, the operation stops there; already-completed reverts are kept
and the commits still pending behind the conflict are remembered. You then finish
the conflicting one with `libra revert --continue` (after resolving), discard it
with `libra revert --skip`, or undo with `libra revert --abort`; `--continue` and
`--skip` automatically revert the remembered pending commits before completing.
Note that `-n/--no-commit` and `-m/--mainline` apply only to a single commit and
are rejected when multiple commits are given.

### Merge commit support (`--mainline`)

Git's `--mainline <parent-number>` selects which parent of a merge commit to diff against when computing the inverse. Libra supports this: a merge commit (more than one parent) **requires** `-m <n>`, and the revert is computed relative to the chosen parent's tree. To guard against the "picked the wrong parent" footgun:

1. **No silent default.** Omitting `-m` on a merge commit is a hard error (exit 128), so you must consciously choose the mainline rather than getting an arbitrary changeset.
2. **Symmetric guards.** Passing `-m` on a non-merge commit, or a parent number outside the merge's parent count, is also a hard error — the parent ordering must be explicit and valid.

The generated revert commit still records a single parent (the current `HEAD`), matching Git.

### Conflict handling (`--continue`, `--skip`, `--abort`)

A revert that conflicts writes three-way conflict markers to the working tree
(`<<<<<<< HEAD` / `>>>>>>> parent of <abbrev7> (<subject>)`; under
`merge.conflictStyle=diff3` the ancestor label is `<abbrev7> (<subject>)`),
records revert state in `revert-state.json`, and returns `LBR-CONFLICT-001`. You
then resolve the conflicts and run `libra revert --continue` to finish,
`libra revert --skip` to discard the current commit and move on, or
`libra revert --abort` to restore the pre-revert state.

1. **Explicit, agent-friendly errors.** The specific path and error code are
   reported so an agent can resolve the conflict programmatically and continue.
2. **Predictable state.** Revert state lives in a single `revert-state.json`
   file rather than scattered implicit markers.
3. **Sequence-aware.** When the conflict interrupts a multi-commit revert, the
   still-pending commits are stored in the state file (`remaining`), so
   `--continue` (after resolving) and `--skip` (discarding the current commit)
   both finish the rest of the sequence automatically. `--skip` with nothing left
   simply clears the state without creating a commit.

### Conflict model (three-way merge)

Libra's revert applies the inverse change with a path-level three-way merge. When
the result is unambiguous the file is updated cleanly; when it overlaps with later
changes, standard conflict markers are written to the working tree, the unmerged
state and revert progress are saved in `revert-state.json`, and `LBR-CONFLICT-001`
is returned. You resolve the markers and run `libra revert --continue`, skip the
commit with `libra revert --skip`, or unwind with `libra revert --abort`.
Text conflicts use the `merge.conflictStyle` renderer shared with merge and
cherry-pick. The default `merge` style re-diffs both postimages; `diff3` adds
the complete `||||||| original` ancestor block, while `zdiff3` keeps that block
and moves common postimage prefixes and suffixes outside the markers. An
unknown style fails before the index or working tree is changed when a content
merge remains conflicted and needs rendering. Marker lines follow uniformly CRLF input; otherwise
they use LF. A binary driver still keeps the complete current file without
markers.
Passing `-X ours` or `-X theirs` resolves overlapping regions during that
three-way merge while preserving every clean inverse hunk.

## Parameter Comparison: Libra vs Git vs jj

| Parameter | Git | jj | Libra |
|-----------|-----|-----|-------|
| Positional commit(s) | `git revert <commit>...` | N/A (uses `jj backout`) | `libra revert <commit>...` (multiple, reverted in order) |
| No-commit mode | `--no-commit` / `-n` | N/A | `--no-commit` / `-n` |
| Accept default message | `--no-edit` | N/A | `--no-edit` (accepted no-op; Libra does not open an editor by default — use `-e`/`--edit` to opt in) |
| No rerere autoupdate | `--no-rerere-autoupdate` | N/A | `--no-rerere-autoupdate` (accepted no-op; no rerere) |
| Edit message | `-e`/`--edit` | N/A | `-e`/`--edit` (open the editor on the message; unlike Git, Libra does not open one by default — opt-in) |
| Cleanup mode | `--cleanup=<mode>` | N/A | `strip`/`whitespace`/`verbatim`/`scissors`/`default`; persisted through conflicts |
| Mainline parent | `--mainline <n>` / `-m <n>` | N/A | `--mainline <n>` / `-m <n>` (required for merge commits) |
| Continue after conflict | `--continue` | N/A | `--continue` (after resolving; auto-continues remaining commits) |
| Abort in-progress | `--abort` | N/A | `--abort` (restores the pre-revert state) |
| Skip current commit | `--skip` | N/A | `--skip` (discards the conflicted commit, continues the sequence) |
| Strategy | `--strategy <s>` | N/A | Not supported |
| Strategy option | `-X <option>` | N/A | `-X ours/theirs` (repeatable; last wins; conflict hunks only) |
| GPG sign | `--gpg-sign` / `-S` | N/A | Not supported (planned) |
| JSON output | N/A | N/A | `--json` |
| Quiet mode | `--quiet` | N/A | `--quiet` |
| Files changed count | N/A | N/A | Included in JSON output |

**Note:** jj uses `jj backout -r <rev>` as its equivalent to `git revert`. It creates a new commit that is the inverse of the target revision.

## Error Handling

| Code | Condition | Hint |
|------|-----------|------|
| `LBR-REPO-001` | Not inside a libra repository | Initialize with `libra init` or navigate to a repo |
| `LBR-REPO-003` | `--continue` on a stop a later reset already concluded the stopped revert | Drain the rest with `libra revert --skip`, or restore the pre-revert state with `libra revert --abort` (discards later tracked changes) |
| `LBR-CLI-003` | Cannot resolve the commit reference | Use `libra log` to find valid commit references |
| `LBR-CLI-002` | Merge commit without `-m`, invalid mainline, invalid `--cleanup`, or an editor/empty-message failure | Pass a valid mainline/cleanup mode; for `--edit`, configure an editor and save a non-empty message |
| `LBR-CONFLICT-001` | File was modified by a later commit, creating a conflict | Resolve conflicts then `libra revert --continue`, skip the commit with `libra revert --skip`, or restore the pre-revert state with `libra revert --abort` (discards later tracked changes) |
| `LBR-CONFLICT-001` | A new revert refused because the index already has unmerged entries (no revert state is written) | Resolve the listed paths and `libra add` them (or discard with `libra reset --hard`), then rerun the revert; `--continue`/`--skip`/`--abort` do not apply |
| `LBR-REPO-002` | The index is corrupt or unreadable during apply/continue/skip/abort | Repair or restore `.libra/index`; the revert state is retained so recovery can be retried |
| `LBR-IO-001` | Failed to load object (commit, tree, blob) | Check repository integrity |
| `LBR-IO-002` | Failed to save object, index, or update HEAD | Check filesystem permissions and repository writability |

## Issue #477 notes

--continue does not re-commit a stop that was concluded outside the sequence
conflict markers label the reverted side as parent of the abbreviated commit

## Wave AD Notes (`SAA-05`)

- Supports `--reference` / `--no-reference` (last wins) and `revert.reference` config to format generated revert messages using Git's `reference` style (`<abbrev> (<subject>, <date>)`) instead of the full commit hash.
- Seeds `MERGE_MSG` with the default revert message on conflict so concluding a conflicted revert via `libra commit -a` uses the default revert commit message.
- Supports `libra revert -` as shorthand for reverting `@{-1}` (previous checkout target).
## Wave AE Notes (`PLM-07`)

- Emits Git-aligned `error: could not revert <short>... <subject>` diagnostics with exit code `1` on conflict.
- Keeps `--no-commit` (`-n`) conflicts stateless without leaving persisted revert sequencer state (`REVERT_HEAD`).

## Wave AG Notes (`GIC-04`)

- Populates unmerged index stages 1/2/3 on textual revert conflicts so `libra status` displays the unmerged paths (excluded from `staged.deleted`) and the `You are currently reverting commit <short-oid>.` advisory (`TC-2804`; `GIC-04` / `#638`).
