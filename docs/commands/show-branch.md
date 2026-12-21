# `libra show-branch`

Show branches and their commits (`git show-branch`).

## Synopsis

```bash
libra show-branch [OPTIONS] [REV]...
```

## Description

`libra show-branch` prints an ancestry matrix comparing up to `29` branch/revision heads (`MAX_SHOW_BRANCH_REVS = 29`) and exploring up to `50,000` commits (`MAX_EXPLORED_COMMITS = 50_000`), showing the branch legend above `---` and reachability columns (`!`, `*`, `+`, `-`) per commit below.

- Without `[REV]...` (and without `-a`/`-r`/`--reflog`), defaults to local branches under `refs/heads/*` (honoring `showbranch.default` configuration when present); `-a`/`--all` includes both local and remote-tracking branches, while `-r`/`--remotes` includes only remote-tracking branches.
- Supports `--topo-order`, `--date-order`, `--sparse`, `--more[=<N>]` / `--no-more` (where bare `--more` implies `1` additional commit past the common ancestor), `--list` (legend only, equivalent to `--more=-1`), `--topics`, `--no-name` / `--name`, `--sha1-name`, and `--current`.
- With `--merge-base`, prints common merge-base commit ID(s) across the given revisions and exits `0` when found or `1` when none exist; `--independent` prints tips not reachable from any other specified revision.
- With `-g`/`--reflog [<N[,BASE]>]`, displays recent reflog entries for a single ref across both SQLite and Redb reflog stores (mutually exclusive with `-a`/`-r`/`--merge-base`/`--independent`/`--topics`).
- Honors `.libra/shallow` / `ShallowSet` and `color.showbranch` / `color.ui`.
- Human `--list` output uses `* [branch] subject` for the current branch and two leading spaces for every other branch. It never uses matrix indentation or ANSI color, even with `--color=always`, and `--no-name` does not remove branch names from list headers.
- If the selected human-output revision set is empty (for example, `--remotes` with no remote-tracking branches), the command exits `0`, writes nothing to stdout, and writes `No revs to be shown.` followed by one newline to stderr unless quiet mode is active. Empty JSON output retains the structured envelope without this human diagnostic.

Related commands: [`libra branch`](branch.md), [`libra log`](log.md), [`libra merge-base`](merge-base.md), and [`libra rev-list`](rev-list.md).

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `[REV]...` | | Branch names, revisions, or glob patterns to display | Local branches / `showbranch.default` |
| `-a, --all` | `-a` | Show both remote-tracking branches and local branches | Off |
| `-r, --remotes` | `-r` | Show only remote-tracking branches | Off |
| `--list` | | Display only the branch summary legend without commits (equivalent to `--more=-1`) | Off |
| `--topo-order` | | Show commits in topological order (default: no parents shown before children) | On (default) |
| `--date-order` | | Sort commits by committer timestamp while respecting topological constraints | Off |
| `--sparse` | | Show merge commits even when reachable from only one branch tip | Off |
| `--more[=<N>]` | | Show `N` additional commits past the common ancestor (`=` required if `N` is given; bare `--more` implies `1`) | `0` |
| `--no-more` | | Reset `--more` back to `0` additional commits past the common ancestor | Off |
| `--no-name` | | Omit commit naming prefixes (such as `[main^]`) on commit lines | Off |
| `--name` | | Show commit naming prefixes on commit lines | On (default) |
| `--sha1-name` | | Name each commit using its abbreviated object ID instead of relative ref syntax | Off |
| `--current` | | Include the current branch or detached `HEAD` if not already listed | Off |
| `-q, --quiet` | `-q` | Suppress standard stdout output; keep warnings/errors on stderr | Off |
| `--merge-base` | | Print possible common merge bases for the specified revisions and exit | Off |
| `--independent` | | Print tips that are not reachable from any other specified revision and exit | Off |
| `-g, --reflog [<N[,BASE]>]` | `-g` | Show `N` most recent reflog entries for a ref (optionally starting at `BASE`) | Off |
| `--topics` | | Show only commits not exclusively on the first branch | Off |
| `--json` | `-J` | Emit structured JSON envelope to stdout (`pretty`, `compact`, `ndjson`) | Off |
| `--machine` | | Strict machine NDJSON mode (`--json=ndjson --no-pager --color=never --quiet`) | Off |

## Examples

```bash
# Show all local branches and their commits
libra show-branch

# Include both local and remote-tracking branches
libra show-branch -a

# Show only branch summary lines without commits
libra show-branch --list

# Show 3 extra commits past the common ancestor
libra show-branch --more=3 main topic

# Hide commits reachable only from main
libra show-branch --topics main t1 t2

# Print common merge base commit ID(s)
libra show-branch --merge-base main topic

# Show the 5 most recent reflog entries for main
libra show-branch -g5 main

# Emit structured JSON matrix
libra --json show-branch main topic
```

## Structured Output

With `--json` or `--machine`:

```json
{
  "ok": true,
  "command": "show-branch",
  "data": {
    "branches": [
      {
        "name": "main",
        "commit": "1111111111111111111111111111111111111111",
        "current": true,
        "legend": "* [main] init"
      }
    ],
    "commits": [
      {
        "commit": "1111111111111111111111111111111111111111",
        "name": "main",
        "subject": "init",
        "columns": "*"
      }
    ]
  }
}
```

- `oids`: populated for `--merge-base` and `--independent` modes (omitted when empty).
- `branches` and `commits`: omitted when empty (`--list` omits `commits`; `--merge-base`/`--independent` omit `branches` and `commits`); `commits[].name` is omitted when `--no-name` is active.

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Branch ancestry matrix (`!` / `*` / `+` / `-`) | `libra show-branch` (≤29 revs) | `git show-branch` | N/A |
| `-a`/`--all`, `-r`/`--remotes`, `--list`, `--current`, `--topics`, `--sparse` | Supported | Supported | N/A |
| `--more[=<N>]`, `--no-more`, `--topo-order`, `--date-order` | Supported | Supported | N/A |
| `--[no-]name`, `--sha1-name`, `--merge-base`, `--independent` | Supported | Supported | N/A |
| `-g`/`--reflog [<N[,BASE]>]` | Supported (SQLite & Redb reflogs) | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Matrix/tips printed cleanly or `--merge-base` found common ancestor(s) | — | `0` |
| Empty human revision selection, including empty `--remotes` | — | `0` (empty stdout; non-quiet mode writes `No revs to be shown.` to stderr) |
| `--merge-base` found no common ancestor | — | `1` |
| Not inside a Libra repository | `LBR-REPO-001` | `128` |
| Invalid/missing revision, >29 revisions, >50,000 explored commits, or corrupt object | `LBR-CLI-003` / `LBR-CLI-002` / `LBR-REPO-002` | `128` |
| Reflog or repository read failure | `LBR-IO-001` | `128` |
| Invalid `--more` / `--reflog` syntax or conflicting `-g` + `-a`/`-r` flags | `LBR-CLI-002` | `129` |
