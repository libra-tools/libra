//! `libra diff-pairs` — generate diff output from NUL-terminated raw diff file
//! pairs supplied on standard input (plumbing counterpart to `diff-tree --raw -z`,
//! DFP-08 / #810).

use std::io::{self, Read, Write};

use clap::Parser;
use git_internal::{hash::ObjectHash, internal::object::types::ObjectType};
use serde::Serialize;

use crate::{
    command::diff::{
        DiffAlgorithm, DiffFileStat, DiffOutput, count_body_changes, git_base85,
        options::configured_core_quote_path,
        render::{format_diff_shortstat_output, format_diff_stat_output, write_diff_output_file},
        zlib_deflate,
    },
    utils::{
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data},
        pager::Pager,
        util,
    },
};

/// Maximum bytes accepted from stdin for a single `diff-pairs` invocation (64 MiB).
const MAX_DIFF_PAIRS_INPUT_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum byte length of a single raw diff-pairs header token (`:<m1> <m2> <o1> <o2> <st>`).
/// Even with SHA-256 object ids (64 hex chars each), a valid header is under 200 bytes.
const MAX_DIFF_PAIRS_HEADER_BYTES: usize = 1024;
/// Maximum number of raw pair records accepted across a single invocation.
const MAX_DIFF_PAIRS_RECORDS: usize = 500_000;
/// Maximum number of batches (including empty separator records) accepted across
/// a single invocation.
const MAX_DIFF_PAIRS_BATCHES: usize = 16_384;
/// Maximum size of a single blob loaded when rendering patches/stats (64 MiB).
const MAX_PAIR_BLOB_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum aggregate blob bytes loaded across one `diff-pairs` run (256 MiB).
const MAX_PAIR_TOTAL_BLOB_BYTES: u64 = 256 * 1024 * 1024;

/// `--help` examples (cross-cutting EXAMPLES contract).
pub const DIFF_PAIRS_EXAMPLES: &str = "\
EXAMPLES:
    libra diff-tree -r -M -C -C -z HEAD~1 HEAD | libra diff-pairs --raw -z   Emit raw diff pairs
    libra diff-tree -r -M -z HEAD~1 HEAD | libra diff-pairs -z -p            Render unified patches
    libra diff-tree -r -z HEAD~1 HEAD | libra diff-pairs -z --stat           Render diffstat summary
    libra diff-tree -r -z HEAD~1 HEAD | libra diff-pairs -z --name-status    Render name and status";

/// Compute diff output from pre-computed raw diff file pairs on standard input.
#[derive(Parser, Debug)]
#[command(after_help = DIFF_PAIRS_EXAMPLES)]
pub struct DiffPairsArgs {
    /// Read NUL-terminated raw diff pairs from stdin (required) and use NUL
    /// terminators for machine-readable output formats (`--raw`, `--numstat`,
    /// `--name-only`, `--name-status`).
    #[clap(short = 'z', long = "null")]
    pub null: bool,

    /// Generate diff output in raw format.
    #[clap(long = "raw", overrides_with = "no_patch")]
    pub raw: bool,

    /// Generate unified patch output (default when no format flag is given).
    #[clap(short = 'p', long = "patch", overrides_with = "no_patch")]
    pub patch: bool,

    /// Suppress diff output completely.
    #[clap(
        short = 's',
        long = "no-patch",
        overrides_with_all = [
            "raw",
            "patch",
            "stat",
            "numstat",
            "shortstat",
            "summary",
            "name_only",
            "name_status",
            "no_patch",
        ]
    )]
    pub no_patch: bool,

    /// Generate a diffstat summary.
    #[clap(long = "stat", overrides_with = "no_patch")]
    pub stat: bool,

    /// Generate machine-readable insertion and deletion counts per file.
    #[clap(long = "numstat", overrides_with = "no_patch")]
    pub numstat: bool,

    /// Output only the final summary line of `--stat`.
    #[clap(long = "shortstat", overrides_with = "no_patch")]
    pub shortstat: bool,

    /// Output a condensed summary of extended header information.
    #[clap(long = "summary", overrides_with = "no_patch")]
    pub summary: bool,

    /// Show only names of changed files.
    #[clap(long = "name-only", overrides_with = "no_patch")]
    pub name_only: bool,

    /// Show only names and status letters of changed files.
    #[clap(long = "name-status", overrides_with = "no_patch")]
    pub name_status: bool,

    /// Show full pre- and post-image object ids on patch `index` lines.
    #[clap(long = "full-index")]
    pub full_index: bool,

    /// Output a `GIT binary patch` for binary files instead of a summary marker.
    #[clap(long = "binary")]
    pub binary: bool,

    /// Generate diffs with `<N>` lines of unified context (default 3).
    #[clap(short = 'U', long = "unified", value_name = "N")]
    pub unified: Option<usize>,

    /// Exit with status 1 when there are differences, 0 otherwise.
    #[clap(long = "exit-code")]
    pub exit_code: bool,

    /// Suppress all output and exit with status 1 when there are differences.
    #[clap(long = "quiet")]
    pub quiet: bool,

    /// Write diff output to a specific file instead of stdout.
    #[clap(long = "output", value_name = "FILENAME")]
    pub output: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedDiffPair {
    old_mode: Option<u32>,
    new_mode: Option<u32>,
    old_id: Option<ObjectHash>,
    new_id: Option<ObjectHash>,
    status_char: char,
    score: Option<u32>,
    old_path: Option<Vec<u8>>,
    path: Vec<u8>,
}

impl ParsedDiffPair {
    fn is_utf8(&self) -> bool {
        std::str::from_utf8(&self.path).is_ok()
            && self
                .old_path
                .as_deref()
                .is_none_or(|p| std::str::from_utf8(p).is_ok())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedBatch {
    pairs: Vec<ParsedDiffPair>,
    /// Whether this batch was explicitly flushed by an empty NUL record (`\0`)
    /// on stdin, which Git echoes as a `\0` separator on stdout.
    emit_nul_separator: bool,
}

#[derive(Debug, Serialize)]
struct DiffPairsJsonOutput {
    batches: Vec<DiffOutput>,
}

/// CLI entry point for `libra diff-pairs`.
pub async fn execute(args: DiffPairsArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe entry point for `libra diff-pairs`.
///
/// # Side Effects
/// - Reads NUL-terminated raw diff records from stdin and loads referenced blob
///   objects from storage when content formatting (`-p`, `--stat`, `--numstat`,
///   `--shortstat`, `--binary`) is requested.
/// - Writes rendered diff output to stdout (or `--output <FILE>`).
///
/// # Errors
/// - Exits 129 (`CliInvalidArguments`) when `-z` is omitted (matching Git).
/// - Exits 128 (`RepoNotFound`, `CliInvalidArguments`, `RepoCorrupt`,
///   `IoReadFailed`) when outside a repo, when stdin records are malformed or
///   exceed bounded caps, or when a referenced blob cannot be read.
pub async fn execute_safe(args: DiffPairsArgs, output: &OutputConfig) -> CliResult<()> {
    if !args.null {
        return Err(
            CliError::command_usage("working without -z is not supported")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    util::require_repo().map_err(|_| CliError::repo_not_found())?;

    let mut raw_input = Vec::new();
    io::stdin()
        .take(MAX_DIFF_PAIRS_INPUT_BYTES + 1)
        .read_to_end(&mut raw_input)
        .map_err(|err| {
            CliError::fatal(format!("failed to read diff-pairs input: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
    if raw_input.len() as u64 > MAX_DIFF_PAIRS_INPUT_BYTES {
        return Err(CliError::fatal(format!(
            "diff-pairs input exceeds maximum size ({MAX_DIFF_PAIRS_INPUT_BYTES} bytes)"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }

    let batches = parse_diff_pairs_input(&raw_input)?;
    let has_differences = batches.iter().any(|batch| !batch.pairs.is_empty());

    if args.quiet || output.quiet {
        if let Some(path) = &args.output {
            write_diff_output_file(path, b"")?;
        }
        if (args.exit_code || args.quiet || output.quiet) && has_differences {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let quote_path = configured_core_quote_path().await.map_err(CliError::from)?;
    let explicit_non_patch = args.raw
        || args.name_only
        || args.name_status
        || args.stat
        || args.numstat
        || args.shortstat
        || args.summary;
    let want_patch = !args.no_patch && (args.patch || !explicit_non_patch);
    let needs_content = want_patch
        || args.stat
        || args.numstat
        || args.shortstat
        || args.binary
        || output.is_json();

    let content_ctx = if needs_content {
        let storage = util::try_objects_storage().map_err(|err| {
            CliError::fatal(format!("failed to open object storage: {err}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_exit_code(128)
        })?;
        Some(ContentLoadContext {
            storage,
            context: args.unified.unwrap_or(3),
            full_index: args.full_index || args.binary,
            want_binary_patch: args.binary,
            for_json: output.is_json(),
        })
    } else {
        None
    };

    let mut blob_bytes_used = 0u64;
    let mut built_batches = Vec::with_capacity(batches.len());
    for batch in &batches {
        built_batches.push(build_batch_diff_output(
            &batch.pairs,
            content_ctx.as_ref(),
            quote_path,
            &mut blob_bytes_used,
        )?);
    }

    if output.is_json() {
        emit_json_data(
            "diff-pairs",
            &DiffPairsJsonOutput {
                batches: built_batches.into_iter().map(|b| b.diff_output).collect(),
            },
            output,
        )?;
        if args.exit_code && has_differences {
            return Err(CliError::silent_exit(1));
        }
        return Ok(());
    }

    let mut rendered: Vec<u8> = Vec::new();
    for (batch, built) in batches.iter().zip(built_batches.iter()) {
        let chunk = render_batch(&args, want_patch, &batch.pairs, built, quote_path);
        rendered.extend_from_slice(&chunk);
        if batch.emit_nul_separator {
            rendered.push(0);
        }
    }

    if let Some(path) = &args.output {
        write_diff_output_file(path, &rendered)?;
    } else if !rendered.is_empty() {
        match std::str::from_utf8(&rendered) {
            Ok(text) => {
                let mut pager = Pager::with_config(output)?;
                pager.write_str(text)?;
                pager.finish()?;
            }
            Err(_) => {
                let mut stdout = io::stdout().lock();
                if let Err(err) = stdout.write_all(&rendered).and_then(|()| stdout.flush())
                    && err.kind() != io::ErrorKind::BrokenPipe
                {
                    return Err(CliError::fatal(format!("failed to write output: {err}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }
    }

    if args.exit_code && has_differences {
        return Err(CliError::silent_exit(1));
    }
    Ok(())
}

/// Read the next NUL-terminated token from `input` starting at `*pos`.
/// Returns `Ok(None)` cleanly at exact EOF (`*pos == input.len()`), or fails
/// closed if trailing bytes lack a terminating NUL byte.
fn next_nul_token<'a>(input: &'a [u8], pos: &mut usize) -> CliResult<Option<&'a [u8]>> {
    if *pos >= input.len() {
        return Ok(None);
    }
    let rest = &input[*pos..];
    let Some(rel_nul) = rest.iter().position(|&b| b == 0) else {
        return Err(CliError::fatal("diff-pairs input is not NUL-terminated")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
    };
    let token = &rest[..rel_nul];
    *pos += rel_nul + 1;
    Ok(Some(token))
}

fn check_batch_limit(batches_len: usize) -> CliResult<()> {
    if batches_len >= MAX_DIFF_PAIRS_BATCHES {
        return Err(CliError::fatal(format!(
            "diff-pairs batch count exceeds maximum limit ({MAX_DIFF_PAIRS_BATCHES})"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }
    Ok(())
}

/// Parse NUL-terminated raw diff records (`:<m1> <m2> <o1> <o2> <st>\0<p1>[\0<p2>]\0`)
/// into batches separated by empty NUL records (`\0`), streaming directly from
/// `input` without upfront token-vector allocation.
fn parse_diff_pairs_input(input: &[u8]) -> CliResult<Vec<ParsedBatch>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }

    let mut batches: Vec<ParsedBatch> = Vec::new();
    let mut current_batch: Vec<ParsedDiffPair> = Vec::new();
    let mut total_records = 0usize;
    let mut pos = 0usize;

    while let Some(header_bytes) = next_nul_token(input, &mut pos)? {
        if header_bytes.is_empty() {
            check_batch_limit(batches.len())?;
            batches.push(ParsedBatch {
                pairs: std::mem::take(&mut current_batch),
                emit_nul_separator: true,
            });
            continue;
        }

        total_records += 1;
        if total_records > MAX_DIFF_PAIRS_RECORDS {
            return Err(CliError::fatal(format!(
                "diff-pairs record count exceeds maximum limit ({MAX_DIFF_PAIRS_RECORDS})"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
        }

        if header_bytes.len() > MAX_DIFF_PAIRS_HEADER_BYTES {
            return Err(CliError::fatal(format!(
                "diff-pairs record header exceeds maximum length ({MAX_DIFF_PAIRS_HEADER_BYTES} bytes)"
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128));
        }

        let header = std::str::from_utf8(header_bytes).map_err(|_| {
            CliError::fatal("invalid UTF-8 in diff-pairs record header")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })?;
        let rest = header.strip_prefix(':').ok_or_else(|| {
            CliError::fatal(format!("invalid diff-pairs record header: '{header}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })?;
        let mut parts = rest.split_whitespace();
        let (Some(p0), Some(p1), Some(p2), Some(p3), Some(p4), None) = (
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
            parts.next(),
        ) else {
            return Err(
                CliError::fatal(format!("invalid diff-pairs record header: '{header}'"))
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128),
            );
        };

        let old_mode = parse_raw_mode(p0)?;
        let new_mode = parse_raw_mode(p1)?;
        let old_id = parse_raw_oid(p2)?;
        let new_id = parse_raw_oid(p3)?;
        let (status_char, score) = parse_raw_status(p4)?;

        let (old_path, path) = if status_char == 'R' || status_char == 'C' {
            let p1 = next_nul_token(input, &mut pos)?.ok_or_else(|| {
                CliError::fatal("truncated diff-pairs rename/copy record (missing source path)")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
            })?;
            let p2 = next_nul_token(input, &mut pos)?.ok_or_else(|| {
                CliError::fatal("truncated diff-pairs rename/copy record (missing dest path)")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
            })?;
            (Some(p1.to_vec()), p2.to_vec())
        } else {
            let p1 = next_nul_token(input, &mut pos)?.ok_or_else(|| {
                CliError::fatal("truncated diff-pairs record (missing path)")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
            })?;
            (None, p1.to_vec())
        };

        current_batch.push(ParsedDiffPair {
            old_mode,
            new_mode,
            old_id,
            new_id,
            status_char,
            score,
            old_path,
            path,
        });
    }

    if !current_batch.is_empty() || batches.is_empty() {
        check_batch_limit(batches.len())?;
        batches.push(ParsedBatch {
            pairs: current_batch,
            emit_nul_separator: false,
        });
    }
    Ok(batches)
}

fn parse_raw_mode(raw: &str) -> CliResult<Option<u32>> {
    let val = u32::from_str_radix(raw, 8).map_err(|_| {
        CliError::fatal(format!("invalid mode in diff-pairs record: '{raw}'"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
    })?;
    Ok((val != 0).then_some(val))
}

fn parse_raw_oid(raw: &str) -> CliResult<Option<ObjectHash>> {
    if raw.bytes().all(|b| b == b'0') && !raw.is_empty() {
        return Ok(None);
    }
    crate::internal::object_format::parse_repo_oid(raw)
        .map(Some)
        .map_err(|_| {
            CliError::fatal(format!("invalid object id in diff-pairs record: '{raw}'"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128)
        })
}

fn parse_raw_status(raw: &str) -> CliResult<(char, Option<u32>)> {
    let mut chars = raw.chars();
    let Some(letter) = chars.next() else {
        return Err(
            CliError::fatal("missing status letter in diff-pairs record")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        );
    };
    let tail = chars.as_str();
    match letter {
        'A' | 'D' | 'T' | 'U' => {
            if !tail.is_empty() {
                return Err(CliError::fatal(format!(
                    "unexpected score on status '{raw}' in diff-pairs record"
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128));
            }
            Ok((letter, None))
        }
        'M' | 'R' | 'C' => {
            if tail.is_empty() {
                Ok((letter, None))
            } else {
                let score = tail.parse::<u32>().map_err(|_| {
                    CliError::fatal(format!("invalid status score '{raw}' in diff-pairs record"))
                        .with_stable_code(StableErrorCode::CliInvalidArguments)
                        .with_exit_code(128)
                })?;
                Ok((letter, Some(score)))
            }
        }
        _ => Err(
            CliError::fatal(format!("unknown status '{raw}' in diff-pairs record"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_exit_code(128),
        ),
    }
}

/// Git C-style path quoting directly on raw path bytes (including non-UTF-8).
/// Control bytes (`< 0x20`, `0x7f`), `"`, and `\` are always escaped (wrapping
/// the whole path in `"..."`). Bytes `>= 0x80` are octal-escaped when
/// `quote_path` is `true` (Git's default); when `quote_path` is `false`, raw
/// bytes `>= 0x80` are emitted verbatim (matching Git's `quote_c_style`).
fn quote_path_bytes_c_style_raw(bytes: &[u8], quote_path: bool) -> Vec<u8> {
    let needs_quote =
        |b: u8| b < 0x20 || b == 0x7f || b == b'"' || b == b'\\' || (quote_path && b >= 0x80);
    if !bytes.iter().copied().any(needs_quote) {
        return bytes.to_vec();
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
                let _ = write!(out, "\\{b:03o}");
            }
            _ => out.push(b),
        }
    }
    out.push(b'"');
    out
}

fn quote_prefixed_path_bytes_c_style_raw(prefix: &[u8], bytes: &[u8], quote_path: bool) -> Vec<u8> {
    let mut combined = Vec::with_capacity(prefix.len() + bytes.len());
    combined.extend_from_slice(prefix);
    combined.extend_from_slice(bytes);
    quote_path_bytes_c_style_raw(&combined, quote_path)
}

/// Format a rename/copy path pair directly as raw bytes using Git's
/// `pprint_rename` rule: when either side requires C-style quoting, emit
/// `<old> => <new>` without `{prefix}{old_mid => new_mid}{suffix}` factoring.
fn rename_display_bytes_with_quote(old: &[u8], new: &[u8], quote_path: bool) -> Vec<u8> {
    let quoted_old = quote_path_bytes_c_style_raw(old, quote_path);
    let quoted_new = quote_path_bytes_c_style_raw(new, quote_path);
    if quoted_old != old || quoted_new != new {
        let mut out = Vec::with_capacity(quoted_old.len() + 4 + quoted_new.len());
        out.extend_from_slice(&quoted_old);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(&quoted_new);
        return out;
    }
    let mut pfx = 0usize;
    let mut i = 0usize;
    while i < old.len() && i < new.len() && old[i] == new[i] {
        if old[i] == b'/' {
            pfx = i + 1;
        }
        i += 1;
    }
    let min_i = pfx.saturating_sub(1);
    let mut sfx = 0usize;
    let (mut oi, mut ni) = (old.len(), new.len());
    while oi > min_i && ni > min_i && old[oi - 1] == new[ni - 1] {
        oi -= 1;
        ni -= 1;
        if old[oi] == b'/' {
            sfx = old.len() - oi;
        }
    }
    if pfx == 0 && sfx == 0 {
        let mut out = Vec::with_capacity(old.len() + 4 + new.len());
        out.extend_from_slice(old);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(new);
        out
    } else {
        let old_end = old.len() - sfx;
        let new_end = new.len() - sfx;
        let old_mid = if pfx <= old_end {
            &old[pfx..old_end]
        } else {
            &[]
        };
        let new_mid = if pfx <= new_end {
            &new[pfx..new_end]
        } else {
            &[]
        };
        let mut out = Vec::with_capacity(old.len() + new.len() + 6);
        out.extend_from_slice(&old[..pfx]);
        out.push(b'{');
        out.extend_from_slice(old_mid);
        out.extend_from_slice(b" => ");
        out.extend_from_slice(new_mid);
        out.push(b'}');
        out.extend_from_slice(&old[old_end..]);
        out
    }
}

fn path_bytes_for_stat_struct(bytes: &[u8], quote_path: bool) -> String {
    match std::str::from_utf8(bytes) {
        Ok(s) => s.to_string(),
        Err(_) => {
            String::from_utf8_lossy(&quote_path_bytes_c_style_raw(bytes, quote_path)).into_owned()
        }
    }
}

struct ContentLoadContext {
    storage: ClientStorage,
    context: usize,
    full_index: bool,
    want_binary_patch: bool,
    for_json: bool,
}

struct BuiltBatch {
    diff_output: DiffOutput,
    raw_patches: Vec<Vec<u8>>,
}

fn load_pair_blob_bounded(
    storage: &ClientStorage,
    oid: Option<ObjectHash>,
    total_bytes_used: &mut u64,
) -> CliResult<Vec<u8>> {
    let Some(hash) = oid else {
        return Ok(Vec::new());
    };
    let resolved = libra_core::internal::replace::resolve(hash);
    load_pair_blob_bounded_with_limits(
        storage,
        hash,
        resolved,
        MAX_PAIR_BLOB_BYTES,
        MAX_PAIR_TOTAL_BLOB_BYTES,
        total_bytes_used,
        true,
    )
}

fn load_pair_blob_bounded_with_limits(
    storage: &ClientStorage,
    requested_hash: ObjectHash,
    resolved: ObjectHash,
    per_blob_limit: u64,
    total_limit: u64,
    total_bytes_used: &mut u64,
    allow_lazy_fetch: bool,
) -> CliResult<Vec<u8>> {
    let remaining = total_limit.saturating_sub(*total_bytes_used);
    let effective_limit = per_blob_limit.min(remaining);

    let (bytes, obj_type) = match storage.get_typed_with_limit(&resolved, effective_limit) {
        Ok(res) => res,
        Err(git_internal::errors::GitError::ObjectNotFound(_))
            if allow_lazy_fetch
                && libra_core::internal::object_io::try_lazy_fetch_object(&resolved) =>
        {
            storage
                .get_typed_with_limit(&resolved, effective_limit)
                .map_err(|err| {
                    CliError::fatal(format!(
                        "failed to load blob '{requested_hash}' within diff-pairs size limit ({effective_limit} bytes): {err}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_exit_code(128)
                })?
        }
        Err(err) => {
            return Err(CliError::fatal(format!(
                "failed to load blob '{requested_hash}' within diff-pairs size limit ({effective_limit} bytes): {err}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
            .with_exit_code(128));
        }
    };

    if obj_type != ObjectType::Blob {
        return Err(CliError::fatal(format!(
            "expected blob object for '{requested_hash}', found {obj_type}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
        .with_exit_code(128));
    }

    let len = bytes.len() as u64;
    if len > effective_limit {
        return Err(CliError::fatal(format!(
            "blob '{requested_hash}' exceeds diff-pairs size limit ({effective_limit} bytes)"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
        .with_exit_code(128));
    }
    *total_bytes_used = total_bytes_used.saturating_add(len);
    Ok(bytes)
}

fn build_batch_diff_output(
    pairs: &[ParsedDiffPair],
    content_ctx: Option<&ContentLoadContext>,
    quote_path: bool,
    blob_bytes_used: &mut u64,
) -> CliResult<BuiltBatch> {
    let mut files = Vec::with_capacity(pairs.len());
    let mut raw_patches = Vec::with_capacity(pairs.len());
    let mut total_insertions = 0usize;
    let mut total_deletions = 0usize;
    let mut emitted_binary_patch = false;

    for pair in pairs {
        let status = match pair.status_char {
            'A' => "added",
            'D' => "deleted",
            'R' => "renamed",
            'C' => "copied",
            _ => "modified",
        };
        let similarity = matches!(pair.status_char, 'R' | 'C').then(|| pair.score.unwrap_or(0));
        let rewrite_dissimilarity = (pair.status_char == 'M').then_some(pair.score).flatten();
        let unmerged = pair.status_char == 'U';

        let Some(ctx) = content_ctx.filter(|_| !unmerged) else {
            files.push(DiffFileStat::from_plumbing_pair(
                path_bytes_for_stat_struct(&pair.path, quote_path),
                status.to_string(),
                0,
                0,
                String::new(),
                pair.old_path
                    .as_deref()
                    .map(|p| path_bytes_for_stat_struct(p, quote_path)),
                similarity,
                rewrite_dissimilarity,
                None,
                pair.old_id,
                pair.new_id,
                pair.old_mode,
                pair.new_mode,
                unmerged,
            ));
            raw_patches.push(Vec::new());
            continue;
        };

        let old_bytes = load_pair_blob_bounded(&ctx.storage, pair.old_id, blob_bytes_used)?;
        let new_bytes = load_pair_blob_bounded(&ctx.storage, pair.new_id, blob_bytes_used)?;
        let is_binary_bytes = |b: &[u8]| b.contains(&0) || std::str::from_utf8(b).is_err();
        let is_binary = is_binary_bytes(&old_bytes) || is_binary_bytes(&new_bytes);
        let old_path = pair.old_path.as_deref().unwrap_or(pair.path.as_slice());
        let new_path = pair.path.as_slice();

        let format_oid = |oid: Option<ObjectHash>| -> String {
            match oid {
                Some(h) => {
                    let full = h.to_string();
                    if ctx.full_index {
                        full
                    } else {
                        full.get(..7).unwrap_or(&full).to_string()
                    }
                }
                None => {
                    if ctx.full_index {
                        ObjectHash::zero_str(git_internal::hash::get_hash_kind()).to_string()
                    } else {
                        "0000000".to_string()
                    }
                }
            }
        };

        let q_old_prefixed = quote_prefixed_path_bytes_c_style_raw(b"a/", old_path, quote_path);
        let q_new_prefixed = quote_prefixed_path_bytes_c_style_raw(b"b/", new_path, quote_path);
        let q_old_name = quote_path_bytes_c_style_raw(old_path, quote_path);
        let q_new_name = quote_path_bytes_c_style_raw(new_path, quote_path);

        let mut raw_diff_bytes = Vec::new();
        raw_diff_bytes.extend_from_slice(b"diff --git ");
        raw_diff_bytes.extend_from_slice(&q_old_prefixed);
        raw_diff_bytes.push(b' ');
        raw_diff_bytes.extend_from_slice(&q_new_prefixed);
        raw_diff_bytes.push(b'\n');

        if pair.status_char == 'R' || pair.status_char == 'C' {
            let verb: &[u8] = if pair.status_char == 'C' {
                b"copy"
            } else {
                b"rename"
            };
            let _ = writeln!(
                raw_diff_bytes,
                "similarity index {}%",
                similarity.unwrap_or(0)
            );
            raw_diff_bytes.extend_from_slice(verb);
            raw_diff_bytes.extend_from_slice(b" from ");
            raw_diff_bytes.extend_from_slice(&q_old_name);
            raw_diff_bytes.push(b'\n');
            raw_diff_bytes.extend_from_slice(verb);
            raw_diff_bytes.extend_from_slice(b" to ");
            raw_diff_bytes.extend_from_slice(&q_new_name);
            raw_diff_bytes.push(b'\n');
        } else if let Some(pct) = rewrite_dissimilarity {
            let _ = writeln!(raw_diff_bytes, "dissimilarity index {pct}%");
        }

        match (pair.old_mode, pair.new_mode) {
            (None, Some(new_m)) => {
                let _ = writeln!(raw_diff_bytes, "new file mode {new_m:06o}");
            }
            (Some(old_m), None) => {
                let _ = writeln!(raw_diff_bytes, "deleted file mode {old_m:06o}");
            }
            (Some(old_m), Some(new_m)) if old_m != new_m => {
                let _ = writeln!(raw_diff_bytes, "old mode {old_m:06o}");
                let _ = writeln!(raw_diff_bytes, "new mode {new_m:06o}");
            }
            _ => {}
        }

        let mut insertions = 0usize;
        let mut deletions = 0usize;
        let mut binary_sizes = None;

        if old_bytes != new_bytes {
            let mode_suffix = match (pair.old_mode, pair.new_mode) {
                (Some(old_m), Some(new_m)) if old_m == new_m => format!(" {new_m:06o}"),
                _ => String::new(),
            };
            let _ = writeln!(
                raw_diff_bytes,
                "index {}..{}{mode_suffix}",
                format_oid(pair.old_id),
                format_oid(pair.new_id),
            );
            if is_binary {
                binary_sizes = Some((old_bytes.len() as u64, new_bytes.len() as u64));
                if ctx.want_binary_patch {
                    emitted_binary_patch = true;
                    let _ = write!(
                        raw_diff_bytes,
                        "GIT binary patch\nliteral {}\n{}\nliteral {}\n{}\n",
                        new_bytes.len(),
                        git_base85(&zlib_deflate(&new_bytes)),
                        old_bytes.len(),
                        git_base85(&zlib_deflate(&old_bytes)),
                    );
                } else {
                    let old_lbl: &[u8] = if pair.old_mode.is_none() {
                        b"/dev/null"
                    } else {
                        &q_old_prefixed
                    };
                    let new_lbl: &[u8] = if pair.new_mode.is_none() {
                        b"/dev/null"
                    } else {
                        &q_new_prefixed
                    };
                    raw_diff_bytes.extend_from_slice(b"Binary files ");
                    raw_diff_bytes.extend_from_slice(old_lbl);
                    raw_diff_bytes.extend_from_slice(b" and ");
                    raw_diff_bytes.extend_from_slice(new_lbl);
                    raw_diff_bytes.extend_from_slice(b" differ\n");
                }
            } else {
                let old_text = String::from_utf8_lossy(&old_bytes);
                let new_text = String::from_utf8_lossy(&new_bytes);
                let hunks = crate::command::diff::compute_unified_hunks(
                    &old_text,
                    &new_text,
                    ctx.context,
                    &DiffAlgorithm::Myers,
                );
                if !hunks.is_empty() {
                    let old_lbl: &[u8] = if pair.old_mode.is_none() {
                        b"/dev/null"
                    } else {
                        &q_old_prefixed
                    };
                    let new_lbl: &[u8] = if pair.new_mode.is_none() {
                        b"/dev/null"
                    } else {
                        &q_new_prefixed
                    };
                    raw_diff_bytes.extend_from_slice(b"--- ");
                    raw_diff_bytes.extend_from_slice(old_lbl);
                    raw_diff_bytes.push(b'\n');
                    raw_diff_bytes.extend_from_slice(b"+++ ");
                    raw_diff_bytes.extend_from_slice(new_lbl);
                    raw_diff_bytes.push(b'\n');
                    raw_diff_bytes.extend_from_slice(hunks.as_bytes());
                    let (ins, del) = count_body_changes(&hunks);
                    insertions = ins;
                    deletions = del;
                }
            }
        } else if is_binary {
            binary_sizes = Some((old_bytes.len() as u64, new_bytes.len() as u64));
        }

        total_insertions += insertions;
        total_deletions += deletions;
        let json_raw_diff = if ctx.for_json {
            String::from_utf8_lossy(&raw_diff_bytes).into_owned()
        } else {
            String::new()
        };
        raw_patches.push(raw_diff_bytes);
        files.push(DiffFileStat::from_plumbing_pair(
            path_bytes_for_stat_struct(&pair.path, quote_path),
            status.to_string(),
            insertions,
            deletions,
            json_raw_diff,
            pair.old_path
                .as_deref()
                .map(|p| path_bytes_for_stat_struct(p, quote_path)),
            similarity,
            rewrite_dissimilarity,
            binary_sizes,
            pair.old_id,
            pair.new_id,
            pair.old_mode,
            pair.new_mode,
            false,
        ));
    }

    let files_changed = files.len();
    Ok(BuiltBatch {
        diff_output: DiffOutput {
            old_ref: String::new(),
            new_ref: String::new(),
            files,
            total_insertions,
            total_deletions,
            files_changed,
            files_omitted: 0,
            external_diff_applied: false,
            binary_patch: emitted_binary_patch,
        },
        raw_patches,
    })
}

fn format_raw_z_bytes(pairs: &[ParsedDiffPair]) -> Vec<u8> {
    let zero = ObjectHash::zero_str(git_internal::hash::get_hash_kind());
    let mut out = Vec::new();
    for pair in pairs {
        let old_mode = pair
            .old_mode
            .map_or_else(|| "000000".to_string(), |m| format!("{m:06o}"));
        let new_mode = pair
            .new_mode
            .map_or_else(|| "000000".to_string(), |m| format!("{m:06o}"));
        let old_id = pair
            .old_id
            .map_or_else(|| zero.to_string(), |h| h.to_string());
        let new_id = pair
            .new_id
            .map_or_else(|| zero.to_string(), |h| h.to_string());
        let status_field = match pair.status_char {
            'R' | 'C' => format!("{}{:03}", pair.status_char, pair.score.unwrap_or(0)),
            'M' if pair.score.is_some() => format!("M{:03}", pair.score.unwrap_or(0)),
            c => c.to_string(),
        };
        let _ = write!(
            out,
            ":{old_mode} {new_mode} {old_id} {new_id} {status_field}\0"
        );
        if matches!(pair.status_char, 'R' | 'C') {
            out.extend_from_slice(pair.old_path.as_deref().unwrap_or(&[]));
            out.push(0);
        }
        out.extend_from_slice(&pair.path);
        out.push(0);
    }
    out
}

fn format_numstat_z_bytes(pairs: &[ParsedDiffPair], result: &DiffOutput) -> Vec<u8> {
    let mut out = Vec::new();
    for (pair, file) in pairs.iter().zip(result.files.iter()) {
        let (ins, del) = if file.binary.is_some() {
            ("-".to_string(), "-".to_string())
        } else {
            (file.insertions.to_string(), file.deletions.to_string())
        };
        if matches!(pair.status_char, 'R' | 'C') {
            let _ = write!(out, "{ins}\t{del}\t\0");
            out.extend_from_slice(pair.old_path.as_deref().unwrap_or(&[]));
            out.push(0);
            out.extend_from_slice(&pair.path);
            out.push(0);
        } else {
            let _ = write!(out, "{ins}\t{del}\t");
            out.extend_from_slice(&pair.path);
            out.push(0);
        }
    }
    out
}

fn stat_name_display_width(name: &[u8]) -> usize {
    String::from_utf8_lossy(name).chars().count()
}

fn format_stat_bytes(pairs: &[ParsedDiffPair], result: &DiffOutput, quote_path: bool) -> Vec<u8> {
    if pairs.is_empty() {
        return Vec::new();
    }
    let display_names: Vec<Vec<u8>> = pairs
        .iter()
        .map(|pair| {
            if matches!(pair.status_char, 'R' | 'C') {
                rename_display_bytes_with_quote(
                    pair.old_path.as_deref().unwrap_or(&[]),
                    &pair.path,
                    quote_path,
                )
            } else {
                quote_path_bytes_c_style_raw(&pair.path, quote_path)
            }
        })
        .collect();
    let max_name_len = display_names
        .iter()
        .map(|name| stat_name_display_width(name))
        .max()
        .unwrap_or(0);
    let max_changes = result
        .files
        .iter()
        .map(|f| f.insertions + f.deletions)
        .max()
        .unwrap_or(0);
    let mut count_width = max_changes.to_string().len();
    if result.files.iter().any(|f| f.binary.is_some()) {
        count_width = count_width.max(3);
    }

    let mut out = Vec::new();
    for ((pair, name), file) in pairs
        .iter()
        .zip(display_names.iter())
        .zip(result.files.iter())
    {
        if !out.is_empty() {
            out.push(b'\n');
        }
        out.push(b' ');
        out.extend_from_slice(name);
        let pad = max_name_len.saturating_sub(stat_name_display_width(name));
        out.resize(out.len() + pad, b' ');
        out.extend_from_slice(b" | ");
        if let Some((old_size, new_size)) = file.binary {
            let identical_valid_oids = pair.old_id.is_some() && pair.old_id == pair.new_id;
            if !(old_size == 0 && new_size == 0) && !identical_valid_oids {
                let _ = write!(
                    out,
                    "{:>count_width$} {old_size} -> {new_size} bytes",
                    "Bin"
                );
            } else {
                let _ = write!(out, "{:>count_width$}", "Bin");
            }
        } else if file.is_unmerged() {
            let nw = count_width.saturating_sub(1);
            let _ = write!(out, "{:>nw$}", "Unmerged");
        } else {
            let changes = file.insertions + file.deletions;
            let _ = write!(out, "{changes:>count_width$}");
            if file.insertions > 0 || file.deletions > 0 {
                out.push(b' ');
                out.resize(out.len() + file.insertions, b'+');
                out.resize(out.len() + file.deletions, b'-');
            }
        }
    }
    let shortstat = format_diff_shortstat_output(result);
    if !shortstat.is_empty() {
        if !out.is_empty() {
            out.push(b'\n');
        }
        out.extend_from_slice(shortstat.as_bytes());
    }
    out
}

fn format_summary_bytes(
    pairs: &[ParsedDiffPair],
    result: &DiffOutput,
    quote_path: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    let push_line = |out: &mut Vec<u8>, line: &[u8]| {
        if !out.is_empty() {
            out.push(b'\n');
        }
        out.extend_from_slice(line);
    };
    for (pair, file) in pairs.iter().zip(result.files.iter()) {
        let new_q = quote_path_bytes_c_style_raw(&pair.path, quote_path);
        if matches!(pair.status_char, 'R' | 'C') {
            let verb = if pair.status_char == 'C' {
                "copy"
            } else {
                "rename"
            };
            let renamed = rename_display_bytes_with_quote(
                pair.old_path.as_deref().unwrap_or(&[]),
                &pair.path,
                quote_path,
            );
            let mut line = Vec::with_capacity(verb.len() + renamed.len() + 12);
            let _ = write!(line, " {verb} ");
            line.extend_from_slice(&renamed);
            let _ = write!(line, " ({}%)", file.similarity.unwrap_or(0));
            push_line(&mut out, &line);
            if let (Some(old), Some(new)) = (pair.old_mode, pair.new_mode)
                && old != new
            {
                let mut mode_line = Vec::with_capacity(32 + new_q.len());
                let _ = write!(mode_line, " mode change {old:06o} => {new:06o} ");
                mode_line.extend_from_slice(&new_q);
                push_line(&mut out, &mode_line);
            }
            continue;
        }
        if let Some(pct) = file.rewrite_dissimilarity {
            let mut line = Vec::with_capacity(18 + new_q.len());
            line.extend_from_slice(b" rewrite ");
            line.extend_from_slice(&new_q);
            let _ = write!(line, " ({pct}%)");
            push_line(&mut out, &line);
        }
        match (pair.old_mode, pair.new_mode) {
            (None, Some(new_m)) => {
                let mut line = Vec::with_capacity(22 + new_q.len());
                let _ = write!(line, " create mode {new_m:06o} ");
                line.extend_from_slice(&new_q);
                push_line(&mut out, &line);
            }
            (Some(old_m), None) => {
                let mut line = Vec::with_capacity(22 + new_q.len());
                let _ = write!(line, " delete mode {old_m:06o} ");
                line.extend_from_slice(&new_q);
                push_line(&mut out, &line);
            }
            (Some(old_m), Some(new_m)) if old_m != new_m => {
                let mut line = Vec::with_capacity(32 + new_q.len());
                let _ = write!(line, " mode change {old_m:06o} => {new_m:06o} ");
                line.extend_from_slice(&new_q);
                push_line(&mut out, &line);
            }
            _ => {}
        }
    }
    out
}

fn render_batch(
    args: &DiffPairsArgs,
    want_patch: bool,
    pairs: &[ParsedDiffPair],
    built: &BuiltBatch,
    quote_path: bool,
) -> Vec<u8> {
    if args.no_patch || pairs.is_empty() {
        return Vec::new();
    }
    if args.name_only {
        let mut out = Vec::new();
        for pair in pairs {
            out.extend_from_slice(&pair.path);
            out.push(0);
        }
        return out;
    }
    if args.name_status {
        let mut out = Vec::new();
        for pair in pairs {
            if matches!(pair.status_char, 'R' | 'C') {
                let _ = write!(out, "{}{:03}\0", pair.status_char, pair.score.unwrap_or(0));
                out.extend_from_slice(pair.old_path.as_deref().unwrap_or(&[]));
                out.push(0);
                out.extend_from_slice(&pair.path);
                out.push(0);
            } else {
                let _ = write!(out, "{}\0", pair.status_char);
                out.extend_from_slice(&pair.path);
                out.push(0);
            }
        }
        return out;
    }

    let result = &built.diff_output;
    let all_utf8 = pairs.iter().all(ParsedDiffPair::is_utf8);
    let mut out: Vec<u8> = Vec::new();
    if args.raw {
        out.extend_from_slice(&format_raw_z_bytes(pairs));
    }
    if args.numstat {
        if !out.is_empty() && !out.ends_with(b"\0") && !out.ends_with(b"\n") {
            out.push(b'\n');
        }
        out.extend_from_slice(&format_numstat_z_bytes(pairs, result));
    }
    if args.stat {
        let stat = if all_utf8 && quote_path {
            format_diff_stat_output(result).into_bytes()
        } else {
            format_stat_bytes(pairs, result, quote_path)
        };
        if !stat.is_empty() {
            if !out.is_empty() && !out.ends_with(b"\n") && !out.ends_with(b"\0") {
                out.push(b'\n');
            }
            out.extend_from_slice(&stat);
            out.push(b'\n');
        }
    } else if args.shortstat {
        let shortstat = format_diff_shortstat_output(result);
        if !shortstat.is_empty() {
            if !out.is_empty() && !out.ends_with(b"\n") && !out.ends_with(b"\0") {
                out.push(b'\n');
            }
            out.extend_from_slice(shortstat.as_bytes());
            out.push(b'\n');
        }
    }
    if args.summary {
        let summary = format_summary_bytes(pairs, result, quote_path);
        if !summary.is_empty() {
            if !out.is_empty() && !out.ends_with(b"\n") && !out.ends_with(b"\0") {
                out.push(b'\n');
            }
            out.extend_from_slice(&summary);
            out.push(b'\n');
        }
    }
    if want_patch {
        let mut patch_bytes = Vec::new();
        for raw_patch in &built.raw_patches {
            if raw_patch.is_empty() {
                continue;
            }
            patch_bytes.extend_from_slice(raw_patch);
            if !patch_bytes.ends_with(b"\n") {
                patch_bytes.push(b'\n');
            }
        }
        if !patch_bytes.is_empty() {
            if args.raw && args.null && !out.is_empty() {
                out.push(0);
            } else if !out.is_empty() && !out.ends_with(b"\n") {
                out.push(b'\n');
            }
            out.extend_from_slice(&patch_bytes);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use flate2::{Compression, write::ZlibEncoder};
    use git_internal::hash::HashKind;

    use super::*;

    #[test]
    fn parse_diff_pairs_handles_modify_copy_rename_and_batch_separator() {
        let oid1 = "83db48f84ec878fbfb30b46d16630e944e34f205";
        let oid2 = "9bbb62083bfa8a7ed340ca7cc83bc29bcf081669";
        let input = format!(
            ":100644 100644 {oid1} {oid2} M\0a.txt\0\
             :100644 100644 {oid1} {oid2} C054\0a.txt\0b.txt\0\
             \0\
             :100644 100644 {oid1} {oid1} R100\0old\tname\0new\tname\0"
        );
        let batches = parse_diff_pairs_input(input.as_bytes()).expect("valid input");
        assert_eq!(batches.len(), 2);
        assert!(batches[0].emit_nul_separator);
        assert_eq!(batches[0].pairs.len(), 2);
        assert_eq!(batches[0].pairs[0].status_char, 'M');
        assert_eq!(batches[0].pairs[0].path, b"a.txt");
        assert_eq!(batches[0].pairs[1].status_char, 'C');
        assert_eq!(batches[0].pairs[1].score, Some(54));
        assert_eq!(batches[0].pairs[1].old_path.as_deref(), Some(&b"a.txt"[..]));
        assert_eq!(batches[0].pairs[1].path, b"b.txt");

        assert!(!batches[1].emit_nul_separator);
        assert_eq!(batches[1].pairs.len(), 1);
        assert_eq!(batches[1].pairs[0].status_char, 'R');
        assert_eq!(batches[1].pairs[0].score, Some(100));
        assert_eq!(
            batches[1].pairs[0].old_path.as_deref(),
            Some(&b"old\tname"[..])
        );
        assert_eq!(batches[1].pairs[0].path, b"new\tname");
    }

    #[test]
    fn parse_diff_pairs_rejects_malformed_or_truncated_records() {
        assert!(parse_diff_pairs_input(b"not-a-colon\0a\0").is_err());
        assert!(parse_diff_pairs_input(b":100644 100644 0000000 0000000 M\0").is_err());
        assert!(parse_diff_pairs_input(b":100644 100644 0000000 0000000 R100\0a\0").is_err());
        assert!(parse_diff_pairs_input(b":100644 100644 0000000 0000000 M").is_err());
        assert!(parse_diff_pairs_input(b":100644 100644 0000000 0000000 M extra\0a\0").is_err());
    }

    #[test]
    fn parse_diff_pairs_rejects_oversized_whitespace_packed_header_in_constant_memory() {
        // Construct a malformed ~2 MiB header packed with ~1,000,000 whitespace-separated tokens.
        let mut input = Vec::with_capacity(2 * 1024 * 1024 + 8);
        input.push(b':');
        for _ in 0..1_000_000 {
            input.extend_from_slice(b"a ");
        }
        input.push(0);
        input.extend_from_slice(b"path.txt\0");

        let err = parse_diff_pairs_input(&input)
            .expect_err("oversized whitespace-packed header must fail closed immediately");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(err.exit_code(), 128);
        assert!(
            err.message().contains("exceeds maximum length"),
            "unexpected error: {}",
            err.message()
        );
    }

    #[test]
    fn parse_diff_pairs_rejects_excessive_nul_batches_without_amplification() {
        let input = vec![0u8; MAX_DIFF_PAIRS_BATCHES + 10];
        let err = parse_diff_pairs_input(&input)
            .expect_err("excessive empty NUL batches must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(err.exit_code(), 128);
        assert!(err.message().contains("batch count exceeds maximum limit"));
    }

    #[test]
    fn parse_diff_pairs_preserves_non_utf8_raw_path_bytes() {
        let oid1 = "83db48f84ec878fbfb30b46d16630e944e34f205";
        let oid2 = "9bbb62083bfa8a7ed340ca7cc83bc29bcf081669";
        let mut input = format!(":100644 100644 {oid1} {oid2} M\0").into_bytes();
        input.extend_from_slice(b"dir/bad\xff.txt\0");
        let batches = parse_diff_pairs_input(&input).expect("non-utf8 path parses");
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].pairs.len(), 1);
        assert_eq!(batches[0].pairs[0].path, b"dir/bad\xff.txt");
        assert_eq!(
            quote_path_bytes_c_style_raw(&batches[0].pairs[0].path, true),
            b"\"dir/bad\\377.txt\""
        );
        assert_eq!(
            quote_prefixed_path_bytes_c_style_raw(b"a/", &batches[0].pairs[0].path, true),
            b"\"a/dir/bad\\377.txt\""
        );
        assert_eq!(
            quote_path_bytes_c_style_raw(&batches[0].pairs[0].path, false),
            b"dir/bad\xff.txt"
        );
        assert_eq!(
            quote_path_bytes_c_style_raw(b"dir/bad\t\xff.txt", false),
            b"\"dir/bad\\t\xff.txt\""
        );
        assert_eq!(
            rename_display_bytes_with_quote(b"dir/old\xff.txt", b"dir/new\xfe.txt", false),
            b"dir/{old\xff.txt => new\xfe.txt}"
        );
    }

    #[test]
    fn load_pair_blob_bounded_enforces_per_blob_and_total_caps_before_allocation() {
        let dir = tempfile::tempdir().expect("tempdir");
        let objects_dir = dir.path().join("objects");
        let storage = ClientStorage::try_init_local(objects_dir.clone()).expect("local storage");

        let small_data = b"hello world\n";
        let small_hash =
            ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, small_data)
                .expect("hash small blob");
        storage
            .put(&small_hash, small_data, ObjectType::Blob)
            .expect("store small blob");

        let medium_data = vec![b'x'; 64];
        let medium_hash =
            ObjectHash::from_type_and_data_for_kind(HashKind::Sha1, ObjectType::Blob, &medium_data)
                .expect("hash medium blob");
        storage
            .put(&medium_hash, &medium_data, ObjectType::Blob)
            .expect("store medium blob");

        // 1. Within limits succeeds and charges total_bytes_used.
        let mut used = 0u64;
        let loaded = load_pair_blob_bounded_with_limits(
            &storage, small_hash, small_hash, 32, 40, &mut used, false,
        )
        .expect("small blob within caps succeeds");
        assert_eq!(loaded, small_data);
        assert_eq!(used, small_data.len() as u64);

        // 2. Exceeding per-blob cap fails closed with exit 128 without charging budget.
        let err = load_pair_blob_bounded_with_limits(
            &storage,
            medium_hash,
            medium_hash,
            32,
            1024,
            &mut used,
            false,
        )
        .expect_err("blob exceeding per-blob cap must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(used, small_data.len() as u64);

        // 3. Exceeding remaining total budget fails closed with exit 128.
        let err = load_pair_blob_bounded_with_limits(
            &storage,
            medium_hash,
            medium_hash,
            1024,
            40,
            &mut used,
            false,
        )
        .expect_err("blob exceeding remaining total budget must fail closed");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(used, small_data.len() as u64);

        // 4. Synthetic loose object declaring a 10 GiB payload is rejected from its header
        //    BEFORE allocating or decompressing the body.
        let bomb_hash = crate::internal::object_format::parse_repo_oid(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        )
        .expect("valid synthetic sha1");
        let bomb_hex = bomb_hash.to_string();
        let bomb_path = objects_dir.join(&bomb_hex[..2]).join(&bomb_hex[2..]);
        std::fs::create_dir_all(bomb_path.parent().expect("parent")).expect("mkdir");
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder
            .write_all(b"blob 10737418240\0")
            .expect("write synthetic header");
        let compressed = encoder.finish().expect("finish zlib");
        std::fs::write(&bomb_path, &compressed).expect("write synthetic loose object");

        let mut bomb_used = 0u64;
        let err = load_pair_blob_bounded_with_limits(
            &storage,
            bomb_hash,
            bomb_hash,
            MAX_PAIR_BLOB_BYTES,
            MAX_PAIR_TOTAL_BLOB_BYTES,
            &mut bomb_used,
            false,
        )
        .expect_err("oversized declared loose blob must fail before full allocation");
        assert_eq!(err.exit_code(), 128);
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert_eq!(bomb_used, 0);
    }
}
