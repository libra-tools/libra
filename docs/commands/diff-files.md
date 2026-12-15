# `libra diff-files`

Show the differences between the index and the working tree — a plumbing entry
point that reuses the one `diff` engine (see [`diff`](diff.md)).

## Synopsis

```
libra diff-files [-p] [-s] [--raw] [--patch-with-raw] [--patch-with-stat] [--stat] [--numstat] [--shortstat] [--summary] [--compact-summary] [-X|--dirstat[=<param>,...]] [--cumulative] [--dirstat-by-file[=<param>,...]] [--name-only] [--name-status] [--exit-code] [--quiet] [[--] <path>...]
```

## Description

`diff-files` compares the index with the working tree through the shared diff
engine, retaining Git plumbing stat-based candidate selection. Path limiters are
accepted either as bare positional arguments (`libra diff-files -p <path>...`) or
after `--` (`libra diff-files -p -- <path>...`); as Git plumbing it
ignores porcelain `diff.renames`. Global output flags such as
`libra --json diff-files` still apply.

Like Git's plumbing, the **default output is raw**. `--name-status` prints Git's
`A`/`M`/`D`/`R` letters (for example `A\tnew.txt` for an intent-to-add entry).
The worktree side is **stat-based**: a stat-dirty entry whose content is
unchanged is reported `M` with an all-zero worktree sha, without hashing — the
same contract behind `git diff-files` and `t3700-add.sh#24`. The status letter
follows entry presence, not content emptiness: an empty tracked blob whose stat
was invalidated (for example by `read-tree`) is `M`, not `A`, and a worktree
file truncated to zero bytes is `M`, not `D`.

With explicit `text`, `eol=lf`, or `eol=crlf`, `-p` compares clean worktree
content (CRLF pairs become LF). Its patch may therefore be empty even when
stat-based raw/name output still reports `M` with a zero worktree OID.
`--quiet` and `--exit-code` retain that stat-based difference result, including
exit `1` with an empty patch. Use [`diff`](diff.md) for content-based clean
checks. `-text` preserves bytes; `text=auto` also converts text input while protecting binary and historical CRLF index content; see [add](add.md) for limits. Stored objects
are not converted, and the command does not refresh the index or rewrite
worktree files. A failure while reading content or attributes for a patch is
an error, not an empty successful patch.

In legacy symlink worktrees, content comparisons read `info/attributes` from the resolved metadata directory. Attribute files must be readable regular files; symlink attribute files are rejected. Raw output and difference exit codes keep the stat-based behavior described above.


Plumbing raw records use full-width object ids (40-hex SHA-1 / 64-hex SHA-256) and a full-width all-zero id for the missing side (e.g. the worktree side of `diff-index`/`diff-files`). `-p --raw` prints the raw records, a blank line, then the patch, matching Git.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `-p`, `--patch` | Emit a patch instead of raw records. Follows command-line last-wins order with `-s`/`--no-patch` (`--no-patch --patch` and `-s -p` emit a patch; `--patch --no-patch` suppresses output); combines with `--raw` (`-p --raw`, `--raw -p`, `-s -p --raw`) to emit raw records, a blank line, and the patch. | `libra diff-files -p` |
| `--raw` | Force raw records (the default; repeatable). Follows command-line last-wins order with `-s`/`--no-patch` (`--no-patch --raw` and `--raw --no-patch --raw` emit raw; `--raw --no-patch` and `--raw --raw --no-patch` suppress output). | `libra diff-files --raw` |
| `--patch-with-raw` | Emit raw records, a blank line, and a unified patch (same as `-p --raw`), routed through the shared diff renderer with explicit `--no-ext-diff` so configured `diff.external` drivers are bypassed by default. Follows command-line last-wins order with `-s`/`--no-patch` (`--patch-with-raw --no-patch` suppresses output; `--no-patch --patch-with-raw` emits raw + patch). Empty/path-filtered diffs emit nothing and exit `0`; when a stat-dirty entry emits a raw record with an empty patch, the raw record is followed by a trailing blank line (two LFs), matching Git. | `libra diff-files --patch-with-raw` |
| `--patch-with-stat` | Emit a diffstat summary, a blank line, and a unified patch from a single diff pass. Follows command-line last-wins order with `-s`/`--no-patch` (`--patch-with-stat --no-patch` suppresses output; `--no-patch --patch-with-stat` emits stat + patch). | `libra diff-files --patch-with-stat` |
| `--stat` | Generate a diffstat summary. Cleared by a later `-s`/`--no-patch`; a preceding `-s`/`--no-patch` is overridden (`--no-patch --stat` emits diffstat, `--stat -s` suppresses output, `--stat -s -p` emits patch only). | `libra diff-files --stat` |
| `--numstat` | Generate machine-readable insertion/deletion counts per file. Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --numstat` |
| `--shortstat` | Output only the last line of `--stat` (files changed, insertions, deletions). Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --shortstat` |
| `--summary` | Output a condensed summary of extended header information (creations, deletions, mode changes). Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --summary` |
| `--compact-summary` | Output a condensed summary of extended header information inside the diffstat. Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --compact-summary` |
| `-X`, `--dirstat[=<param>,...]` | Output the per-directory distribution of changes. Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --dirstat` |
| `--cumulative` | Synonym for `--dirstat=cumulative`. Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --cumulative` |
| `--dirstat-by-file[=<param>,...]` | Synonym for `--dirstat=files[,<param>,...]`, counting changed files rather than lines. Follows left-to-right clearing/override order with `-s`/`--no-patch`. | `libra diff-files --dirstat-by-file` |
| `--name-only` | Print changed path names only. | `libra diff-files --name-only` |
| `--name-status` | Print the status letter for each changed path. | `libra diff-files --name-status` |
| `-s`, `--no-patch` | Suppress diff output and clear all 11 prior format flags (`--raw`, `--stat`, `--numstat`, `--shortstat`, `--summary`, `--compact-summary`, `--dirstat`, `--cumulative`, `--dirstat-by-file`, `--patch-with-raw`, `--patch-with-stat`, plus `-p`/`--patch`) left-to-right: `--<format> -s` suppresses output, `--no-patch --<format>` keeps the trailing format, and `--<format> -s -p` emits patch-only output identical to `diff-files -p`. | `libra diff-files -s` |
| `--exit-code` | Exit 1 when there are differences instead of the default 0. | `libra diff-files --exit-code` |
| `--quiet` | Print nothing and exit 1 when there are differences. | `libra diff-files --quiet` |
| `-z`, `--null` | Use NUL record/field terminators without pathname quoting (`DFP-02`). | `libra diff-files -z` |
| `-U<n>`, `--unified=<n>` | Generate diffs with `<n>` lines of context (`DFP-02`). | `libra diff-files -p -U5` |
| `--check` | Warn on whitespace errors and exit non-zero when found (`DFP-02`). | `libra diff-files --check` |
| `-b`/`--ignore-space-change`, `-w`/`--ignore-all-space`, `--ignore-space-at-eol`, `--ignore-cr-at-eol`, `--ignore-blank-lines` | Whitespace-ignoring diff controls (`DFP-02`). | `libra diff-files -p -w` |
| `--no-ext-diff`, `--full-index`, `--binary`, `-R`/`--reverse`, `--diff-filter=<spec>`, `--output=<file>`, `--ws-error-highlight=<kind>` | Shared diff formatting, filtering, external-diff suppression, and output controls (`DFP-02`). | `libra diff-files -p --diff-filter=M --output out.diff` |
| `--indent-heuristic`, `--no-indent-heuristic` | Enable or disable the diff hunk indent heuristic (last-wins; overrides `diff.indentHeuristic`; `DFP-21`). | `libra diff-files -p --no-indent-heuristic` |
| `[--] <path>...` | Limit the diff to paths (accepted as bare positional arguments or after `--`). | `libra diff-files -p src/` |
| `--json` / `--machine` | Structured diff output. | `libra --json diff-files` |

The remaining porcelain flag surface (`-1`/`-2`/`-3` stage selection) is not exposed.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | No differences, or differences without `--exit-code`/`--quiet` (Git plumbing convention). |
| `1` | There are differences and `--exit-code`/`--quiet` was given. |
| `128` | Not inside a repository, or content/attribute reading failed. |
| `129` | Invalid arguments (`LBR-CLI-002`). |

## Examples

```bash
# Raw unstaged records
libra diff-files

# Patch form
libra diff-files -p

# Patch form limited to a bare path
libra diff-files -p src/

# Diffstat followed by unified patch
libra diff-files --patch-with-stat

# Names only
libra diff-files --name-only
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Unstaged changes (raw) | `libra diff-files` | `git diff-files` |
| Patch form | `libra diff-files -p` | `git diff-files -p` |

Deferred: `-1`/`-2`/`-3` stage selection. Use `libra diff` for richer options.
