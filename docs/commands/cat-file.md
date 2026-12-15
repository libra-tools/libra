# `libra cat-file`

Inspect Git objects and Libra AI history objects stored in the repository.

## Synopsis

```
libra cat-file [OPTIONS] [OBJECT]
libra cat-file <type> <object>
```

## Description

`libra cat-file` is a low-level debugging tool analogous to `git cat-file`. It
can print the type, size, or pretty-printed content of any Git object (commit,
tree, blob, tag), and can also check for object existence.

Libra extends the classic command with `--ai*` flags that inspect AI workflow
objects (Intent, Task, Run, Plan, PatchSet, Evidence, Session, etc.) stored on
the `libra/intent` orphan branch. This gives developers and agents a single
entry point for introspecting both version-control objects and AI process
artifacts.

Exactly one mode flag must be specified. Git modes (`-t`, `-s`, `-p`, `-e`)
require a positional `OBJECT` argument.

Without any mode flag, the two-positional `<type> <object>` form prints the raw
bytes of an object peeled to `<type>` (`blob`, `tree`, `commit`, or `tag`) without
a trailing newline (for example `libra cat-file commit HEAD`):
annotated tags peel through their targets (including tags pointing to blobs when
`blob` is requested), and a commit peels to its tree when `tree` is requested
(tree output is the binary tree object, not the `-p` listing). `<object>` is
resolved before `<type>` is checked: an unresolvable object name fails with
`Not a valid object name <object>` (`LBR-CLI-003`, exit 129); an unknown or
wrong-case type fails with `invalid object type "<type>"` (`LBR-CLI-002`, exit
128, matching Git's `die()`); and an impossible peel fails with
`libra cat-file <object>: bad file` (`LBR-CLI-003`, exit 129). Passing 1 or 3+
positional arguments without a mode flag fails with
`only two arguments allowed in <type> <object> mode, not <n>` (`LBR-CLI-002`,
exit 129). With `-t`/`-s`/`-p`/`-e`, omitting `<object>` fails with
`<object> required with '-<c>'` and passing 2+ positionals fails with
`too many arguments` (both `LBR-CLI-002`, exit 129). Batch modes (`--batch`,
`--batch-check`, `--batch-command`, including `--batch-all-objects`) reject
positional arguments before reading stdin (`batch modes take no arguments`,
`LBR-CLI-002`, exit 129). With `--json`/`--machine`, `<type> <object>` emits
`{"mode":"raw","object":<arg>,"object_type":<type>,"hash":<oid>,"size":<bytes>,"content_base64":<base64>}`.
AI modes (`--ai`, `--ai-type`, `--ai-list`, `--ai-list-types`) ignore a single
positional `OBJECT` and operate on the AI history branch (combining `--ai*` with
two positional arguments fails with `LBR-CLI-002`).

Git object modes and batch inputs use the same strict resolver as `rev-parse`:
refs and unique OID prefixes, `@`, parent navigation, typed/recursive peel,
numeric reflog selectors, and `REV:path` — including leading `./` and `../`
relative tree paths resolved relative to the current directory (paths escaping
the working tree fail; other commands do not enable relative tree paths yet).
The resolver consumes the whole input, so a malformed suffix such as
`HEAD^{tree}junk` is rejected instead of being partially interpreted.

Colons inside a ^{/pattern} search are not path separators.

In batch modes, only an unresolvable or nonexistent name is rendered as
`<input> missing`. A ref-database read failure or corrupt/unreadable object
fails the command with a structured error so storage damage is not hidden.

Batch modes read stdin one line at a time and answer each line before
reading the next. For `--batch` and `--batch-check`, input lines are not trimmed
(only the trailing `\n` and an immediately preceding `\r` are stripped, matching
Git): leading or trailing spaces remain part of the object name, and an empty
line emits ` missing`. Callers that previously relied on whitespace trimming
must trim their inputs themselves. Without `--buffer`, every response is flushed immediately,
so a caller can keep one `cat-file --batch` process open and query it
interactively through a pipe. Input is treated as raw bytes: a line that is
not valid UTF-8 cannot name an object (refs, object ids, and tree entry names
are UTF-8) and is answered `<input> missing` with the original bytes echoed,
instead of aborting the batch.

During a non-squash merge paused on conflicts, `AUTO_MERGE` is also accepted
as an object spec and names the automatic result tree with its conflict
markers. It exists only for that merge state's lifetime; clean and squash
merges do not create it. The historical pseudo-refs (`ORIG_HEAD`,
`MERGE_HEAD`, `CHERRY_PICK_HEAD`, `REVERT_HEAD`, `REBASE_HEAD`, and
`FETCH_HEAD`) remain unavailable to object resolution.

## Options

| Flag | Short | Description |
|------|-------|-------------|
| `-t` | | Print the object type (`commit`, `tree`, `blob`, `tag`). |
| `-s` | | Print the object size in bytes. |
| `-p` | | Pretty-print the object content. |
| `-e` | | Check if the object exists. Without `--json`, exit status only (0 = exists, 1 = absent), no stdout. With `--json`/`--machine`, emits `{ "exists": bool }` while keeping the same exit codes. |
| `--batch-check[=<fmt>]` | | Read object names from stdin (one per line); print `<sha> <type> <size>` (or `<input> missing`; an empty input line emits ` missing`). Optional format atoms: `%(objectname)`, `%(objecttype)`, `%(objectsize)`, `%(objectmode)` (6-digit octal mode from tree/index path specs, empty otherwise), `%(rest)` (remainder after the first ASCII space or tab in stdin batch modes; empty in `--batch-command` and `--batch-all-objects`), and `%%` (literal `%`). Format strings are validated before reading stdin: `%(deltabase)` and `%(objectsize:disk)` are rejected as unsupported (`LBR-UNSUPPORTED-001`, exit 128), and unknown or unterminated atoms fail with `fatal: bad cat-file format: …` (`LBR-CLI-002`, exit 128). |
| `--batch[=<fmt>]` | | Like `--batch-check` plus the raw object contents and a trailing newline (an empty input line emits ` missing`). |
| `--batch-command[=<fmt>]` | | Read commands from stdin: `info <object>` (header only) or `contents <object>` (header + contents). The `flush` command is accepted only under `--buffer`. Empty input lines fail with `fatal: empty command in input` (`LBR-CLI-002`, exit 128). |
| `--buffer` | | Block-buffer batch output instead of flushing it after every object (overrides an earlier `--no-buffer`). With `--batch-command`, commands are queued and run only on an explicit `flush` (or at end of input); this is what makes `flush` valid. Requires a batch mode (`'--buffer' requires a batch mode`, exit 129). |
| `--no-buffer` | | Flush batch output after every object instead of block-buffering (overrides an earlier `--buffer`; disables `flush` in `--batch-command`). Requires a batch mode (`'--buffer' requires a batch mode`, exit 129). |
| `-z` | | Read NUL-terminated input records in batch modes (`--batch`, `--batch-check`, `--batch-command`); output remains newline-terminated unless `-Z` is also given. Requires a batch mode (`'-z' requires a batch mode`, exit 129). |
| `-Z` | | Read and write NUL-terminated records in batch modes (`--batch`, `--batch-check`, `--batch-command`), including after raw object content in `--batch` / `contents`. Takes precedence over `-z`. Requires a batch mode (`'-Z' requires a batch mode`, exit 129). |
| `--batch-all-objects` | | With `--batch`/`--batch-check`, operate on every object in the store (loose + packed) in id order instead of reading stdin. Requires a batch mode (`'--batch-all-objects' requires a batch mode`, exit 129); combining with `--batch-command` is not supported (`LBR-UNSUPPORTED-001`, exit 128). |
| `--follow-symlinks` | | Follows symbolic links inside the tree when resolving `<tree-ish>:<path>` in batch modes (`--batch`, `--batch-check`, `--batch-command`; up to 40 hops, never touching the working-tree filesystem). Index paths (`:<path>`) are not followed. Special outcomes ignore custom format strings and emit `dangling <len>`, `loop <len>`, `notdir <len>` (with input spec), or `symlink <len>` (with the out-of-tree target path), delimited by `\n` or `\0` (`-Z`). Overrides an earlier `--no-follow-symlinks`. Requires a batch mode (`'--follow-symlinks' requires a batch mode`, exit 129). |
| `--no-follow-symlinks` | | Do not follow symbolic links in batch modes (overrides an earlier `--follow-symlinks`). Accepted as a no-op outside batch modes. |
| `--ai <ID>` | | Pretty-print an AI object by ID. Accepts `TYPE:ID` to disambiguate. |
| `--ai-type <ID>` | | Print the AI object type for the given ID. |
| `--ai-list <TYPE>` | | List all AI objects of the given type (e.g., `intent`, `patchset`, `event`). |
| `--ai-list-types` | | List all AI object types present in the history branch. |
| `[<TYPE>] <OBJECT>` | | Git object spec: hash/ref, typed peel, numeric reflog selector, or `REV:path`. Required for `-t`/`-s`/`-p`/`-e` (missing reports `<object> required with '-<c>'`; extra reports `too many arguments`); rejected by batch modes (`batch modes take no arguments`); single positional ignored for `--ai*` modes. Without a mode flag, pass two arguments `<TYPE> <OBJECT>` (e.g. `libra cat-file commit HEAD`). |

### Examples

```bash
# Print the type of HEAD
libra cat-file -t HEAD

# Print the size of a specific object
libra cat-file -s 40d352ee7190f92dcf7883b8a81f2c730fd8a860

# Pretty-print HEAD commit
libra cat-file -p HEAD

# Inspect a peeled tree or a blob selected by path
libra cat-file -t 'HEAD^{tree}'
libra cat-file -p 'HEAD:src/main.rs'

# Check existence (exit code 0 = exists)
libra cat-file -e abc1234

# Check existence as JSON for agents ({ "exists": bool }; exit code preserved)
libra cat-file -e abc1234 --json

# Structured JSON type query
libra cat-file -t HEAD --json

# List all AI intent objects
libra cat-file --ai-list intent

# Pretty-print an AI object (disambiguate with TYPE:ID)
libra cat-file --ai patchset:call_KjR3NB4cQaT5Rm1c7zXjsskQ

# Print the type of an AI object
libra cat-file --ai-type debug-local-1772707227

# List all AI object types in the repository
libra cat-file --ai-list-types --json
```

## Common Commands

```bash
libra cat-file -t HEAD
libra cat-file -s HEAD
libra cat-file -p HEAD
libra cat-file -t 'HEAD^{tree}'
libra cat-file -p 'HEAD:src/main.rs'
libra cat-file -t HEAD --json
libra cat-file --ai-list-types --json
libra cat-file --ai-list intent
libra cat-file --ai <session-id>
```

## Human Output

- `-t`: prints the object type on a single line (e.g., `commit`)
- `-s`: prints the size in bytes on a single line (e.g., `342`)
- `-p`: pretty-prints content depending on type (matching `git cat-file -p`):
  - Commit: the raw object exactly as stored — every header in order
    (`tree`, `parent`, `author`, `committer`, plus `gpgsig`, `encoding`,
    `mergetag`, … when present), the blank line, and the message byte-for-byte
    (no newline is appended)
  - Tree: `<mode> <type> <hash>\t<name>` per entry, with Git's zero-padded
    octal mode (`100644`, `100755`, `120000`, `040000`, `160000`) and the
    pointed-to type (`blob`, `tree`, or `commit` for a gitlink/submodule)
  - Blob: raw content
  - Tag: tag header and message
- `-e`: no output; exit code 0 if the object exists, non-zero otherwise (with `--json`/`--machine`, also writes `{ "exists": bool }` to stdout)
- `--ai <ID>`: prints a formatted summary (session summary for `ai_session` objects, full JSON for others)
- `--ai-list <TYPE>`: one object ID per line
- `--ai-list-types`: one type name per line

## Structured Output (JSON examples)

### Type mode (`-t`)

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "type",
    "object": "HEAD",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "object_type": "commit"
  }
}
```

### Size mode (`-s`)

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "size",
    "object": "HEAD",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "size": 342
  }
}
```

### Pretty-print mode (`-p`) -- commit

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "pretty",
    "object": "HEAD",
    "hash": "abc1234def5678901234567890abcdef12345678",
    "object_type": "commit",
    "tree": "def456...",
    "parents": ["abc123..."],
    "author": {
      "name": "Alice",
      "email": "alice@example.com",
      "timestamp": 1711929600,
      "timezone": "+0000"
    },
    "committer": {
      "name": "Alice",
      "email": "alice@example.com",
      "timestamp": 1711929600,
      "timezone": "+0000"
    },
    "message": "feat: add new feature"
  }
}
```

`message` is the commit message only (trimmed); extra headers such as
`gpgsig` or `encoding` never appear in it.

### Pretty-print mode (`-p`) -- tree

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "pretty",
    "object": "HEAD^{tree}",
    "hash": "def456...",
    "object_type": "tree",
    "entries": [
      { "mode": "100644", "object_type": "blob", "hash": "ce0136...", "name": "a.txt" },
      { "mode": "040000", "object_type": "tree", "hash": "add479...", "name": "src" },
      { "mode": "160000", "object_type": "commit", "hash": "5474b9...", "name": "vendor" }
    ]
  }
}
```

### AI list types

```json
{
  "ok": true,
  "command": "cat-file",
  "data": {
    "mode": "ai-list-types",
    "types": ["intent", "patchset", "plan", "run", "task"]
  }
}
```

Notes:

- `cat-file -e --json` / `--machine` emits `{ "exists": bool }` to stdout while preserving the exit-code contract (present → 0, well-formed-but-absent → 1, malformed name → 129)
- Blob/tag pretty-print JSON requires UTF-8 content; non-text payloads fail explicitly instead of returning lossy data

## Design Rationale

### Why add `--ai*` flags?

Libra's AI agent infrastructure stores process artifacts (intents, plans, tasks,
runs, patch sets, evidence, sessions) as Git objects on an orphan branch. Rather
than requiring a separate inspection tool, `cat-file` is the natural home
because it already handles "show me the raw content of an object by ID." The
`--ai*` flags extend this to the AI object namespace while keeping the familiar
interface. This means a single command can answer both "what type is this
commit?" and "what does this AI plan contain?" -- which is especially useful
during debugging of agent workflows.

### Batch modes and structured output

Git's batch modes read object IDs (or commands) from stdin for bulk inspection.
Libra exposes `--batch-check`, `--batch`, and `--batch-command` (the latter
dispatching `info <object>`, `contents <object>`, and `flush` per line), all sharing the same per-object
formatter with optional `=<format>` atom expansion. `--batch-all-objects` (with
`--batch`/`--batch-check`) enumerates every object in the store — loose plus
packed — in id order, instead of reading stdin. For agents, `--json` remains
the recommended interface — it returns typed fields in one call. Batch input is
streamed: each line is answered (and, without `--buffer`, flushed) before the
next is read, and non-UTF-8 lines are reported as `missing` rather than
failing the batch. `--buffer` / `--no-buffer` (last flag wins) control buffering
(block-buffer output instead of flushing per object; with `--batch-command`,
queue commands until an explicit `flush` command or end of input — it is what
makes `flush` valid; without `--buffer` the `flush` command is rejected with
`fatal: flush is only for --buffer mode`, exit 128, and `--buffer`/`--no-buffer`
require a batch mode). `--follow-symlinks` / `--no-follow-symlinks` follow
in-tree symbolic links when resolving `<tree-ish>:<path>` specs in batch modes.
When a batch format string contains `%(rest)` (not escaped as `%%(rest)`),
`--batch` and `--batch-check` split each stdin record at the first ASCII space
or tab (skipping consecutive spaces/tabs only; other whitespace such as `\v` or
`\f` is not a separator) before UTF-8 validation, passing the raw rest bytes
verbatim into `%(rest)` while resolving only the leading spec (even if the rest
contains non-UTF-8 bytes; `--batch-command` leaves `%(rest)` empty).

In `--batch-command` mode, each input line is validated against Git's command
table (`contents`, `info`, `flush`): the argument for `contents` and `info` is
everything after the single separating ASCII space verbatim without trimming
(so `info  HEAD` looks up ` HEAD` and `info HEAD extra` looks up `HEAD extra`).
Six invalid input forms fail with `fatal:` (`LBR-CLI-002`, exit `128`) after
flushing responses for any earlier valid lines: `empty command in input`,
`whitespace before command: '<line>'`, `unknown command: '<line>'`,
`info requires arguments` / `contents requires arguments`,
`flush takes no arguments`, and `flush is only for --buffer mode`. Git's
`mailmap` and `remote-object-info` batch commands are not supported and are
rejected as unknown commands.

### How does `-e` behave with `--json`?

By default the `-e` (existence check) mode is a silent probe that communicates
its result via exit code only: 0 means the object exists, non-zero means it does
not. This is the Unix convention for boolean predicates, so scripts can write
`if libra cat-file -e $hash; then ...`.

For agents that prefer structured output, `-e --json` (or `--machine`) emits a
`{ "exists": bool }` envelope on stdout **without** changing the exit-code
contract: a present object still exits 0, a well-formed but absent object still
exits 1 (with the JSON written first), and a malformed object name is still a
hard error (`LBR-CLI-003`, exit 129) that emits no envelope.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Print object type | `-t` | `-t` | N/A (no direct equivalent) |
| Print object size | `-s` | `-s` | N/A |
| Pretty-print content | `-p` | `-p` | N/A (`jj file show` for blobs) |
| Check existence | `-e` | `-e` | N/A |
| Batch mode | `--batch[=<format>]`, `--batch-check[=<format>]`, `--batch-command[=<format>]` (info/contents), `--batch-all-objects` (`%(objectname)`/`%(objecttype)`/`%(objectsize)`/`%(objectmode)`/`%(rest)`/`%%` atoms; `%(deltabase)`/`%(objectsize:disk)` explicitly unsupported), line-by-line streaming with byte-safe input, `--buffer` (block buffering; enables `--batch-command`'s `flush`), `-z`/`-Z`, `--follow-symlinks` | `--batch`, `--batch-check`, `--batch-command`, `--batch-all-objects`, `--buffer`, `-z`/`-Z`, `--follow-symlinks` | N/A |
| AI object inspection | `--ai`, `--ai-type` | N/A | N/A |
| AI object listing | `--ai-list`, `--ai-list-types` | N/A | N/A |
| JSON output | `--json` | No | No |
| Object resolution | SHA-1/SHA-256, refs, `@`, `^N`/`~N`, typed/recursive peel, numeric reflog selectors, `REV:path` | full rev-parse syntax | Change IDs, revsets |
| `--filters` | Rejected (`LBR-UNSUPPORTED-001`) | `--filters` (convert to/from external) | N/A |
| `--textconv` | Rejected (`LBR-UNSUPPORTED-001`) | `--textconv` | N/A |

### Unsupported Git Options

The following Git `cat-file` options are hidden from `--help` and explicitly
rejected before argument/mode checks or reading stdin with
`LBR-UNSUPPORTED-001` (exit `128`, `error: option '<flag>' is not supported by libra cat-file`,
with hint `see the cat-file row of COMPATIBILITY.md for the supported option set`):

- `--textconv`
- `--filters`
- `--path=<path>`
- `--use-mailmap`
- `--mailmap`
- `--filter=<filter-spec>`
- `--allow-unknown-type`
- `--unordered`

Negated forms that select Git's default behavior are accepted as hidden no-ops:
`--no-use-mailmap`, `--no-mailmap`, `--no-unordered`, `--no-filter`,
`--no-path`, and `--no-allow-unknown-type`. (`--no-textconv` and
`--no-filters` do not exist in Git and are not accepted.)

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Invalid object / revision or impossible peel (`Not a valid object name …`, `libra cat-file <object>: bad file`) | `LBR-CLI-003` | 129 |
| Invalid object type in `<type> <object>` (`invalid object type "<type>"`, D-type Git `die()`) | `LBR-CLI-002` | 128 |
| `--batch-command` input errors (`empty command in input`, `whitespace before command: '…'`, `unknown command: '…'`, `info requires arguments`, `contents requires arguments`, `flush takes no arguments`, `flush is only for --buffer mode`, D-type Git `die()`) | `LBR-CLI-002` | 128 |
| Invalid batch format string (`bad cat-file format: unknown atom '…'` / `unterminated atom`, D-type Git `die()`, checked before reading stdin) | `LBR-CLI-002` | 128 |
| Unsupported batch format atom (`%(deltabase)`, `%(objectsize:disk)`, X-type, checked before reading stdin) | `LBR-UNSUPPORTED-001` | 128 |
| Positional count / mode usage error (`only two arguments allowed in <type> <object> mode, not <n>`, `too many arguments`, `<object> required with '-<c>'`, `batch modes take no arguments`, `<object> is required for Git object modes`) | `LBR-CLI-002` | 129 |
| Failed to read object data | `LBR-IO-001` / `LBR-REPO-002` | 128 |

> Exit-code note: unresolvable object names and impossible peels (T-type) exit
> `129` (`LBR-CLI-003`), intentionally different from Git's `128` (ADR-PL-02).
> Git `die()` content/type rejections such as `invalid object type "<type>"`
> (D-type) exit `128` with `LBR-CLI-002`. Usage/count rejections (U-type/C-type)
> exit `129` with `LBR-CLI-002`. The `-e` existence probe keeps Git's exact
> contract: present `0`, well-formed-but-absent `1` (silent), malformed name `129`.


> `--separate-git-dir` pointer layouts are supported: when `<worktree>/.libra` is a
> `gitdir: <dir>` pointer file (created by `libra clone --separate-git-dir`), this
> command resolves the real metadata directory and reads `<dir>/libra.db` and
> `<dir>/objects` instead of `<worktree>/.libra`.
## Wave AE Notes (`CSN-03`)

- Transparently honors object replacements under `refs/replace/*` (or the namespace set by `GIT_REPLACE_REF_BASE`, defaulting to `refs/replace/`).
- Supports disabling replacement lookup via the global `--no-replace-objects` flag or `GIT_NO_REPLACE_OBJECTS=1` (`DEFER-PM-07`).
## Wave AF Notes (`PLM-02` — closes `#537`)

- **Format atoms (`DEFER-CF-01`)**: supports `%(deltabase)` and `%(objectsize:disk)` in batch format strings.
- **Content filters & mailmap (`DEFER-CF-02/03`)**: exposes `--textconv`, `--filters`, `--path <PATH>`, `--use-mailmap` / `--mailmap` / `--no-use-mailmap`, `--filter=<spec>`, `--unordered`, and `--allow-unknown-type`.
- **Batch modes & verbs (`DEFER-CF-03/04/06`)**: supports empty `--batch=` / `--batch-check=` formats, `--batch-all-objects --batch-command`, `mailmap` and `remote-object-info` batch verbs (honoring `transfer.advertiseObjectInfo`), and `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT`.
