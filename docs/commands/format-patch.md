# `libra format-patch`

Generate mbox-formatted email patch files from commits.

## Synopsis

```bash
libra format-patch [OPTIONS] [<revision>...]
```

## Description

`libra format-patch` walks a revision range (`A..B` or a single commit treated
as `<commit>..HEAD`), while `-1 [commit]` selects exactly one commit and
`--root [commit]` includes the root and every reachable non-merge ancestor.
Multiple positional revisions are combined as a union, `^<rev>` excludes the
commits reachable from `<rev>`, and `A..B` excludes `A` while including `B`
(`<rev> main`-style selections use Git's revision-set semantics). It
produces one patch file per non-merge commit (named with the `--suffix`,
default `.patch`, unless `--numbered-files` is set, which uses bare sequence
numbers). Filenames include a zero-padded sequence prefix regardless of `-n`
or `-N`; the subject slug follows Git's `format_sanitized_subject` (case is preserved, ASCII letters/digits/`.`/`_` are kept, dot runs collapse, other runs become one `-`, and trailing dots/dashes are trimmed); under `-v <N>` every generated file also gets a `v<N>-` prefix (`v4-0000-cover-letter.patch`, `v4-0001-…`); non-integer or non-alphanumeric versions are accepted and sanitized like Git for the filename while `Subject:` keeps the raw version (a fractional reroll uses the plain `Interdiff:` title) (`--reroll-count=4.4` → `v4.4-…`, `4---..././../--1/.2//` → `v4-.-.-.-1-.2-…`, always confined to the output directory). Each patch is formatted as an mbox message with RFC 2822 headers, a
plain-text diffstat, and a unified diff. Without `--stdout`, the generated
paths are printed one per line to stdout (bare file names when `-o` is absent,
the given path when `-o` is relative/absolute); `--quiet` and `--json` suppress
that path list. The output is compatible with `git am`.

Merge commits are skipped by default. When the revision range resolves to zero
commits, the command exits successfully without generating patches. Plain output
is empty; with `--json`, the payload contains `"patches": []`. A repository
with no commits or an unresolvable revision still fails. `--ignore-if-in-upstream`
also succeeds with an empty series when every commit is already upstream.

## Options

The `format-patch` options below control the generated mail headers, patch
body, and series metadata.

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `[<revision>...]` | | One or more revisions: a single commit means `<commit>..HEAD`, `A..B` excludes `A`, `^<rev>` excludes everything reachable from `<rev>`, and multiple positive revisions are unioned | `HEAD` |
| `-1` | `-1` | Generate only the named commit, or `HEAD` when no revision is given | false |
| `--root` | | Include the root commit and all reachable non-merge ancestors | false |
| `--output-directory <DIR>` | `-o` | Write patch files into `DIR`. Cannot be combined with `--stdout` or `--output` (either order is `LBR-CLI-002`) | current directory |
| `--output=<file>` | | Write all patches into a single file (byte-identical to `--stdout`, leaving stdout and stderr empty). Resolved relative to the current directory; never auto-creates missing parent directories and bypasses `format.outputDirectory`. Cannot be combined with `--stdout` or `-o`/`--output-directory` (either order is `LBR-CLI-002`); under `--json`, every `data.patches[].path` equals `<file>` | off |
| `--stdout` | | Print all patches to stdout. Cannot be combined with `-o`/`--output-directory` or `--output` (either order is `LBR-CLI-002`); emits no `<stdout>` or other progress on stderr | false |
| `--numbered` | `-n` | Add the `[PATCH n/m]` counter to commit patch Subject lines | auto (multi-patch or cover letter) |
| `--no-numbered` | `-N` | Do not add `[PATCH n/m]` counters to commit patch or cover-letter Subject lines | off |
| `--rfc[=<text>]` | | Prefix the subject with `RFC` (`[RFC PATCH]`); with a value, that text is used instead (`--rfc=WIP` → `[WIP PATCH]`). A value starting with `-` is moved after the subject prefix (`--rfc=-(WIP)` → `[PATCH (WIP)]`), and an empty value adds no marker. Repeated `--rfc` options use the last value. The value must be attached with `=` so a revision argument is never swallowed | off |
| `--no-rfc` | | Cancel a preceding `--rfc` (last flag wins) | off |
| `--filename-max-length <N>` | | Truncate output filenames to at most `N` bytes, counting the `0001-` prefix and the suffix; the stem may collapse to just the sequence number, matching Git's cut points | unlimited |
| `--commit-list-format <FMT>` | | Cover-letter commit list and an implicit cover letter (unless `--no-cover-letter`). Default (or `short`/`shortlog`) is Git's author-grouped shortlog (`Name (N):` + subjects wrapped at 72 columns); `modern` renders `[i/N] subject`; any other value is a pretty-format string (optionally prefixed with `log:`) supporting `%h`, `%H`, `%s`, `%an`, `%ae`, `%n`, `%%`, and `%(count)`/`%(total)` (`%(count)` is zero-padded to the width of `%(total)` and counts from 1 regardless of `--start-number`); a literal without `%` (and without `log:`) is rejected with `'<fmt>' is not a valid format string` | `short` |
| `--relative[=<path>]` | | Restrict the series to a directory and strip that prefix from diffstat and patch paths. With a value, `<path>` is resolved from the repository root (unlike `libra diff --relative`, which resolves from the current directory); bare `--relative` uses the current directory. `diff.relative=true` applies the same view when the flag is absent; `--no-relative` restores repository-relative paths (last of `--relative`/`--no-relative` wins). A prefix that is missing inside the repository or escapes it (`../outside`) produces Git's empty patch body (headers and message only, no `---` separator/diffstat/diff), writes no files, and never prints the outside path | off |
| `--all` (unsupported) | | Accepted only to name the gap: Libra's revision grammar has no all-refs selector; name branches explicitly (`main..topic`) | — |
| `--no-base` | | Do not emit the `base-commit:` trailer, overriding `--base` (Libra has no `format.useAutoBase` config to reset) | off |
| `--start-number <N>` | | Start numbering at `N` | 1 |
| `--subject-prefix <PREFIX>` | | Use `PREFIX` instead of `PATCH` in the Subject: line. An empty prefix removes the empty brackets when numbering is off; cover letters and patches share the same composed label | `PATCH` |
| `--interdiff <REV>` | | Show `Interdiff against v<n-1>:` (or `Interdiff:` without `-v`) in the cover letter, comparing `<REV>`'s tree directly with the last patch's tree. Implies a cover letter for multi-patch series unless cover letters are explicitly disabled (`--no-cover-letter` or `format.coverLetter=false/no/off/0`), in which case multi-patch series fail with `--interdiff requires --cover-letter or single patch` (`LBR-CLI-002`, exit 129); for a single patch without a cover letter the block is placed after the patch diff and before the signature, indented by two spaces, and it is not repeated in the patch when a cover letter exists | off |
| `--range-diff <REV>` (unsupported) | | Parsed to enforce Git's cover-letter precondition first (`--range-diff requires --cover-letter or single patch`, `LBR-CLI-002`, exit 129 when explicitly disabled on a multi-patch series); otherwise refused with `LBR-UNSUPPORTED-001` (exit 128, hint pointing to `#898`) | off |
| `--cover-from-description <MODE>` | | How `branch.<name>.description` feeds the cover letter: `default`/`message` put the whole description in the body, `subject` puts the first paragraph (joined with spaces) in `Subject:` and the rest in the body, `none` keeps the placeholders, and `auto` uses subject mode only when the formatted first paragraph is at most 100 bytes. An invalid mode exits `128` (`fatal: <mode>: invalid cover from description mode`) with zero patch writes, even without `--cover-letter` | `default` |
| `--cover-letter` | | Generate a cover-letter template (`0000-cover-letter<suffix>`, or `0` under `--numbered-files`). Overrides `format.coverLetter=false/no/off/0` and `--no-cover-letter` (last CLI flag wins) | false |
| `--no-cover-letter` | | Explicitly disable the cover letter; overrides `format.coverLetter` (including `auto`/`true`) and `--commit-list-format`, and triggers Git's cover-letter precondition error for multi-patch `--interdiff`/`--range-diff` (last of `--cover-letter`/`--no-cover-letter` wins) | — |
| `--thread[=<STYLE>]` | | Add generated `Message-ID`/`In-Reply-To`/`References` headers (default off). Bare `--thread` or `--thread=shallow` makes every patch reply to the cover letter/first patch; `--thread=deep` chains each patch as a reply to its predecessor, with `References` pointing at the thread root | false |
| `--no-thread` | | Disable generated threading headers; an explicit `--in-reply-to` still adds the external parent to every mail | false |
| `format.filenameMaxLength` (config) | | Default whole-filename byte budget (Git default 64, including the `NNNN-` prefix, slug, suffix and any `v<N>-` reroll prefix); `--filename-max-length` wins | `64` |
| `format.attach` (config) | | Non-empty value supplies the multipart boundary (literal `true` is the boundary `true`); empty disables multipart. Local empty overrides a global value; `--no-attach` wins | — |
| `format.coverFromDescription` (config) | | Default cover-letter description mode (same values as `--cover-from-description`; the CLI wins). An invalid configured value exits `128` (`fatal: <mode>: invalid cover from description mode`) with zero patch writes even when the CLI supplies a valid mode and even without `--cover-letter` | `default` |
| `branch.<name>.description` (config) | | Replaces the cover-letter `*** BLURB HERE ***` paragraph with that branch's description. Git's branch choice applies: the current branch for no selector or a single bare revision, otherwise the unique positive revision's branch | — |
| `format.useAutoBase` (config) | | `true` behaves like `--base=auto`; `whenAble` uses auto only when a unique upstream merge base can be determined and silently omits the base block otherwise; `false` disables it. `--no-base` and an explicit `--base` override the config | — |
| `format.commitListFormat` (config) | | Default cover-letter commit-list format (same syntax as `--commit-list-format`, including `log:`/atoms). The CLI option wins; unlike the CLI option, this config alone does not imply a cover letter, and `full` is rejected as an invalid format string | — |
| `format.thread` (config) | | `true`/`shallow` (case-insensitive) select shallow threading, `deep` selects deep threading, and `false`/empty disable it. The local layer wins over global and a later same-layer value wins; CLI flags override the config, and the last of `--thread`/`--thread=<style>`/`--no-thread` wins | — |
| `format.headers` (config) | | Multi-value header lines read in Git order (`system` → `global` → `local`, preserving write order within each layer) and added to every patch and cover letter. Entries starting with `to: ` or `cc: ` (case-insensitive) accumulate into the same `To:`/`Cc:` lists as `format.to`/`format.cc` and `--to`/`--cc` in exact config appearance order, and non-recipient extra headers are emitted before `To:`/`Cc:`. Multiple `To:` or `Cc:` entries fold with a trailing comma and 4-space continuation, matching Git; trailing newlines do not create blank lines. Intentional difference from Git: CR/LF and other control characters are removed (while preserving ordinary spaces, including consecutive spaces) to prevent header injection | — |
| `format.to` / `format.cc` (config) | | Multi-value `To:` and `Cc:` recipient addresses read in Git order (`system` → `global` → `local`, preserving intra-layer write order alongside `format.headers`) and folded onto every patch and cover letter. Cleared by `--no-to`/`--no-cc` (individually) or `--no-add-header` (all), with subsequent CLI `--to`/`--cc` flags re-enabling recipients. Intentional difference from Git: control characters are replaced with spaces and consecutive whitespace is collapsed (`sanitize_header_value`) to prevent header injection | — |
| `format.numbered` (config) | | Default subject numbering mode (`true`, `false`, `auto`, or Git boolean aliases). Evaluated across all layers in Git order (`system` → `global` → `local`, preserving write order within each layer): `auto` enables auto-numbering without clearing a prior `true`, while a boolean sets explicit numbering and `false` also clears auto-numbering (including cover-letter numbering). Invalid values fail with `LBR-CLI-003` even when `-n`/`-N` is given; CLI `-n`/`-N` override valid config, and `-k` resets config-only numbering without conflict | `auto` |
| `--in-reply-to <MESSAGE_ID>` | | Make the first mail a reply to the given Message-ID | none |
| `--to <ADDRESS>` | | Add a `To:` header (repeatable; multiple addresses fold like git). Placed after the MIME headers, on each patch and the cover letter | none |
| `--cc <ADDRESS>` | | Add a `Cc:` header (repeatable; folds with `format.headers` / `--add-header` `Cc:` entries like git) | none |
| `--no-to` / `--no-cc` | | Discard previously accumulated `To:` / `Cc:` headers in command-line order | false |
| `--add-header <HEADER>` | | Add an arbitrary header to every patch and cover letter (repeatable; `To:`/`Cc:` entries fold with `format.headers` and `--to`/`--cc`). Follows command-line order with `--no-add-header`; CR/LF and other control characters are stripped while ordinary spaces are preserved | none |
| `--no-add-header` | | Discard all previously accumulated `format.headers`, `--add-header`, `--to`, and `--cc` headers (matching Git's `header_callback`); subsequent `--add-header`/`--to`/`--cc` flags take effect again | false |
| `--from[=<IDENT>]` | | Use `<IDENT>` in the `From:` header instead of the commit author. Bare `--from` resolves the committer identity by Git's rules: name from `GIT_COMMITTER_NAME` (empty fails with `empty ident name (for <email>) not allowed`), else `user.name`; email from `GIT_COMMITTER_EMAIL` (empty emits `<>`), else `user.email`, else `EMAIL` unless `user.useConfigOnly=true` (which fails with `no email was given and auto-detection is disabled`). `GIT_AUTHOR_*` is ignored, and unlike Git, Libra does not auto-detect system identity (missing identity fails with `LBR-CLI-003`). `<IDENT>` must be a valid ident line (a `<` paired with a later `>`; `Name <>` is valid) and is validated before revision parsing, so `--from=foo` fails even on an empty range. When it differs from the author, the original author is preserved as an in-body `From:` line so `git am` can restore it. `format.from` supplies the same value when the CLI flag is absent (`true` = committer identity, `false` = author unchanged, any other value = ident line). `--no-from` disables that rewriting; when both flags are given the last one wins. | author |
| `--no-from` | | Do not rewrite the `From:` header; overrides `format.from`. If both `--from` and `--no-from` are given, the last one wins | author |
| `--reroll-count <N>` | `-v` | Mark as version `N` (changes `[PATCH]` to `[PATCH vN]`) | none |
| `--signoff` | `-s` | Append a `Signed-off-by` trailer to each commit message using the same Git committer identity order as bare `--from` (`GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL`, else `user.name`/`user.email`, else `EMAIL` unless `user.useConfigOnly=true`; `GIT_AUTHOR_*` ignored; no system auto-detection) | false |
| `--no-signoff` | | Disable signoff, overriding `format.signOff` | false |
| `--notes[=<REF>]` | | Append each commit's notes after the `---` line, before the diffstat (repeatable; duplicate refs are emitted once in first-appearance order). Bare `--notes` uses the default ref (`refs/notes/commits`); `--notes=<ref>` reads `<ref>`. Rendered as `Notes:` (default ref) or `Notes (<ref>):`, each line indented four spaces; commits without a note are emitted unchanged. Follows command-line order with `--no-notes`, merging with `format.notes` config defaults (`true`/`false`/`<ref>`, evaluated in cascade order where `false` or empty clears prior values) unless cleared by `--no-notes` | off |
| `--no-notes` | | Do not append commit notes; clears all previously accumulated `format.notes` and `--notes` refs in order so subsequent `--notes[=<REF>]` flags start from a clean slate (last of `--notes`/`--no-notes` wins) | off |
| `--attach` | | Emit each patch as a `multipart/mixed` MIME message: the log message + diffstat in a `text/plain` part, the diff in a `text/x-patch` part with `Content-Disposition: attachment`. Mutually exclusive with `--inline` | off |
| `--no-attach` | | Do not create a multipart message; overrides `format.attach` and `--attach`/`--inline` | off |
| `--inline[=<BOUNDARY>]` | | Like `--attach`, but the patch part uses `Content-Disposition: inline`; an optional boundary works the same way | off |
| `--base <COMMIT>` | | Record a `base-commit:` trailer (and a `prerequisite-patch-id:` line for each non-merge commit between the base and the series, oldest-first) so `git am --base` can verify the series applies. The trailer rides on the first patch, or the cover letter under `--cover-letter` (Git's `print_bases` emits it once). The base must be an ancestor of the series (otherwise exit 128). `--base=auto` infers the base as the unique merge base between the current branch's upstream and every positive revision; it fails with `LBR-CLI-003` when there is no upstream, the merge base is ambiguous (criss-cross), the base is not an ancestor of every revision, or the base itself is in the revision list. Patch-ids match `git patch-id --stable` for text diffs; **binary-file prerequisites are not guaranteed to match Git** | off |
| `--full-index` | | Show full object IDs in diff index header lines | false |
| `-U <N>`, `--unified=<N>` | | Generate hunks with `N` lines of context (Git's `-U<n>` / `--unified=<n>`); default 3 | 3 |
| `--diff-filter=<FILTER>` | | Only include changed paths matching the Git diff-filter letters (e.g. `A` for added paths); applies to both the patch and the diffstat | all |
| `--full-diff` | | Accepted for Git compatibility. Libra accepts no `-- <path>` pathspec here, so without a pathspec the output is unchanged | false |
| `--minimal` | | Request the smallest Myers edit script; Libra's default Myers backend already guarantees this, so output is equivalent to the default | false |
| `--histogram` | | Generate text hunks with the Histogram diff algorithm | false |
| `--ignore-if-in-upstream` | | Suppress commits whose stable patch-id already appears in the upstream set difference `b..a` (commits reachable from the excluded side and not reachable from the included side) | false |
| `--src-prefix <PREFIX>` / `--dst-prefix <PREFIX>` | | Replace the default `a/` and `b/` diff path prefixes | `a/`, `b/` |
| `-p`, `--no-stat` | | Suppress the diffstat summary | false |
| `--keep-subject` | `-k` | Keep the commit subject byte-identical: no `[PATCH]` prefix and no `n/m` counter is added (Git's contract). Conflicts with explicit `-n`, non-empty `--rfc`, and `--subject-prefix` (including an empty prefix); a configured `format.subjectPrefix` does not conflict. Without it, a leading bracket group in the subject is stripped before the prefix is added | false |
| `--suffix <SFX>` | | Filename suffix for generated patches (e.g. `.txt`); ignored under `--numbered-files` | `.patch` |
| `--zero-commit` | | Use an all-zero hash in each patch's `From <hash>` envelope line | false |
| `--signature <SIGNATURE>` | | Text placed after the `-- ` line of each patch and the cover letter; overrides `format.signature` and `format.signatureFile`. An empty value (`""`) suppresses the signature block | `libra <version>` |
| `--no-signature` | | Omit the `-- `/signature footer entirely; overrides `format.signature` and `format.signatureFile` | false |
| `--signature-file <FILE>` | | Read the signature footer text verbatim from a regular file (mutually exclusive with `--signature`; overrides `format.signature` and `format.signatureFile`) | |
| `format.signature` (config) | | Default signature text placed after `-- ` when no CLI signature option is given. An empty value (`""`) suppresses the signature footer. Takes precedence over `format.signatureFile`; CLI `--signature`, `--signature-file`, and `--no-signature` override the config | `libra <version>` |
| `format.signatureFile` (config) | | Path to a regular file whose verbatim contents supply the default signature when no CLI signature option and no `format.signature` are configured (no `~` path expansion) | |
| `--encode-email-headers` / `--no-encode-email-headers` | | RFC 2047 Q-encode `From`/`Subject` header values that contain non-ASCII characters (encoding spaces as `=20` and following Git's address vs subject special-character rules). Controlled by `format.encodeEmailHeaders` when omitted; `--no-encode-email-headers` preserves raw UTF-8 | on |
| `format.encodeEmailHeaders` (config) | | Default for RFC 2047 email header encoding (`true` by default). Set to `false` to emit raw UTF-8 headers; CLI `--encode-email-headers` and `--no-encode-email-headers` override this setting | `true` |
| `--numbered-files` | | Name output files by a bare sequence number (suffix not applied) | false |

## Configuration

When the corresponding CLI option is absent, `format.subjectPrefix`,
`format.signOff`, `format.outputDirectory`, `format.suffix`, `format.signature`,
`format.signatureFile`, `format.encodeEmailHeaders`, and `format.notes` are read through the strict local → global → system config cascade. CLI values
win, including `--no-signoff`, `--no-signature`, `--signature`, `--signature-file`, `--encode-email-headers`, `--no-encode-email-headers`, and `--no-notes`; `--stdout` and `--output` do
not consult `format.outputDirectory`. Setting `format.signature=""` or `--signature=""` disables the signature footer; `format.signature` takes precedence over `format.signatureFile`. For `format.notes`, multi-value entries
are evaluated in cascade order: Git boolean truthy values enable the default
notes ref, falsy or empty values clear previously accumulated refs, and any
other value appends that notes ref in appearance order. Invalid Git booleans
and config read failures are reported instead of silently using a fallback.

## Examples

### `--numstat`

`--numstat` replaces the diffstat with a numstat block
(`<insertions>\t<deletions>\t<path>`, renames shown as `{old => new}`, binaries as
`-\t-`) and omits the `---` separator line; the patches are still emitted. The
lines are byte-identical to `libra diff --numstat`. `-p` (`--no-stat`) does not
suppress numstat.

```bash
libra format-patch --numstat -1 --stdout
```

### Rename detection in the patch body

The patch body and diffstat are produced by the same engine as `libra diff`, so
renames are detected by default (Git's 50% threshold) and follow `diff.renames`:
a pure rename yields `similarity index 100%` with `rename from`/`rename to` and no
content hunk, while `diff.renames=false` emits a deletion plus an addition. The
setting changes only the body; the commit selection is unaffected.

### Basic range
```bash
# Generate patches for the last three commits
libra format-patch HEAD~3..HEAD

# Generate exactly HEAD as a stream
libra format-patch -1 --stdout

# Include history all the way through the root commit
libra format-patch --root --stdout

# Numbered patches in a directory
libra format-patch -n -o patches/ main..feature

# With cover letter and threading
libra format-patch --cover-letter --thread origin/main..

# Version 2, replying to a previous thread
libra format-patch -v 2 --in-reply-to '<msgid@example>' origin/main..

# Pipe to an external tool
libra format-patch --stdout origin/main.. | git am

# Record the base the series applies to (for `git am --base`)
libra format-patch --base=origin/main --stdout origin/main..HEAD

# Last two commits, RFC-marked, with short filenames
libra format-patch -2 --rfc --filename-max-length=30

# Skip changes already present upstream and use custom diff prefixes
libra format-patch --ignore-if-in-upstream --src-prefix=old/ --dst-prefix=new/ origin/main..HEAD
```

## Output Format

Each patch file is an mbox message:

```
From <commit-oid> <unix-mbox-date>
From: Author Name <email>
Date: <RFC 2822 author date with the author timezone>
Subject: [PATCH n/m] commit subject
MIME-Version: 1.0
Content-Type: text/plain; charset=UTF-8
Content-Transfer-Encoding: 8bit

commit message body
---
diffstat summary
unified diff
--
<libra-version>
```

The `-- ` footer defaults to `libra <version>` (matching line 1 of `libra --version`
/ `libra -V`); `format.signature` and `format.signatureFile` configure a custom default (`format.signature` takes precedence over `format.signatureFile`; empty disables it),
`--signature <text>` replaces it with custom text (`--signature=""` suppresses the block), `--signature-file <file>` reads
the footer text verbatim from a regular file (preserving leading and trailing newlines),
and `--no-signature` omits the footer entirely. Multi-line commit message first paragraphs (all non-blank lines before the first blank line) are joined with single spaces for the `Subject:` header and cover-letter commit lists (shortlog, `modern`, and `%s`), while the patch body begins after the first blank line and patch filename slugs (`%f`) use only the first line. Matching Git's
`print_signature`, each signature block ends with a newline (unless the text
already ends with one) followed by one trailing blank line, and `--stdout` /
`--output` inserts a single blank separator line only between consecutive patch
emails (never after a cover letter or after the final email). `--encode-email-headers`
RFC 2047 Q-encodes `From`/`Subject` header values that contain non-ASCII
characters (using `=20` for spaces and Git's `is_rfc2047_special` rules for
address vs subject headers). It is **on by default** (controlled by
`format.encodeEmailHeaders`, default `true`), and `--no-encode-email-headers`
disables it to emit raw UTF-8. Long `Subject:` headers—and long plain ASCII or `--no-encode-email-headers` `From:` headers—exceeding 78 display
columns are folded across lines per RFC 2822 with a single leading space on
continuation lines (word-boundary folding for plain headers, encoded-word
folding under `--encode-email-headers`), while short headers stay on a single
line. Per-patch diffstats (including root commits) and cover-letter series diffstats append `--summary` lines (`rename`, `copy`, `create mode`, `delete mode`, `mode change`) below the diffstat when applicable (`--no-stat`/`-p` suppresses the per-patch diffstat and summary lines). Unified diff hunk headers (`@@ ... @@ <func>`) include function context
using the default function-header rule (`format-patch` does not read per-driver
`diff.<driver>.xfuncname`, `DEFER-DIFF-15`).

With `--json` or `--machine`, `data.patches` lists every generated output.
Each patch's mbox separator is `From <commit oid> Mon Sep 17 00:00:00 2001` (Git's
fixed envelope timestamp); `--zero-commit` zeroes that hash. The cover letter's
separator uses the series' last commit oid and the same fixed timestamp.

The cover letter emits `MIME-Version`/`Content-Type`/`Content-Transfer-Encoding`
headers only when at least one commit's raw object buffer contains non-ASCII
bytes (Git's `make_cover_letter` rule); an all-ASCII series has no MIME headers.
Individual patch emails likewise emit `MIME-Version: 1.0`,
`Content-Type: text/plain; charset=UTF-8`, and `Content-Transfer-Encoding: 8bit`
on demand: only when the commit message (subject or body), an in-body `From:`
header, or the `-s`/`--signoff` trailer (resolved from `GIT_COMMITTER_*` or
`user.*`) contains non-ASCII bytes. Pure-ASCII patches omit MIME headers (a
non-ASCII author alone RFC 2047-encodes `From:` without emitting MIME headers,
and non-ASCII diff or notes bytes do not trigger MIME headers). Non-ASCII
`Signed-off-by:` trailers are written verbatim in UTF-8 in the patch body.
`--attach` and `--inline` always emit a single `MIME-Version: 1.0` header and
`Content-Type: multipart/mixed; boundary=...` envelope (including with `-s`).

The cover letter's `From:` defaults to the execution-time committer identity (`GIT_COMMITTER_NAME`/`GIT_COMMITTER_EMAIL`, else `user.name`/`user.email`) when no `--from`/`format.from` is given; patches keep the commit author. `format.coverLetter=true|false|auto` supplies the default (`auto` = only for series with more than one patch); `--cover-letter`/`--no-cover-letter` override it, and `--commit-list-format` implies a cover letter unless `--no-cover-letter` is given. The cover letter also carries the series diffstat (the tree difference from the unique boundary commit — the oldest patch's parent — to the last patch). `--no-stat`/`-p` only suppress the per-patch diffstat, and a series that starts at a root commit (no unique boundary) omits the cover diffstat. The cover diffstat inherits the patch rename options (`-M`/`--find-renames`/`--no-renames`, last one wins). When `--cover-letter` is set, the list includes the cover letter as record
number `0` before the commit patch records. Its filename is
`0000-cover-letter` with the configured suffix (default `.patch`), or just `0`
under `--numbered-files`.

`-N` keeps the `NNNN-` sequence prefix in filenames and suppresses `[PATCH n/m]`
counters on commit patch and cover-letter Subject lines. By default Git's
`format.numbered=auto` semantics apply: a multi-patch series and any requested
cover letter get counters (the cover letter uses `[PATCH 0/N]`), while a lone
patch stays `[PATCH]`. Counter width follows the
displayed final number, including `--start-number`: a single patch uses
`[PATCH 1/1]`; two patches starting at 9 use `[PATCH 00/10]` on the cover
letter and `[PATCH 09/10]` / `[PATCH 10/10]` on the patches. A ten-patch
series starting at 1 also uses `[PATCH 00/10]` on the cover letter. `-n` does
not change filenames.
`--numbered-files` is the exception and uses bare sequence numbers. Earlier
Libra versions omitted the prefix under `-N`, so scripts that relied on those
filenames should rename the generated files themselves.

The cover letter's commit list is Git's shortlog by default: authors in
first-appearance order, each as `Name (N):` followed by their subjects
indented two spaces and wrapped at 72 columns (four-space continuation
indent). `--commit-list-format=modern` swaps that for `[i/N] subject` lines,
and any other value is read as a pretty-format string.

The complete series is rendered before any output file is created, and each
patch file is persisted with a temporary-file + atomic-rename write. Piped
stdout follows Libra's normal quiet BrokenPipe behavior.

## Error Handling

| Scenario | StableErrorCode |
|----------|-----------------|
| Not in a Libra repository | `LBR-REPO-001` |
| Unknown revision | `LBR-CLI-003` |
| `-k` with `-n`, non-empty `--rfc`, or explicit `--subject-prefix` | `LBR-CLI-002` (exit 129; Git exits 128). The diagnostic names the options that cannot be used together; no patches are written |
| `--output` with `--stdout`, or `--output` with `-o`/`--output-directory` | `LBR-CLI-002` (exit 129; Git exits 128). Rejected before opening or truncating any output file |
| `--stdout` with `-o`/`--output-directory` | `LBR-CLI-002` (exit 129; Git exits 128). Rejected before writing any output |
| Multi-patch `--interdiff` or `--range-diff` with cover letter explicitly disabled (`--no-cover-letter` or `format.coverLetter=false/no/off/0`) | `LBR-CLI-002` (exit 129; Git exits 128). Fails with `--interdiff requires --cover-letter or single patch` / `--range-diff requires --cover-letter or single patch` before writing any output |
| `--range-diff` (precondition satisfied, unsupported) | `LBR-UNSUPPORTED-001` (exit 128) |
| `--base` is not an ancestor of the series | `LBR-CLI-003` (exit 128) |
| `--base=auto` (unsupported) | `LBR-CLI-002` (exit 129) |
| `--all` (unsupported) | `LBR-UNSUPPORTED-001` (exit 128) |
| Cannot open or atomically replace `--output` target (missing parent directory or directory target) | `LBR-IO-002` (exit 128). Leaves existing targets untouched and removes temporary staging files |
| Output file write failure | `LBR-IO-002` |
| Output directory creation failure | `LBR-IO-002` |
| Config read failure | `LBR-IO-001` |
| Invalid `format.coverFromDescription` or `--cover-from-description` mode | `LBR-CLI-003` / `LBR-CLI-002` (exit 128: `fatal: <mode>: invalid cover from description mode`, zero patch writes) |
| Invalid `format.signOff` / empty configured output directory | `LBR-CLI-003` |

## Blake3 repositories

When `core.objectformat` is `blake3`, `--base` prerequisite patch-ids are BLAKE3 digests (64 hex), not the SHA-1 Git-stable combiner used for SHA-1 repositories.

format-patch signoff identity failures exit LBR-CLI-003.
## Wave AE Notes (`DFP-25`, `DFP-28`)

- Adds `--description-file <path>` for cover-letter composition in place of or alongside `branch.<name>.description` (`TC-1504`; `DFP-25`).
- Applies per-driver `diff.<driver>.xfuncname` and `diff.<driver>.funcname` hunk-header patterns in generated patches (`DFP-28`).

## Wave AG Notes (`DFP-01`)

- **Unhidden `--all` (`DFP-01` / `#529`)**: `format-patch --all` enumerates all repository refs across SQLite and pure-Redb as revision tips.
- **Git exit-128 parity & hunk-header canonicalization**: passing `--base=<commit>` inside the selected revision list exits `128` (`fatal: base commit shouldn't be in revision list`), option conflicts exit `128`, and root-commit / `log`-backed patches canonicalize empty-old-side hunk headers to `@@ -0,0 +1 @@`.
