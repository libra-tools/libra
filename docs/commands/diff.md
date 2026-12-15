# `libra diff`

Compare differences between HEAD, the index, the working tree, or two revisions.

## Synopsis

```
libra diff [<pathspec>...]
libra diff <commit> [<commit>] [--] [<pathspec>...]
libra diff <commit>..<commit> | <commit>...<commit> [--] [<pathspec>...]
libra diff --staged [<commit>] [<pathspec>...]
libra diff --old <commit> --new <commit> [<pathspec>...]
libra diff [--raw | --name-only | --name-status | --numstat | --stat | --shortstat | --summary]
           [--stat-count=<N>] [--stat-name-width=<N>]
           [-X[<param>,...] | --dirstat[=<param>,...]]
           [-s | --no-patch] [--exit-code] [--check] [-R] [-z]
libra diff [--compact-summary] [--diff-filter=<FILTER>] [--full-index]
           [-S <STRING> [--pickaxe-regex] | -G <REGEX>]
           [-I <REGEX>...]
           [--src-prefix=<PREFIX> --dst-prefix=<PREFIX>]
           [--word-diff[=<MODE>]] [--word-diff-regex=<REGEX>]
           [--color-words[=<REGEX>]]
           [--algorithm <name>] [--minimal | --patience | --histogram]
           [--anchored=<text>...]
           [-M[<n>] | --find-renames[=<n>]] [-l <n>] [-O <orderfile>]
           [--rotate-to=<file> | --skip-to=<file>]
           [--output <file>]
```

## Description

`libra diff` shows changes between different states of the repository. By default it compares the index against tracked working-tree paths (unstaged changes). Untracked files are not part of the default diff and therefore do not affect `--quiet`, `--exit-code`, `--name-status`, `--numstat`, or `--shortstat`; use `libra status`, `libra ls-files --others`, or `libra add` to inspect or promote untracked files.

An intent-to-add entry (`libra add -N`) is the exception: Git treats its index side
as absent, so the worktree file is diffed as a new file (`new file mode 100644`,
`A` under `--name-status`) and `diff --cached` omits it entirely because the empty
blob is only a placeholder. With `--staged`, it compares HEAD against the index (staged changes). With `--old` and `--new`, it compares two arbitrary commits.

During a non-squash merge paused on conflicts, a positional `AUTO_MERGE` is a
tree-ish for the automatic result, including conflict markers. It is available
only until `merge --continue`, `--abort`, or `--quit`; clean and squash merges
do not create it. The six historical pseudo-refs remain rejected as diff
revisions.

The diff engine defaults to Myers, matching Git and the underlying built-in engine. `--minimal`/`--algorithm=myersMinimal` select the same no-deadline shortest-edit Myers implementation; `--patience` and `--histogram` (or their `--algorithm` values) select real readability-oriented backends. Repeatable `--anchored=<text>` selects an anchored Patience diff and tries to keep qualifying unique lines as context. Output can be directed to a file with `--output`, and several review and summary formats are available (`--raw`, `--name-only`, `--name-status`, `--numstat`, `--stat`, `--compact-summary`, `--shortstat`, `--summary`). Pickaxe filters `-S <STRING>` and `-G <REGEX>` select file pairs by changed occurrence count or matching added/removed lines. A status-only check is possible with `-s`/`--no-patch` and `--exit-code`, and `-z`/`--null` makes raw/name/numstat output NUL-terminated for safe scripting. `--word-diff[=<mode>]` re-renders the patch at word granularity; `--word-diff-regex=<regex>` defines comparison words, and `--color-words[=<regex>]` is the color shorthand (matching Git's structure; like all Libra diffs, ambiguous word alignments can differ, and hunk headers keep Libra's unified-diff format).

When the working tree contains unmerged conflict entries, the default working-tree diff renders a conflict-aware `diff --cc <path>` record instead of treating the conflict file as a `/dev/null` addition.

Tracked symlink changes are diffed by the symlink target bytes. The worktree
reader uses `symlink_metadata`/`read_link`, so dangling symlinks are still
diffed as symlinks and are not treated as deleted merely because their targets
do not exist.

File modes follow `core.filemode`: with `true` (the Unix default) a mode-only
change (owner-execute bit differs, content unchanged) renders the mode header
(`old mode 100644` / `new mode 100755`) and a `mode change` line under
`--summary`; with `false` mode-only differences are not diffed. Entry-type
changes (regular file ↔ symlink) are always shown.

Pathspec arguments filter the diff to only show changes in matching files or directories.

When stdout is piped and the downstream command exits early, stdout `BrokenPipe` is treated as
normal pipeline termination; no panic/backtrace or `Broken pipe` diagnostic is printed.

### Explicit line-ending attributes

For repository worktree comparisons, explicit `text`, `eol=lf`, and `eol=crlf`
attributes use the same clean bytes as `add`: CRLF pairs become LF. Thus an LF
index blob and an equivalent CRLF worktree file produce no patch, statistics,
or difference exit status. Real edits remain visible, including in rename
matching. Attribute changes invalidate the stat shortcut; an unreadable file
or attribute source is an error, not a clean result.

`-text` preserves bytes. `text=auto` also cleans text input with binary detection and historical CRLF index protection; see [add](add.md) for limits. Stored
index/tree blobs are never converted: `--cached` and tree-to-tree comparisons
retain historical content. LFS uses its pointer for the original payload;
symlink targets, external diff/textconv inputs, and `--no-index` retain their
existing byte contracts. Comparison does not rewrite files, index entries, or
stored objects.

In legacy symlink worktrees, content comparisons read `info/attributes` from the resolved metadata directory. Attribute files must be readable regular files; symlink attribute files are rejected.

## Canonical patch format

Unified hunk headers follow Git's canonical form on every patch surface (`diff`,
`diff --cached`, `show`, `log -p`, `format-patch`, `diff-files`/`diff-tree -p`,
`stash show -p`): a one-line side omits `,1` (`@@ -1 +1 @@`), an empty side
anchors at the preceding line and uses 0 at the start of a file
(`@@ -0,0 +1,3 @@`, `@@ -1 +0,0 @@`), and otherwise the form is
`@@ -<start>,<count> +<start>,<count> @@`. When a preceding function-header line
exists in the old file, unified hunk headers append that context (`@@ ... @@ <func>`):
`libra diff` resolves `.gitattributes` `diff=<driver>` and reads `diff.<driver>.xfuncname`
(or `diff.<driver>.funcname`) per path, falling back to the default rule (lines starting
with an ASCII letter, `_`, or `$`). Only a truly deleted file renders
`deleted file mode` and `+++ /dev/null`; a file emptied but still present keeps
`+++ b/<path>`. `libra apply` and `libra am` accept both this canonical form and
older explicit-count headers.

## Options

| Option | Short | Long | Description |
|--------|-------|------|-------------|
| Old commit | | `--old <COMMIT>` | Specifies the "old" side of the comparison. Defaults to HEAD when `--staged`, or the index otherwise. |
| New commit | | `--new <COMMIT>` | Specifies the "new" side. Requires `--old`. Conflicts with `--staged`. |
| Staged | | `--staged` | Compare HEAD against the index (staged changes). Conflicts with `--new`. |
| Revisions | | positional | Leading revisions, Git-style: `diff A` (A vs worktree), `diff A B` (≡ `A..B`), `diff A..B`, `diff A...B` (merge-base(A,B) vs B), `diff --staged A` (A vs index; 2+ revisions with `--staged` fail with `LBR-CLI-002`), and 3+ revisions such as `diff --name-only HEAD HEAD^ HEAD^2` or `diff --cc --raw M P1 P2` (first revision is the result tree, remaining revisions are parents; only `--name-only` and `--raw`/`--cc --raw` are supported for 3+ revisions, other formats fail with `LBR-UNSUPPORTED-001`). Not interpreted when `--old`/`--new` is given. |
| Pathspec | | positional | One or more files or directories to restrict the diff (after any revisions; use `--` to force the path reading). Supports exact files, directory prefixes, default wildcards, and `:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)` magic. Pre-`--` paths must exist or carry wildcard syntax / supported pathspec magic; post-`--` paths are taken verbatim. |
| Algorithm | | `--algorithm <name>` | Select `myers` (default), `myersMinimal`, `patience`, or `histogram`. All values select real backends; Myers-minimal is output-equivalent to Myers because Libra does not impose a diff deadline. |
| Minimal | | `--minimal` | Request the smallest Myers edit script; equivalent to `--algorithm=myersMinimal`. It does not replace an explicitly selected Patience/Histogram/Anchored backend. |
| Patience | | `--patience` | Select the Patience backend, which uses unique-line anchors for reordered code. |
| Histogram | | `--histogram` | Select the Histogram backend, which prefers low-frequency anchors in repetitive input. Patience/Histogram/`--algorithm` selectors use last-one-wins precedence. |
| Anchored | | `--anchored=<TEXT>` | Select anchored Patience diff. A qualifying line must occur exactly once on each side and start with TEXT; repeat the option to provide alternatives. The algorithm tries to keep qualifying lines out of delete/insert pairs. |
| Output file | | `--output <FILENAME>` | Write human-readable output to a file instead of stdout. Ignored in `--json` mode. |
| Name only | | `--name-only` | Show only the names of changed files. |
| Name status | | `--name-status` | Show changed file names with a status letter (A/D/M/R/T/U when applicable). |
| Raw | | `--raw` | Show Git-shaped `:<oldmode> <newmode> <oldid> <newid> <status>\t<path>` records. IDs are abbreviated to 7 characters; a live worktree or absent side is zero. Renames carry `R<score>` plus old/new paths. With 3+ revisions (`diff --raw M P1 P2` or `diff --cc --raw M P1 P2`), emits Git combined raw records with one leading `:` per parent, all parent modes/IDs followed by the result mode/ID, and one status letter per parent. Use `-z` for arbitrary path names. |
| Combined raw | | `--cc` | Combined raw output for 3+ revisions (including 4-tree and 40-tree comparisons, `t4038#7-#9`) when paired with `--raw` (`libra diff --cc --raw <result> <parent1> <parent2>...`). Dense combined patches (`--cc` without `--raw`) and `--cc` with fewer than 3 revisions (including worktree/unmerged index) fail closed with `LBR-UNSUPPORTED-001`. |
| Combined all paths | | `--combined-all-paths` | Show per-parent original pathnames in combined raw diff output (used with `--cc` / `-c`). |
| Word diff | | `--word-diff[=<mode>]` | Re-render the patch at word granularity. MODE is `plain` (default; removed words `[-…-]`, added `{+…+}`), `color` (highlight in a terminal, no brackets), `porcelain` (one token per line, `-`/`+`/` ` prefixes, `~` for newlines), or `none` (regular patch). Words are whitespace-delimited. Must be written as `--word-diff` or `--word-diff=<mode>`. |
| Word regex | | `--word-diff-regex=<REGEX>` | Treat each non-overlapping Rust-regex match as a word; text between matches is ignored for comparison (old delimiters disappear, new delimiters remain visible). A match crossing a newline is truncated at that newline. The option alone implies plain word mode; explicit `--word-diff=none` disables rendering. Invalid regexes fail with `LBR-CLI-002` before config, progress, textconv, or external-driver work. |
| Color words | | `--color-words[=<REGEX>]` | Shorthand for `--word-diff=color`, optionally with the same custom word regex. Under automatic color selection it emits word colors even when stdout is redirected; explicit global `--color=never` suppresses ANSI. Must be bare or use the equals form. If both regex forms are present, explicit `--word-diff-regex` wins. |
| Numstat | | `--numstat` | Show insertion/deletion counts in a machine-friendly tab-separated format. |
| Stat | | `--stat` | Show a diffstat summary with `+/-` bar graph. Binary files (added, modified, deleted, renamed, or mode-only) are marked `Bin` (`Bin <old> -> <new> bytes`, or bare `Bin` when both sides share an identical valid object ID — including exact binary renames and mode-only staged binary changes where a clean worktree entry preserves the index OID; excluded from line totals; `-a`/`--text` disables `Bin`). Unmerged index entries render `<path> \| Unmerged` in both working-tree and `--staged` diffs and are excluded from the `files changed` total. |
| Stat count | | `--stat-count=<N>` | Limit `--stat` output to the first `<N>` file lines and append a trailing ` ...` ellipsis when any file is omitted (`0` means unlimited); the trailing summary line still totals all files. Implies `--stat`. |
| Stat name width | | `--stat-name-width=<N>` | Cap the filename column in `--stat` to `<N>` display columns (Unicode display width), left-truncating longer paths with `...` snapped to a `/` boundary when possible. Implies `--stat`. |
| Patch with raw | | `--patch-with-raw` | Synonym for `-p --raw`: show raw records, a blank line, and the unified patch. Follows last-wins order with `-s`/`--no-patch` (`--patch-with-raw --no-patch` suppresses output; `--no-patch --patch-with-raw` shows raw + patch). |
| Patch with stat | | `--patch-with-stat` | Synonym for `-p --stat`: show the diffstat summary, a blank line, and the unified patch. Follows last-wins order with `-s`/`--no-patch` (`--patch-with-stat --no-patch` suppresses output; `--no-patch --patch-with-stat` shows stat + patch). |
| Compact summary | | `--compact-summary` | Show `--stat` with `(new)`, `(gone)`, and executable/symlink metadata such as `(+x)` or `(+l)`. Implies `--stat`. |
| Diff filter | | `--diff-filter=<FILTER>` | Select A/C/D/M/R/T/U/X/B statuses. Uppercase letters include, lowercase letters exclude; `*` makes the selection all-or-none. Invalid or empty filters fail with `LBR-CLI-002` before scanning/output. |
| String pickaxe | `-S <STRING>` | | Keep a file pair only when its number of non-overlapping STRING occurrences changes. Equal counts do not match even if the occurrences moved. Uses textconv output when active; otherwise searches raw bytes, including binary content. An empty STRING matches nothing. Mutually exclusive with `-G`. Combine with `--pickaxe-regex` to treat STRING as a regular expression. |
| Pickaxe regex | | `--pickaxe-regex` | Treat the `-S <STRING>` pattern as a regular expression (Rust `regex::bytes` dialect with multiline `^`/`$`) instead of a literal byte string when counting non-overlapping occurrences on each side. Invalid or oversized expressions fail with `LBR-CLI-002` before scanning/output. |
| Regex pickaxe | `-G <REGEX>` | | Keep a file pair when REGEX matches added or removed hunk content (not context or patch headers). Uses the Rust `regex` dialect (linear-time; no look-around or backreferences). Invalid expressions fail with `LBR-CLI-002` before scanning/output. Mutually exclusive with `-S`. |
| Context lines | `-U<n>` | `--unified=<n>` | Number of context lines around each change in the patch (default 3; when the flag is absent the `diff.context` config default applies — strict local → global → system cascade, non-negative Git integer with optional `k`/`m`/`g` 1024-based suffix, invalid or overflowing values fail closed with `LBR-CLI-002` before progress or diff output). With `-U0`, hunk headers cover only changed lines (omitting `,1` for single-line spans) and preserve `\ No newline at end of file` markers so patches pass `git apply --unidiff-zero --check`. Changes only the surrounding context, not the `+`/`-` lines, so `--stat`/`--name-only`/`--numstat` counts are unaffected; the `--json` hunk ranges and line arrays follow `<n>`. |
| Function context | `-W` | `--function-context` | Show whole surrounding functions as context lines for each change, merging multiple edits inside the same function and expanding to the whole file when no default function header matches. Works in both repository diffs and `--no-index`, and composes with `--ignore-blank-lines` and whitespace flags. |
| Inter-hunk context | | `--inter-hunk-context=<n>` | Show the context between diff hunks up to `<n>` unchanged lines after normal `-U<n>` context expansion, fusing close hunks into one. Works with `-U<n>` (including `-U0`), `-W`, `--ignore-blank-lines`, whitespace flags, and `--no-index`. |
| Ignore whitespace | `-w` | `--ignore-all-space` | Ignore all whitespace when comparing lines. A change that is only whitespace is not reported (the file drops out if that is its only change); context lines are shown from the new side. Affected files are re-diffed, so `--stat`/`--name-only`/`--numstat`/JSON all reflect the whitespace-ignored result. Honors `-U<n>`. For a renamed file whose contents differ only in ignored whitespace (under `-w`, `-b`, or `--ignore-space-at-eol`), the patch still emits `similarity index`, `rename from`/`rename to`, and `index <old>..<new> <mode>` (full IDs with `--full-index`) with no hunk body. |
| Ignore whitespace amount | `-b` | `--ignore-space-change` | Ignore changes in the *amount* of whitespace: runs of whitespace are treated as a single space and trailing whitespace is ignored, but the presence of whitespace still matters (`a  b` matches `a b`; `a b` still differs from `ab`). Same re-diff/drop behavior as `-w`. `-w` wins if both are given. |
| Ignore EOL whitespace | | `--ignore-space-at-eol` | Ignore whitespace changes at end of line only; leading and internal whitespace compare exactly. Same re-diff/drop behavior as `-w`. `-w`/`-b` win if combined. |
| Ignore EOL carriage return | | `--ignore-cr-at-eol` | Ignore a carriage return at end of line: a CRLF↔LF-only change drops out; a trailing-space or mid-line `\r` change still shows. The weakest whitespace flag — `-w`/`-b`/`--ignore-space-at-eol` each subsume it and win if combined. (Approximation vs Git: ALL trailing CRs are stripped before comparing, rather than Git's non-transitive allow-one-remaining-CR rule — only pathological multi-CR endings like `a\r\r\r` vs `a\r` differ, matching Git on the everyday CRLF cases.) |
| Ignore blank lines | | `--ignore-blank-lines` | Ignore changes whose lines are all blank (truly empty): a change consisting only of added/removed empty lines is not reported (an added/deleted file whose only content is blank lines is still listed with zero counts), while a blank line near a real edit is shown in full. Re-diffs affected files (so `--stat`/`--name-only`/`--numstat`/JSON reflect the result); honors `-U<n>`. Composes with a whitespace flag (`-w`/`-b`/`--ignore-space-at-eol`/`--ignore-cr-at-eol`): under any whitespace flag an all-whitespace line counts as blank (matching Git's `xdl_blankline`). |
| Ignore matching lines | `-I <REGEX>` | `--ignore-matching-lines=<REGEX>` | Ignore changes whose changed lines all match at least one supplied REGEX (repeatable; uses Rust `regex` dialect with bounded compilation). When every hunk of a modified file is suppressed, the file is omitted from unified diff, `--stat`, `--raw`, `--name-only`, `--name-status`, and `--exit-code`. Added, deleted, mode-changed, and unmerged entries remain listed in `--stat`, `--raw`, `--name-only`, `--name-status`, and `--quiet` even when all content lines match `-I` (unified patch header presentation for added/deleted files under `-I` is deferred; see `DEFER-DIFF-16`). Invalid or oversized regexes fail with `LBR-CLI-002` before scanning/output. |
| Shortstat | | `--shortstat` | Show only the trailing summary line of `--stat` (`files changed` / `insertions(+)` / `deletions(-)`). Matches Git's zero-count omission rules: omits `0 deletions(-)` when insertions > 0, omits `0 insertions(+)` when deletions > 0, keeps `0 insertions(+), 0 deletions(-)` when both are 0 (e.g., mode-only or binary changes), and prints `0 files changed` when all entries are unmerged. Combines with `--dirstat` (shortstat first, then dirstat). |
| Summary | | `--summary` | Show a condensed summary of created/deleted files, detected renames, and mode changes (rename detection is on by default; `diff.renames=false` or `--no-renames` disables it). Plain content-only edits produce no line. |
| Directory stat | `-X[<param>,...]` | `--dirstat[=<param>,...]` | Show a per-directory distribution of changes instead of the patch (coexists with `--shortstat`, `--stat`, and `--summary`). Accepts bare `-X` / `--dirstat` (without swallowing a following revision or pathspec), glued short `-X<param>,...` (e.g., `-Xchanges,10`, `-Xcumulative`, `-Xchanges,noncumulative,3`, verified for plain and `-M`; `-C -C` copy detection remains pending), and `--dirstat=<param>,...`. Parameters: `changes` (default; Git spanhash byte damage where rearranged lines clamp to 1 and exact renames/mode-only changes contribute 0), `lines`, `files`, `noncumulative` (default; sub-threshold child directories roll up into their parent), `cumulative`, and a percentage cut-off (default 3%, truncated after one decimal; `0` lists all non-zero directories). `--cumulative` is a standalone synonym for `--dirstat=cumulative` and accumulates left-to-right with preceding `--dirstat=<param>` / `--dirstat-by-file` flags (e.g., `--dirstat=0 --cumulative [-M]`, `--dirstat-by-file --cumulative`); `--dirstat-by-file` is `--dirstat=files`. Only non-top-level directories are listed. |
| Directory stat by file | | `--dirstat-by-file[=<param>]` | Count changes by FILE rather than by changed line; identical to `--dirstat=files[,<param>]` (`<param>` accepts the same `cumulative`/percentage values, and combines left-to-right with `--cumulative`). |
| No-index | | `--no-index` | Diff two filesystem paths directly, without the index or a repository. Recurses directories, pairs a top-level file against a directory child, cleanly splits a file turned into a directory (delete file + add directory entries), accepts trailing directory pathspecs (`libra diff --no-index <dir-a> <dir-b> [--] <pathspec>...`; rejected with `LBR-CLI-002` when either root is not a directory), treats `/dev/null` on either side as creation or deletion (including `--binary` `GIT binary patch` payloads), preserves distinct source/destination paths across patch headers, `--name-only`, `--stat`, `--no-prefix`, `--src-prefix`, `--dst-prefix`, and binary summaries, and exits `0` when equal or `1` when different. Passing two positional paths implicitly enters `--no-index` both inside a repository (when at least one path lies outside the working tree) and outside any repository (including when upward repository discovery stops at `GIT_CEILING_DIRECTORIES`, supporting `--quiet`, `--ignore-all-space`, and `--ignore-space-at-eol`); 0/1-arg invocations and `--staged` outside a repository still exit `128`, and a single outside-repo path inside a repository is still rejected with `LBR-CLI-002`. |
| No patch | `-s` | `--no-patch` | Suppress the patch (diff body). Follows last-wins order with format flags including `--patch-with-raw`, `--patch-with-stat`, `--raw`, `--stat`, `--numstat`, `--shortstat`, `--summary`, `--name-only`, `--name-status`, `--dirstat`, and `--cumulative` (`--cumulative --no-patch` produces empty output; `--no-patch --cumulative` shows cumulative dirstat). Combine with `--exit-code` for a status-only check. |
| Exit code | | `--exit-code` | Still print the diff, but exit with code 1 when there are differences (0 otherwise). Unlike `--quiet`, the diff is not suppressed. Unmerged index entries count as differences under both working-tree and `--staged`/`--cached` comparisons. Combined with `--check` the two statuses **add**: see the `--check` row. |
| NUL output | `-z` | `--null` | NUL-terminate `--raw`/`--name-only`/`--name-status`/`--numstat` records. Raw renames and name-status fields become separate NUL fields; other modes are unaffected. |
| Whitespace check | | `--check` | Instead of the diff, warn about safety problems on added lines: trailing whitespace (`blank-at-eol`), space-before-tab in the indent (`space-before-tab`), space-only indentation when `core.whitespace` or `.gitattributes` enables `indent-with-non-tab` (with configurable `tabwidth=<n>`, default 8), leftover conflict markers (honoring `.gitattributes` `conflict-marker-size=<n>`, default 7 on unset or non-positive values), and new blank lines at EOF (`blank-at-eof`). Negated `core.whitespace` rules (`-trailing-space`, `-space-before-tab`, `-indent-with-non-tab`, `-tab-in-indent`, `-blank-at-eol`, `-blank-at-eof`) suppress the corresponding checks. `.gitattributes` `-whitespace` disables whitespace checks and highlights for matching paths while keeping conflict-marker detection active, and `whitespace=<rules>` overrides `core.whitespace` in both working-tree and `--cached` checks. Matches Git's format: `<path>:<line>: <message>.` followed by `+<line>` for whitespace issues, `<path>:<line>: leftover conflict marker` for conflict markers, and `<path>:<line>: new blank line at EOF.` for trailing blank lines. Exits 2 when any issue is found; takes precedence over other output modes. With `--exit-code` the two statuses **add**, matching Git: `0` with nothing to report, `1` for a difference with no damage, `2` for damage without `--exit-code`, and `3` (1 + 2) for a damaged difference. |
| Whitespace error highlight | | `--ws-error-highlight=<KIND>` | Control which diff lines highlight whitespace errors in colored output (comma-separated, repeatable: `new`, `old`, `context`, `default`, `all`, `none`; default `new`). Highlights trailing whitespace (including trailing `\r` unless `cr-at-eol` is enabled), `indent-with-non-tab` / `space-before-tab`, and new trailing blank lines at EOF (unless `-blank-at-eof` is set), honoring `diff.color.whitespace` / `color.diff.whitespace` and `.gitattributes` `whitespace` / `-whitespace`. |
| Reverse | `-R` | `--reverse` | Swap the two sides so additions become deletions and vice-versa (the patch that would undo the change). |
| Text | `-a` | `--text` | Treat all files as text: diff the content even of files detected as binary (a NUL byte in either side, or non-UTF-8 content), suppressing the "Binary files … differ" line. Libra's diff is text-based, so a non-UTF-8 change that is identical after lossy-UTF-8 conversion still shows "Binary files … differ". |
| Binary patch | | `--binary` | Emit a `GIT binary patch` (base85 `literal` chunks for both directions) for binary files instead of "Binary files … differ", including `--no-index --binary /dev/null <file>`. It implies `--full-index`. The patch is valid and appliable, but its compressed bytes are not byte-identical to Git's (Libra deflates with a different zlib and always emits `literal`, not Git's smaller-of-literal/delta). |
| Full index | | `--full-index` | Show full pre-image and post-image object IDs on patch `index` lines, including ordinary binary-marker diffs. |
| No prefix | | `--no-prefix` | Do not show any source or destination prefix (`a/` / `b/`), in both repository diffs and `--no-index`. |
| Source prefix | | `--src-prefix=<PREFIX>` | Replace the patch source prefix (including under `--no-index`). The CLI value overrides `diff.srcPrefix`; include any desired trailing slash. |
| Destination prefix | | `--dst-prefix=<PREFIX>` | Replace the patch destination prefix (including under `--no-index`). The CLI value overrides `diff.dstPrefix`; `-R` swaps the effective source/destination pair. |
| No external diff | | `--no-ext-diff` | Disable external diff drivers (`GIT_EXTERNAL_DIFF` and `diff.external`) for this run, forcing the built-in engine. |
| External diff | | `--ext-diff` | Allow an external diff driver (`GIT_EXTERNAL_DIFF` env var, taking precedence over `diff.external` config) to generate each file's patch using Git's 7-argument protocol (passing prefix-stripped paths under `--relative=<dir>`). Active by default when configured; this flag is the explicit opposite of `--no-ext-diff`. |
| Color moved lines | | `--color-moved[=<mode>]` | In colored output, highlight moved lines using `color.diff.oldMoved`, `color.diff.oldMovedAlternative`, `color.diff.newMoved`, and `color.diff.newMovedAlternative` (falling back to Git defaults). `plain` colors every moved line; `zebra` (and `default`/`blocks`/`dimmed-zebra`) enforces Git's 20-alphanumeric block-significance threshold and alternates adjacent moved blocks with `*Alternative` colors, composing with `--color-moved-ws=allow-indentation-change` for uniform per-block indentation shifts. `--color-moved=no` / `--no-color-moved` turns it off. Only affects colored output (a terminal or `--color=always`). |
| Moved-line whitespace | | `--color-moved-ws=<modes>` | Whitespace rules used when matching moved lines: `no` (clears every earlier mode), `ignore-space-at-eol`, `ignore-space-change`, `ignore-all-space`, `allow-indentation-change` (allows uniform indentation changes per moved block under `zebra`), comma-separated and repeatable; `no` clears every earlier mode and `allow-indentation-change` cannot be combined with an `ignore-*` mode. Unknown modes are `LBR-CLI-002`. |
| No moved-line color | | `--no-color-moved` | Do not color moved lines differently (the default; countermands an earlier `--color-moved`). |
| Break rewrites | `-B[<n>][/<m>]` | `--break-rewrites[=<n>][/<m>]` | Break complete rewrite changes into delete+create halves using Git's default thresholds (50% break, 60% merge, 400-byte minimum) or explicit `-B<n>[/<m>]` thresholds (including binary rewrite scoring): unpaired rewrites emit `dissimilarity index N%`, a `--summary` `rewrite <path> (<pct>%)` line, worktree OIDs under `-B --raw`, and full delete/add hunks; `-B -M` lets broken halves pair with added/deleted files. |
| Find renames | `-M[<n>]` | `--find-renames[=<n>]` | Detect renames: a deleted + added pair whose content is similar enough is reported as one rename (`similarity index N%` / `rename from`/`rename to`, and `R<score>` / `old => new` in the name-status/numstat/stat/summary surfaces, factoring shared directory prefixes and suffixes around `/` such as `d/{ => f}/e` and `d/f/{ => f}/e`). Detection is enabled at 50% by default, matching Git. Bare `-M` / `--find-renames` uses 50% without swallowing a following positional revision or numeric pathspec (such as `libra diff --numstat -M HEAD`, `libra diff -M HEAD~1 HEAD`, or `libra diff -M 50`); only attached `-M<n>` / `-M<n>%` or `--find-renames=<n>` sets an explicit threshold (a bare integer is read like Git as `0.<digits>`, so `-M5` is 50% and `-M100%` is exact-only). Exact matches are indexed by blob id; when either remaining side exceeds 1000 files, Libra preserves exact **and scored unique-basename** renames, skips only the quadratic exhaustive pass, and warns (see *Rename detection budgets*). The similarity index matches Git for typical content (a different chunk hash means contrived hash-collision inputs can differ); when several files are renamed at once the chosen old/new pairings can differ from Git's. `diff.renames=true|false|copies` is honored through the strict local → global → system cascade; truthy/unset values enable 50%, `copies`/`copy` degrades to plain rename detection since Libra has no `-C`, and `--no-renames`/`-M` always win. Invalid values fail closed with `LBR-CLI-002` before progress or diff output. The porcelain-only config is ignored by `diff-tree`, `diff-index`, and `diff-files`. |
| No renames | | `--no-renames` | Turn off rename detection, overriding the default, `diff.renames`, and an earlier `-M`/`--find-renames`. |
| Rename limit | `-l <n>` | | Override `diff.renameLimit` for this run (accepts Git integers with optional `k`/`m`/`g` suffix; `0` and negative values disable the cap; repeated `-l` uses last-wins). Non-integer values fail closed with `LBR-CLI-002`. When the limit skips the exhaustive inexact pass (preserving exact and unique-basename pairs), Libra prints a `warning:` naming `diff.renameLimit` on stderr (wording differs from Git's two-line warning). |
| Orderfile | `-O <orderfile>` | | Order output files according to line-by-line glob patterns in `<orderfile>` (accepts attached `-O<orderfile>` and separated `-O <orderfile>`; repeated `-O` uses last-wins; unmatched files appear last in original order). Empty lines and `#`-prefixed comments are skipped, `\#` escapes a literal `#`, and patterns match full paths or parent directory prefixes (`-O /dev/null` clears ordering). Supports FIFO orderfiles and combined-diff `-O` ordering (`DFP-11`). Missing, unreadable, oversized, or directory orderfiles fail closed with `LBR-IO-001`. `diff.orderFile` config fallback is not yet implemented. |
| Rotate output | | `--rotate-to=<file>` | Rotate the diff file order so output begins at repo-relative `<file>` and preceding files follow at the end (applied after `-O` and before `--relative`). Applies across `--name-only`, `--stat`, patches, and other formats; last-wins with `--skip-to`. When the diff is non-empty and `<file>` is absent, Libra rejects with `LBR-CLI-002` (Git exits 128 with `fatal: No such path '<file>' in the diff`). |
| Skip output | | `--skip-to=<file>` | Omit diff entries preceding repo-relative `<file>` so output starts at `<file>` (applied after `-O` and before `--relative`, updating `--stat`/`--shortstat`/JSON totals). Applies across `--name-only`, `--stat`, patches, and other formats; last-wins with `--rotate-to`. When the diff is non-empty and `<file>` is absent, Libra rejects with `LBR-CLI-002` (Git exits 128 with `fatal: No such path '<file>' in the diff`). |
| Relative | | `--relative[=<path>]` | Restrict the diff to a directory and show paths relative to it: with a value, `<path>` is resolved from the current directory; bare `--relative` uses the current directory. Files outside the directory are excluded and the prefix is stripped from displayed paths (also in `--stat`, JSON, and the `$1` path argument passed to `GIT_EXTERNAL_DIFF` / `diff.external` drivers). |
| No relative | | `--no-relative` | Show full repo-root-relative paths. This is Libra's default; accepted for Git parity and takes precedence over `--relative`. |
| Indent heuristic | | `--indent-heuristic` | Enable indentation-based hunk boundary compaction (matching Git's `--indent-heuristic`, composable with `--patience` and other diff algorithms). Off by default in Libra (unlike Git, which enables it by default); last-wins toggle with `--no-indent-heuristic`. |
| No indent heuristic | | `--no-indent-heuristic` | Disable the indent heuristic for hunk boundaries (Libra's default). Last-wins toggle with `--indent-heuristic`. |
| Textconv | | `--textconv` | Run textconv filters to make content human-diffable: a file whose `diff=<driver>` attribute from Git/Libra attribute sources names a driver with a configured `diff.<driver>.textconv` command has each side converted by that command before diffing. On by default for `diff` (like Git); this flag is the explicit opposite of `--no-textconv`. The resulting patch is for reading, not applying. A failing textconv command is a fatal error; textconv is not applied under `--check` or when `GIT_EXTERNAL_DIFF` / `diff.external` is active. |
| No textconv | | `--no-textconv` | Diff the raw content, skipping any textconv filter (countermands an earlier `--textconv`). |
| JSON | | `--json` | Emit structured JSON output. |
| Quiet | | `--quiet` | Suppress stdout; exit code 1 if differences exist (including differing `--no-index` / outside-repo file pairs and unmerged index entries under `--staged`/`--cached`, even with `-w`), 0 otherwise. When combined with `--output`, the file is still written. |

### Working-tree scan progress

The working-tree scan behind `libra diff` is a fast local read (a normal tree
finishes in tens of milliseconds), so there is no startup progress noise: the
`Scanning working tree ...` stderr hint only appears when the scan has actually
been running for more than 2 seconds (very large working trees), and it is
erased when the scan completes. Under the default `--progress=auto` the hint is
additionally TTY-gated — stderr redirected to a file or pipe (CI logs, `2>&1`)
never receives it, matching git's output conventions. `--progress=json` keeps
emitting immediate `diff_scan.start` NDJSON events for machine consumers, and
`--progress=none` suppresses everything. The hint never fires for `--staged`,
rev-vs-rev comparisons, or `--quiet`/`--json`/`--machine` runs — it only
describes the unstaged working-tree scan.

### Option Details

**`--old` / `--new`**

Compare two specific commits. `--new` requires `--old` to also be specified:

```bash
# Compare two commits
libra diff --old HEAD~3 --new HEAD

# Compare a tag to HEAD
libra diff --old v1.0 --new HEAD
```

**`--staged`**

Show what has been staged for the next commit:

```bash
libra diff --staged
libra diff --staged src/
```

**`--algorithm`**

Select Myers (the default), Myers-minimal, Patience, Histogram, or anchored Patience. `--anchored=<text>` is repeatable: a line qualifies only when it exists on both sides, is unique on both sides, and starts with at least one supplied text. Anchored Patience tries to keep each compatible qualifying line as context rather than a delete/insert pair.

Backend selectors otherwise use last-one-wins precedence. Matching Git, anchors are retained while a named `--algorithm` or `--histogram` makes them dormant, so a later `--anchored` reactivates the retained list; the `--patience` shorthand explicitly clears earlier anchors. `--minimal` is an independent quality request: it selects Myers-minimal only when Myers is active.

```bash
libra diff --algorithm patience
libra diff --minimal
libra diff --histogram
libra diff --anchored='fn ' --anchored='struct '
```

**`--output`**

Write diff output to a file. Useful for saving diffs for review:

```bash
libra diff --output changes.patch
libra diff --staged --output staged.diff
```

**Summary formats:**

```bash
# Just file names
libra diff --name-only

# File names with status letters
libra diff --name-status
# Output: M	src/main.rs
#         A	src/new_file.rs

# Machine-friendly counts
libra diff --numstat
# Output: 5	2	src/main.rs

# Visual bar graph
libra diff --stat
# Output:  src/main.rs | 7 +++++--
```

**Pickaxe filters:**

```bash
# Files where the literal's occurrence count changed
libra diff -S'old_api' --name-only

# Files with matching added or removed lines
libra diff -G'unsafe\(' --name-status
```

`-S` and `-G` compose with pathspecs, `--diff-filter`, review output modes,
JSON, and exit-code checks. Filtering happens before a configured external diff
driver runs, so the driver is invoked only for selected file pairs. Textconv is
on by default and `-S` reuses the already-converted side content without running
the command twice; pass `--no-textconv` to search raw bytes. In AI-mediated
`run_libra_vcs`, pickaxe remains approval-gated unless both `--no-textconv` and
`--no-ext-diff` are present, because those configured filters can execute shell
commands.

## Common Commands

```bash
# Show unstaged changes
libra diff

# Show staged changes
libra diff --staged

# Compare two commits
libra diff --old HEAD~1 --new HEAD

# Show diff stats for a subdirectory
libra diff --stat src/

# Emit NUL-safe object/mode metadata and filter review paths
libra diff --raw -z
libra diff --name-only --diff-filter=AM

# Search changed file pairs by literal/regex count or changed-line regex
libra diff -S'old_api' --name-only
libra diff -S'foo[0-9]+' --pickaxe-regex --name-only
libra diff -G'handler_v[0-9]+' --name-status

# Show full patch object IDs with explicit path prefixes
libra diff --full-index --src-prefix=old/ --dst-prefix=new/

# Patch with a different amount of context (0, or more than the default 3)
libra diff -U0
libra diff --unified=5 src/main.rs

# Ignore whitespace-only changes (re-indentation shows nothing)
libra diff -w

# Ignore only changes in the amount of whitespace (a  b == a b)
libra diff -b

# Ignore changes that are only blank lines or match a regex
libra diff --ignore-blank-lines
libra diff -I'^# ' -I'TODO'

# Save diff to a file
libra diff --output my.patch

# JSON output for agents
libra --json diff --staged
```

## Configuration Defaults

When no command-line prefix override is present, patch path prefixes honor
the strict local → global → system cascade. `diff.noPrefix=true` removes both
prefixes; otherwise `diff.mnemonicPrefix=true` selects `i/`/`w/`, `c/`/`w/`,
`c/`/`i/`, or `c/`/`c/` for index–worktree, commit–worktree, commit–index, or
commit–commit comparisons.
`-R` swaps the selected pair. When neither boolean is enabled,
`diff.srcPrefix` and `diff.dstPrefix` replace `a/` and `b/` independently; values
are used verbatim, so include a trailing slash if desired. The precedence is
`noPrefix` → `mnemonicPrefix` → custom prefixes → `a/`/`b/`. Invalid booleans and
unreadable local/global config fail before progress/output; unreadable or
unsupported system scope is skipped under the established config contract.
Exception: a global config store whose schema is newer than this Libra binary
is skipped with a one-time deduplicated warning instead of failing (see
`LBR-CONFIG-001`).
Prefix rewriting happens after
`--relative`, applies to built-in rename/binary and `commit -v` patches, and does
not alter verbatim external-diff output. Like Git, `commit -v` always uses the
built-in staged diff and ignores `diff.external`. `--src-prefix` and
`--dst-prefix` override their respective configured values; when both are given,
irrelevant prefix defaults are not read. `-R` swaps the resulting pair.

### Rename detection budgets

`diff.renameLimit` (like Git) bounds the quadratic inexact-rename pass: when the
number of rename sources *or* destinations exceeds the limit, the exhaustive
inexact pass is skipped and a warning is emitted, but the cheap stages that run
before the gate still report — exact (blob-id) renames **and** scored
unique-basename pairs (a lone `foo.rs` on each side, pairing only when its
similarity still meets the threshold). The
value is a non-negative integer through the strict local → global → system
cascade; `0` means "no per-side limit"; the default is 1000. CLI `-l <n>`
overrides `diff.renameLimit` for a single run (`0` and negative values mean
unlimited; non-integer values fail closed with `LBR-CLI-002`; the skipped-pass
stderr warning contains `warning:` and `diff.renameLimit`, though its phrasing
differs from Git's). `diff.renameComparisonBudget`
caps the total number of similarity comparisons, charged per comparison across
BOTH the unique-basename and the exhaustive stages: a non-negative integer
where `0` means "unlimited" (the default). When the budget is spent, the stage
then running stops and no further comparisons happen — pairs already scored
(exact, plus the unique-basename pairs already paired by then) survive, the
exhaustive pass's results are discarded wholesale (a partial result would be
order-dependent), and a warning is emitted. Note the distinction: the limit
always keeps every scored unique-basename pair; the budget only keeps the ones
already scored. Both values fail closed with
`LBR-CLI-002` on an invalid (non-integer/negative) setting before any diff
output.

Inexact rename content loads for repository blobs share `status`'s
`ObjectReadBudget` (2 MiB per object / 64 MiB total / 64 objects / 5s batch).
A hung object-store read is cancelled by recycling the out-of-process I/O
helper; the affected candidate is skipped rather than stalling the whole
rename pass.

## Human Output

Supported output modes:

- Default unified diff (with ANSI color when terminal is detected)
- `--raw` (mode/object/status records; combine with `-z` for arbitrary path names)
- `--name-only`
- `--name-status`
- `--numstat`
- `--stat` (binary files marked `Bin`, unmerged entries marked `Unmerged`; tune with `--stat-count=<N>` and `--stat-name-width=<N>`)
- `--compact-summary` (`--stat` plus new/gone/executable/symlink annotations)
- `--shortstat` (just the trailing summary line of `--stat`, matching Git's zero-count omission rules and composable with `--dirstat`)
- `-X[<param>,...]` / `--dirstat[=<param>,...]` (per-directory change distribution, including `noncumulative` sub-threshold child roll-up and glued `-X<param>` syntax)
- `--summary` (condensed create/delete/rename/mode-change summary; renames are detected by default unless disabled)
- `-s` / `--no-patch` suppresses the patch body (for status-only checks)
- `--exit-code` still prints the diff but exits `1` when there are differences (with `--check` the two statuses add)
- `--diff-filter=<FILTER>` restricts all output, JSON, and exit-code decisions to the selected change kinds
- `-z` / `--null` NUL-terminates `--raw`/`--name-only`/`--name-status`/`--numstat` records (raw rename and name-status path fields become separate NUL fields)
- `--check` scans added lines for trailing whitespace, space-before-tab, leftover conflict markers, and new blank lines at EOF, printing Git-compatible `<path>:<line>: <message>.` + `+<line>` diagnostics; any hit exits `2`, and with `--exit-code` the statuses add (`3` for a damaged difference)
- `--quiet` suppresses stdout and uses exit `1` to signal that differences exist

By default these machine-oriented diff modes report only tracked/index-vs-worktree changes. Untracked files, including an untracked `.libraignore`, do not appear and do not make `--quiet` or `--exit-code` fail.

Unmerged conflict paths are shown with `diff --cc <path>` headers in the default working-tree diff.

`--output <file>` writes human-readable output to a file. In `--quiet` mode the file is still written, but differences still return exit `1`. In `--json` mode this flag is ignored and output always goes to stdout.

Output is automatically paged when connected to a terminal.

## Structured Output (JSON)

```json
{
  "ok": true,
  "command": "diff",
  "data": {
    "old_ref": "index",
    "new_ref": "working tree",
    "files": [
      {
        "path": "tracked.txt",
        "status": "modified",
        "insertions": 1,
        "deletions": 0,
        "hunks": [
          {
            "old_start": 1,
            "old_lines": 1,
            "new_start": 1,
            "new_lines": 2,
            "lines": [" tracked", "+updated"]
          }
        ]
      }
    ],
    "total_insertions": 1,
    "total_deletions": 0,
    "files_changed": 1
  }
}
```

The `status` field is one of: `added`, `deleted`, `modified`, or `renamed`. A
`renamed` entry (detected by default unless disabled, with `-M` available to set
the threshold) additionally carries
`rename_from` (the original path; `path` holds the new name) and `similarity`
(the similarity index as a whole percent), e.g.:

```json
{
  "path": "src/new.txt",
  "status": "renamed",
  "rename_from": "src/old.txt",
  "similarity": 90,
  "insertions": 1,
  "deletions": 1,
  "hunks": [ /* ... */ ]
}
```

A binary file (unless `--text`) carries `binary` as a `[old_size, new_size]` byte-count pair, its `insertions`/`deletions` are `0`, and `hunks` is empty.

The `old_ref` and `new_ref` fields indicate what was compared (e.g., `"index"`, `"working tree"`, `"HEAD"`, or a commit reference).

## Design Rationale

### Positional revisions and `--old` / `--new`

Git-style positional revisions are supported: `libra diff A` (A vs working tree), `libra diff A B` (identical to `A..B`), `libra diff A...B` (merge-base(A,B) vs B), and `libra diff --staged A` (A vs index). Disambiguation matches Git: everything after `--` is always a path; a pre-`--` token that is both a revision and an existing file is an error (`ambiguous argument '<tok>': both a revision and a filename`), and one that is neither errors with `unknown revision or path not in the working tree` (glob pathspecs like `*.c` are exempt). These errors exit 129 with `LBR-CLI-002`/`LBR-CLI-003` (Libra's CLI-error convention; Git exits 128 here). More than two revisions is rejected — Git ≥2.38's combined-diff form for merges is a declined surface.

The Libra-only named flags (`--old`, `--new`) remain the ambiguity-free programmatic form — when either is given, every positional is a pathspec and no revision interpretation happens at all. This is valuable for AI agents constructing commands: there is exactly one way to express each intent, with no name-collision hazard.

### Why Myers as the default algorithm?

Myers is both Git's default and the algorithm used by Libra's underlying built-in diff before any post-processing. Keeping it as the public default makes the documented and actual behavior agree and avoids a redundant second pass. Patience is useful for reordered code, Histogram favors uncommon anchors in repetitive files, and Anchored lets callers name unique line prefixes that should remain stable boundaries. Libra's Myers implementation runs without a deadline and finds a shortest edit script, so `--minimal`/`myersMinimal` intentionally produce the same output as ordinary Myers rather than acting as a silent approximation.

### The `--cached` alias

`--cached` is accepted as a Git-compatible visible alias for `--staged` (the canonical Libra spelling, matching `libra status` and `libra restore --staged`).

### Why `--new` requires `--old`?

Allowing `--new` without `--old` would create an ambiguous comparison (new compared to what?). Requiring `--old` when `--new` is specified makes the comparison explicit and predictable. For the common case of comparing against HEAD, use `--staged` instead.

### `--word-diff` and `--color-words`

`--word-diff[=<mode>]` re-renders at word granularity in `plain` (default), `color`, `porcelain`, or `none` mode. By default words are whitespace-delimited. `--word-diff-regex=<regex>` instead treats every non-overlapping Rust-regex match as a word and implies plain mode when no mode was selected; unmatched text is ignored for comparison but the new side's delimiters remain visible. `--color-words[=<regex>]` combines color mode with the optional tokenizer and forces word colors under the automatic color policy even through redirected stdout; global `--color=never` still wins. Explicit `--word-diff-regex` takes precedence when both regex forms are supplied.

## Parameter Comparison: Libra vs Git vs jj

| Parameter | Libra | Git | jj |
|-----------|-------|-----|----|
| Unstaged changes | `diff` (default) | `diff` (default) | `jj diff` (shows all uncommitted) |
| Staged changes | `--staged` | `--staged` / `--cached` | N/A (no staging area) |
| Two commits | `--old <A> --new <B>` | `<A> <B>` or `<A>..<B>` | `--from <A> --to <B>` |
| Pathspec filter | `<pathspec>...` | `-- <pathspec>...` | `<paths>...` |
| Algorithm | `--algorithm=<myers|myersMinimal|patience|histogram>` plus `--minimal`/`--patience`/`--histogram`/repeatable `--anchored=<text>` | `--diff-algorithm` (patience/histogram/myers/minimal) plus shorthands including `--anchored` | N/A (uses internal algorithm) |
| Output to file | `--output <file>` | `--output <file>` | N/A (use shell redirect) |
| Name only | `--name-only` | `--name-only` | `--name-only` |
| Name with status | `--name-status` | `--name-status` | N/A |
| Numeric stats | `--numstat` | `--numstat` | `--stat` (combined) |
| Stat summary | `--stat` (`Bin`, `Unmerged`, `--stat-count=<N>`, `--stat-name-width=<N>`) | `--stat`, `--stat-count`, `--stat-name-width` | `--stat` |
| Short stat | `--shortstat` (Git zero-count rules; composes with `--dirstat`) | `--shortstat` | N/A |
| Directory stat | `-X[<param>,...]` / `--dirstat[=<param>,...]` / `--dirstat-by-file[=<param>,...]` / `--cumulative` (repeated flags accumulate left-to-right across `changes`/`lines`/`files`, `noncumulative`/`cumulative`, `-M`, and `-C -C`) | `-X` / `--dirstat` / `--dirstat-by-file` / `--cumulative` | N/A |
| Summary | `--summary` | `--summary` | `--summary` |
| Raw metadata | `--raw` (`-z` supported) | `--raw` (`-z` supported) | N/A |
| Change filter | `--diff-filter=<FILTER>` | `--diff-filter=<FILTER>` | N/A |
| String pickaxe | `-S <STRING>` (plus `--pickaxe-regex`) | `-S <STRING>` (`--pickaxe-regex`) | N/A |
| Regex pickaxe | `-G <REGEX>` (Rust regex dialect) | `-G <REGEX>` | N/A |
| Compact stat | `--compact-summary` | `--compact-summary` | N/A |
| Full patch IDs | `--full-index` (`--binary` implies it) | `--full-index` | N/A |
| Patch prefixes | `--src-prefix` / `--dst-prefix` | `--src-prefix` / `--dst-prefix` | N/A |
| Suppress patch | `-s` / `--no-patch` | `-s` / `--no-patch` | N/A |
| Exit code | `--exit-code` | `--exit-code` | N/A |
| NUL-terminated output | `-z` / `--null` (raw/name/numstat) | `-z` | N/A |
| Whitespace check | `--check` & `--ws-error-highlight` (`trailing-space`, `space-before-tab`, `indent-with-non-tab`, `tab-in-indent`, `incomplete-line`/`-incomplete-line` emitting `<path>:<line>: no newline at the end of file.`, `cr-at-eol`, `blank-at-eof`, conflict markers; `tab-in-indent` + `indent-with-non-tab` conflict exits 128) | `--check` / `core.whitespace` | N/A |
| Reverse diff | `-R` / `--reverse` | `-R` | N/A |
| Treat as text | `-a` / `--text` (force content diff of binary files) | `-a` / `--text` | N/A |
| Word diff | `--word-diff[=<mode>]` / `--word-diff-regex=<regex>` / `--color-words[=<regex>]` (Rust regex dialect) | `--word-diff` / `--word-diff-regex` / `--color-words` | N/A |
| Binary diff (binary patch) | `--binary` (valid/appliable; compressed bytes differ from Git's) | `--binary` | N/A |
| Context lines | `-U<n>` / `--unified=<n>` (default 3) | `-U<n>` / `--unified=<n>` | `--context <n>` |
| Ignore whitespace | `-w` / `--ignore-all-space` | `-w` / `--ignore-all-space` | N/A |
| Ignore whitespace amount | `-b` / `--ignore-space-change` | `-b` / `--ignore-space-change` | N/A |
| Ignore EOL whitespace | `--ignore-space-at-eol` | `--ignore-space-at-eol` | N/A |
| Ignore blank lines | `--ignore-blank-lines` | `--ignore-blank-lines` | N/A |
| Ignore matching lines | `-I <REGEX>` / `--ignore-matching-lines=<REGEX>` (repeatable; Rust regex dialect) | `-I <REGEX>` / `--ignore-matching-lines=<REGEX>` | N/A |
| Color | Auto (terminal detection) | `--color` / `--no-color` | `--color` / `--no-color` |
| Disallow external diff | `--no-ext-diff` (disables the configured `diff.external` driver, forcing the built-in engine) | `--no-ext-diff` | N/A |
| External diff tool | `diff.external` + `--ext-diff` / `--no-ext-diff` | `diff.external` + `--ext-diff` / `--no-ext-diff` (GIT_EXTERNAL_DIFF protocol; patch output only) | `--tool <name>` |
| Quiet (exit code only) | `--quiet` | `--quiet` | N/A |
| JSON output | `--json` | Not supported | N/A |
| Break rewrites | `-B[<n>][/<m>]` / `--break-rewrites[=<n>][/<m>]` (binary rewrite scoring, `--summary` rewrite line, `-B --raw` worktree OID) | `-B[<n>][/<m>]` / `--break-rewrites[=<n>][/<m>]` | N/A |
| Rename detection | `-M[<n>]` / `--find-renames[=<n>]` plus `-l <n>` and `diff.renames` / `diff.renameLimit` (default true; bare `-M`/`--find-renames` preserves following revisions/pathspecs; `=>` brace compression factors shared prefix/suffix across `/`; `-w`/`-b`/`--ignore-space-at-eol` preserve `index` header on whitespace-only renames) | `-M` / `--find-renames`, `-l <n>`, `diff.renames` default true | Automatic |
| Output ordering | `-O <orderfile>` (including FIFOs and combined-diff `-O`), `--rotate-to=<file>`, `--skip-to=<file>` (`diff.orderFile` not yet implemented; missing rotate/skip target returns `LBR-CLI-002`) | `-O <orderfile>`, `diff.orderFile`, `--rotate-to=<file>`, `--skip-to=<file>` | N/A |
| Moved-line color | `--color-moved[=<mode>]` / `--no-color-moved` (`blocks`/`dimmed-zebra`/`zebra`/`plain`, `diff.colorMoved`, `MIN_ALNUM_COUNT=20` rewind, unified across `diff`/`log`/`show`) | `--color-moved[=<mode>]` | N/A |
| Textconv | `--textconv` / `--no-textconv` (on by default; Git/Libra attributes `diff=<driver>` + `diff.<driver>.textconv`) | `--textconv` / `--no-textconv` | N/A |
| Copy detection | `-C[<n>]` / `--find-copies[=<n>]`, `-C -C` / `--find-copies-harder`, and `diff.renames=copies\|copy` (`-l <n>` / `diff.renameLimit` degrades `-C -C` to modified sources or skips exhaustive detection with Git warnings); Git C-style path quoting honors `core.quotePath` (default `true`) | `-C` / `--find-copies` / `--find-copies-harder` | N/A |
| Three-dot diff | `<A>...<B>` (from merge base) | `<A>...<B>` (merge base) | N/A |

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Outside a repository | `LBR-REPO-001` | 128 |
| Invalid revision | `LBR-CLI-003` | 129 |
| Invalid `-G`, `-S --pickaxe-regex`, or `-I` regular expression | `LBR-CLI-002` | 129 |
| Failed to read the index or object store | `LBR-REPO-002` | 128 |
| Failed to read a file | `LBR-IO-001` | 128 |
| Failed to write the output file | `LBR-IO-002` | 128 |

## Wave AD Notes (`DFP-04`, `DFP-07`, `DFP-11`, `DFP-15`, `DFP-23`, `PLM-05`)

- `-B<n>[/<m>]` / `--break-rewrites[=<n>][/<m>]` supports explicit rewrite thresholds, binary rewrite scoring, `--summary` rewrite lines, and `-B --raw` worktree OIDs (`DFP-04`).
- Multi-tree `--cc --raw` supports 4-tree and 40-tree comparisons (`t4038#7-#9`) alongside `--combined-all-paths` and the new [`libra mktree`](mktree.md) plumbing command (`DFP-07`).
- `-O <orderfile>` supports FIFO orderfiles and applies to combined diffs (`DFP-11`).
- `--color-moved` supports `blocks`, `dimmed-zebra`, `zebra`, and `plain` modes with `diff.colorMoved` config fallback and Git's `MIN_ALNUM_COUNT=20` rewind semantics unified across `diff`, `log`, and `show` (`DFP-15`).
- `GIT_EXTERNAL_DIFF` passes the live working-tree path when diffing against the worktree, handles typechanges cleanly, and honors `--output` (`DFP-23`).
- Working-tree `diff` honors `CE_VALID` (`update-index --assume-unchanged`) index entries (`PLM-05`).
## Wave AE Notes (`DFP-02`, `DFP-28`, `GIC-11`)

- Exposes `-p` / `--patch` explicitly alongside existing patch output modes (`DFP-02`).
- Skips `textconv` filters during `--stat`-only diffs where patch text is not rendered (`t4030#18` / `TC-1173`; `GIC-11`).
- Applies per-driver `diff.<driver>.xfuncname` and `diff.<driver>.funcname` hunk-header patterns (`DFP-28`).
## Wave AF Notes (`LSD-22`, `LSD-25`, `LSD-26`)

- Adds `--line-prefix=<prefix>`, `--output-indicator-new`, `--output-indicator-old`, `--output-indicator-context`, and `--no-color-moved-ws` (`DEFER-DIFF-14`).
- Aligns per-file `--diff-filter` across all diff modes (including root commits, hyphen values, and exit-`129` `unknown change class` diagnostics).

## Wave AG Notes (`PLM-09`, `GIC-09`)

- **Word-diff & color-moved parity (`PLM-09` / `#839`)**: decouples `--word-diff=plain --color=always` delimiters (`[-...-]`, `{+...+}`) from ANSI color codes, resolves per-file `.gitattributes` `diff.<driver>.wordRegex` > `diff.wordRegex` > default (`TC-1309`, `TC-1310`), performs xdiff shifted/merged group compaction & re-diff for `--histogram` (`t4074`), and supports `ColorMovedMode::Plain` (`TC-1193`).
- **Global attributes & bare rev-vs-rev diff (`GIC-09` / `#801`)**: honors global `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE` (with bounded tag peeling) and bare-repository `<storage>/info/attributes`, and supports bare-repository revision-vs-revision `libra diff <rev1> <rev2>`.

## Wave AH Notes (`GIC-02`, `GIC-14`)

- **`diff.indentHeuristic` & `core.quotePath` (`GIC-02` / `#557`)**: defaults `diff.indentHeuristic` to `true` (overridable via config/`-c` and `--[no-]indent-heuristic`, `TC-1270..1282`) and honors cascaded `core.quotePath` across diff and stat formatters (`TC-1164`).
- **Bare invocation (`GIC-14` / `#944`)**: tree/commit-vs-commit `diff` remains bare-capable under global `--bare`, while working-tree `diff` fails closed when no worktree is active.
