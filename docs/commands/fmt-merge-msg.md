# `libra fmt-merge-msg`

Produce a merge commit message from `FETCH_HEAD`-formatted input.

## Synopsis

```sh
libra fmt-merge-msg [--log[=<n>] | --no-log] [--into-name <name>] [-F <file> | --file <file>]
```

## Description

`libra fmt-merge-msg` reads `FETCH_HEAD`-formatted lines (`<oid>\t<not-for-merge>\t<label>`) from standard input (or from a file given with `-F` / `--file`) and writes the composed merge commit message to standard output.

Entries marked `not-for-merge` are ignored. Empty input or input where every entry is marked `not-for-merge` exits `0` with empty stdout. Malformed lines, unparseable object IDs, or missing objects fail closed with exit code `129` (`LBR-CLI-002`) and write nothing to stdout.

When `--log` (or `--log=<n>`) is supplied, `libra fmt-merge-msg` appends a Git-style `* <label>:` shortlog block (defaulting to at most 20 commit titles, adding `(<total> commits)` and `  ...` when truncated). When multiple authors or a committer different from the current user contributed to the merged branch, `# By ...` and `# Via ...` statistics lines are emitted before the shortlog using `core.commentChar` (default `#`) as the line prefix; the `* <label>:` bullet is not affected by `core.commentChar`.

## Options

- `--log[=<n>]`: Include up to `<n>` commit titles from the merged branch in the shortlog (default `20` when no value is given).
- `--no-log`, `--log=0`: Suppress both the shortlog block and author/committer statistics lines.
- `--into-name <name>`: Format the merge subject as if merging into `<name>` instead of the current branch (`main` and `master` suppress `into <name>`).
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

Matches `git fmt-merge-msg` for single-target `FETCH_HEAD` formatting, `--log[=<n>]` / `--no-log` / `--log=0`, `--into-name`, `-F`/`--file`, and `core.commentChar` statistics prefixes. Multi-target octopus aggregation (`Merge branches 'a' and 'b'`) and annotated-tag message folding are tracked in follow-up plans.
