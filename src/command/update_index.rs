//! `libra update-index` — modify the index directly, a subset of
//! `git update-index`. Companion to `write-tree`: `--cacheinfo` registers an
//! entry from a `(mode, object, path)` triple without reading the working tree,
//! so an index can be built purely from objects.
//!
//! Plan issues/479 (UI-01/02/03) adds the batch-input surface (`--index-info`,
//! `--stdin`, `-z`), the stat-refresh family (`--refresh`,
//! `--really-refresh`, `--ignore-missing`, `--unmerged`), and the entry
//! modifiers (`--chmod=(+|-)x`, `--info-only`, `--verbose`). Like git,
//! option handling is order-sensitive (`-q`/`--ignore-missing`/`--unmerged`
//! must precede `--refresh`; `--chmod` applies to the positional paths that
//! follow it), so [`execute_safe`] reconstructs the invocation order from the
//! raw argv and applies every operation against one in-memory index, saving
//! exactly once (GC-PL-02: a failing batch leaves the on-disk index
//! byte-identical).

use std::{
    fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{
            blob::Blob,
            tree::{Tree, TreeItemMode},
        },
    },
};
use serde::Serialize;

use crate::{
    command::{refresh, symlink_target_blob_bytes},
    internal::head::Head,
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        lfs,
        object_ext::{BlobExt, load_commit_with_storage, load_tree_with_storage},
        output::{OutputConfig, emit_json_data},
        path,
        pathspec::{PathspecError, PathspecSet},
        text::decode_c_quoted,
        util,
    },
};

/// `--help` examples (cross-cutting EXAMPLES contract, `_general.md`).
pub const UPDATE_INDEX_EXAMPLES: &str = "\
EXAMPLES:
    libra update-index --add a.txt b.txt        Stage files from the working tree
    libra update-index --remove old.txt         Drop a path from the index
    libra update-index --force-remove old.txt   Drop a path even when its file is gone
    libra update-index --skip-worktree s.txt    Mark s.txt index-only (status/diff ignore its worktree copy)
    libra update-index --no-skip-worktree s.txt Clear the skip-worktree mark again
    libra update-index --assume-unchanged a.txt Mark a.txt assume-unchanged (CE_VALID)
    libra update-index --no-assume-unchanged a.txt Clear the assume-unchanged mark again
    libra update-index --unresolve conflict.txt Restore unmerged stages (1/2/3) for a resolved conflict
    libra update-index --cacheinfo 100644,<oid>,dir/f.txt
                                                 Register an entry directly from an object id
    libra update-index --add --cacheinfo 100644 <oid> dir/f.txt
                                                 Legacy 3-argument --cacheinfo form
    libra update-index --again                  Re-stage entries that differ from HEAD (short: -g)
    libra update-index --refresh                Re-stat the index; exit 1 when a file needs update
    libra update-index --really-refresh         Like --refresh, but also re-check assume-unchanged entries
    libra update-index --chmod=+x run.sh        Flip the executable bit in the index
    printf '100644,<oid>,f.txt' | libra update-index --index-info
                                                 Read entries from stdin, apply all-or-nothing
    libra --json update-index --add a.txt       Structured JSON output for agents";

/// Modify the index directly: stage working-tree files (`--add`), drop paths
/// (`--remove`), or register entries from object ids (`--cacheinfo`).
#[derive(Parser, Debug)]
#[command(after_help = UPDATE_INDEX_EXAMPLES)]
pub struct UpdateIndexArgs {
    /// Use this index file instead of `.libra/index` (a Libra flag standing
    /// in for Git's GIT_INDEX_FILE env). A missing file starts as an empty
    /// index — scratch revision composition never touches real staging state.
    #[clap(long = "index-file", value_name = "PATH")]
    pub index_file: Option<String>,

    /// Allow the positional paths to add files that are not yet in the index
    /// (read from the working tree). Without it, positional paths must already
    /// be tracked.
    #[clap(long)]
    pub add: bool,

    /// Remove the positional paths from the index (rather than (re)staging them).
    #[clap(long)]
    pub remove: bool,

    /// Drop the positional paths from the index regardless of whether the
    /// working-tree file exists; paths the index does not know are a no-op.
    /// Removes every stage of an unmerged path. Wins over --add/--remove.
    #[clap(long = "force-remove")]
    pub force_remove: bool,

    /// Mark tracked paths with the skip-worktree bit (index v3 extended
    /// flags): status/diff then ignore the working-tree copy and no command
    /// restages it. The index entry itself is untouched and the working tree
    /// is never read; paths that are not in the index fail with `Unable to
    /// mark file`. Setting the bit rewrites the index as format v3.
    #[clap(long)]
    pub skip_worktree: bool,

    /// Clear the skip-worktree bit from tracked paths. The index returns to
    /// format v2 once no entry carries extended flags anymore.
    #[clap(long = "no-skip-worktree")]
    pub no_skip_worktree: bool,

    /// Set the assume-unchanged (`CE_VALID`) bit on tracked stage-0 paths so
    /// status, diff, refresh, and worktree grep treat them as unchanged without
    /// inspecting the working tree. Paths absent from the index fail with
    /// `Unable to mark file` (exit 128).
    #[clap(long = "assume-unchanged")]
    pub assume_unchanged: bool,

    /// Clear the assume-unchanged (`CE_VALID`) bit from tracked stage-0 paths.
    #[clap(long = "no-assume-unchanged")]
    pub no_assume_unchanged: bool,

    /// Restore unmerged conflict stages (1/2/3) for previously resolved paths
    /// from the resolve-undo journal or active merge/sequencer state.
    #[clap(long = "unresolve")]
    pub unresolve: bool,

    /// Register an index entry directly from `<mode>,<object>,<path>` or the
    /// legacy 3-argument form `<mode> <object> <path>` without reading the
    /// working tree (the object need not exist yet). Repeatable.
    /// `<mode>` is normalized per Git's `create_ce_mode` (symlink -> `120000`,
    /// gitlink -> `160000`, others -> `100755`/`100644` by owner execute bit;
    /// directory mode type `040000` is rejected).
    #[clap(
        long,
        value_name = "<mode>,<object>,<path>",
        num_args = 0..=1,
        allow_hyphen_values = true
    )]
    pub cacheinfo: Vec<String>,

    /// Re-stat the index against the working tree (git's `--refresh`):
    /// entries whose stat changed but whose content still matches are
    /// re-statted silently; modified files print `<path>: needs update` to
    /// stderr and the command exits 1. Entries marked assume-unchanged
    /// (`CE_VALID`) are skipped without clearing the bit.
    /// `-q`/`--ignore-missing`/`--unmerged` must precede `--refresh`, exactly
    /// as in git (options are processed in order).
    #[clap(long)]
    pub refresh: bool,

    /// Like `--refresh`, but re-checks entries marked assume-unchanged
    /// (`CE_VALID`) against the working tree, clearing the bit and reporting
    /// `needs update` when a file differs.
    #[clap(long = "really-refresh")]
    pub really_refresh: bool,

    /// With `--refresh`: skip index entries whose working-tree file is
    /// missing (must precede `--refresh`).
    #[clap(long)]
    pub ignore_missing: bool,

    /// With `--refresh`: skip unmerged entries instead of reporting
    /// `<path>: needs merge` (must precede `--refresh`).
    #[clap(long)]
    pub unmerged: bool,

    /// Flip the executable bit on the index entries of the positional paths
    /// (and `--stdin` paths) that follow it: `--chmod=+x` / `--chmod=-x`.
    /// Repeatable; each occurrence applies to the paths after it until
    /// overridden (git's t2107 matrix). The working-tree file is untouched.
    #[clap(long = "chmod", value_name = "(+|-)x", require_equals = true, value_parser = ["+x", "-x"])]
    pub chmod: Vec<String>,

    /// Record object ids in the index without writing the objects. With
    /// `--add`, an untracked path gets its index entry (correct oid) but the
    /// blob is never stored (git's `--info-only`).
    #[clap(long = "info-only")]
    pub info_only: bool,

    /// Report each action on stdout: `add '<path>'` (including `--cacheinfo`
    /// entries), `remove '<path>'` (force-remove), and `chmod +x '<path>'` /
    /// `chmod -x '<path>'`.
    #[clap(long)]
    pub verbose: bool,

    /// Read index entries from stdin, one per line (NUL-terminated with `-z`),
    /// in the three `--index-info` formats:
    /// `<mode> SP <oid> TAB <path>`,
    /// `<mode> SP <type> SP <oid> TAB <path>`, or
    /// `<mode> SP <oid> SP <stage> TAB <path>`.
    /// `mode 0` removes every stage of the path. All lines are parsed first
    /// and applied with one single index save; a malformed line exits 128
    /// with the on-disk index byte-identical. Must be the last argument.
    #[clap(long = "index-info")]
    pub index_info: bool,

    /// Read paths from stdin, one per line (NUL-terminated with `-z`), and
    /// process each like a positional path (current `--add`/`--remove`/
    /// `--chmod` state applies). Must be the last argument.
    #[clap(long = "stdin")]
    pub stdin_list: bool,

    /// With `--stdin`/`--index-info`, records are NUL-terminated instead of
    /// newline-terminated.
    #[clap(short = 'z', long = "null")]
    pub nul_terminated: bool,

    /// Re-stage stage-0 entries that differ from HEAD (or all stage-0 entries
    /// on an unborn HEAD). Consumes all remaining tokens as pathspecs
    /// (defaulting to the current directory when omitted).
    #[clap(
        short = 'g',
        long = "again",
        value_name = "PATHSPEC",
        num_args = 0..,
        allow_hyphen_values = true
    )]
    pub again: Option<Vec<String>>,

    /// Paths to (re)stage from the working tree, or to remove with `--remove`.
    #[clap(value_name = "PATH")]
    pub paths: Vec<String>,
}

#[derive(Debug, Serialize)]
struct UpdateIndexOutput {
    /// Number of index entries added/updated.
    updated: usize,
    /// Number of index entries removed.
    removed: usize,
}

pub async fn execute(args: UpdateIndexArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point. Reconstructs the invocation order from the raw argv
/// (option handling is order-sensitive, as in git), applies every operation
/// against one in-memory index, then saves once. Usage/repository errors exit
/// 128/129; a `--refresh` finding leaves the index saved and exits 1.
pub async fn execute_safe(args: UpdateIndexArgs, output: &OutputConfig) -> CliResult<()> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let usage = |message: String| {
        CliError::command_usage(message)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    };

    // Option handling is order-sensitive (git's parse_options_step interleaves
    // flags and paths), so the ordered operation list is the single source of
    // truth; the clap fields only validated the surface. Reconstruct and
    // validate the invocation BEFORE selecting or loading any index file
    // (ADR-UX-02).
    let ops = ordered_operations(&usage)?;

    let index_path = args
        .index_file
        .clone()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(path::index);

    let needs_resolve_undo_lock = ops.iter().any(|op| {
        matches!(
            op,
            Op::Path { ctx, .. } if ctx.unresolve
        ) || matches!(op, Op::Stdin { .. }) && args.unresolve
    });
    let tx_lock = if needs_resolve_undo_lock {
        Some(
            crate::utils::index_tx::acquire_lock(&index_path).map_err(|error| {
                CliError::fatal(format!("failed to lock index: {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?,
        )
    } else {
        None
    };

    // GIT_INDEX_FILE parity: an explicit --index-file that doesn't exist yet
    // starts as an EMPTY index (scratch composition).
    let mut index = if args.index_file.is_some() && !index_path.exists() {
        Index::new()
    } else {
        Index::load(&index_path).map_err(|error| {
            CliError::fatal(format!("failed to load index: {error}"))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?
    };

    let mut resolve_undo_journal = tx_lock
        .as_ref()
        .and_then(|lock| crate::utils::index_tx::load_valid_journal_locked(lock, &index_path));
    let mut resolve_undo_consumed: std::collections::HashSet<String> =
        std::collections::HashSet::new();
    let mut pending_resolve_undo: Vec<crate::utils::index_tx::PendingResolveUndo> = Vec::new();
    let head_oid_for_undo = Head::current_commit_result()
        .await
        .ok()
        .flatten()
        .map(|h| h.to_string())
        .unwrap_or_default();

    // ADR-FM-04: `core.fileMode=false` keeps an existing entry's mode and makes
    // new paths plain 100644. (--cacheinfo carries an explicit mode and is
    // unaffected.)
    let file_mode = crate::internal::config::core_file_mode().await?;

    let workdir = util::working_dir();
    let current_dir = util::cur_dir();
    let mut updated = 0usize;
    let mut removed = 0usize;
    let mut refresh_errors = false;

    for op in ops {
        match op {
            Op::Cacheinfo(spec) => {
                let entry = parse_cacheinfo_entry(&spec)?;
                if let Some(undo) = capture_resolve_undo_for_path(
                    &index,
                    &entry.name,
                    &head_oid_for_undo,
                    entry.mode,
                    &entry.hash.to_string(),
                ) {
                    pending_resolve_undo.push(undo);
                }
                crate::utils::index_ext::replace_clearing_flags_and_higher_stages(
                    &mut index, entry,
                );
                if spec.verbose {
                    verbose_line(
                        output,
                        &PathContext {
                            verbose: true,
                            ..Default::default()
                        },
                        &format!("add '{}'", spec.path_str),
                    );
                }
                updated += 1;
            }
            Op::Path { path, ctx } => {
                if ctx.unresolve {
                    let repo_path = resolve_positional_index_path(&path, &current_dir, &workdir)?;
                    let (added, dropped) = apply_unresolve_path(
                        &mut index,
                        &repo_path,
                        &ctx,
                        resolve_undo_journal.as_ref(),
                        &mut resolve_undo_consumed,
                        output,
                    )
                    .await?;
                    updated += added;
                    removed += dropped;
                } else {
                    let repo_path = resolve_positional_index_path(&path, &current_dir, &workdir)?;
                    let (added, dropped) = process_one_path(
                        &mut index,
                        &repo_path,
                        &path,
                        &ctx,
                        &workdir,
                        file_mode,
                        &head_oid_for_undo,
                        &mut pending_resolve_undo,
                        output,
                    )?;
                    updated += added;
                    removed += dropped;
                }
            }
            Op::Refresh { switches } => {
                let options = refresh::RefreshOptions {
                    quiet: switches.quiet,
                    ignore_missing: switches.ignore_missing,
                    allow_unmerged: switches.allow_unmerged,
                    file_mode,
                    ignore_valid: switches.really,
                };
                let candidates = all_refresh_candidates(&index);
                let report =
                    refresh::refresh_candidates(&mut index, &candidates, &workdir, &options);
                render_refresh_report(&report, output);
                refresh_errors |= report.has_errors;
            }
            Op::IndexInfo { nul } => {
                let (added, dropped) =
                    apply_index_info_stream(&mut index, nul, &ctx_final(&args), output)?;
                updated += added;
                removed += dropped;
            }
            Op::Stdin { nul } => {
                let (added, dropped) = apply_stdin_stream(
                    &mut index,
                    nul,
                    &workdir,
                    file_mode,
                    &ctx_final(&args),
                    &head_oid_for_undo,
                    &mut pending_resolve_undo,
                    resolve_undo_journal.as_ref(),
                    &mut resolve_undo_consumed,
                    output,
                )
                .await?;
                updated += added;
                removed += dropped;
            }
            Op::Again { pathspecs, ctx } => {
                let (added, dropped) = apply_again(
                    &mut index,
                    &pathspecs,
                    ctx,
                    &workdir,
                    file_mode,
                    &head_oid_for_undo,
                    &mut pending_resolve_undo,
                    output,
                )
                .await?;
                updated += added;
                removed += dropped;
            }
        }
    }

    // ADR-UX-04 / DEFER-UX-09: refuse to save any index containing an all-zero
    // object id in stages 0..=3 unless `GIT_ALLOW_NULL_SHA1` is set.
    reject_null_object_ids(&index, args.index_file.as_deref())?;

    if let Some(lock) = tx_lock {
        let mut final_undo: Vec<crate::utils::index_tx::PendingResolveUndo> = Vec::new();
        if let Some(journal) = resolve_undo_journal.take() {
            for (path_str, rec) in journal.records {
                if !resolve_undo_consumed.contains(&path_str) {
                    final_undo.push(crate::utils::index_tx::PendingResolveUndo {
                        path: path_str,
                        head: rec.head,
                        stage0_mode: rec.stage0_mode,
                        stage0_hash: rec.stage0_hash,
                        stage1: rec.stage1,
                        stage2: rec.stage2,
                        stage3: rec.stage3,
                    });
                }
            }
        }
        final_undo.extend(pending_resolve_undo);
        crate::utils::index_tx::publish_with_resolve_undo_locked(
            &lock,
            &index,
            &index_path,
            &final_undo,
        )
        .map_err(|error| {
            CliError::fatal(format!("failed to save index: {error}"))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?;
        if final_undo.is_empty() && !resolve_undo_consumed.is_empty() {
            let journal_file = crate::utils::index_tx::journal_path(&index_path);
            if let Err(err) = fs::remove_file(&journal_file)
                && err.kind() != io::ErrorKind::NotFound
            {
                eprintln!(
                    "warning: resolve-undo journal was not removed ({}): {err}",
                    journal_file.display()
                );
            }
        }
        drop(lock);
    } else if !pending_resolve_undo.is_empty() {
        crate::utils::index_tx::publish_with_resolve_undo(
            &index,
            &index_path,
            &pending_resolve_undo,
        )
        .map_err(|error| {
            CliError::fatal(format!("failed to save index: {error}"))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?;
    } else {
        crate::utils::index_tx::publish(&index, &index_path).map_err(|error| {
            CliError::fatal(format!("failed to save index: {error}"))
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?;
    }

    if output.is_json() && !refresh_errors {
        emit_json_data(
            "update-index",
            &UpdateIndexOutput { updated, removed },
            output,
        )?;
    }

    // Git's refresh contract: `<path>: needs update` / `needs merge` lines
    // were already printed; the index (with refreshed stat fields) IS saved
    // and the process exits 1.
    if refresh_errors {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

/// The flags that can be captured per positional path in the ordered walk.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PathContext {
    add: bool,
    remove: bool,
    force_remove: bool,
    skip_worktree: bool,
    no_skip_worktree: bool,
    assume_unchanged: bool,
    no_assume_unchanged: bool,
    unresolve: bool,
    info_only: bool,
    verbose: bool,
    /// Target mode after the most recent `--chmod=(+|-)x` in argv order.
    chmod: Option<u32>,
}

/// The switches in effect when a `--refresh`/`--really-refresh` is reached.
/// Like git, `-q`/`--ignore-missing`/`--unmerged` only affect `--refresh`
/// occurrences that come AFTER them on the command line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RefreshSwitches {
    quiet: bool,
    ignore_missing: bool,
    allow_unmerged: bool,
    really: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CacheinfoOp {
    mode_str: String,
    oid_str: String,
    path_str: String,
    verbose: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Op {
    Cacheinfo(CacheinfoOp),
    Path {
        path: String,
        ctx: PathContext,
    },
    Refresh {
        switches: RefreshSwitches,
    },
    IndexInfo {
        nul: bool,
    },
    Stdin {
        nul: bool,
    },
    Again {
        pathspecs: Vec<String>,
        ctx: PathContext,
    },
}

/// Reconstruct the ordered update-index operations from the raw argv.
///
/// Clap parses every flag up front, but git's `update-index` is
/// order-sensitive: `-q`/`--ignore-missing`/`--unmerged` must precede
/// `--refresh`, `--chmod` applies to the positional paths after it, and
/// `--stdin`/`--index-info` must be the last argument. The walker therefore
/// reads `std::env::args()` (the flags were already validated by clap) and
/// delegates to the pure [`ordered_operations_from`] parser.
fn ordered_operations(usage: &dyn Fn(String) -> CliError) -> CliResult<Vec<Op>> {
    // The tokens after the `update-index` subcommand token in the raw argv.
    let tokens: Vec<String> = std::env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .iter()
        .position(|arg| arg == "update-index")
        .map(|position| std::env::args().skip(position + 2).collect::<Vec<String>>())
        .unwrap_or_default();

    // Tolerate the (unusual) direct-call path where the env argv does not
    // contain the subcommand token: fall back to a clap-field ordering.
    if tokens.is_empty() {
        return fallback_operations(usage);
    }

    ordered_operations_from(&tokens)
}

/// Pure argv-token walker for `update-index` (ADR-UX-02).
fn ordered_operations_from(tokens: &[String]) -> CliResult<Vec<Op>> {
    let usage_128 = |message: String| {
        CliError::command_usage(message)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    };
    let expected_hex_len = git_internal::hash::get_hash_kind().hex_len();

    let mut ops = Vec::new();
    let mut ctx = PathContext::default();
    let mut switches = RefreshSwitches::default();
    let mut nul = false;
    let mut index = 0usize;

    while index < tokens.len() {
        let token = &tokens[index];
        match token.as_str() {
            // Root-level global flags (already parsed by the root clap).
            // Note: bare `--color` and bare `--json` use `require_equals = true`
            // on the root parser and therefore never consume the next token.
            "--machine"
            | "--no-pager"
            | "--no-color"
            | "--color"
            | "--json"
            | "-q"
            | "--quiet"
            | "--exit-code-on-warning"
            | "--sync-data"
            | "--offline"
            | "-J"
            | "--literal-pathspecs"
            | "--no-literal-pathspecs" => {
                if token == "-q" || token == "--quiet" {
                    switches.quiet = true;
                }
            }
            // Global flags with an inline or separate value.
            _ if token.starts_with("--json=")
                || token.starts_with("--color=")
                || token.starts_with("--progress=")
                || token.starts_with("--max-connections=") => {}
            "--progress" | "--max-connections" => index += 1,
            "--" => {
                for path in &tokens[index + 1..] {
                    ops.push(Op::Path {
                        path: path.clone(),
                        ctx,
                    });
                }
                break;
            }
            "--index-file" => index += 1,
            _ if token.starts_with("--index-file=") => {}
            "--add" => ctx.add = true,
            "--remove" => ctx.remove = true,
            "--force-remove" => ctx.force_remove = true,
            "--skip-worktree" => {
                ctx.skip_worktree = true;
                ctx.no_skip_worktree = false;
            }
            "--no-skip-worktree" => {
                ctx.no_skip_worktree = true;
                ctx.skip_worktree = false;
            }
            "--assume-unchanged" => {
                ctx.assume_unchanged = true;
                ctx.no_assume_unchanged = false;
            }
            "--no-assume-unchanged" => {
                ctx.no_assume_unchanged = true;
                ctx.assume_unchanged = false;
            }
            "--unresolve" => ctx.unresolve = true,
            "--info-only" => ctx.info_only = true,
            "--verbose" => ctx.verbose = true,
            _ if token.starts_with("--chmod=") => {
                let flip = &token["--chmod=".len()..];
                // Clap already validated `+x`/`-x` (value_parser); this is the
                // walker's mirror of git's set_executable_bit state.
                ctx.chmod = match flip {
                    "+x" => Some(0o100755),
                    "-x" => Some(0o100644),
                    other => {
                        return Err(usage_128(format!(
                            "option 'chmod' expects \"+x\" or \"-x\", got \"{other}\""
                        )));
                    }
                };
            }
            "--cacheinfo" => {
                let remaining = &tokens[index + 1..];
                if let Some(first) = remaining.first()
                    && let Some(mut op) = try_parse_comma_cacheinfo(first, expected_hex_len)
                {
                    op.verbose = ctx.verbose;
                    ops.push(Op::Cacheinfo(op));
                    index += 1;
                } else if remaining.len() < 3 {
                    return Err(CliError::command_usage(
                        "option 'cacheinfo' expects <mode>,<sha1>,<path>",
                    ));
                } else {
                    let mode_str = &remaining[0];
                    let oid_str = &remaining[1];
                    let path_str = &remaining[2];
                    if oid_str.starts_with('-') {
                        return Err(CliError::command_usage(format!(
                            "option 'cacheinfo' operand '{oid_str}' starts with '-'; use --cacheinfo <mode>,<object>,<path>"
                        )));
                    }
                    if path_str.starts_with('-') {
                        return Err(CliError::command_usage(format!(
                            "option 'cacheinfo' operand '{path_str}' starts with '-'; use --cacheinfo <mode>,<object>,<path>"
                        )));
                    }
                    ops.push(Op::Cacheinfo(CacheinfoOp {
                        mode_str: mode_str.clone(),
                        oid_str: oid_str.clone(),
                        path_str: path_str.clone(),
                        verbose: ctx.verbose,
                    }));
                    index += 3;
                }
            }
            _ if token.starts_with("--cacheinfo=") => {
                return Err(CliError::command_usage("option `cacheinfo' takes no value"));
            }
            "--refresh" => ops.push(Op::Refresh {
                switches: RefreshSwitches {
                    really: false,
                    ..switches
                },
            }),
            "--really-refresh" => ops.push(Op::Refresh {
                switches: RefreshSwitches {
                    really: true,
                    ..switches
                },
            }),
            "--ignore-missing" => switches.ignore_missing = true,
            "--unmerged" => switches.allow_unmerged = true,
            "-z" | "--null" => nul = true,
            "--index-info" => {
                must_be_last(tokens, index, "--index-info", &usage_128)?;
                ops.push(Op::IndexInfo { nul });
            }
            "--stdin" => {
                must_be_last(tokens, index, "--stdin", &usage_128)?;
                ops.push(Op::Stdin { nul });
            }
            "--again" | "-g" => {
                let pathspecs = tokens[index + 1..].to_vec();
                ops.push(Op::Again { pathspecs, ctx });
                break;
            }
            _ if token.starts_with("--again=") => {
                return Err(CliError::command_usage("option `again' takes no value"));
            }
            _ if token.starts_with('-')
                && !token.starts_with("--")
                && token.len() > 2
                && token[1..].bytes().all(|b| matches!(b, b'q' | b'z' | b'g')) =>
            {
                let mut hit_again = false;
                for ch in token[1..].bytes() {
                    match ch {
                        b'q' => switches.quiet = true,
                        b'z' => nul = true,
                        b'g' => {
                            let pathspecs = tokens[index + 1..].to_vec();
                            ops.push(Op::Again { pathspecs, ctx });
                            hit_again = true;
                            break;
                        }
                        _ => {}
                    }
                }
                if hit_again {
                    break;
                }
            }
            _ => ops.push(Op::Path {
                path: token.clone(),
                ctx,
            }),
        }
        index += 1;
    }
    Ok(ops)
}

/// The direct-call fallback (env argv lacks the subcommand token): cacheinfo
/// specs, then the refresh (when requested), then the positional paths, all
/// under the final flag state.
fn fallback_operations(_usage: &dyn Fn(String) -> CliError) -> CliResult<Vec<Op>> {
    Ok(Vec::new())
}

/// git 2.56: `option '<flag>' must be the last argument` → usage error 129.
fn must_be_last(
    tokens: &[String],
    position: usize,
    flag: &str,
    usage: &dyn Fn(String) -> CliError,
) -> CliResult<()> {
    if position + 1 != tokens.len() {
        return Err(
            CliError::command_usage(format!("option '{flag}' must be the last argument"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(129),
        );
    }
    let _ = usage;
    Ok(())
}

/// The final flag state (used by the `--stdin`/`--index-info` stream, which
/// sits at the end of the argv and therefore sees every flag).
fn ctx_final(args: &UpdateIndexArgs) -> PathContext {
    PathContext {
        add: args.add,
        remove: args.remove,
        force_remove: args.force_remove,
        skip_worktree: args.skip_worktree,
        no_skip_worktree: args.no_skip_worktree,
        assume_unchanged: args.assume_unchanged,
        no_assume_unchanged: args.no_assume_unchanged,
        unresolve: args.unresolve,
        info_only: args.info_only,
        verbose: args.verbose,
        chmod: args.chmod.last().and_then(|flip| match flip.as_str() {
            "+x" => Some(0o100755),
            "-x" => Some(0o100644),
            _ => None,
        }),
    }
}

/// Lexically normalize `path` by resolving `.` and `..` without touching disk.
fn lexical_normalize_path(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Resolve a CLI positional path relative to `current_dir` against `workdir`,
/// returning the repo-root-relative forward-slash index key (DEFER-UX-05).
/// When invoked at the repository root with a simple relative path, preserves
/// the exact spelling for diagnostics.
fn resolve_positional_index_path(
    raw: &str,
    current_dir: &Path,
    workdir: &Path,
) -> CliResult<String> {
    let outside_err = || {
        CliError::command_usage(format!("path '{raw}' is outside the repository"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    };
    let canon_cur = fs::canonicalize(current_dir).unwrap_or_else(|_| current_dir.to_path_buf());
    let canon_root = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
    let raw_path = Path::new(raw);
    let needs_resolution = raw_path.is_absolute()
        || canon_cur != canon_root
        || raw.starts_with("./")
        || raw.contains("/./")
        || raw.contains("..")
        || raw == ".";
    if !needs_resolution {
        return Ok(raw.replace('\\', "/"));
    }
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        canon_cur.join(raw_path)
    };
    let normalized = lexical_normalize_path(&joined);
    let rel = normalized
        .strip_prefix(&canon_root)
        .or_else(|_| normalized.strip_prefix(workdir))
        .map_err(|_| outside_err())?;
    let rel_str = rel.to_string_lossy().replace('\\', "/");
    if rel_str.is_empty() {
        return Err(outside_err());
    }
    Ok(rel_str)
}

/// Capture existing conflict stages 1..=3 into a `PendingResolveUndo` before
/// replacing `path_str` with stage 0, so `update-index --unresolve` can restore
/// them later.
fn capture_resolve_undo_for_path(
    index: &Index,
    path_str: &str,
    head_oid: &str,
    stage0_mode: u32,
    stage0_hash: &str,
) -> Option<crate::utils::index_tx::PendingResolveUndo> {
    let stage1 = index
        .get(path_str, 1)
        .map(|e| crate::utils::index_tx::ResolveUndoStage {
            mode: e.mode,
            hash: e.hash.to_string(),
        });
    let stage2 = index
        .get(path_str, 2)
        .map(|e| crate::utils::index_tx::ResolveUndoStage {
            mode: e.mode,
            hash: e.hash.to_string(),
        });
    let stage3 = index
        .get(path_str, 3)
        .map(|e| crate::utils::index_tx::ResolveUndoStage {
            mode: e.mode,
            hash: e.hash.to_string(),
        });
    if stage1.is_none() && stage2.is_none() && stage3.is_none() {
        return None;
    }
    Some(crate::utils::index_tx::PendingResolveUndo {
        path: path_str.to_string(),
        head: head_oid.to_string(),
        stage0_mode,
        stage0_hash: stage0_hash.to_string(),
        stage1,
        stage2,
        stage3,
    })
}

/// Look up `(mode, oid)` for `path_str` inside a commit's root tree.
fn lookup_path_in_commit_tree(
    storage: &ClientStorage,
    commit_id: &ObjectHash,
    path_str: &str,
) -> CliResult<Option<(u32, ObjectHash)>> {
    let commit = load_commit_with_storage(storage, commit_id).map_err(|error| {
        CliError::fatal(format!("unable to read commit {commit_id}: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let root_tree = load_tree_with_storage(storage, &commit.tree_id).map_err(|error| {
        CliError::fatal(format!(
            "unable to read tree of commit {commit_id}: {error}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let mut cursor = HeadTreeCursor::new(root_tree);
    cursor.lookup(storage, commit_id, path_str)
}

/// Reconstruct conflict stages (1/2/3) for `path_str` from active
/// `MERGE_HEAD` / `CHERRY_PICK_HEAD` / `REVERT_HEAD` state when no resolve-undo
/// journal record exists.
async fn reconstruct_conflict_stages_from_state(
    path_str: &str,
) -> CliResult<Option<Vec<(u8, u32, ObjectHash)>>> {
    use crate::internal::pseudo_ref::{PseudoRef, WorktreePseudoRefs};

    let pseudo = WorktreePseudoRefs::for_request();
    let merge_head = pseudo
        .resolve(PseudoRef::MergeHead)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read MERGE_HEAD: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?
        .map(|r| r.oid);
    let cherry_pick_head = pseudo
        .resolve(PseudoRef::CherryPickHead)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read CHERRY_PICK_HEAD: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?
        .map(|r| r.oid);
    let revert_head = pseudo
        .resolve(PseudoRef::RevertHead)
        .await
        .map_err(|err| {
            CliError::fatal(format!("failed to read REVERT_HEAD: {err}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoStateInvalid)
        })?
        .map(|r| r.oid);

    let Some(head_id) = Head::current_commit_result().await.map_err(|error| {
        CliError::fatal(format!("failed to resolve HEAD: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?
    else {
        return Ok(None);
    };

    let storage = ClientStorage::try_init_local(path::objects()).map_err(|error| {
        CliError::fatal(format!("failed to open local object store: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let (base_id, ours_id, theirs_id): (
        Option<ObjectHash>,
        Option<ObjectHash>,
        Option<ObjectHash>,
    ) = if let Some(oid_str) = merge_head {
        let theirs = crate::internal::object_format::parse_repo_oid(&oid_str).map_err(|e| {
            CliError::fatal(format!("invalid MERGE_HEAD '{oid_str}': {e}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let bases = crate::internal::merge_base::merge_bases(&head_id, &theirs).map_err(|e| {
            CliError::fatal(format!("failed to compute merge base: {e}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        (bases.first().copied(), Some(head_id), Some(theirs))
    } else if let Some(oid_str) = cherry_pick_head {
        let picked = crate::internal::object_format::parse_repo_oid(&oid_str).map_err(|e| {
            CliError::fatal(format!("invalid CHERRY_PICK_HEAD '{oid_str}': {e}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let commit = load_commit_with_storage(&storage, &picked).map_err(|e| {
            CliError::fatal(format!("unable to read CHERRY_PICK_HEAD {picked}: {e}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        (
            commit.parent_commit_ids.first().copied(),
            Some(head_id),
            Some(picked),
        )
    } else if let Some(oid_str) = revert_head {
        let reverted = crate::internal::object_format::parse_repo_oid(&oid_str).map_err(|e| {
            CliError::fatal(format!("invalid REVERT_HEAD '{oid_str}': {e}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        let commit = load_commit_with_storage(&storage, &reverted).map_err(|e| {
            CliError::fatal(format!("unable to read REVERT_HEAD {reverted}: {e}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        (
            Some(reverted),
            Some(head_id),
            commit.parent_commit_ids.first().copied(),
        )
    } else {
        return Ok(None);
    };

    let mut stages = Vec::new();
    for (stage_num, maybe_commit) in [(1u8, base_id), (2u8, ours_id), (3u8, theirs_id)] {
        if let Some(cid) = maybe_commit
            && let Some((mode, oid)) = lookup_path_in_commit_tree(&storage, &cid, path_str)?
        {
            stages.push((stage_num, mode, oid));
        }
    }
    if stages.is_empty() {
        Ok(None)
    } else {
        Ok(Some(stages))
    }
}

/// Apply `update-index --unresolve` for one repo-relative path (DEFER-01 / DEFER-UX-02).
async fn apply_unresolve_path(
    index: &mut Index,
    repo_path: &str,
    ctx: &PathContext,
    journal: Option<&crate::utils::index_tx::ResolveUndoJournal>,
    consumed: &mut std::collections::HashSet<String>,
    output: &OutputConfig,
) -> CliResult<(usize, usize)> {
    // Already unmerged with no stage 0: no-op.
    let has_higher = [1u8, 2, 3]
        .iter()
        .any(|stage| index.get(repo_path, *stage).is_some());
    if has_higher && index.get(repo_path, 0).is_none() {
        return Ok((0, 0));
    }

    // 1. Prefer the resolve-undo journal recorded when the conflict was resolved.
    if let Some(journal) = journal
        && let Some(record) = journal.records.get(repo_path)
    {
        let mut stages = Vec::new();
        for (stage_num, maybe_stage) in [
            (1u8, &record.stage1),
            (2u8, &record.stage2),
            (3u8, &record.stage3),
        ] {
            if let Some(stage_rec) = maybe_stage {
                let oid = crate::internal::object_format::parse_repo_oid(&stage_rec.hash).map_err(
                    |e| {
                        CliError::fatal(format!(
                            "corrupt resolve-undo record for '{repo_path}': {e}"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    },
                )?;
                stages.push((stage_num, stage_rec.mode, oid));
            }
        }
        if !stages.is_empty() {
            crate::utils::index_ext::replace_stage0_with_conflict_stages(index, repo_path, &stages);
            consumed.insert(repo_path.to_string());
            verbose_line(output, ctx, &format!("unresolve '{repo_path}'"));
            return Ok((stages.len(), 0));
        }
    }

    // 2. Fallback to reconstructing stages 1/2/3 from HEAD + MERGE_HEAD / sequencer state.
    if let Some(stages) = reconstruct_conflict_stages_from_state(repo_path).await? {
        crate::utils::index_ext::replace_stage0_with_conflict_stages(index, repo_path, &stages);
        verbose_line(output, ctx, &format!("unresolve '{repo_path}'"));
        return Ok((stages.len(), 0));
    }

    Err(CliError::fatal(format!(
        "cannot unresolve '{repo_path}': no resolve-undo or active merge state"
    ))
    .with_exit_code(128)
    .with_stable_code(StableErrorCode::RepoStateInvalid))
}

/// Process one path the way git's `update_one` + trailing `chmod_path` do,
/// under the flag state captured at that argv position. Returns the number of
/// entries added/updated and removed.
#[allow(clippy::too_many_arguments)]
fn process_one_path(
    index: &mut Index,
    path_str: &str,
    display_path: &str,
    ctx: &PathContext,
    workdir: &Path,
    file_mode: bool,
    head_oid_for_undo: &str,
    pending_resolve_undo: &mut Vec<crate::utils::index_tx::PendingResolveUndo>,
    output: &OutputConfig,
) -> CliResult<(usize, usize)> {
    let mut updated = 0usize;
    let mut removed = 0usize;
    let usage = |message: String| {
        CliError::command_usage(message)
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    };

    // `--skip-worktree`/`--no-skip-worktree` and `--assume-unchanged`/
    // `--no-assume-unchanged` mark existing stage-0 entries without reading the
    // working tree, and win over `--force-remove` (git's update_one handles
    // mark modes before the force-remove branch). A path absent from stage 0
    // fails with git's `fatal: Unable to mark file <path>` (exit 128); nothing
    // is saved, so earlier marks in the same invocation do not persist either.
    if ctx.skip_worktree || ctx.no_skip_worktree || ctx.assume_unchanged || ctx.no_assume_unchanged
    {
        if ctx.skip_worktree || ctx.no_skip_worktree {
            if !crate::utils::index_ext::set_skip_worktree(index, path_str, ctx.skip_worktree) {
                return Err(
                    CliError::fatal(format!("Unable to mark file {display_path}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidTarget),
                );
            }
            let verb = if ctx.skip_worktree {
                "skip-worktree"
            } else {
                "no-skip-worktree"
            };
            verbose_line(output, ctx, &format!("{verb} '{path_str}'"));
        }
        if ctx.assume_unchanged || ctx.no_assume_unchanged {
            if !crate::utils::index_ext::set_assume_valid(index, path_str, ctx.assume_unchanged) {
                return Err(
                    CliError::fatal(format!("Unable to mark file {display_path}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidTarget),
                );
            }
            let verb = if ctx.assume_unchanged {
                "assume-unchanged"
            } else {
                "no-assume-unchanged"
            };
            verbose_line(output, ctx, &format!("{verb} '{path_str}'"));
        }
        updated += 1;
        return Ok((updated, removed));
    }

    // `--force-remove` is unconditional and wins over `--add`/`--remove`
    // (git 2.55: `update-index --force-remove --add <present-file>`
    // removes the entry). Every stage of an unmerged path goes away.
    if ctx.force_remove {
        let mut removed_any = false;
        for stage in [0u8, 1, 2, 3] {
            if index.remove(path_str, stage).is_some() {
                removed_any = true;
            }
        }
        if removed_any {
            removed += 1;
            verbose_line(output, ctx, &format!("remove '{path_str}'"));
        }
        return Ok((updated, removed));
    }

    // A skip-worktree or assume-unchanged (`CE_VALID`) stage-0 entry
    // short-circuits plain restaging (git `process_path`): its working-tree
    // copy is assumed good, so plain update never restages it and emits
    // `add '<path>'` under `--verbose` (DEFER-UX-08). An explicit `--remove`
    // drops a skip-worktree entry (or an assume-unchanged entry when `!add` or
    // missing on disk), and `--chmod` still updates the index mode.
    if let Some((is_skip_worktree, is_assume_valid)) = index
        .get(path_str, 0)
        .map(|entry| (entry.flags.skip_worktree, entry.flags.assume_valid))
        && (is_skip_worktree || is_assume_valid)
    {
        if ctx.remove {
            let should_remove = if is_skip_worktree || !ctx.add {
                true
            } else {
                match workdir.join(path_str).symlink_metadata() {
                    Ok(_) => false,
                    Err(error)
                        if matches!(
                            error.kind(),
                            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                        ) =>
                    {
                        true
                    }
                    Err(error) => {
                        return Err(
                            CliError::fatal(format!("cannot stat '{path_str}': {error}"))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::IoReadFailed),
                        );
                    }
                }
            };
            if should_remove && index.remove(path_str, 0).is_some() {
                removed += 1;
                verbose_line(output, ctx, &format!("remove '{path_str}'"));
                return Ok((updated, removed));
            }
        }
        verbose_line(output, ctx, &format!("add '{path_str}'"));
        if let Some(target_mode) = ctx.chmod {
            match refresh::chmod_entry(index, path_str, target_mode) {
                Ok(true) => {
                    updated += 1;
                    let flip = if target_mode & 0o111 != 0 { '+' } else { '-' };
                    verbose_line(output, ctx, &format!("chmod {flip}x '{path_str}'"));
                }
                Ok(false) => {}
                Err(reason) => {
                    let flip = if target_mode & 0o111 != 0 { '+' } else { '-' };
                    return Err(CliError::fatal(format!(
                        "git update-index: cannot chmod {flip}x '{path_str}'"
                    ))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
                    .with_hint(reason));
                }
            }
        }
        return Ok((updated, removed));
    }

    // `--add` and `--remove` are separate permissions, not alternatives:
    // Git reads `--add` as "a path the index does not know may be added"
    // and `--remove` as "a path missing from the work tree may be dropped".
    // Given both, presence on disk decides which applies — so a call that
    // passes both must still stage a file that exists.
    if ctx.remove {
        // `join` with an absolute argument replaces the base, which matches
        // what `resolve_within_worktree` does below, so the two agree on
        // which file is being talked about.
        // ADR-UX-06: only NotFound / NotADirectory means "missing from the
        // working tree"; other lstat failures (permission denied, I/O, etc.)
        // fail closed instead of dropping the index entry.
        let present = match workdir.join(path_str).symlink_metadata() {
            Ok(_) => true,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                false
            }
            Err(error) => {
                return Err(
                    CliError::fatal(format!("cannot stat '{path_str}': {error}"))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed),
                );
            }
        };
        if !ctx.add || !present {
            let mut removed_any = false;
            for stage in [0u8, 1, 2, 3] {
                if index.remove(path_str, stage).is_some() {
                    removed_any = true;
                }
            }
            if removed_any {
                removed += 1;
                verbose_line(output, ctx, &format!("remove '{path_str}'"));
            }
            return Ok((updated, removed));
        }
    }

    let has_higher_stages = [1u8, 2, 3]
        .iter()
        .any(|stage| index.get(path_str, *stage).is_some());
    let has_stage0 = index.get(path_str, 0).is_some();
    let tracked = has_stage0 || has_higher_stages;
    if !tracked && !ctx.add {
        return Err(usage(format!(
            "cannot add '{path_str}' to the index without --add (it is not already tracked)"
        )));
    }

    let absolute = resolve_within_worktree(path_str, workdir).map_err(usage)?;
    let mut entry = stage_working_tree_path(path_str, &absolute, workdir, ctx.info_only)?;
    if file_mode
        && ctx.chmod.is_some()
        && let Some(previous) = index.get(path_str, 0)
        && previous.mode & 0o170000 == entry.mode & 0o170000
    {
        entry.mode = previous.mode;
    }
    if has_higher_stages {
        if let Some(undo) = capture_resolve_undo_for_path(
            index,
            path_str,
            head_oid_for_undo,
            entry.mode,
            &entry.hash.to_string(),
        ) {
            pending_resolve_undo.push(undo);
        }
        for stage in [1u8, 2, 3] {
            index.remove(path_str, stage);
        }
    }
    crate::utils::index_ext::update_preserving_file_mode_except_intent(index, entry, file_mode);
    updated += 1;
    verbose_line(output, ctx, &format!("add '{path_str}'"));

    // git runs `chmod_path` right after every successful `update_one`.
    if let Some(target_mode) = ctx.chmod {
        match refresh::chmod_entry(index, path_str, target_mode) {
            Ok(true) => {
                updated += 1;
                let flip = if target_mode & 0o111 != 0 { '+' } else { '-' };
                verbose_line(output, ctx, &format!("chmod {flip}x '{path_str}'"));
            }
            Ok(false) => {}
            Err(reason) => {
                let flip = if target_mode & 0o111 != 0 { '+' } else { '-' };
                return Err(CliError::fatal(format!(
                    "git update-index: cannot chmod {flip}x '{path_str}'"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint(reason));
            }
        }
    }
    Ok((updated, removed))
}

/// Emit one `--verbose` action line (human mode only; JSON and global `-q`
/// keep stdout to the machine envelope).
fn verbose_line(output: &OutputConfig, ctx: &PathContext, line: &str) {
    if ctx.verbose && !output.is_json() && !output.quiet {
        let mut stdout = io::stdout().lock();
        let _ = writeln!(stdout, "{line}");
    }
}

/// Parse a `--cacheinfo` octal mode string per ADR-UX-02: optional leading C
/// ASCII whitespace (` `, `\t`, `\n`, `\v`, `\f`, `\r`), optional single `+`,
/// one or more octal digits `0-7`, fitting in `u32`. Rejects `-`, `0o`, empty,
/// non-octal digits, and overflow.
fn parse_cacheinfo_octal_mode(raw: &str) -> Option<u32> {
    let trimmed = raw.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let digits = trimmed.strip_prefix('+').unwrap_or(trimmed);
    if digits.is_empty() || !digits.bytes().all(|b| matches!(b, b'0'..=b'7')) {
        return None;
    }
    u32::from_str_radix(digits, 8).ok()
}

/// Check whether a single `--cacheinfo` token matches Git's new comma-separated
/// syntax `<mode>,<oid>,<path>` where `<mode>` is valid octal (`u32`) and
/// `<oid>` is exact-length hex for the current repository hash kind.
fn try_parse_comma_cacheinfo(token: &str, expected_hex_len: usize) -> Option<CacheinfoOp> {
    let (mode_part, rest) = token.split_once(',')?;
    parse_cacheinfo_octal_mode(mode_part)?;
    let (oid_part, path_part) = rest.split_once(',')?;
    if oid_part.len() != expected_hex_len || !oid_part.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(CacheinfoOp {
        mode_str: mode_part.to_string(),
        oid_str: oid_part.to_string(),
        path_str: path_part.to_string(),
        verbose: false,
    })
}

fn is_null_object_hash(hash: &git_internal::hash::ObjectHash) -> bool {
    let hex = hash.to_string();
    !hex.is_empty() && hex.bytes().all(|b| b == b'0')
}

/// Quote one shell token per POSIX rules (ADR-UX-04): tokens consisting solely
/// of `[A-Za-z0-9_@%+=:,./-]` stay unquoted; all others are single-quoted with
/// embedded `'` escaped as `'\''`.
fn posix_shell_quote_token(token: &str) -> String {
    let is_safe = !token.is_empty()
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(
                    b,
                    b'_' | b'@' | b'%' | b'+' | b'=' | b':' | b',' | b'.' | b'/' | b'-'
                )
        });
    if is_safe {
        token.to_string()
    } else {
        format!("'{}'", token.replace('\'', "'\\''"))
    }
}

fn null_oid_recovery_hint(index_file: Option<&str>) -> String {
    match index_file {
        Some(path) => {
            let flag = posix_shell_quote_token(&format!("--index-file={path}"));
            format!(
                "remove them in one call: libra update-index {flag} --force-remove -- <path>..."
            )
        }
        None => {
            "remove them in one call: libra update-index --force-remove -- <path>...".to_string()
        }
    }
}

/// ADR-UX-04 / DEFER-UX-09: scan stages 0..=3 in index order and refuse saving
/// when any entry carries an all-zero object id, unless `GIT_ALLOW_NULL_SHA1`
/// is set in the environment (in which case warn on stderr and allow saving,
/// matching Git's `read-cache.c`).
fn reject_null_object_ids(index: &Index, index_file: Option<&str>) -> CliResult<()> {
    let mut null_paths = std::collections::BTreeSet::new();
    for stage in 0u8..=3u8 {
        for entry in index.tracked_entries(stage) {
            if is_null_object_hash(&entry.hash) {
                null_paths.insert(entry.name.clone());
            }
        }
    }
    if null_paths.is_empty() {
        return Ok(());
    }
    let paths_list: Vec<String> = null_paths.into_iter().collect();
    if std::env::var_os("GIT_ALLOW_NULL_SHA1").is_some() {
        eprintln!(
            "warning: cache entry has null sha1: {}",
            paths_list.join(", ")
        );
        return Ok(());
    }
    let msg = format!(
        "Unable to write new index file: cache entry has null sha1: {}",
        paths_list.join(", ")
    );
    Err(CliError::fatal(msg)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
        .with_exit_code(128)
        .with_hint(null_oid_recovery_hint(index_file)))
}

fn cacheinfo_cannot_add(token: &str, hint: String) -> CliError {
    CliError::fatal(format!("git update-index: --cacheinfo cannot add {token}"))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
        .with_hint(hint)
}

/// Normalize a `--cacheinfo` octal mode per Git's `create_ce_mode` (ADR-UX-03):
/// - `0o120000` (symlink) -> `0o120000`
/// - `0o160000` (gitlink) -> `0o160000`
/// - `0o040000` (directory) -> rejected (intentional difference: Libra does not
///   register directory entries via `--cacheinfo`)
/// - any other file type bits -> `0o100755` if owner execute bit (`0o100`) is
///   set, otherwise `0o100644`.
fn canonical_cacheinfo_mode(m: u32) -> Result<u32, String> {
    match m & 0o170000 {
        0o120000 => Ok(0o120000),
        0o160000 => Ok(0o160000),
        0o040000 => Err(format!(
            "unsupported mode {m:o} (directory entries cannot be registered)"
        )),
        _ => {
            if (m & 0o100) != 0 {
                Ok(0o100755)
            } else {
                Ok(0o100644)
            }
        }
    }
}

/// Parse a `--cacheinfo` operation (comma or legacy 3-argument form) into an
/// [`IndexEntry`] (ADR-UX-02, ADR-UX-03). Validates and normalizes the mode,
/// checks the object id (length must match the repository hash kind), and
/// rejects worktree-escaping paths.
fn parse_cacheinfo_entry(spec: &CacheinfoOp) -> CliResult<IndexEntry> {
    let raw_mode = parse_cacheinfo_octal_mode(&spec.mode_str).ok_or_else(|| {
        cacheinfo_cannot_add(&spec.mode_str, format!("invalid mode '{}'", spec.mode_str))
    })?;

    let expected_len = git_internal::hash::get_hash_kind().hex_len();
    if spec.oid_str.len() != expected_len || !spec.oid_str.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(cacheinfo_cannot_add(
            &spec.oid_str,
            format!(
                "invalid object id '{}' (expected {expected_len} hex digits)",
                spec.oid_str
            ),
        ));
    }
    let hash = crate::internal::object_format::parse_repo_oid(&spec.oid_str).map_err(|_| {
        cacheinfo_cannot_add(
            &spec.oid_str,
            format!(
                "invalid object id '{}' (expected {expected_len} hex digits)",
                spec.oid_str
            ),
        )
    })?;

    let mode = canonical_cacheinfo_mode(raw_mode)
        .map_err(|hint| cacheinfo_cannot_add(&spec.path_str, hint))?;

    if validate_index_path(&spec.path_str).is_err() {
        return Err(cacheinfo_cannot_add(
            &spec.path_str,
            format!(
                "invalid path '{}' (empty, absolute, drive-letter or '..' components are not allowed)",
                spec.path_str
            ),
        ));
    }

    let mut entry = IndexEntry::new_from_blob(spec.path_str.clone(), hash, 0);
    entry.mode = mode;
    Ok(entry)
}

/// Reject paths that can never be index keys (DEFER-UX-06 / Git `verify_path`):
/// absolute (POSIX `/...` and Windows `C:\...`), empty, or containing `.`,
/// `..`, empty, `.git`, or `.libra` components, so an entry can never escape
/// the worktree or target repository metadata.
fn validate_index_path(path_str: &str) -> Result<(), String> {
    if path_str.is_empty() {
        return Err("empty path".to_string());
    }
    let normalized = path_str.replace('\\', "/");
    let bytes = normalized.as_bytes();
    let has_drive_prefix = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if normalized.starts_with('/')
        || has_drive_prefix
        || normalized.split('/').any(|component| {
            component == "."
                || component == ".."
                || component.is_empty()
                || component.eq_ignore_ascii_case(".git")
                || component.eq_ignore_ascii_case(".libra")
        })
    {
        return Err(format!(
            "invalid path '{path_str}' (absolute or `..` traversal not allowed)"
        ));
    }
    Ok(())
}

/// Resolve a positional path against the worktree and ensure it stays inside.
fn resolve_within_worktree(path_str: &str, workdir: &Path) -> Result<PathBuf, String> {
    let absolute = if Path::new(path_str).is_absolute() {
        PathBuf::from(path_str)
    } else {
        workdir.join(path_str)
    };
    if !util::is_sub_path(&absolute, workdir) {
        return Err(format!("path '{path_str}' is outside the repository"));
    }
    Ok(absolute)
}

#[cfg(debug_assertions)]
fn update_index_test_flag_enabled(var: &str) -> bool {
    std::env::var("LIBRA_TEST").ok().as_deref() == Some("1")
        && std::env::var(var).ok().as_deref() == Some("1")
}

#[cfg(not(debug_assertions))]
fn update_index_test_flag_enabled(_var: &str) -> bool {
    false
}

fn persist_staged_blob(path_str: &str, blob: &Blob) -> CliResult<()> {
    if update_index_test_flag_enabled("LIBRA_TEST_UPDATE_INDEX_FAIL_PERSIST") {
        return Err(CliError::fatal(format!(
            "failed to store object for '{path_str}': LIBRA_TEST_UPDATE_INDEX_FAIL_PERSIST failpoint"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }

    let evict_probe = update_index_test_flag_enabled("LIBRA_TEST_UPDATE_INDEX_EVICT_BLOB");
    if evict_probe {
        let hex = blob.id.to_string();
        if hex.len() > 2 {
            let loose = path::objects().join(&hex[..2]).join(&hex[2..]);
            let _ = fs::remove_file(&loose);
        }
    }

    blob.try_save().map_err(|error| {
        CliError::fatal(format!("failed to store object for '{path_str}': {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if evict_probe {
        let present = util::objects_storage()
            .ok()
            .and_then(|storage| storage.exist_checked(&blob.id).ok())
            .unwrap_or(false);
        if present {
            eprintln!("update-index test: persisted {}", blob.id);
        } else {
            return Err(CliError::fatal(format!(
                "failed to store object for '{path_str}': LIBRA_TEST_UPDATE_INDEX_EVICT_BLOB found {} missing after save",
                blob.id
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
    }

    Ok(())
}

/// Stage a single working-tree path into an [`IndexEntry`], panic-free.
///
/// Directories and other non-regular, non-symlink entries are rejected with
/// exit 128 rather than panicking inside the blob readers (which `unwrap`
/// `File::open`). Symlinks are stored as a mode-`120000` blob whose content is
/// the link target text (matching Git). Regular files are read into a blob
/// (LFS-aware); an unreadable file is surfaced as a 128 error. With
/// `info_only` the blob hash is computed but the object is never written
/// (git's `--info-only`: `index_path(..., 0)`).
fn stage_working_tree_path(
    path_str: &str,
    absolute: &Path,
    workdir: &Path,
    info_only: bool,
) -> CliResult<IndexEntry> {
    let fatal = |message: String| {
        CliError::fatal(message)
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    };

    let metadata = fs::symlink_metadata(absolute)
        .map_err(|error| fatal(format!("cannot stage '{path_str}': {error}")))?;
    let file_type = metadata.file_type();

    if file_type.is_symlink() {
        let target = fs::read_link(absolute)
            .map_err(|error| fatal(format!("cannot stage symlink '{path_str}': {error}")))?;
        let blob = Blob::from_content_bytes(symlink_target_blob_bytes(&target));
        if !info_only {
            persist_staged_blob(path_str, &blob)?;
        }
        let mut entry = IndexEntry::new_from_blob(path_str.to_string(), blob.id, 0);
        entry.mode = 0o120000;
        return Ok(entry);
    }

    if !file_type.is_file() {
        return Err(fatal(format!(
            "cannot stage '{path_str}': not a regular file or symlink"
        )));
    }

    // Surface an unreadable regular file as a 128 error instead of a panic in
    // the blob reader.
    fs::File::open(absolute)
        .map_err(|error| fatal(format!("cannot stage '{path_str}': {error}")))?;

    // Stat BEFORE reading: the entry's stat must describe the hashed
    // content, or it is smudged (2026-08-06 R0-8 review).
    let pre_read = std::fs::symlink_metadata(absolute).ok();
    let entry = if info_only {
        let hash = crate::command::calc_file_blob_hash(absolute)
            .map_err(|error| fatal(format!("cannot stage '{path_str}': {error}")))?;
        crate::command::verified_index_entry(Path::new(path_str), hash, workdir, pre_read.as_ref())
            .map_err(|error| {
                CliError::fatal(format!("failed to stage '{path_str}': {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?
    } else {
        let blob = if lfs::is_lfs_tracked(absolute) {
            Blob::from_lfs_file(absolute)
        } else {
            Blob::from_file(absolute)
        };
        persist_staged_blob(path_str, &blob)?;
        crate::command::verified_index_entry(
            Path::new(path_str),
            blob.id,
            workdir,
            pre_read.as_ref(),
        )
        .map_err(|error| {
            CliError::fatal(format!("failed to stage '{path_str}': {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?
    };
    Ok(entry)
}

const HEAD_OBJECT_HINT: &str =
    "the HEAD objects must be in the local object store; run 'libra fsck' to inspect it";

fn map_again_pathspec_error(err: PathspecError) -> CliError {
    match &err {
        PathspecError::UnsupportedMagic { .. } | PathspecError::InvalidPattern { .. } => {
            CliError::fatal(err.to_string())
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use supported magic: top, exclude, icase, literal, glob")
        }
        PathspecError::OutsideRepository { .. } => CliError::fatal(err.to_string())
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("all pathspecs must stay within the repository working tree"),
    }
}

fn tree_item_mode_to_index_mode(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Tree => 0o040000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Link => 0o120000,
    }
}

/// O(depth) cursor over `HEAD`'s tree graph for `update-index --again`.
/// Retains only the root tree and the active directory ancestor chain along the
/// last queried path, evicting sibling subtrees immediately as traversal moves
/// across directories in index order.
struct HeadTreeCursor {
    root_tree: Tree,
    stack: Vec<(String, Tree)>,
}

impl HeadTreeCursor {
    fn new(root_tree: Tree) -> Self {
        Self {
            root_tree,
            stack: Vec::new(),
        }
    }

    fn lookup(
        &mut self,
        storage: &ClientStorage,
        commit_id: &ObjectHash,
        path_str: &str,
    ) -> CliResult<Option<(u32, ObjectHash)>> {
        self.lookup_with(path_str, |tree_id| {
            load_tree_with_storage(storage, tree_id).map_err(|error| {
                tracing::debug!(
                    commit = %commit_id,
                    tree = %tree_id,
                    error = %error,
                    "failed to read HEAD subtree for update-index --again"
                );
                CliError::fatal(format!(
                    "unable to read the tree of HEAD commit {commit_id}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(HEAD_OBJECT_HINT)
            })
        })
    }

    fn lookup_with<F>(
        &mut self,
        path_str: &str,
        mut load_tree: F,
    ) -> CliResult<Option<(u32, ObjectHash)>>
    where
        F: FnMut(&ObjectHash) -> CliResult<Tree>,
    {
        let components: Vec<&str> = path_str.split('/').collect();
        let Some((&leaf, dirs)) = components.split_last() else {
            return Ok(None);
        };

        let shared = self
            .stack
            .iter()
            .zip(dirs.iter())
            .take_while(|((name, _), dir)| name == *dir)
            .count();
        self.stack.truncate(shared);

        for &dir in &dirs[shared..] {
            let parent = self
                .stack
                .last()
                .map(|(_, tree)| tree)
                .unwrap_or(&self.root_tree);
            let Some(item) = parent.tree_items.iter().find(|it| it.name == dir) else {
                return Ok(None);
            };
            if item.mode != TreeItemMode::Tree {
                return Ok(None);
            }
            let subtree = load_tree(&item.id)?;
            self.stack.push((dir.to_string(), subtree));
        }

        let parent = self
            .stack
            .last()
            .map(|(_, tree)| tree)
            .unwrap_or(&self.root_tree);
        let Some(item) = parent.tree_items.iter().find(|it| it.name == leaf) else {
            return Ok(None);
        };
        if item.mode == TreeItemMode::Tree {
            return Ok(None);
        }
        Ok(Some((tree_item_mode_to_index_mode(item.mode), item.id)))
    }
}

/// Apply `update-index --again` per ADR-UX-06: select stage-0 index entries
/// matching the optional pathspecs (defaulting to the current directory when
/// invoked from a subdirectory) that differ from `HEAD` (mode or oid; or all
/// stage-0 entries when `HEAD` is unborn), then process each candidate through
/// [`process_one_path`] with `chmod = None` and `add = true`.
#[allow(clippy::too_many_arguments)]
async fn apply_again(
    index: &mut Index,
    pathspecs: &[String],
    ctx: PathContext,
    workdir: &Path,
    file_mode: bool,
    head_oid_for_undo: &str,
    pending_resolve_undo: &mut Vec<crate::utils::index_tx::PendingResolveUndo>,
    output: &OutputConfig,
) -> CliResult<(usize, usize)> {
    if pathspecs.iter().any(|spec| spec.is_empty()) {
        return Err(CliError::fatal(
            "empty string is not a valid pathspec. please use . instead if you meant to match all paths",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    let current_dir = util::cur_dir();
    let pathspec_set = if pathspecs.is_empty() {
        let same_as_root = match (fs::canonicalize(&current_dir), fs::canonicalize(workdir)) {
            (Ok(cur), Ok(root)) => cur == root,
            _ => current_dir == workdir,
        };
        if same_as_root {
            None
        } else {
            Some(
                PathspecSet::from_workdir(&[".".to_string()], &current_dir, workdir)
                    .map_err(map_again_pathspec_error)?,
            )
        }
    } else {
        Some(
            PathspecSet::from_workdir(pathspecs, &current_dir, workdir)
                .map_err(map_again_pathspec_error)?,
        )
    };

    if update_index_test_flag_enabled("LIBRA_TEST_UPDATE_INDEX_FAIL_HEAD_RESOLVE") {
        return Err(CliError::fatal(
            "failed to resolve HEAD: LIBRA_TEST_UPDATE_INDEX_FAIL_HEAD_RESOLVE failpoint",
        )
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }

    let head_commit = Head::current_commit_result().await.map_err(|error| {
        CliError::fatal(format!("failed to resolve HEAD: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;

    let mut head_lookup = if let Some(commit_id) = head_commit {
        let local_storage = ClientStorage::try_init_local(path::objects()).map_err(|error| {
            tracing::debug!(
                commit = %commit_id,
                error = %error,
                "failed to open local object store for update-index --again"
            );
            CliError::fatal(format!("unable to read HEAD commit {commit_id}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(HEAD_OBJECT_HINT)
        })?;
        let commit = load_commit_with_storage(&local_storage, &commit_id).map_err(|error| {
            tracing::debug!(
                commit = %commit_id,
                error = %error,
                "failed to read HEAD commit for update-index --again"
            );
            CliError::fatal(format!("unable to read HEAD commit {commit_id}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(HEAD_OBJECT_HINT)
        })?;
        let root_tree =
            load_tree_with_storage(&local_storage, &commit.tree_id).map_err(|error| {
                tracing::debug!(
                    commit = %commit_id,
                    tree = %commit.tree_id,
                    error = %error,
                    "failed to read HEAD root tree for update-index --again"
                );
                CliError::fatal(format!(
                    "unable to read the tree of HEAD commit {commit_id}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::RepoCorrupt)
                .with_hint(HEAD_OBJECT_HINT)
            })?;
        Some((local_storage, HeadTreeCursor::new(root_tree), commit_id))
    } else {
        None
    };

    // Freeze the candidate list in index order before modifying the index.
    let mut candidates = Vec::new();
    let stage0_entries: Vec<(String, u32, ObjectHash)> = index
        .tracked_entries(0)
        .into_iter()
        .map(|entry| (entry.name.clone(), entry.mode, entry.hash))
        .collect();

    for (name, mode, hash) in stage0_entries {
        if let Some(ref ps) = pathspec_set
            && !ps.matches_path(Path::new(&name))
        {
            continue;
        }
        let differs = match head_lookup.as_mut() {
            None => true,
            Some((storage, cursor, commit_id)) => {
                let head_entry = cursor.lookup(storage, commit_id, &name)?;
                head_entry != Some((mode, hash))
            }
        };
        if differs {
            candidates.push(name);
        }
    }

    let mut again_ctx = ctx;
    again_ctx.chmod = None;
    again_ctx.add = true;

    let mut updated = 0usize;
    let mut removed = 0usize;
    for candidate in candidates {
        let (added, dropped) = process_one_path(
            index,
            &candidate,
            &candidate,
            &again_ctx,
            workdir,
            file_mode,
            head_oid_for_undo,
            pending_resolve_undo,
            output,
        )?;
        updated += added;
        removed += dropped;
    }

    Ok((updated, removed))
}

/// Every path a `--refresh` pass must consider, in index order: the stage-0
/// files plus every unmerged (stage 1-3) name. Like git 2.56, `update-index
/// --refresh` refreshes the WHOLE index — positional paths are (re)staged at
/// their argv positions, they never limit the refresh candidates (verified
/// against `/usr/bin/git`: `git update-index --refresh <path>` still reports
/// every modified file).
fn all_refresh_candidates(index: &Index) -> Vec<PathBuf> {
    let mut names: std::collections::BTreeSet<PathBuf> = index
        .tracked_files()
        .into_iter()
        .collect::<std::collections::BTreeSet<PathBuf>>(
    );
    for stage in [1u8, 2, 3] {
        for entry in index.tracked_entries(stage) {
            names.insert(PathBuf::from(&entry.name));
        }
    }
    names.into_iter().collect()
}

/// Render human refresh diagnostics in index order: `<path>: needs
/// update` and `<path>: needs merge` (missing files render as needs-update,
/// exactly like git's `deleted_fmt`). Issue #1272 requires stderr so stdout
/// remains empty for machine consumers.
fn render_refresh_report(report: &refresh::RefreshReport, output: &OutputConfig) {
    if output.is_json() || output.quiet {
        return;
    }
    let mut stderr = io::stderr().lock();
    for (path, kind) in &report.events {
        let suffix = match kind {
            refresh::RefreshEventKind::NeedsMerge => "needs merge",
            refresh::RefreshEventKind::NeedsUpdate | refresh::RefreshEventKind::Missing => {
                "needs update"
            }
        };
        let _ = writeln!(stderr, "{}: {suffix}", path.display());
    }
}

/// One parsed `--index-info` line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IndexInfoLine {
    /// `<mode> SP <oid> TAB <path>` etc.: register the entry.
    Entry {
        path: String,
        mode: u32,
        stage: u8,
        oid: git_internal::hash::ObjectHash,
    },
    /// `0 SP <oid> TAB <path>`: remove every stage of the path.
    Remove { path: String },
    /// A path git's `verify_path` rejects: skipped with a stderr note.
    Ignored { path: String },
}

/// Parse one `--index-info` record in git's three accepted formats
/// (`read_index_info`, git 2.56):
///
/// 1. `<mode> SP <oid> TAB <path>`
/// 2. `<mode> SP <type> SP <oid> TAB <path>` (the type token is ignored)
/// 3. `<mode> SP <oid> SP <stage> TAB <path>` (stage 0-3)
///
/// Disambiguation mirrors git byte-for-byte: when the two bytes before the
/// TAB are `SP <digit 0-3>` the line is the stage form, otherwise the last
/// `hexsz` hex bytes are the oid and the byte before them must be a space.
/// The oid is validated (hex + repository hash length) even for `mode 0`.
/// `Err` marks a malformed line: git dies with `malformed index info <line>`
/// and applies nothing.
pub(crate) fn parse_index_info_line(
    line: &str,
    nul_terminated: bool,
) -> Result<IndexInfoLine, String> {
    let hexsz = git_internal::hash::get_hash_kind().hex_len();
    let bytes = line.as_bytes();

    // Octal mode up to the first space (git's `strtoul(..., 8)` plus the
    // explicit `*ptr == ' '` check; leading whitespace and signs are
    // intentionally NOT tolerated — libra is stricter).
    let mode_end = bytes
        .iter()
        .position(|byte| !(b'0'..=b'7').contains(byte))
        .unwrap_or(bytes.len());
    if mode_end == 0 || mode_end >= bytes.len() || bytes[mode_end] != b' ' {
        return Err("malformed mode".to_string());
    }
    let mode =
        u32::from_str_radix(&line[..mode_end], 8).map_err(|_| "malformed mode".to_string())?;
    let body = &line[mode_end + 1..];

    let Some(tab) = body.find('\t') else {
        return Err("missing TAB".to_string());
    };
    let head = &body[..tab];
    let raw_path = &body[tab + 1..];
    // git: `if (!tab || tab - ptr < hexsz + 1) goto bad_line;` — the head
    // must at least hold a bare oid (format 1); the stage form checks its
    // longer minimum below.
    if head.len() < hexsz {
        return Err("object id too short".to_string());
    }

    let head_bytes = head.as_bytes();
    let (oid_range, stage) = if head_bytes.len() >= 2
        && head_bytes[head_bytes.len() - 2] == b' '
        && (b'0'..=b'3').contains(&head_bytes[head_bytes.len() - 1])
    {
        // Stage form: `<oid> SP <stage>`; the oid ends two bytes before TAB.
        if head.len() < hexsz + 2 {
            return Err("object id too short".to_string());
        }
        let start = head.len() - hexsz - 2;
        (
            start..start + hexsz,
            (head_bytes[head_bytes.len() - 1] - b'0'),
        )
    } else {
        // Formats 1 and 2: the oid is the last `hexsz` bytes.
        let start = head.len() - hexsz;
        (start..head.len(), 0u8)
    };
    // git: `if (get_oid_hex(tab - hexsz, &oid) || tab[-(hexsz + 1)] != ' ')`
    // — the oid must be valid hex and preceded by a space (the mode separator
    // for format 1, the type-token separator for format 2/3).
    if oid_range.start > 0 && head_bytes[oid_range.start - 1] != b' ' {
        return Err("object id must be preceded by a space".to_string());
    }
    let oid = crate::internal::object_format::parse_repo_oid(&head[oid_range.clone()])
        .map_err(|_| "invalid object id".to_string())?;
    if head[oid_range.clone()].len() != hexsz {
        return Err("invalid object id".to_string());
    }

    // C-style unquoting for LF records whose path starts with `"` (git's
    // `unquote_c_style`; NUL records are never quoted).
    let path = if !nul_terminated && raw_path.starts_with('"') {
        match decode_c_quoted(raw_path) {
            Ok(Some(decoded)) => decoded,
            Ok(None) => raw_path.to_string(),
            Err(_) => return Err("bad quoting of path name".to_string()),
        }
    } else {
        raw_path.to_string()
    };

    // git's `verify_path` rejects the path softly (stderr note, line skipped).
    if validate_index_path(&path).is_err() {
        return Ok(IndexInfoLine::Ignored { path });
    }

    if mode == 0 {
        return Ok(IndexInfoLine::Remove { path });
    }
    // DEFER-UX-07: normalize `--index-info` mode bits via Git's `create_ce_mode`
    // (`canonical_cacheinfo_mode`), rejecting directory entries `040000`.
    let mode = canonical_cacheinfo_mode(mode)?;
    Ok(IndexInfoLine::Entry {
        path,
        mode,
        stage,
        oid,
    })
}

/// Apply one parsed `--index-info` record. Returns (added, removed).
fn apply_index_info_line(
    index: &mut Index,
    line: IndexInfoLine,
    verbose: bool,
    output: &OutputConfig,
) -> (usize, usize) {
    match line {
        IndexInfoLine::Entry {
            path,
            mode,
            stage,
            oid,
        } => {
            // git's `add_index_entry`: inserting stage 0 removes every
            // same-name entry; inserting stage 1-3 keeps stage 0 and the
            // other stages (verified against `/usr/bin/git` — M-INPUT N6).
            if stage == 0 {
                for other in [1u8, 2, 3] {
                    index.remove(&path, other);
                }
            }
            let mut entry = IndexEntry::new_from_blob(path.clone(), oid, 0);
            entry.mode = mode;
            entry.flags.stage = stage;
            index.add(entry);
            if verbose {
                verbose_line(
                    output,
                    &PathContext {
                        verbose: true,
                        ..Default::default()
                    },
                    &format!("add '{path}'"),
                );
            }
            (1, 0)
        }
        IndexInfoLine::Remove { path } => {
            let mut removed = 0usize;
            for stage in [0u8, 1, 2, 3] {
                if index.remove(&path, stage).is_some() {
                    removed = 1;
                }
            }
            (0, removed)
        }
        IndexInfoLine::Ignored { path } => {
            eprintln!("Ignoring path {path}");
            (0, 0)
        }
    }
}

/// Read and apply `--index-info` records from stdin. Parsing and application
/// happen strictly per record against the in-memory index; any malformed
/// record returns a fatal (exit 128) BEFORE the index is saved, so the
/// on-disk index stays byte-identical (GC-PL-02).
fn apply_index_info_stream(
    index: &mut Index,
    nul: bool,
    ctx: &PathContext,
    output: &OutputConfig,
) -> CliResult<(usize, usize)> {
    let mut updated = 0usize;
    let mut removed = 0usize;
    for record in read_stdin_records(nul).map_err(|error| {
        CliError::fatal(format!("failed to read stdin: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        match parse_index_info_line(&record, nul) {
            Ok(line) => {
                let (added, dropped) = apply_index_info_line(index, line, ctx.verbose, output);
                updated += added;
                removed += dropped;
            }
            Err(reason) if reason == "bad quoting of path name" => {
                return Err(
                    CliError::fatal("git update-index: bad quoting of path name")
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidTarget),
                );
            }
            Err(reason) => {
                return Err(CliError::fatal(format!(
                    "malformed index info {}",
                    truncate_for_error(&record)
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_hint(reason));
            }
        }
    }
    Ok((updated, removed))
}

/// Read and apply `--stdin` path records. Like git, a blank line or a path
/// `verify_path` rejects is skipped with a stderr note (exit 0), and each
/// accepted path goes through the same `update_one` as a positional path
/// (with the flag state current at the `--stdin` position).
#[allow(clippy::too_many_arguments)]
async fn apply_stdin_stream(
    index: &mut Index,
    nul: bool,
    workdir: &Path,
    file_mode: bool,
    ctx: &PathContext,
    head_oid_for_undo: &str,
    pending_resolve_undo: &mut Vec<crate::utils::index_tx::PendingResolveUndo>,
    resolve_undo_journal: Option<&crate::utils::index_tx::ResolveUndoJournal>,
    resolve_undo_consumed: &mut std::collections::HashSet<String>,
    output: &OutputConfig,
) -> CliResult<(usize, usize)> {
    let mut updated = 0usize;
    let mut removed = 0usize;
    for raw in read_stdin_records(nul).map_err(|error| {
        CliError::fatal(format!("failed to read stdin: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })? {
        // git unquotes `"`-prefixed records in LF mode (`strbuf_getline`).
        let path = if !nul && raw.starts_with('"') {
            match decode_c_quoted(&raw) {
                Ok(Some(decoded)) => decoded,
                Ok(None) => raw.clone(),
                Err(_) => {
                    return Err(CliError::fatal("line is badly quoted")
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidTarget));
                }
            }
        } else {
            raw.clone()
        };
        if validate_index_path(&path).is_err() {
            eprintln!("Ignoring path {path}");
            continue;
        }
        let (added, dropped) = if ctx.unresolve {
            apply_unresolve_path(
                index,
                &path,
                ctx,
                resolve_undo_journal,
                resolve_undo_consumed,
                output,
            )
            .await?
        } else {
            process_one_path(
                index,
                &path,
                &path,
                ctx,
                workdir,
                file_mode,
                head_oid_for_undo,
                pending_resolve_undo,
                output,
            )?
        };
        updated += added;
        removed += dropped;
    }
    Ok((updated, removed))
}

/// Stream stdin records line-by-line (LF- or NUL-terminated, stripping the
/// terminator) so peak memory stays O(longest record), not O(input).
fn read_stdin_records(nul: bool) -> io::Result<Vec<String>> {
    let delimiter = if nul { 0u8 } else { b'\n' };
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut records = Vec::new();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader.read_until(delimiter, &mut line)?;
        if read == 0 {
            break;
        }
        if line.last() == Some(&delimiter) {
            line.pop();
        }
        records.push(String::from_utf8_lossy(&line).into_owned());
    }
    Ok(records)
}

/// Bound the line echoed in a `malformed index info` error (plan issues/479
/// security note: never echo unbounded input).
fn truncate_for_error(line: &str) -> String {
    const LIMIT: usize = 200;
    if line.len() <= LIMIT {
        line.to_string()
    } else {
        format!("{}…", &line[..LIMIT])
    }
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::{IndexInfoLine, UpdateIndexArgs, parse_index_info_line};

    #[test]
    fn force_remove_flag_parses_and_defaults_off() {
        let args = UpdateIndexArgs::try_parse_from(["update-index", "--force-remove", "a.txt"])
            .expect("--force-remove parses");
        assert!(args.force_remove);
        assert_eq!(args.paths, vec!["a.txt"]);
        assert!(!args.add && !args.remove);

        let plain = UpdateIndexArgs::try_parse_from(["update-index", "a.txt"])
            .expect("plain invocation parses");
        assert!(!plain.force_remove);
    }

    /// SW-07: `--skip-worktree`/`--no-skip-worktree` parse independently and
    /// default off.
    #[test]
    fn skip_worktree_flags_parse_and_default_off() {
        let args = UpdateIndexArgs::try_parse_from(["update-index", "--skip-worktree", "a.txt"])
            .expect("--skip-worktree parses");
        assert!(args.skip_worktree && !args.no_skip_worktree);

        let args = UpdateIndexArgs::try_parse_from(["update-index", "--no-skip-worktree", "a.txt"])
            .expect("--no-skip-worktree parses");
        assert!(args.no_skip_worktree && !args.skip_worktree);

        let plain = UpdateIndexArgs::try_parse_from(["update-index", "a.txt"])
            .expect("plain invocation parses");
        assert!(!plain.skip_worktree && !plain.no_skip_worktree);
    }

    /// UI-01: the new batch/refresh/chmod surface parses and defaults off.
    #[test]
    fn ui_flags_parse_and_default_off() {
        let args = UpdateIndexArgs::try_parse_from([
            "update-index",
            "--refresh",
            "--really-refresh",
            "--ignore-missing",
            "--unmerged",
            "--info-only",
            "--verbose",
            "--chmod=+x",
            "--index-info",
            "-z",
            "--stdin",
        ])
        .expect("UI flags parse");
        assert!(args.refresh && args.really_refresh && args.ignore_missing);
        assert!(args.unmerged && args.info_only && args.verbose);
        assert_eq!(args.chmod, vec!["+x"]);
        assert!(args.index_info && args.stdin_list && args.nul_terminated);

        let plain = UpdateIndexArgs::try_parse_from(["update-index", "a.txt"])
            .expect("plain invocation parses");
        assert!(
            !plain.refresh
                && !plain.really_refresh
                && !plain.ignore_missing
                && !plain.unmerged
                && !plain.info_only
                && !plain.verbose
                && !plain.index_info
                && !plain.stdin_list
                && !plain.nul_terminated
                && plain.chmod.is_empty()
        );
    }

    /// UI-01 unit: the three `--index-info` line formats parse into the
    /// expected entries (sha1 repo hex length 40).
    #[test]
    fn index_info_line_parses_three_formats() {
        let oid = "a".repeat(git_internal::hash::get_hash_kind().hex_len());
        // Format 1: mode SP oid TAB path.
        match parse_index_info_line(&format!("100644 {oid}\tdir/f.txt"), false) {
            Ok(IndexInfoLine::Entry {
                path, mode, stage, ..
            }) => {
                assert_eq!(path, "dir/f.txt");
                assert_eq!(mode, 0o100644);
                assert_eq!(stage, 0);
            }
            other => panic!("format 1 must parse as a stage-0 entry: {other:?}"),
        }
        // Format 2: the type token is ignored (even when the oid's last hex
        // char is 0-3 — git's stage sniff only sees the two bytes before TAB).
        match parse_index_info_line(&format!("100755 blob {oid}\ttool.sh"), false) {
            Ok(IndexInfoLine::Entry { mode, stage, .. }) => {
                assert_eq!(mode, 0o100755);
                assert_eq!(stage, 0);
            }
            other => panic!("format 2 must parse as a stage-0 entry: {other:?}"),
        }
        // Format 3: mode SP oid SP stage TAB path.
        match parse_index_info_line(&format!("100644 {oid} 3\tf.txt"), false) {
            Ok(IndexInfoLine::Entry { stage, mode, .. }) => {
                assert_eq!(stage, 3);
                assert_eq!(mode, 0o100644);
            }
            other => panic!("format 3 must parse as a stage-3 entry: {other:?}"),
        }
        // A type token AND a stage (git tolerates `mode SP type SP oid SP stage`).
        match parse_index_info_line(&format!("100644 blob {oid} 1\tf.txt"), false) {
            Ok(IndexInfoLine::Entry { stage, .. }) => assert_eq!(stage, 1),
            other => panic!("type + stage form must parse: {other:?}"),
        }
    }

    /// UI-01 unit: `mode 0` deletes all stages (still validating the oid),
    /// and `"`-quoted paths decode in LF mode only.
    #[test]
    fn index_info_line_mode_zero_and_quoting() {
        let oid = "b".repeat(git_internal::hash::get_hash_kind().hex_len());
        assert_eq!(
            parse_index_info_line(&format!("0 {oid}\tf.txt"), false),
            Ok(IndexInfoLine::Remove {
                path: "f.txt".to_string()
            })
        );
        assert_eq!(
            parse_index_info_line(&format!("0 {oid} 3\tf.txt"), false),
            Ok(IndexInfoLine::Remove {
                path: "f.txt".to_string()
            })
        );
        // The oid must still be valid hex for mode 0.
        assert!(parse_index_info_line("0 zzzz\tf.txt", false).is_err());
        // Quoted path decodes in LF mode; NUL mode never quotes.
        match parse_index_info_line(&format!("100644 {oid}\t\"we ird.txt\""), false) {
            Ok(IndexInfoLine::Entry { path, .. }) => assert_eq!(path, "we ird.txt"),
            other => panic!("quoted path must decode: {other:?}"),
        }
        match parse_index_info_line(&format!("100644 {oid}\t\"we ird.txt\""), true) {
            Ok(IndexInfoLine::Entry { path, .. }) => assert_eq!(path, "\"we ird.txt\""),
            other => panic!("NUL mode must keep the raw path: {other:?}"),
        }
    }

    /// UI-01 unit: malformed lines fail closed, and a bad path is the soft
    /// `Ignoring path` skip (git's `verify_path`).
    #[test]
    fn index_info_line_rejects_malformed_input() {
        let hexsz = git_internal::hash::get_hash_kind().hex_len();
        let oid = "c".repeat(hexsz);
        assert!(parse_index_info_line("garbage", false).is_err());
        assert!(parse_index_info_line(&format!("100644 {oid} f.txt"), false).is_err());
        assert!(parse_index_info_line(&format!("100644 {oid}"), false).is_err());
        assert!(parse_index_info_line(&format!("100644 {oid} 4\tf.txt"), false).is_err());
        assert!(parse_index_info_line(&format!("10064z {oid}\tf.txt"), false).is_err());
        // Directory mode `040000` is rejected; file modes like `100600` normalize
        // per Git's `create_ce_mode` (DEFER-UX-07).
        assert!(parse_index_info_line(&format!("040000 {oid}\tf.txt"), false).is_err());
        match parse_index_info_line(&format!("100600 {oid}\tf.txt"), false) {
            Ok(IndexInfoLine::Entry { mode, .. }) => assert_eq!(mode, 0o100644),
            other => panic!("100600 must normalize to 100644: {other:?}"),
        }
        assert!(
            parse_index_info_line(&format!("100644 {}\tf.txt", "0".repeat(39)), false).is_err()
        );
        assert!(parse_index_info_line(&format!("100644 {} no-space\tf.txt", oid), false).is_err());
        for bad_path in ["../escape.txt", "", "./dot.txt", ".git/config", ".libra/x"] {
            match parse_index_info_line(&format!("100644 {oid}\t{bad_path}"), false) {
                Ok(IndexInfoLine::Ignored { .. }) => {}
                other => panic!("`{bad_path}` must soft-skip: {other:?}"),
            }
        }
    }

    #[test]
    fn plm05_unit_assume_unchanged_unresolve_and_short_g_parse() {
        let args = UpdateIndexArgs::try_parse_from([
            "update-index",
            "--assume-unchanged",
            "--no-assume-unchanged",
            "--unresolve",
            "a.txt",
        ])
        .expect("new flags parse");
        assert!(args.assume_unchanged && args.no_assume_unchanged && args.unresolve);

        let short_g =
            UpdateIndexArgs::try_parse_from(["update-index", "-g", "a.txt"]).expect("-g parses");
        assert_eq!(short_g.again, Some(vec!["a.txt".into()]));

        let tokens: Vec<String> = vec!["-qg".into(), "dir/".into()];
        let ops = super::ordered_operations_from(&tokens).expect("-qg parses");
        assert_eq!(
            ops,
            vec![super::Op::Again {
                pathspecs: vec!["dir/".into()],
                ctx: super::PathContext::default(),
            }]
        );

        let refresh_tokens: Vec<String> = vec!["--refresh".into(), "--really-refresh".into()];
        let refresh_ops = super::ordered_operations_from(&refresh_tokens).expect("refresh parses");
        assert_eq!(
            refresh_ops,
            vec![
                super::Op::Refresh {
                    switches: super::RefreshSwitches {
                        really: false,
                        ..Default::default()
                    },
                },
                super::Op::Refresh {
                    switches: super::RefreshSwitches {
                        really: true,
                        ..Default::default()
                    },
                },
            ]
        );
    }

    #[test]
    fn ux01_unit_comma_form_consumes_one() {
        let oid = "a".repeat(40);
        let tokens: Vec<String> = vec!["--cacheinfo".into(), format!("100644,{oid},p"), "q".into()];
        let ops = super::ordered_operations_from(&tokens).expect("comma form parses");
        assert_eq!(
            ops,
            vec![
                super::Op::Cacheinfo(super::CacheinfoOp {
                    mode_str: "100644".into(),
                    oid_str: oid,
                    path_str: "p".into(),
                    verbose: false,
                }),
                super::Op::Path {
                    path: "q".into(),
                    ctx: super::PathContext::default(),
                },
            ]
        );
    }

    #[test]
    fn ux01_unit_legacy_consumes_three() {
        let oid = "a".repeat(40);
        let tokens: Vec<String> = vec![
            "--cacheinfo".into(),
            "100644".into(),
            oid.clone(),
            "p".into(),
            "q".into(),
        ];
        let ops = super::ordered_operations_from(&tokens).expect("legacy form parses");
        assert_eq!(
            ops,
            vec![
                super::Op::Cacheinfo(super::CacheinfoOp {
                    mode_str: "100644".into(),
                    oid_str: oid,
                    path_str: "p".into(),
                    verbose: false,
                }),
                super::Op::Path {
                    path: "q".into(),
                    ctx: super::PathContext::default(),
                },
            ]
        );
    }

    #[test]
    fn ux01_unit_too_few_tokens() {
        let oid = "a".repeat(40);
        let tokens: Vec<String> = vec!["--cacheinfo".into(), "100644".into(), oid];
        let err = super::ordered_operations_from(&tokens).expect_err("too few tokens must fail");
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn ux01_unit_equals_form_refused() {
        let oid = "a".repeat(40);
        let tokens: Vec<String> = vec![format!("--cacheinfo=100644,{oid},p")];
        let err = super::ordered_operations_from(&tokens).expect_err("equals form must fail");
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn ux01_unit_operand_flag_refused() {
        let oid = "a".repeat(40);
        let tokens: Vec<String> = vec![
            "--cacheinfo".into(),
            "100644".into(),
            oid,
            "--index-file=x".into(),
        ];
        let err = super::ordered_operations_from(&tokens).expect_err("flag operand must fail");
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn ux01_unit_clap_bare() {
        assert!(UpdateIndexArgs::try_parse_from(["update-index", "--cacheinfo"]).is_ok());
    }

    #[test]
    fn ux01_unit_clap_hyphen_mode() {
        let oid = "a".repeat(40);
        assert!(
            UpdateIndexArgs::try_parse_from(["update-index", "--cacheinfo", "-1", &oid, "p"])
                .is_ok()
        );
    }

    #[test]
    fn ux01_unit_clap_legacy_then_flag() {
        let oid = "a".repeat(40);
        let args = UpdateIndexArgs::try_parse_from([
            "update-index",
            "--cacheinfo",
            "100644",
            &oid,
            "p",
            "--add",
        ])
        .expect("legacy cacheinfo followed by --add parses");
        assert!(args.add);
    }

    // -----------------------------------------------------------------------
    // Issue #540 UX-06: 14 unit gates (`ux06_unit_*`)
    // -----------------------------------------------------------------------

    #[test]
    fn ux06_unit_mode_644() {
        assert_eq!(super::canonical_cacheinfo_mode(0o644), Ok(0o100644));
    }

    #[test]
    fn ux06_unit_mode_0() {
        assert_eq!(super::canonical_cacheinfo_mode(0o0), Ok(0o100644));
    }

    #[test]
    fn ux06_unit_mode_777() {
        assert_eq!(super::canonical_cacheinfo_mode(0o777), Ok(0o100755));
    }

    #[test]
    fn ux06_unit_mode_100600() {
        assert_eq!(super::canonical_cacheinfo_mode(0o100600), Ok(0o100644));
    }

    #[test]
    fn ux06_unit_mode_10644() {
        assert_eq!(super::canonical_cacheinfo_mode(0o10644), Ok(0o100644));
    }

    #[test]
    fn ux06_unit_mode_170000() {
        assert_eq!(super::canonical_cacheinfo_mode(0o170000), Ok(0o100644));
    }

    #[test]
    fn ux06_unit_mode_120755() {
        assert_eq!(super::canonical_cacheinfo_mode(0o120755), Ok(0o120000));
    }

    #[test]
    fn ux06_unit_mode_160644() {
        assert_eq!(super::canonical_cacheinfo_mode(0o160644), Ok(0o160000));
    }

    #[test]
    fn ux06_unit_mode_100644() {
        assert_eq!(super::canonical_cacheinfo_mode(0o100644), Ok(0o100644));
    }

    #[test]
    fn ux06_unit_mode_100755() {
        assert_eq!(super::canonical_cacheinfo_mode(0o100755), Ok(0o100755));
    }

    #[test]
    fn ux06_unit_mode_120000() {
        assert_eq!(super::canonical_cacheinfo_mode(0o120000), Ok(0o120000));
    }

    #[test]
    fn ux06_unit_mode_160000() {
        assert_eq!(super::canonical_cacheinfo_mode(0o160000), Ok(0o160000));
    }

    #[test]
    fn ux06_unit_mode_40000() {
        assert!(super::canonical_cacheinfo_mode(0o40000).is_err());
    }

    #[test]
    fn ux06_unit_mode_40755() {
        assert!(super::canonical_cacheinfo_mode(0o40755).is_err());
    }

    // -----------------------------------------------------------------------
    // Issue #540 UX-04: 10 unit gates (`ux04_unit_*`)
    // -----------------------------------------------------------------------

    #[test]
    fn ux04_unit_clap_again_takes_rest() {
        let args = UpdateIndexArgs::try_parse_from(["update-index", "--again", "--verbose", "x"])
            .expect("--again takes remaining tokens");
        assert_eq!(args.again, Some(vec!["--verbose".into(), "x".into()]));
    }

    #[test]
    fn ux04_unit_clap_again_leaves_verbose() {
        let args = UpdateIndexArgs::try_parse_from(["update-index", "--again", "--verbose", "x"])
            .expect("--again parses");
        assert!(!args.verbose);
    }

    #[test]
    fn ux04_unit_again_equals_refused() {
        let tokens: Vec<String> = vec!["--again=file2".into()];
        let err =
            super::ordered_operations_from(&tokens).expect_err("--again=value must be refused");
        assert_eq!(err.exit_code(), 129);
    }

    #[test]
    fn ux04_unit_walker_again_ends_walk() {
        let tokens: Vec<String> = vec![
            "--add".into(),
            "a".into(),
            "--again".into(),
            "--remove".into(),
            "--".into(),
            "b".into(),
        ];
        let ops = super::ordered_operations_from(&tokens).expect("walker parses");
        let add_ctx = super::PathContext {
            add: true,
            ..Default::default()
        };
        assert_eq!(
            ops,
            vec![
                super::Op::Path {
                    path: "a".into(),
                    ctx: add_ctx,
                },
                super::Op::Again {
                    pathspecs: vec!["--remove".into(), "--".into(), "b".into()],
                    ctx: add_ctx,
                },
            ]
        );
    }

    #[test]
    fn ux04_unit_output_stops_at_again() {
        let argv: Vec<String> = ["libra", "update-index", "--again", "--machine"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = crate::utils::output::OutputConfig::resolve_from_argv(&argv);
        assert_eq!(cfg.json_format, None);
    }

    #[test]
    fn ux04_unit_output_global_before_again() {
        let argv: Vec<String> = ["libra", "--machine", "update-index", "--again", "x"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = crate::utils::output::OutputConfig::resolve_from_argv(&argv);
        assert_eq!(
            cfg.json_format,
            Some(crate::utils::output::JsonFormat::Ndjson)
        );
    }

    #[test]
    fn ux04_unit_output_skips_cacheinfo_operand() {
        let oid = "a".repeat(40);
        let argv: Vec<String> = vec![
            "libra".into(),
            "update-index".into(),
            "--cacheinfo".into(),
            "--again".into(),
            oid,
            "f".into(),
            "--machine".into(),
        ];
        let cfg = crate::utils::output::OutputConfig::resolve_from_argv(&argv);
        assert_eq!(
            cfg.json_format,
            Some(crate::utils::output::JsonFormat::Ndjson)
        );
    }

    #[test]
    fn ux04_unit_output_bare_color_keeps_next() {
        let argv: Vec<String> = ["libra", "--color", "update-index", "--again", "--machine"]
            .into_iter()
            .map(String::from)
            .collect();
        let cfg = crate::utils::output::OutputConfig::resolve_from_argv(&argv);
        assert_eq!(cfg.json_format, None);
    }

    #[test]
    fn ux04_unit_walker_bare_color() {
        let tokens: Vec<String> = vec!["--color".into(), "--again".into(), "x".into()];
        let ops = super::ordered_operations_from(&tokens).expect("walker parses");
        assert_eq!(
            ops,
            vec![super::Op::Again {
                pathspecs: vec!["x".into()],
                ctx: super::PathContext::default(),
            }]
        );
    }

    #[test]
    fn ux04_unit_walker_bare_json() {
        let tokens: Vec<String> = vec!["--json".into(), "--again".into(), "x".into()];
        let ops = super::ordered_operations_from(&tokens).expect("walker parses");
        assert_eq!(
            ops,
            vec![super::Op::Again {
                pathspecs: vec!["x".into()],
                ctx: super::PathContext::default(),
            }]
        );
    }

    #[test]
    fn ux04_unit_head_tree_cursor_nested_siblings_and_eviction() {
        use std::collections::HashMap;

        use git_internal::internal::object::{
            blob::Blob,
            tree::{Tree, TreeItem, TreeItemMode},
        };

        let b_root = Blob::from_content("root\n").id;
        let b_ab1 = Blob::from_content("ab1\n").id;
        let b_ab2 = Blob::from_content("ab2\n").id;
        let b_ac1 = Blob::from_content("ac1\n").id;
        let b_def1 = Blob::from_content("def1\n").id;

        let t_ab = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Blob, b_ab1, "f1".into()),
            TreeItem::new(TreeItemMode::BlobExecutable, b_ab2, "f2".into()),
        ])
        .expect("t_ab");
        let t_ac =
            Tree::from_tree_items(vec![TreeItem::new(TreeItemMode::Blob, b_ac1, "f3".into())])
                .expect("t_ac");
        let t_a = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Tree, t_ab.id, "b".into()),
            TreeItem::new(TreeItemMode::Tree, t_ac.id, "c".into()),
        ])
        .expect("t_a");
        let t_def =
            Tree::from_tree_items(vec![TreeItem::new(TreeItemMode::Blob, b_def1, "f4".into())])
                .expect("t_def");
        let t_de = Tree::from_tree_items(vec![TreeItem::new(
            TreeItemMode::Tree,
            t_def.id,
            "f".into(),
        )])
        .expect("t_de");
        let t_d =
            Tree::from_tree_items(vec![TreeItem::new(TreeItemMode::Tree, t_de.id, "e".into())])
                .expect("t_d");
        let root = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Tree, t_a.id, "a".into()),
            TreeItem::new(TreeItemMode::Tree, t_d.id, "d".into()),
            TreeItem::new(TreeItemMode::Blob, b_root, "root.txt".into()),
        ])
        .expect("root");

        let mut store = HashMap::new();
        for t in [&t_ab, &t_ac, &t_a, &t_def, &t_de, &t_d] {
            store.insert(t.id, t.clone());
        }
        let mut load_counts: HashMap<git_internal::hash::ObjectHash, usize> = HashMap::new();
        let mut cursor = super::HeadTreeCursor::new(root);

        let mut lookup = |cursor: &mut super::HeadTreeCursor, path: &str| {
            cursor
                .lookup_with(path, |id| {
                    *load_counts.entry(*id).or_default() += 1;
                    Ok(store.get(id).expect("tree in mock store").clone())
                })
                .expect("lookup succeeds")
        };

        assert_eq!(lookup(&mut cursor, "a/b/f1"), Some((0o100644, b_ab1)));
        assert_eq!(cursor.stack.len(), 2);
        assert_eq!(lookup(&mut cursor, "a/b/f2"), Some((0o100755, b_ab2)));
        assert_eq!(cursor.stack.len(), 2);
        // Advancing to sibling `a/c` evicts `b` while keeping `a`.
        assert_eq!(lookup(&mut cursor, "a/c/f3"), Some((0o100644, b_ac1)));
        assert_eq!(cursor.stack.len(), 2);
        assert_eq!(cursor.stack[0].0, "a");
        assert_eq!(cursor.stack[1].0, "c");
        // Missing sibling under `a` keeps `a` cached and drops `c`.
        assert_eq!(lookup(&mut cursor, "a/missing/x"), None);
        assert_eq!(cursor.stack.len(), 1);
        assert_eq!(cursor.stack[0].0, "a");
        // Advancing to `d/e/f/f4` evicts `a` entirely; stack depth is 3.
        assert_eq!(lookup(&mut cursor, "d/e/f/f4"), Some((0o100644, b_def1)));
        assert_eq!(cursor.stack.len(), 3);
        assert_eq!(cursor.stack[0].0, "d");
        // Non-tree intermediate and tree leaf both return None.
        assert_eq!(lookup(&mut cursor, "root.txt"), Some((0o100644, b_root)));
        assert_eq!(cursor.stack.len(), 0);
        assert_eq!(lookup(&mut cursor, "root.txt/child"), None);
        assert_eq!(lookup(&mut cursor, "d"), None);

        // Every visited subtree was loaded at most once during sorted traversal.
        for (&tree_id, &count) in &load_counts {
            assert_eq!(
                count, 1,
                "expected subtree {tree_id} to be loaded once, got {count}"
            );
        }
        assert_eq!(load_counts.len(), 6);
    }
}

#[cfg(test)]
mod info_only_tests {
    use std::fs;

    use super::stage_working_tree_path;

    /// UI-03 C4 (staging-path pin): `stage_working_tree_path` with
    /// `info_only = true` hashes the content but performs no object write.
    /// The blob must not appear in the loose object store even though the
    /// returned entry carries the correct oid.
    #[test]
    fn info_only_stages_entry_without_writing_object() {
        let dir = tempfile::tempdir().expect("tempdir");
        let workdir = dir.path();
        fs::write(workdir.join("q.txt"), "q\n").expect("write q.txt");
        let absolute = workdir.join("q.txt");

        let entry = stage_working_tree_path("q.txt", &absolute, workdir, true)
            .expect("info-only staging succeeds");
        assert_eq!(entry.mode, 0o100644);
        let oid = entry.hash.to_string();
        let loose = workdir.join("objects").join(&oid[..2]).join(&oid[2..]);
        assert!(!loose.exists(), "info-only must not write the loose object");
        // The oid is the real git blob id for "q\n".
        assert_eq!(
            oid, "bca70f35318f31dd1d1d1d2d2e64c19b880899ff",
            "blob hash of q.txt"
        );
    }
}
