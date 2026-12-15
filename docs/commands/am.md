# `libra am`

Apply one or more plain-text `format-patch` mail files as commits. The files
are processed in the order given, preserving each mail's subject/body, author,
and `Date:` metadata while using the current Libra identity as committer.

## Synopsis

```text
libra am [-3 | --3way | --no-3way] [-p<n>] [-C<n>] [--directory=<dir>]
         [-q | --quiet | --no-quiet] [-s | --signoff | --no-signoff]
         [--whitespace=<action>] [--quoted-cr=<action>] [--empty=<stop|drop|keep> | --allow-empty] [<patch|mbox|->...]
libra am [-q | --quiet | --no-quiet] [--signoff | --no-signoff] --continue
libra am [-3 | --3way | --no-3way] [-q | --quiet | --no-quiet] [--signoff | --no-signoff] --retry
libra am [-q | --quiet | --no-quiet] --skip
libra am --abort
```

## Behavior

A new series starts from a local branch (including unborn) or a detached HEAD
with no staged or tracked working-tree changes. Unrelated untracked files are
preserved, but any existing non-index path that a mail would touch—including an
ignored path—is rejected before sequencer state is saved. The aggregate mail
input is limited to 64 MiB and 10,000 mails; file inputs must be regular files
(directories, FIFOs, and special devices are rejected without blocking).

Each input may be a single mail or an mbox: a file (or standard input) whose
first line is an mbox `From ` envelope line is split into its messages and
applied in order. The envelope test is ctime-shaped (an `hh:mm:ss` time
token followed by a 4-digit year, trailing timezone tokens allowed), so
commit-message prose like `From my reading of RFC 9110` never splits a
mail, and body content — including `>From ` quoting — is preserved
byte-for-byte like git's default (mboxo) reading. When no `<patch>` arguments
are supplied on start (or when `-` is given, at most once), `am` reads one mail
or mbox from standard input; the full mail content is persisted in the sequencer
state, so `--continue` / `--skip` / `--abort` never re-read standard input and
work identically to file-sourced series.
Multi-message sources are position-labelled `<source>#<n>` in output and
state.

Before writing, patches pass through the shared `apply` preprocessing pipeline:
quoted-prefix header normalization (`"a/"...`, `"b/"...`), verified SVN empty
deletion metadata projection, hunk validation, optional `--whitespace=fix` on
added lines (stripping trailing whitespace, fixing spaces before tabs in
leading indentation, and dropping newly added blank lines at EOF while leaving
context lines intact), `-p<n>` stripping (default `1`) followed by normalized
`--directory=<dir>` projection, and path-safety checks. `-C<n>` configures the
minimum number of surrounding context lines required before and after each hunk
change (`-C0` allows bounded zero-outer-context matching while still rejecting
mismatched deleted lines, out-of-bounds insertions, and empty-change hunks).
These options persist in the sequencer state for the entire series.

Beyond plain text diffs, mails may carry git extended sections: `GIT
binary patch` payloads (both `literal` and `delta`, decoded from base85 +
zlib with bounded inflation), `rename from`/`rename to` (with or without
content hunks — the source deletion and the destination are staged in the
same commit), `copy from`/`copy to`, and mode-only `old mode`/`new mode`
changes (the executable bit is applied to the worktree and staged
directly). Every extended target passes the same path-safety checks.

The mail parser accepts UTF-8 messages with `7bit`, `8bit`, `binary`,
quoted-printable, or base64 transfer encoding — single-part `text/plain`,
or MIME multipart containers (`multipart/mixed`/`alternative`, nested up
to a bounded depth): parts are split on the declared boundary, every
supported text part (`text/plain`, `text/x-patch`, `text/x-diff`) is
decoded with its own transfer encoding and concatenated in order, HTML
alternatives and binary attachments are skipped, and a multipart mail
with no supported text part fails closed. `format-patch --attach` output
therefore applies directly. With `--quoted-cr=strip` (or `mailinfo.quotedCr=strip`
following the strict `local -> global -> system` cascade, CLI taking precedence),
quoted carriage returns ending transfer-decoded (`quoted-printable` and `base64`)
CRLF lines are stripped while keeping LF and any embedded standalone CR bytes;
when unset, Libra retains transfer-decoded CRLF verbatim without extra stderr
warnings (an intentional divergence from Git's default `warn`, tracked under
`DEFER-AM-01`; other explicit `--quoted-cr` / `mailinfo.quotedCr` values such as
`warn` and `nowarn` fail closed before claiming sequencer state). It reads `From:`,
`Date:`, and `Subject:`, removes a leading `[PATCH ...]` subject marker, honors
the standard in-body `From:` override, and extracts the text `diff --git`
section after the `---` separator. UTF-8/US-ASCII RFC 2047 `B` and `Q` encoded
words are decoded.

Every target is checked against absolute paths, empty/`.`/`..` components, NUL
bytes, `.libra/`, and existing symlink path components. All files in one mail are test-applied before
the first write. File replacements use atomic rename and content patches retain
the existing permission bits.

Sequencer state is saved before worktree writes, recording explicit branch vs
detached HEAD identity (legacy branch payloads remain readable). Each successful
commit moves the active branch (or the current worktree's detached HEAD without
creating or rewriting any branch ref), writes its reflog, and advances or clears
the `am` position in one transaction. Resume, skip, and abort reject a mismatched
branch/detached HEAD identity; continue and skip reject a HEAD that moved outside
the sequencer, and `--abort` refuses to discard descendant commits created after
`am` paused (both on branches and on a detached HEAD). If interruption occurs
after state is saved but before the current mail writes anything—including
between two commits—`--continue` retries that mail. `--abort` resets the original
HEAD tip, index, and tracked worktree, and also removes a new-file target left by
an interruption before it was staged.

## Hooks

The applypatch hook family runs from `.libra/hooks` through the
sandboxed repository-hook runner (same contract as the commit hooks;
`LIBRA_NO_HOOKS=1` bypasses):

- `applypatch-msg <msg-file>` — before any worktree write. The proposed
  commit message is written to the worktree's `COMMIT_EDITMSG` (the one
  writable hook file); the hook may edit it in place, and a non-zero
  exit refuses the mail with the series left resumable.
- `pre-applypatch` — after the worktree write and staging, before the
  commit; a non-zero exit pauses the series with the changes staged.
  It also gates the resolved `--continue` commit (Git's `--resolved`
  semantics); `applypatch-msg` does not re-run there.
- `post-applypatch` — after the commit; advisory (failures warn, never
  fail the applied mail).

## Conflict recovery

With `-3`/`--3way` (or `am.threeWay = true` when no explicit `--3way`/
`--no-3way` is passed; last flag wins), a text patch that does not apply falls
back to a three-way merge: the base is the `index` header's old blob resolved
from the local object store (abbreviated ids resolve only when unambiguous),
theirs is the patch applied to that base, ours is the current content. A clean
merge applies silently; a conflicting one writes `<<<<<<<` markers into the
worktree, records unmerged index stages `1`/`2`/`3` (base/ours/theirs) alongside
any cleanly applied files, and pauses the series (resolve, stage, `--continue`).
A base that is not locally present keeps the plain refusal — the three-way
fallback never fabricates content. The resolved `am.threeWay` / `-3` /
`--no-3way` choice persists in the saved series state, so subsequent config
changes do not alter an in-progress series. `am.threeWay` follows the strict
local -> global -> system configuration cascade with case-insensitive keys and
Git boolean/integer parsing (rejecting invalid or empty values before claiming
state, propagating local/global read errors, skipping future-schema global DBs
with a warning, and skipping unreadable system DBs).

Without `-3` (or with `--no-3way`), when a patch does not apply the command
leaves the current HEAD unchanged and keeps the series resumable:

1. resolve the affected paths manually;
2. stage only paths named by the current patch with `libra add`;
3. run `libra am --continue`.

Use `--retry` (optionally with `-3`/`--3way` or `--no-3way` as a one-shot
override for the current mail without mutating the saved series policy) to
retry the current patch when the session paused without conflict markers and
both the index and working tree are pristine. `--retry` refuses fail-closed
before any write or hook invocation if there is no session, HEAD/branch identity
drifted, the session paused in conflict, any unmerged/staged/unstaged tracked
change exists, any untracked path collides with a patch target, or index/target
inspection fails — it never runs `reset --hard` or deletes untracked files.
Use `--skip` to discard the current patch and continue with the next one, or
`--abort` to discard the entire series and restore the pre-`am` state.

**Unborn-start `--abort`:** When `am` started on an unborn branch and paused either on the first mail (with `HEAD` still missing) or on a later mail, `--abort` has no pre-`am` tip to reset to (Git's missing `ORIG_HEAD` path). It resets the index and tracked worktree to the empty tree, deletes any branch ref created by earlier applied mails, keeps `HEAD` symbolic on that branch (so it remains or returns to unborn), preserves unrelated untracked files, and clears the `am` sequencer state. On SQLite, the branch-ref delete and sequencer clear run in one write transaction; a concurrent branch move before the delete is re-checked and refused with `LBR-REPO-003`, leaving the moved branch and session intact. If `HEAD` is present and is not the paused tip (for example the user committed after the first mail failed), `--abort` refuses with the existing `LBR-REPO-003` protection and two unborn-specific hints instead of deleting the user commit; save it on another branch first (unlike Git, which warns and clears `am` state without resetting). `--continue`/`--skip` after an unborn-start pause remain unsupported (DEFER-SA-20); use `--abort` to exit, and run `libra am --abort` before downgrading Libra while an unborn-start `am` session is paused.

## Line-ending comparison

The clean-worktree preflight honors explicit `text`/`eol` rules, so an equivalent CRLF representation does not prevent applying a mail patch. Actual unstaged changes and existing sequence/conflict state retain their normal protection. `text=auto` uses the same comparison with binary detection and protection for historical CRLF index content. See [add](add.md) for `--renormalize`, bounded index evidence reads and remaining configuration limits.

## Options

| Option | Meaning |
|---|---|
| `-3`, `--3way` | Enable three-way fallback using `index` header base blobs (overrides `am.threeWay` and earlier `--no-3way`; persists for the series). |
| `--no-3way` | Disable three-way fallback, overriding `am.threeWay = true` and earlier `-3`/`--3way`. |
| `-p <n>` | Strip `<n>` leading path components (`strip path components`, default `1`); persisted across target discovery, state reload, prepare, and three-way lookup. |
| `-C <n>` | Require at least `<n>` surrounding context lines before and after each hunk change (non-negative integer; `-C0` performs bounded matching and still rejects mismatched deletions or out-of-bounds insertions). |
| `--directory=<dir>` | Prepend normalized relative `<dir>` to all targets after `-p<n>` stripping (rejects absolute paths and leading `../` escapes). |
| `-q`, `--quiet` | Suppress `Applying:` progress messages. Combines last-one-wins with `--no-quiet` across both root (`libra -q am --no-quiet`) and subcommand (`libra am --no-quiet -q`) positions. |
| `--no-quiet` | Restore `Applying:` progress messages when `-q`/`--quiet` appeared earlier (including on `--continue`/`--retry`/`--skip`). Does not override `--machine` (NDJSON stays single-line). |
| `-s`, `--signoff` | Append a committer `Signed-off-by` sign-off trailer (deduplicating an identical trailing line). On `--continue`/`--retry`, applies as a one-shot override to the current mail only. |
| `--no-signoff` | Do not append a `Signed-off-by` sign-off trailer (overrides earlier `-s`/`--signoff`, or disables sign-off for the current mail on `--continue`/`--retry`). |
| `--whitespace=<action>` | Control whitespace handling for added lines through the shared `apply` pipeline (`nowarn`, `warn`, `fix`, `strip`, `error`, or `error-all`; Wave AD `SAA-01`). |
| `--quoted-cr=<action>` | Control handling of transfer-decoded (`quoted-printable`/`base64`) CRLF line endings (`nowarn`, `warn`, or `strip`; overrides `mailinfo.quotedCr`; Wave AD `SAA-01`). |
| `--empty=<stop\|drop\|keep>` | Control how empty or patchless mails are handled (`stop`, `drop`, or `keep`; last wins with `--allow-empty`; Wave AD `SAA-01`). |
| `--allow-empty` | Record an empty or patchless mail as an empty commit (aliases `--empty=keep` on start, or records a paused empty mail on resume; Wave AD `SAA-01`). |
| `--continue` | Commit the fully staged resolution and continue. Unstaged current-patch paths, unrelated tracked changes, unresolved index entries, an empty resolution, or staged unrelated paths are rejected. A pristine recovery state retries the current mail. |
| `--retry` | Safely retry the current patch when paused without conflicts and the index/working tree are pristine (mutually exclusive with patch arguments, `--continue`, `--skip`, `--abort`). Accepts one-shot `-3`/`--3way`/`--no-3way` without altering persisted series config. |
| `--skip` | Reset the current patch and continue with the remaining mails. |
| `--abort` | Restore the original HEAD tip, index, and tracked worktree and clear the sequencer. |
| `--json` / `--machine` | Emit the action, applied source files/subjects/commit IDs, and optional restored HEAD in the standard envelope (`--machine` forces quiet NDJSON and cannot be disabled by `--no-quiet`). |

## Examples

```bash
# Generate and replay a series
libra format-patch -o outgoing origin/main..HEAD
libra switch target
libra am outgoing/0001-*.patch outgoing/0002-*.patch

# Pipe a whole series as one mbox via standard input
libra format-patch --stdout origin/main..HEAD | libra am

# Strip path components, limit context lines, target a directory, sign off, and fix whitespace
libra am -p2 -C1 --directory=sub --signoff --whitespace=fix series.mbox

# Resolve a stopped patch
$EDITOR src/lib.rs
libra add src/lib.rs
libra am --continue

# Cancel the complete series
libra am --abort
```

## Current limitations

This is not yet full Git `am` parity. It does not expose Git's wider
flag set (`--keep`, `--scissors`, `--empty`, and others), `--whitespace`
currently accepts only `fix`, and `--quoted-cr` / `mailinfo.quotedCr` currently
accepts only `strip` (retaining decoded CRLF without warning when unset rather
than Git's default `warn`).
The shared parser is also available as the standalone
[`libra mailinfo`](mailinfo.md) command.

am applies mail series to an unborn branch.


## Charset Decoding & NUL Diagnostics (Wave AC `SAA-02`)

- `am` decodes general ICONV/WHATWG charsets via `encoding_rs` for raw 8-bit bodies and RFC 2047 headers (preserving exact Latin-1 `U+0000..=U+00FF` mapping and failing closed on unknown charsets).
- NUL-byte rejections in commit messages or headers preserve an active `am` session (`t4254#3/#4`) so `libra am --abort` and `libra am --skip` clean up cleanly.

## Wave AD Notes (`SAA-01`, `SAA-10`)

- Supports full `--whitespace={nowarn,warn,fix,strip,error,error-all}` via the shared `apply` engine, full `--quoted-cr={nowarn,warn,strip}` (and `mailinfo.quotedCr`), and `--empty={stop,drop,keep}` / `--allow-empty` (`SAA-01`).
- Supports `--continue` and `--skip` after a pause on an unborn branch, plus `ORIG_HEAD` tracking and GC integration (`t4150`; `SAA-10`).

## Wave AG Notes (`DFP-01`, `DFP-03`, `GAW-05`)

- **Empty input & `--empty` validation (`DFP-01` / `#529`)**: rejects empty patch input with exit `128` and validates `--empty=<stop|drop|keep>` strictly.
- **`am -3` `rerere` integration**: records/replays conflicts via native `.libra/rr-cache` and cleans `.libra/MERGE_RR` on `--continue`/`--skip`/`--abort`.
- **Git-parity `--abort` / `--skip` & native `.libra/` state cleanup (`DFP-01`/`03`, `GAW-05`)**: `am --abort` after local commits clears the session and exits `0` while keeping local commits intact (`TC-0108`); two-way index cleanup preserves unrelated pre-existing dirty index/worktree entries (`TC-0109`), index stat info (`t4151#17/#18`), and blocking directory checks (`t4151#19/#20`), and removes any stray `.libra/rebase-apply` directory (`TC-0106`).

## Wave AH Notes (`CSR2-02`, `GIC-02`)

- **Unborn `am -3` conflict `--abort` (`CSR2-02` / `#671`)**: matches Git's worktree, index, HEAD, and reflog state when aborting a conflicted `am -3` started on an unborn orphan branch (`t4151#14..#16`).
- **Advice config overrides (`GIC-02` / `#557`)**: honors cascaded `advice.amWorkDir` and `advice.mergeConflict` overrides (`TC-0118`).
