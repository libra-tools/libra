# `libra var`

Print Libra's logical variables (`GIT_COMMITTER_IDENT`, `GIT_AUTHOR_IDENT`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`, `GIT_PAGER`, `GIT_DEFAULT_BRANCH`, `GIT_SHELL_PATH`, `GIT_ATTR_SYSTEM`, `GIT_ATTR_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL`).

## Synopsis

```bash
libra var <NAME>
libra var -l
libra var --json <NAME>
```

## Description

`libra var` is a small Git-compatible plumbing command that prints the identity
Libra would put in a commit signature, in Git's ident form:

```text
Name <email> <unix-timestamp> <±hhmm>
```

The identity comes from `user.name` and `user.email` (local config first, then
global), and the timestamp/timezone come from the current local time, so the
`TZ` environment variable determines the printed offset.

`GIT_AUTHOR_IDENT` resolves exactly what `libra commit` would write as the
author: the name follows `GIT_AUTHOR_NAME` > `GIT_COMMITTER_NAME` >
`LIBRA_COMMITTER_NAME` > `user.name`, the email follows `GIT_AUTHOR_EMAIL` >
`GIT_COMMITTER_EMAIL` > `EMAIL` > `LIBRA_COMMITTER_EMAIL` > `user.email`, and
`GIT_AUTHOR_DATE` is honored (an invalid value is `LBR-CLI-002`). With
`user.useConfigOnly` set, the identity environment variables are ignored while
the date still applies. Only the author-side date is validated, so a broken
`GIT_COMMITTER_DATE` does not affect this variable.

`GIT_COMMITTER_IDENT` mirrors the committer side: name `GIT_COMMITTER_NAME` >
`GIT_AUTHOR_NAME` > `LIBRA_COMMITTER_NAME` > `user.name`, email
`GIT_COMMITTER_EMAIL` > `GIT_AUTHOR_EMAIL` > `EMAIL` > `LIBRA_COMMITTER_EMAIL` >
`user.email`, with `GIT_COMMITTER_DATE` honored and validated. Only the
committer-side date is checked, so a broken `GIT_AUTHOR_DATE` does not affect it.

Both variables therefore report exactly what `libra commit` would write; the
cross-role fallbacks and the "environment before config" order are Libra's
documented, intentional differences from Git.

`-l` lists every resolvable variable as `NAME=value` lines in Git's order (`GIT_COMMITTER_IDENT`, `GIT_AUTHOR_IDENT`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`, `GIT_PAGER`, `GIT_DEFAULT_BRANCH`, `GIT_SHELL_PATH`, `GIT_ATTR_SYSTEM`, `GIT_ATTR_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL`), skipping variables that cannot be resolved, followed by cascaded configuration `<key>=<value>` entries (matching Git's `var -l`). Unknown names, a missing name, and extra arguments print `usage: git var (-l | <variable>)` (`LBR-CLI-002`); a missing identity is `LBR-AUTH-001`; the command needs a repository (`LBR-REPO-001` outside one, an intentional difference from Git).

`GIT_EDITOR` reports the editor `libra commit` would launch: `GIT_EDITOR` >
`core.editor` > `VISUAL` > `EDITOR`. With none of them set, Unix follows Git's
terminal fallback (a usable `TERM` — set and not `dumb` — prints `vi`; otherwise
the command exits 1 with no stdout), while Windows does not require `TERM` and
probes `vi`, then `vim`, falling back to `notepad.exe`.
`GIT_SEQUENCE_EDITOR` reports the `rebase -i` chain first
(`GIT_SEQUENCE_EDITOR` > `sequence.editor`, then the `GIT_EDITOR` resolution) and
uses the same platform fallback.

`GIT_PAGER` and Libra's shared pager follow Git's precedence: `LIBRA_PAGER=never`
(forces `cat`) > `GIT_PAGER` > cascaded `core.pager` (honoring `-c`) > `PAGER` >
`less`. Explicitly empty values or `cat` resolve to `cat`, and spawning a pager
sets default `LESS=FRX` and `LV=-c` when unset. `GIT_DEFAULT_BRANCH` reports
`init.defaultBranch` when set and `main` otherwise. `GIT_SHELL_PATH` reports the
POSIX shell path (`/bin/sh` on Unix). `GIT_ATTR_GLOBAL` reports the expanded
`core.attributesFile` or the XDG/HOME default (`<XDG_CONFIG_HOME or ~/.config>/git/attributes`),
and `GIT_ATTR_SYSTEM` is always unavailable (exit 1, empty stdout) because Libra
has no system attributes file. `GIT_CONFIG_SYSTEM` reports the system config
path (respecting `GIT_CONFIG_NOSYSTEM`, which exits 1 silently when truthy) and
`GIT_CONFIG_GLOBAL` reports the global config path.

## Options

| Option | Description |
|--------|-------------|
| `-l`, `--list` | List every resolvable logical variable and cascaded config entry as `NAME=value` |
| `--json` | Global flag: emit a `{"command":"var","data":…,"ok":true}` envelope |
| `<NAME>` | Logical variable name (e.g. `GIT_COMMITTER_IDENT`, `GIT_AUTHOR_IDENT`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR`, `GIT_PAGER`, `GIT_DEFAULT_BRANCH`, `GIT_SHELL_PATH`, `GIT_ATTR_GLOBAL`, `GIT_CONFIG_SYSTEM`, `GIT_CONFIG_GLOBAL`) |

## Examples

```bash
libra var GIT_COMMITTER_IDENT
# C O Mitter <c@d> 1795494061 +0800

libra var -l
# GIT_COMMITTER_IDENT=C O Mitter <c@d> 1795494061 +0800
# GIT_AUTHOR_IDENT=C O Mitter <c@d> 1795494061 +0800

libra --json var GIT_AUTHOR_IDENT
# {"command":"var","data":{"name":"GIT_AUTHOR_IDENT","value":"C O Mitter <c@d> 1795494061 +0800"},"ok":true}
```
