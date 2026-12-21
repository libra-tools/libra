# `libra version`

Print Libra's version identity and, optionally, the stable defaults consumed by Git compatibility tooling.

## Synopsis

```
libra version [--build-options]
```

The command works both inside and outside a repository. It reads no repository, configuration, object database, index, or working tree.

## Description

Without options, `version` prints the same identity line as `libra -V`:

```
libra <CARGO_PKG_VERSION>
```

With `--build-options`, it prints that identity line followed by two stable key/value lines:

```
libra <CARGO_PKG_VERSION>
default-hash: sha1
default-ref-storage-format: files
```

These keys allow upstream Git `test-lib.sh` to discover the binary's defaults. `default-ref-storage-format: files` declares the Git-compatible logical reference format; it is not the name of Libra's SQLite or Redb storage backend. `default-hash: sha1` does not claim dual-hash negotiation or `compatObjectFormat` interoperability.

The existing root flags are unchanged: `libra -V` prints the identity line, while `libra --version` also prints Libra's channel/storage information.

## Options

| Option | Description |
|--------|-------------|
| `--build-options` | Append the stable `default-hash` and `default-ref-storage-format` lines. |

No version-specific structured JSON schema is introduced by this text compatibility surface.

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Version output was written successfully. |
| `129` | An unknown option or unexpected positional argument was supplied (`LBR-CLI-002`). |

## Examples

```bash
libra version
libra version --build-options

# Parse the defaults using the same line-oriented contract as upstream test-lib.sh.
libra version --build-options | sed -ne 's/^default-hash: //p'
libra version --build-options | sed -ne 's/^default-ref-storage-format: //p'
```

## Git compatibility

Git exposes `git version [--build-options]`. Libra supports the version query and the two stable default keys required by its pinned upstream test harness, but does not claim to reproduce Git's complete platform, dependency, shell-path, CPU, or build-commit metadata block.
