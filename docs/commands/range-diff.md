# `libra range-diff`

Compare two commit ranges (e.g., two versions of a rebase branch) (`git range-diff`).

## Synopsis

```bash
libra range-diff [OPTIONS] <rev1>...<rev2>
libra range-diff [OPTIONS] <range1> <range2>
libra range-diff [OPTIONS] <base> <rev1> <rev2>
```

## Description

`libra range-diff` compares two versions of a patch series by extracting normalized diffs (capped at `256` commits per side, `8 MiB` per-commit & `64 MiB` total normalized patch bytes, `32 MiB` per-commit diff blob budget, and `64` parents / `16 MiB` object / `32 MiB` cumulative parent-commit reads for `--remerge-diff`), solving an optimal min-cost bipartite assignment (Jonker-Volgenant) weighted by `--creation-factor`, and printing commit correspondence lines (`=`, `!`, `<`, `>`) alongside outer/inner patch diffs.

- Accepts all three Git range-comparison forms: `<rev1>...<rev2>` (symmetric three-dot), `<range1> <range2>` (explicit pair of ranges), and `<base> <rev1> <rev2>` (`<base>..<rev1>` vs `<base>..<rev2>`).
- Honors `DiffArgs` rename detection, `.libra/shallow` / `ShallowSet`, and `color.diff` / `color.ui` / `color.diff.commit` color configuration, supporting both dual-color (`--dual-color`, default) and single-layer (`--no-dual-color`) highlighting.
- Supports `--notes[=<REF>]` (with `=`; bare `--notes` defaults to `refs/notes/commits`) and `--diff-merges` (`off`/`none`, `first-parent`/`1`/`m`, `remerge`/`r`) / `--remerge-diff` for comparing ranges containing merge commits or commit notes.
- Strictly read-only on repository refs, index, objects, and working tree.

Related commands: [`libra diff`](diff.md), [`libra log`](log.md), [`libra format-patch`](format-patch.md), and [`libra show-branch`](show-branch.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `<REV>...` | | Revisions or ranges to compare (`<rev1>...<rev2>`, `<range1> <range2>`, or `<base> <rev1> <rev2>`) | Required |
| `--creation-factor <PERCENT>` | | Weight of creation/deletion cost relative to diff size as a percentage | `60` |
| `--dual-color` | | Highlight both outer and inner diff changes with dual colors | On (default) |
| `--no-dual-color` | | Use simple single-layer diff colors instead of dual-color highlighting | Off |
| `--left-only` | | Only show commits and differences belonging to the first range | Off |
| `--right-only` | | Only show commits and differences belonging to the second range | Off |
| `--notes[=<REF>]` | | Include commit notes when comparing patches (`=` required if `REF` is given; bare `--notes` uses `refs/notes/commits`) | Off |
| `--no-notes` | | Do not include commit notes when comparing patches | Off |
| `--diff-merges <STYLE>` | | Control how merge commits in the compared ranges are processed (`off`, `none`, `first-parent`, `1`, `m`, `remerge`, `r`) | `off` |
| `--remerge-diff` | | Shorthand for `--diff-merges=remerge`: diff merges against their remerged parent tree | Off |
| `-s, --no-patch` | `-s` | Suppress diff-of-diffs output and print only commit correspondence lines | Off |
| `-q, --quiet` | `-q` | Suppress standard stdout output; keep warnings/errors on stderr | Off |
| `--json` | `-J` | Emit structured JSON envelope to stdout (`pretty`, `compact`, `ndjson`) | Off |
| `--machine` | | Strict machine NDJSON mode (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
# Compare topic branches sharing a base
libra range-diff main...topic-v2

# Compare two explicit commit ranges
libra range-diff main..v1 main..v2

# Compare base..v1 against base..v2
libra range-diff base v1 v2

# Prefer pairing divergent commits over delete+add
libra range-diff --creation-factor=80 v1...v2

# Omit commits unique to the right range
libra range-diff --left-only v1...v2

# Render outer diff colors without dim/bold inner lines and omit patches
libra range-diff --no-dual-color -s v1...v2

# Emit structured JSON comparison entries
libra --json range-diff main..v1 main..v2
```

## Structured Output

With `--json` or `--machine`:

```json
{
  "ok": true,
  "command": "range-diff",
  "data": {
    "creation_factor": 60,
    "entries": [
      {
        "status": "equal",
        "left_index": 1,
        "left_commit": "1111111111111111111111111111111111111111",
        "right_index": 1,
        "right_commit": "2222222222222222222222222222222222222222",
        "subject": "feat: initial implementation"
      }
    ]
  }
}
```

- `entries[].status` is `"equal"`, `"modified"`, `"deleted"`, or `"added"`.
- `left_index`, `left_commit`, `right_index`, `right_commit` are omitted when `None`; `patch_diff` is omitted when empty (or with `-s`/`--no-patch`).

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| `<r1>...<r2>`, `<range1> <range2>`, `<base> <r1> <r2>` | `libra range-diff` | `git range-diff` | N/A |
| `--creation-factor` bipartite matching | Supported (256 commits/side, 8 MiB/commit & 64 MiB total patch, 32 MiB/commit blob caps) | Supported | N/A |
| `--[no-]dual-color`, `--left-only`, `--right-only`, `-s`/`--no-patch` | Supported | Supported | N/A |
| `--notes[=<REF>]` / `--no-notes` | Supported | Supported | N/A |
| `--diff-merges` (`off`/`none`, `first-parent`/`1`/`m`, `remerge`/`r`) & `--remerge-diff` | Supported (bounded to 64 parents & 16 MiB/32 MiB parent-commit reads) | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Comparison completed | — | `0` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Missing/ambiguous revision, >256 commits per side, patch/blob memory budget exceeded, or corrupt object | `LBR-CLI-003` / `LBR-CLI-002` / `LBR-REPO-002` | `128` |
| Repository or config read failure | `LBR-IO-001` | `128` |
| Invalid CLI argument count, invalid `--diff-merges`, or flag conflict | `LBR-CLI-002` | `129` |
