# `libra submodule`

Initialize, update, and inspect nested repositories tracked as `0o160000` gitlinks and `.gitmodules` entries.

## Synopsis

```bash
libra submodule [--quiet] [--cached]
libra submodule status [--cached] [--recursive] [<PATH>...]
libra submodule add [-b <BRANCH>] [-f] [--name <NAME>] [--reference <REPO>] [--depth <DEPTH>] [--dissociate] [-q] <REPOSITORY> [<PATH>]
libra submodule init [-q] [<PATH>...]
libra submodule update [--init] [--recursive] [--remote] [-N|--no-fetch] [--[no-]recommend-shallow] [-f] [--checkout|--rebase|--merge] [--reference <REPO>] [--dissociate] [--depth <DEPTH>] [-j <N>] [-q] [<PATH>...]
libra submodule deinit [-f] [--all] [-q] [<PATH>...]
libra submodule foreach [--recursive] [-q] <COMMAND>...
libra submodule sync [--recursive] [-q] [<PATH>...]
libra submodule set-url [-q] <PATH> <NEWURL>
libra submodule set-branch [-b <BRANCH> | -d] [-q] <PATH>
libra submodule summary [--cached] [--files] [-n <N>] [<COMMIT_OR_PATH>...]
libra submodule absorbgitdirs [<PATH>...]
```

## Description

`libra submodule` manages Git-compatible submodules inside a Libra superproject on both SQLite and Redb storage backends:

- Reads and writes `.gitmodules` entries (`submodule.<name>.path`, `url`, `branch`, `shallow`, `update`) and mirrors active registrations into local repository config.
- Records submodule commits in the superproject index as `0o160000` gitlink entries and stores absorbed submodule metadata under `<superproject-gitdir>/modules/<name>/` linked via a `gitdir:` pointer file.
- Honors shallow recommendations (`submodule.<name>.shallow = true` with `--recommend-shallow` / `--no-recommend-shallow`) and works together with [`libra clone`](clone.md) (`--recurse-submodules`, `--shallow-submodules`, `--remote-submodules`, `--also-filter-submodules`, `-j`).
- When invoked with no subcommand, defaults to `libra submodule status`.

Related commands: [`libra clone`](clone.md), [`libra status`](status.md), and [`libra update-index`](update-index.md).

## Subcommands & Options

### Top-Level Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `--quiet` | `-q` | Suppress informational progress messages | Off |
| `--cached` | | Show commits recorded in the superproject index rather than submodule `HEAD` (when defaulting to `status`) | Off |
| `--json` | `-J` | Emit structured JSON output | Off |
| `--machine` | | Emit compact single-line NDJSON output | Off |

### `status`

Show the status of registered submodules (`-` uninitialized, `+` checked-out commit differs from superproject index, ` ` clean, `U` merge conflict).

| Flag | Description |
|------|-------------|
| `--cached` | Display index gitlink commit instead of submodule `HEAD` |
| `--recursive` | Traverse nested submodules recursively |
| `<PATH>...` | Restrict inspection to matching submodule paths |

### `add`

Clone `<REPOSITORY>` into `<PATH>` (defaulting to the repository basename), register it in `.gitmodules` and local config, and stage `.gitmodules` plus the `0o160000` gitlink entry.

| Flag | Short | Description |
|------|-------|-------------|
| `--branch <BRANCH>` | `-b` | Record `submodule.<name>.branch` and check out `<BRANCH>` |
| `--force` | `-f` | Allow adding an ignored or already-present submodule path |
| `--name <NAME>` | | Set the logical submodule name instead of defaulting to `<PATH>` |
| `--reference <REPO>` | | Borrow objects from a reference repository during clone |
| `--depth <DEPTH>` | | Create a shallow submodule clone truncated to `<DEPTH>` commits |
| `--dissociate` | | Dissociate from `--reference` after cloning |
| `--quiet` | `-q` | Suppress informational output |

### `init`

Copy missing `submodule.<name>.url` / `active` settings from `.gitmodules` into local repository config for `[<PATH>...]`.

### `update`

Update registered submodules to match the superproject gitlink commit (or remote branch tip with `--remote`).

| Flag | Short | Description |
|------|-------|-------------|
| `--init` | | Initialize uninitialized submodules before updating |
| `--recursive` | | Update nested submodules recursively |
| `--remote` | | Fetch and integrate each submodule's configured remote tracking branch |
| `--no-fetch` | `-N` | Do not fetch new objects from the remote |
| `--recommend-shallow` / `--no-recommend-shallow` | | Honor or ignore `submodule.<name>.shallow` recommendations |
| `--force` | `-f` | Discard local submodule worktree changes when updating |
| `--checkout` / `--rebase` / `--merge` | | Select integration strategy |
| `--reference <REPO>` / `--dissociate` | | Borrow objects from `<REPO>` (and optionally dissociate) |
| `--depth <DEPTH>` | | Limit submodule clone/fetch depth |
| `--jobs <N>` | `-j` | Maximum concurrent submodule updates |
| `--quiet` | `-q` | Suppress informational output |

### `deinit`

Unregister submodules from local config and remove their working trees (`-f`/`--force` for modified trees, `--all` for all submodules).

### `foreach`

Run `<COMMAND>...` in each populated submodule (optionally `--recursive`), exporting `$name`, `$sm_path`, `$displaypath`, `$sha1`, and `$toplevel`.

### `sync`

Synchronize each submodule's `remote.<origin>.url` and local config from `.gitmodules` (optionally `--recursive`).

### `set-url`

Update the URL of `<PATH>` in `.gitmodules` and synchronize local config (`libra submodule set-url <PATH> <NEWURL>`).

### `set-branch`

Set (`-b`/`--branch <BRANCH>`) or clear (`-d`/`--default`) `submodule.<name>.branch` in `.gitmodules`.

### `summary`

Summarize gitlink commit changes between a commit (default `HEAD`) and the index (`--cached`) or working tree (`--files`), optionally bounded by `-n`/`--summary-limit <N>`.

### `absorbgitdirs`

Move embedded submodule `.libra` directories into the superproject's `modules/` directory and replace them with `gitdir:` pointer files.

## Examples

```bash
libra submodule add https://example.com/lib.git libs/lib     # Add and stage a submodule
libra submodule status --recursive                           # Inspect nested submodule states
libra submodule update --init --recursive                    # Initialize and populate submodules
libra submodule update --remote --merge                      # Advance submodules to tracked remote tips
libra submodule foreach --recursive 'echo $name $sm_path'    # Run a command in every submodule
libra submodule set-url libs/lib https://example.com/new.git # Update submodule URL and sync
libra submodule absorbgitdirs                                # Move embedded .libra dirs into modules/
libra submodule deinit -f libs/lib                           # Unregister and clear a submodule worktree
libra --json submodule status                                # Emit structured JSON status
```

## Structured Output

With `--json` or `--machine`, `submodule status` emits:

```json
{
  "ok": true,
  "command": "submodule",
  "data": {
    "subcommand": "status",
    "submodules": [
      {
        "state": " ",
        "oid": "0123456789abcdef0123456789abcdef01234567",
        "path": "libs/lib",
        "describe": "heads/main"
      }
    ]
  }
}
```

Other subcommands emit `{ "ok": true, "command": "submodule", "data": { "subcommand": "<name>", ... } }`.

## Compatibility

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Core subcommands (`status`, `add`, `init`, `update`, `deinit`, `foreach`, `sync`, `set-url`, `set-branch`, `summary`, `absorbgitdirs`) | Supported | Supported | N/A |
| `.gitmodules` & `0o160000` gitlinks | Supported | Supported | N/A |
| Shallow recommendations (`--[no-]recommend-shallow`) | Supported | Supported | N/A |
| `clone --recurse-submodules` / `--shallow-submodules` / `--remote-submodules` / `--also-filter-submodules` / `-j` | Supported | Supported | N/A |
| `grep --recurse-submodules` content search | Deferred (`DEFER-SM-03`) | Supported | N/A |
| Structured JSON output | `--json` / `--machine` | N/A | N/A |

## Exit Codes & Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Operation succeeded | — | `0` |
| Outside a Libra repository | `LBR-REPO-001` | `128` |
| Invalid arguments or unknown submodule path | `LBR-CLI-002` / `LBR-CLI-003` | `129` / `128` |
| Dirty submodule without `--force` or merge conflict | `LBR-CONFLICT-001` / `LBR-CONFLICT-002` | `128` |
| Network, transport, or filesystem I/O error | `LBR-NET-001` / `LBR-IO-001` / `LBR-IO-002` | `128` |
