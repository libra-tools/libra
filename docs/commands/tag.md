# `libra tag`

Create, list, or delete tags.

## Synopsis

```
libra tag [<name> [<object>]] [-a] [-m <message> | -F <file>] [-e] [--trailer <token>[(=|:)<value>]]... [-f] [--create-reflog | --no-create-reflog] [-s | -u <key-id>]
libra tag [-l]... [-i] [-n[<num>]] [--points-at [<object>]] [--contains <commit>] [--merged <commit>] [--sort <key>]... [--no-sort] [--format=<format>] [--omit-empty] [--column[=<mode>]] [<pattern>...]
libra tag -v [--format=<format>] [--omit-empty] [<name>...]
libra tag -d [<name>...]
```

## Description

`libra tag` manages lightweight and annotated tags. A lightweight tag is simply a named pointer to an object (normally a commit), while an annotated tag stores a full tag object with a message, tagger identity, and timestamp.

Without arguments (or with `-l`), the command lists all tags. When given a name, it creates a new tag at HEAD, or at `<object>` when one is given (`libra tag v1.0 HEAD~1`, `libra tag tree-tag HEAD^{tree}`, `libra tag blob-tag HEAD:README.md`). `<object>` accepts commits, blobs, trees, and other tags — including tags pointing to blobs or trees — and is recorded **unpeeled**, as in Git: naming an annotated tag points the new tag at that tag object (so an annotated or signed tag becomes a nested tag, while a lightweight tag becomes another name for that tag object), and annotated/signed tags on non-commit objects record `type blob` or `type tree` headers (and Git reflog wording `tagging <7-hex> (blob/tree object)` when tag reflogs are enabled). To tag the peeled target of an annotated tag instead, use `<tag>^{}` (`libra tag v1.0-commit 'v1.0^{}'`). When `<object>` is given, HEAD is not read, so tagging works on an unborn branch. The target is resolved (and any tag chain is verified against corruption or cycles) before the `-F` file is read, the editor opens, or any tag ref or tag object is written, so a bad target leaves neither behind. Adding `-a`/`--annotate`, `-m <message>`, or `-F <file>` (reading the message from a file or stdin) creates an annotated tag instead of a lightweight one; `-a` alone opens an editor, and `-e`/`--edit` composes the message in an editor (pre-filled by `-m`/`-F` when present). Combined with `-d`/`-l`/`-v`, `-a` is a usage error. The `-f` flag allows overwriting an existing tag of the same name.

Tag references are stored in the SQLite database alongside branch references, providing the same transactional guarantees. When tag reflogs are enabled (`--create-reflog`, `core.logAllRefUpdates=always`, or updating a tag that already has a reflog), reflog rows for `refs/tags/<name>` are stored transactionally alongside the ref in the same database (there are no flat `.git/logs/refs/tags/<name>` files; inspect them with `libra reflog show refs/tags/<name>`). Intentional difference from Git: after `libra reflog expire --expire=all refs/tags/<name>` empties a tag's reflog, no empty-log marker row remains in SQLite, so a later `libra tag -f` without `--create-reflog` or `core.logAllRefUpdates=always` will not record a new entry. When downgrading to an older Libra binary that cannot read annotated-tag reflog OIDs in `reflog show`, expire tag reflogs first with `libra reflog expire --expire=all refs/tags/<name>` (warning: this deletes tag reflog history).

List forms (`-l`, `-n`, `--contains`, `--no-contains`, `--points-at`, `--merged`, `--no-merged`, or no positional arguments) and `--verify` / `-v` do not record an Operation v2 entry. `--sort`, `--column`, and `--no-column` do not imply list mode — `libra tag --sort=<key> <name>` and `libra tag --column <name>` create a tag (matching Git); pass `-l` to list with a pattern (`libra tag -l --sort=<key> <pattern>`). Creating or deleting a tag still records an Operation v2 entry (`libra op log --command tag`).

## Options

| Flag | Long | Value | Description |
|------|------|-------|-------------|
| | `<name>` / `<pattern>...` | positional (optional) | Tag name to create, delete, or verify; in list mode, one or more shell-glob patterns (passing more than one pattern lists tags matching any of them — union semantics). When creating a tag, `<name>` is validated against Git's `check-ref-format` rules (must be non-empty, must not start with `-`, must not be `HEAD`, and `refs/tags/<name>` must be a valid refname) before resolving `<commit>`, opening an editor, or writing any object |
| | `<object>` | positional (optional) | Object the new tag points at (default: HEAD): any commit, tree, blob, or tag (including tags of trees/blobs), recorded unpeeled — naming an annotated tag points the new tag at that tag object (use `<tag>^{}` for its peeled target). Only valid when creating a tag; more than two positional arguments in create mode fail with `too many arguments` |
| `-l` | `--list` | | List tags matching optional `<pattern>...` (may be repeated; union across patterns) |
| `-d` | `--delete` | | Delete zero or more tags: deletes each named tag atomically in one batch (zero names succeeds with no output; missing names report `error: tag '<name>' not found.` and exit 1 without preventing remaining found tags from being deleted; duplicate existing names reject the entire batch with exit 1 and delete nothing) |
| `-a` | `--annotate` | | Create an annotated tag. Alone, opens an editor (empty cleaned message aborts with no ref). Combined with `-m`/`-F`/`-e` it creates an annotated tag; combined with `-d`/`-l`/`-v` it is a usage error. |
| `-m` | `--message` | `<msg>` | Create an annotated tag with the given message |
| `-F` | `--file` | `<file>` | Create an annotated tag, reading the message from a file (`-` for stdin). Conflicts with `-m`. |
| `-e` | `--edit` | | Open an editor to compose or edit the annotated-tag message. With `-m`/`-F` the editor is pre-filled with that message; without them it composes a new one. `-a` alone is the same editor path. Comment lines are stripped; an empty result aborts. |
| | `--trailer` | `<token>[(=|:)<value>]` | Append a trailer line to the annotated-tag message (may be repeated; implies an annotated tag). Parsed with Git's `trailer.c` token grammar (ASCII alphanumerics and `-` followed by optional spaces/tabs and `=` or `:` split into `<token>: <value>`, or `<token>:` when the value is empty; leading whitespace or non-token characters before a separator treat the trimmed argument as a token with an empty value). All `--trailer` arguments are validated before any write or editor launch (`empty --trailer argument` and `invalid trailer '<arg>': missing key before separator`). Placed via `append_trailers` (joining an existing trailer block or starting a new paragraph); without `-m`/`-F` or with `-e`, the normalized trailers seed the editor template. `trailer.<token>.*` configuration is not supported. |
| `-f` | `--force` | | Overwrite an existing tag. Existence is checked before reading `-F` or launching the editor (when `-f` is not set, an existing tag aborts immediately without running the editor). On the `-f` editor path without `-m`/`-F`, an existing annotated tag's unsigned body (stripped via `tag_message_without_signature`) seeds the editor template so leaving it unchanged reuses the body; overwriting a lightweight tag starts with an empty template. When `-f` changes the tag ref value, human output prints `Updated tag '<name>' (was <old-short-id>)` (keeping `Created … tag …` when the target hash is unchanged; `--json` shape is unchanged). |
| `-n` | `--n-lines` | `[<num>]` | Print up to `<num>` annotation lines per tag when listing (`-n[<num>]` / `--n-lines[=<num>]`; value must be attached, bare `-n` defaults to `1`, `-n0` prints names only). Migration note: `-n 2` now treats `2` as a list pattern — write `-n2` instead. |
| `-i` | `--ignore-case` | | Match list patterns and sort tag names case-insensitively (ASCII case folding only; takes effect in list mode and is ignored in create mode) |
| | `--points-at` | `[<object>]` | List only tags pointing at the given object (defaults to `HEAD` when omitted); implies list mode. This option may be given more than once to list tags matching any of the given objects (union). The argument itself is not peeled — naming an annotated tag matches that tag object and any nested tags pointing to it (use `<tag>^{}` to match the peeled commit), and tree or blob objects are accepted as well. Each tag matches if its ref value or any object along its tag peel chain equals one of the target objects. |
| `-s` | `--sign` | | Sign the annotated tag via configured external GPG (`gpg.program`, `GNUPGHOME`, `user.signingkey`) or SSH (`gpg.format=ssh`), falling back to the repository's vault PGP key when no external signing config is active. Implies an annotated tag (`-m`, `-F`, or editor). |
| `-u` | `--local-user` | `<key-id>` | Implies `-s`/`--sign` and signs with `<key-id>` via external GPG/SSH (or vault PGP fallback when external signing is unconfigured); always signs even if `--no-sign` also appears. |
| | `--no-sign` | | Do not sign the tag, countermanding an earlier `-s`/`--sign` (last one on the command line wins; does not override `-u`/`--local-user`). Tags are unsigned by default, so on its own this is a no-op. |
| `-v` | `--verify` | `[<name>...]` | Verify zero or more tags using external GPG (`GNUPGHOME` / `gpg.program`) or SSH (`gpg.format=ssh`) when configured, or the repository's vault PGP public keys otherwise (zero names succeeds with no output; prints `Good signature for tag '<name>'` for each valid tag; reports failures as `error:` lines and exits 1 if any tag fails; fails closed on missing `GNUPGHOME` keyring or invalid signing key). |
| | `--contains` | `<commit>` | List only tags whose tip has `<commit>` as an ancestor. Each tag is peeled through its whole tag chain (a tag of a tag peels to the final commit); a tag whose chain ends at a tree or blob never matches. |
| | `--no-contains` | `<commit>` | List only tags whose tip does not have `<commit>` as an ancestor. Each tag is peeled through its whole tag chain (a tag of a tag peels to the final commit); a tag whose chain ends at a tree or blob never matches. |
| | `--merged` | `<commit>` | List only tags reachable from `<commit>`. Each tag is peeled through its whole tag chain (a tag of a tag peels to the final commit); a tag whose chain ends at a tree or blob never matches. |
| | `--no-merged` | `<commit>` | List only tags not reachable from `<commit>`. Each tag is peeled through its whole tag chain (a tag of a tag peels to the final commit); a tag whose chain ends at a tree or blob never matches. |
| | `--sort` | `<key>` | Sort the listing by key (`refname`, `-refname`, `creatordate`, `-creatordate`, `objecttype`, `-objecttype`, `version:refname`, `-version:refname`, `v:refname`, `-v:refname`, `version:tag`, `-version:tag`, `v:tag`, `-v:tag` — `creatordate` is approximated by object-hash order; `objecttype` is `tag` for annotated tags and the target object type such as `commit` for lightweight tags; `version:refname`/`v:refname` and `version:tag`/`v:tag` compare using Git's `versioncmp` state machine against the tag refname or annotated tag object's `tag` header — empty for lightweight tags — without `versionsort.suffix`/`versionsort.prereleaseSuffix` config). May be repeated: the last key is primary, earlier keys break ties, and all-equal entries fall back to ascending `refname` regardless of `-` (`-i` applies to string keys and the tie-breaker, not version keys). Configured `tag.sort` (strict local → global → system cascade; repeated config values use the last one of the winning scope) is prepended before CLI `--sort` keys unless cleared by `--no-sort`; an invalid config value fails closed with `LBR-CLI-002` (`error: bad config value '<v>' for 'tag.sort'`) and an unreadable local/global config store with `LBR-IO-001` before any listing output (except a future-schema global store, skipped with a one-time warning; see `LBR-CONFIG-001`). Intentional difference: `tag.sort` is read and validated only in list mode (it never turns tag creation into a listing or fails create/delete). |
| | `--no-sort` | | Clear all previously specified `--sort` keys and any configured `tag.sort` (a later `--sort` adds keys again) |
| | `--create-reflog` | | Record a reflog entry in `refs/tags/<name>` when creating or overwriting the tag (also enabled when `core.logAllRefUpdates=always`, or whenever `refs/tags/<name>` already has a reflog). Overwriting a tag with `-f` to the exact same target OID writes neither ref nor reflog. Deleting a tag atomically removes its reflog rows. |
| | `--no-create-reflog` | | Countermand an earlier `--create-reflog` on the command line (last one wins). Does not override `core.logAllRefUpdates=always` or an already-existing tag reflog. |
| | `--column` | `[options]` | Lay out the tag list in columns. Comma/space-separated options: enablement `always`/`auto`/`never` (bare = `always`), fill order `column` (top-to-bottom, default) / `row` (left-to-right) / `plain` (single column), and column widths `dense` (per-column) / `nodense` (uniform, default). Configured defaults are read in list mode from `column.ui` then `column.tag` (both validated even under `-n` or `--json`), then merged with CLI `--column`/`--no-column` (layout words such as `row`/`column`/`plain` imply `always`; `dense`/`nodense` alone preserves the prior enablement). Byte-compatible with `git tag --column`. CLI `--column` cannot be combined with `-n`; under `-n`, configured `column.ui`/`column.tag` is validated and then suppressed (plain `-n` layout wins). |
| | `--no-column` | | Do not lay out the tag list in columns (equivalent to `--column=never`), countermanding an earlier `--column` (last one wins). Tags list one-per-line by default, so on its own this is a no-op. |
| | `--format` | `<format>` | Format tag listing or `-v` verification output using the shared [`for-each-ref`](for-each-ref.md) atom engine (`%(refname)`, `%(refname:short)`, `%(objecttype)`, `%(*objecttype)`, `%(if)`…`%(end)`, `%(color:...)`, etc.). Validated before enumerating or verifying tags (including when no tags match or `-v` has zero names); unsupported atoms (`%(trailers)`, `%(ahead-behind:…)`, `%(tag)`, etc.) fail with `error: unsupported for-each-ref format atom` (`LBR-CLI-002`, exit 129). Takes precedence over `-n`, composes with `--column`, uses global `--color`, replaces `Good signature for tag '<name>'` in `-v`, does not imply list mode (ignored when creating or deleting), and is ignored under `--json`. |
| | `--omit-empty` | | Do not print a newline for formatted tags whose `--format` output expands to an empty string. |

### Flag examples

```bash
# Create a lightweight tag at HEAD
libra tag v1.0

# Tag a specific commit instead of HEAD
libra tag v1.0 HEAD~1

# Annotated tag on the tip of another branch
libra tag -m "Release v1.1" v1.1 side

# Create an annotated tag with a message
libra tag -a -m "Release v1.1" v1.1
libra tag -m "Release v1.1" v1.1

# Create an annotated tag, reading the message from a file (or stdin with -)
libra tag -F release-notes.txt v1.1
libra log -1 --format=%B | libra tag -F - v1.1

# Create an annotated tag with trailers
libra tag -m "Release v1.1" --trailer Signed-off-by="Dev <dev@example.com>" v1.1

# Force-overwrite an existing tag
libra tag -f v1.0

# Move an existing tag to another commit
libra tag -f v1.0 HEAD~1

# Tag the commit an annotated tag points to, not the tag object
libra tag v1.0-commit 'v1.0^{}'

# List all tags
libra tag -l

# List tags with annotation preview (2 lines)
libra tag -l -n2

# List tags with a custom format string (omitting empty lines)
libra tag -l --format='%(refname:short) %(objecttype) %(*objecttype)'
libra tag -l --omit-empty --format='%(if:equals=refs/tags/v1.0)%(refname)%(then)%(refname)%(end)'

# List only tags pointing at HEAD's commit
libra tag --points-at HEAD

# Delete a tag
libra tag -d v1.0

# JSON output for agents
libra tag --json v1.0
```

## Common Commands

```bash
libra tag v1.0                        # Create a lightweight tag at HEAD
libra tag v1.0 HEAD~1                 # Tag a specific commit instead of HEAD
libra tag -m "Release v1.1" v1.1 side  # Annotated tag on the tip of branch side
libra tag -f v1.0 HEAD~1              # Move an existing tag to another commit
libra tag -a -m "Release v1.1" v1.1   # Create an annotated tag
libra tag -m "Release v1.1" v1.1      # Create an annotated tag
libra tag -l -n2                      # List tags with up to 2 annotation lines
libra tag --points-at HEAD            # List tags pointing at HEAD's commit
libra tag -d v1.0                     # Delete a tag
libra tag --json v1.0                 # Structured JSON output for agents
```

## Human Output

- `libra tag -l`: prints the tag list, one per line; with `-n[<num>]` (for `<num> > 0`) aligns tag names to 15 display columns plus a separating space, indents continuation lines by 4 spaces (preserving blank lines), and strips trailing armored signature blocks and commit `gpgsig` headers (matching Git's `%(align:15)%(refname:lstrip=2)%(end) %(contents:lines=N)`)
- `libra tag v1.0`: `Created lightweight tag 'v1.0' at abc1234`
- `libra tag v1.0 HEAD~1`: `Created lightweight tag 'v1.0' at <short id of HEAD~1>`
- `libra tag -m "msg" v1.0`: `Created annotated tag 'v1.0' at abc1234`
- `libra tag -f v1.0 HEAD~1` (when ref value changes): `Updated tag 'v1.0' (was abc1234)` (when the ref value is unchanged, keeps `Created lightweight/annotated tag 'v1.0' at abc1234`)
- `libra tag -d v1.0`: `Deleted tag 'v1.0' (was abc1234)`
- The default create path preserves the current human-readable output

After successfully creating an **annotated** tag whose direct target is another tag, Libra writes nested-tag advice to stderr. With `advice.nestedTag` unset (the default), the advice is:

```text
hint: You have created a nested tag. The object referred to by your new tag is
hint: already a tag. If you meant to tag the object that it points to, use:
hint:
hint: 	git tag -f nested annotated^{}
hint: Disable this message with "git config set advice.nestedTag false"
```

The command line after `hint: ` contains a tab. Explicitly setting `advice.nestedTag=true`, either persistently or with `-c`, prints the same advice without the final Disable line. Set `advice.nestedTag=false` persistently with `libra config set advice.nestedTag false`, or for one command with `libra -c advice.nestedTag=false tag ...`, to suppress it; `-c` takes precedence over persistent configuration. Lightweight nested tags, non-tag targets, explicitly peeled targets such as `annotated^{}`, failed creation, `--json`, and `--quiet` do not emit this advice. The existing stdout confirmation and JSON create schema are unchanged.

## Structured Output (JSON examples)

`--json` / `--machine` uses `action` to distinguish operations:

Create a tag:

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "create",
    "name": "v1.0",
    "hash": "abc123...",
    "tag_type": "lightweight",
    "message": null
  }
}
```

With an explicit target (`libra tag --json v1.0 HEAD~1`) the envelope is the same: `hash` is the target object for a lightweight tag and the new tag object for an annotated one.

Create an annotated tag:

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "create",
    "name": "v1.1",
    "hash": "abc123...",
    "tag_type": "annotated",
    "message": "Release v1.1"
  }
}
```

List tags:

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "list",
    "tags": [
      { "name": "v1.0", "hash": "abc123...", "tag_type": "lightweight", "message": null },
      { "name": "v1.1", "hash": "def456...", "tag_type": "annotated", "message": "Release v1.1" }
    ]
  }
}
```

Delete a tag:

```json
{
  "ok": true,
  "command": "tag",
  "data": {
    "action": "delete",
    "name": "v1.0",
    "hash": "abc123...",
    "tags": [
      { "name": "v1.0", "hash": "abc123..." }
    ]
  }
}
```

`action=list` returns a `tags` array; `action=delete` always returns a `tags` array of `{ "name", "hash" }` entries (empty `[]` for `libra tag -d` with zero names) and, as a compatibility window when deleting exactly one tag, also preserves the top-level `name` and `hash` fields.
Similarly, `action=verify` always returns a `tags` array of `{ "name", "good": true }` entries (empty `[]` for `libra tag -v` with zero names) and, as a compatibility window when verifying exactly one tag, also preserves the top-level `name` and `good` fields.
For recovery deletes of malformed tag refs, `hash` can be `null` when the stored target is missing.

## Design Rationale

### Why vault PGP signing instead of GPG?

`libra tag -s` signs an annotated tag and `libra tag -v` verifies it, but both go through a vault PGP key rather than a local GPG keyring. The mechanism differs from Git's GPG signing on purpose:

- **GPG key management is fragile**: developers frequently lose keys, let them expire, or misconfigure gpg-agent, leading to broken signing workflows. In CI/CD environments, managing GPG keyrings securely is an operational burden.
- **Vault-based signing is the intended path**: signing keys live in Libra's vault (see `--vault` on `libra init`) so cryptographic operations are delegated to a secure key store rather than requiring each developer to maintain local GPG keys. This centralizes trust and simplifies key rotation.
- **Not Git-interoperable**: because the armored signature is produced and checked through the vault PGP path, `libra tag -s` is *not* bit-compatible with `git tag -s`/`git tag -v`. A tag signed in Libra verifies with `libra tag -v`, not with Git's GPG verification, and vice versa.

`tag -v` accepts any certificate in the repository allowlist (active key, the generated
fallback, and archived `vault.gpg.history.<FPR>.pubkey` entries), so tags signed before a key
rotation stay verifiable. Revocation and expiry are evaluated at the **signature's own creation
time**: a tag signed while the key was still valid keeps verifying, while a signature made after
the key was revoked or had expired is refused.

`-s`/`--sign` implies an annotated tag and accepts `-m`, `-F`, or opens an editor when neither is given. `-u`/`--local-user <key-id>` implies `-s` (always signing even when `--no-sign` is also given), accepting and ignoring `<key-id>` for Git CLI compatibility. Libra intentionally does **not** read `GNUPGHOME`, `user.signingkey`, or `gpg.program`; all signing and verification operate exclusively through the repository vault, so signing failures come only from vault state (for example a missing unseal key).

### `--verify`

`libra tag -v [<name>...]` accepts zero or more tag names and verifies each named tag in command-line order without writing any repository state. Zero names succeeds with empty output; each valid tag prints `Good signature for tag '<name>'` to stdout. When one or more names fail (missing `error: tag '<name>' not found.`, non-annotated `error: tag '<name>' is not an annotated tag`, unsigned `error: tag '<name>' is not signed`, or bad signature `error: tag '<name>' has a bad signature`), verification still continues through all remaining names, prints every error line to stderr, attaches `details.verified` and `details.failed` in structured output, and exits 1.

### Why lightweight vs annotated distinction?

Libra preserves Git's two-tier tag model for on-disk format compatibility. Lightweight tags are simple ref pointers (ideal for temporary markers), while annotated tags store metadata useful for releases. A message source is the toggle: providing `-a`, `-m`, `-F`, or `-e` (which composes the message in an editor) creates an annotated tag, its absence creates a lightweight one. `-a` alone opens the editor, matching `git tag -a`.

## Parameter Comparison: Libra vs Git vs jj

| Feature | Git | Libra | jj |
|---------|-----|-------|----|
| Create lightweight | `git tag <name>` | `libra tag <name>` | `jj tag create <name>` |
| Tag a specific object | `git tag <name> <object>` | `libra tag <name> <object>` (unpeeled; commits, trees, blobs, and nested tags supported) | `jj tag set <name> -r <rev>` |
| Create annotated | `git tag -a -m "msg" <name>` | `libra tag -a -m "msg" <name>` (or `-m` / `-F` / `-e`) | Not supported (lightweight only) |
| Annotated message from file | `git tag -F <file> <name>` | `libra tag -F <file> <name>` (`-` for stdin) | N/A |
| Edit message in editor | `git tag -e <name>` (with `-a`/`-m`/`-F`) | `libra tag -a <name>` or `libra tag -e <name>` (composes annotated message; pre-filled by `-m`/`-F`) | N/A |
| List tags | `git tag -l` | `libra tag -l` | `jj tag list` |
| List with message | `git tag -l -n3` | `libra tag -l -n 3` | N/A |
| List by target | `git tag --points-at <obj>` | `libra tag --points-at <obj>` | N/A |
| Column layout | `git tag --column[=<options>]` | `libra tag --column[=<options>]` (always/auto/never + column/row/plain + dense/nodense; `--no-column` countermands) | N/A |
| Delete | `git tag -d <name>` | `libra tag -d <name>` | `jj tag delete <name>` |
| Force overwrite | `git tag -f <name>` | `libra tag -f <name>` | `jj tag create <name>` (always overwrites) |
| Sign tag | `git tag -s <name>` / `-u <key-id>` | `libra tag -s <name>` / `-u <key-id>` (external GPG/SSH when configured via `gpg.program`/`gpg.format=ssh`/`GNUPGHOME`/`user.signingkey`/`-u`, with vault PGP fallback) | N/A |
| Verify tag | `git tag -v [<name>...]` | `libra tag -v [<name>...]` (vault PGP) | N/A |
| Structured output | No | `--json` / `--machine` | `--template` |

## Error Handling

| Scenario | Error Code | Hint |
|----------|-----------|------|
| Tag already exists | `LBR-CONFLICT-002` | "delete it first with 'libra tag -d <name>'." |
| HEAD has no commit to tag | `LBR-REPO-003` | "create a commit first before tagging HEAD." |
| `<object>` cannot be resolved (unknown name, ambiguous short id, or a full id with no such object): "Failed to resolve '<object>' as a valid ref." | `LBR-CLI-003` | "use 'libra log --oneline' to see available commits." (exit 129; Git exits 128 — with the same line for an unknown name, after listing the candidates for an ambiguous id, and later, with `cannot update ref … nonexistent object` or `bad object type.`, for a full id with no such object) |
| Tag verification failure (`error: tag '<name>' not found.`, `error: tag '<name>' is not an annotated tag`, `error: tag '<name>' is not signed`, or `error: tag '<name>' has a bad signature`) | `LBR-CLI-003` (missing/non-annotated/unsigned) or `LBR-CONFLICT-002` (bad signature) | -- (exit 1; verifies all remaining named tags in order and reports `details.verified` and `details.failed`) |
| More than two positional arguments in create mode (`libra tag a b c`): "too many arguments" | `LBR-CLI-002` | -- (`fatal: too many arguments`, exit 129; Git exits 128) |
| `<commit>` goes through an unborn HEAD (`HEAD`, `@`, `HEAD~1`): "Cannot create tag: HEAD does not point to a commit" | `LBR-REPO-003` | "create a commit first before tagging HEAD." (exit 128, as in Git) |
| `<commit>` cannot be read: "failed to resolve '<commit>': the object store could not be read" | `LBR-IO-001` | "check that the repository is readable and retry." (exit 128) |
| `<commit>`'s object graph is corrupt (e.g. a tag whose target is missing): "failed to resolve '<commit>': its object graph is corrupt or incomplete" | `LBR-REPO-002` | "run 'libra fsck' to inspect missing objects." (exit 128) |
| Tag not found on delete (`error: tag '<name>' not found.`) | `LBR-CLI-003` | -- (exit 1, matches Git; missing names do not prevent deleting remaining existing names, and already-deleted entries are reported in `details.deleted` alongside `details.not_found`) |
| Duplicate existing tag name on delete (`error: could not delete references: multiple updates for ref 'refs/tags/<name>' not allowed`) | `LBR-CLI-002` | -- (exit 1; entire batch is rejected with zero deletions, `details.duplicates` lists the duplicates) |
| Unresolvable `--points-at` object (`error: malformed object name '<x>'`) | `LBR-CLI-003` | -- (exit 129, matches Git) |
| Unresolvable `--contains`/`--no-contains`/`--merged`/`--no-merged` object (`fatal: not a valid object name: '<x>'`) | `LBR-CLI-003` | "use 'libra log --oneline' to see available commits." |
| Missing tag name for --message/--file/--edit/--annotate/--trailer/--sign/--local-user/--force | `LBR-CLI-002` | "use 'libra tag <name>' to create or update a tag" (each option reports that a tag name is required) |
| `-m`/`-F`/`-e`/`-a`/`--trailer`/`-s`/`-u` combined with a non-create mode (list/delete/verify/filters) | `LBR-CLI-002` | "-m/--message, -F/--file, -e/--edit, -a/--annotate, --trailer, -s/--sign, and -u/--local-user are only valid when creating a tag" |
| Empty `--trailer` argument (`fatal: empty --trailer argument`) | `LBR-CLI-002` | -- (exit 129; Git prints `error:` + `fatal:` and exits 128. Validated before any write or editor launch) |
| Missing key before `=` or `:` in `--trailer` (`fatal: invalid trailer '<arg>': missing key before separator`) | `LBR-CLI-002` | -- (exit 129; Git prints `error:` + `fatal:` and exits 128. Validated before any write or editor launch) |
| `-n`/`--contains`/`--no-contains`/`--points-at`/`--merged`/`--no-merged` combined with `-d` or `-v`: "the '<opt>' option is only allowed in list mode" | `LBR-CLI-002` | -- (exit 129; Git exits 128. Checked in Git's option order before opening the repository, so `-d --points-at nosuch <tag>` reports the list-only mode error instead of `malformed object name`) |
| Invalid tag name on create (`fatal: '<name>' is not a valid tag name.`) | `LBR-CLI-002` | -- (exit 129; Git exits 128. Checked before resolving `<commit>`, reading `-F`, launching an editor, or writing any ref/object) |
| Invalid `--sort` key in any mode (create, delete, verify, or list) | `LBR-CLI-002` | "supported sort keys: refname, -refname, creatordate, -creatordate, objecttype, -objecttype, version:refname, -version:refname, v:refname, -v:refname, version:tag, -version:tag, v:tag, -v:tag" (validated before any write) |
| Invalid `tag.sort` config value in list mode (`error: bad config value '<v>' for 'tag.sort'`) | `LBR-CLI-002` | "fix the offending value with 'libra config tag.sort <key>' (refname, -refname, creatordate, -creatordate, objecttype, -objecttype, version:refname, -version:refname, v:refname, -v:refname, version:tag, -version:tag, v:tag, -v:tag)" (cleared by `--no-sort`) |
| Invalid `core.logAllRefUpdates` config value in create mode (`fatal: bad boolean config value '<v>' for 'core.logallrefupdates'`) | `LBR-CLI-002` | -- (exit 129; accepted values are Git booleans and `always`; checked in create mode before target resolution, editor launch, or any write) |
| Invalid `column.ui` or `column.tag` config value in list mode (`fatal: invalid column.<key> mode '<v>'`) | `LBR-CLI-002` | -- (exit 129; validated in list mode even under `-n` or `--json`; ignored in create/delete/verify mode) |
| Empty edited message (`-e` buffer is all comments/blank) | `LBR-REPO-003` | "write a non-comment message in the editor, or pass -m/--message." |
| No editor configured for `-e` (no GIT_EDITOR/core.editor/VISUAL/EDITOR, no TTY) | `LBR-REPO-003` | "set GIT_EDITOR, core.editor, VISUAL, or EDITOR" |
| Failed to resolve HEAD | `LBR-IO-001` or `LBR-REPO-002` | -- |
| Failed to serialize annotated tag | `LBR-REPO-005` | -- |
| Failed to store object | `LBR-IO-002` | -- |
| Failed to persist reference | `LBR-IO-002` | -- |
| Failed to delete tag (storage error; entire batch rolled back) | `LBR-IO-002` | -- |
| Failed to list tags (DB error) | `LBR-IO-001` | -- |
| Failed to list tags (corrupt object) | `LBR-REPO-002` | -- |
| A filtered listing (`--points-at`/`--contains`/`--no-contains`/`--merged`/`--no-merged`) meets a tag whose chain cannot be peeled (missing object or tag cycle): "tag '<name>' cannot be peeled to a commit: its tag chain is broken" | `LBR-REPO-002` | "run 'libra fsck' to inspect missing objects." |
| A filtered listing cannot read a tag's chain: "failed to read the tag chain of '<name>'" | `LBR-IO-001` | "check that the repository is readable and retry." |

## Wave AH Notes (`RBT-01`, `CSN-04`)

- **Atomic D/F conflict checks & `TAG_EDITMSG` preservation (`RBT-01` / `#533`)**: enforces atomic `refs/tags/*` directory/file conflict guards across SQLite and Redb (`foo` vs `foo/bar`) and preserves `.libra/TAG_EDITMSG` un-unlinked when editor-based tag creation fails (`TC-2919`).
- **Ancestry cycle detection (`RBT-01` / `#533`)**: `--contains`, `--no-contains`, `--merged`, and `--no-merged` use iterative active-path DFS to detect replace/graft cycles and fail with exit `128` (`TC-2863`).
- **External GPG/SSH signing & verification (`RBT-01` / `#533`)**: honors `gpg.program`, `gpg.format=ssh`, `GNUPGHOME`, `user.signingkey`, and `-u <key-id>` with vault PGP fallback only when external signing is unconfigured (`TC-2945`/`2955`/`2964`).
- **Format atoms & commit encoding (`RBT-01`, `CSN-04`)**: supports `%(tag)` and `%(trailers[:opts])` in `--format` (`TC-2853`/`2932`) and honors `i18n.commitEncoding`/`i18n.logOutputEncoding`.
