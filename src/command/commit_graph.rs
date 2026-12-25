//! `libra commit-graph` — write and verify Git commit-graph files (`CGPH` v1)
//! (`CSR2-02` / `#671`).

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Read},
    path::{Component, Path, PathBuf},
};

use clap::{Parser, Subcommand};
use git_internal::{
    errors::GitError,
    hash::{HashKind, ObjectHash},
    internal::object::{
        ObjectTrait,
        commit::Commit,
        tag::Tag,
        tree::{Tree, TreeItemMode},
        types::ObjectType,
    },
};
use serde::Serialize;

#[cfg(test)]
use crate::command::maintenance::build_commit_graph;
use crate::{
    command::maintenance::{compute_generations, list_repo_refs_dual_backend},
    internal::{head::Head, maintenance_lock::MaintenanceLock, object_format},
    utils::{
        atomic_write::write_atomic,
        client_storage::ClientStorage,
        error::{CliError, CliResult, StableErrorCode},
        output::{OutputConfig, emit_json_data, record_warning_message},
        path, util,
    },
};

/// `--help` examples shown in `libra commit-graph --help`.
pub const COMMIT_GRAPH_EXAMPLES: &str = "\
EXAMPLES:
    libra commit-graph write --reachable           Write a commit-graph covering all reachable commits
    libra commit-graph write --stdin-commits       Write a commit-graph from commit OIDs on stdin
    libra commit-graph write --stdin-packs         Write a commit-graph from pack names on stdin
    libra commit-graph write --reachable --split   Write a split commit-graph chain
    libra commit-graph verify                      Verify the commit-graph file against objects
    libra commit-graph verify --shallow            Verify commit-graph structure without loading commits
    libra --json commit-graph verify               Verify commit-graph with structured JSON output";

const MAX_STDIN_COMMITS_BYTES: u64 = 64 * 1024 * 1024;
const MAX_STDIN_PACKS_BYTES: u64 = 16 * 1024 * 1024;
const MAX_COMMIT_GRAPH_BYTES: u64 = 256 * 1024 * 1024;
const MAX_PACK_IDX_BYTES: u64 = 256 * 1024 * 1024;
const MAX_CHAIN_FILE_BYTES: u64 = 1024 * 1024;
const MAX_SPLIT_LAYERS: usize = 255;

/// Sentinel parent slot meaning "no parent" (`GRAPH_PARENT_NONE`).
const GRAPH_PARENT_NONE: u32 = 0x7000_0000;
/// High bit in CDAT second-parent slot indicating `EDGE` chunk indirection.
const GRAPH_EXTRA_EDGES_NEEDED: u32 = 0x8000_0000;
/// High bit in `EDGE` chunk marking a commit's final extra parent.
const GRAPH_LAST_EDGE: u32 = 0x8000_0000;
/// Maximum encodable generation number (30-bit unsigned field).
const GENERATION_NUMBER_MAX: u32 = 0x3FFF_FFFF;

/// Git changed-path Bloom filter hash version 1 (default in Git `bloom.h`).
const BLOOM_HASH_VERSION_V1: u32 = 1;
/// Git changed-path Bloom filter hash version 2 (unsigned bytes in Murmur3).
const BLOOM_HASH_VERSION_V2: u32 = 2;
/// Default number of Murmur3 hash iterations (`DEFAULT_BLOOM_FILTER_SETTINGS.num_hashes = 7`).
const BLOOM_DEFAULT_NUM_HASHES: u32 = 7;
/// Default bits per entry (`DEFAULT_BLOOM_FILTER_SETTINGS.bits_per_entry = 10`).
const BLOOM_DEFAULT_BITS_PER_ENTRY: u32 = 10;
/// Upper bound on accepted BDAT `num_hashes` to prevent crafted-header CPU DoS.
const BLOOM_MAX_NUM_HASHES: u32 = 64;
/// Upper bound on accepted BDAT `bits_per_entry` to prevent crafted-header abuse.
const BLOOM_MAX_BITS_PER_ENTRY: u32 = 64;
/// Maximum distinct changed paths + parent directories before emitting truncated `[0xff]`.
const BLOOM_MAX_CHANGED_PATHS: usize = 512;
/// Murmur3-32 double-hashing seeds from Git's `bloom.c`.
const BLOOM_SEED_A: u32 = 0x293a_e76f;
const BLOOM_SEED_B: u32 = 0x7e64_6e2c;

/// Write and verify Git commit-graph files (`git commit-graph`).
#[derive(Parser, Debug, Clone)]
#[command(after_help = COMMIT_GRAPH_EXAMPLES)]
pub struct CommitGraphArgs {
    /// Subcommand to execute (`write` or `verify`).
    #[command(subcommand)]
    pub command: CommitGraphSubcommand,
}

#[derive(Subcommand, Debug, Clone)]
pub enum CommitGraphSubcommand {
    /// Write a commit-graph file based on commits found in packfiles or refs.
    Write(CommitGraphWriteArgs),
    /// Verify the commit-graph file and check its contents against object storage.
    Verify(CommitGraphVerifyArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SplitMode {
    Merge,
    NoMerge,
    Replace,
}

fn parse_split_mode(raw: &str) -> Result<SplitMode, String> {
    match raw {
        "" | "merge" => Ok(SplitMode::Merge),
        "no-merge" => Ok(SplitMode::NoMerge),
        "replace" => Ok(SplitMode::Replace),
        other => Err(format!(
            "unrecognized --split value '{other}'; expected 'merge', 'no-merge', or 'replace'"
        )),
    }
}

#[derive(Parser, Debug, Clone)]
pub struct CommitGraphWriteArgs {
    /// Include all commits reachable from any reference (branches, tags, remotes, HEAD).
    #[clap(long = "reachable")]
    pub reachable: bool,

    /// Read packfile index names from standard input and include their commits.
    #[clap(long = "stdin-packs")]
    pub stdin_packs: bool,

    /// Read commit OIDs/revisions from standard input and include them and their ancestors.
    #[clap(long = "stdin-commits")]
    pub stdin_commits: bool,

    /// Include all commits already present in the existing commit-graph file.
    #[clap(long = "append")]
    pub append: bool,

    /// Write a split commit-graph chain (`--split`, `--split=no-merge`, or `--split=replace`).
    #[clap(
        long = "split",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "merge",
        value_name = "STRATEGY"
    )]
    pub split: Option<String>,

    /// Use the given directory for object storage and commit-graph location.
    #[clap(long = "object-dir", value_name = "DIR")]
    pub object_dir: Option<PathBuf>,

    /// Show progress updates (accepted for Git compatibility).
    #[clap(
        long = "progress",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "text",
        value_name = "MODE",
        value_parser = ["json", "text", "none", "auto"],
        overrides_with = "no_progress"
    )]
    pub progress: Option<String>,

    /// Suppress progress updates.
    #[clap(long = "no-progress", overrides_with = "progress")]
    pub no_progress: bool,

    /// Compute and write changed-path Bloom filters (`BIDX` and `BDAT` chunks).
    #[clap(long = "changed-paths", overrides_with = "no_changed_paths")]
    pub changed_paths: bool,

    /// Disable changed-path Bloom filters.
    #[clap(long = "no-changed-paths", overrides_with = "changed_paths")]
    pub no_changed_paths: bool,

    /// Maximum new commits in a split layer before merging (accepted for Git compatibility).
    #[clap(long = "max-commits", value_name = "N")]
    pub max_commits: Option<usize>,

    /// Size multiple for split chain merging (accepted for Git compatibility).
    #[clap(long = "size-multiple", value_name = "N")]
    pub size_multiple: Option<usize>,

    /// Expiration time for superseded split commit-graph layers (accepted for Git compatibility).
    #[clap(long = "expire-time", value_name = "TIME")]
    pub expire_time: Option<String>,

    /// Specify commit input source (`reachable`, `stdin-packs`, `stdin-commits`, `append`, `none`).
    #[clap(long = "input", value_name = "MODE", action = clap::ArgAction::Append)]
    pub input: Vec<String>,
}

#[derive(Parser, Debug, Clone)]
pub struct CommitGraphVerifyArgs {
    /// Only verify the commit-graph structure, checksum, and ordering without loading commits.
    #[clap(long = "shallow")]
    pub shallow: bool,

    /// Use the given directory for object storage and commit-graph location.
    #[clap(long = "object-dir", value_name = "DIR")]
    pub object_dir: Option<PathBuf>,

    /// Show progress updates (accepted for Git compatibility).
    #[clap(
        long = "progress",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "text",
        value_name = "MODE",
        value_parser = ["json", "text", "none", "auto"],
        overrides_with = "no_progress"
    )]
    pub progress: Option<String>,

    /// Suppress progress updates.
    #[clap(long = "no-progress", overrides_with = "progress")]
    pub no_progress: bool,
}

#[derive(Debug, Clone, Serialize)]
struct CommitGraphWriteOutput {
    action: &'static str,
    commits_written: usize,
    split: bool,
    skipped: bool,
    path: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct CommitGraphVerifyOutput {
    action: &'static str,
    valid: bool,
    shallow: bool,
    layers_verified: usize,
    commits_verified: usize,
}

/// CLI entry point for `libra commit-graph`.
pub async fn execute(args: CommitGraphArgs) {
    if let Err(err) = execute_safe(args, &OutputConfig::default()).await {
        err.print_stderr();
        std::process::exit(err.exit_code());
    }
}

/// Safe structured entry point for `libra commit-graph`.
///
/// # Side Effects
/// - `write`: Acquires a shared [`MaintenanceLock`] on the repository storage
///   directory (when writing into the repository's default object directory),
///   encodes a Git `CGPH` v1 commit-graph (single or split chain), and writes
///   it atomically under `<object-dir>/info/`.
/// - `verify`: Reads and validates `<object-dir>/info/commit-graph` or
///   `<object-dir>/info/commit-graphs/commit-graph-chain` fail-closed.
/// - Emits structured JSON when `--json` is requested.
///
/// # Errors
/// Returns [`CliError`] when run outside a repository, when CLI flags conflict,
/// when reading stdin/packs/objects fails, or when verification detects
/// corruption.
pub async fn execute_safe(args: CommitGraphArgs, output: &OutputConfig) -> CliResult<()> {
    let has_explicit_object_dir = match &args.command {
        CommitGraphSubcommand::Write(w) => w.object_dir.is_some(),
        CommitGraphSubcommand::Verify(v) => v.object_dir.is_some(),
    };
    if !has_explicit_object_dir {
        util::require_repo().map_err(|_| CliError::repo_not_found())?;
    }

    match args.command {
        CommitGraphSubcommand::Write(write_args) => execute_write(write_args, output).await,
        CommitGraphSubcommand::Verify(verify_args) => execute_verify(verify_args, output).await,
    }
}

fn resolve_object_dir(explicit: Option<&Path>) -> CliResult<(PathBuf, bool)> {
    let Some(dir) = explicit else {
        let default_dir = path::try_objects().map_err(|_| CliError::repo_not_found())?;
        return Ok((default_dir, true));
    };
    let abs = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()
            .map_err(|e| CliError::fatal(format!("failed to read current directory: {e}")))?
            .join(dir)
    };
    let meta = fs::symlink_metadata(&abs).map_err(|e| {
        CliError::fatal(format!(
            "object directory '{}' is not accessible: {e}",
            abs.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget)
    })?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(CliError::fatal(format!(
            "object directory '{}' must be a real directory",
            abs.display()
        ))
        .with_stable_code(StableErrorCode::CliInvalidTarget));
    }
    let is_default = path::try_objects()
        .ok()
        .and_then(|default_dir| {
            fs::canonicalize(&abs)
                .ok()
                .zip(fs::canonicalize(&default_dir).ok())
        })
        .is_some_and(|(a, b)| a == b);
    Ok((abs, is_default))
}

fn read_bounded_stdin(max_bytes: u64, label: &str) -> CliResult<String> {
    let mut buf = Vec::new();
    let stdin = io::stdin();
    stdin
        .lock()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| {
            CliError::fatal(format!("failed to read {label} from stdin: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(CliError::fatal(format!(
            "{label} input exceeds safety limit of {max_bytes} bytes"
        ))
        .with_stable_code(StableErrorCode::IoReadFailed));
    }
    String::from_utf8(buf).map_err(|_| {
        CliError::fatal(format!("{label} input contains invalid UTF-8"))
            .with_stable_code(StableErrorCode::CliInvalidArguments)
    })
}

#[cfg(unix)]
fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}

#[cfg(not(unix))]
fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file (symlinks are refused)",
        ));
    }
    OpenOptions::new().read(true).open(path)
}

fn read_bounded_file_nofollow(path: &Path, max_bytes: u64, label: &str) -> CliResult<Vec<u8>> {
    let file = open_regular_nofollow(path).map_err(|e| {
        CliError::fatal(format!("failed to open {label} '{}': {e}", path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    let meta = file.metadata().map_err(|e| {
        CliError::fatal(format!("failed to stat {label} '{}': {e}", path.display()))
            .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    if meta.len() > max_bytes {
        return Err(CliError::fatal(format!(
            "{label} '{}' is {} bytes, exceeding safety limit of {max_bytes} bytes",
            path.display(),
            meta.len()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)
        .map_err(|e| {
            CliError::fatal(format!("failed to read {label} '{}': {e}", path.display()))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
    if buf.len() as u64 > max_bytes {
        return Err(CliError::fatal(format!(
            "{label} '{}' exceeded safety limit of {max_bytes} bytes while reading",
            path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    Ok(buf)
}

fn ensure_dir_not_symlink(path: &Path) -> CliResult<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(CliError::fatal(format!(
            "refusing to follow symlinked directory '{}'",
            path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)),
        Ok(meta) if !meta.is_dir() => Err(CliError::fatal(format!(
            "'{}' exists and is not a directory",
            path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(CliError::fatal(format!(
            "failed to inspect directory '{}': {e}",
            path.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)),
    }
}

fn hash_bytes_for_kind(kind: HashKind, data: &[u8]) -> Option<Vec<u8>> {
    match kind {
        HashKind::Sha1 => Some(<sha1::Sha1 as sha1::Digest>::digest(data).to_vec()),
        HashKind::Sha256 => Some(<sha2::Sha256 as sha2::Digest>::digest(data).to_vec()),
        HashKind::Blake3 => None,
    }
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn oid_from_raw_bytes(kind: HashKind, bytes: &[u8]) -> Option<ObjectHash> {
    if bytes.len() != kind.size() {
        return None;
    }
    let hex = bytes_to_hex(bytes);
    object_format::parse_hex_for_kind(kind, &hex).ok()
}

fn load_commit_from_storage(storage: &ClientStorage, oid: &ObjectHash) -> Result<Commit, GitError> {
    let data = storage.get(oid)?;
    libra_core::utils::i18n::RawCommit::from_bytes(&data, *oid).map(|raw| raw.to_decoded_commit())
}

fn load_tag_from_storage(storage: &ClientStorage, oid: &ObjectHash) -> Result<Tag, GitError> {
    let data = storage.get(oid)?;
    Tag::from_bytes(&data, *oid)
}

/// Peel an object OID to a [`Commit`] if it is a commit or an annotated tag chain
/// pointing to a commit; returns `None` for trees/blobs.
fn peel_oid_to_commit(storage: &ClientStorage, oid: ObjectHash) -> Option<Commit> {
    let mut current = oid;
    for _ in 0..32 {
        if let Ok(commit) = load_commit_from_storage(storage, &current) {
            return Some(commit);
        }
        if let Ok(tag) = load_tag_from_storage(storage, &current) {
            if tag.object_type == ObjectType::Commit {
                return load_commit_from_storage(storage, &tag.object_hash).ok();
            }
            if tag.object_type == ObjectType::Tag {
                current = tag.object_hash;
                continue;
            }
            return None;
        }
        return None;
    }
    None
}

/// BFS-walk all commits reachable from `seeds`, inserting them into `commits`.
fn walk_reachable_commits(
    storage: &ClientStorage,
    seeds: impl IntoIterator<Item = ObjectHash>,
    commits: &mut HashMap<ObjectHash, Commit>,
) -> CliResult<()> {
    let mut queue: VecDeque<ObjectHash> = seeds.into_iter().collect();
    let mut visited: HashSet<ObjectHash> = commits.keys().copied().collect();

    while let Some(oid) = queue.pop_front() {
        if !visited.insert(oid) {
            continue;
        }
        let Some(commit) = peel_oid_to_commit(storage, oid) else {
            continue;
        };
        let parents = commit.parent_commit_ids.clone();
        commits.insert(commit.id, commit);
        for parent in parents {
            if !visited.contains(&parent) {
                queue.push_back(parent);
            }
        }
    }
    Ok(())
}

/// Extract all OIDs listed in a Git pack index v2 (`.idx`) file.
fn read_pack_idx_oids(idx_path: &Path, kind: HashKind) -> CliResult<Vec<ObjectHash>> {
    let bytes = read_bounded_file_nofollow(idx_path, MAX_PACK_IDX_BYTES, "pack index")?;
    let hash_len = kind.size();
    // v2 header: 4-byte magic (\xfftOc) + 4-byte version (2) + 1024-byte fanout
    if bytes.len() < 8 + 1024 + 2 * hash_len {
        return Err(
            CliError::fatal(format!("pack index '{}' is truncated", idx_path.display()))
                .with_stable_code(StableErrorCode::RepoCorrupt),
        );
    }
    if &bytes[0..4] != b"\xfftOc" {
        return Err(CliError::fatal(format!(
            "unsupported or corrupt pack index '{}' (expected v2 header)",
            idx_path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let version = u32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 2 {
        return Err(CliError::fatal(format!(
            "unsupported pack index version {version} in '{}'",
            idx_path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let count = u32::from_be_bytes([
        bytes[8 + 255 * 4],
        bytes[8 + 255 * 4 + 1],
        bytes[8 + 255 * 4 + 2],
        bytes[8 + 255 * 4 + 3],
    ]) as usize;
    let oids_start: usize = 8 + 1024;
    let oids_bytes = count.checked_mul(hash_len).ok_or_else(|| {
        CliError::fatal(format!(
            "pack index '{}' object count overflow",
            idx_path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    let oids_end = oids_start.checked_add(oids_bytes).ok_or_else(|| {
        CliError::fatal(format!(
            "pack index '{}' offset overflow",
            idx_path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt)
    })?;
    if oids_end > bytes.len() {
        return Err(CliError::fatal(format!(
            "pack index '{}' truncated in OID table",
            idx_path.display()
        ))
        .with_stable_code(StableErrorCode::RepoCorrupt));
    }
    let mut oids = Vec::with_capacity(count);
    for chunk in bytes[oids_start..oids_end].chunks_exact(hash_len) {
        let oid = oid_from_raw_bytes(kind, chunk).ok_or_else(|| {
            CliError::fatal(format!(
                "invalid OID bytes in pack index '{}'",
                idx_path.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt)
        })?;
        oids.push(oid);
    }
    Ok(oids)
}

fn resolve_pack_idx_name(pack_dir: &Path, raw: &str) -> CliResult<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::command_usage("empty pack name on stdin"));
    }
    let rel = Path::new(trimmed);
    let mut comps = rel.components();
    let Some(Component::Normal(file_name)) = comps.next() else {
        return Err(CliError::command_usage(format!(
            "invalid pack name '{trimmed}': must be a plain filename inside objects/pack"
        )));
    };
    if comps.next().is_some() {
        return Err(CliError::command_usage(format!(
            "invalid pack name '{trimmed}': path separators are not permitted"
        )));
    }
    let name_str = file_name.to_string_lossy();
    let idx_name = if name_str.ends_with(".idx") {
        name_str.into_owned()
    } else if let Some(stem) = name_str.strip_suffix(".pack") {
        format!("{stem}.idx")
    } else {
        format!("{name_str}.idx")
    };
    Ok(pack_dir.join(idx_name))
}

fn collect_all_pack_idx_paths(object_dir: &Path) -> CliResult<Vec<PathBuf>> {
    let pack_dir = object_dir.join("pack");
    match fs::symlink_metadata(&pack_dir) {
        Ok(meta) if meta.file_type().is_symlink() => {
            return Err(CliError::fatal(format!(
                "refusing to follow symlinked pack directory '{}'",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::RepoCorrupt));
        }
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Ok(Vec::new()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to inspect pack directory '{}': {e}",
                pack_dir.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }
    let mut paths = Vec::new();
    let entries = fs::read_dir(&pack_dir).map_err(|e| {
        CliError::fatal(format!(
            "failed to read pack directory '{}': {e}",
            pack_dir.display()
        ))
        .with_stable_code(StableErrorCode::IoReadFailed)
    })?;
    for entry in entries {
        let entry = entry.map_err(|e| {
            CliError::fatal(format!("failed to read pack directory entry: {e}"))
                .with_stable_code(StableErrorCode::IoReadFailed)
        })?;
        let p = entry.path();
        if p.extension().and_then(|ext| ext.to_str()) == Some("idx") {
            paths.push(p);
        }
    }
    paths.sort();
    Ok(paths)
}

async fn collect_reachable_tip_oids(repo_path: &Path) -> CliResult<Vec<ObjectHash>> {
    let mut tips = HashSet::new();

    if let Ok(Some(head_oid)) = Head::current_commit_result().await {
        tips.insert(head_oid);
    }

    for rec in list_repo_refs_dual_backend().await? {
        if let crate::storage::RefTarget::Direct(raw_oid) = rec.target
            && let Ok(oid) = object_format::parse_repo_oid(&raw_oid)
        {
            tips.insert(oid);
        }
    }

    // Also inspect loose ref files under `.libra/refs/` without following symlinks,
    // and `.libra/packed-refs`, so any refs created outside DB tables are included.
    let packed_refs_path = repo_path.join("packed-refs");
    if let Ok(bytes) =
        read_bounded_file_nofollow(&packed_refs_path, 64 * 1024 * 1024, "packed-refs")
        && let Ok(text) = std::str::from_utf8(&bytes)
    {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            let raw = trimmed.strip_prefix('^').unwrap_or(trimmed);
            if let Some(hex) = raw.split_whitespace().next()
                && let Ok(oid) = object_format::parse_repo_oid(hex)
            {
                tips.insert(oid);
            }
        }
    }

    Ok(tips.into_iter().collect())
}

/// Parsed `BIDX` + `BDAT` changed-path Bloom filter chunks for a single layer.
#[derive(Debug, Clone)]
struct ParsedBloomFilters {
    hash_version: u32,
    num_hashes: u32,
    #[allow(dead_code)]
    bits_per_entry: u32,
    filters: Vec<Vec<u8>>,
}

/// Parsed single `CGPH` commit-graph layer.
#[derive(Debug, Clone)]
struct ParsedCommitGraphLayer {
    trailer: Vec<u8>,
    oids: Vec<ObjectHash>,
    tree_oids: Vec<ObjectHash>,
    parents: Vec<Vec<u32>>,
    generations: Vec<u32>,
    timestamps: Vec<u64>,
    bloom_filters: Option<ParsedBloomFilters>,
}

// Git v1 promoted plain C char, whose signedness depends on the target ABI.
// Git v2 always promotes unsigned bytes.
#[derive(Clone, Copy)]
enum BloomBytes {
    Signed,
    Unsigned,
}

const NATIVE_V1_BYTES: BloomBytes = if std::ffi::c_char::MIN == 0 {
    BloomBytes::Unsigned
} else {
    BloomBytes::Signed
};

fn murmur3_byte(b: u8, bytes: BloomBytes) -> u32 {
    if matches!(bytes, BloomBytes::Signed) {
        // Git Bloom filter v1 sign-extended `char` on signed-char platforms.
        (b as i8) as i32 as u32
    } else {
        u32::from(b)
    }
}

fn murmur3_seeded(seed: u32, data: &[u8], bytes: BloomBytes) -> u32 {
    const C1: u32 = 0xcc9e_2d51;
    const C2: u32 = 0x1b87_3593;
    const R1: u32 = 15;
    const R2: u32 = 13;
    const M: u32 = 5;
    const N: u32 = 0xe654_6b64;

    let mut hash = seed;
    let nblocks = data.len() / 4;
    for i in 0..nblocks {
        let base = i * 4;
        let byte0 = murmur3_byte(data[base], bytes);
        let byte1 = murmur3_byte(data[base + 1], bytes);
        let byte2 = murmur3_byte(data[base + 2], bytes);
        let byte3 = murmur3_byte(data[base + 3], bytes);
        let mut k = byte0 | (byte1 << 8) | (byte2 << 16) | (byte3 << 24);
        k = k.wrapping_mul(C1).rotate_left(R1).wrapping_mul(C2);
        hash ^= k;
        hash = hash.rotate_left(R2).wrapping_mul(M).wrapping_add(N);
    }

    let tail = &data[nblocks * 4..];
    let mut k1: u32 = 0;
    if tail.len() >= 3 {
        k1 ^= murmur3_byte(tail[2], bytes) << 16;
    }
    if tail.len() >= 2 {
        k1 ^= murmur3_byte(tail[1], bytes) << 8;
    }
    if !tail.is_empty() {
        k1 ^= murmur3_byte(tail[0], bytes);
        k1 = k1.wrapping_mul(C1).rotate_left(R1).wrapping_mul(C2);
        hash ^= k1;
    }

    hash ^= data.len() as u32;
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x85eb_ca6b);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xc2b2_ae35);
    hash ^= hash >> 16;
    hash
}

fn add_entry_to_bloom_filter(buf: &mut [u8], entry: &[u8], bytes: BloomBytes, num_hashes: u32) {
    let num_bits = (buf.len() as u64) * 8;
    if num_bits == 0 {
        return;
    }
    let h1 = murmur3_seeded(BLOOM_SEED_A, entry, bytes);
    let h2 = murmur3_seeded(BLOOM_SEED_B, entry, bytes);
    for i in 0..num_hashes {
        let h = h1.wrapping_add(i.wrapping_mul(h2));
        let bit = (u64::from(h) % num_bits) as usize;
        buf[bit / 8] |= 1u8 << (bit % 8);
    }
}

fn bloom_filter_contains(filter: &[u8], entry: &[u8], bytes: BloomBytes, num_hashes: u32) -> bool {
    if filter.is_empty() {
        return false;
    }
    let num_bits = (filter.len() as u64) * 8;
    let h1 = murmur3_seeded(BLOOM_SEED_A, entry, bytes);
    let h2 = murmur3_seeded(BLOOM_SEED_B, entry, bytes);
    for i in 0..num_hashes {
        let h = h1.wrapping_add(i.wrapping_mul(h2));
        let bit = (u64::from(h) % num_bits) as usize;
        if (filter[bit / 8] & (1u8 << (bit % 8))) == 0 {
            return false;
        }
    }
    true
}

fn bloom_filter_covers(
    filter: &[u8],
    changed: &HashSet<Vec<u8>>,
    hash_version: u32,
    num_hashes: u32,
) -> bool {
    // Old Libra graphs always used signed bytes. A v1 filter has no ABI tag,
    // so require all changed paths to agree with one encoding of that filter.
    let covers = |bytes| {
        changed
            .iter()
            .all(|entry| bloom_filter_contains(filter, entry, bytes, num_hashes))
    };
    covers(BloomBytes::Unsigned)
        || (hash_version == BLOOM_HASH_VERSION_V1 && covers(BloomBytes::Signed))
}

fn encode_bloom_filter(entries: Option<&HashSet<Vec<u8>>>) -> Vec<u8> {
    encode_bloom_filter_with_bytes(entries, NATIVE_V1_BYTES)
}

fn encode_bloom_filter_with_bytes(
    entries: Option<&HashSet<Vec<u8>>>,
    bytes: BloomBytes,
) -> Vec<u8> {
    let Some(entries) = entries else {
        return vec![0xff];
    };
    if entries.is_empty() {
        return vec![0x00];
    }
    if entries.len() > BLOOM_MAX_CHANGED_PATHS {
        return vec![0xff];
    }
    let num_bytes = (entries.len() * (BLOOM_DEFAULT_BITS_PER_ENTRY as usize))
        .div_ceil(8)
        .max(1);
    let mut buf = vec![0u8; num_bytes];
    for entry in entries {
        add_entry_to_bloom_filter(&mut buf, entry, bytes, BLOOM_DEFAULT_NUM_HASHES);
    }
    buf
}

fn insert_changed_path_and_ancestors(path: &str, changed: &mut HashSet<Vec<u8>>, limit: usize) {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return;
    }
    changed.insert(trimmed.as_bytes().to_vec());
    if changed.len() > limit {
        return;
    }
    let mut cur = trimmed;
    while let Some(slash) = cur.rfind('/') {
        cur = &cur[..slash];
        if !cur.is_empty() {
            changed.insert(cur.as_bytes().to_vec());
            if changed.len() > limit {
                return;
            }
        }
    }
}

fn load_tree_cached(
    storage: &ClientStorage,
    oid: ObjectHash,
    cache: &mut HashMap<ObjectHash, Tree>,
) -> Option<Tree> {
    if let Some(tree) = cache.get(&oid) {
        return Some(tree.clone());
    }
    let data = storage.get(&oid).ok()?;
    let tree = Tree::from_bytes(&data, oid).ok()?;
    // Bound cache memory so large repos stay predictable.
    if cache.len() >= 16_384 {
        cache.clear();
    }
    cache.insert(oid, tree.clone());
    Some(tree)
}

/// Recursively diff two trees, collecting all changed file paths and their parent
/// directory prefixes. Returns `Ok(true)` if all changes were collected within `limit`,
/// or `Ok(false)` if truncated (`> limit` entries or a tree object is absent/unreadable).
fn diff_trees_for_bloom(
    storage: &ClientStorage,
    parent_tree_id: Option<ObjectHash>,
    child_tree_id: Option<ObjectHash>,
    prefix: &str,
    changed: &mut HashSet<Vec<u8>>,
    limit: usize,
    tree_cache: &mut HashMap<ObjectHash, Tree>,
) -> bool {
    if changed.len() > limit {
        return false;
    }
    if parent_tree_id == child_tree_id {
        return true;
    }
    let parent_tree = match parent_tree_id {
        Some(id) => match load_tree_cached(storage, id, tree_cache) {
            Some(t) => Some(t),
            None => return false,
        },
        None => None,
    };
    let child_tree = match child_tree_id {
        Some(id) => match load_tree_cached(storage, id, tree_cache) {
            Some(t) => Some(t),
            None => return false,
        },
        None => None,
    };

    let mut parent_map: HashMap<&str, (TreeItemMode, ObjectHash)> = HashMap::new();
    if let Some(ref pt) = parent_tree {
        for item in &pt.tree_items {
            parent_map.insert(item.name.as_str(), (item.mode, item.id));
        }
    }
    let mut child_map: HashMap<&str, (TreeItemMode, ObjectHash)> = HashMap::new();
    if let Some(ref ct) = child_tree {
        for item in &ct.tree_items {
            child_map.insert(item.name.as_str(), (item.mode, item.id));
        }
    }

    let mut names: HashSet<&str> = HashSet::with_capacity(parent_map.len() + child_map.len());
    names.extend(parent_map.keys().copied());
    names.extend(child_map.keys().copied());

    for name in names {
        if changed.len() > limit {
            return false;
        }
        let p_entry = parent_map.get(name).copied();
        let c_entry = child_map.get(name).copied();
        if p_entry == c_entry {
            continue;
        }
        let child_path = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        match (p_entry, c_entry) {
            (Some((TreeItemMode::Tree, poid)), Some((TreeItemMode::Tree, coid))) => {
                if !diff_trees_for_bloom(
                    storage,
                    Some(poid),
                    Some(coid),
                    &child_path,
                    changed,
                    limit,
                    tree_cache,
                ) {
                    return false;
                }
            }
            (Some((TreeItemMode::Tree, poid)), Some(_)) => {
                insert_changed_path_and_ancestors(&child_path, changed, limit);
                if !diff_trees_for_bloom(
                    storage,
                    Some(poid),
                    None,
                    &child_path,
                    changed,
                    limit,
                    tree_cache,
                ) {
                    return false;
                }
            }
            (Some(_), Some((TreeItemMode::Tree, coid))) => {
                insert_changed_path_and_ancestors(&child_path, changed, limit);
                if !diff_trees_for_bloom(
                    storage,
                    None,
                    Some(coid),
                    &child_path,
                    changed,
                    limit,
                    tree_cache,
                ) {
                    return false;
                }
            }
            (Some((TreeItemMode::Tree, poid)), None) => {
                if !diff_trees_for_bloom(
                    storage,
                    Some(poid),
                    None,
                    &child_path,
                    changed,
                    limit,
                    tree_cache,
                ) {
                    return false;
                }
            }
            (None, Some((TreeItemMode::Tree, coid))) => {
                if !diff_trees_for_bloom(
                    storage,
                    None,
                    Some(coid),
                    &child_path,
                    changed,
                    limit,
                    tree_cache,
                ) {
                    return false;
                }
            }
            _ => {
                insert_changed_path_and_ancestors(&child_path, changed, limit);
            }
        }
    }
    changed.len() <= limit
}

/// Compute the set of changed paths + parent prefixes for `commit` against its first parent
/// (or empty tree for root commits). Returns `None` if truncated (`> 512` entries or missing
/// parent/tree object).
fn compute_changed_paths_for_commit(
    storage: &ClientStorage,
    commit: &Commit,
    commits_lookup: &HashMap<ObjectHash, Commit>,
    tree_cache: &mut HashMap<ObjectHash, Tree>,
) -> Option<HashSet<Vec<u8>>> {
    let parent_tree_id = if let Some(first_parent_oid) = commit.parent_commit_ids.first() {
        if let Some(parent_commit) = commits_lookup.get(first_parent_oid) {
            Some(parent_commit.tree_id)
        } else {
            let parent_commit = load_commit_from_storage(storage, first_parent_oid).ok()?;
            Some(parent_commit.tree_id)
        }
    } else {
        None
    };

    let mut changed = HashSet::new();
    if diff_trees_for_bloom(
        storage,
        parent_tree_id,
        Some(commit.tree_id),
        "",
        &mut changed,
        BLOOM_MAX_CHANGED_PATHS,
        tree_cache,
    ) {
        Some(changed)
    } else {
        None
    }
}

fn compute_commit_bloom_filter(
    storage: &ClientStorage,
    commit: &Commit,
    commits_lookup: &HashMap<ObjectHash, Commit>,
    tree_cache: &mut HashMap<ObjectHash, Tree>,
) -> Vec<u8> {
    let changed = compute_changed_paths_for_commit(storage, commit, commits_lookup, tree_cache);
    encode_bloom_filter(changed.as_ref())
}

fn parse_and_validate_layer(
    bytes: &[u8],
    expected_kind: HashKind,
    base_commit_count: u32,
    expected_base_hashes: &[Vec<u8>],
) -> Result<ParsedCommitGraphLayer, String> {
    let hash_len = expected_kind.size();
    let expected_hash_version: u8 = match expected_kind {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
        HashKind::Blake3 => {
            return Err("commit-graph format does not support blake3 repositories".to_string());
        }
    };

    if bytes.len() < 8 + 12 + hash_len {
        return Err("commit-graph file is too small to contain header and trailer".to_string());
    }
    if &bytes[0..4] != b"CGPH" {
        return Err("commit-graph signature mismatch (expected 'CGPH')".to_string());
    }
    let format_version = bytes[4];
    if format_version != 1 {
        return Err(format!(
            "unsupported commit-graph format version {format_version} (expected 1)"
        ));
    }
    let hash_version = bytes[5];
    if hash_version != expected_hash_version {
        return Err(format!(
            "commit-graph hash version {hash_version} does not match repository hash format ({expected_hash_version})"
        ));
    }
    let num_chunks = bytes[6] as usize;
    let num_base_graphs = bytes[7] as usize;
    if num_chunks < 3 {
        return Err(format!(
            "commit-graph chunk count {num_chunks} is below minimum 3"
        ));
    }
    if num_base_graphs != expected_base_hashes.len() {
        return Err(format!(
            "commit-graph header declares {num_base_graphs} base graphs, expected {}",
            expected_base_hashes.len()
        ));
    }

    // Verify trailing checksum first.
    let trailer_off = bytes.len() - hash_len;
    let expected_trailer = hash_bytes_for_kind(expected_kind, &bytes[..trailer_off])
        .ok_or_else(|| "cannot hash commit-graph for repository hash kind".to_string())?;
    let actual_trailer = &bytes[trailer_off..];
    if actual_trailer != expected_trailer.as_slice() {
        return Err("incorrect checksum in commit-graph file".to_string());
    }

    // Parse chunk table of contents.
    let toc_end = 8usize
        .checked_add(
            (num_chunks + 1)
                .checked_mul(12)
                .ok_or("TOC size overflow")?,
        )
        .ok_or("TOC offset overflow")?;
    if toc_end > trailer_off {
        return Err("commit-graph chunk table extends past file trailer".to_string());
    }

    let mut chunk_entries: Vec<([u8; 4], usize)> = Vec::with_capacity(num_chunks + 1);
    for i in 0..=num_chunks {
        let off = 8 + i * 12;
        let id = [bytes[off], bytes[off + 1], bytes[off + 2], bytes[off + 3]];
        let chunk_off = u64::from_be_bytes([
            bytes[off + 4],
            bytes[off + 5],
            bytes[off + 6],
            bytes[off + 7],
            bytes[off + 8],
            bytes[off + 9],
            bytes[off + 10],
            bytes[off + 11],
        ]);
        let chunk_off = usize::try_from(chunk_off)
            .map_err(|_| "commit-graph chunk offset overflows usize".to_string())?;
        chunk_entries.push((id, chunk_off));
    }

    let (term_id, term_off) = chunk_entries[num_chunks];
    if term_id != [0, 0, 0, 0] {
        return Err("commit-graph chunk table missing zero terminator".to_string());
    }
    if term_off != trailer_off {
        return Err(format!(
            "commit-graph terminator offset {term_off} does not match trailer offset {trailer_off}"
        ));
    }

    let mut chunks: HashMap<[u8; 4], &[u8]> = HashMap::new();
    for i in 0..num_chunks {
        let (id, start) = chunk_entries[i];
        let (_, end) = chunk_entries[i + 1];
        if start < toc_end || end < start || end > trailer_off {
            return Err(format!(
                "commit-graph chunk {:?} has out-of-bounds range [{start}..{end}]",
                String::from_utf8_lossy(&id)
            ));
        }
        if chunks.insert(id, &bytes[start..end]).is_some() {
            return Err(format!(
                "duplicate commit-graph chunk {:?}",
                String::from_utf8_lossy(&id)
            ));
        }
    }

    // Validate BASE chunk if base graphs exist.
    let mut base_hashes = Vec::new();
    if num_base_graphs > 0 {
        let base_chunk = chunks
            .get(b"BASE")
            .ok_or_else(|| "commit-graph declares base graphs but lacks BASE chunk".to_string())?;
        if base_chunk.len() != num_base_graphs * hash_len {
            return Err(format!(
                "commit-graph BASE chunk length {} does not match {} base graphs",
                base_chunk.len(),
                num_base_graphs
            ));
        }
        for (idx, chunk) in base_chunk.chunks_exact(hash_len).enumerate() {
            if chunk != expected_base_hashes[idx].as_slice() {
                return Err(format!(
                    "commit-graph BASE chunk entry {idx} does not match commit-graph-chain hash"
                ));
            }
            base_hashes.push(chunk.to_vec());
        }
    }

    // Validate OIDF.
    let oidf = chunks
        .get(b"OIDF")
        .ok_or_else(|| "commit-graph missing required OIDF chunk".to_string())?;
    if oidf.len() != 1024 {
        return Err(format!(
            "commit-graph OIDF chunk length {} != 1024",
            oidf.len()
        ));
    }
    let mut fanout = [0u32; 256];
    let mut prev_fanout = 0u32;
    for (i, slot) in oidf.as_chunks::<4>().0.iter().enumerate() {
        let val = u32::from_be_bytes(*slot);
        if val < prev_fanout {
            return Err(format!(
                "commit-graph fanout value decreased at index {i} ({val} < {prev_fanout})"
            ));
        }
        fanout[i] = val;
        prev_fanout = val;
    }
    let num_commits = fanout[255] as usize;

    // Validate OIDL.
    let oidl = chunks
        .get(b"OIDL")
        .ok_or_else(|| "commit-graph missing required OIDL chunk".to_string())?;
    if oidl.len() != num_commits.saturating_mul(hash_len) {
        return Err(format!(
            "commit-graph OIDL chunk length {} does not match {num_commits} commits",
            oidl.len()
        ));
    }
    let mut oids = Vec::with_capacity(num_commits);
    let mut actual_fanout = [0u32; 256];
    let mut prev_raw: Option<&[u8]> = None;
    for raw in oidl.chunks_exact(hash_len) {
        if let Some(prev) = prev_raw
            && raw <= prev
        {
            return Err("commit-graph OIDL chunk is not strictly sorted".to_string());
        }
        prev_raw = Some(raw);
        actual_fanout[raw[0] as usize] += 1;
        let oid = oid_from_raw_bytes(expected_kind, raw)
            .ok_or_else(|| "invalid OID bytes in commit-graph OIDL chunk".to_string())?;
        oids.push(oid);
    }
    let mut running = 0u32;
    for i in 0..256 {
        running += actual_fanout[i];
        if running != fanout[i] {
            return Err(format!(
                "commit-graph fanout mismatch at byte {i:#04x}: expected {running}, got {}",
                fanout[i]
            ));
        }
    }

    // Validate CDAT & EDGE.
    let cdat = chunks
        .get(b"CDAT")
        .ok_or_else(|| "commit-graph missing required CDAT chunk".to_string())?;
    let cdat_entry_len = hash_len + 16;
    if cdat.len() != num_commits.saturating_mul(cdat_entry_len) {
        return Err(format!(
            "commit-graph CDAT chunk length {} does not match {num_commits} commits",
            cdat.len()
        ));
    }
    let edge_chunk = chunks.get(b"EDGE").copied();
    if let Some(edge) = edge_chunk
        && !edge.len().is_multiple_of(4)
    {
        return Err("commit-graph EDGE chunk length is not a multiple of 4".to_string());
    }
    let edge_count = edge_chunk.map_or(0, |e| e.len() / 4);
    let total_commits_u32 = base_commit_count
        .checked_add(u32::try_from(num_commits).map_err(|_| "commit count overflow")?)
        .ok_or("total commit count overflow")?;

    let mut tree_oids = Vec::with_capacity(num_commits);
    let mut parents = Vec::with_capacity(num_commits);
    let mut generations = Vec::with_capacity(num_commits);
    let mut timestamps = Vec::with_capacity(num_commits);

    for (idx, row) in cdat.chunks_exact(cdat_entry_len).enumerate() {
        let tree_oid = oid_from_raw_bytes(expected_kind, &row[..hash_len])
            .ok_or_else(|| format!("invalid tree OID in CDAT entry {idx}"))?;
        let p1 = u32::from_be_bytes([
            row[hash_len],
            row[hash_len + 1],
            row[hash_len + 2],
            row[hash_len + 3],
        ]);
        let p2 = u32::from_be_bytes([
            row[hash_len + 4],
            row[hash_len + 5],
            row[hash_len + 6],
            row[hash_len + 7],
        ]);
        let gen_time_hi = u32::from_be_bytes([
            row[hash_len + 8],
            row[hash_len + 9],
            row[hash_len + 10],
            row[hash_len + 11],
        ]);
        let time_lo = u32::from_be_bytes([
            row[hash_len + 12],
            row[hash_len + 13],
            row[hash_len + 14],
            row[hash_len + 15],
        ]);
        let generation = gen_time_hi >> 2;
        let timestamp = (((gen_time_hi & 0x3) as u64) << 32) | (time_lo as u64);

        let mut commit_parents = Vec::new();
        if p1 != GRAPH_PARENT_NONE {
            if p1 >= total_commits_u32 {
                return Err(format!(
                    "commit {} references out-of-bounds parent index {p1} (total {total_commits_u32})",
                    oids[idx]
                ));
            }
            commit_parents.push(p1);
        } else if p2 != GRAPH_PARENT_NONE {
            return Err(format!(
                "commit {} has missing first parent but non-empty second parent slot",
                oids[idx]
            ));
        }

        if p2 != GRAPH_PARENT_NONE {
            if (p2 & GRAPH_EXTRA_EDGES_NEEDED) != 0 {
                let Some(edge) = edge_chunk else {
                    return Err(format!(
                        "commit {} requires EDGE chunk which is absent",
                        oids[idx]
                    ));
                };
                let mut edge_idx = (p2 & !GRAPH_EXTRA_EDGES_NEEDED) as usize;
                let mut steps = 0usize;
                loop {
                    if edge_idx >= edge_count {
                        return Err(format!(
                            "commit {} EDGE index {edge_idx} is out of bounds",
                            oids[idx]
                        ));
                    }
                    let off = edge_idx * 4;
                    let raw_slot = u32::from_be_bytes([
                        edge[off],
                        edge[off + 1],
                        edge[off + 2],
                        edge[off + 3],
                    ]);
                    let is_last = (raw_slot & GRAPH_LAST_EDGE) != 0;
                    let parent_pos = raw_slot & !GRAPH_LAST_EDGE;
                    if parent_pos >= total_commits_u32 {
                        return Err(format!(
                            "commit {} EDGE parent index {parent_pos} is out of bounds",
                            oids[idx]
                        ));
                    }
                    commit_parents.push(parent_pos);
                    if is_last {
                        break;
                    }
                    edge_idx += 1;
                    steps += 1;
                    if steps > edge_count {
                        return Err(format!("commit {} EDGE chain did not terminate", oids[idx]));
                    }
                }
            } else {
                if p2 >= total_commits_u32 {
                    return Err(format!(
                        "commit {} references out-of-bounds second parent index {p2}",
                        oids[idx]
                    ));
                }
                commit_parents.push(p2);
            }
        }

        tree_oids.push(tree_oid);
        parents.push(commit_parents);
        generations.push(generation);
        timestamps.push(timestamp);
    }

    // Validate BIDX & BDAT (changed-path Bloom filters) when present.
    let bidx_chunk = chunks.get(b"BIDX").copied();
    let bdat_chunk = chunks.get(b"BDAT").copied();
    let bloom_filters = match (bidx_chunk, bdat_chunk) {
        (None, None) => None,
        (Some(_), None) => {
            return Err("commit-graph has BIDX chunk without matching BDAT chunk".to_string());
        }
        (None, Some(_)) => {
            return Err("commit-graph has BDAT chunk without matching BIDX chunk".to_string());
        }
        (Some(bidx), Some(bdat)) => {
            if bidx.len() != num_commits.saturating_mul(4) {
                return Err(format!(
                    "commit-graph BIDX chunk length {} does not match {num_commits} commits",
                    bidx.len()
                ));
            }
            if bdat.len() < 12 {
                return Err(format!(
                    "commit-graph BDAT chunk length {} is smaller than 12-byte header",
                    bdat.len()
                ));
            }
            let bloom_hash_version = u32::from_be_bytes([bdat[0], bdat[1], bdat[2], bdat[3]]);
            let bloom_num_hashes = u32::from_be_bytes([bdat[4], bdat[5], bdat[6], bdat[7]]);
            let bloom_bits_per_entry = u32::from_be_bytes([bdat[8], bdat[9], bdat[10], bdat[11]]);
            if bloom_hash_version != BLOOM_HASH_VERSION_V1
                && bloom_hash_version != BLOOM_HASH_VERSION_V2
            {
                return Err(format!(
                    "commit-graph BDAT unsupported hash_version {bloom_hash_version} (expected 1 or 2)"
                ));
            }
            if bloom_num_hashes == 0 || bloom_num_hashes > BLOOM_MAX_NUM_HASHES {
                return Err(format!(
                    "commit-graph BDAT num_hashes {bloom_num_hashes} out of supported range 1..={BLOOM_MAX_NUM_HASHES}"
                ));
            }
            if bloom_bits_per_entry == 0 || bloom_bits_per_entry > BLOOM_MAX_BITS_PER_ENTRY {
                return Err(format!(
                    "commit-graph BDAT bits_per_entry {bloom_bits_per_entry} out of supported range 1..={BLOOM_MAX_BITS_PER_ENTRY}"
                ));
            }
            let payload = &bdat[12..];
            let mut filters = Vec::with_capacity(num_commits);
            let mut prev_end = 0usize;
            for (idx, slot) in bidx.as_chunks::<4>().0.iter().enumerate() {
                let end = u32::from_be_bytes(*slot) as usize;
                if end < prev_end {
                    return Err(format!(
                        "commit-graph BIDX offset decreased at commit {idx} ({end} < {prev_end})"
                    ));
                }
                if end > payload.len() {
                    return Err(format!(
                        "commit-graph BIDX offset {end} at commit {idx} exceeds BDAT payload length {}",
                        payload.len()
                    ));
                }
                filters.push(payload[prev_end..end].to_vec());
                prev_end = end;
            }
            if prev_end != payload.len() {
                return Err(format!(
                    "commit-graph BIDX final offset {prev_end} does not match BDAT payload length {}",
                    payload.len()
                ));
            }
            Some(ParsedBloomFilters {
                hash_version: bloom_hash_version,
                num_hashes: bloom_num_hashes,
                bits_per_entry: bloom_bits_per_entry,
                filters,
            })
        }
    };

    let _ = base_hashes;
    Ok(ParsedCommitGraphLayer {
        trailer: actual_trailer.to_vec(),
        oids,
        tree_oids,
        parents,
        generations,
        timestamps,
        bloom_filters,
    })
}

/// Encode a single or incremental split commit-graph layer on top of `base_layers`,
/// optionally including Git-compatible `BIDX` + `BDAT` changed-path Bloom filter chunks.
fn build_commit_graph_layer(
    new_commits: &HashMap<ObjectHash, Commit>,
    all_commits: &HashMap<ObjectHash, Commit>,
    base_layers: &[ParsedCommitGraphLayer],
    bloom_storage: Option<&ClientStorage>,
) -> Option<Vec<u8>> {
    if new_commits.is_empty() {
        return None;
    }

    let mut base_pos: HashMap<ObjectHash, u32> = HashMap::new();
    let mut base_hashes: Vec<Vec<u8>> = Vec::with_capacity(base_layers.len());
    let mut next_pos = 0u32;
    for layer in base_layers {
        base_hashes.push(layer.trailer.clone());
        for oid in &layer.oids {
            base_pos.insert(*oid, next_pos);
            next_pos += 1;
        }
    }

    let mut new_oids: Vec<ObjectHash> = new_commits.keys().copied().collect();
    new_oids.sort_by(|a, b| a.as_ref().cmp(b.as_ref()));
    let kind = new_oids[0].kind();
    let hash_version: u8 = match kind {
        HashKind::Sha1 => 1,
        HashKind::Sha256 => 2,
        HashKind::Blake3 => return None,
    };
    let hash_len = kind.size();

    let mut pos = base_pos;
    for (i, oid) in new_oids.iter().enumerate() {
        pos.insert(*oid, next_pos + i as u32);
    }
    let generations = compute_generations(all_commits);

    let n = new_oids.len();
    let mut parent_slots: Vec<(u32, u32)> = Vec::with_capacity(n);
    let mut edge_data: Vec<u32> = Vec::new();
    for oid in &new_oids {
        let parents = &new_commits[oid].parent_commit_ids;
        let p1 = parents
            .first()
            .and_then(|p| pos.get(p))
            .copied()
            .unwrap_or(GRAPH_PARENT_NONE);
        let p2 = if parents.len() <= 2 {
            parents
                .get(1)
                .and_then(|p| pos.get(p))
                .copied()
                .unwrap_or(GRAPH_PARENT_NONE)
        } else {
            let edge_index = edge_data.len() as u32;
            let extra = &parents[1..];
            for (i, par) in extra.iter().enumerate() {
                let mut slot = pos.get(par).copied().unwrap_or(GRAPH_PARENT_NONE);
                if i + 1 == extra.len() {
                    slot |= GRAPH_LAST_EDGE;
                }
                edge_data.push(slot);
            }
            GRAPH_EXTRA_EDGES_NEEDED | edge_index
        };
        parent_slots.push((p1, p2));
    }

    // Compute changed-path Bloom filters (`BIDX` + `BDAT`) when requested.
    let mut bidx_offsets: Vec<u32> = Vec::new();
    let mut bdat_payload: Vec<u8> = Vec::new();
    let has_bloom = if let Some(storage) = bloom_storage {
        bidx_offsets.reserve(n);
        let mut tree_cache: HashMap<ObjectHash, Tree> = HashMap::new();
        for oid in &new_oids {
            let filter = compute_commit_bloom_filter(
                storage,
                &new_commits[oid],
                all_commits,
                &mut tree_cache,
            );
            bdat_payload.extend_from_slice(&filter);
            let end_off = u32::try_from(bdat_payload.len()).ok()?;
            bidx_offsets.push(end_off);
        }
        true
    } else {
        false
    };

    let has_edges = !edge_data.is_empty();
    let has_base = !base_hashes.is_empty();
    let mut fanout = [0u32; 256];
    for oid in &new_oids {
        fanout[oid.as_ref()[0] as usize] += 1;
    }
    let mut acc = 0u32;
    for slot in &mut fanout {
        acc += *slot;
        *slot = acc;
    }

    let num_chunks: u8 =
        3 + u8::from(has_edges) + if has_bloom { 2 } else { 0 } + u8::from(has_base);
    let num_base_graphs = u8::try_from(base_hashes.len()).ok()?;
    let toc_len = (num_chunks as u64 + 1) * 12;
    let oidf_off = 8 + toc_len;
    let oidl_off = oidf_off + 1024;
    let cdat_off = oidl_off + (n as u64) * (hash_len as u64);
    let mut cursor = cdat_off + (n as u64) * (hash_len as u64 + 16);
    let edge_off = cursor;
    if has_edges {
        cursor += (edge_data.len() as u64) * 4;
    }
    let bidx_off = cursor;
    if has_bloom {
        cursor += (bidx_offsets.len() as u64) * 4;
    }
    let bdat_off = cursor;
    if has_bloom {
        cursor += 12 + (bdat_payload.len() as u64);
    }
    let base_off = cursor;
    if has_base {
        cursor += (base_hashes.len() as u64) * (hash_len as u64);
    }
    let trailer_off = cursor;

    let mut buf = Vec::with_capacity(trailer_off as usize + hash_len);
    buf.extend_from_slice(b"CGPH");
    buf.extend_from_slice(&[1, hash_version, num_chunks, num_base_graphs]);

    buf.extend_from_slice(b"OIDF");
    buf.extend_from_slice(&oidf_off.to_be_bytes());
    buf.extend_from_slice(b"OIDL");
    buf.extend_from_slice(&oidl_off.to_be_bytes());
    buf.extend_from_slice(b"CDAT");
    buf.extend_from_slice(&cdat_off.to_be_bytes());
    if has_edges {
        buf.extend_from_slice(b"EDGE");
        buf.extend_from_slice(&edge_off.to_be_bytes());
    }
    if has_bloom {
        buf.extend_from_slice(b"BIDX");
        buf.extend_from_slice(&bidx_off.to_be_bytes());
        buf.extend_from_slice(b"BDAT");
        buf.extend_from_slice(&bdat_off.to_be_bytes());
    }
    if has_base {
        buf.extend_from_slice(b"BASE");
        buf.extend_from_slice(&base_off.to_be_bytes());
    }
    buf.extend_from_slice(&[0u8; 4]);
    buf.extend_from_slice(&trailer_off.to_be_bytes());

    for f in fanout {
        buf.extend_from_slice(&f.to_be_bytes());
    }
    for oid in &new_oids {
        buf.extend_from_slice(oid.as_ref());
    }
    for (oid, (p1, p2)) in new_oids.iter().zip(&parent_slots) {
        let commit = &new_commits[oid];
        buf.extend_from_slice(commit.tree_id.as_ref());
        buf.extend_from_slice(&p1.to_be_bytes());
        buf.extend_from_slice(&p2.to_be_bytes());
        let g = generations
            .get(oid)
            .copied()
            .unwrap_or(1)
            .min(GENERATION_NUMBER_MAX) as u64;
        let t = commit.committer.timestamp as u64;
        let first = ((g << 2) | ((t >> 32) & 0x3)) as u32;
        let second = (t & 0xFFFF_FFFF) as u32;
        buf.extend_from_slice(&first.to_be_bytes());
        buf.extend_from_slice(&second.to_be_bytes());
    }
    if has_edges {
        for slot in &edge_data {
            buf.extend_from_slice(&slot.to_be_bytes());
        }
    }
    if has_bloom {
        for end_off in &bidx_offsets {
            buf.extend_from_slice(&end_off.to_be_bytes());
        }
        buf.extend_from_slice(&BLOOM_HASH_VERSION_V1.to_be_bytes());
        buf.extend_from_slice(&BLOOM_DEFAULT_NUM_HASHES.to_be_bytes());
        buf.extend_from_slice(&BLOOM_DEFAULT_BITS_PER_ENTRY.to_be_bytes());
        buf.extend_from_slice(&bdat_payload);
    }
    if has_base {
        for hash in &base_hashes {
            buf.extend_from_slice(hash);
        }
    }
    let digest = hash_bytes_for_kind(kind, &buf)?;
    buf.extend_from_slice(&digest);
    Some(buf)
}

/// Encode an incremental split commit-graph layer on top of `base_layers`.
#[cfg_attr(not(test), allow(dead_code))]
fn build_split_layer(
    new_commits: &HashMap<ObjectHash, Commit>,
    all_commits: &HashMap<ObjectHash, Commit>,
    base_layers: &[ParsedCommitGraphLayer],
) -> Option<Vec<u8>> {
    build_commit_graph_layer(new_commits, all_commits, base_layers, None)
}

fn load_existing_commit_graph_layers(
    object_dir: &Path,
    kind: HashKind,
) -> CliResult<Vec<ParsedCommitGraphLayer>> {
    let info_dir = object_dir.join("info");
    let single_path = info_dir.join("commit-graph");
    let graphs_dir = info_dir.join("commit-graphs");
    let chain_path = graphs_dir.join("commit-graph-chain");

    ensure_dir_not_symlink(&info_dir)?;
    ensure_dir_not_symlink(&graphs_dir)?;

    match fs::symlink_metadata(&chain_path) {
        Ok(_) => {
            let chain_bytes = read_bounded_file_nofollow(
                &chain_path,
                MAX_CHAIN_FILE_BYTES,
                "commit-graph-chain",
            )?;
            let chain_text = std::str::from_utf8(&chain_bytes).map_err(|_| {
                CliError::fatal("commit-graph-chain contains invalid UTF-8")
                    .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            let mut layers = Vec::new();
            let mut base_hashes: Vec<Vec<u8>> = Vec::new();
            let mut base_commit_count = 0u32;
            for raw_line in chain_text.lines() {
                let hex = raw_line.trim();
                if hex.is_empty() {
                    continue;
                }
                if layers.len() >= MAX_SPLIT_LAYERS {
                    return Err(CliError::fatal(
                        "commit-graph-chain exceeds maximum supported layer count",
                    )
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                let expected_oid = object_format::parse_hex_for_kind(kind, hex).map_err(|_| {
                    CliError::fatal(format!("invalid hash '{hex}' in commit-graph-chain"))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                let layer_path = graphs_dir.join(format!("graph-{hex}.graph"));
                let layer_bytes = read_bounded_file_nofollow(
                    &layer_path,
                    MAX_COMMIT_GRAPH_BYTES,
                    "commit-graph",
                )?;
                let parsed =
                    parse_and_validate_layer(&layer_bytes, kind, base_commit_count, &base_hashes)
                        .map_err(|msg| {
                        CliError::fatal(format!(
                            "commit-graph '{}' verification failed: {msg}",
                            layer_path.display()
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                if parsed.trailer.as_slice() != expected_oid.as_ref() {
                    return Err(CliError::fatal(format!(
                        "commit-graph '{}' trailer does not match filename hash '{hex}'",
                        layer_path.display()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                base_commit_count = base_commit_count
                    .checked_add(parsed.oids.len() as u32)
                    .ok_or_else(|| {
                        CliError::fatal("commit-graph total commit count overflow")
                            .with_stable_code(StableErrorCode::RepoCorrupt)
                    })?;
                base_hashes.push(parsed.trailer.clone());
                layers.push(parsed);
            }
            if layers.is_empty() {
                return Err(CliError::fatal(format!(
                    "commit-graph-chain '{}' contains no graph layers",
                    chain_path.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            return Ok(layers);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to inspect commit-graph-chain '{}': {e}",
                chain_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }

    match fs::symlink_metadata(&single_path) {
        Ok(_) => {
            let bytes =
                read_bounded_file_nofollow(&single_path, MAX_COMMIT_GRAPH_BYTES, "commit-graph")?;
            let parsed = parse_and_validate_layer(&bytes, kind, 0, &[]).map_err(|msg| {
                CliError::fatal(format!(
                    "commit-graph '{}' verification failed: {msg}",
                    single_path.display()
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt)
            })?;
            return Ok(vec![parsed]);
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(CliError::fatal(format!(
                "failed to inspect commit-graph '{}': {e}",
                single_path.display()
            ))
            .with_stable_code(StableErrorCode::IoReadFailed));
        }
    }

    Ok(Vec::new())
}

async fn execute_write(args: CommitGraphWriteArgs, output: &OutputConfig) -> CliResult<()> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let (object_dir, is_default_obj_dir) = resolve_object_dir(args.object_dir.as_deref())?;

    let mut reachable = args.reachable;
    let mut stdin_packs = args.stdin_packs;
    let mut stdin_commits = args.stdin_commits;
    let mut append = args.append;
    let mut explicit_none = false;

    for mode in &args.input {
        match mode.as_str() {
            "reachable" => reachable = true,
            "stdin-packs" => stdin_packs = true,
            "stdin-commits" => stdin_commits = true,
            "append" => append = true,
            "none" => explicit_none = true,
            other => {
                return Err(CliError::command_usage(format!(
                    "unrecognized --input value '{other}'"
                )));
            }
        }
    }

    let mode_count = usize::from(reachable) + usize::from(stdin_packs) + usize::from(stdin_commits);
    if mode_count > 1 {
        return Err(CliError::command_usage(
            "use at most one of --reachable, --stdin-commits, or --stdin-packs",
        ));
    }

    let split_mode = match args.split.as_deref() {
        Some(raw) => Some(parse_split_mode(raw).map_err(CliError::command_usage)?),
        None => None,
    };

    if hash_kind == HashKind::Blake3 {
        let msg = "blake3 repository: skipped commit-graph (Git CGPH has no blake3 hash_version); history walks use object traversal";
        if !output.is_json() && !output.quiet {
            eprintln!("warning: {msg}");
        }
        record_warning_message(msg.to_string());
        if output.is_json() {
            emit_json_data(
                "commit-graph",
                &CommitGraphWriteOutput {
                    action: "write",
                    commits_written: 0,
                    split: split_mode.is_some(),
                    skipped: true,
                    path: None,
                },
                output,
            )?;
        }
        return Ok(());
    }

    let repo_path = util::try_get_storage_path(None).ok();
    let _lock = if is_default_obj_dir {
        let rp = repo_path.as_deref().ok_or_else(CliError::repo_not_found)?;
        Some(MaintenanceLock::shared(rp)?)
    } else {
        None
    };

    let existing_layers =
        if append || matches!(split_mode, Some(SplitMode::Merge | SplitMode::NoMerge)) {
            load_existing_commit_graph_layers(&object_dir, hash_kind)?
        } else {
            Vec::new()
        };

    let write_changed_paths = args.changed_paths && !args.no_changed_paths;

    let mut seeds: Vec<ObjectHash> = Vec::new();
    if append || matches!(split_mode, Some(SplitMode::Merge | SplitMode::NoMerge)) {
        for layer in &existing_layers {
            seeds.extend(layer.oids.iter().copied());
        }
    }

    if reachable {
        let rp = repo_path.as_deref().ok_or_else(CliError::repo_not_found)?;
        seeds.extend(collect_reachable_tip_oids(rp).await?);
    } else if stdin_commits {
        let text = read_bounded_stdin(MAX_STDIN_COMMITS_BYTES, "--stdin-commits")?;
        for raw_line in text.lines() {
            let token = raw_line.trim();
            if token.is_empty() {
                continue;
            }
            if let Ok(oid) = object_format::parse_repo_oid(token) {
                seeds.push(oid);
            } else if repo_path.is_some()
                && let Ok(oid) = util::get_commit_base_typed(token).await
            {
                seeds.push(oid);
            } else {
                return Err(CliError::fatal(format!(
                    "unexpected non-commit object or invalid revision '{token}' on stdin"
                ))
                .with_stable_code(StableErrorCode::CliInvalidTarget));
            }
        }
    } else if stdin_packs {
        let text = read_bounded_stdin(MAX_STDIN_PACKS_BYTES, "--stdin-packs")?;
        let pack_dir = object_dir.join("pack");
        for raw_line in text.lines() {
            let token = raw_line.trim();
            if token.is_empty() {
                continue;
            }
            let idx_path = resolve_pack_idx_name(&pack_dir, token)?;
            let oids = read_pack_idx_oids(&idx_path, hash_kind)?;
            seeds.extend(oids);
        }
    } else if !explicit_none {
        // Default Git behavior: scan all packfiles in `<object-dir>/pack/*.idx`.
        for idx_path in collect_all_pack_idx_paths(&object_dir)? {
            let oids = read_pack_idx_oids(&idx_path, hash_kind)?;
            seeds.extend(oids);
        }
    }

    let obj_storage = ClientStorage::init_local_existing_with_alternates(object_dir.clone());
    let mut commits: HashMap<ObjectHash, Commit> = HashMap::new();
    walk_reachable_commits(&obj_storage, seeds, &mut commits)?;

    if commits.is_empty() {
        if output.is_json() {
            emit_json_data(
                "commit-graph",
                &CommitGraphWriteOutput {
                    action: "write",
                    commits_written: 0,
                    split: split_mode.is_some(),
                    skipped: true,
                    path: None,
                },
                output,
            )?;
        }
        return Ok(());
    }

    let info_dir = object_dir.join("info");
    ensure_dir_not_symlink(&info_dir)?;
    fs::create_dir_all(&info_dir).map_err(|e| {
        CliError::fatal(format!("failed to create '{}': {e}", info_dir.display()))
            .with_stable_code(StableErrorCode::IoWriteFailed)
    })?;

    let bloom_storage = write_changed_paths.then_some(&obj_storage);

    let written_path = if let Some(strategy) = split_mode {
        let graphs_dir = info_dir.join("commit-graphs");
        ensure_dir_not_symlink(&graphs_dir)?;
        fs::create_dir_all(&graphs_dir).map_err(|e| {
            CliError::fatal(format!("failed to create '{}': {e}", graphs_dir.display()))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;

        let single_path = info_dir.join("commit-graph");
        let chain_path = graphs_dir.join("commit-graph-chain");

        let use_incremental = strategy == SplitMode::NoMerge && !existing_layers.is_empty();
        if use_incremental {
            let existing_oids: HashSet<ObjectHash> = existing_layers
                .iter()
                .flat_map(|layer| layer.oids.iter().copied())
                .collect();
            let delta_commits: HashMap<ObjectHash, Commit> = commits
                .iter()
                .filter(|(oid, _)| !existing_oids.contains(*oid))
                .map(|(oid, c)| (*oid, c.clone()))
                .collect();
            if delta_commits.is_empty() {
                // Ensure chain file exists if previously loaded from single commit-graph.
                if !chain_path.exists()
                    && let Some(bytes) =
                        build_commit_graph_layer(&commits, &commits, &[], bloom_storage)
                {
                    let trailer_hex = bytes_to_hex(&bytes[bytes.len() - hash_kind.size()..]);
                    let graph_file = graphs_dir.join(format!("graph-{trailer_hex}.graph"));
                    write_atomic(&graph_file, &bytes, true).map_err(|e| {
                        CliError::fatal(format!("failed to write split commit-graph: {e}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                    write_atomic(&chain_path, format!("{trailer_hex}\n").as_bytes(), true)
                        .map_err(|e| {
                            CliError::fatal(format!("failed to write commit-graph-chain: {e}"))
                                .with_stable_code(StableErrorCode::IoWriteFailed)
                        })?;
                    let _ = fs::remove_file(&single_path);
                }
                chain_path
            } else {
                // If existing layer came from a single `objects/info/commit-graph`,
                // materialize it as the base file under `commit-graphs/` first.
                let mut chain_hexes: Vec<String> = existing_layers
                    .iter()
                    .map(|l| bytes_to_hex(&l.trailer))
                    .collect();
                if existing_layers.len() == 1
                    && !graphs_dir
                        .join(format!("graph-{}.graph", chain_hexes[0]))
                        .exists()
                    && single_path.exists()
                {
                    let base_bytes = read_bounded_file_nofollow(
                        &single_path,
                        MAX_COMMIT_GRAPH_BYTES,
                        "commit-graph",
                    )?;
                    let base_file = graphs_dir.join(format!("graph-{}.graph", chain_hexes[0]));
                    write_atomic(&base_file, &base_bytes, true).map_err(|e| {
                        CliError::fatal(format!("failed to migrate base commit-graph: {e}"))
                            .with_stable_code(StableErrorCode::IoWriteFailed)
                    })?;
                }
                let layer_bytes = build_commit_graph_layer(
                    &delta_commits,
                    &commits,
                    &existing_layers,
                    bloom_storage,
                )
                .ok_or_else(|| {
                    CliError::fatal("failed to encode incremental commit-graph layer")
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                let trailer_hex =
                    bytes_to_hex(&layer_bytes[layer_bytes.len() - hash_kind.size()..]);
                let layer_file = graphs_dir.join(format!("graph-{trailer_hex}.graph"));
                write_atomic(&layer_file, &layer_bytes, true).map_err(|e| {
                    CliError::fatal(format!("failed to write split commit-graph layer: {e}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                chain_hexes.push(trailer_hex);
                let mut chain_body = chain_hexes.join("\n");
                chain_body.push('\n');
                write_atomic(&chain_path, chain_body.as_bytes(), true).map_err(|e| {
                    CliError::fatal(format!("failed to write commit-graph-chain: {e}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
                let _ = fs::remove_file(&single_path);
                chain_path
            }
        } else {
            let bytes = build_commit_graph_layer(&commits, &commits, &[], bloom_storage)
                .ok_or_else(|| {
                    CliError::fatal("failed to build commit-graph")
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                })?;
            let trailer_hex = bytes_to_hex(&bytes[bytes.len() - hash_kind.size()..]);
            let graph_file = graphs_dir.join(format!("graph-{trailer_hex}.graph"));
            write_atomic(&graph_file, &bytes, true).map_err(|e| {
                CliError::fatal(format!("failed to write split commit-graph: {e}"))
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
            write_atomic(&chain_path, format!("{trailer_hex}\n").as_bytes(), true).map_err(
                |e| {
                    CliError::fatal(format!("failed to write commit-graph-chain: {e}"))
                        .with_stable_code(StableErrorCode::IoWriteFailed)
                },
            )?;
            let _ = fs::remove_file(&single_path);
            chain_path
        }
    } else {
        let bytes =
            build_commit_graph_layer(&commits, &commits, &[], bloom_storage).ok_or_else(|| {
                CliError::fatal("failed to build commit-graph")
                    .with_stable_code(StableErrorCode::IoWriteFailed)
            })?;
        let target_path = info_dir.join("commit-graph");
        write_atomic(&target_path, &bytes, true).map_err(|e| {
            CliError::fatal(format!("failed to write commit-graph: {e}"))
                .with_stable_code(StableErrorCode::IoWriteFailed)
        })?;
        // Remove stale split chain if switching back to single-file mode.
        let chain_path = info_dir.join("commit-graphs").join("commit-graph-chain");
        let _ = fs::remove_file(&chain_path);
        target_path
    };

    if output.is_json() {
        emit_json_data(
            "commit-graph",
            &CommitGraphWriteOutput {
                action: "write",
                commits_written: commits.len(),
                split: split_mode.is_some(),
                skipped: false,
                path: Some(written_path.display().to_string()),
            },
            output,
        )?;
    }

    Ok(())
}

async fn execute_verify(args: CommitGraphVerifyArgs, output: &OutputConfig) -> CliResult<()> {
    let hash_kind = git_internal::hash::get_hash_kind();
    let (object_dir, _) = resolve_object_dir(args.object_dir.as_deref())?;

    if hash_kind == HashKind::Blake3 {
        if output.is_json() {
            emit_json_data(
                "commit-graph",
                &CommitGraphVerifyOutput {
                    action: "verify",
                    valid: true,
                    shallow: args.shallow,
                    layers_verified: 0,
                    commits_verified: 0,
                },
                output,
            )?;
        }
        return Ok(());
    }

    let layers = load_existing_commit_graph_layers(&object_dir, hash_kind)?;
    if layers.is_empty() {
        if output.is_json() {
            emit_json_data(
                "commit-graph",
                &CommitGraphVerifyOutput {
                    action: "verify",
                    valid: true,
                    shallow: args.shallow,
                    layers_verified: 0,
                    commits_verified: 0,
                },
                output,
            )?;
        }
        return Ok(());
    }

    // Flatten commit index table across all layers for parent/generation checks.
    let total_commits: usize = layers.iter().map(|l| l.oids.len()).sum();
    let mut all_oids: Vec<ObjectHash> = Vec::with_capacity(total_commits);
    let mut all_gens: Vec<u32> = Vec::with_capacity(total_commits);
    for layer in &layers {
        all_oids.extend(layer.oids.iter().copied());
        all_gens.extend(layer.generations.iter().copied());
    }

    let obj_storage = ClientStorage::init_local_existing_with_alternates(object_dir.clone());
    let mut tree_cache: HashMap<ObjectHash, Tree> = HashMap::new();
    let mut commit_cache: HashMap<ObjectHash, Commit> = HashMap::new();
    let mut global_idx = 0usize;
    for layer in &layers {
        for i in 0..layer.oids.len() {
            let oid = layer.oids[i];
            let generation = layer.generations[i];
            let parent_indices = &layer.parents[i];

            if generation == 0 {
                return Err(CliError::failure(format!(
                    "commit-graph generation for commit {oid} is 0 (expected >= 1)"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }
            let mut max_parent_gen = 0u32;
            for &p_idx in parent_indices {
                let Some(&p_gen) = all_gens.get(p_idx as usize) else {
                    return Err(CliError::failure(format!(
                        "commit-graph parent index {p_idx} out of bounds for commit {oid}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                };
                if p_gen > max_parent_gen {
                    max_parent_gen = p_gen;
                }
            }
            let expected_gen = max_parent_gen.saturating_add(1).min(GENERATION_NUMBER_MAX);
            if generation != expected_gen {
                return Err(CliError::failure(format!(
                    "commit-graph generation for commit {oid} is {generation} != {expected_gen}"
                ))
                .with_stable_code(StableErrorCode::RepoCorrupt));
            }

            if !args.shallow {
                let commit = load_commit_from_storage(&obj_storage, &oid).map_err(|e| {
                    CliError::failure(format!(
                        "commit {oid} in commit-graph could not be loaded from object store: {e}"
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt)
                })?;
                if commit.tree_id != layer.tree_oids[i] {
                    return Err(CliError::failure(format!(
                        "root tree OID for commit {oid} in commit-graph is {} != {}",
                        layer.tree_oids[i], commit.tree_id
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                if commit.parent_commit_ids.len() != parent_indices.len() {
                    return Err(CliError::failure(format!(
                        "commit-graph parent count for commit {oid} is {} != {}",
                        parent_indices.len(),
                        commit.parent_commit_ids.len()
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                for (p_ord, (&p_idx, expected_parent)) in parent_indices
                    .iter()
                    .zip(&commit.parent_commit_ids)
                    .enumerate()
                {
                    let graph_parent = all_oids[p_idx as usize];
                    if graph_parent != *expected_parent {
                        return Err(CliError::failure(format!(
                            "commit-graph parent #{p_ord} for commit {oid} is {graph_parent} != {expected_parent}"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt));
                    }
                }
                let expected_ts = (commit.committer.timestamp as u64) & 0x0003_FFFF_FFFF;
                if layer.timestamps[i] != expected_ts {
                    return Err(CliError::failure(format!(
                        "commit date for commit {oid} in commit-graph is {} != {expected_ts}",
                        layer.timestamps[i]
                    ))
                    .with_stable_code(StableErrorCode::RepoCorrupt));
                }
                if let Some(ref bloom) = layer.bloom_filters {
                    let filter = &bloom.filters[i];
                    if filter.is_empty() {
                        return Err(CliError::failure(format!(
                            "commit-graph changed-path Bloom filter for commit {oid} is empty"
                        ))
                        .with_stable_code(StableErrorCode::RepoCorrupt));
                    }
                    if filter.as_slice() != [0xff]
                        && let Some(changed) = compute_changed_paths_for_commit(
                            &obj_storage,
                            &commit,
                            &commit_cache,
                            &mut tree_cache,
                        )
                    {
                        if changed.is_empty() {
                            if filter.as_slice() != [0x00] {
                                return Err(CliError::failure(format!(
                                    "commit-graph changed-path Bloom filter for commit {oid} does not match empty diff"
                                ))
                                .with_stable_code(StableErrorCode::RepoCorrupt));
                            }
                        } else if !bloom_filter_covers(
                            filter,
                            &changed,
                            bloom.hash_version,
                            bloom.num_hashes,
                        ) {
                            return Err(CliError::failure(format!(
                                "commit-graph changed-path Bloom filter for commit {oid} is missing expected changed path"
                            ))
                            .with_stable_code(StableErrorCode::RepoCorrupt));
                        }
                    }
                }
                commit_cache.insert(oid, commit);
            }

            global_idx += 1;
        }
    }

    let _ = global_idx;
    if output.is_json() {
        emit_json_data(
            "commit-graph",
            &CommitGraphVerifyOutput {
                action: "verify",
                valid: true,
                shallow: args.shallow,
                layers_verified: layers.len(),
                commits_verified: total_commits,
            },
            output,
        )?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;
    use git_internal::{
        hash::set_hash_kind_for_test,
        internal::object::signature::{Signature, SignatureType},
    };

    use super::*;

    fn test_sig(ts: usize) -> Signature {
        Signature {
            signature_type: SignatureType::Committer,
            name: "Test".to_string(),
            email: "test@example.com".to_string(),
            timestamp: ts,
            timezone: "+0000".to_string(),
        }
    }

    #[test]
    fn commit_graph_args_parse_write_and_verify() {
        let w = CommitGraphArgs::try_parse_from([
            "commit-graph",
            "write",
            "--reachable",
            "--split=no-merge",
            "--no-progress",
            "--changed-paths",
        ])
        .expect("parse write args");
        match w.command {
            CommitGraphSubcommand::Write(a) => {
                assert!(a.reachable);
                assert_eq!(a.split.as_deref(), Some("no-merge"));
                assert!(a.no_progress);
                assert!(a.changed_paths);
            }
            _ => panic!("expected write"),
        }

        let w_split = CommitGraphArgs::try_parse_from(["commit-graph", "write", "--split"])
            .expect("parse bare --split");
        match w_split.command {
            CommitGraphSubcommand::Write(a) => {
                assert_eq!(a.split.as_deref(), Some("merge"));
            }
            _ => panic!("expected write"),
        }

        let v = CommitGraphArgs::try_parse_from(["commit-graph", "verify", "--shallow"])
            .expect("parse verify args");
        match v.command {
            CommitGraphSubcommand::Verify(a) => assert!(a.shallow),
            _ => panic!("expected verify"),
        }
    }

    #[test]
    fn commit_graph_examples_banner_format() {
        assert!(COMMIT_GRAPH_EXAMPLES.starts_with("EXAMPLES:\n"));
        assert!(COMMIT_GRAPH_EXAMPLES.contains("libra commit-graph write --reachable"));
        assert!(COMMIT_GRAPH_EXAMPLES.contains("libra commit-graph verify"));
    }

    #[test]
    fn parse_and_validate_sha1_and_detect_corruption() {
        let _guard = set_hash_kind_for_test(HashKind::Sha1);
        let tree_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let c1 = Commit::new(
            test_sig(1700000000),
            test_sig(1700000000),
            tree_id,
            vec![],
            "root\n",
        );
        let c2 = Commit::new(
            test_sig(1700000100),
            test_sig(1700000100),
            tree_id,
            vec![c1.id],
            "child\n",
        );
        let mut map = HashMap::new();
        map.insert(c1.id, c1.clone());
        map.insert(c2.id, c2.clone());

        let bytes = build_commit_graph(&map).expect("build sha1 commit-graph");
        let parsed =
            parse_and_validate_layer(&bytes, HashKind::Sha1, 0, &[]).expect("valid cgph layer");
        assert_eq!(parsed.oids.len(), 2);

        // Flip a byte in the trailer -> checksum failure.
        let mut corrupt = bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xff;
        let err = parse_and_validate_layer(&corrupt, HashKind::Sha1, 0, &[])
            .expect_err("corrupt trailer must fail");
        assert!(err.contains("checksum"));
    }

    #[test]
    fn parse_and_validate_sha256_and_split_layer() {
        let _guard = set_hash_kind_for_test(HashKind::Sha256);
        let tree_id = ObjectHash::from_type_and_data(ObjectType::Tree, &[]);
        let c1 = Commit::new(
            test_sig(1700000000),
            test_sig(1700000000),
            tree_id,
            vec![],
            "root\n",
        );
        let c2 = Commit::new(
            test_sig(1700000100),
            test_sig(1700000100),
            tree_id,
            vec![c1.id],
            "child\n",
        );
        let mut base_map = HashMap::new();
        base_map.insert(c1.id, c1.clone());
        let base_bytes = build_commit_graph(&base_map).expect("build sha256 base");
        let base_layer =
            parse_and_validate_layer(&base_bytes, HashKind::Sha256, 0, &[]).expect("valid base");

        let mut all_map = base_map.clone();
        all_map.insert(c2.id, c2.clone());
        let mut delta_map = HashMap::new();
        delta_map.insert(c2.id, c2.clone());

        let split_bytes =
            build_split_layer(&delta_map, &all_map, std::slice::from_ref(&base_layer))
                .expect("build split");
        let top_layer = parse_and_validate_layer(
            &split_bytes,
            HashKind::Sha256,
            base_layer.oids.len() as u32,
            std::slice::from_ref(&base_layer.trailer),
        )
        .expect("valid split layer");
        assert_eq!(top_layer.oids, vec![c2.id]);
        assert_eq!(top_layer.parents, vec![vec![0]]);
        assert_eq!(top_layer.generations, vec![2]);
    }

    #[test]
    fn resolve_pack_idx_name_rejects_traversal() {
        let pack_dir = Path::new("/tmp/objects/pack");
        assert_eq!(
            resolve_pack_idx_name(pack_dir, "pack-1234.idx").expect("valid idx"),
            pack_dir.join("pack-1234.idx")
        );
        assert_eq!(
            resolve_pack_idx_name(pack_dir, "pack-1234.pack").expect("valid pack"),
            pack_dir.join("pack-1234.idx")
        );
        assert!(resolve_pack_idx_name(pack_dir, "../escape.idx").is_err());
        assert!(resolve_pack_idx_name(pack_dir, "/etc/passwd").is_err());
        assert!(resolve_pack_idx_name(pack_dir, "sub/pack.idx").is_err());
    }

    #[test]
    fn bloom_filter_bytes_match_git_v1_reference_vectors() {
        let mut c1 = HashSet::new();
        insert_changed_path_and_ancestors("a/b/c.txt", &mut c1, BLOOM_MAX_CHANGED_PATHS);
        assert_eq!(
            bytes_to_hex(&encode_bloom_filter(Some(&c1))),
            "a550570d",
            "ASCII nested path must match Git 2.56 BDAT bytes"
        );

        let mut c3 = HashSet::new();
        insert_changed_path_and_ancestors("a/b/c.txt", &mut c3, BLOOM_MAX_CHANGED_PATHS);
        insert_changed_path_and_ancestors("dir/café.txt", &mut c3, BLOOM_MAX_CHANGED_PATHS);
        // Git 2.56 --changed-paths v1, signed-char and Linux arm64 respectively.
        let signed = encode_bloom_filter_with_bytes(Some(&c3), BloomBytes::Signed);
        let unsigned = encode_bloom_filter_with_bytes(Some(&c3), BloomBytes::Unsigned);
        assert_eq!(bytes_to_hex(&signed), "a833312566ef2a");
        assert_eq!(bytes_to_hex(&unsigned), "a8b1312566672a");
        let native = encode_bloom_filter(Some(&c3));
        assert_eq!(
            &native,
            if std::ffi::c_char::MIN == 0 {
                &unsigned
            } else {
                &signed
            }
        );
        let covers = |filter: &[u8], version| {
            bloom_filter_covers(filter, &c3, version, BLOOM_DEFAULT_NUM_HASHES)
        };
        assert!(covers(&signed, BLOOM_HASH_VERSION_V1));
        assert!(covers(&unsigned, BLOOM_HASH_VERSION_V1));
        assert!(!covers(&signed, BLOOM_HASH_VERSION_V2));
        assert!(covers(&unsigned, BLOOM_HASH_VERSION_V2));
        assert!(!covers(&[0; 7], BLOOM_HASH_VERSION_V1));

        let empty: HashSet<Vec<u8>> = HashSet::new();
        assert_eq!(encode_bloom_filter(Some(&empty)), vec![0x00]);
        assert_eq!(encode_bloom_filter(None), vec![0xff]);

        let mut overflow = HashSet::new();
        for i in 0..=BLOOM_MAX_CHANGED_PATHS {
            overflow.insert(format!("f{i}.txt").into_bytes());
        }
        assert_eq!(encode_bloom_filter(Some(&overflow)), vec![0xff]);
    }

    #[test]
    fn parse_and_validate_layer_rejects_excessive_bloom_header_counts() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let storage = ClientStorage::init_local_existing(tmp.path().to_path_buf());
        let mut c1 = Commit::from_tree_id(
            ObjectHash::from_type_and_data(ObjectType::Tree, b"tree1"),
            vec![],
            "root\n",
        );
        c1.committer.timestamp = 1_700_000_000;
        let mut commits = HashMap::new();
        commits.insert(c1.id, c1.clone());

        let valid = build_commit_graph_layer(&commits, &commits, &[], Some(&storage))
            .expect("build commit-graph with BDAT");
        let bdat_tag_pos = valid
            .windows(4)
            .position(|w| w == b"BDAT")
            .expect("BDAT chunk in table");
        let bdat_off = u64::from_be_bytes(
            valid[bdat_tag_pos + 4..bdat_tag_pos + 12]
                .try_into()
                .expect("8-byte offset"),
        ) as usize;
        let hash_len = HashKind::Sha1.size();

        // Craft excessive `num_hashes = u32::MAX` with a valid recomputed trailer checksum.
        let mut bad_hashes = valid.clone();
        bad_hashes[bdat_off + 4..bdat_off + 8].copy_from_slice(&u32::MAX.to_be_bytes());
        let body_len = bad_hashes.len() - hash_len;
        let checksum =
            hash_bytes_for_kind(HashKind::Sha1, &bad_hashes[..body_len]).expect("sha1 checksum");
        bad_hashes[body_len..].copy_from_slice(&checksum);
        let err = parse_and_validate_layer(&bad_hashes, HashKind::Sha1, 0, &[])
            .expect_err("excessive num_hashes must fail validation");
        assert!(
            err.contains("num_hashes"),
            "expected num_hashes error, got: {err}"
        );

        // Craft excessive `bits_per_entry = u32::MAX` with a valid recomputed trailer checksum.
        let mut bad_bits = valid;
        bad_bits[bdat_off + 8..bdat_off + 12].copy_from_slice(&u32::MAX.to_be_bytes());
        let checksum =
            hash_bytes_for_kind(HashKind::Sha1, &bad_bits[..body_len]).expect("sha1 checksum");
        bad_bits[body_len..].copy_from_slice(&checksum);
        let err = parse_and_validate_layer(&bad_bits, HashKind::Sha1, 0, &[])
            .expect_err("excessive bits_per_entry must fail validation");
        assert!(
            err.contains("bits_per_entry"),
            "expected bits_per_entry error, got: {err}"
        );
    }
}
