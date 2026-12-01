# `multi-pack-index` Implementation Notes

multi-pack-index write creates pack/multi-pack-index

## Design Summary

- Implemented in `src/command/multi_pack_index.rs` as a hidden plumbing command (`hide = true` in `src/cli.rs`, registered in `HIDDEN_COMMANDS`).
- Writes MIDX v1 (header `MIDX`, version `1`, hash version `1` = SHA-1) with chunks `PNAM`, `OIDF`, `OIDL`, `OOFF`, and optional `LOFF` for offsets `>= 0x8000_0000`, followed by a 20-byte SHA-1 trailer.
- Parses both v1 and v2 SHA-1 `.idx` files strictly (verifying full trailing SHA-1 checksum, monotonic fanout tables, exact v1 length, v2 table alignment and large-offset bounds).
- Fails closed (non-zero exit, no output file created) when:
  - the repository uses SHA-256 (or non-SHA-1),
  - `objects/pack` has no `.idx` files,
  - any `.idx` file is truncated or corrupt,
  - `--object-dir` resolves outside the current repository's `.libra/objects` directory.
- Does not write bitmap, reverse-index, or preferred-pack extensions.
- Writes via `tempfile::NamedTempFile::new_in(&pack_dir)` + `sync_all` + `persist` for atomic publication.
