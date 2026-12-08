# `libra blame`

Trace each line of a file to the commit that last introduced it.

## Synopsis

```
libra blame [<options>] [<rev>] [^<rev>] [--] <file> [-L <range>]...
libra blame [<options>] <file> <commit> [-L <range>]...
libra blame --reverse [--first-parent] [<options>] <start>[..<end>] [--] <file>
```

## Description

`libra blame` annotates each line of a file with the commit hash, author name, date, and line number of the commit that last modified that line. It walks the commit history from the specified revision (defaulting to HEAD) backward through parent commits, using diff operations to attribute lines to the earliest commit that introduced them.

In a shallow clone, commits listed in `.libra/shallow` are treated as roots:
blame does not follow their parents. A corrupt `.libra/shallow` file fails
closed (`LBR-REPO-002`).

The output format matches Git's blame format for familiarity: a short hash, author name (column sized to the longest author/email in the output), date, line number, and line content on each line.

For large files, the `-L` option restricts output to a specific line range, reducing both computation time and output volume.

## Options

| Option | Short | Long | Description |
|--------|-------|------|-------------|
| Revision | | positional (optional) | Optional positive starting revision (defaults to `HEAD`) and/or at most one excluded boundary revision (`^<rev>`). Accepted in Git order (`[<rev>] [^<rev>] [--] <file>`) or legacy order (`<file> <commit>` when no `^<rev>` is present). An excluded `^<rev>` stops history traversal at that commit and its ancestors and marks them as boundaries (even under `--root` / `blame.showRoot`). When two bare arguments are given without `^<rev>` and the first resolves as a valid revision (even if it is also a file path), Git `<rev> <file>` order wins; pass `-- <file>` to force path interpretation. Unsupported revision forms (multiple `^<rev>`, empty `^`, `file ^<rev>`, or `A..B` ranges) fail closed (`LBR-CLI-002`). |
| File | | positional (required) | The file to blame. Must exist in the specified revision (or, when no explicit positive revision is given and the path is absent from `HEAD`, exist as a clean regular stage-0 entry in the index whose working-tree bytes match on Unix). May follow `--` to disambiguate paths that also match a revision name or start with `-`. |
| Line range | `-L` | `-L <RANGE>` | Restrict blame to a line range. Repeatable; ranges are merged. See formats below. |
| Show email | `-e` | `--show-email` / `--no-show-email` | Show (or suppress) the author email (as `<email>`) instead of the author name in the default output (last-one-wins, overriding cascaded `blame.showEmail`; `CSN-01`). |
| Long hash | `-l` | | Show the full commit hash instead of the abbreviated one. |
| No abbrev | | `--no-abbrev` | Show the full commit hash (countermands `--abbrev`; equivalent to `-l`). |
| Suppress | `-s` | | Suppress the author name and timestamp columns (show only hash + line). |
| Show name | `-f` | `--show-name` | Show the source filename in the attributing commit after the hash column, padded to the widest displayed filename. Also enabled automatically when `-C` attributes any line from another file. Human output only (porcelain already prints `filename`). |
| Raw time | `-t` | | Show the raw author timestamp (epoch seconds) instead of a formatted date. |
| Abbrev | | `--abbrev <N>` | Use N hex digits for the abbreviated commit hash (minimum 4; `0` shows full hash; adds 1 column for `^` boundary when `N < full_len` and clamps to full hash width, matching Git; ignored with `-l` / `--no-abbrev`). |
| Root | | `--root` | Do not treat root commits as boundaries (suppresses the `^` prefix on root commits; mirrors `blame.showRoot`). Excluded `^<rev>` commits still render as boundaries. |
| Blank boundary | `-b` | `--blank-boundary` | Show blank hash columns for boundary commits including excluded `^<rev>` boundaries (mirrors `blame.blankBoundary`). Blank width clamps to the repository OID length (40 for SHA-1, 64 for SHA-256) even with oversized `--abbrev` (e.g. `--abbrev=9000`). |
| Ignore whitespace | `-w` | `--ignore-whitespace` | Ignore whitespace when comparing the parent's and child's versions of a line, so a whitespace-only change is attributed to the older commit. Matches Git's `-w` (ignore-all-whitespace) semantics. |
| Detect moves | `-M[<score>]` | | Re-attribute contiguous line blocks moved within the file across parent revisions (default score 20 alphanumeric characters; `0` uses default). |
| Detect copies | `-C[<score>]` | | Detect contiguous line blocks copied from other files and continue tracing through the source file's history. Repeatable: `-C` searches files modified/deleted in the same commit; `-C -C` also searches all parent files when the blamed file is created (including staged-only new files against `HEAD`); `-C -C -C` searches all parent files in every commit. The last explicit numeric score wins (bare `-C` preserves an earlier explicit score; default 20). |
| Annotate layout | `-c` | | Use `git annotate`-compatible tab-separated layout (`<hash>\t(<author right-aligned to 10>\t<date>\t<line>)<content>`); omits `^` boundary prefixes and filename columns (matching Git) and combines with `-e` / `--show-email`, `-l`, `-b`, `--root`. Ignored when `--porcelain`, `--line-porcelain`, `--incremental`, or `--json` is active. |
| Ignore revision | | `--ignore-rev <REV>` | Ignore changes made by a single non-merge commit on linear history when attributing lines (modified replacement hunks map to parent lines via fuzzy bigram similarity; unmappable pure insertions retain the ignored commit OID). Fuzzy hunk matching enforces pre-allocation and work safety budgets (64 KiB/line, 4 MiB / 16,384 lines per hunk, 16 MiB cumulative per invocation, 64M bigram-merge ops per hunk; failing closed with `LBR-REPO-003`, exit 128). Non-commit objects (e.g. `X^{tree}`), missing revisions, merge commits, repeated `--ignore-rev`, annotated tags (`DEFER-548-04`), and combining with `--ignore-revs-file` fail closed with zero stdout. |
| Ignore revisions file | | `--ignore-revs-file <FILE>` | Ignore commits listed in `<FILE>` (must resolve to a regular file — symlinks to regular files are followed, while directories, FIFOs, and other non-regular files fail closed without blocking via `O_NONBLOCK` + `fstat` on Unix; one full-length repository OID per line; `#` comments and blank lines are skipped; tree/blob OIDs are silently skipped matching Git; annotated tag OIDs are peeled to commits; bounded read up to 16 MiB / 100,000 entries). Embedded NUL bytes (`invalid object name:`, `LBR-CLI-002`), invalid revisions, missing objects, merge commits, unreadable or non-regular files, oversized ignored hunks (`LBR-REPO-003`), multiple `--ignore-revs-file`, and combining with `--ignore-rev` fail closed with zero stdout (and structured JSON errors under `--json`). |
| First parent | | `--first-parent` | Follow only the first parent commit upon seeing a merge commit (side-branch changes stay attributed to the merge commit; respects `.libra/shallow` boundaries). Also unlocks `--reverse --first-parent <start>..<end>` along merge histories. |
| Reverse | | `--reverse` | Walk history forward instead of backward over `<start>..<end>` (or `<start>` as shorthand for `<start>..HEAD`) to report the last revision in which each line of `<start>` still existed (surviving lines are attributed to `<end>`; lines that last existed in `<start>` are marked as boundaries with `^` / `boundary`, matching Git). Output line count and line content always come from `<start>`. Supports default human output, `--porcelain`, and `--json` for both SHA-1 and SHA-256. Non-linear merge graphs require `--first-parent` (failing closed if `<start>` is not on `<end>`'s first-parent chain). Invalid/reversed/missing ranges, missing/corrupt objects, and unsupported modifiers (`-L`, `-M`, `-C`, `--incremental`, `--line-porcelain`, `--ignore-rev`, `--ignore-revs-file`, `-c`, `--root`, `-b`) fail closed with zero stdout and structured `--json` errors. Respects `.libra/shallow` and enforces cycle, walk-step, blob-size (16 MiB), line-count (200,000), and cumulative scan (256 MiB) safety budgets. |
| Date mode | | `--date=<MODE>` | Date rendering mode for the author column (`default` / `short` / `iso` / `iso-strict` / `rfc` / `relative` / `local` / `unix` / `raw` / `format:<strftime>`). |
| Incremental | | `--incremental` | Emit Git's incremental format: `<oid> <orig-line> <final-line> <count>` headers (with true original line numbers and contiguous group splitting), commit metadata, `boundary`, `previous`, and a trailing `filename`; no content lines. Supports staged-only uncommitted lines for both SHA-1 (40-zero OID) and SHA-256 (64-zero OID) with synthetic `Not Committed Yet` metadata while omitting `boundary` and `previous` without loading a commit object. |
| Porcelain | `-p` | `--porcelain` | Machine-readable porcelain output with true `<orig-line> <final-line> [<group-size>]` headers; groups split whenever OID, source file, original line number, or final line number is non-contiguous (commit metadata once per commit, re-emitting `filename` when a commit's source file changes). Supports uncommitted lines in staged-only files with all-zero OIDs (40 zeros for SHA-1, 64 zeros for SHA-256) and synthetic `Not Committed Yet` metadata (also supported by `--line-porcelain`). |
| JSON | | `--json` | Emit structured JSON output with the stable 8-field `BlameLine` schema for both committed and staged-only targets (uncommitted lines emit 40/64-zero `hash`, `"00000000"` `short_hash`, `"Not Committed Yet"`, `"not.committed.yet"`, synthetic `timestamp`/`date`, 1-based `line_number`, and exact `content`). |
| Quiet | | `--quiet` | Validate inputs but suppress all blame output. |

### Line Range Formats (`-L`)

Each endpoint of `-L` may be a line number or a `/regex/`; a single endpoint spans to
the end of the file (matching Git):

| Format | Meaning | Example |
|--------|---------|---------|
| `N` | From line N to the end of the file | `-L 10` |
| `N,M` | Lines N through M (inclusive; end past EOF is clamped to last line) | `-L 10,20` |
| `N,+C` | C lines starting at line N | `-L 10,+5` (lines 10-14) |
| `N,-M` | M lines ending at line N (counting backward from N, clamped at line 1) | `-L 3,-4` (lines 1-3) |
| `/regex/` | From the first line matching the regex to the end of the file | `-L '/fn main/'` |
| `/start/,/end/` | From the first `/start/` match to the first `/end/` match at or after it | `-L '/fn main/,/^}/'` |
| `/start/,M` or `N,/end/` | Mix a regex endpoint with a line number or offset | `-L 10,/^}/` |

Line numbers are 1-based. Repeat `-L` to merge multiple ranges. An end past EOF is clamped to the last line and a backward count crossing line 1 is clamped to line 1 (matching Git). A start past EOF exits 128 (`LBR-CLI-003`), an empty relative count (`+0`/`-0`) or line number `0` exits 128 (`LBR-CLI-002`), and non-numeric counts or unmatched `/regex/` exit 129 (`LBR-CLI-002`).

```bash
# Blame from line 42 to the end of the file
libra blame -L 42 src/main.rs

# Blame a range
libra blame -L 10,20 src/main.rs

# Blame 4 lines backward ending at line 3 (clamped to lines 1-3)
libra blame -L 3,-4 src/main.rs

# Blame from a regex match to a regex match
libra blame -L '/fn main/,/^}/' src/main.rs

# Blame 5 lines starting at line 100
libra blame -L 100,+5 src/main.rs
```

## Common Commands

```bash
# Blame a file at HEAD
libra blame src/main.rs

# Blame with explicit `--` separator or excluded boundary revision
libra blame -- src/main.rs
libra blame HEAD -- src/main.rs
libra blame ^HEAD~3 -- src/main.rs
libra blame -b --abbrev=10 ^HEAD -- src/main.rs

# Blame at a specific commit (Git order or legacy order)
libra blame abc1234 src/main.rs
libra blame src/main.rs abc1234

# Blame non-contiguous line ranges in porcelain format
libra blame --porcelain -L1,1 -L3,3 src/main.rs

# Blame lines 10-20
libra blame -L 10,20 src/main.rs

# Blame 5 lines from line 10, or 5 lines ending at line 10
libra blame -L 10,+5 src/main.rs
libra blame -L 10,-5 src/main.rs

# Detect lines copied from other files across commits (`-C`, `-C -C`, `-C -C -C`)
libra blame -f -C -C1 HEAD -- cow
libra blame -f -C -C1 -- horse
libra blame -L2 -C -C -C1 tres

# Ignore whitespace-only changes when attributing lines
libra blame -w src/main.rs

# Annotate-compatible tab-separated layout (with or without email)
libra blame -c src/main.rs
libra blame -c -e src/main.rs

# Ignore a formatting commit or a file of revisions
libra blame --ignore-rev abc1234 src/main.rs
libra blame --ignore-revs-file .git-blame-ignore-revs src/main.rs

# Follow only the first parent across merges
libra blame --first-parent src/main.rs

# Reverse blame: find the last revision each line existed in (linear or first-parent merge history)
libra blame --reverse A0..A3 -- src/main.rs
libra blame --reverse A0 src/main.rs
libra blame --porcelain --reverse --first-parent A0..A3 -- src/main.rs

# JSON output for agents
libra --json blame src/main.rs
libra --json blame --reverse A0..A3 -- src/main.rs
```

## Human Output

```text
abc12345 (Author Name     2026-03-30 10:00:00 +0800 1) line content
def67890 (Other Author    2026-03-28 14:30:00 +0800 2) another line
abc12345 (Author Name     2026-03-30 10:00:00 +0800 3) third line
```

Each line shows:
- **Short hash** (8 characters): the commit that last changed this line.
- **Author name** (padded to 15 characters, truncated with `...` if longer).
- **Date**: formatted in the local timezone as `YYYY-MM-DD HH:MM:SS +ZZZZ`.
- **Line number**: 1-based line number in the file.
- **Content**: the actual line content.

`--quiet` validates the revision, file, and line range but suppresses all output. This is useful for scripted checks ("does this file exist at this revision?").

Output is automatically paged when connected to a terminal.

## Structured Output (JSON)

```json
{
  "ok": true,
  "command": "blame",
  "data": {
    "file": "tracked.txt",
    "revision": "abc123...",
    "lines": [
      {
        "line_number": 1,
        "short_hash": "abc12345",
        "hash": "abc123...",
        "author": "Test User",
        "date": "2026-03-30T10:00:00+00:00",
        "content": "tracked"
      }
    ]
  }
}
```

The `revision` field contains the full commit hash that was used as the blame starting point. Each line entry keeps the stable 8-field `BlameLine` schema (`line_number`, `short_hash`, `hash`, `author`, `author_email`, `date`, `timestamp`, `content`) for programmatic use (internal tracking fields such as original line number and boundary flags are omitted from JSON).

When the file is empty, the `lines` array is empty and human output shows "File is empty".

## Design Rationale

### Reverse blame (`--reverse`)

`libra blame --reverse` walks history *forward* over a bounded revision chain `<start>..<end>` (or `<start>` as shorthand for `<start>..HEAD`) rather than backward, annotating every line of `<start>`'s file with the **last** revision in which that line still existed (useful for finding when a line was modified or deleted). Surviving lines are attributed to `<end>` (without `boundary` or `previous`), lines that last existed in `<start>` are marked as boundary commits (`^` in human output, `boundary` in `--porcelain`), and any commit before `<end>` emits `previous <next-commit> <file>` in `--porcelain` when the file exists in its successor commit — matching Git byte-for-byte.

To keep forward traversal deterministic and bounded:
- Linear histories work directly with `--reverse <start>..<end>`; merge graphs require `--reverse --first-parent <start>..<end>`, following only the first-parent chain from `<end>` back to `<start>` (failing closed with zero stdout if `<start>` is not on `<end>`'s first-parent chain or if a merge commit is encountered without `--first-parent`).
- Unsupported modifier combinations (`-L`, `-M`, `-C`, `--incremental`, `--line-porcelain`, `--ignore-rev`, `--ignore-revs-file`, `-c`, `--root`, `-b`) fail closed with `cannot use <flag> with --reverse` (`LBR-CLI-002`, exit 129, zero stdout).
- Traversal respects `.libra/shallow`, detects commit cycles, and enforces hard walk-step, blob-size (16 MiB), line-count (200,000), and cumulative scan (256 MiB) budgets (`LBR-REPO-003`, exit 128).

### Line range formats

Libra's `-L` supports numeric ranges (`N`, `N,M`, `N,+C`, `N,-M` counting backward from `N` and clamped at line 1), repeatable `-L` flags (merged), and `/regex/` endpoints (`/regex/`, `/start/,/end/`, and regex mixed with line numbers or offsets), matching Git; a single endpoint spans to the end of the file. Git's `-L :<funcname>` function-name selection is not yet supported, as it depends on language-specific configuration (the `.gitattributes` `diff` driver).

### Why default to HEAD instead of working tree?

When a file is already tracked in `HEAD` or an explicit positive revision is provided (including `HEAD -- <file>`), `libra blame` always reads from the commit tree rather than the index or working tree, ensuring reproducible committed attribution. Neither `.libra/index` nor the working tree is ever modified.

When **no** explicit positive revision is given and `<file>` is absent from `HEAD` but staged as a regular stage-0 file in the index (e.g. a newly copied and staged file like `horse`), Libra reads a concurrency-verified read-only worktree snapshot on Unix (using per-component `openat(..., O_DIRECTORY | O_NOFOLLOW)` with post-read `".."` parent-chain, `fstat`/`fstatat`, and index re-verification) and attributes matching lines across `HEAD`'s history under `-C` while marking unattributed lines as uncommitted (`Not Committed Yet`, `<not.committed.yet>`, all-zero OID matching the repository hash format) without loading a commit object. Conflict stages (1/2/3), missing or diverging worktree bytes, non-regular index modes (symlinks `0120000`, gitlinks `0160000`), symlink escapes, concurrent path/file/index races, and Windows staged-only worktree reads (`DEFER-548-05`) all fail closed (`LBR-CLI-003`), while a staged entry referencing a missing blob fails closed as `LBR-REPO-002`. Default human output, `--porcelain`, `--line-porcelain`, `--incremental` (omitting `previous` and `boundary` for uncommitted groups), and `--json` (all 8 `BlameLine` fields) all support uncommitted lines for both SHA-1 and SHA-256 repositories.

### Positional revision and file arguments

`libra blame` accepts Git's `[<rev>] [^<rev>] [--] <file>` syntax — including `-- <file>`, `<rev> -- <file>`, `^<rev> <file>`, `^<rev> -- <file>`, `<rev> ^<rev> -- <file>`, and bare `<rev> <file>` — while preserving compatibility with Libra's legacy `<file> <commit>` order:

- After `--`, there must be exactly one `<file>` path, with at most one positive `<rev>` and at most one excluded `^<rev>` before `--`.
- When `^<rev>` is present without `--`, the `<file>` path must appear last (`^<rev> <file>`, `<rev> ^<rev> <file>`, or `^<rev> <rev> <file>`); if no positive `<rev>` is given, blame starts from `HEAD` and stops at the excluded commit and its ancestors.
- With two bare arguments (`<arg1> <arg2>`) and no `^<rev>`, if `<arg1>` resolves as a valid revision (even if it is also a file path), Git's `<rev> <file>` order is chosen. If `<arg1>` is not a revision and `<arg2>` is a revision, legacy `<file> <commit>` order is used. Use `-- <file>` whenever a file name collides with a revision.
- Missing paths (0 arguments), multiple paths after `--` (`-- a b`), extra bare arguments (`a b c`), multiple excluded revisions (`^A ^B`), empty `^`, `<file> ^<rev>`, or unsupported range syntax (`A..B`) fail closed with `LBR-CLI-002` (exit 129, zero stdout, and a structured JSON error under `--json`).

## Parameter Comparison: Libra vs Git vs jj

| Parameter | Libra | Git | jj |
|-----------|-------|-----|----|
| File | `[<rev>] [^<rev>] [--] <file>` or legacy `<file> <commit>` | `[<rev>] [--] <file>` | N/A (jj has no blame; use `jj annotate`) |
| Revision | `[<rev>]` (default HEAD) + single excluded boundary `^<rev>` | `<rev>` / `^<rev>` / revision ranges | `-r <revision>` (in `jj annotate`) |
| Line range (numeric) | `-L N,M` / `-L N,+C` / `-L N,-M` / `-L N` (repeatable) | `-L <start>,<end>` | N/A |
| Line range (regex) | `-L /regex/` / `-L /start/,/end/` | `-L /regex/` | N/A |
| Line range (funcname) | Not supported | `-L :<funcname>` | N/A |
| Reverse blame | `--reverse <start>[..<end>]` (linear history & `--first-parent` merge chains; default, `--porcelain`, and `--json` for SHA-1/SHA-256; non-first-parent merge graphs and `-L`/`-M`/`-C`/`--incremental`/`--line-porcelain`/`--ignore-rev`/`--ignore-revs-file`/`-c`/`--root`/`-b` fail closed) | `--reverse` | N/A |
| Show email | `-e` / `--show-email` / `--no-show-email` & `blame.showEmail` (default human output & `-c -e`) | `-e` / `--show-email` / `--no-show-email` & `blame.showEmail` | N/A |
| Annotate layout | `-c` (tab-separated layout, `-c -e` supported) | `-c` | N/A |
| Long hash | `-l` | `-l` | N/A |
| No abbrev | `--no-abbrev` | `--no-abbrev` | N/A |
| Suppress author/date | `-s` | `-s` | N/A |
| Show filename | `-f` / `--show-name` (padded source filename; auto-shown on cross-file `-C`) | `-f` / `--show-name` | N/A |
| Show timestamp | `-t` (raw epoch; formatted by default) | `-t` (raw timestamp) | N/A |
| Abbrev length | `--abbrev <N>` (Git width & boundary alignment; `-b` clamps to OID width) | `--abbrev=<N>` | N/A |
| Don't treat root as boundary | `--root` / `blame.showRoot` (excluded `^<rev>` remains boundary) | `--root` | N/A |
| Blank boundary | `-b` / `--blank-boundary` / `blame.blankBoundary` | `-b` | N/A |
| Ignore whitespace | `-w` / `--ignore-whitespace` (ignore-all-whitespace) | `-w` | N/A |
| Minimal line mapping | `--minimal` / `--no-minimal` (last flag wins; minimum-edit-script mapping via `similar`'s RawMyers) | `--minimal` / `--no-minimal` | N/A |
| Porcelain format | `-p` / `--porcelain` / `--line-porcelain` (true `<orig-line> <final-line>` headers, non-contiguous group splitting, `boundary`, first-parent same-path `previous`, and uncommitted staged-only lines for SHA-1/SHA-256) | `-p` / `--porcelain` / `--line-porcelain` | N/A |
| Incremental output | `--incremental` (true `<orig-line> <final-line> <count>` groups, metadata/`boundary`/`previous`/`filename`, no content lines; staged-only SHA-1/SHA-256 uncommitted lines omitting `previous`) | `--incremental` | N/A |
| Move/copy detection | `-M[<score>]` / `-C[<score>]` (3-level `-C`/`-C -C`/`-C -C -C` with multi-commit source history tracing and Unix staged-only new-file attribution; Windows staged worktree read deferred `DEFER-548-05`) | `-M` / `-C` (move/copy detection) | N/A |
| Ignore revisions | `--ignore-rev <rev>` (single non-merge commit) / `--ignore-revs-file <file>` (multi-commit, `#` comments, blanks, tree/blob silent skip, annotated tag OID peel; merge/repeated/mixing/direct annotated tag deferred `DEFER-548-04`) | `--ignore-rev` / `--ignore-revs-file` | N/A |
| First parent | `--first-parent` (follow first parent only at merge commits; respects shallow boundaries) | `--first-parent` | N/A |
| Working tree contents | Not supported | `--contents <file>` | N/A |
| Date format | `--date=<mode>` | `--date <format>` | N/A |
| Encoding | Not supported | `--encoding <encoding>` | N/A |
| JSON output | `--json` (committed and staged-only SHA-1/SHA-256 targets) | Not supported | Not supported |
| Quiet mode | `--quiet` | Not supported | N/A |
| Pager | Automatic | Configurable | Configurable |

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Outside a repository | `LBR-REPO-001` | 128 |
| Missing path, extra positionals (`-- a b`, `a b c`), or unsupported revision syntax (`^A ^B`, `^`, `<file> ^<rev>`, `A..B` without `--reverse`) | `LBR-CLI-002` | 129 |
| Unsupported `--reverse` modifiers (`-L`, `-M`, `-C`, `--incremental`, `--line-porcelain`, `--ignore-rev`, `--ignore-revs-file`, `-c`, `--root`, `-b`), non-linear merge graph without `--first-parent`, invalid/missing/reversed reverse range, or `<start>` not on `<end>`'s first-parent chain | `LBR-CLI-002` | 129 |
| Invalid revision or missing file | `LBR-CLI-003` | 129 |
| Invalid `-L` syntax or non-numeric count | `LBR-CLI-002` | 129 |
| Empty `-L` range (`+0`/`-0`) or invalid line number (`0` / negative start) | `LBR-CLI-002` | 128 |
| `-L` start past end of file | `LBR-CLI-003` | 128 |
| Staged-only conflict stages (1/2/3), missing/mismatched worktree file, non-regular index mode (`0120000`/`0160000`), symlink escape, concurrent race, or Windows staged read (`DEFER-548-05`) | `LBR-CLI-003` | 129 |
| Mixing `--ignore-rev` + `--ignore-revs-file`, repeated `--ignore-rev`/`--ignore-revs-file`, ignoring merge commits or direct annotated tags (`DEFER-548-04`), embedded NUL bytes (`invalid object name:`), invalid OID syntax, or oversized `--ignore-revs-file` | `LBR-CLI-002` | 129 |
| Unreadable or non-regular `--ignore-revs-file` (missing file, directory, FIFO, or device) | `LBR-IO-001` | 128 |
| Non-existent or non-commit `--ignore-rev` (e.g. `X^{tree}`), or missing object OID in `--ignore-revs-file` | `LBR-CLI-003` | 129 |
| History walk, copy-scan, tree enumeration, reverse traversal (16 MiB/blob, 200,000 lines, 256 MiB cumulative scan), or ignored-hunk fuzzy matching budget exceeded (64 KiB/line, 4 MiB / 16,384 lines per hunk, 16 MiB cumulative, 64M similarity ops) | `LBR-REPO-003` | 128 |
| Failed to read the commit, tree, index, tag, or staged blob object | `LBR-REPO-002` | 128 |
## Wave AE Notes (`DFP-21`)

- Adds `--indent-heuristic` and `--no-indent-heuristic` (last-wins; overrides `diff.indentHeuristic`) for hunk/line attribution parity (`t4061`).
- Supports `old..new` commit range specifications in `libra blame old..new <file>`.
## Wave AF Notes (`LSD-01` — closes `#548`)

- **Full ignore-rev & reverse parity (`DEFER-548-02/04`)**: `--ignore-rev` and `--ignore-revs-file` support annotated tag peeling, repeated/mixed cascading, and merge-commit ignoring; `--reverse` supports non-`--first-parent` merge DAGs and lifts previously forbidden modifier combinations.
- **Additional blame options (`DEFER-548-01/03/05`)**: supports `-L :<funcname>`, `-n` / `--show-number`, `--contents <FILE>`, `--color-lines`, `--color-by-age`, `--score-debug`, `--progress` / `--no-progress`, `--show-stats`, full porcelain `previous` headers, and Windows staged-worktree blame.

## Wave AH Notes (`CSN-04`, `GIC-02`)

- **Config & encoding parity**: honors cascaded `diff.indentHeuristic`, `core.quotePath` (`GIC-02` / `#557`), and `i18n.logOutputEncoding` (`CSN-04` / `#762`).
