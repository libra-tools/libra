# Libra Command Reference

This directory contains detailed documentation for all Libra CLI commands. Each document includes a synopsis, option reference, human and structured (JSON) output examples, design rationale, and a parameter comparison with Git and jj.

Compatibility is tracked at two levels: each command page describes the
user-facing behavior of that command, while
[`COMPATIBILITY.md`](../../COMPATIBILITY.md#sub-face-compatibility-grading-p0p1-touched-commands)
grades the P0/P1 command surface by sub-face (`common-user-flow`,
`porcelain-machine`, `conflict-aware`, `config-aware`, and
`plumbing-compatible`). Use the sub-face table when a script depends on a
specific Git-compatible surface such as porcelain output, conflict handling, or
plumbing syntax.

Repository-local VCS hooks are documented separately in
[Repository hooks](repository-hooks.md); the hidden `libra hooks` command is an
unrelated AI-agent event ingestion surface.

## Global Flags

Every Libra command accepts the following global flags:

| Flag | Short | Description |
|------|-------|-------------|
| `--json` | `-J` | Output as JSON (formats: `pretty`, `compact`, `ndjson`) |
| `--machine` | | Strict machine mode (implies `--json=ndjson --no-pager --color=never --quiet`) |
| `-C <path>` | | Change to `<path>` before running the command; repeatable in order and usable after other global flags. Empty path is a no-op. |
| `-c <key>[=<value>]` | | Override a configuration key for this invocation only (pre-subcommand root flag only — distinct from local `-c` on `diff`/`grep`/`shortlog`/`ls-files`/`commit`/`branch`; repeatable, last wins; valueless `-c <key>` creates an implicit-null entry like Git; protected keys fail closed with `LBR-CLI-002` and value-free diagnostics). |
| `--bare` | | Treat the current directory as a bare repository for this invocation without persisting `core.bare`; with `init`, same as `init --bare`; refuses worktree-requiring commands pre-mutation unless overridden by `--work-tree`/`GIT_WORK_TREE` (bare-capable exceptions: rev-vs-rev `diff`, rev `grep`, `reset --soft`, `apply`, `diff-index`). |
| `--git-dir=<path>` / `--git-dir <path>` | | Use `<path>` as the repository storage directory. |
| `--work-tree=<path>` / `--work-tree <path>` | | Use `<path>` as the work tree (overrides both `core.bare=true` and global `--bare` per Git `setup.c` precedence). |
| `--attr-source=<tree-ish>` | | Read `.gitattributes` / `.libra_attributes` from `<tree-ish>` (with bounded tag peeling) instead of the working tree; overrides `GIT_ATTR_SOURCE`. |
| `--no-lazy-fetch` | | Disable on-demand promisor lazy fetching of missing objects for this invocation; paired with `GIT_NO_LAZY_FETCH`. |
| `--no-replace-objects` | | Bypass `refs/replace/*` object substitution for this invocation; paired with `GIT_NO_REPLACE_OBJECTS` and `GIT_REPLACE_REF_BASE`. |
| `GIT_DIR` | env | Repository storage directory; overridden by `--git-dir`. |
| `GIT_WORK_TREE` | env | Non-empty work tree root; overridden by `--work-tree`, and overrides both `core.bare=true` and global `--bare`. |
| `GIT_ATTR_SOURCE` | env | Default tree-ish attribute source; overridden by `--attr-source`. |
| `GIT_NO_LAZY_FETCH` | env | Disable promisor lazy fetching when set to a truthy value (`1`/`true`/`yes`/`on`). |
| `GIT_REFLOG_ACTION` | env | Override the reflog action prefix recorded by reflog-writing commands (e.g. `rebase`). |
| `LIBRA_TRACE` / `GIT_TRACE` | env | Enable Git-compatible `trace: built-in:` (with shell-quoted args & secret/URL redaction), `trace: run_command:`/`trace: exec:`, child env inheritance, and `0o600` `O_NOFOLLOW` file sinks (`LIBRA_TRACE` takes precedence over `GIT_TRACE`). |
| `alias.<name>` | config | Expand an unknown subcommand from `-c`/local/global/system config (with read-only Git-layout `[alias]` fallback) using POSIX-style quoting; `!`-prefixed shell aliases execute via the platform shell at repo toplevel with `GIT_PREFIX` and exit-code propagation. |
| `--no-pager` | | Disable pager (`less`) |
| `--color` | | When to use colors (`auto`, `never`, `always`) |
| `--no-color` | | Disable colors; equivalent to `--color=never` |
| `--quiet` | `-q` | Suppress stdout |
| `--exit-code-on-warning` | | Return exit code 9 on warnings |
| `--progress` | | Control progress output (`json`, `text`, `none`, `auto`) |
| `--sync-data` | | fsync object writes and parent directories; also `LIBRA_SYNC_DATA=1`, with additional write cost. |
| `--offline` | | Read objects only from local storage; never fetch missing objects from the durable tier. |
| `--max-connections <N>` | | Bound remote connections/requests (default 16; 0 means 1); also `LIBRA_MAX_CONNECTIONS`. |
| `--literal-pathspecs` | | Treat pathspecs as literal (no glob, no `:(magic)`). Also `GIT_LITERAL_PATHSPECS=1`. An unrecognized `GIT_LITERAL_PATHSPECS` value warns once and is treated as disabled (Git refuses to run; ADR-AU-06 §3). |
| `--no-literal-pathspecs` | | Cancel `--literal-pathspecs` / `GIT_LITERAL_PATHSPECS` (last flag wins). |

## Command Index

### Repository Setup

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra init` | | Create a new Libra repository with SQLite-backed metadata, vault signing, and optional Git import | [init.md](init.md) |
| `libra clone` | | Clone a remote repository with vault bootstrapping, shallow clone, and single-branch support | [clone.md](clone.md) |
| `libra config` | `cfg` | Manage repository-local and user-global configuration with vault-backed secret encryption | [config.md](config.md) |
| `libra completions` | | Generate a shell completion script (`bash`/`zsh`/`fish`/`powershell`/`elvish`) from the live CLI | [completions.md](completions.md) |
| `libra version` | | Print Libra's version identity and stable default build options | [version.md](version.md) |

### Staging & Working Tree

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra add` | | Stage file changes from the working tree into the index | [add.md](add.md) |
| `libra checkout-index` | | Copy files from the index to the working tree (`git checkout-index`) | [checkout-index.md](checkout-index.md) |
| `libra rm` | `remove`, `delete` | Remove files from the working tree and/or the index | [rm.md](rm.md) |
| `libra mv` | | Move or rename files, directories, or symlinks | [mv.md](mv.md) |
| `libra restore` | `unstage` | Restore working tree files or unstage changes from the index | [restore.md](restore.md) |
| `libra clean` | | Remove untracked files from the working tree (requires `-n` or `-f`) | [clean.md](clean.md) |
| `libra stash` | | Save and restore temporary changes with push/pop/list/apply/drop subcommands | [stash.md](stash.md) |
| `libra status` | `st` | Show the state of the working tree, staging area, and upstream tracking | [status.md](status.md) |
| `libra dirty` | | Advisory dirty-set marks for the status cache (Libra extension) | [dirty.md](dirty.md) |
| `libra revision` | | Revision ordinal index over first-parent chains (Libra extension) | [revision.md](revision.md) |
| `libra commit-tree` | `git commit-tree` | Create a commit object from a tree (plumbing) | [commit-tree.md](commit-tree.md) |
| `libra auth` | | Host-scoped HTTP token auth (Libra extension) | [auth.md](auth.md) |
| `libra service` | | Headless local service: notification bus + dirty-mark ingestion (Libra extension) | [service.md](service.md) |

### Commits & History

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra commit` | `ci` | Record staged changes as a new commit with optional vault signing and conventional format | [commit.md](commit.md) |
| `libra am` | | Apply plain-text format-patch mails with continue/skip/abort recovery | [am.md](am.md) |
| `libra format-patch` | | Generate Git-consumable plain or MIME mbox patch series | [format-patch.md](format-patch.md) |
| `libra log` | `hist`, `history` | Show commit history with graph, patch, stat, and custom format support | [log.md](log.md) |
| `libra logfile` | | Inspect the tracing log-file configuration (path, rotation, filter, size) | [logfile.md](logfile.md) |
| `libra shortlog` | `slog` | Summarize reachable commits grouped by author | [shortlog.md](shortlog.md) |
| `libra show` | | Display a commit, tag, tree, blob, or `REV:path` content | [show.md](show.md) |
| `libra diff` | | Compare differences between HEAD, index, working tree, or two revisions | [diff.md](diff.md) |
| `libra diff-tree` | | Diff between two trees or merge commits (`-c`/`--cc`, `--combined-all-paths`, `-z`, `-C`) | [diff-tree.md](diff-tree.md) |
| `libra diff-index` | | Diff a tree against the working tree (git diff-index) | [diff-index.md](diff-index.md) |
| `libra diff-files` | | Diff the index against the working tree (git diff-files) | [diff-files.md](diff-files.md) |
| `libra diff-pairs` | | Compute diff output from NUL-terminated raw diff file pairs on stdin (git diff-pairs) | [diff-pairs.md](diff-pairs.md) |
| `libra fast-export` | | Emit multi-ref/range history, tags, and notes as a Git fast-import stream | [fast-export.md](fast-export.md) |
| `libra fast-import` | | Import quoted/inline/tag/notes fast-import streams with atomic ref publication | [fast-import.md](fast-import.md) |
| `libra blame` | | Trace each line of a file to its introducing commit | [blame.md](blame.md) |
| `libra describe` | `desc` | Find the nearest reachable tag and format as `tag-N-g<abbrev>` | [describe.md](describe.md) |
| `libra name-rev` | | Find symbolic names for given revisions (`git name-rev`) | [name-rev.md](name-rev.md) |
| `libra range-diff` | | Compare two commit ranges (`git range-diff`) | [range-diff.md](range-diff.md) |
| `libra grep` | | Search for patterns in tracked files with regex, revision, and index support | [grep.md](grep.md) |
| `libra reflog` | | View, delete, or check existence of reference change logs | [reflog.md](reflog.md) |
| `libra rev-list` | | List commit objects reachable from a revision | [rev-list.md](rev-list.md) |
| `libra rev-parse` | | Parse revision names, abbreviate refs, and print repository paths | [rev-parse.md](rev-parse.md) |

### Branching & Navigation

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra branch` | `br` | Create, delete, rename, list, and inspect branches | [branch.md](branch.md) |
| `libra metadata` | | Branch/repo metadata key-value store (protect/archive/lineage foundation) | [metadata.md](metadata.md) |
| `libra tag` | | Create, list, or delete lightweight and annotated tags | [tag.md](tag.md) |
| `libra switch` | `sw` | Switch branches, create new branches, or detach HEAD with fuzzy suggestions | [switch.md](switch.md) |
| `libra checkout` | | Branch compatibility surface and explicit `--` path-restore alias; prefer `switch` / `restore` | [checkout.md](checkout.md) |
| `libra show-branch` | | Show branches and their commits (`git show-branch`) | [show-branch.md](show-branch.md) |

### History Manipulation

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra reset` | | Move HEAD and optionally reset index or working directory | [reset.md](reset.md) |
| `libra merge` | | Fast-forward merge a branch into the current branch | [merge.md](merge.md) |
| `libra fmt-merge-msg` | | Produce a merge commit message from `FETCH_HEAD` or stdin | [fmt-merge-msg.md](fmt-merge-msg.md) |
| `libra mergetool` | | Resolve ordinary content conflicts using a configured external tool | [mergetool.md](mergetool.md) |
| `libra merge-file` | | Three-way merge of three files (git merge-file) | [merge-file.md](merge-file.md) |
| `libra merge-base` | | Find the best common ancestor(s) of two commits | [merge-base.md](merge-base.md) |
| `libra merge-tree` | | Perform a merge without touching the index or working tree (`git merge-tree`) | [merge-tree.md](merge-tree.md) |
| `libra rebase` | `rb` | Reapply commits on top of another base tip with conflict resolution | [rebase.md](rebase.md) |
| `libra cherry-pick` | `cp` | Apply changes from existing commits onto the current branch | [cherry-pick.md](cherry-pick.md) |
| `libra revert` | | Create a new commit that undoes changes from a specified commit | [revert.md](revert.md) |
| `libra replace` | | Substitute one object for another on read (refs/replace) | [replace.md](replace.md) |
| `libra rerere` | | Reuse recorded conflict resolutions | [rerere.md](rerere.md) |
| `libra bisect` | | Binary search to find the commit that introduced a bug; supports `start` / `bad` / `good` / `reset` / `skip` / `log` / `run` / `view` | [bisect.md](bisect.md) |
| `libra bundle` | | Create, verify, inspect, and unbundle Git v2 bundles | [bundle.md](bundle.md) |

### Remote Operations

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra remote` | | Manage remote repositories: add, remove, rename, inspect URLs, prune stale refs | [remote.md](remote.md) |
| `libra fetch` | | Download objects and update remote-tracking refs from one or all remotes | [fetch.md](fetch.md) |
| `libra ls-remote` | | List references advertised by a remote repository without fetching objects | [ls-remote.md](ls-remote.md) |
| `libra push` | | Send local commits and objects to a remote with LFS integration | [push.md](push.md) |
| `libra pull` | | Fetch and fast-forward merge into the current branch | [pull.md](pull.md) |
| `libra open` | | Open the repository's remote URL in the system browser | [open.md](open.md) |
| `libra lfs` | | Manage Large File Storage: track, lock, unlock, list LFS files | [lfs.md](lfs.md) |
| `libra credential` | | Vault-backed Git credential helper (fill/store/erase) | [credential.md](credential.md) |
| `libra login` | | Authenticate to a Libra host (`/api/cli/*`) and store a host-scoped session token | [login.md](login.md) |
| `libra logout` | | Clear stored Libra host session tokens (`--all` / `--local-only`) | [logout.md](logout.md) |
| `libra whoami` | | Report the identity for a stored Libra host session token | [whoami.md](whoami.md) |

### Cloud & Storage

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra cloud` | | Cloud backup and restore operations via Cloudflare D1/R2 | [cloud.md](cloud.md) |
| `libra cache` | | Inspect the tiered-storage / LRU cache configuration (type, threshold, budget) | [cache.md](cache.md) |
| `libra publish` | | Removed. Use `libra cloud` for repository backup | [publish.md](publish.md) |
| `libra worktree` | `wt` | Manage multiple working trees attached to the repository | [worktree.md](worktree.md) |

### AI & Development

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra code` | | Removed. Capture external agents with `libra agent` | [code.md](code.md) |
| `libra code-control` | | Removed with `libra code`. Use `libra agent` | [code-control.md](code-control.md) |
| `libra automation` | | List, run, and inspect AI automation rules | [automation.md](automation.md) |
| `libra usage` | | Removed. Usage stats only served the deleted developer agent | [usage.md](usage.md) |
| `libra graph` | | Removed. Use `libra --json agent graph <session>` for the capture graph | [graph.md](graph.md) |
| `libra sandbox` | | Inspect AI sandbox diagnostics, including OS backend availability and downgrade warnings | [sandbox.md](sandbox.md) |
| `libra agent` | | Manage external-agent capture, checkpoints, hooks, and RPC adapters | [agent.md](agent.md) |

### Low-Level & Inspection

| Command | Alias | Description | Doc |
|---------|-------|-------------|-----|
| `libra apply` | | Check whether a unified-diff patch applies (`--check`) | [apply.md](apply.md) |
| `libra mailinfo` | | Extract metadata, message body, and patch text from one email patch | [mailinfo.md](mailinfo.md) |
| `libra cat-file` | | Inspect Git objects and AI objects by type, size, or pretty-printed content | [cat-file.md](cat-file.md) |
| `libra check-attr` | | Report Git/Libra attributes (e.g. `filter`, `diff`, `export-ignore`) for pathnames | [check-attr.md](check-attr.md) |
| `libra check-mailmap` | | Resolve `Name <email>` contacts through `.mailmap` | [check-mailmap.md](check-mailmap.md) |
| `libra check-ignore` | | Report which pathnames are excluded by Git/Libra ignore rules | [check-ignore.md](check-ignore.md) |
| `libra fsck` | | Verify the integrity of objects, refs, and index in a Libra repository | [fsck.md](fsck.md) |
| `libra hash-object` | | Compute Git-compatible blob object IDs from files or standard input | [hash-object.md](hash-object.md) |
| `libra write-tree` | | Write the current index out as a tree object | [write-tree.md](write-tree.md) |
| `libra mktree` | | Build one or more tree objects from `ls-tree`-formatted entries on stdin (`-z`, `--missing`, `--batch`) | [mktree.md](mktree.md) |
| `libra mktag` | | Create a tag object with extra validation (`git mktag`) | [mktag.md](mktag.md) |
| `libra read-tree` | | Read a tree object into the index (index-only) | [read-tree.md](read-tree.md) |
| `libra update-index` | | Modify the index directly (add/remove/cacheinfo) | [update-index.md](update-index.md) |
| `libra var` | | Print `GIT_AUTHOR_IDENT` / `GIT_COMMITTER_IDENT` | [var.md](var.md) |
| `libra update-ref` | | Safely update, create, or delete refs, worktree-scoped pseudo-refs, and symbolic refs (`--stdin` supported) | [update-ref.md](update-ref.md) |
| `libra verify-commit` | | Check the OpenPGP (GPG / repository vault) or SSH signature of commits | [verify-commit.md](verify-commit.md) |
| `libra verify-pack` | | Validate pack index files against their pack archives | [verify-pack.md](verify-pack.md) |
| `libra count-objects` | | Count unpacked objects and their disk consumption (`-v`, `-H`) | [count-objects.md](count-objects.md) |
| `libra prune` | | Remove unreachable loose objects, with dry-run and expiry controls | [prune.md](prune.md) |
| `libra show-ref` | | List local refs (branches, tags, HEAD) and their object IDs | [show-ref.md](show-ref.md) |
| `libra symbolic-ref` | | Read or update the symbolic HEAD ref | [symbolic-ref.md](symbolic-ref.md) |
| `libra index-pack` | | Build a `.idx` pack index file for an existing `.pack` archive (hidden) | [index-pack.md](index-pack.md) |
| `libra hooks` | | Claude Code / Codex hook entry point, with a legacy Gemini entry (hidden); OpenCode uses `libra agent hooks opencode` | [hooks.md](hooks.md) |

## Unsupported Git Transport Commands

| Git command | Libra status | Safe workflow | Doc |
|-------------|--------------|---------------|-----|
| `git send-email` | No `libra send-email`; Libra performs no SMTP delivery | Generate with `libra format-patch`, then validate/send with stock Git or another mailer | [send-email.md](send-email.md) |
| `git fetch-pack` | Confirmed intentionally unsupported (`LBR-CLI-001`, exit 129); wire negotiation is embedded | Use [`libra fetch`](fetch.md) or [`libra clone`](clone.md) directly | [fetch.md](fetch.md) |

### Additional registered commands

These entries complete the current CLI index. `media` requires a build with the `fastcdc` feature; hidden plumbing entries are not ordinary user commands.

| Command | Availability | Description | Doc |
|---|---|---|---|
| `libra alternates` | public | Manage alternate object stores | [alternates.md](alternates.md) |
| `libra archive` | public | Create an archive from a tree | [archive.md](archive.md) |
| `libra commit-graph` | public | Write and verify Git `CGPH` v1 commit-graph files and split chains | [commit-graph.md](commit-graph.md) |
| `libra deps` | public | Manage the file dependency graph | [deps.md](deps.md) |
| `libra file` | public | Inspect object-level operations and payload erasure | [file.md](file.md) |
| `libra for-each-ref` | public | Format and filter references | [for-each-ref.md](for-each-ref.md) |
| `libra gc` | public | Clean up repository objects and refs | [gc.md](gc.md) |
| `libra hydrate` | public | Hydrate working-tree content on demand | [hydrate.md](hydrate.md) |
| `libra investigate` | public | Run read-only external-agent investigations | [investigate.md](investigate.md) |
| `libra layer` | public | Manage never-committed local working-tree overlays | [layer.md](layer.md) |
| `libra ls-files` | public | List index and working-tree paths | [ls-files.md](ls-files.md) |
| `libra ls-tree` | public | List tree object contents | [ls-tree.md](ls-tree.md) |
| `libra maintenance` | public | Run repository maintenance tasks | [maintenance.md](maintenance.md) |
| `libra media` | fastcdc feature only | FastCDC LFS media chunking | [media.md](media.md) |
| `libra mega2` | public | Browse a Mega2 remote repository | [mega2.md](mega2.md) |
| `libra notes` | public | Manage commit notes | [notes.md](notes.md) |
| `libra op` | public | Inspect and restore command-level operation history | [op.md](op.md) |
| `libra pack-objects` | hidden plumbing | Create a pack from object IDs on stdin | [pack-objects.md](pack-objects.md) |
| `libra pack-refs` | public | Pack loose references atomically into `.libra/packed-refs` | [pack-refs.md](pack-refs.md) |
| `libra multi-pack-index` | hidden plumbing | Write a multi-pack index (`objects/pack/multi-pack-index`) | [multi-pack-index.md](multi-pack-index.md) |
| `libra repack` | public | Combine repository objects into a pack | [repack.md](repack.md) |
| `libra review` | public | Run read-only external-agent code reviews | [review.md](review.md) |
| `libra sparse-checkout` | public | Reduce the working tree to a subset of tracked files (cone/non-cone) | [sparse-checkout.md](sparse-checkout.md) |
| `libra sparse-view` | public | Manage read-only sparse view filters | [sparse-view.md](sparse-view.md) |
| `libra submodule` | public | Initialize, update, and inspect nested submodule repositories | [submodule.md](submodule.md) |
| `libra upgrade` | public | Check the signed stable channel and upgrade the installation | [upgrade.md](upgrade.md) |

## Upgrading after the removal of `libra memory`

Remove calls to `libra memory` (`status`, `list`, `show`, `recall`, `search`, `rebuild`)
and handlers for the retired error codes `LBR-MEMORY-001` through `LBR-MEMORY-004`
from scripts. Git history and agent records remain available.

Existing SQLite repositories retain their migration receipts
(`2026092901_memory_core` and `2026092902_memory_path_search`) and any derived
Memory tables. Redb export and migration skip the five projection tables
(`memory_episode`, `memory_episode_evidence`, `memory_projection_state`,
`memory_episode_path`, `memory_episode_search_doc`) and the optional
`memory_episode_fts*` index and shadow tables.

## Structured Output Envelope

All commands that support `--json` / `--machine` return a consistent JSON envelope:

```json
{
  "ok": true,
  "command": "<command-name>",
  "data": { ... }
}
```

On error:

```json
{
  "ok": false,
  "command": "<command-name>",
  "error": {
    "code": "LBR-XXX-NNN",
    "message": "Human-readable error description",
    "hint": "Suggested fix or next step"
  }
}
```

## Error Code Namespaces

| Prefix | Domain |
|--------|--------|
| `LBR-REPO-*` | Repository state errors (not a repo, corrupt objects, missing refs) |
| `LBR-CLI-*` | CLI argument validation errors (invalid flags, missing required args) |
| `LBR-NET-*` | Network and transport errors (timeout, DNS, protocol failure) |
| `LBR-AUTH-*` | Authentication, authorization, and credential errors |
| `LBR-FS-*` | Filesystem errors (permission denied, disk full, path encoding) |
| `LBR-IDX-*` | Index/staging area errors (corrupt index, lock contention) |
| `LBR-OBJ-*` | Object storage errors (missing object, hash mismatch) |
| `LBR-VAULT-*` | Vault and encryption errors (unseal failure, key generation) |

## Design Philosophy

Libra's command-line interface is designed with these principles:

1. **Git compatibility where it makes sense** — Most commands mirror Git's flag names and behavior so existing muscle memory transfers directly.
2. **Structured output as a first-class citizen** — `--json` and `--machine` are global flags, and structured output is enabled command-by-command as each surface is modernised. Individual command pages document the currently stable machine-readable contract.
3. **SQLite over flat files** — Refs, config, and metadata are stored in SQLite for transactional consistency and atomic updates.
4. **Security by default** — Vault-backed secret encryption and an initialized repository PGP key are provisioned out of the box (with commit signing opt-in via `-S`/`--gpg-sign`, `commit.gpgSign=true`, or `vault.signing=true`, matching Git's unsigned default).
5. **Explicit over implicit** — Commands like `clean` require `-f` or `-n`; `status --exit-code` is an explicit opt-in rather than Git's ambiguous exit code behavior.
6. **Actionable errors** — Every error includes a stable code (`LBR-*`), a human-readable message, and a hint for resolution.
7. **AI-native development** — External-agent capture (`libra agent`) observes Claude/Codex/OpenCode sessions into versioned checkpoints; read-only `review` / `investigate` run supervised agents (the `libra code` Web UI was removed in 0.23.0).
8. **Cloud-native storage** — Built-in tiered storage (S3/R2) and cloud backup (D1/R2) for distributed monorepo workflows.
