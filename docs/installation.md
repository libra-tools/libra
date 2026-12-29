# Installing Libra

## Script installer

The recommended macOS/Linux installation is:

```bash
curl -fsSL https://download.libra.tools/install.sh | sh
```

Select the release channel with `--channel <stable|beta>` (or `LIBRA_CHANNEL`;
`--channel` wins when both are set). Windows PowerShell uses `-Channel <stable|beta>`
(or `LIBRA_CHANNEL`; `-Channel` wins) and defaults to `stable`:

```bash
# POSIX installer: signed stable (default) or signed beta
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --channel stable
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --channel beta
# Equivalent environment form: LIBRA_CHANNEL=beta
```

```powershell
# Windows PowerShell: explicit channel (scriptblock form passes parameters)
& ([scriptblock]::Create((irm https://download.libra.tools/install.ps1))) -Channel beta
# Or: $env:LIBRA_CHANNEL="beta"
```

### Release channels and storage backends

Release channel (`stable` vs `beta`) describes the **build recipe and signed release
manifest** of a binary, not the Git reference format and not an automatic migration
of existing repositories. In the current `v0.30.812` transition state:

| Channel | Release build features (`.github/workflows/release.yml`) | Compiled backends | Default for a new repo | `libra --version` line 2 |
|---|---|---|---|---|
| `stable` (default) | `--no-default-features --features storage-sqlite,gui,keyring` | SQLite only | `sqlite` (`.libra/libra.db`) | `channel: stable (default storage: sqlite)` |
| `beta` | `--no-default-features --features storage-sqlite,storage-redb,storage-queue,gui,keyring` | SQLite + Redb + queue | `redb` (`.libra/redb/git.gen-*.redb`, `.libra/storage-format.json`) | `channel: beta (default storage: redb)` |

- **Signed manifests per channel.** Both channels resolve through an Ed25519-signed
  manifest at `https://download.libra.tools/libra/releases/<channel>/manifest-v1.json`
  using the embedded public key and verify binary `sha256` and `size`.
- **`beta` never falls back to an unverified download.** On `beta`, missing manifest,
  missing Ed25519 verifier (OpenSSL + sha256 tool for `install.sh`), or signature
  mismatch aborts installation. `LIBRA_ALLOW_FALLBACK=1` is only a `stable`
  transition opt-in; it is never honored on `beta`.
- **`upgrade.channel` persistence.** Installing from `beta` also writes
  `upgrade.channel="beta"` into `{LIBRA_HOME}/upgrade/settings.json` (preserving
  the current `mode`), whereas `stable` leaves the upgrade channel unchanged.
  `libra upgrade --channel beta` or `libra upgrade --channel stable` switches update
  channels explicitly (add `--allow-downgrade` when moving to an older version).
- **Physical backend vs channel.** An existing repository always opens according to
  its own recorded authority (`storage-format.json` manifest or legacy `libra.db`),
  regardless of channel switches. `LIBRA_STORAGE_BACKEND=sqlite` or
  `LIBRA_STORAGE_BACKEND=redb` (if that backend is compiled in) selects the backend
  only for a *fresh* repository with no manifest, `libra.db`, or Redb fragments; a
  conflicting value on an existing repo fails closed (`LBR-CLI-003`) instead of
  overriding it. Switching channels or upgrading **does not** migrate a repository
  between SQLite and Redb, and SQLite has **not** been removed in this transition
  state. `vault.db` remains SQLite-backed via `libvault` on both backends.
- **Which builds default new repositories to Redb.** Only the dual-backend `beta`
  recipe (`storage-sqlite,storage-redb,storage-queue`, compiled without the
  `stable-channel` feature) and builds that explicitly enable `redb-default` make
  `redb` the default for a *new* repository. A dual-backend build compiled with
  `stable-channel` but **without** `redb-default` keeps defaulting new repositories
  to SQLite and prints `channel: stable (default storage: sqlite)`, while still
  accepting `--ref-storage-format=redb` and, once the Redb runtime unlock is active in
  that build, `LIBRA_STORAGE_BACKEND=redb` for a new repository. Compiling Redb in
  does not by itself change the default.
- **Delivered files.** Official script installs deliver `libra` (plus the optional
  `lba` symlink/shim). They do **not** deliver `libra-migrate` (its Cargo target
  requires both `storage-sqlite` and `storage-redb` and it is not built by the
  four-platform release matrix). Do not run a bare `libra-migrate --to sqlite` or
  `libra-migrate --to redb` without an explicit `--repo`, `--dry-run` preflight,
  independent backup, and an approved migration build.

Inspect the installed binary and distinguish logical ref format from backend:

```bash
libra --version               # prints exactly two lines: libra <version>, then channel: <stable|beta> (default storage: <sqlite|redb>)
# e.g. stable release: libra 0.30.812 / channel: stable (default storage: sqlite)
# e.g. beta release:   libra 0.30.812 / channel: beta (default storage: redb)
libra -V                      # prints only libra <version>
libra version --build-options # prints libra <version>, default-hash: sha1, default-ref-storage-format: files
```

A dual-backend `stable-channel` build without `redb-default` prints the same
`channel: stable (default storage: sqlite)` second line as the SQLite-only stable
release; with `redb-default` the channel name stays `stable` while the default
storage becomes `redb`. Always read the default from the binary you actually run.

`libra version --build-options` is for Git `test-lib.sh` discovery: its
`default-ref-storage-format: files` line declares the Git-compatible **logical
reference format** default, not Libra's SQLite or Redb physical storage backend.
Libra stores refs in the repository database on either engine; `init`/`clone`
`--ref-storage-format` (`files`, `reftable`, `sqlite`, `redb`) and
`rev-parse --show-ref-storage-format` concern that ref-format metadata.

### Trust model: the signed stable channel

By default both installers resolve the version through the **Ed25519-signed
stable manifest** (`https://download.libra.tools/libra/releases/stable/manifest-v1.json`):
the manifest signature is verified against a public key embedded in the
installer, and the binary download is then checked byte-for-byte against the
signed `sha256` and `size`. Any verification failure aborts the install with
nothing written — a compromised mirror cannot substitute a binary.

Three paths deliberately do **not** verify against the signed manifest, and
each is explicit:

- **`-v <version>` / `-Version`** — pinning a historic version bypasses the
  stable channel; the installer prints a warning.
- **A custom mirror** (`LIBRA_BASE_URL` / `-DownloadBaseUrl`) — same warning.
- **Transition states** — when the signed manifest does not exist yet (the
  signature chain is not enabled) or the host cannot verify signatures
  (`install.sh` needs OpenSSL ≥ 1.1.1 with Ed25519 support plus a sha256
  tool; `install.ps1` ships its own verifier), the installer stops and asks
  for explicit confirmation, or `LIBRA_ALLOW_FALLBACK=1`, before falling back
  to the unverified legacy path. It never falls back silently.

The three transition exceptions above apply to the **`stable` channel only**;
the `beta` channel always refuses unverified fallback (see
[Release channels and storage backends](#release-channels-and-storage-backends)).

The embedded public key has **no runtime override**: no flag or environment
variable can change the trust root of a released installer. Because the
installer script itself is fetched from the same CDN, its whole-file
substitution remains out of scope of this check — the out-of-band trust
anchor (published script hashes) is tracked separately in the UP-01 design
document.

The installer places `libra` in `$LIBRA_HOME/bin` (`~/.libra/bin` by default),
writes shell environment files, and creates the optional relative symlink:

```text
~/.libra/bin/lba -> libra
```

Both names execute the same binary. The relative target remains valid when the
whole Libra home directory is moved.

## Windows

```powershell
irm https://download.libra.tools/install.ps1 | iex
```

`install.ps1` installs per-user (no administrator rights), places `libra.exe`
under `%LOCALAPPDATA%\libra\bin`, adds that directory to the user `PATH`, and
writes `libra.cmd` plus the optional `lba.cmd` shorthand into the first
writable shim directory (`%LOCALAPPDATA%\Microsoft\WindowsApps`, else
`%USERPROFILE%\.local\bin`).

Windows has no symlink equivalent available to an unprivileged install, so the
alias is a `.cmd` shim rather than a symlink. The safety contract is otherwise
the same as the POSIX one:

- Every shim the installer writes carries a `@rem libra-managed-shim` marker.
  That marker is how a reinstall recognises its own shim (rewriting is
  idempotent) and how it recognises one it did not write.
- An existing `lba.cmd` WITHOUT the marker, or any existing `lba.exe`,
  `lba.bat`, or `lba.ps1`, is left untouched — `lba` is short enough to belong
  to another tool, and Windows would resolve those extensions ahead of ours.
- `-NoAlias` (or `LIBRA_NO_ALIAS=1`) skips the shorthand. To pass the
  switch, save and invoke the installer rather than piping it to `iex`:

  ```powershell
  irm https://download.libra.tools/install.ps1 -OutFile install.ps1
  .\install.ps1 -NoAlias
  ```

- Failing to write the shim warns; it does not fail the installation.

## Alias safety and idempotency

- A fresh install creates `lba` by default.
- Re-running the installer for the already-installed version repairs a missing
  alias without downloading or replacing `libra`.
- A valid `lba -> libra` or `lba -> $LIBRA_INSTALL_DIR/libra` symlink is
  accepted and refreshed to the relative form.
- A regular file, directory, or symlink to another target named `lba` is
  user-owned and is never overwritten. The installer prints a warning and
  continues.
- If the platform or filesystem cannot create symlinks, installing `libra`
  still succeeds. Use the full `libra` command after the warning.

The installer does not create a copy, hard link, shell function, or alias in a
profile. `lba` is only the optional filesystem symlink beside `libra`.

## Opting out

Use the flag for one invocation:

```bash
curl -fsSL https://download.libra.tools/install.sh | sh -s -- --no-alias
```

Or set the environment variable for automated installations:

```bash
curl -fsSL https://download.libra.tools/install.sh | LIBRA_NO_ALIAS=1 sh
```

The opt-out does not remove an existing alias; it only prevents the current
installer run from creating or refreshing one. Remove a known Libra-owned
symlink explicitly if desired:

```bash
test "$(readlink "$HOME/.libra/bin/lba" 2>/dev/null)" = libra &&
    rm "$HOME/.libra/bin/lba"
```

## Building from source vs approved binary channels

Building from source is useful on platforms without prebuilt binaries (such as
Intel macOS, `x86_64-apple-darwin`, which is not in the four-platform release matrix
of Linux amd64, Linux arm64, macOS arm64, and Windows amd64). However, a public
branch, tag, or source archive is only a **source candidate**: a visible tag or
checkout is not proof of release approval. Source builds never create an official
install marker, never enable `libra upgrade` auto-upgrade, and do not promise the
`lba` alias or companion `libra-migrate` binary.

### Source candidate vs approved source verification

Ordinary source installation of an official approved source release follows the
plan's source-candidate policy (no tag-only install instructions):

1. **Choose the approved release record.** On that version's entry on the official
   install/release page, select the channel, platform, exact version, and approved
   release record ID `RELEASE_ID` (never blindly pick the newest tag). An official
   record is bound to repository, channel, exact tag, version, full commit, platform,
   purpose, source manifest digests, and `Cargo.lock` digest, with approval
   generation, expiry, and revocation status. Candidate pushes and unsigned builds
   have no production qualification.
2. **Obtain `SOURCE_VERIFY` independently.** Use an independently verified
   `SOURCE_VERIFY` verifier binary delivered over a trusted channel independent of
   the candidate source tree. Never run a verification script from inside the
   candidate checkout to prove that checkout is approved.
3. **Verify the source tree before running Cargo.** Put the source for this install
   into an independent read-only directory `SOURCE` outside the repository and run:

   ```bash
   "$SOURCE_VERIFY" verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary
   ```

   On Windows PowerShell: `& "$SOURCE_VERIFY" verify-source --release "$RELEASE_ID" --root "$SOURCE" --purpose ordinary`.
   (For an approved standalone migration-tool install record only, use
   `--purpose migrate-tool` instead of `--purpose ordinary`; that record does not
   authorize ordinary `libra` installation.) The verifier fetches the current roster and
   revocation state, recomputes source and lockfile digests, and exits non-zero on
   rejection.
4. **Pause, revocation, and failure handling (stop immediately).** If verification
   fails, returns non-zero, is paused, expired, or revoked — or if a tag was pushed
   but has no public GO — **do not start Cargo and do not fall back to a newer tag**.
   Leave the source tree, `Cargo.lock`, and any existing installed binary unchanged.
   Keep the previously working binary on `PATH`, stop or roll back only via a
   verified procedure, and retry only after a new, currently valid approval record
   and verification receipt are obtained. If approval is revoked *after* build but
   *before* switching, do not switch to the new binary.
5. **Build and install only verified inputs in a clean root.** After verification
   succeeds, build from the fixed tree and lockfile in a clean build directory
   separate from source and Cargo config overrides: keep the verified source
   (the `SOURCE` directory from step 3) read-only at `/path/to/verified-source`, run
   Cargo from an empty scratch
   directory (never from inside the source tree — Cargo reads `.cargo/config.toml`
   and other configuration from the current directory, not from `--manifest-path`),
   point the build at the verified manifest with `--manifest-path` and `--locked`,
   and send all build output to an external `CARGO_TARGET_DIR` so nothing is written
   into the verified tree. Set a fresh, dedicated `CARGO_INSTALL_ROOT` (expected to
   be empty) and verify `bin/libra` (or `bin/libra.exe`) before switching any caller
   paths:

   ```bash
   cd /path/to/empty-scratch-dir

   # Default source features: pure SQLite default backend, channel "stable"
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --bin libra
   CARGO_TARGET_DIR=/path/to/external-target CARGO_INSTALL_ROOT="/path/to/fresh-empty-root" cargo install --path /path/to/verified-source --locked --bin libra

   # Optional: match the beta channel recipe (dual engine, default new-repo backend redb)
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --no-default-features --features storage-sqlite,storage-redb,storage-queue,gui,keyring --bin libra

   # Optional: pure Redb build (no storage-sqlite feature)
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release --no-default-features --features storage-redb,storage-queue,gui,keyring --bin libra
   ```

   Check the result with `"/path/to/fresh-empty-root/bin/libra" --version` and
   `"/path/to/fresh-empty-root/bin/libra" version --build-options`. Remember that
   `cargo install` can place binaries in Cargo's default bin directory if
   `CARGO_INSTALL_ROOT` is not set; always verify the exact absolute binary path
   you invoke.
6. **Standalone `libra-migrate` is a separate target.** If you explicitly need
   `libra-migrate` from source (and have an approved tool scope), its target requires
   both backends compiled:

   ```bash
   CARGO_TARGET_DIR=/path/to/external-target cargo build --manifest-path /path/to/verified-source/Cargo.toml --locked --release -p libra --no-default-features --features storage-sqlite,storage-redb,storage-queue --bin libra-migrate
   CARGO_TARGET_DIR=/path/to/external-target CARGO_INSTALL_ROOT="/path/to/another-fresh-root" cargo install --path /path/to/verified-source --locked --no-default-features --features storage-sqlite,storage-redb,storage-queue --bin libra-migrate
   ```

   A self-built `libra-migrate` is a source candidate tool without maintenance
   signing and does not gain special permissions; do not confuse it with approved
   maintenance/recovery artifacts.

**Current Wave 1 status of `SOURCE_VERIFY`:** The independent verifier binary and
signed source-release roster are being delivered by `SQR-472` and `DEP-SQR-04`
outside the candidate tree. Until an official `SOURCE_VERIFY` release and
`RELEASE_ID` are published for a version, treat any `git clone` or tag build as an
unapproved local candidate build only (not an officially approved source install).
For help or revocation queries, use the version's official release entry on
<https://libra.tools> and
<https://github.com/libra-tools/libra/releases>, including platform, exact version,
commit SHA, and error details.

## Related options

| Option / variable | Effect |
|-------------------|--------|
| `--channel <stable\|beta>` | Select signed release channel (default `stable`; `--channel` overrides `LIBRA_CHANNEL`) |
| `-Channel <stable\|beta>` | PowerShell equivalent of `--channel` (`-Channel` overrides `LIBRA_CHANNEL`) |
| `LIBRA_CHANNEL` | Environment release channel (`stable` or `beta`) |
| `-v`, `--version <VERSION>` | Install a specific release (pinning bypasses the default channel manifest; prints a warning) |
| `-d`, `--dir <PATH>` | Override the binary directory |
| `LIBRA_INSTALL_DIR` | Environment equivalent for the binary directory |
| `--no-modify-path` | Write env files but do not edit shell rc files |
| `--no-alias` | Do not create or refresh `lba` for this run |
| `LIBRA_NO_ALIAS=1` | Environment opt-out for `lba` |
| `LIBRA_ALLOW_FALLBACK` | Stable-only transition opt-in to unverified legacy path (`=1`); **ignored/disabled on `beta`** |

Run `sh install.sh --help` from a checkout for the complete option and
environment-variable list.
