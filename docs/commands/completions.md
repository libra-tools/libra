# `libra completions`

Generate a shell completion script for the `libra` CLI. This mirrors the
ergonomics of Lore's `completions` command and the `git completion` contrib
scripts, so shells can tab-complete Libra subcommands, flags, and—when opted
into `--dynamic`—live local repository and configuration objects.

## Synopsis

```
libra completions [--bin-name <NAME>] [--dynamic] <shell>
```

`<shell>` is one of `bash`, `zsh`, `fish`, `powershell`, or `elvish`.

## Description

By default, `completions` prints a static AOT completion script for the requested shell to
stdout. The script is generated from Libra's live compiled clap command tree via the static
completion metadata boundary (`src/internal/completion/`), so every public command path,
nested subcommand, flag, visible alias, feature-gated command, compile-time fixed option
value (such as `--conflict`, `--algorithm`, `--object-format`, `--type`, `--profile`,
`--state`, and supported agent slugs), and static filesystem file/directory hint (across
core working-tree, plumbing, and Libra extension commands) matches the current build without
duplicating a parser or restricting open-ended CLI inputs. Secret and creation-name
parameters do not receive enumerated suggestions, revision and free-text arguments do not
acquire path-only hints, and static filesystem hints do not claim Git index-aware filtering
or repository object discovery. (`bash`, `zsh`, and `fish` emit static option-value tables
and file/directory hints directly, including newline-safe `compopt -o filenames` /
`compopt -o plusdirs` in bash, `_files` / `_files -/` in zsh, and `-r -F` /
`__fish_complete_directories` in fish; `powershell` and `elvish` AOT scripts from
`clap_complete` emit subcommands and flags.)

Pass `--dynamic` to emit an opt-in dynamic registration script instead. In dynamic mode,
the shell invokes `libra` (or `<NAME>`) with `COMPLETE=<shell>` on tab completion to
compute context-aware local suggestions across:

- References and revisions (local branches, tags, remote-tracking refs, special refs such as
  `HEAD`/`FETCH_HEAD`, notes refs, reflog targets, and range expressions where accepted by
  the command; ambiguous short names are disambiguated with full canonical refs and creation
  destinations such as `switch -c <new>` remain unpopulated)
- Configured remotes and local refspec components (`push`, `fetch`, `pull`, `remote`,
  `ls-remote`, `agent push --remote`, etc.; never contacts a network endpoint and never
  emits credential-bearing URLs)
- Registered worktree names and paths (`worktree lock`/`unlock`/`move`/`remove`/`repair`/
  `doctor`/`umount`, plus `worktree add` target refs)
- Stash entries (`stash@{0}`, `stash@{1}`, ... in stack order, omitting file contents and
  custom message payloads)
- Contextual agent names (distinguishing supported, currently enabled, observed, importable,
  launchable, skill, and RPC agent selectors without executing external binaries)
- Captured session IDs, checkpoint IDs, and workspace IDs (scoped to the consuming command's
  worktree/repository rules; descriptions omit transcript and prompt payloads)
- Scoped automation rule names (`automation run --rule`), operation references
  (`op show`/`restore`/`undo`/`redo`/`revert` using `@{N}` and full operation IDs), and
  existing worktree layer names (`layer enable`/`disable`/`remove`/`unapply`)

Dynamic completion callbacks intercept `COMPLETE=<shell>` before startup side effects
(migrations, hooks, tracing, auto-upgrade recovery, or command preflight), honor `-C`,
`--git-dir`, `--work-tree`, `--bare`, `GIT_DIR`, and `GIT_WORK_TREE`, open SQLite and Redb
stores strictly read-only with zero persistent writes, enforce bounded deadlines (100 ms
provider / 250 ms process) and a deterministic 500-candidate cap after literal prefix
filtering, and fail closed to empty candidates with exit `0` and clean stderr when outside a
repository or when storage is unavailable, locked, or uses an unrecognized schema version.

By default, the script registers completions for the `libra` executable. Pass
`--bin-name <NAME>` (for example `--bin-name lba`) to register a binary alias instead;
`<NAME>` must be 1..=64 shell-safe ASCII characters (`A-Z`, `a-z`, `0-9`, `_`, `-`) and must
not start with `-`.

The `completions` command itself reads no repository or configuration state and works
outside a repository.

Install by redirecting the script to the location your shell loads completions
from, or `eval` it into the current shell for a one-off session.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `<shell>` | Target shell: `bash`, `zsh`, `fish`, `powershell`, or `elvish`. | `libra completions zsh` |
| `--bin-name <NAME>` | Executable name to register in the generated script (1..=64 ASCII letters/digits/`_`/`-`, not starting with `-`; defaults to `libra`). | `libra completions bash --bin-name lba` |
| `--dynamic` | Emit an opt-in dynamic completion registration script that queries local read-only repository state on tab completion instead of a static AOT script. | `libra completions bash --dynamic` |
| `--json` / `--machine` | Structured output: `{ shell, script }`. | `libra --json completions bash` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Completion script was written. |
| `129` | Unknown/missing shell argument or invalid `--bin-name` (Git-style clap usage error). |

## Examples

### Static AOT completions — POSIX shells (bash, zsh, fish, elvish)

```bash
# bash: user-local completion file
mkdir -p "$HOME/.local/share/bash-completion/completions"
libra completions bash > "$HOME/.local/share/bash-completion/completions/libra"

# bash: generate completion for the `lba` alias using --bin-name
libra completions bash --bin-name lba > "$HOME/.local/share/bash-completion/completions/lba"

# zsh: drop into a directory on $fpath
mkdir -p "$HOME/.zsh/completions"
libra completions zsh > "$HOME/.zsh/completions/_libra"
libra completions zsh --bin-name lba > "$HOME/.zsh/completions/_lba"

# fish
mkdir -p "$HOME/.config/fish/completions"
libra completions fish > "$HOME/.config/fish/completions/libra.fish"
libra completions fish --bin-name lba > "$HOME/.config/fish/completions/lba.fish"

# elvish
mkdir -p "$HOME/.config/elvish/lib"
libra completions elvish > "$HOME/.config/elvish/lib/libra.elv"
libra completions elvish --bin-name lba > "$HOME/.config/elvish/lib/lba.elv"

# Load into the current shell without installing
eval "$(libra completions bash)"

# Structured output for tooling
libra --json completions bash
```

### Opt-in dynamic completions (`--dynamic`)

```bash
# bash: opt-in dynamic registration for `libra` and `lba`
eval "$(libra completions bash --dynamic)"
eval "$(lba completions bash --dynamic --bin-name lba)"

# zsh
source <(libra completions zsh --dynamic)
source <(lba completions zsh --dynamic --bin-name lba)

# fish
libra completions fish --dynamic | source
lba completions fish --dynamic --bin-name lba | source

# elvish
eval (libra completions elvish --dynamic | slurp)
eval (lba completions elvish --dynamic --bin-name lba | slurp)
```

### Windows PowerShell

```powershell
# Save static completion script to a user-local file and dot-source it from $PROFILE
New-Item -ItemType Directory -Force -Path (Join-Path $HOME '.config\libra\completions') | Out-Null
libra completions powershell | Set-Content -Path (Join-Path $HOME '.config\libra\completions\libra.ps1') -Encoding UTF8
# Then add to $PROFILE:  . (Join-Path $HOME '.config\libra\completions\libra.ps1')

# Register the `lba` alias using --bin-name lba
libra completions powershell --bin-name lba | Set-Content -Path (Join-Path $HOME '.config\libra\completions\lba.ps1') -Encoding UTF8
# Then add to $PROFILE:  . (Join-Path $HOME '.config\libra\completions\lba.ps1')

# Opt-in dynamic completion registration in PowerShell
libra completions powershell --dynamic | Set-Content -Path (Join-Path $HOME '.config\libra\completions\libra-dynamic.ps1') -Encoding UTF8
lba completions powershell --dynamic --bin-name lba | Set-Content -Path (Join-Path $HOME '.config\libra\completions\lba-dynamic.ps1') -Encoding UTF8
# Then dot-source the desired file from $PROFILE (or Invoke-Expression in the current session)
```

> Both `install.sh` (POSIX) and `install.ps1` (Windows PowerShell) print the opt-in static installation commands after a successful install (including `--bin-name lba` when the optional `lba` alias is installed). Neither installer writes shell completion files or modifies PowerShell `$PROFILE` automatically.

## Comparison with Git

Git does not ship a `git completions` subcommand; completion scripts live in the
`contrib/completion` directory and are sourced manually. Libra exposes the
generator directly as `libra completions <shell>`, which is why this command is
classified `intentionally-different` in [`COMPATIBILITY.md`](../../COMPATIBILITY.md).
