# `libra rev-list`

List commit objects reachable from a revision.

## Synopsis

```bash
libra rev-list [OPTIONS] [<revision>...] [[--] <path>...]
```

## Description

`libra rev-list` resolves one or more revision inputs to commits, walks the reachable history, applies optional exclusion/range, symmetric-difference side, cherry-equivalence, first-parent, author, committer, message grep, path, time-window, parent-count, and count/limit filters, and prints commit IDs newest first. When `<SPEC>` is omitted, the command defaults to `HEAD`. Output formatting can include parent commit IDs (`--parents`), child commit IDs (`--children`), committer timestamps (`--timestamp`), side markers (`--left-right`), and cherry-equivalence markers (`--cherry-mark` / `--cherry`). `--reverse` flips the output to oldest-first (applied after commit limiting).

A bare single positive tip with options limited to `-n`/`--max-count`, `--skip`, `--first-parent`, and/or `--date-order` uses the shared date-priority walker (same as default `libra log`). Limited and unlimited eligible calls share that walk, so `rev-list -n N HEAD` is always a prefix of `rev-list HEAD`. Filtered calls, ranges, multi-tip input, `--count`, `--objects*`, `--boundary`, `--reverse`, `--all`, and other full-path options keep the previous collect-then-`sort_rev_list_commits` path (filter before limit), which can disagree with filtered `log` on skewed history.

In a shallow clone, commits listed in `.libra/shallow` are treated as roots, so
`--count HEAD` matches the fetched history. A corrupt `.libra/shallow` file
fails closed (`LBR-REPO-002`). `--parents` still prints the ids recorded on
the commit object.

## Options

| Flag | Description |
|------|-------------|
| `-<N>`, `-n <N>`, `--max-count <N>` | Limit output to at most `N` commits after the walk (or after filters on the full-path pipeline). Accepts signed 32-bit integers (optional leading whitespace and `+`/`-`); negative values mean unlimited; repeated forms are validated in argv order and the last valid value wins. Non-integer values fail with `'<v>': not an integer` (`LBR-CLI-002`, exit 129; Git exits 128). On an eligible single-tip call, the date-priority walk stops after producing `skip + N` commits. |
| `--skip <N>` | Skip the first `N` commits before output or counting. Accepts signed 32-bit integers; negative values normalize to `0`; repeated occurrences are validated in order and the last wins. |
| `--reverse` | Output the selected commits in reverse order. Commit limiting (`--max-count`/`--skip`) is applied first, then the result is reversed. |
| `--all` | Seed the walk with every ref (branches, remote-tracking branches, and tags) and the current `HEAD` at this position in argv order. Repeatable; respects preceding `--not` polarity and `--exclude` patterns (matched against full ref names, with `HEAD` matched as `HEAD`). |
| `--not` | Reverse the meaning of the `^` prefix (inclusion/exclusion polarity) for all following revision specifiers (including `^rev`, `A..B`, and `A...B` endpoints/merge bases) and ref-collection pseudo-options (`--all`, `--branches`, `--tags`, `--remotes`, `--glob`) until the next `--not`, evaluated in argv order. |
| `--branches[=<PATTERN>]` | Seed the walk with all local branches (`refs/heads/*`) matching optional shell glob `<PATTERN>` (matching short branch names without `refs/heads/`; patterns without glob specials `*`, `?`, `[`, or `\` imply `/*`). Repeatable; respects preceding `--not` and `--exclude` (matched against short branch names), then clears pending `--exclude` patterns. |
| `--tags[=<PATTERN>]` | Seed the walk with all tags (`refs/tags/*`) matching optional shell glob `<PATTERN>` (matching short tag names without `refs/tags/`; patterns without glob specials imply `/*`). Repeatable; respects preceding `--not` and `--exclude` (matched against short tag names), then clears pending `--exclude` patterns. |
| `--remotes[=<PATTERN>]` | Seed the walk with all remote-tracking branches (`refs/remotes/*`) matching optional shell glob `<PATTERN>` (matching short names like `origin/main` without `refs/remotes/`; patterns without glob specials imply `/*`). Repeatable; respects preceding `--not` and `--exclude` (matched against short remote-tracking names), then clears pending `--exclude` patterns. |
| `--glob=<GLOB_PATTERN>` | Seed the walk with all refs under `refs/` matching shell glob `<GLOB_PATTERN>` (automatically prefixed with `refs/` when omitted; patterns without glob specials imply `/*`; does not match `HEAD`). Repeatable; respects preceding `--not` and `--exclude` (matched against full `refs/...` names), then clears pending `--exclude` patterns. |
| `--exclude=<GLOB_PATTERN>` | Exclude refs matching `<GLOB_PATTERN>` (Git `wildmatch`, where `*` crosses `/`) from the next `--all`, `--branches`, `--tags`, `--remotes`, or `--glob` pseudo-option. Multiple `--exclude` flags accumulate until consumed and cleared by the next ref pseudo-option; trailing `--exclude` flags with no following pseudo-option have no effect. Uses full ref names (including `HEAD`) for `--all`/`--glob` and stripped short names for `--branches`/`--tags`/`--remotes`. |
| `--exclude-hidden=<SECTION>` | Exclude refs hidden by `git-<SECTION>` (`fetch`, `receive`, or `uploadpack`) using `transfer.hideRefs` and `<SECTION>.hideRefs` read fail-closed across `system -> global -> local` config scopes. Applies to the following `--all` or `--glob` pseudo-option (and cannot be repeated before consumption or combined before `--branches`, `--tags`, or `--remotes`). Matching follows Git's last-match-wins component-boundary rules (`!` un-hides, trailing `/` is stripped, and `^` matches the same ref name because Libra has no ref namespaces). Intentional difference: within a single config scope, all `transfer.hideRefs` entries are evaluated before `<SECTION>.hideRefs` rather than preserving interleaved key order. |
| `--indexed-objects` | Pretend as if all objects in the index are listed at this position in argv order (repeatable; respects preceding `--not`). Queues blobs for all index entries across stages `0..=3` (including merge-conflict stages and `add -N` intent-to-add entries, skipping gitlinks), followed in pre-order by clean subtrees (containing no unmerged or intent-to-add descendants) computed read-only from stage-0 entries that already exist in `HEAD`'s tree closure in the local object database. Intentional difference: Libra approximates Git's cache-tree without persisting cache-tree extensions (and filters against `HEAD`'s trees so Operation Log snapshot trees written by `libra add` do not leak), so reverting a staged change back to `HEAD`'s tree still lists that tree. |
| `--date-order` | Show commits in committer-date priority order (newest first). Accepted as a parity no-op for Libra's default single-tip walk. Unlike Git, Libra does not add the topo "no parent before its children" constraint (only observable under committer-date skew). |
| `--count` | Print only the number of commits after filters. |
| `--since <DATE>`, `--after <DATE>` | Print commits whose committer timestamp is at or after `DATE`. |
| `--until <DATE>`, `--before <DATE>` | Print commits whose committer timestamp is at or before `DATE`. |
| `--merges` | Print only commits with at least two parents. |
| `--no-merges` | Omit commits with at least two parents. |
| `--min-parents <N>` | Print only commits with at least `N` parents. Accepts signed 32-bit integers; negative values normalize to `0`; repeated occurrences are validated in order and the last wins. |
| `--max-parents <N>` | Print only commits with at most `N` parents. Accepts signed 32-bit integers; negative values mean unlimited; repeated occurrences are validated in order and the last wins. |
| `--no-min-parents` | Clear the lower parent-count bound. |
| `--no-max-parents` | Clear the upper parent-count bound. |
| `--first-parent` | Follow only the first parent when walking through merge commits. |
| `--author <PATTERN>` | Print only commits whose author name or email contains `PATTERN` case-insensitively. |
| `--committer <PATTERN>` | Print only commits whose committer name or email contains `PATTERN` case-insensitively. |
| `--grep <PATTERN>` | Print only commits whose message matches `PATTERN`. The default dialect is POSIX basic regex (Git's default), so plain text matches literally. May be repeated; any matching pattern includes the commit. |
| `-F`, `--fixed-strings` / `-E`, `--extended-regexp` / `--basic-regexp` | Select the `--grep` dialect (literal / ERE / BRE; last flag wins). |
| `-P`, `--perl-regexp` | Accepted for Git parity; reports an "engine not enabled" usage error in this release. |
| `-i`, `--regexp-ignore-case` | Match `--grep` case-insensitively. |
| `--left-right` | Prefix commits from `A...B` symmetric-difference input with `<` for the left side and `>` for the right side. |
| `--left-only` | With symmetric-difference input, keep only commits unique to the left side. Conflicts with `--right-only`. |
| `--right-only` | With symmetric-difference input, keep only commits unique to the right side. Conflicts with `--left-only`. |
| `--cherry-pick` | Omit patch-equivalent commits that appear on both sides of a symmetric difference. When pathspecs are given, patch-id equivalence considers only changes under those pathspecs. Conflicts with `--cherry-mark`. |
| `--cherry-mark` | Mark patch-equivalent commits with `=` and non-equivalent commits with `+`. When combined with `--left-right`, `=` replaces the side mark for equivalent commits while non-equivalent commits keep `<`/`>` per side. When pathspecs are given, patch-id equivalence considers only changes under those pathspecs. Conflicts with `--cherry-pick`. |
| `--cherry` | Shorthand for right-side, cherry-marked, no-merge symmetric-difference output. Equivalent commits are prefixed with `=`, unique right-side commits with `+`, or `>` when combined with `--left-right` (so `=` replaces the side mark for equivalent commits). When pathspecs are given, patch-id equivalence considers only changes under those pathspecs. |
| `--parents` | Print parent commit IDs after each listed commit. |
| `--children` | Print child commit IDs after each listed commit. Conflicts with `--parents`. Child relationships are built from the traversal before output filters such as `--skip`, `--max-count`, `--grep`, and parent-count filters are applied. |
| `--timestamp` | Prefix each listed commit with its committer timestamp, matching Git's `timestamp commit [parents...]` field order. |
| `--header` | Print each commit's header line followed by its raw commit headers (byte-for-byte), a blank line and 4-space-indented commit message (skipping leading/trailing blank lines and turning interior blank lines into four spaces), terminated by a NUL byte (`\0`). Any `--objects` rows immediately follow the final NUL. Human output only (`--count` and `--json` are unaffected). |
| `-z` | Terminate human output records with a NUL byte (`\0`) instead of a newline: commit rows are `<commit>[ <parents\|children>]\0`, boundary rows are `<commit>[ <parents\|children>]\0boundary=yes\0` (no `-` prefix), and `--objects` rows are `<oid>\0path=<path>\0` (or `<oid>\0` for root trees and under `--no-object-names`). `--count` (still `\n`-terminated) and `--json` are unaffected. Incompatible with `--timestamp`, `--header`, `--disk-usage`, `--objects-edge`, `--objects-edge-aggressive`, `--left-right`, `--cherry-mark`, `--cherry`, and `--use-bitmap-index` (fails before walking with `-z option used with unsupported option`, `LBR-CLI-002`, exit 129; Git exits 128). |
| `--full-history` | Under pathspecs, disable default history pruning and keep all commits whose pathspec-limited tree differs from their relevant parents (comparing both object ID and mode): non-merge TREESAME commits are omitted; merges compare only against relevant parents when any exist (or all parents otherwise), and TREESAME merges with two or more relevant parents are retained when parent rewriting is active. When combined with `--parents`, each parent is rewritten past TREESAME single-relevant-parent commits to the first uninteresting or non-TREESAME ancestor (and deduplicated); `--boundary` alone does not enable rewriting and keeps recorded-parent boundaries. No-op when no pathspecs are given. Default mode without `--full-history` still differs from Git. Combining `--children` or `--first-parent` with `--full-history` and a pathspec is rejected (`LBR-UNSUPPORTED-001`, exit 128). |
| `--ancestry-path[=<COMMIT>]` | Restrict the commit list to commits on an ancestry path through the bottom commits (when given bare) or explicit `<COMMIT>` anchors (repeatable; union of anchors, keeping in-walk descendants, in-walk anchors themselves, and in-walk ancestors of those anchors). Bare `--ancestry-path` with no bottom commits fails with `--ancestry-path given but there are no bottom commits` (`LBR-CLI-002`, exit 129); an unresolvable or non-commit `<COMMIT>` fails with `could not get commit for --ancestry-path argument <spec>` (`LBR-CLI-003`, exit 129). When pathspecs are given, implies `--full-history` selection and `--parents` rewriting (combining `--children` or `--first-parent` with `--ancestry-path` and a pathspec is rejected with `LBR-UNSUPPORTED-001`, exit 128). |
| `--use-bitmap-index` | Accepted as a no-op for Git compatibility (Libra does not maintain reachability bitmap indexes, matching Git's behavior in repositories without bitmaps). Rejected when combined with `-z` (`-z option used with unsupported option`, `LBR-CLI-002`, exit 129). |
| `--boundary` | Also print the boundary commits at the frontier — the parents of a listed commit that are not themselves listed (excluded by a `^spec`/range start, or beyond a `--max-count`/`--skip` cut) — each prefixed with `-`. They normally follow the listed commits; under `--reverse` the whole stream is reversed, so they lead. Boundary commits are formatted through the same path, so `--parents`/`--children`/`--timestamp` metadata is preserved (with two merge nuances matching Git: under `--first-parent --parents` an un-walked second-parent boundary prints bare, and `--children` lists a boundary's children from the output set). `--count` includes the boundary commits in the total. |
| `--objects` | After the commit lines, also list deduplicated tag, tree, and blob objects reachable from the printed commits and non-commit starting points in Git's pending order: all commits, then explicitly provided non-commit objects (CLI tags, trees, blobs, and `--indexed-objects`) in command-line order, then each commit's tree in pre-order (the tree itself, then each entry in tree order, recursing into a subtree immediately after emitting it). Tag objects are printed as `<oid> <stored-tag-name>` (peeling tag chains outermost to innermost); `<rev>:<path>` uses `<path>`; `<rev>^{tree}` and commit root trees print as `<oid> ` (trailing space, empty path). Objects reachable from **excluded** commits or negative non-commit endpoints (`^<tree>`, `^<blob>`, `^<tag>`, `--not --indexed-objects`) are treated as uninteresting and omitted. A `-- <pathspec>` limit prunes the walk to trees on the path to a pathspec plus everything under it (root trees are kept). Gitlink/submodule (`160000`) entries are skipped. Object existence is probed in one bounded batch; `--missing=<action>` decides what happens to object rows whose object is absent: `error` (default) fails with `LBR-REPO-002`, `allow-any` drops those rows, `print` drops them and appends `?<oid>` lines after every ordinary object line, and `allow-promisor` drops missing objects that are reachable from any remote-tracking ref (`refs/remotes/<name>/*`) of a configured promisor remote (`remote.<name>.promisor=true`) while failing with `LBR-REPO-002` for unattributed missing objects. Probing existence does not read object payloads and never triggers on-demand promisor fetches (even when the promisor remote is reachable). Note the intentional difference from Git: Libra attributes promisor objects by reachability from promisor remote-tracking refs rather than packfile `.promisor` markers, so pruning a remote-tracking ref removes its promisor attribution. A `?<oid>` marker is also emitted for a missing subtree (the descent stops at it). Storage errors are reported rather than treated as missing. `--count --objects` adds the objects to the total but is rejected together with `--left-right`/`--cherry-mark`/`--cherry` (objects carry no side). |
| `--in-commit-order` | Under `--objects`, emit pending non-commit objects right after the first commit and walk each commit's tree immediately after printing that commit instead of listing all commits first. Combined with `--reverse`, walks commits and their trees in reversed order. |
| `--filter=<FILTER_SPEC>` | Omit objects from `--objects` output matching `<FILTER_SPEC>` (requires `--objects`; affects output only, without triggering partial-clone fetches). Supported specs: `blob:none`, `blob:limit=<n>[kmg]` (keep blobs strictly smaller than `<n>` bytes; overflow rejected), `tree:<depth>` (omit trees/blobs at depth `>= depth`, re-expanding shared trees revisited at a strictly shallower depth), `object:type=<commit\|tag\|tree\|blob>`, and `combine:<a>+<b>` (URL-percent-encoded sub-specs). Repeatable with intersection semantics. Explicitly provided objects are exempt unless `--filter-provided-objects` is given or the object was already visited via a commit's root tree or parent tree entry; provided trees do not increment `tree:<depth>` depth. `sparse:oid=` is rejected as unsupported (`LBR-UNSUPPORTED-001`, exit 128); `sparse:path=` is rejected as dropped (`LBR-CLI-002`, exit 129). |
| `--no-filter` | Clear any preceding `--filter=<FILTER_SPEC>` options (evaluated in argv order). |
| `--filter-provided-objects` | Apply active `--filter=<FILTER_SPEC>` predicates to explicitly provided objects as well as traversed objects. |
| `--object-names` / `--no-object-names` | Control whether human-readable `--objects` rows include the trailing path name (default `--object-names`). `--no-object-names` prints bare `<oid>` lines with no trailing space. Last flag wins; human output only (commits, `--count`, and JSON `objects[].path` are unaffected). |
| `--objects-edge` | Imply `--objects` and additionally print the excluded boundary commits (the frontier) prefixed with `-` before the commit lines, so a pack builder can treat them as edges. |
| `--objects-edge-aggressive` | Accepted as an alias of `--objects-edge`. Git's aggressive variant marks more edge commits to build thinner packs; Libra emits the same boundary frontier (a documented narrowing). |
| `--no-walk[=<sorted|unsorted>]` | Print only the named tips without walking their ancestors (`sorted` is the default date order; `unsorted` preserves the command-line order). `--do-walk` undoes it. `^rev` excludes only the named tip too. |
| `--disk-usage[=<human|raw>]` | Print the on-disk byte size of the selected objects instead of the commit list: loose objects contribute their compressed file size, packed objects their pack-entry size (no decompression), and with `--objects` the reachable trees/blobs are included. `human` is the default; `raw` prints bytes; the value requires `=`. Values other than `human`/`raw` are validated before any revision resolution or walk and fail with `invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'` (`LBR-CLI-002`, exit 129; Git exits 128). |
| `<SPEC>...` | Revisions or non-commit starting points (commits, annotated tags, trees, blobs) to enumerate from. Defaults to `HEAD`; accepts multiple positive revisions, `^<rev>` exclusions (including `^<tree>`/`^<blob>`/`^<tag>`), `A..B`, and `A...B`. Tags pointing to non-commit objects are accepted and produce no output without `--objects`. |
| `-- <PATH>...` | Limit commits to changes that touched one of the listed paths. |

## Common Commands

```bash
libra rev-list
libra rev-list HEAD
libra rev-list --count HEAD
libra rev-list -3 HEAD
libra rev-list -n 5 HEAD
libra rev-list --reverse HEAD
libra rev-list --all
libra rev-list main --not feat
libra rev-list --exclude='refs/remotes/*' --all
libra rev-list --exclude-hidden=fetch --all
libra rev-list --branches=sub/*
libra rev-list --date-order HEAD
libra rev-list --skip 5 --max-count 10 HEAD
libra rev-list --since 2026-01-01 HEAD
libra rev-list --after "2 weeks ago" --before 2026-06-01 HEAD
libra rev-list main feature
libra rev-list ^main feature
libra rev-list main..feature
libra rev-list main...feature
libra rev-list --boundary main..feature
libra rev-list --merges HEAD
libra rev-list --no-merges HEAD
libra rev-list --min-parents 1 --max-parents 1 HEAD
libra rev-list --min-parents 1 --no-min-parents HEAD
libra rev-list --max-parents 0 HEAD
libra rev-list --max-parents 0 --no-max-parents HEAD
libra rev-list --first-parent HEAD
libra rev-list --author alice HEAD
libra rev-list --committer alice HEAD
libra rev-list --grep 'fix|feat' HEAD
libra rev-list HEAD -- src/
libra rev-list --full-history --parents main -- foo
libra rev-list --ancestry-path root..main -- foo
libra rev-list --use-bitmap-index HEAD
libra rev-list --left-right main...feature
libra rev-list --right-only main...feature
libra rev-list --cherry-pick main...feature
libra rev-list --cherry-mark main...feature
libra rev-list --cherry-mark --left-right main...feature -- bar
libra rev-list --cherry main...feature
libra rev-list --left-right --cherry main...feature
libra rev-list --count --left-right --cherry-mark main...feature
libra rev-list --count --cherry main...feature
libra rev-list --parents HEAD
libra rev-list --children HEAD
libra rev-list --timestamp --parents HEAD
libra rev-list HEAD~1
libra rev-list refs/remotes/origin/main
libra rev-list --objects HEAD
libra rev-list --objects HEAD^{tree}
libra rev-list --objects --indexed-objects
libra rev-list --in-commit-order --objects HEAD
libra rev-list --objects --filter=blob:none HEAD
libra rev-list --objects-edge main..feature
libra --json rev-list HEAD
```

## Human Output

Output is one commit ID per line by default. Multiple positive revisions are unioned and de-duplicated. `^<rev>` excludes commits reachable from that revision. `A..B` is equivalent to `^A B`; `A...B` prints the symmetric difference between both sides. Non-commit starting points (`tree`, `blob`, and annotated `tag` objects, including tags pointing to non-commit objects) and negative non-commit endpoints (`^<tree>`, `^<blob>`, `^<tag>`) are accepted: without `--objects` they produce no output, and with `--objects` they follow Git's pending order (all commits, then explicitly provided non-commit objects and `--indexed-objects` in command-line order, then each commit's tree; or interleaved commit-by-commit under `--in-commit-order`). Annotated tag objects appear in `--objects` output with their stored tag name (and nested tag chains are queued outermost to innermost). `--left-right` prefixes symmetric-difference commits with `<` or `>`, `--left-only` and `--right-only` keep one side, `--cherry-pick` removes patch-equivalent pairs across sides, `--cherry-mark` prefixes equivalent commits with `=` and unique commits with `+`, and `--cherry` keeps the right side, marks equivalent commits with `=`, marks unique right-side commits with `+`, and implies no-merge output. When `--cherry-mark` or `--cherry` is combined with `--left-right`, `=` replaces the side mark for equivalent commits while non-equivalent commits keep `<` or `>`. When pathspecs are active, cherry patch-id equivalence is computed only over changes under those pathspecs. `--first-parent` limits traversal through merge commits to the first parent chain. Author, committer, message grep, path, time-window, side/cherry, and parent-count filters are applied before `--skip`, `--max-count`, and `--count`. `--children` child relationships are built from the traversal before those output filters, so a printed commit can list a child that was skipped or filtered out. `--author` and `--committer` match the respective `name <email>` string case-insensitively. `--grep` matches the commit message (the `gpgsig`/`gpgsig-sha256` signature block is excluded) with a case-sensitive POSIX BRE (plain text is literal); `-F`/`--fixed-strings`, `-E`/`--extended-regexp`, and `--basic-regexp` select the dialect (last flag wins), while `-P`/`--perl-regexp` reports an engine-not-enabled usage error; when no dialect flag is given, `grep.patternType` and `grep.extendedRegexp` apply from the cascade; `-i` is case-insensitive; repeated `--grep` patterns use OR semantics. Path filters can follow an explicit `--` separator or be disambiguated automatically without `--` using Git's revision/path rules: the first positional argument that does not resolve as a revision and exists in the working tree (tested relative to the current directory via `symlink_metadata`, with literal `..` treated as a parent-directory path when no `--` is given) switches the remaining positional arguments into implicit path mode. In implicit path mode, every subsequent positional must exist in the working tree (`<arg>: no such path in the working tree.`), and non-global options cannot appear after an implicit path (`option '<opt>' must come before non-option arguments`; global flags such as `--json`/`--machine` remain permitted). If an argument resolves as both a revision and a working-tree filename, Libra fails with `ambiguous argument '<arg>': both revision and filename` — pass `--` to disambiguate (for example `libra rev-list main --` for the branch or `libra rev-list -- main` for the file). When only paths are given without explicit revisions (for example `libra rev-list wanted_file`), Libra keeps its default `HEAD` revision extension. `--since`/`--after` and `--until`/`--before` accept `YYYY-MM-DD`, RFC3339/full timestamps with timezone, Unix timestamps, and relative forms such as `2 weeks ago`. With `--parents`, each line becomes `commit parent...`. With `--children`, each line becomes `commit child...`. With `--timestamp`, each line becomes `timestamp commit`; combining `--timestamp --children` produces `timestamp commit child...`. `--parents` and `--children` are mutually exclusive. With `--count`, default output is a single decimal count; `--left-right` produces `<left>\t<right>`, `--cherry-mark` or `--cherry` produces `<unique>\t<equivalent>`, and combining `--left-right --cherry-mark` or `--left-right --cherry` produces `<left-unique>\t<right-unique>\t<equivalent>`. With `--header`, each commit emits `<commit-line>\n<raw-commit-headers>\n[\n<4-space-indented-message>]\0` (raw headers verbatim, leading and trailing blank message lines stripped, interior blank lines rendered as four spaces, and `--objects` rows immediately following the NUL; `--count` and JSON are unaffected). With `-z`, records are NUL-terminated instead of newline-terminated, object names use `<oid>\0path=<path>\0` (root trees and `--no-object-names` emit `<oid>\0`), and boundary rows emit `<oid>[ <parents|children>]\0boundary=yes\0` without a `-` prefix (`--count` and JSON are unaffected).

```text
abc1234def5678901234567890abcdef12345678
def5678901234567890abcdef12345678abc1234
```

```text
1715788800 abc1234def5678901234567890abcdef12345678 def5678901234567890abcdef12345678abc1234
1715702400 def5678901234567890abcdef12345678abc1234
```

```text
<abc1234def5678901234567890abcdef12345678
>def5678901234567890abcdef12345678abc1234
```

```text
=abc1234def5678901234567890abcdef12345678
+def5678901234567890abcdef12345678abc1234
```

## Structured Output

```json
{
  "ok": true,
  "command": "rev-list",
  "data": {
    "input": "HEAD",
    "inputs": ["HEAD"],
    "commits": [
      "abc1234def5678901234567890abcdef12345678",
      "def5678901234567890abcdef12345678abc1234"
    ],
    "total": 2,
    "count_only": false,
    "parents": false,
    "children": false,
    "timestamp": false,
    "reverse": false,
    "first_parent": false,
    "author": null,
    "committer": null,
    "grep": [],
    "pathspecs": [],
    "left_right": false,
    "left_only": false,
    "right_only": false,
    "cherry_pick": false,
    "cherry_mark": false,
    "cherry": false,
    "since": null,
    "until": null,
    "merges": false,
    "no_merges": false,
    "min_parents": null,
    "max_parents": null,
    "no_min_parents": false,
    "no_max_parents": false,
    "max_count": null,
    "skip": 0
  }
}
```

When `--parents`, `--children`, `--timestamp`, `--left-right`, `--cherry-mark`, or `--cherry` is present, `commits[]` remains the plain commit-ID list for compatibility and `entries[]` carries the optional metadata used for human output.

With `--boundary`, the frontier commits appear in a separate `boundary[]` array (omitted when empty) using the same entry shape as `entries[]`, each carrying `"boundary": true` plus any `--parents`/`--children`/`--timestamp` metadata; they are NOT included in `commits[]` or `total`, but `--count` adds them to the count fields. A `"reverse"` boolean reflects `--reverse`: the JSON `commits[]`/`entries[]` arrays follow `--reverse` (already reversed), while `boundary[]` is a separate array that keeps its natural committer-date-descending order. In human output, `--reverse` reverses the complete stream so boundary rows lead, but each boundary entry's own child list is unaffected.

With `--objects` (or `--objects-edge[-aggressive]`), the reachable tree/blob objects appear in a separate `objects[]` array of `{ "oid", "path" }` (omitted when empty), deduplicated and in the same pre-order as the human output. A root tree carries an empty `"path"`. `--objects-edge[-aggressive]` additionally populates `boundary[]` with the `-`-prefixed edge commits.

```json
{
  "ok": true,
  "command": "rev-list",
  "data": {
    "input": "HEAD",
    "inputs": ["HEAD"],
    "commits": [
      "abc1234def5678901234567890abcdef12345678"
    ],
    "entries": [
      {
        "commit": "abc1234def5678901234567890abcdef12345678",
        "side": "left",
        "cherry_equivalent": false,
        "parents": [
          "def5678901234567890abcdef12345678abc1234"
        ],
        "timestamp": 1715788800
      }
    ],
    "total": 1,
    "count_only": false,
    "parents": true,
    "children": false,
    "timestamp": true,
    "reverse": false,
    "first_parent": false,
    "author": null,
    "committer": null,
    "grep": [],
    "pathspecs": [],
    "left_right": true,
    "left_only": false,
    "right_only": false,
    "cherry_pick": false,
    "cherry_mark": true,
    "cherry": false,
    "since": null,
    "until": null,
    "merges": false,
    "no_merges": false,
    "min_parents": null,
    "max_parents": null,
    "no_min_parents": false,
    "no_max_parents": false,
    "max_count": 1,
    "skip": 0
  }
}
```

With `--children`, `entries[]` includes child commit IDs while `commits[]` remains plain:

```json
{
  "children": true,
  "commits": ["def5678901234567890abcdef12345678abc1234"],
  "entries": [
    {
      "commit": "def5678901234567890abcdef12345678abc1234",
      "children": ["abc1234def5678901234567890abcdef12345678"]
    }
  ]
}
```

## Parameter Comparison: Libra vs Git vs jj

| Feature | Libra | Git | jj |
|---------|-------|-----|----|
| Default target | `HEAD` | `HEAD` | current revision |
| Revision navigation | `HEAD~1`, tags, remote refs | Same | revsets |
| Multiple revisions | Supported, de-duplicated | Same | revsets |
| Exclusion/range syntax | `^A`, `A..B`, `A...B` | Same | revsets |
| Count and limit | `--count`, `-n` / `--max-count`, `--skip` | Same | revset functions |
| Time filters | `--since` / `--after`, `--until` / `--before` | Same | revset predicates |
| Parent-count filters | `--merges`, `--no-merges`, `--min-parents`, `--max-parents`, `--no-min-parents`, `--no-max-parents` | Same | revset predicates |
| First-parent traversal | `--first-parent` | Same | revset/graph predicates |
| Author filter | `--author <PATTERN>` | Same | revset predicates |
| Committer filter | `--committer <PATTERN>` | Same | revset predicates |
| Message grep | `--grep <PATTERN>` | Same | revset predicates |
| Path limitation | `-- <PATH>...` | Same | revset/file predicates |
| Symmetric side output/filtering | `--left-right`, `--left-only`, `--right-only` | Same | revset predicates/templates |
| Cherry-equivalence filtering | `--cherry`, `--cherry-pick`, `--cherry-mark` | Same | revset predicates/templates |
| Parent output | `--parents` | Same | revset/template output |
| Child output | `--children` | Same | revset/template output |
| Timestamp output | `--timestamp` | Same | template output |
| JSON output | `--json` | No | No |
| Ordering | Date-priority walk for eligible single-tip calls; global committer-date sort otherwise | Reachability / date-order walk | Revset-dependent |

## Date-priority walk

Eligible bare single-tip calls (options ⊆ `-n`/`--max-count`, `--skip`, `--first-parent`, `--date-order`) walk history with a priority queue keyed by committer timestamp, newest first. Same-second ties use discovery ordinal. On histories without clock skew or same-second ties, that matches a global newest-first sort; on skewed history it matches Git's date-priority order and can differ from the old global sort (for example `M, P2, P1, B, A` instead of `M, P2, P1, A, B`).

`rev-list -n N HEAD` is a prefix of unlimited `rev-list HEAD` for that walk. When `--max-count` is set, the walk stops after producing `skip + N` commits (parents of those yields are still enqueued). Unlimited eligible calls use the same walker without early stop.

Everything else — filters (`--merges`, `--author`, `--grep`, `--since`, …), `--count`, `--objects` / `--objects-edge` / `--objects-edge-aggressive`, `--in-commit-order`, `--filter` / `--no-filter` / `--filter-provided-objects`, `--indexed-objects`, `--parents` / `--children` / `--timestamp` / `--boundary`, `--reverse`, `--all`, `--not`, `--branches` / `--tags` / `--remotes` / `--glob` / `--exclude` / `--exclude-hidden`, `--full-history`, `--ancestry-path`, ranges / exclusions / multi-tip specs, and pathspecs — stays on the full collect + global sort path so filter-then-limit cannot under-count. That is an intentional asymmetry with `log`, whose filtered default-order calls still use the walker without early stop.

## Unsupported Git Options

The following Git `rev-list` options and option combinations are recognized so Libra fails with an explicit `LBR-UNSUPPORTED-001` diagnostic (exit 128) instead of an unknown-argument error:

| Option / Combination | Error & Remediation |
|---|---|
| `--unpacked` | Fails with `option '--unpacked' is not supported by libra rev-list`. Remediation: drop `--unpacked`, or see the `rev-list` row of `COMPATIBILITY.md` for the supported option set. |
| `--filter=sparse:oid=<blob>` | Fails with `--filter=sparse:oid=<blob> is not supported by libra rev-list`. Remediation: use a supported `--filter` specification (`blob:none`, `blob:limit=<n>[kmg]`, `tree:<depth>`, `object:type=<type>`, or `combine:`). |
| `--children` or `--first-parent` with `--full-history` and a pathspec | Fails with `--<children\|first-parent> with --full-history and a pathspec is not supported by libra rev-list`. Remediation: drop the option, or run without a pathspec. |
| `--children` or `--first-parent` with `--ancestry-path` and a pathspec | Fails with `--<children\|first-parent> with --ancestry-path and a pathspec is not supported by libra rev-list`. Remediation: drop the option, or run without a pathspec. |

## Error Handling

| Scenario | StableErrorCode | Exit |
|----------|-----------------|------|
| Ambiguous or bad revision/path (`ambiguous argument '<arg>': unknown revision or path not in the working tree.`, `ambiguous argument '<arg>': both revision and filename`, `<arg>: no such path in the working tree.`, or `bad revision '<arg>'` before `--` / for `^<rev>`; Git exits 128) | `LBR-CLI-003` | 129 |
| Non-global option placed after an implicit path (`option '<opt>' must come before non-option arguments`; Git exits 128) | `LBR-CLI-002` | 129 |
| Non-integer count option (`'<v>': not an integer`; Git exits 128) | `LBR-CLI-002` | 129 |
| Invalid `--disk-usage=<format>` (`invalid value for '--disk-usage=<format>': '<v>', the only allowed format is 'human'`, validated before any walk; Git exits 128) | `LBR-CLI-002` | 129 |
| Incompatible `-z` combination (`-z option used with unsupported option`, validated before any walk; Git exits 128) | `LBR-CLI-002` | 129 |
| Invalid or repeated `--exclude-hidden=<section>` (`unsupported section for hidden refs: <sec>`, `--exclude-hidden= passed more than once`, or `options '--exclude-hidden' and '--<branches\|tags\|remotes>' cannot be used together`; Git exits 128/129) | `LBR-CLI-002` | 129 |
| Invalid `--filter=<spec>` or `--filter` without `--objects` (`invalid filter-spec '<spec>'`, `expected 'tree:<depth>'`, `'<t>' for 'object:type=<type>' is not a valid object type`, `expected something after combine:`, `sparse:path filters support has been dropped`, `object filtering requires --objects`; Git exits 128) | `LBR-CLI-002` | 129 |
| Bare `--ancestry-path` without bottom commits (`--ancestry-path given but there are no bottom commits`; Git exits 128) | `LBR-CLI-002` | 129 |
| Unresolvable or non-commit `--ancestry-path=<commit>` anchor (`could not get commit for --ancestry-path argument <spec>`; Git exits 128) | `LBR-CLI-003` | 129 |
| Unsupported `--filter=sparse:oid=<blob>` (`--filter=sparse:oid=<blob> is not supported by libra rev-list`) | `LBR-UNSUPPORTED-001` | 128 |
| Unsupported `--children` / `--first-parent` with `--full-history` or `--ancestry-path` and a pathspec (`--<children\|first-parent> with --<full-history\|ancestry-path> and a pathspec is not supported by libra rev-list`) | `LBR-UNSUPPORTED-001` | 128 |
| Unsupported `--unpacked` (`option '--unpacked' is not supported by libra rev-list`) | `LBR-UNSUPPORTED-001` | 128 |
| Unreadable or newer-schema config database when evaluating `--exclude-hidden` (`failed to read hideRefs configuration from <local\|global\|system> config`) | `LBR-IO-001` | 128 |
| Invalid date filter | `LBR-CLI-002` | 129 |
| Invalid grep regex | `LBR-CLI-002` | 129 |
| Conflicting side/cherry flags | `LBR-CLI-002` | 129 |
| Conflicting parent/child output flags | `LBR-CLI-002` | 129 |
| Failed to read repository metadata | `LBR-IO-001` | 128 |
| Corrupt stored refs/objects | `LBR-REPO-002` | 128 |
## Wave AF Notes (`PLM-03` — closes `#538`)

- **Object filtering, bitmaps & disk usage (`DEFER-RL-01/02/04/05/06`)**: supports `--missing=print-info`, `--unpacked`, `--filter=sparse:oid=<blob>`, `--filter-print-omitted`, `t6102` object-type mismatch diagnostics, `--disk-usage[=human]`, and `--use-bitmap-index`.
- **Traversal, input & formatting (`DEFER-RL-03/06`)**: adds `--stdin`, `--topo-order`, `--graph`, `--pretty` / `--format` / `--oneline`, `--commit-header` / `--no-commit-header`, `--end-of-options`, and default TREESAME pathspec history simplification.
- **Hidden & namespaced refs (`DEFER-RL-08`)**: honors `--exclude-hidden`, `refs/hidden/*`, and `refs/namespaces/*` across both SQLite and Redb storage backends.

## Wave AG Notes (`GAW-05`)

- Emits Git-aligned `"not a commit"` diagnostics when traversing a commit with a non-commit parent object (`TC-3498` / `t6102#8`; `GAW-05` / `#670`).
