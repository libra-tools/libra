# `libra multi-pack-index`

Write a Git-compatible Multi-Pack Index (`objects/pack/multi-pack-index`) for existing pack index files.

## Synopsis

```sh
libra multi-pack-index [--object-dir <dir>] write
```

## Description

multi-pack-index write creates pack/multi-pack-index

`libra multi-pack-index` is a hidden plumbing command that scans `.idx` files (pack index v1 and v2) in `objects/pack/` and atomically writes a MIDX v1 file (`objects/pack/multi-pack-index`) compatible with `git multi-pack-index verify` and `test-tool read-midx`.

Supported format and failure boundaries:

- Writes MIDX v1 for SHA-1 repositories only; SHA-256 repositories fail closed with a non-zero exit code without writing a MIDX file.
- Reads both v1 and v2 `.idx` files and verifies each index's trailing SHA-1 checksum and table bounds before publishing. Truncated or corrupt `.idx` files fail closed with a non-zero exit code.
- If `objects/pack/` contains no `.idx` files, `multi-pack-index write` exits non-zero.
- Does not write bitmap, reverse-index, or preferred-pack chunks.

## Options

- `--object-dir <dir>`: Repository object directory containing `pack/` (defaults to `.libra/objects`; must resolve to the current repository's objects directory).

## Examples

```sh
# Write objects/pack/multi-pack-index from all pack .idx files in the repository
libra multi-pack-index write

# Explicitly point at the current repository's object directory
libra multi-pack-index --object-dir .libra/objects write
```
