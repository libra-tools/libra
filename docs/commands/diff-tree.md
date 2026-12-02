# `libra diff-tree`

Show the differences between two trees — a plumbing entry point that reuses the
shared [`diff`](diff.md) engine with plumbing exit codes, raw default output, and
rename defaults.

## Synopsis

```
libra diff-tree [-r] [-t] [-p] [--stat] [--full-index] [-M[<n>] | --find-renames[=<n>]] [-s] [--raw]
                [--name-only] [--name-status] [--exit-code] [--quiet] [-c] [--output=<file>]
                [--root] [--no-commit-id] [--format=<fmt> | --pretty=<fmt>] <tree-a> [<tree-b>] [-- <path>...]
```

## Description

`diff-tree` is equivalent to `libra diff --old <tree-a> --new <tree-b> --no-renames`:
it diffs the two tree-ish arguments (commits or tree ids). Path limiters go after
`--`. As Git plumbing, it ignores porcelain `diff.renames` and disables rename
detection unless `-M` / `--find-renames` is explicitly passed; global output flags
such as `libra --json diff-tree ...` still apply.

Like Git's plumbing, the **default output is raw** (`:<old-mode> <new-mode>
<old-sha> <new-sha> <status>\t<path>`) and **non-recursive**: the two-tree form
compares the root trees, so a changed directory appears as a single `040000`
record unless `-r` is given. `<tree-a>` alone is Git's single-commit form: it
prints the commit id line and diffs the commit against its first parent
(non-recursive). `--no-commit-id` suppresses that line; without `--format` the
header is the id line, and with `--format` it is the rendered header. `--format=<fmt>` (or its
`--pretty=<fmt>` alias) replaces the commit id with a rendered header: `oneline`
prints `<full-commit-id> <subject>`; a bare template containing `%` (for example
`%s` or `prefix %s`) is expanded and followed by a blank line before the raw/patch
body; `format:<literal>` renders the literal text with no extra blank line. Only
`oneline` is accepted as a named preset. An unknown bare preset such as `unknown`
is rejected with `LBR-CLI-002` and exit 129 (Git exits 128 for the same input). `--root` shows an
initial commit as a creation diff against the empty tree (in both raw and `-p`/name modes); without `--root`, a root commit produces empty output and exits 0 (matching Git). Merge commits without parent selection likewise produce empty output and exit 0 (matching Git). `-t` includes tree entries while recursing.

Raw records use full object ids (40-hex SHA-1 or 64-hex SHA-256) and `000000`
modes / zero ids for the missing side. Pass `-p` for a patch (which implies
recursion).

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `<tree-a> [<tree-b>]` | Two tree-ish to compare, or one commit to diff against its first parent. | `libra diff-tree HEAD~1 HEAD` |
| `-r` | Recurse into subtrees; the default is non-recursive. | `libra diff-tree -r a b` |
| `-t` | Include tree entries while recursing (implies `-r`). | `libra diff-tree -r -t a b` |
| `--root` | Show an initial commit as a creation diff against the empty tree. | `libra diff-tree -r --root <root>` |
| `--no-commit-id` | Suppress the commit id header in the single-commit form (raw, `-p`, `--output`). With `-s` outputs nothing and exits 0; with `--quiet` outputs nothing and exits 1 on differences; accepted in two-tree form without changing output; `--json`/`--machine` keep the shared `"diff"` envelope. | `libra diff-tree <commit> --no-commit-id` |
| `--format=<fmt>`, `--pretty=<fmt>` | Render a commit header in the single-commit form. `oneline`, bare `%` templates, and `format:` literals are supported; unknown bare presets fail with `LBR-CLI-002`. | `libra diff-tree --format=%s HEAD` |
| `-p`, `--patch` | Emit a patch instead of raw records. | `libra diff-tree -p a b` |
| `--stat` | Generate a diffstat (implies recursion). Combined with `-p`, emits diffstat, a blank line, and then the patch from a single diff pass. | `libra diff-tree --no-commit-id --stat -p HEAD` |
| `--full-index` | Show full pre- and post-image blob object names on patch `index` lines instead of abbreviated hashes (patch output only; raw, `--json`, and `--machine` output are unchanged; upstream `t4103` setup status is tracked by DTR-05). | `libra diff-tree --full-index -p HEAD` |
| `-M[<n>]`, `--find-renames[=<n>]` | Detect renames at or above the similarity threshold (default `50%`). Plumbing disables rename detection by default even when `diff.renames=true`. | `libra diff-tree -M -r a b` |
| `--raw` | Force raw records (the default). | `libra diff-tree --raw a b` |
| `--name-only` | Print changed path names only. | `libra diff-tree --name-only a b` |
| `--name-status` | Print path names with status letters. | `libra diff-tree --name-status a b` |
| `--exit-code` | Exit 1 when there are differences instead of the default 0. | `libra diff-tree --exit-code a b` |
| `--quiet` | Print nothing and exit 1 when there are differences; an explicit `--format` header is still printed. | `libra diff-tree --quiet a b` |
| `-s`, `--no-patch` | Suppress the diff body entirely (retains the commit id header in single-commit form when there are differences). | `libra diff-tree -s HEAD` |
| `-c`, `--cc` | Accepted spelling; combined merge rendering is intentionally unsupported (see DEFER-DTR-01). | `libra diff-tree -c a b` |
| `--output=<file>` | Write human-readable diff output to `<file>` instead of stdout (ignored under `--json`/`--machine`; fails closed with `LBR-IO-002` / exit 128 on write error). | `libra diff-tree --output out.diff HEAD` |
| `-- <path>...` | Limit the diff to paths. | `libra diff-tree a b -- src/` |
| `--json` / `--machine` | Structured diff output using the shared `"diff"` command envelope (pretty JSON / single-line NDJSON; no text commit id header). | `libra --json diff-tree a b` |

Intentionally unsupported (DEFER-DTR-01, owner: coordinator; revisit when full multi-parent combined-diff and plumbing stdin pipelines are scheduled): `--combined-all-paths`, `-c --raw` (including `-z` and special filenames), full combined (`-c`/`--cc`) merge rendering, `--stdin`, and `-m`.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | No differences, or differences without `--exit-code`/`--quiet`. |
| `1` | There are differences and `--exit-code`/`--quiet` was given. |
| `128` | Not inside a repository (`LBR-REPO-001`), unresolved revision (`LBR-CLI-003`), missing/corrupt object (`LBR-REPO-002`), or output write failure (`LBR-IO-002`). |
| `129` | Invalid arguments or unsupported format preset (`LBR-CLI-002`). |

## Examples

```bash
# Raw records between a commit and its parent
libra diff-tree HEAD~1 HEAD

# Single-commit raw diff without the commit id header
libra diff-tree HEAD --no-commit-id

# Patch form
libra diff-tree -p HEAD~1 HEAD

# Diffstat followed by patch without commit header (t4150)
libra diff-tree --no-commit-id --stat -p HEAD

# Patch with full blob object IDs on index lines
libra diff-tree --full-index -p HEAD

# Detect renames across two trees
libra diff-tree -M -r HEAD~1 HEAD

# Changed names only
libra diff-tree --name-only HEAD~1 HEAD
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Diff two trees (raw) | `libra diff-tree a b` | `git diff-tree a b` |
| Recurse with `-r` | `libra diff-tree -r a b` | `git diff-tree -r a b` |
| Patch form | `libra diff-tree -p a b` | `git diff-tree -p a b` |

Intentionally unsupported / deferred: `--stdin`, `-m`, `--combined-all-paths`,
`-c --raw` (including `-z` and special filenames), full combined (`-c`/`--cc`)
merge rendering (DEFER-DTR-01), named presets other than `oneline`, and
`tformat:` terminator semantics. Use `libra diff` for richer options.
