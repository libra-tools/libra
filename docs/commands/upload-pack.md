# `libra upload-pack`

Hidden Git wire protocol v0/v1 stdio plumbing server for advertising references and serving packs (with optional `--namespace` / `GIT_NAMESPACE` isolation).

## Synopsis

```sh
libra [--namespace=<path>] upload-pack <directory>
```

## Description

`libra upload-pack` is a hidden read-only plumbing command that implements Git's stdio upload-pack protocol v0/v1 for local and `ext::` fetch / `ls-remote` transports.

Supported capabilities and failure boundaries:

- Resolves `--namespace` over `GIT_NAMESPACE` (with `--namespace=""` clearing `GIT_NAMESPACE`) before emitting wire output or opening repository storage.
- When a namespace is active, advertises only references stored in that namespace with the `refs/namespaces/<ns>/` prefix stripped (plus `<ref>^{}` peeled lines for annotated tags), and emits `<zero> capabilities^{}\0<caps>\n` when the namespace has no references.
- When no namespace is active (or `--namespace=""`), advertises `HEAD` (with `symref=HEAD:<target>` when symbolic), default refs (`refs/heads/*`, `refs/remotes/*`, `refs/tags/*`), and all namespaced refs from `namespace_reference` with their full `refs/namespaces/<ns>/<ref>` names.
- Advertises `multi_ack multi_ack_detailed side-band side-band-64k ofs-delta no-progress include-tag object-format=<kind> agent=libra/<version>`, plus `filter` only when `uploadpack.allowfilter` is enabled (`true`).
- Enforces Git-compatible filter policies across both SQLite and Redb backends (`R261209-02` / `#686`): `uploadpack.allowfilter` (must be `true` to negotiate `filter`), `uploadpackfilter.allow` (default allow/deny fallback), per-type `uploadpackfilter.<type>.allow` (`blob:none`, `blob:limit`, `tree`, `object:type`, `sparse:oid`, `combine`), and `uploadpackfilter.tree.maxDepth`; disabled or over-depth filter requests are rejected with an `ERR <msg>\n` pkt-line.
- Supports immediate EOF or an empty flush packet (`0000`) after advertisement as a read-only discovery pass.
- Bounds single pkt-lines (65,520 bytes), `want` count (10,000), `have` count (100,000), request section size (16 MiB), and negotiation rounds (256), rejects wants outside the active namespace and malformed requests without writing non-protocol text to stdout, and streams pack output without unbounded memory buffering.

## Options

- `--namespace=<path>`: Global hidden namespace override (`--namespace=""` clears `GIT_NAMESPACE`).
- `<directory>`: Target Libra repository path (working tree or `.libra` storage directory).

## Examples

```sh
# Run hidden upload-pack against a local repository for a specific namespace
libra --namespace=team-a upload-pack /path/to/repo

# Use GIT_NAMESPACE from the environment for stdio discovery or fetch
GIT_NAMESPACE=foo/bar libra upload-pack /path/to/repo
```
