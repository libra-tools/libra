# `libra archive`

Create an archive from a committed tree snapshot.

## Synopsis

```bash
libra archive [OPTIONS] [TREEISH] [PATH]...
libra archive [--remote=<repo>] [--exec=<cmd>] --list
```

## Description

`libra archive` is analogous to `git archive`: it resolves a commit, tag, tree, or REV:path (including branches, annotated tags peeled to commits or trees, bare tree OIDs, and `HEAD:` or `HEAD:<subdir>`), walks that tree, and writes the tracked files as an archive. The command does not modify the working tree or index.

When `TREEISH` is omitted, the command archives `HEAD`. The default format is an uncompressed tar stream written to stdout. Use `--output <FILE>` when running from an interactive shell so binary archive bytes are written to a file instead of the terminal. When `PATH` arguments are provided after `TREEISH`, only matching files or directories inside that tree are archived.

By default, archive entry modification times use the committer time for a commit-sourced target (including annotated tags pointing to commits) and the current time for a tree object (bare tree OIDs, tags pointing to trees, or `REV:path`, sampled once per invocation and shared across writers and `--remote=.`). An explicit `--mtime` always takes precedence; ZIP timestamps before 1980 fall back to the MS-DOS ZIP epoch (`1980-01-01`).

Both tar and ZIP archives include explicit directory entries (`0755`, trailing `/`) emitted on demand immediately before their first surviving descendant, and verbose output includes directory entries in exact archive order. Empty subtrees and directories whose descendants are all filtered out are dropped without emitting empty directory entries.

Empty resolved trees and subtrees are valid archive targets:
- Commit-sourced plain/compressed tar archives emit a 10,240-byte stream whose only header is `pax_global_header` carrying `comment=<commit-oid>`, extracting no files or directories.
- Direct tree-sourced plain/compressed tar archives (such as `HEAD:` or an empty tree OID) emit 10,240 zero bytes.
- Specifying a non-empty `--prefix` on an empty target emits an empty archive with a prefix directory (`foo/`) in both tar and ZIP formats.
- Empty ZIP targets produce a valid empty ZIP with an empty entry list.
- Entries whose path is matched by the `export-ignore` attribute in the archived tree's `.gitattributes` or `.libra_attributes` files are omitted from the archive, so export-ignore can produce an empty archive when every matched file is excluded (whereas an unmatched pathspec or unborn `HEAD` still fails with `LBR-CLI-003`). `export-subst` expands Git `$Format:...$` placeholders when enabled on matching files (`GAW-03`).
- For both stdout and `-o` targets (including empty archives), output write failures return an error (`LBR-IO-002`), and file writes use atomic staging so existing files are not corrupted on failure.

## Options

| Flag | Short | Description | Default |
|------|-------|-------------|---------|
| `[TREEISH]` | | Commit, branch, tag, tree, or `REV:path` to archive | `HEAD` |
| `[PATH]...` | | Limit the archive to matching files or directories inside `TREEISH` | all files |
| `--list` | `-l` | List supported archive formats and exit (`tar, tgz, tar.gz, zip` plus repository-local tar filter names) | false |
| `--format <FMT>` | `-f` | Archive format: `tar`, `tar.gz`, `tgz`, `tar.bz2`, `tbz2`, `tbz`, or `zip`. Omitted: inferred from the `-o` extension (`out.zip` → zip, `out.tar.gz` → tar.gz), falling back to `tar` | inferred from `-o` |
| `--output <FILE>` | `-o` | Write archive bytes atomically to a file instead of stdout | stdout |
| `--prefix <PREFIX>` | | Prepend a relative directory prefix to each archived path. Repeatable: each prefix applies to following add-file options (`--add-file` / `--add-virtual-file`), and the final prefix applies to tree entries (`--prefix=` clears it). | none |
| `--verbose` | `-v` | Report each archived path (prefix applied) to stderr; verbose output includes directory entries | false |
| `--add-file=<file>` | | Add an untracked regular file from the working tree at its relative path (under the preceding `--prefix`). Repeatable; not subject to `[PATH]...`; rejects symlinks, non-regular files, absolute paths, and `..`. | none |
| `--add-virtual-file=<path>:<content>` | | Add an inline file whose virtual file content comes from the command line without reading the working tree. Supports Git C-style quoted paths (`"a:b":content`); repeatable; rejects empty names, missing colons, unclosed quotes, absolute paths, `..`, and `.libra`. | none |
| `--worktree-attributes` | | Evaluate `export-ignore` from the working tree root attribute files instead of the archived tree. | false |
| `--remote=<repo>` | | Archive from a remote repository (current repository `.`, another local path/URL, or configured remote). Mutually exclusive with `--add-file`/`--add-virtual-file`; refuses unreachable OIDs unless `uploadarchive.allowUnreachable=true` is configured (`GAW-03`). Local `file://` URLs use platform path rules (Windows `file:///D:/repo` resolves to `D:\repo`); local Git repositories delegate to `git-upload-archive` when it is on `PATH`, otherwise to `git upload-archive`. | none |
| `--exec=<cmd>` | | Path to the remote `upload-archive` command used with `--remote=<repo>` (`GAW-03`). | default upload-archive |
| `-0`..`-9` / `--compression-level <0-9>` | | Compression level for `tar.gz`/`tar.bz2`/`zip` (ignored for plain `tar`). Repeated flags obey last-one-wins across `-0`..`-9` and `--compression-level`. ZIP level 0 uses Stored and 1–9 use Deflated; bzip2 maps 0 to 1. | format default |
| `--mtime <time>` | | Set the modification time of all archive entries. Accepts `YYYY-MM-DD`, `YYYY-MM-DD HH:MM:SS ±HHMM`, RFC 3339, ISO 8601 basic numeric offsets (`YYYY-MM-DDTHH:MM:SS±HHMM`), relative dates, or a Unix timestamp. | committer time (commit) / current time (tree) |
| `--end-of-options` | | Supports archive-local --end-of-options: stops archive option parsing and numeric `-0`..`-9` recognition so trailing tokens are treated as positional arguments. | N/A |

`--prefix <PREFIX>` must be relative. Absolute prefixes and prefixes containing `..` path components are rejected to prevent archive path traversal.

`PATH` arguments must also be relative, valid UTF-8, and must not contain `..`. Directory pathspecs include all matching files below that directory. Plain names, wildcards, and the `:(glob)`/`:(literal)`/`:(icase)`/`:(exclude)`/`:(attr:...)` magic forms (including `:(attr:...)` evaluated against the archived tree in bare repositories, `GAW-03`/`PLM-01`) all match through the shared pathspec engine (`--literal-pathspecs` turns them literal).

On Unix, `tar`, `tar.gz`, and `tar.bz2` preserve raw non-UTF-8 bytes in `--output`, `--prefix`, `--add-file`, and `--add-virtual-file` paths. `zip` supports non-UTF-8 `--output` paths and fails closed with `LBR-IO-002` when any archive entry path is not valid UTF-8.

### Custom Tar Filters & Format Listing (`--list` / `--remote=<repo> --list`)

- Outside a repository, `libra archive --list` prints the built-in Git-compatible formats (`tar, tgz, tar.gz, zip`, one per line) without creating a repository; explicit `--format=tar.bz2` / `tbz2` / `tbz` remain supported.
- Custom tar filter commands configured via `tar.<name>.command` (read via read-only config cascade including local/global/system and `-c` overrides) are both listed by `--list` (preserving subsection case) and executed when selected via `--format=<name>` or inferred from `-o` (`GAW-03`).
- With `--remote=<repo> --list`, only remote-enabled filters (`tar.<name>.remote=true` alongside a valid `tar.<name>.command`) are appended after the built-in formats.
- In both local and remote modes, `--list` rejects extra command line parameters (including after `--end-of-options`) and fails closed with empty stdout on invalid filter config or repository config read errors.

## Examples

```bash
# Write HEAD as an uncompressed tar archive.
libra archive -o project.tar

# Write a gzip-compressed release archive.
libra archive --format=tar.gz --prefix=project-v1.0/ -o project-v1.0.tar.gz v1.0

# Write an uncompressed (Stored) ZIP archive using Git numeric shorthand.
libra archive --format=zip -0 -o stored.zip HEAD

# Archive a bare tree or subtree with a fixed ISO 8601 basic-offset mtime.
libra archive --mtime='2026-01-02T03:04:05+0530' -o src.tar HEAD:src

# Apply distinct prefixes to multiple added files and reset prefix for the tree.
libra archive --prefix=one/ --add-file=NOTES.txt --prefix=two/ --add-virtual-file=hello:world --prefix= -o release.tar HEAD

# List built-in and repository-local filter formats (or remote-enabled filters only).
libra archive --list
libra archive --remote=. --list
```

## Output

On success, `libra archive` writes archive bytes to stdout or atomically to the path passed with `--output <FILE>`. It does not print a separate success message.

Tar archives preserve regular files, executable file modes, symlinks, explicit directories, nested paths, empty files, and Unicode/raw Unix filenames, padded to standard 10,240-byte tar records. Commit-sourced tar archives include a `pax_global_header` recording `comment=<commit-oid>`. The `tar`, `tar.gz`, and `tar.bz2` writers emit POSIX PAX extended headers (and GNU LongName/LongLink where applicable) for long paths, long link targets, and extended metadata (`GAW-03`).

Zip archives write directly to seekable staged output files for `-o` (and buffer boundedly in memory for stdout).

## Error Handling

| Scenario | StableErrorCode |
|----------|-----------------|
| Unknown `TREEISH`, blob target, or unborn `HEAD` | `LBR-CLI-003` |
| `PATH` does not match any archived file or subtree | `LBR-CLI-003` |
| Unreachable OID with `--remote=.` when `uploadarchive.allowUnreachable` is not true | `LBR-CLI-003` |
| Unknown `--format <FMT>` value or extra `--list` parameters | `LBR-CLI-002` |
| Unsafe `--prefix`, `--add-file`, `--add-virtual-file`, or `PATH` | `LBR-CLI-002` |
| Invalid `--mtime`, invalid filter config, or `--remote` combined with extra files | `LBR-CLI-002` |
| Unsupported remote transport or remote `upload-archive` failure | `LBR-UNSUPPORTED-001` / `LBR-IO-001` |
| `--add-file=<file>` path is missing or unreadable | `LBR-IO-001` |
| `--add-file=<file>` is a symlink, directory, FIFO, or non-regular file | `LBR-CLI-002` |
| Referenced repository object cannot be read | `LBR-REPO-002` |
| Blob content or repository config cannot be read | `LBR-IO-001` |
| Output file cannot be created/written, symlink output target, or non-UTF-8 ZIP entry path | `LBR-IO-002` |

Failure output uses Libra's standard structured CLI error report.

## Wave AG Notes (`GIC-09`)

- Honors global `--attr-source=<tree-ish>` / `GIT_ATTR_SOURCE` (with bounded tag peeling) and bare-repository `<storage>/info/attributes` pinned no-follow loading for attribute evaluation (`export-ignore`, `export-subst`, and `:(attr:...)` pathspecs), closing `DEFER-AR-15` (`TC-0146`, `TC-1065`; `GIC-09` / `#801`).
