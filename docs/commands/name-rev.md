# `libra name-rev`

Find symbolic names for given revisions (`git name-rev`).

## Synopsis

```bash
libra name-rev [OPTIONS] <commit-ish>...
libra name-rev [OPTIONS] --all
libra name-rev [OPTIONS] --stdin
```

## Description

`libra name-rev` resolves commit-ish arguments (or all reachable commits with `--all`, or commit OIDs inside standard input text with `--stdin`) to the closest human-readable ref-relative names such as `main`, `tags/v1.0~2`, or `remotes/origin/main^2`.

- Prefers concise paths and canonical prefix priorities (`tags/` when peeled under `refs/tags/*`, `heads/` stripped for `refs/heads/*`, and full suffix for other `refs/*` such as `remotes/...`), using topological generation/distance BFS scoring (`MERGE_TRAVERSAL_WEIGHT = 65_535`) so non-monotonic commit timestamps never cause pruning misses (`TC-1038`).
- Reads `core.commitGraph` (default `true`) `CGPH` v1 single and split commit-graphs (`O_NOFOLLOW`, bounded at `256 MiB` / `1 MiB` chain / `255` layers) for generation numbers and ancestry traversal (`TC-1039`), cleanly falling back when BLAKE3 or active `refs/replace/*` objects are present, and respects `core.abbrev` and `.libra/shallow`.
- Supports `--refs=<pattern>` and `--exclude=<pattern>` wildmatch filters (both repeatable, capped at `4096` bytes each; `--exclude` overrides `--refs`; `--no-refs` / `--no-exclude` clear prior patterns).
- `--all`, `--stdin` (`--annotate-stdin`), and positional `[COMMIT_ISH]...` are mutually exclusive (exit `129` on conflict); `--stdin` reads up to `16 MiB`.

Related commands: [`libra describe`](describe.md), [`libra rev-parse`](rev-parse.md), [`libra commit-graph`](commit-graph.md), and [`libra log`](log.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `[COMMIT_ISH]...` | | Commit-ish revisions (branch, tag, `HEAD`, or object ID) to name | None |
| `--name-only` | | Print only ref-based names without input revisions or object IDs | Off |
| `--no-name-only` | | Print both input revisions/object IDs and ref-based names | On (default) |
| `--tags` | | Only use tags (`refs/tags/*`) to name the commits | Off |
| `--no-tags` | | Use all candidate refs, not only tags | On (default) |
| `--refs <PATTERN>` | | Only use refs matching `PATTERN` (repeatable; OR semantics) | None |
| `--no-refs` | | Clear any previously specified `--refs` patterns | Off |
| `--exclude <PATTERN>` | | Ignore refs matching `PATTERN` (repeatable; takes precedence over `--refs`) | None |
| `--no-exclude` | | Clear any previously specified `--exclude` patterns | Off |
| `--all` | | List all commits reachable from all candidate refs | Off |
| `--no-all` | | Disable `--all` mode (last-one-wins) | Off |
| `--stdin` | | Annotate commit object IDs in text read from stdin (alias: `--annotate-stdin`) | Off |
| `--no-stdin` | | Disable `--stdin` / `--annotate-stdin` mode (alias: `--no-annotate-stdin`) | Off |
| `-q, --quiet` | `-q` | Suppress standard stdout output; keep warnings/errors on stderr | Off |
| `--undefined` | | Allow printing `undefined` when a commit cannot be named | On (default) |
| `--no-undefined` | | Fail when a commit cannot be named unless `--always` is also given | Off |
| `--always` | | Show a uniquely abbreviated commit object ID as fallback when `--no-undefined` is set | Off |
| `--no-always` | | Disable `--always` abbreviated commit ID fallback | On (default) |
| `--peel-tag` | | Peel annotated tags to commits when naming (`^0`) | On (default) |
| `--no-peel-tag` | | Accepted for Git `--no-peel-tag` option symmetry (last-one-wins) | Off |
| `--json` | `-J` | Emit structured JSON envelope to stdout (`pretty`, `compact`, `ndjson`) | Off |
| `--machine` | | Strict machine NDJSON mode (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
# Name HEAD relative to available refs
libra name-rev HEAD

# Name HEAD~2 using only tag refs
libra name-rev --tags HEAD~2

# Print only the symbolic name
libra name-rev --name-only main~1

# Consider only refs matching pattern and exclude release candidates
libra name-rev --refs='v1.*' --exclude='*rc*' HEAD

# List all commits reachable from refs
libra name-rev --all

# Annotate full commit OIDs read from stdin
libra log --oneline --no-abbrev-commit | libra name-rev --stdin

# Fall back to abbreviated OID when unnamed under --no-undefined
libra name-rev --no-undefined --always HEAD

# Emit structured JSON output
libra --json name-rev HEAD main~1
```

## Structured Output

With `--json` or `--machine`:

```json
{
  "ok": true,
  "command": "name-rev",
  "data": {
    "mode": "revs",
    "name_only": false,
    "tags_only": false,
    "entries": [
      {
        "input": "HEAD",
        "resolved_commit": "0123456789abcdef0123456789abcdef01234567",
        "name": "main",
        "display": "HEAD main"
      }
    ]
  }
}
```

- `mode`: `"revs"`, `"all"`, or `"stdin"`.
- In `--stdin` mode, `annotated_text` carries the full annotated input text (`skip_serializing_if` `None`).
- `resolved_commit` is omitted when unavailable (`skip_serializing_if` `None`).

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Symbolic relative commit naming (`<ref>~N^M`) | `libra name-rev` | `git name-rev` | N/A |
| `--name-only`, `--tags`, `--refs`, `--exclude`, `--no-*` toggles | Supported | Supported | N/A |
| `--all` & `--stdin` / `--annotate-stdin` | Supported (16 MiB stdin cap) | Supported | N/A |
| `--undefined` / `--no-undefined` / `--always` / `--peel-tag` | Supported | Supported | N/A |
| Non-monotonic timestamps (`TC-1038`) & `CGPH` v1 commit-graph (`TC-1039`) | Supported | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Naming succeeded (or zero args when not using `--all`/`--stdin`) | — | `0` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Commit cannot be named under `--no-undefined` without `--always` | `LBR-CLI-002` | `128` |
| Stdin exceeds 16 MiB, unreadable store/commit-graph, or I/O error | `LBR-IO-001` | `128` |
| Unborn repository or object-resolution failure | `LBR-REPO-003` / `LBR-REPO-002` | `128` |
| Mutually exclusive `--all`/`--stdin`/positional args, >4096-byte glob pattern, or invalid/ambiguous target ref | `LBR-CLI-002` / `LBR-CLI-003` | `129` |
