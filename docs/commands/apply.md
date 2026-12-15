# `libra apply`

Apply a unified-diff patch to the working tree, or validate it — a
Git-compatible subset of `git apply`.

## Synopsis

```
libra apply [--check] [--stat | --numstat | --summary] [--apply] [--recount]
            [--binary | --allow-binary-replacement] [-R] [--3way]
            [--index | --cached] [--include=<pat>...] [--exclude=<pat>...]
            [--directory=<dir>] [-p<n>] [<patch>...]
```

## Description

`apply` reads one or more patches (from the named files, or from stdin when none
are given), splits them into per-file sections, and for each file:

1. parses the hunks (a malformed patch is a fatal error; without `--recount`,
   pure-context hunks require --recount and are rejected with exit 128 across
   `--check`, `--stat`, `--numstat`, `--summary`, and default apply);
2. resolves the target path, stripping `<n>` leading components (`-p<n>`,
   default 1), applying `--directory` (`--directory` is applied after stripping
   path components, i.e., directory is applied after stripping path components),
   and rejecting any path that is absolute, contains NUL, or escapes the
   worktree. For a traditional unified diff (without a `diff --git`
   header), target selection is purely syntax-first (no working-tree probing,
   matching Git `apply.c`): `--- /dev/null` selects the stripped `+++` path
   (create), `+++ /dev/null` selects the stripped `---` path (delete), a
   shorter stripped `old` that is a prefix of `new` selects `old`, and
   otherwise the stripped `new` path is chosen (falling back to `old` when
   `new` lacks enough components to strip). Leading quoted path prefixes such
   as `"a/"sub/file1` and `"b/"sub/file1` are unquoted before `-p<n>` stripping
   in both traditional and `diff --git` headers; unclosed or malformed quotes
   and unsafe escaped targets fail closed with exit 128 before writing (full
   C-style backslash-escaped quoted paths remain deferred);
3. prepares the patched bytes in memory (so a multi-file patch fails before the
   first write), then atomically replaces each target.

Without `--check` the working tree is written. `--check` validates only.
`--stat`, `--numstat`, and `--summary` print a report and do not apply unless
`--apply` is also given (in which case the report is printed and the patch is
applied). `--apply overrides --check` when combined (for example
`--check --apply`, `--stat --check --apply`, or `--numstat --check --apply`),
validating and then writing the working tree while printing any requested
report. `-R`/`--reverse` applies the patch backwards.
A patch that does not apply reports the first failing target and exits 1 without
writing.

Extended git sections are supported: `GIT binary patch` (literal and delta),
`rename from`/`to`, `copy from`/`to`, mode-only changes, and
`new file mode`/`deleted file mode` annotations. `--binary` and
`--allow-binary-replacement` are accepted as Git-compatible no-op switches while
retaining all literal/delta preimage, size, OID, and path-safety checks.
SVN-style empty deletion patches carrying `@@ +1 0,0 @@` with an empty hunk body
are projected directly to safe empty-file deletion (supporting apply, `--check`,
`--stat`, and `--numstat`); non-empty body lines after `@@ +1 0,0 @@` or
non-empty targets are rejected without writing.

Patches larger than 64 MiB are rejected.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--check` | Validate without writing (unless `--apply` is also passed). | `libra apply --check fix.patch` |
| `--stat` | Print a Git-style diffstat and exit without applying. | `libra apply --stat fix.patch` |
| `--numstat` | Print `insertions\tdeletions\tpath` and exit without applying. | `libra apply --numstat fix.patch` |
| `--summary` | Print create/delete/mode-change lines and exit without applying. | `libra apply --summary fix.patch` |
| `--apply` | Apply even with `--check` or a report flag (`--apply overrides --check`): print any requested report and apply. | `libra apply --stat --check --apply fix.patch` |
| `--recount` | Ignore line counts in `@@` hunk headers and recount from the actual hunk body lines; also accepts pure-context no-op hunks whose context matches the working tree. | `libra apply --recount fix.patch` |
| `--binary`, `--allow-binary-replacement` | Git compatibility no-op switches for binary patches; literal and delta binary payloads are always parsed with full preimage, size, and path-safety validation. | `libra apply --allow-binary-replacement bin.patch` |
| `-R`, `--reverse` | Apply the patch in reverse (swap old/new sides). | `libra apply -R fix.patch` |
| `--3way` | Three-way fallback using the patch's `index` blobs when a hunk does not apply. A clean merge prints `Applied patch to '<path>' cleanly.`, stages the result (implies `--index`), and exits 0; a conflict writes markers plus unmerged stages and exits 1; a missing pre-image blob fails without writing. | `libra apply --3way fix.patch` |
| `--index` | Require the working tree to match the index for every touched path (`<path>: does not match index` otherwise, with no writes), then update both. | `libra apply --index fix.patch` |
| `--cached` | Update only the index; never touch the working tree. Incompatible with `--index`. | `libra apply --cached fix.patch` |
`--include`/`--exclude` are matched in command-line order and the first matching pattern decides (Git wildmatch).

| `--include=<pat>` | Only apply sections whose target matches the pattern. | `libra apply --include='src/*' fix.patch` |
| `--exclude=<pat>` | Skip sections whose target matches the pattern. | `libra apply --exclude='docs/*' fix.patch` |
| `--directory=<dir>` | Prepend a normalized relative directory to every patched path after `-p<n>` stripping (directory is applied after stripping path components). Trailing `/`, leading `./`, repeated `//`, internal `/./`, and resolvable `a/../b` segments are collapsed; absolute paths, NUL bytes, and leading `../` escapes are rejected with `unable to normalize directory` before writing. | `libra apply --directory=build -p3 fix.patch` |
| `-p<n>` | Strip `<n>` leading path components (default 1). | `libra apply -p0 fix.patch` |
| `--json` / `--machine` | Structured output: `{ applies, files, applied }`. | `libra --json apply --check fix.patch` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The patch applied (or validated cleanly). |
| `1` | The patch does not apply (conflicting context or a missing target). |
| `128` | Not inside a repository, the patch is malformed/oversized/non-UTF-8, or a target path is unsafe. |

## Examples

```bash
# Apply a patch
libra apply fix.patch

# Validate first
libra apply --check fix.patch && echo "clean"

# Reverse an already-applied patch
libra apply -R fix.patch

# Three-way fallback, then stage the result
libra apply --3way --index fix.patch

# Patch made without a/ b/ prefixes
libra apply -p0 fix.patch

# From a pipeline
git format-patch -1 --stdout | libra apply --check
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Apply a patch | `libra apply p` | `git apply p` |
| Check a patch | `libra apply --check p` | `git apply --check p` |
| Reverse-apply | `libra apply -R p` | `git apply -R p` |
| Three-way fallback | `libra apply --3way p` | `git apply --3way p` |

Deferred: `--unidiff-zero` and `--allow-empty`. Libra's `--3way`
does not pre-check that the index matches (Git refuses first), and conflict
markers are written with a warning + exit 1 like Git.

apply --numstat matches t4012 binary and text output.

apply --stat --summary aligns binary entries with git.

apply --binary is a compatibility no-op for binary patches.

apply rebuilds full-index binary patches without payload.

With `--3way`, a payloadless full-index binary patch whose target does not match the preimage falls back to three-way merging when both the preimage and postimage blobs are present in the object store: on conflict, `libra apply` exits 1, keeps ours in the working tree, and records stages 1 (pre), 2 (ours), and 3 (post) in the index; missing preimage or postimage blobs fail without modifying the working tree or index.


## Corrupt Patch Diagnostics & Rename/Copy Summaries (Wave AC `SAA-09`)

- Malformed text and binary patches report Git-exact `error: corrupt patch at <file>:<line>` (including `<stdin>:<line>` and under `--stat`, `--numstat`, and `--summary`).
- `--summary` renders `rename` and `copy` lines using Git's brace prefix folding (`{old => new}`).

## Wave AD Notes (`SAA-01`)

- The shared patch preprocessing pipeline supports Git's full `WhitespaceMode` set (`nowarn`, `warn`, `fix`, `strip`, `error`, and `error-all`), used directly by `apply` and `am --whitespace`.
## Wave AE Notes (`DFP-22`)

- Exposes `--whitespace=<mode>` (`nowarn`, `warn`, `fix`, `strip`, `error`, `error-all`), honoring `apply.whitespace` and `core.whitespace` configuration rules.
- Supports applying non-rename cross-path `--no-index` patches (`a/pre` -> `b/post`, `t4065#5`).

## Wave AG Notes (`GAW-08`)

- Implements full Git C-style octal and backslash quoted-path unescaping (`\"`, `\\`, `\a`/`\b`/`\f`/`\n`/`\r`/`\t`/`\v`, and 3-digit octal UTF-8 sequences such as `\303\274`), closing `DEFER-AP-01` (`TC-3106` / `t4120#9`) while continuing to reject `\000`, invalid UTF-8, invalid escapes, and traversal escapes with zero writes.
