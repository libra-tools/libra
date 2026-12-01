# `libra receive-pack`

Hidden Git wire protocol v0/v1 stdio plumbing server for receiving pushed packs and updating references (with optional `--namespace` / `GIT_NAMESPACE` isolation).

## Synopsis

```sh
libra [--namespace=<path>] receive-pack <directory>
```

## Description

`libra receive-pack` is a hidden plumbing command that implements Git's stdio receive-pack protocol v0/v1 for local and `ext::` push transports. When `--namespace` or `GIT_NAMESPACE` is active, receive-pack applies namespace ref updates through report-status into the repository's `namespace_reference` table (SQLite) while advertising and reporting unprefixed client refnames (`refs/heads/...`, `refs/tags/...`).

Supported capabilities and failure boundaries:

- Advertises `report-status delete-refs object-format=<kind>` and omits `atomic`; unadvertised capabilities requested by the client are rejected before any pack or reference write.
- Resolves `--namespace` over `GIT_NAMESPACE` (with `--namespace=""` clearing `GIT_NAMESPACE`) before emitting wire output or opening repository storage.
- Validates and indexes received packs into `objects/pack/` under `PackInstallLock` before mutating references, verifies target objects exist, and applies single-ref compare-and-swap (CAS) updates.
- Supports immediate EOF or an empty flush packet after ref advertisement as a read-only discovery pass.
- Bounds single pkt-lines (65,520 bytes), command sections (16 MiB / 10,000 commands), and pack streams (1 GiB).

## Options

- `--namespace=<path>`: Global hidden namespace override (`--namespace=""` clears `GIT_NAMESPACE`).
- `<directory>`: Target Libra repository path (working tree or `.libra` storage directory).

## Examples

```sh
# Run hidden receive-pack against a local repository for a specific namespace
libra --namespace=team-a receive-pack /path/to/repo

# Use GIT_NAMESPACE from the environment for stdio discovery or push
GIT_NAMESPACE=foo/bar libra receive-pack /path/to/repo
```
