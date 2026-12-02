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

pub(super) fn render_word_diff(
    old: &str,
    new: &str,
    mode: WordDiffMode,
    color: bool,
    regex: Option<&regex::Regex>,
) -> String {
    if let Some(regex) = regex {
        let owned_changes = regex_word_changes(old, new, regex);
        let changes = owned_changes
            .iter()
            .map(|(tag, text)| (*tag, text.as_str()))
            .collect::<Vec<_>>();
        render_word_changes(&changes, mode, color)
    } else {
        let old_toks = word_tokens(old);
        let new_toks = word_tokens(new);
        let diff = TextDiff::from_slices(&old_toks, &new_toks);
        let changes = normalize_word_changes(
            diff.iter_all_changes()
                .map(|change| (change.tag(), change.value()))
                .collect(),
        );
        render_word_changes(&changes, mode, color)
    }
}

pub(super) fn render_word_changes(
    changes: &[(ChangeTag, &str)],
    mode: WordDiffMode,
    color: bool,
) -> String {
    if mode == WordDiffMode::Porcelain {
        return render_word_porcelain(changes);
    }

    // Plain / color: emit a running line per output line; removed-word runs are
    // wrapped `[-…-]` and added runs `{+…+}` (or colored, bracket-less, when
    // `color`). A newline token closes any open marker and breaks the line.
    let mut out = String::new();
    let mut run: Vec<&str> = Vec::new();
    let mut run_tag = ChangeTag::Equal;
    let flush = |out: &mut String, run: &mut Vec<&str>, tag: ChangeTag| {
        if run.is_empty() {
            return;
        }
        let text = run.concat();
        match tag {
            ChangeTag::Equal => out.push_str(&text),
            ChangeTag::Delete => {
                if color {
                    out.push_str("\x1b[31m");
                    out.push_str(&text);
                    out.push_str("\x1b[0m");
                } else {
                    out.push_str("[-");
                    out.push_str(&text);
                    out.push_str("-]");
                }
            }
            ChangeTag::Insert => {
                if color {
                    out.push_str("\x1b[32m");
                    out.push_str(&text);
                    out.push_str("\x1b[0m");
                } else {
                    out.push_str("{+");
                    out.push_str(&text);
                    out.push_str("+}");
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

pub(super) fn render_word_porcelain(changes: &[(ChangeTag, &str)]) -> String {
    let mut out = String::new();
    let mut run: Vec<&str> = Vec::new();
    let mut run_tag = ChangeTag::Equal;
    let flush = |out: &mut String, run: &mut Vec<&str>, tag: ChangeTag| {
        if run.is_empty() {
            return;
        }
        let prefix = match tag {
            ChangeTag::Equal => ' ',
            ChangeTag::Delete => '-',
            ChangeTag::Insert => '+',
        };
        out.push(prefix);
        out.push_str(&run.concat());
        out.push('\n');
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

pub(super) fn render_diff_check(result: &DiffOutput) -> CliResult<bool> {
    let problems: Vec<String> = result
        .files
        .iter()
        .flat_map(|file| {
            check_whitespace_in_file(&file.path, &file.raw_diff, file.check_trailing_blank_start)
        })
        .collect();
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

pub(super) fn render_diff_output(
    args: &DiffArgs,
    result: &DiffOutput,
    output: &OutputConfig,
) -> CliResult<()> {
    // Validate `--color-moved[=<mode>]` up front (even for non-colored paths, so a
    // bad mode is rejected like Git does at parse time).
    let color_moved = color_moved_active(args)?;
    // `--check` replaces the normal diff output with whitespace-error warnings.
    // Its status is 2 when it finds damage, and `--exit-code` independently
    // contributes 1 when there is any difference at all. Git adds the two, so a
    // damaged change asked with both is 3 and a clean change asked with both is
    // still 1 — returning early here would have thrown that second bit away.
    if args.check {
        let damaged = render_diff_check(result)?;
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
    let rendered = if args.raw && !(args.plumbing_raw_with_patch || args.patch_with_raw) {
        format_diff_raw(result, args.null, args.plumbing_raw)
    } else if args.name_only {
        join_diff_records(result.files.iter().map(|file| file.path.clone()), args.null)
    } else if args.name_status {
        let field_sep = if args.null { '\0' } else { '\t' };
        join_diff_records(
            result.files.iter().map(|file| {
                if file.status == "renamed" || file.status == "copied" {
                    let letter = if file.status == "copied" { 'C' } else { 'R' };
                    // `R<score>` / `C<score>` then old + new paths (Git pads score to 3 digits).
                    format!(
                        "{letter}{:03}{sep}{}{sep}{}",
                        file.similarity.unwrap_or(0),
                        file.rename_from.as_deref().unwrap_or(""),
                        file.path,
                        sep = field_sep,
                    )
                } else {
                    format!("{}{}{}", diff_status_code(file), field_sep, file.path)
                }
            }),
            args.null,
        )
    } else if args.numstat {
        format_numstat_output(result, args.null)
    } else if (args.stat || args.compact_summary)
        && !(args.plumbing_stat_with_patch || args.patch_with_stat)
    {
        let mut out = format_diff_stat_output_with_compact(result, args.compact_summary);
        if args.summary {
            let summary = format_diff_summary(result);
            if !summary.is_empty() {
                if !out.is_empty() {
                    out.push('\n');
                }
                out.push_str(&summary);
            }
        }
        out
    } else if args.shortstat {
        format_diff_shortstat_output(result)
    } else if args.summary {
        format_diff_summary(result)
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
        format_unified_diff(result)
    };

    // Git's `diff -p --raw` / `--patch-with-raw` prints the raw records, a blank
    // line, then the patch; `--patch-with-stat` prints the diffstat, a blank
    // line, then the patch. Plumbing wrappers request the same combinations
    // through the shared renderer.
    let rendered =
        if (args.raw && args.plumbing_raw_with_patch) || (args.patch_with_raw && !args.no_patch) {
            let raw = format_diff_raw(result, args.null, args.plumbing_raw);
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
        } else if (args.stat && args.plumbing_stat_with_patch)
            || (args.patch_with_stat && !args.no_patch)
        {
            let stat = format_diff_stat_output_with_compact(result, args.compact_summary);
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
        if body.is_empty() {
            header.clone()
        } else if args.plumbing_header_blank_line {
            format!("{header}\n\n{body}")
        } else {
            format!("{header}\n{body}")
        }
    };

    if let Some(path) = &args.output {
        let combined = prepend_plumbing_header(rendered);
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
        || args.stat
        || args.compact_summary
        || args.shortstat
        || args.summary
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
        // the terminal. (Previously this only checked the terminal, so
        // `--color=always | pipe` produced no color — and no moved-line color.)
        let should_colorize = match output.color {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => io::stdout().is_terminal(),
        };
        let moved_ws = crate::command::diff::options::parse_color_moved_ws(&args.color_moved_ws)
            .unwrap_or_default();
        maybe_colorize_diff(&rendered, should_colorize, color_moved, moved_ws)
    };
    let final_rendered = prepend_plumbing_header(body);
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
    let entries: Vec<crate::utils::diff_format::DirstatEntry<'_>> = result
        .files
        .iter()
        .map(|file| crate::utils::diff_format::DirstatEntry {
            name: file.path.as_str(),
            insertions: file.insertions,
            deletions: file.deletions,
            raw_diff: file.raw_diff.as_str(),
            binary: file.binary,
        })
        .collect();
    crate::utils::diff_format::format_dirstat(&entries, param).map_err(|message| {
        CliError::command_usage(format!("invalid --dirstat parameter: {message}"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

pub(super) fn format_diff_summary(result: &DiffOutput) -> String {
    result
        .files
        .iter()
        .filter_map(summary_line)
        .collect::<Vec<_>>()
        .join("\n")
}

pub(super) fn summary_line(file: &DiffFileStat) -> Option<String> {
    if file.status == "renamed" || file.status == "copied" {
        let verb = if file.status == "copied" {
            "copy"
        } else {
            "rename"
        };
        let mut summary = format!(
            " {verb} {} ({}%)",
            rename_display(file.rename_from.as_deref().unwrap_or(""), &file.path),
            file.similarity.unwrap_or(0),
        );
        if let (Some(old), Some(new)) = (file.old_mode, file.new_mode)
            && old != new
        {
            summary.push_str(&format!(
                "\n mode change {old:06o} => {new:06o} {}",
                file.path
            ));
        }
        return Some(summary);
    }
    if let (None, Some(new)) = (file.old_mode, file.new_mode) {
        return Some(format!(" create mode {new:06o} {}", file.path));
    }
    if let (Some(old), None) = (file.old_mode, file.new_mode) {
        return Some(format!(" delete mode {old:06o} {}", file.path));
    }
    if let (Some(old), Some(new)) = (file.old_mode, file.new_mode)
        && old != new
    {
        return Some(format!(" mode change {old:06o} => {new:06o} {}", file.path));
    }
    let find = |prefix: &str| {
        file.raw_diff
            .lines()
            .find_map(|l| l.strip_prefix(prefix))
            .map(str::trim)
    };
    if let Some(mode) = find("new file mode ") {
        return Some(format!(" create mode {} {}", mode, file.path));
    }
    if let Some(mode) = find("deleted file mode ") {
        return Some(format!(" delete mode {} {}", mode, file.path));
    }
    None
}

pub(super) fn diff_status_code(file: &DiffFileStat) -> char {
    if file.raw_diff.starts_with("diff --cc ") {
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
                output.push_str(&file.path);
                output.push('\0');
            } else {
                let _ = writeln!(output, "{metadata}\t{}", file.path);
            }
            continue;
        }
        let status = diff_status_code(file);
        let status_field = if status == 'R' || status == 'C' {
            format!("{status}{:03}", file.similarity.unwrap_or(0))
        } else {
            status.to_string()
        };
        // An intent-to-add entry has no old side; Git prints the null id in
        // its abbreviated form there, and Libra keeps that historical display
        // while full-width zero ids stay in place for ordinary records.
        let (old_ident, new_ident) = if file.old_mode.is_none() && file.new_mode.is_some() {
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
                file.rename_from.as_deref().unwrap_or(""),
                file.path
            );
        } else {
            let _ = writeln!(output, "{metadata}\t{}", file.path);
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
    if old != new || file.binary.is_some() || file.raw_diff.starts_with("diff --cc ") {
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

pub(super) fn format_diff_shortstat_output(result: &DiffOutput) -> String {
    if result.files.is_empty() {
        return String::new();
    }
    let mut line = format!(
        " {} file{} changed",
        result.files_changed,
        if result.files_changed == 1 { "" } else { "s" }
    );
    if result.total_insertions > 0 {
        line.push_str(&format!(
            ", {} insertion{}(+)",
            result.total_insertions,
            if result.total_insertions == 1 {
                ""
            } else {
                "s"
            }
        ));
    }
    if result.total_deletions > 0 {
        line.push_str(&format!(
            ", {} deletion{}(-)",
            result.total_deletions,
            if result.total_deletions == 1 { "" } else { "s" }
        ));
    }
    line
}

/// The numstat block (`<ins>\t<del>\t<path>`, renames as `{old => new}`, binary
/// files as `-\t-`), shared by `libra diff` and `format-patch --numstat`.
pub(crate) fn format_numstat_output(result: &DiffOutput, null: bool) -> String {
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
                    format!("{ins}\t{del}\t{}", rename_display(from, &file.path))
                }
            } else {
                format!("{ins}\t{del}\t{}", file.path)
            }
        }),
        null,
    )
}

pub(crate) fn format_diff_stat_output(result: &DiffOutput) -> String {
    format_diff_stat_output_with_compact(result, false)
}

pub(super) fn format_diff_stat_output_with_compact(result: &DiffOutput, compact: bool) -> String {
    if result.files.is_empty() {
        return String::new();
    }

    let display_names: Vec<String> = result
        .files
        .iter()
        .map(|file| {
            let mut name = if file.status == "renamed" || file.status == "copied" {
                rename_display(file.rename_from.as_deref().unwrap_or(""), &file.path)
            } else {
                file.path.clone()
            };
            if compact && let Some(summary) = compact_summary_label(file) {
                name.push_str(" (");
                name.push_str(&summary);
                name.push(')');
            }
            name
        })
        .collect();
    let max_name_len = display_names.iter().map(String::len).max().unwrap_or(0);
    let max_change = result
        .files
        .iter()
        .filter(|f| f.binary.is_none())
        .map(|f| f.insertions + f.deletions)
        .max()
        .unwrap_or(0);
    let number_width = max_change.max(1).to_string().len();
    // Git's default `--stat` line width is 80 columns (`graph_width = 80 - name - number - 6`).
    let graph_width = 80usize
        .saturating_sub(max_name_len)
        .saturating_sub(number_width)
        .saturating_sub(6)
        .max(1);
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

    let mut lines = result
        .files
        .iter()
        .zip(display_names)
        .map(|(file, name)| {
            // Binary files show `Bin <old> -> <new> bytes` instead of a graph; an
            // UNCHANGED binary (an exact rename, which keeps a header-only body
            // with no `Binary files`/`GIT binary patch`) shows a bare `Bin`,
            // matching Git.
            if let Some((old_size, new_size)) = file.binary {
                let changed = file.raw_diff.contains("Binary files ")
                    || file.raw_diff.contains("GIT binary patch");
                return if changed {
                    format!(" {name} | Bin {old_size} -> {new_size} bytes")
                } else {
                    format!(" {name} | Bin")
                };
            }
            let total = file.insertions + file.deletions;
            let (plus_len, minus_len) = if max_change > graph_width {
                let scaled_total = scale_linear(total, graph_width, max_change);
                let scaled_total = if scaled_total < 2 && file.insertions > 0 && file.deletions > 0
                {
                    2
                } else {
                    scaled_total
                };
                if file.insertions < file.deletions {
                    let add =
                        scale_linear(file.insertions, graph_width, max_change).min(scaled_total);
                    (add, scaled_total.saturating_sub(add))
                } else {
                    let del =
                        scale_linear(file.deletions, graph_width, max_change).min(scaled_total);
                    (scaled_total.saturating_sub(del), del)
                }
            } else {
                (file.insertions, file.deletions)
            };
            let bar = format!("{}{}", "+".repeat(plus_len), "-".repeat(minus_len));
            // Git omits the trailing space when the change graph is empty
            // (e.g. a pure rename with 0 line changes shows `name | 0`).
            if bar.is_empty() {
                format!(" {} | {}", name, total)
            } else {
                format!(" {} | {} {}", name, total, bar)
            }
        })
        .collect::<Vec<_>>();
    lines.push(format!(
        " {} file{} changed, {} insertion{}(+), {} deletion{}(-)",
        result.files_changed,
        if result.files_changed == 1 { "" } else { "s" },
        result.total_insertions,
        if result.total_insertions == 1 {
            ""
        } else {
            "s"
        },
        result.total_deletions,
        if result.total_deletions == 1 { "" } else { "s" }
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
        text = text.trim_start().to_string();
    }
    text
}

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
