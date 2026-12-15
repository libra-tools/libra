# `libra ls-files`

List tracked index entries and untracked working-tree paths.

## Synopsis

```bash
libra ls-files [OPTIONS] [pathspec]...
```

## Description

`libra ls-files` reads Libra's index and working tree and prints repository
paths without mutating refs, the index, the worktree, or object storage.
With no state filter it defaults to the cached index view, so tracked paths
remain listed even when the working tree copy is modified or deleted.

This public compatibility slice supports cached listing, modified/deleted
filters, stage-style output, untracked listing, Git/Libra ignore-source
filtering via `--others --exclude-standard`, ignored-only listing via `-i`/`--ignored`
(`-i -o` for ignored untracked files, `-i -c` for tracked files matching an
exclude pattern), repository-local pathspec filtering, `--error-unmatch`,
NUL-delimited text output via `-z`, status tags via `-t`, and unmerged-only
listing via `-u` / `--unmerged`. Without an explicit pathspec the listing is scoped to the current directory and
paths are printed relative to it; `--full-name` switches the representation to
repo-root-relative paths without widening that scope. An explicitly selected
entry outside the cwd is printed as `../…`.

Tracked symlinks are inspected as symlinks for `--deleted` and `--modified`:
a dangling symlink still exists and is not listed as deleted, while a changed
link target is listed as modified.

Pathspecs are resolved from the caller's current working directory, not forced
to the repository root. Exact-file and directory-prefix filtering are both
supported, and the shared pathspec engine also accepts `:(top)`, `:(exclude)`,
`:(icase)`, `:(literal)`, and `:(glob)` magic. When `:(icase)` is used from a
subdirectory without `:(top)`, the current working directory prefix remains
literal and case-folding applies only to the pathspec body. Pathspecs that
resolve outside the repository are rejected. Index v4 sparse-directory entry
collapsing (`--sparse`) and resolve-undo remain deferred; `skip-worktree`
entries created by [`libra sparse-checkout`](sparse-checkout.md) or
`update-index --skip-worktree` are handled as described below.

Skip-worktree entries (see [`update-index`](update-index.md)) are visible in
plain, `-t`, and `-v` listings — tagged `S` — but are excluded from `-d` and
`-m` (Git never consults the working tree for them).

Intent-to-add entries (`libra add -N`) are ordinary stage-0 index entries for
listing purposes: `ls-files -s` prints mode `100644`, the canonical empty blob
`e69de29bb2d1d6434b8b29ae775ad8c2e48c5391`, and stage `0`, matching Git.

When stdout is piped and the downstream command exits early, `libra ls-files` exits quietly
without printing panic/backtrace or `Broken pipe` diagnostics.

## Options

| Option | Description |
|--------|-------------|
| `--cached` | Show cached index entries. This is the default when no state filter is provided. |
| `--deleted`, `-d` | Show tracked paths whose working-tree file is missing. |
| `--modified`, `-m` | Show tracked paths whose working-tree content hash differs from the index. |
| `--stage` | Print stage-style records, including conflict stages when present. |
| `-s` | Short alias for stage-style output: `<mode> <object> <stage>\t<path>`. |
| `--abbrev[=<n>]` | Abbreviate the object name to `<n>` hex digits in `-s`/`--stage` output. Bare `--abbrev` uses 7; `--abbrev=<n>` sets the length (the value requires the `=` form, so bare `--abbrev` never consumes a following pathspec). Libra truncates to a fixed length rather than computing the shortest unique prefix. |
| `-t` | Prefix each path with a status tag: `H` (cached), `R` (removed/deleted), `C` (modified/changed), `?` (other/untracked), `M` (unmerged), `S` (skip-worktree). Unmerged paths are not hidden; each stage 1/2/3 entry is printed as `M <path>`, matching Git's conflict visibility. A skip-worktree entry always tags `S` and is never reported deleted/modified. |
| `-v` | Like `-t`: prefix each path with a status tag. Git's `-v` spells assume-unchanged files in lowercase, which Libra does not support, so `-v` output equals `-t` output.  Plain `ls-files`, `-c`, `-z` and `--json` walk every index stage, so an unmerged path prints one row per conflict stage (stage 1/2/3) exactly like Git's `show_files`; `-v` tags those rows `M`. |
| `-u`, `--unmerged` | Show only unmerged (conflict) entries — index stages 1/2/3 — in stage-style output. |
| `--full-name` | Print repo-root-relative paths instead of cwd-relative ones (the implicit cwd scope is unchanged). |
| `--others`, `-o` | Show untracked working-tree files. A path present in the index at **any stage** — including an unmerged conflict stage — is tracked, never "other" (Git's `index_name_is_other`), so conflict paths (`f`, `g.log` above) are excluded even while the merge is unresolved. Untracked nested Git/Libra repositories (valid `.git`/`.libra` directories or `gitdir:` pointer files, including empty nested repos) are emitted as single `<dir>/` boundary records (`status="other"` in `--json`/`--machine`, `?` under `-t`, NUL-delimited under `-z`) without descending into them; directory symlinks are never followed outside the repository. |
| `--directory` | With `--others`, collapse completely untracked directories to a single `<dir>/` record (partially tracked directories remain expanded). Wildcard pathspecs match directory records with trailing slashes (matching Git's `dir.c` rules), nested repositories never leak inner paths, and folded directory rows use `status="other"` in `--json`/`--machine`, `?` under `-t`, and NUL separation under `-z`. |
| `--no-empty-directory` | With `--others --directory`, omit empty untracked directories (including directories containing only empty subdirectories or only ignored files under `--exclude-standard`). Has no effect without `--directory`. |
| `--cached`, `-c` | Show files staged in the index. |
| `-i`, `--ignored` | Show only the ignored set: `-i -o` lists ignored untracked files (the inverse of `-o`), `-i -c` lists tracked files matching an exclude pattern. Must be combined with `-o`/`-c` and needs an exclude source — `--exclude-standard`, `--exclude-per-directory`, or an explicit `-x`/`-X` pattern (exit 128 otherwise), matching Git. |
| `--exclude-standard` | With `--others`, honor standard Git/Libra ignore sources (`.gitignore`, the worktree-local `info/exclude` — `.libra/info/exclude`, plus `.git/info/exclude` in Git- or dual-layout trees — `core.excludesFile`, and `.libraignore`). |
| `-x`, `--exclude <pattern>` | Skip untracked files matching `<pattern>` (gitignore syntax) from the `--others` listing. Repeatable; supplements `--exclude-standard`. With `-i` the pattern instead defines the ignored set. |
| `-X`, `--exclude-from <file>` | Read additional exclude patterns from `<file>` (one per line; `#` comments and blank lines skipped) and apply them like `-x`. Repeatable. |
| `--exclude-per-directory <file>` | Read additional exclude patterns from `<file>` in each directory traversed for `--others` (stacked along the ancestor directory chain with parent-directory dominance and CRLF/negation support). Precedence is `-x`/`-X` > `--exclude-per-directory` > `--exclude-standard`. Composes with `-i -o`, `-i -c`, and `--directory`/`--no-empty-directory` (preserving directory-folding boundaries). `<file>` must be a single normal filename component (`LBR-CLI-002` otherwise). Rule files are opened through descriptor-pinned no-follow handles (`O_NOFOLLOW`/`O_NONBLOCK`, 16 MiB cap): missing files (`NotFound`), real directories, and malformed lines such as unclosed `[` are skipped without error (matching Git), whereas unreadable (`EACCES`), symlink, non-regular (e.g. FIFO), oversized, or other non-whitelisted IO errors fail closed with `LBR-IO-001`. |
| `--deduplicate` | Suppress duplicate path entries when only filenames are shown (such as multiple conflict stages during a merge or overlapping `-c`/`-d`/`-m` filters), keeping `--json`/`--machine` `data` consistent with deduplicated text output. Has no effect when `-t`, `-s`/`--stage`, or `-u`/`--unmerged` is active (matching Git). |
| `--format <format>` | Format each entry using a custom format string instead of the default layout. Supported placeholders are `%(path)` (respects cwd-relative display and `--full-name`), `%(objectmode)`, `%(objectname)` (respects `--abbrev`), `%(stage)`, `%(eolinfo:index)`, `%(eolinfo:worktree)`, `%(eolattr)` (preserving internal single spaces such as `text eol=lf`), `%xNN` hex byte escapes (such as `%x09`), and `%%`. Composes with `-d`/`--deleted`, `-m`/`--modified`, `-c`/`--cached`, `-u`/`--unmerged`, `--with-tree`, `--debug`, `--error-unmatch`, and `-z` (NUL-terminated records). Rejected before collection/rendering with exit 129 (`LBR-CLI-002`) and empty stdout when combined with `-s`, `--stage`, `-o`/`--others`, `-t`, `--deduplicate`, `--eol`, `--json`, or `--machine`. Unknown atoms (e.g. `%(unknown)`, `%(eolinfo:bad)`), unclosed atoms (e.g. `%(path`), and malformed `%` escapes fail closed before rendering with exit 128 and empty stdout. |
| `--with-tree <tree-ish>` | Pretend that paths removed from the index since `<tree-ish>` are still present, using a read-only in-memory overlay (never modifies the index, refs, object store, or working tree). Overlaid paths participate in listings, pathspecs, `--error-unmatch`, `-d`/`-m`, and `--format` (at stage `1`), while paths still present in the index retain their current index entry and object ID. Supports both SHA-1 and SHA-256 repositories. Rejects `-s`/`--stage` and `-u`/`--unmerged` with exit 128 and empty stdout; missing/invalid tree-ish references or missing/corrupt subtree objects fail with exit 128 and empty stdout without emitting partial output. |
| `--error-unmatch` | Render any matched records to stdout first (both cached and `--others`, including the existing `data` envelope under `--json`/`--machine`), then exit 1 with `LBR-CLI-003` on stderr if any explicit positive pathspec matches no files. |
| `--debug` | Append Git's cached-stat block after each cached record: `ctime: <s>:<ns>`, `mtime: <s>:<ns>`, `dev`/`ino`, `uid`/`gid`, `size`/`flags`. Untracked (`-o`) rows have no cached stat and print the path only. Composes with `-s`/`-t`/`--eol`. |
| `--eol` | Prefix each entry with `i/<eol> w/<eol> attr/<attr>` line-ending info: `<eol>` is `lf`/`crlf`/`mixed`/`none`/`-text` (binary) for regular index blobs (`i/`) and regular worktree files (`w/`, opened safely beneath the pinned worktree root without following symlinks or blocking on FIFOs; missing, unreadable, symlink, directory, or non-regular paths emit empty), and `attr/` reports effective `text`/`crlf`/`eol` attributes (`text`, `-text`, `text=auto`, `text eol=lf`, `text eol=crlf`, `text=auto eol=lf`, `text=auto eol=crlf`, or empty when unset/unspecified) from repository attribute sources. Byte-compatible with `git ls-files --eol` and composes with `-s`/`--stage`/`-t`. |
| `-z` | Emit NUL-delimited text records instead of newline-delimited output. Text mode only; rejects `--json` / `--machine`. |
| `<pathspec>...` | Limit output to matching paths. Supports exact files, directory prefixes, default wildcards, and `:(top)` / `:(exclude)` / `:(icase)` / `:(literal)` / `:(glob)` magic. Pathspecs resolve from the current working directory unless `:(top)` is used. |
| `--json` | Emit the standard Libra JSON envelope. |
| `--machine` | Emit the same envelope as one compact JSON line. |

## Examples

```bash
libra ls-files
libra ls-files --modified
libra ls-files --deleted
libra ls-files --others
libra ls-files --others --directory
libra ls-files --others --directory --no-empty-directory --exclude-standard
libra ls-files --others --exclude-standard
libra ls-files -o -x '*.log'              # untracked files except *.log
libra ls-files -o -X .extra-excludes      # read extra exclude patterns from a file
libra ls-files -o --exclude-per-directory=.gitignore  # read per-directory exclude files
libra ls-files -i -o --exclude-per-directory=.gitignore  # ignored untracked files via per-directory rules
libra ls-files -d -m --deduplicate          # suppress duplicate paths across filters/stages
libra ls-files -i -o --exclude-standard   # only the ignored untracked files
libra ls-files tracked-dir
libra ls-files --others --exclude-standard others-dir
libra ls-files --error-unmatch src/lib.rs
libra ls-files -z tracked-dir
libra ls-files --stage
libra ls-files -t
libra ls-files -t --others --exclude-standard
libra ls-files -u
libra ls-files --format='%(objectmode) %(objectname) %(stage)%x09%(path)'
libra ls-files -d --format='%(path)'
libra ls-files -m --format='%(path)'
libra ls-files --format='i/%(eolinfo:index) w/%(eolinfo:worktree) attr/%(eolattr) %(path)'
libra ls-files --with-tree=HEAD
libra ls-files --with-tree=HEAD --error-unmatch removed.txt
libra --json ls-files --modified
```

## Human Output

Default output prints one repository path per line:

```text
.libraignore
tracked.txt
```

`--stage` and `-s` print Git-style stage records:

```text
100644 4f3c2d1a7b8c9d0e1234567890abcdef12345678 0	tracked.txt
```

Unmerged entries are visible both as stage rows and as tagged rows:

```text
100644 1111111111111111111111111111111111111111 1	conflict.txt
100644 2222222222222222222222222222222222222222 2	conflict.txt
100644 3333333333333333333333333333333333333333 3	conflict.txt
M conflict.txt
M conflict.txt
M conflict.txt
```

`-z` keeps the same record shape but terminates each record with NUL instead of
newline, which is useful for shell-safe scripting:

```text
tracked-dir/alpha.txt\0tracked-dir/bravo.txt\0
```

## Structured Output

`--json` and `--machine` use the standard Libra command envelope. Each entry in
`data` includes `path`, `hash`, `mode`, `stage`, and `status`. Untracked
entries use `null` for fields that do not apply:

```json
{
  "ok": true,
  "command": "ls-files",
  "data": [
    {
      "path": "tracked.txt",
      "hash": "4f3c2d1a7b8c9d0e1234567890abcdef12345678",
      "mode": "100644",
      "stage": 0,
      "status": "modified"
    },
    {
      "path": "untracked.txt",
      "hash": null,
      "mode": null,
      "stage": null,
      "status": "other"
    }
  ]
}
```

## Parameter Comparison: Libra vs Git vs Jujutsu

| Feature | Libra | Git | Jujutsu |
|---------|-------|-----|---------|
| Cached index listing | Default / `--cached` | Default / `--cached` | Use status/file commands |
| Modified tracked files | `-m` / `--modified` | `-m` / `--modified` | Use status/diff commands |
| Deleted tracked files | `-d` / `--deleted` | `-d` / `--deleted` | Use status commands |
| Stage-style output | `--stage` / `-s` | `--stage` / `-s` | Different model |
| Abbreviate object name | `--abbrev[=<n>]` (fixed-length) | `--abbrev[=<n>]` (shortest unique) | N/A |
| Untracked files | `--others` (nested repos as `<dir>/`) | `--others` | Use status/file commands |
| Directory folding | `--directory`, `--no-empty-directory` | Same | Different model |
| Ignore-aware untracked | `--others --exclude-standard` | Same | Different model |
| Ignored files only | `-i -o --exclude-standard` | Same (`-i -c` for tracked) | Different model |
| Explicit exclude pattern | `-x` / `--exclude <pattern>` | `-x` / `--exclude` | Different model |
| Explicit exclude file | `-X` / `--exclude-from <file>` | `-X` / `--exclude-from` | Different model |
| Per-directory exclude file | `--exclude-per-directory <file>` (with `-i -o`/`--directory`, fail-closed IO & containment) | `--exclude-per-directory=<file>` | Different model |
| Deduplicate paths | `--deduplicate` (no-op with `-t`/`-s`/`--stage`/`-u`) | `--deduplicate` | Different model |
| Custom format | `--format <format>` (`%(path)`, `%(objectmode)`, `%(objectname)`, `%(stage)`, `%(eolinfo:index)`, `%(eolinfo:worktree)`, `%(eolattr)`, `%xNN`, `%%`; rejects `-s`/`--stage`/`-o`/`-t`/`--deduplicate`/`--eol`/`--json`/`--machine`) | `--format=<format>` (full atom set) | Templates (`-T`) |
| Tree overlay | `--with-tree <tree-ish>` (read-only overlay; rejects `-s`/`--stage`/`-u`/`--unmerged`; SHA-1 & SHA-256) | `--with-tree=<tree-ish>` | Different model |
| Pathspec filters | `<pathspec>...` | Supported | Different model |
| Unmatched pathspec failure | `--error-unmatch` | `--error-unmatch` | Different model |
| Line-ending info | `--eol` (`i/`, `w/`, and `attr/` for `text`/`crlf`/`eol` attributes) | `--eol` | N/A |
| Cached stat block | `--debug` | `--debug` | `flags` prints the 16-bit flags word; the v3 extended bits (`skip-worktree`/`intent-to-add`) are reflected only by the extended marker, as in Git |
| NUL output | `-z` (text mode only) | `-z` | Different model |
| Status tags | `-t` / `-v` (H/R/C/?/M/S) | `-t` / `-v` (H/S/M/R/C/K/?) | Different model (`-v` lowercase assume-unchanged unsupported; `K`/`U` unsupported) |
| Unmerged entries | `-u` / `--unmerged` | `-u` / `--unmerged` | Different model |
| Path basis | `--full-name` (opt-in; cwd-relative by default) | `--full-name` | Same |

## Wave AD Notes (`PLM-05`)

- Index entries marked assume-unchanged (`CE_VALID` via [`libra update-index --assume-unchanged`](update-index.md)) are honored end-to-end and displayed with lowercase status tags under `-v` (`h`, etc.) matching Git (`PLM-05` / `#540`).
## Wave AE Notes (`PLM-06`)

- Adds `--recurse-submodules` with Git-aligned incompatibility diagnostics (for example against `--others`, `--ignored`, or `--unmerged`).
- Supports `%(objecttype)`, `%(objectsize)`, and `%(objectsize:padded)` format atoms (`TC-3345`, `TC-3405`).
