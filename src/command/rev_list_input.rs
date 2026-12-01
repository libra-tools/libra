//! Argv value-span inspection for `rev-list` (RL-01 / ADR-RL-03 / ADR-RL-06).
//!
//! Provides a single source of truth (`option_value_span`) for determining
//! whether a token inside `rev-list` argv is an option that consumes the
//! following word as its separated value, including short-option clusters such
//! as `-in -1` (where `-n` takes `-1` as its value).

use std::ffi::OsString;

/// Inspect `args[idx]` against the built `rev-list` clap command metadata
/// (including propagated global options) and return how many argv words belong
/// to this option:
///
/// - `2` when `args[idx]` is a known long option (`--max-count`, `--skip`, ...)
///   or short option / short-option cluster (`-n`, `-in`, ...) that consumes
///   `args[idx + 1]` as its separated value (and `idx + 1 < args.len()`).
/// - `1` when `args[idx]` is a known option whose value is attached (`--opt=v`,
///   `-n2x`, `-in2`), a known flag that takes no value (`--all`, `-i`), or a
///   separated-value option at the end of `args`.
/// - `0` when `args[idx]` is not a recognized option (e.g. `-1`, `-1q`,
///   positional revisions, `-`, `--`, or non-UTF-8).
pub(crate) fn option_value_span(args: &[OsString], idx: usize, cmd: &clap::Command) -> usize {
    let Some(token) = args.get(idx).and_then(|value| value.to_str()) else {
        return 0;
    };
    if !token.starts_with('-') || token == "-" || token == "--" {
        return 0;
    }

    if let Some(long_body) = token.strip_prefix("--") {
        if let Some((name, _attached)) = long_body.split_once('=') {
            return usize::from(find_long_arg(cmd, name).is_some());
        }
        let Some(arg) = find_long_arg(cmd, long_body) else {
            return 0;
        };
        return if takes_separated_value(arg) && idx + 1 < args.len() {
            2
        } else {
            1
        };
    }

    // Single-dash short option or short-option cluster (e.g. `-n`, `-n2x`, `-in`).
    let cluster = &token[1..];
    let mut matched_any = false;
    for (byte_pos, ch) in cluster.char_indices() {
        let Some(arg) = find_short_arg(cmd, ch) else {
            return 0;
        };
        matched_any = true;
        if takes_separated_value(arg) {
            let has_attached_tail = byte_pos + ch.len_utf8() < cluster.len();
            return if has_attached_tail || idx + 1 >= args.len() {
                1
            } else {
                2
            };
        }
    }

    usize::from(matched_any)
}

fn find_long_arg<'a>(cmd: &'a clap::Command, name: &str) -> Option<&'a clap::Arg> {
    cmd.get_arguments().find(|arg| {
        arg.get_long() == Some(name)
            || arg
                .get_all_aliases()
                .is_some_and(|aliases| aliases.into_iter().any(|alias| alias == name))
    })
}

fn find_short_arg(cmd: &clap::Command, short: char) -> Option<&clap::Arg> {
    cmd.get_arguments().find(|arg| {
        arg.get_short() == Some(short)
            || arg
                .get_all_short_aliases()
                .is_some_and(|aliases| aliases.into_iter().any(|alias| alias == short))
    })
}

fn takes_separated_value(arg: &clap::Arg) -> bool {
    arg.get_action().takes_values()
        && !arg.is_require_equals_set()
        && arg
            .get_num_args()
            .is_none_or(|range| range.min_values() > 0)
}
