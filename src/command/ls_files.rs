//! Implements `ls-files` to list files in the index with basic filters.

use std::{
    collections::HashSet,
    fs,
    io::{self, Write},
    path::Path,
};

use clap::Parser;
use git_internal::{
    hash::ObjectHash,
    internal::{
        index::{Index, IndexEntry},
        object::{blob::Blob, tree::TreeItemMode},
    },
};
use regex::{Regex, RegexBuilder};
use serde::Serialize;

use crate::{
    command::{load_object, read_worktree_blob_bytes},
    utils::{
        attributes, beneath,
        error::{CliError, CliResult, StableErrorCode},
        object_ext,
        output::{OutputConfig, emit_json_data, stdout_write_error},
        path,
        pathspec::{PathspecError, PathspecSet, literal_pathspecs, resolve_literal_cwd_parts},
        util,
    },
};

/// `--help` examples for ls-files
pub const LS_FILES_EXAMPLES: &str = "\
EXAMPLES:
    libra ls-files                      List all files in the index (cached)
    libra ls-files --cached             Show only files staged in the index
    libra ls-files -d                   Show only deleted files (-d = --deleted)
    libra ls-files -m                   Show only modified files (-m = --modified)
    libra ls-files --stage              Include stage information (for conflicts)
    libra ls-files --others             Show untracked files
    libra ls-files -o --directory       Collapse untracked directories to dir/
    libra ls-files -o --directory --no-empty-directory  Omit empty untracked directories
    libra ls-files --exclude-standard   Exclude files matching standard ignore sources
    libra ls-files -o -x '*.log'        Show untracked files except ones matching a pattern
    libra ls-files -o -X .gitignore-extra  Read extra exclude patterns from a file
    libra ls-files -o --exclude-per-directory=.gitignore  Read per-directory exclude files
    libra ls-files -i -o --exclude-standard  List only the ignored untracked files
    libra ls-files -d -m --deduplicate  Suppress duplicate paths across filters/stages
    libra ls-files tracked-dir          Limit output to a pathspec
    libra ls-files --error-unmatch src  Fail if a pathspec matches nothing
    libra ls-files -z --others          Emit NUL-delimited records for scripts
    libra ls-files -s                   Short output with stage info
    libra ls-files -s --abbrev=8        Abbreviate object names to 8 digits
    libra ls-files -t                   Prefix each path with a status tag
    libra ls-files -u                   Show only unmerged (conflict) entries
    libra ls-files --eol                Show index/worktree line-ending info per file
    libra ls-files --format='%(objectmode) %(objectname) %(stage)%x09%(path)'  Custom format output
    libra ls-files --with-tree=HEAD     Include paths deleted from index since HEAD (read-only)";

#[derive(Parser, Debug)]
#[command(after_help = LS_FILES_EXAMPLES)]
pub struct LsFilesArgs {
    /// Show only staged (cached) files in the index
    #[clap(long, short = 'c')]
    pub cached: bool,

    /// Show only deleted files
    #[clap(long, short = 'd')]
    pub deleted: bool,

    /// Show only modified files
    #[clap(long, short = 'm')]
    pub modified: bool,

    /// Include stage information for conflict resolution
    #[clap(long)]
    pub stage: bool,

    /// Show untracked files (not in index)
    #[clap(long, short = 'o')]
    pub others: bool,

    /// If a whole directory is classified as "other", show just its name
    /// (with a trailing slash) and not its whole contents.
    #[clap(long = "directory")]
    pub directory: bool,

    /// Do not list empty directories. Has no effect without `--directory`.
    #[clap(long = "no-empty-directory")]
    pub no_empty_directory: bool,

    /// Show only ignored files (the inverse of the usual listing). Must be combined
    /// with `--others` (ignored untracked files) and/or `--cached` (tracked files
    /// that match an exclude pattern), and needs an exclude source —
    /// `--exclude-standard`, `--exclude-per-directory`, or an explicit `-x`/`-X` pattern.
    #[clap(long = "ignored", short = 'i')]
    pub ignored: bool,

    /// Exclude files matching standard Git/Libra ignore sources
    #[clap(long)]
    pub exclude_standard: bool,

    /// Skip untracked files matching `<pattern>` (gitignore syntax) in the
    /// `--others` listing. Repeatable; supplements `--exclude-standard`.
    #[clap(long = "exclude", short = 'x', value_name = "PATTERN")]
    pub exclude: Vec<String>,

    /// Read additional exclude patterns from `<file>` (one per line, `#`
    /// comments and blank lines ignored) and apply them like `-x`. Repeatable.
    #[clap(long = "exclude-from", short = 'X', value_name = "FILE")]
    pub exclude_from: Vec<String>,

    /// Read additional exclude patterns from `<file>` in each directory
    /// traversed for `--others` (e.g. `.gitignore`). Later occurrences override
    /// earlier ones.
    #[clap(
        long = "exclude-per-directory",
        value_name = "FILE",
        overrides_with = "exclude_per_directory"
    )]
    pub exclude_per_directory: Option<String>,

    /// Exit with an error when any pathspec matches no files
    #[clap(long)]
    pub error_unmatch: bool,

    /// Separate records with NUL instead of newline
    #[clap(short = 'z')]
    pub nul_terminate: bool,

    /// Short output format with mode and hash
    #[clap(short = 's')]
    pub short: bool,

    /// Prefix each path with a status tag (H=cached, R=removed/deleted,
    /// C=modified/changed, ?=other/untracked, M=unmerged, S=skip-worktree)
    #[clap(short = 't')]
    pub tag: bool,

    /// Like `-t`, but use lowercase letters for files marked assume-unchanged
    /// (`CE_VALID`, e.g. `h` for cached or `s` for skip-worktree + assume-unchanged).
    #[clap(short = 'v')]
    pub show_valid: bool,

    /// Show only unmerged (conflict) entries — index stages 1/2/3 — in
    /// stage-style output
    #[clap(short = 'u', long)]
    pub unmerged: bool,

    /// Force repository-root-relative paths. Accepted for Git compatibility;
    /// Libra always prints repo-root-relative paths, so this is a no-op
    #[clap(long)]
    pub full_name: bool,

    /// Abbreviate object names to N hex digits in `-s`/`--stage` output
    /// (bare `--abbrev` uses 7). Libra truncates to a fixed length rather than
    /// computing the shortest unique prefix.
    #[clap(long, value_name = "N", num_args = 0..=1, require_equals = true, default_missing_value = "7")]
    pub abbrev: Option<usize>,

    /// Show line-ending info for each file: `i/<eol> w/<eol> attr/<attr>`
    /// before the path, where `<eol>` is `lf`/`crlf`/`mixed`/`none`/`-text` for
    /// the index blob (`i/`) and the worktree file (`w/`), and `attr/` reports
    /// effective `text`/`crlf`/`eol` attributes (`text`, `-text`, `text=auto`,
    /// `text eol=lf`, `text eol=crlf`, etc.).
    #[clap(long)]
    pub eol: bool,

    /// Show the cached stat data (ctime/mtime/dev/ino/uid/gid/size/flags) for
    /// each cached entry, matching Git's `ls-files --debug` block format.
    /// Composes with `-s`/`-t`/`--eol` (the block follows each record).
    #[clap(long = "debug")]
    pub debug: bool,

    /// When only filenames are shown, suppress duplicate path entries that may
    /// arise from multiple conflict stages or combining filters like `-d -m`.
    /// Has no effect when `-t`, `-s`/`--stage`, or `-u`/`--unmerged` is active.
    #[clap(long = "deduplicate")]
    pub deduplicate: bool,

    /// Format each entry with a custom format string instead of the default
    /// layout. Supported placeholders: `%(path)`, `%(objectmode)`,
    /// `%(objectname)`, `%(objecttype)`, `%(objectsize)`, `%(objectsize:padded)`,
    /// `%(stage)`, `%(eolinfo:index)`, `%(eolinfo:worktree)`, `%(eolattr)`,
    /// `%xNN` (hex byte escape, e.g. `%x09`), and `%%`.
    #[clap(long = "format", value_name = "FORMAT", overrides_with = "format")]
    pub format: Option<String>,

    /// Pretend that paths removed since `<tree-ish>` are still present in the
    /// index (read-only memory overlay; never writes the index or working tree).
    /// Cannot be combined with `-s`/`--stage` or `-u`/`--unmerged`.
    #[clap(
        long = "with-tree",
        value_name = "TREE-ISH",
        overrides_with = "with_tree"
    )]
    pub with_tree: Option<String>,

    /// Recursively call `ls-files` on each active/populated submodule in the
    /// repository. Cannot be combined with `--error-unmatch`, `--with-tree`,
    /// `-o`/`--others`, `-d`/`--deleted`, `-m`/`--modified`, `-u`/`--unmerged`,
    /// or `-i`/`--ignored`.
    #[clap(long = "recurse-submodules")]
    pub recurse_submodules: bool,

    /// Limit output to files matching the given pathspec(s)
    #[clap(value_name = "pathspec")]
    pub pathspec: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEntry {
    path: String,
    hash: Option<String>,
    mode: Option<String>,
    stage: Option<u32>,
    status: String,
    /// Index v3 extended flag; omitted from JSON so the documented output
    /// shape stays stable (visible through `-t`/`-v` instead).
    #[serde(skip)]
    pub skip_worktree: bool,
    /// Index `CE_VALID` (`assume-unchanged`) flag; omitted from JSON so the
    /// documented output shape stays stable (visible through `-v` lowercase
    /// tags and `--debug` flags word).
    #[serde(skip)]
    pub assume_valid: bool,
    /// Cached stat data for `--debug`; `None` for worktree-only (`-o`) rows.
    /// Omitted from JSON for the same reason as `skip_worktree`.
    #[serde(skip)]
    pub stat: Option<CachedStat>,
}

/// The index's cached stat fields, as `ls-files --debug` prints them.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct CachedStat {
    /// `<seconds>:<nanoseconds>`, exactly as `Time` renders.
    pub ctime: String,
    pub mtime: String,
    pub dev: u32,
    pub ino: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u32,
    pub flags: u32,
}

impl CachedStat {
    fn from_entry(entry: &git_internal::internal::index::IndexEntry) -> Self {
        // Git's `ls-files --debug` prints the cached stat block and the 16-bit
        // flags word: 12 name-length bits, 2 stage bits, then the assume-valid
        // and extended markers. `skip-worktree`/`intent-to-add` live in the v3
        // EXTENDED word (which Git does not print either); an entry carrying
        // them sets the extended marker here.
        let extended = entry.flags.skip_worktree || entry.flags.intent_to_add;
        let flags = u32::from(entry.flags.name_length & 0x0fff)
            | (u32::from(entry.flags.stage) & 0x3) << 12
            | u32::from(extended) << 14
            | u32::from(entry.flags.assume_valid) << 15;
        Self {
            // `Time` renders as `<seconds>:<nanos>` (Git's `--debug` shape).
            ctime: entry.ctime.to_string(),
            mtime: entry.mtime.to_string(),
            dev: entry.dev,
            ino: entry.ino,
            uid: entry.uid,
            gid: entry.gid,
            size: entry.size,
            flags,
        }
    }

    /// Git's `ls-files --debug` block (the path line is written by the caller).
    fn render(&self) -> String {
        format!(
            "  ctime: {c}\n  mtime: {m}\n  dev: {dev}\tino: {ino}\n  uid: {uid}\tgid: {gid}\n  size: {size}\tflags: {flags}",
            c = self.ctime,
            m = self.mtime,
            dev = self.dev,
            ino = self.ino,
            uid = self.uid,
            gid = self.gid,
            size = self.size,
            flags = self.flags,
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FormatToken {
    Literal(Vec<u8>),
    Path,
    ObjectMode,
    ObjectName,
    ObjectType,
    ObjectSize,
    ObjectSizePadded,
    Stage,
    EolInfoIndex,
    EolInfoWorktree,
    EolAttr,
}

#[derive(Debug, Clone)]
struct CompiledFormat {
    tokens: Vec<FormatToken>,
}

fn bad_format_error(detail: impl std::fmt::Display) -> CliError {
    CliError::fatal(format!("bad ls-files format: {detail}"))
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
        .with_hint(
            "supported --format placeholders: %(path), %(objectmode), %(objectname), %(objecttype), %(objectsize), %(objectsize:padded), %(stage), %(eolinfo:index), %(eolinfo:worktree), %(eolattr), %xNN, %%",
        )
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

impl CompiledFormat {
    fn parse(raw: &str) -> CliResult<Self> {
        let bytes = raw.as_bytes();
        let mut tokens = Vec::new();
        let mut literal = Vec::new();
        let mut i = 0usize;

        while i < bytes.len() {
            if bytes[i] != b'%' {
                literal.push(bytes[i]);
                i += 1;
                continue;
            }
            match bytes.get(i + 1).copied() {
                Some(b'%') => {
                    literal.push(b'%');
                    i += 2;
                }
                Some(b'x') => {
                    if let (Some(hi), Some(lo)) = (
                        bytes.get(i + 2).copied().and_then(hex_nibble),
                        bytes.get(i + 3).copied().and_then(hex_nibble),
                    ) {
                        literal.push((hi << 4) | lo);
                        i += 4;
                    } else {
                        return Err(bad_format_error(format!(
                            "element '{}' does not start with '('",
                            &raw[i + 1..]
                        )));
                    }
                }
                Some(b'(') => {
                    if !literal.is_empty() {
                        tokens.push(FormatToken::Literal(std::mem::take(&mut literal)));
                    }
                    let rest = &raw[i + 2..];
                    let Some(close_rel) = rest.find(')') else {
                        return Err(bad_format_error(format!(
                            "element '{}' does not end in ')'",
                            &raw[i + 1..]
                        )));
                    };
                    let atom = &rest[..close_rel];
                    let token = match atom {
                        "path" => FormatToken::Path,
                        "objectmode" => FormatToken::ObjectMode,
                        "objectname" => FormatToken::ObjectName,
                        "objecttype" => FormatToken::ObjectType,
                        "objectsize" => FormatToken::ObjectSize,
                        "objectsize:padded" => FormatToken::ObjectSizePadded,
                        "stage" => FormatToken::Stage,
                        "eolinfo:index" => FormatToken::EolInfoIndex,
                        "eolinfo:worktree" => FormatToken::EolInfoWorktree,
                        "eolattr" => FormatToken::EolAttr,
                        _ => return Err(bad_format_error(format!("%({atom})"))),
                    };
                    tokens.push(token);
                    i = i + 2 + close_rel + 1;
                }
                _ => {
                    return Err(bad_format_error(format!(
                        "element '{}' does not start with '('",
                        &raw[i + 1..]
                    )));
                }
            }
        }
        if !literal.is_empty() {
            tokens.push(FormatToken::Literal(literal));
        }
        Ok(Self { tokens })
    }

    fn needs_eol_worktree(&self) -> bool {
        self.tokens
            .iter()
            .any(|t| matches!(t, FormatToken::EolInfoWorktree))
    }

    fn needs_eol_attr(&self) -> bool {
        self.tokens
            .iter()
            .any(|t| matches!(t, FormatToken::EolAttr))
    }

    fn needs_object_size(&self) -> bool {
        self.tokens
            .iter()
            .any(|t| matches!(t, FormatToken::ObjectSize | FormatToken::ObjectSizePadded))
    }

    fn render_entry(
        &self,
        entry: &FileEntry,
        display: &str,
        abbrev: Option<usize>,
        eol_ctx: &EolContext,
        storage: Option<&crate::utils::client_storage::ClientStorage>,
        out: &mut Vec<u8>,
    ) {
        let mut eol_cache = EntryEolCache::default();
        let mut cached_size: Option<Option<usize>> = None;
        for token in &self.tokens {
            match token {
                FormatToken::Literal(bytes) => out.extend_from_slice(bytes),
                FormatToken::Path => out.extend_from_slice(display.as_bytes()),
                FormatToken::ObjectMode => {
                    if let Some(mode) = entry.mode.as_deref() {
                        out.extend_from_slice(mode.as_bytes());
                    }
                }
                FormatToken::ObjectName => {
                    if let Some(hash) = entry.hash.as_deref() {
                        let rendered = match abbrev {
                            Some(n) => hash.get(..n.min(hash.len())).unwrap_or(hash),
                            None => hash,
                        };
                        out.extend_from_slice(rendered.as_bytes());
                    }
                }
                FormatToken::ObjectType => {
                    let obj_type = match entry.mode.as_deref() {
                        Some("160000") => "commit",
                        Some("040000") => "tree",
                        Some(_) => "blob",
                        None => "",
                    };
                    out.extend_from_slice(obj_type.as_bytes());
                }
                FormatToken::ObjectSize | FormatToken::ObjectSizePadded => {
                    let size_opt = *cached_size.get_or_insert_with(|| {
                        if matches!(entry.mode.as_deref(), Some("160000" | "040000") | None) {
                            return None;
                        }
                        if let Some(hash_str) = entry.hash.as_deref()
                            && let Ok(oid) =
                                crate::internal::object_format::parse_repo_oid(hash_str)
                            && let Some(store) = storage
                            && let Ok(bytes) = store.get(&oid)
                        {
                            return Some(bytes.len());
                        }
                        entry.stat.as_ref().map(|s| s.size as usize)
                    });
                    match (token, size_opt) {
                        (FormatToken::ObjectSize, Some(sz)) => {
                            let _ = write!(out, "{sz}");
                        }
                        (FormatToken::ObjectSize, None) => {
                            out.push(b'-');
                        }
                        (FormatToken::ObjectSizePadded, Some(sz)) => {
                            let _ = write!(out, "{sz:>7}");
                        }
                        (FormatToken::ObjectSizePadded, None) => {
                            out.extend_from_slice(b"      -");
                        }
                        _ => {}
                    }
                }
                FormatToken::Stage => {
                    if let Some(stage) = entry.stage {
                        let _ = write!(out, "{stage}");
                    }
                }
                FormatToken::EolInfoIndex => {
                    out.extend_from_slice(eol_cache.index(entry).as_bytes());
                }
                FormatToken::EolInfoWorktree => {
                    out.extend_from_slice(eol_cache.worktree(entry, eol_ctx).as_bytes());
                }
                FormatToken::EolAttr => {
                    out.extend_from_slice(eol_cache.attr(entry, eol_ctx).as_bytes());
                }
            }
        }
    }
}

struct LsFilesResult {
    entries: Vec<FileEntry>,
    compiled_format: Option<CompiledFormat>,
    unmatch_error: Option<CliError>,
}

pub async fn execute(args: LsFilesArgs) -> CliResult<()> {
    let output = OutputConfig::default();
    // W1 §C.4.1.1: the sparse view is per-worktree — filter with THIS
    // worktree's view.
    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    let view = crate::internal::sparse::SparseView::load(&scope).await;
    let result = run_ls_files(&args, &view, output.is_json()).await?;
    render_output(
        &result.entries,
        result.compiled_format.as_ref(),
        &args,
        &output,
    )?;
    if let Some(err) = result.unmatch_error {
        return Err(err);
    }
    Ok(())
}

pub async fn execute_safe(args: LsFilesArgs, output: &OutputConfig) -> CliResult<()> {
    let scope = crate::internal::worktree_scope::WorktreeScope::for_request();
    let view = crate::internal::sparse::SparseView::load(&scope).await;
    let result = run_ls_files(&args, &view, output.is_json()).await?;
    render_output(
        &result.entries,
        result.compiled_format.as_ref(),
        &args,
        output,
    )?;
    if let Some(err) = result.unmatch_error {
        return Err(err);
    }
    Ok(())
}

fn validate_format_combinations(args: &LsFilesArgs, json: bool) -> CliResult<()> {
    if args.recurse_submodules {
        if args.error_unmatch {
            return Err(CliError::fatal(
                "ls-files --recurse-submodules does not support --error-unmatch",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(128)
            .with_hint("omit --error-unmatch when using --recurse-submodules"));
        }
        if args.with_tree.is_some()
            || args.others
            || args.deleted
            || args.modified
            || args.unmerged
            || args.ignored
        {
            return Err(
                CliError::fatal("ls-files --recurse-submodules unsupported mode")
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
                    .with_exit_code(128)
                    .with_hint(
                        "--recurse-submodules only supports cached listing (-c/-s/-t/-v/--stage/--format)",
                    ),
            );
        }
    }
    if args.format.is_some() {
        if args.short || args.stage || args.others || args.tag || args.deduplicate || args.eol {
            return Err(CliError::fatal(
                "--format cannot be used with -s, --stage, -o, -t, --deduplicate, --eol",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129)
            .with_hint("remove the incompatible display/filter option or omit --format"));
        }
        if json {
            return Err(CliError::fatal(
                "ls-files --format cannot be combined with --json or --machine",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments)
            .with_exit_code(129)
            .with_hint("choose either custom --format text output or JSON/machine output"));
        }
    }
    if args.with_tree.is_some() && (args.unmerged || args.short || args.stage) {
        return Err(CliError::fatal(
            "options 'ls-files --with-tree' and '-s/-u' cannot be used together",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(128)
        .with_hint("omit --with-tree or remove -s/--stage/-u/--unmerged"));
    }
    Ok(())
}

const MAX_SUBMODULE_RECURSION_DEPTH: usize = 16;

/// Locate a populated submodule's index file (`.libra/index`, `.git/index`, or
/// a `.git` gitfile pointing to a gitdir with `index`), returning `None` if the
/// submodule is unpopulated or has no readable index.
fn find_populated_submodule_index(sub_workdir: &Path) -> Option<std::path::PathBuf> {
    let libra_idx = sub_workdir.join(".libra").join("index");
    if libra_idx.is_file() {
        return Some(libra_idx);
    }
    let git_entry = sub_workdir.join(".git");
    let meta = fs::symlink_metadata(&git_entry).ok()?;
    if meta.is_dir() {
        let idx = git_entry.join("index");
        return idx.is_file().then_some(idx);
    }
    if meta.is_file() {
        let text = fs::read_to_string(&git_entry).ok()?;
        let line = text.lines().next()?.trim();
        let raw_dir = line
            .strip_prefix("gitdir:")
            .or_else(|| line.strip_prefix("libradir:"))?
            .trim();
        if raw_dir.is_empty() {
            return None;
        }
        let gitdir = if Path::new(raw_dir).is_absolute() {
            std::path::PathBuf::from(raw_dir)
        } else {
            sub_workdir.join(raw_dir)
        };
        let idx = gitdir.join("index");
        return idx.is_file().then_some(idx);
    }
    None
}

/// Recursively collect cached entries from a populated submodule's index under
/// `prefix/` (matching Git's `ls-files --recurse-submodules`). Returns `true`
/// if the submodule was populated and recursed, `false` if unpopulated (in
/// which case the caller emits the gitlink entry itself).
fn collect_submodule_cached_entries(
    sub_workdir: &Path,
    prefix: &str,
    depth: usize,
    entries: &mut Vec<FileEntry>,
) -> bool {
    if depth >= MAX_SUBMODULE_RECURSION_DEPTH {
        return false;
    }
    let Some(idx_path) = find_populated_submodule_index(sub_workdir) else {
        return false;
    };
    let Ok(sub_index) = Index::load(&idx_path) else {
        return false;
    };
    for stage in 0u8..=3u8 {
        for sub_entry in sub_index.tracked_entries(stage) {
            let full_path = format!("{prefix}/{}", sub_entry.name);
            if sub_entry.mode == 0o160000 {
                let nested_workdir = sub_workdir.join(&sub_entry.name);
                if collect_submodule_cached_entries(&nested_workdir, &full_path, depth + 1, entries)
                {
                    continue;
                }
            }
            let status = if stage > 0 { "unmerged" } else { "cached" };
            entries.push(FileEntry {
                path: full_path,
                hash: Some(sub_entry.hash.to_string()),
                mode: Some(format!("{:06o}", sub_entry.mode)),
                stage: Some(stage as u32),
                status: status.to_string(),
                skip_worktree: sub_entry.flags.skip_worktree,
                assume_valid: sub_entry.flags.assume_valid,
                stat: Some(CachedStat::from_entry(sub_entry)),
            });
        }
    }
    true
}

fn tree_item_mode_to_index_mode(mode: TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o100644,
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Commit => 0o160000,
        TreeItemMode::Tree => 0o040000,
    }
}

async fn resolve_with_tree_ish(tree_ish: &str) -> CliResult<ObjectHash> {
    util::resolve_tree_ish_typed(tree_ish)
        .await
        .map_err(|error| match error {
            util::CommitBaseError::HeadUnborn | util::CommitBaseError::InvalidReference(_) => {
                CliError::fatal(format!("not a valid tree-ish '{tree_ish}': {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            }
            util::CommitBaseError::Ambiguous { name, candidates } => {
                util::ambiguous_short_oid_error(&name, &candidates)
            }
            util::CommitBaseError::ReadFailure(detail) => {
                CliError::fatal(format!("failed to read tree-ish '{tree_ish}': {detail}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                    .with_exit_code(128)
            }
            util::CommitBaseError::CorruptReference(detail) => {
                CliError::fatal(format!("tree-ish '{tree_ish}' is corrupt: {detail}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                    .with_exit_code(128)
            }
        })
}

/// Overlay entries from `<tree-ish>` onto an in-memory [`Index`] view without
/// mutating disk state: paths already present in the index (at any stage) keep
/// their index entry/OID, while paths absent from the index are added at
/// stage 1 (matching Git's `overlay_tree_on_index`).
async fn overlay_tree_on_index(index: &mut Index, tree_ish: &str) -> CliResult<()> {
    let tree_id = resolve_with_tree_ish(tree_ish).await?;
    let items = object_ext::try_load_tree_plain_items_with_mode(&tree_id).map_err(|err| {
        CliError::fatal(format!("failed to read tree '{tree_ish}': {err}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
            .with_exit_code(128)
    })?;
    let existing_paths: HashSet<String> = (0u8..=3)
        .flat_map(|stage| index.tracked_entries(stage))
        .map(|entry| entry.name.clone())
        .collect();
    for (rel_path, oid, mode) in items {
        let name = rel_path.to_string_lossy().replace('\\', "/");
        if existing_paths.contains(&name) {
            continue;
        }
        let mut entry = IndexEntry::new_from_blob(name, oid, 0);
        entry.mode = tree_item_mode_to_index_mode(mode);
        entry.flags.stage = 1;
        index.add(entry);
    }
    Ok(())
}

async fn run_ls_files(
    _args: &LsFilesArgs,
    view: &crate::internal::sparse::SparseView,
    json: bool,
) -> CliResult<LsFilesResult> {
    util::require_repo().map_err(|_| CliError::repo_not_found())?;
    validate_format_combinations(_args, json)?;
    let compiled_format = _args
        .format
        .as_deref()
        .map(CompiledFormat::parse)
        .transpose()?;
    let workdir = util::working_dir();
    let current_dir = util::cur_dir();
    let ignore_case = if _args.others {
        crate::utils::path_case::effective_ignore_case()
            .await
            .map_err(|error| {
                CliError::fatal(format!("failed to read core.ignorecase: {error}"))
                    .with_stable_code(StableErrorCode::RepoStateInvalid)
            })?
    } else {
        false
    };
    let pathspecs = PathspecSet::from_workdir(&_args.pathspec, &current_dir, &workdir)
        .map_err(pathspec_error_to_cli)?;

    let mut index = Index::load(path::index()).map_err(|source| {
        CliError::fatal(format!("failed to load index: {source}"))
            .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    if let Some(tree_ish) = _args.with_tree.as_deref() {
        overlay_tree_on_index(&mut index, tree_ish).await?;
    }

    // Explicit `-x <pattern>` / `-X <file>` exclude sources (gitignore syntax),
    // compiled once into an in-memory matcher. They supplement `--exclude-standard`
    // for the `--others` listing and count toward the `-i` ignored set.
    let exclude_patterns = collect_ls_files_exclude_patterns(_args)?;
    let custom_excludes =
        util::build_exclude_matcher(&workdir, &exclude_patterns).map_err(|e| {
            CliError::command_usage(e).with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
    let per_dir_excludes = match _args.exclude_per_directory.as_deref() {
        Some(rule_filename) => Some(
            util::build_per_directory_matcher(&workdir, rule_filename).map_err(|e| {
                CliError::command_usage(e).with_stable_code(StableErrorCode::CliInvalidArguments)
            })?,
        ),
        None => None,
    };
    // Whether a path is excluded, with Git source precedence:
    //   1. explicit `-x`/`-X` matcher (highest precedence),
    //   2. `--exclude-per-directory` stacked deepest-to-shallowest,
    //   3. `--exclude-standard` rules (lowest precedence).
    let is_excluded = |abs: &Path, is_dir: bool| -> io::Result<bool> {
        if let Some(verdict) = custom_excludes
            .as_ref()
            .and_then(|m| util::exclude_matcher_verdict(m, &workdir, abs, is_dir))
        {
            return Ok(verdict);
        }
        if let Some(matcher) = per_dir_excludes.as_ref()
            && let Some(verdict) = util::per_directory_verdict(matcher, &workdir, abs, is_dir)
                .map_err(io::Error::other)?
        {
            return Ok(verdict);
        }
        Ok(_args.exclude_standard && util::check_gitignore_as_dir(&workdir, abs, is_dir))
    };

    // `-i`/`--ignored` flips the listing to the ignored set. Like Git, it must be
    // paired with `-o`/`-c` and needs an exclude source (`--exclude-standard`,
    // `--exclude-per-directory`, or an explicit `-x`/`-X` pattern).
    if _args.ignored {
        if !_args.others && !_args.cached {
            return Err(CliError::fatal(
                "ls-files -i must be used with either -o or -c".to_string(),
            )
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if !_args.exclude_standard
            && exclude_patterns.is_empty()
            && _args.exclude_per_directory.is_none()
        {
            return Err(CliError::fatal(
                "ls-files --ignored needs some exclude pattern".to_string(),
            )
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    }

    let mut entries = Vec::new();
    let include_cached = _args.cached || (!_args.deleted && !_args.modified && !_args.others);

    // In `-i`/`--ignored` mode the cached (tracked-matching-exclude) listing is
    // requested ONLY by an explicit `-c`/`--cached`; `-i -o` (even with display
    // flags like `-s`/`-t`/`-u`) must stay others-only, matching Git.
    let run_cached_block = if _args.ignored {
        _args.cached
    } else {
        include_cached
            || _args.deleted
            || _args.modified
            || _args.stage
            || _args.short
            || _args.unmerged
            || _args.tag
            || _args.show_valid
    };

    if run_cached_block {
        // `-u`/`--unmerged` restricts the listing to conflict stages 1/2/3.
        // Every other cached listing (plain, `-c`, `-z`, `--json`, `-v`) walks
        // stages 0/1/2/3, so an unmerged path prints one line per stage, like
        // Git's `show_files`.
        let stages: &[u8] = if _args.unmerged {
            &[1, 2, 3]
        } else {
            &[0, 1, 2, 3]
        };
        // Worktree state is only needed to *filter* (`-d`/`-m`), to *label* (`-t`),
        // or to fill the `status` field the JSON shape always carries. Plain
        // `ls-files` is a pure index dump — Git never touches the worktree for it.
        // Computing it unconditionally made every entry stat, and every file get
        // read and hashed, which turns this command into minutes on a large or
        // remotely-backed worktree.
        let needs_worktree_state =
            _args.deleted || _args.modified || _args.tag || _args.show_valid || json;
        for stage in stages {
            for entry in index.tracked_entries(*stage) {
                let worktree_path = workdir.join(&entry.name);
                if _args.recurse_submodules
                    && entry.mode == 0o160000
                    && collect_submodule_cached_entries(
                        &worktree_path,
                        &entry.name,
                        0,
                        &mut entries,
                    )
                {
                    continue;
                }
                // `-i`: among cached entries, list only those matching an exclude
                // pattern — standard sources under `--exclude-standard`,
                // `--exclude-per-directory`, or an explicit `-x`/`-X` pattern
                // (a tracked file that would be ignored).
                if _args.ignored
                    && !is_excluded(&worktree_path, entry.mode == 0o160000).map_err(|source| {
                        CliError::fatal(format!("failed to evaluate exclude rules: {source}"))
                            .with_stable_code(StableErrorCode::IoReadFailed)
                    })?
                {
                    continue;
                }
                let skip_worktree = entry.flags.skip_worktree;
                let assume_valid = entry.flags.assume_valid;
                // Git never consults the working tree for a skip-worktree entry:
                // `builtin/ls-files.c` skips the -d/-m lstat via
                // `if (ce_skip_worktree(ce)) continue;`, so the entry is never
                // reported deleted/modified and always tags `S` (or `s` under
                // `-v` when `assume_valid` is also set).
                // For `assume_valid` (`CE_VALID`), Git's `ie_match_stat` treats
                // existing files as unmodified without hashing; a missing file
                // on disk is still detected as deleted (`-d`, tagged `r` under
                // `-v`).
                let (is_deleted, is_modified) = if skip_worktree {
                    (false, false)
                } else if needs_worktree_state {
                    let exists = fs::symlink_metadata(&worktree_path).is_ok();
                    let modified = exists
                        && !assume_valid
                        && entry_modified(
                            &worktree_path,
                            &entry.name,
                            &entry.hash.to_string(),
                            entry.mode,
                        )?;
                    (!exists, modified)
                } else {
                    (false, false)
                };

                let emit_cached = _args.cached || (!_args.deleted && !_args.modified);
                let multi_filter = usize::from(emit_cached)
                    + usize::from(_args.deleted)
                    + usize::from(_args.modified)
                    > 1;

                let push_entry = |entries: &mut Vec<FileEntry>, status: &str| {
                    entries.push(FileEntry {
                        path: entry.name.clone(),
                        hash: Some(entry.hash.to_string()),
                        mode: Some(format!("{:06o}", entry.mode)),
                        stage: Some(*stage as u32),
                        status: status.to_string(),
                        skip_worktree,
                        assume_valid,
                        stat: Some(CachedStat::from_entry(entry)),
                    });
                };

                if !multi_filter {
                    if _args.deleted && !is_deleted {
                        continue;
                    }
                    if _args.modified && !is_modified {
                        continue;
                    }

                    // Conflict-stage entries are "unmerged" regardless of worktree state.
                    let status = if *stage > 0 {
                        "unmerged"
                    } else if is_deleted {
                        "deleted"
                    } else if is_modified {
                        "modified"
                    } else {
                        "cached"
                    };
                    push_entry(&mut entries, status);
                } else {
                    // Multi-filter union semantics (Git `show_files`): each
                    // requested filter (`-c`, `-d`, `-m`) emits matching
                    // records independently, so overlapping states (such as a
                    // deleted or modified path under `-d -m` or `-c -m`, or
                    // multiple conflict stages) emit duplicates unless
                    // `--deduplicate` suppresses them.
                    if emit_cached {
                        let status = if *stage > 0 { "unmerged" } else { "cached" };
                        push_entry(&mut entries, status);
                    }
                    if _args.deleted && is_deleted {
                        push_entry(&mut entries, "deleted");
                    }
                    if _args.modified
                        && (is_modified || is_deleted || (*stage > 0 && !skip_worktree))
                    {
                        push_entry(&mut entries, "modified");
                    }
                }
            }
        }
    }

    let dir_matcher = if _args.directory {
        Some(DirCollapseMatcher::new(
            &_args.pathspec,
            &current_dir,
            &workdir,
        )?)
    } else {
        None
    };
    let cwd_relative = current_dir
        .strip_prefix(&workdir)
        .map(Path::to_path_buf)
        .unwrap_or_default();

    if _args.others {
        // Git's `index_name_is_other`: a path that exists in the index — even as
        // an unmerged conflict stage — is never "other". Libra's index exposes
        // entries per stage, so union stages 0..=3.
        let tracked_entries: HashSet<String> = (0u8..=3)
            .flat_map(|stage| index.tracked_entries(stage))
            .map(|entry| entry.name.clone())
            .collect();
        let tracked = TrackedPaths::new(tracked_entries, ignore_case);
        if let Some(matcher) = dir_matcher.as_ref() {
            // LF-03: single-pass directory-folding walk respecting nested-repo
            // boundaries, partially tracked directories, pathspec collapse rules,
            // and `--no-empty-directory`.
            let tracked_dirs = TrackedPaths::new(tracked_dir_prefixes(&tracked), ignore_case);
            let folded = collect_others_directory_entries(
                &workdir,
                &cwd_relative,
                &tracked,
                &tracked_dirs,
                matcher,
                &is_excluded,
                _args.ignored,
                _args.no_empty_directory,
            )
            .map_err(|source| {
                CliError::fatal(format!("failed to list working tree files: {source}"))
                    .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            for display in folded {
                entries.push(FileEntry {
                    path: display,
                    hash: None,
                    mode: None,
                    stage: None,
                    status: "other".to_string(),
                    skip_worktree: false,
                    assume_valid: false,
                    stat: None,
                });
            }
        } else {
            // LF-02 / ADR-LF-02: both `--others` branches (standard-filtered and
            // unfiltered) go through `list_workdir_files_for_ls_files_others` so
            // nested Git/Libra repositories emit `<dir>/` boundary records without
            // recursing inside and directory symlinks are never followed.
            let needs_per_file =
                _args.ignored || custom_excludes.is_some() || per_dir_excludes.is_some();
            let respect_ignore = !needs_per_file && _args.exclude_standard;
            let all_files = util::list_workdir_files_for_ls_files_others(&workdir, respect_ignore)
                .map_err(|source| {
                    CliError::fatal(format!("failed to list working tree files: {source}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;

            for file in all_files {
                let display = file.to_string_lossy().replace('\\', "/");
                let is_dir_entry = display.ends_with('/');
                let lookup_key = display.trim_end_matches('/');
                if tracked.contains(lookup_key) {
                    continue;
                }
                let abs = workdir.join(lookup_key);
                // An untracked file or nested repo boundary is "excluded" per Git
                // source precedence: explicit `-x`/`-X`, then `--exclude-per-directory`,
                // then standard sources under `--exclude-standard`.
                let excluded = is_excluded(&abs, is_dir_entry).map_err(|source| {
                    CliError::fatal(format!("failed to evaluate exclude rules: {source}"))
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                if _args.ignored {
                    // `-i -o`: list ONLY the excluded (ignored) untracked entries.
                    if !excluded {
                        continue;
                    }
                } else if excluded {
                    // Normal `-o`: drop excluded untracked entries.
                    continue;
                }
                entries.push(FileEntry {
                    path: display,
                    hash: None,
                    mode: None,
                    stage: None,
                    status: "other".to_string(),
                    skip_worktree: false,
                    assume_valid: false,
                    stat: None,
                });
            }
        }
    }

    // lore.md 2.2: read-only sparse view — scope the listing to in-view paths.
    // An UNMERGED entry (stage > 0) is ALWAYS shown so the view never hides an
    // unresolved conflict. Applied before pathspec/error-unmatch so an
    // out-of-view pathspec is treated as unmatched.
    if view.is_active() {
        entries.retain(|entry| entry.stage.unwrap_or(0) > 0 || view.contains_str(&entry.path));
    }

    // Git scopes a pathspec-less listing to the current directory (I668-01);
    // explicit pathspecs keep their own cwd-relative resolution and may select
    // entries outside the implicit cwd tree.
    if pathspecs.is_empty() && !cwd_relative.as_os_str().is_empty() {
        entries
            .retain(|entry| Path::new(entry.path.trim_end_matches('/')).starts_with(&cwd_relative));
    }

    entries = filter_entries_by_pathspec(entries, &pathspecs, dir_matcher.as_ref());
    entries.sort_by(|a, b| a.path.cmp(&b.path).then(a.stage.cmp(&b.stage)));
    // LF-05: `--deduplicate` suppresses duplicate path records when only
    // filenames (or non-stage/non-tag views) are shown. Matching Git's
    // `builtin/ls-files.c`, `-t`, `-s`/`--stage`, and `-u`/`--unmerged`
    // disable deduplication so distinct tags and conflict stages remain intact.
    if _args.deduplicate && !_args.tag && !_args.short && !_args.stage && !_args.unmerged {
        entries.dedup_by(|a, b| a.path == b.path);
    }
    // LF-01: keep matched entries so the caller renders them to stdout before
    // returning the exit-1 unmatched-pathspec error, matching `git ls-files`.
    let unmatch_error = if _args.error_unmatch {
        ensure_error_unmatch(&pathspecs, dir_matcher.as_ref(), &entries).err()
    } else {
        None
    };

    Ok(LsFilesResult {
        entries,
        compiled_format,
        unmatch_error,
    })
}

/// Collect the explicit exclude patterns for `-x`/`-X` in Git's precedence order.
/// Later patterns win (gitignore last-match-wins), and Git ranks command-line
/// `--exclude` (`-x`) above `--exclude-from` (`-X`) files, so the `-X` file lines
/// (in file then line order) are collected FIRST and the inline `-x` patterns
/// LAST. Blank and `#`-comment lines in `-X` files are skipped (gitignore file
/// semantics).
fn collect_ls_files_exclude_patterns(args: &LsFilesArgs) -> CliResult<Vec<String>> {
    let mut patterns: Vec<String> = Vec::new();
    for file in &args.exclude_from {
        let contents = fs::read_to_string(file).map_err(|source| {
            CliError::fatal(format!("failed to read exclude file '{file}': {source}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
                .with_hint("check the --exclude-from path")
        })?;
        let contents = util::strip_utf8_bom_str(&contents);
        for line in contents.lines() {
            let trimmed = line.trim_end_matches('\r');
            if trimmed.is_empty() || trimmed.trim_start().starts_with('#') {
                continue;
            }
            patterns.push(trimmed.to_string());
        }
    }
    // Command-line `-x` patterns rank above `-X` files, so they go last (wins).
    patterns.extend(args.exclude.iter().cloned());
    Ok(patterns)
}

fn filter_entries_by_pathspec(
    entries: Vec<FileEntry>,
    pathspecs: &PathspecSet,
    dir_matcher: Option<&DirCollapseMatcher>,
) -> Vec<FileEntry> {
    if pathspecs.is_empty() {
        return entries;
    }

    entries
        .into_iter()
        .filter(|entry| {
            if let Some(matcher) = dir_matcher
                && entry.path.ends_with('/')
            {
                return matcher.matches_dir(entry.path.trim_end_matches('/'));
            }
            pathspecs.matches_path(&entry.path)
        })
        .collect()
}

fn ensure_error_unmatch(
    pathspecs: &PathspecSet,
    dir_matcher: Option<&DirCollapseMatcher>,
    entries: &[FileEntry],
) -> CliResult<()> {
    let unmatched = if let Some(matcher) = dir_matcher {
        let non_dir_paths: Vec<&Path> = entries
            .iter()
            .filter(|entry| !entry.path.ends_with('/'))
            .map(|entry| Path::new(&entry.path))
            .collect();
        let dir_paths: Vec<&str> = entries
            .iter()
            .filter(|entry| entry.path.ends_with('/'))
            .map(|entry| entry.path.trim_end_matches('/'))
            .collect();
        pathspecs
            .unmatched_positive_specs(non_dir_paths)
            .into_iter()
            .find(|raw| !matcher.positive_spec_matches_any_dir(raw, &dir_paths))
    } else {
        pathspecs.unmatched_positive(entries.iter().map(|entry| Path::new(&entry.path)))
    };

    if let Some(unmatched) = unmatched {
        return Err(
            CliError::fatal(format!("pathspec '{unmatched}' did not match any files"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(1)
                .with_hint("check the path and try again.")
                .with_hint("use 'libra ls-files' to inspect visible paths."),
        );
    }

    Ok(())
}

struct TrackedPaths {
    paths: HashSet<String>,
    folded: Option<HashSet<String>>,
}

impl TrackedPaths {
    fn new(paths: HashSet<String>, ignore_case: bool) -> Self {
        let paths: HashSet<String> = paths
            .into_iter()
            .map(|path| crate::utils::index_path::normalize(&path).into_owned())
            .collect();
        let folded = ignore_case.then(|| {
            paths
                .iter()
                .map(|path| crate::utils::path_case::fold_path_key(path))
                .collect()
        });
        Self { paths, folded }
    }

    fn contains(&self, path: &str) -> bool {
        let normalized = crate::utils::index_path::normalize(path);
        self.paths.contains(normalized.as_ref())
            || self.folded.as_ref().is_some_and(|folded| {
                folded.contains(&crate::utils::path_case::fold_path_key(&normalized))
            })
    }

    fn iter(&self) -> impl Iterator<Item = &String> {
        self.paths.iter()
    }
}

fn tracked_dir_prefixes(tracked: &TrackedPaths) -> HashSet<String> {
    let mut dirs = HashSet::new();
    for path in tracked.iter() {
        let mut cursor = path.as_str();
        while let Some((parent, _)) = cursor.rsplit_once('/') {
            if !dirs.insert(parent.to_string()) {
                break;
            }
            cursor = parent;
        }
    }
    dirs
}

enum DirCollapsePattern {
    Prefix {
        literal_prefix: String,
        body: String,
        icase: bool,
    },
    Regex {
        literal_prefix: String,
        regex: Regex,
    },
}

impl DirCollapsePattern {
    fn matches_dir(&self, rel_dir: &str) -> bool {
        match self {
            Self::Prefix {
                literal_prefix,
                body,
                icase,
            } => {
                if literal_prefix.is_empty() {
                    return dir_prefix_matches(body, rel_dir, *icase);
                }
                if body.is_empty() {
                    return dir_prefix_matches(literal_prefix, rel_dir, false);
                }
                rel_dir
                    .strip_prefix(literal_prefix.as_str())
                    .and_then(|rest| rest.strip_prefix('/'))
                    .is_some_and(|rest| dir_prefix_matches(body, rest, *icase))
            }
            Self::Regex {
                literal_prefix,
                regex,
            } => {
                let target = if literal_prefix.is_empty() {
                    rel_dir
                } else {
                    let Some(rest) = rel_dir
                        .strip_prefix(literal_prefix.as_str())
                        .and_then(|rest| rest.strip_prefix('/'))
                    else {
                        return false;
                    };
                    rest
                };
                let candidate = format!("{target}/");
                regex.is_match(&candidate)
            }
        }
    }
}

fn dir_prefix_matches(pattern: &str, rel_dir: &str, icase: bool) -> bool {
    if pattern.is_empty() {
        return true;
    }
    if icase {
        let p = pattern.to_lowercase();
        let d = rel_dir.to_lowercase();
        d == p
            || d.strip_prefix(p.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    } else {
        rel_dir == pattern
            || rel_dir
                .strip_prefix(pattern)
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

struct DirCollapseSpec {
    raw: String,
    exclude: bool,
    matcher: DirCollapsePattern,
}

struct DirCollapseMatcher {
    specs: Vec<DirCollapseSpec>,
    has_positive: bool,
}

impl DirCollapseMatcher {
    fn new(raw_specs: &[String], current_dir: &Path, workdir: &Path) -> CliResult<Self> {
        let mut specs = Vec::with_capacity(raw_specs.len());
        let force_literal = literal_pathspecs();
        for raw in raw_specs {
            let (top, exclude, icase, literal, glob, body) = if force_literal {
                (false, false, false, true, false, raw.as_str())
            } else {
                parse_dir_pathspec_magic(raw)
            };
            let trailing_slash = body.ends_with('/');
            let (literal_prefix, body_suffix) =
                resolve_literal_cwd_parts(raw, body, top, current_dir, workdir)
                    .map_err(pathspec_error_to_cli)?;
            let has_wild = body_suffix.contains(['*', '?', '[']);
            let matcher = if literal || !has_wild {
                DirCollapsePattern::Prefix {
                    literal_prefix,
                    body: body_suffix,
                    icase,
                }
            } else {
                let regex_pat = if trailing_slash && !body_suffix.is_empty() {
                    format!("{body_suffix}/")
                } else {
                    body_suffix
                };
                let regex_src = dir_wildcard_to_regex(&regex_pat, glob);
                let regex = RegexBuilder::new(&regex_src)
                    .case_insensitive(icase)
                    .build()
                    .map_err(|err| {
                        CliError::fatal(format!("invalid pathspec '{raw}': {err}"))
                            .with_stable_code(StableErrorCode::CliInvalidArguments)
                    })?;
                DirCollapsePattern::Regex {
                    literal_prefix,
                    regex,
                }
            };
            specs.push(DirCollapseSpec {
                raw: raw.clone(),
                exclude,
                matcher,
            });
        }
        let has_positive = specs.iter().any(|spec| !spec.exclude);
        Ok(Self {
            specs,
            has_positive,
        })
    }

    fn is_empty(&self) -> bool {
        self.specs.is_empty()
    }

    fn matches_dir(&self, rel_dir: &str) -> bool {
        if self.specs.is_empty() {
            return true;
        }
        let positive = if self.has_positive {
            self.specs
                .iter()
                .any(|spec| !spec.exclude && spec.matcher.matches_dir(rel_dir))
        } else {
            true
        };
        positive
            && !self
                .specs
                .iter()
                .any(|spec| spec.exclude && spec.matcher.matches_dir(rel_dir))
    }

    fn positive_spec_matches_any_dir(&self, raw: &str, dirs: &[&str]) -> bool {
        self.specs
            .iter()
            .filter(|spec| !spec.exclude && spec.raw == raw)
            .any(|spec| dirs.iter().any(|dir| spec.matcher.matches_dir(dir)))
    }
}

fn parse_dir_pathspec_magic(raw: &str) -> (bool, bool, bool, bool, bool, &str) {
    let Some(rest) = raw.strip_prefix(':') else {
        return (false, false, false, false, false, raw);
    };
    if let Some(after_top) = rest.strip_prefix('/') {
        return (true, false, false, false, false, after_top);
    }
    if let Some(after_exclude) = rest.strip_prefix('!').or_else(|| rest.strip_prefix('^')) {
        return (false, true, false, false, false, after_exclude);
    }
    let Some(long) = rest.strip_prefix('(') else {
        return (false, false, false, false, false, raw);
    };
    let Some(close) = long.find(')') else {
        return (false, false, false, false, false, raw);
    };
    let (mut top, mut exclude, mut icase, mut literal, mut glob) =
        (false, false, false, false, false);
    for word in long[..close].split(',').filter(|w| !w.is_empty()) {
        match word {
            "top" => top = true,
            "exclude" => exclude = true,
            "icase" => icase = true,
            "literal" => literal = true,
            "glob" => glob = true,
            _ => {}
        }
    }
    (top, exclude, icase, literal, glob, &long[close + 1..])
}

fn dir_wildcard_to_regex(pattern: &str, glob: bool) -> String {
    let mut out = String::from("^");
    let chars: Vec<char> = pattern.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if glob {
                    if chars.get(i + 1) == Some(&'*') {
                        out.push_str(".*");
                        i += 2;
                    } else {
                        out.push_str("[^/]*");
                        i += 1;
                    }
                } else {
                    out.push_str(".*");
                    i += 1;
                }
            }
            '?' => {
                out.push_str(if glob { "[^/]" } else { "." });
                i += 1;
            }
            '[' => {
                if let Some(rel_close) = chars[i + 1..].iter().position(|ch| *ch == ']') {
                    let close = i + 1 + rel_close;
                    out.push('[');
                    for (idx, ch) in chars[i + 1..close].iter().enumerate() {
                        if idx == 0 && matches!(*ch, '!' | '^') {
                            out.push('^');
                        } else if *ch == '\\' {
                            out.push_str("\\\\");
                        } else {
                            out.push(*ch);
                        }
                    }
                    out.push(']');
                    i = close + 1;
                } else {
                    out.push_str(&regex::escape("["));
                    i += 1;
                }
            }
            ch => {
                out.push_str(&regex::escape(&ch.to_string()));
                i += 1;
            }
        }
    }
    out.push('$');
    out
}

fn dir_has_any_entry(dir: &util::PinnedWorkdir, dir_path: &Path) -> io::Result<bool> {
    for entry in dir.entries()? {
        if entry.name == ".libra" || entry.name == ".git" {
            continue;
        }
        match entry.kind {
            util::PinnedEntryKind::Symlink | util::PinnedEntryKind::File => return Ok(true),
            util::PinnedEntryKind::Dir => {
                let path = dir_path.join(&entry.name);
                let Some(child) = dir.open_child_dir(&entry)? else {
                    continue;
                };
                if child.is_nested_repository(&path) || dir_has_any_entry(&child, &path)? {
                    return Ok(true);
                }
            }
            util::PinnedEntryKind::Other => {}
        }
    }
    Ok(false)
}

fn dir_has_visible_untracked<F>(
    dir: &util::PinnedWorkdir,
    dir_path: &Path,
    rel_prefix: &str,
    tracked: &TrackedPaths,
    is_excluded: &F,
) -> io::Result<bool>
where
    F: Fn(&Path, bool) -> io::Result<bool>,
{
    for entry in dir.entries()? {
        if entry.name == ".libra" || entry.name == ".git" {
            continue;
        }
        let name = entry.name.to_string_lossy().replace('\\', "/");
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };
        let entry_path = dir_path.join(&entry.name);
        match entry.kind {
            util::PinnedEntryKind::Symlink | util::PinnedEntryKind::File => {
                if !tracked.contains(&rel) && !is_excluded(&entry_path, false)? {
                    return Ok(true);
                }
            }
            util::PinnedEntryKind::Dir => {
                if is_excluded(&entry_path, true)? {
                    continue;
                }
                let Some(child) = dir.open_child_dir(&entry)? else {
                    continue;
                };
                if child.is_nested_repository(&entry_path) {
                    if !tracked.contains(&rel) {
                        return Ok(true);
                    }
                } else if dir_has_visible_untracked(
                    &child,
                    &entry_path,
                    &rel,
                    tracked,
                    is_excluded,
                )? {
                    return Ok(true);
                }
            }
            util::PinnedEntryKind::Other => {}
        }
    }
    Ok(false)
}

fn scan_dir_ignored_state<F>(
    dir: &util::PinnedWorkdir,
    dir_path: &Path,
    rel_prefix: &str,
    tracked: &TrackedPaths,
    is_excluded: &F,
) -> io::Result<(bool, bool)>
where
    F: Fn(&Path, bool) -> io::Result<bool>,
{
    let mut has_ignored = false;
    let mut has_unignored = false;
    for entry in dir.entries()? {
        if entry.name == ".libra" || entry.name == ".git" {
            continue;
        }
        let name = entry.name.to_string_lossy().replace('\\', "/");
        let rel = if rel_prefix.is_empty() {
            name
        } else {
            format!("{rel_prefix}/{name}")
        };
        let entry_path = dir_path.join(&entry.name);
        match entry.kind {
            util::PinnedEntryKind::Symlink | util::PinnedEntryKind::File => {
                if tracked.contains(&rel) {
                    continue;
                }
                if is_excluded(&entry_path, false)? {
                    has_ignored = true;
                } else {
                    has_unignored = true;
                }
            }
            util::PinnedEntryKind::Dir => {
                if is_excluded(&entry_path, true)? {
                    has_ignored = true;
                    continue;
                }
                let Some(child) = dir.open_child_dir(&entry)? else {
                    continue;
                };
                if child.is_nested_repository(&entry_path) {
                    if !tracked.contains(&rel) {
                        has_unignored = true;
                    }
                } else {
                    let (sub_ign, sub_unign) =
                        scan_dir_ignored_state(&child, &entry_path, &rel, tracked, is_excluded)?;
                    has_ignored |= sub_ign;
                    has_unignored |= sub_unign;
                }
            }
            util::PinnedEntryKind::Other => {}
        }
        if has_ignored && has_unignored {
            break;
        }
    }
    Ok((has_ignored, has_unignored))
}

#[allow(clippy::too_many_arguments)]
fn collect_others_directory_entries<F>(
    workdir: &Path,
    cwd_relative: &Path,
    tracked: &TrackedPaths,
    tracked_dirs: &TrackedPaths,
    dir_matcher: &DirCollapseMatcher,
    is_excluded: &F,
    ignored_mode: bool,
    no_empty_directory: bool,
) -> io::Result<Vec<String>>
where
    F: Fn(&Path, bool) -> io::Result<bool>,
{
    let mut out = Vec::new();
    let root_dir = util::PinnedWorkdir::open_root(workdir)?;

    #[allow(clippy::too_many_arguments)]
    fn visit<F>(
        dir: &util::PinnedWorkdir,
        dir_path: &Path,
        rel_prefix: &str,
        cwd_relative: &Path,
        tracked: &TrackedPaths,
        tracked_dirs: &TrackedPaths,
        dir_matcher: &DirCollapseMatcher,
        is_excluded: &F,
        ignored_mode: bool,
        no_empty_directory: bool,
        out: &mut Vec<String>,
    ) -> io::Result<()>
    where
        F: Fn(&Path, bool) -> io::Result<bool>,
    {
        for entry in dir.entries()? {
            if entry.name == ".libra" || entry.name == ".git" {
                continue;
            }
            let name = entry.name.to_string_lossy().replace('\\', "/");
            let rel = if rel_prefix.is_empty() {
                name
            } else {
                format!("{rel_prefix}/{name}")
            };
            let entry_path = dir_path.join(&entry.name);
            match entry.kind {
                util::PinnedEntryKind::Symlink | util::PinnedEntryKind::File => {
                    if tracked.contains(&rel) {
                        continue;
                    }
                    let excluded = is_excluded(&entry_path, false)?;
                    if ignored_mode {
                        if !excluded {
                            continue;
                        }
                    } else if excluded {
                        continue;
                    }
                    out.push(rel);
                }
                util::PinnedEntryKind::Dir => {
                    let rel_slash = format!("{rel}/");
                    let Some(child) = dir.open_child_dir(&entry)? else {
                        continue;
                    };
                    if child.is_nested_repository(&entry_path) {
                        if tracked.contains(&rel) {
                            continue;
                        }
                        let excluded = is_excluded(&entry_path, true)?;
                        if ignored_mode {
                            if !excluded {
                                continue;
                            }
                        } else if excluded {
                            continue;
                        }
                        out.push(rel_slash);
                        continue;
                    }

                    // When running pathspec-less inside a subdirectory, do not fold
                    // an ancestor directory above cwd; descend to cwd first.
                    let is_strict_cwd_ancestor = dir_matcher.is_empty()
                        && !cwd_relative.as_os_str().is_empty()
                        && cwd_relative.starts_with(Path::new(&rel))
                        && cwd_relative != Path::new(&rel);
                    if is_strict_cwd_ancestor
                        || tracked.contains(&rel)
                        || tracked_dirs.contains(&rel)
                    {
                        visit(
                            &child,
                            &entry_path,
                            &rel,
                            cwd_relative,
                            tracked,
                            tracked_dirs,
                            dir_matcher,
                            is_excluded,
                            ignored_mode,
                            no_empty_directory,
                            out,
                        )?;
                        continue;
                    }

                    let dir_excluded = is_excluded(&entry_path, true)?;
                    let can_collapse = dir_matcher.matches_dir(&rel);

                    if !ignored_mode {
                        if dir_excluded {
                            continue;
                        }
                        if can_collapse {
                            if !no_empty_directory
                                || dir_has_visible_untracked(
                                    &child,
                                    &entry_path,
                                    &rel,
                                    tracked,
                                    is_excluded,
                                )?
                            {
                                out.push(rel_slash);
                            }
                        } else {
                            visit(
                                &child,
                                &entry_path,
                                &rel,
                                cwd_relative,
                                tracked,
                                tracked_dirs,
                                dir_matcher,
                                is_excluded,
                                ignored_mode,
                                no_empty_directory,
                                out,
                            )?;
                        }
                    } else if dir_excluded {
                        if can_collapse {
                            if !no_empty_directory || dir_has_any_entry(&child, &entry_path)? {
                                out.push(rel_slash);
                            }
                        } else {
                            visit(
                                &child,
                                &entry_path,
                                &rel,
                                cwd_relative,
                                tracked,
                                tracked_dirs,
                                dir_matcher,
                                is_excluded,
                                ignored_mode,
                                no_empty_directory,
                                out,
                            )?;
                        }
                    } else if can_collapse {
                        let (has_ignored, has_unignored) = scan_dir_ignored_state(
                            &child,
                            &entry_path,
                            &rel,
                            tracked,
                            is_excluded,
                        )?;
                        if has_ignored && !has_unignored {
                            out.push(rel_slash);
                        } else if has_ignored {
                            visit(
                                &child,
                                &entry_path,
                                &rel,
                                cwd_relative,
                                tracked,
                                tracked_dirs,
                                dir_matcher,
                                is_excluded,
                                ignored_mode,
                                no_empty_directory,
                                out,
                            )?;
                        }
                    } else {
                        visit(
                            &child,
                            &entry_path,
                            &rel,
                            cwd_relative,
                            tracked,
                            tracked_dirs,
                            dir_matcher,
                            is_excluded,
                            ignored_mode,
                            no_empty_directory,
                            out,
                        )?;
                    }
                }
                util::PinnedEntryKind::Other => {}
            }
        }
        Ok(())
    }

    visit(
        &root_dir,
        workdir,
        "",
        cwd_relative,
        tracked,
        tracked_dirs,
        dir_matcher,
        is_excluded,
        ignored_mode,
        no_empty_directory,
        &mut out,
    )?;
    Ok(out)
}

fn pathspec_error_to_cli(error: PathspecError) -> CliError {
    match error {
        PathspecError::OutsideRepository { .. } => CliError::fatal(error.to_string())
            .with_stable_code(StableErrorCode::CliInvalidTarget)
            .with_hint("all pathspecs must stay within the repository working tree"),
        PathspecError::UnsupportedMagic { .. } | PathspecError::InvalidPattern { .. } => {
            CliError::fatal(error.to_string())
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("use supported magic: top, exclude, icase, literal, glob")
        }
    }
}

fn entry_modified(
    worktree_path: &Path,
    display_path: &str,
    indexed_hash: &str,
    indexed_mode: u32,
) -> CliResult<bool> {
    if indexed_mode == 0o160000 {
        let metadata = fs::symlink_metadata(worktree_path).map_err(|source| {
            CliError::fatal(format!(
                "failed to inspect gitlink working tree path '{display_path}': {source}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        return Ok(!metadata.is_dir() || metadata.file_type().is_symlink());
    }

    let data = match read_worktree_blob_bytes(worktree_path) {
        Ok(data) => data,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(source) => {
            return Err(CliError::fatal(format!(
                "failed to read working tree file '{display_path}': {source}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    let blob = Blob::from_content_bytes(data);
    Ok(blob.id.to_string() != indexed_hash)
}

/// Map an entry's `status` to its `git ls-files -t` tag letter.
fn status_tag(status: &str) -> char {
    match status {
        "deleted" => 'R',
        "modified" => 'C',
        "other" => '?',
        "unmerged" => 'M',
        // "cached" and anything else default to H (in the index).
        _ => 'H',
    }
}

/// Project a repo-root path for text output: cwd-relative by default,
/// repo-root-relative with `--full-name`, and a `../`-prefixed path for an
/// explicitly selected entry outside the cwd (never silently falling back to the
/// root form).
fn display_path(path: &str, cwd_relative: &Path, full_name: bool) -> String {
    if full_name || cwd_relative.as_os_str().is_empty() {
        return path.to_string();
    }
    let has_trailing_slash = path.ends_with('/');
    let trimmed = path.trim_end_matches('/');
    let cwd_parts: Vec<&str> = cwd_relative
        .components()
        .filter_map(|c| match c {
            std::path::Component::Normal(s) => s.to_str(),
            _ => None,
        })
        .collect();
    let path_parts: Vec<&str> = if trimmed.is_empty() {
        Vec::new()
    } else {
        trimmed.split('/').filter(|s| !s.is_empty()).collect()
    };
    let shared = cwd_parts
        .iter()
        .zip(path_parts.iter())
        .take_while(|(a, b)| a == b)
        .count();
    let up = cwd_parts.len().saturating_sub(shared);
    let rest = &path_parts[shared..];
    let mut rendered = String::new();
    for _ in 0..up {
        rendered.push_str("../");
    }
    rendered.push_str(&rest.join("/"));
    if has_trailing_slash {
        if rendered.is_empty() {
            "./".to_string()
        } else if rendered.ends_with('/') {
            rendered
        } else {
            rendered.push('/');
            rendered
        }
    } else if rendered.is_empty() {
        ".".to_string()
    } else {
        rendered
    }
}

fn render_output(
    entries: &[FileEntry],
    compiled_format: Option<&CompiledFormat>,
    args: &LsFilesArgs,
    output: &OutputConfig,
) -> CliResult<()> {
    if args.nul_terminate && output.is_json() {
        return Err(
            CliError::fatal("ls-files -z cannot be combined with --json or --machine")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
                .with_hint("choose either NUL-delimited text output or JSON/machine output"),
        );
    }
    if args.format.is_some() && output.is_json() {
        return Err(CliError::fatal(
            "ls-files --format cannot be combined with --json or --machine",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments)
        .with_exit_code(129)
        .with_hint("choose either custom --format text output or JSON/machine output"));
    }
    if output.is_json() {
        return emit_json_data("ls-files", &entries.to_vec(), output);
    }
    if output.quiet {
        return Ok(());
    }

    // `--eol` inserts a line-ending-info column (`i/<eol> w/<eol> attr/<attr>\t`)
    // immediately before the path. It composes with `-t`/`-s`/`--stage` exactly
    // like Git: the column sits after any tag/stage prefix and before the path.
    let workdir = util::working_dir();
    let cwd_relative = util::cur_dir()
        .strip_prefix(&workdir)
        .map(Path::to_path_buf)
        .unwrap_or_default();

    let need_worktree_eol =
        args.eol || compiled_format.is_some_and(CompiledFormat::needs_eol_worktree);
    let need_attr_eol = args.eol || compiled_format.is_some_and(CompiledFormat::needs_eol_attr);
    let pinned_root = if need_worktree_eol || need_attr_eol {
        beneath::open_root(&workdir).ok()
    } else {
        None
    };
    let eol_ctx = EolContext {
        attr_resolver: if need_attr_eol {
            Some(attributes::WorktreeAttributeResolver::with_worktree_root(
                &workdir,
                pinned_root.as_ref().and_then(|root| root.try_clone().ok()),
            ))
        } else {
            None
        },
        worktree_root: if need_worktree_eol { pinned_root } else { None },
    };

    let need_object_size = compiled_format.is_some_and(CompiledFormat::needs_object_size);
    let obj_storage = if need_object_size {
        util::try_objects_storage().ok()
    } else {
        None
    };

    let mut stdout = std::io::stdout().lock();
    let mut format_buf = Vec::new();
    for entry in entries {
        let display = display_path(&entry.path, &cwd_relative, args.full_name);
        if let Some(compiled) = compiled_format {
            format_buf.clear();
            compiled.render_entry(
                entry,
                &display,
                args.abbrev,
                &eol_ctx,
                obj_storage.as_ref(),
                &mut format_buf,
            );
            stdout
                .write_all(&format_buf)
                .map_err(|source| stdout_write_error("write ls-files output", source))?;
        } else {
            let eol_col = if args.eol {
                eol_column(entry, &eol_ctx)
            } else {
                String::new()
            };
            let mut record = if args.short || args.stage || args.unmerged {
                let hash = entry
                    .hash
                    .as_deref()
                    .unwrap_or("0000000000000000000000000000000000000000");
                // `--abbrev[=N]` truncates the object name to N hex digits.
                let hash = match args.abbrev {
                    Some(n) => hash.get(..n.min(hash.len())).unwrap_or(hash),
                    None => hash,
                };
                format!(
                    "{} {} {}\t{}{}",
                    entry.mode.as_deref().unwrap_or("000000"),
                    hash,
                    entry.stage.unwrap_or(0),
                    eol_col,
                    display
                )
            } else {
                format!("{}{}", eol_col, display)
            };
            // `-t`/`-v` prefix a status tag (matching `git ls-files -t`/`-v`).
            // Unmerged wins over skip-worktree, which wins over the worktree-state
            // tags (git's `ce_stage ? M : ce_skip_worktree ? S : H/C/R/...`).
            // Under `-v`, entries carrying `CE_VALID` (`assume_valid`) render in
            // lowercase (`h`/`s`/`m`/`r`/`c`/`k`), while `-t` alone stays uppercase.
            if args.tag || args.show_valid {
                let mut tag = if entry.stage.unwrap_or(0) > 0 {
                    'M'
                } else if entry.skip_worktree {
                    'S'
                } else {
                    status_tag(&entry.status)
                };
                if args.show_valid && entry.assume_valid {
                    tag = tag.to_ascii_lowercase();
                }
                record = format!("{} {}", tag, record);
            }

            stdout
                .write_all(record.as_bytes())
                .map_err(|source| stdout_write_error("write ls-files output", source))?;
        }
        // `--debug` appends Git's cached-stat block after the record.
        if args.debug
            && let Some(stat) = entry.stat.as_ref()
        {
            stdout
                .write_all(b"\n")
                .and_then(|()| stdout.write_all(stat.render().as_bytes()))
                .map_err(|source| stdout_write_error("write ls-files --debug output", source))?;
        }
        stdout
            .write_all(if args.nul_terminate { b"\0" } else { b"\n" })
            .map_err(|source| stdout_write_error("write ls-files output", source))?;
    }
    stdout
        .flush()
        .map_err(|source| stdout_write_error("flush ls-files output", source))?;

    Ok(())
}

/// Bounded read limit for worktree EOL classification (64 MiB) so an
/// adversarial file cannot trigger unbounded I/O.
const MAX_EOL_WORKTREE_READ_BYTES: u64 = 64 * 1024 * 1024;

struct EolContext {
    worktree_root: Option<fs::File>,
    attr_resolver: Option<attributes::WorktreeAttributeResolver>,
}

#[derive(Default)]
struct EntryEolCache {
    index: Option<&'static str>,
    worktree: Option<&'static str>,
    attr: Option<String>,
}

impl EntryEolCache {
    fn index(&mut self, entry: &FileEntry) -> &'static str {
        self.index.get_or_insert_with(|| classify_index_eol(entry))
    }

    fn worktree(&mut self, entry: &FileEntry, ctx: &EolContext) -> &'static str {
        self.worktree
            .get_or_insert_with(|| classify_worktree_eol(entry, ctx.worktree_root.as_ref()))
    }

    fn attr(&mut self, entry: &FileEntry, ctx: &EolContext) -> &str {
        self.attr
            .get_or_insert_with(|| resolve_entry_eol_attr(entry, ctx.attr_resolver.as_ref()))
            .as_str()
    }
}

struct EolStats {
    nul: u64,
    cr: u64,
    crlf: u64,
    lf: u64,
    printable: u64,
    nonprintable: u64,
    prev_cr: bool,
}

impl EolStats {
    fn new() -> Self {
        Self {
            nul: 0,
            cr: 0,
            crlf: 0,
            lf: 0,
            printable: 0,
            nonprintable: 0,
            prev_cr: false,
        }
    }

    /// Feed a chunk; returns `true` when the stream is already guaranteed
    /// binary (`-text`) due to NUL or a confirmed lone CR.
    fn feed(&mut self, data: &[u8]) -> bool {
        for &c in data {
            if self.prev_cr {
                if c == b'\n' {
                    self.crlf += 1;
                } else {
                    return true;
                }
                self.prev_cr = false;
            }
            match c {
                b'\r' => {
                    self.cr += 1;
                    self.prev_cr = true;
                }
                b'\n' => self.lf += 1,
                127 => self.nonprintable += 1, // DEL
                0 => {
                    self.nul += 1;
                    self.nonprintable += 1;
                    return true;
                }
                // BS, TAB, ESC, FF are treated as printable text controls.
                8 | 9 | 27 | 12 => self.printable += 1,
                c if c < 32 => self.nonprintable += 1,
                _ => self.printable += 1,
            }
        }
        false
    }

    fn finish(self) -> &'static str {
        let lonecr = self.cr - self.crlf;
        let lonelf = self.lf - self.crlf;
        if self.nul > 0 || lonecr > 0 || (self.printable >> 7) < self.nonprintable {
            return "-text";
        }
        match (self.crlf > 0, lonelf > 0) {
            (true, true) => "mixed",
            (true, false) => "crlf",
            (false, true) => "lf",
            (false, false) => "none",
        }
    }
}

/// Classify the end-of-line style of a byte buffer, matching Git's `i/`/`w/`
/// eol labels (Git's `convert.c` text stats). A buffer is BINARY (`-text`) when
/// it has a NUL, a lone CR (CR not part of CRLF), or too many non-printable
/// bytes (`printable >> 7 < nonprintable`, Git's heuristic). Otherwise it is
/// `mixed` (both CRLF and lone LF), `crlf`, `lf`, or `none`.
fn classify_eol(data: &[u8]) -> &'static str {
    let mut stats = EolStats::new();
    if stats.feed(data) {
        return "-text";
    }
    stats.finish()
}

/// Stream-classify a reader with O(1) memory up to `max_bytes`.
///
/// If a NUL or confirmed lone CR is seen within `max_bytes`, the file is
/// provably `-text` regardless of any trailing bytes. Otherwise, if `max_bytes`
/// is reached and a 1-byte probe shows unread trailing data remains, return
/// `""` (unknown) rather than fabricating an EOL label from a truncated prefix.
fn classify_eol_reader_capped(
    mut reader: impl io::Read,
    max_bytes: u64,
) -> io::Result<&'static str> {
    let mut stats = EolStats::new();
    let mut buf = [0u8; 8 * 1024];
    let mut total_read: u64 = 0;

    while total_read < max_bytes {
        let to_read = usize::try_from(max_bytes - total_read)
            .unwrap_or(buf.len())
            .min(buf.len());
        let n = match reader.read(&mut buf[..to_read]) {
            Ok(0) => return Ok(stats.finish()),
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        total_read += n as u64;
        if stats.feed(&buf[..n]) {
            return Ok("-text");
        }
    }

    // Reached `max_bytes` without confirming `-text` or EOF: probe 1 more byte
    // so an exact-size file classifies normally while a truncated stream returns
    // an explicit unknown `""`.
    let mut probe = [0u8; 1];
    loop {
        match reader.read(&mut probe) {
            Ok(0) => return Ok(stats.finish()),
            Ok(_) => return Ok(""),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn classify_index_eol(entry: &FileEntry) -> &'static str {
    // Only regular file index blobs (`100644` / `100755`) carry EOL info;
    // symlinks (`120000`), gitlinks (`160000`), and untracked rows emit empty.
    if !matches!(entry.mode.as_deref(), Some("100644" | "100755")) {
        return "";
    }
    match entry
        .hash
        .as_deref()
        .and_then(|h| crate::internal::object_format::parse_repo_oid(h).ok())
    {
        Some(hash) => match load_object::<Blob>(&hash) {
            Ok(blob) => classify_eol(&blob.data),
            Err(_) => "",
        },
        None => "",
    }
}

fn classify_worktree_eol(entry: &FileEntry, root: Option<&fs::File>) -> &'static str {
    if entry.path.ends_with('/') || matches!(entry.mode.as_deref(), Some("120000" | "160000")) {
        return "";
    }
    let Some(root) = root else {
        return "";
    };
    // Descriptor-pinned, no-follow, non-blocking regular-file open prevents
    // symlink escapes and FIFO hangs; missing/unreadable/non-regular entries
    // map to empty `w/`, matching Git's `ls-files --eol` and `%(eolinfo:worktree)`.
    let Ok(file) = beneath::open_file_beneath_blocking(root, Path::new(&entry.path)) else {
        return "";
    };
    classify_eol_reader_capped(file, MAX_EOL_WORKTREE_READ_BYTES).unwrap_or("")
}

fn resolve_entry_eol_attr(
    entry: &FileEntry,
    resolver: Option<&attributes::WorktreeAttributeResolver>,
) -> String {
    if entry.path.ends_with('/') {
        return String::new();
    }
    resolver
        .map(|r| r.eol_attr_for_path(Path::new(&entry.path)))
        .unwrap_or_default()
}

/// Build the `git ls-files --eol` column (`i/<eol> w/<eol> attr/<attr>\t`) for
/// one entry: the index-blob eol (loaded by object id), the worktree-file eol
/// (safely read beneath the pinned worktree root), and the effective
/// `text`/`crlf`/`eol` attribute summary.
/// The format (`i/%-5s w/%-5s attr/%-17s\t`) is byte-compatible with Git, and
/// the caller inserts it immediately before the path (composing with `-t`/`-s`).
fn eol_column(entry: &FileEntry, ctx: &EolContext) -> String {
    let mut cache = EntryEolCache::default();
    let i_eol = cache.index(entry);
    let w_eol = cache.worktree(entry, ctx);
    let attr = cache.attr(entry, ctx);
    format!("i/{i_eol:<5} w/{w_eol:<5} attr/{attr:<17}\t")
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::{TrackedPaths, classify_eol_reader_capped};

    #[test]
    fn tracked_paths_lookup_honors_ignore_case() {
        let tracked = TrackedPaths::new(
            std::collections::HashSet::from(["readme.md".to_string()]),
            true,
        );
        assert!(tracked.contains("README.MD"));
        let sensitive = TrackedPaths::new(
            std::collections::HashSet::from(["readme.md".to_string()]),
            false,
        );
        assert!(!sensitive.contains("README.MD"));
        assert!(sensitive.contains("readme.md"));
    }

    #[test]
    fn classify_eol_reader_capped_detects_truncation_instead_of_misclassifying() {
        // First 16 bytes are pure LF, but byte 20 is NUL (binary).
        let nul_past_cap = b"line1\nline2\nabc\nxxxx\0tail\n";
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(nul_past_cap), 16).expect("read"),
            "",
            "truncated stream with NUL past cap must return unknown, not lf"
        );

        // First 16 bytes are pure LF, but bytes 20..22 are CRLF (mixed).
        let crlf_past_cap = b"line1\nline2\nabc\nxxxx\r\ntail\n";
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(crlf_past_cap), 16).expect("read"),
            "",
            "truncated stream with CRLF past cap must return unknown, not lf"
        );

        // Trailing CR right on cap boundary followed by LF past cap must return
        // unknown rather than falsely claiming `-text`.
        let split_crlf = b"0123456789abcde\r\nmore\n";
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(split_crlf), 16).expect("read"),
            "",
            "CRLF split across cap boundary must return unknown"
        );

        // Exact-size file equal to cap reaches EOF cleanly and classifies accurately.
        let exact_cap = b"line1\nline2\nabc\n";
        assert_eq!(exact_cap.len(), 16);
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(exact_cap), 16).expect("read"),
            "lf"
        );

        // Files within cap classify all standard categories accurately.
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(b"a\nb\n"), 16).expect("read"),
            "lf"
        );
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(b"a\r\nb\r\n"), 16).expect("read"),
            "crlf"
        );
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(b"a\nb\r\n"), 16).expect("read"),
            "mixed"
        );
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(b"plain"), 16).expect("read"),
            "none"
        );
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(nul_past_cap), 64).expect("read"),
            "-text"
        );

        // Confirmed NUL before cap is provably `-text` even if the stream continues.
        let nul_before_cap = b"abc\0defghijklmnopqrstuvwxyz";
        assert_eq!(
            classify_eol_reader_capped(Cursor::new(nul_before_cap), 16).expect("read"),
            "-text"
        );
    }
}
