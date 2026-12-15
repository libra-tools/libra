# `libra fast-import`

Import a Git fast-import stream into a Libra repository. It is the natural
counterpart to [`fast-export`](fast-export.md).

## Synopsis

```text
libra fast-import [<file>] [--input <file>] [--dry-run] [--max-count <n>] [--quiet] [--stats] [--no-stats] [--force] [--done] [--big-file-threshold <n>[k|m|g]]
```

## Description

Supported directives include:

- `blob` with marks and counted or delimited `data`;
- `commit <ref>` with `mark`, `author`, `committer`, message `data`, `from`,
  `merge`, `M`, `D`, `C`, `R`, `N`, and `deleteall`;
- inline blob data in `M ... inline` and `N inline`;
- annotated `tag` records (including optional marks and commit/tree/blob/tag
  targets);
- `reset <ref>` with `from`, or ref deletion when `from` is omitted;
- `checkpoint`, `done`, and lenient `feature`/`option`/`progress` preambles.

A from line may name a full refs/ path or a full object ID followed by ^0.

This narrow `^0` peel syntax is supported on `commit`, `tag`, and `reset` `from` lines (peeling tags to their target commit); bare ref names, short object IDs, and other revision operators remain rejected.

Without a from line, a commit continues from the tip that this stream last set for the same ref.

For non-notes refs, each commit records its new commit ID as the ref's in-stream tip (persisted across `checkpoint`); `reset <ref>` with `from <commit>` updates that tip, while `reset <ref>` without `from` (or with a non-commit target) clears it. `refs/notes/*` commits keep their separate notes staging path and do not chain via the in-stream tip table.

Paths accept Git C-style quoting and are rejected if they are absolute, empty,
traversing, or not valid UTF-8 for Libra's tree model. Commit/tag messages must
also be UTF-8 and fail rather than being lossily changed. `M` validates that the
file mode matches the referenced object type, preventing corrupt tree entries.

Branches and tags are persisted in their normal ref stores. `refs/notes/*`
commits are translated to Libra's notes table from either `N` records or Git's
tree-shaped notes commits. Other ref namespaces fail closed.

### Transaction model

Objects are written while parsing. Branch, tag, and notes changes are buffered
and published together in one SQLite transaction at `checkpoint`, `done`, or a
clean EOF. A failure before publication changes no refs or notes; any already
written objects are unreachable and can be reclaimed with `libra fsck` followed
by `libra maintenance run --task gc` (preview first with `--dry-run`).
A `checkpoint` intentionally makes the preceding batch durable.

### Safety and resource limits

- Total input defaults to 1 GiB and is controlled by
  `fastimport.maxInputSize`; unreadable, invalid, or zero values fail closed.
- A command/header line is limited to 1 MiB before allocation grows further.
- Top-level blob, commit, and tag objects default to a 1,000,000-object limit;
  `--max-count` changes it. Derived trees are not counted separately.
- Literal object IDs must match the repository's SHA-1/SHA-256 format, marks
  must be unique, and referenced objects must exist with the required type.

## Options

| Option | Description |
|---|---|
| `<file>` | Positional stream file, equivalent to `--input` (Libra extension; Git does not accept a positional `<file>` argument). |
| `--input <file>` | Read from a file instead of stdin. |
| `--dry-run` | Parse and report what would be imported without updating refs (objects are still written; Libra extension — Git has no `--dry-run`). |
| `--max-count <n>` | Set the top-level imported-object ceiling. |
| `--quiet` | Suppress the end-of-stream statistics on stderr (last of `--quiet` / `--stats` / `--no-stats` wins). |
| `--stats` | Display end-of-stream statistics on stderr (enabled by default; overrides an earlier `--quiet` or `--no-stats`). |
| `--no-stats` | Disable end-of-stream statistics on stderr (overrides an earlier `--stats`). |
| `--force` | Allow non-fast-forward updates to existing branches (equivalent to `feature force`). Without `--force`, non-fast-forward branch updates emit a warning to stderr, leave those branches unchanged, apply all other refs, and exit `1`. |
| `--done` | Require the input stream to terminate with a `done` directive (equivalent to `feature done`). Truncation or EOF before `done` fails (`128`) without publishing buffered refs. |
| `--big-file-threshold <n>[k\|m\|g]` | Validate and accept a big-file threshold (`k`/`m`/`g` suffixes supported); Libra stores loose objects without delta chains, so this matches Git semantics. Invalid values fail with exit `129`. |

`progress <text>` directives are emitted verbatim to stdout. End-of-stream statistics (`Total objects`, `blobs`, `trees`, `commits`, `tags`, `Total branches`, `marks`, and the import summary line) are written to stderr; Git's internal memory-allocator lines (`Alloc'd objects`, `pools`, `Memory total`, `pack_report`) are intentionally omitted. The import protocol remains raw even when global JSON/machine flags are set.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | The stream completed and all ref updates were published. |
| `1` | One or more branch updates were skipped as non-fast-forward (without `--force` / `feature force`); other valid refs were still updated. |
| `128` | Malformed/unsupported input, missing `done` under `--done` / `feature done`, invalid config/ref/path/object, a limit, repository, transaction, or IO failure. |
| `129` | Invalid CLI option value (such as an invalid `--big-file-threshold`). |

## Examples

```bash
libra fast-export --all | libra fast-import --quiet
libra fast-import < repository.fi
libra fast-import --input repository.fi --max-count 2000000
```

## Comparison with Git

| Task | Libra | Git |
|---|---|---|
| Import a stream | `libra fast-import` | `git fast-import` |

Deferred protocol commands include `cat-blob`, `ls`, and `get-mark`; marks-file
import/export and truly streaming multi-GiB object payloads are also deferred.
