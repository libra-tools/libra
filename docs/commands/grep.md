# `libra grep`

Search for patterns in tracked files.

## Synopsis

```
libra grep [OPTIONS] [-e] <PATTERN> [<rev>...] [[--] <path>...]
libra grep -e <pattern> [-e <pattern>...] [<rev>...] [[--] <path>...]
libra grep -f <file> [<rev>...] [[--] <path>...]
```

## Description

`libra grep` searches for text patterns in tracked files. By default it searches the working tree, and it can also search the index (`--cached`) or historical revisions via positional `<rev>` arguments (Git syntax, prefixed with `<rev>:`) or via `--tree <revision>` (Libra extension, unprefixed). Patterns are interpreted as regular expressions unless `--fixed-strings` (alias `--fixed-string`) is specified.

### Positional arguments

Once any effective pattern token is supplied (`-e` values, non-empty lines from `-f`, or boolean operators other than a lone `--or`), every positional argument is classified as a revision or path — pass extra patterns with `-e` instead of trailing positionals. Otherwise the first positional argument is the pattern (a leading `--` terminates options and passes the next token as the pattern).

Arguments before `--` are resolved as revisions from left to right (commits, annotated tags peeled to their target, tree objects, `<rev>:<path>` trees, and blobs):
- If `--` is present, every argument before `--` must resolve as a revision (`unable to resolve revision: <arg>`), and arguments after `--` are pathspecs without existence checks.
- Without `--`, an argument that resolves as both a revision and an existing path fails with `ambiguous argument '<arg>': both revision and filename` (separate with `--`). The first non-revision starts the path segment; each unseparated path must exist or look like a glob/magic pathspec, otherwise the first path fails with `ambiguous argument '<arg>': unknown revision or path not in the working tree.` and subsequent paths (or any unseparated path under `--no-index`/`--untracked`) fail with `<arg>: no such path in the working tree.` (exit `128` under `--no-index`/`--untracked`, matching Git `verify_filename`).
- Positional revisions cannot be combined with `--cached` (`both --cached and trees are given`), `--tree` (`--tree cannot be used with revision arguments`), or `--no-index`/`--untracked` (`--no-index or --untracked cannot be used with revs`, exit `128`; any positional argument before `--` under `--no-index`/`--untracked` is rejected immediately). Expression options (`-e`/`--regexp`/`-f`/`--file`) must come before positional arguments.
- Under `--no-index`, every pathspec must stay within the search tree boundary (the worktree root inside a repository, or the current working directory outside a repository); escaping paths such as `..` or `../tig` fail closed with `'<path>' is outside the directory tree` (`LBR-CLI-002`, exit `128`, empty stdout). Traversal pins directory descriptors (`beneath`) and never follows symbolic links, skips FIFOs/sockets/devices without blocking, and reads regular files with a 512 KiB size bound (note: on non-Unix or residual TOCTOU replacement windows between pre-check and open, see `DEFER-GR-02` / `DEFER-GR-04`).
- In working-tree mode, tracked entries that have been deleted from disk (`ENOENT` / `NotFound`) are silently skipped without printing a `failed to stat` warning or populating JSON `warnings`; non-`NotFound` read errors (such as permission denied) still emit a stderr warning with the path.
- Human-readable output applies Git C-quoting to filenames containing special characters (such as `"` or control characters), keeping `<rev>:` outside the quotes, controlled by `core.quotePath` (default `true`). `-z`/`--null` outputs raw unquoted paths separated by NUL bytes.

Multiple patterns can be supplied via `-e` flags or read from files via `-f`. When multiple patterns are active, a file matches if any pattern matches at least one line (OR semantics). With `--all-match`, a file is included only if every pattern matches at least one line in that file (AND semantics across patterns, not across lines).

Output can be tuned with flags to show only filenames (`-l`, `-L`), match counts per file (`-c`), line numbers (`-n`), byte offsets (`-b`), or inverted matches (`-v`). The command supports pathspec filtering to restrict the search to specific files or directories. Repository searches use the shared pathspec engine, including `:(top)`, `:(exclude)`, `:(icase)`, `:(literal)`, and `:(glob)` magic. When `:(icase)` is used from a subdirectory without `:(top)`, the current working directory prefix remains literal and case-folding applies only to the pathspec body (including `--max-depth` depth roots).

When run from a subdirectory with no explicit pathspec, a repository-mode search (default, `--cached`, `--untracked`, or `--tree`) is scoped to the current directory, and human-readable output shows paths relative to the current directory (files above it appear with a `../` prefix) — matching Git. From the repository root, behavior is unchanged. `--full-name` restores worktree-root-relative paths; JSON output always keeps `path` worktree-root-relative. An explicit pathspec such as `:/` restores whole-tree searching from any directory.

When stdout is a terminal, output is sent through a pager. In JSON mode, structured output is emitted for programmatic consumption.

When stdout is piped and the downstream command exits early, `libra grep` exits quietly without
printing panic/backtrace or `Broken pipe` diagnostics.

Exit codes follow Git's grep contract: matches exit 0, no selected matches exit 1 without an error diagnostic, grep command errors (for example invalid regexes, missing pattern files, or invalid `--tree` revisions) exit 2, and Git-aligned 128 refusal paths (`-O` outside worktree, `--no-index`/`--untracked` with revs or missing/outside-tree paths, boolean pattern expression syntax errors, and invalid `color.grep.<slot>` values) exit 128. Repository preflight errors such as running repository mode outside a Libra repository keep the standard Libra fatal exit code.

### Pattern expressions

Patterns from `-e`, `-f` (each non-empty line in order), and the positional pattern (split on `\n`, preserving empty fragments) form a Git-compatible boolean expression with `--and`, `--or`, `--not`, and parenthesized groups `(` `)`:

- **Precedence:** `--not` (repeatable, e.g. `--not --not`) > `--and` > `--or`. Adjacent operands without an explicit operator are an implicit `--or`; leading or trailing `--or` is ignored, and a lone `--or` without other effective tokens leaves the first positional argument as the pattern.
- **Line negation (`-v`):** Negates the entire evaluated expression for each line.
- **File-level `--all-match`:** Collects requirements along the right spine of the top-level right-associative OR tree; every requirement must match at least one line in the file for any line from that file to be emitted. A parenthesized group on the left is one requirement, whereas a sole or rightmost group expands onto the right spine (matching Git).
- **Syntax errors:** Dangling or misplaced operators (`--and not preceded by pattern expression`, `--and not followed by pattern expression`, `--not not followed by pattern expression`, `--not followed by non pattern expression`, `unmatched ( for expression group`, `incomplete pattern expression group: )`, or an operator after a positional argument `option '<op>' must come before non-option arguments`) fail before searching with `LBR-CLI-002` and exit code `128` (matching Git 2.56.0).

## Options

| Flag | Short | Long | Description |
|------|-------|------|-------------|
| Pattern | | positional | The pattern to search for. Required unless `-e` or `-f` is specified. |
| Regexp | `-e` | `--regexp <PATTERN>` | Add a pattern to search for. Can be specified multiple times. |
| Pattern file | `-f` | `--file <FILE>` | Read patterns from a file, one per line. Can be specified multiple times. |
| All match | | `--all-match` | Require all patterns to match at least once in a file for that file to be included. |
| And | | `--and` | Combine the preceding and following pattern expressions with logical AND (higher precedence than `--or`; repeatable). |
| Or | | `--or` | Combine pattern expressions with logical OR (the default between adjacent patterns; repeatable; leading/trailing `--or` ignored). |
| Not | | `--not` | Negate the following pattern expression (repeatable, e.g. `--not --not` or `--not ( ... )`). |
| Open group | | `(` | Begin a parenthesized pattern expression group (before positional arguments). |
| Close group | | `)` | End a parenthesized pattern expression group (before positional arguments). |
| Show function | `-p` | `--show-function` | Print the nearest function header before each matching line as `<path>=<header>`. |
| Function context | `-W` | `--function-context` | Print the whole function containing each match (`=` header, `-` non-matching body lines, `:` matches). |
| Numeric context | `-<n>` | | Shorthand for `-C <n>` (`-1`..`-9`); the last context flag wins. |
| Fixed string | `-F` | `--fixed-strings` (alias `--fixed-string`, hidden) | Treat the pattern as a literal string, not a regular expression. Overrides `-E`/`-G`/`-P` (last wins). |
| Basic regexp | `-G` | `--basic-regexp` | Use POSIX Basic Regular Expressions (`+`, `?`, `|`, `(`, `)` are literal unless escaped; bracket expressions such as `[\d]` and `[\w]` treat `\` as a literal backslash per POSIX). Overrides `-E`/`-F`/`-P` (last wins); also selectable via `grep.patternType=basic`. |
| Extended regexp | `-E` | `--extended-regexp` | Use POSIX Extended Regular Expressions (Libra's default when `grep.patternType` and `grep.extendedRegexp` are unset; bracket expressions such as `[\d]` and `[\w]` treat `\` as a literal backslash per POSIX). Overrides `-F`/`-G`/`-P` (last wins). |
| Perl regexp | `-P` | `--perl-regexp` | Use Perl-compatible regular expressions via `fancy-regex` (supports lookaround, backreferences, and PCRE character classes like `[\d]`). Overrides `-E`/`-F`/`-G` (last wins). |
| No filename | `-h` | `--no-filename` | Suppress the filename (and `<rev>:`) prefix on matched lines and `--count` output. Overrides `-H`/`--with-filename` (last wins); does not suppress `--heading` filename headers. Use `--help` for command help (`-h` is bound to `--no-filename`). |
| With filename | `-H` | `--with-filename` | Print the filename prefix for each match (default). Overrides `-h`/`--no-filename` (last wins). |
| Text (binary) | `-a` | `--text` | Process binary files as text instead of reporting `Binary file <path> matches`. Overrides `-I` (last wins). |
| Ignore binary | `-I` | | Treat binary files as non-matching silently (no stderr warning). Overrides `-a`/`--text` (last wins). |
| Ignore case | `-i` | `--ignore-case` | Perform case-insensitive matching. |
| Count | `-c` | `--count` | Show only the number of matching lines for each file. |
| Files with matches | `-l` | `--files-with-matches` | Show only the names of files that contain matches. |
| Files without matches | `-L` | `--files-without-matches` | Show only the names of files that do not contain matches. |
| Line number | `-n` | `--line-number` / `--no-line-number` | Prefix matching lines with their 1-based line numbers, or explicitly suppress them. The positive and negative flags override `grep.linenumber` and each other (last wins). |
| Word regexp | `-w` | `--word-regexp` | Match only lines where the pattern forms a complete word (surrounded by word boundaries). |
| Invert match | `-v` | `--invert-match` | Select non-matching lines instead of matching lines. |
| Byte offset | `-b` | `--byte-offset` | Show the 0-based byte offset of the first match on each line. |
| Column | | `--column` | Print the 1-based byte column using Git's column rule: atoms under an even number of `--not`s contribute to the positive column (used for normal matches and after-context lines that match an even-depth atom), atoms under an odd number of `--not`s contribute to the inverted column (used for `-v` matches), defaulting to `1` when no atom matched; before-context lines, function headers, `-c`, `-l`, and `-L` omit columns; `-o` reports each matched fragment's actual 1-based start column (leftmost, longest tie-break, stopping on zero-width wins, matching upstream Git tests even where Git 2.54 reports `start` for subsequent `-o` matches). |
| Max count | `-m` | `--max-count <NUM>` | Stop after NUM matching lines per file (`0` matches nothing and exits 1). A negative value (for example `--max-count -1`, `--max-count=-1`, or `-m -1`) means unlimited. After the limit is reached, trailing `-A`/`-C` context lines of the final match are still printed, and any subsequent matching lines within that context window are rendered as context lines (`-`). |
| Only matching | `-o` | `--only-matching` | Print only the matched parts of a line, one match per output line (context lines are suppressed). |
| Pathspec | | positional (trailing) | Restrict search to files matching the given paths. |
| Tree | | `--tree <REVISION>` | Search in the specified commit tree without a `<rev>:` prefix (Libra extension; mutually exclusive with positional `<rev>` arguments). |
| Recurse submodules | | `--recurse-submodules` / `--no-recurse-submodules` | Toggle pair (last one given wins). Without `--recurse-submodules`, gitlink (`160000`) entries are silently skipped across working-tree, `--cached`, positional `<rev>`, and `--tree` searches. When `--recurse-submodules` is active, Libra recursively searches populated `.libra` (SQLite/Redb) and `.git` submodules across working-tree, `--cached`, positional `<rev>`, and `--tree <rev>` modes (using a bounded silent Git index v2/v3/v4 reader for `.git` submodules, enforcing symlink/cycle rejection and depth caps, propagating pattern-type flags, and falling back to index blobs for `SKIP_WORKTREE` entries); unpopulated gitlinks are skipped. Mutually exclusive with `--untracked` (`--untracked not supported with --recurse-submodules`, `LBR-CLI-002`, exit 2; Git: 128); ignored under `--no-index`. |
| Cached | | `--cached` | Search in the index (staging area) instead of the working tree. Excludes intent-to-add (`libra add -N`) placeholder entries (matching Git; working-tree and `--untracked` searches continue searching their on-disk contents; ignored intent-to-add entries remain searchable under `--untracked`). Cannot be combined with positional `<rev>` arguments. |
| Untracked | | `--untracked` | In addition to tracked files, also search untracked, non-ignored files in the working tree. With `--no-exclude-standard`, ignored files are included too. Cannot be combined with `--cached`, `--tree`, or positional `<rev>` arguments. |
| No index | | `--no-index` | Search the filesystem directly (the given pathspecs, or the current directory) without a repository or index. Paths are pathspecs (globs and magic such as `:(literal)`, `:(top)`, `:(icase)`, `:(exclude)`); overlapping roots are searched once, and a missing literal path after `--` matches nothing. Works outside a repository, recurses every file including ignored ones (skipping `.git`/`.libra`), and shows paths relative to the current directory. With `--exclude-standard`, standard ignore rules are applied (see below). Cannot be combined with `--cached`, `--untracked`, `--tree`, or positional `<rev>` arguments. |
| Full name | | `--full-name` | Show paths relative to the repository root instead of the current directory. Repository-mode searches display paths relative to the current directory by default; this restores the worktree-root-relative form. `--no-index` is unaffected. |
| Exclude standard | | `--exclude-standard` / `--no-exclude-standard` | Select whether standard ignore rules (`.gitignore`/`.libraignore`, `info/exclude`, `core.excludesFile`) apply to filesystem searches. Only valid with `--no-index` (which by default *includes* ignored files, so `--exclude-standard` excludes them) or `--untracked` (which by default *excludes* ignored files, so `--no-exclude-standard` includes them). Using either flag for tracked contents (default / `--cached` / `--tree`) is a usage error: `--[no-]exclude-standard cannot be used for tracked contents` (exit 2; Git exits 128 — documented difference). The two flags override each other; the last one given wins (Git semantics). |
| Max depth | | `--max-depth <DEPTH>` / `--recursive` / `--no-recursive` | Descend at most DEPTH levels of directories below each pathspec (`--recursive` is equivalent to `--max-depth -1`, `--no-recursive` is equivalent to `--max-depth 0`; the last one given wins). A file directly inside the pathspec directory is depth 0; a negative value means no limit. Positive pathspecs containing active wildcards ignore `--max-depth` for the files they match, whereas literal pathspecs (including `:(literal)` and `--literal-pathspecs`) and exclude pathspecs remain subject to `--max-depth`. With no pathspec, depth is measured from the current directory (a repository-mode search with no pathspec is scoped to the current directory; pass `:/` to search the whole tree). |
| Heading | | `--heading` / `--no-heading` | Print each file name once as a heading above its matches instead of prefixing every line. `--no-heading` is the default. |
| Break | | `--break` / `--no-break` | Print an empty line between matches from different files. `--no-break` is the default. |
| Null | `-z` | `--null` | Output a NUL byte after the file name (and line number) instead of `:`, for machine consumption. |
| Open files in pager | `-O[<cmd>]` | `--open-files-in-pager[=<cmd>]` | Open matching files in a pager instead of printing matching lines to stdout (worktree and `--no-index` only). Short `-O<cmd>` takes an attached value and long `--open-files-in-pager=<cmd>` requires `=`; a bare `-O` or `--open-files-in-pager` never consumes the following argument as a pager command. Default pager priority follows Git: `-O<cmd>` / `--open-files-in-pager=<cmd>` > `GIT_PAGER` > `core.pager` > `PAGER` > `less` (`LIBRA_PAGER` controls normal output paging policy and does not participate). On Unix, the pager command string is evaluated by `/bin/sh -c '<pager> "$@"'` so shell options and redirections work while every matched path is passed verbatim as an independent positional argument (never split, globbed, or shell-expanded). No matches exit `1` without launching the pager. With `--cached`, positional `<rev>`, or `--tree`, fails before searching or spawning any pager with `--open-files-in-pager only works on the worktree` (`LBR-CLI-002`, exit `128`). Known differences (`DEFER-GR-03`): `+/<pattern>` jump arguments and `-I` for `less`/`vi`, fallback to plain output for `cat`/empty pager, and leading `=` in `-O=<cmd>` are not yet replicated. |

### Option Details

**Positional `<pattern>`**

The primary search pattern. Interpreted as a regular expression by default:

```bash
$ libra grep "fn\s+execute"
src/command/merge.rs:pub async fn execute(args: MergeArgs) {
src/command/rebase.rs:pub async fn execute(args: RebaseArgs) {
```

**`-e` / `--regexp`**

Add additional patterns. When combined with `--all-match`, all patterns must match in a file:

```bash
# Find files containing both "TODO" and "FIXME"
$ libra grep -e "TODO" -e "FIXME" --all-match
```

**`-f` / `--file`**

Read patterns from a file, one per line:

```bash
$ libra grep -f patterns.txt
```

**`-F` / `--fixed-string`**

Treat the pattern as a literal string. Useful when searching for strings that contain regex metacharacters:

```bash
$ libra grep -F "Vec<String>"
```

**`-i` / `--ignore-case`**

Case-insensitive matching:

```bash
$ libra grep -i "error"
```

**`-c` / `--count`**

Show match counts instead of matching lines:

```bash
$ libra grep -c "TODO"
src/main.rs:2
src/lib.rs:5
```

**`-l` / `--files-with-matches`**

Show only filenames with matches:

```bash
$ libra grep -l "TODO"
src/main.rs
src/lib.rs
```

**`-L` / `--files-without-matches`**

Show only filenames without matches:

```bash
$ libra grep -L "TODO"
src/utils.rs
```

**`-n` / `--line-number`**

Show line numbers:

```bash
$ libra grep -n "TODO"
src/main.rs:42:// TODO: refactor this
```

**`-w` / `--word-regexp`**

Match whole words only:

```bash
# Matches "error" but not "errors" or "error_handler"
$ libra grep -w "error"
```

**`-v` / `--invert-match`**

Show lines that do not match:

```bash
$ libra grep -v "^$" src/main.rs
```

**`-b` / `--byte-offset`**

Show byte offsets of matches:

```bash
$ libra grep -b "TODO"
src/main.rs:1024:// TODO: refactor
```

**`--tree`**

Search in a specific revision:

```bash
$ libra grep --tree HEAD~3 "deprecated"
$ libra grep --tree v1.0 "config"
```

**`--cached`**

Search in the index instead of the working tree:

```bash
$ libra grep --cached "TODO"
```

## Common Commands

```bash
# Search for a pattern in tracked files
libra grep "TODO"

# Case-insensitive regex search
libra grep -i "error|warning"

# Search for a literal string
libra grep -F "HashMap<String, Vec<u8>>"

# Show only filenames with matches
libra grep -l "deprecated"

# Show match counts
libra grep -c "unwrap()"

# Search with line numbers
libra grep -n "fn main"

# Search in a specific revision
libra grep --tree HEAD~5 "old_function"

# Search in the index
libra grep --cached "staged_change"

# Restrict to specific paths
libra grep "TODO" -- src/command/

# Multiple patterns (OR)
libra grep -e "TODO" -e "FIXME" -e "HACK"

# Multiple patterns (AND across file)
libra grep -e "use.*serde" -e "Serialize" --all-match
```

## Human Output

Default output (file:line format):

```text
src/main.rs:// TODO: refactor this function
src/lib.rs:// TODO: add error handling
```

With line numbers (`-n`):

```text
src/main.rs:42:// TODO: refactor this function
src/lib.rs:15:// TODO: add error handling
```

With byte offset (`-b`):

```text
src/main.rs:1024:// TODO: refactor this function
```

Count mode (`-c`):

```text
src/main.rs:1
src/lib.rs:3
```

Files-with-matches mode (`-l`):

```text
src/main.rs
src/lib.rs
```

Files-without-matches mode (`-L`):

```text
src/utils.rs
src/config.rs
```

Positional revision search (`<rev>`):

```text
HEAD~3:src/main.rs:// TODO: old code
```

Tree search (`--tree`, unprefixed):

```text
src/main.rs:// TODO: old code
```

## Structured Output (JSON)

The `path` fields are worktree-root-relative for repository-mode searches (unchanged even when run from a subdirectory, where human output shows current-directory-relative paths) and current-directory-relative for `--no-index`. The result set still reflects the current-directory scope (ADR scope applies to the matched files, not just the display).

```json
{
  "pattern": "TODO",
  "patterns": ["TODO"],
  "context": "working-tree",
  "total_matches": 5,
  "total_files": 2,
  "matches": [
    {
      "path": "src/main.rs",
      "line_number": 42,
      "line": "// TODO: refactor this function",
      "byte_offset": null,
      "column": 4
    }
  ],
  "counts": null,
  "files_with_matches": null,
  "files_without_matches": null,
  "warnings": []
}
```

When using `--count`:

```json
{
  "pattern": "TODO",
  "patterns": ["TODO"],
  "context": "working-tree",
  "total_matches": 5,
  "total_files": 2,
  "matches": null,
  "counts": [
    { "path": "src/main.rs", "count": 2 },
    { "path": "src/lib.rs", "count": 3 }
  ],
  "warnings": []
}
```

When using `-l`:

```json
{
  "pattern": "TODO",
  "patterns": ["TODO"],
  "context": "working-tree",
  "total_matches": 5,
  "total_files": 2,
  "matches": null,
  "files_with_matches": ["src/main.rs", "src/lib.rs"],
  "warnings": []
}
```

### Function Header Lines (`-p` / `--show-function`)

Passing `-p` or `--show-function` prints the nearest enclosing function header before each matching block using `=` as the field separator (including after the line number when `-n` is active):

```text
hello.c=int main(int argc, const char **argv)
hello.c:	return 0;
```

- **Header detection rules:** When a file has a `diff=<driver>` attribute in `.gitattributes`/`.libra_attributes` (resolved via the same source rules as binary detection: worktree with index fallback for working-tree/`--cached`, worktree-only for commits and `<rev>:<path>` blobs, and default rule only for bare tree objects such as `HEAD^{tree}`), Libra looks up `diff.<driver>.xfuncname` (falling back to `diff.<driver>.funcname`). Multi-line rules support `!`-prefixed exclusion lines. Otherwise, Libra uses Git's default rule (lines beginning with an ASCII letter, `_`, or `$`).
- **Context and match interaction:** When the function header already falls within `-B`/`-C` context, its separator changes from `-` to `=` in place. When the function header line itself matches, it is printed once as a normal match (`:`). Function headers are suppressed under `-c`, `-l`, `-L`, and `-q`, and are not counted toward `--max-count` or JSON `total_matches`.
- **With `-o`/`--only-matching`:** A function header line that contains atomic matches emits each matched fragment on its own `=`-separated line (headers with no atomic matches are omitted). With `-o -p --column`, Libra emits the actual 1-based byte column for each function-header fragment (an intentional improvement over Git 2.54's inconsistent header-fragment columns).
- **JSON output:** Function header rows appear in `matches[]` with `"is_function": true` and are excluded from `total_matches`.
- **Pre-search validation:** All configured `diff.<driver>.xfuncname` and `diff.<driver>.funcname` rules are compiled before searching so a negated last expression (`Last expression must not be negated: <line>`) or invalid regex (`Invalid regexp to look for hunk header: <pattern>`) fails with `LBR-CLI-002` (exit `2`) before any output is emitted.

### Binary Files

Libra follows Git's binary file detection and reporting contract:

- **Detection order:** `.gitattributes`/`.libra_attributes` takes precedence over content inspection. A `diff` attribute forces text, `-diff` forces binary, and the built-in `binary` macro expands in-place to `-diff -merge -text` (so `diff binary` is binary while `binary diff` and `binary !diff` override it; other attribute macros are not expanded). When `diff` is unspecified or set to a driver name (`diff=<driver>`), a file is treated as binary if its first 8,000 bytes contain a NUL byte.
- **Attribute sources:** Working-tree and `--cached` searches read worktree attribute files and fall back to the index snapshot when a directory lacks an on-disk attribute file. Commit-like revisions (`HEAD`, annotated tags, `<rev>:<path>` blobs) read worktree attributes only (no index fallback). Bare tree objects (`HEAD^{tree}`, `HEAD:`, `<rev>:<dir>`) ignore path attributes and rely on content detection.
- **Output modes:** Matching binary files print `Binary file <path> matches` (with `<rev>:` prefix for revision searches) and emit no stderr warning. `-l` lists the file name, `-c` prints the matching line count, `-q` exits `0`, and `-L` omits matching binary files. `-I` treats binary files as non-matching silently, and `-a`/`--text` searches them as text; `-a` and `-I` override each other (last wins).

When a binary file matches in `--json` mode, its display name is recorded in `binary_matches` (counted in `total_matches` and `total_files`, omitted from `matches`):

```json
{
  "pattern": "ina",
  "patterns": ["ina"],
  "context": "working-tree",
  "total_matches": 1,
  "total_files": 1,
  "matches": [],
  "binary_matches": ["bin"]
}
```

The `warnings` array contains entries for files that could not be read or were skipped (e.g., symlinks or files exceeding the 512 KiB limit):

```json
{
  "path": "assets/large.dat",
  "message": "file too large (1048576 bytes, max 524288 bytes)"
}
```

## Design Rationale

### Why built-in instead of relying on external grep/ripgrep?

External tools like `grep`, `rg`, or `ag` are excellent for searching files on disk, but they have no awareness of version control state. They cannot:

- **Search the index**: `--cached` searches staged content, which may differ from the working tree. External tools can only see the working tree.
- **Search historical revisions**: `--tree` searches the content of a specific commit without checking it out. External tools would require extracting the entire tree to a temporary directory.
- **Respect tracked-file semantics**: Libra's grep searches only tracked files by default, automatically excluding untracked and ignored files without needing a separate ignore configuration.
- **Produce structured output**: The JSON output includes metadata like total counts, file lists, and warnings in a single parseable structure.

For pure working-tree searches, external tools are often faster. Libra's grep trades raw speed for version-control integration.

### Positional `<rev>` and `--tree` for revision search

Libra supports both Git's positional revision syntax (`libra grep -e <pattern> <rev>... [-- <path>...]`) and Libra's `--tree <rev>` extension:
- Positional `<rev>` arguments accept commits, annotated tags, tree objects (`HEAD^{tree}`), subtrees (`HEAD:dir`), and blobs (`HEAD:file`), prefixing output lines with `<rev>:` (or `<rev>` for blobs) and recording `revision` in JSON output (`context: "revisions"`).
- `--tree <rev>` accepts a commit and omits the `<rev>:` prefix (`context: "tree:<rev>"`) for scripts that expect bare paths. The two forms are mutually exclusive.

### Why `--cached` for index search?

The index (staging area) may contain different content than the working tree when files have been staged but not yet committed. Searching the index is useful for verifying what will be committed, especially in scripting and CI workflows.

### Why regex by default?

Regular expressions are the standard pattern language for code search. Most developers expect `grep` to support regex, and Libra follows this convention. The `--fixed-string` flag is available for literal searches when regex metacharacters would cause problems.

### How does this compare to Git and jj?

Git's `grep` is similar in scope: it searches tracked files with regex support, offers `-l`, `-c`, `-n`, `-w`, `-v`, `-i`, and can search in revisions and the index. Libra's implementation covers the same core feature set with the addition of structured JSON output.

jj does not have a built-in grep command. Users are expected to use external tools for text search. This works well for working-tree searches but means there is no integrated way to search historical revisions without first checking them out.

## Parameter Comparison: Libra vs Git vs jj

| Parameter | Libra | Git | jj |
|-----------|-------|-----|----|
| Pattern | Positional | Positional | N/A (no grep) |
| Additional patterns | `-e` / `--regexp` | `-e` | N/A |
| Pattern file | `-f` / `--file` | `-f` | N/A |
| All match | `--all-match` | `--all-match` | N/A |
| Fixed string | `-F` / `--fixed-string` | `-F` / `--fixed-strings` | N/A |
| Ignore case | `-i` / `--ignore-case` | `-i` / `--ignore-case` | N/A |
| Count | `-c` / `--count` | `-c` / `--count` | N/A |
| Files with matches | `-l` / `--files-with-matches` | `-l` / `--files-with-matches` | N/A |
| Files without matches | `-L` / `--files-without-matches` | `-L` / `--files-without-match` | N/A |
| Line number | `-n` / `--line-number`, `--no-line-number` | `-n` / `--line-number`, `--no-line-number` | N/A |
| Word regexp | `-w` / `--word-regexp` | `-w` / `--word-regexp` | N/A |
| Invert match | `-v` / `--invert-match` | `-v` / `--invert-match` | N/A |
| Byte offset | `-b` / `--byte-offset` | Not supported | N/A |
| Pathspec | Trailing positional | Trailing positional | N/A |
| Revision search | `<revision>...` (positional, `<rev>:` prefix) and `--tree <REVISION>` (unprefixed) | `<revision>` (positional) | N/A |
| Index search | `--cached` | `--cached` | N/A |
| Context lines | `-A` / `-B` / `-C` | `-C` / `-A` / `-B` | N/A |
| Extended regexp | `-E` / `--extended-regexp` | `-E` / `--extended-regexp` | N/A |
| Perl regexp | `-P` / `--perl-regexp` (`fancy-regex`; lookaround and backreferences) | `-P` / `--perl-regexp` | `\K`, recursion and `(*VERB)` are usage errors (exit 2) |
| Max count | `-m` / `--max-count` | `-m` / `--max-count` | N/A |
| Only matching | `-o` / `--only-matching` | `-o` / `--only-matching` | N/A |
| Show function | `-p` / `--show-function` | `-p` / `--show-function` | N/A |
| No index | | `--no-index` | `--no-index` | N/A |
| Full name | `--full-name` | `--full-name` | N/A |
| Max depth | `--max-depth <DEPTH>`, `--recursive`, `--no-recursive` | `--max-depth <DEPTH>`, `--recursive`, `--no-recursive` | Equivalent: `--recursive` (`-1`), `--no-recursive` (`0`), and `--max-depth` are last-one-wins, and active wildcard pathspecs ignore `--max-depth` for files they match. With no pathspec, both measure from the current directory (Libra scopes a no-pathspec repository search to the current directory) — pass `:/` to search the whole tree. |
| Threads | Not supported | `--threads` | N/A |
| Color | `--color` / `--no-color`, `color.grep`, `color.ui`, `color.grep.<slot>` | `--color` | Explicit `--color=auto`/`--no-color` overrides `color.grep`/`color.ui`; `color.grep.match*` follows Git declaration order |
| JSON output | Built-in JSON structure | Not supported | N/A |

Note: jj does not have a built-in grep command. Users rely on external tools like `grep`, `rg`, or `ag` for text search.

## Line-number output

For human output from positional revisions and `--tree`, `grep.linenumber=true` enables line-number prefixes by default. If the setting is absent or false, the existing output without line numbers is unchanged. Explicit `-n` / `--line-number` and `--no-line-number` take precedence over the setting; when both positive and negative flags are present, the last one wins. The existing `-b` / `--byte-offset` format, including its line-number and 0-based offset fields, is unchanged.

## Color Output

`libra grep` follows Git color precedence: explicit CLI `--color[=<when>]` / `--no-color` (including explicit `--color=auto`, overriding `color.grep=always` and `color.ui=always`) > `color.grep` > `color.ui` > terminal detection. JSON output (`--json` / `--machine`) is never colorized.

- `color.grep` and `color.ui` accept `always`, `never`, `auto`, and Git boolean/numeric values (`true`/`yes`/`on`/non-zero integer behave as `auto`; `false`/`no`/`off`/`0`/empty behave as `never`). Invalid values fail before searching with `LBR-CLI-002` (exit 2).
- Supported `color.grep.<slot>` keys and defaults:
  - `color.grep.filename` (default: magenta `\e[35m`)
  - `color.grep.lineNumber` (default: green `\e[32m`)
  - `color.grep.column` (default: green `\e[32m`)
  - `color.grep.separator` (default: cyan `\e[36m`; NUL separators under `-z` are never colorized)
  - `color.grep.context` (default: none)
  - `color.grep.selected` (default: none)
  - `color.grep.function` (default: none)
  - `color.grep.match` (alias setting both `color.grep.matchSelected` and `color.grep.matchContext`; applied in Git cascade and declaration order across system/global/local/`-c` scopes relative to `matchSelected` and `matchContext`)
  - `color.grep.matchSelected` (default: bold red `\e[1;31m`)
  - `color.grep.matchContext` (default: bold red `\e[1;31m`)
- Color values follow Git's color grammar: attributes (`bold`, `dim`, `italic`, `ul`, `blink`, `reverse`, `strike`, `no-*`) plus optional foreground/background color names, 0–255 ANSI codes, `#rrggbb` / `#rgb`, or `normal`. Escape sequences terminate with `\e[m`. Invalid `color.grep.<slot>` values fail before searching with `LBR-CLI-002` and exit `128`, even when `--color=never` is passed.
- Known difference: `NO_COLOR` / `TERM=dumb` force `auto` color to `never` per Libra's global output policy.

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Not a libra repository | `LBR-REPO-001` | 128 |
| No pattern provided (and no `-e` or `-f`) | Clap argument error | 2 |
| Invalid regex pattern | `LBR-CLI-002` (CliInvalidArguments) | 2 |
| Revision not found (`--tree` or positional `<rev> --`) | `LBR-CLI-003` (CliInvalidTarget) | 2 (Git: 128) |
| Ambiguous rev/path, option after positional, or rev conflict with `--cached`/`--tree` | `LBR-CLI-002` (CliInvalidArguments) | 2 (Git: 128) |
| `--no-index` / `--untracked` with revs before `--` (`--no-index or --untracked cannot be used with revs`) | `LBR-CLI-002` (CliInvalidArguments) | 128 |
| `--no-index` / `--untracked` missing unseparated path (`<path>: no such path in the working tree.`) | `LBR-CLI-002` (CliInvalidArguments) | 128 |
| `--no-index` path outside search tree (`'<path>' is outside the directory tree`) | `LBR-CLI-002` (CliInvalidArguments) | 128 |
| Pattern expression syntax error (`--and not preceded by pattern expression`, `--and not followed by pattern expression`, `--not not followed by pattern expression`, `--not followed by non pattern expression`, `unmatched ( for expression group`, `incomplete pattern expression group: )`, `option '<op>' must come before non-option arguments`) | `LBR-CLI-002` (CliInvalidArguments) | 128 |
| Repository read failure during revision resolution | `LBR-REPO-002` (RepoCorrupt) | 2 (Git: 128) |
| No matches found | Status-only signal | 1 |
| `--[no-]exclude-standard` on tracked contents (default / `--cached` / `--tree`) | `LBR-CLI-002` (CliInvalidArguments) | 2 |
| Failed to read file (non-fatal; missing tracked worktree files are silently skipped) | Warning in output, file skipped | 0 |
| Failed to read pattern file (`-f`) | Error with file path details | 2 |
| Invalid `diff.<driver>.xfuncname`/`funcname` regex under `-p` (`Invalid regexp to look for hunk header: <pattern>`) | `LBR-CLI-002` (CliInvalidArguments) | 2 (Git: 128) |
| Negated last line in `diff.<driver>.xfuncname`/`funcname` under `-p` (`Last expression must not be negated: <line>`) | `LBR-CLI-002` (CliInvalidArguments) | 2 (Git: 128) |
| Invalid `color.grep` or `color.ui` boolean/when value (`bad boolean config value '<value>' for '<key>'`) | `LBR-CLI-002` (CliInvalidArguments) | 2 (Git: 128) |
| Invalid `color.grep.<slot>` color specification (`invalid color value '<value>' for 'color.grep.<slot>'`) | `LBR-CLI-002` (CliInvalidArguments) | 128 |
| `-O`/`--open-files-in-pager` with `--cached`, positional `<rev>`, or `--tree` (`--open-files-in-pager only works on the worktree`) | `LBR-CLI-002` (CliInvalidArguments) | 128 |
| Failed to launch `-O` pager | `LBR-IO-002` (IoWriteFailed) | 128 |
| `--recurse-submodules` with `--untracked` (`--untracked not supported with --recurse-submodules`) | `LBR-CLI-002` (CliInvalidArguments) | 2 (Git: 128) |

## Wave AD Notes (`GAW-09`, `PLM-05`)

- `libra grep -L` / `--files-without-match` excludes `intent-to-add` (`add -N`) and `assume-unchanged` (`CE_VALID`) entries matching Git (`GAW-09` / `#918`).
- Working-tree `grep` honors index `CE_VALID` (`update-index --assume-unchanged`) entries (`PLM-05` / `#540`).

## Wave AG Notes (`GAW-01`)

- `--recurse-submodules` now recursively searches populated `.libra` (SQLite and Redb) and `.git` submodules across working-tree, `--cached`, `<rev>`, and `--tree <rev>` modes (`GAW-01` / `#535`), including a bounded silent Git index v2/v3/v4 parser, symlink/cycle rejection, recursion depth caps, pattern-type propagation (`TC-1640`), and `SKIP_WORKTREE` index-blob fallback (`TC-1589`).
