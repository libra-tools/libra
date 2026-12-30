# Auto-Upgrade

Libra can keep an official script install up to date automatically. This is
**opt-in and off by default**, and it is designed to be safe: every upgrade is
cryptographically verified, anti-rollback protected, crash-safe, and isolated
so it can never break or change the outcome of your normal commands.

> **Status.** Releases since `v0.22.1` carry the production signing trust
> root (releases up to `v0.22.0` remain inert without it), and auto-upgrade
> installs nothing until a valid, signed manifest is published for the
> configured release channel (`stable` by default, or `beta` when configured);
> a missing or invalid manifest fails closed. The persisted monotonic
> key-generation floor described below ships with the A1-01 release
> (`0.22.6` on the merged baseline) — clients released before it enforce
> only the manifest and compiled floors.
> The install scripts (`install.sh` / `install.ps1`) verify the SAME
> Ed25519-signed release manifest before downloading anything: `stable` by
> default, or `beta` via `--channel beta` / `LIBRA_CHANNEL=beta` (Unix) and
> `-Channel beta` / `$env:LIBRA_CHANNEL="beta"` (Windows). On `beta`, any
> missing manifest (404), unavailable verifier, malformed envelope, or bad
> signature fails closed unconditionally even when `LIBRA_ALLOW_FALLBACK=1` is
> set, and a successful `beta` install records `"channel": "beta"` in both the
> install marker and `{LIBRA_HOME}/upgrade/settings.json` (preserving any
> existing `upgrade.mode`, defaulting to `"off"`). See `docs/installation.md`
> for the bootstrap trust model.

## Enabling it

```bash
# Only for official script installs. One of: auto | manual | off.
libra config set --global upgrade.mode auto
libra config get --global upgrade.mode        # -> auto
libra config unset --global upgrade.mode      # resets to off, keeps the file

# Release channel: stable (default, SQLite) or beta (Redb + SQLite).
libra config set --global upgrade.channel beta
libra config get --global upgrade.channel     # -> beta
libra config unset --global upgrade.channel   # reverts to stable, preserves upgrade.mode
```

`upgrade.mode` and `upgrade.channel` share the **reserved config namespace**:
both are stored in `{LIBRA_HOME}/upgrade/settings.json` (default
`~/.libra/upgrade/settings.json`), never in the SQLite/Redb config databases.
Only single-value `set`/`get`/`unset` with `--global` are accepted; every other
spelling (local/system scope, multivalue, type conversion, sections) fails
closed. See
[`docs/commands/config.md`](commands/config.md#reserved-upgrade-namespace).

## Release channels (`stable` vs `beta`)

- **`stable` (default)**: SQLite storage backend, signed via
  `https://download.libra.tools/libra/releases/stable/manifest-v1.json`.
- **`beta`**: Redb default storage backend (dual-backend build that also reads
  SQLite repositories), signed via
  `https://download.libra.tools/libra/releases/beta/manifest-v1.json`.

Both channels use the exact same Ed25519 trust root, strict HTTPS transport,
size/sha256 enforcement, and channel-bound manifest verification
(`payload.channel` must match the requested channel; cross-channel manifests
fail closed). Anti-rollback state preserves global `generation_floor` and
`trusted_time_floor` across switches while isolating per-channel `max_seen`,
`control_revision`, and artifact identity slots.

Background auto-upgrade (`upgrade.mode=auto`) strictly tracks the single
configured `upgrade.channel` and requires `manifest.version > installed` — it
never switches channels silently and never downgrades.

## What `auto` does

When `upgrade.mode=auto` on an official install, each normal command also
schedules the check in a detached background worker (`libra __upgrade-background`)
after a network-free throttle decision, so the command itself is never delayed:

1. **Throttles.** A successful online check sets a ~15-minute cross-process
   cooldown (plus small jitter), so at most one network check happens per
   cooldown window; failures back off up to one hour.
2. **Fetches and verifies** the signed release manifest for your configured
   `upgrade.channel` from `https://download.libra.tools`. The manifest is
   Ed25519-signed against a trust table compiled into your binary; the HTTPS
   transport pins the host, refuses redirects and plain HTTP, binds
   `payload.channel` to the expected channel, and bounds the response size.
3. **Decides.** It installs only a strictly newer, non-revoked, non-paused
   release for your exact platform, and only if anti-rollback state allows it
   (a lower version or replayed control revision is refused).
4. **Downloads and self-checks** the candidate binary (size- and
   sha256-verified) and runs it through a side-effect-free self-check before
   trusting it.
5. **Installs atomically** under an advisory lock through a crash-safe
   transaction: the previous binary is backed up, the new one is put in place,
   a post-install self-check runs, and only then is the install committed. If
   the self-check fails, the previous version is restored automatically.

The whole check runs in the detached background worker with no terminal
output, so it never delays the command and never prints an advisory. Every
failure is silent: an offline or unreachable host, or access that exceeds the
worker's bounded budget, is skipped (and a failure backoff stops it from
retrying on every command). When an upgrade succeeds, the new binary is
installed silently and takes effect on the next command — confirm the current
version with `libra --version` or `libra upgrade --check`.

## Platform support (first phase)

| Platform | Auto-upgrade |
| --- | --- |
| Linux x86_64 | Supported |
| Linux aarch64 | Supported |
| macOS aarch64 | Supported |
| Windows x86_64 | Supported (signed artifact, handle-relative atomic replacement, rollback on probe failure) |
| macOS x86_64 | Not in the release matrix; no auto-upgrade |

## What is *not* auto-upgraded

Only installs performed by the official signed script installer are eligible.
Homebrew, from-source builds, manual copies, and third-party package managers
are never marked official and never auto-upgrade — an official-install marker
is written only after a verified signed-manifest install, and it must match the
actual binary's platform, size, and sha256 (its version field is
informational; version and digest come out of the same verified signed
manifest row, which is what binds them). A
binary hashing itself, or a marker copied next to a different binary, never
qualifies.

## Recovery and safety

- A crashed upgrade is detected and resolved before your next command runs:
  it is either completed, or rolled back to the previous working version.
- Anti-rollback state (`{INSTALL_DIR}/.libra-upgrade-state.json`) prevents
  downgrade and replay. It also records the highest accepted manifest
  `min_key_generation`: later manifests may not lower it, and a signature is
  accepted only when its key generation meets the maximum of the manifest,
  compiled, and persisted floors. If the state is ever corrupt, Libra refuses
  to upgrade rather than silently discarding that protection.
- If an installed version is later revoked, Libra keeps running it (it does not
  auto-downgrade) but surfaces a high-priority warning pointing at the fixed
  release.

## Upgrading on demand and switching channels: `libra upgrade`

The explicit counterpart to the background check — and the consumer of
`upgrade.mode=manual` — is the [`libra upgrade`](commands/upgrade.md)
command:

```bash
libra upgrade                                    # check configured channel, show current vs target, ask before installing
libra upgrade --check                            # only report whether an update or channel switch is available
libra upgrade --yes                              # install without the prompt (scripts / CI)
libra upgrade --channel beta                     # switch from stable to beta (same or newer version)
libra upgrade --channel stable                   # switch from beta back to stable (warns about Redb migration)
libra upgrade --channel stable --allow-downgrade # explicitly allow a version downgrade when switching channels
```

It runs exactly the same verified pipeline as `auto` (signed channel-bound
manifest, anti-rollback floors, sha256/size-enforced download, locked install
transaction with self-check and rollback), but on your explicit request and
regardless of the auto check's cooldown. `upgrade.mode` does not gate it:
even with `off`, an explicit `libra upgrade` works — the mode only controls
the background behaviour.

When switching channels with `--channel <stable|beta>`:
- Same-version or newer targets (`manifest.version >= installed`) are offered
  for installation; an older target version is refused by default
  (`LBR-CONFLICT-002`) unless `--allow-downgrade` is also supplied (passing
  `--allow-downgrade` without an explicit cross-channel `--channel` fails
  closed with `LBR-CLI-002` / exit 129). Interactive downgrade confirmation
  prominently warns about the version drop and defaults to **No** (`[y/N]`).
- `settings.json` (`upgrade.channel`) is updated atomically **only after** the
  binary swap and post-install probe succeed (preserving `upgrade.mode`). Any
  download, verification, or probe failure leaves `settings.json` untouched.
- Switching from `beta` back to `stable` prints an explicit warning that
  existing Redb repositories must be migrated with `libra-migrate --to sqlite`
  because SQLite-only `stable` binaries do not open Redb repositories directly.

Since v0.22.10 the install script writes the official-install marker itself
on every verified install, so a fresh signed install is immediately
upgrade-manageable. Older installs may lack this marker.

## Read-only recovery

For manual `libra upgrade`, a missing or invalid official marker, a build without a release trust root,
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

## Turning it off

```bash
libra config set --global upgrade.mode off
```
