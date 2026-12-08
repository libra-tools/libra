//! Ordered argv scanning, ref-glob wildmatch, and input evaluation for
//! `rev-list` (RL-01 / RL-06 / RL-07 / ADR-RL-03 / ADR-RL-06).
//!
//! Provides a single source of truth for:
//! - `option_value_span`: determining whether a token inside `rev-list` argv
//!   is an option that consumes the following word as its separated value
//!   (including short-option clusters such as `-in -1` or `-qn 2`).
//! - `scan_rev_list_inputs`: scanning the post-`rev-list` argv slice into
//!   position-preserving `RevListInputItem` tokens (stopping at `--`).
//! - `wildmatch` and ref-glob normalization for `--branches`/`--tags`/
//!   `--remotes`/`--glob` and `--exclude`.

use std::ffi::OsString;

/// Ordered token produced by scanning `rev-list` argv before `--`
/// (ADR-RL-06 / RL-06 / RL-07).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RevListInputItem {
    /// Positional revision or implicit path argument (e.g. `main`, `^feat`, `a..b`).
    Spec(String),
    /// `--not` (flips inclusion/exclusion polarity for subsequent items).
    Not,
    /// `--all`
    All,
    /// `--branches[=<pattern>]`
    Branches {
        pattern: Option<String>,
        raw: String,
    },
    /// `--tags[=<pattern>]`
    Tags {
        pattern: Option<String>,
        raw: String,
    },
    /// `--remotes[=<pattern>]`
    Remotes {
        pattern: Option<String>,
        raw: String,
    },
    /// `--glob=<pattern>` or `--glob <pattern>`
    Glob { pattern: String, raw: String },
    /// `--exclude=<pattern>` or `--exclude <pattern>`
    Exclude { pattern: String, raw: String },
    /// `--exclude-hidden=<section>`
    ExcludeHidden { section: String, raw: String },
    /// `--indexed-objects`
    IndexedObjects,
    /// `--filter=<spec>` or `--filter <spec>`
    Filter { spec: String, raw: String },
    /// `--no-filter`
    NoFilter,
    /// Any other recognized option token (separated value already consumed).
    Opt { raw: String, is_global: bool },
    /// Explicit `--` separator; scanning stops immediately after this item.
    DashDash,
}

impl RevListInputItem {
    /// If this item represents a CLI option token, returns `(raw_token, is_global)`.
    pub(crate) fn option_info(&self) -> Option<(&str, bool)> {
        match self {
            Self::Not => Some(("--not", false)),
            Self::All => Some(("--all", false)),
            Self::IndexedObjects => Some(("--indexed-objects", false)),
            Self::NoFilter => Some(("--no-filter", false)),
            Self::Branches { raw, .. }
            | Self::Tags { raw, .. }
            | Self::Remotes { raw, .. }
            | Self::Glob { raw, .. }
            | Self::Exclude { raw, .. }
            | Self::ExcludeHidden { raw, .. }
            | Self::Filter { raw, .. } => Some((raw.as_str(), false)),
            Self::Opt { raw, is_global } => Some((raw.as_str(), *is_global)),
            Self::Spec(_) | Self::DashDash => None,
        }
    }
}

/// Inspect `args[idx]` against the built `rev-list` clap command metadata
/// (including propagated global options) and return how many argv words belong
/// to this option:
///
/// - `2` when `args[idx]` is a known long option (`--max-count`, `--skip`, ...)
///   or short option / short-option cluster (`-n`, `-in`, `-qn`, ...) that
///   consumes `args[idx + 1]` as its separated value (and `idx + 1 < args.len()`).
/// - `1` when `args[idx]` is a known option whose value is attached (`--opt=v`,
///   `-n2x`, `-in2`, `-qn2`), a known flag that takes no value (`--all`, `-i`),
///   or a separated-value option at the end of `args`.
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

    // Single-dash short option or short-option cluster (e.g. `-n`, `-n2x`, `-in`, `-qn`).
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

/// Scan the argv tokens following the `rev-list` subcommand into an ordered
/// list of [`RevListInputItem`]s up to and including the first `--`
/// (ADR-RL-06 / RL-06 / RL-07).
///
/// `cmd` must be the built `rev-list` subcommand (with propagated global
/// options from the root `Cli` command).
pub(crate) fn scan_rev_list_inputs(
    args: &[OsString],
    cmd: &clap::Command,
) -> Vec<RevListInputItem> {
    let mut items = Vec::new();
    let mut idx = 0usize;
    let mut end_of_options = false;

    while idx < args.len() {
        if args[idx] == "--" {
            items.push(RevListInputItem::DashDash);
            break;
        }

        if end_of_options {
            items.push(RevListInputItem::Spec(
                args[idx].to_string_lossy().into_owned(),
            ));
            idx += 1;
            continue;
        }

        if args[idx] == "--end-of-options" {
            items.push(RevListInputItem::Opt {
                raw: "--end-of-options".to_string(),
                is_global: false,
            });
            end_of_options = true;
            idx += 1;
            continue;
        }

        let span = option_value_span(args, idx, cmd);
        if span > 0 {
            let raw = args[idx].to_string_lossy().into_owned();
            if raw == "--not" {
                items.push(RevListInputItem::Not);
            } else if raw == "--all" {
                items.push(RevListInputItem::All);
            } else if raw == "--branches" {
                items.push(RevListInputItem::Branches { pattern: None, raw });
            } else if let Some(pat) = raw.strip_prefix("--branches=") {
                items.push(RevListInputItem::Branches {
                    pattern: Some(pat.to_string()),
                    raw,
                });
            } else if raw == "--tags" {
                items.push(RevListInputItem::Tags { pattern: None, raw });
            } else if let Some(pat) = raw.strip_prefix("--tags=") {
                items.push(RevListInputItem::Tags {
                    pattern: Some(pat.to_string()),
                    raw,
                });
            } else if raw == "--remotes" {
                items.push(RevListInputItem::Remotes { pattern: None, raw });
            } else if let Some(pat) = raw.strip_prefix("--remotes=") {
                items.push(RevListInputItem::Remotes {
                    pattern: Some(pat.to_string()),
                    raw,
                });
            } else if raw == "--glob" {
                let pattern = if span >= 2 {
                    args.get(idx + 1)
                        .map(|value| value.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                items.push(RevListInputItem::Glob { pattern, raw });
            } else if let Some(pat) = raw.strip_prefix("--glob=") {
                items.push(RevListInputItem::Glob {
                    pattern: pat.to_string(),
                    raw,
                });
            } else if raw == "--exclude" {
                let pattern = if span >= 2 {
                    args.get(idx + 1)
                        .map(|value| value.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                items.push(RevListInputItem::Exclude { pattern, raw });
            } else if let Some(pat) = raw.strip_prefix("--exclude=") {
                items.push(RevListInputItem::Exclude {
                    pattern: pat.to_string(),
                    raw,
                });
            } else if let Some(section) = raw.strip_prefix("--exclude-hidden=") {
                items.push(RevListInputItem::ExcludeHidden {
                    section: section.to_string(),
                    raw,
                });
            } else if raw == "--indexed-objects" {
                items.push(RevListInputItem::IndexedObjects);
            } else if raw == "--no-filter" {
                items.push(RevListInputItem::NoFilter);
            } else if raw == "--filter" {
                let spec = if span >= 2 {
                    args.get(idx + 1)
                        .map(|value| value.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                items.push(RevListInputItem::Filter { spec, raw });
            } else if let Some(spec) = raw.strip_prefix("--filter=") {
                items.push(RevListInputItem::Filter {
                    spec: spec.to_string(),
                    raw,
                });
            } else {
                let is_global = is_global_option_token(&raw, cmd);
                items.push(RevListInputItem::Opt { raw, is_global });
            }
            idx += span;
            continue;
        }

        // Preserve un-rewritten Git `-<digit>...` count shorthands as non-global options
        // when `scan_rev_list_inputs` is called directly on raw argv.
        if let Some(text) = args[idx].to_str()
            && text.starts_with('-')
            && text.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
        {
            items.push(RevListInputItem::Opt {
                raw: text.to_string(),
                is_global: false,
            });
            idx += 1;
            continue;
        }

        items.push(RevListInputItem::Spec(
            args[idx].to_string_lossy().into_owned(),
        ));
        idx += 1;
    }

    items
}

/// Returns true when `pattern` contains Git glob metacharacters (`*`, `?`, `[`, `\`).
pub(crate) fn has_glob_specials(pattern: &str) -> bool {
    pattern
        .bytes()
        .any(|b| matches!(b, b'*' | b'?' | b'[' | b'\\'))
}

/// Normalize a `--branches[=<pat>]`, `--tags[=<pat>]`, or `--remotes[=<pat>]`
/// pattern for matching short ref names (Git `refs.c:normalize_glob_ref`).
///
/// - Omitted or empty pattern matches all refs in that namespace (`*`).
/// - Patterns without glob specials append implied `/*` (or `*` when ending with `/`).
pub(crate) fn normalize_short_ref_glob(pattern: Option<&str>) -> String {
    match pattern {
        None | Some("") => "*".to_string(),
        Some(pat) if !has_glob_specials(pat) => {
            if pat.ends_with('/') {
                format!("{pat}*")
            } else {
                format!("{pat}/*")
            }
        }
        Some(pat) => pat.to_string(),
    }
}

/// Normalize a `--glob=<pat>` pattern for matching full `refs/...` names
/// (Git `refs.c:normalize_glob_ref` with `prefix = NULL`).
///
/// - Prepends `refs/` when `pattern` does not already start with `refs/`.
/// - Patterns without glob specials append implied `/*` (or `*` when ending with `/`).
pub(crate) fn normalize_full_ref_glob(pattern: &str) -> String {
    let prefixed = if pattern.starts_with("refs/") {
        pattern.to_string()
    } else {
        format!("refs/{pattern}")
    };
    if !has_glob_specials(pattern) {
        if prefixed.ends_with('/') {
            format!("{prefixed}*")
        } else {
            format!("{prefixed}/*")
        }
    } else {
        prefixed
    }
}

/// Git `wildmatch(pattern, text, 0)` implementation for `rev-list` ref selection
/// and `--exclude` matching (ADR-RL-06 / RL-07):
/// - `*` matches zero or more of any character (including `/`).
/// - `?` matches any single character (including `/`).
/// - `[...]` matches a character class with ranges (`a-z`), negation (`!`/`^`),
///   leading literal `]`, and `\` escapes.
/// - `\c` escapes the following character literally.
pub(crate) fn wildmatch(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti: usize = 0;

    while ti < t.len() {
        if pi < p.len() {
            match p[pi] {
                '*' => {
                    while pi < p.len() && p[pi] == '*' {
                        pi += 1;
                    }
                    star_pi = Some(pi);
                    star_ti = ti;
                    continue;
                }
                '?' => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                '\\' => {
                    if pi + 1 < p.len() && p[pi + 1] == t[ti] {
                        pi += 2;
                        ti += 1;
                        continue;
                    }
                }
                '[' => {
                    if let Some((matched, next_pi)) = match_char_class(&p, pi + 1, t[ti]) {
                        if matched {
                            pi = next_pi;
                            ti += 1;
                            continue;
                        }
                    } else {
                        // Unclosed `[` aborts matching (Git `WM_ABORT_ALL`).
                        return false;
                    }
                }
                ch if ch == t[ti] => {
                    pi += 1;
                    ti += 1;
                    continue;
                }
                _ => {}
            }
        }

        if let Some(saved_pi) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = saved_pi;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }

    pi == p.len()
}

/// Match a single character `ch` against a bracket expression starting right
/// after `[` at `start`. Returns `Some((matched, next_pi))` where `next_pi`
/// points just past the closing `]`, or `None` if no closing `]` exists.
fn match_char_class(p: &[char], start: usize, ch: char) -> Option<(bool, usize)> {
    let mut i = start;
    if i >= p.len() {
        return None;
    }
    let negated = if p[i] == '!' || p[i] == '^' {
        i += 1;
        true
    } else {
        false
    };

    let mut matched = false;
    let mut first = true;
    while i < p.len() {
        if p[i] == ']' && !first {
            return Some((if negated { !matched } else { matched }, i + 1));
        }
        first = false;

        let item_start = if p[i] == '\\' {
            i += 1;
            if i >= p.len() {
                return None;
            }
            let escaped = p[i];
            i += 1;
            escaped
        } else {
            let literal = p[i];
            i += 1;
            literal
        };

        if i + 1 < p.len() && p[i] == '-' && p[i + 1] != ']' {
            i += 1; // skip '-'
            let item_end = if p[i] == '\\' {
                i += 1;
                if i >= p.len() {
                    return None;
                }
                let escaped = p[i];
                i += 1;
                escaped
            } else {
                let literal = p[i];
                i += 1;
                literal
            };
            if item_start <= ch && ch <= item_end {
                matched = true;
            }
        } else if ch == item_start {
            matched = true;
        }
    }

    None
}

/// Build Git's canonical namespace prefix (`refs/namespaces/<ns>/...`) from
/// `GIT_NAMESPACE` (e.g. `foo/bar` -> `refs/namespaces/foo/refs/namespaces/bar/`).
pub(crate) fn git_namespace_prefix(raw_ns: &str) -> Option<String> {
    let mut prefix = String::new();
    for segment in raw_ns.split('/') {
        let trimmed = segment.trim();
        if trimmed.is_empty() {
            continue;
        }
        prefix.push_str("refs/namespaces/");
        prefix.push_str(trimmed);
        prefix.push('/');
    }
    (!prefix.is_empty()).then_some(prefix)
}

/// Evaluate Git's `transfer.hideRefs` / `<section>.hideRefs` rules against a
/// full ref name (ADR-RL-06 / RL-08 / Git `refs.c:1719-1771`).
///
/// Rules are evaluated from back to front (last matching rule wins):
/// - A leading `!` negates the match (unhides the ref).
/// - A leading `^` (after optional `!`) matches against the full unstripped
///   ref name; without `^`, when `namespace_prefix` is active (e.g.
///   `refs/namespaces/foo/`), rules match against the namespace-stripped name
///   and refs outside that namespace do not match.
/// - Trailing `/` characters are stripped from the pattern.
/// - A rule matches iff `target == pattern` or `target` starts with
///   `pattern + "/"`.
pub(crate) fn ref_is_hidden_in_namespace(
    refname: &str,
    rules: &[String],
    namespace_prefix: Option<&str>,
) -> bool {
    let stripped = namespace_prefix.and_then(|prefix| refname.strip_prefix(prefix));
    for rule in rules.iter().rev() {
        let mut pattern = rule.as_str();
        let neg = if let Some(rest) = pattern.strip_prefix('!') {
            pattern = rest;
            true
        } else {
            false
        };
        let match_full = if let Some(rest) = pattern.strip_prefix('^') {
            pattern = rest;
            true
        } else {
            false
        };
        let target = if match_full || namespace_prefix.is_none() {
            refname
        } else {
            let Some(rel) = stripped else {
                continue;
            };
            rel
        };
        let trimmed = pattern.trim_end_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = target.strip_prefix(trimmed)
            && (rest.is_empty() || rest.starts_with('/'))
        {
            return !neg;
        }
    }
    false
}

/// Evaluate Git's `transfer.hideRefs` / `<section>.hideRefs` rules against a
/// full ref name without an active `GIT_NAMESPACE`.
pub(crate) fn ref_is_hidden(refname: &str, rules: &[String]) -> bool {
    ref_is_hidden_in_namespace(refname, rules, None)
}

fn is_global_option_token(token: &str, rev_list_cmd: &clap::Command) -> bool {
    if let Some(long_body) = token.strip_prefix("--") {
        let name = long_body
            .split_once('=')
            .map_or(long_body, |(name, _)| name);
        return rev_list_cmd.get_arguments().any(|arg| {
            arg.is_global_set()
                && (arg.get_long() == Some(name)
                    || arg
                        .get_all_aliases()
                        .is_some_and(|aliases| aliases.into_iter().any(|alias| alias == name)))
        });
    }
    if let Some(cluster) = token.strip_prefix('-')
        && !cluster.is_empty()
    {
        for ch in cluster.chars() {
            let Some(arg) = find_short_arg(rev_list_cmd, ch) else {
                return false;
            };
            if !arg.is_global_set() {
                return false;
            }
            if takes_separated_value(arg) {
                return true;
            }
        }
        return true;
    }
    false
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
