# `libra prune`

Prune unreachable loose objects from the repository.

`libra prune` preserves objects reachable from refs, reflogs, every worktree index, in-progress operation state, and valid resolve-undo records. Additional heads supplied on the command line add their complete object closures to the preserved set. Packed objects are not removed.

## Synopsis

```
libra prune [OPTIONS] [HEAD]...
```

## Description

`libra prune` removes unreachable loose objects. Without `--expire`, every unreachable loose object is eligible; `--expire` restricts deletion by object modification time. A dry run reports the selected objects without changing repository storage. Real deletion rechecks reachability and expiry under the exclusive maintenance lock before unlinking each object.

## Options

### `-n, --dry-run`

Report objects to be removed without actually removing anything.

```bash
$ libra prune -n
d670460b4b4aece5915caf5c68d12f560a9fe3e4 blob
```

### `-v, --verbose`

Report all removed objects.

```bash
$ libra prune -v
d670460b4b4aece5915caf5c68d12f560a9fe3e4 blob
```

### `--expire <TIME>`

Only expire loose objects whose modification time is at or before `<TIME>`. Supported forms include `now`, `never`, a bare number of days, dotted relative values such as `2.weeks.ago`, and absolute dates accepted by Libra's date parser. If omitted, the default is `all`, so every unreachable loose object is eligible.

```bash
$ libra prune --expire "2.weeks.ago"
$ libra prune --expire 2024-01-01
```

### `--progress` / `--no-progress`

Enable or suppress the progress meter. The last flag wins; explicit global progress modes remain available.

### `[HEAD]...`

In addition to objects reachable from any of our references, keep objects reachable from listed `HEAD`s.

```bash
$ libra prune HEAD~2
$ libra prune v1.0 v1.1
$ libra prune 74689c87fb53b6d666de95efea667d99ba2fa52a
```

## Examples

```bash
# Prune objects unreachable from refs
libra prune

# Prune in dry run mode
libra prune -n

# Only prune expired unreachable objects, with verbose output
libra prune -v --expire "2.weeks.ago"

# Only prune expired unreachable objects
libra prune --expire 2024-01-01

# Apart from refs, keep objects reachable from specified heads
libra prune HEAD~2
```

## Human Output

Normal prune (no flags):

```text
(no output)
```

Verbose mode:

```text
d670460b4b4aece5915caf5c68d12f560a9fe3e4 blob
```

Dry-run mode:

```text
d670460b4b4aece5915caf5c68d12f560a9fe3e4 blob
```

Global `--quiet` suppresses dry-run and verbose human output while keeping
warnings and errors on stderr.

## Structured Output

`libra prune` supports the global `--json` and `--machine` flags on successful prunes.

- `--json` writes one success envelope to `stdout`
- `--machine` writes the same schema as compact single-line JSON
- `stderr` stays clean on success
- dry-run output reports the planned prunable objects without actually removing objects.

Example:

```json
{
  "command": "prune",
  "data": {
    "expire": null,
    "heads": [
      "test"
    ],
    "objects": [
      {
        "object_id": "b13c288e945d00a4d16f195b33bf003b53d73dac",
        "object_type": "blob"
      },
      {
        "object_id": "74689c87fb53b6d666de95efea667d99ba2fa52a",
        "object_type": "blob"
      }
    ],
    "dry_run": true,
    "verbose": false
  },
  "ok": true
}
```

## Notes

In most cases, users will not need to call `libra prune` directly, but should instead call `libra gc`, which handles pruning along with many other housekeeping tasks.

When `libra prune` runs concurrently with another process, there is a risk of deleting an object that the other process is using but has not referenced yet. This may cause the other process to fail or may corrupt the repository if it later adds a reference to the deleted object.

Typically, an explicit `--expire` value significantly mitigates this problem. When you really need to run this command directly, use an expiration value such as `--expire=2.weeks.ago` and run in dry-run mode first to preview the objects.

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Not inside a Libra repository | `LBR-REPO-001` | 128 |
| Invalid or missing `--expire` value | `LBR-CLI-002` | 129 |
| Ambiguous object name (matches multiple objects) | `LBR-CLI-002` | 129 |
| Invalid `HEAD` argument or object name | `LBR-CLI-002` | 129 |
| Refs/reflogs/HEAD metadata invalid, missing, or points to missing objects | `LBR-REPO-002` | 128 |
| Failed to load commit/tree/tag data or resolve object type | `LBR-REPO-002` | 128 |
| Failed to read objects directory, entries, metadata, or pack indexes | `LBR-IO-001` | 128 |
| Failed to remove loose object or empty prefix directory | `LBR-IO-002` | 128 |
| Internal invariant violated while pruning paths | `LBR-INTERNAL-001` | 128 |
