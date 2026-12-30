# `libra upgrade`

Check the Ed25519-signed release channel (`stable` or `beta`) for a newer
version of Libra (or an explicit channel switch) and, after interactive
confirmation, replace the installed binary with it. This is the explicit half
of the auto-upgrade subsystem (see [auto-upgrade](../auto-upgrade.md)) and the
consumer of `upgrade.mode=manual`: users who turned automatic upgrades off can
still pull new releases or switch channels on demand, through exactly the same
verified pipeline. This is a Libra-only extension — Git has no equivalent.

## Synopsis

```
libra upgrade [--check | -y|--yes] [--channel <stable|beta>] [--allow-downgrade]
```

## Description

`libra upgrade` runs the fully verified upgrade pipeline on demand:

1. Resolves the target release channel: `--channel <stable|beta>` if supplied,
   otherwise `upgrade.channel` from `{LIBRA_HOME}/upgrade/settings.json`
   (default: `stable`).
2. Fetches `<channel>/manifest-v1.json` (`stable/manifest-v1.json` or
   `beta/manifest-v1.json`) from the pinned release origin (HTTPS-only, no
   redirects, ≤ 1 MiB).
3. Verifies the Ed25519 signature against the compiled production trust root,
   binds `payload.channel` strictly to the requested channel (rejecting
   cross-channel manifest replay), and checks every anti-rollback floor (global
   key generation and trusted time, plus per-channel `max_seen`,
   `control_revision`, and artifact identity) persisted next to the installed
   binary.
4. Compares the signed version and channel against the running binary:
   - Same channel: requires a strictly newer version (`manifest.version > installed`).
   - Cross-channel switch (`--channel <other>`): allows same-version or newer
     targets (`manifest.version >= installed`); a lower version is refused by
     default (`LBR-CONFLICT-002`) unless `--allow-downgrade` is also passed.
5. Displays current/target versions and channel (`channel: stable` or
   `channel: stable -> beta`), download size, and asks for confirmation:
   - Normal upgrades and non-downgrade switches prompt with `[Y/n]` (default
     **Yes** — a bare Enter accepts).
   - Cross-channel downgrades (`--allow-downgrade` with `target < installed`)
     display a prominent `VERSION DOWNGRADE` warning and prompt with `[y/N]`
     (default **No** — requires explicit `y`/`yes`, or `-y`/`--yes`).
   - Switching from `beta` (Redb) back to `stable` (SQLite) displays an
     explicit warning in `--check`, the confirmation prompt, and the completion
     output that existing Redb repositories must be migrated via
     `libra-migrate --to sqlite`.
6. On confirmation, downloads the artifact (sha256 and size enforced during
   streaming, ≤ 256 MiB), stages it next to the installed binary, runs a
   pre-install self-check, and commits an atomic install transaction with a
   post-install probe — a failing probe rolls back to the previous binary
   automatically.
7. Only after the atomic swap and post-install probe succeed, updates
   `upgrade.channel` in `{LIBRA_HOME}/upgrade/settings.json` (preserving
   `upgrade.mode`) and stamps `channel` in the official install marker. Any
   earlier failure or rollback leaves `settings.json` unchanged.

The new binary takes effect on the next `libra` command.

The earlier `v0.31.0` tag has downloadable Linux and macOS arm64 binaries,
but it predates fixes included in v0.30.85 and never entered the stable
channel. Since 0.31.0 sorts higher, `libra upgrade` will not install v0.30.85
over it. Follow the read-only guidance below for a version change.

Starting with Libra 0.30.67, the first repository command run by the new binary
records a forward-only worktree-layout capability marker, even if the repository
has no additional worktrees. Libra 0.30.66 and older then refuse **all** commands
in that repository at database open. Use a build with 2026101902 capability support to access repositories opened
by it: published binaries start at v0.30.67 on Linux and v0.30.68 on
macOS/Windows. Reinstalling an older binary does not undo the marker. The
marker alone does not guarantee that every intermediate build understands
worktree registry schema 4. Any registry mutation by v0.30.85 writes schema 4,
even without named entries. After such a mutation, use v0.30.85 or a
subsequent release with its registry and identity-safety fixes for worktree commands; the earlier
v0.31.0 tag parses schema 4 but predates those fixes and should not mutate
these worktrees.
The public `worktree add` positional argument is now a NAME. Scripts that used
to pass a destination path must use `worktree add NAME --path PATH`; the same
`--path` selector applies to path-based worktree management. For `worktree move`,
select the source with `--from-path` and pass the destination with `--path`.
Existing worktree directories are not moved.
`worktree move` also requires a destination on the same filesystem: a
cross-filesystem request keeps the source and registration unchanged instead
of attempting a potentially lossy copy. Create a separate worktree on the
other filesystem and transfer changes explicitly when needed.

The command manages the **installed binary next to the running executable**;
it never reads or writes repository state and works outside a repository.
Declining an offered upgrade still persists the
verified manifest's monotone floors, so control decisions (key rotations,
revocations) are never forgotten.

## Read-only recovery

A missing or invalid official marker, a build without a release trust root,
or an unsupported platform prevents self-upgrade before any network request.
`--check` reports `not_official_install` or `unsupported_platform` (exit 0).
An install request fails with `LBR-UNSUPPORTED-001` (exit 128).

Keep the current binary, its installation directory, all configuration stores,
state files and repositories unchanged. Confirm the original installation source,
then ask a trusted Libra support channel for a separately approved version change
or recovery. No install command is published for this state.

If `{LIBRA_HOME}/upgrade/settings.json` is unreadable or corrupt
(`LBR-UPGRADE-001`), keep the file and current installation unchanged. Confirm
the original installation and settings sources, then ask a trusted Libra support
channel for a separately approved recovery. No install command is published for
this error. Do not rewrite, regenerate, or delete the file to clear it.

If the binary was installed but the channel could not be recorded
(`LBR-IO-002`), preserve the installed binary and current settings file.
Confirm both sources and seek separately approved recovery through the same
trusted support channel.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--check` | Only report whether a newer signed version or channel switch is available; never install. Exits 0 in every informational state. | `libra upgrade --check` |
| `-y`, `--yes` | Install a newer version or channel switch without the confirmation prompt (for scripts and non-interactive shells). Conflicts with `--check`. | `libra upgrade --yes` |
| `--channel <stable\|beta>` | Select the target release channel (case-insensitive exact `stable` or `beta`). Defaults to configured `upgrade.channel` in `settings.json` (default: `stable`). | `libra upgrade --channel beta` |
| `--allow-downgrade` | Allow installing an older version when explicitly switching to another channel via `--channel`. Fails closed with `LBR-CLI-002` (exit 129) if `--channel` is omitted or matches the currently installed channel; still enforces target-channel anti-rollback and global floors. | `libra upgrade --channel stable --allow-downgrade` |

With the global `--json` flag the command emits the standard machine
envelope; the payload lives under `data`:

```json
{
  "ok": true,
  "command": "upgrade",
  "data": {
    "status": "available",
    "installed": "0.30.740",
    "latest": "0.30.740",
    "channel": "beta",
    "current_channel": "stable",
    "target_channel": "beta"
  }
}
```

`data.status` is one of `up_to_date`, `available`, `installed`, `declined`,
`paused`, `latest_revoked`, `not_official_install`, `unsupported_platform`.
`data.channel`, `data.current_channel`, and `data.target_channel` report the
active/target channel and the currently installed channel; switching from
`beta` to `stable` also includes `data.migration_warning` pointing to
`libra-migrate --to sqlite` on `available` and `installed` responses. Machine
modes (`--json`/`--machine`) and `--quiet` never prompt: an available upgrade
without `--yes` or `--check` is refused with the exact flags to use, so stdout
always stays a clean machine document.

## Behaviour in edge states

- **Cross-channel downgrade gate**: switching channels when the target channel
  offers a version older than the running binary fails closed
  (`LBR-CONFLICT-002`) by default and leaves `settings.json` untouched. Passing
  `--channel <other> --allow-downgrade` permits the switch after a prominent
  version-downgrade confirmation (`[y/N]`, default No, or `-y`/`--yes`), while
  continuing to enforce the target channel's own anti-rollback slot and global
  security floors. Passing `--allow-downgrade` without `--channel` or with the
  same channel is rejected as a usage error (`LBR-CLI-002`, exit 129).
- **Switching `beta` → `stable` (Redb → SQLite)**: `stable` builds compile
  SQLite only and cannot open Redb repositories directly. Libra warns in
  `--check`, confirmation, and completion output to migrate existing Redb
  repositories with `libra-migrate --to sqlite`.
- **Re-verification after confirmation**: the prompt can stay open for any
  amount of time, so after you confirm, the manifest is fetched and verified
  AGAIN before anything is downloaded. A pause, a revocation, or a different
  version published while you were deciding wins — the command installs
  nothing and exits non-zero (`LBR-CONFLICT-002`) with what changed and a
  hint to re-run, so a scripted `--yes` can never sail on as if it
  upgraded.
- **Durable floors at check time**: the moment a manifest is accepted (offer
  or skip), its anti-rollback floors are persisted; a floor-persist failure
  is an error, never silently ignored. Declining an offer needs no extra
  bookkeeping — the floors are already on disk.
- **Bounded network**: each manifest fetch has a 30-second wall-clock
  budget (the local signature/policy decision after it is effectively
  instant) and the artifact download a 300-second one; a stalled or
  trickling server times out instead of hanging the terminal.

- **Publisher pause** (`paused=true` in the signed manifest): reported as an
  emergency stop; nothing is installed.
- **Revoked latest**: if the newest published version revokes itself, the
  command stays on the current version and says so.
- **Non-interactive stdin without `--yes`**: refused with a clear error and
  the exact flags to use — the default-Yes answer only applies to an
  interactive Enter on a terminal, never to unreadable or piped stdin, so an
  unattended run can never install by accident.
- **Concurrent upgrade**: if another Libra process holds the upgrade lock or
  made progress first, the command reports that nothing was applied and asks
  you to re-run.
- **Failed self-check**: the previous binary is restored automatically,
  `settings.json` keeps the original channel, and the command exits non-zero.

## Examples

```sh
# Interactive: check configured channel, show versions/channel, ask, install
libra upgrade

# Only report availability (never installs)
libra upgrade --check

# Non-interactive install (CI, scripts)
libra upgrade --yes

# Switch from stable (SQLite) to the signed beta (Redb) channel
libra upgrade --channel beta

# Switch back from beta to stable (prompts with `libra-migrate --to sqlite` guidance)
libra upgrade --channel stable

# Explicitly allow a version downgrade when switching channels
libra upgrade --channel stable --allow-downgrade

# Machine-readable status (includes channel/current_channel/target_channel)
libra --json upgrade --check
```

## Related

- [auto-upgrade](../auto-upgrade.md) — the automatic background check
  (`upgrade.mode=auto`), dual release channels (`upgrade.channel`), the trust
  model, and the signed-manifest contract.
- `libra config set --global upgrade.mode <auto|manual|off>` — pick between
  automatic upgrades, manual-only (`libra upgrade`), or fully off.
- `libra config set --global upgrade.channel <stable|beta>` — persist the
  default release channel tracked by background and manual upgrades.
