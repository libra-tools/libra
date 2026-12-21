//! Diff output rendering: word diff, patch/stat summary, shortstat/stat and colorization.
//! These renderers consume the `DiffOutput` produced by the compare pipeline and never
//! re-scan or re-compare repository state.
#![allow(unused_imports)]
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet, VecDeque},
    fmt::Write as _,
    io::{self, IsTerminal},
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use clap::Parser;
use colored::Colorize;
use git_internal::{
    Diff,
    hash::{HashKind, ObjectHash, set_hash_kind},
    internal::{
        index::{Index, IndexEntry, Time},
        object::{
            ObjectTrait,
            blob::Blob,
            commit::Commit,
            tree::{Tree, TreeItemMode},
            types::ObjectType,
        },
        pack::utils::calculate_object_hash,
    },
};
use serde::Serialize;
use similar::{Algorithm, ChangeTag, TextDiff};
use tempfile::NamedTempFile;

use super::*;
use crate::utils::{output::emit_json_data, pager::Pager};
#[cfg(test)]
use crate::{
    command::{
        load_object, read_worktree_blob_bytes,
        unmerged::{self, UnmergedEntry},
    },
    internal::{config::ConfigKv, head::Head},
    utils::{
        attributes,
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        ignore::{self, IgnorePolicy},
        output::{ColorChoice, OutputConfig, ProgressMode},
        path,
        pathspec::{PathspecError, PathspecSet},
        preview_object, util,
    },
};

#[cfg(test)]
pub(super) fn render_word_diff(
    old: &str,
    new: &str,
    mode: WordDiffMode,
    color: bool,
    regex: Option<&regex::Regex>,
) -> String {
    render_word_diff_with_palette(
        old,
        new,
        mode,
        color,
        &super::options::DiffColorPalette::default(),
        regex,
    )
}

pub(super) fn render_word_diff_with_palette(
    old: &str,
    new: &str,
    mode: WordDiffMode,
    color: bool,
    palette: &super::options::DiffColorPalette,
    regex: Option<&regex::Regex>,
) -> String {
    if let Some(regex) = regex {
        let owned_changes = regex_word_changes(old, new, regex);
        let changes = owned_changes
            .iter()
            .map(|(tag, text)| (*tag, text.as_str()))
            .collect::<Vec<_>>();
        render_word_changes_with_palette(&changes, mode, color, palette)
    } else {
        let old_toks = word_tokens(old);
        let new_toks = word_tokens(new);
        let diff = TextDiff::from_slices(&old_toks, &new_toks);
        let changes = normalize_word_changes(
            diff.iter_all_changes()
                .map(|change| (change.tag(), change.value()))
                .collect(),
        );
        render_word_changes_with_palette(&changes, mode, color, palette)
    }
}

pub(super) fn format_word_diff_meta_line(
    line: &str,
    palette: &super::options::DiffColorPalette,
) -> String {
    if line.starts_with("* Unmerged path ")
        || line.starts_with("Binary files ")
        || palette.meta.is_empty()
    {
        line.to_string()
    } else {
        format!("{}{line}{GIT_COLOR_RESET}", palette.meta)
    }
}

pub(super) fn format_word_diff_frag_line(
    line: &str,
    palette: &super::options::DiffColorPalette,
) -> String {
    let mut out = String::with_capacity(line.len() + 24);
    if let Some((frag_part, func_part)) = split_frag_header(line) {
        if !palette.frag.is_empty() {
            out.push_str(&palette.frag);
            out.push_str(frag_part);
            out.push_str(GIT_COLOR_RESET);
        } else {
            out.push_str(frag_part);
        }
        if let Some(func_text) = func_part.strip_prefix(' ') {
            out.push(' ');
            if !func_text.is_empty() {
                let func_color = if palette.func.is_empty() {
                    GIT_COLOR_RESET
                } else {
                    palette.func.as_str()
                };
                out.push_str(func_color);
                out.push_str(func_text);
                out.push_str(GIT_COLOR_RESET);
            }
        } else if !func_part.is_empty() {
            out.push_str(func_part);
        }
    } else if !palette.frag.is_empty() {
        out.push_str(&palette.frag);
        out.push_str(line);
        out.push_str(GIT_COLOR_RESET);
    } else {
        out.push_str(line);
    }
    out
}

pub(super) fn format_word_diff_context_line(
    content: &str,
    mode: WordDiffMode,
    color: bool,
    palette: &super::options::DiffColorPalette,
) -> String {
    match (mode, color) {
        (WordDiffMode::Porcelain, true) => {
            format!(" {}{content}{GIT_COLOR_RESET}\n~\n", palette.context)
        }
        (WordDiffMode::Porcelain, false) => format!(" {content}\n~\n"),
        (_, true) => format!("{}{content}{GIT_COLOR_RESET}\n", palette.context),
        (_, false) => format!("{content}\n"),
    }
}

pub(super) fn render_word_changes_with_palette(
    changes: &[(ChangeTag, &str)],
    mode: WordDiffMode,
    color: bool,
    palette: &super::options::DiffColorPalette,
) -> String {
    if mode == WordDiffMode::Porcelain {
        return render_word_porcelain_with_palette(changes, color, palette);
    }

    // Decouple delimiter style (`plain` keeps `[-...-]`/`{+...+}` brackets,
    // `color` omits brackets) from ANSI colorization (`color` flag), matching
    // Git's `t4034-diff-words.sh` contract. A newline token closes any open
    // marker/color span and breaks the line.
    let plain_markers = mode == WordDiffMode::Plain;
    let mut out = String::new();
    let mut run: Vec<&str> = Vec::new();
    let mut run_tag = ChangeTag::Equal;
    let flush = |out: &mut String, run: &mut Vec<&str>, tag: ChangeTag| {
        if run.is_empty() {
            return;
        }
        let text = run.concat();
        match tag {
            ChangeTag::Equal => {
                if color && !palette.context.is_empty() {
                    out.push_str(&palette.context);
                    out.push_str(&text);
                    out.push_str(GIT_COLOR_RESET);
                } else {
                    out.push_str(&text);
                }
            }
            ChangeTag::Delete => {
                if color && !palette.old.is_empty() {
                    out.push_str(&palette.old);
                }
                if plain_markers {
                    out.push_str("[-");
                }
                out.push_str(&text);
                if plain_markers {
                    out.push_str("-]");
                }
                if color && !palette.old.is_empty() {
                    out.push_str(GIT_COLOR_RESET);
                }
            }
            ChangeTag::Insert => {
                if color && !palette.new.is_empty() {
                    out.push_str(&palette.new);
                }
                if plain_markers {
                    out.push_str("{+");
                }
                out.push_str(&text);
                if plain_markers {
                    out.push_str("+}");
                }
                if color && !palette.new.is_empty() {
                    out.push_str(GIT_COLOR_RESET);
                }
            }
        }
        run.clear();
    };
    for &(tag, token) in changes {
        if token == "\n" {
            flush(&mut out, &mut run, run_tag);
            out.push('\n');
            continue;
        }
        if tag != run_tag {
            flush(&mut out, &mut run, run_tag);
            run_tag = tag;
        }
        run.push(token);
    }
    flush(&mut out, &mut run, run_tag);
    if !out.ends_with('\n') {
        out.push('\n');
    }
    out
}

pub(super) fn render_word_porcelain_with_palette(
    changes: &[(ChangeTag, &str)],
    color: bool,
    palette: &super::options::DiffColorPalette,
) -> String {
    let mut out = String::new();
    let mut run: Vec<&str> = Vec::new();
    let mut run_tag = ChangeTag::Equal;
    let flush = |out: &mut String, run: &mut Vec<&str>, tag: ChangeTag| {
        if run.is_empty() {
            return;
        }
        let text = run.concat();
        match tag {
            ChangeTag::Equal => {
                out.push(' ');
                if color && !palette.context.is_empty() {
                    out.push_str(&palette.context);
                    out.push_str(&text);
                    out.push_str(GIT_COLOR_RESET);
                } else {
                    out.push_str(&text);
                }
                out.push('\n');
            }
            ChangeTag::Delete => {
                if color && !palette.old.is_empty() {
                    out.push_str(&palette.old);
                    out.push('-');
                    out.push_str(&text);
                    out.push('\n');
                    out.push_str(GIT_COLOR_RESET);
                } else {
                    out.push('-');
                    out.push_str(&text);
                    out.push('\n');
                }
            }
            ChangeTag::Insert => {
                if color && !palette.new.is_empty() {
                    out.push_str(&palette.new);
                    out.push('+');
                    out.push_str(&text);
                    out.push('\n');
                    out.push_str(GIT_COLOR_RESET);
                } else {
                    out.push('+');
                    out.push_str(&text);
                    out.push('\n');
                }
            }
        }
        run.clear();
    };
    for &(tag, token) in changes {
        if token == "\n" {
            flush(&mut out, &mut run, run_tag);
            out.push_str("~\n");
            continue;
        }
        if tag != run_tag {
            flush(&mut out, &mut run, run_tag);
            run_tag = tag;
        }
        run.push(token);
    }
    flush(&mut out, &mut run, run_tag);
    out
}

pub(super) fn should_colorize_output(output: &OutputConfig) -> bool {
    match output.color {
        ColorChoice::Always => true,
        ColorChoice::Never => false,
        ColorChoice::Auto => io::stdout().is_terminal(),
    }
}

pub(super) fn render_diff_check(
    result: &DiffOutput,
    core_whitespace: options::WhitespaceRule,
) -> CliResult<bool> {
    options::validate_whitespace_rule(core_whitespace).map_err(CliError::from)?;
    let mut problems = Vec::new();
    for file in &result.files {
        let rule =
            options::resolve_whitespace_rule_for_path(core_whitespace, Path::new(&file.path));
        options::validate_whitespace_rule(rule).map_err(CliError::from)?;
        let marker_size =
            crate::utils::attributes::conflict_marker_size_for_path(Path::new(&file.path));
        problems.extend(check_whitespace_in_file(
            &file.path,
            &file.raw_diff,
            file.check_trailing_blank_start,
            rule,
            marker_size,
        ));
    }
    if problems.is_empty() {
        return Ok(false);
    }
    println!("{}", problems.join("\n"));
    Ok(true)
}

/// Write diff output bytes to `path` atomically, failing closed with
/// `DiffError::OutputWrite` (`LBR-IO-002`, exit 128) without leaving partial
/// files behind.
pub(crate) fn write_diff_output_file(path: &str, bytes: &[u8]) -> CliResult<()> {
    let target = std::path::Path::new(path);
    if target.is_dir() {
        return Err(CliError::from(DiffError::OutputWrite {
            path: path.to_string(),
            detail: "is a directory".to_string(),
        })
        .with_exit_code(128));
    }
    if let Some(parent) = target.parent()
        && !parent.as_os_str().is_empty()
        && !parent.is_dir()
    {
        return Err(CliError::from(DiffError::OutputWrite {
            path: path.to_string(),
            detail: "parent directory does not exist".to_string(),
        })
        .with_exit_code(128));
    }
    crate::utils::atomic_write::write_atomic(target, bytes, false).map_err(|e| {
        CliError::from(DiffError::OutputWrite {
            path: path.to_string(),
            detail: e.to_string(),
        })
        .with_exit_code(128)
    })
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_diff_output(
    args: &DiffArgs,
    result: &DiffOutput,
    output: &OutputConfig,
    moved_mode: ColorMovedMode,
    core_whitespace: options::WhitespaceRule,
    ws_error_highlight: options::WsErrorHighlight,
    quote_path: bool,
    palette: &options::DiffColorPalette,
) -> CliResult<()> {
    options::validate_whitespace_rule(core_whitespace).map_err(CliError::from)?;
    if !args.no_index {
        for file in &result.files {
            let rule =
                options::resolve_whitespace_rule_for_path(core_whitespace, Path::new(&file.path));
            options::validate_whitespace_rule(rule).map_err(CliError::from)?;
        }
    }
    // `--check` replaces the normal diff output with whitespace-error warnings.
    // Its status is 2 when it finds damage, and `--exit-code` independently
    // contributes 1 when there is any difference at all. Git adds the two, so a
    // damaged change asked with both is 3 and a clean change asked with both is
    // still 1 — returning early here would have thrown that second bit away.
    if args.check {
        let damaged = render_diff_check(result, core_whitespace)?;
        let code =
            i32::from(args.exit_code && result.files_changed > 0) + if damaged { 2 } else { 0 };
        return if code == 0 {
            Ok(())
        } else {
            Err(CliError::silent_exit(code))
        };
    }
    // Plumbing `--quiet` promises an empty stdout, including under `--json`,
    // except when an explicit `--format` header was requested on `diff-tree`
    // (human output prints that header before exiting 1).
    if args.plumbing_quiet {
        if !output.is_json()
            && args.plumbing_header_on_quiet
            && result.files_changed > 0
            && let Some(header) = &args.plumbing_commit_id
        {
            let text = format!("{header}\n");
            if let Some(path) = &args.output {
                write_diff_output_file(path, text.as_bytes())?;
            } else {
                let mut pager = Pager::with_config(output)?;
                pager.write_str(&text)?;
                pager.finish()?;
            }
        }
        return if args.exit_code && result.files_changed > 0 {
            Err(CliError::silent_exit(1))
        } else {
            Ok(())
        };
    }
    if output.is_json() {
        emit_json_data("diff", result, output)?;
        // `--exit-code` applies regardless of output format: emit the JSON, then
        // signal differences via the process status.
        return diff_exit_result(args, result);
    }

    if output.quiet && args.output.is_none() {
        return if result.files_changed > 0 {
            Err(CliError::silent_exit(1))
        } else {
            Ok(())
        };
    }

    // --output writes are an explicit side-effect and must be honored even
    // when --quiet is set (quiet only suppresses stdout, not file writes).
    // `-z` NUL-terminates each record; `--name-status` then separates the
    // status and path with a NUL instead of a tab.
    let raw_with_patch = (args.raw && (args.plumbing_raw_with_patch || args.patch))
        || (args.patch_with_raw && !args.no_patch);
    let stat_with_patch = (stat_output_requested(args)
        && (args.plumbing_stat_with_patch || args.patch))
        || (args.patch_with_stat && !args.no_patch);
    let rendered = if args.raw && !raw_with_patch {
        format_diff_raw_with_options(
            result,
            args.null,
            args.plumbing_raw,
            quote_path,
            args.combined_all_paths,
        )
    } else if args.name_only {
        join_diff_records(
            result.files.iter().map(|file| {
                if args.null {
                    file.path.clone()
                } else {
                    quote_c_style_path(&file.path, quote_path)
                }
            }),
            args.null,
        )
    } else if args.name_status {
        let field_sep = if args.null { '\0' } else { '\t' };
        join_diff_records(
            result.files.iter().map(|file| {
                if file.status == "renamed" || file.status == "copied" {
                    let letter = if file.status == "copied" { 'C' } else { 'R' };
                    let from = file.rename_from.as_deref().unwrap_or("");
                    let (old_disp, new_disp) = if args.null {
                        (from.to_string(), file.path.clone())
                    } else {
                        (
                            quote_c_style_path(from, quote_path),
                            quote_c_style_path(&file.path, quote_path),
                        )
                    };
                    // `R<score>` / `C<score>` then old + new paths (Git pads score to 3 digits).
                    format!(
                        "{letter}{:03}{sep}{old_disp}{sep}{new_disp}",
                        file.similarity.unwrap_or(0),
                        sep = field_sep,
                    )
                } else {
                    let path_disp = if args.null {
                        file.path.clone()
                    } else {
                        quote_c_style_path(&file.path, quote_path)
                    };
                    format!("{}{}{}", diff_status_code(file), field_sep, path_disp)
                }
            }),
            args.null,
        )
    } else if args.numstat {
        let mut out = format_numstat_output_with_quote(result, args.null, quote_path);
        if !args.null {
            if stat_output_requested(args) && !stat_with_patch {
                let stat = format_diff_stat_output_with_options(
                    result,
                    DiffStatOptions {
                        compact: args.compact_summary,
                        stat_count: args.stat_count,
                        stat_name_width: args.stat_name_width,
                        quote_path,
                    },
                );
                if !stat.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&stat);
                }
            }
            if args.shortstat {
                let short = format_diff_shortstat_output(result);
                if !short.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&short);
                }
            }
            if let Some(param) = &args.dirstat {
                let dirstat = format_diff_dirstat(result, param)?;
                if !dirstat.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&dirstat);
                }
            }
            if args.summary {
                let summary = format_diff_summary_with_quote(result, quote_path);
                if !summary.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&summary);
                }
            }
        }
        out
    } else if stat_output_requested(args) && !stat_with_patch {
        let mut out = format_diff_stat_output_with_options(
            result,
            DiffStatOptions {
                compact: args.compact_summary,
                stat_count: args.stat_count,
                stat_name_width: args.stat_name_width,
                quote_path,
            },
        );
        if args.shortstat {
            let short = format_diff_shortstat_output(result);
            if !short.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&short);
            }
        }
        if let Some(param) = &args.dirstat {
            let dirstat = format_diff_dirstat(result, param)?;
            if !dirstat.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&dirstat);
            }
        }
        if args.summary {
            let summary = format_diff_summary_with_quote(result, quote_path);
            if !summary.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&summary);
            }
        }
        out
    } else if args.shortstat {
        let mut out = format_diff_shortstat_output(result);
        if let Some(param) = &args.dirstat {
            let dirstat = format_diff_dirstat(result, param)?;
            if !dirstat.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&dirstat);
            }
        }
        if args.summary {
            let summary = format_diff_summary_with_quote(result, quote_path);
            if !summary.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&summary);
            }
        }
        out
    } else if args.summary {
        let mut out = String::new();
        if let Some(param) = &args.dirstat {
            let dirstat = format_diff_dirstat(result, param)?;
            if !dirstat.is_empty() {
                out.push_str(&dirstat);
            }
        }
        let summary = format_diff_summary_with_quote(result, quote_path);
        if !summary.is_empty() {
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(&summary);
        }
        out
    } else if let Some(param) = &args.dirstat {
        format_diff_dirstat(result, param)?
    } else if args.no_patch {
        // `-s` / `--no-patch`: suppress the patch body (used for status-only
        // checks, typically with `--exit-code`).
        String::new()
    } else if result.external_diff_applied || result.binary_patch {
        // External-driver and `--binary` output is emitted verbatim — exact
        // concatenation, no trailing-newline normalization (a `GIT binary patch`
        // ends with a blank line that Git's parser requires), no coloring.
        result
            .files
            .iter()
            .map(|file| file.raw_diff.as_str())
            .collect()
    } else {
        let unified = format_unified_diff(result);
        if word_diff_active(args) {
            unified
        } else {
            let indicators = super::parse_output_indicators(
                args.output_indicator_new.as_deref(),
                args.output_indicator_old.as_deref(),
                args.output_indicator_context.as_deref(),
            )?;
            apply_output_indicators(&unified, indicators)
        }
    };

    // Git's `diff -p --raw` / `--patch-with-raw` prints the raw records, a blank
    // line, then the patch; `--patch-with-stat` prints the diffstat, a blank
    // line, then the patch. Plumbing wrappers request the same combinations
    // through the shared renderer.
    let rendered = if raw_with_patch {
        let raw = format_diff_raw_with_quote(result, args.null, args.plumbing_raw, quote_path);
        if raw.is_empty() {
            rendered
        } else if rendered.is_empty() {
            // Git's `diff-files --patch-with-raw` / `-p --raw` keeps the separator
            // blank line after non-empty raw records even when the patch body is
            // empty (e.g., stat-dirty worktree entries; P-DFF-09).
            if args.plumbing_raw_with_patch {
                format!("{raw}\n")
            } else {
                raw
            }
        } else {
            format!("{raw}\n\n{rendered}")
        }
    } else if stat_with_patch {
        let stat = format_diff_stat_output_with_options(
            result,
            DiffStatOptions {
                compact: args.compact_summary,
                stat_count: args.stat_count,
                stat_name_width: args.stat_name_width,
                quote_path,
            },
        );
        if stat.is_empty() {
            rendered
        } else if rendered.is_empty() {
            stat
        } else {
            format!("{stat}\n\n{rendered}")
        }
    } else {
        rendered
    };

    // `-z` records carry their own NUL terminators, and external-driver output is
    // emitted byte-for-byte, so neither gets an appended trailing newline.
    let z_records = args.null && (args.name_only || args.name_status || args.numstat || args.raw);
    // The verbatim (no trailing-newline) write path applies only when the PATCH
    // body is actually rendered — `--binary --stat`/`--numstat` still get the
    // normal trailing newline even though `binary_patch` is set.
    let verbatim_patch =
        result.external_diff_applied || (result.binary_patch && patch_body_is_shown(args));
    let prepend_plumbing_header = |body: String| -> String {
        if result.files_changed == 0 {
            return body;
        }
        let Some(header) = &args.plumbing_commit_id else {
            return body;
        };
        if z_records {
            if body.is_empty() {
                format!("{header}\0")
            } else {
                format!("{header}\0{body}")
            }
        } else if body.is_empty() {
            header.clone()
        } else if args.plumbing_header_blank_line {
            format!("{header}\n\n{body}")
        } else {
            format!("{header}\n{body}")
        }
    };

    let line_prefix = args.line_prefix.as_deref().unwrap_or("");
    let apply_prefix_if_needed = |text: String| -> String {
        if line_prefix.is_empty() || z_records || result.external_diff_applied {
            text
        } else {
            apply_line_prefix(&text, line_prefix)
        }
    };

    if let Some(path) = &args.output {
        let combined = apply_prefix_if_needed(prepend_plumbing_header(rendered));
        let file_text = if combined.is_empty() || z_records || verbatim_patch {
            combined
        } else {
            format!("{combined}\n")
        };
        write_diff_output_file(path, file_text.as_bytes())?;
        if output.quiet && result.files_changed > 0 {
            return Err(CliError::silent_exit(1));
        }
        return diff_exit_result(args, result);
    }

    if output.quiet {
        if result.files_changed > 0 {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let skip_color = args.name_only
        || args.name_status
        || args.numstat
        || stat_output_requested(args)
        || args.shortstat
        || args.summary
        || args.dirstat.is_some()
        || args.raw
        || args.patch_with_raw
        || args.patch_with_stat
        || word_diff_active(args)
        || result.external_diff_applied
        || result.binary_patch;
    let body = if rendered.is_empty() || skip_color {
        rendered
    } else {
        // Honor `--color`: `always` forces color even when piped (the global
        // `colored` override is already set), `never` disables it, `auto` follows
        // the terminal.
        let should_colorize = should_colorize_output(output);
        if should_colorize {
            let moved_ws =
                crate::command::diff::options::parse_color_moved_ws(&args.color_moved_ws)
                    .map_err(CliError::from)?;
            let indicators = super::parse_output_indicators(
                args.output_indicator_new.as_deref(),
                args.output_indicator_old.as_deref(),
                args.output_indicator_context.as_deref(),
            )?;
            colorize_diff_output(
                result,
                moved_mode,
                moved_ws,
                core_whitespace,
                ws_error_highlight,
                palette,
                indicators,
            )?
        } else {
            rendered
        }
    };
    let final_rendered = apply_prefix_if_needed(prepend_plumbing_header(body));
    if final_rendered.is_empty() {
        return diff_exit_result(args, result);
    }
    let mut pager = Pager::with_config(output)?;
    if z_records || verbatim_patch {
        pager.write_str(&final_rendered)?;
    } else {
        pager.write_str(&format!("{final_rendered}\n"))?;
    }
    pager.finish()?;
    diff_exit_result(args, result)
}

/// Render `--dirstat`: a per-directory distribution of changes. Parameters are
/// `changes` (default; byte damage), `lines`, `files`, `noncumulative` (default),
/// `cumulative`, and a percentage cut-off (default 3%). The shared formatter in
/// `utils::diff_format` owns the Git-compatible thresholds and gathering so
/// `show`/`log` render the same output.
pub(crate) fn format_diff_dirstat(result: &DiffOutput, param: &str) -> CliResult<String> {
    let entries: Vec<(crate::utils::diff_format::DirstatEntry<'_>, bool)> = result
        .files
        .iter()
        .filter(|file| !file.is_unmerged())
        .map(|file| {
            (
                crate::utils::diff_format::DirstatEntry {
                    name: file.path.as_str(),
                    insertions: file.insertions,
                    deletions: file.deletions,
                    raw_diff: file.raw_diff.as_str(),
                    binary: file.binary,
                },
                file_has_identical_valid_oids(file),
            )
        })
        .collect();
    crate::utils::diff_format::format_dirstat_with_unchanged(&entries, param).map_err(|message| {
        CliError::command_usage(format!("invalid --dirstat parameter: {message}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

/// Git C-style path quoting (`quote.c:quote_c_style_counted`, `core.quotePath`).
/// Control bytes (`< 0x20`, `0x7f`), `"`, and `\` are always escaped (wrapping
/// the whole path in `"..."`). Bytes `>= 0x80` are octal-escaped when
/// `quote_path` is `true` (Git's default) and preserved as UTF-8 when `false`.
pub(crate) fn quote_c_style_path(path: &str, quote_path: bool) -> String {
    let bytes = path.as_bytes();
    let needs_quote =
        |b: u8| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || (quote_path && b >= 0x80);
    if !bytes.iter().copied().any(needs_quote) {
        return path.to_string();
    }
    let mut out = Vec::with_capacity(bytes.len() + 8);
    out.push(b'"');
    for &b in bytes {
        match b {
            0x07 => out.extend_from_slice(b"\\a"),
            0x08 => out.extend_from_slice(b"\\b"),
            b'\t' => out.extend_from_slice(b"\\t"),
            b'\n' => out.extend_from_slice(b"\\n"),
            0x0b => out.extend_from_slice(b"\\v"),
            0x0c => out.extend_from_slice(b"\\f"),
            b'\r' => out.extend_from_slice(b"\\r"),
            b'"' => out.extend_from_slice(b"\\\""),
            b'\\' => out.extend_from_slice(b"\\\\"),
            _ if b < 0x20 || b == 0x7f || (quote_path && b >= 0x80) => {
                out.extend_from_slice(format!("\\{b:03o}").as_bytes());
            }
            _ => out.push(b),
        }
    }
    out.push(b'"');
    String::from_utf8(out).unwrap_or_else(|_| path.to_string())
}

/// Quote a prefixed patch path (e.g. `a/<path>` -> `"a/foo\tbar"`), matching
/// Git's `quote_two_c_style`.
pub(crate) fn quote_c_style_prefixed_path(prefix: &str, path: &str, quote_path: bool) -> String {
    let mut combined = String::with_capacity(prefix.len() + path.len());
    combined.push_str(prefix);
    combined.push_str(path);
    quote_c_style_path(&combined, quote_path)
}

/// Format a rename/copy path pair with Git's `pprint_rename` quoting rule:
/// when either side requires C-style quoting, emit `<old> => <new>` without
/// `{prefix}{old_mid => new_mid}{suffix}` factoring.
pub(crate) fn rename_display_with_quote(old: &str, new: &str, quote_path: bool) -> String {
    let quoted_old = quote_c_style_path(old, quote_path);
    let quoted_new = quote_c_style_path(new, quote_path);
    if quoted_old != old || quoted_new != new {
        return format!("{quoted_old} => {quoted_new}");
    }
    rename_display(old, new)
}

pub(crate) fn format_diff_summary(result: &DiffOutput) -> String {
    format_diff_summary_with_quote(result, true)
}

pub(crate) fn format_diff_summary_with_quote(result: &DiffOutput, quote_path: bool) -> String {
    result
        .files
        .iter()
        .filter_map(|file| summary_line_with_quote(file, quote_path))
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn summary_line_with_quote(file: &DiffFileStat, quote_path: bool) -> Option<String> {
    let quoted_path = || quote_c_style_path(&file.path, quote_path);
    if file.status == "renamed" || file.status == "copied" {
        let verb = if file.status == "copied" {
            "copy"
        } else {
            "rename"
        };
        let mut summary = format!(
            " {verb} {} ({}%)",
            rename_display_with_quote(
                file.rename_from.as_deref().unwrap_or(""),
                &file.path,
                quote_path,
            ),
            file.similarity.unwrap_or(0),
        );
        if let (Some(old), Some(new)) = (file.old_mode, file.new_mode)
            && old != new
        {
            summary.push_str(&format!(
                "\n mode change {old:06o} => {new:06o} {}",
                quoted_path()
            ));
        }
        return Some(summary);
    }
    if let Some(pct) = file.rewrite_dissimilarity {
        let mut summary = format!(" rewrite {} ({pct}%)", quoted_path());
        if let (Some(old), Some(new)) = (file.old_mode, file.new_mode)
            && old != new
        {
            summary.push_str(&format!(
                "\n mode change {old:06o} => {new:06o} {}",
                quoted_path()
            ));
        }
        return Some(summary);
    }
    if let (None, Some(new)) = (file.old_mode, file.new_mode) {
        return Some(format!(" create mode {new:06o} {}", quoted_path()));
    }
    if let (Some(old), None) = (file.old_mode, file.new_mode) {
        return Some(format!(" delete mode {old:06o} {}", quoted_path()));
    }
    if let (Some(old), Some(new)) = (file.old_mode, file.new_mode)
        && old != new
    {
        return Some(format!(
            " mode change {old:06o} => {new:06o} {}",
            quoted_path()
        ));
    }
    let find = |prefix: &str| {
        file.raw_diff
            .lines()
            .find_map(|l| l.strip_prefix(prefix))
            .map(str::trim)
    };
    if let Some(mode) = find("new file mode ") {
        return Some(format!(" create mode {} {}", mode, quoted_path()));
    }
    if let Some(mode) = find("deleted file mode ") {
        return Some(format!(" delete mode {} {}", mode, quoted_path()));
    }
    None
}

pub(crate) fn diff_status_code(file: &DiffFileStat) -> char {
    if file.is_unmerged() {
        return 'U';
    }
    if file.status == "renamed" {
        return 'R';
    }
    if file.status == "copied" {
        return 'C';
    }
    if file.status == "added" {
        return 'A';
    }
    if file.status == "deleted" {
        return 'D';
    }
    if let (Some(old), Some(new)) = (file.old_mode, file.new_mode)
        && old & 0o170000 != new & 0o170000
    {
        return 'T';
    }
    'M'
}

pub(crate) fn format_diff_raw(result: &DiffOutput, null: bool, full_ids: bool) -> String {
    format_diff_raw_with_quote(result, null, full_ids, true)
}

pub(crate) fn format_diff_raw_with_quote(
    result: &DiffOutput,
    null: bool,
    full_ids: bool,
    quote_path: bool,
) -> String {
    format_diff_raw_with_options(result, null, full_ids, quote_path, false)
}

pub(crate) fn format_diff_raw_with_options(
    result: &DiffOutput,
    null: bool,
    full_ids: bool,
    quote_path: bool,
    combined_all_paths: bool,
) -> String {
    let mut output = String::new();
    for file in &result.files {
        if let Some(parents) = &file.combined_parents {
            let colons = ":".repeat(parents.len());
            let mut modes = String::new();
            for parent in parents {
                let _ = write!(modes, "{} ", raw_mode(parent.mode));
            }
            modes.push_str(&raw_mode(file.new_mode));

            let mut oids = String::new();
            for parent in parents {
                let _ = write!(oids, "{} ", raw_id(parent.id, full_ids));
            }
            oids.push_str(&raw_id(file.new_id, full_ids));

            let statuses: String = parents.iter().map(|parent| parent.status).collect();
            let metadata = format!("{colons}{modes} {oids} {statuses}");
            if null {
                output.push_str(&metadata);
                output.push('\0');
                if combined_all_paths {
                    for parent in parents {
                        output.push_str(parent.old_path.as_deref().unwrap_or(&file.path));
                        output.push('\0');
                    }
                }
                output.push_str(&file.path);
                output.push('\0');
            } else {
                output.push_str(&metadata);
                if combined_all_paths {
                    for parent in parents {
                        output.push('\t');
                        output.push_str(&quote_c_style_path(
                            parent.old_path.as_deref().unwrap_or(&file.path),
                            quote_path,
                        ));
                    }
                }
                let _ = writeln!(output, "\t{}", quote_c_style_path(&file.path, quote_path));
            }
            continue;
        }
        let status = diff_status_code(file);
        let status_field = if status == 'R' || status == 'C' {
            format!("{status}{:03}", file.similarity.unwrap_or(0))
        } else if status == 'M'
            && let Some(pct) = file.rewrite_dissimilarity
        {
            format!("M{pct:03}")
        } else {
            status.to_string()
        };
        // An intent-to-add entry has no old side; Git prints the null id in
        // its abbreviated form there, and Libra keeps that historical display
        // while full-width zero ids stay in place for ordinary records.
        let (old_ident, new_ident) =
            if file.old_mode.is_none() && file.new_mode.is_some() && file.new_id.is_none() {
                ("0000000".to_string(), "0000000".to_string())
            } else {
                (raw_id(file.old_id, full_ids), raw_id(file.new_id, full_ids))
            };
        let metadata = format!(
            ":{} {} {} {} {status_field}",
            raw_mode(file.old_mode),
            raw_mode(file.new_mode),
            old_ident,
            new_ident,
        );
        if null {
            output.push_str(&metadata);
            output.push('\0');
            if status == 'R' || status == 'C' {
                output.push_str(file.rename_from.as_deref().unwrap_or(""));
                output.push('\0');
            }
            output.push_str(&file.path);
            output.push('\0');
        } else if status == 'R' || status == 'C' {
            let _ = writeln!(
                output,
                "{metadata}\t{}\t{}",
                quote_c_style_path(file.rename_from.as_deref().unwrap_or(""), quote_path),
                quote_c_style_path(&file.path, quote_path)
            );
        } else {
            let _ = writeln!(
                output,
                "{metadata}\t{}",
                quote_c_style_path(&file.path, quote_path)
            );
        }
    }
    if !null {
        output.pop();
    }
    output
}

pub(super) fn rename_display(old: &str, new: &str) -> String {
    let oa = old.as_bytes();
    let nb = new.as_bytes();
    let mut pfx = 0;
    let mut i = 0;
    while i < oa.len() && i < nb.len() && oa[i] == nb[i] {
        if oa[i] == b'/' {
            pfx = i + 1;
        }
        i += 1;
    }
    // Like Git's `pprint_rename`, allow the common suffix's leading `/` to
    // share the same `/` that terminates the common prefix (`d/e` -> `d/f/e`
    // formats as `d/{ => f}/e`, and `d/f/e` -> `d/f/f/e` as `d/f/{ => f}/e`).
    let min_i = pfx.saturating_sub(1);
    let mut sfx = 0;
    let (mut oi, mut ni) = (oa.len(), nb.len());
    while oi > min_i && ni > min_i && oa[oi - 1] == nb[ni - 1] {
        oi -= 1;
        ni -= 1;
        if oa[oi] == b'/' {
            sfx = oa.len() - oi;
        }
    }
    if pfx == 0 && sfx == 0 {
        format!("{old} => {new}")
    } else {
        let old_end = oa.len() - sfx;
        let new_end = nb.len() - sfx;
        let old_mid = if pfx <= old_end {
            &old[pfx..old_end]
        } else {
            ""
        };
        let new_mid = if pfx <= new_end {
            &new[pfx..new_end]
        } else {
            ""
        };
        format!(
            "{}{{{old_mid} => {new_mid}}}{}",
            &old[..pfx],
            &old[old_end..],
        )
    }
}

/// A plumbing stat-invalid entry with unchanged content has no patch to show.
///
/// `--raw` and `--name-status` still report it (`M` with an all-zero worktree
/// id, Git's pessimistic plumbing contract), but Git emits **no** `-p` body for
/// it because the two sides are byte-identical. `read-tree` makes every entry
/// stat-invalid, so without this filter `diff-index -p` would print a bogus
/// `--- /dev/null` header for an empty tracked file (issues/479 DF-01, TC-0044).
pub(super) fn patch_has_no_content_change(file: &DiffFileStat) -> bool {
    if file.status != "modified" {
        return false;
    }
    let (Some(old), Some(new)) = (file.old_mode, file.new_mode) else {
        return false;
    };
    if old != new || file.binary.is_some() || file.is_unmerged() {
        return false;
    }
    if file.raw_diff.contains("Binary files ") || file.raw_diff.contains("GIT binary patch") {
        return false;
    }
    if file.raw_diff.contains("\n@@ ") {
        return false;
    }
    // Only the plumbing stat-only shape qualifies: the engine renders the
    // unhashed worktree side as an all-zero object id (`index <old>..<zeros>`).
    // A header-only patch WITHOUT that marker (a `<LargeFile>` marker, a
    // stripped whitespace-only body, a gitlink change) is real output and must
    // keep flowing.
    let Some(index_line) = file
        .raw_diff
        .lines()
        .find(|line| line.starts_with("index "))
    else {
        return false;
    };
    let ids = index_line.trim_start_matches("index ");
    let Some((_, new_id)) = ids.split_once("..") else {
        return false;
    };
    let new_id = new_id.split_whitespace().next().unwrap_or_default();
    !new_id.is_empty() && new_id.chars().all(|c| c == '0')
}

/// When a plumbing stat-only diff sees a mode-only worktree change (same blob
/// content, different mode), the raw diff carries an identical-oid `index h..h`
/// plus empty `---`/`+++` headers with no hunks. Trim those empty body headers
/// so the rendered patch matches `append_mode_only_changes` and `git diff-files`.
fn normalize_mode_only_patch(file: &DiffFileStat) -> &str {
    let trimmed = file.raw_diff.trim_end_matches('\n');
    if !file.hunks.is_empty()
        || file.binary.is_some()
        || trimmed.contains("\n@@ ")
        || trimmed.contains("Binary files ")
        || trimmed.contains("GIT binary patch")
        || trimmed.contains("\nrename from ")
        || trimmed.contains("\ncopy from ")
        || !trimmed.contains("\nold mode ")
        || !trimmed.contains("\nnew mode ")
    {
        return trimmed;
    }
    let Some(idx_pos) = trimmed.find("\nindex ") else {
        return trimmed;
    };
    let rest = &trimmed[idx_pos + 1..];
    let index_line = rest.lines().next().unwrap_or_default();
    let ids = index_line.trim_start_matches("index ");
    let Some((old_id, new_part)) = ids.split_once("..") else {
        return trimmed;
    };
    let new_id = new_part.split_whitespace().next().unwrap_or_default();
    if !old_id.is_empty() && old_id == new_id {
        &trimmed[..idx_pos]
    } else {
        trimmed
    }
}

pub(crate) fn format_unified_diff(result: &DiffOutput) -> String {
    result
        .files
        .iter()
        .filter(|file| !patch_has_no_content_change(file))
        .map(normalize_mode_only_patch)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Replace hunk-body `+`/`-`/` ` line indicators with custom characters from
/// `--output-indicator-{new,old,context}`, preserving all file headers
/// (`diff --git`, `index`, `---`, `+++`, `@@`) and combined-diff hunks.
pub(crate) fn apply_output_indicators(patch: &str, indicators: super::OutputIndicators) -> String {
    if indicators.is_default() || patch.is_empty() {
        return patch.to_string();
    }
    let mut out = String::with_capacity(patch.len());
    let mut in_hunk = false;
    let mut is_combined = false;
    for line in patch.split_inclusive('\n') {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            is_combined = false;
            out.push_str(line);
        } else if line.starts_with("diff --cc ") {
            in_hunk = false;
            is_combined = true;
            out.push_str(line);
        } else if line.starts_with("@@") {
            in_hunk = true;
            if line.starts_with("@@@") {
                is_combined = true;
            }
            out.push_str(line);
        } else if in_hunk && !is_combined {
            if let Some(rest) = line.strip_prefix('+') {
                out.push(indicators.new);
                out.push_str(rest);
            } else if let Some(rest) = line.strip_prefix('-') {
                out.push(indicators.old);
                out.push_str(rest);
            } else if let Some(rest) = line.strip_prefix(' ') {
                out.push(indicators.context);
                out.push_str(rest);
            } else {
                out.push_str(line);
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Prepend `prefix` to every line of `text` (`--line-prefix=<PREFIX>`).
pub(crate) fn apply_line_prefix(text: &str, prefix: &str) -> String {
    if prefix.is_empty() || text.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + prefix.len() * 16);
    for line in text.split_inclusive('\n') {
        out.push_str(prefix);
        out.push_str(line);
    }
    out
}

fn split_frag_header(raw: &str) -> Option<(&str, &str)> {
    let at_count = raw.bytes().take_while(|&b| b == b'@').count();
    if at_count < 2 {
        return None;
    }
    let closing = "@".repeat(at_count);
    let rest = &raw[at_count..];
    let pos = rest.find(&closing)?;
    let end = at_count + pos + at_count;
    Some(raw.split_at(end))
}

#[cfg(test)]
pub(crate) fn maybe_colorize_diff(
    diff_text: &str,
    should_colorize: bool,
    color_moved: bool,
    moved_ws: super::options::ColorMovedWs,
) -> String {
    if should_colorize {
        colorize_diff(diff_text, color_moved, moved_ws)
    } else {
        diff_text.to_string()
    }
}

/// Colorize a rendered unified diff patch using the shared `diff` color-moved
/// engine (`compute_move_tags`) and resolved `DiffColorPalette`, matching
/// `libra diff --color=always --color-moved[=<mode>]` across `log` and `show`.
#[allow(dead_code)]
pub(crate) fn maybe_colorize_diff_with_mode(
    diff_text: &str,
    should_colorize: bool,
    moved_mode: ColorMovedMode,
    moved_ws: super::options::ColorMovedWs,
    palette: &options::DiffColorPalette,
) -> String {
    maybe_colorize_diff_with_mode_and_indicators(
        diff_text,
        should_colorize,
        moved_mode,
        moved_ws,
        palette,
        super::OutputIndicators::default(),
    )
}

/// Colorize a rendered unified or `--cc` combined diff patch using the shared
/// `diff` color-moved engine (`compute_move_tags`), `DiffColorPalette`, and
/// custom `--output-indicator-*` characters.
pub(crate) fn maybe_colorize_diff_with_mode_and_indicators(
    diff_text: &str,
    should_colorize: bool,
    moved_mode: ColorMovedMode,
    moved_ws: super::options::ColorMovedWs,
    palette: &options::DiffColorPalette,
    indicators: super::OutputIndicators,
) -> String {
    if !should_colorize {
        return apply_output_indicators(diff_text, indicators);
    }
    let mut flat: Vec<FlatDiffLine<'_>> = Vec::new();
    let mut file_idx = 0usize;
    let mut seen_file = false;
    let mut in_hunk = false;
    let mut combined_cols = 0usize;
    let mut old_lineno = 0usize;
    let mut new_lineno = 0usize;
    for raw in diff_text.lines() {
        if raw.starts_with("diff --git") || raw.starts_with("diff --cc") {
            if seen_file {
                file_idx += 1;
            }
            seen_file = true;
            in_hunk = false;
            combined_cols = if raw.starts_with("diff --cc") { 2 } else { 0 };
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind: DiffLineKind::MetaHeader,
                old_lineno: 0,
                new_lineno: 0,
            });
        } else if raw.starts_with("@@") {
            in_hunk = true;
            let at_count = raw.bytes().take_while(|&b| b == b'@').count();
            if at_count >= 3 {
                combined_cols = at_count - 1;
            }
            if let Some((os, ns)) = parse_hunk_start_lines(raw) {
                old_lineno = os;
                new_lineno = ns;
            }
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind: DiffLineKind::FragHeader,
                old_lineno,
                new_lineno,
            });
        } else if !in_hunk {
            let kind = if raw.starts_with("* Unmerged path ") {
                DiffLineKind::Other
            } else {
                DiffLineKind::MetaHeader
            };
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind,
                old_lineno: 0,
                new_lineno: 0,
            });
        } else if combined_cols >= 2 {
            let prefix_len = combined_cols.min(raw.len());
            let prefix = &raw[..prefix_len];
            let kind = if raw.starts_with('\\') {
                DiffLineKind::Other
            } else if prefix.contains('-') {
                DiffLineKind::CombinedOld
            } else if prefix.contains('+') {
                DiffLineKind::CombinedNew
            } else {
                DiffLineKind::CombinedContext
            };
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind,
                old_lineno,
                new_lineno,
            });
        } else if raw.starts_with('-') {
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind: DiffLineKind::Old,
                old_lineno,
                new_lineno,
            });
            old_lineno += 1;
        } else if raw.starts_with('+') {
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind: DiffLineKind::New,
                old_lineno,
                new_lineno,
            });
            new_lineno += 1;
        } else if raw.starts_with(' ') {
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind: DiffLineKind::Context,
                old_lineno,
                new_lineno,
            });
            old_lineno += 1;
            new_lineno += 1;
        } else {
            flat.push(FlatDiffLine {
                file_idx,
                raw,
                kind: DiffLineKind::Other,
                old_lineno,
                new_lineno,
            });
        }
    }
    let move_tags = compute_move_tags(&flat, moved_mode, moved_ws);
    let rule = options::WhitespaceRule::default();
    let mut output = String::with_capacity(diff_text.len() + 512);
    for (idx, line) in flat.iter().enumerate() {
        match line.kind {
            DiffLineKind::MetaHeader => {
                if !palette.meta.is_empty() {
                    output.push_str(&palette.meta);
                    output.push_str(line.raw);
                    output.push_str(GIT_COLOR_RESET);
                } else {
                    output.push_str(line.raw);
                }
            }
            DiffLineKind::FragHeader => {
                if let Some((frag_part, func_part)) = split_frag_header(line.raw) {
                    if !palette.frag.is_empty() {
                        output.push_str(&palette.frag);
                        output.push_str(frag_part);
                        output.push_str(GIT_COLOR_RESET);
                    } else {
                        output.push_str(frag_part);
                    }
                    if let Some(func_text) = func_part.strip_prefix(' ') {
                        output.push(' ');
                        if !func_text.is_empty() {
                            let func_color = if palette.func.is_empty() {
                                GIT_COLOR_RESET
                            } else {
                                palette.func.as_str()
                            };
                            output.push_str(func_color);
                            output.push_str(func_text);
                            output.push_str(GIT_COLOR_RESET);
                        }
                    } else if !func_part.is_empty() {
                        output.push_str(func_part);
                    }
                } else if !palette.frag.is_empty() {
                    output.push_str(&palette.frag);
                    output.push_str(line.raw);
                    output.push_str(GIT_COLOR_RESET);
                } else {
                    output.push_str(line.raw);
                }
            }
            DiffLineKind::Old => {
                let body = line.raw.strip_prefix('-').unwrap_or("");
                let color = match move_tags[idx] {
                    MoveTag::OldMoved => palette.old_moved.as_str(),
                    MoveTag::OldMovedAlt => palette.old_moved_alt.as_str(),
                    MoveTag::OldMovedDimmed => palette.old_moved_dimmed.as_str(),
                    MoveTag::OldMovedAltDimmed => palette.old_moved_alt_dimmed.as_str(),
                    _ => palette.old.as_str(),
                };
                emit_colored_hunk_line(
                    &mut output,
                    indicators.old,
                    body,
                    color,
                    &palette.whitespace,
                    rule,
                    false,
                    false,
                );
            }
            DiffLineKind::New => {
                let body = line.raw.strip_prefix('+').unwrap_or("");
                let color = match move_tags[idx] {
                    MoveTag::NewMoved => palette.new_moved.as_str(),
                    MoveTag::NewMovedAlt => palette.new_moved_alt.as_str(),
                    MoveTag::NewMovedDimmed => palette.new_moved_dimmed.as_str(),
                    MoveTag::NewMovedAltDimmed => palette.new_moved_alt_dimmed.as_str(),
                    _ => palette.new.as_str(),
                };
                emit_colored_hunk_line(
                    &mut output,
                    indicators.new,
                    body,
                    color,
                    &palette.whitespace,
                    rule,
                    true,
                    false,
                );
            }
            DiffLineKind::Context => {
                let body = line.raw.strip_prefix(' ').unwrap_or("");
                emit_colored_hunk_line(
                    &mut output,
                    indicators.context,
                    body,
                    &palette.context,
                    &palette.whitespace,
                    rule,
                    false,
                    false,
                );
            }
            DiffLineKind::CombinedOld => {
                output.push_str(&palette.old);
                output.push_str(line.raw);
                output.push_str(GIT_COLOR_RESET);
            }
            DiffLineKind::CombinedNew => {
                output.push_str(&palette.new);
                output.push_str(line.raw);
                output.push_str(GIT_COLOR_RESET);
            }
            DiffLineKind::CombinedContext => {
                output.push_str(&palette.context);
                output.push_str(line.raw);
                output.push_str(GIT_COLOR_RESET);
            }
            DiffLineKind::Other => {
                if line.raw.starts_with('\\') {
                    output.push_str(&palette.context);
                    output.push_str(line.raw);
                    output.push_str(GIT_COLOR_RESET);
                } else {
                    output.push_str(line.raw);
                }
            }
        }
        output.push('\n');
    }
    output
}

/// Colorize a structured [`DiffOutput`] using repository whitespace/color
/// config and the shared `diff` moved-line engine (`show` parity with `diff`).
pub(crate) async fn colorize_diff_output_with_repo_config(
    result: &DiffOutput,
    moved_mode: ColorMovedMode,
    moved_ws: super::options::ColorMovedWs,
) -> CliResult<String> {
    let core_whitespace = options::configured_core_whitespace()
        .await
        .map_err(CliError::from)?;
    let palette = options::load_diff_color_palette().await;
    colorize_diff_output(
        result,
        moved_mode,
        moved_ws,
        core_whitespace,
        options::WsErrorHighlight::default(),
        &palette,
        super::OutputIndicators::default(),
    )
}

#[derive(Clone, Copy, Debug)]
pub(super) struct DiffStatOptions {
    pub(super) compact: bool,
    pub(super) stat_count: Option<usize>,
    pub(super) stat_name_width: Option<usize>,
    pub(super) quote_path: bool,
}

impl Default for DiffStatOptions {
    fn default() -> Self {
        Self {
            compact: false,
            stat_count: None,
            stat_name_width: None,
            quote_path: true,
        }
    }
}

/// Format the trailing `--stat` / `--shortstat` summary line matching Git's
/// `print_stat_summary_inserts_deletes` (`diff.c`):
/// - `0` non-unmerged files changed → ` 0 files changed`
/// - insertions > 0 and deletions == 0 → omit `0 deletions(-)`
/// - deletions > 0 and insertions == 0 → omit `0 insertions(+)`
/// - both insertions == 0 and deletions == 0 → keep `0 insertions(+), 0 deletions(-)`
pub(crate) fn format_stat_summary_line(
    files_changed: usize,
    insertions: usize,
    deletions: usize,
) -> String {
    if files_changed == 0 {
        return " 0 files changed".to_string();
    }
    let mut line = format!(
        " {} file{} changed",
        files_changed,
        if files_changed == 1 { "" } else { "s" }
    );
    if insertions > 0 || deletions == 0 {
        line.push_str(&format!(
            ", {} insertion{}(+)",
            insertions,
            if insertions == 1 { "" } else { "s" }
        ));
    }
    if deletions > 0 || insertions == 0 {
        line.push_str(&format!(
            ", {} deletion{}(-)",
            deletions,
            if deletions == 1 { "" } else { "s" }
        ));
    }
    line
}

pub(crate) fn format_diff_shortstat_output(result: &DiffOutput) -> String {
    if result.files.is_empty() {
        return String::new();
    }
    let mut files_changed = 0usize;
    let mut insertions = 0usize;
    let mut deletions = 0usize;
    for file in &result.files {
        if file.is_unmerged() {
            continue;
        }
        files_changed += 1;
        if file.binary.is_none() {
            insertions += file.insertions;
            deletions += file.deletions;
        }
    }
    format_stat_summary_line(files_changed, insertions, deletions)
}

/// The numstat block (`<ins>\t<del>\t<path>`, renames as `{old => new}`, binary
/// files as `-\t-`), shared by `libra diff` and `format-patch --numstat`.
pub(crate) fn format_numstat_output(result: &DiffOutput, null: bool) -> String {
    format_numstat_output_with_quote(result, null, true)
}

pub(crate) fn format_numstat_output_with_quote(
    result: &DiffOutput,
    null: bool,
    quote_path: bool,
) -> String {
    join_diff_records(
        result.files.iter().map(|file| {
            // Binary files report `-` for both counts (matching Git).
            let (ins, del) = if file.binary.is_some() {
                ("-".to_string(), "-".to_string())
            } else {
                (file.insertions.to_string(), file.deletions.to_string())
            };
            if file.status == "renamed" || file.status == "copied" {
                let from = file.rename_from.as_deref().unwrap_or("");
                if null {
                    // `<ins>\t<del>\t\0<old>\0<new>` (empty path column, then NUL-separated).
                    format!("{ins}\t{del}\t\0{from}\0{}", file.path)
                } else {
                    format!(
                        "{ins}\t{del}\t{}",
                        rename_display_with_quote(from, &file.path, quote_path)
                    )
                }
            } else if null {
                format!("{ins}\t{del}\t{}", file.path)
            } else {
                format!(
                    "{ins}\t{del}\t{}",
                    quote_c_style_path(&file.path, quote_path)
                )
            }
        }),
        null,
    )
}

fn decimal_width(mut value: u64) -> usize {
    let mut width = 1usize;
    while value >= 10 {
        value /= 10;
        width += 1;
    }
    width
}

fn utf8_display_width(text: &str) -> usize {
    use unicode_width::UnicodeWidthChar as _;
    text.chars().map(|ch| ch.width().unwrap_or(0)).sum()
}

/// Truncate and compute right-padding for a `--stat` filename column matching
/// Git's `show_stats` (`diff.c`): paths exceeding `name_width` display columns
/// are left-truncated with `...`, snapping to the first remaining `/` when one
/// exists, and padded with trailing spaces to `name_width`.
fn format_stat_name(name: &str, name_width: usize) -> (&'static str, &str, usize) {
    use unicode_width::UnicodeWidthChar as _;
    let mut len = name_width;
    let mut name_len = utf8_display_width(name);
    let mut prefix = "";
    let mut slice = name;
    if name_width < name_len {
        prefix = "...";
        len = len.saturating_sub(3);
        while name_len > len && !slice.is_empty() {
            let mut chars = slice.chars();
            if let Some(ch) = chars.next() {
                name_len = name_len.saturating_sub(ch.width().unwrap_or(0));
                slice = chars.as_str();
            } else {
                break;
            }
        }
        if let Some(slash) = slice.find('/') {
            slice = &slice[slash..];
        }
    }
    let padding = len.saturating_sub(utf8_display_width(slice));
    (prefix, slice, padding)
}

fn file_has_identical_valid_oids(file: &DiffFileStat) -> bool {
    matches!(
        (file.old_id, file.new_id),
        (Some(old_id), Some(new_id))
            if old_id == new_id && old_id.to_string().bytes().any(|b| b != b'0')
    )
}

/// Match Git's `builtin_diffstat` (`diff.c:4189-4201`):
/// `may_differ = !(one->oid_valid && two->oid_valid && oideq(&one->oid, &two->oid))`.
/// When both sides carry identical non-zero object IDs (e.g., an exact binary
/// rename between tree/index sides) or both sizes are 0, `--stat` prints bare
/// `Bin`; otherwise (including live worktree mode-only changes such as
/// `t4006:50` where `new_id` is absent), it prints `Bin <old> -> <new> bytes`.
fn binary_shows_byte_sizes(file: &DiffFileStat, old_size: u64, new_size: u64) -> bool {
    if old_size == 0 && new_size == 0 {
        return false;
    }
    !file_has_identical_valid_oids(file)
}

pub(crate) fn format_diff_stat_output(result: &DiffOutput) -> String {
    format_diff_stat_output_with_options(result, DiffStatOptions::default())
}

/// Render normalized range-diff patches as a synthetic `a => b` diffstat.
pub(crate) fn format_range_diff_stat_output(insertions: usize, deletions: usize) -> String {
    if insertions == 0 && deletions == 0 {
        return String::new();
    }
    let file = DiffFileStat::from_plumbing_pair(
        "b".to_string(),
        "renamed".to_string(),
        insertions,
        deletions,
        String::new(),
        Some("a".to_string()),
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        false,
    );
    let result = DiffOutput {
        old_ref: "a".to_string(),
        new_ref: "b".to_string(),
        files: vec![file],
        total_insertions: insertions,
        total_deletions: deletions,
        files_changed: 1,
        files_omitted: 0,
        external_diff_applied: false,
        binary_patch: false,
    };
    format_diff_stat_output(&result)
}

pub(super) fn format_diff_stat_output_with_options(
    result: &DiffOutput,
    options: DiffStatOptions,
) -> String {
    if result.files.is_empty() {
        return String::new();
    }

    let display_count = match options.stat_count {
        Some(limit) if limit > 0 => limit.min(result.files.len()),
        _ => result.files.len(),
    };

    let display_names: Vec<String> = result.files[..display_count]
        .iter()
        .map(|file| {
            let mut name = if file.status == "renamed" || file.status == "copied" {
                rename_display_with_quote(
                    file.rename_from.as_deref().unwrap_or(""),
                    &file.path,
                    options.quote_path,
                )
            } else if file.status == "deleted"
                && let Some(old_path) = file.no_index_old_path.as_deref()
            {
                rename_display_with_quote(old_path, "/dev/null", options.quote_path)
            } else if let Some(old_path) = file.no_index_old_path.as_deref()
                && old_path != file.path
            {
                rename_display_with_quote(old_path, &file.path, options.quote_path)
            } else {
                quote_c_style_path(&file.path, options.quote_path)
            };
            if options.compact
                && let Some(summary) = compact_summary_label(file)
            {
                name.push_str(" (");
                name.push_str(&summary);
                name.push(')');
            }
            name
        })
        .collect();

    let mut max_len = 0usize;
    let mut max_change = 0usize;
    let mut bin_width = 0usize;
    let mut number_width = 0usize;
    for (file, name) in result.files[..display_count].iter().zip(&display_names) {
        let len = utf8_display_width(name);
        if max_len < len {
            max_len = len;
        }
        if file.is_unmerged() {
            bin_width = bin_width.max(8);
            continue;
        }
        if let Some((old_size, new_size)) = file.binary {
            let show_sizes = binary_shows_byte_sizes(file, old_size, new_size);
            let w = if show_sizes {
                14 + decimal_width(old_size) + decimal_width(new_size)
            } else {
                16
            };
            bin_width = bin_width.max(w);
            // Display change counts aligned with "Bin" (Git diff.c:3000).
            number_width = number_width.max(3);
            continue;
        }
        let change = file.insertions + file.deletions;
        if max_change < change {
            max_change = change;
        }
    }

    number_width = decimal_width(max_change as u64).max(number_width);
    let mut width = 80usize;
    if width < 16 + 6 + number_width {
        width = 16 + 6 + number_width;
    }
    let mut graph_width = if max_change + 4 > bin_width {
        max_change
    } else {
        bin_width.saturating_sub(4)
    };
    let mut name_width = match options.stat_name_width {
        Some(limit) if limit > 0 && limit < max_len => limit,
        _ => max_len,
    };
    if name_width + number_width + 6 + graph_width > width {
        let three_eighths = (width * 3 / 8).saturating_sub(number_width + 6);
        if graph_width > three_eighths {
            graph_width = three_eighths.max(6);
        }
        let max_name_avail = width.saturating_sub(number_width + 6 + graph_width);
        if name_width > max_name_avail {
            name_width = max_name_avail;
        } else {
            graph_width = width.saturating_sub(number_width + 6 + name_width);
        }
    }

    let scale_linear = |it: usize, width: usize, max_c: usize| -> usize {
        if it == 0 {
            return 0;
        }
        if it < max_c && max_c > 0 {
            ((it - 1) * width.saturating_sub(1)) / max_c + 1
        } else {
            width
        }
    };

    let mut lines = Vec::with_capacity(display_count + 2);
    for (file, name) in result.files[..display_count].iter().zip(&display_names) {
        let (prefix, shown_name, padding) = format_stat_name(name, name_width);
        let pad = " ".repeat(padding);
        if let Some((old_size, new_size)) = file.binary {
            // Binary files show `Bin <old> -> <new> bytes` when sides may differ
            // (including live worktree mode-only changes), or bare `Bin` when
            // both sides share the same valid OID (e.g., an exact binary rename).
            if binary_shows_byte_sizes(file, old_size, new_size) {
                lines.push(format!(
                    " {prefix}{shown_name}{pad} | {:>nw$} {old_size} -> {new_size} bytes",
                    "Bin",
                    nw = number_width
                ));
            } else {
                lines.push(format!(
                    " {prefix}{shown_name}{pad} | {:>nw$}",
                    "Bin",
                    nw = number_width
                ));
            }
            continue;
        }
        if file.is_unmerged() {
            lines.push(format!(
                " {prefix}{shown_name}{pad} | {:>nw$}",
                "Unmerged",
                nw = number_width.saturating_sub(1)
            ));
            continue;
        }
        let total = file.insertions + file.deletions;
        let (plus_len, minus_len) = if max_change > graph_width && graph_width > 0 {
            let scaled_total = scale_linear(total, graph_width, max_change);
            let scaled_total = if scaled_total < 2 && file.insertions > 0 && file.deletions > 0 {
                2
            } else {
                scaled_total
            };
            if file.insertions < file.deletions {
                let add = scale_linear(file.insertions, graph_width, max_change).min(scaled_total);
                (add, scaled_total.saturating_sub(add))
            } else {
                let del = scale_linear(file.deletions, graph_width, max_change).min(scaled_total);
                (scaled_total.saturating_sub(del), del)
            }
        } else {
            (file.insertions, file.deletions)
        };
        let bar = format!("{}{}", "+".repeat(plus_len), "-".repeat(minus_len));
        // Git omits the trailing space when the change graph is empty
        // (e.g. a pure rename or mode-only change with 0 line changes).
        if bar.is_empty() {
            lines.push(format!(
                " {prefix}{shown_name}{pad} | {:>nw$}",
                total,
                nw = number_width
            ));
        } else {
            lines.push(format!(
                " {prefix}{shown_name}{pad} | {:>nw$} {bar}",
                total,
                nw = number_width
            ));
        }
    }

    let mut total_files = 0usize;
    let mut total_insertions = 0usize;
    let mut total_deletions = 0usize;
    let mut extra_shown = false;
    for (idx, file) in result.files.iter().enumerate() {
        if file.is_unmerged() {
            continue;
        }
        total_files += 1;
        if file.binary.is_none() {
            total_insertions += file.insertions;
            total_deletions += file.deletions;
        }
        if idx >= display_count && !extra_shown {
            lines.push(" ...".to_string());
            extra_shown = true;
        }
    }

    lines.push(format_stat_summary_line(
        total_files,
        total_insertions,
        total_deletions,
    ));
    lines.join("\n")
}

pub(super) fn compact_summary_label(file: &DiffFileStat) -> Option<String> {
    let mode_suffix = |mode: u32| {
        if mode & 0o170000 == 0o120000 {
            Some("+l")
        } else if mode & 0o111 != 0 {
            Some("+x")
        } else {
            None
        }
    };
    match (file.old_mode, file.new_mode) {
        (None, Some(new)) => Some(match mode_suffix(new) {
            Some(suffix) => format!("new {suffix}"),
            None => "new".to_string(),
        }),
        (Some(_), None) => Some("gone".to_string()),
        (Some(old), Some(new)) if old != new => {
            let old_link = old & 0o170000 == 0o120000;
            let new_link = new & 0o170000 == 0o120000;
            let old_exec = old & 0o111 != 0;
            let new_exec = new & 0o111 != 0;
            let mut changes = Vec::new();
            if old_link != new_link {
                changes.push(if new_link { "+l" } else { "-l" });
            }
            if old_exec != new_exec {
                changes.push(if new_exec { "+x" } else { "-x" });
            }
            (!changes.is_empty()).then(|| changes.join(" "))
        }
        _ => None,
    }
}

const GIT_COLOR_RESET: &str = "\x1b[m";
const COLOR_MOVED_MIN_ALNUM_COUNT: usize = 20;
const MAX_ZEBRA_INDENT_CANDIDATES: usize = 128;
const MAX_ZEBRA_INDENT_SCAN: usize = 512;

/// Normalize a line body for moved-line matching under `--color-moved-ws`.
fn normalize_moved_body(body: &str, ws: super::options::ColorMovedWs) -> String {
    let mut text = body.to_string();
    if ws.at_eol {
        text = text.trim_end().to_string();
    }
    if ws.space_change {
        text = crate::command::diff::normalize_ignore_space_change(&text);
    }
    if ws.all_space {
        text = crate::command::diff::normalize_ignore_all_space(&text);
    }
    if ws.allow_indentation_change {
        text = text.trim_start_matches([' ', '\t']).to_string();
    }
    text
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DiffLineKind {
    MetaHeader,
    FragHeader,
    Old,
    New,
    Context,
    CombinedOld,
    CombinedNew,
    CombinedContext,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MoveTag {
    None,
    OldMoved,
    OldMovedAlt,
    OldMovedDimmed,
    OldMovedAltDimmed,
    NewMoved,
    NewMovedAlt,
    NewMovedDimmed,
    NewMovedAltDimmed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WsDelta<'a> {
    /// Current line carries an extra leading indentation prefix compared to match.
    CurrentLonger(&'a str),
    /// Opposite-side match line carries an extra leading indentation prefix compared to current.
    MatchLonger(&'a str),
}

struct FlatDiffLine<'a> {
    file_idx: usize,
    raw: &'a str,
    kind: DiffLineKind,
    old_lineno: usize,
    new_lineno: usize,
}

#[derive(Clone, Copy)]
struct ParsedIndentLine<'a> {
    kind: DiffLineKind,
    ws: &'a str,
    rest_id: usize,
    empty_body: bool,
}

#[inline]
fn leading_indent(s: &str) -> &str {
    let bytes = s.as_bytes();
    let mut end = 0usize;
    while end < bytes.len() && (bytes[end] == b' ' || bytes[end] == b'\t') {
        end += 1;
    }
    &s[..end]
}

/// Compare two pre-parsed line bodies under `--color-moved-ws=allow-indentation-change`
/// (Git `diff.c:compute_ws_delta`). Returns:
/// - `None`: lines do not match (different content or incompatible leading whitespace).
/// - `Some(None)`: both lines are empty (wildcard delta — compatible with any block delta).
/// - `Some(Some(delta))`: lines match with exact leading indentation delta `delta`.
#[inline]
fn compute_ws_delta_parsed<'a>(
    cur: &ParsedIndentLine<'a>,
    mat: &ParsedIndentLine<'a>,
) -> Option<Option<WsDelta<'a>>> {
    if cur.rest_id != mat.rest_id {
        return None;
    }
    if cur.empty_body && mat.empty_body {
        return Some(None);
    }
    let cur_ws = cur.ws;
    let mat_ws = mat.ws;
    if cur_ws.len() >= mat_ws.len() {
        cur_ws
            .strip_suffix(mat_ws)
            .map(|prefix| Some(WsDelta::CurrentLonger(prefix)))
    } else {
        mat_ws
            .strip_suffix(cur_ws)
            .map(|prefix| Some(WsDelta::MatchLonger(prefix)))
    }
}

#[inline]
fn merge_ws_delta<'a>(
    existing: Option<WsDelta<'a>>,
    candidate: Option<WsDelta<'a>>,
) -> Option<Option<WsDelta<'a>>> {
    match (existing, candidate) {
        (None, cand) => Some(cand),
        (Some(prev), None) => Some(Some(prev)),
        (Some(prev), Some(cand)) if prev == cand => Some(Some(cand)),
        _ => None,
    }
}

#[inline]
fn count_alnum(body: &str) -> usize {
    body.bytes().filter(|b| b.is_ascii_alphanumeric()).count()
}

fn move_tag_for(kind: DiffLineKind, flipped: bool) -> MoveTag {
    match (kind, flipped) {
        (DiffLineKind::Old, false) => MoveTag::OldMoved,
        (DiffLineKind::Old, true) => MoveTag::OldMovedAlt,
        (DiffLineKind::New, false) => MoveTag::NewMoved,
        (DiffLineKind::New, true) => MoveTag::NewMovedAlt,
        _ => MoveTag::None,
    }
}

#[derive(Clone, Default)]
enum SamTransitions {
    #[default]
    Empty,
    One(u32, usize),
    Many(HashMap<u32, usize>),
}

impl SamTransitions {
    fn get(&self, token: u32) -> Option<usize> {
        match self {
            Self::Empty => None,
            Self::One(key, target) => (*key == token).then_some(*target),
            Self::Many(map) => map.get(&token).copied(),
        }
    }

    fn insert(&mut self, token: u32, target: usize) {
        match self {
            Self::Empty => *self = Self::One(token, target),
            Self::One(key, existing) if *key == token => *existing = target,
            Self::One(key, existing) => {
                let mut map = HashMap::with_capacity(4);
                map.insert(*key, *existing);
                map.insert(token, target);
                *self = Self::Many(map);
            }
            Self::Many(map) => {
                map.insert(token, target);
            }
        }
    }
}

struct SamState {
    len: usize,
    link: Option<usize>,
    next: SamTransitions,
}

/// Compact Suffix Automaton over interned `u32` line-key IDs.
///
/// Recognizes the exact set of contiguous subarrays occurring inside any
/// same-kind run on the opposite side of a diff in strict `O(n)` build time
/// and `O(1)` per-line step time, eliminating `Θ(n²)` candidate-vector
/// cloning on repeated lines.
struct LineSuffixAutomaton {
    states: Vec<SamState>,
    last: usize,
}

impl LineSuffixAutomaton {
    fn new(expected_tokens: usize) -> Self {
        let mut states = Vec::with_capacity(expected_tokens.saturating_mul(2).saturating_add(1));
        states.push(SamState {
            len: 0,
            link: None,
            next: SamTransitions::Empty,
        });
        Self { states, last: 0 }
    }

    fn extend(&mut self, token: u32) {
        let cur = self.states.len();
        let cur_len = self.states[self.last].len + 1;
        self.states.push(SamState {
            len: cur_len,
            link: None,
            next: SamTransitions::Empty,
        });

        let mut p = Some(self.last);
        let mut existing_transition = None;
        while let Some(state_idx) = p {
            if let Some(q) = self.states[state_idx].next.get(token) {
                existing_transition = Some((state_idx, q));
                break;
            }
            self.states[state_idx].next.insert(token, cur);
            p = self.states[state_idx].link;
        }

        match existing_transition {
            None => {
                self.states[cur].link = Some(0);
            }
            Some((p_idx, q)) => {
                if self.states[p_idx].len + 1 == self.states[q].len {
                    self.states[cur].link = Some(q);
                } else {
                    let clone = self.states.len();
                    let cloned_state = SamState {
                        len: self.states[p_idx].len + 1,
                        link: self.states[q].link,
                        next: self.states[q].next.clone(),
                    };
                    self.states.push(cloned_state);

                    let mut walk = Some(p_idx);
                    while let Some(w_idx) = walk {
                        if self.states[w_idx].next.get(token) != Some(q) {
                            break;
                        }
                        self.states[w_idx].next.insert(token, clone);
                        walk = self.states[w_idx].link;
                    }
                    self.states[q].link = Some(clone);
                    self.states[cur].link = Some(clone);
                }
            }
        }
        self.last = cur;
    }

    fn step(&self, state: usize, token: u32) -> Option<usize> {
        self.states.get(state).and_then(|s| s.next.get(token))
    }
}

fn parse_hunk_start_lines(header: &str) -> Option<(usize, usize)> {
    let rest = header.strip_prefix("@@ ")?;
    let (spans, _) = rest.split_once(" @@")?;
    let mut old_start = None;
    let mut new_start = None;
    for part in spans.split_whitespace() {
        if let Some(span) = part.strip_prefix('-') {
            old_start = span.split(',').next().and_then(|s| s.parse::<usize>().ok());
        } else if let Some(span) = part.strip_prefix('+') {
            new_start = span.split(',').next().and_then(|s| s.parse::<usize>().ok());
        }
    }
    Some((old_start.unwrap_or(0), new_start.unwrap_or(0)))
}

fn finalize_moved_block(
    tags: &mut [MoveTag],
    block_start: usize,
    block_len: usize,
    block_alnum: usize,
) -> bool {
    if block_len == 0 {
        return false;
    }
    if block_alnum < COLOR_MOVED_MIN_ALNUM_COUNT {
        for slot in &mut tags[block_start..block_start + block_len] {
            *slot = MoveTag::None;
        }
        return false;
    }
    true
}

fn diff_line_body<'a>(line: &FlatDiffLine<'a>) -> &'a str {
    line.raw
        .strip_prefix('-')
        .or_else(|| line.raw.strip_prefix('+'))
        .unwrap_or("")
}

/// Exact `O(n)`-bounded block/zebra detection when `allow-indentation-change` is off.
///
/// Builds a suffix automaton over each side's contiguous runs (separated by
/// unique sentinel IDs so matches never bridge non-adjacent runs) and tracks a
/// single automaton state during the scan. When a candidate match fails
/// `COLOR_MOVED_MIN_ALNUM_COUNT` (20) on a same-sign mismatch after matching
/// more than one line, rewinds to `block_start + 1` (bounded by a linear step
/// cap) so a shorter prefix cannot shadow a longer qualifying moved block
/// (`t4015#128`, `DFP-15`).
fn compute_move_tags_zebra_exact(
    flat: &[FlatDiffLine<'_>],
    moved_ws: super::options::ColorMovedWs,
    alternate_blocks: bool,
) -> Vec<MoveTag> {
    let mut tags = vec![MoveTag::None; flat.len()];
    let mut intern: HashMap<String, u32> = HashMap::new();
    let mut key_ids: Vec<Option<u32>> = vec![None; flat.len()];
    let mut old_tokens = 0usize;
    let mut new_tokens = 0usize;

    for (idx, line) in flat.iter().enumerate() {
        let body = match line.kind {
            DiffLineKind::Old => line.raw.strip_prefix('-'),
            DiffLineKind::New => line.raw.strip_prefix('+'),
            _ => None,
        };
        if let Some(body) = body {
            let key = normalize_moved_body(body, moved_ws);
            let next_id = intern.len() as u32;
            let id = *intern.entry(key).or_insert(next_id);
            key_ids[idx] = Some(id);
            if line.kind == DiffLineKind::Old {
                old_tokens += 1;
            } else {
                new_tokens += 1;
            }
        }
    }

    let build_sam = |target_kind: DiffLineKind, expected: usize| -> LineSuffixAutomaton {
        let mut sam = LineSuffixAutomaton::new(expected);
        let mut in_run = false;
        let mut next_sentinel = u32::MAX;
        for (idx, line) in flat.iter().enumerate() {
            if line.kind == target_kind
                && let Some(key_id) = key_ids[idx]
            {
                sam.extend(key_id);
                in_run = true;
            } else if in_run {
                sam.extend(next_sentinel);
                next_sentinel -= 1;
                in_run = false;
            }
        }
        sam
    };

    let old_sam = build_sam(DiffLineKind::Old, old_tokens);
    let new_sam = build_sam(DiffLineKind::New, new_tokens);

    let max_rewind_steps = flat
        .len()
        .saturating_mul(COLOR_MOVED_MIN_ALNUM_COUNT + 4)
        .saturating_add(256);
    let mut rewind_steps = 0usize;

    let mut sam_state: Option<usize> = None;
    let mut block_start = 0usize;
    let mut block_len = 0usize;
    let mut block_alnum = 0usize;
    let mut block_sign: Option<DiffLineKind> = None;
    let mut flipped = false;

    let mut n = 0usize;
    while n < flat.len() {
        let kind = flat[n].kind;
        if kind != DiffLineKind::Old && kind != DiffLineKind::New {
            finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
            sam_state = None;
            block_len = 0;
            block_alnum = 0;
            block_sign = None;
            flipped = false;
            n += 1;
            continue;
        }
        if block_sign != Some(kind) {
            finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
            sam_state = None;
            block_len = 0;
            block_alnum = 0;
            block_sign = Some(kind);
            flipped = false;
        }

        let opp_sam = if kind == DiffLineKind::Old {
            &new_sam
        } else {
            &old_sam
        };
        let cur_body = diff_line_body(&flat[n]);
        let cur_key_id = key_ids[n];

        let extended =
            sam_state.and_then(|state| cur_key_id.and_then(|key| opp_sam.step(state, key)));
        if let Some(next_state) = extended {
            sam_state = Some(next_state);
            tags[n] = move_tag_for(kind, flipped);
            block_len += 1;
            block_alnum += count_alnum(cur_body);
            n += 1;
        } else {
            let prev_len = block_len;
            let prev_start = block_start;
            let prev_survived =
                finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
            block_len = 0;
            block_alnum = 0;

            let replay_distance = prev_len.saturating_sub(1);
            if !prev_survived
                && prev_len > 1
                && rewind_steps.saturating_add(replay_distance) <= max_rewind_steps
            {
                rewind_steps = rewind_steps.saturating_add(replay_distance);
                sam_state = None;
                flipped = false;
                n = prev_start + 1;
                continue;
            }

            if let Some(next_state) = cur_key_id.and_then(|key| opp_sam.step(0, key)) {
                flipped = if alternate_blocks && prev_survived {
                    !flipped
                } else {
                    false
                };
                sam_state = Some(next_state);
                block_start = n;
                block_len = 1;
                block_alnum = count_alnum(cur_body);
                tags[n] = move_tag_for(kind, flipped);
            } else {
                sam_state = None;
                flipped = false;
                tags[n] = MoveTag::None;
            }
            n += 1;
        }
    }
    finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
    tags
}

#[derive(Default)]
struct WsRunIndex<'a> {
    groups: Vec<(&'a str, Vec<Range<usize>>)>,
    group_by_ws: HashMap<&'a str, usize>,
    /// Indices into `groups` sorted lexicographically by reversed leading
    /// whitespace (`ws.bytes().rev()`), populated once after Pass 1 only
    /// when `groups.len() > MAX_ZEBRA_INDENT_SCAN`.
    sorted_by_rev_ws: Vec<usize>,
}

impl<'a> WsRunIndex<'a> {
    fn push(&mut self, ws: &'a str, range: Range<usize>) {
        if let Some(&idx) = self.group_by_ws.get(ws) {
            self.groups[idx].1.push(range);
        } else {
            let idx = self.groups.len();
            self.group_by_ws.insert(ws, idx);
            self.groups.push((ws, vec![range]));
        }
    }

    fn finalize_large_index(&mut self) {
        if self.groups.len() > MAX_ZEBRA_INDENT_SCAN {
            self.sorted_by_rev_ws = (0..self.groups.len()).collect();
            self.sorted_by_rev_ws.sort_unstable_by(|&a, &b| {
                self.groups[a]
                    .0
                    .bytes()
                    .rev()
                    .cmp(self.groups[b].0.bytes().rev())
            });
        }
    }
}

#[inline]
fn common_suffix_len(a: &str, b: &str) -> usize {
    a.bytes()
        .rev()
        .zip(b.bytes().rev())
        .take_while(|(x, y)| x == y)
        .count()
}

#[inline]
fn push_ws_group_runs<'a, const TRACK_WORK: bool>(
    cur: &ParsedIndentLine<'a>,
    parsed: &[ParsedIndentLine<'a>],
    runs: &[Range<usize>],
    pmb: &mut Vec<(Range<usize>, Option<WsDelta<'a>>)>,
    work_steps: &mut usize,
) -> bool {
    let Some(first_run) = runs.first() else {
        return false;
    };
    let Some(delta) = compute_ws_delta_parsed(cur, &parsed[first_run.start]) else {
        return false;
    };
    for run in runs {
        if TRACK_WORK {
            *work_steps += 1;
        }
        pmb.push((run.clone(), delta));
        if pmb.len() >= MAX_ZEBRA_INDENT_CANDIDATES {
            return true;
        }
    }
    false
}

/// Strictly `O(n)`-bounded block/zebra detection for
/// `--color-moved-ws=allow-indentation-change`.
///
/// Compresses contiguous runs of identical lines into single intervals so
/// blocks of repeated lines stay `O(1)` per step, uses zero-allocation
/// borrowed `WsDelta<'_>` values, reuses scratch buffers, and caps active
/// disjoint interval fanout so pathological periodic inputs cannot degrade to
/// `Θ(n²)`.
fn compute_move_tags_zebra_indent(
    flat: &[FlatDiffLine<'_>],
    alternate_blocks: bool,
) -> Vec<MoveTag> {
    compute_move_tags_zebra_indent_impl::<false>(flat, alternate_blocks, &mut 0)
}

#[cfg(test)]
fn compute_move_tags_zebra_indent_with_work(
    flat: &[FlatDiffLine<'_>],
    alternate_blocks: bool,
) -> (Vec<MoveTag>, usize) {
    let mut work_steps = 0usize;
    let tags = compute_move_tags_zebra_indent_impl::<true>(flat, alternate_blocks, &mut work_steps);
    (tags, work_steps)
}

fn compute_move_tags_zebra_indent_impl<const TRACK_WORK: bool>(
    flat: &[FlatDiffLine<'_>],
    alternate_blocks: bool,
    work_steps: &mut usize,
) -> Vec<MoveTag> {
    let mut tags = vec![MoveTag::None; flat.len()];
    let mut run_end = vec![0usize; flat.len()];
    let mut line_alnum = vec![0usize; flat.len()];
    let mut parsed = vec![
        ParsedIndentLine {
            kind: DiffLineKind::Other,
            ws: "",
            rest_id: usize::MAX,
            empty_body: false,
        };
        flat.len()
    ];
    let mut rest_intern: HashMap<&str, usize> = HashMap::new();
    let mut old_runs: Vec<WsRunIndex<'_>> = Vec::new();
    let mut new_runs: Vec<WsRunIndex<'_>> = Vec::new();

    let mut i = 0usize;
    while i < flat.len() {
        let kind = flat[i].kind;
        if kind != DiffLineKind::Old && kind != DiffLineKind::New {
            run_end[i] = i + 1;
            i += 1;
            continue;
        }
        let raw = flat[i].raw;
        let mut end = i + 1;
        while end < flat.len() && flat[end].kind == kind && flat[end].raw == raw {
            end += 1;
        }
        let body = diff_line_body(&flat[i]);
        let ws = leading_indent(body);
        let rest = &body[ws.len()..];
        let rest_id = if let Some(&id) = rest_intern.get(rest) {
            id
        } else {
            let id = old_runs.len();
            rest_intern.insert(rest, id);
            old_runs.push(WsRunIndex::default());
            new_runs.push(WsRunIndex::default());
            id
        };
        let alnum = count_alnum(body);
        let entry = ParsedIndentLine {
            kind,
            ws,
            rest_id,
            empty_body: body.is_empty(),
        };
        for idx in i..end {
            run_end[idx] = end;
            line_alnum[idx] = alnum;
            parsed[idx] = entry;
        }
        match kind {
            DiffLineKind::Old => old_runs[rest_id].push(ws, i..end),
            DiffLineKind::New => new_runs[rest_id].push(ws, i..end),
            _ => {}
        }
        i = end;
    }
    for index in &mut old_runs {
        index.finalize_large_index();
    }
    for index in &mut new_runs {
        index.finalize_large_index();
    }

    let max_rewind_steps = flat.len().saturating_mul(4).saturating_add(256);
    let mut rewind_steps = 0usize;

    let mut pmb: Vec<(Range<usize>, Option<WsDelta<'_>>)> =
        Vec::with_capacity(MAX_ZEBRA_INDENT_CANDIDATES);
    let mut next_pmb: Vec<(Range<usize>, Option<WsDelta<'_>>)> =
        Vec::with_capacity(MAX_ZEBRA_INDENT_CANDIDATES);
    let mut block_start = 0usize;
    let mut block_len = 0usize;
    let mut block_alnum = 0usize;
    let mut block_sign: Option<DiffLineKind> = None;
    let mut flipped = false;

    let mut n = 0usize;
    while n < flat.len() {
        let cur = parsed[n];
        let kind = cur.kind;
        if kind != DiffLineKind::Old && kind != DiffLineKind::New {
            finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
            pmb.clear();
            block_len = 0;
            block_alnum = 0;
            block_sign = None;
            flipped = false;
            n += 1;
            continue;
        }
        if block_sign != Some(kind) {
            finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
            pmb.clear();
            block_len = 0;
            block_alnum = 0;
            block_sign = Some(kind);
            flipped = false;
        }

        let opposite = if kind == DiffLineKind::Old {
            DiffLineKind::New
        } else {
            DiffLineKind::Old
        };

        next_pmb.clear();
        for (range, existing_delta) in &pmb {
            if TRACK_WORK {
                *work_steps += 1;
            }
            let cur_run_end = run_end[range.start];
            if range.end < cur_run_end {
                let shifted_start = range.start + 1;
                let shifted_end = range.end + 1;
                if let Some(cand_delta) = compute_ws_delta_parsed(&cur, &parsed[shifted_start])
                    && let Some(merged) = merge_ws_delta(*existing_delta, cand_delta)
                {
                    next_pmb.push((shifted_start..shifted_end, merged));
                    if next_pmb.len() >= MAX_ZEBRA_INDENT_CANDIDATES {
                        break;
                    }
                }
            } else {
                if range.start + 1 < range.end {
                    let shifted_start = range.start + 1;
                    if let Some(cand_delta) = compute_ws_delta_parsed(&cur, &parsed[shifted_start])
                        && let Some(merged) = merge_ws_delta(*existing_delta, cand_delta)
                    {
                        next_pmb.push((shifted_start..range.end, merged));
                        if next_pmb.len() >= MAX_ZEBRA_INDENT_CANDIDATES {
                            break;
                        }
                    }
                }
                let next_idx = range.end;
                if next_idx < flat.len() {
                    let mat = &parsed[next_idx];
                    if mat.kind == opposite
                        && let Some(cand_delta) = compute_ws_delta_parsed(&cur, mat)
                        && let Some(merged) = merge_ws_delta(*existing_delta, cand_delta)
                    {
                        next_pmb.push((next_idx..(next_idx + 1), merged));
                        if next_pmb.len() >= MAX_ZEBRA_INDENT_CANDIDATES {
                            break;
                        }
                    }
                }
            }
        }

        if !next_pmb.is_empty() {
            std::mem::swap(&mut pmb, &mut next_pmb);
            tags[n] = move_tag_for(kind, flipped);
            block_len += 1;
            block_alnum += line_alnum[n];
            n += 1;
        } else {
            let prev_len = block_len;
            let prev_start = block_start;
            let prev_survived =
                finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
            block_len = 0;
            block_alnum = 0;
            pmb.clear();

            let replay_distance = prev_len.saturating_sub(1);
            if !prev_survived
                && prev_len > 1
                && rewind_steps.saturating_add(replay_distance) <= max_rewind_steps
            {
                rewind_steps = rewind_steps.saturating_add(replay_distance);
                if TRACK_WORK {
                    *work_steps += 1;
                }
                flipped = false;
                n = prev_start + 1;
                continue;
            }

            let side = if kind == DiffLineKind::Old {
                &new_runs[cur.rest_id]
            } else {
                &old_runs[cur.rest_id]
            };
            for (_mat_ws, runs) in side.groups.iter().take(MAX_ZEBRA_INDENT_SCAN) {
                if TRACK_WORK {
                    *work_steps += 1;
                }
                if push_ws_group_runs::<TRACK_WORK>(&cur, &parsed, runs, &mut pmb, work_steps) {
                    break;
                }
            }
            if pmb.is_empty() && !side.sorted_by_rev_ws.is_empty() {
                let pos = side.sorted_by_rev_ws.partition_point(|&idx| {
                    side.groups[idx].0.bytes().rev().lt(cur.ws.bytes().rev())
                });
                if TRACK_WORK {
                    *work_steps += 1;
                }
                // Step 1: exact `cur.ws` and all `MatchLonger` groups (`mat_ws.ends_with(cur.ws)`)
                // form one contiguous prefix range starting at `pos`, with zero depth limit.
                for &idx in &side.sorted_by_rev_ws[pos..] {
                    if TRACK_WORK {
                        *work_steps += 1;
                    }
                    if !side.groups[idx].0.ends_with(cur.ws) {
                        break;
                    }
                    if push_ws_group_runs::<TRACK_WORK>(
                        &cur,
                        &parsed,
                        &side.groups[idx].1,
                        &mut pmb,
                        work_steps,
                    ) {
                        break;
                    }
                }
                // Step 2: `CurrentLonger` strict suffixes (`cur.ws.ends_with(mat_ws)`) lie at `< pos`.
                // LCP-jump strictly decreases `hi` on every step without skipping any suffix of `cur.ws`.
                let mut hi = pos;
                let mut jumps = 0usize;
                while hi > 0
                    && pmb.len() < MAX_ZEBRA_INDENT_CANDIDATES
                    && jumps < MAX_ZEBRA_INDENT_SCAN
                {
                    jumps += 1;
                    if TRACK_WORK {
                        *work_steps += 1;
                    }
                    let prev_idx = side.sorted_by_rev_ws[hi - 1];
                    let prev_ws = side.groups[prev_idx].0;
                    let lcp = common_suffix_len(cur.ws, prev_ws);
                    if lcp == prev_ws.len() {
                        if push_ws_group_runs::<TRACK_WORK>(
                            &cur,
                            &parsed,
                            &side.groups[prev_idx].1,
                            &mut pmb,
                            work_steps,
                        ) {
                            break;
                        }
                        if lcp == 0 {
                            break;
                        }
                        hi -= 1;
                    } else {
                        let suffix = &cur.ws[cur.ws.len() - lcp..];
                        hi = side.sorted_by_rev_ws[..hi - 1].partition_point(|&idx| {
                            side.groups[idx].0.bytes().rev().le(suffix.bytes().rev())
                        });
                    }
                }
                // If bounded LCP jumps stopped before reaching `""`, still check empty indent directly.
                if pmb.is_empty()
                    && hi > 0
                    && let Some(&empty_idx) = side.group_by_ws.get("")
                {
                    if TRACK_WORK {
                        *work_steps += 1;
                    }
                    let _ = push_ws_group_runs::<TRACK_WORK>(
                        &cur,
                        &parsed,
                        &side.groups[empty_idx].1,
                        &mut pmb,
                        work_steps,
                    );
                }
            }
            if !pmb.is_empty() {
                flipped = if alternate_blocks && prev_survived {
                    !flipped
                } else {
                    false
                };
                block_start = n;
                block_len = 1;
                block_alnum = line_alnum[n];
                tags[n] = move_tag_for(kind, flipped);
            } else {
                flipped = false;
                tags[n] = MoveTag::None;
            }
            n += 1;
        }
    }
    finalize_moved_block(&mut tags, block_start, block_len, block_alnum);
    tags
}

/// Git `diff.c:mark_color_as_moved` dimmed-zebra pass (`DFP-15` / `#841`):
/// bordering lines between two adjacent moved blocks of opposite zebra polarity
/// stay bright (`*Moved` / `*MovedAlternative`), while all other moved lines
/// are dimmed (`*MovedDimmed` / `*MovedAlternativeDimmed`).
fn apply_dimmed_zebra_pass(tags: &mut [MoveTag]) {
    let orig = tags.to_vec();
    let is_opposite_zebra = |a: MoveTag, b: MoveTag| -> bool {
        matches!(
            (a, b),
            (MoveTag::OldMoved, MoveTag::OldMovedAlt)
                | (MoveTag::OldMovedAlt, MoveTag::OldMoved)
                | (MoveTag::NewMoved, MoveTag::NewMovedAlt)
                | (MoveTag::NewMovedAlt, MoveTag::NewMoved)
        )
    };
    for i in 0..orig.len() {
        let cur = orig[i];
        if !matches!(
            cur,
            MoveTag::OldMoved | MoveTag::OldMovedAlt | MoveTag::NewMoved | MoveTag::NewMovedAlt
        ) {
            continue;
        }
        let borders_other = (i > 0 && is_opposite_zebra(orig[i - 1], cur))
            || (i + 1 < orig.len() && is_opposite_zebra(orig[i + 1], cur));
        if !borders_other {
            tags[i] = match cur {
                MoveTag::OldMoved => MoveTag::OldMovedDimmed,
                MoveTag::OldMovedAlt => MoveTag::OldMovedAltDimmed,
                MoveTag::NewMoved => MoveTag::NewMovedDimmed,
                MoveTag::NewMovedAlt => MoveTag::NewMovedAltDimmed,
                other => other,
            };
        }
    }
}

fn compute_move_tags(
    flat: &[FlatDiffLine<'_>],
    mode: ColorMovedMode,
    moved_ws: super::options::ColorMovedWs,
) -> Vec<MoveTag> {
    match mode {
        ColorMovedMode::No => vec![MoveTag::None; flat.len()],
        ColorMovedMode::Plain => {
            let mut tags = vec![MoveTag::None; flat.len()];
            let mut removed: HashSet<String> = HashSet::new();
            let mut added: HashSet<String> = HashSet::new();
            for line in flat {
                match line.kind {
                    DiffLineKind::Old => {
                        if let Some(body) = line.raw.strip_prefix('-') {
                            removed.insert(normalize_moved_body(body, moved_ws));
                        }
                    }
                    DiffLineKind::New => {
                        if let Some(body) = line.raw.strip_prefix('+') {
                            added.insert(normalize_moved_body(body, moved_ws));
                        }
                    }
                    _ => {}
                }
            }
            for (idx, line) in flat.iter().enumerate() {
                match line.kind {
                    DiffLineKind::Old => {
                        if let Some(body) = line.raw.strip_prefix('-')
                            && added.contains(&normalize_moved_body(body, moved_ws))
                        {
                            tags[idx] = MoveTag::OldMoved;
                        }
                    }
                    DiffLineKind::New => {
                        if let Some(body) = line.raw.strip_prefix('+')
                            && removed.contains(&normalize_moved_body(body, moved_ws))
                        {
                            tags[idx] = MoveTag::NewMoved;
                        }
                    }
                    _ => {}
                }
            }
            tags
        }
        ColorMovedMode::Blocks => {
            if moved_ws.allow_indentation_change {
                compute_move_tags_zebra_indent(flat, false)
            } else {
                compute_move_tags_zebra_exact(flat, moved_ws, false)
            }
        }
        ColorMovedMode::Zebra => {
            if moved_ws.allow_indentation_change {
                compute_move_tags_zebra_indent(flat, true)
            } else {
                compute_move_tags_zebra_exact(flat, moved_ws, true)
            }
        }
        ColorMovedMode::DimmedZebra => {
            let mut tags = if moved_ws.allow_indentation_change {
                compute_move_tags_zebra_indent(flat, true)
            } else {
                compute_move_tags_zebra_exact(flat, moved_ws, true)
            };
            apply_dimmed_zebra_pass(&mut tags);
            tags
        }
    }
}

fn is_ws_blank_line_for_rule(body: &str, rule: options::WhitespaceRule) -> bool {
    let trimmed = if rule.cr_at_eol {
        body.strip_suffix('\r').unwrap_or(body)
    } else {
        body
    };
    trimmed
        .bytes()
        .all(|b| b == b' ' || b == b'\t' || b == b'\r')
}

/// Emit one colored hunk line (`+`, `-`, or ` `) matching Git's `emit_line_0`
/// and `emit_line_ws_markup` / `ws_check_emit_1` byte-for-byte.
#[allow(clippy::too_many_arguments)]
fn emit_colored_hunk_line(
    out: &mut String,
    sign: char,
    body: &str,
    line_color: &str,
    ws_color: &str,
    rule: options::WhitespaceRule,
    highlight_ws: bool,
    is_blank_at_eof: bool,
) {
    if !highlight_ws {
        let (content, has_cr) = match body.strip_suffix('\r') {
            Some(c) => (c, true),
            None => (body, false),
        };
        out.push_str(line_color);
        out.push(sign);
        out.push_str(content);
        out.push_str(GIT_COLOR_RESET);
        if has_cr {
            out.push('\r');
        }
        return;
    }

    let (content, ignored_cr) = if (rule.disabled || rule.cr_at_eol) && body.ends_with('\r') {
        (&body[..body.len() - 1], true)
    } else {
        (body, false)
    };

    if !rule.disabled
        && is_blank_at_eof
        && rule.blank_at_eof
        && is_ws_blank_line_for_rule(body, rule)
    {
        out.push_str(ws_color);
        out.push(sign);
        out.push_str(content);
        out.push_str(GIT_COLOR_RESET);
        if ignored_cr {
            out.push('\r');
        }
        return;
    }

    // Git's `emit_line_ws_markup`: emit the sign token with its own color + reset,
    // then delegate the line body to `ws_check_emit_1`.
    out.push_str(line_color);
    out.push(sign);
    out.push_str(GIT_COLOR_RESET);

    if content.is_empty() {
        if ignored_cr {
            out.push('\r');
        }
        return;
    }

    let bytes = content.as_bytes();
    let mut trailing_ws_start = bytes.len();
    if !rule.disabled && rule.blank_at_eol {
        while trailing_ws_start > 0
            && matches!(
                bytes[trailing_ws_start - 1],
                b' ' | b'\t' | b'\r' | 0x0b | 0x0c
            )
        {
            trailing_ws_start -= 1;
        }
    }

    let mut written = 0usize;
    let mut i = 0usize;
    while i < trailing_ws_start {
        if bytes[i] == b' ' {
            i += 1;
            continue;
        }
        if bytes[i] != b'\t' {
            break;
        }
        if written < i {
            let seg_color = if !rule.disabled && rule.space_before_tab {
                ws_color
            } else {
                line_color
            };
            out.push_str(seg_color);
            out.push_str(&content[written..i]);
            out.push_str(GIT_COLOR_RESET);
        }
        if !rule.disabled && rule.tab_in_indent {
            out.push_str(ws_color);
            out.push('\t');
            out.push_str(GIT_COLOR_RESET);
        } else {
            // Git's `ws_check_emit_1` emits non-error leading tabs uncolored.
            out.push('\t');
        }
        i += 1;
        written = i;
    }
    if written < i && !rule.disabled && rule.indent_with_non_tab && (i - written) >= rule.tabwidth {
        out.push_str(ws_color);
        out.push_str(&content[written..i]);
        out.push_str(GIT_COLOR_RESET);
        written = i;
    }
    if written < trailing_ws_start {
        out.push_str(line_color);
        out.push_str(&content[written..trailing_ws_start]);
        out.push_str(GIT_COLOR_RESET);
    }
    if trailing_ws_start < content.len() {
        out.push_str(ws_color);
        out.push_str(&content[trailing_ws_start..]);
        out.push_str(GIT_COLOR_RESET);
    }
    if ignored_cr {
        out.push('\r');
    }
}

fn colorize_diff_output(
    result: &DiffOutput,
    moved_mode: ColorMovedMode,
    moved_ws: super::options::ColorMovedWs,
    core_whitespace: options::WhitespaceRule,
    ws_error_highlight: options::WsErrorHighlight,
    palette: &options::DiffColorPalette,
    indicators: super::OutputIndicators,
) -> CliResult<String> {
    let mut flat: Vec<FlatDiffLine<'_>> = Vec::new();
    let mut file_rules: Vec<options::WhitespaceRule> = Vec::with_capacity(result.files.len());
    let mut file_trailing_new: Vec<Option<usize>> = Vec::with_capacity(result.files.len());
    let mut file_trailing_old: Vec<Option<usize>> = Vec::with_capacity(result.files.len());

    for (file_idx, file) in result.files.iter().enumerate() {
        let rule =
            options::resolve_whitespace_rule_for_path(core_whitespace, Path::new(&file.path));
        options::validate_whitespace_rule(rule).map_err(CliError::from)?;
        file_rules.push(rule);
        file_trailing_new.push(file.check_trailing_blank_start);
        file_trailing_old.push(file.check_old_trailing_blank_start);

        if patch_has_no_content_change(file) {
            continue;
        }
        let body = normalize_mode_only_patch(file);
        if body.is_empty() {
            continue;
        }
        let mut in_hunk = false;
        let mut old_lineno = 0usize;
        let mut new_lineno = 0usize;
        for raw in body.split('\n') {
            if raw.starts_with("diff --git") || raw.starts_with("diff --cc") {
                in_hunk = false;
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind: DiffLineKind::MetaHeader,
                    old_lineno: 0,
                    new_lineno: 0,
                });
            } else if raw.starts_with("@@") {
                in_hunk = true;
                if let Some((os, ns)) = parse_hunk_start_lines(raw) {
                    old_lineno = os;
                    new_lineno = ns;
                }
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind: DiffLineKind::FragHeader,
                    old_lineno,
                    new_lineno,
                });
            } else if !in_hunk {
                let kind = if raw.starts_with("* Unmerged path ") {
                    DiffLineKind::Other
                } else {
                    DiffLineKind::MetaHeader
                };
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind,
                    old_lineno: 0,
                    new_lineno: 0,
                });
            } else if raw.starts_with('-') {
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind: DiffLineKind::Old,
                    old_lineno,
                    new_lineno,
                });
                old_lineno += 1;
            } else if raw.starts_with('+') {
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind: DiffLineKind::New,
                    old_lineno,
                    new_lineno,
                });
                new_lineno += 1;
            } else if raw.starts_with(' ') {
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind: DiffLineKind::Context,
                    old_lineno,
                    new_lineno,
                });
                old_lineno += 1;
                new_lineno += 1;
            } else {
                flat.push(FlatDiffLine {
                    file_idx,
                    raw,
                    kind: DiffLineKind::Other,
                    old_lineno,
                    new_lineno,
                });
            }
        }
    }

    let move_tags = compute_move_tags(&flat, moved_mode, moved_ws);
    let mut output = String::with_capacity(flat.len() * 48);

    for (idx, line) in flat.iter().enumerate() {
        if idx > 0 {
            output.push('\n');
        }
        let rule = file_rules[line.file_idx];
        match line.kind {
            DiffLineKind::MetaHeader => {
                if !palette.meta.is_empty() {
                    output.push_str(&palette.meta);
                    output.push_str(line.raw);
                    output.push_str(GIT_COLOR_RESET);
                } else {
                    output.push_str(line.raw);
                }
            }
            DiffLineKind::FragHeader => {
                // Split `@@ -a,b +c,d @@ func` so only the `@@ ... @@` range
                // uses `frag` color and the trailing function context uses `func`.
                if let Some((frag_part, func_part)) = split_frag_header(line.raw) {
                    if !palette.frag.is_empty() {
                        output.push_str(&palette.frag);
                        output.push_str(frag_part);
                        output.push_str(GIT_COLOR_RESET);
                    } else {
                        output.push_str(frag_part);
                    }
                    if let Some(func_text) = func_part.strip_prefix(' ') {
                        output.push(' ');
                        if !func_text.is_empty() {
                            let func_color = if palette.func.is_empty() {
                                GIT_COLOR_RESET
                            } else {
                                palette.func.as_str()
                            };
                            output.push_str(func_color);
                            output.push_str(func_text);
                            output.push_str(GIT_COLOR_RESET);
                        }
                    } else if !func_part.is_empty() {
                        output.push_str(func_part);
                    }
                } else if !palette.frag.is_empty() {
                    output.push_str(&palette.frag);
                    output.push_str(line.raw);
                    output.push_str(GIT_COLOR_RESET);
                } else {
                    output.push_str(line.raw);
                }
            }
            DiffLineKind::Old => {
                let body = line.raw.strip_prefix('-').unwrap_or("");
                let color = match move_tags[idx] {
                    MoveTag::OldMoved => palette.old_moved.as_str(),
                    MoveTag::OldMovedAlt => palette.old_moved_alt.as_str(),
                    MoveTag::OldMovedDimmed => palette.old_moved_dimmed.as_str(),
                    MoveTag::OldMovedAltDimmed => palette.old_moved_alt_dimmed.as_str(),
                    _ => palette.old.as_str(),
                };
                let is_blank_eof =
                    file_trailing_old[line.file_idx].is_some_and(|start| line.old_lineno >= start);
                emit_colored_hunk_line(
                    &mut output,
                    indicators.old,
                    body,
                    color,
                    &palette.whitespace,
                    rule,
                    ws_error_highlight.old,
                    is_blank_eof,
                );
            }
            DiffLineKind::New => {
                let body = line.raw.strip_prefix('+').unwrap_or("");
                let color = match move_tags[idx] {
                    MoveTag::NewMoved => palette.new_moved.as_str(),
                    MoveTag::NewMovedAlt => palette.new_moved_alt.as_str(),
                    MoveTag::NewMovedDimmed => palette.new_moved_dimmed.as_str(),
                    MoveTag::NewMovedAltDimmed => palette.new_moved_alt_dimmed.as_str(),
                    _ => palette.new.as_str(),
                };
                let is_blank_eof =
                    file_trailing_new[line.file_idx].is_some_and(|start| line.new_lineno >= start);
                emit_colored_hunk_line(
                    &mut output,
                    indicators.new,
                    body,
                    color,
                    &palette.whitespace,
                    rule,
                    ws_error_highlight.new,
                    is_blank_eof,
                );
            }
            DiffLineKind::Context => {
                let body = line.raw.strip_prefix(' ').unwrap_or("");
                emit_colored_hunk_line(
                    &mut output,
                    indicators.context,
                    body,
                    &palette.context,
                    &palette.whitespace,
                    rule,
                    ws_error_highlight.context,
                    false,
                );
            }
            DiffLineKind::CombinedOld => {
                output.push_str(&palette.old);
                output.push_str(line.raw);
                output.push_str(GIT_COLOR_RESET);
            }
            DiffLineKind::CombinedNew => {
                output.push_str(&palette.new);
                output.push_str(line.raw);
                output.push_str(GIT_COLOR_RESET);
            }
            DiffLineKind::CombinedContext => {
                output.push_str(&palette.context);
                output.push_str(line.raw);
                output.push_str(GIT_COLOR_RESET);
            }
            DiffLineKind::Other => {
                if line.raw.starts_with('\\') {
                    let prev_kind = idx
                        .checked_sub(1)
                        .filter(|&prev| flat[prev].file_idx == line.file_idx)
                        .map(|prev| flat[prev].kind);
                    let highlight_incomplete = !rule.disabled
                        && rule.incomplete_line
                        && line.raw.starts_with("\\ No newline")
                        && match prev_kind {
                            Some(DiffLineKind::New) => ws_error_highlight.new,
                            Some(DiffLineKind::Old) => ws_error_highlight.old,
                            Some(DiffLineKind::Context) => ws_error_highlight.context,
                            _ => false,
                        };
                    if highlight_incomplete {
                        output.push_str(&palette.whitespace);
                    } else {
                        output.push_str(&palette.context);
                    }
                    output.push_str(line.raw);
                    output.push_str(GIT_COLOR_RESET);
                } else {
                    output.push_str(line.raw);
                }
            }
        }
    }
    Ok(output)
}

#[cfg(test)]
pub(super) fn colorize_diff(
    diff_text: &str,
    color_moved: bool,
    moved_ws: super::options::ColorMovedWs,
) -> String {
    let mut output = String::with_capacity(diff_text.len() + 500);
    // For `--color-moved`, precompute which line bodies are moved (appear as both
    // a removed and an added line). Moved lines get a distinct color.
    let moved: std::collections::HashSet<String> = if color_moved {
        super::moved_line_bodies(diff_text, moved_ws)
    } else {
        std::collections::HashSet::new()
    };

    // Track hunk state so `-`/`+` are only treated as removals/additions inside a
    // hunk — a body line like `---foo` is a removed `--foo`, not the `--- a/<path>`
    // file header (which precedes the first `@@`).
    let mut in_hunk = false;
    for line in diff_text.lines() {
        let colored_line = if line.starts_with("diff --git") {
            in_hunk = false;
            line.bold().to_string()
        } else if line.starts_with("@@") {
            in_hunk = true;
            line.cyan().to_string()
        } else if in_hunk && line.starts_with('-') {
            // A moved removed line → bold magenta (Git's `oldMoved`); else red.
            if color_moved && moved.contains(&normalize_moved_body(&line[1..], moved_ws)) {
                line.magenta().bold().to_string()
            } else {
                line.red().to_string()
            }
        } else if in_hunk && line.starts_with('+') {
            // A moved added line → bold cyan (Git's `newMoved`); else green.
            if color_moved && moved.contains(&normalize_moved_body(&line[1..], moved_ws)) {
                line.cyan().bold().to_string()
            } else {
                line.green().to_string()
            }
        } else {
            line.to_string()
        };

        output.push_str(&colored_line);
        output.push('\n');
    }
    output
}

/// Maximum byte size accepted for `-O <orderfile>` (16 MiB), bounding memory
/// and preventing unbounded reads from special or pathological files.
const MAX_ORDERFILE_BYTES: u64 = 16 * 1024 * 1024;

/// Read and parse an `-O <orderfile>` into ordered glob patterns, matching Git
/// `diffcore-order.c` (`prepare_order`):
/// - `/dev/null` (and `NUL` on Windows) clears ordering (empty pattern list).
/// - Inspects `metadata(path)` first so directories, sockets, and devices fail
///   closed immediately without blocking.
/// - On Unix, accepts both regular files and named pipes (FIFOs, `DFP-11` /
///   `#822`), opening FIFOs in normal blocking read mode so concurrent shell
///   writers (`{ cat order_file >order_fifo & }`) synchronize cleanly without
///   `EAGAIN` or premature EOF, and reading sequentially without seeking.
/// - Enforces a finite byte cap (`MAX_ORDERFILE_BYTES`, 16 MiB).
/// - Splits on `\n`, skipping empty lines and `#`-prefixed comment lines.
pub(super) fn read_orderfile(path: &str) -> Result<Vec<String>, DiffError> {
    #[cfg(unix)]
    if path == "/dev/null" {
        return Ok(Vec::new());
    }
    #[cfg(windows)]
    if path.eq_ignore_ascii_case("NUL") || path == "/dev/null" {
        return Ok(Vec::new());
    }

    use std::io::Read as _;
    let pre_meta = std::fs::metadata(path).map_err(|err| DiffError::OrderfileRead {
        path: path.to_string(),
        detail: err.to_string(),
    })?;
    #[cfg(unix)]
    let is_fifo = {
        use std::os::unix::fs::FileTypeExt as _;
        pre_meta.file_type().is_fifo()
    };
    #[cfg(not(unix))]
    let is_fifo = false;

    if !pre_meta.is_file() && !is_fifo {
        return Err(DiffError::OrderfileRead {
            path: path.to_string(),
            detail: "not a regular file".to_string(),
        });
    }

    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    if !is_fifo {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|err| DiffError::OrderfileRead {
        path: path.to_string(),
        detail: err.to_string(),
    })?;
    let meta = file.metadata().map_err(|err| DiffError::OrderfileRead {
        path: path.to_string(),
        detail: err.to_string(),
    })?;
    #[cfg(unix)]
    let opened_ok = {
        use std::os::unix::fs::FileTypeExt as _;
        meta.is_file() || meta.file_type().is_fifo()
    };
    #[cfg(not(unix))]
    let opened_ok = meta.is_file();
    if !opened_ok {
        return Err(DiffError::OrderfileRead {
            path: path.to_string(),
            detail: "not a regular file".to_string(),
        });
    }
    let mut buf = Vec::new();
    file.take(MAX_ORDERFILE_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|err| DiffError::OrderfileRead {
            path: path.to_string(),
            detail: err.to_string(),
        })?;
    if buf.len() as u64 > MAX_ORDERFILE_BYTES {
        return Err(DiffError::OrderfileRead {
            path: path.to_string(),
            detail: format!("file exceeds {MAX_ORDERFILE_BYTES} bytes"),
        });
    }
    let text = String::from_utf8_lossy(&buf);
    Ok(parse_orderfile_patterns(&text))
}

/// Parse orderfile contents into patterns, matching Git `diffcore-order.c`:
/// lines are split on `\n`, empty lines and `#`-prefixed comments are ignored.
pub(super) fn parse_orderfile_patterns(text: &str) -> Vec<String> {
    text.split('\n')
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_string)
        .collect()
}

/// Total matching-step budget across one `apply_orderfile` invocation so
/// crafted orderfiles with many long wildcard patterns cannot monopolize CPU.
const MAX_ORDERFILE_WORK_BUDGET: usize = 10_000_000;

struct OrderBudget {
    remaining: usize,
    exhausted: bool,
}

impl OrderBudget {
    fn new(limit: usize) -> Self {
        Self {
            remaining: limit,
            exhausted: false,
        }
    }

    fn charge(&mut self, cost: usize) -> bool {
        if self.exhausted || self.remaining < cost {
            self.remaining = 0;
            self.exhausted = true;
            return false;
        }
        self.remaining -= cost;
        true
    }
}

#[derive(Clone, Debug)]
enum OrderAtom {
    Any,
    Literal(char),
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl OrderAtom {
    fn matches(&self, ch: char) -> bool {
        match self {
            Self::Any => true,
            Self::Literal(expected) => ch == *expected,
            Self::Class { negated, ranges } => {
                let in_class = if ranges.len() <= 8 {
                    ranges.iter().any(|&(lo, hi)| lo <= ch && ch <= hi)
                } else {
                    ranges
                        .binary_search_by(|&(lo, hi)| {
                            if ch < lo {
                                std::cmp::Ordering::Greater
                            } else if ch > hi {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        })
                        .is_ok()
                };
                if *negated { !in_class } else { in_class }
            }
        }
    }
}

#[derive(Clone, Debug)]
enum OrderSegment {
    Literal(String),
    Atoms(Vec<OrderAtom>),
}

impl OrderSegment {
    fn from_atoms(atoms: Vec<OrderAtom>) -> Self {
        if atoms
            .iter()
            .all(|atom| matches!(atom, OrderAtom::Literal(_)))
        {
            let mut literal = String::with_capacity(atoms.len());
            for atom in atoms {
                if let OrderAtom::Literal(ch) = atom {
                    literal.push(ch);
                }
            }
            Self::Literal(literal)
        } else {
            Self::Atoms(atoms)
        }
    }
}

#[derive(Clone, Debug)]
enum CompiledOrderPattern {
    NeverMatch,
    MatchAll,
    ExactLiteral(String),
    ExactAtoms(Vec<OrderAtom>),
    Glob {
        leading_star: bool,
        trailing_star: bool,
        segments: Vec<OrderSegment>,
    },
}

/// Parse a single `[...]` character class starting at `pat[open_idx] == '['`.
/// Returns `Some((atom, next_pattern_index))` if properly closed, or `None` if
/// `[` is unclosed (treated as a literal `[`).
fn parse_char_class(pat: &[char], open_idx: usize) -> Option<(OrderAtom, usize)> {
    let mut i = open_idx + 1;
    if i >= pat.len() {
        return None;
    }
    let negated = if pat[i] == '!' || pat[i] == '^' {
        i += 1;
        true
    } else {
        false
    };
    let mut first = true;
    let mut ranges: Vec<(char, char)> = Vec::new();
    while i < pat.len() {
        if !first && pat[i] == ']' {
            ranges.sort_unstable();
            let mut merged: Vec<(char, char)> = Vec::with_capacity(ranges.len());
            for (lo, hi) in ranges {
                if let Some(last) = merged.last_mut()
                    && (lo as u32) <= (last.1 as u32).saturating_add(1)
                {
                    if hi > last.1 {
                        last.1 = hi;
                    }
                } else {
                    merged.push((lo, hi));
                }
            }
            let atom = if !negated
                && merged.len() == 1
                && let Some(&(lo, hi)) = merged.first()
                && lo == hi
            {
                OrderAtom::Literal(lo)
            } else {
                OrderAtom::Class {
                    negated,
                    ranges: merged,
                }
            };
            return Some((atom, i + 1));
        }
        first = false;
        let c1 = if pat[i] == '\\' {
            if i + 1 >= pat.len() {
                return None;
            }
            let escaped = pat[i + 1];
            i += 2;
            escaped
        } else {
            let c = pat[i];
            i += 1;
            c
        };
        if i + 1 < pat.len() && pat[i] == '-' && pat[i + 1] != ']' {
            i += 1;
            let c2 = if pat[i] == '\\' {
                if i + 1 >= pat.len() {
                    return None;
                }
                let escaped = pat[i + 1];
                i += 2;
                escaped
            } else {
                let c = pat[i];
                i += 1;
                c
            };
            if c1 <= c2 {
                ranges.push((c1, c2));
            }
        } else {
            ranges.push((c1, c1));
        }
    }
    None
}

fn strip_prefix_atoms<'a>(
    rem: &'a str,
    atoms: &[OrderAtom],
    budget: &mut OrderBudget,
) -> Option<&'a str> {
    let mut chars = rem.chars();
    for atom in atoms {
        if !budget.charge(1) {
            return None;
        }
        let ch = chars.next()?;
        if !atom.matches(ch) {
            return None;
        }
    }
    Some(chars.as_str())
}

fn strip_suffix_atoms<'a>(
    rem: &'a str,
    atoms: &[OrderAtom],
    budget: &mut OrderBudget,
) -> Option<&'a str> {
    let mut rev_indices = rem.char_indices().rev();
    let mut split_at = rem.len();
    for atom in atoms.iter().rev() {
        if !budget.charge(1) {
            return None;
        }
        let (byte_idx, ch) = rev_indices.next()?;
        if !atom.matches(ch) {
            return None;
        }
        split_at = byte_idx;
    }
    rem.get(..split_at)
}

fn find_middle_atoms<'a>(
    rem: &'a str,
    atoms: &[OrderAtom],
    budget: &mut OrderBudget,
) -> Option<&'a str> {
    let Some((first_atom, rest_atoms)) = atoms.split_first() else {
        return Some(rem);
    };
    let mut iter = rem.char_indices();
    while let Some((_, ch)) = iter.next() {
        if !budget.charge(1) {
            return None;
        }
        if !first_atom.matches(ch) {
            continue;
        }
        let mut probe = iter.as_str().chars();
        let mut matched = true;
        for atom in rest_atoms {
            if !budget.charge(1) {
                return None;
            }
            match probe.next() {
                Some(next_ch) if atom.matches(next_ch) => {}
                _ => {
                    matched = false;
                    break;
                }
            }
        }
        if matched {
            return Some(probe.as_str());
        }
    }
    None
}

impl CompiledOrderPattern {
    fn compile(pattern: &str) -> Self {
        let pat: Vec<char> = pattern.chars().collect();
        let mut pi = 0usize;
        let mut saw_star = false;
        let mut leading_star = false;
        let mut trailing_star = false;
        let mut segments: Vec<OrderSegment> = Vec::new();
        let mut current: Vec<OrderAtom> = Vec::new();

        while pi < pat.len() {
            match pat[pi] {
                '*' => {
                    while pi < pat.len() && pat[pi] == '*' {
                        pi += 1;
                    }
                    if !saw_star && current.is_empty() && segments.is_empty() {
                        leading_star = true;
                    }
                    saw_star = true;
                    if !current.is_empty() {
                        segments.push(OrderSegment::from_atoms(std::mem::take(&mut current)));
                    }
                    if pi == pat.len() {
                        trailing_star = true;
                    }
                }
                '?' => {
                    current.push(OrderAtom::Any);
                    pi += 1;
                }
                '\\' => {
                    if pi + 1 >= pat.len() {
                        return Self::NeverMatch;
                    }
                    current.push(OrderAtom::Literal(pat[pi + 1]));
                    pi += 2;
                }
                '[' => {
                    if let Some((atom, next_pi)) = parse_char_class(&pat, pi) {
                        current.push(atom);
                        pi = next_pi;
                    } else {
                        current.push(OrderAtom::Literal('['));
                        pi += 1;
                    }
                }
                ch => {
                    current.push(OrderAtom::Literal(ch));
                    pi += 1;
                }
            }
        }

        if !current.is_empty() {
            segments.push(OrderSegment::from_atoms(current));
        }

        if !saw_star {
            return match segments.into_iter().next() {
                None => Self::ExactLiteral(String::new()),
                Some(OrderSegment::Literal(lit)) => Self::ExactLiteral(lit),
                Some(OrderSegment::Atoms(atoms)) => Self::ExactAtoms(atoms),
            };
        }

        if segments.is_empty() {
            Self::MatchAll
        } else {
            Self::Glob {
                leading_star,
                trailing_star,
                segments,
            }
        }
    }

    fn matches(&self, text: &str, budget: &mut OrderBudget) -> bool {
        match self {
            Self::NeverMatch => false,
            Self::MatchAll => budget.charge(1),
            Self::ExactLiteral(lit) => {
                budget.charge(lit.len().min(text.len()).max(1)) && text == lit
            }
            Self::ExactAtoms(atoms) => {
                matches!(strip_prefix_atoms(text, atoms, budget), Some(""))
            }
            Self::Glob {
                leading_star,
                trailing_star,
                segments,
            } => {
                let mut rem = text;
                let mut segs = segments.as_slice();

                if !leading_star {
                    let Some((first, rest)) = segs.split_first() else {
                        return false;
                    };
                    segs = rest;
                    match first {
                        OrderSegment::Literal(lit) => {
                            if !budget.charge(lit.len().max(1)) {
                                return false;
                            }
                            let Some(next) = rem.strip_prefix(lit.as_str()) else {
                                return false;
                            };
                            rem = next;
                        }
                        OrderSegment::Atoms(atoms) => {
                            let Some(next) = strip_prefix_atoms(rem, atoms, budget) else {
                                return false;
                            };
                            rem = next;
                        }
                    }
                }

                if !trailing_star {
                    let Some((last, rest)) = segs.split_last() else {
                        return false;
                    };
                    segs = rest;
                    match last {
                        OrderSegment::Literal(lit) => {
                            if !budget.charge(lit.len().max(1)) {
                                return false;
                            }
                            let Some(next) = rem.strip_suffix(lit.as_str()) else {
                                return false;
                            };
                            rem = next;
                        }
                        OrderSegment::Atoms(atoms) => {
                            let Some(next) = strip_suffix_atoms(rem, atoms, budget) else {
                                return false;
                            };
                            rem = next;
                        }
                    }
                }

                for seg in segs {
                    match seg {
                        OrderSegment::Literal(lit) => {
                            if !budget.charge(1) {
                                return false;
                            }
                            match rem.find(lit.as_str()) {
                                Some(pos) => {
                                    let consumed = pos.saturating_add(lit.len());
                                    if !budget.charge(consumed) {
                                        return false;
                                    }
                                    let Some(next) = rem.get(consumed..) else {
                                        return false;
                                    };
                                    rem = next;
                                }
                                None => {
                                    let _ = budget.charge(rem.len());
                                    return false;
                                }
                            }
                        }
                        OrderSegment::Atoms(atoms) => {
                            let Some(next) = find_middle_atoms(rem, atoms, budget) else {
                                return false;
                            };
                            rem = next;
                        }
                    }
                }
                true
            }
        }
    }
}

struct CompiledOrderIndex {
    pattern_count: usize,
    exact_literals: HashMap<String, usize>,
    wildcards: Vec<(usize, CompiledOrderPattern)>,
}

impl CompiledOrderIndex {
    fn compile(patterns: &[String]) -> Self {
        let mut exact_literals = HashMap::new();
        let mut wildcards = Vec::new();
        for (idx, pattern) in patterns.iter().enumerate() {
            match CompiledOrderPattern::compile(pattern) {
                CompiledOrderPattern::NeverMatch => {}
                CompiledOrderPattern::ExactLiteral(lit) => {
                    exact_literals.entry(lit).or_insert(idx);
                }
                other => wildcards.push((idx, other)),
            }
        }
        Self {
            pattern_count: patterns.len(),
            exact_literals,
            wildcards,
        }
    }

    /// Return `Some(bucket)` when all candidate patterns were evaluated within
    /// `budget`, or `None` if `budget` was exhausted (never returning a
    /// partial or potentially incorrect bucket).
    fn match_index(&self, path: &str, budget: &mut OrderBudget) -> Option<usize> {
        let mut best = self.pattern_count;
        if !self.exact_literals.is_empty() {
            let mut candidate = path;
            while !candidate.is_empty() {
                // Charge the full candidate byte length before hashing/scanning
                // it so deeply nested long paths cannot bypass the CPU budget.
                if !budget.charge(candidate.len().max(1)) {
                    return None;
                }
                if let Some(&idx) = self.exact_literals.get(candidate)
                    && idx < best
                {
                    best = idx;
                }
                match candidate.rfind('/') {
                    Some(pos) => candidate = &candidate[..pos],
                    None => break,
                }
            }
        }

        for (idx, pattern) in &self.wildcards {
            if *idx >= best {
                break;
            }
            if budget.exhausted {
                return None;
            }
            let mut candidate = path;
            while !candidate.is_empty() {
                let matched = pattern.matches(candidate, budget);
                if budget.exhausted {
                    return None;
                }
                if matched {
                    return Some(*idx);
                }
                match candidate.rfind('/') {
                    Some(pos) => candidate = &candidate[..pos],
                    None => break,
                }
            }
        }
        Some(best)
    }
}

/// Git `wildmatch(pattern, text, 0)` (no `WM_PATHNAME`, so `*` and `?` match
/// `/`), compiled into `*`-separated segments for linear literal search and
/// bounded iterative matching without exponential backtracking.
#[cfg(test)]
pub(super) fn wildmatch_order(pattern: &str, text: &str) -> bool {
    let mut budget = OrderBudget::new(MAX_ORDERFILE_WORK_BUDGET);
    CompiledOrderPattern::compile(pattern).matches(text, &mut budget) && !budget.exhausted
}

/// Return the 0-based orderfile bucket for `path` (or `patterns.len()` if
/// unmatched), mirroring Git `diffcore-order.c::match_order`: tries the full
/// path and then each parent directory prefix against each pattern in order.
#[cfg(test)]
pub(super) fn orderfile_match_index(patterns: &[String], path: &str) -> usize {
    let mut budget = OrderBudget::new(MAX_ORDERFILE_WORK_BUDGET);
    CompiledOrderIndex::compile(patterns)
        .match_index(path, &mut budget)
        .unwrap_or(patterns.len())
}

/// Stably sort `result.files` according to `-O <orderfile>` patterns; files
/// matching no pattern appear last in their original order. Returns an error
/// without mutating `result.files` if the CPU work budget is exhausted.
pub(super) fn apply_orderfile(
    result: &mut DiffOutput,
    patterns: &[String],
) -> Result<(), DiffError> {
    apply_orderfile_with_budget(result, patterns, MAX_ORDERFILE_WORK_BUDGET)
}

fn apply_orderfile_with_budget(
    result: &mut DiffOutput,
    patterns: &[String],
    budget_limit: usize,
) -> Result<(), DiffError> {
    if patterns.is_empty() || result.files.len() <= 1 {
        return Ok(());
    }
    let compiled = CompiledOrderIndex::compile(patterns);
    let mut budget = OrderBudget::new(budget_limit);
    // Precompute every file's order bucket once (O(F)) before mutating
    // `result.files`; if the CPU work budget is exhausted, fail closed and
    // leave the original file order untouched.
    let mut buckets: Vec<usize> = Vec::with_capacity(result.files.len());
    for file in &result.files {
        let Some(bucket) = compiled.match_index(&file.path, &mut budget) else {
            return Err(DiffError::OrderfileBudgetExceeded(budget_limit));
        };
        buckets.push(bucket);
    }
    let mut keyed: Vec<(usize, usize, DiffFileStat)> = result
        .files
        .drain(..)
        .zip(buckets)
        .enumerate()
        .map(|(orig_idx, (file, bucket))| (bucket, orig_idx, file))
        .collect();
    keyed.sort_unstable_by_key(|(bucket, orig_idx, _)| (*bucket, *orig_idx));
    result.files = keyed.into_iter().map(|(_, _, file)| file).collect();
    Ok(())
}

/// Apply `--rotate-to=<file>` or `--skip-to=<file>` (matching Git
/// `diffcore-rotate.c`). No-op when `result.files` is empty; rejects an absent
/// target path with `DiffError::RotateSkipTargetNotFound` (`LBR-CLI-002`).
pub(super) fn apply_rotate_or_skip(
    args: &DiffArgs,
    result: &mut DiffOutput,
) -> Result<(), DiffError> {
    let (target, skip) = if let Some(path) = args.skip_to.as_deref() {
        (path, true)
    } else if let Some(path) = args.rotate_to.as_deref() {
        (path, false)
    } else {
        return Ok(());
    };
    if result.files.is_empty() {
        return Ok(());
    }
    let Some(pos) = result.files.iter().position(|file| file.path == target) else {
        return Err(DiffError::RotateSkipTargetNotFound(target.to_string()));
    };
    if skip {
        result.files.drain(..pos);
        refresh_diff_totals(result);
    } else {
        result.files.rotate_left(pos);
    }
    Ok(())
}

#[cfg(test)]
mod order_tests {
    use std::time::{Duration, Instant};

    use super::{
        DiffFileStat, DiffOutput, apply_orderfile, apply_orderfile_with_budget,
        orderfile_match_index, parse_orderfile_patterns, read_orderfile, wildmatch_order,
    };

    fn dummy_diff_output(paths: &[&str]) -> DiffOutput {
        let files = paths
            .iter()
            .map(|path| DiffFileStat {
                path: (*path).to_string(),
                status: "modified".to_string(),
                insertions: 1,
                deletions: 0,
                hunks: Vec::new(),
                raw_diff: String::new(),
                rename_from: None,
                similarity: None,
                rewrite_dissimilarity: None,
                binary: None,
                check_trailing_blank_start: None,
                check_old_trailing_blank_start: None,
                no_index_old_path: None,
                old_id: None,
                new_id: None,
                old_mode: None,
                new_mode: None,
                patch_omitted: false,
                omitted_reason: None,
                combined_parents: None,
                unmerged: false,
            })
            .collect::<Vec<_>>();
        let files_changed = files.len();
        DiffOutput {
            old_ref: String::new(),
            new_ref: String::new(),
            files,
            total_insertions: files_changed,
            total_deletions: 0,
            files_changed,
            files_omitted: 0,
            external_diff_applied: false,
            binary_patch: false,
        }
    }

    #[test]
    fn orderfile_patterns_skip_comments_and_blanks_and_match_wildcards() {
        let patterns =
            parse_orderfile_patterns("# header comment\n\n\\#hash.txt\nsub\n*Makefile\n*.txt\n");
        assert_eq!(patterns, vec!["\\#hash.txt", "sub", "*Makefile", "*.txt"]);
        assert_eq!(orderfile_match_index(&patterns, "#hash.txt"), 0);
        assert_eq!(orderfile_match_index(&patterns, "sub/deep/foo.rs"), 1);
        assert_eq!(orderfile_match_index(&patterns, "c/Makefile"), 2);
        assert_eq!(orderfile_match_index(&patterns, "d.txt"), 3);
        assert_eq!(orderfile_match_index(&patterns, "a.h"), 4);
    }

    #[test]
    fn wildmatch_order_handles_classes_escapes_and_slashes() {
        assert!(wildmatch_order("*Makefile", "c/Makefile"));
        assert!(wildmatch_order("*.[ch]", "a.h"));
        assert!(wildmatch_order("*.[ch]", "b.c"));
        assert!(!wildmatch_order("*.[ch]", "d.txt"));
        assert!(wildmatch_order("*.[!c]", "a.h"));
        assert!(!wildmatch_order("*.[!c]", "b.c"));
        assert!(wildmatch_order("a?c", "a/c"));
        assert!(wildmatch_order("\\*lit", "*lit"));
        assert!(!wildmatch_order("\\*lit", "xlit"));
        assert!(wildmatch_order("[a", "[a"));
        assert!(!wildmatch_order("a\\", "a"));
        assert!(wildmatch_order("[]a]", "]"));
        assert!(wildmatch_order("[a-]", "-"));
        assert!(!wildmatch_order("[z-a]", "m"));
        assert!(wildmatch_order("[!z-a]", "m"));
        assert!(!wildmatch_order("a*a", "a"));
        assert!(wildmatch_order("a*a", "aa"));
        assert!(wildmatch_order("*a*b", "aab"));
        assert!(!wildmatch_order("*a*b", "ba"));
        assert!(wildmatch_order("a*b*c", "axbxc"));
        assert!(!wildmatch_order("a*b*c", "ac"));
    }

    #[test]
    fn apply_orderfile_handles_adversarial_multi_star_pattern_within_budget() {
        let long_a = "a".repeat(200);
        let match_path = format!("{long_a}b");
        let patterns = vec![
            "*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b".to_string(),
            "*a*a*a*a*a*a*a*a*a*a*a*a*a*a*a*b*".to_string(),
            "first.txt".to_string(),
        ];
        let mut output = dummy_diff_output(&[&long_a, "first.txt", "z.rs", &match_path]);

        let started = Instant::now();
        apply_orderfile(&mut output, &patterns).expect("adversarial multi-star within budget");
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "adversarial multi-star apply_orderfile took {elapsed:?} (expected < 50ms)"
        );
        let ordered: Vec<&str> = output.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            ordered,
            vec![match_path.as_str(), "first.txt", &long_a, "z.rs"]
        );

        let mut budgeted_output = dummy_diff_output(&[&long_a, "first.txt", "z.rs", &match_path]);
        apply_orderfile_with_budget(&mut budgeted_output, &patterns, 2_000)
            .expect("adversarial multi-star must stay within 2000-unit deterministic work budget");
        let budgeted_ordered: Vec<&str> = budgeted_output
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(
            budgeted_ordered,
            vec![match_path.as_str(), "first.txt", &long_a, "z.rs"]
        );
    }

    #[test]
    fn apply_orderfile_precomputes_keys_and_fails_closed_on_budget_cap() {
        let patterns = vec!["sub".to_string(), "*.h".to_string(), "Makefile".to_string()];
        let mut output = dummy_diff_output(&[
            "z_unmatched.rs",
            "Makefile",
            "a_unmatched.rs",
            "foo.h",
            "sub/nested/Makefile",
        ]);
        apply_orderfile(&mut output, &patterns).expect("orderfile within budget");
        let ordered: Vec<&str> = output.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(
            ordered,
            vec![
                "sub/nested/Makefile",
                "foo.h",
                "Makefile",
                "z_unmatched.rs",
                "a_unmatched.rs",
            ]
        );

        // Tight budget fails closed with explicit OrderfileBudgetExceeded and
        // leaves the original file order completely untouched (never silently
        // mis-ordering valid matches to the end).
        let mut capped = dummy_diff_output(&["alpha.c", "beta.h", "gamma.h"]);
        let err = apply_orderfile_with_budget(&mut capped, &["*.h".to_string()], 1)
            .expect_err("exhausted orderfile budget must fail closed");
        assert!(
            matches!(err, super::DiffError::OrderfileBudgetExceeded(1)),
            "expected OrderfileBudgetExceeded(1), got {err:?}"
        );
        let untouched: Vec<&str> = capped.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(untouched, vec!["alpha.c", "beta.h", "gamma.h"]);

        // Exact-literal lookups charge candidate byte length per prefix, so
        // deeply nested long paths fail closed under a tight budget instead of
        // rehashing megabytes for a handful of budget units.
        let deep_a = format!("{}leaf_a.txt", "segment_long/".repeat(40));
        let deep_b = format!("{}leaf_b.txt", "segment_long/".repeat(40));
        let mut exact_capped = dummy_diff_output(&[&deep_a, &deep_b]);
        let exact_err =
            apply_orderfile_with_budget(&mut exact_capped, &["Makefile".to_string()], 500)
                .expect_err("long nested paths must exhaust tight exact-literal budget");
        assert!(
            matches!(exact_err, super::DiffError::OrderfileBudgetExceeded(500)),
            "expected OrderfileBudgetExceeded(500), got {exact_err:?}"
        );
        let exact_untouched: Vec<&str> =
            exact_capped.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(exact_untouched, vec![deep_a.as_str(), deep_b.as_str()]);
    }

    #[cfg(unix)]
    #[test]
    fn read_orderfile_reads_fifo_and_rejects_directory_without_blocking() {
        use std::io::Write as _;

        let dir = tempfile::tempdir().unwrap();
        let dir_err = read_orderfile(&dir.path().to_string_lossy()).unwrap_err();
        assert!(
            matches!(dir_err, super::DiffError::OrderfileRead { .. }),
            "expected OrderfileRead error for directory, got {dir_err:?}"
        );

        let fifo = dir.path().join("order.fifo");
        let c_path = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path with mode 0600.
        let rc = unsafe { libc::mkfifo(c_path.as_ptr(), 0o600) };
        assert_eq!(rc, 0, "mkfifo should succeed");

        let fifo_writer_path = fifo.clone();
        let writer = std::thread::spawn(move || {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&fifo_writer_path)
                .unwrap();
            file.write_all(b"# comment\n*.h\n*.c\n").unwrap();
        });
        let patterns = read_orderfile(&fifo.to_string_lossy()).expect("FIFO read should succeed");
        writer.join().unwrap();
        assert_eq!(patterns, vec!["*.h".to_string(), "*.c".to_string()]);
    }
}

#[cfg(test)]
mod zebra_tests {
    use std::time::{Duration, Instant};

    use super::{
        ColorMovedMode, DiffLineKind, FlatDiffLine, MAX_ZEBRA_INDENT_CANDIDATES,
        MAX_ZEBRA_INDENT_SCAN, MoveTag, compute_move_tags,
        compute_move_tags_zebra_indent_with_work, options::ColorMovedWs,
    };

    const MAX_ZEBRA_LINEAR_TEST_BUDGET: Duration = Duration::from_millis(750);

    fn build_periodic_indent_lines(pairs: usize) -> Vec<FlatDiffLine<'static>> {
        let old_a = "-\talpha periodic moved line with alnum";
        let old_b = "-\tbeta periodic moved line with alnum";
        let new_a = "+\t\talpha periodic moved line with alnum";
        let new_b = "+\t\tbeta periodic moved line with alnum";

        let mut flat = Vec::with_capacity(pairs * 4 + 1);
        for i in 0..pairs {
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: old_a,
                kind: DiffLineKind::Old,
                old_lineno: i * 2 + 1,
                new_lineno: 0,
            });
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: old_b,
                kind: DiffLineKind::Old,
                old_lineno: i * 2 + 2,
                new_lineno: 0,
            });
        }
        flat.push(FlatDiffLine {
            file_idx: 0,
            raw: " context anchor",
            kind: DiffLineKind::Context,
            old_lineno: pairs * 2 + 1,
            new_lineno: 1,
        });
        for i in 0..pairs {
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: new_a,
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: new_b,
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 3,
            });
        }
        flat
    }

    #[test]
    fn compute_move_tags_zebra_handles_large_repeated_lines_linearly() {
        let n = 5_000usize;
        let old_raw = "-\trepeated moved line with plenty of alnum characters";
        let new_raw = "+\trepeated moved line with plenty of alnum characters";
        let new_indented_raw = "+\t\trepeated moved line with plenty of alnum characters";

        let mut flat_exact = Vec::with_capacity(n * 2 + 1);
        for i in 0..n {
            flat_exact.push(FlatDiffLine {
                file_idx: 0,
                raw: old_raw,
                kind: DiffLineKind::Old,
                old_lineno: i + 1,
                new_lineno: 0,
            });
        }
        flat_exact.push(FlatDiffLine {
            file_idx: 0,
            raw: " separator context line",
            kind: DiffLineKind::Context,
            old_lineno: n + 1,
            new_lineno: 1,
        });
        for i in 0..n {
            flat_exact.push(FlatDiffLine {
                file_idx: 0,
                raw: new_raw,
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i + 2,
            });
        }

        let started = Instant::now();
        let tags_exact =
            compute_move_tags(&flat_exact, ColorMovedMode::Zebra, ColorMovedWs::default());
        let elapsed_exact = started.elapsed();
        assert!(
            elapsed_exact < MAX_ZEBRA_LINEAR_TEST_BUDGET,
            "exact zebra on {n} repeated lines took {elapsed_exact:?} (expected < {MAX_ZEBRA_LINEAR_TEST_BUDGET:?})"
        );
        assert!(tags_exact[..n].iter().all(|&t| t == MoveTag::OldMoved));
        assert_eq!(tags_exact[n], MoveTag::None);
        assert!(tags_exact[n + 1..].iter().all(|&t| t == MoveTag::NewMoved));

        let mut flat_indent = flat_exact;
        for line in &mut flat_indent[n + 1..] {
            line.raw = new_indented_raw;
        }
        let started = Instant::now();
        let tags_indent = compute_move_tags(
            &flat_indent,
            ColorMovedMode::Zebra,
            ColorMovedWs {
                allow_indentation_change: true,
                ..Default::default()
            },
        );
        let elapsed_indent = started.elapsed();
        assert!(
            elapsed_indent < MAX_ZEBRA_LINEAR_TEST_BUDGET,
            "allow-indentation-change zebra on {n} repeated lines took {elapsed_indent:?} (expected < {MAX_ZEBRA_LINEAR_TEST_BUDGET:?})"
        );
        assert!(tags_indent[..n].iter().all(|&t| t == MoveTag::OldMoved));
        assert_eq!(tags_indent[n], MoveTag::None);
        assert!(tags_indent[n + 1..].iter().all(|&t| t == MoveTag::NewMoved));

        let (tracked_tags, work_steps) =
            compute_move_tags_zebra_indent_with_work(&flat_indent, true);
        assert_eq!(tracked_tags, tags_indent);
        assert!(
            work_steps <= flat_indent.len() * 2 + 16,
            "repeated lines degraded past O(n) work bound: {work_steps} steps for {} lines",
            flat_indent.len()
        );
    }

    #[test]
    fn compute_move_tags_zebra_handles_periodic_blocks_within_linear_bound() {
        let pairs = 2_000usize;
        let flat = build_periodic_indent_lines(pairs);

        let started = Instant::now();
        let tags = compute_move_tags(
            &flat,
            ColorMovedMode::Zebra,
            ColorMovedWs {
                allow_indentation_change: true,
                ..Default::default()
            },
        );
        let elapsed = started.elapsed();
        assert!(
            elapsed < MAX_ZEBRA_LINEAR_TEST_BUDGET,
            "allow-indentation-change zebra on {} periodic lines took {elapsed:?} (expected < {MAX_ZEBRA_LINEAR_TEST_BUDGET:?})",
            pairs * 4
        );
        assert!(tags[..pairs * 2].iter().all(|&t| t == MoveTag::OldMoved));
        assert_eq!(tags[pairs * 2], MoveTag::None);
        assert!(
            tags[pairs * 2 + 1..]
                .iter()
                .all(|&t| t == MoveTag::NewMoved)
        );

        let (tracked_large, steps_large) = compute_move_tags_zebra_indent_with_work(&flat, true);
        assert_eq!(tracked_large, tags);
        let max_linear_steps = flat.len() * MAX_ZEBRA_INDENT_CANDIDATES + MAX_ZEBRA_INDENT_SCAN * 2;
        assert!(
            steps_large <= max_linear_steps,
            "periodic block matching exceeded O(n * MAX_ZEBRA_INDENT_CANDIDATES) step bound: {steps_large} > {max_linear_steps}"
        );

        let pairs_small = 500usize;
        let flat_small = build_periodic_indent_lines(pairs_small);
        let (_, steps_small) = compute_move_tags_zebra_indent_with_work(&flat_small, true);
        let step_delta = steps_large.saturating_sub(steps_small);
        let line_delta = flat.len().saturating_sub(flat_small.len());
        let max_marginal_steps =
            line_delta * MAX_ZEBRA_INDENT_CANDIDATES + MAX_ZEBRA_INDENT_SCAN * 2;
        assert!(
            steps_large > steps_small && step_delta <= max_marginal_steps,
            "4x larger periodic fixture scaled super-linearly: small={steps_small}, large={steps_large}, step_delta={step_delta}, limit={max_marginal_steps}"
        );
    }

    #[test]
    fn compute_move_tags_zebra_indent_preserves_empty_wildcard_and_incompatible_ws_semantics() {
        let ws_allow = ColorMovedWs {
            allow_indentation_change: true,
            ..Default::default()
        };

        // 1. Truly empty lines (`-` / `+`) emit wildcard delta and keep block continuity.
        let with_empty = vec![
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tfirst block line with enough alnum",
                kind: DiffLineKind::Old,
                old_lineno: 1,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-",
                kind: DiffLineKind::Old,
                old_lineno: 2,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tsecond block line",
                kind: DiffLineKind::Old,
                old_lineno: 3,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: " context",
                kind: DiffLineKind::Context,
                old_lineno: 4,
                new_lineno: 1,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\tfirst block line with enough alnum",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 2,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 3,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\tsecond block line",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 4,
            },
        ];
        assert_eq!(
            compute_move_tags(&with_empty, ColorMovedMode::Zebra, ws_allow),
            vec![
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::None,
                MoveTag::NewMoved,
                MoveTag::NewMoved,
                MoveTag::NewMoved,
            ]
        );

        // 2. A whitespace-only line (`-  `) matched against an empty line (`+`) produces a concrete
        //    indentation delta (`CurrentLonger("  ")`), not a wildcard delta, so it splits a `\t`
        //    indentation-delta block rather than merging as wildcard.
        let with_ws_only = vec![
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tfirst block line with enough alnum",
                kind: DiffLineKind::Old,
                old_lineno: 1,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-  ",
                kind: DiffLineKind::Old,
                old_lineno: 2,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tsecond block line with enough alnum",
                kind: DiffLineKind::Old,
                old_lineno: 3,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: " context",
                kind: DiffLineKind::Context,
                old_lineno: 4,
                new_lineno: 1,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\tfirst block line with enough alnum",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 2,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 3,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\tsecond block line with enough alnum",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 4,
            },
        ];
        assert_eq!(
            compute_move_tags(&with_ws_only, ColorMovedMode::Zebra, ws_allow),
            vec![
                MoveTag::OldMoved,
                MoveTag::None,
                MoveTag::OldMoved,
                MoveTag::None,
                MoveTag::NewMoved,
                MoveTag::None,
                MoveTag::NewMoved,
            ]
        );

        // 3. Incompatible tab vs spaces indentation (`-\t...` vs `+  ...`) must not match.
        let incompatible = vec![
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tincompatible indent line one",
                kind: DiffLineKind::Old,
                old_lineno: 1,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tincompatible indent line two",
                kind: DiffLineKind::Old,
                old_lineno: 2,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: " context",
                kind: DiffLineKind::Context,
                old_lineno: 3,
                new_lineno: 1,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+  incompatible indent line one",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 2,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+  incompatible indent line two",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 3,
            },
        ];
        assert!(
            compute_move_tags(&incompatible, ColorMovedMode::Zebra, ws_allow)
                .into_iter()
                .all(|t| t == MoveTag::None)
        );
    }

    #[test]
    fn compute_move_tags_zebra_indent_matches_compatible_run_beyond_scan_cap() {
        let ws_allow = ColorMovedWs {
            allow_indentation_change: true,
            ..Default::default()
        };

        // Subcase A: 600 runs of incompatible `"  "` indentation followed by a compatible `"\t"`
        // run at #601 on the New side must still match the Old `"\t\t"` block symmetrically.
        let mut repeated_incompat = Vec::with_capacity(600 * 2 + 4);
        repeated_incompat.push(FlatDiffLine {
            file_idx: 0,
            raw: "-\t\tshared line with enough alnum",
            kind: DiffLineKind::Old,
            old_lineno: 1,
            new_lineno: 0,
        });
        repeated_incompat.push(FlatDiffLine {
            file_idx: 0,
            raw: " anchor",
            kind: DiffLineKind::Context,
            old_lineno: 2,
            new_lineno: 1,
        });
        for i in 0..600usize {
            repeated_incompat.push(FlatDiffLine {
                file_idx: 0,
                raw: "+  shared line with enough alnum",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            repeated_incompat.push(FlatDiffLine {
                file_idx: 0,
                raw: " sep",
                kind: DiffLineKind::Context,
                old_lineno: i + 3,
                new_lineno: i * 2 + 3,
            });
        }
        repeated_incompat.push(FlatDiffLine {
            file_idx: 0,
            raw: "+\tshared line with enough alnum",
            kind: DiffLineKind::New,
            old_lineno: 0,
            new_lineno: 1202,
        });
        let tags_a = compute_move_tags(&repeated_incompat, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_a[0], MoveTag::OldMoved);
        assert!(
            tags_a[1..repeated_incompat.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_a[repeated_incompat.len() - 1], MoveTag::NewMoved);

        // Subcase B: 600 *distinct* space-only indentation groups followed by a compatible `"\t"`
        // group at #601 must still be found via suffix fallback in `WsRunIndex`.
        let distinct_raws: Vec<String> = (1..=600)
            .map(|k| format!("+{}shared line with enough alnum", " ".repeat(k)))
            .collect();
        let mut distinct_incompat = Vec::with_capacity(600 * 2 + 4);
        distinct_incompat.push(FlatDiffLine {
            file_idx: 0,
            raw: "-\t\tshared line with enough alnum",
            kind: DiffLineKind::Old,
            old_lineno: 1,
            new_lineno: 0,
        });
        distinct_incompat.push(FlatDiffLine {
            file_idx: 0,
            raw: " anchor",
            kind: DiffLineKind::Context,
            old_lineno: 2,
            new_lineno: 1,
        });
        for (i, raw) in distinct_raws.iter().enumerate() {
            distinct_incompat.push(FlatDiffLine {
                file_idx: 0,
                raw: raw.as_str(),
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            distinct_incompat.push(FlatDiffLine {
                file_idx: 0,
                raw: " sep",
                kind: DiffLineKind::Context,
                old_lineno: i + 3,
                new_lineno: i * 2 + 3,
            });
        }
        distinct_incompat.push(FlatDiffLine {
            file_idx: 0,
            raw: "+\tshared line with enough alnum",
            kind: DiffLineKind::New,
            old_lineno: 0,
            new_lineno: 1202,
        });
        let tags_b = compute_move_tags(&distinct_incompat, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_b[0], MoveTag::OldMoved);
        assert!(
            tags_b[1..distinct_incompat.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_b[distinct_incompat.len() - 1], MoveTag::NewMoved);

        // Subcase C1 (`MatchLonger` reversed direction): Old `"\t"` must match compatible New
        // `"\t\t"` sitting after 600 distinct incompatible `" ".repeat(k)` groups via `suffix_trie`.
        let mut match_longer_rev = Vec::with_capacity(600 * 2 + 4);
        match_longer_rev.push(FlatDiffLine {
            file_idx: 0,
            raw: "-\tshared line with enough alnum",
            kind: DiffLineKind::Old,
            old_lineno: 1,
            new_lineno: 0,
        });
        match_longer_rev.push(FlatDiffLine {
            file_idx: 0,
            raw: " anchor",
            kind: DiffLineKind::Context,
            old_lineno: 2,
            new_lineno: 1,
        });
        for (i, raw) in distinct_raws.iter().enumerate() {
            match_longer_rev.push(FlatDiffLine {
                file_idx: 0,
                raw: raw.as_str(),
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            match_longer_rev.push(FlatDiffLine {
                file_idx: 0,
                raw: " sep",
                kind: DiffLineKind::Context,
                old_lineno: i + 3,
                new_lineno: i * 2 + 3,
            });
        }
        match_longer_rev.push(FlatDiffLine {
            file_idx: 0,
            raw: "+\t\tshared line with enough alnum",
            kind: DiffLineKind::New,
            old_lineno: 0,
            new_lineno: 1202,
        });
        let tags_c1 = compute_move_tags(&match_longer_rev, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_c1[0], MoveTag::OldMoved);
        assert!(
            tags_c1[1..match_longer_rev.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_c1[match_longer_rev.len() - 1], MoveTag::NewMoved);

        // Subcase C2 (`MatchLonger` with identical trailing byte `'\t'`): Old `"  \t"` must match
        // New `"   \t"` sitting behind 600 distinct `"\t".repeat(k + 1)` groups.
        let tab_incompat_raws: Vec<String> = (1..=600)
            .map(|k| format!("+{}shared line with enough alnum", "\t".repeat(k + 1)))
            .collect();
        let mut match_longer_same_tail = Vec::with_capacity(600 * 2 + 4);
        match_longer_same_tail.push(FlatDiffLine {
            file_idx: 0,
            raw: "-  \tshared line with enough alnum",
            kind: DiffLineKind::Old,
            old_lineno: 1,
            new_lineno: 0,
        });
        match_longer_same_tail.push(FlatDiffLine {
            file_idx: 0,
            raw: " anchor",
            kind: DiffLineKind::Context,
            old_lineno: 2,
            new_lineno: 1,
        });
        for (i, raw) in tab_incompat_raws.iter().enumerate() {
            match_longer_same_tail.push(FlatDiffLine {
                file_idx: 0,
                raw: raw.as_str(),
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            match_longer_same_tail.push(FlatDiffLine {
                file_idx: 0,
                raw: " sep",
                kind: DiffLineKind::Context,
                old_lineno: i + 3,
                new_lineno: i * 2 + 3,
            });
        }
        match_longer_same_tail.push(FlatDiffLine {
            file_idx: 0,
            raw: "+   \tshared line with enough alnum",
            kind: DiffLineKind::New,
            old_lineno: 0,
            new_lineno: 1202,
        });
        let tags_c2 = compute_move_tags(&match_longer_same_tail, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_c2[0], MoveTag::OldMoved);
        assert!(
            tags_c2[1..match_longer_same_tail.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_c2[match_longer_same_tail.len() - 1], MoveTag::NewMoved);

        // Subcase D1 (`cur.ws.len() == 512`, `mat.ws.len() == 513` `MatchLonger`) and
        // Subcase D2 (`520 <-> 521` in both directions) must work without any depth cap.
        let deep_tab_raws: Vec<String> = (1..=600)
            .map(|k| format!("+{}shared line with enough alnum", "\t".repeat(k)))
            .collect();
        let old_d1 = format!("-{}shared line with enough alnum", " ".repeat(512));
        let new_d1 = format!("+{}shared line with enough alnum", " ".repeat(513));
        let mut fixture_d1 = Vec::with_capacity(600 * 2 + 4);
        fixture_d1.push(FlatDiffLine {
            file_idx: 0,
            raw: old_d1.as_str(),
            kind: DiffLineKind::Old,
            old_lineno: 1,
            new_lineno: 0,
        });
        fixture_d1.push(FlatDiffLine {
            file_idx: 0,
            raw: " anchor",
            kind: DiffLineKind::Context,
            old_lineno: 2,
            new_lineno: 1,
        });
        for (i, raw) in deep_tab_raws.iter().enumerate() {
            fixture_d1.push(FlatDiffLine {
                file_idx: 0,
                raw: raw.as_str(),
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            fixture_d1.push(FlatDiffLine {
                file_idx: 0,
                raw: " sep",
                kind: DiffLineKind::Context,
                old_lineno: i + 3,
                new_lineno: i * 2 + 3,
            });
        }
        fixture_d1.push(FlatDiffLine {
            file_idx: 0,
            raw: new_d1.as_str(),
            kind: DiffLineKind::New,
            old_lineno: 0,
            new_lineno: 1202,
        });
        let tags_d1 = compute_move_tags(&fixture_d1, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_d1[0], MoveTag::OldMoved);
        assert!(
            tags_d1[1..fixture_d1.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_d1[fixture_d1.len() - 1], MoveTag::NewMoved);

        let old_d2_match = format!("-{}shared line with enough alnum", " ".repeat(520));
        let new_d2_match = format!("+{}shared line with enough alnum", " ".repeat(521));
        fixture_d1[0].raw = old_d2_match.as_str();
        fixture_d1.last_mut().expect("last line").raw = new_d2_match.as_str();
        let tags_d2_match = compute_move_tags(&fixture_d1, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_d2_match[0], MoveTag::OldMoved);
        assert!(
            tags_d2_match[1..fixture_d1.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_d2_match[fixture_d1.len() - 1], MoveTag::NewMoved);

        let old_d2_cur = format!("-{}shared line with enough alnum", " ".repeat(521));
        let new_d2_cur = format!("+{}shared line with enough alnum", " ".repeat(520));
        fixture_d1[0].raw = old_d2_cur.as_str();
        fixture_d1.last_mut().expect("last line").raw = new_d2_cur.as_str();
        let tags_d2_cur = compute_move_tags(&fixture_d1, ColorMovedMode::Zebra, ws_allow);
        assert_eq!(tags_d2_cur[0], MoveTag::OldMoved);
        assert!(
            tags_d2_cur[1..fixture_d1.len() - 1]
                .iter()
                .all(|&t| t == MoveTag::None)
        );
        assert_eq!(tags_d2_cur[fixture_d1.len() - 1], MoveTag::NewMoved);
    }

    #[test]
    fn compute_move_tags_zebra_bounds_low_alnum_rewind_replay_distance() {
        let pairs = 300usize;
        let mut flat = Vec::with_capacity(pairs * 4 + 2);
        for i in 0..pairs {
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: "-",
                kind: DiffLineKind::Old,
                old_lineno: i * 2 + 1,
                new_lineno: 0,
            });
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: "-;",
                kind: DiffLineKind::Old,
                old_lineno: i * 2 + 2,
                new_lineno: 0,
            });
        }
        flat.push(FlatDiffLine {
            file_idx: 0,
            raw: "-!",
            kind: DiffLineKind::Old,
            old_lineno: pairs * 2 + 1,
            new_lineno: 0,
        });
        flat.push(FlatDiffLine {
            file_idx: 0,
            raw: " context",
            kind: DiffLineKind::Context,
            old_lineno: pairs * 2 + 2,
            new_lineno: 1,
        });
        for i in 0..pairs {
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: "+",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 2,
            });
            flat.push(FlatDiffLine {
                file_idx: 0,
                raw: "+;",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: i * 2 + 3,
            });
        }

        let started_exact = Instant::now();
        let tags_exact = compute_move_tags(&flat, ColorMovedMode::Zebra, ColorMovedWs::default());
        let elapsed_exact = started_exact.elapsed();
        assert!(
            elapsed_exact < MAX_ZEBRA_LINEAR_TEST_BUDGET,
            "exact low-alnum rewind took {elapsed_exact:?} (expected < {MAX_ZEBRA_LINEAR_TEST_BUDGET:?})"
        );
        assert!(tags_exact.iter().all(|&t| t == MoveTag::None));

        let started_indent = Instant::now();
        let tags_indent = compute_move_tags(
            &flat,
            ColorMovedMode::Zebra,
            ColorMovedWs {
                allow_indentation_change: true,
                ..Default::default()
            },
        );
        let elapsed_indent = started_indent.elapsed();
        assert!(
            elapsed_indent < MAX_ZEBRA_LINEAR_TEST_BUDGET,
            "indent low-alnum rewind took {elapsed_indent:?} (expected < {MAX_ZEBRA_LINEAR_TEST_BUDGET:?})"
        );
        assert_eq!(tags_indent, tags_exact);

        let (tracked_tags, work_steps) = compute_move_tags_zebra_indent_with_work(&flat, true);
        assert_eq!(tracked_tags, tags_indent);
        let max_linear_rewind_work =
            (flat.len() * 5 + 256) * MAX_ZEBRA_INDENT_CANDIDATES + MAX_ZEBRA_INDENT_SCAN * 2;
        assert!(
            work_steps <= max_linear_rewind_work,
            "low-alnum rewind exceeded O(n) replay distance work bound: {work_steps} > {max_linear_rewind_work}"
        );
    }

    #[test]
    fn compute_move_tags_zebra_preserves_alternation_and_end_of_run_transitions() {
        let lines = vec![
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tblock one line A with enough alnum",
                kind: DiffLineKind::Old,
                old_lineno: 1,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tblock two line B with enough alnum",
                kind: DiffLineKind::Old,
                old_lineno: 2,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: " context",
                kind: DiffLineKind::Context,
                old_lineno: 3,
                new_lineno: 1,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\tblock two line B with enough alnum",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 2,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\tblock one line A with enough alnum",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 3,
            },
        ];
        let tags = compute_move_tags(&lines, ColorMovedMode::Zebra, ColorMovedWs::default());
        assert_eq!(
            tags,
            vec![
                MoveTag::OldMoved,
                MoveTag::OldMovedAlt,
                MoveTag::None,
                MoveTag::NewMoved,
                MoveTag::NewMovedAlt,
            ]
        );

        let rle_transition = vec![
            FlatDiffLine {
                file_idx: 0,
                raw: "-\trepeated prefix line alpha",
                kind: DiffLineKind::Old,
                old_lineno: 1,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-\trepeated prefix line alpha",
                kind: DiffLineKind::Old,
                old_lineno: 2,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-",
                kind: DiffLineKind::Old,
                old_lineno: 3,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-\tdistinct tail line omega",
                kind: DiffLineKind::Old,
                old_lineno: 4,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: " context",
                kind: DiffLineKind::Context,
                old_lineno: 5,
                new_lineno: 1,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\trepeated prefix line alpha",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 2,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\trepeated prefix line alpha",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 3,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\trepeated prefix line alpha",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 4,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 5,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+\t\tdistinct tail line omega",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 6,
            },
        ];
        let rle_tags = compute_move_tags(
            &rle_transition,
            ColorMovedMode::Zebra,
            ColorMovedWs {
                allow_indentation_change: true,
                ..Default::default()
            },
        );
        // All 4 removed lines match the suffix `[x, x, "", y]` of the added run
        // as ONE single moved block without alternating colors.
        assert_eq!(
            &rle_tags[0..4],
            &[
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::OldMoved
            ]
        );
    }

    #[test]
    fn c_style_path_quoting_and_rename_display_match_git() {
        use super::{quote_c_style_path, quote_c_style_prefixed_path, rename_display_with_quote};

        assert_eq!(quote_c_style_path("plain/file.txt", true), "plain/file.txt");
        assert_eq!(
            quote_c_style_path("with spaces.txt", true),
            "with spaces.txt"
        );
        assert_eq!(quote_c_style_path("dir/a\tb\nc", true), "\"dir/a\\tb\\nc\"");
        assert_eq!(
            quote_c_style_path("ctrl\x07\x08\x0b\x0c\r\"\\", true),
            "\"ctrl\\a\\b\\v\\f\\r\\\"\\\\\""
        );
        assert_eq!(
            quote_c_style_path("café.txt", true),
            "\"caf\\303\\251.txt\""
        );
        assert_eq!(quote_c_style_path("café.txt", false), "café.txt");
        assert_eq!(quote_c_style_path("café\t.txt", false), "\"café\\t.txt\"");
        assert_eq!(
            quote_c_style_prefixed_path("a/", "dir/f\t1", true),
            "\"a/dir/f\\t1\""
        );
        assert_eq!(
            rename_display_with_quote("a/b/file", "a/b/f\tile", true),
            "a/b/file => \"a/b/f\\tile\""
        );
        assert_eq!(
            rename_display_with_quote("a/t\tb/file", "a/t\tb/other", true),
            "\"a/t\\tb/file\" => \"a/t\\tb/other\""
        );
        assert_eq!(
            rename_display_with_quote("src/copy/text", "dst/copy/text", true),
            "{src => dst}/copy/text"
        );
    }

    #[test]
    fn color_moved_blocks_zebra_and_dimmed_zebra_distinguish_blocks() {
        // Two adjacent moved blocks (block A then block B in removed; block B
        // then block A in added), each >= 20 alnum characters so both qualify.
        let flat = vec![
            FlatDiffLine {
                file_idx: 0,
                raw: "-block_alpha_line_one_0123456789",
                kind: DiffLineKind::Old,
                old_lineno: 1,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-block_alpha_line_two_0123456789",
                kind: DiffLineKind::Old,
                old_lineno: 2,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-block_bravo_line_one_9876543210",
                kind: DiffLineKind::Old,
                old_lineno: 3,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "-block_bravo_line_two_9876543210",
                kind: DiffLineKind::Old,
                old_lineno: 4,
                new_lineno: 0,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: " separator context line",
                kind: DiffLineKind::Context,
                old_lineno: 5,
                new_lineno: 1,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+block_bravo_line_one_9876543210",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 2,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+block_bravo_line_two_9876543210",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 3,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+block_alpha_line_one_0123456789",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 4,
            },
            FlatDiffLine {
                file_idx: 0,
                raw: "+block_alpha_line_two_0123456789",
                kind: DiffLineKind::New,
                old_lineno: 0,
                new_lineno: 5,
            },
        ];

        // `blocks` uses a single moved color without alternating zebra polarity.
        let blocks = compute_move_tags(&flat, ColorMovedMode::Blocks, ColorMovedWs::default());
        assert_eq!(
            &blocks[0..4],
            &[
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::OldMoved,
            ]
        );
        assert_eq!(
            &blocks[5..9],
            &[
                MoveTag::NewMoved,
                MoveTag::NewMoved,
                MoveTag::NewMoved,
                MoveTag::NewMoved,
            ]
        );

        // `zebra` alternates polarity across adjacent moved blocks.
        let zebra = compute_move_tags(&flat, ColorMovedMode::Zebra, ColorMovedWs::default());
        assert_eq!(
            &zebra[0..4],
            &[
                MoveTag::OldMoved,
                MoveTag::OldMoved,
                MoveTag::OldMovedAlt,
                MoveTag::OldMovedAlt,
            ]
        );
        assert_eq!(
            &zebra[5..9],
            &[
                MoveTag::NewMoved,
                MoveTag::NewMoved,
                MoveTag::NewMovedAlt,
                MoveTag::NewMovedAlt,
            ]
        );

        // `dimmed-zebra` keeps boundary lines bright and dims interior/outer lines.
        let dimmed = compute_move_tags(&flat, ColorMovedMode::DimmedZebra, ColorMovedWs::default());
        assert_eq!(
            &dimmed[0..4],
            &[
                MoveTag::OldMovedDimmed,
                MoveTag::OldMoved,
                MoveTag::OldMovedAlt,
                MoveTag::OldMovedAltDimmed,
            ]
        );
        assert_eq!(
            &dimmed[5..9],
            &[
                MoveTag::NewMovedDimmed,
                MoveTag::NewMoved,
                MoveTag::NewMovedAlt,
                MoveTag::NewMovedAltDimmed,
            ]
        );
    }

    #[test]
    fn output_indicators_line_prefix_and_cc_colorization() {
        use super::{
            apply_line_prefix, apply_output_indicators,
            maybe_colorize_diff_with_mode_and_indicators,
        };
        use crate::command::diff::{OutputIndicators, options::DiffColorPalette};

        let patch = concat!(
            "diff --git a/f b/f\n",
            "index 1111111..2222222 100644\n",
            "--- a/f\n",
            "+++ b/f\n",
            "@@ -1,3 +1,3 @@\n",
            " keep\n",
            "-old\n",
            "+new\n",
        );
        let indicators = OutputIndicators {
            new: '>',
            old: '<',
            context: '.',
        };
        let transformed = apply_output_indicators(patch, indicators);
        assert!(transformed.contains("--- a/f\n+++ b/f\n"));
        assert!(transformed.contains(".keep\n<old\n>new\n"));

        let prefixed = apply_line_prefix(&transformed, "| ");
        for line in prefixed.lines() {
            assert!(line.starts_with("| "), "missing prefix on: {line:?}");
        }

        // Combined `--cc` hunk header (`@@@`) and multi-column lines colorize cleanly.
        let cc_patch = concat!(
            "diff --cc f\n",
            "index 1111111,2222222..3333333\n",
            "--- a/f\n",
            "+++ b/f\n",
            "@@@ -1,2 -1,2 +1,2 @@@\n",
            "  ctx\n",
            "- p1\n",
            " -p2\n",
            "++res\n",
        );
        let colored = maybe_colorize_diff_with_mode_and_indicators(
            cc_patch,
            true,
            ColorMovedMode::Zebra,
            ColorMovedWs::default(),
            &DiffColorPalette::default(),
            OutputIndicators::default(),
        );
        assert!(
            colored.contains("\x1b[36m@@@ -1,2 -1,2 +1,2 @@@\x1b[m\n"),
            "full @@@ header must be cyan:\n{colored:?}"
        );
        assert!(colored.contains("\x1b[31m- p1\x1b[m\n"));
        assert!(colored.contains("\x1b[31m -p2\x1b[m\n"));
        assert!(colored.contains("\x1b[32m++res\x1b[m\n"));
    }
}
