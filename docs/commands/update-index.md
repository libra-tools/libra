# `libra update-index`

Modify the index directly — a focused subset of `git update-index`. The
companion to [`write-tree`](write-tree.md): `--cacheinfo` registers an index
entry from an object id without reading the working tree, so an index can be
built purely from objects.

## Synopsis

```
libra update-index [--index-file <PATH>] [OPTIONS]
libra update-index --add <path>...
libra update-index --remove <path>...
libra update-index --cacheinfo <mode>,<object>,<path>...
libra update-index --add --cacheinfo <mode> <object> <path>
libra update-index --skip-worktree <path>...
libra update-index --again [<pathspec>...]
libra update-index --refresh
libra update-index --index-info < <(printf '100644 <oid>\t<path>\n')
libra update-index --chmod=+x <path>...
```

## Description

`update-index` walks operations in command-line order: each `--cacheinfo` entry
is applied where it appears, and each positional path is processed with the
path-operation flags in effect at that point. It saves the index once after the
walk. `--index-file <PATH>` selects a separate index instead of `.libra/index`;
if that file does not exist, Libra starts with an empty index, which is useful
for scratch index composition. `--add` and `--remove` are permissions rather
than alternatives: `--remove` alone drops each named path from the index,
`--add` alone (re)stages it from the working tree, and given together they
route per path by whether it still exists — an existing path is staged, a
missing one is dropped.

- `--cacheinfo <mode>,<object>,<path>` or the legacy 3-argument form
  `--cacheinfo <mode> <object> <path>` inserts/updates an entry directly.
  Following Git's selection rule, if the token immediately after `--cacheinfo`
  parses as `<mode>,<object>,<path>` (optional ASCII whitespace, optional `+`,
  octal digits fitting in `u32`, `,`, exact repository-hash hex digits, `,`,
  and path), Libra consumes 1 token; otherwise it requires 3 tokens (`<mode>`,
  `<object>`, `<path>`). Too few tokens, `--cacheinfo=<value>`, or a legacy
  `<object>`/`<path>` operand starting with `-` fail with exit 129 (`LBR-CLI-002`)
  before any index is selected or loaded. Token or entry failures fail with
  `fatal: git update-index: --cacheinfo cannot add <token>` (exit 128,
  `LBR-CLI-002`). Unlike Git, registering an untracked path via `--cacheinfo`
  does not require `--add` (Libra relaxation); intentional differences from Git:
  negative mode tokens like `-0` are rejected, legacy `<object>` tokens must
  match the exact hash hex length with no trailing characters, and legacy
  `<object>`/`<path>` operands starting with `-` are rejected (use the comma
  form instead). The object **need not exist yet** (matching Git), so you can
  build an index from hashes computed with `hash-object`. `<mode>` is normalized
  following Git's `create_ce_mode` rules: symlink type bits (`0120000`) normalize
  to `120000`, gitlink type bits (`0160000`) normalize to `160000`, and any other
  non-directory mode normalizes to `100755` when the owner execute bit (`0100`)
  is set or `100644` otherwise (e.g. `0644`, `644`, `0`, `100600` -> `100644`;
  `777` -> `100755`). Intentional difference from Git: directory type bits
  (`040000`, such as `040000` or `040755`) are rejected with `LBR-CLI-002`
  (exit 128) because Libra does not register directory entries via `--cacheinfo`.
  The path is an index key — empty, absolute, drive-letter,
  and `..` traversal paths are rejected. All-zero (null) object ids in any stage
  (0–3) are refused before the index is saved (`fatal: Unable to write new index
  file: cache entry has null sha1: <path>, …`, `LBR-CLI-003`, exit 128), leaving
  the index file unchanged; because Libra always saves the index once per call,
  even a no-op invocation rejects an index that already holds a null entry until
  every null path is removed in one `--force-remove -- <path>...` call. A later
  `write-tree` or `commit` validates object existence/type and fails with
  `LBR-REPO-002` if a non-null blob/tree entry still points at a missing or
  wrong-type object.
- `--add <path>...` (re)stages files from the working tree, allowing paths not
  yet tracked. Re-staging a path clears the intent-to-add bit, turning an
  intent-to-add entry into an ordinary staged addition (matching Git).
  Working-tree symlinks are staged as mode `120000` blobs whose
  content is the link target bytes; the target is not followed. Without
  `--add`, a positional path must already be tracked.
- `--remove <path>...` drops the named paths from the index. Given together with
  `--add`, presence on disk decides per path: an existing path is staged, a missing
  one is dropped — which is how upstream setup steps use `--add --remove` in one
  call. `--remove` on its own always drops the path, whether or not it still exists.
- `--again [<pathspec>...]` runs `update-index` again to update entries that
  differ from `HEAD` (stage-0 entries whose mode or object id differs from
  `HEAD`, or all stage-0 entries on an unborn `HEAD`). Every token after
  `--again` (including `--` and flag-shaped tokens) is consumed as a pathspec;
  when no pathspec is given, it defaults to the current directory (or the whole
  repository when run from the repository root). `--again=<value>` is refused
  with exit 129 (`LBR-CLI-002`). Empty-string pathspecs fail with exit 128
  (`LBR-CLI-003`). With `--remove`, missing working-tree files are removed from
  the index while present files are re-staged; non-ENOENT/ENOTDIR `stat` errors
  fail closed with `LBR-IO-001` (exit 128). `--chmod` is not applied by
  `--again`. `HEAD` commits and trees are read strictly from the local object
  store (only subtrees traversed by matching candidates are read); missing or
  corrupt `HEAD` objects fail closed with `LBR-REPO-002` (exit 128) instead of
  re-staging every entry.
- `--skip-worktree <path>...` marks tracked paths with the skip-worktree bit
  (index v3 extended flags): `status`/`diff` then ignore the working-tree copy,
  and default `add`/`update-index` path updates skip it, so the path can stay
  absent or diverge locally without noise. To explicitly stage a changed,
  existing sparse path, use `libra add --sparse <path>`; that preserves the
  skip-worktree bit. The mark is recorded in the index only — the working tree
  is never read and the entry content is untouched. A path that is not in the
  index fails with `Unable to mark file` (exit 128). Setting the bit rewrites
  the index as format v3; `--no-skip-worktree` clears it again, and the index
  returns to format v2 once no entry carries extended flags. Repositories with
  no marked paths keep byte-identical v2 indexes.

Working-tree staging returns `LBR-IO-002` if the blob or its durable cloud
index marker cannot be written; it does not panic or save an index entry that
lacks repair ownership. The failure message follows the canonical wording:
the object payloads were stored safely, no paths were staged, and a direct
retry reuses the already-stored payloads without any lock-file cleanup (lock
timeouts additionally name the lock holder, and lock files must never be
deleted). A normal retry re-registers a payload that the failed attempt
already persisted.

Local index persistence and the later cloud-catalog update have separate
durability boundaries. If a terminal background `object_index` error happens
after the blob and index are saved, `update-index` keeps its normal success
output, emits an actionable stderr warning, and retains an atomic repair marker
for the next schema-aware repository command. `cloud sync` and destructive
agent cleanup fail closed while repair remains pending. With
`--exit-code-on-warning`, the completed local update returns exit 9 /
`LBR-WARN-001`; retrying `update-index` is unnecessary.

## Options

| Option | Description | Example |
|--------|-------------|---------|
| `--index-file <PATH>` | Use this index instead of `.libra/index`. A missing file starts as an empty index. | `libra update-index --index-file /tmp/draft.index --cacheinfo 100644,<oid>,a.txt` |
| `--add` | Allow positional paths to add new (untracked) files. | `libra update-index --add a.txt` |
| `--remove` | Remove the positional paths from the index. With `--add`, presence on disk decides per path (existing → staged, missing → removed). | `libra update-index --remove old.txt` |
| `--force-remove` | Drop the positional paths from the index regardless of whether the working-tree file exists; paths the index does not know are a no-op, and every stage of an unmerged path is removed. Wins over `--add`/`--remove`. | `libra update-index --force-remove old.txt` |
| `--skip-worktree` | Mark tracked paths with the skip-worktree bit (index v3): status/diff ignore the working-tree copy; default add/update-index path updates skip it. `libra add --sparse` can explicitly stage a changed, existing path while preserving the bit. Untracked paths fail with exit 128. | `libra update-index --skip-worktree s.txt` |
| `--no-skip-worktree` | Clear the skip-worktree bit again; the index returns to v2 when no extended flags remain. | `libra update-index --no-skip-worktree s.txt` |
| `--assume-unchanged` | Set the assume-unchanged (`CE_VALID`) bit on tracked stage-0 paths so `status`, `diff`, `refresh`, and worktree `grep` treat them as unchanged without inspecting the working tree (`PLM-05`). Untracked paths fail with `Unable to mark file` (exit 128). | `libra update-index --assume-unchanged f.txt` |
| `--no-assume-unchanged` | Clear the assume-unchanged (`CE_VALID`) bit from tracked stage-0 paths (`PLM-05`). | `libra update-index --no-assume-unchanged f.txt` |
| `--unresolve` | Restore unmerged conflict stages (1/2/3) for previously resolved paths from the resolve-undo journal or active merge/sequencer state (`PLM-05`). | `libra update-index --unresolve conflict.txt` |
| `--add --remove` | Both permissions at once: stage what exists, drop what is gone. | `libra update-index --add --remove a.txt gone.txt` |
| `--cacheinfo <mode>,<object>,<path>` / `--cacheinfo <mode> <object> <path>` | Register an entry from an object id using either the comma form or legacy 3-argument form (repeatable; `--cacheinfo=<value>` is refused with exit 129). | `libra update-index --add --cacheinfo 100644 <oid> dir/f.txt` |
| `--again [<pathspec>...]` | Re-stage stage-0 index entries to update entries that differ from `HEAD` (or all stage-0 entries when `HEAD` is unborn). Consumes all remaining tokens as pathspecs (defaults to current directory when omitted); `--again=<value>` exits 129; `--remove` drops only missing files; `--chmod` is ignored; `HEAD` reads stay local and fail closed with `LBR-REPO-002`. | `libra update-index --remove --again` |
| `--refresh` | Re-stat the index against the working tree: stat-only drift is refreshed silently; entries marked assume-unchanged (`CE_VALID`) are skipped without clearing the bit. All refresh diagnostics go to stderr and stdout stays empty: a modified or missing file prints `<path>: needs update` and exits 1, while an unmerged entry prints `<path>: needs merge` and exits 1. `-q` suppresses needs-update output and its exit-1 result; for an unmerged entry it suppresses only the diagnostic and refresh still exits 1. `--unmerged` skips unmerged entries instead. Options `-q`, `--ignore-missing`, and `--unmerged` must precede `--refresh`. | `libra update-index --refresh` |
| `--really-refresh` | Like `--refresh`, but re-checks entries marked assume-unchanged (`CE_VALID`) against the working tree, clearing the bit and reporting `needs update` when a file differs (`PLM-05`). | `libra update-index --really-refresh` |
| `--chmod=(+\|-)-x` | Flip the executable bit on the positional (and `--stdin`) paths that follow it until overridden. The working-tree file is untouched. | `libra update-index --chmod=+x a.sh` |
| `--info-only` | Record object ids without storing the blobs through the staging path. | `libra update-index --add --info-only new.txt` |
| `--verbose` | Report each action on stdout: `add '<path>'` (including --cacheinfo entries), `remove '<path>'`, `chmod +x '<path>'` / `chmod -x '<path>'` (suppressed under `--json`, `--machine`, and `-q`). | `libra update-index --add --verbose a.txt` |
| `--index-info` | Read index records from stdin (NUL with `-z`), must be the last argument. Accepts `<mode> SP <oid> TAB <path>`, `<mode> SP <type> SP <oid> TAB <path>`, or `<mode> SP <oid> SP <stage> TAB <path>`; `mode 0` removes every stage. A malformed line or an all-zero (null) object id exits 128 with the index unchanged. | `printf '100644 <oid> 3\tfoo\n' \| libra update-index --index-info` |
| `--stdin` | Read one path per record from stdin (NUL with `-z`), must be the last argument, processed like positional paths under the current flags. | `printf 'a.txt\n' \| libra update-index --add --stdin` |
| `-z` / `--null` | With `--index-info`/`--stdin`, records are NUL-terminated. | `libra update-index -z --add --stdin` |
| `--json` / `--machine` | Structured output: `{ updated: <n>, removed: <n> }`. | `libra --json update-index --add a.txt` |

## Exit codes

| Code | Meaning |
|------|---------|
| `0` | The index was updated and saved. |
| `1` | `--refresh` found entries needing update/merge; the index (with refreshed stat fields) was saved. |
| `9` / `LBR-WARN-001` | The local index was saved, but cloud index repair remains pending and `--exit-code-on-warning` was used. |
| `128` | Not inside a repository, `--cacheinfo cannot add <token>` (invalid mode/oid/path), null object id in stages 0–3 (`Unable to write new index file: cache entry has null sha1: …`, `LBR-CLI-003`), untracked path without `--add`, malformed `--index-info` line, a missing working-tree file, `--skip-worktree`/`--no-skip-worktree` on a path not in the index, empty/invalid/outside-repo `--again` pathspec (`LBR-CLI-002`/`LBR-CLI-003`), unreadable local `HEAD` commit/tree (`LBR-REPO-002`), or `stat` failure (`LBR-IO-001`). |
| `128` / `LBR-IO-002` | Working-tree blob or durable cloud index-marker persistence failed; fix storage permissions and retry. |
| `129` | CLI usage error: `--cacheinfo` with too few tokens, `--cacheinfo=<value>`, a legacy `--cacheinfo` `<object>`/`<path>` operand starting with `-`, `--again=<value>`, or `--stdin`/`--index-info` not given as the last argument. |

## Examples

```bash
# Build an index entry from an object id, then write the tree
OID=$(libra hash-object -w data.bin)
libra update-index --cacheinfo 100644,"$OID",assets/data.bin
libra update-index --add --cacheinfo 100644 "$OID" assets/data-legacy.bin
libra write-tree

# A missing cacheinfo object may be registered, but write-tree will reject it
libra update-index --cacheinfo 100644,1111111111111111111111111111111111111111,missing.bin
libra write-tree   # fails with LBR-REPO-002

# Stage and unstage working-tree files
libra update-index --add src/new.rs
libra update-index --remove src/old.rs

# Re-stage entries that differ from HEAD (and drop deleted ones with --remove)
libra update-index --again
libra update-index --remove --again src/

# Mark a path index-only: status/diff ignore its working-tree copy
libra update-index --skip-worktree s.txt
libra ls-files -v          # `S s.txt`
libra update-index --no-skip-worktree s.txt

# Refresh the index stat cache against the working tree
libra update-index --refresh
libra update-index -q --refresh        # quiet; unmerged entries still exit 1

# Write unmerged stage entries straight from stdin
printf '100644 %s 3\tfoo\n' "$OID" | libra update-index --index-info
printf 'foo\0bar\0' | libra update-index -z --add --stdin

# Flip the executable bit without touching the working tree
libra update-index --chmod=+x script.sh
libra update-index --add --info-only staged-later.txt   # index entry only

# Stage a working-tree symlink as a 120000 link-target blob
libra update-index --add link-to-target

# Recover an index that already contains null-OID entries (remove all of them in one call)
libra update-index --force-remove -- ghost ghost2
libra update-index --index-file=scratch.idx --force-remove -- file
```

## Comparison with Git

| Task | Libra | Git |
|------|-------|-----|
| Stage a file | `libra update-index --add f` | `git update-index --add f` |
| Remove a path | `libra update-index --remove f` | `git update-index --remove f` |
| Remove a path even when the file is gone | `libra update-index --force-remove f` | `git update-index --force-remove f` |
| Mark a path skip-worktree | `libra update-index --skip-worktree f` | `git update-index --skip-worktree f` |
| Register by id | `libra update-index --cacheinfo m,oid,p` | `git update-index --cacheinfo m,oid,p` |
| Refresh stat cache | `libra update-index --refresh` | `git update-index --refresh` |
| Batch stdin records | `libra update-index --index-info` / `--stdin [-z]` | `git update-index --index-info` / `--stdin [-z]` |
| Flip executable bit | `libra update-index --chmod=(+\|-)-x` | `git update-index --chmod=(+\|-)-x` |
| Index entry without storing the object | `libra update-index --add --info-only f` | `git update-index --add --info-only f` |
| Re-stage entries differing from HEAD | `libra update-index [--remove] --again [<pathspec>...]` | `git update-index [--remove] --again [<pathspec>...]` |

Unsupported / not exposed:
- `-g` (short alias for `--again`): not exposed (use `--again`).
- Wave AD (`PLM-05` / `#540`) delivered `--assume-unchanged` / `--no-assume-unchanged` (`CE_VALID` end-to-end across `update-index`, `refresh`, `ls-files`, `grep`, `status`, and `diff`), `--really-refresh`, and `--unresolve` (closing `DEFER-UX-03..09`).

Known differences from Git:
- Re-staging via positional paths, `--stdin`, or `--info-only` clears the
  intent-to-add bit (matching Git), whereas `--cacheinfo` currently preserves
  existing extended flags (`skip-worktree`, `intent-to-add`) and higher stages
  instead of clearing them (deferred, `DEFER-UX-04`).

### Legacy assume-unchanged bits

Libra built with git-internal 0.10.3 or earlier (Libra releases before the
issues/637 fix) wrote Git's assume-unchanged bit (`CE_VALID`, `0x8000`) on
every index entry it created, although Libra has no assume-unchanged
semantics. Libra itself ignores the bit, but Git reading such an index skips
the working-tree `stat` for those entries and misses edits and deletions.

Entries Libra creates now never carry the bit, and an entry that Libra
replaces (for example by `add` of a changed file) loses it. An existing index
keeps the bit on untouched entries after loading: reading never rewrites
flags. To normalize a whole index, run:

```bash
libra update-index --refresh      # or --really-refresh
```

Unlike Git, whose `--refresh` keeps `CE_VALID`, Libra's refresh clears the bit
from every stage-0 entry it examines, including entries it reports as
`needs update`, missing or skip-worktree. Unmerged entries (stages 1–3) are
left unchanged; resolve the conflict and refresh again. `libra add --refresh`
applies the same clearing to the paths it refreshes.

### Index v3 and downgrade note

Marking a path with `--skip-worktree` rewrites the index in Git index format
v3 (the extended-flags format upstream Git has used since 2006). Libra reads
both v2 and v3. Older Libra releases (`<= 0.23.x` for the index reader) reject
v3 indexes with an "index version is not supported" error. Before downgrading,
clear the marks so the index returns to v2:

```bash
libra ls-files -v | grep '^S ' | cut -d' ' -f2- |
  xargs -r libra update-index --no-skip-worktree
```
