# Repository hooks

Libra runs repository-local lifecycle hooks using sandboxed directory precedence:
`core.hooksPath` -> `.libra/hooks` -> `.git/hooks` (Wave AC `CSN-06`). These
are separate from the hidden `libra hooks` command used by external AI-agent
integrations. `core.hooksPath` supports repo-relative, absolute, and `~/` paths;
setting an empty `core.hooksPath=""` disables repository hooks without falling
back to `.libra/hooks` or `.git/hooks`. The `hooks.gitCompatibility` config key
remains an inert ordinary config key.

## Discovery and trust boundary

For each lifecycle name, Libra looks for the extensionless filename first,
then `<name>.sh` on Unix. On Windows the fallback order is `<name>.ps1`,
`<name>.exe`, `<name>.cmd`, and `<name>.bat`; extensionless Windows scripts with
a `#!` shebang are dispatched through the resolved interpreter, including Git
for Windows `sh.exe` or `bash.exe` when present on `PATH` or in the standard Git
install locations. Only one file runs. A present but unsafe higher-priority
candidate fails closed instead of falling through. The hooks directory and hook
file must be real paths, not symbolic links; the file must be regular and, on
Unix, executable. The exact inert `pre-commit` templates installed by
`libra init` are treated as examples rather than executable policy. A hook file
larger than 16 MiB is rejected before it is copied or executed.

Hooks are arbitrary code, so Libra copies the selected file into a private,
read-only execution location and launches it with structured arguments inside
the required repository sandbox. On Unix and macOS, the sandbox restricts
writes to the current worktree and denies network access; `.git`, `.libra`,
`.codex`, and `.agents` are protected, and only `prepare-commit-msg` and
`commit-msg` receive write access to the staged message file passed as `$1`
(published atomically back to `.libra/COMMIT_EDITMSG` or `.libra/MERGE_MSG`).
On Windows, the sandbox is a native restricted-token + kill-on-close JobObject
backend: it strips administrative privileges, runs non-elevated with a clean
environment, and tears down the process tree on exit or timeout, but it does
not enforce kernel filesystem or network namespace isolation (AppContainer/WFP
would be required), so hook code retains the filesystem and network reach of
the restricted user token. Runtime is limited to 15 minutes and captured output
to 1 MiB. If the required sandbox backend or its interpreter is unavailable, a
customized hook fails closed rather than running unsandboxed.

Hook processes do not inherit arbitrary caller environment variables. Libra
clears the environment, then passes only present `PATH`, home/profile, locale,
terminal/timezone, `GIT_EDITOR`, and Windows process-location variables, plus
the hook variables below and command-private temp variables. API tokens, cloud
credentials, agent sockets, and other caller-specific variables are not
forwarded to repository-controlled code.

On Windows, `.ps1` hooks run through PowerShell (`-NoProfile -NonInteractive
-ExecutionPolicy Bypass -File`), `.cmd` and `.bat` hooks through `cmd.exe
/V:OFF /S /C`, `.exe` hooks directly, and shebang scripts through the resolved
interpreter. Verbatim `\\?\` path prefixes are stripped before paths are handed to
`powershell` or `cmd.exe`. Libra skips its exact shipped no-op PowerShell
template; any customized Windows repository hook runs in the restricted-token +
JobObject sandbox and fails closed if the interpreter or sandbox setup fails.
Because this backend does not isolate the filesystem or network at the kernel
level, only run trusted repository hooks on Windows. Use an escape valve below
only after reviewing the policy impact.

Each hook receives `LIBRA_HOOK_NAME`, `LIBRA_DIR` (the worktree-private
metadata directory), `LIBRA_COMMON_DIR` (shared repository metadata),
`LIBRA_HOOK_SOURCE` (the original selected file), `LIBRA_WORK_TREE`,
`GIT_DIR`, and `GIT_WORK_TREE` (Wave AH `CSR2-09` / `#718`, exported alongside
their `LIBRA_*` counterparts for Git-compatible hook scripts such as
`post-checkout`).

## Lifecycle

| Hook | Timing and arguments | Failure behavior |
|------|----------------------|------------------|
| `pre-commit` | Before commit message handling; no arguments. | Blocks the commit. |
| `prepare-commit-msg` | Before the editor for `commit`, or before the merge editor on `MERGE_MSG` (and after `pre-merge-commit` for automatic merge commits); `<message-file> [source [commit]]`. Sources are `message`, `template`, `merge`, or `commit`. It may edit `$1` atomically. | Blocks the commit. |
| `commit-msg` | After editing/trailers, or after merge-message preparation; `<message-file>`. It may edit the message file. | Blocks the commit. |
| `post-commit` | After a successful `commit` or automatic merge commit; no arguments. On amend it runs before `post-rewrite`. | Advisory: warns but does not roll back. |
| `post-checkout` | After a state-changing checkout or switch; `<old-oid> <new-oid> <branch-flag>`, where the flag is `1` for branch/detached checkout and `0` for path restoration. Already-on/show-current operations do not run it. | Advisory. |
| `pre-rebase` | Before a new rebase, including `pull --rebase`, mutates local history; `<upstream> [branch]`. | Blocks the rebase. |
| `pre-merge-commit` | Immediately before an automatic merge commit, including `merge --continue`; no arguments. It does not run for fast-forward, squash, or a pending `--no-commit` result. | Blocks the merge commit. |
| `post-merge` | After a completed merge; `<squash-flag>`, where `1` means squash and `0` means a normal merge/fast-forward. It does not run for already-up-to-date or conflicted outcomes. | Advisory. |
| `post-rewrite` | After amend or completed rebase; argument `amend` or `rebase`, with `<old-oid> <new-oid>` lines on stdin. | Advisory. |

A blocking hook's launch failure, timeout, or non-zero exit aborts before the
associated ref/history mutation. Post-operation hooks observe an already
completed mutation, so their failures are warnings and never claim rollback.
Hook stdout/stderr is replayed in human mode; quiet, `--json`, and `--machine`
suppress it to preserve their output contract. With `--exit-code-on-warning`, an
advisory failure returns exit 9 even though the documented mutation remains
complete.

## Escape valves

- `libra commit --no-verify` aligns with Git: it skips `pre-commit` and
  `commit-msg` while still running `prepare-commit-msg`; `--disable-pre` skips
  only `pre-commit`.
- `libra merge --no-verify` skips `pre-merge-commit` and `commit-msg` while
  still running `prepare-commit-msg` (and `post-commit` / `post-merge`).
- `LIBRA_NO_HOOKS=1` skips all repository hooks across every command (including
  `prepare-commit-msg`, `post-*`, checkout, switch, rebase, and pull). The
  values `true`, `yes`, and `on` are also accepted.

These controls bypass repository policy. Prefer fixing the hook or sandbox
configuration when possible.

## Examples

```sh
cat >.libra/hooks/pre-commit <<'EOF'
#!/bin/sh
cargo test --quiet
EOF
chmod +x .libra/hooks/pre-commit

# Review the impact before bypassing repository policy.
LIBRA_NO_HOOKS=1 libra rebase main
```

## Wave AF Notes (`CSN-09`)

- `commit-msg` hook resolution (`core.hooksPath` -> `.libra/hooks` -> `.git/hooks`) supports atomic message rewrites and `--no-verify`, gracefully skipping unreadable global config while failing closed on corrupt local config across both SQLite and Redb backends.
