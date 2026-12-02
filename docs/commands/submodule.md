# `submodule` policy

## Status

`libra submodule` is intentionally unsupported under compatibility decision
**D1**. Libra does not register a `Commands::Submodule` variant, does not
execute any submodule operation (`add`, `status`, `init`, `update`, `deinit`,
`absorbgitdirs`, `foreach`, `sync`, `set-url`, `set-branch`, `summary`), does
not parse or create `.gitmodules`, and does not check out `160000` gitlinks.

Any top-level `libra submodule ...` invocation (including `libra submodule
--help`, both inside and outside a repository, and with leading global options
or `--`) is explicitly recognized outside the `Commands` enum and fails
immediately with:

- Stable error code: `LBR-UNSUPPORTED-001`
- Default exit code: `128` (changed from the generic unknown-command exit `129`
  / `LBR-CLI-001`)
- Fine exit code (`LIBRA_FINE_EXIT_CODES=1`): `8` (changed from `2`)
- Machine output (`--json` and `--machine`): structured JSON error envelope on
  stderr with `error_code: "LBR-UNSUPPORTED-001"` and `exit_code` equal to the
  active process exit code (`128` or `8`)
- Zero writes: fails before touching the working tree, index, objects, SQLite
  database/WAL/SHM, global/repository configuration, or `.gitmodules`
- No misleading similar-subcommand suggestion (does not emit unknown-command
  wording or fuzzy similarity hints)
- Bounded alternative hints (at most two `Hint:` lines):
  1. Standalone clone into a non-existent directory:
     `libra clone <submodule-url> <independent-dir>` (does not run parent
     `submodule init`/`update` or pin the parent gitlink; links to
     `docs/commands/submodule.md`)
  2. Composed dependencies: use a package manager or vendoring (existing
     `160000` gitlink entries are preserved and are not checked out)

Unlisted unknown commands (such as `libra name-rev`) keep `LBR-CLI-001`
(default exit `129`, fine exit `2`), and removed commands (`code`, `usage`,
`publish`) keep their removal hints. Passing `submodule` as a flag value (such
as `--progress submodule` or `--max-connections submodule`) or as a
non-top-level argument does not trigger this refusal.

## Limited alternatives

Libra preserves existing `160000` gitlink entries in trees and the index
without checking them out. Neither alternative below is a drop-in equivalent
to Git's `submodule` command family:

- **Independent clone:** `libra clone <submodule-url> <independent-dir>` creates
  a separate Libra repository (`.libra`) in a **non-existent** directory. It
  does **not** run parent `submodule init`/`update`/`status`, does **not** pin
  the parent repository's gitlink entry, and does **not** assume an existing
  stock-Git `.git` submodule directory can be opened directly by Libra.
- **Package manager or vendoring:** for composed dependencies that must be
  versioned alongside a project, prefer a language package manager, vendoring,
  or a monorepo layout.
- **Searching inside an independent clone:** `libra grep` only searches inside
  that independent repository; it is not a general replacement for
  `git submodule` or recursive submodule search.

## Examples

Clone a dependency into a separate non-existent directory and inspect or search
that independent Libra repository:

```sh
libra clone https://example.org/project/dependency.git dependency-copy
cd dependency-copy
libra status
# Only when searching inside the independent clone
libra grep 'needle'
```

## Compatibility

| Surface | Libra | Stock Git |
|---------|-------|-----------|
| `submodule` top-level command | Unsupported (D1, `LBR-UNSUPPORTED-001`, exit 128 / fine 8) | `git submodule` |
| `.gitmodules` parsing & gitlink checkout | Unsupported (DEFER-SM-01) | Supported |
| `clone --recurse-submodules` | Unsupported (D4 / DEFER-SM-02) | Supported |
| `grep --recurse-submodules` content search | Unsupported (DEFER-SM-03) | Supported |
| Existing `160000` gitlink index/tree entries | Preserved safely without checkout | Checked out via submodule workflow |

See [`clone.md`](clone.md), [`grep.md`](grep.md), and
[`COMPATIBILITY.md`](../../COMPATIBILITY.md) for the command-level matrix.
