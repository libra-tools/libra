# `libra commit`

Create a new commit from staged changes.

**Alias:** `ci`

## Synopsis

```
libra commit [OPTIONS] -m <MESSAGE>
libra commit [OPTIONS] -F <FILE>
libra commit [OPTIONS] -C <COMMIT>
libra commit [OPTIONS] -c <COMMIT>
libra commit [OPTIONS] -t <FILE>
libra commit [OPTIONS] --date <DATE> -m <MESSAGE>
libra commit [OPTIONS] --fixup <COMMIT>
libra commit [OPTIONS] --squash <COMMIT>
libra commit --amend [--no-edit]
libra commit --no-agent-trailer -m <MESSAGE>
```

## Description

Automatic tracked-file staging with `commit -a` uses explicit `text`/`eol` clean comparison. A CRLF/LF representation difference alone does not create a content change or permit an otherwise empty commit. Real edits are staged through the same conversion used by `add`. `text=auto` uses the same comparison with binary detection and protection for historical CRLF index content. See [add](add.md) for `--renormalize`, bounded index evidence reads and remaining configuration limits.

`libra commit` creates a new commit from staged changes, builds tree and commit objects,
validates messages (including optional conventional commit format and GPG signing via vault),
and updates HEAD and refs.

The command reads the index to determine which files are staged, constructs a tree object
hierarchy matching the staged content, creates a commit object with the provided message and
author/committer metadata, and advances the current branch ref. When vault signing is enabled,
the commit is automatically GPG-signed. The `.libra/hooks` commit lifecycle runs unless
bypassed with `--no-verify`.

### Agent session association (CX-23 development)

This option is available in source builds containing CX-23; packaged releases
may lag behind this page. It applies only to ordinary `libra commit`, not the
bridge `commit.create` method and its separate `agent_bridge_link` graph.
`agent.commit_trailer` defaults to `false`. To opt in to local association of
authorized Codex and other captured sessions, run
`libra config agent.commit_trailer true`.
If this opt-in setting cannot be read, Libra keeps association disabled and
emits a warning; unrelated commits can still proceed when their other config
requirements are met.
With the setting enabled, a real commit links at most 64
current-repository/worktree sessions with committed checkpoints that are
anchored to the current parent, or active and already linked to that parent; it appends
`Libra-Agent-Session: <session-id>` after the `commit-msg` hook, before optional
vault signing. It follows `--trailer` and `Signed-off-by` in the final trailer
block. Existing equal trailers are not duplicated. A root commit can select
sessions anchored to the unborn parent; more than 64 eligible sessions aborts
the commit instead of silently dropping entries.
If a hook starts a new trailer paragraph after an equal user trailer, Libra
moves that session trailer into the final parseable block so it appears once.
`--no-agent-trailer` suppresses automatic message trailers for one commit while
retaining explicitly enabled local links. Dry runs neither link nor preview the
automatic trailer. Even with
`--no-agent-trailer`, explicit association still checks the repository catalog,
session scope, 64-session cap and workspace lease before moving HEAD. It writes
a repository-local `.libra/agent-commit-links.v1` prepared intent under the
SQLite writer lock before moving the ref. The file is owner-only on Unix,
bounded to 10 MiB, synced before the ref move (including the first directory
entry on Unix; Windows uses a write-through atomic move), and refuses symlinks. An intent
left by a failed ref update is not proof that the commit became reachable.
Journal write or sync failure aborts before the ref moves. Association is
recorded after HEAD advances; the selected
session scope and workspace lease are rechecked in the same
database transaction, and a failure is reported as a warning. Amend carries
forward still-authorized sessions linked to the commit being replaced and adds
newly eligible sessions; both `--no-edit` and a new `-m` message emit any
missing automatic trailer in the replacement message. The
replaced commit retains its existing local link rows. The local journal now
retains trailer-free association evidence across a post-ref database failure;
`libra agent doctor --repair` explicitly replays currently authorized links
from reachable commits in bounded pages; `doctor --commit-link-page N` selects
the page. Evidence completeness remains unknown even when no link is found.
If a journal reaches its 10 MiB bound or contains a corrupt complete frame,
inspect it before `doctor --repair --reset-commit-link-journal`. A readable
full journal also requires a live lease, successful repair and cleanup, and
no unfinished batch (64 links or 128 candidates). If repair frees enough
space, reset is skipped. Add `--acknowledge-commit-link-loss` when the current
100-commit history page has a next page, or when other worktrees or unreachable
commits still hold evidence you intend to discard. The reset does not remove
commits or checkpoints.
Current cloud refs-only metadata uploads repository refs, not this local SQLite association
table. A trailer-free link is one made with `--no-agent-trailer`; cloud sync
does not back it up. A post-ref warning means the commit is complete but its
local association may be missing. Keep the commit, journal, and source session;
run `libra agent doctor --repair` in the same worktree. Do not amend solely to
retry the link. The warning appears on stderr; with `--exit-code-on-warning`, the
completed commit returns exit 9 / `LBR-WARN-001` while JSON remains `ok: true`.
The unreadable opt-in configuration warning follows the same exit-code rule.
Commit JSON has no linked-session field.
With `--amend --no-edit`, inherited message text is preserved. A trailer for a
session erased or moved out of scope can remain visible in the new commit but
does not create a new local link. `--no-agent-trailer` also leaves inherited or
user-written text intact. Check session scope before treating a trailer as
recovery evidence.
The opt-in trailer is visible to anyone who can read the commit and may be used
as a recovery clue only after checking repository/session scope.

Before computing staged changes or writing tree/commit objects, `commit` validates stage-0
index entries for missing or mistyped blob/tree objects. A corrupt index entry fails closed
with `LBR-REPO-002` and leaves `HEAD` unchanged.

An unresolved index (stage 1/2/3 without a stage-0 resolution) blocks a real
commit with `LBR-CONFLICT-001`, including `--amend`, `--allow-empty`, and
`--no-verify`. This also applies after a conflicted `merge --squash`, which has
no merge lifecycle state. Resolve the named paths and stage them with
`libra add <path>` before committing. Rejection happens
before hooks and tree/commit writes and preserves `HEAD`, index, and worktree.
Like Git, `-a` first stages the current contents or deletion of conflicted
regular files and symlinks, then checks the resulting index; it does not inspect
file contents for conflict markers. Unresolved gitlinks require an explicit
resolution (for example `libra update-index --cacheinfo 160000,<commit>,<path>`):
Libra does not materialize submodules, so `-a` cannot infer deletion from an
absent submodule directory. Dry-run and porcelain previews preserve the live
index, `HEAD`, and worktree, including when `-a` previews a resolution.
A successful non-`--dry-run` commit that updates HEAD also
clears a stopped single-commit cherry-pick or revert (or a sequence sitting on
its last item). A multi-commit sequence is kept and the stopped item is
recorded as concluded. `--dry-run` and `--porcelain` leave that state unchanged.

When a merge is in progress, `commit` finishes it: the new commit has HEAD plus
the recorded merge target(s) as parents, the message defaults to the saved merge
message (editor mode strips `# Conflicts:` comments; `--no-edit` keeps them;
`-m`/`-F` override), then merge state is cleared and a held autostash is
applied. `--amend` during a merge is refused (exit 128). `--dry-run` writes
nothing, keeps merge state, and prints a preview instead of a fake
`[branch hash]` line. After `merge --squash`, the following commit is
single-parent, prefills `SQUASH_MSG`, and deletes that file. Partial commits
(`libra commit [OPTIONS] [-o|--only] -- <pathspec>...` and
`libra commit [OPTIONS] -i|--include -- <pathspec>...`) build an isolated
temporary index — seeded from `HEAD` for `<pathspec>...`/`--only`, or from a
copy of the live main index for `-i`/`--include` — then apply the selected
tracked paths from the working tree (including tracked files deleted in the
working tree). After a real commit succeeds, only the selected paths are
mirrored into the main index (leaving unselected staged entries and metadata
untouched); if a hook or commit step fails, `HEAD` and the main index remain
unchanged. Partial preview modes (`--dry-run`, `--porcelain`, `--short`,
`--long`) write nothing to `.libra/objects` or `.libra/index`. Unmatched or
untracked pathspecs fail with `LBR-CLI-003`; partial commits during an
in-progress merge fail with `cannot do a partial commit during a merge.`
(`LBR-REPO-003`). Bare `--only` without pathspecs is rejected with
`No paths with --include/--only does not make sense.` unless `--allow-empty` or
`--amend` (without plain `--fixup`) is given; bare `-i`/`--include` without
pathspecs is always rejected. `--pathspec-from-file <FILE>` (with optional
`--pathspec-file-nul`) feeds pathspecs from a file or `-` (stdin) into the same
partial-commit pipeline. Interactive staging is supported via `-p`/`--patch`
(hunk-level selection) and `--interactive` (full interactive menu), running on
an isolated temporary index and publishing the staged delta into the main index
only when the commit succeeds.

For a deleted conflict, use `commit -a` only when all tracked changes belong in
the commit. A parent replaced by a file or symlink makes its tracked children
deletions; `-a` never reads through that symlink. Replacing a conflicted file with
a directory containing `.git` or `.libra` metadata also requires an explicit
gitlink resolution, rather than being automatically staged as a deletion.

Author identity comes from `--author`, then `GIT_AUTHOR_NAME`/`GIT_AUTHOR_EMAIL`, then
configured `user.name`/`user.email`; committer identity comes from
`GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL`, then config. Git environment variables
take priority over config unless `user.useConfigOnly=true`, in which case environment
identity is ignored. `LIBRA_COMMITTER_NAME`/`LIBRA_COMMITTER_EMAIL` remain as
lower-priority fallbacks for older automation.

## Options

### `-m, --message <MESSAGE>`

Use the given message as the commit message. May be specified multiple times:
multiple `-m` values are concatenated as separate paragraphs separated by blank
lines. May be combined with `--fixup <COMMIT>` or `--squash <COMMIT>` to supply
body paragraphs after the `fixup! <subject>` / `squash! <subject>` header.
Mutually exclusive with `-F`, `-C`, and `-c` (`LBR-CLI-002`). When omitted (and
no `-F`/`-C`/`--no-edit` source is given), the editor is opened to compose the
message.

```bash
libra commit -m "Add new feature"
libra commit -m "Title paragraph" -m "Detailed body paragraph"
```

### `-e, --edit`

Open the editor to edit the final message even when `-m`/`-F`/`-C` is given (the supplied
message is the initial buffer). Conflicts with `--no-edit`.

```bash
libra commit -e -m "Draft message"
```

### `--allow-empty-message`

Allow a commit whose message is empty after cleanup. Without this flag, a message
containing only blank lines and `Signed-off-by:` trailers is treated as empty;
`--cleanup=verbatim` keeps any non-empty byte sequence. This also bypasses the
unedited-template abort. It does **not** imply `--allow-empty` (an empty index
still needs that flag). A `commit-msg` hook can still reject the empty file.

### `-t, --template <FILE>`

Use the contents of `FILE` as the initial commit message. With the editor open (the default
when no other message source is given), `FILE` seeds the editor buffer; with `--no-edit` it is
used directly. When the `-t` flag is unset, the `commit.template` config (a file path, with a
leading `~/` expanded to `$HOME`) is consulted. Both `-t`/`--template` and `commit.template`
accept the `:(optional)<path>` prefix (with `~/` expansion after stripping the prefix): if the
referenced file does not exist (`NotFound`), the missing optional template is silently ignored
and the commit proceeds without a template; if it exists, its contents are loaded normally.
The template is **ignored** when a message
source (`-m`/`-F`/`-C`/`-c`/`--fixup`/`--squash`) is given — that source wins and the template
file is not even read. As in Git, if the editor leaves the template unchanged the commit is
aborted ("you did not edit the message") — except under `--cleanup=verbatim`,
where a non-empty unchanged template is committed byte-for-byte; a template that cleans to an empty message
(comment-only under `strip`/`default`) reports `aborting commit due to empty commit message`
instead. `--no-edit` bypasses the unedited-template check.

```bash
libra commit -t .libra/commit-template.txt
libra commit -t ":(optional)~/.gitmessage"
```

### `-v, --verbose`

Show the staged diff in the editor template (below a `# ------------------------ >8 ------------------------`
scissors line, truncated and stripped on save without introducing extra trailing
blank lines) or, when no editor is opened, on stderr. For `--amend -v`, the
appended diff compares the staged tree against `HEAD^` (or the empty tree when
amending a root commit), matching `libra diff --cached HEAD^`. Under
`--cleanup=verbatim -v`, Libra still truncates at the scissors line while
preserving the exact bytes above it. The diff never enters the commit message.

Setting the `commit.verbose` config to true makes `-v` the default (an explicit `-v` on the
command line still forces it on). The value is a Git `bool-or-int`, so `commit.verbose=2` is
accepted and enables verbose — but Libra's `-v` is on/off only: there is no `-vv` verbosity
level (no unstaged-diff rendering) and no `--no-verbose` to force it off for a single commit.

```bash
libra commit -v
libra commit --amend -v
libra config commit.verbose true   # make -v the default
```

### `--no-edit`

Reuse the existing message (the `--amend` parent's, or the one from `-m`/`-F`/`-C`) without opening
the editor. Conflicts with `--edit`.

```bash
libra commit --amend --no-edit
libra commit --no-edit -m "msg"
```

### `-F, --file <FILE>` / `-F -`

Read the commit message from `<FILE>`, or from **standard input** when `<FILE>`
is `-` (both file paths and standard input are bounded to 16 MiB). Mutually
exclusive with `-m`, `-C`, and `-c` (`LBR-CLI-002`). May be combined with
`--fixup <COMMIT>` or `--squash <COMMIT>`.
The raw input must not contain a NUL byte (`0x00`). This rejects UTF-16LE and
UTF-16BE messages, including BOM-prefixed input, with exit 128, `LBR-CLI-002`,
and `a NUL byte in commit log message not allowed`, matching Git. Rejection
happens before decoding and before writing any objects or changing HEAD, the
index, or refs. This guard is specific to `commit -F`; it does not change
`commit-tree`.
For NUL-free input, non-conforming UTF-8 bytes and Unicode non-characters
(`U+xxFFFE`, `U+xxFFFF`, and `U+FDD0..=U+FDEF`) are mapped byte-by-byte from
Latin-1 to UTF-8 (matching Git's `ensure_utf8`) while emitting
`Warning: commit message did not conform to UTF-8.` on stderr (even under
`--json` and `--quiet`). Valid UTF-8 is stored unchanged without a warning. The
message is cleaned according to `--cleanup` and the `commit-msg` hook still runs.

```bash
libra commit -F message.txt
printf 'Subject\n' | libra commit -F -
```

### `-S[<keyid>]` / `--gpg-sign[=<keyid>]`

Force signing with the configured signing backend (`gpg.format=ssh` via
`gpg.ssh.program`, external OpenPGP via `gpg.program`, or the repository vault
PGP key when `gpg.program` is unset), even when `commit.gpgSign=false` or
`vault.signing=false`. Signing fails closed if that key or signing program
cannot be unlocked, configured, or executed. Attached `-S<keyid>` and
`--gpg-sign=<keyid>` pass `<keyid>`, while bare `-S` and `--gpg-sign` do not
consume a following separated argument (so `-S <path>` leaves `<path>` as a
positional pathspec). If combined with `--no-gpg-sign`, the last flag wins.

`gpg.format` (read lazily via the strict `-c` → local → global → system cascade
only when signing is active) is **case-sensitive** (matching Git): only exact
lowercase `openpgp`, `ssh`, and `x509` are recognized. `x509` is refused with
`LBR-UNSUPPORTED-001`, invalid casing (such as `OpEnPgP`) or unknown values
fail closed with `LBR-CLI-002` (`invalid value for 'gpg.format': '<value>'`),
and `ssh` routes to SSH signing without ever falling back to vault OpenPGP.
When signing is not active, `gpg.format` is not read.

- **OpenPGP with `gpg.program`:** When `gpg.format` is unset or `openpgp` and
  `gpg.program` is configured (resolved via the strict `-c` → local → global →
  system cascade with leading `~/` expanded against `$HOME`), Libra signs by
  invoking `<prog> --status-fd=2 -bsau <key>` with the exact unsigned commit
  payload on stdin. `<key>` follows Git's precedence: `-S<keyid>` >
  `user.signingkey` > committer identity (`Name <email>`). Signing succeeds
  only when the program exits `0`, emits a standalone `[GNUPG:] SIG_CREATED `
  status line on stderr (at line start), and writes a non-empty valid UTF-8
  `-----BEGIN PGP SIGNATURE-----` block to stdout (rejecting empty or non-PGP
  stdout is an intentional Libra fail-closed hardening beyond Git). Any failure
  aborts with `LBR-AUTH-001` including the program's stderr and leaves `HEAD`,
  index, and refs unchanged. Verification (`verify_commit_signature` and
  `merge --verify-signatures`) invokes `<prog> --keyid-format=long --status-fd=1 --verify <sigfile> -`,
  requires exit `0` and a single `[GNUPG:] GOODSIG` status line, extracts
  `TRUST_*`, and removes all temporary signature files on both success and
  failure.
- **OpenPGP vault fallback:** When `gpg.program` is unset, Libra signs with the
  repository's vault PGP keys (vault-generated key or ADR-VG-12 imported key).
  When `<keyid>` is given, Libra selects among existing repository signing keys
  by full fingerprint or 16-hex long key id (case-insensitive) and fails closed
  with `LBR-AUTH-001` if no key matches.
- **SSH signing (`gpg.format=ssh`):** Invokes `gpg.ssh.program` (default
  `ssh-keygen`, `~/` expanded) with `-Y sign -n git` and writes a
  `-----BEGIN SSH SIGNATURE-----` block into `gpgsig`, removing all private
  staging files in `TMPDIR` on both success and failure. Signing accepts
  `-S"key::<pubkey>"` or `-S"ssh-... <pubkey>"` (routed through `ssh-agent`
  with `-U`) or a private key file path in `user.signingkey` (no agent
  required). If neither `-S<key>` nor `user.signingkey` is configured, commit
  fails closed with `LBR-AUTH-001` naming `user.signingkey`; if a literal/public
  key is used without `SSH_AUTH_SOCK`, commit fails closed with `LBR-AUTH-001`
  naming `ssh-agent` without falling back to vault PGP. Non-zero exit from
  `gpg.ssh.program` fails closed with `LBR-AUTH-001` even if a `.sig` file was
  created. SSH signature verification dispatches on `-----BEGIN SSH SIGNATURE-----`
  headers via `gpg.ssh.allowedSignersFile` (`-Y find-principals` + `-Y verify -n git`
  → `fully`; unknown signer or nonexistent configured allowed-signers file →
  `-Y check-novalidate` → `undefined`; unset `gpg.ssh.allowedSignersFile` fails
  closed without invoking `ssh-keygen`), passing `-Overify-time=%Y%m%d%H%M%S`
  formatted from the committer timestamp in the local timezone so
  `valid-before`/`valid-after` evaluate at commit time.

### `--long`

Print the long-format status preview (matching `--dry-run` output). Like
`--dry-run`, `--short`, and `--porcelain`, `--long` implies `--dry-run`, runs
as read-only (`MutationClass::ReadOnly`, zero operation-log writes), and does
not create a commit or change HEAD/index. When combined with `--short` or
`--porcelain`, the last format flag wins.

### `--short`

Print the short status preview (`A  path`, `M  path`, …). Like `--porcelain`
and `--long`, `--short` implies `--dry-run`, runs as read-only, and does not
create a commit or change HEAD/index. When combined with `--long` or
`--porcelain`, the last format flag wins.

### `-u[=<mode>]` / `--untracked-files[=<mode>]`

Control untracked paths in the status preview: `no` hides them, `normal`
collapses untracked directories (the default), and `all` lists individual
files. A bare `-u` or `--untracked-files` means `all`; invalid modes fail.

### Partial commit (`<pathspec>...`, `-o` / `--only`, `-i` / `--include`, `--pathspec-from-file`)

- **`<pathspec>...` / `-o`, `--only <pathspec>...`**: build an isolated index
  from `HEAD` plus the working-tree content (or deletion) of the matched tracked
  paths, commit that tree, and mirror only the selected paths into the main
  index on success (unselected staged changes stay intact). Supports preview
  flags (`--dry-run`, `--porcelain`, `--short`, `--long`) with zero object or
  index writes. Unmatched or untracked paths fail with `LBR-CLI-003`. Bare
  `--only` without pathspecs is rejected with
  `No paths with --include/--only does not make sense.` unless `--allow-empty`
  (commits `HEAD`'s tree as an empty commit without touching the main index) or
  `--amend` without plain `--fixup` (rewrites the commit message while keeping
  the amended tree and main index intact) is supplied.
- **`-i`, `--include <pathspec>...`**: stage the matched tracked paths from
  the working tree on top of the current main index and commit both together,
  updating the main index only after hooks and commit creation succeed.
  Requires at least one pathspec (`No paths with --include/--only does not make sense.`)
  and conflicts with `-o`/`--only` and `-a`/`--all` (`LBR-CLI-002`).
- **During a merge**: partial commits are refused with
  `cannot do a partial commit during a merge.` (`LBR-REPO-003`).
- **`--pathspec-from-file <FILE>`** and **`--pathspec-file-nul`**: read
  pathspecs from `<FILE>` (or `-` for standard input; bounded to 16 MiB). By
  default entries are newline-separated (stripping `\r\n`), blank lines are
  ignored, and double-quoted entries are C-unescaped (invalid quoting fails
  with `line is badly quoted`, `LBR-CLI-002`). With `--pathspec-file-nul`,
  entries are NUL-separated verbatim without C-unquoting (non-UTF-8 paths fail
  cleanly as invalid pathspecs). Parsed paths feed into the same `--only` /
  `--include` partial-commit dispatch (an empty list leaves the main index
  commit path active unless `--only`/`--include` requires paths). Mutually
  exclusive with positional pathspecs (`'--pathspec-from-file' and pathspec
  arguments cannot be used together`), `-a`/`--all`, and `-p`/`--patch`/
  `--interactive`; `--pathspec-file-nul` requires `--pathspec-from-file`
  (`LBR-CLI-002`).

### Interactive staging (`-p` / `--patch`, `--interactive`)

- **`-p`, `--patch [<pathspec>...]`**: launch interactive hunk selection
  (reusing Libra's shared `add -p` hunk engine) against an isolated copy of the
  index, optionally filtered by positional pathspecs. Accepted hunks are
  committed and mirrored into the main index via `index_tx` only when the
  commit succeeds; if no hunks are selected or the editor/hook aborts, `HEAD`
  and the main index remain untouched.
- **`--interactive [<pathspec>...]`**: launch the interactive staging menu
  (`1: status`, `2: update`, `3: revert`, `4: add untracked`, `5: patch`,
  `6: diff`, `7: quit`, `8: help`) against an isolated copy of the index
  (supports piped stdin and exits immediately on EOF without hanging). Note
  that `-i` remains `--include`, matching Git.
- **Exclusivity**: both `-p`/`--patch` and `--interactive` are mutually
  exclusive with `-a`/`--all`, `-i`/`--include`, `-o`/`--only`,
  `--pathspec-from-file`, `--json`/`--machine`, and preview modes
  (`--dry-run`/`--porcelain`/`--short`/`--long`), failing with `LBR-CLI-002`.

### `--amend`

Replace the tip of the current branch by creating a new commit. The new commit has the same
parent(s) as the replaced commit. Cannot amend merge commits (commits with multiple parents).
Matching Git, `--amend` always drops the replaced commit's `gpgsig` header and
only re-signs the replacement commit when signing is active for the current
invocation (`-S`, `commit.gpgSign=true`, or explicit `vault.signing=true`).
`--amend --no-edit --date=<DATE>` replaces only the author timestamp/timezone
while preserving the replaced commit's author name and email (committer reflects
current identity/date or `GIT_COMMITTER_*`).
When the index tree and message are unchanged, `--amend --no-edit` still rewrites the commit
and refreshes committer metadata; it never reports a successful amend while leaving `HEAD`
unchanged.
After `--amend` completes (including `-a --reset-author --amend --no-edit` and `--amend`
with `pre-commit` staging updates), the index remains consistent with the new `HEAD`, so an
immediate `libra switch` or `libra checkout` is not blocked by stale index state (real
unstaged edits on conflicting paths remain rejected).
With `agent.commit_trailer=true`, amend carries forward still-authorized
sessions linked to the replaced commit and adds newly eligible sessions. Both
`--amend --no-edit` and `--amend -m` get any missing automatic trailers; the
replaced commit keeps its own local link rows.

```bash
libra commit --amend
libra commit --amend -m "Updated message"
libra commit --amend --no-edit --date="1112912653 -0700"
```

### `--conventional`

Validate the commit message against the Conventional Commits specification
(https://www.conventionalcommits.org). The message must match the pattern
`<type>[optional scope]: <description>`. Fails with an error if validation fails.

```bash
libra commit -m "feat: add login" --conventional
libra commit -m "fix(auth): handle expired tokens" --conventional
```

### `-a, --all`

Automatically stage tracked files that have been modified or deleted before committing.
Equivalent to running `libra add -u` before `libra commit`. Does not add new untracked files.
File modes follow `core.filemode`: with `true` (the Unix default) a mode-only change to a
tracked regular file is committed too, while `false` ignores it (an invalid value fails the
commit closed). Like Git, `-a` also re-records the index stat of tracked files whose content is
unchanged, so a file that was only touched is not reported by `diff-files`/`diff-index` after
the commit. Unlike Git, which rolls the refresh back when the commit is refused, Libra writes
the index before the commit runs (as it does for auto-staged content), so the refreshed stat is
kept even when `commit -a` then stops with `nothing to commit`. If a non-`NotFound`
stat/read I/O error occurs while refreshing an unchanged tracked entry during `commit -a`,
`commit` fails closed with a non-zero exit status, reports the failing repository-relative
path and states that the `index is not updated`, and leaves the on-disk `.libra/index` bytes
unchanged.

Removing the LAST tracked file is still a real change to commit: even though the index
becomes empty, `commit -a` (or `libra add -A && libra commit`) records the deletion rather
than reporting `nothing to commit, working tree clean` (issue #497). A staged deletion is
never confused with a genuinely empty repository, where `commit` still reports `nothing to
commit (create/copy files and use 'libra add' to track)`.

```bash
libra commit -a -m "Fix typo"
```

An intent-to-add entry (`libra add -N`) is a placeholder, not staged content:
`commit` with only such entries refuses with `no changes added to commit`, and a
commit that stages other paths never records the placeholder (the entry stays in
the index). `commit -a` stages the file's real worktree content, clears the flag,
and commits it — matching Git's `t2203` behavior.

### `-s, --signoff`

Add a `Signed-off-by` trailer at the end of the commit message, using the committer's
identity. If the message's final trailer line is already that exact signoff, nothing is
appended; otherwise the signoff joins the existing trailer block without an extra blank
line.

```bash
libra commit -s -m "Add feature"
```

### `--allow-empty`

Allow creating a commit with no changes (empty diff from parent). Useful for triggering CI
or marking milestones.

```bash
libra commit --allow-empty -m "Trigger CI"
```

### `--disable-pre`

Skip only `pre-commit`. Message hooks and post-operation hooks still run.

```bash
libra commit --disable-pre -m "Quick fix"
```

### `--no-verify`

Skip every `.libra/hooks` lifecycle hook and commit-message validation for this invocation.

```bash
libra commit --no-verify -m "WIP: work in progress"
```

### Repository hooks

The order is `pre-commit` → `prepare-commit-msg` → editor/user trailers → `commit-msg` →
automatic agent trailer (opt-in) → optional vault signing → commit/ref update →
local agent link (opt-in) → `post-commit` →
`post-rewrite` for amend. The two message hooks may
edit `.libra/COMMIT_EDITMSG`; blocking hook failures leave history unchanged, while the
post hooks are advisory after success. All hooks use the required workspace-only,
network-denied sandbox. See [Repository hooks](repository-hooks.md) for arguments,
resolution, output behavior, and escape valves.
The `commit-msg` hook does not see the automatic agent trailer; conventional
validation checks the subject after insertion.
`prepare-commit-msg` receives Git-aligned message-source arguments: explicit `-m`/`-F`/
`--fixup`/`--squash` pass `message` (taking precedence over `--amend`), `-t`/`commit.template`
passes `template`, `-C`/`-c` passes `commit <oid>`, `--amend` without an explicit message or
template passes `commit HEAD` (literal `HEAD`, not the parent commit OID), and merge commits
pass `merge`.

### `--author <AUTHOR>`

Override the commit author. Must use the standard `A U Thor <author@example.com>` format.

```bash
libra commit --author "Jane Doe <jane@example.com>" -m "Patch"
```

### `--date <DATE>`

Set the author date for the new commit. The committer date still uses the
current time unless `GIT_COMMITTER_DATE` is set. Accepted formats include Git
raw dates (`<unix> <+HHMM|-HHMM>`), RFC 3339, `YYYY-MM-DD HH:MM:SS +HHMM`,
timezone-less local ISO wall times (`YYYY-MM-DD HH:MM:SS` and
`YYYY-MM-DDTHH:MM:SS`), `YYYY-MM-DD`, relative dates such as `2 days ago`,
Git approxidate phrases (`<noon|midnight> the <ordinal> of <month>[,] anno
domini <YYYY>`), and Unix timestamps. For `--date`, timezone-less ISO dates
and approxidate phrases resolve in the local timezone (`TZ`) with Git
`date.c`-compatible DST resolution (a spring-forward gap advances into DST
and a fall-back fold selects the first occurrence);
`GIT_COMMITTER_DATE`/`GIT_AUTHOR_DATE` retain fail-closed DST gap rejection
(`LBR-CLI-002`, `local time does not exist`), and `config --type=expiry-date`
is unchanged. `--date` takes precedence over `GIT_AUTHOR_DATE`.

```bash
libra commit --date "1700000000 +0000" -m "Backdated author timestamp"
libra commit --date "noon the 12th of october, anno domini 1979" -m "Approxidate"
libra commit --date "2024-05-01T12:30:00" -m "Local ISO wall time"
```

### Identity, Date, And Trace2 Environment

`GIT_AUTHOR_NAME`, `GIT_AUTHOR_EMAIL`, and `GIT_AUTHOR_DATE` set the author
identity/date. `GIT_COMMITTER_NAME`, `GIT_COMMITTER_EMAIL`, and
`GIT_COMMITTER_DATE` set the committer identity/date. If a Git committer
identity field is absent, Libra falls back through the matching author field,
`EMAIL` for the email, then `LIBRA_COMMITTER_*`; config is used after those
environment fallbacks. `user.useConfigOnly=true` disables all identity
environment fallbacks, but explicit `--author` still applies.

`GIT_TRACE2_EVENT=<absolute-path>` enables Git-compatible JSONL trace2 event
appending across all CLI commands (`version`, `start`, `cmd_name`, `exit`, plus
`child_start`/`child_exit` for traced subprocesses). When unset, empty, `0`, or
`false`, zero I/O is performed; unwritable targets disable tracing silently
without affecting the command result.

### `--cleanup <MODE>`

Clean up the commit message before committing. Accepted values: `default` (the
built-in default: behaves like `strip` when the message is edited and like
`whitespace` otherwise), `whitespace` (trims trailing whitespace on each line,
removes leading/trailing blank lines, collapses consecutive empty lines into a
single blank line, and keeps all comment lines), `strip` (same as `whitespace`,
plus removes comment lines starting with `core.commentChar`, which defaults to
`#`), `verbatim` (no cleanup), and `scissors` (whitespace cleanup plus
truncation at the `<commentChar> ------------------------ >8 ------------------------`
cut-line — when an editor opens, Libra inserts the cut-line using `core.commentChar`,
drops the cut-line and everything below it, and keeps comment lines above it; when no
editor opens such as `-m`, `-F`, or `--no-edit` on `MERGE_MSG`/`SQUASH_MSG`, `scissors`
degrades to `whitespace` and preserves the cut-line and lines below it).
Every non-empty result from a non-`verbatim` cleanup ends with exactly one final
newline; `verbatim` preserves the supplied message bytes without adding one.

### Notes Rewrite on `--amend`

After a successful `libra commit --amend`, Libra copies notes from the amended commit
to the new commit when `notes.rewriteRef` is configured (unset by default) and
`notes.rewrite.amend` is not `false` (defaults to `true`). `notes.rewriteRef` accepts
multiple config values and glob patterns (such as `refs/notes/*`), expanded over the
existing `notes_ref` namespaces in the repository's `notes` table. Only refs under
`refs/notes/` are accepted; any value outside `refs/notes/` is refused with the warning
`Refusing to rewrite notes in <ref> (outside of refs/notes/)`. When the new commit
already has a note in a matched ref, the existing and copied notes are combined using
Git's default `concatenate` mode; non-default `notes.rewriteMode` values (`overwrite`,
`ignore`, `cat_sort_uniq`, or any other non-`concatenate` value) emit the warning
`notes.rewriteMode '<mode>' is not supported; notes not rewritten` and skip the entire
notes rewrite phase without modifying `notes`.

Notes rewriting runs as a second phase after the amended commit and its operation-log
entry are finalized and the phase-1 worktree lease is released: phase 1 snapshots all
rows in every matched `notes_ref` before advancing `HEAD`, and phase 2 acquires the
repository lease before the worktree lease (non-blocking) and re-verifies that full
per-ref baseline under held locks before writing. On lock contention or concurrent
notes changes in any matched `notes_ref`, Libra emits `warning: notes rewrite skipped`,
leaves `HEAD` at the amended commit without modifying `notes`, and keeps the amend
operation-log entry isolated from phase 2.

### Nested `libra commit` Inside the Commit Editor

When `libra commit` launches an external editor, it issues a restricted single-use
reentry token (`LIBRA_INTERNAL_COMMIT_EDITOR_REENTRY_TOKEN`) bound to the outer
`ScopeLease` and editor lifecycle so a nested `libra commit` inside the editor can run
and record its own independent operation-log entry. Only `commit` may claim the token
atomically once (a duplicate claim fails with `commit editor reentry token already claimed`,
and post-revoke reuse fails with `commit editor reentry token is not active`); non-`commit`
write commands inside the editor (such as `libra branch`) and external concurrent writers
continue to fail with `operation scope lease is already held`.

When the editor exits, the outer `commit` atomically revokes an unclaimed token or waits
with a bounded timeout (30 seconds by default) for a claimed nested `commit` to exit while
continuously holding `ScopeLease`. On timeout, the outer `commit` terminates the verified
controlled process tree (checking non-reusable process identity) and waits for exit
confirmation before failing with `timed out waiting for nested commit`. If the outer
process crashes while a nested writer is active, or if PID reuse or termination failure
prevents safe exit confirmation, exclusive lockout is preserved without signaling
unrelated processes. After the editor and any nested `commit` exit, if `HEAD`/refs, the
index, or any tracked working-tree file changed while the editor was open, the outer
`commit` aborts with `LBR-CONFLICT-002` while preserving the nested commit, its
independent operation-log entry, and all nested ref/index/worktree changes; the outer
operation-log entry's before/after snapshot does not absorb nested ref changes, and
`ScopeLease` stays held through finalization.

When `--cleanup` is not given, the `commit.cleanup` config value is used as the
default (config cascade: local repo, then global), falling back to `default`
when unset; the CLI flag always takes precedence. `core.commentChar` (read via
the local -> global -> system config cascade) controls which single-character
prefix marks comment lines under `strip` and editor-mode `default` (default
`#`; `core.commentChar=auto` is not yet implemented).

```bash
libra commit --cleanup=whitespace -F message.txt
libra commit --cleanup=strip -m "feat: add login"
libra config commit.cleanup whitespace   # default cleanup when --cleanup is omitted
libra config core.commentChar ';'        # use ';' as comment prefix for strip/editor cleanup
```

### `--dry-run`

Do not actually create the commit. A successful preview shows the commit summary
that would be produced. When refusing because there is nothing to commit, the
human preview first shows a branch-aware status snapshot (`On branch ...` plus
upstream state). `--no-status` suppresses this refusal snapshot;
`commit.status=false` also suppresses this refusal snapshot unless `--status` overrides it.
The preview does not run repository hooks or
open the commit-message editor, so no message is required and subprocesses cannot
observe or mutate a live index while `-a` is being previewed. `-v` still prints the
staged preview diff directly.

```bash
libra commit --dry-run -m "Draft commit"
```

### `--porcelain`

Print the working-tree status in machine-readable porcelain v1 format (the same as
`libra status --porcelain`: staged changes in column 1, unstaged in column 2, untracked
as `??`, untracked directories collapsed) instead of the human commit summary, mirroring
`git commit --porcelain`. Like Git, `--porcelain` **implies `--dry-run`**: it prints the
would-be-committed state and does **not** create the commit (and leaves the index
untouched, even with `-a`, which is auto-staged only for the preview). Inert under
`--json` (the JSON envelope is emitted instead).

```bash
libra commit --porcelain
```

### `--status` / `--no-status`

The commit-message editor template includes the working-tree status as
`#`-commented lines by default. `commit.status=false` disables it; `--status`
and `--no-status` explicitly override that config (last flag wins). Because the
lines are comments, the message
cleanup strips them — they are informational only and never enter the final
commit message. For a real commit, this has no effect when no editor is opened
(e.g. with `-m`). Explicit `--dry-run` also uses the setting and these toggles to
collect its preview status, independently of editor cleanup.
The editor-template status is also omitted under cleanup modes that keep comment lines
(`--cleanup=verbatim`, `--cleanup=whitespace`, and `--cleanup=scissors` — explicit
scissors keeps `#` lines above the marker), so it can never leak into the message;
it is seeded only when an editor opens and the effective cleanup strips comments
(`strip`/`default`). `-v` only truncates the appended diff — it does not force a
strip — so the status stays omitted under those modes even with `-v`.

`commit.status` uses the strict local -> global -> system cascade and accepts a
Git boolean (including numeric forms such as `0k` and `2`). When an editor status
template can be generated or `--dry-run` is explicit, an invalid value fails with
`LBR-CLI-002`,
and an unreadable local/global config store fails with `LBR-IO-001`, before `-a`,
hooks, object writes, or history updates — except a future-schema global store
(newer than this binary), which is skipped with a one-time warning (see
`LBR-CONFIG-001`). Without explicit `--dry-run`, `-m`, porcelain previews, JSON,
and non-comment-stripping cleanup bypass the key when no template can exist. An explicit
`--status` or `--no-status` bypasses the matching config read. When the status
section is enabled, failures from its `status.*` config, collection, or rendering
also preserve their stable error code and abort before the pre-commit hook,
editor, commit/tree object write, or ref update; `--no-status` bypasses that
template or preview-status path. Consequently, `--status` with an unreadable shared config store
reports the first required `status.*` key rather than `commit.status`, proving
the explicit toggle skipped the latter read. For `--dry-run -a`, the entire preview uses a task-local isolated
temporary index; the live index is never replaced, and temporary auto-stage
blobs, LFS backups, and tree objects are not persisted. Non-verbose previews
hash regular files in a 64 KiB stream and retain no payload. Auto-stage detects
tracked symlinks without following them (including dangling links and paths
matched by an LFS attribute), hashes/stores the link-target bytes, and preserves
mode `120000` in real commits and previews. Verbose previews
reserve every unique blob on the changed HEAD, already-staged, and newly auto-staged sides before it
is loaded, with limits of 32 MiB per blob, 64 MiB aggregate charged scratch, and
4,096 objects. The complete changed-object count is rejected before any storage
size batch, loose decode, or pack-index scan. Auto-stage reserves a provisional byte/count slot before reading
the worktree payload, then reconciles it by object ID, so neither staging nor
hash deduplication can bypass those limits. Scratch lives under the common
repository storage at `.libra/tmp/commit-preview` (shared by linked worktrees),
is capped at 256 MiB across concurrent runs,
and scavenges at most 32 inactive runs older than 24 hours per bounded startup
scan. A run with missing or unreadable reservation metadata fails closed instead
of being charged as zero bytes, including while its run lock is still active.
Limit failures preserve the live index/object store and advise rerunning
without verbose output. A changed blob is likewise refused before loading when
its backend cannot perform a bounded local preflight (for example, a remote-only
blob or a packed blob whose index is missing); the preview never rebuilds pack
indexes. Actual preview reads use an explicit local-only bounded-load API rather
than relying on task-local state inside the storage runtime; this path reads
existing pack indexes only and never rebuilds unrelated missing indexes. Loose and non-delta
packed objects reject an over-limit declared length before decoding the payload;
loose objects otherwise stream to the declared boundary and reject size
mismatches or bytes after the zlib stream. An oversized delta instruction declaration
is rejected before its base chain is visited; accepted packed deltas validate and charge the
complete base/instruction/result chain with bounded depth and fail closed on
malformed instructions; a batch enumerates packs once and opens each existing
index once. The batch receives the remaining aggregate budget, uses the same
4 KiB minimum per-object charge as the cache, and stops probing later pack
payloads immediately after the budget is crossed. The subsequent bounded pack
read uses an uncached delta decoder and moves its final payload, avoiding the
process-wide 200 MiB pack cache and extra full-payload clones. Rerun without
verbose output to avoid an unbounded preview load.
Dry-run and porcelain previews also skip hooks, editors,
rerere updates, and `post_commit` automation because no commit occurred.
When `status.showStash=true`, an unreadable/non-file stash ref (including a
symlink) or an unreadable/corrupt stash log aborts status template collection with `LBR-IO-001` before hooks, the
editor, or ref writes. The same fail-closed behavior applies to fresh
`status --cached` output.
Auto-stage file/LFS reads fail as
`LBR-IO-001`; preview, LFS-backup, and object writes fail as `LBR-IO-002`
instead of panicking. For a real `-a`, blob/LFS
materialization uses a streamed temporary snapshot, derives the pointer from
those exact bytes, and atomically replaces any stale or truncated backup. With
`--sync-data`, newly created shard ancestors, the temporary payload, and both
the staging and destination directories are synced around that atomic
replacement; Windows uses a write-through atomic replace because it has no
portable directory-fsync equivalent. The
objects and staged index intentionally remain if later status
collection aborts, matching the existing auto-stage-on-abort behavior.

```bash
libra commit                   # editor template includes commented status
libra config commit.status false
libra commit --status          # override commit.status=false for this commit
libra commit --no-status       # omit status for this commit
```

### `--no-gpg-sign`

Force an unsigned commit: skip Libra's vault GPG signing for this commit,
matching `git commit --no-gpg-sign`. Vault signing runs when `vault.signing` is
explicitly enabled (`vault.signing` accepts Git bool-or-int spellings such as
`true`/`yes`/`on`/`1`/`1k` and their negatives `false`/`no`/`off`/`0`) and a
vault unseal key is available. `commit.gpgSign` takes precedence over
`vault.signing` for the same invocation: `true` force-signs with the configured
signing source and `false` disables signing. `-S`/`--gpg-sign` forces signing
even when signing is configured off, and `--no-gpg-sign` suppresses signing
even when signing is configured on; when combined, the last CLI signing flag
wins. A `vault.signing` configuration read failure (`LBR-IO-001`), a
non-boolean value (`LBR-CLI-002`), or a missing unseal key (`LBR-AUTH-001`)
fails closed instead of silently committing unsigned (no commit object is
written and `HEAD` stays unchanged).

When `vault.gpg.source=imported` (set by `libra config import-gpg-key`), commit
signing uses the imported signing key instead of the generated vault key; removal
(`libra config remove-gpg-key --force`) falls back to the generated key.

```bash
libra commit --no-gpg-sign -m "message"
```

### `--fixup [(amend|reword):]<COMMIT>`

Create a fixup commit for `rebase --autosquash`:

- **`--fixup=<COMMIT>`**: creates a `fixup! <target subject>` commit. May be
  combined with one or more `-m` flags or `-F <FILE>` to append body paragraphs
  after a blank line; does not open the editor unless `-e`/`--edit` is passed.
- **`--fixup=amend:<COMMIT>`**: creates an `amend! <target subject>` commit
  seeded with the target commit's message (stripping an outer `amend! ` subject
  line so nested amends do not duplicate it), opens the editor by default
  (unless `--no-edit` is given), allows an empty tree, and commits any staged
  changes. Rejects `-m` and `-F` (`LBR-CLI-002`).
- **`--fixup=reword:<COMMIT>`**: creates a message-only `amend! <target subject>`
  commit (implies `--only` with no paths, leaving staged index changes untouched
  and allowing an empty tree) and opens the editor by default (unless
  `--no-edit` is given). Rejects `-m`/`-F`, positional pathspecs
  (`reword option of '--fixup' and path '<path>' cannot be used together`),
  `--pathspec-from-file` (`reword option of '--fixup' and '--pathspec-from-file' cannot be used together`),
  `--patch`/`--interactive`/`--all`/`--include`/`--only`
  (`reword option of '--fixup' and '--patch/--interactive/--all/--include/--only' cannot be used together`),
  and in-progress merges (`You are in the middle of a merge -- cannot reword.`).

Unknown `--fixup=<prefix>:<commit>` prefixes and combinations with `--squash`,
`-C`, or `-c` fail with `LBR-CLI-002`.

```bash
libra commit --fixup HEAD~1
libra commit --fixup HEAD~1 -m "extra context"
libra commit --fixup=amend:HEAD~1
libra commit --fixup=reword:HEAD~1
```

### `--squash <COMMIT>`

Create a squash commit whose message starts with `squash! <target subject>`.
May be combined with `-m` (repeatable), `-F <FILE>`, `-C <COMMIT>`, or
`-c <COMMIT>`. When `-C`/`-c` receives the exact same raw commit-spec string as
`--squash`, only the `squash! ` prefix is prepended so the target subject is
not duplicated (matching Git); otherwise `squash! <target subject>\n\n` is
prepended before the body. Without `-m`/`-F`/`-C`/`--no-edit` (or whenever
`-c` is given), the editor opens with the seeded message and writes back edited
changes. Mutually exclusive with `--fixup` (`LBR-CLI-002`).

```bash
libra commit --squash abc1234
libra commit --squash abc1234 -m "why this should be squashed"
```

### `-C <COMMIT>`, `--reuse-message <COMMIT>`

Reuse the commit message and author metadata (name, email, author date, and
timezone) from the specified commit. The new commit still receives the current
committer identity/date, or `GIT_COMMITTER_*` overrides when set.

```bash
libra commit -C HEAD~1
```

### `-c <COMMIT>`, `--reedit-message <COMMIT>`

Reuse the commit message and author metadata from the specified commit, then
open the editor to edit the message. If no editor is configured, the command
uses the reused message unchanged.

```bash
libra commit -c HEAD~1
```

### `--trailer <TRAILER>`

Add a trailer line to the commit message. Can be specified multiple times.

```bash
libra commit -m "Add feature" --trailer "Reviewed-by: Jane Doe"
```

### `--no-agent-trailer`

When `agent.commit_trailer=true`, skip only automatic `Libra-Agent-Session`
message trailers for this invocation. Local association and its fail-closed
catalog, scope, cap and lease checks still run. This flag does not delete
user-provided or inherited message text. When the setting is false, the flag
has no effect.

```bash
libra commit --no-agent-trailer -m "Keep association local"
```

### `--reset-author`

`--amend --author=<ident>` replaces only the author name/email and preserves
the amended commit's original author date and timezone unless `--date` is given.
When amending, `--reset-author` instead resets the author to the current author
identity and date. Current author identity/date
honors `GIT_AUTHOR_*` and `--date` as described above. `--reset-author` is accepted
only with `-C`, `-c`, or `--amend`, or while concluding a stopped cherry-pick; it
cannot be combined with `--author`. During a stopped cherry-pick, a plain `commit`
(including `--no-edit`) seeds the picked commit's message.

```bash
libra commit --amend --reset-author --no-edit
```

## Common Commands

```bash
libra commit -m "Add new feature"
libra commit -m "feat: add login" --conventional
libra commit --amend
libra commit --amend --no-edit
libra commit -a -m "Fix typo"
libra commit -F message.txt
libra commit --date "2026-07-09 10:00:00 +0800" -m "Backdated author date"
libra commit -s -m "Add feature"
libra commit --allow-empty -m "Trigger CI"
libra commit --dry-run -m "Draft commit"
libra commit --fixup HEAD~1
libra commit -C HEAD~1
libra commit -m "Add feature" --trailer "Reviewed-by: Jane Doe"
libra commit --json -m "Add feature"
```

## Human Output

Default human mode writes the commit summary to `stdout`.

Normal commit:

```text
[main abc1234] Add new feature
 2 files changed (new: 1, modified: 1, deleted: 0)
```

When `--author` (or reused author metadata) differs from the committer identity by name or
email, the summary adds ` Author: Name <email>` before the file statistics. When `--date`
is used, or `-C`/`-c`/`--amend` reuses an author without `--reset-author`, it also adds
` Date: <Git default author date>` in the author's own timezone offset. `--json` and
`--quiet` do not emit these lines.

Root commit:

```text
[main (root-commit) abc1234] Initial commit
 1 file changed (new: 1, modified: 0, deleted: 0)
```

The file counts are computed from the committed tree against its first parent
(or an empty tree for a root commit), so they always describe the commit range
rather than a separate status snapshot. `--quiet` suppresses all `stdout` output.

## Structured Output

`libra commit` supports the global `--json` and `--machine` flags.

- `--json` writes one success envelope to `stdout`
- `--machine` writes the same schema as compact single-line JSON
- both suppress hook stdout/stderr (piped instead of inherited)
- `stderr` stays clean on success unless a completed local commit leaves a
  durable cloud object-index repair warning or a local agent
  association/configuration warning (described below)

Example:

```json
{
  "ok": true,
  "command": "commit",
  "data": {
    "head": "main",
    "branch": "main",
    "commit": "abc1234def5678901234567890abcdef12345678",
    "short_id": "abc1234",
    "subject": "Add new feature",
    "root_commit": false,
    "amend": false,
    "files_changed": {
      "total": 2,
      "new": 1,
      "modified": 1,
      "deleted": 0
    },
    "signoff": false,
    "conventional": null,
    "signed": true
  }
}
```

Root commit:

```json
{
  "ok": true,
  "command": "commit",
  "data": {
    "head": "main",
    "branch": "main",
    "commit": "abc1234def5678901234567890abcdef12345678",
    "short_id": "abc1234",
    "subject": "Initial commit",
    "root_commit": true,
    "amend": false,
    "files_changed": {
      "total": 1,
      "new": 1,
      "modified": 0,
      "deleted": 0
    },
    "signoff": false,
    "conventional": null,
    "signed": true
  }
}
```

Amend:

```json
{
  "ok": true,
  "command": "commit",
  "data": {
    "head": "main",
    "branch": "main",
    "commit": "def5678abc1234901234567890abcdef12345678",
    "short_id": "def5678",
    "subject": "Amended message",
    "root_commit": false,
    "amend": true,
    "files_changed": {
      "total": 1,
      "new": 0,
      "modified": 1,
      "deleted": 0
    },
    "signoff": false,
    "conventional": null,
    "signed": true
  }
}
```

### Schema Notes

- `head` is the branch name or `"detached"` for backward compatibility
- `branch` is `null` when HEAD is detached; `Some(name)` otherwise
- `conventional` is `true` when `--conventional` was passed and validation succeeded; `null` when not requested
- `signed` is `true` when vault signing is enabled and the commit was GPG-signed
- `signoff` is `true` when `-s` / `--signoff` appended a `Signed-off-by` trailer

## Design Rationale

### `--conventional` flag for conventional commits

Git has no built-in support for commit message format validation; teams rely on external
tools like commitlint, husky, or CI checks to enforce Conventional Commits. Libra provides
first-class `--conventional` validation directly in the commit command. This serves two
purposes: (1) it gives immediate feedback at commit time rather than delayed feedback in CI,
and (2) it enables AI agents (which generate commit messages programmatically) to validate
their output without external tooling. The flag is opt-in rather than mandatory, respecting
teams that use different commit message conventions.

### Built-in vault key ready for opt-in signing

In Git, commit signing requires configuring `user.signingkey`, `gpg.program`, and
`commit.gpgSign` -- a multi-step process that most developers skip. Libra's vault
automatically generates and manages a PGP signing key at repository initialization, while
leaving commit signing disabled by default (`vault.signing` unset, matching Git's unsigned
default). Users can opt in via `commit.gpgSign=true`, explicit `vault.signing=true`, or
per-commit `-S`/`--gpg-sign` (precedence: last CLI signing flag > `commit.gpgSign` >
explicit `vault.signing=true` > unsigned).

### `--disable-pre` flag

The `--disable-pre` flag skips only the pre-commit hook while still running the message and
post-operation hooks. This is more granular than `--no-verify`, which skips all repository hooks. The use case
is when a developer trusts the commit message validation (e.g., conventional commit checks
via commit-msg hook) but wants to skip expensive pre-commit checks (e.g., full test suite,
large linter runs) during rapid iteration. This separation of concerns is intentional: the
commit message is part of the permanent record and should be validated even during quick
iterations.

### `--no-verify` to skip hooks

For cases where all hook validation needs to be bypassed (e.g., emergency fixes, WIP commits),
`--no-verify` skips every `.libra/hooks` lifecycle hook plus commit-message validation.
The flag name follows Git's convention, while Libra's additional post-hook bypass is
documented explicitly because post hooks are otherwise advisory.

## Parameter Comparison: Libra vs Git vs jj

| Parameter / Flag | Git | jj | Libra |
|---|---|---|---|
| Commit with message | `git commit -m "msg"` | `jj commit -m "msg"` | `libra commit -m "msg"` |
| Commit from file | `git commit -F file` | N/A | `libra commit -F file` |
| Amend last commit | `git commit --amend` | `jj describe` (edits working copy commit) | `libra commit --amend` |
| Amend without edit | `git commit --amend --no-edit` | `jj describe --no-edit` | `libra commit --amend --no-edit` |
| Auto-stage tracked | `git commit -a` | N/A (automatic tracking) | `libra commit -a` |
| Allow empty commit | `git commit --allow-empty` | `jj commit --allow-empty` | `libra commit --allow-empty` |
| Signoff trailer | `git commit -s` / `--signoff` | N/A | `libra commit -s` / `--signoff` |
| GPG / SSH sign commit | `git commit -S` (`gpg.program` / `gpg.format=ssh`) | N/A (no signing) | Opt-in (`-S`, `commit.gpgSign=true`, or `vault.signing=true`); supports vault PGP, external `gpg.program`, and `gpg.format=ssh` |
| Override author | `git commit --author="..."` | N/A | `libra commit --author="..."` |
| Author date | `git commit --date=<date>` | N/A | `libra commit --date <date>` |
| Conventional check | External tool (commitlint) | N/A | `libra commit --conventional` |
| Skip pre-commit only | N/A | N/A | `libra commit --disable-pre` |
| Skip all hooks | `git commit --no-verify` | N/A | `libra commit --no-verify` |
| Fixup commit | `git commit --fixup=[(amend\|reword):]<commit>` | N/A | `libra commit --fixup=[(amend\|reword):]<commit>` |
| Patch / interactive staging | `git commit -p` / `--interactive` | `jj split` / `jj commit -i` | `libra commit -p` / `--interactive` |
| Pathspecs from file | `git commit --pathspec-from-file=<file> [--pathspec-file-nul]` | N/A | `libra commit --pathspec-from-file=<file> [--pathspec-file-nul]` |
| Squash commit | `git commit --squash=<commit>` | `jj squash` | `libra commit --squash=<commit>` |
| Reuse message + author | `git commit -C/-c <commit>` | N/A | `libra commit -C/-c <commit>` |
| Interactive message | `git commit` (opens editor) | `jj commit` (opens editor) | `libra commit` / `libra commit -e` (opens editor) |
| Verbose diff in editor | `git commit -v` | N/A | `libra commit -v` |
| Status in editor template | default on; `commit.status` / `--[no-]status` | N/A | default on; `commit.status` / `--[no-]status` |
| Reset author date | `git commit --reset-author` | N/A | `libra commit --reset-author` |
| Cleanup mode | `git commit --cleanup=<mode>` | N/A | `libra commit --cleanup=<mode>` |
| Trailer | `git commit --trailer="..."` | N/A | `libra commit --trailer="..."` |
| Omit automatic agent trailer | N/A | N/A | `libra commit --no-agent-trailer` (CX-23 development) |
| Structured JSON output | N/A | N/A | `--json` / `--machine` |
| Error hints | Minimal | Minimal | Every error type has an actionable hint |

## Error Handling

Every `CommitError` variant maps to an explicit `StableErrorCode`.

A terminal background `object_index` error does not roll back an already
advanced commit and does not turn its JSON success envelope into a contradictory
fatal result. Libra retains the exact missing rows in atomic repair markers,
warns on stderr, and retries them before the next schema-aware repository
command. `cloud sync` fails closed if repair is still impossible. With
`--exit-code-on-warning`, the completed commit returns exit 9 / `LBR-WARN-001`;
rerunning `commit` is neither required nor useful.
The foreground queue drain is asynchronous and bounded to 60 seconds. On budget
expiry the already-created markers remain retryable and the completed commit is
reported with a warning; marker-retirement failures also trigger that warning
and `--exit-code-on-warning` behavior. Each queued update retains the invocation
that created it, so a late failure cannot make a later embedded command warn or
return exit 9. Task-local pending accounting likewise prevents a concurrent
direct storage caller from extending this command's drain wait. Repair
work uses a separate bounded FIFO lane from direct-library indexing, so a
pre-existing direct backlog cannot consume the command's 60-second budget.
Repair
processes bounded pages; an oversized queue advances over
successive commands instead of becoming permanently stuck. Replay and queued
writers share a process-crash-safe ownership lock from a bounded 65,536-shard
OID namespace through row update and
marker retirement, so a delayed writer cannot recreate a row after destructive
agent cleanup has consumed that marker. Marker publication also takes a
repository-wide generation fence; destructive cleanup revalidates its exact
candidate OIDs while holding that fence through the prune transaction. With
`--sync-data`, retiring a marker fsyncs its parent directory.

| Scenario | Error Code | Exit | Hint |
|----------|-----------|------|------|
| Unresolved index conflicts | `LBR-CONFLICT-001` | 128 | Resolve and stage files with `libra add`; stage deleted conflicts with `commit -a` only when all tracked changes are intended |
| Index corrupted | `LBR-REPO-002` | 128 | "the index file may be corrupted; try 'libra status' to verify" |
| Index object missing or wrong type | `LBR-REPO-002` | 128 | "run 'libra fsck' to inspect missing or mistyped objects" |
| Failed to save index | `LBR-IO-002` | 128 | -- |
| Nothing to commit (clean) | `LBR-REPO-003` | 1 | "use 'libra add' to stage changes" |
| Nothing added (untracked only) | `LBR-REPO-003` | 1 | "use 'libra add' to track files" |
| No changes added (unstaged tracked) | `LBR-REPO-003` | 1 | "use 'libra add' and/or 'libra commit -a'" |
| Nothing to commit (no tracked) | `LBR-REPO-003` | 1 | "create/copy files and use 'libra add' to track" |
| Author identity missing | `LBR-AUTH-001` | 128 | "run 'libra config user.name ...' and 'libra config user.email ...'" |
| No commit to amend | `LBR-REPO-003` | 128 | "create a commit before using --amend" |
| Amend merge commit | `LBR-REPO-003` | 128 | "create a new commit instead of amending a merge commit" |
| Invalid author format | `LBR-CLI-002` | 129 | "expected format: 'Name <email>'" |
| Invalid author/committer date | `LBR-CLI-002` | 129 | Supported date formats |
| Invalid `commit.status` | `LBR-CLI-002` | 129 | Fix the offending config value |
| Invalid `agent.commit_trailer` value | `LBR-CLI-002` | 129 | Set `libra config agent.commit_trailer true` or `false` |
| Agent association catalog/scope/cap/lease refused before ref update | `LBR-REPO-003` | 128 | Run `libra agent doctor`; close or inspect old sessions if more than 64 qualify, or renew the workspace lease |
| `commit.status` config unreadable | `LBR-IO-001` | 128 | Repair the local/global config store |
| Message file unreadable | `LBR-IO-001` | 128 | -- |
| Empty commit message | `LBR-REPO-003` | 128 | "use -m to provide a commit message" |
| Tree creation failed | `LBR-INTERNAL-001` | 128 | Issues URL |
| Object storage failed | `LBR-IO-002` | 128 | When the cause is cloud object-index marker registration, the canonical message applies: payloads were stored safely, no paths were staged, and a direct retry reuses them without lock-file cleanup; lock timeouts name the holder and lock files must never be deleted |
| Parent commit missing | `LBR-REPO-002` | 128 | "the parent commit is missing or corrupted" |
| HEAD update failed | `LBR-IO-002` | 128 | -- |
| Blocking repository hook failed | `LBR-REPO-003` | 128 | "use --no-verify to bypass repository hooks" |
| Conventional commit invalid | `LBR-CLI-002` | 129 | "see https://www.conventionalcommits.org for format rules" |
| Vault signing failed | `LBR-AUTH-001` | 128 | "check vault configuration with 'libra config --list'" |
| Auto-stage source read/hash failed | `LBR-IO-001` | 128 | Check the named working-tree file |
| Auto-stage preview/object/LFS write failed | `LBR-IO-002` | 128 | Check space and permissions for the named target |
| Staged changes computation | `LBR-REPO-002` | 128 | "failed to compute staged changes" |
| Commit completed but cloud index repair remains pending, with `--exit-code-on-warning` | `LBR-WARN-001` | 9 | Fix the reported database/marker error; any next repo command retries the exact rows |
| Commit completed but local agent link failed, with `--exit-code-on-warning` | `LBR-WARN-001` | 9 | Preserve the commit, journal and session; run `libra agent doctor --repair` in the same worktree; do not amend only to retry |

## Compatibility Notes

- `libra commit` opens the editor to compose the message when no `-m`/`-F`/`-C` source is given (and `--no-edit` is absent), and `-e`/`--edit` always opens it. The editor is resolved as `$GIT_EDITOR` → `core.editor` → `$VISUAL` → `$EDITOR` → `vi`. An explicitly configured editor runs even without a TTY; the `vi` fallback requires an interactive terminal. Without a TTY and without a configured editor, a commit needing a message aborts (it never hangs).
- `-v`/`--verbose` appends the staged diff to the editor template (below a `# ----- >8 -----` scissors line); the diff is stripped on save and never enters the commit message. When no editor is opened, `-v` prints the staged diff to stderr.
- jj does not have a traditional `commit` command with staging; `jj commit` finalizes the working copy commit
- `--fixup` and `--squash` are supported (autosquash markers); `--cleanup=<mode>` controls comment/scissors stripping
- Vault signing replaces the external keyring; `commit.gpgSign` is honored while `user.signingkey` remains vault-managed
- Change identity is stored in the sidecar projection (`change_identity`/`change_revision`); Libra does not write a `change-id` commit header. Existing headers are import-compatible metadata only.
- `-p`/`--patch` and `--interactive` are supported on an isolated temporary index (`-i` remains `--include`, matching Git); other deferred D15 interactive commands (`add -i`, `stash -p`) still fail with `LBR-UNSUPPORTED-001`.
- **Post-commit automatic maintenance:** After a successful non-preview commit, `libra commit` releases its command-level shared maintenance lock and workspace lease, then evaluates Git's enable rule (`maintenance.auto` boolean when set; otherwise enabled iff `gc.auto` is unset or `> 0`) and spawns `libra maintenance run --auto (--quiet|--no-quiet) (--detach|--no-detach)` traced via `GIT_TRACE2_EVENT` (`child_start` with `argv[0] == "git"` and matching `child_exit`). `--quiet` / `-q` (or `--machine`) passes `--quiet`, otherwise `--no-quiet`; `maintenance.autoDetach` takes precedence over `gc.autoDetach`, falling back to `gc.autoDetach` when unset and defaulting to `--detach` when both are unset. Under `--detach`, `commit` waits only for the launcher subprocess to return and does not wait for the detached background worker. Maintenance execution errors and subprocess spawn failures (recorded as `child_exit` with `code: -1` in `GIT_TRACE2_EVENT`) never fail or roll back an already-written commit. Preview modes (`--dry-run`, `--porcelain`, `--short`, `--long`) never trigger automatic maintenance. Set `LIBRA_NO_AUTO_MAINTENANCE=1` to disable post-commit automatic maintenance explicitly; it is also suppressed automatically when `NEXTEST_RUN_ID` is set in the environment.

## Issue #477 notes

concludes an in-progress merge with a two-parent commit
no changes added to commit (use "libra add" and/or "libra commit -a")
remaining unsupported interactive options fail with `LBR-UNSUPPORTED-001`
records a commit whose message is empty


> `clone --separate-git-dir` pointer layout: when `<worktree>/.libra` is a `gitdir:`
> pointer file, this command is refused with `LBR-UNSUPPORTED-001` before any index,
> `HEAD` or ref write. Only `status`, `log`, `cat-file`, the no-argument `branch`
> listing, `alternates list`, `clone`, `upgrade`, `ui`, `login`, `whoami`, `logout` and
> `completions` run in that layout.

commit rejects -m with fixup amend or reword and unknown prefixes.

Operation snapshots treat tracked paths with a symlink leading component as absent instead of following the link; a final symlink is hashed from its target bytes.


## Repository Hooks & Signature Verification (Wave AC `CSN-06`, `CSN-10`)

- Repository hooks resolve in sandboxed `core.hooksPath` -> `.libra/hooks` -> `.git/hooks` precedence (empty `core.hooksPath` disables hooks without fallback), export `GIT_EDITOR`, stage `$1` atomically, and align `--no-verify` with Git (skipping `pre-commit` and `commit-msg` while still running `prepare-commit-msg`; use `LIBRA_NO_HOOKS=1` to skip all hooks). See [Repository hooks](repository-hooks.md).
- Signed commits can be verified directly with [`libra verify-commit`](verify-commit.md) or displayed with [`libra log --show-signature`](log.md) / [`libra show --show-signature`](show.md).

## Wave AD Notes (`DFP-04`, `SAA-05`)

- Post-commit summary output excludes rewrite summary lines, matching Git (`t7524`; `DFP-04`).
- When concluding a conflicted [`libra revert`](revert.md) via `libra commit -a` (without `-m`/`-F`), `commit` uses the seeded `MERGE_MSG` default revert message (`SAA-05`).
## Wave AE Notes (`CSN-05`, `CSN-07`, `CSN-08`, `CSN-11`, `CSN-12`)

- Aligns untouched-template detection with Git's `rest_is_empty` semantics so a template plus only a `Signed-off-by:` trailer is rejected as an empty/untouched commit message (`TC-0993`; `CSN-05`).
- `--date` accepts raw `@<unix> <+HHMM>` timestamps (`TC-2288`) and remaining Git approxidate forms (`CSN-07`).
- Supports `--dry-run -p` and interactive preview modes (`TC-0917`; `CSN-08`).
- Rejects empty-body `amend!` fixup commits unless `--allow-empty-message` is explicitly passed (`TC-0966`, `TC-0967`; `CSN-11`).
- Runs the `prepare-commit-msg` hook properly with `-t`/`--template` and preserves unchanged-editor checks under default cleanup (`TC-1001`; `CSN-12`).
## Wave AF Notes (`CSN-09`, `CSN-13`)

- **`commit-msg` hook (`CSN-09` / `#778`)**: executes repository `commit-msg` hooks (`core.hooksPath` -> `.libra/hooks` -> `.git/hooks`), preserves message rewrites, respects `--no-verify`, gracefully skips unreadable global config, and fails closed on corrupt local config across SQLite and Redb.
- **Scissors cleanup parity (`CSN-13` / `#982`)**: supports column-0 scissors markers, explicit `-F <file> --cleanup=scissors` without `-e`, and 4-line `MERGE_MSG` / `SQUASH_MSG` scissors cut-line blocks honoring `core.commentChar`.

## Wave AH Notes (`CSN-04`, `GIC-02`)

- **`i18n.commitEncoding` support (`CSN-04` / `#762`)**: when configured to a non-UTF-8 encoding (e.g. `ISO-8859-1`), stores raw encoded commit bytes with an `encoding <charset>` header without emitting a spurious UTF-8 warning; preserves the single UTF-8 warning when unset or UTF-8 (`TC-0757`/`0758`/`0792`).
- **Cascaded `trailer.*` configuration (`GIC-02` / `#557`)**: honors `trailer.ifexists`, `trailer.where`, `trailer.ifmissing`, `trailer.separators`, and per-token `trailer.<token>.{key,ifexists,ifmissing,where,command}` across `-c` and persistent scopes (`TC-0971..TC-0984`).
