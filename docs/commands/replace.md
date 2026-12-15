# `libra replace`

Substitute one object for another whenever an object is read — a focused subset
of `git replace`.

## Synopsis

```
libra replace [-f] <object> <replacement>
libra replace -d <object>...
libra replace [-l] [<pattern>]
```

## Description

A replacement records that, whenever `<object>` would be read, `<replacement>`
should be returned instead. The substitution is applied in the object-loading
layer (`load_object`), so it is honoured transparently by every reader that goes
through it — `log`, `show`, `rev-parse` peeling, and so on — not just one command.

- **create** (`libra replace <object> <replacement>`) — record the replacement.
  Both objects must exist; their types must match unless `-f` is given. An
  existing replacement is only overwritten with `-f`. An object cannot replace
  itself.
- **delete** (`-d <object>...`) — remove the replacement(s) one item at a time.
  Each `<object>` is resolved without peeling: a short id of ANY object type
  works, and a full-length 40/64-hex id is accepted even when the object is
  absent, so a replacement ref can still be removed. Every success prints
  `Deleted replace ref '<oid>'`; an unresolvable item or one without a
  replacement is reported and the remaining items still run, after which the
  command fails with `LBR-CLI-003` and exit code 128 (Git exits 1 here — an
  intentional difference).
- **list** (`libra replace` / `-l [<pattern>]`) — bare `libra replace` with no arguments defaults to `-l` (`CSN-03`). Prints the ids of replaced objects, one per line
  (Git's default `short` format), optionally filtered by a `wildmatch` pattern
  matched against the WHOLE object id (`*`, `?` and `[...]` are wildcards; the
  default pattern is `*`). `--format=medium/long` also shows the replacement oid
  with its type. `-l` accepts at most one pattern.

Replacements are stored under `refs/replace/<oid>` (or the namespace configured by `GIT_REPLACE_REF_BASE`, defaulting to `refs/replace/`) and kept in sync with [`libra update-ref`](update-ref.md) (`CSN-03`). Replacement lookup is honored by [`libra cat-file`](cat-file.md) and other object readers, and can be bypassed with global `--no-replace-objects` or `GIT_NO_REPLACE_OBJECTS=1` (`CSN-03`).

## Options

| Option | Description |
|--------|-------------|
| `-f`, `--force` | Overwrite an existing replacement and allow a type mismatch. |
| `-d`, `--delete` | Delete the replacement(s) for the given object(s). |
| `--format=<short\|medium\|long>` | `-l` output format: `short` (replaced oid), `medium` (`<replaced> -> <replacement>`), `long` (both with object types) | `libra replace -l --format=medium` |
| `--graft` | Create a replacement commit with the given parents: `replace --graft <commit> [<parent>...]` (none = parentless) | `libra replace --graft HEAD` |
| `--edit` | Accepted for Git parity: behaves like `--graft` when parents are given, otherwise a no-op (Libra never opens an editor) | `libra replace --edit HEAD` |
| `--convert-graft-file` | Convert `.libra/info/grafts` into replace refs and remove the file | `libra replace --convert-graft-file` |
| `-l`, `--list` | List replaced object ids, optionally filtered by a wildmatch `<pattern>` matched against the whole object id. |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | Success. |
| `128` | Not inside a repository, an invalid object, a missing replacement to delete, a type mismatch without `-f`, an existing replacement without `-f`, or an IO error. |

## Examples

```bash
# Make history read an amended commit in place of the original
libra replace <old-commit> <new-commit>
libra log         # now shows the replacement

libra replace -l                 # list replaced objects
libra replace -d <old-commit>    # stop replacing it
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Create | `libra replace <o> <r>` | `git replace <o> <r>` |
| Delete | `libra replace -d <o>` | `git replace -d <o>` |
| List | `libra replace -l` | `git replace -l` |

Differences and notes: replacements use `refs/replace/` (overridable via `GIT_REPLACE_REF_BASE`) and synchronize with `libra update-ref refs/replace/*` (and dynamic `GIT_REPLACE_REF_BASE`); bare `libra replace` defaults to `-l`; `--no-replace-objects` and `GIT_NO_REPLACE_OBJECTS` disable substitution across `cat-file` and object readers (`CSN-03`). `-l` supports `--format=short|medium|long` and whole-name `wildmatch`; `--graft`/`--edit`/`--convert-graft-file` are implemented, and graft targets/parents peel annotated tags to commits. Mode validation matches Git: `-d` with `-l`, `--format` without `-l`, `-f` outside a write mode, more than one `-l` pattern, and a create with anything other than exactly two positional arguments are all usage errors (`LBR-CLI-002`) rejected before any ref is read or written.

## Wave AH Notes (`LSD-15`)

- **Global `GIT_REPLACE_REF_BASE` namespace (`#960`)**: `GIT_REPLACE_REF_BASE` is honored centrally in `libra-core::internal::replace` across `replace`, `load_object`, `log`, `show`, `cat-file`, `rev-parse`, `for-each-ref`, and `update-ref` (`TC-1735`/`TC-1736`).
