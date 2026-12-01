# `sparse-checkout` policy

## Status

`libra sparse-checkout` is intentionally unsupported under compatibility
decision **D10**. Libra does not register a `Commands::SparseCheckout` variant,
does not materialize sparse working trees, does not evaluate
`core.sparseCheckout` / cone / non-cone patterns, and does not read or write
sparse pattern files.

Any top-level `libra sparse-checkout ...` invocation (including
`libra sparse-checkout --help`, both inside and outside a repository) is
explicitly recognized outside the `Commands` enum and fails immediately with:

- Stable error code: `LBR-UNSUPPORTED-001`
- Default exit code: `128` (changed from the generic unknown-command exit `129`
  / `LBR-CLI-001`)
- Fine exit code (`LIBRA_FINE_EXIT_CODES=1`): `8` (changed from `2`)
- Machine output (`--json` and `--machine`): structured JSON error envelope on
  stderr with `error_code: "LBR-UNSUPPORTED-001"` and `exit_code` equal to the
  active process exit code (`128` or `8`)
- Zero writes: fails before touching the working tree, index, objects, SQLite
  database/WAL/SHM, or global/repository configuration
- No misleading similar-subcommand suggestion (does not emit clap's
  `a similar subcommand exists` suggestion for `sparse-view`)
- Bounded alternative hints (at most two `Hint:` lines):
  1. Display-only view configuration: `libra sparse-view set 'src/**' 'docs/**'`
     (saves view config, filters display output only, does not materialize the
     working tree; links to `docs/commands/sparse-checkout.md`)
  2. Index-only `skip-worktree` bit: `libra update-index --skip-worktree <tracked-path>`
     and `libra add --sparse <tracked-path>` (index-only; paths must already be
     tracked and untracked paths fail)

Unlisted unknown commands (such as `libra name-rev`) keep `LBR-CLI-001`
(default exit `129`, fine exit `2`), and removed commands (`code`, `usage`,
`publish`) keep their removal hints. Passing `sparse-checkout` as a
non-top-level argument or path value does not trigger this refusal.

## Limited non-materializing tools

Libra provides two narrow tools that are **not** equivalents to Git
sparse-checkout working-tree materialization:

- `libra sparse-view set <pattern>...` saves and enables a view configuration
  via `SparseViewStore::replace`, but only filters display commands such as
  `libra ls-files` and worktree `libra diff`. It does not modify working-tree
  files or `skip-worktree` index bits.
- `libra update-index --skip-worktree <path>` marks an **already tracked**
  index entry with the `skip-worktree` bit without reading or materializing the
  working tree (untracked paths fail). Use `libra add --sparse <path>` to
  explicitly stage a modified existing file that carries `skip-worktree`.

## Examples

Save and enable a display-only sparse view in an existing Libra repository
(does not materialize or prune working-tree files):

```sh
libra sparse-view set 'src/**' 'docs/**'
libra ls-files
libra diff
```

Mark an already tracked index entry with `skip-worktree` and stage explicit
updates when needed:

```sh
libra update-index --skip-worktree tracked-file.txt
libra add --sparse tracked-file.txt
```

## Compatibility

| Surface | Libra | Stock Git |
|---------|-------|-----------|
| `sparse-checkout` top-level command | Unsupported (D10, `LBR-UNSUPPORTED-001`, exit 128 / fine 8) | `git sparse-checkout` |
| Working-tree sparse materialization & `core.sparseCheckout` | Unsupported (DEFER-SC-01) | Supported |
| Display-only path filtering | `libra sparse-view` (Libra-specific) | — |
| Index `skip-worktree` bit | `libra update-index --skip-worktree` / `libra add --sparse` | `git update-index --skip-worktree` / `git add --sparse` |

See [`sparse-view.md`](sparse-view.md), [`update-index.md`](update-index.md),
and [`COMPATIBILITY.md`](../../COMPATIBILITY.md) for the command-level matrix.
