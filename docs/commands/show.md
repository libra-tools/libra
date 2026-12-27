# `libra show`

Show a commit, tag, tree, blob, or the blob referenced by `REV:path`.

### `--diff-filter=[ACDMRTUXB*]`

Restrict the shown files to those whose status matches the filter letters; a lowercase
letter excludes that status, and a commit whose files all fail the filter prints
nothing (no header, no patch). The filter is applied through the shared diff engine,
so it agrees with `libra diff --diff-filter`, and an unknown letter is `LBR-CLI-002`.

```bash
libra show --diff-filter=M --name-status HEAD
libra show --diff-filter=A HEAD
```

### `--textconv` / `--no-textconv`

Commit diffs run `diff.<driver>.textconv` filters by default (drivers come from
`.gitattributes`), so `show` prints the converted view like Git. `--textconv` states
that default explicitly and `--no-textconv` disables it (the later flag wins); both
delegate to the shared diff engine, so the body matches `libra diff` with the same
option. A failing or missing filter fails closed as `LBR-IO-001`.

On Windows, `show` and `diff` prefer Git for Windows' `sh.exe` for textconv
commands and fall back to `cmd.exe` if no `sh.exe` is available. The filter
receives the temporary file path as a single argument.

```bash
libra show --textconv HEAD
libra show --no-textconv HEAD
```

### `--color-moved[=<mode>]` / `--color-moved-ws=<modes>`

`show` colours moved lines like `libra diff --color-moved` (removed side bold
magenta, added side bold cyan); `--no-color-moved` countermands an earlier flag and
the later one wins, and `--color-moved-ws` selects the whitespace rules used while
matching moved lines. Both `--color-moved` and `--color-moved-ws` are validated
upfront before rendering, rejecting unknown values with `LBR-CLI-002`. When
`--word-diff`, `--color-words`, or `--word-diff-regex` is active, `--color-moved`
has no effect across normal commits, root commits, and pathspec-filtered calls
(`show --color-moved --word-diff` is byte-identical to `show --word-diff`,
matching Git).

```bash
libra show --color=always --color-moved HEAD
libra show --color=always --color-moved --word-diff HEAD
```

### `--word-diff[=<mode>]` / `--word-diff-regex` / `--color-words`

`show` renders its patch body as a word-level diff with the same options as
`libra log -p`: `plain` by default, `porcelain`/`color`/`none` modes, an explicit
`--word-diff-regex=<re>`, and the coloured `--color-words[=<re>]` shorthand (which
wins over `--word-diff=plain`). All reuse the shared diff renderer across normal,
root, and pathspec-filtered commits, so the bytes match `libra diff`; an invalid
mode is `LBR-CLI-002`.

```bash
libra show --word-diff HEAD
libra show --color=always --color-words HEAD
```

### `--patience` / `--anchored=<text>`

`--patience` renders the patch with the patience diff algorithm and repeatable
`--anchored=<text>` anchors hunks on lines containing TEXT. Both are forwarded to
the shared `libra diff` engine across normal commits, root commits, and
pathspec-filtered calls (`libra show --patience --anchored=<text> <rev> -- <path>`),
so the patch body matches `libra diff --patience` / `--anchored=<text>` for the
same commit.

```bash
libra show --patience HEAD
libra show --patience --anchored=keep HEAD -- src/
```

## Synopsis

```
libra show [OPTIONS] [OBJECT] [-- <PATHS>...]
```

## Description

`libra show` resolves a single object reference and renders its contents. The
default target is `HEAD`. It understands commit-ish references (`HEAD~2`,
branch names, tag names), raw SHA-1 hashes, and the `REV:path` syntax for
extracting a specific blob from a tree at a given revision.

In show, colons inside a ^{/pattern} search are not path separators, and a :/pattern search names a commit, so format.pretty applies as in Git.

For commits the output includes the header (author, committer, date, message)
followed by a unified diff (the "patch") whose hunk headers (`@@ ... @@ <func>`)
include function context using the default function-header rule (`show` does not
read per-driver `diff.<driver>.xfuncname`, `DEFER-DIFF-15`). Flags such as `--no-patch`, `--stat`,
and `--name-only` control how much diff context is shown. For annotated tags the
tagger metadata and message are printed, followed by the target object. Trees
list their entries and blobs print their text content (or a binary summary).

When stdout is piped and the downstream command exits early, `libra show` exits quietly without
printing panic/backtrace or `Broken pipe` diagnostics.

### Revision Paths and Index Blobs

show normalizes ./ in revision paths before the tree lookup

Only paths starting with `./` or `../` are resolved relative to the current working directory
(collapsing internal `.` / `..` segments); unprefixed paths with middle `..` stay literal.
Any `./` or `../` path that escapes the working tree fails before revision/tree lookup with
a non-zero exit code (`LBR-CLI-003`) and empty stdout.

show :path reads the index blob

Both `:<path>` / `:0:<path>` and `:./<path>` read the staged blob from the index. Missing
paths, wrong stages, and outside-repository index paths report `LBR-CLI-003` with the index
diagnostic (not `bad revision`). Index load failures (including truncated or corrupted
`.libra/index` files) report `LBR-IO-001` rather than `LBR-REPO-002`.

### Quiet Mode with Explicit Formats

show --quiet with --format still prints the format and suppresses the diff

In `--quiet` mode, `libra show` first runs full validation (including patch/object checks);
failures exit non-zero with empty stdout. On success, commits with an explicit CLI format
(`--format`, `--pretty`, or `--oneline`, including `--pretty=medium`) print only the formatted
header without any diff—even when combined with diff flags such as `--stat`, `--name-only`,
`--name-status`, `--raw`, or `--patch-with-stat` (an intentional difference from Git, where
explicit diff flags can re-enable diff output or error with `--quiet`). Commits without an
explicit CLI format (including when only `format.pretty` is configured) and annotated tags,
trees, or blobs always produce empty stdout under `--quiet`.

### Default layout

The default header keeps the blank line between the `Date:` line and the
indented commit message. `--oneline`, `--pretty`, and `--format` are
last-one-wins.

With `--pretty=format:<template>` / `--format=format:<template>`, no trailing
newline is appended when no patch or stat block follows (for example,
`libra show -s --pretty=format:%b HEAD` produces `0` bytes on a commit without
a body, and `libra show --no-patch --pretty=format:%B` matches Git 2.56.0
without an extra trailing newline). `tformat:<template>` and
bare templates append one terminating newline.

### Tree objects

`libra show <tree-ish>` accepts a tree id, `<rev>^{tree}`, or `<rev>:<dir>` and
prints Git's short tree form: `tree <name as given>`, a blank line, then one
entry name per line in tree order. Subtrees carry a trailing `/`
(`dir1/`); the listing is not recursive. `--json` keeps the richer
`{mode, object_type, hash, name}` entry schema.

```bash
libra show 'HEAD^{tree}'
libra show HEAD:dir1
libra show <tree-oid>
```

With `--pretty=format:<template>` / `--format=format:<template>` the rendered
template is the whole payload when no patch or stat follows (`--no-patch`), so
no extra blank line is appended; when a patch or `--stat` block follows it, a
separator newline is kept. `tformat:` and the named/implicit templates keep
their terminating newline.

## Options

| Flag | Short | Description |
|------|-------|-------------|
| `<OBJECT>` | | Object name (commit, tag, tree, blob) or `<object>:<path>`. Defaults to `HEAD`. |
| `--no-patch` | `-s` | Skip patch output and only show object metadata. |
| `--oneline` | | Shorthand for `--pretty=oneline` -- prints hash and subject on one line. |
| `--pretty <FORMAT>` | | Format the commit header with a preset (`oneline`, `short`, `full`, `fuller`, `reference`, `raw`) or a `%`-placeholder template (`format:`/`tformat:`/bare). Uses the same custom placeholders as `libra log --format`, including fixed signature dates `%as`/`%ai`/`%ah`/`%cs`/`%ci`/`%ch`, `%b`, `%B`, `%n`, ASCII/control `%xNN`, `%%`, `%aI`, `%cI`, `%at`, `%ct`, `%D`, `%m`, and color placeholders. |
| `--format <FORMAT>` | | Alias for `--pretty=<FORMAT>` (Git's `--format`). `--oneline`, `--pretty`, and `--format` are last-one-wins. |
| `--date <FORMAT>` | | Select the human date mode (`default`, `short`, `iso`, `iso-strict`, `rfc`, `unix`, or `raw`). Overrides `log.date`. |
| `--abbrev-commit` | | Abbreviate the commit object name in the default header to a 7-character prefix. |
| `--no-abbrev-commit` | | Show the full (unabbreviated) commit object name, countermanding an earlier `--abbrev-commit` (last one wins). The full hash is the default, so on its own this is a no-op. |
| `--name-only` | | Show only changed file names (no diff hunks). |
| `--name-status` | | Show changed file names prefixed by a status letter (`A`/`M`/`D`), tab-separated. |
| `--raw` | | Show the raw diff format `:<old-mode> <new-mode> <old-sha> <new-sha> <status>\t<path>` (object ids abbreviated to 7) instead of a patch, like `git show --raw`. |
| `--stat` | | Show the shared Git-style diffstat (per-file bar plus `N files changed, X insertions(+), Y deletions(-)`), identical to `log --stat` / `diff --stat`. |
| `--patch-with-stat` | | Show the diffstat block followed by the full patch (Git's legacy synonym for `-p --stat`). |
| `--summary` | | Show a condensed summary of created and deleted files (their mode and path), like `git show --summary`. Created/deleted files only — no rename/copy detection. |
| `--no-expand-tabs` | | Do not expand tabs in the commit message. Accepted no-op: Libra's show prints tabs verbatim. |
| `--no-notes` | | Do not show commit notes, countermanding an earlier `--notes`. |
| `--notes[=<ref>]` | | Show commit notes as a `Notes:` block (and through `%N` in `--format`). An optional `=<ref>` selects a notes ref; default `refs/notes/commits`. |
| `--no-mailmap` | | Do not apply a `.mailmap`. Accepted no-op: Libra's show shows the raw recorded identities. |
| `--show-signature` | | Verify and display the OpenPGP or SSH signature of signed commits (overrides `--no-show-signature` and `log.showSignature`; also populates the `signature` object in `--json` output; `CSN-10`). |
| `--no-show-signature` | | Do not display the signature verification output for signed commits, countermanding `--show-signature` and `log.showSignature` (last-one-wins; `CSN-10`). |
| `<PATHS>...` | | Limit output to matching paths (pathspec filter for commit diffs). Matches through the shared pathspec engine (plain prefixes, wildcards, and `:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)`); with `--` and no revision, `HEAD` is implied. |

### Examples

```bash
# Show the latest commit with full patch
libra show HEAD

# Show only metadata (no diff) for a tag
libra show --no-patch v1.0.0

# Show a specific file from a revision
libra show HEAD:src/main.rs

# Peel a revision to its tree (same expressions as rev-parse)
libra show HEAD^{tree}
libra show HEAD^{commit}

# One-line summary of a commit
libra show --oneline abc1234

# Diff statistics only
libra show --stat HEAD~1

# Limit diff to a subdirectory
libra show HEAD -- src/command/
```

## Common Commands

```bash
libra show                          # show HEAD commit and patch
libra show HEAD~3                   # show an ancestor commit
libra show -s v2.0.0                # metadata only for a tag
libra show HEAD:Cargo.toml          # print a file at HEAD
libra show --name-only HEAD         # list changed files
libra show --name-status HEAD       # list changed files with A/M/D status
libra show --stat HEAD              # diff statistics
libra show --patch-with-stat HEAD   # diffstat followed by the full patch
libra show --summary HEAD           # created/deleted file mode summary
libra --json show HEAD              # structured JSON output
```

## Human Output

Human mode preserves the existing presentation:

- Commit: header plus optional patch / stat / name-only output
- Annotated tag: tag metadata followed by the target object
- Tree: list of tree entries
- Blob: text content or a binary summary
- `--quiet`: validates the target object first; for commits with an explicit `--format`, `--pretty`, or `--oneline`, prints only the formatted header and suppresses the diff; otherwise suppresses stdout
- Human output uses the shared pager policy; pass global `--no-pager` to force direct stdout

## Structured Output (JSON examples)

`data.type` determines the schema. Possible values: `commit`, `tag`, `tree`,
`blob`.

### Commit

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "commit",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "short_hash": "abc1234",
    "author_name": "Alice",
    "author_email": "alice@example.com",
    "author_date": "2026-04-01T10:00:00+00:00",
    "committer_name": "Alice",
    "committer_email": "alice@example.com",
    "committer_date": "2026-04-01T10:00:00+00:00",
    "subject": "feat: add new feature",
    "body": "",
    "parents": ["def456..."],
    "refs": ["HEAD -> main"],
    "files": [
      { "path": "tracked.txt", "status": "added" }
    ]
  }
}
```

### Tag

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "tag",
    "tag_name": "v1.0.0",
    "tagger_name": "Alice",
    "tagger_email": "alice@example.com",
    "tagger_date": "2026-04-01T10:00:00+00:00",
    "message": "Release v1.0.0",
    "target_hash": "abc1234def5678901234567890abcdef12345678",
    "target_type": "commit"
  }
}
```

### Tree

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "tree",
    "entries": [
      { "mode": "100644", "object_type": "blob", "hash": "abc123...", "name": "README.md" },
      { "mode": "040000", "object_type": "tree", "hash": "def456...", "name": "src" }
    ]
  }
}
```

### Blob

```json
{
  "ok": true,
  "command": "show",
  "data": {
    "type": "blob",
    "hash": "abc123...",
    "size": 1024,
    "is_binary": false,
    "content": "fn main() { ... }"
  }
}
```

Notes:

- Commit JSON `refs` are best-effort decoration metadata; unrelated branch/tag rows no longer block `show`
- Human `--quiet` validates the target object first; commits with an explicit CLI format (`--format`/`--pretty`/`--oneline`) print only the header with diff suppressed, while bare `--quiet`, `format.pretty`-only config, tags, trees, and blobs emit empty stdout without initializing the pager
- Commit patch / stat paths stay strict: corrupt historical blobs fail with `LBR-REPO-002` instead of falling back to working tree contents

## Design Rationale

### Why support `REV:path` syntax?

The `REV:path` notation (e.g., `HEAD:src/main.rs`) is one of the most useful
idioms in Git because it lets users and tools retrieve any file at any point in
history without checking out an entire commit. For AI agents this is especially
valuable: an agent can read specific files at specific revisions to compare
implementations across branches or time, without mutating the working tree.
Libra preserves this syntax for full Git compatibility and because it maps
naturally to the internal tree-walk operation that Libra already performs.

### `--pretty` / `--format` and structured JSON

`--pretty=<fmt>` and its alias `--format=<fmt>` render the commit header with the
`oneline` preset or a `%`-placeholder template (`format:`/`tformat:`/bare), sharing
`libra log`'s formatter. The named presets `short`, `full`, `fuller`, `reference`,
and `raw` are rendered distinctly (matching Git's preset structure); `medium`
maps to the default format and retains the full commit id. (This is separate
from the `--raw` diff format —
see the `--raw` option — which selects the raw `:<old-mode> <new-mode> …` diff
format instead of a preset.) Without an explicit `--oneline`, `--pretty`, or
`--format`, `format.pretty` supplies the human commit-header default. Likewise,
`log.date` supplies the human date mode unless `--date` is present. Both keys
use the strict local→global→system cascade; invalid/read-failed values stop
before commit/tag output with `LBR-CLI-002`/`LBR-IO-001`. Tree, blob,
`REV:path`, quiet validation, and structured JSON do not read these
commit-display defaults. For programmatic consumers, `--json` remains the
recommended interface: it gives every field in a well-typed, type-discriminated
schema (typed fields vs. string parsing), avoiding format-string fragility.

### Why type-aware JSON schema?

The `data.type` discriminator (`commit`, `tag`, `tree`, `blob`) means that
JSON consumers can switch on the type and access only the fields that exist for
that object kind. This is more ergonomic than a flat schema with many nullable
fields, and it mirrors the object model of Git itself. Each variant carries
exactly the fields that make sense (e.g., `tagger_name` appears only in tags,
`parents` only in commits), which eliminates an entire class of "field is null
but I expected it" bugs in agent tooling.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Default target | `HEAD` | `HEAD` | N/A (`jj show` removed; use `jj log -r @`) |
| `REV:path` syntax | Yes | Yes | No (use `jj file show -r REV path`) |
| `--no-patch` / `-s` | Yes | Yes | N/A |
| `--oneline` | Yes | Yes | N/A (use `jj log --template`) |
| `--name-only` | Yes | Yes | N/A |
| `--name-status` | Yes | Yes | N/A |
| `--stat` | Yes | Yes | N/A (`jj diff --stat -r REV`) |
| `--patch-with-stat` | Yes | Yes | N/A |
| `--pretty` / `--format` | Yes (named presets + `%`-templates) | Yes | No (use templates) |
| `--abbrev-commit` | Yes | Yes | N/A |
| `--quiet` | Yes (validates; explicit CLI format on commits prints header only without diff) | Yes (suppresses diff; explicit diff flags may re-enable or error) | N/A |
| JSON output | `--json` with typed schema | No | No |
| Pathspec filter | Yes (trailing `<PATHS>...`) | Yes | No (use `jj diff --from/--to`) |
| Tag-aware display | Auto-detects annotated tags | Auto-detects annotated tags | No tag objects |

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Outside a repository | `LBR-REPO-001` | 128 |
| Invalid revision or missing path | `LBR-CLI-003` | 129 |
| Failed to read the object | `LBR-REPO-002` | 128 |


## Signatures & Pager (Wave AC `CSN-10`, `LSD-11`)

- `--show-signature` / `--no-show-signature` (last-one-wins) and cascaded `log.showSignature` verify OpenPGP/SSH commit signatures (sharing the same engine as [`libra verify-commit`](verify-commit.md)); `--json` includes a structured `signature` object when signature display is active (`CSN-10`).
- Interactive paging follows Git precedence `GIT_PAGER` > `core.pager` > `PAGER` > default `less`, injecting `LESS=FRX` and `LV=-c` when unset and bypassing paging when the resolved pager is `""` or `"cat"` (`LSD-11`).

## Wave AD Notes (`DFP-15`, `LSD-06`)

- Supports unified `--color-moved` (`blocks`/`dimmed-zebra`/`zebra`/`plain`, `diff.colorMoved`, and Git's `MIN_ALNUM_COUNT=20` rewind semantics) shared with `diff` and `log` (`DFP-15`).
- Supports `--textconv` / `--no-textconv` on raw binary `<rev>:<path>` blob inspection (`TC-1332` / `TC-1333`; `LSD-06`).
## Wave AE Notes (`DFP-28`)

- Applies per-driver `diff.<driver>.xfuncname` and `diff.<driver>.funcname` hunk-header patterns when rendering commit patches.
## Wave AF Notes (`LSD-22`, `LSD-25`, `LSD-26`)

- Adds `--full-diff` and `--no-color-moved-ws` (with `blocks`/`zebra`/`dimmed-zebra` moved-line rendering, `DEFER-DIFF-14`).
- Applies `--diff-filter` per-file across all `show` modes (including root commits, hyphenated filter values, and exit-`129` `unknown change class` diagnostics).

## Wave AH Notes (`CSN-04`, `GIC-02`)

- **Commit encoding & path quoting**: decodes `encoding <charset>` commits into `i18n.logOutputEncoding` via `RawCommit` (`CSN-04` / `#762`) and honors cascaded `core.quotePath` (`GIC-02` / `#557`).
