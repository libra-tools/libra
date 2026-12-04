//! Command-line surface for creating archives from committed tree snapshots.

pub(crate) mod argv;
mod config;

use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::{OsStr, OsString},
    fs::{File, OpenOptions},
    io::{self, BufWriter, Cursor, Read, Seek, Write},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};

use bzip2::write::BzEncoder;
use clap::Parser;
use flate2::{Compression, write::GzEncoder};
use git_internal::{
    hash::ObjectHash,
    internal::object::{
        commit::Commit,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};

use self::{
    argv::{ArchiveArgvProjection, ArchiveOrderedEvent, os_str_bytes, os_string_from_bytes},
    config::{ensure_remote_target_reachable, list_archive_formats},
};
use crate::{
    command::load_object,
    internal::log::date_parser::parse_date,
    utils::{
        beneath,
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        pathspec::PathspecSet,
        tree_attributes::{self, ExportIgnoreMatcher, TreeAttributeSource},
        util::{self, CommitBaseError},
    },
};

pub const ARCHIVE_EXAMPLES: &str = "\
EXAMPLES:
    libra archive -o project.tar HEAD
    libra archive --format=tar.gz --prefix=project-v1/ -o project-v1.tar.gz v1.0
    libra archive --format=zip -o feature.zip feature-branch
    libra archive -v -o project.tar HEAD   List archived paths on stderr
    libra archive --add-file=NOTES.txt -o release.tar HEAD   Include an untracked file
    libra archive --add-virtual-file=hello:world -o virtual.tar HEAD   Include an inline file
    libra archive --format=zip -0 -o stored.zip HEAD   Store uncompressed ZIP entries
    libra archive --mtime='2026-01-01T00:00:00+0000' -o stamped.tar HEAD   Set entry mtime
    libra archive --remote=. -o local.zip HEAD   Archive via current repository remote
    libra archive --list";

/// Standard tar 20-block record size (10,240 bytes, matching Git `archive-tar.c`).
const TAR_RECORD_SIZE: usize = 10_240;

/// Maximum tree recursion depth to guard against corrupt cyclic trees.
const MAX_TREE_DEPTH: usize = 4096;

/// Maximum total entries emitted into a single archive.
const MAX_ARCHIVE_ENTRIES: usize = 1_000_000;

/// Maximum single `--add-file` byte size (256 MiB) to bound memory use.
const MAX_ADD_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Maximum combined byte size across all `--add-file` and `--add-virtual-file`
/// entries in a single `archive` invocation (256 MiB).
const MAX_TOTAL_EXTRA_ARCHIVE_BYTES: u64 = MAX_ADD_FILE_BYTES;

/// Maximum single tracked blob size materialized while writing an archive (256 MiB).
const MAX_ARCHIVE_BLOB_BYTES: u64 = MAX_ADD_FILE_BYTES;

/// Maximum combined uncompressed entry payload across a single archive (1 GiB).
const MAX_TOTAL_ARCHIVE_BYTES: u64 = 1024 * 1024 * 1024;

/// Maximum single worktree or tree attributes file size (16 MiB).
const MAX_ATTRIBUTES_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Maximum combined byte size across all tree attributes files (64 MiB).
const MAX_TOTAL_ATTRIBUTES_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum buffered ZIP size when writing to non-seekable stdout (256 MiB).
const MAX_STDOUT_ZIP_BYTES: usize = 256 * 1024 * 1024;

/// Monotonic counter for atomic output staging temp files.
static TEMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Supported archive output formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveFormat {
    /// Uncompressed tarball.
    Tar,
    /// Gzip-compressed tarball.
    TarGz,
    /// Bzip2-compressed tarball.
    TarBz2,
    /// ZIP archive.
    Zip,
}

impl ArchiveFormat {
    /// All supported format name strings, listed in preferred order.
    const ALL: &[&str] = &["tar", "tar.gz", "tar.bz2", "zip"];

    /// Parse a format string strictly, returning an error for unknown formats.
    fn parse_strict(value: &str) -> Result<Self, String> {
        match value {
            "tar" => Ok(Self::Tar),
            "tar.gz" | "tgz" => Ok(Self::TarGz),
            "tar.bz2" | "tbz2" | "tbz" => Ok(Self::TarBz2),
            "zip" => Ok(Self::Zip),
            other => Err(format!(
                "unknown archive format: '{other}'. Supported formats: {}",
                Self::ALL.join(", ")
            )),
        }
    }
}

/// Create an archive of files from a named tree.
#[derive(Parser, Debug)]
#[command(after_help = ARCHIVE_EXAMPLES)]
pub struct ArchiveArgs {
    /// List supported archive formats and exit.
    #[arg(short = 'l', long = "list")]
    pub list: bool,

    /// Commit, branch, tag, tree, or REV:path to archive. Defaults to HEAD.
    #[arg(value_name = "TREEISH")]
    pub treeish: Option<OsString>,

    /// Limit the archive to matching paths or directories inside TREEISH.
    #[arg(value_name = "PATH", num_args = 0..)]
    pub paths: Vec<OsString>,

    /// Archive format: tar, tar.gz, tgz, tar.bz2, tbz2, tbz, or zip. Omitted
    /// (the default) means infer from the `-o` extension (`out.zip` -> zip,
    /// `out.tar.gz` -> tar.gz), falling back to uncompressed `tar` when the
    /// extension says nothing.
    #[arg(short = 'f', long, value_name = "FMT")]
    pub format: Option<OsString>,

    /// Write archive bytes to a file instead of stdout.
    #[arg(short = 'o', long, value_name = "FILE")]
    pub output: Option<OsString>,

    /// Prepend a relative directory prefix to each archived path. Repeatable;
    /// each prefix applies to following `--add-file` / `--add-virtual-file`
    /// options, and the final prefix applies to the archived tree (an empty
    /// `--prefix=` clears it).
    #[arg(long, value_name = "PREFIX", action = clap::ArgAction::Append)]
    pub prefix: Vec<OsString>,

    /// Report each archived path (including explicit directory entries) to
    /// stderr as progress.
    #[arg(short = 'v', long)]
    pub verbose: bool,

    /// Add an untracked regular file from the working tree at its relative
    /// path under the preceding `--prefix`. Repeatable; not subject to the
    /// `<path>` pathspec filter or allowed with `--remote`.
    #[arg(long = "add-file", value_name = "FILE", action = clap::ArgAction::Append)]
    pub add_file: Vec<OsString>,

    /// Add an inline `<path>:<content>` file (supporting Git C-style quoted
    /// paths) without reading the working tree. Repeatable; not allowed with
    /// `--remote`.
    #[arg(long = "add-virtual-file", value_name = "PATH:CONTENT", action = clap::ArgAction::Append)]
    pub add_virtual_file: Vec<OsString>,

    /// Use the working tree's root attribute files instead of the archived
    /// tree when evaluating `export-ignore`.
    #[arg(long = "worktree-attributes")]
    pub worktree_attributes: bool,

    /// Archive from a remote repository. Currently only the current repository
    /// remote `.` is supported; other values fail closed with
    /// `LBR-UNSUPPORTED-001`.
    #[arg(long = "remote", value_name = "REPO")]
    pub remote: Option<String>,

    /// Unsupported Git remote-archive command (stable diagnostic).
    #[arg(long = "exec", value_name = "CMD")]
    pub exec: Option<String>,

    /// Compression level 0-9 (or Git numeric shorthand `-0`..`-9`) for
    /// compressed formats (`tar.gz`, `tar.bz2`, `zip`); ignored for plain
    /// `tar`. ZIP level 0 uses Stored and 1-9 use Deflated; bzip2 maps 0 to 1.
    #[arg(
        long = "compression-level",
        value_name = "LEVEL",
        value_parser = clap::value_parser!(u32).range(0..=9),
        overrides_with = "compression_level"
    )]
    pub compression_level: Option<u32>,

    /// Set the modification time of all archive entries. Accepts `YYYY-MM-DD`,
    /// `YYYY-MM-DD HH:MM:SS ±HHMM`, RFC 3339, ISO 8601 basic numeric offsets
    /// (`YYYY-MM-DDTHH:MM:SS±HHMM`), relative dates, or a Unix timestamp.
    #[arg(long = "mtime", value_name = "TIME")]
    pub mtime: Option<String>,
}

/// Where an archive entry's bytes come from.
enum ArchiveSource {
    /// A tracked blob in the object store, read on demand by hash.
    Blob(ObjectHash),
    /// Inline bytes for an untracked `--add-file` or `--add-virtual-file`.
    Inline(Vec<u8>),
    /// Explicit directory entry (`0o755`, trailing `/`, ADR-AR-03-dir).
    Directory,
}

/// Collected metadata about a single entry for archiving.
struct ArchiveEntry {
    /// The logical path within the archive (prefix already applied when emitted
    /// by the pipeline; unit tests may also supply an unprefixed path plus a
    /// writer prefix).
    path: PathBuf,
    /// Where the entry's content comes from.
    source: ArchiveSource,
    /// The file mode (regular, executable, symlink, or directory) for headers.
    mode: TreeItemMode,
}

impl ArchiveEntry {
    fn inline_len(&self) -> u64 {
        match &self.source {
            ArchiveSource::Inline(data) => data.len() as u64,
            ArchiveSource::Blob(_) | ArchiveSource::Directory => 0,
        }
    }
}

/// Provenance of the resolved archive target (ADR-AR-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArchiveTargetOrigin {
    /// Commit, branch, or annotated tag peeled to a commit.
    Commit {
        commit_id: ObjectHash,
        committer_time: i64,
    },
    /// Bare tree OID, annotated tag peeled to a tree, or `REV:path` (`HEAD:`).
    Tree { sampled_now: i64 },
}

impl ArchiveTargetOrigin {
    fn commit_id(self) -> Option<ObjectHash> {
        match self {
            Self::Commit { commit_id, .. } => Some(commit_id),
            Self::Tree { .. } => None,
        }
    }

    fn default_mtime(self) -> i64 {
        match self {
            Self::Commit { committer_time, .. } => committer_time,
            Self::Tree { sampled_now } => sampled_now,
        }
    }
}

/// Resolved target tree together with its provenance and reachability object.
struct ResolvedArchiveTarget {
    tree: Tree,
    origin: ArchiveTargetOrigin,
    reachability_oid: ObjectHash,
    reachability_type: ObjectType,
}

/// Explicit routing marker distinguishing empty archive origins (ADR-AR-02).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EmptyArchiveOrigin {
    /// Archive has at least one concrete entry (file, symlink, or directory).
    NonEmpty,
    /// Target resolved to an empty tree or empty subtree (including a direct
    /// pathspec matching an empty subtree).
    ResolvedEmptyTree,
    /// Pathspecs matched tree entries, all of which were excluded by
    /// `export-ignore`.
    ExportIgnoredAll,
}

/// Sample the current UTC timestamp once for non-commit archive targets.
///
/// In debug builds with `LIBRA_TEST=1`, `LIBRA_TEST_ARCHIVE_NOW_EPOCH` may hold
/// either a single Unix timestamp (`1700000123`) or a comma-separated sequence
/// (`1700000123,1700000999`) so tests can deterministically verify that `now`
/// is sampled at most once per invocation (AR-10/AC12).
fn sample_archive_now() -> i64 {
    #[cfg(debug_assertions)]
    {
        use std::sync::atomic::AtomicUsize;
        static CALL_INDEX: AtomicUsize = AtomicUsize::new(0);
        if std::env::var(crate::utils::pager::LIBRA_TEST_ENV).is_ok_and(|v| v == "1")
            && let Ok(raw) = std::env::var("LIBRA_TEST_ARCHIVE_NOW_EPOCH")
        {
            let values: Vec<i64> = raw
                .split(',')
                .filter_map(|part| part.trim().parse::<i64>().ok())
                .collect();
            if !values.is_empty() {
                let idx = CALL_INDEX.fetch_add(1, Ordering::SeqCst);
                let chosen = values[idx.min(values.len() - 1)];
                return chosen;
            }
        }
    }
    chrono::Utc::now().timestamp()
}

/// Return `true` when raw path bytes start with a Windows drive-rooted prefix
/// such as `C:/...`, `C:\...`, or bare `C:` (rejected portably on every
/// platform so archives created on Unix cannot carry drive-rooted paths for
/// Windows extractors, while preserving valid Unix quoted-colon filenames such
/// as `a:b:c` required by AR-04).
fn has_windows_drive_prefix_bytes(bytes: &[u8]) -> bool {
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes.len() == 2 || bytes[2] == b'/' || bytes[2] == b'\\')
}

/// Validate one raw tree item name before joining it into an archive path.
/// Enforces portable single-component rules on all platforms (rejecting NUL,
/// `/`, `\`, `.`, `..`, Windows drive prefixes such as `C:`, and reserved
/// `.libra` repository metadata components).
fn validate_tree_entry_name(name: &str) -> Result<&Path, CliError> {
    if name.contains('\0') {
        return Err(CliError::fatal(format!(
            "unsafe archive tree entry name '{name}': contains NUL byte"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || has_windows_drive_prefix_bytes(name.as_bytes())
        || is_reserved_libra_component_bytes(name.as_bytes())
    {
        return Err(CliError::fatal(format!(
            "unsafe archive tree entry name '{name}': expected one safe relative path component"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let path = Path::new(name);
    let mut components = path.components();
    let is_safe_single_component =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();

    if !is_safe_single_component {
        return Err(CliError::fatal(format!(
            "unsafe archive tree entry name '{name}': expected one relative path component"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }

    Ok(path)
}

/// Recursively collect leaf file/symlink entries and directory paths from a
/// tree, with bounded depth and entry count.
fn collect_tree_items(
    tree: &Tree,
    base: &Path,
    depth: usize,
    leaves: &mut Vec<ArchiveEntry>,
    dirs: &mut Vec<PathBuf>,
) -> Result<(), CliError> {
    if depth > MAX_TREE_DEPTH {
        return Err(CliError::fatal(format!(
            "archive tree nesting exceeds maximum depth ({MAX_TREE_DEPTH})"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }

    for item in &tree.tree_items {
        let path = base.join(validate_tree_entry_name(&item.name)?);
        match item.mode {
            TreeItemMode::Tree => {
                if !path.as_os_str().is_empty() {
                    if dirs.len() + leaves.len() >= MAX_ARCHIVE_ENTRIES {
                        return Err(CliError::fatal(format!(
                            "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
                        ))
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                    dirs.push(path.clone());
                }
                let sub_tree: Tree = load_object(&item.id).map_err(|error| {
                    CliError::fatal(format!(
                        "failed to load subtree '{}' at '{}': {error}",
                        item.id,
                        path.display()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                collect_tree_items(&sub_tree, &path, depth + 1, leaves, dirs)?;
            }
            TreeItemMode::Commit => {
                // Gitlink/submodule entries point at commits that Libra does not
                // materialize as files.
            }
            _ => {
                if dirs.len() + leaves.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(CliError::fatal(format!(
                        "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed));
                }
                leaves.push(ArchiveEntry {
                    path,
                    source: ArchiveSource::Blob(item.id),
                    mode: item.mode,
                });
            }
        }
    }

    Ok(())
}

/// Open a directory descriptor pinned to `base_dir` for subsequent no-follow
/// beneath traversal.
#[cfg(unix)]
fn open_base_dir(base_dir: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(base_dir)
}

#[cfg(not(unix))]
fn open_base_dir(base_dir: &Path) -> io::Result<File> {
    beneath::open_root(base_dir)
}

/// Return `true` when a pinned beneath-open error indicates a symlink,
/// reparse point, escape attempt, non-directory intermediate component, or
/// non-regular target (directory, FIFO, socket, device) rather than a missing
/// file or transient I/O failure.
fn is_non_regular_or_symlink_open_error(error: &io::Error) -> bool {
    if beneath::is_beneath_reparse_or_escape_error(error) {
        return true;
    }
    if matches!(
        error.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::NotADirectory | io::ErrorKind::IsADirectory
    ) {
        return true;
    }
    #[cfg(unix)]
    {
        if matches!(
            error.raw_os_error(),
            Some(
                libc::ELOOP
                    | libc::EISDIR
                    | libc::ENOTDIR
                    | libc::ENXIO
                    | libc::EXDEV
                    | libc::EOPNOTSUPP
            )
        ) {
            return true;
        }
        #[cfg(target_os = "freebsd")]
        if error.raw_os_error() == Some(libc::EMLINK) {
            return true;
        }
        #[cfg(target_os = "netbsd")]
        if error.raw_os_error() == Some(libc::EFTYPE) {
            return true;
        }
    }
    false
}

/// Open a relative regular file beneath `base_dir` without following symlinks
/// or reparse points in any intermediate or final path component and without
/// blocking on special files (e.g. FIFOs).
fn open_regular_file_beneath_dir(base_dir: &Path, rel_path: &Path) -> io::Result<File> {
    let base_fd = open_base_dir(base_dir)?;
    beneath::open_file_beneath_blocking(&base_fd, rel_path)
}

/// Read at most `effective_limit` bytes from `reader`, reading at most
/// `effective_limit + 1` bytes to detect concurrent growth without unbounded
/// allocation. Returns `Ok(bytes)` if within limit, or `Err(actual_read_len)`
/// if more than `effective_limit` bytes were produced.
fn read_reader_bounded<R: Read>(
    reader: R,
    effective_limit: u64,
    initial_cap: usize,
) -> io::Result<Result<Vec<u8>, u64>> {
    let mut data = Vec::with_capacity(initial_cap);
    let mut limited = reader.take(effective_limit.saturating_add(1));
    limited.read_to_end(&mut data)?;
    let read_len = data.len() as u64;
    if read_len > effective_limit {
        return Ok(Err(read_len));
    }
    Ok(Ok(data))
}

/// Read at most `min(max_file_bytes, remaining_budget)` bytes from an already
/// opened regular file descriptor, enforcing `S_ISREG` and distinguishing
/// per-file caps from aggregate extra-entry budget exhaustion.
fn read_open_regular_file_bounded(
    file: File,
    display_path: &Path,
    max_file_bytes: u64,
    remaining_budget: u64,
    total_budget: Option<u64>,
    label: &str,
) -> Result<(Vec<u8>, std::fs::Metadata), CliError> {
    let metadata = file.metadata().map_err(|error| {
        CliError::fatal(format!(
            "could not inspect {label} '{}': {error}",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    if !metadata.file_type().is_file() {
        return Err(CliError::command_usage(format!(
            "{label} '{}' is not a regular file",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    if metadata.len() > max_file_bytes {
        return Err(CliError::fatal(format!(
            "{label} '{}' exceeds maximum allowed size ({max_file_bytes} bytes)",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if metadata.len() > remaining_budget {
        let cap = total_budget.unwrap_or(remaining_budget);
        return Err(CliError::fatal(format!(
            "{label} '{}' would exceed total extra-file archive budget ({cap} bytes; {remaining_budget} bytes remaining)",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }

    let effective_limit = max_file_bytes.min(remaining_budget);
    let initial_cap = metadata.len().min(effective_limit).min(64 * 1024) as usize;
    let bounded = read_reader_bounded(file, effective_limit, initial_cap).map_err(|error| {
        CliError::fatal(format!(
            "could not read {label} '{}': {error}",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    match bounded {
        Ok(data) => Ok((data, metadata)),
        Err(read_len) => {
            if read_len > max_file_bytes {
                Err(CliError::fatal(format!(
                    "{label} '{}' grew beyond maximum allowed size ({max_file_bytes} bytes)",
                    display_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed))
            } else {
                let cap = total_budget.unwrap_or(remaining_budget);
                Err(CliError::fatal(format!(
                    "{label} '{}' grew beyond total extra-file archive budget ({cap} bytes; {remaining_budget} bytes remaining)",
                    display_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed))
            }
        }
    }
}

/// Read a working-tree regular file strictly beneath `base_dir` without TOCTOU
/// races, FIFO hangs, or symlink traversal in any intermediate or final path
/// component, enforcing both per-file and remaining aggregate byte caps.
fn read_regular_file_beneath_bounded(
    base_dir: &Path,
    rel_path: &Path,
    display_path: &Path,
    max_file_bytes: u64,
    remaining_budget: u64,
    total_budget: Option<u64>,
    label: &str,
) -> Result<(Vec<u8>, std::fs::Metadata), CliError> {
    let file = open_regular_file_beneath_dir(base_dir, rel_path).map_err(|error| {
        if is_non_regular_or_symlink_open_error(&error) {
            return CliError::command_usage(format!(
                "{label} '{}' is not a regular file or traverses a symlink",
                display_path.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments);
        }
        CliError::fatal(format!(
            "could not read {label} '{}': {error}",
            display_path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    read_open_regular_file_bounded(
        file,
        display_path,
        max_file_bytes,
        remaining_budget,
        total_budget,
        label,
    )
}

fn collect_worktree_attribute_sources() -> Result<Vec<TreeAttributeSource>, CliError> {
    let root = util::try_working_dir()
        .map_err(|error| CliError::fatal(format!("cannot locate the working tree: {error}")))?;
    let mut sources = Vec::new();
    for name in [
        tree_attributes::GIT_ATTRIBUTES_FILE,
        tree_attributes::LIBRA_ATTRIBUTES_FILE,
    ] {
        let rel = Path::new(name);
        let display_path = root.join(name);
        let file = match open_regular_file_beneath_dir(&root, rel) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) if is_non_regular_or_symlink_open_error(&err) => {
                return Err(CliError::command_usage(format!(
                    "worktree attributes '{}' is not a regular file or traverses a symlink",
                    display_path.display()
                ))
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            Err(err) => {
                return Err(CliError::fatal(format!(
                    "could not read worktree attributes '{}': {err}",
                    display_path.display()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        };
        let (contents, _) = read_open_regular_file_bounded(
            file,
            &display_path,
            MAX_ATTRIBUTES_FILE_BYTES,
            MAX_ATTRIBUTES_FILE_BYTES,
            None,
            "worktree attributes",
        )?;
        sources.push(TreeAttributeSource {
            path: PathBuf::from(name),
            contents,
        });
    }
    Ok(sources)
}

/// Check whether a raw path segment names the reserved `.libra` repository
/// metadata directory (matching ASCII case variants such as `.LIBRA` or
/// `.Libra` and stripping trailing dots/spaces portably so archives created on
/// Unix cannot alias `.libra/` on case-insensitive or Windows filesystems).
fn is_reserved_libra_component_bytes(segment: &[u8]) -> bool {
    let end = segment
        .iter()
        .rposition(|&b| b != b'.' && b != b' ')
        .map_or(0, |idx| idx + 1);
    segment[..end].eq_ignore_ascii_case(b".libra")
}

/// Validate a relative extra-file or virtual-file archive path from raw bytes
/// (Unix preserves arbitrary non-UTF-8 bytes; rejects empty, NUL, absolute,
/// trailing slash, `..`, `.`, empty segment, and `.libra` case-insensitively).
fn validate_extra_archive_path_bytes(bytes: &[u8], option_name: &str) -> Result<PathBuf, CliError> {
    let path = PathBuf::from(os_string_from_bytes(bytes));
    if bytes.is_empty()
        || bytes.contains(&0)
        || bytes.contains(&b'\\')
        || bytes.starts_with(b"/")
        || bytes.ends_with(b"/")
        || has_windows_drive_prefix_bytes(bytes)
        || path.is_absolute()
    {
        return Err(CliError::command_usage(format!(
            "unsafe {option_name} path '{}'",
            path.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    for segment in bytes.split(|&b| b == b'/') {
        if segment.is_empty()
            || segment == b"."
            || segment == b".."
            || is_reserved_libra_component_bytes(segment)
        {
            return Err(CliError::command_usage(format!(
                "unsafe {option_name} path '{}'",
                path.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    }

    if path.components().any(|component| {
        matches!(
            component,
            Component::ParentDir | Component::CurDir | Component::RootDir | Component::Prefix(_)
        ) || is_reserved_libra_component_bytes(component.as_os_str().as_encoded_bytes())
    }) {
        return Err(CliError::command_usage(format!(
            "unsafe {option_name} path '{}'",
            path.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    Ok(path)
}

/// Decode a Git C-style quoted path prefix (`"..."`) starting at index 0 of
/// `raw` (where `raw[0] == b'"'`). Returns `(decoded_path_bytes, next_index)`
/// where `next_index` points immediately after the closing `"`.
fn decode_c_style_quoted_path(raw: &[u8]) -> Result<(Vec<u8>, usize), CliError> {
    let mut decoded = Vec::with_capacity(raw.len());
    let mut i = 1; // skip opening '"'
    while i < raw.len() {
        match raw[i] {
            b'"' => return Ok((decoded, i + 1)),
            b'\\' => {
                i += 1;
                if i >= raw.len() {
                    return Err(CliError::command_usage(
                        "unclosed quote in --add-virtual-file path",
                    )
                    .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                match raw[i] {
                    b'\\' => {
                        decoded.push(b'\\');
                        i += 1;
                    }
                    b'"' => {
                        decoded.push(b'"');
                        i += 1;
                    }
                    b'a' => {
                        decoded.push(0x07);
                        i += 1;
                    }
                    b'b' => {
                        decoded.push(0x08);
                        i += 1;
                    }
                    b'f' => {
                        decoded.push(0x0c);
                        i += 1;
                    }
                    b'n' => {
                        decoded.push(b'\n');
                        i += 1;
                    }
                    b'r' => {
                        decoded.push(b'\r');
                        i += 1;
                    }
                    b't' => {
                        decoded.push(b'\t');
                        i += 1;
                    }
                    b'v' => {
                        decoded.push(0x0b);
                        i += 1;
                    }
                    d0 @ b'0'..=b'7' => {
                        if i + 2 >= raw.len()
                            || !(b'0'..=b'7').contains(&raw[i + 1])
                            || !(b'0'..=b'7').contains(&raw[i + 2])
                        {
                            return Err(CliError::command_usage(
                                "invalid octal escape in --add-virtual-file path",
                            )
                            .with_stable_code(StableErrorCode::CliInvalidArguments));
                        }
                        let val = u32::from(d0 - b'0') * 64
                            + u32::from(raw[i + 1] - b'0') * 8
                            + u32::from(raw[i + 2] - b'0');
                        if val > 255 {
                            return Err(CliError::command_usage(
                                "octal escape out of byte range in --add-virtual-file path",
                            )
                            .with_stable_code(StableErrorCode::CliInvalidArguments));
                        }
                        decoded.push(val as u8);
                        i += 3;
                    }
                    other => {
                        return Err(CliError::command_usage(format!(
                            "invalid escape sequence '\\{}' in --add-virtual-file path",
                            other as char
                        ))
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                    }
                }
            }
            byte => {
                decoded.push(byte);
                i += 1;
            }
        }
    }

    Err(
        CliError::command_usage("unclosed quote in --add-virtual-file path")
            .with_stable_code(StableErrorCode::CliInvalidArguments),
    )
}

/// Parse `--add-virtual-file=<path>:<content>` from raw bytes (ADR-AR-04):
/// - Unquoted paths split on the first `:`.
/// - Paths starting with `"` are decoded using Git C-style escapes and MUST be
///   immediately followed by `:`.
/// - Empty names, missing colons, unclosed quotes, and absolute/`..`/`.libra`
///   paths fail closed.
///
/// Borrows the content slice directly from `raw` so budget enforcement rejects
/// oversized entries before allocating a copy.
fn parse_virtual_file_spec_slice(raw: &[u8]) -> Result<(PathBuf, &[u8]), CliError> {
    let (path_bytes, content_bytes) = if raw.first() == Some(&b'"') {
        let (decoded, after_quote) = decode_c_style_quoted_path(raw)?;
        if raw.get(after_quote) != Some(&b':') {
            return Err(CliError::command_usage(
                "invalid --add-virtual-file: expected ':' immediately after quoted path",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        (decoded, &raw[after_quote + 1..])
    } else {
        let Some(colon) = raw.iter().position(|&b| b == b':') else {
            return Err(CliError::command_usage(format!(
                "invalid --add-virtual-file '{}': expected <path>:<content>",
                String::from_utf8_lossy(raw)
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        };
        (raw[..colon].to_vec(), &raw[colon + 1..])
    };

    let path = validate_extra_archive_path_bytes(&path_bytes, "--add-virtual-file")?;
    Ok((path, content_bytes))
}

#[cfg(test)]
fn parse_virtual_file_spec_bytes(raw: &[u8]) -> Result<(PathBuf, Vec<u8>), CliError> {
    let (path, content) = parse_virtual_file_spec_slice(raw)?;
    Ok((path, content.to_vec()))
}

/// Parse `--add-virtual-file=<path>:<content>` into an inline archive entry
/// while enforcing both per-entry and remaining aggregate byte budgets before
/// allocating the inline buffer.
fn build_add_virtual_entry_os_with_budget(
    spec: &OsStr,
    max_file_bytes: u64,
    remaining_budget: u64,
    total_budget: u64,
) -> Result<ArchiveEntry, CliError> {
    let raw = os_str_bytes(spec).ok_or_else(|| {
        CliError::command_usage("invalid --add-virtual-file: path is not valid UTF-8")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let (path, content_slice) = parse_virtual_file_spec_slice(raw)?;
    let content_len = content_slice.len() as u64;
    if content_len > max_file_bytes {
        return Err(CliError::fatal(format!(
            "--add-virtual-file '{}' exceeds maximum allowed size ({max_file_bytes} bytes)",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    if content_len > remaining_budget {
        return Err(CliError::fatal(format!(
            "--add-virtual-file '{}' would exceed total extra-file archive budget ({total_budget} bytes; {remaining_budget} bytes remaining)",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    Ok(ArchiveEntry {
        path,
        source: ArchiveSource::Inline(content_slice.to_vec()),
        mode: TreeItemMode::Blob,
    })
}

fn entry_has_archive_metadata(entry: &ArchiveEntry) -> bool {
    !entry.path.as_os_str().is_empty() && !matches!(entry.mode, TreeItemMode::Commit)
}

/// Read an entry's bytes under a strict `max_bytes` cap — from its blob
/// (bounded before materializing), by borrowing its inline buffer (zero-copy),
/// or as an empty slice for an explicit directory entry.
fn load_entry_bytes_bounded<'a>(
    entry: &'a ArchiveEntry,
    max_bytes: u64,
) -> Result<Cow<'a, [u8]>, CliError> {
    match &entry.source {
        ArchiveSource::Blob(hash) => load_blob_content_bounded(hash, max_bytes).map(Cow::Owned),
        ArchiveSource::Inline(data) => {
            if data.len() as u64 > max_bytes {
                return Err(CliError::fatal(format!(
                    "archive entry '{}' ({} bytes) exceeds archive byte budget ({max_bytes} bytes)",
                    entry.path.display(),
                    data.len()
                ))
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
            Ok(Cow::Borrowed(data.as_slice()))
        }
        ArchiveSource::Directory => Ok(Cow::Borrowed(&[])),
    }
}

/// Read an entry's bytes using the default single-blob cap (used by unit tests).
#[cfg(test)]
fn load_entry_bytes<'a>(entry: &'a ArchiveEntry) -> Result<Cow<'a, [u8]>, CliError> {
    load_entry_bytes_bounded(entry, MAX_ARCHIVE_BLOB_BYTES)
}

fn collect_tree_attribute_sources(
    entries: &[ArchiveEntry],
) -> Result<Vec<TreeAttributeSource>, CliError> {
    let mut sources = Vec::new();
    let mut remaining_budget = MAX_TOTAL_ATTRIBUTES_BYTES;
    for entry in entries {
        if !tree_attributes::is_tree_attribute_file(&entry.path) {
            continue;
        }
        let limit = MAX_ATTRIBUTES_FILE_BYTES.min(remaining_budget);
        let contents = load_entry_bytes_bounded(entry, limit)?.into_owned();
        remaining_budget = remaining_budget.saturating_sub(contents.len() as u64);
        sources.push(TreeAttributeSource {
            path: entry.path.clone(),
            contents,
        });
    }
    Ok(sources)
}

/// Check whether a leaf entry or any of its ancestor directories is excluded by
/// `export-ignore`.
fn is_entry_export_ignored(path: &Path, matcher: &ExportIgnoreMatcher) -> bool {
    if let Some(parent) = path.parent() {
        let mut current = PathBuf::new();
        for component in parent.components() {
            if let Component::Normal(seg) = component {
                current.push(seg);
                if matcher.is_ignored(&current) {
                    return true;
                }
            }
        }
    }
    matcher.is_ignored(path)
}

fn filter_export_ignored_entries(
    entries: Vec<ArchiveEntry>,
    matcher: &ExportIgnoreMatcher,
) -> Vec<ArchiveEntry> {
    entries
        .into_iter()
        .filter(|entry| !is_entry_export_ignored(&entry.path, matcher))
        .collect()
}

/// Map a working-tree file's metadata to the archive header mode: executable
/// when any execute bit is set (Unix), otherwise a regular file.
#[cfg(unix)]
fn add_file_mode(metadata: &std::fs::Metadata) -> TreeItemMode {
    use std::os::unix::fs::PermissionsExt;
    if metadata.permissions().mode() & 0o111 != 0 {
        TreeItemMode::BlobExecutable
    } else {
        TreeItemMode::Blob
    }
}

/// On non-Unix platforms there is no execute bit to honor; added files are
/// archived as regular files.
#[cfg(not(unix))]
fn add_file_mode(_metadata: &std::fs::Metadata) -> TreeItemMode {
    TreeItemMode::Blob
}

/// Build an archive entry for an untracked `--add-file=<file>` relative to
/// `base_dir`: validates that `<file>` is a safe relative path (preserving
/// nested relative paths per ADR-AR-03 rather than truncating to basename),
/// traverses strictly beneath a pinned `base_dir` descriptor forbidding
/// symlinks/reparse points in EVERY path component, verifies `S_ISREG`, and
/// enforces both per-file and remaining aggregate byte budgets.
fn build_add_file_entry_os_with_budget(
    base_dir: &Path,
    spec: &OsStr,
    max_file_bytes: u64,
    remaining_budget: u64,
    total_budget: u64,
) -> Result<ArchiveEntry, CliError> {
    let raw = os_str_bytes(spec).ok_or_else(|| {
        CliError::command_usage("invalid --add-file path: not valid UTF-8")
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })?;
    let rel_path = validate_extra_archive_path_bytes(raw, "--add-file")?;
    let (data, metadata) = read_regular_file_beneath_bounded(
        base_dir,
        &rel_path,
        &rel_path,
        max_file_bytes,
        remaining_budget,
        Some(total_budget),
        "--add-file",
    )?;
    Ok(ArchiveEntry {
        path: rel_path,
        source: ArchiveSource::Inline(data),
        mode: add_file_mode(&metadata),
    })
}

/// Build extra entries (`--add-file` / `--add-virtual-file`) in exact argv
/// order, each carrying the `--prefix` active at its argv position, while
/// enforcing an aggregate byte cap across all inline extra entries.
fn collect_extra_entries_with_budget(
    events: &[ArchiveOrderedEvent],
    base_dir: &Path,
    max_file_bytes: u64,
    total_budget: u64,
) -> Result<Vec<ArchiveEntry>, CliError> {
    let mut extra_entries: Vec<ArchiveEntry> = Vec::new();
    let mut total_extra_bytes: u64 = 0;
    for event in events {
        match event {
            ArchiveOrderedEvent::Prefix(_) => {}
            ArchiveOrderedEvent::AddFile { path, prefix } => {
                if extra_entries.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(CliError::fatal(format!(
                        "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                let validated_prefix =
                    validate_prefix_os(prefix.as_deref())?.filter(|p| !p.as_os_str().is_empty());
                let remaining = total_budget.saturating_sub(total_extra_bytes);
                let mut entry = build_add_file_entry_os_with_budget(
                    base_dir,
                    path.as_os_str(),
                    max_file_bytes,
                    remaining,
                    total_budget,
                )?;
                total_extra_bytes = total_extra_bytes.saturating_add(entry.inline_len());
                entry.path = apply_prefix(validated_prefix.as_deref(), &entry.path);
                extra_entries.push(entry);
            }
            ArchiveOrderedEvent::AddVirtualFile { spec, prefix } => {
                if extra_entries.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(CliError::fatal(format!(
                        "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                let validated_prefix =
                    validate_prefix_os(prefix.as_deref())?.filter(|p| !p.as_os_str().is_empty());
                let remaining = total_budget.saturating_sub(total_extra_bytes);
                let mut entry = build_add_virtual_entry_os_with_budget(
                    spec.as_os_str(),
                    max_file_bytes,
                    remaining,
                    total_budget,
                )?;
                total_extra_bytes = total_extra_bytes.saturating_add(entry.inline_len());
                entry.path = apply_prefix(validated_prefix.as_deref(), &entry.path);
                extra_entries.push(entry);
            }
        }
    }
    Ok(extra_entries)
}

fn validate_pathspec(pathspec: &str) -> Result<PathBuf, CliError> {
    if pathspec.is_empty() {
        return Err(
            CliError::command_usage("archive pathspec must not be empty")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if pathspec.contains('\0') {
        return Err(
            CliError::command_usage("invalid archive pathspec: contains NUL byte")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    let path = Path::new(pathspec);
    if path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            )
        })
    {
        return Err(CliError::command_usage(format!(
            "invalid archive pathspec '{pathspec}': use a relative path without '..'"
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    Ok(path.to_path_buf())
}

/// Convert raw `OsString` pathspecs to validated UTF-8 pathspecs. Per
/// ADR-AR-03, non-UTF-8 pathspec arguments are explicitly rejected fail-closed.
fn decode_utf8_pathspecs(raw_paths: &[OsString]) -> Result<Vec<String>, CliError> {
    let mut decoded = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        let Some(text) = raw.to_str() else {
            return Err(CliError::command_usage(format!(
                "invalid archive pathspec '{}': non-UTF-8 pathspecs are not supported",
                Path::new(raw).display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        };
        validate_pathspec(text)?;
        decoded.push(text.to_string());
    }
    Ok(decoded)
}

fn filter_entries_by_pathspecs_with_dirs(
    entries: Vec<ArchiveEntry>,
    tree_dirs: &[PathBuf],
    pathspecs: &[String],
) -> Result<Vec<ArchiveEntry>, CliError> {
    if pathspecs.is_empty() {
        return Ok(entries);
    }

    for pathspec in pathspecs {
        validate_pathspec(pathspec)?;
    }
    let set = archive_pathspec_set(pathspecs)?;
    let filtered = entries
        .into_iter()
        .filter(|entry| set.matches_path(&entry.path))
        .collect::<Vec<_>>();

    if filtered.is_empty() && !tree_dirs.iter().any(|dir| set.matches_path(dir)) {
        return Err(CliError::fatal(format!(
            "pathspec '{}' did not match any files in the archive tree",
            pathspecs.join(", ")
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    Ok(filtered)
}

/// `FIX-AD-01`: build the shared-engine pathspec set for `archive`'s pathspecs.
fn archive_pathspec_set(raw: &[String]) -> Result<PathspecSet, CliError> {
    let current_dir = std::env::current_dir().map_err(|error| {
        CliError::fatal(format!("failed to resolve current directory: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let workdir = util::try_working_dir().unwrap_or_else(|_| current_dir.clone());
    PathspecSet::from_workdir(raw, &current_dir, &workdir)
        .map_err(|error| CliError::command_usage(format!("invalid archive pathspec: {error}")))
}

fn map_resolve_error(treeish: &str, error: CommitBaseError) -> CliError {
    match error {
        CommitBaseError::HeadUnborn
        | CommitBaseError::InvalidReference(_)
        | CommitBaseError::Ambiguous { .. } => {
            CliError::fatal(format!("failed to resolve '{treeish}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidTarget)
        }
        CommitBaseError::CorruptReference(msg) => {
            CliError::fatal(format!("corrupt object while resolving '{treeish}': {msg}"))
                .with_stable_code(StableErrorCode::RepoCorrupt)
        }
        CommitBaseError::ReadFailure(msg) => CliError::fatal(format!(
            "failed to read repository object '{treeish}': {msg}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed),
    }
}

/// Resolve any tree-ish (`HEAD`, branch, commit OID, annotated tag -> commit,
/// bare tree OID, annotated tag -> tree, or `REV:path` including `HEAD:`)
/// together with its default timestamp and reachability object (ADR-AR-01).
async fn resolve_archive_target(treeish: &str) -> CliResult<ResolvedArchiveTarget> {
    let resolved_oid = util::resolve_object_spec_typed(treeish)
        .await
        .map_err(|err| map_resolve_error(treeish, err))?;
    let (peeled_oid, peeled_type) = util::peel_to_non_tag_typed(resolved_oid, treeish)
        .map_err(|err| map_resolve_error(treeish, err))?;

    // Check whether this spec uses `<rev>:<path>` (not index `:<path>` or `:/<msg>`).
    let is_rev_path = !treeish.starts_with(':') && util::split_tree_path_spec(treeish).is_some();

    match peeled_type {
        ObjectType::Commit => {
            let commit = load_object::<Commit>(&peeled_oid).map_err(|error| {
                CliError::fatal(format!("failed to load commit {peeled_oid}: {error}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            let committer_time = commit.committer.timestamp as i64;
            let tree: Tree = load_object(&commit.tree_id).map_err(|error| {
                CliError::fatal(format!(
                    "failed to load tree {} for commit {peeled_oid}: {error}",
                    commit.tree_id
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            Ok(ResolvedArchiveTarget {
                tree,
                origin: ArchiveTargetOrigin::Commit {
                    commit_id: peeled_oid,
                    committer_time,
                },
                reachability_oid: peeled_oid,
                reachability_type: ObjectType::Commit,
            })
        }
        ObjectType::Tree => {
            let tree: Tree = load_object(&peeled_oid).map_err(|error| {
                CliError::fatal(format!("failed to load tree {peeled_oid}: {error}"))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            // Sample `now` ONCE during target resolution so every entry and the
            // `--remote=.` shadow path observe the exact same timestamp.
            let sampled_now = sample_archive_now();
            let (reachability_oid, reachability_type) = if is_rev_path
                && let Some((rev_part, _)) = util::split_tree_path_spec(treeish)
                && !rev_part.is_empty()
            {
                let rev_oid = util::resolve_object_spec_typed(rev_part)
                    .await
                    .map_err(|err| map_resolve_error(treeish, err))?;
                util::peel_to_non_tag_typed(rev_oid, rev_part)
                    .map_err(|err| map_resolve_error(treeish, err))?
            } else {
                (peeled_oid, ObjectType::Tree)
            };
            Ok(ResolvedArchiveTarget {
                tree,
                origin: ArchiveTargetOrigin::Tree { sampled_now },
                reachability_oid,
                reachability_type,
            })
        }
        other => Err(CliError::fatal(format!(
            "not a tree object: '{treeish}' resolves to {other}"
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)),
    }
}

/// Validate a user-supplied archive prefix from raw `OsStr` bytes (Unix
/// preserves non-UTF-8 bytes; rejects NUL, absolute paths, and `..`).
fn validate_prefix_os(prefix: Option<&OsStr>) -> Result<Option<PathBuf>, CliError> {
    let Some(prefix) = prefix else {
        return Ok(None);
    };
    if prefix.is_empty() {
        return Ok(Some(PathBuf::new()));
    }

    let path = Path::new(prefix);
    let raw_unsafe = os_str_bytes(prefix).is_some_and(|bytes| {
        bytes.contains(&0)
            || bytes.contains(&b'\\')
            || bytes.starts_with(b"/")
            || has_windows_drive_prefix_bytes(bytes)
            || bytes
                .split(|&b| b == b'/')
                .any(|seg| seg == b".." || is_reserved_libra_component_bytes(seg))
    });
    if raw_unsafe
        || path.is_absolute()
        || path.components().any(|component| {
            matches!(
                component,
                Component::ParentDir | Component::RootDir | Component::Prefix(_)
            ) || is_reserved_libra_component_bytes(component.as_os_str().as_encoded_bytes())
        })
    {
        return Err(CliError::command_usage(format!(
            "invalid archive prefix '{}': use a relative path without '..'",
            path.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    Ok(Some(path.to_path_buf()))
}

/// Apply the user-requested prefix to a path within the archive.
fn apply_prefix(prefix: Option<&Path>, path: &Path) -> PathBuf {
    match prefix {
        Some(prefix) if !prefix.as_os_str().is_empty() => prefix.join(path),
        _ => path.to_path_buf(),
    }
}

/// Emit any un-emitted ancestor directory entries of `full_path` in top-down
/// order before `full_path` itself (ADR-AR-03-dir).
fn emit_ancestor_directories(
    full_path: &Path,
    emitted_dirs: &mut HashSet<PathBuf>,
    entries: &mut Vec<ArchiveEntry>,
) -> CliResult<()> {
    let Some(parent) = full_path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    emit_directory_chain(parent, emitted_dirs, entries)
}

/// Emit every directory component along `dir_path` (e.g. `foo/bar/` -> `foo`,
/// `foo/bar`) once, deduplicated by `emitted_dirs`.
fn emit_directory_chain(
    dir_path: &Path,
    emitted_dirs: &mut HashSet<PathBuf>,
    entries: &mut Vec<ArchiveEntry>,
) -> CliResult<()> {
    let mut current = PathBuf::new();
    for component in dir_path.components() {
        if let Component::Normal(seg) = component {
            current.push(seg);
            if emitted_dirs.insert(current.clone()) {
                if entries.len() >= MAX_ARCHIVE_ENTRIES {
                    return Err(CliError::fatal(format!(
                        "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
                entries.push(ArchiveEntry {
                    path: current.clone(),
                    source: ArchiveSource::Directory,
                    mode: TreeItemMode::Tree,
                });
            }
        }
    }
    Ok(())
}

/// Ensure a directory path carries exactly one trailing `/` (preserving raw
/// non-UTF-8 `OsStr` bytes on Unix).
fn ensure_trailing_slash(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    let already_slashed = os_str_bytes(&os).is_some_and(|b| b.ends_with(b"/"));
    if !already_slashed {
        os.push("/");
    }
    PathBuf::from(os)
}

/// Load blob content for `hash` under a strict `max_bytes` bound before
/// materializing the object payload (supporting replacement refs, loose/pack
/// local objects, alternates, tiered/remote storage, and promisor lazy-fetch).
fn load_blob_content_bounded(hash: &ObjectHash, max_bytes: u64) -> Result<Vec<u8>, CliError> {
    let resolved = libra_core::internal::replace::resolve(*hash);
    let storage = util::try_objects_storage().map_err(|error| {
        CliError::fatal(format!(
            "failed to open object storage for blob {hash}: {error}"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let (data, object_type) = match storage.get_typed_with_limit(&resolved, max_bytes) {
        Ok(result) => result,
        Err(git_internal::errors::GitError::ObjectNotFound(_))
            if crate::command::try_lazy_fetch_object(&resolved) =>
        {
            storage
                .get_typed_with_limit(&resolved, max_bytes)
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to load blob {hash} within {max_bytes}-byte archive limit: {error}"
                    ))
                    .with_stable_code(StableErrorCode::IoReadFailed)
                })?
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to load blob {hash} within {max_bytes}-byte archive limit: {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    };
    if object_type != ObjectType::Blob {
        return Err(CliError::fatal(format!(
            "expected blob object for {hash}, found {object_type}"
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    if data.len() as u64 > max_bytes {
        return Err(CliError::fatal(format!(
            "blob {hash} exceeds archive size limit ({max_bytes} bytes)"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    Ok(data)
}

/// Determine the UNIX mode bits for a tree entry stored in a tar header.
fn tar_entry_mode(mode: &TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::Blob => 0o644,
        TreeItemMode::BlobExecutable => 0o755,
        TreeItemMode::Link => 0o644,
        TreeItemMode::Tree => 0o755,
        TreeItemMode::Commit => 0o644,
    }
}

/// Determine the tar entry type for a tree item.
fn tar_entry_type(mode: &TreeItemMode) -> tar::EntryType {
    match mode {
        TreeItemMode::Link => tar::EntryType::Symlink,
        TreeItemMode::Tree => tar::EntryType::Directory,
        _ => tar::EntryType::Regular,
    }
}

const TAR_LINK_NAME_FIELD_LEN: usize = 100;

/// Format one POSIX PAX extended header record: `<len> <key>=<value>\n`.
fn format_pax_record(key: &str, value: &str) -> Vec<u8> {
    let body = format!(" {key}={value}\n");
    let mut total = body.len() + 1;
    loop {
        let digits = total.to_string().len();
        let next = digits + body.len();
        if next == total {
            return format!("{total}{body}").into_bytes();
        }
        total = next;
    }
}

/// Append a Git-compatible `pax_global_header` containing `comment=<commit-oid>`
/// (ADR-AR-02, Git `archive-tar.c`).
fn append_tar_pax_global_header<W: Write>(
    builder: &mut tar::Builder<W>,
    commit_id: &ObjectHash,
    mtime: i64,
) -> io::Result<()> {
    let payload = format_pax_record("comment", &commit_id.to_string());
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::XGlobalHeader);
    header.set_mode(0o666);
    header.set_uid(0);
    header.set_gid(0);
    header.set_size(payload.len() as u64);
    header.set_mtime(mtime.max(0) as u64);
    header.set_path("pax_global_header")?;
    header.set_cksum();
    builder.append(&header, payload.as_slice())
}

/// Append a symlink without normalizing its target. Long targets use a GNU
/// LongLink extension whose payload is the original byte sequence plus NUL.
fn append_tar_symlink<W: Write>(
    builder: &mut tar::Builder<W>,
    header: &mut tar::Header,
    archive_path: &Path,
    target: &[u8],
) -> io::Result<()> {
    if let Err(error) = header.set_link_name_literal(target) {
        if target.len() <= TAR_LINK_NAME_FIELD_LEN || target.contains(&0) {
            return Err(error);
        }

        let mut long_header = tar::Header::new_gnu();
        long_header.set_uid(0);
        long_header.set_gid(0);
        long_header.set_mode(0o644);
        long_header.set_mtime(0);
        long_header.set_size(target.len() as u64 + 1);
        long_header.set_entry_type(tar::EntryType::GNULongLink);
        if let Some(gnu) = long_header.as_gnu_mut() {
            gnu.name[..b"././@LongLink".len()].copy_from_slice(b"././@LongLink");
        }
        long_header.set_cksum();
        let long_data = io::Read::chain(target, io::Read::take(io::repeat(0), 1));
        builder.append(&long_header, long_data)?;
    }

    builder.append_data(header, archive_path, io::empty())
}

/// Wrapper that tracks total bytes written so tar streams can be padded to a
/// 10,240-byte record boundary matching Git's `archive-tar.c`.
struct CountingWriter<W> {
    inner: W,
    written: usize,
}

impl<W> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, written: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written = self.written.saturating_add(n);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Write a tar archive of the given entries to `writer`, optionally emitting a
/// `pax_global_header` (`comment=<commit-oid>`) and padding to 10,240-byte tar
/// record blocks when `pad_records` is true.
fn write_tar_archive_with_options<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    mtime: i64,
    commit_id: Option<ObjectHash>,
    pad_records: bool,
) -> Result<W, CliError> {
    // Empty non-commit tar with record padding is exactly 10,240 zero bytes
    // (AR-02/AC4, AC5, AR-12/AC6, AC7, AR-14/AC2, AC5, AC6).
    if entries.is_empty() && commit_id.is_none() && pad_records {
        let mut writer = writer;
        let zeros = [0u8; TAR_RECORD_SIZE];
        writer.write_all(&zeros).map_err(|error| {
            CliError::fatal(format!("failed to write empty tar archive: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        return Ok(writer);
    }

    let counting = CountingWriter::new(writer);
    let mut builder = tar::Builder::new(counting);

    if let Some(oid) = commit_id {
        append_tar_pax_global_header(&mut builder, &oid, mtime).map_err(|error| {
            CliError::fatal(format!("failed to write tar pax_global_header: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    let mut remaining_bytes = MAX_TOTAL_ARCHIVE_BYTES;
    for entry in entries {
        let raw_path = apply_prefix(prefix, &entry.path);
        let entry_type = tar_entry_type(&entry.mode);
        let archive_path = if entry_type == tar::EntryType::Directory {
            ensure_trailing_slash(&raw_path)
        } else {
            raw_path
        };
        let entry_limit = MAX_ARCHIVE_BLOB_BYTES.min(remaining_bytes);
        let data = load_entry_bytes_bounded(entry, entry_limit)?;
        remaining_bytes = remaining_bytes.saturating_sub(data.len() as u64);
        let mode = tar_entry_mode(&entry.mode);

        let mut header = tar::Header::new_gnu();
        header.set_size(
            if matches!(
                entry_type,
                tar::EntryType::Symlink | tar::EntryType::Directory
            ) {
                0
            } else {
                data.len() as u64
            },
        );
        header.set_mode(mode);
        header.set_mtime(mtime.max(0) as u64);
        header.set_entry_type(entry_type);

        if entry_type == tar::EntryType::Symlink {
            append_tar_symlink(&mut builder, &mut header, &archive_path, &data).map_err(
                |error| {
                    CliError::fatal(format!(
                        "failed to write symlink '{}': {error}",
                        archive_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                },
            )?;
            continue;
        }

        builder
            .append_data(&mut header, &archive_path, &*data)
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to write entry '{}': {error}",
                    archive_path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
    }

    let mut counting = builder.into_inner().map_err(|error| {
        CliError::fatal(format!("failed to finalize archive: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if pad_records {
        let rem = counting.written % TAR_RECORD_SIZE;
        let pad = if counting.written == 0 {
            TAR_RECORD_SIZE
        } else if rem != 0 {
            TAR_RECORD_SIZE - rem
        } else {
            0
        };
        if pad > 0 {
            let zeros = vec![0u8; pad];
            counting.write_all(&zeros).map_err(|error| {
                CliError::fatal(format!("failed to pad tar archive trailer: {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
    }

    Ok(counting.inner)
}

/// Write a tar archive without `pax_global_header` or 10 KiB padding (kept for
/// focused tar unit tests).
#[cfg(test)]
fn write_tar_archive<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    mtime: i64,
) -> Result<W, CliError> {
    write_tar_archive_with_options(entries, prefix, writer, mtime, None, false)
}

/// Flush buffered archive output and surface errors that a drop would ignore.
fn flush_archive_writer<W: Write>(mut writer: W, format: &str) -> Result<(), CliError> {
    writer.flush().map_err(|error| {
        CliError::fatal(format!("failed to flush {format} archive: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })
}

/// Finish and flush a plain tar output stream.
fn write_tar_output_with_origin<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    mtime: i64,
    commit_id: Option<ObjectHash>,
) -> Result<(), CliError> {
    let writer = write_tar_archive_with_options(entries, prefix, writer, mtime, commit_id, true)?;
    flush_archive_writer(writer, "tar")
}

/// Finish and flush a plain tar output stream (unit-test compatibility helper).
#[cfg(test)]
fn write_tar_output<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    mtime: i64,
) -> Result<(), CliError> {
    let writer = write_tar_archive(entries, prefix, writer, mtime)?;
    flush_archive_writer(writer, "tar")
}

/// Write a gzip-compressed tar archive.
fn write_tar_gz_archive_with_origin<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    level: Option<u32>,
    mtime: i64,
    commit_id: Option<ObjectHash>,
) -> Result<(), CliError> {
    let compression = level.map(Compression::new).unwrap_or_default();
    let gz = GzEncoder::new(writer, compression);
    let gz = write_tar_archive_with_options(entries, prefix, gz, mtime, commit_id, true)?;
    let writer = gz.finish().map_err(|error| {
        CliError::fatal(format!("failed to finalize tar.gz archive: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    flush_archive_writer(writer, "tar.gz")
}

#[cfg(test)]
fn write_tar_gz_archive<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    level: Option<u32>,
    mtime: i64,
) -> Result<(), CliError> {
    write_tar_gz_archive_with_origin(entries, prefix, writer, level, mtime, None)
}

/// Write a bzip2-compressed tar archive.
fn write_tar_bz2_archive_with_origin<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    level: Option<u32>,
    mtime: i64,
    commit_id: Option<ObjectHash>,
) -> Result<(), CliError> {
    // bzip2 levels are 1-9 (no "store" level), so a requested 0 maps to 1.
    let compression = level
        .map(|l| bzip2::Compression::new(l.clamp(1, 9)))
        .unwrap_or_default();
    let bz = BzEncoder::new(writer, compression);
    let bz = write_tar_archive_with_options(entries, prefix, bz, mtime, commit_id, true)?;
    let writer = bz.finish().map_err(|error| {
        CliError::fatal(format!("failed to finalize tar.bz2 archive: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    flush_archive_writer(writer, "tar.bz2")
}

#[cfg(test)]
fn write_tar_bz2_archive<W: Write>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    level: Option<u32>,
    mtime: i64,
) -> Result<(), CliError> {
    write_tar_bz2_archive_with_origin(entries, prefix, writer, level, mtime, None)
}

/// Determine external Unix attributes for a zip entry.
fn zip_unix_mode(mode: &TreeItemMode) -> u32 {
    match mode {
        TreeItemMode::BlobExecutable => 0o100755,
        TreeItemMode::Link => 0o120000,
        TreeItemMode::Tree => 0o040755,
        _ => 0o100644,
    }
}

/// Convert a Unix timestamp to a zip [`DateTime`]. The MS-DOS-based zip time
/// format only spans 1980-2107, so an out-of-range value (e.g. a pre-1980
/// `--mtime`) falls back to the zip epoch (1980-01-01 00:00:00).
fn zip_datetime(mtime: i64) -> zip::DateTime {
    use chrono::{DateTime, Datelike, Timelike, Utc};
    let Some(dt) = DateTime::<Utc>::from_timestamp(mtime, 0) else {
        return zip::DateTime::default();
    };
    if !(1980..=2107).contains(&dt.year()) {
        return zip::DateTime::default();
    }
    zip::DateTime::from_date_and_time(
        dt.year() as u16,
        dt.month() as u8,
        dt.day() as u8,
        dt.hour() as u8,
        dt.minute() as u8,
        dt.second() as u8,
    )
    .unwrap_or_default()
}

/// Write a zip archive of the given entries to `writer`.
///
/// Per ADR-AR-05:
/// - `level == Some(0)` uses `CompressionMethod::Stored` for regular files.
/// - `level == Some(1..=9)` uses `CompressionMethod::Deflated` with that level.
/// - `level == None` uses `CompressionMethod::Deflated` with default level.
/// - Directory entries always use `Stored` with Unix mode `0o755` (ADR-AR-03-dir).
fn write_zip_archive_with_origin<W: Write + Seek>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    level: Option<u32>,
    mtime: i64,
    commit_id: Option<ObjectHash>,
) -> Result<W, CliError> {
    let mut archive = zip::ZipWriter::new(writer);
    if let Some(oid) = commit_id {
        archive.set_comment(oid.to_string());
    }

    let zdt = zip_datetime(mtime);
    let file_options = match level {
        Some(0) => zip::write::FileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .last_modified_time(zdt),
        Some(lvl) => zip::write::FileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(lvl as i32))
            .last_modified_time(zdt),
        None => zip::write::FileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .last_modified_time(zdt),
    };
    let dir_options = zip::write::FileOptions::default()
        .compression_method(zip::CompressionMethod::Stored)
        .unix_permissions(0o755)
        .last_modified_time(zdt);

    let mut remaining_bytes = MAX_TOTAL_ARCHIVE_BYTES;
    for entry in entries {
        let archive_path = apply_prefix(prefix, &entry.path);
        let path = archive_path
            .to_str()
            .ok_or_else(|| {
                CliError::fatal(format!(
                    "archive path '{}' is not valid UTF-8",
                    archive_path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?
            .to_string();
        let entry_limit = MAX_ARCHIVE_BLOB_BYTES.min(remaining_bytes);
        let data = load_entry_bytes_bounded(entry, entry_limit)?;
        remaining_bytes = remaining_bytes.saturating_sub(data.len() as u64);

        if entry.mode == TreeItemMode::Tree {
            archive
                .add_directory(path.trim_end_matches('/'), dir_options)
                .map_err(|error| {
                    CliError::fatal(format!(
                        "failed to add directory '{}': {error}",
                        archive_path.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            continue;
        }
        if entry.mode == TreeItemMode::Link {
            let symlink_options = zip::write::FileOptions::default()
                .compression_method(zip::CompressionMethod::Stored)
                .unix_permissions(0o120777)
                .last_modified_time(zdt);
            archive.start_file(path, symlink_options).map_err(|error| {
                CliError::fatal(format!(
                    "failed to add symlink '{}': {error}",
                    archive_path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            archive.write_all(&data).map_err(|error| {
                CliError::fatal(format!(
                    "failed to write symlink target '{}': {error}",
                    archive_path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            continue;
        }

        archive
            .start_file(
                path,
                file_options.unix_permissions(zip_unix_mode(&entry.mode)),
            )
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to create zip entry '{}': {error}",
                    archive_path.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        archive.write_all(&data).map_err(|error| {
            CliError::fatal(format!(
                "failed to write zip entry '{}': {error}",
                archive_path.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }

    let inner = archive.finish().map_err(|error| {
        CliError::fatal(format!("failed to finalize zip archive: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    Ok(inner)
}

#[cfg(test)]
fn write_zip_archive<W: Write + Seek>(
    entries: &[ArchiveEntry],
    prefix: Option<&Path>,
    writer: W,
    level: Option<u32>,
    mtime: i64,
) -> Result<(), CliError> {
    let _ = write_zip_archive_with_origin(entries, prefix, writer, level, mtime, None)?;
    Ok(())
}

/// Bounded in-memory seekable writer for stdout ZIP buffering.
struct BoundedMemoryWriter {
    cursor: Cursor<Vec<u8>>,
    limit: usize,
}

impl BoundedMemoryWriter {
    fn new(limit: usize) -> Self {
        Self {
            cursor: Cursor::new(Vec::new()),
            limit,
        }
    }

    fn into_inner(self) -> Vec<u8> {
        self.cursor.into_inner()
    }
}

impl Write for BoundedMemoryWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let pos = self.cursor.position() as usize;
        if pos.saturating_add(buf.len()) > self.limit {
            return Err(io::Error::other(format!(
                "stdout zip archive exceeded maximum buffered size ({} bytes); use -o <file>",
                self.limit
            )));
        }
        self.cursor.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.cursor.flush()
    }
}

impl Seek for BoundedMemoryWriter {
    fn seek(&mut self, pos: io::SeekFrom) -> io::Result<u64> {
        self.cursor.seek(pos)
    }
}

/// Case-insensitive ASCII byte suffix test that works on raw non-UTF-8 paths.
fn bytes_ends_with_ignore_ascii_case(haystack: &[u8], suffix: &[u8]) -> bool {
    if haystack.len() < suffix.len() {
        return false;
    }
    haystack[haystack.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
}

/// Resolve the archive format: explicit `--format` wins; otherwise infer from
/// the `-o` filename extension (working on raw bytes so non-UTF-8 `-o` paths
/// still infer `.zip`/`.tar.gz`/etc.), falling back to uncompressed `tar`.
fn resolve_format(args: &ArchiveArgs) -> CliResult<ArchiveFormat> {
    if let Some(raw_format) = args.format.as_deref() {
        let Some(fmt_str) = raw_format.to_str() else {
            return Err(CliError::command_usage(format!(
                "unknown archive format: '{}'",
                Path::new(raw_format).display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        };
        return ArchiveFormat::parse_strict(fmt_str).map_err(|message| {
            CliError::command_usage(message).with_stable_code(StableErrorCode::CliInvalidArguments)
        });
    }

    let Some(output) = args.output.as_deref() else {
        return Ok(ArchiveFormat::Tar);
    };
    let Some(bytes) = os_str_bytes(output) else {
        return Ok(ArchiveFormat::Tar);
    };

    const BY_SUFFIX: &[(&[u8], ArchiveFormat)] = &[
        (b".tar.gz", ArchiveFormat::TarGz),
        (b".tgz", ArchiveFormat::TarGz),
        (b".tar.bz2", ArchiveFormat::TarBz2),
        (b".tbz2", ArchiveFormat::TarBz2),
        (b".tbz", ArchiveFormat::TarBz2),
        (b".zip", ArchiveFormat::Zip),
        (b".tar", ArchiveFormat::Tar),
    ];

    Ok(BY_SUFFIX
        .iter()
        .find_map(|(suffix, fmt)| bytes_ends_with_ignore_ascii_case(bytes, suffix).then_some(*fmt))
        .unwrap_or(ArchiveFormat::Tar))
}

/// Resolve a path's parent directory by canonicalizing its deepest existing
/// ancestor and re-appending any non-existent suffix segments.
#[cfg(not(unix))]
fn resolve_canonical_ancestor_path(path: &Path) -> PathBuf {
    let mut current = path.to_path_buf();
    let mut missing = Vec::new();
    while !current.exists() {
        let Some(name) = current.file_name() else {
            break;
        };
        missing.push(name.to_os_string());
        match current.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => current = parent.to_path_buf(),
            _ => {
                current = PathBuf::from(".");
                break;
            }
        }
    }
    let mut resolved = std::fs::canonicalize(&current).unwrap_or(current);
    for seg in missing.into_iter().rev() {
        resolved.push(seg);
    }
    resolved
}

/// Refuse any `--output` path that lexically references `.libra` (case-insensitively).
fn reject_lexical_output_in_repository_storage(target: &Path) -> CliResult<()> {
    if target.components().any(|component| {
        is_reserved_libra_component_bytes(component.as_os_str().as_encoded_bytes())
    }) {
        return Err(CliError::command_usage(format!(
            "refusing to write archive inside repository storage '{}'",
            target.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    Ok(())
}

/// Non-Unix canonical check rejecting `--output` paths resolving inside
/// repository storage.
#[cfg(not(unix))]
fn reject_output_in_repository_storage(target: &Path) -> CliResult<()> {
    reject_lexical_output_in_repository_storage(target)?;

    let parent = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let resolved_parent = resolve_canonical_ancestor_path(parent);
    let resolved_target = match target.file_name() {
        Some(name) => resolved_parent.join(name),
        None => resolved_parent.clone(),
    };

    let storage_roots = [
        util::try_request_storage_path()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok()),
        crate::utils::worktree_layout::current_common_storage()
            .ok()
            .and_then(|p| std::fs::canonicalize(p).ok()),
    ];
    for root in storage_roots.into_iter().flatten() {
        if resolved_parent.starts_with(&root) || resolved_target.starts_with(&root) {
            return Err(CliError::command_usage(format!(
                "refusing to write archive inside repository storage '{}'",
                target.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
    }

    Ok(())
}

/// On Unix, verify that the pinned destination directory descriptor `parent_fd`
/// is neither repository storage itself nor any descendant of it by walking
/// `(dev, ino)` upward via `openat(fd, "..", O_RDONLY | O_DIRECTORY | O_CLOEXEC)`
/// against `try_request_storage_path()` and `current_common_storage()`.
#[cfg(unix)]
fn reject_pinned_dir_in_repository_storage(
    parent_fd: &std::os::fd::OwnedFd,
    target: &Path,
) -> CliResult<()> {
    use std::{
        ffi::CStr,
        os::{
            fd::{AsRawFd, FromRawFd, OwnedFd},
            unix::fs::MetadataExt,
        },
    };

    reject_lexical_output_in_repository_storage(target)?;

    let storage_ids: Vec<(u64, u64)> = [
        util::try_request_storage_path().ok(),
        crate::utils::worktree_layout::current_common_storage().ok(),
    ]
    .into_iter()
    .flatten()
    .filter_map(|p| std::fs::metadata(p).ok().map(|m| (m.dev(), m.ino())))
    .collect();

    if storage_ids.is_empty() {
        return Ok(());
    }

    let fstat_dev_ino = |raw_fd: std::os::fd::RawFd| -> io::Result<(u64, u64)> {
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `raw_fd` is a live open directory descriptor and `st` is valid.
        if unsafe { libc::fstat(raw_fd, &mut st) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((st.st_dev as u64, st.st_ino as u64))
    };

    let dotdot: &CStr = c"..";
    let mut cur_id = fstat_dev_ino(parent_fd.as_raw_fd()).map_err(|err| {
        CliError::fatal(format!(
            "cannot inspect destination directory for '{}': {err}",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    if storage_ids.contains(&cur_id) {
        return Err(CliError::command_usage(format!(
            "refusing to write archive inside repository storage '{}'",
            target.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let mut owned_cur: Option<OwnedFd> = None;
    for _ in 0..4096 {
        let raw_cur = owned_cur
            .as_ref()
            .map_or(parent_fd.as_raw_fd(), |fd| fd.as_raw_fd());
        // SAFETY: `raw_cur` is an open directory fd and `dotdot` is NUL-terminated.
        let next_raw = unsafe {
            libc::openat(
                raw_cur,
                dotdot.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if next_raw < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::PermissionDenied {
                // Unreadable ancestor above our directory cannot be repository storage
                // beneath a repo we already opened; stop ascending.
                break;
            }
            return Err(CliError::fatal(format!(
                "cannot validate destination directory ancestry for '{}': {err}",
                target.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        // SAFETY: `next_raw >= 0` is a freshly opened directory descriptor.
        let next_fd = unsafe { OwnedFd::from_raw_fd(next_raw) };
        let next_id = fstat_dev_ino(next_fd.as_raw_fd()).map_err(|err| {
            CliError::fatal(format!(
                "cannot inspect destination ancestor for '{}': {err}",
                target.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        if storage_ids.contains(&next_id) {
            return Err(CliError::command_usage(format!(
                "refusing to write archive inside repository storage '{}'",
                target.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        if next_id == cur_id {
            break;
        }
        cur_id = next_id;
        owned_cur = Some(next_fd);
    }

    Ok(())
}

/// On Unix, inspect `c_name` inside the pinned directory descriptor `parent_fd`
/// using `fstatat(..., AT_SYMLINK_NOFOLLOW)` so no path re-resolution occurs.
/// Rejects symlinks and non-regular files, and returns `Some(mode & 0o777)` for
/// an existing regular file or `None` when absent.
#[cfg(unix)]
fn validate_pinned_target_entry(
    parent_fd: &std::os::fd::OwnedFd,
    c_name: &std::ffi::CString,
    target: &Path,
) -> CliResult<Option<u32>> {
    use std::os::fd::AsRawFd;

    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `parent_fd` is an open directory fd, `c_name` is NUL-terminated,
    // and `st` is valid writable storage.
    let rc = unsafe {
        libc::fstatat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            &mut st,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc != 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(None);
        }
        return Err(CliError::fatal(format!(
            "cannot access output path '{}': {err}",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }

    let file_type = st.st_mode & libc::S_IFMT;
    if file_type == libc::S_IFLNK {
        return Err(CliError::fatal(format!(
            "refusing to overwrite symlink output path '{}'",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }
    if file_type != libc::S_IFREG {
        return Err(CliError::fatal(format!(
            "output path '{}' is not a regular file",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }

    Ok(Some((st.st_mode as u32) & 0o777))
}

/// Compute the default Unix mode for a brand-new `--output` file without
/// mutating the process-wide umask (thread-safe). On Linux, reads `Umask:` from
/// `/proc/self/status` and applies `0o666 & !umask`; elsewhere stays private
/// (`0o600`) so a restrictive umask is never silently widened.
#[cfg(unix)]
fn default_new_archive_file_mode() -> u32 {
    #[cfg(target_os = "linux")]
    if let Ok(status) = std::fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Umask:")
                && let Ok(umask) = u32::from_str_radix(rest.trim(), 8)
            {
                return 0o666 & !umask;
            }
        }
    }
    0o600
}

/// Non-Unix validation for `--output` targets before staging and commit.
#[cfg(not(unix))]
fn validate_output_target(target: &Path) -> CliResult<()> {
    if target.as_os_str().is_empty()
        || os_str_bytes(target.as_os_str()).is_some_and(|bytes| bytes.contains(&0))
    {
        return Err(CliError::command_usage(
            "invalid --output path: must be non-empty without NUL bytes",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    reject_output_in_repository_storage(target)?;

    match std::fs::symlink_metadata(target) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(CliError::fatal(format!(
                    "refusing to overwrite symlink output path '{}'",
                    target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            if !meta.file_type().is_file() {
                return Err(CliError::fatal(format!(
                    "output path '{}' is not a regular file",
                    target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(CliError::fatal(format!(
            "cannot access output path '{}': {err}",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed)),
    }
}

/// RAII staging file that pins the destination directory handle on Unix (no
/// path-substitution TOCTOU between validation, staging, rename, and cleanup),
/// writes into a private (`0600` on Unix) sibling temp file, preserves existing
/// target permissions, and atomically replaces `target` only on `commit()`.
struct AtomicOutputFile {
    target: PathBuf,
    #[cfg(unix)]
    parent_fd: std::os::fd::OwnedFd,
    #[cfg(unix)]
    target_c_name: std::ffi::CString,
    #[cfg(unix)]
    temp_c_name: std::ffi::CString,
    #[cfg(unix)]
    staging_handle: File,
    #[cfg(any(not(unix), test))]
    temp_path: PathBuf,
    file: Option<BufWriter<File>>,
    committed: bool,
}

impl AtomicOutputFile {
    #[cfg(unix)]
    fn create(target: &Path) -> CliResult<Self> {
        use std::{
            ffi::CString,
            os::{
                fd::{AsRawFd, FromRawFd, OwnedFd},
                unix::ffi::OsStrExt,
            },
        };

        if target.as_os_str().is_empty() || target.as_os_str().as_bytes().contains(&0) {
            return Err(CliError::command_usage(
                "invalid --output path: must be non-empty without NUL bytes",
            )
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        reject_lexical_output_in_repository_storage(target)?;

        let Some(file_name) = target.file_name() else {
            return Err(CliError::fatal(format!(
                "output path '{}' is not a regular file",
                target.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        };
        let target_c_name = CString::new(file_name.as_bytes()).map_err(|_| {
            CliError::command_usage("invalid --output path: must be non-empty without NUL bytes")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;

        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let parent_c = CString::new(parent.as_os_str().as_bytes()).map_err(|_| {
            CliError::command_usage("invalid --output path: must be non-empty without NUL bytes")
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        // Pin the destination parent directory ONCE so staging, validation,
        // rename, and error cleanup all operate relative to this exact fd.
        // SAFETY: `parent_c` is a valid NUL-terminated path string.
        let raw_parent_fd = unsafe {
            libc::open(
                parent_c.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        };
        if raw_parent_fd < 0 {
            let err = io::Error::last_os_error();
            return Err(CliError::fatal(format!(
                "failed to create output file '{}': {err}",
                target.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        // SAFETY: `raw_parent_fd >= 0` is a newly opened directory descriptor.
        let parent_fd = unsafe { OwnedFd::from_raw_fd(raw_parent_fd) };

        reject_pinned_dir_in_repository_storage(&parent_fd, target)?;
        let _existing_mode = validate_pinned_target_entry(&parent_fd, &target_c_name, target)?;

        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp_name = format!(".libra-archive-tmp-{pid}-{seq}.tmp");
            let temp_c_name = CString::new(temp_name.as_bytes()).map_err(|_| {
                CliError::fatal("internal error: invalid archive staging filename")
                    .with_stable_code(StableErrorCode::InternalInvariant)
            })?;

            // Create the sibling staging file directly inside `parent_fd` with
            // owner-only `0600` permissions and `O_EXCL | O_NOFOLLOW`.
            // SAFETY: `parent_fd` is a live open directory fd and `temp_c_name`
            // is a valid NUL-terminated filename without slashes.
            let raw_fd = unsafe {
                libc::openat(
                    parent_fd.as_raw_fd(),
                    temp_c_name.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_CLOEXEC,
                    0o600 as libc::c_uint,
                )
            };
            if raw_fd < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::AlreadyExists {
                    continue;
                }
                return Err(CliError::fatal(format!(
                    "failed to create output file '{}': {err}",
                    target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed));
            }
            // SAFETY: `raw_fd >= 0` is a freshly opened regular file descriptor.
            let file = File::from(unsafe { OwnedFd::from_raw_fd(raw_fd) });
            let staging_handle = match file.try_clone() {
                Ok(h) => h,
                Err(err) => {
                    drop(file);
                    // SAFETY: `parent_fd` and `temp_c_name` are valid.
                    unsafe {
                        libc::unlinkat(parent_fd.as_raw_fd(), temp_c_name.as_ptr(), 0);
                    }
                    return Err(CliError::fatal(format!(
                        "failed to clone staging handle for '{}': {err}",
                        target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            };
            return Ok(Self {
                target: target.to_path_buf(),
                parent_fd,
                target_c_name,
                temp_c_name,
                staging_handle,
                #[cfg(test)]
                temp_path: parent.join(temp_name),
                file: Some(BufWriter::new(file)),
                committed: false,
            });
        }

        Err(CliError::fatal(format!(
            "failed to allocate staging file for '{}'",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed))
    }

    #[cfg(not(unix))]
    fn create(target: &Path) -> CliResult<Self> {
        validate_output_target(target)?;

        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };

        let pid = std::process::id();
        for _ in 0..64 {
            let seq = TEMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
            let temp_name = format!(".libra-archive-tmp-{pid}-{seq}.tmp");
            let temp_path = parent.join(temp_name);

            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);

            match opts.open(&temp_path) {
                Ok(file) => {
                    return Ok(Self {
                        target: target.to_path_buf(),
                        temp_path,
                        file: Some(BufWriter::new(file)),
                        committed: false,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => {
                    return Err(CliError::fatal(format!(
                        "failed to create output file '{}': {err}",
                        target.display()
                    ))
                    .with_stable_code(StableErrorCode::IoWriteFailed));
                }
            }
        }

        Err(CliError::fatal(format!(
            "failed to allocate staging file for '{}'",
            target.display()
        ))
        .with_stable_code(StableErrorCode::IoWriteFailed))
    }

    fn take_writer(&mut self) -> CliResult<BufWriter<File>> {
        self.file.take().ok_or_else(|| {
            CliError::fatal("internal error: staging output writer already consumed")
                .with_stable_code(StableErrorCode::InternalInvariant)
        })
    }

    #[cfg(unix)]
    fn commit(mut self) -> CliResult<()> {
        use std::os::{fd::AsRawFd, unix::fs::PermissionsExt};

        // Re-validate the pinned directory and target entry immediately before
        // `renameat` on the same pinned directory fd (zero path re-resolution).
        reject_pinned_dir_in_repository_storage(&self.parent_fd, &self.target)?;
        let existing_mode =
            validate_pinned_target_entry(&self.parent_fd, &self.target_c_name, &self.target)?;
        let final_mode = existing_mode.unwrap_or_else(default_new_archive_file_mode);
        self.staging_handle
            .set_permissions(std::fs::Permissions::from_mode(final_mode))
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to set permissions on output file '{}': {error}",
                    self.target.display()
                ))
                .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;

        // SAFETY: `self.parent_fd` is an open directory fd, and both CStrings
        // are valid NUL-terminated filenames within that directory.
        let rc = unsafe {
            libc::renameat(
                self.parent_fd.as_raw_fd(),
                self.temp_c_name.as_ptr(),
                self.parent_fd.as_raw_fd(),
                self.target_c_name.as_ptr(),
            )
        };
        if rc != 0 {
            let error = io::Error::last_os_error();
            return Err(CliError::fatal(format!(
                "failed to finalize output file '{}': {error}",
                self.target.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        self.committed = true;
        Ok(())
    }

    #[cfg(not(unix))]
    fn commit(mut self) -> CliResult<()> {
        validate_output_target(&self.target)?;
        std::fs::rename(&self.temp_path, &self.target).map_err(|error| {
            CliError::fatal(format!(
                "failed to finalize output file '{}': {error}",
                self.target.display()
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicOutputFile {
    fn drop(&mut self) {
        self.file.take();
        if !self.committed {
            #[cfg(unix)]
            {
                use std::os::fd::AsRawFd;
                // SAFETY: `self.parent_fd` is live until after `drop` finishes,
                // and `self.temp_c_name` is a valid NUL-terminated filename.
                unsafe {
                    libc::unlinkat(self.parent_fd.as_raw_fd(), self.temp_c_name.as_ptr(), 0);
                }
            }
            #[cfg(not(unix))]
            {
                let _ = std::fs::remove_file(&self.temp_path);
            }
        }
    }
}

/// Write an archive stream of any supported format into a generic streaming
/// writer (used for stdout and unit-test writer error injection).
fn write_archive_to_stream<W: Write>(
    format: ArchiveFormat,
    entries: &[ArchiveEntry],
    writer: W,
    level: Option<u32>,
    mtime: i64,
    commit_id: Option<ObjectHash>,
    _empty_origin: EmptyArchiveOrigin,
) -> CliResult<()> {
    match format {
        ArchiveFormat::Tar => write_tar_output_with_origin(entries, None, writer, mtime, commit_id),
        ArchiveFormat::TarGz => {
            write_tar_gz_archive_with_origin(entries, None, writer, level, mtime, commit_id)
        }
        ArchiveFormat::TarBz2 => {
            write_tar_bz2_archive_with_origin(entries, None, writer, level, mtime, commit_id)
        }
        ArchiveFormat::Zip => {
            let buffer = BoundedMemoryWriter::new(MAX_STDOUT_ZIP_BYTES);
            let buffer =
                write_zip_archive_with_origin(entries, None, buffer, level, mtime, commit_id)?;
            let mut writer = writer;
            writer.write_all(&buffer.into_inner()).map_err(|error| {
                CliError::fatal(format!("failed to write zip output: {error}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            flush_archive_writer(writer, "zip")
        }
    }
}

/// Parameters governing how an assembled archive entry list is emitted.
struct ArchiveWriteSpec<'a> {
    format: ArchiveFormat,
    output: Option<&'a Path>,
    level: Option<u32>,
    mtime: i64,
    commit_id: Option<ObjectHash>,
    empty_origin: EmptyArchiveOrigin,
    verbose: bool,
}

/// Create an archive from entries, routing explicitly by `empty_origin` and
/// writing either atomically to a file or directly to stdout (ADR-AR-02).
fn create_archive(entries: &[ArchiveEntry], spec: &ArchiveWriteSpec<'_>) -> CliResult<()> {
    // Prepare the staged output file before emitting verbose lines so invalid
    // destinations fail cleanly without partial stderr progress.
    let mut staged = match spec.output {
        Some(path) => Some(AtomicOutputFile::create(path)?),
        None => None,
    };

    if spec.verbose {
        emit_verbose_entries(entries)?;
    }

    match staged.as_mut() {
        Some(atomic) => {
            let writer = atomic.take_writer()?;
            match spec.format {
                ArchiveFormat::Tar => {
                    write_tar_output_with_origin(entries, None, writer, spec.mtime, spec.commit_id)?
                }
                ArchiveFormat::TarGz => write_tar_gz_archive_with_origin(
                    entries,
                    None,
                    writer,
                    spec.level,
                    spec.mtime,
                    spec.commit_id,
                )?,
                ArchiveFormat::TarBz2 => write_tar_bz2_archive_with_origin(
                    entries,
                    None,
                    writer,
                    spec.level,
                    spec.mtime,
                    spec.commit_id,
                )?,
                ArchiveFormat::Zip => {
                    let writer = write_zip_archive_with_origin(
                        entries,
                        None,
                        writer,
                        spec.level,
                        spec.mtime,
                        spec.commit_id,
                    )?;
                    flush_archive_writer(writer, "zip")?;
                }
            }
            if let Some(atomic) = staged.take() {
                atomic.commit()?;
            }
            Ok(())
        }
        None => {
            let stdout = io::stdout();
            write_archive_to_stream(
                spec.format,
                entries,
                stdout,
                spec.level,
                spec.mtime,
                spec.commit_id,
                spec.empty_origin,
            )
        }
    }
}

/// Emit verbose paths to stderr in exact archive order, appending `/` to
/// explicit directory entries (AR-07).
fn emit_verbose_entries(entries: &[ArchiveEntry]) -> CliResult<()> {
    let mut stderr = io::stderr();
    for entry in entries {
        let display_path = if entry.mode == TreeItemMode::Tree {
            ensure_trailing_slash(&entry.path)
        } else {
            entry.path.clone()
        };
        let bytes = os_str_bytes(display_path.as_os_str());
        let write_result = match bytes {
            Some(raw) => stderr.write_all(raw).and_then(|()| stderr.write_all(b"\n")),
            None => writeln!(stderr, "{}", display_path.display()),
        };
        write_result.map_err(|error| {
            CliError::fatal(format!("failed to write verbose archive listing: {error}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    Ok(())
}

/// Validate `--remote` and `--exec` options, returning `true` when `--remote=.`
/// is active (AR-10).
fn validate_remote_options(
    args: &ArchiveArgs,
    has_add_file: bool,
    has_add_virtual_file: bool,
) -> CliResult<bool> {
    if args.exec.is_some() {
        return Err(CliError::fatal("--exec archive transport is not supported")
            .with_stable_code(StableErrorCode::Unsupported)
            .with_hint("fetch the commit locally and run 'libra archive <tree-ish>'"));
    }

    let Some(remote) = args.remote.as_deref() else {
        return Ok(false);
    };

    if remote.is_empty() {
        return Err(
            CliError::command_usage("option '--remote' requires a non-empty value")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if remote != "." {
        return Err(CliError::fatal(format!(
            "unsupported --remote '{remote}': only the current repository remote '.' is supported"
        ))
        .with_stable_code(StableErrorCode::Unsupported)
        .with_hint(
            "fetch the commit locally and run 'libra archive <tree-ish>' or use '--remote=.' for the current repository",
        ));
    }

    if has_add_file {
        return Err(
            CliError::command_usage("option '--add-file' cannot be used with '--remote'")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }
    if has_add_virtual_file {
        return Err(CliError::command_usage(
            "option '--add-virtual-file' cannot be used with '--remote'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    Ok(true)
}

/// Execute `libra archive --list` (or `--remote=. --list`) with strict
/// validation before writing any bytes to stdout (AR-08, AR-09, AR-10, AR-18, AR-19).
async fn execute_list(
    args: &ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
    is_remote: bool,
) -> CliResult<()> {
    if let Some(extra) = args
        .treeish
        .as_deref()
        .or_else(|| args.paths.first().map(OsString::as_os_str))
    {
        return Err(CliError::command_usage(format!(
            "extra command line parameter '{}'",
            Path::new(extra).display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }
    let has_level = projection.map_or(args.compression_level.is_some(), |p| {
        p.has_compression_level_flag
    });
    if has_level {
        return Err(CliError::command_usage(
            "extra command line parameter: compression level options cannot be used with '--list'",
        )
        .with_stable_code(StableErrorCode::CliInvalidArguments));
    }

    let formats = list_archive_formats(is_remote).await?;
    let mut payload = String::new();
    for fmt in formats {
        payload.push_str(&fmt);
        payload.push('\n');
    }

    let mut stdout = io::stdout();
    stdout.write_all(payload.as_bytes()).map_err(|error| {
        CliError::fatal(format!("failed to write format list: {error}"))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    flush_archive_writer(stdout, "format list")
}

/// Build the ordered list of extra-file events (`--add-file` /
/// `--add-virtual-file`) and the final active tree prefix from either the
/// authoritative `ArchiveArgvProjection` or direct `ArchiveArgs` fallback.
fn resolve_ordered_inputs(
    args: &ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
) -> CliResult<(Vec<ArchiveOrderedEvent>, Option<PathBuf>, Option<u32>)> {
    if let Some(proj) = projection {
        // Validate every `--prefix` seen in argv fail-closed, even if a later
        // `--prefix` overrides or clears it.
        for event in &proj.events {
            if let ArchiveOrderedEvent::Prefix(raw) = event {
                validate_prefix_os(Some(raw.as_os_str()))?;
            }
        }
        let final_prefix = validate_prefix_os(proj.final_tree_prefix.as_deref())?
            .filter(|p| !p.as_os_str().is_empty());
        let level = proj.compression_level.or(args.compression_level);
        return Ok((proj.events.clone(), final_prefix, level));
    }

    // Programmatic fallback when invoked outside CLI argv projection.
    let mut events = Vec::new();
    let mut active_prefix: Option<OsString> = None;
    for raw in &args.prefix {
        validate_prefix_os(Some(raw.as_os_str()))?;
        events.push(ArchiveOrderedEvent::Prefix(raw.clone()));
        active_prefix = if raw.is_empty() {
            None
        } else {
            Some(raw.clone())
        };
    }
    for path in &args.add_file {
        events.push(ArchiveOrderedEvent::AddFile {
            path: path.clone(),
            prefix: active_prefix.clone(),
        });
    }
    for spec in &args.add_virtual_file {
        events.push(ArchiveOrderedEvent::AddVirtualFile {
            spec: spec.clone(),
            prefix: active_prefix.clone(),
        });
    }
    let final_prefix =
        validate_prefix_os(active_prefix.as_deref())?.filter(|p| !p.as_os_str().is_empty());
    Ok((events, final_prefix, args.compression_level))
}

/// # Side Effects
///
/// Reads commit, tree, and blob objects from the local object store. Writes
/// archive bytes to stdout or atomically to the requested output file.
/// `--list` reads only repository-local configuration strictly read-only and
/// never creates a repository or touches global/system configuration DBs.
///
/// # Errors
///
/// Returns `CliInvalidArguments` for unsupported formats, unsafe prefixes,
/// invalid `--add-file`/`--add-virtual-file` paths, invalid dates, invalid
/// filter config, or extra `--list` parameters.
/// Returns `CliInvalidTarget` when the tree-ish cannot be resolved, points to
/// a non-tree object, pathspecs match nothing, or `--remote=.` targets an
/// unreachable object without `uploadarchive.allowUnreachable=true`.
/// Returns `Unsupported` for `--exec` or non-`.` `--remote`.
/// Returns `RepoCorrupt` when referenced commit or tree objects cannot be read.
/// Returns `IoReadFailed` / `IoWriteFailed` on read or archive write errors.
pub(crate) async fn execute_safe_with_projection(
    args: ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
    _output: &OutputConfig,
) -> CliResult<()> {
    let has_add_file = !args.add_file.is_empty()
        || projection.is_some_and(|p| {
            p.events
                .iter()
                .any(|e| matches!(e, ArchiveOrderedEvent::AddFile { .. }))
        });
    let has_add_virtual_file = !args.add_virtual_file.is_empty()
        || projection.is_some_and(|p| {
            p.events
                .iter()
                .any(|e| matches!(e, ArchiveOrderedEvent::AddVirtualFile { .. }))
        });

    let is_remote = validate_remote_options(&args, has_add_file, has_add_virtual_file)?;

    if args.list {
        return execute_list(&args, projection, is_remote).await;
    }

    let format = resolve_format(&args)?;
    let (events, final_tree_prefix, compression_level) = resolve_ordered_inputs(&args, projection)?;

    let treeish_str = match args.treeish.as_deref() {
        Some(raw) => raw.to_str().ok_or_else(|| {
            CliError::command_usage(format!(
                "invalid archive tree-ish '{}': must be valid UTF-8",
                Path::new(raw).display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?,
        None => "HEAD",
    };

    let utf8_pathspecs = decode_utf8_pathspecs(&args.paths)?;

    let target = resolve_archive_target(treeish_str).await?;

    if is_remote {
        ensure_remote_target_reachable(
            treeish_str,
            target.reachability_oid,
            target.reachability_type,
        )
        .await?;
    }

    let mtime = match args.mtime.as_deref() {
        Some(spec) => parse_date(spec).map_err(|error| {
            CliError::command_usage(format!("invalid --mtime value '{spec}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?,
        None => target.origin.default_mtime(),
    };

    let mut raw_leaves = Vec::new();
    let mut tree_dirs = Vec::new();
    collect_tree_items(
        &target.tree,
        Path::new(""),
        0,
        &mut raw_leaves,
        &mut tree_dirs,
    )?;

    let attribute_sources = if args.worktree_attributes {
        collect_worktree_attribute_sources()?
    } else {
        collect_tree_attribute_sources(&raw_leaves)?
    };
    let export_ignore = ExportIgnoreMatcher::from_sources(&attribute_sources);

    let matched_leaves =
        filter_entries_by_pathspecs_with_dirs(raw_leaves, &tree_dirs, &utf8_pathspecs)?;
    let had_matched_leaves = !matched_leaves.is_empty();
    let surviving_leaves = filter_export_ignored_entries(matched_leaves, &export_ignore);

    // Build extra entries (`--add-file` / `--add-virtual-file`) in exact argv
    // order, each carrying the `--prefix` active at its argv position and
    // bounded by `MAX_TOTAL_EXTRA_ARCHIVE_BYTES`.
    let extra_entries = collect_extra_entries_with_budget(
        &events,
        Path::new("."),
        MAX_ADD_FILE_BYTES,
        MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
    )?;

    // Assemble final entries using the on-demand ancestor directory queue
    // (ADR-AR-03-dir): directories are emitted ONLY when at least one
    // surviving descendant is emitted (or for an explicit non-empty `--prefix`
    // on an otherwise empty archive).
    let mut entries: Vec<ArchiveEntry> = Vec::new();
    let mut emitted_dirs: HashSet<PathBuf> = HashSet::new();

    for leaf in surviving_leaves {
        let full_path = apply_prefix(final_tree_prefix.as_deref(), &leaf.path);
        emit_ancestor_directories(&full_path, &mut emitted_dirs, &mut entries)?;
        if entries.len() >= MAX_ARCHIVE_ENTRIES {
            return Err(CliError::fatal(format!(
                "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        entries.push(ArchiveEntry {
            path: full_path,
            source: leaf.source,
            mode: leaf.mode,
        });
    }

    for extra in extra_entries {
        if entries.len() >= MAX_ARCHIVE_ENTRIES {
            return Err(CliError::fatal(format!(
                "archive exceeds maximum entry count ({MAX_ARCHIVE_ENTRIES})"
            ))
            .with_stable_code(StableErrorCode::IoWriteFailed));
        }
        entries.push(extra);
    }

    // Explicit non-empty `--prefix` on an otherwise empty archive emits the
    // prefix directory entry (AR-12/AC1..3, AR-13/AC3..5, AR-07/AC5).
    if entries.is_empty()
        && let Some(prefix_dir) = final_tree_prefix.as_deref()
        && !prefix_dir.as_os_str().is_empty()
    {
        emit_directory_chain(prefix_dir, &mut emitted_dirs, &mut entries)?;
    }

    let empty_origin = if !entries.is_empty() {
        EmptyArchiveOrigin::NonEmpty
    } else if had_matched_leaves {
        EmptyArchiveOrigin::ExportIgnoredAll
    } else {
        EmptyArchiveOrigin::ResolvedEmptyTree
    };

    debug_assert!(entries.iter().all(entry_has_archive_metadata));

    let output_path = args.output.as_deref().map(Path::new);
    create_archive(
        &entries,
        &ArchiveWriteSpec {
            format,
            output: output_path,
            level: compression_level,
            mtime,
            commit_id: target.origin.commit_id(),
            empty_origin,
            verbose: args.verbose,
        },
    )
}

/// Public entry point preserving the original signature for programmatic callers.
pub async fn execute_safe(args: ArchiveArgs, output: &OutputConfig) -> CliResult<()> {
    execute_safe_with_projection(args, None, output).await
}

#[cfg(test)]
mod tests {

    use git_internal::internal::object::tree::TreeItem;
    use serial_test::serial;
    use tempfile::tempdir;

    use super::*;
    use crate::utils::test::{ChangeDirGuard, setup_with_new_libra_in};

    fn validate_prefix(prefix: Option<&str>) -> Result<Option<PathBuf>, CliError> {
        validate_prefix_os(prefix.map(OsStr::new))
    }

    fn filter_entries_by_pathspecs(
        entries: Vec<ArchiveEntry>,
        pathspecs: &[String],
    ) -> Result<Vec<ArchiveEntry>, CliError> {
        filter_entries_by_pathspecs_with_dirs(entries, &[], pathspecs)
    }

    #[test]
    fn archive_format_accepts_supported_names() {
        assert_eq!(
            ArchiveFormat::parse_strict("tar").unwrap(),
            ArchiveFormat::Tar
        );
        assert_eq!(
            ArchiveFormat::parse_strict("tar.gz").unwrap(),
            ArchiveFormat::TarGz
        );
        assert_eq!(
            ArchiveFormat::parse_strict("tgz").unwrap(),
            ArchiveFormat::TarGz
        );
        assert_eq!(
            ArchiveFormat::parse_strict("tar.bz2").unwrap(),
            ArchiveFormat::TarBz2
        );
        assert_eq!(
            ArchiveFormat::parse_strict("tbz2").unwrap(),
            ArchiveFormat::TarBz2
        );
        assert_eq!(
            ArchiveFormat::parse_strict("tbz").unwrap(),
            ArchiveFormat::TarBz2
        );
        assert_eq!(
            ArchiveFormat::parse_strict("zip").unwrap(),
            ArchiveFormat::Zip
        );
    }

    #[test]
    fn archive_format_rejects_unknown_names() {
        let err = ArchiveFormat::parse_strict("rar").unwrap_err();

        assert!(err.contains("unknown archive format"));
        assert!(err.contains("tar.gz"));
        assert!(ArchiveFormat::parse_strict("").is_err());
    }

    #[test]
    fn validate_prefix_accepts_safe_relative_paths() {
        assert_eq!(validate_prefix(None).unwrap(), None);
        assert_eq!(
            validate_prefix(Some("release/")).unwrap(),
            Some(PathBuf::from("release/"))
        );
        assert_eq!(
            validate_prefix(Some("nested/release")).unwrap(),
            Some(PathBuf::from("nested/release"))
        );
        assert_eq!(validate_prefix(Some("")).unwrap(), Some(PathBuf::new()));
    }

    #[test]
    fn validate_prefix_rejects_archive_slip_paths() {
        assert!(validate_prefix(Some("../release")).is_err());
        assert!(validate_prefix(Some("release/../other")).is_err());
        assert!(validate_prefix(Some("/tmp/release")).is_err());
    }

    #[test]
    fn validate_pathspec_accepts_safe_relative_paths() {
        assert_eq!(
            validate_pathspec("README.md").unwrap(),
            PathBuf::from("README.md")
        );
        assert_eq!(validate_pathspec("src/").unwrap(), PathBuf::from("src/"));
    }

    #[test]
    fn validate_pathspec_rejects_archive_slip_paths() {
        assert!(validate_pathspec("").is_err());
        assert!(validate_pathspec("../README.md").is_err());
        assert!(validate_pathspec("/tmp/README.md").is_err());
        assert!(validate_pathspec("src/../README.md").is_err());
    }

    #[test]
    fn apply_prefix_prepends_relative_prefix() {
        assert_eq!(
            apply_prefix(Some(Path::new("release")), Path::new("src/lib.rs")),
            PathBuf::from("release/src/lib.rs")
        );
        assert_eq!(
            apply_prefix(None, Path::new("src/lib.rs")),
            PathBuf::from("src/lib.rs")
        );
    }

    #[test]
    fn validate_tree_entry_name_rejects_unsafe_names() {
        assert!(validate_tree_entry_name("README.md").is_ok());
        assert!(validate_tree_entry_name("你好.txt").is_ok());

        for name in [
            "",
            ".",
            "..",
            "../payload",
            "/tmp/payload",
            "nested/file.txt",
        ] {
            let err = validate_tree_entry_name(name).expect_err("unsafe tree entry should fail");
            assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        }
    }

    #[test]
    fn collect_tree_entries_keeps_blob_metadata() {
        let hash = crate::internal::object_format::parse_repo_oid(
            "8ab686eafeb1f44702738c8b0f24f2567c36da6d",
        )
        .expect("valid hash");
        let tree = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Blob, hash, "README.md".to_string()),
            TreeItem::new(TreeItemMode::BlobExecutable, hash, "script.sh".to_string()),
        ])
        .expect("valid test tree");
        let mut entries = Vec::new();
        let mut dirs = Vec::new();

        collect_tree_items(&tree, Path::new("docs"), 0, &mut entries, &mut dirs)
            .expect("collect entries");

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].path, PathBuf::from("docs/README.md"));
        assert!(
            matches!(&entries[0].source, ArchiveSource::Blob(h) if *h == hash),
            "tree entries should carry their blob hash"
        );
        assert_eq!(entries[0].mode, TreeItemMode::Blob);
        assert_eq!(entries[1].path, PathBuf::from("docs/script.sh"));
        assert_eq!(entries[1].mode, TreeItemMode::BlobExecutable);
    }

    #[test]
    fn collect_tree_entries_skips_gitlinks() {
        let hash = crate::internal::object_format::parse_repo_oid(
            "8ab686eafeb1f44702738c8b0f24f2567c36da6d",
        )
        .expect("valid hash");
        let tree = Tree::from_tree_items(vec![
            TreeItem::new(TreeItemMode::Commit, hash, "submodule".to_string()),
            TreeItem::new(TreeItemMode::Blob, hash, "README.md".to_string()),
        ])
        .expect("valid test tree");
        let mut entries = Vec::new();
        let mut dirs = Vec::new();

        collect_tree_items(&tree, Path::new(""), 0, &mut entries, &mut dirs)
            .expect("collect entries");

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].path, PathBuf::from("README.md"));
    }

    #[test]
    #[serial(cwd)]
    fn filter_entries_by_pathspecs_keeps_matching_files_and_dirs() {
        let repo = tempdir().expect("failed to create archive pathspec repository");
        tokio::runtime::Runtime::new()
            .expect("failed to create test runtime")
            .block_on(setup_with_new_libra_in(repo.path()));
        let _cwd = ChangeDirGuard::new(repo.path());

        let hash = crate::internal::object_format::parse_repo_oid(
            "8ab686eafeb1f44702738c8b0f24f2567c36da6d",
        )
        .expect("valid hash");
        let entries = vec![
            ArchiveEntry {
                path: PathBuf::from("README.md"),
                source: ArchiveSource::Blob(hash),
                mode: TreeItemMode::Blob,
            },
            ArchiveEntry {
                path: PathBuf::from("src/main.rs"),
                source: ArchiveSource::Blob(hash),
                mode: TreeItemMode::Blob,
            },
            ArchiveEntry {
                path: PathBuf::from("src/lib.rs"),
                source: ArchiveSource::Blob(hash),
                mode: TreeItemMode::Blob,
            },
        ];

        let filtered = filter_entries_by_pathspecs(entries, &["src".to_string()])
            .expect("src pathspec should match");

        assert_eq!(filtered.len(), 2);
        assert!(filtered.iter().all(|entry| entry.path.starts_with("src")));
    }

    /// FIX-AD-01: `archive` pathspecs match through the shared pathspec engine —
    /// wildcards and `:(literal)` behave like Git, plain names still prefix-match.
    #[test]
    #[serial(cwd)]
    fn filter_entries_by_pathspecs_supports_wildcards_and_magic() {
        let repo = tempdir().expect("failed to create archive pathspec repository");
        tokio::runtime::Runtime::new()
            .expect("failed to create test runtime")
            .block_on(setup_with_new_libra_in(repo.path()));
        let _cwd = ChangeDirGuard::new(repo.path());

        let hash = crate::internal::object_format::parse_repo_oid(
            "8ab686eafeb1f44702738c8b0f24f2567c36da6d",
        )
        .expect("valid hash");
        let entry = |path: &str| ArchiveEntry {
            path: PathBuf::from(path),
            source: ArchiveSource::Blob(hash),
            mode: TreeItemMode::Blob,
        };

        let filtered = filter_entries_by_pathspecs(
            vec![entry("*.txt"), entry("a.txt"), entry("b.md")],
            &["*.txt".to_string()],
        )
        .expect("glob pathspec");
        let names: Vec<&str> = filtered.iter().map(|e| e.path.to_str().unwrap()).collect();
        assert_eq!(names, vec!["*.txt", "a.txt"]);

        let filtered = filter_entries_by_pathspecs(
            vec![entry("*.txt"), entry("a.txt")],
            &[":(literal)*.txt".to_string()],
        )
        .expect("literal magic");
        let names: Vec<&str> = filtered.iter().map(|e| e.path.to_str().unwrap()).collect();
        assert_eq!(names, vec!["*.txt"]);
    }

    #[test]
    #[serial(cwd)]
    fn archive_pathspec_set_works_outside_a_libra_repository() {
        let outside = tempdir().expect("temporary non-repository directory");
        let _cwd = ChangeDirGuard::new(outside.path());

        let set = archive_pathspec_set(&["src".to_string()])
            .expect("archive pathspec parsing must not require repository discovery");
        assert!(set.matches_path("src/main.rs"));
    }

    #[test]
    fn tar_helpers_map_supported_file_modes() {
        assert_eq!(tar_entry_mode(&TreeItemMode::Blob), 0o644);
        assert_eq!(tar_entry_mode(&TreeItemMode::BlobExecutable), 0o755);
        assert_eq!(tar_entry_mode(&TreeItemMode::Tree), 0o755);
        assert_eq!(tar_entry_type(&TreeItemMode::Blob), tar::EntryType::Regular);
        assert_eq!(tar_entry_type(&TreeItemMode::Link), tar::EntryType::Symlink);
        assert_eq!(
            tar_entry_type(&TreeItemMode::Tree),
            tar::EntryType::Directory
        );
    }

    #[test]
    fn write_tar_archive_accepts_empty_entries_for_writer_helper() {
        let mut buf = Vec::new();

        write_tar_archive(&[], None, &mut buf, 0).expect("empty tar should finalize");

        assert!(!buf.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn write_tar_archive_preserves_non_utf8_symlink_target_bytes() {
        let mut target = vec![0xff];
        target.extend_from_slice(b"//./");
        target.extend(std::iter::repeat_n(b'x', 120));
        assert!(target.len() > 100);
        let entries = [ArchiveEntry {
            path: PathBuf::from("link"),
            source: ArchiveSource::Inline(target.clone()),
            mode: TreeItemMode::Link,
        }];
        let mut buf = Vec::new();

        write_tar_archive(&entries, None, &mut buf, 0).expect("write non-UTF-8 symlink target");
        assert_eq!(&buf[..b"././@LongLink".len()], b"././@LongLink");
        assert_eq!(buf[156], b'K');

        let mut archive = tar::Archive::new(buf.as_slice());
        let mut entries = archive.entries().expect("read symlink tar entries");
        let entry = entries
            .next()
            .expect("symlink tar should contain one entry")
            .expect("parse symlink tar entry");
        assert_eq!(entry.header().entry_type(), tar::EntryType::Symlink);
        assert_eq!(entry.size(), 0);
        assert_eq!(
            entry
                .link_name_bytes()
                .expect("read symlink target")
                .as_ref(),
            target.as_slice()
        );
        assert!(entries.next().is_none());
    }

    #[test]
    fn write_tar_gz_archive_accepts_empty_entries() {
        let mut buf = Vec::new();

        write_tar_gz_archive(&[], None, &mut buf, None, 0).expect("empty tar.gz should finalize");

        assert!(buf.starts_with(&[0x1f, 0x8b]));
    }

    #[test]
    fn write_tar_bz2_archive_accepts_empty_entries() {
        let mut buf = Vec::new();

        write_tar_bz2_archive(&[], None, &mut buf, None, 0).expect("empty tar.bz2 should finalize");

        assert!(buf.starts_with(b"BZh"));
    }

    #[test]
    fn zip_unix_mode_maps_supported_file_modes() {
        assert_eq!(zip_unix_mode(&TreeItemMode::Blob), 0o100644);
        assert_eq!(zip_unix_mode(&TreeItemMode::BlobExecutable), 0o100755);
        assert_eq!(zip_unix_mode(&TreeItemMode::Link), 0o120000);
        assert_eq!(zip_unix_mode(&TreeItemMode::Tree), 0o040755);
    }

    #[test]
    fn archive_issue1059_long_name_write_error_is_propagated() {
        #[derive(Debug)]
        struct FailingWriter;

        impl Write for FailingWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::other("injected long-name writer failure"))
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let archive_path = "long/".to_owned() + &"p".repeat(120) + "/file.txt";
        let entries = [ArchiveEntry {
            path: PathBuf::from(&archive_path),
            source: ArchiveSource::Inline(b"content".to_vec()),
            mode: TreeItemMode::Blob,
        }];

        let error = write_tar_archive(&entries, None, FailingWriter, 0)
            .expect_err("the injected writer failure must be returned");

        assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
        let message = error.to_string();
        assert!(message.contains(&archive_path), "{message}");
        assert!(
            message.contains("injected long-name writer failure"),
            "{message}"
        );
    }

    #[test]
    fn archive_issue1059_nul_symlink_target_is_rejected_before_write() {
        for mut target in [b"bad\0target".to_vec(), vec![b'x'; 120]] {
            if target.len() > 100 {
                target.push(0);
            }
            let mut buf = Vec::new();
            let mut builder = tar::Builder::new(&mut buf);
            let mut header = tar::Header::new_gnu();
            header.set_size(0);
            header.set_entry_type(tar::EntryType::Symlink);

            let error = append_tar_symlink(
                &mut builder,
                &mut header,
                Path::new("link"),
                target.as_slice(),
            )
            .expect_err("NUL in a symlink target must be rejected");
            assert_eq!(error.kind(), io::ErrorKind::Other);
            assert!(builder.get_ref().is_empty());
        }
    }

    #[test]
    fn archive_issue1059_flush_error_is_propagated() {
        #[derive(Debug)]
        struct FlushFailWriter;

        impl Write for FlushFailWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::other("injected deferred flush failure"))
            }
        }

        let entries = [ArchiveEntry {
            path: PathBuf::from("long/".to_owned() + &"p".repeat(120) + "/file.txt"),
            source: ArchiveSource::Inline(b"content".to_vec()),
            mode: TreeItemMode::Blob,
        }];
        let error = write_tar_output(&entries, None, FlushFailWriter, 0)
            .expect_err("the deferred flush failure must be returned");

        assert_eq!(error.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(
            error
                .to_string()
                .contains("injected deferred flush failure")
        );
    }

    #[test]
    fn archive_issue1059_compressed_finalize_errors_are_propagated() {
        #[derive(Debug)]
        struct RecordingWriter(std::rc::Rc<std::cell::RefCell<Vec<usize>>>);

        impl Write for RecordingWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.borrow_mut().push(buf.len());
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        #[derive(Debug)]
        struct FailOnCallWriter(usize);

        impl Write for FailOnCallWriter {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.0 == 0 {
                    return Err(io::Error::other("injected compressor trailer failure"));
                }
                self.0 -= 1;
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        let entries = [ArchiveEntry {
            path: PathBuf::from("long/".to_owned() + &"p".repeat(120) + "/file.txt"),
            source: ArchiveSource::Inline(b"content".to_vec()),
            mode: TreeItemMode::Blob,
        }];

        let gzip_calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        write_tar_gz_archive(&entries, None, RecordingWriter(gzip_calls.clone()), None, 0)
            .expect("record gzip write calls");
        let gzip_error = write_tar_gz_archive(
            &entries,
            None,
            FailOnCallWriter(gzip_calls.borrow().len() - 1),
            None,
            0,
        )
        .expect_err("gzip trailer failure must be returned");
        assert_eq!(gzip_error.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(
            gzip_error
                .to_string()
                .contains("failed to finalize tar.gz archive")
        );

        let bzip2_calls = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        write_tar_bz2_archive(
            &entries,
            None,
            RecordingWriter(bzip2_calls.clone()),
            None,
            0,
        )
        .expect("record bzip2 write calls");
        let bzip2_error = write_tar_bz2_archive(
            &entries,
            None,
            FailOnCallWriter(bzip2_calls.borrow().len() - 1),
            None,
            0,
        )
        .expect_err("bzip2 trailer failure must be returned");
        assert_eq!(bzip2_error.stable_code(), StableErrorCode::IoWriteFailed);
        assert!(
            bzip2_error
                .to_string()
                .contains("failed to finalize tar.bz2 archive")
        );
    }

    #[test]
    fn write_zip_archive_accepts_empty_entries() {
        let mut buf = Cursor::new(Vec::new());

        write_zip_archive(&[], None, &mut buf, None, 0).expect("empty zip should finalize");

        assert!(buf.into_inner().starts_with(b"PK"));
    }

    // ── AR-15/AC1: Empty archive stdout write failure returns IoWriteFailed ──

    #[test]
    fn ar15_stdout_write_error() {
        struct BrokenPipeWriter;

        impl Write for BrokenPipeWriter {
            fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected stdout failure",
                ))
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "injected flush failure",
                ))
            }
        }

        let commit_oid = crate::internal::object_format::parse_repo_oid(
            "8ab686eafeb1f44702738c8b0f24f2567c36da6d",
        )
        .expect("valid hash");

        for (format, commit_id, origin) in [
            (
                ArchiveFormat::Tar,
                Some(commit_oid),
                EmptyArchiveOrigin::ResolvedEmptyTree,
            ),
            (
                ArchiveFormat::Tar,
                None,
                EmptyArchiveOrigin::ResolvedEmptyTree,
            ),
            (
                ArchiveFormat::TarGz,
                Some(commit_oid),
                EmptyArchiveOrigin::ExportIgnoredAll,
            ),
            (
                ArchiveFormat::TarBz2,
                None,
                EmptyArchiveOrigin::ResolvedEmptyTree,
            ),
            (
                ArchiveFormat::Zip,
                Some(commit_oid),
                EmptyArchiveOrigin::ResolvedEmptyTree,
            ),
        ] {
            let err = write_archive_to_stream(
                format,
                &[],
                BrokenPipeWriter,
                None,
                1_700_000_000,
                commit_id,
                origin,
            )
            .expect_err("empty archive write to failing stdout writer must error");
            assert_eq!(
                err.stable_code(),
                StableErrorCode::IoWriteFailed,
                "format={format:?} must return IoWriteFailed, got {err:?}"
            );
        }
    }

    // ── AR-04/AC1..AC7: Virtual file parser unit tests ──

    #[test]
    fn ar04_virtual_file_name() {
        let (path, _) = parse_virtual_file_spec_bytes(b"hello:world").expect("parse virtual file");
        assert_eq!(path, PathBuf::from("hello"));
    }

    #[test]
    fn ar04_virtual_file_content() {
        let (_, content) =
            parse_virtual_file_spec_bytes(b"hello:world").expect("parse virtual file");
        assert_eq!(content, b"world");
    }

    #[test]
    fn ar04_virtual_file_quoted_colon_path() {
        let (path, content) =
            parse_virtual_file_spec_bytes(br#""a:b:c":payload"#).expect("parse quoted colon path");
        assert_eq!(path, PathBuf::from("a:b:c"));
        assert_eq!(content, b"payload");
    }

    #[test]
    fn ar04_virtual_file_quoted_empty_content() {
        let (path, content) =
            parse_virtual_file_spec_bytes(br#""colon:name":"#).expect("parse quoted empty content");
        assert_eq!(path, PathBuf::from("colon:name"));
        assert!(content.is_empty());
    }

    #[test]
    fn ar04_virtual_file_requires_colon() {
        let err = parse_virtual_file_spec_bytes(b"no-colon-here")
            .expect_err("virtual file without colon must fail");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);

        let quoted_err = parse_virtual_file_spec_bytes(br#""quoted-no-colon""#)
            .expect_err("quoted virtual file without trailing colon must fail");
        assert_eq!(
            quoted_err.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
    }

    #[test]
    fn ar04_virtual_file_empty_name() {
        let err = parse_virtual_file_spec_bytes(b":content")
            .expect_err("empty unquoted virtual name must fail");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);

        let quoted_err = parse_virtual_file_spec_bytes(br#"":content"#)
            .expect_err("empty quoted virtual name must fail");
        assert_eq!(
            quoted_err.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
    }

    #[test]
    fn ar04_virtual_file_unclosed_quote() {
        let err = parse_virtual_file_spec_bytes(br#""unclosed:content"#)
            .expect_err("unclosed quote must fail");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);

        let trailing_escape = parse_virtual_file_spec_bytes(br#""trailing\"#)
            .expect_err("unclosed trailing escape must fail");
        assert_eq!(
            trailing_escape.stable_code(),
            StableErrorCode::CliInvalidArguments
        );
    }

    #[cfg(unix)]
    #[test]
    fn add_file_rejects_symlinked_parent_directory_and_preserves_non_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let base = tempdir().expect("create base dir");
        let outside = tempdir().expect("create outside dir");
        std::fs::write(outside.path().join("secret.txt"), b"outside secret\n")
            .expect("write outside secret");

        // Top-level symlinked directory pointing outside base.
        std::os::unix::fs::symlink(outside.path(), base.path().join("link"))
            .expect("create top-level dir symlink");
        let err = build_add_file_entry_os_with_budget(
            base.path(),
            OsStr::new("link/secret.txt"),
            MAX_ADD_FILE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
        )
        .err()
        .expect("symlinked parent directory must be rejected");
        assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        assert_eq!(err.exit_code(), 129);

        // Nested intermediate symlinked directory pointing outside base.
        std::fs::create_dir_all(base.path().join("real")).expect("create real subdir");
        std::os::unix::fs::symlink(outside.path(), base.path().join("real/escape"))
            .expect("create nested dir symlink");
        let nested_err = build_add_file_entry_os_with_budget(
            base.path(),
            OsStr::new("real/escape/secret.txt"),
            MAX_ADD_FILE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
        )
        .err()
        .expect("nested symlinked parent directory must be rejected");
        assert_eq!(
            nested_err.stable_code(),
            StableErrorCode::CliInvalidArguments
        );

        // Non-UTF-8 symlinked parent directory must also be rejected.
        let non_utf8_link = OsString::from_vec(b"sym-\xfa".to_vec());
        std::os::unix::fs::symlink(outside.path(), base.path().join(&non_utf8_link))
            .expect("create non-utf8 dir symlink");
        let non_utf8_escape_spec = OsString::from_vec(b"sym-\xfa/secret.txt".to_vec());
        let non_utf8_err = build_add_file_entry_os_with_budget(
            base.path(),
            non_utf8_escape_spec.as_os_str(),
            MAX_ADD_FILE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
        )
        .err()
        .expect("non-UTF-8 symlinked parent must be rejected");
        assert_eq!(
            non_utf8_err.stable_code(),
            StableErrorCode::CliInvalidArguments
        );

        // Regular file used as intermediate directory component must be rejected as usage error.
        std::fs::write(base.path().join("plain.txt"), b"not a dir").expect("write plain file");
        let not_dir_err = build_add_file_entry_os_with_budget(
            base.path(),
            OsStr::new("plain.txt/child.txt"),
            MAX_ADD_FILE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
        )
        .err()
        .expect("non-directory intermediate component must be rejected");
        assert_eq!(
            not_dir_err.stable_code(),
            StableErrorCode::CliInvalidArguments
        );

        // Legitimate non-UTF-8 nested regular file beneath base continues to work losslessly.
        let non_utf8_dir = OsString::from_vec(b"dir-\xfa".to_vec());
        let non_utf8_rel = OsString::from_vec(b"dir-\xfa/file-\xfb.txt".to_vec());
        std::fs::create_dir_all(base.path().join(&non_utf8_dir)).expect("create non-utf8 dir");
        std::fs::write(base.path().join(&non_utf8_rel), b"valid non-utf8\n")
            .expect("write non-utf8 regular file");
        let entry = build_add_file_entry_os_with_budget(
            base.path(),
            non_utf8_rel.as_os_str(),
            MAX_ADD_FILE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
            MAX_TOTAL_EXTRA_ARCHIVE_BYTES,
        )
        .expect("regular nested non-UTF-8 file must succeed");
        assert_eq!(entry.path.as_os_str(), non_utf8_rel.as_os_str());
        assert_eq!(
            load_entry_bytes(&entry).expect("borrow inline").as_ref(),
            b"valid non-utf8\n"
        );
    }

    #[test]
    fn collect_extra_entries_enforces_aggregate_byte_budget() {
        let base = tempdir().expect("create budget test dir");
        std::fs::write(base.path().join("a.bin"), b"0123456789").expect("write 10-byte a.bin");
        std::fs::write(base.path().join("b.bin"), b"abcdefghij").expect("write 10-byte b.bin");
        std::fs::write(base.path().join("six.bin"), b"123456").expect("write 6-byte six.bin");
        std::fs::write(base.path().join("empty.bin"), b"").expect("write 0-byte empty.bin");

        // 1. Two 10-byte --add-file entries exceed a 16-byte aggregate budget.
        let two_files = vec![
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("a.bin"),
                prefix: None,
            },
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("b.bin"),
                prefix: None,
            },
        ];
        let err = collect_extra_entries_with_budget(&two_files, base.path(), 64, 16)
            .err()
            .expect("second 10-byte file must exceed 16-byte aggregate budget");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            err.to_string().contains("total extra-file archive budget"),
            "unexpected error: {err}"
        );

        // 2. Exact boundary (10 + 6 + 0 == 16) succeeds.
        let exact_fit = vec![
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("a.bin"),
                prefix: None,
            },
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("six.bin"),
                prefix: None,
            },
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("empty.bin"),
                prefix: None,
            },
        ];
        let entries = collect_extra_entries_with_budget(&exact_fit, base.path(), 64, 16)
            .expect("entries totaling exact 16-byte budget must succeed");
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries.iter().map(ArchiveEntry::inline_len).sum::<u64>(),
            16
        );

        // 3. Mixed --add-file (10B) + --add-virtual-file (7B) exceeds 16-byte budget.
        let mixed_over = vec![
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("a.bin"),
                prefix: None,
            },
            ArchiveOrderedEvent::AddVirtualFile {
                spec: OsString::from("virt.txt:1234567"),
                prefix: None,
            },
        ];
        let mixed_err = collect_extra_entries_with_budget(&mixed_over, base.path(), 64, 16)
            .err()
            .expect("mixed --add-file + --add-virtual-file over budget must fail");
        assert_eq!(mixed_err.stable_code(), StableErrorCode::IoReadFailed);

        // Mixed --add-file (10B) + --add-virtual-file (6B) fits exact 16-byte budget.
        let mixed_fit = vec![
            ArchiveOrderedEvent::AddFile {
                path: OsString::from("a.bin"),
                prefix: None,
            },
            ArchiveOrderedEvent::AddVirtualFile {
                spec: OsString::from("virt.txt:123456"),
                prefix: None,
            },
        ];
        let mixed_entries = collect_extra_entries_with_budget(&mixed_fit, base.path(), 64, 16)
            .expect("mixed entries fitting exact budget must succeed");
        assert_eq!(mixed_entries.len(), 2);

        // 4. Repeatable --add-virtual-file entries enforce aggregate budget.
        let two_virtuals = vec![
            ArchiveOrderedEvent::AddVirtualFile {
                spec: OsString::from("v1.txt:0123456789"),
                prefix: None,
            },
            ArchiveOrderedEvent::AddVirtualFile {
                spec: OsString::from("v2.txt:0123456789"),
                prefix: None,
            },
        ];
        let virt_err = collect_extra_entries_with_budget(&two_virtuals, base.path(), 64, 16)
            .err()
            .expect("second 10-byte virtual entry must exceed 16-byte aggregate budget");
        assert_eq!(virt_err.stable_code(), StableErrorCode::IoReadFailed);

        // 5. Per-file cap preserves per-file diagnostic when triggered before aggregate cap.
        let single_over = vec![ArchiveOrderedEvent::AddFile {
            path: OsString::from("a.bin"),
            prefix: None,
        }];
        let per_file_err = collect_extra_entries_with_budget(&single_over, base.path(), 8, 64)
            .err()
            .expect("single file over per-file limit must fail");
        assert_eq!(per_file_err.stable_code(), StableErrorCode::IoReadFailed);
        assert!(
            per_file_err
                .to_string()
                .contains("exceeds maximum allowed size"),
            "unexpected per-file error: {per_file_err}"
        );
    }

    #[test]
    fn read_reader_bounded_stops_at_remaining_budget_plus_one() {
        struct CountingRepeat {
            bytes_read: usize,
        }

        impl Read for CountingRepeat {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                buf.fill(b'x');
                self.bytes_read += buf.len();
                Ok(buf.len())
            }
        }

        let mut reader = CountingRepeat { bytes_read: 0 };
        let result = read_reader_bounded(&mut reader, 6, 0).expect("bounded read should not fail");
        assert_eq!(
            result,
            Err(7),
            "bounded read must stop immediately at remaining + 1 bytes"
        );
        assert_eq!(
            reader.bytes_read, 7,
            "reader must never be pulled beyond remaining + 1 bytes"
        );
    }

    #[test]
    fn load_entry_bytes_borrows_inline_without_cloning() {
        let entry = ArchiveEntry {
            path: PathBuf::from("inline.txt"),
            source: ArchiveSource::Inline(b"zero-copy inline payload".to_vec()),
            mode: TreeItemMode::Blob,
        };
        let expected_ptr = match &entry.source {
            ArchiveSource::Inline(buf) => buf.as_ptr(),
            _ => unreachable!("entry source is inline"),
        };

        let loaded = load_entry_bytes(&entry).expect("load inline entry bytes");
        assert!(
            matches!(loaded, Cow::Borrowed(_)),
            "inline entries must return Cow::Borrowed without cloning"
        );
        assert_eq!(loaded.as_ref(), b"zero-copy inline payload");
        assert_eq!(
            loaded.as_ptr(),
            expected_ptr,
            "borrowed slice must point directly to the inline Vec buffer"
        );

        let dir_entry = ArchiveEntry {
            path: PathBuf::from("dir"),
            source: ArchiveSource::Directory,
            mode: TreeItemMode::Tree,
        };
        let dir_loaded = load_entry_bytes(&dir_entry).expect("load directory entry bytes");
        assert!(matches!(dir_loaded, Cow::Borrowed([])));
    }

    #[test]
    fn validate_extra_archive_path_rejects_case_variants_of_dot_libra() {
        for bad in [
            b".libra/config".as_slice(),
            b".LIBRA/config".as_slice(),
            b".Libra/libra.db".as_slice(),
            b"sub/.LiBrA/secret".as_slice(),
            b".LIBRA".as_slice(),
        ] {
            let err = validate_extra_archive_path_bytes(bad, "--add-file")
                .expect_err("case variant of .libra must be rejected");
            assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        }

        // Benign sibling names starting with `.libra` (like `.libraignore`) remain allowed.
        for ok in [
            b".libraignore".as_slice(),
            b".libra_attributes".as_slice(),
            b"sub/.LIBRA_notes.txt".as_slice(),
        ] {
            assert!(
                validate_extra_archive_path_bytes(ok, "--add-file").is_ok(),
                "non-.libra filename {:?} should remain allowed",
                String::from_utf8_lossy(ok)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn atomic_output_file_stages_at_0600_and_preserves_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("tempdir");
        let target = dir.path().join("private.tar");
        std::fs::write(&target, b"old-secret").expect("write existing target");
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600))
            .expect("chmod 0600");

        let mut staged = AtomicOutputFile::create(&target).expect("create staged output");
        let staging_mode = std::fs::symlink_metadata(&staged.temp_path)
            .expect("stat staging file")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            staging_mode, 0o600,
            "staging file must stay private 0600 before commit"
        );

        let mut writer = staged.take_writer().expect("take writer");
        writer.write_all(b"new-archive").expect("write staged");
        writer.flush().expect("flush staged");
        drop(writer);
        staged.commit().expect("commit staged");

        let final_mode = std::fs::symlink_metadata(&target)
            .expect("stat committed target")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(
            final_mode, 0o600,
            "overwriting 0600 file must preserve 0600 permissions"
        );
        assert_eq!(std::fs::read(&target).expect("read target"), b"new-archive");
    }

    #[cfg(unix)]
    #[test]
    fn atomic_output_file_pinned_dir_ignores_parent_symlink_swap_before_commit() {
        let dir = tempfile::tempdir().expect("tempdir");
        let safe_dir = dir.path().join("safe");
        let victim_dir = dir.path().join("victim");
        std::fs::create_dir_all(&safe_dir).expect("mkdir safe");
        std::fs::create_dir_all(&victim_dir).expect("mkdir victim");
        std::fs::write(victim_dir.join("index"), b"original-victim").expect("seed victim");

        let link = dir.path().join("out-dir");
        std::os::unix::fs::symlink(&safe_dir, &link).expect("symlink to safe");
        let target = link.join("index");

        let mut staged = AtomicOutputFile::create(&target).expect("create staged output");
        let mut writer = staged.take_writer().expect("take writer");
        writer.write_all(b"archive-bytes").expect("write staged");
        writer.flush().expect("flush staged");
        drop(writer);

        // Simulate concurrent symlink substitution pointing `out-dir` at `victim`
        // between `create()` and `commit()`: pinned `renameat` must still commit
        // strictly inside `safe_dir` and leave `victim/index` untouched.
        std::fs::remove_file(&link).expect("unlink old symlink");
        std::os::unix::fs::symlink(&victim_dir, &link).expect("repoint symlink to victim");

        staged.commit().expect("commit to originally pinned dir");
        assert_eq!(
            std::fs::read(victim_dir.join("index")).expect("read victim"),
            b"original-victim",
            "victim directory must remain untouched despite parent symlink swap"
        );
        assert_eq!(
            std::fs::read(safe_dir.join("index")).expect("read safe"),
            b"archive-bytes",
            "commit must stay pinned to the originally validated directory"
        );
    }

    #[test]
    fn archive_path_validators_reject_backslash_traversal_and_drive_prefixes() {
        for bad_tree_name in [
            r"..\..\outside",
            r"foo\bar",
            r"\",
            "C:",
            r"C:\outside",
            "C:/outside",
            "..",
            ".",
            ".libra",
            ".LIBRA",
            ".Libra.",
            ".libra ",
        ] {
            let err = validate_tree_entry_name(bad_tree_name)
                .expect_err("tree entry with unsafe or reserved name must be rejected");
            assert_eq!(err.stable_code(), StableErrorCode::RepoCorrupt);
        }

        for bad_prefix in [
            r"..\outside\",
            r"a\..\b\",
            r"safe\part",
            r"safe\part\",
            r"dir\",
            r"\abs\",
            r"C:\evil\",
            "C:/evil/",
            "C:",
            "../outside/",
            ".libra/",
            "sub/.LIBRA/",
        ] {
            let err = validate_prefix_os(Some(OsStr::new(bad_prefix)))
                .expect_err("prefix with unsafe or reserved segment must be rejected");
            assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        }

        for bad_extra in [
            br"..\..\outside".as_slice(),
            br"sub\..\outside".as_slice(),
            br"safe\part".as_slice(),
            br"safe\part\".as_slice(),
            br"dir\".as_slice(),
            br"\abs.txt".as_slice(),
            b"C:".as_slice(),
            b"C:/evil.txt".as_slice(),
            br"C:\evil.txt".as_slice(),
            br"sub\.LIBRA\config".as_slice(),
        ] {
            let err = validate_extra_archive_path_bytes(bad_extra, "--add-virtual-file")
                .expect_err("extra path with backslash or drive prefix must be rejected");
            assert_eq!(err.stable_code(), StableErrorCode::CliInvalidArguments);
        }

        // Preserve AR-04 valid Unix quoted-colon filenames.
        assert_eq!(
            validate_extra_archive_path_bytes(b"a:b:c", "--add-virtual-file")
                .expect("a:b:c must remain allowed"),
            PathBuf::from("a:b:c")
        );
    }

    #[tokio::test]
    #[serial(cwd)]
    async fn load_blob_content_bounded_rejects_oversized_blob_before_materializing() {
        let dir = tempfile::tempdir().expect("tempdir");
        setup_with_new_libra_in(dir.path()).await;
        let _cwd = ChangeDirGuard::new(dir.path());

        let payload = vec![b'x'; 256];
        let blob = git_internal::internal::object::blob::Blob::from_content_bytes(payload.clone());
        crate::command::save_object(&blob, &blob.id).expect("save blob");

        let err = load_blob_content_bounded(&blob.id, 64)
            .expect_err("blob larger than max_bytes must fail closed");
        assert_eq!(err.stable_code(), StableErrorCode::IoReadFailed);

        let loaded =
            load_blob_content_bounded(&blob.id, 256).expect("blob within max_bytes must succeed");
        assert_eq!(loaded, payload);
    }
}
