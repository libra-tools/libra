# `fmt-merge-msg` Implementation Notes

## Architecture & ADRs

- **ADR-I975-01 / ADR-I975-02 (Single Synthesizer):** `src/command/fmt_merge_msg.rs` is a thin plumbing adapter responsible only for CLI parsing, `FETCH_HEAD` input parsing, config reads (`core.commentChar`, `user.name`), and stdout output. All subject formatting and shortlog rendering live in `src/command/merge_message.rs`, keeping `merge` and `pull` output byte-identical.
- **ADR-I975-03 (Fail-Closed Validation):** Every non-empty input line is validated into `Vec<FetchHeadEntry>` before any object load or stdout write. Invalid syntax, invalid OIDs, and missing commit objects return `LBR-CLI-002` (`CliInvalidArguments`, exit 129) with empty stdout.
- **ADR-I975-04 (Statistics Block & Single Revwalk):** `merge_message::collect_side_subjects_with_stats` performs a single BFS revwalk collecting both up to `limit` shortlog subjects (plus exact total count) and author/committer counts. Author counts sort descending by commit count (tie-broken lexicographically). `core.commentChar` prefixes only `By` / `Via` lines while preserving `* <label>:`. `--no-log` and `--log=0` suppress both statistics and shortlog.
- **Wave AB (`MP2-02` #975, `MP2-09` #999):** `merge_message::peel_to_commit_with_tag_message` peels annotated/nested (depth <= 16)/signed tags to commits, strips PGP signature armor, folds tag bodies for both `--no-log` and `--log=<n>`, pluralizes `Merge tags ...` subjects, and rejects non-commit tags fail-closed (`LBR-CLI-002`, exit 129). `merge_message::should_suppress_destination` shares cascaded `merge.suppressDest` (`WM_PATHNAME` glob + empty-value reset + append-after-clear) and `merge_message::validate_into_name` validates `--into-name` identically across `fmt-merge-msg` and `merge`.

## Scope & Classification

- `command_scope`: `ReadOnly` (never writes objects, index, or DB state).
- `is_mutating_command`: `false`.
- Visible in root `--help` under `Maintenance And Plumbing`.
