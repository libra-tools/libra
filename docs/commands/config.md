# `libra config`

`libra config` manages repository-local and user-global configuration stored in SQLite-backed
`config_kv`, including vault-backed secrets and key management.

**Alias:** `cfg`

## Synopsis

```
libra config <subcommand> [options]
libra config set [--global | --system | --worktree] [--add | --append] [--all] [--value <pattern>] [--fixed-value] [--encrypt] [--plaintext] [--stdin] <key> [<value>]
libra config get [--global | --system | --worktree] [--all] [--reveal] [--regexp] [--value <pattern>] [--fixed-value] [--show-origin] [--show-scope] [-d <default>] <key>
libra config list [--global | --system | --worktree] [--name-only] [--show-origin] [--show-scope] [--vault] [--ssh-keys] [--gpg-keys]
libra config unset [--global | --system | --worktree] [--all] [--value <pattern>] [--fixed-value] <key>
libra config rename-section [--global | --system | --worktree] <old> <new>
libra config remove-section [--global | --system | --worktree] <name>
libra config import [--global]
libra config path [--global | --system | --worktree]
libra config doctor --global-schema
libra config generate-ssh-key --remote <name>
libra config generate-gpg-key [--name <name>] [--email <email>] [--usage <usage>]
libra config import-gpg-key [--list] [--key <fpr>] [--file <path>] [--passphrase-file <path>] [--replace]
libra config export-gpg-key [--fingerprint] [--out <path>]
libra config remove-gpg-key [--force]
```

Git-compatible flag style is also supported (hidden from help):

```
libra config [--get | --get-all | --unset | --unset-all | -l | --add | --import | --get-regexp | --show-origin] [--local | --global | --system | --worktree] [-z | --null] [--type <t> | --bool | --int | --path] [key] [value] [-d <default>]
libra config --remove-section <name>
libra config --rename-section <old-name> <new-name>
```

## Description

`libra config` reads and writes configuration values across four scopes: **worktree** (this worktree only, stored under the worktree gitdir in `config-worktree/`; highest precedence and independent per linked worktree), **local** (repository-level, stored in `.libra/libra.db`), **global** (user-level, stored in `<XDG_CONFIG_HOME or ~/.config>/libra/config.db`; an existing legacy `~/.libra/config.db` is copied there automatically on first use and kept as a backup), and **system** (machine-wide, stored in `/etc/libra/config.db`; lowest cascade precedence, plain config only — no vault). Each database uses SQLite with a `config_kv` table.

Unlike Git's plaintext INI files or jj's TOML files, Libra stores configuration in a transactional database with integrated vault encryption. Sensitive values (API keys, tokens, SSH private keys) are automatically encrypted at rest using AES-256-GCM.

The command supports two invocation styles:

1. **Subcommand style** (preferred): `libra config set key value`, `libra config get key`
2. **Git-compatible flag style** (hidden): `libra config --get key`, `libra config key value`

When reading a value with `get`, Libra cascades through scopes in precedence order: worktree, then local, then global, then system. The first match wins; an unreadable system database is skipped. `list without a scope prints every scope in insertion order`: system → global → local → worktree, preserving duplicate keys as separate rows.

### `core.objectformat` is fixed at init

Local-scope writes cannot change `core.objectformat` after the repository is
created (ADR-B3-01). Every mutating spelling refuses with `LBR-CLI-002`
(exit 129): `set`, bare positional assignment, `--add`, `--unset`,
`--unset-all`, `--remove-section core`, `--rename-section` involving `core`,
and `import` when the imported Git config contains the key (case-insensitive
variable match such as `core.ObjectFormat`). The refusal is atomic for
import — no other keys from that import land.

Recreate the repository with `libra init --object-format <sha1|sha256>` to
choose a different format (`blake3` opens later). Init and reinit still write
the key through the database layer; only the `config` command surface is
gated. A `core.objectformat` row under **global** or **system** scope is not
consumed by repository commands and is unchanged by this guard.

### Hyphen-prefixed values

Values beginning with '-' are accepted after the key. A value that starts with a dash (for example `-trailing-space`, `--no-ff`, `-n`, `--stat`, `-refname`, `--log=3`, or `---weird`) is accepted verbatim once the key has been given, including tokens that spell a top-level option name such as `--get`, `--json=compact`, or `--global`; options are recognised only before the key (`libra config <options> <key> <value>` and `libra config set <key> <value>`), except that `-d` / `--default` (including `--default=<val>` and `-d<val>`) remains parsed as the default-value option when passed after a bare key. Legacy `--` separation (`libra config <key> -- <value>`) remains supported but is no longer required.

### Bare `libra config <key>`

A single positional argument with no value is a **read**, matching `git config <key>`. A default is supported for an ordinary bare-key read. It prints the stored value and exits 0, returns the **last** value of a multi-valued key, cascades worktree → local → global → system exactly as `get` does, and renders an encrypted value as `<REDACTED>` (use `config get --reveal` for the plaintext). When `--default <val>` / `-d <val>` is supplied (before or after `<key>`), a missing key falls back to `<val>` (including empty `--default ""`), respects `--type` / `-z` / `--json` / `--machine` / `--file`, and emits `command line:` for `--show-origin` and `command` for `--show-scope`; outside a repository, bare-key default reads cascade across global/system scopes without requiring a local repository and are classified as read-only (`MutationClass::ReadOnly`). A key that is not set without `--default` exits **1** with `LBR-CLI-002`. `-z`/`--null` applies here exactly as it does to `get`, terminating the value with NUL instead of a newline.

**Intentional difference from Git:** for a *protected* key — one Libra classifies as a secret (`vault.env.*`, `auth.token.*`, `*.privkey`, or a last segment containing `secret`, `token`, `password`, `credential`, `apikey`, `accesskey`, `privatekey` or `secretkey`) — the bare form keeps Libra's interactive secure-assignment path: it prompts for a **new** value with echo off instead of printing the stored one (and refuses bare protected keys combined with `--default` without prompting or writing). With no terminal available it reports `missing value for protected key '<key>' (non-interactive environment)` and exits 2. Read a protected key with `libra config get <key>`, which returns `<REDACTED>`. This divergence is registered in `COMPATIBILITY.md`.

### Single-invocation `-c <key>=<value>` syntax and positioning

Libra accepts Git's root `-c <key>=<value>` option (both separated `-c key=value` and joined `-ckey=value`, repeatable) **only before the subcommand**:

```bash
libra -c <section>[.<subsection>].<variable>=<value> <command> [args...]
```

- **Position, pre-scan boundaries, and local `-c` compatibility:** root `-c` is not a global flag; passing `-c` after a subcommand delegates to that subcommand's own `-c` option (`diff-tree -c`, `grep -c`, `shortlog -c`, `ls-files -c`, `commit -c`, `branch -c`) or fails with `LBR-CLI-002` (exit 129) if the subcommand defines no `-c` (for example `libra status -c ...`). Pre-clap argv rewrites (`log -1`, `reflog -1`, `format-patch -1`, `index-pack --progress`, `reset -- <path>`, `show -- <path>`, bare `stash`), `status` argv normalization, telemetry command-name resolution, error classification, `log` option ordering/conflict checks, and legacy `config` hyphen-leading positional values skip leading `-c` operands (separated, joined, repeated) and stop at top-level `--`. Startup error/tracing output-flag scanning (`OutputConfig::resolve_from_argv`) operates directly on raw `OsString` tokens so invalid `-c` operands like `-c --machine`, `-c --json`, `-c--machine`, or non-UTF-8 operands never trigger or swallow external `--json`/`--machine` flags, and subcommand-local `-c` never swallows following output flags.
- **Value and token boundaries (`-c <key>[=<value>]`):** `-c <key>=<value>` splits on the **first `=` only**; values may be empty (`-c key=`, preserved as present-empty in strict scalar reads without falling back to persistent scopes), contain additional `=` characters, or start with `-` (`-c core.flag=-v`, not treated as an option). Since Wave AG (`LSD-07` / `#950`), valueless / key-only `-c <key>` (and valueless keys in `--file`, SQLite, and Redb stores) is also supported as a Git-compatible valueless config entry (implicit boolean `true` for boolean readers, and surfaced as missing-value where a string is required, such as `log.excludeDecoration`). Missing operand (`libra -c`), non-UTF-8 operands, and undeclared long aliases (`--c`, `--config`) still fail cleanly with `LBR-CLI-002` (exit 129).
- **Key syntax and identity:** `<section>` and `<variable>` must be non-empty, start with an ASCII letter (`A-Z`/`a-z`), and continue only with ASCII letters, digits, or `-` (underscores, other punctuation, whitespace/control characters, and non-ASCII characters are rejected); both are compared ASCII case-insensitively. An optional `<subsection>` must be non-empty, may contain dots and non-ASCII characters, must not contain control characters, and is preserved verbatim and compared case-sensitively. When the same key identity is given multiple times, the last occurrence wins.
- **Protected/reserved keys and value-free diagnostics (`CO-14`/`CO-27`/`CO-28`/`CO-15`, updated Wave AH `GIC-02`):** protected and reserved keys — `core.objectformat` (fixed at `libra init`), `upgrade.*` (managed via `libra config --global` / `libra upgrade`), `auth.token.*` (owned by `libra auth`), vault keys (`vault.env.*`, `*.privkey`, `vault.unsealkey`, `vault.roottoken*`, `vault.gpg.seckey_enc`), `core.askpass`, and sensitive variable names (`secret`, `token`, `password`, `credential`, `privatekey`, `accesskey`, `apikey`, `secretkey`, keeping the existing `pubkey`/`publickey` exemption) — are classified on the raw argv before alias expansion, clap parsing, general key syntax validation, or any persistent config/repository file open, and rejected with `LBR-CLI-002` (exit 129) using a fixed canonical-key diagnostic that never leaks the value across human stderr, `--json`, `--machine`, warnings, or `LIBRA_LOG` tracing. Since Wave AH (`GIC-02` / `#557`), bounded `-c include.path=<file>` and `-c includeIf.{onbranch,gitdir,gitdir/i}:<cond>.path=<file>` (max include depth 10, cycle guard, 1 MiB file cap) are evaluated in the shared cascade and on `init` re-initialization, failing closed on malformed included config before any repository write. Ordinary non-protected keys follow existing diagnostics (including echoing invalid plain values in history config, `config --type`, and non-strict readers); do not pass secrets via `-c` on ordinary keys because argv entries are visible in shell history and process listings.
- **Invocation scope, revocable worker leases, and shared readers (`CO-13`/`CO-20`/`CO-34`/`CO-02`/`CO-30`/`CO-10`/`CO-32`/`CO-33`/`CO-35`/`CO-11`/`CO-03`/`CO-12`):** parsed overrides are bound to a strictly task-local revocable lease (`CliConfigOverrideLease`, no process-global fallback). Unbound direct library readers, pre-lock capture/upgrade/MCP workers, and unpropagated spawned tasks/threads never observe another invocation's overrides. Authorized `tokio::spawn`, `spawn_blocking`, and `std::thread` workers must explicitly capture and rebind the lease; on normal return, error, help early exit, panic, or future cancellation, the lease is atomically revoked so subsequent reads return `None` and waiting workers perform controlled shutdown without emitting output or persisting state for strings copied before revocation.
  - **Strict scalar cascade (`CO-02`):** `read_cascaded_config_value_strict` honors last-wins precedence, preserves present-empty values without fallback, skips decrypting shadowed persistent ciphertext, and delegates misses verbatim — covering `init.defaultBranch` (explicit `init -b` wins), `merge.log`, `status.branch` (short format only; `--porcelain` keeps its exception), `core.quotePath`, `pull.rebase` (`branch.<name>.rebase` and CLI flags still take precedence), and `diff.srcPrefix`/`diff.dstPrefix` (explicit prefix flags still win).
  - **`switch` direct reader (`CO-30`):** `libra -c checkout.defaultRemote=<remote> switch <branch>` and `libra -c checkout.guess=<bool> switch <branch>` honor last-wins invocation overrides (`--no-guess`/`--guess` still win; present-empty `-c checkout.defaultRemote=` shadows persistent remotes and exits 128 as ambiguous; malformed `checkout.guess` keeps its existing invalid-config error; overrides are never persisted). Plain `libra checkout <branch>` does not implement remote-tracking guessing; use `libra switch --track <remote>/<branch>` instead.
  - **Non-strict, `core.fileMode`, and decrypted scalars (`CO-10`/`CO-32`/`CO-33`/`CO-35`):** `read_cascaded_config_value` (`commit.verbose`, `user.name`/`user.email` with `GIT_AUTHOR_*`/`GIT_COMMITTER_*` env precedence intact) and `read_cascaded_config_value_decrypted` trim whitespace and fall back to persistent scopes on empty/whitespace-only overrides; non-empty decrypted overrides skip vault decryption. `core_file_mode()` serves as the single helper for `add`, `status` (foreground validation, full scan, and `--check-dirty` cache), `diff`, `commit` (`-a` and pathspec), `stash` (whole-tree and pathspec `push`), and `update-index`: both `core.fileMode` and `core.filemode` spellings behave equivalently, absent overrides retain the platform default (`true` on Unix, `false` elsewhere), explicit `--chmod`/`--cacheinfo` keep precedence, and invalid booleans fail closed.
  - **Fresh reader and path cache (`CO-11`):** `read_cascaded_config_value_fresh_conn` and `optional_cascaded_config_path` (`core.excludesFile`) apply non-empty overrides, fall back on empty/whitespace overrides, preserve local-`Unusable` isolation (never falling back to global on a damaged local store), explicitly rebind the revocable lease on sync worker threads, and bypass `CONFIG_PATH_CACHE` reads and writes whenever overrides are active so warmed caches are bypassed and subsequent non-override calls are never polluted.
  - **Internal aggregates (`CO-03`/`CO-12`):** `read_cascaded_config_keys_by_prefix_strict` (`mergetool.*`) keeps ASCII case-insensitive prefix matching and raw-string `BTreeSet` deduplication so `libra mergetool` fails closed on unknown overridden `mergetool.*` keys and runs supported `merge.tool` / `mergetool.<tool>.cmd` overrides without persisting them. `read_cascaded_subsection_values_strict` (`merge.<driver>.driver`) applies last-wins per case-sensitive (and dotted) subsection, preserves present-empty values, filters shadowed persistent rows before vault decryption, and powers `libra merge` custom merge drivers.
- **`libra config` exact reads, multi-value reads, `--default`, and origin/scope (`CO-01`/`CO-08`/`CO-09`, Wave AH `GIC-02` closing `DEFER-CFG-02`):** unscoped cascade exact reads (`config get`, hidden `config --get`, ordinary bare `config <key>`, and ordinary bare `config --default <val> <key>`) as well as multi-value/list queries (`config --get-all`, `--get-regexp`, `--list`/`-l`, and `value-pattern` matching) resolve in order `command → worktree → local → global → system` (last override wins; present-empty `-c key=` counts as present and suppresses `--default`; `--type`/`--bool`/`--int`/`--path` canonicalization applies identically). Explicit scopes (`--local`, `--global`, `--system`, `--worktree`, and `--file`) isolate to their explicit target scope; legal `config set` writes only its explicit target scope and never persists `-c` overrides. `--show-origin` displays `command line:`, `--show-scope` displays `command`, and `--json`/`--machine` report `"origin": "command line:"`, `"scope": "command"`, `"default_applied": false`. Bare protected keys combined with `--default` and an ordinary `-c` continue to fail with `LBR-CLI-002` without prompting or writing.
- **Wave AH `-c` reader closeout (`GIC-02` / `#557` & `CSN-04` / `#762`):** `trailer.*` (`ifexists`/`where`/`ifmissing`/`separators`/`trailer.<token>.{key,ifexists,ifmissing,where,command}`), `diff.indentHeuristic` (default `true`), `core.quotePath` (`diff`/`show`/`blame`), `repack.writeBitmaps`, `status.displayCommentPrefix`, `core.logAllRefUpdates` (`branch --create-reflog`), `advice.amWorkDir`/`advice.mergeConflict`, `transfer.hideRefs`, and `i18n.commitEncoding`/`i18n.logOutputEncoding` are all wired into the shared `-c` cascade across SQLite and Redb. Remaining narrow keys (`core.editor`, `diff.external`, plain `checkout` remote guessing) continue to prefer env/persistent config or explicit CLI flags.

## Configuration schema compatibility

GlobalConfig and SystemConfig use the configuration-owned
`configuration_schema_versions` ledger, separate from Repository migrations.
Known Repository-only receipts (including `2026090801` in the current manifest)
do not make a configuration store future. Unknown or mismatched receipts and
true configuration future schemas remain unsupported; remote/cloud commands
that need the affected scope fail closed with `LBR-CONFIG-001`.

An explicit global/system configuration mutation writes the
configuration-owned legacy-reader barrier and its configuration changes in the
same transaction. The barrier is a reserved receipt in the legacy ledger so
older binaries, including the pinned `0.22.16` reader, refuse to write this
store. This build recognizes the exact barrier together with a valid
configuration base receipt. A failed transaction rolls back both the barrier
and the configuration change. Existing legacy receipts are retained.

Scoped get/list, default-value cascades and remote preflight never write the
barrier. Cascaded configuration reads are read-only and do not bootstrap a
missing store. The compatibility transition is forward-only: older binaries
may refuse the store. Never delete receipts or edit SQLite to force a downgrade.
Recognizing a supported Repository receipt is not permission for automatic
repair.

For `LBR-CONFIG-001`, the `install_command` field contains read-only guidance.
Keep the current binary, its installation directory, all configuration stores,
state files and repositories unchanged. Confirm the original installation source,
then ask a trusted Libra support channel for a separately approved version change
or recovery. No install command is published for this state.

GlobalConfig uses `LIBRA_CONFIG_GLOBAL_DB` or the XDG configuration directory
(`$XDG_CONFIG_HOME/libra/config.db`, defaulting to `<home>/.config/libra/config.db`
on every platform). While an existing legacy `<home>/.libra/config.db` is the
only store present it stays the active file, so reads and writes never split
across two databases; the first command that actually reads or writes global
configuration copies it to the XDG path once (see
[First-use migration of the legacy global database](#first-use-migration-of-the-legacy-global-database)).
`LIBRA_CONFIG_GLOBAL_DB` is a verbatim override and disables the XDG default,
the legacy fallback and the migration.
SystemConfig uses `LIBRA_CONFIG_SYSTEM_DB` or `/etc/libra/config.db`.
Complete process/repo-local storage configuration may make GlobalConfig
unnecessary, but does not bypass SystemConfig compatibility for remote/cloud
defaults. Use `--offline` or `LIBRA_READ_POLICY=offline` / `LIBRA_READ_POLICY=local` only for
intentional local-only object access, not to bypass remote synchronization
safety checks.

## First-use migration of the legacy global database

Releases before the XDG layout stored user-level configuration in
`<home>/.libra/config.db`. When that file exists and
`<XDG_CONFIG_HOME or ~/.config>/libra/config.db` does not, the first command
that actually reads or writes global configuration migrates it, exactly once:

1. the configuration directory is created (`0700` on Unix) and serialized with
   a `.config.db.migrate.lock` advisory lock, so concurrent commands migrate at
   most once;
2. the legacy file is opened **read-only** and copied with SQLite's
   `VACUUM INTO` into `config.db.migrate.<pid>.<nonce>.tmp` inside the target
   directory — a consistent snapshot that folds in any WAL contents;
3. the snapshot must pass `PRAGMA integrity_check` and carry exactly the legacy
   migration receipts and `config_kv` row count;
4. the snapshot is published with a same-directory `rename` and tightened to
   `0600` on Unix.

No schema migration happens: the copy carries the legacy
`configuration_schema_versions` receipts verbatim.

The legacy file is never renamed, modified or deleted — it stays as a downgrade
backup. Nothing reads it once the new path exists, and you can delete it when
you no longer need to run an older release. `libra config path` and
`libra config doctor --global-schema` are diagnostics: they report
`migration_pending` but never migrate.

Verify the result:

```bash
libra --json config path --global
# "path": "/home/user/.config/libra/config.db", "source": "home",
# "migration_pending": false, "legacy_exists": true
```

If the migration cannot run — an unwritable configuration directory, or a
legacy file that is not a Libra configuration database — the legacy database
stays in use:

- **reads** continue and print one `warning:` naming the target path, the
  reason and the `LIBRA_CONFIG_GLOBAL_DB` escape hatch;
- **writes** fail closed with `LBR-IO-002` instead of writing to a database
  that is about to be superseded.

### The global vault key moves with it

The global vault unseal key — the AES-256-GCM key that encrypts `vault.*` and
`auth.token.*` values — lives beside the database it protects, at
`<XDG_CONFIG_HOME or ~/.config>/libra/vault-unseal-key` (`0600`, in a `0700`
directory). A pre-XDG `~/.libra/vault-unseal-key` is copied there on first use
and then kept, unmodified, as a backup; the key content never changes, so every
value encrypted before the move still decrypts after it.

When `LIBRA_CONFIG_GLOBAL_DB` is set, `vault-unseal-key` is colocated in that
database's parent directory instead, and the legacy `~/.libra/vault-unseal-key`
fallback is disabled so an isolated database never reads, compares, or migrates
the real profile's key.

The key is never rotated to work around a problem:

- if both files exist with **different** contents, Libra fails closed and names
  both paths — picking one would make the values encrypted with the other
  unreadable;
- an unreadable or malformed key file is an error, not a reason to generate a
  replacement.

Per-repository key material (`~/.libra/vault-keys/<repo-id>`) and the vault
temp directory (`~/.libra/tmp`) are repository state, not user configuration:
they stay in the Libra home.

To downgrade to a release that predates the XDG layout, copy the migrated
database and key back first (idempotent — the legacy files are still there):

```bash
cp "${XDG_CONFIG_HOME:-$HOME/.config}/libra/config.db" ~/.libra/config.db
cp "${XDG_CONFIG_HOME:-$HOME/.config}/libra/vault-unseal-key" ~/.libra/vault-unseal-key
```

## Read-only global schema doctor

Run `libra config doctor --global-schema` (or `libra --json config doctor --global-schema`)
to inspect only global schema metadata. It works outside a repository, uses the
resolved global config path (env override, XDG default, or the legacy fallback),
and does not read configuration
values, open the vault, inspect System/Repository databases, migrate a schema,
write a barrier, create a backup, or run automatic upgrade/recovery. A missing
target remains absent. `--global` is optional and redundant; `--local`,
`--system` and value/action flags are rejected. The paired `--repair --confirm`
options select the separate mutating workflow below; either option alone fails.

The JSON envelope's `data.report_version` is `1`. The same report backs human
output: `scope`, `role`, `path_source`, configured/canonical paths, `exists`,
`size_bytes`, `modified_at_utc`, `legacy_path`, `legacy_exists`,
`migration_pending`, and `configuration`/`legacy` ledger metadata.
`path_source` is `LIBRA_CONFIG_GLOBAL_DB` (env override), `xdg` (absolute
`XDG_CONFIG_HOME`), `home` (the `<home>/.config/libra` default), or `legacy`
(the old `<home>/.libra/config.db` is still active; `migration_pending` is then
true and `legacy_path`/`legacy_exists` name the fallback file). The doctor is a
diagnostic: it reports a pending migration but never performs one. After the
migration `legacy_exists` stays true while the backup file is on disk, and the
hints say it is an unused backup.
Each ledger reports `observed_version`, `latest_version`, `readable`, and
`verified_name`; versions are strings (including the barrier's `i64::MAX`) to
avoid JSON number precision loss. Null metadata means absent or unavailable,
not proof of a healthy store. Receipt names are displayed only after manifest
validation; arbitrary receipt text and configuration values are never output.

`classification` is `absent`, `compatible`, `upgrade_required`,
`unsupported_future`, `unsupported_receipt`, `unreadable`, or
`changed_during_inspection`. Diagnosis itself exits successfully even when the
store is unsupported; automation must inspect the classification, not just the
exit status. `issue` identifies a proven unsupported ledger/version without
untrusted text. Invalid invocations still fail with the existing CLI usage error.

`producer_disposition` distinguishes registered but unattested Repository
receipts, a recognized configuration barrier, and unattributed state. The
current manifest recognizes `2026090801` as `operation_v2_branch_convergence`;
that does not prove which process/binary wrote this file. Mtime is diagnostic
metadata, not producer attestation. **The default doctor's `repair_eligible`
is always `false`**, including compatible/known receipts. For unsupported
state, follow the read-only guidance above. Never manually edit SQLite
receipts. Doctor does not provide a remote-sync bypass.

The reader uses a normal read-only SQLite snapshot, never `immutable` on a live
database. It conservatively reports `unreadable` without opening SQLite when a
WAL-mode file lacks regular WAL/SHM sidecars. Do not create those files manually;
retry while the owning application maintains its normal sidecars, or diagnose
an independently obtained SQLite-consistent snapshot. Existing DB/WAL contents
and modification times are unchanged on a stable target. Before/after file
identity, size and mtime checks report observed concurrent changes as
`changed_during_inspection`. This is not a filesystem lock: external rotation
can race those checks and SQLite coordination files may change. OS access times
and SHM coordination are not invariant, and no repair authority follows from
passing the checks.

## Confirmed legacy global schema repair

Requires Libra v0.22.26 or later; v0.22.25 provides only the read-only doctor.

The opt-in repair workflow is separate from the read-only doctor:

```sh
libra --json config doctor --global-schema
libra --json config doctor --global-schema --repair --confirm /absolute/canonical/path/config.db
```

Use the exact `canonical_path` from your own report, not the example path.
`--confirm` must be absolute and match byte-for-byte; symlink/noncanonical
configured paths and combinations with value operations or another scope are
refused. No repository preflight, system database access or auto-upgrade runs.

Repair currently supports only a narrowly registered **v0.22.19 Linux amd64
producer-format cohort**, not every database with receipt `2026090801`. Its
source revision is `b94bfe12f2ec2f039b88ddb5c6f8871787d60f17` and producer binary
SHA-256 is `03447eb983178433425b5afffba351edae4044e7ded5b9e35c956dddb2bb68a6`.
All 293 schema objects (including SQLite internal structures), all 60 original
receipts and the runtime manifest must match. Repository data or storage paths,
unknown tables/triggers/receipts, and altered bootstrap metadata are ineligible.
Format attestation does **not** identify the historical writer/PID of your file.
Unknown states are ineligible for repair. Never change receipts to make a file match.

Mutating repair is **Unix-only** with verified local filesystem semantics:
Linux ext-family, XFS, Btrfs, tmpfs and overlayfs; macOS APFS/HFS. Windows,
other/unrecognized filesystems and network filesystems fail closed before any
repair side effect. The file and its immediate directory must belong to the
current effective user and must not be group/world-writable; the file must have
one hard link. Unsafe ancestors and sidecars are refused. A fixed private
`config.db.schema-repair.lock` serializes repairs and is intentionally retained.
These checks do not defeat a malicious same-user/root process. Stop other
writers and file replacement/rotation tools before repair; observed replacement
or concurrent commits abort the operation.

Before schema changes, SQLite `VACUUM INTO` creates a consistent logical backup
without a source write transaction. It is flushed and reopened for integrity
and format checks. A private `.libra-config-repair-<random>/` directory beside
the target retains `backup.sqlite` (0600) and `recovery.json` (inside a 0700
directory). The application does not enumerate/decrypt configuration values;
SQLite copies their logical contents. Treat the backup as sensitive. Failed or
interrupted copies are retained **unverified**, not silently deleted or reused.

After backup verification, a SQLite write lock protects a second manifest,
attestation and file-identity check. A connection-local nonce and `data_version`
reject a changed connection or a concurrent commit. One transaction initializes
`configuration_schema_versions` and appends the configuration-owned
`configuration_legacy_reader_barrier` to the legacy ledger. Original receipts,
configuration rows, encryption flags and sequence high-water marks are retained;
no Repository migration runs, and no journal-mode change or explicit checkpoint
is requested. Old Repository-only binaries refuse the barrier before writing;
use a compatible new binary thereafter. There is no automatic downgrade.

Successful JSON uses `data.action="repair"`, `report_version=1`,
`outcome="repaired"`, `backup_path`, `backup_verified=true`, and `committed=true`,
plus the registered format/source hashes. An already protected configuration
returns `outcome="already_protected"` with no backup, mutation or producer
attestation; this is not a full database health assessment. Default doctor
output and its `repair_eligible=false` remain unchanged.

Recovery is explicit, never automatic. Preserve both the current database and
its recovery directory. A valid `recovery.json` with `backup_verified=true` is
required before considering `backup.sqlite`; interrupted/missing/unverified
metadata is not proof of a usable backup. After a crash or uncertain commit,
run read-only doctor first: a stale status file cannot determine whether the
transaction committed. Stop every process using the database, verify the
backup's integrity and provenance, preserve the current DB and its sidecars for
forensics, then have the repository maintainer restore that verified consistent
backup as a unit with correct private permissions. Never overlay a live DB,
mix old WAL/SHM files with a restored main file, restore an unverified artifact,
or manually edit migration receipts. Keep a producer-compatible binary available.

Invalid confirmation uses `LBR-CLI-002`; unsupported format/path/permission
eligibility uses `LBR-CONFIG-001`; lock, backup and transaction failures use
`LBR-IO-002`. Failures never include configuration values or raw SQLite schema
errors. A retained backup is not proof that repair committed; check the reported
commit state and rerun diagnosis when the outcome is uncertain.

## Options

### Subcommands

#### `set <key> [<value>]`

Set a configuration value. If `<value>` is omitted and the key is sensitive, Libra prompts for interactive input (hidden echo). In non-interactive contexts (CI/CD), use `--stdin` to pipe the value.

Keys are literal: `_`, `%`, and `\` do not select neighboring keys. For example,
setting `custom.cache%name.value` leaves `custom.cache_name.value` unchanged.
An exact spelling is updated in place; without `--add`, an exact key with
multiple values is refused. When no exact spelling exists, `set` retains its
ASCII case-insensitive replacement behavior. Both exact updates and
case-equivalent replacements preserve an existing encryption flag.

| Flag | Description |
|------|-------------|
| `--add` | Add as an additional value for the key, allowing duplicates (like Git's multi-valued keys such as `remote.origin.fetch`) |
| `--encrypt` | Force vault encryption even if the key does not match sensitive-key heuristics |
| `--plaintext` | Store a new key as plaintext even if it looks sensitive; rejects replacement of existing encrypted values and vault internal/secret keys |
| `--stdin` | Read the value from stdin instead of a positional argument (useful for piping secrets in CI/CD) |
| `--all` | Replace every existing value (Git `config set --all` / `--replace-all`) |
| `--value <pattern>` | Only replace values matching this pattern (regexp unless `--fixed-value`) |
| `--fixed-value` | Treat the value pattern as a literal byte string instead of a regexp |
| `--append` | Git 2.46+ spelling; alias of `--add` |

`rename-section <old> <new>` and `remove-section <name>` are also available as
subcommands, matching the legacy `--rename-section` / `--remove-section` flags.

When `set` replaces an ordinary encrypted key, it keeps the value encrypted using
the vault for the selected local or global scope, including ASCII case fallback.
`set --all` (`--replace-all`) stores the replacement with the same encryption
flag it was prepared with, so a `vault.*`/sensitive key or an explicit
`--encrypt` value remains encrypted and `get --reveal` returns the plaintext.
An exact key takes precedence over other spellings; multiple exact values still
require `unset-all` before a single-value assignment. `--plaintext` cannot replace
an existing encrypted value and fails with `LBR-REPO-003` (exit 128), leaving its
rows unchanged. To deliberately store a new plaintext value for an ordinary key,
first run `libra config unset --all [--local | --global] <key>` using the stored
spelling and scope, then set the value again with `--plaintext`. New ordinary keys
still accept plaintext; vault internal/secret keys and system-scope encrypted
values remain rejected. This does not repair values damaged by an older writer.

```bash
# Basic set
libra config set user.name "Jane Doe"

# Set global config
libra config set --global user.email "jane@example.com"

# Force encryption
libra config set --encrypt custom.api_token "sk-abc123"

# Set from stdin (CI/CD)
echo "$SECRET" | libra config set --stdin vault.env.GEMINI_API_KEY

# Add multi-value key
libra config set --add remote.origin.fetch "+refs/heads/*:refs/remotes/origin/*"

# Sensitive key prompts interactively when value omitted
libra config set vault.env.GEMINI_API_KEY
```

#### `get <key>`

Retrieve a configuration value. Cascades worktree → local → global → system scope, returning the first match (an unreadable system database is skipped).

| Flag | Description |
|------|-------------|
| `--all` | Return all values for this key (multi-valued keys) |
| `--reveal` | Show the actual decrypted value for encrypted entries (blocked for internal vault credentials like `vault.roottoken_enc`) |
| `--regexp` | Treat `<key>` as a regex pattern and return all matching entries |
| `-d`, `--default <value>` | Return this value if the key is not found (instead of an error). Without any explicit action, `config --default <value> <key>` is an implicit `--get` (Git-compatible); combining it with `--list`, a write action, `edit`/`path`, or an extra value argument is `LBR-CLI-002` before anything is read or written. `--get-all`/`--get-regexp` keep accepting it (an intentional difference from Git) |
| `--value <pattern>` | Only return values matching this pattern (regexp unless `--fixed-value`) |
| `--fixed-value` | Treat the value pattern as a literal byte string instead of a regexp |
| `--show-origin` | Prefix each record with its origin (`file:<database path>`) |
| `--show-scope` | Prefix each record with its scope (`worktree`, `local`, `global`, or `system`) |

```bash
# Simple get
libra config get user.name

# Get with default fallback
libra config get -d "unknown" user.name

# Get all values for a multi-value key
libra config get --all remote.origin.fetch

# Reveal an encrypted value
libra config get --reveal vault.env.GEMINI_API_KEY

# Regex search
libra config get --regexp "user\\..*"
```

#### `list`

List all configuration entries in the active scope.

| Flag | Description |
|------|-------------|
| `--name-only` | Show only key names, not values |
| `--show-origin` | Prefix each entry with its origin: `file:<database path>` (config lives in SQLite, not INI files) |
| `--show-scope` | Prefix each entry with its scope (`local`, `global`, or `system`) |
| `--vault` | Show only `vault.env.*` entries |
| `--ssh-keys` | Show SSH key entries |
| `--gpg-keys` | Show GPG key entries |

```bash
# List all local entries
libra config list

# List with scope labels
libra config list --show-origin

# List only vault environment entries
libra config list --vault

# List only key names
libra config list --name-only

# List SSH keys
libra config list --ssh-keys
```

#### `unset <key>`

Remove a configuration entry.

| Flag | Description |
|------|-------------|
| `--all` | Remove all values for this key (for multi-valued keys) |
| `--value <pattern>` | Only remove values matching this pattern (regexp unless `--fixed-value`) |
| `--fixed-value` | Treat the value pattern as a literal byte string instead of a regexp |

```bash
# Remove a key
libra config unset user.signingkey

# Remove all values for a multi-valued key
libra config unset --all remote.origin.fetch
```

#### `import`

Import configuration from the user's Git config (`.gitconfig`). Copies relevant entries into Libra's config database.

```bash
# Import from Git global config into Libra global config
libra config import --global

# Import into local config
libra config import
```

If an imported entry would replace an existing encrypted ordinary value with plaintext (for example a key that was stored with `--encrypt` but is not auto-detected as sensitive), the import stops at that key with `LBR-REPO-003` (exit 128) and the same recovery hint as `config set`, naming the key; entries the run had already written are kept and the remaining entries are not imported. Clear every stored spelling of that key with `config unset --all` and re-run the import.

#### `path`

Print the filesystem path of the config database for the active scope.

```bash
# Show local config path
libra config path
# Output: /path/to/repo/.libra/libra.db

# Show global config path
libra config path --global
# Output: /home/user/.config/libra/config.db
```

#### `edit` / `-e` / `--edit`

Open the selected scope in your editor. Libra exports the scope to a `0600` temporary file in Git config format, validates the edited text, and writes back only changed entries after a successful parse. Encrypted entries are exported as commented read-only placeholders (`# key = <REDACTED> (read-only)`); editing or deleting the placeholder does not change the encrypted value. A syntax error writes nothing and keeps the temporary file path in the error message.

#### `generate-ssh-key --remote <name>`

Generate an SSH key pair for the named remote. The private key is stored encrypted in the vault (`vault.ssh.<remote>.privkey`); the public key is stored at `vault.ssh.<remote>.pubkey`.

```bash
libra config generate-ssh-key --remote origin
libra config get vault.ssh.origin.pubkey
```

#### `generate-gpg-key`

Generate a GPG key pair for commit signing or encryption.

| Flag | Description |
|------|-------------|
| `--name <name>` | User name for the key (defaults to `user.name` config) |
| `--email <email>` | User email for the key (defaults to `user.email` config) |
| `--usage <usage>` | Key usage: `signing` (default) or `encrypt` |

```bash
# Generate signing key
libra config generate-gpg-key

# Generate encryption key with explicit identity
libra config generate-gpg-key --name "Jane Doe" --email "jane@example.com" --usage encrypt

# Retrieve the public key
libra config get vault.gpg.pubkey
```

#### `import-gpg-key`

Import an existing OpenPGP signing key from the local GnuPG home or an armored file, enabling commit/tag/merge signing with that identity.

| Flag | Description |
|------|-------------|
| `--list` | List discoverable secret keys from the GnuPG home and exit (no writes) |
| `--key <fpr>` | Select the key to import by fingerprint/key id (required when multiple candidates) |
| `--file <path>` | Import a secret key from an armored file instead of the GnuPG home |
| `--passphrase-file <path>` | Read the key passphrase from a file (required for protected keys in non-interactive use) |
| `--replace` | Replace the active key, archiving the current public key into history first |

**`libra init` already mints an active vault GPG key** (`source: generated`, with `vault.signing` left unset so commits are unsigned until opted in), so adopting your own key on a default repository requires `--replace`; without it the import fails closed with `LBR-CONFLICT-002` ("an active GPG key already exists; pass `--replace`"). The replaced key's public half is archived, so signatures it already made keep verifying.

GnuPG home discovery (`import-gpg-key --list` and `--key`) and commit OpenPGP signing/verification resolve `gpg.program` via the strict `-c` → local → global → system cascade: an unset or blank value defaults to `"gpg"` for `import-gpg-key` and to the built-in vault key for commit signing/verification, a leading `~/` is expanded against `$HOME`, and an unreadable local or global config store fails closed with `LBR-IO-001` instead of silently falling back.

Related signing and verification keys (all read via the strict `-c` → local → global → system cascade with leading `~/` expanded for file/program paths):

- `gpg.format`: strict case-sensitive lowercase `openpgp` (default), `ssh`, or `x509` (`x509` returns `LBR-UNSUPPORTED-001`; invalid casing or unknown values fail closed with `LBR-CLI-002` when signing is active).
- `user.signingkey`: default signing key when `-S<keyid>` is omitted — key id/fingerprint for `gpg.program`, or a literal public key (`key::<pubkey>` / `ssh-...`, routed through `ssh-agent`), `.pub` path (routed through `ssh-agent`), or private key file path (no agent required) for `gpg.format=ssh`.
- `gpg.ssh.program`: external SSH signing/verification executable (defaults to `ssh-keygen`).
- `gpg.ssh.allowedSignersFile`: OpenSSH allowed-signers file used when verifying `-----BEGIN SSH SIGNATURE-----` commits (supports `namespaces="git"`, `valid-before`, `valid-after`, and multiple principals).
- `gpg.ssh.revocationFile`: optional OpenSSH key revocation list passed via `-r <file>` to `ssh-keygen -Y verify`; revoked keys fail verification, while a configured path that does not exist emits `warning: ssh signing revocation file configured but not found: <path>` on stderr and continues verification as if unset.
- `gpg.minTrustLevel`: case-insensitive minimum signature trust level (`undefined`, `never`, `marginal`, `fully`, `ultimate`); invalid values fail with `LBR-CLI-002` (`invalid value for 'gpg.mintrustlevel'`). Applies to both OpenPGP and SSH signatures and combines with `merge --verify-signatures`'s built-in `marginal` floor by taking the stricter of the two.

```bash
libra config import-gpg-key --list                                   # discover candidates (no writes)
libra config import-gpg-key --key ABCDEF... --replace                # adopt one by fingerprint
libra config import-gpg-key --file my-key.asc --passphrase-file pass.txt --replace
```

#### `export-gpg-key`

Export the active GPG public key. Secrets are never exported.

| Flag | Description |
|------|-------------|
| `--fingerprint` | Print only the primary fingerprint |
| `--out <path>` | Write the armored public key to a file atomically instead of stdout |

Secret material is never exported, and the machine-output flags are refused: `--json`, `--machine` and `--quiet` all fail with `LBR-CLI-002`, so `export-gpg-key` is always plain armored text (stdout or `--out`).

```bash
libra config export-gpg-key            # armored public key to stdout
libra config export-gpg-key --fingerprint
libra config export-gpg-key --out pubkey.asc
```

#### `remove-gpg-key`

Remove the active imported GPG key and fall back to the generated key (never deletes history or generated-key metadata). The removed key's own public half is **archived** first, as `vault.gpg.history.<FPR>.pubkey`, so signatures it already made keep verifying; the result is therefore one extra history row and no other change to the archive. The removal runs as **one transaction**: if any of its four steps fails, the imported key stays active exactly as it was.

**`--force` is required** to remove the active key: without it the command refuses and names the flag (a guard against accidental deletion).

```bash
libra config remove-gpg-key --force
```

Archived public keys live in `vault.gpg.history.<FPR>.pubkey`. Dropping one is an ordinary config unset — `libra config unset vault.gpg.history.<FPR>.pubkey` removes just that fingerprint's snapshot and leaves the other fingerprints alone. **Consequence:** signatures made by the dropped key are no longer accepted by `libra tag -v` or `libra merge --verify-signatures` — that is exactly what the archive exists to prevent, so only drop a row when those signatures no longer matter.

### Scope Flags

These flags are global (apply to any subcommand):

| Flag | Description |
|------|-------------|
| `--local` | Use repository config (`.libra/libra.db`). This is the default for writes. |
| `--global` | Use global user config (`<XDG_CONFIG_HOME or ~/.config>/libra/config.db`; a legacy `~/.libra/config.db` is the active fallback until the first access migrates it). |
| `--system` | Use system-wide config (`/etc/libra/config.db`, overridable via `LIBRA_CONFIG_SYSTEM_DB`). Lowest cascade precedence; writing it usually requires elevated privileges. Vault-encrypted secrets are **not** supported in this scope (see Design Rationale). |
| `--worktree` | Use this worktree's independent overlay (`<local gitdir>/config-worktree/`). Highest cascade precedence; values are independent for each linked worktree and use the repository vault for encryption/redaction. |

### Hidden Git-Compatible Flags

These flags provide backward compatibility with `git config` invocation patterns. They are hidden from `--help`. Most translate to the equivalent subcommand; `--remove-section` / `--rename-section` are flag-only section operations with no subcommand form.

| Flag | Equivalent Subcommand / Behavior |
|------|----------------------------------|
| `--get` | `get <key>` |
| `--get-all` | `get --all <key>` |
| `--unset` | `unset <key>` |
| `--unset-all` | `unset --all <key>` |
| `-l`, `--list` | `list` — lists configuration entries. When no scope flag is given, lists all scopes in system → global → local order (each scope in insertion order); when an explicit scope (`--local`, `--global`, `--system`) is given, lists only that scope. |
| `--add` | `set --add <key> <value>` |
| `--import` | `import` |
| `--get-regexp <pattern>` | `get --regexp <pattern>` — matches keys against a regular expression and outputs `key value` (space-delimited) in insertion and scope order; a pattern matching nothing exits 1 |
| `--get <key> [<value-pattern>]` | Select by value when a pattern is given (a regexp over stored values) |
| `--unset <key> [<value-pattern>]` | Remove only the values matching the pattern; no match exits 5 |
| `--show-origin` | Prefix reads/lists with `file:<database path>` (Git prints `file:<config path>`; Libra stores config in SQLite) |
| `--show-scope` | Prefix reads/lists with `local`/`global`/`system` (Git parity) |
| `--replace-all <key> <value>` | Replace every existing value of `<key>` with one value |
| `--file <path>` | Read or write a Git-style INI file instead of the stores. Reads: `--get`, `--get-all`, `--get-regexp`, `--list`. Writes: `set`, `--add`, value-pattern set, `--replace-all`, `--unset`, `--unset-all`, `--remove-section`, `--rename-section` (Git placement/quoting, atomic `<path>.lock` + rename preserving permissions). Writing stdin (`--file -`) and vault options (`--encrypt`/`--plaintext`/`--stdin`) are refused. |
| `--type=<bool\|int\|path\|bool-or-str\|bool-or-int\|color>`, `--bool`, `--int`, `--path` | Canonicalize a value when reading (`--get`/`--get-all`/`--get-regexp`/`--list`) **and when setting**: bool variants → `true`/`false`; int with optional k/m/g (1024-based) multiplier; path expands a leading `~`/`~/`; `color` renders Git's ANSI escape sequence on read and validates the value on write while storing its original spelling (`red`, not `\x1b[31m`), and `--list --type=color` keeps only values that parse; `expiry-date` renders a Unix timestamp on read (relative `<n>.<unit>.ago`, `never`/`false` → 0, `now`/`all` → the far-future sentinel, `today`/`yesterday`/`tomorrow`/`noon`/`midnight`, and ISO 8601/`YYYY-MM-DD`/RFC 2822 absolute dates), validates on write while storing the original spelling, and `--list --type=expiry-date` keeps only parseable values. On a set the value is validated/canonicalized before storage (matching `git config --type`: `yes` → `true`, `1k` → `1024`), and an invalid value errors without storing. A non-get/set/list mode is rejected (exit 129). |
| `--remove-section <name>` | Delete the keys in section `<name>` in one transaction, using Git's section/subsection identity (so `--remove-section branch` removes `branch.<key>` but not the `branch.feature.*` subsection). Missing section → exit 128. |
| `--rename-section <old> <new>` | Move section `<old>`'s keys to `<new>`, preserving each value and its encryption flag. Missing source → exit 128; identical names → exit 2; an already-existing destination section is refused → exit 128. |

### Other Flags

| Flag | Description |
|------|-------------|
| `-d`, `--default <value>` | Default value when key is not found (Git-compat positional mode) |
| `--name-only` | Output only variable names for `--list` and `--get-regexp` (with `-z`, outputs `name\0`) |
| `-z`, `--null` | NUL-terminate output records (`git config -z`): `value\0` for `--get`/`--get-all`; `key\nvalue\0` for `--get-regexp`/`--list`; `key\0` with `--name-only`; `origin\0` prefix with `--show-origin`. `--json` takes precedence. Applies to standard config output only; combining it with `--ssh-keys`/`--gpg-keys`/`--vault` is rejected (exit 129). |
| `--json` | Emit structured JSON output |
| `--quiet` | Suppress human-readable output |

## Common Commands

```bash
libra config set user.name "Jane Doe"
libra config get user.name
libra config list
libra config list --show-origin
libra config unset user.signingkey
libra config import
libra config path
```

## Human Output

**`get`** prints the value on a single line:

```
Jane Doe
```

**`list`** prints key-value pairs (by default across system → global → local scopes in insertion order):

```
user.name=Jane Doe
user.email=jane@example.com
core.editor=vim
```

With `--show-origin`:

```
local   user.name=Jane Doe
global  user.email=jane@example.com
```

With `--name-only`:

```
user.name
user.email
core.editor
```

**`get-regexp`** prints matching key-value pairs separated by space (`key value`), preserving insertion and scope order:

```
user.name Jane Doe
user.email jane@example.com
```

**`set`** prints nothing on success (exit code 0).

**`path`** prints the database path:

```
/home/user/repo/.libra/libra.db
```

## Structured Output (JSON examples)

**`get`:**

```json
{
  "command": "config",
  "data": {
    "key": "user.name",
    "value": "Jane Doe",
    "origin": "local"
  }
}
```

**`list`:**

```json
{
  "command": "config",
  "data": {
    "entries": [
      { "key": "user.name", "value": "Jane Doe", "origin": "local" },
      { "key": "user.email", "value": "jane@example.com", "origin": "global", "encrypted": false }
    ]
  }
}
```

## Secrets And Vault Entries

Sensitive keys are stored encrypted when they match Libra's sensitive-key rules, including:

- `vault.env.*`
- `*.privkey`
- API keys, tokens, passwords, and similar secret-looking keys

Examples:

```bash
libra config set vault.env.GEMINI_API_KEY
echo "$SECRET" | libra config set --stdin vault.env.GEMINI_API_KEY
libra config set --encrypt custom.api_token "secret"
libra config get vault.env.GEMINI_API_KEY
libra config get --reveal vault.env.GEMINI_API_KEY
libra config list --vault
```

`--reveal` is blocked for internal vault credentials such as `vault.roottoken_enc` and
`vault.ssh.<remote>.privkey`.

## Key Management

SSH keys are generated per remote and stored in config:

```bash
libra config generate-ssh-key --remote origin
libra config get vault.ssh.origin.pubkey
libra config list --ssh-keys
```

GPG public keys are exposed through config, while private signing material stays inside `vault.db`:

```bash
libra config generate-gpg-key
libra config generate-gpg-key --usage encrypt
libra config get vault.gpg.pubkey
libra config list --gpg-keys
```

Supported `--usage` values are `signing` and `encrypt`.

`libra config list --gpg-keys` reports, per entry: its usage, key type, `source` (`imported` or `generated`), fingerprint, signing key id, import time and the count of archived history keys — with secret material redacted (`vault.gpg.seckey_enc` reads back as `<REDACTED>`).

Existing OpenPGP keys can be imported from the GnuPG home or an armored file:

```bash
libra config import-gpg-key --list
libra config import-gpg-key --key ABCDEF...
libra config import-gpg-key --file my-key.asc --passphrase-file pass.txt
libra config export-gpg-key --fingerprint
libra config remove-gpg-key --force
```

The imported secret key is persisted encrypted (`vault.gpg.seckey_enc`) and redacted on every read path; `config get --reveal` refuses it. Signing **fails closed** when neither `vault.gpg.pubkey` nor `vault.gpg.generated_pubkey` is published: the command errors with a recovery hint instead of emitting an unsigned commit/tag. Signing selects the key recorded in `vault.gpg.signing_key_id`, verification uses a fixed allowlist of the active, generated, and historical public keys.

## Scope

- Default scope is local (`.libra/libra.db`)
- `--global` uses `<XDG_CONFIG_HOME or ~/.config>/libra/config.db` (a legacy `~/.libra/config.db` stays the active fallback until the first access migrates it)
- `--system` uses `/etc/libra/config.db` (override with `LIBRA_CONFIG_SYSTEM_DB`); lowest cascade precedence, writes usually need elevated privileges, and vault-encrypted secrets are rejected in this scope (see Design Rationale)

When an explicit scope (`--system`, `--global`) is requested:
- If the configuration store does not exist: `--get*` exits with code 1 (silent, no stderr; with `--default`, outputs default and exits 0), while `--list` exits with code 128 (`fatal: unable to read config file '<path>': No such file or directory`, `LBR-IO-001`).
- If the configuration store is unreadable (e.g. permission denied): `--get*` prints `warning: unable to access '<path>': Permission denied` to stderr and exits with code 1 (or default), while `--list` exits with code 128 (`fatal: unable to access '<path>': Permission denied`, `LBR-IO-001`).
- During cascaded reads (when no scope flag is passed), missing global/system stores and unreadable/unsupported system stores are skipped.

## Legacy `code.defaultProvider` Key

`code.defaultProvider` was the persisted provider selection for the removed
`libra code` command. The command's `--provider` resolution ladder and credential
detection were removed with the Code UI. Existing values remain as inert legacy
configuration data; Libra no longer reads this key to select a provider. The
generic `libra config get` and `unset` commands can still inspect or remove a
stored value. Setting the key does not configure external-agent capture; see
[agent.md](agent.md) for the current `libra agent` command.

## The `core.filemode` Key

`core.filemode` (read case-insensitively) controls how `add`,
`update-index <path>`, and `commit -a` record file modes when staging from the
working tree. Unset, it defaults to `true` on Unix and `false` elsewhere. With
`false`, re-staging an existing entry keeps the mode already recorded in the
index and a new path is recorded as `100644` (an executable working-tree file
does not become `100755`); `add --chmod=+x` and `update-index --cacheinfo`
carry an explicit mode and are unaffected. With `true` (the Unix default) a
mode-only worktree change — a tracked regular file whose owner-execute bit
differs from the index while its content is unchanged — is reported by
`status`, rendered by `diff`, staged by `add`/`commit -a`/`update-index
<path>`, and treated as a local modification by `stash push`; with `false`
those commands ignore mode-only differences while entry-type changes (for
example a regular file replaced by a symlink) stay visible. An invalid
boolean value fails `add`/`status` closed with `bad boolean config value
'<value>' for 'core.filemode'` before any index write, mirroring
`commit.verbose`.

```bash
libra config set core.filemode false
libra config get core.filemode
```

## The `core.symlinks` Key

`core.symlinks` controls how Git `120000` (symlink) tree entries are
materialized in the working tree. Unset, it defaults to `true` on Unix and
`false` on Windows and other non-Unix platforms. When `false`, checkout,
restore, and reset write the raw link target bytes as a regular file instead of
failing with an unsupported-symlink error, matching Git's
`core.symlinks=false` behavior. Invalid boolean values fail those commands
closed before they mutate the index or working tree.

```bash
libra config set core.symlinks false
libra config get core.symlinks
```

## The `protocol.version` Key

`protocol.version` selects the Git wire protocol version Libra negotiates over
smart HTTP. Unset it defaults to `2`: `info/refs` discovery and the
`git-upload-pack` request both send `Git-Protocol: version=2`, and a server that
answers with a protocol v2 capability advertisement is driven with the v2
`ls-refs` and `fetch` commands. A server that answers with a v0/v1 reference
advertisement is parsed by the legacy path, so mainstream v0 servers behave
exactly as before. Set it to `0` or `1` to force the legacy path — useful when
bisecting a protocol problem or when a proxy in front of the server mishandles
the `Git-Protocol` header. Values other than `0`, `1` or `2` print a warning and
keep the v2 default.

Push never negotiates v2: protocol v2 defines no `receive-pack` commands, so
`git-receive-pack` discovery and requests stay on v0/v1 regardless of this key.

```bash
libra config set protocol.version 0   # force the v0/v1 path
libra config get protocol.version
```

## Reserved `upgrade.*` Namespace

The auto-upgrade configuration is a reserved namespace stored in
`{LIBRA_HOME}/upgrade/settings.json` (default `~/.libra/upgrade/settings.json`;
override the base directory with the `LIBRA_HOME` environment variable — and
when `LIBRA_CONFIG_GLOBAL_DB` isolates the global config database, the
settings follow it to that database's directory), never in `config_kv`.
Only these single-value, `--global` operations are supported for
`upgrade.mode` and `upgrade.channel`:

| Operation | Behavior |
| --- | --- |
| `set --global upgrade.mode <v>` | Accepts `auto`/`manual`/`off` (case-insensitive); anything else is a usage error. Written atomically while preserving any stored `upgrade.channel`. |
| `get --global upgrade.mode` | Reads the stored mode; a missing file reads as `off`; a corrupt file is a hard error (`LBR-UPGRADE-001`). |
| `unset --global upgrade.mode` | Resets `mode` to `off` and **keeps** the file (preserving any stored `upgrade.channel`). |
| `set --global upgrade.channel <v>` | Accepts `stable`/`beta` (case-insensitive); anything else is a usage error. Written atomically to `settings.json` while preserving `upgrade.mode` (never written to `config_kv`). |
| `get --global upgrade.channel` | Reads the stored release channel; a missing or legacy file without `channel` reads as `stable`; a corrupt file is a hard error (`LBR-UPGRADE-001`). |
| `unset --global upgrade.channel` | Clears the explicit `channel` override (effective channel falls back to `stable`) while preserving `upgrade.mode`. |
| `list --global [--show-origin]` | Renders file-backed `upgrade.mode` (and `upgrade.channel` when explicitly set) with origin `file:{path}`. |

Every other spelling that could reach the namespace fails closed as a usage
error (`LBR-CLI-002`, exit 129): local/system/worktree/omitted scopes, `--add`,
`--get-all`, `--unset-all`, `--type` conversion, `--encrypt`/`--plaintext`/`--stdin`,
`--remove-section`/`--rename-section`, `--default`, combinations of multiple
action spellings, padded key/value spellings (no whitespace normalization),
unknown `upgrade.*` keys, and `--get-regexp` patterns that can match
`upgrade.mode`. `config import` skips `upgrade.*` entries with a warning;
`list` and `--get-regexp` patterns that do not match `upgrade.mode` suppress
any stale `upgrade.*` rows found in the config database (projecting the
file-backed `upgrade.channel` entry when matching and explicitly set) so the
settings file stays the single source of truth.

If `{LIBRA_HOME}/upgrade/settings.json` is unreadable or corrupt
(`LBR-UPGRADE-001`), keep the file and current installation unchanged. Confirm
the original installation and settings sources, then ask a trusted Libra support
channel for a separately approved recovery. No install command is published for
this error. Do not rewrite, regenerate, or delete the file to clear it.

Resolution order for runtime config-backed environment variables is:

1. CLI arguments
2. Local config (`vault.env.<NAME>`)
3. Global config (`vault.env.<NAME>`)
4. Process environment variables

If no Vault entry or process environment variable supplies a required API key,
Libra reports the missing key and asks you to set `vault.env.<NAME>` or export
`<NAME>`.

## Design Rationale (Why different from Git/jj)

### Why SQLite instead of text files?

Git uses INI-format text files; jj uses TOML. Libra uses SQLite because:

1. **Transactional writes.** SQLite provides ACID guarantees. A crash mid-write cannot corrupt the configuration, unlike a partially-written text file. This is critical when multiple AI agents may write config concurrently.
2. **Structured queries.** Multi-valued keys, prefix searches, and regex matching are SQL queries rather than text parsing. This eliminates an entire class of escaping and parsing bugs.
3. **Integrated encryption.** Vault-encrypted values are stored as encrypted blobs alongside plaintext values in the same table. A text file format would need a separate encryption layer or inline encoding scheme.

### Why vault encryption?

Git stores configurations in plaintext INI files, which is inherently insecure for storing API keys, access tokens, and SSH/GPG private keys. Libra integrates Vault-backed encrypted storage natively. Sensitive keys (like `vault.env.*`, `*.privkey`, or keys containing substrings like `secret`/`token`) are automatically encrypted at rest using AES-256-GCM in both local and global scopes. This eliminates the "redacted in CLI but plaintext on disk" false sense of security, allowing developers to safely store environment overrides directly within the configuration.

### Why does `--system` reject vault-encrypted secrets?

`--system` reads and writes plain system-wide config at `/etc/libra/config.db` (override with `LIBRA_CONFIG_SYSTEM_DB`), at the lowest cascade precedence — like Git's `/etc/gitconfig`. Writing it usually requires elevated privileges, and a present-but-unreadable system DB is skipped during cascade reads rather than crashing other users' commands.

What it deliberately does **not** support is the vault: storing encrypted secrets (`vault.*` keys or `--encrypt` values) in the system scope is rejected with a usage error. In a multi-user OS environment, a system-level unseal key under root-owned `/etc/libra` would either be unreadable to regular users (breaking decryption) or world-readable (defeating the encryption). System-wide *secrets* should be handled at the OS/environment level; Libra keeps the vault to `--global` (user-level) and `--local` (repository) scopes.

### How does `config edit` stay safe on SQLite?

Libra exports the scope to a private `0600` Git-format temporary file and parses the edited text before touching the database. Only keys whose value list actually changed are rewritten; unchanged keys are left alone, and encrypted entries are shown as commented read-only `<REDACTED>` placeholders whose removal or edit is ignored. A parse failure writes nothing and reports the kept temporary path. For scripted changes, `set`, `--add`, `unset`, and `list` remain the precise interface.

### Why built-in SSH/GPG key management?

Instead of scattering SSH private keys as plaintext files on the filesystem, Libra stores them encrypted inside the config vault (`vault.ssh.<remote>.privkey`). When an SSH transport is invoked, the key is dynamically decrypted to a temporary file (`chmod 600`), passed to the SSH client, and deleted immediately afterward. GPG private keys are managed exclusively by the vault's internal PKI engine and are never exported to the filesystem.

### Why subcommand style as the primary interface?

Git uses `git config key value` (implicit set) and `git config key` (implicit get), which is ambiguous: `git config foo` could be a get or an incomplete set. Libra follows jj's lead by requiring explicit subcommands (`set`, `get`, `list`, `unset`). The Git-compatible flag style (`--get`, `-l`, etc.) is preserved as hidden aliases for migration, but the subcommand style is the documented interface because it is unambiguous, discoverable via `--help`, and easier for AI agents to generate correctly.

### Why `--default` instead of exit-code differentiation?

Git exits with code 1 when a key is not found, which is indistinguishable from other errors in scripts. Libra's `--default` flag provides an explicit fallback value, allowing scripts and agents to handle missing keys without error-code parsing.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Git | jj | Libra |
|---------|-----|-----|-------|
| Implicit set | `git config key val` | No (requires `set`) | `libra config set key val` plus compatible `libra config key val` |
| Subcommand style | No | Yes (`set/get/list/edit/path`) | Yes (`set/get/list/unset/import/path`) |
| Get value | `git config key` | `jj config get key` | `libra config get key` |
| List | `git config -l` | `jj config list` | `libra config list` |
| Edit in editor | `git config -e` | `jj config edit` | `libra config edit` / `-e` / `--edit` |
| Regex search | `git config --get-regexp` | No | `libra config get --regexp` |
| Show origin | `git config --show-origin` | No | `libra config list --show-origin` |
| Type coercion | `--type=bool\|int\|path` | No (TOML types) | `--type=bool\|int\|path` + `--bool`/`--int`/`--path` (canonicalize on both read and set) |
| Default fallback | `--default value` | No | `--default value` |
| Null-delimited | `-z` | No | `-z` / `--null` (`value\0` for get/get-all; `key\nvalue\0` for `--get-regexp`/`--list`; `key\0` with `--name-only`) |
| Rename/remove section | Yes | No | `--remove-section` / `--rename-section` (Git section/subsection semantics; rename refuses an existing destination) |
| JSON output | No | No | **`--json`** |
| Secret redaction | No | No | **Auto-detect** |
| Import from Git | N/A | N/A | **`libra config import`** |
| Vault encryption | No | No | **AES-256-GCM (local/global only; rejected in system scope)** |
| Env var vault | No | No | **`vault.env.*`** |
| SSH key per remote | No | No | **`generate-ssh-key --remote`** |
| GPG key generation | No | No | **`generate-gpg-key`** |
| Env var resolution | No fallback | No fallback | **CLI -> env -> repo -> global** |
| Config file path | N/A | `jj config path` | **`libra config path`** |
| Conditional config | `includeIf` | `[[when]]` blocks | Not supported |
| Worktree scope | `--worktree` | `--workspace` | **`--worktree`** |
| Arbitrary file | `--file <path>` | No | **`--file <path>` / `-f <path>`** (read/write Git-format files; `--file -` reads stdin) |
| Storage format | INI text files | TOML text files | **SQLite + vault** |
| Scopes | system/global/local/worktree | user/repo/workspace | **system/global/local/worktree** (system: plain config only, no vault) |
| Name-only listing | `--name-only` | No | **`--name-only`** |
| Multi-value add | `--add` | No | **`set --add`** |
| Stdin input | No | No | **`set --stdin`** |
| Force encrypt | No | No | **`set --encrypt`** |
| Force plaintext | No | No | **`set --plaintext`** |

## Error Handling

| Code | Condition | Hint |
|------|-----------|------|
| `LBR-REPO-001` | Not inside a libra repository (for local scope) | Initialize with `libra init` or use `--global` |
| `LBR-CLI-002` | Vault-encrypted secret (`vault.*`/`--encrypt`) in `--system` scope | Use `--global` or `--local` for vault secrets |
| `LBR-CLI-003` | Key not found and no `--default` provided | Check key name with `libra config list` |
| `LBR-IO-001` | Failed to read config database | Check file permissions on `.libra/libra.db` |
| `LBR-IO-001` | Explicit scope config store missing or unreadable (`--system --list`, `--global --list`) | Check file existence and permissions on configuration database |
| `LBR-IO-002` | Failed to write config database | Check file permissions and disk space |

## Compatibility Notes

- `libra vault` has been removed. Use `libra config generate-ssh-key`,
  `libra config generate-gpg-key`, and `libra config get vault.*` instead.
- `libra config edit` / `-e` / `--edit` exports the scope to a Git-format temporary file, validates it, and writes back changed entries only.
- Old repositories may still contain legacy `vault.gpg_pubkey` entries; new writes use
  `vault.gpg.pubkey`.

## HTTP proxy and TLS configuration

HTTPS and LFS requests honor three Git-compatible transport keys from the normal
config cascade (`-c` override > worktree > local > global > system):
`http.proxy` (HTTP proxy URL; empty disables proxying; loopback hosts always
bypass), `http.sslVerify=false` (disable TLS certificate verification), and
`http.sslCAInfo` (PEM bundle of additional trusted root certificates, with
`~`/`~/`/`~\` expanded through `HOME`, `USERPROFILE`, and the platform home).
Invalid or unreadable values emit a warning and fall back to the default
transport. See [fetch — HTTP proxy and TLS configuration](fetch.md#http-proxy-and-tls-configuration).

## SSH authentication and captured diagnostics

SSH transport uses `GIT_SSH_COMMAND` (command plus arguments) when set, then
`GIT_SSH` (executable path only), then `ssh` from `PATH`; the Libra-specific
`LIBRA_SSH_COMMAND` override takes precedence over all three. Commands are split
with host command-line rules and executed without an intermediate shell. Tilde
paths (`~`, `~/`, `~\`) expand through `HOME`, then `USERPROFILE`, then the
platform home directory on Windows.

Libra invokes SSH with `BatchMode=yes` for non-interactive, non-TTY, JSON and
machine callers. In a human terminal with an effective `ask` policy
(`ssh.strictHostKeyChecking` unset or `ask`), a first connection to an unknown
SSH host shows a Git-compatible fingerprint confirmation prompt; accepting it
writes the host key to your OpenSSH known-hosts destination and the original
command continues, while rejecting, EOF or a changed host key fails closed.
Libra never prompts for a private-key passphrase - load or unlock an encrypted
key in `ssh-agent` before retrying. For host trust, verify the fingerprint
through a trusted provider console or another trusted channel before manually
updating `~/.ssh/known_hosts`, or make a separate interactive SSH connection and
compare the displayed fingerprint. For example, `ssh -T git@github.com` uses
GitHub; use the actual repository SSH user, host and port. Do not accept a
fingerprint that has not been verified.

`ssh.strictHostKeyChecking` retains its existing `ask`, `yes`, `accept-new` and
`no` values. The effective policy is resolved in precedence order: a non-empty
`LIBRA_SSH_STRICT_HOST_KEY_CHECKING` environment variable, then local
`ssh.strictHostKeyChecking`, then global, then system, then the default `ask`.
This cascade means a first `clone` outside any repository can adopt an explicit
global or system policy without being forced into the default `ask`.
`ask` leaves that SSH option to the user's SSH configuration;
`BatchMode=yes` still prevents interactive decisions. Explicit values are
forwarded to SSH. Choose a host-trust policy appropriate to your repository.

SSH stderr is always captured, including in terminal sessions. It is drained
from process startup, retaining at most 64 KiB while counting and hashing the
remaining bytes. User-facing errors contain fixed text and a local exit status
when available. Raw remote stderr is neither printed nor logged. Debug diagnostics
contain only the status, total and retained byte counts, and a SHA-256 digest of
the collected stream. Failed or cancelled collection may prevent these metadata
from being reported; no completed digest is claimed in that case. Hashing work
is proportional to the number of bytes drained.

SSH reference advertisements and receive-pack responses each have a 16 MiB
aggregate limit. An oversized advertisement fails with `LBR-NET-001` and guidance
to use the repository’s HTTPS URL if available, or ask its maintainer to reduce refs. An oversized push response fails with `LBR-NET-001`
and guidance to push fewer refs; it is not accepted as a truncated success.
These limits can affect repositories with very large ref sets or updates. The
streamed fetch pack is not subject to this cap. A failed push response does not
prove that the server rolled back its refs: inspect the remote state before
retrying. Existing IO timeouts still apply.

After a complete discovery advertisement, Libra allows up to 100 milliseconds
for SSH to exit before requesting termination, within a two-second total
cleanup deadline. Captured-output tasks are cancelled when their owner exits or
their deadline expires, including when a descendant keeps a pipe open.

### GitHub SSH over port 443

Some networks block, reset or throttle SSH on port 22. GitHub serves the same
SSH endpoint on `ssh.github.com` port 443, and OpenSSH can route `github.com`
there through `~/.ssh/config`.

When a `github.com` SSH connection is closed, refused or times out before Git
negotiation, Libra offers to set that up for you. It shows the exact block and
the file it will edit, and waits for `yes` or `no`:

```text
Host github.com
    Hostname ssh.github.com
    Port 443
    User git
```

On `yes`, Libra appends the block to `~/.ssh/config` (creating the file with
mode `0600` when it is missing), confirms with `ssh -G` that the new route is in
effect, and retries the connection once. If an earlier entry in your SSH
configuration overrides the block, Libra removes it again and leaves the file
as it was. Because OpenSSH verifies the new endpoint under its own known-hosts
entry (`[ssh.github.com]:443`), the first connection may then show the host-key
confirmation described above.

The offer is made only when all of the following hold:

- the command runs in a human terminal (never for `--json`, `--machine`,
  non-TTY or piped invocations);
- the remote URL targets `github.com` on the default SSH port;
- `ssh -G` reports that `github.com` still resolves to `github.com` port 22,
  so an existing `Hostname`, `Port` or host alias of yours is never touched.

It is asked at most once per command. Answering `no`, or pressing Enter,
changes nothing and the original error is reported. To undo the change later,
delete the block from `~/.ssh/config`.

### SSH host identity and diagnostic collection

SSH host identity changes retain a distinct fixed warning: the change may
indicate interception or legitimate key rotation. Verify the new fingerprint
through a trusted channel before replacing an existing known_hosts entry; do not
bypass host-key checking. Unknown and changed host keys both use LBR-NET-001,
but their fixed messages and guidance differ.

A stderr collection timeout does not by itself discard complete protocol output
and an observed local exit status. Non-zero exit status and primary read errors
still fail the operation. Unavailable diagnostics produce only a fixed debug
notice, without fabricated empty-stream counts or digests. Stdout collection or
process-wait failures retain their normal error handling.

### SSH limits and host-classification boundaries

These fixed 16 MiB advertisement and receive-pack response limits apply only to
Libra's SSH transport. The HTTPS and Git transports do not impose this particular
cap. If the server provides an HTTPS endpoint, use its HTTPS remote URL when an
SSH advertisement exceeds the cap; this does not require a read-only user to
change the server's refs. Otherwise, ask the repository maintainer to reduce the
advertised ref set. The streamed fetch pack remains outside this aggregate cap.

Host-trust classification requires an incomplete first header with no stdout
bytes observed, local exit 255 and a recognized retained stderr pattern. Once
any stdout byte arrives, including a partial header, host-like stderr cannot
select host-specific guidance. Failures after a complete advertisement retain
fixed generic diagnostics. The pre-advertisement pattern remains a diagnostic
heuristic, not fingerprint verification.

A successful discovery whose child waits for a request normally incurs the full
100 ms native-exit observation window, once per discovery operation. This is
separate from the two-second direct-child cleanup budget; no benchmark or
arbitrary-descendant cleanup guarantee is implied.

pattern unset with no match exits 5.

value pattern replaces one matching value.

invalid set pattern exits 6.

replace-all refuses upgrade.mode.

bool-or-str shortcut matches the type value.

conflicting type switches exit 129.

config --file - reads stdin.

section subcommands match the legacy flags.

path and default stay compatible.

config list matches unscoped list.

config --file reads a git-style file.

regexp no-match exits 1 with empty stdout.

single unset of multiple matches exits 5.

invalid get pattern exits 6.

get value pattern miss exits 1.

nul list records use key newline value nul.

multiline values stay literal and secrets stay redacted.

cascade get skips an unreadable system store.

missing global store follows the recorded git result.

corrupt config stores keep the migration classification.

replace-all rewrites every matching value.

color list and json emit ansi.

expiry-date shortcut matches the type value.

an existing config lock fails with no write.

file writes reject vault options.

edit temp files are mode 0600.

a syntax error in an edit keeps the temp path.

edit placeholders do not change encrypted entries.

edit uses core.editor and fails closed without one.

config unset subcommand matches legacy unset.

config list subcommand matches the legacy flags.

config get without a section exits 1.

missing key get exits 1.

fixed-value unset without a pattern exits 129.

json envelope mirrors the no-section exit.

name-only prints keys.

fixed-value get matches the whole value.

encrypted get stays redacted.

explicit scope list prints one scope.

missing system list exits 128.

unreadable system get exits 1.

fixed-value set replaces the literal value.

upstream replace cases pass.

upstream color get and set pass.

invalid colors fail and do not store.

absolute expiry dates match git timestamps.

upstream expiry get and list pass.

config file read exit-code exception.

edit refuses stdin and blobs.

edit does not export upgrade.mode.

upstream file-write cases match git bytes.

list json keeps order and adds scope.

upstream list and regexp cases pass.

invalid unset pattern exits 6.

invalid key without a section writes nothing.

encrypted unset matches plaintext.

removed_count equals deleted values.

config unrecognized type exit-code exception.

bool-or-int canonicalizes ints and booleans.

replace-all with the wrong arity exits 129.

file reads keep file order.

file and another source together exit 129.

writing stdin or a blob fails.

config blob read resolves a revision.

file origin labels distinguish file blob and stdin.

get prints the last value matching the pattern.

edit imports a changed temp file in one transaction.

config set subcommand matches the legacy write.

fatal: unrecognized --type argument.

bool-or-str and bool-or-int preserve and canonicalize.

type=expiry-date prints a unix timestamp.

config --file writes through a lock and rename.

invalid key pattern exits 6.

key without a section exits 1.

missing key get-all exits 1.

key without a section exits 1 or 2.

regexp success lists matches.

show-origin list honors the selected scope.

show-origin quotes paths and marks command-line defaults.

upstream show-origin cases pass.

upstream show-scope cases pass.

expiry special words match the recorded git result.

cannot overwrite multiple values with a single value.

multi-value overwrite is a conflict.

extended upstream replace cases pass.

get-regexp prints key space value in insertion order.

validation JSON envelope keeps the overridden exit code.

get --default prints the default when the pattern misses.

show-origin prefixes file colon and a TAB.

show-scope prints the scope name and a TAB.

missing key unset exits 5.

upgrade.mode origin is file colon and the settings path.

config --file does not follow include or includeIf.

git config syntax parses like git.

file mutations match git bytes.

unset-all deletes only matching values.

config unset missing key exits 5.

scoped regexp keeps upgrade.mode fail-closed only for global.

already compatible config surface still passes.

type=color prints an ANSI sequence.

config get --value matches the legacy value pattern.

legacy and subcommand config entries match.

explicit system list on a missing store exits 128.

Repository format validation applies to commands that open the repository, but `config` itself is exempt so `core.repositoryformatversion` and `extensions.*` can be repaired.


## Wave AC Configuration Keys

- `advice.checkoutAmbiguousRemoteBranchName` (`CFP-05`): controls `hint:` advice when `checkout`/`switch` remote-tracking DWIM matches multiple remotes.
- `blame.showEmail` (`CSN-01`): default for showing author email in `libra blame` (overridden by `-e`/`--show-email` and `--no-show-email`).
- `core.hooksPath` (`CSN-06`): sandboxed hook directory override (`core.hooksPath` -> `.libra/hooks` -> `.git/hooks`; supports relative, absolute, and `~/` paths; empty value disables hooks without fallback).
- `log.showSignature` (`CSN-10`): default signature verification display for `libra log` and `libra show` (overridden by `--show-signature`/`--no-show-signature`).
- `diff.renames=copies|copy` (`DFP-09`), `core.whitespace` (`tab-in-indent` + `indent-with-non-tab` conflict exit 128; `incomplete-line`/`-incomplete-line`; `DFP-14`/`16`), `color.branch.{upstream,plain}` + `color.branch` > `color.ui` (`RBT-06`), and `core.pager` precedence (`LSD-11`).
## Wave AE Notes (`GIC-16`)

- Validates `extensions.objectformat` (matching `core.objectformat` and known hash formats) and `extensions.refstorage` (`files` accepted; `reftable` and unknown values rejected) at write time while keeping `config` able to repair invalid repository extension keys (`TC-1706`).

## Wave AG Notes (`LSD-07`, `LSD-08`)

- **Valueless config keys (`LSD-07` / `#950`, `LSD-08` / `#951`)**: supports valueless config entries across root `-c <key>`, `--file`, SQLite, and Redb storage backends; boolean readers treat valueless keys as implicit `true` (including `log.decorate` -> `short`), while string-requiring keys like `log.excludeDecoration` surface Git's exact `missing value` diagnostic.

## Wave AH Notes (`GIC-02`, `GIC-15`)

- **Bounded `-c include.path` & `includeIf` (`GIC-02` / `#557`)**: evaluates `-c include.path` and `includeIf.{onbranch,gitdir,gitdir/i}` with depth cap 10, cycle guard, and 1 MiB file cap (`TC-1703`).
- **`DEFER-CFG-02` & `-c` reader closeout (`GIC-02` / `#557`)**: `-c` overrides compose across `config --get-all`, `--get-regexp`, `--list`, and `value-pattern` queries; wires `trailer.*`, `diff.indentHeuristic`, `core.quotePath`, `repack.writeBitmaps`, `status.displayCommentPrefix`, `core.logAllRefUpdates`, `advice.amWorkDir`/`advice.mergeConflict`, and `transfer.hideRefs`.
- **Shell aliases & Git-layout `[alias]` fallback (`GIC-15` / `#945`)**: executes `!`-prefixed `alias.<name>` commands at repo toplevel with `GIT_PREFIX`, argument forwarding, exit-code propagation, and `trace: run_command:` tracing, and reads Git-layout `[alias]` sections read-only (`.git/config`, bare `config`, `GIT_DIR/config`, `GIT_CONFIG_GLOBAL`, `~/.gitconfig`, XDG git config) when absent from Libra DB config.
