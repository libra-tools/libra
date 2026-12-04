//! Raw argv pre-scanner for `libra grep` (ADR-GP-02).
//!
//! Locates the `grep` subcommand using the root `clap::Command` global option
//! metadata (never a hand-written list), separates option values from
//! positional arguments and `--` separators, rewrites `-e`/`--regexp` and
//! `-f`/`--file` values to attached `--regexp=<val>`/`--file=<val>` form so
//! clap never mistakes hyphen/operator-like values (such as `--`, `-.`,
//! `--not`) for flags, and records ordered expression tokens alongside raw
//! positional tokens (including `--` separators).

use std::{collections::HashMap, ffi::OsString};

/// One expression-related option seen before `--` in `libra grep`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrepExprTokenKind {
    Regexp(String),
    PatternFile(String),
    And,
    Or,
    Not,
    LParen,
    RParen,
}

/// Recorded expression token with its original option spelling and whether it
/// appeared after the first positional argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrepExprToken {
    pub(crate) kind: GrepExprTokenKind,
    pub(crate) raw_option: String,
    pub(crate) after_positional: bool,
}

/// Raw non-option token recorded in the `grep` argument slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrepRawPositional {
    Arg(String),
    DashDash,
}

/// Output of [`normalize_grep_argv`].
#[derive(Debug, Clone)]
pub(crate) struct GrepArgvResolution {
    /// Rewritten argv passed to `Cli::try_parse_from`.
    pub(crate) argv: Vec<OsString>,
    /// True when the invocation targets the `grep` subcommand.
    pub(crate) is_grep: bool,
    /// Ordered expression tokens seen in the `grep` slice.
    pub(crate) expr_tokens: Vec<GrepExprToken>,
    /// Raw positional tokens (including unconsumed `--` separators) in order.
    pub(crate) raw_positionals: Vec<GrepRawPositional>,
    /// First `-e`/`--regexp`/`-f`/`--file` option that appeared after a
    /// positional argument (ADR-GP-02 #6).
    pub(crate) first_expr_option_after_positional: Option<String>,
    /// Effective numeric context shorthand (`-1`..`-9`, equivalent to `-C <n>`)
    /// when it appeared after any explicit `-A`/`-B`/`-C` context flag and was
    /// not consumed as the value of another option (such as `-m -1` or
    /// `--max-depth -1`).
    pub(crate) numeric_context: Option<usize>,
}

impl GrepArgvResolution {
    fn unchanged(argv: Vec<OsString>) -> Self {
        Self {
            argv,
            is_grep: false,
            expr_tokens: Vec::new(),
            raw_positionals: Vec::new(),
            first_expr_option_after_positional: None,
            numeric_context: None,
        }
    }
}

fn collect_long_short_arities(cmd: &clap::Command) -> (HashMap<String, bool>, HashMap<char, bool>) {
    let mut longs = HashMap::new();
    let mut shorts = HashMap::new();
    for arg in cmd.get_arguments() {
        let num_args = arg.get_num_args();
        let takes_values = arg.get_action().takes_values();
        let min_vals = num_args
            .map(|r| r.min_values())
            .unwrap_or(usize::from(takes_values));
        let max_vals = num_args
            .map(|r| r.max_values())
            .unwrap_or(usize::from(takes_values));
        let takes_separate_value = min_vals >= 1 && !arg.is_require_equals_set();
        let short_takes_value = max_vals >= 1 && !arg.is_require_equals_set();
        if let Some(long) = arg.get_long() {
            longs.insert(long.to_string(), takes_separate_value);
        }
        for alias in arg.get_all_aliases().unwrap_or_default() {
            longs.insert(alias.to_string(), takes_separate_value);
        }
        if let Some(short) = arg.get_short() {
            shorts.insert(short, short_takes_value);
        }
        for alias in arg.get_all_short_aliases().unwrap_or_default() {
            shorts.insert(alias, short_takes_value);
        }
    }
    (longs, shorts)
}

/// Locate the `grep` subcommand using the root command's global-arg metadata
/// and rewrite only its argument slice. Any non-`grep` command returns `argv`
/// unchanged.
pub(crate) fn normalize_grep_argv(
    raw_argv: Vec<OsString>,
    root: &clap::Command,
) -> GrepArgvResolution {
    let (global_longs, global_shorts) = collect_long_short_arities(root);

    // Step 1: locate the subcommand token by skipping leading global options.
    let mut i = 1usize; // skip argv[0]
    while i < raw_argv.len() {
        let Some(token) = raw_argv[i].to_str() else {
            return GrepArgvResolution::unchanged(raw_argv);
        };
        if token == "--" {
            return GrepArgvResolution::unchanged(raw_argv);
        }
        if let Some(long) = token.strip_prefix("--") {
            let name = long.split_once('=').map(|(n, _)| n).unwrap_or(long);
            let attached = long.contains('=');
            match global_longs.get(name) {
                Some(true) if !attached => i += 2,
                Some(_) => i += 1,
                None => return GrepArgvResolution::unchanged(raw_argv),
            }
            continue;
        }
        if let Some(cluster) = token.strip_prefix('-') {
            if cluster.is_empty() {
                break;
            }
            let mut consumed_value = false;
            let mut attached_equals = false;
            for ch in cluster.chars() {
                if ch == '=' {
                    attached_equals = true;
                    break;
                }
                match global_shorts.get(&ch) {
                    Some(true) => {
                        consumed_value = true;
                        break;
                    }
                    Some(false) => {}
                    None => return GrepArgvResolution::unchanged(raw_argv),
                }
            }
            if !attached_equals
                && consumed_value
                && cluster.ends_with(|c: char| global_shorts.get(&c) == Some(&true))
            {
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        // First non-option token is the subcommand.
        if token != "grep" {
            return GrepArgvResolution::unchanged(raw_argv);
        }
        break;
    }

    if i >= raw_argv.len() || raw_argv[i].to_str() != Some("grep") {
        return GrepArgvResolution::unchanged(raw_argv);
    }

    // Step 2: build combined arity tables (root globals U grep options).
    let mut grep_longs = global_longs;
    let mut grep_shorts = global_shorts;
    if let Some(grep_cmd) = root
        .get_subcommands()
        .find(|candidate| candidate.get_name() == "grep")
    {
        let (sub_longs, sub_shorts) = collect_long_short_arities(grep_cmd);
        grep_longs.extend(sub_longs);
        grep_shorts.extend(sub_shorts);
    }

    let mut out_argv: Vec<OsString> = raw_argv[..=i].to_vec();
    let mut expr_tokens: Vec<GrepExprToken> = Vec::new();
    let mut raw_positionals: Vec<GrepRawPositional> = Vec::new();
    let mut seen_positional = false;
    let mut first_expr_option_after_positional: Option<String> = None;
    let mut numeric_context: Option<(usize, usize)> = None;
    let mut explicit_context: Option<usize> = None;

    let mut idx = i + 1;
    let mut after_first_dashdash = false;

    while idx < raw_argv.len() {
        if after_first_dashdash {
            let item = &raw_argv[idx];
            out_argv.push(item.clone());
            if item.to_str() == Some("--") {
                raw_positionals.push(GrepRawPositional::DashDash);
            } else {
                raw_positionals.push(GrepRawPositional::Arg(item.to_string_lossy().into_owned()));
            }
            idx += 1;
            continue;
        }

        let Some(token) = raw_argv[idx].to_str() else {
            out_argv.push(raw_argv[idx].clone());
            raw_positionals.push(GrepRawPositional::Arg(
                raw_argv[idx].to_string_lossy().into_owned(),
            ));
            seen_positional = true;
            idx += 1;
            continue;
        };

        if token == "--" {
            out_argv.push(raw_argv[idx].clone());
            raw_positionals.push(GrepRawPositional::DashDash);
            after_first_dashdash = true;
            idx += 1;
            continue;
        }

        // Expression boolean operators (recorded in order).
        if matches!(token, "--and" | "--or" | "--not") {
            let kind = match token {
                "--and" => GrepExprTokenKind::And,
                "--or" => GrepExprTokenKind::Or,
                _ => GrepExprTokenKind::Not,
            };
            if seen_positional && first_expr_option_after_positional.is_none() {
                first_expr_option_after_positional = Some(token.to_string());
            }
            expr_tokens.push(GrepExprToken {
                kind,
                raw_option: token.to_string(),
                after_positional: seen_positional,
            });
            out_argv.push(raw_argv[idx].clone());
            idx += 1;
            continue;
        }
        if !seen_positional && matches!(token, "(" | ")") {
            let kind = if token == "(" {
                GrepExprTokenKind::LParen
            } else {
                GrepExprTokenKind::RParen
            };
            expr_tokens.push(GrepExprToken {
                kind,
                raw_option: token.to_string(),
                after_positional: false,
            });
            out_argv.push(OsString::from(if token == "(" {
                "--__expr-open"
            } else {
                "--__expr-close"
            }));
            idx += 1;
            continue;
        }

        // Long options inside the `grep` slice.
        if let Some(long) = token.strip_prefix("--") {
            if let Some((name, value)) = long.split_once('=') {
                if name == "regexp" {
                    if seen_positional && first_expr_option_after_positional.is_none() {
                        first_expr_option_after_positional = Some("--regexp".to_string());
                    }
                    expr_tokens.push(GrepExprToken {
                        kind: GrepExprTokenKind::Regexp(value.to_string()),
                        raw_option: "--regexp".to_string(),
                        after_positional: seen_positional,
                    });
                    out_argv.push(OsString::from(format!("--regexp={value}")));
                    idx += 1;
                    continue;
                }
                if name == "file" {
                    if seen_positional && first_expr_option_after_positional.is_none() {
                        first_expr_option_after_positional = Some("--file".to_string());
                    }
                    expr_tokens.push(GrepExprToken {
                        kind: GrepExprTokenKind::PatternFile(value.to_string()),
                        raw_option: "--file".to_string(),
                        after_positional: seen_positional,
                    });
                    out_argv.push(OsString::from(format!("--file={value}")));
                    idx += 1;
                    continue;
                }
                if matches!(name, "after-context" | "before-context" | "context") {
                    explicit_context = Some(idx);
                }
                out_argv.push(raw_argv[idx].clone());
                idx += 1;
                continue;
            }

            if long == "regexp" {
                if seen_positional && first_expr_option_after_positional.is_none() {
                    first_expr_option_after_positional = Some("--regexp".to_string());
                }
                if let Some(val_os) = raw_argv.get(idx + 1) {
                    let val = val_os.to_string_lossy().into_owned();
                    expr_tokens.push(GrepExprToken {
                        kind: GrepExprTokenKind::Regexp(val.clone()),
                        raw_option: "--regexp".to_string(),
                        after_positional: seen_positional,
                    });
                    let mut attached = OsString::from("--regexp=");
                    attached.push(val_os);
                    out_argv.push(attached);
                    idx += 2;
                } else {
                    out_argv.push(raw_argv[idx].clone());
                    idx += 1;
                }
                continue;
            }
            if long == "file" {
                if seen_positional && first_expr_option_after_positional.is_none() {
                    first_expr_option_after_positional = Some("--file".to_string());
                }
                if let Some(val_os) = raw_argv.get(idx + 1) {
                    let val = val_os.to_string_lossy().into_owned();
                    expr_tokens.push(GrepExprToken {
                        kind: GrepExprTokenKind::PatternFile(val.clone()),
                        raw_option: "--file".to_string(),
                        after_positional: seen_positional,
                    });
                    let mut attached = OsString::from("--file=");
                    attached.push(val_os);
                    out_argv.push(attached);
                    idx += 2;
                } else {
                    out_argv.push(raw_argv[idx].clone());
                    idx += 1;
                }
                continue;
            }

            if matches!(long, "after-context" | "before-context" | "context") {
                explicit_context = Some(idx);
            }
            out_argv.push(raw_argv[idx].clone());
            if grep_longs.get(long) == Some(&true) {
                if let Some(val_os) = raw_argv.get(idx + 1) {
                    out_argv.push(val_os.clone());
                    idx += 2;
                } else {
                    idx += 1;
                }
            } else {
                idx += 1;
            }
            continue;
        }

        // Short options (or clusters) inside the `grep` slice.
        if let Some(cluster) = token.strip_prefix('-')
            && !cluster.is_empty()
        {
            let chars: Vec<(usize, char)> = cluster.char_indices().collect();
            let mut prefix_flags = String::new();
            let mut handled = false;
            let mut pos = 0;

            while pos < chars.len() {
                let (byte_idx, ch) = chars[pos];
                if ch == '=' {
                    // e.g. `-J=ndjson`: pass token verbatim to clap.
                    out_argv.push(raw_argv[idx].clone());
                    idx += 1;
                    handled = true;
                    break;
                }
                if ch == 'e' || ch == 'f' {
                    if !prefix_flags.is_empty() {
                        out_argv.push(OsString::from(format!("-{prefix_flags}")));
                    }
                    let raw_opt = if ch == 'e' { "-e" } else { "-f" };
                    let long_prefix = if ch == 'e' { "--regexp=" } else { "--file=" };
                    if seen_positional && first_expr_option_after_positional.is_none() {
                        first_expr_option_after_positional = Some(raw_opt.to_string());
                    }
                    let rest_start = byte_idx + ch.len_utf8();
                    if rest_start < cluster.len() {
                        let attached_val = &cluster[rest_start..];
                        let kind = if ch == 'e' {
                            GrepExprTokenKind::Regexp(attached_val.to_string())
                        } else {
                            GrepExprTokenKind::PatternFile(attached_val.to_string())
                        };
                        expr_tokens.push(GrepExprToken {
                            kind,
                            raw_option: raw_opt.to_string(),
                            after_positional: seen_positional,
                        });
                        out_argv.push(OsString::from(format!("{long_prefix}{attached_val}")));
                        idx += 1;
                    } else if let Some(val_os) = raw_argv.get(idx + 1) {
                        let val = val_os.to_string_lossy().into_owned();
                        let kind = if ch == 'e' {
                            GrepExprTokenKind::Regexp(val)
                        } else {
                            GrepExprTokenKind::PatternFile(val)
                        };
                        expr_tokens.push(GrepExprToken {
                            kind,
                            raw_option: raw_opt.to_string(),
                            after_positional: seen_positional,
                        });
                        let mut attached = OsString::from(long_prefix);
                        attached.push(val_os);
                        out_argv.push(attached);
                        idx += 2;
                    } else {
                        out_argv.push(OsString::from(raw_opt));
                        idx += 1;
                    }
                    handled = true;
                    break;
                }

                if ch == 'O' {
                    // ADR-GP-10: `-O[<cmd>]` only accepts an attached value and
                    // never consumes the following argv token. Rewrite to long
                    // form so clap parses it with `require_equals = true`.
                    if !prefix_flags.is_empty() {
                        out_argv.push(OsString::from(format!("-{prefix_flags}")));
                    }
                    let rest_start = byte_idx + ch.len_utf8();
                    if rest_start < cluster.len() {
                        let attached_val = &cluster[rest_start..];
                        out_argv.push(OsString::from(format!(
                            "--open-files-in-pager={attached_val}"
                        )));
                    } else {
                        out_argv.push(OsString::from("--open-files-in-pager"));
                    }
                    idx += 1;
                    handled = true;
                    break;
                }

                if grep_shorts.get(&ch) == Some(&true) {
                    if matches!(ch, 'A' | 'B' | 'C') {
                        explicit_context = Some(idx);
                    }
                    // Other value-taking short option (e.g. `-A`, `-B`, `-C`, `-m`).
                    out_argv.push(raw_argv[idx].clone());
                    let rest_start = byte_idx + ch.len_utf8();
                    if rest_start < cluster.len() {
                        idx += 1;
                    } else if let Some(val_os) = raw_argv.get(idx + 1) {
                        out_argv.push(val_os.clone());
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                    handled = true;
                    break;
                }

                if ('1'..='9').contains(&ch) {
                    numeric_context = Some((idx, usize::from(ch as u8 - b'0')));
                }

                prefix_flags.push(ch);
                pos += 1;
            }

            if !handled {
                out_argv.push(raw_argv[idx].clone());
                idx += 1;
            }
            continue;
        }

        // Positional token (revision, pattern, or pathspec).
        out_argv.push(raw_argv[idx].clone());
        raw_positionals.push(GrepRawPositional::Arg(token.to_string()));
        seen_positional = true;
        idx += 1;
    }

    let numeric_context = numeric_context.and_then(|(pos, count)| {
        explicit_context
            .is_none_or(|exp| pos > exp)
            .then_some(count)
    });

    GrepArgvResolution {
        argv: out_argv,
        is_grep: true,
        expr_tokens,
        raw_positionals,
        first_expr_option_after_positional,
        numeric_context,
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn gp01_non_grep_argv_unchanged() {
        let input: Vec<OsString> = ["libra", "status", "-s", "--", "and.txt"]
            .into_iter()
            .map(OsString::from)
            .collect();
        let root = crate::cli::Cli::command();
        let resolution = normalize_grep_argv(input.clone(), &root);
        assert_eq!(resolution.argv, input);
        assert!(!resolution.is_grep);
    }
}
