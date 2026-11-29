# `libra check-attr`

Report the Git/Libra attributes that apply to one or more pathnames — the Libra
analogue of `git check-attr`.

> Intentional difference (see
> [`docs/development/commands/_compatibility.md`](../development/commands/_compatibility.md)
> decision **D5**): Libra does **not** implement the Git `.gitattributes`
> smudge/clean filter bridge. `check-attr` is a read-only query over
> attributes, not a filter driver.

Attribute sources are applied from lower to higher precedence:
`core.attributesFile` (the key is matched case-insensitively), per-directory
`.gitattributes` from root to child,
same-directory `.libra_attributes`, then the worktree-local
When `core.attributesFile` is not configured, the global tier falls back to
Git's XDG default: `$XDG_CONFIG_HOME/git/attributes`, or
`$HOME/.config/git/attributes` when `XDG_CONFIG_HOME` is empty. An explicitly
configured file suppresses that default (even when the configured path does not
exist).

`info/attributes` — `.libra/info/attributes` in the CURRENT worktree's own
gitdir, plus `.git/info/attributes` in a Git-layout or dual-layout tree (a
repo converted from Git keeps both consulted). Libra extension files
override sibling `.gitattributes` rules, while `info/attributes` keeps
Git's highest-precedence worktree-local tier. It is per-worktree: each
isolated linked worktree reads its own file, never another's via `commondir`
(intentionally different from Git's repository-wide sharing; a pre-isolation
legacy-symlink worktree still shares main's until migrated).

## Synopsis

```
libra check-attr [-z] <attr>... [--] <pathname>...
libra check-attr [-z] -a | --all [--] <pathname>...
libra check-attr [-z] (<attr>... | --all) --stdin
```

## Description

For every `(pathname, attribute)` pair, `check-attr` prints the attribute's
value. The value is one of:

- `lfs` — for the `filter` attribute when the path is LFS-tracked
  (an attributes source has a `filter=lfs` pattern matching it).
- `set` / `unset` — for bare attributes or `-attr` rules.
- `unspecified` — the attribute is not set on the path.

`--all` lists attributes in Git's registration order rather than
alphabetically: the built-ins (`binary`, `diff`, `merge`, `text`) first, then the
remaining names in the order their attribute files are read — global
(`core.attributesFile`) → root `.gitattributes` then `.libra_attributes` →
`info/attributes` → subdirectory files from shallow to deep — with the first
occurrence in a file registering the name.

`--all` reports only the attributes that are actually **set** on each path
(for example `filter: lfs` or `diff: <driver>`).

The command always exits `0` on success, even when every queried attribute is
`unspecified`; it exits `128` on a usage or repository error.

## Argument forms

Because attributes and pathnames are both positional, they are disambiguated as:

- `--all`: every positional argument is a pathname.
- An explicit `--`: attributes precede it, pathnames follow it.
- `--stdin`: positional arguments are attribute names; pathnames come from stdin.
- Otherwise: the **first** positional is the attribute and the rest are
  pathnames (use `--` for multiple attributes).

`[attr]<name> <assignments>` lines in the root `.gitattributes`/`.libra_attributes`,
`info/attributes`, or `core.attributesFile` define macros. A `Set` assignment on a
macro name expands its body in place (macros may reference other macros; expansion
is iterative so very long chains work); `!macro` blocks the earlier expansion. The
built-in `binary` macro expands to `-diff -merge -text` at the lowest precedence.
Same-named macros resolve by source precedence (`info/attributes` > root files >
`core.attributesFile` > built-in) and the last definition within one file wins.
Macros defined in subdirectory attribute files are ignored, and for each attribute
the first assignment found while walking sources from highest to lowest precedence
wins.

Attribute names are validated before any path or stdin read: a name must be
non-empty and consist only of `[-A-Za-z0-9_.]`, never starting with `-`.
An invalid name fails with `<name>: not a valid attribute name` (`LBR-CLI-002`),
and `--all` combined with attributes before `--` fails with
`Attributes and --all both specified` (`LBR-CLI-002`).

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `<attr>...` | Attribute names to query. | `libra check-attr filter a.bin` |
| `<pathname>...` | Paths to test (after `--`, or following the attribute). | `libra check-attr filter -- a.bin b.c` |
| `-a`, `--all` | Report every attribute set on each path. | `libra check-attr --all data.bin` |
| `--stdin` | Read pathnames from standard input. | `libra check-attr filter --stdin` |
| `--cached` | Read attribute files from the index instead of the working tree | `libra check-attr --cached diff f.txt` |
| `--source=<tree>` | Read attribute files from `<tree>` (a tree-ish is peeled to its tree) | `libra check-attr --source=HEAD diff f.txt` |
| `-z` | NUL-delimit `--stdin` input and output. | `libra check-attr -z filter --stdin` |
| `--json` / `--machine` | Structured output: `{ results: [{ path, attr, value }] }`. | `libra check-attr --json filter a.bin` |

## Output

- Default: `<path>: <attr>: <value>` per line.
- `-z`: the three fields NUL-separated, each record NUL-terminated.

## Examples

```bash
# Is a.bin run through the LFS filter?
libra check-attr filter a.bin
# -> a.bin: filter: lfs   (if an attributes source tracks *.bin)

# Query multiple attributes (use -- to separate)
libra check-attr filter text -- a.bin notes.txt

# All set attributes for a path
libra check-attr --all a.bin

# Stream pathnames from another command
libra ls-files -z | libra check-attr -z filter --stdin

# Structured output for agents
libra check-attr --json filter a.bin
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Query an attribute | `libra check-attr filter a.bin` | `git check-attr filter a.bin` |
| All attributes | `libra check-attr --all a.bin` | `git check-attr --all a.bin` |
| From stdin | `libra check-attr filter --stdin` | `git check-attr filter --stdin` |

Libra reads attributes such as `filter`, `diff`, and `export-ignore`, but it
does not run smudge/clean filters. `--cached` reads attribute files from the
index and `--source=<tree>` from a tree (mutually exclusive); attribute macro
expansion is supported.
