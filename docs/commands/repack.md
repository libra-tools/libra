# `libra repack`

Combine repository objects into a single pack.

## Synopsis

```
libra repack [-a|--all] [-A] [-d|--delete] [-l|--local] [-q|--quiet]
             [--window <N>] [--depth <N>] [--cruft] [--cruft-expiration <APPROXIDATE>]
             [-b|--write-bitmap-index]
```

## Description

`repack` encodes repository objects into one new `pack-<checksum>.pack` (with a
matching `pack-<checksum>.idx`) under `.libra/objects/pack/`. It uses the same
shared pack writer as the `maintenance` tasks, so every pack Libra writes on disk
goes through one well-formed encoder — the produced pack round-trips through
`libra index-pack` and `libra verify-pack`.

By default only the reachable objects that are currently **loose** are packed;
objects already stored in an existing pack are left where they are. `--all`
widens the set to every reachable object, producing a single consolidated pack,
except that objects in local packs pinned by a `.keep` sentinel are excluded.
`-A` uses the same selection, so those kept objects are not duplicated into the
replacement pack. With `-d`, `-A` loosens each old-pack object not covered by the replacement or retained kept packs before removing those packs. A loose-write, durability, or borrower failure keeps the old pack and index and exits non-zero. A `.keep` file still retains that pack; repack does not rewrite its `.keep`, `.pack`, or `.idx` files.

Before `-d` removes any loose object or old pack, Libra revalidates each selected
kept provider under the exclusive deletion lock. Its `.pack` and `.idx` must be
readable, the index must match the repository hash kind and pack contents, and
the complete pack must decode successfully. The index must also still contain
every object ID selected from that provider; even a valid replacement pair that
drops a selected object is rejected. Validation uses the captured repository
hash kind throughout. A missing, unreadable, corrupt or mismatched provider
aborts before those deletions.

Reachability is computed from refs, reflogs and the index — exactly like
`libra maintenance run --task gc` — so an object referenced only by a reflog is
never dropped.

When `--window`/`--depth` are not given, the values come from `pack.window` /
`pack.depth` configuration, defaulting to 10 / 50 (Git's defaults). The window
is forwarded to the shared pack encoder as its sliding delta-search window:
`0` disables delta compression, larger values spend more time looking for
smaller deltas. `--depth` is accepted and validated for Git CLI parity; the
upstream encoder applies a fixed chain cap of 50 (recorded upstream
dependency, ER-MX-03), so any accepted depth value yields a valid pack.

## Options

| Option | Description |
|--------|-------------|
| `-a`, `--all` | Pack all reachable objects, including those already stored in a pack, into a single fresh pack, except objects in local `.keep` packs. |
| `-A` | Use `-a` selection (including the `.keep` exclusion); loosen unreachable objects from old packs when combined with `-d`. |
| `-d`, `--delete` | After packing, remove the loose objects that now live in the new pack. Only files whose object id is in the new pack are removed. Combined with `-a`, old packs whose objects are ALL covered by the replacement pack or retained kept packs are deleted too. Any required replacement pack and index are written and made durable first; no replacement is required when retained kept packs provide complete coverage. A final per-pack coverage re-check retains any pack with an uncovered object. Deletion refuses while another repository borrows this object store (`LBR-CONFLICT-002`). |
| `-l`, `--local` | Skip objects that exist only in an alternate object store (`pack-objects --local` semantics); alternate-only objects stay where they are. |
| `-q`, `--quiet` | Suppress the informational summary. |
| `--window <N>` | Delta-compression window size (default: `pack.window`, then 10; `0` disables deltas). |
| `--depth <N>` | Maximum delta-chain depth (default: `pack.depth`, then 50). |
| `--cruft` | Pack unreachable objects into a separate cruft pack with a paired `.mtimes` v1 sidecar file instead of loosening or dropping them (`PLM-08`). |
| `--cruft-expiration <APPROXIDATE>` | Expire unreachable objects older than `<APPROXIDATE>` when writing a cruft pack (`--cruft`; `PLM-08`). |
| `-b`, `--write-bitmap-index` | Write a Git v1 reachability bitmap index (`.bitmap`) alongside the new pack (requires `-a`, `-A`, or `--cruft`; `PLM-08`). |

With `--json` / `--machine` the command emits an envelope whose `data` object
carries `pack` (the new pack's name), `objects_packed`, `loose_removed`,
`packs_removed`, and the resolved `window` / `depth`.

## Exit status

- `0` — the repack completed (including the no-op case where nothing needed
  packing).
- non-zero — the command was run outside a repository, or a pack could not be
  written.

## Compatibility

This is a focused subset of Git's `git repack`. Libra writes one new pack per
run via its shared writer, with `--window`/`--depth` delta tuning (and
fully-covered old packs are removed by `-a -d`, while `-A -d` loosens
unreachable objects before removing old packs and `.keep` packs are retained;
`--cruft` / `--cruft-expiration` write `.mtimes` v1 cruft packs and
`-b`/`--write-bitmap-index` writes `.bitmap` v1 indexes as of Wave AD `PLM-08`);
geometric repacking (`--geometric`) is not implemented. See
[`COMPATIBILITY.md`](../../COMPATIBILITY.md).

## Examples

```
# Pack the loose reachable objects into a single pack.
libra repack

# Consolidate every reachable object into one pack.
libra repack -a

# Repack everything, then drop the loose copies and the fully-covered old packs.
libra repack -a -d

# Same, but leave objects that live only in an alternate untouched.
libra repack -a -d -l

# Consolidate without delta compression (smaller CPU cost, larger pack).
libra repack -a -d --window=0

# Spend more time on delta search for a smaller pack.
libra repack -a -d --window=50 --depth=100

# Machine-readable summary.
libra --json repack -a -d
```

## See also

- [`libra maintenance`](maintenance.md) — scheduled optimization tasks (its
  `loose-objects` and `incremental-repack` tasks share this writer).
- [`libra index-pack`](index-pack.md) — build the index for an existing pack.
- [`libra verify-pack`](verify-pack.md) — validate a pack and its index.

## Wave AH Notes (`GIC-02`)

- **`repack.writeBitmaps` config (`#557`)**: honors cascaded `repack.writeBitmaps` (`-c` and persistent config) when generating pack bitmaps (`TC-3424`).
