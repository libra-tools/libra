# `libra completions`

Generate a shell completion script for the `libra` CLI. This mirrors the
ergonomics of Lore's `completions` command and the `git completion` contrib
scripts, so shells can tab-complete Libra subcommands and flags.

## Synopsis

```
libra completions [--bin-name <NAME>] <shell>
```

`<shell>` is one of `bash`, `zsh`, `fish`, `powershell`, or `elvish`.

## Description

`completions` prints a static AOT completion script for the requested shell to stdout. The
script is generated from Libra's live compiled clap command tree via the static completion
metadata boundary (`src/internal/completion/`), so every public command path, nested
subcommand, flag, visible alias, feature-gated command, compile-time fixed option value
(such as `--conflict`, `--algorithm`, `--object-format`, `--type`, `--profile`, `--state`,
and supported agent slugs), and static filesystem file/directory hint (across core working-tree,
plumbing, and Libra extension commands) matches the current build without duplicating a parser
or restricting open-ended CLI inputs. Secret and creation-name parameters do not receive
enumerated suggestions, revision and free-text arguments do not acquire path-only hints, and
static filesystem hints do not claim Git index-aware filtering or repository object discovery.
(`bash`, `zsh`, and `fish` emit static option-value tables and file/directory hints directly,
including newline-safe `compopt -o filenames` / `compopt -o plusdirs` in bash, `_files` /
`_files -/` in zsh, and `-r -F` / `__fish_complete_directories` in fish; `powershell` and
`elvish` AOT scripts from `clap_complete` emit subcommands and flags.)

By default, the script registers completions for the `libra` executable. Pass
`--bin-name <NAME>` (for example `--bin-name lba`) to register a binary alias instead;
`<NAME>` must be 1..=64 shell-safe ASCII characters (`A-Z`, `a-z`, `0-9`, `_`, `-`) and must
not start with `-`.

The command reads no repository or configuration state and works outside a repository.

Install by redirecting the script to the location your shell loads completions
from, or `eval` it into the current shell for a one-off session.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `<shell>` | Target shell: `bash`, `zsh`, `fish`, `powershell`, or `elvish`. | `libra completions zsh` |
| `--bin-name <NAME>` | Executable name to register in the generated script (1..=64 ASCII letters/digits/`_`/`-`, not starting with `-`; defaults to `libra`). | `libra completions bash --bin-name lba` |
| `--json` / `--machine` | Structured output: `{ shell, script }`. | `libra --json completions bash` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Completion script was written. |
| `129` | Unknown/missing shell argument or invalid `--bin-name` (Git-style clap usage error). |

## Examples

### POSIX shells (bash, zsh, fish, elvish)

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

### Windows PowerShell

```powershell
# Save static completion script to a user-local file and dot-source it from $PROFILE
New-Item -ItemType Directory -Force -Path (Join-Path $HOME '.config\libra\completions') | Out-Null
libra completions powershell | Set-Content -Path (Join-Path $HOME '.config\libra\completions\libra.ps1') -Encoding UTF8
# Then add to $PROFILE:  . (Join-Path $HOME '.config\libra\completions\libra.ps1')

# Register the `lba` alias using --bin-name lba
libra completions powershell --bin-name lba | Set-Content -Path (Join-Path $HOME '.config\libra\completions\lba.ps1') -Encoding UTF8
# Then add to $PROFILE:  . (Join-Path $HOME '.config\libra\completions\lba.ps1')
```

> Both `install.sh` (POSIX) and `install.ps1` (Windows PowerShell) print these opt-in static installation commands after a successful install (including `--bin-name lba` when the optional `lba` alias is installed). Neither installer writes shell completion files or modifies PowerShell `$PROFILE` automatically.

## Comparison with Git

Git does not ship a `git completions` subcommand; completion scripts live in the
`contrib/completion` directory and are sourced manually. Libra exposes the
generator directly as `libra completions <shell>`, which is why this command is
classified `intentionally-different` in [`COMPATIBILITY.md`](../../COMPATIBILITY.md).
