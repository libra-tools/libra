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
    config::{
        TarFilterSpec, configured_tar_filters, ensure_remote_target_reachable,
        list_archive_formats, resolve_remote_url_from_config,
    },
};
use crate::{
    command::load_object,
    internal::log::date_parser::parse_date,
    utils::{
        beneath,
        error::{CliError, CliResult, StableErrorCode},
        output::OutputConfig,
        pathspec::PathspecSet,
        tree_attributes::{self, TreeAttributeMatcher, TreeAttributeSource},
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

/// Resolved archive format: either a built-in format or a configured custom
/// `tar.<name>.command` filter (`DEFER-AR-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedFormat {
    Builtin(ArchiveFormat),
    CustomTarFilter { name: String, command: String },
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

    /// Archive from a remote repository (`.`, a local path, a configured remote
    /// name, or an SSH endpoint speaking Git's `upload-archive` protocol).
    #[arg(long = "remote", value_name = "REPO")]
    pub remote: Option<String>,

    /// Path to the remote `upload-archive` command used with `--remote`.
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
    commit: Option<Commit>,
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

fn collect_attr_source_tree_attribute_sources(
    root_tree_oid: ObjectHash,
) -> Result<Vec<TreeAttributeSource>, CliError> {
    const MAX_ATTR_TREE_DEPTH: usize = 256;
    let storage = crate::utils::client_storage::ClientStorage::init_local_existing_with_alternates(
        crate::utils::path::objects(),
    );
    let mut sources = Vec::new();
    let mut stack: Vec<(PathBuf, ObjectHash, usize)> = vec![(PathBuf::new(), root_tree_oid, 0)];
    while let Some((prefix, tree_oid, depth)) = stack.pop() {
        if depth > MAX_ATTR_TREE_DEPTH {
            continue;
        }
        let tree: Tree = load_object(&tree_oid).map_err(|error| {
            CliError::fatal(format!(
                "failed to load attribute source tree '{tree_oid}': {error}"
            ))
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        for item in tree.tree_items {
            match item.mode {
                TreeItemMode::Tree => {
                    stack.push((prefix.join(&item.name), item.id, depth + 1));
                }
                TreeItemMode::Blob | TreeItemMode::BlobExecutable
                    if item.name == tree_attributes::GIT_ATTRIBUTES_FILE
                        || item.name == tree_attributes::LIBRA_ATTRIBUTES_FILE =>
                {
                    let Ok(contents) = storage.get_with_limit(&item.id, MAX_ATTRIBUTES_FILE_BYTES)
                    else {
                        continue;
                    };
                    sources.push(TreeAttributeSource {
                        path: prefix.join(&item.name),
                        contents,
                    });
                }
                _ => {}
            }
        }
    }
    Ok(sources)
}

fn collect_worktree_attribute_sources() -> Result<Vec<TreeAttributeSource>, CliError> {
    if let Some(tree_oid) = crate::utils::attributes::effective_attr_source_tree_sync() {
        return collect_attr_source_tree_attribute_sources(tree_oid);
    }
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
        #[cfg(windows)]
        let unsafe_prefix = matches!(
            component,
            Component::Prefix(prefix) if !matches!(prefix.kind(), std::path::Prefix::Disk(_))
        );
        #[cfg(not(windows))]
        let unsafe_prefix = matches!(component, Component::Prefix(_));
        matches!(
            component,
            Component::ParentDir | Component::CurDir | Component::RootDir
        ) || unsafe_prefix
            || is_reserved_libra_component_bytes(component.as_os_str().as_encoded_bytes())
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
/// Check whether a leaf entry or any of its ancestor directories is excluded by
/// `export-ignore` in a layered [`TreeAttributeMatcher`].
fn is_entry_export_ignored_by_tree_matcher(path: &Path, matcher: &TreeAttributeMatcher) -> bool {
    if let Some(parent) = path.parent() {
        let mut current = PathBuf::new();
        for component in parent.components() {
            if let Component::Normal(seg) = component {
                current.push(seg);
                if matcher.is_export_ignored(&current) {
                    return true;
                }
            }
        }
    }
    matcher.is_export_ignored(path)
}

fn filter_export_ignored_entries_by_tree_matcher(
    entries: Vec<ArchiveEntry>,
    matcher: &TreeAttributeMatcher,
) -> Vec<ArchiveEntry> {
    entries
        .into_iter()
        .filter(|entry| !is_entry_export_ignored_by_tree_matcher(&entry.path, matcher))
        .collect()
}

/// Read an optional external attribute file (global `core.attributesFile`/XDG
/// or `<git-dir>/info/attributes`) safely without blocking on FIFOs.
fn read_optional_regular_attributes_file(path: &Path) -> Option<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC);
    }
    let file = options.open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.file_type().is_file() || meta.len() > MAX_ATTRIBUTES_FILE_BYTES {
        return None;
    }
    let initial_cap = meta.len().min(64 * 1024) as usize;
    read_reader_bounded(file, MAX_ATTRIBUTES_FILE_BYTES, initial_cap)
        .ok()
        .and_then(Result::ok)
}

/// Read `<storage_dir>/info/attributes` via pinned directory fd (`O_NOFOLLOW`,
/// `O_NONBLOCK`, regular-file verification, and a hard byte cap) so symlinks
/// and FIFOs inside untrusted repositories cannot escape or stall archive creation.
fn read_optional_info_attributes_file(storage_dir: &Path) -> Option<Vec<u8>> {
    let root = crate::utils::beneath::open_root(storage_dir).ok()?;
    crate::utils::beneath::read_file_beneath_bounded(
        &root,
        Path::new("info/attributes"),
        MAX_ATTRIBUTES_FILE_BYTES as usize,
    )
    .ok()
}

/// Build the full layered [`TreeAttributeMatcher`] for an archive operation,
/// combining global attributes (`core.attributesFile` / XDG), tree or worktree
/// `.gitattributes` / `.libra_attributes`, and `<git-dir>/info/attributes`
/// (supporting bare repositories invoked via `--git-dir` with no worktree).
fn load_archive_attribute_matcher(
    worktree_attributes: bool,
    raw_leaves: &[ArchiveEntry],
) -> CliResult<TreeAttributeMatcher> {
    let tree_sources = if worktree_attributes {
        collect_worktree_attribute_sources()?
    } else {
        collect_tree_attribute_sources(raw_leaves)?
    };

    let base_dir = util::try_working_dir()
        .or_else(|_| util::try_get_storage_path(None))
        .ok();
    let global_path = base_dir
        .as_deref()
        .and_then(|dir| util::optional_cascaded_config_path("core.attributesFile", dir))
        .or_else(|| util::xdg_config_home("attributes"));
    let global_contents = global_path
        .as_deref()
        .and_then(read_optional_regular_attributes_file);

    // Collect local `<git-dir>/info/attributes` sources via the shared worktree
    // resolver (covering dual-layout `.libra` + `.git`, linked worktree isolation,
    // `--git-dir`/`GIT_DIR` overrides, and bare repositories) using pinned
    // no-follow bounded reads.
    let active_workdir = crate::utils::attributes::active_attribute_workdir();
    let info_paths =
        crate::utils::attributes::repo_info_attributes_paths(active_workdir.as_deref());
    let mut info_buf = Vec::new();
    for info_path in info_paths {
        let Some(storage_dir) = info_path.parent().and_then(Path::parent) else {
            continue;
        };
        if let Some(bytes) = read_optional_info_attributes_file(storage_dir) {
            if !info_buf.is_empty() && !info_buf.ends_with(b"\n") {
                info_buf.push(b'\n');
            }
            info_buf.extend_from_slice(&bytes);
        }
    }
    let info_contents = (!info_buf.is_empty()).then_some(info_buf);

    Ok(TreeAttributeMatcher::from_sources_with_layers(
        &tree_sources,
        global_contents.as_deref(),
        info_contents.as_deref(),
    ))
}

/// Format a commit timestamp + timezone string (`+0000`) into strict ISO-8601
/// (`YYYY-MM-DDTHH:MM:SS±HH:MM`) or `YYYY-MM-DD` (`short_date = true`).
fn format_commit_timestamp(timestamp: i64, tz_raw: &str, short_date: bool) -> String {
    use chrono::{DateTime, FixedOffset, Utc};

    let parse_offset = |tz: &str| -> Option<FixedOffset> {
        let tz = tz.trim();
        let bytes = tz.as_bytes();
        if bytes.len() != 5 || (bytes[0] != b'+' && bytes[0] != b'-') {
            return None;
        }
        let hours: i32 = tz[1..3].parse().ok()?;
        let mins: i32 = tz[3..5].parse().ok()?;
        let secs = hours * 3600 + mins * 60;
        if bytes[0] == b'+' {
            FixedOffset::east_opt(secs)
        } else {
            FixedOffset::west_opt(secs)
        }
    };

    let Some(utc) = DateTime::<Utc>::from_timestamp(timestamp, 0) else {
        return timestamp.to_string();
    };
    if let Some(offset) = parse_offset(tz_raw) {
        let local = utc.with_timezone(&offset);
        if short_date {
            local.format("%Y-%m-%d").to_string()
        } else {
            local.format("%Y-%m-%dT%H:%M:%S%:z").to_string()
        }
    } else if short_date {
        utc.format("%Y-%m-%d").to_string()
    } else {
        utc.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
    }
}

/// Expand a Git pretty-format snippet inside `export-subst` (`$Format:...$`).
fn expand_commit_format_placeholders(fmt: &str, commit_id: &ObjectHash, commit: &Commit) -> String {
    let full_oid = commit_id.to_string();
    let short_oid = &full_oid[..7.min(full_oid.len())];
    let tree_oid = commit.tree_id.to_string();
    let short_tree = &tree_oid[..7.min(tree_oid.len())];
    let (parsed_msg, _) = crate::common_utils::parse_commit_msg(&commit.message);
    let raw_msg = parsed_msg.strip_prefix('\n').unwrap_or(parsed_msg);
    let mut lines_iter = raw_msg.lines();
    let subject = lines_iter.next().unwrap_or("");
    let body = raw_msg
        .split_once("\n\n")
        .map(|(_, rest)| rest)
        .unwrap_or("");

    let bytes = fmt.as_bytes();
    let mut out = String::with_capacity(fmt.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'%' || i + 1 >= bytes.len() {
            let ch = fmt[i..].chars().next().unwrap_or('%');
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        match bytes[i + 1] {
            b'%' => {
                out.push('%');
                i += 2;
            }
            b'H' => {
                out.push_str(&full_oid);
                i += 2;
            }
            b'h' => {
                out.push_str(short_oid);
                i += 2;
            }
            b'T' => {
                out.push_str(&tree_oid);
                i += 2;
            }
            b't' => {
                out.push_str(short_tree);
                i += 2;
            }
            b'P' => {
                let parents: Vec<String> = commit
                    .parent_commit_ids
                    .iter()
                    .map(ToString::to_string)
                    .collect();
                out.push_str(&parents.join(" "));
                i += 2;
            }
            b'p' => {
                let parents: Vec<String> = commit
                    .parent_commit_ids
                    .iter()
                    .map(|p| {
                        let s = p.to_string();
                        s[..7.min(s.len())].to_string()
                    })
                    .collect();
                out.push_str(&parents.join(" "));
                i += 2;
            }
            b's' => {
                out.push_str(subject);
                i += 2;
            }
            b'b' => {
                out.push_str(body);
                i += 2;
            }
            b'B' => {
                out.push_str(raw_msg);
                i += 2;
            }
            b'n' => {
                out.push('\n');
                i += 2;
            }
            b'a' if i + 2 < bytes.len() => match bytes[i + 2] {
                b'n' => {
                    out.push_str(commit.author.name.trim());
                    i += 3;
                }
                b'e' => {
                    out.push_str(commit.author.email.trim());
                    i += 3;
                }
                b't' => {
                    out.push_str(&commit.author.timestamp.to_string());
                    i += 3;
                }
                b's' => {
                    out.push_str(&format_commit_timestamp(
                        commit.author.timestamp as i64,
                        &commit.author.timezone,
                        true,
                    ));
                    i += 3;
                }
                b'I' | b'i' | b'd' => {
                    out.push_str(&format_commit_timestamp(
                        commit.author.timestamp as i64,
                        &commit.author.timezone,
                        false,
                    ));
                    i += 3;
                }
                _ => {
                    out.push('%');
                    i += 1;
                }
            },
            b'c' if i + 2 < bytes.len() => match bytes[i + 2] {
                b'n' => {
                    out.push_str(commit.committer.name.trim());
                    i += 3;
                }
                b'e' => {
                    out.push_str(commit.committer.email.trim());
                    i += 3;
                }
                b't' => {
                    out.push_str(&commit.committer.timestamp.to_string());
                    i += 3;
                }
                b's' => {
                    out.push_str(&format_commit_timestamp(
                        commit.committer.timestamp as i64,
                        &commit.committer.timezone,
                        true,
                    ));
                    i += 3;
                }
                b'I' | b'i' | b'd' => {
                    out.push_str(&format_commit_timestamp(
                        commit.committer.timestamp as i64,
                        &commit.committer.timezone,
                        false,
                    ));
                    i += 3;
                }
                _ => {
                    out.push('%');
                    i += 1;
                }
            },
            b'x' if i + 3 < bytes.len() => {
                if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 2..i + 4])
                    && let Ok(byte) = u8::from_str_radix(hex_str, 16)
                {
                    out.push(byte as char);
                    i += 4;
                } else {
                    out.push('%');
                    i += 1;
                }
            }
            _ => {
                out.push('%');
                i += 1;
            }
        }
    }
    out
}

/// Apply Git's `export-subst` `$Format:...$` placeholder substitution on `input`
/// for commit-origin regular blobs (`DEFER-AR-02`).
fn apply_export_subst(input: &[u8], commit_id: &ObjectHash, commit: &Commit) -> Vec<u8> {
    const PREFIX: &[u8] = b"$Format:";
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        if input[i..].starts_with(PREFIX) {
            let start = i + PREFIX.len();
            let mut end = start;
            while end < input.len() && input[end] != b'$' && input[end] != b'\n' && input[end] != 0
            {
                end += 1;
            }
            if end < input.len()
                && input[end] == b'$'
                && let Ok(fmt) = std::str::from_utf8(&input[start..end])
            {
                let expanded = expand_commit_format_placeholders(fmt, commit_id, commit);
                out.extend_from_slice(expanded.as_bytes());
                i = end + 1;
                continue;
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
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

/// Strip leading Git pathspec magic syntax (`:(...)`, `:/`, `:!`, `:^`) so
/// lexical path safety checks inspect only the pathspec body.
fn strip_pathspec_magic_prefix(pathspec: &str) -> &str {
    let Some(rest) = pathspec.strip_prefix(':') else {
        return pathspec;
    };
    if let Some(after) = rest
        .strip_prefix('/')
        .or_else(|| rest.strip_prefix('!'))
        .or_else(|| rest.strip_prefix('^'))
    {
        return after;
    }
    if let Some(long) = rest.strip_prefix('(') {
        let bytes = long.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 2,
                b')' => return &long[i + 1..],
                _ => i += 1,
            }
        }
    }
    pathspec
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

    let body = strip_pathspec_magic_prefix(pathspec);
    let body_path = Path::new(body);
    if body_path.is_absolute()
        || body_path.components().any(|component| {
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

    Ok(Path::new(pathspec).to_path_buf())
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

#[cfg(test)]
fn filter_entries_by_pathspecs_with_dirs(
    entries: Vec<ArchiveEntry>,
    tree_dirs: &[PathBuf],
    pathspecs: &[String],
) -> Result<Vec<ArchiveEntry>, CliError> {
    let empty_attrs = TreeAttributeMatcher::from_sources(&[]);
    filter_entries_by_pathspecs_with_dirs_and_attrs(entries, tree_dirs, pathspecs, &empty_attrs)
}

fn filter_entries_by_pathspecs_with_dirs_and_attrs(
    entries: Vec<ArchiveEntry>,
    tree_dirs: &[PathBuf],
    pathspecs: &[String],
    attr_matcher: &TreeAttributeMatcher,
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
        .filter(|entry| {
            set.matches_path_with_attrs(&entry.path, |p, attr| {
                attr_matcher.attribute_state(p, attr)
            })
        })
        .collect::<Vec<_>>();

    if filtered.is_empty()
        && (set.has_attr_magic() || !tree_dirs.iter().any(|dir| set.matches_path(dir)))
    {
        return Err(CliError::fatal(format!(
            "pathspec '{}' did not match any files in the archive tree",
            pathspecs.join(", ")
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    Ok(filtered)
}

/// `FIX-AD-01` + `DEFER-AR-15`: build the shared-engine pathspec set for
/// `archive`'s pathspecs, anchoring at the archive tree root in bare
/// repositories (`--git-dir`) where no working tree encompasses `current_dir`.
fn archive_pathspec_set(raw: &[String]) -> Result<PathspecSet, CliError> {
    let current_dir = std::env::current_dir().map_err(|error| {
        CliError::fatal(format!("failed to resolve current directory: {error}"))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let workdir = crate::utils::attributes::active_attribute_workdir()
        .filter(|dir| util::is_sub_path(&current_dir, dir))
        .unwrap_or_else(|| current_dir.clone());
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
                commit: Some(commit),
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
                commit: None,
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

/// Convert Windows path separators to `/` for archive headers and listings.
#[cfg(windows)]
fn normalize_archive_separators(path: &Path) -> Cow<'_, Path> {
    let lossy = path.to_string_lossy();
    match crate::utils::index_path::normalize(lossy.as_ref()) {
        Cow::Borrowed(_) => Cow::Borrowed(path),
        Cow::Owned(owned) => Cow::Owned(PathBuf::from(owned)),
    }
}

/// Borrow the original path so raw non-UTF-8 Unix bytes are preserved.
#[cfg(not(windows))]
fn normalize_archive_separators(path: &Path) -> Cow<'_, Path> {
    Cow::Borrowed(path)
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

const TAR_NAME_FIELD_LEN: usize = 100;
const TAR_LINK_NAME_FIELD_LEN: usize = 100;
const USTAR_MAX_OCTAL_11: u64 = 0o777_7777_7777;

/// Format one POSIX PAX extended header record from raw value bytes:
/// `<len> <key>=<value>\n`.
fn format_pax_record_bytes(key: &str, value: &[u8]) -> Vec<u8> {
    let body_len = 1 + key.len() + 1 + value.len() + 1;
    let mut total = body_len + 1;
    loop {
        let digits = total.to_string().len();
        let next = digits + body_len;
        if next == total {
            let mut out = Vec::with_capacity(total);
            out.extend_from_slice(total.to_string().as_bytes());
            out.push(b' ');
            out.extend_from_slice(key.as_bytes());
            out.push(b'=');
            out.extend_from_slice(value);
            out.push(b'\n');
            return out;
        }
        total = next;
    }
}

/// Format one POSIX PAX extended header record: `<len> <key>=<value>\n`.
fn format_pax_record(key: &str, value: &str) -> Vec<u8> {
    format_pax_record_bytes(key, value.as_bytes())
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
    header.set_mtime(mtime.clamp(0, USTAR_MAX_OCTAL_11 as i64) as u64);
    header.set_path("pax_global_header")?;
    header.set_cksum();
    builder.append(&header, payload.as_slice())
}

/// Copy up to `dst.len()` raw bytes into a zero-padded fixed ustar header field.
fn write_ustar_field_truncated(dst: &mut [u8], src: &[u8]) {
    dst.fill(0);
    let len = src.len().min(dst.len());
    dst[..len].copy_from_slice(&src[..len]);
}

/// Append a per-entry POSIX PAX extended header (`typeflag = 'x'`, `DEFER-AR-02`)
/// when path length, link target length, mtime, or file size exceeds ustar
/// field limits, then write the entry using a ustar header.
fn append_tar_entry_with_pax<W: Write>(
    builder: &mut tar::Builder<W>,
    archive_path: &Path,
    entry_type: tar::EntryType,
    mode: u32,
    mtime: i64,
    data: &[u8],
) -> io::Result<()> {
    let normalized_path = normalize_archive_separators(archive_path);
    let archive_path = normalized_path.as_ref();
    let path_bytes = os_str_bytes(archive_path.as_os_str())
        .map(Cow::Borrowed)
        .unwrap_or_else(|| Cow::Owned(archive_path.to_string_lossy().into_owned().into_bytes()));
    if path_bytes.contains(&0) {
        return Err(io::Error::other("archive entry path contains NUL byte"));
    }
    if entry_type == tar::EntryType::Symlink && data.contains(&0) {
        return Err(io::Error::other("symlink target contains NUL byte"));
    }
    let entry_size = if matches!(
        entry_type,
        tar::EntryType::Symlink | tar::EntryType::Directory
    ) {
        0u64
    } else {
        data.len() as u64
    };

    let mut pax_payload = Vec::new();
    let needs_pax_path = path_bytes.len() > TAR_NAME_FIELD_LEN;
    if needs_pax_path {
        pax_payload.extend_from_slice(&format_pax_record_bytes("path", &path_bytes));
    }
    let needs_pax_link =
        entry_type == tar::EntryType::Symlink && data.len() > TAR_LINK_NAME_FIELD_LEN;
    if needs_pax_link {
        pax_payload.extend_from_slice(&format_pax_record_bytes("linkpath", data));
    }
    if mtime < 0 || (mtime as u64) > USTAR_MAX_OCTAL_11 {
        pax_payload.extend_from_slice(&format_pax_record("mtime", &mtime.to_string()));
    }
    if entry_size > USTAR_MAX_OCTAL_11 {
        pax_payload.extend_from_slice(&format_pax_record("size", &entry_size.to_string()));
    }

    let clamped_mtime = mtime.clamp(0, USTAR_MAX_OCTAL_11 as i64) as u64;
    if !pax_payload.is_empty() {
        let mut pax_header = tar::Header::new_ustar();
        pax_header.set_entry_type(tar::EntryType::XHeader);
        pax_header.set_mode(0o644);
        pax_header.set_uid(0);
        pax_header.set_gid(0);
        pax_header.set_size(pax_payload.len() as u64);
        pax_header.set_mtime(clamped_mtime);
        let pax_name = format!(
            "PaxHeaders.0/{}",
            archive_path
                .file_name()
                .map(|n| n.to_string_lossy())
                .unwrap_or_else(|| Cow::Borrowed("entry"))
        );
        if let Some(ustar) = pax_header.as_ustar_mut() {
            write_ustar_field_truncated(&mut ustar.name, pax_name.as_bytes());
        }
        pax_header.set_cksum();
        builder.append(&pax_header, pax_payload.as_slice())?;
    }

    let mut header = tar::Header::new_ustar();
    header.set_entry_type(entry_type);
    header.set_mode(mode);
    header.set_uid(0);
    header.set_gid(0);
    header.set_size(entry_size.min(USTAR_MAX_OCTAL_11));
    header.set_mtime(clamped_mtime);
    if let Some(ustar) = header.as_ustar_mut() {
        write_ustar_field_truncated(&mut ustar.name, &path_bytes);
        if entry_type == tar::EntryType::Symlink {
            write_ustar_field_truncated(&mut ustar.linkname, data);
        }
    }
    header.set_cksum();

    if matches!(
        entry_type,
        tar::EntryType::Symlink | tar::EntryType::Directory
    ) {
        builder.append(&header, io::empty())
    } else {
        builder.append(&header, data)
    }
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
        let normalized_path = normalize_archive_separators(&raw_path);
        let entry_type = tar_entry_type(&entry.mode);
        let archive_path = if entry_type == tar::EntryType::Directory {
            ensure_trailing_slash(normalized_path.as_ref())
        } else {
            normalized_path.into_owned()
        };
        let entry_limit = MAX_ARCHIVE_BLOB_BYTES.min(remaining_bytes);
        let data = load_entry_bytes_bounded(entry, entry_limit)?;
        remaining_bytes = remaining_bytes.saturating_sub(data.len() as u64);
        let mode = tar_entry_mode(&entry.mode);

        append_tar_entry_with_pax(&mut builder, &archive_path, entry_type, mode, mtime, &data)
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
        let raw_path = apply_prefix(prefix, &entry.path);
        let normalized_path = normalize_archive_separators(&raw_path);
        let archive_path = normalized_path.as_ref();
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

/// Resolve the archive format: explicit `--format` wins (checking configured
/// `tar.<name>.command` filters first, then built-in formats); otherwise infer
/// from the `-o` filename extension (longest matching custom `.<name>` suffix
/// first, then built-in `.zip`/`.tar.gz`/etc.), falling back to uncompressed
/// `tar` (`DEFER-AR-11`).
fn resolve_format_with_filters(
    args: &ArchiveArgs,
    filters: &[TarFilterSpec],
    is_remote: bool,
) -> CliResult<ResolvedFormat> {
    if let Some(raw_format) = args.format.as_deref() {
        let Some(fmt_str) = raw_format.to_str() else {
            return Err(CliError::command_usage(format!(
                "unknown archive format: '{}'",
                Path::new(raw_format).display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        };
        if let Some(filter) = filters.iter().find(|f| f.name == fmt_str) {
            if is_remote && !filter.remote_enabled {
                return Err(CliError::fatal(format!(
                    "unknown archive format '{fmt_str}' (custom filter '{}' is not enabled for remote archives; set tar.{}.remote=true)",
                    filter.name, filter.name
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
            }
            return Ok(ResolvedFormat::CustomTarFilter {
                name: filter.name.clone(),
                command: filter.command.clone(),
            });
        }
        return ArchiveFormat::parse_strict(fmt_str)
            .map(ResolvedFormat::Builtin)
            .map_err(|message| {
                CliError::command_usage(message)
                    .with_stable_code(StableErrorCode::CliInvalidArguments)
            });
    }

    let Some(output) = args.output.as_deref() else {
        return Ok(ResolvedFormat::Builtin(ArchiveFormat::Tar));
    };
    let Some(bytes) = os_str_bytes(output) else {
        return Ok(ResolvedFormat::Builtin(ArchiveFormat::Tar));
    };

    // Longest configured custom `.<name>` suffix wins over shorter custom or
    // built-in suffixes, matching Git `archive-tar.c`.
    let mut best_custom: Option<&TarFilterSpec> = None;
    for filter in filters {
        if is_remote && !filter.remote_enabled {
            continue;
        }
        let suffix = format!(".{}", filter.name);
        if bytes.ends_with(suffix.as_bytes())
            && best_custom.is_none_or(|prev| filter.name.len() > prev.name.len())
        {
            best_custom = Some(filter);
        }
    }
    if let Some(filter) = best_custom {
        return Ok(ResolvedFormat::CustomTarFilter {
            name: filter.name.clone(),
            command: filter.command.clone(),
        });
    }

    const BY_SUFFIX: &[(&[u8], ArchiveFormat)] = &[
        (b".tar.gz", ArchiveFormat::TarGz),
        (b".tgz", ArchiveFormat::TarGz),
        (b".tar.bz2", ArchiveFormat::TarBz2),
        (b".tbz2", ArchiveFormat::TarBz2),
        (b".tbz", ArchiveFormat::TarBz2),
        (b".zip", ArchiveFormat::Zip),
        (b".tar", ArchiveFormat::Tar),
    ];

    Ok(ResolvedFormat::Builtin(
        BY_SUFFIX
            .iter()
            .find_map(|(suffix, fmt)| {
                bytes_ends_with_ignore_ascii_case(bytes, suffix).then_some(*fmt)
            })
            .unwrap_or(ArchiveFormat::Tar),
    ))
}

/// Infer a `--format=<name>` value to forward to a remote `upload-archive`
/// peer when `--format` was omitted locally and `-o <file>` carries a suffix.
fn infer_remote_format_from_output(
    output: &OsStr,
    local_filters: &[TarFilterSpec],
) -> Option<String> {
    let bytes = os_str_bytes(output)?;
    let mut best_custom: Option<&str> = None;
    for filter in local_filters {
        let suffix = format!(".{}", filter.name);
        if bytes.ends_with(suffix.as_bytes())
            && best_custom.is_none_or(|prev| filter.name.len() > prev.len())
        {
            best_custom = Some(filter.name.as_str());
        }
    }
    if let Some(name) = best_custom {
        return Some(name.to_string());
    }
    const BY_SUFFIX: &[(&[u8], &str)] = &[
        (b".tar.gz", "tar.gz"),
        (b".tgz", "tgz"),
        (b".tar.bz2", "tar.bz2"),
        (b".tbz2", "tar.bz2"),
        (b".tbz", "tar.bz2"),
        (b".zip", "zip"),
        (b".tar", "tar"),
    ];
    BY_SUFFIX.iter().find_map(|(suffix, name)| {
        bytes_ends_with_ignore_ascii_case(bytes, suffix).then(|| (*name).to_string())
    })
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

/// Pipe an uncompressed tar stream through a configured custom
/// `tar.<name>.command` shell filter, forwarding compression level `-<level>`
/// matching Git's `archive-tar.c:write_tar_filter_archive` (`DEFER-AR-11`).
fn write_custom_tar_filter_archive<W: Write>(
    filter_name: &str,
    command_str: &str,
    entries: &[ArchiveEntry],
    mut output_writer: W,
    level: Option<u32>,
    mtime: i64,
    commit_id: Option<ObjectHash>,
) -> CliResult<()> {
    use std::process::Stdio;

    let full_cmd = match level {
        Some(lvl) => format!("{command_str} -{lvl}"),
        None => command_str.to_string(),
    };

    #[cfg(unix)]
    let mut cmd = {
        use std::process::Command;

        let mut c = Command::new("/bin/sh");
        c.arg("-c").arg(&full_cmd);
        c
    };
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt as _;

        let mut c = libra_core::utils::shell_cmd::build_git_posix_shell_script(
            std::ffi::OsStr::new(&full_cmd),
        )
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to spawn archive filter '{filter_name}' ('{full_cmd}'): {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        c.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
        c
    };
    #[cfg(not(any(unix, windows)))]
    let mut cmd = {
        use std::process::Command;

        let mut c = Command::new("cmd");
        c.arg("/C").arg(&full_cmd);
        c
    };

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to spawn archive filter '{filter_name}' ('{full_cmd}'): {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    let child_stdin = child.stdin.take().ok_or_else(|| {
        CliError::fatal(format!(
            "failed to open stdin pipe for archive filter '{filter_name}'"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let mut child_stdout = child.stdout.take().ok_or_else(|| {
        CliError::fatal(format!(
            "failed to open stdout pipe for archive filter '{filter_name}'"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    // Stream uncompressed tar into child stdin on a scoped worker thread while
    // draining child stdout concurrently to avoid OS pipe buffer deadlocks.
    let (write_res, copy_res) = std::thread::scope(|scope| {
        let writer_handle = scope.spawn(move || {
            let result = write_tar_output_with_origin(entries, None, child_stdin, mtime, commit_id);
            // `child_stdin` is dropped here, closing the write end to deliver EOF.
            result
        });

        let copy_result = io::copy(&mut child_stdout, &mut output_writer)
            .and_then(|_| output_writer.flush())
            .map_err(|error| {
                CliError::fatal(format!(
                    "failed to read output from archive filter '{filter_name}': {error}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
            });

        let writer_result = match writer_handle.join() {
            Ok(res) => res,
            Err(_) => Err(CliError::fatal(format!(
                "archive filter '{filter_name}' input thread panicked"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)),
        };

        (writer_result, copy_result)
    });

    let status = child.wait().map_err(|error| {
        CliError::fatal(format!(
            "failed to wait for archive filter '{filter_name}': {error}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    if !status.success() {
        return Err(CliError::fatal(format!(
            "archive filter '{filter_name}' failed with exit status {status}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoWriteFailed));
    }

    write_res?;
    copy_res?;
    Ok(())
}

/// Parameters governing how an assembled archive entry list is emitted.
struct ArchiveWriteSpec<'a> {
    format: ResolvedFormat,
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
            match &spec.format {
                ResolvedFormat::Builtin(ArchiveFormat::Tar) => {
                    write_tar_output_with_origin(entries, None, writer, spec.mtime, spec.commit_id)?
                }
                ResolvedFormat::Builtin(ArchiveFormat::TarGz) => write_tar_gz_archive_with_origin(
                    entries,
                    None,
                    writer,
                    spec.level,
                    spec.mtime,
                    spec.commit_id,
                )?,
                ResolvedFormat::Builtin(ArchiveFormat::TarBz2) => {
                    write_tar_bz2_archive_with_origin(
                        entries,
                        None,
                        writer,
                        spec.level,
                        spec.mtime,
                        spec.commit_id,
                    )?
                }
                ResolvedFormat::Builtin(ArchiveFormat::Zip) => {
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
                ResolvedFormat::CustomTarFilter { name, command } => {
                    write_custom_tar_filter_archive(
                        name,
                        command,
                        entries,
                        writer,
                        spec.level,
                        spec.mtime,
                        spec.commit_id,
                    )?;
                }
            }
            if let Some(atomic) = staged.take() {
                atomic.commit()?;
            }
            Ok(())
        }
        None => {
            let stdout = io::stdout();
            match &spec.format {
                ResolvedFormat::Builtin(builtin) => write_archive_to_stream(
                    *builtin,
                    entries,
                    stdout,
                    spec.level,
                    spec.mtime,
                    spec.commit_id,
                    spec.empty_origin,
                ),
                ResolvedFormat::CustomTarFilter { name, command } => {
                    write_custom_tar_filter_archive(
                        name,
                        command,
                        entries,
                        stdout,
                        spec.level,
                        spec.mtime,
                        spec.commit_id,
                    )
                }
            }
        }
    }
}

/// Emit verbose paths to stderr in exact archive order, appending `/` to
/// explicit directory entries (AR-07).
fn emit_verbose_entries(entries: &[ArchiveEntry]) -> CliResult<()> {
    let mut stderr = io::stderr();
    for entry in entries {
        let normalized_path = normalize_archive_separators(&entry.path);
        let display_path = if entry.mode == TreeItemMode::Tree {
            ensure_trailing_slash(normalized_path.as_ref())
        } else {
            normalized_path.into_owned()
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

/// Classification of `--remote` / `--exec` archive execution mode.
#[derive(Debug, Clone, PartialEq, Eq)]
enum RemoteArchiveMode {
    /// Local invocation without `--remote`.
    Local,
    /// In-process current-repository `--remote=.` without `--exec`.
    CurrentRepo,
    /// External remote target (`--remote=<repo>` or explicit `--exec=<cmd>`).
    External {
        remote: String,
        exec: Option<String>,
    },
}

/// Validate `--remote` and `--exec` options (`DEFER-AR-01`, AR-10).
fn validate_remote_options(
    args: &ArchiveArgs,
    has_add_file: bool,
    has_add_virtual_file: bool,
) -> CliResult<RemoteArchiveMode> {
    let Some(remote) = args.remote.as_deref() else {
        if args.exec.is_some() {
            return Err(CliError::fatal("option '--exec' requires '--remote'")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidArguments));
        }
        return Ok(RemoteArchiveMode::Local);
    };

    if remote.is_empty() {
        return Err(
            CliError::command_usage("option '--remote' requires a non-empty value")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
    }

    if let Some(exec) = args.exec.as_deref()
        && exec.trim().is_empty()
    {
        return Err(
            CliError::command_usage("option '--exec' requires a non-empty value")
                .with_stable_code(StableErrorCode::CliInvalidArguments),
        );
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

    if remote == "." && args.exec.is_none() {
        Ok(RemoteArchiveMode::CurrentRepo)
    } else {
        Ok(RemoteArchiveMode::External {
            remote: remote.to_string(),
            exec: args.exec.clone(),
        })
    }
}

/// Write one Git pkt-line frame (`<4-hex-len><payload>`).
fn write_pkt_line<W: Write>(writer: &mut W, payload: &[u8]) -> io::Result<()> {
    let total = payload.len() + 4;
    if total > 65_520 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "pkt-line payload exceeds maximum length ({} bytes)",
                payload.len()
            ),
        ));
    }
    write!(writer, "{total:04x}")?;
    writer.write_all(payload)
}

/// Write a Git pkt-line flush packet (`0000`).
fn write_pkt_flush<W: Write>(writer: &mut W) -> io::Result<()> {
    writer.write_all(b"0000")
}

/// Result of reading one Git pkt-line length header.
#[derive(Debug, PartialEq, Eq)]
enum PktLineHeader {
    Flush,
    PayloadLen(usize),
    Eof,
}

/// Read and validate the 4-hex-digit length header of one Git pkt-line frame.
fn read_pkt_line_header<R: Read>(reader: &mut R) -> io::Result<PktLineHeader> {
    let mut header = [0u8; 4];
    let mut read_so_far = 0usize;
    while read_so_far < 4 {
        let n = reader.read(&mut header[read_so_far..])?;
        if n == 0 {
            if read_so_far == 0 {
                return Ok(PktLineHeader::Eof);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "truncated pkt-line length header",
            ));
        }
        read_so_far += n;
    }
    let hex_str = std::str::from_utf8(&header)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "non-UTF-8 pkt-line header"))?;
    let total = usize::from_str_radix(hex_str, 16).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid pkt-line hex length '{hex_str}'"),
        )
    })?;
    if total == 0 {
        return Ok(PktLineHeader::Flush);
    }
    if !(4..=65_520).contains(&total) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("out-of-range pkt-line length {total}"),
        ));
    }
    Ok(PktLineHeader::PayloadLen(total - 4))
}

/// Result of reading one Git pkt-line packet.
#[derive(Debug, PartialEq, Eq)]
enum PktLineRead {
    Flush,
    Data(Vec<u8>),
    Eof,
}

/// Read one Git pkt-line frame from `reader`.
fn read_pkt_line<R: Read>(reader: &mut R) -> io::Result<PktLineRead> {
    match read_pkt_line_header(reader)? {
        PktLineHeader::Flush => Ok(PktLineRead::Flush),
        PktLineHeader::Eof => Ok(PktLineRead::Eof),
        PktLineHeader::PayloadLen(payload_len) => {
            let mut payload = vec![0u8; payload_len];
            reader.read_exact(&mut payload)?;
            Ok(PktLineRead::Data(payload))
        }
    }
}

/// Parse an SSH endpoint (`ssh://[user@]host[:port]/path` or SCP-style
/// `[user@]host:path`) returning `(user_host, optional_port, remote_path)`.
fn parse_ssh_remote_endpoint(spec: &str) -> Option<(String, Option<u16>, String)> {
    if let Some(rest) = spec.strip_prefix("ssh://") {
        let slash = rest.find('/')?;
        let authority = &rest[..slash];
        let mut path = &rest[slash..];
        if let Some(stripped) = path.strip_prefix("/~") {
            path = stripped;
        }
        if authority.is_empty() || path.is_empty() {
            return None;
        }
        // Handle `[ipv6]:port` or `user@host:port`.
        let (user_host, port) = if let Some(bracket_end) = authority.rfind(']') {
            let after = &authority[bracket_end + 1..];
            if let Some(port_str) = after.strip_prefix(':') {
                let port = port_str.parse::<u16>().ok()?;
                (&authority[..=bracket_end], Some(port))
            } else {
                (authority, None)
            }
        } else if let Some((uh, port_str)) = authority.rsplit_once(':') {
            if let Ok(port) = port_str.parse::<u16>() {
                (uh, Some(port))
            } else {
                (authority, None)
            }
        } else {
            (authority, None)
        };
        return Some((user_host.to_string(), port, path.to_string()));
    }

    // SCP-style `[user@]host:path` (exclude Windows drive letters, URLs with `://`,
    // and paths whose prefix before `:` contains `/`).
    if spec.contains("://") || has_windows_drive_prefix_bytes(spec.as_bytes()) {
        return None;
    }
    let colon = spec.find(':')?;
    let host_part = &spec[..colon];
    let path_part = &spec[colon + 1..];
    if host_part.is_empty() || host_part.contains('/') || path_part.is_empty() {
        return None;
    }
    // If a local directory/file literally exists at `spec`, treat it as local.
    if Path::new(spec).exists() {
        return None;
    }
    Some((host_part.to_string(), None, path_part.to_string()))
}

fn shell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// Detect whether `path` is a Libra repository (worktree containing `.libra` or
/// bare Libra storage directory) and return its `--git-dir` storage path.
fn detect_local_libra_git_dir(path: &Path) -> Option<PathBuf> {
    let dot_libra = path.join(".libra");
    if dot_libra.is_dir() {
        return Some(dot_libra);
    }
    if path.join("libra.db").is_file()
        || path.join("libra.redb").is_file()
        || path.join("storage-format.json").is_file()
    {
        return Some(path.to_path_buf());
    }
    None
}

/// Detect whether `path` looks like a local Git repository (worktree with `.git`
/// or bare Git repo with `HEAD` and `objects`).
fn is_local_git_repo(path: &Path) -> bool {
    path.join(".git").exists() || (path.join("HEAD").is_file() && path.join("objects").is_dir())
}

/// Build the argument vector forwarded to a remote `upload-archive` peer or
/// remote Libra subprocess.
fn build_remote_forwarded_args(
    args: &ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
    local_filters: &[TarFilterSpec],
) -> CliResult<Vec<String>> {
    if args.list {
        validate_list_args(args, projection)?;
        return Ok(vec!["--list".to_string()]);
    }

    let (_, final_tree_prefix, compression_level) = resolve_ordered_inputs(args, projection)?;
    let mut forwarded = Vec::new();

    if let Some(raw_fmt) = args.format.as_deref() {
        let Some(fmt_str) = raw_fmt.to_str() else {
            return Err(CliError::command_usage(format!(
                "unknown archive format: '{}'",
                Path::new(raw_fmt).display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        };
        forwarded.push(format!("--format={fmt_str}"));
    } else if let Some(output) = args.output.as_deref()
        && let Some(inferred) = infer_remote_format_from_output(output, local_filters)
    {
        forwarded.push(format!("--format={inferred}"));
    }

    if let Some(level) = compression_level {
        forwarded.push(format!("-{level}"));
    }
    if args.verbose {
        forwarded.push("-v".to_string());
    }
    if let Some(prefix) = final_tree_prefix {
        let Some(prefix_str) = prefix.to_str() else {
            return Err(CliError::command_usage(format!(
                "remote archive prefix '{}' must be valid UTF-8",
                prefix.display()
            ))
            .with_stable_code(StableErrorCode::CliInvalidArguments));
        };
        forwarded.push(format!("--prefix={prefix_str}"));
    }
    if let Some(mtime) = args.mtime.as_deref() {
        let _ = parse_date(mtime).map_err(|error| {
            CliError::command_usage(format!("invalid --mtime value '{mtime}': {error}"))
                .with_stable_code(StableErrorCode::CliInvalidArguments)
        })?;
        forwarded.push(format!("--mtime={mtime}"));
    }
    if args.worktree_attributes {
        forwarded.push("--worktree-attributes".to_string());
    }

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
    forwarded.push(treeish_str.to_string());

    let utf8_pathspecs = decode_utf8_pathspecs(&args.paths)?;
    if !utf8_pathspecs.is_empty() {
        forwarded.push("--".to_string());
        forwarded.extend(utf8_pathspecs);
    }

    Ok(forwarded)
}

/// Speak Git's `upload-archive` pkt-line protocol over `child_stdin` /
/// `child_stdout`, demuxing sideband channel 1 to `output_path` (atomically) or
/// stdout, channel 2 to stderr, and channel 3 to a fatal error (`DEFER-AR-01`).
fn run_upload_archive_pkt_line_exchange<R: Read, W: Write>(
    mut peer_stdin: W,
    mut peer_stdout: R,
    forwarded_args: &[String],
    output_path: Option<&Path>,
) -> CliResult<()> {
    // Stage output file up front so invalid targets fail before remote I/O.
    let mut staged = match output_path {
        Some(path) => Some(AtomicOutputFile::create(path)?),
        None => None,
    };

    for arg in forwarded_args {
        let line = format!("argument {arg}\n");
        write_pkt_line(&mut peer_stdin, line.as_bytes()).map_err(|error| {
            CliError::fatal(format!("failed to send upload-archive argument: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    }
    write_pkt_flush(&mut peer_stdin)
        .and_then(|()| peer_stdin.flush())
        .map_err(|error| {
            CliError::fatal(format!("failed to flush upload-archive request: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    drop(peer_stdin);

    // Expect `ACK\n` (or `ACK`) followed by flush `0000`.
    match read_pkt_line(&mut peer_stdout) {
        Ok(PktLineRead::Data(ack)) if ack == b"ACK\n" || ack == b"ACK" => {}
        Ok(PktLineRead::Data(other)) => {
            let msg = libra_core::utils::shell_cmd::decode_windows_command_output(&other)
                .trim()
                .to_string();
            return Err(
                CliError::fatal(format!("remote upload-archive rejected request: {msg}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget),
            );
        }
        Ok(PktLineRead::Flush | PktLineRead::Eof) => {
            return Err(
                CliError::fatal("remote upload-archive closed connection before ACK")
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
        Err(error) => {
            return Err(
                CliError::fatal(format!("failed to read upload-archive ACK: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
    }

    match read_pkt_line(&mut peer_stdout) {
        Ok(PktLineRead::Flush) => {}
        Ok(other) => {
            return Err(CliError::fatal(format!(
                "protocol error: expected flush packet after upload-archive ACK, got {other:?}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
        Err(error) => {
            return Err(CliError::fatal(format!(
                "failed to read upload-archive flush after ACK: {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }

    let mut out_writer: Box<dyn Write> = match staged.as_mut() {
        Some(atomic) => Box::new(atomic.take_writer()?),
        None => Box::new(io::stdout()),
    };
    let mut stderr = io::stderr();

    loop {
        match read_pkt_line(&mut peer_stdout) {
            Ok(PktLineRead::Flush) | Ok(PktLineRead::Eof) => break,
            Ok(PktLineRead::Data(payload)) => {
                if payload.is_empty() {
                    continue;
                }
                match payload[0] {
                    1 => {
                        out_writer.write_all(&payload[1..]).map_err(|error| {
                            CliError::fatal(format!("failed to write remote archive data: {error}"))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::IoWriteFailed)
                        })?;
                    }
                    2 => {
                        stderr.write_all(&payload[1..]).map_err(|error| {
                            CliError::fatal(format!("failed to write remote stderr: {error}"))
                                .with_exit_code(128)
                                .with_stable_code(StableErrorCode::IoWriteFailed)
                        })?;
                    }
                    3 => {
                        let msg = libra_core::utils::shell_cmd::decode_windows_command_output(
                            &payload[1..],
                        )
                        .trim()
                        .to_string();
                        return Err(CliError::fatal(format!("remote error: {msg}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::CliInvalidTarget));
                    }
                    band => {
                        return Err(CliError::fatal(format!(
                            "protocol error: unexpected upload-archive sideband channel {band}"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed));
                    }
                }
            }
            Err(error) => {
                return Err(CliError::fatal(format!(
                    "failed to read upload-archive stream: {error}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    out_writer.flush().map_err(|error| {
        CliError::fatal(format!("failed to flush remote archive output: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    drop(out_writer);

    if let Some(atomic) = staged.take() {
        atomic.commit()?;
    }
    Ok(())
}

/// Spawn an external `upload-archive` command (`--exec`, `git-upload-archive`,
/// or `ssh ... git-upload-archive`) and drive the pkt-line exchange.
fn invoke_pkt_line_upload_archive_command(
    mut cmd: std::process::Command,
    label: &str,
    forwarded_args: &[String],
    output_path: Option<&Path>,
) -> CliResult<()> {
    use std::process::Stdio;

    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| {
            CliError::fatal(format!("failed to spawn {label}: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

    let child_stdin = child.stdin.take().ok_or_else(|| {
        CliError::fatal(format!("failed to capture stdin for {label}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;
    let child_stdout = child.stdout.take().ok_or_else(|| {
        CliError::fatal(format!("failed to capture stdout for {label}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    let exchange_result = run_upload_archive_pkt_line_exchange(
        child_stdin,
        child_stdout,
        forwarded_args,
        output_path,
    );
    let status = child.wait().map_err(|error| {
        CliError::fatal(format!("failed to wait for {label}: {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    exchange_result?;
    if !status.success() {
        return Err(
            CliError::fatal(format!("{label} failed with exit status {status}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }
    Ok(())
}

/// Execute `libra archive --remote=<repo>` for non-`.` or `--exec` targets
/// (`DEFER-AR-01`, `GAW-03` AC1).
async fn execute_external_remote_archive(
    args: &ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
    remote: &str,
    exec: Option<&str>,
) -> CliResult<()> {
    use std::process::{Command, Stdio};

    let local_filters = if !args.list && args.format.is_none() && args.output.is_some() {
        configured_tar_filters().await.unwrap_or_default()
    } else {
        Vec::new()
    };
    let forwarded_args = build_remote_forwarded_args(args, projection, &local_filters)?;
    let output_path = if args.list {
        None
    } else {
        args.output.as_deref().map(Path::new)
    };

    let resolved_target = resolve_remote_url_from_config(remote)
        .await?
        .unwrap_or_else(|| remote.to_string());

    if resolved_target.starts_with("http://") || resolved_target.starts_with("https://") {
        return Err(CliError::fatal(format!(
            "operation not supported by protocol: remote archive is not supported for '{resolved_target}'"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::Unsupported));
    }

    // 1. SSH transport (`ssh://...` or SCP-style `user@host:path`).
    if let Some((user_host, port, remote_path)) = parse_ssh_remote_endpoint(&resolved_target) {
        let upload_cmd = exec.unwrap_or("git-upload-archive");
        let remote_shell_cmd = format!("{upload_cmd} {}", shell_single_quote(&remote_path));
        let configured_ssh = crate::internal::protocol::ssh_client::configured_git_ssh_invocation()
            .map_err(|error| {
                CliError::fatal(format!("invalid SSH command configuration: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::CliInvalidTarget)
            })?;
        let mut cmd = if let Some(invocation) = configured_ssh {
            let program = {
                #[cfg(windows)]
                {
                    libra_core::utils::command_line::resolve_windows_executable_os(
                        &invocation.program,
                    )
                }
                #[cfg(not(windows))]
                {
                    invocation.program
                }
            };
            let mut c = Command::new(program);
            c.args(&invocation.args);
            c
        } else {
            let program = {
                #[cfg(windows)]
                {
                    libra_core::utils::command_line::resolve_windows_executable_os(
                        std::ffi::OsStr::new("ssh"),
                    )
                }
                #[cfg(not(windows))]
                {
                    std::ffi::OsString::from("ssh")
                }
            };
            Command::new(program)
        };
        if let Some(p) = port {
            cmd.arg("-p").arg(p.to_string());
        }
        cmd.arg(&user_host).arg(&remote_shell_cmd);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt as _;
            cmd.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
        }
        return invoke_pkt_line_upload_archive_command(
            cmd,
            &format!("ssh {upload_cmd}"),
            &forwarded_args,
            output_path,
        );
    }

    // 2. Local path or `file://` URL.
    let local_path = resolve_local_archive_path(&resolved_target)?;

    // Explicit `--exec=<cmd>` invokes the supplied upload-archive helper over
    // Git's pkt-line protocol directly (matching Git `builtin/archive.c`).
    if let Some(exec_cmd) = exec {
        #[cfg(unix)]
        let cmd = {
            let mut c = Command::new("/bin/sh");
            c.arg("-c")
                .arg(format!("{exec_cmd} \"$1\""))
                .arg("_")
                .arg(&local_path);
            c
        };
        #[cfg(windows)]
        let cmd = {
            use std::os::windows::process::CommandExt as _;

            let mut c = libra_core::utils::shell_cmd::build_git_posix_shell_command(
                exec_cmd,
                &[local_path.as_os_str().to_os_string()],
            )
            .map_err(|error| {
                CliError::fatal(format!("failed to spawn {exec_cmd}: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            c.creation_flags(crate::utils::windows_process::CREATE_NO_WINDOW);
            c
        };
        #[cfg(not(any(unix, windows)))]
        let cmd = {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(exec_cmd).arg(&local_path);
            c
        };
        return invoke_pkt_line_upload_archive_command(cmd, exec_cmd, &forwarded_args, output_path);
    }

    if !local_path.exists() {
        return Err(
            CliError::fatal(format!("remote repository '{remote}' does not exist"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::CliInvalidTarget),
        );
    }

    // 2a. Local Libra repository: spawn current `libra` binary scoped via
    // `--git-dir=<target>` with `archive --remote=.` so backend (SQLite/Redb),
    // object hash format, reachability, and `tar.*` filters stay 100% isolated.
    if let Some(target_git_dir) = detect_local_libra_git_dir(&local_path) {
        let mut staged = match output_path {
            Some(path) => Some(AtomicOutputFile::create(path)?),
            None => None,
        };
        let exe = std::env::current_exe().map_err(|error| {
            CliError::fatal(format!(
                "failed to locate current libra executable: {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let mut cmd = Command::new(exe);
        cmd.arg("--git-dir")
            .arg(&target_git_dir)
            .arg("archive")
            .arg("--remote=.");
        cmd.args(&forwarded_args);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());

        let mut child = cmd.spawn().map_err(|error| {
            CliError::fatal(format!(
                "failed to launch local remote archive worker for '{}': {error}",
                local_path.display()
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

        let mut child_stdout = child.stdout.take().ok_or_else(|| {
            CliError::fatal("failed to capture remote archive worker stdout")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

        let copy_res = match staged.as_mut() {
            Some(atomic) => {
                let mut writer = atomic.take_writer()?;
                io::copy(&mut child_stdout, &mut writer)
                    .and_then(|_| writer.flush())
                    .map_err(|error| {
                        CliError::fatal(format!("failed to write remote archive output: {error}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    })
            }
            None => {
                let mut stdout = io::stdout();
                io::copy(&mut child_stdout, &mut stdout)
                    .and_then(|_| stdout.flush())
                    .map_err(|error| {
                        CliError::fatal(format!("failed to stream remote archive output: {error}"))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    })
            }
        };

        let status = child.wait().map_err(|error| {
            CliError::fatal(format!("failed to wait for remote archive worker: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;

        copy_res?;
        if !status.success() {
            let code = status.code().unwrap_or(128);
            return Err(
                CliError::fatal(format!("remote archive failed for '{remote}'"))
                    .with_exit_code(code)
                    .with_stable_code(StableErrorCode::CliInvalidTarget),
            );
        }

        if let Some(atomic) = staged.take() {
            atomic.commit()?;
        }
        return Ok(());
    }

    // 2b. Local Git repository: delegate to `git-upload-archive` over pkt-line.
    if is_local_git_repo(&local_path) {
        // Git for Windows commonly installs `git-upload-archive.exe` under
        // libexec rather than on PATH. Prefer the direct helper when present,
        // then fall back to Git's `upload-archive` subcommand.
        let (cmd, label) = if let Some(helper) =
            crate::utils::path::find_executable_on_path(Path::new("git-upload-archive"))
        {
            let mut command = Command::new(&helper);
            command.arg(&local_path);
            (command, "git-upload-archive")
        } else if let Some(git) = crate::utils::path::find_executable_on_path(Path::new("git")) {
            let mut command = Command::new(&git);
            command.arg("upload-archive").arg(&local_path);
            (command, "git upload-archive")
        } else {
            let mut command = Command::new("git-upload-archive");
            command.arg(&local_path);
            (command, "git-upload-archive")
        };
        return invoke_pkt_line_upload_archive_command(cmd, label, &forwarded_args, output_path);
    }

    Err(CliError::fatal(format!(
        "remote '{remote}' does not appear to be a Libra or Git repository"
    ))
    .with_exit_code(128)
    .with_stable_code(StableErrorCode::CliInvalidTarget))
}

/// Resolve a local archive target, decoding `file://` URLs with the same
/// platform path rules as standard URL handling (so `file:///D:/repo` becomes
/// `D:\repo` on Windows instead of the invalid POSIX-like `/D:/repo`).
fn resolve_local_archive_path(target: &str) -> CliResult<PathBuf> {
    let is_file_url = target
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file:"));
    if !is_file_url {
        return Ok(PathBuf::from(target));
    }
    let url = url::Url::parse(target).map_err(|error| {
        CliError::fatal(format!("invalid file URL '{target}': {error}"))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;
    url.to_file_path().map_err(|()| {
        CliError::fatal(format!(
            "file URL '{target}' does not identify a local filesystem path"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::CliInvalidTarget)
    })
}

/// Maximum number of `argument <arg>` pkt-lines accepted by `upload-archive`.
const MAX_UPLOAD_ARCHIVE_ARGS: usize = 4096;
/// Maximum aggregate request payload bytes accepted by `upload-archive` (1 MiB).
const MAX_UPLOAD_ARCHIVE_ARG_BYTES: usize = 1024 * 1024;
/// Maximum stderr bytes retained from the `upload-archive` child process (1 MiB).
/// Excess stderr is still drained to EOF so pipe writes never deadlock.
const MAX_UPLOAD_ARCHIVE_STDERR_BYTES: usize = 1024 * 1024;
/// Maximum sideband payload bytes per pkt-line (`4 + 1 + 65_515 == 65_520`).
const MAX_SIDEBAND_CHUNK: usize = 65_515;
const STDERR_TRUNCATED_SUFFIX: &[u8] = b"\n... (stderr truncated)\n";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UploadArchiveLimits {
    max_args: usize,
    max_arg_bytes: usize,
    max_stderr_bytes: usize,
}

impl Default for UploadArchiveLimits {
    fn default() -> Self {
        Self {
            max_args: MAX_UPLOAD_ARCHIVE_ARGS,
            max_arg_bytes: MAX_UPLOAD_ARCHIVE_ARG_BYTES,
            max_stderr_bytes: MAX_UPLOAD_ARCHIVE_STDERR_BYTES,
        }
    }
}

struct BoundedStderrCapture {
    bytes: Vec<u8>,
    truncated: bool,
    read_err: Option<io::Error>,
}

fn truncate_str_prefix(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn truncate_bytes_best_effort_utf8(bytes: &[u8], max_bytes: usize) -> &[u8] {
    if bytes.len() <= max_bytes {
        return bytes;
    }
    let min_end = max_bytes.saturating_sub(3);
    let mut end = max_bytes;
    while end > min_end && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    if end == min_end && (bytes[end] & 0b1100_0000) == 0b1000_0000 {
        &bytes[..max_bytes]
    } else {
        &bytes[..end]
    }
}

/// Write a pre-ACK `NACK <reason>\n` pkt-line followed by flush `0000`,
/// safely truncating overly long messages to stay within pkt-line bounds.
fn write_upload_archive_nack_and_flush<W: Write>(output: &mut W, reason: &str) {
    // Reserve bytes for `"NACK "` (5) and `"\n"` (1) within max payload 65_516.
    const MAX_REASON_BYTES: usize = 65_510;
    let bounded = truncate_str_prefix(reason, MAX_REASON_BYTES);
    let msg = format!("NACK {bounded}\n");
    let _ = write_pkt_line(output, msg.as_bytes());
    let _ = write_pkt_flush(output);
    let _ = output.flush();
}

/// Write a post-ACK sideband channel-3 error packet (`\x03` + bounded summary)
/// followed by flush `0000`.
fn write_sideband_error_and_flush<W: Write>(
    output: &mut W,
    stderr_bytes: &[u8],
    truncated: bool,
) -> io::Result<()> {
    let raw = if stderr_bytes.is_empty() {
        b"upload-archive: archiver died with error\n".as_slice()
    } else {
        stderr_bytes
    };
    let needs_truncation = truncated || raw.len() > MAX_SIDEBAND_CHUNK;
    let mut packet = Vec::new();
    packet.push(3u8);
    if !needs_truncation {
        packet.extend_from_slice(raw);
    } else {
        let prefix_budget = MAX_SIDEBAND_CHUNK.saturating_sub(STDERR_TRUNCATED_SUFFIX.len());
        let prefix = truncate_bytes_best_effort_utf8(raw, prefix_budget);
        packet.extend_from_slice(prefix);
        packet.extend_from_slice(STDERR_TRUNCATED_SUFFIX);
    }
    write_pkt_line(output, &packet)?;
    write_pkt_flush(output)?;
    output.flush()
}

/// Drain a child's stderr pipe completely to EOF while retaining at most
/// `max_bytes` in RAM so large stderr output can neither deadlock the pipe nor
/// exhaust memory.
fn drain_bounded_stderr<R: Read>(mut reader: R, max_bytes: usize) -> BoundedStderrCapture {
    let mut bytes = Vec::new();
    let mut truncated = false;
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => {
                return BoundedStderrCapture {
                    bytes,
                    truncated,
                    read_err: None,
                };
            }
            Ok(n) => {
                if bytes.len() < max_bytes {
                    let keep = (max_bytes - bytes.len()).min(n);
                    bytes.extend_from_slice(&buf[..keep]);
                    if keep < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => {
                return BoundedStderrCapture {
                    bytes,
                    truncated,
                    read_err: Some(err),
                };
            }
        }
    }
}

/// Server-side `upload-archive` pkt-line protocol handler (`DEFER-AR-01`):
/// reads bounded `argument <arg>\n` pkt-lines until flush `0000`, emits `ACK\n`
/// followed by `0000`, spawns `libra --git-dir=<repo> archive --remote=. <args>`,
/// and streams stdout on sideband channel 1 while draining bounded stderr on a
/// scoped thread (emitting channel 2 on exit 0 or channel 3 on failure),
/// terminating with `0000`.
pub async fn execute_upload_archive(directory: &Path) -> CliResult<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_upload_archive_server_io(directory, stdin.lock(), stdout.lock())
}

fn run_upload_archive_server_io<R: Read, W: Write>(
    directory: &Path,
    input: R,
    output: W,
) -> CliResult<()> {
    use std::process::Command;

    run_upload_archive_server_with_command_builder(
        directory,
        input,
        output,
        UploadArchiveLimits::default(),
        |target_git_dir, received_args| {
            let exe = std::env::current_exe().map_err(|error| {
                CliError::fatal(format!(
                    "failed to locate current libra executable: {error}"
                ))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed)
            })?;
            let mut cmd = Command::new(exe);
            cmd.arg("--git-dir")
                .arg(target_git_dir)
                .arg("archive")
                .arg("--remote=.")
                .args(received_args);
            Ok(cmd)
        },
    )
}

fn run_upload_archive_server_with_command_builder<R, W, F>(
    directory: &Path,
    mut input: R,
    mut output: W,
    limits: UploadArchiveLimits,
    build_command: F,
) -> CliResult<()>
where
    R: Read,
    W: Write,
    F: FnOnce(&Path, &[String]) -> CliResult<std::process::Command>,
{
    use std::process::Stdio;

    let Some(target_git_dir) = detect_local_libra_git_dir(directory) else {
        write_upload_archive_nack_and_flush(
            &mut output,
            &format!("'{}' is not a Libra repository", directory.display()),
        );
        return Err(CliError::fatal(format!(
            "'{}' does not appear to be a Libra repository",
            directory.display()
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::RepoNotFound));
    };

    let mut received_args = Vec::new();
    let mut total_arg_bytes = 0usize;
    loop {
        match read_pkt_line_header(&mut input) {
            Ok(PktLineHeader::Flush) | Ok(PktLineHeader::Eof) => break,
            Ok(PktLineHeader::PayloadLen(payload_len)) => {
                if received_args.len() >= limits.max_args {
                    let reason = format!(
                        "upload-archive request exceeds argument count limit ({})",
                        limits.max_args
                    );
                    write_upload_archive_nack_and_flush(&mut output, &reason);
                    return Err(CliError::command_usage(reason)
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                }
                let Some(next_bytes) = total_arg_bytes
                    .checked_add(payload_len)
                    .filter(|&n| n <= limits.max_arg_bytes)
                else {
                    let reason = format!(
                        "upload-archive request exceeds aggregate argument byte limit ({} bytes)",
                        limits.max_arg_bytes
                    );
                    write_upload_archive_nack_and_flush(&mut output, &reason);
                    return Err(CliError::command_usage(reason)
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                };

                let mut payload = Vec::new();
                payload.try_reserve_exact(payload_len).map_err(|_| {
                    let reason = "insufficient memory to read upload-archive request";
                    write_upload_archive_nack_and_flush(&mut output, reason);
                    CliError::fatal(reason)
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed)
                })?;
                payload.resize(payload_len, 0);
                if let Err(error) = input.read_exact(&mut payload) {
                    let reason = format!("failed to read upload-archive request: {error}");
                    write_upload_archive_nack_and_flush(&mut output, &reason);
                    return Err(CliError::fatal(reason)
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed));
                }
                total_arg_bytes = next_bytes;

                let text = match std::str::from_utf8(&payload) {
                    Ok(text) => text,
                    Err(_) => {
                        let reason = "non-UTF-8 argument in upload-archive request";
                        write_upload_archive_nack_and_flush(&mut output, reason);
                        return Err(CliError::fatal(reason)
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::CliInvalidArguments));
                    }
                };
                let trimmed = text.strip_suffix('\n').unwrap_or(text);
                let Some(arg) = trimmed.strip_prefix("argument ") else {
                    let reason = format!(
                        "upload-archive protocol error: expected 'argument <arg>', got '{trimmed}'"
                    );
                    write_upload_archive_nack_and_flush(&mut output, &reason);
                    return Err(CliError::fatal(reason)
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::CliInvalidArguments));
                };
                if arg == "-o"
                    || arg == "--output"
                    || arg.starts_with("--output=")
                    || arg == "--remote"
                    || arg.starts_with("--remote=")
                    || arg == "--exec"
                    || arg.starts_with("--exec=")
                    || arg == "--add-file"
                    || arg.starts_with("--add-file=")
                    || arg == "--add-virtual-file"
                    || arg.starts_with("--add-virtual-file=")
                {
                    let reason = format!("option '{arg}' is not allowed in upload-archive");
                    write_upload_archive_nack_and_flush(&mut output, &reason);
                    return Err(CliError::command_usage(reason).with_exit_code(128));
                }
                received_args.push(arg.to_string());
            }
            Err(error) => {
                let reason = format!("failed to read upload-archive request: {error}");
                write_upload_archive_nack_and_flush(&mut output, &reason);
                return Err(CliError::fatal(reason)
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed));
            }
        }
    }

    let mut cmd = match build_command(&target_git_dir, &received_args) {
        Ok(cmd) => cmd,
        Err(err) => {
            write_upload_archive_nack_and_flush(&mut output, &err.to_string());
            return Err(err);
        }
    };

    write_pkt_line(&mut output, b"ACK\n")
        .and_then(|()| write_pkt_flush(&mut output))
        .and_then(|()| output.flush())
        .map_err(|error| {
            CliError::fatal(format!("failed to write upload-archive ACK: {error}"))
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(error) => {
            let msg = format!("failed to run local archive generator: {error}\n");
            let _ = write_sideband_error_and_flush(&mut output, msg.as_bytes(), false);
            return Err(
                CliError::fatal(format!("failed to run local archive generator: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoReadFailed),
            );
        }
    };

    let (Some(mut child_stdout), Some(child_stderr)) = (child.stdout.take(), child.stderr.take())
    else {
        let _ = child.kill();
        let _ = child.wait();
        let _ = write_sideband_error_and_flush(
            &mut output,
            b"upload-archive: failed to capture archiver pipes\n",
            false,
        );
        return Err(
            CliError::fatal("failed to capture local archive generator pipes")
                .with_exit_code(128)
                .with_stable_code(StableErrorCode::IoReadFailed),
        );
    };

    let mut stream_err: Option<(CliError, bool)> = None;
    let stderr_capture = std::thread::scope(|scope| {
        let stderr_handle =
            scope.spawn(move || drain_bounded_stderr(child_stderr, limits.max_stderr_bytes));

        let mut packet_buf = vec![0u8; 1 + MAX_SIDEBAND_CHUNK];
        packet_buf[0] = 1u8;
        loop {
            match child_stdout.read(&mut packet_buf[1..]) {
                Ok(0) => break,
                Ok(n) => {
                    if let Err(error) = write_pkt_line(&mut output, &packet_buf[..1 + n]) {
                        stream_err = Some((
                            CliError::fatal(format!(
                                "failed to write sideband archive data: {error}"
                            ))
                            .with_exit_code(128)
                            .with_stable_code(StableErrorCode::IoWriteFailed),
                            true,
                        ));
                        break;
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    stream_err = Some((
                        CliError::fatal(format!(
                            "failed to read local archive generator stdout: {error}"
                        ))
                        .with_exit_code(128)
                        .with_stable_code(StableErrorCode::IoReadFailed),
                        false,
                    ));
                    break;
                }
            }
        }
        drop(child_stdout);
        if stream_err.is_some() {
            let _ = child.kill();
        }

        match stderr_handle.join() {
            Ok(capture) => capture,
            Err(_) => BoundedStderrCapture {
                bytes: b"upload-archive: stderr reader thread panicked\n".to_vec(),
                truncated: false,
                read_err: Some(io::Error::other("stderr reader thread panicked")),
            },
        }
    });

    let status = child.wait().map_err(|error| {
        if stream_err.is_none() {
            let msg = format!("upload-archive: failed to wait for archiver: {error}\n");
            let _ = write_sideband_error_and_flush(&mut output, msg.as_bytes(), false);
        }
        CliError::fatal(format!(
            "failed to wait for local archive generator: {error}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;

    if let Some((err, wire_broken)) = stream_err {
        if !wire_broken {
            let _ = write_sideband_error_and_flush(
                &mut output,
                b"upload-archive: failed reading archive output\n",
                false,
            );
        }
        return Err(err);
    }

    if let Some(error) = stderr_capture.read_err {
        let msg = format!("upload-archive: failed reading archiver stderr: {error}\n");
        let _ = write_sideband_error_and_flush(&mut output, msg.as_bytes(), false);
        return Err(CliError::fatal(format!(
            "failed to read local archive generator stderr: {error}"
        ))
        .with_exit_code(128)
        .with_stable_code(StableErrorCode::IoReadFailed));
    }

    if !status.success() {
        let _ = write_sideband_error_and_flush(
            &mut output,
            &stderr_capture.bytes,
            stderr_capture.truncated,
        );
        return Err(CliError::fatal("upload-archive: archiver died with error")
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::CliInvalidTarget));
    }

    if !stderr_capture.bytes.is_empty() {
        for chunk in stderr_capture.bytes.chunks(MAX_SIDEBAND_CHUNK) {
            let mut packet = Vec::with_capacity(1 + chunk.len());
            packet.push(2u8);
            packet.extend_from_slice(chunk);
            write_pkt_line(&mut output, &packet).map_err(|error| {
                CliError::fatal(format!("failed to write sideband stderr: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
        if stderr_capture.truncated {
            let mut packet = Vec::with_capacity(1 + STDERR_TRUNCATED_SUFFIX.len());
            packet.push(2u8);
            packet.extend_from_slice(STDERR_TRUNCATED_SUFFIX);
            write_pkt_line(&mut output, &packet).map_err(|error| {
                CliError::fatal(format!("failed to write sideband stderr: {error}"))
                    .with_exit_code(128)
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        }
    }

    write_pkt_flush(&mut output)
        .and_then(|()| output.flush())
        .map_err(|error| {
            CliError::fatal(format!(
                "failed to write upload-archive trailer flush: {error}"
            ))
            .with_exit_code(128)
            .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
    Ok(())
}

fn validate_list_args(
    args: &ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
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
    Ok(())
}

/// Execute `libra archive --list` (or `--remote=. --list`) with strict
/// validation before writing any bytes to stdout (AR-08, AR-09, AR-10, AR-18, AR-19).
async fn execute_list(
    args: &ArchiveArgs,
    projection: Option<&ArchiveArgvProjection>,
    is_remote: bool,
) -> CliResult<()> {
    validate_list_args(args, projection)?;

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

    let remote_mode = validate_remote_options(&args, has_add_file, has_add_virtual_file)?;

    if let RemoteArchiveMode::External { remote, exec } = remote_mode {
        return execute_external_remote_archive(&args, projection, &remote, exec.as_deref()).await;
    }

    let is_remote = matches!(remote_mode, RemoteArchiveMode::CurrentRepo);

    if args.list {
        return execute_list(&args, projection, is_remote).await;
    }

    // Fail closed if `--attr-source` / `GIT_ATTR_SOURCE` points to an empty or
    // unresolvable tree-ish, matching Git (`GIC-09` / `TC-1065`).
    crate::utils::attributes::resolve_and_cache_effective_attr_source()
        .await
        .map_err(|msg| {
            CliError::fatal(msg)
                .with_stable_code(StableErrorCode::CliInvalidTarget)
                .with_exit_code(128)
        })?;

    let custom_filters = if args.format.is_some() || args.output.is_some() {
        configured_tar_filters().await?
    } else {
        Vec::new()
    };
    let format = resolve_format_with_filters(&args, &custom_filters, is_remote)?;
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

    let attr_matcher = load_archive_attribute_matcher(args.worktree_attributes, &raw_leaves)?;

    let matched_leaves = filter_entries_by_pathspecs_with_dirs_and_attrs(
        raw_leaves,
        &tree_dirs,
        &utf8_pathspecs,
        &attr_matcher,
    )?;
    let had_matched_leaves = !matched_leaves.is_empty();
    let surviving_leaves =
        filter_export_ignored_entries_by_tree_matcher(matched_leaves, &attr_matcher);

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
        // Apply `export-subst` `$Format:...$` placeholder substitution for
        // commit-origin regular blobs (`DEFER-AR-02`).
        let source = if let (Some(commit_id), Some(commit)) =
            (target.origin.commit_id(), target.commit.as_ref())
            && matches!(leaf.mode, TreeItemMode::Blob | TreeItemMode::BlobExecutable)
            && attr_matcher.is_export_subst(&leaf.path)
        {
            let raw_bytes = load_entry_bytes_bounded(&leaf, MAX_ARCHIVE_BLOB_BYTES)?;
            let expanded = apply_export_subst(&raw_bytes, &commit_id, commit);
            ArchiveSource::Inline(expanded)
        } else {
            leaf.source
        };
        entries.push(ArchiveEntry {
            path: full_path,
            source,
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

    #[cfg(windows)]
    #[test]
    fn normalize_archive_separators_uses_forward_slashes() {
        let normalized = normalize_archive_separators(Path::new(r"pre\a\bin\sh"));
        assert_eq!(normalized.as_ref(), Path::new("pre/a/bin/sh"));

        let portable = normalize_archive_separators(Path::new("pre/a/bin/sh"));
        assert!(matches!(portable, Cow::Borrowed(_)));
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
        assert_eq!(&buf[..b"PaxHeaders.0/".len()], b"PaxHeaders.0/");
        assert_eq!(buf[156], b'x');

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

            let error = append_tar_entry_with_pax(
                &mut builder,
                Path::new("link"),
                tar::EntryType::Symlink,
                0o644,
                0,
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

    #[test]
    fn resolve_local_archive_path_parses_file_urls_with_platform_rules() {
        #[cfg(windows)]
        {
            assert_eq!(
                resolve_local_archive_path("file:///D:/repo").expect("Windows file URL"),
                PathBuf::from(r"D:\repo")
            );
            assert_eq!(
                resolve_local_archive_path("file:///D:/My%20Repo").expect("percent-decoded URL"),
                PathBuf::from(r"D:\My Repo")
            );
        }
        #[cfg(not(windows))]
        {
            assert_eq!(
                resolve_local_archive_path("file:///tmp/repo").expect("POSIX file URL"),
                PathBuf::from("/tmp/repo")
            );
        }
        assert_eq!(
            resolve_local_archive_path("C:/windows/repo").expect("plain local path"),
            PathBuf::from("C:/windows/repo")
        );
    }

    #[test]
    fn parse_ssh_remote_endpoint_handles_ssh_urls_scp_and_local_paths() {
        assert_eq!(
            parse_ssh_remote_endpoint("ssh://alice@example.com:2222/srv/repo.git"),
            Some((
                "alice@example.com".to_string(),
                Some(2222),
                "/srv/repo.git".to_string()
            ))
        );
        assert_eq!(
            parse_ssh_remote_endpoint("git@github.com:org/repo.git"),
            Some((
                "git@github.com".to_string(),
                None,
                "org/repo.git".to_string()
            ))
        );
        assert_eq!(
            parse_ssh_remote_endpoint("https://example.com/repo.git"),
            None
        );
        assert_eq!(parse_ssh_remote_endpoint("file:///tmp/repo"), None);
        assert_eq!(parse_ssh_remote_endpoint("./relative/repo"), None);
        assert_eq!(parse_ssh_remote_endpoint("C:/windows/repo"), None);
    }

    #[test]
    fn pkt_line_exchange_demuxes_sideband_and_rejects_channel_three() {
        let mut fake_server_out = Vec::new();
        write_pkt_line(&mut fake_server_out, b"ACK\n").expect("write ACK");
        write_pkt_flush(&mut fake_server_out).expect("write ACK flush");
        let mut ch1 = vec![1u8];
        ch1.extend_from_slice(b"ARCHIVE_PAYLOAD");
        write_pkt_line(&mut fake_server_out, &ch1).expect("write ch1");
        let mut ch2 = vec![2u8];
        ch2.extend_from_slice(b"remote progress\n");
        write_pkt_line(&mut fake_server_out, &ch2).expect("write ch2");
        write_pkt_flush(&mut fake_server_out).expect("write end flush");

        let dir = tempdir().expect("tempdir");
        let out_file = dir.path().join("remote.tar");
        let mut sent = Vec::new();
        run_upload_archive_pkt_line_exchange(
            &mut sent,
            Cursor::new(fake_server_out),
            &["--format=tar".to_string(), "HEAD".to_string()],
            Some(&out_file),
        )
        .expect("pkt-line exchange should succeed");

        assert_eq!(
            std::fs::read(&out_file).expect("read out"),
            b"ARCHIVE_PAYLOAD"
        );
        let sent_str = String::from_utf8(sent).expect("utf8 request");
        assert!(sent_str.contains("argument --format=tar\n"));
        assert!(sent_str.contains("argument HEAD\n"));
        assert!(sent_str.ends_with("0000"));

        // Channel 3 fatal error must fail closed without committing output.
        let mut err_server_out = Vec::new();
        write_pkt_line(&mut err_server_out, b"ACK\n").expect("write ACK");
        write_pkt_flush(&mut err_server_out).expect("write flush");
        let mut ch3 = vec![3u8];
        ch3.extend_from_slice(b"archiver died\n");
        write_pkt_line(&mut err_server_out, &ch3).expect("write ch3");
        write_pkt_flush(&mut err_server_out).expect("write flush");

        let fail_file = dir.path().join("should-not-exist.tar");
        let err = run_upload_archive_pkt_line_exchange(
            Vec::new(),
            Cursor::new(err_server_out),
            &["HEAD".to_string()],
            Some(&fail_file),
        )
        .expect_err("channel 3 must fail closed");
        assert!(err.to_string().contains("archiver died"));
        assert!(!fail_file.exists());
    }

    #[test]
    fn pax_extended_header_emits_xheader_for_long_path_and_linkpath() {
        let long_path = format!("{}/file.txt", "a".repeat(120));
        let long_target = "t".repeat(130);
        let entries = vec![
            ArchiveEntry {
                path: PathBuf::from(&long_path),
                source: ArchiveSource::Inline(b"hello pax\n".to_vec()),
                mode: TreeItemMode::Blob,
            },
            ArchiveEntry {
                path: PathBuf::from("sym"),
                source: ArchiveSource::Inline(long_target.as_bytes().to_vec()),
                mode: TreeItemMode::Link,
            },
        ];

        let mut tar_bytes = Vec::new();
        write_tar_archive(&entries, None, &mut tar_bytes, 1_700_000_000).expect("write tar");

        // Verify raw blocks include POSIX PAX extended header typeflag `'x'`.
        let mut saw_xheader = false;
        for block in tar_bytes.as_chunks::<512>().0 {
            if block.iter().all(|&b| b == 0) {
                break;
            }
            if block[156] == b'x' {
                saw_xheader = true;
                break;
            }
        }
        assert!(saw_xheader, "long path/linkpath must emit PAX 'x' header");

        let mut archive = tar::Archive::new(Cursor::new(tar_bytes));
        let mut parsed = Vec::new();
        for item in archive.entries().expect("tar entries") {
            let mut entry = item.expect("entry");
            let path = entry.path().expect("path").into_owned();
            let link = entry.link_name().expect("link").map(|l| l.into_owned());
            let mut body = Vec::new();
            entry.read_to_end(&mut body).expect("read body");
            parsed.push((path, link, body));
        }
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].0, PathBuf::from(&long_path));
        assert_eq!(parsed[0].2, b"hello pax\n");
        assert_eq!(parsed[1].0, PathBuf::from("sym"));
        assert_eq!(parsed[1].1, Some(PathBuf::from(&long_target)));
    }

    #[test]
    fn apply_export_subst_expands_commit_placeholders_and_leaves_unclosed_literal() {
        let tree_id = crate::internal::object_format::parse_repo_oid(
            "4b825dc642cb6eb9a060e54bf8d69288fbee4904",
        )
        .expect("tree oid");
        let commit = Commit::from_tree_id(tree_id, vec![], "subject line\n\nbody line\n");
        let commit_id = commit.id;
        let input =
            b"id=$Format:%H$ short=$Format:%h$ subj=$Format:%s$ pct=$Format:%%$ raw=$Format:%H\n";
        let output = apply_export_subst(input, &commit_id, &commit);
        let text = String::from_utf8(output).expect("utf8");
        let full = commit_id.to_string();
        assert_eq!(
            text,
            format!(
                "id={full} short={} subj=subject line pct=% raw=$Format:%H\n",
                &full[..7]
            )
        );
    }

    fn make_fake_libra_repo_dir() -> tempfile::TempDir {
        let dir = tempdir().expect("tempdir");
        std::fs::create_dir_all(dir.path().join(".libra")).expect("mkdir .libra");
        dir
    }

    fn decode_all_pkt_lines(mut wire: &[u8]) -> Vec<PktLineRead> {
        let mut packets = Vec::new();
        loop {
            match read_pkt_line(&mut wire).expect("valid pkt-line") {
                PktLineRead::Eof => break,
                pkt => packets.push(pkt),
            }
        }
        packets
    }

    struct CountingReader<R> {
        inner: R,
        bytes_read: usize,
    }

    impl<R: Read> Read for CountingReader<R> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.inner.read(buf)?;
            self.bytes_read += n;
            Ok(n)
        }
    }

    #[test]
    fn upload_archive_rejects_excessive_arg_count_without_spawning_child() {
        let repo = make_fake_libra_repo_dir();

        // Build request with MAX_UPLOAD_ARCHIVE_ARGS + 100 packets; server must
        // stop immediately on packet MAX_UPLOAD_ARCHIVE_ARGS + 1 without draining
        // the trailing packets or spawning any child.
        let mut request = Vec::new();
        for idx in 0..(MAX_UPLOAD_ARCHIVE_ARGS + 100) {
            write_pkt_line(&mut request, format!("argument arg{idx}\n").as_bytes())
                .expect("write arg pkt");
        }
        write_pkt_flush(&mut request).expect("write flush");
        let full_request_len = request.len();

        let mut reader = CountingReader {
            inner: Cursor::new(request),
            bytes_read: 0,
        };
        let mut response = Vec::new();
        let mut spawned = false;

        let err = run_upload_archive_server_with_command_builder(
            repo.path(),
            &mut reader,
            &mut response,
            UploadArchiveLimits::default(),
            |_, _| {
                spawned = true;
                Ok(std::process::Command::new("false"))
            },
        )
        .expect_err("exceeding MAX_UPLOAD_ARCHIVE_ARGS must fail closed");

        assert!(
            !spawned,
            "child command must never be built/spawned when arg count exceeds cap"
        );
        assert!(
            reader.bytes_read < full_request_len,
            "server must stop reading immediately upon exceeding arg count cap ({} vs {})",
            reader.bytes_read,
            full_request_len
        );
        assert!(
            err.to_string().contains("argument count limit"),
            "unexpected error: {err}"
        );

        let packets = decode_all_pkt_lines(&response);
        assert_eq!(
            packets.len(),
            2,
            "expected NACK packet + flush: {packets:?}"
        );
        match &packets[0] {
            PktLineRead::Data(msg) => {
                let text = String::from_utf8_lossy(msg);
                assert!(
                    text.starts_with("NACK ") && text.contains("argument count limit"),
                    "expected NACK error packet, got: {text:?}"
                );
            }
            other => panic!("expected NACK data packet, got {other:?}"),
        }
        assert_eq!(packets[1], PktLineRead::Flush);

        // Client pkt-line handler must reject this NACK response cleanly.
        let client_err = run_upload_archive_pkt_line_exchange(
            Vec::new(),
            Cursor::new(response),
            &["HEAD".to_string()],
            None,
        )
        .expect_err("client must reject NACK response");
        assert!(client_err.to_string().contains("argument count limit"));
    }

    #[test]
    fn upload_archive_rejects_excessive_aggregate_arg_bytes_without_spawning_child() {
        let repo = make_fake_libra_repo_dir();

        // 20 packets of ~60 KiB each (~1.2 MiB > 1 MiB cap) + trailing packets.
        let big_arg = "a".repeat(60_000);
        let mut request = Vec::new();
        for _ in 0..25 {
            write_pkt_line(&mut request, format!("argument {big_arg}\n").as_bytes())
                .expect("write big arg pkt");
        }
        write_pkt_flush(&mut request).expect("write flush");
        let full_request_len = request.len();

        let mut reader = CountingReader {
            inner: Cursor::new(request),
            bytes_read: 0,
        };
        let mut response = Vec::new();
        let mut spawned = false;

        let err = run_upload_archive_server_with_command_builder(
            repo.path(),
            &mut reader,
            &mut response,
            UploadArchiveLimits::default(),
            |_, _| {
                spawned = true;
                Ok(std::process::Command::new("false"))
            },
        )
        .expect_err("exceeding MAX_UPLOAD_ARCHIVE_ARG_BYTES must fail closed");

        assert!(
            !spawned,
            "child command must never be built/spawned when arg bytes exceed cap"
        );
        assert!(
            reader.bytes_read <= MAX_UPLOAD_ARCHIVE_ARG_BYTES + 128
                && reader.bytes_read < full_request_len,
            "server must stop reading immediately upon exceeding arg byte cap (read {} of {})",
            reader.bytes_read,
            full_request_len
        );
        assert!(
            err.to_string().contains("aggregate argument byte limit"),
            "unexpected error: {err}"
        );

        let packets = decode_all_pkt_lines(&response);
        assert_eq!(
            packets.len(),
            2,
            "expected NACK packet + flush: {packets:?}"
        );
        match &packets[0] {
            PktLineRead::Data(msg) => {
                let text = String::from_utf8_lossy(msg);
                assert!(
                    text.starts_with("NACK ") && text.contains("aggregate argument byte limit"),
                    "expected NACK byte-limit packet, got: {text:?}"
                );
            }
            other => panic!("expected NACK data packet, got {other:?}"),
        }
        assert_eq!(packets[1], PktLineRead::Flush);
    }

    #[cfg(unix)]
    #[test]
    fn upload_archive_streams_multi_chunk_sideband_output_over_65k() {
        let repo = make_fake_libra_repo_dir();

        let mut request = Vec::new();
        write_pkt_line(&mut request, b"argument --format=tar\n").expect("write fmt");
        write_pkt_line(&mut request, b"argument HEAD\n").expect("write treeish");
        write_pkt_flush(&mut request).expect("write flush");

        // Emit exactly 204,800 bytes (200 KiB > 3 * 65,515) on stdout + progress on stderr.
        let line = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"; // 64 B
        let expected_payload = line.repeat(3200).into_bytes(); // 204,800 bytes
        let script = format!(
            "line='{line}'\n\
             k=\"$line$line$line$line$line$line$line$line$line$line$line$line$line$line$line$line\"\n\
             b=\"$k$k$k$k$k$k$k$k\"\n\
             i=0\n\
             while [ $i -lt 25 ]; do\n\
               printf '%s' \"$b\"\n\
               i=$((i + 1))\n\
             done\n\
             printf 'streaming progress ok\\n' >&2\n"
        );

        let mut response = Vec::new();
        let mut seen_args = Vec::new();
        run_upload_archive_server_with_command_builder(
            repo.path(),
            Cursor::new(request),
            &mut response,
            UploadArchiveLimits::default(),
            |_git_dir, args| {
                seen_args = args.to_vec();
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                Ok(cmd)
            },
        )
        .expect("streaming upload-archive must succeed");

        assert_eq!(seen_args, vec!["--format=tar", "HEAD"]);

        let packets = decode_all_pkt_lines(&response);
        assert!(
            packets.len() >= 6,
            "expected ACK, flush, >=4 ch1, ch2, flush: len={}",
            packets.len()
        );
        assert_eq!(packets[0], PktLineRead::Data(b"ACK\n".to_vec()));
        assert_eq!(packets[1], PktLineRead::Flush);
        assert_eq!(packets.last(), Some(&PktLineRead::Flush));

        let mut ch1_packet_count = 0usize;
        let mut reassembled_stdout = Vec::new();
        let mut reassembled_stderr = Vec::new();
        for pkt in &packets[2..packets.len() - 1] {
            match pkt {
                PktLineRead::Data(payload) => {
                    assert!(!payload.is_empty());
                    assert!(
                        payload.len() <= 1 + MAX_SIDEBAND_CHUNK,
                        "sideband packet exceeded max chunk size: {}",
                        payload.len()
                    );
                    match payload[0] {
                        1 => {
                            ch1_packet_count += 1;
                            reassembled_stdout.extend_from_slice(&payload[1..]);
                        }
                        2 => reassembled_stderr.extend_from_slice(&payload[1..]),
                        band => panic!("unexpected sideband channel {band}"),
                    }
                }
                other => panic!("unexpected packet inside sideband stream: {other:?}"),
            }
        }
        assert!(
            ch1_packet_count >= 4,
            "200 KiB stdout must emit >= 4 channel-1 packets, got {ch1_packet_count}"
        );
        assert_eq!(reassembled_stdout, expected_payload);
        assert_eq!(reassembled_stderr, b"streaming progress ok\n");

        // Also confirm full compatibility with the client pkt-line demuxer.
        let out_dir = tempdir().expect("out tempdir");
        let out_file = out_dir.path().join("streamed.tar");
        run_upload_archive_pkt_line_exchange(
            Vec::new(),
            Cursor::new(response),
            &["--format=tar".to_string(), "HEAD".to_string()],
            Some(&out_file),
        )
        .expect("client must demux streamed multi-chunk response cleanly");
        assert_eq!(
            std::fs::read(&out_file).expect("read demuxed archive"),
            expected_payload
        );
    }

    #[cfg(unix)]
    #[test]
    fn upload_archive_child_failure_emits_bounded_channel_three_without_deadlock() {
        let repo = make_fake_libra_repo_dir();

        let mut request = Vec::new();
        write_pkt_line(&mut request, b"argument HEAD\n").expect("write arg");
        write_pkt_flush(&mut request).expect("write flush");

        // Write 128 KiB (> 64 KiB pipe buffer) to stderr while max_stderr_bytes
        // is 256, proving concurrent draining prevents pipe deadlock AND emits
        // a single bounded channel-3 packet + flush on non-zero exit.
        let err_line = "ERR_PAYLOAD_0123456789abcdef0123456789abcdef0123456789abcdef012\n"; // 64 B
        let script = format!(
            "line='{err_line}'\n\
             k=\"$line$line$line$line$line$line$line$line$line$line$line$line$line$line$line$line\"\n\
             b=\"$k$k$k$k$k$k$k$k\"\n\
             i=0\n\
             while [ $i -lt 16 ]; do\n\
               printf '%s' \"$b\" >&2\n\
               i=$((i + 1))\n\
             done\n\
             exit 1\n"
        );

        let mut response = Vec::new();
        let limits = UploadArchiveLimits {
            max_stderr_bytes: 256,
            ..UploadArchiveLimits::default()
        };
        let err = run_upload_archive_server_with_command_builder(
            repo.path(),
            Cursor::new(request),
            &mut response,
            limits,
            |_git_dir, _args| {
                let mut cmd = std::process::Command::new("/bin/sh");
                cmd.arg("-c").arg(&script);
                Ok(cmd)
            },
        )
        .expect_err("non-zero child exit must fail");
        assert!(err.to_string().contains("archiver died with error"));

        let packets = decode_all_pkt_lines(&response);
        assert_eq!(packets[0], PktLineRead::Data(b"ACK\n".to_vec()));
        assert_eq!(packets[1], PktLineRead::Flush);
        assert_eq!(packets.last(), Some(&PktLineRead::Flush));

        let ch3_packets: Vec<&[u8]> = packets[2..packets.len() - 1]
            .iter()
            .filter_map(|p| match p {
                PktLineRead::Data(d) if d.first() == Some(&3) => Some(&d[1..]),
                _ => None,
            })
            .collect();
        assert_eq!(
            ch3_packets.len(),
            1,
            "expected exactly one channel-3 error packet"
        );
        let ch3_text = String::from_utf8_lossy(ch3_packets[0]);
        assert!(
            ch3_text.contains("ERR_PAYLOAD_"),
            "channel-3 must preserve stderr prefix: {ch3_text}"
        );
        assert!(
            ch3_text.contains("stderr truncated"),
            "channel-3 must note stderr truncation: {ch3_text}"
        );
        assert!(
            ch3_packets[0].len() <= 256 + STDERR_TRUNCATED_SUFFIX.len(),
            "channel-3 payload must remain strictly bounded: {} bytes",
            ch3_packets[0].len()
        );

        // Client demuxer must surface channel-3 as a fatal error and not commit output.
        let out_dir = tempdir().expect("out tempdir");
        let out_file = out_dir.path().join("must-not-exist.tar");
        let client_err = run_upload_archive_pkt_line_exchange(
            Vec::new(),
            Cursor::new(response),
            &["HEAD".to_string()],
            Some(&out_file),
        )
        .expect_err("client must fail on channel-3 packet");
        assert!(client_err.to_string().contains("ERR_PAYLOAD_"));
        assert!(
            !out_file.exists(),
            "failed remote archive must not commit output"
        );
    }
}
