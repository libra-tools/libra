# `libra fmt-merge-msg`

Produce a merge commit message from `FETCH_HEAD`-formatted input.

## Synopsis

```sh
libra fmt-merge-msg [--log[=<n>] | --no-log] [--into-name <name>] [-F <file> | --file <file>]
```

## Description

`libra fmt-merge-msg` reads `FETCH_HEAD`-formatted lines (`<oid>\t<not-for-merge>\t<label>`) from standard input (or from a file given with `-F` / `--file`) and writes the composed merge commit message to standard output.

Entries marked `not-for-merge` are ignored. Empty input or input where every entry is marked `not-for-merge` exits `0` with empty stdout. Malformed lines, unparseable object IDs, missing objects, non-commit tag targets, or invalid `--into-name` values (empty, whitespace-only, or containing control characters) fail closed with exit code `129` (`LBR-CLI-002`) and write nothing to stdout.

Annotated and nested (up to depth 16) tag OIDs are peeled to their underlying commit; signed tag PGP armor blocks are stripped and non-empty tag message bodies are folded into the merge message for both `--no-log` and `--log[=<n>]` (appearing before `# By` / `# Via` statistics and `* tag '<name>':` shortlog sections when `--log` is enabled). Multiple targets aggregate cleanly into `Merge branches ...` or `Merge tags ...` subjects. Destination suppression (`into <name>`) honors cascaded `merge.suppressDest` multi-valued glob configuration (`WM_PATHNAME` matching, empty-string reset, and append-after-clear; suppressing `main` and `master` by default when unset).

When `--log` (or `--log=<n>`) is supplied, `libra fmt-merge-msg` appends a Git-style `* <label>:` shortlog block (defaulting to at most 20 commit titles, adding `(<total> commits)` and `  ...` when truncated). When multiple authors or a committer different from the current user contributed to the merged branch, `# By ...` and `# Via ...` statistics lines are emitted before the shortlog using `core.commentChar` (default `#`) as the line prefix; the `* <label>:` bullet is not affected by `core.commentChar`.

## Options

- `--log[=<n>]`: Include up to `<n>` commit titles from the merged branch in the shortlog (default `20` when no value is given).
- `--no-log`, `--log=0`: Suppress both the shortlog block and author/committer statistics lines (annotated tag message bodies are still folded).
- `--into-name <name>`: Format the merge subject as if merging into `<name>` instead of the current branch (destination suppression follows `merge.suppressDest`, defaulting to `main`/`master`; empty, whitespace-only, or control-character values fail closed with `LBR-CLI-002`, exit `129`).
- `-F <file>`, `--file <file>`: Read `FETCH_HEAD`-formatted input from `<file>` (`-` reads stdin).

## Examples

```sh
# Format a merge subject from FETCH_HEAD on stdin
libra fmt-merge-msg < .libra/FETCH_HEAD

# Include up to 5 commit titles and author/committer statistics from a file
libra fmt-merge-msg --log=5 -F .libra/FETCH_HEAD

# Emit only the subject line without shortlog or statistics
libra fmt-merge-msg --no-log < .libra/FETCH_HEAD

# Format as if merging into a non-default branch
libra fmt-merge-msg --into-name=topic < .libra/FETCH_HEAD
```

## Compatibility

Matches `git fmt-merge-msg` for single- and multi-target `FETCH_HEAD` formatting (`Merge branches ...`, `Merge tags ...`), annotated/nested/signed tag peeling and message folding (rejecting non-commit tags exit `129` `LBR-CLI-002`), cascaded `merge.suppressDest` glob suppression (including empty-value reset and append-after-clear), `--into-name` validation, `--log[=<n>]` / `--no-log` / `--log=0`, `-F`/`--file`, and `core.commentChar` statistics prefixes.
